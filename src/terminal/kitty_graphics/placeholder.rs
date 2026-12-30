//! Kitty Unicode placeholders: images drawn through ordinary text cells.
//!
//! A program stores a *virtual* placement (`U=1`) and then prints `U+10EEEE`
//! cells. Combining marks name the image row and column a cell shows, the
//! foreground color carries the image id, and the underline color carries the
//! placement id. The cells are text, so scrolling, erasing, and full-screen
//! redraws move the picture without any graphics command.
//!
//! The grid keeps each cell as a space plus its marks. Only the rows on screen
//! are decoded, into the same clipped rectangles direct placements use.

use super::{ImageRecord, VisiblePlacement};
use std::sync::Arc;

/// Rectangles one pane may show at once. One image is one rectangle unless
/// something is printed over part of it.
const MAX_BLOCKS: usize = 128;
/// Host placement ids for placeholder rectangles start above every `u32` id a
/// child can choose for a direct placement.
const BLOCK_ID_BASE: u64 = 1 << 32;

/// Prototype created by `U=1`. It has no position of its own.
#[derive(Debug, Clone, Copy)]
pub(super) struct VirtualPlacement {
    pub image_id: u32,
    /// The child's `p` key, or zero.
    pub placement_id: u32,
    pub columns: u32,
    pub rows: u32,
    pub z: i32,
}

/// One placeholder cell as the terminal grid stores it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PlaceholderCell<'a> {
    /// Foreground color: the low 24 bits of the image id.
    pub image_low: u32,
    /// Underline color: the placement id, or zero for any.
    pub placement_id: u32,
    pub marks: &'a [char],
}

#[derive(Debug, Clone, Copy)]
struct Decoded {
    image_low: u32,
    image_high: u32,
    placement_id: u32,
    row: u32,
    column: u32,
}

impl Decoded {
    /// Fill in omitted marks from the placeholder directly to the left.
    fn new(cell: PlaceholderCell<'_>, left: Option<Decoded>) -> Self {
        let mut marks = cell.marks.iter().filter_map(|mark| mark_value(*mark));
        let (row, column, high) = (marks.next(), marks.next(), marks.next());
        let left = left.filter(|left| {
            left.image_low == cell.image_low
                && left.placement_id == cell.placement_id
                && row.is_none_or(|row| row == left.row)
                && column.is_none_or(|column| column == left.column + 1)
        });
        Self {
            image_low: cell.image_low,
            image_high: high.or(left.map(|left| left.image_high)).unwrap_or(0) & 0xff,
            placement_id: cell.placement_id,
            row: row.or(left.map(|left| left.row)).unwrap_or(0),
            column: column.or(left.map(|left| left.column + 1)).unwrap_or(0),
        }
    }

    fn image_id(self) -> u32 {
        self.image_high << 24 | self.image_low
    }
}

/// Neighboring cells that show one unbroken rectangle of an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Block {
    pub image_id: u32,
    pub placement_id: u32,
    /// Position in the pane.
    x: u16,
    y: i32,
    /// First image row and column shown.
    row: u32,
    column: u32,
    columns: u32,
    rows: u32,
}

/// Collects the placeholder cells of the visible rows, read left to right and
/// top to bottom.
#[derive(Debug, Default)]
pub(crate) struct PlaceholderScan {
    blocks: Vec<Block>,
    run: Option<Block>,
    left: Option<(i32, u16, Decoded)>,
}

impl PlaceholderScan {
    pub(crate) fn cell(&mut self, y: i32, x: u16, cell: PlaceholderCell<'_>) {
        let left = self
            .left
            .filter(|(line, column, _)| *line == y && column.checked_add(1) == Some(x))
            .map(|(_, _, decoded)| decoded);
        let decoded = Decoded::new(cell, left);
        self.left = Some((y, x, decoded));
        if let Some(run) = self.run.as_mut() {
            if run.y == y
                && u32::from(run.x) + run.columns == u32::from(x)
                && run.image_id == decoded.image_id()
                && run.placement_id == decoded.placement_id
                && run.row == decoded.row
                && run.column + run.columns == decoded.column
            {
                run.columns += 1;
                return;
            }
        }
        self.close_run();
        self.run = Some(Block {
            image_id: decoded.image_id(),
            placement_id: decoded.placement_id,
            x,
            y,
            row: decoded.row,
            column: decoded.column,
            columns: 1,
            rows: 1,
        });
    }

