//! Rendering. compute (resize PTYs) then a pure draw pass: chrome (sidebar,
//! tab bar, status) plus the tiled panes. See docs/06-ui-rendering.md.

pub mod frame_geometry;
pub mod theme;
pub use frame_geometry::FrameGeometry;
use frame_geometry::ViewportFeedback;

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph, Widget};
use ratatui::Frame;

use crate::app::{App, DockKind, Mode, PaneNavigationTarget, Side};
use crate::ids::PaneId;
use crate::ui::theme::{State, Theme};

/// A draw surface mirroring the slice of `ratatui::Frame` the UI actually uses, but
/// over a `Buffer` we own. The server renders straight into its frame buffer through
/// this and runs a single `diff_buffer`, skipping `Terminal`'s redundant internal
/// reset+diff+flush (~28% of the per-frame cost — see `bench_render_hotpath`). The
/// `--local` path and tests keep calling `render(&mut Frame, …)`, which wraps the
/// terminal's own buffer in one of these.
pub struct RenderTarget<'a> {
    buf: &'a mut Buffer,
    area: Rect,
    overlay: Option<Rect>,
    overlay_owns_input: bool,
    overlay_dims_background: bool,
    cursor: Option<(u16, u16)>,
    cursor_visible: bool,
    cursor_style: crate::terminal::vt::CursorAppearance,
    occlusion: crate::terminal::kitty_graphics::Occlusion,
}

impl<'a> RenderTarget<'a> {
    /// Wrap a buffer we own (the server's frame buffer) as a draw surface.
    pub fn new(buf: &'a mut Buffer, area: Rect) -> Self {
        RenderTarget {
            buf,
            area,
            overlay: None,
            overlay_owns_input: false,
            overlay_dims_background: false,
            cursor: None,
            cursor_visible: false,
            cursor_style: crate::terminal::vt::CursorAppearance::default(),
            occlusion: crate::terminal::kitty_graphics::Occlusion::default(),
        }
    }
    pub fn area(&self) -> Rect {
        self.area
    }
    pub fn buffer_mut(&mut self) -> &mut Buffer {
        self.buf
    }
    pub fn render_widget<W: Widget>(&mut self, widget: W, area: Rect) {
        widget.render(area, self.buf);
    }
    /// Record opaque drawing at its actual per-client render geometry.
    pub(crate) fn cover_graphics(&mut self, area: Rect) {
        self.occlusion.cover(area.intersection(self.area));
    }
    /// Clear an input-owning popup and record its bounds for the client-owned dock.
    pub(crate) fn clear_overlay(&mut self, area: Rect) {
        let area = self.area.intersection(area);
        if !area.is_empty() {
            self.record_dock_occlusion(area);
            self.overlay_owns_input = true;
            self.cover_graphics(area);
            self.render_widget(Clear, area);
        }
    }
    /// The wire format carries one rectangle, so stacked overlays use their union.
    fn record_dock_occlusion(&mut self, area: Rect) {
        if !area.is_empty() {
            self.overlay = Some(self.overlay.map_or(area, |rect| rect.union(area)));
        }
    }
    pub(crate) fn overlay_owns_input(&self) -> bool {
        self.overlay_owns_input
    }
    /// Dim the backdrop without occluding the client-owned dock or changing symbols.
    fn dim_overlay_background(&mut self, area: Rect, fg: Option<Color>, bg: Color) {
        self.cover_graphics(area);
        self.overlay_dims_background = true;
        let style = Style::new().bg(bg);
        self.buf
            .set_style(area, fg.map_or(style, |fg| style.fg(fg)));
    }
    pub(crate) fn overlay(&self) -> Option<Rect> {
        self.overlay
    }
    pub(crate) fn overlay_dims_background(&self) -> bool {
        self.overlay_dims_background
    }
    pub(crate) fn graphics_occlusion(&self) -> crate::terminal::kitty_graphics::Occlusion {
        self.occlusion.clone()
    }
    pub fn set_cursor_position<P: Into<Position>>(&mut self, position: P) {
        let p = position.into();
        self.cursor = Some((p.x, p.y));
        self.cursor_visible = true;
    }
    pub fn set_cursor_anchor(
        &mut self,
        x: u16,
        y: u16,
        visible: bool,
        style: crate::terminal::vt::CursorAppearance,
    ) {
        self.cursor = Some((x, y));
        self.cursor_visible = visible;
        self.cursor_style = style;
    }
    pub fn cursor(&self) -> Option<(u16, u16)> {
        self.cursor
    }
    pub fn cursor_visible(&self) -> bool {
        self.cursor_visible
    }
    pub fn cursor_style(&self) -> crate::terminal::vt::CursorAppearance {
        self.cursor_style
    }
}

mod board;
mod borders;
pub(crate) mod changelog;
mod cmdinfo;
mod diff;
pub(crate) use diff::{split_max_scroll, stack_jump_scroll, stack_max_scroll, stack_note_index};
mod files;
mod git;
mod help;
mod menu;
mod mission;
mod mobile;
mod panes;
mod picker;
mod preview;
mod search;
mod session_menu;
mod settings;
pub(crate) mod sidebar;
pub(crate) mod workspace_row;
pub(crate) use board::wrap_display_lines;
pub(crate) use sidebar::{DOCK_HEADER_ROWS, SIDEBAR_CHROME_ROWS};
mod status;
pub(crate) mod switcher;
mod tabbar;

/// Frame-based entry (used by `--local` and tests): wrap the terminal's buffer in a
/// `RenderTarget`, render, then copy the resulting cursor back onto the frame.
pub fn render(f: &mut Frame, app: &mut App) {
    let area = f.area();
    let (cursor, visible) = {
        let mut target = RenderTarget::new(f.buffer_mut(), area);
        render_into(&mut target, app);
        (target.cursor, target.cursor_visible)
    };
    if let Some(p) = cursor {
        if visible {
            f.set_cursor_position(p);
        }
    }
}

struct ViewportLayout {
    compact: bool,
    main: Rect,
    status: Rect,
    sidebar_left: Option<Rect>,
    sidebar_right: Option<Rect>,
    left_seam: Option<Rect>,
    right_seam: Option<Rect>,
    mobile_layout: Option<mobile::MobileLayout>,
    tabbar: Rect,
    pane_area: Rect,
    commander_area: Option<Rect>,
    focus: PaneId,
    rects: Vec<(PaneId, Rect)>,
    bordered: bool,
    lone_header: bool,
}

fn compute_viewport_layout(area: Rect, app: &App, interactive: bool) -> ViewportLayout {
    // Automatic mobile presentation is derived from this client's viewport.
    let compact = matches!(
        mobile::resolve_profile(area.width, app.config.layout.mobile_width),
        mobile::MobileProfile::Mobile
    );
    let status_h = if compact { 0 } else { 1 };
    let [main, status] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(status_h)]).areas(area);

    // Two sidebars flank the content (docs/29). Each is shown only if visible,
    // non-empty, and it (with the other) leaves the panes at least 24 columns —
    // the right yields space first, then the left. A width that would fall below
    // the minimum drops the sidebar entirely (matching the original behavior).
    let min = crate::app::SIDEBAR_WIDTH_MIN;
    let fit = |w: u16, budget: u16| -> u16 {
        let w = w.min(budget.saturating_sub(24));
        if w >= min {
            w
        } else {
            0
        }
    };
    let lw = if compact || !app.sidebars.left.shown() {
        0
    } else {
        fit(app.sidebars.left.width, main.width)
    };
    let rw = if compact || !app.sidebars.right.shown() {
        0
    } else {
        fit(app.sidebars.right.width, main.width.saturating_sub(lw))
    };
    let [left_area, content, right_area] = Layout::horizontal([
        Constraint::Length(lw),
        Constraint::Min(0),
        Constraint::Length(rw),
    ])
    .areas(main);
    let sidebar_left = (lw > 0).then_some(left_area);
    let sidebar_right = (rw > 0).then_some(right_area);
    // The draggable edge seam of each shown sidebar — the `│` column drawn by
    // `draw_sidebar` (left sidebar's right edge, right sidebar's left edge).
    // Recomputed every frame, so a hidden sidebar leaves `None` and its drag can
    // never fire (docs/29).
    let left_seam = sidebar_left.map(|a| Rect::new(a.right().saturating_sub(1), a.y, 1, a.height));
    let right_seam = sidebar_right.map(|a| Rect::new(a.x, a.y, 1, a.height));

    let mobile_layout = compact.then(|| mobile::compute_layout(content));
    let (tabbar, full_pane_area) = if let Some(layout) = mobile_layout {
        (layout.header, layout.content)
    } else {
        let [tabbar, pane_area] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(content);
        (tabbar, pane_area)
    };
    // The interactive Commander has its own bottom strip, rather than
    // painting over terminal cells. Passive clients keep their full viewport.
    let commander_height = if interactive && app.commander.is_some() {
        app.commander_height.min(
            full_pane_area
                .height
                .saturating_sub(crate::layout::MIN_PANE),
        )
    } else {
        0
    };
    let (pane_area, commander_area) = if commander_height >= crate::app::COMMANDER_MIN_HEIGHT {
        let [panes, commander_strip] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(commander_height)])
                .areas(full_pane_area);
        (panes, Some(commander_strip))
    } else {
        (full_pane_area, None)
    };

    let focus = app.layout().focus;
    // Compact mode shows a single full-screen pane (like zoom) — tiling is
    // useless on a phone; the switcher handles navigation.
    let rects: Vec<(PaneId, Rect)> = if app.zoomed || compact {
        vec![(focus, pane_area)]
    } else {
        app.layout()
            .panes(pane_area)
            .into_iter()
            .map(|p| (p.id, p.rect))
            .collect()
    };
    // Only frame panes when the tab is split; a lone pane needs no border.
    let bordered = rects.len() > 1;
    // Title visibility is shared by lone and split panes. A zoomed split keeps
    // its one-row header even when titles are hidden so the mouse/touch restore
    // control remains available.
    let lone_header = !bordered && !compact && (app.config.layout.show_titles || app.zoomed);

    ViewportLayout {
        compact,
        main,
        status,
        sidebar_left,
        sidebar_right,
        left_seam,
        right_seam,
        mobile_layout,
        tabbar,
        pane_area,
        commander_area,
        focus,
        rects,
        bordered,
        lone_header,
    }
}

/// The actual UI render, over a buffer we own (`RenderTarget`). The server calls
/// this directly with its frame buffer; `render` above adapts a `Frame` to it.
pub fn render_into(f: &mut RenderTarget, app: &mut App) {
    let area = f.area();
    if area.width >= 24 && area.height >= 6 && !app.workspaces.is_empty() {
        app.refresh_core_bar_widgets();
        if app.ws_menu.is_some() && app.ws_menu_target_index().is_none() {
            app.close_ws_menu();
        }
        if app
            .worktree_delete
            .as_deref()
            .is_some_and(|id| !app.workspaces.iter().any(|w| w.id == id))
        {
            app.worktree_delete = None;
        }
        if app.named_session_menu.is_none() {
            app.close_session_menu();
        }
        // Warm read caches ahead of the immutable draw pass.
        if app.workspace_query.active() {
            let _ = app.filtered_workspace_rows();
        }
        if app.agent_query.active() {
            let _ = app.filtered_agent_targets();
        }
        let _ = app.file_tree.visible_rows();

        let layout = compute_viewport_layout(area, app, true);
        if layout.compact {
            // The mobile header replaces the desktop bar, so an active resize
            // to phone width dismisses any desktop overflow popup before draw.
            app.bar.overflow = None;
        }
        for (id, rect) in &layout.rects {
            let Some(content) =
                pane_content(*rect, layout.bordered, layout.compact, layout.lone_header)
            else {
                continue;
            };
            let resized = app
                .panes
                .get_mut(id)
                .map(|p| p.resize(content.width, content.height))
                .unwrap_or(false);
            // A real resize (e.g. switching to a tab whose panes have a different
            // geometry) repaints the agent; note it so detection freezes briefly
            // and a reflowed spinner can't flip the pane to "working" (docs/07).
            if resized {
                if let Some(search) = app.pane_search.as_mut().filter(|search| search.pane == *id) {
                    search.invalidate_matches();
                }
                if let Some(s) = app.status.get_mut(id) {
                    s.last_resize = Some(std::time::Instant::now());
                    s.force_detect = true;
                }
            }
        }
        if !app.active_is_orch() && !app.active_is_mission() && app.active_git().is_none() {
            let preview_rects: Vec<(PaneId, Rect)> = layout
                .rects
                .iter()
                .filter_map(|(id, rect)| {
                    pane_content(*rect, layout.bordered, layout.compact, layout.lone_header)
                        .map(|content| (*id, content))
                })
                .collect();
            app.ensure_preview_layouts(&preview_rects);
        }
    }

    let (geom, feedback) = render_frame(f, app, true);
    feedback.commit(app, &geom);
    app.active_frame = geom;
}

/// Render a secondary client's viewport without letting that projection become
/// the interactive view, resize the shared PTYs, or mutate `App` state.
///
/// Taking `&App` makes passive-client geometry and scroll isolation a
/// compile-time guarantee: the pass produces a fresh [`FrameGeometry`] and a
/// disposable [`ViewportFeedback`], extracts the narrow [`ClientProjection`],
/// and drops the rest.
pub(crate) struct ClientProjection {
    pub pane_content: Vec<(PaneId, Rect)>,
    pub hyperlinks: Vec<crate::app::RenderedHyperlink>,
    pub shell_dock: Option<Rect>,
    pub left_seam: Option<Rect>,
    pub right_seam: Option<Rect>,
    pub main_area: Rect,
    pub pane_area: Rect,
    pub shell_overlay: Option<Rect>,
    pub session_slot: Option<Rect>,
    pub session_button: Option<Rect>,
}

pub(crate) fn workspace_picker_modal_rect(area: Rect, mobile: bool) -> Rect {
    picker::workspace_picker_modal_rect(area, mobile)
}

pub(crate) fn render_projection(f: &mut RenderTarget, app: &App) -> ClientProjection {
    let (geom, _feedback) = render_frame(f, app, false);
    geom.into_client_projection(f.overlay())
}

/// Whether a PTY-only frame may reuse a client's complete UI buffer.
/// Every state that draws over pane content or changes terminal styling forces
/// the ordinary full renderer. Conservative false negatives cost one full
/// frame; a false positive could corrupt visible output.
pub(crate) fn retained_pty_eligible(app: &App) -> bool {
    app.mode == Mode::Normal
        // The VT damage contract forces a full projection when title chrome
        // changes. Enabling titles alone need not disable retained rendering.
        && app.selection.is_none()
        && app.copy_mode.is_none()
        && app.hover_link.is_none()
        && app.search_flash.is_none()
        && app.pane_search.is_none()
        && app.settings.is_none()
        && app.commander.is_none()
        && app.picker.is_none()
        && !app.help_open
        && !app.changelog_open
        && app.cmd_inspect.is_none()
        && app.worktree_prompt.is_none()
        && app.worktree_open.is_none()
        && app.tab_rename.is_none()
        && app.tab_menu.is_none()
        && app.ws_rename.is_none()
        && app.pane_rename.is_none()
        && app.ws_menu.is_none()
        && app.pane_menu.is_none()
        && app.agent_menu.is_none()
        && app.file_menu.is_none()
        && app.diff_menu.is_none()
        && app.orch_menu.is_none()
        && app.dock_menu.is_none()
        && app.file_prompt.is_none()
        && app.file_delete.is_none()
        && app.worktree_delete.is_none()
        && !app.switcher
        && app.named_session_menu.is_none()
        && app.search.is_none()
        && app.orch_form.is_none()
        && app.orch_start.is_none()
        && app.orch_detail.is_none()
        && app.mission_detail.is_none()
        && app.mission_answer.is_none()
        && app.bar.overflow.is_none()
        && app.toast.is_none()
        && !app.active_is_git()
        && !app.active_is_orch()
        && !app.active_is_mission()
}

