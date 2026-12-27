//! Pane content: the terminal grid blit, the lone-pane header bar, and the
//! dot+path+close title drawn onto each split pane's top border.

use super::*;

/// Resolve one terminal pane title for both the lone-pane header and split-pane
/// border renderers. The pane's explicit name wins; otherwise its stable
/// lifetime ID remains visible and addressable. Path visibility is a separate
/// presentation choice shared by both renderers.
fn terminal_pane_title(app: &App, id: PaneId, cwd: &Path, max_width: u16) -> String {
    let identity = app
        .agent_name_for(id)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("p{}", id.0));
    let max_width = max_width as usize;
    if !app.config.layout.pane_title_path {
        return truncate(&identity, max_width);
    }

    const SEPARATOR: &str = " · ";
    let identity_width = display_width(&identity);
    let separator_width = display_width(SEPARATOR);
    if identity_width.saturating_add(separator_width) >= max_width {
        return truncate(&identity, max_width);
    }

    let path_width = max_width - identity_width - separator_width;
    let path = short_path(cwd, path_width.min(u16::MAX as usize) as u16);
    truncate(&format!("{identity}{SEPARATOR}{path}"), max_width)
}

/// Draw the dot + pane identity (+ ✕ for the focused pane) as a title ON each
/// pane's top border row, after the borders are drawn, so it lands on the tab
/// bar edge.
pub(super) fn draw_pane_titles(
    f: &mut RenderTarget,
    rects: &[(PaneId, Rect)],
    focus: PaneId,
    app: &App,
    t: &Theme,
) -> Vec<(PaneId, Rect)> {
    let mut title_rects = Vec::new();
    for (id, rect) in rects {
        if rect.width < 8 || rect.height < 2 {
            continue;
        }
        // A view leaf's title is its file path + a state dot placeholder.
        if let Some(view) = app.views.get(id) {
            let focused = *id == focus;
            let bg = t.mantle;
            let inner_w = rect.width - 2;
            let btn_w = title_buttons_w(focused, rect.width);
            let title_w = inner_w.saturating_sub(btn_w);
            let (marker, name) = match view {
                crate::app::ViewKind::File(v) => (
                    "■",
                    v.path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                ),
                crate::app::ViewKind::Diff(v) => (
                    crate::diff::DIFF_GLYPH,
                    format!("DIFF · {}", v.key.display_path()),
                ),
                crate::app::ViewKind::Preview(v) => (
                    "◇",
                    format!(
                        "{} · {}",
                        v.kind.label(),
                        v.path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    ),
                ),
            };
            let path_fg = if focused { t.accent } else { t.subtext0 };
            // Plain terminal glyphs only: files use a square, DIFF uses its
            // dedicated filled triangle. Neither depends on emoji rendering.
            let dot = Span::styled(format!(" {marker} "), Style::new().fg(t.overlay1).bg(bg));
            let label: String = name
                .chars()
                .take(title_w.saturating_sub(3) as usize)
                .collect();
            let text_w = (3 + label.chars().count() as u16).min(title_w);
            let title_rect = Rect::new(rect.x + 1, rect.y, text_w, 1);
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    dot,
                    Span::styled(label, Style::new().fg(path_fg).bg(bg)),
                ])),
                title_rect,
            );
            title_rects.push((*id, title_rect));
            draw_title_buttons(f, *rect, focused, app.zoomed, title_w, bg, t);
            continue;
        }
        let Some(pane) = app.panes.get(id) else {
            continue;
        };
        let focused = *id == focus;
        let st = pane_state(app, *id);
        let path_fg = if focused { t.accent } else { t.subtext0 };
        // The top border is a thin rule now (not a filled bar), so the title
        // sits on the dark background; only the text cells are painted, leaving
        // the thin `▔` line visible on either side of the label.
        let bg = t.mantle;
        let inner_w = rect.width - 2; // inside the two corner cells
        let btn_w = title_buttons_w(focused, rect.width);
        let title_w = inner_w.saturating_sub(btn_w);
        let label = terminal_pane_title(app, *id, &pane.cwd, title_w.saturating_sub(4));
        let text_w = (3 + display_width(&label) as u16).min(title_w);
        let title = Line::from(vec![
            Span::styled(
                format!(" {} ", st.dot()),
                Style::new().fg(st.color(t)).bg(bg),
            ),
            Span::styled(label, Style::new().fg(path_fg).bg(bg)),
        ]);
        let title_rect = Rect::new(rect.x + 1, rect.y, text_w, 1);
        f.render_widget(Paragraph::new(title), title_rect);
        // Keep the title geometry so clicks focus the pane and never become an
        // accidental divider resize on a stacked layout.
        title_rects.push((*id, title_rect));
        draw_title_buttons(f, *rect, focused, app.zoomed, title_w, bg, t);
    }
    title_rects
}

/// Cells reserved on the right of a focused pane's title for its buttons: the ✕,
/// plus the ⤢ zoom toggle when the pane is wide enough for both. Must match
/// `pane_close_rect`/`pane_zoom_rect` in `ui/mod.rs`, or a tap lands off the
/// glyph.
fn title_buttons_w(focused: bool, width: u16) -> u16 {
    if !focused {
        0
    } else if width >= 12 {
        6
    } else {
        3
    }
}

