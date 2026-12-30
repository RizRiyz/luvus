//! The FILES dock renderer (docs/38 FILE-1). Draws the flattened file tree; the
//! model in `crate::files` owns the state, this only paints it and records the
//! clickable rect per row. O(visible rows): it slices the flattened list to the
//! viewport and draws that, nothing more.

use crate::git::local::ChangeKind;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::app::App;
use crate::files::{FileLoad, FileView, SIZE_CAP};
use crate::ui::theme::Theme;
use crate::ui::RenderTarget;

fn diff_note_count(count: usize) -> String {
    match count {
        0 => String::new(),
        1 => "  1 note".to_string(),
        count => format!("  {count} notes"),
    }
}

pub(super) fn draw_files_dock(
    f: &mut RenderTarget,
    area: Rect,
    app: &App,
    geom: &mut crate::ui::FrameGeometry,
    feedback: &mut crate::ui::frame_geometry::ViewportFeedback,
    t: &Theme,
) {
    geom.files_area = area;
    geom.file_tree_rects.clear();
    geom.file_hit_paths.clear();
    geom.files_mode_rects.clear();
    geom.diff_row_rects.clear();
    geom.diff_hit_keys.clear();
    geom.file_search_clear_rect = None;
    geom.file_filter_clear_rect = None;
    geom.diff_clear_rect = None;
    geom.diff_clear_is_search = false;

    let cx = area.x + 2;
    let cw = area.width.saturating_sub(3);
    // Write the row straight into the buffer with `set_line` (width + unicode
    // handled) instead of a `Paragraph` widget per row — cheaper on the docks'
    // hot path, which draw one styled line per row every frame.
    let line_at = |f: &mut RenderTarget, y: u16, line: Line| {
        if y < area.bottom() {
            f.buffer_mut().set_line(cx, y, &line, cw);
        }
    };

    // FILES and DIFF are modes of one dock. Keep their hit rectangles owned by
    // this renderer so secondary viewport projection cannot leak geometry.
    let files_w = 7u16.min(cw);
    let diff_w = 6u16.min(cw.saturating_sub(files_w));
    let files_rect = Rect::new(cx, area.y, files_w, 1);
    let diff_rect = Rect::new(cx.saturating_add(files_w), area.y, diff_w, 1);
    geom.files_mode_rects
        .push((crate::diff::FilesMode::Files, files_rect));
    geom.files_mode_rects
        .push((crate::diff::FilesMode::Diff, diff_rect));
    let mode_style = |mode| {
        if app.files_mode == mode {
            Style::new().fg(t.accent).bold()
        } else {
            Style::new().fg(t.overlay1)
        }
    };
    f.buffer_mut().set_line(
        files_rect.x,
        files_rect.y,
        &Line::from(Span::styled(
            "FILES  ",
            mode_style(crate::diff::FilesMode::Files),
        )),
        files_rect.width,
    );
    f.buffer_mut().set_line(
        diff_rect.x,
        diff_rect.y,
        &Line::from(Span::styled(
            "DIFF",
            mode_style(crate::diff::FilesMode::Diff),
        )),
        diff_rect.width,
    );

    // Workspace and branch are already present in Luvus chrome, so the dock
    // spends no row repeating that identity and DIFF progress. DIFF does keep
    // its review-state filter fixed below the selector, before query/loading/
    // empty rows. This is a label, not another header control or hit target.
    let mut list_top = area.y + crate::ui::DOCK_HEADER_ROWS;
    let mut cap = area.height.saturating_sub(crate::ui::DOCK_HEADER_ROWS) as usize;
    if app.files_mode == crate::diff::FilesMode::Diff {
        if list_top < area.bottom() {
            line_at(
                f,
                list_top,
                Line::from(Span::styled(
                    format!("f: {}", app.diff.filter.label(app.catalog)),
                    Style::new().fg(t.accent),
                )),
            );
            list_top = list_top.saturating_add(1);
            cap = cap.saturating_sub(1);
        }
        draw_diff_list(f, area, list_top, cap, app, geom, feedback, t, &line_at);
        return;
    }
    // A folder never visited yet has no listing until the worker read lands.
    // Say so instead of leaving a blank dock that reads as an empty folder;
    // a revisited folder renders its cached listing immediately instead.
    if !app.file_tree.root_loaded() && app.file_tree.filter.is_none() {
        line_at(
            f,
            list_top,
            Line::from(Span::styled("loading…", Style::new().fg(t.overlay1))),
        );
        return;
    }
    if app.file_search.editing() || app.file_search.active() {
        let status = if app.file_search_miss {
            format!(" {}", app.catalog.dock_no_matches)
        } else {
            String::new()
        };
        geom.file_clear_is_search = true;
        geom.file_search_clear_rect = crate::ui::sidebar::draw_dock_query(
            f,
            area,
            list_top,
            &crate::search::query_label("/", app.file_search.text(), &status),
            app.catalog.dock_clear,
            t,
        );
        list_top = list_top.saturating_add(1);
        cap = cap.saturating_sub(1);
    }
    if let Some(filter) = &app.file_tree.filter {
        let status = if filter.loading {
            " …"
        } else if filter.partial {
            " (partial)"
        } else {
            ""
        };
        geom.file_clear_is_search = false;
        geom.file_filter_clear_rect = crate::ui::sidebar::draw_dock_query(
            f,
            area,
            list_top,
            &crate::search::query_label("\\", &filter.query, status),
            app.catalog.dock_clear,
            t,
        );
        line_at(
            f,
            list_top.saturating_add(1),
            Line::from(Span::styled(
                format!(
                    "Enter {} · Tab {} · Esc {}",
                    app.catalog.act_right_click, app.catalog.act_move, app.catalog.act_back
                ),
                Style::new().fg(t.overlay1),
            )),
        );
        list_top = list_top.saturating_add(2);
        cap = cap.saturating_sub(2);
        if !filter.loading && filter.rows.is_empty() {
            line_at(
                f,
                list_top,
                Line::from(Span::styled(
                    app.catalog.dock_no_matches,
                    Style::new().fg(t.overlay1),
                )),
            );
        }
    }
    let rows = app.file_tree.visible_rows_ro();
    let n = rows.len();
    feedback.file_tree_cursor = feedback.file_tree_cursor.min(n.saturating_sub(1));
    if app.files_focused && cap > 0 {
        if feedback.file_tree_cursor < feedback.file_tree_scroll {
            feedback.file_tree_scroll = feedback.file_tree_cursor;
        } else if feedback.file_tree_cursor >= feedback.file_tree_scroll.saturating_add(cap) {
            feedback.file_tree_scroll = feedback
                .file_tree_cursor
                .saturating_add(1)
                .saturating_sub(cap);
        }
    }
    let max_scroll = n.saturating_sub(cap);
    feedback.file_tree_scroll = feedback.file_tree_scroll.min(max_scroll);
    let scroll = feedback.file_tree_scroll;
    let hover = app.hover;
    // Native views and Luvus-launched editors carry an exact file identity.
    // Never infer a file from terminal text or perform filesystem work here.
    let selected_row = app.selected_file_row_for(&rows, feedback.file_tree_cursor);
    let active_path = app
        .workspaces
        .get(app.active_ws)
        .and_then(|workspace| workspace.tabs.get(workspace.active_tab))
        .and_then(|tab| match app.views.get(&tab.layout.focus) {
            Some(crate::app::ViewKind::File(view)) => Some(view.path.as_path()),
            Some(crate::app::ViewKind::Preview(view)) => Some(view.path.as_path()),
            Some(crate::app::ViewKind::Diff(_)) => None,
            None => app
                .editor_files
                .get(&tab.layout.focus)
                .map(|editor| editor.path.as_path()),
        });

    for (i, row) in rows.iter().enumerate().skip(scroll).take(cap) {
        let y = list_top + (i - scroll) as u16;
        let rect = Rect::new(area.x, y, area.width, 1);
        let hovered = hover.is_some_and(|(hc, hr)| {
            hc >= rect.x && hc < rect.right() && hr >= rect.y && hr < rect.bottom()
        });
        let selected = selected_row == Some(i);
        let active = !row.is_dir && active_path == Some(row.path.as_path());

        // Indentation, then a marker column: a dir gets its expand chevron, a
        // file gets a small dot in the same column. A file used to render two
        // spaces there, so it read as a gap rather than a leaf of the tree.
        //
        // All three glyphs are one cell wide (`▾ ▸ •`), which is what keeps file
        // names aligned under folder names; a wider square like `◾` is two cells
        // and would shift every file row right by one. `•` (U+2022) is deliberate
        // over a filled square (`▪`), which out-weighs the thin chevron beside it,
        // and renders solidly in every font, unlike the hairline hollow shapes
        // (`▫`, `◦`) that can wash out once the dim marker colour is applied.
        let indent = "  ".repeat(row.depth as usize);
        let glyph = if row.is_dir {
            if row.expanded {
                "▾"
            } else {
                "▸"
            }
        } else {
            "•"
        };
        let mut label = row.name.clone();
        if row.loading {
            label.push_str(" …");
        }

        // Git tint (docs/38 FILE-6): color the name by working-tree status, and
        // badge changed files with a letter on the right.
        let git = app.file_git_status.get(&row.path).copied();
        let base_fg = if row.is_dir { t.subtext1 } else { t.subtext0 };
        let git_fg = git.and_then(|s| git_color(s, t));
        let mut style = Style::new().fg(git_fg.unwrap_or(base_fg));
        if row.is_dir {
            style = style.bold();
        }
        if active {
            style = style.bold();
        }
        if hovered || selected || active {
            style = style.fg(t.accent);
        }
        // A folder's chevron keeps the folder's own styling; a file's dot sits
        // one step quieter than its name, so a long list still reads as names
        // first and the dots recede into a column. It still picks up the git
        // tint, so a changed file reads as one coloured row rather than a
        // coloured name beside a grey dot.
        let marker_style = if row.is_dir {
            style
        } else {
            Style::new().fg(if hovered || selected || active {
                t.accent
            } else {
                git_fg.unwrap_or(t.overlay1)
            })
        };
        let mut spans = vec![
            Span::styled(format!("{indent}{glyph} "), marker_style),
            Span::styled(label, style),
        ];
        if let Some(badge) = git.map(|s| s.badge()).filter(|b| !b.is_empty()) {
            spans.push(Span::styled(
                format!(" {badge}"),
                Style::new().fg(git_fg.unwrap_or(t.overlay1)),
            ));
        }
        if selected || hovered || active {
            f.buffer_mut().set_style(
                Rect::new(rect.x, rect.y, rect.width.saturating_sub(1), rect.height),
                Style::new().bg(if selected || hovered {
                    t.surface1
                } else {
                    t.sel_bg
                }),
            );
        }
        line_at(f, y, Line::from(spans));
        geom.file_hit_paths.insert(i, row.path.clone());
        geom.file_tree_rects.push((i, rect));
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_diff_list(
    f: &mut RenderTarget,
    area: Rect,
    list_top: u16,
    cap: usize,
    app: &App,
    geom: &mut crate::ui::FrameGeometry,
    feedback: &mut crate::ui::frame_geometry::ViewportFeedback,
    t: &Theme,
    line_at: &impl Fn(&mut RenderTarget, u16, Line),
) {
    let cx = area.x + 2;
    let cw = area.width.saturating_sub(3);
    if !app.diff_snapshot_matches_active_workspace() {
        line_at(
            f,
            list_top,
            Line::from(Span::styled("loading…", Style::new().fg(t.overlay1))),
        );
        return;
    }
    if let Some(error) = app.diff.error.as_deref() {
        line_at(
            f,
            list_top,
            Line::from(Span::styled(
                clip(error, area.width.saturating_sub(3)),
                Style::new().fg(t.coral),
            )),
        );
        return;
    }
    let search_line = app.diff.list_search.editing()
        || (app.diff.list_search.active() && !app.diff.list_query.editing());
    let filter_line =
        !search_line && (app.diff.list_query.editing() || app.diff.list_query.active());
    let mut list_top = list_top;
    let mut cap = cap;
    if (search_line || filter_line) && list_top < area.bottom() {
        let (prompt, text, miss) = if search_line {
            ("/", app.diff.list_search.text(), app.diff.list_search_miss)
        } else {
            ("\\", app.diff.list_query.text(), false)
        };
        let status = if miss {
            format!(" {}", app.catalog.dock_no_matches)
        } else {
            String::new()
        };
        geom.diff_clear_is_search = search_line;
        geom.diff_clear_rect = crate::ui::sidebar::draw_dock_query(
            f,
            area,
            list_top,
            &crate::search::query_label(prompt, text, &status),
            app.catalog.dock_clear,
            t,
        );
        list_top = list_top.saturating_add(1);
        cap = cap.saturating_sub(1);
    }
    if app.diff.rows.is_empty() {
        let filtered =
            app.diff.list_query.active() || app.diff.filter != crate::diff::model::DiffFilter::All;
        let message = if filtered {
            app.catalog.dock_no_matches
        } else {
            "working tree clean"
        };
        line_at(
            f,
            list_top,
            Line::from(Span::styled(message, Style::new().fg(t.overlay1))),
        );
        return;
    }
    let scroll = app.diff.clamped_scroll(cap);
    feedback.diff_scroll = scroll;
    feedback.diff_viewport = cap;
    let snapshot = app.diff.snapshot.as_ref().expect("rows require snapshot");
    // Like WORKSPACES/AGENTS, the active view and keyboard preselection are
    // independent. Rendering never changes the cursor or its stable key.
    let active_diff_key = match app.views.get(&app.layout().focus) {
        Some(crate::app::ViewKind::Diff(view)) => Some(&view.key),
        _ => None,
    };
    let rows = &app.diff.rows;
    for row_index in scroll..rows.len().min(scroll.saturating_add(cap)) {
        let y = list_top + row_index.saturating_sub(scroll) as u16;
        match &rows[row_index] {
            crate::diff::DiffListRow::Group(layer) => {
                let count = rows
                    .iter()
                    .skip(row_index + 1)
                    .take_while(|row| !matches!(row, crate::diff::DiffListRow::Group(_)))
                    .count();
                line_at(
                    f,
                    y,
                    Line::from(Span::styled(
                        format!("{}  {count}", layer.label().to_uppercase()),
                        Style::new().fg(t.overlay1).bold(),
                    )),
                );
            }
            crate::diff::DiffListRow::File(file_index) => {
                let Some(file) = snapshot.files.get(*file_index) else {
                    continue;
                };
                let selected = app.files_focused
                    && !app.diff.activation_blocked
                    && row_index == app.diff.cursor
                    && app
                        .diff
                        .selected_key
                        .as_ref()
                        .is_none_or(|key| key == &file.key);
                let active = active_diff_key == Some(&file.key);
                let rect = Rect::new(area.x, y, area.width, 1);
                let hovered = app
                    .hover
                    .is_some_and(|(col, row)| col >= rect.x && col < rect.right() && row == rect.y);
                let fg =
                    match file.status {
                        crate::diff::DiffFileStatus::Added
                        | crate::diff::DiffFileStatus::Untracked => t.mint,
                        crate::diff::DiffFileStatus::Deleted
                        | crate::diff::DiffFileStatus::Conflict => t.coral,
                        crate::diff::DiffFileStatus::Renamed
                        | crate::diff::DiffFileStatus::Copied => t.accent,
                        _ => t.amber,
                    };
                let path = if file.status == crate::diff::DiffFileStatus::Renamed {
                    match (&file.key.old_path, &file.key.new_path) {
                        (Some(old), Some(new)) => format!("{} → {}", old.display, new.display),
                        _ => file.key.display_path().to_string(),
                    }
                } else {
                    file.key.display_path().to_string()
                };
                let notes = diff_note_count(file.unresolved_notes);
                let marker = if file.modified_since_review() {
                    "↻"
                } else if file.viewed() {
                    "✓"
                } else {
                    " "
                };
                let style = if selected || active {
                    Style::new().fg(t.accent).bold()
                } else {
                    Style::new().fg(t.subtext0)
                };
                let badge_style = Style::new().fg(if selected { t.accent } else { fg });
                let stats = diff_list_stats(file.additions, file.deletions, t);
                let stats_width = stats.as_ref().map_or(0, Line::width) as u16;
                // Keep enough room for the review marker, status badge, and a
                // useful path fragment. Very narrow docks omit counts instead
                // of allowing the right column to overwrite the file label.
                let show_stats = stats_width > 0 && cw >= stats_width.saturating_add(8);
                let label_width = if show_stats {
                    cw.saturating_sub(stats_width).saturating_sub(1)
                } else {
                    cw
                };
                f.buffer_mut().set_line(
                    cx,
                    y,
                    &Line::from(vec![
                        Span::styled(format!("{marker} {} ", file.status.badge()), badge_style),
                        Span::styled(format!("{path}{notes}"), style),
                    ]),
                    label_width,
                );
                if show_stats {
                    f.buffer_mut().set_line(
                        cx + cw - stats_width,
                        y,
                        stats.as_ref().expect("visible stats require a line"),
                        stats_width,
                    );
                }
                if selected || hovered || active {
                    f.buffer_mut().set_style(
                        Rect::new(area.x, y, area.width.saturating_sub(1), 1),
                        Style::new().bg(if selected || hovered {
                            t.surface1
                        } else {
                            t.sel_bg
                        }),
                    );
                }
                geom.diff_hit_keys.insert(row_index, file.key.clone());
                geom.diff_row_rects.push((row_index, rect));
            }
        }
    }
}

fn diff_list_stats(
    additions: Option<u32>,
    deletions: Option<u32>,
    t: &Theme,
) -> Option<Line<'static>> {
    let (additions, deletions) = additions.zip(deletions)?;
    Some(Line::from(vec![
        Span::styled(format!("+{additions}"), Style::new().fg(t.mint)),
        Span::styled(" ", Style::new().fg(t.subtext0)),
        Span::styled(format!("-{deletions}"), Style::new().fg(t.coral)),
    ]))
}

/// Draw a native file view (docs/38 FILE-3) into `area`, the pane's content
/// rect. O(visible rows): only the on-screen slice of `lines` is rendered. The
/// bottom row is a dim status footer.
pub(super) fn draw_file_view(
    f: &mut RenderTarget,
    area: Rect,
    v: &FileView,
    sel: Option<&crate::app::Selection>,
    mobile: bool,
    t: &Theme,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let show_footer = native_footer_visible(mobile, v.search.is_some());
    let body = Rect::new(
        area.x,
        area.y,
        area.width,
        area.height.saturating_sub(u16::from(show_footer)),
    );
    let footer_y = area.bottom().saturating_sub(1);

    match &v.load {
        FileLoad::Loading => center(f, body, "loading…", t.overlay0),
        FileLoad::Binary(n) => center(f, body, &format!("binary file · {}", human(*n)), t.overlay1),
        FileLoad::TooLarge(n) => center(
            f,
            body,
            &format!(
                "too large to preview · {} (cap {})",
                human(*n),
                human(SIZE_CAP)
            ),
            t.overlay1,
        ),
        FileLoad::Error(e) => center(f, body, &format!("cannot open: {e}"), t.coral),
        FileLoad::Text(lines) => draw_text(f, body, v, lines, t),
    }

    // Mouse selection highlight (docs/38): overlay the selection background on
    // the selected cells, after the text so it tints whatever is under it. A
    // buffer post-pass keeps it independent of the text/search spans.
    if let Some(sel) = sel {
        // Line numbers are presentation-only and selection_text deliberately
        // excludes them, so do not tint the gutter as though it will be copied.
        let text_x = body.x + crate::files::gutter_width(v.line_count()) + 1;
        let buf = f.buffer_mut();
        for y in body.y..body.bottom() {
            for x in body.x..body.right() {
                if file_selection_contains(sel, x, y, text_x) {
                    if let Some(cell) = buf.cell_mut((x, y)) {
                        cell.set_bg(t.sel_bg);
                    }
                }
            }
        }
    }

    if !show_footer {
        return;
    }

    // Desktop keeps FILE metadata here while search interaction lives in the
    // outer Bottom Bar. Compact clients have no outer bar, so an active search
    // temporarily uses this row just like Preview and DIFF.
    if mobile {
        if let Some(search) = v.search.as_ref() {
            let foot = mobile_file_search_footer(search, area.width as usize);
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(foot, Style::new().fg(t.overlay0)))),
                Rect::new(area.x, footer_y, area.width, 1),
            );
            return;
        }
    }
    let name = v
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let foot = match &v.load {
        FileLoad::Text(lines) => format!(" {name} · {} lines · UTF-8", lines.len()),
        FileLoad::Binary(_) => format!(" {name} · binary"),
        FileLoad::TooLarge(_) => format!(" {name} · too large"),
        FileLoad::Loading => format!(" {name} · loading…"),
        FileLoad::Error(_) => format!(" {name} · error"),
    };
    let wrap_hint = if v.wrap { " wrap " } else { "" };
    let foot = clip(&foot, area.width.saturating_sub(wrap_hint.len() as u16));
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(foot, Style::new().fg(t.overlay0)))),
        Rect::new(area.x, footer_y, area.width, 1),
    );
    if v.wrap {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                wrap_hint,
                Style::new().fg(t.base).bg(t.overlay0),
            ))),
            Rect::new(area.right().saturating_sub(6), footer_y, 6, 1),
        );
    }
}

