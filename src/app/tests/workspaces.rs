use super::*;

/// The reported bug (docs/43 §3.3): open projectA then projectB, close
/// projectA, then close projectB — and **projectA came back** while the app
/// refused to close. `all_workspaces_closed` reset to a fresh node at
/// `std::env::current_dir()`, which in the server is the folder it was
/// launched from, i.e. projectA.
///
/// The server and attached client now remain usable with a neutral terminal
/// at `$HOME`, while the replacement snapshot is persisted immediately.
#[test]
fn closing_the_last_workspace_opens_a_home_terminal_without_resurrecting_one() {
    let _env = crate::persist::test_env("server-outlives");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.server_mode = true;

    // A second node, so this mirrors the report (close one, then the other)
    // rather than the single-node case.
    let dir = std::env::temp_dir().join("luvus-lastnode-4b1c9f");
    std::fs::create_dir_all(&dir).expect("temp dir");
    assert!(app.create_workspace_at(dir.clone()));
    assert_eq!(app.workspaces.len(), 2);

    // Close them both, ending with the last one.
    app.close_workspace(0);
    assert_eq!(app.workspaces.len(), 1, "the other node stays open");
    app.close_workspace(0);

    let home = crate::platform::home_dir().expect("the test host has a home directory");
    assert_eq!(app.workspaces.len(), 1, "a neutral workspace remains");
    assert!(
        crate::platform::same_path(&app.workspaces[0].cwd, &home),
        "the replacement is rooted at home, not a project or server launch folder"
    );
    assert_eq!(app.layout().len(), 1, "the user gets one real terminal");
    assert!(
        app.panes.contains_key(&app.layout().focus),
        "the replacement layout owns a live pane"
    );
    assert!(
        !app.should_quit,
        "the attached client remains connected; `server stop` ends the server"
    );
    assert!(
        app.persist_session_now,
        "the replacement snapshot is persisted without waiting for the debounce"
    );

    // The server keeps ticking while clients remain attached to the home terminal.
    for _ in 0..3 {
        app.detect_tick(Instant::now());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn closing_last_pane_opens_a_home_terminal_and_accepts_new_tab() {
    let _env = crate::persist::test_env("close-last-pane");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    app.handle_event(AppEvent::PtyExit(id)); // the only pane's shell exits
    assert!(
        !app.should_quit,
        "closing the last pane keeps the client open"
    );
    assert_eq!(app.workspaces.len(), 1);
    assert_ne!(app.layout().focus, id, "the dead pane is replaced");
    assert!(app.panes.contains_key(&app.layout().focus));
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('c', KeyModifiers::NONE));
    assert_eq!(
        app.ws().tabs.len(),
        2,
        "new tab works immediately in the neutral workspace"
    );
    // A stale exit from the old PTY remains harmless after re-entry.
    app.handle_event(AppEvent::PtyExit(id));
}

#[test]
fn closing_an_auto_opened_workspace_keeps_restored_focus_renderable() {
    let _env = crate::persist::test_env("close-auto-opened-workspace");
    let root = std::env::temp_dir().join(format!(
        "luvus-close-auto-opened-workspace-{}",
        std::process::id()
    ));
    let retained = root.join("retained");
    let automatic = root.join("automatic");
    std::fs::create_dir_all(&retained).unwrap();
    std::fs::create_dir_all(&automatic).unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(retained.clone()));
    let selected_id = app.ws().id.clone();
    let snapshot = crate::persist::snapshot(&app);
    drop(app);

    let (tx2, _rx2) = std::sync::mpsc::channel();
    let mut app = App::from_snapshot(snapshot, tx2).expect("workspaces restore");
    assert_eq!(app.ws().id, selected_id);

    let open = |app: &mut App, focus: bool| {
        let (reply, _rx) = mpsc::channel();
        let response = app.handle_api(&ApiRequest {
            id: "1".into(),
            method: "workspace.open".into(),
            params: json!({
                "path": automatic.display().to_string(),
                "focus": focus,
            }),
            reply,
        });
        let response: Value = serde_json::from_str(&response).unwrap();
        assert!(response.get("error").is_none(), "open failed: {response}");
    };

    open(&mut app, false);
    assert_eq!(
        app.ws().id,
        selected_id,
        "automatic creation preserves the restored selection"
    );
    let automatic_pane = app
        .workspaces
        .iter()
        .find(|workspace| crate::platform::same_path(&workspace.cwd, &automatic))
        .map(|workspace| workspace.tabs[workspace.active_tab].layout.focus)
        .expect("automatic workspace exists");

    // A background shell can exit before the next detection tick. Closing it
    // must leave the restored selection valid for the immediate render.
    app.handle_event(AppEvent::PtyExit(automatic_pane));
    assert_eq!(app.ws().id, selected_id);
    assert!(app.panes.contains_key(&app.layout().focus));

    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();

    // The explicitly focused form follows the same close path and must also
    // fall back to a surviving workspace without waiting for repair.
    open(&mut app, true);
    let focused = app.layout().focus;
    app.handle_event(AppEvent::PtyExit(focused));
    assert!(app.active_ws < app.workspaces.len());
    assert!(app.ws().active_tab < app.ws().tabs.len());
    assert!(app.panes.contains_key(&app.layout().focus));
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();

    drop(app);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn workspace_terminal_cwd_follows_the_focused_pane() {
    let _env = crate::persist::test_env("workspace-focused-pane-cwd");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let root = app.layout().focus;
    app.split(Axis::Col);
    let second = app.layout().focus;
    let root_cwd = app.ws().cwd.join("root-pane");
    let second_cwd = app.ws().cwd.join("focused-pane");
    app.rename_workspace(0, "My project").unwrap();
    app.panes.get_mut(&root).unwrap().cwd = root_cwd.clone();
    app.panes.get_mut(&second).unwrap().cwd = second_cwd;

    app.layout_mut().focus = second;
    assert_eq!(
        app.workspace_terminal_cwd(0),
        app.panes.get(&second).map(|pane| pane.cwd.as_path()),
        "the sidebar follows the terminal the user can type in"
    );
    assert_eq!(
        app.workspaces[0].name, "My project",
        "live pane paths never overwrite a custom workspace label"
    );

    app.layout_mut().focus = root;
    assert_eq!(
        app.workspace_terminal_cwd(0),
        Some(root_cwd.as_path()),
        "moving focus changes the displayed terminal path"
    );
}

#[test]
fn ws_menu_pins_and_unpins_and_floats_to_top() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    // A fresh node is unpinned, so the menu offers "Pin".
    assert!(app.ws_menu_items(0).contains(&WsMenuItem::Pin));
    assert!(!app.ws_menu_items(0).contains(&WsMenuItem::Unpin));

    // Pin it via the right-click action.
    app.open_ws_menu(0, 0, 0);
    app.ws_menu_action(WsMenuItem::Pin);
    assert!(app.workspaces[0].pinned, "pinned after Pin");
    // Now the menu offers "Unpin" instead.
    assert!(app.ws_menu_items(0).contains(&WsMenuItem::Unpin));
    // A pinned node sorts to the front of the display order.
    assert_eq!(
        app.workspace_display_order().first().map(|&(i, _)| i),
        Some(0)
    );

    // Unpin restores it.
    app.open_ws_menu(0, 0, 0);
    app.ws_menu_action(WsMenuItem::Unpin);
    assert!(!app.workspaces[0].pinned, "unpinned after Unpin");

    // A linked worktree remains nested under its parent. Pinning the child
    // floats that complete group instead of recording a no-op pin.
    let pane = app.layout().focus;
    let common_dir = PathBuf::from("/tmp/luvus-group/.git");
    app.workspaces.push(Workspace {
        id: crate::ids::public_id("workspace"),
        name: "parent".into(),
        cwd: PathBuf::from("/tmp/luvus-group"),
        branch: None,
        git_ahead_behind: None,
        worktree: Some(crate::git::WorktreeMembership {
            common_dir: common_dir.clone(),
            directory_identity: None,
            linked: false,
        }),
        tabs: vec![Tab::panes(TileLayout::new(pane))],
        active_tab: 0,
        pinned: false,
    });
    app.workspaces.push(Workspace {
        id: crate::ids::public_id("workspace"),
        name: "child".into(),
        cwd: PathBuf::from("/tmp/luvus-group-child"),
        branch: None,
        git_ahead_behind: None,
        worktree: Some(crate::git::WorktreeMembership {
            common_dir,
            directory_identity: None,
            linked: true,
        }),
        tabs: vec![Tab::panes(TileLayout::new(pane))],
        active_tab: 0,
        pinned: false,
    });
    app.set_workspace_pinned(2, true).unwrap();
    assert_eq!(
        app.workspace_display_order(),
        vec![(1, false), (2, true), (0, false)]
    );
}