/// Draw the focused pane's title buttons at the right edge: ⤢/⤡ (zoom/restore)
/// then ✕, each a 3-cell hit target aligned with the rects `ui/mod.rs` records.
fn draw_title_buttons(
    f: &mut RenderTarget,
    rect: Rect,
    focused: bool,
    zoomed: bool,
    title_w: u16,
    bg: Color,
    t: &Theme,
) {
    if !focused {
        return;
    }
    let style = Style::new().fg(t.subtext1).bg(bg).bold();
    let bx = rect.x + 1 + title_w;
    let close = |f: &mut RenderTarget, x: u16| {
        f.render_widget(
            Paragraph::new(Span::styled(" × ", style)),
            Rect::new(x, rect.y, 3, 1),
        );
    };
    if rect.width >= 12 {
        // ⤢ expands a split to fullscreen; ⤡ restores it (touch-reachable zoom).
        let zoom = if zoomed { " ⤡ " } else { " ⤢ " };
        f.render_widget(
            Paragraph::new(Span::styled(zoom, style)),
            Rect::new(bx, rect.y, 3, 1),
        );
        close(f, bx + 3);
    } else {
        close(f, bx);
    }
}

// ── panes ─────────────────────────────────────────────────────────────────

struct PaneRenderContext<'a> {
    app: &'a App,
    lone_header: bool,
    diff_source_rects: &'a mut Vec<(PaneId, usize, crate::diff::DiffSide, Rect)>,
    diff_note_rects: &'a mut Vec<(PaneId, String, Rect)>,
    preview_link_rects: &'a mut Vec<(PaneId, String, Rect)>,
    rendered_hyperlinks: &'a mut Vec<crate::app::RenderedHyperlink>,
}

const MAX_RENDERED_HYPERLINKS: usize = 256;

fn push_rendered_hyperlink(
    links: &mut Vec<crate::app::RenderedHyperlink>,
    pane: PaneId,
    x: u16,
    y: u16,
    width: u16,
    uri: &str,
) {
    if width == 0
        || uri.len() > crate::terminal::vt::MAX_TERMINAL_HYPERLINK_URI_BYTES
        || (crate::links::file_uri_path(uri).is_none() && !crate::platform::is_openable_url(uri))
    {
        return;
    }
    let end = x.saturating_add(width);
    if let Some(previous) = links.last_mut().filter(|previous| {
        previous.pane == pane && previous.y == y && previous.end == x && previous.uri == uri
    }) {
        previous.end = end;
        return;
    }
    if links.len() < MAX_RENDERED_HYPERLINKS {
        links.push(crate::app::RenderedHyperlink {
            pane,
            y,
            start: x,
            end,
            uri: uri.to_string(),
        });
    }
}

fn clip_rendered_hyperlinks(
    links: &mut Vec<crate::app::RenderedHyperlink>,
    pane: PaneId,
    cover: Rect,
) {
    if cover.is_empty() {
        return;
    }
    let mut right_halves = Vec::new();
    links.retain_mut(|link| {
        if link.pane != pane
            || link.y < cover.y
            || link.y >= cover.bottom()
            || link.end <= cover.x
            || link.start >= cover.right()
        {
            return true;
        }
        if cover.x <= link.start && cover.right() >= link.end {
            return false;
        }
        if cover.x <= link.start {
            link.start = cover.right().min(link.end);
            return link.start < link.end;
        }
        if cover.right() >= link.end {
            link.end = cover.x.max(link.start);
            return link.start < link.end;
        }

        let mut right = link.clone();
        right.start = cover.right();
        link.end = cover.x;
        right_halves.push(right);
        true
    });
    let remaining = MAX_RENDERED_HYPERLINKS.saturating_sub(links.len());
    links.extend(right_halves.into_iter().take(remaining));
}

/// Give the outer terminal an authoritative target for a plain path that Luvus
/// has already resolved during the deliberate Ctrl/Super hover scan. Without
/// this projection, terminals such as iTerm2 can reinterpret a label beginning
/// with `server/` as an HTTP address before Luvus receives the click.
///
/// This performs no IO and no grid scan on the render path. It reuses the
/// bounded spans and validated absolute path already stored in `HoverLink`.
fn project_hover_file_hyperlink(
    links: &mut Vec<crate::app::RenderedHyperlink>,
    pane: PaneId,
    content: Rect,
    hover: Option<&crate::app::HoverLink>,
) {
    let Some(hover) = hover.filter(|hover| hover.pane == pane) else {
        return;
    };
    let crate::app::LinkTarget::File { path, .. } = &hover.target else {
        return;
    };
    let Some(uri) = crate::links::file_path_uri(path) else {
        return;
    };

    for &(row, start, end) in &hover.link.spans {
        if row >= content.height {
            continue;
        }
        let start = start.min(content.width);
        let end = end.min(content.width);
        if start >= end {
            continue;
        }
        let cover = Rect::new(content.x + start, content.y + row, end - start, 1);
        // The resolved file is authoritative for these cells. Replace any stale
        // child projection rather than leaving overlapping OSC 8 targets whose
        // winner would depend on terminal implementation details.
        clip_rendered_hyperlinks(links, pane, cover);
        if links.len() >= MAX_RENDERED_HYPERLINKS
            && !links.last().is_some_and(|previous| {
                previous.pane == pane
                    && previous.y == cover.y
                    && previous.end == cover.x
                    && previous.uri == uri
            })
        {
            // The deliberate hover is the one link the user is actively asking
            // the host terminal to follow. Prefer it over the oldest passive
            // child link when a link-dense frame reaches the sparse projection
            // cap. Hover spans are appended, so removing from the front keeps
            // any earlier wrapped span of this same target intact.
            links.remove(0);
        }
        push_rendered_hyperlink(links, pane, cover.x, cover.y, cover.width, &uri);
    }
}