fn native_footer_visible(mobile: bool, searching: bool) -> bool {
    !mobile || searching
}

fn mobile_file_search_footer<M>(
    search: &crate::search::local::LocalSearch<M>,
    width: usize,
) -> String {
    let position = if search.editing {
        String::new()
    } else if search.matches.is_empty() {
        " 0/0".to_string()
    } else {
        format!(
            " {}/{}{}",
            search.current + 1,
            search.matches.len(),
            if search.truncated { "+" } else { "" }
        )
    };
    let case = if search.case_sensitive { " Aa" } else { "" };
    let prefix = format!(" SEARCH{position}{case} ");
    let query_width = width.saturating_sub(crate::ui::display_width(&prefix));
    let query = truncate_graphemes(&format!("/{}", search.query), query_width);
    format!("{prefix}{query}")
}

fn truncate_graphemes(text: &str, width: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;

    if UnicodeWidthStr::width(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let budget = width - 1;
    let mut used = 0;
    let mut output = String::new();
    for grapheme in UnicodeSegmentation::graphemes(text, true) {
        let grapheme_width = UnicodeWidthStr::width(grapheme);
        if used + grapheme_width > budget {
            break;
        }
        output.push_str(grapheme);
        used += grapheme_width;
    }
    output.push('…');
    output
}

fn file_selection_contains(sel: &crate::app::Selection, x: u16, y: u16, text_x: u16) -> bool {
    x >= text_x && sel.contains(x, y)
}

fn draw_text(f: &mut RenderTarget, body: Rect, v: &FileView, lines: &[String], t: &Theme) {
    let rows = body.height as usize;
    // Shared with mouse-selection extraction so their columns agree.
    let gutter = crate::files::gutter_width(lines.len());
    let text_x = body.x + gutter + 1;
    let text_w = body.width.saturating_sub(gutter + 1);
    if text_w == 0 {
        return;
    }
    // The gutter is `marker + number + one space`, totalling `gutter + 1` — the
    // same width as before, so `text_x` and mouse-selection column mapping are
    // unchanged. The git change marker (docs/38 + docs/30) sits in column 0,
    // against the pane edge like an editor's change bar, rather than between the
    // number and the text where it split the two apart. A wrapped continuation
    // row keeps the marker (the line is still changed) but drops the number.
    let num_w = gutter.saturating_sub(1) as usize;
    let gutter_cell = |f: &mut RenderTarget, y: u16, num: Option<usize>, line: usize| {
        let s = match num {
            Some(n) => format!("{:>w$} ", n, w = num_w),
            // Continuation rows leave the number blank so a wrapped line reads as
            // one paragraph, not many numbered lines.
            None => " ".repeat(num_w + 1),
        };
        let (mark, mark_fg) = match v.change_at(line) {
            Some(ChangeKind::Added) => ("▎", t.green),
            Some(ChangeKind::Modified) => ("▎", t.amber),
            // Nothing survives to highlight, so flag the gap under this line.
            Some(ChangeKind::Removed) => ("▁", t.coral),
            None => (" ", t.overlay0),
        };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(mark, Style::new().fg(mark_fg)),
                Span::styled(s, Style::new().fg(t.overlay0)),
            ])),
            Rect::new(body.x, y, gutter + 1, 1),
        );
    };

    if v.wrap {
        // Soft-wrap: each file line occupies as many screen rows as it needs.
        // Scroll stays line-based (top row = file line `scroll`), so vertical
        // scroll, goto, and search reveal are unchanged.
        let mut y = body.y;
        let bottom = body.y + body.height;
        let mut i = v.scroll;
        while y < bottom && i < lines.len() {
            let line = &lines[i];
            for (si, range) in crate::files::wrap_ranges(line, text_w as usize)
                .into_iter()
                .enumerate()
            {
                if y >= bottom {
                    break;
                }
                gutter_cell(f, y, (si == 0).then_some(i + 1), i + 1);
                let rendered = search_range(v, i, line, range, t);
                let rendered = if rendered.width() > text_w as usize {
                    let style = rendered
                        .spans
                        .first()
                        .map(|span| span.style)
                        .unwrap_or_default();
                    Line::from(Span::styled("…", style))
                } else {
                    rendered
                };
                f.render_widget(Paragraph::new(rendered), Rect::new(text_x, y, text_w, 1));
                y += 1;
            }
            i += 1;
        }
        return;
    }

    // No-wrap: one file line per row, clipped, with horizontal scroll.
    for (i, line) in lines.iter().enumerate().skip(v.scroll).take(rows) {
        let y = body.y + (i - v.scroll) as u16;
        gutter_cell(f, y, Some(i + 1), i + 1);
        let line_ui = search_range(v, i, line, (0, line.chars().count()), t);
        f.render_widget(
            Paragraph::new(line_ui).scroll((0, v.hscroll)),
            Rect::new(text_x, y, text_w, 1),
        );
    }
}