#[test]
fn sidebar_path_toggles_persist_independently() {
    let _env = crate::persist::test_env("sidebar-path-toggles");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;

    assert!(app.config.layout.workspace_paths);
    assert!(app.config.layout.agent_paths);
    assert!(app.ws_menu_items(0).contains(&WsMenuItem::TogglePath));
    assert!(app
        .agent_menu_items(AgentTarget::Live(pane))
        .contains(&AgentMenuItem::TogglePath));

    app.open_ws_menu(0, 0, 0);
    app.ws_menu_action(WsMenuItem::TogglePath);
    app.flush_config_for_test(&_rx);
    let stored = crate::config::load();
    assert!(!stored.layout.workspace_paths);
    assert!(stored.layout.agent_paths);

    app.open_agent_menu(AgentTarget::Live(pane), 0, 0);
    app.agent_menu_action(AgentMenuItem::TogglePath);
    app.flush_config_for_test(&_rx);
    let stored = crate::config::load();
    assert!(!stored.layout.workspace_paths);
    assert!(!stored.layout.agent_paths);

    drop(app);
    let (tx, _rx) = std::sync::mpsc::channel();
    let restarted = App::new(80, 24, tx).unwrap();
    assert!(!restarted.config.layout.workspace_paths);
    assert!(!restarted.config.layout.agent_paths);
}

