//! Shared host terminal display, capabilities, handshake, cursor/mode
//! restoration, frame/diff blitting, and host effects for both the thin direct
//! client (`client.rs`) and the federated client shell (`federated.rs`).

use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};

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
use crate::sound::SoundSignal;
use crate::terminal::theme_probe::{ProbeResult, TerminalColors};

use super::graphics::HostPlacements;

/// Process-local terminal capabilities and cached host probe results, owned per
/// client session rather than in process-global statics.
#[derive(Clone, Default)]
pub(crate) struct HostCapabilities {
    inner: Arc<Mutex<HostCapabilitiesState>>,
}

#[derive(Default)]
struct HostCapabilitiesState {
    graphics_supported: bool,
    cell_fallback: Option<(u16, u16)>,
    colors_generation: u64,
    colors: Option<TerminalColors>,
}

impl HostCapabilities {
    pub(crate) fn remember_graphics_supported(&self, supported: bool) {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .graphics_supported = supported;
    }

    pub(crate) fn graphics_supported(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .graphics_supported
    }

    pub(crate) fn remember_cell_fallback(&self, size: Option<(u16, u16)>) {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .cell_fallback = size;
    }

    #[cfg(all(test, unix))]
    pub(crate) fn cell_fallback(&self) -> Option<(u16, u16)> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .cell_fallback
    }

    pub(crate) fn store_colors(&self, colors: Option<TerminalColors>) -> u64 {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        state.colors_generation = state.colors_generation.wrapping_add(1);
        state.colors = colors;
        state.colors_generation
    }

    pub(crate) fn colors(&self) -> Option<TerminalColors> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .colors
            .clone()
    }

    pub(crate) fn colors_with_generation(&self) -> (u64, Option<TerminalColors>) {
        let state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        (state.colors_generation, state.colors.clone())
    }

    pub(crate) fn resolved_cell_pixels(&self) -> (u16, u16) {
        if let Some(size) = reported_ioctl_cells() {
            return size;
        }
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .cell_fallback
            .unwrap_or((0, 0))
    }

    pub(crate) fn cell_pixels_message(&self) -> ClientMessage {
        let (cell_width_px, cell_height_px) = self.resolved_cell_pixels();
        ClientMessage::CellPixels {
            cell_width_px,
            cell_height_px,
        }
    }

    pub(crate) fn resize_message(&self, cols: u16, rows: u16) -> ClientMessage {
        let (cell_width_px, cell_height_px) = self.resolved_cell_pixels();
        ClientMessage::Resize {
            cols,
            rows,
            cell_width_px,
            cell_height_px,
        }
    }

    pub(crate) fn event_message(&self, event: Event) -> Option<ClientMessage> {
        self.event_message_with_image(event, crate::platform::clipboard_image)
    }

    pub(crate) fn event_message_with_image(
        &self,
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
                Some(self.resize_message(cols, rows))
            }
            Event::Paste(s) => Some(ClientMessage::Paste(s)),
            // Regained focus: the window may have moved or been repainted while
            // we were away, and luvus never saw it. Re-send the current size,
            // which the server treats as a forced full repaint.
            Event::FocusGained => crossterm::terminal::size()
                .ok()
                .map(|(cols, rows)| self.resize_message(cols, rows)),
            _ => None,
        }
    }
}

pub(crate) fn reported_ioctl_cells() -> Option<(u16, u16)> {
    let (width, height) = protocol::local_cell_pixels();
    (width > 0 && height > 0).then_some((width, height))
}

#[derive(Debug)]
struct HandshakeIoError(io::Error);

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

pub(crate) fn read_handshake_message<R: Read>(reader: &mut R) -> Result<ServerMessage> {
    protocol::read_message(reader).map_err(|error| HandshakeIoError(error).into())
}

pub(crate) fn read_welcome_message<R: Read>(reader: &mut R) -> Result<(u32, Option<String>)> {
    protocol::read_welcome_message(reader).map_err(|error| HandshakeIoError(error).into())
}

pub(crate) fn write_handshake_message<W: Write>(
    writer: &mut W,
    message: &ClientMessage,
) -> Result<()> {
    protocol::write_message(writer, message).map_err(|error| HandshakeIoError(error).into())
}

