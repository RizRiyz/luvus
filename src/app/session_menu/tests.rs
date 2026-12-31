use super::{
    cached_session_rows, session_rows, NamedSessionAction, NamedSessionMenu, NamedSessionRow,
};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn info(name: &str, running: bool) -> crate::session::SessionInfo {
    let mut info = crate::session::session_info(None);
    info.name = name.to_string();
    info.running = running;
    info
}

#[test]
fn rows_put_current_then_running_then_stopped() {
    let rows = session_rows(
        vec![
            info("z-stopped", false),
            info("b-running", true),
            info("active", true),
            info("a-running", true),
        ],
        "active",
    );
    let names: Vec<_> = rows.iter().map(|row| row.name.as_str()).collect();
    assert_eq!(names, ["active", "a-running", "b-running", "z-stopped"]);
}

#[test]
fn rows_restore_a_missing_current_session() {
    let rows = session_rows(vec![info("default", true)], "other");
    assert_eq!(rows[0].name, "other");
    assert!(rows[0].current);
    assert!(rows[0].running);
}

#[test]
fn loaded_menu_selects_the_current_session_not_new() {
    let _env = crate::persist::test_env("named-session-menu-current");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(100, 30, tx).unwrap();
    app.named_session_generation = 7;
    app.named_session_menu = Some(NamedSessionMenu {
        generation: 7,
        rows: Vec::new(),
        cursor: 0,
        scroll: 0,
        loading: true,
        prompt: None,
        error: None,
        preparing: false,
    });
    app.apply_named_sessions_loaded(7, Ok(vec![info("stopped", false), info("default", true)]));
    let menu = app.named_session_menu.as_ref().unwrap();
    assert_eq!(menu.cursor, 1, "row zero is New; current is row one");
    assert!(menu.rows[0].current);
}

#[test]
fn keyboard_navigation_supports_vim_edges_and_q() {
    let _env = crate::persist::test_env("named-session-menu-navigation");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(100, 30, tx).unwrap();
    app.named_session_menu = Some(NamedSessionMenu {
        generation: 1,
        rows: vec![
            NamedSessionRow {
                name: "default".into(),
                running: true,
                current: true,
            },
            NamedSessionRow {
                name: "review".into(),
                running: false,
                current: false,
            },
        ],
        cursor: 1,
        scroll: 0,
        loading: false,
        prompt: None,
        error: None,
        preparing: false,
    });

    app.named_session_key(key(KeyCode::Char('k')));
    assert_eq!(app.named_session_menu.as_ref().unwrap().cursor, 0);
    app.named_session_key(key(KeyCode::Char('k')));
    assert_eq!(app.named_session_menu.as_ref().unwrap().cursor, 0);
    app.named_session_key(key(KeyCode::End));
    assert_eq!(app.named_session_menu.as_ref().unwrap().cursor, 2);
    app.named_session_key(key(KeyCode::Char('j')));
    assert_eq!(app.named_session_menu.as_ref().unwrap().cursor, 2);
    app.named_session_key(key(KeyCode::Home));
    assert_eq!(app.named_session_menu.as_ref().unwrap().cursor, 0);
    app.named_session_key(key(KeyCode::Char('j')));
    assert_eq!(app.named_session_menu.as_ref().unwrap().cursor, 1);
    app.named_session_key(key(KeyCode::Char('q')));
    assert!(app.named_session_menu.is_none());
}

#[test]
fn q_remains_text_inside_the_new_session_prompt() {
    let _env = crate::persist::test_env("named-session-menu-prompt-q");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(100, 30, tx).unwrap();
    app.named_session_menu = Some(NamedSessionMenu {
        generation: 1,
        rows: Vec::new(),
        cursor: 0,
        scroll: 0,
        loading: false,
        prompt: Some(String::new()),
        error: None,
        preparing: false,
    });

    app.named_session_key(key(KeyCode::Char('q')));

    assert_eq!(
        app.named_session_menu
            .as_ref()
            .and_then(|menu| menu.prompt.as_deref()),
        Some("q")
    );
}

