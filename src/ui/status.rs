//! The bottom status line. Fixed guidance owns the left edge, Luvus Bar owns
//! the flexible middle, and the clickable version stays fixed at the right.

use super::*;
use crate::app::SidebarListFocus;

pub(super) fn draw_status(f: &mut RenderTarget, area: Rect, app: &mut App, t: &Theme) {
    if area.height == 0 {
        return;
    }
    f.render_widget(Block::new().style(Style::new().bg(t.crust)), area);
    app.version_rect = None;

    let version_text = concat!("v", env!("CARGO_PKG_VERSION"));
    let dot = if app.update_available.is_some() {
        " ●"
    } else {
        ""
    };
    let click_w = display_width(version_text).saturating_add(display_width(dot)) as u16;
    let version = if click_w < area.width {
        let rect = Rect::new(area.right().saturating_sub(click_w + 1), area.y, click_w, 1);
        app.version_rect = Some(rect);
        let hovered = app
            .hover
            .is_some_and(|(x, y)| rect.contains(Position::new(x, y)));
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    version_text,
                    Style::new().fg(if hovered { t.accent } else { t.subtext1 }),
                ),
                Span::styled(dot, Style::new().fg(t.accent).bold()),
                Span::raw(" "),
            ])),
            Rect::new(rect.x, area.y, click_w + 1, 1),
        );
        Some(rect)
    } else {
        None
    };

    let left_limit = version.map_or(area.right(), |rect| rect.x);
    let (left, show_bar) = fixed_guidance(app, t, left_limit.saturating_sub(area.x));
    let left_width = left.width() as u16;
    f.render_widget(
        Paragraph::new(left),
        Rect::new(area.x, area.y, left_limit.saturating_sub(area.x), 1),
    );

    let Some(version) = version else { return };
    if !show_bar {
        return;
    }
    const GAP: u16 = 5;
    let separator_x = version.x.saturating_sub(GAP);
    let start = area.x.saturating_add(left_width);
    let budget = separator_x
        .saturating_sub(start)
        .min(crate::bar::MAX_BAR_REGION_WIDTH);
    if budget == 0 {
        return;
    }
    let (hits, overflow, visible) = {
        let candidates =
            app.bar
                .widgets_for(crate::bar::BarRegion::BottomRight, &app.config.bars, false);
        let layout = crate::bar::compose(&candidates, budget, crate::bar::MAX_BAR_WIDGET_WIDTH);
        let visible = !layout.is_empty();
        let (hits, overflow) = crate::bar::render::draw_region(
            f,
            Rect::new(separator_x.saturating_sub(budget), area.y, budget, 1),
            crate::bar::BarRegion::BottomRight,
            &candidates,
            &layout,
            t,
        );
        (hits, overflow, visible)
    };
    app.bar.hits.extend(hits);
    if let Some(overflow) = overflow {
        app.bar.overflow_hits.push(overflow);
    }
    if visible {
        f.render_widget(
            Paragraph::new(Span::styled("  ·  ", Style::new().fg(t.overlay0))),
            Rect::new(separator_x, area.y, GAP, 1),
        );
    }
}