pub(super) fn draw_panes(
    f: &mut RenderTarget,
    rects: &[(PaneId, Rect)],
    bordered: bool,
    lone_header: bool,
    app: &mut App,
    t: &Theme,
) -> Option<(u16, u16, bool, crate::terminal::vt::CursorAppearance)> {
    let focus = app.layout().focus;
    let mut cursor = None;
    let mut diff_source_rects = Vec::new();
    let mut diff_note_rects = Vec::new();
    let mut preview_link_rects = Vec::new();
    let mut rendered_hyperlinks = Vec::new();
    {
        let mut context = PaneRenderContext {
            app,
            lone_header,
            diff_source_rects: &mut diff_source_rects,
            diff_note_rects: &mut diff_note_rects,
            preview_link_rects: &mut preview_link_rects,
            rendered_hyperlinks: &mut rendered_hyperlinks,
        };
        for (id, rect) in rects {
            if let Some(c) = draw_one_pane(f, *rect, *id, *id == focus, bordered, &mut context, t) {
                cursor = Some(c);
            }
        }
    }
    app.diff_source_rects = diff_source_rects;
    app.diff_note_rects = diff_note_rects;
    app.preview_link_rects = preview_link_rects;
    rendered_hyperlinks.sort_by_key(|link| (link.y, link.start, link.pane.0));
    app.rendered_hyperlinks = rendered_hyperlinks;
    cursor
}

/// Patch only terminal rows captured by the VT damage ledger into a retained
/// client buffer. The caller has already proved that geometry and every
/// non-terminal layer are unchanged. Any uncertainty returns `Err(())` and the
/// server immediately uses the ordinary full renderer.
pub(super) fn patch_terminal_damage(
    f: &mut RenderTarget,
    app: &App,
    content_rects: &[(PaneId, Rect)],
    snapshots: &std::collections::HashMap<PaneId, crate::terminal::vt::DamageSnapshot>,
    hyperlinks: &mut Vec<crate::app::RenderedHyperlink>,
) -> Result<(), ()> {
    let leaves = app.layout().leaves();
    if leaves.len() != content_rects.len()
        || leaves.iter().any(|id| app.views.contains_key(id))
        || leaves
            .iter()
            .any(|id| !snapshots.contains_key(id) || !app.panes.contains_key(id))
    {
        return Err(());
    }

    let theme = &app.theme;
    let focus = app.layout().focus;
    let mut cursor = None;
    for id in leaves {
        let content = content_rects
            .iter()
            .find_map(|(candidate, rect)| (*candidate == id).then_some(*rect))
            .ok_or(())?;
        let snapshot = snapshots.get(&id).ok_or(())?;
        if snapshot.kind != crate::terminal::vt::DamageKind::Partial
            || snapshot.composer_region.is_some()
            || snapshot.scroll_offset != 0
            || app
                .status
                .get(&id)
                .is_some_and(|status| status.agent == "pi")
        {
            return Err(());
        }
        // Notes for images this display cannot draw come from the full
        // renderer. A row patch would erase them, so redraw that pane fully.
        if app.config.kitty_graphics
            && !app.shown_graphics_ready()
            && app.panes.get(&id).is_some_and(|pane| {
                pane.engine
                    .lock()
                    .is_ok_and(|engine| engine.has_kitty_graphics())
            })
        {
            return Err(());
        }

        let blank = Style::new().bg(theme.mantle);
        let buffer = f.buffer_mut();
        let mut stack = [0u8; 4];
        let mut combined = String::new();
        for row in &snapshot.rows {
            if row.row >= content.height {
                continue;
            }
            let y = content.y + row.row;
            hyperlinks.retain(|link| !(link.pane == id && link.y == y));
            for x in content.x..content.x.saturating_add(content.width) {
                let cell = &mut buffer[(x, y)];
                cell.reset();
                cell.set_symbol(" ");
                cell.set_style(blank);
            }
            for cell in &row.cells {
                let style = terminal_cell_style(cell.style, theme, app.downsample);
                let symbol: &str = if cell.zero_width.is_empty() {
                    cell.character.encode_utf8(&mut stack)
                } else {
                    combined.clear();
                    combined.push(cell.character);
                    combined.extend(cell.zero_width.iter());
                    &combined
                };
                paint_terminal_cell(
                    buffer,
                    content,
                    row.row,
                    cell.column,
                    symbol,
                    style,
                    app.config.kitty_graphics,
                );
            }
            for hyperlink in &row.hyperlinks {
                let start = hyperlink.start.min(content.width);
                let end = hyperlink.end.min(content.width);
                if start < end {
                    push_rendered_hyperlink(
                        hyperlinks,
                        id,
                        content.x + start,
                        y,
                        end - start,
                        &hyperlink.uri,
                    );
                }
            }
        }
        if id == focus {
            cursor = pane_ime_cursor(content, snapshot.cursor);
        }
    }

    if let Some((x, y, visible, style)) = cursor {
        f.set_cursor_anchor(x, y, visible, style);
    }
    hyperlinks.sort_by_key(|link| (link.y, link.start, link.pane.0));
    Ok(())
}

