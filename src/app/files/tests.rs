use super::*;
use crate::app::{DockKind, FileMenu, FileMenuItem, Side};
use crate::layout::Axis;
use ratatui::{backend::TestBackend, Terminal};

#[test]
fn a_held_modified_copy_or_wrap_key_acts_once() {
    use ratatui::crossterm::event::KeyEventKind;

    let _env = crate::persist::test_env("file-view-modified-copy-repeat");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let mut view = crate::files::FileView::new("sample.txt".into());
    view.apply(crate::files::FileLoad::Text(vec!["text".into()]));
    app.views.insert(pane, ViewKind::File(view));
    let phase = |code, kind| {
        crate::event::AppEvent::Key(KeyEvent::new_with_kind(code, KeyModifiers::CONTROL, kind))
    };

    app.handle_event(phase(KeyCode::Char('y'), KeyEventKind::Press));
    assert_eq!(app.pending_clipboard.as_deref(), Some("text"));
    app.pending_clipboard = None;
    app.handle_event(phase(KeyCode::Char('y'), KeyEventKind::Repeat));
    assert!(app.pending_clipboard.is_none(), "one copy per press");

    let wrap = |app: &App| match &app.views[&pane] {
        ViewKind::File(view) => view.wrap,
        _ => panic!("file view retained"),
    };
    app.handle_event(phase(KeyCode::Char('w'), KeyEventKind::Press));
    let toggled = wrap(&app);
    app.handle_event(phase(KeyCode::Char('w'), KeyEventKind::Repeat));
    assert_eq!(wrap(&app), toggled, "one wrap toggle per press");
}

#[test]
fn file_search_consumes_non_search_shortcuts_before_and_after_commit() {
    let _env = crate::persist::test_env("file-search-input-ownership");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let mut view = crate::files::FileView::new("sample.txt".into());
    view.apply(crate::files::FileLoad::Text(vec![
        "needle".into(),
        "middle".into(),
        "needle".into(),
    ]));
    view.search_begin();
    view.search.as_mut().unwrap().extend_text("needle");
    app.views.insert(pane, ViewKind::File(view));

    for key in ['j', 'w', 'y', 'c', 'q', 'x'] {
        assert!(app.handle_file_key(pane, KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE)));
    }
    let ViewKind::File(view) = &app.views[&pane] else {
        panic!("file view retained");
    };
    assert_eq!(view.scroll, 0);
    assert!(view.wrap);
    assert!(view.search.as_ref().unwrap().editing);
    assert!(app.pending_clipboard.is_none());

    app.handle_file_key(
        pane,
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
    );
    for ch in "needle".chars() {
        app.handle_file_key(pane, KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    app.handle_file_key(pane, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    for key in ['j', 'w', 'y', 'c', 'q', 'x'] {
        assert!(app.handle_file_key(pane, KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE)));
    }
    let ViewKind::File(view) = &app.views[&pane] else {
        panic!("file view retained");
    };
    assert_eq!(view.scroll, 0);
    assert!(view.wrap);
    assert!(!view.search.as_ref().unwrap().editing);
    assert!(app.pending_clipboard.is_none());

    app.handle_file_key(pane, KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
    let ViewKind::File(view) = &app.views[&pane] else {
        panic!("file view retained");
    };
    assert_eq!(view.search.as_ref().unwrap().current, 1);

    app.handle_file_key(pane, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    let ViewKind::File(view) = &app.views[&pane] else {
        panic!("file view retained");
    };
    assert!(view.search.is_none());
}

#[test]
fn files_focus_restores_last_side_across_restart() {
    let _env = crate::persist::test_env("files-toggle-side");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    assert!(app.move_dock(&DockKind::Files, Side::Right));
    assert_eq!(app.sidebars.side_of(&DockKind::Files), Some(Side::Right));
    app.unmount_dock(&DockKind::Files);
    app.flush_config_for_test(&_rx);
    assert_eq!(app.sidebars.side_of(&DockKind::Files), None);
    assert_eq!(
        app.config
            .sidebars
            .as_ref()
            .and_then(|sidebars| sidebars.files_side),
        Some(Side::Right),
        "hiding FILES keeps its last placement in config"
    );

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut reopened = App::new(80, 24, tx).unwrap();
    assert_eq!(reopened.sidebars.side_of(&DockKind::Files), None);
    reopened.run_cmd(crate::app::Cmd::ToggleFiles);
    assert_eq!(
        reopened.sidebars.side_of(&DockKind::Files),
        Some(Side::Right),
        "showing FILES restores the persisted side"
    );
    assert!(
        reopened.sidebars.right.visible,
        "showing FILES also reveals its sidebar"
    );
}

#[test]
fn files_focus_mounts_the_dock_and_reveals_its_remembered_side() {
    let _env = crate::persist::test_env("files-keyboard-focus");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.move_dock(&DockKind::Files, Side::Right));
    app.unmount_dock(&DockKind::Files);
    app.sidebars.right.visible = false;

    app.run_cmd(crate::app::Cmd::ToggleFiles);

    assert!(app.files_focused);
    assert_eq!(app.files_mode, crate::diff::FilesMode::Files);
    assert_eq!(app.sidebars.side_of(&DockKind::Files), Some(Side::Right));
    assert!(app.sidebars.right.visible);

    app.run_cmd(crate::app::Cmd::ToggleFiles);
    assert!(
        app.files_focused,
        "the command focuses instead of hiding FILES"
    );
    assert_eq!(app.sidebars.side_of(&DockKind::Files), Some(Side::Right));
}

#[test]
fn files_horizontal_navigation_updates_the_stable_path() {
    let _env = crate::persist::test_env("files-horizontal-located");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let root = seed_keyboard_tree(&mut app);
    app.file_located = Some(root.join("src"));
    app.file_tree.cursor = 0;
    app.handle_file_tree_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    app.handle_file_tree_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(app.file_located.as_ref(), Some(&root.join("src/main.rs")));
    app.handle_file_tree_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        app.views.get(&app.layout().focus),
        Some(ViewKind::File(view)) if view.path.ends_with("main.rs")
    ));
}

#[test]
fn files_root_change_drops_the_previous_stable_path() {
    let _env = crate::persist::test_env("files-root-located");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let root = seed_keyboard_tree(&mut app);
    app.file_located = Some(root.join("src"));
    app.move_dock(&DockKind::Files, Side::Right);
    // The right sidebar starts hidden; FILES follows the root while shown.
    app.sidebars.get_mut(Side::Right).visible = true;
    app.workspaces[0].cwd = PathBuf::from("/other-workspace");
    app.follow_active_file_root();
    assert!(app.file_located.is_none());
    app.file_tree.apply_dir(
        PathBuf::from("/other-workspace"),
        vec![crate::files::Entry {
            name: "other.txt".into(),
            is_dir: false,
        }],
    );
    app.files_focused = true;
    app.handle_file_tree_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        app.views.get(&app.layout().focus),
        Some(ViewKind::File(view)) if view.path.ends_with("other.txt")
    ));
}

fn seed_keyboard_tree(app: &mut App) -> PathBuf {
    let root = PathBuf::from("keyboard-project");
    app.file_tree.set_root(root.clone());
    app.file_tree.apply_dir(
        root.clone(),
        vec![
            crate::files::Entry {
                name: "src".to_string(),
                is_dir: true,
            },
            crate::files::Entry {
                name: "README.md".to_string(),
                is_dir: false,
            },
            crate::files::Entry {
                name: "notes.txt".to_string(),
                is_dir: false,
            },
        ],
    );
    app.file_tree.apply_dir(
        root.join("src"),
        vec![crate::files::Entry {
            name: "main.rs".to_string(),
            is_dir: false,
        }],
    );
    app.files_area = ratatui::layout::Rect::new(0, 0, 30, 3);
    app.files_focused = true;
    root
}

#[test]
fn files_filter_finds_collapsed_paths_and_restores_tree_after_actions() {
    let _env = crate::persist::test_env("files-filter-workflow");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let root = std::env::temp_dir().join(format!("luvus-filter-workflow-{}", std::process::id()));
    std::fs::create_dir_all(root.join("nested/deep")).unwrap();
    let path = root.join("nested/deep/unique_filter.rs");
    std::fs::write(&path, "fixture").unwrap();
    app.file_tree.set_root(root.clone());
    app.file_tree.apply_dir(
        root.clone(),
        vec![crate::files::Entry {
            name: "nested".into(),
            is_dir: true,
        }],
    );
    app.files_focused = true;
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    app.handle_file_tree_key(key(KeyCode::Char('\\')));
    assert!(app.handle_event(AppEvent::Paste("uq\nfltr".into())));
    assert_eq!(app.file_tree.filter.as_ref().unwrap().query, "uqfltr");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while app.file_tree.filter.as_ref().unwrap().loading {
        let event = rx
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .unwrap();
        app.handle_event(event);
    }
    assert_eq!(app.file_tree.visible_rows().len(), 1);
    assert_eq!(app.file_tree.visible_rows()[0].path, path);
    let rows = app.file_tree.visible_rows().to_vec();
    app.handle_file_tree_key(key(KeyCode::Enter));
    assert_eq!(app.file_menu.as_ref().unwrap().path, path);
    app.handle_file_menu_key(key(KeyCode::Esc));
    assert!(app.files_focused);
    assert!(app.file_tree.filter.is_none());
    assert_eq!(app.file_tree.visible_rows().len(), 1);
    assert!(!app.file_tree.visible_rows()[0].expanded);
    app.handle_file_tree_key(key(KeyCode::Char('\\')));
    let filter = app.file_tree.filter.as_ref().unwrap();
    app.handle_event(AppEvent::FileFilterResults {
        instance: filter.instance,
        generation: filter.generation,
        rows,
        partial: false,
    });
    app.handle_file_tree_key(key(KeyCode::Enter));
    app.file_menu_action_pub(FileMenuItem::OpenReadonly);
    assert!(app.file_menu.is_none());
    assert!(app.file_tree.filter.is_none());
    assert!(!app.file_tree.visible_rows()[0].expanded);
    assert!(!app.files_focused);
    assert!(
        matches!(app.views.get(&app.layout().focus), Some(ViewKind::File(view)) if view.path == path)
    );
    app.files_focused = true;
    app.handle_file_tree_key(key(KeyCode::Char('\\')));
    app.handle_file_tree_key(key(KeyCode::Esc));
    assert!(app.file_tree.filter.is_none());
    assert!(app.files_focused);
    app.handle_file_tree_key(key(KeyCode::Esc));
    assert!(!app.files_focused);
    std::fs::remove_dir_all(root).unwrap();
}

fn retained_filter(app: &mut App, path: PathBuf) {
    app.handle_file_tree_key(KeyEvent::new(KeyCode::Char('\\'), KeyModifiers::NONE));
    let filter = app.file_tree.filter.as_mut().unwrap();
    filter.loading = false;
    filter.rows = vec![crate::files::VisibleRow {
        path,
        name: "match".into(),
        depth: 1,
        is_dir: false,
        expanded: false,
        loading: false,
    }];
    app.handle_file_tree_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
}

#[test]
fn enter_and_the_action_menu_act_on_the_clicked_row() {
    let _env = crate::persist::test_env("files-click-selection");
    let mut app = App::new(80, 24, std::sync::mpsc::channel().0).unwrap();
    let root = seed_keyboard_tree(&mut app);
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    app.handle_file_tree_key(key(KeyCode::Down));
    app.handle_file_tree_key(key(KeyCode::Down));
    assert_eq!(app.file_located, Some(root.join("notes.txt")));

    app.file_row_activate(0, OpenTarget::Preview);
    assert_eq!(app.file_located, Some(root.join("src")));
    assert_eq!(app.selected_file_row(), Some(0));
    assert!(app.file_tree.visible_rows()[0].expanded);

    app.handle_file_tree_key(key(KeyCode::Char('a')));
    assert_eq!(
        app.file_menu.take().map(|menu| menu.path),
        Some(root.join("src")),
        "the menu must not target the row selected before the click"
    );
    app.handle_file_tree_key(key(KeyCode::Enter));
    assert!(
        !app.file_tree.visible_rows()[0].expanded,
        "Enter toggles the clicked folder"
    );
    assert!(app.views.is_empty(), "no file was opened");
}

#[test]
fn the_selected_file_keeps_its_row_when_files_appear_above_it() {
    let _env = crate::persist::test_env("files-refresh-selection");
    let mut app = App::new(80, 24, std::sync::mpsc::channel().0).unwrap();
    let root = seed_keyboard_tree(&mut app);
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    app.handle_file_tree_key(key(KeyCode::Down));
    app.handle_file_tree_key(key(KeyCode::Down));
    let entry = |name: &str, is_dir| crate::files::Entry {
        name: name.into(),
        is_dir,
    };
    app.handle_event(AppEvent::DirRead {
        path: root.clone(),
        entries: Some(vec![
            entry("src", true),
            entry("README.md", false),
            entry("added.txt", false),
            entry("notes.txt", false),
        ]),
    });
    let row = app.selected_file_row().expect("still selected");
    assert_eq!(
        app.file_tree.visible_rows()[row].path,
        root.join("notes.txt")
    );
    app.handle_file_tree_key(key(KeyCode::Char('a')));
    assert_eq!(
        app.file_menu.take().map(|menu| menu.path),
        Some(root.join("notes.txt"))
    );
}

#[test]
fn renaming_or_deleting_the_selected_file_moves_the_selection() {
    let _env = crate::persist::test_env("files-mutation-selection");
    let mut app = App::new(80, 24, std::sync::mpsc::channel().0).unwrap();
    let root = seed_keyboard_tree(&mut app);
    app.file_located = Some(root.join("src/main.rs"));
    app.follow_file_mutation(&root.join("src"), Some(&root.join("lib")));
    assert_eq!(
        app.file_located,
        Some(root.join("lib/main.rs")),
        "a renamed folder carries the selection inside it"
    );
    app.follow_file_mutation(&root.join("other.txt"), None);
    assert_eq!(app.file_located, Some(root.join("lib/main.rs")));
    app.follow_file_mutation(&root.join("lib/main.rs"), None);
    assert_eq!(app.file_located, None);
    assert!(
        app.selected_file_row().is_some(),
        "the row under the cursor is selected after a deletion"
    );
}

