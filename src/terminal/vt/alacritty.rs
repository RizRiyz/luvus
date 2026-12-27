//! `alacritty_terminal` implementation of `VtEngine`. Pure Rust — no Zig, no FFI.

use std::cell::Cell;
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term, TermDamage, TermMode};
use alacritty_terminal::vte::ansi::{
    Color as VtColor, CursorShape as VtCursorShape, NamedColor, Processor, Rgb,
};

use ratatui::style::{Color, Modifier};

use super::{
    AlignedRows, ClaudeComposerEvidence, CodexComposerRegion, Cursor, CursorAppearance,
    CursorShape, DamageCell, DamageHyperlink, DamageKind, DamageRow, DamageSnapshot,
    HistoryMetrics, LinkedCellVisitor, RenderCell, RetainedRowLayout, VtEngine, ALIGNED_WIDE_CELL,
};
use crate::terminal::appearance::PaneAppearance;
use crate::terminal::backend::{CaptureMode, CaptureResult};
use crate::terminal::keyboard::{KeyboardProtocol, KittyKeyboardFlags};
use crate::terminal::pty::{InputAction, InputSender};

#[derive(Default)]
struct TitleState {
    value: Option<String>,
    // Title chrome must be fully projected before terminal-only patching can
    // resume. Cleared only by a generation-matched damage acknowledgement.
    changed: bool,
    generation: u64,
}

type TitleSlot = Arc<Mutex<TitleState>>;

/// Latest OSC 52 store request from the child, drained by the app loop.
type ClipboardSlot = Arc<Mutex<Option<String>>>;

#[derive(Default)]
struct ProgramStatusSlotState {
    records: crate::terminal::program_status::ProgramStatusStore,
    changed: bool,
}

/// Bounded terminal metadata, reduced in wire order; App consumes a snapshot.
type ProgramStatusSlot = Arc<Mutex<ProgramStatusSlotState>>;

/// Receives terminal-generated responses (cursor reports, device attributes,
/// etc.) and forwards them back to the child via the shared write channel.
/// Also captures the window title (OSC 0/2) for agent detection.
#[derive(Clone)]
pub struct EventProxy {
    tx: InputSender,
    title: TitleSlot,
    clipboard: ClipboardSlot,
    program_status: ProgramStatusSlot,
    appearance: Arc<Mutex<PaneAppearance>>,
    child_colors: Arc<Mutex<ChildColors>>,
}

/// Colors the child set itself. A later host update must not replace these.
///
/// Updates arrive from the parser's `set_color` / `reset_color` calls, not from
/// OSC parameter enumeration. A query in the same sequence therefore cannot see
/// a setter the parser has not executed yet.
#[derive(Default)]
struct ChildColors {
    foreground: Option<[u8; 3]>,
    background: Option<[u8; 3]>,
    palette: [Option<[u8; 3]>; 16],
}

impl ChildColors {
    fn set(&mut self, index: usize, color: Option<[u8; 3]>) {
        match index {
            256 => self.foreground = color,
            257 => self.background = color,
            0..=15 => self.palette[index] = color,
            _ => {}
        }
    }

    fn get(&self, index: usize) -> Option<[u8; 3]> {
        match index {
            256 => self.foreground,
            257 => self.background,
            0..=15 => self.palette[index],
            _ => None,
        }
    }
}

#[cfg(test)]
fn parse_hash_rgb(value: &str) -> Option<[u8; 3]> {
    let hex = value.strip_prefix('#')?;
    if hex.is_empty()
        || hex.len() % 3 != 0
        || hex.len() > 12
        || !hex.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    let width = hex.len() / 3;
    let channel = |index| {
        let digits = &hex[index * width..(index + 1) * width];
        let value = u32::from_str_radix(digits, 16).ok()?;
        let max = (1u32 << (4 * width)) - 1;
        Some((255 * value / max) as u8)
    };
    Some([channel(0)?, channel(1)?, channel(2)?])
}

fn host_query_color(appearance: &PaneAppearance, index: usize) -> Option<[u8; 3]> {
    if index == NamedColor::Background as usize {
        return Some(appearance.background);
    }
    let host = appearance.host.as_ref()?;
    if index == NamedColor::Foreground as usize {
        return Some(host.foreground);
    }
    if index < 16 && host.palette_mask & (1 << index) != 0 {
        return Some(host.palette[index]);
    }
    None
}

impl EventListener for EventProxy {
    fn child_color(&self, index: usize, color: Option<Rgb>) {
        if let Ok(mut colors) = self.child_colors.lock() {
            colors.set(index, color.map(|color| [color.r, color.g, color.b]));
        }
    }

    fn send_event(&self, event: Event) {
        match event {
            Event::PtyWrite(text) => {
                let _ = self.tx.send(InputAction::Bytes(text.into_bytes()));
            }
            Event::ColorRequest(index, format) => {
                let child = self
                    .child_colors
                    .lock()
                    .ok()
                    .and_then(|colors| colors.get(index));
                let host = self
                    .appearance
                    .lock()
                    .ok()
                    .and_then(|appearance| host_query_color(&appearance, index));
                if let Some([r, g, b]) = child.or(host) {
                    let _ = self
                        .tx
                        .send(InputAction::Bytes(format(Rgb { r, g, b }).into_bytes()));
                }
            }
            Event::ColorSchemeRequest => {
                if let Ok(appearance) = self.appearance.lock() {
                    let _ = self
                        .tx
                        .send(InputAction::Bytes(appearance.scheme.dsr().to_vec()));
                }
            }
            Event::Title(t) => {
                if let Ok(mut g) = self.title.lock() {
                    if g.value.as_ref() != Some(&t) {
                        g.value = Some(t);
                        g.changed = true;
                        g.generation = g.generation.wrapping_add(1);
                    }
                }
            }
            Event::ResetTitle => {
                if let Ok(mut g) = self.title.lock() {
                    if g.value.take().is_some() {
                        g.changed = true;
                        g.generation = g.generation.wrapping_add(1);
                    }
                }
            }
            Event::ClipboardStore(_, text) => {
                if let Ok(mut pending) = self.clipboard.lock() {
                    *pending = Some(text);
                }
            }
            Event::ProgramStatusReset => {
                if let Ok(mut pending) = self.program_status.lock() {
                    if !pending.records.is_empty() {
                        pending.records.clear_all();
                        pending.changed = true;
                        self.tx.notify_program_status();
                    }
                }
            }
            Event::ProgramStatusPromptStart => {
                if let Ok(mut pending) = self.program_status.lock() {
                    // Leaving a result behind keeps its record but ends its
                    // authority, which the app must also hear about.
                    let before = pending.records.current_shape();
                    pending.records.prompt_start();
                    pending.changed |= before != pending.records.current_shape();
                    if pending.changed {
                        self.tx.notify_program_status();
                    }
                }
            }
            Event::ProgramStatusCommandStart => {
                if let Ok(mut pending) = self.program_status.lock() {
                    let before = pending.records.current_shape();
                    pending.records.command_start();
                    pending.changed |= before != pending.records.current_shape();
                    if pending.changed {
                        self.tx.notify_program_status();
                    }
                }
            }
            Event::ProgramStatus(body, bell_terminated) => {
                if body.as_slice() == b"?" {
                    let response = if bell_terminated {
                        b"\x1b]7501;?\x07".to_vec()
                    } else {
                        b"\x1b]7501;?\x1b\\".to_vec()
                    };
                    let _ = self.tx.send(InputAction::Bytes(response));
                } else if let Some(report) = crate::terminal::program_status::parse_report(&body) {
                    if let Ok(mut pending) = self.program_status.lock() {
                        pending.records.apply(report);
                        pending.changed = true;
                        self.tx.notify_program_status();
                    }
                }
            }
            // OSC 52 read would expose the host clipboard to untrusted pane apps.
            Event::ClipboardLoad(_, _) => {}
            _ => {}
        }
    }
}

/// A size descriptor for `Term::new` / `Term::resize`.
#[derive(Clone, Copy)]
struct Dims {
    cols: usize,
    rows: usize,
}

impl Dimensions for Dims {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

pub struct AlacrittyEngine {
    term: Term<EventProxy>,
    parser: Processor,
    title: TitleSlot,
    clipboard: ClipboardSlot,
    program_status: ProgramStatusSlot,
    response_tx: InputSender,
    appearance: Arc<Mutex<PaneAppearance>>,
    history_budget_bytes: usize,
    output_generation: u64,
    // One bounded summary, invalidated at every storage mutation boundary.
    // Output generation alone is insufficient: quiet packing changes storage.
    history_metrics_cache: Cell<Option<HistoryMetrics>>,
    history_maintenance_cursors: [usize; 2],
    history_maintenance_pending: bool,
    history_maintenance_full_scan: bool,
    damage_line_indices: Vec<u16>,
    damage_rows: Vec<DamageRow>,
    graphics: crate::terminal::kitty_graphics::PaneGraphics,
    host_draw: std::sync::Arc<std::sync::atomic::AtomicBool>,
    kitty_pipeline: Arc<crate::terminal::kitty_graphics::KittyPipeline>,
    kitty_generation: u64,
    /// VTE owns a partial escape/codepoint or sync that began before enable.
    kitty_handoff: bool,
    /// A command split by a graphics toggle finishes without a hidden-image
    /// marker; the marker returns at the next VTE ground state.
    hidden_image_marker_paused: bool,
    runtime_cells: Arc<crate::terminal::kitty_graphics::RuntimeCells>,
    /// Bytes and graphics commands held until CSI ?2026 l, in arrival order.
    sync_hold: Option<Vec<HeldPiece>>,
    sync_held_bytes: usize,
    plain_prefix: Vec<u8>,
    gc_grid: u8,
    gc_line: i32,
    gc_live: std::collections::HashSet<u64>,
    gc_active: bool,
    gc_cooldown: u8,
}

enum HeldPiece {
    Plain(Vec<u8>),
    Command(crate::terminal::kitty_graphics::ParsedCommand),
}

const BSU: &[u8] = b"\x1b[?2026h";
const ESU: &[u8] = b"\x1b[?2026l";
const SYNC_HOLD_LIMIT: usize = 2 * 1024 * 1024;

const MAX_PARTIAL_DAMAGE_ROWS: usize = 8;
const MAX_PARTIAL_DAMAGE_CELLS: usize = 2_048;

impl AlacrittyEngine {
    #[cfg(test)]
    pub fn new(
        cols: u16,
        rows: u16,
        resp_tx: impl Into<InputSender>,
        history_budget_bytes: usize,
    ) -> Self {
        Self::with_appearance(
            cols,
            rows,
            resp_tx,
            history_budget_bytes,
            PaneAppearance::default(),
        )
    }

    pub(crate) fn with_appearance(
        cols: u16,
        rows: u16,
        resp_tx: impl Into<InputSender>,
        history_budget_bytes: usize,
        initial_appearance: PaneAppearance,
    ) -> Self {
        let resp_tx = resp_tx.into();
        let dims = Dims {
            cols: cols.max(1) as usize,
            rows: rows.max(1) as usize,
        };
        let title: TitleSlot = Arc::new(Mutex::new(TitleState::default()));
        let clipboard: ClipboardSlot = Arc::new(Mutex::new(None));
        let program_status: ProgramStatusSlot =
            Arc::new(Mutex::new(ProgramStatusSlotState::default()));
        let appearance = Arc::new(Mutex::new(initial_appearance));
        let child_colors = Arc::new(Mutex::new(ChildColors::default()));
        let proxy = EventProxy {
            tx: resp_tx.clone(),
            title: title.clone(),
            clipboard: clipboard.clone(),
            program_status: program_status.clone(),
            appearance: appearance.clone(),
            child_colors,
        };
        // Alacritty retains history by rows, not bytes. Derive a conservative
        // capacity from Luvus's per-pane byte budget and current width. The
        // estimate deliberately overcharges each row; metrics identify it as an
        // estimate until an engine provides native byte accounting.
        let config = Config {
            scrolling_history: history_rows_for_budget(history_budget_bytes, cols),
            kitty_keyboard: true,
            ..Config::default()
        };
        let mut term = Term::new(config, &dims, proxy);
        term.set_deferred_history_maintenance(true);
        // VTE only sees a Kitty image command while graphics are off: the
        // graphics pipeline consumes them while the setting is on.
        term.set_hidden_image_marker(Some(crate::terminal::kitty_graphics::hidden_image_marker));
        let kitty_pipeline = crate::terminal::kitty_graphics::current_kitty_pipeline();
        let kitty_generation = kitty_pipeline.generation();
        AlacrittyEngine {
            term,
            parser: Processor::new(),
            title,
            clipboard,
            program_status,
            response_tx: resp_tx,
            appearance,
            history_budget_bytes,
            output_generation: 0,
            history_metrics_cache: Cell::new(None),
            history_maintenance_cursors: [0; 2],
            history_maintenance_pending: false,
            history_maintenance_full_scan: false,
            damage_line_indices: Vec::new(),
            damage_rows: Vec::new(),
            graphics: crate::terminal::kitty_graphics::PaneGraphics::default(),
            host_draw: crate::terminal::kitty_graphics::current_host_draw(),
            kitty_pipeline,
            kitty_generation,
            kitty_handoff: false,
            hidden_image_marker_paused: false,
            runtime_cells: crate::terminal::kitty_graphics::runtime_source(),
            sync_hold: None,
            sync_held_bytes: 0,
            plain_prefix: Vec::new(),
            gc_grid: 0,
            gc_line: 0,
            gc_live: std::collections::HashSet::new(),
            gc_active: false,
            gc_cooldown: 0,
        }
    }

    fn apply_history_budget(&mut self) {
        self.gc_active = false;
        self.gc_live.clear();
        self.history_maintenance_full_scan = true;
        self.history_maintenance_cursors = [0; 2];
        self.history_maintenance_pending = true;
        self.history_metrics_cache.set(None);
        self.term.set_options(Config {
            scrolling_history: history_rows_for_budget(
                self.history_budget_bytes,
                self.term.grid().columns() as u16,
            ),
            kitty_keyboard: true,
            ..Config::default()
        });
    }

    /// A solid full-width `─` line, as agents draw above and below their input.
    fn row_is_rail(&self, row: usize) -> bool {
        let grid = self.term.grid();
        let cols = grid.columns();
        let mut rails = 0;
        for col in 0..cols {
            match grid[Line(row as i32)][Column(col)].c {
                '─' => rails += 1,
                ' ' | '\0' => {}
                _ => return false,
            }
        }
        rails >= cols - 2
    }