/// Apply owned VT damage to an already complete active-client projection.
pub(crate) fn patch_terminal_damage(
    target: &mut RenderTarget,
    app: &App,
    content_rects: &[(PaneId, Rect)],
    snapshots: &std::collections::HashMap<PaneId, crate::terminal::vt::DamageSnapshot>,
    hyperlinks: &mut Vec<crate::app::RenderedHyperlink>,
) -> Result<(), ()> {
    panes::patch_terminal_damage(target, app, content_rects, snapshots, hyperlinks)
}

fn render_frame(
    f: &mut RenderTarget,
    app: &App,
    interactive: bool,
) -> (FrameGeometry, ViewportFeedback) {
    f.overlay = None;
    f.overlay_owns_input = false;
    f.overlay_dims_background = false;
    f.occlusion = crate::terminal::kitty_graphics::Occlusion::default();
    // Cell-style overlays do not yet publish individual painted spans. Treat
    // these conservatively as opaque, independently of retained-render eligibility.
    // Copy mode clips images under its highlighted cells in each pane, like
    // a mouse selection, instead of hiding every image on screen.
    if app.search_flash.is_some() || app.pane_search.is_some() {
        f.cover_graphics(f.area());
    }
    let t = &app.theme;
    // The active i18n catalog (Copy `&'static`), passed to draw fns that don't
    // get the whole `App` (picker, git tab) so all chrome is localized (docs/21).
    let cat = app.catalog;
    let area = f.area();
    f.render_widget(Block::new().style(Style::new().bg(t.mantle)), area);

    // Every render starts from a fresh FrameGeometry — early returns leave zero
    // stale hit targets without manual clearing lists.
    let mut geom = FrameGeometry {
        bar_generation: app.bar.geometry_generation,
        ..FrameGeometry::default()
    };
    let mut feedback = ViewportFeedback::from_app(app);

    // An absurdly small window can't hold the chrome — say so instead of
    // drawing degraded fragments. (Every draw fn is underflow-safe regardless;
    // this is purely the friendlier message.)
    if area.width < 24 || area.height < 6 {
        f.cover_graphics(area);
        if area.height > 0 {
            let msg = "◱ enlarge terminal";
            let y = area.y + area.height / 2;
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(msg, Style::new().fg(t.overlay1)))),
                Rect::new(area.x, y, area.width, 1),
            );
        }
        return (geom, feedback);
    }

    // Restore or shell startup can fail before a workspace exists. Keep this
    // guard before every renderer that indexes `app.ws()`. Normal close paths
    // immediately create a real home terminal and never use this surface.
    if app.workspaces.is_empty() {
        f.render_widget(Block::new().style(Style::new().bg(t.mantle)), area);
        if let Some((text, _)) = &app.toast {
            draw_toast(f, area, text, t, &geom);
        }
        return (geom, feedback);
    }

    let layout = compute_viewport_layout(area, app, interactive);
    geom.compact = layout.compact;
    geom.main_area = layout.main;
    geom.left_seam = layout.left_seam;
    geom.right_seam = layout.right_seam;
    geom.pane_area = layout.pane_area;
    geom.commander_area = layout.commander_area;

    let mut ws_rects = Vec::new();
    let mut agent_rects = Vec::new();
    let mut automation_rects = Vec::new();
    let mut session_rects = Vec::new();
    let mut new_ws_rect = None;
    for (opt, side) in [
        (layout.sidebar_left, Side::Left),
        (layout.sidebar_right, Side::Right),
    ] {
        if let Some(s) = opt {
            let (w, a, scheduled, se, n) =
                sidebar::draw_sidebar(f, side, s, app, &mut geom, &mut feedback, t);
            ws_rects.extend(w);
            agent_rects.extend(a);
            automation_rects.extend(scheduled);
            session_rects.extend(se);
            new_ws_rect = new_ws_rect.or(n);
        }
    }
    let (tab_rects, tab_close_rects, tab_prev, tab_next) =
        if let Some(mobile_layout) = layout.mobile_layout {
            geom.sidebar_toggle_rect = None;
            geom.right_sidebar_toggle_rect = None;
            mobile::render_header(f, mobile_layout, app, &mut geom, t);
            (Vec::new(), Vec::new(), None, None)
        } else {
            tabbar::draw_tabbar(f, layout.tabbar, app, &mut geom, t)
        };
    // Behind the panes, use the (dark) pane background.
    f.render_widget(
        Block::new().style(Style::new().bg(t.mantle)),
        layout.pane_area,
    );
    // The focused pane's ✕ close and ⤢ zoom buttons, for mouse hit-testing.
    let focused_rect = layout
        .bordered
        .then(|| {
            layout
                .rects
                .iter()
                .find(|(id, _)| *id == layout.focus)
                .map(|(_, r)| *r)
        })
        .flatten();
    geom.pane_close_rect = focused_rect.and_then(|r| pane_close_rect(r, layout.bordered));
    // Zoom button: the split-title ⤢ when bordered, else the lone-header ⤡ that
    // restores a *zoomed* single pane (so a phone can un-zoom).
    geom.pane_zoom_rect = if layout.bordered {
        focused_rect.and_then(|r| pane_zoom_rect(r, layout.bordered))
    } else if app.zoomed {
        layout
            .rects
            .iter()
            .find(|(id, _)| *id == layout.focus)
            .map(|(_, r)| lone_zoom_rect(*r))
            .filter(|r| r.width >= 3)
    } else {
        None
    };

    // A git tab / orchestration board fills the pane area with a dashboard
    // instead of terminals.
    let mut git_section_rects = Vec::new();
    let mut title_rects: Vec<(PaneId, Rect)> = Vec::new();
    let cursor = if app.active_is_orch() {
        geom.orch_area = layout.pane_area;
        let rendered = board::render(
            f,
            layout.pane_area,
            &app.orch,
            &app.automation,
            app.orch_scroll,
            app.orch_cursor,
            app.orch_automation_cursor,
            app.orch_view,
            app.orch_flow_mode,
            layout.compact,
            app.hover,
            cat,
            t,
        );
        feedback.orch_scroll = rendered.scroll;
        geom.orch_hits = rendered.hits;
        None
    } else if app.active_is_mission() {
        // Mission Control (docs/54): rows are precomputed from `App`, stashed in
        // `ViewportFeedback` for keyboard activation, then drawn.
        geom.mission_area = layout.pane_area;
        let rows = app.build_mission_rows();
        let automation_health = app.automation.health();
        let automation_rows = app.automation_views();
        let rendered = mission::render(
            f,
            layout.pane_area,
            &rows,
            app.mission_scroll,
            app.mission_cursor,
            app.mission_scope,
            app.mission_usage_refreshing(),
            app.mission_burn,
            app.config.mission_budget,
            automation_health,
            &automation_rows,
            layout.compact,
            cat,
            t,
        );
        feedback.mission_scroll = rendered.scroll;
        geom.mission_scope_rects = rendered.scope_rects;
        geom.mission_refresh_rect = rendered.refresh_rect;
        geom.mission_automation_rects = rendered.automation_rects;
        geom.mission_row_rects = rendered.row_rects;
        feedback.mission_rows = Some(rows);
        None
    } else if let Some(g) = app.active_git() {
        let rendered = git::render(f, layout.pane_area, g, layout.compact, cat, t);
        git_section_rects = rendered.section_rects;
        feedback.git = Some(rendered.feedback);
        None
    } else {
        let cursor = panes::draw_panes(
            f,
            &layout.rects,
            layout.bordered,
            layout.lone_header,
            app,
            &mut geom,
            t,
        );
        // Draw all pane borders in one overlay pass (manual cell-by-cell), then
        // the dot+path+close titles ON each top border row.
        if layout.bordered {
            let border_focus = app
                .pane_navigation
                .filter(|navigation| {
                    app.mode == Mode::PaneNavigate
                        && navigation.workspace == app.active_ws
                        && navigation.tab == app.ws().active_tab
                })
                .map_or(Some(layout.focus), |navigation| {
                    match navigation.candidate {
                        PaneNavigationTarget::Pane(pane)
                            if layout.rects.iter().any(|(id, _)| *id == pane) =>
                        {
                            Some(pane)
                        }
                        PaneNavigationTarget::Pane(_) => Some(layout.focus),
                        PaneNavigationTarget::Commander => None,
                    }
                });
            let hover_divider = if app.mode == Mode::PaneNavigate {
                None
            } else {
                app.hover_divider.as_ref()
            };
            borders::render_pane_borders(f, &layout.rects, border_focus, hover_divider, t);
            if app.config.layout.show_titles {
                title_rects = panes::draw_pane_titles(f, &layout.rects, layout.focus, app, t);
            }
        }
        cursor
    };
    geom.git_section_rects = git_section_rects;
    geom.pane_title_rects = title_rects;
    // Per-pane content rects so mouse drags map to grid cells for text selection
    // (a git tab has no selectable terminal panes).
    geom.pane_content_rects =
        if app.active_is_git() || app.active_is_orch() || app.active_is_mission() {
            Vec::new()
        } else {
            layout
                .rects
                .iter()
                .filter_map(|(id, r)| {
                    pane_content(*r, layout.bordered, layout.compact, layout.lone_header)
                        .map(|c| (*id, c))
                })
                .collect()
        };
    status::draw_status(f, layout.status, app, &mut geom, t);
    // The strip is pane chrome. Menus, modals, and toasts must paint over it.
    let commander_cursor = match (layout.commander_area, app.commander.as_ref()) {
        (Some(commander_area), Some(commander)) => draw_commander(
            f,
            commander_area,
            layout.pane_area.y,
            app,
            commander,
            cat,
            t,
        )
        .filter(|_| commander.focused && app.commander_accepts_input()),
        _ => None,
    };

    // Read-only overflow is attachment-local geometry over server-owned bar
    // content. Draw it above chrome and panes, below modal workflows, only on
    // desktop layouts where the bar exists.
    geom.bar_overflow_rect = (!layout.compact)
        .then(|| crate::bar::render::draw_overflow(f, area, &app.bar, t))
        .flatten();

    // The Settings modal draws last, on top of everything, and owns the cursor.
    let settings_hits = app
        .settings
        .is_some()
        .then(|| settings::draw_settings(f, area, app, layout.compact, t));
    if let Some(h) = &settings_hits {
        geom.settings_modal_rect = Some(h.modal);
        geom.settings_close_rect = Some(h.close);
        geom.settings_tab_rects = h.tabs.clone();
        geom.settings_ctl_rects = h.ctls.clone();
        geom.settings_theme_remove_rects = h.theme_remove.clone();
        geom.settings_arrow_rects = h.arrows.clone();
        feedback.settings_list_scroll = Some(h.list_scroll);
    }
    // A module-setting prompt sits above the modal it was opened from.
    settings::draw_module_setting_prompt(f, area, app, t);

    // The folder picker also draws last (over everything) when open.
    let picker_open = app.picker.is_some();
    if let Some(p) = &app.picker {
        geom.picker_rects = picker::draw_picker(
            f,
            area,
            p,
            app.client_machine_capable,
            layout.compact,
            cat,
            t,
        );
    }

    // The keyboard cheat-sheet overlay draws on top of everything.
    if app.help_open {
        help::draw_help(f, area, app, &mut geom, &mut feedback, t);
    }
    // The changelog modal (click the version number) draws on top too.
    if app.changelog_open {
        changelog::draw_changelog(f, area, app, &mut geom, &mut feedback, t);
    }
    // The running-command overlay from the pane context menu draws above that.
    if let Some(c) = app.cmd_inspect.as_ref() {
        cmdinfo::draw(f, area, c, t);
    }
    // Text-input modals: each returns the rects of its clickable ⏎/esc footer
    // hints (or `None` while an error occupies the line), stashed so the mouse
    // layer can act on them.
    let hover = app.hover;
    // The new-worktree branch prompt (docs/18 WT).
    if let Some(buf) = app.worktree_prompt.as_deref() {
        let (c, x, modal) = picker::draw_worktree_prompt(
            f,
            area,
            buf,
            app.worktree_error.as_deref(),
            hover,
            cat,
            t,
        );
        geom.modal_commit_rect = c;
        geom.modal_cancel_rect = x;
        geom.worktree_prompt_rect = Some(modal);
    }
    // The open-worktree list modal (docs/18 WT).
    if let Some(list) = app.worktree_open.as_ref() {
        let (c, x, rects) = picker::draw_worktree_open(f, area, list, hover, cat, t);
        geom.modal_commit_rect = c;
        geom.modal_cancel_rect = x;
        geom.worktree_open_rects = rects;
    }
    // The tab-rename modal (docs/28).
    if let Some(r) = app.tab_rename.as_ref() {
        let (c, x) = picker::draw_tab_rename(f, area, &r.buffer, r.cursor, hover, cat, t);
        geom.modal_commit_rect = c;
        geom.modal_cancel_rect = x;
    }
    // The workspace-rename modal, then the right-click context menu (on top).
    if let Some(r) = app.ws_rename.as_ref() {
        let (c, x) = picker::draw_ws_rename(f, area, &r.buffer, r.cursor, hover, cat, t);
        geom.modal_commit_rect = c;
        geom.modal_cancel_rect = x;
    }
    // The pane-rename modal (same look), from the pane / AGENTS right-click menu.
    if let Some(r) = app.pane_rename.as_ref() {
        let (c, x) = picker::draw_pane_rename(f, area, &r.buffer, r.cursor, hover, cat, t);
        geom.modal_commit_rect = c;
        geom.modal_cancel_rect = x;
    }
    if app.tab_menu.is_some() {
        menu::draw_tab_menu(f, area, app, &mut geom, &mut feedback, interactive, cat, t);
    }
    if app.pane_menu.is_some() {
        menu::draw_pane_menu(f, area, app, &mut geom, &mut feedback, interactive, cat, t);
    }
    if app.agent_menu.is_some() {
        menu::draw_agent_menu(f, area, app, &mut geom, &mut feedback, cat, t);
    }
    if app.ws_menu.is_some() {
        menu::draw_ws_menu(f, area, app, &mut geom, &mut feedback, interactive, cat, t);
    }
    // The FILES-dock context menu + its create/rename/delete modals (docs/38).
    if app.file_menu.is_some() && app.search.is_none() {
        menu::draw_file_menu(f, area, app, &mut geom, &mut feedback, cat, t);
    }
    if app.diff_menu.is_some() {
        menu::draw_diff_menu(f, area, app, &mut geom, &mut feedback, t);
    }
    if app.orch_menu.is_some() {
        menu::draw_orch_menu(f, area, app, &mut geom, &mut feedback, cat, t);
    }
    // A module dock row's own context menu (docs/52).
    if app.dock_menu.is_some() {
        menu::draw_dock_menu(f, area, app, &mut geom, &mut feedback, t);
    }
    if let Some(p) = &app.file_prompt {
        let title = files::file_prompt_title(p);
        let (c, x) = picker::draw_rename_titled(
            f,
            area,
            title,
            &p.buffer,
            p.error.as_deref(),
            hover,
            cat,
            t,
        );
        geom.modal_commit_rect = c;
        geom.modal_cancel_rect = x;
    }
    if let Some(path) = &app.file_delete {
        let (c, x) = files::draw_delete_confirm(f, area, path, None, hover, t);
        geom.modal_commit_rect = c;
        geom.modal_cancel_rect = x;
    }
    // Worktree-delete confirm (docs/18 WT): reuses the delete modal, worded for a
    // worktree since it also removes the git worktree, not just a folder.
    let worktree_path = app
        .worktree_delete
        .as_deref()
        .and_then(|id| app.workspaces.iter().find(|workspace| workspace.id == id))
        .map(|w| &w.cwd);
    if let Some(path) = worktree_path {
        let (c, x) = files::draw_delete_confirm(
            f,
            area,
            path,
            Some("Delete worktree and its files?"),
            hover,
            t,
        );
        geom.modal_commit_rect = c;
        geom.modal_cancel_rect = x;
    }
    // The board's new-task form (docs/22 ORCH-7).
    if let Some(form) = &app.orch_form {
        geom.orch_hits = board::draw_form(f, area, form, cat, t);
    }
    // The board's start-worker picker and task detail overlay.
    if let Some(start) = &app.orch_start {
        geom.orch_hits = board::draw_start(f, area, start, cat, t);
    }
    if let Some(id) = &app.orch_detail {
        let clamped = app
            .orch
            .tasks
            .iter()
            .find(|task| &task.id == id)
            .map(|task| board::draw_detail(f, area, task, app.orch_detail_scroll, cat, t))
            .or_else(|| {
                app.automation.automation(id).map(|automation| {
                    board::draw_automation_detail(
                        f,
                        area,
                        board::AutomationDetail {
                            automation,
                            state: &app.automation,
                            preview: &app.orch_automation_preview,
                        },
                        app.orch_detail_scroll,
                        cat,
                        t,
                    )
                })
            });
        if let Some(rendered) = clamped {
            feedback.orch_detail_scroll = rendered.scroll;
            geom.orch_hits = rendered.hits;
        }
    }
    // Mission Control's row-detail overlay and inline answer input (docs/54).
    if app.active_is_mission() {
        let mission_rows = feedback
            .mission_rows
            .as_deref()
            .unwrap_or(&app.mission_rows);
        if let Some(idx) = app.mission_detail {
            if let Some(row) = mission_rows.get(idx) {
                mission::draw_detail(f, area, row, cat, t);
            }
        }
        if let Some(text) = &app.mission_answer {
            mission::draw_answer(f, area, text, cat, t);
        }
    }
    // The touch switcher overlay (docs/18), above the chrome but below a toast.
    if app.switcher {
        if layout.compact {
            mobile::render_navigator(f, area, app, &mut geom, &mut feedback, t);
        } else {
            switcher::draw_switcher(f, area, app, &mut geom, &mut feedback, t);
        }
    }
    if app.named_session_menu.is_some() {
        session_menu::draw_session_menu(f, area, app, &mut geom, &mut feedback, t);
        if app.session_menu.is_some() {
            menu::draw_session_menu(f, area, app, &mut geom, &mut feedback, cat, t);
        }
        if let Some(name) = app.session_delete_confirm.as_deref() {
            let (commit, cancel) = files::draw_named_delete_confirm(
                f,
                area,
                name,
                cat.session_delete_confirm,
                app.hover,
                t,
            );
            geom.modal_commit_rect = commit;
            geom.modal_cancel_rect = cancel;
        }
    }
    // The global scrollback-search overlay (docs/63), above the chrome.
    if app.search.is_some() {
        search::draw_search(f, area, app, &mut geom, t);
        if app.file_menu.is_some() {
            menu::draw_file_menu(f, area, app, &mut geom, &mut feedback, cat, t);
        }
    }
    // A transient toast (e.g. "Copied") flashes on top of everything.
    if let Some((text, _)) = &app.toast {
        draw_toast(f, area, text, t, &geom);
    }

    let cursor = if app.mode == Mode::PaneNavigate
        || settings_hits.is_some()
        || (interactive
            && app
                .commander
                .as_ref()
                .is_some_and(|commander| commander.focused))
        || app.search.is_some()
        || picker_open
        || app.bar.overflow.is_some()
        || app.help_open
        || app.named_session_menu.is_some()
        || app.session_delete_confirm.is_some()
        || app.worktree_prompt.is_some()
        || app.worktree_open.is_some()
        || app.tab_rename.is_some()
        || app.tab_menu.is_some()
        || app.ws_rename.is_some()
        || app.pane_rename.is_some()
        || app.ws_menu.is_some()
        || app.pane_menu.is_some()
        || app.agent_menu.is_some()
        || app.session_menu.is_some()
        || app.file_menu.is_some()
        || app.diff_menu.is_some()
        || app.orch_menu.is_some()
        || app.dock_menu.is_some()
        || app.file_prompt.is_some()
        || app.file_delete.is_some()
        || app.worktree_delete.is_some()
        || app.switcher
        || app.orch_form.is_some()
        || app.orch_start.is_some()
        || app.orch_detail.is_some()
    {
        None
    } else {
        cursor
    };
    if let Some((x, y, visible, style)) = cursor {
        f.set_cursor_anchor(x, y, visible, style);
    }
    geom.last_cursor = cursor.map(|(x, y, _, _)| (x, y));
    if app.commander_accepts_input() {
        if let Some((x, y)) = commander_cursor {
            f.set_cursor_anchor(x, y, true, crate::terminal::vt::CursorAppearance::default());
            geom.last_cursor = Some((x, y));
        }
    }
    geom.pane_rects = layout.rects;
    geom.tab_rects = tab_rects;
    geom.tab_close_rects = tab_close_rects;
    geom.tab_prev_rect = tab_prev;
    geom.tab_next_rect = tab_next;
    geom.ws_rects = ws_rects;
    geom.agent_rects = agent_rects;
    geom.automation_rects = automation_rects;
    geom.session_rects = session_rects;
    geom.new_ws_rect = new_ws_rect;

    (geom, feedback)
}

