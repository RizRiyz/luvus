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
mod tests {
    use super::*;

    /// The script Claude and Codex install on this platform.
    const CLAUDE_SCRIPT: &str = if cfg!(windows) {
        POWERSHELL_HOOK_SCRIPT
    } else {
        "luvus-agent-hook.sh"
    };

    fn kimi_entry_is_luvus(table: &toml_edit::Table) -> bool {
        table
            .get("command")
            .and_then(|value| value.as_str())
            .is_some_and(command_mentions_luvus)
    }

    fn omp_extension() -> &'static str {
        crate::agent::omp::extension_source()
    }

    #[test]
    fn internal_hook_dispatch_is_owned_by_the_agent_descriptor() {
        assert!(operation("antigravity")
            .and_then(|operations| operations.hook)
            .is_some());
        assert!(operation("letta")
            .and_then(|operations| operations.hook)
            .is_some());
        assert!(operation("devin")
            .and_then(|operations| operations.hook)
            .is_some());
        assert!(operation("agy")
            .and_then(|operations| operations.hook)
            .is_some());
        assert!(operation("claude")
            .and_then(|operations| operations.hook)
            .is_some());
    }

    #[test]
    fn atomic_json_write_replaces_complete_files_and_cleans_failed_temps() {
        let root = std::env::temp_dir().join(format!(
            "luvus-atomic-json-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let config = root.join("hooks.json");
        fs::write(&config, r#"{"existing":{"token":"keep"}}"#).unwrap();
        write_json_atomic(
            &config,
            &json!({"existing": {"token": "keep"}, "luvus": {"enabled": true}}),
        )
        .unwrap();
        let value: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(value["existing"]["token"], "keep");
        assert_eq!(value["luvus"]["enabled"], true);

        let blocked = root.join("blocked.json");
        fs::create_dir(&blocked).unwrap();
        assert!(write_json_atomic(&blocked, &json!({"never": "replace"})).is_err());
        assert!(blocked.is_dir());
        assert!(fs::read_dir(&root).unwrap().flatten().all(|entry| {
            !entry
                .file_name()
                .to_string_lossy()
                .contains(".blocked.json.luvus-")
        }));

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_keeps_the_replaced_file_mode() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "luvus-atomic-mode-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        for mode in [0o600, 0o640, 0o644] {
            let config = root.join(format!("config-{mode:o}.json"));
            fs::write(&config, "{}").unwrap();
            fs::set_permissions(&config, fs::Permissions::from_mode(mode)).unwrap();
            write_json_atomic(&config, &json!({"luvus": true})).unwrap();
            assert_eq!(
                fs::metadata(&config).unwrap().permissions().mode() & 0o777,
                mode
            );
        }

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn unsupported_agent_message_is_a_complete_localized_sentence() {
        let args = [
            "luvus".into(),
            "integration".into(),
            "install".into(),
            "mystery".into(),
        ];
        let context = crate::i18n::cli::Context::for_language(crate::i18n::cli::Language::Ja);
        let error = run(&args, context).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "未対応のエージェント：mystery（対応：{}）",
                agent_ids().collect::<Vec<_>>().join(", ")
            )
        );
    }

    #[test]
    fn install_writes_hook_and_settings() {
        let _env = crate::persist::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("luvus-claude-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        std::env::set_var("CLAUDE_CONFIG_DIR", &tmp);

        install("claude").unwrap();
        install("claude").unwrap(); // idempotent

        let script = tmp.join(CLAUDE_SCRIPT);
        assert!(script.exists());
        let body = fs::read_to_string(&script).unwrap();
        // Devin imports Claude-format hooks and marks its hook processes; the
        // script must bail on that marker and otherwise still report as claude.
        assert!(body.contains("DEVIN_PROJECT_DIR"), "devin guard");
        if cfg!(windows) {
            assert!(
                body.contains("integration hook claude"),
                "reports as claude"
            );
        } else {
            assert!(body.contains("--agent claude"), "reports as claude");
        }
        let settings: Value =
            serde_json::from_str(&fs::read_to_string(tmp.join("settings.json")).unwrap()).unwrap();
        // The exact command each platform's hook shell runs.
        let expected = if cfg!(windows) {
            powershell_hook_command(script.to_str().unwrap())
        } else {
            script.to_string_lossy().into_owned()
        };
        for event in ["SessionStart", "Notification", "Stop", "UserPromptSubmit"] {
            assert!(
                settings["hooks"][event]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|group| group["hooks"][0]["command"] == expected.as_str()),
                "{event} runs {expected}"
            );
        }
        let groups = settings["hooks"]["SessionStart"].as_array().unwrap();
        // Only one luvus entry despite installing twice.
        let count = groups.iter().filter(|g| group_mentions_luvus(g)).count();
        assert_eq!(count, 1);
        for event in ["Notification", "Stop", "UserPromptSubmit"] {
            let groups = settings["hooks"][event].as_array().unwrap();
            assert_eq!(
                groups
                    .iter()
                    .filter(|group| group_mentions_luvus(group))
                    .count(),
                1,
                "one Luvus {event} hook remains after an idempotent reinstall"
            );
        }
        assert!(is_installed("claude"));

        let mut incomplete = settings;
        incomplete["hooks"].as_object_mut().unwrap().remove("Stop");
        fs::write(
            tmp.join("settings.json"),
            serde_json::to_string_pretty(&incomplete).unwrap(),
        )
        .unwrap();
        assert!(
            !is_installed("claude"),
            "every required Claude hook must be present"
        );

        std::env::remove_var("CLAUDE_CONFIG_DIR");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn install_preserves_malformed_user_configs() {
        let _env = crate::persist::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!(
            "luvus-malformed-hooks-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let claude = root.join("claude");
        let kimi = root.join("kimi");
        fs::create_dir_all(&claude).unwrap();
        fs::create_dir_all(&kimi).unwrap();
        let invalid_json = "{ user config";
        let invalid_toml = "[user\nsecret = 'keep-me'";
        fs::write(claude.join("settings.json"), invalid_json).unwrap();
        fs::write(kimi.join("config.toml"), invalid_toml).unwrap();
        std::env::set_var("CLAUDE_CONFIG_DIR", &claude);
        std::env::set_var("KIMI_CODE_HOME", &kimi);

        assert!(install("claude").is_err());
        assert!(install("kimi").is_err());
        assert_eq!(
            fs::read_to_string(claude.join("settings.json")).unwrap(),
            invalid_json
        );
        assert_eq!(
            fs::read_to_string(kimi.join("config.toml")).unwrap(),
            invalid_toml
        );
        assert!(!claude.join("luvus-agent-hook.sh").exists());
        assert!(!claude.join(POWERSHELL_HOOK_SCRIPT).exists());
        assert!(!kimi.join("luvus-agent-hook.sh").exists());

        std::env::remove_var("CLAUDE_CONFIG_DIR");
        std::env::remove_var("KIMI_CODE_HOME");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn copilot_hook_registers_under_session_start_camelcase() {
        let _env = crate::persist::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("luvus-copilot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        std::env::set_var("LUVUS_COPILOT_DIR", &tmp);

        install("copilot").unwrap();
        install("copilot").unwrap(); // idempotent

        let script = fs::read_to_string(tmp.join("luvus-agent-hook.sh")).unwrap();
        assert!(script.contains("--agent copilot"), "reports as copilot");
        assert!(script.contains("DEVIN_PROJECT_DIR"), "shared devin guard");
        let settings: Value =
            serde_json::from_str(&fs::read_to_string(tmp.join("settings.json")).unwrap()).unwrap();
        // Copilot uses the camelCase event key (docs/23).
        let groups = settings["hooks"]["sessionStart"].as_array().unwrap();
        assert_eq!(groups.iter().filter(|g| group_mentions_luvus(g)).count(), 1);
        assert!(is_installed("copilot"));

        std::env::remove_var("LUVUS_COPILOT_DIR");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn installing_replaces_only_the_legacy_managed_hook() {
        let _env = crate::persist::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("luvus-legacy-hook-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("LUVUS_COPILOT_DIR", &tmp);
        fs::write(tmp.join("bohay-agent-hook.sh"), "old managed script").unwrap();
        fs::write(
            tmp.join("settings.json"),
            format!(
                r#"{{"keep":"yes","hooks":{{"sessionStart":[{{"hooks":[{{"type":"command","command":"{}/bohay-agent-hook.sh"}}]}},{{"hooks":[{{"type":"command","command":"echo user"}}]}}]}}}}"#,
                tmp.display()
            ),
        )
        .unwrap();

        install("copilot").unwrap();

        assert!(!tmp.join("bohay-agent-hook.sh").exists());
        assert!(tmp.join("luvus-agent-hook.sh").exists());
        let value: Value =
            serde_json::from_str(&fs::read_to_string(tmp.join("settings.json")).unwrap()).unwrap();
        assert_eq!(value["keep"], "yes");
        let groups = value["hooks"]["sessionStart"].as_array().unwrap();
        assert_eq!(
            groups
                .iter()
                .filter(|group| group_mentions_luvus(group))
                .count(),
            1
        );
        assert!(groups
            .iter()
            .any(|group| group.to_string().contains("echo user")));

        std::env::remove_var("LUVUS_COPILOT_DIR");
        let _ = fs::remove_dir_all(tmp);
    }

    #[test]
    fn uninstall_removes_only_luvuss_hook_not_the_agent_config() {
        let _env = crate::persist::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("luvus-uninst-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        std::env::set_var("CLAUDE_CONFIG_DIR", &tmp);
        fs::create_dir_all(&tmp).unwrap();
        // Pre-existing user config with an unrelated SessionStart hook + other keys.
        fs::write(
            tmp.join("settings.json"),
            r#"{"model":"opus","hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"echo mine"}]}]}}"#,
        )
        .unwrap();

        install("claude").unwrap();
        assert!(is_installed("claude"));
        assert!(tmp.join(CLAUDE_SCRIPT).exists());

        uninstall("claude").unwrap();
        assert!(!is_installed("claude"), "luvus hook removed");
        assert!(!tmp.join(CLAUDE_SCRIPT).exists(), "luvus script removed");
        // The user's own hook + other settings survive; the file is intact.
        let v: Value =
            serde_json::from_str(&fs::read_to_string(tmp.join("settings.json")).unwrap()).unwrap();
        assert_eq!(v["model"].as_str(), Some("opus"), "unrelated keys kept");
        let groups = v["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(groups.len(), 1, "the user's own hook is kept");
        assert!(!group_mentions_luvus(&groups[0]));

        // Idempotent: uninstalling again is a no-op, never errors.
        uninstall("claude").unwrap();

        std::env::remove_var("CLAUDE_CONFIG_DIR");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn uninstall_opencode_removes_the_plugin() {
        let _env = crate::persist::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-state/integration")
            .join(format!("luvus-uninst-oc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let old = std::env::var_os("XDG_CONFIG_HOME");
        let old_tui = std::env::var_os("OPENCODE_TUI_CONFIG");
        std::env::set_var("XDG_CONFIG_HOME", &tmp);
        std::env::remove_var("OPENCODE_TUI_CONFIG");
        install("opencode").unwrap();
        assert!(is_installed("opencode"));
        uninstall("opencode").unwrap();
        assert!(!is_installed("opencode"), "plugin removed");
        uninstall("opencode").unwrap(); // idempotent
        match old {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match old_tui {
            Some(value) => std::env::set_var("OPENCODE_TUI_CONFIG", value),
            None => std::env::remove_var("OPENCODE_TUI_CONFIG"),
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    /// The raw `.sh` path an earlier release registered is the working install
    /// on Unix, but it never ran on Windows. There it must show as not
    /// installed, so re-enabling replaces it, and a missing script must not
    /// count as installed either.
    #[test]
    fn codex_status_reports_a_raw_path_install_only_where_it_runs() {
        let _env = crate::persist::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("luvus-codex-legacy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("CODEX_HOME", &tmp);
        let raw = tmp.join("luvus-agent-hook.sh");
        fs::write(&raw, "old managed script").unwrap();
        let group = |matcher: Option<&str>| {
            let mut group =
                json!({"hooks": [{"type": "command", "command": raw.to_string_lossy()}]});
            if let Some(matcher) = matcher {
                group["matcher"] = json!(matcher);
            }
            group
        };
        fs::write(
            tmp.join("hooks.json"),
            serde_json::to_string_pretty(&json!({"hooks": {
                "SessionStart": [group(Some("startup|resume"))],
                "UserPromptSubmit": [group(None)],
            }}))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(is_installed("codex"), !cfg!(windows));

        install("codex").unwrap();
        assert!(is_installed("codex"));
        let script = tmp.join(CLAUDE_SCRIPT);
        if cfg!(windows) {
            assert!(!raw.exists(), "the raw-path script is replaced");
        }
        fs::remove_file(&script).unwrap();
        assert_eq!(
            is_installed("codex"),
            !cfg!(windows),
            "on Windows the PowerShell script must exist"
        );

        std::env::remove_var("CODEX_HOME");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn codex_hook_installs_start_and_prompt_session_reporting() {
        let _env = crate::persist::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("luvus-codex-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        std::env::set_var("CODEX_HOME", &tmp);

        install("codex").unwrap();
        install("codex").unwrap(); // idempotent

        let script = fs::read_to_string(tmp.join(CLAUDE_SCRIPT)).unwrap();
        assert!(
            script.contains("integration hook codex"),
            "the Codex adapter handles the payload"
        );
        // Codex writes `hooks.json` (not settings.json). Keep SessionStart for
        // immediate binding and UserPromptSubmit for Code mode fallbacks.
        let hooks: Value =
            serde_json::from_str(&fs::read_to_string(tmp.join("hooks.json")).unwrap()).unwrap();
        let start = hooks["hooks"]["SessionStart"].as_array().unwrap();
        let start_luvus: Vec<&Value> = start.iter().filter(|g| group_mentions_luvus(g)).collect();
        assert_eq!(start_luvus.len(), 1);
        assert_eq!(start_luvus[0]["matcher"].as_str(), Some("startup|resume"));
        let prompt = hooks["hooks"]["UserPromptSubmit"].as_array().unwrap();
        let prompt_luvus: Vec<&Value> = prompt.iter().filter(|g| group_mentions_luvus(g)).collect();
        assert_eq!(
            prompt_luvus.len(),
            1,
            "one prompt hook remains after an idempotent reinstall"
        );
        assert_eq!(
            prompt_luvus[0]["hooks"][0]["timeout"].as_u64(),
            Some(5),
            "prompt reporting has a bounded hook timeout"
        );
        let binary = std::env::current_exe().unwrap();
        assert!(
            script.contains(binary.to_str().unwrap()),
            "the hook calls the installing binary, not an inherited path that a \
             shared Codex server may have taken from another pane"
        );
        let expected = if cfg!(windows) {
            powershell_hook_command(tmp.join(CLAUDE_SCRIPT).to_str().unwrap())
        } else {
            tmp.join(CLAUDE_SCRIPT).to_string_lossy().into_owned()
        };
        assert_eq!(start_luvus[0]["hooks"][0]["command"], expected.as_str());
        assert_eq!(prompt_luvus[0]["hooks"][0]["command"], expected.as_str());
        assert!(is_installed("codex"));

        uninstall("codex").unwrap();
        assert!(!is_installed("codex"));
        assert!(!tmp.join(CLAUDE_SCRIPT).exists());
        let after: Value =
            serde_json::from_str(&fs::read_to_string(tmp.join("hooks.json")).unwrap()).unwrap();
        for event in ["SessionStart", "UserPromptSubmit"] {
            assert!(
                after["hooks"][event]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|group| !group_mentions_luvus(group)),
                "uninstall removes only Luvus's {event} hook"
            );
        }

        std::env::remove_var("CODEX_HOME");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn kimi_hook_preserves_config_and_is_reversible() {
        let _env = crate::persist::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("luvus-kimi-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("KIMI_CODE_HOME", &tmp);
        // Pre-existing config with a secret + a comment + the user's own hook.
        fs::write(
            tmp.join("config.toml"),
            "# my kimi config\ndefault_model = \"kimi-code/k3\"\n\n\
             [providers.\"managed:kimi-code\"]\napi_key = \"sk-secret-123\"\n\n\
             [[hooks]]\nevent = \"PreToolUse\"\ncommand = \"echo mine\"\n",
        )
        .unwrap();

        install("kimi").unwrap();
        install("kimi").unwrap(); // idempotent
        assert!(is_installed("kimi"));
        // Kimi Code runs hooks through cmd.exe on Windows and sh elsewhere.
        let script = tmp.join(if cfg!(windows) {
            POWERSHELL_HOOK_SCRIPT
        } else {
            "luvus-agent-hook.sh"
        });
        assert!(script.exists());
        let expected = if cfg!(windows) {
            powershell_hook_command(script.to_str().unwrap())
        } else {
            script.to_string_lossy().into_owned()
        };

        let after = fs::read_to_string(tmp.join("config.toml")).unwrap();
        // The secret, comment, and user's own hook all survive the edit.
        assert!(after.contains("sk-secret-123"), "api key preserved");
        assert!(after.contains("# my kimi config"), "comment preserved");
        assert!(after.contains("echo mine"), "user's own hook kept");
        // Our three events landed exactly once each despite installing twice.
        let doc: toml_edit::DocumentMut = after.parse().unwrap();
        let hooks = doc["hooks"].as_array_of_tables().unwrap();
        let luvus = hooks.iter().filter(|t| kimi_entry_is_luvus(t)).count();
        assert_eq!(luvus, 3, "SessionStart + Notification + Stop, no dupes");
        for event in ["SessionStart", "Notification", "Stop"] {
            assert!(
                hooks.iter().any(|t| {
                    t.get("event").and_then(|v| v.as_str()) == Some(event)
                        && t.get("command").and_then(|v| v.as_str()) == Some(expected.as_str())
                }),
                "{event} runs {expected}"
            );
        }
        let sess = hooks
            .iter()
            .find(|t| t.get("event").and_then(|v| v.as_str()) == Some("SessionStart"))
            .unwrap();
        assert_eq!(sess["matcher"].as_str(), Some("startup|resume"));

        uninstall("kimi").unwrap();
        assert!(!is_installed("kimi"), "luvus hooks removed");
        assert!(!tmp.join("luvus-agent-hook.sh").exists());
        assert!(!tmp.join(POWERSHELL_HOOK_SCRIPT).exists());
        let cleaned = fs::read_to_string(tmp.join("config.toml")).unwrap();
        assert!(cleaned.contains("sk-secret-123"), "secret still intact");
        assert!(cleaned.contains("echo mine"), "user's hook still intact");
        let doc: toml_edit::DocumentMut = cleaned.parse().unwrap();
        let hooks = doc["hooks"].as_array_of_tables().unwrap();
        assert_eq!(hooks.len(), 1, "only the user's hook remains");
        assert!(!hooks.iter().any(kimi_entry_is_luvus));
        uninstall("kimi").unwrap(); // idempotent

        std::env::remove_var("KIMI_CODE_HOME");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn grok_hook_is_a_standalone_json_file() {
        let _env = crate::persist::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("luvus-grok-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        std::env::set_var("GROK_HOME", &tmp);
        // A pre-existing user hook in the same dir must survive install/uninstall.
        let hooks = tmp.join("hooks");
        fs::create_dir_all(&hooks).unwrap();
        fs::write(hooks.join("mine.json"), r#"{"hooks":{}}"#).unwrap();
        // And the auth config must never be touched.
        fs::write(tmp.join("config.toml"), "[auth]\nkey = \"secret\"\n").unwrap();

        install("grok").unwrap();
        install("grok").unwrap(); // idempotent — it's our own file, just overwritten
        assert!(is_installed("grok"));
        assert!(hooks.join("luvus-agent-hook.sh").exists());

        // Claude-compatible shape, our four events, the shared script.
        let v: Value =
            serde_json::from_str(&fs::read_to_string(hooks.join("luvus.json")).unwrap()).unwrap();
        for evt in ["SessionStart", "Notification", "Stop", "SubagentStop"] {
            let groups = v["hooks"][evt].as_array().unwrap();
            assert!(groups.iter().any(group_mentions_luvus), "{evt} registered");
        }

        uninstall("grok").unwrap();
        assert!(!is_installed("grok"), "luvus.json removed");
        assert!(!hooks.join("luvus-agent-hook.sh").exists());
        // The user's own hook and the auth config are untouched throughout.
        assert!(hooks.join("mine.json").exists(), "user hook kept");
        assert!(
            fs::read_to_string(tmp.join("config.toml"))
                .unwrap()
                .contains("secret"),
            "auth config never touched"
        );
        uninstall("grok").unwrap(); // idempotent

        std::env::remove_var("GROK_HOME");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn opencode_installs_the_current_v2_cli_plugin_without_touching_neighbors() {
        let _env = crate::persist::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-state/integration")
            .join(format!("luvus-opencode-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let old = std::env::var_os("XDG_CONFIG_HOME");
        let old_tui = std::env::var_os("OPENCODE_TUI_CONFIG");
        std::env::set_var("XDG_CONFIG_HOME", &tmp);
        std::env::remove_var("OPENCODE_TUI_CONFIG");
        // Make the no-binary fallback deterministic even on a maintainer host
        // that still has OpenCode V1 installed.
        crate::agent::opencode::without_binary_probe(|| install("opencode")).unwrap();
        let plugin = tmp.join("opencode/luvus-v2/tui.js");
        let js = fs::read_to_string(&plugin).unwrap();
        assert!(js.contains("session.updated"), "hooks the session event");
        assert!(js.contains("pane.report_session"), "reports the session");
        assert!(
            js.contains("pane.release_session"),
            "releases old ownership"
        );
        assert!(
            js.contains("net.createConnection"),
            "uses direct bounded local transport"
        );
        assert!(!js.contains("child_process"));
        assert!(js.contains("opencode"));
        assert!(is_installed("opencode"));

        match old {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match old_tui {
            Some(value) => std::env::set_var("OPENCODE_TUI_CONFIG", value),
            None => std::env::remove_var("OPENCODE_TUI_CONFIG"),
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn omp_install_writes_extension_and_is_idempotent() {
        let _env = crate::persist::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("luvus-omp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let saved_home = std::env::var_os("HOME");
        let saved_userprofile = std::env::var_os("USERPROFILE");
        let omp_vars = [
            "OMP_PROFILE",
            "PI_PROFILE",
            "PI_CONFIG_DIR",
            "PI_CODING_AGENT_DIR",
            "PI_CODING_AGENT_SESSION_DIR",
            "XDG_DATA_HOME",
        ];
        let saved_omp_vars: Vec<_> = omp_vars
            .iter()
            .map(|key| (*key, std::env::var_os(key)))
            .collect();
        std::env::set_var("HOME", &tmp);
        std::env::set_var("USERPROFILE", &tmp);
        for key in omp_vars {
            std::env::remove_var(key);
        }

        crate::agent::omp::install_extension().unwrap();
        crate::agent::omp::install_extension().unwrap(); // idempotent

        let ext = tmp
            .join(".omp")
            .join("agent")
            .join("extensions")
            .join("luvus.ts");
        assert!(ext.exists(), "luvus.ts dropped in the omp extensions dir");
        // A user-installed factory in the same directory must survive.
        let sibling = tmp
            .join(".omp")
            .join("agent")
            .join("extensions")
            .join("mine.ts");
        fs::write(&sibling, "export default () => {}").unwrap();

        crate::agent::omp::install_extension().unwrap();
        assert!(sibling.exists(), "unrelated omp extension preserved");
        assert!(is_installed("omp"));

        uninstall("omp").unwrap();
        assert!(!is_installed("omp"), "luvus.ts removed");
        assert!(sibling.exists(), "unrelated omp extension still preserved");
        uninstall("omp").unwrap(); // idempotent

        match saved_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match saved_userprofile {
            Some(v) => std::env::set_var("USERPROFILE", v),
            None => std::env::remove_var("USERPROFILE"),
        }
        for (key, value) in saved_omp_vars {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn omp_install_accepts_pi_spelling_only_as_separate_agent() {
        // omp and pi are different agents. `install("pi")` must NOT install the
        // OMP extension — pi has no hook integration, so the request errors.
        assert!(install("pi").is_err(), "pi is not omp; no alias");
        assert!(!agent_ids().any(|agent| agent == "pi"));
    }

    #[test]
    fn omp_extension_source_is_syntactically_valid_typescript() {
        // Rust CI embeds the extension as text and never type-checks it, so
        // validate the generated file with Node's parser (available on every
        // GitHub runner). `node --check` parses the source without executing
        // it; a missing identifier or syntax error fails the build.
        let node = std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join(if cfg!(windows) { "node.exe" } else { "node" }))
                .find(|candidate| candidate.is_file())
        });
        let Some(node) = node else {
            return; // node not installed locally — CI runners always have it
        };
        let dir = std::env::temp_dir().join(format!("luvus-omp-parse-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("luvus.mts"); // .mts: parsed as an ES module
        fs::write(&path, omp_extension()).unwrap();
        let output = std::process::Command::new(node)
            .args(["--check", "--experimental-strip-types"])
            .arg(&path)
            .output()
            .expect("node --check should spawn");
        let _ = fs::remove_dir_all(&dir);
        assert!(
            output.status.success(),
            "generated omp extension failed to parse: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn omp_extension_reports_authoritative_root_state_transitions() {
        let node = std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join(if cfg!(windows) { "node.exe" } else { "node" }))
                .find(|candidate| candidate.is_file())
        });
        let Some(node) = node else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("luvus-omp-events-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let extension = dir.join("luvus.mts");
        let harness = dir.join("harness.mjs");
        fs::write(&extension, omp_extension()).unwrap();
        fs::write(
            &harness,
            r#"
import { pathToFileURL } from "node:url";

process.env.LUVUS_ENV = "1";
process.env.LUVUS_PANE_ID = "7";
process.env.LUVUS_SOCKET_PATH = "/isolated/luvus.sock";
process.env.LUVUS_BIN_PATH = "/opt/luvus";

const handlers = new Map();
const calls = [];
const pi = {
  on(name, handler) { handlers.set(name, handler); },
  async exec(bin, args) {
    calls.push({ bin, args });
    return { stdout: "", stderr: "", code: 0, killed: false };
  },
};
const extension = await import(pathToFileURL(process.argv[2]).href);
extension.default(pi);
const root = { hasUI: true, sessionManager: { getSessionId: () => "session-1" } };
const child = { hasUI: false, sessionManager: { getSessionId: () => "child" } };
const emit = async (name, event, ctx = root) => {
  const result = handlers.get(name)?.(event, ctx);
  if (result && typeof result.then === "function") await result;
};

await emit("session_start", {});
await emit("agent_start", {});
await emit("tool_approval_requested", { toolCallId: "a", toolName: "bash", reason: "approve" });
await emit("tool_approval_resolved", { toolCallId: "a", toolName: "bash", approved: true });
await emit("tool_execution_start", { toolCallId: "q", toolName: "ask", args: { questions: [{ question: "choose" }] } });
await emit("tool_execution_end", { toolCallId: "q", toolName: "ask", result: {}, isError: false });
await emit("tool_approval_requested", { toolCallId: "child", toolName: "bash" }, child);
await emit("session_stop", {});
await emit("session_shutdown", {});
console.log(JSON.stringify(calls));
"#,
        )
        .unwrap();
        let output = std::process::Command::new(node)
            .arg("--experimental-strip-types")
            .arg(&harness)
            .arg(&extension)
            .output()
            .expect("OMP extension harness should spawn");
        let _ = fs::remove_dir_all(&dir);
        assert!(
            output.status.success(),
            "OMP extension harness failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let calls: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(calls.len(), 11, "child-session events must be ignored");
        assert!(calls.iter().all(|call| call["bin"] == "/opt/luvus"));

        let reports: Vec<_> = calls
            .iter()
            .filter_map(|call| {
                let args = call["args"].as_array()?;
                (args.first()? == "agent" && args.get(1)? == "report").then_some(args)
            })
            .collect();
        let statuses: Vec<_> = reports
            .iter()
            .map(|args| {
                let at = args.iter().position(|arg| arg == "--status").unwrap();
                args[at + 1].as_str().unwrap()
            })
            .collect();
        assert_eq!(
            statuses,
            ["idle", "working", "blocked", "working", "blocked", "working", "done"]
        );
        for args in reports {
            assert_eq!(args[2], "7");
            assert!(args.iter().any(|arg| arg == "--sequence"));
            assert!(args.iter().any(|arg| arg == "--ttl"));
            let session = args.iter().position(|arg| arg == "--session").unwrap();
            assert_eq!(args[session + 1], "session-1");
        }
        let last = calls.last().unwrap()["args"].as_array().unwrap();
        assert_eq!(last[0], "agent");
        assert_eq!(last[1], "release");
        assert_eq!(last[2], "7");
    }

    #[test]
    fn omp_extension_registers_only_documented_events_and_reports_via_cli() {
        // Every pi.on(...) registration must name an event from omp's public
        // ExtensionAPI catalog (docs/extension-authoring), and all reports go
        // through the luvus CLI so routing follows LUVUS_SOCKET_PATH exactly.
        const DOCUMENTED_EVENTS: &[&str] = &[
            "resources_discover",
            "session_start",
            "session_before_switch",
            "session_switch",
            "session_before_branch",
            "session_branch",
            "session_before_compact",
            "session.compacting",
            "session_compact",
            "session_before_tree",
            "session_tree",
            "session_shutdown",
            "input",
            "before_agent_start",
            "before_provider_request",
            "after_provider_response",
            "context",
            "agent_start",
            "agent_end",
            "session_stop",
            "turn_start",
            "turn_end",
            "message_start",
            "message_update",
            "message_end",
            "tool_call",
            "tool_result",
            "tool_execution_start",
            "tool_execution_update",
            "tool_execution_end",
            "tool_approval_requested",
            "tool_approval_resolved",
            "user_bash",
            "user_python",
            "mcp_notification",
            "auto_compaction_start",
            "auto_compaction_end",
            "auto_retry_start",
            "auto_retry_end",
            "retry_fallback_applied",
            "retry_fallback_succeeded",
            "ttsr_triggered",
            "todo_reminder",
            "goal_updated",
            "credential_disabled",
        ];
        let extension = omp_extension();
        for capture in extension.match_indices("pi.on(\"") {
            let start = capture.0 + "pi.on(\"".len();
            let rest = &extension[start..];
            let end = rest.find('"').expect("unterminated event name");
            let event = &rest[..end];
            assert!(
                DOCUMENTED_EVENTS.contains(&event),
                "`{event}` is not in omp's documented ExtensionAPI event list"
            );
        }
        // Root completion comes only from session_stop — never agent_end or
        // turn_end, which child subagent sessions also emit.
        assert!(extension.contains("pi.on(\"session_stop\""));
        assert!(
            !extension.contains("pi.on(\"agent_end\"") && !extension.contains("pi.on(\"turn_end\""),
            "child sessions forward agent_end/turn_end; reporting Stop from \
             them would mark the root pane done when a subagent finishes"
        );
        // The omp loader accepts a module-as-function or module.default; a
        // named-only export is skipped at load. This is the real load
        // contract — node --check cannot catch it.
        assert!(
            extension.contains("export default createLuvusExtension"),
            "the extension must keep its default export or omp never loads it"
        );
        // A file path is not a session id: the session-file fallback must
        // stay gone (safe_id() rejects `\\` on Windows, so a path would
        // silently break resume there).
        assert!(
            !extension.contains("getSessionFile"),
            "sessionRef must not fall back to a file path"
        );
        // OMP uses Luvus's authoritative state channel, including ordering and
        // TTL, while keeping exact native session ids for resume.
        assert!(
            extension.contains("\"agent\",") && extension.contains("\"report\","),
            "state must use the validated agent report API"
        );
        assert!(
            extension.contains("--sequence")
                && extension.contains("--ttl")
                && extension.contains("--session"),
            "reports must be ordered, expiring, and resume-aware"
        );
        for status in ["idle", "working", "blocked", "done"] {
            assert!(extension.contains(status), "missing `{status}` state");
        }
        assert!(extension.contains("pi.on(\"tool_approval_resolved\""));
        assert!(extension.contains("pi.on(\"tool_execution_end\""));
        assert!(extension.contains("\"release\""));
        // Reports route through the exact-session CLI, not pipe discovery.
        assert!(extension.contains("LUVUS_BIN_PATH"));
        assert!(
            !extension.contains("readdirSync")
                && !extension.contains("node:net")
                && !extension.contains("createConnection")
                && !extension.contains("\\\\.\\pipe\\"),
            "no named-pipe enumeration: reports must target the inherited \
             session socket via the luvus CLI"
        );
    }

    /// The hook script, run for real: a Claude `SessionStart` payload reaches
    /// `luvus pane report --agent claude`, and the same payload under Devin's
    /// hook environment reports nothing, so a Devin pane can never be persisted
    /// as Claude. Needs bash and python3, exactly like the script itself.
    #[cfg(unix)]
    #[test]
    fn hook_script_reports_claude_but_never_a_devin_host() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};

        let _env = crate::persist::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let have = |bin: &str| {
            Command::new("sh")
                .args(["-c", &format!("command -v {bin} >/dev/null 2>&1")])
                .status()
                .is_ok_and(|status| status.success())
        };
        if !have("bash") || !have("python3") {
            eprintln!("skipping: the hook script needs bash and python3");
            return;
        }

        let tmp = std::env::temp_dir().join(format!("luvus-hook-run-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let script = tmp.join("luvus-agent-hook.sh");
        fs::write(&script, agent_hook_script("claude")).unwrap();
        // A stand-in `luvus` that records its argv instead of talking to a socket.
        let log = tmp.join("calls.log");
        let fake = tmp.join("luvus");
        fs::write(
            &fake,
            format!(
                "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" >> '{}'\n",
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

        let run = |devin_host: bool, payload: &[u8]| -> String {
            let _ = fs::remove_file(&log);
            let mut cmd = Command::new("bash");
            cmd.arg(&script)
                .env("LUVUS_ENV", "1")
                .env("LUVUS_SOCKET_PATH", tmp.join("sock"))
                .env("LUVUS_BIN_PATH", &fake)
                .env_remove("DEVIN_PROJECT_DIR")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if devin_host {
                cmd.env("DEVIN_PROJECT_DIR", "/work/project");
            }
            let mut child = cmd.spawn().unwrap();
            // A Devin host exits before reading stdin, so its end of the pipe
            // can already be closed when the payload is written: a broken pipe
            // is that skip working, not a failure.
            if let Err(error) = child.stdin.take().unwrap().write_all(payload) {
                assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe, "{error}");
            }
            assert!(child.wait().unwrap().success());
            fs::read_to_string(&log).unwrap_or_default()
        };

        let session_start = br#"{"hook_event_name":"SessionStart","session_id":"abc-123"}"#;
        assert_eq!(
            run(false, session_start).trim(),
            "pane report --agent claude --session abc-123",
            "a Claude payload is reported as claude"
        );
        assert_eq!(
            run(true, session_start),
            "",
            "a Devin host is never reported"
        );
        assert_eq!(
            run(false, br#"{"hook_event_name":"Notification","notification_type":"idle_prompt","message":"Waiting for input"}"#).trim(),
            "pane report-event --agent claude --kind Notification --message Waiting for input --notification-type idle_prompt",
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    /// A home directory with a space, like `C:\Users\Jane Doe`, whose raw
    /// path Git Bash and cmd.exe split into two words.
    const SPACED_DIR: &str = "Jane Doe $HOME `x c'd %PATH%";

    #[test]
    fn powershell_hook_command_keeps_a_spaced_windows_path_literal() {
        let command = powershell_hook_command(&format!(
            r"C:\Users\{SPACED_DIR}\.claude\{POWERSHELL_HOOK_SCRIPT}"
        ));
        let (prefix, _) = command.rsplit_once(' ').unwrap();
        assert_eq!(
            prefix,
            "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand"
        );
        assert!(command
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b" .-+/=".contains(&byte)));
        assert_eq!(
            encoded_command_texts(&command).collect::<Vec<_>>(),
            [r"& 'C:\Users\Jane Doe $HOME `x c''d %PATH%\.claude\luvus-agent-hook.ps1'"]
        );
        assert!(command_mentions_luvus(&command));
        // Another tool's encoded hook, like the ones Orca installs, is not ours.
        let foreign: Vec<u8> = r"& 'C:\tools\other-hook.ps1'"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert!(!command_mentions_luvus(&format!(
            "powershell.exe -NoProfile -EncodedCommand {}",
            crate::base64_encode(&foreign)
        )));
    }

    /// An install from before the Windows fix registered the raw `.sh` path,
    /// which never ran. Installing again replaces exactly those entries, keeps
    /// every other hook and setting, and uninstall removes only Luvus's part.
    #[test]
    fn powershell_hook_replaces_raw_path_installs_and_uninstalls_surgically() {
        let tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-state/integration")
            .join(format!("powershell-hook-{}", std::process::id()))
            .join(SPACED_DIR);
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let spec = || HookSpec {
            dir: tmp.clone(),
            file: "settings.json",
            event: "SessionStart",
            matcher: Some("startup|resume"),
        };
        let extra = ["Stop", "UserPromptSubmit"];
        let old_script = tmp.join("luvus-agent-hook.sh");
        fs::write(&old_script, "old managed script").unwrap();
        let raw = old_script.to_string_lossy().into_owned();
        let user = |event: &str| json!({"hooks": [{"type": "command", "command": format!("orca hook {event}")}]});
        let luvus = |command: &str| json!({"hooks": [{"type": "command", "command": command}]});
        let original = json!({
            "model": "opus",
            "env": {"TOKEN": "keep"},
            "hooks": {
                "SessionStart": [user("SessionStart"), luvus(&raw)],
                "Stop": [luvus(&raw), user("Stop")],
                "PreToolUse": [user("PreToolUse")],
            },
        });
        fs::write(
            tmp.join("settings.json"),
            serde_json::to_string_pretty(&original).unwrap(),
        )
        .unwrap();
        assert!(
            !powershell_hook_installed(&spec(), &extra),
            "a raw-path install is reported as not installed, so it gets replaced"
        );

        let events = [("Stop", None), ("UserPromptSubmit", Some(5))];
        install_powershell_hook(&spec(), "managed script", &events).unwrap();
        install_powershell_hook(&spec(), "managed script", &events).unwrap();

        let command = powershell_hook_command(tmp.join(POWERSHELL_HOOK_SCRIPT).to_str().unwrap());
        assert!(powershell_hook_installed(&spec(), &extra));
        assert!(
            !old_script.exists(),
            "the script no shell could run is gone"
        );
        assert_eq!(
            fs::read(tmp.join(POWERSHELL_HOOK_SCRIPT)).unwrap(),
            b"\xef\xbb\xbfmanaged script",
            "the script starts with a UTF-8 BOM for Windows PowerShell 5.1"
        );
        let value: Value =
            serde_json::from_str(&fs::read_to_string(tmp.join("settings.json")).unwrap()).unwrap();
        assert_eq!(value["model"], "opus");
        assert_eq!(value["env"], original["env"]);
        assert_eq!(
            value["hooks"]["PreToolUse"],
            original["hooks"]["PreToolUse"]
        );
        let mut start = luvus(&command);
        start["matcher"] = json!("startup|resume");
        let mut prompt = luvus(&command);
        prompt["hooks"][0]["timeout"] = json!(5);
        assert_eq!(
            value["hooks"]["SessionStart"],
            json!([user("SessionStart"), start])
        );
        assert_eq!(
            value["hooks"]["Stop"],
            json!([user("Stop"), luvus(&command)])
        );
        assert_eq!(value["hooks"]["UserPromptSubmit"], json!([prompt]));

        uninstall_shell_hook(spec(), &extra).unwrap();
        uninstall_shell_hook(spec(), &extra).unwrap();
        assert!(!powershell_hook_installed(&spec(), &extra));
        assert!(!tmp.join(POWERSHELL_HOOK_SCRIPT).exists());
        let value: Value =
            serde_json::from_str(&fs::read_to_string(tmp.join("settings.json")).unwrap()).unwrap();
        assert_eq!(value["model"], "opus");
        assert_eq!(value["env"], original["env"]);
        assert_eq!(
            value["hooks"]["SessionStart"],
            json!([user("SessionStart")])
        );
        assert_eq!(value["hooks"]["Stop"], json!([user("Stop")]));
        assert_eq!(value["hooks"]["UserPromptSubmit"], json!([]));
        assert_eq!(
            value["hooks"]["PreToolUse"],
            original["hooks"]["PreToolUse"]
        );

        let _ = fs::remove_dir_all(tmp.parent().unwrap());
    }

    #[test]
    fn powershell_hook_refuses_a_malformed_config_unchanged() {
        let tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-state/integration")
            .join(format!("powershell-malformed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("hooks.json"), "{ user config").unwrap();
        let spec = HookSpec {
            dir: tmp.clone(),
            file: "hooks.json",
            event: "SessionStart",
            matcher: None,
        };
        assert!(install_powershell_hook(&spec, "managed script", &[]).is_err());
        assert_eq!(
            fs::read_to_string(tmp.join("hooks.json")).unwrap(),
            "{ user config"
        );
        assert!(!tmp.join(POWERSHELL_HOOK_SCRIPT).exists());
        let _ = fs::remove_dir_all(tmp);
    }

    /// Runs the installed Windows command for real, the way each agent does:
    /// Claude Code through Git Bash, Codex as `cmd.exe /C`. The script sits
    /// under a directory with a space and shell metacharacters, and must hand
    /// the hook payload on stdin to the native program it starts, as the real
    /// script does with `luvus integration hook`.
    #[cfg(windows)]
    #[test]
    fn windows_hook_command_runs_under_git_bash_and_cmd_with_a_spaced_home() {
        use std::process::{Command, Stdio};

        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-state/integration")
            .join(format!("windows-shells-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let directory = root.join(SPACED_DIR).join(".claude");
        fs::create_dir_all(&directory).unwrap();
        let received = root.join("received.txt");
        let sort =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\sort.exe");
        let script = directory.join(POWERSHELL_HOOK_SCRIPT);
        let literal = |path: &Path| format!("'{}'", path.display().to_string().replace('\'', "''"));
        fs::write(
            &script,
            format!("& {} /O {}\nexit 0\n", literal(&sort), literal(&received)),
        )
        .unwrap();
        let command = powershell_hook_command(script.to_str().unwrap());
        let payload = r#"{"hook_event_name":"SessionStart","session_id":"quote-check"}"#;

        let mut shells: Vec<(PathBuf, Vec<&str>)> = vec![("cmd.exe".into(), vec!["/C"])];
        let bash = std::env::var_os("ProgramFiles")
            .map(|dir| PathBuf::from(dir).join(r"Git\bin\bash.exe"))
            .filter(|bash| bash.is_file());
        match bash {
            Some(bash) => shells.push((bash, vec!["-c"])),
            None => eprintln!("Git Bash not found; checking cmd.exe only"),
        }
        for (shell, args) in shells {
            let _ = fs::remove_file(&received);
            let mut child = Command::new(&shell)
                .args(&args)
                .arg(&command)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(payload.as_bytes())
                .unwrap();
            assert!(child.wait().unwrap().success(), "{}", shell.display());
            assert_eq!(
                fs::read_to_string(&received).unwrap_or_default().trim_end(),
                payload,
                "{}",
                shell.display()
            );
        }
        let _ = fs::remove_dir_all(root);
    }

    /// The Codex script embeds the installing binary's path. Windows
    /// PowerShell 5.1 reads a script without a BOM in the ANSI code page, so
    /// a path such as `C:\Users\José\…` must survive the installed script.
    #[cfg(windows)]
    #[test]
    fn windows_hook_script_keeps_a_non_ascii_path_literal() {
        use std::process::Command;

        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/test-state/integration")
            .join(format!("windows-non-ascii-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dir = root.join("José Ñandú").join(".codex");
        fs::create_dir_all(&dir).unwrap();
        let received = dir.join("received.txt");
        let spec = HookSpec {
            dir: dir.clone(),
            file: "hooks.json",
            event: "SessionStart",
            matcher: None,
        };
        let script = format!(
            "[IO.File]::WriteAllText('{}', 'ok')\nexit 0\n",
            received.display().to_string().replace('\'', "''")
        );
        install_powershell_hook(&spec, &script, &[]).unwrap();
        let command = powershell_hook_command(dir.join(POWERSHELL_HOOK_SCRIPT).to_str().unwrap());

        let status = Command::new("cmd.exe")
            .args(["/C", &command])
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(fs::read_to_string(&received).unwrap(), "ok");
        let _ = fs::remove_dir_all(root);
    }
}