fn draw_one_pane(
    f: &mut RenderTarget,
    area: Rect,
    id: PaneId,
    focused: bool,
    bordered: bool,
    context: &mut PaneRenderContext<'_>,
    t: &Theme,
) -> Option<(u16, u16, bool, crate::terminal::vt::CursorAppearance)> {
    let lone_header = context.lone_header;
    let app = context.app;
    // A view leaf (docs/38 FILE-3) renders natively, not from a PTY.
    if let Some(view) = app.views.get(&id) {
        let content = pane_content(area, bordered, app.compact, lone_header)?;
        match view {
            crate::app::ViewKind::File(v) => {
                let sel = app.selection.filter(|s| s.pane == id);
                super::files::draw_file_view(f, content, v, sel.as_ref(), app.compact, t);
            }
            crate::app::ViewKind::Diff(v) => super::diff::draw_diff_view(
                f,
                content,
                id,
                v,
                super::diff::DiffRenderContext {
                    state: &app.diff,
                    picker: app.diff_agent_picker.as_ref(),
                    marker_style: app.config.layout.diff_marker_style,
                    color_mode: app.config.layout.diff_color_mode,
                    mobile: app.compact,
                    source_hits: context.diff_source_rects,
                    note_hits: context.diff_note_rects,
                },
                t,
            ),
            crate::app::ViewKind::Preview(v) => {
                let sel = app.selection.filter(|selection| selection.pane == id);
                context.preview_link_rects.extend(
                    super::preview::draw(f, content, v, sel.as_ref(), app.compact, t)
                        .into_iter()
                        .map(|(target, rect)| (id, target, rect)),
                );
            }
        }
        return None; // views own no terminal cursor
    }
    let pane = app.panes.get(&id)?;
    let st = pane_state(app, id);
    let content = pane_content(area, bordered, app.compact, lone_header)?;

    // A lone pane has no border, so it shows a header bar on its top row.
    // Bordered panes instead get their dot+path+close as a title ON the top
    // border row (see `draw_pane_titles`), so it touches the tab bar.
    if lone_header {
        // Match the content's horizontal pad so the header bar aligns with the
        // tab bar and the terminal text below it.
        let pad = lone_pad(area.width);
        let header = Rect::new(area.x + pad, area.y, area.width.saturating_sub(2 * pad), 1);
        let hbg = if focused { t.surface1 } else { t.surface0 };
        let title_fg = if focused { t.accent } else { t.overlay1 };
        f.render_widget(Block::new().style(Style::new().bg(hbg)), header);
        // When this lone pane is a *zoomed* split (not just the only pane), show a
        // ⤡ restore button so a phone can un-zoom without a keyboard (docs/18).
        let show_restore = app.zoomed && header.width >= 8;
        let title_budget = header
            .width
            .saturating_sub(if show_restore { 8 } else { 5 });
        if app.config.layout.show_titles {
            let label = terminal_pane_title(app, id, &pane.cwd, title_budget);
            let title = Line::from(vec![
                Span::styled("▎", Style::new().fg(t.accent).bg(hbg)),
                Span::styled(
                    format!(" {} ", st.dot()),
                    Style::new().fg(st.color(t)).bg(hbg),
                ),
                Span::styled(label, Style::new().fg(title_fg).bg(hbg)),
            ]);
            f.render_widget(Paragraph::new(title), header);
        }
        if show_restore {
            let r = super::lone_zoom_rect(area);
            f.render_widget(
                Paragraph::new(Span::styled(
                    " ⤡ ",
                    Style::new().fg(t.subtext1).bg(hbg).bold(),
                )),
                r,
            );
        }
    }

    // Content background = the dark pane background.
    f.render_widget(Block::new().style(Style::new().bg(t.mantle)), content);

    let downsample = app.downsample;
    // A mouse text-selection in this pane highlights its cells.
    let sel = app.selection.filter(|s| s.pane == id);
    // Keyboard copy selections live in absolute history coordinates. Resolve
    // those against the engine's current viewport inside the one render lock.
    let copy = app.copy_mode.filter(|copy| copy.pane == id);
    // The link under a `Ctrl`-held cursor (docs/58). Borrowed, not cloned: this
    // is the render path, and the spans are recomputed only when the hovered
    // cell changes anyway.
    let hover_link = app.hover_link.as_ref().filter(|h| h.pane == id);
    // The line a search jump landed on (docs/63): (content row, scroll offset it
    // was jumped to). Banded only while the view is unchanged, so any scroll or
    // new output hides it.
    let flash = app
        .search_flash
        .as_ref()
        .filter(|fl| fl.pane == id)
        .map(|fl| (fl.row, fl.scroll));
    let pane_search = app
        .pane_search
        .as_ref()
        .filter(|search| search.pane == id && !search.editing && !search.query.is_empty());
    let mut retained_top = 0usize;
    let mut scrolled = 0usize;
    let agent = app.status.get(&id).map(|s| s.agent.as_str()).unwrap_or("");
    let is_codex = agent == "codex";
    let mut composer_region = None;
    let cursor_pos = match pane.engine.lock() {
        Ok(engine) => {
            let copy_top =
                copy.map(|_| engine.history_len().saturating_sub(engine.scroll_offset()));
            let selection_top = sel
                .and_then(|selection| selection.retained)
                .map(|_| engine.history_len().saturating_sub(engine.scroll_offset()));
            let cur = engine.cursor();
            let scan_pi = agent == "pi";
            let mut pi_caret: Option<(u16, u16)> = None;
            {
                let drag = sel.is_some_and(|s| s.has_range());
                let mut selected_run = Rect::ZERO;
                engine.for_each_linked_cell(&mut |row, col, sym, cell, hyperlink| {
                    if row >= content.height || col >= content.width {
                        return;
                    }
                    if scan_pi && cell.mods.contains(ratatui::style::Modifier::REVERSED) {
                        pi_caret = Some(pick_bottom_left_caret(pi_caret, (row, col)));
                    }
                    let x = content.x + col;
                    let y = content.y + row;
                    let mut style = terminal_cell_style(cell, t, downsample);
                    // Highlight the cell if it's inside the mouse selection.
                    let selected = sel.is_some_and(|selection| {
                        selection.retained.map_or_else(
                            || selection.contains(x, y),
                            |retained| {
                                selection_top.is_some_and(|top| {
                                    retained.contains(
                                        top.saturating_add(row as usize),
                                        col as usize,
                                        content.width as usize,
                                    )
                                })
                            },
                        )
                    });
                    if selected {
                        style = style.bg(t.sel_bg);
                    }
                    let copied = copy.is_some_and(|copy| {
                        copy_top.is_some_and(|top| {
                            copy.contains(top.saturating_add(row as usize), col as usize)
                        })
                    });
                    if copied {
                        style = style.bg(t.sel_bg);
                    }
                    // The terminal's own cursor belongs to the child. During
                    // copy mode, draw Luvus's selection cursor instead.
                    let copy_cursor = copy.is_some_and(|copy| {
                        copy_top.is_some_and(|top| {
                            copy.cursor == (top.saturating_add(row as usize), col as usize)
                        })
                    });
                    if copy_cursor {
                        style = style.add_modifier(ratatui::style::Modifier::REVERSED);
                    }
                    // Underline the `Ctrl`-hovered link, so it reads as clickable
                    // before you commit to the click. Applied after the selection
                    // so a link inside selected text keeps both.
                    if hover_link.is_some_and(|hover| hover.link.covers(col, row)) {
                        style = style
                            .fg(t.accent)
                            .add_modifier(ratatui::style::Modifier::UNDERLINED);
                    }
                    let width = paint_terminal_cell(
                        f.buffer_mut(),
                        content,
                        row,
                        col,
                        sym,
                        style,
                        app.config.kitty_graphics,
                    );
                    if (drag && selected) || copied || copy_cursor {
                        // The cell painter includes a wide glyph's spacer in its highlight.
                        if selected_run.y == y
                            && selected_run.right() == x
                            && !selected_run.is_empty()
                        {
                            selected_run.width += width;
                        } else {
                            f.cover_graphics(selected_run);
                            selected_run = Rect::new(x, y, width, 1);
                        }
                    }
                    if let Some(uri) = hyperlink {
                        push_rendered_hyperlink(
                            context.rendered_hyperlinks,
                            id,
                            content.x + col,
                            content.y + row,
                            crate::ui::display_width(sym).max(1) as u16,
                            uri,
                        );
                    }
                });
                if !selected_run.is_empty() {
                    f.cover_graphics(selected_run);
                }
            }
            if app.config.kitty_graphics
                && !app.shown_graphics_ready()
                && engine.has_kitty_graphics()
            {
                let (cell_width, cell_height) = app.shown_cell_pixels();
                draw_undrawable_image_notes(
                    f.buffer_mut(),
                    content,
                    &engine.kitty_visible_placements(cell_width, cell_height),
                    app.catalog.image_unsupported,
                    Style::default().fg(t.subtext0),
                );
            }
            retained_top = engine.history_len().saturating_sub(engine.scroll_offset());
            scrolled = engine.scroll_offset();
            if is_codex {
                composer_region = engine.codex_composer_region();
            }
            if focused && copy.is_none() {
                if let Some((row, col)) = pi_caret {
                    Some((content.x + col, content.y + row, true, cur.appearance))
                } else {
                    pane_ime_cursor(content, cur)
                }
            } else {
                None
            }
        }
        Err(_) => None,
    };
    project_hover_file_hyperlink(context.rendered_hyperlinks, id, content, hover_link);

    if let Some(region) = composer_region {
        draw_codex_composer(
            f.buffer_mut(),
            content,
            region,
            t,
            app.config.theme == "quattro-rally",
        );
    }

    // Pane-local search uses retained-row and display-cell coordinates captured
    // by the committed scan. The current hit uses accent; other visible hits use
    // amber. Global finder jumps keep their existing transient row band.
    if let Some(search) = pane_search {
        draw_pane_search_matches(f.buffer_mut(), content, retained_top, search, t);
    } else if let Some((fr, fscroll)) = flash {
        if fr < content.height && scrolled == fscroll {
            let y = content.y + fr;
            let buf = f.buffer_mut();
            for x in content.x..content.right() {
                if let Some(c) = buf.cell_mut((x, y)) {
                    c.set_bg(t.sel_bg);
                }
            }
        }
    }

    // Scrollback indicator: when the viewport is above the live bottom, show how
    // far up (in lines) at the content's top-right so the state is never a
    // mystery. Any keystroke — or scrolling back down — returns to live.
    if scrolled > 0 && content.height > 0 {
        let label = format!(" ↑{scrolled} ");
        let w = crate::ui::display_width(&label) as u16;
        if w < content.width {
            let badge = Rect::new(content.x + content.width - w, content.y, w, 1);
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    label,
                    Style::new().fg(t.crust).bg(t.accent),
                ))),
                badge,
            );
            // Host images are drawn above the cells and would hide the badge.
            f.cover_graphics(badge);
            // The badge replaces terminal cells, so those cells must not keep
            // the hidden OSC 8 target emitted by the PTY underneath it.
            clip_rendered_hyperlinks(context.rendered_hyperlinks, id, badge);
        }
    }
    cursor_pos
}

