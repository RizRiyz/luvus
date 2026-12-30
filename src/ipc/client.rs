//! Thin client (M2): connects to the server, forwards input, and blits the
//! frames it streams back onto the real terminal. Holds no app state.

use std::io::{BufReader, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use anyhow::{anyhow, Result};
use ratatui::crossterm::event::Event;

use crate::ipc::protocol::{self, ClientMessage, ServerMessage};
use crate::ipc::transport;

use super::federated::host_display::{
    self, ClientExit, HandshakeProbes, HandshakeRequest, HostCapabilities, HostDisplay, HostEffect,
};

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

pub(crate) fn is_handshake_io_error(error: &anyhow::Error) -> bool {
    host_display::is_handshake_io_error(error)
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
    let mut display = HostDisplay::init_stdio();
    let mut input = ClientInput::default();
    let mut selected = crate::session::display_name();
    let allow_local_file_links = local && host_display::host_terminal_shares_local_filesystem();
    let result = (|| {
        let mut reader: Box<dyn ClientRead> = Box::new(reader);
        let mut writer: Box<dyn Write + Send> = Box::new(writer);
        loop {
            let exit = run_inner(
                reader,
                writer,
                &mut display,
                &mut input,
                &selected,
                allow_local_file_links,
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
    display.restore_stdio();
    host_display::finish_client_exit(result?, &selected)
}

#[derive(Default)]
struct ClientInput {
    route: InputRoute,
    started: bool,
    capabilities: HostCapabilities,
}

fn run_inner<W>(
    reader: Box<dyn ClientRead>,
    mut writer: W,
    display: &mut HostDisplay<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
    input: &mut ClientInput,
    selected: &str,
    allow_local_file_links: bool,
) -> Result<ClientExit>
where
    W: Write + Send + 'static,
{
    input.route.capabilities = input.capabilities.clone();
    let (cols, rows) = display.size()?;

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
    let reader = BufReader::new(reader);

    let outcome = host_display::negotiate_session(
        reader,
        &mut writer,
        HandshakeRequest {
            cols,
            rows,
            input_started: input.started,
        },
        &input.capabilities,
        Ok,
        HandshakeProbes::host(),
    )?;
    if let Some(generation) = outcome.delivered_color_generation {
        input.route.note_delivered_terminal_colors(generation);
    }
    let mut reader = outcome.reader_state;
    let pending = outcome.pending;
    #[cfg(not(windows))]
    let partial = outcome.partial;

    // Enable input protocols only after probing so pending-input decoding stays
    // bounded to ordinary terminal key sequences.
    let initial_attach = !input.started;
    display.enable_input_modes(host_display::session_window_title(selected), initial_attach);
    input.route.replace(Some(Box::new(writer)));
    if initial_attach {
        let route = input.route.clone();
        #[cfg(windows)]
        thread::spawn(move || input_loop(route, pending));
        #[cfg(not(windows))]
        thread::spawn(move || input_loop(route, pending, partial));
        input.started = true;
    }

    display.reset_cursor_tracking();
    let exit = loop {
        let message = protocol::read_message::<_, ServerMessage>(&mut reader);
        match message {
            Ok(ServerMessage::Frame(frame)) => {
                let r = display.paint_frame(&frame, allow_local_file_links, false, false);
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
                let r = display.paint_diff(&diff, false);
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
            Ok(ServerMessage::Notify(msg)) => {
                host_display::apply_host_effect(&HostEffect::Notify(msg), completion.clone())
            }
            Ok(ServerMessage::Sound(signal)) => {
                host_display::apply_host_effect(&HostEffect::Sound(signal), completion.clone())
            }
            Ok(ServerMessage::Clipboard(text)) => {
                host_display::apply_host_effect(&HostEffect::Clipboard(text), completion.clone())
            }
            Ok(ServerMessage::ClipboardTracked { text, receipt }) => {
                let route = input.route.clone();
                let generation = route.generation();
                host_display::apply_tracked_clipboard(&text, completion.clone(), move || {
                    route.send_if_generation(
                        generation,
                        ClientMessage::ClipboardSucceeded { receipt },
                    );
                });
            }
            Ok(ServerMessage::OpenUrl(url)) => {
                host_display::apply_host_effect(&HostEffect::OpenUrl(url), completion.clone())
            }
            Ok(ServerMessage::ProbeHostGraphics) => {
                if let Some(message) = host_display::probe_host_graphics_reply(&input.capabilities)
                {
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
    capabilities: HostCapabilities,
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
        let Some(message) = self.capabilities.event_message(event) else {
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
        let capabilities = route.capabilities.clone();
        crate::terminal::theme_probe::set_host_report_handler(move |report| {
            let message = match report {
                crate::terminal::theme_probe::HostReport::Graphics(supported) => {
                    capabilities.remember_graphics_supported(supported);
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
                let generation = route.capabilities.store_colors(Some(colors.clone()));
                route.publish_terminal_colors(generation, Some(colors))
            },
        );
    }
}

/// The remote-side bridge (docs/18 RA-1): connect to the local server socket and
/// relay it byte-for-byte to/from this process's stdin/stdout, which `ssh` has
/// wired back to the `luvus --remote` client. The binary frame protocol flows
/// over the pipe unchanged.
pub fn remote_bridge(sock: &Path) -> Result<()> {
    let conn = transport::connect(sock).map_err(|_| anyhow!("cannot connect to luvus server"))?;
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
    receiver
        .recv()
        .map_err(|_| anyhow!("bridge workers disconnected"))??;
    Ok(())
}

/// Copy a stream without adding user-space batching latency.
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

#[cfg(test)]
mod host_cursor_style {
    use super::host_display::{
        apply_host_cursor, restore_applied_host_cursor, AppliedHostCursor, HostDisplay,
    };

    fn cursor_style_bytes(style: crate::ipc::protocol::HostCursorStyle) -> Vec<u8> {
        let mut out = Vec::new();
        let mut session = AppliedHostCursor::default();
        apply_host_cursor(&mut out, style, &mut session).unwrap();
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
        let mut session = AppliedHostCursor::default();
        let mut out = Vec::new();
        restore_applied_host_cursor(&mut out, &session).unwrap();
        assert!(out.is_empty());

        apply_host_cursor(
            &mut out,
            crate::ipc::protocol::HostCursorStyle::default(),
            &mut session,
        )
        .unwrap();
        out.clear();
        restore_applied_host_cursor(&mut out, &session).unwrap();
        assert!(out.is_empty());

        let mut session = AppliedHostCursor::default();
        apply_host_cursor(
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
        restore_applied_host_cursor(&mut out, &session).unwrap();
        assert_eq!(out, b"\x1b[0 q");

        out.clear();
        let mut session = AppliedHostCursor::default();
        apply_host_cursor(
            &mut Vec::new(),
            crate::ipc::protocol::HostCursorStyle {
                color: Some(0x00ff_ffff),
                ..crate::ipc::protocol::HostCursorStyle::default()
            },
            &mut session,
        )
        .unwrap();
        restore_applied_host_cursor(&mut out, &session).unwrap();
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
        let terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 8, 4)),
            },
        )
        .unwrap();
        let mut display = HostDisplay::with_terminal(terminal, true, false);
        display
            .paint_styled_frame(&cells, Some((3, 1)), false, false, style, |backend| {
                backend.set_cursor_position(Position::new(0, 0))?;
                Ok(())
            })
            .unwrap();
        let hidden = String::from_utf8(display.backend().bytes.clone()).unwrap();
        assert!(hidden.contains("\u{1b}[2;4H"), "{hidden:?}");
        assert!(!hidden.contains("\u{1b}[5 q"), "{hidden:?}");
        assert!(!hidden.contains("\u{1b}[?25h"), "{hidden:?}");
        assert!(display.applied_cursor().last.is_none());
        assert!(!display.applied_cursor().shape_changed);
        assert!(!display.applied_cursor().color_changed);

        display.backend_mut().bytes.clear();
        display
            .paint_styled_frame(&cells, Some((3, 1)), true, false, style, |backend| {
                backend.set_cursor_position(Position::new(0, 0))?;
                Ok(())
            })
            .unwrap();
        let shown = String::from_utf8(display.backend().bytes.clone()).unwrap();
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
    use super::host_display::{
        diff_cells, frame_cells, is_handshake_io_error, read_handshake_message,
        read_welcome_message, write_handshake_message, HostCapabilities,
    };
    use super::{copy_and_flush, ClientMessage, InputRoute, ServerMessage};
    use crate::ipc::protocol::{self, PROTOCOL_VERSION};
    use std::cell::RefCell;
    use std::io::{Cursor, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};
    use std::thread;

    #[test]
    fn host_capabilities_are_isolated_per_client_instance() {
        let first = HostCapabilities::default();
        let second = HostCapabilities::default();
        first.remember_graphics_supported(true);
        first.remember_cell_fallback(Some((12, 24)));
        assert!(first.graphics_supported());
        assert!(!second.graphics_supported());
        assert_eq!(first.cell_fallback(), Some((12, 24)));
        assert_eq!(second.cell_fallback(), None);
    }

    #[test]
    fn clipboard_receipt_waits_for_busy_input_writer() {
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
            protocol::read_message(&mut Cursor::new(bytes)).unwrap(),
            ClientMessage::ClipboardSucceeded { receipt: 42 }
        ));
    }

    #[test]
    fn clipboard_completion_wakes_idle_and_partial_frame_reads() {
        use std::sync::mpsc;
        use std::time::Duration;

        for prefix in [0, 2, 5] {
            let (source, mut server) = UnixStream::pair().unwrap();
            let (completion, wake) = crate::clipboard::Completion::channel().unwrap();
            let mut frame = Vec::new();
            protocol::write_message(&mut frame, &ServerMessage::Notify("server message".into()))
                .unwrap();
            server.write_all(&frame[..prefix]).unwrap();
            let (notified, received) = mpsc::channel();
            let retained = completion.clone();
            let reader_thread = thread::spawn(move || {
                let mut reader = super::CompletionReader {
                    source: Box::new(source),
                    wake,
                    completion,
                    notify: move |message: &str| {
                        notified.send(message.to_owned()).unwrap();
                    },
                };
                let message = protocol::read_message::<_, ServerMessage>(&mut reader).unwrap();
                assert!(matches!(message, ServerMessage::Notify(text) if text == "server message"));
                assert_eq!(reader.read(&mut []).unwrap(), 0);
            });
            retained.publish("clipboard failed");
            let notification = received.recv_timeout(Duration::from_secs(3));
            server.write_all(&frame[prefix..]).unwrap();
            reader_thread.join().unwrap();
            assert_eq!(notification.unwrap(), "clipboard failed");
            retained.publish("stale attachment");
            assert_eq!(retained.take(), None);
        }
    }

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
        protocol::write_message(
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
        protocol::write_message(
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
        use crate::ipc::protocol::{pack, CellData, DiffRun, FrameData, FrameDiff};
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
            cursor_style: protocol::HostCursorStyle::default(),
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
            cursor_style: protocol::HostCursorStyle::default(),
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
        let frame = FrameData {
            width: 4,
            height: 1,
            cells: vec![c("\u{1F534}"), c(""), c("A"), c("B")],
            hyperlinks: Vec::new(),
            cursor: None,
            cursor_visible: false,
            cursor_style: protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        let cells = frame_cells(&frame, true);
        let syms: Vec<(u16, String)> = cells
            .iter()
            .map(|(x, _, cell)| (*x, cell.symbol().to_string()))
            .collect();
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
        let (client_side, mut server_side) = UnixStream::pair().unwrap();
        let srv = thread::spawn(move || {
            let mut got = [0u8; 5];
            server_side.read_exact(&mut got).unwrap();
            server_side.write_all(b"world").unwrap();
            got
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

    #[test]
    fn real_server_accepts_a_terminal_palette() {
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

        let diagnostics = std::fs::File::create(home.join("startup.log")).unwrap();
        let server = Command::new(&bin)
            .args([
                "--exact",
                "ipc::client::tests::terminal_palette_server_helper",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("LUVUS_TEST_PALETTE_SERVER", "1")
            .env("LUVUS_HOME", &home)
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
    }

    #[test]
    fn reconnect_handshake_uses_the_latest_cached_host_colors() {
        let capabilities = HostCapabilities::default();
        let route = InputRoute {
            capabilities: capabilities.clone(),
            ..InputRoute::default()
        };
        let latest = crate::terminal::theme_probe::TerminalColors {
            fg: [3, 3, 3],
            bg: [4, 4, 4],
            palette: [[0; 3]; 16],
            palette_mask: 1,
        };
        route.capabilities.store_colors(Some(latest.clone()));
        assert_eq!(capabilities.colors_with_generation().1, Some(latest));
    }

    #[test]
    fn handoff_keeps_the_latest_terminal_colors_until_the_writer_returns() {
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
        let colors = |bg: u8| crate::terminal::theme_probe::TerminalColors {
            fg: [9, 9, 9],
            bg: [bg, bg, bg],
            palette: [[0; 3]; 16],
            palette_mask: 0,
        };
        let route = InputRoute::default();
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
        let mut cursor = Cursor::new(bytes);
        match protocol::read_message::<_, ClientMessage>(&mut cursor).unwrap() {
            ClientMessage::TerminalColors(Some(reported)) => assert_eq!(reported.bg, [3, 3, 3]),
            _ => panic!("expected the newest host colors"),
        }
        assert_eq!(cursor.position(), cursor.get_ref().len() as u64);
    }

    #[test]
    fn terminal_palette_server_helper() {
        if std::env::var_os("LUVUS_TEST_PALETTE_SERVER").is_some() {
            crate::ipc::server::run().expect("scratch server failed");
        }
    }
}

#[cfg(test)]
mod render_tests {
    use super::host_display::{
        diff_cells, frame_cells, switched_args, HostCapabilities, HostDisplay,
    };
    use super::*;
    use crate::ipc::protocol::{FrameData, FrameDiff};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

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
        let capabilities = HostCapabilities::default();
        let command = r#".\.venv\Scripts\python.exe .\youtube_folder_uploader.py --folder "E:\Vídeos\Pendientes €""#;
        let message = capabilities.event_message(Event::Paste(command.to_string()));
        assert!(matches!(
            message,
            Some(ClientMessage::Paste(text)) if text == command
        ));
    }

    #[test]
    fn image_paste_chord_uses_binary_data_and_falls_back_to_the_key() {
        let capabilities = HostCapabilities::default();
        let key = ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Char('v'),
            ratatui::crossterm::event::KeyModifiers::CONTROL,
        );
        assert!(matches!(
            capabilities.event_message_with_image(Event::Key(key), || Some(vec![1, 2, 3])),
            Some(ClientMessage::ClipboardImage(bytes)) if bytes == [1, 2, 3]
        ));
        assert!(matches!(
            capabilities.event_message_with_image(Event::Key(key), || None),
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
            cursor_style: protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        let f1 = FrameData {
            width: 3,
            height: 1,
            cells: vec![cell("a"), cell("X"), cell("c")],
            hyperlinks: Vec::new(),
            cursor: Some((1, 0)),
            cursor_visible: true,
            cursor_style: protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };

        let mut display =
            HostDisplay::with_terminal(Terminal::new(TestBackend::new(3, 1)).unwrap(), true, false);
        display
            .paint_cells(&frame_cells(&f0, true), f0.cursor, f0.cursor_visible, true)
            .unwrap();
        let diff = FrameDiff {
            width: 3,
            height: 1,
            runs: protocol::diff_runs(&f0, &f1),
            cursor: f1.cursor,
            cursor_visible: f1.cursor_visible,
            cursor_style: protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        display
            .paint_cells(
                &diff_cells(&diff, true),
                diff.cursor,
                diff.cursor_visible,
                false,
            )
            .unwrap();

        let got = protocol::frame_from_buffer(
            display.backend().buffer(),
            None,
            false,
            protocol::HostCursorStyle::default(),
        );
        assert_eq!(got.cells, f1.cells);
    }
}

#[cfg(test)]
mod paint_tests {
    use super::host_display::{
        diff_cells, frame_cells, host_terminal_shares_local_filesystem_with, ime_position,
        write_osc8, HostDisplay,
    };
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
        let mut display =
            HostDisplay::with_terminal(Terminal::new(TestBackend::new(8, 8)).unwrap(), true, false);
        let mut cells = vec![cell(" "); 64];
        let f0 = FrameData {
            width: 8,
            height: 8,
            cells: cells.clone(),
            hyperlinks: Vec::new(),
            cursor: Some((1, 4)),
            cursor_visible: true,
            cursor_style: protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        display
            .paint_cells(&frame_cells(&f0, true), f0.cursor, f0.cursor_visible, true)
            .unwrap();

        display
            .backend_mut()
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
            cursor_style: protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        let diff = FrameDiff {
            width: 8,
            height: 8,
            runs: protocol::diff_runs(&f0, &f1),
            cursor: Some((1, 4)),
            cursor_visible: true,
            cursor_style: protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        display
            .paint_cells(
                &diff_cells(&diff, true),
                diff.cursor,
                diff.cursor_visible,
                false,
            )
            .unwrap();

        assert_eq!(
            display.backend_mut().get_cursor_position().unwrap(),
            Position::new(1, 4)
        );
        assert!(display.backend().cursor_visible());
    }

    #[test]
    fn hidden_pty_cursor_does_not_show_a_luvus_caret() {
        let mut display =
            HostDisplay::with_terminal(Terminal::new(TestBackend::new(8, 8)).unwrap(), true, false);
        let mut cells = vec![cell(" "); 64];
        let f0 = FrameData {
            width: 8,
            height: 8,
            cells: cells.clone(),
            hyperlinks: Vec::new(),
            cursor: Some((1, 4)),
            cursor_visible: true,
            cursor_style: protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        display
            .paint_cells(&frame_cells(&f0, true), f0.cursor, f0.cursor_visible, true)
            .unwrap();
        assert!(display.backend().cursor_visible());

        display
            .backend_mut()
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
            cursor_style: protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        let diff = FrameDiff {
            width: 8,
            height: 8,
            runs: protocol::diff_runs(&f0, &f1),
            cursor: Some((1, 4)),
            cursor_visible: false,
            cursor_style: protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        display
            .paint_cells(
                &diff_cells(&diff, true),
                diff.cursor,
                diff.cursor_visible,
                false,
            )
            .unwrap();

        assert_eq!(
            display.backend_mut().get_cursor_position().unwrap(),
            Position::new(1, 4)
        );
        assert!(!display.backend().cursor_visible());
    }

    #[test]
    fn out_of_bounds_cursor_hides_caret() {
        let mut display =
            HostDisplay::with_terminal(Terminal::new(TestBackend::new(8, 8)).unwrap(), true, false);
        let cells = vec![cell(" "); 64];
        let f0 = FrameData {
            width: 8,
            height: 8,
            cells,
            hyperlinks: Vec::new(),
            cursor: Some((1, 4)),
            cursor_visible: true,
            cursor_style: protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        display
            .paint_cells(&frame_cells(&f0, true), f0.cursor, f0.cursor_visible, true)
            .unwrap();

        display
            .paint_cells(&[], Some((99, 99)), false, false)
            .unwrap();

        assert_eq!(
            display.backend_mut().get_cursor_position().unwrap(),
            Position::new(1, 4)
        );
        assert!(!display.backend().cursor_visible());
    }

    #[test]
    fn hidden_in_view_pty_parks_without_showing() {
        let mut display =
            HostDisplay::with_terminal(Terminal::new(TestBackend::new(8, 8)).unwrap(), true, false);
        let cells = vec![cell(" "); 64];
        let f0 = FrameData {
            width: 8,
            height: 8,
            cells,
            hyperlinks: Vec::new(),
            cursor: Some((3, 5)),
            cursor_visible: false,
            cursor_style: protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        display
            .paint_cells(&frame_cells(&f0, true), f0.cursor, f0.cursor_visible, true)
            .unwrap();

        assert_eq!(
            display.backend_mut().get_cursor_position().unwrap(),
            Position::new(3, 5)
        );
        assert!(!display.backend().cursor_visible());
    }

    #[test]
    fn tab_row_caret_stays_put_on_a_tall_screen() {
        assert_eq!(ime_position(Some((3, 0)), 80, 24), Some((3, 0)));
        assert_eq!(ime_position(Some((3, 1)), 80, 24), Some((3, 1)));
    }

    #[test]
    fn grok_prompt_caret_stays_put() {
        assert_eq!(ime_position(Some((4, 20)), 80, 24), Some((4, 20)));
    }
}