#[test]
fn ws_menu_quick_actions_holds_the_copy_rows_and_queues_their_values() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.workspaces[0].branch = Some("feature/demo".into());

    // The top level keeps one compact parent row; the contents moved down.
    let items = app.ws_menu_items(0);
    assert_eq!(
        items.iter().position(|i| *i == WsMenuItem::QuickActions),
        items
            .iter()
            .position(|i| *i == WsMenuItem::TogglePath)
            .map(|i| i + 1),
        "Quick Actions follows the path toggle"
    );
    assert!(
        !items.contains(&WsMenuItem::CopyPath),
        "path row moved down"
    );
    assert!(
        !items.contains(&WsMenuItem::CopyBranch),
        "branch row moved down"
    );
    assert_eq!(
        app.ws_quick_actions(0),
        vec![WsMenuItem::CopyPath, WsMenuItem::CopyBranch],
        "Copy Path then Copy Branch"
    );

    app.open_ws_menu(0, 0, 0);
    app.workspaces[0].cwd = PathBuf::from("/tmp/luvus-copy-path-target");
    app.ws_menu_action(WsMenuItem::CopyPath);
    assert_eq!(
        app.pending_clipboard.as_deref(),
        Some("/tmp/luvus-copy-path-target")
    );

    app.open_ws_menu(0, 0, 0);
    app.ws_menu_action(WsMenuItem::CopyBranch);
    assert_eq!(app.pending_clipboard.as_deref(), Some("feature/demo"));
}

#[test]
fn ws_quick_actions_drop_copy_branch_without_a_branch() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    // A node without a branch drops the row, so the action stays inert.
    app.workspaces[0].branch = None;
    assert_eq!(app.ws_quick_actions(0), vec![WsMenuItem::CopyPath]);
    app.open_ws_menu(0, 0, 0);
    app.ws_menu_action(WsMenuItem::CopyBranch);
    assert_eq!(app.pending_clipboard, None);
}

#[test]
fn ws_quick_actions_submenu_hover_click_and_keyboard() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.workspaces[0].branch = Some("feature/demo".into());
    app.workspaces[0].cwd = PathBuf::from("/tmp/luvus-quick-actions");
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    // Hovering the parent row opens the submenu on the next render.
    app.open_ws_menu(0, 6, 6);
    app.hover = None;
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let parent = app
        .active_frame
        .ws_menu_items
        .iter()
        .find(|(it, _)| *it == WsMenuItem::QuickActions)
        .map(|(_, rect)| *rect)
        .expect("Quick Actions row is present");
    app.hover = Some((parent.x + 1, parent.y));
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(
        app.ws_menu.as_ref().unwrap().quick_open,
        "submenu opened on hover"
    );
    let quick_rects = app.active_frame.ws_menu_quick_rects.clone();
    assert_eq!(
        quick_rects.iter().map(|(it, _)| *it).collect::<Vec<_>>(),
        vec![WsMenuItem::CopyPath, WsMenuItem::CopyBranch],
        "submenu lists both copy rows"
    );

    // Clicking a submenu row runs it and closes the menu.
    let (_, copy_path) = quick_rects
        .iter()
        .find(|(it, _)| *it == WsMenuItem::CopyPath)
        .expect("Copy Path offered");
    app.ws_menu_click(copy_path.x + 1, copy_path.y);
    assert!(app.ws_menu.is_none(), "menu closed after a copy");
    assert_eq!(
        app.pending_clipboard.as_deref(),
        Some("/tmp/luvus-quick-actions")
    );

    // The keyboard reaches the same rows: select the parent with `j`, open
    // it with Enter, then move down and run Copy Branch.
    app.open_ws_menu(0, 6, 6);
    app.pending_clipboard = None;
    app.hover = Some((parent.x, parent.y - 1));
    while app.ws_menu.as_ref().and_then(|menu| menu.selected)
        != Some(
            app.ws_menu_items(0)
                .iter()
                .position(|it| *it == WsMenuItem::QuickActions)
                .unwrap(),
        )
    {
        app.handle_ws_menu_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    }
    app.handle_ws_menu_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(
        app.ws_menu.as_ref().unwrap().quick_open,
        "Enter opened the submenu"
    );
    assert_eq!(
        app.ws_menu.as_ref().unwrap().quick_selected,
        Some(0),
        "the first row is selected"
    );
    app.handle_ws_menu_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    assert_eq!(app.ws_menu.as_ref().unwrap().quick_selected, Some(1));
    app.handle_ws_menu_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.ws_menu.is_none(), "menu closed after a copy");
    assert_eq!(app.pending_clipboard.as_deref(), Some("feature/demo"));

    // Esc closes the submenu first and keeps the menu open.
    app.open_ws_menu(0, 6, 6);
    app.ws_menu.as_mut().unwrap().quick_open = true;
    app.handle_ws_menu_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    let menu = app.ws_menu.as_ref().expect("menu stays open");
    assert!(!menu.quick_open, "Esc closed only the submenu");
    app.handle_ws_menu_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.ws_menu.is_none(), "the second Esc closes the menu");
}

