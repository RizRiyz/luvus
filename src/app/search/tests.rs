use super::*;

fn key(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)
}

#[test]
fn legacy_exact_search_uses_shared_folding_and_original_byte_columns() {
    let _env = crate::persist::test_env("exact-search-shared-folding");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane_id = app.layout().focus;
    let (response_tx, _response_rx) = std::sync::mpsc::channel();
    let shell_engine = std::mem::replace(
        &mut app.panes.get_mut(&pane_id).unwrap().engine,
        std::sync::Arc::new(std::sync::Mutex::new(
            crate::terminal::vt::alacritty::AlacrittyEngine::new(
                80,
                24,
                response_tx,
                crate::config::SCROLLBACK_BYTES_DEFAULT,
            ),
        )),
    );
    // Shell output must not reach the fixture's terminal grid.
    shell_engine.lock().unwrap().advance(b"shell prompt needle");
    let pane = app.panes.get(&pane_id).unwrap();
    pane.engine
        .lock()
        .unwrap()
        .advance("\x1b[H\x1b[2JKx needle ς ſ ı".as_bytes());

    let (needle, total) = app.search_all("needle", false);
    assert_eq!(total, 1);
    assert_eq!(needle[0].col, "Kx ".len());
    assert_eq!(app.search_all("σ", false).1, 1);
    assert_eq!(app.search_all("s", false).1, 1);
    assert_eq!(app.search_all("i", false).1, 0);
    assert_eq!(app.search_all("ı", false).1, 1);
}

#[test]
fn overlay_opens_with_navigation_recommendations_and_fuzzy_types() {
    let _env = crate::persist::test_env("fuzzy-search-open");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.workspaces[0].name = "Backend API".into();
    app.open_search();
    assert!(app.search.as_ref().is_some_and(|s| !s.results.is_empty()));
    for ch in ['b', 'a', 'p', 'i'] {
        app.search_key(key(ch));
    }
    assert!(app
        .search
        .as_ref()
        .unwrap()
        .metadata_matches
        .iter()
        .any(|result| result.entry.kind == SearchKind::Workspace));
}

#[test]
fn altgr_character_is_text_on_windows_and_a_ctrl_chord_elsewhere() {
    let _env = crate::persist::test_env("search-altgr");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_search();
    app.search_key(KeyEvent::new(
        KeyCode::Char('€'),
        KeyModifiers::CONTROL | KeyModifiers::ALT,
    ));

    let query = &app.search.as_ref().unwrap().query;
    if cfg!(windows) {
        assert_eq!(query, "€");
    } else {
        assert!(query.is_empty(), "Ctrl+Alt remains a real chord");
    }
}

#[test]
fn metadata_uses_cached_pane_title_without_terminal_inspection() {
    let _env = crate::persist::test_env("fuzzy-search-cached-pane-title");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.status.get_mut(&pane).unwrap().detected_title = Some(Arc::from("Cached pane title"));

    let metadata = app.search_metadata();
    let entry = metadata
        .iter()
        .find(|entry| matches!(entry.target, SearchTarget::Pane { pane: id } if id == pane))
        .expect("active pane must be searchable");
    assert_eq!(entry.label.as_ref(), "Cached pane title");
}

#[test]
fn file_catalog_keeps_its_explicit_workspace_root() {
    let root = std::path::PathBuf::from("/workspace/root");
    let relative = std::path::PathBuf::from("src/main.rs");
    let catalog = crate::search::files::FileCatalog {
        records: vec![crate::search::files::FileRecord {
            path: root.join(&relative),
            relative,
        }],
        truncated: false,
        partial: false,
    };

    let (entries, partial) =
        file_entries_from_catalogs(vec![(3, "workspace".into(), root.clone(), catalog)]);
    assert!(!partial);
    assert!(matches!(
        &entries[0].target,
        SearchTarget::File { ws: 3, workspace_cwd, .. } if workspace_cwd == &root
    ));
}

#[test]
fn escape_clears_then_closes() {
    let _env = crate::persist::test_env("fuzzy-search-escape");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_search();
    app.search_key(key('x'));
    app.search_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.search.as_ref().unwrap().query, "");
    app.search_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.search.is_none());
}

#[test]
fn tab_cycles_finder_scopes_in_both_directions() {
    let _env = crate::persist::test_env("fuzzy-search-scopes");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_search();
    app.search_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.search.as_ref().unwrap().scope, SearchScope::Navigate);
    app.search_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT));
    assert_eq!(app.search.as_ref().unwrap().scope, SearchScope::All);
}

