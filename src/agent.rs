//! Agent session discovery & resume.
//!
//! luvus resumes an agent's *native* session after a restart by discovering its
//! session id straight from the agent's own on-disk store, keyed by the pane's
//! working directory — so Claude Code and Copilot resume with zero setup (no
//! hooks required). The optional `luvus integration install` hook still works
//! and takes precedence when present (it knows the exact session of a pane).
//!
//! Every compiled-in agent owns an immutable descriptor in
//! `src/agent/<agent>/`; [`registry`] is the single native-capability registry.
//! Keep agent-specific paths, parsing, commands, and integrations in that
//! adapter while callers use this facade. See `AGENTS.md` and the public
//! Adding Agent Support guide before extending the registry.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::shell_syntax::ShellSyntax;

pub(crate) mod aider;
pub(crate) mod amp;
pub(crate) mod antigravity;
pub(crate) mod arc_studio;
pub(crate) mod claude;
pub(crate) mod codex;
pub(crate) mod copilot;
pub(crate) mod cursor;
pub(crate) mod devin;
pub(crate) mod droid;
pub(crate) mod fx;
pub(crate) mod gemini;
pub(crate) mod grok;
pub(crate) mod hermes;
pub(crate) mod kilo;
pub(crate) mod kimi;
pub(crate) mod kiro;
pub(crate) mod letta;
pub(crate) mod muse;
pub(crate) mod omp;
pub(crate) mod opencode;
pub(crate) mod pi;
pub(crate) mod qwen;
pub(crate) mod registry;
pub(crate) mod shared;
pub(crate) mod types;
mod usage;
pub use usage::{session_mtime, session_usage, supports_session_usage};

/// A resumable agent session discovered on disk.
#[derive(Clone)]
pub struct SessionInfo {
    pub agent: String,
    pub session_id: String,
    pub cwd: PathBuf,
    pub updated: SystemTime,
}

/// Resolve an agent name (normalizing known aliases) to its native session
/// operations.
fn source(agent: &str) -> Option<&'static types::SessionOperations> {
    registry::find(agent)?.sessions.as_ref()
}

/// Agents whose native session luvus knows how to resume.
pub fn is_resumable(agent: &str) -> bool {
    source(agent).is_some()
}

/// The most recently active resumable sessions across known agents, newest
/// first, at most one per `(agent, cwd)`, capped at `limit`. Used to populate
/// the AGENTS sidebar with sessions you can reopen.
pub fn recent_sessions(limit: usize) -> Vec<SessionInfo> {
    let mut out = Vec::new();
    for descriptor in registry::descriptors() {
        if let Some(d) = descriptor
            .sessions
            .as_ref()
            .and_then(|ops| ops.discovery.as_ref())
        {
            out.extend((d.recent)(&(d.base)(), limit));
        }
    }
    out.sort_by_key(|s| std::cmp::Reverse(s.updated));
    let mut seen = std::collections::HashSet::new();
    out.retain(|s| seen.insert((s.agent.clone(), s.cwd.clone())));
    out.truncate(limit);
    out
}

/// The most recent native session id for `agent` running in `cwd`, discovered
/// from the agent's on-disk store. `None` if there is nothing to resume or the
/// agent isn't one we can introspect.
pub fn latest_session(agent: &str, cwd: &Path) -> Option<String> {
    let d = source(agent)?.discovery.as_ref()?;
    (d.latest)(&(d.base)(), cwd)
}

/// Every session for `agent` in `cwd`, **newest first**.
///
/// Used when several panes share a folder and must not all be handed the same
/// session: each takes the newest one not already claimed. Agents without a
/// ranked listing degrade to just their single newest session.
pub fn sessions_for(agent: &str, cwd: &Path) -> Vec<String> {
    let Some(d) = source(agent).and_then(|s| s.discovery.as_ref()) else {
        return Vec::new();
    };
    let base = (d.base)();
    match d.list {
        Some(list) => list(&base, cwd),
        None => (d.latest)(&base, cwd).into_iter().collect(),
    }
}

/// The session a pane's terminal title names, for an agent that shows its
/// conversation name there, provided exactly one session in `cwd` has it.
pub fn session_for_title(agent: &str, cwd: &Path, title: &str) -> Option<String> {
    let d = source(agent).and_then(|s| s.discovery.as_ref())?;
    let titled = d.titled?;
    titled(&(d.base)(), cwd, title).filter(|session| safe_session_id(session))
}

