//! Binary client/server wire protocol (M2). Length-prefixed bincode frames.
//! The client streams input + size; the server streams rendered frames.
//! See docs/08 §1.

use std::io::{self, Read, Write};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyEvent, MouseEvent};
use ratatui::style::{Color, Modifier};
use serde::de::{DeserializeOwned, Error as _, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};

use crate::sound::SoundSignal;
use crate::terminal::theme_probe::TerminalColors;

/// 25 adds `ClientMessage::HostGraphics`, `Ready.probe_graphics`, and
/// `ServerMessage::ProbeHostGraphics`. 24 adds Kitty graphics bytes to
/// `FrameData` and `FrameDiff`. 23 adds `TerminalColors.palette_mask` so
/// unreported ANSI slots are not invented. `Hello` stays frozen; mismatched
/// peers still stop at Welcome.
pub const PROTOCOL_VERSION: u32 = 25;
/// v0.14.1 shipped protocol 17 with `Welcome` accidentally moved to enum
/// variant one. Its mismatch reply must use that released position.
const V0141_PROTOCOL_VERSION: u32 = 17;
const MAX_FRAME: usize = 64 * 1024 * 1024;

/// `ServerShutdown` reason for a deliberate stop: terminals exit.
pub const SHUTDOWN_STOPPED: &str = "server stopped";
/// `ServerShutdown` reason when a replacement server is being started.
pub const SHUTDOWN_RESTARTING: &str = "server restarting";
/// `ServerShutdown` reason for a termination signal.
pub const SHUTDOWN_TERMINATED: &str = "server terminated";

/// Whether a shutdown with `reason` may be followed by a replacement server.
/// Older servers send [`SHUTDOWN_STOPPED`] for every stop, so they keep the
/// old exit behavior.
pub fn shutdown_may_restart(reason: &str) -> bool {
    reason != SHUTDOWN_STOPPED
}

/// Local display cell size in pixels, or `(0, 0)` when the host does not report it.
pub fn local_cell_pixels() -> (u16, u16) {
    crate::platform::terminal_cell_pixels().unwrap_or((0, 0))
}

#[derive(Serialize, Deserialize, Clone)]
pub enum ClientMessage {
    /// **Frozen wire shape.** `Hello` is decoded *before* the version check, so a
    /// server must be able to read it from every client that ever shipped. bincode
    /// is not self-describing: adding a field here makes an older client's shorter
    /// frame fail to decode, and the server then cannot reply with the
    /// version-mismatch `Welcome` that tells the user to restart. Carry new
    /// per-client data in a post-handshake message such as [`ClientMessage::CellPixels`]
    /// instead, where both peers have already agreed on the protocol version.
    Hello {
        version: u32,
        cols: u16,
        rows: u16,
    },
    Key(KeyEvent),
    Mouse(MouseEvent),
    Paste(String),
    /// PNG bytes read from the display client's local clipboard after an
    /// explicit image-paste gesture. The server validates and stages them.
    ClipboardImage(#[serde(deserialize_with = "deserialize_clipboard_image")] Vec<u8>),
    Resize {
        cols: u16,
        rows: u16,
        cell_width_px: u16,
        cell_height_px: u16,
    },
    /// Negotiate whether this attached display owns a visible surface. A
    /// suspended remote endpoint remains connected but receives no frames,
    /// cursor, resize ownership, input, or interactive host effects.
    SurfaceInterest(SurfaceInterest),
    /// Advertise a machine-aware client and its legacy bounded-row hint. A
    /// capable server returns the complete native Workspaces dock geometry so
    /// the client can keep one owner-local navigation shell while endpoint
    /// content changes. Machine data itself never crosses into the server.
    ShellDockLayout(ShellDockLayout),
    ShellSidebars(ShellSidebars),
    /// Focus one workspace on the owner-local server before a machine-aware
    /// client switches its visible surface back from a remote endpoint.
    ShellWorkspaceFocus {
        workspace_id: String,
    },
    /// Ask the selected server to reopen its workspace picker after the
    /// owner-local remote-machine form switches back to the local tab.
    OpenWorkspacePicker,
    Detach,
    /// Response to [`ServerMessage::Ready`] when terminal colors were requested.
    TerminalColors(Option<TerminalColors>),
    /// Display geometry reported after the version-checked handshake.
    CellPixels {
        cell_width_px: u16,
        cell_height_px: u16,
    },
    /// Request a fresh candidate frame. The opaque ticket is echoed in the
    /// same frame envelope so an older queued frame cannot commit a switch.
    PrepareSurface {
        ticket: u64,
        cols: u16,
        rows: u16,
    },
    /// Open the native workspace menu on the active owning endpoint.
    ShellWorkspaceMenu {
        workspace_id: String,
        col: u16,
        row: u16,
    },
    /// Lightweight liveness check for a quiet persistent machine endpoint.
    HealthCheck {
        nonce: u64,
    },
    /// Native clipboard success for the exact copy sent to this attachment.
    ClipboardSucceeded {
        receipt: u64,
    },
    /// This display's one-pixel Kitty graphics query. `supported` is true only
    /// when the host answered OK. Silence and errors stay false, and the server
    /// then neither places images here nor acknowledges a child's `a=q`.
    HostGraphics {
        supported: bool,
    },
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
pub enum SurfaceInterest {
    Suspended,
    Prepared,
    Active,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ShellDockLayout {
    pub workspace_width: Option<u16>,
    pub owns_workspaces: bool,
    /// The machine-aware client composes the owner-local named-session chrome.
    /// Endpoint servers leave the complete slot blank and expose no hit target.
    pub owns_session_chrome: bool,
    pub rows: u16,
    pub leading: bool,
    pub indent_workspaces: bool,
}

/// Client-owned dock arrangement, independent of endpoint-owned file trees
/// and agent data. Revision fences late updates from a previous surface.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ShellSidebars {
    pub revision: u64,
    pub layout: crate::config::SidebarsConfig,
    /// Client-owned visibility for workspace paths in the combined Local and
    /// Machines tree. Keeping this beside sidebar geometry prevents endpoint
    /// configuration from making the same dock change shape after a switch.
    pub workspace_paths: bool,
}

fn deserialize_clipboard_image<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct ClipboardImageVisitor;

    impl<'de> Visitor<'de> for ClipboardImageVisitor {
        type Value = Vec<u8>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                formatter,
                "at most {} clipboard image bytes",
                crate::clipboard_image::MAX_PNG_BYTES
            )
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let length = sequence.size_hint().unwrap_or(0);
            if length > crate::clipboard_image::MAX_PNG_BYTES {
                return Err(A::Error::custom("clipboard image exceeds size limit"));
            }
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(length)
                .map_err(|_| A::Error::custom("clipboard image allocation failed"))?;
            while let Some(byte) = sequence.next_element()? {
                if bytes.len() == crate::clipboard_image::MAX_PNG_BYTES {
                    return Err(A::Error::custom("clipboard image exceeds size limit"));
                }
                bytes.push(byte);
            }
            Ok(bytes)
        }
    }

    deserializer.deserialize_seq(ClipboardImageVisitor)
}