fn draw_commander(
    f: &mut RenderTarget,
    rect: Rect,
    pane_top: u16,
    app: &App,
    commander: &crate::commander::Commander,
    cat: &crate::i18n::Catalog,
    t: &Theme,
) -> Option<(u16, u16)> {
    if rect.width < 24 || rect.height < 3 {
        return None;
    }
    let preview = commander
        .preview
        .iter()
        .filter_map(|id| {
            let status = app.status.get(id)?;
            app.panes.contains_key(id).then(|| {
                if app.is_agent_pane(*id) {
                    format!("p{} {} {}", id.0, status.agent, status.state.label())
                } else {
                    format!("p{} {}", id.0, status.agent)
                }
            })
        })
        .collect::<Vec<_>>()
        .join(" · ");
    let title = if preview.is_empty() {
        cat.commander_title.to_string()
    } else {
        format!("{} · {}", cat.commander_title, preview)
    };
    // Match split-pane chrome: plain border and dark terminal background.
    // Clear the whole strip first so underlying/previous frame glyphs cannot
    // show through the composer (including stale split-pane dividers).
    f.render_widget(Block::new().style(Style::new().bg(t.mantle)), rect);
    let title = truncate(&title, rect.width.saturating_sub(4) as usize);
    let block = Block::bordered()
        .border_type(BorderType::Plain)
        .title(Span::styled(
            format!(" {title} "),
            Style::new().fg(t.accent).bg(t.mantle).bold(),
        ))
        .border_style(
            Style::new()
                .fg(
                    if commander.focused
                        || (app.mode == Mode::PaneNavigate
                            && app.pane_navigation.is_some_and(|navigation| {
                                matches!(navigation.candidate, PaneNavigationTarget::Commander)
                            }))
                    {
                        t.border_focus
                    } else {
                        t.border
                    },
                )
                .bg(t.mantle),
        )
        .style(Style::new().bg(t.mantle).fg(t.text));
    f.render_widget(block, rect);
    let inner = Rect::new(rect.x + 2, rect.y + 1, rect.width - 4, rect.height - 2);
    let output_rows = if commander.read_output.is_some() {
        inner.height.saturating_sub(2)
    } else {
        0
    };
    let editor_height = inner.height.saturating_sub(output_rows + 1).max(1);
    let (display_draft, display_cursor, display_selection) = commander_display_draft(
        &commander.draft,
        commander.cursor,
        commander.selection(),
        &commander.staged_images,
    );
    let (lines, cursor_row, cursor_column) = commander_editor_lines(
        &display_draft,
        display_cursor,
        display_selection,
        inner.width.saturating_sub(2) as usize,
        editor_height as usize,
        t,
    );
    for (visible_row, line) in lines.into_iter().enumerate() {
        f.render_widget(
            Paragraph::new(line).style(Style::new().bg(t.mantle).fg(t.text)),
            Rect::new(inner.x, inner.y + visible_row as u16, inner.width, 1),
        );
    }
    if let Some(output) = commander.read_output.as_ref() {
        let end = output.len().saturating_sub(commander.read_scroll);
        let start = end.saturating_sub(output_rows as usize);
        for (index, line) in output[start..end].iter().enumerate() {
            f.render_widget(
                Paragraph::new(truncate(line, inner.width as usize))
                    .style(Style::new().bg(t.mantle).fg(t.overlay1)),
                Rect::new(
                    inner.x,
                    inner.y + editor_height + index as u16,
                    inner.width,
                    1,
                ),
            );
        }
    }
    // An armed confirmation prompt (kept in `receipt`) always owns this line.
    // Otherwise results that finished while a prompt was showing come first,
    // so they are seen even when an older message is still in `receipt`.
    let held = if commander.confirming() {
        None
    } else {
        commander.held_summary()
    };
    let footer = if let Some(result) = commander.delivery_results.get(commander.delivery_index) {
        result
    } else if let Some(held) = held.as_deref() {
        held
    } else if let Some(receipt) = commander.receipt.as_deref() {
        receipt
    } else if commander.guided_orch.is_some() {
        cat.commander_guided_hint
    } else {
        if inner.width < 64 {
            cat.commander_hint_compact
        } else {
            cat.commander_hint
        }
    };
    if inner.height > 1 {
        f.render_widget(
            Paragraph::new(if commander.delivery_results.len() > 1 {
                format!(
                    "{}/{} {footer}  ↑↓",
                    commander.delivery_index + 1,
                    commander.delivery_results.len()
                )
            } else {
                footer.to_string()
            })
            .style(Style::new().bg(t.mantle).fg(t.overlay1)),
            Rect::new(inner.x, inner.y + inner.height - 1, inner.width, 1),
        );
    }
    if commander.focused && app.commander_accepts_input() {
        draw_commander_slash_preview(f, rect, pane_top, commander, cat, t);
        draw_commander_module_preview(f, rect, pane_top, commander, cat, t);
    }
    Some((
        inner.x + (2 + cursor_column).min(inner.width.saturating_sub(1) as usize) as u16,
        inner.y + cursor_row as u16,
    ))
}

fn draw_commander_slash_preview(
    f: &mut RenderTarget,
    strip: Rect,
    pane_top: u16,
    commander: &crate::commander::Commander,
    cat: &crate::i18n::Catalog,
    t: &Theme,
) {
    let Some((matches, selected)) = commander.slash_menu() else {
        return;
    };
    let Some((popup, visible)) =
        crate::commander::slash_popup_layout(strip, pane_top, matches.len())
    else {
        return;
    };
    f.render_widget(
        Block::bordered()
            .border_type(BorderType::Plain)
            .title(Span::styled(
                format!(" {} ", cat.commander_slash_title),
                Style::new().fg(t.accent).bold(),
            ))
            .border_style(Style::new().fg(t.border_focus))
            .style(Style::new().bg(t.mantle).fg(t.text)),
        popup,
    );
    let first = crate::commander::slash_window_start(selected, matches.len(), visible);
    for (row, spec) in matches.iter().skip(first).take(visible).enumerate() {
        let active = first + row == selected;
        let index = crate::commander::SLASH_ACTIONS
            .iter()
            .position(|action| action.name == spec.name)
            .unwrap_or(0);
        let line = format!(
            "{} {:<13} {}",
            if active { "›" } else { " " },
            spec.name,
            cat.commander_slash_summaries[index]
        );
        f.render_widget(
            Paragraph::new(truncate(&line, popup.width.saturating_sub(4) as usize)).style(
                Style::new()
                    .bg(if active { t.surface0 } else { t.mantle })
                    .fg(if active { t.accent } else { t.text }),
            ),
            Rect::new(popup.x + 1, popup.y + 1 + row as u16, popup.width - 2, 1),
        );
    }
    if first > 0 {
        f.render_widget(
            Paragraph::new("↑").style(Style::new().bg(t.mantle).fg(t.accent)),
            Rect::new(popup.right() - 2, popup.y + 1, 1, 1),
        );
    }
    if first + visible < matches.len() {
        f.render_widget(
            Paragraph::new("↓").style(Style::new().bg(t.mantle).fg(t.accent)),
            Rect::new(popup.right() - 2, popup.y + visible as u16, 1, 1),
        );
    }
    if matches.is_empty() {
        f.render_widget(
            Paragraph::new(cat.commander_slash_no_match)
                .style(Style::new().bg(t.mantle).fg(t.overlay1)),
            Rect::new(popup.x + 1, popup.y + 1, popup.width - 2, 1),
        );
    }
    if let Some(spec) = matches.get(selected) {
        let usage = if spec.usage.is_empty() {
            spec.name.to_string()
        } else {
            format!("{} {}", spec.name, spec.usage)
        };
        let position = format!("{}/{}", selected + 1, matches.len());
        let position_width = position.len() as u16;
        let usage_width = popup.width.saturating_sub(position_width + 4);
        f.render_widget(
            Paragraph::new(truncate(&usage, usage_width as usize))
                .style(Style::new().bg(t.mantle).fg(t.overlay1)),
            Rect::new(popup.x + 1, popup.bottom() - 2, usage_width, 1),
        );
        f.render_widget(
            Paragraph::new(position).style(Style::new().bg(t.mantle).fg(t.overlay1)),
            Rect::new(
                popup.right() - position_width - 1,
                popup.bottom() - 2,
                position_width,
                1,
            ),
        );
    }
}

fn draw_commander_module_preview(
    f: &mut RenderTarget,
    strip: Rect,
    pane_top: u16,
    commander: &crate::commander::Commander,
    cat: &crate::i18n::Catalog,
    t: &Theme,
) {
    let Some((matches, selected)) = commander.module_menu() else {
        return;
    };
    let Some((popup, visible)) =
        crate::commander::slash_popup_layout(strip, pane_top, matches.len())
    else {
        return;
    };
    f.render_widget(
        Block::bordered()
            .border_type(BorderType::Plain)
            .title(Span::styled(
                format!(" {} ", cat.commander_slash_title),
                Style::new().fg(t.accent).bold(),
            ))
            .border_style(Style::new().fg(t.border_focus))
            .style(Style::new().bg(t.mantle).fg(t.text)),
        popup,
    );
    let first = crate::commander::slash_window_start(selected, matches.len(), visible);
    for (row, entry) in matches.iter().skip(first).take(visible).enumerate() {
        let active = first + row == selected;
        let line = format!(
            "{} {} · {} · {}",
            if active { "›" } else { " " },
            entry.command,
            entry.spec.title,
            entry.spec.module_name
        );
        f.render_widget(
            Paragraph::new(truncate(&line, popup.width.saturating_sub(4) as usize)).style(
                Style::new()
                    .bg(if active { t.surface0 } else { t.mantle })
                    .fg(if active { t.accent } else { t.text }),
            ),
            Rect::new(popup.x + 1, popup.y + 1 + row as u16, popup.width - 2, 1),
        );
    }
    if first > 0 {
        f.render_widget(
            Paragraph::new("↑").style(Style::new().bg(t.mantle).fg(t.accent)),
            Rect::new(popup.right() - 2, popup.y + 1, 1, 1),
        );
    }
    if first + visible < matches.len() {
        f.render_widget(
            Paragraph::new("↓").style(Style::new().bg(t.mantle).fg(t.accent)),
            Rect::new(popup.right() - 2, popup.y + visible as u16, 1, 1),
        );
    }
    if matches.is_empty() {
        f.render_widget(
            Paragraph::new(cat.commander_slash_no_match)
                .style(Style::new().bg(t.mantle).fg(t.overlay1)),
            Rect::new(popup.x + 1, popup.y + 1, popup.width - 2, 1),
        );
    }
    if let Some(entry) = matches.get(selected) {
        let target = match entry.spec.target {
            crate::module::manifest::CommanderTarget::None => "",
            crate::module::manifest::CommanderTarget::Pane => " @pane",
            crate::module::manifest::CommanderTarget::Agent => " @agent-pane",
            crate::module::manifest::CommanderTarget::Tab => " @tab:name",
            crate::module::manifest::CommanderTarget::Workspace => " @workspace:name",
        };
        let input = match entry.spec.input {
            crate::module::manifest::CommanderInput::None => "",
            crate::module::manifest::CommanderInput::Text => " [text]",
        };
        let usage = format!("{}{}{}", entry.command, target, input);
        let position = format!("{}/{}", selected + 1, matches.len());
        let position_width = position.len() as u16;
        let usage_width = popup.width.saturating_sub(position_width + 4);
        f.render_widget(
            Paragraph::new(truncate(&usage, usage_width as usize))
                .style(Style::new().bg(t.mantle).fg(t.overlay1)),
            Rect::new(popup.x + 1, popup.bottom() - 2, usage_width, 1),
        );
        f.render_widget(
            Paragraph::new(position).style(Style::new().bg(t.mantle).fg(t.overlay1)),
            Rect::new(
                popup.right() - position_width - 1,
                popup.bottom() - 2,
                position_width,
                1,
            ),
        );
    }
}

