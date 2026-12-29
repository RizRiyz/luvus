use super::*;

/// What a `Ctrl`+click will actually do (docs/58) — resolved, so a target only
/// exists if it is real: a URL that passed the scheme whitelist, or a path that
/// was found on disk relative to the pane's working directory.
#[derive(Debug, Clone, PartialEq)]
pub enum LinkTarget {
    /// Hand to the client's browser.
    Url(String),
    /// Open in luvus itself (docs/38), jumping to `line` when the reference
    /// carried one. Where it lands is `File click behavior` — the same choice
    /// a click on the file's FILES row makes — and only the tab placement can
    /// reach a configured editor.
    File { path: PathBuf, line: Option<u32> },
}

/// The link currently under the mouse, whose grid it belongs to, and what it
/// resolved to (docs/58).
///
/// `link.spans` are **grid** coordinates, the same space
/// `VtEngine::for_each_cell` reports, so the renderer tests a cell directly with
/// no arithmetic per frame.
#[derive(Debug, Clone, PartialEq)]
pub struct HoverLink {
    pub pane: PaneId,
    pub link: crate::links::Link,
    pub target: LinkTarget,
}

/// One validated OSC 8 span projected into a client's screen coordinates.
/// Kept sparse so ordinary terminal cells and frames pay no per-cell metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenderedHyperlink {
    pub pane: PaneId,
    pub y: u16,
    pub start: u16,
    pub end: u16,
    pub uri: String,
}

/// A `Ctrl`+press that landed on a link, held until its release.
///
/// The same gesture dragged is the RESIZE-5 divider grab, so the two are told
/// apart by movement: leave the press cell and the resize takes over, release on
/// it and the link opens.
#[derive(Debug, Clone)]
pub struct LinkPress {
    pub target: LinkTarget,
    /// Screen cell of the press.
    pub at: (u16, u16),
    /// `Shift` was down at the press: a file opens as a permanent pane beside
    /// the focus, the way `Shift`+click does on a FILES row, instead of where
    /// `File click behavior` would put it. Read at the press, not the release,
    /// because the press is the gesture the user made.
    pub beside: bool,
}

/// A drag text-selection inside a pane. Screen coordinates keep native file
/// views aligned with their renderer. Terminal panes additionally store stable
/// retained-history coordinates, so scrolling the viewport cannot move either
/// endpoint onto different text.
#[derive(Clone, Copy)]
pub struct Selection {
    pub pane: PaneId,
    pub content: Rect,
    pub anchor: (u16, u16),
    pub cursor: (u16, u16),
    pub retained: Option<RetainedSelection>,
    /// The active gesture deliberately moved the retained endpoint by wheel.
    /// Incoming PTY output may also remap retained coordinates, but must never
    /// turn a stationary click into a copied range.
    pub scrolled: bool,
    pub dragging: bool,
}

/// Mouse-selection endpoints in the same absolute retained-row coordinate
/// space used by keyboard copy mode (oldest retained row is zero).
#[derive(Clone, Copy)]
pub struct RetainedSelection {
    pub anchor: (usize, usize),
    pub cursor: (usize, usize),
}

impl RetainedSelection {
    pub(crate) fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    pub(crate) fn contains(&self, row: usize, col: usize, width: usize) -> bool {
        let ((sr, sc), (er, ec)) = self.ordered();
        if row < sr || row > er {
            return false;
        }
        let left = if row == sr { sc } else { 0 };
        let right = if row == er {
            ec
        } else {
            width.saturating_sub(1)
        };
        col >= left && col <= right
    }
}

impl Selection {
    /// (start, end) terminal cells in reading order (top-left → bottom-right).
    pub(crate) fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        let key = |p: (u16, u16)| (p.1, p.0);
        if key(self.anchor) <= key(self.cursor) {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    /// Whether terminal cell `(x, y)` is inside the selection (and the pane's
    /// content area) — drives the render highlight.
    pub fn contains(&self, x: u16, y: u16) -> bool {
        let c = self.content;
        if x < c.x || x >= c.right() || y < c.y || y >= c.bottom() {
            return false;
        }
        let ((sx, sy), (ex, ey)) = self.ordered();
        if y < sy || y > ey {
            return false;
        }
        // A terminal selection is linear: after the first selected row, every
        // following row starts at the pane's left edge until the final endpoint.
        let left = if y == sy { sx } else { c.x };
        let right = if y == ey {
            ex
        } else {
            c.right().saturating_sub(1)
        };
        x >= left && x <= right
    }

    /// True only when the drag actually moved (so a plain click isn't a copy).
    pub(crate) fn has_range(&self) -> bool {
        self.anchor != self.cursor
            || (self.scrolled
                && self
                    .retained
                    .is_some_and(|selection| selection.anchor != selection.cursor))
    }
}

/// Ceiling for copy mode's typed count. Row and column motions are O(1), but a
/// word motion walks the grid a step at a time, so an accidental `9999999w`
/// would hold the engine lock the PTY reader needs. Four digits covers a jump
/// across a full scrollback and keeps the worst case bounded.
pub const COPY_COUNT_MAX: usize = 9_999;

/// Keyboard-driven selection in a terminal pane. Rows are absolute indices in
/// retained-row coordinates (oldest retained row is zero), so the selection remains
/// stable while its viewport scrolls.
#[derive(Clone, Copy)]
pub struct CopyMode {
    pub pane: PaneId,
    pub anchor: (usize, usize),
    pub cursor: (usize, usize),
    /// The viewport to restore when the user cancels instead of copying.
    pub saved_scroll: usize,
    /// Digits typed since the last motion — vim's count prefix, so `12j` moves
    /// twelve rows. Zero means "no count typed", which every motion reads as 1.
    pub pending_count: usize,
}

impl CopyMode {
    pub(crate) fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    /// How many times the next motion repeats. A typed count of zero means the
    /// user typed none, and every motion still has to move once.
    pub(crate) fn count(&self) -> usize {
        self.pending_count.max(1)
    }

    /// Append a typed digit, saturating at [`COPY_COUNT_MAX`] so a leaned-on
    /// key cannot turn one motion into unbounded scanning work.
    pub(crate) fn push_count_digit(&mut self, digit: usize) {
        self.pending_count = self
            .pending_count
            .saturating_mul(10)
            .saturating_add(digit)
            .min(COPY_COUNT_MAX);
    }

    pub(crate) fn contains(&self, row: usize, col: usize) -> bool {
        let ((sr, sc), (er, ec)) = self.ordered();
        if row < sr || row > er {
            return false;
        }
        let left = if row == sr { sc } else { 0 };
        let right = if row == er { ec } else { usize::MAX };
        col >= left && col <= right
    }
}
