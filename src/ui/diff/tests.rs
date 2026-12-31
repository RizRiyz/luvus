use std::path::{Path, PathBuf};

use ratatui::buffer::Buffer;

use super::*;
use crate::diff::model::{DiffHunk, FileDiff};
use crate::diff::{DiffKey, DiffLayer, RepoPath};

fn test_view(rows: Vec<DiffLine>) -> DiffView {
    let path = RepoPath::from_path(Path::new("src/lib.rs")).unwrap();
    let mut view = DiffView::new(
        PathBuf::from("/repo"),
        DiffKey {
            repo_id: "repo".into(),
            worktree_id: "tree".into(),
            layer: DiffLayer::Worktree,
            old_path: Some(path.clone()),
            new_path: Some(path),
        },
        DiffLayoutPreference::Stack,
        3,
        false,
        false,
    );
    view.stack_indices = rows
        .iter()
        .enumerate()
        .flat_map(|(index, line)| {
            let old = line
                .old_line
                .map(|n| ((crate::diff::DiffSide::Old, n), index));
            let new = line
                .new_line
                .map(|n| ((crate::diff::DiffSide::New, n), index));
            old.into_iter().chain(new)
        })
        .collect();
    view.stack_rows = rows;
    view
}

fn changed_line(kind: DiffLineKind, text: &str) -> DiffLine {
    DiffLine {
        kind,
        old_line: (kind == DiffLineKind::Deletion).then_some(1),
        new_line: (kind == DiffLineKind::Addition).then_some(1),
        text: text.into(),
    }
}

fn options(marker_style: DiffMarkerStyle) -> DiffRenderOptions {
    DiffRenderOptions {
        marker_style,
        color_mode: DiffColorMode::Theme,
    }
}

