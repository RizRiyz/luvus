//! Thin client (M2): connects to the server, forwards input, and blits the
//! frames it streams back onto the real terminal. Holds no app state.

use std::io::{BufReader, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use anyhow::{anyhow, Result};
use ratatui::backend::Backend;
use ratatui::buffer::Cell;
use ratatui::crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event,
};
use ratatui::crossterm::execute;
use ratatui::layout::Position;
use ratatui::{DefaultTerminal, Terminal};

use crate::ipc::protocol::{self, ClientMessage, FrameData, FrameDiff, ServerMessage};
use crate::ipc::transport;

#[cfg(unix)]
pub trait ClientRead: Read + std::os::fd::AsRawFd {}
#[cfg(unix)]
impl<T: Read + std::os::fd::AsRawFd> ClientRead for T {}
#[cfg(not(unix))]
pub trait ClientRead: Read {}
#[cfg(not(unix))]
impl<T: Read> ClientRead for T {}

/// Wake the UI thread without a polling timer or interrupting frame decoding.
#[cfg(unix)]
struct CompletionReader<F: FnMut(&str)> {
    source: Box<dyn ClientRead>,
    wake: std::os::unix::net::UnixStream,
    completion: Arc<crate::clipboard::Completion>,
    notify: F,
}

#[cfg(unix)]
impl<F: FnMut(&str)> Read for CompletionReader<F> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        use std::os::fd::AsRawFd;
        if bytes.is_empty() {
            return Ok(0);
        }
        loop {
            let mut fds = [
                libc::pollfd {
                    fd: self.source.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.wake.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // Both descriptors remain owned by this reader throughout poll.
            if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if fds[1].revents != 0 {
                let mut drain = [0; 128];
                while self.wake.read(&mut drain).is_ok_and(|n| n > 0) {}
                if let Some(message) = self.completion.take() {
                    (self.notify)(message);
                }
            }
            if fds[0].revents != 0 {
                return self.source.read(bytes);
            }
        }
    }
}

#[cfg(unix)]
impl<F: FnMut(&str)> Drop for CompletionReader<F> {
    fn drop(&mut self) {
        self.completion.close();
    }
}

#[derive(Debug)]
struct HandshakeIoError(std::io::Error);

impl std::fmt::Display for HandshakeIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "connection failed before the Luvus handshake: {}",
            self.0
        )
    }
}

impl std::error::Error for HandshakeIoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

pub(crate) fn is_handshake_io_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<HandshakeIoError>().is_some()
}

fn read_handshake_message<R: Read>(reader: &mut R) -> Result<ServerMessage> {
    protocol::read_message(reader).map_err(|error| HandshakeIoError(error).into())
}

fn read_welcome_message<R: Read>(reader: &mut R) -> Result<(u32, Option<String>)> {
    protocol::read_welcome_message(reader).map_err(|error| HandshakeIoError(error).into())
}

fn write_handshake_message<W: Write>(writer: &mut W, message: &ClientMessage) -> Result<()> {
    protocol::write_message(writer, message).map_err(|error| HandshakeIoError(error).into())
}

/// Attach to the local server over its Unix socket.
pub fn run(sock: &Path) -> Result<()> {
    let _logging = crate::logging::init(crate::logging::Role::Client);
    crate::logging::event(
        crate::logging::EventKind::ClientStart,
        &[crate::logging::Field::Role(crate::logging::Role::Client)],
    );
    let stream = match transport::connect(sock) {
        Ok(stream) => stream,
        Err(_) => {
            crate::logging::event(
                crate::logging::EventKind::ClientConnectFailed,
                &[crate::logging::Field::ErrorCode(
                    crate::logging::SafeId::new("io").expect("static id is valid"),
                )],
            );
            return Err(anyhow!("cannot connect to luvus server"));
        }
    };
    attach_local(stream)
}

/// Attach after the server restarted. Connects only to a server that is
/// already running: if none is, the session is reported as stopped, because
/// starting one here could undo a deliberate `luvus server stop`.
pub fn reattach(sock: &Path) -> Result<()> {
    let _logging = crate::logging::init(crate::logging::Role::Client);
    crate::logging::event(
        crate::logging::EventKind::ClientStart,
        &[crate::logging::Field::Role(crate::logging::Role::Client)],
    );
    match transport::connect(sock) {
        Ok(stream) => attach_local(stream),
        Err(_) => {
            print_session_stopped(&crate::session::display_name());
            Ok(())
        }
    }
}

fn attach_local(stream: transport::Conn) -> Result<()> {
    crate::logging::event(crate::logging::EventKind::ClientConnect, &[]);
    // `Conn` is a cloneable duplex handle: one clone reads, the other writes.
    // A damaged optional machine catalog must not make local panes inaccessible.
    // The machine selector reports the catalog error when explicitly opened.
    let profiles = crate::machine::catalog::load()
        .map(|loaded| loaded.catalog.machines)
        .unwrap_or_default();
    super::federated::run(stream.clone(), stream, profiles)
}

/// Attach a thin client over a reader/writer carrying the binary frame
/// protocol. The local path passes the two halves of a `Conn`; remote attach
/// (docs/18 RA) passes an `ssh` child's stdout/stdin — the protocol is the same.
/// Unix readers expose their descriptor so clipboard completion can wake reads.
pub fn attach<R, W>(reader: R, writer: W) -> Result<()>
where
    R: ClientRead + 'static,
    W: Write + Send + 'static,
{
    let _logging = crate::logging::init(crate::logging::Role::Client);
    crate::logging::event(
        crate::logging::EventKind::ClientStart,
        &[crate::logging::Field::Role(crate::logging::Role::Client)],
    );
    crate::logging::event(crate::logging::EventKind::ClientConnect, &[]);
    attach_inner(reader, writer, false)
}

fn attach_inner<R, W>(reader: R, writer: W, local: bool) -> Result<()>
where
    R: ClientRead + 'static,
    W: Write + Send + 'static,
{
    let mut terminal = ratatui::init();
    crate::install_tui_panic_hook();
    let mut input = ClientInput::default();
    let mut selected = crate::session::display_name();
    let mut host_cursor = AppliedHostCursor::default();
    let allow_local_file_links = local && host_terminal_shares_local_filesystem();
    let result = (|| {
        let mut reader: Box<dyn ClientRead> = Box::new(reader);
        let mut writer: Box<dyn Write + Send> = Box::new(writer);
        loop {
            let exit = run_inner(
                reader,
                writer,
                &mut terminal,
                &mut input,
                &selected,
                allow_local_file_links,
                &mut host_cursor,
            )?;
            input.route.replace(None);
            match exit {
                ClientExit::SwitchSession(name) if local => {
                    let name =
                        crate::session::parse_target_name(&name).map_err(anyhow::Error::msg)?;
                    let sock = crate::session::client_socket_path_for(name.as_deref());
                    // The selector prepares the target server before emitting
                    // SwitchSession. Never resolve through an inherited pane socket.
                    let stream =
                        transport::connect_timeout(&sock, std::time::Duration::from_secs(5))?;
                    selected = name.unwrap_or_else(|| crate::session::DEFAULT_SESSION_NAME.into());
                    reader = Box::new(stream.clone());
                    writer = Box::new(stream);
                }
                exit => break Ok::<_, anyhow::Error>(exit),
            }
        }
    })();
    input.route.close();
    #[cfg(windows)]
    drop(input.windows_input_mode.take());
    let _ = execute!(
        std::io::stdout(),
        crossterm::event::PopKeyboardEnhancementFlags,
        DisableFocusChange,
        DisableMouseCapture,
        DisableBracketedPaste
    );
    let _ = restore_applied_host_cursor(&mut std::io::stdout(), &host_cursor);
    ratatui::restore();
    match result? {
        ClientExit::Done => Ok(()),
        ClientExit::Detached => {
            crate::print_detached_status_for(crate::i18n::cli::Context::configured(), &selected);
            Ok(())
        }
        ClientExit::ServerStopped => {
            print_session_stopped(&selected);
            Ok(())
        }
        // This path serves SSH attachment, which does not reconnect by itself.
        ClientExit::ServerGone { .. } => {
            print_session_restarting(&selected);
            Ok(())
        }
        ClientExit::SwitchSession(name) => switch_session_process(&name),
    }
}

pub(super) enum ClientExit {
    Done,
    Detached,
    ServerStopped,
    /// The server went away without a deliberate stop. `announced` means it
    /// said it is restarting, so the client waits longer for the replacement.
    ServerGone {
        announced: bool,
    },
    SwitchSession(String),
}

#[derive(Clone, Default)]
struct HostColorCache {
    generation: u64,
    colors: Option<crate::terminal::theme_probe::TerminalColors>,
}

impl HostColorCache {
    fn store(&mut self, colors: Option<crate::terminal::theme_probe::TerminalColors>) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.colors = colors;
        self.generation
    }
}

#[derive(Default)]
struct ClientInput {
    route: InputRoute,
    started: bool,
    colors: std::sync::Arc<std::sync::Mutex<HostColorCache>>,
    graphics_supported: bool,
    #[cfg(windows)]
    windows_input_mode: Option<crate::terminal::host_input::WindowsInputModeGuard>,
}

