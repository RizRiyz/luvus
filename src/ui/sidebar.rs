//! The sidebar: brand/Menu chrome plus a stack of **docks** (docs/29). The
//! built-in docks are WORKSPACES and AGENTS; `draw_sidebar` is a thin container
//! that lays out its dock list and dispatches to each dock's draw fn. With the
//! default list `[Workspaces, Agents]` the output is identical to the original
//! single-purpose left sidebar.

use super::*;
use crate::app::{AgentDockTarget, SidebarListFocus};

fn attention(s: State) -> u8 {
    match s {
        State::Blocked => 4,
        State::Done => 3,
        State::Working => 2,
        State::Idle => 1,
        State::Unknown => 0,
    }
}

/// Most urgent pane state across a whole workspace.
pub(crate) fn rollup(app: &App, ws_index: usize) -> State {
    let mut best = State::Idle;
    if let Some(ws) = app.workspaces.get(ws_index) {
        for tab in &ws.tabs {
            for id in tab.layout.leaves() {
                let s = pane_state(app, id);
                if attention(s) > attention(best) {
                    best = s;
                }
            }
        }
    }
    best
}

// ── sidebar ───────────────────────────────────────────────────────────────

/// Workspace, live-agent, scheduled-automation, resumable-session, and new-workspace hits.
pub(super) type SidebarHits = (
    Vec<(usize, Rect)>,
    Vec<(PaneId, Rect)>,
    Vec<(String, Rect)>,
    Vec<(usize, Rect)>,
    Option<Rect>,
);

/// Clickable geometry a single dock reports back to the container.
type WorkspaceHits = (Vec<(usize, Rect)>, Option<Rect>);
type AgentHits = (Vec<(PaneId, Rect)>, Vec<(String, Rect)>, Vec<(usize, Rect)>);

/// Rows of sidebar chrome above the dock stack: the session/menu row plus one
/// blank separator row. Dock layout and divider-drag measurement share this
/// offset on both sides so titles never touch the top chrome.
pub(crate) const SIDEBAR_CHROME_ROWS: u16 = 2;

/// Rows every dock spends on its title. Content follows immediately below it;
/// the blank separator belongs above the dock stack, not inside each dock.
pub(crate) const DOCK_HEADER_ROWS: u16 = 1;

/// Rows an expanded list item occupies: two content rows, drawn back-to-back.
const EXPANDED_ROW_STRIDE: u16 = 2;

fn dock_row_stride(paths_visible: bool) -> u16 {
    if paths_visible {
        EXPANDED_ROW_STRIDE
    } else {
        1
    }
}

/// How many items fit in a list `rows` tall at its current row height.
fn list_capacity(rows: u16, row_stride: u16) -> usize {
    (rows / row_stride) as usize
}

/// Which runtime query the dock line and its clear button refer to.
fn visible_dock_query<'a>(
    search: &'a crate::search::DockTextQuery,
    filter: &'a crate::search::DockTextQuery,
) -> Option<(bool, &'a crate::search::DockTextQuery)> {
    if search.editing() || (search.active() && !filter.editing()) {
        return Some((true, search));
    }
    if filter.editing() || filter.active() {
        return Some((false, filter));
    }
    None
}

/// A query label plus a clear control, clipped to the dock. Returns the clear hit
/// only when the whole word fits.
pub(crate) fn draw_dock_query(
    f: &mut RenderTarget,
    area: Rect,
    y: u16,
    label: &str,
    clear: &str,
    t: &Theme,
) -> Option<Rect> {
    if y >= area.bottom() || area.width < 4 {
        return None;
    }
    let clear_label = format!(" {clear} ");
    let clear_width = crate::ui::display_width(&clear_label) as u16;
    let clear_fits = area.width > clear_width.saturating_add(6);
    let reserved = if clear_fits {
        clear_width.saturating_add(1)
    } else {
        1
    };
    let query_width = usize::from(area.width.saturating_sub(2 + reserved));
    let clipped = crate::ui::truncate(label, query_width);
    f.render_widget(
        Paragraph::new(Span::styled(clipped, Style::new().fg(t.accent))),
        Rect::new(area.x, y, area.width, 1),
    );
    if !clear_fits {
        return None;
    }
    let rect = Rect::new(
        area.right().saturating_sub(clear_width + 1),
        y,
        clear_width,
        1,
    );
    f.render_widget(
        Paragraph::new(Span::styled(
            clear_label,
            Style::new().fg(t.crust).bg(t.surface1),
        )),
        rect,
    );
    Some(rect)
}

/// A scrollbar on the sidebar's right edge, shown only when the list overflows
/// its area. Thin block glyphs keep the indicator lighter than a full-cell
/// background strip while remaining terminal-native: a faint one-eighth-cell
/// track carries a brighter thumb of the same narrow width, sized to the
/// visible fraction.
fn draw_scrollbar(
    f: &mut RenderTarget,
    track: Rect,
    total: usize,
    cap: usize,
    scroll: usize,
    t: &Theme,
) {
    super::workspace_row::scrollbar(
        f.buffer_mut(),
        track,
        total,
        cap,
        scroll,
        t.overlay1,
        t.surface1,
    );
}

/// Split a sidebar `body` rect into `n` stacked dock slots with a one-row
/// divider between each. Reduces to the legacy 50/50 split for two docks (the
/// divider is taken from the remainder, so `slot0 = body.height / n`).
/// Returns `(slots, divider_rows)`.
fn dock_slots(body: Rect, weights: &[u16]) -> (Vec<Rect>, Vec<u16>) {
    let n = weights.len();
    let mut slots = Vec::with_capacity(n);
    let mut dividers = Vec::new();
    if n == 0 {
        return (slots, dividers);
    }
    let bottom = body.bottom();
    let mut y = body.y;
    // Equal weights keep the legacy even split (`remaining / docks_left`), so a
    // sidebar that has never been dragged lays out to the cell it always did.
    // Unequal weights — including rendered heights stored after a drag — are
    // proportioned against the *content* rows still unallocated (remaining
    // minus the divider rows still to be drawn). That is the pool those
    // heights already sum to, so a second layout produces the same geometry
    // instead of stealing a row from an untouched dock to pay for a divider.
    let equal = weights.iter().all(|w| *w == weights[0]);
    for i in 0..n {
        let remaining = bottom.saturating_sub(y);
        let weight_left: u32 = weights[i..].iter().map(|w| u32::from(*w)).sum();
        let docks_left = (n - i) as u16;
        let pool = if equal {
            remaining
        } else {
            remaining.saturating_sub(docks_left.saturating_sub(1))
        };
        let share = (u32::from(pool) * u32::from(weights[i]))
            .checked_div(weight_left)
            .unwrap_or(0) as u16;
        // The drag keeps both sides of a divider at the floor, but weights are
        // relative and the body is not: a lopsided pair, or the same pair after
        // the terminal shrinks, can round a share down to nothing and hide a
        // dock. Hold the floor here too, while reserving what the docks below
        // still need (their own floor plus a divider row each) so honouring it
        // cannot starve them. On a body too small for every floor the
        // reservation shrinks the ceiling below the floor, and the `min` keeps
        // the clamp well-formed while the layout degrades evenly.
        let reserved = docks_left.saturating_sub(1) * (crate::app::MIN_DOCK_HEIGHT + 1);
        let ceiling = remaining.saturating_sub(reserved);
        let h = share.clamp(crate::app::MIN_DOCK_HEIGHT.min(ceiling), ceiling);
        slots.push(Rect::new(body.x, y, body.width, h));
        y += h;
        if i + 1 < n {
            dividers.push(y);
            y += 1;
        }
    }
    (slots, dividers)
}

/// A one-row horizontal rule between two stacked docks.
///
/// Drawn in `border`, the same colour a pane frame uses, so every rule in the
/// chrome belongs to one family and a theme that tints its borders (quattro-rally
/// gold, matrix green) tints this too.
fn draw_dock_divider(f: &mut RenderTarget, area: Rect, y: u16, t: &Theme) {
    let buf = f.buffer_mut();
    for x in (area.x + 1)..area.right().saturating_sub(1) {
        buf[(x, y)]
            .set_symbol("─")
            .set_style(Style::new().fg(t.border).bg(t.base));
    }
}

pub(super) fn draw_sidebar(
    f: &mut RenderTarget,
    side: Side,
    area: Rect,
    app: &App,
    geom: &mut FrameGeometry,
    feedback: &mut ViewportFeedback,
    t: &Theme,
) -> SidebarHits {
    f.render_widget(Block::new().style(Style::new().bg(t.base)), area);
    {
        // Edge separator (standard vertical rule): the left sidebar carries it on
        // its right edge, the right sidebar on its left edge. It doubles as the
        // draggable resize seam (docs/29) and brightens while hovered or dragged.
        let sep_x = match side {
            Side::Left => area.right().saturating_sub(1),
            Side::Right => area.x,
        };
        // Hovered or dragging, the seam lights up in `border_focus` — the same
        // colour a focused pane frame uses, since it is the same kind of handle.
        // At rest it stays `surface0`, which most palettes put *below* the sidebar
        // background so the edge reads as a groove rather than a drawn line.
        let seam_active = app.hover_sidebar == Some(side) || app.sidebar_resize == Some(side);
        let sep_fg = if seam_active {
            t.border_focus
        } else {
            t.surface0
        };
        let buf = f.buffer_mut();
        for y in area.top()..area.bottom() {
            buf[(sep_x, y)]
                .set_symbol("│")
                .set_style(Style::new().fg(sep_fg).bg(t.base));
        }
    }

    // Chrome (brand + Menu on the left; a lone collapse chevron on the right),
    // then the dock body below it.
    match side {
        Side::Left => draw_left_chrome(f, area, app, geom, t),
        Side::Right => draw_right_chrome(f, area, app, geom, t),
    }

    // The dock stack fills the sidebar below the chrome (a single top row + one
    // blank separator row). The body is inset by one column on the separator side
    // so a dock never paints over the edge rule; the dock draw fns stay
    // side-agnostic.
    let body_top = area.y.saturating_add(SIDEBAR_CHROME_ROWS);
    let (body_x, body_w) = match side {
        Side::Left => (area.x, area.width),
        Side::Right => (area.x + 1, area.width.saturating_sub(1)),
    };
    let body = Rect::new(
        body_x,
        body_top,
        body_w,
        area.bottom().saturating_sub(body_top),
    );
    let docks = app.sidebars.get(side).docks.clone();
    let (slots, dividers) = dock_slots(body, &app.sidebars.get(side).dock_weights());
    // Publish the rules so a press can grab one. Recomputed every frame, so a
    // sidebar that stops being drawn leaves no stale drag target behind.
    geom.dock_dividers.retain(|(s, _, _)| *s != side);
    for (i, &dy) in dividers.iter().enumerate() {
        draw_dock_divider(f, body, dy, t);
        geom.dock_dividers.push((side, i, dy));
    }

    let mut ws_rects = Vec::new();
    let mut agent_rects = Vec::new();
    let mut automation_rects = Vec::new();
    let mut session_rects = Vec::new();
    let mut new_ws_rect = None;
    for (kind, slot) in docks.iter().zip(slots) {
        match kind {
            DockKind::Workspaces => {
                let (w, n) = draw_workspaces_dock(f, slot, app, geom, feedback, t);
                ws_rects = w;
                new_ws_rect = n;
            }
            DockKind::Agents => {
                let (a, scheduled, s) = draw_agents_dock(f, slot, app, geom, feedback, t);
                agent_rects = a;
                automation_rects = scheduled;
                session_rects = s;
            }
            DockKind::Files => super::files::draw_files_dock(f, slot, app, geom, feedback, t),
            DockKind::Module(id) => draw_module_dock(f, slot, id, app, geom, t),
        }
    }

    (
        ws_rects,
        agent_rects,
        automation_rects,
        session_rects,
        new_ws_rect,
    )
}