#[test]
fn case_toggle_is_available_only_when_output_is_in_scope() {
    let _env = crate::persist::test_env("fuzzy-search-case-scope");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let ctrl_i = KeyEvent::new(KeyCode::Char('i'), KeyModifiers::CONTROL);
    app.open_search();

    app.search_set_scope(SearchScope::Files);
    app.search_key(ctrl_i);
    assert!(!app.search.as_ref().unwrap().case_sensitive);

    app.search_set_scope(SearchScope::All);
    app.search_key(ctrl_i);
    assert!(app.search.as_ref().unwrap().case_sensitive);

    app.search_set_scope(SearchScope::Navigate);
    app.search_key(ctrl_i);
    assert!(
        app.search.as_ref().unwrap().case_sensitive,
        "Navigate ignores the shortcut instead of changing Output's saved choice"
    );
}

#[test]
fn empty_file_scope_recommends_recently_opened_files() {
    let _env = crate::persist::test_env("fuzzy-search-recent-files");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let path = std::env::current_dir().unwrap().join("Cargo.toml");
    app.open_file_view(path, crate::app::files::OpenTarget::Preview);
    app.open_search();
    app.search_set_scope(SearchScope::Files);

    let search = app.search.as_ref().unwrap();
    assert!(search.query.is_empty());
    assert!(search.results.iter().any(|result| {
        result.entry.kind == SearchKind::File && result.entry.label.as_ref() == "Cargo.toml"
    }));
}

#[test]
fn output_ranking_drops_noisy_sparse_subsequences() {
    let entry = |label: &str| {
        SearchEntry::new(
            format!("output:1:{label}"),
            SearchKind::Output,
            label.into(),
            "default › workspace › tab 1 › pane 1".into(),
            [],
            SearchTarget::Output {
                pane: PaneId(1),
                row: 0,
                offset: 0,
                above: 0,
                line: label.into(),
            },
            false,
        )
    };
    let entries = vec![entry("fuzzy-benchmark-pane-1-auth-failure")];

    let (sparse, sparse_total) = rank_output(
        &entries,
        &FuzzyQuery::new("fzpn1fl", false),
        SearchScope::Output,
        10,
    );
    assert!(sparse.is_empty());
    assert_eq!(sparse_total, 0);

    let (dense, dense_total) = rank_output(
        &entries,
        &FuzzyQuery::new("auth fail", false),
        SearchScope::Output,
        10,
    );
    assert_eq!(dense.len(), 1);
    assert_eq!(dense_total, 1);
}

#[test]
fn fuzzy_api_is_async_and_returns_typed_navigation_results() {
    let _env = crate::persist::test_env("fuzzy-search-api");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.workspaces[0].name = "Backend API".into();
    let (reply, response) = std::sync::mpsc::channel();
    app.start_search_api(crate::ipc::api::ApiRequest {
        id: "search-test".into(),
        method: "search.query".into(),
        params: serde_json::json!({
            "query": "bapi",
            "scope": "navigate",
            "limit": 20,
        }),
        reply,
    });
    let line = response
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("search worker must reply");
    let value: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(value["result"]["type"], "search_query");
    assert!(value["result"]["matches"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["kind"] == "folder" && item["label"] == "Backend API"));
}

#[test]
fn structured_activation_revalidates_targets() {
    let _env = crate::persist::test_env("fuzzy-search-activate");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let (reply, _response) = std::sync::mpsc::channel();
    let request = crate::ipc::api::ApiRequest {
        id: "activate-test".into(),
        method: "search.activate".into(),
        params: serde_json::json!({
            "kind": "pane",
            "target": { "pane": pane.0.to_string() },
        }),
        reply,
    };
    let value: serde_json::Value =
        serde_json::from_str(&app.handle_search_activate(&request)).unwrap();
    assert_eq!(value["result"]["activated"], true);

    let bad = crate::ipc::api::ApiRequest {
        id: "bad-target".into(),
        method: "search.activate".into(),
        params: serde_json::json!({
            "kind": "pane",
            "target": { "pane": "4294967295" },
        }),
        reply: std::sync::mpsc::channel().0,
    };
    let value: serde_json::Value = serde_json::from_str(&app.handle_search_activate(&bad)).unwrap();
    assert_eq!(value["error"]["code"], "invalid_request");
}