fn center(f: &mut RenderTarget, area: Rect, msg: &str, fg: ratatui::style::Color) {
    if area.height == 0 {
        return;
    }
    let y = area.y + area.height / 2;
    let msg = clip(msg, area.width);
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(msg, Style::new().fg(fg))))
            .alignment(ratatui::layout::Alignment::Center),
        Rect::new(area.x, y, area.width, 1),
    );
}

/// Clip a string to `w` display columns (char count; ASCII-dominated source).
fn clip(s: &str, w: u16) -> String {
    s.chars().take(w as usize).collect()
}

fn human(n: u64) -> String {
    if n >= 1 << 20 {
        format!("{:.1} MB", n as f64 / (1 << 20) as f64)
    } else if n >= 1 << 10 {
        format!("{:.1} KB", n as f64 / (1 << 10) as f64)
    } else {
        format!("{n} B")
    }
}

/// Build a line's spans, highlighting any search matches on it (the current
/// match brighter). No match → one plain span.
fn search_range<'a>(
    v: &FileView,
    line_idx: usize,
    line: &'a str,
    char_range: (usize, usize),
    t: &Theme,
) -> Line<'a> {
    let byte_at = |char_index: usize| {
        line.char_indices()
            .nth(char_index)
            .map_or(line.len(), |(byte, _)| byte)
    };
    let range_start = byte_at(char_range.0);
    let range_end = byte_at(char_range.1);
    let Some(s) = &v.search else {
        return Line::from(Span::styled(
            &line[range_start..range_end],
            Style::new().fg(t.text),
        ));
    };
    let hits: Vec<(usize, &crate::search::local::RowMatch)> = s
        .matches
        .iter()
        .enumerate()
        .filter(|(_, search_match)| {
            search_match.row == line_idx
                && search_match.byte_start < range_end
                && search_match.byte_end > range_start
        })
        .collect();
    if hits.is_empty() || s.query.is_empty() {
        return Line::from(Span::styled(
            &line[range_start..range_end],
            Style::new().fg(t.text),
        ));
    }
    let graphemes: Vec<(usize, usize)> =
        unicode_segmentation::UnicodeSegmentation::grapheme_indices(
            &line[range_start..range_end],
            true,
        )
        .map(|(start, cluster)| (range_start + start, range_start + start + cluster.len()))
        .collect();
    let mut coverage = vec![0i32; graphemes.len() + 1];
    let mut current_range = None;
    for (match_index, search_match) in hits {
        let start = search_match.byte_start.max(range_start);
        let end = search_match.byte_end.min(range_end);
        let first = graphemes.partition_point(|&(_, cluster_end)| cluster_end <= start);
        let last = graphemes.partition_point(|&(cluster_start, _)| cluster_start < end);
        if first >= last {
            continue;
        }
        coverage[first] += 1;
        coverage[last] -= 1;
        if match_index == s.current {
            current_range = Some(first..last);
        }
    }
    let mut spans = Vec::new();
    let mut active = 0;
    let mut run_start = range_start;
    let mut previous_style = None;
    for (index, &(start, _)) in graphemes.iter().enumerate() {
        active += coverage[index];
        let style = if current_range
            .as_ref()
            .is_some_and(|range| range.contains(&index))
        {
            2
        } else if active > 0 {
            1
        } else {
            0
        };
        if previous_style.is_some_and(|previous| previous != style) {
            let highlight = match previous_style.unwrap_or(0) {
                2 => Style::new().fg(t.base).bg(t.accent).bold(),
                1 => Style::new().fg(t.base).bg(t.amber),
                _ => Style::new().fg(t.text),
            };
            spans.push(Span::styled(&line[run_start..start], highlight));
            run_start = start;
        }
        previous_style = Some(style);
    }
    let highlight = match previous_style.unwrap_or(0) {
        2 => Style::new().fg(t.base).bg(t.accent).bold(),
        1 => Style::new().fg(t.base).bg(t.amber),
        _ => Style::new().fg(t.text),
    };
    spans.push(Span::styled(&line[run_start..range_end], highlight));
    Line::from(spans)
}