#[derive(Serialize, Deserialize, Clone)]
pub enum ServerMessage {
    /// **Frozen wire position and shape.** `Welcome` is decoded before peers
    /// agree on a protocol version. Keep it as variant zero and carry new
    /// negotiation data in messages sent after a successful handshake.
    Welcome {
        version: u32,
        error: Option<String>,
    },
    ShellSidebars(ShellSidebars),
    /// A full frame — sent first, on resize, and to a freshly-attached client.
    Frame(FrameData),
    /// Only the cells that changed since the last frame (docs/18 — the wire-level
    /// diff that keeps remote attach over SSH cheap; also cuts local serialization).
    FrameDiff(FrameDiff),
    /// Ring the bell + raise a desktop notification on the client's terminal.
    Notify(String),
    /// Play the selected notification cue on the client.
    Sound(SoundSignal),
    /// Set the client's system clipboard (OSC 52) to this text — sent when a
    /// mouse selection finishes, so drag-to-select auto-copies.
    Clipboard(String),
    /// Open this URL in the client's browser (docs/58 — Ctrl+click a link in a
    /// pane). Client-side for the same reason the clipboard is: with `--remote`
    /// the server is on another machine, and the browser you want is the one in
    /// front of you.
    OpenUrl(String),
    /// Ask this display client to reconnect to another validated named session.
    /// It contains no socket path or command and is resolved by the client using
    /// the same local/remote session rules as process startup.
    SwitchSession {
        name: String,
    },
    /// Tell the client to detach (server keeps running).
    Detach,
    /// The server is exiting. `reason` is [`SHUTDOWN_STOPPED`] for a
    /// deliberate stop; any other reason means a replacement may follow.
    ServerShutdown {
        reason: String,
    },
    /// Completes negotiation after `Welcome`. Kept separate so a new client can
    /// still decode the version-mismatch reply from an older server.
    Ready {
        probe_terminal: bool,
        /// Kitty graphics are enabled, so the client asks its terminal whether
        /// it can draw images. While they are off the client never asks.
        probe_graphics: bool,
    },
    /// Exact client-owned Workspaces dock for the current viewport. `None`
    /// means the client must use its modal/mobile fallback.
    ShellDock(Option<ShellDockRect>),
    /// Bounded owner-local workspace metadata used only by a machine-aware
    /// client to keep local workspaces reachable while a remote surface is
    /// visible. Remote endpoints never receive this catalog.
    ShellWorkspaces(Vec<ShellWorkspace>),
    /// Ask a machine-aware thin client to open its owner-local selector. Plain
    /// clients ignore this optional shell action.
    OpenMachineSelector,
    /// Ask a machine-aware thin client to open its owner-local profile form.
    /// SSH destinations and profile data never enter the selected server.
    OpenMachineCreate {
        theme: MachineFormTheme,
        modal: ShellDockBlock,
    },
    PreparedFrame {
        ticket: u64,
        frame: FrameData,
    },
    /// Response to a client liveness check. It carries no application state.
    HealthCheck {
        nonce: u64,
    },
    /// Opaque identity for one running server process and selected session.
    /// Sent only after the version-checked handshake.
    EndpointIdentity {
        boot_id: u64,
        session: String,
    },
    /// The owner-local machine catalog committed a newer revision. This carries
    /// no profile data: machine-aware clients reload their own private catalog,
    /// while ordinary and remote endpoint clients never receive the message.
    MachineCatalogChanged {
        revision: u64,
    },
    /// A foreground copy whose native completion may show a success toast.
    ClipboardTracked {
        text: String,
        receipt: u64,
    },
    /// Kitty graphics were turned on after this client attached. It asks its
    /// terminal once and answers with `ClientMessage::HostGraphics`.
    ProbeHostGraphics,
}

/// The only historical pre-negotiation server shape that shipped with
/// `Welcome` outside variant zero. This decoder is shared by local, federated,
/// and SSH-backed clients so every attach path reports an actionable mismatch.
#[derive(Deserialize)]
enum WelcomeHandshakeMessage {
    Welcome { version: u32, error: Option<String> },
    V0141Welcome { version: u32, error: Option<String> },
}

#[allow(dead_code)]
#[derive(Serialize)]
enum V0141HandshakeMessage {
    ShellSidebars,
    Welcome { version: u32, error: Option<String> },
}

/// Decode the frozen variant-zero `Welcome` and the released v0.14.1
/// variant-one shape before the peers have agreed on a protocol version.
pub(crate) fn read_welcome_message<R: Read>(
    reader: &mut R,
) -> std::io::Result<(u32, Option<String>)> {
    let message: WelcomeHandshakeMessage = read_message(reader)?;
    Ok(match message {
        WelcomeHandshakeMessage::Welcome { version, error }
        | WelcomeHandshakeMessage::V0141Welcome { version, error } => (version, error),
    })
}

/// Write a protocol-mismatch response in the shape the peer can decode.
pub(crate) fn write_version_mismatch<W: Write>(
    writer: &mut W,
    peer_version: Option<u32>,
) -> std::io::Result<()> {
    let error = Some("protocol version mismatch".to_string());
    if peer_version == Some(V0141_PROTOCOL_VERSION) {
        write_message(
            writer,
            &V0141HandshakeMessage::Welcome {
                version: PROTOCOL_VERSION,
                error,
            },
        )
    } else {
        write_message(
            writer,
            &ServerMessage::Welcome {
                version: PROTOCOL_VERSION,
                error,
            },
        )
    }
}