#[test]
fn open_workspace_menu_reuses_snapshotted_repo_capability() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    // A deliberately missing path would fail a fresh `git rev-parse`. The
    // open menu must still use its captured result instead of launching Git
    // again during rendering.
    app.workspaces[0].cwd = std::path::PathBuf::from("luvus-missing-menu-repo");
    app.ws_menu = Some(WsMenu {
        workspace_id: app.workspaces[0].id.clone(),
        is_repo: true,
        anchor: (0, 0),
        selected: None,
        module_actions: Vec::new(),
        quick_open: false,
        quick_selected: None,
    });

    assert!(app.ws_menu_items(0).contains(&WsMenuItem::OpenGit));
    assert!(app.ws_menu_items(0).contains(&WsMenuItem::NewWorktree));
}

#[test]
fn workspace_menu_follows_target_identity_after_an_index_shift() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let target_id = crate::ids::public_id("workspace");
    app.workspaces.push(Workspace {
        id: target_id.clone(),
        name: "target".into(),
        cwd: app.workspaces[0].cwd.clone(),
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![Tab::panes(TileLayout::new(PaneId::alloc()))],
        active_tab: 0,
        pinned: false,
    });

    app.open_ws_menu(1, 0, 0);
    app.close_workspace(0);
    assert_eq!(app.ws_menu_target_index(), Some(0));

    app.ws_menu_action(WsMenuItem::Rename);
    let rename = app
        .ws_rename
        .as_ref()
        .expect("rename targets surviving node");
    assert_eq!(rename.workspace_id, target_id);
}

#[test]
fn workspace_rename_keeps_target_identity_while_modal_is_open() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let target_id = crate::ids::public_id("workspace");
    app.workspaces.push(Workspace {
        id: target_id.clone(),
        name: "target".into(),
        cwd: app.workspaces[0].cwd.clone(),
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![Tab::panes(TileLayout::new(PaneId::alloc()))],
        active_tab: 0,
        pinned: false,
    });

    app.open_ws_rename(1);
    app.close_workspace(0);
    app.ws_rename.as_mut().unwrap().buffer = "renamed".into();
    app.handle_ws_rename_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    assert_eq!(app.workspaces[0].id, target_id);
    assert_eq!(app.workspaces[0].name, "renamed");
}

#[test]
fn workspace_rename_arrows_move_the_caret_instead_of_typing_at_the_end() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.workspaces[0].name = "Recall issue".into();
    app.open_ws_rename(0);
    let press =
        |app: &mut App, code| app.handle_ws_rename_key(KeyEvent::new(code, KeyModifiers::NONE));

    for _ in 0.."issue".len() {
        press(&mut app, KeyCode::Left);
    }
    for c in "bot ".chars() {
        press(&mut app, KeyCode::Char(c));
    }
    press(&mut app, KeyCode::Home);
    press(&mut app, KeyCode::Delete);
    press(&mut app, KeyCode::Char('r'));
    press(&mut app, KeyCode::End);
    press(&mut app, KeyCode::Char('s'));
    let rename = app.ws_rename.as_ref().expect("rename modal stays open");
    assert_eq!(rename.buffer, "recall bot issues");
    assert!(
        app.ws_menu.is_none() && app.sidebar_focus.is_none(),
        "no navigation"
    );

    press(&mut app, KeyCode::Enter);
    assert_eq!(app.workspaces[0].name, "recall bot issues");
}

