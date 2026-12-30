//! Messages flowing into the main loop from input/PTY threads and (in server
//! mode) from client connections.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;
use std::sync::Arc;

use ratatui::crossterm::event::{KeyEvent, MouseEvent};

use crate::ids::PaneId;
use crate::ipc::protocol::ServerMessage;
use crate::ipc::protocol::SurfaceInterest;
use crate::terminal::theme_probe::TerminalColors;

/// Input originating from one attached display client. Keeping the source id at
/// the server boundary lets the server select that client's geometry before it
/// performs hit-testing or forwards bytes to a pane.
pub enum ClientInput {
    Key(KeyEvent),
    Mouse(MouseEvent),
    Paste(String),
    PasteImage(PathBuf),
    Resize {
        cols: u16,
        rows: u16,
        cell_width_px: u16,
        cell_height_px: u16,
    },
}

pub struct ProcScan {
    pub commands: Option<std::collections::HashMap<u32, Vec<String>>>,
    pub resume: Vec<(crate::ids::PaneId, u32, String, bool)>,
    /// Restored foreground jobs. `true` means the shell still has a live
    /// descendant; there is no reporting pid to key.
    pub foreground: Vec<(crate::ids::PaneId, bool)>,
    /// For pane roots with current OSC 7501 reports: when the oldest process
    /// below the root started. `None` when that could not be read.
    pub child_started: std::collections::HashMap<u32, Option<std::time::Duration>>,
}

impl ProcScan {
    #[cfg(test)]
    pub fn commands(commands: Option<std::collections::HashMap<u32, Vec<String>>>) -> Self {
        Self {
            commands,
            resume: Vec::new(),
            foreground: Vec::new(),
            child_started: std::collections::HashMap::new(),
        }
    }
}

/// Lifecycle results that can change the snapshot taken at shutdown.
/// Other queued events are dropped: the process is already leaving.
/// Normal exits settle only once both `PtyReaped` and `PtyIoClosed` have been
/// applied, in either order; a single half of the pair does not close the pane.
pub(crate) fn settles_before_snapshot(event: &AppEvent) -> bool {
    matches!(
        event,
        AppEvent::IoCompleted(_)
            | AppEvent::PtyReady { .. }
            | AppEvent::PtyExit(_)
            | AppEvent::PtyIoClosed(_)
            | AppEvent::PtyReaped(_, _)
    )
}