#[test]
fn search_tab_navigation_starts_a_new_focus_history_branch() {
    let _env = crate::persist::test_env("search-focus-history-branch");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let first = app.layout().focus;
    let second = PaneId::alloc();
    let third = PaneId::alloc();
    let fourth = PaneId::alloc();
    app.workspaces[0]
        .tabs
        .push(super::super::Tab::panes(crate::layout::TileLayout::new(
            second,
        )));
    app.workspaces[0]
        .tabs
        .push(super::super::Tab::panes(crate::layout::TileLayout::new(
            third,
        )));
    app.workspaces[0]
        .tabs
        .push(super::super::Tab::panes(crate::layout::TileLayout::new(
            fourth,
        )));
    app.focus_tab(1).unwrap();
    app.focus_tab(2).unwrap();
    app.focus_history_back();
    assert_eq!(app.layout().focus, second);

    let cwd = app.workspaces[0].cwd.clone();
    let request = crate::ipc::api::ApiRequest {
        id: "history-tab-activate".into(),
        method: "search.activate".into(),
        params: serde_json::json!({
            "kind": "tab",
            "target": {
                "workspace": 0,
                "workspace_path": cwd,
                "tab": 4,
                "tab_panes": [fourth.0.to_string()],
            },
        }),
        reply: std::sync::mpsc::channel().0,
    };
    let value: serde_json::Value =
        serde_json::from_str(&app.handle_search_activate(&request)).unwrap();
    assert_eq!(value["result"]["activated"], true);
    assert_eq!(app.layout().focus, fourth);
    app.focus_history_forward();
    assert_eq!(
        app.layout().focus,
        fourth,
        "search navigation clears the abandoned forward branch"
    );
    assert_ne!(app.layout().focus, first);
}

#[test]
fn unnamed_tab_target_follows_the_tab_across_reordering() {
    let _env = crate::persist::test_env("fuzzy-search-tab-identity");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let first = PaneId::alloc();
    let second = PaneId::alloc();
    app.workspaces[0].tabs = [first, second]
        .into_iter()
        .map(|pane| super::super::Tab::panes(crate::layout::TileLayout::new(pane)))
        .collect();
    app.workspaces[0].active_tab = 0;
    let cwd = app.workspaces[0].cwd.clone();

    app.move_tab(0, 1).unwrap();
    assert_eq!(
        app.resolve_search_tab(0, &cwd, &[first]),
        Some(1),
        "the target follows the original unnamed tab instead of index 1"
    );

    let request = crate::ipc::api::ApiRequest {
        id: "tab-activate".into(),
        method: "search.activate".into(),
        params: serde_json::json!({
            "kind": "tab",
            "target": {
                "workspace": 0,
                "workspace_path": cwd,
                "tab": 1,
                "tab_panes": [first.0.to_string()],
            },
        }),
        reply: std::sync::mpsc::channel().0,
    };
    let value: serde_json::Value =
        serde_json::from_str(&app.handle_search_activate(&request)).unwrap();
    assert_eq!(value["result"]["activated"], true);
    assert_eq!(app.workspaces[0].active_tab, 1);
}

#[test]
fn pasted_text_updates_the_fuzzy_query_once() {
    let _env = crate::persist::test_env("fuzzy-search-paste");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_search();
    let generation = app.search.as_ref().unwrap().generation;

    assert!(app.handle_event(crate::event::AppEvent::Paste("Cargo\n.toml".into())));

    let search = app.search.as_ref().unwrap();
    assert_eq!(search.query, "Cargo.toml");
    assert_eq!(search.generation, generation.wrapping_add(1));
}

#[test]
fn selecting_a_known_session_requests_one_client_handoff() {
    let _env = crate::persist::test_env("fuzzy-search-session-handoff");
    std::fs::create_dir_all(crate::session::session_dir_for(Some("sibling"))).unwrap();
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_search();
    let index = app
        .search
        .as_ref()
        .unwrap()
        .results
        .iter()
        .position(|result| result.entry.id == "session:sibling")
        .unwrap();
    app.search.as_mut().unwrap().cursor = index;
    app.search_activate();
    assert_eq!(app.pending_session_switch.as_deref(), Some("sibling"));
    assert!(app.search.is_none());
}

