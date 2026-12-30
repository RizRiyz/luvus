use super::*;

/// An in-progress pane-divider resize drag (docs/27, RESIZE-2): the split node
/// being dragged, addressed by its path in the layout tree.
pub struct ResizeDrag {
    pub path: Vec<bool>,
    pub axis: Axis,
}

/// Cells of slack around a divider that still count as grabbing it. The gap
/// between panes puts the two visible border lines ~2 cells apart, so a ±2 zone
/// makes the seam comfortably grabbable without stealing clicks from content.
pub(super) const RESIZE_GRAB_TOL: u16 = 2;

/// Rows a dock keeps no matter how far its divider is dragged: enough for the
/// header plus one line of content, so a dock can be made small but never
/// squeezed into nothing the user then cannot grab back.
pub(crate) const MIN_DOCK_HEIGHT: u16 = 3;

impl App {
    // ── pane resize (docs/27) ───────────────────────────────────────────────

    /// Start a divider drag if `(c, r)` grabs one (RESIZE-2). Returns whether a
    /// drag began, so the mouse handler can skip selection/focus.
    /// The focused pane's close button sits on the top-right **border** cell,
    /// which for a stacked pane lands exactly on the horizontal divider. Resize
    /// must yield there, or the divider grab zone swallows every click on the ✕
    /// and the pane can't be closed by mouse.
    /// True if `(c, r)` lands on pane **border chrome**: a title strip, the ⤢/⤡
    /// zoom toggle, or the ✕ close button. These live on the top border row,
    /// exactly where a resize grab band would otherwise claim the press, so every
    /// resize path excludes them. A title click can then focus its pane without
    /// unexpectedly starting a resize. On a stacked split this matters most,
    /// since the divider line is the lower pane's top border.
    pub(super) fn on_pane_chrome(&self, c: u16, r: u16) -> bool {
        fn hit(rc: Rect, c: u16, r: u16) -> bool {
            c >= rc.x && c < rc.right() && r >= rc.y && r < rc.bottom()
        }
        self.pane_close_rect.is_some_and(|rc| hit(rc, c, r))
            || self.pane_zoom_rect.is_some_and(|rc| hit(rc, c, r))
            || self.pane_title_rects.iter().any(|(_, rc)| hit(*rc, c, r))
    }

    pub fn begin_resize(&mut self, c: u16, r: u16) -> bool {
        // Pane border chrome (title, ⤢ zoom, ✕ close) always wins the click, even
        // though it sits on the seam a resize would otherwise grab. This keeps
        // title focus and the two buttons reliable on stacked splits.
        if self.active_is_git() || self.active_is_orch() || self.on_pane_chrome(c, r) {
            return false;
        }
        // A cell inside a pane's *content* belongs to the pane, never to the
        // divider. `RESIZE_GRAB_TOL` makes the grab band ±2 cells wide so the
        // seam is comfortable to hit, but the gap between panes is only one
        // column — so without this the band reaches ~2 columns into each
        // neighbour and swallows clicks meant for the terminal (and starts a
        // resize the user never asked for, since `begin_resize` runs before
        // selection and mouse-forwarding). Content-exclusion also clips the band
        // back to the seam itself (borders + gap), so the tolerance only ever
        // helps you *hit* the seam, never bleeds a resize into a pane; `Ctrl`+drag
        // (`begin_resize_nearest`) stays the deliberate grab-from-anywhere path.
        if self.pane_content_at(c, r).is_some() {
            return false;
        }
        let area = self.last_pane_area;
        match self.layout().divider_at(area, c, r, RESIZE_GRAB_TOL) {
            Some(d) => {
                self.resize_drag = Some(ResizeDrag {
                    path: d.path,
                    axis: d.axis,
                });
                true
            }
            None => false,
        }
    }

    /// Start a drag of the divider nearest `(c, r)` — the `Ctrl`+drag path
    /// (RESIZE-5). Skips a pane that tracks the mouse itself (a TUI agent).
    pub fn begin_resize_nearest(&mut self, c: u16, r: u16) -> bool {
        if self.active_is_git() || self.active_is_orch() || self.on_pane_chrome(c, r) {
            return false;
        }
        let over_mouse_app = self
            .pane_rects
            .iter()
            .find(|(_, rect)| c >= rect.x && c < rect.right() && r >= rect.y && r < rect.bottom())
            .and_then(|(id, _)| self.panes.get(id))
            .is_some_and(|p| p.mouse_mode().report);
        if over_mouse_app {
            return false;
        }
        let area = self.last_pane_area;
        match self.layout().nearest_divider(area, c, r) {
            Some(d) => {
                self.resize_drag = Some(ResizeDrag {
                    path: d.path,
                    axis: d.axis,
                });
                true
            }
            None => false,
        }
    }