#[test]
fn canceling_a_file_menu_does_not_adopt_a_replacement_row() {
    let _env = crate::persist::test_env("files-menu-cancel-selection");
    let mut app = App::new(80, 24, std::sync::mpsc::channel().0).unwrap();
    let root = seed_keyboard_tree(&mut app);
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let notes = root.join("notes.txt");
    app.handle_file_tree_key(key(KeyCode::Down));
    app.handle_file_tree_key(key(KeyCode::Down));
    assert_eq!(app.file_located.as_deref(), Some(notes.as_path()));
    app.handle_file_tree_key(key(KeyCode::Char('a')));
    assert!(app.file_menu.is_some());
    app.file_tree.apply_dir(
        root.clone(),
        vec![
            crate::files::Entry {
                name: "src".into(),
                is_dir: true,
            },
            crate::files::Entry {
                name: "README.md".into(),
                is_dir: false,
            },
            crate::files::Entry {
                name: "replacement.txt".into(),
                is_dir: false,
            },
        ],
    );
    app.handle_file_menu_key(key(KeyCode::Esc));
    assert!(app.file_menu.is_none());
    assert_eq!(app.file_located.as_deref(), Some(notes.as_path()));
    app.handle_file_tree_key(key(KeyCode::Enter));
    app.handle_file_tree_key(key(KeyCode::Char('a')));
    assert!(app.files_focused);
    assert!(app.file_menu.is_none());
    assert!(!matches!(
        app.views.get(&app.layout().focus),
        Some(crate::app::ViewKind::File(_))
    ));
}

