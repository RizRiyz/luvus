//! Session persistence (M5): snapshot the workspace/tab/pane tree to
//! `~/.config/luvus/session.json` and restore it on launch. Captures structure
//! + cwds only — restore re-spawns shells. See docs/09.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::app::App;
use crate::ids::PaneId;
use crate::layout::LayoutTree;

const SNAPSHOT_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub version: u32,
    pub active_ws: usize,
    pub workspaces: Vec<WsSnap>,
    /// Workspace roots the user explicitly closed. Automatic attach-time CWD
    /// opening must not resurrect them; an explicit open removes the entry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub closed_workspace_paths: Vec<PathBuf>,
}

impl SessionSnapshot {
    /// Remove every persisted terminal screen while preserving layout and
    /// resume metadata. Returns whether an older snapshot needs rewriting.
    pub(crate) fn discard_pane_screens(&mut self) -> bool {
        let mut discarded = false;
        for pane in self
            .workspaces
            .iter_mut()
            .flat_map(|workspace| &mut workspace.tabs)
            .flat_map(|tab| &mut tab.panes)
            .map(|(_, pane)| pane)
        {
            discarded |= pane.screen.take().is_some();
        }
        discarded
    }

    fn discard_program_resume(&mut self) {
        for pane in self
            .workspaces
            .iter_mut()
            .flat_map(|workspace| &mut workspace.tabs)
            .flat_map(|tab| &mut tab.panes)
            .map(|(_, pane)| pane)
        {
            pane.program_resume = None;
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct WsSnap {
    #[serde(default = "new_workspace_id")]
    pub id: String,
    pub name: String,
    pub cwd: PathBuf,
    pub active_tab: usize,
    pub tabs: Vec<TabSnap>,
    /// Pinned to the top of the WORKSPACES list (right-click → Pin).
    #[serde(default)]
    pub pinned: bool,
}

#[derive(Serialize, Deserialize)]
pub struct TabSnap {
    #[serde(default = "new_tab_id")]
    pub id: String,
    pub tree: LayoutTree,
    pub focus: u32,
    /// (raw pane id at save time → its cwd/command).
    pub panes: Vec<(u32, PaneSnap)>,
    /// A git tab (docs/17) — restored as the dashboard (no panes), re-fetched.
    #[serde(default)]
    pub git: bool,
    /// The orchestration board (docs/22, ORCH-7) — restored as the placeholder
    /// dashboard tab; its data lives in the shared `orch.json` ledger.
    #[serde(default)]
    pub orch: bool,
    /// The Mission Control dashboard (docs/54) — restored as a placeholder tab; its
    /// data (agents/usage) is re-derived, nothing is stored.
    #[serde(default)]
    pub mission: bool,
    /// User-chosen tab name (docs/28); `None` → the tab shows its number.
    #[serde(default)]
    pub name: Option<String>,
}

fn new_workspace_id() -> String {
    crate::ids::public_id("workspace")
}

fn new_tab_id() -> String {
    crate::ids::public_id("tab")
}

#[derive(Serialize, Deserialize)]
pub struct PaneSnap {
    pub cwd: PathBuf,
    pub command: String,
    /// UHP terminal label, kept separate from the user-facing agent alias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_label: Option<String>,
    /// The pane's live name (`pane name` / `agent name`), so the alias and its
    /// title survive a restart. Re-attached to the pane's new id on restore.
    #[serde(default)]
    pub name: Option<String>,
    /// (agent, session_id) for native resume, if reported.
    #[serde(default)]
    pub agent_session: Option<(String, String)>,
    /// The launch flags the agent pane was started with (argv after the agent
    /// token, docs/62), replayed after the resume reference on restore. Session
    /// selection flags are filtered at replay, so the stored list stays faithful.
    #[serde(default)]
    pub agent_launch: Option<Vec<String>>,
    /// The visible screen as ANSI, replayed on restore.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen: Option<String>,
    /// (module_id, entrypoint) for a module pane (MOD-2), re-spawned on restore.
    #[serde(default)]
    pub module: Option<(String, String)>,
    /// A native file **view** leaf (docs/38 FILE-3): the file it shows. When set,
    /// restore rebuilds the view (re-reads the file) instead of spawning a shell.
    #[serde(default)]
    pub file: Option<PathBuf>,
    /// A native DIFF view specification. Patch content is always re-fetched.
    #[serde(default)]
    pub diff: Option<DiffSnap>,
    /// An explicit derived document preview. Source is always re-read.
    #[serde(default)]
    pub preview: Option<PreviewSnap>,
    /// A scheduled automation worker. It restores as a plain shell and never
    /// takes a native session for resume, in this or any later server lifetime.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub automation_worker: bool,
    /// OSC 7577 hint. Private to this snapshot; never copied into API frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_resume: Option<crate::terminal::program_resume::PrivateResume>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PreviewSnap {
    pub path: PathBuf,
    pub kind: crate::files::preview::PreviewKind,
    #[serde(default)]
    pub scroll: usize,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct DiffSnap {
    pub root: PathBuf,
    pub key: crate::diff::DiffKey,
    pub status: crate::diff::DiffFileStatus,
    #[serde(default)]
    pub preference: crate::diff::DiffLayoutPreference,
    #[serde(default)]
    pub scroll: usize,
    #[serde(default)]
    pub selected: usize,
    #[serde(default)]
    pub selected_side: crate::diff::DiffSide,
    #[serde(default)]
    pub horizontal: usize,
    #[serde(default)]
    pub wrap: bool,
    #[serde(default = "default_diff_snap_context_lines")]
    pub context_lines: u16,
    #[serde(default = "default_diff_snap_line_numbers")]
    pub show_line_numbers: bool,
}

fn default_diff_snap_context_lines() -> u16 {
    crate::config::Config::default().diff_context_lines()
}

fn default_diff_snap_line_numbers() -> bool {
    crate::config::Config::default()
        .layout
        .diff_show_line_numbers
}

/// Serializes tests that mutate the global `$LUVUS_HOME` env + config files, so
/// they don't race on each other's config / registry I/O. Lock it for the whole
/// test body. Shared across modules (`app`, `module`, …).
#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// RAII test isolation: locks [`TEST_ENV_LOCK`] **and** points `$LUVUS_HOME` at a
/// fresh empty dir, so the test reads/writes only default, isolated config — never
/// racing another test's keybinding/theme overrides (`$LUVUS_HOME` is process-global,
/// so the lock alone isn't enough; a parallel `App::new` would still read whatever
/// dir a mutating test had set). Restores `$LUVUS_HOME` + removes the dir on drop.
/// Bind it for the whole test body: `let _env = test_env("name");`.
#[cfg(test)]
pub(crate) struct TestEnv {
    _guard: std::sync::MutexGuard<'static, ()>,
    prev: Option<std::ffi::OsString>,
    prev_session: Option<std::ffi::OsString>,
    prev_socket: Option<std::ffi::OsString>,
    prev_luvus_env: Option<std::ffi::OsString>,
    dir: PathBuf,
}

#[cfg(test)]
impl Drop for TestEnv {
    fn drop(&mut self) {
        match &self.prev {
            Some(p) => std::env::set_var("LUVUS_HOME", p),
            None => std::env::remove_var("LUVUS_HOME"),
        }
        match &self.prev_session {
            Some(value) => std::env::set_var(crate::session::SESSION_ENV_VAR, value),
            None => std::env::remove_var(crate::session::SESSION_ENV_VAR),
        }
        match &self.prev_socket {
            Some(value) => std::env::set_var("LUVUS_SOCKET_PATH", value),
            None => std::env::remove_var("LUVUS_SOCKET_PATH"),
        }
        match &self.prev_luvus_env {
            Some(value) => std::env::set_var("LUVUS_ENV", value),
            None => std::env::remove_var("LUVUS_ENV"),
        }
        crate::session::clear_explicit_for_test();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
pub(crate) fn test_env(tag: &str) -> TestEnv {
    let guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev = std::env::var_os("LUVUS_HOME");
    let prev_session = std::env::var_os(crate::session::SESSION_ENV_VAR);
    let prev_socket = std::env::var_os("LUVUS_SOCKET_PATH");
    let prev_luvus_env = std::env::var_os("LUVUS_ENV");
    let dir = std::env::temp_dir().join(format!("luvus-test-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::env::set_var("LUVUS_HOME", &dir);
    std::env::remove_var(crate::session::SESSION_ENV_VAR);
    std::env::remove_var("LUVUS_SOCKET_PATH");
    crate::session::clear_explicit_for_test();
    TestEnv {
        _guard: guard,
        prev,
        prev_session,
        prev_socket,
        prev_luvus_env,
        dir,
    }
}

/// `~/.luvus/` (or `~/.luvus-dev/` in debug builds). Override with `$LUVUS_HOME`.
pub fn config_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("LUVUS_HOME") {
        return PathBuf::from(p);
    }
    let home = crate::platform::home_dir().unwrap_or_default();
    let name = if cfg!(debug_assertions) {
        ".luvus-dev"
    } else {
        ".luvus"
    };
    home.join(name)
}

/// Create the state dir if needed and, on Unix, keep it owner-only (`0700`).
/// The control sockets inside grant full command execution as the user, and
/// some BSDs ignore permissions on a socket *file* — the directory mode is the
/// reliable barrier, so don't leave it to the umask. Guarded against a
/// pathological `$LUVUS_HOME=$HOME` (never chmod the home dir itself).
pub fn ensure_config_dir() -> PathBuf {
    let dir = config_dir();
    ensure_private_dir(&dir);
    dir
}

/// Selected server runtime directory. The default session remains rooted at
/// `config_dir`; named sessions live under `config_dir/sessions/<name>`.
pub fn session_dir() -> PathBuf {
    crate::session::active_dir()
}

/// Records the live server PID so `server stop` can kill an unresponsive process
/// without waiting on IPC. Dropped on a clean server exit; a crash leaves the
/// file, and the stopper still checks the PID is a Luvus process we own.
pub struct ServerPidFile;

impl ServerPidFile {
    pub fn claim() -> Self {
        let pid = std::process::id();
        Self::claim_with_marker(pid, crate::platform::process_start_marker(pid))
    }

    fn claim_with_marker(pid: u32, marker: Option<String>) -> Self {
        let path = session_dir().join("server.pid");
        if let Some(marker) = marker {
            let _ = fs::write(path, format!("{pid} {marker}"));
        } else {
            // A PID alone cannot prove a server lifetime. Do not retain a
            // previous claim when this process cannot be identified safely.
            let _ = fs::remove_file(path);
        }
        Self
    }

    pub fn read() -> Option<u32> {
        let text = fs::read_to_string(session_dir().join("server.pid")).ok()?;
        let mut parts = text.split_whitespace();
        let pid: u32 = parts.next()?.parse().ok()?;
        if let Some(recorded) = parts.next() {
            let live = crate::platform::process_start_marker(pid)?;
            if live != recorded {
                return None;
            }
        }
        Some(pid)
    }
}

impl Drop for ServerPidFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(session_dir().join("server.pid"));
    }
}

#[cfg(test)]
mod server_pid_file_tests {
    use super::*;

    #[test]
    fn server_pid_file_reads_the_live_process() {
        let _env = test_env("server-pid-live");
        ensure_session_dir();
        let claimed = ServerPidFile::claim();
        assert_eq!(ServerPidFile::read(), Some(std::process::id()));
        drop(claimed);
        assert_eq!(ServerPidFile::read(), None);
    }

    #[test]
    fn server_pid_file_rejects_a_mismatched_start_marker() {
        let _env = test_env("server-pid-mismatch");
        ensure_session_dir();
        let claimed = ServerPidFile::claim();
        let path = session_dir().join("server.pid");
        fs::write(&path, format!("{} not-a-live-marker", std::process::id())).unwrap();
        assert_eq!(ServerPidFile::read(), None);
        drop(claimed);
    }

    #[test]
    fn server_pid_file_without_a_start_marker_removes_any_old_claim() {
        let _env = test_env("server-pid-no-marker");
        ensure_session_dir();
        let path = session_dir().join("server.pid");
        for previous in [None, Some("123"), Some("123 old-marker")] {
            if let Some(previous) = previous {
                fs::write(&path, previous).unwrap();
            }
            let claimed = ServerPidFile::claim_with_marker(std::process::id(), None);
            assert!(!path.exists(), "an unidentified claim must not remain");
            assert_eq!(ServerPidFile::read(), None);
            drop(claimed);
        }
    }
}

/// Create the selected runtime directory with the same owner-only protection as
/// the global root. This is the startup-lock namespace for one server only.
#[cfg(test)]
pub fn ensure_session_dir() -> PathBuf {
    let dir = session_dir();
    ensure_private_dir(&dir);
    #[cfg(unix)]
    for socket in [socket_path(), client_socket_path()] {
        if let Some(parent) = socket.parent().filter(|parent| *parent != dir) {
            ensure_private_dir(parent);
        }
    }
    dir
}

/// Create and validate the selected server runtime directory. Unlike the
/// best-effort helpers used by ordinary config reads, server startup fails
/// closed because its sockets grant command execution as the current user.
pub fn ensure_server_session_dir() -> std::io::Result<PathBuf> {
    let dir = session_dir();
    ensure_private_server_dir(&dir)?;
    #[cfg(unix)]
    for socket in [socket_path(), client_socket_path()] {
        if let Some(parent) = socket.parent().filter(|parent| *parent != dir) {
            ensure_private_server_dir(parent)?;
        }
    }
    Ok(dir)
}

/// Create the selected server's private clipboard-image directory.
///
/// Image data arrives from an authenticated display client, but the server
/// still owns the final path. Reusing the server directory validation keeps a
/// malicious symlink or permissive directory from redirecting staged input.
pub fn ensure_clipboard_image_dir() -> std::io::Result<PathBuf> {
    let session = ensure_server_session_dir()?;
    let dir = session.join("clipboard-images");
    ensure_private_server_dir(&dir)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        let metadata = fs::symlink_metadata(&dir)?;
        if !metadata.file_type().is_dir()
            || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "Luvus clipboard storage must be a real directory: {}",
                    dir.display()
                ),
            ));
        }
    }
    Ok(dir)
}

