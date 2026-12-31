//! Optional agent integrations: install a reviewed hook, plugin, or extension
//! so an agent can report exact session identity and lifecycle state to Luvus.
//!
//! This module owns the shared safe-editing mechanics and stable facade.
//! Agent-specific paths, event formats, assets, and operations are assembled by
//! the owning `src/agent/<agent>/` descriptor. Integrations augment native
//! process/screen detection; they are never required for sidebar recognition.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{anyhow, Result};
use serde_json::{json, Value};

/// The `sessionStart` hook script (bash). Extracts the agent's session id from the
/// hook payload on stdin and reports it via the `luvus` CLI (which talks to the
/// socket using the pane's injected `LUVUS_*` env). Shared by Claude and Copilot —
/// their hook formats are compatible (docs/23). The id key varies, so we try the
/// common ones.
pub(crate) fn agent_hook_script(agent: &str) -> String {
    format!(
        r#"#!/usr/bin/env bash
# luvus {agent} integration — reports the session id for native resume, and
# forwards lifecycle events (permission prompt / turn end) to Luvus. Branches
# on the hook's event name so modules and API clients get precise transitions.
[ -n "$LUVUS_ENV" ] || exit 0
[ -n "$LUVUS_SOCKET_PATH" ] || exit 0
# Devin imports Claude-format hooks (global and project `.claude/settings.json`)
# and marks every hook process it spawns. Never report its sessions as ours.
[ -z "$DEVIN_PROJECT_DIR" ] || exit 0
luvus_bin="${{LUVUS_BIN_PATH:-}}"
[ -n "$luvus_bin" ] && [ -x "$luvus_bin" ] || luvus_bin="$(command -v luvus 2>/dev/null || true)"
[ -n "$luvus_bin" ] || exit 0
command -v python3 >/dev/null 2>&1 || exit 0
input="$(cat)"
evt="$(printf '%s' "$input" | python3 -c 'import sys,json
try:
    d=json.load(sys.stdin); print(d.get("hook_event_name") or d.get("event") or "")
except Exception: print("")' 2>/dev/null)"
case "$evt" in
  Notification|Stop|SubagentStop|UserPromptSubmit)
    msg="$(printf '%s' "$input" | python3 -c 'import sys,json
try:
    d=json.load(sys.stdin); print((d.get("message") or "")[:200])
except Exception: print("")' 2>/dev/null)"
    notification_type="$(printf '%s' "$input" | python3 -c 'import sys,json
try:
    d=json.load(sys.stdin); print(d.get("notification_type") or "")
except Exception: print("")' 2>/dev/null)"
    "$luvus_bin" pane report-event --agent {agent} --kind "$evt" --message "$msg" --notification-type "$notification_type" >/dev/null 2>&1
    ;;
  *)
    sid="$(printf '%s' "$input" | python3 -c 'import sys,json
try:
    d=json.load(sys.stdin); print(d.get("session_id") or d.get("sessionId") or d.get("id") or "")
except Exception: print("")' 2>/dev/null)"
    [ -n "$sid" ] && "$luvus_bin" pane report --agent {agent} --session "$sid" >/dev/null 2>&1
    ;;
esac
exit 0
"#
    )
}

pub fn run(args: &[String], context: crate::i18n::cli::Context) -> Result<i32> {
    match (
        args.get(2).map(String::as_str),
        args.get(3).map(String::as_str),
    ) {
        (Some("hook"), Some(agent)) => hook_operation(agent)
            .map(|hook| hook())
            .ok_or_else(|| anyhow!("unsupported integration hook")),
        (Some("install"), Some(agent)) if operation(agent).is_some() => {
            install(agent)?;
            println!(
                "{}",
                context.render(
                    "Installed Luvus integration for {agent}.",
                    &[("agent", agent)]
                )
            );
            Ok(0)
        }
        (Some("uninstall"), Some(agent)) if operation(agent).is_some() => {
            uninstall(agent)?;
            println!(
                "{}",
                context.render(
                    "Removed Luvus integration for {agent}. The agent itself was not changed.",
                    &[("agent", agent)],
                )
            );
            Ok(0)
        }
        (Some("install" | "uninstall"), Some(other)) => {
            let supported = agent_ids().collect::<Vec<_>>().join(", ");
            Err(anyhow!(context.render(
                "Unsupported agent: {agent} (supported: {supported})",
                &[("agent", other), ("supported", &supported)],
            )))
        }
        _ => Err(anyhow!(
            "usage: luvus integration <install|uninstall> <{}>",
            agent_ids().collect::<Vec<_>>().join("|")
        )),
    }
}