/// The left sidebar's chrome, all on the **top row** (`area.y`, aligned with the
/// tab bar): the `«` collapse chevron at the left edge, then the active named
/// session, then the Menu pill at the right. Sets the session, Settings/Menu,
/// and sidebar-toggle hit geometry.
fn draw_left_chrome(
    f: &mut RenderTarget,
    area: Rect,
    app: &App,
    geom: &mut FrameGeometry,
    t: &Theme,
) {
    let cat = app.catalog;
    let hover = app.hover;
    let over = |rc: Rect| {
        hover
            .is_some_and(|(hc, hr)| hc >= rc.x && hc < rc.right() && hr >= rc.y && hr < rc.bottom())
    };
    // The `«` collapse button sits at the left edge of the top row — the exact
    // row + column the tab-bar's `»` reopen button uses when the sidebar is
    // hidden, so toggling it never makes the control jump. Click it (or ⌃Space b)
    // to hide the sidebar; the `»` brings it back.
    let toggle = Rect::new(area.x, area.y, 3.min(area.width), 1);
    geom.sidebar_toggle_rect = Some(toggle);
    let chev_style = if over(toggle) {
        Style::new().fg(t.crust).bg(t.accent).bold()
    } else {
        Style::new().fg(t.accent).bg(t.surface0).bold()
    };
    f.render_widget(Paragraph::new(Span::styled(" « ", chev_style)), toggle);

    // Settings/Menu button — a labelled pill at the right of the top row (inverts
    // on hover) so it's an obvious, tappable control. Text beats a lone glyph for
    // discoverability.
    let menu_label = format!(" {} ", cat.menu);
    let menu_w = crate::ui::display_width(&menu_label) as u16;
    let menu = Rect::new(area.right().saturating_sub(menu_w + 1), area.y, menu_w, 1);

    // The active named session replaces the static product wordmark. It is a
    // bounded click target; long names truncate before the fixed Menu pill. Two
    // quiet cells separate it from the collapse chevron so the controls do not
    // read as one combined button.
    let session_x = toggle.right().saturating_add(2).min(menu.x);
    draw_named_session_button(f, area.y, session_x, menu.x, app, geom, t);

    // Menu drawn after the wordmark so the pill always sits on top.
    let (fg, bg) = if over(menu) {
        (t.crust, t.accent)
    } else {
        (t.accent, t.surface1)
    };
    f.render_widget(
        Paragraph::new(Span::styled(menu_label, Style::new().fg(fg).bg(bg).bold())),
        menu,
    );
    geom.settings_icon_rect = Some(menu);
}

/// The right sidebar's chrome: just a `»` collapse chevron at its top-right (no
/// brand or Menu — those live on the left). Sets `right_sidebar_toggle_rect`.
fn draw_right_chrome(
    f: &mut RenderTarget,
    area: Rect,
    app: &App,
    geom: &mut FrameGeometry,
    t: &Theme,
) {
    let hover = app.hover;
    let over = |rc: Rect| {
        hover.is_some_and(|(c, r)| c >= rc.x && c < rc.right() && r >= rc.y && r < rc.bottom())
    };
    // The `»` collapse sits on the top row (aligned with the tab bar) at the
    // right edge — the row + column the tab-bar's `«` reopen uses when the right
    // sidebar is hidden, so toggling never makes the control jump.
    let toggle = Rect::new(area.right().saturating_sub(3), area.y, 3.min(area.width), 1);
    geom.right_sidebar_toggle_rect = Some(toggle);
    let style = if over(toggle) {
        Style::new().fg(t.crust).bg(t.accent).bold()
    } else {
        Style::new().fg(t.accent).bg(t.surface0).bold()
    };
    f.render_widget(Paragraph::new(Span::styled(" » ", style)), toggle);

    // If no rendered left sidebar claimed the chrome, surface both Menu and the
    // active session here so neither control is stranded (docs/29). Menu remains
    // at the sidebar's left edge and the session follows it toward the `»`
    // collapse control.
    if geom.settings_icon_rect.is_none() {
        let label = format!(" {} ", app.catalog.menu);
        let w = crate::ui::display_width(&label) as u16;
        let chrome_left = area.x.saturating_add(2);
        let menu = Rect::new(chrome_left, area.y, w.min(area.width), 1);
        if menu.right() <= toggle.x {
            let (fg, bg) = if over(menu) {
                (t.crust, t.accent)
            } else {
                (t.accent, t.surface1)
            };
            f.render_widget(
                Paragraph::new(Span::styled(label, Style::new().fg(fg).bg(bg).bold())),
                menu,
            );
            geom.settings_icon_rect = Some(menu);
            draw_named_session_button(
                f,
                area.y,
                menu.right().saturating_add(1),
                toggle.x,
                app,
                geom,
                t,
            );
        }
    }
}

/// Draw the active named-session label into the available chrome interval.
/// Both sidebars use this helper so the selector follows Menu when only the
/// right sidebar is mounted, while preserving identical truncation and hover
/// behavior on either side.
fn draw_named_session_button(
    f: &mut RenderTarget,
    y: u16,
    x: u16,
    right: u16,
    app: &App,
    geom: &mut FrameGeometry,
    t: &Theme,
) {
    let available = right.saturating_sub(x);
    let slot = Rect::new(x, y, available, 1);
    geom.named_session_slot_rect = (app.server_mode && slot.width > 0).then_some(slot);
    if app.client_shell_owns_session_chrome {
        // The machine-aware client owns this complete interval. A remote
        // endpoint must contribute neither session pixels nor a live hit
        // target, regardless of the length of its backing session name.
        geom.named_session_button_rect = None;
        return;
    }
    let name = crate::ui::truncate(
        &crate::session::display_name(),
        available.saturating_sub(2) as usize,
    );
    // Symmetric padding makes the hover/open highlight read as a compact pill
    // without relying on a dropdown glyph or letting the text touch its edges.
    let label = format!(" {name} ");
    let width = (crate::ui::display_width(&label) as u16).min(available);
    let rect = Rect::new(x, y, width, 1);
    geom.named_session_button_rect = (app.server_mode && rect.width > 0).then_some(rect);
    let hovered = app.hover.is_some_and(|(column, row)| {
        column >= rect.x && column < rect.right() && row >= rect.y && row < rect.bottom()
    });
    let style = if app.server_mode && (app.named_session_menu.is_some() || hovered) {
        Style::new().fg(t.crust).bg(t.accent).bold()
    } else {
        Style::new().fg(t.text).bold()
    };
    f.render_widget(Paragraph::new(Span::styled(label, style)), rect);
}

/// The WORKSPACES dock: node rows (state dot + name + branch + path), the `+`
/// new-workspace button, and a scrollbar. `area` is the dock slot; the header is
/// on `area.y`, the list below it.
fn draw_workspaces_dock(
    f: &mut RenderTarget,
    area: Rect,
    app: &App,
    geom: &mut FrameGeometry,
    feedback: &mut ViewportFeedback,
    t: &Theme,
) -> WorkspaceHits {
    let cat = app.catalog;
    let cx = area.x + 2;
    let cw = area.width.saturating_sub(3);
    let bar_col = area.right().saturating_sub(2);
    let line_at = |f: &mut RenderTarget, y: u16, line: Line| {
        if y < area.bottom() {
            f.buffer_mut().set_line(cx, y, &line, cw);
        }
    };
    let mut ws_rects = Vec::new();

    // A machine-aware thin client owns the complete Workspaces projection.
    // The server still chooses the native dock geometry and theme, but leaves
    // its cells blank so the client can present one stable list containing
    // owner-local workspaces and remote machines while endpoint content swaps
    // underneath it. This also gives popup/modal occlusion a clean baseline.
    if app.client_machine_capable {
        geom.client_shell_dock_rect = Some(area);
        if app.client_shell_owns_workspaces {
            // Preserve native keyboard paging and menu anchoring even though
            // endpoint grouping is painted by the thin client.
            geom.workspaces_area = area;
            return (ws_rects, None);
        }
    }

    line_at(f, area.y, header(cat.workspaces, t));
    let new_ws_rect = if area.width >= 8 {
        let rect = Rect::new(area.right().saturating_sub(4), area.y, 3, 1);
        f.render_widget(
            Paragraph::new(Span::styled(
                " + ",
                Style::new().fg(t.accent).bg(t.sel_bg).bold(),
            )),
            rect,
        );
        Some(rect)
    } else {
        None
    };
    geom.workspace_clear_rect = None;
    geom.workspace_clear_is_search = false;
    let shown = visible_dock_query(&app.workspace_search, &app.workspace_query);
    let query_rows = u16::from(shown.is_some() && area.height > DOCK_HEADER_ROWS);
    if area.height > DOCK_HEADER_ROWS {
        if let Some((search, query)) = shown {
            let status = if search && app.workspace_search_miss {
                format!(" {}", app.catalog.dock_no_matches)
            } else {
                String::new()
            };
            geom.workspace_clear_is_search = search;
            geom.workspace_clear_rect = draw_dock_query(
                f,
                area,
                area.y + DOCK_HEADER_ROWS,
                &crate::search::query_label(if search { "/" } else { "\\" }, query.text(), &status),
                app.catalog.dock_clear,
                t,
            );
        }
    }
    let nlist_top = area.y + DOCK_HEADER_ROWS + query_rows;
    let nrows = area.height.saturating_sub(DOCK_HEADER_ROWS + query_rows);
    let paths_visible = app.config.layout.workspace_paths;
    let row_stride = dock_row_stride(paths_visible);
    let order = app.filtered_workspace_rows_ro();
    let (workspace_cursor, selection_cleared) = app.resolved_workspace_cursor(&order);
    feedback.workspace_cursor = workspace_cursor;
    feedback.workspace_selected_cleared = selection_cleared;
    let ntotal = order.len();
    // A machine-aware display client owns only the endpoint labels. The server
    // still owns the Workspaces layout and appends a bounded client projection
    // to this list, so remote endpoints share its row height and Show Paths
    // behavior without receiving the owner-local machine catalog.
    let endpoint_count = if geom.client_shell_dock_rect.is_none() {
        usize::from(app.client_shell_dock_rows)
    } else {
        0
    };
    let total_capacity = list_capacity(nrows, row_stride);
    let workspace_floor = usize::from(ntotal > 0 && total_capacity > 0);
    let endpoint_capacity = if endpoint_count <= total_capacity.saturating_sub(workspace_floor) {
        endpoint_count
    } else {
        // Never expose a misleading partial endpoint list. The machine-aware
        // client keeps its complete keyboard selector in Menu when the
        // Workspaces dock is too short for every saved endpoint.
        0
    };
    let ncap = total_capacity.saturating_sub(endpoint_capacity);
    let endpoint_leading = app.client_shell_dock_leading && endpoint_capacity > 0;
    let machine_children = endpoint_leading && app.client_shell_dock_indent_workspaces;
    let endpoint_rows = u16::try_from(endpoint_capacity)
        .unwrap_or(u16::MAX)
        .saturating_mul(row_stride);
    let workspace_top = nlist_top.saturating_add(if endpoint_leading { endpoint_rows } else { 0 });
    // Draw order groups each worktree under the node it branched from (docs/18
    // WT-4). A text query keeps that order and any parent needed for context.
    let active_pos = order.iter().position(|(i, _)| *i == app.active_ws);
    let keyboard_focused = app.sidebar_focus == Some(SidebarListFocus::Workspaces);
    // Auto-reveal the active workspace when it changes (cycle / new / resume), without
    // fighting wheel scrolling (which never changes `active_ws`).
    if keyboard_focused {
        if workspace_cursor < feedback.workspaces_scroll {
            feedback.workspaces_scroll = workspace_cursor;
        } else if ncap > 0 && workspace_cursor >= feedback.workspaces_scroll + ncap {
            feedback.workspaces_scroll = workspace_cursor + 1 - ncap;
        }
    } else if app.active_ws != feedback.last_active_ws_shown {
        if let Some(active_pos) = active_pos {
            if active_pos < feedback.workspaces_scroll {
                feedback.workspaces_scroll = active_pos;
            } else if ncap > 0 && active_pos >= feedback.workspaces_scroll + ncap {
                feedback.workspaces_scroll = active_pos + 1 - ncap;
            }
        }
        feedback.last_active_ws_shown = app.active_ws;
    }
    feedback.workspaces_scroll = feedback.workspaces_scroll.min(ntotal.saturating_sub(ncap));
    let nscroll = feedback.workspaces_scroll;
    let visible = order
        .into_iter()
        .skip(nscroll)
        .take(ncap)
        .collect::<Vec<_>>();
    let workspace_rows = u16::try_from(visible.len())
        .unwrap_or(u16::MAX)
        .saturating_mul(row_stride);
    geom.workspaces_area = Rect::new(area.x, workspace_top, area.width, workspace_rows);
    let no_matches = visible.is_empty();
    for (vi, (i, is_member)) in visible.into_iter().enumerate() {
        let y = workspace_top + vi as u16 * row_stride;
        let active = i == app.active_ws;
        let selected = keyboard_focused
            && nscroll + vi == workspace_cursor
            && !selection_cleared
            && app.workspace_row_selected(i);
        geom.workspace_hit_ids
            .insert(i, app.workspaces[i].id.clone());
        ws_rects.push((i, Rect::new(area.x, y, area.width, row_stride)));
        let st = rollup(app, i);
        let ws = &app.workspaces[i];
        super::workspace_row::draw(
            f.buffer_mut(),
            Rect::new(area.x, y, area.width, row_stride),
            super::workspace_row::WorkspaceRow {
                name: &ws.name,
                branch: ws.branch.as_deref(),
                path: &short_path(&ws.cwd, u16::MAX),
                dot: st.dot(),
                dot_color: st.color(t),
                nested: machine_children || is_member,
                active,
                selected,
                hovered: false,
            },
            super::workspace_row::Palette {
                accent: t.accent,
                normal: t.subtext1,
                muted: t.overlay0,
                path: t.subtext0,
                branch: t.green,
                active_bg: t.sel_bg,
                selected_bg: t.surface1,
            },
        );
    }
    if no_matches && app.workspace_query.active() && workspace_top < area.bottom() {
        line_at(
            f,
            workspace_top,
            Line::from(Span::styled(
                cat.dock_no_matches,
                Style::new().fg(t.overlay0),
            )),
        );
    }
    draw_scrollbar(
        f,
        Rect::new(bar_col, workspace_top, 1, workspace_rows),
        ntotal,
        ncap,
        nscroll,
        t,
    );
    if endpoint_capacity > 0 {
        geom.client_shell_dock_rect = Some(Rect::new(
            area.x,
            if endpoint_leading {
                nlist_top
            } else {
                workspace_top.saturating_add(workspace_rows)
            },
            area.width,
            endpoint_rows,
        ));
    }
    (ws_rects, new_ws_rect)
}