fn fixed_guidance(app: &App, t: &Theme, budget: u16) -> (Line<'static>, bool) {
    let cat = app.catalog;
    let mut left = vec![Span::raw(" ")];
    if let Some(search) = app.pane_search.as_ref() {
        return (local_search_guidance(&search.local, cat, t), false);
    }
    if app.scroll_pane.is_some() {
        left.push(mode_label(cat.mode_scroll, t));
        left.push(Span::raw("  "));
        left.extend(hint("1-9", cat.scroll_jump, t));
        left.extend(hint("j/k f/b ↑↓", cat.act_scroll, t));
        left.extend(hint("g/G", cat.scroll_ends, t));
        left.extend(hint("/", cat.act_search, t));
        left.extend(hint("q", cat.scroll_live, t));
        return (Line::from(left), false);
    }
    if let Some(copy) = app.copy_mode {
        // Vim's showcmd: a typed count is invisible otherwise, so `12j` looks
        // like a dead keypress until the motion lands.
        let count = (copy.pending_count > 0).then(|| copy.pending_count.to_string());
        // The row is clipped, never wrapped, and a translated hint set plus a
        // pending count outgrows 80 columns in most catalogs. The two hints that
        // have to survive that are how you leave with the selection and how you
        // leave without it, so these give way instead, last one first. Arrows are
        // guessable in a selection mode and the anchor is a refinement; being
        // unable to find `q` is not recoverable by guessing.
        let optional = [
            ("/", cat.act_search),
            ("hjkl arrows", cat.act_move),
            ("v", cat.copy_anchor),
        ];
        let mut keep = optional.len();
        loop {
            let line = copy_guidance(cat, t, count.as_deref(), &optional[..keep]);
            if keep == 0 || line.width() <= usize::from(budget) {
                return (line, false);
            }
            keep -= 1;
        }
    }
    if let Some(menu) = app.named_session_menu.as_ref() {
        let label = cat.named_sessions.to_uppercase();
        left.push(mode_label(&label, t));
        left.push(Span::raw("  "));
        if menu.prompt.is_some() {
            left.extend(hint("Enter", cat.act_create, t));
        } else {
            left.extend(hint("j/k", cat.act_move, t));
            left.extend(hint(
                "Enter",
                if app.session_menu.is_some() {
                    cat.act_select
                } else {
                    cat.act_open_menu
                },
                t,
            ));
            if app.session_menu.is_none() {
                left.extend(hint("a", cat.act_right_click, t));
            }
        }
        left.extend(hint("Esc", cat.act_back, t));
        return (Line::from(left), false);
    }
    if let Some(focus) = app.sidebar_focus {
        let agents = focus == SidebarListFocus::Agents;
        // Drop the least important hint first. Esc stays: it is how the dock
        // is left. A narrow status row clips by omitting hints, never by
        // wrapping or panicking.
        let mut optional = vec![("/", cat.act_search), ("\\", cat.act_filter)];
        if agents {
            optional.push(("f", cat.act_state));
            optional.push(("s", cat.act_scope));
        }
        optional.push(("a", cat.act_right_click));
        let mut keep = optional.len();
        loop {
            let mut row = vec![
                Span::raw(" "),
                mode_label(if agents { cat.agents } else { cat.workspaces }, t),
                Span::raw("  "),
            ];
            row.extend(hint("j/k", cat.act_move, t));
            row.extend(hint("Enter", cat.act_open_menu, t));
            for (key, word) in &optional[..keep] {
                row.extend(hint(key, word, t));
            }
            row.extend(hint("Esc", cat.act_back, t));
            let line = Line::from(row);
            if line.width() <= usize::from(budget) {
                return (line, false);
            }
            if keep == 0 {
                return (escape_guidance(cat, t, budget), false);
            }
            keep -= 1;
        }
    }
    if app.files_focused {
        let diff = app.files_mode == crate::diff::FilesMode::Diff;
        left.push(mode_label(if diff { "DIFF" } else { "FILES" }, t));
        left.push(Span::raw("  "));
        if !diff && app.file_tree.filter.is_some() {
            left.extend(hint("↑/↓", cat.act_move, t));
            left.extend(hint("Enter", cat.act_right_click, t));
            left.extend(hint("Esc", cat.act_back, t));
            return (Line::from(left), false);
        }
        let mut optional = vec![("/", cat.act_search), ("\\", cat.act_filter)];
        if diff {
            optional.push(("f", cat.act_state));
        }
        optional.push(("a", cat.act_right_click));
        let mut keep = optional.len();
        loop {
            let mut row = vec![
                Span::raw(" "),
                mode_label(if diff { "DIFF" } else { "FILES" }, t),
                Span::raw("  "),
            ];
            row.extend(hint(if diff { "j/k" } else { "hjkl" }, cat.act_move, t));
            row.extend(hint("Enter", cat.act_open_menu, t));
            for (key, word) in &optional[..keep] {
                row.extend(hint(key, word, t));
            }
            row.extend(hint("Esc", cat.act_back, t));
            let line = Line::from(row);
            if line.width() <= usize::from(budget) {
                return (line, false);
            }
            if keep == 0 {
                return (escape_guidance(cat, t, budget), false);
            }
            keep -= 1;
        }
    }
    let focused_view = app
        .workspaces
        .get(app.active_ws)
        .and_then(|workspace| workspace.tabs.get(workspace.active_tab))
        .and_then(|tab| app.views.get(&tab.layout.focus));
    if app.mode == Mode::Normal {
        let native_search = match focused_view {
            Some(crate::app::ViewKind::File(view)) => view.search.as_ref(),
            Some(crate::app::ViewKind::Preview(_) | crate::app::ViewKind::Diff(_)) | None => None,
        };
        if let Some(search) = native_search {
            return (local_search_guidance(search, cat, t), false);
        }
        if matches!(focused_view, Some(crate::app::ViewKind::File(_))) {
            left.push(mode_label("FILE", t));
            left.push(Span::raw("  "));
            left.extend(hint("j/k", cat.act_scroll, t));
            left.extend(hint("/", cat.act_search, t));
            left.extend(hint("y", cat.act_copy, t));
            left.extend(hint("x", cat.act_close, t));
            return (Line::from(left), false);
        }
    }
    if app.mode == Mode::Resize {
        left.push(mode_label(cat.mode_resize, t));
        left.push(Span::styled(
            format!("  {}", cat.mode_resize_hint),
            Style::new().fg(t.subtext0),
        ));
        return (Line::from(left), false);
    }
    if app.mode == Mode::PaneNavigate {
        let label = match app.pane_navigation.map(|navigation| navigation.candidate) {
            Some(PaneNavigationTarget::Pane(pane)) => format!("{} p{}", cat.pane, pane.0),
            Some(PaneNavigationTarget::Commander) => cat.commander_title.to_string(),
            None => cat.pane.to_string(),
        };
        left.push(mode_label(&label, t));
        left.push(Span::raw("  "));
        left.extend(hint("←↓↑→", cat.act_move, t));
        left.extend(hint("Enter", cat.act_select, t));
        left.extend(hint("Esc", cat.act_back, t));
        return (Line::from(left), false);
    }

    let key = |command: crate::app::Cmd| app.key_for(command);
    let prefix = app.prefix.label();
    if app.mode == Mode::Prefix {
        left.push(mode_label(cat.mode_prefix, t));
        left.push(Span::raw("  "));
        left.extend(hint("?", cat.all_keys, t));
        left.extend(hint("←↓↑→", cat.pane, t));
        left.extend(compound_hint(
            &[
                key(crate::app::Cmd::SplitRight),
                key(crate::app::Cmd::SplitDown),
            ],
            cat.act_split,
            t,
        ));
        left.extend(hint(&key(crate::app::Cmd::ClosePane), cat.act_close, t));
        left.extend(hint(&key(crate::app::Cmd::NewTab), cat.act_new_tab, t));
        left.extend(compound_hint(
            &[key(crate::app::Cmd::NextTab), key(crate::app::Cmd::PrevTab)],
            cat.act_tab,
            t,
        ));
        left.extend(hint(&key(crate::app::Cmd::OpenMission), cat.mc_hint, t));
        left.extend(hint(&key(crate::app::Cmd::NewWorkspace), cat.workspace, t));
        left.extend(hint(&key(crate::app::Cmd::OpenGit), "git", t));
        left.extend(hint(&key(crate::app::Cmd::OpenBoard), "orch", t));
        left.extend(hint(&key(crate::app::Cmd::GlobalSearch), cat.act_search, t));
        return (Line::from(left), false);
    }

    left.push(Span::styled(
        format!(" {prefix} "),
        Style::new().fg(t.crust).bg(t.accent).bold(),
    ));
    left.push(Span::styled(
        format!("  {}", cat.prefix),
        Style::new().fg(t.subtext0),
    ));
    left.push(Span::styled("  ·  ", Style::new().fg(t.overlay0)));
    left.extend(hint(&format!("{prefix} ?"), cat.all_shortcuts, t));
    (Line::from(left), true)
}