fn run_inner<W>(
    reader: Box<dyn ClientRead>,
    mut writer: W,
    terminal: &mut DefaultTerminal,
    input: &mut ClientInput,
    selected: &str,
    allow_local_file_links: bool,
    host_cursor: &mut AppliedHostCursor,
) -> Result<ClientExit>
where
    W: Write + Send + 'static,
{
    let truecolor = protocol::truecolor_supported();
    input.route.colors = std::sync::Arc::clone(&input.colors);
    let size = terminal.size()?;
    write_handshake_message(&mut writer, &hello_message(size.width, size.height))?;

    #[cfg(unix)]
    let (completion, wake) = crate::clipboard::Completion::channel()?;
    #[cfg(unix)]
    let reader = CompletionReader {
        source: reader,
        wake,
        completion: completion.clone(),
        notify: crate::emit_notification,
    };
    #[cfg(not(unix))]
    let completion = crate::clipboard::Completion::local();
    let mut reader = BufReader::new(reader);
    let (server_protocol, handshake_error) = read_welcome_message(&mut reader)?;
    match handshake_error {
        // The one user-facing handshake failure is an old server after an
        // upgrade — tell them the fix, not just the symptom.
        Some(error) => {
            crate::logging::event(
                crate::logging::EventKind::ClientHandshakeRejected,
                &[
                    crate::logging::Field::Reason(crate::logging::Reason::VersionMismatch),
                    crate::logging::Field::ProtocolVersion(u64::from(protocol::PROTOCOL_VERSION)),
                ],
            );
            return Err(anyhow!(
                "server: {error}\nAn older luvus server is likely still running — \
                 run `luvus server restart` to load this version (your session is saved)."
            ));
        }
        None if server_protocol == protocol::PROTOCOL_VERSION => {}
        None => {
            crate::logging::event(
                crate::logging::EventKind::ClientHandshakeRejected,
                &[
                    crate::logging::Field::Reason(crate::logging::Reason::VersionMismatch),
                    crate::logging::Field::ProtocolVersion(u64::from(server_protocol)),
                ],
            );
            return Err(anyhow!(
                "server protocol {server_protocol} does not match client protocol {}\n\
                 Run `luvus server restart` to load this version (your session is saved).",
                protocol::PROTOCOL_VERSION
            ));
        }
    }

    let (probe_terminal, probe_graphics) = match read_handshake_message(&mut reader)? {
        ServerMessage::Ready {
            probe_terminal,
            probe_graphics,
        } => (probe_terminal, probe_graphics),
        _ => return Err(anyhow!("unexpected handshake negotiation")),
    };
    let mut pending = Vec::new();
    #[cfg(not(windows))]
    let mut partial = crate::terminal::theme_probe::ColorAccumulator::default();
    if probe_terminal && !input.started {
        let probe = crate::terminal::theme_probe::probe();
        if let Ok(mut colors) = input.colors.lock() {
            colors.store(probe.colors);
        }
        write_cached_terminal_colors(&input.route, &mut writer)?;
        pending = probe.pending;
        #[cfg(not(windows))]
        {
            partial = probe.partial;
        }
    } else if probe_terminal {
        // The sole input reader already owns stdin after initial attach.
        write_cached_terminal_colors(&input.route, &mut writer)?;
    }
    // Graphics off: never ask the terminal, exactly like a build without them.
    if probe_graphics && !input.started {
        let (graphics, extra) = crate::terminal::theme_probe::probe_kitty_graphics();
        input.graphics_supported = graphics == Some(true);
        remember_graphics_supported(input.graphics_supported);
        pending.extend(extra);
        if crate::terminal::kitty_graphics::cell_size_query_required(
            input.graphics_supported,
            reported_ioctl_cells(),
        ) {
            let (cells, extra) = crate::terminal::theme_probe::probe_host_cell_size();
            pending.extend(extra);
            remember_cell_fallback(cells);
        }
    } else if probe_graphics {
        // The input reader owns stdin after the first attach. Ask once; the
        // answer arrives as input and reaches the server as `HostGraphics`.
        let _ = crate::terminal::theme_probe::request_kitty_graphics(&mut std::io::stdout());
        input.graphics_supported = graphics_supported();
    }
    protocol::write_message(
        &mut writer,
        &ClientMessage::HostGraphics {
            supported: input.graphics_supported,
        },
    )?;
    crate::logging::event(
        crate::logging::EventKind::ClientHandshake,
        &[
            crate::logging::Field::ProtocolVersion(u64::from(protocol::PROTOCOL_VERSION)),
            crate::logging::Field::Cols(u64::from(size.width)),
            crate::logging::Field::Rows(u64::from(size.height)),
        ],
    );

    // Cell pixels ride a post-handshake message, never `Hello`: both peers have
    // now agreed on the protocol version, so this shape is safe to extend. The
    // server needs it before the first split, not only after a resize.
    protocol::write_message(&mut writer, &cell_pixels_message())?;

    // Enable input protocols only after probing. That bounds the pending-input
    // decoder to ordinary terminal key sequences and avoids mouse/paste replies
    // becoming interleaved with OSC palette responses.
    let _ = execute!(
        std::io::stdout(),
        EnableBracketedPaste,
        EnableMouseCapture,
        // Focus reporting: regaining focus (e.g. after moving the window or tabbing
        // back) is our cue that the terminal may have been repainted underneath us,
        // so we ask the server for a full frame (see the input loop).
        EnableFocusChange,
        crossterm::terminal::SetTitle(if selected == crate::session::DEFAULT_SESSION_NAME {
            match std::env::var("TERM_PROGRAM") {
                Ok(program) if program == "Apple_Terminal" => String::new(),
                _ => "luvus".to_string(),
            }
        } else {
            format!("luvus · {selected}")
        })
    );
    #[cfg(windows)]
    if !input.started {
        input.windows_input_mode = Some(crate::terminal::host_input::enable_input_mode());
    }
    // Let the terminal report Shift+Enter et al. as distinct keys, so agents get
    // a real "new line" key instead of a bare CR (see `push_key_protocol`).
    input.route.replace(Some(Box::new(writer)));
    if !input.started {
        crate::push_key_protocol();
        let route = input.route.clone();
        #[cfg(windows)]
        thread::spawn(move || input_loop(route, pending));
        #[cfg(not(windows))]
        thread::spawn(move || input_loop(route, pending, partial));
        input.started = true;
    }

    // Main thread: paint frames as they arrive. A full frame repaints the screen; a
    // diff writes only its changed cells straight to the terminal (no full re-blit,
    // no reconstructed frame) — so a busy session costs O(changed cells), not O(screen).
    // `last_cursor` parks IME when this frame hid the PTY caret: CUP onto the
    // pane even after `?25l`, so composition does not follow chrome.
    let mut last_cursor = None;
    let exit = loop {
        let message = protocol::read_message::<_, ServerMessage>(&mut reader);
        match message {
            // A full frame repaints the whole screen; a diff writes *only its changed
            // cells* straight to the terminal (O(changed), not a whole re-blit). Each
            // is wrapped in a DEC 2026 synchronized update so it paints atomically.
            Ok(ServerMessage::Frame(frame)) => {
                sync_begin();
                let r = paint_host_frame(
                    terminal,
                    &frame_cells(&frame, truecolor),
                    frame.cursor,
                    frame.cursor_visible,
                    true,
                    &mut last_cursor,
                    frame.cursor_style,
                    host_cursor,
                    |backend| {
                        write_hyperlink_runs(backend, &frame, truecolor, allow_local_file_links)?;
                        write_host_graphics(backend, &frame.graphics)
                    },
                );
                sync_end();
                if r.is_err() {
                    crate::logging::event(
                        crate::logging::EventKind::ClientRenderFailed,
                        &[crate::logging::Field::ErrorCode(
                            crate::logging::SafeId::new("io").expect("static id is valid"),
                        )],
                    );
                }
                r?;
            }
            Ok(ServerMessage::FrameDiff(diff)) => {
                sync_begin();
                let r = paint_host_frame(
                    terminal,
                    &diff_cells(&diff, truecolor),
                    diff.cursor,
                    diff.cursor_visible,
                    false,
                    &mut last_cursor,
                    diff.cursor_style,
                    host_cursor,
                    |backend| write_host_graphics(backend, &diff.graphics),
                );
                sync_end();
                if r.is_err() {
                    crate::logging::event(
                        crate::logging::EventKind::ClientRenderFailed,
                        &[crate::logging::Field::ErrorCode(
                            crate::logging::SafeId::new("io").expect("static id is valid"),
                        )],
                    );
                }
                r?;
            }
            Ok(ServerMessage::Notify(msg)) => crate::emit_notification(&msg),
            Ok(ServerMessage::Sound(signal)) => crate::emit_sound(signal),
            Ok(ServerMessage::Clipboard(text)) => {
                crate::emit_clipboard_to(&text, completion.clone());
                if let Some(message) = completion.take() {
                    crate::emit_notification(message);
                }
            }
            Ok(ServerMessage::ClipboardTracked { text, receipt }) => {
                let route = input.route.clone();
                let generation = route.generation();
                crate::emit_clipboard_tracked_to(&text, completion.clone(), move || {
                    route.send_if_generation(
                        generation,
                        ClientMessage::ClipboardSucceeded { receipt },
                    );
                });
                if let Some(message) = completion.take() {
                    crate::emit_notification(message);
                }
            }
            Ok(ServerMessage::OpenUrl(url)) => crate::platform::open_url(&url),
            Ok(ServerMessage::ProbeHostGraphics) => {
                // Graphics were turned on after attach. Ask the terminal once;
                // if this process already asked, report the answer it got.
                let message =
                    if crate::terminal::theme_probe::request_kitty_graphics(&mut std::io::stdout())
                        .unwrap_or(false)
                    {
                        // A terminal that prints the unknown question as text is
                        // healed by a full frame, as after regaining focus.
                        crossterm::terminal::size()
                            .ok()
                            .map(|(cols, rows)| resize_message(cols, rows))
                    } else {
                        Some(ClientMessage::HostGraphics {
                            supported: graphics_supported(),
                        })
                    };
                if let Some(message) = message {
                    input
                        .route
                        .send_if_generation(input.route.generation(), message);
                }
            }
            Ok(ServerMessage::SwitchSession { name }) => {
                // The server retains the source for transactional clients.
                // This legacy direct-attach path explicitly releases it before
                // handing off to another client process.
                let retired = input
                    .route
                    .writer
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .active
                    .take();
                if let Some(mut writer) = retired {
                    let _ = protocol::write_message(&mut writer, &ClientMessage::Detach);
                }
                break ClientExit::SwitchSession(name);
            }
            Ok(ServerMessage::Detach) => break ClientExit::Detached,
            Ok(ServerMessage::ServerShutdown { reason }) => {
                break if reason == protocol::SHUTDOWN_RESTARTING {
                    ClientExit::ServerGone { announced: true }
                } else {
                    ClientExit::ServerStopped
                };
            }
            Ok(_) => {}
            Err(_) => {
                crate::logging::event(
                    crate::logging::EventKind::ClientFrameError,
                    &[crate::logging::Field::ErrorCode(
                        crate::logging::SafeId::new("protocol").expect("static id is valid"),
                    )],
                );
                crate::logging::event(
                    crate::logging::EventKind::ClientDisconnect,
                    &[crate::logging::Field::Reason(
                        crate::logging::Reason::Protocol,
                    )],
                );
                break ClientExit::Done;
            }
        }
    };
    Ok(exit)
}

/// One terminal reader for the entire local client lifetime. Replacing the
/// destination drops the previous connection before the next handshake; input
/// during a handoff is discarded rather than sent to an old pane.
#[derive(Clone, Default)]
struct InputRoute {
    writer: Arc<Mutex<RouteWriter>>,
    writer_ready: Arc<Condvar>,
    closed: Arc<AtomicBool>,
    colors: std::sync::Arc<std::sync::Mutex<HostColorCache>>,
}

#[derive(Default)]
struct RouteWriter {
    generation: u64,
    active: Option<Box<dyn Write + Send>>,
    /// An active writer was taken for I/O in this generation. `None` with
    /// `writing == false` instead means an intentional handoff gap.
    writing: bool,
    pending_clipboard_ack: Option<ClientMessage>,
    pending_terminal_colors: Option<(u64, Option<crate::terminal::theme_probe::TerminalColors>)>,
    delivered_terminal_colors: u64,
}

impl InputRoute {
    fn generation(&self) -> u64 {
        self.writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    fn send_if_generation(&self, expected: u64, message: ClientMessage) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let writer = {
            let mut route = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            if route.generation != expected {
                return;
            }
            if let Some(writer) = route.active.take() {
                route.writing = true;
                writer
            } else {
                // Input may temporarily own the writer. It flushes the latest
                // receipt before returning the route to the shared slot.
                route.pending_clipboard_ack = Some(message);
                return;
            }
        };
        let mut writer = writer;
        if protocol::write_message(&mut writer, &message).is_ok() {
            self.finish_write(expected, writer);
        } else {
            self.retire_failed_write(expected);
        }
    }

    /// Write every clipboard receipt queued while this generation owned the
    /// writer, then put the writer back. Returns false when the route moved on.
    fn release_writer(&self, generation: u64, mut writer: Box<dyn Write + Send>) -> bool {
        loop {
            let pending = {
                let mut route = self.writer.lock().unwrap_or_else(|e| e.into_inner());
                if route.generation != generation || self.closed.load(Ordering::Acquire) {
                    return false;
                }
                if let Some(pending) = route.pending_clipboard_ack.take() {
                    pending
                } else {
                    route.active = Some(writer);
                    route.writing = false;
                    self.writer_ready.notify_all();
                    return true;
                }
            };
            if protocol::write_message(&mut writer, &pending).is_err() {
                self.retire_failed_write(generation);
                return false;
            }
        }
    }

    fn finish_write(&self, generation: u64, writer: Box<dyn Write + Send>) {
        if self.release_writer(generation, writer) {
            self.flush_pending_terminal_colors();
        }
    }

    fn retire_failed_write(&self, generation: u64) {
        let mut route = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        if route.generation == generation {
            route.generation = route.generation.wrapping_add(1);
            route.writing = false;
            route.pending_clipboard_ack = None;
            self.writer_ready.notify_all();
        }
    }

    fn replace(&self, writer: Option<Box<dyn Write + Send>>) {
        let installed = writer.is_some();
        let retired = {
            let mut route = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            route.generation = route.generation.wrapping_add(1);
            route.writing = false;
            route.pending_clipboard_ack = None;
            let retired = std::mem::replace(&mut route.active, writer);
            self.writer_ready.notify_all();
            retired
        };
        drop(retired);
        if installed {
            self.flush_pending_terminal_colors();
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.replace(None);
    }

    fn send(&self, event: Event) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        let Some(message) = event_message(event) else {
            return true;
        };
        self.send_message(message)
    }