/// The AGENTS dock: live agents then the on-disk resumable-session history as
/// one scrollable list, with an All/Active header filter. `area` is the dock
/// slot; the header is on `area.y`, the list below it.
fn draw_agents_dock(
    f: &mut RenderTarget,
    area: Rect,
    app: &App,
    geom: &mut FrameGeometry,
    feedback: &mut ViewportFeedback,
    t: &Theme,
) -> AgentHits {
    let cat = app.catalog;
    let cx = area.x + 2;
    let cw = area.width.saturating_sub(3);
    let bar_col = area.right().saturating_sub(2);
    let line_at = |f: &mut RenderTarget, y: u16, line: Line| {
        if y < area.bottom() {
            f.buffer_mut().set_line(cx, y, &line, cw);
        }
    };
    let mut agent_rects = Vec::new();
    let mut automation_rects = Vec::new();
    let mut session_rects = Vec::new();

    let aheader = area.y;
    line_at(f, aheader, header(cat.agents, t));
    // All/Active filter toggle, right-aligned in the header row. "All" shows the
    // session history too; "Active" shows only live agents.
    geom.agents_filter_rects.clear();
    let active_only = app.agents_active_only;
    if area.width >= 22 {
        let segs = [
            (format!(" {} ", cat.all), false),
            (format!(" {} ", cat.active), true),
        ];
        let total: u16 = segs
            .iter()
            .map(|(l, _)| crate::ui::display_width(l) as u16)
            .sum();
        let mut x = area.right().saturating_sub(1 + total);
        for (label, val) in &segs {
            let (label, val) = (label.as_str(), *val);
            let w = crate::ui::display_width(label) as u16;
            let rect = Rect::new(x, aheader, w, 1);
            let style = if active_only == val {
                Style::new().fg(t.crust).bg(t.accent).bold()
            } else {
                Style::new().fg(t.overlay1).bg(t.surface1)
            };
            f.render_widget(Paragraph::new(Span::styled(label, style)), rect);
            geom.agents_filter_rects.push((val, rect));
            x = x.saturating_add(w);
        }
    }
    geom.agent_clear_rect = None;
    geom.agent_clear_is_search = false;
    let shown = visible_dock_query(&app.agent_search, &app.agent_query);
    let show_query = shown.is_some() && area.height > DOCK_HEADER_ROWS;
    if show_query {
        if let Some((search, query)) = shown {
            let status = if search && app.agent_search_miss {
                format!(" {}", app.catalog.dock_no_matches)
            } else {
                String::new()
            };
            geom.agent_clear_is_search = search;
            geom.agent_clear_rect = draw_dock_query(
                f,
                area,
                aheader + DOCK_HEADER_ROWS,
                &crate::search::query_label(if search { "/" } else { "\\" }, query.text(), &status),
                app.catalog.dock_clear,
                t,
            );
        }
    }
    // Workspace scope is controlled by prefix `A`, Settings → Keys, or an
    // agent/session row's context menu. It consumes no extra dock row.
    let scoped = app.agents_scope_active();
    let alist_top = aheader + DOCK_HEADER_ROWS + u16::from(show_query);
    let arows = area.bottom().saturating_sub(alist_top);
    let paths_visible = app.config.layout.agent_paths;
    let row_stride = dock_row_stride(paths_visible);
    geom.agents_area = Rect::new(area.x, alist_top, area.width, arows);

    let focus = app.layout().focus;
    // Live agents across every workspace/tab (real agents or panes with a session).
    // `(pane, workspace name, tab label)`. The tab label follows the tab bar: a
    // The row's second line is `workspace · mention`, where the mention is how you
    // delegate to the pane (`=name` or `=<id>`). The tab is intentionally dropped here
    // in favor of the pane token, which is what a script or delegation needs.
    let mut live: Vec<(PaneId, String)> = Vec::new();
    let mut blocked_elsewhere: Vec<PaneId> = Vec::new();
    for (wi, ws) in app.workspaces.iter().enumerate() {
        let visible = !scoped || wi == app.active_ws;
        for tab in &ws.tabs {
            for id in tab.layout.leaves() {
                if let Some(s) = app.status.get(&id) {
                    let is_agent = app.is_status_reporter_pane(id);
                    if !is_agent {
                        continue;
                    }
                    if visible {
                        live.push((id, ws.name.clone()));
                    } else if s.state == State::Blocked {
                        blocked_elsewhere.push(id);
                    }
                }
            }
        }
    }
    // Pinned agents (right-click → Pin) float to the top; a stable sort keeps the
    // rest in workspace/tab order. Skipped entirely when nothing is pinned, which
    // is the common case: the sort itself is cheap, but it does a hash lookup per
    // comparison and this runs on every frame the dock is drawn.
    if !app.pinned_agents.is_empty() {
        live.sort_by_key(|(id, _)| !app.pinned_agents.contains(id));
    }
    // Armed definitions appear in Active as lightweight placeholders. Their
    // hit target opens read-only automation detail rather than focusing a pane.
    // As soon as a due occurrence owns a live ORCH task, the ordinary pane row
    // replaces this projection.
    let mut scheduled: Vec<(
        String,
        String,
        String,
        u64,
        bool,
        Option<crate::automation::ActiveTargetState>,
    )> = app
        .automation
        .automations
        .iter()
        .filter_map(|automation| {
            if !automation.enabled {
                return None;
            }
            let (workspace_index, workspace) = app
                .workspaces
                .iter()
                .enumerate()
                .find(|(_, workspace)| workspace.id == automation.task.workspace_id)?;
            if scoped && workspace_index != app.active_ws {
                return None;
            }
            let live_run = app
                .automation
                .runs
                .iter()
                .rev()
                .find(|run| run.automation_id == automation.id && run.status.is_live());
            let pane_backed = live_run
                .and_then(|run| run.task_id.as_deref())
                .and_then(|task| app.orch.task(task))
                .and_then(|task| task.assignee)
                .is_some_and(|pane| app.panes.contains_key(&PaneId(pane)));
            if pane_backed
                || live_run.is_some_and(|run| {
                    matches!(
                        run.status,
                        crate::automation::RunStatus::Running
                            | crate::automation::RunStatus::Review
                    )
                })
            {
                return None;
            }
            let starting = live_run.is_some();
            let deadline = live_run
                .map(|run| run.scheduled_at)
                .or(automation.next_run_at)?;
            Some((
                automation.id.clone(),
                automation.task.agent_id.clone(),
                workspace.name.clone(),
                deadline,
                starting,
                app.automation
                    .active_target_states
                    .get(&automation.id)
                    .copied(),
            ))
        })
        .collect();
    scheduled.sort_by_key(|item| item.3);
    // Scope resumable history by workspace ownership too. Longest matching root
    // wins, matching pane-home semantics when workspaces are nested. Keep the
    // original indices so click-to-resume still addresses `app.resumable`.
    let session_owner = |cwd: &std::path::Path| {
        app.workspaces
            .iter()
            .enumerate()
            .filter(|(_, ws)| crate::platform::is_subpath(cwd, &ws.cwd))
            .max_by_key(|(_, ws)| ws.cwd.as_os_str().len())
            .map(|(wi, _)| wi)
    };
    let resumable_scoped: Vec<usize> = if scoped && !active_only {
        app.resumable
            .iter()
            .enumerate()
            .filter(|(_, session)| session_owner(&session.cwd) == Some(app.active_ws))
            .map(|(i, _)| i)
            .collect()
    } else {
        Vec::new()
    };
    // Preserve the allocation-free default path: unscoped All indexes the
    // existing history directly, while only the opt-in scoped projection builds
    // an index. Active does neither because history is hidden.
    let mut resumable_total = if active_only {
        0
    } else if scoped {
        resumable_scoped.len()
    } else {
        app.resumable.len()
    };
    let mut resumable_filtered = Vec::new();
    let mut agent_cursor = feedback.agent_cursor;
    let mut agent_selection_cleared = false;
    if app.agent_query.active() {
        // Paint the keyboard projection, including its order. Elsewhere stays
        // outside the scrolled rows so blocked attention is not filtered away.
        let projected = app.filtered_agent_targets_ro();
        let (aligned, cleared) = app.resolved_agent_cursor(&projected);
        agent_cursor = aligned;
        agent_selection_cleared = cleared;
        let mut next_live = Vec::new();
        let mut next_scheduled = Vec::new();
        for target in &projected {
            match target {
                AgentDockTarget::Live(id) => {
                    let wsname = app
                        .workspace_of_pane(*id)
                        .map(|workspace| workspace.name.clone())
                        .unwrap_or_default();
                    next_live.push((*id, wsname));
                }
                AgentDockTarget::Automation(id) => {
                    if let Some(row) = scheduled
                        .iter()
                        .find(|(scheduled_id, ..)| scheduled_id == id)
                    {
                        next_scheduled.push(row.clone());
                    }
                }
                AgentDockTarget::Session(index) => resumable_filtered.push(*index),
                AgentDockTarget::Elsewhere(_) => {}
            }
        }
        live = next_live;
        scheduled = next_scheduled;
        resumable_total = resumable_filtered.len();
    }
    let atotal = live.len() + scheduled.len() + resumable_total;
    // The overflow line is always visible while attention is hidden, even if no
    // local rows exist. Reserve exactly one terminal row for it.
    let has_elsewhere = scoped && !blocked_elsewhere.is_empty();
    let keyboard_focused = app.sidebar_focus == Some(SidebarListFocus::Agents);
    let keyboard_total = atotal + usize::from(has_elsewhere);
    agent_cursor = agent_cursor.min(keyboard_total.saturating_sub(1));
    feedback.agent_cursor = agent_cursor;
    feedback.agent_selected_cleared = agent_selection_cleared;
    geom.agents_elsewhere_rect = None;
    let acap = list_capacity(arows.saturating_sub(u16::from(has_elsewhere)), row_stride);
    if keyboard_focused && agent_cursor < atotal {
        if agent_cursor < feedback.agents_scroll {
            feedback.agents_scroll = agent_cursor;
        } else if acap > 0 && agent_cursor >= feedback.agents_scroll + acap {
            feedback.agents_scroll = agent_cursor + 1 - acap;
        }
    }
    feedback.agents_scroll = feedback.agents_scroll.min(atotal.saturating_sub(acap));
    let ascroll = feedback.agents_scroll;

    if atotal == 0 {
        line_at(
            f,
            alist_top,
            Line::from(Span::styled(
                if app.agent_query.active() {
                    cat.dock_no_matches
                } else if active_only {
                    cat.no_active_agents
                } else {
                    cat.no_agents_or_sessions
                },
                Style::new().fg(t.overlay0),
            )),
        );
    } else {
        for (vi, k) in (ascroll..atotal).take(acap).enumerate() {
            let y = alist_top + vi as u16 * row_stride;
            let mut selected = keyboard_focused && agent_cursor == k && !agent_selection_cleared;
            if let Some((id, wsname)) = live.get(k) {
                // A live agent: runtime status + which workspace it runs in.
                let id = *id;
                selected &= app.agent_row_selected(&AgentDockTarget::Live(id));
                let focused = id == focus;
                let st = pane_state(app, id);
                // A renamed pane is listed under its name; otherwise the
                // detected agent kind (or program label) identifies the row.
                let mut agent = app
                    .agent_name_for(id)
                    .or_else(|| app.status_reporter_label(id))
                    .unwrap_or_default()
                    .to_string();
                if let Some(progress) = app
                    .status
                    .get(&id)
                    .filter(|s| s.state_source == "program_status")
                    .and_then(|s| s.program_status.as_ref())
                    .and_then(|store| store.effective_progress())
                {
                    agent.push_str(&format!(" · {progress}%"));
                }
                let name_style = if focused {
                    Style::new().fg(t.accent).bold()
                } else {
                    Style::new().fg(t.subtext1)
                };
                agent_rects.push((id, Rect::new(area.x, y, area.width, row_stride)));
                // Working stays visually prominent without scheduling animation
                // frames while the agent is busy.
                let dot = st.dot();
                let label = format!(" {}  ", st.label());
                let prefix_w = crate::ui::display_width(dot) + crate::ui::display_width(&label);
                let agent = crate::ui::truncate(&agent, (cw as usize).saturating_sub(prefix_w));
                line_at(
                    f,
                    y,
                    Line::from(vec![
                        Span::styled(dot, Style::new().fg(st.color(t))),
                        Span::styled(label, Style::new().fg(st.color(t))),
                        Span::styled(agent, name_style),
                    ]),
                );
                if paths_visible {
                    // Row 2: project + how to mention this pane, styled exactly
                    // like a workspace's path row. The trailing token is the
                    // pane's live alias (`=name`) or its pane id (`=3`).
                    let mention = app
                        .agent_name_for(id)
                        .map(|n| format!("={n}"))
                        .unwrap_or_else(|| format!("={}", id.0));
                    // When enabled, show OSC first, then a module-provided
                    // title; fall back to workspace · =pane when neither is set.
                    let meta = app
                        .config
                        .layout
                        .agent_title
                        .then(|| app.pane_title(id))
                        .flatten()
                        .map(|ttl| format!("  {ttl}"))
                        .unwrap_or_else(|| format!("  {wsname} · {mention}"));
                    line_at(
                        f,
                        y + 1,
                        Line::from(Span::styled(
                            crate::ui::truncate(&meta, cw as usize),
                            Style::new().fg(if focused { t.subtext0 } else { t.overlay0 }),
                        )),
                    );
                }
                if focused {
                    let buf = f.buffer_mut();
                    for row in y..y + row_stride {
                        for x in area.x..area.right().saturating_sub(1) {
                            buf[(x, row)].set_bg(t.sel_bg);
                        }
                    }
                }
            } else if let Some((automation, agent, workspace, deadline, starting, target_state)) =
                scheduled.get(k.saturating_sub(live.len()))
            {
                selected &=
                    app.agent_row_selected(&AgentDockTarget::Automation(automation.clone()));
                automation_rects.push((
                    automation.clone(),
                    Rect::new(area.x, y, area.width, row_stride),
                ));
                let (status, status_color) = match target_state {
                    Some(crate::automation::ActiveTargetState::Restoring) => {
                        (cat.automation_restoring, t.amber)
                    }
                    Some(crate::automation::ActiveTargetState::NeedsRebind) => {
                        (cat.automation_needs_rebind, t.coral)
                    }
                    _ if *starting => (cat.automation_starting, t.accent),
                    _ => (cat.automation_scheduled, t.accent),
                };
                let label = format!(" {status}  ");
                let prefix_w = 1 + crate::ui::display_width(&label);
                line_at(
                    f,
                    y,
                    Line::from(vec![
                        Span::styled("◷", Style::new().fg(status_color)),
                        Span::styled(label, Style::new().fg(status_color)),
                        Span::styled(
                            crate::ui::truncate(agent, (cw as usize).saturating_sub(prefix_w)),
                            Style::new().fg(t.subtext1).bold(),
                        ),
                    ]),
                );
                if paths_visible {
                    line_at(
                        f,
                        y + 1,
                        Line::from(Span::styled(
                            crate::ui::truncate(
                                &format!("  {workspace} · UTC {}", super::format_utc(*deadline)),
                                cw as usize,
                            ),
                            Style::new().fg(t.overlay0),
                        )),
                    );
                }
            } else {
                // A resumable session discovered on disk — click to reopen.
                let visible_index = k - live.len() - scheduled.len();
                let si = if app.agent_query.active() {
                    resumable_filtered[visible_index]
                } else if scoped {
                    resumable_scoped[visible_index]
                } else {
                    visible_index
                };
                selected &= app.agent_row_selected(&AgentDockTarget::Session(si));
                let s = &app.resumable[si];
                let row = Rect::new(area.x, y, area.width, row_stride);
                geom.session_hit_ids
                    .insert(si, app.resumable[si].session_id.clone());
                session_rects.push((si, row));
                let label = " resume  ";
                let prefix_w = 1 + crate::ui::display_width(label);
                let name = crate::ui::truncate(&s.agent, (cw as usize).saturating_sub(prefix_w));
                line_at(
                    f,
                    y,
                    Line::from(vec![
                        Span::styled("○", Style::new().fg(t.overlay1)),
                        Span::styled(label, Style::new().fg(t.overlay1)),
                        Span::styled(name, Style::new().fg(t.subtext0)),
                    ]),
                );
                if paths_visible {
                    let proj = s
                        .cwd
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("project");
                    let meta = app
                        .config
                        .layout
                        .agent_title
                        .then(|| {
                            app.agent_row_title_for_session(&s.agent, &s.session_id)
                                .map(|title| format!("  {title}"))
                        })
                        .flatten()
                        .unwrap_or_else(|| format!("  {proj}"));
                    line_at(
                        f,
                        y + 1,
                        Line::from(Span::styled(
                            crate::ui::truncate(&meta, cw as usize),
                            Style::new().fg(t.overlay0),
                        )),
                    );
                }
                // Removing / reopening a session is on the row's right-click menu
                // (docs/28) — no per-row ✕ button.
            }
            if selected {
                f.buffer_mut().set_style(
                    Rect::new(area.x, y, area.width.saturating_sub(1), row_stride),
                    Style::new().fg(t.accent).bg(t.surface1),
                );
            }
        }
        draw_scrollbar(
            f,
            Rect::new(
                bar_col,
                alist_top,
                1,
                arows.saturating_sub(u16::from(has_elsewhere)),
            ),
            atotal,
            acap,
            ascroll,
            t,
        );
    }

    if has_elsewhere {
        let y = area.bottom().saturating_sub(1);
        if y >= alist_top {
            let text = cat
                .blocked_elsewhere
                .replace("{n}", &blocked_elsewhere.len().to_string());
            let state = State::Blocked;
            let dot = state.dot();
            let prefix_width = crate::ui::display_width(dot) + 1;
            line_at(
                f,
                y,
                Line::from(vec![
                    Span::styled(dot, Style::new().fg(state.color(t))),
                    Span::raw(" "),
                    Span::styled(
                        crate::ui::truncate(&text, (cw as usize).saturating_sub(prefix_width)),
                        Style::new().fg(t.subtext0),
                    ),
                ]),
            );
            geom.agents_elsewhere_rect =
                Some((blocked_elsewhere[0], Rect::new(area.x, y, area.width, 1)));
            if keyboard_focused
                && agent_cursor == atotal
                && !agent_selection_cleared
                && app.agent_row_selected(&AgentDockTarget::Elsewhere(blocked_elsewhere[0]))
            {
                f.buffer_mut().set_style(
                    Rect::new(area.x, y, area.width.saturating_sub(1), 1),
                    Style::new().fg(t.accent).bg(t.surface1),
                );
            }
        }
    }

    (agent_rects, automation_rects, session_rects)
}