/// In-view PTY cell, mapped into the pane. Hidden still returns a park so the
/// client can CUP after chrome.
fn pane_ime_cursor(
    content: Rect,
    cur: crate::terminal::vt::Cursor,
) -> Option<(u16, u16, bool, crate::terminal::vt::CursorAppearance)> {
    if content.width == 0 || content.height == 0 {
        return None;
    }
    if cur.x >= content.width || cur.y >= content.height {
        return None;
    }
    Some((
        content.x + cur.x,
        content.y + cur.y,
        cur.visible,
        cur.appearance,
    ))
}

fn draw_pane_search_matches(
    buf: &mut ratatui::buffer::Buffer,
    content: Rect,
    retained_top: usize,
    search: &crate::app::PaneSearch,
    t: &Theme,
) {
    let visible = visible_pane_search_range(&search.matches, retained_top, content.height);
    for (relative, search_match) in search.matches[visible.clone()].iter().enumerate() {
        let index = visible.start + relative;
        let screen_row = search_match.row - retained_top;
        let start = content
            .x
            .saturating_add(search_match.col.min(u16::MAX as usize) as u16);
        let end = start
            .saturating_add(search_match.width.min(u16::MAX as usize) as u16)
            .min(content.right());
        let background = if index == search.current {
            t.accent
        } else {
            t.amber
        };
        let y = content.y + screen_row as u16;
        for x in start..end {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_bg(background);
                cell.set_fg(t.base);
            }
        }
    }
}