/// Keep delivery/editing tied to the real staged path, but render each live
/// clipboard image as a short token. Cursor and selection offsets follow the
/// visible text so a long private path cannot displace the caret or wrap rows.
fn commander_display_draft<'a>(
    draft: &'a str,
    cursor: usize,
    selection: Option<std::ops::Range<usize>>,
    staged_images: &[PathBuf],
) -> (Cow<'a, str>, usize, Option<std::ops::Range<usize>>) {
    let mut images = staged_images
        .iter()
        .enumerate()
        .filter_map(|(index, path)| {
            let path = path.to_string_lossy();
            draft
                .find(path.as_ref())
                .map(|start| (start..start + path.len(), index + 1))
        })
        .collect::<Vec<_>>();
    if images.is_empty() {
        return (Cow::Borrowed(draft), cursor, selection);
    }
    images.sort_by_key(|(range, _)| range.start);
    let mut visible = String::with_capacity(draft.len());
    let mut mappings = Vec::with_capacity(images.len());
    let mut consumed = 0;
    for (range, number) in images {
        if range.start < consumed {
            continue;
        }
        visible.push_str(&draft[consumed..range.start]);
        let shown_start = visible.len();
        visible.push_str(&format!("[Image #{number}]"));
        mappings.push((range.clone(), shown_start..visible.len()));
        consumed = range.end;
    }
    visible.push_str(&draft[consumed..]);

    let map_offset = |offset: usize, end_bias: bool| {
        let (mut raw_end, mut shown_end) = (0, 0);
        for (raw, shown) in &mappings {
            if offset < raw.start {
                break;
            }
            if offset <= raw.end {
                return if offset == raw.start {
                    shown.start
                } else if offset == raw.end || end_bias {
                    shown.end
                } else {
                    shown.start
                };
            }
            raw_end = raw.end;
            shown_end = shown.end;
        }
        shown_end + offset - raw_end
    };
    let visible_cursor = map_offset(cursor, false);
    let visible_selection =
        selection.map(|range| map_offset(range.start, false)..map_offset(range.end, true));
    (Cow::Owned(visible), visible_cursor, visible_selection)
}

/// Wrap the bounded draft into terminal cells while retaining byte-based
/// selection and the caret's true position across pasted/newline input.
fn commander_editor_lines(
    draft: &str,
    cursor: usize,
    selection: Option<std::ops::Range<usize>>,
    width: usize,
    visible_rows: usize,
    t: &Theme,
) -> (Vec<Line<'static>>, usize, usize) {
    use std::collections::VecDeque;
    use unicode_width::UnicodeWidthChar;

    let width = width.max(1);
    let visible_rows = visible_rows.max(1);
    let mut rows: VecDeque<(usize, Vec<(String, bool)>)> = VecDeque::new();
    rows.push_back((0, Vec::new()));
    let (mut row, mut column) = (0, 0);
    let mut caret = (0, 0);
    let mut caret_seen = false;
    for (index, character) in draft.char_indices() {
        let shown = if character == '\t' { '⇥' } else { character };
        let character_width = UnicodeWidthChar::width(shown).unwrap_or(0);
        if character != '\n' && column + character_width > width {
            if caret_seen && rows.len() >= visible_rows {
                break;
            }
            row += 1;
            column = 0;
            rows.push_back((row, Vec::new()));
            if rows.len() > visible_rows {
                rows.pop_front();
            }
        }
        if index == cursor {
            caret = (row, column);
            caret_seen = true;
        }
        if character == '\n' {
            if caret_seen && rows.len() >= visible_rows {
                break;
            }
            row += 1;
            column = 0;
            rows.push_back((row, Vec::new()));
            if rows.len() > visible_rows {
                rows.pop_front();
            }
            continue;
        }
        let selected = selection
            .as_ref()
            .is_some_and(|range| range.contains(&index));
        let line = &mut rows.back_mut().unwrap().1;
        if let Some((text, state)) = line.last_mut() {
            if *state == selected {
                text.push(shown);
            } else {
                line.push((shown.to_string(), selected));
            }
        } else {
            line.push((shown.to_string(), selected));
        }
        column += character_width;
    }
    if cursor == draft.len() {
        if column >= width {
            row += 1;
            column = 0;
            rows.push_back((row, Vec::new()));
            if rows.len() > visible_rows {
                rows.pop_front();
            }
        }
        caret = (row, column);
    }
    let first_visible = rows.front().unwrap().0;
    let lines = rows
        .into_iter()
        .map(|(index, chunks)| {
            let mut spans = vec![Span::raw(if index == 0 { "› " } else { "  " })];
            spans.extend(chunks.into_iter().map(|(text, selected)| {
                if selected {
                    Span::styled(text, Style::new().fg(t.text).bg(t.sel_bg))
                } else {
                    Span::raw(text)
                }
            }));
            Line::from(spans)
        })
        .collect();
    (lines, caret.0 - first_visible, caret.1)
}

// ── shared layout + state helpers (used across the ui submodules) ──

/// One cell inset on each side, for the border. Used to lay out the box.
fn pane_inner(rect: Rect, bordered: bool) -> Option<Rect> {
    if !bordered {
        if rect.width < 1 || rect.height < 1 {
            return None;
        }
        return Some(rect);
    }
    if rect.width < 4 || rect.height < 4 {
        return None;
    }
    Some(Rect::new(
        rect.x + 1,
        rect.y + 1,
        rect.width - 2,
        rect.height - 2,
    ))
}

/// Horizontal breathing room for a lone (border-less) pane, so its header and
/// terminal content line up with the tab bar's left edge (`area.x + 1`) instead
/// of touching the sidebar. Split panes get spacing from their borders instead.
pub(super) const LONE_PANE_HPAD: u16 = 1;

/// A footer hint line: each `(key, label)` rendered with the **key** in the
/// theme accent and the **label** in light text, separated by a dim `·`. Shared
/// by the modals (Settings / picker) and the git-tab footer. A pair with an
/// empty label is a bare key (e.g. `j/k`).
pub(super) fn hint_line(pairs: &[(&str, &str)], t: &Theme) -> Line<'static> {
    hint_line_with_offsets(pairs, t).0
}

/// Same rendering as [`hint_line`], plus each pair's start column within the
/// rendered line (so hitboxes can be aligned to the visible hints without
/// re-deriving the layout).
pub(super) fn hint_line_with_offsets(
    pairs: &[(&str, &str)],
    t: &Theme,
) -> (Line<'static>, Vec<u16>) {
    let mut spans = vec![Span::raw(" ")];
    let mut offsets = Vec::with_capacity(pairs.len());
    for (i, (key, label)) in pairs.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(" · ", Style::new().fg(t.overlay0)));
        }
        // Column where this pair's key begins: width of everything before it
        // (leading pad + separators + earlier pairs).
        offsets.push(spans.iter().map(|span| span.width() as u16).sum());
        spans.push(Span::styled(
            key.to_string(),
            Style::new().fg(t.accent).bold(),
        ));
        if !label.is_empty() {
            spans.push(Span::styled(
                format!(" {label}"),
                Style::new().fg(t.subtext1),
            ));
        }
    }
    (Line::from(spans), offsets)
}

/// Display width of `s` in terminal columns (CJK = 2 cells, etc.). Fixed-width
/// chrome must measure with this, not `chars().count()`, so translated/CJK labels
/// align (docs/21).
pub(crate) fn display_width(s: &str) -> usize {
    use unicode_width::UnicodeWidthStr;
    s.width()
}

/// Shared dashboard panel chrome used by Mission Control and ORCH. Keeping the
/// border, title, and surface treatment in one place prevents full-tab views
/// from drifting into separate visual systems.
pub(super) fn dashboard_block(
    title: impl Into<String>,
    t: &Theme,
    focus: bool,
) -> ratatui::widgets::Block<'static> {
    use ratatui::widgets::{Block, BorderType, Borders};

    let border = if focus { t.border_focus } else { t.surface1 };
    Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(Style::new().fg(border).bg(t.mantle))
        .title(Span::styled(
            format!(" {} ", title.into()),
            Style::new()
                .fg(if focus { t.accent } else { t.overlay1 })
                .bold(),
        ))
        .style(Style::new().bg(t.mantle))
}

/// Truncate `s` to at most `max` display columns, ending in a `…` when it does not
/// fit. Width-aware like `display_width` (a CJK glyph counts as two, and is never
/// split), so a narrowed sidebar clips long node/agent/branch names gracefully
/// instead of hard-cutting mid-glyph (docs/29).
/// Format a UTC Unix timestamp for sidebar, board, and Mission Control labels.
pub(crate) fn format_utc(seconds: u64) -> String {
    i64::try_from(seconds)
        .ok()
        .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok())
        .map(|instant| instant.to_string())
        .unwrap_or_else(|| seconds.to_string())
}

pub(crate) fn local_search_footer<M>(search: &crate::search::local::LocalSearch<M>) -> String {
    let case = if search.case_sensitive { " · Aa" } else { "" };
    let position = if search.editing {
        String::new()
    } else if search.matches.is_empty() {
        " · 0/0".to_string()
    } else {
        format!(
            " · {}/{}{}",
            search.current + 1,
            search.matches.len(),
            if search.truncated { "+" } else { "" }
        )
    };
    let navigation = if !search.editing && !search.matches.is_empty() {
        " · n/N match"
    } else {
        ""
    };
    format!(
        " SEARCH  /{}{}{}{} · Ctrl-U clear · Ctrl-I case · Esc cancel",
        search.query, position, case, navigation
    )
}

pub(crate) fn truncate(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if display_width(s) <= max {
        return s.to_string();
    }
    // Reserve one column for the ellipsis.
    let mut out = clip_columns(s, max - 1);
    out.push('…');
    out
}

/// The longest prefix of `s` that fits in `max` display columns, with no
/// ellipsis. Width-aware like [`truncate`]; a wide glyph that would straddle the
/// edge is dropped rather than split.
pub(crate) fn clip_columns(s: &str, max: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for ch in s.chars() {
        let cw = display_width(&ch.to_string());
        if used + cw > max {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out
}

/// A small centered toast box near the bottom (e.g. "✓ Copied"). Drawn last, so
/// it floats over everything; the loop clears it after ~1.4s.
fn draw_toast(f: &mut RenderTarget, area: Rect, text: &str, t: &Theme, geom: &FrameGeometry) {
    use ratatui::widgets::Borders;
    let w = display_width(text)
        .saturating_add(6)
        .min(usize::from(area.width)) as u16;
    let h = 3u16;
    if w < 6 || area.height < h + 3 {
        return;
    }
    let y = area.bottom().saturating_sub(h + 2); // just above the status line
    let mut rect = Rect::new(area.x + (area.width - w) / 2, y, w, h);
    if let Some(dock) = geom.client_shell_dock_rect {
        if f.overlay_owns_input() && !rect.intersection(dock).is_empty() {
            // One wire rectangle can't describe both a popup and a separate
            // toast without hiding the dock rows between them. Fit the toast
            // beside the dock instead, leaving the popup's coverage unchanged.
            let left = dock.x.saturating_sub(area.x);
            let right = area.right().saturating_sub(dock.right());
            let (start, available) = if left >= right {
                (area.x, left)
            } else {
                (dock.right(), right)
            };
            let width = w.min(available);
            if width < 6 {
                return;
            }
            rect = Rect::new(start + (available - width) / 2, y, width, h);
        }
        f.record_dock_occlusion(rect.intersection(dock));
        if !f.overlay_owns_input() {
            // The dock's resize seam can extend below its rows.
            let seam = geom
                .left_seam
                .filter(|seam| seam.x == dock.right().saturating_sub(1))
                .or(geom.right_seam);
            if let Some(seam) = seam {
                f.record_dock_occlusion(rect.intersection(seam));
            }
        }
    }
    f.cover_graphics(rect);
    f.render_widget(Clear, rect);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(t.accent).bg(t.surface0))
        .style(Style::new().bg(t.surface0));
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("✓ ", Style::new().fg(t.green)),
            Span::styled(
                if rect.width < w {
                    truncate(text, usize::from(inner.width.saturating_sub(2)))
                } else {
                    text.to_string()
                },
                Style::new().fg(t.text).bold(),
            ),
        ]))
        .alignment(Alignment::Center),
        inner,
    );
}

/// The lone-pane horizontal pad, suppressed for panes too narrow to spare it.
pub(super) fn lone_pad(width: u16) -> u16 {
    if width > 2 * LONE_PANE_HPAD + 2 {
        LONE_PANE_HPAD
    } else {
        0
    }
}

/// The terminal content area: inside the box when bordered (the title lives on
/// the top border row), otherwise optionally below the lone-pane header. The
/// horizontal pad keeps desktop content aligned with the tab bar.
fn pane_content(rect: Rect, bordered: bool, mobile: bool, lone_header: bool) -> Option<Rect> {
    if bordered {
        return pane_inner(rect, true);
    }
    if mobile {
        return (rect.width > 0 && rect.height > 0).then_some(rect);
    }
    let pad = lone_pad(rect.width);
    let header_height = u16::from(lone_header);
    let c = Rect::new(
        rect.x + pad,
        rect.y + header_height,
        rect.width.saturating_sub(2 * pad),
        rect.height.saturating_sub(header_height),
    );
    if c.width < 1 || c.height < 1 {
        return None;
    }
    Some(c)
}

/// Rect of the ✕ close button at the right of a pane's top-border title row.
fn pane_close_rect(area: Rect, bordered: bool) -> Option<Rect> {
    if !bordered || area.width < 9 {
        return None;
    }
    Some(Rect::new(area.x + area.width - 4, area.y, 3, 1))
}

/// The focused pane's ⤢ zoom button, sitting three cells left of the ✕. Shown
/// only when the pane is wide enough to hold both without eating the title. Must
/// stay in lockstep with the button layout in [`panes::draw_pane_titles`].
fn pane_zoom_rect(area: Rect, bordered: bool) -> Option<Rect> {
    if !bordered || area.width < 12 {
        return None;
    }
    Some(Rect::new(area.x + area.width - 7, area.y, 3, 1))
}

/// The ⤡ restore button in a *lone* pane's header (a zoomed split, docs/18),
/// right-aligned inside the padded header row. Must match the render in
/// [`panes::draw_one_pane`].
pub(super) fn lone_zoom_rect(area: Rect) -> Rect {
    let pad = lone_pad(area.width);
    Rect::new(area.x + area.width.saturating_sub(pad + 3), area.y, 3, 1)
}

fn pane_state(app: &App, id: PaneId) -> State {
    app.status
        .get(&id)
        .map(|s| s.state)
        .unwrap_or(State::Unknown)
}