/// A module-contributed dock (docs/29, DOCK-4): a header (its cached title) and
/// one row per pushed item — an optional state dot + text. Rows with an `action`
/// are recorded in `app.active_frame.module_dock_rects` so a click can invoke it. `area` is
/// the dock slot; header on `area.y`, rows below (one row each).
fn draw_module_dock(
    f: &mut RenderTarget,
    area: Rect,
    id: &str,
    app: &App,
    geom: &mut FrameGeometry,
    t: &Theme,
) {
    let cx = area.x + 2;
    let cw = area.width.saturating_sub(3);
    let line_at = |f: &mut RenderTarget, y: u16, line: Line| {
        if y < area.bottom() {
            f.buffer_mut().set_line(cx, y, &line, cw);
        }
    };
    let (title, rows) = match app.module_docks.get(id) {
        Some(d) => (d.title.clone(), d.rows.clone()),
        None => (id.to_string(), Vec::new()),
    };
    line_at(f, area.y, header(&title, t));
    let list_top = area.y + DOCK_HEADER_ROWS;
    let cap = area.height.saturating_sub(DOCK_HEADER_ROWS) as usize;
    for (i, row) in rows.iter().take(cap).enumerate() {
        let y = list_top + i as u16;
        let mut spans: Vec<Span> = Vec::new();
        let mut prefix_w = 0usize;
        if let Some(dot) = &row.dot {
            let st = state_from_name(dot);
            spans.push(Span::styled(st.dot(), Style::new().fg(st.color(t))));
            spans.push(Span::raw(" "));
            prefix_w = 2;
        }
        let tone_of = |name: Option<&str>| {
            name.and_then(crate::bar::BarTone::from_name)
                .map_or(t.subtext1, |tone| crate::bar::render::tone_color(tone, t))
        };
        let row_color = tone_of(row.tone.as_deref());
        let budget = (cw as usize).saturating_sub(prefix_w);
        if row.spans.is_empty() {
            let text = crate::ui::truncate(&row.text, budget);
            spans.push(Span::styled(text, Style::new().fg(row_color)));
        } else {
            // Truncate the joined spans as one line, exactly like `truncate`
            // does for plain text: when they overflow, the last column is the
            // ellipsis, so a dropped tail (`72%` after a bar that exactly fills
            // the dock) is never silent.
            let total: usize = row
                .spans
                .iter()
                .map(|sp| crate::ui::display_width(&sp.text))
                .sum();
            let ellipsis = total > budget && budget > 0;
            let mut left = if ellipsis { budget - 1 } else { budget };
            let mut last_color = row_color;
            for sp in &row.spans {
                if left == 0 {
                    break;
                }
                let text = crate::ui::clip_columns(&sp.text, left);
                let shown = crate::ui::display_width(&text);
                // A span that did not fit whole ends the line, even when it
                // put nothing on screen (a wide glyph at the edge). Otherwise
                // the spans after it would slide left into its place and the
                // row would read as a different value than the module sent.
                let cut = shown < crate::ui::display_width(&sp.text);
                left -= shown;
                if shown > 0 {
                    last_color = if sp.tone.is_some() {
                        tone_of(sp.tone.as_deref())
                    } else {
                        row_color
                    };
                    spans.push(Span::styled(text, Style::new().fg(last_color)));
                }
                if cut {
                    break;
                }
            }
            if ellipsis {
                spans.push(Span::styled("…", Style::new().fg(last_color)));
            }
        }
        line_at(f, y, Line::from(spans));
        if row.action.is_some() {
            geom.module_dock_rects
                .push((id.to_string(), i, Rect::new(area.x, y, area.width, 1)));
        }
    }
}