pub(crate) fn validate_welcome(
    server_protocol: u32,
    handshake_error: Option<String>,
) -> Result<()> {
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
            Err(anyhow!(
                "server: {error}\nAn older luvus server is likely still running — \
                 run `luvus server restart` to load this version (your session is saved)."
            ))
        }
        None if server_protocol == protocol::PROTOCOL_VERSION => Ok(()),
        None => {
            crate::logging::event(
                crate::logging::EventKind::ClientHandshakeRejected,
                &[
                    crate::logging::Field::Reason(crate::logging::Reason::VersionMismatch),
                    crate::logging::Field::ProtocolVersion(u64::from(server_protocol)),
                ],
            );
            Err(anyhow!(
                "server protocol {server_protocol} does not match client protocol {}\n\
                 Run `luvus server restart` to load this version (your session is saved).",
                protocol::PROTOCOL_VERSION
            ))
        }
    }
}

/// Probe hooks injected into the shared client handshake so production uses
/// `theme_probe` while tests supply deterministic responses.
pub(crate) struct HandshakeProbes<FC, FG, FS, FR> {
    pub(crate) probe_colors: FC,
    pub(crate) probe_graphics: FG,
    pub(crate) probe_cell_size: FS,
    pub(crate) request_graphics: FR,
}

impl
    HandshakeProbes<
        fn() -> ProbeResult,
        fn() -> (Option<bool>, Vec<Event>),
        fn() -> (Option<(u16, u16)>, Vec<Event>),
        fn() -> bool,
    >
{
    pub(crate) fn host() -> Self {
        Self {
            probe_colors: crate::terminal::theme_probe::probe,
            probe_graphics: crate::terminal::theme_probe::probe_kitty_graphics,
            probe_cell_size: crate::terminal::theme_probe::probe_host_cell_size,
            request_graphics: || {
                crate::terminal::theme_probe::request_kitty_graphics(&mut io::stdout())
                    .unwrap_or(false)
            },
        }
    }
}

pub(crate) struct HandshakeOutcome<T> {
    pub(crate) reader_state: T,
    pub(crate) pending: Vec<Event>,
    #[cfg(not(windows))]
    pub(crate) partial: crate::terminal::theme_probe::ColorAccumulator,
    pub(crate) delivered_color_generation: Option<u64>,
}

pub(crate) struct HandshakeRequest {
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    pub(crate) input_started: bool,
}

/// Executes the shared client handshake:
/// `Hello -> Welcome -> Ready -> on_ready -> TerminalColors -> HostGraphics -> CellPixels`.
///
/// `on_ready` runs immediately after `Ready` is read so the federated client
/// can start its background reader before sending negotiation metadata
/// (preventing a Windows named-pipe deadlock with the server's
/// `EndpointIdentity`), while the direct thin client simply returns its reader.
pub(crate) fn negotiate_session<R, W, T, FReady, FC, FG, FS, FR>(
    mut reader: R,
    writer: &mut W,
    request: HandshakeRequest,
    capabilities: &HostCapabilities,
    on_ready: FReady,
    probes: HandshakeProbes<FC, FG, FS, FR>,
) -> Result<HandshakeOutcome<T>>
where
    R: Read,
    W: Write,
    FReady: FnOnce(R) -> Result<T>,
    FC: FnOnce() -> ProbeResult,
    FG: FnOnce() -> (Option<bool>, Vec<Event>),
    FS: FnOnce() -> (Option<(u16, u16)>, Vec<Event>),
    FR: FnOnce() -> bool,
{
    let HandshakeRequest {
        cols,
        rows,
        input_started,
    } = request;
    write_handshake_message(
        writer,
        &ClientMessage::Hello {
            version: protocol::PROTOCOL_VERSION,
            cols,
            rows,
        },
    )?;
    let (server_protocol, handshake_error) = read_welcome_message(&mut reader)?;
    validate_welcome(server_protocol, handshake_error)?;
    let (probe_terminal, probe_graphics) = match read_handshake_message(&mut reader)? {
        ServerMessage::Ready {
            probe_terminal,
            probe_graphics,
        } => (probe_terminal, probe_graphics),
        _ => return Err(anyhow!("unexpected handshake negotiation")),
    };
    let reader_state = on_ready(reader)?;

    let mut pending = Vec::new();
    #[cfg(not(windows))]
    let mut partial = crate::terminal::theme_probe::ColorAccumulator::default();
    let mut delivered_color_generation = None;

    if probe_terminal && !input_started {
        let probe = (probes.probe_colors)();
        let generation = capabilities.store_colors(probe.colors.clone());
        protocol::write_message(writer, &ClientMessage::TerminalColors(probe.colors))?;
        delivered_color_generation = Some(generation);
        pending = probe.pending;
        #[cfg(not(windows))]
        {
            partial = probe.partial;
        }
    } else if probe_terminal {
        // The sole input reader already owns stdin after initial attach.
        let (generation, colors) = capabilities.colors_with_generation();
        protocol::write_message(writer, &ClientMessage::TerminalColors(colors))?;
        delivered_color_generation = Some(generation);
    }

    // Graphics off: never ask the terminal, exactly like a build without them.
    let graphics_supported = if probe_graphics && !input_started {
        let (graphics, extra) = (probes.probe_graphics)();
        let supported = graphics == Some(true);
        capabilities.remember_graphics_supported(supported);
        pending.extend(extra);
        if crate::terminal::kitty_graphics::cell_size_query_required(
            supported,
            reported_ioctl_cells(),
        ) {
            let (cells, extra) = (probes.probe_cell_size)();
            pending.extend(extra);
            capabilities.remember_cell_fallback(cells);
        }
        supported
    } else if probe_graphics {
        // The input reader owns stdin after the first attach. Ask once; the
        // answer arrives as input and reaches the server as `HostGraphics`.
        let _ = (probes.request_graphics)();
        capabilities.graphics_supported()
    } else {
        false
    };

    protocol::write_message(
        writer,
        &ClientMessage::HostGraphics {
            supported: graphics_supported,
        },
    )?;
    crate::logging::event(
        crate::logging::EventKind::ClientHandshake,
        &[
            crate::logging::Field::ProtocolVersion(u64::from(protocol::PROTOCOL_VERSION)),
            crate::logging::Field::Cols(u64::from(cols)),
            crate::logging::Field::Rows(u64::from(rows)),
        ],
    );

    // Cell pixels ride a post-handshake message, never `Hello`: both peers have
    // agreed on the protocol version, so this shape is safe to extend.
    protocol::write_message(writer, &capabilities.cell_pixels_message())?;

    Ok(HandshakeOutcome {
        reader_state,
        pending,
        #[cfg(not(windows))]
        partial,
        delivered_color_generation,
    })
}