#[test]
fn stale_preparation_cannot_handoff_after_the_prompt_is_cancelled() {
    let _env = crate::persist::test_env("named-session-menu-stale");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(100, 30, tx).unwrap();
    app.named_session_menu = Some(NamedSessionMenu {
        generation: 4,
        rows: Vec::new(),
        cursor: 0,
        scroll: 0,
        loading: false,
        prompt: Some("review".into()),
        error: None,
        preparing: true,
    });
    app.named_session_key(ratatui::crossterm::event::KeyEvent::new(
        ratatui::crossterm::event::KeyCode::Esc,
        ratatui::crossterm::event::KeyModifiers::NONE,
    ));
    app.apply_named_session_prepared(4, "review".into(), Ok(()));
    assert!(app.pending_session_switch.is_none());
    assert!(app.named_session_menu.is_some());
}

#[test]
fn stale_reopened_discovery_cannot_restore_a_running_session_after_stop() {
    let _env = crate::persist::test_env("named-session-stop-reopened-discovery");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(100, 30, tx).unwrap();
    app.server_mode = true;
    app.named_session_cache = vec![NamedSessionRow {
        name: "review".into(),
        running: true,
        current: false,
    }];
    let action_generation = app
        .begin_named_session_action("review", NamedSessionAction::Stop)
        .unwrap();
    app.open_named_session_menu();
    let discovery_generation = app.named_session_generation;

    app.apply_named_session_stopped(action_generation, "review".into(), Ok(()));
    app.apply_named_sessions_loaded(
        discovery_generation,
        Ok(vec![info("default", true), info("review", true)]),
    );

    let menu = app.named_session_menu.as_ref().unwrap();
    assert_eq!(menu.generation, app.named_session_generation);
    assert!(!menu.loading);
    assert!(
        !menu
            .rows
            .iter()
            .find(|row| row.name == "review")
            .unwrap()
            .running
    );
    assert!(
        !app.named_session_cache
            .iter()
            .find(|row| row.name == "review")
            .unwrap()
            .running
    );
}

#[test]
fn stopped_session_becomes_a_stopped_row_without_an_extra_scan() {
    let _env = crate::persist::test_env("named-session-stop-direct-update");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(100, 30, tx).unwrap();
    app.named_session_cache = vec![NamedSessionRow {
        name: "review".into(),
        running: true,
        current: false,
    }];
    app.pending_named_session_actions
        .insert("review".into(), NamedSessionAction::Stop);
    app.named_session_menu = Some(NamedSessionMenu {
        generation: 5,
        rows: vec![NamedSessionRow {
            name: "review".into(),
            running: true,
            current: false,
        }],
        cursor: 1,
        scroll: 0,
        loading: false,
        prompt: None,
        error: None,
        preparing: false,
    });

    app.apply_named_session_stopped(5, "review".into(), Ok(()));

    assert!(!app.named_session_menu.as_ref().unwrap().rows[0].running);
    assert!(!app.named_session_cache[0].running);
    assert!(!app.pending_named_session_actions.contains_key("review"));
    while let Ok(event) = rx.try_recv() {
        assert!(
            !matches!(event, crate::event::AppEvent::NamedSessionsLoaded { .. }),
            "stop completion must not rescan sessions"
        );
    }
}

#[test]
fn failed_stop_remains_visible_in_the_matching_menu() {
    let _env = crate::persist::test_env("named-session-stop-error");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(100, 30, tx).unwrap();
    app.named_session_menu = Some(NamedSessionMenu {
        generation: 3,
        rows: vec![NamedSessionRow {
            name: "review".into(),
            running: true,
            current: false,
        }],
        cursor: 1,
        scroll: 0,
        loading: false,
        prompt: None,
        error: None,
        preparing: false,
    });

    app.apply_named_session_stopped(3, "review".into(), Err("server busy".into()));

    let menu = app.named_session_menu.as_ref().unwrap();
    assert_eq!(menu.rows.len(), 1);
    assert_eq!(menu.error.as_deref(), Some("server busy"));
}