#[test]
fn finder_file_actions_preserve_query_letters_and_validate_workspace() {
    let _env = crate::persist::test_env("finder-file-actions");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let cwd = app.workspaces[0].cwd.clone();
    let path = cwd.join("Cargo.toml");
    app.workspaces.push(crate::app::Workspace {
        id: "other-workspace".into(),
        name: "other".into(),
        cwd: cwd.join("other"),
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![crate::app::Tab::panes(crate::layout::TileLayout::new(
            PaneId::alloc(),
        ))],
        active_tab: 0,
        pinned: false,
    });
    app.active_ws = 1;
    app.open_search();
    app.search_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    assert_eq!(app.search.as_ref().unwrap().query, "a");
    assert!(app.file_menu.is_none());
    let entry = SearchEntry::new(
        "test-file".into(),
        SearchKind::File,
        "Cargo.toml".into(),
        String::new(),
        [],
        SearchTarget::File {
            ws: 0,
            path: path.clone(),
            workspace_cwd: cwd.clone(),
        },
        false,
    );
    app.search.as_mut().unwrap().results = vec![SearchMatch {
        entry,
        score: 1,
        label_positions: Vec::new(),
    }];
    app.workspaces[0].cwd = cwd.join("changed");
    app.search_key(KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE));
    assert!(app.file_menu.is_none());
    assert!(app.search.is_some());
    app.workspaces[0].cwd = cwd;
    let tabs = app.workspaces[0].tabs.len();
    app.search_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT));
    assert_eq!(app.search.as_ref().unwrap().query, "a");
    assert_eq!(
        app.active_ws, 1,
        "opening a menu preserves the underlying view"
    );
    assert_eq!(
        app.workspaces[0].tabs.len(),
        tabs,
        "menu does not open an editor"
    );
    assert_eq!(app.file_menu.as_ref().unwrap().path, path);
    assert_eq!(app.file_menu.as_ref().unwrap().selected, Some(0));
    app.search_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.file_menu.is_none());
    assert_eq!(app.search.as_ref().unwrap().query, "a");
    app.search_key(KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE));
    // A worker may replace the result list while the menu is open. The
    // action must use the menu's snapshot, not the new selected result.
    app.search.as_mut().unwrap().results.clear();
    app.file_menu_action_pub(crate::app::FileMenuItem::CopyPath);
    assert!(app.search.is_none());
    assert_eq!(app.active_ws, 0, "actions belong to the result's workspace");
    assert_eq!(app.pending_clipboard.as_deref(), path.to_str());
}

#[test]
fn finder_file_action_follows_workspace_across_index_shift() {
    let _env = crate::persist::test_env("finder-file-action-workspace-shift");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let target_cwd = app.workspaces[0].cwd.join("target");
    let target_path = target_cwd.join("Cargo.toml");
    app.workspaces.push(crate::app::Workspace {
        id: "target-workspace".into(),
        name: "target".into(),
        cwd: target_cwd.clone(),
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![crate::app::Tab::panes(crate::layout::TileLayout::new(
            PaneId::alloc(),
        ))],
        active_tab: 0,
        pinned: false,
    });
    app.open_search();
    app.search.as_mut().unwrap().results = vec![SearchMatch {
        entry: SearchEntry::new(
            "shifted-file".into(),
            SearchKind::File,
            "Cargo.toml".into(),
            String::new(),
            [],
            SearchTarget::File {
                ws: 1,
                path: target_path.clone(),
                workspace_cwd: target_cwd,
            },
            false,
        ),
        score: 1,
        label_positions: Vec::new(),
    }];

    app.search_file_actions();
    assert_eq!(app.file_menu.as_ref().unwrap().path, target_path);

    // Closing an earlier workspace shifts the target from index 1 to 0.
    // The deferred action follows its stable workspace ID, not the stale
    // result index.
    app.close_workspace(0);
    assert_eq!(app.workspaces[0].id, "target-workspace");
    app.file_menu_action_pub(crate::app::FileMenuItem::CopyPath);

    assert!(app.search.is_none());
    assert_eq!(app.active_ws, 0);
    assert_eq!(app.pending_clipboard.as_deref(), target_path.to_str());
}

#[test]
fn selecting_a_file_uses_the_configured_plain_click_default() {
    let _env = crate::persist::test_env("fuzzy-search-file-open");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let path = std::env::current_dir().unwrap().join("Cargo.toml");
    let workspace_cwd = app.workspaces[0].cwd.clone();
    app.open_file_view(path.clone(), crate::app::files::OpenTarget::Preview);
    let preview = app.layout().focus;
    let tabs_before = app.workspaces[0].tabs.len();

    app.open_search();
    let search = app.search.as_mut().unwrap();
    search.results = vec![SearchMatch {
        entry: SearchEntry::new(
            "file:0:Cargo.toml".into(),
            SearchKind::File,
            "Cargo.toml".into(),
            "default › Cargo.toml".into(),
            [],
            SearchTarget::File {
                ws: 0,
                path: path.clone(),
                workspace_cwd,
            },
            false,
        ),
        score: 1,
        label_positions: Vec::new(),
    }];
    search.cursor = 0;

    app.search_activate();

    assert_eq!(
        app.workspaces[0].tabs.len(),
        tabs_before + 1,
        "the read-only default opens a full file tab, never a preview"
    );
    assert!(app
        .views
        .values()
        .any(|view| matches!(view, crate::app::ViewKind::File(file) if file.path == path)));
    let file_tab = app.workspaces[0].active_tab;
    let leaves = app.workspaces[0].tabs[file_tab].layout.leaves();
    assert_eq!(leaves.len(), 1, "the fuzzy result owns a whole tab");
    assert_ne!(leaves[0], preview, "the preview pane was not reused");

    let tabs_after = app.workspaces[0].tabs.len();
    let file_tab_view = leaves[0];
    app.open_file_search_result(path);
    assert_eq!(app.workspaces[0].tabs.len(), tabs_after);
    assert_eq!(app.layout().focus, file_tab_view, "the whole tab is reused");
}