/// Collapse `$HOME` to `~` and truncate from the left to fit `max` columns.
pub(crate) fn short_path(p: &Path, max: u16) -> String {
    let mut s = p.display().to_string();
    if let Some(home) = crate::platform::home_dir() {
        if let Some(rest) = s.strip_prefix(home.to_string_lossy().as_ref()) {
            s = format!("~{rest}");
        }
    }
    let max = max as usize;
    if display_width(&s) <= max {
        return s;
    }
    if max == 0 {
        return String::new();
    }
    if max == 1 {
        return "…".to_string();
    }

    use unicode_segmentation::UnicodeSegmentation;
    let mut used = 0;
    let mut tail_start = s.len();
    for grapheme in s.graphemes(true).rev() {
        let width = display_width(grapheme);
        if used + width > max - 1 {
            break;
        }
        used += width;
        tail_start -= grapheme.len();
    }

    while tail_start < s.len() {
        let grapheme = s[tail_start..]
            .graphemes(true)
            .next()
            .expect("tail starts at a grapheme boundary");
        if display_width(grapheme) > 0 {
            break;
        }
        tail_start += grapheme.len();
    }
    format!("…{}", &s[tail_start..])
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn small_window_drops_stale_query_clear_targets() {
        use crate::app::App;
        let _env = crate::persist::test_env("small-window-clear-targets");
        let mut app = App::new(80, 24, std::sync::mpsc::channel().0).unwrap();
        app.active_frame.workspace_clear_rect = Some(Rect::new(4, 4, 8, 1));
        app.active_frame.agent_clear_rect = Some(Rect::new(4, 5, 8, 1));
        app.active_frame.file_search_clear_rect = Some(Rect::new(4, 6, 8, 1));
        app.active_frame.file_filter_clear_rect = Some(Rect::new(4, 7, 8, 1));
        app.active_frame.diff_clear_rect = Some(Rect::new(4, 8, 8, 1));
        let area = Rect::new(0, 0, 20, 5);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut buffer, area), &mut app);
        assert!(
            app.active_frame.workspace_clear_rect.is_none()
                && app.active_frame.agent_clear_rect.is_none()
        );
        assert!(
            app.active_frame.file_search_clear_rect.is_none()
                && app.active_frame.file_filter_clear_rect.is_none()
        );
        assert!(app.active_frame.diff_clear_rect.is_none());
    }

    #[test]
    fn short_path_keeps_a_wide_paths_tail_within_its_column_budget() {
        let shortened = short_path(Path::new("界界/important-project"), 20);
        assert!(display_width(&shortened) <= 20);
        assert!(shortened.ends_with("important-project"));
    }

    #[test]
    fn short_path_keeps_joined_emoji_intact() {
        let family = "👨‍👩‍👧";
        let shortened = short_path(Path::new(&format!("/tmp/very-long-workspace/{family}")), 6);
        assert!(display_width(&shortened) <= 6);
        assert!(shortened.ends_with(family));
    }

    #[test]
    fn short_path_honors_zero_and_one_column_budgets() {
        let path = Path::new("long/path");
        assert_eq!(short_path(path, 0), "");
        assert_eq!(short_path(path, 1), "…");
    }
}