fn local_search_guidance<M>(
    search: &crate::search::local::LocalSearch<M>,
    cat: &'static crate::i18n::Catalog,
    t: &Theme,
) -> Line<'static> {
    let mut row = vec![
        Span::raw(" "),
        mode_label(&cat.act_search.to_uppercase(), t),
        Span::raw("  "),
    ];
    let query = if search.editing {
        format!("/{}▏", search.query)
    } else if search.matches.is_empty() {
        format!("/{} 0/0", search.query)
    } else {
        format!(
            "/{} {}/{}{}",
            search.query,
            search.current + 1,
            search.matches.len(),
            if search.truncated { "+" } else { "" }
        )
    };
    row.push(Span::styled(query, Style::new().fg(t.text).bold()));
    if search.case_sensitive {
        row.push(Span::styled("  Aa", Style::new().fg(t.overlay1)));
    }
    row.push(Span::raw("  "));
    row.extend(hint("Ctrl-I", cat.act_case, t));
    row.extend(hint("Ctrl-U", cat.act_clear, t));
    if search.editing {
        row.extend(hint("Enter", cat.act_select, t));
    } else if !search.matches.is_empty() {
        row.extend(hint("n/N", cat.act_move, t));
    }
    row.extend(hint("Esc", cat.act_cancel, t));
    Line::from(row)
}