    fn write_retained_row(&self, index: usize, output: &mut String) -> bool {
        let Ok(index) = i32::try_from(index) else {
            return false;
        };
        let grid = self.term.grid();
        let top = grid.topmost_line().0;
        let bottom = grid.bottommost_line().0;
        let line = top.saturating_add(index);
        if line > bottom {
            return false;
        }

        output.clear();
        let row = &grid[Line(line)];
        for column in 0..grid.columns() {
            let cell = &row[Column(column)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            output.push(if cell.c == '\0' { ' ' } else { cell.c });
            if let Some(zerowidth) = cell.zerowidth() {
                output.extend(zerowidth);
            }
        }
        let trimmed = output.trim_end().len();
        output.truncate(trimmed);
        true
    }

    fn retained_row_wraps(&self, index: usize) -> bool {
        let Ok(index) = i32::try_from(index) else {
            return false;
        };
        let grid = self.term.grid();
        let line = grid.topmost_line().0.saturating_add(index);
        if line > grid.bottommost_line().0 || grid.columns() == 0 {
            return false;
        }
        grid[Line(line)][Column(grid.columns() - 1)]
            .flags
            .contains(Flags::WRAPLINE)
    }

    fn retained_line(&self, index: usize) -> Option<Line> {
        let index = i32::try_from(index).ok()?;
        let grid = self.term.grid();
        let line = grid.topmost_line().0.saturating_add(index);
        (line <= grid.bottommost_line().0).then_some(Line(line))
    }

    fn append_plain_grid_row(&self, line: Line, output: &mut String, max_bytes: usize) -> bool {
        let grid = self.term.grid();
        let row = &grid[line];
        let last = (0..grid.columns())
            .rfind(|column| {
                let cell = &row[Column(*column)];
                !cell.flags.contains(Flags::WIDE_CHAR_SPACER) && cell.c != '\0' && cell.c != ' '
            })
            .map_or(0, |column| column + 1);
        let mut encoded = [0_u8; 4];
        for column in 0..last {
            let cell = &row[Column(column)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let character = if cell.c == '\0' { ' ' } else { cell.c };
            if (!character.is_control() || character == '\t')
                && !append_utf8_bounded(output, character.encode_utf8(&mut encoded), max_bytes)
            {
                return false;
            }
            if let Some(zerowidth) = cell.zerowidth() {
                for character in zerowidth.iter().copied().filter(|c| !c.is_control()) {
                    if !append_utf8_bounded(output, character.encode_utf8(&mut encoded), max_bytes)
                    {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn append_ansi_grid_row(&self, line: Line, output: &mut String, max_bytes: usize) -> bool {
        let grid = self.term.grid();
        let row = &grid[line];
        let last = (0..grid.columns())
            .rfind(|column| {
                let cell = &row[Column(*column)];
                !cell.flags.contains(Flags::WIDE_CHAR_SPACER) && cell.c != '\0' && cell.c != ' '
            })
            .map_or(0, |column| column + 1);
        let mut style = (Color::Reset, Color::Reset, Modifier::empty());
        // Always reserve room to reset a style we emit.
        let content_limit = max_bytes.saturating_sub(4);
        for column in 0..last {
            let cell = &row[Column(column)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let character = if cell.c == '\0' { ' ' } else { cell.c };
            if character.is_control() && character != '\t' {
                continue;
            }
            let next_style = (
                map_color(cell.fg),
                map_color(cell.bg),
                map_flags(cell.flags),
            );
            let style_code =
                (next_style != style).then(|| sgr(next_style.0, next_style.1, next_style.2));
            let mut symbol = character.to_string();
            if let Some(zerowidth) = cell.zerowidth() {
                symbol.extend(zerowidth.iter().copied().filter(|c| !c.is_control()));
            }
            let needed = style_code.as_ref().map_or(0, String::len) + symbol.len();
            if output.len().saturating_add(needed) > content_limit {
                if style != (Color::Reset, Color::Reset, Modifier::empty()) {
                    output.push_str("\x1b[0m");
                }
                return false;
            }
            if let Some(code) = style_code {
                output.push_str(&code);
                style = next_style;
            }
            output.push_str(&symbol);
        }
        if style != (Color::Reset, Color::Reset, Modifier::empty()) {
            output.push_str("\x1b[0m");
        }
        true
    }

    /// Count rendered Unicode scalars before `column`, using the same control
    /// and wide-cell rules as backend capture. The capture protocol reports a
    /// text offset rather than a terminal-cell coordinate so browser clients
    /// do not need to duplicate wcwidth or ANSI parsing rules.
    fn backend_row_chars_before(&self, line: Line, column: usize, ansi: bool) -> usize {
        let grid = self.term.grid();
        let row = &grid[line];
        let last = (0..grid.columns())
            .rfind(|column| {
                let cell = &row[Column(*column)];
                !cell.flags.contains(Flags::WIDE_CHAR_SPACER) && cell.c != '\0' && cell.c != ' '
            })
            .map_or(0, |column| column + 1);
        let end = column.min(last);
        let mut count = 0;
        for column in 0..end {
            let cell = &row[Column(column)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let character = if cell.c == '\0' { ' ' } else { cell.c };
            if character.is_control() && character != '\t' {
                if ansi {
                    continue;
                }
            } else {
                count += 1;
            }
            if let Some(zerowidth) = cell.zerowidth() {
                count += zerowidth
                    .iter()
                    .filter(|character| !character.is_control())
                    .count();
            }
        }
        count
    }

    /// Count blank terminal cells omitted from the normalized row immediately
    /// before the cursor. Captures intentionally trim those cells from their
    /// text, but stream clients need the distance to place a visual caret in
    /// the same input cell as the child terminal.
    fn backend_cursor_padding_cells(&self, line: Line, column: usize) -> usize {
        let grid = self.term.grid();
        let row = &grid[line];
        let last = (0..grid.columns())
            .rfind(|column| {
                let cell = &row[Column(*column)];
                cell.flags.contains(Flags::WIDE_CHAR_SPACER) || (cell.c != '\0' && cell.c != ' ')
            })
            .map_or(0, |column| column + 1);
        column.min(grid.columns()).saturating_sub(last)
    }
}

fn append_utf8_bounded(output: &mut String, text: &str, max_bytes: usize) -> bool {
    if output.len().saturating_add(text.len()) <= max_bytes {
        output.push_str(text);
        return true;
    }
    let remaining = max_bytes.saturating_sub(output.len());
    let mut end = remaining.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    output.push_str(&text[..end]);
    false
}

/// Conservative upper estimate for a retained terminal row. It includes more
/// than the measured fixed cell footprint plus allocator/row overhead, so the
/// Alacritty adapter stays below the selected history budget in ordinary use.
const HISTORY_CELL_BYTES: usize = 32;
const HISTORY_ROW_OVERHEAD_BYTES: usize = 512;

fn estimated_row_bytes(cols: usize) -> usize {
    cols.max(1)
        .saturating_mul(HISTORY_CELL_BYTES)
        .saturating_add(HISTORY_ROW_OVERHEAD_BYTES)
}

fn history_rows_for_budget(bytes: usize, cols: u16) -> usize {
    bytes
        .saturating_div(estimated_row_bytes(cols.max(1) as usize))
        .max(1)
}

impl VtEngine for AlacrittyEngine {
    fn advance(&mut self, bytes: &[u8]) {
        // If output interrupts a partial pass, its packed frontier is no longer
        // proof that all older rows are packed. Otherwise retain the O(1)
        // already-packed frontier fast path for ordinary quiet output.
        self.history_maintenance_full_scan |= self.history_maintenance_pending
            && self
                .history_maintenance_cursors
                .iter()
                .any(|cursor| *cursor > 0);
        self.history_maintenance_cursors = [0; 2];
        self.history_maintenance_pending = true;
        self.history_metrics_cache.set(None);
        self.reconcile_kitty_pipeline();
        if self.kitty_generation & 1 != 0 {
            self.ingest_child_output(bytes);
        } else {
            self.parser.advance(&mut self.term, bytes);
            self.resume_hidden_image_marker();
        }
        self.output_generation = self.output_generation.wrapping_add(1);
    }

    fn finish_output_batch(&mut self) {
        self.history_metrics_cache.set(None);
        while self.finish_output_batch_step() {}
    }

    fn finish_output_batch_step(&mut self) -> bool {
        if !self.history_maintenance_pending {
            if self.gc_active {
                self.collect_graphics_garbage();
            }
            return self.gc_active;
        }
        self.history_metrics_cache.set(None);
        self.history_maintenance_pending = self.term.finish_output_batch_step(
            &mut self.history_maintenance_cursors,
            self.history_maintenance_full_scan,
        );
        if !self.history_maintenance_pending {
            self.history_maintenance_full_scan = false;
            self.collect_graphics_garbage();
        }
        self.history_maintenance_pending || self.gc_active
    }

    fn history_maintenance_pending(&self) -> bool {
        self.history_maintenance_pending || self.gc_active
    }

    fn output_deadline(&self) -> Option<std::time::Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    fn expire_output(&mut self, now: std::time::Instant) -> bool {
        if self.output_deadline().is_none_or(|at| now < at) {
            return false;
        }
        // Use VTE's existing 150ms synchronized-update clock. Our hold keeps
        // commands ordered beside text; it does not own a second timer.
        self.gc_active = false;
        self.gc_live.clear();
        self.reconcile_kitty_pipeline();
        self.flush_sync(false);
        self.history_maintenance_pending = true;
        self.output_generation = self.output_generation.wrapping_add(1);
        true
    }

    fn output_generation(&self) -> u64 {
        self.output_generation
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        self.gc_active = false;
        self.gc_live.clear();
        self.term.resize(Dims {
            cols: cols.max(1) as usize,
            rows: rows.max(1) as usize,
        });
        self.apply_graphics_reflow();
        self.apply_history_budget();
    }

    fn cursor(&self) -> Cursor {
        let p = self.term.grid().cursor.point;
        let style = self.term.cursor_style();
        let shape = match style.shape {
            VtCursorShape::Underline => CursorShape::Underline,
            VtCursorShape::Beam => CursorShape::Beam,
            VtCursorShape::Hidden => CursorShape::Block,
            _ => CursorShape::Block,
        };
        let color = self.term.colors()[NamedColor::Cursor as usize]
            .map(|rgb| (u32::from(rgb.r) << 16) | (u32::from(rgb.g) << 8) | u32::from(rgb.b));
        Cursor {
            x: p.column.0 as u16,
            y: p.line.0.max(0) as u16,
            // Scrolled into history: the live cursor isn't in view, so hide it
            // rather than draw it over an old line.
            visible: self.term.mode().contains(TermMode::SHOW_CURSOR)
                && self.term.grid().display_offset() == 0
                && style.shape != VtCursorShape::Hidden,
            appearance: CursorAppearance {
                shape,
                blinking: style.blinking,
                color,
                explicit: self.term.requested_cursor_style().is_some(),
            },
        }
    }

    fn codex_composer_region(&self) -> Option<CodexComposerRegion> {
        let grid = self.term.grid();
        if grid.display_offset() != 0 {
            return None;
        }

        let rows = grid.screen_lines();
        let cols = grid.columns();
        if rows < 3 || cols < 4 {
            return None;
        }

        let cursor = grid.cursor.point.line.0.max(0) as usize;
        if cursor >= rows {
            return None;
        }
        let row_is_blank = |row: usize| {
            (0..cols).all(|col| {
                let c = grid[Line(row as i32)][Column(col)].c;
                c == '\0' || c == ' '
            })
        };
        let row_has_prompt =
            |row: usize| (0..cols.min(3)).any(|col| grid[Line(row as i32)][Column(col)].c == '›');

        let prompt = (cursor.saturating_sub(8)..=cursor)
            .rev()
            .find(|&row| row_has_prompt(row))?;
        let top = prompt.checked_sub(1)?;
        // Codex draws rails instead of blank padding rows when it cannot read
        // the terminal's background colour. Both edges must be the same kind.
        let ruled = self.row_is_rail(top);
        let row_is_edge = |row: usize| {
            if ruled {
                self.row_is_rail(row)
            } else {
                row_is_blank(row)
            }
        };
        if !row_is_edge(top) || (prompt..=cursor).any(|row| row_is_blank(row) || row_is_edge(row)) {
            return None;
        }

        let bottom_limit = (cursor + 8).min(rows - 1);
        let bottom = ((cursor + 1)..=bottom_limit).find(|&row| row_is_edge(row))?;
        Some(CodexComposerRegion {
            top: top as u16,
            bottom: bottom as u16,
        })
    }

    fn claude_composer_evidence(&self) -> ClaudeComposerEvidence {
        let grid = self.term.grid();
        if grid.display_offset() != 0 {
            return ClaudeComposerEvidence::Absent;
        }
        let rows = grid.screen_lines();
        let cols = grid.columns();
        if rows < 3 || cols < 8 {
            return ClaudeComposerEvidence::Absent;
        }
        let cursor = grid.cursor.point.line.0.max(0) as usize;
        if cursor >= rows {
            return ClaudeComposerEvidence::Absent;
        }

        // Claude's input is between two solid full-width rails. Its theme
        // picker also has a selected `❯` item, but not this live geometry.
        let row_has_prompt = |row: usize| {
            (0..cols.min(3)).any(|col| matches!(grid[Line(row as i32)][Column(col)].c, '❯' | '>'))
        };
        // Bound the search by the visible grid, not an arbitrary input height.
        // A typed divider is not an upper rail: the rail must be immediately
        // followed by Claude's prompt marker. Continue past divider text.
        let Some(top) = (0..cursor)
            .rev()
            .find(|&top| row_has_prompt(top + 1) && self.row_is_rail(top))
        else {
            return ClaudeComposerEvidence::Absent;
        };
        let prompt = top + 1;

        if !((cursor + 1)..rows).any(|row| self.row_is_rail(row)) {
            return ClaudeComposerEvidence::Absent;
        }

        // A rail between the prompt and cursor can be either the closing rail
        // of a stale compact composer or literal divider text inside a current
        // multiline input. Their VT cells are identical, so preserve the
        // ambiguity for a trusted Claude lifecycle event to resolve.
        if ((prompt + 1)..=cursor).any(|row| self.row_is_rail(row)) {
            ClaudeComposerEvidence::Ambiguous
        } else {
            ClaudeComposerEvidence::Ready
        }
    }

    fn opencode_composer_ready(&self) -> bool {
        let grid = self.term.grid();
        if grid.display_offset() != 0 || !self.term.mode().contains(TermMode::SHOW_CURSOR) {
            return false;
        }
        let rows = grid.screen_lines();
        let cols = grid.columns();
        if rows < 5 || cols < 16 {
            return false;
        }
        let cursor = grid.cursor.point;
        let row = cursor.line.0.max(0) as usize;
        let col = cursor.column.0;
        if row >= rows || col < 3 || col >= cols - 1 {
            return false;
        }
        let symbol = |row: usize, col: usize| grid[Line(row as i32)][Column(col)].c;

        // OpenCode draws a left rail beside the editable area and a wide
        // lower edge. The cursor must be *inside* that live box: a welcome
        // screen, old transcript, or partially painted frame is not enough.
        for rail in (0..col).rev() {
            if symbol(row, rail) != '┃' || col < rail + 2 {
                continue;
            }
            let mut top = row;
            while top > 0 && symbol(top - 1, rail) == '┃' {
                top -= 1;
            }
            let mut bottom = row;
            while bottom + 1 < rows && symbol(bottom + 1, rail) == '┃' {
                bottom += 1;
            }
            if bottom - top < 2 || bottom + 1 >= rows {
                continue;
            }
            let edge = bottom + 1;
            let underline = (rail + 1..cols)
                .take_while(|&col| symbol(edge, col) == '▀')
                .count();
            // A blank row can be an unfinished redraw, even when a transparent
            // theme would also render a blank edge. Fail closed without a
            // measured lower border, and keep the cursor inside that border.
            if symbol(edge, rail) == '╹' && underline >= 16 && col <= rail + underline {
                return true;
            }
        }
        false
    }

    fn for_each_cell(&self, f: &mut dyn FnMut(u16, u16, &str, RenderCell)) {
        // `display_iter` walks the *displayed* region, whose lines are *negative*
        // once scrolled into history (it starts at `Line(-display_offset)`).
        // Shift by the offset to get viewport rows `0..screen_lines`; dropping
        // the negative ones instead would blank the pane the further you scroll.
        let grid = self.term.grid();
        let offset = grid.display_offset() as i32;
        let rows = grid.screen_lines() as i32;
        // The symbol is `cell.c` plus any combining/VS16/ZWJ chars alacritty stores
        // as `zerowidth`. Emitting only `cell.c` dropped those, so `🖥️`/accents
        // rendered as a bare base glyph or a tofu box.
        //
        // Hot path (every visible cell, every frame): the overwhelmingly common
        // cell is a single char with no combining marks, so encode it straight into
        // a stack buffer and touch no heap at all — the same cost as the old
        // single-`char` path. Only a cell that actually carries `zerowidth` marks
        // spills into `combined`, a `String` allocated lazily (at most once, then
        // reused) and never touched otherwise. Zero allocation in the common case,
        // correctness in the rare one.
        let mut stack = [0u8; 4];
        let mut combined = String::new();
        for indexed in grid.display_iter() {
            let row = indexed.point.line.0 + offset;
            if !(0..rows).contains(&row) {
                continue;
            }
            let cell = indexed.cell;
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let sym: &str = match cell.zerowidth() {
                None => cell.c.encode_utf8(&mut stack),
                Some(zw) => {
                    combined.clear();
                    combined.push(cell.c);
                    combined.extend(zw.iter());
                    &combined
                }
            };
            f(
                row as u16,
                indexed.point.column.0 as u16,
                sym,
                RenderCell {
                    fg: map_color(cell.fg),
                    bg: map_color(cell.bg),
                    mods: map_flags(cell.flags),
                },
            );
        }
    }

    fn for_each_linked_cell(&self, f: &mut LinkedCellVisitor<'_>) {
        let grid = self.term.grid();
        let rows = grid.screen_lines() as i32;
        let offset = grid.display_offset() as i32;
        let mut stack = [0u8; 4];
        let mut combined = String::new();
        for indexed in grid.display_iter() {
            let row = indexed.point.line.0 + offset;
            if !(0..rows).contains(&row) {
                continue;
            }
            let cell = indexed.cell;
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let sym: &str = match cell.zerowidth() {
                None => cell.c.encode_utf8(&mut stack),
                Some(zw) => {
                    combined.clear();
                    combined.push(cell.c);
                    combined.extend(zw.iter());
                    &combined
                }
            };
            let hyperlink = cell.hyperlink();
            f(
                row as u16,
                indexed.point.column.0 as u16,
                sym,
                RenderCell {
                    fg: map_color(cell.fg),
                    bg: map_color(cell.bg),
                    mods: map_flags(cell.flags),
                },
                hyperlink.as_ref().map(|hyperlink| hyperlink.uri()),
            );
        }
    }

    fn damage_snapshot(&mut self) -> DamageSnapshot {
        self.damage_line_indices.clear();
        let mut kind = match self.term.damage() {
            TermDamage::Full => DamageKind::Full,
            TermDamage::Partial(lines) => {
                self.damage_line_indices
                    .extend(lines.map(|line| line.line as u16));
                DamageKind::Partial
            }
        };
        if self.title.lock().map_or(true, |title| title.changed) {
            kind = DamageKind::Full;
        }

        let cursor = self.cursor();
        let composer_region = self.codex_composer_region();
        let scroll_offset = self.term.grid().display_offset();
        let columns = self.term.grid().columns();
        let too_large = self.damage_line_indices.len() > MAX_PARTIAL_DAMAGE_ROWS
            || self.damage_line_indices.len().saturating_mul(columns) > MAX_PARTIAL_DAMAGE_CELLS;
        if kind == DamageKind::Full || too_large {
            return DamageSnapshot {
                generation: self.output_generation,
                kind: DamageKind::Full,
                cursor,
                composer_region,
                scroll_offset,
                rows: Vec::new(),
            };
        }

        let mut row_indices = std::mem::take(&mut self.damage_line_indices);
        let screen_lines = self.term.grid().screen_lines();
        row_indices.retain(|row| (*row as usize) < screen_lines);
        let grid = self.term.grid();
        let display_offset = grid.display_offset() as i32;
        let mut damaged_rows = std::mem::take(&mut self.damage_rows);
        while damaged_rows.len() < row_indices.len() {
            damaged_rows.push(DamageRow {
                row: 0,
                cells: Vec::with_capacity(columns),
                hyperlinks: Vec::new(),
            });
        }
        damaged_rows.truncate(row_indices.len());
        for (damaged_row, row) in damaged_rows.iter_mut().zip(row_indices.iter().copied()) {
            if row as usize >= grid.screen_lines() {
                continue;
            }
            damaged_row.row = row;
            damaged_row.hyperlinks.clear();
            let line = Line(row as i32 - display_offset);
            let mut used = 0;
            for column in 0..columns {
                let cell = &grid[line][Column(column)];
                if let Some(hyperlink) = cell.hyperlink() {
                    let uri = hyperlink.uri();
                    match damaged_row.hyperlinks.last_mut() {
                        Some(previous) if previous.end == column as u16 && previous.uri == uri => {
                            previous.end = previous.end.saturating_add(1);
                        }
                        _ => damaged_row.hyperlinks.push(DamageHyperlink {
                            start: column as u16,
                            end: (column as u16).saturating_add(1),
                            uri: uri.to_string(),
                        }),
                    }
                }
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                let style = RenderCell {
                    fg: map_color(cell.fg),
                    bg: map_color(cell.bg),
                    mods: map_flags(cell.flags),
                };
                if let Some(damage_cell) = damaged_row.cells.get_mut(used) {
                    damage_cell.column = column as u16;
                    damage_cell.character = cell.c;
                    damage_cell.zero_width.clear();
                    if let Some(zero_width) = cell.zerowidth() {
                        damage_cell.zero_width.extend(zero_width);
                    }
                    damage_cell.style = style;
                } else {
                    damaged_row.cells.push(DamageCell {
                        column: column as u16,
                        character: cell.c,
                        zero_width: cell.zerowidth().unwrap_or_default().to_vec(),
                        style,
                    });
                }
                used += 1;
            }
            damaged_row.cells.truncate(used);
        }
        row_indices.clear();
        self.damage_line_indices = row_indices;

        DamageSnapshot {
            generation: self.output_generation,
            kind: DamageKind::Partial,
            cursor,
            composer_region,
            scroll_offset,
            rows: damaged_rows,
        }
    }

    fn acknowledge_damage(&mut self, generation: u64) -> bool {
        if self.output_generation != generation {
            return false;
        }
        self.term.reset_damage();
        if let Ok(mut title) = self.title.lock() {
            title.changed = false;
        }
        true
    }

    fn recycle_damage_snapshot(&mut self, mut snapshot: DamageSnapshot) {
        if snapshot.kind != DamageKind::Partial
            || snapshot.rows.len() > MAX_PARTIAL_DAMAGE_ROWS
            || snapshot
                .rows
                .iter()
                .map(|row| row.cells.capacity())
                .sum::<usize>()
                > MAX_PARTIAL_DAMAGE_CELLS
        {
            return;
        }
        for row in &mut snapshot.rows {
            for cell in &mut row.cells {
                cell.zero_width.clear();
            }
            row.hyperlinks.clear();
        }
        self.damage_rows = snapshot.rows;
    }

    fn detection_text(&self, n: u16) -> String {
        // Index the grid by `Line` rather than using `display_iter()`: line
        // indexing is relative to the **live** screen (`Storage::compute_index`
        // ignores `display_offset`), while `display_iter` follows the user's
        // scrollback position. Agent state must describe what the agent is doing
        // *now*, not whatever the user happens to be looking at — scrollback
        // preserves the spinner/interrupt frames of earlier turns, so reading the
        // scrolled viewport made a quiet agent read as Working the moment you
        // scrolled up (docs/07).
        let grid = self.term.grid();
        let rows = grid.screen_lines();
        let cols = grid.columns();
        let start = rows.saturating_sub(n as usize);
        let mut out = String::new();
        for r in start..rows {
            let row = &grid[Line(r as i32)];
            let mut line = String::with_capacity(cols);
            for c in 0..cols {
                let cell = &row[Column(c)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                line.push(if cell.c == '\0' { ' ' } else { cell.c });
                if let Some(zerowidth) = cell.zerowidth() {
                    line.extend(zerowidth);
                }
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(line.trim_end());
        }
        out
    }

    fn detection_text_non_empty(&self, n: u16) -> String {
        let grid = self.term.grid();
        let rows = grid.screen_lines();
        let cols = grid.columns();
        let mut selected = Vec::with_capacity(usize::from(n).min(rows));
        for r in (0..rows).rev() {
            let row = &grid[Line(r as i32)];
            let mut line = String::with_capacity(cols);
            for c in 0..cols {
                let cell = &row[Column(c)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                line.push(if cell.c == '\0' { ' ' } else { cell.c });
                if let Some(zerowidth) = cell.zerowidth() {
                    line.extend(zerowidth);
                }
            }
            let line = line.trim_end();
            if line.is_empty() {
                continue;
            }
            selected.push(line.to_string());
            if selected.len() == usize::from(n) {
                break;
            }
        }
        selected.reverse();
        selected.join("\n")
    }

    #[cfg(test)]
    fn visible_rows(&self) -> Vec<String> {
        // Same offset shift as `for_each_cell` — these are the rows the user can
        // see, so a scrolled viewport reports the history text it is showing.
        let grid = self.term.grid();
        let rows = grid.screen_lines();
        let offset = grid.display_offset() as i32;
        let mut lines = vec![String::new(); rows];
        for indexed in grid.display_iter() {
            let r = indexed.point.line.0 + offset;
            if r < 0 || r as usize >= rows {
                continue;
            }
            if indexed.cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let c = indexed.cell.c;
            lines[r as usize].push(if c == '\0' { ' ' } else { c });
        }
        lines
    }

    fn screen_rows(&self) -> Vec<String> {
        // Index by `Line` rather than walking `display_iter`: line indexing is
        // relative to the live screen (`Storage::compute_index` ignores
        // `display_offset`), so this frame is what the child last painted, not
        // wherever the user has scrolled to. Same rule as `detection_text`.
        let grid = self.term.grid();
        let rows = grid.screen_lines();
        let cols = grid.columns();
        (0..rows)
            .map(|r| {
                let row = &grid[Line(r as i32)];
                let mut line = String::with_capacity(cols);
                for c in 0..cols {
                    let cell = &row[Column(c)];
                    if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                        continue;
                    }
                    line.push(if cell.c == '\0' { ' ' } else { cell.c });
                    if let Some(zerowidth) = cell.zerowidth() {
                        line.extend(zerowidth);
                    }
                }
                line
            })
            .collect()
    }

    fn visible_rows_aligned(&self) -> AlignedRows {
        // Identical to `visible_rows`, except a wide-char spacer cell is kept as
        // a non-text continuation marker instead of skipped. An actual blank must
        // remain distinguishable so word lookup does not split a CJK/emoji word
        // between the glyph and its second terminal cell.
        let grid = self.term.grid();
        let rows = grid.screen_lines();
        let offset = grid.display_offset() as i32;
        let mut lines = AlignedRows::new(rows);
        for indexed in grid.display_iter() {
            let r = indexed.point.line.0 + offset;
            if r < 0 || r as usize >= rows {
                continue;
            }
            let c = if indexed.cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                ALIGNED_WIDE_CELL
            } else if indexed.cell.c == '\0' {
                ' '
            } else {
                indexed.cell.c
            };
            let zero_width = if indexed.cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                None
            } else {
                indexed.cell.zerowidth()
            };
            if let Some(hyperlink) = indexed.cell.hyperlink() {
                lines.push_hyperlink_cell(
                    r as u16,
                    indexed.point.column.0 as u16,
                    hyperlink.id(),
                    hyperlink.uri(),
                );
            }
            lines.push_cell(r as u16, indexed.point.column.0 as u16, c, zero_width);
        }
        lines
    }

    fn backend_capture(
        &self,
        mode: CaptureMode,
        lines: usize,
        ansi: bool,
        max_bytes: usize,
    ) -> CaptureResult {
        let lines = lines.max(1);
        if mode == CaptureMode::Detection {
            let grid = self.term.grid();
            let rows = grid.screen_lines();
            let start = rows.saturating_sub(lines);
            let mut text = String::new();
            let mut count = 0;
            let mut complete = true;
            for row in start..rows {
                if count > 0 && !append_utf8_bounded(&mut text, "\n", max_bytes) {
                    complete = false;
                    break;
                }
                count += 1;
                if !self.append_plain_grid_row(Line(row as i32), &mut text, max_bytes) {
                    complete = false;
                    break;
                }
            }
            return CaptureResult {
                text,
                lines: count,
                truncated: !complete,
                cursor_offset: None,
                cursor_padding_cells: 0,
            };
        }

        let grid = self.term.grid();
        let cursor = self.cursor();
        let cursor_line = cursor
            .visible
            .then_some(grid.history_size() + cursor.y as usize);
        let mut output = String::new();
        let mut returned = 0;
        let mut truncated = false;
        let mut cursor_offset = None;
        let mut cursor_padding_cells = 0;
        let mut rendered_chars = 0usize;
        match mode {
            CaptureMode::Visible => {
                let rows = grid.screen_lines();
                let start = rows.saturating_sub(lines);
                for row in start..rows {
                    if returned > 0 && !append_utf8_bounded(&mut output, "\n", max_bytes) {
                        truncated = true;
                        break;
                    }
                    if returned > 0 {
                        rendered_chars += 1;
                    }
                    let candidate = (cursor.visible && row == cursor.y as usize).then(|| {
                        let line = Line(row as i32);
                        (
                            rendered_chars
                                + self.backend_row_chars_before(line, cursor.x as usize, ansi),
                            self.backend_cursor_padding_cells(line, cursor.x as usize),
                        )
                    });
                    let complete = if ansi {
                        self.append_ansi_grid_row(Line(row as i32), &mut output, max_bytes)
                    } else {
                        self.append_plain_grid_row(Line(row as i32), &mut output, max_bytes)
                    };
                    returned += 1;
                    if !complete {
                        truncated = true;
                        break;
                    }
                    if let Some((offset, padding_cells)) = candidate {
                        cursor_offset = Some(offset);
                        cursor_padding_cells = padding_cells;
                    }
                    rendered_chars +=
                        self.backend_row_chars_before(Line(row as i32), usize::MAX, ansi);
                }
            }
            CaptureMode::RecentUnwrapped => {
                let count = self.retained_row_count();
                let mut logical: Vec<Vec<usize>> = Vec::new();
                let mut current = Vec::new();
                let mut row = String::new();
                let mut inspected_bytes = 0usize;
                let max_inspected_rows = max_bytes
                    .saturating_div(std::mem::size_of::<usize>().max(1))
                    .max(1);
                let mut inspected_rows = 0usize;
                let mut trailing_empty = true;
                for index in (0..count).rev() {
                    let Some(line) = self.retained_line(index) else {
                        continue;
                    };
                    row.clear();
                    let remaining = max_bytes.saturating_sub(inspected_bytes);
                    let complete = self.append_plain_grid_row(line, &mut row, remaining);
                    if !complete || inspected_rows >= max_inspected_rows {
                        truncated = true;
                        if current.is_empty() {
                            current.push(index);
                        }
                        logical.push(std::mem::take(&mut current));
                        break;
                    }
                    inspected_rows += 1;
                    if trailing_empty
                        && cursor_line.is_some()
                        && row.is_empty()
                        && cursor_line != Some(index)
                    {
                        continue;
                    }
                    trailing_empty = false;
                    inspected_bytes = inspected_bytes.saturating_add(row.len());
                    current.push(index);
                    if index == 0 || !self.retained_row_wraps(index - 1) {
                        logical.push(std::mem::take(&mut current));
                        if logical.len() >= lines {
                            break;
                        }
                    }
                }
                logical.reverse();
                for mut physical_rows in logical {
                    if returned > 0 && !append_utf8_bounded(&mut output, "\n", max_bytes) {
                        truncated = true;
                        break;
                    }
                    if returned > 0 {
                        rendered_chars += 1;
                    }
                    physical_rows.reverse();
                    let mut complete = true;
                    let mut logical_chars = 0usize;
                    let mut candidate = None;
                    for index in physical_rows {
                        let Some(line) = self.retained_line(index) else {
                            continue;
                        };
                        if cursor_line == Some(index) {
                            candidate = Some((
                                rendered_chars
                                    + logical_chars
                                    + self.backend_row_chars_before(line, cursor.x as usize, ansi),
                                self.backend_cursor_padding_cells(line, cursor.x as usize),
                            ));
                        }
                        complete = if ansi {
                            self.append_ansi_grid_row(line, &mut output, max_bytes)
                        } else {
                            self.append_plain_grid_row(line, &mut output, max_bytes)
                        };
                        if !complete {
                            break;
                        }
                        logical_chars += self.backend_row_chars_before(line, usize::MAX, ansi);
                    }
                    returned += 1;
                    if !complete {
                        truncated = true;
                        break;
                    }
                    if let Some((offset, padding_cells)) = candidate {
                        cursor_offset = Some(offset);
                        cursor_padding_cells = padding_cells;
                    }
                    rendered_chars += logical_chars;
                }
            }
            CaptureMode::Detection => unreachable!(),
        }
        CaptureResult {
            text: output,
            lines: returned,
            truncated,
            cursor_offset,
            cursor_padding_cells,
        }
    }

    fn title(&self) -> Option<String> {
        self.title.lock().ok().and_then(|g| g.value.clone())
    }

    fn title_generation(&self) -> u64 {
        self.title.lock().map_or(0, |title| title.generation)
    }

    fn take_pending_clipboard(&mut self) -> Option<String> {
        self.clipboard
            .lock()
            .ok()
            .and_then(|mut pending| pending.take())
    }

    fn take_pending_program_status(
        &mut self,
    ) -> Option<crate::terminal::program_status::ProgramStatusStore> {
        self.response_tx.rearm_program_status();
        let mut pending = self.program_status.lock().ok()?;
        if !std::mem::take(&mut pending.changed) {
            return None;
        }
        Some(pending.records.clone())
    }

    fn program_status_state(&self) -> Option<crate::ui::theme::State> {
        self.program_status
            .lock()
            .ok()?
            .records
            .effective_projection()
            .map(|(state, _, _)| state)
    }

    fn program_status_revision(&self) -> u64 {
        self.program_status
            .lock()
            .map(|slot| slot.records.revision())
            .unwrap_or(0)
    }

    fn program_status_revision_before(&self, clock: std::time::Duration) -> Option<u64> {
        self.program_status
            .lock()
            .ok()?
            .records
            .revision_before(clock)
    }

    fn program_status_process_exited_through(&mut self, boundary: u64) {
        if let Ok(mut pending) = self.program_status.lock() {
            pending.records.clear_transient_through(boundary);
            pending.changed = true;
            self.response_tx.mark_program_status_pending();
        }
    }

    fn program_status_process_exited(&mut self) {
        if let Ok(mut pending) = self.program_status.lock() {
            pending.records.clear_transient();
            pending.changed = true;
            self.response_tx.mark_program_status_pending();
        }
    }

    #[cfg(test)]
    fn response_sender_for_test(&self) -> Option<InputSender> {
        Some(self.response_tx.clone())
    }

    fn set_history_budget(&mut self, bytes: usize) {
        // `set_options` funnels into `Grid::update_history`, which *shrinks* the
        // retained history when the limit drops — so lowering the setting frees
        // memory on existing panes instead of only applying to new ones.
        let shrinking = bytes < self.history_budget_bytes;
        self.history_budget_bytes = bytes;
        self.apply_history_budget();
        // A deliberate budget reduction is the right time to return spare rows
        // to the allocator. Normal PTY output keeps the small byte-capped cache.
        if shrinking {
            self.term.compact_history();
        }
    }

    fn scroll(&mut self, delta: i32) {
        if !self.term.mode().contains(TermMode::ALT_SCREEN) {
            self.term.scroll_display(Scroll::Delta(delta));
        }
    }

    fn scroll_to_top(&mut self) {
        if !self.term.mode().contains(TermMode::ALT_SCREEN) {
            self.term.scroll_display(Scroll::Top);
        }
    }

    fn scroll_to_bottom(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
    }

    fn scroll_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    fn history_len(&self) -> usize {
        // `Dimensions::history_size` = total_lines − screen_lines (the scrollback).
        self.term.grid().history_size()
    }

    fn history_metrics(&self) -> HistoryMetrics {
        if let Some(mut metrics) = self.history_metrics_cache.get() {
            // Viewport movement changes no allocation. Keep it live without
            // traversing history or invalidating the storage summary.
            metrics.offset = self.scroll_offset();
            return metrics;
        }
        let retained_rows = self.history_len();
        let retained_bytes =
            retained_rows.saturating_mul(estimated_row_bytes(self.term.grid().columns()));
        let storage = self.term.history_storage_metrics();
        let metrics = HistoryMetrics {
            offset: self.scroll_offset(),
            retained_rows,
            budget_bytes: self.history_budget_bytes,
            retained_bytes,
            estimated_grid_bytes: storage.estimated_bytes,
            cache_bytes: Some(storage.cache_bytes),
            compacted_rows: Some(self.term.compacted_history_rows()),
            allocated_cells: Some(storage.allocated_cells),
            packed_blocks: Some(storage.packed_blocks),
            packed_bytes: Some(storage.packed_block_bytes),
            packed_rows: Some(storage.packed_rows),
            dense_row_bytes: Some(storage.dense_cell_bytes),
            row_descriptor_bytes: Some(storage.row_descriptor_bytes),
            allocation_count: Some(storage.allocations),
            exact_bytes: false,
        };
        self.history_metrics_cache.set(Some(metrics));
        metrics
    }

    fn retained_row_count(&self) -> usize {
        self.term
            .grid()
            .history_size()
            .saturating_add(self.term.grid().screen_lines())
    }

    #[cfg(test)]
    fn retained_row_text(&self, index: usize) -> Option<String> {
        let mut output = String::with_capacity(self.term.grid().columns());
        self.write_retained_row(index, &mut output)
            .then_some(output)
    }

    fn try_for_each_retained_row(
        &self,
        f: &mut dyn FnMut(usize, &str) -> std::ops::ControlFlow<()>,
    ) {
        let mut output = String::with_capacity(self.term.grid().columns());
        for index in 0..self.retained_row_count() {
            if self.write_retained_row(index, &mut output) && f(index, &output).is_break() {
                break;
            }
        }
    }

    fn retained_selection_text(
        &self,
        ((start_row, start_col), (end_row, end_col)): ((usize, usize), (usize, usize)),
    ) -> Option<String> {
        if start_row > end_row {
            return None;
        }
        let last_column = self.term.grid().columns().checked_sub(1)?;
        let start = Point::new(
            self.retained_line(start_row)?,
            Column(start_col.min(last_column)),
        );
        let end = Point::new(
            self.retained_line(end_row)?,
            Column(end_col.min(last_column)),
        );

        // Alacritty owns the VT line-wrap metadata. Extract the complete range
        // once so soft wraps are rejoined while real line breaks are retained.
        Some(self.term.bounds_to_string(start, end))
    }

    fn retained_row_layout(&self, index: usize) -> Option<RetainedRowLayout> {
        let line = self.retained_line(index)?;
        let grid = self.term.grid();
        let row = &grid[line];
        let mut whitespace = Vec::with_capacity(grid.columns());
        let mut previous_whitespace = true;
        let mut last_content = None;

        for column in 0..grid.columns() {
            let cell = &row[Column(column)];
            let wide_spacer = cell.flags.contains(Flags::WIDE_CHAR_SPACER);
            let leading_spacer = cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER);
            let cell_whitespace = if wide_spacer {
                previous_whitespace
            } else if leading_spacer {
                false
            } else {
                cell.c == '\0' || cell.c.is_whitespace()
            };
            whitespace.push(cell_whitespace);

            let has_content = leading_spacer
                || (!wide_spacer && cell.c != '\0' && cell.c != ' ')
                || (wide_spacer && last_content == column.checked_sub(1));
            if has_content {
                last_content = Some(column);
            }
            if !wide_spacer && !leading_spacer {
                previous_whitespace = cell_whitespace;
            }
        }

        let has_text = last_content.is_some();
        whitespace.truncate(last_content.map_or(1, |column| column + 1));
        Some(RetainedRowLayout::new(whitespace, has_text))
    }

    fn scroll_to(&mut self, offset: usize) {
        if self.term.mode().contains(TermMode::ALT_SCREEN) {
            return;
        }
        let max = self.term.grid().history_size();
        let target = offset.min(max) as i32;
        let current = self.term.grid().display_offset() as i32;
        // `Scroll::Delta` is positive-scrolls-up (into history), matching `scroll`.
        self.term.scroll_display(Scroll::Delta(target - current));
    }

    fn alt_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    fn mouse_report(&self) -> bool {
        // MOUSE_MODE = REPORT_CLICK | MOUSE_MOTION | MOUSE_DRAG.
        self.term.mode().intersects(TermMode::MOUSE_MODE)
    }

    fn alternate_scroll(&self) -> bool {
        self.term.mode().contains(TermMode::ALTERNATE_SCROLL)
    }

    fn application_cursor(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    fn keyboard_protocol(&self) -> KeyboardProtocol {
        let mode = self.term.mode();
        let mut flags = KittyKeyboardFlags::empty();
        if mode.contains(TermMode::DISAMBIGUATE_ESC_CODES) {
            flags.insert(KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES);
        }
        if mode.contains(TermMode::REPORT_EVENT_TYPES) {
            flags.insert(KittyKeyboardFlags::REPORT_EVENT_TYPES);
        }
        if mode.contains(TermMode::REPORT_ALTERNATE_KEYS) {
            flags.insert(KittyKeyboardFlags::REPORT_ALTERNATE_KEYS);
        }
        if mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC) {
            flags.insert(KittyKeyboardFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES);
        }
        if mode.contains(TermMode::REPORT_ASSOCIATED_TEXT) {
            flags.insert(KittyKeyboardFlags::REPORT_ASSOCIATED_TEXT);
        }
        KeyboardProtocol::from_kitty_flags(flags)
    }

    fn mouse_drag(&self) -> bool {
        self.term
            .mode()
            .intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION)
    }

    fn mouse_motion(&self) -> bool {
        self.term.mode().contains(TermMode::MOUSE_MOTION)
    }

    fn sgr_mouse(&self) -> bool {
        self.term.mode().contains(TermMode::SGR_MOUSE)
    }

    fn bracketed_paste(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    fn set_appearance(&mut self, next: PaneAppearance) {
        let changed = self.appearance.lock().is_ok_and(|mut current| {
            let changed = *current != next;
            *current = next;
            changed
        });
        if changed && self.term.mode().contains(TermMode::REPORT_APPEARANCE) {
            let _ = self
                .response_tx
                .send(InputAction::Bytes(next.scheme.dsr().to_vec()));
        }
    }

    fn snapshot_ansi(&self) -> String {
        let grid = self.term.grid();
        let rows = grid.screen_lines();
        let cols = grid.columns();
        if rows == 0 || cols == 0 {
            return String::new();
        }
        // Logical nonnegative rows are the live screen, irrespective of the
        // user's scroll offset. Do not change that viewport to take a snapshot,
        // or allocate another grid just to serialize this bounded screen.
        let mut out = String::from("\x1b[2J\x1b[H");
        for ri in 0..rows {
            let row = &grid[Line(ri as i32)];
            let last = (0..cols).rfind(|&ci| {
                let cell = &row[Column(ci)];
                !cell.flags.contains(Flags::WIDE_CHAR_SPACER)
                    && (cell.c != ' ' && cell.c != '\0'
                        || cell.zerowidth().is_some_and(|chars| !chars.is_empty())
                        || map_color(cell.fg) != Color::Reset
                        || map_color(cell.bg) != Color::Reset
                        || !map_flags(cell.flags).is_empty())
            });
            let Some(last) = last else { continue };
            // Absolute rows avoid a pending autowrap at the right edge causing
            // the next row to scroll. Empty trailing rows need no replay bytes.
            out.push_str(&format!("\x1b[{};1H", ri + 1));
            let mut cur = (Color::Reset, Color::Reset, Modifier::empty());
            for ci in 0..=last {
                let cell = &row[Column(ci)];
                // The preceding wide character already advances two cells.
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                let style = (
                    map_color(cell.fg),
                    map_color(cell.bg),
                    map_flags(cell.flags),
                );
                if style != cur {
                    out.push_str(&sgr(style.0, style.1, style.2));
                    cur = style;
                }
                out.push(if cell.c == '\0' { ' ' } else { cell.c });
                if let Some(chars) = cell.zerowidth() {
                    out.extend(chars);
                }
            }
            out.push_str("\x1b[0m");
        }
        out
    }

    fn has_kitty_graphics(&self) -> bool {
        self.graphics.has_placements()
    }

    #[cfg(test)]
    fn host_graphics_ready(&self) -> bool {
        self.host_draw.load(std::sync::atomic::Ordering::Acquire)
    }

    #[cfg(test)]
    fn set_runtime_cell_pixels(&mut self, width: u16, height: u16) {
        self.runtime_cells.set(width, height);
    }

    fn retained_kitty_images(&self) -> Vec<(u32, u64)> {
        self.graphics.retained_images()
    }

    fn kitty_visible_placements(
        &self,
        cell_width_px: u16,
        cell_height_px: u16,
    ) -> Vec<crate::terminal::kitty_graphics::VisiblePlacement> {
        if !self.graphics.has_placements() {
            return Vec::new();
        }
        let grid = self.term.grid();
        let display_offset = grid.display_offset() as i32;
        // Recent history stays addressable. A tall image can start further
        // above the viewport than that, while its lower rows are still visible.
        let lookback = self
            .graphics
            .lookback_rows(u32::from(cell_width_px), u32::from(cell_height_px))
            .max(256);
        let (start, end) = crate::terminal::kitty_graphics::anchor_scan_range(
            grid.topmost_line().0,
            display_offset,
            grid.screen_lines() as i32,
            lookback,
        );
        let mut anchors = Vec::new();
        for line in start..end {
            let anchor = grid[Line(line)].graphics_anchor();
            if anchor != 0 {
                anchors.push((
                    anchor,
                    crate::terminal::kitty_graphics::viewport_line(line, display_offset),
                ));
            }
        }
        self.graphics.visible(
            &anchors,
            u32::from(cell_width_px),
            u32::from(cell_height_px),
            grid.display_offset() as u32,
        )
    }
}

impl AlacrittyEngine {
    fn reconcile_kitty_pipeline(&mut self) {
        let generation = self.kitty_pipeline.generation();
        if generation == self.kitty_generation {
            return;
        }
        self.kitty_generation = generation;
        self.gc_active = false;
        self.gc_live.clear();
        // Leave VTE's existing sync deadline armed. Hand the held text to its
        // buffer, but drop commands from the previous setting generation.
        if let Some(held) = self.sync_hold.take() {
            self.sync_held_bytes = 0;
            for piece in held {
                if let HeldPiece::Plain(bytes) = piece {
                    self.feed_terminal(&bytes);
                }
            }
        }
        let prefix = std::mem::take(&mut self.plain_prefix);
        self.feed_terminal(&prefix);
        let pending = self.graphics.abandon_stream();
        self.feed_terminal(&pending);
        self.kitty_handoff = !self.parser.is_ground();
        if self.kitty_handoff {
            self.hidden_image_marker_paused = true;
            self.term.set_hidden_image_marker(None);
        }
    }

    fn resume_hidden_image_marker(&mut self) {
        if self.hidden_image_marker_paused && self.parser.is_ground() {
            self.hidden_image_marker_paused = false;
            self.term.set_hidden_image_marker(Some(
                crate::terminal::kitty_graphics::hidden_image_marker,
            ));
        }
    }

    fn ingest_child_output(&mut self, mut bytes: &[u8]) {
        // A later read can move rows. Drop an in-progress anchor scan first.
        self.gc_active = false;
        self.gc_live.clear();
        if self
            .output_deadline()
            .is_some_and(|at| std::time::Instant::now() >= at)
        {
            let _ = self.expire_output(std::time::Instant::now());
            // Expiry also reconciles the setting in case it changed since
            // advance loaded the generation.
            if self.kitty_generation & 1 == 0 {
                self.parser.advance(&mut self.term, bytes);
                self.resume_hidden_image_marker();
                return;
            }
        }
        // A sync or partial VT sequence that started while disabled must
        // finish in VTE. Resume graphics processing at the first ground
        // boundary, including in the middle of this read.
        if self.kitty_handoff {
            while !self.parser.is_ground() {
                let Some((byte, rest)) = bytes.split_first() else {
                    return;
                };
                self.feed_terminal(std::slice::from_ref(byte));
                bytes = rest;
            }
            self.kitty_handoff = false;
            self.resume_hidden_image_marker();
        }
        if self.sync_hold.is_none()
            && self.plain_prefix.is_empty()
            && !self.graphics.parser_holds_text()
            && !crate::terminal::kitty_graphics::chunk_needs_graphics_path(bytes)
        {
            let tail = crate::terminal::kitty_graphics::trailing_graphics_prefix(bytes);
            self.feed_terminal(&bytes[..bytes.len() - tail]);
            let suffix = &bytes[bytes.len() - tail..];
            if matches!(suffix, b"\x1b" | b"\x1b_") {
                // The undecided APC introducer belongs to GraphicsParser,
                // not the downstream sync-marker scanner.
                let events = self.graphics.drain(suffix);
                debug_assert!(events.is_empty());
            } else {
                self.plain_prefix.extend_from_slice(suffix);
            }
            return;
        }
        // Output may move/reset rows. Never commit a mixed-generation scan.
        self.gc_active = false;
        self.gc_live.clear();
        self.graphics
            .set_queries_enabled(self.host_draw.load(std::sync::atomic::Ordering::Acquire));
        let events = self.graphics.drain(bytes);
        for event in events {
            match event {
                crate::terminal::kitty_graphics::StreamEvent::Plain(plain) => {
                    self.push_plain(plain);
                }
                crate::terminal::kitty_graphics::StreamEvent::Command(command) => {
                    self.push_command(command)
                }
            }
        }
    }

    /// Recognize sync markers before holding text so nested markers can never
    /// restart VTE while replaying cursor moves beside graphics commands.
    fn push_plain(&mut self, mut chunk: Vec<u8>) {
        if !self.plain_prefix.is_empty() {
            let mut prefix = std::mem::take(&mut self.plain_prefix);
            prefix.append(&mut chunk);
            chunk = prefix;
        }
        let mut start = 0;
        let mut i = 0;
        while i < chunk.len() {
            let begin = chunk[i..].starts_with(BSU);
            let end = chunk[i..].starts_with(ESU);
            if begin || end {
                self.push_sync_text(chunk[start..i].to_vec());
                if begin {
                    // A nested BSU refreshes the existing VTE 150ms deadline,
                    // but never feeds held cursor/text into VTE's own buffer.
                    if self.sync_hold.is_some() {
                        self.parser.stop_sync(&mut self.term);
                    }
                    self.feed_terminal(BSU);
                    if self.output_deadline().is_some() {
                        self.sync_hold.get_or_insert_with(Vec::new);
                    }
                } else if self.sync_hold.is_some() {
                    self.flush_sync(false);
                } else {
                    self.feed_terminal(ESU);
                }
                i += BSU.len();
                start = i;
            } else {
                i += 1;
            }
        }
        let tail = &chunk[start..];
        let keep = trailing_prefix(tail, BSU).max(trailing_prefix(tail, ESU));
        self.push_sync_text(tail[..tail.len() - keep].to_vec());
        self.plain_prefix
            .extend_from_slice(&tail[tail.len() - keep..]);
    }

    fn push_sync_text(&mut self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        if self.sync_hold.is_some() {
            self.hold_plain(bytes);
        } else {
            self.feed_terminal(&bytes);
        }
    }

    fn reserve_sync_piece(&mut self, bytes: usize) -> bool {
        // Vec growth can retain spare capacity for pieces/plain data. Charge
        // headroom too, so the accounting bounds allocation, not just lengths.
        let cost = bytes
            .saturating_add(std::mem::size_of::<HeldPiece>())
            .saturating_mul(2);
        if self.sync_hold.is_some() && self.sync_held_bytes.saturating_add(cost) > SYNC_HOLD_LIMIT {
            self.flush_sync(false);
        }
        if self.sync_hold.is_none() {
            return false;
        }
        self.sync_held_bytes = self.sync_held_bytes.saturating_add(cost);
        true
    }

    fn push_command(&mut self, command: crate::terminal::kitty_graphics::ParsedCommand) {
        if command.is_query() {
            // Capability queries do not depend on cursor/grid state and may
            // be awaited by a child before it sends ESU. Do not interrupt a
            // pending transfer or reorder queued mutation commands.
            let action = self.graphics.immediate_query(&command);
            self.apply_graphics_action(action);
            return;
        }
        if self.reserve_sync_piece(command.held_bytes()) {
            self.sync_hold
                .as_mut()
                .expect("bounded hold")
                .push(HeldPiece::Command(command));
        } else {
            self.apply_command(command);
        }
    }

    fn hold_plain(&mut self, chunk: Vec<u8>) {
        if chunk.capacity() > SYNC_HOLD_LIMIT / 2 {
            for bytes in chunk.chunks(64 * 1024) {
                self.push_plain(bytes.to_vec());
            }
            return;
        }
        if !self.reserve_sync_piece(chunk.capacity()) {
            // The previous hold was committed before this piece; preserve order.
            self.push_plain(chunk);
            return;
        }
        let hold = self.sync_hold.as_mut().expect("sync hold");
        if let Some(HeldPiece::Plain(existing)) = hold.last_mut() {
            existing.extend_from_slice(&chunk);
        } else if !chunk.is_empty() {
            hold.push(HeldPiece::Plain(chunk));
        }

        if self.sync_held_bytes >= SYNC_HOLD_LIMIT {
            self.flush_sync(false);
        }
    }

    /// Commit marker-free held pieces in arrival order on ESU, size limit or
    /// the existing VTE timeout. No replay can reopen a nested VTE hold.
    fn flush_sync(&mut self, _closed: bool) {
        let held = self.sync_hold.take().unwrap_or_default();
        self.parser.stop_sync(&mut self.term);
        self.sync_held_bytes = 0;
        for piece in held {
            match piece {
                HeldPiece::Command(command) => self.apply_command(command),
                HeldPiece::Plain(bytes) => self.feed_terminal(&bytes),
            }
        }
    }

    fn apply_command(&mut self, command: crate::terminal::kitty_graphics::ParsedCommand) {
        for action in self.graphics.apply(command) {
            self.apply_graphics_action(action);
        }
    }

    fn apply_graphics_reflow(&mut self) {
        use alacritty_terminal::grid::{GraphicsReflowKind, GRAPHICS_TEMP_ANCHOR};
        let events = self.term.take_graphics_reflow();
        let mut remap = std::collections::HashMap::new();
        for mut event in events {
            // Later split events can refer to the destination of an earlier
            // split. Apply them to its real identity, not the retired temporary.
            // A zero mapping means an empty row, not a real anchor zero: keep
            // its temporary identity so a later destination can allocate it.
            let resolve = |anchor| {
                remap
                    .get(&anchor)
                    .copied()
                    .filter(|id| *id != 0)
                    .unwrap_or(anchor)
            };
            event.anchor = resolve(event.anchor);
            event.dest_anchor = resolve(event.dest_anchor);
            let mapped = match event.kind {
                GraphicsReflowKind::MovePrefix { entire } => self.graphics.reflow_move_prefix(
                    event.anchor,
                    event.at,
                    event.dest_column.max(0) as u32,
                    event.dest_anchor,
                    entire,
                ),
                GraphicsReflowKind::MoveSuffix => {
                    self.graphics
                        .reflow_move_suffix(event.anchor, event.at, event.dest_anchor)
                }
                GraphicsReflowKind::Shift => {
                    self.graphics.reflow_shift(event.anchor, event.dest_column);
                    None
                }
            };
            if let Some((from, to)) = mapped {
                if from >= GRAPHICS_TEMP_ANCHOR {
                    remap.insert(from, to);
                }
            }
        }
        self.term.replace_graphics_anchors(&remap);
        if self.gc_active {
            self.gc_live
                .extend(remap.into_values().filter(|to| *to != 0));
        }
    }

    fn feed_terminal(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.parser.advance(&mut self.term, bytes);
        }
    }

    fn apply_graphics_action(&mut self, action: crate::terminal::kitty_graphics::GraphicsAction) {
        use crate::terminal::kitty_graphics::GraphicsAction;
        let (runtime_width, runtime_height) = self.runtime_cells.get();
        match action {
            GraphicsAction::None => {}
            GraphicsAction::Reply(bytes) => {
                let _ = self.response_tx.send(InputAction::Bytes(bytes));
            }
            GraphicsAction::DeleteVisible { free_image } => {
                let (cw, ch) = (runtime_width, runtime_height);
                let grid = self.term.grid();
                let start = grid
                    .topmost_line()
                    .0
                    .max(-self.graphics.lookback_rows(u32::from(cw), u32::from(ch)));
                let mut anchors = Vec::new();
                for line in start..grid.screen_lines() as i32 {
                    let anchor = grid[Line(line)].graphics_anchor();
                    if anchor != 0 {
                        anchors.push((anchor, line));
                    }
                }
                let ids = self
                    .graphics
                    .visible(&anchors, u32::from(cw), u32::from(ch), 0)
                    .into_iter()
                    .filter(|p| {
                        p.viewport_row < grid.screen_lines() as i32
                            && p.viewport_row
                                .saturating_add(p.grid_rows.min(i32::MAX as u32) as i32)
                                > 0
                            && p.viewport_col < grid.columns() as i32
                    })
                    .map(|p| (p.image_id, p.placement_id))
                    .collect();
                self.graphics.delete_visible(&ids, free_image);
            }
            GraphicsAction::DeleteCursor { free_image } => {
                let point = self.term.grid().cursor.point;
                let cell_h = u32::from(runtime_height);
                let lookback = self
                    .graphics
                    .lookback_rows(u32::from(runtime_width), cell_h)
                    .max(1);
                let top = self.term.grid().topmost_line().0;
                let start = point.line.0.saturating_sub(lookback).max(top);
                let mut anchors = Vec::new();
                for line in start..=point.line.0 {
                    let anchor = self.term.grid()[Line(line)].graphics_anchor();
                    if anchor != 0 {
                        anchors.push((line, anchor));
                    }
                }
                self.graphics.delete_covering(
                    point.line.0,
                    point.column.0 as u16,
                    &anchors,
                    (u32::from(runtime_width), cell_h),
                    free_image,
                );
            }
            GraphicsAction::Place(placement) => {
                let mut move_cursor = placement.move_cursor;
                let mut columns = placement.columns;
                let mut rows = placement.rows;
                if move_cursor && (columns == 0 || rows == 0) {
                    match self.graphics.cursor_span(
                        &placement,
                        u32::from(runtime_width),
                        u32::from(runtime_height),
                    ) {
                        Some((span_cols, span_rows)) => {
                            columns = span_cols;
                            rows = span_rows;
                        }
                        None => move_cursor = false,
                    }
                }
                let point = self.term.grid().cursor.point;
                let column = point.column.0 as u16;
                let current = self.term.grid()[point.line].graphics_anchor();
                let anchor = self.graphics.alloc_anchor(current);
                if current == 0 {
                    self.term.grid_mut()[point.line].set_graphics_anchor(anchor);
                }
                if self.gc_active {
                    self.gc_live.insert(anchor);
                }
                self.graphics.record(anchor, column, placement);
                if move_cursor {
                    self.move_cursor_after_image(
                        column as u32,
                        point.line.0.max(0) as u32,
                        columns,
                        rows,
                    );
                }
            }
        }
    }

    fn move_cursor_after_image(&mut self, column: u32, row: u32, columns: u32, rows: u32) {
        let width = self.term.grid().columns().max(1) as u32;
        let (next_column, next_row) =
            crate::terminal::kitty_graphics::cursor_after_image(column, row, width, columns, rows);
        // Child spans are validated, but may exceed a screen or scroll region.
        // Linefeed applies the terminal's actual margin/origin semantics; CUP
        // would clamp instead of scrolling and CHA can add origin twice.
        let mut down = next_row.saturating_sub(row) as usize;
        const NEWLINES: [u8; 64] = [b'\n'; 64];
        while down > 0 {
            let count = down.min(NEWLINES.len());
            self.feed_terminal(&NEWLINES[..count]);
            down -= count;
        }
        self.feed_terminal(b"\r");
        if next_column > 0 {
            let bytes = format!("\x1b[{next_column}C");
            self.feed_terminal(bytes.as_bytes());
        }
    }

    fn collect_graphics_garbage(&mut self) {
        const STEP: i32 = 128;
        if !self.graphics.has_placements() {
            self.gc_active = false;
            self.gc_live.clear();
            self.gc_cooldown = 0;
            return;
        }
        if !self.gc_active {
            self.gc_cooldown = self.gc_cooldown.saturating_add(1);
            let due = self.graphics.take_gc() || self.gc_cooldown >= 32;
            if !due {
                return;
            }
            self.gc_cooldown = 0;
            self.gc_active = true;
            self.gc_grid = 0;
            self.gc_line = self.term.graphics_line_span(0).0;
            self.gc_live.clear();
        }
        for _ in 0..STEP {
            let (start, end) = self.term.graphics_line_span(self.gc_grid);
            if self.gc_line < start {
                self.gc_line = start;
            }
            if self.gc_line > end {
                if self.gc_grid == 0 {
                    self.gc_grid = 1;
                    self.gc_line = self.term.graphics_line_span(1).0;
                    continue;
                }
                self.graphics.retain_anchors(&self.gc_live);
                self.gc_active = false;
                self.gc_live.clear();
                return;
            }
            if let Some(anchor) = self.term.graphics_anchor_on(self.gc_grid, self.gc_line) {
                if anchor != 0 {
                    self.gc_live.insert(anchor);
                }
            }
            self.gc_line += 1;
        }
    }
}

fn trailing_prefix(hay: &[u8], needle: &[u8]) -> usize {
    let max = needle.len().saturating_sub(1).min(hay.len());
    for len in (1..=max).rev() {
        if hay.ends_with(&needle[..len]) {
            return len;
        }
    }
    0
}

fn sgr(fg: Color, bg: Color, m: Modifier) -> String {
    let mut s = String::from("\x1b[0");
    if m.contains(Modifier::BOLD) {
        s.push_str(";1");
    }
    if m.contains(Modifier::DIM) {
        s.push_str(";2");
    }
    if m.contains(Modifier::ITALIC) {
        s.push_str(";3");
    }
    if m.contains(Modifier::UNDERLINED) {
        s.push_str(";4");
    }
    if m.contains(Modifier::REVERSED) {
        s.push_str(";7");
    }
    if m.contains(Modifier::HIDDEN) {
        s.push_str(";8");
    }
    if m.contains(Modifier::CROSSED_OUT) {
        s.push_str(";9");
    }
    push_color(&mut s, fg, 38);
    push_color(&mut s, bg, 48);
    s.push('m');
    s
}

fn push_color(s: &mut String, c: Color, base: u8) {
    match c {
        Color::Indexed(i) => s.push_str(&format!(";{base};5;{i}")),
        Color::Rgb(r, g, b) => s.push_str(&format!(";{base};2;{r};{g};{b}")),
        _ => {}
    }
}

fn map_color(c: VtColor) -> Color {
    match c {
        VtColor::Spec(rgb) => Color::Rgb(rgb.r, rgb.g, rgb.b),
        VtColor::Indexed(i) => Color::Indexed(i),
        VtColor::Named(n) => {
            // The first 16 named colors map to the ANSI palette; everything
            // else (Foreground/Background/Cursor/Dim*) resolves to the host
            // terminal's default so its real background shows through.
            let idx = n as usize;
            if idx < 16 {
                Color::Indexed(idx as u8)
            } else {
                Color::Reset
            }
        }
    }
}

fn map_flags(fl: Flags) -> Modifier {
    let mut m = Modifier::empty();
    if fl.contains(Flags::BOLD) {
        m |= Modifier::BOLD;
    }
    if fl.contains(Flags::ITALIC) {
        m |= Modifier::ITALIC;
    }
    if fl.contains(Flags::UNDERLINE) {
        m |= Modifier::UNDERLINED;
    }
    if fl.contains(Flags::DIM) {
        m |= Modifier::DIM;
    }
    if fl.contains(Flags::INVERSE) {
        m |= Modifier::REVERSED;
    }
    if fl.contains(Flags::HIDDEN) {
        m |= Modifier::HIDDEN;
    }
    if fl.contains(Flags::STRIKEOUT) {
        m |= Modifier::CROSSED_OUT;
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    use crate::terminal::appearance::ColorScheme;
    use crate::terminal::keyboard::{KeyboardProtocol, KittyKeyboardFlags};
    use crate::terminal::pty::KeyEncodingModes;

    fn open_engine(
        cols: u16,
        rows: u16,
        tx: std::sync::mpsc::Sender<crate::terminal::pty::InputAction>,
        budget: usize,
    ) -> AlacrittyEngine {
        crate::terminal::kitty_graphics::set_kitty_pipeline(true);
        AlacrittyEngine::new(cols, rows, tx, budget)
    }

    fn feed_lines(e: &mut AlacrittyEngine, n: usize) {
        for i in 0..n {
            e.advance(format!("line{i}\r\n").as_bytes());
        }
    }

    fn budget_for_rows(cols: usize, rows: usize) -> usize {
        estimated_row_bytes(cols).saturating_mul(rows)
    }

    #[test]
    fn history_metrics_cache_tracks_storage_changes_and_live_scroll() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
        feed_lines(&mut engine, 800);
        let dense = engine.history_metrics();
        assert_eq!(engine.history_metrics_cache.get(), Some(dense));
        let output_generation = engine.output_generation();
        engine.finish_output_batch();
        assert!(engine.history_metrics_cache.get().is_none());
        assert_eq!(engine.output_generation(), output_generation);
        let packed = engine.history_metrics();
        assert!(packed.packed_rows > dense.packed_rows);
        engine.scroll(10);
        let scrolled = engine.history_metrics();
        assert_eq!(scrolled.offset, 10);
        assert_eq!(scrolled.estimated_grid_bytes, packed.estimated_grid_bytes);
        assert_eq!(engine.history_metrics_cache.get(), Some(packed));
        engine.advance(b"\x1b[?1049hhello");
        assert!(engine.history_metrics_cache.get().is_none());
        assert_eq!(engine.history_metrics().retained_rows, 0);
        engine.advance(b"\x1b[?1049l");
        assert_eq!(engine.history_metrics().retained_rows, packed.retained_rows);
        engine.resize(40, 12);
        assert!(engine.history_metrics_cache.get().is_none());
        engine.history_metrics();
        engine.set_history_budget(budget_for_rows(40, 30));
        assert!(engine.history_metrics_cache.get().is_none());
        let small = engine.history_metrics();
        assert!(small.retained_rows <= 30);
        // Compare against a forced fresh computation, not another cache hit.
        engine.history_metrics_cache.set(None);
        assert_eq!(engine.history_metrics(), small);
    }

    /// Opt-in measurement of the synchronous pane-search scan before deciding
    /// whether it needs a worker. No server or production session is involved.
    #[test]
    #[ignore]
    fn pane_search_scan_benchmark() {
        use std::{hint::black_box, time::Instant};

        let max_rows = history_rows_for_budget(crate::config::SCROLLBACK_BYTES_MAX, 80);
        for rows in [1_000, 3_413, 10_000, 50_000, max_rows] {
            let (tx, _rx) = channel();
            let mut engine = open_engine(80, 24, tx, budget_for_rows(80, rows));
            let padding = "x".repeat(64);
            for row in 0..rows + 24 {
                engine.advance(format!("line{row:05} {padding}\r\n").as_bytes());
            }
            engine.finish_output_batch();
            let long_query = "q".repeat(crate::search::local::LOCAL_QUERY_BYTES);
            for needle in ["absent-token", "line", long_query.as_str()] {
                let matcher = crate::search::local::LiteralMatcher::new(needle, true).unwrap();
                let mut samples = Vec::new();
                for trial in 0..6 {
                    let start = Instant::now();
                    let mut hits = 0;
                    let mut truncated = false;
                    engine.try_for_each_retained_row(&mut |_row, line| {
                        let remaining = crate::search::local::LOCAL_MATCH_CAP.saturating_sub(hits);
                        if remaining == 0 {
                            truncated = matcher.has_match(line);
                        } else {
                            let (found, more) = matcher.spans(line, remaining);
                            hits += found.len();
                            truncated = more;
                        }
                        if truncated {
                            std::ops::ControlFlow::Break(())
                        } else {
                            std::ops::ControlFlow::Continue(())
                        }
                    });
                    black_box((hits, truncated));
                    if trial > 0 {
                        samples.push(start.elapsed().as_secs_f64() * 1_000.0);
                    }
                }
                samples.sort_by(f64::total_cmp);
                eprintln!(
                    "pane_search_scan rows={rows} query_bytes={} retained={} median_ms={:.3} max_ms={:.3}",
                    needle.len(), engine.retained_row_count(), samples[samples.len() / 2], samples[samples.len() - 1],
                );
            }
        }
    }

    /// Opt-in inspection benchmark. No child processes or production sessions.
    #[test]
    #[ignore]
    fn history_inspection_benchmark() {
        use std::{hint::black_box, time::Instant};
        for count in [1, 20, 50] {
            let mut engines = Vec::new();
            for _ in 0..count {
                let (tx, _rx) = channel();
                let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 10_000));
                feed_lines(&mut engine, 10_024);
                engine.finish_output_batch();
                engines.push(engine);
            }
            for trial in 1..=3 {
                for engine in &engines {
                    black_box(engine.history_metrics());
                }
                let start = Instant::now();
                for _ in 0..100 {
                    for engine in &engines {
                        black_box(engine.history_metrics());
                    }
                }
                eprintln!(
                    "history_inspection panes={count} rows=10000 trial={trial} us_per_fleet={:.3}",
                    start.elapsed().as_secs_f64() * 1_000_000.0 / 100.0
                );
            }
        }
    }

    /// Measure the lock-held maintenance boundary separately from ingestion.
    /// Opt-in only: no timers, production instrumentation, or child processes.
    #[test]
    #[ignore]
    fn history_maintenance_benchmark() {
        use std::{hint::black_box, io::Write, time::Instant};
        for styled in [false, true] {
            let mut corpus = Vec::new();
            for row in 0..10_024usize {
                for column in 0..80usize {
                    let value = row.wrapping_mul(7919).wrapping_add(column * 104729);
                    if styled {
                        write!(
                            &mut corpus,
                            "\x1b[38;2;{};{};{}m",
                            value % 256,
                            (value >> 8) % 256,
                            (value >> 16) % 256
                        )
                        .unwrap();
                    }
                    corpus.push(b'!' + (value % 94) as u8);
                }
                corpus.extend_from_slice(b"\r\n");
            }
            for trial in 1..=3 {
                let (tx, _rx) = channel();
                let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 10_000));
                engine.advance(&corpus);
                let start = Instant::now();
                let mut steps = Vec::new();
                loop {
                    let step = Instant::now();
                    let more = engine.finish_output_batch_step();
                    steps.push(step.elapsed().as_secs_f64() * 1000.0);
                    if !more {
                        break;
                    }
                }
                let elapsed = start.elapsed();
                steps.sort_by(f64::total_cmp);
                let metrics = black_box(engine.history_metrics());
                eprintln!("history_maintenance styled={styled} trial={trial} rows={} packed_rows={} milliseconds={:.3} turns={} step_p95_ms={:.3} step_p99_ms={:.3} step_max_ms={:.3}", metrics.retained_rows, metrics.packed_rows.unwrap_or(0), elapsed.as_secs_f64() * 1000.0, steps.len(), steps[(steps.len()-1)*95/100], steps[(steps.len()-1)*99/100], steps.last().unwrap());
            }
        }
    }

    #[test]
    fn incremental_history_maintenance_is_lossless_and_restarts_after_mutation() {
        fn rows(engine: &AlacrittyEngine) -> Vec<String> {
            let mut rows = Vec::new();
            engine.for_each_retained_row(&mut |_, text| rows.push(text.to_owned()));
            rows
        }
        let (tx, _rx) = channel();
        let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 10_000));
        for i in 0..1024 {
            engine.advance(format!("row {i} cafe\u{301} 界\r\n").as_bytes());
        }
        let before = rows(&engine);
        assert!(
            engine.finish_output_batch_step(),
            "large backlog takes multiple turns"
        );
        let packed = engine.history_metrics().packed_rows.unwrap();
        assert!(packed > 0 && packed <= 512);
        assert_eq!(before, rows(&engine));
        engine.advance(b"new output\r\n");
        engine.resize(90, 24);
        let after_mutation = rows(&engine);
        let mut turns = 0;
        while engine.finish_output_batch_step() {
            turns += 1;
            assert!(turns < 200, "quiet backlog must finish without new output");
        }
        assert!(turns > 0);
        assert!(!engine.history_maintenance_pending());
        assert_eq!(after_mutation, rows(&engine));
        let metrics = engine.history_metrics();
        assert_eq!(
            metrics.packed_rows.unwrap(),
            metrics.retained_rows.saturating_sub(128)
        );
        assert!(
            !engine.finish_output_batch_step(),
            "no idle maintenance work"
        );
        engine.advance(b"\x1b]2;title only\x07");
        assert!(
            !engine.finish_output_batch_step(),
            "packed frontier avoids a full quiet-history scan"
        );
        let blocks = engine.history_metrics().packed_blocks;
        engine.advance(b"one more line\r\n");
        assert!(!engine.finish_output_batch_step());
        assert_eq!(
            engine.history_metrics().packed_blocks,
            blocks,
            "trickle output retains the minimum batch size"
        );
    }

    #[test]
    fn title_changes_force_full_damage_until_matching_acknowledgement() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(24, 4, tx, budget_for_rows(24, 20));
        assert!(engine.acknowledge_damage(engine.output_generation()));
        engine.advance(b"\x1b[22;0t\x1b]2;review\x07");
        let changed = engine.damage_snapshot();
        assert_eq!(changed.kind, DamageKind::Full);
        engine.advance(b"ordinary output");
        assert!(!engine.acknowledge_damage(changed.generation));
        assert_eq!(engine.damage_snapshot().kind, DamageKind::Full);
        assert!(engine.acknowledge_damage(engine.output_generation()));
        engine.advance(b"\x1b]2;review\x07!");
        assert_eq!(engine.damage_snapshot().kind, DamageKind::Partial);
        engine.advance(b"\x1b[23;0t");
        assert_eq!(engine.damage_snapshot().kind, DamageKind::Full);
        assert!(engine.title().is_none());
    }