pub enum AppEvent {
    IoCompleted(crate::app::io_jobs::Completion),
    Key(KeyEvent),
    Mouse(MouseEvent),
    Paste(String),
    /// A validated PNG staged in the selected server's private directory.
    PasteImage(PathBuf),
    Resize,
    /// The given pane produced output; the screen changed.
    PtyData(PaneId),
    /// Coalesced terminal metadata wake, separate from PTY repaint rearming.
    ProgramStatusChanged(PaneId),
    /// Deferred PTY spawn failed before a child result was available.
    PtyExit(PaneId),
    /// The PTY reader finished draining output (which can precede reaping).
    PtyIoClosed(PaneId),
    /// The child was reaped; its process status is independent of PTY EOF.
    PtyReaped(PaneId, PtyExitStatus),
    /// Coalesced overload notification for all input sources, including replies.
    PtyInputRejected(PaneId),
    /// A deferred pane finished opening its PTY and now owns a root process and
    /// stable terminal-backend identity. Pending panes are deliberately absent
    /// from public inventory until this event is applied by the app loop.
    PtyReady {
        id: PaneId,
        cwd: std::path::PathBuf,
        /// Basename of the process that actually became the PTY root.
        launched_command: Option<String>,
        /// The requested program could not be spawned, so the fallback shell
        /// is the root. A resumed hint must not keep the missing program's name.
        used_fallback: bool,
    },
    /// A terminal-backend create finished its filesystem and PTY work off-loop.
    /// The app loop performs only the bounded layout/index commit and response.
    BackendCreateReady {
        id: String,
        reply: Sender<String>,
        pane_id: PaneId,
        cwd: std::path::PathBuf,
        branch: Option<String>,
        worktree: Option<crate::git::WorktreeMembership>,
        commit: crate::terminal::backend::CreateCommit,
        result: Result<crate::terminal::pty::Pane, String>,
    },
    /// Just before the background worker spawns a PTY, ask the app owner to
    /// check the current deletion set and sibling destination.
    BackendCreatePreflight {
        cwd: std::path::PathBuf,
        placement: crate::terminal::backend::CreatePlacement,
        reply: Sender<Result<(), crate::terminal::backend::BackendError>>,
    },
    /// Resolve and validate an opt-in ANSI stream target on the single-writer
    /// app loop. Only cloneable read handles leave the loop; capture and socket
    /// writes happen on the requesting API worker.
    BackendObserve {
        params: serde_json::Value,
        reply: Sender<
            Result<crate::terminal::backend::ObserveTarget, crate::terminal::backend::BackendError>,
        >,
    },
    /// Size one terminal for an API control stream. The server loop answers it
    /// with its client set in hand, so native render clients keep geometry
    /// authority; a local single-process UI always refuses.
    BackendViewport {
        params: serde_json::Value,
        reply: Sender<Result<serde_json::Value, crate::terminal::backend::BackendError>>,
    },
    /// A binary client attached (server mode); `messages` feeds its socket writer.
    ClientConnected {
        id: u64,
        messages: Sender<ServerMessage>,
        /// At most one rendered frame may wait behind the socket writer. Control
        /// messages use the unbounded sender above, so clipboard writes and
        /// detach notifications can never be dropped merely because a frame is
        /// already queued.
        frame_pending: Arc<AtomicBool>,
        cols: u16,
        rows: u16,
        terminal_colors: Option<TerminalColors>,
        /// `false` means the probe has not finished. `true` with `None` is an
        /// explicit report that this display has no host colors.
        colors_known: bool,
        interest: crate::ipc::protocol::SurfaceInterest,
    },
    /// A binary client detached.
    ClientDetach {
        id: u64,
    },
    /// A later host-color report from one attached display.
    ClientTerminalColors {
        id: u64,
        colors: Option<TerminalColors>,
    },
    /// Host colors observed by a monolithic local client. Windows keeps the
    /// variant for one event enum, but its host-input reader does not emit it.
    #[cfg_attr(windows, allow(dead_code))]
    HostTerminalColors(TerminalColors),
    /// Change one client's frame/input ownership without closing its transport.
    ClientSurfaceInterest {
        id: u64,
        interest: SurfaceInterest,
    },
    ClientPrepareSurface {
        id: u64,
        ticket: u64,
        cols: u16,
        rows: u16,
    },
    ClientShellDockLayout {
        id: u64,
        layout: crate::ipc::protocol::ShellDockLayout,
    },
    ClientShellSidebars {
        id: u64,
        state: crate::ipc::protocol::ShellSidebars,
    },
    ClientShellWorkspaceFocus {
        id: u64,
        workspace_id: String,
    },
    ClientShellWorkspaceMenu {
        id: u64,
        workspace_id: String,
        col: u16,
        row: u16,
    },
    /// The owner-local client switched from its remote-machine form back to
    /// the server-rendered workspace picker.
    ClientOpenWorkspacePicker {
        id: u64,
    },
    /// A display client reported its cell size in pixels, once after the handshake
    /// and again on resize. This is passive metadata, not interaction: it must not
    /// promote the reporting client to foreground or disturb render baselines.
    ClientCellPixels {
        id: u64,
        cell_width_px: u16,
        cell_height_px: u16,
    },
    /// The display finished its Kitty graphics query. Only `supported` may
    /// receive placements or make a foreground `a=q` succeed.
    ClientHostGraphics {
        id: u64,
        supported: bool,
    },
    /// Input from a binary display client. The server unwraps this only after
    /// activating the correct per-client viewport; it never reaches `App`.
    ClientInput {
        id: u64,
        input: ClientInput,
    },
    /// Native clipboard helper confirmed an exact foreground copy.
    ClientClipboardSucceeded {
        id: u64,
        receipt: u64,
    },
    /// Native clipboard helper confirmed a monolithic `--local` copy.
    LocalClipboardSucceeded,
    /// A module subprocess finished; fill in its log entry.
    ModuleCommandFinished {
        log_id: u64,
        code: Option<i32>,
        out: String,
        err: String,
    },
    /// The periodic resumable-session disk scan finished (run on a worker
    /// thread — the scan walks agent session stores and must never block the
    /// event loop).
    SessionsScanned(Vec<crate::agent::SessionInfo>),
    /// Bounded FILES fuzzy results, fenced by filter instance and query generation.
    FileFilterResults {
        instance: u64,
        generation: u64,
        rows: Vec<crate::files::VisibleRow>,
        partial: bool,
    },
    /// A FILES-dock directory read finished (docs/38): its sorted entries, run
    /// on a worker thread so the tree never blocks a frame on `read_dir`.
    /// `entries` is `None` when the directory could not be read.
    DirRead {
        path: std::path::PathBuf,
        entries: Option<Vec<crate::files::Entry>>,
    },
    /// A bounded global-finder file-path catalog completed off the app loop.
    SearchFilesIndexed {
        instance: u64,
        catalogs: Vec<(
            usize,
            String,
            std::path::PathBuf,
            crate::search::files::FileCatalog,
        )>,
    },
    /// Fuzzy file/output scoring completed on the finder's dedicated worker.
    SearchResults {
        instance: u64,
        generation: u64,
        matches: Vec<crate::search::SearchMatch>,
        total: usize,
        capped: bool,
    },
    /// Bounded result rows returned by other running named-session owners.
    SearchFederatedResults {
        instance: u64,
        generation: u64,
        matches: Vec<crate::search::SearchMatch>,
        total: usize,
        partial: bool,
    },
    /// A target in another session was revalidated and focused by its owner.
    SearchHandoffReady {
        session: String,
        result: Result<(), String>,
    },
    /// A user-requested snapshot of known named sessions completed off-loop.
    NamedSessionsLoaded {
        generation: u64,
        result: Result<Vec<crate::session::SessionInfo>, String>,
    },
    /// A stop request for a named session finished (from the session-menu context menu).
    NamedSessionStopped {
        generation: u64,
        name: String,
        result: Result<(), String>,
    },
    /// A delete request for a stopped named session finished off the app loop.
    NamedSessionDeleted {
        generation: u64,
        name: String,
        result: Result<(), String>,
    },
    /// A selected named session is ready for this client to attach.
    NamedSessionPrepared {
        generation: u64,
        name: String,
        result: Result<(), crate::app::session_menu::NamedSessionOpenError>,
    },
    /// One structured Git status scan feeds FILES tint and DIFF (docs/88).
    DiffStatus {
        token: u64,
        visible_root: std::path::PathBuf,
        result: Result<crate::diff::DiffSnapshot, String>,
    },
    /// The native watch on the active repository saw a relevant change, so
    /// FILES and DIFF may need a fresh Git status (docs/88).
    RepoChanged,
    /// One selected file's bounded diff finished loading off the app loop.
    DiffLoaded {
        id: PaneId,
        token: u64,
        result: Result<crate::diff::LoadedDiff, String>,
    },
    DiffNotesLoaded {
        review_id: String,
        generation: u64,
        result: Result<
            (
                Vec<crate::diff::ReviewNote>,
                crate::diff::notes::ReviewProgress,
            ),
            String,
        >,
    },
    DiffNoteSaved {
        note: crate::diff::ReviewNote,
        result: Result<(), String>,
    },
    DiffNoteRemoved {
        id: String,
        result: Result<(), String>,
    },
    DiffProgressSaved {
        result: Result<(), String>,
    },
    /// A file-view read finished (docs/38 FILE-3): applied to the view leaf `id`,
    /// but only if it is still the newest read that leaf asked for.
    ///
    /// A preview leaf is repointed at a new file without cancelling the read
    /// already in flight (`set_view_file`), and reads finish out of order.
    /// `token` is the `FileView::read_token` the read was issued with and is the
    /// invariant: newest wins. `path` is the file it carries — redundant while
    /// every scheduler bumps the token, kept as a cheap backstop so a future one
    /// that forgets cannot put another file's contents in this view.
    FileRead {
        id: PaneId,
        path: std::path::PathBuf,
        token: u64,
        load: crate::files::FileLoad,
    },
    /// Per-line git change markers for a file view finished computing
    /// (docs/38 + docs/30). Guarded exactly like `FileRead`, and it matters more
    /// here: markers ride the *same* worker after the text, so they are the
    /// later of the two to land.
    FileChanges {
        id: PaneId,
        path: std::path::PathBuf,
        token: u64,
        changes: Vec<crate::git::local::ChangeSpan>,
    },
    /// An explicit Markdown/Mermaid preview finished reading and parsing.
    /// Token + path + kind make stale results harmless when a view changes.
    PreviewRead {
        id: PaneId,
        path: std::path::PathBuf,
        kind: crate::files::preview::PreviewKind,
        token: u64,
        load: crate::files::preview::PreviewLoad,
    },
    /// A width-specific immutable preview layout finished off the app loop.
    PreviewLayout {
        id: PaneId,
        path: std::path::PathBuf,
        kind: crate::files::preview::PreviewKind,
        token: u64,
        key: crate::files::preview::LayoutKey,
        layout: std::sync::Arc<crate::files::preview::PreviewLayout>,
    },
    /// The periodic process scan finished: command lines running under each
    /// pane's child pid, from one `ps`. `None` means the platform cannot tell
    /// (Windows) or `ps` failed — detection then falls back to text heuristics
    /// rather than concluding that no agent is running.
    ProcScanned(ProcScan),
    /// One process-table snapshot resolved every requested pane cwd, plus
    /// branches for the affected stable workspace roots. Process and Git probes
    /// run off-loop; the app loop only validates and mutates.
    CwdScanned {
        panes: Vec<(crate::ids::PaneId, crate::platform::PaneCwdEvidence)>,
        branches: Vec<(String, Option<String>)>,
    },
    /// A Mission Control usage scan finished (docs/54, MC-2/MC-4): best-effort
    /// tokens/context/cost keyed by agent + session id, read off-loop from native
    /// agent stores, plus each ledger's mtime so unchanged sessions stay cached.
    UsageScanned {
        request: crate::mission::MissionUsageRequest,
        scanned: Vec<crate::mission::UsageKey>,
        usage: std::collections::HashMap<crate::mission::UsageKey, crate::mission::AgentUsage>,
        mtimes: std::collections::HashMap<crate::mission::UsageKey, std::time::SystemTime>,
        /// Integration-owned keys excluded when this worker started. Carrying
        /// the snapshot prevents a late result from reclassifying report data
        /// as native after pane ownership changes.
        report_owned: Vec<crate::mission::UsageKey>,
    },
    /// A git-tab fetch finished; apply it to the matching `GitView`.
    GitData {
        view: u64,
        payload: crate::git::GitPayload,
    },
    /// A task's quality-gate command finished (ORCH-5): exit 0 → Done, else held
    /// at Review with the captured output.
    TaskGateFinished {
        task: String,
        generation: u64,
        attempt: u32,
        code: Option<i32>,
        out: String,
    },
    /// A task branch finished integrating in the dedicated background
    /// worktree. Git runs off-loop; the app owner validates and commits the
    /// resulting task transition, event, and optional API reply.
    TaskMergeFinished {
        task: String,
        branch: String,
        previous: crate::orch::TaskStatus,
        integration_branch: String,
        result: Result<crate::git::local::MergeOutcome, String>,
        reply: Option<(String, Sender<String>)>,
    },
    /// The background update check found a newer release than this build (the
    /// version string, e.g. `"0.9.3"`). Shows the indicator by the version number.
    UpdateAvailable(String),
    /// An *asked-for* check finished (the changelog's "Check for updates"
    /// button). Carries the outcome so the answer can be shown either way.
    UpdateChecked(crate::update::CheckOutcome),
    /// A control-API request from a CLI invocation or module process. Arrives on
    /// the same channel as every other event so the loop wakes immediately —
    /// draining it on the idle tick would add a tick's latency to every CLI call.
    Api(crate::ipc::api::ApiRequest),
    /// A home-level theme scan completed on an API worker. The app loop only
    /// swaps the validated in-memory registry and applies the selected theme.
    ThemeReloaded {
        id: String,
        registry: crate::theme::ThemeRegistry,
        reply: Sender<String>,
    },
    /// Config file IO and parsing completed on the socket worker. The app loop
    /// only validates and swaps the resulting live configuration.
    ConfigReloaded {
        id: String,
        /// Boxed: the whole config is by far the largest thing any event
        /// carries, and every other `AppEvent` in the channel would otherwise
        /// be padded to its size.
        config: Box<crate::config::Config>,
        reply: Sender<String>,
    },
    /// Agent manifest IO and parsing completed on the socket worker.
    ManifestsReloaded {
        id: String,
        manifests: crate::detect::Manifests,
        reply: Sender<String>,
    },
    /// Settings requested removal of an installed theme. Filesystem validation,
    /// dependency checks, removal, and the follow-up scan all run on a worker;
    /// the app loop only swaps the completed registry and reports the outcome.
    ThemeUninstalled {
        id: String,
        result: Result<crate::theme::ThemeRegistry, String>,
    },
    /// A `wait.output` request (docs/81): reply once the pane's output contains
    /// the needle, or the deadline elapses. Carries its own reply channel so
    /// the connection can block without ever polling the loop.
    WaitOutput {
        id: String,
        pane: String,
        needle: String,
        timeout: Option<std::time::Duration>,
        reply: Sender<String>,
        cancelled: Arc<AtomicBool>,
    },
    /// Park an agent-state wait on the single-writer app loop. Registration and
    /// the initial comparison happen atomically relative to state transitions.
    AgentWait {
        id: String,
        pane: String,
        states: Vec<String>,
        timeout: Option<std::time::Duration>,
        reply: Sender<String>,
        cancelled: Arc<AtomicBool>,
    },
    /// One server-owned agent launch. Pane selection/creation, command
    /// submission, readiness detection, and naming stay on the app loop so a
    /// client cannot interleave independent requests between those phases.
    AgentStart {
        id: String,
        params: serde_json::Value,
        reply: Sender<String>,
        cancelled: Arc<AtomicBool>,
    },
    /// Atomically queue one prompt and optionally park until the resulting turn
    /// reaches a requested semantic state. Output revision evidence covers fast
    /// turns whose Working state starts and finishes between detection ticks.
    AgentPrompt {
        id: String,
        params: serde_json::Value,
        reply: Sender<String>,
        cancelled: Arc<AtomicBool>,
    },
    /// A termination signal arrived. The handler only writes a self-pipe; this
    /// event wakes a sleeping event loop so shutdown does not wait on a timer.
    /// Windows has no POSIX signals; the detached server stops via `server stop`.
    #[cfg_attr(not(unix), allow(dead_code))]
    Shutdown,
}