    /// Extend the rectangle directly above, or start a new one.
    fn close_run(&mut self) {
        let Some(run) = self.run.take() else {
            return;
        };
        let above = self.blocks.iter_mut().rev().find(|block| {
            block.x == run.x
                && block.columns == run.columns
                && block.column == run.column
                && block.image_id == run.image_id
                && block.placement_id == run.placement_id
                && block.y + block.rows as i32 == run.y
                && block.row + block.rows == run.row
        });
        if let Some(above) = above {
            above.rows += 1;
        } else if self.blocks.len() < MAX_BLOCKS {
            self.blocks.push(run);
        }
    }

    pub(super) fn finish(mut self) -> Vec<Block> {
        self.close_run();
        self.blocks
    }
}

/// The part of `block` its image covers, as a placement the host can draw.
/// `nth` counts the rectangles of one image and keeps their ids stable.
pub(super) fn visible_block(
    block: Block,
    nth: u32,
    placement: &VirtualPlacement,
    image: &ImageRecord,
    cell_px: (u32, u32),
    scroll_offset: u32,
) -> Option<VisiblePlacement> {
    let (columns, rows) = super::placement_cells(
        (placement.columns, placement.rows),
        (image.width, image.height),
        (0, 0, 0, 0),
        cell_px,
    );
    let (across, down) = fit((columns, rows), (image.width, image.height), cell_px);
    let (left, right) = overlap(across, (block.column, block.columns))?;
    let (top, bottom) = overlap(down, (block.row, block.rows))?;
    let (source_x, source_width) = source_span((left, right), across, image.width);
    let (source_y, source_height) = source_span((top, bottom), down, image.height);
    Some(VisiblePlacement {
        image_id: block.image_id,
        placement_id: BLOCK_ID_BASE | u64::from(nth),
        z: placement.z,
        viewport_col: i32::from(block.x) + (left - block.column) as i32,
        viewport_row: block.y + (top - block.row) as i32,
        grid_cols: right - left,
        grid_rows: bottom - top,
        pixel_width: (right - left).saturating_mul(cell_px.0).max(1),
        pixel_height: (bottom - top).saturating_mul(cell_px.1).max(1),
        image_width: image.width,
        image_height: image.height,
        format_code: image.format,
        data: Arc::clone(&image.data),
        fingerprint: image.fingerprint,
        source_x,
        source_y,
        source_width,
        source_height,
        x_offset: 0,
        y_offset: 0,
        scroll_offset,
    })
}

/// First cell and one past the last cell, on one axis.
type Span = (u32, u32);

/// Center the image in its box without changing its shape. Edges round to
/// whole cells, because a host placement always ends on a cell boundary.
fn fit(cells: (u32, u32), image: (u32, u32), cell_px: (u32, u32)) -> (Span, Span) {
    let full = ((0, cells.0), (0, cells.1));
    let box_width = u64::from(cells.0) * u64::from(cell_px.0);
    let box_height = u64::from(cells.1) * u64::from(cell_px.1);
    let (width, height) = (u64::from(image.0), u64::from(image.1));
    if box_width == 0 || box_height == 0 || width == 0 || height == 0 {
        return full;
    }
    if width * box_height >= height * box_width {
        let used = height * box_width / width;
        (full.0, centered(cells.1, u64::from(cell_px.1), used))
    } else {
        let used = width * box_height / height;
        (centered(cells.0, u64::from(cell_px.0), used), full.1)
    }
}

