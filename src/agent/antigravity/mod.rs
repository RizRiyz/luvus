use super::types::{
    AgentDescriptor, ArgvScript, DiscoveryOperations, IdentityDescriptor, SessionOperations,
};

mod integration;
mod sessions;

pub(crate) const NAME: &str = "antigravity";

pub(super) const DESCRIPTOR: AgentDescriptor = AgentDescriptor {
    id: NAME,
    aliases: &["agy", "antigravity-cli"],
    launch_command: "agy",
    // Antigravity's positional argument starts an interactive TUI prompt only
    // in legacy editor builds. Current CLI releases use print mode for a
    // bounded non-interactive ORCH task.
    task_prompt_args: &["-p"],
    // Current Antigravity releases expose editor chat modes but no reviewed,
    // terminal-headless permission contract. Keep scheduled execution disabled
    // instead of launching an interactive window that can wait forever.
    automation: None,
    identity: IdentityDescriptor {
        distinct: &["antigravity-cli"],
        ambiguous: &["agy"],
        binary_matcher: None,
        interpreter_packages: &[],
        interpreter_scripts: &[],
        overlap_priority: 0,
    },
    sessions: Some(SessionOperations {
        discovery: Some(DiscoveryOperations {
            base: sessions::base,
            recent: sessions::recent,
            latest: sessions::latest,
            list: Some(sessions::list),
            titled: None,
        }),
        resume: |session| format!("agy --conversation {session}\r"),
        fork: None,
    }),
    integration: Some(integration::OPERATIONS),
};

/// argv predicate for Antigravity CLI packages that `exec` a binary named
/// `antigravity` from an `antigravity-cli` install directory (for example,
/// Homebrew Cask's `.../Caskroom/antigravity-cli/<version>/antigravity`).
///
/// Bare `antigravity` stays unmatched so the desktop editor
/// (`/Applications/Antigravity.app/Contents/MacOS/Antigravity`) is never
/// claimed as the CLI.
pub(crate) fn argv_script(id: &str) -> Option<ArgvScript> {
    (id == NAME).then_some(binary_slot)
}

fn binary_slot(argv: &[String]) -> Option<usize> {
    let first = argv.first()?;
    is_cli_binary_path(first).then_some(0)
}

fn is_cli_binary_path(token: &str) -> bool {
    let parts: Vec<&str> = token
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    let Some(last) = parts.last().copied() else {
        return false;
    };
    if last.trim_start_matches('-').trim_end_matches(".exe") != "antigravity" {
        return false;
    }
    match parts.as_slice() {
        [.., "antigravity-cli", _] => true,
        [.., "antigravity-cli", segment, _] => !segment.starts_with('.'),
        _ => false,
    }
}