    /// Unix input reports host colors. Windows tests call it directly; the
    /// Windows host-input loop does not.
    #[cfg(any(not(windows), test))]
    fn publish_terminal_colors(
        &self,
        generation: u64,
        colors: Option<crate::terminal::theme_probe::TerminalColors>,
    ) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        {
            let mut route = self
                .writer
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if generation < route.delivered_terminal_colors
                || route
                    .pending_terminal_colors
                    .as_ref()
                    .is_some_and(|(pending, _)| *pending > generation)
            {
                return true;
            }
            if generation == route.delivered_terminal_colors
                && route.pending_terminal_colors.is_none()
            {
                return true;
            }
            route.pending_terminal_colors = Some((generation, colors));
        }
        self.flush_pending_terminal_colors();
        true
    }

    fn note_delivered_terminal_colors(&self, generation: u64) {
        let mut route = self
            .writer
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if generation > route.delivered_terminal_colors {
            route.delivered_terminal_colors = generation;
        }
    }

    fn flush_pending_terminal_colors(&self) {
        let mut held: Option<(u64, Box<dyn Write + Send>)> = None;
        loop {
            let next = {
                let mut route = self
                    .writer
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if self.closed.load(Ordering::Acquire) {
                    if let Some((generation, writer)) = held.take() {
                        if route.generation == generation {
                            route.active = Some(writer);
                            route.writing = false;
                            self.writer_ready.notify_all();
                        }
                    }
                    return;
                }
                let Some((color_generation, colors)) = route.pending_terminal_colors.clone() else {
                    let restore = held.take();
                    drop(route);
                    if let Some((generation, writer)) = restore {
                        if self.release_writer(generation, writer) {
                            continue;
                        }
                    }
                    return;
                };
                if color_generation <= route.delivered_terminal_colors {
                    route.pending_terminal_colors = None;
                    continue;
                }
                let writer = if let Some((generation, writer)) = held.take() {
                    if route.generation != generation {
                        return;
                    }
                    writer
                } else if let Some(writer) = route.active.take() {
                    route.writing = true;
                    writer
                } else {
                    return;
                };
                route.pending_terminal_colors = None;
                (route.generation, color_generation, colors, writer)
            };
            let (route_generation, color_generation, colors, mut writer) = next;
            if protocol::write_message(&mut writer, &ClientMessage::TerminalColors(colors.clone()))
                .is_ok()
            {
                {
                    let mut route = self
                        .writer
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    if route.generation == route_generation
                        && color_generation > route.delivered_terminal_colors
                    {
                        route.delivered_terminal_colors = color_generation;
                    }
                }
                held = Some((route_generation, writer));
            } else {
                self.retire_failed_write(route_generation);
                let mut route = self
                    .writer
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if route.pending_terminal_colors.is_none() {
                    route.pending_terminal_colors = Some((color_generation, colors));
                }
                return;
            }
        }
    }

    fn send_message(&self, message: ClientMessage) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        // The sole input reader owns the writer during I/O. Replacement and
        // shutdown must remain possible even if the peer stops reading.
        let (generation, writer) = {
            let mut route = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            let generation = route.generation;
            loop {
                if self.closed.load(Ordering::Acquire) {
                    return false;
                }
                if route.generation != generation {
                    return true;
                }
                if let Some(writer) = route.active.take() {
                    route.writing = true;
                    break (generation, Some(writer));
                }
                if !route.writing {
                    break (generation, None);
                }
                route = self
                    .writer_ready
                    .wait(route)
                    .unwrap_or_else(|e| e.into_inner());
            }
        };
        if let Some(mut writer) = writer {
            if protocol::write_message(&mut writer, &message).is_ok() {
                self.finish_write(generation, writer);
            } else {
                self.retire_failed_write(generation);
            }
        }
        true
    }
}

/// Hand this thin client process to the same launch mode targeting another
/// logical session. Unix replaces the process. Windows starts the successor
/// and immediately lets this process exit, so the old terminal-input thread is
/// never left reading alongside the new client. Local launches and `--remote`
/// retain their existing arguments and SSH options.
pub(super) fn switch_session_process(name: &str) -> Result<()> {
    crate::session::validate_name(name).map_err(anyhow::Error::msg)?;
    let raw: Vec<String> = std::env::args().collect();
    let args = switched_args(&raw, name);
    let exe = std::env::current_exe()?;
    let mut command = std::process::Command::new(exe);
    command.args(args).env_remove("LUVUS_SOCKET_PATH");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec().into())
    }
    #[cfg(not(unix))]
    {
        command.spawn()?;
        Ok(())
    }
}

fn switched_args(raw: &[String], name: &str) -> Vec<String> {
    let mut out = vec!["--session".to_string(), name.to_string()];
    let mut index = 1;
    while index < raw.len() {
        if raw[index] == "--session" {
            index = (index + 2).min(raw.len());
            continue;
        }
        if raw[index].starts_with("--session=") {
            index += 1;
            continue;
        }
        // Only replace an initial global selector. Later flags belong to the
        // command itself, for example `pane report --session <native-id>`.
        out.extend_from_slice(&raw[index..]);
        break;
    }
    out
}

pub(super) fn print_session_stopped(session: &str) {
    let context = crate::i18n::cli::Context::configured();
    let rows = [
        (context.text("status"), context.text("stopped")),
        (context.text("session"), session),
    ];
    crate::cli::print_status_card("Luvus session", &rows);
}

/// Automatic reconnection could not run. The server may already be back.
pub(super) fn print_reconnect_failed() {
    let context = crate::i18n::cli::Context::configured();
    eprintln!(
        "luvus: {}",
        context.text("Could not reconnect automatically. Run the same command again to reattach.")
    );
}

/// A remote server said it is restarting. Attaching again reaches the new one.
fn print_session_restarting(session: &str) {
    let context = crate::i18n::cli::Context::configured();
    let rows = [
        (context.text("status"), context.text("restarting")),
        (context.text("session"), session),
    ];
    crate::cli::print_status_card("Luvus session", &rows);
    println!(
        "{}",
        context.text("Run the same command again to reconnect.")
    );
}

/// How long a terminal waits for the replacement after the server said it is
/// restarting. Restoring a large session can take a while.
const ANNOUNCED_RESTART_WAIT: std::time::Duration = std::time::Duration::from_secs(60);
/// How long a terminal waits after its connection dropped without notice.
const UNANNOUNCED_LOSS_WAIT: std::time::Duration = std::time::Duration::from_secs(15);
const REATTACH_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// Runs after the TUI is torn down. Waits for a server to answer for this
/// session, then attaches to it. It never starts a server: if none comes back,
/// it reports the session as stopped.
pub(super) fn reattach_after_server_loss(announced: bool) -> Result<()> {
    let session = crate::session::display_name();
    let context = crate::i18n::cli::Context::configured();
    let (wait, notice) = if announced {
        (
            ANNOUNCED_RESTART_WAIT,
            "The server for session {session} is restarting. Reconnecting… (Ctrl+C to quit)",
        )
    } else {
        (
            UNANNOUNCED_LOSS_WAIT,
            "The server for session {session} went away. Reconnecting… (Ctrl+C to quit)",
        )
    };
    eprintln!(
        "luvus: {}",
        context.render(notice, &[("session", session.as_str())])
    );
    let answered = wait_for_server(wait, REATTACH_POLL, || {
        crate::server_version_with_timeout(std::time::Duration::from_secs(1)).is_ok()
    });
    if answered {
        return relaunch_attached();
    }
    print_session_stopped(&session);
    Ok(())
}

fn wait_for_server(
    wait: std::time::Duration,
    poll: std::time::Duration,
    mut answers: impl FnMut() -> bool,
) -> bool {
    let deadline = std::time::Instant::now() + wait;
    loop {
        let attempt = std::time::Instant::now();
        if answers() {
            return true;
        }
        if attempt >= deadline {
            return false;
        }
        thread::sleep(poll.saturating_sub(attempt.elapsed()));
    }
}

/// Replaces this client with a fresh one that attaches to the running server.
/// The fresh client does not repeat the original command: that could select a
/// pane by a number the restart gave to another pane, or start a server.
fn relaunch_attached() -> Result<()> {
    let mut command = std::process::Command::new(rerun_executable(std::env::current_exe()?));
    command.args(reattach_args(
        crate::session::active_name(),
        crate::session::explicit_session_requested(),
    ));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec().into())
    }
    #[cfg(not(unix))]
    {
        // The caller already stopped this process's console reader. Wait so
        // the calling shell does not read the console alongside the new one.
        let status = command.status()?;
        std::process::exit(status.code().unwrap_or(1));
    }
}

/// Arguments for the private attach-only route, keeping the selected session.
fn reattach_args(active: Option<String>, explicit_default: bool) -> Vec<String> {
    let mut args = Vec::with_capacity(3);
    if let Some(name) = active {
        args.extend(["--session".to_string(), name]);
    } else if explicit_default {
        // An explicit default must not fall back to an inherited pane socket.
        args.extend([
            "--session".to_string(),
            crate::session::DEFAULT_SESSION_NAME.to_string(),
        ]);
    }
    args.push(REATTACH_ROUTE.to_string());
    args
}

/// Private route that attaches to an existing server only. See `reattach`.
pub(crate) const REATTACH_ROUTE: &str = "__reattach";

/// After an upgrade replaced the binary, Linux reports the running one as
/// "<path> (deleted)". The new binary at the original path is the one to run.
fn rerun_executable(current: std::path::PathBuf) -> std::path::PathBuf {
    if current.exists() {
        return current;
    }
    match current
        .to_str()
        .and_then(|path| path.strip_suffix(" (deleted)"))
    {
        Some(original) => std::path::PathBuf::from(original),
        None => current,
    }
}

fn input_loop(
    route: InputRoute,
    pending: Vec<Event>,
    #[cfg(not(windows))] partial: crate::terminal::theme_probe::ColorAccumulator,
) {
    #[cfg(windows)]
    {
        crate::terminal::host_input::run_input_loop(pending, |event| route.send(event));
    }

    #[cfg(not(windows))]
    {
        let reports = route.clone();
        crate::terminal::theme_probe::set_host_report_handler(move |report| {
            let message = match report {
                crate::terminal::theme_probe::HostReport::Graphics(supported) => {
                    remember_graphics_supported(supported);
                    ClientMessage::HostGraphics { supported }
                }
            };
            reports.send_if_generation(reports.generation(), message);
        });
        crate::terminal::theme_probe::run_input_loop(
            pending,
            partial,
            |event| route.send(event),
            |colors| {
                let generation = route
                    .colors
                    .lock()
                    .ok()
                    .map(|mut cached| cached.store(Some(colors.clone())))
                    .unwrap_or(0);
                route.publish_terminal_colors(generation, Some(colors))
            },
        );
    }
}

fn handshake_terminal_colors(
    colors: &std::sync::Arc<std::sync::Mutex<HostColorCache>>,
) -> (u64, Option<crate::terminal::theme_probe::TerminalColors>) {
    colors
        .lock()
        .map(|colors| (colors.generation, colors.colors.clone()))
        .unwrap_or_default()
}

fn write_cached_terminal_colors<W: std::io::Write>(
    route: &InputRoute,
    writer: &mut W,
) -> std::io::Result<()> {
    let (generation, colors) = handshake_terminal_colors(&route.colors);
    protocol::write_message(writer, &ClientMessage::TerminalColors(colors))?;
    route.note_delivered_terminal_colors(generation);
    Ok(())
}

fn hello_message(cols: u16, rows: u16) -> ClientMessage {
    ClientMessage::Hello {
        version: protocol::PROTOCOL_VERSION,
        cols,
        rows,
    }
}

fn graphics_support_slot() -> &'static std::sync::Mutex<bool> {
    static SLOT: std::sync::OnceLock<std::sync::Mutex<bool>> = std::sync::OnceLock::new();
    SLOT.get_or_init(|| std::sync::Mutex::new(false))
}

pub(crate) fn remember_graphics_supported(supported: bool) {
    *graphics_support_slot()
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = supported;
}

pub(crate) fn graphics_supported() -> bool {
    *graphics_support_slot()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

fn cell_fallback_slot() -> &'static std::sync::Mutex<Option<(u16, u16)>> {
    static SLOT: std::sync::OnceLock<std::sync::Mutex<Option<(u16, u16)>>> =
        std::sync::OnceLock::new();
    SLOT.get_or_init(|| std::sync::Mutex::new(None))
}

pub(super) fn remember_cell_fallback(size: Option<(u16, u16)>) {
    *cell_fallback_slot()
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = size;
}

pub(crate) fn reported_ioctl_cells() -> Option<(u16, u16)> {
    let (width, height) = protocol::local_cell_pixels();
    (width > 0 && height > 0).then_some((width, height))
}

fn resolved_cell_pixels() -> (u16, u16) {
    if let Some(size) = reported_ioctl_cells() {
        return size;
    }
    cell_fallback_slot()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .unwrap_or((0, 0))
}

pub(super) fn cell_pixels_message() -> ClientMessage {
    let (cell_width_px, cell_height_px) = resolved_cell_pixels();
    ClientMessage::CellPixels {
        cell_width_px,
        cell_height_px,
    }
}

pub(super) fn resize_message(cols: u16, rows: u16) -> ClientMessage {
    let (cell_width_px, cell_height_px) = resolved_cell_pixels();
    ClientMessage::Resize {
        cols,
        rows,
        cell_width_px,
        cell_height_px,
    }
}

pub(super) fn event_message(event: Event) -> Option<ClientMessage> {
    event_message_with_image(event, crate::platform::clipboard_image)
}