#[test]
fn deferred_workspace_actions_abort_after_target_closes() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let survivor_id = crate::ids::public_id("workspace");
    app.workspaces.push(Workspace {
        id: survivor_id.clone(),
        name: "survivor".into(),
        cwd: app.workspaces[0].cwd.clone(),
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![Tab::panes(TileLayout::new(PaneId::alloc()))],
        active_tab: 0,
        pinned: false,
    });

    let removed_id = app.workspaces[0].id.clone();
    app.open_ws_rename(0);
    app.worktree_delete = Some(removed_id);
    app.close_workspace(0);

    assert_eq!(app.workspaces.len(), 1);
    assert_eq!(app.workspaces[0].id, survivor_id);
    assert_eq!(app.workspaces[0].name, "survivor");
    assert!(app.ws_rename.is_none());
    assert!(app.worktree_delete.is_none());
}

#[test]
fn workspace_menu_dismisses_when_its_target_was_closed() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_ws_menu(0, 0, 0);
    app.close_workspace(0);

    assert_eq!(app.ws_menu_target_index(), None);
    app.ws_menu_action(WsMenuItem::Rename);
    assert!(app.ws_menu.is_none());
    assert!(app.ws_rename.is_none());
}

#[test]
fn retargeting_workspace_menu_before_repaint_does_not_execute_stale_hitbox() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.workspaces.push(Workspace {
        id: "ws-second".into(),
        name: "second".into(),
        cwd: std::env::temp_dir(),
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![Tab::panes(TileLayout::new(PaneId::alloc()))],
        active_tab: 0,
        pinned: false,
    });
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    // First verify the Quick Actions submenu hitbox does not survive retargeting.
    app.open_ws_menu(0, 6, 6);
    app.ws_menu.as_mut().unwrap().quick_open = true;
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let copy_path_rect = app
        .active_frame
        .ws_menu_quick_rects
        .iter()
        .find_map(|(item, rect)| (*item == WsMenuItem::CopyPath).then_some(*rect))
        .expect("CopyPath submenu hitbox rendered");

    app.open_ws_menu(1, 6, 10);
    assert!(app.active_frame.ws_menu_items.is_empty());
    assert!(app.active_frame.ws_menu_quick_rects.is_empty());
    app.ws_menu_click(copy_path_rect.x, copy_path_rect.y);
    assert!(
        app.pending_clipboard.is_none(),
        "stale Quick Actions hitbox must not copy the new workspace's path"
    );
    assert!(app.ws_menu.is_none());

    // Next verify a main-menu hitbox does not survive retargeting before repaint.
    app.open_ws_menu(0, 6, 6);
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let rename_rect = app
        .active_frame
        .ws_menu_items
        .iter()
        .find_map(|(item, rect)| (*item == WsMenuItem::Rename).then_some(*rect))
        .expect("Rename hitbox rendered");

    app.open_ws_menu(1, 6, 10);
    app.ws_menu_click(rename_rect.x, rename_rect.y);
    assert!(
        app.ws_rename.is_none(),
        "stale Rename hitbox must not open rename on the newly targeted workspace"
    );
    assert!(app.ws_menu.is_none());
}

/// A node that can't be opened must say so. `create_workspace_at` used to
/// swallow a failed shell spawn: it returned normally, `active_ws` still
/// pointed at the previously focused node, and the user was left looking at
/// the *wrong folder* with no error anywhere.
///
/// An unresolvable shell is the failure that actually reaches this branch,
/// and it is the plausible Windows one: `resolve_shell` tries `pwsh.exe`,
/// then `powershell.exe`, then `%COMSPEC%`, and a bad `config.shell` or
/// `LUVUS_SHELL` defeats all three. (A *missing directory*, by contrast,
/// still spawns — the child only fails once it execs — so it is deliberately
/// not what this asserts on.)
#[test]
fn failing_to_open_a_node_is_reported_not_swallowed() {
    let _env = crate::persist::test_env("ws-open-failure");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).expect("spawn pane");
    let before = app.workspaces.len();
    let active_before = app.active_ws;

    app.config.shell = "luvus-not-a-real-shell-4b1c9f".to_string();
    assert!(
        !app.create_workspace_at(std::env::temp_dir()),
        "opening a node whose shell cannot start must report failure"
    );
    assert_eq!(app.workspaces.len(), before, "no half-built node is added");
    assert_eq!(app.active_ws, active_before, "focus must not move");
    // The UHP must not answer with the *previously* active node, which
    // read as success to `luvus` itself and to any scripting agent.
    let (reply, _r) = std::sync::mpsc::channel();
    let resp = app.handle_api(&crate::ipc::api::ApiRequest {
        id: "1".into(),
        method: "workspace.open".into(),
        params: serde_json::json!({ "path": std::env::temp_dir().display().to_string() }),
        reply,
    });
    let res: serde_json::Value = serde_json::from_str(&resp).unwrap();
    assert_eq!(
        res.pointer("/error/code").and_then(|v| v.as_str()),
        Some("spawn_failed"),
        "a failed open is an API error, not a fake success: {res}"
    );

    assert!(
        app.toast
            .as_ref()
            .is_some_and(|(t, _)| t.contains("couldn't open")),
        "the user is told, rather than silently shown the previous folder"
    );
}