pub(crate) fn home() -> PathBuf {
    crate::platform::home_dir().unwrap_or_default()
}

static ATOMIC_WRITE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Serialize JSON into a same-directory temporary file, sync it, and atomically
/// replace `path`. A failed write or replacement leaves the previous file
/// untouched and removes the incomplete temporary file.
pub(crate) fn write_json_atomic(path: &Path, value: &Value) -> Result<()> {
    let output = serde_json::to_vec_pretty(value)?;
    write_bytes_atomic(path, &output)
}

/// Atomically replace one integration-owned text or config asset without
/// exposing a partially written file to the agent process.
pub(crate) fn write_bytes_atomic(path: &Path, output: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("configuration path has no parent"))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("configuration filename is not valid Unicode"))?;
    let (temporary, mut file) = (0..16)
        .find_map(|_| {
            let sequence = ATOMIC_WRITE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let temporary = parent.join(format!(
                ".{file_name}.luvus-{}-{sequence}.tmp",
                std::process::id()
            ));
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
            {
                Ok(file) => Some(Ok((temporary, file))),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(error) => Some(Err(error)),
            }
        })
        .transpose()?
        .ok_or_else(|| anyhow!("could not reserve a temporary configuration file"))?;

    let result = (|| -> Result<()> {
        // The replacement must keep the existing file's mode, so a private
        // `0600` config never becomes readable through its new inode. Apply it
        // before writing any content.
        #[cfg(unix)]
        if let Ok(metadata) = fs::metadata(path) {
            file.set_permissions(metadata.permissions())?;
        }
        file.write_all(output)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        crate::platform::atomic_replace_file(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Where + how an agent's shell hook is configured (docs/23). `file` is the JSON
/// config file inside `dir`; `event` is the hook key; `matcher` is an optional
/// group matcher (Codex reports `startup` and `resume` SessionStart sources).
pub(crate) struct HookSpec {
    pub(crate) dir: PathBuf,
    pub(crate) file: &'static str,
    pub(crate) event: &'static str,
    pub(crate) matcher: Option<&'static str>,
}

pub(crate) type ShellHookSpec = HookSpec;

pub(crate) fn install_shell_hook_with_spec(agent: &str, spec: ShellHookSpec) -> Result<PathBuf> {
    fs::create_dir_all(&spec.dir)?;
    let script = spec.dir.join("luvus-agent-hook.sh");
    let cfg_path = spec.dir.join(spec.file);
    let mut cfg: Value = match fs::read_to_string(&cfg_path) {
        Ok(contents) => serde_json::from_str(&contents)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(error.into()),
    };
    fs::write(&script, agent_hook_script(agent))?;
    set_executable(&script)?;
    register_hook(
        &mut cfg,
        spec.event,
        spec.matcher,
        &script.to_string_lossy(),
        None,
    );
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg)?)?;
    let _ = fs::remove_file(spec.dir.join("bohay-agent-hook.sh"));
    Ok(spec.dir)
}

/// The script a Windows PowerShell hook runs, next to the agent's config.
pub(crate) const POWERSHELL_HOOK_SCRIPT: &str = "luvus-agent-hook.ps1";

/// Agents run hook commands through a shell (Git Bash, cmd, or PowerShell),
/// and each one rewrites a raw or quoted Windows path that contains spaces,
/// backslashes, `$`, backticks, `%`, or apostrophes. The script path therefore
/// travels as a single-quoted PowerShell literal inside `-EncodedCommand`,
/// whose base64 text no shell can alter.
#[cfg(any(windows, test))]
pub(crate) fn powershell_hook_command(path: &str) -> String {
    let shell = crate::shell_syntax::ShellSyntax::PowerShell;
    let literal = shell.invoke(&shell.quote(path));
    let utf16: Vec<u8> = literal.encode_utf16().flat_map(u16::to_le_bytes).collect();
    format!(
        "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand {}",
        crate::base64_encode(&utf16)
    )
}

/// Decodes one standard base64 token, or returns `None` when it is not one.
pub(crate) fn decode_base64(token: &str) -> Option<Vec<u8>> {
    if token.is_empty() || !token.len().is_multiple_of(4) {
        return None;
    }
    let (mut bits, mut count) = (0u32, 0u32);
    let mut output = Vec::with_capacity(token.len() / 4 * 3);
    for byte in token.trim_end_matches('=').bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            output.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    Some(output)
}

/// The UTF-16LE text of each base64 token in a command, such as the script a
/// PowerShell `-EncodedCommand` runs.
pub(crate) fn encoded_command_texts(command: &str) -> impl Iterator<Item = String> + '_ {
    command.split_whitespace().filter_map(|token| {
        let bytes = decode_base64(token)?;
        let (pairs, remainder) = bytes.as_chunks::<2>();
        let units: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
        remainder
            .is_empty()
            .then(|| String::from_utf16(&units).ok())
            .flatten()
    })
}