fn visible_pane_search_range(
    matches: &[crate::app::PaneSearchMatch],
    retained_top: usize,
    height: u16,
) -> std::ops::Range<usize> {
    let start = matches.partition_point(|search_match| search_match.row < retained_top);
    let bottom = retained_top.saturating_add(usize::from(height));
    let end = start + matches[start..].partition_point(|search_match| search_match.row < bottom);
    start..end
}

fn terminal_cell_style(
    cell: crate::terminal::vt::RenderCell,
    t: &Theme,
    downsample: bool,
) -> Style {
    let convert = |color: Color| {
        if downsample {
            crate::ipc::protocol::to_256(color)
        } else {
            color
        }
    };
    let foreground = if cell.fg == Color::Reset {
        t.text
    } else {
        convert(cell.fg)
    };
    let mut style = Style::new().fg(foreground);
    if !cell.mods.is_empty() {
        style = style.add_modifier(cell.mods);
    }
    if cell.bg != Color::Reset {
        style = style.bg(convert(cell.bg));
    }
    style
}

/// `kitty_graphics` blanks Kitty placeholder cells. With the setting off,
/// cells are painted exactly as the child wrote them.
#[allow(clippy::too_many_arguments)]
/// Graphics are on, but this terminal cannot draw them. Label each image's
/// reserved area so it does not read as unexplained blank space. The image
/// stays stored for a terminal that can draw it.
fn draw_undrawable_image_notes(
    buf: &mut Buffer,
    content: Rect,
    placements: &[crate::terminal::kitty_graphics::VisiblePlacement],
    note: &str,
    style: Style,
) {
    for placement in placements {
        let (Ok(row), Ok(col)) = (
            u16::try_from(placement.viewport_row),
            u16::try_from(placement.viewport_col),
        ) else {
            continue;
        };
        let Ok(span) = u16::try_from(placement.grid_cols) else {
            continue;
        };
        if row >= content.height || col >= content.width || span == 0 {
            continue;
        }
        // Stay inside the image. A one-cell placement must not cover the text
        // the child wrote beside it.
        buf.set_stringn(
            content.x + col,
            content.y + row,
            note,
            usize::from(span.min(content.width - col)),
            style,
        );
    }
}