/// The shell command that resumes an agent's native session, if supported.
/// Returns `None` for unknown agents or unsafe ids.
pub fn resume_command(agent: &str, session_id: &str) -> Option<String> {
    if !safe_session_id(session_id) {
        return None;
    }
    let src = source(agent)?;
    let q = format!("'{}'", session_id.replace('\'', "'\\''"));
    Some((src.resume)(&q))
}

/// Strip the session-selection flags from a captured launch argv (docs/62) so
/// replaying it cannot fight the fresh `--resume <id>` luvus injects or re-fork
/// the pane. Every other flag is kept verbatim, so unknown future flags survive
/// untouched. Value-taking selectors also swallow the following bareword value.
fn filter_launch_flags(agent: &str, launch: &[String]) -> Vec<String> {
    const TAKES_VALUE: &[&str] = &["--resume", "-r", "--session", "--session-id", "--fork"];
    const STANDALONE: &[&str] = &["--continue", "--fork-session", "--print", "-p"];

    let mut i = 0;
    let is_letta = registry::find(agent).is_some_and(|descriptor| descriptor.id == letta::NAME);
    // Codex and Muse select sessions with positional subcommands rather than
    // flags. Drop them when they lead captured argv so a restored pane gets
    // exactly one fresh session selector. A restored Codex fork must resume its
    // new id, not fork the parent again.
    if (agent == "codex"
        && launch
            .first()
            .is_some_and(|s| matches!(s.as_str(), "resume" | "fork")))
        || (agent == muse::NAME && launch.first().is_some_and(|s| s == "resume"))
    {
        i = 1;
        if launch.get(1).is_some_and(|v| !v.starts_with('-')) {
            i = 2;
        }
    }
    let mut out = Vec::new();
    while i < launch.len() {
        let t = launch[i].as_str();
        let head = t.split('=').next().unwrap_or(t);
        // Letta conversation restore is exact. Drop every selector that could
        // override or conflict with the reported conversation, plus the UI-only
        // resume/new-session switches. Other model and permission flags remain.
        if is_letta {
            if matches!(
                head,
                "--conversation" | "--conv" | "-C" | "--agent" | "-a" | "--name" | "-n"
            ) {
                i += 1;
                if !t.contains('=') && launch.get(i).is_some_and(|value| !value.starts_with('-')) {
                    i += 1;
                }
                continue;
            }
            if matches!(
                head,
                "--resume" | "-r" | "--new" | "--new-agent" | "--default"
            ) {
                i += 1;
                continue;
            }
        }
        // Antigravity resumes by conversation id and uses `-c` for the newest
        // conversation. Neither selector may survive beside the exact id Luvus
        // is restoring.
        if agent == antigravity::NAME && matches!(head, "--conversation" | "-c") {
            i += 1;
            if head == "--conversation"
                && !t.contains('=')
                && launch.get(i).is_some_and(|value| !value.starts_with('-'))
            {
                i += 1;
            }
            continue;
        }
        // Hermes accepts an optional name after continue. Neither the selector
        // nor its value may survive into an exact-id restore.
        if agent == "hermes" && matches!(head, "--continue" | "-c") {
            i += 1;
            if !t.contains('=') && launch.get(i).is_some_and(|value| !value.starts_with('-')) {
                i += 1;
            }
            continue;
        }
        // Devin reads everything after `--` as the initial prompt. Replaying it
        // on `devin --resume <id>` would run the captured task briefing again,
        // so the separator ends the copy; the flags before it still apply.
        if agent == "devin" && t == "--" {
            break;
        }
        if t.contains('=') && TAKES_VALUE.contains(&head) {
            i += 1; // glued form, e.g. --resume=<id>
            continue;
        }
        if TAKES_VALUE.contains(&t) {
            i += 1;
            if launch.get(i).is_some_and(|v| !v.starts_with('-')) {
                i += 1; // swallow the value
            }
            continue;
        }
        if STANDALONE.contains(&t) {
            i += 1;
            continue;
        }
        out.push(launch[i].clone());
        i += 1;
    }
    out
}