/// Windows install for an agent whose hook command runs through a shell:
/// writes `script` as [`POWERSHELL_HOOK_SCRIPT`] and registers the encoded
/// PowerShell command under `spec.event` and each `(event, timeout)` in
/// `extra_events`. Earlier Luvus entries, including the raw `.sh` path that
/// no Windows shell could run, are replaced, and the old script is removed.
#[cfg(any(windows, test))]
pub(crate) fn install_powershell_hook(
    spec: &ShellHookSpec,
    script: &str,
    extra_events: &[(&str, Option<u64>)],
) -> Result<()> {
    let cfg_path = spec.dir.join(spec.file);
    let mut cfg: Value = match fs::read_to_string(&cfg_path) {
        Ok(contents) => serde_json::from_str(&contents)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(error.into()),
    };
    let command = powershell_hook_command_in(&spec.dir)?;
    register_hook(&mut cfg, spec.event, spec.matcher, &command, None);
    for (event, timeout_seconds) in extra_events {
        register_hook(&mut cfg, event, None, &command, *timeout_seconds);
    }
    fs::create_dir_all(&spec.dir)?;
    // Windows PowerShell 5.1 reads a script without a BOM in the ANSI code
    // page, which would garble a non-ASCII path the script embeds.
    fs::write(
        spec.dir.join(POWERSHELL_HOOK_SCRIPT),
        format!("\u{feff}{script}"),
    )?;
    fs::write(&cfg_path, serde_json::to_string_pretty(&cfg)?)?;
    let _ = fs::remove_file(spec.dir.join("luvus-agent-hook.sh"));
    let _ = fs::remove_file(spec.dir.join("bohay-agent-hook.sh"));
    Ok(())
}

/// Whether the PowerShell hook is installed: the script exists and every
/// event runs exactly the command this install writes. An older raw-path
/// entry does not count, so re-enabling the integration replaces it.
#[cfg(any(windows, test))]
pub(crate) fn powershell_hook_installed(spec: &ShellHookSpec, extra_events: &[&str]) -> bool {
    let Ok(command) = powershell_hook_command_in(&spec.dir) else {
        return false;
    };
    if !spec.dir.join(POWERSHELL_HOOK_SCRIPT).is_file() {
        return false;
    }
    let Ok(contents) = fs::read_to_string(spec.dir.join(spec.file)) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(&contents) else {
        return false;
    };
    std::iter::once(spec.event)
        .chain(extra_events.iter().copied())
        .all(|event| {
            value["hooks"][event]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|group| group["hooks"].as_array())
                .flatten()
                .any(|hook| hook["command"].as_str() == Some(command.as_str()))
        })
}

#[cfg(any(windows, test))]
fn powershell_hook_command_in(dir: &Path) -> Result<String> {
    let script = dir.join(POWERSHELL_HOOK_SCRIPT);
    let path = script
        .to_str()
        .ok_or_else(|| anyhow!("integration path is not valid Unicode"))?;
    Ok(powershell_hook_command(path))
}

pub fn agent_ids() -> impl ExactSizeIterator<Item = &'static str> + DoubleEndedIterator + Clone {
    crate::agent::registry::integrations()
        .iter()
        .map(|descriptor| descriptor.id)
}

pub fn agent_count() -> usize {
    crate::agent::registry::integrations().len()
}

pub fn agent_at(index: usize) -> Option<&'static str> {
    crate::agent::registry::integrations()
        .get(index)
        .map(|descriptor| descriptor.id)
}

fn operation(agent: &str) -> Option<crate::agent::types::IntegrationOperations> {
    crate::agent::registry::find(agent)?.integration
}

fn hook_operation(agent: &str) -> Option<fn() -> i32> {
    operation(agent)?.hook
}

/// Install the integration for `agent` (used by the Settings tab + CLI).
pub fn install(agent: &str) -> Result<()> {
    let operations = operation(agent).ok_or_else(|| anyhow!("no integration for {agent}"))?;
    (operations.install)()
}

