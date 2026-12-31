use super::*;
use ratatui::backend::TestBackend;
use ratatui::Terminal;

fn row(term: &Terminal<TestBackend>, y: u16) -> String {
    let buffer = term.backend().buffer();
    (0..buffer.area.width)
        .map(|x| buffer.cell((x, y)).map_or(" ", |cell| cell.symbol()))
        .collect()
}

#[test]
fn default_guidance_and_fixed_version_keep_the_existing_edges() {
    let _env = crate::persist::test_env("bar-status-default");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 30, tx).unwrap();
    let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();

    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();

    let status = row(&terminal, 29);
    let prefix = app.prefix.label();
    let guidance = format!(
        "  {prefix}   {}  ·  {prefix} ? {}",
        app.catalog.prefix, app.catalog.all_shortcuts
    );
    assert!(
        status.starts_with(&guidance),
        "unexpected guidance prefix: {status:?}"
    );
    assert!(
        status
            .trim_end()
            .ends_with(concat!("v", env!("CARGO_PKG_VERSION"))),
        "unexpected version suffix: {status:?}"
    );
    let version = app.version_rect.expect("version stays clickable");
    assert_eq!(version.right(), 119);
}

#[test]
fn external_bottom_widgets_and_long_mode_hints_never_cover_version() {
    let _env = crate::persist::test_env("bar-status-fixed-lanes");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let mut segment = crate::bar::BarSegment::text("deploy ready", crate::bar::BarTone::Success);
    segment.action = Some("details".into());
    let widget = crate::bar::BarWidget::new(
        crate::bar::BarWidgetKey::new("example", "deploy"),
        crate::bar::BarRegion::BottomRight,
        vec![segment],
        Vec::new(),
        50,
    )
    .unwrap();
    app.bar.push_widget(widget).unwrap();
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let version = app.version_rect.expect("version stays visible");
    assert!(app.bar.hits.iter().all(|hit| hit.rect.right() <= version.x));

    app.mode = Mode::Prefix;
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    assert_eq!(app.version_rect, Some(version));
    assert!(
        app.bar.hits.is_empty(),
        "mode guidance temporarily owns the middle lane"
    );
}

#[test]
fn prefix_guidance_shows_the_mission_control_binding() {
    let _env = crate::persist::test_env("bar-status-mission");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 24, tx).unwrap();
    app.mode = Mode::Prefix;
    let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();

    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();

    let status = row(&terminal, 23);
    assert_eq!(app.key_for(crate::app::Cmd::OpenMission), "m");
    let mission = format!(
        "{} {}",
        app.key_for(crate::app::Cmd::OpenMission),
        app.catalog.mc_hint
    );
    assert!(
        status.contains(&mission),
        "prefix guidance omitted Mission Control: {status:?}"
    );
}

#[test]
fn prefix_guidance_omits_unbound_mission_control() {
    let _env = crate::persist::test_env("bar-status-mission-unbound");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 24, tx).unwrap();
    app.config
        .keybindings
        .insert(crate::app::Cmd::OpenMission.id().to_string(), String::new());
    app.mode = Mode::Prefix;
    let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();

    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();

    assert!(app.key_for(crate::app::Cmd::OpenMission).is_empty());
    let status = row(&terminal, 23);
    assert!(
        !status.contains(app.catalog.mc_hint),
        "prefix guidance advertised unbound Mission Control: {status:?}"
    );
}

#[test]
fn prefix_guidance_omits_incomplete_compound_bindings() {
    let _env = crate::persist::test_env("bar-status-compound-unbound");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(160, 24, tx).unwrap();
    for command in [
        crate::app::Cmd::SplitRight,
        crate::app::Cmd::NextTab,
        crate::app::Cmd::PrevTab,
    ] {
        app.config
            .keybindings
            .insert(command.id().to_string(), String::new());
    }
    app.mode = Mode::Prefix;
    let mut terminal = Terminal::new(TestBackend::new(160, 24)).unwrap();

    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();

    let status = row(&terminal, 23);
    assert!(
        !status.contains(app.catalog.act_split),
        "prefix guidance advertised a partially bound split: {status:?}"
    );
    assert!(
        !status.contains(&format!("/ {}", app.catalog.act_tab)),
        "prefix guidance advertised an unbound tab pair: {status:?}"
    );
    assert!(compound_hint(&[String::new(), "v".to_string()], "split", &app.theme).is_empty());
    assert!(compound_hint(&[String::new(), String::new()], "tab", &app.theme).is_empty());
}

