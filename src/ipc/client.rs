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
            let context = crate::i18n::cli::Context::configured();
            let session = selected;
            let rows = [
                (context.text("status"), context.text("stopped")),
                (context.text("session"), session.as_str()),
            ];
            crate::cli::print_status_card("Luvus session", &rows);
            Ok(())
        }
        ClientExit::SwitchSession(name) => switch_session_process(&name),
    }
}

pub(super) enum ClientExit {
    Done,
    Detached,
    ServerStopped,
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
            Ok(ServerMessage::ServerShutdown { .. }) => break ClientExit::ServerStopped,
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
mod host_cursor_style;

#[cfg(all(test, unix))]
mod tests;

#[cfg(test)]
mod render_tests;

#[cfg(test)]
mod paint_tests;