/// Map a module-supplied state name to a status `State` (else `Unknown`).
fn state_from_name(s: &str) -> State {
    match s {
        "working" => State::Working,
        "blocked" => State::Blocked,
        "done" => State::Done,
        "idle" => State::Idle,
        _ => State::Unknown,
    }
}

fn header(text: &str, t: &Theme) -> Line<'static> {
    Line::from(Span::styled(
        text.to_string(),
        Style::new().fg(t.overlay1).bold(),
    ))
}

#[cfg(test)]
mod tests {
    /// Equal weights must lay out exactly as the former `remaining / docks_left`
    /// did, to the cell: every sidebar that has never been resized keeps the
    /// geometry it had before weights existed.
    #[test]
    fn equal_weights_reproduce_the_former_even_split() {
        let body = ratatui::layout::Rect::new(0, 0, 20, 30);
        let (slots, dividers) = super::dock_slots(body, &[1, 1, 1]);
        assert_eq!(
            slots.iter().map(|s| s.height).collect::<Vec<_>>(),
            vec![10, 9, 9]
        );
        assert_eq!(dividers, vec![10, 20]);
        // Every row is accounted for: slots plus one row per divider.
        let used: u16 = slots.iter().map(|s| s.height).sum::<u16>() + dividers.len() as u16;
        assert_eq!(used, body.height);
    }

    /// Rendered heights stored as weights after a drag must survive a second
    /// layout pass. The previous formula proportioned against remaining rows
    /// *including* dividers, so `[15, 8, 5]` on a 30-row body became `[16, 8, 4]`
    /// and grew a dock that was not part of the drag.
    #[test]
    fn persisted_heights_round_trip_through_layout() {
        let body = ratatui::layout::Rect::new(0, 0, 20, 30);
        let weights = [15_u16, 8, 5];
        let (slots, dividers) = super::dock_slots(body, &weights);
        assert_eq!(
            slots.iter().map(|s| s.height).collect::<Vec<_>>(),
            weights,
            "heights used as weights must reproduce themselves"
        );
        assert_eq!(dividers, vec![15, 24]);
        let (again, dividers_again) = super::dock_slots(body, &weights);
        assert_eq!(
            again.iter().map(|s| s.height).collect::<Vec<_>>(),
            weights,
            "a second pass must not drift"
        );
        assert_eq!(dividers_again, dividers);
    }

    /// A weighted split hands out the sidebar in proportion, and still spends
    /// every row.
    #[test]
    fn weights_split_the_sidebar_in_proportion() {
        let body = ratatui::layout::Rect::new(0, 0, 20, 31);
        let (slots, dividers) = super::dock_slots(body, &[2, 1]);
        assert_eq!(slots[0].height, 20, "twice the weight, twice the rows");
        assert_eq!(slots[1].height, 10);
        assert_eq!(dividers.len(), 1);
        let used: u16 = slots.iter().map(|s| s.height).sum::<u16>() + dividers.len() as u16;
        assert_eq!(used, body.height, "no row is lost to rounding");
    }

    /// Weights are relative but the body is not, so a lopsided pair — or an
    /// ordinary one after the terminal shrinks — could round a share down to
    /// nothing and hide a dock. Every dock keeps the floor the drag promises.
    #[test]
    fn a_lopsided_weight_still_keeps_every_dock_at_the_floor() {
        let floor = crate::app::MIN_DOCK_HEIGHT;
        let body = ratatui::layout::Rect::new(0, 0, 20, 20);
        let (slots, dividers) = super::dock_slots(body, &[1, 100]);
        assert_eq!(
            slots[0].height, floor,
            "the starved dock is held at the floor"
        );
        assert!(
            slots[1].height >= floor,
            "and the greedy one still fits: {slots:?}"
        );
        let used: u16 = slots.iter().map(|s| s.height).sum::<u16>() + dividers.len() as u16;
        assert_eq!(used, body.height, "no row is lost");

        // Three docks, with the middle one starved.
        let (slots, _) = super::dock_slots(body, &[100, 1, 100]);
        for slot in &slots {
            assert!(
                slot.height >= floor,
                "every dock keeps the floor: {slots:?}"
            );
        }
    }

    /// A body too small to give every dock its floor must still lay out and
    /// spend every row rather than panic on an inverted clamp.
    #[test]
    fn a_body_below_every_floor_degrades_instead_of_panicking() {
        let body = ratatui::layout::Rect::new(0, 0, 20, 5);
        let (slots, dividers) = super::dock_slots(body, &[1, 1]);
        assert_eq!(slots.len(), 2);
        let used: u16 = slots.iter().map(|s| s.height).sum::<u16>() + dividers.len() as u16;
        assert_eq!(used, body.height);
    }

    use crate::app::App;
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::{backend::TestBackend, buffer::Buffer, layout::Rect, Terminal};

    #[test]
    fn sidebar_scrollbar_is_thin_and_proportional() {
        let area = Rect::new(0, 0, 1, 6);
        let mut buffer = Buffer::empty(area);
        let theme = crate::ui::theme::by_name("quattro-rally");
        {
            let mut target = crate::ui::RenderTarget::new(&mut buffer, area);
            super::draw_scrollbar(&mut target, area, 6, 2, 0, &theme);
        }

        let symbols: Vec<&str> = (0..area.height)
            .map(|row| buffer.cell((0, row)).expect("scrollbar cell").symbol())
            .collect();
        assert_eq!(
            symbols,
            vec!["▕", "▕", "▕", "▕", "▕", "▕"],
            "the proportional thumb and track stay one-eighth of a cell wide"
        );
        assert_eq!(buffer.cell((0, 0)).expect("thumb cell").fg, theme.overlay1);
        assert_eq!(buffer.cell((0, 2)).expect("track cell").fg, theme.surface1);
        assert!(
            (0..area.height).all(|row| buffer
                .cell((0, row))
                .is_some_and(|cell| cell.style().bg == Some(ratatui::style::Color::Reset))),
            "the scrollbar must not paint a full-cell background strip"
        );
    }