fn escape_guidance(cat: &crate::i18n::Catalog, t: &Theme, budget: u16) -> Line<'static> {
    let full = Line::from(hint("Esc", cat.act_back, t));
    if full.width() <= usize::from(budget) {
        full
    } else {
        Line::from(Span::styled(
            crate::ui::truncate("Esc", usize::from(budget)),
            Style::new().fg(t.accent),
        ))
    }
}

fn mode_label(label: &str, t: &Theme) -> Span<'static> {
    Span::styled(
        format!(" {label} "),
        Style::new().fg(t.crust).bg(t.accent).bold(),
    )
}

/// Render one actionable status hint, omitting commands the user explicitly unbound.
fn hint(key: &str, word: &str, t: &Theme) -> Vec<Span<'static>> {
    if key.is_empty() {
        return Vec::new();
    }

    vec![
        Span::styled(key.to_string(), Style::new().fg(t.accent).bold()),
        Span::styled(format!(" {word}   "), Style::new().fg(t.subtext0)),
    ]
}

/// Copy mode's guidance row carrying `optional` hints. The mode label, the copy
/// key and the cancel key are always present; the caller trims `optional` down
/// until the row fits the width it actually has.
fn copy_guidance(
    cat: &'static crate::i18n::Catalog,
    t: &Theme,
    count: Option<&str>,
    optional: &[(&str, &str)],
) -> Line<'static> {
    let mut row = vec![
        Span::raw(" "),
        mode_label(cat.mode_copy, t),
        Span::raw("  "),
    ];
    if let Some(count) = count {
        row.extend(hint(count, cat.copy_count, t));
    }
    for (key, word) in optional {
        row.extend(hint(key, word, t));
    }
    row.extend(hint("y", cat.act_copy, t));
    row.extend(hint("q", cat.act_cancel, t));
    Line::from(row)
}

/// Render a slash-separated hint only when every constituent command is bound.
fn compound_hint(keys: &[String], word: &str, t: &Theme) -> Vec<Span<'static>> {
    if keys.iter().any(String::is_empty) {
        return Vec::new();
    }

    hint(&keys.join("/"), word, t)
}

#[cfg(test)]
mod tests;