fn event_message_with_image(
    event: Event,
    image: impl FnOnce() -> Option<Vec<u8>>,
) -> Option<ClientMessage> {
    match crate::terminal::host_key::normalize_platform_modifiers(event) {
        Event::Key(k) if crate::clipboard_image::is_image_paste_key(&k) => image()
            .map(ClientMessage::ClipboardImage)
            .or(Some(ClientMessage::Key(k))),
        Event::Key(k) => Some(ClientMessage::Key(k)),
        Event::Mouse(m) => Some(ClientMessage::Mouse(m)),
        Event::Resize(cols, rows) => {
            crate::logging::event(
                crate::logging::EventKind::ClientResize,
                &[
                    crate::logging::Field::Cols(u64::from(cols)),
                    crate::logging::Field::Rows(u64::from(rows)),
                ],
            );
            Some(resize_message(cols, rows))
        }
        Event::Paste(s) => Some(ClientMessage::Paste(s)),
        // Regained focus: the window may have moved or been repainted while we
        // were away, and luvus never saw it. Re-send the current size, which the
        // server treats as a forced full repaint, healing any stale cells.
        Event::FocusGained => crossterm::terminal::size()
            .ok()
            .map(|(cols, rows)| resize_message(cols, rows)),
        _ => None,
    }
}

/// The remote-side bridge (docs/18 RA-1): connect to the local server socket and
/// relay it byte-for-byte to/from this process's stdin/stdout, which `ssh` has
/// wired back to the `luvus --remote` client. The binary frame protocol flows
/// over the pipe unchanged.
pub fn remote_bridge(sock: &Path) -> Result<()> {
    let conn = transport::connect(sock).map_err(|_| anyhow!("cannot connect to luvus server"))?;
    // This is a dedicated stdio bridge process, never the server or a TUI.
    // Either EOF must end the process. Dropping only the input-side clone
    // leaves the output-side socket alive and can orphan the bridge forever
    // when a suspended endpoint produces no more frames.
    let (closed, receiver) = std::sync::mpsc::sync_channel(2);
    let input_closed = closed.clone();
    let mut writer = conn.clone();
    thread::Builder::new()
        .name("bridge-input".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            let result = copy_and_flush(&mut std::io::stdin(), &mut writer);
            let _ = input_closed.send(result);
        })?;
    thread::Builder::new()
        .name("bridge-output".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            let mut reader = conn;
            let result = copy_and_flush(&mut reader, &mut std::io::stdout());
            let _ = closed.send(result);
        })?;
    // Do not join the opposite direction: it may legitimately be blocked.
    // Returning from this process-only role lets process teardown reclaim it
    // on every platform without stopping the independent Luvus server.
    receiver
        .recv()
        .map_err(|_| anyhow!("bridge workers disconnected"))??;
    Ok(())
}

/// Copy a stream without adding user-space batching latency. `Read` may return
/// any protocol fragment, so flushing per read preserves byte transparency
/// while making every currently available chunk visible to the next hop.
fn copy_and_flush<R: Read, W: Write>(reader: &mut R, writer: &mut W) -> std::io::Result<u64> {
    let mut buf = [0u8; 16 * 1024];
    let mut copied = 0u64;

    loop {
        let read = match reader.read(&mut buf) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if read == 0 {
            writer.flush()?;
            return Ok(copied);
        }
        writer.write_all(&buf[..read])?;
        writer.flush()?;
        copied += read as u64;
    }
}

/// Begin/end a DEC 2026 synchronized update so a frame paints atomically (no
/// tearing). Terminals without it ignore the sequence.
pub(super) fn sync_begin() {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(b"\x1b[?2026h");
    let _ = out.flush();
}
pub(super) fn sync_end() {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(b"\x1b[?2026l");
    let _ = out.flush();
}

/// Build one ratatui `Cell` from wire fields (control chars → space; 256-color
/// downsampling on non-truecolor terminals).
pub(super) fn make_cell(sym: &str, fg: u32, bg: u32, mods: u16, truecolor: bool) -> Cell {
    let adjust = |c| if truecolor { c } else { protocol::to_256(c) };
    // ratatui panics on control chars in a symbol; the server filters, but never
    // trust the wire. (Empty symbols are wide-char continuations and are already
    // skipped by `frame_cells`/`diff_cells`, so they never reach here.)
    let s = if sym.chars().any(|c| c.is_control()) {
        " "
    } else {
        sym
    };
    let mut cell = Cell::default();
    cell.set_symbol(s); // copies into the cell (no borrow), unlike `Cell::new`
    cell.set_fg(adjust(protocol::unpack(fg)));
    cell.set_bg(adjust(protocol::unpack(bg)));
    cell.modifier = protocol::unpack_mods(mods);
    cell
}

/// Every cell of a full frame as `(x, y, Cell)`.
pub(super) fn frame_cells(frame: &FrameData, truecolor: bool) -> Vec<(u16, u16, Cell)> {
    frame
        .cells
        .iter()
        .enumerate()
        // An empty symbol is a wide-char continuation (the cell right of a
        // double-width glyph — the renderer marks it so). It must NOT be drawn:
        // the glyph already covers that column, and blitting a space there would
        // overwrite the glyph's right half and shift the row. Skipping it also
        // makes the next real cell non-contiguous, so crossterm re-anchors with a
        // MoveTo — keeping the whole row aligned.
        .filter(|(_, c)| !c.symbol.is_empty())
        .map(|(i, c)| {
            let i = i as u16;
            (
                i % frame.width,
                i / frame.width,
                make_cell(&c.symbol, c.fg, c.bg, c.mods, truecolor),
            )
        })
        .collect()
}

/// Only the changed cells of a diff as `(x, y, Cell)` — the whole point: O(changed).
pub(super) fn diff_cells(diff: &FrameDiff, truecolor: bool) -> Vec<(u16, u16, Cell)> {
    let w = diff.width as u32;
    let mut cells = Vec::new();
    for run in &diff.runs {
        for (k, sym) in run.symbols.iter().enumerate() {
            if sym.is_empty() {
                continue; // wide-char continuation — see `frame_cells`
            }
            let i = run.start + k as u32;
            cells.push((
                (i % w) as u16,
                (i / w) as u16,
                make_cell(sym, run.fg, run.bg, run.mods, truecolor),
            ));
        }
    }
    cells
}

fn valid_host_hyperlink(uri: &str, allow_local_files: bool) -> bool {
    uri.len() <= 4_096
        && !uri.is_empty()
        && !uri.chars().any(char::is_control)
        && ((allow_local_files && crate::links::file_uri_path(uri).is_some())
            || crate::platform::is_openable_url(uri))
}

/// Whether file URIs from a server on this machine also name files on the
/// machine that owns the outer terminal. A local socket proves where the client
/// process runs, not where its terminal emulator runs, so only direct terminal
/// ownership evidence opts in. SSH and tmux remain unknown and fail closed.
pub(super) fn host_terminal_shares_local_filesystem() -> bool {
    host_terminal_shares_local_filesystem_with(|key| std::env::var_os(key))
}

fn host_terminal_shares_local_filesystem_with(
    mut read_env: impl FnMut(&str) -> Option<std::ffi::OsString>,
) -> bool {
    let has_value =
        |value: Option<std::ffi::OsString>| value.is_some_and(|value| !value.is_empty());
    // Windows Terminal is local, but it claims a `Ctrl`+click on any hyperlink
    // under the pointer instead of forwarding it (microsoft/terminal#9396), and
    // it does not open these `file://` targets either: a projected path turns
    // the gesture into a silent no-op. Leave the click to luvus.
    if [
        "SSH_CONNECTION",
        "SSH_CLIENT",
        "SSH_TTY",
        "TMUX",
        "WT_SESSION",
    ]
    .into_iter()
    .any(|key| has_value(read_env(key)))
    {
        return false;
    }

    // These variables are created by the terminal emulator for a direct local
    // child. Generic TERM/COLORTERM values are deliberately insufficient: SSH
    // transports them too, and their absence must remain unknown rather than
    // silently opting into a host-handled file URI.
    [
        "TERM_PROGRAM",
        "KITTY_WINDOW_ID",
        "VTE_VERSION",
        "KONSOLE_VERSION",
    ]
    .into_iter()
    .any(|key| has_value(read_env(key)))
}

fn write_osc8<W: Write>(
    writer: &mut W,
    uri: Option<&str>,
    allow_local_files: bool,
) -> std::io::Result<()> {
    writer.write_all(b"\x1b]8;;")?;
    if let Some(uri) = uri.filter(|uri| valid_host_hyperlink(uri, allow_local_files)) {
        writer.write_all(uri.as_bytes())?;
    }
    writer.write_all(b"\x1b\\")
}

/// Overlay sparse OSC 8 runs after the ordinary cell blit and before the final
/// cursor placement. The server sends a full frame whenever this projection
/// changes, so clearing that frame also clears links which disappeared without
/// changing their visible label. This must not show the cursor: the following
/// CUP is the position where a new bar may appear.
pub(super) fn write_hyperlink_runs<B>(
    backend: &mut B,
    frame: &FrameData,
    truecolor: bool,
    allow_local_file_links: bool,
) -> std::io::Result<()>
where
    B: Backend<Error = std::io::Error> + Write,
{
    if frame.width == 0 || frame.hyperlinks.is_empty() {
        return Ok(());
    }
    let size = backend.size()?;
    for run in &frame.hyperlinks {
        write_osc8(backend, Some(&run.uri), allow_local_file_links)?;
        let cells = (run.start..run.end)
            .filter_map(|index| {
                let cell = frame.cells.get(index as usize)?;
                if cell.symbol.is_empty() {
                    return None;
                }
                let x = (index % u32::from(frame.width)) as u16;
                let y = (index / u32::from(frame.width)) as u16;
                (x < size.width && y < size.height).then(|| {
                    (
                        x,
                        y,
                        make_cell(&cell.symbol, cell.fg, cell.bg, cell.mods, truecolor),
                    )
                })
            })
            .collect::<Vec<_>>();
        let draw_result = backend.draw(cells.iter().map(|(x, y, cell)| (*x, *y, cell)));
        let close_result = write_osc8(backend, None, allow_local_file_links);
        draw_result?;
        close_result?;
    }
    Ok(())
}

/// Visible in-bounds pane cell. Does not remap a compact/mobile row-0/1 caret
/// onto the status line, and does not invent a prompt row.
fn ime_position(cursor: Option<(u16, u16)>, tw: u16, th: u16) -> Option<(u16, u16)> {
    cursor.filter(|(x, y)| *x < tw && *y < th)
}

/// Styles actually written to the host during this client session.
#[derive(Default)]
pub(crate) struct AppliedHostCursor {
    last: Option<protocol::HostCursorStyle>,
    /// A DECSCUSR other than CSI 0 q was written.
    shape_changed: bool,
    /// OSC 12 was written. OSC 112 on exit is not sent unless this is set.
    color_changed: bool,
}

pub(crate) fn write_host_graphics(
    out: &mut impl std::io::Write,
    graphics: &[u8],
) -> std::io::Result<()> {
    if graphics.is_empty() {
        return Ok(());
    }
    out.write_all(graphics)
}

pub(crate) fn apply_host_cursor(
    out: &mut impl std::io::Write,
    style: protocol::HostCursorStyle,
    session: &mut AppliedHostCursor,
) -> std::io::Result<()> {
    if session.last == Some(style) {
        return Ok(());
    }
    let previous = session.last.replace(style);
    // CSI 0 q restores the host terminal default. It is not a steady block:
    // the parser treats 0 as "use the configured cursor" and 2 as the explicit
    // steady block. Beam and underline stay explicit so the bar can breathe.
    let shape = if !style.explicit {
        "\u{1b}[0 q"
    } else {
        match (style.shape, style.blinking) {
            (1, true) => "\u{1b}[3 q",
            (1, false) => "\u{1b}[4 q",
            (2, true) => "\u{1b}[5 q",
            (2, false) => "\u{1b}[6 q",
            (_, true) => "\u{1b}[1 q",
            (_, false) => "\u{1b}[2 q",
        }
    };
    write!(out, "{shape}")?;
    if shape != "\u{1b}[0 q" {
        session.shape_changed = true;
    }
    match style.color {
        Some(color) => {
            write!(out, "\u{1b}]12;#{:06x}\u{1b}\\", color & 0x00ff_ffff)?;
            session.color_changed = true;
        }
        None if previous.is_some_and(|previous| previous.color.is_some()) => {
            write!(out, "\u{1b}]112\u{1b}\\")?;
        }
        None => {}
    }
    Ok(())
}

/// Give the host terminal its own cursor back before leaving the alternate screen.
pub(super) fn restore_applied_host_cursor(
    out: &mut impl std::io::Write,
    session: &AppliedHostCursor,
) -> std::io::Result<()> {
    if session.shape_changed {
        write!(out, "\u{1b}[0 q")?;
    }
    if session.color_changed {
        write!(out, "\u{1b}]112\u{1b}\\")?;
    }
    if session.shape_changed || session.color_changed {
        out.flush()?;
    }
    Ok(())
}