#[test]
fn files_guidance_matches_tree_and_opened_view_actions() {
    let _env = crate::persist::test_env("bar-status-files");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 24, tx).unwrap();
    app.files_focused = true;
    let theme = app.theme.clone();

    let (line, _) = fixed_guidance(&app, &theme, 120);
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();

    assert!(
        text.contains("Enter open"),
        "unexpected FILES legend: {text}"
    );
    assert!(
        text.contains("a right click"),
        "unexpected FILES legend: {text}"
    );
    assert!(
        !text.contains("x close"),
        "tree legend must not advertise a file-view action: {text}"
    );

    app.files_mode = crate::diff::FilesMode::Diff;
    let (line, _) = fixed_guidance(&app, &theme, 120);
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(text.contains("DIFF"), "unexpected DIFF legend: {text}");
    assert!(
        text.contains("Enter open"),
        "unexpected DIFF legend: {text}"
    );
    assert!(text.contains("f state"), "unexpected DIFF legend: {text}");

    app.files_focused = false;
    let pane = app.layout().focus;
    app.views.insert(
        pane,
        crate::app::ViewKind::File(crate::files::FileView::new("README.md".into())),
    );
    let (line, _) = fixed_guidance(&app, &theme, 120);
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(text.contains("x close"), "unexpected FILE legend: {text}");

    for (mode, expected) in [
        (Mode::Resize, app.catalog.mode_resize),
        (Mode::Prefix, app.catalog.mode_prefix),
    ] {
        app.mode = mode;
        let (line, _) = fixed_guidance(&app, &theme, 120);
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(
            text.contains(expected),
            "{mode:?} controls must override the FILE legend: {text}"
        );
        assert_eq!(
            line.spans[1].content.as_ref(),
            format!(" {expected} "),
            "{mode:?} must own the leading mode label"
        );
    }
}

#[test]
fn file_search_uses_outer_status_guidance() {
    let _env = crate::persist::test_env("bar-status-native-search");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 24, tx).unwrap();
    let pane = app.layout().focus;
    let theme = app.theme.clone();
    let views = vec![crate::app::ViewKind::File(crate::files::FileView::new(
        "sample.txt".into(),
    ))];

    for mut view in views {
        let search = match &mut view {
            crate::app::ViewKind::File(view) => &mut view.search,
            crate::app::ViewKind::Preview(view) => &mut view.search,
            crate::app::ViewKind::Diff(view) => &mut view.search,
        };
        *search = Some(crate::search::local::LocalSearch {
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
        app.views.insert(pane, view);

        let line = fixed_guidance(&app, &theme, 120).0;
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(line.spans[1].content.as_ref(), " SEARCH ");
        assert!(
            text.contains("/Needle 1/1+  Aa"),
            "native search state: {text}"
        );
        assert!(
            text.contains("n/N move"),
            "native search navigation: {text}"
        );
        assert!(text.contains("Ctrl-U clear"), "native search clear: {text}");
        assert!(text.contains("Ctrl-I case"), "native search case: {text}");
        assert!(text.contains("Esc cancel"), "native search cancel: {text}");
    }

    app.mode = Mode::Resize;
    let line = fixed_guidance(&app, &theme, 120).0;
    assert_eq!(
        line.spans[1].content.as_ref(),
        format!(" {} ", app.catalog.mode_resize),
        "focused modes keep precedence over native search"
    );
}

#[test]
fn preview_and_diff_search_leave_the_outer_status_bar_available() {
    let _env = crate::persist::test_env("bar-status-diff-search-footer");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 24, tx).unwrap();
    let pane = app.layout().focus;
    let theme = app.theme.clone();
    let path = crate::diff::RepoPath::from_path(std::path::Path::new("sample.txt"))
        .expect("valid relative path");
    let key = crate::diff::DiffKey {
        repo_id: "repo".into(),
        worktree_id: "tree".into(),
        layer: crate::diff::DiffLayer::Worktree,
        old_path: Some(path.clone()),
        new_path: Some(path),
    };
    let mut view = crate::diff::DiffView::new(
        "/repo".into(),
        key,
        crate::diff::DiffLayoutPreference::Stack,
        3,
        false,
        false,
    );
    view.search = Some(crate::search::local::LocalSearch::editing());
    app.views
        .insert(pane, crate::app::ViewKind::Diff(Box::new(view)));

    let line = fixed_guidance(&app, &theme, 120).0;
    assert_ne!(line.spans[1].content.as_ref(), " SEARCH ");
    assert!(
        line.spans
            .iter()
            .all(|span| !span.content.contains("Ctrl-I")),
        "DIFF search controls belong to the view footer"
    );

    let mut preview = crate::files::preview::DocumentView::new(
        "README.md".into(),
        crate::files::preview::PreviewKind::Markdown,
    );
    preview.search = Some(crate::search::local::LocalSearch::editing());
    app.views
        .insert(pane, crate::app::ViewKind::Preview(preview));
    let line = fixed_guidance(&app, &theme, 120).0;
    assert_ne!(line.spans[1].content.as_ref(), " SEARCH ");
    assert!(
        line.spans
            .iter()
            .all(|span| !span.content.contains("Ctrl-I")),
        "Preview search controls belong to the view footer"
    );
}

