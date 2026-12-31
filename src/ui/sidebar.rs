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
    app: &mut App,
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
        Side::Left => draw_left_chrome(f, area, app, t),
        Side::Right => draw_right_chrome(f, area, app, t),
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
    app.dock_dividers.retain(|(s, _, _)| *s != side);
    for (i, &dy) in dividers.iter().enumerate() {
        draw_dock_divider(f, body, dy, t);
        app.dock_dividers.push((side, i, dy));
    }

    let mut ws_rects = Vec::new();
    let mut agent_rects = Vec::new();
    let mut automation_rects = Vec::new();
    let mut session_rects = Vec::new();
    let mut new_ws_rect = None;
    for (kind, slot) in docks.iter().zip(slots) {
        match kind {
            DockKind::Workspaces => {
                let (w, n) = draw_workspaces_dock(f, slot, app, t);
                ws_rects = w;
                new_ws_rect = n;
            }
            DockKind::Agents => {
                let (a, scheduled, s) = draw_agents_dock(f, slot, app, t);
                agent_rects = a;
                automation_rects = scheduled;
                session_rects = s;
            }
            DockKind::Files => super::files::draw_files_dock(f, slot, app, t),
            DockKind::Module(id) => draw_module_dock(f, slot, id, app, t),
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
fn draw_left_chrome(f: &mut RenderTarget, area: Rect, app: &mut App, t: &Theme) {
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
    app.sidebar_toggle_rect = Some(toggle);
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
    draw_named_session_button(f, area.y, session_x, menu.x, app, t);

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
    app.settings_icon_rect = Some(menu);
}

/// The right sidebar's chrome: just a `»` collapse chevron at its top-right (no
/// brand or Menu — those live on the left). Sets `right_sidebar_toggle_rect`.
fn draw_right_chrome(f: &mut RenderTarget, area: Rect, app: &mut App, t: &Theme) {
    let hover = app.hover;
    let over = |rc: Rect| {
        hover.is_some_and(|(c, r)| c >= rc.x && c < rc.right() && r >= rc.y && r < rc.bottom())
    };
    // The `»` collapse sits on the top row (aligned with the tab bar) at the
    // right edge — the row + column the tab-bar's `«` reopen uses when the right
    // sidebar is hidden, so toggling never makes the control jump.
    let toggle = Rect::new(area.right().saturating_sub(3), area.y, 3.min(area.width), 1);
    app.right_sidebar_toggle_rect = Some(toggle);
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
    if app.settings_icon_rect.is_none() {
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
            app.settings_icon_rect = Some(menu);
            draw_named_session_button(f, area.y, menu.right().saturating_add(1), toggle.x, app, t);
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
    app: &mut App,
    t: &Theme,
) {
    let available = right.saturating_sub(x);
    let slot = Rect::new(x, y, available, 1);
    app.named_session_slot_rect = (app.server_mode && slot.width > 0).then_some(slot);
    if app.client_shell_owns_session_chrome {
        // The machine-aware client owns this complete interval. A remote
        // endpoint must contribute neither session pixels nor a live hit
        // target, regardless of the length of its backing session name.
        app.named_session_button_rect = None;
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
    app.named_session_button_rect = (app.server_mode && rect.width > 0).then_some(rect);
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
    app: &mut App,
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
        app.client_shell_dock_rect = Some(area);
        if app.client_shell_owns_workspaces {
            // Preserve native keyboard paging and menu anchoring even though
            // endpoint grouping is painted by the thin client.
            app.workspaces_area = area;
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
    app.workspace_clear_rect = None;
    app.workspace_clear_is_search = false;
    let shown = visible_dock_query(&app.workspace_search, &app.workspace_query);
    let query_rows = u16::from(shown.is_some() && area.height > DOCK_HEADER_ROWS);
    if area.height > DOCK_HEADER_ROWS {
        if let Some((search, query)) = shown {
            let status = if search && app.workspace_search_miss {
                format!(" {}", app.catalog.dock_no_matches)
            } else {
                String::new()
            };
            app.workspace_clear_is_search = search;
            app.workspace_clear_rect = draw_dock_query(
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
    let order = app.filtered_workspace_rows();
    app.align_workspace_cursor(&order);
    let ntotal = order.len();
    // A machine-aware display client owns only the endpoint labels. The server
    // still owns the Workspaces layout and appends a bounded client projection
    // to this list, so remote endpoints share its row height and Show Paths
    // behavior without receiving the owner-local machine catalog.
    let endpoint_count = if app.client_shell_dock_rect.is_none() {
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
        if app.workspace_cursor < app.workspaces_scroll {
            app.workspaces_scroll = app.workspace_cursor;
        } else if ncap > 0 && app.workspace_cursor >= app.workspaces_scroll + ncap {
            app.workspaces_scroll = app.workspace_cursor + 1 - ncap;
        }
    } else if app.active_ws != app.last_active_ws_shown {
        if let Some(active_pos) = active_pos {
            if active_pos < app.workspaces_scroll {
                app.workspaces_scroll = active_pos;
            } else if ncap > 0 && active_pos >= app.workspaces_scroll + ncap {
                app.workspaces_scroll = active_pos + 1 - ncap;
            }
        }
        app.last_active_ws_shown = app.active_ws;
    }
    app.workspaces_scroll = app.workspaces_scroll.min(ntotal.saturating_sub(ncap));
    let nscroll = app.workspaces_scroll;
    let visible = order
        .into_iter()
        .skip(nscroll)
        .take(ncap)
        .collect::<Vec<_>>();
    let workspace_rows = u16::try_from(visible.len())
        .unwrap_or(u16::MAX)
        .saturating_mul(row_stride);
    app.workspaces_area = Rect::new(area.x, workspace_top, area.width, workspace_rows);
    let no_matches = visible.is_empty();
    for (vi, (i, is_member)) in visible.into_iter().enumerate() {
        let y = workspace_top + vi as u16 * row_stride;
        let active = i == app.active_ws;
        let selected = keyboard_focused
            && nscroll + vi == app.workspace_cursor
            && app.workspace_row_selected(i);
        app.workspace_hit_ids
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
        app.client_shell_dock_rect = Some(Rect::new(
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
fn draw_agents_dock(f: &mut RenderTarget, area: Rect, app: &mut App, t: &Theme) -> AgentHits {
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
    app.agents_filter_rects.clear();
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
            app.agents_filter_rects.push((val, rect));
            x = x.saturating_add(w);
        }
    }
    app.agent_clear_rect = None;
    app.agent_clear_is_search = false;
    let shown = visible_dock_query(&app.agent_search, &app.agent_query);
    let show_query = shown.is_some() && area.height > DOCK_HEADER_ROWS;
    if show_query {
        if let Some((search, query)) = shown {
            let status = if search && app.agent_search_miss {
                format!(" {}", app.catalog.dock_no_matches)
            } else {
                String::new()
            };
            app.agent_clear_is_search = search;
            app.agent_clear_rect = draw_dock_query(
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
    app.agents_area = Rect::new(area.x, alist_top, area.width, arows);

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
    if app.agent_query.active() {
        // Paint the keyboard projection, including its order. Elsewhere stays
        // outside the scrolled rows so blocked attention is not filtered away.
        let projected = app.filtered_agent_targets();
        app.align_agent_cursor(&projected);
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
    app.agent_cursor = app.agent_cursor.min(keyboard_total.saturating_sub(1));
    app.agents_elsewhere_rect = None;
    let acap = list_capacity(arows.saturating_sub(u16::from(has_elsewhere)), row_stride);
    if keyboard_focused && app.agent_cursor < atotal {
        if app.agent_cursor < app.agents_scroll {
            app.agents_scroll = app.agent_cursor;
        } else if acap > 0 && app.agent_cursor >= app.agents_scroll + acap {
            app.agents_scroll = app.agent_cursor + 1 - acap;
        }
    }
    app.agents_scroll = app.agents_scroll.min(atotal.saturating_sub(acap));
    let ascroll = app.agents_scroll;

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
            let mut selected = keyboard_focused && app.agent_cursor == k;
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
                app.session_hit_ids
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
            app.agents_elsewhere_rect =
                Some((blocked_elsewhere[0], Rect::new(area.x, y, area.width, 1)));
            if keyboard_focused
                && app.agent_cursor == atotal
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
/// are recorded in `app.module_dock_rects` so a click can invoke it. `area` is
/// the dock slot; header on `area.y`, rows below (one row each).
fn draw_module_dock(f: &mut RenderTarget, area: Rect, id: &str, app: &mut App, t: &Theme) {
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
            app.module_dock_rects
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
mod tests;

#[cfg(test)]
mod chrome_colour_tests;

/// Module dock rows with a `tone` or `spans` (docs: *Writing a Module*, dock
/// field table). Rendered through the real sidebar so the colours below are
/// what a module author sees, not what a helper returns.
#[cfg(test)]
mod dock_tone_tests;