#[test]
fn open_session_menu_creating_flag_blocks_stop_until_ready() {
    let _env = crate::persist::test_env("named-session-menu-preparing-guard");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(100, 30, tx).unwrap();
    app.named_session_menu = Some(NamedSessionMenu {
        generation: 1,
        rows: vec![NamedSessionRow {
            name: "other".into(),
            running: true,
            current: false,
        }],
        cursor: 1,
        scroll: 0,
        loading: false,
        prompt: None,
        error: None,
        preparing: true,
    });
    // Actions are blocked while another session is being prepared.
    let menu = app.named_session_menu.as_ref().unwrap();
    let row = &menu.rows[0];
    assert!(row.running && !row.current);
    assert!(menu.preparing);
    assert!(!(row.running && !row.current && !menu.preparing));
    // Ineligible rows must clear stale menu.
    app.session_menu = Some(crate::app::SessionMenu {
        name: "old".into(),
        anchor: (0, 0),
        actions: vec![crate::app::SessionMenuItem::Stop],
        selected: None,
    });
    app.open_session_menu("current".into(), 0, 0, true, true);
    assert!(
        app.session_menu.is_none(),
        "current row must clear stale Stop menu"
    );
    app.session_menu = Some(crate::app::SessionMenu {
        name: "old".into(),
        anchor: (0, 0),
        actions: vec![crate::app::SessionMenuItem::Stop],
        selected: None,
    });
    app.open_session_menu("stopped".into(), 0, 0, false, false);
    assert_eq!(
        app.session_menu.as_ref().map(|menu| menu.actions.clone()),
        Some(vec![
            crate::app::SessionMenuItem::Start,
            crate::app::SessionMenuItem::Delete,
        ]),
        "a stopped named session offers start and deletion"
    );
    app.open_session_menu("other".into(), 5, 6, true, false);
    assert!(app.session_menu.is_some());
    assert_eq!(app.session_menu.as_ref().unwrap().name, "other");
    assert_eq!(
        app.session_menu.as_ref().unwrap().actions,
        vec![crate::app::SessionMenuItem::Stop]
    );

    app.open_session_menu("default".into(), 0, 0, false, false);
    assert_eq!(
        app.session_menu.as_ref().unwrap().actions,
        vec![crate::app::SessionMenuItem::Start],
        "the stopped default session can start but cannot be deleted"
    );
}

#[test]
fn action_key_opens_a_keyboard_session_menu() {
    let _env = crate::persist::test_env("named-session-keyboard-actions");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(100, 30, tx).unwrap();
    app.named_session_menu = Some(NamedSessionMenu {
        generation: 1,
        rows: vec![NamedSessionRow {
            name: "review".into(),
            running: false,
            current: false,
        }],
        cursor: 1,
        scroll: 0,
        loading: false,
        prompt: None,
        error: None,
        preparing: false,
    });
    app.active_frame
        .named_session_row_rects
        .push((1, ratatui::layout::Rect::new(4, 7, 30, 1)));

    app.named_session_key(key(KeyCode::Char('a')));

    let menu = app.session_menu.as_ref().unwrap();
    assert_eq!(menu.anchor, (6, 7));
    assert_eq!(menu.selected, Some(0));
    assert_eq!(
        menu.actions,
        vec![
            crate::app::SessionMenuItem::Start,
            crate::app::SessionMenuItem::Delete,
        ]
    );

    app.handle_session_menu_key(key(KeyCode::Char('j')));
    assert_eq!(app.session_menu.as_ref().unwrap().selected, Some(1));
    app.handle_session_menu_key(key(KeyCode::Char('k')));
    assert_eq!(app.session_menu.as_ref().unwrap().selected, Some(0));
    app.handle_session_menu_key(key(KeyCode::Char('j')));
    app.handle_session_menu_key(key(KeyCode::Enter));
    assert!(app.session_menu.is_none());
    assert_eq!(app.session_delete_confirm.as_deref(), Some("review"));
}

#[test]
fn stopped_session_delete_action_opens_confirmation() {
    let _env = crate::persist::test_env("named-session-delete-confirm");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(100, 30, tx).unwrap();
    app.open_session_menu("review".into(), 4, 5, false, false);

    app.session_menu_action(crate::app::SessionMenuItem::Delete);

    assert_eq!(app.session_delete_confirm.as_deref(), Some("review"));
    assert!(app.session_menu.is_none());
    app.session_delete_key(key(KeyCode::Esc));
    assert!(app.session_delete_confirm.is_none());
}