#[test]
fn clearing_a_retained_file_filter_follows_the_restored_row() {
    let _env = crate::persist::test_env("files-filter-restored-path");
    let mut hidden = App::new(80, 24, std::sync::mpsc::channel().0).unwrap();
    let root = seed_keyboard_tree(&mut hidden);
    let nested = root.join("src/main.rs");
    retained_filter(&mut hidden, nested);
    hidden.handle_file_tree_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(hidden.file_tree.filter.is_none());
    assert_eq!(hidden.file_tree.cursor, 0);
    assert_eq!(
        hidden.file_located.as_deref(),
        Some(root.join("src").as_path())
    );
    hidden.handle_file_tree_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(hidden.file_tree.visible_rows()[0].expanded);
    assert!(hidden.file_menu.is_none());

    let mut visible = App::new(80, 24, std::sync::mpsc::channel().0).unwrap();
    let root = seed_keyboard_tree(&mut visible);
    retained_filter(&mut visible, root.join("README.md"));
    visible.handle_file_tree_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(visible.file_tree.cursor, 0);
    assert_eq!(
        visible.file_located.as_deref(),
        Some(root.join("src").as_path())
    );
    visible.handle_file_tree_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(visible.file_tree.visible_rows()[0].expanded);
    assert_eq!(visible.file_tree.cursor, 0);

    // The clear button does the same after a click in the results.
    let mut clicked = App::new(80, 24, std::sync::mpsc::channel().0).unwrap();
    let root = seed_keyboard_tree(&mut clicked);
    let nested = root.join("src/main.rs");
    retained_filter(&mut clicked, nested.clone());
    clicked.file_located = Some(nested);
    clicked.file_filter_clear_rect = Some(ratatui::layout::Rect::new(0, 0, 4, 1));
    clicked.handle_event(AppEvent::Mouse(ratatui::crossterm::event::MouseEvent {
        kind: ratatui::crossterm::event::MouseEventKind::Down(
            ratatui::crossterm::event::MouseButton::Left,
        ),
        column: 1,
        row: 0,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(clicked.file_tree.filter.is_none());
    assert_eq!(clicked.file_located, Some(root.join("src")));
    assert_eq!(clicked.selected_file_row(), Some(0));
}

#[test]
fn clearing_the_file_filter_finds_the_selected_file_after_the_tree_changed() {
    let _env = crate::persist::test_env("files-filter-moved-row");
    let entry = |name: &str| crate::files::Entry {
        name: name.into(),
        is_dir: false,
    };
    for (after, highlighted) in [
        (["a.txt", "aa.txt", "b.txt"].as_slice(), Some(2)),
        // It is gone: nothing takes its place.
        (["a.txt", "c.txt"].as_slice(), None),
    ] {
        let mut app = App::new(80, 24, std::sync::mpsc::channel().0).unwrap();
        let root = seed_keyboard_tree(&mut app);
        let list = |names: &[&str]| names.iter().map(|name| entry(name)).collect();
        app.file_tree
            .apply_dir(root.clone(), list(&["a.txt", "b.txt"]));
        app.files_focused = true;
        app.file_tree.cursor = 0;
        for code in [KeyCode::Down, KeyCode::Char('\\')] {
            app.handle_file_tree_key(KeyEvent::new(code, KeyModifiers::NONE));
        }
        assert!(app.file_tree.filter.is_some());
        app.file_tree.apply_dir(root.clone(), list(after));
        app.clear_retained_file_filter();
        assert_eq!(app.file_located, Some(root.join("b.txt")));
        assert_eq!(app.selected_file_row(), highlighted);
    }
}

#[test]
fn files_search_locates_visible_directories_by_relative_path_and_reveals() {
    let _env = crate::persist::test_env("files-search-directories");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    // The workspace directory name must not make every row match `needle`.
    let root = PathBuf::from("/fixture/needle-workspace");
    app.file_tree.set_root(root.clone());
    let entries = || {
        vec![
            crate::files::Entry {
                name: "README.md".into(),
                is_dir: false,
            },
            crate::files::Entry {
                name: "other".into(),
                is_dir: true,
            },
            crate::files::Entry {
                name: "needle-one".into(),
                is_dir: true,
            },
            crate::files::Entry {
                name: "needle-two".into(),
                is_dir: true,
            },
        ]
    };
    app.file_tree.apply_dir(root.clone(), entries());
    app.file_tree.apply_dir(
        root.join("needle-one"),
        vec![crate::files::Entry {
            name: "child".into(),
            is_dir: true,
        }],
    );
    app.files_area = ratatui::layout::Rect::new(0, 0, 30, 4);
    app.files_focused = true;
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    app.handle_file_tree_key(key(KeyCode::Char('/')));
    app.handle_event(AppEvent::Paste("needle".into()));
    let cursor = app.file_tree.cursor;
    assert_eq!(
        app.file_tree.visible_rows()[cursor].path,
        root.join("needle-one")
    );
    assert!(
        !app.file_tree.visible_rows()[cursor].expanded,
        "collapsed directory itself is searchable"
    );
    assert!(
        app.file_tree.scroll > 0,
        "off-viewport directory must be revealed without waiting for render"
    );
    app.handle_file_tree_key(key(KeyCode::Enter)); // commit only
    app.handle_file_tree_key(key(KeyCode::Char('n')));
    assert_eq!(app.file_located.as_ref(), Some(&root.join("needle-two")));
    let visible_page = app
        .files_area
        .height
        .saturating_sub(crate::ui::DOCK_HEADER_ROWS + 1)
        .max(1) as usize;
    assert!(
        app.file_tree.cursor >= app.file_tree.scroll
            && app.file_tree.cursor < app.file_tree.scroll + visible_page,
        "query row must count against the viewport before rendering"
    );
    app.handle_file_tree_key(key(KeyCode::Char('n')));
    assert_eq!(app.file_located.as_ref(), Some(&root.join("needle-one")));
    app.handle_file_tree_key(key(KeyCode::Char('N')));
    assert_eq!(app.file_located.as_ref(), Some(&root.join("needle-two")));
    app.handle_file_tree_key(key(KeyCode::Char('/')));
    app.handle_file_tree_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    app.handle_event(AppEvent::Paste("needle-one".into()));
    app.handle_file_tree_key(key(KeyCode::Esc));
    assert_eq!(
        app.file_located.as_ref(),
        Some(&root.join("needle-two")),
        "cancel restores stable directory"
    );
    app.handle_file_tree_key(key(KeyCode::Char('N')));
    app.handle_file_tree_key(key(KeyCode::Enter)); // directory activation
    assert!(app.file_menu.is_none());
    let cursor = app.file_tree.cursor;
    assert!(app.file_tree.visible_rows()[cursor].expanded);
    app.handle_file_tree_key(key(KeyCode::Char('/')));
    app.handle_file_tree_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    app.handle_event(AppEvent::Paste("needle-one/child".into()));
    assert_eq!(
        app.file_located.as_ref(),
        Some(&root.join("needle-one/child"))
    );
    app.handle_file_tree_key(key(KeyCode::Enter));
    app.handle_file_tree_key(key(KeyCode::Char('/')));
    app.handle_file_tree_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    app.handle_event(AppEvent::Paste("needle-two".into()));
    let mut reordered = entries();
    reordered.reverse();
    app.file_tree.apply_dir(root.clone(), reordered);
    app.handle_file_tree_key(key(KeyCode::Esc)); // restore child by path, not its old index
    app.handle_file_tree_key(key(KeyCode::Char('a')));
    assert_eq!(
        app.file_menu.as_ref().map(|menu| &menu.path),
        Some(&root.join("needle-one/child")),
        "refresh reorder cannot retarget directory actions"
    );
    app.file_menu = None;
    app.file_tree.apply_dir(
        root.clone(),
        vec![crate::files::Entry {
            name: "replacement".into(),
            is_dir: true,
        }],
    );
    app.handle_file_tree_key(key(KeyCode::Enter));
    app.handle_file_tree_key(key(KeyCode::Char('a')));
    assert!(
        app.file_menu.is_none(),
        "deleted directory cannot activate a replacement"
    );
    assert!(!app.file_tree.visible_rows()[0].expanded);
}

#[test]
fn files_search_preserves_rows_and_searches_committed_filter_results() {
    let _env = crate::persist::test_env("files-search-projection");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    seed_keyboard_tree(&mut app);
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let before = app.file_tree.visible_rows().to_vec();
    app.handle_file_tree_key(key(KeyCode::Char('/')));
    app.handle_file_tree_key(key(KeyCode::Char('n')));
    app.handle_file_tree_key(key(KeyCode::Char('o')));
    app.handle_file_tree_key(key(KeyCode::Enter));
    assert_eq!(app.file_tree.visible_rows(), before);
    assert!(app.file_located.as_ref().unwrap().ends_with("notes.txt"));
    app.handle_file_tree_key(key(KeyCode::Char('n')));
    assert!(app.file_located.as_ref().unwrap().ends_with("notes.txt"));
    app.handle_file_tree_key(key(KeyCode::Esc));
    app.handle_file_tree_key(key(KeyCode::Char('\\')));
    let filter = app.file_tree.filter.as_ref().unwrap();
    app.handle_event(AppEvent::FileFilterResults {
        instance: filter.instance,
        generation: filter.generation,
        rows: before
            .iter()
            .filter(|row| row.name == "notes.txt")
            .cloned()
            .collect(),
        partial: false,
    });
    app.handle_file_tree_key(key(KeyCode::Tab));
    assert!(!app.file_tree.filter.as_ref().unwrap().editing);
    app.handle_file_tree_key(key(KeyCode::Char('/')));
    app.handle_file_tree_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    for ch in "main".chars() {
        app.handle_file_tree_key(key(KeyCode::Char(ch)));
    }
    assert!(app.file_search_miss, "hidden main.rs cannot be found");
    app.handle_file_tree_key(key(KeyCode::Enter));
    app.handle_file_tree_key(key(KeyCode::Esc));
    assert!(
        app.file_tree.filter.is_some(),
        "first Esc clears search only"
    );
    app.handle_file_tree_key(key(KeyCode::Esc));
    assert!(app.file_tree.filter.is_none());
}

#[test]
fn files_query_edit_caps_unicode_and_drops_controls() {
    let _env = crate::persist::test_env("files-query-edit");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    seed_keyboard_tree(&mut app);
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    app.handle_file_tree_key(key(KeyCode::Char('\\'), KeyModifiers::NONE));
    app.handle_file_tree_key(key(KeyCode::Char('你'), KeyModifiers::NONE));
    assert_eq!(app.file_tree.filter.as_ref().unwrap().query, "你");
    app.handle_file_tree_key(key(KeyCode::Backspace, KeyModifiers::NONE));
    assert_eq!(app.file_tree.filter.as_ref().unwrap().query, "");
    assert!(app.handle_event(crate::event::AppEvent::Paste("a\u{0001}\nb".into())));
    assert_eq!(app.file_tree.filter.as_ref().unwrap().query, "ab");
    app.handle_file_tree_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert_eq!(app.file_tree.filter.as_ref().unwrap().query, "");
    for _ in 0..300 {
        app.handle_file_tree_key(key(KeyCode::Char('a'), KeyModifiers::NONE));
    }
    assert_eq!(
        app.file_tree.filter.as_ref().unwrap().query.chars().count(),
        256
    );
    let saved = app.file_tree.filter.as_ref().unwrap().saved_position;
    app.handle_file_tree_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.file_tree.filter.is_none());
    assert_eq!((app.file_tree.cursor, app.file_tree.scroll), saved);
}

#[test]
fn files_filter_rejects_stale_results_and_clears_on_workspace_change() {
    let _env = crate::persist::test_env("files-filter-stale");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    seed_keyboard_tree(&mut app);
    app.file_tree.cursor = 2;
    app.handle_file_tree_key(KeyEvent::new(KeyCode::Char('\\'), KeyModifiers::NONE));
    let filter = app.file_tree.filter.as_ref().unwrap();
    let instance = filter.instance;
    let generation = filter.generation;
    app.handle_file_tree_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    assert!(app.file_menu.is_none(), "letters edit the query");
    let stale = || AppEvent::FileFilterResults {
        instance,
        generation,
        rows: Vec::new(),
        partial: true,
    };
    assert!(!app.handle_event(stale()));
    assert!(app.file_tree.filter.as_ref().unwrap().loading);
    app.file_tree.set_root(PathBuf::from("another-project"));
    assert!(app.file_tree.filter.is_none());
    assert!(!app.handle_event(stale()));
    app.file_tree.set_root(PathBuf::from("keyboard-project"));
    assert_eq!(app.file_tree.cursor, 2);
}

#[test]
fn files_keyboard_navigation_expands_walks_and_keeps_the_cursor_visible() {
    let _env = crate::persist::test_env("files-keyboard-navigation");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let root = seed_keyboard_tree(&mut app);

    app.handle_file_tree_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert!(app.file_tree.visible_rows()[0].expanded);
    app.handle_file_tree_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(app.file_tree.cursor, 1, "right enters the first child");
    assert_eq!(
        app.file_tree.visible_rows()[1].path,
        root.join("src/main.rs")
    );

    app.handle_file_tree_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    assert_eq!(app.file_tree.cursor, 0, "left returns to the parent");
    app.handle_file_tree_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
    assert_eq!(app.file_tree.cursor, 3);
    assert_eq!(
        app.file_tree.scroll, 2,
        "the two rendered rows keep the last entry in view"
    );

    app.handle_file_tree_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
    assert!(!app.files_focused, "q returns input to the pane");
}

#[test]
fn files_keyboard_actions_skip_dividers_and_execute_the_selected_row() {
    let _env = crate::persist::test_env("files-keyboard-actions");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let root = seed_keyboard_tree(&mut app);

    app.handle_file_tree_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    let items = app.file_menu.as_ref().unwrap().build_items();
    assert_eq!(app.file_menu.as_ref().unwrap().selected, Some(0));

    // New File -> New Folder -> Rename -> Copy Path.
    for _ in 0..3 {
        app.handle_file_menu_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    let selected = app.file_menu.as_ref().unwrap().selected.unwrap();
    assert!(items[selected] == FileMenuItem::CopyPath);
    app.handle_file_menu_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    assert_eq!(
        app.pending_clipboard.as_deref(),
        Some(root.join("src").to_string_lossy().as_ref())
    );
    assert!(app.file_menu.is_none());
    assert!(app.files_focused, "non-navigation actions keep tree focus");
}

#[test]
fn recent_files_are_deduplicated_newest_first_and_bounded() {
    let _env = crate::persist::test_env("file-recent-bounded");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    for index in 0..RECENT_FILE_CAP + 3 {
        app.remember_file(Path::new(&format!("file-{index}.rs")));
    }
    assert_eq!(app.recent_files.len(), RECENT_FILE_CAP);
    assert!(app.recent_files.front().unwrap().1.ends_with("file-14.rs"));
    assert!(app.recent_files.back().unwrap().1.ends_with("file-3.rs"));

    app.remember_file(Path::new("file-8.rs"));
    assert_eq!(app.recent_files.len(), RECENT_FILE_CAP);
    assert!(app.recent_files.front().unwrap().1.ends_with("file-8.rs"));
    assert_eq!(
        app.recent_files
            .iter()
            .filter(|(_, path)| path.ends_with("file-8.rs"))
            .count(),
        1
    );
}

/// A file's context menu leads with open actions (read-only + one per detected
/// editor); a folder's does not — you don't "open" a directory into an editor.
#[test]
fn file_menu_offers_open_actions_for_files_only() {
    let editors = vec![
        ("vim".to_string(), "vim".to_string()),
        ("nano".to_string(), "nano".to_string()),
    ];
    let file = FileMenu {
        path: PathBuf::from("/tmp/x.rs"),
        is_dir: false,
        anchor: (0, 0),
        items: Vec::new(),
        selected: None,
        editors: editors.clone(),
    };
    let items = file.build_items();
    assert!(
        items.contains(&FileMenuItem::OpenReadonly),
        "read-only offered"
    );
    assert!(
        items.contains(&FileMenuItem::OpenWith(0)) && items.contains(&FileMenuItem::OpenWith(1)),
        "one open-in row per detected editor"
    );
    // The open block sits above the CRUD block (a divider between).
    let ro = items.iter().position(|i| *i == FileMenuItem::OpenReadonly);
    let del = items.iter().position(|i| *i == FileMenuItem::Delete);
    assert!(ro < del, "open actions come before Delete");

    let folder = FileMenu {
        path: PathBuf::from("/tmp"),
        is_dir: true,
        anchor: (0, 0),
        items: Vec::new(),
        selected: None,
        editors: Vec::new(),
    };
    let ditems = folder.build_items();
    assert!(
        !ditems
            .iter()
            .any(|i| matches!(i, FileMenuItem::OpenReadonly | FileMenuItem::OpenWith(_))),
        "a folder gets no open actions"
    );
    assert!(
        ditems.contains(&FileMenuItem::NewFile),
        "folder still has CRUD"
    );
}

#[test]
fn file_menu_offers_only_the_matching_explicit_document_preview() {
    let markdown = FileMenu {
        path: PathBuf::from("README.MarkDown"),
        is_dir: false,
        anchor: (0, 0),
        items: Vec::new(),
        selected: None,
        editors: Vec::new(),
    }
    .build_items();
    assert!(markdown.contains(&FileMenuItem::OpenMarkdownPreview));
    assert!(!markdown.contains(&FileMenuItem::OpenMermaidPreview));
    assert!(
        markdown
            .iter()
            .position(|item| *item == FileMenuItem::OpenMarkdownPreview)
            < markdown
                .iter()
                .position(|item| *item == FileMenuItem::Divider),
        "preview stays with the open actions"
    );

    let mermaid = FileMenu {
        path: PathBuf::from("flow.MERMAID"),
        is_dir: false,
        anchor: (0, 0),
        items: Vec::new(),
        selected: None,
        editors: Vec::new(),
    }
    .build_items();
    assert!(mermaid.contains(&FileMenuItem::OpenMermaidPreview));
    assert!(!mermaid.contains(&FileMenuItem::OpenMarkdownPreview));

    let short_mermaid = FileMenu {
        path: PathBuf::from("flow.MmD"),
        is_dir: false,
        anchor: (0, 0),
        items: Vec::new(),
        selected: None,
        editors: Vec::new(),
    }
    .build_items();
    assert!(short_mermaid.contains(&FileMenuItem::OpenMermaidPreview));
    assert!(!short_mermaid.contains(&FileMenuItem::OpenMarkdownPreview));

    let mdx = FileMenu {
        path: PathBuf::from("component.mdx"),
        is_dir: false,
        anchor: (0, 0),
        items: Vec::new(),
        selected: None,
        editors: Vec::new(),
    }
    .build_items();
    assert!(!mdx.iter().any(|item| matches!(
        item,
        FileMenuItem::OpenMarkdownPreview | FileMenuItem::OpenMermaidPreview
    )));
}

/// Opening a file with an editor spawns a real PTY pane (not a native view
/// leaf) in a fresh tab, so it behaves like any other terminal program.
#[test]
fn opening_with_editor_spawns_a_pty_pane_in_a_new_tab() {
    let _env = crate::persist::test_env("file-editor-open");
    let dir = std::env::temp_dir().join(format!("luvus-ed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("edit.rs");
    std::fs::write(&file, b"x\n").unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let tabs_before = app.workspaces[app.active_ws].tabs.len();

    // A real program launched with the file as a literal argv element, so
    // the pane is a true PTY: `cat` on unix, `cmd /c type` on Windows.
    let editor = if cfg!(windows) { "cmd /c type" } else { "cat" };
    app.open_file_in_editor(file.clone(), editor);

    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before + 1,
        "a new tab opened for the editor"
    );
    let focus = app.layout().focus;
    assert!(
        app.panes.contains_key(&focus),
        "the editor runs in a real PTY pane"
    );
    assert!(
        !app.views.contains_key(&focus),
        "it is a terminal pane, not a read-only view leaf"
    );
    // The tab must show the file, exactly like the read-only viewer's tab:
    // the pane is tracked in `editor_files`, which is what makes the tab bar
    // render the same `■ name` label instead of the bare tab number.
    assert_eq!(
        app.editor_files.get(&focus).map(|open| open.path.as_path()),
        Some(file.as_path()),
        "the editor pane is tracked with its file for the tab label"
    );
    let ws = &app.workspaces[app.active_ws];
    assert!(
        ws.tabs[ws.active_tab].name.is_none(),
        "the label is derived live, not baked into a persisted tab name"
    );
    // Closing the pane untracks it, so the label can never outlive the editor.
    app.close_pane(focus);
    assert!(
        !app.editor_files.contains_key(&focus),
        "closing the editor pane untracks its file"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A second click on an already-open file must land in the tab that is
/// already showing it, not stack up another one. Read-only half: the click
/// path (`open_file_at`) goes through `open_file_view`'s reuse guard.
#[test]
fn clicking_a_file_twice_reuses_its_readonly_tab() {
    let _env = crate::persist::test_env("file-click-readonly-dedup");
    let dir = std::env::temp_dir().join(format!("luvus-cr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("once.txt");
    std::fs::write(&file, b"hello\n").unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    assert_eq!(app.file_open_editor(), None, "read-only is the default");
    let tabs_before = app.workspaces[app.active_ws].tabs.len();

    app.open_file_at(file.clone(), None);
    let first = app.layout().focus;
    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before + 1,
        "the first click opens a tab"
    );

    // Move away first, so "focused" is a real effect of the second click and
    // not just where we already were.
    app.workspaces[app.active_ws].active_tab = 0;
    app.open_file_at(file.clone(), None);
    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before + 1,
        "the second click adds no tab"
    );
    assert_eq!(app.layout().focus, first, "it focuses the open view");

    let _ = std::fs::remove_dir_all(&dir);
}

/// The editor half of the same rule: with `Open files with:` set, a second
/// click focuses the running editor instead of spawning a rival one on the
/// same file. Nothing but `editor_files` records what an editor tab holds.
#[test]
fn clicking_a_file_twice_reuses_its_editor_tab() {
    let _env = crate::persist::test_env("file-click-editor-dedup");
    let dir = std::env::temp_dir().join(format!("luvus-ce-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("edit.txt");
    std::fs::write(&file, b"hello\n").unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    // `cat` stands in for the editor, as elsewhere in these tests: a real
    // program that takes the file as a literal argv element.
    app.editors = vec![("cat".to_string(), "cat".to_string())];
    app.config.layout.file_open = "cat".to_string();
    let tabs_before = app.workspaces[app.active_ws].tabs.len();

    app.open_file_at(file.clone(), None);
    let first = app.layout().focus;
    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before + 1,
        "the first click opens an editor tab"
    );
    assert!(app.panes.contains_key(&first), "the editor is a PTY pane");

    app.workspaces[app.active_ws].active_tab = 0;
    app.open_file_at(file.clone(), None);
    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before + 1,
        "the second click adds no tab"
    );
    assert_eq!(app.layout().focus, first, "it focuses the running editor");
    assert_eq!(app.panes.len(), 2, "no second editor process was spawned");

    let _ = std::fs::remove_dir_all(&dir);
}

/// De-duplication is per path, not "one editor tab at a time": a different
/// file still gets its own tab.
#[test]
fn different_files_get_their_own_editor_tabs() {
    let _env = crate::persist::test_env("file-editor-two-files");
    let dir = std::env::temp_dir().join(format!("luvus-c2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let one = dir.join("one.txt");
    let two = dir.join("two.txt");
    std::fs::write(&one, b"1\n").unwrap();
    std::fs::write(&two, b"2\n").unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.editors = vec![("cat".to_string(), "cat".to_string())];
    app.config.layout.file_open = "cat".to_string();
    let tabs_before = app.workspaces[app.active_ws].tabs.len();

    app.open_file_at(one.clone(), None);
    let first = app.layout().focus;
    app.open_file_at(two.clone(), None);
    let second = app.layout().focus;

    assert_ne!(first, second, "the second file got its own pane");
    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before + 2,
        "two files, two editor tabs"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `Open With` is an explicit per-file override, not a duplicate: a file
/// already open in one editor must still launch in a *different* one picked
/// from the right-click menu. De-duplicating on the path alone swallowed it.
#[test]
fn open_with_a_different_editor_still_launches_it() {
    let _env = crate::persist::test_env("file-open-with-other-editor");
    let dir = std::env::temp_dir().join(format!("luvus-cw-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("both.txt");
    std::fs::write(&file, b"hello\n").unwrap();

    // `cat` and `head` stand in for two installed editors: real programs that
    // take the file as a literal argv element, as elsewhere in these tests.
    let editors = vec![
        ("cat".to_string(), "cat".to_string()),
        ("head".to_string(), "head".to_string()),
    ];
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.editors = editors.clone();
    app.config.layout.file_open = "cat".to_string();
    let tabs_before = app.workspaces[app.active_ws].tabs.len();
    let menu = |editors: &[(String, String)]| FileMenu {
        path: file.clone(),
        is_dir: false,
        anchor: (0, 0),
        items: Vec::new(),
        selected: None,
        editors: editors.to_vec(),
    };

    // A plain click opens the configured default, `cat`.
    app.open_file_at(file.clone(), None);
    let first = app.layout().focus;

    // Right-click the same file and pick the *other* editor.
    app.file_menu = Some(menu(&editors));
    app.file_menu_action_pub(FileMenuItem::OpenWith(1));
    let second = app.layout().focus;
    assert_ne!(second, first, "the override got a pane of its own");
    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before + 2,
        "two editors on one file means two tabs"
    );
    assert_eq!(
        app.editor_files
            .get(&second)
            .map(|open| open.command.as_str()),
        Some("head"),
        "the new tab runs the editor the user actually picked"
    );

    // The same editor is still a duplicate: picking `cat` again focuses it.
    app.file_menu = Some(menu(&editors));
    app.file_menu_action_pub(FileMenuItem::OpenWith(0));
    assert_eq!(
        app.layout().focus,
        first,
        "re-picking the running editor focuses its tab"
    );
    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before + 2,
        "and opens no third tab"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Quitting the editor must leave nothing behind to focus: `PtyExit` closes
/// the pane, which untracks its file, so the next click launches a new
/// editor rather than jumping to a tab that no longer exists.
#[test]
fn a_closed_editor_tab_reopens_on_the_next_click() {
    use crate::event::AppEvent;
    let _env = crate::persist::test_env("file-editor-reopen");
    let dir = std::env::temp_dir().join(format!("luvus-cq-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("quit.txt");
    std::fs::write(&file, b"hello\n").unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.editors = vec![("cat".to_string(), "cat".to_string())];
    app.config.layout.file_open = "cat".to_string();
    let tabs_before = app.workspaces[app.active_ws].tabs.len();

    app.open_file_at(file.clone(), None);
    let first = app.layout().focus;

    // The editor quits.
    app.handle_event(AppEvent::PtyExit(first));
    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before,
        "the editor tab closed with its process"
    );
    assert!(
        !app.editor_files.contains_key(&first),
        "the dead pane no longer claims the file"
    );

    app.open_file_at(file.clone(), None);
    let second = app.layout().focus;
    assert_ne!(second, first, "a fresh editor pane, not the dead id");
    assert!(app.panes.contains_key(&second), "the new editor is running");
    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before + 1,
        "the file opened again in a tab of its own"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The default-open resolver: `readonly` → None; a configured editor that is
/// installed → its command; one that vanished → None (degrade to read-only).
#[test]
fn default_open_resolves_and_degrades() {
    let _env = crate::persist::test_env("file-open-default");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    assert_eq!(app.file_open_editor(), None, "default is read-only");

    // Configured for vim, but nothing is on PATH → falls back to read-only.
    app.config.layout.file_open = "vim".to_string();
    app.editors = Vec::new();
    assert_eq!(
        app.file_open_editor(),
        None,
        "an uninstalled configured editor degrades to read-only"
    );

    // Present on PATH → returned as the editor command.
    app.editors = vec![("vim".to_string(), "vim".to_string())];
    assert_eq!(app.file_open_editor().as_deref(), Some("vim"));
}

// ── File click behavior (issue #152) ─────────────────────────────────────

/// A FILES dock over a real directory holding `names`, tree already read —
/// the shape every click test needs before it can click a row.
fn click_tree_app(
    tag: &str,
    names: &[&str],
) -> (App, std::sync::mpsc::Receiver<AppEvent>, PathBuf) {
    let root = std::env::temp_dir().join(format!("luvus-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    for name in names {
        std::fs::write(root.join(name), b"body\n").unwrap();
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.workspaces[app.active_ws].cwd = root.clone();
    app.sidebars.left.docks.push(DockKind::Files);
    app.ensure_file_tree();
    pump_until_dir_read(&rx, &mut app, &root);
    (app, rx, root)
}

fn row_index(app: &mut App, name: &str) -> usize {
    app.file_tree
        .visible_rows()
        .iter()
        .position(|r| r.name == name)
        .unwrap_or_else(|| panic!("{name} has a visible row"))
}

/// Activate a row the way a plain left click does: resolve the configured
/// click behavior first, exactly as the mouse path in `input.rs` does.
fn plain_click(app: &mut App, name: &str) {
    let idx = row_index(app, name);
    let target = app.file_click_target();
    app.file_row_activate(idx, target);
}

/// Shift+click, the way the mouse path sends it: always a permanent pane.
fn shift_click(app: &mut App, name: &str) {
    let idx = row_index(app, name);
    app.file_row_activate(idx, OpenTarget::Pane);
}

// ── same-file transitions out of the preview (PR #164 review) ────────────

/// Preview A, then Shift+click A. Reuse used to answer this from the
/// preview, so "keep this one open" silently did nothing and the next click
/// on another file recycled A away. The preview is already a pane, so the
/// gesture promotes it in place rather than opening a second pane on A.
#[test]
fn preview_then_shift_click_promotes_that_pane_instead_of_adding_one() {
    let _env = crate::persist::test_env("file-transition-promote");
    let (mut app, _rx, root) = click_tree_app("trpromote", &["a.txt", "b.txt"]);
    let tabs_before = app.workspaces[app.active_ws].tabs.len();

    plain_click(&mut app, "a.txt");
    let pane = app.layout().focus;
    assert!(app.preview_views.contains(&pane), "A is in the preview");

    shift_click(&mut app, "a.txt");
    assert_eq!(app.layout().focus, pane, "the same pane, not a second one");
    assert_eq!(app.views.len(), 1, "no duplicate view of A");
    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before,
        "and no extra tab"
    );
    assert!(
        !app.preview_views.contains(&pane),
        "A is now permanent — this is what was broken"
    );
    assert_eq!(shown(&app, pane), root.join("a.txt"));

    // Permanent means the next file cannot recycle it: B needs its own pane.
    plain_click(&mut app, "b.txt");
    let b = app.layout().focus;
    assert_ne!(b, pane, "B did not take over the promoted pane");
    assert_eq!(shown(&app, pane), root.join("a.txt"), "A survived");
    assert!(app.preview_views.contains(&b), "B started a fresh preview");

    // And a preview click back on A focuses the promoted pane rather than
    // dragging A into the new preview: permanent answers every request.
    plain_click(&mut app, "a.txt");
    assert_eq!(app.layout().focus, pane, "focused the permanent pane");
    assert_eq!(shown(&app, b), root.join("b.txt"), "the preview kept B");

    let _ = std::fs::remove_dir_all(&root);
}

/// Preview A, switch the setting to "open in tab", click A. Reuse used to
/// answer this from the preview too, so the mode the user just chose did
/// nothing on the file they were looking at.
#[test]
fn preview_then_a_tab_mode_click_opens_a_tab_for_the_same_file() {
    let _env = crate::persist::test_env("file-transition-tab");
    let (mut app, _rx, root) = click_tree_app("trtab", &["a.txt"]);
    let tabs_before = app.workspaces[app.active_ws].tabs.len();

    plain_click(&mut app, "a.txt");
    let preview = app.layout().focus;
    assert!(app.preview_views.contains(&preview));

    app.config.layout.file_click = crate::config::FILE_CLICK_TAB.to_string();
    plain_click(&mut app, "a.txt");

    let tab_view = app.layout().focus;
    assert_ne!(tab_view, preview, "the tab is its own leaf");
    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before + 1,
        "a tab was opened — this is what was broken"
    );
    assert_eq!(shown(&app, tab_view), root.join("a.txt"));
    assert!(!app.preview_views.contains(&tab_view), "a tab is permanent");
    // The preview is left alone: it is a pane the user never asked to lose.
    assert!(
        app.preview_views.contains(&preview),
        "the preview is still the workspace preview"
    );
    assert_eq!(shown(&app, preview), root.join("a.txt"));

    let _ = std::fs::remove_dir_all(&root);
}

/// The transition that must NOT change: previewing the file already in the
/// preview stays one pane and one read. Target-aware reuse has to keep
/// answering this from the preview.
#[test]
fn preview_then_another_preview_click_stays_one_pane() {
    let _env = crate::persist::test_env("file-transition-noop");
    let (mut app, _rx, root) = click_tree_app("trnoop", &["a.txt"]);
    let tabs_before = app.workspaces[app.active_ws].tabs.len();

    plain_click(&mut app, "a.txt");
    let preview = app.layout().focus;
    plain_click(&mut app, "a.txt");

    assert_eq!(app.layout().focus, preview, "the same leaf");
    assert_eq!(app.views.len(), 1, "still one view");
    assert_eq!(app.preview_views.len(), 1, "still one preview");
    assert!(
        app.preview_views.contains(&preview),
        "and it is still a preview — a second click must not promote it"
    );
    assert_eq!(app.workspaces[app.active_ws].tabs.len(), tabs_before);

    let _ = std::fs::remove_dir_all(&root);
}

/// A file with a permanent tab is answered by that tab whatever the request
/// — including a Preview click, which must not drag the file into the
/// preview and leave two copies on screen.
#[test]
fn a_preview_click_focuses_the_permanent_tab_a_file_already_has() {
    let _env = crate::persist::test_env("file-transition-existing-tab");
    let (mut app, _rx, root) = click_tree_app("trexist", &["a.txt", "b.txt"]);

    // Give A a tab, then browse B in the preview so a preview exists and is
    // pointed somewhere else.
    app.config.layout.file_click = crate::config::FILE_CLICK_TAB.to_string();
    plain_click(&mut app, "a.txt");
    let a_tab_index = app.workspaces[app.active_ws].active_tab;
    let a_view = app.layout().focus;
    app.config.layout.file_click = crate::config::FILE_CLICK_PREVIEW.to_string();
    plain_click(&mut app, "b.txt");
    let preview = app.layout().focus;
    assert_ne!(preview, a_view);
    let tabs_before = app.workspaces[app.active_ws].tabs.len();

    plain_click(&mut app, "a.txt");

    assert_eq!(app.layout().focus, a_view, "focused A's existing tab");
    assert_eq!(
        app.workspaces[app.active_ws].active_tab, a_tab_index,
        "and switched to it"
    );
    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before,
        "no duplicate tab"
    );
    assert_eq!(
        shown(&app, preview),
        root.join("b.txt"),
        "the preview was not repointed at A"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The path a native file-view leaf is currently showing.
fn shown(app: &App, id: PaneId) -> PathBuf {
    match app.views.get(&id) {
        Some(ViewKind::File(v)) => v.path.clone(),
        _ => panic!("the focused leaf is not a native file view"),
    }
}

/// The setting decides where a plain click puts the file, through the real
/// mouse path: Preview (the default) reuses a pane inside the current tab,
/// "open in tab" gives the file a tab of its own.
#[test]
fn a_plain_click_follows_the_file_click_behavior_setting() {
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    let _env = crate::persist::test_env("file-click-routing");
    let (mut app, _rx, root) = click_tree_app("clickroute", &["a.txt", "b.txt"]);

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    let click = |app: &mut App, term: &mut Terminal<TestBackend>, name: &str| {
        term.draw(|f| crate::ui::render(f, app)).unwrap();
        let (_, rect) = app
            .file_tree_rects
            .iter()
            .find(|(i, _)| app.file_tree.visible_rows()[*i].name == name)
            .cloned()
            .unwrap_or_else(|| panic!("{name} has a clickable rect"));
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 3,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        }));
    };

    // Default: Preview. The file lands in a reused pane beside the focus,
    // not in a tab of its own.
    assert_eq!(
        app.config.layout.file_click,
        crate::config::FILE_CLICK_PREVIEW,
        "preview is the shipped default"
    );
    let tabs_before = app.workspaces[app.active_ws].tabs.len();
    click(&mut app, &mut term, "a.txt");
    let preview = app.layout().focus;
    assert_eq!(shown(&app, preview), root.join("a.txt"));
    assert!(
        app.preview_views.contains(&preview),
        "a plain click opened the reusable preview"
    );
    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before,
        "preview does not add a tab"
    );

    // Switched to "open in tab": the same gesture opens a whole tab, and
    // that tab is not the reusable preview.
    app.config.layout.file_click = crate::config::FILE_CLICK_TAB.to_string();
    click(&mut app, &mut term, "b.txt");
    let tab_view = app.layout().focus;
    assert_eq!(shown(&app, tab_view), root.join("b.txt"));
    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before + 1,
        "open in tab adds a tab"
    );
    assert!(
        !app.preview_views.contains(&tab_view),
        "a tab is permanent, never the reused preview"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The behavior the issue spells out: A → B → C all land in the *same*
/// preview, and clicking A again brings that one preview back to A.
#[test]
fn preview_reuses_one_pane_across_files_and_back_again() {
    let _env = crate::persist::test_env("file-click-reuse");
    let (mut app, _rx, root) = click_tree_app("clickreuse", &["a.txt", "b.txt", "c.txt"]);
    let tabs_before = app.workspaces[app.active_ws].tabs.len();

    plain_click(&mut app, "a.txt");
    let preview = app.layout().focus;
    assert_eq!(shown(&app, preview), root.join("a.txt"));

    for name in ["b.txt", "c.txt", "a.txt"] {
        plain_click(&mut app, name);
        assert_eq!(
            app.layout().focus,
            preview,
            "{name} reused the same preview leaf"
        );
        assert_eq!(shown(&app, preview), root.join(name), "{name} is on screen");
        assert_eq!(app.views.len(), 1, "still exactly one native view");
    }
    assert_eq!(app.preview_views.len(), 1, "one preview, not one per file");
    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before,
        "browsing three files added no tabs"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Clicking the same row over and over is idempotent in Preview mode: the
/// preview is already showing that file, so nothing is created or replaced.
#[test]
fn repeated_preview_clicks_on_one_file_add_nothing() {
    let _env = crate::persist::test_env("file-click-repeat");
    let (mut app, _rx, root) = click_tree_app("clickrepeat", &["a.txt"]);
    let tabs_before = app.workspaces[app.active_ws].tabs.len();
    let panes_before = app.panes.len();

    plain_click(&mut app, "a.txt");
    let preview = app.layout().focus;
    for _ in 0..3 {
        plain_click(&mut app, "a.txt");
    }
    assert_eq!(app.layout().focus, preview, "the same leaf stays focused");
    assert_eq!(app.views.len(), 1, "no second view accumulated");
    assert_eq!(app.preview_views.len(), 1, "no second preview accumulated");
    assert_eq!(app.workspaces[app.active_ws].tabs.len(), tabs_before);
    assert_eq!(app.panes.len(), panes_before, "and no PTY was spawned");

    let _ = std::fs::remove_dir_all(&root);
}

/// "Open in tab" reuses the tab a file already has instead of stacking a
/// second one, and focusing it switches back to that tab.
#[test]
fn open_in_tab_focuses_the_tab_a_file_already_has() {
    let _env = crate::persist::test_env("file-click-existing-tab");
    let (mut app, _rx, root) = click_tree_app("clicktab", &["a.txt", "b.txt"]);
    app.config.layout.file_click = crate::config::FILE_CLICK_TAB.to_string();
    let tabs_before = app.workspaces[app.active_ws].tabs.len();

    plain_click(&mut app, "a.txt");
    let a_tab = app.workspaces[app.active_ws].active_tab;
    let a_view = app.layout().focus;
    plain_click(&mut app, "b.txt");
    assert_ne!(
        app.workspaces[app.active_ws].active_tab, a_tab,
        "b got its own tab"
    );
    assert_eq!(app.workspaces[app.active_ws].tabs.len(), tabs_before + 2);

    plain_click(&mut app, "a.txt");
    assert_eq!(
        app.workspaces[app.active_ws].active_tab, a_tab,
        "clicking a again returned to its tab"
    );
    assert_eq!(app.layout().focus, a_view, "and to its existing view leaf");
    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before + 2,
        "no duplicate tab was opened"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The issue's hard constraint: with an external editor configured, a plain
/// click in Preview mode must not launch, replace, terminate, or talk to an
/// editor PTY. It opens Luvus's own read-only viewer and nothing else. The
/// second half proves the editor really was configured, so the first half
/// cannot pass by accident.
#[test]
fn preview_never_launches_the_configured_editor() {
    let _env = crate::persist::test_env("file-click-no-editor");
    let (mut app, _rx, root) = click_tree_app("clicknoed", &["a.txt", "b.txt"]);
    // `cat` stands in for an editor, exactly as in the editor-open test.
    app.editors = vec![("cat".to_string(), "cat".to_string())];
    app.config.layout.file_open = "cat".to_string();
    let panes_before = app.panes.len();

    plain_click(&mut app, "a.txt");
    let preview = app.layout().focus;
    assert_eq!(
        app.panes.len(),
        panes_before,
        "Preview spawned no editor PTY"
    );
    assert!(
        app.editor_files.is_empty(),
        "and tracked no pane as an editor"
    );
    assert!(
        matches!(app.views.get(&preview), Some(ViewKind::File(_))),
        "the click opened the native read-only viewer"
    );
    assert!(app.preview_views.contains(&preview), "in the one preview");

    // Same file, same session, "open in tab": *now* the editor runs. Without
    // this the assertions above would also hold for an unconfigured editor.
    app.config.layout.file_click = crate::config::FILE_CLICK_TAB.to_string();
    plain_click(&mut app, "b.txt");
    let editor = app.layout().focus;
    assert_eq!(
        app.panes.len(),
        panes_before + 1,
        "open in tab honors Open files with and runs the editor"
    );
    assert_eq!(
        app.editor_files
            .get(&editor)
            .map(|open| open.path.as_path()),
        Some(root.join("b.txt").as_path())
    );
    app.close_pane(editor);

    let _ = std::fs::remove_dir_all(&root);
}

/// The FILES context menu keeps one explicit native read-only tab action,
/// independent of the configured plain-click behavior.
#[test]
fn the_files_menu_opens_read_only_in_a_tab() {
    let _env = crate::persist::test_env("file-menu-read-only-tab");
    let (mut app, _rx, root) = click_tree_app("menutab", &["a.txt"]);

    for mode in [
        crate::config::FILE_CLICK_PREVIEW,
        crate::config::FILE_CLICK_TAB,
    ] {
        app.config.layout.file_click = mode.to_string();
        let idx = row_index(&mut app, "a.txt");
        app.open_file_menu(idx, 1, 1);
        let items = app.file_menu.as_ref().expect("menu opened").build_items();
        assert!(items.first() == Some(&FileMenuItem::OpenReadonly));
    }

    let tabs_before = app.workspaces[app.active_ws].tabs.len();
    app.file_menu_action_pub(FileMenuItem::OpenReadonly);
    let opened = app.layout().focus;
    assert_eq!(shown(&app, opened), root.join("a.txt"));
    assert!(matches!(app.views.get(&opened), Some(ViewKind::File(_))));
    assert!(!app.preview_views.contains(&opened));
    assert_eq!(app.workspaces[app.active_ws].tabs.len(), tabs_before + 1);

    let _ = std::fs::remove_dir_all(&root);
}

/// The current read token of a file-view leaf.
fn token_of(app: &App, id: PaneId) -> u64 {
    match app.views.get(&id) {
        Some(ViewKind::File(v)) => v.read_token,
        _ => panic!("the leaf is not a native file view"),
    }
}

/// Reads are addressed by `PaneId`, a preview leaf gets repointed without
/// the read already in flight being cancelled, and the two finish in
/// whatever order the disk gives. Browsing A → B can land A's text in a view
/// whose header says B.
///
/// Driven by handing the handler the events directly, so it pins the race
/// rather than racing it. The last arm feeds the *current* token with the
/// wrong path — a combination the real API cannot produce, which is exactly
/// what the path backstop is for.
#[test]
fn a_late_read_for_the_previous_file_never_lands_in_the_preview() {
    use crate::files::FileLoad;
    use crate::git::local::{ChangeKind, ChangeSpan};

    let _env = crate::persist::test_env("file-stale-read");
    let (mut app, _rx, root) = click_tree_app("stalerd", &["a.txt", "b.txt"]);
    let (a, b) = (root.join("a.txt"), root.join("b.txt"));

    // One preview, pointed at A and then at B — the reuse path, so both
    // reads carry the same PaneId.
    plain_click(&mut app, "a.txt");
    let preview = app.layout().focus;
    let a_token = token_of(&app, preview);
    plain_click(&mut app, "b.txt");
    assert_eq!(app.layout().focus, preview, "one reused preview leaf");
    assert_eq!(shown(&app, preview), b);
    let b_token = token_of(&app, preview);
    assert_ne!(a_token, b_token, "the repointed view asked for a new read");

    // B's own read lands: the guard must not reject the result the view is
    // actually waiting for, or it would pass by dropping everything.
    let repaint = app.handle_event(AppEvent::FileRead {
        id: preview,
        path: b.clone(),
        token: b_token,
        load: FileLoad::Text(vec!["B CONTENT".to_string()]),
    });
    assert!(repaint, "the matching read repaints");
    let b_marks = vec![ChangeSpan {
        start: 1,
        end: 1,
        kind: ChangeKind::Modified,
    }];
    assert!(app.handle_event(AppEvent::FileChanges {
        id: preview,
        path: b.clone(),
        token: b_token,
        changes: b_marks.clone(),
    }));

    // Now A's slow read finishes, addressed to the same leaf.
    let stale = app.handle_event(AppEvent::FileRead {
        id: preview,
        path: a.clone(),
        token: a_token,
        load: FileLoad::Text(vec!["A CONTENT".to_string()]),
    });
    assert!(!stale, "a stale read is dropped without a repaint");
    let stale_marks = app.handle_event(AppEvent::FileChanges {
        id: preview,
        path: a.clone(),
        token: a_token,
        changes: vec![ChangeSpan {
            start: 7,
            end: 9,
            kind: ChangeKind::Added,
        }],
    });
    assert!(!stale_marks, "stale markers are dropped too");

    // The backstop: right token, wrong file. Unreachable while every
    // scheduler bumps the token, and dropped anyway — so a future one that
    // forgets cannot paint another file's contents into this view.
    let mismatched = app.handle_event(AppEvent::FileRead {
        id: preview,
        path: a,
        token: b_token,
        load: FileLoad::Text(vec!["A CONTENT".to_string()]),
    });
    assert!(
        !mismatched,
        "a read for another file is dropped on its path"
    );

    match app.views.get(&preview) {
        Some(ViewKind::File(v)) => {
            assert_eq!(v.path, b, "the view still points at B");
            assert!(
                matches!(&v.load, FileLoad::Text(lines) if lines == &["B CONTENT"]),
                "and still shows B's text, not A's"
            );
            assert_eq!(v.changes, b_marks, "and B's markers, not A's");
        }
        _ => panic!("the preview is gone"),
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// A → B → **A**: the same file twice, so every event's path matches and
/// only the token can tell the first read from the third. The first read
/// finishing last would quietly restore contents from before the file
/// changed on disk.
///
/// Live refresh does not rescue this: `schedule_file_read` stamps the mtime
/// when it schedules, so the view already holds the newer one and no re-read
/// is triggered. The stale text would simply sit there.
#[test]
fn an_older_read_of_the_same_file_never_overwrites_a_newer_one() {
    use crate::files::FileLoad;

    let _env = crate::persist::test_env("file-stale-same-file");
    let (mut app, _rx, root) = click_tree_app("stalegen", &["a.txt", "b.txt"]);
    let a = root.join("a.txt");

    // A, then B, then A again — one preview leaf throughout.
    plain_click(&mut app, "a.txt");
    let preview = app.layout().focus;
    let first_a = token_of(&app, preview);
    plain_click(&mut app, "b.txt");
    plain_click(&mut app, "a.txt");
    assert_eq!(app.layout().focus, preview, "one reused preview leaf");
    assert_eq!(shown(&app, preview), a, "back on A");
    let second_a = token_of(&app, preview);
    assert_ne!(
        first_a, second_a,
        "returning to A scheduled its own read, rather than reusing the \
             token of the one still in flight"
    );

    // The read the view is waiting for lands: A as it is now.
    assert!(app.handle_event(AppEvent::FileRead {
        id: preview,
        path: a.clone(),
        token: second_a,
        load: FileLoad::Text(vec!["A AFTER THE EDIT".to_string()]),
    }));

    // The very first read of A finally finishes, carrying what A said
    // before. Same leaf, same path — only the token differs.
    let stale = app.handle_event(AppEvent::FileRead {
        id: preview,
        path: a.clone(),
        token: first_a,
        load: FileLoad::Text(vec!["A BEFORE THE EDIT".to_string()]),
    });
    assert!(!stale, "the superseded read is dropped without a repaint");

    match app.views.get(&preview) {
        Some(ViewKind::File(v)) => {
            assert_eq!(v.path, a);
            assert!(
                matches!(&v.load, FileLoad::Text(lines) if lines == &["A AFTER THE EDIT"]),
                "the newer read survived: {:?}",
                v.load
            );
        }
        _ => panic!("the preview is gone"),
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// A Git/Board/Mission tab is a whole-tab dashboard over an invisible
/// placeholder leaf. Now that a plain click previews, clicking a file while
/// one is active must not wedge the viewer into half a dashboard: the
/// preview gets its own tab, and stays the workspace's one preview.
#[test]
fn previewing_from_a_dashboard_tab_opens_a_tab_and_still_reuses_it() {
    let _env = crate::persist::test_env("file-click-dashboard");
    let (mut app, _rx, root) = click_tree_app("clickdash", &["a.txt", "b.txt"]);
    app.open_git_tab(app.active_ws);
    assert!(app.active_is_git(), "a dashboard tab is active");
    let tabs_before = app.workspaces[app.active_ws].tabs.len();

    plain_click(&mut app, "a.txt");
    let preview = app.layout().focus;
    assert_eq!(shown(&app, preview), root.join("a.txt"));
    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before + 1,
        "the first preview from a dashboard takes a tab of its own"
    );
    assert!(
        !app.active_is_git(),
        "and the dashboard was left intact, not split"
    );
    assert!(
        app.preview_views.contains(&preview),
        "it is still the workspace preview"
    );

    // Which means the next file reuses it rather than stacking tabs.
    plain_click(&mut app, "b.txt");
    assert_eq!(app.layout().focus, preview, "reused the same leaf");
    assert_eq!(shown(&app, preview), root.join("b.txt"));
    assert_eq!(app.workspaces[app.active_ws].tabs.len(), tabs_before + 1);

    let _ = std::fs::remove_dir_all(&root);
}

/// A config written before `layout.file_click` existed still loads, and an
/// unrecognized value (a config touched by a newer Luvus) reads as the
/// default instead of leaving a click doing nothing.
#[test]
fn missing_or_unknown_file_click_reads_as_preview() {
    let _env = crate::persist::test_env("file-click-migrate");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    let old: crate::config::Config =
        serde_json::from_str(r#"{"layout":{"file_open":"vim"}}"#).unwrap();
    assert_eq!(
        old.layout.file_click,
        crate::config::FILE_CLICK_PREVIEW,
        "an older config gains the new default"
    );
    assert_eq!(old.layout.file_open, "vim", "without losing its own choice");

    app.config.layout.file_click = "somethingelse".to_string();
    assert!(
        app.file_click_target() == OpenTarget::Preview,
        "an unknown value degrades to the default"
    );
    app.config.layout.file_click = crate::config::FILE_CLICK_TAB.to_string();
    assert!(app.file_click_target() == OpenTarget::Tab);
}

fn buffer_text(term: &Terminal<TestBackend>) -> String {
    let buf = term.backend().buffer();
    (0..buf.area.height)
        .map(|r| {
            (0..buf.area.width)
                .map(|c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The dock renders the tree, and a click on a folder row expands it in place.
#[test]
fn files_dock_renders_and_a_click_expands() {
    let _env = crate::persist::test_env("files-dock-render");
    // A tiny real tree on disk.
    let root = std::env::temp_dir().join(format!("luvus-ft-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/mod.rs"), b"// hi").unwrap();
    std::fs::write(root.join("README.md"), b"# hi").unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.workspaces[app.active_ws].cwd = root.clone();
    app.sidebars.left.docks.push(DockKind::Files);

    // `ensure_file_tree` re-roots + schedules reads on worker threads; apply
    // the root read synchronously so the test is deterministic.
    app.ensure_file_tree();
    app.file_tree
        .apply_dir(root.clone(), crate::files::read_dir_entries(&root));

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let text = buffer_text(&term);
    assert!(text.contains("FILES"), "header drawn");
    assert!(text.contains("src"), "a folder row drawn");
    assert!(text.contains("README.md"), "a file row drawn");
    // Collapsed: src's child is not visible yet.
    assert!(!text.contains("mod.rs"), "child hidden while collapsed");
    let header_y = app.files_mode_rects[0].1.y;
    let first_row_y = app
        .file_tree_rects
        .iter()
        .map(|(_, rect)| rect.y)
        .min()
        .expect("the file list has rows");
    assert_eq!(
        first_row_y,
        header_y + crate::ui::DOCK_HEADER_ROWS,
        "the list starts directly below FILES/DIFF, with no identity row"
    );

    // Click the `src` row (find its rect) and re-render.
    let (idx, rect) = app
        .file_tree_rects
        .iter()
        .find(|(i, _)| app.file_tree.visible_rows()[*i].name == "src")
        .cloned()
        .expect("src row has a rect");
    assert!(app.file_tree.visible_rows()[idx].is_dir);
    app.file_row_activate(idx, OpenTarget::Preview);
    // The expand scheduled a read; apply it and re-render.
    app.file_tree.apply_dir(
        root.join("src"),
        crate::files::read_dir_entries(&root.join("src")),
    );
    let _ = rect;
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let text = buffer_text(&term);
    assert!(text.contains("mod.rs"), "child visible after expanding src");

    let _ = std::fs::remove_dir_all(&root);
}

/// Files get a small dot where folders get their chevron, so a file reads as
/// a leaf instead of a blank gap. The alignment assertion is the point: all
/// three glyphs must be one cell wide, or every file name shifts out of line
/// with the folder names above it.
#[test]
fn files_get_a_dot_marker_aligned_with_folder_chevrons() {
    let _env = crate::persist::test_env("files-dot-marker");
    let root = std::env::temp_dir().join(format!("luvus-fdm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("README.md"), b"# hi").unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.workspaces[app.active_ws].cwd = root.clone();
    app.sidebars.left.docks.push(DockKind::Files);
    app.ensure_file_tree();
    app.file_tree
        .apply_dir(root.clone(), crate::files::read_dir_entries(&root));

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let text = buffer_text(&term);

    let file_row = text
        .lines()
        .find(|l| l.contains("README.md"))
        .expect("file row drawn");
    let dir_row = text
        .lines()
        .find(|l| l.contains("src") && l.contains('▸'))
        .expect("folder row drawn");
    assert!(
        file_row.contains('•'),
        "file row carries the dot: {file_row:?}"
    );

    // Both names must start in the same column.
    let name_col = |line: &str, name: &str| line.find(name).expect("name on row");
    assert_eq!(
        name_col(file_row, "README.md"),
        name_col(dir_row, "src"),
        "file names line up with folder names\n  file: {file_row:?}\n  dir:  {dir_row:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Dotfiles show by default; the Settings → General toggle hides them and
/// persists that choice, while `.git` stays hidden either way. Regression:
/// `show_hidden` existed but was unreachable (no keybinding, menu, config, or
/// button set it), so it was stuck off with no way to change it (docs/38).
#[test]
fn files_show_hidden_defaults_on_and_the_setting_persists() {
    let _env = crate::persist::test_env("files-hidden-toggle");
    let root = std::env::temp_dir().join(format!("luvus-fth-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::write(root.join(".env"), b"X=1").unwrap();
    std::fs::write(root.join("main.rs"), b"fn main(){}").unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.workspaces[app.active_ws].cwd = root.clone();
    app.sidebars.left.docks.push(DockKind::Files);
    app.ensure_file_tree();
    app.file_tree
        .apply_dir(root.clone(), crate::files::read_dir_entries(&root));

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    // Default on: the dotfile shows, `.git` never does.
    let text = buffer_text(&term);
    assert!(text.contains(".env"), "dotfile shown by default");
    assert!(!text.contains(".git"), ".git stays hidden regardless");

    // Flip the Settings → General "Show hidden files" row (what the toggle
    // does under the hood): dotfiles hide, live, without a re-read.
    app.toggle_files_hidden();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(
        !buffer_text(&term).contains(".env"),
        "dotfile hidden after turning the setting off"
    );

    // The choice persists, so a fresh App reads it back off.
    assert!(!app.config.layout.files_show_hidden);
    app.flush_config_for_test(&rx);
    let reopened = App::new(120, 40, std::sync::mpsc::channel().0).unwrap();
    assert!(
        !reopened.file_tree.show_hidden,
        "a restart keeps the toggled-off choice"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The "Show hidden files" row appears in Settings → General, above the
/// notification section, so the divider index stays correct.
#[test]
fn general_tab_has_show_hidden_above_the_notify_divider() {
    let _env = crate::persist::test_env("general-show-hidden-row");
    let (tx, _rx) = std::sync::mpsc::channel();
    let app = App::new(80, 24, tx).unwrap();
    let rows = app.general_rows();
    let pos = rows
        .iter()
        .position(|r| *r == crate::app::GeneralRow::FilesShowHidden)
        .expect("show-hidden row present");
    assert!(
        pos < app.general_section_start(),
        "it is a general setting, above the Notify divider"
    );
}

/// Opening a file makes a native view leaf that renders the file's contents
/// and line numbers in a pane, scrolls, and closes with `x`.
#[test]
fn file_view_pane_renders_scrolls_and_closes() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let _env = crate::persist::test_env("file-view-pane");

    let dir = std::env::temp_dir().join(format!("luvus-fvp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("code.rs");
    let body: String = (1..=80).map(|i| format!("line number {i}\n")).collect();
    std::fs::write(&file, body).unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    // Open it in a permanent pane; apply the read synchronously.
    app.open_file_view(file.clone(), OpenTarget::Pane);
    let vid = app.layout().focus;
    assert!(
        app.views.contains_key(&vid),
        "a view leaf exists and is focused"
    );
    if let Some(ViewKind::File(v)) = app.views.get_mut(&vid) {
        v.apply(crate::files::read_file(&file));
    }

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let text = buffer_text(&term);
    assert!(text.contains("code.rs"), "the pane title shows the file");
    assert!(text.contains("line number 1"), "first line rendered");
    assert!(text.contains("80 lines"), "footer line count");
    assert!(!text.contains("line number 80"), "bottom not visible yet");

    // Scroll to the bottom via the key path, then it shows.
    app.handle_file_key(vid, KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(
        buffer_text(&term).contains("line number 80"),
        "scrolled to end"
    );

    // `x` closes the view leaf; the tile collapses back to the shell.
    app.handle_file_key(vid, KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    assert!(!app.views.contains_key(&vid), "view leaf closed");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Live refresh: editing a file on disk re-reads the open view (FILE-5).
#[test]
fn open_view_live_refreshes_on_disk_change() {
    let _env = crate::persist::test_env("file-live-refresh");
    let dir = std::env::temp_dir().join(format!("luvus-lr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("live.txt");
    std::fs::write(&file, b"before\n").unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.open_file_view(file.clone(), OpenTarget::Pane);
    let vid = app.layout().focus;
    // Wait for the *text* to land. Each scheduled read sends two events —
    // `FileRead`, then `FileChanges` once `git diff` returns — so simply
    // taking the next event races: whichever the worker happens to have
    // queued first wins. Pump until the one we need arrives.
    pump_until_file_read(&rx, &mut app, vid);
    assert_eq!(
        app.views.get(&vid).and_then(|view| match view {
            ViewKind::File(view) => Some(view.line_count()),
            ViewKind::Diff(_) | ViewKind::Preview(_) => None,
        }),
        Some(1),
        "initial content is one line"
    );

    // Change the file with a strictly newer mtime, then tick.
    std::fs::write(&file, b"after edit\nsecond line\n").unwrap();
    filetime_set(&file, std::time::SystemTime::now());
    app.ensure_file_views();
    // A re-read was scheduled; apply events until its text arrives — the
    // first read's trailing `FileChanges` may still be queued ahead of it.
    pump_until_file_read(&rx, &mut app, vid);
    if let Some(ViewKind::File(v)) = app.views.get(&vid) {
        assert_eq!(v.line_count(), 2, "the view reloaded the edited file");
    } else {
        panic!("view gone");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Apply events until the requested view's `FileRead` has been handled, or
/// the deadline passes.
///
/// A scheduled read emits `FileRead` **and** `FileChanges`; the two arrive in
/// whatever order the worker gets to them, and a previous read's
/// `FileChanges` can still be in the queue. Waiting for the specific event
/// makes the test independent of that timing (it was a CI-only flake: on a
/// faster `git diff` the stale `FileChanges` was consumed instead of the
/// re-read, so the view kept its old contents).
fn pump_until_file_read(rx: &std::sync::mpsc::Receiver<AppEvent>, app: &mut App, expected: PaneId) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        let Ok(ev) = rx.recv_timeout(std::time::Duration::from_millis(250)) else {
            continue;
        };
        let was_read = matches!(&ev, AppEvent::FileRead { id, .. } if *id == expected);
        app.handle_event(ev);
        if was_read {
            return;
        }
    }
    panic!("no FileRead for {expected:?} arrived within the deadline");
}

/// Apply events until the requested directory's listing has been handled.
/// A newly-created app also produces PTY and background-scan events, so
/// consuming only the next event makes directory tests race those workers.
fn pump_until_dir_read(
    rx: &std::sync::mpsc::Receiver<AppEvent>,
    app: &mut App,
    expected: &std::path::Path,
) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        let Ok(ev) = rx.recv_timeout(std::time::Duration::from_millis(250)) else {
            continue;
        };
        let was_read = matches!(&ev, AppEvent::DirRead { path, .. } if path == expected);
        app.handle_event(ev);
        if was_read {
            return;
        }
    }
    panic!(
        "no DirRead for {} arrived within the deadline",
        expected.display()
    );
}

/// Set a file's mtime, portable enough for the test (via a fresh write's
/// natural mtime is unreliable at sub-second resolution, so bump explicitly).
fn filetime_set(path: &std::path::Path, _when: std::time::SystemTime) {
    // Touch by rewriting; most filesystems give it a newer mtime than the
    // view's recorded one. If equal, sleep briefly and rewrite once more.
    let cur = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let data = std::fs::read(path).unwrap();
    std::fs::write(path, &data).unwrap();
    if std::fs::metadata(path).and_then(|m| m.modified()).ok() == cur {
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(path, &data).unwrap();
    }
}

/// Opening a file that is already open focuses the existing view instead of
/// making a duplicate; `y` copies the whole file to the clipboard.
#[test]
fn reopening_focuses_existing_and_copy_yanks_content() {
    let _env = crate::persist::test_env("file-dedup-copy");
    let dir = std::env::temp_dir().join(format!("luvus-dc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a.txt");
    std::fs::write(&file, b"line one\nline two\n").unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    app.open_file_view(file.clone(), OpenTarget::Tab);
    let first = app.layout().focus;
    // Drain the read so content is present.
    pump_until_file_read(&rx, &mut app, first);
    let tabs_before = app.workspaces[app.active_ws].tabs.len();
    let views_before = app.views.len();

    // Re-open the same file: no new tab, no new view, and it is focused.
    app.open_file_view(file.clone(), OpenTarget::Tab);
    assert_eq!(
        app.workspaces[app.active_ws].tabs.len(),
        tabs_before,
        "no duplicate tab"
    );
    assert_eq!(app.views.len(), views_before, "no duplicate view");
    assert_eq!(app.layout().focus, first, "the existing view is focused");

    // `y` copies the whole file through the clipboard path.
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    app.handle_file_key(first, KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    assert_eq!(
        app.pending_clipboard.as_deref(),
        Some("line one\nline two"),
        "the file content is queued to the clipboard"
    );
    assert!(
        app.toast.is_none(),
        "queueing a copy is not clipboard success"
    );
    app.handle_event(crate::event::AppEvent::LocalClipboardSucceeded);
    assert_eq!(
        app.toast.as_ref().map(|(text, _)| text.as_str()),
        Some("Copied to Clipboard")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Dragging the mouse across a file view selects text and copies it on
/// release — the same drag-to-clipboard as a pane (docs/38).
#[test]
fn mouse_drag_selects_and_copies_file_text() {
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    let _env = crate::persist::test_env("file-drag-copy");
    let dir = std::env::temp_dir().join(format!("luvus-md-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("s.txt");
    std::fs::write(&file, b"hello world\nsecond line\n").unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.open_file_view(file.clone(), OpenTarget::Tab);
    let vid = app.layout().focus;
    pump_until_file_read(&rx, &mut app, vid);

    // Render so `pane_content_rects` (needed for hit-testing the drag) is set.
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let content = app
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == vid)
        .map(|(_, r)| *r)
        .expect("the view has a content rect");

    // Drag across the first text line: text starts after the gutter.
    let gutter = crate::files::gutter_width(2);
    let x0 = content.x + gutter + 1; // first text column
    let y = content.y; // first visible line
    let down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: x0,
        row: y,
        modifiers: KeyModifiers::NONE,
    };
    let drag = MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        column: x0 + 4, // select "hello"
        row: y,
        modifiers: KeyModifiers::NONE,
    };
    let up = MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: x0 + 4,
        row: y,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_event(AppEvent::Mouse(down));
    app.handle_event(AppEvent::Mouse(drag));
    assert!(
        app.selection.is_some(),
        "a selection is built over the view"
    );
    app.handle_event(AppEvent::Mouse(up));

    assert_eq!(
        app.pending_clipboard.as_deref(),
        Some("hello"),
        "the dragged text was copied to the clipboard"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A file view opened in a tab survives a save/restore round trip.
#[test]
fn file_tab_survives_restore() {
    let _env = crate::persist::test_env("file-tab-restore");
    let dir = std::env::temp_dir().join(format!("luvus-fvr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("keep.txt");
    std::fs::write(&file, b"persisted body\n").unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.open_file_view(file.clone(), OpenTarget::Tab);
    let snap = crate::persist::snapshot(&app);

    let (tx2, _rx2) = std::sync::mpsc::channel();
    let restored = App::from_snapshot(snap, tx2).expect("restore");
    // Exactly one file view came back, pointing at the same path.
    let paths: Vec<_> = restored
        .views
        .values()
        .filter_map(|view| match view {
            ViewKind::File(view) => Some(view.path.clone()),
            ViewKind::Diff(_) | ViewKind::Preview(_) => None,
        })
        .collect();
    assert_eq!(paths, vec![file], "the file view was rebuilt on restore");

    let _ = std::fs::remove_dir_all(&dir);
}
#[test]
fn hidden_files_api_re_roots_and_reloads_after_restore() {
    let _env = crate::persist::test_env("files-api-restore");
    let root = std::env::temp_dir().join(format!("luvus-far-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("restored.txt"), b"restored\n").unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    app.workspaces[app.active_ws].cwd = root.clone();
    app.sidebars
        .left
        .docks
        .retain(|dock| dock != &DockKind::Files);
    app.sidebars
        .right
        .docks
        .retain(|dock| dock != &DockKind::Files);
    let snapshot = crate::persist::snapshot(&app);

    let (tx, rx) = std::sync::mpsc::channel();
    let mut restored = App::from_snapshot(snapshot, tx).expect("restore");
    assert!(
        restored.sidebars.side_of(&DockKind::Files).is_none(),
        "the regression requires a hidden FILES dock"
    );
    assert!(restored.file_tree.root().as_os_str().is_empty());

    let request_tree = |id: &str, app: &mut App| -> std::sync::mpsc::Receiver<String> {
        let (reply, response) = std::sync::mpsc::channel();
        app.handle_event(AppEvent::Api(crate::ipc::api::ApiRequest {
            id: id.to_string(),
            method: "files.tree".to_string(),
            params: serde_json::json!({}),
            reply,
        }));
        response
    };

    let first = request_tree("first", &mut restored);
    assert!(
        first
            .recv_timeout(std::time::Duration::from_millis(10))
            .is_err(),
        "the first tree waits for its off-loop root read"
    );
    pump_until_dir_read(&rx, &mut restored, &root);
    let loaded: serde_json::Value = serde_json::from_str(
        &first
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("first populated tree"),
    )
    .unwrap();
    assert_eq!(loaded["result"]["root"], root.to_string_lossy().as_ref());
    assert!(loaded["result"]["rows"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|row| row["name"] == "restored.txt")));

    restored
        .dispatch("files.refresh", &serde_json::json!({}))
        .unwrap();
    let refreshed = request_tree("refreshed", &mut restored);
    pump_until_dir_read(&rx, &mut restored, &root);
    let refreshed: serde_json::Value = serde_json::from_str(
        &refreshed
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("refreshed populated tree"),
    )
    .unwrap();
    assert_eq!(refreshed["result"]["root"], root.to_string_lossy().as_ref());
    assert!(refreshed["result"]["rows"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|row| row["name"] == "restored.txt")));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn file_view_frees_content_on_close() {
    let _env = crate::persist::test_env("file-mem-free");
    let dir = std::env::temp_dir().join(format!("luvus-mem-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("big.txt");
    let body: String = (0..50_000).map(|i| format!("line {i}\n")).collect();
    std::fs::write(&file, body).unwrap();
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_file_view(file.clone(), OpenTarget::Tab);
    let vid = app.layout().focus;
    if let Some(ViewKind::File(v)) = app.views.get_mut(&vid) {
        v.apply(crate::files::read_file(&file));
        assert_eq!(v.line_count(), 50_000, "content held while open");
    }
    // Closing drops the view entirely — no lingering content.
    app.close_pane(vid);
    assert!(
        !app.views.contains_key(&vid),
        "view (and its 50k lines) freed on close"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
#[test]
fn set_line_dock_no_stale_tail_when_row_shortens() {
    use ratatui::{backend::TestBackend, Terminal};
    let _env = crate::persist::test_env("stale-tail");
    let root = std::env::temp_dir().join(format!("luvus-st-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("VERYLONGFILENAME_abcdefghij.rs"), b"x").unwrap();
    std::fs::write(root.join("z_short.rs"), b"x").unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(60, 20, tx).unwrap();
    app.workspaces[app.active_ws].cwd = root.clone();
    app.sidebars.left.docks.push(crate::app::DockKind::Files);
    app.ensure_file_tree();
    app.file_tree
        .apply_dir(root.clone(), crate::files::read_dir_entries(&root));

    // The SAME Terminal reused across frames — this is where stale cells bite.
    let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    // Now hide the long file (show_hidden trick won't help; instead re-root to
    // an empty dir so the long row is replaced by nothing at that position).
    let empty = root.join("sub");
    std::fs::create_dir_all(&empty).unwrap();
    std::fs::write(empty.join("z.rs"), b"x").unwrap();
    app.workspaces[app.active_ws].cwd = empty.clone();
    app.file_tree.set_root(empty.clone());
    app.file_tree
        .apply_dir(empty.clone(), crate::files::read_dir_entries(&empty));
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    let buf = term.backend().buffer();
    let full: String = (0..buf.area.height)
        .map(|r| {
            (0..buf.area.width)
                .map(|c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !full.contains("VERYLONGFILENAME"),
        "stale tail from the previous longer row leaked:\n{full}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
/// Clicking a folder schedules its read immediately (not on the next 1 Hz
/// tick), so it loads without a visible lag.
#[test]
fn expanding_a_folder_loads_it_immediately() {
    let _env = crate::persist::test_env("file-expand-now");
    let root = std::env::temp_dir().join(format!("luvus-ex-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("sub/inner.rs"), b"x").unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.workspaces[app.active_ws].cwd = root.clone();
    app.sidebars.left.docks.push(DockKind::Files);
    app.ensure_file_tree();
    // Apply the root read so `sub` is a visible row.
    pump_until_dir_read(&rx, &mut app, &root);

    // Click `sub` to expand it — WITHOUT calling ensure_file_tree again.
    let idx = app
        .file_tree
        .visible_rows()
        .iter()
        .position(|r| r.name == "sub")
        .expect("sub row");
    app.file_row_activate(idx, OpenTarget::Tab);

    // A read for `sub` must already be in flight — arrives without any tick.
    pump_until_dir_read(&rx, &mut app, &root.join("sub"));
    assert!(
        app.file_tree
            .visible_rows()
            .iter()
            .any(|r| r.name == "inner.rs"),
        "the folder's contents loaded right after the click"
    );
    let _ = std::fs::remove_dir_all(&root);
}
/// Closing a file tab via the ✕ / prefix-X path (`close_tab`, not `close_pane`)
/// must forget its view, so the same file can be opened again. Regression for
/// the reported bug: after open → close → the row became un-clickable because a
/// stale `views` entry made `open_file_view` focus a tab that no longer existed.
#[test]
fn closing_a_file_tab_lets_it_reopen() {
    let _env = crate::persist::test_env("file-reopen");
    let dir = std::env::temp_dir().join(format!("luvus-reopen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("r.txt");
    std::fs::write(&file, b"body\n").unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    // Open in a tab (the plain-click default).
    app.open_file_view(file.clone(), OpenTarget::Tab);
    let vid = app.layout().focus;
    assert!(app.views.contains_key(&vid), "the file view is open");
    let file_tab = app.workspaces[app.active_ws].active_tab;

    // Close it the way the ✕ / prefix-X does — NOT through close_pane.
    app.close_tab(file_tab);
    assert!(
        !app.views.contains_key(&vid),
        "the view is forgotten when its tab is closed (no orphan)"
    );

    // Reopen the same file: a brand-new view leaf is created and focused,
    // rather than silently focusing the dead one (which read as un-clickable).
    app.open_file_view(file.clone(), OpenTarget::Tab);
    let vid2 = app.layout().focus;
    assert!(app.views.contains_key(&vid2), "reopened into a fresh view");
    assert_ne!(vid, vid2, "a new leaf, not the stale id");

    let _ = std::fs::remove_dir_all(&dir);
}

/// End-to-end through the real mouse path: click a file row to open it, close
/// its tab, then click the row again — it must reopen. Reproduces the reported
/// "won't open the second time" via `handle_event(Mouse)`, not direct calls.
/// Pinned to "open in tab", because that is the mode this bug lives in: a
/// preview never gets a tab of its own to close.
#[test]
fn clicking_a_file_reopens_after_its_tab_is_closed() {
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    let _env = crate::persist::test_env("file-click-reopen");
    let root = std::env::temp_dir().join(format!("luvus-cr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("hello.txt"), b"hi\n").unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.config.layout.file_click = crate::config::FILE_CLICK_TAB.to_string();
    app.workspaces[app.active_ws].cwd = root.clone();
    app.sidebars.left.docks.push(DockKind::Files);
    app.ensure_file_tree();
    while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_millis(300)) {
        app.handle_event(ev);
    }

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    let click_file = |app: &mut App, term: &mut Terminal<TestBackend>| {
        term.draw(|f| crate::ui::render(f, app)).unwrap();
        let (_, rect) = app
            .file_tree_rects
            .iter()
            .find(|(i, _)| app.file_tree.visible_rows()[*i].name == "hello.txt")
            .cloned()
            .expect("hello.txt has a clickable rect");
        let down = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 3,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_event(AppEvent::Mouse(down));
    };

    // First click: opens a file view.
    click_file(&mut app, &mut term);
    assert_eq!(app.views.len(), 1, "first click opened the file");
    let first = app.layout().focus;

    // Close its tab the way the tab ✕ does.
    let file_tab = app.workspaces[app.active_ws].active_tab;
    app.close_tab(file_tab);
    assert_eq!(app.views.len(), 0, "closing the tab forgot the view");

    // Second click on the same row: must reopen (a fresh view leaf).
    click_file(&mut app, &mut term);
    assert_eq!(
        app.views.len(),
        1,
        "clicking the file again reopened it (the reported bug)"
    );
    assert_ne!(app.layout().focus, first, "reopened into a new leaf");

    let _ = std::fs::remove_dir_all(&root);
}

/// A line longer than the pane wraps onto the next row instead of being
/// clipped at the right edge, so no content is hidden (the reported bug).
#[test]
fn long_line_wraps_and_shows_its_tail() {
    let _env = crate::persist::test_env("file-wrap");
    let dir = std::env::temp_dir().join(format!("luvus-wrap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("long.md");
    // One line far wider than a narrow pane; unique head and tail words.
    let body = "HEADWORD ".to_string() + &"filler ".repeat(20) + "TAILWORD";
    std::fs::write(&file, &body).unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(40, 20, tx).unwrap();
    app.open_file_view(file.clone(), OpenTarget::Tab);
    let vid = app.layout().focus;
    pump_until_file_read(&rx, &mut app, vid);
    assert!(
        matches!(
            app.views.get(&vid),
            Some(ViewKind::File(v)) if v.wrap
        ),
        "the view opened wrapped"
    );

    let mut term = Terminal::new(TestBackend::new(40, 20)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let text = buffer_text(&term);
    assert!(text.contains("HEADWORD"), "the head of the line renders");
    assert!(
        text.contains("TAILWORD"),
        "the tail wraps onto a later row and is visible, not clipped:\n{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A file created outside luvus (agent, terminal, another process) appears in
/// the tree on the next rescan, and an unchanged rescan does not churn it.
#[test]
fn external_new_file_is_picked_up_by_rescan() {
    let _env = crate::persist::test_env("file-external-add");
    let root = std::env::temp_dir().join(format!("luvus-ext-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("existing.rs"), b"x").unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 30, tx).unwrap();
    app.workspaces[app.active_ws].cwd = root.clone();
    app.sidebars.left.docks.push(DockKind::Files);
    app.ensure_file_tree();
    while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_millis(300)) {
        app.handle_event(ev);
    }
    assert!(
        app.file_tree
            .visible_rows()
            .iter()
            .any(|r| r.name == "existing.rs"),
        "the initial file is in the tree"
    );
    // Nothing changed on disk: a rescan (forced by resetting the gate) must not
    // mark the tree dirty, so the cached rows are reused.
    app.last_file_scan_at = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(10))
        .unwrap();
    app.ensure_file_tree();
    while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_millis(300)) {
        app.handle_event(ev);
    }

    // A new file appears WITHOUT going through luvus's own CRUD.
    std::fs::write(root.join("dropped.rs"), b"y").unwrap();
    // Force the rescan gate open and tick again.
    app.last_file_scan_at = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(10))
        .unwrap();
    app.ensure_file_tree();
    while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_millis(300)) {
        app.handle_event(ev);
    }
    assert!(
        app.file_tree
            .visible_rows()
            .iter()
            .any(|r| r.name == "dropped.rs"),
        "the externally-created file showed up after a rescan"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The right-click menu creates, renames, and deletes on disk (docs/38 FILE-6).
#[test]
fn file_menu_crud_creates_renames_deletes() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let _env = crate::persist::test_env("file-crud");
    let root = std::env::temp_dir().join(format!("luvus-crud-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/old.rs"), b"x").unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 30, tx).unwrap();
    app.workspaces[app.active_ws].cwd = root.clone();
    app.sidebars.left.docks.push(DockKind::Files);
    app.ensure_file_tree();
    // drain root read + expand src
    while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_millis(300)) {
        app.handle_event(ev);
    }
    let src_idx = app
        .file_tree
        .visible_rows()
        .iter()
        .position(|r| r.name == "src")
        .unwrap();
    app.file_row_activate(src_idx, OpenTarget::Tab); // expand
    while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_millis(300)) {
        app.handle_event(ev);
    }

    let typ = |app: &mut App, s: &str| {
        for c in s.chars() {
            app.file_prompt_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
    };

    // New file inside `src`.
    let src_idx = app
        .file_tree
        .visible_rows()
        .iter()
        .position(|r| r.name == "src")
        .unwrap();
    app.open_file_menu(src_idx, 5, 5);
    app.file_menu_action_pub(crate::app::FileMenuItem::NewFile);
    typ(&mut app, "created.rs");
    app.file_prompt_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    pump_file_mutation(&rx, &mut app);
    assert!(
        root.join("src/created.rs").exists(),
        "new file created on disk"
    );

    // Rename old.rs -> new.rs.
    while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_millis(300)) {
        app.handle_event(ev);
    }
    let old_idx = app
        .file_tree
        .visible_rows()
        .iter()
        .position(|r| r.name == "old.rs")
        .unwrap();
    app.open_file_menu(old_idx, 5, 6);
    app.file_menu_action_pub(crate::app::FileMenuItem::Rename);
    // clear the pre-filled name then type the new one
    for _ in 0..20 {
        app.file_prompt_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
    }
    typ(&mut app, "new.rs");
    app.file_prompt_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    pump_file_mutation(&rx, &mut app);
    assert!(
        root.join("src/new.rs").exists() && !root.join("src/old.rs").exists(),
        "renamed"
    );

    // Delete created.rs.
    while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_millis(300)) {
        app.handle_event(ev);
    }
    let c_idx = app
        .file_tree
        .visible_rows()
        .iter()
        .position(|r| r.name == "created.rs")
        .unwrap();
    app.open_file_menu(c_idx, 5, 7);
    app.file_menu_action_pub(crate::app::FileMenuItem::Delete);
    app.file_delete_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    pump_file_mutation(&rx, &mut app);
    assert!(!root.join("src/created.rs").exists(), "deleted");

    let _ = std::fs::remove_dir_all(&root);
}
/// Delete requires the confirm modal: choosing Delete does NOT remove the
/// file, cancelling leaves it, and only `y`/⏎ actually deletes.
#[test]
fn delete_needs_confirmation() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let _env = crate::persist::test_env("file-del-guard");
    let root = std::env::temp_dir().join(format!("luvus-dg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("keep.rs");
    std::fs::write(&file, b"x").unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.workspaces[app.active_ws].cwd = root.clone();
    app.sidebars.left.docks.push(DockKind::Files);
    app.ensure_file_tree();
    while let Ok(ev) = rx.recv_timeout(std::time::Duration::from_millis(300)) {
        app.handle_event(ev);
    }
    let idx = app
        .file_tree
        .visible_rows()
        .iter()
        .position(|r| r.name == "keep.rs")
        .unwrap();

    // Choosing Delete arms the confirm modal but does NOT touch disk.
    app.open_file_menu(idx, 5, 5);
    app.file_menu_action_pub(crate::app::FileMenuItem::Delete);
    assert!(app.file_delete.is_some(), "the confirm modal is armed");
    assert!(
        file.exists(),
        "nothing deleted yet — waiting on confirmation"
    );

    // Cancelling (Esc) leaves the file and closes the modal.
    app.file_delete_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        app.file_delete.is_none() && file.exists(),
        "cancel keeps the file"
    );

    // Only y/Enter deletes.
    app.open_file_menu(idx, 5, 5);
    app.file_menu_action_pub(crate::app::FileMenuItem::Delete);
    app.file_delete_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    pump_file_mutation(&rx, &mut app);
    assert!(!file.exists(), "confirmed delete removes it");

    let _ = std::fs::remove_dir_all(&root);
}

fn pump_file_mutation(rx: &std::sync::mpsc::Receiver<AppEvent>, app: &mut App) {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(3);
    while app.file_mutation_inflight {
        let event = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("file mutation completion");
        app.handle_event(event);
    }
}

// ── Insert Path (docs/38 FILE-6) ─────────────────────────────────────────

/// Build a FILES menu for `path` without going through the tree, the way
/// the other menu tests here do.
fn insert_menu(path: &Path) -> FileMenu {
    FileMenu {
        path: path.to_path_buf(),
        is_dir: false,
        anchor: (0, 0),
        items: Vec::new(),
        selected: None,
        editors: Vec::new(),
    }
}

/// `Insert Path` types into the pane the user was already in, and inserts
/// the absolute path *verbatim* — spaces intact, and with nothing appended.
///
/// The missing trailing `\r` is the point: the path lands in the prompt for
/// the user to finish the command around. Anything that submitted it would
/// run a half-written command line.
#[test]
fn insert_path_types_the_path_into_the_focused_pane_without_submitting_it() {
    let _env = crate::persist::test_env("files-insert-path");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    // Two panes, so "the focused one" is a real choice rather than the only
    // pane there is.
    app.split(Axis::Col);
    assert_eq!(app.layout().len(), 2, "two panes to choose between");
    let focused = app.layout().focus;

    // A name with spaces: the shell would need it quoted, which is the
    // user's business — the insert must not mangle or requote it.
    let path = std::env::temp_dir().join("luvus insert/my notes.md");
    let expected = path.to_string_lossy().into_owned();
    assert!(
        expected.contains(' '),
        "the fixture is the interesting case"
    );

    assert_eq!(
        app.insert_path(&path),
        InsertPath::Inserted {
            target: focused,
            text: expected.clone(),
        },
        "the focused pane got the absolute path, spaces and all"
    );
}

/// Opening the FILES dock and its context menu must not move pane focus, so
/// the pane `Insert Path` targets is still the one the user was typing in.
///
/// This is the whole reason the action is worth having: reaching for the
/// file tree to name a file would otherwise cost you the prompt you were
/// naming it for.
#[test]
fn opening_the_files_menu_does_not_change_the_insert_target() {
    let _env = crate::persist::test_env("files-insert-target");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.split(Axis::Col);
    let typing_in = app.layout().focus;

    // Everything the user does to reach the action.
    app.focus_files_tree();
    app.file_menu = Some(insert_menu(&std::env::temp_dir().join("target.rs")));
    assert_eq!(
        app.layout().focus,
        typing_in,
        "the dock and the menu left pane focus where it was"
    );

    let path = std::env::temp_dir().join("target.rs");
    assert!(
        matches!(
            app.insert_path(&path),
            InsertPath::Inserted { target, .. } if target == typing_in
        ),
        "the path went to the pane that had focus before the menu opened"
    );
}

/// Unix filenames may legally hold terminal controls. Newlines can submit
/// the prompt, while Escape can terminate bracketed paste and make the
/// remaining bytes act as input. Refuse the whole path rather than trim it:
/// a silently shortened path is a wrong path.
#[test]
fn insert_path_refuses_terminal_control_characters() {
    let _env = crate::persist::test_env("files-insert-control");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    for bad in [
        "two\nlines.txt",
        "carriage\rreturn.txt",
        "tab\tname.txt",
        "escape\u{1b}[201~name.txt",
        "delete\u{7f}name.txt",
    ] {
        let path = std::env::temp_dir().join(bad);
        assert_eq!(
            app.insert_path(&path),
            InsertPath::ControlCharacter,
            "{bad:?} must not reach the terminal"
        );
    }

    // And a path with no control character still inserts, so the guard is
    // not simply refusing everything.
    let good = std::env::temp_dir().join("ordinary.txt");
    assert!(matches!(
        app.insert_path(&good),
        InsertPath::Inserted { .. }
    ));
}

/// A Unix path is bytes, not text. `to_string_lossy` would turn an invalid
/// byte into U+FFFD and insert a path that reads plausibly and does not
/// exist — the same "a wrong path is worse than no path" argument that
/// refuses control characters rather than trimming them.
#[cfg(unix)]
#[test]
fn insert_path_refuses_a_path_that_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt;

    let _env = crate::persist::test_env("files-insert-not-utf8");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    let name = std::ffi::OsStr::from_bytes(b"not\xffutf8.txt");
    let path = std::env::temp_dir().join(name);
    assert_eq!(
        app.insert_path(&path),
        InsertPath::NotUtf8,
        "a lossy conversion would have inserted a path that does not exist"
    );
}

/// A native read-only view is not a terminal: there is no prompt to insert
/// into, so the action says so instead of quietly doing nothing.
#[test]
fn insert_path_reports_a_focused_leaf_that_is_not_a_pane() {
    let _env = crate::persist::test_env("files-insert-no-pane");
    let dir = std::env::temp_dir().join(format!("luvus-ip-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("readme.md");
    std::fs::write(&file, b"hello\n").unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    // Focus a native file view rather than a terminal.
    app.open_file_view(file.clone(), OpenTarget::Tab);
    assert!(
        app.views.contains_key(&app.layout().focus),
        "the focused leaf is a native view, not a pane"
    );

    assert_eq!(
        app.insert_path(&file),
        InsertPath::NoPane,
        "a view has no prompt to insert into"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The menu row runs the action: picking `Insert Path` for a path that has
/// to be refused produces the refusal, which nothing else in the menu does.
#[test]
fn the_insert_path_row_runs_the_action() {
    let _env = crate::persist::test_env("files-insert-row");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    app.file_menu = Some(insert_menu(&std::env::temp_dir().join("two\nlines.txt")));
    app.file_menu_action_pub(FileMenuItem::InsertPath);
    assert_eq!(
        app.toast.as_ref().map(|(text, _)| text.as_str()),
        Some("path contains a control character"),
        "the row reached insert_path and reported its refusal"
    );
}

/// The row is offered for folders too — a directory path is as useful to
/// type as a file's — matching `Copy Path` rather than the open actions.
#[test]
fn insert_path_is_offered_for_files_and_folders() {
    for is_dir in [false, true] {
        let menu = FileMenu {
            path: PathBuf::from("/tmp/x"),
            is_dir,
            anchor: (0, 0),
            items: Vec::new(),
            selected: None,
            editors: Vec::new(),
        };
        let items = menu.build_items();
        assert!(
            items.contains(&FileMenuItem::InsertPath),
            "Insert Path offered (is_dir={is_dir})"
        );
        let copy = items.iter().position(|i| *i == FileMenuItem::CopyPath);
        let insert = items.iter().position(|i| *i == FileMenuItem::InsertPath);
        assert!(copy < insert, "it sits with Copy Path, just below it");
    }
}

// ── Open as Workspace ────────────────────────────────────────────────────

#[test]
fn open_as_new_workspace_is_offered_for_folders_only() {
    let file = FileMenu {
        path: PathBuf::from("/tmp/x.rs"),
        is_dir: false,
        anchor: (0, 0),
        items: Vec::new(),
        selected: None,
        editors: Vec::new(),
    };
    let file_items = file.build_items();
    assert!(
        !file_items.contains(&FileMenuItem::OpenAsNewWorkspace),
        "files do not get Open as Workspace"
    );

    let folder = FileMenu {
        path: PathBuf::from("/tmp"),
        is_dir: true,
        anchor: (0, 0),
        items: Vec::new(),
        selected: None,
        editors: Vec::new(),
    };
    let folder_items = folder.build_items();
    assert!(
        folder_items.contains(&FileMenuItem::OpenAsNewWorkspace),
        "folders get Open as Workspace"
    );
    let insert = folder_items
        .iter()
        .position(|i| *i == FileMenuItem::InsertPath);
    let open_ws = folder_items
        .iter()
        .position(|i| *i == FileMenuItem::OpenAsNewWorkspace);
    assert!(insert < open_ws, "Open as Workspace sits below Insert Path");
}

#[test]
fn open_as_new_workspace_creates_a_workspace_at_the_folder() {
    let _env = crate::persist::test_env("files-open-as-ws");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let before = app.workspaces.len();
    let dir = std::env::temp_dir().join("luvus-open-as-ws-new");
    let _ = std::fs::create_dir_all(&dir);

    app.sidebars.left.docks.push(DockKind::Files);
    app.ensure_file_tree();
    let previous_root = app.file_tree.root().to_path_buf();

    app.file_menu = Some(FileMenu {
        path: dir.clone(),
        is_dir: true,
        anchor: (0, 0),
        items: Vec::new(),
        selected: None,
        editors: Vec::new(),
    });
    app.file_menu_action_pub(FileMenuItem::OpenAsNewWorkspace);

    assert_eq!(
        app.workspaces.len(),
        before + 1,
        "a new workspace was added"
    );
    assert!(
        crate::platform::same_path(&app.workspaces[app.active_ws].cwd, &dir),
        "the new workspace is focused at the clicked folder"
    );
    assert!(
        crate::platform::same_path(app.file_tree.root(), &dir),
        "FILES re-roots immediately, not on the next detect_tick"
    );
    assert!(
        !crate::platform::same_path(app.file_tree.root(), &previous_root),
        "tree left the previous workspace root"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn open_as_new_workspace_focuses_an_already_open_workspace() {
    let _env = crate::persist::test_env("files-open-as-ws-focus");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let dir = std::env::temp_dir().join("luvus-open-as-ws-focus");
    let _ = std::fs::create_dir_all(&dir);
    assert!(app.create_workspace_at(dir.clone()), "seed workspace");
    let seeded = app.active_ws;
    let count = app.workspaces.len();

    // Focus something else so the action must move focus back.
    app.active_ws = 0;
    assert_ne!(app.active_ws, seeded);
    app.sidebars.left.docks.push(DockKind::Files);
    app.ensure_file_tree();
    assert!(
        !crate::platform::same_path(app.file_tree.root(), &dir),
        "tree starts on the other workspace"
    );

    app.file_menu = Some(FileMenu {
        path: dir.clone(),
        is_dir: true,
        anchor: (0, 0),
        items: Vec::new(),
        selected: None,
        editors: Vec::new(),
    });
    app.file_menu_action_pub(FileMenuItem::OpenAsNewWorkspace);

    assert_eq!(app.workspaces.len(), count, "no duplicate workspace");
    assert_eq!(app.active_ws, seeded, "existing workspace is focused");
    assert!(
        crate::platform::same_path(app.file_tree.root(), &dir),
        "FILES re-roots to the focused workspace immediately"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Switching workspaces must not wait for PTY activity. The periodic
/// re-root rides the CWD scan, which only runs after a pane prints, so a
/// switch between quiet workspaces used to leave FILES on the old folder.
#[test]
fn workspace_switch_reroots_files_without_pane_activity() {
    let _env = crate::persist::test_env("files-follow-active-root");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let dir = std::env::temp_dir().join(format!("luvus-follow-root-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    assert!(app.create_workspace_at(dir.clone()), "seed workspace");
    let target = app.active_ws;
    app.active_ws = 0;
    app.sidebars.left.docks.push(DockKind::Files);
    app.ensure_file_tree();
    assert!(!crate::platform::same_path(app.file_tree.root(), &dir));

    // A bare index switch, like most switch paths perform, with every pane
    // quiet and no client attached: no CWD scan can run on this tick.
    app.active_ws = target;
    app.runtime_cwd_dirty = false;
    app.runtime_cwd_dirty_panes.clear();
    assert!(
        app.detect_tick_with(std::time::Instant::now(), false),
        "the re-root asks for a repaint"
    );
    assert_eq!(
        app.file_tree.root(),
        app.workspaces[target].cwd.as_path(),
        "FILES follows the switch on the next loop turn"
    );
    assert!(
        !app.follow_active_file_root(),
        "an already-followed root costs no further work"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A folder that has never been read shows a loading line instead of a
/// blank dock that is indistinguishable from an empty folder.
#[test]
fn files_dock_says_loading_until_the_root_listing_arrives() {
    let _env = crate::persist::test_env("files-dock-loading");
    let root = std::env::temp_dir().join(format!("luvus-ft-loading-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("README.md"), b"# hi").unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.workspaces[app.active_ws].cwd = root.clone();
    app.sidebars.left.docks.push(DockKind::Files);
    app.ensure_file_tree();
    assert!(
        !app.file_tree.root_loaded(),
        "the root read is still in flight"
    );

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let text = buffer_text(&term);
    assert!(
        text.contains("loading…"),
        "an unread root says it is loading"
    );
    assert!(!text.contains("README.md"));
    assert!(app.file_tree_rects.is_empty(), "no clickable rows yet");

    app.file_tree
        .apply_dir(root.clone(), crate::files::read_dir_entries(&root));
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let text = buffer_text(&term);
    assert!(
        !text.contains("loading…"),
        "the listing replaces the loading line"
    );
    assert!(text.contains("README.md"));

    let _ = std::fs::remove_dir_all(&root);
}

/// Filtering owns its own file index, so it can return matches before the
/// lazy root listing arrives. The loading affordance must not hide those
/// results or their hit rectangles.
#[test]
fn files_filter_remains_visible_while_the_root_listing_loads() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let _env = crate::persist::test_env("files-filter-during-root-loading");
    let root =
        std::env::temp_dir().join(format!("luvus-filter-root-loading-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let match_path = root.join("match.rs");
    std::fs::write(&match_path, b"// match").unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.workspaces[app.active_ws].cwd = root.clone();
    app.sidebars.left.docks.push(DockKind::Files);
    app.ensure_file_tree();
    assert!(!app.file_tree.root_loaded());

    app.files_focused = true;
    app.handle_file_tree_key(KeyEvent::new(KeyCode::Char('\\'), KeyModifiers::NONE));
    app.handle_file_tree_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
    let filter = app.file_tree.filter.as_ref().unwrap();
    assert!(app.handle_event(AppEvent::FileFilterResults {
        instance: filter.instance,
        generation: filter.generation,
        rows: vec![crate::files::VisibleRow {
            path: match_path.clone(),
            name: "match.rs".into(),
            depth: 0,
            is_dir: false,
            expanded: false,
            loading: false,
        }],
        partial: false,
    }));

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let text = buffer_text(&term);
    assert!(text.contains("\\: m"), "the active query remains visible");
    assert!(text.contains("match.rs"), "the indexed match is rendered");
    assert_eq!(
        app.file_tree_rects.len(),
        1,
        "the indexed match remains clickable"
    );
    let rect = app.file_tree_rects[0].1;
    assert!(app.handle_event(crate::event::AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x + 3,
        row: rect.y,
        modifiers: KeyModifiers::NONE,
    })));
    let preview = app.layout().focus;
    assert_eq!(
        shown(&app, preview),
        match_path,
        "clicking the filtered row opens the match while the root is pending"
    );
    assert!(
        app.preview_views.contains(&preview),
        "the default click route opened the reusable preview"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// FILES can reach a folder through a symlink spelling while the open
/// workspace stores the resolved cwd. Lexical `same_path` would miss it.
#[cfg(unix)]
#[test]
fn open_as_new_workspace_focuses_through_a_symlink() {
    use std::os::unix::fs::symlink;

    let _env = crate::persist::test_env("files-open-as-ws-symlink");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    let base = std::env::temp_dir().join("luvus-open-as-ws-symlink");
    let real = base.join("real");
    let link = base.join("link");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&real).unwrap();
    symlink(&real, &link).unwrap();

    let resolved = std::fs::canonicalize(&real).unwrap();
    assert!(app.create_workspace_at(resolved), "seed at resolved path");
    let seeded = app.active_ws;
    let count = app.workspaces.len();
    app.active_ws = 0;

    app.file_menu = Some(FileMenu {
        path: link.clone(),
        is_dir: true,
        anchor: (0, 0),
        items: Vec::new(),
        selected: None,
        editors: Vec::new(),
    });
    app.file_menu_action_pub(FileMenuItem::OpenAsNewWorkspace);

    assert_eq!(app.workspaces.len(), count, "symlink must not duplicate");
    assert_eq!(
        app.active_ws, seeded,
        "symlink focuses the resolved workspace"
    );
    let _ = std::fs::remove_dir_all(&base);
}