    /// Drive the active resize from the cursor position (RESIZE-2).
    pub fn update_resize(&mut self, c: u16, r: u16) {
        let Some(drag) = self.resize_drag.as_ref() else {
            return;
        };
        let path = drag.path.clone();
        let axis = drag.axis;
        let area = self.last_pane_area;
        if let Some(rect) = self.layout().node_rect(area, &path) {
            let ratio = match axis {
                Axis::Col => c.saturating_sub(rect.x) as f32 / rect.width.max(1) as f32,
                Axis::Row => r.saturating_sub(rect.y) as f32 / rect.height.max(1) as f32,
            };
            self.layout_mut().set_ratio(area, &path, ratio);
        }
    }

    /// End an active resize drag (RESIZE-2).
    pub fn end_resize(&mut self) {
        self.resize_drag = None;
    }

    /// Recompute the divider under the cursor for the hover highlight (RESIZE-4).
    pub fn update_hover_divider(&mut self, c: u16, r: u16) {
        self.hover_divider =
            // Mirror `begin_resize`'s content-rect rule, or the divider would
            // highlight over cells that no longer grab it.
            if self.active_is_git()
                || self.active_is_orch()
                || self.on_pane_chrome(c, r)
                || self.pane_content_at(c, r).is_some()
            {
                None
            } else {
                let area = self.last_pane_area;
                self.layout().divider_at(area, c, r, RESIZE_GRAB_TOL)
            };
    }

    /// The sidebar whose draggable edge seam is at `(c, r)`, if any (docs/29).
    /// Only the rendered `│` rule grabs. Pane borders and content remain owned by
    /// the pane, while the sidebar body remains owned by its docks. Keeping one
    /// exact visual target makes the hover affordance match the drag behavior on
    /// both sides and prevents an invisible grab band from stealing edge input.
    pub(super) fn sidebar_seam_at(&self, c: u16, r: u16) -> Option<Side> {
        // The seam spans the full frame visually, but only the pane lane is a
        // resize target. The tab and status rows own their cells; in particular,
        // an overflowing tab strip places its left navigation arrow directly on
        // the left seam column.
        if r < self.last_pane_area.y || r >= self.last_pane_area.bottom() {
            return None;
        }
        for (seam, side) in [(self.left_seam, Side::Left), (self.right_seam, Side::Right)] {
            let Some(seam) = seam else { continue };
            if r < seam.y || r >= seam.bottom() {
                continue;
            }
            if c == seam.x {
                return Some(side);
            }
        }
        None
    }

    /// Start dragging a sidebar's edge to resize it (docs/29). Returns whether a
    /// drag began, so the mouse handler can claim the press before selection.
    /// The dock divider under `(c, r)`, if any.
    ///
    /// Exact row, deliberately: unlike a pane divider — which sits in a gap
    /// between borders and can afford [`RESIZE_GRAB_TOL`] slack — this rule has
    /// dock rows immediately above and below it, and any tolerance at all would
    /// swallow clicks meant for a file or an agent. The target is still a
    /// full-width row, so it stays easy to hit.
    pub fn dock_divider_at(&self, c: u16, r: u16) -> Option<(Side, usize)> {
        self.dock_dividers
            .iter()
            .find(|(side, _, dy)| {
                let within = match side {
                    Side::Left => self.left_seam.is_some_and(|s| c <= s.x),
                    Side::Right => self.right_seam.is_some_and(|s| c >= s.x),
                };
                within && r == *dy
            })
            .map(|(side, index, _)| (*side, *index))
    }

    pub fn begin_dock_resize(&mut self, c: u16, r: u16) -> bool {
        match self.dock_divider_at(c, r) {
            Some(target) => {
                self.dock_resize = Some(target);
                true
            }
            None => false,
        }
    }