fn centered(cells: u32, cell_px: u64, used_px: u64) -> Span {
    let total = u64::from(cells) * cell_px;
    let nearest = |double_px: u64| ((double_px + cell_px) / (2 * cell_px)) as u32;
    let first = nearest(total - used_px).min(cells.saturating_sub(1));
    let last = nearest(total + used_px).clamp(first + 1, cells.max(first + 1));
    (first, last)
}

fn overlap(image: Span, (start, length): (u32, u32)) -> Option<Span> {
    let first = image.0.max(start);
    let last = image.1.min(start.saturating_add(length));
    (first < last).then_some((first, last))
}

/// Source pixels behind `part` of `whole`. Both edges use the same rounding, so
/// neighboring rectangles meet without a seam. `(0, 0)` is the full axis.
fn source_span(part: Span, whole: Span, pixels: u32) -> (u32, u32) {
    if part == whole {
        return (0, 0);
    }
    let edge = |cell: u32| {
        (u64::from(cell - whole.0) * u64::from(pixels) / u64::from(whole.1 - whole.0)) as u32
    };
    let first = edge(part.0).min(pixels.saturating_sub(1));
    (first, edge(part.1).saturating_sub(first).max(1))
}

/// Row, column, or high id byte a combining mark stands for.
fn mark_value(mark: char) -> Option<u32> {
    MARKS.binary_search(&mark).ok().map(|index| index as u32)
}