#[cfg(test)]
mod retained_render_tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::mpsc;

    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};

    #[test]
    fn drag_occludes_only_highlighted_cells_in_each_projection() {
        let _env = crate::persist::test_env("selection-graphics-occlusion");
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(150, 100, tx).unwrap();
        app.dispatch("pane.split", &serde_json::json!({"direction":"right"}))
            .unwrap();
        let selected = app.layout().focus;
        let (response, _rx) = mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            100,
            100,
            response,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        engine.lock().unwrap().advance("\x1b[76;6H界".as_bytes());
        app.panes.get_mut(&selected).unwrap().engine = engine;

        let render = |app: &mut App, width| {
            let area = Rect::new(0, 0, width, 100);
            let mut buf = Buffer::empty(area);
            let mut target = RenderTarget::new(&mut buf, area);
            let projection = render_projection(&mut target, app);
            (target.graphics_occlusion(), projection.pane_content)
        };
        let rects = render(&mut app, 150).1;
        let content = rects.iter().find(|(id, _)| *id == selected).unwrap().1;
        let at = (content.x + 2, content.y + 2);
        let mut selection = crate::app::Selection {
            pane: selected,
            content,
            anchor: at,
            cursor: at,
            retained: Some(crate::app::RetainedSelection {
                anchor: (2, 2),
                cursor: (2, 2),
            }),
            scrolled: false,
            dragging: true,
        };
        app.selection = Some(selection);
        assert!(
            !render(&mut app, 150).0.touches(content),
            "a click keeps images visible"
        );

        // Drag backwards over more rows than the occlusion region budget.
        selection.anchor = (content.x + 5, content.y + 75);
        selection.retained.as_mut().unwrap().anchor = (75, 5);
        app.selection = Some(selection);
        for width in [150, 100] {
            let (covered, panes) = render(&mut app, width);
            for (id, rect) in panes {
                if id != selected {
                    assert!(!covered.touches(rect));
                    continue;
                }
                if width == 100 {
                    assert_ne!(rect.x, content.x);
                }
                assert!(rect.height > 76);
                for row in 0..rect.height {
                    for col in 0..rect.width {
                        let expected = match row {
                            2 => col >= 2,
                            3..75 => true,
                            // The last glyph occupies columns 5 and 6.
                            75 => col <= 6,
                            _ => false,
                        };
                        assert_eq!(
                            covered.touches(Rect::new(rect.x + col, rect.y + row, 1, 1)),
                            expected,
                            "{width} columns, row {row}, col {col}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn copy_mode_occludes_only_its_highlight() {
        let _env = crate::persist::test_env("copy-mode-graphics-occlusion");
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        app.dispatch("pane.split", &serde_json::json!({"direction":"right"}))
            .unwrap();
        let selected = app.layout().focus;
        let (response, _rx) = mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            40,
            20,
            response,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes.get_mut(&selected).unwrap().engine = engine;
        let area = Rect::new(0, 0, 100, 30);
        let render = |app: &mut App| {
            let mut buf = Buffer::empty(area);
            let mut target = RenderTarget::new(&mut buf, area);
            let projection = render_projection(&mut target, app);
            (target.graphics_occlusion(), projection.pane_content)
        };
        let panes = render(&mut app).1;
        let content = panes.iter().find(|(id, _)| *id == selected).unwrap().1;
        app.copy_mode = Some(crate::app::CopyMode {
            pane: selected,
            anchor: (1, 0),
            cursor: (1, 4),
            saved_scroll: 0,
            pending_count: 0,
        });
        let (covered, panes) = render(&mut app);
        let cell = |col, row| Rect::new(content.x + col, content.y + row, 1, 1);
        assert!(
            covered.touches(cell(0, 1)),
            "the highlight hides what it covers"
        );
        assert!(covered.touches(cell(4, 1)), "the copy cursor stays visible");
        assert!(!covered.touches(cell(6, 1)));
        assert!(
            !covered.touches(cell(0, 3)),
            "rows outside the highlight keep images"
        );
        for (id, rect) in panes {
            if id != selected {
                assert!(!covered.touches(rect), "other panes keep their images");
            }
        }
    }

    #[test]
    fn an_image_the_terminal_cannot_draw_is_labeled_in_its_area() {
        let _env = crate::persist::test_env("undrawable-image-note");
        let (app_tx, _app_rx) = mpsc::channel();
        let mut app = App::new(100, 30, app_tx).expect("app starts");
        app.config.kitty_graphics = true;
        app.set_client_cell_pixels(10, 20);
        app.set_host_graphics_ready(false);
        let area = Rect::new(0, 0, 100, 30);
        let note = app.catalog.image_unsupported;
        let rows = |app: &mut App| {
            let mut buf = Buffer::empty(area);
            let mut target = RenderTarget::new(&mut buf, area);
            render_projection(&mut target, app);
            (0..area.height)
                .map(|y| {
                    (0..area.width)
                        .map(|x| buf[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
        };
        assert!(
            rows(&mut app).iter().all(|row| !row.contains(note)),
            "no image, no note"
        );
        // The pane's shell can print its banner at any time and move the text
        // off the image's row. Use a screen that shell does not write to.
        let (response, _response_rx) = mpsc::channel();
        let focus = app.layout().focus;
        let pane = app.panes.get_mut(&focus).expect("a pane");
        let (cols, lines) = pane.size();
        pane.engine = create_engine(
            VtEngineKind::Alacritty,
            cols,
            lines,
            response,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        pane.engine
            .lock()
            .unwrap()
            .advance(b"KEEP\x1b[1;11H\x1b_Ga=T,f=32,s=1,v=1,i=4,q=2,c=8,r=1,C=1;AAAAAA==\x1b\\");
        let labeled = rows(&mut app)
            .into_iter()
            .find(|row| row.contains("KEEP"))
            .expect("the text beside the image");
        assert!(labeled.contains(&note[..8]), "the image cells explain it");
        assert!(
            !labeled.contains(&note[8..]),
            "the note stays inside the image"
        );
        // The foreground can draw. A passive client that cannot still gets the note.
        app.set_host_graphics_ready(true);
        assert!(rows(&mut app).iter().all(|row| !row.contains(&note[..8])));
        app.set_render_display(false, 8, 16);
        assert!(rows(&mut app).iter().any(|row| row.contains(&note[..8])));
        app.clear_render_display();
        assert!(rows(&mut app).iter().all(|row| !row.contains(&note[..8])));
        app.set_host_graphics_ready(false);
        app.config.kitty_graphics = false;
        app.refresh_host_draw();
        assert!(rows(&mut app).iter().all(|row| !row.contains(&note[..8])));
    }

    #[test]
    fn a_row_patch_never_erases_an_undrawable_image_note() {
        let _env = crate::persist::test_env("undrawable-image-note-patch");
        let (app_tx, _app_rx) = mpsc::channel();
        let mut app = App::new(100, 30, app_tx).expect("app starts");
        app.config.kitty_graphics = true;
        app.set_client_cell_pixels(10, 20);
        app.set_host_graphics_ready(false);
        let focus = app.layout().focus;
        let engine = app.focused().expect("a pane").engine.clone();
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b_Ga=T,f=32,s=1,v=1,i=4,q=2,c=8,r=1,C=1;AAAAAA==\x1b\\");
        let area = Rect::new(0, 0, 100, 30);
        let mut retained = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut retained, area), &mut app);
        let content_rects = app.active_frame.pane_content_rects.clone();
        let patch = |app: &App, retained: &mut Buffer| {
            let snapshot = {
                let mut engine = engine.lock().unwrap();
                let initial = engine.damage_snapshot();
                assert!(engine.acknowledge_damage(initial.generation));
                engine.recycle_damage_snapshot(initial);
                engine.advance(b"\x1b[1;20Hmore");
                engine.damage_snapshot()
            };
            assert_eq!(snapshot.kind, crate::terminal::vt::DamageKind::Partial);
            let snapshots = HashMap::from([(focus, snapshot)]);
            let mut hyperlinks = app.active_frame.rendered_hyperlinks.clone();
            let patched = patch_terminal_damage(
                &mut RenderTarget::new(retained, area),
                app,
                &content_rects,
                &snapshots,
                &mut hyperlinks,
            );
            let snapshot = snapshots.into_values().next().unwrap();
            engine.lock().unwrap().recycle_damage_snapshot(snapshot);
            patched
        };
        assert!(
            patch(&app, &mut retained).is_err(),
            "the note's pane takes the full renderer"
        );
        app.set_host_graphics_ready(true);
        assert!(
            patch(&app, &mut retained).is_ok(),
            "a display that draws images keeps the cheap patch"
        );
    }

    #[test]
    fn successful_terminal_resize_invalidates_committed_search_coordinates() {
        let _env = crate::persist::test_env("pane-search-resize-invalidation");
        let (app_tx, _app_rx) = mpsc::channel();
        let mut app = App::new(100, 30, app_tx).expect("app starts");
        let focus = app.layout().focus;
        app.pane_search = Some(crate::app::PaneSearch {
            pane: focus,
            owner: crate::app::PaneSearchOwner::Scroll,
            local: crate::search::local::LocalSearch {
                query: "needle".into(),
                editing: false,
                case_sensitive: false,
                matches: vec![crate::app::PaneSearchMatch {
                    row: 0,
                    col: 12,
                    width: 6,
                }],
                current: 0,
                truncated: false,
            },
            saved_scroll: 0,
        });
        let area = Rect::new(0, 0, 54, 16);
        let mut buffer = Buffer::empty(area);
        let mut target = RenderTarget::new(&mut buffer, area);

        render_into(&mut target, &mut app);

        let search = &app.pane_search.as_ref().expect("search retained").local;
        assert!(search.editing, "resize makes old row coordinates unsafe");
        assert_eq!(search.query, "needle");
        assert!(search.matches.is_empty());
    }

    #[test]
    fn damaged_rows_match_a_forced_full_projection() {
        let _env = crate::persist::test_env("retained-render-equivalence");
        let (app_tx, _app_rx) = mpsc::channel();
        let mut app = App::new(100, 30, app_tx).expect("app starts");
        let focus = app.layout().focus;
        let (response_tx, _response_rx) = mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            100,
            30,
            response_tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes.get_mut(&focus).expect("focused pane").engine = engine.clone();

        {
            let mut engine = engine.lock().expect("engine lock");
            engine.advance("hello 界\r\nsecond line".as_bytes());
        }
        let area = Rect::new(0, 0, 100, 30);
        let mut retained = Buffer::empty(area);
        let mut initial_target = RenderTarget::new(&mut retained, area);
        render_into(&mut initial_target, &mut app);
        let content_rects = app.active_frame.pane_content_rects.clone();
        {
            let mut engine = engine.lock().expect("engine lock");
            let initial = engine.damage_snapshot();
            assert!(engine.acknowledge_damage(initial.generation));
            engine.recycle_damage_snapshot(initial);
            engine.advance(
                b"\r\x1b[2K\x1b]8;id=agent;file:///repo/server/task.mjs\x1b\\server/task.mjs\x1b]8;;\x1b\\",
            );
        }
        let snapshot = engine.lock().expect("engine lock").damage_snapshot();
        assert_eq!(snapshot.kind, crate::terminal::vt::DamageKind::Partial);
        let snapshots = HashMap::from([(focus, snapshot)]);
        let mut hyperlinks = app.active_frame.rendered_hyperlinks.clone();

        let partial_cursor = {
            let mut target = RenderTarget::new(&mut retained, area);
            patch_terminal_damage(
                &mut target,
                &app,
                &content_rects,
                &snapshots,
                &mut hyperlinks,
            )
            .expect("partial projection eligible");
            (target.cursor(), target.cursor_visible())
        };

        let mut forced = Buffer::empty(area);
        let full_cursor = {
            let mut target = RenderTarget::new(&mut forced, area);
            render_into(&mut target, &mut app);
            (target.cursor(), target.cursor_visible())
        };
        assert_eq!(retained, forced);
        assert_eq!(hyperlinks, app.active_frame.rendered_hyperlinks);
        assert_eq!(partial_cursor, full_cursor);
        let snapshot = snapshots.into_values().next().expect("damage snapshot");
        engine
            .lock()
            .expect("engine lock")
            .recycle_damage_snapshot(snapshot);
    }

    /// Projection-only evidence for docs/115. Ignored in the ordinary suite
    /// because wall-clock ratios are machine dependent; run in release mode.
    #[test]
    #[ignore]
    fn retained_projection_benchmark() {
        let _env = crate::persist::test_env("retained-render-benchmark");
        let (app_tx, _app_rx) = mpsc::channel();
        let mut app = App::new(160, 40, app_tx).expect("app starts");
        let focus = app.layout().focus;
        let (response_tx, _response_rx) = mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            160,
            40,
            response_tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes.get_mut(&focus).expect("focused pane").engine = engine.clone();
        let area = Rect::new(0, 0, 160, 40);
        let mut retained = Buffer::empty(area);
        let mut target = RenderTarget::new(&mut retained, area);
        render_into(&mut target, &mut app);
        let content_rects = app.active_frame.pane_content_rects.clone();
        let initial = engine.lock().expect("engine lock").damage_snapshot();
        assert!(engine
            .lock()
            .expect("engine lock")
            .acknowledge_damage(initial.generation));
        engine
            .lock()
            .expect("engine lock")
            .recycle_damage_snapshot(initial);

        const ITERATIONS: usize = 2_000;
        let mut hyperlinks = app.active_frame.rendered_hyperlinks.clone();
        let partial_started = std::time::Instant::now();
        for index in 0..ITERATIONS {
            engine
                .lock()
                .expect("engine lock")
                .advance(format!("\rrow {index:04}").as_bytes());
            let snapshot = engine.lock().expect("engine lock").damage_snapshot();
            let generation = snapshot.generation;
            let snapshots = HashMap::from([(focus, snapshot)]);
            let mut target = RenderTarget::new(&mut retained, area);
            patch_terminal_damage(
                &mut target,
                &app,
                &content_rects,
                &snapshots,
                &mut hyperlinks,
            )
            .unwrap();
            assert!(engine
                .lock()
                .expect("engine lock")
                .acknowledge_damage(generation));
            let snapshot = snapshots.into_values().next().expect("damage snapshot");
            engine
                .lock()
                .expect("engine lock")
                .recycle_damage_snapshot(snapshot);
            std::hint::black_box(target.cursor());
        }
        let partial = partial_started.elapsed();

        let mut forced = Buffer::empty(area);
        let full_started = std::time::Instant::now();
        for index in 0..ITERATIONS {
            engine
                .lock()
                .expect("engine lock")
                .advance(format!("\rfull {index:04}").as_bytes());
            forced.reset();
            let mut target = RenderTarget::new(&mut forced, area);
            render_into(&mut target, &mut app);
            std::hint::black_box(target.cursor());
        }
        let full = full_started.elapsed();
        eprintln!(
            "retained_projection iterations={ITERATIONS} partial_ns={} full_ns={} ratio={:.3}",
            partial.as_nanos(),
            full.as_nanos(),
            partial.as_secs_f64() / full.as_secs_f64()
        );
    }
}

#[cfg(test)]
mod bar_projection_tests {
    use super::*;

    #[test]
    fn passive_projection_is_read_only_and_isolates_active_frame_and_scrolls() {
        let _env = crate::persist::test_env("passive-projection-isolation");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(140, 44, tx).unwrap();
        app.config.layout.mobile_width = 80;
        app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents];
        app.sidebars.left.visible = true;
        app.sidebars.left.weights = Vec::new();
        app.dispatch("pane.split", &serde_json::json!({"direction":"right"}))
            .unwrap();
        app.open_switcher();
        app.help_scroll = 3;
        app.file_tree.scroll = 2;
        app.diff.scroll = 4;
        let desktop_area = Rect::new(0, 0, 140, 44);
        let mut desktop_buffer = Buffer::empty(desktop_area);
        render_into(
            &mut RenderTarget::new(&mut desktop_buffer, desktop_area),
            &mut app,
        );
        app.bar.overflow = Some(crate::bar::OverflowPopup {
            region: crate::bar::BarRegion::BottomRight,
            keys: vec!["module:hidden".into()],
            rect: Rect::new(70, 20, 24, 6),
        });
        render_into(
            &mut RenderTarget::new(&mut desktop_buffer, desktop_area),
            &mut app,
        );

        let focus = app.layout().focus;
        let pty_size = app.panes[&focus].size();
        let active_pane_rect = app.active_frame.pane_rect(focus).expect("focused pane");
        let active_content = app.active_frame.pane_content(focus).expect("pane content");
        let active_left_seam = app.active_frame.left_seam.expect("left seam");
        let active_divider = app.active_frame.dock_dividers[0];
        let active_bar_gen = app.active_frame.bar_generation;
        let active_overflow_rect = app.bar.overflow.as_ref().unwrap().rect;
        let scrolls_before = (
            app.workspaces_scroll,
            app.agents_scroll,
            app.switcher_scroll,
            app.help_scroll,
            app.file_tree.scroll,
            app.diff.scroll,
        );

        // Compile-time immutability: passive rendering takes `&App` only.
        let shared: &App = &app;
        let phone_area = Rect::new(0, 0, 64, 24);
        let mut phone_buffer = Buffer::empty(phone_area);
        let phone_proj = render_projection(
            &mut RenderTarget::new(&mut phone_buffer, phone_area),
            shared,
        );
        assert_eq!(
            phone_proj.left_seam, None,
            "mobile projection hides sidebar"
        );
        assert_ne!(phone_proj.pane_area, app.active_frame.pane_area);

        let wide_area = Rect::new(0, 0, 200, 60);
        let mut wide_buffer = Buffer::empty(wide_area);
        let wide_proj =
            render_projection(&mut RenderTarget::new(&mut wide_buffer, wide_area), shared);
        assert_ne!(wide_proj.pane_area, app.active_frame.pane_area);

        assert!(!app.active_frame.compact);
        assert!(app.active_frame.switcher_close_rect.is_none());
        assert_eq!(
            app.active_frame
                .pane_at(active_pane_rect.x, active_pane_rect.y),
            Some(focus)
        );
        assert_eq!(
            app.active_frame
                .pane_content_at(active_content.x, active_content.y),
            Some((focus, active_content))
        );
        assert_eq!(
            app.active_frame
                .sidebar_seam_at(active_left_seam.x, active_left_seam.y),
            Some(Side::Left)
        );
        assert_eq!(
            app.active_frame
                .dock_divider_at(active_left_seam.x, active_divider.2),
            Some((active_divider.0, active_divider.1))
        );
        assert_eq!(app.active_frame.bar_generation, active_bar_gen);
        assert_eq!(
            app.bar.overflow.as_ref().unwrap().rect,
            active_overflow_rect
        );
        assert_eq!(app.panes[&focus].size(), pty_size);
        assert_eq!(
            (
                app.workspaces_scroll,
                app.agents_scroll,
                app.switcher_scroll,
                app.help_scroll,
                app.file_tree.scroll,
                app.diff.scroll,
            ),
            scrolls_before
        );
    }
}

#[cfg(test)]
mod dock_projection_tests {
    use super::*;

    /// A secondary or differently sized client must not overwrite the active
    /// client's dock-divider hit targets. After projections at a much smaller
    /// and a much larger size, `begin_dock_resize` still grabs the recorded row.
    #[test]
    fn render_projection_preserves_active_dock_dividers() {
        let _env = crate::persist::test_env("dock-divider-projection");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents];
        app.sidebars.left.visible = true;
        app.sidebars.left.weights = Vec::new();

        let area = Rect::new(0, 0, 120, 40);
        let mut buffer = Buffer::empty(area);
        let mut target = RenderTarget::new(&mut buffer, area);
        render_into(&mut target, &mut app);

        let recorded = app.active_frame.dock_dividers.clone();
        assert!(
            !recorded.is_empty(),
            "two stacked docks publish a divider hit target"
        );
        let (side, _, dy) = recorded[0];
        let col = match side {
            Side::Left => {
                app.active_frame
                    .left_seam
                    .expect("left seam after render")
                    .x
            }
            Side::Right => {
                app.active_frame
                    .right_seam
                    .expect("right seam after render")
                    .x
            }
        };

        let small = Rect::new(0, 0, 40, 12);
        let mut small_buffer = Buffer::empty(small);
        let mut small_target = RenderTarget::new(&mut small_buffer, small);
        render_projection(&mut small_target, &app);
        assert_eq!(
            app.active_frame.dock_dividers, recorded,
            "a smaller projection cannot replace the active divider hits"
        );

        let large = Rect::new(0, 0, 200, 80);
        let mut large_buffer = Buffer::empty(large);
        let mut large_target = RenderTarget::new(&mut large_buffer, large);
        render_projection(&mut large_target, &app);
        assert_eq!(
            app.active_frame.dock_dividers, recorded,
            "a larger projection cannot replace the active divider hits"
        );

        assert!(
            app.begin_dock_resize(col, dy),
            "the recorded divider row is still a hit target after projection"
        );
    }

    #[test]
    fn early_returns_produce_empty_frame_geometry_and_projection() {
        let _env = crate::persist::test_env("early-projection-geometry");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents];
        app.sidebars.left.visible = true;
        app.server_mode = true;
        app.open_settings();

        let desktop = Rect::new(0, 0, 120, 40);
        let mut desktop_buffer = Buffer::empty(desktop);
        render_into(
            &mut RenderTarget::new(&mut desktop_buffer, desktop),
            &mut app,
        );
        let active_seam = app.active_frame.left_seam.expect("active left seam");
        let active_button = app
            .active_frame
            .named_session_button_rect
            .expect("active session button");
        assert!(!app.active_frame.dock_dividers.is_empty());

        let assert_empty_projection = |projection: ClientProjection| {
            assert!(projection.pane_content.is_empty());
            assert_eq!(projection.shell_dock, None);
            assert_eq!(projection.left_seam, None);
            assert_eq!(projection.right_seam, None);
            assert_eq!(projection.main_area, Rect::ZERO);
            assert_eq!(projection.pane_area, Rect::ZERO);
            assert_eq!(projection.shell_overlay, None);
            assert_eq!(projection.session_slot, None);
            assert_eq!(projection.session_button, None);
        };

        // Passive too-small viewport returns empty projection and leaves active_frame intact.
        let small = Rect::new(0, 0, 20, 5);
        let mut small_buffer = Buffer::empty(small);
        assert_empty_projection(render_projection(
            &mut RenderTarget::new(&mut small_buffer, small),
            &app,
        ));
        assert_eq!(app.active_frame.left_seam, Some(active_seam));
        assert_eq!(
            app.active_frame.named_session_button_rect,
            Some(active_button)
        );

        // Interactive too-small viewport replaces active_frame with a fresh empty FrameGeometry.
        render_into(&mut RenderTarget::new(&mut small_buffer, small), &mut app);
        assert!(app.active_frame.pane_rects.is_empty());
        assert!(app.active_frame.dock_dividers.is_empty());
        assert_eq!(app.active_frame.left_seam, None);
        assert_eq!(app.active_frame.main_area, Rect::ZERO);

        // Restore a populated frame, then clear workspaces: passive & interactive early returns
        // produce empty geometry without manual clearing lists.
        render_into(
            &mut RenderTarget::new(&mut desktop_buffer, desktop),
            &mut app,
        );
        assert!(app.active_frame.left_seam.is_some());
        app.workspaces.clear();
        let normal = Rect::new(0, 0, 80, 24);
        let mut normal_buffer = Buffer::empty(normal);
        assert_empty_projection(render_projection(
            &mut RenderTarget::new(&mut normal_buffer, normal),
            &app,
        ));
        assert!(app.active_frame.left_seam.is_some());

        render_into(&mut RenderTarget::new(&mut normal_buffer, normal), &mut app);
        assert!(app.active_frame.pane_rects.is_empty());
        assert!(app.active_frame.ws_rects.is_empty());
        assert_eq!(app.active_frame.left_seam, None);
        assert_eq!(app.active_frame.named_session_button_rect, None);
    }

    #[test]
    fn machine_capability_without_profiles_preserves_native_workspace_rendering() {
        let _env = crate::persist::test_env("machine-native-workspaces");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        // The pane's shell can print its banner between the two renders. Use a
        // screen that shell does not write to.
        let (response, _response_rx) = std::sync::mpsc::channel();
        let focus = app.layout().focus;
        let pane = app.panes.get_mut(&focus).expect("a pane");
        let (cols, lines) = pane.size();
        pane.engine = crate::terminal::vt::create_engine(
            crate::terminal::vt::VtEngineKind::Alacritty,
            cols,
            lines,
            response,
            4 * 1024 * 1024,
            crate::terminal::appearance::PaneAppearance::default(),
        );
        let area = Rect::new(0, 0, 120, 40);
        let mut before = Buffer::empty(area);
        render_projection(&mut RenderTarget::new(&mut before, area), &app);
        app.client_machine_capable = true;
        app.client_shell_owns_workspaces = false;
        let mut after = Buffer::empty(area);
        let projection = render_projection(&mut RenderTarget::new(&mut after, area), &app);
        assert_eq!(
            before, after,
            "machine capability must not redesign the ordinary workspace dock"
        );
        assert!(projection.shell_dock.is_some());
    }

    #[test]
    fn passive_projection_reports_session_button_without_moving_active_hit_target() {
        let _env = crate::persist::test_env("machine-session-button-projection");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(140, 40, tx).unwrap();
        app.server_mode = true;
        app.client_machine_capable = true;
        app.client_shell_owns_workspaces = true;

        let desktop = Rect::new(0, 0, 140, 40);
        let mut desktop_buffer = Buffer::empty(desktop);
        render_into(
            &mut RenderTarget::new(&mut desktop_buffer, desktop),
            &mut app,
        );
        let active = app
            .active_frame
            .named_session_button_rect
            .expect("active server publishes its named-session control");
        let active_slot = app
            .active_frame
            .named_session_slot_rect
            .expect("active server publishes the complete session slot");

        let secondary = Rect::new(0, 0, 100, 30);
        let mut secondary_buffer = Buffer::empty(secondary);
        let projection = render_projection(
            &mut RenderTarget::new(&mut secondary_buffer, secondary),
            &app,
        );

        assert!(
            projection.session_button.is_some(),
            "machine shell receives the owner-local named-session control"
        );
        assert!(
            projection.session_slot.is_some(),
            "machine shell receives the complete owner-local session slot"
        );
        assert_eq!(
            app.active_frame.named_session_button_rect,
            Some(active),
            "a passive machine projection cannot replace active-client input geometry"
        );
        assert_eq!(
            app.active_frame.named_session_slot_rect,
            Some(active_slot),
            "a passive machine projection cannot replace the active session slot"
        );
    }

    #[test]
    fn endpoint_projection_leaves_session_chrome_blank_and_inert() {
        let _env = crate::persist::test_env("machine-session-chrome-owner");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.server_mode = true;
        app.client_machine_capable = true;
        app.client_shell_owns_workspaces = true;
        app.client_shell_owns_session_chrome = true;

        let area = Rect::new(0, 0, 120, 40);
        let mut buffer = Buffer::empty(area);
        let projection = render_projection(&mut RenderTarget::new(&mut buffer, area), &app);

        let slot = projection
            .session_slot
            .expect("remote endpoint reserves the local session slot");
        assert_eq!(projection.session_button, None);
        assert!(
            (slot.x..slot.right()).all(|x| buffer[(x, slot.y)].symbol() == " "),
            "remote endpoint pixels must not leak a backing-session label into the slot"
        );
    }

    #[test]
    fn machine_rows_follow_the_workspace_dock_without_mutating_active_geometry() {
        let _env = crate::persist::test_env("machine-slot-projection");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.sidebars.left.visible = false;
        app.sidebars.right.visible = true;
        app.sidebars.right.docks = vec![DockKind::Workspaces];
        app.client_machine_capable = true;
        app.client_shell_owns_workspaces = true;
        let pane = app.layout().focus;
        let pty_size = app.panes[&pane].size();

        let area = Rect::new(0, 0, 120, 40);
        let mut buffer = Buffer::empty(area);
        let mut target = RenderTarget::new(&mut buffer, area);
        let projection = render_projection(&mut target, &app);
        let slot = projection
            .shell_dock
            .expect("machine-aware client owns the right Workspaces dock");
        let expected_height = area.height - 1 - SIDEBAR_CHROME_ROWS;
        assert_eq!(slot.y, area.y + SIDEBAR_CHROME_ROWS);
        assert_eq!(slot.height, expected_height);
        assert!(slot.x > area.width / 2);
        assert_eq!(app.panes[&pane].size(), pty_size);
        assert!(app.active_frame.client_shell_dock_rect.is_none());

        app.config.layout.workspace_paths = false;
        let mut compact = Buffer::empty(area);
        let mut target = RenderTarget::new(&mut compact, area);
        let projection = render_projection(&mut target, &app);
        assert_eq!(
            projection
                .shell_dock
                .expect("hidden paths retain the client-owned Workspaces dock")
                .height,
            expected_height
        );

        let mut remote = Buffer::empty(area);
        let mut target = RenderTarget::new(&mut remote, area);
        let projection = render_projection(&mut target, &app);
        let dock = projection
            .shell_dock
            .expect("projection keeps the complete client-owned dock");
        assert_eq!(dock.height, expected_height);
        assert_eq!(remote[(dock.x + 2, dock.y)].symbol(), " ");
        assert_eq!(app.panes[&pane].size(), pty_size);
    }

    #[test]
    fn machine_projection_reports_modal_bounds_semantically() {
        let _env = crate::persist::test_env("machine-overlay-projection");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.client_machine_capable = true;
        app.client_shell_owns_workspaces = true;
        app.open_settings();

        let area = Rect::new(0, 0, 120, 40);
        let mut buffer = Buffer::empty(area);
        let projection = render_projection(&mut RenderTarget::new(&mut buffer, area), &app);
        let overlay = projection
            .shell_overlay
            .expect("open settings publishes an overlay rectangle");
        assert!(overlay.width > 0 && overlay.height > 0);
        assert!(area.contains(overlay.as_position()));
        assert!(overlay.right() <= area.right());
        assert!(overlay.bottom() <= area.bottom());
    }

    #[test]
    fn session_delete_confirmation_publishes_drawn_overlay_bounds() {
        let _env = crate::persist::test_env("session-delete-overlay-projection");
        let area = Rect::new(0, 0, 120, 40);
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(area.width, area.height, tx).unwrap();
        app.client_machine_capable = true;
        app.client_shell_owns_workspaces = true;
        app.named_session_menu = Some(crate::app::session_menu::NamedSessionMenu {
            generation: 1,
            rows: vec![],
            cursor: 0,
            scroll: 0,
            loading: false,
            prompt: None,
            error: None,
            preparing: false,
        });
        app.session_delete_confirm = Some("review".into());
        let mut buffer = Buffer::empty(area);
        let mut target = RenderTarget::new(&mut buffer, area);
        let projection = render_projection(&mut target, &app);
        let dock = projection.shell_dock.unwrap();
        let modal = projection.shell_overlay.unwrap();
        assert!(modal.width > 0 && modal.height > 0);
        assert!(modal.right() > dock.x && modal.x < dock.right());
        assert!(target.overlay_dims_background());
        assert!(target.overlay_owns_input());
        assert_eq!(buffer[(modal.x, modal.y)].symbol(), "┌");
    }

    #[test]
    fn machine_picker_projects_only_its_native_modal_rectangle() {
        let _env = crate::persist::test_env("machine-picker-overlay-projection");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.client_machine_capable = true;
        app.client_shell_owns_workspaces = true;
        app.open_folder_picker();

        let area = Rect::new(0, 0, 120, 40);
        let mut buffer = Buffer::empty(area);
        let projection = render_projection(&mut RenderTarget::new(&mut buffer, area), &app);
        assert_eq!(
            projection.shell_overlay,
            Some(workspace_picker_modal_rect(area, false)),
            "the owner-local dock remains visible outside the picker"
        );
        assert_ne!(projection.shell_overlay, Some(area));
    }

    #[test]
    fn toast_outside_workspaces_does_not_enlarge_the_menu_overlay() {
        let _env = crate::persist::test_env("workspace-menu-toast");
        let area = Rect::new(0, 0, 160, 46);
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(area.width, area.height, tx).unwrap();
        app.client_machine_capable = true;
        app.client_shell_owns_workspaces = true;
        app.open_ws_menu(0, 2, 4);
        let mut buffer = Buffer::empty(area);
        let mut target = RenderTarget::new(&mut buffer, area);
        let menu_only = render_projection(&mut target, &app);
        let menu = menu_only.shell_overlay.unwrap();
        let dock = menu_only.shell_dock.unwrap();
        assert!(!menu.intersection(dock).is_empty());

        app.show_toast("Copied");
        let with_toast = render_projection(&mut target, &app);
        assert!(target.overlay_owns_input());
        assert_eq!(with_toast.shell_overlay, Some(menu));
        assert!(buffer.content.iter().any(|cell| cell.symbol() == "✓"));
    }

    #[test]
    fn long_toast_keeps_dock_rows_visible_below_a_workspace_menu() {
        let _env = crate::persist::test_env("workspace-menu-long-toast");
        let area = Rect::new(0, 0, 160, 46);
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(area.width, area.height, tx).unwrap();
        app.client_machine_capable = true;
        app.client_shell_owns_workspaces = true;
        let mut layout = app.sidebars.to_config();
        layout.left.docks = vec!["workspaces".into()];
        for right in [false, true] {
            if right {
                std::mem::swap(&mut layout.left, &mut layout.right);
            }
            app.sidebars = crate::app::Sidebars::from_config(&layout);
            app.open_ws_menu(0, if right { 137 } else { 2 }, 4);
            let mut buffer = Buffer::empty(area);
            let projection = render_projection(&mut RenderTarget::new(&mut buffer, area), &app);
            let menu = projection.shell_overlay.unwrap();
            let dock = projection.shell_dock.unwrap();
            assert!(!menu.intersection(dock).is_empty());
            assert!(menu.bottom() < 41 && dock.bottom() > 44);
            let toast_row = 42;
            let dock_row: Vec<_> = (dock.x..dock.right())
                .map(|x| buffer[(x, toast_row)].clone())
                .collect();

            app.show_toast(format!("Copied {}", "x".repeat(160)));
            buffer.reset();
            let mut target = RenderTarget::new(&mut buffer, area);
            let with_toast = render_projection(&mut target, &app);
            assert!(target.overlay_owns_input());
            assert_eq!(with_toast.shell_overlay, Some(menu));
            assert!((dock.x..dock.right())
                .map(|x| &buffer[(x, toast_row)])
                .eq(dock_row.iter()));
            let row: String = (area.x..area.right())
                .map(|x| buffer[(x, toast_row)].symbol())
                .collect();
            assert!(row.contains("✓ Copied") && row.contains('…'), "{row}");
            app.toast = None;
        }
    }

    #[test]
    fn global_overlays_preserve_uncovered_workspace_rows() {
        use crate::event::AppEvent;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let _env = crate::persist::test_env("global-overlay-projection");
        let (tx, _rx) = std::sync::mpsc::channel();
        let area = Rect::new(0, 0, 160, 46);
        let mut app = App::new(area.width, area.height, tx).unwrap();
        app.client_machine_capable = true;
        app.client_shell_owns_workspaces = true;
        let mut buffer = Buffer::empty(area);
        for (key, expected) in [
            ('/', Rect::new(30, 3, 100, 40)),
            ('?', Rect::new(32, 7, 96, 32)),
            ('M', Rect::new(50, 1, 60, 44)),
        ] {
            app.handle_event(AppEvent::Key(KeyEvent::new(
                KeyCode::Char(' '),
                KeyModifiers::CONTROL,
            )));
            app.handle_event(AppEvent::Key(KeyEvent::from(KeyCode::Char(key))));
            let mut target = RenderTarget::new(&mut buffer, area);
            let projection = render_projection(&mut target, &app);
            assert_eq!(projection.shell_overlay, Some(expected), "prefix+{key}");
            assert!(target.overlay_dims_background(), "prefix+{key}");
            let dock = projection
                .shell_dock
                .expect("desktop still reserves the dock");
            assert!(dock.right() <= expected.x, "dock lies outside prefix+{key}");
            assert_eq!(buffer[(expected.x, expected.y)].symbol(), "┌");
            app.handle_event(AppEvent::Key(KeyEvent::from(KeyCode::Esc)));
            let mut target = RenderTarget::new(&mut buffer, area);
            let closed = render_projection(&mut target, &app);
            assert_eq!(closed.shell_overlay, None, "closed prefix+{key}");
            assert!(!target.overlay_dims_background());
        }
    }

    #[test]
    fn search_projection_includes_file_menu_and_preserves_scope_hits() {
        let _env = crate::persist::test_env("search-menu-projection");
        let (tx, _rx) = std::sync::mpsc::channel();
        let area = Rect::new(0, 0, 160, 46);
        let mut app = App::new(area.width, area.height, tx).unwrap();
        app.open_search();
        app.open_file_path_menu(app.workspaces[0].cwd.join("Cargo.toml"), (138, 30));
        let mut buffer = Buffer::empty(area);
        let mut target = RenderTarget::new(&mut buffer, area);
        render_into(&mut target, &mut app);
        let scope_hits = app.active_frame.search_scope_rects.clone();
        let search_rect = Rect::new(30, 3, 100, 40);
        let menu = app
            .active_frame
            .menu_popup_rect(crate::app::PopupId::File)
            .unwrap();
        assert!(menu.right() > search_rect.right());
        assert_eq!(target.overlay(), Some(search_rect.union(menu)));

        let passive = Rect::new(0, 0, 100, 30);
        let mut buffer = Buffer::empty(passive);
        let projection = render_projection(&mut RenderTarget::new(&mut buffer, passive), &app);
        assert_ne!(projection.shell_overlay, Some(search_rect.union(menu)));
        assert_eq!(app.active_frame.search_scope_rects, scope_hits);
        assert_eq!(
            app.active_frame.menu_popup_rect(crate::app::PopupId::File),
            Some(menu)
        );
    }

    #[test]
    fn rename_and_board_forms_publish_their_drawn_bounds() {
        use crate::event::AppEvent;
        use ratatui::crossterm::event::{KeyCode, KeyEvent};

        let _env = crate::persist::test_env("rename-board-projection");
        let (tx, _rx) = std::sync::mpsc::channel();
        let area = Rect::new(0, 0, 160, 46);
        let mut app = App::new(area.width, area.height, tx).unwrap();
        app.client_machine_capable = true;
        app.client_shell_owns_workspaces = true;
        for (open, title) in [
            (App::open_orch_form as fn(&mut App), "New task"),
            (|app: &mut App| app.open_tab_rename(0), "Rename tab"),
            (
                |app: &mut App| app.open_pane_rename(app.layout().focus),
                "Rename pane",
            ),
        ] {
            open(&mut app);
            let mut buffer = Buffer::empty(area);
            let mut target = RenderTarget::new(&mut buffer, area);
            let projection = render_projection(&mut target, &app);
            assert!(target.overlay_dims_background());
            let dock = projection.shell_dock.unwrap();
            let modal = projection.shell_overlay.unwrap();
            assert!(dock.right() <= modal.x, "{title}: {modal:?}");
            assert_eq!(buffer[(modal.x, modal.y)].symbol(), "┌");
            assert_eq!(
                buffer[(modal.right() - 1, modal.bottom() - 1)].symbol(),
                "┘"
            );
            app.handle_event(AppEvent::Key(KeyEvent::from(KeyCode::Esc)));
            let mut target = RenderTarget::new(&mut buffer, area);
            let closed = render_projection(&mut target, &app);
            assert_eq!(closed.shell_overlay, None);
            assert!(!target.overlay_dims_background());
        }
    }

    #[test]
    fn remaining_native_overlays_publish_drawn_bounds() {
        use crate::app::{CmdInspect, FilePrompt, FilePromptKind, OrchStart, OrchStartStep};
        use crate::orch::TaskWorkerMode;
        use crate::ui::theme::State;

        let _env = crate::persist::test_env("native-overlay-bounds");
        let area = Rect::new(0, 0, 160, 46);
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(area.width, area.height, tx).unwrap();
        app.client_machine_capable = true;
        app.client_shell_owns_workspaces = true;
        let pane = app.layout().focus;
        let cwd = app.workspaces[0].cwd.clone();
        let check = |app: &mut App, name: &str| {
            let mut buffer = Buffer::empty(area);
            let projection = render_projection(&mut RenderTarget::new(&mut buffer, area), app);
            let dock = projection.shell_dock.unwrap();
            let modal = projection.shell_overlay.unwrap();
            assert!(dock.right() <= modal.x, "{name} hides the dock: {modal:?}");
            assert_eq!(buffer[(modal.x, modal.y)].symbol(), "┌", "{name}");
            assert_eq!(
                buffer[(modal.right() - 1, modal.bottom() - 1)].symbol(),
                "┘",
                "{name}"
            );
        };

        app.cmd_inspect = Some(CmdInspect {
            pane,
            cwd: cwd.clone(),
            procs: Vec::new(),
            scroll: 0,
        });
        check(&mut app, "command inspection");
        app.cmd_inspect = None;
        app.file_prompt = Some(FilePrompt {
            kind: FilePromptKind::NewFile,
            dir: cwd.clone(),
            target: None,
            buffer: String::new(),
            error: None,
        });
        check(&mut app, "file prompt");
        app.file_prompt = None;
        app.file_delete = Some(cwd.join("fixture.txt"));
        check(&mut app, "file deletion confirmation");
        app.file_delete = None;
        app.open_orch_board();
        let task = app
            .orch
            .add_task("projection fixture".into(), vec![], vec![], None)
            .unwrap();
        for step in [OrchStartStep::Mode, OrchStartStep::Agent] {
            app.orch_start = Some(OrchStart {
                task: task.id.clone(),
                cursor: 0,
                step,
                mode: TaskWorkerMode::Workspace,
                shared_workers: 0,
            });
            check(&mut app, "task start");
        }
        app.orch_start = None;
        app.orch_detail = Some(task.id);
        check(&mut app, "task detail");
        app.orch_detail = None;
        let status = app.status.get_mut(&pane).unwrap();
        status.agent = "claude".into();
        status.state = State::Blocked;
        app.open_mission_control(0);
        app.mission_rows = app.build_mission_rows();
        assert!(!app.mission_rows.is_empty());
        app.mission_detail = Some(0);
        check(&mut app, "Mission Control detail");
        app.mission_detail = None;
        app.mission_answer = Some("fixture".into());
        check(&mut app, "Mission Control answer");
        app.mission_answer = None;
        app.bar.overflow = Some(crate::bar::OverflowPopup {
            region: crate::bar::BarRegion::TopRight,
            keys: vec!["module:status".into()],
            rect: Rect::ZERO,
        });
        check(&mut app, "bar overflow");
    }

    #[test]
    fn workspace_dialogs_preserve_dock_rows_outside_their_bounds() {
        use crate::app::WsMenuItem;
        let _env = crate::persist::test_env("workspace-dialog-projection");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.client_machine_capable = true;
        app.client_shell_owns_workspaces = true;
        let area = Rect::new(0, 0, 120, 40);
        for action in [
            WsMenuItem::NewWorktree,
            WsMenuItem::OpenWorktree,
            WsMenuItem::DeleteWorktree,
            WsMenuItem::Rename,
        ] {
            app.open_ws_menu(0, 2, 4);
            app.ws_menu_action(action);
            let mut buffer = Buffer::empty(area);
            let projection = render_projection(&mut RenderTarget::new(&mut buffer, area), &app);
            let overlay = projection.shell_overlay.expect("dialog owns a rectangle");
            assert!(
                overlay.x > 0 && overlay.y > 0,
                "{action:?} covers the dock: {overlay:?}"
            );
            app.handle_event(crate::event::AppEvent::Key(
                ratatui::crossterm::event::KeyEvent::from(ratatui::crossterm::event::KeyCode::Esc),
            ));
        }
    }
}

#[cfg(test)]
mod pane_navigation_tests {
    use super::*;

    #[test]
    fn preview_highlights_candidate_without_moving_focus_or_cursor() {
        let _env = crate::persist::test_env("pane-navigation-render");
        let (tx, _) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        app.sidebars.left.visible = false;
        app.sidebars.right.visible = false;
        let left = app.layout().focus;
        app.run_cmd(crate::app::Cmd::SplitRight);
        let right = app.layout().focus;
        app.focus_location(0, 0, left);
        let area = Rect::new(0, 0, 100, 30);
        let mut initial = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut initial, area), &mut app);

        app.handle_event(crate::event::AppEvent::Key(app.prefix.key_event()));
        app.handle_event(crate::event::AppEvent::Key(
            ratatui::crossterm::event::KeyEvent::new(
                ratatui::crossterm::event::KeyCode::Right,
                ratatui::crossterm::event::KeyModifiers::NONE,
            ),
        ));
        let mut preview = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut preview, area), &mut app);
        let rect = |id| {
            app.active_frame
                .pane_rects
                .iter()
                .find(|(pane, _)| *pane == id)
                .unwrap()
                .1
        };
        let left_rect = rect(left);
        let right_rect = rect(right);
        assert_ne!(
            preview[(left_rect.x, left_rect.y)].fg,
            preview[(right_rect.x, right_rect.y)].fg,
            "the candidate border is distinct from the still-active pane"
        );
        assert_eq!(app.layout().focus, left);
        assert_eq!(app.active_frame.last_cursor, None);
    }

    #[test]
    fn commander_preview_highlights_strip_without_focusing_input() {
        let _env = crate::persist::test_env("commander-navigation-render");
        let (tx, _) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        app.sidebars.left.visible = false;
        app.sidebars.right.visible = false;
        app.open_commander();
        app.commander.as_mut().unwrap().focused = false;
        let area = Rect::new(0, 0, 100, 30);
        let mut initial = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut initial, area), &mut app);
        let strip = app.active_frame.commander_area.unwrap();

        app.handle_event(crate::event::AppEvent::Key(app.prefix.key_event()));
        app.handle_event(crate::event::AppEvent::Key(
            ratatui::crossterm::event::KeyEvent::new(
                ratatui::crossterm::event::KeyCode::Down,
                ratatui::crossterm::event::KeyModifiers::NONE,
            ),
        ));
        let mut preview = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut preview, area), &mut app);
        assert_eq!(
            app.pane_navigation.unwrap().candidate,
            PaneNavigationTarget::Commander
        );
        assert_ne!(
            initial[(strip.x, strip.y + 1)].fg,
            preview[(strip.x, strip.y + 1)].fg,
            "the strip border highlights before Commander receives focus"
        );
        assert!(!app.commander.as_ref().unwrap().focused);
        assert_eq!(app.active_frame.last_cursor, None);
    }
}