/// Portable process result retained across the PTY reader/reaper race.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PtyExitStatus {
    pub exit_code: Option<u32>,
    pub signal: Option<String>,
}

impl From<portable_pty::ExitStatus> for PtyExitStatus {
    fn from(status: portable_pty::ExitStatus) -> Self {
        let signal = status.signal().map(canonical_signal);
        Self {
            exit_code: signal.is_none().then(|| status.exit_code()),
            signal,
        }
    }
}

fn canonical_signal(signal: &str) -> String {
    // portable-pty exposes strsignal text rather than the signal number. Match
    // that same platform text to stable names without guessing from an English
    // phrase (which may be localized or differ by Unix flavor).
    #[cfg(unix)]
    for (name, number) in [
        ("SIGHUP", libc::SIGHUP),
        ("SIGINT", libc::SIGINT),
        ("SIGQUIT", libc::SIGQUIT),
        ("SIGILL", libc::SIGILL),
        ("SIGTRAP", libc::SIGTRAP),
        ("SIGABRT", libc::SIGABRT),
        ("SIGBUS", libc::SIGBUS),
        ("SIGFPE", libc::SIGFPE),
        ("SIGKILL", libc::SIGKILL),
        ("SIGUSR1", libc::SIGUSR1),
        ("SIGSEGV", libc::SIGSEGV),
        ("SIGUSR2", libc::SIGUSR2),
        ("SIGPIPE", libc::SIGPIPE),
        ("SIGALRM", libc::SIGALRM),
        ("SIGTERM", libc::SIGTERM),
        ("SIGCHLD", libc::SIGCHLD),
        ("SIGCONT", libc::SIGCONT),
        ("SIGSTOP", libc::SIGSTOP),
        ("SIGTSTP", libc::SIGTSTP),
        ("SIGTTIN", libc::SIGTTIN),
        ("SIGTTOU", libc::SIGTTOU),
        ("SIGXCPU", libc::SIGXCPU),
        ("SIGXFSZ", libc::SIGXFSZ),
    ] {
        // SAFETY: strsignal returns either a null pointer or a NUL-terminated
        // string for a valid platform signal constant. Read it immediately.
        let description = unsafe { libc::strsignal(number) };
        if !description.is_null()
            && unsafe { std::ffi::CStr::from_ptr(description) }.to_bytes() == signal.as_bytes()
        {
            return name.to_owned();
        }
    }
    signal.to_owned()
}

#[cfg(all(test, unix))]
mod tests {
    use super::PtyExitStatus;

    #[test]
    fn resource_limit_signals_use_stable_names() {
        for (number, name) in [(libc::SIGXCPU, "SIGXCPU"), (libc::SIGXFSZ, "SIGXFSZ")] {
            // SAFETY: these are valid signal constants and strsignal returns
            // a NUL-terminated description, copied by with_signal below.
            let description = unsafe { libc::strsignal(number) };
            assert!(!description.is_null());
            let raw = unsafe { std::ffi::CStr::from_ptr(description) }
                .to_str()
                .unwrap();
            let status = portable_pty::ExitStatus::with_signal(raw);
            assert_eq!(PtyExitStatus::from(status).signal.as_deref(), Some(name));
        }
    }
}
