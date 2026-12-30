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
        let mut visible = self.visible_placeholders(cell_width_px, cell_height_px);
        if !self.graphics.has_direct_placements() {
            return visible;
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
        visible.extend(self.graphics.visible(
            &anchors,
            u32::from(cell_width_px),
            u32::from(cell_height_px),
            grid.display_offset() as u32,
        ));
        visible
    }
}

impl AlacrittyEngine {
    /// Images drawn through placeholder cells in the visible rows. Costs one
    /// pointer check per cell, and nothing while no such image is stored.
    fn visible_placeholders(
        &self,
        cell_width_px: u16,
        cell_height_px: u16,
    ) -> Vec<crate::terminal::kitty_graphics::VisiblePlacement> {
        use crate::terminal::kitty_graphics::{PlaceholderCell, PlaceholderScan};
        if !self.graphics.has_virtual_placements() {
            return Vec::new();
        }
        let grid = self.term.grid();
        let mut scan = PlaceholderScan::default();
        for row in 0..grid.screen_lines() as i32 {
            let line = &grid[Line(row - grid.display_offset() as i32)];
            for column in 0..grid.columns() {
                let cell = &line[Column(column)];
                let Some(marks) = cell.image_placeholder() else {
                    continue;
                };
                scan.cell(
                    row,
                    column as u16,
                    PlaceholderCell {
                        image_low: color_number(cell.fg),
                        placement_id: cell.underline_color().map_or(0, color_number),
                        marks,
                    },
                );
            }
        }
        self.graphics.visible_placeholders(
            scan,
            u32::from(cell_width_px),
            u32::from(cell_height_px),
            grid.display_offset() as u32,
        )
    }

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
        if !self.graphics.has_direct_placements() {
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

/// Number a program stored in a color: 24 bits of RGB or a palette index.
fn color_number(color: VtColor) -> u32 {
    match color {
        VtColor::Spec(rgb) => u32::from(rgb.r) << 16 | u32::from(rgb.g) << 8 | u32::from(rgb.b),
        VtColor::Indexed(index) => u32::from(index),
        VtColor::Named(name) if (name as usize) < 16 => name as u32,
        VtColor::Named(_) => 0,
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
mod tests;
