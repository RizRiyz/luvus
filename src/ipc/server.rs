//! Headless server (M2): owns the App + PTYs, renders into an off-screen
//! buffer, and streams frames to attached clients over the binary socket.
//! Input arrives from clients; the JSON API also runs here. See docs/03, docs/08.

use crate::ipc::transport::{self, Conn};
use std::collections::{HashMap, HashSet};
use std::io::{self, BufReader};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use crate::app::App;
use crate::event::{AppEvent, ClientInput};
use crate::ipc::api;
use crate::ipc::protocol::{self, ClientMessage, ServerMessage, SurfaceInterest};
use crate::persist;
use crate::ui;

const DEFAULT_SIZE: (u16, u16) = (120, 32);
/// Minimum time between rendered frames — the fps cap during activity (60fps).
const FRAME_INTERVAL: Duration = Duration::from_millis(16);
const IDLE_PTY_REARM_INTERVAL: Duration = Duration::from_millis(100);

fn pty_rearm_interval(history_maintenance: bool, terminal_streams: usize) -> Duration {
    if history_maintenance {
        Duration::from_millis(1)
    } else if terminal_streams > 0 {
        FRAME_INTERVAL
    } else {
        IDLE_PTY_REARM_INTERVAL
    }
}
const SESSION_SAVE_DEBOUNCE: Duration = Duration::from_secs(2);
/// One main-loop pass this long delays every frame, keystroke and API reply.
const MAIN_LOOP_STALL_LOG: Duration = Duration::from_secs(1);

/// Logs a main-loop pass long enough to freeze the UI, so a reported hang
/// can be matched to the server's own timeline.
fn log_main_loop_stall(busy: Duration) {
    if busy < MAIN_LOOP_STALL_LOG {
        return;
    }
    let duration_ms = u64::try_from(busy.as_millis()).unwrap_or(u64::MAX);
    crate::logging::event(
        crate::logging::EventKind::ServerStall,
        &[crate::logging::Field::DurationMs(duration_ms)],
    );
}

fn frame_wait(elapsed_since_attempt: Duration) -> Duration {
    FRAME_INTERVAL
        .saturating_sub(elapsed_since_attempt)
        .max(Duration::from_millis(1))
}

fn frame_cadence_ready(elapsed_since_attempt: Duration) -> bool {
    elapsed_since_attempt >= FRAME_INTERVAL
}

static FRAMES_SENT: AtomicU64 = AtomicU64::new(0);
static FULL_FRAMES_SENT: AtomicU64 = AtomicU64::new(0);
static DIFF_RUNS_SENT: AtomicU64 = AtomicU64::new(0);
static FRAME_BYTES_SENT: AtomicU64 = AtomicU64::new(0);
static RENDER_PASSES: AtomicU64 = AtomicU64::new(0);
static CLIENT_PROJECTIONS: AtomicU64 = AtomicU64::new(0);
static CHANGED_PROJECTIONS: AtomicU64 = AtomicU64::new(0);
static UNCHANGED_PROJECTIONS: AtomicU64 = AtomicU64::new(0);
static FRAMES_ENQUEUED: AtomicU64 = AtomicU64::new(0);
static FRAMES_BACKPRESSURED: AtomicU64 = AtomicU64::new(0);
static FULL_TERMINAL_PROJECTIONS: AtomicU64 = AtomicU64::new(0);
static PARTIAL_TERMINAL_PROJECTIONS: AtomicU64 = AtomicU64::new(0);
static RETAINED_RENDER_FALLBACKS: AtomicU64 = AtomicU64::new(0);
static TERMINAL_DAMAGE_ROWS: AtomicU64 = AtomicU64::new(0);
static TERMINAL_DAMAGE_CELLS: AtomicU64 = AtomicU64::new(0);
static LOOP_EVENT_WAKES: AtomicU64 = AtomicU64::new(0);
static LOOP_DEADLINE_WAKES: AtomicU64 = AtomicU64::new(0);
static CAUSE_VISIBLE_PTY: AtomicU64 = AtomicU64::new(0);
static CAUSE_BACKGROUND_PTY: AtomicU64 = AtomicU64::new(0);
static CAUSE_DETECTION: AtomicU64 = AtomicU64::new(0);
static CAUSE_METADATA: AtomicU64 = AtomicU64::new(0);
// Retained in diagnostics for consumers that compare snapshots across releases.
// Working-state indicators are static, so this counter remains zero.
static CAUSE_ANIMATION: AtomicU64 = AtomicU64::new(0);
static CAUSE_UI: AtomicU64 = AtomicU64::new(0);
static CAUSE_API_MAINTENANCE: AtomicU64 = AtomicU64::new(0);
static CAUSE_FORCED: AtomicU64 = AtomicU64::new(0);
static CAUSE_RESYNC: AtomicU64 = AtomicU64::new(0);
static CAUSE_ATTACH_RESIZE: AtomicU64 = AtomicU64::new(0);