    /// Drive the active dock resize from the cursor row: the dragged divider
    /// moves to `r`, and the two docks it separates absorb the change. Every
    /// other dock on that side keeps its height.
    ///
    /// Like the sidebar-width drag this updates live but does **not** persist;
    /// `save_sidebars` runs once on release, keeping the disk write off the
    /// drag path.
    pub fn update_dock_resize(&mut self, _c: u16, r: u16) {
        let Some((side, index)) = self.dock_resize else {
            return;
        };
        // Rebuild the current pixel heights from the rendered dividers, so the
        // drag works from what the user can see rather than from weights that
        // may have been normalised differently.
        let dividers: Vec<u16> = self
            .dock_dividers
            .iter()
            .filter(|(s, _, _)| *s == side)
            .map(|(_, _, dy)| *dy)
            .collect();
        let state = self.sidebars.get(side);
        let n = state.docks.len();
        if n < 2 || index >= dividers.len() {
            return;
        }
        let mut heights = self.dock_heights(side);
        if heights.len() != n {
            return;
        }
        // The pair either side of this divider trade rows; the total they own
        // is fixed, so nothing below shifts.
        let pair = heights[index].saturating_add(heights[index + 1]);
        // Below twice the floor there is no split that keeps both docks at it,
        // and clamping only the first would push the second under. Refuse the
        // drag instead of breaking the invariant.
        if pair < MIN_DOCK_HEIGHT.saturating_mul(2) {
            return;
        }
        let top = dividers[index];
        let start = top.saturating_sub(heights[index]);
        let want = r.saturating_sub(start);
        let max = pair.saturating_sub(MIN_DOCK_HEIGHT);
        let first = want.clamp(MIN_DOCK_HEIGHT, max.max(MIN_DOCK_HEIGHT));
        heights[index] = first;
        heights[index + 1] = pair.saturating_sub(first);
        self.sidebars.get_mut(side).weights = heights;
    }

    /// The rendered height of each dock on `side`, derived from the dividers.
    pub(super) fn dock_heights(&self, side: Side) -> Vec<u16> {
        let dividers: Vec<u16> = self
            .dock_dividers
            .iter()
            .filter(|(s, _, _)| *s == side)
            .map(|(_, _, dy)| *dy)
            .collect();
        let n = self.sidebars.get(side).docks.len();
        let seam = match side {
            Side::Left => self.left_seam,
            Side::Right => self.right_seam,
        };
        let Some(seam) = seam else {
            return Vec::new();
        };
        let mut heights = Vec::with_capacity(n);
        let mut y = seam.y.saturating_add(crate::ui::SIDEBAR_CHROME_ROWS);
        for i in 0..n {
            let end = dividers.get(i).copied().unwrap_or(seam.bottom());
            heights.push(end.saturating_sub(y));
            y = end.saturating_add(1);
        }
        heights
    }

    pub fn end_dock_resize(&mut self) {
        if self.dock_resize.take().is_some() {
            self.save_sidebars();
        }
    }

    pub fn begin_sidebar_resize(&mut self, c: u16, r: u16) -> bool {
        match self.sidebar_seam_at(c, r) {
            Some(side) => {
                self.sidebar_resize = Some(side);
                true
            }
            None => false,
        }
    }

    /// Drive the active sidebar resize from the cursor column. Updates the width
    /// live but does **not** persist: `save_sidebars` (a disk write) runs once on
    /// release, keeping the drag off the config-write path (the perf memory).
    pub fn update_sidebar_resize(&mut self, c: u16, _r: u16) {
        let Some(side) = self.sidebar_resize else {
            return;
        };
        let main = self.last_main_area;
        // The other sidebar's current rendered width, derived from its seam, so
        // the drag can never push the panes below the 24-column content floor.
        let other = match side {
            Side::Left => self
                .right_seam
                .map_or(0, |s| main.right().saturating_sub(s.x)),
            Side::Right => self
                .left_seam
                .map_or(0, |s| s.x.saturating_sub(main.x).saturating_add(1)),
        };
        // The left seam sits on the sidebar's *last* column (width-1), so its width
        // is the cursor column plus one; the right seam is the sidebar's *first*
        // column, so its width counts back from the right edge.
        let want = match side {
            Side::Left => c.saturating_sub(main.x).saturating_add(1),
            Side::Right => main.right().saturating_sub(c),
        };
        // Clamp to the supported range and to whatever still leaves 24 columns of
        // content; `.max(MIN)` guarantees a valid clamp range on a tiny terminal.
        let cap = main
            .width
            .saturating_sub(24 + other)
            .clamp(SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX);
        self.sidebars.get_mut(side).width = want.clamp(SIDEBAR_WIDTH_MIN, cap);
    }

    /// Finish a sidebar resize and persist the new width once (docs/29).
    pub fn end_sidebar_resize(&mut self) {
        if self.sidebar_resize.take().is_some() {
            self.save_sidebars();
        }
    }

    /// Recompute which sidebar edge (if any) the cursor is over, for the hover
    /// highlight (mirrors `update_hover_divider`).
    pub fn update_hover_sidebar(&mut self, c: u16, r: u16) {
        self.hover_sidebar = self.sidebar_seam_at(c, r);
    }

    /// Enter keyboard resize mode (RESIZE-3) — a no-op with nothing to resize.
    pub(super) fn enter_resize_mode(&mut self) {
        if self.active_is_git() || self.active_is_orch() || self.layout().len() < 2 {
            return;
        }
        self.mode = Mode::Resize;
        let msg = self.catalog.mode_resize_hint;
        self.show_toast(msg);
    }
}