/// The tint color for a git working-tree status in the FILES dock (docs/38).
fn git_color(s: crate::git::local::FileStatus, t: &Theme) -> Option<ratatui::style::Color> {
    use crate::git::local::FileStatus::*;
    Some(match s {
        Modified | DirDirty => t.amber,
        Added | Untracked => t.green,
        Deleted => t.coral,
        Renamed => t.mint,
        Conflict => t.coral,
    })
}

/// The title line for a create/rename prompt (docs/38 FILE-6).
pub(super) fn file_prompt_title(p: &crate::app::FilePrompt) -> &'static str {
    use crate::app::FilePromptKind::*;
    match p.kind {
        NewFile => "New file",
        NewFolder => "New folder",
        Rename => "Rename",
    }
}

/// The delete-confirm modal: "Delete <name>?" with y / esc footer hints.
pub(super) fn draw_delete_confirm(
    f: &mut RenderTarget,
    area: Rect,
    path: &std::path::Path,
    heading: Option<&str>,
    hover: Option<(u16, u16)>,
    t: &Theme,
) -> (Option<Rect>, Option<Rect>) {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let is_dir = path.is_dir();
    let what = if is_dir {
        "folder (and its contents)"
    } else {
        "file"
    };
    let head = heading
        .map(str::to_string)
        .unwrap_or_else(|| format!("Delete {what}?"));
    draw_named_delete_confirm(f, area, &name, &head, hover, t)
}