/// Like [`resume_command`], but re-applies the flags the pane was launched with
/// (docs/62). Session-selection flags are filtered first so they cannot conflict
/// with the fresh session id, then each kept flag is quoted for `shell` and
/// appended after the resume reference, where every supported agent accepts
/// trailing flags. Falls back to the plain resume command when nothing survives
/// the filter, or when `shell` cannot take every flag literally.
pub fn resume_command_with_flags(
    agent: &str,
    session_id: &str,
    launch: &[String],
    shell: &str,
) -> Option<String> {
    let base = resume_command(agent, session_id)?;
    let extra = filter_launch_flags(agent, launch);
    let syntax = ShellSyntax::classify(shell);
    // The line is typed into most shells, where a control character edits or
    // submits it. cmd.exe has no quoting that keeps every character literal.
    let ambiguous =
        |flag: &String| flag.chars().any(char::is_control) || !syntax.passes_literally(flag);
    if extra.is_empty() || extra.iter().any(ambiguous) {
        return Some(base);
    }
    let quoted = extra
        .iter()
        .map(|flag| match syntax {
            ShellSyntax::Cmd => syntax.arg(flag),
            _ => syntax.quote(flag),
        })
        .collect::<Vec<_>>()
        .join(" ");
    let body = base.trim_end_matches(['\r', '\n']);
    Some(format!("{body} {quoted}\r"))
}

/// The resume command for a pane being restored (docs/62): with the launch flags
/// it was captured with, or the plain command.
///
/// The choice has two inputs, so it lives here with a name rather than inline at
/// the call site: `keep_flags` is the user's Settings → General preference, and
/// `launch` is `None` for a snapshot written before the field existed. Either one
/// falls back to [`resume_command`], which is exactly the pre-docs/62 behaviour.
pub fn resume_for(
    agent: &str,
    session_id: &str,
    launch: Option<&[String]>,
    keep_flags: bool,
    shell: &str,
) -> Option<String> {
    match launch.filter(|_| keep_flags) {
        Some(flags) => resume_command_with_flags(agent, session_id, flags, shell),
        None => resume_command(agent, session_id),
    }
}

/// Resolve the source session for a native fork.
///
/// A hook-reported or explicitly resumed identity always wins. Codex must have
/// that exact binding because several live rollouts commonly share one cwd;
/// guessing its newest file can fork a different pane's conversation. Agents
/// without a precise integration retain the historical newest-session fallback.
pub fn fork_session_id(agent: &str, bound: Option<&str>, cwd: &Path) -> Option<String> {
    if let Some(id) = bound {
        return Some(id.to_string());
    }
    if agent == "codex" {
        return None;
    }
    latest_session(agent, cwd)
}

/// The command that **forks** an agent's session: continue from the original's
/// full context in a new, diverging session (the original is left untouched).
/// `None` for agents without a native fork, unknown agents, or unsafe ids.
pub fn fork_command(agent: &str, session_id: &str) -> Option<String> {
    if !safe_session_id(session_id) {
        return None;
    }
    let f = source(agent)?.fork?;
    let q = format!("'{}'", session_id.replace('\'', "'\\''"));
    Some(f(&q))
}

/// Whether luvus can fork this agent's session (it has a native fork command).
pub fn can_fork(agent: &str) -> bool {
    source(agent).and_then(|s| s.fork).is_some()
}

pub(crate) fn safe_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/'))
}

/// Canonical built-in agent id for trusted integration reports. Manifest-only
/// identities do not gain native session capabilities through this path.
pub(crate) fn canonical_builtin(agent: &str) -> Option<&'static str> {
    registry::find(agent).map(|descriptor| descriptor.id)
}

fn home() -> PathBuf {
    crate::platform::home_dir().unwrap_or_default()
}

#[cfg(test)]
pub(crate) use claude::sessions::project_dir as claude_project_dir;

#[cfg(test)]
use claude::{claude_latest, claude_recent};
#[cfg(test)]
use codex::{codex_latest, codex_list, codex_recent};
#[cfg(test)]
use copilot::{copilot_latest, copilot_recent};
#[cfg(test)]
use fx::{fx_latest, fx_recent};
#[cfg(test)]
use gemini::gemini_latest;
#[cfg(test)]
use grok::{grok_latest, grok_recent, percent_decode};
#[cfg(test)]
use kimi::{kimi_latest, kimi_recent};
#[cfg(test)]
use opencode::{opencode_latest, opencode_recent};
#[cfg(test)]
use pi::{pi_latest, pi_recent};
#[cfg(test)]
use qwen::qwen_recent;

#[cfg(test)]
mod tests;