    fn buffer_contains(term: &Terminal<TestBackend>, needle: &str) -> bool {
        let buf = term.backend().buffer();
        (0..buf.area.height).any(|r| {
            (0..buf.area.width)
                .map(|c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
                .collect::<String>()
                .contains(needle)
        })
    }

    #[test]
    fn sidebar_chrome_keeps_one_blank_row_above_dock_titles() {
        let _env = crate::persist::test_env("sidebar-chrome-spacing");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.server_mode = true;
        app.sidebars.left.docks = vec![crate::app::DockKind::Workspaces];
        app.sidebars.right.docks = vec![crate::app::DockKind::Files];
        app.sidebars.right.visible = true;
        app.file_tree.apply_dir(
            app.file_tree.root().to_path_buf(),
            vec![crate::files::Entry {
                name: "spacing.rs".into(),
                is_dir: false,
            }],
        );
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

        for width in [crate::app::SIDEBAR_WIDTH_MIN, 35] {
            app.sidebars.left.width = width;
            app.sidebars.right.width = width;
            for left_visible in [true, false] {
                app.sidebars.left.visible = left_visible;
                for client_owned in [false, true] {
                    app.client_machine_capable = client_owned;
                    app.client_shell_owns_workspaces = client_owned;
                    term.draw(|frame| crate::ui::render(frame, &mut app))
                        .unwrap();
                    let chrome_y = app.active_frame.main_area.y;
                    let buf = term.backend().buffer();
                    let mut docks = vec![app.active_frame.files_area];
                    if left_visible {
                        if client_owned {
                            assert_eq!(
                                app.active_frame.client_shell_dock_rect,
                                Some(app.active_frame.workspaces_area)
                            );
                            docks.push(app.active_frame.client_shell_dock_rect.unwrap());
                        } else {
                            assert_eq!(app.active_frame.ws_rects[0].1.y, chrome_y + 3);
                            docks.push(Rect::new(
                                app.active_frame.workspaces_area.x,
                                app.active_frame.new_ws_rect.unwrap().y,
                                app.active_frame.workspaces_area.width,
                                1,
                            ));
                        }
                    }
                    for dock in docks {
                        assert_eq!(
                            dock.y,
                            chrome_y + 2,
                            "the title follows the chrome and exactly one blank row"
                        );
                        assert!(
                            (dock.x + 1..dock.right().saturating_sub(1))
                                .all(|x| { buf.cell((x, chrome_y + 1)).unwrap().symbol() == " " }),
                            "the separator stays blank on either sidebar"
                        );
                    }
                    assert_eq!(app.active_frame.files_mode_rects[0].1.y, chrome_y + 2);
                    assert_eq!(app.active_frame.file_tree_rects[0].1.y, chrome_y + 3);
                    assert_eq!(app.active_frame.settings_icon_rect.unwrap().y, chrome_y);
                    assert_eq!(
                        app.active_frame.named_session_button_rect.unwrap().y,
                        chrome_y
                    );
                }
            }
        }
    }

    /// A host probe updates pane colors, but the Terminal UI stays on the
    /// native Reset/ANSI slots. Baked RGB would ignore a later palette change.
    #[test]
    fn terminal_sidebar_probe_keeps_indexed_selection_layers() {
        use ratatui::style::{Color, Modifier};
        let _env = crate::persist::test_env("terminal-sidebar-indexed");
        for (fg, bg) in [([238; 3], [26, 26, 46]), ([51; 3], [245, 245, 240])] {
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut app = App::new(120, 40, tx).unwrap();
            app.downsample = false;
            app.config.theme = "terminal".into();
            app.config.theme_follow.auto_switch = false;
            app.theme = crate::ui::theme::Theme::terminal_native();
            app.hover = None;
            app.workspaces[0].name = "fixture-workspace".into();
            app.workspaces[0].branch = None;
            let pane = app.layout().focus;
            app.status.get_mut(&pane).unwrap().agent = "claude".into();
            app.resumable = vec![crate::agent::SessionInfo {
                agent: "claude".into(),
                session_id: "fixture-session".into(),
                cwd: app.workspaces[0].cwd.clone(),
                updated: std::time::UNIX_EPOCH,
            }];
            let colors = crate::terminal::theme_probe::TerminalColors {
                fg,
                bg,
                palette: crate::terminal::theme_probe::default_ansi_palette(fg, bg),
                palette_mask: u16::MAX,
            };
            app.apply_terminal_colors(&colors);
            assert_eq!(app.theme, crate::ui::theme::Theme::terminal_native());
            assert!(
                !terminal_theme_has_rgb(&app.theme),
                "the installed Terminal theme must not contain baked RGB"
            );
            assert_eq!(app.host_terminal_colors.as_ref().unwrap().bg, bg);
            let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
            for keyboard in [false, true] {
                app.sidebar_focus = keyboard.then_some(crate::app::SidebarListFocus::Workspaces);
                app.workspace_cursor = 0;
                term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
                let row = app.active_frame.ws_rects[0].1;
                let buffer = term.backend().buffer();
                assert_eq!(
                    buffer[(row.x, row.y)].bg,
                    Color::Indexed(8),
                    "workspace keyboard={keyboard}, bg={bg:?}"
                );
                let name = &buffer[(row.x + 4, row.y)];
                assert_eq!((name.fg, name.bg), (Color::Indexed(4), Color::Indexed(8)));
                assert!(name.modifier.contains(Modifier::BOLD));

                app.sidebar_focus = keyboard.then_some(crate::app::SidebarListFocus::Agents);
                app.agent_cursor = 0;
                term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
                let row = app
                    .active_frame
                    .agent_rects
                    .iter()
                    .find(|(id, _)| *id == pane)
                    .unwrap()
                    .1;
                let buffer = term.backend().buffer();
                assert_eq!(
                    buffer[(row.x, row.y)].bg,
                    Color::Indexed(8),
                    "agent keyboard={keyboard}, bg={bg:?}"
                );
                let name = (row.x..row.right())
                    .find_map(|x| {
                        (buffer[(x, row.y)].symbol() == "c").then_some(&buffer[(x, row.y)])
                    })
                    .expect("live claude name");
                assert_eq!((name.fg, name.bg), (Color::Indexed(4), Color::Indexed(8)));
                assert!(name.modifier.contains(Modifier::BOLD));
                let unselected = app.active_frame.session_rects[0].1;
                assert_eq!(buffer[(unselected.x, unselected.y)].bg, Color::Reset);
            }
        }
    }

    #[test]
    fn terminal_sidebar_without_probe_keeps_native_fallback() {
        let _env = crate::persist::test_env("terminal-sidebar-no-probe");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.config.theme = "terminal".into();
        app.theme = crate::ui::theme::Theme::terminal_native();
        let pane = app.layout().focus;
        app.status.get_mut(&pane).unwrap().agent = "claude".into();
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        for keyboard in [false, true] {
            app.sidebar_focus = keyboard.then_some(crate::app::SidebarListFocus::Workspaces);
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
            let row = app.active_frame.ws_rects[0].1;
            assert_eq!(
                term.backend().buffer()[(row.x, row.y)].bg,
                ratatui::style::Color::Indexed(8)
            );
            app.sidebar_focus = keyboard.then_some(crate::app::SidebarListFocus::Agents);
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
            let row = app
                .active_frame
                .agent_rects
                .iter()
                .find(|(id, _)| *id == pane)
                .unwrap()
                .1;
            assert_eq!(
                term.backend().buffer()[(row.x, row.y)].bg,
                ratatui::style::Color::Indexed(8)
            );
            assert_eq!(
                fg_of_row(&term, "claude"),
                Some(ratatui::style::Color::Indexed(4))
            );
        }
        assert_eq!(
            app.theme,
            crate::ui::theme::Theme::terminal_native(),
            "no-probe fallback never had derived layers"
        );
    }

    #[test]
    fn keyboard_focus_highlights_workspace_and_agent_rows() {
        let _env = crate::persist::test_env("sidebar-keyboard-highlight");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

        app.focus_workspaces_dock();
        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let workspace = app.active_frame.ws_rects[0].1;
        assert_eq!(
            term.backend()
                .buffer()
                .cell((workspace.x, workspace.y))
                .unwrap()
                .bg,
            app.theme.surface1
        );

        app.resumable.push(crate::agent::SessionInfo {
            agent: "claude".into(),
            session_id: "sidebar-highlight".into(),
            cwd: std::env::current_dir().unwrap(),
            updated: std::time::SystemTime::now(),
        });
        app.focus_agents_dock();
        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let session = app.active_frame.session_rects[0].1;
        assert_eq!(
            term.backend()
                .buffer()
                .cell((session.x, session.y))
                .unwrap()
                .bg,
            app.theme.surface1
        );
    }

    #[test]
    fn hidden_sidebar_paths_compact_workspace_and_agent_rows() {
        let _env = crate::persist::test_env("sidebar-path-row-height");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        app.resumable.push(crate::agent::SessionInfo {
            agent: "claude".into(),
            session_id: "sidebar-path-row".into(),
            cwd: std::env::current_dir().unwrap(),
            updated: std::time::SystemTime::now(),
        });

        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        assert_eq!(app.active_frame.ws_rects[0].1.height, 2);
        assert_eq!(app.active_frame.session_rects[0].1.height, 2);

        app.config.layout.workspace_paths = false;
        app.config.layout.agent_paths = false;
        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        assert_eq!(app.active_frame.ws_rects[0].1.height, 1);
        assert_eq!(app.active_frame.session_rects[0].1.height, 1);
    }

    #[test]
    fn workspace_sidebar_keeps_the_stored_root_when_the_pane_moves() {
        let _env = crate::persist::test_env("sidebar-static-workspace-root");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let pane = app.layout().focus;
        let root = std::path::PathBuf::from("static-root");
        let live = std::path::PathBuf::from("live-cwd");
        app.workspaces[0].cwd = root.clone();
        app.panes.get_mut(&pane).unwrap().cwd = live.clone();

        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();

        let workspace = app.active_frame.ws_rects[0].1;
        let path_row: String = (workspace.x..workspace.right())
            .map(|column| {
                term.backend()
                    .buffer()
                    .cell((column, workspace.y + 1))
                    .map(|cell| cell.symbol())
                    .unwrap_or(" ")
            })
            .collect();
        assert!(path_row.contains(&root.display().to_string()), "{path_row}");
        assert!(
            !path_row.contains(&live.display().to_string()),
            "{path_row}"
        );
        assert_eq!(
            app.workspace_terminal_cwd(0),
            Some(live.as_path()),
            "the API projection still exposes the focused pane cwd"
        );
    }

    /// The column each agent row's state label starts at, for every row drawn.
    fn label_columns(term: &Terminal<TestBackend>, label: &str) -> Vec<u16> {
        let buf = term.backend().buffer();
        (0..buf.area.height)
            .filter_map(|r| {
                let row: String = (0..buf.area.width)
                    .map(|c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
                    .collect();
                row.find(label).map(|i| i as u16)
            })
            .collect()
    }

    // The state icon sits in a fixed one-column slot, so the text after it must
    // start at the same column no matter which state is shown.
    /// The fg colour of the first cell of the row containing `needle`.
    fn terminal_theme_has_rgb(theme: &crate::ui::theme::Theme) -> bool {
        [
            theme.crust,
            theme.mantle,
            theme.base,
            theme.surface0,
            theme.surface1,
            theme.overlay0,
            theme.overlay1,
            theme.subtext0,
            theme.subtext1,
            theme.text,
            theme.accent,
            theme.sel_bg,
            theme.border,
            theme.border_focus,
            theme.green,
            theme.mint,
            theme.amber,
            theme.coral,
        ]
        .into_iter()
        .any(|color| matches!(color, ratatui::style::Color::Rgb(_, _, _)))
    }

    fn fg_of_row(term: &Terminal<TestBackend>, needle: &str) -> Option<ratatui::style::Color> {
        let buf = term.backend().buffer();
        for r in 0..buf.area.height {
            let row: String = (0..buf.area.width)
                .map(|c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
                .collect();
            if let Some(i) = row.find(needle) {
                return buf.cell((i as u16, r)).map(|c| c.style().fg.unwrap());
            }
        }
        None
    }

    // Regression: the agent row's second line showed a hardcoded `tab N` built
    // from the tab index, so renaming a tab (docs/28) left the sidebar stale.
    #[test]
    fn agent_row_shows_the_pane_delegation_token() {
        let _env = crate::persist::test_env("agent-mention");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        // This test exercises delegation metadata, not shell titles or a long checkout name.
        app.config.layout.agent_title = false;
        app.workspaces[0].name = "fixture".into();
        let id = app.layout().focus;
        app.workspaces[0].name = "proj".into();
        app.status.get_mut(&id).unwrap().agent = "claude".into();
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

        // Unnamed: the row's second line shows the pane token (how you mention it),
        // in place of the tab that used to sit here.
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(
            buffer_contains(&term, &format!("· ={}", id.0)),
            "an unnamed agent row shows its pane id token"
        );

        // Naming the pane switches the token to `=name`.
        app.agent_names.insert("worker".into(), id);
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(
            buffer_contains(&term, "· =worker"),
            "a named agent row shows =name"
        );
    }

    // A renamed agent is listed under its new name; an unnamed one keeps the
    // detected agent kind as its label.
    #[test]
    fn renamed_agent_row_shows_its_name() {
        let _env = crate::persist::test_env("agent-rename-label");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let id = app.layout().focus;
        app.status.get_mut(&id).unwrap().agent = "claude".into();
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        // The pane header also shows the name, so match the sidebar row's
        // status prefix to be sure the label is the AGENTS row's.
        let st = crate::ui::pane_state(&app, id);
        let prefix = format!("{} {}", st.dot(), st.label());

        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(
            buffer_contains(&term, &format!("{prefix}  claude")),
            "an unnamed agent row shows the agent kind"
        );

        app.set_agent_name(id, Some("reviewer"));
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(
            buffer_contains(&term, &format!("{prefix}  reviewer")),
            "a renamed agent row shows its new name"
        );

        app.set_agent_name(id, None);
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(
            buffer_contains(&term, &format!("{prefix}  claude")),
            "clearing the name restores the agent kind"
        );
    }

    // A node/branch name too long for the sidebar is ellipsized, never hard-cut
    // mid-word (docs/29 — matters now that the sidebar can be dragged narrow).
    #[test]
    fn long_workspace_name_is_ellipsized_not_hard_cut() {
        let _env = crate::persist::test_env("sidebar-truncate");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let long = "a-really-long-workspace-name-that-cannot-possibly-fit";
        app.workspaces[0].name = long.into();
        app.workspaces[0].branch = Some("feature/some-very-long-branch-name".into());
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        // Read just the sidebar columns (the default left sidebar is 26 wide); the
        // full name can appear untruncated in the wider status/tab chrome.
        let buf = term.backend().buffer();
        let sidebar: String = (0..buf.area.height)
            .flat_map(|r| (0..26).map(move |c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" ")))
            .collect();
        assert!(sidebar.contains('…'), "an over-long name shows an ellipsis");
        assert!(
            !sidebar.contains(long),
            "the full over-long name is never rendered in the sidebar"
        );
    }

    #[test]
    fn osc7501_program_reporter_has_display_row_without_agent_capabilities() {
        let _env = crate::persist::test_env("osc7501-sidebar-program");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let pane = app.layout().focus;
        let mut store = crate::terminal::program_status::ProgramStatusStore::default();
        store.apply(
            crate::terminal::program_status::parse_report(b"state=working:app=cargo:progress=40")
                .unwrap(),
        );
        app.status.get_mut(&pane).unwrap().agent = "zsh".into();
        app.sync_program_status(pane, store);
        app.status.get_mut(&pane).unwrap().state = crate::ui::theme::State::Working;
        app.status.get_mut(&pane).unwrap().state_source = "program_status";
        assert!(!app.is_agent_pane(pane));
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(buffer_contains(&term, "cargo · 40%"));
        assert!(app
            .active_frame
            .agent_rects
            .iter()
            .any(|(id, _)| *id == pane));
    }

    #[test]
    fn dock_headers_keep_native_controls_without_query_buttons() {
        let _env = crate::persist::test_env("dock-header-no-query-buttons");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        let theme = app.theme.clone();
        for width in [8, 16, 26, 48] {
            let area = Rect::new(0, 0, width, 12);
            for dock in 0..4 {
                let mut buffer = ratatui::buffer::Buffer::empty(area);
                let mut target = crate::ui::RenderTarget::new(&mut buffer, area);
                let mut geom = crate::ui::FrameGeometry::default();
                let mut feedback = crate::ui::frame_geometry::ViewportFeedback::from_app(&app);
                match dock {
                    0 => {
                        super::draw_workspaces_dock(
                            &mut target,
                            area,
                            &app,
                            &mut geom,
                            &mut feedback,
                            &theme,
                        );
                    }
                    1 => {
                        super::draw_agents_dock(
                            &mut target,
                            area,
                            &app,
                            &mut geom,
                            &mut feedback,
                            &theme,
                        );
                    }
                    mode => {
                        app.files_mode = if mode == 2 {
                            crate::diff::FilesMode::Files
                        } else {
                            crate::diff::FilesMode::Diff
                        };
                        crate::ui::files::draw_files_dock(
                            &mut target,
                            area,
                            &app,
                            &mut geom,
                            &mut feedback,
                            &theme,
                        );
                    }
                }
                let header: String = (0..width).map(|x| buffer[(x, 0)].symbol()).collect();
                assert!(
                    !header.contains('/') && !header.contains('\\'),
                    "dock {dock} width {width}: {header}"
                );
                if dock == 0 && width >= 16 {
                    assert!(header.contains('+'));
                }
                if dock == 1 && width >= 26 {
                    assert!(header.contains("All") && header.contains("Active"));
                }
            }
        }
    }

    #[test]
    fn dock_text_filter_renders_in_a_short_dock_and_clears_by_mouse() {
        let _env = crate::persist::test_env("dock-text-filter-geometry");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.server_mode = true;
        app.sidebars.left.docks = vec![crate::app::DockKind::Workspaces];
        app.workspaces[0].name = "alpha".into();
        app.workspaces[0].cwd = std::path::PathBuf::from("/tmp/alpha");
        app.workspaces[0].branch = None;
        app.run_cmd(crate::app::Cmd::FocusWorkspaces);
        app.workspace_query.begin();
        app.workspace_query.append("zzzqqq");
        app.workspace_query.commit();
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(
            buffer_contains(&term, "no matches"),
            "rows {:?}",
            app.filtered_workspace_rows()
        );
        let clear = app
            .active_frame
            .workspace_clear_rect
            .expect("clear control");
        app.handle_event(crate::event::AppEvent::Mouse(
            ratatui::crossterm::event::MouseEvent {
                kind: ratatui::crossterm::event::MouseEventKind::Down(
                    ratatui::crossterm::event::MouseButton::Left,
                ),
                column: clear.x,
                row: clear.y,
                modifiers: ratatui::crossterm::event::KeyModifiers::NONE,
            },
        ));
        assert!(!app.workspace_query.active());
        let mut tiny = App::new(16, 5, std::sync::mpsc::channel().0).unwrap();
        tiny.workspace_query.begin();
        tiny.workspace_query.append("alpha");
        let mut tiny_term = Terminal::new(TestBackend::new(16, 5)).unwrap();
        tiny_term
            .draw(|f| crate::ui::render(f, &mut tiny))
            .expect("a very short dock does not panic");
    }

    // The focused agent's "project · =pane" line sits on the selection
    // background, so it must use the same readable colour the workspaces dock
    // gives its path row. Pinned to `overlay0` it was almost invisible on green.
    #[test]
    fn focused_agent_meta_line_is_readable() {
        let _env = crate::persist::test_env("agent-meta-colour");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        // Shell titles and checkout-name truncation are outside this color fixture.
        app.config.layout.agent_title = false;
        app.workspaces[0].name = "fixture".into();
        let id = app.layout().focus;
        app.workspaces[0].name = "proj".into();
        app.status.get_mut(&id).unwrap().agent = "claude".into();
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        let t = crate::ui::theme::by_name(&app.config.theme);
        let meta = fg_of_row(&term, &format!("· ={}", id.0)).expect("the agent meta row is drawn");
        assert_eq!(
            meta, t.subtext0,
            "the focused agent's meta line must match the workspace path colour"
        );
        assert_ne!(
            meta, t.overlay0,
            "overlay0 is unreadable on the selection bg"
        );
    }

    #[test]
    fn agent_state_icons_keep_the_label_aligned() {
        use crate::ui::theme::State;
        let _env = crate::persist::test_env("agent-icon-align");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let id = app.layout().focus;
        app.status.get_mut(&id).unwrap().agent = "claude".into();
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

        // Where the label lands for each state.
        let mut columns = Vec::new();
        for st in [State::Idle, State::Blocked, State::Working, State::Done] {
            app.status.get_mut(&id).unwrap().state = st;
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
            let cols = label_columns(&term, st.label());
            assert!(!cols.is_empty(), "the {st:?} row should be drawn");
            columns.extend(cols);
        }

        let distinct: std::collections::HashSet<u16> = columns.iter().copied().collect();
        assert_eq!(
            distinct.len(),
            1,
            "every state icon must leave the label in the same column, got {distinct:?}"
        );
    }

    #[test]
    fn agents_all_active_toggle_filters_history() {
        // Isolate config so a concurrent test's saved sidebar layout can't leak in
        // via the shared `LUVUS_HOME` env var (fresh temp → default docks).
        let _env = crate::persist::test_env("agents");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        // One resumable session in the on-disk history (no live agents by default).
        app.resumable = vec![crate::agent::SessionInfo {
            agent: "claude".into(),
            session_id: "abc".into(),
            cwd: std::path::PathBuf::from("/tmp/proj"),
            updated: std::time::SystemTime::UNIX_EPOCH,
        }];
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

        // Default = All: retained sessions remain visible after a fresh start or
        // snapshot restore, so history never appears to have been lost.
        assert!(!app.agents_active_only);
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert_eq!(
            app.active_frame.agents_filter_rects.len(),
            2,
            "All/Active toggle drawn"
        );
        assert!(buffer_contains(&term, "Active"), "toggle label present");
        assert!(
            buffer_contains(&term, "resume"),
            "All default shows session history"
        );

        // Clicking Active resets the filtered list and persists the choice.
        app.agents_scroll = 7;
        let active = app
            .active_frame
            .agents_filter_rects
            .iter()
            .find(|(active, _)| *active)
            .map(|(_, rect)| *rect)
            .expect("Active filter target");
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: active.x,
            row: active.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(app.agents_active_only);
        assert_eq!(app.agents_scroll, 0);
        app.flush_config_for_test(&_rx);
        assert!(crate::config::load().agents_active_only);
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(
            !buffer_contains(&term, "resume"),
            "Active hides session history"
        );

        // Clicking the selected choice is a true no-op, including its scroll.
        app.agents_scroll = 5;
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: active.x,
            row: active.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.agents_scroll, 5);

        // All follows the same path and restores resumable history.
        let all = app
            .active_frame
            .agents_filter_rects
            .iter()
            .find(|(active, _)| !*active)
            .map(|(_, rect)| *rect)
            .expect("All filter target");
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: all.x,
            row: all.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(!app.agents_active_only);
        assert_eq!(app.agents_scroll, 0);
        app.flush_config_for_test(&_rx);
        assert!(!crate::config::load().agents_active_only);
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(buffer_contains(&term, "resume"));
    }

    #[test]
    fn agents_workspace_scope_filters_both_row_kinds_and_keeps_attention_global() {
        let _env = crate::persist::test_env("agents-workspace-scope");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

        // One workspace starts unscoped; scope remains available through the
        // prefix command and every agent/session row menu.
        assert!(!app.agents_this_workspace);
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        let first_pane = app.layout().focus;
        app.status.get_mut(&first_pane).unwrap().agent = "claude".into();
        let first_root = crate::persist::config_dir().join("parent-project");
        std::fs::create_dir_all(&first_root).unwrap();
        app.workspaces[0].cwd = first_root.clone();
        let second_root = first_root.join("nested-project");
        std::fs::create_dir_all(&second_root).unwrap();
        assert!(app.create_workspace_at(second_root.clone()));
        let second_pane = app.layout().focus;
        app.status.get_mut(&second_pane).unwrap().agent = "codex".into();
        assert_eq!(app.active_ws, 1);

        let first_workspace = app.workspaces[0].id.clone();
        let second_workspace = app.workspaces[1].id.clone();
        for (name, agent_id, workspace_id) in [
            ("first schedule", "agent-first", first_workspace),
            ("second schedule", "agent-second", second_workspace),
        ] {
            app.automation
                .create(
                    crate::automation::CreateAutomation {
                        name: name.into(),
                        enabled: true,
                        trigger: crate::automation::Trigger::Once { at_utc: 100 },
                        target: crate::automation::AutomationTarget::NewWorker,
                        task: crate::automation::TaskTemplate {
                            title: name.into(),
                            prompt: "run the scheduled task".into(),
                            agent_id: agent_id.into(),
                            workspace_id,
                            mode: crate::orch::TaskWorkerMode::Workspace,
                            access: crate::automation::AutomationAccess::Workspace,
                            paths: vec![],
                            gate: None,
                        },
                        policy: crate::automation::AutomationPolicy::default(),
                    },
                    None,
                    1,
                )
                .unwrap();
        }

        app.resumable = vec![
            crate::agent::SessionInfo {
                agent: "kimi".into(),
                session_id: "second-history".into(),
                cwd: second_root.join("nested"),
                updated: std::time::SystemTime::UNIX_EPOCH,
            },
            crate::agent::SessionInfo {
                agent: "hermes".into(),
                session_id: "first-history".into(),
                cwd: first_root.join("nested"),
                updated: std::time::SystemTime::UNIX_EPOCH,
            },
        ];

        // All workspaces is the default. Workspace scope is not a third member
        // of the All/Active segmented control and consumes no extra row.
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert_eq!(app.active_frame.agents_filter_rects.len(), 2);
        assert!(!buffer_contains(&term, "Here"));
        for visible in ["claude", "codex", "kimi", "hermes"] {
            assert!(
                buffer_contains(&term, visible),
                "{visible} is initially visible"
            );
        }
        assert_eq!(
            app.active_frame.automation_rects.len(),
            2,
            "unscoped dock shows schedules from both workspaces"
        );

        app.agents_scroll = 4;
        app.open_agent_menu(crate::app::AgentTarget::Live(second_pane), 0, 0);
        app.agent_menu_action(crate::app::AgentMenuItem::ToggleWorkspaceScope);
        assert!(app.agents_this_workspace);
        assert!(!app.agents_active_only, "scope is independent of lifecycle");
        assert_eq!(app.agents_scroll, 0);
        app.flush_config_for_test(&_rx);
        assert!(crate::config::load().agents_this_workspace);

        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(buffer_contains(&term, "codex"));
        assert!(buffer_contains(&term, "kimi"));
        assert!(!buffer_contains(&term, "claude"));
        assert!(!buffer_contains(&term, "hermes"));
        assert_eq!(
            app.active_frame
                .automation_rects
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            vec!["a2"],
            "workspace scope also filters scheduled automation rows"
        );
        assert!(app.active_frame.agents_elsewhere_rect.is_none());

        // Lifecycle remains an independent second axis: Active hides the local
        // resumable row but leaves workspace scope selected.
        assert!(app.set_agents_filter(true));
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(app.agents_this_workspace);
        assert!(buffer_contains(&term, "codex"));
        assert!(!buffer_contains(&term, "kimi"));
        assert!(app.set_agents_filter(false));

        // A hidden blocked row still participates in global attention. The one
        // overflow line names the count and targets a pane the scope actually hid.
        app.status.get_mut(&first_pane).unwrap().state = crate::ui::theme::State::Blocked;
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(buffer_contains(&term, "1 blocked in other"));
        let (target, overflow) = app
            .active_frame
            .agents_elsewhere_rect
            .expect("attention overflow");
        assert_eq!(target, first_pane);
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: overflow.x,
            row: overflow.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.layout().focus, first_pane);
        assert!(
            app.agents_this_workspace,
            "jump does not silently widen the list"
        );

        // With one workspace, persisted scope still applies to resumable
        // history under that workspace root.
        app.workspaces.truncate(1);
        app.active_ws = 0;
        assert!(app.agents_this_workspace);
        assert!(app.agents_scope_active());
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(buffer_contains(&term, "hermes"));
        assert!(
            buffer_contains(&term, "kimi"),
            "after the nested workspace closes, its cwd belongs to the parent"
        );
        assert_eq!(
            app.active_frame
                .automation_rects
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            vec!["a1"],
            "closed-workspace schedules do not leak into the remaining scope"
        );
    }