    #[test]
    fn snapshot_replays_live_unicode_cells_independent_of_scroll() {
        for cols in [8, 24] {
            let (tx, _rx) = channel();
            let mut source = open_engine(cols, 4, tx, budget_for_rows(cols as usize, 40));
            feed_lines(&mut source, 15);
            source.advance("\x1b[2J\x1b[H界Aé e\u{301}\r\n♥\u{fe0f}X\r\n👩\u{200d}💻Z\r\n\x1b[1;3;4;8;9;38;2;2;3;4;48;5;12m界B\x1b[0m".as_bytes());
            let snapshot = source.snapshot_ansi();
            source.scroll(8);
            let offset = source.term.grid().display_offset();
            let cursor = source.term.grid().cursor.point;
            assert!(offset > 0);
            assert_eq!(source.snapshot_ansi(), snapshot);
            assert_eq!(source.term.grid().display_offset(), offset);
            assert_eq!(source.term.grid().cursor.point, cursor);
            assert!(!snapshot.contains("line"), "history must not be serialized");

            let (tx, _rx) = channel();
            let mut replay = open_engine(cols, 4, tx, budget_for_rows(cols as usize, 40));
            replay.advance(snapshot.as_bytes());
            for line in 0..4 {
                for col in 0..cols {
                    let point = Point::new(Line(line), Column(col as usize));
                    let expected = &source.term.grid()[point];
                    let actual = &replay.term.grid()[point];
                    assert_eq!(actual.c, expected.c, "{cols}: {point:?}");
                    assert_eq!(actual.zerowidth(), expected.zerowidth());
                    assert_eq!(map_color(actual.fg), map_color(expected.fg));
                    assert_eq!(map_color(actual.bg), map_color(expected.bg));
                    assert_eq!(map_flags(actual.flags), map_flags(expected.flags));
                }
            }
        }
    }