/// The protocol's row and column marks in value order, which is also code
/// point order.
#[rustfmt::skip]
const MARKS: [char; 297] = [
    '\u{305}', '\u{30d}', '\u{30e}', '\u{310}', '\u{312}', '\u{33d}', '\u{33e}', '\u{33f}',
    '\u{346}', '\u{34a}', '\u{34b}', '\u{34c}', '\u{350}', '\u{351}', '\u{352}', '\u{357}',
    '\u{35b}', '\u{363}', '\u{364}', '\u{365}', '\u{366}', '\u{367}', '\u{368}', '\u{369}',
    '\u{36a}', '\u{36b}', '\u{36c}', '\u{36d}', '\u{36e}', '\u{36f}', '\u{483}', '\u{484}',
    '\u{485}', '\u{486}', '\u{487}', '\u{592}', '\u{593}', '\u{594}', '\u{595}', '\u{597}',
    '\u{598}', '\u{599}', '\u{59c}', '\u{59d}', '\u{59e}', '\u{59f}', '\u{5a0}', '\u{5a1}',
    '\u{5a8}', '\u{5a9}', '\u{5ab}', '\u{5ac}', '\u{5af}', '\u{5c4}', '\u{610}', '\u{611}',
    '\u{612}', '\u{613}', '\u{614}', '\u{615}', '\u{616}', '\u{617}', '\u{657}', '\u{658}',
    '\u{659}', '\u{65a}', '\u{65b}', '\u{65d}', '\u{65e}', '\u{6d6}', '\u{6d7}', '\u{6d8}',
    '\u{6d9}', '\u{6da}', '\u{6db}', '\u{6dc}', '\u{6df}', '\u{6e0}', '\u{6e1}', '\u{6e2}',
    '\u{6e4}', '\u{6e7}', '\u{6e8}', '\u{6eb}', '\u{6ec}', '\u{730}', '\u{732}', '\u{733}',
    '\u{735}', '\u{736}', '\u{73a}', '\u{73d}', '\u{73f}', '\u{740}', '\u{741}', '\u{743}',
    '\u{745}', '\u{747}', '\u{749}', '\u{74a}', '\u{7eb}', '\u{7ec}', '\u{7ed}', '\u{7ee}',
    '\u{7ef}', '\u{7f0}', '\u{7f1}', '\u{7f3}', '\u{816}', '\u{817}', '\u{818}', '\u{819}',
    '\u{81b}', '\u{81c}', '\u{81d}', '\u{81e}', '\u{81f}', '\u{820}', '\u{821}', '\u{822}',
    '\u{823}', '\u{825}', '\u{826}', '\u{827}', '\u{829}', '\u{82a}', '\u{82b}', '\u{82c}',
    '\u{82d}', '\u{951}', '\u{953}', '\u{954}', '\u{f82}', '\u{f83}', '\u{f86}', '\u{f87}',
    '\u{135d}', '\u{135e}', '\u{135f}', '\u{17dd}', '\u{193a}', '\u{1a17}', '\u{1a75}', '\u{1a76}',
    '\u{1a77}', '\u{1a78}', '\u{1a79}', '\u{1a7a}', '\u{1a7b}', '\u{1a7c}', '\u{1b6b}', '\u{1b6d}',
    '\u{1b6e}', '\u{1b6f}', '\u{1b70}', '\u{1b71}', '\u{1b72}', '\u{1b73}', '\u{1cd0}', '\u{1cd1}',
    '\u{1cd2}', '\u{1cda}', '\u{1cdb}', '\u{1ce0}', '\u{1dc0}', '\u{1dc1}', '\u{1dc3}', '\u{1dc4}',
    '\u{1dc5}', '\u{1dc6}', '\u{1dc7}', '\u{1dc8}', '\u{1dc9}', '\u{1dcb}', '\u{1dcc}', '\u{1dd1}',
    '\u{1dd2}', '\u{1dd3}', '\u{1dd4}', '\u{1dd5}', '\u{1dd6}', '\u{1dd7}', '\u{1dd8}', '\u{1dd9}',
    '\u{1dda}', '\u{1ddb}', '\u{1ddc}', '\u{1ddd}', '\u{1dde}', '\u{1ddf}', '\u{1de0}', '\u{1de1}',
    '\u{1de2}', '\u{1de3}', '\u{1de4}', '\u{1de5}', '\u{1de6}', '\u{1dfe}', '\u{20d0}', '\u{20d1}',
    '\u{20d4}', '\u{20d5}', '\u{20d6}', '\u{20d7}', '\u{20db}', '\u{20dc}', '\u{20e1}', '\u{20e7}',
    '\u{20e9}', '\u{20f0}', '\u{2cef}', '\u{2cf0}', '\u{2cf1}', '\u{2de0}', '\u{2de1}', '\u{2de2}',
    '\u{2de3}', '\u{2de4}', '\u{2de5}', '\u{2de6}', '\u{2de7}', '\u{2de8}', '\u{2de9}', '\u{2dea}',
    '\u{2deb}', '\u{2dec}', '\u{2ded}', '\u{2dee}', '\u{2def}', '\u{2df0}', '\u{2df1}', '\u{2df2}',
    '\u{2df3}', '\u{2df4}', '\u{2df5}', '\u{2df6}', '\u{2df7}', '\u{2df8}', '\u{2df9}', '\u{2dfa}',
    '\u{2dfb}', '\u{2dfc}', '\u{2dfd}', '\u{2dfe}', '\u{2dff}', '\u{a66f}', '\u{a67c}', '\u{a67d}',
    '\u{a6f0}', '\u{a6f1}', '\u{a8e0}', '\u{a8e1}', '\u{a8e2}', '\u{a8e3}', '\u{a8e4}', '\u{a8e5}',
    '\u{a8e6}', '\u{a8e7}', '\u{a8e8}', '\u{a8e9}', '\u{a8ea}', '\u{a8eb}', '\u{a8ec}', '\u{a8ed}',
    '\u{a8ee}', '\u{a8ef}', '\u{a8f0}', '\u{a8f1}', '\u{aab0}', '\u{aab2}', '\u{aab3}', '\u{aab7}',
    '\u{aab8}', '\u{aabe}', '\u{aabf}', '\u{aac1}', '\u{fe20}', '\u{fe21}', '\u{fe22}', '\u{fe23}',
    '\u{fe24}', '\u{fe25}', '\u{fe26}', '\u{10a0f}', '\u{10a38}', '\u{1d185}', '\u{1d186}',
    '\u{1d187}', '\u{1d188}', '\u{1d189}', '\u{1d1aa}', '\u{1d1ab}', '\u{1d1ac}', '\u{1d1ad}',
    '\u{1d242}', '\u{1d243}', '\u{1d244}',
];

#[cfg(test)]
mod tests;