#[test]
fn match_display_spans_respects_case_mode_and_uses_display_cells() {
    assert_eq!(
        match_display_spans("hello Needle world", "needle", false),
        vec![(6, 6)]
    );
    assert!(match_display_spans("hello Needle world", "needle", true).is_empty());
    assert!(match_display_spans("nope", "needle", false).is_empty());
    assert_eq!(
        match_display_spans("前Needle后", "needle", false),
        vec![(2, 6)]
    );
    assert_eq!(
        match_display_spans("hit hit", "hit", true),
        vec![(0, 3), (4, 3)]
    );
}

#[test]
fn reopening_search_before_repaint_ignores_previous_hit_rects() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let _env = crate::persist::test_env("fuzzy-search-reopen-stale-click");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    let path = app.workspaces[0].cwd.join("Cargo.toml");
    let workspace_cwd = app.workspaces[0].cwd.clone();

    app.open_search();
    app.search.as_mut().unwrap().results = vec![SearchMatch {
        entry: SearchEntry::new(
            "session:old".into(),
            SearchKind::Session,
            "old-session".into(),
            "session".into(),
            [],
            SearchTarget::Session {
                name: "old-session".into(),
                current: false,
                running: true,
            },
            false,
        ),
        score: 10,
        label_positions: Vec::new(),
    }];

    let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let row_rect = app
        .active_frame
        .search_rects
        .iter()
        .find_map(|(index, rect)| (*index == 0).then_some(*rect))
        .expect("first search row hitbox rendered");
    let files_scope_rect = app
        .active_frame
        .search_scope_rects
        .iter()
        .find_map(|(scope, rect)| (*scope == SearchScope::Files).then_some(*rect))
        .expect("Files scope hitbox rendered");

    // Closing search clears previous hitboxes immediately.
    app.close_search();
    assert!(app.active_frame.search_rects.is_empty());
    assert!(app.active_frame.search_scope_rects.is_empty());

    // Reopening search without repainting must ignore clicks on the old row rect.
    app.open_search();
    app.search.as_mut().unwrap().results = vec![SearchMatch {
        entry: SearchEntry::new(
            "file:0:Cargo.toml".into(),
            SearchKind::File,
            "Cargo.toml".into(),
            "default › Cargo.toml".into(),
            [],
            SearchTarget::File {
                ws: 0,
                path: path.clone(),
                workspace_cwd,
            },
            false,
        ),
        score: 10,
        label_positions: Vec::new(),
    }];
    app.search_context_click(row_rect.x, row_rect.y);
    assert!(
        app.file_menu.is_none(),
        "stale row hitbox must not open file actions before repaint"
    );

    app.search.as_mut().unwrap().results = vec![SearchMatch {
        entry: SearchEntry::new(
            "session:review".into(),
            SearchKind::Session,
            "review".into(),
            "session".into(),
            [],
            SearchTarget::Session {
                name: "review".into(),
                current: false,
                running: true,
            },
            false,
        ),
        score: 10,
        label_positions: Vec::new(),
    }];
    app.search_click(row_rect.x, row_rect.y);
    assert!(
        app.pending_session_switch.is_none(),
        "stale row hitbox must not activate a recommendation before repaint"
    );
    assert!(app.search.is_none());

    // Direct reopen over a rendered search also clears stale hitboxes before repaint.
    app.open_search();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(!app.active_frame.search_scope_rects.is_empty());
    app.open_search();
    assert!(app.active_frame.search_rects.is_empty());
    assert!(app.active_frame.search_scope_rects.is_empty());
    app.search_click(files_scope_rect.x, files_scope_rect.y);
    assert!(app.search.is_none());
}