/// Theme projection for the owner-local Remote Machine form. Keeping this
/// semantic and bounded lets the thin client match the selected server's
/// ordinary modal chrome without sending profile fields to that server.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
pub struct MachineFormTheme {
    pub surface: u32,
    pub border: u32,
    pub text: u32,
    pub subtext0: u32,
    pub subtext1: u32,
    pub accent: u32,
    pub accent_text: u32,
    pub divider: u32,
    pub rule: u32,
    pub error: u32,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShellDockRect {
    pub resize: Option<ShellResize>,
    /// Complete chrome interval reserved for the owner-local session control.
    /// Unlike the button itself, this does not shrink with a short label.
    pub session_slot: Option<ShellDockBlock>,
    /// Exact owner-server named-session button. A machine-aware client keeps
    /// this local control visible while a remote workspace owns pane content.
    pub session_button: Option<ShellDockBlock>,
    /// Exact server-owned popup rectangle overlapping the client-owned shell.
    /// The client neither paints nor accepts input inside this rectangle.
    pub overlay: Option<ShellDockBlock>,
    /// Whether the server's native overlay dims the content behind it. This is
    /// semantic state; the client must not infer modal treatment from pixels.
    pub overlay_dims_background: bool,
    pub workspace_focused: bool,
    pub workspace_modal: bool,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub show_paths: bool,
    pub normal_fg: u32,
    pub secondary_fg: u32,
    pub active_fg: u32,
    pub active_secondary_fg: u32,
    pub active_bg: u32,
    pub branch_fg: u32,
    pub chrome: MachineFormTheme,
}

impl ShellDockRect {
    /// The client samples the dock background at its top-left cell.
    pub(super) fn can_sample_background(&self) -> bool {
        !self.overlay_dims_background
            && !self
                .overlay
                .is_some_and(|overlay| overlay.contains(self.x, self.y))
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShellDockBlock {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl ShellDockBlock {
    pub(super) fn contains(&self, x: u16, y: u16) -> bool {
        x >= self.x
            && x < self.x.saturating_add(self.width)
            && y >= self.y
            && y < self.y.saturating_add(self.height)
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShellResize {
    pub left: bool,
    pub column: u16,
    pub top: u16,
    pub bottom: u16,
    pub origin: u16,
    pub maximum: u16,
}

#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
pub struct ShellWorkspace {
    pub dot: String,
    pub dot_color: u32,
    pub id: String,
    pub index: u16,
    pub name: String,
    pub cwd: String,
    pub branch: Option<String>,
    pub active: bool,
    pub selected: bool,
    pub nested: bool,
}

/// Hardware cursor appearance for the focused child.
///
/// `shape`: 0 block, 1 underline, 2 beam. `explicit` is false until the child
/// sends DECSCUSR or OSC 50; a steady block without it restores the host
/// default. `color` is `0xRRGGBB` when the child set OSC 12; `None` restores
/// the terminal color.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostCursorStyle {
    pub shape: u8,
    pub blinking: bool,
    pub color: Option<u32>,
    /// The child chose a style. `false` is CSI 0 q, not a steady block.
    pub explicit: bool,
}

impl HostCursorStyle {
    pub fn from_appearance(appearance: crate::terminal::vt::CursorAppearance) -> Self {
        let shape = match appearance.shape {
            crate::terminal::vt::CursorShape::Block => 0,
            crate::terminal::vt::CursorShape::Underline => 1,
            crate::terminal::vt::CursorShape::Beam => 2,
        };
        Self {
            shape,
            blinking: appearance.blinking,
            color: appearance.color,
            explicit: appearance.explicit,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub struct FrameData {
    pub width: u16,
    pub height: u16,
    /// Row-major, `width * height` cells.
    pub cells: Vec<CellData>,
    /// Sparse validated OSC 8 runs. Empty for the overwhelming majority of
    /// frames, so ordinary terminal traffic carries no per-cell link metadata.
    pub hyperlinks: Vec<FrameHyperlink>,
    pub cursor: Option<(u16, u16)>,
    /// When `cursor` is Some, whether the host caret should be shown. Hidden
    /// in-view PTY still parks IME (Pi `?25l` after CUP to its input marker).
    #[serde(default)]
    pub cursor_visible: bool,
    /// Focused pane's DECSCUSR / OSC 12 request. The client applies it to the
    /// one hardware cursor. Unset (`explicit == false`) is CSI 0 q; an explicit
    /// steady block is CSI 2 q.
    pub cursor_style: HostCursorStyle,
    /// Kitty graphics commands for this client's host terminal. Empty when the
    /// visible placements are unchanged. Never contains Unicode placeholders.
    #[serde(default)]
    pub graphics: Vec<u8>,
}

/// A sparse update sent instead of a full `FrameData` when the dimensions are
/// unchanged: a list of [`DiffRun`]s (contiguous, same-style changed cells) plus
/// the cursor. The run encoding shares one color/style across a stretch of text
/// (the classic run-based terminal-update technique), so a line of output costs
/// a couple of bytes per char, not the ~10 a per-cell diff would.
#[derive(Serialize, Deserialize, Clone)]
pub struct FrameDiff {
    pub width: u16,
    pub height: u16,
    pub runs: Vec<DiffRun>,
    pub cursor: Option<(u16, u16)>,
    #[serde(default)]
    pub cursor_visible: bool,
    pub cursor_style: HostCursorStyle,
    /// Kitty graphics delta for this client's host terminal.
    #[serde(default)]
    pub graphics: Vec<u8>,
}

/// A maximal run of adjacent changed cells that share `fg`/`bg`/`mods`. `symbols`
/// holds one entry per cell (kept separate, not concatenated, so grapheme/wide
/// cells survive the round-trip).
#[derive(Serialize, Deserialize, Clone)]
pub struct DiffRun {
    pub start: u32,
    pub fg: u32,
    pub bg: u32,
    pub mods: u16,
    pub symbols: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq)]
pub struct FrameHyperlink {
    pub start: u32,
    pub end: u32,
    pub uri: String,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct CellData {
    pub symbol: String,
    pub fg: u32,
    pub bg: u32,
    pub mods: u16,
}

/// Changed cells of `new` vs `old` (assumed same dimensions), coalesced into
/// same-style runs. The production path uses [`diff_buffer`] (which diffs a live
/// `Buffer` with no per-cell allocation); this `FrameData`-to-`FrameData` form
/// remains for round-trip tests of the diff/[`apply_diff`] wire encoding.
#[cfg(test)]
pub fn diff_runs(old: &FrameData, new: &FrameData) -> Vec<DiffRun> {
    let mut runs: Vec<DiffRun> = Vec::new();
    for (i, (a, b)) in old.cells.iter().zip(&new.cells).enumerate() {
        if a == b {
            continue;
        }
        let i = i as u32;
        // Extend the previous run if this cell is contiguous and same-style.
        if let Some(run) = runs.last_mut() {
            if run.start + run.symbols.len() as u32 == i
                && run.fg == b.fg
                && run.bg == b.bg
                && run.mods == b.mods
            {
                run.symbols.push(b.symbol.clone());
                continue;
            }
        }
        runs.push(DiffRun {
            start: i,
            fg: b.fg,
            bg: b.bg,
            mods: b.mods,
            symbols: vec![b.symbol.clone()],
        });
    }
    runs
}

/// Apply a `FrameDiff` to a full `FrameData` in place. The client no longer
/// reconstructs full frames (it writes changed cells straight to the terminal), so
/// this is now only a test helper for the diff/round-trip checks.
#[cfg(test)]
pub fn apply_diff(frame: &mut FrameData, diff: &FrameDiff) {
    frame.width = diff.width;
    frame.height = diff.height;
    frame.cursor = diff.cursor;
    frame.cursor_visible = diff.cursor_visible;
    frame.cursor_style = diff.cursor_style;
    for run in &diff.runs {
        for (k, sym) in run.symbols.iter().enumerate() {
            if let Some(slot) = frame.cells.get_mut(run.start as usize + k) {
                slot.symbol = sym.clone();
                slot.fg = run.fg;
                slot.bg = run.bg;
                slot.mods = run.mods;
            }
        }
    }
}

// ── framing ─────────────────────────────────────────────────────────────────

pub fn write_message<W: Write>(w: &mut W, msg: &impl Serialize) -> io::Result<()> {
    write_message_counted(w, msg).map(|_| ())
}

/// Write one framed message and return its exact wire length, including the
/// four-byte size prefix. This lets diagnostics count bytes without encoding a
/// rendered frame twice.
pub fn write_message_counted<W: Write>(w: &mut W, msg: &impl Serialize) -> io::Result<usize> {
    let bytes = bincode::serde::encode_to_vec(msg, bincode::config::standard())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    w.write_all(&(bytes.len() as u32).to_le_bytes())?;
    w.write_all(&bytes)?;
    w.flush()?;
    Ok(bytes.len().saturating_add(4))
}

pub fn read_message<R: Read, M: DeserializeOwned>(r: &mut R) -> io::Result<M> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    let config = bincode::config::standard().with_limit::<MAX_FRAME>();
    let (msg, _) = bincode::serde::decode_from_slice(&buf, config)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(msg)
}

// ── buffer ↔ frame ──────────────────────────────────────────────────────────

/// Is `sym` a double-width glyph (emoji / CJK)? Fast-paths the overwhelmingly
/// common single-byte ASCII cell so the per-cell serialization loop pays the
/// unicode-width lookup only for the rare multi-byte cell.
#[inline]
fn is_wide(sym: &str) -> bool {
    sym.len() > 1 && unicode_width::UnicodeWidthStr::width(sym) == 2
}

/// The symbol to put on the wire for a cell, given whether its left neighbour was
/// a wide glyph. A wide glyph spans two columns; the second is a **continuation**
/// that must print nothing (an empty symbol), because the client advances its
/// cursor one column per cell while the terminal advanced two for the glyph.
/// ratatui leaves that column as a space (`symbol: None`) plus an internal `skip`
/// flag we don't serialize, so without this the space blits over the glyph's
/// right half and shifts the row — the emoji glitch, here fixed for *every*
/// rendered surface (panes, modals, sidebars, the git tab, …), not just panes.
#[inline]
fn wire_symbol(raw: &str, prev_wide: bool) -> &str {
    if prev_wide {
        ""
    } else {
        raw
    }
}

pub fn frame_from_buffer(
    buf: &Buffer,
    cursor: Option<(u16, u16)>,
    cursor_visible: bool,
    cursor_style: HostCursorStyle,
) -> FrameData {
    let area = buf.area;
    let mut cells = Vec::with_capacity(area.width as usize * area.height as usize);
    for y in 0..area.height {
        let mut prev_wide = false;
        for x in 0..area.width {
            let c = &buf[(area.x + x, area.y + y)];
            let raw = c.symbol();
            cells.push(CellData {
                symbol: wire_symbol(raw, prev_wide).to_string(),
                fg: pack(c.fg),
                bg: pack(c.bg),
                mods: c.modifier.bits(),
            });
            prev_wide = is_wide(raw);
        }
    }
    FrameData {
        width: area.width,
        height: area.height,
        cells,
        hyperlinks: Vec::new(),
        cursor,
        cursor_visible: cursor.is_some() && cursor_visible,
        cursor_style,
        graphics: Vec::new(),
    }
}

/// Project sparse screen-coordinate link spans onto an already materialized
/// frame. The text and styling remain in `frame.cells`; links carry only their
/// bounds and target, keeping the wire bounded by span count.
pub fn frame_hyperlinks(
    frame: &FrameData,
    links: &[crate::app::RenderedHyperlink],
) -> Vec<FrameHyperlink> {
    let width = u32::from(frame.width);
    let height = u32::from(frame.height);
    let mut runs = Vec::<FrameHyperlink>::new();
    for link in links {
        let y = u32::from(link.y);
        if y >= height {
            continue;
        }
        let start_x = u32::from(link.start).min(width);
        let end_x = u32::from(link.end).min(width);
        if start_x < end_x {
            runs.push(FrameHyperlink {
                start: y * width + start_x,
                end: y * width + end_x,
                uri: link.uri.clone(),
            });
        }
    }
    runs
}

pub fn diff_intersects_hyperlinks(runs: &[DiffRun], hyperlinks: &[FrameHyperlink]) -> bool {
    let mut link_index = 0;
    for run in runs {
        let run_end = run.start.saturating_add(run.symbols.len() as u32);
        while hyperlinks
            .get(link_index)
            .is_some_and(|link| link.end <= run.start)
        {
            link_index += 1;
        }
        if hyperlinks
            .get(link_index)
            .is_some_and(|link| link.start < run_end)
        {
            return true;
        }
    }
    false
}

/// Diff the live ratatui `buf` against `prev` (the last sent frame) **in place**:
/// returns the changed-cell runs *and* updates `prev`'s cells to match. A frame then
/// costs one O(screen) comparison and allocates only for cells that actually changed
/// — not a full `Buffer::clone()` + a per-cell `String` via [`frame_from_buffer`]
/// every frame, which dominated server CPU (and so input latency) on large terminals
/// and at 60 fps. Assumes `buf` and `prev` share dimensions (the caller sends a full
/// frame on resize). Mirrors [`diff_runs`] but reads cells straight from the buffer.
pub fn diff_buffer(prev: &mut FrameData, buf: &Buffer) -> Vec<DiffRun> {
    let area = buf.area;
    let width = prev.width as u32;
    let mut runs: Vec<DiffRun> = Vec::new();
    for y in 0..area.height {
        let mut prev_wide = false;
        for x in 0..area.width {
            let c = &buf[(area.x + x, area.y + y)];
            let raw = c.symbol();
            // Blank a wide glyph's continuation column (see `wire_symbol`). Computed
            // before the bounds check so the wide-run accounting can't desync.
            let sym = wire_symbol(raw, prev_wide);
            prev_wide = is_wide(raw);
            let i = y as u32 * width + x as u32;
            let Some(slot) = prev.cells.get_mut(i as usize) else {
                continue;
            };
            let (fg, bg, mods) = (pack(c.fg), pack(c.bg), c.modifier.bits());
            if slot.fg == fg && slot.bg == bg && slot.mods == mods && slot.symbol == sym {
                continue; // unchanged — no allocation, no work
            }
            // Extend the previous run if contiguous + same style, else start one.
            match runs.last_mut() {
                Some(run)
                    if run.start + run.symbols.len() as u32 == i
                        && run.fg == fg
                        && run.bg == bg
                        && run.mods == mods =>
                {
                    run.symbols.push(sym.to_string());
                }
                _ => runs.push(DiffRun {
                    start: i,
                    fg,
                    bg,
                    mods,
                    symbols: vec![sym.to_string()],
                }),
            }
            // Update `prev` in place, reusing the existing String's allocation.
            slot.fg = fg;
            slot.bg = bg;
            slot.mods = mods;
            slot.symbol.clear();
            slot.symbol.push_str(sym);
        }
    }
    runs
}

pub fn pack(c: Color) -> u32 {
    let indexed = |i: u8| (1 << 24) | i as u32;
    match c {
        Color::Reset => 0,
        Color::Indexed(i) => indexed(i),
        Color::Rgb(r, g, b) => (2 << 24) | ((r as u32) << 16) | ((g as u32) << 8) | b as u32,
        Color::Black => indexed(0),
        Color::Red => indexed(1),
        Color::Green => indexed(2),
        Color::Yellow => indexed(3),
        Color::Blue => indexed(4),
        Color::Magenta => indexed(5),
        Color::Cyan => indexed(6),
        Color::Gray => indexed(7),
        Color::DarkGray => indexed(8),
        Color::LightRed => indexed(9),
        Color::LightGreen => indexed(10),
        Color::LightYellow => indexed(11),
        Color::LightBlue => indexed(12),
        Color::LightMagenta => indexed(13),
        Color::LightCyan => indexed(14),
        Color::White => indexed(15),
    }
}

pub fn unpack(u: u32) -> Color {
    match u >> 24 {
        1 => Color::Indexed((u & 0xff) as u8),
        2 => Color::Rgb(
            ((u >> 16) & 0xff) as u8,
            ((u >> 8) & 0xff) as u8,
            (u & 0xff) as u8,
        ),
        _ => Color::Reset,
    }
}

pub fn unpack_mods(bits: u16) -> Modifier {
    Modifier::from_bits_truncate(bits)
}

/// Whether this display client should preserve RGB colors.
pub fn truecolor_supported() -> bool {
    crate::terminal::color_depth::truecolor_supported()
}

/// Downsample an RGB color to the nearest xterm-256 index. Terminals without
/// truecolor use `38;5;n` rather than unsupported `38;2;r;g;b` sequences.
pub fn to_256(c: Color) -> Color {
    match c {
        Color::Rgb(r, g, b) => Color::Indexed(nearest_256(r, g, b)),
        other => other,
    }
}

fn nearest_256(r: u8, g: u8, b: u8) -> u8 {
    const LEVELS: [i32; 6] = [0, 95, 135, 175, 215, 255];
    let cube = |v: u8| -> (usize, i32) {
        let mut best = 0;
        let mut bd = i32::MAX;
        for (i, &l) in LEVELS.iter().enumerate() {
            let d = (v as i32 - l).abs();
            if d < bd {
                bd = d;
                best = i;
            }
        }
        (best, LEVELS[best])
    };
    let (ri, rv) = cube(r);
    let (gi, gv) = cube(g);
    let (bi, bv) = cube(b);
    let cube_idx = (16 + 36 * ri + 6 * gi + bi) as u8;
    let cube_dist = sq(r as i32 - rv) + sq(g as i32 - gv) + sq(b as i32 - bv);

    let gray_avg = (r as i32 + g as i32 + b as i32) / 3;
    let gi2 = ((gray_avg - 8).max(0) / 10).min(23);
    let gray_val = 8 + 10 * gi2;
    let gray_dist = sq(r as i32 - gray_val) + sq(g as i32 - gray_val) + sq(b as i32 - gray_val);

    if gray_dist < cube_dist {
        (232 + gi2) as u8
    } else {
        cube_idx
    }
}

fn sq(x: i32) -> i32 {
    x * x
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Hello` is decoded before the version check, so its encoded shape must stay
    /// byte-for-byte stable across releases. If this fails, an older client can no
    /// longer reach the version-mismatch `Welcome` that tells the user to restart —
    /// put the new field in a post-handshake message instead of `Hello`.
    #[test]
    fn hello_wire_shape_is_frozen() {
        let mut buf = Vec::new();
        write_message(
            &mut buf,
            &ClientMessage::Hello {
                version: 7,
                cols: 80,
                rows: 24,
            },
        )
        .unwrap();
        // 4-byte length prefix, then variant 0 followed by three varints.
        assert_eq!(buf, [4, 0, 0, 0, 0, 7, 80, 24], "Hello wire shape changed");
    }

    /// The reverse of the guarantee above: a peer that only knows the three frozen
    /// fields still decodes a current `Hello`, which is what lets an older server
    /// read the version and answer with a mismatch error instead of hanging up.
    #[test]
    fn frozen_hello_decodes_without_later_fields() {
        #[derive(Deserialize)]
        enum LegacyClientMessage {
            Hello { version: u32, cols: u16, rows: u16 },
        }

        let mut buf = Vec::new();
        write_message(
            &mut buf,
            &ClientMessage::Hello {
                version: PROTOCOL_VERSION,
                cols: 100,
                rows: 40,
            },
        )
        .unwrap();
        let LegacyClientMessage::Hello {
            version,
            cols,
            rows,
        } = read_message::<_, LegacyClientMessage>(&mut &buf[..]).unwrap();
        assert_eq!((version, cols, rows), (PROTOCOL_VERSION, 100, 40));
    }

    /// `Welcome` is the server half of the pre-version handshake. Both an old
    /// server reply and a current mismatch reply must remain decodable before
    /// either peer knows whether later messages are compatible.
    #[test]
    fn welcome_wire_shape_is_backward_decodable() {
        #[derive(Serialize, Deserialize)]
        enum LegacyServerMessage {
            Welcome { version: u32, error: Option<String> },
        }

        let mut old_reply = Vec::new();
        write_message(
            &mut old_reply,
            &LegacyServerMessage::Welcome {
                version: 5,
                error: Some("protocol version mismatch".into()),
            },
        )
        .unwrap();
        assert!(matches!(
            read_message::<_, ServerMessage>(&mut &old_reply[..]).unwrap(),
            ServerMessage::Welcome { version: 5, error: Some(error) }
                if error == "protocol version mismatch"
        ));

        let mut current_reply = Vec::new();
        write_message(
            &mut current_reply,
            &ServerMessage::Welcome {
                version: PROTOCOL_VERSION,
                error: Some("protocol version mismatch".into()),
            },
        )
        .unwrap();
        assert!(matches!(
            read_message::<_, LegacyServerMessage>(&mut &current_reply[..]).unwrap(),
            LegacyServerMessage::Welcome { version, error: Some(error) }
                if version == PROTOCOL_VERSION && error == "protocol version mismatch"
        ));
    }

    /// v0.14.1 moved `Welcome` to variant one. A current server must answer
    /// that released client in the shape it can decode, while retaining the
    /// frozen variant-zero shape for every other protocol generation.
    #[test]
    fn version_mismatch_reply_matches_the_requesting_client_wire_shape() {
        #[allow(dead_code)]
        #[derive(Deserialize)]
        enum V0141ServerMessage {
            ShellSidebars,
            Welcome { version: u32, error: Option<String> },
        }

        let mut v0141_reply = Vec::new();
        write_version_mismatch(&mut v0141_reply, Some(V0141_PROTOCOL_VERSION)).unwrap();
        assert!(matches!(
            read_message::<_, V0141ServerMessage>(&mut &v0141_reply[..]).unwrap(),
            V0141ServerMessage::Welcome { version, error: Some(error) }
                if version == PROTOCOL_VERSION && error == "protocol version mismatch"
        ));

        let mut frozen_reply = Vec::new();
        write_version_mismatch(&mut frozen_reply, Some(6)).unwrap();
        assert!(matches!(
            read_message::<_, ServerMessage>(&mut &frozen_reply[..]).unwrap(),
            ServerMessage::Welcome { version, error: Some(error) }
                if version == PROTOCOL_VERSION && error == "protocol version mismatch"
        ));
    }

    #[test]
    fn message_roundtrip() {
        let msg = ServerMessage::Frame(FrameData {
            width: 2,
            height: 1,
            cells: vec![
                CellData {
                    symbol: "x".into(),
                    fg: pack(Color::Rgb(1, 2, 3)),
                    bg: 0,
                    mods: 0,
                },
                CellData {
                    symbol: "y".into(),
                    fg: pack(Color::Indexed(5)),
                    bg: 0,
                    mods: 0,
                },
            ],
            hyperlinks: Vec::new(),
            cursor: Some((1, 0)),
            cursor_visible: true,
            cursor_style: HostCursorStyle::default(),
            graphics: Vec::new(),
        });
        let mut buf = Vec::new();
        write_message(&mut buf, &msg).unwrap();
        let back: ServerMessage = read_message(&mut &buf[..]).unwrap();
        match back {
            ServerMessage::Frame(f) => {
                assert_eq!(f.width, 2);
                assert_eq!(f.cells[0].symbol, "x");
                assert_eq!(unpack(f.cells[0].fg), Color::Rgb(1, 2, 3));
                assert_eq!(unpack(f.cells[1].fg), Color::Indexed(5));
                assert_eq!(f.cursor, Some((1, 0)));
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn machine_health_identity_and_overlay_roundtrip() {
        let mut bytes = Vec::new();
        write_message(&mut bytes, &ClientMessage::HealthCheck { nonce: 41 }).unwrap();
        assert!(matches!(
            read_message::<_, ClientMessage>(&mut &bytes[..]).unwrap(),
            ClientMessage::HealthCheck { nonce: 41 }
        ));

        bytes.clear();
        write_message(
            &mut bytes,
            &ServerMessage::EndpointIdentity {
                boot_id: 9,
                session: "review".into(),
            },
        )
        .unwrap();
        assert!(matches!(
            read_message::<_, ServerMessage>(&mut &bytes[..]).unwrap(),
            ServerMessage::EndpointIdentity { boot_id: 9, session } if session == "review"
        ));

        bytes.clear();
        write_message(
            &mut bytes,
            &ServerMessage::MachineCatalogChanged { revision: 12 },
        )
        .unwrap();
        assert!(matches!(
            read_message::<_, ServerMessage>(&mut &bytes[..]).unwrap(),
            ServerMessage::MachineCatalogChanged { revision: 12 }
        ));

        bytes.clear();
        let modal = ShellDockBlock {
            x: 12,
            y: 4,
            width: 76,
            height: 26,
        };
        write_message(
            &mut bytes,
            &ServerMessage::OpenMachineCreate {
                theme: MachineFormTheme {
                    surface: 0,
                    border: 1,
                    text: 2,
                    subtext0: 3,
                    subtext1: 4,
                    accent: 5,
                    accent_text: 6,
                    divider: 7,
                    rule: 8,
                    error: 9,
                },
                modal,
            },
        )
        .unwrap();
        assert!(matches!(
            read_message::<_, ServerMessage>(&mut &bytes[..]).unwrap(),
            ServerMessage::OpenMachineCreate { modal: decoded, .. } if decoded == modal
        ));

        bytes.clear();
        let mut shell_layout = crate::config::SidebarsConfig::default_layout();
        // The wire projection is produced by `Sidebars::to_config`, which
        // always preserves the last concrete Files side.
        shell_layout.files_side = Some(crate::app::Side::Left);
        let shell = ShellSidebars {
            revision: 4,
            layout: shell_layout,
            workspace_paths: false,
        };
        write_message(&mut bytes, &ClientMessage::ShellSidebars(shell.clone())).unwrap();
        assert!(matches!(
            read_message::<_, ClientMessage>(&mut &bytes[..]).unwrap(),
            ClientMessage::ShellSidebars(decoded) if decoded == shell
        ));

        let dock = ShellDockRect {
            resize: None,
            session_slot: Some(ShellDockBlock {
                x: 5,
                y: 0,
                width: 24,
                height: 1,
            }),
            session_button: Some(ShellDockBlock {
                x: 5,
                y: 0,
                width: 10,
                height: 1,
            }),
            overlay: Some(ShellDockBlock {
                x: 4,
                y: 3,
                width: 20,
                height: 8,
            }),
            overlay_dims_background: true,
            workspace_focused: false,
            workspace_modal: true,
            x: 0,
            y: 1,
            width: 30,
            height: 20,
            show_paths: false,
            normal_fg: 0,
            secondary_fg: 0,
            branch_fg: 0,
            active_fg: 0,
            active_secondary_fg: 0,
            active_bg: 0,
            chrome: MachineFormTheme {
                surface: 0,
                border: 0,
                text: 0,
                subtext0: 0,
                subtext1: 0,
                accent: 0,
                accent_text: 0,
                divider: 0,
                rule: 0,
                error: 0,
            },
        };
        bytes.clear();
        write_message(&mut bytes, &ServerMessage::ShellDock(Some(dock))).unwrap();
        assert!(matches!(
            read_message::<_, ServerMessage>(&mut &bytes[..]).unwrap(),
            ServerMessage::ShellDock(Some(decoded)) if decoded == dock
        ));
    }

    #[test]
    fn sound_signal_roundtrip_preserves_style_and_cue() {
        let signal = crate::sound::SoundSignal {
            cue: crate::sound::SoundCue::Blocked,
            style: crate::sound::SoundStyle::Pulse,
        };
        let mut bytes = Vec::new();
        write_message(&mut bytes, &ServerMessage::Sound(signal)).unwrap();
        assert!(matches!(
            read_message::<_, ServerMessage>(&mut &bytes[..]).unwrap(),
            ServerMessage::Sound(decoded) if decoded == signal
        ));
    }

    #[test]
    fn logical_session_switch_roundtrips_without_a_socket_path() {
        let mut bytes = Vec::new();
        write_message(
            &mut bytes,
            &ServerMessage::SwitchSession { name: "api".into() },
        )
        .unwrap();
        assert!(matches!(
            read_message::<_, ServerMessage>(&mut &bytes[..]).unwrap(),
            ServerMessage::SwitchSession { name } if name == "api"
        ));
    }

    #[test]
    fn clipboard_image_roundtrips_as_binary_png_data() {
        let png = crate::clipboard_image::encode_rgba_png(1, 1, |_, _| [1, 2, 3, 255])
            .expect("fixture PNG");
        let mut bytes = Vec::new();
        write_message(&mut bytes, &ClientMessage::ClipboardImage(png.clone())).unwrap();
        assert!(matches!(
            read_message::<_, ClientMessage>(&mut &bytes[..]).unwrap(),
            ClientMessage::ClipboardImage(decoded) if decoded == png
        ));
    }

    #[test]
    fn clipboard_image_rejects_an_oversized_declared_length_before_allocation() {
        let config = bincode::config::standard();
        let mut encoded =
            bincode::serde::encode_to_vec(ClientMessage::ClipboardImage(Vec::new()), config)
                .unwrap();
        assert_eq!(
            encoded.pop(),
            Some(0),
            "empty image ends with a zero length"
        );
        encoded.extend(
            bincode::serde::encode_to_vec(crate::clipboard_image::MAX_PNG_BYTES + 1, config)
                .unwrap(),
        );

        let mut frame = Vec::with_capacity(encoded.len() + 4);
        frame.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
        frame.extend_from_slice(&encoded);
        let error = match read_message::<_, ClientMessage>(&mut &frame[..]) {
            Ok(_) => panic!("oversized clipboard image length must be rejected"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error
            .to_string()
            .contains("clipboard image exceeds size limit"));
    }

    /// A wide glyph written through ratatui's own `set_string` (the path modals,
    /// the sidebar, the git tab, and every other chrome surface use) leaves its
    /// second column as a space (`symbol: None`). Serialization must blank that
    /// continuation so the client doesn't blit the space over the glyph's right
    /// half — the emoji-shift bug, previously fixed for panes only.
    #[test]
    fn wire_blanks_wide_glyph_continuation_from_ratatui_chrome() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use ratatui::style::Style;
        let mut buf = Buffer::empty(Rect::new(0, 0, 6, 1));
        buf.set_string(0, 0, "🔴X", Style::default());
        // Sanity: ratatui itself leaves a *space* in the continuation column.
        assert_eq!(
            buf[(1, 0)].symbol(),
            " ",
            "ratatui leaves a space, not empty"
        );

        // Full-frame serialization blanks it.
        let frame = frame_from_buffer(&buf, None, false, HostCursorStyle::default());
        assert_eq!(frame.cells[0].symbol, "🔴", "emoji at col 0");
        assert_eq!(
            frame.cells[1].symbol, "",
            "continuation blanked (was a space)"
        );
        assert_eq!(frame.cells[2].symbol, "X", "next glyph stays at col 2");

        // The per-frame diff path blanks it too, so a modal that repaints via
        // `diff_buffer` (the hot path) is fixed as well.
        let mut prev = frame_from_buffer(
            &Buffer::empty(Rect::new(0, 0, 6, 1)),
            None,
            false,
            HostCursorStyle::default(),
        );
        let runs = diff_buffer(&mut prev, &buf);
        let changed: Vec<&str> = runs
            .iter()
            .flat_map(|r| r.symbols.iter().map(String::as_str))
            .collect();
        assert!(
            changed.contains(&"🔴") && changed.contains(&"") && !changed.contains(&" "),
            "diff sends the emoji + an empty continuation, never a space: {changed:?}"
        );
    }

    #[test]
    fn diff_buffer_emits_changed_runs_and_updates_prev_in_place() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        let area = Rect::new(0, 0, 4, 2);
        // `prev` starts as the blank buffer.
        let mut prev = frame_from_buffer(
            &Buffer::empty(area),
            None,
            false,
            HostCursorStyle::default(),
        );
        // A buffer with two adjacent changed cells on row 0.
        let mut buf = Buffer::empty(area);
        buf[(1, 0)].set_symbol("a");
        buf[(2, 0)].set_symbol("b");

        let runs = diff_buffer(&mut prev, &buf);
        assert_eq!(runs.len(), 1, "adjacent same-style cells coalesce");
        assert_eq!(runs[0].start, 1);
        assert_eq!(runs[0].symbols, vec!["a".to_string(), "b".to_string()]);
        // `prev` was updated in place to equal the buffer.
        assert_eq!(
            prev.cells,
            frame_from_buffer(&buf, None, false, HostCursorStyle::default()).cells
        );
        // Diffing the same buffer again yields nothing (no spurious frames).
        assert!(diff_buffer(&mut prev, &buf).is_empty());
    }

    #[test]
    fn diff_and_apply_roundtrip() {
        let cell = |s: &str| CellData {
            symbol: s.into(),
            fg: 0,
            bg: 0,
            mods: 0,
        };
        let old = FrameData {
            width: 3,
            height: 1,
            cells: vec![cell("a"), cell("b"), cell("c")],
            hyperlinks: Vec::new(),
            cursor: Some((0, 0)),
            cursor_visible: true,
            cursor_style: HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        let mut new = old.clone();
        new.cells[1] = cell("X"); // one cell changed
        new.cursor = Some((1, 0));

        let runs = diff_runs(&old, &new);
        assert_eq!(runs.len(), 1, "one run for the single changed cell");
        assert_eq!(runs[0].start, 1);
        assert_eq!(runs[0].symbols, vec!["X".to_string()]);

        // Applying the diff to `old` reconstructs `new` exactly.
        let mut rebuilt = old.clone();
        apply_diff(
            &mut rebuilt,
            &FrameDiff {
                width: new.width,
                height: new.height,
                runs,
                cursor: new.cursor,
                cursor_visible: new.cursor_visible,
                cursor_style: HostCursorStyle::default(),
                graphics: Vec::new(),
            },
        );
        assert!(rebuilt == new, "diff reconstructs the new frame");
    }

    #[test]
    fn hyperlink_projection_preserves_mjs_target_and_can_be_removed() {
        let label = "server/scripts/reconcile.mjs";
        let cells = label
            .chars()
            .map(|character| CellData {
                symbol: character.to_string(),
                fg: 7,
                bg: 0,
                mods: 0,
            })
            .collect::<Vec<_>>();
        let frame = FrameData {
            width: cells.len() as u16,
            height: 1,
            cells,
            hyperlinks: Vec::new(),
            cursor: None,
            cursor_visible: false,
            cursor_style: HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        let links = [crate::app::RenderedHyperlink {
            pane: crate::ids::PaneId(7),
            y: 0,
            start: 0,
            end: frame.width,
            uri: "file:///repo/server/scripts/reconcile.mjs".into(),
        }];

        let projected = frame_hyperlinks(&frame, &links);
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].uri, links[0].uri);
        assert_eq!(projected[0].start, 0);
        assert_eq!(projected[0].end, label.len() as u32);

        assert!(frame_hyperlinks(&frame, &[]).is_empty());
    }

    #[test]
    fn hyperlink_intersection_detects_only_changed_link_cells() {
        let hyperlink = FrameHyperlink {
            start: 4,
            end: 8,
            uri: "file:///repo/server/task.mjs".into(),
        };
        let run = |start, symbols: &[&str]| DiffRun {
            start,
            fg: 7,
            bg: 0,
            mods: 0,
            symbols: symbols.iter().map(|symbol| (*symbol).into()).collect(),
        };

        assert!(!diff_intersects_hyperlinks(
            &[run(0, &["a", "b", "c", "d"])],
            std::slice::from_ref(&hyperlink)
        ));
        assert!(diff_intersects_hyperlinks(
            &[run(7, &["x"])],
            std::slice::from_ref(&hyperlink)
        ));
        assert!(!diff_intersects_hyperlinks(&[run(8, &["x"])], &[hyperlink]));
    }

    #[test]
    fn diff_coalesces_adjacent_same_style_into_one_run() {
        let c = |s: &str, fg: u32| CellData {
            symbol: s.into(),
            fg,
            bg: 0,
            mods: 0,
        };
        let old = FrameData {
            width: 5,
            height: 1,
            cells: vec![c(" ", 0), c(" ", 0), c(" ", 0), c(" ", 0), c(" ", 0)],
            hyperlinks: Vec::new(),
            cursor: None,
            cursor_visible: false,
            cursor_style: HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        let mut new = old.clone();
        // "hi" same color at 1..3, then a different-color "X" at 3.
        new.cells[1] = c("h", 7);
        new.cells[2] = c("i", 7);
        new.cells[3] = c("X", 9);
        let runs = diff_runs(&old, &new);
        assert_eq!(
            runs.len(),
            2,
            "same-style cells coalesce; a new style breaks"
        );
        assert_eq!(runs[0].start, 1);
        assert_eq!(runs[0].symbols, vec!["h".to_string(), "i".to_string()]);
        assert_eq!(runs[1].symbols, vec!["X".to_string()]);
    }

    #[test]
    fn client_reconstructs_a_frame_then_diff_stream_over_the_wire() {
        // Models exactly what a client receives: a full Frame, then a FrameDiff —
        // both serialized + deserialized, then applied like the client does.
        let cell = |s: &str, fg: u32| CellData {
            symbol: s.into(),
            fg,
            bg: 0,
            mods: 0,
        };
        let f1 = FrameData {
            width: 2,
            height: 2,
            cells: vec![cell("a", 1), cell("b", 2), cell("c", 3), cell("d", 4)],
            hyperlinks: Vec::new(),
            cursor: Some((0, 0)),
            cursor_visible: true,
            cursor_style: HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        let mut f2 = f1.clone();
        f2.cells[3] = cell("Z", 9);
        f2.cursor = Some((1, 1));

        // Server side: full frame, then a diff.
        let frame_msg = ServerMessage::Frame(f1.clone());
        let diff_msg = ServerMessage::FrameDiff(FrameDiff {
            width: f2.width,
            height: f2.height,
            runs: diff_runs(&f1, &f2),
            cursor: f2.cursor,
            cursor_visible: f2.cursor_visible,
            cursor_style: HostCursorStyle::default(),
            graphics: Vec::new(),
        });
        let mut wire = Vec::new();
        write_message(&mut wire, &frame_msg).unwrap();
        write_message(&mut wire, &diff_msg).unwrap();

        // Client side: read both, reconstruct.
        let mut r = &wire[..];
        let mut current = match read_message::<_, ServerMessage>(&mut r).unwrap() {
            ServerMessage::Frame(f) => f,
            _ => panic!("first message must be a full Frame"),
        };
        if let ServerMessage::FrameDiff(d) = read_message::<_, ServerMessage>(&mut r).unwrap() {
            apply_diff(&mut current, &d);
        } else {
            panic!("expected a FrameDiff");
        }
        assert!(current == f2, "client reconstructs f2 from Frame + Diff");
    }

    #[test]
    fn downsample_to_256() {
        // near-black → a dark index (grayscale or cube corner), always Indexed.
        match to_256(Color::Rgb(0x11, 0x11, 0x16)) {
            Color::Indexed(i) => assert!(!(16..232).contains(&i), "got {i}"),
            other => panic!("expected indexed, got {other:?}"),
        }
        assert!(matches!(
            to_256(Color::Rgb(0xe2, 0xb0, 0x6a)),
            Color::Indexed(_)
        ));
        // Already-indexed and reset pass through unchanged.
        assert_eq!(to_256(Color::Indexed(5)), Color::Indexed(5));
        assert_eq!(to_256(Color::Reset), Color::Reset);
    }
}

#[cfg(all(test, feature = "dev-tools"))]
mod size_probe {
    use super::*;
    use ratatui::style::Color;

    fn cell(s: &str, fg: Color) -> CellData {
        CellData {
            symbol: s.into(),
            fg: pack(fg),
            bg: pack(Color::Reset),
            mods: 0,
        }
    }
    fn full_frame(w: u16, h: u16) -> FrameData {
        let mut cells = Vec::new();
        for _ in 0..(w as usize * h as usize) {
            cells.push(cell(" ", Color::Reset));
        }
        FrameData {
            width: w,
            height: h,
            cells,
            hyperlinks: Vec::new(),
            cursor: Some((0, 0)),
            cursor_visible: true,
            cursor_style: HostCursorStyle::default(),
        }
    }
    fn ser(m: &ServerMessage) -> usize {
        let mut b = Vec::new();
        write_message(&mut b, m).unwrap();
        b.len()
    }

    /// Run with `cargo test --features dev-tools measure_wire_sizes -- --nocapture`.
    #[test]
    fn measure_wire_sizes() {
        let f0 = full_frame(120, 32);
        let full = ser(&ServerMessage::Frame(f0.clone()));
        // simulate typing one char
        let mut f1 = f0.clone();
        f1.cells[100] = cell("a", Color::Rgb(200, 255, 26));
        f1.cursor = Some((1, 0));
        let d1 = ser(&ServerMessage::FrameDiff(FrameDiff {
            width: 120,
            height: 32,
            runs: diff_runs(&f0, &f1),
            cursor: f1.cursor,
            cursor_visible: f1.cursor_visible,
            cursor_style: HostCursorStyle::default(),
        }));
        // simulate a line of output: 40 chars, same color
        let mut f2 = f0.clone();
        for i in 0..40 {
            f2.cells[200 + i] = cell("x", Color::Rgb(200, 255, 26));
        }
        let d2 = ser(&ServerMessage::FrameDiff(FrameDiff {
            width: 120,
            height: 32,
            runs: diff_runs(&f0, &f2),
            cursor: Some((40, 1)),
            cursor_visible: true,
            cursor_style: HostCursorStyle::default(),
        }));
        // a full-screen redraw of same-colored text (worst streaming case)
        let mut f3 = f0.clone();
        for c in f3.cells.iter_mut() {
            *c = cell("#", Color::Rgb(200, 255, 26));
        }
        let d3 = ser(&ServerMessage::FrameDiff(FrameDiff {
            width: 120,
            height: 32,
            runs: diff_runs(&f0, &f3),
            cursor: Some((0, 0)),
            cursor_visible: true,
            cursor_style: HostCursorStyle::default(),
        }));
        println!("FULL frame (120x32)      : {full} bytes");
        println!(
            "DIFF, 1 char typed       : {d1} bytes  ({}x smaller)",
            full / d1.max(1)
        );
        println!(
            "DIFF, 40-char line       : {d2} bytes  ({}x smaller)",
            full / d2.max(1)
        );
        println!(
            "DIFF, full-screen redraw : {d3} bytes  ({}x smaller)",
            full / d3.max(1)
        );
    }
}

#[cfg(test)]
mod shutdown_reason_tests {
    use super::*;

    #[test]
    fn only_a_deliberate_stop_ends_attached_terminals() {
        assert!(!shutdown_may_restart(SHUTDOWN_STOPPED));
        assert!(shutdown_may_restart(SHUTDOWN_RESTARTING));
        assert!(shutdown_may_restart(SHUTDOWN_TERMINATED));
    }
}