#[cfg(test)]
mod commander_tests {
    use super::*;

    #[test]
    fn commander_editor_keeps_suffix_visible_after_mid_draft_caret() {
        let theme = Theme::quattro_rally();
        for (draft, cursor, width, expected) in [
            ("abcdef", 2, 4, ["› abcd", "  ef"]),
            ("ab\ncd", 1, 4, ["› ab", "  cd"]),
        ] {
            let (lines, caret_row, caret_column) =
                commander_editor_lines(draft, cursor, None, width, 2, &theme);
            let visible = lines
                .iter()
                .map(|line| {
                    line.spans
                        .iter()
                        .map(|span| span.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>();
            assert_eq!(visible, expected, "draft: {draft:?}");
            assert_eq!((caret_row, caret_column), (0, cursor));
        }
    }

    #[test]
    fn composer_gets_own_bottom_strip_and_is_private_to_active_view() {
        let _env = crate::persist::test_env("commander-projection");
        let (tx, _) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        let pane = app.layout().focus;
        let area = Rect::new(0, 0, 100, 30);
        let mut initial = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut initial, area), &mut app);
        let size = app.panes[&pane].size();
        let content = app.active_frame.pane_content_rects.clone();

        app.open_commander();
        let commander = app.commander.as_mut().unwrap();
        commander.draft = "private prompt".into();
        commander.cursor = commander.draft.len();
        let mut active = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut active, area), &mut app);
        let row = app.active_frame.pane_area.bottom() + 1;
        let active_line: String = (0..area.width).map(|x| active[(x, row)].symbol()).collect();
        assert!(active_line.contains("private prompt"));
        assert!(app.panes[&pane].size().1 < size.1);
        assert!(
            app.active_frame.pane_content_rects[0].1.bottom()
                <= app.active_frame.pane_area.bottom()
        );
        assert_ne!(app.active_frame.pane_content_rects, content);
        let strip = app
            .active_frame
            .commander_area
            .expect("interactive strip hitbox");
        assert_eq!(strip.height, 5);
        assert!(app
            .active_frame
            .last_cursor
            .is_some_and(|(_, y)| y >= strip.y));