#[test]
fn scroll_and_pane_search_guidance_shows_key_hints() {
    let _env = crate::persist::test_env("bar-status-pane-search");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 24, tx).unwrap();
    let pane = app.layout().focus;
    let theme = app.theme.clone();
    let text = |app: &App| {
        fixed_guidance(app, &theme, 120)
            .0
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
    };

    app.scroll_pane = Some(pane);
    let scroll = text(&app);
    assert!(scroll.contains(app.catalog.mode_scroll));
    assert!(
        scroll.contains("/ search"),
        "scroll mode must hint /: {scroll}"
    );
    assert!(
        scroll.contains("q live"),
        "scroll mode must keep live: {scroll}"
    );

    app.pane_search = Some(crate::app::PaneSearch {
        pane,
        owner: crate::app::PaneSearchOwner::Scroll,
        local: crate::search::local::LocalSearch {
            query: "needle".into(),
            editing: true,
            case_sensitive: false,
            matches: Vec::new(),
            current: 0,
            truncated: false,
        },
        saved_scroll: 0,
    });
    let editing = text(&app);
    assert!(editing.contains("SEARCH"), "search mode label: {editing}");
    assert!(editing.contains("/needle▏"), "query caret: {editing}");
    assert!(
        editing.contains("Ctrl-I case"),
        "search must show its case toggle: {editing}"
    );
    assert!(
        !editing.contains(" Aa"),
        "insensitive mode stays quiet: {editing}"
    );
    app.pane_search.as_mut().unwrap().case_sensitive = true;
    let sensitive = text(&app);
    assert!(
        sensitive.contains("/needle▏  Aa"),
        "sensitive mode marks the query: {sensitive}"
    );
    assert!(
        editing.contains("Ctrl-U clear"),
        "editing search must hint Ctrl-U: {editing}"
    );
    assert!(
        editing.contains("Enter select"),
        "editing search must hint Enter: {editing}"
    );
    assert!(
        editing.contains("Esc cancel"),
        "editing search must hint Esc: {editing}"
    );
    assert!(
        !editing.contains("n/N"),
        "editing search must not advertise n/N: {editing}"
    );

    app.pane_search.as_mut().unwrap().editing = false;
    app.pane_search.as_mut().unwrap().matches = vec![
        crate::app::PaneSearchMatch {
            row: 0,
            col: 0,
            width: 6,
        },
        crate::app::PaneSearchMatch {
            row: 2,
            col: 0,
            width: 6,
        },
    ];
    let committed = text(&app);
    assert!(
        committed.contains("/needle 1/2"),
        "match count: {committed}"
    );
    assert!(
        committed.contains("n/N move"),
        "committed search must hint n/N: {committed}"
    );
    assert!(
        committed.contains("Ctrl-U clear"),
        "committed search must hint Ctrl-U: {committed}"
    );
    assert!(committed.contains("Esc cancel"));
    assert!(!committed.contains("Enter select"));
}

#[test]
fn sidebar_guidance_matches_workspace_and_agent_actions() {
    let _env = crate::persist::test_env("bar-status-sidebar-focus");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 24, tx).unwrap();
    let theme = app.theme.clone();

    app.sidebar_focus = Some(SidebarListFocus::Workspaces);
    let (line, _) = fixed_guidance(&app, &theme, 120);
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(text.contains("WORKSPACES"));
    assert!(text.contains("Enter open"));
    assert!(text.contains("/ search"));
    assert!(text.contains("a right click"));

    app.sidebar_focus = Some(SidebarListFocus::Agents);
    let (line, _) = fixed_guidance(&app, &theme, 120);
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(text.contains("AGENTS"));
    assert!(text.contains("/ search"));
    assert!(text.contains("f state"));
    assert!(text.contains("s scope"));
    assert!(text.contains("a right click"));
    assert!(text.contains("Esc back"));

    let (narrow, _) = fixed_guidance(&app, &theme, 24);
    assert!(
        narrow.width() <= 24
            || !narrow
                .spans
                .iter()
                .any(|span| span.content.contains("s scope")),
        "a narrow status row drops hints instead of overflowing"
    );
    let narrow_text: String = narrow
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(
        narrow_text.contains("Esc"),
        "leave stays available:\n{narrow_text}"
    );
}