pub(super) fn delete_confirm_rect(area: Rect) -> Rect {
    let w = area.width.saturating_sub(6).clamp(30, 60).min(area.width);
    let h = 6u16.min(area.height);
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}

/// Generic delete confirmation for resources that are not filesystem paths.
/// Keeping the renderer string-based avoids filesystem probes on the app loop.
pub(super) fn draw_named_delete_confirm(
    f: &mut RenderTarget,
    area: Rect,
    name: &str,
    heading: &str,
    hover: Option<(u16, u16)>,
    t: &Theme,
) -> (Option<Rect>, Option<Rect>) {
    use ratatui::layout::Alignment;
    use ratatui::widgets::{Block, Borders};
    f.cover_graphics(area);
    f.dim_overlay_background(area, None, t.crust);
    let modal = delete_confirm_rect(area);
    f.clear_overlay(modal);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(t.coral).bg(t.surface0))
        .style(Style::new().bg(t.surface0));
    let inner = block.inner(modal);
    f.render_widget(block, modal);
    f.render_widget(
        Paragraph::new(Span::styled(heading, Style::new().fg(t.text).bold()))
            .alignment(Alignment::Center),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );
    f.render_widget(
        Paragraph::new(Span::styled(
            name.to_string(),
            Style::new().fg(t.coral).bold(),
        ))
        .alignment(Alignment::Center),
        Rect::new(inner.x, inner.y + 2, inner.width, 1),
    );
    // Footer: y delete · esc cancel (clickable rects).
    let footer_y = inner.bottom().saturating_sub(1);
    let del = " y delete ";
    let cancel = " esc cancel ";
    let dw = del.chars().count() as u16;
    let del_rect = Rect::new(inner.x, footer_y, dw.min(inner.width), 1);
    let cancel_x = (inner.x + dw + 1).min(inner.right());
    let cancel_rect = Rect::new(
        cancel_x,
        footer_y,
        (cancel.chars().count() as u16).min(inner.right().saturating_sub(cancel_x)),
        1,
    );
    let over = |r: Rect| hover.is_some_and(|(c, hr)| c >= r.x && c < r.right() && hr == r.y);
    let hl = |on: bool, fg| {
        if on {
            Style::new().fg(t.crust).bg(fg).bold()
        } else {
            Style::new().fg(fg).bold()
        }
    };
    f.render_widget(
        Paragraph::new(Span::styled(del, hl(over(del_rect), t.coral))),
        del_rect,
    );
    f.render_widget(
        Paragraph::new(Span::styled(cancel, hl(over(cancel_rect), t.overlay1))),
        cancel_rect,
    );
    (Some(del_rect), Some(cancel_rect))
}