/// Create the selected server's private terminal-upload directory. Browser
/// clients stream file bytes here before Luvus pastes the resulting remote path
/// into a terminal. The directory is never supplied by the browser.
pub fn ensure_terminal_upload_dir() -> std::io::Result<PathBuf> {
    let session = ensure_server_session_dir()?;
    let dir = session.join("terminal-uploads");
    ensure_private_server_dir(&dir)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        let metadata = fs::symlink_metadata(&dir)?;
        if !metadata.file_type().is_dir()
            || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "Luvus terminal upload storage must be a real directory: {}",
                    dir.display()
                ),
            ));
        }
    }
    Ok(dir)
}

fn ensure_private_server_dir(dir: &std::path::Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if Some(dir) == crate::platform::home_dir().as_deref() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Luvus server state directory cannot be the home directory",
            ));
        }
        let metadata = fs::symlink_metadata(dir)?;
        // SAFETY: `geteuid` has no preconditions.
        let current_uid = unsafe { libc::geteuid() };
        if !metadata.file_type().is_dir() || metadata.uid() != current_uid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "Luvus server state must be a real directory owned by the current user: {}",
                    dir.display()
                ),
            ));
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        if fs::symlink_metadata(dir)?.mode() & 0o777 != 0o700 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("could not protect Luvus server state: {}", dir.display()),
            ));
        }
    }
    Ok(())
}