    #[test]
    fn snapshot_preserves_right_edge_and_blank_rows_after_resize() {
        let (tx, _rx) = channel();
        let mut source = open_engine(8, 4, tx, budget_for_rows(8, 20));
        source.advance("123456界\r\n\r\nlast".as_bytes());
        source.resize(12, 4);
        let snapshot = source.snapshot_ansi();
        let (tx, _rx) = channel();
        let mut replay = open_engine(12, 4, tx, budget_for_rows(12, 20));
        replay.advance(snapshot.as_bytes());
        assert_eq!(replay.snapshot_ansi(), snapshot);
        // ED2 retains the initial blank cursor row; replay adds no scrolling.
        assert_eq!(replay.term.grid().history_size(), 1);
    }

    #[test]
    fn visible_rows_retain_osc8_targets_and_spans() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(24, 2, tx, budget_for_rows(24, 20));
        engine.advance(
            b"before \x1b]8;id=claude;file:///repo/src/main.rs\x1b\\main.rs\x1b]8;;\x1b\\ after",
        );

        let rows = engine.visible_rows_aligned();
        let hyperlink = rows.hyperlink_at(0, 8).expect("OSC 8 target retained");
        assert_eq!(hyperlink.uri(), "file:///repo/src/main.rs");
        assert_eq!(hyperlink.spans(), &[(0, 7, 14)]);
        assert!(rows.hyperlink_at(0, 6).is_none());
        assert!(rows.hyperlink_at(0, 14).is_none());

        let mut linked = Vec::new();
        engine.for_each_linked_cell(&mut |row, col, symbol, _, uri| {
            if let Some(uri) = uri {
                linked.push((row, col, symbol.to_string(), uri.to_string()));
            }
        });
        assert_eq!(linked.len(), 7);
        assert_eq!(
            linked[0],
            (0, 7, "m".into(), "file:///repo/src/main.rs".into())
        );
    }

    #[test]
    fn partial_damage_carries_sparse_osc8_spans() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(40, 2, tx, budget_for_rows(40, 20));
        let initial = engine.damage_snapshot();
        assert!(engine.acknowledge_damage(initial.generation));
        engine.recycle_damage_snapshot(initial);