        app.commander.as_mut().unwrap().focused = false;
        let mut unfocused = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut unfocused, area), &mut app);
        assert!(app
            .active_frame
            .last_cursor
            .is_none_or(|(_, y)| y < strip.y));

        let mut passive = Buffer::empty(area);
        render_projection(&mut RenderTarget::new(&mut passive, area), &app);
        let passive_line: String = (0..area.width)
            .map(|x| passive[(x, row)].symbol())
            .collect();
        assert!(!passive_line.contains("private prompt"));
        assert!(app.commander.is_some());

        app.commander.as_mut().unwrap().focused = true;
        app.help_open = true;
        let mut help = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut help, area), &mut app);
        let help_line: String = (0..area.width).map(|x| help[(x, row)].symbol()).collect();
        assert!(!help_line.contains("private prompt"));
        assert!(app.active_frame.last_cursor.is_none());
    }

    #[test]
    fn commander_shared_seam_drag_resizes_without_covering_the_terminal() {
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let _env = crate::persist::test_env("commander-drag-height");
        let (tx, _) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        app.open_commander();
        let area = Rect::new(0, 0, 100, 30);
        let mut initial = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut initial, area), &mut app);
        let strip = app.active_frame.commander_area.unwrap();
        let pane_height = app.active_frame.pane_area.height;
        let mouse = |kind, row| {
            crate::event::AppEvent::Mouse(MouseEvent {
                kind,
                column: strip.x + 2,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        app.handle_event(mouse(MouseEventKind::Down(MouseButton::Left), strip.y - 1));
        assert!(app.commander_resize);
        app.handle_event(mouse(MouseEventKind::Drag(MouseButton::Left), strip.y - 3));
        let mut grown = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut grown, area), &mut app);
        assert_eq!(
            app.active_frame.commander_area.unwrap().height,
            strip.height + 3
        );
        assert_eq!(app.active_frame.pane_area.height, pane_height - 3);
        app.handle_event(mouse(MouseEventKind::Drag(MouseButton::Left), 0));
        let mut clamped = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut clamped, area), &mut app);
        assert!(app.active_frame.pane_area.height >= crate::layout::MIN_PANE);
        app.handle_event(mouse(MouseEventKind::Up(MouseButton::Left), 0));
        assert!(!app.commander_resize);

        let grown_strip = app.active_frame.commander_area.unwrap();
        app.handle_event(mouse(
            MouseEventKind::Down(MouseButton::Left),
            grown_strip.y,
        ));
        assert!(app.commander_resize, "Commander border is also draggable");
        app.handle_event(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            grown_strip.bottom() - 1,
        ));
        let mut shrunk = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut shrunk, area), &mut app);
        assert_eq!(
            app.active_frame.commander_area.unwrap().height,
            crate::app::COMMANDER_DEFAULT_HEIGHT,
            "dragging cannot shrink the composer below its default height"
        );
        app.handle_event(mouse(MouseEventKind::Up(MouseButton::Left), 0));

        let bottom = app.active_frame.commander_area.unwrap().bottom();
        app.handle_event(mouse(MouseEventKind::Down(MouseButton::Left), bottom - 1));
        assert!(
            !app.commander_resize,
            "only the shared seam starts a resize"
        );
        let resized_height = app.active_frame.commander_area.unwrap().height;
        app.open_commander();
        app.open_commander();
        let mut reopened = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut reopened, area), &mut app);
        assert_eq!(
            app.active_frame.commander_area.unwrap().height,
            resized_height
        );
    }

    #[test]
    fn commander_multiline_caret_and_text_share_the_visible_editor_rows() {
        let _env = crate::persist::test_env("commander-multiline-render");
        let (tx, _) = std::sync::mpsc::channel();
        let mut app = App::new(50, 20, tx).unwrap();
        app.open_commander();
        let commander = app.commander.as_mut().unwrap();
        commander.draft = "@p1 first line\nsecond line".into();
        commander.cursor = commander.draft.len();
        let area = Rect::new(0, 0, 50, 20);
        let mut buffer = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut buffer, area), &mut app);
        let strip = app.active_frame.commander_area.unwrap();
        let first: String = (0..area.width)
            .map(|x| buffer[(x, strip.y + 1)].symbol())
            .collect();
        let second: String = (0..area.width)
            .map(|x| buffer[(x, strip.y + 2)].symbol())
            .collect();
        assert!(first.contains("first line"));
        assert!(second.contains("second line"));
        assert_eq!(app.active_frame.last_cursor.unwrap().1, strip.y + 2);

        let commander = app.commander.as_mut().unwrap();
        commander.draft = format!("@p1 {}", "x".repeat(120));
        commander.cursor = commander.draft.len();
        let mut wrapped = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut wrapped, area), &mut app);
        let final_row: String = (0..area.width)
            .map(|x| wrapped[(x, strip.y + 2)].symbol())
            .collect();
        assert!(final_row.contains("xxx"));
        assert_eq!(app.active_frame.last_cursor.unwrap().1, strip.y + 2);
    }

    #[test]
    fn commander_slash_picker_previews_actions_and_filters_prefixes() {
        let _env = crate::persist::test_env("commander-slash-picker-render");
        let (tx, _) = std::sync::mpsc::channel();
        let mut app = App::new(100, 32, tx).unwrap();
        app.open_commander();
        let area = Rect::new(0, 0, 100, 32);
        let commander = app.commander.as_mut().unwrap();
        commander.draft = "/".into();
        commander.cursor = 1;
        let mut buffer = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut buffer, area), &mut app);
        let strip = app.active_frame.commander_area.unwrap();
        let (bounds, _) = crate::commander::slash_popup_layout(
            strip,
            app.active_frame.pane_area.y,
            crate::commander::SLASH_ACTIONS.len(),
        )
        .unwrap();
        assert_eq!(bounds.x, strip.x);
        assert_eq!(bounds.width, strip.width);
        assert_eq!(buffer[(bounds.x, bounds.y)].symbol(), "┌");
        assert_eq!(buffer[(bounds.right() - 1, bounds.y)].symbol(), "┐");
        let popup: String = (app.active_frame.pane_area.y..strip.y)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .map(|position| buffer[position].symbol())
            .collect();
        for action in ["/focus", "/split", "/automation", "/files"] {
            assert!(popup.contains(action), "missing {action} from slash picker");
        }
        assert!(popup.contains("Focus an exact location"));

        let commander = app.commander.as_mut().unwrap();
        commander.draft = "/au".into();
        commander.cursor = 3;
        let mut filtered = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut filtered, area), &mut app);
        let popup: String = (app.active_frame.pane_area.y..strip.y)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .map(|position| filtered[position].symbol())
            .collect();
        assert!(popup.contains("/automation"));
        assert!(!popup.contains("/focus"));

        app.commander.as_mut().unwrap().focused = false;
        let mut unfocused = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut unfocused, area), &mut app);
        let popup: String = (app.active_frame.pane_area.y..strip.y)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .map(|position| unfocused[position].symbol())
            .collect();
        assert!(!popup.contains("/automation"));
    }

    #[test]
    fn commander_slash_picker_scrolls_the_selected_row_into_a_short_viewport() {
        let _env = crate::persist::test_env("commander-slash-picker-scroll-render");
        let (tx, _) = std::sync::mpsc::channel();
        let mut app = App::new(80, 20, tx).unwrap();
        app.open_commander();
        let theme = app.theme.clone();
        let commander = app.commander.as_mut().unwrap();
        commander.draft = "/".into();
        commander.cursor = 1;
        commander.slash_selection = Some(8);
        let area = Rect::new(0, 0, 80, 20);
        let strip = Rect::new(2, 15, 76, 4);
        let (popup, visible) = crate::commander::slash_popup_layout(strip, 10, 9).unwrap();
        assert_eq!(visible, 2);
        let mut buffer = Buffer::empty(area);
        draw_commander_slash_preview(
            &mut RenderTarget::new(&mut buffer, area),
            strip,
            10,
            commander,
            &crate::i18n::EN,
            &theme,
        );
        let shown: String = (popup.y..popup.bottom())
            .flat_map(|y| (popup.x..popup.right()).map(move |x| (x, y)))
            .map(|position| buffer[position].symbol())
            .collect();
        assert!(shown.contains("/files"));
        assert!(shown.contains("/diff"));
        assert!(!shown.contains("/focus"));
        assert!(shown.contains("↑"));
        assert!(shown.contains("9/9"));
    }

    #[test]
    fn commander_clipboard_images_render_as_markers_without_changing_delivery_text() {
        let _env = crate::persist::test_env("commander-image-marker");
        let (tx, _) = std::sync::mpsc::channel();
        let mut app = App::new(100, 24, tx).unwrap();
        app.open_commander();
        let png = crate::clipboard_image::encode_rgba_png(1, 1, |_, _| [1, 2, 3, 255])
            .expect("valid png");
        let first = crate::clipboard_image::stage_png(&png).expect("first image");
        let second = crate::clipboard_image::stage_png(&png).expect("second image");
        assert!(app.handle_event(crate::event::AppEvent::PasteImage(first.clone())));
        assert!(app.commander_paste(" then "));
        assert!(app.handle_event(crate::event::AppEvent::PasteImage(second.clone())));
        let commander = app.commander.as_ref().unwrap();
        assert!(commander
            .draft
            .contains(&first.to_string_lossy().to_string()));
        assert!(commander
            .draft
            .contains(&second.to_string_lossy().to_string()));
        let (shown, cursor, _) = commander_display_draft(
            &commander.draft,
            commander.cursor,
            None,
            &commander.staged_images,
        );
        assert!(shown.contains("[Image #1] then [Image #2]"));
        assert!(!shown.contains("luvus-image-"));
        assert_eq!(cursor, shown.len());

        let area = Rect::new(0, 0, 100, 24);
        let mut buffer = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut buffer, area), &mut app);
        let strip = app.active_frame.commander_area.unwrap();
        let editor: String = (strip.y + 1..strip.bottom() - 1)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .map(|position| buffer[position].symbol())
            .collect();
        assert!(editor.contains("[Image #1] then [Image #2]"));
        assert!(!editor.contains("luvus-image-"));
        assert!(app
            .active_frame
            .last_cursor
            .is_some_and(|(_, y)| y > strip.y && y < strip.bottom()));
    }

    #[test]
    fn commander_image_marker_maps_selection_to_the_visible_token() {
        let path = PathBuf::from("/private/clipboard-images/luvus-image-test.png");
        let path_text = path.to_string_lossy();
        let draft = format!("before {path_text} after");
        let start = draft.find(path_text.as_ref()).unwrap();
        let end = start + path_text.len();
        let (shown, cursor, selection) =
            commander_display_draft(&draft, end, Some(start + 1..end - 1), &[path]);
        assert_eq!(shown, "before [Image #1] after");
        assert_eq!(cursor, "before [Image #1]".len());
        assert_eq!(selection.unwrap(), "before ".len()..cursor);
    }

    #[test]
    fn commander_read_preview_uses_extra_rows_without_covering_the_editor_or_footer() {
        let _env = crate::persist::test_env("commander-read-preview");
        let (tx, _) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.open_commander();
        app.commander_height = 12;
        let commander = app.commander.as_mut().unwrap();
        commander.draft = "/read @p1".into();
        commander.cursor = commander.draft.len();
        commander.read_output = Some(vec!["first output".into(), "latest output".into()]);
        commander.receipt = Some("p1 · 2 lines · PgUp/PgDn".into());

        let area = Rect::new(0, 0, 80, 24);
        let mut buffer = Buffer::empty(area);
        render_into(&mut RenderTarget::new(&mut buffer, area), &mut app);
        let strip = app.active_frame.commander_area.unwrap();
        let row = |y| -> String { (0..area.width).map(|x| buffer[(x, y)].symbol()).collect() };
        assert!(row(strip.y + 1).contains("/read @p1"));
        assert!(row(strip.y + 2).contains("first output"));
        assert!(row(strip.y + 3).contains("latest output"));
        assert!(row(strip.bottom() - 2).contains("PgUp/PgDn"));
    }
}