pub(crate) fn ensure_private_dir(dir: &std::path::Path) {
    let _ = fs::create_dir_all(dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if Some(dir) != crate::platform::home_dir().as_deref() {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
    }
}

fn session_path() -> PathBuf {
    session_dir().join("session.json")
}

/// User-editable agent-detection manifests (docs/07). `~/.luvus/manifests/`.
pub fn manifests_dir() -> PathBuf {
    config_dir().join("manifests")
}

/// Opt-in skill ownership state and migration marker. The canonical skill is
/// bundled in the binary; enabled copies live in agent-native locations.
pub fn skills_dir() -> PathBuf {
    config_dir().join("skills")
}

/// Create the manifests dir if it doesn't exist and drop an annotated example
/// the first time, so the feature is discoverable. Best-effort; never fatal.
pub fn ensure_manifests_dir() -> PathBuf {
    let dir = manifests_dir();
    if !dir.exists() {
        let _ = fs::create_dir_all(&dir);
        let _ = fs::write(dir.join("example.toml.txt"), MANIFEST_EXAMPLE);
    }
    dir
}

/// Sample manifest shipped into `~/.luvus/manifests/` on first run. The `.txt`
/// suffix keeps it from being loaded; copy it to `<agent>.toml` and edit.
const MANIFEST_EXAMPLE: &str = "\
# luvus agent-detection manifest (docs/07). Copy to `<agent>.toml` and edit --
# one file per agent keeps things findable. Every *.toml here merges into
# luvus's built-in detection; rules are merged by priority (highest wins), so a
# higher-priority rule overrides a built-in one for the same agent.
#
# A manifest controls two separate things:
#   [identity]  -- how luvus decides *which agent* a pane is running
#   [[rule]]    -- how luvus decides *what state* that agent is in

# Which agent this file applies to. `generic` (default) means all agents, and
# is only valid for [[rule]] -- identity needs a specific agent.
agent = \"claude\"

# ── identity (optional) ──────────────────────────────────────────────────────
# Patterns are matched as whole words, so `amp` no longer matches inside
# \"example\" and `.kiro/settings` no longer matches `kiro`. The two lists differ
# in how far they are trusted:
#
#   distinct   -- believed anywhere, including whatever the pane prints
#   ambiguous  -- also an ordinary English word, so believed ONLY in the command
#                 that spawned the pane or the agent's own terminal title
#
# Use `replace = true` to drop luvus's built-in patterns instead of adding to
# them (the way to *remove* a default). Naming an agent luvus does not ship
# teaches it a new one, no rebuild needed.
#
# [identity]
# distinct = [\"cursor-agent\"]
# ambiguous = [\"cursor\"]
# replace = true

# ── state rules ──────────────────────────────────────────────────────────────
# One rule per [[rule]] block. `state` is working | blocked | idle.
# `region` is screen (the recent bottom text, default) or title (the OSC title).
# Conditions (all listed must hold): any / all / not (substring lists, case
# insensitive) and spinner (a running braille spinner glyph is visible).

[[rule]]
state = \"working\"
priority = 200
region = \"screen\"
any = [\"esc to interrupt\", \"esc to cancel\"]

[[rule]]
state = \"blocked\"
priority = 300
region = \"screen\"
all = [\"do you want to proceed\"]
not = [\"cancelled\"]
";

/// The JSON control-API socket path for this session (home-derived). Used by the
/// **server** to bind — never reads `$LUVUS_SOCKET_PATH`, or a server spawned
/// from inside a pane would try to bind its parent's socket.
pub fn socket_path() -> PathBuf {
    crate::session::api_socket_path_for(crate::session::active_name().as_deref())
}

/// The control socket a **CLI** should talk to: the one injected into this
/// process (a pane / module command carries `$LUVUS_SOCKET_PATH` pointing at its
/// own server), else the home-derived default. This is what makes `luvus …` run
/// inside a pane reach *that* session's server — so a module action that shells
/// out to `luvus`, or a `luvus module link` typed in a dev pane, targets the
/// instance you're in rather than whatever `$LUVUS_HOME` defaults to.
pub fn cli_socket_path() -> PathBuf {
    if crate::session::explicit_session_requested() {
        return socket_path();
    }
    match std::env::var_os("LUVUS_SOCKET_PATH") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => socket_path(),
    }
}

/// The binary client/render socket path for this session.
pub fn client_socket_path() -> PathBuf {
    crate::session::client_socket_path_for(crate::session::active_name().as_deref())
}

/// Build a snapshot from the live app.
/// Resolve every pane's native agent session for the snapshot without assigning
/// a conversation to the wrong pane.
///
/// A hook-reported id names its pane exactly, so it is always the source of
/// truth. Disk discovery can recover an unbound pane only when the mapping is
/// unambiguous: exactly one unbound pane and exactly one unclaimed session for
/// an `(agent, cwd)` pair.
///
/// Pane creation order is not agent-session creation order. In particular, a
/// user can make panes in several tabs and start their agents later in any order.
/// Matching the newest session to the newest pane therefore swaps conversations
/// between tabs on restart. When discovery cannot prove ownership, the pane
/// restores as a shell instead. That is recoverable and safe; resuming the wrong
/// conversation is neither.
struct SessionEvidence {
    out: HashMap<PaneId, Option<(String, String)>>,
    claimed: HashSet<(String, String)>,
    unbound: HashMap<(String, PathBuf), Vec<PaneId>>,
    /// The live terminal title of each unbound agent pane. An agent that
    /// names its conversation there can be resolved per pane.
    titles: HashMap<PaneId, String>,
    /// Scheduled automation workers. They still count in their discovery
    /// group, so a pane beside them stays ambiguous, but never take a session.
    workers: HashSet<PaneId>,
}

fn capture_session_evidence(app: &App) -> SessionEvidence {
    let mut out: HashMap<PaneId, Option<(String, String)>> = HashMap::new();
    let mut claimed: HashSet<(String, String)> = HashSet::new();
    let mut ids: Vec<PaneId> = app.status.keys().copied().collect();
    ids.sort_by_key(|p| p.0);

    // Externally managed panes are omitted from the snapshot, but their precise
    // session IDs must remain claimed while resolving the panes that do restore.
    // Otherwise discovery could hand the external conversation to another pane.
    // A scheduled worker's reported run is claimed the same way: its headless
    // conversation must not move to another pane. Pass 1 then finds it already
    // claimed and leaves the worker unbound, as it does a duplicate report.
    for id in &ids {
        if !app.backend_non_restorable.contains(id) && !app.automation_worker_panes.contains(id) {
            continue;
        }
        if let Some(a) = app.status.get(id).and_then(|s| s.agent_session.as_ref()) {
            claimed.insert((a.agent.clone(), a.session_id.clone()));
        }
    }

    // Pass 1: precise, hook-reported sessions take their id outright.
    for id in &ids {
        if app.backend_non_restorable.contains(id) {
            continue;
        }
        if let Some(a) = app.status.get(id).and_then(|s| s.agent_session.as_ref()) {
            let key = (a.agent.clone(), a.session_id.clone());
            if claimed.insert(key.clone()) {
                out.insert(*id, Some(key));
            } else {
                // A malformed or duplicate integration report must not make two
                // panes resume and write to the same native conversation.
                out.insert(*id, None);
            }
        }
    }

    // Pass 2: group unbound panes before looking at native session stores. A
    // `(agent, cwd)` identifies a set of possible conversations, not a pane.
    // Only a one-pane / one-session group can be recovered safely.
    let mut unbound: HashMap<(String, PathBuf), Vec<PaneId>> = HashMap::new();
    let mut titles: HashMap<PaneId, String> = HashMap::new();
    for id in ids {
        if app.backend_non_restorable.contains(&id) {
            continue;
        }
        if out.contains_key(&id) {
            continue;
        }
        let Some(st) = app.status.get(&id) else {
            continue;
        };
        // The sidebar label is updated asynchronously. A restart can happen
        // before that update, while `proc_commands` already contains the live
        // process tree. In that short window `st.agent` is still the shell, so
        // looking up sessions with it would write no resume information and the
        // next server could only restore a bare shell. Use the process-derived
        // identity for this save when it is available; it is the same
        // authoritative source used by regular detection, but does not alter
        // the UI state or lifecycle bookkeeping.
        let agent = snapshot_agent(
            &app.manifests,
            app.proc_commands.get(&id).map(Vec::as_slice),
            &st.agent,
        );
        if let Some(pane) = app.panes.get(&id) {
            unbound
                .entry((agent, pane.cwd.clone()))
                .or_default()
                .push(id);
            if let Some(title) = app.agent_session_title(id) {
                titles.insert(id, title);
            }
        }
    }
    SessionEvidence {
        out,
        claimed,
        unbound,
        titles,
        workers: app.automation_worker_panes.clone(),
    }
}

fn resolve_pane_sessions(evidence: SessionEvidence) -> HashMap<PaneId, Option<(String, String)>> {
    let SessionEvidence {
        mut out,
        mut claimed,
        unbound,
        titles,
        workers,
    } = evidence;
    // A pane whose title names its conversation resolves on its own, even
    // beside other panes of the same agent in the same directory. A session
    // two panes name, or one already claimed, binds neither.
    let mut named: HashMap<(String, String), Vec<PaneId>> = HashMap::new();
    for ((agent, cwd), pane_ids) in &unbound {
        for id in pane_ids {
            let session = titles
                .get(id)
                .and_then(|title| crate::agent::session_for_title(agent, cwd, title));
            if let Some(session) = session {
                named.entry((agent.clone(), session)).or_default().push(*id);
            }
        }
    }
    for (key, pane_ids) in named {
        if claimed.contains(&key) {
            continue;
        }
        let [id] = pane_ids[..] else {
            continue;
        };
        // A worker's title still makes a shared name ambiguous above, but it
        // never resumes the worker's own run.
        if workers.contains(&id) {
            continue;
        }
        claimed.insert(key.clone());
        out.insert(id, Some(key));
    }
    for ((agent, cwd), pane_ids) in unbound {
        // A group keeps its size after title matches: the pane left beside a
        // named one is still one of several, so the directory's only other
        // session is not evidence that it belongs to that pane.
        if pane_ids.iter().any(|id| out.contains_key(id)) {
            for id in pane_ids {
                out.entry(id).or_insert(None);
            }
            continue;
        }
        let sessions: Vec<String> = crate::agent::sessions_for(&agent, &cwd)
            .into_iter()
            .filter(|sid| !claimed.contains(&(agent.clone(), sid.clone())))
            .collect();
        if pane_ids.len() == 1 && sessions.len() == 1 && !workers.contains(&pane_ids[0]) {
            let id = pane_ids[0];
            let sid = sessions.into_iter().next().expect("length checked");
            claimed.insert((agent.clone(), sid.clone()));
            out.insert(id, Some((agent, sid)));
        } else {
            for id in pane_ids {
                out.insert(id, None);
            }
        }
    }
    out
}

/// The agent identity to use only while writing a restart snapshot.
///
/// `PaneStatus::agent` is intentionally asynchronous because it is a UI-facing
/// classification. `proc_commands` arrives first from the process scan, so it
/// is the safer identity during the small interval before the UI catches up.
/// If process information is unavailable, preserve the existing status-based
/// behaviour.
fn snapshot_agent(
    manifests: &crate::detect::Manifests,
    commands: Option<&[String]>,
    fallback: &str,
) -> String {
    commands
        .and_then(|commands| manifests.agent_in_processes(commands))
        .unwrap_or_else(|| fallback.to_string())
}

/// Immutable layout and native-identity evidence captured by the app owner.
/// Native store discovery and JSON/file work happen only in `write`.
pub(crate) struct SessionCapture {
    snapshot: SessionSnapshot,
    evidence: SessionEvidence,
    launch_args: HashMap<PaneId, Vec<String>>,
    path: PathBuf,
}

impl SessionCapture {
    fn finish(mut self) -> SessionSnapshot {
        let sessions = resolve_pane_sessions(self.evidence);
        for workspace in &mut self.snapshot.workspaces {
            for tab in &mut workspace.tabs {
                for (id, pane) in &mut tab.panes {
                    let id = PaneId(*id);
                    pane.agent_session = sessions.get(&id).cloned().flatten();
                    if pane.agent_session.is_some() {
                        pane.agent_launch = self.launch_args.remove(&id);
                    }
                }
            }
        }
        self.snapshot
    }

    pub(crate) fn write(self) -> bool {
        let path = self.path.clone();
        let mut snapshot = self.finish();
        strip_suppressed_program_resumes(&mut snapshot);
        write_snapshot(&snapshot, &path)
    }
}

pub(crate) fn capture_session(app: &App) -> SessionCapture {
    let evidence = capture_session_evidence(app);
    let mut launch_args = HashMap::new();
    for (id, status) in &app.status {
        if app.backend_non_restorable.contains(id) {
            continue;
        }
        let agent = evidence
            .out
            .get(id)
            .and_then(Option::as_ref)
            .map(|(agent, _)| agent.clone())
            .unwrap_or_else(|| {
                snapshot_agent(
                    &app.manifests,
                    app.proc_commands.get(id).map(Vec::as_slice),
                    &status.agent,
                )
            });
        if app.manifests.is_agent(&agent) {
            if let Some(args) = app
                .proc_commands
                .get(id)
                .and_then(|cmds| app.manifests.launch_args_for(cmds, &agent))
                .filter(|v| !v.is_empty())
            {
                launch_args.insert(*id, args);
            }
        }
    }
    SessionCapture {
        snapshot: snapshot_layout(app, &evidence.out),
        evidence,
        launch_args,
        path: session_path(),
    }
}

#[cfg(test)]
pub fn snapshot(app: &App) -> SessionSnapshot {
    capture_session(app).finish()
}

fn snapshot_layout(
    app: &App,
    sessions: &HashMap<PaneId, Option<(String, String)>>,
) -> SessionSnapshot {
    let mut workspaces = Vec::new();
    let active_workspace_id = app.workspaces.get(app.active_ws).map(|ws| ws.id.as_str());
    for ws in &app.workspaces {
        let mut tabs = Vec::new();
        let active_tab_id = ws.tabs.get(ws.active_tab).map(|tab| tab.id.as_str());
        for tab in &ws.tabs {
            // A git tab (docs/17) has no real panes — record just the flag; it's
            // re-created as the dashboard (and re-fetched) on restore.
            if tab.is_git() {
                tabs.push(TabSnap {
                    id: tab.id.clone(),
                    tree: tab.layout.to_tree(),
                    focus: tab.layout.focus.0,
                    panes: Vec::new(),
                    git: true,
                    orch: false,
                    mission: false,
                    name: tab.name.clone(),
                });
                continue;
            }
            // An orchestration board (docs/22) has no real panes either.
            if tab.is_orch() {
                tabs.push(TabSnap {
                    id: tab.id.clone(),
                    tree: tab.layout.to_tree(),
                    focus: tab.layout.focus.0,
                    panes: Vec::new(),
                    git: false,
                    orch: true,
                    mission: false,
                    name: tab.name.clone(),
                });
                continue;
            }
            // A Mission Control dashboard (docs/54) — placeholder, re-derived.
            if tab.is_mission() {
                tabs.push(TabSnap {
                    id: tab.id.clone(),
                    tree: tab.layout.to_tree(),
                    focus: tab.layout.focus.0,
                    panes: Vec::new(),
                    git: false,
                    orch: false,
                    mission: true,
                    name: tab.name.clone(),
                });
                continue;
            }
            let panes: Vec<(u32, PaneSnap)> = tab
                .layout
                .leaves()
                .into_iter()
                .filter_map(|id| {
                    if app.backend_non_restorable.contains(&id) {
                        return None;
                    }
                    // A file-view leaf (docs/38 FILE-3) is saved by its path and
                    // rebuilt on restore; it has no PTY.
                    if let Some(view) = app.views.get(&id) {
                        let (file, diff, preview) = match view {
                            crate::app::ViewKind::File(v) => (Some(v.path.clone()), None, None),
                            crate::app::ViewKind::Diff(v) => {
                                let status = app
                                    .diff
                                    .snapshot
                                    .as_ref()
                                    .and_then(|snapshot| {
                                        snapshot.files.iter().find(|file| file.key == v.key)
                                    })
                                    .map(|file| file.status)
                                    .unwrap_or(crate::diff::DiffFileStatus::Modified);
                                (
                                    None,
                                    Some(DiffSnap {
                                        root: v.root.clone(),
                                        key: v.key.clone(),
                                        status,
                                        preference: v.preference,
                                        scroll: v.scroll,
                                        selected: v.selected,
                                        selected_side: v.selected_side,
                                        horizontal: v.horizontal,
                                        wrap: v.wrap,
                                        context_lines: v.context_lines,
                                        show_line_numbers: v.show_line_numbers,
                                    }),
                                    None,
                                )
                            }
                            crate::app::ViewKind::Preview(v) => (
                                None,
                                None,
                                Some(PreviewSnap {
                                    path: v.path.clone(),
                                    kind: v.kind,
                                    scroll: v.scroll,
                                }),
                            ),
                        };
                        return Some((
                            id.0,
                            PaneSnap {
                                cwd: PathBuf::new(),
                                command: String::new(),
                                backend_label: None,
                                name: app.agent_name_for(id).map(|s| s.to_string()),
                                agent_session: None,
                                agent_launch: None,
                                screen: None,
                                module: None,
                                file,
                                diff,
                                preview,
                                automation_worker: false,
                                program_resume: None,
                            },
                        ));
                    }
                    app.panes.get(&id).map(|p| {
                        // Resolved once for the whole snapshot so no two panes
                        // can claim the same session (see `resolve_pane_sessions`).
                        let agent_session = sessions.get(&id).cloned().flatten();
                        // The flags the agent was launched with, pulled from the
                        // live process argv the detection scan already captured
                        // (docs/62). Only for a recognized agent; a plain shell's
                        // argv never matches, so it stays None.
                        // Keyed off the agent in `agent_session` -- the one that
                        // will actually be resumed -- not the one detection
                        // currently sees. The two can disagree (a hook reports the
                        // session precisely, while detection reads the screen), and
                        // taking the detected name would hand one agent's options
                        // to another agent's resume command. `launch_args_for` then
                        // returns None when that agent has no command line in the
                        // pane, so a mismatch yields *no* options rather than the
                        // wrong ones.
                        let agent_launch = agent_session
                            .as_ref()
                            .map(|(k, _)| k.as_str())
                            .filter(|k| app.manifests.is_agent(k))
                            .and_then(|k| {
                                app.proc_commands
                                    .get(&id)
                                    .and_then(|cmds| app.manifests.launch_args_for(cmds, k))
                            })
                            .filter(|v| !v.is_empty());
                        // Capture the visible screen only when the user permits
                        // terminal content on disk. The disabled path avoids the
                        // engine lock and ANSI allocation entirely.
                        let screen = if app.config.session.persist_pane_screen {
                            p.engine
                                .lock()
                                .ok()
                                .map(|e| e.snapshot_ansi())
                                .filter(|s| s.len() < 256 * 1024)
                        } else {
                            None
                        };
                        let module = app
                            .module_panes
                            .get(&id)
                            .map(|r| (r.module_id.clone(), r.entrypoint.clone()));
                        // Scheduled workers are not interactive programs. Their
                        // OSC 7577 hints must not be saved or restored.
                        let program_resume = (!app.automation_worker_panes.contains(&id))
                            .then(|| {
                                app.config.session.program_resume.then(|| {
                                    p.resume().lock().ok().and_then(|resume| {
                                        // Same lock as the pending check so a
                                        // report that arrived after shutdown
                                        // settlement cannot be paired with the
                                        // command it replaced or cleared.
                                        if resume.has_pending() {
                                            None
                                        } else {
                                            resume.command().map(|command| command.to_private())
                                        }
                                    })
                                })
                            })
                            .flatten()
                            .flatten();
                        (
                            id.0,
                            PaneSnap {
                                cwd: p.cwd.clone(),
                                command: p.command.clone(),
                                backend_label: app.backend_labels.get(&id).cloned(),
                                name: app.agent_name_for(id).map(|s| s.to_string()),
                                agent_session,
                                agent_launch,
                                screen,
                                module,
                                file: None,
                                diff: None,
                                preview: None,
                                automation_worker: app.automation_worker_panes.contains(&id),
                                program_resume,
                            },
                        )
                    })
                })
                .collect();
            if panes.is_empty() {
                continue;
            }
            tabs.push(TabSnap {
                id: tab.id.clone(),
                tree: tab.layout.to_tree(),
                focus: tab.layout.focus.0,
                panes,
                git: false,
                orch: false,
                mission: false,
                name: tab.name.clone(),
            });
        }
        if tabs.is_empty() {
            continue;
        }
        let active_tab = active_tab_id
            .and_then(|id| tabs.iter().position(|tab| tab.id == id))
            .unwrap_or_else(|| {
                let retained_before = ws
                    .tabs
                    .iter()
                    .take(ws.active_tab)
                    .filter(|source| tabs.iter().any(|saved| saved.id == source.id))
                    .count();
                retained_before.min(tabs.len() - 1)
            });
        workspaces.push(WsSnap {
            id: ws.id.clone(),
            name: ws.name.clone(),
            cwd: ws.cwd.clone(),
            active_tab,
            tabs,
            pinned: ws.pinned,
        });
    }
    let active_ws = active_workspace_id
        .and_then(|id| workspaces.iter().position(|workspace| workspace.id == id))
        .unwrap_or_else(|| {
            let retained_before = app
                .workspaces
                .iter()
                .take(app.active_ws)
                .filter(|source| workspaces.iter().any(|saved| saved.id == source.id))
                .count();
            retained_before.min(workspaces.len().saturating_sub(1))
        });
    SessionSnapshot {
        version: SNAPSHOT_VERSION,
        active_ws,
        workspaces,
        closed_workspace_paths: app.closed_workspace_paths.clone(),
    }
}

/// Save the app's session atomically. A truly empty session can only remain after
/// restore or shell startup failure; clear its stale snapshot so the next start
/// cannot resurrect panes the user already closed.
#[cfg(all(test, unix))]
pub fn save(app: &App) -> bool {
    capture_session(app).write()
}

fn write_snapshot(snap: &SessionSnapshot, path: &std::path::Path) -> bool {
    if snap.workspaces.is_empty() && snap.closed_workspace_paths.is_empty() {
        if let Err(error) = fs::remove_file(path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                log_persist_failure("persist_clear");
                return false;
            }
        }
        crate::logging::event(
            crate::logging::EventKind::PersistCleared,
            &[crate::logging::Field::Reason(crate::logging::Reason::Empty)],
        );
        return true;
    }
    let Some(dir) = path.parent() else {
        return false;
    };
    ensure_private_dir(dir);
    if !dir.is_dir() {
        log_persist_failure("persist_dir");
        return false;
    }
    let wants_secret = snapshot_has_program_resume(snap);
    let Some(mut json) = snapshot_json(snap, true) else {
        log_persist_failure("persist_serialize");
        return false;
    };
    // The temporary file is created exclusive and empty before any secret
    // bytes are written. A predictable `session.json.tmp` could already exist
    // and be readable by someone else.
    let mut temp = match create_snapshot_temp(dir, true) {
        Some(temp) => temp,
        None => {
            if wants_secret {
                json = match snapshot_json(snap, false) {
                    Some(json) => json,
                    None => {
                        log_persist_failure("persist_serialize");
                        return false;
                    }
                };
            }
            match create_snapshot_temp(dir, false) {
                Some(temp) => temp,
                None => {
                    log_persist_failure(if wants_secret {
                        "persist_private"
                    } else {
                        "persist_create"
                    });
                    return false;
                }
            }
        }
    };
    if temp.file.write_all(json.as_bytes()).is_err() {
        log_persist_failure("persist_write");
        abandon_snapshot_temp(temp);
        return false;
    }
    if temp.file.flush().is_err() {
        log_persist_failure("persist_flush");
        abandon_snapshot_temp(temp);
        return false;
    }
    if temp.private && !crate::platform::opened_file_is_user_private(&temp.file) {
        log_persist_failure("persist_mode");
        abandon_snapshot_temp(temp);
        return false;
    }
    let SnapshotTemp {
        path: tmp, file, ..
    } = temp;
    // Windows creates the temp without sharing. The handle must be closed
    // before the replace, and before a failed write is deleted.
    drop(file);
    if crate::platform::atomic_replace_file(&tmp, path).is_err() {
        log_persist_failure("persist_rename");
        let _ = fs::remove_file(&tmp);
        return false;
    }
    crate::logging::event(
        crate::logging::EventKind::PersistSave,
        &[crate::logging::Field::Outcome(crate::logging::Outcome::Ok)],
    );
    true
}

fn log_persist_failure(error_code: &'static str) {
    crate::logging::event(
        crate::logging::EventKind::PersistSaveFailed,
        &[crate::logging::Field::ErrorCode(
            crate::logging::SafeId::new(error_code).expect("static id is valid"),
        )],
    );
}

/// Load a saved session, if one exists and parses at a known version.
pub fn load() -> Option<SessionSnapshot> {
    let path = session_path();
    let (data, private) = read_snapshot_file(&path)?;
    let mut snap: SessionSnapshot = serde_json::from_str(&data).ok()?;
    if snap.version > SNAPSHOT_VERSION {
        return None; // newer than we understand — ignore rather than misparse
    }
    if !private {
        snap.discard_program_resume();
    } else {
        strip_suppressed_program_resumes(&mut snap);
    }
    Some(snap)
}

const RESUME_SUPPRESSIONS: &str = "resume-suppressions";
const RESUME_SUPPRESSION_LIMIT: usize = 64;

pub(crate) fn resume_suppression_path() -> PathBuf {
    session_dir().join(RESUME_SUPPRESSIONS)
}

/// Record hint identities that must not be launched from an older snapshot.
/// The file is a bounded list of hashes, not the commands themselves. `false`
/// means the retirement is not durable yet.
pub(crate) fn suppress_program_resumes(
    records: &[crate::terminal::program_resume::PrivateResume],
) -> bool {
    if records.is_empty() {
        return true;
    }
    let mut fingerprints = Vec::new();
    for record in records {
        let Some(fingerprint) = crate::terminal::program_resume::resume_fingerprint(record) else {
            return false;
        };
        if fingerprint.is_empty() || fingerprints.iter().any(|item| item == &fingerprint) {
            continue;
        }
        fingerprints.push(fingerprint);
    }
    if fingerprints.is_empty() {
        return false;
    }
    let mut retained = match load_resume_suppressions() {
        Some(existing) => existing,
        None => return false,
    };
    for fingerprint in fingerprints {
        if !retained.iter().any(|item| item == &fingerprint) {
            retained.push(fingerprint);
        }
    }
    if retained.len() > RESUME_SUPPRESSION_LIMIT {
        let drop_count = retained.len() - RESUME_SUPPRESSION_LIMIT;
        retained.drain(0..drop_count);
    }
    write_resume_suppressions(&retained)
}

fn strip_suppressed_program_resumes(snap: &mut SessionSnapshot) {
    let Some(suppressed) = load_resume_suppressions() else {
        snap.discard_program_resume();
        return;
    };
    if suppressed.is_empty() {
        return;
    }
    let suppressed: HashSet<&str> = suppressed.iter().map(String::as_str).collect();
    for pane in snap
        .workspaces
        .iter_mut()
        .flat_map(|workspace| &mut workspace.tabs)
        .flat_map(|tab| &mut tab.panes)
        .map(|(_, pane)| pane)
    {
        let retired = pane.program_resume.as_ref().is_some_and(|record| {
            crate::terminal::program_resume::resume_fingerprint(record)
                .is_some_and(|fingerprint| suppressed.contains(fingerprint.as_str()))
        });
        if retired {
            pane.program_resume = None;
        }
    }
}

/// `None` when a suppression file exists but cannot be proven private.
/// Absence is an empty list, not a failure.
fn load_resume_suppressions() -> Option<Vec<String>> {
    let path = resume_suppression_path();
    if !path.exists() {
        return Some(Vec::new());
    }
    let (text, private) = read_snapshot_file(&path)?;
    if !private {
        return None;
    }
    let mut fingerprints = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.len() == 64
            && line.bytes().all(|byte| byte.is_ascii_hexdigit())
            && !fingerprints.iter().any(|item: &String| item == line)
        {
            fingerprints.push(line.to_string());
        }
        if fingerprints.len() == RESUME_SUPPRESSION_LIMIT {
            break;
        }
    }
    Some(fingerprints)
}

fn write_resume_suppressions(fingerprints: &[String]) -> bool {
    use std::io::Write;
    let dir = session_dir();
    ensure_private_dir(&dir);
    if !dir.is_dir() {
        return false;
    }
    let dest = resume_suppression_path();
    let temp = dir.join(format!(
        "resume-suppressions.{}.{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = fs::remove_file(&temp);
    let Some(mut file) = crate::platform::create_private_file(&temp) else {
        return false;
    };
    let mut body = String::new();
    for fingerprint in fingerprints {
        body.push_str(fingerprint);
        body.push('\n');
    }
    if file.write_all(body.as_bytes()).is_err() || file.sync_all().is_err() {
        drop(file);
        let _ = fs::remove_file(&temp);
        return false;
    }
    drop(file);
    if crate::platform::atomic_replace_file(&temp, &dest).is_err() {
        let _ = fs::remove_file(&temp);
        return false;
    }
    true
}

fn read_snapshot_file(path: &std::path::Path) -> Option<(String, bool)> {
    use std::io::Read;
    let (mut file, private) = open_snapshot_file(path)?;
    let mut data = String::new();
    file.read_to_string(&mut data).ok()?;
    Some((data, private))
}

fn open_snapshot_file(path: &std::path::Path) -> Option<(fs::File, bool)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        {
            options.custom_flags(libc::O_NOFOLLOW);
        }
        if let Ok(file) = options.open(path) {
            let private = crate::platform::opened_file_is_user_private(&file);
            return Some((file, private));
        }
        // A symlink or other untrusted node can still supply layout, never hints.
        let file = fs::File::open(path).ok()?;
        Some((file, false))
    }
    #[cfg(not(unix))]
    {
        let file = fs::File::open(path).ok()?;
        let private = crate::platform::opened_file_is_user_private(&file);
        Some((file, private))
    }
}

fn abandon_snapshot_temp(temp: SnapshotTemp) {
    let SnapshotTemp { path, file, .. } = temp;
    drop(file);
    let _ = fs::remove_file(path);
}

fn snapshot_has_program_resume(snap: &SessionSnapshot) -> bool {
    snap.workspaces.iter().any(|workspace| {
        workspace.tabs.iter().any(|tab| {
            tab.panes
                .iter()
                .any(|(_, pane)| pane.program_resume.is_some())
        })
    })
}

fn snapshot_json(snap: &SessionSnapshot, include_resume: bool) -> Option<String> {
    if include_resume {
        return serde_json::to_string_pretty(snap).ok();
    }
    let mut value = serde_json::to_value(snap).ok()?;
    let workspaces = value.get_mut("workspaces")?.as_array_mut()?;
    for workspace in workspaces {
        let Some(tabs) = workspace
            .get_mut("tabs")
            .and_then(|tabs| tabs.as_array_mut())
        else {
            continue;
        };
        for tab in tabs {
            let Some(panes) = tab.get_mut("panes").and_then(|panes| panes.as_array_mut()) else {
                continue;
            };
            for pane in panes {
                let Some(record) = pane.get_mut(1).and_then(|record| record.as_object_mut()) else {
                    continue;
                };
                record.remove("program_resume");
            }
        }
    }
    serde_json::to_string_pretty(&value).ok()
}

struct SnapshotTemp {
    path: PathBuf,
    file: fs::File,
    private: bool,
}

fn create_snapshot_temp(dir: &std::path::Path, private: bool) -> Option<SnapshotTemp> {
    let path = fresh_snapshot_temp(dir)?;
    let file = if private {
        crate::platform::create_private_file(&path)?
    } else {
        open_redacted_temp(&path)?
    };
    Some(SnapshotTemp {
        path,
        file,
        private,
    })
}

/// Unix never falls back to a shared temporary file. Windows may store a
/// redacted snapshot when an owner-only ACL cannot be proven.
#[cfg(unix)]
fn open_redacted_temp(_path: &std::path::Path) -> Option<fs::File> {
    None
}

#[cfg(not(unix))]
fn open_redacted_temp(path: &std::path::Path) -> Option<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .ok()
}