#[test]
fn cached_rows_are_available_before_discovery_finishes() {
    let rows = cached_session_rows(
        &[NamedSessionRow {
            name: "review".into(),
            running: false,
            current: false,
        }],
        "default",
    );
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].name, "default");
    assert!(rows[0].current);
    assert_eq!(rows[1].name, "review");
}

#[test]
fn stale_reopened_discovery_cannot_restore_a_deleted_session() {
    let _env = crate::persist::test_env("named-session-delete-reopened-discovery");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(100, 30, tx).unwrap();
    app.server_mode = true;
    app.named_session_cache = vec![NamedSessionRow {
        name: "review".into(),
        running: false,
        current: false,
    }];
    let action_generation = app
        .begin_named_session_action("review", NamedSessionAction::Delete)
        .unwrap();
    app.open_named_session_menu();
    let discovery_generation = app.named_session_generation;

    app.apply_named_session_deleted(action_generation, "review".into(), Ok(()));
    app.apply_named_sessions_loaded(
        discovery_generation,
        Ok(vec![info("default", true), info("review", false)]),
    );

    let menu = app.named_session_menu.as_ref().unwrap();
    assert_eq!(menu.generation, app.named_session_generation);
    assert!(!menu.loading);
    assert!(menu.rows.iter().all(|row| row.name != "review"));
    assert!(app
        .named_session_cache
        .iter()
        .all(|row| row.name != "review"));
    assert!(!app.pending_named_session_actions.contains_key("review"));
}

#[test]
fn failed_delete_clears_pending_and_keeps_the_row() {
    let _env = crate::persist::test_env("named-session-delete-error");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(100, 30, tx).unwrap();
    let row = NamedSessionRow {
        name: "review".into(),
        running: false,
        current: false,
    };
    app.named_session_cache = vec![row.clone()];
    app.named_session_menu = Some(NamedSessionMenu {
        generation: 4,
        rows: vec![row],
        cursor: 1,
        scroll: 0,
        loading: false,
        prompt: None,
        error: None,
        preparing: false,
    });
    app.pending_named_session_actions
        .insert("review".into(), NamedSessionAction::Delete);

    app.apply_named_session_deleted(4, "review".into(), Err("still running".into()));

    assert_eq!(app.named_session_cache.len(), 1);
    assert_eq!(app.named_session_menu.as_ref().unwrap().rows.len(), 1);
    assert_eq!(
        app.named_session_menu.as_ref().unwrap().error.as_deref(),
        Some("still running")
    );
    assert!(!app.pending_named_session_actions.contains_key("review"));
}

#[test]
fn retargeting_session_menu_before_repaint_does_not_execute_stale_hitbox() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let _env = crate::persist::test_env("named-session-menu-retarget-stale-click");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(100, 30, tx).unwrap();
    app.named_session_menu = Some(NamedSessionMenu {
        generation: 1,
        rows: vec![
            NamedSessionRow {
                name: "alpha".into(),
                running: false,
                current: false,
            },
            NamedSessionRow {
                name: "beta".into(),
                running: false,
                current: false,
            },
        ],
        cursor: 1,
        scroll: 0,
        loading: false,
        prompt: None,
        error: None,
        preparing: false,
    });

    app.open_session_menu_for_row(1, 10, 6);
    let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let delete_rect = app
        .active_frame
        .session_menu_items
        .iter()
        .find_map(|(item, rect)| (*item == crate::app::SessionMenuItem::Delete).then_some(*rect))
        .expect("alpha Delete hitbox rendered");

    // Retarget to "beta" without repainting, then replay a click at alpha's old Delete rect.
    app.open_session_menu_for_row(2, 10, 8);
    assert_eq!(
        app.session_menu.as_ref().map(|menu| menu.name.as_str()),
        Some("beta")
    );
    assert!(app.active_frame.session_menu_items.is_empty());

    app.session_menu_click(delete_rect.x, delete_rect.y);
    assert!(
        app.session_delete_confirm.is_none(),
        "stale hitbox must not trigger Delete on the newly targeted session"
    );
    assert!(app.pending_named_session_actions.is_empty());
    assert!(app.session_menu.is_none());
}