fn restore_host_cursor<B: Backend>(
    backend: &mut B,
    width: u16,
    height: u16,
    cursor: Option<(u16, u16)>,
    cursor_visible: bool,
    last_cursor: &mut Option<(u16, u16)>,
) -> std::result::Result<(), B::Error> {
    match ime_position(cursor, width, height) {
        Some((x, y)) => {
            *last_cursor = Some((x, y));
            backend.set_cursor_position(Position::new(x, y))?;
            if cursor_visible {
                backend.show_cursor()
            } else {
                backend.hide_cursor()
            }
        }
        None => {
            if let Some((x, y)) = *last_cursor {
                if x < width && y < height {
                    backend.set_cursor_position(Position::new(x, y))?;
                }
            }
            backend.hide_cursor()
        }
    }
}

/// Write `cells` straight to the terminal via the backend (no full re-blit / no
/// ratatui double-buffer), position the cursor, and flush. `clear` first wipes the
/// screen (full frame / resync); diffs paint over what's already there.
///
/// Hide, write cells, CUP to the pane PTY (hidden still parks), then show/hide.
/// `backend.draw` walks the hardware cursor onto the last cell (e.g. a
/// `working` spinner); IME must not observe that cell.
///
/// Cursor shape is not applied here. [`paint_host_frame`] writes it after the
/// final CUP and before the cursor is shown.
pub(super) fn paint<B>(
    terminal: &mut Terminal<B>,
    cells: &[(u16, u16, Cell)],
    cursor: Option<(u16, u16)>,
    cursor_visible: bool,
    clear: bool,
    last_cursor: &mut Option<(u16, u16)>,
) -> Result<()>
where
    B: Backend,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    // Clamp to the terminal size so a resize race can't index out of bounds.
    let size = terminal.size()?;
    let (tw, th) = (size.width, size.height);
    let backend = terminal.backend_mut();
    backend.hide_cursor()?;
    if clear {
        backend.clear()?;
    }
    backend.draw(
        cells
            .iter()
            .filter(|(x, y, _)| *x < tw && *y < th)
            .map(|(x, y, c)| (*x, *y, c)),
    )?;
    restore_host_cursor(backend, tw, th, cursor, cursor_visible, last_cursor)?;
    backend.flush()?;
    Ok(())
}

/// Hide, draw cells, run `overlay` while the cursor stays hidden, CUP to the
/// final cell, then write DECSCUSR / OSC 12 only if that cursor will be shown.
/// A hidden caret only parks its position, so a new bar cannot cover a cell
/// from the previous frame.
#[allow(clippy::too_many_arguments)]
pub(super) fn paint_host_frame<B, F>(
    terminal: &mut Terminal<B>,
    cells: &[(u16, u16, Cell)],
    cursor: Option<(u16, u16)>,
    cursor_visible: bool,
    clear: bool,
    last_cursor: &mut Option<(u16, u16)>,
    style: protocol::HostCursorStyle,
    host_cursor: &mut AppliedHostCursor,
    overlay: F,
) -> Result<()>
where
    B: Backend<Error = std::io::Error> + Write,
    F: FnOnce(&mut B) -> std::io::Result<()>,
{
    let size = terminal.size()?;
    let (tw, th) = (size.width, size.height);
    let backend = terminal.backend_mut();
    backend.hide_cursor()?;
    if clear {
        backend.clear()?;
    }
    backend.draw(
        cells
            .iter()
            .filter(|(x, y, _)| *x < tw && *y < th)
            .map(|(x, y, c)| (*x, *y, c)),
    )?;
    overlay(backend)?;
    match ime_position(cursor, tw, th) {
        Some((x, y)) => {
            *last_cursor = Some((x, y));
            backend.set_cursor_position(Position::new(x, y))?;
            if cursor_visible {
                apply_host_cursor(backend, style, host_cursor)?;
                backend.show_cursor()?;
            } else {
                backend.hide_cursor()?;
            }
        }
        None => {
            if let Some((x, y)) = *last_cursor {
                if x < tw && y < th {
                    backend.set_cursor_position(Position::new(x, y))?;
                }
            }
            backend.hide_cursor()?;
        }
    }
    Backend::flush(backend)?;
    Ok(())
}

#[cfg(test)]
mod host_cursor_style {
    fn cursor_style_bytes(style: crate::ipc::protocol::HostCursorStyle) -> Vec<u8> {
        let mut out = Vec::new();
        let mut session = super::AppliedHostCursor::default();
        super::apply_host_cursor(&mut out, style, &mut session).unwrap();
        out
    }

    #[test]
    fn blinking_bar_uses_decscusr_and_osc12() {
        let bytes = cursor_style_bytes(crate::ipc::protocol::HostCursorStyle {
            shape: 2,
            blinking: true,
            color: Some(0x00ff_ffff),
            explicit: true,
        });
        assert_eq!(bytes, b"\x1b[5 q\x1b]12;#ffffff\x1b\\");
    }

    #[test]
    fn unset_style_is_decscusr_0_and_explicit_block_is_decscusr_2() {
        let unset = cursor_style_bytes(crate::ipc::protocol::HostCursorStyle::default());
        assert_eq!(unset, b"\x1b[0 q");
        let steady = cursor_style_bytes(crate::ipc::protocol::HostCursorStyle {
            explicit: true,
            ..crate::ipc::protocol::HostCursorStyle::default()
        });
        assert_eq!(steady, b"\x1b[2 q");
    }

    #[test]
    fn exit_restores_shape_only_after_a_change_and_color_only_after_osc12() {
        let mut session = super::AppliedHostCursor::default();
        let mut out = Vec::new();
        super::restore_applied_host_cursor(&mut out, &session).unwrap();
        assert!(out.is_empty());

        super::apply_host_cursor(
            &mut out,
            crate::ipc::protocol::HostCursorStyle::default(),
            &mut session,
        )
        .unwrap();
        out.clear();
        super::restore_applied_host_cursor(&mut out, &session).unwrap();
        assert!(out.is_empty());

        let mut session = super::AppliedHostCursor::default();
        super::apply_host_cursor(
            &mut Vec::new(),
            crate::ipc::protocol::HostCursorStyle {
                shape: 2,
                blinking: true,
                color: None,
                explicit: true,
            },
            &mut session,
        )
        .unwrap();
        super::restore_applied_host_cursor(&mut out, &session).unwrap();
        assert_eq!(out, b"\x1b[0 q");

        out.clear();
        let mut session = super::AppliedHostCursor::default();
        super::apply_host_cursor(
            &mut Vec::new(),
            crate::ipc::protocol::HostCursorStyle {
                color: Some(0x00ff_ffff),
                ..crate::ipc::protocol::HostCursorStyle::default()
            },
            &mut session,
        )
        .unwrap();
        super::restore_applied_host_cursor(&mut out, &session).unwrap();
        assert_eq!(out, b"\x1b]112\x1b\\");
    }

    #[test]
    fn cursor_style_follows_the_final_cup_and_precedes_show() {
        use std::io::{self, Write};

        use ratatui::backend::Backend;
        use ratatui::buffer::Cell;
        use ratatui::layout::{Position, Rect, Size};
        use ratatui::{Terminal, TerminalOptions, Viewport};

        struct OrderBackend {
            bytes: Vec<u8>,
            width: u16,
            height: u16,
            cursor: Position,
            visible: bool,
        }

        impl Write for OrderBackend {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.bytes.extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        impl Backend for OrderBackend {
            type Error = io::Error;

            fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
            where
                I: Iterator<Item = (u16, u16, &'a Cell)>,
            {
                for (x, y, cell) in content {
                    write!(self, "\x1b[{};{}H{}", y + 1, x + 1, cell.symbol())?;
                    self.cursor = Position::new(x, y);
                }
                Ok(())
            }

            fn hide_cursor(&mut self) -> io::Result<()> {
                self.bytes.extend_from_slice(b"\x1b[?25l");
                self.visible = false;
                Ok(())
            }

            fn show_cursor(&mut self) -> io::Result<()> {
                self.bytes.extend_from_slice(b"\x1b[?25h");
                self.visible = true;
                Ok(())
            }

            fn get_cursor_position(&mut self) -> io::Result<Position> {
                Ok(self.cursor)
            }

            fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
                let position = position.into();
                self.cursor = position;
                write!(self, "\x1b[{};{}H", position.y + 1, position.x + 1)
            }

            fn clear(&mut self) -> io::Result<()> {
                self.bytes.extend_from_slice(b"\x1b[2J");
                Ok(())
            }

            fn clear_region(&mut self, _: ratatui::backend::ClearType) -> io::Result<()> {
                Ok(())
            }

            fn size(&self) -> io::Result<Size> {
                Ok(Size {
                    width: self.width,
                    height: self.height,
                })
            }

            fn window_size(&mut self) -> io::Result<ratatui::backend::WindowSize> {
                Ok(ratatui::backend::WindowSize {
                    columns_rows: Size {
                        width: self.width,
                        height: self.height,
                    },
                    pixels: Size {
                        width: 0,
                        height: 0,
                    },
                })
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let style = crate::ipc::protocol::HostCursorStyle {
            shape: 2,
            blinking: true,
            color: Some(0x00ff_ffff),
            explicit: true,
        };
        let mut cell = Cell::default();
        cell.set_symbol("Z");
        let cells = [(1, 0, cell)];
        let backend = OrderBackend {
            bytes: Vec::new(),
            width: 8,
            height: 4,
            cursor: Position::ORIGIN,
            visible: true,
        };
        let mut terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 8, 4)),
            },
        )
        .unwrap();
        let mut last_cursor = None;
        let mut last_style = super::AppliedHostCursor::default();
        super::paint_host_frame(
            &mut terminal,
            &cells,
            Some((3, 1)),
            false,
            false,
            &mut last_cursor,
            style,
            &mut last_style,
            |backend| {
                backend.set_cursor_position(Position::new(0, 0))?;
                Ok(())
            },
        )
        .unwrap();
        let hidden = terminal.backend_mut().bytes.clone();
        let hidden = String::from_utf8(hidden).unwrap();
        assert!(hidden.contains("\u{1b}[2;4H"), "{hidden:?}");
        assert!(!hidden.contains("\u{1b}[5 q"), "{hidden:?}");
        assert!(!hidden.contains("\u{1b}[?25h"), "{hidden:?}");
        assert!(last_style.last.is_none());
        assert!(!last_style.shape_changed);
        assert!(!last_style.color_changed);