fn fresh_snapshot_temp(dir: &std::path::Path) -> Option<PathBuf> {
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).ok()?;
    let mut name = String::from("session-");
    for byte in nonce {
        name.push(char::from(b"0123456789abcdef"[(byte >> 4) as usize]));
        name.push(char::from(b"0123456789abcdef"[(byte & 0x0f) as usize]));
    }
    name.push_str(".tmp");
    Some(dir.join(name))
}

#[cfg(test)]
mod diff_snap_schema_tests {
    use super::*;

    #[test]
    fn older_sessions_default_to_no_closed_workspace_paths() {
        let snapshot: SessionSnapshot = serde_json::from_value(serde_json::json!({
            "version": 1,
            "active_ws": 0,
            "workspaces": [],
        }))
        .unwrap();
        assert!(snapshot.closed_workspace_paths.is_empty());
    }

    #[test]
    fn diff_snapshot_display_state_defaults_without_dropping_the_session() {
        let path = crate::diff::RepoPath::from_path(std::path::Path::new("src/lib.rs")).unwrap();
        let snap = DiffSnap {
            root: PathBuf::from("repo"),
            key: crate::diff::DiffKey {
                repo_id: "repo".into(),
                worktree_id: "tree".into(),
                layer: crate::diff::DiffLayer::Worktree,
                old_path: Some(path.clone()),
                new_path: Some(path),
            },
            status: crate::diff::DiffFileStatus::Modified,
            preference: crate::diff::DiffLayoutPreference::Split,
            scroll: 4,
            selected: 5,
            selected_side: crate::diff::DiffSide::Old,
            horizontal: 6,
            wrap: true,
            context_lines: 7,
            show_line_numbers: false,
        };
        let mut value = serde_json::to_value(snap).unwrap();
        let object = value.as_object_mut().unwrap();
        for key in [
            "preference",
            "scroll",
            "selected",
            "selected_side",
            "horizontal",
            "wrap",
            "context_lines",
            "show_line_numbers",
        ] {
            object.remove(key);
        }

        let restored: DiffSnap = serde_json::from_value(value).unwrap();
        assert_eq!(restored.preference, crate::diff::DiffLayoutPreference::Auto);
        assert_eq!(restored.scroll, 0);
        assert_eq!(restored.selected, 0);
        assert_eq!(restored.selected_side, crate::diff::DiffSide::New);
        assert_eq!(restored.horizontal, 0);
        assert!(!restored.wrap);
        assert_eq!(restored.context_lines, 3);
        assert!(restored.show_line_numbers);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A CLI in a pane/module targets the injected socket (its own server), not
    /// the home-derived default — so `luvus …` inside a dev pane reaches the dev
    /// server, and a module action opening a pane hits the right instance.
    #[test]
    fn cli_socket_path_prefers_the_injected_socket() {
        let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = std::env::var_os("LUVUS_SOCKET_PATH");

        std::env::set_var("LUVUS_SOCKET_PATH", "/tmp/injected-luvus.sock");
        assert_eq!(cli_socket_path(), PathBuf::from("/tmp/injected-luvus.sock"));

        // Empty is treated as unset → falls back to the home-derived socket.
        std::env::set_var("LUVUS_SOCKET_PATH", "");
        assert_eq!(cli_socket_path(), socket_path());

        std::env::remove_var("LUVUS_SOCKET_PATH");
        assert_eq!(cli_socket_path(), socket_path());

        match saved {
            Some(v) => std::env::set_var("LUVUS_SOCKET_PATH", v),
            None => std::env::remove_var("LUVUS_SOCKET_PATH"),
        }
    }

    #[test]
    fn snapshot_uses_the_live_process_identity_before_sidebar_detection_catches_up() {
        let manifests = crate::detect::Manifests::builtin();
        let commands = vec![
            "/bin/zsh -l".to_string(),
            "codex --sandbox workspace-write".to_string(),
        ];

        assert_eq!(
            snapshot_agent(&manifests, Some(&commands), "zsh"),
            "codex",
            "a running resumable agent must not be snapshotted as its shell"
        );
        assert_eq!(
            snapshot_agent(&manifests, None, "zsh"),
            "zsh",
            "without a process scan, retain the existing safe fallback"
        );
    }

    #[test]
    fn external_terminal_sessions_remain_claimed_for_restorable_panes() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let _env = test_env("external-session-claim");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let external = app.layout().focus;
        app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
            KeyCode::Char(' '),
            KeyModifiers::CONTROL,
        )));
        app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::NONE,
        )));
        let restorable = app.layout().focus;
        assert_ne!(external, restorable);

        app.backend_non_restorable.insert(external);
        let external_status = app.status.get_mut(&external).unwrap();
        external_status.agent = "claude".into();
        external_status.agent_session = Some(crate::app::AgentSession {
            agent: "claude".into(),
            session_id: "external-session".into(),
        });
        app.status.get_mut(&restorable).unwrap().agent = "claude".into();

        let evidence = capture_session_evidence(&app);
        assert!(evidence
            .claimed
            .contains(&("claude".into(), "external-session".into())));
        assert!(!evidence.out.contains_key(&external));
        let cwd = app.panes[&restorable].cwd.clone();
        assert_eq!(
            evidence.unbound.get(&("claude".into(), cwd)),
            Some(&vec![restorable])
        );
    }

    #[test]
    fn pane_screen_opt_out_removes_terminal_content_from_session_json() {
        let _env = test_env("pane-screen-opt-out");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        app.panes
            .get(&pane)
            .unwrap()
            .engine
            .lock()
            .unwrap()
            .advance(b"\x1b[2J\x1b[HLUVUS-PRIVATE-SCREEN-MARKER");

        assert!(save(&app));
        let default_snapshot = fs::read_to_string(session_path()).unwrap();
        assert!(
            default_snapshot.contains("LUVUS-PRIVATE-SCREEN-MARKER"),
            "screen persistence remains enabled by default"
        );

        app.config.session.persist_pane_screen = false;
        assert!(save(&app));
        let private_snapshot = fs::read_to_string(session_path()).unwrap();
        assert!(!private_snapshot.contains("LUVUS-PRIVATE-SCREEN-MARKER"));
        assert!(
            !private_snapshot.contains("\"screen\""),
            "the field is omitted rather than serialized as null"
        );
        assert!(load().unwrap().workspaces.iter().all(|workspace| workspace
            .tabs
            .iter()
            .flat_map(|tab| &tab.panes)
            .all(|(_, pane)| pane.screen.is_none())));
    }

    // The control sockets grant command execution as the user, so the state
    // dir must be owner-only (0700) and each bound socket 0600 — regardless of
    // the process umask (see `ensure_config_dir` / `transport::bind`).
    #[test]
    fn closing_the_final_project_saves_the_home_terminal_replacement() {
        let _env = test_env("home-replacement-save");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(save(&app));
        assert!(session_path().exists(), "a live session snapshots");
        // Close the only pane. The project must not come back, but Luvus remains
        // usable through one neutral terminal rooted at home.
        let id = app.layout().focus;
        app.handle_event(crate::event::AppEvent::PtyExit(id));
        let home = crate::platform::home_dir().expect("test host has a home directory");
        assert_eq!(app.workspaces.len(), 1);
        assert!(crate::platform::same_path(&app.workspaces[0].cwd, &home));
        assert!(save(&app));
        let saved = load().expect("the replacement terminal is persisted");
        assert_eq!(saved.workspaces.len(), 1);
        assert!(crate::platform::same_path(&saved.workspaces[0].cwd, &home));
    }

    #[test]
    fn save_reports_failure_when_the_atomic_temp_file_cannot_be_created() {
        let _env = test_env("save-failure");
        let (tx, _rx) = std::sync::mpsc::channel();
        let app = App::new(80, 24, tx).unwrap();
        let dir = session_path()
            .parent()
            .expect("session path has a parent")
            .to_path_buf();
        let _ = fs::remove_dir_all(&dir);
        fs::write(&dir, b"not-a-directory").unwrap();

        assert!(!save(&app), "the caller must retain its retry state");
        assert!(dir.is_file(), "the session directory was not recreated");
    }

    #[test]
    fn resume_secrets_stay_out_of_a_precreated_temp_file() {
        let _env = test_env("resume-snapshot-private");
        let (tx, _rx) = std::sync::mpsc::channel();
        let app = App::new(80, 24, tx).unwrap();
        let id = app.layout().focus;
        let cwd = app.panes[&id].cwd.clone();
        let secret = "resume-secret-argument";
        app.panes[&id].resume().lock().unwrap().install_private(
            crate::terminal::program_resume::PrivateResume {
                argv: vec!["nvim".into(), secret.into()],
                reported_cwd: Some(cwd.clone()),
                owner_cwd: Some(cwd),
                owner: 1,
                start: "start".into(),
                user: "user".into(),
                reported_at: 1,
                direct: false,
                depth: 1,
            },
        );
        let planted = session_path().with_extension("json.tmp");
        fs::write(&planted, b"PLANTED").unwrap();
        fs::set_permissions(&planted, fs::Permissions::from_mode(0o666)).unwrap();

        assert!(save(&app));
        assert_eq!(fs::read(&planted).unwrap(), b"PLANTED");
        let saved = fs::read_to_string(session_path()).unwrap();
        assert!(saved.contains(secret));
        let mode = fs::metadata(session_path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "snapshot mode {mode:o}");
        let leftovers = fs::read_dir(planted.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with("session-") && name.ends_with(".tmp")
            });
        assert!(!leftovers, "a private temp file was left behind");
    }

    #[test]
    fn state_dir_and_sockets_are_owner_only() {
        let _env = test_env("perms");
        let dir = ensure_config_dir();
        let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "state dir is chmod 0700, got {mode:o}");

        let sock = dir.join("t.sock");
        let _listener = crate::ipc::transport::bind(&sock).unwrap();
        let mode = fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "socket is chmod 0600, got {mode:o}");
    }
}