fn paint_terminal_cell(
    buf: &mut Buffer,
    content: Rect,
    row: u16,
    column: u16,
    symbol: &str,
    style: Style,
    kitty_graphics: bool,
) -> u16 {
    if row >= content.height || column >= content.width {
        return 0;
    }
    // Ratatui rejects C0/C1 text. The symbol is otherwise the complete
    // grapheme cluster, including combining marks and emoji joiners.
    let symbol = if symbol.starts_with(char::is_control) {
        " "
    } else if kitty_graphics {
        crate::terminal::kitty_graphics::host_cell_symbol(symbol)
    } else {
        symbol
    };
    let x = content.x + column;
    let y = content.y + row;
    let target = &mut buf[(x, y)];
    target.set_symbol(symbol);
    target.set_style(style);

    // The engine omits a wide glyph's spacer cell. Preserve it as an empty
    // Ratatui symbol so the client does not print a space over the right half.
    if x + 1 < content.x + content.width && unicode_width::UnicodeWidthStr::width(symbol) == 2 {
        let next = &mut buf[(x + 1, y)];
        next.set_symbol("");
        next.set_style(style);
        2
    } else {
        1
    }
}

/// Pi's `CURSOR_MARKER` (`ESC_pi:c BEL`) is stripped in `extractCursorPosition`
/// before the PTY write, so Luvus never sees a direct marker. Hidden PTY CUP is
/// often out of view or on the row tail while working. Bottom-most then leftmost
/// reverse-video cell in this pane is the fake caret (`ESC[7m`). Show the host
/// cursor there so IME preedit has a block; without this park the hardware
/// cursor stays on the last painted cell (the `working` spinner).
fn pick_bottom_left_caret(current: Option<(u16, u16)>, cell: (u16, u16)) -> (u16, u16) {
    match current {
        None => cell,
        Some((row, col)) => {
            let (r, c) = cell;
            if r > row || (r == row && c < col) {
                cell
            } else {
                (row, col)
            }
        }
    }
}