        engine.advance(
            b"\x1b]8;id=claude;file:///repo/server/task.mjs\x1b\\server/task.mjs\x1b]8;;\x1b\\",
        );
        let damage = engine.damage_snapshot();
        assert_eq!(damage.kind, DamageKind::Partial);
        assert_eq!(damage.rows.len(), 1);
        assert_eq!(damage.rows[0].hyperlinks.len(), 1);
        assert_eq!(damage.rows[0].hyperlinks[0].start, 0);
        assert_eq!(damage.rows[0].hyperlinks[0].end, 15);
        assert_eq!(
            damage.rows[0].hyperlinks[0].uri,
            "file:///repo/server/task.mjs"
        );
    }

    /// `screen_rows` reads the live frame; `visible_rows` follows the user.
    #[test]
    fn screen_rows_ignore_the_scrollback_viewport() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(24, 3, tx, budget_for_rows(24, 40));
        engine.advance(b"old prompt\r\n");
        for i in 0..10 {
            engine.advance(format!("line {i}\r\n").as_bytes());
        }
        engine.advance(b"live prompt");

        engine.scroll(10);
        assert!(
            engine.scroll_offset() > 0,
            "precondition: the viewport is scrolled into history"
        );
        assert!(
            engine.visible_rows().join("\n").contains("old prompt"),
            "precondition: the user is looking at the old frame"
        );
        let screen = engine.screen_rows().join("\n");
        assert!(screen.contains("live prompt"), "{screen}");
        assert!(!screen.contains("old prompt"), "{screen}");
    }

    #[test]
    fn damage_snapshot_is_owned_bounded_and_generation_safe() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(8, 3, tx, budget_for_rows(8, 20));

        let initial = engine.damage_snapshot();
        assert_eq!(initial.kind, DamageKind::Full);
        assert!(initial.rows.is_empty());
        assert!(engine.acknowledge_damage(initial.generation));
        engine.recycle_damage_snapshot(initial);

        engine.advance("A界e\u{301}".as_bytes());
        let first = engine.damage_snapshot();
        assert_eq!(first.kind, DamageKind::Partial);
        assert_eq!(first.rows.len(), 1);
        assert_eq!(first.rows[0].row, 0);
        assert!(first.rows[0].cells.len() <= 8);
        assert!(first.rows[0]
            .cells
            .iter()
            .any(|cell| cell.character == '界' && cell.zero_width.is_empty()));
        assert!(first.rows[0]
            .cells
            .iter()
            .any(|cell| cell.character == 'e' && cell.zero_width.as_ref() == ['\u{301}']));

        // Output arriving after capture invalidates the acknowledgement. The
        // newer byte and the old damage must both survive in the next snapshot.
        engine.advance(b"Z");
        assert!(!engine.acknowledge_damage(first.generation));
        let first_generation = first.generation;
        engine.recycle_damage_snapshot(first);
        let second = engine.damage_snapshot();
        assert!(second.generation > first_generation);
        assert!(second.rows.iter().any(|row| row.row == 0));
        assert!(engine.acknowledge_damage(second.generation));
        engine.recycle_damage_snapshot(second);
        let cursor_only = engine.damage_snapshot();
        assert!(cursor_only.rows.len() <= 1, "only cursor damage remains");
        engine.recycle_damage_snapshot(cursor_only);
    }

    #[test]
    fn partial_damage_reuses_row_and_cell_storage() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 20));

        let initial = engine.damage_snapshot();
        assert!(engine.acknowledge_damage(initial.generation));
        engine.recycle_damage_snapshot(initial);

        engine.advance(b"first");
        let first = engine.damage_snapshot();
        assert_eq!(first.kind, DamageKind::Partial);
        assert_eq!(first.rows.len(), 1);
        let row_ptr = first.rows.as_ptr();
        let cell_ptr = first.rows[0].cells.as_ptr();
        let row_capacity = first.rows.capacity();
        let cell_capacity = first.rows[0].cells.capacity();
        assert!(engine.acknowledge_damage(first.generation));
        engine.recycle_damage_snapshot(first);

        engine.advance(b"\rsecond");
        let second = engine.damage_snapshot();
        assert_eq!(second.kind, DamageKind::Partial);
        assert_eq!(second.rows.as_ptr(), row_ptr);
        assert_eq!(second.rows.capacity(), row_capacity);
        assert_eq!(second.rows[0].cells.as_ptr(), cell_ptr);
        assert_eq!(second.rows[0].cells.capacity(), cell_capacity);
        assert!(engine.acknowledge_damage(second.generation));
        engine.recycle_damage_snapshot(second);
    }

    #[test]
    fn structural_terminal_changes_force_full_damage() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(8, 3, tx, budget_for_rows(8, 20));

        let initial = engine.damage_snapshot();
        assert!(engine.acknowledge_damage(initial.generation));
        engine.recycle_damage_snapshot(initial);

        engine.advance(b"\x1b[31;1mX");
        let styled = engine.damage_snapshot();
        assert_eq!(styled.kind, DamageKind::Partial);
        let cell = styled.rows[0]
            .cells
            .iter()
            .find(|cell| cell.character == 'X')
            .expect("styled cell captured");
        assert_eq!(cell.style.fg, Color::Indexed(1));
        assert!(cell.style.mods.contains(Modifier::BOLD));
        assert!(engine.acknowledge_damage(styled.generation));
        engine.recycle_damage_snapshot(styled);

        engine.resize(10, 4);
        let resized = engine.damage_snapshot();
        assert_eq!(resized.kind, DamageKind::Full);
        assert!(resized.rows.is_empty());
        assert!(engine.acknowledge_damage(resized.generation));
        engine.recycle_damage_snapshot(resized);

        engine.advance(b"\x1b[?1049h");
        let alternate_screen = engine.damage_snapshot();
        assert_eq!(alternate_screen.kind, DamageKind::Full);
        assert!(engine.acknowledge_damage(alternate_screen.generation));
        engine.recycle_damage_snapshot(alternate_screen);
    }

    // docs/07: agent detection must read the **live** screen, never the
    // scrolled-back viewport. Scrollback preserves the spinner/interrupt frames
    // an agent printed earlier, so a user scrolling up would otherwise drag a
    // stale "working" marker into the detection window and the pane would read
    // as Working while the agent sits idle.
    // Regression: `display_iter` yields *negative* lines once scrolled into
    // history, so skipping `r < 0` progressively blanked the pane — at the top of
    // history it drew nothing at all, and a selection there copied nothing.
    // Scrollback is the dominant per-pane memory cost, so it is user-set
    // (Settings → Layout). Lowering the limit must *drop* the excess history
    // immediately, not just apply to new panes.
    #[test]
    fn scrollback_limit_is_honored_and_shrinks_live() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 5, tx, budget_for_rows(20, 100));
        feed_lines(&mut e, 400);
        assert_eq!(
            e.history_len(),
            100,
            "history is capped at the configured limit"
        );

        // Lowering it reclaims immediately…
        e.set_history_budget(budget_for_rows(20, 20));
        assert_eq!(e.history_len(), 20, "excess history is dropped on the spot");
        let compacted = e.history_metrics();
        assert_eq!(
            compacted.cache_bytes,
            Some(0),
            "budget shrink releases cached rows"
        );
        assert!(
            !compacted.exact_bytes,
            "dynamic cell allocations remain estimated"
        );
        assert!(compacted.estimated_grid_bytes > 0);
        // …and the viewport can't be left scrolled past the new end.
        e.scroll_to_top();
        assert!(e.scroll_offset() <= 20);

        // Raising it takes effect as new output accumulates.
        e.set_history_budget(budget_for_rows(20, 200));
        feed_lines(&mut e, 400);
        assert_eq!(e.history_len(), 200, "the raised limit is used");
    }

    #[test]
    fn cold_history_compacts_losslessly_and_survives_reflow() {
        let (tx, _rx) = channel();
        // Size the budget for the wider post-reflow grid so width-dependent
        // history accounting does not intentionally evict the oldest rows.
        let mut e = open_engine(40, 5, tx, budget_for_rows(80, 500));
        e.advance(b"\x1b[38;2;12;200;155mCOLOR\x1b[0m cafe\xcc\x81 \x1b]8;;https://luvus.dev\x1b\\LINK\x1b]8;;\x1b\\\r\n");
        assert!(e.detection_text(100).contains("cafe\u{301}"));
        feed_lines(&mut e, 300);
        e.finish_output_batch();

        let before = e.history_metrics();
        assert!(before.compacted_rows.unwrap_or(0) > 0);
        assert!(before.allocated_cells.unwrap_or(0) > 0);
        assert!(before.packed_blocks.unwrap_or(0) > 0);
        assert!(before.packed_rows.unwrap_or(0) >= 64);
        assert!(before.packed_bytes.unwrap_or(usize::MAX) < before.estimated_grid_bytes);
        assert!(
            before.allocation_count.unwrap_or(usize::MAX) <= before.retained_rows + 16,
            "bounded reusable row buffers may retain one allocation per row plus block metadata"
        );

        e.scroll_to_top();
        let mut rendered = Vec::new();
        e.for_each_cell(&mut |_row, _column, symbol, style| {
            if symbol != " " {
                rendered.push((symbol.to_string(), style.fg));
            }
        });
        assert!(rendered.iter().any(|(symbol, _)| symbol == "e\u{301}"));
        assert!(rendered
            .iter()
            .any(|(symbol, color)| { symbol == "C" && *color == Color::Rgb(12, 200, 155) }));
        assert!(e.visible_rows().join("\n").contains("LINK"));
        let retained = e
            .retained_row_text(0)
            .expect("oldest feature row remains readable");
        assert!(retained.contains("cafe\u{301}"));

        // Exercise width reflow without changing the viewport height. Growing
        // the viewport intentionally consumes the oldest history rows in
        // Alacritty, which is a separate terminal semantic from reflow.
        e.resize(80, 5);
        e.finish_output_batch(); // reflow packing is deferred to maintenance
        e.scroll_to_top();
        let after = e.history_metrics();
        assert!(after.compacted_rows.unwrap_or(0) > 0);
        assert!(after.packed_blocks.unwrap_or(0) > 0);
        let mut retained = String::new();
        e.for_each_retained_row(&mut |_row, text| {
            retained.push_str(text);
            retained.push('\n');
        });
        assert!(retained.contains("COLOR"));
        assert!(retained.contains("LINK"));
    }

    #[test]
    fn dense_history_width_reflow_preserves_oldest_feature_row() {
        let (tx, _rx) = channel();
        let mut e = open_engine(40, 5, tx, budget_for_rows(40, 500));
        e.advance(b"OLDEST FEATURE\r\n");
        // Stay below the cold-packing threshold so this remains the dense
        // representation control for the packed-history test above.
        feed_lines(&mut e, 150);
        e.resize(80, 5);

        let mut retained = String::new();
        e.for_each_retained_row(&mut |_row, text| {
            retained.push_str(text);
            retained.push('\n');
        });
        assert!(retained.contains("OLDEST FEATURE"));
    }

    #[test]
    fn selection_and_capture_cross_packed_and_hot_history() {
        let (tx, _rx) = channel();
        let mut e = open_engine(40, 5, tx, budget_for_rows(40, 1_000));
        e.advance(b"PACKED START\r\n");
        feed_lines(&mut e, 300);
        e.advance(b"HOT END\r\n");
        e.finish_output_batch();
        assert!(e.history_metrics().packed_rows.unwrap_or(0) > 0);

        let mut start = None;
        let mut end = None;
        e.for_each_retained_row(&mut |row, text| {
            if text == "PACKED START" {
                start = Some(row);
            }
            if text == "HOT END" {
                end = Some(row);
            }
        });
        let (start, end) = (start.expect("packed row"), end.expect("hot row"));
        let selected = e
            .retained_selection_text(((start, 0), (end, 6)))
            .expect("cross-boundary selection");
        assert!(selected.starts_with("PACKED START\nline0"));
        assert!(selected.ends_with("HOT END"));

        let capture = e.backend_capture(CaptureMode::RecentUnwrapped, 400, false, 64 * 1024);
        assert!(capture.text.contains("PACKED START"));
        assert!(capture.text.contains("HOT END"));
    }

    #[test]
    fn shrinking_history_releases_packed_blocks() {
        let (tx, _rx) = channel();
        let mut e = open_engine(40, 5, tx, budget_for_rows(40, 1_000));
        feed_lines(&mut e, 300);
        e.finish_output_batch();
        assert!(e.history_metrics().packed_blocks.unwrap_or(0) > 0);

        e.set_history_budget(budget_for_rows(40, 20));
        let metrics = e.history_metrics();
        assert_eq!(e.history_len(), 20);
        assert_eq!(metrics.packed_blocks, Some(0));
        assert_eq!(metrics.packed_rows, Some(0));
    }

    #[test]
    fn output_generation_advances_only_with_parser_input() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 5, tx, budget_for_rows(20, 20));
        assert_eq!(e.output_generation(), 0);
        e.advance(b"hello");
        assert_eq!(e.output_generation(), 1);
        e.resize(40, 10);
        assert_eq!(
            e.output_generation(),
            1,
            "resize uses the explicit force path"
        );
        e.advance(b" world");
        assert_eq!(e.output_generation(), 2);
    }

    #[test]
    fn retained_selection_preserves_unicode_scripts_and_clusters() {
        let samples = [
            "你好，世界",
            "こんにちは",
            "안녕하세요",
            "مرحبا",
            "שלום",
            "नमस्ते",
            "สวัสดี",
            "cafe\u{301}",
            "🖥️ coding",
            "👩‍💻 pair",
        ];

        for sample in samples {
            let (tx, _rx) = channel();
            let mut engine = open_engine(80, 3, tx, budget_for_rows(80, 20));
            engine.advance(format!("\x1b[H\x1b[2J{sample}").as_bytes());
            let row = (0..engine.retained_row_count())
                .find(|row| engine.retained_row_text(*row).as_deref() == Some(sample))
                .expect("sample retained row");
            let layout = engine
                .retained_row_layout(row)
                .expect("retained row layout");
            let selected = engine
                .retained_selection_text(((row, 0), (row, layout.last_column())))
                .expect("selected row");
            assert_eq!(selected, sample, "Unicode selection changed {sample:?}");
        }
    }

    #[test]
    fn retained_selection_uses_visual_columns_for_mixed_cjk_text() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(40, 4, tx, budget_for_rows(40, 20));
        engine.advance("\x1b[H\x1b[2J你好，hello.\r\nمرحبا world".as_bytes());
        let first = (0..engine.retained_row_count())
            .find(|row| engine.retained_row_text(*row).as_deref() == Some("你好，hello."))
            .expect("first retained row");
        let second = (0..engine.retained_row_count())
            .find(|row| engine.retained_row_text(*row).as_deref() == Some("مرحبا world"))
            .expect("second retained row");

        assert_eq!(
            engine
                .retained_selection_text(((first, 0), (first, 3)))
                .as_deref(),
            Some("你好")
        );
        assert_eq!(
            engine
                .retained_selection_text(((first, 1), (first, 2)))
                .as_deref(),
            Some("你好"),
            "starting on a wide spacer still includes its complete glyph"
        );
        let second_layout = engine
            .retained_row_layout(second)
            .expect("second row layout");
        assert_eq!(
            engine
                .retained_selection_text(((first, 0), (second, second_layout.last_column())))
                .as_deref(),
            Some("你好，hello.\nمرحبا world")
        );
    }

    #[test]
    fn retained_selection_uses_linear_cells_across_hard_lines() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(40, 5, tx, budget_for_rows(40, 20));
        engine.advance(b"\x1b[H\x1b[2J - first\r\n - second\r\n - third");
        let mut rows = Vec::new();
        engine.for_each_retained_row(&mut |row, text| {
            if text.starts_with(" - ") {
                rows.push(row);
            }
        });
        assert_eq!(rows.len(), 3);

        assert_eq!(
            engine
                .retained_selection_text(((rows[0], 1), (rows[2], 7)))
                .as_deref(),
            Some("- first\n - second\n - third"),
            "only the first row starts at the anchor column"
        );
    }

    #[test]
    fn retained_selection_preserves_selected_indentation() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(40, 6, tx, budget_for_rows(40, 20));
        engine.advance(
            b"\x1b[H\x1b[2J    first\r\n    second\r\n      nested\r\nprefix chosen\r\nstarts-left",
        );
        let mut rows = Vec::new();
        engine.for_each_retained_row(&mut |row, text| {
            if !text.is_empty() {
                rows.push((row, text.to_string()));
            }
        });

        let first = rows
            .iter()
            .find(|(_, text)| text == "    first")
            .map(|(row, _)| *row)
            .expect("indented prose row");
        assert_eq!(
            engine
                .retained_selection_text(((first, 4), (first + 2, 11)))
                .as_deref(),
            Some("first\n    second\n      nested"),
            "selected indentation on continuation rows remains content"
        );

        let chosen = rows
            .iter()
            .find(|(_, text)| text == "prefix chosen")
            .map(|(row, _)| *row)
            .expect("mid-line selection row");
        assert_eq!(
            engine
                .retained_selection_text(((chosen, 7), (chosen + 1, 10)))
                .as_deref(),
            Some("chosen\nstarts-left"),
            "text before the anchor disables margin cleanup on following rows"
        );
    }

    #[test]
    fn retained_selection_preserves_wide_whitespace_cells() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(40, 4, tx, budget_for_rows(40, 20));
        engine.advance("\x1b[H\x1b[2J　first\r\n　second".as_bytes());
        let mut rows = Vec::new();
        engine.for_each_retained_row(&mut |row, text| {
            if text.ends_with("first") || text.ends_with("second") {
                rows.push(row);
            }
        });
        assert_eq!(rows.len(), 2);

        assert_eq!(
            engine
                .retained_selection_text(((rows[0], 2), (rows[1], 7)))
                .as_deref(),
            Some("first\n　second")
        );
    }

    #[test]
    fn retained_selection_joins_soft_wraps_and_keeps_hard_breaks() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(5, 4, tx, budget_for_rows(5, 20));
        engine.advance(b"abcdefghij\r\nnext");

        let mut rows = Vec::new();
        engine.for_each_retained_row(&mut |row, text| {
            if !text.is_empty() {
                rows.push((row, text.to_string()));
            }
        });
        let first = rows
            .iter()
            .find(|(_, text)| text == "abcde")
            .map(|(row, _)| *row)
            .expect("first soft-wrapped row");
        let last = rows
            .iter()
            .find(|(_, text)| text == "next")
            .map(|(row, _)| *row)
            .expect("hard-line row");

        assert_eq!(
            engine
                .retained_selection_text(((first, 0), (last, 3)))
                .as_deref(),
            Some("abcdefghij\nnext")
        );
    }

    #[test]
    fn scrolled_back_still_renders_and_copies_history() {
        let (tx, _rx) = channel();
        let mut e = open_engine(40, 6, tx, budget_for_rows(40, 2_000));
        e.advance(b"OLDEST\r\n");
        feed_lines(&mut e, 40);

        let cells = |e: &AlacrittyEngine| {
            let mut n = 0usize;
            e.for_each_cell(&mut |_r, _c, sym, _cell| {
                if sym != " " {
                    n += 1
                }
            });
            n
        };
        assert!(cells(&e) > 0, "live screen draws");

        e.scroll_to_top();
        assert!(e.scroll_offset() > 0, "we are in history");
        assert!(
            cells(&e) > 0,
            "the top of history must still draw — this rendered blank before"
        );
        let visible = e.visible_rows().join("\n");
        assert!(
            visible.contains("OLDEST"),
            "history text is selectable/copyable: {visible:?}"
        );
    }

    #[test]
    fn retained_row_visitor_stops_when_requested() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(40, 6, tx, budget_for_rows(40, 2_000));
        feed_lines(&mut engine, 40);
        let mut visited = 0usize;

        engine.try_for_each_retained_row(&mut |_index, _line| {
            visited += 1;
            if visited == 3 {
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        });

        assert_eq!(visited, 3);
    }

    #[test]
    fn rows_text_dumps_full_history_oldest_first() {
        let (tx, _rx) = channel();
        let mut e = open_engine(40, 6, tx, budget_for_rows(40, 2_000));
        feed_lines(&mut e, 40); // line0..line39; only ~6 fit the live screen
        let mut rows = Vec::new();
        e.for_each_retained_row(&mut |_index, line| rows.push(line.to_string()));
        assert_eq!(e.retained_row_count(), rows.len());
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(e.retained_row_text(index).as_ref(), Some(row));
        }
        assert_eq!(e.retained_row_text(rows.len()), None);
        let i0 = rows
            .iter()
            .position(|r| r.contains("line0"))
            .expect("oldest history line present");
        let i39 = rows
            .iter()
            .position(|r| r.contains("line39"))
            .expect("newest live line present");
        assert!(i0 < i39, "oldest first: {i0} < {i39}");
        assert_eq!(e.scroll_offset(), 0, "reading rows_text is read-only");
    }

    #[test]
    fn scroll_to_lands_and_clamps() {
        let (tx, _rx) = channel();
        let mut e = open_engine(40, 6, tx, budget_for_rows(40, 2_000));
        feed_lines(&mut e, 40);
        let hist = e.history_len();
        assert!(hist > 0, "there is history to land in");
        e.scroll_to(hist);
        assert_eq!(e.scroll_offset(), hist, "landed at the requested offset");
        e.scroll_to(hist + 100);
        assert_eq!(e.scroll_offset(), hist, "clamped to the history length");
        e.scroll_to(0);
        assert_eq!(e.scroll_offset(), 0, "offset 0 returns to the live bottom");
    }

    #[test]
    fn for_each_cell_emits_the_whole_grapheme_cluster() {
        let (tx, _rx) = channel();
        let mut e = open_engine(40, 3, tx, budget_for_rows(40, 200));
        // 🖥️ = U+1F5A5 (desktop computer) + U+FE0F (VS16). Alacritty stores the
        // VS16 as a `zerowidth` attachment on the base cell; emitting only the
        // base char rendered a bare monochrome glyph or a tofu box.
        e.advance("🖥️A".as_bytes());

        let mut syms: Vec<(u16, String)> = Vec::new();
        e.for_each_cell(&mut |_r, c, sym, _cell| {
            if sym != " " {
                syms.push((c, sym.to_string()));
            }
        });

        let emoji = syms.iter().find(|(c, _)| *c == 0).map(|(_, s)| s.as_str());
        assert_eq!(
            emoji,
            Some("🖥\u{fe0f}"),
            "the base char and its VS16 must arrive together as one symbol"
        );
        assert!(
            syms.iter().any(|(_, s)| s == "A"),
            "the following glyph still renders: {syms:?}"
        );
    }

    #[test]
    fn detection_text_ignores_scrollback_offset() {
        let (tx, _rx) = channel();
        let mut e = open_engine(40, 5, tx, budget_for_rows(40, 2_000));
        // An old turn that was working, now scrolled far above the live screen.
        e.advance(b"\xE2\xA0\xB9 Thinking... (esc to interrupt)\r\n");
        feed_lines(&mut e, 40);
        // The live bottom is quiet.
        e.advance(b"$ \r\n");

        let live = e.detection_text(14);
        assert!(
            !live.contains("esc to interrupt"),
            "live screen has no stale marker: {live:?}"
        );

        // Walk the whole history: at *every* offset the detection window must
        // still describe the live screen, so no scroll position can fabricate a
        // working marker.
        e.scroll_to_top();
        let top = e.scroll_offset();
        assert!(top > 0, "there is history to scroll through");
        e.scroll_to_bottom();
        for _ in 0..top {
            e.scroll(1);
            let at = e.detection_text(14);
            assert_eq!(
                at,
                live,
                "detection text changed at scroll offset {}",
                e.scroll_offset()
            );
            assert!(
                !at.contains("esc to interrupt"),
                "scrolling resurrected an old working marker at offset {}",
                e.scroll_offset()
            );
        }
    }

    #[test]
    fn non_empty_detection_reaches_prompts_above_blank_footer_rows() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(60, 8, tx, budget_for_rows(60, 2_000));
        engine.advance(b"Hermes needs your approval\r\nEnter to confirm");

        assert!(
            engine.detection_text(2).trim().is_empty(),
            "the ordinary two-row window is the blank terminal footer"
        );
        assert_eq!(
            engine.detection_text_non_empty(2),
            "Hermes needs your approval\nEnter to confirm"
        );
    }

    #[test]
    fn scrollback_offset_moves_clamps_and_resets() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 5, tx, budget_for_rows(20, 2_000)); // 5 visible rows
        feed_lines(&mut e, 50); // 50 lines → ~45 in scrollback

        assert_eq!(e.scroll_offset(), 0, "starts live at the bottom");

        e.scroll(10);
        assert_eq!(e.scroll_offset(), 10, "scrolls up 10 lines into history");
        assert!(!e.cursor().visible, "cursor hidden while scrolled back");

        e.scroll_to_top();
        let top = e.scroll_offset();
        assert!(top > 10, "top of history is well above the live bottom");
        e.scroll(1000);
        assert_eq!(
            e.scroll_offset(),
            top,
            "cannot scroll past the top of history"
        );

        e.scroll(-1000);
        assert_eq!(e.scroll_offset(), 0, "cannot scroll below the live bottom");
        e.scroll(5);
        e.scroll_to_bottom();
        assert_eq!(e.scroll_offset(), 0, "snaps back to live");
        assert!(e.cursor().visible, "cursor returns once live");
    }

    #[test]
    fn alt_screen_retains_bounded_capture_history_without_host_scrolling() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 5, tx, budget_for_rows(20, 20));
        e.advance(b"\x1b[?1049h"); // enter the alternate screen
        assert!(e.alt_screen());
        for i in 0..20 {
            e.advance(format!("alternate {i}\r\n").as_bytes());
        }
        assert!(
            e.history_len() > 0,
            "scrolled-off alternate rows are retained"
        );
        let capture = e.backend_capture(CaptureMode::RecentUnwrapped, 20, false, 4096);
        assert!(
            capture.text.contains("alternate 1"),
            "capture reaches rows no longer visible: {:?}",
            capture.text
        );
        e.scroll(5);
        assert_eq!(
            e.scroll_offset(),
            0,
            "the host viewport still never scrolls an alternate-screen app"
        );

        e.advance(b"\x1b[?1049l");
        assert!(!e.alt_screen());
        assert_eq!(
            e.history_len(),
            0,
            "alternate history is reclaimed instead of leaking into the primary screen"
        );
    }

    #[test]
    fn packed_alternate_history_is_reclaimed_on_exit() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 5, tx, budget_for_rows(20, 500));
        e.advance(b"\x1b[?1049h");
        feed_lines(&mut e, 300);
        e.finish_output_batch();
        assert!(e.history_metrics().packed_blocks.unwrap_or(0) > 0);

        e.advance(b"\x1b[?1049l");
        e.finish_output_batch();
        let metrics = e.history_metrics();
        assert_eq!(metrics.packed_blocks, Some(0));
        assert_eq!(metrics.packed_rows, Some(0));
    }

    #[test]
    fn alternate_history_displaces_primary_rows_only_as_it_grows() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(20, 5, tx, budget_for_rows(20, 20));
        feed_lines(&mut engine, 30);
        let primary_before = engine.history_len();
        assert_eq!(primary_before, 20);

        engine.advance(b"\x1b[?1049h");
        for i in 0..8 {
            engine.advance(format!("alternate {i}\r\n").as_bytes());
        }
        let alternate_rows = engine.history_len();
        assert!(alternate_rows > 0);
        engine.advance(b"\x1b[?1049l");

        let primary_after = engine.history_len();
        assert_eq!(
            primary_after + alternate_rows,
            primary_before,
            "alternate rows consume the shared budget one for one"
        );
        assert!(
            primary_after > primary_before / 2,
            "entering alternate mode alone does not discard half the primary transcript"
        );
    }

    #[test]
    fn alternate_scroll_mode_is_reported() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 5, tx, budget_for_rows(20, 2_000));
        // Alacritty follows the terminal default: alternate scrolling starts
        // enabled, and an application can explicitly turn it off.
        assert!(e.alternate_scroll());
        e.advance(b"\x1b[?1007l");
        assert!(!e.alternate_scroll());
        e.advance(b"\x1b[?1007h");
        assert!(e.alternate_scroll());
    }

    #[test]
    fn nested_keyboard_modes_are_tracked_across_config_updates() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 5, tx, budget_for_rows(20, 2_000));
        assert_eq!(e.keyboard_protocol(), KeyboardProtocol::Legacy);

        e.advance(b"\x1b[=31u");
        let all_flags = KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES
            | KittyKeyboardFlags::REPORT_EVENT_TYPES
            | KittyKeyboardFlags::REPORT_ALTERNATE_KEYS
            | KittyKeyboardFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
            | KittyKeyboardFlags::REPORT_ASSOCIATED_TEXT;
        let expected_protocol = KeyboardProtocol::Kitty { flags: all_flags };
        assert_eq!(e.keyboard_protocol(), expected_protocol);
        assert_eq!(
            KeyEncodingModes::from_engine(&e).protocol,
            expected_protocol,
            "pane key mode projection must retain every Kitty flag"
        );

        e.advance(b"\x1b[>1u");
        assert_eq!(
            e.keyboard_protocol(),
            KeyboardProtocol::Kitty {
                flags: KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES,
            }
        );

        e.advance(b"\x1b[=8u");
        assert_eq!(
            e.keyboard_protocol(),
            KeyboardProtocol::Kitty {
                flags: KittyKeyboardFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES,
            }
        );

        e.set_history_budget(budget_for_rows(20, 1_000));
        assert_eq!(
            e.keyboard_protocol(),
            KeyboardProtocol::Kitty {
                flags: KittyKeyboardFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES,
            },
            "changing scrollback settings must not disable the child keyboard protocol"
        );

        e.advance(b"\x1b[<u");
        assert_eq!(e.keyboard_protocol(), KeyboardProtocol::Legacy);
    }

    #[test]
    fn mouse_tracking_modes_are_detected() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 5, tx, budget_for_rows(20, 2_000));
        assert!(!e.mouse_report(), "no tracking by default");
        assert!(!e.sgr_mouse());
        // A TUI agent enabling normal + SGR mouse reporting (DECSET 1000, 1006).
        e.advance(b"\x1b[?1000h\x1b[?1006h");
        assert!(e.mouse_report(), "wheel should be forwarded to the app");
        assert!(e.sgr_mouse(), "reports use the SGR encoding");
        assert!(!e.mouse_drag(), "click-only tracking: no drag reports");
        // Button-event tracking (1002) adds press-and-move reporting.
        e.advance(b"\x1b[?1002h");
        assert!(e.mouse_drag(), "drag tracking requested");
        assert!(!e.mouse_motion(), "1002 is not any-motion hover tracking");
        // Any-motion tracking (1003) adds hover reporting too.
        e.advance(b"\x1b[?1003h");
        assert!(e.mouse_motion());
        // Disabling it hands the wheel back to luvus's scrollback.
        e.advance(b"\x1b[?1003l\x1b[?1002l\x1b[?1000l");
        assert!(!e.mouse_report());
        assert!(!e.mouse_drag());
        assert!(!e.mouse_motion());
    }

    #[test]
    fn pi_fullscreen_mouse_modes_are_detected() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 5, tx, budget_for_rows(20, 2_000));

        // Pi fullscreen enters the alternate screen, disables autowrap, and
        // enables normal, button-motion, focus, and SGR mouse reporting.
        e.advance(b"\x1b[?1049h\x1b[?7l\x1b[?1000h\x1b[?1002h\x1b[?1004h\x1b[?1006h");

        assert!(e.alt_screen());
        assert!(e.mouse_report());
        assert!(e.sgr_mouse());
    }

    #[test]
    fn codex_composer_region_finds_the_real_default_background_layout() {
        let (tx, _rx) = channel();
        let mut e = open_engine(40, 8, tx, budget_for_rows(40, 2_000));
        // Codex leaves one blank padding row above and below its `›` prompt.
        e.advance("\x1b[2;1H› Write tests".as_bytes());

        assert_eq!(
            e.codex_composer_region(),
            Some(CodexComposerRegion { top: 0, bottom: 2 })
        );

        // A prompt-looking transcript line without the padding geometry must
        // not be restyled as the active composer.
        e.advance(b"\x1b[1;1Htranscript\x1b[2;1H");
        assert_eq!(e.codex_composer_region(), None);
    }

    /// Rows 17 to 23 of an 80x24 Codex 0.174.0 screen on Windows, where
    /// ConPTY keeps the background-colour query from reaching Luvus.
    fn codex_region_for_rows(top: &str, bottom: &str) -> Option<CodexComposerRegion> {
        let (tx, _rx) = channel();
        let mut e = open_engine(80, 24, tx, budget_for_rows(80, 2_000));
        e.advance(
            format!(
                "\x1b[18;1H\x1b[2m• \x1b[0mOriented.\
                 \x1b[20;1H\x1b[38;5;244m{top}\x1b[0m\
                 \x1b[21;1H\x1b[1m›\x1b[0m \x1b[2mAsk Codex to do anything\x1b[0m\
                 \x1b[22;1H\x1b[38;5;244m{bottom}\x1b[0m\
                 \x1b[23;1H  mock-model low · D:\\work · Mock session\
                 \x1b[24;1H  ← for agents · ? for shortcuts\
                 \x1b[21;3H"
            )
            .as_bytes(),
        );
        e.codex_composer_region()
    }

    #[test]
    fn codex_composer_region_accepts_a_box_drawn_with_rails_or_blank_rows() {
        let rail = "─".repeat(80);
        let region = Some(CodexComposerRegion {
            top: 19,
            bottom: 21,
        });

        assert_eq!(codex_region_for_rows(&rail, &rail), region);
        assert_eq!(codex_region_for_rows("", ""), region);
    }

    #[test]
    fn codex_composer_region_rejects_an_unproven_rail() {
        let rail = "─".repeat(80);
        let short = "─".repeat(77);
        let titled = format!("─ Worked for 1m {}", "─".repeat(64));

        for (top, bottom) in [
            (rail.as_str(), ""),
            ("", rail.as_str()),
            (short.as_str(), rail.as_str()),
            (rail.as_str(), short.as_str()),
            (titled.as_str(), rail.as_str()),
            (rail.as_str(), titled.as_str()),
        ] {
            assert_eq!(
                codex_region_for_rows(top, bottom),
                None,
                "{top:?} {bottom:?}"
            );
        }
    }

    #[test]
    fn codex_composer_region_rejects_a_cursor_below_its_ruled_box() {
        let (tx, _rx) = channel();
        let mut e = open_engine(40, 10, tx, budget_for_rows(40, 2_000));
        let rail = "─".repeat(40);
        e.advance(
            format!("{rail}\r\n› old prompt\r\n{rail}\r\nAllow this command?\r\n{rail}\x1b[4;3H")
                .as_bytes(),
        );

        assert_eq!(e.codex_composer_region(), None);
    }

    #[test]
    fn claude_composer_requires_live_input_between_solid_rails() {
        let (tx, _rx) = channel();
        let mut e = open_engine(40, 10, tx, budget_for_rows(40, 2_000));
        let rail = "─".repeat(40);

        // Claude Code 2.1.283 hides the terminal cursor while drawing its own.
        e.advance(
            format!("\x1b[?25l\x1b[6;1H{rail}\x1b[7;1H❯\u{a0} \x1b[8;1H{rail}\x1b[7;3H").as_bytes(),
        );
        assert_eq!(e.claude_composer_evidence(), ClaudeComposerEvidence::Ready);

        e.advance("\x1b[2J\x1b[HChoose the text style that looks best\x1b[7;1H❯ 2. Dark mode\x1b[8;1H╌╌╌╌╌╌╌╌╌╌\x1b[7;4H".as_bytes());
        assert_eq!(
            e.claude_composer_evidence(),
            ClaudeComposerEvidence::Absent,
            "theme selection is not input"
        );

        e.advance(format!("\x1b[2J\x1b[H{rail}\x1b[2;1H❯ old prompt\x1b[3;1H{rail}\x1b[7;1HTrust this folder?\x1b[7;2H").as_bytes());
        assert_eq!(
            e.claude_composer_evidence(),
            ClaudeComposerEvidence::Absent,
            "old transcript is not input"
        );
    }

    #[test]
    fn claude_composer_marks_a_typed_divider_as_ambiguous() {
        let (tx, _rx) = channel();
        let mut e = open_engine(40, 10, tx, budget_for_rows(40, 2_000));
        let rail = "─".repeat(40);
        e.advance(format!("\x1b[1;1H{rail}\x1b[2;1H❯ input\x1b[4;1H{rail}\x1b[5;3Hmore input\x1b[8;1H{rail}\x1b[5;13H").as_bytes());
        assert_eq!(
            e.claude_composer_evidence(),
            ClaudeComposerEvidence::Ambiguous
        );

        // The divider may begin immediately after the prompt and still belong
        // to a valid multiline input. VT geometry cannot distinguish it from
        // the stale compact-composer case below.
        e.advance(
            format!("\x1b[2J\x1b[1;1H{rail}\x1b[2;1H❯ input\x1b[3;1H{rail}\x1b[5;3Hmore input\x1b[8;1H{rail}\x1b[5;13H")
                .as_bytes(),
        );
        assert_eq!(
            e.claude_composer_evidence(),
            ClaudeComposerEvidence::Ambiguous
        );

        // Divider text alone must not establish a composer.
        e.advance(b"\x1b[2;1H  input\x1b[5;13H");
        assert_eq!(e.claude_composer_evidence(), ClaudeComposerEvidence::Absent);
    }

    #[test]
    fn claude_composer_accepts_tall_multiline_input() {
        let (tx, _rx) = channel();
        let mut e = open_engine(40, 40, tx, budget_for_rows(40, 2_000));
        let rail = "─".repeat(40);
        e.advance(format!("\x1b[1;1H{rail}\x1b[2;1H❯ input\x1b[38;1H{rail}").as_bytes());
        for cursor_row in [2, 18, 19, 35] {
            e.advance(format!("\x1b[{cursor_row};3H").as_bytes());
            assert_eq!(
                e.claude_composer_evidence(),
                ClaudeComposerEvidence::Ready,
                "cursor row {cursor_row}"
            );
        }
        e.advance(b"\x1b[39;1Hother screen");
        assert_eq!(
            e.claude_composer_evidence(),
            ClaudeComposerEvidence::Absent,
            "cursor below composer"
        );
    }

    #[test]
    fn claude_composer_rejects_disconnected_stale_prompt_and_rail() {
        let (tx, _rx) = channel();
        let mut e = open_engine(40, 40, tx, budget_for_rows(40, 2_000));
        let rail = "─".repeat(40);

        // Rows 1-3 are a completed old composer. The cursor and later rail
        // belong to another interaction and must not revive that stale prompt.
        e.advance(
            format!(
                "\x1b[1;1H{rail}\x1b[2;1H❯ old prompt\x1b[3;1H{rail}\x1b[32;1HUnrelated interaction\x1b[34;1H{rail}\x1b[32;8H"
            )
            .as_bytes(),
        );

        assert_eq!(
            e.claude_composer_evidence(),
            ClaudeComposerEvidence::Ambiguous
        );
    }

    #[test]
    fn opencode_composer_requires_live_cursor_and_complete_box() {
        let (tx, _rx) = channel();
        let mut e = open_engine(40, 20, tx, budget_for_rows(40, 2_000));
        e.advance(b"\x1b[?1049h\x1b[2J\x1b[11;8H");
        assert!(!e.opencode_composer_ready(), "startup is blank");

        for row in 10..=13 {
            e.advance(format!("\x1b[{row};5H┃").as_bytes());
        }
        e.advance(b"\x1b[11;8H");
        assert!(!e.opencode_composer_ready(), "box is incomplete");

        e.advance(format!("\x1b[14;5H╹{}\x1b[11;8H", "▀".repeat(35)).as_bytes());
        assert!(e.opencode_composer_ready(), "empty live composer");

        e.advance(b"\x1b[11;8Hprefilled prompt\x1b[11;23H");
        assert!(e.opencode_composer_ready(), "prefilled live composer");

        e.advance(b"\x1b[?25l");
        assert!(!e.opencode_composer_ready(), "hidden cursor during redraw");
        e.advance(b"\x1b[?25h");

        e.advance(b"\x1b[2;2H");
        assert!(!e.opencode_composer_ready(), "old box is not live");
    }

    #[test]
    fn opencode_composer_rejects_a_short_border() {
        let (tx, _rx) = channel();
        let mut e = open_engine(40, 20, tx, budget_for_rows(40, 2_000));
        e.advance("\x1b[10;5H┃\x1b[11;5H┃\x1b[12;5H┃\x1b[13;5H┃\x1b[14;5H╹▀▀\x1b[11;8H".as_bytes());
        assert!(!e.opencode_composer_ready());
    }

    #[test]
    fn opencode_composer_accepts_a_centered_box_in_a_wide_pty() {
        let (tx, _rx) = channel();
        let mut e = open_engine(120, 32, tx, budget_for_rows(120, 2_000));
        // Captured from OpenCode 2.0.3 at 120 columns. The prompt is centered,
        // not anchored to the first few columns of the terminal.
        for row in 18..=21 {
            e.advance(format!("\x1b[{row};23H┃").as_bytes());
        }
        e.advance(format!("\x1b[22;23H╹{}\x1b[19;26H", "▀".repeat(80)).as_bytes());
        assert!(e.opencode_composer_ready());

        e.advance(b"\x1b[19;111H");
        assert!(!e.opencode_composer_ready(), "cursor beyond the lower edge");
    }

    #[test]
    fn opencode_composer_rejects_an_unproven_blank_edge() {
        let (tx, _rx) = channel();
        let mut e = open_engine(80, 24, tx, budget_for_rows(80, 2_000));
        for row in 12..=15 {
            e.advance(format!("\x1b[{row};12H┃").as_bytes());
        }
        e.advance(b"\x1b[13;15H");
        assert!(!e.opencode_composer_ready(), "undrawn edge is not proof");

        e.advance(b"\x1b[16;13Hpartial edge\x1b[13;15H");
        assert!(!e.opencode_composer_ready());
    }

    #[test]
    fn backend_capture_is_bounded_and_never_replays_unsafe_controls() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(30, 4, tx, budget_for_rows(30, 200));
        engine.advance(b"\x1b[31mred\x1b[0m\r\n\x1b]52;c;SECRET\x1b\\safe\r\n");

        let ansi = engine.backend_capture(CaptureMode::Visible, 4, true, 512);
        assert!(ansi.text.contains("\x1b["), "safe SGR styling is retained");
        assert!(!ansi.text.contains("\x1b]"), "OSC is never replayed");
        assert!(
            !ansi.text.contains("SECRET"),
            "OSC payload is not terminal text"
        );
        assert!(ansi.text.contains("safe"));

        let bounded = engine.backend_capture(CaptureMode::Visible, 4, false, 5);
        assert!(bounded.text.len() <= 5);
        assert!(bounded.truncated);
        assert!(std::str::from_utf8(bounded.text.as_bytes()).is_ok());
    }

    #[test]
    fn recent_capture_joins_soft_wrapped_rows() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(5, 3, tx, budget_for_rows(5, 200));
        engine.advance(b"abcdefghij\r\nnext\r\n");
        let capture = engine.backend_capture(CaptureMode::RecentUnwrapped, 3, false, 512);
        assert!(capture.text.contains("abcdefghij"), "{:?}", capture.text);
        assert!(capture.text.contains("next"), "{:?}", capture.text);
        assert!(capture.lines <= 3);
    }

    #[test]
    fn backend_capture_cursor_tracks_normalized_visible_and_unwrapped_text() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(5, 3, tx, budget_for_rows(5, 200));
        engine.advance(b"abcdefghij\r\nxy");

        let visible = engine.backend_capture(CaptureMode::Visible, 3, false, 512);
        assert_eq!(visible.cursor_padding_cells, 0);
        let visible_offset = visible.cursor_offset.expect("visible cursor");
        let mut marked: Vec<char> = visible.text.chars().collect();
        marked.insert(visible_offset, '|');
        assert!(marked.into_iter().collect::<String>().contains("xy|"));

        let recent = engine.backend_capture(CaptureMode::RecentUnwrapped, 3, false, 512);
        assert_eq!(recent.cursor_padding_cells, 0);
        let recent_offset = recent.cursor_offset.expect("unwrapped cursor");
        let mut marked: Vec<char> = recent.text.chars().collect();
        marked.insert(recent_offset, '|');
        assert!(
            marked
                .into_iter()
                .collect::<String>()
                .contains("abcdefghij\nxy|"),
            "{}",
            recent.text
        );

        let (tx, _rx) = channel();
        let mut wide = open_engine(5, 3, tx, budget_for_rows(5, 200));
        wide.advance("界".as_bytes());
        let capture = wide.backend_capture(CaptureMode::Visible, 3, false, 512);
        assert_eq!(capture.cursor_padding_cells, 0);
        assert_eq!(capture.cursor_offset, Some(1));
    }

    #[test]
    fn recent_capture_drops_cleared_rows_below_the_live_cursor() {
        let (tx, _rx) = channel();
        let mut engine = open_engine(20, 8, tx, budget_for_rows(20, 200));
        engine.advance(b"old output\r\nmore output");
        engine.advance(b"\x1b[2J\x1b[H$ ");

        let capture = engine.backend_capture(CaptureMode::RecentUnwrapped, 80, false, 4096);
        assert!(capture.text.ends_with("\n$"), "{}", capture.text);
        assert!(!capture.text.ends_with('\n'));
        assert_eq!(capture.cursor_offset, Some(capture.text.chars().count()));
        assert_eq!(capture.cursor_padding_cells, 1);
    }

    #[test]
    fn kitty_png_validation_keeps_rejected_images_and_cursor_out_of_grid() {
        fn command(data: &[u8]) -> Vec<u8> {
            const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = b"\x1b_Ga=T,f=100,s=1,v=1,i=37;".to_vec();
            for bytes in data.chunks(3) {
                let n = (u32::from(bytes[0]) << 16)
                    | (u32::from(*bytes.get(1).unwrap_or(&0)) << 8)
                    | u32::from(*bytes.get(2).unwrap_or(&0));
                out.extend([
                    B64[(n >> 18) as usize],
                    B64[((n >> 12) & 63) as usize],
                    if bytes.len() > 1 {
                        B64[((n >> 6) & 63) as usize]
                    } else {
                        b'='
                    },
                    if bytes.len() > 2 {
                        B64[(n & 63) as usize]
                    } else {
                        b'='
                    },
                ]);
            }
            out.extend_from_slice(b"\x1b\\");
            out
        }
        let (tx, rx) = channel();
        let mut e = open_engine(20, 10, tx, 64 * 1024);
        e.set_runtime_cell_pixels(1, 1);
        let mut bad = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        bad.extend(u32::MAX.to_be_bytes());
        bad.extend(u32::MAX.to_be_bytes());
        e.advance(&command(&bad));
        assert_eq!((e.cursor().x, e.cursor().y), (0, 0));
        assert!(e.kitty_visible_placements(1, 1).is_empty());
        assert!(
            matches!(rx.try_recv().unwrap(),InputAction::Bytes(bytes) if String::from_utf8_lossy(&bytes).contains("i=37;EINVAL"))
        );
        let png = crate::clipboard_image::encode_rgba_png(3, 2, |_, _| [1, 2, 3, 255]).unwrap();
        e.advance(&command(&png));
        assert_eq!((e.cursor().x, e.cursor().y), (3, 2));
        let visible = e.kitty_visible_placements(1, 1);
        assert_eq!(visible.len(), 1);
        assert_eq!((visible[0].grid_cols, visible[0].grid_rows), (3, 2));
    }

    #[test]
    fn kitty_tall_placement_scrolls_its_entire_height_before_text() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 5, tx, 64 * 1024);
        e.advance(&kitty_command("c=1,r=10"));
        e.advance(b"after");
        let p = e.kitty_visible_placements(10, 10);
        assert_eq!(p.len(), 1);
        let text_row = e.cursor().y as i32;
        assert!(
            p[0].viewport_row + p[0].grid_rows as i32 <= text_row,
            "image at {} must end before text at {text_row}",
            p[0].viewport_row
        );
    }

    #[test]
    fn kitty_scroll_region_and_c1_preserve_cursor_policy() {
        for origin in [false, true] {
            let (tx, _rx) = channel();
            let mut e = open_engine(20, 6, tx, 64 * 1024);
            e.advance(b"[2;5r");
            if origin {
                e.advance(b"[?6h");
            } else {
                e.advance(b"[2;1H");
            }
            e.advance(&kitty_command("c=1,r=10"));
            assert_eq!((e.cursor().x, e.cursor().y), (1, 4));
            let before = e.cursor();
            e.advance(&kitty_command("c=1,r=10,C=1"));
            assert_eq!((e.cursor().x, e.cursor().y), (before.x, before.y));
        }
    }

    #[test]
    fn kitty_apc_introducer_survives_every_split_after_text_and_csi() {
        let upload = kitty_command("c=1,r=1,C=1");
        let query = b"\x1b_Ga=q,i=9;AAAA\x1b\\";
        for command in [upload.as_slice(), query.as_slice()] {
            for split in 0..=command.len() {
                let (tx, rx) = channel();
                let mut e = open_engine(20, 5, tx, 64 * 1024);
                e.host_draw = Arc::new(std::sync::atomic::AtomicBool::new(true));
                e.advance(b"a\x1b[3;");
                let mut first = b"4H".to_vec();
                first.extend_from_slice(&command[..split]);
                e.advance(&first);
                let mut second = command[split..].to_vec();
                second.push(b'Z');
                e.advance(&second);
                assert_eq!((e.cursor().x, e.cursor().y), (4, 2), "split {split}");
                assert!(e.screen_rows()[2].starts_with("   Z"));
                if command == upload.as_slice() {
                    let p = e.kitty_visible_placements(10, 10);
                    assert_eq!(p.len(), 1, "split {split}");
                    assert_eq!((p[0].viewport_col, p[0].viewport_row), (3, 2));
                } else {
                    let crate::terminal::pty::InputAction::Bytes(reply) = rx.try_recv().unwrap()
                    else {
                        panic!("query reply at split {split}");
                    };
                    assert_eq!(reply, b"\x1b_Gi=9;OK\x1b\\");
                }
            }
        }
    }

    #[test]
    fn kitty_setting_toggle_preserves_sync_until_esu() {
        for initially_enabled in [false, true] {
            for split in 0..=ESU.len() {
                let (tx, _rx) = channel();
                let mut e = open_engine(20, 5, tx, 64 * 1024);
                e.kitty_pipeline.set(initially_enabled);
                e.advance(BSU);
                e.advance(b"A\x1b[3;");
                e.kitty_pipeline.set(!initially_enabled);
                e.advance(b"4HB");
                assert!(!e.screen_rows().join("").contains(['A', 'B']));
                e.advance(&ESU[..split]);
                if split < ESU.len() {
                    assert!(!e.screen_rows().join("").contains(['A', 'B']));
                }
                let mut rest = ESU[split..].to_vec();
                rest.push(b'C');
                e.advance(&rest);
                assert!(e.output_deadline().is_none());
                assert!(e.screen_rows()[0].starts_with('A'));
                assert!(e.screen_rows()[2].starts_with("   BC"));
                assert_eq!((e.cursor().x, e.cursor().y), (5, 2));
            }
        }
    }

    #[test]
    fn kitty_setting_toggle_preserves_partial_sync_markers_and_discards_held_commands() {
        for initially_enabled in [false, true] {
            for split in 1..BSU.len() {
                let (tx, _rx) = channel();
                let mut e = open_engine(20, 5, tx, 64 * 1024);
                e.kitty_pipeline.set(initially_enabled);
                e.advance(&BSU[..split]);
                e.kitty_pipeline.set(!initially_enabled);
                e.advance(&BSU[split..]);
                e.advance(b"A");
                assert!(!e.screen_rows()[0].contains('A'));
                e.advance(ESU);
                assert!(e.screen_rows()[0].starts_with('A'));
                assert!(e.output_deadline().is_none());
            }
            for split in 1..ESU.len() {
                let (tx, _rx) = channel();
                let mut e = open_engine(20, 5, tx, 64 * 1024);
                e.kitty_pipeline.set(initially_enabled);
                e.advance(BSU);
                e.advance(b"A");
                e.advance(&kitty_command("c=1,r=1"));
                e.advance(b"B");
                e.advance(&ESU[..split]);
                assert!(!e.screen_rows()[0].contains('A'));
                e.kitty_pipeline.set(!initially_enabled);
                let mut rest = ESU[split..].to_vec();
                rest.push(b'C');
                e.advance(&rest);
                assert!(e.screen_rows()[0].starts_with("ABC"));
                assert!(!e.has_kitty_graphics());
                assert!(e.output_deadline().is_none());
            }
            let (tx, _rx) = channel();
            let mut e = open_engine(20, 5, tx, 64 * 1024);
            e.kitty_pipeline.set(initially_enabled);
            e.advance(BSU);
            e.advance(b"A");
            e.advance(&kitty_command("c=1,r=1"));
            e.advance(b"B");
            let deadline = e.output_deadline().unwrap();
            e.kitty_pipeline.set(!initially_enabled);
            assert!(e.expire_output(deadline));
            assert!(e.screen_rows()[0].starts_with("AB"));
            assert!(!e.has_kitty_graphics());
        }
    }

    #[test]
    fn kitty_setting_toggle_discards_partial_apc_and_transfer_but_preserves_text() {
        let command = kitty_command("c=1,r=1,C=1");
        for initially_enabled in [false, true] {
            for split in 1..command.len() {
                let (tx, _rx) = channel();
                let mut e = open_engine(20, 5, tx, 64 * 1024);
                e.kitty_pipeline.set(initially_enabled);
                e.advance(&command[..split]);
                e.kitty_pipeline.set(!initially_enabled);
                e.advance(&command[split..]);
                e.advance(b"X");
                assert!(e.screen_rows()[0].starts_with('X'), "split {split}");
                assert!(!e.has_kitty_graphics(), "split {split}");
            }
            for split in 1.."日".len() {
                let (tx, _rx) = channel();
                let mut e = open_engine(20, 5, tx, 64 * 1024);
                e.kitty_pipeline.set(initially_enabled);
                // Force the graphics slow path when enabled, including UTF8 carry.
                let mut first = b"\x1b_Ga=d,q=2;\x1b\\".to_vec();
                first.extend_from_slice(&"日".as_bytes()[..split]);
                e.advance(&first);
                e.kitty_pipeline.set(!initially_enabled);
                e.advance(&"日".as_bytes()[split..]);
                e.advance(b"X");
                assert!(e.screen_rows()[0].starts_with("日X"));
            }
        }
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 5, tx, 64 * 1024);
        e.advance(b"\x1b_Ga=T,f=24,s=2,v=1,i=5,c=1,r=1,C=1,q=2,m=1;AAAA\x1b\\");
        let generation = e.kitty_pipeline.generation();
        e.kitty_pipeline.set(true);
        assert_eq!(e.kitty_pipeline.generation(), generation);
        e.kitty_pipeline.set(false);
        e.kitty_pipeline.set(true);
        e.advance(b"\x1b_Gm=0;AAAA\x1b\\");
        assert!(!e.has_kitty_graphics());
        e.advance(&command);
        assert!(e.has_kitty_graphics());
    }

    #[test]
    fn kitty_nested_bsu_keeps_graphics_and_cursor_order_across_reads() {
        for split in 0..=BSU.len() {
            let (tx, _rx) = channel();
            let mut e = open_engine(20, 5, tx, 64 * 1024);
            e.advance(BSU);
            e.advance(&BSU[..split]);
            let mut rest = BSU[split..].to_vec();
            rest.extend_from_slice(b"\x1b[3;4H");
            e.advance(&rest);
            e.advance(&kitty_command("c=1,r=1,C=1"));
            e.advance(&ESU[..split]);
            let mut tail = ESU[split..].to_vec();
            tail.push(b'Z');
            e.advance(&tail);
            let p = e.kitty_visible_placements(10, 10);
            assert_eq!(
                (p[0].viewport_col, p[0].viewport_row),
                (3, 2),
                "split {split}"
            );
            assert_eq!((e.cursor().x, e.cursor().y), (4, 2));
            assert!(e.output_deadline().is_none());
        }
    }

    #[test]
    fn kitty_crop_and_sync_query_use_effective_state() {
        let (tx, rx) = channel();
        let mut e = open_engine(20, 8, tx, 64 * 1024);
        e.set_runtime_cell_pixels(10, 10);
        e.advance(BSU);
        e.advance(b"\x1b_Ga=q,i=3;AAAA\x1b\\");
        assert!(rx.try_recv().is_ok(), "query replies before ESU/timeout");
        assert!(e.output_deadline().is_some());
        e.advance(ESU);
        // 4000 raw bytes encode to 5336 bytes (two trailing pads).
        // Build valid payload without depending on a public base64 API.
        let header = b"\x1b_Ga=T,f=32,s=100,v=10,i=5,x=90,w=10,q=2;";
        let mut cmd = header.to_vec();
        cmd.extend(std::iter::repeat_n(b'A', 5334));
        cmd.extend_from_slice(b"==\x1b\\");
        e.advance(&cmd);
        let p = e.kitty_visible_placements(10, 10);
        assert_eq!((p[0].grid_cols, p[0].grid_rows), (1, 1));
        assert_eq!((e.cursor().x, e.cursor().y), (1, 1));
    }

    #[test]
    fn kitty_visible_delete_preserves_scrollback_and_retransmit_unplaces() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 5, tx, 64 * 1024);
        e.advance(&kitty_command("c=1,r=1,C=1"));
        e.advance(b"\n\n\n\n\n");
        e.advance(b"\x1b_Ga=p,i=4,c=1,r=1,C=1,q=2;\x1b\\");
        e.advance(b"\x1b_Ga=d,d=A,q=2;\x1b\\");
        let p = e.kitty_visible_placements(10, 10);
        assert_eq!(p.len(), 1);
        assert!(p[0].viewport_row < 0);
        assert_eq!(e.graphics.retained_images().len(), 1);
        e.advance(&kitty_command("c=1,r=1,C=1"));
        let p = e.kitty_visible_placements(10, 10);
        assert_eq!(
            p.len(),
            1,
            "a=T replaces placements, then creates one new placement"
        );
        assert!(p[0].viewport_row >= 0);
    }

    #[test]
    fn kitty_worker_observes_geometry_before_accept_and_each_output_batch() {
        for old in [(0, 0), (20, 20)] {
            let cells = crate::terminal::kitty_graphics::current_runtime_cells();
            let (tx, _rx) = channel();
            let mut e = open_engine(20, 8, tx, 64 * 1024);
            e.set_runtime_cell_pixels(old.0, old.1);
            // Simulate the worker waiting after creating an engine but before
            // the app accepts it. It already shares the foreground source.
            crate::terminal::kitty_graphics::install_runtime_cells((10, 10));
            let mut payload = Vec::new();
            // 20x10 RGBA = 800 bytes, represented by 1068 base64 bytes.
            payload.extend(std::iter::repeat_n(b'A', 1067));
            payload.push(b'=');
            let mut cmd = b"\x1b_Ga=T,f=32,s=20,v=10,i=5,q=2;".to_vec();
            cmd.extend(payload);
            cmd.extend_from_slice(b"\x1b\\");
            e.advance(&cmd);
            assert_eq!((e.cursor().x, e.cursor().y), (2, 1));
            crate::terminal::kitty_graphics::install_runtime_cells((5, 5));
            e.advance(&cmd);
            assert_eq!((e.cursor().x, e.cursor().y), (6, 3));
            crate::terminal::kitty_graphics::install_runtime_cells(cells);
        }
    }

    #[test]
    fn kitty_reflow_resolves_dependent_temporary_anchors() {
        let (tx, _rx) = channel();
        let mut e = open_engine(24, 8, tx, 64 * 1024);
        e.advance(b"abcdefghijklmnopqrst");
        e.advance(&kitty_command("c=1,r=1,C=1"));
        e.advance(b"uvwx");
        e.resize(8, 8);
        let placed = e.kitty_visible_placements(10, 10);
        assert_eq!(placed.len(), 1);
        assert_eq!((placed[0].viewport_col, placed[0].viewport_row), (4, 0));
        assert!(e.visible_rows()[0].starts_with("qrstuvwx"));
    }

    #[test]
    fn kitty_wide_reflow_tracks_actual_source_cell_boundary() {
        // Q wraps onto the next source row, exercising the buffered-suffix
        // path as well as the newly allocated row path.
        for tail in ["", "Q"] {
            let (tx, _rx) = channel();
            let mut e = open_engine(12, 8, tx, 64 * 1024);
            e.advance(b"abcdefg");
            e.advance(&kitty_command("c=1,r=1,C=1"));
            e.advance(format!("界xyz{tail}").as_bytes());
            e.resize(8, 8);
            let placed = e.kitty_visible_placements(10, 10);
            assert_eq!(placed[0].viewport_col, 0, "tail {tail}");
            assert!(e.visible_rows().iter().any(|row| row.starts_with("界xyz")));
            e.resize(12, 8);
            let placed = e.kitty_visible_placements(10, 10);
            assert_eq!(placed[0].viewport_col, 7, "tail {tail}");
        }
    }

    #[test]
    fn kitty_grow_wide_boundary_keeps_unmoved_anchor_column() {
        let (tx, _rx) = channel();
        let mut e = open_engine(8, 8, tx, 64 * 1024);
        e.advance(b"abcdefghX");
        e.advance(&kitty_command("c=1,r=1,C=1"));
        e.advance("界yz".as_bytes());
        e.resize(10, 8);
        let placed = e.kitty_visible_placements(10, 10);
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].viewport_col, 0);
    }

    #[test]
    fn kitty_unfinished_sync_uses_vte_deadline_without_more_output() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 5, tx, 64 * 1024);
        assert!(e.output_deadline().is_none());
        e.advance(b"\x1b[?2026h\x1b[3;4Hprompt");
        assert!(!e.screen_rows().join("").contains("prompt"));
        let deadline = e.output_deadline().expect("VTE sync timeout is armed");
        assert!(!e.expire_output(deadline - std::time::Duration::from_millis(1)));
        assert!(e.expire_output(deadline));
        assert!(e.screen_rows().join("").contains("prompt"));
        assert!(e.output_deadline().is_none());
        assert!(!e.expire_output(deadline));
    }

    fn kitty_command(extra: &str) -> Vec<u8> {
        format!("\x1b_Ga=T,f=32,s=1,v=1,i=4,q=2,{extra};AAAAAA==\x1b\\").into_bytes()
    }

    #[test]
    fn kitty_sync_hold_bounds_payload_and_zero_payload_commands() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 5, tx, 64 * 1024);
        e.advance(b"\x1b[?2026h\x1b[3;4H");
        for _ in 0..20_000 {
            e.advance(b"\x1b_Ga=d,q=2;\x1b\\");
            assert!(e.sync_held_bytes <= SYNC_HOLD_LIMIT);
        }
        e.advance(&kitty_command("c=1,r=1,C=1"));
        // The bounded hold must have committed in arrival order even without ESU.
        assert!(e.sync_hold.is_none());
        let placements = e.kitty_visible_placements(10, 10);
        assert_eq!(
            (placements[0].viewport_col, placements[0].viewport_row),
            (3, 2)
        );
    }

    #[test]
    fn kitty_sync_hold_counts_payload_metadata_and_preserves_order() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 5, tx, 64 * 1024);
        e.advance(b"\x1b[?2026h\x1b[3;4H");
        let mut command = b"\x1b_Ga=T,f=32,s=1,v=1,i=4,q=2,C=1;".to_vec();
        command.extend(std::iter::repeat_n(b'A', SYNC_HOLD_LIMIT * 2));
        command.extend_from_slice(b"\x1b\\");
        e.advance(&command);
        assert!(
            e.sync_hold.is_none(),
            "oversized decoded payload flushes before append"
        );
        e.advance(b"X");
        assert_eq!((e.cursor().x, e.cursor().y), (4, 2));
        e.advance(b"\x1b[?2026h");
        let mut metadata = b"\x1b_Ga=d,q=2,Z=".to_vec();
        metadata.extend(std::iter::repeat_n(b'1', SYNC_HOLD_LIMIT));
        metadata.extend_from_slice(b";\x1b\\");
        e.advance(&metadata);
        assert!(e.sync_hold.is_none(), "metadata is not free");
        assert_eq!(e.sync_held_bytes, 0);
    }

    #[test]
    fn kitty_gc_never_commits_a_scan_across_scroll() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 5, tx, 8 * 1024 * 1024);
        e.advance(&vec![b'\n'; 400]);
        // Put an anchor just past the first bounded scan step in retained history.
        let anchor_line = e.term.grid().topmost_line().0 + 130;
        let mut placements = e.graphics.drain(&kitty_command("c=1,r=400,C=1"));
        for event in placements.drain(..) {
            if let crate::terminal::kitty_graphics::StreamEvent::Command(command) = event {
                for action in e.graphics.apply(command) {
                    if let crate::terminal::kitty_graphics::GraphicsAction::Place(placement) =
                        action
                    {
                        let anchor = e.graphics.alloc_anchor(0);
                        e.term.grid_mut()[Line(anchor_line)].set_graphics_anchor(anchor);
                        e.graphics.record(anchor, 0, placement);
                    }
                }
            }
        }
        e.collect_graphics_garbage();
        e.advance(&[b'\n'; 10]);
        for _ in 0..10 {
            e.collect_graphics_garbage();
        }
        assert!(
            e.graphics.has_placements(),
            "moving rows invalidates the old scan"
        );
    }

    /// Pi alt-screen `doRender`: 2026 + row writes + CUP to fake caret + hide.
    #[test]
    fn pi_sync_frame_cursor_follows_final_cup_not_row_tail() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 4, tx, budget_for_rows(20, 20));
        // Row 0 full of x (last cell col 19). Row 1: "> " + reverse space + pad.
        // Then CUP to row 1 col 2 (1-based 2;3) and hide — Pi marker after prompt.
        e.advance(
            b"\x1b[?2026h\
\x1b[1;1H\x1b[2Kxxxxxxxxxxxxxxxxxxxx\
\x1b[2;1H\x1b[2K> \x1b[7m \x1b[27m               \
\x1b[2;3H\x1b[?25l\
\x1b[?2026l",
        );
        let cur = e.cursor();
        assert_eq!((cur.x, cur.y), (2, 1), "cursor after complete 2026 frame");
        assert!(!cur.visible, "Pi default hide");

        let mut reversed = Vec::new();
        e.for_each_cell(&mut |row, col, _, cell| {
            if cell.mods.contains(Modifier::REVERSED) {
                reversed.push((row, col));
            }
        });
        assert_eq!(
            reversed,
            vec![(1, 2)],
            "ESC[7m space at caret, not row tail"
        );
    }

    #[test]
    fn pi_sync_frame_without_closing_esu_does_not_apply_row_writes() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 4, tx, budget_for_rows(20, 20));
        e.advance(b"\x1b[2;3H\x1b[?25h");
        let before = e.cursor();
        e.advance(b"\x1b[?2026h\x1b[1;1H\x1b[2Kxxxxxxxxxxxxxxxxxxxx");
        let mid = e.cursor();
        assert_eq!(
            (mid.x, mid.y),
            (before.x, before.y),
            "open 2026 buffers; cursor stays at last committed CUP"
        );
    }

    #[test]
    fn pi_cursor_marker_apc_is_not_a_grid_cell() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 3, tx, budget_for_rows(20, 20));
        e.advance(b"> \x1b_pi:c\x07\x1b[7m \x1b[27mhi");
        let text = e.visible_rows().join("");
        assert!(
            !text.contains("pi:c"),
            "APC marker must not become cells: {text:?}"
        );
        let mut reversed = Vec::new();
        e.for_each_cell(&mut |row, col, _, cell| {
            if cell.mods.contains(Modifier::REVERSED) {
                reversed.push((row, col, cell.fg));
            }
        });
        assert_eq!(reversed.len(), 1, "one reverse caret: {reversed:?}");
        assert_eq!(reversed[0].0, 0);
        assert_eq!(reversed[0].1, 2);
    }

    fn appearance_open_engine(
        background: [u8; 3],
        scheme: ColorScheme,
    ) -> (AlacrittyEngine, std::sync::mpsc::Receiver<InputAction>) {
        let (tx, rx) = channel();
        let appearance = PaneAppearance {
            background,
            scheme,
            host: None,
        };
        let engine =
            AlacrittyEngine::with_appearance(40, 5, tx, budget_for_rows(40, 20), appearance);
        (engine, rx)
    }

    fn recv_bytes(rx: &std::sync::mpsc::Receiver<InputAction>) -> Vec<u8> {
        match rx.try_recv() {
            Ok(InputAction::Bytes(bytes)) => bytes,
            Ok(InputAction::Submit { .. }) => panic!("expected PTY reply, got submit"),
            Err(error) => panic!("expected PTY reply: {error}"),
        }
    }

    #[test]
    fn osc11_query_replies_with_theme_background_for_bel_and_st() {
        let bg = [0x1e, 0x20, 0x30];
        let (mut engine, rx) = appearance_open_engine(bg, ColorScheme::Dark);
        engine.advance(b"\x1b]11;?\x07");
        let bel = recv_bytes(&rx);
        assert_eq!(bel, b"\x1b]11;rgb:1e1e/2020/3030\x07");
        assert_eq!(engine.visible_rows()[0].trim(), "");

        engine.advance(b"\x1b]11;?\x1b\\");
        let st = recv_bytes(&rx);
        assert_eq!(st, b"\x1b]11;rgb:1e1e/2020/3030\x1b\\");
        assert_eq!(engine.visible_rows()[0].trim(), "");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn osc11_set_color_does_not_reply_or_print_the_payload() {
        let (mut engine, rx) = appearance_open_engine([0x11, 0x22, 0x33], ColorScheme::Dark);
        engine.advance(b"\x1b]11;rgb:aa/bb/cc\x07hello");
        assert!(
            rx.try_recv().is_err(),
            "OSC 11 set must not emit a query reply"
        );
        assert_eq!(engine.visible_rows()[0].trim_end(), "hello");
    }

    #[test]
    fn mode_2031_queries_and_notifications_follow_engine_appearance() {
        let (mut engine, rx) = appearance_open_engine([0x1e, 0x20, 0x30], ColorScheme::Dark);

        engine.advance(b"\x1b[?2031$p\x1b[?996n");
        assert_eq!(recv_bytes(&rx), b"\x1b[?2031;2$y");
        assert_eq!(recv_bytes(&rx), b"\x1b[?997;1n");

        engine.advance(b"\x1b[?2031h\x1b[?2031$p");
        assert_eq!(recv_bytes(&rx), b"\x1b[?2031;1$y");

        engine.set_appearance(PaneAppearance {
            background: [0xf2, 0xe5, 0xbc],
            scheme: ColorScheme::Light,
            host: None,
        });
        assert_eq!(recv_bytes(&rx), b"\x1b[?997;2n");
        engine.advance(b"\x1b[?996n");
        assert_eq!(recv_bytes(&rx), b"\x1b[?997;2n");

        engine.advance(b"\x1b[?2031l\x1b[?2031$p");
        assert_eq!(recv_bytes(&rx), b"\x1b[?2031;2$y");
        engine.set_appearance(PaneAppearance::default());
        assert!(rx.try_recv().is_err(), "disabled mode must not notify");

        engine.advance(b"\x1b[?2040$p");
        assert_eq!(recv_bytes(&rx), b"\x1b[?2040;0$y");
    }

    #[test]
    fn host_palette_queries_follow_the_host_until_the_child_sets_a_color() {
        let mut palette = [[0; 3]; 16];
        palette[1] = [0xcc, 0x24, 0x1d];
        let host = crate::terminal::theme_probe::TerminalColors {
            fg: [0xeb, 0xdb, 0xb2],
            bg: [0x28, 0x28, 0x28],
            palette,
            palette_mask: 1 << 1,
        };
        let (mut engine, rx) = appearance_open_engine(host.bg, ColorScheme::Dark);
        engine.set_appearance(PaneAppearance::from_terminal_colors(&host));
        engine.advance(b"\x1b[?2031h");
        assert!(
            rx.try_recv().is_err(),
            "subscribing does not invent a change"
        );

        engine.advance(b"\x1b]10;?\x07");
        assert_eq!(recv_bytes(&rx), b"\x1b]10;rgb:ebeb/dbdb/b2b2\x07");
        engine.advance(b"\x1b]11;?\x07");
        assert_eq!(recv_bytes(&rx), b"\x1b]11;rgb:2828/2828/2828\x07");
        engine.advance(b"\x1b]4;1;?\x07");
        assert_eq!(recv_bytes(&rx), b"\x1b]4;1;rgb:cccc/2424/1d1d\x07");
        engine.advance(b"\x1b]4;2;?\x07");
        assert!(
            rx.try_recv().is_err(),
            "unreported palette slots stay unset"
        );

        engine.advance(b"\x1b]11;rgb:01/02/03\x07");
        let mut light = host.clone();
        light.bg = [0xfb, 0xf1, 0xc7];
        light.fg = [0x3c, 0x38, 0x36];
        engine.set_appearance(PaneAppearance::from_terminal_colors(&light));
        assert_eq!(recv_bytes(&rx), b"\x1b[?997;2n");
        engine.set_appearance(PaneAppearance::from_terminal_colors(&light));
        assert!(
            rx.try_recv().is_err(),
            "the same appearance is not notified twice"
        );

        engine.advance(b"\x1b]11;?\x07");
        assert_eq!(
            recv_bytes(&rx),
            b"\x1b]11;rgb:0101/0202/0303\x07",
            "a child background survives the host update"
        );
        engine.advance(b"\x1b]10;?\x07");
        assert_eq!(recv_bytes(&rx), b"\x1b]10;rgb:3c3c/3838/3636\x07");
        engine.advance(b"\x1b]111\x07\x1b]11;?\x07");
        assert_eq!(
            recv_bytes(&rx),
            b"\x1b]11;rgb:fbfb/f1f1/c7c7\x07",
            "reset restores host"
        );

        engine.advance(b"\x1b]11;?\x07\x1b]11;#010203\x07");
        assert_eq!(
            recv_bytes(&rx),
            b"\x1b]11;rgb:fbfb/f1f1/c7c7\x07",
            "a query must not see a setter later in the same chunk"
        );
        engine.advance(b"\x1b]11;?\x07");
        assert_eq!(
            recv_bytes(&rx),
            b"\x1b]11;rgb:0101/0202/0303\x07",
            "#010203 is a child color"
        );

        engine.advance(b"\x1b]4;1;rgb:ff/00/00;2;rgb:00/ff/00\x07");
        engine.advance(b"\x1b]4;1;?\x07");
        assert_eq!(
            recv_bytes(&rx),
            b"\x1b]4;1;rgb:ffff/0000/0000\x07",
            "grouped slot 1"
        );
        engine.advance(b"\x1b]4;2;?\x07");
        assert_eq!(recv_bytes(&rx), b"\x1b]4;2;rgb:0000/ffff/0000\x07");
        engine.advance(b"\x1b]104;1;2\x07\x1b]4;1;?\x07");
        assert_eq!(recv_bytes(&rx), b"\x1b]4;1;rgb:cccc/2424/1d1d\x07");
        engine.advance(b"\x1b]4;2;?\x07");
        assert!(
            rx.try_recv().is_err(),
            "a grouped reset restores both slots"
        );
    }

    #[test]
    fn child_color_updates_follow_parser_order_and_keep_invalid_values() {
        let mut palette = [[0; 3]; 16];
        palette[1] = [0xcc, 0x24, 0x1d];
        let host = crate::terminal::theme_probe::TerminalColors {
            fg: [0xeb, 0xdb, 0xb2],
            bg: [0x28, 0x28, 0x28],
            palette,
            palette_mask: 1 << 1,
        };
        let (mut engine, rx) = appearance_open_engine(host.bg, ColorScheme::Dark);
        engine.set_appearance(PaneAppearance::from_terminal_colors(&host));

        assert_eq!(parse_hash_rgb("#000000"), Some([0, 0, 0]));
        assert_eq!(parse_hash_rgb("#fff"), Some([255, 255, 255]));
        assert_eq!(parse_hash_rgb("#ffff00000000"), Some([255, 0, 0]));
        assert_eq!(parse_hash_rgb("#aé"), None);
        assert_eq!(parse_hash_rgb("#0é000"), None);

        engine.advance(b"\x1b]11;rgb:01/02/03\x07");
        engine.advance(b"\x1b]11;not-a-color\x07");
        engine.advance(b"\x1b]11;#a\xC3\xA9\x07");
        engine.advance(b"\x1b]11;#0\xC3\xA9000\x07");
        engine.advance(b"\x1b]11;?\x07");
        assert_eq!(
            recv_bytes(&rx),
            b"\x1b]11;rgb:0101/0202/0303\x07",
            "an invalid background setter keeps the child color"
        );

        engine.advance(b"\x1b]4;1;rgb:ff/00/00\x07\x1b]4;1;invalid\x07");
        engine.advance(b"\x1b]4;1;?\x07");
        assert_eq!(
            recv_bytes(&rx),
            b"\x1b]4;1;rgb:ffff/0000/0000\x07",
            "an invalid palette setter keeps the child color"
        );

        engine.advance(b"\x1b]4;1;?;2;?\x07");
        assert_eq!(
            recv_bytes(&rx),
            b"\x1b]4;1;rgb:ffff/0000/0000\x07",
            "a grouped query must not clear the saved slot"
        );
        assert!(
            rx.try_recv().is_err(),
            "an unreported grouped query stays unset"
        );

        engine.advance(b"\x1b]4;1;?;2;#00ff00\x07");
        assert_eq!(recv_bytes(&rx), b"\x1b]4;1;rgb:ffff/0000/0000\x07");
        engine.advance(b"\x1b]4;2;?\x07");
        assert_eq!(recv_bytes(&rx), b"\x1b]4;2;rgb:0000/ffff/0000\x07");
        engine.advance(b"\x1b]4;1;?\x07");
        assert_eq!(recv_bytes(&rx), b"\x1b]4;1;rgb:ffff/0000/0000\x07");

        engine.advance(b"\x1b]4;2;rgb:00/00/ff\x07");
        engine.advance(b"\x1b]4;1;?;2;#000000;1;#00ff00\x07");
        assert_eq!(
            recv_bytes(&rx),
            b"\x1b]4;1;rgb:ffff/0000/0000\x07",
            "a query is answered before a later setter in the same OSC"
        );
        engine.advance(b"\x1b]4;1;?\x07");
        assert_eq!(recv_bytes(&rx), b"\x1b]4;1;rgb:0000/ffff/0000\x07");
        engine.advance(b"\x1b]4;2;?\x07");
        assert_eq!(recv_bytes(&rx), b"\x1b]4;2;rgb:0000/0000/0000\x07");

        engine.advance(b"\x1b]10;?;#ff0000\x07");
        assert_eq!(
            recv_bytes(&rx),
            b"\x1b]10;rgb:ebeb/dbdb/b2b2\x07",
            "OSC 10 query uses the foreground slot, not the next color"
        );
        engine.advance(b"\x1b]11;?\x07");
        assert_eq!(
            recv_bytes(&rx),
            b"\x1b]11;rgb:ffff/0000/0000\x07",
            "the following OSC 10 parameter advances to the background"
        );

        engine.advance(b"\x1b]4;1;rgb:ff/00/00\x07\x1b]4;2;rgb:00/ff/00\x07");
        engine.advance(b"\x1b]104;1\x07");
        engine.advance(b"\x1b]4;1;?\x07");
        assert_eq!(recv_bytes(&rx), b"\x1b]4;1;rgb:cccc/2424/1d1d\x07");
        engine.advance(b"\x1b]4;2;?\x07");
        assert_eq!(
            recv_bytes(&rx),
            b"\x1b]4;2;rgb:0000/ffff/0000\x07",
            "OSC 104 with an index resets only that slot"
        );
        engine.advance(b"\x1b]104\x07\x1b]4;2;?\x07");
        assert!(
            rx.try_recv().is_err(),
            "OSC 104 without indexes resets the palette"
        );
    }

    #[test]
    fn clearing_host_appearance_keeps_child_default_colors() {
        let (mut engine, rx) = appearance_open_engine([0x11, 0x11, 0x11], ColorScheme::Dark);
        engine.advance(b"\x1b]10;rgb:aa/bb/cc\x07\x1b]11;rgb:01/02/03\x07");
        engine.set_appearance(PaneAppearance {
            background: [0x1e, 0x20, 0x30],
            scheme: ColorScheme::Dark,
            host: None,
        });
        engine.advance(b"\x1b]10;?\x07");
        assert_eq!(recv_bytes(&rx), b"\x1b]10;rgb:aaaa/bbbb/cccc\x07");
        engine.advance(b"\x1b]11;?\x07");
        assert_eq!(recv_bytes(&rx), b"\x1b]11;rgb:0101/0202/0303\x07");
    }

    #[test]
    fn osc7501_reports_are_coalesced_and_query_echoes_terminator() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
        engine.advance(
            b"\x1b]7501;state=working:app=build:progress=40\x07\x1b]7501;state=done:app=build\x1b\\",
        );
        let store = engine.take_pending_program_status().unwrap();
        let record = store.effective().unwrap();
        assert_eq!(
            record.state,
            crate::terminal::program_status::ProgramState::Done
        );
        assert_eq!(record.app.as_deref(), Some("build"));
        assert!(rx.try_recv().is_err());

        engine.advance(b"\x1b]7501;?\x07");
        assert_eq!(recv_bytes(&rx), b"\x1b]7501;?\x07");
    }

    #[test]
    fn osc7501_prompt_and_invalid_control_clear_transient_state() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
        engine.advance(b"\x1b]7501;state=working\x07");
        assert!(engine.take_pending_program_status().is_some());
        engine.advance(b"\x1b]133;A\x07");
        assert!(engine
            .take_pending_program_status()
            .is_some_and(|store| store.is_empty()));

        engine.advance(b"\x1b]7501;state=wo\x01rking\x07");
        assert!(engine.take_pending_program_status().is_none());
    }

    #[test]
    fn osc7501_snapshot_reduces_bursts_without_losing_clears() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
        for i in 0..256 {
            engine.advance(format!("\x1b]7501;state=working:id=worker/{i}\x07").as_bytes());
        }
        engine.advance(b"\x1b]7501;state=clear:id=worker\x07\x1b]7501;state=done:id=worker\x07");
        let store = engine.take_pending_program_status().unwrap();
        assert_eq!(store.records().count(), 1);
        assert_eq!(
            store.effective().unwrap().state,
            crate::terminal::program_status::ProgramState::Done
        );
        assert!(engine.take_pending_program_status().is_none());
        // Invalid replacements leave all existing metadata untouched.
        engine.advance(b"\x1b]7501;state=error:id=worker:msg=YQ=\x07");
        assert!(engine.take_pending_program_status().is_none());
        engine.advance(b"\x1b]7501;state=clear\x07");
        assert!(engine.take_pending_program_status().unwrap().is_empty());
    }

    #[test]
    fn osc7501_non_utf8_ids_cannot_clear_root() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
        engine.advance(b"\x1b]7501;state=working\x07");
        engine.take_pending_program_status();
        engine.advance(b"\x1b]7501;state=clear:id=\xff\x07");
        assert!(engine.take_pending_program_status().is_none());
        let mut bytes = b"\x1b]7501;state=done:msg=".to_vec();
        bytes.extend(std::iter::repeat_n(0xff, 2733));
        bytes.push(7);
        engine.advance(&bytes);
        assert!(engine.take_pending_program_status().is_none());
        engine.advance(b"\x1b]7501;state=idle:id=child\x07");
        let store = engine.take_pending_program_status().unwrap();
        assert_eq!(store.records().count(), 2);
    }

    #[test]
    fn osc7501_reset_prompt_alternate_and_exit_lifetimes() {
        use crate::terminal::program_status::ProgramState;
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
        engine.advance(b"\x1b]7501;state=done:id=result\x07\x1b]7501;state=blocked:id=work\x07");
        engine.take_pending_program_status();
        engine.advance(b"\x1b[?1049h\x1b[?1049l\x1b[!p");
        assert!(engine.take_pending_program_status().is_none());
        engine.program_status_process_exited();
        let store = engine.take_pending_program_status().unwrap();
        assert_eq!(store.records().count(), 1);
        assert_eq!(store.effective().unwrap().state, ProgramState::Done);
        engine.advance(b"\x1b]7501;state=working:id=work\x07\x1b]133;A;cl=m\x1b\\");
        assert_eq!(
            engine
                .take_pending_program_status()
                .unwrap()
                .records()
                .count(),
            1
        );
        engine.advance(b"\x1bc");
        assert!(engine.take_pending_program_status().unwrap().is_empty());
    }

    #[test]
    fn osc7501_wire_limits_fragmentation_and_control_pairs() {
        use crate::terminal::program_status::ProgramState;
        let (tx, rx) = std::sync::mpsc::channel();
        let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
        engine.advance(b"\x1b]7501;state=done\x1b");
        assert!(engine.take_pending_program_status().is_none());
        engine.advance(b"\\");
        assert_eq!(
            engine
                .take_pending_program_status()
                .unwrap()
                .effective()
                .unwrap()
                .state,
            ProgramState::Done
        );
        engine.advance(b"\x1b]7501;state=blocked\x1b[31m");
        assert!(engine.take_pending_program_status().is_none());
        engine.advance(b"\x1b]7501;invalid=bad;pair:state=wo\x01rking:state=idle\x07");
        assert_eq!(
            engine
                .take_pending_program_status()
                .unwrap()
                .effective()
                .unwrap()
                .state,
            ProgramState::Idle
        );
        for (terminator, overhead) in [("\x07", 8), ("\x1b\\", 9)] {
            let body = format!("state=done:x={}", "a".repeat(4096 - overhead - 13));
            let sequence = format!("\x1b]7501;{body}{terminator}");
            assert_eq!(sequence.len(), 4096);
            engine.advance(sequence.as_bytes());
            assert!(engine.take_pending_program_status().is_some());
            let oversized = format!("\x1b]7501;{body}a{terminator}");
            engine.advance(oversized.as_bytes());
            assert!(engine.take_pending_program_status().is_none());
        }
        engine.advance(b"\x1b]7501;?\x1b\\\x1b[c");
        assert_eq!(recv_bytes(&rx), b"\x1b]7501;?\x1b\\");
        assert!(recv_bytes(&rx).starts_with(b"\x1b[?"));
    }

    #[test]
    fn osc7501_command_start_discards_only_previous_command_results() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
        engine.advance(b"\x1b]7501;state=done:id=old\x07\x1b]133;A\x07\x1b]7501;state=error:id=fresh\x07\x1b]133;C\x07");
        let store = engine.take_pending_program_status().unwrap();
        assert_eq!(store.records().count(), 1);
        assert_eq!(store.records().next().unwrap().id, "fresh");
        engine.advance(b"\x1b]133;A\x07\x1b]133;C\x07");
        assert!(engine.take_pending_program_status().unwrap().is_empty());
    }

    #[test]
    fn osc52_large_clipboard_is_not_limited_by_osc7501() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
        let text = "clipboard".repeat(1000);
        let sequence = format!("\x1b]52;c;{}\x07", crate::base64_encode(text.as_bytes()));
        engine.advance(sequence.as_bytes());
        assert_eq!(
            engine.take_pending_clipboard().as_deref(),
            Some(text.as_str())
        );
    }

    #[test]
    fn osc52_store_forwards_clipboard_text() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
        engine.advance(b"\x1b]52;c;aGVsbG8tb3NjNTI=\x07");
        assert_eq!(
            engine.take_pending_clipboard().as_deref(),
            Some("hello-osc52")
        );
        assert!(engine.take_pending_clipboard().is_none());
    }

    #[test]
    fn decscusr_and_osc12_reach_the_host_cursor_without_moving_it() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = open_engine(20, 5, tx, budget_for_rows(20, 20));
        engine.advance(b"hi");
        assert!(!engine.cursor().appearance.explicit);
        engine.advance(b"\x1b[5 q\x1b]12;#ffffff\x1b\\");
        let cursor = engine.cursor();
        assert_eq!(cursor.x, 2);
        assert!(cursor.visible);
        assert_eq!(cursor.appearance.shape, super::CursorShape::Beam);
        assert!(cursor.appearance.blinking);
        assert_eq!(cursor.appearance.color, Some(0x00ff_ffff));
        assert!(cursor.appearance.explicit);
    }

    #[test]
    fn explicit_steady_block_is_distinct_from_an_unset_cursor() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = open_engine(20, 5, tx, budget_for_rows(20, 20));
        let unset = engine.cursor();
        assert!(!unset.appearance.explicit);
        assert_eq!(unset.appearance.shape, super::CursorShape::Block);
        engine.advance(b"\x1b[2 q");
        let steady = engine.cursor();
        assert!(steady.appearance.explicit);
        assert_eq!(steady.appearance.shape, super::CursorShape::Block);
        assert!(!steady.appearance.blinking);
        engine.advance(b"\x1b[0 q");
        assert!(!engine.cursor().appearance.explicit);
    }

    #[test]
    fn blinking_cursor_query_does_not_request_a_style() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = open_engine(20, 5, tx, budget_for_rows(20, 20));
        engine.advance(b"hi");
        let before = engine.cursor();
        engine.advance(b"\x1b[?12$p");
        let after = engine.cursor();
        assert!(!after.appearance.explicit);
        assert_eq!(after.x, before.x);
    }

    #[test]
    fn cursor_blink_modes_do_not_replace_the_terminals_own_cursor() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut engine = open_engine(20, 5, tx, budget_for_rows(20, 20));
        let reported = |engine: &mut super::AlacrittyEngine| {
            engine.advance(b"\x1b[?12$p");
            rx.try_iter()
                .filter_map(|action| match action {
                    crate::terminal::pty::InputAction::Bytes(bytes) => Some(bytes),
                    _ => None,
                })
                .flatten()
                .collect::<Vec<_>>()
        };
        // `tput cnorm` ends with this reset on many terminals.
        engine.advance(b"\x1b[?12l\x1b[?25h");
        assert!(!engine.cursor().appearance.explicit);
        assert_eq!(reported(&mut engine), b"\x1b[?12;2$y");
        engine.advance(b"\x1b[?12h");
        assert!(!engine.cursor().appearance.explicit);
        assert_eq!(reported(&mut engine), b"\x1b[?12;1$y");

        // A style the program did ask for still follows the blink mode.
        engine.advance(b"\x1b[6 q\x1b[?12h");
        let cursor = engine.cursor().appearance;
        assert!(cursor.explicit && cursor.blinking);
        assert_eq!(cursor.shape, super::CursorShape::Beam);
        engine.advance(b"\x1b[?12l");
        let cursor = engine.cursor().appearance;
        assert!(cursor.explicit && !cursor.blinking);
        engine.advance(b"\x1b[0 q");
        assert!(!engine.cursor().appearance.explicit);
    }

    #[test]
    fn a_prompt_that_only_leaves_a_result_behind_reaches_the_app() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut engine = open_engine(20, 5, tx, budget_for_rows(20, 20));
        engine.advance(b"\x1b]7501;state=done\x07");
        let store = engine.take_pending_program_status().unwrap();
        assert!(store.has_current_reports());
        engine.advance(b"\x1b]133;A\x07");
        let store = engine
            .take_pending_program_status()
            .expect("losing authority is a change");
        assert!(!store.is_empty() && !store.has_current_reports());
        engine.advance(b"\x1b]133;A\x07");
        assert!(engine.take_pending_program_status().is_none());
    }

    #[test]
    fn kitty_offsets_stay_inside_the_first_cell() {
        let (tx, _rx) = channel();
        let mut e = open_engine(24, 8, tx, 64 * 1024);
        e.advance(&kitty_command("c=1,r=1,C=1,X=500,Y=400"));
        let placed = e.kitty_visible_placements(10, 20);
        assert_eq!((placed[0].x_offset, placed[0].y_offset), (9, 19));
    }

    #[test]
    fn many_image_rows_reflow_to_real_anchors() {
        use alacritty_terminal::grid::GRAPHICS_TEMP_ANCHOR;
        let (tx, _rx) = channel();
        let mut e = open_engine(24, 8, tx, 4 * 1024 * 1024);
        for row in 0..600 {
            e.advance(format!("{row:0>20}").as_bytes());
            e.advance(&kitty_command("c=1,r=1,C=1"));
            e.advance(b"wxyz\r\n");
        }
        for columns in [9, 24, 13] {
            e.resize(columns, 8);
            let mut anchors = 0;
            e.term.for_each_graphics_anchor(|anchor| {
                anchors += 1;
                assert!(anchor < GRAPHICS_TEMP_ANCHOR, "{columns} columns: {anchor}");
            });
            assert!(anchors >= 600, "{columns} columns kept {anchors} anchors");
        }
    }
}