    #[test]
    fn agent_title_shows_module_title_not_alias() {
        let _env = crate::persist::test_env("agent-module-title");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.config.layout.agent_title = true;
        let id = app.layout().focus;
        {
            let status = app.status.get_mut(&id).unwrap();
            status.agent = "pi".into();
            status.agent_session = Some(crate::app::AgentSession {
                agent: "pi".into(),
                session_id: "sess-1".into(),
            });
        }
        app.agent_names.insert("chezmoi".into(), id);
        assert!(app.set_agent_row_title_for_session(
            "pi".into(),
            "sess-1".into(),
            Some("Ship desktop".into()),
        ));
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(
            buffer_contains(&term, "Ship desktop"),
            "idle live rows show the module-provided session title"
        );
        assert!(
            !buffer_contains(&term, "=chezmoi"),
            "a Luvus pane alias must not stand in for the session title"
        );
    }

    #[test]
    fn agent_title_prefers_authoritative_osc7501_title_over_stale_shell_title() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::program_status::{parse_report, ProgramStatusStore};
        use crate::terminal::vt::{create_engine, VtEngineKind};

        let _env = crate::persist::test_env("agent-osc7501-title");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.config.layout.agent_title = true;
        let id = app.layout().focus;
        app.status.get_mut(&id).unwrap().agent = "antigravity".into();
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        // Simulate a shell precmd OSC 2 title left over before agy launched.
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]2;stale-shell-precmd-title\x07");
        app.panes.get_mut(&id).unwrap().engine = engine;

        let mut store = ProgramStatusStore::default();
        // "Fix agy title" -> Rml4IGFneSB0aXRsZQ==
        store.apply(parse_report(b"state=working:app=agy:title=Rml4IGFneSB0aXRsZQ==").unwrap());
        app.sync_program_status(id, store);
        app.status.get_mut(&id).unwrap().state_source = "program_status";

        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(
            buffer_contains(&term, "antigravity"),
            "recognized agent row displays its canonical agent name"
        );
        assert!(
            buffer_contains(&term, "Fix agy title"),
            "authoritative OSC 7501 title overrides stale shell OSC 2 title in AGENTS"
        );
        assert!(
            !buffer_contains(&term, "stale-shell-precmd-title"),
            "stale shell OSC 2 title must not shadow the live OSC 7501 title"
        );
    }

    #[test]
    fn resumable_rows_show_module_session_title() {
        let _env = crate::persist::test_env("resumable-module-title");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.config.layout.agent_title = true;
        app.agents_active_only = false;
        app.resumable = vec![crate::agent::SessionInfo {
            agent: "pi".into(),
            session_id: "sess-closed".into(),
            cwd: std::path::PathBuf::from("/tmp/proj"),
            updated: std::time::SystemTime::UNIX_EPOCH,
        }];
        assert!(app.set_agent_row_title_for_session(
            "pi".into(),
            "sess-closed".into(),
            Some("Closed session name".into()),
        ));
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(buffer_contains(&term, "resume"));
        assert!(
            buffer_contains(&term, "Closed session name"),
            "All history rows show the module-provided title"
        );
    }
}