/// Remove luvus's integration for `agent`. Deletes **only what `install` added** —
/// the `luvus-agent-hook.sh` script + luvus's hook entries (other entries and
/// the config file itself are left intact), or the opencode plugin file. **Never
/// touches the agent binary, its config, or its sessions.** Idempotent.
pub fn uninstall(agent: &str) -> Result<()> {
    let operations = operation(agent).ok_or_else(|| anyhow!("no integration for {agent}"))?;
    (operations.uninstall)()
}

/// Whether the integration is currently installed for `agent`.
pub fn is_installed(agent: &str) -> bool {
    operation(agent)
        .map(|operations| (operations.is_installed)())
        .unwrap_or(false)
}

pub(crate) fn uninstall_shell_hook(spec: ShellHookSpec, extra_events: &[&str]) -> Result<()> {
    let _ = fs::remove_file(spec.dir.join("luvus-agent-hook.sh"));
    let _ = fs::remove_file(spec.dir.join("bohay-agent-hook.sh"));
    let _ = fs::remove_file(spec.dir.join(POWERSHELL_HOOK_SCRIPT));
    let cfg_path = spec.dir.join(spec.file);
    if let Ok(contents) = fs::read_to_string(&cfg_path) {
        if let Ok(mut value) = serde_json::from_str::<Value>(&contents) {
            for event in std::iter::once(spec.event).chain(extra_events.iter().copied()) {
                if let Some(groups) = value
                    .get_mut("hooks")
                    .and_then(|hooks| hooks.get_mut(event))
                    .and_then(Value::as_array_mut)
                {
                    groups.retain(|group| !group_mentions_luvus(group));
                }
            }
            if let Ok(output) = serde_json::to_string_pretty(&value) {
                let _ = fs::write(&cfg_path, output);
            }
        }
    }
    Ok(())
}

pub(crate) fn shell_hook_installed(spec: ShellHookSpec, required_events: &[&str]) -> bool {
    let Ok(contents) = fs::read_to_string(spec.dir.join(spec.file)) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(&contents) else {
        return false;
    };
    std::iter::once(spec.event)
        .chain(required_events.iter().copied())
        .all(|event| {
            value
                .get("hooks")
                .and_then(|hooks| hooks.get(event))
                .and_then(Value::as_array)
                .map(|groups| groups.iter().any(group_mentions_luvus))
                .unwrap_or(false)
        })
}

/// Insert a command hook under `hooks.<event>` pointing at `script` (with an
/// optional group `matcher`), removing any prior luvus entry first.
pub(crate) fn register_hook(
    settings: &mut Value,
    event: &str,
    matcher: Option<&str>,
    script: &str,
    timeout_seconds: Option<u64>,
) {
    if !settings.is_object() {
        *settings = json!({});
    }
    let hooks = settings
        .as_object_mut()
        .unwrap()
        .entry("hooks")
        .or_insert_with(|| json!({}));
    if !hooks.is_object() {
        *hooks = json!({});
    }
    let session_start = hooks
        .as_object_mut()
        .unwrap()
        .entry(event.to_string())
        .or_insert_with(|| json!([]));
    if !session_start.is_array() {
        *session_start = json!([]);
    }
    let arr = session_start.as_array_mut().unwrap();
    // Drop any previous luvus entries (idempotent reinstall).
    arr.retain(|group| !group_mentions_luvus(group));
    let mut command = json!({ "type": "command", "command": script });
    if let Some(timeout_seconds) = timeout_seconds {
        command["timeout"] = json!(timeout_seconds);
    }
    let mut group = json!({ "hooks": [command] });
    if let Some(m) = matcher {
        group["matcher"] = json!(m);
    }
    arr.push(group);
}

pub(crate) fn group_mentions_luvus(group: &Value) -> bool {
    group
        .get("hooks")
        .and_then(|h| h.as_array())
        .map(|hs| {
            hs.iter().any(|h| {
                h.get("command")
                    .and_then(|c| c.as_str())
                    .map(command_mentions_luvus)
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

/// Whether a hook command runs a Luvus script, directly or, on Windows,
/// through the script path inside a PowerShell `-EncodedCommand`.
fn command_mentions_luvus(command: &str) -> bool {
    let names_script =
        |text: &str| text.contains("luvus-agent-hook") || text.contains("bohay-agent-hook");
    names_script(command) || encoded_command_texts(command).any(|text| names_script(&text))
}

#[cfg(unix)]
pub(crate) fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms)?;
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn set_executable(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests;