/// docs/43 WIN-6: `workspace.open` matched nodes with raw `PathBuf` equality,
/// so a different *spelling* of an open folder added a duplicate node instead
/// of focusing it.
///
/// The spelling used here is the `\\?\` verbatim prefix, because it is the
/// one that discriminates on *every* platform: `Path`'s own `==` already
/// normalizes trailing separators, and case-folding is Windows-only (both
/// are covered directly in `platform`'s tests). Without `same_path` this
/// test sees two nodes.
#[test]
fn opening_an_already_open_node_focuses_it_instead_of_duplicating() {
    let _env = crate::persist::test_env("ws-open-dedupe");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).expect("spawn pane");

    let dir = std::env::temp_dir().join("luvus-dedupe-4b1c9f");
    std::fs::create_dir_all(&dir).expect("temp dir");
    assert!(app.create_workspace_at(dir.clone()), "first open succeeds");
    let count = app.workspaces.len();
    let opened = app.active_ws;

    // The same folder as `canonicalize` would hand it back on Windows.
    let spelled = format!(r"\\?\{}", dir.display());
    let (reply, _r) = std::sync::mpsc::channel();
    let resp = app.handle_api(&crate::ipc::api::ApiRequest {
        id: "1".into(),
        method: "workspace.open".into(),
        params: serde_json::json!({ "path": spelled }),
        reply,
    });
    let res: serde_json::Value = serde_json::from_str(&resp).unwrap();

    assert!(
        res.get("error").is_none(),
        "re-opening an open node is not an error: {res}"
    );
    assert_eq!(
        app.workspaces.len(),
        count,
        "the existing node is focused, not duplicated"
    );
    assert_eq!(app.active_ws, opened, "focus lands on the existing node");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Selecting a workspace without tabs used to make the next frame index an
/// empty tab list and panic. Clicks, cycling and the API now skip it.
#[test]
fn workspace_without_tabs_cannot_be_selected() {
    let _env = crate::persist::test_env("workspace-without-tabs");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    assert!(app.create_workspace_at(std::env::temp_dir()));
    app.workspaces.push(Workspace {
        id: crate::ids::public_id("workspace"),
        name: "empty".into(),
        cwd: std::env::current_dir().unwrap().join("src"),
        branch: None,
        git_ahead_behind: None,
        pinned: false,
        worktree: None,
        tabs: vec![],
        active_tab: 0,
    });
    let empty = app.workspaces.len() - 1;
    app.active_ws = 0;

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let row = app
        .active_frame
        .ws_rects
        .iter()
        .find(|(index, _)| *index == empty)
        .map(|(_, rect)| *rect)
        .expect("the empty workspace row is visible");
    app.sidebar_focus = Some(SidebarListFocus::Workspaces);
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: row.x + 1,
        row: row.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(app.active_ws, 0, "clicking the empty row keeps focus");
    assert_eq!(
        app.sidebar_focus,
        Some(SidebarListFocus::Workspaces),
        "the ignored click leaves keyboard focus in the sidebar"
    );
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();

    app.active_ws = 1;
    app.cycle_workspace(1);
    assert_eq!(app.active_ws, 0, "next workspace skips the empty one");
    app.cycle_workspace(-1);
    assert_eq!(app.active_ws, 1, "previous workspace skips the empty one");

    let id = app.workspaces[empty].id.clone();
    let err = app
        .dispatch("workspace.focus", &serde_json::json!({"workspace_id": id}))
        .unwrap_err();
    assert_eq!(
        err.0, "invalid_request",
        "workspace.focus reports the empty one"
    );
    assert_eq!(app.active_ws, 1, "workspace.focus leaves focus unchanged");

    let cwd = app.workspaces[empty].cwd.clone();
    let err = app
        .dispatch("workspace.open", &serde_json::json!({"path": cwd}))
        .unwrap_err();
    assert_eq!(
        err.0, "invalid_request",
        "workspace.open reports the empty one"
    );
    assert_eq!(app.active_ws, 1, "workspace.open leaves focus unchanged");
    // The automatic attach-open does not focus, so it still succeeds.
    let reply = app
        .dispatch(
            "workspace.open",
            &serde_json::json!({"path": cwd, "focus": false}),
        )
        .unwrap();
    assert_eq!(reply["workspace"], "1");
    assert_eq!(
        app.workspaces.iter().filter(|ws| ws.cwd == cwd).count(),
        1,
        "no duplicate workspace"
    );
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
}