#[cfg(test)]
mod chrome_colour_tests {
    use crate::app::{App, Side};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    /// The sidebar's rules belong to the same colour family as a pane frame, so a
    /// theme that tints its borders (quattro-rally gold, matrix green) tints these
    /// too instead of leaving cold grey lines in a warm palette.
    ///
    /// Asserted against the theme's own values rather than literal hexes, so it
    /// holds for every palette and cannot rot when one is retuned.
    #[test]
    fn sidebar_rules_follow_the_theme_border() {
        let _env = crate::persist::test_env("side-rules");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.theme = crate::ui::theme::by_name("quattro-rally");
        let t = app.theme.clone();
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        let seam_x = app.sidebars.left.width.saturating_sub(1);
        let divider_y = (0..40u16)
            .find(|y| term.backend().buffer().cell((5, *y)).map(|c| c.symbol()) == Some("─"))
            .expect("a dock divider is drawn");

        // The dock separator uses `border`.
        assert_eq!(
            term.backend().buffer().cell((5, divider_y)).unwrap().fg,
            t.border,
            "the dock divider is drawn in the theme's border colour"
        );

        // At rest the seam stays `surface0`: most palettes put it *below* the
        // sidebar background, so the edge reads as a groove, not a drawn line.
        let seam =
            |term: &Terminal<TestBackend>| term.backend().buffer().cell((seam_x, 10)).unwrap().fg;
        assert_eq!(seam(&term), t.surface0, "the resting seam is a groove");

        // Hovered, it lights up in `border_focus`, like a focused pane frame.
        app.hover = Some((seam_x, 10));
        app.hover_sidebar = Some(Side::Left);
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert_eq!(
            seam(&term),
            t.border_focus,
            "the hovered resize seam uses the focus border colour"
        );
    }
}

/// Module dock rows with a `tone` or `spans` (docs: *Writing a Module*, dock
/// field table). Rendered through the real sidebar so the colours below are
/// what a module author sees, not what a helper returns.
#[cfg(test)]
mod dock_tone_tests {
    use crate::app::{App, DockRow, DockSpan, Side};
    use ratatui::{backend::TestBackend, style::Color, Terminal};

    fn row(text: &str, tone: Option<&str>, spans: &[(&str, Option<&str>)]) -> DockRow {
        DockRow {
            text: text.into(),
            dot: None,
            tone: tone.map(Into::into),
            spans: spans
                .iter()
                .map(|(text, tone)| DockSpan {
                    text: (*text).into(),
                    tone: tone.map(Into::into),
                })
                .collect(),
            action: Some("noop".into()),
            value: None,
            menu: Vec::new(),
        }
    }

    fn render(app: &mut App) -> Terminal<TestBackend> {
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|frame| crate::ui::render(frame, app)).unwrap();
        term
    }

    /// The `TestEnv` comes back with the app so `$LUVUS_HOME` stays isolated
    /// for the whole test body, not just this call.
    fn app_with_rows(
        name: &str,
        rows: Vec<DockRow>,
    ) -> (crate::persist::TestEnv, App, Terminal<TestBackend>) {
        let env = crate::persist::test_env(name);
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.push_module_dock("mod:quota", Some("QUOTA".into()), Side::Left, rows);
        assert_eq!(
            app.sidebars
                .side_of(&crate::app::DockKind::Module("mod:quota".into())),
            Some(Side::Left),
            "the dock mounted, so its rows are on screen"
        );
        let term = render(&mut app);
        (env, app, term)
    }

    /// Where `needle` starts in the buffer, compared cell by cell so a
    /// multi-byte glyph such as `━` counts as one column (a byte offset from
    /// `str::find` would land on the wrong cell).
    fn locate(term: &Terminal<TestBackend>, needle: &str) -> Option<(u16, u16)> {
        let buf = term.backend().buffer();
        let want: Vec<String> = needle.chars().map(|c| c.to_string()).collect();
        for r in 0..buf.area.height {
            let syms: Vec<&str> = (0..buf.area.width)
                .map(|c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
                .collect();
            for start in 0..=syms.len().saturating_sub(want.len()) {
                if want.iter().enumerate().all(|(i, w)| syms[start + i] == w) {
                    return Some((start as u16, r));
                }
            }
        }
        None
    }

    fn fg_at(term: &Terminal<TestBackend>, needle: &str) -> Color {
        let (x, y) = locate(term, needle).unwrap_or_else(|| panic!("{needle:?} is on screen"));
        term.backend().buffer().cell((x, y)).unwrap().fg
    }

    #[test]
    fn row_tone_colours_the_text_and_untoned_rows_keep_the_default() {
        let (_env, app, term) = app_with_rows(
            "dock-tone-row",
            vec![
                row("session 72%", Some("success"), &[]),
                row("plain row", None, &[]),
                row("typo row", Some("reddish"), &[]),
            ],
        );
        let t = &app.theme;
        assert_eq!(
            fg_at(&term, "session 72%"),
            t.mint,
            "success is the theme's mint"
        );
        assert_eq!(
            fg_at(&term, "plain row"),
            t.subtext1,
            "no tone: exactly as before"
        );
        assert_eq!(
            fg_at(&term, "typo row"),
            t.subtext1,
            "an unknown tone falls back to the default instead of failing"
        );
    }

    #[test]
    fn spans_take_their_own_tone_or_inherit_the_rows() {
        let (_env, app, term) = app_with_rows(
            "dock-tone-spans",
            vec![
                row(
                    "week [xx] 41%",
                    Some("warning"),
                    &[
                        ("week ", None),
                        ("[", Some("muted")),
                        ("xx", Some("success")),
                        ("] 41%", None),
                    ],
                ),
                row("day [yy]", None, &[("day ", None), ("[yy]", Some("error"))]),
            ],
        );
        let t = &app.theme;
        assert_eq!(
            fg_at(&term, "week"),
            t.amber,
            "no span tone: the row's warning"
        );
        assert_eq!(fg_at(&term, "[xx"), t.overlay0, "muted span");
        assert_eq!(fg_at(&term, "xx]"), t.mint, "success span");
        assert_eq!(
            fg_at(&term, "] 41%"),
            t.amber,
            "tail inherits the row again"
        );
        assert_eq!(
            fg_at(&term, "day"),
            t.subtext1,
            "no row tone either: the default"
        );
        assert_eq!(fg_at(&term, "[yy]"), t.coral, "error span");
    }

    #[test]
    fn spans_truncate_as_one_line_with_a_trailing_ellipsis() {
        // Learn the dock's text budget from the rect a clickable row records:
        // the text starts two columns in and the dock keeps a one-column gutter.
        let (_env, mut app, _term) =
            app_with_rows("dock-tone-trunc", vec![row("probe", None, &[])]);
        let rect = app.active_frame.module_dock_rects[0].2;
        let budget = rect.width as usize - 3;
        assert!(budget > 8, "sidebar wide enough for the cases below");
        let text_x = rect.x + 2;
        let last_x = text_x + budget as u16 - 1;

        let fill = "a".repeat(budget);
        app.push_module_dock(
            "mod:quota",
            Some("QUOTA".into()),
            Side::Left,
            vec![
                // Bar exactly fills the dock, then a number that cannot fit.
                row(
                    "over",
                    None,
                    &[(fill.as_str(), Some("success")), ("72%", Some("error"))],
                ),
                // Exactly fits: no ellipsis, nothing dropped.
                row(
                    "exact",
                    None,
                    &[
                        ("b".repeat(budget - 3).as_str(), None),
                        ("41%", Some("error")),
                    ],
                ),
                // A single span wider than the dock.
                row(
                    "wide",
                    None,
                    &[("c".repeat(budget + 5).as_str(), Some("warning"))],
                ),
            ],
        );
        let term = render(&mut app);
        let buf = term.backend().buffer();
        let t = &app.theme;

        assert!(
            locate(&term, "72%").is_none(),
            "the tail that cannot fit is dropped"
        );
        let (_, y) = locate(&term, "aaaa").expect("the bar row is on screen");
        assert_eq!(
            buf.cell((last_x, y)).unwrap().symbol(),
            "…",
            "the last column is the ellipsis"
        );
        assert_eq!(
            buf.cell((last_x - 1, y)).unwrap().symbol(),
            "a",
            "the bar runs right up to it"
        );
        assert_eq!(
            buf.cell((last_x, y)).unwrap().fg,
            t.mint,
            "the ellipsis takes the cut span's colour"
        );
        let after = buf.cell((last_x + 1, y)).unwrap().symbol();
        assert!(
            !matches!(after, "a" | "7" | "…"),
            "nothing spills past the dock into the border column, got {after:?}"
        );

        let (_, y) = locate(&term, "41%").expect("an exact fit keeps its tail");
        assert_eq!(
            buf.cell((last_x, y)).unwrap().symbol(),
            "%",
            "no ellipsis when it fits"
        );
        assert_eq!(buf.cell((last_x - 2, y)).unwrap().fg, t.coral);

        let (_, y) = locate(&term, "cccc").expect("the wide row is on screen");
        assert_eq!(buf.cell((last_x, y)).unwrap().symbol(), "…");
        assert_eq!(buf.cell((last_x, y)).unwrap().fg, t.amber);
    }

    /// A two-column glyph that does not fit at the edge ends the line. The
    /// spans after it must not slide left into its place, or the row would
    /// read as a different value than the module pushed.
    #[test]
    fn a_wide_glyph_at_the_edge_ends_the_line_instead_of_being_skipped() {
        let (_env, mut app, _term) = app_with_rows("dock-tone-wide", vec![row("probe", None, &[])]);
        let rect = app.active_frame.module_dock_rects[0].2;
        let budget = rect.width as usize - 3;
        let text_x = rect.x + 2;

        // Two narrow columns are left for the ellipsis and the glyph: the
        // glyph needs two on its own, so it is dropped, and so is "Q9".
        let lead = "d".repeat(budget - 2);
        app.push_module_dock(
            "mod:quota",
            Some("QUOTA".into()),
            Side::Left,
            vec![row(
                "wide",
                None,
                &[(lead.as_str(), None), ("日", Some("error")), ("Q9", None)],
            )],
        );
        let term = render(&mut app);
        let buf = term.backend().buffer();
        let t = &app.theme;

        let (_, y) = locate(&term, "dddd").expect("the row is on screen");
        assert!(
            locate(&term, "日").is_none(),
            "the glyph that did not fit is not drawn"
        );
        assert!(
            locate(&term, "Q9").is_none(),
            "nothing after it slides into its place"
        );
        let ell_x = text_x + (budget - 2) as u16;
        assert_eq!(
            buf.cell((ell_x, y)).unwrap().symbol(),
            "…",
            "the ellipsis follows the last drawn span"
        );
        assert_eq!(
            buf.cell((ell_x, y)).unwrap().fg,
            t.subtext1,
            "the ellipsis takes the colour of a span that was drawn, not the dropped one"
        );
    }
}