pub(crate) enum ClientExit {
    Done,
    Detached,
    ServerStopped,
    SwitchSession(String),
}

/// Hand this thin client process to the same launch mode targeting another
/// logical session.
pub(crate) fn switch_session_process(name: &str) -> Result<()> {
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

pub(crate) fn switched_args(raw: &[String], name: &str) -> Vec<String> {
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

pub(crate) fn finish_client_exit(exit: ClientExit, selected_session: &str) -> Result<()> {
    match exit {
        ClientExit::Done => Ok(()),
        ClientExit::Detached => {
            crate::print_detached_status_for(
                crate::i18n::cli::Context::configured(),
                selected_session,
            );
            Ok(())
        }
        ClientExit::ServerStopped => {
            let context = crate::i18n::cli::Context::configured();
            let rows = [
                (context.text("status"), context.text("stopped")),
                (context.text("session"), selected_session),
            ];
            crate::cli::print_status_card("Luvus session", &rows);
            Ok(())
        }
        ClientExit::SwitchSession(name) => switch_session_process(&name),
    }
}

pub(crate) fn session_window_title(selected: &str) -> String {
    if selected == crate::session::DEFAULT_SESSION_NAME {
        match std::env::var("TERM_PROGRAM") {
            Ok(program) if program == "Apple_Terminal" => String::new(),
            _ => "luvus".to_string(),
        }
    } else {
        format!("luvus · {selected}")
    }
}

/// Begin/end a DEC 2026 synchronized update so a frame paints atomically (no
/// tearing). Terminals without it ignore the sequence.
pub(crate) fn sync_begin() {
    let mut out = io::stdout().lock();
    let _ = out.write_all(b"\x1b[?2026h");
    let _ = out.flush();
}

pub(crate) fn sync_end() {
    let mut out = io::stdout().lock();
    let _ = out.write_all(b"\x1b[?2026l");
    let _ = out.flush();
}

/// Build one ratatui `Cell` from wire fields (control chars -> space; 256-color
/// downsampling on non-truecolor terminals).
pub(crate) fn make_cell(sym: &str, fg: u32, bg: u32, mods: u16, truecolor: bool) -> Cell {
    let adjust = |c| if truecolor { c } else { protocol::to_256(c) };
    let s = if sym.chars().any(|c| c.is_control()) {
        " "
    } else {
        sym
    };
    let mut cell = Cell::default();
    cell.set_symbol(s);
    cell.set_fg(adjust(protocol::unpack(fg)));
    cell.set_bg(adjust(protocol::unpack(bg)));
    cell.modifier = protocol::unpack_mods(mods);
    cell
}

/// Every cell of a full frame as `(x, y, Cell)`.
pub(crate) fn frame_cells(frame: &FrameData, truecolor: bool) -> Vec<(u16, u16, Cell)> {
    frame
        .cells
        .iter()
        .enumerate()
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

/// Only the changed cells of a diff as `(x, y, Cell)`.
pub(crate) fn diff_cells(diff: &FrameDiff, truecolor: bool) -> Vec<(u16, u16, Cell)> {
    let w = diff.width as u32;
    let mut cells = Vec::new();
    for run in &diff.runs {
        for (k, sym) in run.symbols.iter().enumerate() {
            if sym.is_empty() {
                continue;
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
/// machine that owns the outer terminal.
pub(crate) fn host_terminal_shares_local_filesystem() -> bool {
    host_terminal_shares_local_filesystem_with(|key| std::env::var_os(key))
}

pub(crate) fn host_terminal_shares_local_filesystem_with(
    mut read_env: impl FnMut(&str) -> Option<std::ffi::OsString>,
) -> bool {
    let has_value =
        |value: Option<std::ffi::OsString>| value.is_some_and(|value| !value.is_empty());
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

    [
        "TERM_PROGRAM",
        "KITTY_WINDOW_ID",
        "VTE_VERSION",
        "KONSOLE_VERSION",
    ]
    .into_iter()
    .any(|key| has_value(read_env(key)))
}

pub(crate) fn write_osc8<W: Write>(
    writer: &mut W,
    uri: Option<&str>,
    allow_local_files: bool,
) -> io::Result<()> {
    writer.write_all(b"\x1b]8;;")?;
    if let Some(uri) = uri.filter(|uri| valid_host_hyperlink(uri, allow_local_files)) {
        writer.write_all(uri.as_bytes())?;
    }
    writer.write_all(b"\x1b\\")
}

/// Overlay sparse OSC 8 runs after the ordinary cell blit and before the final
/// cursor placement.
pub(crate) fn write_hyperlink_runs<B>(
    backend: &mut B,
    frame: &FrameData,
    truecolor: bool,
    allow_local_file_links: bool,
) -> io::Result<()>
where
    B: Backend<Error = io::Error> + Write,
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

/// Visible in-bounds pane cell.
pub(crate) fn ime_position(cursor: Option<(u16, u16)>, tw: u16, th: u16) -> Option<(u16, u16)> {
    cursor.filter(|(x, y)| *x < tw && *y < th)
}

/// Styles actually written to the host during this client session.
#[derive(Default)]
pub(crate) struct AppliedHostCursor {
    pub(crate) last: Option<protocol::HostCursorStyle>,
    /// A DECSCUSR other than CSI 0 q was written.
    pub(crate) shape_changed: bool,
    /// OSC 12 was written. OSC 112 on exit is not sent unless this is set.
    pub(crate) color_changed: bool,
}

pub(crate) fn write_host_graphics(out: &mut impl Write, graphics: &[u8]) -> io::Result<()> {
    if graphics.is_empty() {
        return Ok(());
    }
    out.write_all(graphics)
}

pub(crate) fn apply_host_cursor(
    out: &mut impl Write,
    style: protocol::HostCursorStyle,
    session: &mut AppliedHostCursor,
) -> io::Result<()> {
    if session.last == Some(style) {
        return Ok(());
    }
    let previous = session.last.replace(style);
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
pub(crate) fn restore_applied_host_cursor(
    out: &mut impl Write,
    session: &AppliedHostCursor,
) -> io::Result<()> {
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

/// Owns the real or test ratatui terminal, cursor style tracking, IME parking,
/// Kitty placement inventory, and DEC 2026 synchronized blitting.
pub(crate) struct HostDisplay<B: Backend> {
    terminal: Terminal<B>,
    truecolor: bool,
    last_cursor: Option<(u16, u16)>,
    cursor_visible: bool,
    host_cursor: AppliedHostCursor,
    host_placements: HostPlacements,
    sync_stdout: bool,
    #[cfg(windows)]
    windows_input_mode: Option<crate::terminal::host_input::WindowsInputModeGuard>,
}

impl HostDisplay<ratatui::backend::CrosstermBackend<io::Stdout>> {
    pub(crate) fn init_stdio() -> Self {
        let terminal: DefaultTerminal = ratatui::init();
        crate::install_tui_panic_hook();
        Self::with_terminal(terminal, protocol::truecolor_supported(), true)
    }

    pub(crate) fn enable_input_modes(&mut self, title: String, initial_attach: bool) {
        let _ = execute!(
            io::stdout(),
            EnableBracketedPaste,
            EnableMouseCapture,
            EnableFocusChange,
            crossterm::terminal::SetTitle(title)
        );
        #[cfg(windows)]
        if initial_attach {
            self.windows_input_mode = Some(crate::terminal::host_input::enable_input_mode());
        }
        if initial_attach {
            crate::push_key_protocol();
        }
    }

    pub(crate) fn restore_stdio(self) {
        #[cfg(windows)]
        drop(self.windows_input_mode);
        let _ = execute!(
            io::stdout(),
            crossterm::event::PopKeyboardEnhancementFlags,
            DisableFocusChange,
            DisableMouseCapture,
            DisableBracketedPaste
        );
        let _ = restore_applied_host_cursor(&mut io::stdout(), &self.host_cursor);
        ratatui::restore();
    }
}

impl<B: Backend> HostDisplay<B> {
    pub(crate) fn with_terminal(terminal: Terminal<B>, truecolor: bool, sync_stdout: bool) -> Self {
        Self {
            terminal,
            truecolor,
            last_cursor: None,
            cursor_visible: false,
            host_cursor: AppliedHostCursor::default(),
            host_placements: HostPlacements::default(),
            sync_stdout,
            #[cfg(windows)]
            windows_input_mode: None,
        }
    }

    pub(crate) fn truecolor(&self) -> bool {
        self.truecolor
    }

    pub(crate) fn last_cursor(&self) -> Option<(u16, u16)> {
        self.last_cursor
    }

    pub(crate) fn cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    pub(crate) fn reset_cursor_tracking(&mut self) {
        self.last_cursor = None;
    }

    #[cfg(test)]
    pub(crate) fn backend(&self) -> &B {
        self.terminal.backend()
    }

    #[cfg(test)]
    pub(crate) fn backend_mut(&mut self) -> &mut B {
        self.terminal.backend_mut()
    }

    #[cfg(test)]
    pub(crate) fn applied_cursor(&self) -> &AppliedHostCursor {
        &self.host_cursor
    }

    pub(crate) fn size(&self) -> Result<(u16, u16)>
    where
        B::Error: std::error::Error + Send + Sync + 'static,
    {
        let size = self.terminal.size()?;
        Ok((size.width, size.height))
    }

    /// Write `cells` directly to the backend without a full re-blit, park the
    /// hardware cursor, and flush.
    pub(crate) fn paint_cells(
        &mut self,
        cells: &[(u16, u16, Cell)],
        cursor: Option<(u16, u16)>,
        cursor_visible: bool,
        clear: bool,
    ) -> Result<()>
    where
        B::Error: std::error::Error + Send + Sync + 'static,
    {
        if self.sync_stdout {
            sync_begin();
        }
        let result = (|| {
            let size = self.terminal.size()?;
            let (tw, th) = (size.width, size.height);
            let backend = self.terminal.backend_mut();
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
            restore_host_cursor(
                backend,
                tw,
                th,
                cursor,
                cursor_visible,
                &mut self.last_cursor,
            )?;
            backend.flush()?;
            Ok(())
        })();
        if self.sync_stdout {
            sync_end();
        }
        result
    }
}

impl<B> HostDisplay<B>
where
    B: Backend<Error = io::Error> + Write,
{
    pub(crate) fn hide_placements(&mut self) -> Result<()> {
        self.host_placements.hide(self.terminal.backend_mut())?;
        Ok(())
    }

    pub(crate) fn paint_frame(
        &mut self,
        frame: &FrameData,
        allow_local_file_links: bool,
        clear_placements: bool,
        hide_placements_after: bool,
    ) -> Result<()> {
        if clear_placements {
            self.host_placements.hide(self.terminal.backend_mut())?;
            self.host_placements.reset();
        }
        let cells = frame_cells(frame, self.truecolor);
        let truecolor = self.truecolor;
        if self.sync_stdout {
            sync_begin();
        }
        let result = self
            .paint_styled_frame(
                &cells,
                frame.cursor,
                frame.cursor_visible,
                true,
                frame.cursor_style,
                |backend| {
                    write_hyperlink_runs(backend, frame, truecolor, allow_local_file_links)?;
                    write_host_graphics(backend, &frame.graphics)
                },
            )
            .and_then(|()| {
                self.host_placements.observe(&frame.graphics);
                if hide_placements_after {
                    self.host_placements.hide(self.terminal.backend_mut())?;
                }
                self.cursor_visible = frame.cursor_visible;
                Ok(())
            });
        if self.sync_stdout {
            sync_end();
        }
        result
    }

    pub(crate) fn paint_diff(
        &mut self,
        diff: &FrameDiff,
        hide_placements_after: bool,
    ) -> Result<()> {
        let cells = diff_cells(diff, self.truecolor);
        if self.sync_stdout {
            sync_begin();
        }
        let result = self
            .paint_styled_frame(
                &cells,
                diff.cursor,
                diff.cursor_visible,
                false,
                diff.cursor_style,
                |backend| write_host_graphics(backend, &diff.graphics),
            )
            .and_then(|()| {
                self.host_placements.observe(&diff.graphics);
                if hide_placements_after {
                    self.host_placements.hide(self.terminal.backend_mut())?;
                }
                self.cursor_visible = diff.cursor_visible;
                Ok(())
            });
        if self.sync_stdout {
            sync_end();
        }
        result
    }

    /// Hide, draw cells, run `overlay` while the cursor stays hidden, CUP to
    /// the final cell, then write DECSCUSR / OSC 12 only if shown.
    pub(crate) fn paint_styled_frame<F>(
        &mut self,
        cells: &[(u16, u16, Cell)],
        cursor: Option<(u16, u16)>,
        cursor_visible: bool,
        clear: bool,
        style: protocol::HostCursorStyle,
        overlay: F,
    ) -> Result<()>
    where
        F: FnOnce(&mut B) -> io::Result<()>,
    {
        let size = self.terminal.size()?;
        let (tw, th) = (size.width, size.height);
        let backend = self.terminal.backend_mut();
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
                self.last_cursor = Some((x, y));
                backend.set_cursor_position(Position::new(x, y))?;
                if cursor_visible {
                    apply_host_cursor(backend, style, &mut self.host_cursor)?;
                    backend.show_cursor()?;
                } else {
                    backend.hide_cursor()?;
                }
            }
            None => {
                if let Some((x, y)) = self.last_cursor {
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

/// Host-side effects triggered by server control messages.
#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) enum HostEffect {
    Notify(String),
    Sound(SoundSignal),
    Clipboard(String),
    OpenUrl(String),
}

pub(crate) fn apply_host_effect(
    effect: &HostEffect,
    completion: Arc<crate::clipboard::Completion>,
) {
    match effect {
        HostEffect::Notify(message) => crate::emit_notification(message),
        HostEffect::Sound(signal) => crate::emit_sound(*signal),
        HostEffect::Clipboard(text) => {
            crate::emit_clipboard_to(text, completion.clone());
            if let Some(message) = completion.take() {
                crate::emit_notification(message);
            }
        }
        HostEffect::OpenUrl(url) => crate::platform::open_url(url),
    }
}

pub(crate) fn apply_tracked_clipboard(
    text: &str,
    completion: Arc<crate::clipboard::Completion>,
    on_complete: impl FnOnce() + Send + 'static,
) {
    crate::emit_clipboard_tracked_to(text, completion.clone(), on_complete);
    if let Some(message) = completion.take() {
        crate::emit_notification(message);
    }
}

/// Handles `ServerMessage::ProbeHostGraphics` using the shared
/// `HostCapabilities` instance (no global statics).
pub(crate) fn probe_host_graphics_reply(capabilities: &HostCapabilities) -> Option<ClientMessage> {
    if crate::terminal::theme_probe::request_kitty_graphics(&mut io::stdout()).unwrap_or(false) {
        // A terminal that prints the unknown question as text is healed by a
        // full frame, as after regaining focus.
        crossterm::terminal::size()
            .ok()
            .map(|(cols, rows)| capabilities.resize_message(cols, rows))
    } else {
        Some(ClientMessage::HostGraphics {
            supported: capabilities.graphics_supported(),
        })
    }
}