/// The reported bug: a relocated WORKSPACES dock's rows opened files instead
/// of switching workspace. Root cause — the FILES dock's hit geometry
/// (`file_tree_rects`/`files_area`) was the one dock geometry *not* zeroed at
/// the top of a frame, so when the FILES dock isn't drawn its stale row rects
/// linger and, since a left click tests `file_tree_rects` before `ws_rects`,
/// swallow clicks meant for a WORKSPACES row sitting in the same cells.
#[test]
fn stale_files_rects_do_not_swallow_workspace_clicks() {
    let _env = crate::persist::test_env("ws-dock-stale-files");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::layout::Rect;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    // A second workspace so there is another row to switch to.
    app.create_workspace_at(std::env::temp_dir());
    assert!(
        app.workspaces.len() >= 2,
        "two workspaces to switch between"
    );

    // Simulate stale FILES geometry left from a frame where the dock *was*
    // drawn (the FILES dock is not in the default sidebars, so it won't draw
    // now). Cover the whole screen so it would otherwise eat every click.
    app.active_frame.file_tree_rects = vec![(0, Rect::new(0, 0, 120, 40))];
    app.active_frame.files_area = Rect::new(0, 0, 120, 40);

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    // The fix zeroes the FILES geometry because the dock wasn't drawn.
    assert!(
        app.active_frame.file_tree_rects.is_empty(),
        "stale FILES row rects were cleared"
    );
    assert_eq!(
        app.active_frame.files_area,
        Rect::ZERO,
        "stale FILES area was cleared"
    );

    // So clicking a WORKSPACES row now switches to it instead of opening a file.
    assert!(
        !app.active_frame.ws_rects.is_empty(),
        "the WORKSPACES dock drew its rows"
    );
    let (target, rect) = app
        .active_frame
        .ws_rects
        .iter()
        .find(|(i, _)| *i != app.active_ws)
        .map(|(i, r)| (*i, *r))
        .expect("a different workspace row to click");
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x + 1,
        row: rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(
        app.active_ws, target,
        "the workspace-row click switched workspace (did not open a file)"
    );
}

#[test]
fn clicking_workspace_branch_text_focuses_workspace_without_opening_git() {
    let _env = crate::persist::test_env("workspace-branch-display-only");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.workspaces[0].name = "target".into();
    app.workspaces[0].branch = Some("feat/branch".into());
    assert!(app.create_workspace_at(std::env::current_dir().unwrap().join("src")));
    assert_ne!(app.active_ws, 0, "the second workspace starts focused");

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let row = app
        .active_frame
        .ws_rects
        .iter()
        .find(|(index, _)| *index == 0)
        .map(|(_, rect)| *rect)
        .expect("the target workspace row is visible");
    let branch_column = row.x + 6 + crate::ui::display_width("target") as u16;

    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: branch_column,
        row: row.y,
        modifiers: KeyModifiers::NONE,
    }));

    assert_eq!(app.active_ws, 0, "the row focuses the target workspace");
    assert_eq!(app.workspaces[0].tabs.len(), 1, "no Git tab was created");
    assert!(
        !app.workspaces[0].tabs[0].is_git(),
        "the existing terminal tab stays active"
    );
}

#[test]
fn workspace_open_focuses_existing_or_creates_new() {
    // `luvus` attaching from a new folder → `workspace.open` adds it; from a
    // folder that's already a workspace → it just focuses it (no duplicate).
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let initial = app.ws().cwd.clone();
    let n = app.workspaces.len();

    let open = |app: &mut App, path: &std::path::Path| {
        let (reply, _r) = mpsc::channel();
        app.handle_api(&ApiRequest {
            id: "1".into(),
            method: "workspace.open".into(),
            params: json!({ "path": path.display().to_string() }),
            reply,
        });
    };

    // Re-opening the initial folder just focuses it — no new workspace.
    open(&mut app, &initial);
    assert_eq!(app.workspaces.len(), n, "existing folder isn't duplicated");

    // Opening a different folder adds + focuses it.
    let other = std::env::temp_dir();
    open(&mut app, &other);
    assert_eq!(
        app.workspaces.len(),
        n + 1,
        "new folder becomes a workspace"
    );
    assert_eq!(app.ws().cwd, other, "the new workspace is focused");
}