        terminal.backend_mut().bytes.clear();
        super::paint_host_frame(
            &mut terminal,
            &cells,
            Some((3, 1)),
            true,
            false,
            &mut last_cursor,
            style,
            &mut last_style,
            |backend| {
                backend.set_cursor_position(Position::new(0, 0))?;
                Ok(())
            },
        )
        .unwrap();
        let shown = String::from_utf8(terminal.backend_mut().bytes.clone()).unwrap();
        let cup = shown.rfind("\u{1b}[2;4H").expect(&shown);
        let style_at = shown
            .find("\u{1b}[5 q\u{1b}]12;#ffffff\u{1b}\\")
            .expect(&shown);
        let show_at = shown.find("\u{1b}[?25h").expect(&shown);
        assert!(cup < style_at, "{shown:?}");
        assert!(style_at < show_at, "{shown:?}");
        assert!(!shown[..cup].contains("\u{1b}[5 q"), "{shown:?}");
    }
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn clipboard_receipt_waits_for_busy_input_writer() {
        use super::{ClientMessage, InputRoute};
        use std::io::Write;
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let route = InputRoute::default();
        let capture = Capture::default();
        route.replace(Some(Box::new(capture.clone())));
        let generation = route.generation();
        let writer = route.writer.lock().unwrap().active.take().unwrap();
        route.send_if_generation(
            generation,
            ClientMessage::ClipboardSucceeded { receipt: 42 },
        );
        assert!(capture.0.lock().unwrap().is_empty());
        route.finish_write(generation, writer);
        let bytes = capture.0.lock().unwrap().clone();
        assert!(matches!(
            crate::ipc::protocol::read_message(&mut std::io::Cursor::new(bytes)).unwrap(),
            ClientMessage::ClipboardSucceeded { receipt: 42 }
        ));
    }

    #[test]
    fn clipboard_completion_wakes_idle_and_partial_frame_reads() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        use std::sync::mpsc;
        use std::time::Duration;

        for prefix in [0, 2, 5] {
            let (source, mut server) = UnixStream::pair().unwrap();
            let (completion, wake) = crate::clipboard::Completion::channel().unwrap();
            let mut frame = Vec::new();
            crate::ipc::protocol::write_message(
                &mut frame,
                &super::ServerMessage::Notify("server message".into()),
            )
            .unwrap();
            server.write_all(&frame[..prefix]).unwrap();
            let (notified, received) = mpsc::channel();
            let retained = completion.clone();
            let reader_thread = std::thread::spawn(move || {
                let mut reader = super::CompletionReader {
                    source: Box::new(source),
                    wake,
                    completion,
                    notify: move |message: &str| {
                        notified.send(message.to_owned()).unwrap();
                    },
                };
                let message =
                    crate::ipc::protocol::read_message::<_, super::ServerMessage>(&mut reader)
                        .unwrap();
                assert!(
                    matches!(message, super::ServerMessage::Notify(text) if text == "server message")
                );
                assert_eq!(reader.read(&mut []).unwrap(), 0);
            });
            retained.publish("clipboard failed");
            let notification = received.recv_timeout(Duration::from_secs(3));
            // Always unblock the reader even when the wakeup assertion fails.
            server.write_all(&frame[prefix..]).unwrap();
            reader_thread.join().unwrap();
            assert_eq!(notification.unwrap(), "clipboard failed");
            retained.publish("stale attachment");
            assert_eq!(retained.take(), None);
        }
    }

    use super::{
        copy_and_flush, is_handshake_io_error, read_handshake_message, read_welcome_message,
        write_handshake_message,
    };
    use crate::ipc::protocol::{ClientMessage, PROTOCOL_VERSION};
    use std::cell::RefCell;
    use std::io::{Cursor, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::rc::Rc;
    use std::thread;

    #[test]
    fn empty_remote_stream_is_classified_as_a_handshake_failure() {
        let error = match read_handshake_message(&mut Cursor::new(Vec::<u8>::new())) {
            Err(error) => error,
            Ok(_) => panic!("an empty stream must not complete the handshake"),
        };
        assert!(is_handshake_io_error(&error));
        assert_eq!(
            error.to_string(),
            "connection failed before the Luvus handshake: failed to fill whole buffer"
        );
    }

    #[test]
    fn welcome_reader_accepts_frozen_and_v0141_wire_positions() {
        #[derive(serde::Serialize)]
        enum FrozenServerMessage {
            Welcome { version: u32, error: Option<String> },
        }
        #[derive(serde::Serialize)]
        enum V0141ServerMessage {
            ShellSidebars,
            Welcome { version: u32, error: Option<String> },
        }

        let mut frozen = Vec::new();
        crate::ipc::protocol::write_message(
            &mut frozen,
            &FrozenServerMessage::Welcome {
                version: 5,
                error: Some("protocol version mismatch".into()),
            },
        )
        .unwrap();
        assert_eq!(
            read_welcome_message(&mut &frozen[..]).unwrap(),
            (5, Some("protocol version mismatch".into()))
        );

        let mut v0141 = Vec::new();
        crate::ipc::protocol::write_message(
            &mut v0141,
            &V0141ServerMessage::Welcome {
                version: 17,
                error: Some("protocol version mismatch".into()),
            },
        )
        .unwrap();
        assert_eq!(
            read_welcome_message(&mut &v0141[..]).unwrap(),
            (17, Some("protocol version mismatch".into()))
        );

        let _ = V0141ServerMessage::ShellSidebars;
    }

    #[test]
    fn closed_remote_input_is_classified_as_a_handshake_failure() {
        struct ClosedWriter;
        impl Write for ClosedWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "remote command exited",
                ))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let error = write_handshake_message(
            &mut ClosedWriter,
            &ClientMessage::Hello {
                version: PROTOCOL_VERSION,
                cols: 80,
                rows: 24,
            },
        )
        .unwrap_err();
        assert!(is_handshake_io_error(&error));
        assert_eq!(
            error.to_string(),
            "connection failed before the Luvus handshake: remote command exited"
        );
    }

    #[test]
    fn rgb_color_depth_is_consistent_for_full_and_diff_frames() {
        use super::{diff_cells, frame_cells};
        use crate::ipc::protocol::{self, pack, CellData, DiffRun, FrameData, FrameDiff};
        use ratatui::style::Color;

        let (fg, bg) = (Color::Rgb(17, 34, 51), Color::Rgb(68, 85, 102));
        let frame = FrameData {
            width: 1,
            height: 1,
            cells: vec![CellData {
                symbol: "x".into(),
                fg: pack(fg),
                bg: pack(bg),
                mods: 0,
            }],
            hyperlinks: Vec::new(),
            cursor: None,
            cursor_visible: false,
            cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        let diff = FrameDiff {
            width: 1,
            height: 1,
            runs: vec![DiffRun {
                start: 0,
                fg: pack(fg),
                bg: pack(bg),
                mods: 0,
                symbols: vec!["x".into()],
            }],
            cursor: None,
            cursor_visible: false,
            cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        for truecolor in [true, false] {
            let full = frame_cells(&frame, truecolor);
            let changed = diff_cells(&diff, truecolor);
            let expected = if truecolor {
                (fg, bg)
            } else {
                (protocol::to_256(fg), protocol::to_256(bg))
            };
            assert_eq!((full[0].2.fg, full[0].2.bg), expected);
            assert_eq!((changed[0].2.fg, changed[0].2.bg), expected);
        }
    }

    /// The blit skips wide-char continuation cells (empty symbol) instead of
    /// drawing a space into the glyph's right half — the emoji-glitch fix. The
    /// real char after the emoji stays at its column.
    #[test]
    fn blit_skips_wide_char_continuation() {
        use crate::ipc::protocol::{pack, CellData, FrameData};
        use ratatui::style::Color;
        let c = |symbol: &str| CellData {
            symbol: symbol.to_string(),
            fg: pack(Color::Reset),
            bg: pack(Color::Reset),
            mods: 0,
        };
        // Row: [🔴][continuation ""][A][B]
        let frame = FrameData {
            width: 4,
            height: 1,
            cells: vec![c("\u{1F534}"), c(""), c("A"), c("B")],
            hyperlinks: Vec::new(),
            cursor: None,
            cursor_visible: false,
            cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        let cells = super::frame_cells(&frame, true);
        let syms: Vec<(u16, String)> = cells
            .iter()
            .map(|(x, _, cell)| (*x, cell.symbol().to_string()))
            .collect();
        // The continuation cell (x=1) is absent; the emoji, A, B keep their x.
        assert!(
            !syms.iter().any(|(x, _)| *x == 1),
            "continuation cell skipped"
        );
        assert!(syms.contains(&(0, "\u{1F534}".to_string())), "emoji at x=0");
        assert!(syms.contains(&(2, "A".to_string())), "A stays at x=2");
        assert!(syms.contains(&(3, "B".to_string())), "B stays at x=3");
    }

    #[test]
    fn streaming_copy_handles_bidirectional_bridge_traffic() {
        // `client_side` simulates the local server socket the bridge connects to;
        // `server_side` is the (fake) server on the other end.
        let (client_side, mut server_side) = UnixStream::pair().unwrap();
        let srv = thread::spawn(move || {
            let mut got = [0u8; 5];
            server_side.read_exact(&mut got).unwrap(); // the forwarded input
            server_side.write_all(b"world").unwrap(); // the reply
            got // drop server_side after → client read EOFs, relay returns
        });

        let mut reader = client_side.try_clone().unwrap();
        let mut output: Vec<u8> = Vec::new();
        let input = thread::spawn(move || {
            copy_and_flush(&mut Cursor::new(b"hello".to_vec()), &mut { client_side }).unwrap();
        });
        copy_and_flush(&mut reader, &mut output).unwrap();
        input.join().unwrap();

        assert_eq!(&srv.join().unwrap(), b"hello", "input forwarded to server");
        assert_eq!(output, b"world", "server reply forwarded to output");
    }

    #[test]
    fn streaming_copy_flushes_each_chunk_and_retries_interrupts() {
        #[derive(Default)]
        struct WriterState {
            pending: Vec<u8>,
            visible: Vec<u8>,
            flushes: usize,
        }

        struct BufferedWriter(Rc<RefCell<WriterState>>);

        impl Write for BufferedWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.borrow_mut().pending.extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                let mut state = self.0.borrow_mut();
                let pending = std::mem::take(&mut state.pending);
                state.visible.extend_from_slice(&pending);
                state.flushes += 1;
                Ok(())
            }
        }

        struct ControlledReader {
            step: u8,
            writer: Rc<RefCell<WriterState>>,
        }

        impl Read for ControlledReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let chunk = match self.step {
                    0 => b"interactive ".as_slice(),
                    1 => {
                        let state = self.writer.borrow();
                        assert_eq!(state.visible, b"interactive ");
                        assert_eq!(state.flushes, 1, "first chunk flushed before next read");
                        self.step += 1;
                        return Err(std::io::ErrorKind::Interrupted.into());
                    }
                    2 => b"frame".as_slice(),
                    3 => {
                        let state = self.writer.borrow();
                        assert_eq!(state.visible, b"interactive frame");
                        assert_eq!(state.flushes, 2, "second chunk flushed before EOF");
                        self.step += 1;
                        return Ok(0);
                    }
                    _ => return Ok(0),
                };
                buf[..chunk.len()].copy_from_slice(chunk);
                self.step += 1;
                Ok(chunk.len())
            }
        }

        let state = Rc::new(RefCell::new(WriterState::default()));
        let mut reader = ControlledReader {
            step: 0,
            writer: Rc::clone(&state),
        };
        let mut writer = BufferedWriter(Rc::clone(&state));
        let copied = copy_and_flush(&mut reader, &mut writer).unwrap();

        assert_eq!(copied, 17);
        let state = state.borrow();
        assert_eq!(state.visible, b"interactive frame");
        assert!(state.pending.is_empty());
        assert_eq!(state.flushes, 3, "two chunk flushes plus the EOF flush");
    }

    /// A real scratch server must negotiate a client-owned terminal palette and
    /// return a frame. The byte-transparent bridge is covered separately by
    /// `relay_pumps_both_directions`.
    /// This remains Unix-only because the surrounding relay tests use
    /// `UnixStream`. A filtered copy of the current test executable runs the
    /// real server, so this works in a clean target directory without requiring
    /// a separate `cargo build` first.
    #[test]
    fn real_server_accepts_a_terminal_palette() {
        use crate::ipc::protocol::{self, ClientMessage, ServerMessage, PROTOCOL_VERSION};
        use std::process::{Command, Stdio};

        let bin = std::env::current_exe().unwrap();
        let home = std::env::temp_dir().join(format!("luvus-remote-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let config = crate::config::Config {
            theme: "terminal".into(),
            shell: "/bin/sh".into(),
            ..Default::default()
        };
        std::fs::write(
            home.join("config.json"),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();

        // Keep startup diagnostics out of pipes, which can fill and block the
        // child. Only a bounded excerpt is read if startup fails.
        let diagnostics = std::fs::File::create(home.join("startup.log")).unwrap();
        // A real server on a scratch home.
        let server = Command::new(&bin)
            .args([
                "--exact",
                "ipc::client::tests::terminal_palette_server_helper",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("LUVUS_TEST_PALETTE_SERVER", "1")
            .env("LUVUS_HOME", &home)
            // An agent pane inherits the live session's socket. The scratch
            // server and its cleanup must never escape this test home.
            .env_remove("LUVUS_SOCKET_PATH")
            .env_remove("LUVUS_SESSION")
            .env_remove("LUVUS_PANE_ID")
            .env_remove("LUVUS_TASK_ID")
            .stdin(Stdio::null())
            .stdout(diagnostics.try_clone().unwrap())
            .stderr(diagnostics)
            .spawn()
            .unwrap();
        struct ScratchServer {
            child: std::process::Child,
            home: std::path::PathBuf,
        }
        impl Drop for ScratchServer {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
                let _ = std::fs::remove_dir_all(&self.home);
            }
        }
        let mut server = ScratchServer {
            child: server,
            home: home.clone(),
        };
        let sock = home.join("luvus-client.sock");
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            if server.child.try_wait().unwrap().is_some() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(100));
        }
        if !sock.exists() {
            let mut diagnostics = String::new();
            std::io::Read::take(std::fs::File::open(home.join("startup.log")).unwrap(), 8192)
                .read_to_string(&mut diagnostics)
                .unwrap();
            panic!("server never created its client socket: {diagnostics}");
        }

        let conn = crate::ipc::transport::connect(&sock).unwrap();
        assert_eq!(
            conn.set_timeouts(std::time::Duration::from_secs(5))
                .unwrap(),
            crate::ipc::transport::TimeoutMode::Kernel,
            "Unix lifecycle tests require bounded blocking reads and writes"
        );
        let mut writer = conn.clone();
        let mut reader = std::io::BufReader::new(conn);

        // Drive the same handshake used by local and SSH-relayed clients.
        protocol::write_message(
            &mut writer,
            &ClientMessage::Hello {
                version: PROTOCOL_VERSION,
                cols: 80,
                rows: 24,
            },
        )
        .unwrap();
        writer.flush().unwrap();

        // Welcome is backward-decodable, then the server explicitly requests
        // the palette from the terminal displaying this remote client.
        match protocol::read_message::<_, ServerMessage>(&mut reader).unwrap() {
            ServerMessage::Welcome { version, error } => {
                assert_eq!(version, PROTOCOL_VERSION);
                assert!(error.is_none(), "handshake error: {error:?}");
            }
            other => panic!(
                "expected Welcome, got a different message: {:?}",
                std::mem::discriminant(&other)
            ),
        }
        match protocol::read_message::<_, ServerMessage>(&mut reader).unwrap() {
            ServerMessage::Ready {
                probe_terminal: true,
                ..
            } => {}
            _ => panic!("terminal theme should request the client palette"),
        }
        let colors = crate::terminal::theme_probe::TerminalColors {
            fg: [238, 238, 238],
            bg: [20, 20, 20],
            palette: crate::terminal::theme_probe::default_ansi_palette(
                [238, 238, 238],
                [20, 20, 20],
            ),
            palette_mask: u16::MAX,
        };
        protocol::write_message(&mut writer, &ClientMessage::TerminalColors(Some(colors))).unwrap();
        writer.flush().unwrap();

        let mut got_frame = false;
        for _ in 0..8 {
            match protocol::read_message::<_, ServerMessage>(&mut reader) {
                Ok(ServerMessage::Frame(fr)) => {
                    assert!(fr.width > 0 && fr.height > 0, "frame has real dimensions");
                    got_frame = true;
                    break;
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        assert!(
            got_frame,
            "the server returned a real frame after palette negotiation"
        );

        // `server` kills only the child handle spawned above, even if an
        // assertion panics. It never addresses an inherited production socket.
    }

    #[test]
    fn reconnect_handshake_uses_the_latest_cached_host_colors() {
        let cached = std::sync::Arc::new(std::sync::Mutex::new(super::HostColorCache::default()));
        let route = super::InputRoute {
            colors: std::sync::Arc::clone(&cached),
            ..super::InputRoute::default()
        };
        let latest = crate::terminal::theme_probe::TerminalColors {
            fg: [3, 3, 3],
            bg: [4, 4, 4],
            palette: [[0; 3]; 16],
            palette_mask: 1,
        };
        if let Ok(mut slot) = route.colors.lock() {
            slot.store(Some(latest.clone()));
        }
        assert_eq!(super::handshake_terminal_colors(&cached).1, Some(latest));
    }

    #[test]
    fn handoff_keeps_the_latest_terminal_colors_until_the_writer_returns() {
        #[derive(Clone, Default)]
        struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let colors = |bg: u8| crate::terminal::theme_probe::TerminalColors {
            fg: [9, 9, 9],
            bg: [bg, bg, bg],
            palette: [[0; 3]; 16],
            palette_mask: 0,
        };
        let route = super::InputRoute::default();
        let first = Capture::default();
        route.replace(Some(Box::new(first.clone())));
        assert!(route.publish_terminal_colors(1, Some(colors(1))));
        route.replace(None);
        assert!(route.publish_terminal_colors(2, Some(colors(2))));
        assert!(route.publish_terminal_colors(3, Some(colors(3))));
        assert!(route.publish_terminal_colors(2, Some(colors(2))));
        let second = Capture::default();
        route.replace(Some(Box::new(second.clone())));
        let bytes = second.0.lock().unwrap().clone();
        let mut cursor = std::io::Cursor::new(bytes);
        match super::protocol::read_message::<_, ClientMessage>(&mut cursor).unwrap() {
            ClientMessage::TerminalColors(Some(reported)) => assert_eq!(reported.bg, [3, 3, 3]),
            _ => panic!("expected the newest host colors"),
        }
        assert_eq!(cursor.position(), cursor.get_ref().len() as u64);
    }

    /// Subprocess entry point for `real_server_accepts_a_terminal_palette`.
    /// The ordinary test-suite invocation returns immediately; only the
    /// explicitly marked child process enters the blocking server loop.
    #[test]
    fn terminal_palette_server_helper() {
        if std::env::var_os("LUVUS_TEST_PALETTE_SERVER").is_some() {
            crate::ipc::server::run().expect("scratch server failed");
        }
    }
}

#[cfg(test)]
mod render_tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn input_waits_for_busy_receipt_writer_and_wakes_on_route_change() {
        use std::sync::mpsc;
        use std::time::Duration;

        struct HeldWriter {
            bytes: Arc<Mutex<Vec<u8>>>,
            entered: Option<mpsc::Sender<()>>,
            release: mpsc::Receiver<()>,
        }
        impl Write for HeldWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if let Some(entered) = self.entered.take() {
                    entered.send(()).unwrap();
                    self.release.recv_timeout(Duration::from_secs(2)).unwrap();
                }
                self.bytes.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        for change in ["finish", "replace", "close"] {
            let route = InputRoute::default();
            let bytes = Arc::new(Mutex::new(Vec::new()));
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            route.replace(Some(Box::new(HeldWriter {
                bytes: bytes.clone(),
                entered: Some(entered_tx),
                release: release_rx,
            })));
            let generation = route.generation();
            let receipt_route = route.clone();
            let receipt = thread::spawn(move || {
                receipt_route.send_if_generation(
                    generation,
                    ClientMessage::ClipboardSucceeded { receipt: 7 },
                )
            });
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let input_route = route.clone();
            let (done_tx, done_rx) = mpsc::channel();
            let input = thread::spawn(move || {
                done_tx
                    .send(input_route.send(Event::Paste("typed".into())))
                    .unwrap()
            });
            let returned_early = done_rx.recv_timeout(Duration::from_millis(30)).ok();
            if change == "replace" {
                route.replace(None);
            }
            if change == "close" {
                route.close();
            }
            release_tx.send(()).unwrap();
            receipt.join().unwrap();
            input.join().unwrap();
            assert!(
                returned_early.is_none(),
                "input returned while the writer was held: {change}"
            );
            assert_eq!(
                done_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
                change != "close"
            );
            let captured = bytes.lock().unwrap().clone();
            let mut cursor = std::io::Cursor::new(captured);
            assert!(matches!(
                protocol::read_message(&mut cursor).unwrap(),
                ClientMessage::ClipboardSucceeded { receipt: 7 }
            ));
            if change == "finish" {
                assert!(
                    matches!(protocol::read_message(&mut cursor).unwrap(), ClientMessage::Paste(text) if text == "typed")
                );
            }
            assert_eq!(cursor.position(), cursor.get_ref().len() as u64);
        }
    }

    #[test]
    fn color_flush_sends_the_queued_clipboard_receipt_without_another_key() {
        use std::sync::mpsc;
        use std::time::Duration;

        struct HeldWriter {
            bytes: Arc<Mutex<Vec<u8>>>,
            entered: Option<mpsc::Sender<()>>,
            release: mpsc::Receiver<()>,
        }
        impl Write for HeldWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if let Some(entered) = self.entered.take() {
                    entered.send(()).unwrap();
                    self.release.recv_timeout(Duration::from_secs(2)).unwrap();
                }
                self.bytes.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let route = InputRoute::default();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        route.replace(Some(Box::new(HeldWriter {
            bytes: bytes.clone(),
            entered: Some(entered_tx),
            release: release_rx,
        })));
        let generation = route.generation();
        let publishing = route.clone();
        let publish = thread::spawn(move || {
            publishing.publish_terminal_colors(
                1,
                Some(crate::terminal::theme_probe::TerminalColors {
                    fg: [1, 1, 1],
                    bg: [2, 2, 2],
                    palette: [[0; 3]; 16],
                    palette_mask: 0,
                }),
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        route.send_if_generation(generation, ClientMessage::ClipboardSucceeded { receipt: 9 });
        release_tx.send(()).unwrap();
        assert!(publish.join().unwrap());
        let captured = bytes.lock().unwrap().clone();
        let mut cursor = std::io::Cursor::new(captured);
        assert!(matches!(
            protocol::read_message(&mut cursor).unwrap(),
            ClientMessage::TerminalColors(Some(colors)) if colors.bg == [2, 2, 2]
        ));
        assert!(
            matches!(
                protocol::read_message(&mut cursor).unwrap(),
                ClientMessage::ClipboardSucceeded { receipt: 9 }
            ),
            "a clipboard receipt queued during the color write must leave with that writer"
        );
        assert_eq!(cursor.position(), cursor.get_ref().len() as u64);
    }

    #[test]
    fn blocked_input_write_does_not_block_switch_or_close_or_restore_retired_writer() {
        use std::sync::mpsc;
        use std::time::Duration;

        struct BlockedWriter {
            entered: Option<mpsc::Sender<()>>,
            release: mpsc::Receiver<()>,
            fail: bool,
        }
        impl Write for BlockedWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if let Some(entered) = self.entered.take() {
                    entered.send(()).unwrap();
                    self.release.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                if self.fail {
                    Err(std::io::ErrorKind::BrokenPipe.into())
                } else {
                    Ok(bytes.len())
                }
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        #[derive(Clone, Default)]
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        for close in [false, true] {
            for fail in [false, true] {
                let route = InputRoute::default();
                let (entered_tx, entered_rx) = mpsc::channel();
                let (release_tx, release_rx) = mpsc::channel();
                route.replace(Some(Box::new(BlockedWriter {
                    entered: Some(entered_tx),
                    release: release_rx,
                    fail,
                })));
                let sender = route.clone();
                let sending = thread::spawn(move || sender.send(Event::Paste("old".into())));
                entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                let capture = Capture::default();
                let replacement = capture.clone();
                let changing = route.clone();
                let (done_tx, done_rx) = mpsc::channel();
                let replacing = thread::spawn(move || {
                    if close {
                        changing.close();
                    } else {
                        changing.replace(Some(Box::new(replacement)));
                    }
                    done_tx.send(()).unwrap();
                });
                let completed = done_rx.recv_timeout(Duration::from_secs(2)).is_ok();
                // Always release and join the workers, including on regression.
                release_tx.send(()).unwrap();
                sending.join().unwrap();
                replacing.join().unwrap();
                assert!(completed, "route change waited for the blocked write");
                assert_eq!(route.send(Event::Paste("new".into())), !close);
                let bytes = capture.0.lock().unwrap().clone();
                if close {
                    assert!(bytes.is_empty());
                    assert!(route.writer.lock().unwrap().active.is_none());
                } else {
                    let mut bytes = std::io::Cursor::new(bytes);
                    assert!(matches!(protocol::read_message(&mut bytes).unwrap(),
                        ClientMessage::Paste(text) if text == "new"));
                    assert_eq!(bytes.position(), bytes.get_ref().len() as u64);
                }
            }
        }
    }

    #[test]
    fn session_input_route_moves_complete_events_and_survives_old_disconnect() {
        #[derive(Clone, Default)]
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        struct Disconnected;
        impl Write for Disconnected {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        use ratatui::crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};
        let route = InputRoute::default();
        route.replace(Some(Box::new(Disconnected)));
        assert!(route.send(Event::Paste("old".into())));
        assert!(route.send(Event::Paste("during handoff".into())));
        for _ in 0..10 {
            let capture = Capture::default();
            route.replace(Some(Box::new(capture.clone())));
            let mouse = MouseEvent {
                kind: MouseEventKind::Moved,
                column: 7,
                row: 2,
                modifiers: KeyModifiers::NONE,
            };
            assert!(route.send(Event::Mouse(mouse)));
            assert!(route.send(Event::Paste("new\n雪".into())));
            route.replace(None);
            assert!(route.send(Event::Paste("gap".into())));
            let bytes = capture.0.lock().unwrap().clone();
            let mut bytes = std::io::Cursor::new(bytes);
            assert!(matches!(protocol::read_message(&mut bytes).unwrap(),
                ClientMessage::Mouse(received) if received == mouse));
            assert!(matches!(protocol::read_message(&mut bytes).unwrap(),
                ClientMessage::Paste(text) if text == "new\n雪"));
            assert_eq!(bytes.position(), bytes.get_ref().len() as u64);
        }
        route.close();
        assert!(!route.send(Event::Paste("after detach".into())));
    }

    #[test]
    fn paste_event_preserves_windows_paths_quotes_and_unicode() {
        let command = r#".\.venv\Scripts\python.exe .\youtube_folder_uploader.py --folder "E:\Vídeos\Pendientes €""#;
        let message = event_message(Event::Paste(command.to_string()));
        assert!(matches!(
            message,
            Some(ClientMessage::Paste(text)) if text == command
        ));
    }

    #[test]
    fn image_paste_chord_uses_binary_data_and_falls_back_to_the_key() {
        let key = ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Char('v'),
            ratatui::crossterm::event::KeyModifiers::CONTROL,
        );
        assert!(matches!(
            event_message_with_image(Event::Key(key), || Some(vec![1, 2, 3])),
            Some(ClientMessage::ClipboardImage(bytes)) if bytes == [1, 2, 3]
        ));
        assert!(matches!(
            event_message_with_image(Event::Key(key), || None),
            Some(ClientMessage::Key(fallback)) if fallback == key
        ));
    }

    #[test]
    fn session_handoff_replaces_only_the_session_selector() {
        let raw = vec![
            "luvus".to_string(),
            "--session".to_string(),
            "old".to_string(),
            "--remote".to_string(),
            "host".to_string(),
            "-p".to_string(),
            "2222".to_string(),
        ];
        assert_eq!(
            switched_args(&raw, "new"),
            ["--session", "new", "--remote", "host", "-p", "2222"]
        );
    }

    #[test]
    fn session_handoff_preserves_subcommand_session_flags() {
        let raw = vec![
            "luvus".to_string(),
            "--session".to_string(),
            "old".to_string(),
            "pane".to_string(),
            "report".to_string(),
            "--session".to_string(),
            "native-rollout".to_string(),
        ];
        assert_eq!(
            switched_args(&raw, "new"),
            [
                "--session",
                "new",
                "pane",
                "report",
                "--session",
                "native-rollout"
            ]
        );
    }

    #[test]
    fn incremental_diff_reconstructs_the_screen() {
        let cell = |s: &str| protocol::CellData {
            symbol: s.into(),
            fg: 0,
            bg: 0,
            mods: 0,
        };
        let f0 = FrameData {
            width: 3,
            height: 1,
            cells: vec![cell("a"), cell("b"), cell("c")],
            hyperlinks: Vec::new(),
            cursor: None,
            cursor_visible: false,
            cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        let f1 = FrameData {
            width: 3,
            height: 1,
            cells: vec![cell("a"), cell("X"), cell("c")],
            hyperlinks: Vec::new(),
            cursor: Some((1, 0)),
            cursor_visible: true,
            cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };

        let mut term = Terminal::new(TestBackend::new(3, 1)).unwrap();
        let mut last_cursor = None;
        // Paint a full frame, then apply a diff that changes only one cell.
        paint(
            &mut term,
            &frame_cells(&f0, true),
            f0.cursor,
            f0.cursor_visible,
            true,
            &mut last_cursor,
        )
        .unwrap();
        let diff = FrameDiff {
            width: 3,
            height: 1,
            runs: protocol::diff_runs(&f0, &f1),
            cursor: f1.cursor,
            cursor_visible: f1.cursor_visible,
            cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        paint(
            &mut term,
            &diff_cells(&diff, true),
            diff.cursor,
            diff.cursor_visible,
            false,
            &mut last_cursor,
        )
        .unwrap();

        // The terminal now shows f1 — the client stays correct without ever
        // re-blitting the whole frame.
        let got = protocol::frame_from_buffer(
            term.backend().buffer(),
            None,
            false,
            protocol::HostCursorStyle::default(),
        );
        assert_eq!(got.cells, f1.cells);
    }
}

#[cfg(test)]
mod paint_tests {
    use super::{host_terminal_shares_local_filesystem_with, paint, write_osc8};
    use crate::ipc::protocol::{self, FrameData, FrameDiff};
    use ratatui::backend::{Backend, TestBackend};
    use ratatui::layout::Position;
    use ratatui::Terminal;

    fn cell(s: &str) -> protocol::CellData {
        protocol::CellData {
            symbol: s.into(),
            fg: 0,
            bg: 0,
            mods: 0,
        }
    }

    #[test]
    fn osc8_writer_preserves_valid_mjs_file_targets_and_closes_invalid_ones() {
        let mut output = Vec::new();
        write_osc8(
            &mut output,
            Some("file:///repo/server/scripts/reconcile.mjs"),
            true,
        )
        .unwrap();
        assert_eq!(
            output,
            b"\x1b]8;;file:///repo/server/scripts/reconcile.mjs\x1b\\"
        );

        output.clear();
        write_osc8(&mut output, Some("command://run\x07bad"), true).unwrap();
        assert_eq!(output, b"\x1b]8;;\x1b\\");
    }

    #[test]
    fn remote_host_suppresses_server_file_targets_but_keeps_web_links() {
        let mut output = Vec::new();
        write_osc8(
            &mut output,
            Some("file:///repo/server/scripts/reconcile.mjs"),
            false,
        )
        .unwrap();
        assert_eq!(output, b"\x1b]8;;\x1b\\");

        output.clear();
        write_osc8(&mut output, Some("https://luvus.dev/docs"), false).unwrap();
        assert_eq!(output, b"\x1b]8;;https://luvus.dev/docs\x1b\\");
    }

    #[test]
    fn file_link_locality_requires_direct_terminal_evidence() {
        assert!(
            !host_terminal_shares_local_filesystem_with(|_| None),
            "missing evidence must fail closed"
        );
        assert!(host_terminal_shares_local_filesystem_with(|key| {
            (key == "TERM_PROGRAM").then(|| std::ffi::OsString::from("ghostty"))
        }));
        assert!(!host_terminal_shares_local_filesystem_with(|key| {
            match key {
                "TERM_PROGRAM" => Some(std::ffi::OsString::from("ghostty")),
                "SSH_TTY" => Some(std::ffi::OsString::from("/dev/pts/4")),
                _ => None,
            }
        }));
        assert!(!host_terminal_shares_local_filesystem_with(|key| {
            match key {
                "TERM_PROGRAM" => Some(std::ffi::OsString::from("ghostty")),
                "TMUX" => Some(std::ffi::OsString::from("/private/tmux/default,1,0")),
                _ => None,
            }
        }));
        // Windows Terminal would take the Ctrl+click for itself, even when
        // another variable on its own would count as local terminal evidence.
        assert!(!host_terminal_shares_local_filesystem_with(|key| {
            match key {
                "TERM_PROGRAM" => Some(std::ffi::OsString::from("vscode")),
                "WT_SESSION" => Some(std::ffi::OsString::from("8f0c-uuid")),
                _ => None,
            }
        }));
    }

    #[test]
    fn pty_visible_cursor_is_restored_after_spinner_like_diff() {
        let mut term = Terminal::new(TestBackend::new(8, 8)).unwrap();
        let mut cells = vec![cell(" "); 64];
        let f0 = FrameData {
            width: 8,
            height: 8,
            cells: cells.clone(),
            hyperlinks: Vec::new(),
            cursor: Some((1, 4)),
            cursor_visible: true,
            cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        let mut last = None;
        paint(
            &mut term,
            &super::frame_cells(&f0, true),
            f0.cursor,
            f0.cursor_visible,
            true,
            &mut last,
        )
        .unwrap();

        // Crossterm's draw walks the hardware cursor onto each cell. TestBackend
        // does not, so park it on the bottom-right spinner cell the same way.
        term.backend_mut()
            .set_cursor_position(Position::new(7, 7))
            .unwrap();

        cells[63] = cell("*");
        let f1 = FrameData {
            width: 8,
            height: 8,
            cells,
            hyperlinks: Vec::new(),
            cursor: Some((1, 4)),
            cursor_visible: true,
            cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        let diff = FrameDiff {
            width: 8,
            height: 8,
            runs: protocol::diff_runs(&f0, &f1),
            cursor: Some((1, 4)),
            cursor_visible: true,
            cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        paint(
            &mut term,
            &super::diff_cells(&diff, true),
            diff.cursor,
            diff.cursor_visible,
            false,
            &mut last,
        )
        .unwrap();

        assert_eq!(
            term.backend_mut().get_cursor_position().unwrap(),
            Position::new(1, 4)
        );
        assert!(term.backend().cursor_visible());
    }

    #[test]
    fn hidden_pty_cursor_does_not_show_a_luvus_caret() {
        let mut term = Terminal::new(TestBackend::new(8, 8)).unwrap();
        let mut cells = vec![cell(" "); 64];
        let f0 = FrameData {
            width: 8,
            height: 8,
            cells: cells.clone(),
            hyperlinks: Vec::new(),
            cursor: Some((1, 4)),
            cursor_visible: true,
            cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        let mut last = None;
        paint(
            &mut term,
            &super::frame_cells(&f0, true),
            f0.cursor,
            f0.cursor_visible,
            true,
            &mut last,
        )
        .unwrap();
        assert!(term.backend().cursor_visible());

        term.backend_mut()
            .set_cursor_position(Position::new(7, 7))
            .unwrap();

        cells[63] = cell("*");
        let f1 = FrameData {
            width: 8,
            height: 8,
            cells,
            hyperlinks: Vec::new(),
            cursor: Some((1, 4)),
            cursor_visible: false,
            cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        let diff = FrameDiff {
            width: 8,
            height: 8,
            runs: protocol::diff_runs(&f0, &f1),
            cursor: Some((1, 4)),
            cursor_visible: false,
            cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        paint(
            &mut term,
            &super::diff_cells(&diff, true),
            diff.cursor,
            diff.cursor_visible,
            false,
            &mut last,
        )
        .unwrap();

        assert_eq!(
            term.backend_mut().get_cursor_position().unwrap(),
            Position::new(1, 4)
        );
        assert!(!term.backend().cursor_visible());
    }

    #[test]
    fn out_of_bounds_cursor_hides_caret() {
        let mut term = Terminal::new(TestBackend::new(8, 8)).unwrap();
        let mut last = None;
        let cells = vec![cell(" "); 64];
        let f0 = FrameData {
            width: 8,
            height: 8,
            cells,
            hyperlinks: Vec::new(),
            cursor: Some((1, 4)),
            cursor_visible: true,
            cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        paint(
            &mut term,
            &super::frame_cells(&f0, true),
            f0.cursor,
            f0.cursor_visible,
            true,
            &mut last,
        )
        .unwrap();

        paint(&mut term, &[], Some((99, 99)), false, false, &mut last).unwrap();

        assert_eq!(
            term.backend_mut().get_cursor_position().unwrap(),
            Position::new(1, 4)
        );
        assert!(!term.backend().cursor_visible());
    }

    #[test]
    fn hidden_in_view_pty_parks_without_showing() {
        let mut term = Terminal::new(TestBackend::new(8, 8)).unwrap();
        let mut last = None;
        let cells = vec![cell(" "); 64];
        let f0 = FrameData {
            width: 8,
            height: 8,
            cells,
            hyperlinks: Vec::new(),
            cursor: Some((3, 5)),
            cursor_visible: false,
            cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        paint(
            &mut term,
            &super::frame_cells(&f0, true),
            f0.cursor,
            f0.cursor_visible,
            true,
            &mut last,
        )
        .unwrap();

        assert_eq!(
            term.backend_mut().get_cursor_position().unwrap(),
            Position::new(3, 5)
        );
        assert!(!term.backend().cursor_visible());
    }

    #[test]
    fn tab_row_caret_stays_put_on_a_tall_screen() {
        assert_eq!(super::ime_position(Some((3, 0)), 80, 24), Some((3, 0)));
        assert_eq!(super::ime_position(Some((3, 1)), 80, 24), Some((3, 1)));
    }

    #[test]
    fn grok_prompt_caret_stays_put() {
        assert_eq!(super::ime_position(Some((4, 20)), 80, 24), Some((4, 20)));
    }
}

#[cfg(test)]
mod reattach_tests {
    use super::{reattach_args, rerun_executable, wait_for_server, REATTACH_ROUTE};
    use std::time::{Duration, Instant};

    #[test]
    fn reattach_waits_until_a_server_answers() {
        let mut probes = 0;
        let answered = wait_for_server(Duration::from_secs(5), Duration::from_millis(1), || {
            probes += 1;
            probes == 3
        });
        assert!(answered);
        assert_eq!(probes, 3);
    }

    #[test]
    fn reattach_gives_up_when_no_server_returns() {
        let started = Instant::now();
        let answered = wait_for_server(Duration::from_millis(30), Duration::from_millis(5), || {
            false
        });
        assert!(!answered);
        assert!(started.elapsed() >= Duration::from_millis(30));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn reattach_only_attaches_and_keeps_the_session() {
        // Never the original command: no pane number, no folder, no server start.
        assert_eq!(reattach_args(None, false), [REATTACH_ROUTE]);
        assert_eq!(
            reattach_args(Some("work".into()), false),
            ["--session", "work", REATTACH_ROUTE]
        );
        assert_eq!(
            reattach_args(None, true),
            ["--session", "default", REATTACH_ROUTE]
        );
    }

    #[test]
    fn rerun_uses_the_upgraded_binary_at_the_original_path() {
        let missing = std::env::temp_dir().join("luvus-reattach-missing-binary");
        let deleted = std::path::PathBuf::from(format!("{} (deleted)", missing.display()));
        assert_eq!(rerun_executable(deleted), missing);
        let present = std::env::current_exe().expect("test binary path");
        assert_eq!(rerun_executable(present.clone()), present);
        assert_eq!(rerun_executable(missing.clone()), missing);
    }
}