#[test]
fn session_guidance_tracks_the_focused_selector_and_its_action_menu() {
    let _env = crate::persist::test_env("bar-status-session-focus");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 24, tx).unwrap();
    let theme = app.theme.clone();
    app.named_session_menu = Some(crate::app::session_menu::NamedSessionMenu {
        generation: 1,
        rows: Vec::new(),
        cursor: 0,
        scroll: 0,
        loading: false,
        prompt: None,
        error: None,
        preparing: false,
    });

    let text = |app: &App| {
        fixed_guidance(app, &theme, 120)
            .0
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
    };
    let focused = text(&app);
    assert!(focused.contains("SESSIONS"));
    assert!(focused.contains("j/k move"));
    assert!(focused.contains("Enter open"));
    assert!(focused.contains("a right click"));
    assert!(focused.contains("Esc back"));

    app.session_menu = Some(crate::app::SessionMenu {
        name: "review".into(),
        anchor: (4, 4),
        actions: vec![crate::app::SessionMenuItem::Start],
        items: Vec::new(),
        selected: Some(0),
    });
    let actions = text(&app);
    assert!(actions.contains("Enter select"));
    assert!(!actions.contains("a right click"));

    app.session_menu = None;
    app.named_session_menu.as_mut().unwrap().prompt = Some(String::new());
    let prompt = text(&app);
    assert!(prompt.contains("Enter create"));
    assert!(!prompt.contains("a right click"));
}

#[test]
fn bottom_bar_is_right_aligned_and_capped_at_100_columns() {
    let _env = crate::persist::test_env("bar-status-100");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(200, 24, tx).unwrap();
    app.config.bars.place(crate::bar::CORE_RUNTIME, None);
    let mut segment = crate::bar::BarSegment::text("x".repeat(100), crate::bar::BarTone::Accent);
    segment.action = Some("details".into());
    let widget = crate::bar::BarWidget::new(
        crate::bar::BarWidgetKey::new("example", "wide-bottom"),
        crate::bar::BarRegion::BottomRight,
        vec![segment],
        Vec::new(),
        50,
    )
    .unwrap();
    app.bar.push_widget(widget).unwrap();

    let area = Rect::new(0, 0, 200, 1);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    let mut target = crate::ui::RenderTarget::new(&mut buffer, area);
    let theme = app.theme.clone();
    draw_status(&mut target, area, &mut app, &theme);

    let hit = app.bar.hits.first().expect("bottom widget is visible");
    assert_eq!(hit.rect.width, crate::bar::MAX_BAR_REGION_WIDTH);
    let version = app.version_rect.expect("version remains fixed");
    assert_eq!(hit.rect.right() + 5, version.x);
}
/// Copy mode's guidance is clipped, never wrapped, so a row wider than the
/// space left of the version chip loses its tail silently. Cancel and copy are
/// how you leave the mode with or without the selection, so they have to
/// survive every catalog at the widest count the mode can hold. English alone
/// proves nothing here: it is the shortest of the eight, and the row only fits
/// it by a couple of columns.
#[test]
fn copy_mode_guidance_keeps_copy_and_cancel_in_every_language() {
    let _env = crate::persist::test_env("bar-status-copy-width");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.copy_mode = Some(crate::app::CopyMode {
        pane,
        anchor: (0, 0),
        cursor: (0, 0),
        saved_scroll: 0,
        pending_count: crate::app::COPY_COUNT_MAX,
    });
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    // The real budget, taken from the rendered layout rather than restated.
    let budget = app.version_rect.expect("version stays visible").x;
    let t = app.theme.clone();

    for code in crate::i18n::LANGS {
        app.catalog = crate::i18n::by_code(code);
        let cat = app.catalog;
        let (line, _) = fixed_guidance(&app, &t, budget);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            line.width() <= usize::from(budget),
            "{code} guidance is {} columns for a {budget}-column row:\n{text}",
            line.width()
        );
        assert!(
            text.contains(cat.act_cancel),
            "{code} must still show how to leave:\n{text}"
        );
        assert!(
            text.contains(cat.act_copy),
            "{code} must still show how to copy:\n{text}"
        );
    }

    // Trimming is a last resort, not the normal path: with room to spare the
    // row still carries everything. Without this a always-drop bug would pass.
    app.catalog = crate::i18n::by_code("en");
    if let Some(copy) = app.copy_mode.as_mut() {
        copy.pending_count = 0;
    }
    let (line, _) = fixed_guidance(&app, &t, budget);
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(
        text.contains("/ search")
            && text.contains(app.catalog.act_move)
            && text.contains(app.catalog.copy_anchor),
        "an uncrowded row keeps its optional hints:\n{text}"
    );
}