#[test]
fn attach_open_does_not_steal_focus_from_the_active_workspace() {
    // The automatic attach-open (`focus: false`) must add the launch folder if
    // new, but never yank you off the workspace a restored session left you on.
    // This is the "reopen snaps back to the first workspace" bug.
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let first = app.ws().cwd.clone();
    // A second workspace, now the active one (like being on a non-first node).
    let other = std::env::temp_dir();
    let open = |app: &mut App, path: &std::path::Path, focus: bool| {
        let (reply, _r) = mpsc::channel();
        app.handle_api(&ApiRequest {
            id: "1".into(),
            method: "workspace.open".into(),
            params: json!({ "path": path.display().to_string(), "focus": focus }),
            reply,
        });
    };
    open(&mut app, &other, true);
    let active = app.active_ws;
    assert!(active > 0, "on a non-first workspace");

    // Attach-open of the launch (first) folder must NOT switch away from it.
    open(&mut app, &first, false);
    assert_eq!(
        app.active_ws, active,
        "focus:false kept the active workspace on reopen"
    );

    // Adding a previously unknown folder must preserve the same selection.
    // The already-open assertion above used to pass while this case still
    // activated the appended workspace unconditionally.
    let background = std::env::temp_dir().join(format!(
        "luvus-attach-open-background-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&background).unwrap();
    let selected_id = app.ws().id.clone();
    let before = app.workspaces.len();
    app.zoomed = true;
    open(&mut app, &background, false);
    assert_eq!(app.workspaces.len(), before + 1, "new folder is added");
    assert_eq!(
        app.ws().id,
        selected_id,
        "focus:false preserves selection when it creates a workspace"
    );
    assert!(
        app.zoomed,
        "focus:false preserves the selected workspace's zoom state"
    );
    assert!(app
        .workspaces
        .iter()
        .any(|workspace| crate::platform::same_path(&workspace.cwd, &background)));

    // Explicit open keeps the existing focus behavior for the same folder.
    open(&mut app, &background, true);
    assert!(crate::platform::same_path(&app.ws().cwd, &background));

    // An explicit open (focus:true) still focuses the folder.
    open(&mut app, &first, true);
    assert_eq!(app.ws().cwd, first, "explicit open still focuses");
    drop(app);
    let _ = std::fs::remove_dir_all(background);
}

#[test]
fn attach_open_does_not_restore_an_explicitly_closed_workspace() {
    let _env = crate::persist::test_env("closed-launch-workspace");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let launch_cwd = app.ws().cwd.clone();
    let other = std::env::temp_dir().join(format!(
        "luvus-closed-launch-workspace-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&other).unwrap();
    assert!(app.create_workspace_at(other.clone()));

    app.close_workspace(0);
    assert_eq!(app.workspaces.len(), 1);
    assert!(app.automatic_workspace_open_is_suppressed(&launch_cwd));
    assert!(
        app.persist_session_now,
        "an explicit removal is persisted without a debounce race"
    );

    let snapshot = crate::persist::snapshot(&app);
    drop(app);
    let (tx2, _rx2) = std::sync::mpsc::channel();
    let mut restored = App::from_snapshot(snapshot, tx2).expect("remaining workspace restores");

    let open = |app: &mut App, focus: bool| {
        let (reply, _r) = mpsc::channel();
        app.handle_api(&ApiRequest {
            id: "1".into(),
            method: "workspace.open".into(),
            params: json!({
                "path": launch_cwd.display().to_string(),
                "focus": focus,
            }),
            reply,
        });
    };

    open(&mut restored, false);
    assert_eq!(
        restored.workspaces.len(),
        1,
        "automatic attach does not resurrect the removed launch folder"
    );
    assert!(restored
        .workspaces
        .iter()
        .all(|workspace| !crate::platform::same_path(&workspace.cwd, &launch_cwd)));

    open(&mut restored, true);
    assert_eq!(restored.workspaces.len(), 2);
    assert!(crate::platform::same_path(&restored.ws().cwd, &launch_cwd));
    assert!(
        !restored.automatic_workspace_open_is_suppressed(&launch_cwd),
        "an explicit reopen clears the remembered removal"
    );

    drop(restored);
    let _ = std::fs::remove_dir_all(other);
}