#[test]
fn structured_tokens_survive_wrapping_and_search_takes_precedence() {
    let theme = Theme::quattro_rally();
    let text = "a新z";
    let mut view = test_view(vec![changed_line(DiffLineKind::Addition, text)]);
    let presentation = crate::diff::provider::parse(br#"{"status":"changed","aligned_lines":[[0,0]],"chunks":[[{"rhs":{"line_number":0,"changes":[{"start":1,"end":4,"content":"\u65b0"}]}}]]}"#, "a旧z", text, 3).unwrap();
    view.load = DiffLoad::Ready(std::sync::Arc::new(FileDiff {
        key: view.key.clone(),
        status: crate::diff::DiffFileStatus::Modified,
        additions: 1,
        deletions: 1,
        binary: false,
        truncated: false,
        omitted_lines: 0,
        hunks: Vec::new(),
        presentation: Some(presentation),
    }));
    let base = Style::new().fg(theme.text);
    let spans = search_fragment_spans(&view, 0, text, 1..4, base, DiffColorMode::Theme, &theme);
    assert_eq!(spans[0].content, "新");
    assert!(spans[0]
        .style
        .add_modifier
        .contains(ratatui::style::Modifier::UNDERLINED));
    view.search_begin();
    view.search_push('新');
    view.search_commit();
    let spans = search_fragment_spans(&view, 0, text, 1..4, base, DiffColorMode::Theme, &theme);
    assert_eq!(spans[0].style.bg, Some(theme.accent));
}

#[test]
fn standard_color_mode_keeps_token_emphasis_off_the_theme() {
    let theme = Theme::quattro_rally();
    let (addition, deletion) = change_colors(DiffColorMode::Standard, &theme);
    assert_ne!(addition, theme.mint);
    assert_ne!(deletion, theme.coral);
    let old = "a旧z";
    let new = "a新z";
    let mut view = test_view(vec![
        changed_line(DiffLineKind::Deletion, old),
        changed_line(DiffLineKind::Addition, new),
    ]);
    let presentation = crate::diff::provider::parse(
        br#"{"status":"changed","aligned_lines":[[0,null],[null,0]],"chunks":[[{"lhs":{"line_number":0,"changes":[{"start":1,"end":4,"content":"\u65e7"}]}},{"rhs":{"line_number":0,"changes":[{"start":1,"end":4,"content":"\u65b0"}]}}]]}"#,
        old,
        new,
        3,
    )
    .unwrap();
    view.load = DiffLoad::Ready(std::sync::Arc::new(FileDiff {
        key: view.key.clone(),
        status: crate::diff::DiffFileStatus::Modified,
        additions: 1,
        deletions: 1,
        binary: false,
        truncated: false,
        omitted_lines: 0,
        hunks: Vec::new(),
        presentation: Some(presentation),
    }));
    let base = Style::new().fg(theme.text);
    let removed = token_fragment_spans(&view, 0, old, 1..4, base, DiffColorMode::Standard, &theme);
    let added = token_fragment_spans(&view, 1, new, 1..4, base, DiffColorMode::Standard, &theme);
    assert_eq!(removed[0].style.fg, Some(deletion));
    assert_eq!(added[0].style.fg, Some(addition));
}

#[test]
fn search_uses_the_diff_footer_including_on_mobile() {
    let mut view = test_view(vec![changed_line(DiffLineKind::Addition, "Needle")]);
    view.search = Some(crate::search::local::LocalSearch {
        query: "Needle".into(),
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

    assert!(diff_footer_visible(true, &view));
    assert_eq!(
        crate::ui::local_search_footer(view.search.as_ref().expect("search")),
        " SEARCH  /Needle · 1/1+ · Aa · n/N match · Ctrl-U clear · Ctrl-I case · Esc cancel"
    );
}

#[test]
fn mobile_footer_shows_git_fallback_reason_without_the_normal_hint() {
    let mut hidden = test_view(vec![changed_line(DiffLineKind::Addition, "same")]);
    assert!(!diff_footer_visible(true, &hidden));
    hidden.load = DiffLoad::Ready(std::sync::Arc::new(FileDiff {
        key: hidden.key.clone(),
        status: crate::diff::DiffFileStatus::Modified,
        additions: 0,
        deletions: 0,
        binary: false,
        truncated: false,
        omitted_lines: 0,
        hunks: Vec::new(),
        presentation: Some(crate::diff::provider::Presentation::git_fallback(
            "cannot start difft: missing",
        )),
    }));
    assert!(diff_footer_visible(true, &hidden));
    let mobile = diff_footer_text(true, &hidden, " [j/k] move  [q] close");
    assert_eq!(mobile, " Git fallback: cannot start difft: missing");
    assert!(!mobile.contains("[j/k]"));
    assert!(diff_footer_text(false, &hidden, " [j/k] move").contains("[j/k]"));
}

#[test]
fn search_highlight_projects_unicode_matches_into_visible_fragments() {
    let theme = Theme::quattro_rally();
    let line = "a界Needle x needle";
    let mut view = test_view(vec![changed_line(DiffLineKind::Addition, line)]);
    view.search_begin();
    for ch in "needle".chars() {
        view.search_push(ch);
    }
    view.search_commit();

    let base = Style::new().fg(theme.text).bg(theme.mantle);
    let full = search_fragment_spans(
        &view,
        0,
        line,
        0..line.len(),
        base,
        DiffColorMode::Theme,
        &theme,
    );
    assert_eq!(
        full.iter()
            .map(|span| span.content.as_ref())
            .collect::<String>(),
        line
    );
    assert!(full
        .iter()
        .any(|span| span.content == "Needle" && span.style.bg == Some(theme.accent)));
    assert!(full
        .iter()
        .any(|span| span.content == "needle" && span.style.bg == Some(theme.amber)));

    let first_end = "a界Nee".len();
    let first = search_fragment_spans(
        &view,
        0,
        line,
        0..first_end,
        base,
        DiffColorMode::Theme,
        &theme,
    );
    let second = search_fragment_spans(
        &view,
        0,
        line,
        first_end..line.len(),
        base,
        DiffColorMode::Theme,
        &theme,
    );
    assert!(first
        .iter()
        .any(|span| span.content == "Nee" && span.style.bg == Some(theme.accent)));
    assert!(second
        .iter()
        .any(|span| span.content == "dle" && span.style.bg == Some(theme.accent)));
}

#[test]
fn auto_and_split_fall_back_at_narrow_widths() {
    assert_eq!(
        effective_layout(DiffLayoutPreference::Auto, SPLIT_MIN_WIDTH - 1),
        DiffLayoutPreference::Stack
    );
    assert_eq!(
        effective_layout(DiffLayoutPreference::Split, SPLIT_MIN_WIDTH - 1),
        DiffLayoutPreference::Stack
    );
    assert_eq!(
        effective_layout(DiffLayoutPreference::Auto, SPLIT_MIN_WIDTH),
        DiffLayoutPreference::Split
    );
}

#[test]
fn wrapping_is_unicode_safe_and_never_returns_zero_rows() {
    assert_eq!(wrapped_text("", 0).collect::<Vec<_>>(), vec![""]);
    assert_eq!(
        wrapped_text("abçd", 2).collect::<Vec<_>>(),
        vec!["ab", "çd"]
    );
    assert_eq!(
        wrapped_text("a界b", 3).collect::<Vec<_>>(),
        vec!["a界", "b"]
    );

    let long = "x".repeat(crate::diff::PATCH_LINE_BYTE_CAP);
    let mut fragments = wrapped_text(&long, 8);
    assert_eq!(fragments.next(), Some("xxxxxxxx"));
    assert_eq!(fragments.offset, 8, "the unseen tail remains unscanned");
}

#[test]
fn personal_note_composer_renders_inside_the_diff_and_owns_the_cursor() {
    let theme = Theme::quattro_rally();
    let area = Rect::new(0, 0, 80, 15);
    let mut view = test_view(vec![changed_line(DiffLineKind::Addition, "new")]);
    view.note_draft = Some("Check this behavior\nbefore merging".into());
    let mut buffer = Buffer::empty(area);
    let cursor = {
        let mut target = RenderTarget::new(&mut buffer, area);
        let end = draw_note_composer(&mut target, area, 1, &view, &theme);
        assert!(end > 1, "the inline editor consumes layout rows");
        target.cursor()
    };
    let screen: String = buffer.content().iter().map(|cell| cell.symbol()).collect();

    assert!(screen.contains("Add personal note"));
    assert!(screen.contains("Check this behavior"));
    assert!(screen.contains("before merging"));
    assert!(screen.contains("Save locally"));
    assert!(
        cursor.is_some(),
        "typing cursor is placed inside the editor"
    );
    assert_eq!(
        note_editor_lines("one\ntwo", 20),
        vec!["one".to_string(), "two".to_string()]
    );
}

#[test]
fn inline_composer_pushes_following_source_rows_down() {
    let theme = Theme::quattro_rally();
    let mut view = test_view(vec![
        DiffLine {
            kind: DiffLineKind::Context,
            old_line: Some(1),
            new_line: Some(1),
            text: "before".into(),
        },
        DiffLine {
            kind: DiffLineKind::Addition,
            old_line: None,
            new_line: Some(2),
            text: "annotated".into(),
        },
        DiffLine {
            kind: DiffLineKind::Context,
            old_line: Some(2),
            new_line: Some(3),
            text: "after".into(),
        },
    ]);
    view.selected = 1;
    view.note_draft = Some("Explain this change".into());
    let area = Rect::new(0, 0, 80, 12);
    let pane = crate::ids::PaneId(11);
    let mut buffer = Buffer::empty(area);
    let mut rects = Vec::new();
    {
        let mut target = RenderTarget::new(&mut buffer, area);
        let mut note_rects = Vec::new();
        let mut hits = DiffInteractionHits {
            pane,
            interactive: false,
            source: &mut rects,
            notes: &mut note_rects,
        };
        draw_stack(
            &mut target,
            area,
            &view,
            &DiffState::default(),
            options(DiffMarkerStyle::Symbols),
            &mut hits,
            &theme,
        );
    }
    let row_text = |y| -> String { (0..area.width).map(|x| buffer[(x, y)].symbol()).collect() };

    assert!(row_text(2).contains("Add personal note"));
    assert!(row_text(7).contains("after"));
    assert!(!row_text(2).contains("after"));
}

#[test]
fn saved_note_card_pushes_following_source_rows_down() {
    let theme = Theme::quattro_rally();
    let rows = vec![
        DiffLine {
            kind: DiffLineKind::Addition,
            old_line: None,
            new_line: Some(2),
            text: "annotated".into(),
        },
        DiffLine {
            kind: DiffLineKind::Context,
            old_line: Some(2),
            new_line: Some(3),
            text: "after".into(),
        },
    ];
    let view = test_view(rows);
    let mut state = DiffState::default();
    state.notes.push(crate::diff::ReviewNote {
        id: "note-inline".into(),
        review_id: "review".into(),
        author: "user".into(),
        kind: crate::diff::NoteKind::Issue,
        body: "Explain this change".into(),
        anchor: crate::diff::notes::NoteAnchor {
            diff_key: view.key.clone(),
            side: DiffSide::New,
            start_line: 2,
            end_line: 2,
            context: "annotated".into(),
            context_sha256: "hash".into(),
        },
        state: NoteState::Open,
        deliveries: Vec::new(),
        revision: 1,
        created_at_ms: 1,
        updated_at_ms: 1,
    });
    let area = Rect::new(0, 0, 80, 10);
    let pane = crate::ids::PaneId(12);
    let mut buffer = Buffer::empty(area);
    let mut rects = Vec::new();
    let mut note_rects = Vec::new();
    {
        let mut target = RenderTarget::new(&mut buffer, area);
        let mut hits = DiffInteractionHits {
            pane,
            interactive: true,
            source: &mut rects,
            notes: &mut note_rects,
        };
        draw_stack(
            &mut target,
            area,
            &view,
            &state,
            options(DiffMarkerStyle::Symbols),
            &mut hits,
            &theme,
        );
    }
    let row_text = |y| -> String { (0..area.width).map(|x| buffer[(x, y)].symbol()).collect() };

    assert!(row_text(1).contains("user note"));
    assert!(row_text(4).contains("after"));
    assert_eq!(rects[1].3.y, 4);
    assert_eq!(
        note_rects,
        vec![(pane, "note-inline".to_string(), Rect::new(3, 1, 74, 3))]
    );
}

#[test]
fn header_keeps_metadata_right_aligned_and_colors_change_counts() {
    let theme = Theme::quattro_rally();
    let area = Rect::new(0, 0, 60, 1);
    let metadata_text = "WORKTREE  +1 -2  11/32  SPLIT";
    let metadata = Line::from(vec![
        Span::styled("WORKTREE  ", Style::new().fg(theme.overlay1)),
        Span::styled("+1", Style::new().fg(theme.mint)),
        Span::styled(" ", Style::new().fg(theme.overlay1)),
        Span::styled("-2", Style::new().fg(theme.coral)),
        Span::styled("  11/32  SPLIT", Style::new().fg(theme.overlay1)),
    ]);
    let mut buffer = Buffer::empty(area);
    {
        let mut target = RenderTarget::new(&mut buffer, area);
        draw_diff_header(&mut target, area, "src/main.rs", metadata, &theme);
    }

    let screen: String = (0..area.width).map(|x| buffer[(x, 0)].symbol()).collect();
    assert!(screen.starts_with(" src/main.rs"));
    assert!(screen.ends_with(metadata_text));
    let metadata_x = area.width - super::super::display_width(metadata_text) as u16;
    let plus_x = metadata_x + "WORKTREE  ".len() as u16;
    let minus_x = plus_x + "+1 ".len() as u16;
    assert_eq!(buffer[(plus_x, 0)].fg, theme.mint);
    assert_eq!(buffer[(minus_x, 0)].fg, theme.coral);
}

#[test]
fn change_markers_are_explicit_in_both_layouts() {
    assert_eq!(line_marker(DiffLineKind::Addition), "+");
    assert_eq!(line_marker(DiffLineKind::Deletion), "-");
    assert_eq!(line_marker(DiffLineKind::Context), " ");
}

#[test]
fn semantic_surfaces_preserve_addition_and_deletion_colors() {
    let theme = Theme::quattro_rally();
    let addition = line_style(DiffLineKind::Addition, false, DiffColorMode::Theme, &theme);
    let deletion = line_style(DiffLineKind::Deletion, false, DiffColorMode::Theme, &theme);
    let selected_addition = line_style(DiffLineKind::Addition, true, DiffColorMode::Theme, &theme);

    assert_ne!(addition.bg, theme.mantle);
    assert_ne!(deletion.bg, theme.mantle);
    assert_ne!(addition.bg, deletion.bg);
    assert_ne!(addition.bg, selected_addition.bg);
    assert_eq!(addition.marker, theme.mint);
    assert_eq!(deletion.marker, theme.coral);
}

#[test]
fn standard_color_mode_uses_stable_red_and_green_on_every_theme() {
    for theme in [Theme::quattro_rally(), Theme::sky()] {
        let addition = line_style(
            DiffLineKind::Addition,
            false,
            DiffColorMode::Standard,
            &theme,
        );
        let deletion = line_style(
            DiffLineKind::Deletion,
            false,
            DiffColorMode::Standard,
            &theme,
        );

        assert_eq!(addition.marker, Color::Rgb(63, 185, 80));
        assert_eq!(deletion.marker, Color::Rgb(248, 81, 73));
        assert_ne!(addition.bg, deletion.bg);
        assert_ne!(addition.bg, theme.mantle);
        assert_ne!(deletion.bg, theme.mantle);
    }
}

#[test]
fn stack_renders_markers_and_tints_the_full_changed_rows() {
    let theme = Theme::quattro_rally();
    let rows = vec![
        changed_line(DiffLineKind::Addition, "new"),
        changed_line(DiffLineKind::Deletion, "old"),
    ];
    let view = test_view(rows);
    let area = Rect::new(0, 0, 20, 2);
    let mut buffer = Buffer::empty(area);
    let pane = crate::ids::PaneId(7);
    let mut rects = Vec::new();
    {
        let mut target = RenderTarget::new(&mut buffer, area);
        let mut note_rects = Vec::new();
        let mut hits = DiffInteractionHits {
            pane,
            interactive: true,
            source: &mut rects,
            notes: &mut note_rects,
        };
        draw_stack(
            &mut target,
            area,
            &view,
            &DiffState::default(),
            options(DiffMarkerStyle::Symbols),
            &mut hits,
            &theme,
        );
    }

    assert_eq!(buffer[(0, 0)].symbol(), "+");
    assert_eq!(buffer[(0, 1)].symbol(), "-");
    assert_eq!(
        buffer[(19, 0)].bg,
        line_style(DiffLineKind::Addition, true, DiffColorMode::Theme, &theme).bg
    );
    assert_eq!(
        buffer[(19, 1)].bg,
        line_style(DiffLineKind::Deletion, false, DiffColorMode::Theme, &theme).bg
    );
    assert_eq!(rects.len(), 2);
    assert_eq!(rects[0], (pane, 0, DiffSide::New, Rect::new(0, 0, 20, 1)));
    assert_eq!(rects[1], (pane, 1, DiffSide::Old, Rect::new(0, 1, 20, 1)));
}

#[test]
fn split_renders_addition_and_deletion_markers_without_line_numbers() {
    let theme = Theme::quattro_rally();
    let view = test_view(Vec::new());
    let area = Rect::new(0, 0, 21, 1);
    let mut buffer = Buffer::empty(area);
    let deletion = changed_line(DiffLineKind::Deletion, "old");
    let addition = changed_line(DiffLineKind::Addition, "new");
    {
        let mut target = RenderTarget::new(&mut buffer, area);
        draw_split_side(
            &mut target,
            Rect::new(0, 0, 10, 1),
            Some(&deletion),
            Some("old"),
            true,
            true,
            false,
            None,
            None,
            &view,
            options(DiffMarkerStyle::Symbols),
            &theme,
        );
        draw_split_side(
            &mut target,
            Rect::new(11, 0, 10, 1),
            Some(&addition),
            Some("new"),
            false,
            true,
            false,
            None,
            None,
            &view,
            options(DiffMarkerStyle::Symbols),
            &theme,
        );
    }

    assert_eq!(buffer[(0, 0)].symbol(), "-");
    assert_eq!(buffer[(11, 0)].symbol(), "+");
    assert_eq!(
        buffer[(9, 0)].bg,
        line_style(DiffLineKind::Deletion, false, DiffColorMode::Theme, &theme).bg
    );
    assert_eq!(
        buffer[(20, 0)].bg,
        line_style(DiffLineKind::Addition, false, DiffColorMode::Theme, &theme).bg
    );
}

#[test]
fn split_wraps_both_sides_inside_their_columns_and_aligns_row_groups() {
    let theme = Theme::quattro_rally();
    let old = DiffLine {
        kind: DiffLineKind::Deletion,
        old_line: Some(7),
        new_line: None,
        text: "abcdefghijklmnopqrst".into(),
    };
    let new = DiffLine {
        kind: DiffLineKind::Addition,
        old_line: None,
        new_line: Some(8),
        text: "new".into(),
    };
    let mut view = test_view(vec![old.clone(), new.clone()]);
    view.preference = DiffLayoutPreference::Split;
    view.split_rows.push(crate::diff::rows::SplitRow {
        old: Some(old),
        new: Some(new),
    });
    view.rebuild_row_indices();
    view.search_begin();
    for ch in "ijkl".chars() {
        view.search_push(ch);
    }
    view.search_commit();
    let area = Rect::new(0, 0, 21, 3);
    let pane = crate::ids::PaneId(12);
    let mut buffer = Buffer::empty(area);
    let mut rects = Vec::new();
    {
        let mut target = RenderTarget::new(&mut buffer, area);
        let mut note_rects = Vec::new();
        let mut hits = DiffInteractionHits {
            pane,
            interactive: true,
            source: &mut rects,
            notes: &mut note_rects,
        };
        draw_split(
            &mut target,
            area,
            &view,
            &DiffState::default(),
            options(DiffMarkerStyle::Symbols),
            &mut hits,
            &theme,
        );
    }
    let row_text = |y| -> String { (0..area.width).map(|x| buffer[(x, y)].symbol()).collect() };

    assert_eq!(row_text(0), "- abcdefgh│+ new     ");
    assert_eq!(row_text(1), "  ijklmnop│          ");
    assert_eq!(buffer[(2, 1)].bg, theme.accent);
    assert_eq!(buffer[(5, 1)].bg, theme.accent);
    assert_eq!(row_text(2), "  qrst    │          ");
    assert_eq!(rects.len(), 6, "both sides own every aligned visual row");
    assert!(rects.iter().all(|(_, _, _, rect)| rect.width == 10));
    assert!(
        (0..area.height).all(|y| buffer[(10, y)].symbol() == "│"),
        "the center divider remains intact across wrapped rows"
    );
}

#[test]
fn narrow_split_fallback_wraps_stack_rows_without_the_wrap_setting() {
    let theme = Theme::quattro_rally();
    let line = DiffLine {
        kind: DiffLineKind::Addition,
        old_line: None,
        new_line: Some(8),
        text: "abcdefghijklmnopqrst".into(),
    };
    let mut view = test_view(vec![line]);
    view.preference = DiffLayoutPreference::Split;
    view.wrap = false;
    view.load = DiffLoad::Ready(std::sync::Arc::new(FileDiff {
        presentation: None,
        key: view.key.clone(),
        status: crate::diff::DiffFileStatus::Modified,
        additions: 1,
        deletions: 0,
        binary: false,
        truncated: false,
        omitted_lines: 0,
        hunks: vec![DiffHunk {
            id: "hunk".into(),
            old_start: 1,
            new_start: 1,
            header: "@@ -1 +1 @@".into(),
            lines: Vec::new(),
        }],
    }));
    let area = Rect::new(0, 0, 10, 5);
    let pane = crate::ids::PaneId(12);
    let mut buffer = Buffer::empty(area);
    let mut source_rects = Vec::new();
    let mut note_rects = Vec::new();
    {
        let mut target = RenderTarget::new(&mut buffer, area);
        draw_diff_view(
            &mut target,
            area,
            pane,
            &view,
            DiffRenderContext {
                state: &DiffState::default(),
                picker: None,
                marker_style: DiffMarkerStyle::Symbols,
                color_mode: DiffColorMode::Theme,
                mobile: false,
                source_hits: &mut source_rects,
                note_hits: &mut note_rects,
            },
            &theme,
        );
    }
    let row_text = |y| -> String { (0..area.width).map(|x| buffer[(x, y)].symbol()).collect() };

    assert_eq!(row_text(1), "+ abcdefgh");
    assert_eq!(row_text(2), "  ijklmnop");
    assert_eq!(row_text(3), "  qrst    ");
    assert_eq!(source_rects.len(), 3);
}

#[test]
fn split_source_hits_preserve_the_clicked_side_and_stack_identity() {
    let theme = Theme::quattro_rally();
    let old = DiffLine {
        kind: DiffLineKind::Deletion,
        old_line: Some(7),
        new_line: None,
        text: "old".into(),
    };
    let new = DiffLine {
        kind: DiffLineKind::Addition,
        old_line: None,
        new_line: Some(8),
        text: "new".into(),
    };
    let mut view = test_view(vec![old.clone(), new.clone()]);
    view.split_rows.push(crate::diff::rows::SplitRow {
        old: Some(old),
        new: Some(new),
    });
    let area = Rect::new(0, 0, 101, 1);
    let pane = crate::ids::PaneId(9);
    let mut buffer = Buffer::empty(area);
    let mut rects = Vec::new();
    {
        let mut target = RenderTarget::new(&mut buffer, area);
        let mut note_rects = Vec::new();
        let mut hits = DiffInteractionHits {
            pane,
            interactive: true,
            source: &mut rects,
            notes: &mut note_rects,
        };
        draw_split(
            &mut target,
            area,
            &view,
            &DiffState::default(),
            options(DiffMarkerStyle::Symbols),
            &mut hits,
            &theme,
        );
    }

    assert_eq!(
        rects,
        vec![
            (pane, 0, DiffSide::Old, Rect::new(0, 0, 50, 1)),
            (pane, 1, DiffSide::New, Rect::new(51, 0, 50, 1)),
        ]
    );
}

#[test]
fn split_renders_old_side_notes_with_their_exact_anchor() {
    let theme = Theme::quattro_rally();
    let context = DiffLine {
        kind: DiffLineKind::Context,
        old_line: Some(7),
        new_line: Some(8),
        text: "same".into(),
    };
    let mut view = test_view(vec![context.clone()]);
    view.split_rows.push(crate::diff::rows::SplitRow {
        old: Some(context.clone()),
        new: Some(context),
    });
    let mut state = DiffState::default();
    state.notes.push(crate::diff::ReviewNote {
        id: "note-1".into(),
        review_id: "review".into(),
        author: "user".into(),
        kind: crate::diff::NoteKind::Issue,
        body: "Keep the old behavior".into(),
        anchor: crate::diff::notes::NoteAnchor {
            diff_key: view.key.clone(),
            side: DiffSide::Old,
            start_line: 7,
            end_line: 7,
            context: "same".into(),
            context_sha256: "hash".into(),
        },
        state: NoteState::Open,
        deliveries: Vec::new(),
        revision: 1,
        created_at_ms: 1,
        updated_at_ms: 1,
    });
    let area = Rect::new(0, 0, 101, 5);
    let mut buffer = Buffer::empty(area);
    let mut rects = Vec::new();
    {
        let mut target = RenderTarget::new(&mut buffer, area);
        let mut note_rects = Vec::new();
        let mut hits = DiffInteractionHits {
            pane: crate::ids::PaneId(10),
            interactive: true,
            source: &mut rects,
            notes: &mut note_rects,
        };
        draw_split(
            &mut target,
            area,
            &view,
            &state,
            options(DiffMarkerStyle::Symbols),
            &mut hits,
            &theme,
        );
    }
    let screen: String = buffer.content().iter().map(|cell| cell.symbol()).collect();

    assert!(screen.contains("user note · src/lib.rs L7 · open"));
    assert!(screen.contains("Keep the old behavior"));
}

#[test]
fn marker_styles_offer_symbols_bars_and_both() {
    assert_eq!(
        gutter_markers(DiffLineKind::Addition, DiffMarkerStyle::Symbols),
        (String::new(), "+ ".to_string())
    );
    assert_eq!(
        gutter_markers(DiffLineKind::Deletion, DiffMarkerStyle::Bars),
        ("▎".to_string(), String::new())
    );
    assert_eq!(
        gutter_markers(DiffLineKind::Addition, DiffMarkerStyle::Both),
        ("▎".to_string(), "+ ".to_string())
    );
    assert_eq!(
        gutter_markers(DiffLineKind::Context, DiffMarkerStyle::Bars),
        (" ".to_string(), String::new())
    );

    let theme = Theme::quattro_rally();
    let area = Rect::new(0, 0, 12, 1);
    let render = |marker_style| {
        let mut buffer = Buffer::empty(area);
        let view = test_view(vec![changed_line(DiffLineKind::Addition, "new")]);
        let mut rects = Vec::new();
        {
            let mut target = RenderTarget::new(&mut buffer, area);
            let mut note_rects = Vec::new();
            let mut hits = DiffInteractionHits {
                pane: crate::ids::PaneId(8),
                interactive: true,
                source: &mut rects,
                notes: &mut note_rects,
            };
            draw_stack(
                &mut target,
                area,
                &view,
                &DiffState::default(),
                options(marker_style),
                &mut hits,
                &theme,
            );
        }
        buffer
    };
    let bars = render(DiffMarkerStyle::Bars);
    assert_eq!(bars[(0, 0)].symbol(), "▎");
    assert_eq!(bars[(1, 0)].symbol(), "n");
    let both = render(DiffMarkerStyle::Both);
    assert_eq!(both[(0, 0)].symbol(), "▎");
    assert_eq!(both[(1, 0)].symbol(), "+");
}