#[cfg(test)]
mod title_resolution_tests {
    use super::*;

    /// Two Codex panes share a directory, so the directory alone cannot say
    /// which conversation is whose. A pane whose title names its thread still
    /// resolves, even one resumed from the picker before any new prompt; the
    /// pane beside it stays unbound rather than taking a guess.
    #[test]
    fn a_titled_codex_pane_resolves_beside_another_in_its_directory() {
        let _env = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let codex = std::env::temp_dir().join(format!("luvus-titled-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&codex);
        let work = codex.join("work");
        let sessions = codex.join("sessions/2026/09/30");
        std::fs::create_dir_all(&sessions).unwrap();
        for id in ["01a0-named", "01a0-other"] {
            let meta =
                serde_json::json!({"type": "session_meta", "payload": {"id": id, "cwd": work}});
            std::fs::write(
                sessions.join(format!("rollout-2026-09-30T10-00-00-{id}.jsonl")),
                format!("{meta}\n"),
            )
            .unwrap();
        }
        std::fs::write(
            codex.join("session_index.jsonl"),
            r#"{"id":"01a0-named","thread_name":"core-luvus"}"#,
        )
        .unwrap();
        let previous = std::env::var_os("CODEX_HOME");
        std::env::set_var("CODEX_HOME", &codex);

        let resolve = |titles: &[(u32, &str)], claimed: &[&str]| {
            resolve_pane_sessions(SessionEvidence {
                out: HashMap::new(),
                claimed: claimed
                    .iter()
                    .map(|id| ("codex".to_string(), id.to_string()))
                    .collect(),
                unbound: HashMap::from([(
                    ("codex".to_string(), work.clone()),
                    vec![PaneId(1), PaneId(2)],
                )]),
                titles: titles
                    .iter()
                    .map(|(id, title)| (PaneId(*id), title.to_string()))
                    .collect(),
                workers: HashSet::new(),
            })
        };
        let named = Some(("codex".to_string(), "01a0-named".to_string()));

        let out = resolve(&[(1, "core-luvus | work"), (2, "work")], &[]);
        assert_eq!(out[&PaneId(1)], named);
        assert_eq!(
            out[&PaneId(2)],
            None,
            "the other pane does not inherit the directory's remaining session"
        );

        let out = resolve(&[(1, "core-luvus | work"), (2, "core-luvus | work")], &[]);
        assert_eq!(
            (&out[&PaneId(1)], &out[&PaneId(2)]),
            (&None, &None),
            "two panes name it"
        );

        let out = resolve(&[(1, "core-luvus | work")], &["01a0-named"]);
        assert_eq!(
            out[&PaneId(1)],
            None,
            "a hook already bound it to another pane"
        );

        match previous {
            Some(value) => std::env::set_var("CODEX_HOME", value),
            None => std::env::remove_var("CODEX_HOME"),
        }
        let _ = std::fs::remove_dir_all(&codex);
    }

    #[test]
    fn a_scheduled_worker_title_never_resolves_its_own_run() {
        let _env = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let codex =
            std::env::temp_dir().join(format!("luvus-titled-worker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&codex);
        let work = codex.join("work");
        let sessions = codex.join("sessions/2026/10/14");
        std::fs::create_dir_all(&sessions).unwrap();
        for id in ["01a0-named", "01a0-other"] {
            let meta =
                serde_json::json!({"type": "session_meta", "payload": {"id": id, "cwd": work}});
            std::fs::write(
                sessions.join(format!("rollout-2026-10-14T10-00-00-{id}.jsonl")),
                format!("{meta}\n"),
            )
            .unwrap();
        }
        std::fs::write(
            codex.join("session_index.jsonl"),
            r#"{"id":"01a0-named","thread_name":"nightly-review"}"#,
        )
        .unwrap();
        let previous = std::env::var_os("CODEX_HOME");
        std::env::set_var("CODEX_HOME", &codex);

        // Pane 1 is the scheduled worker in every case.
        let resolve = |panes: &[u32], titles: &[(u32, &str)]| {
            resolve_pane_sessions(SessionEvidence {
                out: HashMap::new(),
                claimed: HashSet::new(),
                unbound: HashMap::from([(
                    ("codex".to_string(), work.clone()),
                    panes.iter().map(|id| PaneId(*id)).collect(),
                )]),
                titles: titles
                    .iter()
                    .map(|(id, title)| (PaneId(*id), title.to_string()))
                    .collect(),
                workers: HashSet::from([PaneId(1)]),
            })
        };

        let out = resolve(&[1], &[(1, "nightly-review | work")]);
        assert_eq!(out[&PaneId(1)], None, "its title names its own run");

        let out = resolve(
            &[1, 2],
            &[(1, "nightly-review | work"), (2, "nightly-review | work")],
        );
        assert_eq!(
            (&out[&PaneId(1)], &out[&PaneId(2)]),
            (&None, &None),
            "a name the worker shares stays ambiguous"
        );

        let out = resolve(&[1, 2], &[(1, "nightly-review | work"), (2, "work")]);
        assert_eq!(
            (&out[&PaneId(1)], &out[&PaneId(2)]),
            (&None, &None),
            "the pane beside it does not inherit a remaining session"
        );

        match previous {
            Some(value) => std::env::set_var("CODEX_HOME", value),
            None => std::env::remove_var("CODEX_HOME"),
        }
        let _ = std::fs::remove_dir_all(&codex);
    }
}