/// Process-lifetime frame counters for performance diagnostics.
pub fn performance_snapshot() -> serde_json::Value {
    serde_json::json!({
        "frames_sent": FRAMES_SENT.load(Ordering::Relaxed),
        "full_frames_sent": FULL_FRAMES_SENT.load(Ordering::Relaxed),
        "diff_runs_sent": DIFF_RUNS_SENT.load(Ordering::Relaxed),
        "frame_bytes_sent": FRAME_BYTES_SENT.load(Ordering::Relaxed),
        "render_passes": RENDER_PASSES.load(Ordering::Relaxed),
        "client_projections": CLIENT_PROJECTIONS.load(Ordering::Relaxed),
        "changed_projections": CHANGED_PROJECTIONS.load(Ordering::Relaxed),
        "unchanged_projections": UNCHANGED_PROJECTIONS.load(Ordering::Relaxed),
        "frames_enqueued": FRAMES_ENQUEUED.load(Ordering::Relaxed),
        "frames_backpressured": FRAMES_BACKPRESSURED.load(Ordering::Relaxed),
        "terminal_projection": {
            "full": FULL_TERMINAL_PROJECTIONS.load(Ordering::Relaxed),
            "partial": PARTIAL_TERMINAL_PROJECTIONS.load(Ordering::Relaxed),
            "fallbacks": RETAINED_RENDER_FALLBACKS.load(Ordering::Relaxed),
            "damage_rows": TERMINAL_DAMAGE_ROWS.load(Ordering::Relaxed),
            "damage_cells": TERMINAL_DAMAGE_CELLS.load(Ordering::Relaxed),
        },
        "render_causes": {
            "visible_pty": CAUSE_VISIBLE_PTY.load(Ordering::Relaxed),
            "background_pty": CAUSE_BACKGROUND_PTY.load(Ordering::Relaxed),
            "detection": CAUSE_DETECTION.load(Ordering::Relaxed),
            "metadata": CAUSE_METADATA.load(Ordering::Relaxed),
            "animation": CAUSE_ANIMATION.load(Ordering::Relaxed),
            "ui": CAUSE_UI.load(Ordering::Relaxed),
            "api_or_maintenance": CAUSE_API_MAINTENANCE.load(Ordering::Relaxed),
            "forced": CAUSE_FORCED.load(Ordering::Relaxed),
            "resync": CAUSE_RESYNC.load(Ordering::Relaxed),
            "client_attach_or_resize": CAUSE_ATTACH_RESIZE.load(Ordering::Relaxed),
            "unclassified": 0,
        },
        "loop_wakes": {
            "events": LOOP_EVENT_WAKES.load(Ordering::Relaxed),
            "deadlines": LOOP_DEADLINE_WAKES.load(Ordering::Relaxed),
        },
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RenderCause {
    VisiblePty,
    Detection,
    Metadata,
    UserInterface,
    ApiOrMaintenance,
    ForcedRepair,
    ClientResync,
    ClientAttachOrResize,
}

impl RenderCause {
    const fn bit(self) -> u16 {
        1 << self as u16
    }

    fn count(self) {
        let counter = match self {
            Self::VisiblePty => &CAUSE_VISIBLE_PTY,
            Self::Detection => &CAUSE_DETECTION,
            Self::Metadata => &CAUSE_METADATA,
            Self::UserInterface => &CAUSE_UI,
            Self::ApiOrMaintenance => &CAUSE_API_MAINTENANCE,
            Self::ForcedRepair => &CAUSE_FORCED,
            Self::ClientResync => &CAUSE_RESYNC,
            Self::ClientAttachOrResize => &CAUSE_ATTACH_RESIZE,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct RenderRequest {
    causes: u16,
    hidden_pty_activity: bool,
    visible_pty_activity: bool,
}

impl RenderRequest {
    fn record(&mut self, cause: RenderCause) {
        let bit = cause.bit();
        if self.causes & bit == 0 {
            self.causes |= bit;
            cause.count();
        }
    }

    fn record_visible_pty(&mut self) {
        self.visible_pty_activity = true;
        self.record(RenderCause::VisiblePty);
    }

    fn record_hidden_pty(&mut self) {
        self.hidden_pty_activity = true;
        CAUSE_BACKGROUND_PTY.fetch_add(1, Ordering::Relaxed);
    }

    fn needs_render(self) -> bool {
        self.causes != 0
    }

    fn is_visible_pty_only(self) -> bool {
        self.causes == RenderCause::VisiblePty.bit()
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

struct ClientSender {
    messages: Sender<ServerMessage>,
    frame_pending: Arc<AtomicBool>,
}

enum FrameSendError {
    Full,
    Disconnected,
}

impl ClientSender {
    /// Control messages are intentionally reliable. They are infrequent and
    /// small, while rendered frames retain their independent one-frame gate.
    fn send_control(&self, msg: ServerMessage) -> Result<(), ()> {
        self.messages.send(msg).map_err(|_| ())
    }

    /// Queue at most one frame while the socket writer is busy. Dropped frames
    /// are repaired by the existing `behind` full-frame resync path.
    fn try_send_frame(&self, msg: ServerMessage) -> Result<(), FrameSendError> {
        if self
            .frame_pending
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(FrameSendError::Full);
        }
        if self.messages.send(msg).is_err() {
            self.frame_pending.store(false, Ordering::Release);
            return Err(FrameSendError::Disconnected);
        }
        Ok(())
    }
}

struct ClientState {
    sender: ClientSender,
    size: (u16, u16),
    cell_width_px: u16,
    cell_height_px: u16,
    terminal_colors: Option<crate::terminal::theme_probe::TerminalColors>,
    /// Distinguishes “probe still running” from “this display reported none”.
    colors_known: bool,
    render_buf: Buffer,
    last_frame: Option<protocol::FrameData>,
    behind: bool,
    force_full: bool,
    retained_pane_content: Vec<(crate::ids::PaneId, Rect)>,
    graphics_occlusion: crate::terminal::kitty_graphics::Occlusion,
    retained_hyperlinks: Vec<crate::app::RenderedHyperlink>,
    retained_ready: bool,
    last_activity: u64,
    interest: SurfaceInterest,
    prepare_ticket: Option<u64>,
    shell_dock_layout: protocol::ShellDockLayout,
    shell_sidebars: Option<protocol::ShellSidebars>,
    sidebar_cache: Option<crate::app::Sidebars>,
    last_shell_sidebars: Option<protocol::ShellSidebars>,
    machine_capable: bool,
    last_shell_dock: Option<protocol::ShellDockRect>,
    last_shell_workspaces: Vec<protocol::ShellWorkspace>,
    shell_dock_dirty: bool,
    clipboard_receipt: Option<u64>,
    graphics: crate::terminal::kitty_graphics::HostGraphicsCache,
    graphics_supported: bool,
    /// More image bytes were left for a later frame after the last send.
    graphics_pending: bool,
    /// A delivered frame uploaded only part of the visible images. The next
    /// rejected frame must continue that upload, not clear the host and restart.
    graphics_partial: bool,
}

#[derive(Default)]
struct RenderScratch {
    damage: HashMap<crate::ids::PaneId, crate::terminal::vt::DamageSnapshot>,
    generations: HashMap<crate::ids::PaneId, u64>,
    order: Vec<u64>,
    dead: Vec<u64>,
}

struct ReportedDisplay {
    terminal_colors: Option<crate::terminal::theme_probe::TerminalColors>,
    colors_known: bool,
    interest: SurfaceInterest,
}

impl ClientState {
    fn new(
        sender: ClientSender,
        cols: u16,
        rows: u16,
        cell_width_px: u16,
        cell_height_px: u16,
        display: ReportedDisplay,
        last_activity: u64,
    ) -> Self {
        let size = (cols.max(1), rows.max(1));
        Self {
            sender,
            size,
            cell_width_px,
            cell_height_px,
            terminal_colors: display.terminal_colors,
            colors_known: display.colors_known,
            render_buf: Buffer::empty(Rect::new(0, 0, size.0, size.1)),
            last_frame: None,
            behind: false,
            force_full: true,
            retained_pane_content: Vec::new(),
            graphics_occlusion: crate::terminal::kitty_graphics::Occlusion::default(),
            retained_hyperlinks: Vec::new(),
            retained_ready: false,
            last_activity,
            interest: display.interest,
            prepare_ticket: None,
            shell_dock_layout: protocol::ShellDockLayout::default(),
            shell_sidebars: None,
            sidebar_cache: None,
            last_shell_sidebars: None,
            machine_capable: false,
            last_shell_dock: None,
            last_shell_workspaces: Vec::new(),
            shell_dock_dirty: false,
            clipboard_receipt: None,
            graphics: crate::terminal::kitty_graphics::HostGraphicsCache::default(),
            graphics_supported: false,
            graphics_pending: false,
            graphics_partial: false,
        }
    }

    fn graphics_usable(&self) -> bool {
        self.graphics_supported && self.cell_width_px > 0 && self.cell_height_px > 0
    }

    fn send_control(&self, msg: ServerMessage) -> Result<(), ()> {
        self.sender.send_control(msg)
    }
}

type Clients = HashMap<u64, ClientState>;

/// Run the session server in the foreground until it is stopped: claim the
/// session, restore panes, then serve API and client connections.
pub fn run() -> Result<()> {
    // Every pane costs a few descriptors; an inherited 256 soft limit stalls
    // PTY spawns and FILES/git workers near 60 panes.
    let _ = crate::platform::raise_open_file_limit();
    super::main_loop::start();
    let (tx, rx) = mpsc::channel::<AppEvent>();

    // Every process targeting one selected session serializes startup here. This is
    // deliberately before restoring panes: a losing server must exit without
    // spawning duplicate PTYs or retaining a second terminal grid.
    let state_dir = persist::ensure_server_session_dir()?;
    let startup_lock = transport::acquire_server_startup_lock(&state_dir)?;
    let sock = persist::socket_path();
    let client_sock = persist::client_socket_path();
    // A responsive listener means another server owns this state directory.
    // Do not reclaim either socket or start a competing process.
    if transport::endpoint_exists(&sock, Duration::from_millis(50))
        || transport::endpoint_exists(&client_sock, Duration::from_millis(50))
    {
        return Ok(());
    }
    let _logging = crate::logging::init(crate::logging::Role::Server);
    crate::logging::event(
        crate::logging::EventKind::ServerStart,
        &[crate::logging::Field::Role(crate::logging::Role::Server)],
    );
    api::set_socket_path(sock.clone());

    let events = api::new_bus();
    let api_listener = match api::bind_server(&sock, &startup_lock) {
        Ok(listener) => {
            crate::logging::event(
                crate::logging::EventKind::ListenerBind,
                &[crate::logging::Field::Listener(
                    crate::logging::Listener::Uhp,
                )],
            );
            listener
        }
        Err(error) => {
            crate::logging::event(
                crate::logging::EventKind::ListenerBindFailed,
                &[
                    crate::logging::Field::Listener(crate::logging::Listener::Uhp),
                    crate::logging::Field::ErrorCode(
                        crate::logging::SafeId::new("io").expect("static id is valid"),
                    ),
                ],
            );
            return Err(error.into());
        }
    };
    let client_listener = match bind_client_listener(&client_sock, &startup_lock) {
        Ok(listener) => {
            crate::logging::event(
                crate::logging::EventKind::ListenerBind,
                &[crate::logging::Field::Listener(
                    crate::logging::Listener::Client,
                )],
            );
            listener
        }
        Err(err) => {
            crate::logging::event(
                crate::logging::EventKind::ListenerBindFailed,
                &[
                    crate::logging::Field::Listener(crate::logging::Listener::Client),
                    crate::logging::Field::ErrorCode(
                        crate::logging::SafeId::new("io").expect("static id is valid"),
                    ),
                ],
            );
            drop(api_listener);
            let _ = remove_unbound_socket(&sock);
            return Err(err.into());
        }
    };

    // Both listeners and the startup lock belong to this server. Only this
    // process may clean up the previous lifetime’s unused launch files.
    crate::terminal::program_resume::remove_staged_resume_files(&state_dir);
    let mut app = match App::restore_or_new(DEFAULT_SIZE.0, DEFAULT_SIZE.1, tx.clone()) {
        Ok(app) => app,
        Err(err) => {
            crate::logging::event(
                crate::logging::EventKind::PersistRestore,
                &[crate::logging::Field::Outcome(
                    crate::logging::Outcome::Error,
                )],
            );
            drop(client_listener);
            drop(api_listener);
            let _ = remove_unbound_socket(&client_sock);
            let _ = remove_unbound_socket(&sock);
            return Err(err);
        }
    };
    app.events = events.clone();
    app.server_mode = true;
    app.reconcile_automations();
    shutdown::install(tx.clone());

    // New attaches probe only while Terminal or theme-follow needs host colors,
    // and ask about Kitty graphics only while that setting is on.
    let handshake = Arc::new(HandshakeProbes::new(
        app.wants_host_color_probe(),
        app.config.kitty_graphics,
    ));
    api::start_server(api_listener, tx.clone(), events);
    start_client_listener(client_listener, tx.clone(), handshake.clone());
    drop(startup_lock);
    let restored_workspaces = app.workspaces.len() as u64;
    let restored_tabs = app
        .workspaces
        .iter()
        .map(|workspace| workspace.tabs.len() as u64)
        .sum();
    let restored_panes = app.panes.len() as u64;
    crate::logging::event(
        crate::logging::EventKind::PersistRestore,
        &[
            crate::logging::Field::Outcome(crate::logging::Outcome::Ok),
            crate::logging::Field::RestoreWorkspaces(restored_workspaces),
            crate::logging::Field::RestoreTabs(restored_tabs),
            crate::logging::Field::RestorePanes(restored_panes),
            crate::logging::Field::RestoreSkipped(0),
        ],
    );
    crate::logging::event(
        crate::logging::EventKind::ServerReady,
        &[
            crate::logging::Field::RestoreWorkspaces(restored_workspaces),
            crate::logging::Field::RestoreTabs(restored_tabs),
            crate::logging::Field::RestorePanes(restored_panes),
            crate::logging::Field::RestoreSkipped(0),
        ],
    );
    let _pid_file = persist::ServerPidFile::claim();
    // The session is restored and the API socket is listening, so a module's
    // `[[startup]]` hooks can now call back in — this is where a module
    // repaints the docks it owns (docs/13 §3.7).
    app.run_module_startup_hooks();

    // Background "update available" check (off if the user disabled it).
    if app.config.check_updates {
        crate::update::spawn_check(tx.clone());
    }

    let mut clients: Clients = HashMap::new();
    let mut foreground: Option<u64> = None;
    let mut render_scratch = RenderScratch::default();
    // Geometry last committed to the shared PTYs and interactive hit-test state.
    // Secondary-client projections never change it.
    let mut interactive_size = DEFAULT_SIZE;
    let mut next_activity = 1u64;
    let mut last_render_attempt = Instant::now();
    let mut last_save = Instant::now();
    let mut immediate_save_attempted = false;
    // Un-rendered activity waiting for the frame cap to expire — drives a trailing
    // render so a change that lands mid-interval isn't stuck until the next event.
    let mut render_request = RenderRequest::default();
    // Fallback re-arm cadence for PTY wake coalescing when frames aren't being
    // rendered (no client attached / nothing dirty): readers may announce new
    // output ~10x/s. Rendering and active terminal streams re-arm at the frame
    // rate so their final coalesced revision is not delayed.
    let mut last_rearm = Instant::now();
    loop {
        handshake
            .terminal_theme
            .store(app.wants_host_color_probe(), Ordering::Relaxed);
        sync_graphics_probe(&handshake, app.config.kitty_graphics, &clients);
        // Pending + clients attached → wait only until the cap frees up.
        // Otherwise sleep until the next real deadline, or block on the
        // channel when nothing is due (PTY/API/client/signal wake the loop).
        let now = Instant::now();
        schedule_client_frame_debt(&clients, &mut render_request);
        let rearm_interval = pty_rearm_interval(
            app.has_history_maintenance(),
            crate::ipc::api::active_terminal_streams(),
        );
        let persist_due = !app.session_save_inflight
            && ((app.persist_session_now && !immediate_save_attempted)
                || (app.session_dirty && last_save.elapsed() >= SESSION_SAVE_DEBOUNCE));
        let rearm_due = app.has_pending_pty_output() && last_rearm.elapsed() >= rearm_interval;
        // Log a slow pass while the loop still reads as busy. Each blocking
        // receive below is marked as a wait, so a client can tell this loop is
        // alive while a ping queued behind a long batch is still unanswered.
        if let Some(busy) = super::main_loop::pass_duration() {
            log_main_loop_stall(busy);
        }
        let received = if persist_due || rearm_due {
            // Already-due persist/re-arm must not `recv_timeout(0)`: that busy-loops
            // until the 100ms re-arm cadence elapses.
            None
        } else if render_request.needs_render() && has_render_clients(&clients) {
            match super::main_loop::waiting(|| {
                rx.recv_timeout(frame_wait(last_render_attempt.elapsed()))
            }) {
                Ok(ev) => Some(ev),
                Err(RecvTimeoutError::Timeout) => {
                    LOOP_DEADLINE_WAKES.fetch_add(1, Ordering::Relaxed);
                    None
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            let mut deadline = app.next_runtime_deadline(now, has_active_clients(&clients));
            if app.session_dirty && !app.session_save_inflight {
                App::sooner_deadline(&mut deadline, last_save + SESSION_SAVE_DEBOUNCE);
            }
            if app.has_pending_pty_output() {
                App::sooner_deadline(&mut deadline, last_rearm + rearm_interval);
            }
            match deadline.map(|at| at.saturating_duration_since(now)) {
                Some(timeout) if !timeout.is_zero() => {
                    match super::main_loop::waiting(|| rx.recv_timeout(timeout)) {
                        Ok(ev) => Some(ev),
                        Err(RecvTimeoutError::Timeout) => {
                            LOOP_DEADLINE_WAKES.fetch_add(1, Ordering::Relaxed);
                            None
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                Some(_) => None,
                None if shutdown::wake_available() => match super::main_loop::waiting(|| rx.recv())
                {
                    Ok(ev) => Some(ev),
                    Err(_) => break,
                },
                None => match super::main_loop::waiting(|| rx.recv_timeout(Duration::from_secs(1)))
                {
                    Ok(ev) => Some(ev),
                    Err(RecvTimeoutError::Timeout) => {
                        LOOP_DEADLINE_WAKES.fetch_add(1, Ordering::Relaxed);
                        None
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                },
            }
        };
        super::main_loop::start_pass();
        if received.is_some() {
            LOOP_EVENT_WAKES.fetch_add(1, Ordering::Relaxed);
        }
        for ev in received.into_iter().chain(rx.try_iter()) {
            if let AppEvent::PtyData(id) = ev {
                if !app.workspaces.is_empty() {
                    let source = apply_pty_data(&mut app, id);
                    record_event_render_request(source, true, &mut render_request);
                }
                continue;
            }
            let source = event_render_source(&ev);
            let changed = apply(
                ev,
                &mut app,
                &mut clients,
                &mut foreground,
                &mut interactive_size,
                &mut next_activity,
            );
            record_event_render_request(source, changed, &mut render_request);
        }
        if app.should_quit {
            let reason = if app.restart_requested {
                protocol::SHUTDOWN_RESTARTING
            } else {
                protocol::SHUTDOWN_STOPPED
            };
            broadcast(
                &mut clients,
                ServerMessage::ServerShutdown {
                    reason: reason.into(),
                },
            );
            break;
        }
        // A termination signal (kill, logout, system shutdown) requests a clean
        // exit: notify clients and fall through to the final session save below,
        // so the snapshot is current when the machine comes back.
        if shutdown::requested() {
            broadcast(
                &mut clients,
                ServerMessage::ServerShutdown {
                    reason: protocol::SHUTDOWN_TERMINATED.into(),
                },
            );
            break;
        }
        if !app.persist_session_now {
            immediate_save_attempted = false;
        }
        // Closing the final project bypasses the debounce once. Failed writes
        // retain both flags and retry at the normal cadence instead of hot-looping.
        let immediate_save_due = app.persist_session_now && !immediate_save_attempted;
        let debounced_save_due = app.session_dirty && last_save.elapsed() >= SESSION_SAVE_DEBOUNCE;
        if !app.session_save_inflight && (immediate_save_due || debounced_save_due) {
            immediate_save_attempted = app.persist_session_now;
            app.schedule_session_save();
            last_save = Instant::now();
        }
        if app.detach_requested {
            app.detach_requested = false;
            if let Some(id) = foreground.take() {
                if let Some(c) = clients.remove(&id) {
                    app.release_client_key_presses(id);
                    let _ = c.send_control(ServerMessage::Detach);
                }
                foreground = latest_client(&clients);
                apply_foreground_client(&mut app, &clients, foreground);
                render_request.record(RenderCause::UserInterface);
            }
        }
        if let Some(name) = app.pending_session_switch.take() {
            if let Some(id) = foreground {
                if let Some(client) = clients.get(&id) {
                    let _ = client.send_control(ServerMessage::SwitchSession { name });
                }
            } else {
                app.show_toast("no attached client to switch".to_string());
            }
        }
        if std::mem::take(&mut app.pending_machine_selector) {
            if let Some(client) = foreground.and_then(|id| clients.get(&id)) {
                let _ = client.send_control(ServerMessage::OpenMachineSelector);
            } else {
                app.show_toast("no attached client to open the machine selector".to_string());
            }
        }
        if std::mem::take(&mut app.pending_machine_create) {
            if let Some(client) = foreground.and_then(|id| clients.get(&id)) {
                if client.machine_capable {
                    let area = Rect::new(0, 0, client.size.0, client.size.1);
                    let modal = app
                        .picker_rects
                        .iter()
                        .find_map(|(hit, rect)| {
                            matches!(hit, crate::app::PickerHit::Modal).then_some(*rect)
                        })
                        .unwrap_or_else(|| ui::workspace_picker_modal_rect(area, app.compact));
                    let _ = client.send_control(ServerMessage::OpenMachineCreate {
                        theme: protocol::MachineFormTheme {
                            surface: protocol::pack(app.theme.surface0),
                            border: protocol::pack(app.theme.border_focus),
                            text: protocol::pack(app.theme.text),
                            subtext0: protocol::pack(app.theme.subtext0),
                            subtext1: protocol::pack(app.theme.subtext1),
                            accent: protocol::pack(app.theme.accent),
                            accent_text: protocol::pack(app.theme.crust),
                            divider: protocol::pack(app.theme.overlay0),
                            rule: protocol::pack(app.theme.surface1),
                            error: protocol::pack(app.theme.coral),
                        },
                        modal: protocol::ShellDockBlock {
                            x: modal.x,
                            y: modal.y,
                            width: modal.width,
                            height: modal.height,
                        },
                    });
                } else {
                    app.show_toast("this client cannot add remote machines".to_string());
                }
            } else {
                app.show_toast("no attached client to add a remote machine".to_string());
            }
        }
        if let Some(revision) = app.pending_machine_catalog_revision.take() {
            broadcast_machine_catalog_changed(&mut clients, revision);
        }

        // A state transition here (e.g. a silent agent reaching Done) has no PtyData
        // to ride on, so repaint when detection reports a visible change.
        let now = Instant::now();
        if app.detect_tick_with(now, has_active_clients(&clients)) {
            render_request.record(RenderCause::Detection);
        }
        // Parked `wait.output` deadlines lapse on the tick (docs/81); a no-op
        // while nobody is waiting.
        app.tick_output_waits(now);
        app.tick_agent_waits(now);
        app.tick_agent_workflows(now);
        app.tick_backend_revision_waits(now);
        if app.tick_automations(crate::automation::unix_now()) {
            render_request.record(RenderCause::Detection);
        }
        for msg in app.pending_notify.drain(..) {
            broadcast_effect(&mut clients, ServerMessage::Notify(msg));
        }
        if let Some(signal) = app.pending_sound.take() {
            broadcast_effect(&mut clients, ServerMessage::Sound(signal));
        }
        // A finished mouse selection copies to the client's clipboard (OSC 52).
        if let Some(url) = app.pending_open_url.take() {
            broadcast_effect(&mut clients, ServerMessage::OpenUrl(url));
        }
        if let Some(text) = app.pending_clipboard.take() {
            dispatch_clipboard(&mut clients, foreground, &mut next_activity, text);
        }
        // An expired toast forces one render so it disappears (idle frames don't).
        if app.tick_toast(Instant::now()) {
            render_request.record(RenderCause::Metadata);
        }
        if app.tick_copy_highlight(Instant::now()) {
            render_request.record(RenderCause::Metadata);
        }
        // Likewise for an expired search-jump flash (docs/63).
        if app.tick_search_flash(Instant::now()) {
            render_request.record(RenderCause::Metadata);
        }
        if app.tick_bar_notifications(now) {
            render_request.record(RenderCause::Metadata);
        }
        // Fallback re-arm (the render path below re-arms at the frame rate): a
        // flag still set here means un-rendered output → schedule a frame.
        if last_rearm.elapsed() >= rearm_interval {
            last_rearm = Instant::now();
            let (visible, background, title_changed) = app.rearm_pty_notify_by_visibility();
            if title_changed {
                render_request.record(RenderCause::Metadata);
            }
            if visible {
                render_request.record_visible_pty();
            }
            if background {
                render_request.record_hidden_pty();
            }
        }

        // A forced redraw (resize / focus-regained / external damage) must render
        // even if nothing else changed this tick — and so must a client that is
        // waiting on its full-frame resync (see `needs_render`).
        schedule_client_frame_debt(&clients, &mut render_request);
        if app.force_redraw {
            render_request.record(RenderCause::ForcedRepair);
        }

        let projection_causes = RenderCause::UserInterface.bit()
            | RenderCause::ApiOrMaintenance.bit()
            | RenderCause::Metadata.bit()
            | RenderCause::ClientAttachOrResize.bit();
        let refresh_navigation = render_request.causes & projection_causes != 0;
        if render_request.needs_render()
            && has_render_clients(&clients)
            && frame_cadence_ready(last_render_attempt.elapsed())
        {
            let forced = std::mem::take(&mut app.force_redraw);
            last_render_attempt = Instant::now();
            render_clients(
                &mut app,
                &mut clients,
                &mut foreground,
                &mut interactive_size,
                forced,
                render_request.is_visible_pty_only(),
                &mut render_scratch,
            );
            render_request.clear();
            // Re-arm the PTY readers now that their output is on screen. A flag
            // set during this frame = more output already waiting → stay dirty
            // so the burst keeps rendering at the frame cap, tail included.
            let (visible, background, title_changed) = app.rearm_pty_notify_by_visibility();
            if title_changed {
                render_request.record(RenderCause::Metadata);
            }
            if visible {
                render_request.record_visible_pty();
            }
            if background {
                render_request.record_hidden_pty();
            }
        }
        // Suspended clients retain semantic navigation, not terminal frames.
        // Refresh only after a non-PTY change and send only changed snapshots.
        if refresh_navigation {
            refresh_suspended_workspaces(&app, &mut clients);
        }
        // Every client-removal path (disconnect, failed broadcast, dead render
        // writer, detach) converges here: a key held by a vanished client
        // would otherwise stay pressed inside its pane forever.
        app.release_absent_client_key_presses(|id| clients.contains_key(&id));
        if !has_render_clients(&clients) {
            // Suspended remote endpoints retain no render debt. Preparing one
            // later always starts with a complete fresh projection.
            render_request.clear();
            app.force_redraw = false;
        }
    }

    let deadline = Instant::now() + std::time::Duration::from_secs(2);
    // Queued spawn failures and resume observations must land before capture.
    // Client fan-out is already stopping, so apply the snapshot-relevant
    // events directly instead of rendering them.
    app.settle_shutdown_for_snapshot(&rx, deadline);
    app.finish_session_persistence_within(deadline.saturating_duration_since(Instant::now()));
    Ok(())
}

/// Apply a loop event; returns whether it warrants a redraw.
fn apply(
    ev: AppEvent,
    app: &mut App,
    clients: &mut Clients,
    foreground: &mut Option<u64>,
    interactive_size: &mut (u16, u16),
    next_activity: &mut u64,
) -> bool {
    match ev {
        AppEvent::ClientConnected {
            id,
            messages,
            frame_pending,
            cols,
            rows,
            terminal_colors,
            colors_known,
            interest,
        } => {
            crate::logging::event(
                crate::logging::EventKind::ServerClientAttach,
                &[
                    crate::logging::Field::ClientId(id),
                    crate::logging::Field::Cols(u64::from(cols)),
                    crate::logging::Field::Rows(u64::from(rows)),
                    crate::logging::Field::ProtocolVersion(u64::from(protocol::PROTOCOL_VERSION)),
                ],
            );
            let activity = *next_activity;
            *next_activity = next_activity.saturating_add(1);
            clients.insert(
                id,
                ClientState::new(
                    ClientSender {
                        messages,
                        frame_pending,
                    },
                    cols,
                    rows,
                    // The client reports cell pixels in a separate post-handshake
                    // message; until it lands, auto-split uses the documented
                    // fallback aspect.
                    0,
                    0,
                    ReportedDisplay {
                        terminal_colors,
                        colors_known,
                        interest,
                    },
                    activity,
                ),
            );
            // A background handshake is not the current display. Its colors stay
            // on that client until it becomes Active.
            if interest == SurfaceInterest::Active {
                app.commander = None;
                *foreground = Some(id);
                apply_foreground_client(app, clients, *foreground);
            }
            app.mark_runtime_scans_dirty();
            true
        }
        AppEvent::HostTerminalColors(_) => false,
        AppEvent::ClientTerminalColors { id, colors } => {
            let Some(client) = clients.get_mut(&id) else {
                return false;
            };
            let applies = client.interest == SurfaceInterest::Active && *foreground == Some(id);
            match colors {
                Some(colors) => {
                    let unchanged =
                        client.colors_known && client.terminal_colors.as_ref() == Some(&colors);
                    client.terminal_colors = Some(colors.clone());
                    client.colors_known = true;
                    if unchanged || !applies {
                        return false;
                    }
                    app.apply_terminal_colors(&colors)
                }
                None => {
                    let unchanged = client.colors_known && client.terminal_colors.is_none();
                    client.terminal_colors = None;
                    client.colors_known = true;
                    if unchanged || !applies {
                        return false;
                    }
                    app.clear_host_terminal_colors()
                }
            }
        }
        AppEvent::ClientDetach { id } => {
            crate::logging::event(
                crate::logging::EventKind::ServerClientDetach,
                &[
                    crate::logging::Field::ClientId(id),
                    crate::logging::Field::Reason(crate::logging::Reason::Eof),
                ],
            );
            let was_foreground = *foreground == Some(id);
            clients.remove(&id);
            app.release_client_key_presses(id);
            app.client_files_visible = client_files_visible(clients);
            if was_foreground {
                app.commander = None;
                *foreground = latest_client(clients);
                apply_foreground_client(app, clients, *foreground);
            }
            was_foreground
        }
        AppEvent::ClientPrepareSurface {
            id,
            ticket,
            cols,
            rows,
        } => {
            let Some(client) = clients.get_mut(&id) else {
                return false;
            };
            client.prepare_ticket = Some(ticket);
            client.size = (cols.max(1), rows.max(1));
            client.interest = SurfaceInterest::Prepared;
            app.release_client_key_presses(id);
            client.force_full = true;
            client.retained_ready = false;
            client.retained_pane_content.clear();
            if *foreground == Some(id) {
                app.commander = None;
                *foreground = latest_client(clients);
                apply_foreground_client(app, clients, *foreground);
            }
            true
        }
        AppEvent::ClientSurfaceInterest { id, interest } => {
            let Some(client) = clients.get_mut(&id) else {
                return false;
            };
            if client.interest == interest {
                return false;
            }
            client.interest = interest;
            if interest != SurfaceInterest::Active {
                app.release_client_key_presses(id);
            }
            client.prepare_ticket = None;
            client.force_full = true;
            client.behind = false;
            client.retained_ready = false;
            client.retained_pane_content.clear();
            // A machine-aware client owns the dock with zero reserved rows and,
            // while switching, falls back to the previous surface's rect; resend
            // ours even if unchanged, or a different fold layout there sticks.
            if interest == SurfaceInterest::Prepared
                && (client.shell_dock_layout.rows > 0 || client.last_shell_dock.is_some())
            {
                client.shell_dock_dirty = true;
            }
            if interest == SurfaceInterest::Suspended {
                client.last_frame = None;
                client.render_buf = Buffer::empty(Rect::new(0, 0, 1, 1));
            }
            if interest == SurfaceInterest::Active {
                client.last_activity = *next_activity;
                *next_activity = next_activity.saturating_add(1);
                if *foreground != Some(id) {
                    app.commander = None;
                }
                *foreground = Some(id);
                apply_foreground_client(app, clients, *foreground);
            } else if *foreground == Some(id) {
                app.commander = None;
                *foreground = latest_client(clients);
                apply_foreground_client(app, clients, *foreground);
            }
            app.client_files_visible = client_files_visible(clients);
            true
        }
        AppEvent::ClientShellSidebars { id, mut state } => {
            let Some(client) = clients.get_mut(&id) else {
                return false;
            };
            if !client.machine_capable || !client.shell_dock_layout.owns_workspaces {
                return false;
            }
            if client
                .shell_sidebars
                .as_ref()
                .is_some_and(|current| current.revision > state.revision)
            {
                return false;
            }
            // Reuse the native cap, width clamp, and weight normalization.
            state.layout = crate::app::Sidebars::from_config(&state.layout).to_config();
            if client.shell_sidebars.as_ref() == Some(&state) {
                return false;
            }
            client.sidebar_cache = Some(crate::app::Sidebars::from_config(&state.layout));
            client.shell_sidebars = Some(state);
            // Layout still needs a complete render pass, but the existing
            // client frame remains a valid diff baseline. Sending a full frame
            // for every client-owned drag update made remote resizing much
            // heavier than the native local path.
            client.retained_ready = false;
            true
        }
        AppEvent::ClientShellDockLayout { id, mut layout } => {
            let Some(client) = clients.get_mut(&id) else {
                return false;
            };
            layout.rows = layout.rows.min(12);
            layout.workspace_width = layout
                .workspace_width
                .or(client.shell_dock_layout.workspace_width)
                .map(|width| {
                    width.clamp(crate::app::SIDEBAR_WIDTH_MIN, crate::app::SIDEBAR_WIDTH_MAX)
                });
            if layout.rows == 0 {
                layout.leading = false;
                layout.indent_workspaces = false;
            }
            let changed = client.shell_dock_layout != layout || !client.machine_capable;
            client.machine_capable = true;
            if !changed {
                return false;
            }
            client.shell_dock_layout = layout;
            client.force_full = true;
            client.retained_ready = false;
            client.shell_dock_dirty = layout.rows > 0 || client.last_shell_dock.is_some();
            true
        }
        AppEvent::ClientShellWorkspaceFocus { id, workspace_id } => {
            let Some(client) = clients.get(&id) else {
                return false;
            };
            if !client.machine_capable {
                return false;
            }
            // A workspace without tabs has no layout to render.
            let Some(index) = app
                .workspaces
                .iter()
                .position(|workspace| workspace.id == workspace_id && !workspace.tabs.is_empty())
            else {
                return false;
            };
            app.active_ws = index;
            app.sidebar_focus = None;
            app.files_focused = false;
            true
        }
        AppEvent::ClientShellWorkspaceMenu {
            id,
            workspace_id,
            col,
            row,
        } => {
            let Some(client) = clients.get(&id) else {
                return false;
            };
            if !client.machine_capable || client.interest != SurfaceInterest::Active {
                return false;
            }
            let Some(index) = app
                .workspaces
                .iter()
                .position(|workspace| workspace.id == workspace_id)
            else {
                return false;
            };
            app.files_focused = false;
            app.open_ws_menu(
                index,
                col.min(client.size.0.saturating_sub(1)),
                row.min(client.size.1.saturating_sub(1)),
            );
            true
        }
        AppEvent::ClientOpenWorkspacePicker { id } => {
            let Some(client) = clients.get(&id) else {
                return false;
            };
            if !client.machine_capable {
                return false;
            }
            app.open_folder_picker();
            true
        }
        AppEvent::ClientCellPixels {
            id,
            cell_width_px,
            cell_height_px,
        } => {
            let Some(client) = clients.get_mut(&id) else {
                return false;
            };
            client.cell_width_px = cell_width_px;
            client.cell_height_px = cell_height_px;
            // Passive metadata: only the interactive client's display may define
            // the geometry shared state uses. A size that arrives after the host
            // agreed to draw is what lets the next frame place images.
            if *foreground == Some(id) {
                app.set_client_cell_pixels(cell_width_px, cell_height_px);
                app.set_host_graphics_ready(client.graphics_usable());
            }
            client.graphics_usable()
        }
        AppEvent::ClientHostGraphics { id, supported } => {
            let Some(client) = clients.get_mut(&id) else {
                return false;
            };
            client.graphics_supported = supported;
            if *foreground == Some(id) {
                app.set_host_graphics_ready(client.graphics_usable());
            }
            supported && client.cell_width_px > 0 && client.cell_height_px > 0
        }
        AppEvent::ClientClipboardSucceeded { id, receipt } => {
            if *foreground != Some(id) {
                return false;
            }
            let Some(client) = clients.get_mut(&id) else {
                return false;
            };
            if client.interest != SurfaceInterest::Active
                || client.clipboard_receipt != Some(receipt)
            {
                return false;
            }
            client.clipboard_receipt = None;
            app.show_toast(app.catalog.copied);
            true
        }
        AppEvent::ClientInput { id, input } => {
            let Some(client) = clients.get_mut(&id) else {
                discard_client_input(input);
                return false;
            };
            if client.interest != SurfaceInterest::Active {
                // A prepared channel may update only its candidate viewport.
                if let (
                    SurfaceInterest::Prepared,
                    ClientInput::Resize {
                        cols,
                        rows,
                        cell_width_px,
                        cell_height_px,
                    },
                ) = (client.interest, &input)
                {
                    client.size = ((*cols).max(1), (*rows).max(1));
                    client.cell_width_px = *cell_width_px;
                    client.cell_height_px = *cell_height_px;
                    client.force_full = true;
                    return true;
                }
                discard_client_input(input);
                return false;
            }
            client.last_activity = *next_activity;
            *next_activity = next_activity.saturating_add(1);

            if let ClientInput::Resize {
                cols,
                rows,
                cell_width_px,
                cell_height_px,
            } = input
            {
                crate::logging::event(
                    crate::logging::EventKind::ServerClientResize,
                    &[
                        crate::logging::Field::ClientId(id),
                        crate::logging::Field::Cols(u64::from(cols)),
                        crate::logging::Field::Rows(u64::from(rows)),
                    ],
                );
                client.size = (cols.max(1), rows.max(1));
                client.cell_width_px = cell_width_px;
                client.cell_height_px = cell_height_px;
                if *foreground == Some(id) {
                    app.set_client_cell_pixels(cell_width_px, cell_height_px);
                    app.set_host_graphics_ready(client.graphics_usable());
                }
                // Resize/focus repair is local to this terminal. Its next frame
                // must be complete, but other clients keep their diff baselines.
                client.force_full = true;
                return true;
            }

            // Input ownership follows actual interaction, not background resize
            // noise or trailing enhanced-key phases. Repeat/Release still reach
            // App for pairing, but only a Press may adopt another client's
            // viewport and PTY geometry.
            let key_phase_promotes = !matches!(
                &input,
                ClientInput::Key(key)
                    if key.kind != ratatui::crossterm::event::KeyEventKind::Press
            );
            let promoted = key_phase_promotes && *foreground != Some(id);
            if promoted {
                app.commander = None;
                *foreground = Some(id);
                apply_foreground_client(app, clients, *foreground);
            }
            let target_size = clients.get(&id).map(|client| client.size);
            let adopts_input_view = key_phase_promotes
                && (promoted || target_size.is_some_and(|size| size != *interactive_size));
            if adopts_input_view {
                let no_damage = HashMap::new();
                let disconnected = clients.get_mut(&id).is_some_and(|client| {
                    render_client(app, client, true, false, false, &no_damage).disconnected
                });
                if disconnected {
                    clients.remove(&id);
                    app.release_client_key_presses(id);
                    *foreground = latest_client(clients);
                    apply_foreground_client(app, clients, *foreground);
                    discard_client_input(input);
                    return true;
                }
                if let Some(size) = target_size {
                    *interactive_size = size;
                }
            }

            let event = match input {
                ClientInput::Key(key) => AppEvent::Key(key),
                ClientInput::Mouse(mouse) => AppEvent::Mouse(mouse),
                ClientInput::Paste(text) => AppEvent::Paste(text),
                ClientInput::PasteImage(path) => AppEvent::PasteImage(path),
                ClientInput::Resize { .. } => unreachable!("handled above"),
            };
            let client = clients
                .get_mut(&id)
                .expect("input client remains registered");
            let scoped = client.machine_capable && client.shell_dock_layout.owns_workspaces;
            if !scoped {
                let changed = app.handle_client_event(id, event);
                if let Some(text) = app
                    .commander
                    .as_mut()
                    .and_then(|commander| commander.pending_clipboard.take())
                {
                    let _ = client.send_control(ServerMessage::Clipboard(text));
                }
                return changed;
            }
            let previous = app.sidebars.clone();
            let previous_workspace_paths = app.config.layout.workspace_paths;
            if let Some(state) = &client.shell_sidebars {
                app.sidebars = crate::app::Sidebars::from_config(&state.layout);
                app.config.layout.workspace_paths = state.workspace_paths;
            }
            app.client_sidebar_input = true;
            let changed = app.handle_client_event(id, event);
            // The composer belongs to this exact input client. Deliver its
            // copy/cut effect here, before another input can take foreground,
            // rather than using the ordinary all-clients clipboard broadcast.
            if let Some(text) = app
                .commander
                .as_mut()
                .and_then(|commander| commander.pending_clipboard.take())
            {
                let _ = client.send_control(ServerMessage::Clipboard(text));
            }
            app.client_sidebar_input = false;
            let layout = app.sidebars.to_config();
            let workspace_paths = app.config.layout.workspace_paths;
            app.sidebars = previous;
            app.config.layout.workspace_paths = previous_workspace_paths;
            let revision = client.shell_sidebars.as_ref().map_or(1, |state| {
                state.revision.saturating_add(u64::from(
                    state.layout != layout || state.workspace_paths != workspace_paths,
                ))
            });
            client.shell_sidebars = Some(protocol::ShellSidebars {
                revision,
                layout,
                workspace_paths,
            });
            client.sidebar_cache = client
                .shell_sidebars
                .as_ref()
                .map(|state| crate::app::Sidebars::from_config(&state.layout));
            changed
        }
        // A control stream may size its terminal only while no native client is
        // rendering. Any rendering client keeps geometry authority, exactly as
        // the foreground client does over background ones.
        AppEvent::BackendViewport { params, reply } => {
            let _ = reply.send(app.backend_set_viewport(&params, has_render_clients(clients)));
            false
        }
        // Redraw only if the event actually changed the UI — a plain keystroke
        // forwarded to a pane does not (its echo arrives as a separate `PtyData`).
        other => app.handle_event(other),
    }
}

fn discard_client_input(input: ClientInput) {
    if let ClientInput::PasteImage(path) = input {
        crate::clipboard_image::discard_staged_png(&path);
    }
}

fn broadcast(clients: &mut Clients, msg: ServerMessage) {
    clients.retain(|_, client| client.send_control(msg.clone()).is_ok());
}

fn broadcast_effect(clients: &mut Clients, msg: ServerMessage) {
    clients.retain(|_, client| {
        client.interest != SurfaceInterest::Active || client.send_control(msg.clone()).is_ok()
    });
}

fn dispatch_clipboard(
    clients: &mut Clients,
    foreground: Option<u64>,
    next_receipt: &mut u64,
    text: String,
) {
    clients.retain(|id, client| {
        if client.interest != SurfaceInterest::Active {
            return true;
        }
        let message = if foreground == Some(*id) {
            let receipt = *next_receipt;
            *next_receipt = next_receipt.saturating_add(1);
            client.clipboard_receipt = Some(receipt);
            ServerMessage::ClipboardTracked {
                text: text.clone(),
                receipt,
            }
        } else {
            ServerMessage::Clipboard(text.clone())
        };
        client.send_control(message).is_ok()
    });
}

fn broadcast_machine_catalog_changed(clients: &mut Clients, revision: u64) {
    clients.retain(|_, client| {
        !client.machine_capable
            || client
                .send_control(ServerMessage::MachineCatalogChanged { revision })
                .is_ok()
    });
}

fn has_active_clients(clients: &Clients) -> bool {
    clients
        .values()
        .any(|client| client.interest == SurfaceInterest::Active)
}

fn has_render_clients(clients: &Clients) -> bool {
    clients
        .values()
        .any(|client| client.interest != SurfaceInterest::Suspended)
}

/// Re-arm at loop entry, before choosing an idle wait. Frame cadence still
/// bounds retries while the one-frame queue is full.
fn schedule_client_frame_debt(clients: &Clients, request: &mut RenderRequest) {
    if clients.values().any(|client| {
        client.interest != SurfaceInterest::Suspended && (client.graphics_pending || client.behind)
    }) {
        request.record(RenderCause::ClientResync);
    }
}

fn latest_client(clients: &Clients) -> Option<u64> {
    clients
        .iter()
        .filter(|(_, client)| client.interest == SurfaceInterest::Active)
        .max_by_key(|(_, client)| client.last_activity)
        .map(|(&id, _)| id)
}

/// Adopt the foreground client's per-display state. Cell pixels drive automatic
/// split geometry; host colors can update the UI theme and pane appearance.
fn apply_foreground_client(app: &mut App, clients: &Clients, foreground: Option<u64>) {
    let Some(client) = foreground.and_then(|id| clients.get(&id)) else {
        app.set_host_graphics_ready(false);
        return;
    };
    app.set_host_graphics_ready(client.graphics_usable());
    app.set_client_cell_pixels(client.cell_width_px, client.cell_height_px);
    if !client.colors_known {
        return;
    }
    if let Some(colors) = client.terminal_colors.as_ref() {
        app.apply_terminal_colors(colors);
    } else {
        app.clear_host_terminal_colors();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum EventRenderSource {
    VisiblePty,
    HiddenPty,
    Cause(RenderCause),
}

fn apply_pty_data(app: &mut App, id: crate::ids::PaneId) -> EventRenderSource {
    let sync = app.handle_pty_data(id);
    if app.config.layout.agent_title && (sync.displayed_title_changed || sync.presentation_changed)
    {
        EventRenderSource::Cause(RenderCause::Metadata)
    } else if app.pane_is_visible(id) {
        EventRenderSource::VisiblePty
    } else {
        EventRenderSource::HiddenPty
    }
}

fn event_render_source(event: &AppEvent) -> EventRenderSource {
    match event {
        AppEvent::ProgramStatusChanged(_) => EventRenderSource::Cause(RenderCause::Metadata),
        AppEvent::ClientConnected { .. }
        | AppEvent::ClientInput {
            input: ClientInput::Resize { .. },
            ..
        } => EventRenderSource::Cause(RenderCause::ClientAttachOrResize),
        // Cell-size metadata changes future split geometry, never the current
        // frame. `apply` reports no damage, so this never asks for a render.
        AppEvent::ClientCellPixels { .. } => EventRenderSource::Cause(RenderCause::Metadata),
        AppEvent::Api(_) => EventRenderSource::Cause(RenderCause::ApiOrMaintenance),
        _ => EventRenderSource::Cause(RenderCause::UserInterface),
    }
}

fn record_event_render_request(
    source: EventRenderSource,
    changed: bool,
    request: &mut RenderRequest,
) {
    if !changed {
        return;
    }
    match source {
        EventRenderSource::VisiblePty => request.record_visible_pty(),
        EventRenderSource::HiddenPty => request.record_hidden_pty(),
        EventRenderSource::Cause(cause) => request.record(cause),
    }
}

/// Whether this tick must render, even when nothing in the app changed.
///
/// `any_behind` is the subtle one. A client whose bounded channel was full
/// dropped that update and is marked `behind`; it is repaired by a **full
/// frame**, and [`send_frame`] only runs inside a render. So if the screen went
/// quiet at the moment a client fell behind — which is exactly what happens when
/// a burst of agent output ends — nothing would be dirty, no frame would render,
/// and that client would sit on a **stale** screen (missing whatever the dropped
/// diff carried) until some unrelated change happened to wake the loop. Treating
/// a pending resync as work to do closes that window to one frame interval.
/// Render the active client first so its geometry remains authoritative, then
/// render every other client as a projection at that client's own dimensions.
/// The common one-client case is still exactly one buffer reset, one UI render,
/// and one in-place diff.
fn client_files_visible(clients: &Clients) -> bool {
    clients.values().any(|client| {
        client.interest != SurfaceInterest::Suspended
            && client.shell_dock_layout.owns_workspaces
            && client.shell_sidebars.as_ref().is_some_and(|state| {
                [&state.layout.left, &state.layout.right]
                    .iter()
                    .any(|side| side.visible && side.docks.iter().any(|dock| dock == "files"))
            })
    })
}

fn render_clients(
    app: &mut App,
    clients: &mut Clients,
    foreground: &mut Option<u64>,
    interactive_size: &mut (u16, u16),
    force_all: bool,
    visible_pty_only: bool,
    scratch: &mut RenderScratch,
) -> bool {
    RENDER_PASSES.fetch_add(1, Ordering::Relaxed);
    app.client_files_visible = client_files_visible(clients);
    if !clients
        .values()
        .any(|client| client.interest != SurfaceInterest::Suspended)
    {
        return false;
    }
    if foreground.is_none_or(|id| !clients.contains_key(&id)) {
        app.commander = None;
        *foreground = latest_client(clients);
        apply_foreground_client(app, clients, *foreground);
    }

    let retained_client_ready = foreground
        .and_then(|id| clients.get(&id))
        .is_some_and(|client| {
            client.retained_ready
                && !client.force_full
                && !client.behind
                && client.last_frame.is_some()
        });
    let partial_candidate =
        visible_pty_only && !force_all && retained_client_ready && ui::retained_pty_eligible(app);
    if partial_candidate {
        capture_visible_terminal_damage(app, &mut scratch.damage);
    } else {
        capture_visible_terminal_generations(app, &mut scratch.generations);
    }
    let partial_pass = partial_candidate
        && !scratch.damage.is_empty()
        && scratch
            .damage
            .values()
            .all(|snapshot| snapshot.kind == crate::terminal::vt::DamageKind::Partial);

    scratch.order.clear();
    scratch.order.extend(clients.keys().copied());
    scratch
        .order
        .sort_unstable_by_key(|id| (*foreground != Some(*id), *id));
    scratch.dead.clear();
    let mut presented = false;
    for id in scratch.order.iter().copied() {
        if clients
            .get(&id)
            .is_some_and(|client| client.interest == SurfaceInterest::Suspended)
        {
            continue;
        }
        let interactive = *foreground == Some(id);
        if let Some(client) = clients.get_mut(&id) {
            let outcome = render_client(
                app,
                client,
                interactive,
                force_all,
                partial_pass,
                &scratch.damage,
            );
            presented |= outcome.enqueued;
            if outcome.disconnected {
                scratch.dead.push(id);
            } else if interactive {
                *interactive_size = client.size;
            }
        }
    }
    for id in scratch.dead.drain(..) {
        clients.remove(&id);
    }
    if foreground.is_some_and(|id| !clients.contains_key(&id)) {
        app.commander = None;
        *foreground = latest_client(clients);
        apply_foreground_client(app, clients, *foreground);
    }
    if partial_candidate {
        acknowledge_visible_terminal_damage(app, &mut scratch.damage);
    } else {
        acknowledge_visible_terminal_generations(app, &mut scratch.generations);
    }
    presented
}

fn capture_visible_terminal_generations(
    app: &App,
    generations: &mut HashMap<crate::ids::PaneId, u64>,
) {
    generations.clear();
    if app.workspaces.is_empty()
        || app.active_is_git()
        || app.active_is_orch()
        || app.active_is_mission()
    {
        return;
    }
    let pane_ids = app.layout().leaves();
    generations.reserve(pane_ids.len());
    for id in pane_ids {
        let Some(pane) = app.panes.get(&id) else {
            continue;
        };
        if let Ok(engine) = pane.engine.lock() {
            generations.insert(id, engine.output_generation());
        }
    }
}

fn capture_visible_terminal_damage(
    app: &App,
    snapshots: &mut HashMap<crate::ids::PaneId, crate::terminal::vt::DamageSnapshot>,
) {
    snapshots.clear();
    if app.workspaces.is_empty()
        || app.active_is_git()
        || app.active_is_orch()
        || app.active_is_mission()
    {
        return;
    }
    let pane_ids = app.layout().leaves();
    snapshots.reserve(pane_ids.len());
    for id in pane_ids {
        let Some(pane) = app.panes.get(&id) else {
            continue;
        };
        if let Ok(mut engine) = pane.engine.lock() {
            let snapshot = engine.damage_snapshot();
            TERMINAL_DAMAGE_ROWS.fetch_add(snapshot.rows.len() as u64, Ordering::Relaxed);
            TERMINAL_DAMAGE_CELLS.fetch_add(
                snapshot
                    .rows
                    .iter()
                    .map(|row| row.cells.len() as u64)
                    .sum::<u64>(),
                Ordering::Relaxed,
            );
            snapshots.insert(id, snapshot);
        }
    }
}

fn acknowledge_visible_terminal_damage(
    app: &App,
    snapshots: &mut HashMap<crate::ids::PaneId, crate::terminal::vt::DamageSnapshot>,
) {
    for (id, snapshot) in snapshots.drain() {
        let Some(pane) = app.panes.get(&id) else {
            continue;
        };
        if let Ok(mut engine) = pane.engine.lock() {
            let _ = engine.acknowledge_damage(snapshot.generation);
            engine.recycle_damage_snapshot(snapshot);
        }
    }
}

fn acknowledge_visible_terminal_generations(
    app: &App,
    generations: &mut HashMap<crate::ids::PaneId, u64>,
) {
    for (id, generation) in generations.drain() {
        let Some(pane) = app.panes.get(&id) else {
            continue;
        };
        if let Ok(mut engine) = pane.engine.lock() {
            let _ = engine.acknowledge_damage(generation);
        }
    }
}

fn refresh_suspended_workspaces(app: &App, clients: &mut Clients) {
    if !clients
        .values()
        .any(|client| client.machine_capable && client.interest == SurfaceInterest::Suspended)
    {
        return;
    }
    let projection = shell_workspace_projection(app);
    clients.retain(|_, client| {
        if client.machine_capable
            && client.interest == SurfaceInterest::Suspended
            && client.last_shell_workspaces != projection
        {
            if client
                .send_control(ServerMessage::ShellWorkspaces(projection.clone()))
                .is_err()
            {
                return false;
            }
            client.last_shell_workspaces.clone_from(&projection);
        }
        true
    });
}

fn shell_resize_projection(
    rect: Rect,
    left_seam: Option<Rect>,
    right_seam: Option<Rect>,
    main: Rect,
    pane: Rect,
) -> Option<protocol::ShellResize> {
    let left = left_seam.is_some_and(|seam| seam.x == rect.right().saturating_sub(1));
    let seam = if left { left_seam? } else { right_seam? };
    let other = if left {
        right_seam.map_or(0, |s| main.right().saturating_sub(s.x))
    } else {
        left_seam.map_or(0, |s| s.x.saturating_sub(main.x).saturating_add(1))
    };
    Some(protocol::ShellResize {
        left,
        column: seam.x,
        top: pane.y.max(seam.y),
        bottom: pane.bottom().min(seam.bottom()),
        origin: if left { main.x } else { main.right() },
        maximum: main
            .width
            .saturating_sub(24 + other)
            .clamp(crate::app::SIDEBAR_WIDTH_MIN, crate::app::SIDEBAR_WIDTH_MAX),
    })
}

fn shell_workspace_projection(app: &App) -> Vec<protocol::ShellWorkspace> {
    let order = app.workspace_display_order();
    order
        .iter()
        .take(256)
        .filter_map(|(index, nested)| {
            let workspace = app.workspaces.get(*index)?;
            let state = ui::sidebar::rollup(app, *index);
            Some(protocol::ShellWorkspace {
                dot: state.dot().to_string(),
                dot_color: protocol::pack(state.color(&app.theme)),
                id: workspace.id.clone(),
                index: u16::try_from(*index).ok()?,
                name: workspace.name.clone(),
                cwd: ui::short_path(&workspace.cwd, u16::MAX),
                branch: workspace.branch.clone(),
                active: *index == app.active_ws,
                selected: app.sidebar_focus == Some(crate::app::SidebarListFocus::Workspaces)
                    && order
                        .get(app.workspace_cursor)
                        .is_some_and(|(selected, _)| selected == index),
                nested: *nested,
            })
        })
        .collect()
}

/// Render and enqueue one client's next frame. Returns true when its writer is
/// disconnected and the caller should remove it.
fn render_client(
    app: &mut App,
    client: &mut ClientState,
    interactive: bool,
    force_all: bool,
    partial_pass: bool,
    damage: &HashMap<crate::ids::PaneId, crate::terminal::vt::DamageSnapshot>,
) -> RenderClientOutcome {
    CLIENT_PROJECTIONS.fetch_add(1, Ordering::Relaxed);
    let area = Rect::new(0, 0, client.size.0, client.size.1);
    if client.render_buf.area != area {
        client.render_buf = Buffer::empty(area);
        client.last_frame = None;
        client.force_full = true;
        client.retained_ready = false;
        client.retained_hyperlinks.clear();
    }

    let unsupported_image_notes = app.config.kitty_graphics
        && !client.graphics_usable()
        && !app.workspaces.is_empty()
        && app.layout().leaves().iter().any(|id| {
            app.panes
                .get(id)
                .and_then(|pane| pane.engine.lock().ok())
                .is_some_and(|engine| engine.has_kitty_graphics())
        });
    let may_patch = partial_pass
        && client.retained_ready
        && !client.force_full
        && !client.behind
        && client.last_frame.is_some()
        // Unsupported Kitty images are represented by notes painted over their
        // reserved cells. A row patch would erase those notes, so this display
        // renders its panes fully; the finished buffer still goes out as a diff.
        && !unsupported_image_notes;
    let patched = if may_patch {
        let mut target = ui::RenderTarget::new(&mut client.render_buf, area);
        ui::patch_terminal_damage(
            &mut target,
            app,
            &client.retained_pane_content,
            damage,
            &mut client.retained_hyperlinks,
        )
        .map(|()| {
            (
                target.cursor(),
                target.cursor_visible(),
                target.cursor_style(),
            )
        })
        .ok()
    } else {
        None
    };

    let previous_shell_rows = app.client_shell_dock_rows;
    let previous_workspace_paths = app.config.layout.workspace_paths;
    let scoped_sidebars = client.machine_capable && client.shell_dock_layout.owns_workspaces;
    if scoped_sidebars {
        if client.shell_sidebars.is_none() {
            let mut layout = app.sidebars.to_config();
            if let Some(width) = client.shell_dock_layout.workspace_width {
                for side in [&mut layout.left, &mut layout.right] {
                    if side.docks.iter().any(|dock| dock == "workspaces") {
                        side.width = width;
                    }
                }
            }
            client.shell_sidebars = Some(protocol::ShellSidebars {
                revision: 0,
                layout,
                workspace_paths: app.config.layout.workspace_paths,
            });
        }
        let sidebars = client.sidebar_cache.get_or_insert_with(|| {
            crate::app::Sidebars::from_config(
                &client
                    .shell_sidebars
                    .as_ref()
                    .expect("initialized layout")
                    .layout,
            )
        });
        std::mem::swap(&mut app.sidebars, sidebars);
        app.config.layout.workspace_paths = client
            .shell_sidebars
            .as_ref()
            .expect("initialized shell state")
            .workspace_paths;
    }
    let previous_shell_leading = app.client_shell_dock_leading;
    let previous_workspace_indent = app.client_shell_dock_indent_workspaces;
    let previous_machine_capable = app.client_machine_capable;
    let previous_shell_owner = app.client_shell_owns_workspaces;
    let previous_session_chrome_owner = app.client_shell_owns_session_chrome;
    let previous_shell_rect = app.client_shell_dock_rect;
    app.client_shell_dock_rows = client.shell_dock_layout.rows;
    app.client_shell_dock_leading = client.shell_dock_layout.leading;
    app.client_shell_dock_indent_workspaces = client.shell_dock_layout.indent_workspaces;
    app.client_machine_capable = client.machine_capable;
    app.client_shell_owns_workspaces = client.shell_dock_layout.owns_workspaces;
    app.client_shell_owns_session_chrome = client.shell_dock_layout.owns_session_chrome;
    app.client_shell_dock_rect = None;
    let (cursor, cursor_visible, cursor_style, shell_dock, shell_workspaces) =
        if let Some(cursor) = patched {
            PARTIAL_TERMINAL_PROJECTIONS.fetch_add(1, Ordering::Relaxed);
            (
                cursor.0,
                cursor.1,
                cursor.2,
                client.last_shell_dock,
                client.last_shell_workspaces.clone(),
            )
        } else {
            if partial_pass {
                RETAINED_RENDER_FALLBACKS.fetch_add(1, Ordering::Relaxed);
            }
            FULL_TERMINAL_PROJECTIONS.fetch_add(1, Ordering::Relaxed);
            client.render_buf.reset();
            app.set_render_display(
                client.graphics_usable(),
                client.cell_width_px,
                client.cell_height_px,
            );
            let mut target = ui::RenderTarget::new(&mut client.render_buf, area);
            let (shell_overlay, session_slot, session_button, shell_geometry) = if interactive {
                ui::render_into(&mut target, app);
                client
                    .retained_pane_content
                    .clone_from(&app.pane_content_rects);
                client
                    .retained_hyperlinks
                    .clone_from(&app.rendered_hyperlinks);
                client.retained_ready = true;
                (
                    target.overlay(),
                    app.named_session_slot_rect,
                    app.named_session_button_rect,
                    (
                        app.left_seam,
                        app.right_seam,
                        app.last_main_area,
                        app.last_pane_area,
                    ),
                )
            } else {
                let projection = ui::render_projection(&mut target, app);
                client.retained_pane_content = projection.pane_content;
                client.retained_hyperlinks = projection.hyperlinks;
                client.retained_ready = true;
                app.client_shell_dock_rect = projection.shell_dock;
                (
                    projection.shell_overlay,
                    projection.session_slot,
                    projection.session_button,
                    (
                        projection.left_seam,
                        projection.right_seam,
                        projection.main_area,
                        projection.pane_area,
                    ),
                )
            };
            client.graphics_occlusion = target.graphics_occlusion();
            app.clear_render_display();
            (
                target.cursor(),
                target.cursor_visible(),
                target.cursor_style(),
                app.client_shell_dock_rect
                    .map(|rect| protocol::ShellDockRect {
                        resize: shell_resize_projection(
                            rect,
                            shell_geometry.0,
                            shell_geometry.1,
                            shell_geometry.2,
                            shell_geometry.3,
                        ),
                        session_slot: session_slot.map(|slot| protocol::ShellDockBlock {
                            x: slot.x,
                            y: slot.y,
                            width: slot.width,
                            height: slot.height,
                        }),
                        session_button: session_button.map(|button| protocol::ShellDockBlock {
                            x: button.x,
                            y: button.y,
                            width: button.width,
                            height: button.height,
                        }),
                        overlay: shell_overlay.map(|overlay| protocol::ShellDockBlock {
                            x: overlay.x,
                            y: overlay.y,
                            width: overlay.width,
                            height: overlay.height,
                        }),
                        overlay_dims_background: target.overlay_dims_background(),
                        workspace_focused: app.sidebar_focus
                            == Some(crate::app::SidebarListFocus::Workspaces),
                        workspace_modal: target.overlay_owns_input()
                            || app.mode != crate::app::Mode::Normal
                            || app.ws_menu.is_some()
                            || app.ws_rename.is_some()
                            || app.named_session_menu.is_some(),
                        x: rect.x,
                        y: rect.y,
                        width: rect.width,
                        height: rect.height,
                        show_paths: app.config.layout.workspace_paths,
                        normal_fg: protocol::pack(app.theme.subtext1),
                        secondary_fg: protocol::pack(app.theme.overlay0),
                        active_fg: protocol::pack(app.theme.accent),
                        active_secondary_fg: protocol::pack(app.theme.subtext0),
                        active_bg: protocol::pack(app.theme.sel_bg),
                        branch_fg: protocol::pack(app.theme.green),
                        chrome: protocol::MachineFormTheme {
                            surface: protocol::pack(app.theme.surface0),
                            border: protocol::pack(app.theme.border_focus),
                            text: protocol::pack(app.theme.text),
                            subtext0: protocol::pack(app.theme.subtext0),
                            subtext1: protocol::pack(app.theme.subtext1),
                            accent: protocol::pack(app.theme.accent),
                            accent_text: protocol::pack(app.theme.crust),
                            divider: protocol::pack(app.theme.overlay0),
                            rule: protocol::pack(app.theme.surface1),
                            error: protocol::pack(app.theme.coral),
                        },
                    }),
                shell_workspace_projection(app),
            )
        };
    // Hover changes terminal styling, so it disables retained row patching,
    // but it does not cover the freshly rendered link text. Test eligibility
    // without that one style-only state; every real overlay remains fail-closed.
    let hover_link = app.hover_link.take();
    let hyperlinks_uncovered = ui::retained_pty_eligible(app);
    app.hover_link = hover_link;
    if !hyperlinks_uncovered {
        client.retained_hyperlinks.clear();
    }
    if scoped_sidebars {
        std::mem::swap(
            &mut app.sidebars,
            client
                .sidebar_cache
                .as_mut()
                .expect("initialized layout cache"),
        );
        app.config.layout.workspace_paths = previous_workspace_paths;
    }
    if !interactive {
        app.client_shell_dock_rows = previous_shell_rows;
        app.client_shell_dock_leading = previous_shell_leading;
        app.client_shell_dock_indent_workspaces = previous_workspace_indent;
        app.client_machine_capable = previous_machine_capable;
        app.client_shell_owns_workspaces = previous_shell_owner;
        app.client_shell_owns_session_chrome = previous_session_chrome_owner;
        app.client_shell_dock_rect = previous_shell_rect;
    }
    if client.shell_sidebars != client.last_shell_sidebars {
        if let Some(state) = &client.shell_sidebars {
            if client
                .send_control(ServerMessage::ShellSidebars(state.clone()))
                .is_err()
            {
                return RenderClientOutcome {
                    enqueued: false,
                    disconnected: true,
                };
            }
        }
        client
            .last_shell_sidebars
            .clone_from(&client.shell_sidebars);
    }
    if client.machine_capable && shell_workspaces != client.last_shell_workspaces {
        if client
            .send_control(ServerMessage::ShellWorkspaces(shell_workspaces.clone()))
            .is_err()
        {
            return RenderClientOutcome {
                enqueued: false,
                disconnected: true,
            };
        }
        client.last_shell_workspaces = shell_workspaces;
    }
    if client.shell_dock_dirty || shell_dock != client.last_shell_dock {
        if client
            .send_control(ServerMessage::ShellDock(shell_dock))
            .is_err()
        {
            return RenderClientOutcome {
                enqueued: false,
                disconnected: true,
            };
        }
        client.last_shell_dock = shell_dock;
        client.shell_dock_dirty = false;
    }

    let full = force_all
        || client.force_full
        || client.behind
        || client.last_frame.as_ref().is_none_or(|previous| {
            previous.width != client.render_buf.area.width
                || previous.height != client.render_buf.area.height
        });
    // A hyperlink change replaces the diff with a full frame, which clears the
    // host screen. Only a client that already has images needs that replay.
    let upgrade_full = !full
        && app.config.kitty_graphics
        && client.graphics.host_has_pixels()
        && client.last_frame.as_ref().is_some_and(|previous| {
            let current_hyperlinks =
                protocol::frame_hyperlinks(previous, &client.retained_hyperlinks);
            if previous.hyperlinks != current_hyperlinks {
                return true;
            }
            if current_hyperlinks.is_empty() {
                return false;
            }
            // `diff_buffer` writes the baseline, so probe a copy.
            let mut probe = previous.clone();
            let runs = protocol::diff_buffer(&mut probe, &client.render_buf);
            protocol::diff_intersects_hyperlinks(&runs, &current_hyperlinks)
        });
    if client.graphics_supported && !client.graphics_usable() && (full || upgrade_full) {
        client.graphics.request_replay();
    }
    let StagedGraphics {
        bytes: graphics,
        cache: staged_cache,
        remainder,
    } = stage_kitty_frame(app, client, full || upgrade_full);
    // A continuation is not a screen clear. Keep its baseline until the bytes
    // are accepted so a full queue cannot turn the next attempt into a replay.
    let preserve_graphics = client.graphics_partial && !full && !upgrade_full;
    let graphics_baseline = preserve_graphics
        .then(|| client.last_frame.clone())
        .flatten();
    let message = if full {
        let mut frame = protocol::frame_from_buffer(
            &client.render_buf,
            cursor,
            cursor_visible,
            protocol::HostCursorStyle::from_appearance(cursor_style),
        );
        frame.hyperlinks = protocol::frame_hyperlinks(&frame, &client.retained_hyperlinks);
        client.last_frame = Some(frame.clone());
        frame.graphics = graphics;
        Some(ServerMessage::Frame(frame))
    } else {
        let previous = client.last_frame.as_mut().expect("frame baseline exists");
        let cursor_style = protocol::HostCursorStyle::from_appearance(cursor_style);
        let cursor_moved = previous.cursor != cursor
            || previous.cursor_visible != cursor_visible
            || previous.cursor_style != cursor_style;
        let runs = protocol::diff_buffer(previous, &client.render_buf);
        let current_hyperlinks = protocol::frame_hyperlinks(previous, &client.retained_hyperlinks);
        let hyperlinks_changed = previous.hyperlinks != current_hyperlinks;
        let linked_cells_changed = protocol::diff_intersects_hyperlinks(&runs, &current_hyperlinks);
        previous.hyperlinks = current_hyperlinks;
        previous.cursor = cursor;
        previous.cursor_visible = cursor_visible;
        previous.cursor_style = cursor_style;
        if hyperlinks_changed || linked_cells_changed {
            let mut frame = previous.clone();
            frame.graphics = graphics;
            Some(ServerMessage::Frame(frame))
        } else if runs.is_empty() && !cursor_moved && graphics.is_empty() {
            None
        } else {
            Some(ServerMessage::FrameDiff(protocol::FrameDiff {
                width: previous.width,
                height: previous.height,
                runs,
                cursor,
                cursor_visible,
                cursor_style,
                graphics,
            }))
        }
    };

    let Some(message) = message else {
        // Nothing is left to send, for example because the image whose upload
        // was pending is gone. Keeping it pending would redraw forever.
        client.graphics = staged_cache;
        client.graphics_pending = remainder;
        client.graphics_partial = remainder;
        UNCHANGED_PROJECTIONS.fetch_add(1, Ordering::Relaxed);
        return RenderClientOutcome::default();
    };
    let message = match (client.prepare_ticket, message) {
        (Some(ticket), ServerMessage::Frame(frame)) => {
            ServerMessage::PreparedFrame { ticket, frame }
        }
        (_, message) => message,
    };
    CHANGED_PROJECTIONS.fetch_add(1, Ordering::Relaxed);
    match client.sender.try_send_frame(message) {
        Ok(()) => {
            FRAMES_ENQUEUED.fetch_add(1, Ordering::Relaxed);
            client.prepare_ticket = None;
            client.behind = false;
            client.force_full = false;
            client.graphics = staged_cache;
            client.graphics_pending = remainder;
            client.graphics_partial = remainder;
            RenderClientOutcome {
                enqueued: true,
                disconnected: false,
            }
        }
        Err(FrameSendError::Full) => {
            FRAMES_BACKPRESSURED.fetch_add(1, Ordering::Relaxed);
            if preserve_graphics {
                client.last_frame = graphics_baseline;
                client.graphics_pending = true;
            } else {
                client.behind = true;
                client.graphics_pending = false;
                client.graphics_partial = false;
                client.retained_ready = false;
            }
            RenderClientOutcome::default()
        }
        Err(FrameSendError::Disconnected) => RenderClientOutcome {
            enqueued: false,
            disconnected: true,
        },
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct RenderClientOutcome {
    enqueued: bool,
    disconnected: bool,
}

struct StagedGraphics {
    bytes: Vec<u8>,
    cache: crate::terminal::kitty_graphics::HostGraphicsCache,
    remainder: bool,
}

fn stage_kitty_frame(app: &App, client: &ClientState, replay: bool) -> StagedGraphics {
    let mut cache = client.graphics.clone();
    if !app.config.kitty_graphics {
        return StagedGraphics {
            bytes: cache.take_uploaded_deletes(),
            cache,
            remainder: false,
        };
    }
    if !client.graphics_usable() {
        if client.graphics_supported && replay {
            cache.request_replay();
        }
        return StagedGraphics {
            bytes: Vec::new(),
            cache,
            remainder: false,
        };
    }
    if replay {
        cache.request_replay();
    }
    let mut live = HashSet::new();
    let mut inspected = HashSet::new();
    let mut placements = Vec::new();
    let mut retained = HashMap::new();
    for (id, pane) in &app.panes {
        live.insert(id.0);
        let Ok(engine) = pane.engine.lock() else {
            continue;
        };
        inspected.insert(id.0);
        for (image_id, fingerprint) in engine.retained_kitty_images() {
            retained.insert(
                crate::terminal::kitty_graphics::SourceKey {
                    pane_id: id.0,
                    image_id,
                },
                fingerprint,
            );
        }
        if !engine.has_kitty_graphics() {
            continue;
        }
        let Some(area) = client
            .retained_pane_content
            .iter()
            .find_map(|(pane_id, rect)| (*pane_id == *id).then_some(*rect))
        else {
            continue;
        };
        for visible in engine.kitty_visible_placements(client.cell_width_px, client.cell_height_px)
        {
            placements.push(crate::terminal::kitty_graphics::ScreenPlacement {
                pane_id: id.0,
                area_x: area.x,
                area_y: area.y,
                area_width: area.width,
                area_height: area.height,
                cell_width_px: u32::from(client.cell_width_px),
                cell_height_px: u32::from(client.cell_height_px),
                visible,
            });
        }
    }
    // Stable ordering makes the global piece/upload budgets independent of the
    // App hash-map iteration order (including retries and passive clients).
    placements.sort_unstable_by_key(|p| (p.pane_id, p.visible.image_id, p.visible.placement_id));
    let bytes = crate::terminal::kitty_graphics::encode_occluded_host_frame(
        &mut cache,
        &placements,
        &live,
        &inspected,
        &retained,
        &client.graphics_occlusion,
    );
    let remainder = cache.remainder();
    StagedGraphics {
        bytes,
        cache,
        remainder,
    }
}

fn bind_client_listener(
    path: &Path,
    startup_lock: &transport::ServerStartupLock,
) -> io::Result<transport::Listener> {
    startup_lock.reclaim_stale_socket(path)?;
    transport::bind(path)
}

/// What a new attach asks its host terminal during the handshake.
#[derive(Default)]
pub(crate) struct HandshakeProbes {
    pub(crate) terminal_theme: AtomicBool,
    pub(crate) kitty_graphics: AtomicBool,
}

impl HandshakeProbes {
    pub(crate) fn new(terminal_theme: bool, kitty_graphics: bool) -> Self {
        Self {
            terminal_theme: AtomicBool::new(terminal_theme),
            kitty_graphics: AtomicBool::new(kitty_graphics),
        }
    }
}

/// New attaches learn the Kitty setting from `Ready`. When it turns on, clients
/// already attached are asked once; each asks its own terminal at most once.
fn sync_graphics_probe(handshake: &HandshakeProbes, enabled: bool, clients: &Clients) {
    if !enabled {
        handshake.kitty_graphics.store(false, Ordering::Relaxed);
    } else if !handshake.kitty_graphics.swap(true, Ordering::Relaxed) {
        for client in clients.values() {
            let _ = client.send_control(ServerMessage::ProbeHostGraphics);
        }
    }
}

fn start_client_listener(
    listener: transport::Listener,
    app_tx: Sender<AppEvent>,
    handshake: Arc<HandshakeProbes>,
) {
    thread::spawn(move || {
        for (id, stream) in (1u64..).zip(transport::incoming(&listener)) {
            // Same owner check as the API socket. The private socket folder
            // already keeps other accounts out; this holds even if its
            // permissions were loosened.
            if transport::validate_peer(&stream).is_err() {
                continue;
            }
            let app_tx = app_tx.clone();
            let handshake = handshake.clone();
            thread::spawn(move || handle_client(id, stream, app_tx, handshake));
        }
    });
}

/// Remove a listener pathname only after its listener has been dropped and the
/// startup lock is still held. Named pipes have no filesystem path to clean up.
fn remove_unbound_socket(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let _ = path;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }
}

fn ends_client_writer(message: &ServerMessage) -> bool {
    matches!(
        message,
        ServerMessage::Detach | ServerMessage::ServerShutdown { .. }
    )
}

pub(super) fn handle_client(
    id: u64,
    stream: Conn,
    app_tx: Sender<AppEvent>,
    handshake: Arc<HandshakeProbes>,
) {
    let mut reader = BufReader::new(stream.clone());
    let mut writer = stream;

    // Reject with a reason the user can act on. `Hello` keeps a frozen wire shape
    // so every released client decodes here, but a corrupt or truly foreign frame
    // still has to answer with the mismatch error rather than hanging up silently:
    // the client turns a dropped socket into an opaque IO error.
    let reject_version = |writer: &mut Conn, version: Option<u32>| {
        crate::logging::event(
            crate::logging::EventKind::ServerClientHandshakeRejected,
            &[
                crate::logging::Field::Reason(crate::logging::Reason::VersionMismatch),
                crate::logging::Field::ProtocolVersion(u64::from(version.unwrap_or(0))),
            ],
        );
        let _ = protocol::write_version_mismatch(writer, version);
    };

    let (cols, rows) = match protocol::read_message::<_, ClientMessage>(&mut reader) {
        Ok(ClientMessage::Hello {
            version,
            cols,
            rows,
        }) => {
            if version != protocol::PROTOCOL_VERSION {
                reject_version(&mut writer, Some(version));
                return;
            }
            (cols, rows)
        }
        Ok(_) => {
            reject_version(&mut writer, None);
            return;
        }
        Err(_) => {
            reject_version(&mut writer, None);
            return;
        }
    };

    if protocol::write_message(
        &mut writer,
        &ServerMessage::Welcome {
            version: protocol::PROTOCOL_VERSION,
            error: None,
        },
    )
    .is_err()
    {
        return;
    }

    let probe_terminal = handshake.terminal_theme.load(Ordering::Relaxed);
    let probe_graphics = handshake.kitty_graphics.load(Ordering::Relaxed);
    if protocol::write_message(
        &mut writer,
        &ServerMessage::Ready {
            probe_terminal,
            probe_graphics,
        },
    )
    .is_err()
    {
        return;
    }
    if protocol::write_message(
        &mut writer,
        &ServerMessage::EndpointIdentity {
            boot_id: server_boot_id(),
            session: crate::session::display_name(),
        },
    )
    .is_err()
    {
        return;
    }
    // A background connection sends its non-Active interest before colors.
    // Reading that interest first keeps the new client from becoming the
    // foreground display and applying its palette during handshake.
    let mut interest = SurfaceInterest::Active;
    let (terminal_colors, colors_known) = if probe_terminal {
        let colors = loop {
            match protocol::read_message::<_, ClientMessage>(&mut reader) {
                Ok(ClientMessage::SurfaceInterest(next)) => interest = next,
                Ok(ClientMessage::TerminalColors(next)) => break next,
                _ => return,
            }
        };
        (colors, true)
    } else {
        (None, true)
    };

    let (message_tx, message_rx) = mpsc::channel::<ServerMessage>();
    let health_tx = message_tx.clone();
    let frame_pending = Arc::new(AtomicBool::new(false));
    let writer_frame_pending = frame_pending.clone();
    thread::spawn(move || {
        for msg in message_rx {
            let frame_stats = match &msg {
                ServerMessage::Frame(_) | ServerMessage::PreparedFrame { .. } => {
                    Some((true, 0usize))
                }
                ServerMessage::FrameDiff(frame) => Some((false, frame.runs.len())),
                _ => None,
            };
            if frame_stats.is_some() {
                // Match sync_channel(1): receiving frees the single frame slot,
                // even while the socket write itself is still in progress.
                writer_frame_pending.store(false, Ordering::Release);
            }
            let stop = ends_client_writer(&msg);
            match protocol::write_message_counted(&mut writer, &msg) {
                Ok(bytes) => {
                    if let Some((full, runs)) = frame_stats {
                        FRAMES_SENT.fetch_add(1, Ordering::Relaxed);
                        FULL_FRAMES_SENT.fetch_add(u64::from(full), Ordering::Relaxed);
                        DIFF_RUNS_SENT.fetch_add(runs as u64, Ordering::Relaxed);
                        FRAME_BYTES_SENT.fetch_add(bytes as u64, Ordering::Relaxed);
                    }
                    if stop {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    if app_tx
        .send(AppEvent::ClientConnected {
            id,
            messages: message_tx,
            frame_pending,
            cols,
            rows,
            terminal_colors,
            colors_known,
            interest,
        })
        .is_err()
    {
        return;
    }

    loop {
        match protocol::read_message::<_, ClientMessage>(&mut reader) {
            Ok(ClientMessage::Key(k)) => {
                if app_tx
                    .send(AppEvent::ClientInput {
                        id,
                        input: ClientInput::Key(k),
                    })
                    .is_err()
                {
                    break;
                }
            }
            Ok(ClientMessage::Mouse(m)) => {
                if app_tx
                    .send(AppEvent::ClientInput {
                        id,
                        input: ClientInput::Mouse(m),
                    })
                    .is_err()
                {
                    break;
                }
            }
            Ok(ClientMessage::Paste(s)) => {
                if app_tx
                    .send(AppEvent::ClientInput {
                        id,
                        input: ClientInput::Paste(s),
                    })
                    .is_err()
                {
                    break;
                }
            }
            Ok(ClientMessage::ClipboardImage(png)) => {
                let Ok(path) = crate::clipboard_image::stage_png(&png) else {
                    continue;
                };
                if app_tx
                    .send(AppEvent::ClientInput {
                        id,
                        input: ClientInput::PasteImage(path.clone()),
                    })
                    .is_err()
                {
                    crate::clipboard_image::discard_staged_png(&path);
                    break;
                }
            }
            Ok(ClientMessage::ClipboardSucceeded { receipt }) => {
                if app_tx
                    .send(AppEvent::ClientClipboardSucceeded { id, receipt })
                    .is_err()
                {
                    break;
                }
            }
            Ok(ClientMessage::Resize {
                cols,
                rows,
                cell_width_px,
                cell_height_px,
            }) => {
                if app_tx
                    .send(AppEvent::ClientInput {
                        id,
                        input: ClientInput::Resize {
                            cols,
                            rows,
                            cell_width_px,
                            cell_height_px,
                        },
                    })
                    .is_err()
                {
                    break;
                }
            }
            Ok(ClientMessage::CellPixels {
                cell_width_px,
                cell_height_px,
            }) => {
                if app_tx
                    .send(AppEvent::ClientCellPixels {
                        id,
                        cell_width_px,
                        cell_height_px,
                    })
                    .is_err()
                {
                    break;
                }
            }
            Ok(ClientMessage::HostGraphics { supported }) => {
                if app_tx
                    .send(AppEvent::ClientHostGraphics { id, supported })
                    .is_err()
                {
                    break;
                }
            }
            Ok(ClientMessage::PrepareSurface { ticket, cols, rows }) => {
                if app_tx
                    .send(AppEvent::ClientPrepareSurface {
                        id,
                        ticket,
                        cols,
                        rows,
                    })
                    .is_err()
                {
                    break;
                }
            }
            Ok(ClientMessage::SurfaceInterest(interest)) => {
                if app_tx
                    .send(AppEvent::ClientSurfaceInterest { id, interest })
                    .is_err()
                {
                    break;
                }
            }
            Ok(ClientMessage::ShellSidebars(state)) => {
                if state.layout.left.docks.len() > crate::app::MAX_DOCKS_PER_SIDE
                    || state.layout.right.docks.len() > crate::app::MAX_DOCKS_PER_SIDE
                    || state
                        .layout
                        .left
                        .docks
                        .iter()
                        .chain(&state.layout.right.docks)
                        .any(|id| id.len() > 256)
                    || state.layout.left.dock_weights.len() > crate::app::MAX_DOCKS_PER_SIDE
                    || state.layout.right.dock_weights.len() > crate::app::MAX_DOCKS_PER_SIDE
                {
                    break;
                }
                if app_tx
                    .send(AppEvent::ClientShellSidebars { id, state })
                    .is_err()
                {
                    break;
                }
            }
            Ok(ClientMessage::ShellDockLayout(layout)) => {
                if app_tx
                    .send(AppEvent::ClientShellDockLayout { id, layout })
                    .is_err()
                {
                    break;
                }
            }
            Ok(ClientMessage::ShellWorkspaceFocus { workspace_id }) => {
                if workspace_id.len() > 256 {
                    break;
                }
                if app_tx
                    .send(AppEvent::ClientShellWorkspaceFocus { id, workspace_id })
                    .is_err()
                {
                    break;
                }
            }
            Ok(ClientMessage::ShellWorkspaceMenu {
                workspace_id,
                col,
                row,
            }) => {
                if workspace_id.len() > 256 {
                    break;
                }
                if app_tx
                    .send(AppEvent::ClientShellWorkspaceMenu {
                        id,
                        workspace_id,
                        col,
                        row,
                    })
                    .is_err()
                {
                    break;
                }
            }
            Ok(ClientMessage::OpenWorkspacePicker) => {
                if app_tx
                    .send(AppEvent::ClientOpenWorkspacePicker { id })
                    .is_err()
                {
                    break;
                }
            }
            Ok(ClientMessage::HealthCheck { nonce }) => {
                if health_tx
                    .send(ServerMessage::HealthCheck { nonce })
                    .is_err()
                {
                    break;
                }
            }
            Ok(ClientMessage::Detach) | Err(_) => {
                let _ = app_tx.send(AppEvent::ClientDetach { id });
                break;
            }
            Ok(ClientMessage::TerminalColors(colors)) => {
                if app_tx
                    .send(AppEvent::ClientTerminalColors { id, colors })
                    .is_err()
                {
                    break;
                }
            }
            Ok(ClientMessage::Hello { .. }) => {}
        }
    }
}

fn server_boot_id() -> u64 {
    static BOOT_ID: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *BOOT_ID.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        nanos.rotate_left(17) ^ u64::from(std::process::id())
    })
}

/// Graceful shutdown on a termination signal. The handler only flips an atomic
/// and writes a self-pipe (async-signal-safe); a waiter thread then posts
/// `AppEvent::Shutdown` so a sleeping event loop still exits through the normal
/// path — clients notified, the session saved — instead of dying mid-state on
/// SIGTERM (logout, `kill`, system shutdown).
#[cfg(unix)]
mod shutdown {
    use std::io;
    use std::os::fd::RawFd;
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use std::sync::mpsc::Sender;
    use std::thread;

    use crate::event::AppEvent;

    static FLAG: AtomicBool = AtomicBool::new(false);
    static WRITE_FD: AtomicI32 = AtomicI32::new(-1);
    static WAKE_AVAILABLE: AtomicBool = AtomicBool::new(false);

    pub fn requested() -> bool {
        FLAG.load(Ordering::Relaxed)
    }

    pub fn wake_available() -> bool {
        WAKE_AVAILABLE.load(Ordering::Relaxed)
    }

    pub fn install(tx: Sender<AppEvent>) {
        let mut fds = [-1, -1];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            install_handler();
            return;
        }
        if set_cloexec(fds[0]).is_err() || set_nonblocking_cloexec(fds[1]).is_err() {
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            install_handler();
            return;
        }
        WRITE_FD.store(fds[1], Ordering::Relaxed);
        let read_fd = fds[0];
        install_handler();
        if thread::Builder::new()
            .name("luvus-signal".into())
            .spawn(move || wait_for_signal(read_fd, tx))
            .is_ok()
        {
            WAKE_AVAILABLE.store(true, Ordering::Relaxed);
        }
    }

    fn wait_for_signal(read_fd: RawFd, tx: Sender<AppEvent>) {
        let mut buf = [0u8; 8];
        loop {
            let count = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if count > 0 {
                FLAG.store(true, Ordering::Relaxed);
                let _ = tx.send(AppEvent::Shutdown);
                continue;
            }
            if count < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
            }
            break;
        }
    }

    fn install_handler() {
        extern "C" fn on_signal(_sig: libc::c_int) {
            FLAG.store(true, Ordering::Relaxed);
            let fd = WRITE_FD.load(Ordering::Relaxed);
            if fd >= 0 {
                write_wake_preserving_errno(fd);
            }
        }
        unsafe {
            let h = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            libc::signal(libc::SIGTERM, h);
            libc::signal(libc::SIGHUP, h);
            libc::signal(libc::SIGINT, h);
        }
    }

    fn write_wake_preserving_errno(fd: RawFd) {
        let byte = 1u8;
        unsafe {
            let errno = errno_location();
            let saved_errno = errno.as_ref().copied();
            let _ = libc::write(fd, (&byte as *const u8).cast(), 1);
            if let Some(saved_errno) = saved_errno {
                *errno = saved_errno;
            }
        }
    }

    #[cfg(any(
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "dragonfly"
    ))]
    unsafe fn errno_location() -> *mut libc::c_int {
        libc::__error()
    }

    #[cfg(any(target_os = "linux", target_os = "hurd", target_os = "redox"))]
    unsafe fn errno_location() -> *mut libc::c_int {
        libc::__errno_location()
    }

    #[cfg(any(
        target_os = "android",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "nuttx"
    ))]
    unsafe fn errno_location() -> *mut libc::c_int {
        libc::__errno()
    }

    #[cfg(any(target_os = "solaris", target_os = "illumos"))]
    unsafe fn errno_location() -> *mut libc::c_int {
        libc::___errno()
    }

    #[cfg(target_os = "aix")]
    unsafe fn errno_location() -> *mut libc::c_int {
        libc::_Errno()
    }

    // libc exposes no common errno accessor across every possible `unix`
    // target. Unknown targets retain an async-signal-safe handler; null
    // precisely disables save/restore instead of guessing an ABI symbol.
    #[cfg(not(any(
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "linux",
        target_os = "hurd",
        target_os = "redox",
        target_os = "android",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "nuttx",
        target_os = "solaris",
        target_os = "illumos",
        target_os = "aix"
    )))]
    unsafe fn errno_location() -> *mut libc::c_int {
        std::ptr::null_mut()
    }

    fn set_cloexec(fd: RawFd) -> io::Result<()> {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn set_nonblocking_cloexec(fd: RawFd) -> io::Result<()> {
        set_cloexec(fd)?;
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Windows: no POSIX signals; the detached server is stopped via `server stop`.
#[cfg(not(unix))]
mod shutdown {
    use std::sync::mpsc::Sender;

    use crate::event::AppEvent;

    pub fn requested() -> bool {
        false
    }

    pub fn wake_available() -> bool {
        // Stop arrives as an API event, not a POSIX signal.
        true
    }

    pub fn install(_tx: Sender<AppEvent>) {}
}

#[cfg(test)]
mod tests;