/// Give Codex's input a gently raised, theme-aware surface while retaining all
/// terminal text, foreground styling, and geometry.
fn draw_codex_composer(
    buf: &mut ratatui::buffer::Buffer,
    content: Rect,
    region: crate::terminal::vt::CodexComposerRegion,
    t: &Theme,
    subtle: bool,
) {
    if region.bottom < region.top || region.bottom >= content.height {
        return;
    }

    let top = content.y + region.top;
    let bottom = content.y + region.bottom;
    let fill = if subtle {
        t.subtle_composer_surface()
    } else {
        t.composer_surface()
    };

    for y in top..=bottom {
        for x in content.x..content.right() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_bg(fill);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::vt::CodexComposerRegion;

    #[test]
    fn pane_search_rendering_limits_iteration_to_visible_matches() {
        let matches = vec![
            crate::app::PaneSearchMatch {
                row: 1,
                col: 0,
                width: 1,
            },
            crate::app::PaneSearchMatch {
                row: 5,
                col: 0,
                width: 1,
            },
            crate::app::PaneSearchMatch {
                row: 6,
                col: 0,
                width: 1,
            },
            crate::app::PaneSearchMatch {
                row: 8,
                col: 0,
                width: 1,
            },
        ];

        assert_eq!(visible_pane_search_range(&matches, 5, 2), 1..3);
        assert_eq!(visible_pane_search_range(&matches, 9, 3), 4..4);
    }

    #[test]
    fn composer_uses_only_a_subtle_theme_fill_and_preserves_geometry() {
        let t = Theme::quattro_rally();
        let area = Rect::new(0, 0, 20, 5);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        buf[(0, 2)].set_symbol("›");
        buf[(2, 2)].set_symbol("H");

        draw_codex_composer(
            &mut buf,
            area,
            CodexComposerRegion { top: 1, bottom: 3 },
            &t,
            true,
        );

        assert_eq!(buf[(0, 2)].symbol(), "›");
        assert_eq!(buf[(2, 2)].symbol(), "H");
        assert_eq!(buf[(0, 1)].symbol(), " ");
        assert_eq!(buf[(19, 3)].symbol(), " ");
        assert_eq!(buf[(10, 2)].bg, t.subtle_composer_surface());
        assert_ne!(buf[(10, 2)].bg, t.mantle);
        assert_ne!(buf[(10, 2)].bg, t.surface0);
    }

    fn cur(x: u16, y: u16, visible: bool) -> crate::terminal::vt::Cursor {
        crate::terminal::vt::Cursor {
            x,
            y,
            visible,
            appearance: crate::terminal::vt::CursorAppearance::default(),
        }
    }

    #[test]
    fn hidden_in_view_pty_is_parked() {
        let content = Rect::new(2, 3, 20, 12);
        assert_eq!(
            pane_ime_cursor(content, cur(4, 8, false)),
            Some((
                6,
                11,
                false,
                crate::terminal::vt::CursorAppearance::default()
            ))
        );
    }

    #[test]
    fn visible_pty_caret_in_prompt_is_followed() {
        let content = Rect::new(0, 0, 20, 12);
        assert_eq!(
            pane_ime_cursor(content, cur(5, 10, true)),
            Some((
                5,
                10,
                true,
                crate::terminal::vt::CursorAppearance::default()
            ))
        );
    }

    #[test]
    fn in_view_top_row_pty_is_followed() {
        let content = Rect::new(2, 3, 20, 12);
        assert_eq!(
            pane_ime_cursor(content, cur(4, 0, true)),
            Some((6, 3, true, crate::terminal::vt::CursorAppearance::default()))
        );
    }

    #[test]
    fn out_of_view_pty_yields_none() {
        let content = Rect::new(0, 0, 20, 12);
        assert_eq!(pane_ime_cursor(content, cur(20, 0, true)), None);
        assert_eq!(pane_ime_cursor(content, cur(0, 12, false)), None);
    }

    #[test]
    fn pi_caret_prefers_bottom_then_left_reversed_cell() {
        assert_eq!(pick_bottom_left_caret(None, (3, 9)), (3, 9));
        assert_eq!(pick_bottom_left_caret(Some((3, 9)), (3, 2)), (3, 2));
        assert_eq!(pick_bottom_left_caret(Some((3, 2)), (5, 18)), (5, 18));
        assert_eq!(pick_bottom_left_caret(Some((5, 18)), (5, 4)), (5, 4));
        assert_eq!(pick_bottom_left_caret(Some((5, 4)), (4, 0)), (5, 4));
    }

    #[test]
    fn rendered_hyperlinks_reject_oversized_uris_before_frame_projection() {
        let mut links = Vec::new();
        let uri = format!(
            "https://example.com/{}",
            "a".repeat(crate::terminal::vt::MAX_TERMINAL_HYPERLINK_URI_BYTES)
        );
        push_rendered_hyperlink(&mut links, PaneId(1), 0, 0, 4, &uri);
        assert!(links.is_empty());
    }

    #[test]
    fn hovered_file_displaces_a_passive_link_at_capacity() {
        let passive_uri = "https://example.com".to_string();
        let mut links = (0..MAX_RENDERED_HYPERLINKS)
            .map(|index| crate::app::RenderedHyperlink {
                pane: PaneId(2),
                y: (index % 40) as u16,
                start: 0,
                end: 1,
                uri: passive_uri.clone(),
            })
            .collect::<Vec<_>>();
        let path = std::env::current_dir().unwrap().join("Cargo.toml");
        let expected = crate::links::file_path_uri(&path).unwrap();
        let hover = crate::app::HoverLink {
            pane: PaneId(1),
            link: crate::links::Link {
                hit: crate::links::Hit::Path {
                    raw: "Cargo.toml".into(),
                    text: "Cargo.toml".into(),
                    line: None,
                },
                spans: vec![(0, 3, 13)],
            },
            target: crate::app::LinkTarget::File { path, line: None },
        };

        project_hover_file_hyperlink(&mut links, PaneId(1), Rect::new(4, 5, 80, 20), Some(&hover));

        assert_eq!(links.len(), MAX_RENDERED_HYPERLINKS);
        assert!(links.iter().any(|link| {
            link.pane == PaneId(1)
                && link.y == 5
                && link.start == 7
                && link.end == 17
                && link.uri == expected
        }));
    }

    #[test]
    fn pane_chrome_clips_covered_hyperlink_cells() {
        let pane = PaneId(1);
        let other = PaneId(2);
        let uri = "file:///repo/server/task.mjs".to_string();
        let mut links = vec![
            crate::app::RenderedHyperlink {
                pane,
                y: 3,
                start: 4,
                end: 18,
                uri: uri.clone(),
            },
            crate::app::RenderedHyperlink {
                pane: other,
                y: 3,
                start: 4,
                end: 18,
                uri,
            },
        ];
        clip_rendered_hyperlinks(&mut links, pane, Rect::new(12, 3, 6, 1));
        assert_eq!(links.len(), 2);
        let clipped = links.iter().find(|link| link.pane == pane).unwrap();
        assert_eq!((clipped.start, clipped.end), (4, 12));
        assert_eq!(
            links.iter().find(|link| link.pane == other).unwrap().end,
            18
        );
    }

    #[test]
    fn pane_search_highlights_words_by_retained_row() {
        let t = Theme::noir();
        let area = Rect::new(0, 0, 20, 2);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        let search = crate::app::PaneSearch {
            pane: PaneId(1),
            owner: crate::app::PaneSearchOwner::Scroll,
            local: crate::search::local::LocalSearch {
                query: "needle".into(),
                editing: false,
                case_sensitive: false,
                matches: vec![
                    crate::app::PaneSearchMatch {
                        row: 10,
                        col: 1,
                        width: 3,
                    },
                    crate::app::PaneSearchMatch {
                        row: 11,
                        col: 6,
                        width: 6,
                    },
                ],
                current: 1,
                truncated: false,
            },
            saved_scroll: 0,
        };
        draw_pane_search_matches(&mut buf, area, 10, &search, &t);
        assert_eq!(buf[(0, 0)].bg, ratatui::style::Color::Reset);
        assert_eq!(buf[(1, 0)].bg, t.amber);
        assert_eq!(buf[(3, 0)].bg, t.amber);
        assert_eq!(buf[(6, 1)].bg, t.accent);
        assert_eq!(buf[(11, 1)].bg, t.accent);
        assert_eq!(buf[(12, 1)].bg, ratatui::style::Color::Reset);
        assert_eq!(buf[(6, 1)].fg, t.base);
    }
}