#[cfg(test)]
mod tests {
    use super::{
        diff_list_stats, diff_note_count, draw_file_view, file_selection_contains,
        mobile_file_search_footer, native_footer_visible, search_range, truncate_graphemes,
    };
    use crate::app::Selection;
    use crate::ids::PaneId;
    use crate::ui::{theme::Theme, RenderTarget};
    use ratatui::{buffer::Buffer, layout::Rect};

    #[test]
    fn diff_state_label_is_localized_fixed_and_safe_in_small_docks() {
        use crate::app::App;
        use crate::diff::model::DiffFilter;
        let _env = crate::persist::test_env("diff-state-label-geometry");
        let mut app = App::new(100, 30, std::sync::mpsc::channel().0).unwrap();
        app.files_mode = crate::diff::FilesMode::Diff;
        let theme = app.theme.clone();
        for code in ["en", "es", "pt", "fr", "de", "id", "zh", "ja", "ko"] {
            app.catalog = crate::i18n::by_code(code);
            for state in [
                DiffFilter::All,
                DiffFilter::Unviewed,
                DiffFilter::ModifiedSinceReview,
                DiffFilter::HasNotes,
            ] {
                app.diff.filter = state;
                for width in [4, 8, 16, 26, 48] {
                    for height in [1, 2, 3, 8] {
                        let area = Rect::new(0, 0, width, height);
                        let mut buffer = Buffer::empty(area);
                        let mut geom = crate::ui::FrameGeometry::default();
                        let mut feedback =
                            crate::ui::frame_geometry::ViewportFeedback::from_app(&app);
                        super::draw_files_dock(
                            &mut RenderTarget::new(&mut buffer, area),
                            area,
                            &app,
                            &mut geom,
                            &mut feedback,
                            &theme,
                        );
                        if width >= 16 {
                            let header: String =
                                (0..width).map(|x| buffer[(x, 0)].symbol()).collect();
                            assert!(
                                header.contains("FILES") && header.contains("DIFF"),
                                "{header}"
                            );
                        }
                        if height > crate::ui::DOCK_HEADER_ROWS && width == 48 {
                            let row: String = (0..width)
                                .map(|x| buffer[(x, crate::ui::DOCK_HEADER_ROWS)].symbol())
                                .collect();
                            let compact: String =
                                row.chars().filter(|ch| !ch.is_whitespace()).collect();
                            let expected: String = state
                                .label(app.catalog)
                                .chars()
                                .filter(|ch| !ch.is_whitespace())
                                .collect();
                            assert!(compact.contains(&expected), "{code}: {row}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn files_search_and_filter_clear_targets_are_independent() {
        use crate::app::App;
        use crate::files::filter::FileFilter;
        let _env = crate::persist::test_env("files-two-clear-targets");
        let mut app = App::new(100, 30, std::sync::mpsc::channel().0).unwrap();
        app.files_mode = crate::diff::FilesMode::Files;
        app.file_tree.filter = Some(FileFilter::start(
            app.file_tree.root().to_path_buf(),
            std::sync::mpsc::channel().0,
            (0, 0),
        ));
        app.file_tree.filter.as_mut().unwrap().editing = false;
        app.file_search.begin();
        app.file_search.append("src");
        let theme = app.theme.clone();
        let area = Rect::new(0, 0, 48, 12);
        let mut buffer = Buffer::empty(area);
        let mut geom = crate::ui::FrameGeometry::default();
        let mut feedback = crate::ui::frame_geometry::ViewportFeedback::from_app(&app);
        super::draw_files_dock(
            &mut RenderTarget::new(&mut buffer, area),
            area,
            &app,
            &mut geom,
            &mut feedback,
            &theme,
        );
        let search = geom.file_search_clear_rect.expect("search clear");
        let filter = geom.file_filter_clear_rect.expect("filter clear");
        assert_ne!(search, filter);
    }

    #[test]
    fn files_tree_distinguishes_open_file_from_keyboard_preselection() {
        use crate::app::{App, DockKind, Side, ViewKind};
        use crate::files::{Entry, FileView};
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let _env = crate::persist::test_env("files-open-row-highlight");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        let root = app.ws().cwd.clone();
        app.file_tree.set_root(root.clone());
        app.file_tree.apply_dir(
            root.clone(),
            vec![
                Entry {
                    name: "alpha.txt".into(),
                    is_dir: false,
                },
                Entry {
                    name: "beta.txt".into(),
                    is_dir: false,
                },
            ],
        );
        app.move_dock(&DockKind::Files, Side::Right);
        app.sidebars.right.visible = true;
        let pane = app.layout().focus;
        app.views
            .insert(pane, ViewKind::File(FileView::new(root.join("alpha.txt"))));
        app.file_tree.cursor = 1;
        app.files_focused = true;
        let area = Rect::new(0, 0, 30, 6);
        let assert_rows = |app: &mut App, selected: bool, active: bool| {
            let mut buffer = Buffer::empty(area);
            buffer.set_style(area, ratatui::style::Style::new().bg(app.theme.base));
            let theme = app.theme.clone();
            let mut geom = crate::ui::FrameGeometry::default();
            let mut feedback = crate::ui::frame_geometry::ViewportFeedback::from_app(app);
            super::draw_files_dock(
                &mut RenderTarget::new(&mut buffer, area),
                area,
                app,
                &mut geom,
                &mut feedback,
                &theme,
            );
            for (index, rect) in &geom.file_tree_rects {
                let is_selected = selected && *index == 1;
                let is_active = active && *index == 0;
                assert_eq!(
                    buffer[(rect.x, rect.y)].bg,
                    if is_selected {
                        theme.surface1
                    } else if is_active {
                        theme.sel_bg
                    } else {
                        theme.base
                    }
                );
                assert_eq!(
                    buffer[(rect.x + 4, rect.y)].fg,
                    if is_selected || is_active {
                        theme.accent
                    } else {
                        theme.subtext0
                    }
                );
            }
        };
        assert_rows(&mut app, true, true);
        app.handle_file_tree_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_rows(&mut app, false, true);
        assert_eq!(
            app.file_tree.cursor, 1,
            "active highlight does not retarget cursor"
        );

        app.views.insert(
            pane,
            ViewKind::Preview(crate::files::preview::DocumentView::new(
                root.join("alpha.txt"),
                crate::files::preview::PreviewKind::Markdown,
            )),
        );
        assert_rows(&mut app, false, true);
        app.views.remove(&pane);
        app.editor_files.insert(
            pane,
            crate::app::EditorFile {
                path: root.join("alpha.txt"),
                command: "vim".into(),
            },
        );
        assert_rows(&mut app, false, true);
        app.editor_files.remove(&pane);
        assert_rows(&mut app, false, false);
    }

    #[test]
    fn narrow_wrapped_file_shows_overflow_marker_and_following_text() {
        let mut view = crate::files::FileView::new("sample.txt".into());
        view.apply(crate::files::FileLoad::Text(vec!["👩‍💻Z".into()]));
        for (width, first, second) in [(6, "…", "Z"), (7, "👩‍💻", "Z"), (8, "👩‍💻", " ")]
        {
            let area = Rect::new(0, 0, width, 4); // five gutter cells
            let mut buffer = Buffer::empty(area);
            {
                let mut target = RenderTarget::new(&mut buffer, area);
                draw_file_view(&mut target, area, &view, None, false, &Theme::noir());
            }
            assert_eq!(buffer[(5, 0)].symbol(), first, "pane width {width}");
            assert_eq!(buffer[(5, 1)].symbol(), second, "pane width {width}");
            if width == 8 {
                assert_eq!(buffer[(7, 0)].symbol(), "Z");
            }
        }
    }

    #[test]
    fn file_search_styles_complete_graphemes_without_changing_match_bytes() {
        let theme = Theme::noir();
        let line = "xa\u{301}b 👩‍💻!";
        let mut view = crate::files::FileView::new("sample.txt".into());
        let mut search = crate::search::local::LocalSearch::editing();
        search.query = "a".into();
        search.commit();
        let emoji_start = line.find('💻').unwrap();
        search.replace_matches(
            vec![
                crate::search::local::RowMatch {
                    row: 0,
                    byte_start: 1,
                    byte_end: 2,
                    column: 1,
                    width: 1,
                },
                crate::search::local::RowMatch {
                    row: 0,
                    byte_start: emoji_start,
                    byte_end: emoji_start + '💻'.len_utf8(),
                    column: 5,
                    width: 2,
                },
            ],
            1,
            false,
        );
        assert_eq!(
            (search.matches[0].byte_start, search.matches[0].byte_end),
            (1, 2)
        );
        view.search = Some(search);
        let rendered = search_range(&view, 0, line, (0, line.chars().count()), &theme);
        assert!(rendered
            .spans
            .iter()
            .any(|span| span.content == "a\u{301}" && span.style.bg == Some(theme.amber)));
        assert!(rendered
            .spans
            .iter()
            .any(|span| span.content == "👩‍💻" && span.style.bg == Some(theme.accent)));
        let ranges = crate::files::wrap_ranges(line, 2);
        assert!(ranges.iter().any(|&range| {
            let segment = search_range(&view, 0, line, range, &theme);
            segment
                .spans
                .iter()
                .any(|span| span.content == "a\u{301}" && span.style.bg == Some(theme.amber))
        }));
    }

    #[test]
    fn mobile_search_uses_an_inner_footer_only_while_active() {
        assert!(native_footer_visible(false, false));
        assert!(native_footer_visible(false, true));
        assert!(!native_footer_visible(true, false));
        assert!(native_footer_visible(true, true));

        let mut view = crate::files::FileView::new("sample.txt".into());
        view.apply(crate::files::FileLoad::Text(vec!["Needle".into()]));
        view.search = Some(crate::search::local::LocalSearch {
            query: "👩‍💻".repeat(1_024),
            editing: false,
            case_sensitive: true,
            matches: vec![crate::search::local::RowMatch {
                row: 0,
                byte_start: 0,
                byte_end: 6,
                column: 0,
                width: 6,
            }],
            current: 0,
            truncated: true,
        });
        let area = Rect::new(0, 0, 24, 3);
        let mut buffer = Buffer::empty(area);
        {
            let mut target = RenderTarget::new(&mut buffer, area);
            draw_file_view(
                &mut target,
                area,
                &view,
                None,
                true,
                &Theme::quattro_rally(),
            );
        }
        let footer: String = (0..area.width)
            .map(|x| buffer[(x, area.bottom() - 1)].symbol())
            .collect();
        assert!(
            footer.starts_with(" SEARCH 1/1+ Aa "),
            "mobile status: {footer}"
        );
        assert!(footer.contains('/'), "mobile search query: {footer}");
        assert!(footer.ends_with('…'), "mobile query truncation: {footer}");
        assert_eq!(
            mobile_file_search_footer(view.search.as_ref().unwrap(), area.width as usize),
            " SEARCH 1/1+ Aa /👩‍💻👩‍💻👩‍💻…"
        );
    }

    #[test]
    fn mobile_search_footer_prioritizes_status_at_narrow_widths() {
        let search = crate::search::local::LocalSearch {
            query: "needle".repeat(700),
            editing: false,
            case_sensitive: true,
            matches: vec![()],
            current: 0,
            truncated: true,
        };
        let footer = mobile_file_search_footer(&search, 18);
        assert_eq!(crate::ui::display_width(&footer), 18);
        assert!(footer.starts_with(" SEARCH 1/1+ Aa "));
        assert!(footer.ends_with('…'));

        assert_eq!(truncate_graphemes("👩‍💻abc", 3), "👩‍💻…");
    }

    #[test]
    fn diff_note_count_uses_singular_and_plural_labels() {
        assert_eq!(diff_note_count(0), "");
        assert_eq!(diff_note_count(1), "  1 note");
        assert_eq!(diff_note_count(2), "  2 notes");
    }

    #[test]
    fn diff_stats_are_colored_and_right_aligned() {
        let theme = Theme::quattro_rally();
        let area = Rect::new(0, 0, 24, 1);
        let stats = diff_list_stats(Some(114), Some(25), &theme).unwrap();
        let width = stats.width() as u16;
        let mut buffer = Buffer::empty(area);
        {
            let mut target = RenderTarget::new(&mut buffer, area);
            target
                .buffer_mut()
                .set_line(area.right() - width, 0, &stats, width);
        }

        let screen: String = (0..area.width).map(|x| buffer[(x, 0)].symbol()).collect();
        assert!(screen.ends_with("+114 -25"));
        assert_eq!(buffer[(area.right() - width, 0)].fg, theme.mint);
        assert_eq!(buffer[(area.right() - 3, 0)].fg, theme.coral);
        assert_ne!(buffer[(area.right() - width, 0)].bg, theme.accent);
    }

    #[test]
    fn file_selection_highlight_excludes_the_line_number_gutter() {
        let selection = Selection {
            pane: PaneId(1),
            content: Rect::new(2, 1, 20, 4),
            anchor: (9, 1),
            cursor: (12, 3),
            retained: None,
            scrolled: false,
            dragging: true,
        };
        let text_x = 7;

        assert!(!file_selection_contains(&selection, 2, 2, text_x));
        assert!(!file_selection_contains(&selection, 6, 2, text_x));
        assert!(file_selection_contains(&selection, 7, 2, text_x));
        assert!(file_selection_contains(&selection, 12, 3, text_x));
    }
}
