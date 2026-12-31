use super::*;

fn phase_event(code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) -> AppEvent {
    AppEvent::Key(KeyEvent::new_with_kind(code, modifiers, kind))
}

#[test]
fn unregistered_receivers_repeat_text_but_enter_and_esc_never_replay() {
    let _env = crate::persist::test_env("fail-open-new-receivers");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_input_sender_for_test(input_tx);

    // Commander typing and deletion repeat without per-handler opt-in.
    app.open_commander();
    let draft = |app: &crate::app::App| app.commander.as_ref().unwrap().draft.clone();
    let start = draft(&app);
    app.handle_event(phase_event(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
        KeyEventKind::Press,
    ));
    app.handle_event(phase_event(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    app.handle_event(phase_event(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
        KeyEventKind::Release,
    ));
    assert_eq!(draft(&app), format!("{start}xx"));

    // A held Enter prepares or broadcasts once. A split slash action is a
    // visible side effect that must not run again while Enter is held.
    let before = app.panes.len();
    if let Some(commander) = app.commander.as_mut() {
        commander.draft = format!("/split @p{} right", pane.0);
        commander.cursor = commander.draft.len();
    }
    app.handle_event(phase_event(
        KeyCode::Enter,
        KeyModifiers::NONE,
        KeyEventKind::Press,
    ));
    let after_press = app.panes.len();
    assert_eq!(after_press, before + 1, "Enter runs the slash action");
    app.handle_event(phase_event(
        KeyCode::Enter,
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    assert_eq!(
        app.panes.len(),
        after_press,
        "a held Enter never repeats it"
    );
    app.handle_event(phase_event(
        KeyCode::Enter,
        KeyModifiers::NONE,
        KeyEventKind::Release,
    ));
    assert!(
        input_rx.try_recv().is_err(),
        "Commander phases never become pane input"
    );
}

#[test]
fn files_filter_typing_repeats() {
    let _env = crate::persist::test_env("fail-open-files-filter");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.files_focused = true;
    app.files_mode = crate::diff::FilesMode::Files;
    app.handle_event(phase_event(
        KeyCode::Char('\\'),
        KeyModifiers::NONE,
        KeyEventKind::Press,
    ));
    app.handle_event(phase_event(
        KeyCode::Char('\\'),
        KeyModifiers::NONE,
        KeyEventKind::Release,
    ));
    assert!(
        app.file_tree.filter.is_some(),
        "backslash opens the FILES filter"
    );
    let pane = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_input_sender_for_test(input_tx);
    app.file_tree.filter.as_mut().unwrap().editing = false;
    assert!(app.handle_event(crate::event::AppEvent::Paste("secret".into())));
    assert!(
        input_rx.try_recv().is_err(),
        "committed FILES focus consumes paste"
    );
    app.file_tree.filter = Some(crate::files::filter::FileFilter::start(
        app.file_tree.root().to_path_buf(),
        std::sync::mpsc::channel().0,
        (0, 0),
    ));
    app.handle_event(phase_event(
        KeyCode::Char('r'),
        KeyModifiers::NONE,
        KeyEventKind::Press,
    ));
    app.handle_event(phase_event(
        KeyCode::Char('r'),
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    assert_eq!(
        app.file_tree
            .filter
            .as_ref()
            .map(|filter| filter.query.as_str()),
        Some("rr")
    );
}

#[test]
fn direct_shortcuts_run_once_while_held() {
    let _env = crate::persist::test_env("direct-shortcut-repeat");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.new_tab();
    app.new_tab();
    app.workspaces[app.active_ws].active_tab = 0;
    app.config.direct_keybindings.insert(
        crate::app::keys::Cmd::NextTab.id().into(),
        "alt+right".into(),
    );
    app.direct_keymap = crate::app::keys::build_direct_keymap(&app.config.direct_keybindings);

    app.handle_event(phase_event(
        KeyCode::Right,
        KeyModifiers::ALT,
        KeyEventKind::Press,
    ));
    assert_eq!(app.ws().active_tab, 1);
    app.handle_event(phase_event(
        KeyCode::Right,
        KeyModifiers::ALT,
        KeyEventKind::Repeat,
    ));
    app.handle_event(phase_event(
        KeyCode::Right,
        KeyModifiers::ALT,
        KeyEventKind::Repeat,
    ));
    assert_eq!(app.ws().active_tab, 1, "a held direct shortcut runs once");
}

#[test]
fn keys_leaving_scroll_mode_or_prefix_stay_pane_owned() {
    let _env = crate::persist::test_env("mode-exit-key-ownership");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    let target = app.panes.get_mut(&pane).unwrap();
    target.replace_input_sender_for_test(input_tx);
    let transcript = (0..80)
        .map(|line| format!("line-{line}\r\n"))
        .collect::<String>();
    let mut engine = target.engine.lock().expect("engine");
    engine.advance(transcript.as_bytes());
    engine.advance(b"\x1b[=2u");
    drop(engine);
    let bytes = |rx: &std::sync::mpsc::Receiver<crate::terminal::pty::InputAction>| {
        let crate::terminal::pty::InputAction::Bytes(bytes) = rx.try_recv().unwrap() else {
            panic!("key phases must use ordinary PTY bytes");
        };
        bytes
    };

    // A key that leaves scroll mode is forwarded, and its Release pairs.
    assert!(app.enter_scroll_mode(3));
    app.handle_event(phase_event(
        KeyCode::Left,
        KeyModifiers::NONE,
        KeyEventKind::Press,
    ));
    assert!(
        app.scroll_pane.is_none(),
        "an ordinary key leaves scroll mode"
    );
    assert_eq!(bytes(&input_rx), b"\x1b[D");
    app.handle_event(phase_event(
        KeyCode::Left,
        KeyModifiers::NONE,
        KeyEventKind::Release,
    ));
    assert_eq!(bytes(&input_rx), b"\x1b[1;1:3D");
    assert!(app.forwarded_key_presses.is_empty());

    // The double-prefix pass-through owns its key the same way.
    let prefix = |kind| phase_event(KeyCode::Char(' '), KeyModifiers::CONTROL, kind);
    app.handle_event(prefix(KeyEventKind::Press));
    app.handle_event(prefix(KeyEventKind::Release));
    app.handle_event(prefix(KeyEventKind::Press));
    assert_eq!(bytes(&input_rx), b"\0");
    assert_eq!(
        app.forwarded_key_presses.len(),
        1,
        "the pane owns the prefix"
    );
    app.handle_event(prefix(KeyEventKind::Release));
    assert!(app.forwarded_key_presses.is_empty(), "its Release pairs");
}

#[test]
fn a_key_that_dismisses_the_bar_overflow_never_repeats_into_the_view() {
    let _env = crate::persist::test_env("bar-overflow-repeat");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.open_git_tab(0);
    assert!(app.active_is_git(), "fixture opens the Git dashboard");
    app.bar.overflow = Some(crate::bar::OverflowPopup {
        region: crate::bar::BarRegion::BottomRight,
        keys: vec![crate::bar::CORE_RUNTIME.to_string()],
        rect: Rect::new(60, 20, 10, 3),
    });

    app.handle_event(phase_event(
        KeyCode::Char('q'),
        KeyModifiers::NONE,
        KeyEventKind::Press,
    ));
    assert!(app.bar.overflow.is_none(), "q dismisses the overflow");
    assert!(
        app.active_is_git(),
        "the dismissing Press does not reach Git"
    );
    app.handle_event(phase_event(
        KeyCode::Char('q'),
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    assert!(app.active_is_git(), "its held Repeat does not close Git");
}

#[test]
fn modified_enter_repeats_only_where_it_inserts_a_newline() {
    let pane = PaneId::alloc();
    let press = |modifiers| KeyEvent::new(KeyCode::Enter, modifiers);
    for context in [
        UiRepeatContext::Commander,
        UiRepeatContext::DiffNoteDraft(pane),
        UiRepeatContext::OrchForm(OrchFormField::Prompt),
    ] {
        assert!(!replay_is_ui_action(press(KeyModifiers::SHIFT), context));
        assert!(!replay_is_ui_action(press(KeyModifiers::ALT), context));
        assert!(replay_is_ui_action(press(KeyModifiers::NONE), context));
    }
    // Lists, dashboards, and single-line fields route a modified Enter to
    // their activation branch (Git checks out a branch), so it never repeats.
    for context in [
        UiRepeatContext::Git(pane),
        UiRepeatContext::DiffText(pane),
        UiRepeatContext::OrchForm(OrchFormField::Title),
        UiRepeatContext::Sidebar(SidebarListFocus::Workspaces),
    ] {
        assert!(replay_is_ui_action(press(KeyModifiers::SHIFT), context));
        assert!(replay_is_ui_action(press(KeyModifiers::ALT), context));
    }
    assert!(replay_is_ui_action(
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        UiRepeatContext::Commander
    ));
    assert!(!replay_is_ui_action(
        KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
        UiRepeatContext::Git(pane)
    ));
}

#[test]
fn replayed_ui_repeats_never_become_pane_input() {
    let _env = crate::persist::test_env("ui-repeat-no-pane-leak");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    let target = app.panes.get_mut(&pane).unwrap();
    target.replace_input_sender_for_test(input_tx);
    let transcript = (0..80)
        .map(|line| format!("line-{line}\r\n"))
        .collect::<String>();
    target
        .engine
        .lock()
        .expect("engine")
        .advance(transcript.as_bytes());

    // A plain PageUp scrolls host scrollback: Luvus consumes the Press.
    app.handle_event(phase_event(
        KeyCode::PageUp,
        KeyModifiers::NONE,
        KeyEventKind::Press,
    ));
    assert!(
        input_rx.try_recv().is_err(),
        "host scrolling sends no bytes"
    );
    // The pane then enables application cursor mode, so the same key would
    // now be ordinary pane input. The held Repeat still belongs to Luvus.
    app.panes[&pane]
        .engine
        .lock()
        .expect("engine")
        .advance(b"\x1b[?1h");
    app.handle_event(phase_event(
        KeyCode::PageUp,
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    assert!(
        input_rx.try_recv().is_err(),
        "a UI-consumed Press never turns its Repeat into pane input"
    );
    app.handle_event(phase_event(
        KeyCode::PageUp,
        KeyModifiers::NONE,
        KeyEventKind::Release,
    ));
    assert!(input_rx.try_recv().is_err(), "nor its Release");
}

#[test]
fn api_focus_change_invalidates_scroll_and_copy_repeat_receivers() {
    let _env = crate::persist::test_env("mode-repeat-api-focus-change");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let old_pane = app.layout().focus;
    app.run_cmd(crate::app::keys::Cmd::SplitRight);
    let new_pane = app.layout().focus;
    let (new_tx, new_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&new_pane)
        .unwrap()
        .replace_input_sender_for_test(new_tx);
    let key = |code, kind| AppEvent::Key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind));

    app.layout_mut().focus = old_pane;
    assert!(app.enter_scroll_mode(1));
    assert!(app.handle_event(key(KeyCode::Up, KeyEventKind::Press)));
    app.layout_mut().focus = new_pane;
    assert!(!app.handle_event(key(KeyCode::Up, KeyEventKind::Repeat)));
    assert!(
        new_rx.try_recv().is_err(),
        "scroll Repeat cannot leak to new focus"
    );

    app.layout_mut().focus = old_pane;
    app.scroll_pane = None;
    assert!(app.begin_copy_mode());
    assert!(app.handle_event(key(KeyCode::Down, KeyEventKind::Press)));
    app.layout_mut().focus = new_pane;
    assert!(!app.handle_event(key(KeyCode::Down, KeyEventKind::Repeat)));
    assert!(
        new_rx.try_recv().is_err(),
        "copy Repeat cannot leak to new focus"
    );
}

#[test]
fn app_never_leaks_text_or_luvus_shortcut_releases_to_the_pane() {
    let _env = crate::persist::test_env("kitty-event-shortcut-release");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    let target = app.panes.get_mut(&pane).unwrap();
    target.replace_input_sender_for_test(input_tx);
    target.engine.lock().expect("engine").advance(b"\x1b[=2u");

    for kind in [KeyEventKind::Press, KeyEventKind::Release] {
        app.handle_event(AppEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Char(' '),
            KeyModifiers::CONTROL,
            kind,
        )));
    }
    assert!(input_rx.try_recv().is_err(), "prefix phases stay UI-owned");
    app.mode = Mode::Normal;

    for kind in [KeyEventKind::Press, KeyEventKind::Release] {
        app.handle_event(AppEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Char('a'),
            KeyModifiers::NONE,
            kind,
        )));
    }
    let crate::terminal::pty::InputAction::Bytes(bytes) = input_rx.try_recv().unwrap() else {
        panic!("text press must use ordinary PTY bytes");
    };
    assert_eq!(bytes, b"a");
    assert!(
        input_rx.try_recv().is_err(),
        "text release is not reportable"
    );
}

#[test]
fn app_routes_function_key_phases_only_after_a_forwarded_press() {
    let _env = crate::persist::test_env("kitty-event-routing");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    let target = app.panes.get_mut(&pane).unwrap();
    target.replace_input_sender_for_test(input_tx);
    target.engine.lock().expect("engine").advance(b"\x1b[=2u");

    for kind in [
        KeyEventKind::Press,
        KeyEventKind::Repeat,
        KeyEventKind::Release,
    ] {
        app.handle_event(AppEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Up,
            KeyModifiers::NONE,
            kind,
        )));
    }
    let mut bytes = Vec::new();
    for _ in 0..3 {
        let crate::terminal::pty::InputAction::Bytes(part) = input_rx.try_recv().unwrap() else {
            panic!("key phases must use ordinary PTY byte batches");
        };
        bytes.extend(part);
    }
    assert_eq!(bytes, b"\x1b[A\x1b[1;1:2A\x1b[1;1:3A");

    app.handle_event(AppEvent::Key(KeyEvent::new_with_kind(
        KeyCode::Down,
        KeyModifiers::NONE,
        KeyEventKind::Release,
    )));
    assert!(
        input_rx.try_recv().is_err(),
        "orphan release must be dropped"
    );
}

#[test]
fn app_swallows_repeats_while_an_overlay_owns_input_but_pairs_release() {
    let _env = crate::persist::test_env("kitty-event-overlay-repeat");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    let target = app.panes.get_mut(&pane).unwrap();
    target.replace_input_sender_for_test(input_tx);
    target.engine.lock().expect("engine").advance(b"\x1b[=2u");

    app.handle_event(AppEvent::Key(KeyEvent::new_with_kind(
        KeyCode::Up,
        KeyModifiers::NONE,
        KeyEventKind::Press,
    )));
    let crate::terminal::pty::InputAction::Bytes(press) = input_rx.try_recv().unwrap() else {
        panic!("press must use ordinary PTY bytes");
    };
    assert_eq!(press, b"\x1b[A");

    app.help_open = true;
    app.handle_event(AppEvent::Key(KeyEvent::new_with_kind(
        KeyCode::Up,
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    )));
    assert!(input_rx.try_recv().is_err(), "overlay owns held repeats");
    assert!(app.help_open, "repeat must not activate the overlay");

    app.handle_event(AppEvent::Key(KeyEvent::new_with_kind(
        KeyCode::Up,
        KeyModifiers::NONE,
        KeyEventKind::Release,
    )));
    let crate::terminal::pty::InputAction::Bytes(release) = input_rx.try_recv().unwrap() else {
        panic!("paired release must use ordinary PTY bytes");
    };
    assert_eq!(release, b"\x1b[1;1:3A");
    assert!(app.help_open, "release must not activate the overlay");

    app.mode = Mode::Normal;
    app.handle_event(AppEvent::Key(KeyEvent::new_with_kind(
        KeyCode::Char(' '),
        KeyModifiers::CONTROL,
        KeyEventKind::Repeat,
    )));
    assert_eq!(app.mode, Mode::Normal, "orphan repeat is never a shortcut");
}

#[test]
fn concurrent_clients_keep_independent_key_release_ownership() {
    let _env = crate::persist::test_env("kitty-event-client-ownership");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    let target = app.panes.get_mut(&pane).unwrap();
    target.replace_input_sender_for_test(input_tx);
    target.engine.lock().expect("engine").advance(b"\x1b[=2u");

    let key = |kind| KeyEvent::new_with_kind(KeyCode::Up, KeyModifiers::NONE, kind);
    app.handle_client_event(1, AppEvent::Key(key(KeyEventKind::Press)));
    app.handle_client_event(2, AppEvent::Key(key(KeyEventKind::Press)));
    app.handle_client_event(1, AppEvent::Key(key(KeyEventKind::Release)));
    app.handle_client_event(2, AppEvent::Key(key(KeyEventKind::Release)));

    let mut bytes = Vec::new();
    for _ in 0..4 {
        let crate::terminal::pty::InputAction::Bytes(part) = input_rx.try_recv().unwrap() else {
            panic!("key phases must use ordinary PTY byte batches");
        };
        bytes.extend(part);
    }
    assert_eq!(bytes, b"\x1b[A\x1b[A\x1b[1;1:3A\x1b[1;1:3A");

    app.handle_client_event(1, AppEvent::Key(key(KeyEventKind::Press)));
    app.handle_client_event(2, AppEvent::Key(key(KeyEventKind::Press)));
    app.release_client_key_presses(1);
    app.handle_client_event(1, AppEvent::Key(key(KeyEventKind::Release)));
    app.handle_client_event(2, AppEvent::Key(key(KeyEventKind::Release)));
    let mut tail = Vec::new();
    for _ in 0..4 {
        let crate::terminal::pty::InputAction::Bytes(part) = input_rx.try_recv().unwrap() else {
            panic!("remaining phases must use ordinary PTY byte batches");
        };
        tail.extend(part);
    }
    assert_eq!(tail, b"\x1b[A\x1b[A\x1b[1;1:3A\x1b[1;1:3A");
    assert!(input_rx.try_recv().is_err());
}

#[test]
fn double_prefix_forwards_without_snapping_scrollback_to_bottom() {
    let _env = crate::persist::test_env("double-prefix-preserves-scrollback");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    let target = app.panes.get_mut(&pane).unwrap();
    target.replace_input_sender_for_test(input_tx);
    let transcript = (0..80)
        .map(|line| format!("line-{line}\r\n"))
        .collect::<String>();
    target
        .engine
        .lock()
        .expect("engine")
        .advance(transcript.as_bytes());
    target.scroll(10);
    let offset = target.scroll_state().0;
    assert!(offset > 0, "fixture must start above the live bottom");

    let prefix = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL);
    app.handle_event(AppEvent::Key(prefix));
    app.handle_event(AppEvent::Key(prefix));

    let crate::terminal::pty::InputAction::Bytes(bytes) = input_rx.try_recv().unwrap() else {
        panic!("double prefix must use ordinary PTY bytes");
    };
    assert_eq!(bytes, b"\0");
    assert_eq!(app.panes[&pane].scroll_state().0, offset);
}

#[test]
fn flags_without_crossterm_payloads_do_not_change_encoding() {
    let key = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
    let baseline = encode_key_with_modes(&key, b"\x1b\r", false, KeyboardProtocol::Legacy);
    for flag in [
        KittyKeyboardFlags::REPORT_ALTERNATE_KEYS,
        KittyKeyboardFlags::REPORT_ASSOCIATED_TEXT,
    ] {
        assert_eq!(
            encode_key_with_modes(
                &key,
                b"\x1b\r",
                false,
                KeyboardProtocol::Kitty { flags: flag },
            ),
            baseline
        );
    }
}

#[test]
fn legacy_pane_repeats_stay_owned_and_release_only_clears_the_route() {
    let _env = crate::persist::test_env("legacy-pane-repeat-ownership");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_input_sender_for_test(input_tx);

    let key = |kind| {
        AppEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Char('a'),
            KeyModifiers::NONE,
            kind,
        ))
    };
    app.handle_event(key(KeyEventKind::Press));
    app.handle_event(key(KeyEventKind::Repeat));
    app.handle_event(key(KeyEventKind::Release));

    for expected in [b"a".as_slice(), b"a".as_slice()] {
        let crate::terminal::pty::InputAction::Bytes(bytes) = input_rx.try_recv().unwrap() else {
            panic!("legacy press and repeat must use ordinary PTY bytes");
        };
        assert_eq!(bytes, expected);
    }
    assert!(
        input_rx.try_recv().is_err(),
        "legacy release emits no bytes"
    );
    assert!(app.forwarded_key_presses.is_empty());

    app.handle_client_event(7, key(KeyEventKind::Press));
    let crate::terminal::pty::InputAction::Bytes(bytes) = input_rx.try_recv().unwrap() else {
        panic!("legacy client press must use ordinary PTY bytes");
    };
    assert_eq!(bytes, b"a");
    app.release_client_key_presses(7);
    assert!(
        input_rx.try_recv().is_err(),
        "legacy client teardown emits no release bytes"
    );
    assert!(app.forwarded_key_presses.is_empty());
}

#[test]
fn modifier_changes_before_release_keep_the_semantic_key_owned() {
    let _env = crate::persist::test_env("modifier-release-ownership");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    let target = app.panes.get_mut(&pane).unwrap();
    target.replace_input_sender_for_test(input_tx);
    target.engine.lock().expect("engine").advance(b"\x1b[=2u");

    app.handle_client_event(
        7,
        AppEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Up,
            KeyModifiers::CONTROL,
            KeyEventKind::Press,
        )),
    );
    app.handle_client_event(
        7,
        AppEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Up,
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        )),
    );
    app.handle_client_event(
        7,
        AppEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Up,
            KeyModifiers::NONE,
            KeyEventKind::Release,
        )),
    );

    let mut bytes = Vec::new();
    for _ in 0..3 {
        let crate::terminal::pty::InputAction::Bytes(part) = input_rx.try_recv().unwrap() else {
            panic!("press, repeat, and release must use ordinary PTY byte batches");
        };
        bytes.extend(part);
    }
    assert_eq!(bytes, b"\x1b[1;5A\x1b[1;1:2A\x1b[1;1:3A");
    assert!(app.forwarded_key_presses.is_empty());
}

#[test]
fn ctrl_enter_repeat_and_release_stay_with_the_original_pane() {
    let _env = crate::persist::test_env("ctrl-enter-routing");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let original = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    let pane = app.panes.get_mut(&original).unwrap();
    pane.replace_input_sender_for_test(input_tx);
    pane.engine.lock().expect("engine").advance(b"\x1b[=3u");

    let key = |kind| {
        AppEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Enter,
            KeyModifiers::CONTROL,
            kind,
        ))
    };
    app.handle_client_event(7, key(KeyEventKind::Press));
    app.run_cmd(crate::app::keys::Cmd::SplitRight);
    let other = app.layout().focus;
    assert_ne!(other, original);
    let (other_tx, other_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&other)
        .unwrap()
        .replace_input_sender_for_test(other_tx);

    app.handle_client_event(7, key(KeyEventKind::Repeat));
    app.handle_client_event(7, key(KeyEventKind::Release));
    for expected in [
        b"\x1b[13;5u".as_slice(),
        b"\x1b[13;5:2u".as_slice(),
        b"\x1b[13;5:3u".as_slice(),
    ] {
        let crate::terminal::pty::InputAction::Bytes(bytes) = input_rx.try_recv().unwrap() else {
            panic!("Ctrl+Enter phases must use ordinary PTY bytes");
        };
        assert_eq!(bytes, expected);
    }
    assert!(input_rx.try_recv().is_err());
    assert!(other_rx.try_recv().is_err());
    assert!(app.forwarded_key_presses.is_empty());
}

#[test]
fn replacing_stale_ownership_releases_the_old_pane_before_the_new_press() {
    let _env = crate::persist::test_env("kitty-stale-ownership-replacement");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let old_pane = app.layout().focus;
    let (old_tx, old_rx) = std::sync::mpsc::channel();
    let old = app.panes.get_mut(&old_pane).unwrap();
    old.replace_input_sender_for_test(old_tx);
    old.engine.lock().expect("engine").advance(b"\x1b[=2u");

    app.run_cmd(crate::app::keys::Cmd::SplitRight);
    let new_pane = app.layout().focus;
    let (new_tx, new_rx) = std::sync::mpsc::channel();
    let new = app.panes.get_mut(&new_pane).unwrap();
    new.replace_input_sender_for_test(new_tx);
    new.engine.lock().expect("engine").advance(b"\x1b[=2u");

    let press = || {
        AppEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Up,
            KeyModifiers::NONE,
            KeyEventKind::Press,
        ))
    };
    app.layout_mut().focus = old_pane;
    app.handle_client_event(7, press());
    app.layout_mut().focus = new_pane;
    app.handle_client_event(7, press());

    let crate::terminal::pty::InputAction::Bytes(old_press) = old_rx.try_recv().unwrap() else {
        panic!("old press must use ordinary PTY bytes");
    };
    let crate::terminal::pty::InputAction::Bytes(old_release) = old_rx.try_recv().unwrap() else {
        panic!("stale route must receive a synthetic release");
    };
    let crate::terminal::pty::InputAction::Bytes(new_press) = new_rx.try_recv().unwrap() else {
        panic!("replacement press must reach the newly focused pane");
    };
    assert_eq!(old_press, b"\x1b[A");
    assert_eq!(old_release, b"\x1b[1;1:3A");
    assert_eq!(new_press, b"\x1b[A");
    assert_eq!(app.forwarded_key_presses.len(), 1);
    assert_eq!(
        app.forwarded_key_presses.values().next().unwrap().pane,
        new_pane
    );
}

#[test]
fn report_all_and_event_types_encode_csi_u_phases() {
    let protocol = KeyboardProtocol::Kitty {
        flags: KittyKeyboardFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
            | KittyKeyboardFlags::REPORT_EVENT_TYPES,
    };
    let encode = |code, modifiers, kind| {
        encode_key_with_modes(
            &KeyEvent::new_with_kind(code, modifiers, kind),
            b"\x1b\r",
            false,
            protocol,
        )
    };

    assert_eq!(
        encode(KeyCode::BackTab, KeyModifiers::NONE, KeyEventKind::Press),
        Some(b"\x1b[9;2u".to_vec())
    );
    assert_eq!(
        encode(KeyCode::BackTab, KeyModifiers::NONE, KeyEventKind::Repeat),
        Some(b"\x1b[9;2:2u".to_vec())
    );
    assert_eq!(
        encode(KeyCode::BackTab, KeyModifiers::NONE, KeyEventKind::Release),
        Some(b"\x1b[9;2:3u".to_vec())
    );
    assert_eq!(
        encode(KeyCode::Char('a'), KeyModifiers::NONE, KeyEventKind::Repeat),
        Some(b"\x1b[97;1:2u".to_vec())
    );
    assert_eq!(
        encode(KeyCode::Enter, KeyModifiers::SHIFT, KeyEventKind::Release),
        Some(b"\x1b[13;2:3u".to_vec())
    );
}

#[test]
fn report_event_types_alone_keeps_text_and_legacy_editing_keys_compatible() {
    let protocol = KeyboardProtocol::Kitty {
        flags: KittyKeyboardFlags::REPORT_EVENT_TYPES,
    };
    let encode = |code, kind| {
        encode_key_with_modes(
            &KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind),
            b"\x1b\r",
            false,
            protocol,
        )
    };

    assert_eq!(
        encode(KeyCode::Char('a'), KeyEventKind::Repeat),
        Some(b"a".to_vec())
    );
    assert_eq!(encode(KeyCode::Char('a'), KeyEventKind::Release), None);
    for (code, bytes) in [
        (KeyCode::Enter, b"\r".as_slice()),
        (KeyCode::Tab, b"\t".as_slice()),
        (KeyCode::Backspace, b"\x7f".as_slice()),
    ] {
        assert_eq!(encode(code, KeyEventKind::Repeat), Some(bytes.to_vec()));
        assert_eq!(encode(code, KeyEventKind::Release), None);
    }
}

#[test]
fn report_event_types_preserves_press_and_encodes_function_key_phases() {
    let protocol = KeyboardProtocol::Kitty {
        flags: KittyKeyboardFlags::REPORT_EVENT_TYPES,
    };
    let encode = |code, modifiers, kind| {
        encode_key_with_modes(
            &KeyEvent::new_with_kind(code, modifiers, kind),
            b"\x1b\r",
            false,
            protocol,
        )
    };

    assert_eq!(
        encode(KeyCode::Up, KeyModifiers::NONE, KeyEventKind::Press),
        Some(b"\x1b[A".to_vec())
    );
    assert_eq!(
        encode(KeyCode::Up, KeyModifiers::NONE, KeyEventKind::Repeat),
        Some(b"\x1b[1;1:2A".to_vec())
    );
    assert_eq!(
        encode(KeyCode::Up, KeyModifiers::ALT, KeyEventKind::Release),
        Some(b"\x1b[1;3:3A".to_vec())
    );
    assert_eq!(
        encode(KeyCode::Esc, KeyModifiers::NONE, KeyEventKind::Press),
        Some(b"\x1b".to_vec())
    );
    assert_eq!(
        encode(KeyCode::Esc, KeyModifiers::NONE, KeyEventKind::Repeat),
        Some(b"\x1b[27;1:2u".to_vec())
    );
    assert_eq!(
        encode(KeyCode::Esc, KeyModifiers::NONE, KeyEventKind::Release),
        Some(b"\x1b[27;1:3u".to_vec())
    );
    assert_eq!(
        encode(KeyCode::F(1), KeyModifiers::NONE, KeyEventKind::Repeat),
        Some(b"\x1b[1;1:2P".to_vec())
    );
    assert_eq!(
        encode(KeyCode::F(4), KeyModifiers::ALT, KeyEventKind::Release),
        Some(b"\x1b[1;3:3S".to_vec())
    );
    assert_eq!(
        encode(KeyCode::F(5), KeyModifiers::NONE, KeyEventKind::Repeat),
        Some(b"\x1b[15;1:2~".to_vec())
    );
    assert_eq!(
        encode(KeyCode::F(5), KeyModifiers::CONTROL, KeyEventKind::Release),
        Some(b"\x1b[15;5:3~".to_vec())
    );
}

#[test]
fn ui_repeat_leases_restore_text_and_file_navigation_without_repeating_actions() {
    let _env = crate::persist::test_env("ui-repeat-leases");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let event = |code, kind| AppEvent::Key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind));

    app.open_search();
    assert!(app.handle_client_event(7, event(KeyCode::Char('x'), KeyEventKind::Press)));
    assert_eq!(app.search.as_ref().unwrap().query, "x");
    assert!(app.handle_client_event(7, event(KeyCode::Char('x'), KeyEventKind::Repeat)));
    assert_eq!(app.search.as_ref().unwrap().query, "xx");
    assert!(!app.handle_client_event(8, event(KeyCode::Char('x'), KeyEventKind::Repeat)));
    assert_eq!(
        app.search.as_ref().unwrap().query,
        "xx",
        "another client cannot borrow the held text lease"
    );
    app.release_client_key_presses(7);
    assert!(!app.handle_client_event(7, event(KeyCode::Char('x'), KeyEventKind::Repeat)));
    assert_eq!(
        app.search.as_ref().unwrap().query,
        "xx",
        "client teardown clears UI leases"
    );

    let plain_n = AppEvent::Key(KeyEvent::new_with_kind(
        KeyCode::Char('n'),
        KeyModifiers::NONE,
        KeyEventKind::Press,
    ));
    let control_n_repeat = AppEvent::Key(KeyEvent::new_with_kind(
        KeyCode::Char('n'),
        KeyModifiers::CONTROL,
        KeyEventKind::Repeat,
    ));
    assert!(app.handle_client_event(7, plain_n));
    assert!(app.handle_client_event(7, control_n_repeat));
    assert_eq!(
        app.search.as_ref().unwrap().query,
        "xxnn",
        "Search repeats replay the original Press instead of changed modifiers"
    );
    app.release_client_key_presses(7);
    app.close_search();

    let root = std::path::PathBuf::from("repeat-file-tree");
    app.file_tree.set_root(root.clone());
    app.file_tree.apply_dir(
        root,
        vec![
            crate::files::Entry {
                name: "one".into(),
                is_dir: false,
            },
            crate::files::Entry {
                name: "two".into(),
                is_dir: false,
            },
            crate::files::Entry {
                name: "three".into(),
                is_dir: false,
            },
        ],
    );
    app.files_focused = true;
    app.files_mode = crate::diff::FilesMode::Files;
    assert!(app.handle_event(event(KeyCode::Down, KeyEventKind::Press)));
    assert_eq!(app.file_tree.cursor, 1);
    assert!(app.handle_event(event(KeyCode::Down, KeyEventKind::Repeat)));
    assert_eq!(app.file_tree.cursor, 2);

    app.config.direct_keybindings.insert(
        crate::app::keys::Cmd::NextTab.id().into(),
        "alt+down".into(),
    );
    app.direct_keymap = crate::app::keys::build_direct_keymap(&app.config.direct_keybindings);
    app.new_tab();
    let active_tab = app.ws().active_tab;
    app.file_tree.cursor = 0;
    assert!(app.handle_event(event(KeyCode::Down, KeyEventKind::Press)));
    let modified_repeat = AppEvent::Key(KeyEvent::new_with_kind(
        KeyCode::Down,
        KeyModifiers::ALT,
        KeyEventKind::Repeat,
    ));
    assert!(app.handle_event(modified_repeat));
    assert_eq!(
        app.file_tree.cursor, 2,
        "repeat reuses original Press modifiers"
    );
    assert_eq!(
        app.ws().active_tab,
        active_tab,
        "changed modifiers cannot turn a UI lease into a direct shortcut"
    );

    let cursor = app.file_tree.cursor;
    assert!(app.handle_event(event(KeyCode::Char('a'), KeyEventKind::Press)));
    assert!(app.file_menu.is_some());
    app.file_menu = None;
    assert!(!app.handle_event(event(KeyCode::Down, KeyEventKind::Repeat)));
    assert_eq!(
        app.file_tree.cursor, cursor,
        "an action transition invalidates an older navigation lease"
    );
    assert!(!app.handle_event(event(KeyCode::Char('a'), KeyEventKind::Repeat)));
    assert!(
        app.file_menu.is_none(),
        "action keys never acquire a repeat lease"
    );
}

#[test]
fn unowned_repeats_continue_scroll_copy_and_resize_navigation_only() {
    let _env = crate::persist::test_env("mode-navigation-repeat");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let transcript = (0..80)
        .map(|line| format!("line-{line}\r\n"))
        .collect::<String>();
    app.panes[&pane]
        .engine
        .lock()
        .expect("engine")
        .advance(transcript.as_bytes());
    let key = |code, kind| AppEvent::Key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind));

    assert!(app.enter_scroll_mode(10));
    let before = app.panes[&pane].scroll_state().0;
    assert!(app.handle_event(key(KeyCode::Up, KeyEventKind::Press)));
    let after_press = app.panes[&pane].scroll_state().0;
    assert!(after_press > before);
    assert!(app.handle_event(key(KeyCode::Up, KeyEventKind::Repeat)));
    assert!(app.panes[&pane].scroll_state().0 > after_press);
    assert!(!app.handle_event(key(KeyCode::Enter, KeyEventKind::Repeat)));
    assert_eq!(
        app.scroll_pane,
        Some(pane),
        "action repeat cannot exit scroll mode"
    );

    app.scroll_pane = None;
    assert!(app.begin_copy_mode());
    let before = app.copy_mode.unwrap().cursor;
    assert!(app.handle_event(key(KeyCode::Down, KeyEventKind::Press)));
    let after_press = app.copy_mode.unwrap().cursor;
    assert!(after_press.0 > before.0);
    assert!(app.handle_event(key(KeyCode::Down, KeyEventKind::Repeat)));
    assert!(app.copy_mode.unwrap().cursor.0 > after_press.0);
    assert!(!app.handle_event(key(KeyCode::Enter, KeyEventKind::Repeat)));
    assert!(app.copy_mode.is_some(), "confirmation repeat cannot copy");

    app.copy_mode = None;
    app.run_cmd(crate::app::keys::Cmd::SplitRight);
    app.active_frame.pane_area = Rect::new(0, 0, 80, 24);
    app.mode = Mode::Resize;
    let focus = app.layout().focus;
    let before = app
        .layout()
        .pane_rect(app.active_frame.pane_area, focus)
        .unwrap();
    assert!(app.handle_event(key(KeyCode::Left, KeyEventKind::Press)));
    let after_press = app
        .layout()
        .pane_rect(app.active_frame.pane_area, focus)
        .unwrap();
    assert_ne!(after_press, before);
    assert!(app.handle_event(key(KeyCode::Left, KeyEventKind::Repeat)));
    let after_repeat = app
        .layout()
        .pane_rect(app.active_frame.pane_area, focus)
        .unwrap();
    assert_ne!(after_repeat, after_press);
    assert!(!app.handle_event(key(KeyCode::Enter, KeyEventKind::Repeat)));
    assert_eq!(
        app.mode,
        Mode::Resize,
        "action repeat cannot exit resize mode"
    );
}

#[test]
fn workspace_and_switcher_lists_repeat_navigation_but_not_activation() {
    let _env = crate::persist::test_env("safe-ui-navigation-repeat");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.create_workspace_at(std::env::temp_dir().join("repeat-navigation-workspace-a"));
    app.create_workspace_at(std::env::temp_dir().join("repeat-navigation-workspace-b"));
    app.active_ws = 0;
    app.sidebar_focus = Some(SidebarListFocus::Workspaces);
    app.workspace_cursor = 0;

    let event = |code, kind| AppEvent::Key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind));
    assert!(app.handle_event(event(KeyCode::Down, KeyEventKind::Press)));
    assert_eq!(app.workspace_cursor, 1);
    assert!(app.handle_event(event(KeyCode::Down, KeyEventKind::Repeat)));
    assert_eq!(app.workspace_cursor, 2);
    assert_eq!(
        app.active_ws, 0,
        "navigation repeat does not activate a row"
    );
    assert!(!app.handle_event(event(KeyCode::Enter, KeyEventKind::Repeat)));
    assert_eq!(app.active_ws, 0, "activation repeat is ignored");
    assert_eq!(app.sidebar_focus, Some(SidebarListFocus::Workspaces));

    app.open_switcher();
    app.switcher_cursor = 0;
    assert!(app.handle_event(event(KeyCode::Down, KeyEventKind::Press)));
    assert_eq!(app.switcher_cursor, 1);
    assert!(app.handle_event(event(KeyCode::Down, KeyEventKind::Repeat)));
    assert_eq!(app.switcher_cursor, 2);
    assert!(app.switcher, "navigation repeat keeps the switcher open");
    assert!(!app.handle_event(event(KeyCode::Enter, KeyEventKind::Repeat)));
    assert!(app.switcher, "activation repeat cannot select and close");
}
use crate::terminal::keyboard::KittyKeyboardFlags;

fn plain(character: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE)
}

fn add_scrollback(app: &App, pane: PaneId, lines: &[&str]) {
    let pane = app.panes.get(&pane).expect("pane");
    let mut engine = pane.engine.lock().expect("engine");
    for line in lines {
        engine.advance(format!("{line}\r\n").as_bytes());
    }
    for index in 0..40 {
        engine.advance(format!("filler {index}\r\n").as_bytes());
    }
}

fn enter_search(app: &mut App) {
    assert!(app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Up,
        KeyModifiers::SHIFT,
    ))));
    assert!(app.handle_event(AppEvent::Key(plain('/'))));
}

#[test]
fn global_search_modal_owns_paste_over_native_search() {
    let _env = crate::persist::test_env("global-search-paste-over-native");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.panes.remove(&pane);
    let mut view = crate::files::FileView::new(std::path::PathBuf::from("sample.txt"));
    view.search = Some(crate::search::local::LocalSearch::editing());
    app.views.insert(pane, ViewKind::File(view));
    app.open_search();

    assert!(app.handle_event(AppEvent::Paste("global".into())));

    assert_eq!(app.search.as_ref().unwrap().query, "global");
    let ViewKind::File(view) = app.views.get(&pane).unwrap() else {
        panic!("file view");
    };
    assert_eq!(view.search.as_ref().unwrap().query, "");
}

#[test]
fn native_view_search_owns_paste_while_editing_and_after_commit() {
    let _env = crate::persist::test_env("native-search-paste");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.panes.remove(&pane);

    let path = std::path::PathBuf::from("sample.txt");
    let diff_path = crate::diff::RepoPath::from_path(std::path::Path::new("sample.txt"))
        .expect("valid relative path");
    let mut views = vec![
        ViewKind::File(crate::files::FileView::new(path.clone())),
        ViewKind::Preview(crate::files::preview::DocumentView::new(
            path,
            crate::files::preview::PreviewKind::Markdown,
        )),
        ViewKind::Diff(Box::new(crate::diff::DiffView::new(
            std::path::PathBuf::from("/repo"),
            crate::diff::DiffKey {
                repo_id: "repo".into(),
                worktree_id: "tree".into(),
                layer: crate::diff::DiffLayer::Worktree,
                old_path: Some(diff_path.clone()),
                new_path: Some(diff_path),
            },
            crate::diff::DiffLayoutPreference::Stack,
            3,
            false,
            false,
        ))),
    ];

    for mut view in views.drain(..) {
        let search = match &mut view {
            ViewKind::File(view) => &mut view.search,
            ViewKind::Preview(view) => &mut view.search,
            ViewKind::Diff(view) => &mut view.search,
        };
        *search = Some(crate::search::local::LocalSearch::editing());
        app.views.insert(pane, view);

        assert!(app.handle_event(AppEvent::Paste("pa\nst\ted".into())));
        let search = match app.views.get_mut(&pane).expect("native view") {
            ViewKind::File(view) => view.search.as_mut().unwrap(),
            ViewKind::Preview(view) => view.search.as_mut().unwrap(),
            ViewKind::Diff(view) => view.search.as_mut().unwrap(),
        };
        assert_eq!(search.query, "pasted");
        assert!(search.commit());

        assert!(app.handle_event(AppEvent::Paste("ignored".into())));
        let query = match app.views.get(&pane).expect("native view") {
            ViewKind::File(view) => &view.search.as_ref().unwrap().query,
            ViewKind::Preview(view) => &view.search.as_ref().unwrap().query,
            ViewKind::Diff(view) => &view.search.as_ref().unwrap().query,
        };
        assert_eq!(query, "pasted");
    }
}

#[test]
fn pane_search_is_scoped_and_cancelled_when_focus_changes() {
    let _env = crate::persist::test_env("pane-search-scope");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let first = app.layout().focus;
    add_scrollback(&app, first, &["first needle"]);
    app.run_cmd(crate::app::Cmd::SplitRight);
    let second = app.layout().focus;
    add_scrollback(&app, second, &["second needle"]);
    app.layout_mut().focus = first;

    enter_search(&mut app);
    for character in "needle".chars() {
        app.handle_event(AppEvent::Key(plain(character)));
    }
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    let search = app.pane_search.as_ref().unwrap();
    assert_eq!(search.pane, first);
    assert_eq!(search.matches.len(), 1, "other pane output is excluded");

    app.layout_mut().focus = second;
    app.handle_event(AppEvent::Key(plain('x')));
    assert!(app.pane_search.is_none());
    assert!(app.scroll_pane.is_none());
}

#[test]
fn copy_search_is_cancelled_when_focus_changes() {
    let _env = crate::persist::test_env("copy-search-focus-owner");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let first = app.layout().focus;
    app.run_cmd(crate::app::Cmd::SplitRight);
    let second = app.layout().focus;
    app.layout_mut().focus = first;
    assert!(app.begin_copy_mode());
    assert!(app.handle_event(AppEvent::Key(plain('/'))));

    app.layout_mut().focus = second;
    assert!(!app.handle_event(AppEvent::Key(plain('x'))));

    assert!(app.copy_mode.is_none());
    assert!(app.pane_search.is_none());
}

#[test]
fn paste_cancels_copy_search_after_focus_changes() {
    let _env = crate::persist::test_env("copy-search-paste-focus-owner");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let first = app.layout().focus;
    app.run_cmd(crate::app::Cmd::SplitRight);
    let second = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&second)
        .expect("second pane")
        .replace_input_sender_for_test(input_tx);
    app.layout_mut().focus = first;
    assert!(app.begin_copy_mode());
    assert!(app.handle_event(AppEvent::Key(plain('/'))));

    app.layout_mut().focus = second;
    assert!(!app.handle_event(AppEvent::Paste("echo safe".into())));

    assert!(app.copy_mode.is_none());
    assert!(app.pane_search.is_none());
    let forwarded = input_rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .unwrap();
    match forwarded {
        crate::terminal::pty::InputAction::Bytes(bytes) => assert_eq!(bytes, b"echo safe"),
        crate::terminal::pty::InputAction::Submit { .. } => {
            panic!("ordinary paste must not become a submit action")
        }
    }
}

#[test]
fn pane_search_navigation_wraps_in_both_directions() {
    let _env = crate::persist::test_env("pane-search-wrap");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    add_scrollback(&app, pane, &["hit hit", "skip", "hit beta"]);
    enter_search(&mut app);
    for character in "HIT".chars() {
        app.handle_event(AppEvent::Key(plain(character)));
    }
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert_eq!(app.pane_search.as_ref().unwrap().matches.len(), 3);
    let first = app.pane_search.as_ref().unwrap().current;
    app.handle_event(AppEvent::Key(plain('N')));
    assert_eq!(app.pane_search.as_ref().unwrap().current, (first + 2) % 3);
    app.handle_event(AppEvent::Key(plain('n')));
    assert_eq!(app.pane_search.as_ref().unwrap().current, first);
    app.handle_event(AppEvent::Key(plain('n')));
    assert_eq!(app.pane_search.as_ref().unwrap().current, (first + 1) % 3);
    app.handle_event(AppEvent::Key(plain('n')));
    assert_eq!(app.pane_search.as_ref().unwrap().current, (first + 2) % 3);
    app.handle_event(AppEvent::Key(plain('n')));
    assert_eq!(app.pane_search.as_ref().unwrap().current, first);
}

#[test]
fn pane_search_case_mode_toggles_and_rescans_without_pty_leaks() {
    let _env = crate::persist::test_env("pane-search-case-toggle");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    add_scrollback(&app, pane, &["needle", "Needle"]);
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_input_sender_for_test(input_tx);

    enter_search(&mut app);
    for character in "needle".chars() {
        app.handle_event(AppEvent::Key(plain(character)));
    }
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert_eq!(app.pane_search.as_ref().unwrap().matches.len(), 2);

    let ctrl_i = KeyEvent::new(KeyCode::Char('i'), KeyModifiers::CONTROL);
    app.handle_event(AppEvent::Key(ctrl_i));
    let search = app.pane_search.as_ref().unwrap();
    assert!(search.case_sensitive);
    assert_eq!(search.matches.len(), 1);

    app.handle_event(AppEvent::Key(ctrl_i));
    let search = app.pane_search.as_ref().unwrap();
    assert!(!search.case_sensitive);
    assert_eq!(search.matches.len(), 2);
    assert!(input_rx.try_recv().is_err(), "Ctrl-I reached the PTY");
}

#[test]
fn orphaned_pane_search_never_consumes_future_paste() {
    let _env = crate::persist::test_env("pane-search-orphan-paste");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&pane)
        .expect("pane")
        .replace_input_sender_for_test(input_tx);
    app.scroll_pane = Some(pane);
    app.handle_event(AppEvent::Key(plain('/')));
    app.scroll_pane = None;

    assert!(!app.handle_event(AppEvent::Paste("echo safe".into())));
    assert!(app.pane_search.is_none());
    let forwarded = input_rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .unwrap();
    match forwarded {
        crate::terminal::pty::InputAction::Bytes(bytes) => {
            assert_eq!(bytes, b"echo safe")
        }
        crate::terminal::pty::InputAction::Submit { .. } => {
            panic!("ordinary paste must not become a submit action")
        }
    }
}

#[test]
fn committed_pane_search_is_invalidated_by_new_output() {
    let _env = crate::persist::test_env("pane-search-output-invalidation");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    add_scrollback(&app, pane, &["needle"]);
    enter_search(&mut app);
    for character in "needle".chars() {
        app.handle_event(AppEvent::Key(plain(character)));
    }
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert!(!app.pane_search.as_ref().unwrap().matches.is_empty());

    assert!(app.handle_event(AppEvent::PtyData(pane)));
    let search = app.pane_search.as_ref().expect("search remains open");
    assert!(search.editing);
    assert_eq!(search.query, "needle");
    assert!(search.matches.is_empty());
}

#[test]
fn pane_search_no_match_and_escape_restore_scroll_mode_viewport() {
    let _env = crate::persist::test_env("pane-search-cancel");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    add_scrollback(&app, pane, &["haystack"]);
    app.panes.get(&pane).unwrap().scroll(6);
    let saved = app.panes.get(&pane).unwrap().scroll_state().0;
    app.scroll_pane = Some(pane);
    app.handle_event(AppEvent::Key(plain('/')));
    for character in "missing".chars() {
        app.handle_event(AppEvent::Key(plain(character)));
    }
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert!(app.pane_search.as_ref().unwrap().matches.is_empty());
    assert_eq!(app.panes.get(&pane).unwrap().scroll_state().0, saved);

    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Esc,
        KeyModifiers::NONE,
    )));
    assert!(app.pane_search.is_none());
    assert_eq!(app.scroll_pane, Some(pane));
    assert_eq!(app.panes.get(&pane).unwrap().scroll_state().0, saved);
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Esc,
        KeyModifiers::NONE,
    )));
    assert!(app.scroll_pane.is_none());
    assert_eq!(app.panes.get(&pane).unwrap().scroll_state().0, 0);
}

#[test]
fn pane_search_owns_keys_and_paste_without_pty_leaks() {
    let _env = crate::persist::test_env("pane-search-input-owner");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    add_scrollback(&app, pane, &["needle one", "needle two"]);
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_input_sender_for_test(input_tx);

    enter_search(&mut app);
    app.handle_event(AppEvent::Paste("discard me".into()));
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char('u'),
        KeyModifiers::CONTROL,
    )));
    assert_eq!(app.pane_search.as_ref().unwrap().query, "");
    assert!(input_rx.try_recv().is_err(), "Ctrl-U reached the PTY");

    app.handle_event(AppEvent::Paste("needle".into()));
    assert_eq!(app.pane_search.as_ref().unwrap().query, "needle");
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    app.handle_event(AppEvent::Key(plain('n')));
    app.handle_event(AppEvent::Key(plain('N')));
    app.handle_event(AppEvent::Paste("must not leak".into()));
    let committed_scroll = app.panes.get(&pane).unwrap().scroll_state().0;
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char('u'),
        KeyModifiers::CONTROL,
    )));
    let search = app.pane_search.as_ref().unwrap();
    assert!(
        search.editing,
        "Ctrl-U must return committed search to editing"
    );
    assert!(search.query.is_empty());
    assert!(search.matches.is_empty());
    assert_eq!(search.current, 0);
    assert_eq!(
        app.panes.get(&pane).unwrap().scroll_state().0,
        committed_scroll,
        "Ctrl-U must keep the current viewport"
    );
    assert!(input_rx.try_recv().is_err(), "Ctrl-U reached the PTY");
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Esc,
        KeyModifiers::NONE,
    )));
    assert!(input_rx.try_recv().is_err(), "search input reached the PTY");
}

#[test]
fn copy_mode_search_moves_cursor_and_preserves_copy_state() {
    let _env = crate::persist::test_env("copy-mode-pane-search");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    add_scrollback(&app, pane, &["start", "wide 前needle后", "needle two"]);
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_input_sender_for_test(input_tx);

    assert!(app.begin_copy_mode());
    let anchor = (0, 1);
    if let Some(copy) = app.copy_mode.as_mut() {
        copy.anchor = anchor;
        copy.cursor = (0, 0);
    }
    app.handle_event(AppEvent::Key(plain('/')));
    let search = app.pane_search.as_ref().unwrap();
    assert_eq!(search.owner, crate::app::PaneSearchOwner::Copy);
    app.handle_event(AppEvent::Paste("needle".into()));
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));

    let matches = app.pane_search.as_ref().unwrap().matches.clone();
    assert_eq!(matches.len(), 2);
    let first = &matches[0];
    assert_eq!(app.copy_mode.unwrap().cursor, (first.row, first.col));
    assert_eq!(app.copy_mode.unwrap().anchor, anchor);
    app.handle_event(AppEvent::Key(plain('n')));
    let second = &matches[1];
    assert_eq!(app.copy_mode.unwrap().cursor, (second.row, second.col));
    app.handle_event(AppEvent::Key(plain('N')));
    assert_eq!(app.copy_mode.unwrap().cursor, (first.row, first.col));

    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char('u'),
        KeyModifiers::CONTROL,
    )));
    let search = app.pane_search.as_ref().unwrap();
    assert!(search.editing);
    assert!(search.query.is_empty());
    assert!(app.copy_mode.is_some());
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Esc,
        KeyModifiers::NONE,
    )));
    assert!(app.pane_search.is_none());
    assert!(app.copy_mode.is_some(), "first Esc returns to COPY");
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Esc,
        KeyModifiers::NONE,
    )));
    assert!(app.copy_mode.is_none(), "second Esc exits COPY");
    assert!(input_rx.try_recv().is_err(), "copy search reached the PTY");
}

#[test]
fn committed_copy_search_enter_copies_and_returns_live() {
    let _env = crate::persist::test_env("copy-search-enter");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    add_scrollback(&app, pane, &["needle"]);

    assert!(app.begin_copy_mode());
    app.handle_event(AppEvent::Key(plain('/')));
    app.handle_event(AppEvent::Paste("needle".into()));
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    let hit = app.pane_search.as_ref().unwrap().matches[0].clone();
    if let Some(copy) = app.copy_mode.as_mut() {
        copy.anchor = (hit.row, hit.col);
        copy.cursor = (hit.row, hit.col + hit.width - 1);
    }
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));

    assert!(app.pane_search.is_none());
    assert!(app.copy_mode.is_none());
    assert_eq!(app.pending_clipboard.as_deref(), Some("needle"));
    assert_eq!(app.panes.get(&pane).unwrap().scroll_state().0, 0);
}

#[test]
fn pane_search_word_highlight_does_not_use_global_flash() {
    let _env = crate::persist::test_env("pane-search-word-span");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let (response_tx, _response_rx) = std::sync::mpsc::channel();
    let shell_engine = std::mem::replace(
        &mut app.panes.get_mut(&pane).unwrap().engine,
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
    add_scrollback(&app, pane, &["hello Needle world"]);
    app.active_frame.pane_content_rects = vec![(pane, ratatui::layout::Rect::new(0, 0, 80, 24))];
    app.scroll_pane = Some(pane);
    app.handle_event(AppEvent::Key(plain('/')));
    for character in "needle".chars() {
        app.handle_event(AppEvent::Key(plain(character)));
    }
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    let hit = app.pane_search.as_ref().unwrap().matches[0].clone();
    assert_eq!((hit.col, hit.width), (6, 6));
    assert!(
        app.search_flash.is_none(),
        "pane search highlighting must not expire with the global finder flash"
    );
    if let Some(pane) = app.panes.get(&pane) {
        let mut engine = pane.engine.lock().unwrap();
        for index in 0..3 {
            engine.advance(format!("new output {index}\r\n").as_bytes());
        }
    }
    app.handle_event(AppEvent::Key(plain('n')));
    let (offset, history) = app.panes.get(&pane).unwrap().scroll_state();
    assert_eq!(
        offset,
        history.saturating_sub(hit.row),
        "navigation recomputes its offset after new output"
    );
}

#[test]
fn task_prompt_paste_preserves_normalized_newlines() {
    let _env = crate::persist::test_env("orch-prompt-paste");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.orch_form = Some(crate::app::OrchForm {
        kind: crate::app::OrchFormKind::Task,
        field: crate::app::OrchFormField::Prompt,
        ..crate::app::OrchForm::default()
    });

    assert!(app.paste_into_modal("first\r\nsecond\rthird\tline"));
    assert_eq!(
        app.orch_form.as_ref().unwrap().prompt,
        "first\nsecond\nthirdline"
    );
}

#[test]
fn image_path_paste_reaches_only_a_normal_focused_pane() {
    let _env = crate::persist::test_env("image-path-paste-route");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let focus = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&focus)
        .unwrap()
        .replace_input_sender_for_test(input_tx);

    let path = std::path::PathBuf::from("clipboard-images/example.png");
    assert!(!app.handle_event(AppEvent::PasteImage(path.clone())));
    let crate::terminal::pty::InputAction::Bytes(bytes) = input_rx.try_recv().unwrap() else {
        panic!("image path should use the ordinary paste queue");
    };
    assert_eq!(bytes, path.to_string_lossy().as_bytes());

    app.help_open = true;
    let png =
        crate::clipboard_image::encode_rgba_png(1, 1, |_, _| [1, 2, 3, 255]).expect("fixture PNG");
    let blocked = crate::clipboard_image::stage_png(&png).expect("staged image");
    assert!(!app.handle_event(AppEvent::PasteImage(blocked.clone())));
    assert!(input_rx.try_recv().is_err());
    assert!(app.help_open, "the image gesture must not dismiss help");
    assert!(!blocked.exists(), "rejected image must not remain staged");
}

#[test]
fn prefix_digits_jump_to_tabs_and_shifted_digits_jump_to_workspaces() {
    let _env = crate::persist::test_env("prefix-shifted-workspace-jump");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.workspaces[0].worktree = None;
    let focus = app.layout().focus;
    for position in 2..=9 {
        app.workspaces[0]
            .tabs
            .push(Tab::panes(TileLayout::new(focus)));
        app.workspaces.push(Workspace {
            id: crate::ids::public_id("workspace"),
            name: format!("workspace-{position}"),
            cwd: std::path::PathBuf::from(format!("/tmp/workspace-{position}")),
            branch: None,
            git_ahead_behind: None,
            worktree: None,
            tabs: vec![Tab::panes(TileLayout::new(focus))],
            active_tab: 0,
            pinned: false,
        });
    }

    let prefix = || AppEvent::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
    let shifted = ['!', '@', '#', '$', '%', '^', '&', '*', '('];
    for (index, (digit, symbol)) in ('1'..='9').zip(shifted).enumerate() {
        app.active_ws = 0;
        app.handle_event(prefix());
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char(digit),
            KeyModifiers::NONE,
        )));
        assert_eq!(app.active_ws, 0, "plain digit stays in the workspace");
        assert_eq!(app.ws().active_tab, index, "plain digit jumps to a tab");

        // Unix legacy input reports the shifted symbol without modifiers,
        // Windows retains Shift on that symbol, and enhanced Unix input
        // reports the base digit with Shift. All three travel through the
        // real prefix path and resolve to the same configurable action.
        for key in [
            KeyEvent::new(KeyCode::Char(symbol), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char(symbol), KeyModifiers::SHIFT),
            KeyEvent::new(KeyCode::Char(digit), KeyModifiers::SHIFT),
        ] {
            app.active_ws = usize::from(index == 0);
            app.handle_event(prefix());
            app.handle_event(AppEvent::Key(key));
            assert_eq!(app.active_ws, index, "{key:?} jumps to workspace");
        }
    }
}

#[test]
fn command_inspect_fills_only_a_missing_process_root() {
    let descendant = crate::platform::ProcInfo {
        pid: 43,
        depth: 1,
        command: "worker".into(),
    };
    let processes = ensure_process_tree_root(42, "shell --login", vec![descendant.clone()]);
    assert_eq!(processes.len(), 2);
    assert_eq!(processes[0].pid, 42);
    assert_eq!(processes[0].depth, 0);
    assert_eq!(processes[0].command, "shell --login");
    assert_eq!(processes[1], descendant);

    let existing_root = crate::platform::ProcInfo {
        pid: 42,
        depth: 0,
        command: "os-reported shell --login".into(),
    };
    let processes = ensure_process_tree_root(42, "fallback", vec![existing_root.clone()]);
    assert_eq!(processes, vec![existing_root]);
    assert!(ensure_process_tree_root(0, "pending", Vec::new()).is_empty());
}

#[test]
fn text_modal_suppresses_hover_from_covered_bar_geometry() {
    let _env = crate::persist::test_env("modal-bar-hover");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.worktree_prompt = Some(String::new());
    app.bar.overflow = Some(crate::bar::OverflowPopup {
        region: crate::bar::BarRegion::BottomRight,
        keys: vec![crate::bar::CORE_RUNTIME.to_string()],
        rect: Rect::new(60, 20, 10, 3),
    });

    assert!(app.rendered_hover_rect(Some((61, 21))).is_none());
}

/// A resize event forces the next frame to be a full repaint, so a terminal
/// damaged by a window move/resize/expose heals instead of keeping stale cells
/// (the reported glitch). The render loop consumes `force_redraw`.
#[test]
fn resize_forces_a_full_repaint() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    assert!(!app.force_redraw, "starts off");
    let dirty = app.handle_event(AppEvent::Resize);
    assert!(dirty, "a resize warrants a redraw");
    assert!(
        app.force_redraw,
        "resize requests a full repaint, not just a diff"
    );
}

// A server that has closed its last project keeps running with a neutral
// home terminal, so control-API requests routed through the event channel
// must still be answered rather than dropping the CLI reply channel.
#[test]
fn api_requests_are_answered_after_the_last_project_closes() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.close_workspace(0);
    assert_eq!(app.workspaces.len(), 1, "the home terminal replaced it");
    let (reply, rx) = std::sync::mpsc::channel();
    let req = crate::ipc::api::ApiRequest {
        id: "ping".into(),
        method: "ping".into(),
        params: serde_json::Value::Null,
        reply,
    };
    let dirty = app.handle_event(AppEvent::Api(req));
    assert!(dirty, "an answered control request counts as activity");
    let resp = rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .expect("an empty server still answers its control API");
    assert!(resp.contains("pong"), "got a real pong, not EOF: {resp}");
}

#[test]
fn merge_completion_settles_without_a_workspace() {
    let _env = crate::persist::test_env("merge-completion-no-workspace");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.orch
        .add_task("merge".into(), vec![], vec![], None)
        .unwrap();
    app.orch
        .set_status("t1", crate::orch::TaskStatus::Done)
        .unwrap();
    app.orch.begin_merge("t1").unwrap();
    app.workspaces.clear();
    let (reply, response) = std::sync::mpsc::channel();

    let dirty = app.handle_event(AppEvent::TaskMergeFinished {
        task: "t1".into(),
        branch: "luvus/t1".into(),
        previous: crate::orch::TaskStatus::Done,
        integration_branch: "luvus/integration".into(),
        result: Ok(crate::git::local::MergeOutcome::Merged {
            commit: "a".repeat(40),
        }),
        reply: Some(("merge-no-workspace".into(), reply)),
    });

    assert!(dirty);
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Merged
    );
    let response: serde_json::Value = serde_json::from_str(
        &response
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("the parked merge request is settled"),
    )
    .unwrap();
    assert_eq!(response["result"]["outcome"], "merged");
}

#[test]
fn gate_completion_settles_without_a_workspace() {
    let _env = crate::persist::test_env("gate-completion-no-workspace");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.orch
        .add_task("gate".into(), vec![], vec![], Some("true".into()))
        .unwrap();
    assert_eq!(app.complete_task("t1"), Ok(true));
    let run = app.task_gates_inflight["t1"].run;
    app.workspaces.clear();

    let dirty = app.handle_event(AppEvent::TaskGateFinished {
        task: "t1".into(),
        generation: run.generation,
        attempt: run.attempt,
        code: Some(0),
        out: String::new(),
    });

    assert!(dirty);
    assert!(!app.task_gates_inflight.contains_key("t1"));
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Done
    );
}

#[test]
fn task_merge_api_parks_until_background_git_finishes() {
    let _env = crate::persist::test_env("task-merge-api");
    let (tx, events) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.orch
        .add_task("merge".into(), vec![], vec![], None)
        .unwrap();
    app.orch
        .set_status("t1", crate::orch::TaskStatus::Done)
        .unwrap();
    let missing = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target/nonexistent-orch-merge-repository");
    app.orch.bind_worktree(
        "t1",
        Some(missing.display().to_string()),
        Some("luvus/t1".into()),
    );
    let (reply, response) = std::sync::mpsc::channel();

    app.handle_event(AppEvent::Api(crate::ipc::api::ApiRequest {
        id: "merge-api".into(),
        method: "task.merge".into(),
        params: json!({"id":"t1"}),
        reply,
    }));

    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Merging
    );
    assert!(response.try_recv().is_err(), "the API reply is parked");
    let event = (0..20)
        .find_map(|_| {
            events
                .recv_timeout(std::time::Duration::from_millis(250))
                .ok()
                .filter(|event| matches!(event, AppEvent::TaskMergeFinished { .. }))
        })
        .expect("the background Git probe reports completion");
    app.handle_event(event);

    let response: serde_json::Value = serde_json::from_str(
        &response
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("the parked request receives the merge failure"),
    )
    .unwrap();
    assert_eq!(response["error"]["code"], "merge_error");
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Done,
        "an infrastructure failure restores the safe pre-merge state"
    );
}

#[test]
fn discarded_cwd_scan_releases_the_inflight_guard() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.cwd_scan_inflight = true;
    app.close_workspace(0);
    assert_eq!(app.workspaces.len(), 1, "the home terminal replaced it");

    let dirty = app.handle_event(AppEvent::CwdScanned {
        panes: Vec::new(),
        branches: Vec::new(),
    });

    assert!(!dirty, "an empty scan needs no repaint");
    assert!(
        !app.cwd_scan_inflight,
        "a reopened workspace must be allowed to start another scan"
    );
}

#[test]
fn closing_last_workspace_fails_parked_files_and_diff_requests() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let root = app.ws().cwd.clone();

    let (files_reply, files_rx) = std::sync::mpsc::channel();
    app.pending_file_tree_api.push((
        root.clone(),
        crate::ipc::api::ApiRequest {
            id: "files".into(),
            method: "files.tree".into(),
            params: serde_json::Value::Null,
            reply: files_reply,
        },
    ));
    let (diff_reply, diff_rx) = std::sync::mpsc::channel();
    app.pending_diff_api.push((
        root,
        crate::ipc::api::ApiRequest {
            id: "diff".into(),
            method: "diff.list".into(),
            params: serde_json::Value::Null,
            reply: diff_reply,
        },
    ));

    app.close_workspace(0);

    let files = files_rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .expect("FILES waiter failed when its workspace closed");
    assert!(files.contains("files_error"), "unexpected reply: {files}");
    assert!(
        files.contains("no active workspace"),
        "unexpected reply: {files}"
    );
    let diff = diff_rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .expect("DIFF waiter failed when its workspace closed");
    assert!(diff.contains("diff_error"), "unexpected reply: {diff}");
    assert!(
        diff.contains("no active workspace"),
        "unexpected reply: {diff}"
    );
    assert!(app.pending_file_tree_api.is_empty());
    assert!(app.pending_diff_api.is_empty());
}

#[test]
fn closing_one_workspace_fails_only_its_parked_files_and_diff_requests() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let closed_root = app.ws().cwd.clone();
    let open_root = closed_root.join("still-open");
    app.workspaces.push(crate::app::Workspace {
        id: crate::ids::public_id("workspace"),
        name: "still-open".into(),
        cwd: open_root.clone(),
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![crate::app::Tab::panes(crate::layout::TileLayout::new(
            crate::ids::PaneId::alloc(),
        ))],
        active_tab: 0,
        pinned: false,
    });

    let request = |id: &str, method: &str| {
        let (reply, response) = std::sync::mpsc::channel();
        (
            crate::ipc::api::ApiRequest {
                id: id.into(),
                method: method.into(),
                params: serde_json::Value::Null,
                reply,
            },
            response,
        )
    };
    let (closed_files, closed_files_rx) = request("closed-files", "files.tree");
    let (open_files, open_files_rx) = request("open-files", "files.tree");
    app.pending_file_tree_api
        .push((closed_root.clone(), closed_files));
    app.pending_file_tree_api
        .push((open_root.clone(), open_files));
    let (closed_diff, closed_diff_rx) = request("closed-diff", "diff.list");
    let (open_diff, open_diff_rx) = request("open-diff", "diff.list");
    app.pending_diff_api
        .push((closed_root.clone(), closed_diff));
    app.pending_diff_api.push((open_root.clone(), open_diff));

    app.close_workspace(0);

    let closed_files = closed_files_rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .expect("closed workspace FILES request failed immediately");
    assert!(closed_files.contains("files_error"));
    assert!(closed_files.contains("workspace closed"));
    let closed_diff = closed_diff_rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .expect("closed workspace DIFF request failed immediately");
    assert!(closed_diff.contains("diff_error"));
    assert!(closed_diff.contains("workspace closed"));

    assert!(matches!(
        open_files_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    assert!(matches!(
        open_diff_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    assert_eq!(app.pending_file_tree_api.len(), 1);
    assert!(crate::platform::same_path(
        &app.pending_file_tree_api[0].0,
        &open_root
    ));
    assert_eq!(app.pending_diff_api.len(), 1);
    assert!(crate::platform::same_path(
        &app.pending_diff_api[0].0,
        &open_root
    ));
    assert_eq!(app.workspaces.len(), 1);
    assert!(crate::platform::same_path(&app.ws().cwd, &open_root));
}

// Legacy input cannot preserve distinct Shift/Alt+Enter identities, so it
// keeps the configured compatibility sequence while plain Enter submits.
#[test]
fn legacy_modified_enter_sends_a_newline_not_a_submit() {
    // The default newline sequence is `ESC CR`.
    let nl = b"\x1b\r";
    let enter = |m: KeyModifiers| encode_key(&KeyEvent::new(KeyCode::Enter, m), nl, false, false);
    assert_eq!(
        enter(KeyModifiers::NONE),
        Some(b"\r".to_vec()),
        "plain Enter still submits"
    );
    assert_eq!(
        enter(KeyModifiers::SHIFT),
        Some(b"\x1b\r".to_vec()),
        "Shift+Enter must be distinguishable from Enter"
    );
    assert_eq!(
        enter(KeyModifiers::ALT),
        Some(b"\x1b\r".to_vec()),
        "Alt/Option+Enter is the other common newline binding"
    );
    // Ctrl+Enter keeps the legacy submit byte — agents bind it to submit.
    assert_eq!(
        encode_key(
            &KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
            nl,
            false,
            false
        ),
        Some(b"\r".to_vec())
    );
}

#[test]
fn kitty_modes_preserve_modified_enter_identity() {
    let encode = |modifiers, protocol| {
        encode_key_with_modes(
            &KeyEvent::new(KeyCode::Enter, modifiers),
            b"\x1b\r",
            false,
            protocol,
        )
    };

    for protocol in [
        KeyboardProtocol::Kitty {
            flags: KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES,
        },
        KeyboardProtocol::Kitty {
            flags: KittyKeyboardFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES,
        },
    ] {
        assert_eq!(
            encode(KeyModifiers::SHIFT, protocol),
            Some(b"\x1b[13;2u".to_vec())
        );
        assert_eq!(
            encode(KeyModifiers::ALT, protocol),
            Some(b"\x1b[13;3u".to_vec())
        );
        assert_eq!(
            encode(KeyModifiers::SHIFT | KeyModifiers::ALT, protocol),
            Some(b"\x1b[13;4u".to_vec())
        );
        for (modifiers, expected) in [
            (KeyModifiers::CONTROL, b"\x1b[13;5u".as_slice()),
            (
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                b"\x1b[13;6u".as_slice(),
            ),
            (
                KeyModifiers::CONTROL | KeyModifiers::ALT,
                b"\x1b[13;7u".as_slice(),
            ),
            (
                KeyModifiers::CONTROL | KeyModifiers::SHIFT | KeyModifiers::ALT,
                b"\x1b[13;8u".as_slice(),
            ),
        ] {
            assert_eq!(encode(modifiers, protocol), Some(expected.to_vec()));
        }
    }
    assert_eq!(
        encode(
            KeyModifiers::NONE,
            KeyboardProtocol::Kitty {
                flags: KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES,
            },
        ),
        Some(b"\r".to_vec())
    );
    assert_eq!(
        encode(
            KeyModifiers::NONE,
            KeyboardProtocol::Kitty {
                flags: KittyKeyboardFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES,
            },
        ),
        Some(b"\x1b[13u".to_vec())
    );
}

#[test]
fn ctrl_enter_phases_follow_the_negotiated_keyboard_protocol() {
    for flags in [
        KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES,
        KittyKeyboardFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES,
    ] {
        for report_events in [false, true] {
            let protocol = KeyboardProtocol::Kitty {
                flags: flags
                    | if report_events {
                        KittyKeyboardFlags::REPORT_EVENT_TYPES
                    } else {
                        KittyKeyboardFlags::empty()
                    },
            };
            for (kind, expected) in [
                (KeyEventKind::Press, Some(b"\x1b[13;5u".as_slice())),
                (
                    KeyEventKind::Repeat,
                    Some(if report_events {
                        b"\x1b[13;5:2u".as_slice()
                    } else {
                        b"\x1b[13;5u".as_slice()
                    }),
                ),
                (
                    KeyEventKind::Release,
                    report_events.then_some(b"\x1b[13;5:3u".as_slice()),
                ),
            ] {
                let key = KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::CONTROL, kind);
                assert_eq!(
                    encode_key_with_modes(&key, b"\x1b\r", false, protocol),
                    expected.map(<[u8]>::to_vec),
                    "{protocol:?} {kind:?}"
                );
            }
        }
    }

    // Event reporting alone does not opt legacy Enter into CSI-u encoding.
    for protocol in [
        KeyboardProtocol::Legacy,
        KeyboardProtocol::Kitty {
            flags: KittyKeyboardFlags::REPORT_EVENT_TYPES,
        },
    ] {
        for (kind, expected) in [
            (KeyEventKind::Press, Some(b"\r".as_slice())),
            (KeyEventKind::Repeat, Some(b"\r".as_slice())),
            (KeyEventKind::Release, None),
        ] {
            let key = KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::CONTROL, kind);
            assert_eq!(
                encode_key_with_modes(&key, b"\x1b\r", false, protocol),
                expected.map(<[u8]>::to_vec)
            );
        }
    }
}

/// AltGr must type its character, not a control byte. The Windows console
/// reports AltGr as `Ctrl+Alt`, so the plain `contains(CONTROL)` test used
/// to send `0x1c` for a backslash and a bare `ESC` for `[` — a Spanish or
/// German keyboard could not type a Windows path into a pane at all.
#[test]
fn altgr_types_its_character_instead_of_a_control_byte() {
    let nl = b"\x1b\r";
    let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
    let enc = |c: char, m: KeyModifiers| {
        encode_key(&KeyEvent::new(KeyCode::Char(c), m), nl, false, false)
    };
    if cfg!(windows) {
        for c in ['\\', '@', '#', '[', ']', '{', '}', '|', '~', '€'] {
            assert_eq!(
                enc(c, altgr),
                Some(c.to_string().into_bytes()),
                "AltGr+{c} must reach the pane as itself"
            );
        }
    } else {
        // Elsewhere AltGr arrives unmodified, so Ctrl+Alt stays the real
        // chord it is on current main: an Alt-prefixed control byte.
        assert_eq!(enc('\\', altgr), Some(vec![0x1b, 0x1c]));
    }
    // A real Ctrl chord is untouched on every platform.
    assert_eq!(enc('\\', KeyModifiers::CONTROL), Some(vec![0x1c]));
    assert_eq!(enc('c', KeyModifiers::CONTROL), Some(vec![0x03]));
    for c in ['ñ', 'á'] {
        assert_eq!(
            enc(c, KeyModifiers::NONE),
            Some(c.to_string().into_bytes()),
            "unmodified Unicode input must remain valid UTF-8"
        );
    }
    // The exception is for characters only: every other key keeps both
    // modifiers, so Ctrl+Alt+Enter is still a modified Enter.
    assert_eq!(
        encode_key(&KeyEvent::new(KeyCode::Enter, altgr), nl, false, false),
        Some(nl.to_vec()),
        "Ctrl+Alt+Enter still sends the configured newline"
    );
}

/// The Shift/Alt+Enter sequence is whatever `config::shift_enter` selects —
/// so a setup whose agent wants a bare `LF` can get one.
#[test]
fn shift_enter_sequence_is_configurable() {
    let shift = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
    assert_eq!(
        encode_key(&shift, b"\n", false, false),
        Some(b"\n".to_vec())
    );
    assert_eq!(
        encode_key(&shift, b"\x1b[13;2u", false, false),
        Some(b"\x1b[13;2u".to_vec())
    );
    // Plain Enter ignores the newline sequence and always submits.
    let plain = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        encode_key(&plain, b"\n", false, false),
        Some(b"\r".to_vec())
    );
}

#[test]
fn character_keys_preserve_alt_with_control() {
    let key = |modifiers| {
        encode_key(
            &KeyEvent::new(KeyCode::Char('a'), modifiers),
            b"\x1b\r",
            false,
            false,
        )
    };
    assert_eq!(key(KeyModifiers::CONTROL), Some(vec![0x01]));
    assert_eq!(key(KeyModifiers::ALT), Some(b"\x1ba".to_vec()));
    assert_eq!(
        key(KeyModifiers::CONTROL | KeyModifiers::ALT),
        Some(vec![0x1b, 0x01])
    );
}

#[test]
fn alt_punctuation_uses_csi_u_only_after_negotiation() {
    let encode = |character, disambiguate| {
        encode_key(
            &KeyEvent::new(KeyCode::Char(character), KeyModifiers::ALT),
            b"\x1b\r",
            false,
            disambiguate,
        )
    };

    assert_eq!(encode('/', false), Some(b"\x1b/".to_vec()));
    assert_eq!(encode(';', false), Some(b"\x1b;".to_vec()));
    assert_eq!(encode('a', false), Some(b"\x1ba".to_vec()));

    assert_eq!(encode('/', true), Some(b"\x1b[47;3u".to_vec()));
    assert_eq!(encode(';', true), Some(b"\x1b[59;3u".to_vec()));
    assert_eq!(encode('\'', true), Some(b"\x1b[39;3u".to_vec()));
    assert_eq!(encode('a', true), Some(b"\x1b[97;3u".to_vec()));
    assert_eq!(
        encode_key(
            &KeyEvent::new(KeyCode::Char('/'), KeyModifiers::ALT | KeyModifiers::SHIFT),
            b"\x1b\r",
            false,
            true,
        ),
        Some(if cfg!(windows) {
            b"\x1b/".to_vec()
        } else {
            b"\x1b[47;4u".to_vec()
        })
    );
}

#[test]
fn alt_backspace_sends_meta_delete_for_word_deletion() {
    let key = |modifiers, disambiguate| {
        encode_key(
            &KeyEvent::new(KeyCode::Backspace, modifiers),
            b"\x1b\r",
            false,
            disambiguate,
        )
    };

    assert_eq!(key(KeyModifiers::NONE, false), Some(vec![0x7f]));
    assert_eq!(key(KeyModifiers::NONE, true), Some(vec![0x7f]));
    assert_eq!(key(KeyModifiers::ALT, false), Some(vec![0x1b, 0x7f]));
    assert_eq!(key(KeyModifiers::ALT, true), Some(vec![0x1b, 0x7f]));
    assert_eq!(key(KeyModifiers::CONTROL, false), Some(vec![0x7f]));
    assert_eq!(key(KeyModifiers::CONTROL, true), Some(vec![0x7f]));
}

#[test]
fn tab_and_backspace_require_report_all_for_csi_u() {
    let encode = |code, modifiers, protocol| {
        encode_key_with_modes(&KeyEvent::new(code, modifiers), b"\x1b\r", false, protocol)
    };

    for protocol in [
        KeyboardProtocol::Legacy,
        KeyboardProtocol::Kitty {
            flags: KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES,
        },
    ] {
        assert_eq!(
            encode(KeyCode::Tab, KeyModifiers::CONTROL, protocol),
            Some(b"\t".to_vec())
        );
        assert_eq!(
            encode(KeyCode::BackTab, KeyModifiers::NONE, protocol),
            Some(b"\x1b[Z".to_vec())
        );
        assert_eq!(
            encode(KeyCode::Backspace, KeyModifiers::ALT, protocol),
            Some(vec![0x1b, 0x7f])
        );
    }

    let report_all = KeyboardProtocol::Kitty {
        flags: KittyKeyboardFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES,
    };
    assert_eq!(
        encode(KeyCode::Tab, KeyModifiers::CONTROL, report_all),
        Some(b"\x1b[9;5u".to_vec())
    );
    assert_eq!(
        encode(KeyCode::Tab, KeyModifiers::ALT, report_all),
        Some(b"\x1b[9;3u".to_vec())
    );
    assert_eq!(
        encode(KeyCode::BackTab, KeyModifiers::NONE, report_all),
        Some(b"\x1b[9;2u".to_vec())
    );
    assert_eq!(
        encode(KeyCode::Backspace, KeyModifiers::ALT, report_all),
        Some(b"\x1b[127;3u".to_vec())
    );
    assert_eq!(
        encode(KeyCode::Backspace, KeyModifiers::CONTROL, report_all),
        Some(b"\x1b[127;5u".to_vec())
    );
    assert_eq!(
        encode(KeyCode::Enter, KeyModifiers::NONE, report_all),
        Some(b"\x1b[13u".to_vec())
    );
    assert_eq!(
        encode(KeyCode::Char('a'), KeyModifiers::NONE, report_all),
        Some(b"\x1b[97u".to_vec())
    );
    assert_eq!(
        encode(KeyCode::Char('A'), KeyModifiers::SHIFT, report_all),
        Some(b"\x1b[97;2u".to_vec())
    );
    assert_eq!(
        encode(KeyCode::Char('7'), KeyModifiers::CONTROL, report_all),
        Some(b"\x1b[47;5u".to_vec())
    );
}

#[test]
fn disambiguate_and_report_all_encode_esc_and_modified_chars() {
    let encode = |code, modifiers, protocol| {
        encode_key_with_modes(&KeyEvent::new(code, modifiers), b"\x1b\r", false, protocol)
    };

    assert_eq!(
        encode(KeyCode::Esc, KeyModifiers::NONE, KeyboardProtocol::Legacy),
        Some(vec![0x1b])
    );
    for protocol in [
        KeyboardProtocol::Kitty {
            flags: KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES,
        },
        KeyboardProtocol::Kitty {
            flags: KittyKeyboardFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES,
        },
    ] {
        assert_eq!(
            encode(KeyCode::Esc, KeyModifiers::NONE, protocol),
            Some(b"\x1b[27u".to_vec())
        );
        assert_eq!(
            encode(KeyCode::Esc, KeyModifiers::ALT, protocol),
            Some(b"\x1b[27;3u".to_vec())
        );
        assert_eq!(
            encode(KeyCode::Char('a'), KeyModifiers::SUPER, protocol),
            Some(b"\x1b[97;9u".to_vec())
        );
    }
    assert_eq!(
        encode(KeyCode::Esc, KeyModifiers::ALT, KeyboardProtocol::Legacy),
        Some(vec![0x1b, 0x1b])
    );
    assert_eq!(
        encode(
            KeyCode::Char('a'),
            KeyModifiers::SUPER,
            KeyboardProtocol::Legacy
        ),
        Some(b"a".to_vec())
    );
}

#[test]
fn windows_shifted_punctuation_is_excluded_from_csi_u_without_key_identity() {
    let alt_shift = KeyModifiers::ALT | KeyModifiers::SHIFT;
    assert!(!modified_char_has_canonical_identity('?', alt_shift, true));
    assert!(!modified_char_has_canonical_identity('/', alt_shift, true));
    assert!(!modified_char_has_canonical_identity('€', alt_shift, true));
    assert!(modified_char_has_canonical_identity('A', alt_shift, true));
    assert!(modified_char_has_canonical_identity('?', alt_shift, false));
}

#[test]
fn windows_modified_space_preserves_canonical_identity() {
    let modifiers = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
    assert!(modified_char_has_canonical_identity(' ', modifiers, true));
    let key = KeyEvent::new(KeyCode::Char(' '), modifiers);
    for (disambiguate, report_all) in [(true, false), (false, true)] {
        assert!(kitty_key_supports_event_types(
            &key,
            disambiguate,
            report_all,
            true,
            false,
            false,
            true,
        ));
    }
}

#[test]
fn control_slash_reaches_nested_tuis_across_terminal_encodings() {
    let encode = |character, disambiguate| {
        encode_key(
            &KeyEvent::new(KeyCode::Char(character), KeyModifiers::CONTROL),
            b"\x1b\r",
            false,
            disambiguate,
        )
    };

    assert_eq!(encode('/', false), Some(vec![0x1f]));
    assert_eq!(
        encode('7', false),
        Some(vec![0x1f]),
        "crossterm decodes the legacy 0x1f byte as Ctrl+7"
    );
    assert_eq!(encode('_', false), Some(vec![0x1f]));

    assert_eq!(encode('/', true), Some(b"\x1b[47;5u".to_vec()));
    assert_eq!(
        encode('7', true),
        Some(b"\x1b[47;5u".to_vec()),
        "a legacy Ctrl+/ alias regains slash identity for a nested CSI-u client"
    );
    assert_eq!(encode('_', true), Some(b"\x1b[95;5u".to_vec()));
}

#[test]
fn control_characters_use_full_csi_u_only_after_negotiation() {
    let encode = |character, disambiguate| {
        encode_key(
            &KeyEvent::new(KeyCode::Char(character), KeyModifiers::CONTROL),
            b"\x1b\r",
            false,
            disambiguate,
        )
    };

    // Legacy mode retains traditional control bytes and cannot represent
    // the remaining chords without losing their Ctrl modifier.
    assert_eq!(encode('a', false), Some(vec![0x01]));
    assert_eq!(encode('[', false), Some(vec![0x1b]));
    for character in [';', '\'', ',', '.', '-', '=', '`', '1', '8', '€'] {
        assert_eq!(
            encode(character, false),
            None,
            "Ctrl+{character} has no legacy representation"
        );
    }

    // After the nested application opts in, every Ctrl+character chord is
    // encoded consistently as CSI-u, including those with legacy bytes.
    for character in ['a', '[', ';', '\'', ',', '.', '-', '=', '`', '1', '8', '€'] {
        assert_eq!(
            encode(character, true),
            Some(format!("\x1b[{};5u", character as u32).into_bytes()),
            "Ctrl+{character} should use negotiated CSI-u"
        );
    }
    // Shifted Unicode letters use their unshifted, single-codepoint form
    // once CSI-u is negotiated. Legacy mode remains unable to represent
    // this chord and therefore keeps its previous no-output behavior.
    let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
    let unicode = |disambiguate| {
        encode_key(
            &KeyEvent::new(KeyCode::Char('É'), ctrl_shift),
            b"\x1b\r",
            false,
            disambiguate,
        )
    };
    assert_eq!(unicode(false), None);
    assert_eq!(
        unicode(true),
        Some(format!("\x1b[{};6u", 'é' as u32).into_bytes())
    );
}

/// `Ctrl+Shift+<letter>` must survive the trip to a nested TUI. The legacy
/// fold `to_ascii_uppercase() & 0x1f` is caseless, so it maps Ctrl+Shift+P
/// and Ctrl+P onto the same 0x10 and an agent binding the shifted chord
/// silently gets the unshifted action instead.
#[test]
fn control_shift_letters_reach_nested_tuis_distinctly() {
    let encode = |character, modifiers, disambiguate| {
        encode_key(
            &KeyEvent::new(KeyCode::Char(character), modifiers),
            b"\x1b\r",
            false,
            disambiguate,
        )
    };
    let ctrl = KeyModifiers::CONTROL;
    let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;

    // Legacy encoding cannot separate them; this is the collapse itself.
    assert_eq!(encode('p', ctrl, false), Some(vec![0x10]));
    assert_eq!(encode('p', ctrl_shift, false), Some(vec![0x10]));

    // A CSI-u client gets full negotiated encoding for both chords. The
    // codepoint stays lowercase `p` and Shift rides in the modifier param:
    // 5 = ctrl, 6 = ctrl+shift.
    assert_eq!(encode('p', ctrl, true), Some(b"\x1b[112;5u".to_vec()));
    assert_eq!(encode('p', ctrl_shift, true), Some(b"\x1b[112;6u".to_vec()));
    assert_ne!(encode('p', ctrl, true), encode('p', ctrl_shift, true));

    // Crossterm may report the shifted press as uppercase; it must still
    // report 112, never 80, or the ambiguity returns.
    assert_eq!(encode('P', ctrl_shift, true), Some(b"\x1b[112;6u".to_vec()));

    // Plain typing and Shift-only capitals remain untouched by the
    // negotiated Ctrl encoding.
    assert_eq!(encode('a', ctrl, true), Some(b"\x1b[97;5u".to_vec()));
    assert_eq!(encode('A', KeyModifiers::SHIFT, true), Some(b"A".to_vec()));
    assert_eq!(encode('a', KeyModifiers::NONE, true), Some(b"a".to_vec()));
}

#[test]
fn navigation_keys_preserve_modifiers_for_nested_prompt_editors() {
    let key =
        |code, modifiers| encode_key(&KeyEvent::new(code, modifiers), b"\x1b\r", false, false);

    // The existing unmodified sequences stay byte-for-byte compatible.
    assert_eq!(
        key(KeyCode::Left, KeyModifiers::NONE),
        Some(b"\x1b[D".to_vec())
    );
    assert_eq!(
        key(KeyCode::Home, KeyModifiers::NONE),
        Some(b"\x1b[H".to_vec())
    );
    assert_eq!(
        key(KeyCode::End, KeyModifiers::NONE),
        Some(b"\x1b[F".to_vec())
    );

    // Windows reports these modifiers on native arrow-key records. Xterm
    // parameters let ConPTY and nested TUIs reconstruct the original chord.
    assert_eq!(
        key(KeyCode::Left, KeyModifiers::ALT),
        Some(b"\x1b[1;3D".to_vec())
    );
    assert_eq!(
        key(KeyCode::Right, KeyModifiers::CONTROL),
        Some(b"\x1b[1;5C".to_vec())
    );
    assert_eq!(
        key(KeyCode::Home, KeyModifiers::SHIFT),
        Some(b"\x1b[1;2H".to_vec())
    );
    assert_eq!(
        key(KeyCode::End, KeyModifiers::ALT | KeyModifiers::CONTROL),
        Some(b"\x1b[1;7F".to_vec())
    );

    // Command/Super is available through terminals that speak the Kitty
    // keyboard protocol and must not silently degrade into a plain arrow.
    assert_eq!(
        key(KeyCode::Left, KeyModifiers::SUPER),
        Some(b"\x1b[1;9D".to_vec())
    );
}

#[test]
fn application_cursor_mode_uses_ss3_cursor_keys() {
    // When the pane enabled DECCKM (`ESC[?1h`), unmodified cursor keys go out
    // as SS3 (`ESC O <letter>`) — the bytes a real terminal sends once the
    // app turned the mode on. `less` is strict about this and ignores CSI.
    let app = |code, modifiers| encode_key(&KeyEvent::new(code, modifiers), b"\x1b\r", true, false);
    assert_eq!(
        app(KeyCode::Up, KeyModifiers::NONE),
        Some(b"\x1bOA".to_vec())
    );
    assert_eq!(
        app(KeyCode::Down, KeyModifiers::NONE),
        Some(b"\x1bOB".to_vec())
    );
    assert_eq!(
        app(KeyCode::Left, KeyModifiers::NONE),
        Some(b"\x1bOD".to_vec())
    );
    assert_eq!(
        app(KeyCode::Right, KeyModifiers::NONE),
        Some(b"\x1bOC".to_vec())
    );
    assert_eq!(
        app(KeyCode::Home, KeyModifiers::NONE),
        Some(b"\x1bOH".to_vec())
    );
    assert_eq!(
        app(KeyCode::End, KeyModifiers::NONE),
        Some(b"\x1bOF".to_vec())
    );
    // SS3 carries no modifier parameter, so a modified cursor key keeps the
    // CSI `1;<mod>` form even in application cursor mode.
    assert_eq!(
        app(KeyCode::Up, KeyModifiers::SHIFT),
        Some(b"\x1b[1;2A".to_vec())
    );
    assert_eq!(
        app(KeyCode::Home, KeyModifiers::CONTROL),
        Some(b"\x1b[1;5H".to_vec())
    );
}

#[test]
fn tilde_navigation_keys_preserve_modifiers() {
    let key =
        |code, modifiers| encode_key(&KeyEvent::new(code, modifiers), b"\x1b\r", false, false);
    assert_eq!(
        key(KeyCode::Delete, KeyModifiers::NONE),
        Some(b"\x1b[3~".to_vec())
    );
    assert_eq!(
        key(KeyCode::PageUp, KeyModifiers::CONTROL),
        Some(b"\x1b[5;5~".to_vec())
    );
    assert_eq!(
        key(KeyCode::Insert, KeyModifiers::SHIFT | KeyModifiers::ALT),
        Some(b"\x1b[2;4~".to_vec())
    );
}

#[test]
fn function_keys_encode_to_tilde_codes() {
    let key = |n, modifiers| {
        encode_key(
            &KeyEvent::new(KeyCode::F(n), modifiers),
            b"\x1b\r",
            false,
            false,
        )
    };
    // F1–F4 and F5–F12 carry the standard xterm CSI-tilde codes.
    assert_eq!(key(1, KeyModifiers::NONE), Some(b"\x1b[11~".to_vec()));
    assert_eq!(key(4, KeyModifiers::NONE), Some(b"\x1b[14~".to_vec()));
    assert_eq!(key(5, KeyModifiers::NONE), Some(b"\x1b[15~".to_vec()));
    assert_eq!(key(10, KeyModifiers::NONE), Some(b"\x1b[21~".to_vec()));
    assert_eq!(key(12, KeyModifiers::NONE), Some(b"\x1b[24~".to_vec()));
    // Extended function keys continue the same tilde-code numbering.
    assert_eq!(key(15, KeyModifiers::NONE), Some(b"\x1b[28~".to_vec()));
    assert_eq!(key(20, KeyModifiers::NONE), Some(b"\x1b[34~".to_vec()));
    // Modifiers ride in the `;mod` parameter like every other tilde key.
    assert_eq!(key(10, KeyModifiers::SHIFT), Some(b"\x1b[21;2~".to_vec()));
    assert_eq!(key(6, KeyModifiers::CONTROL), Some(b"\x1b[17;5~".to_vec()));
    // Keys past the recognized range are dropped rather than guessed at.
    assert_eq!(key(21, KeyModifiers::NONE), None);
}

#[test]
fn sgr_wheel_encodes_button_and_coords() {
    // Each physical wheel event produces exactly one complete report.
    // Fullscreen TUIs may reject multiple reports coalesced into one read.
    // Wheel up = button 64, down = 65; coords are 1-based, pane-local.
    assert_eq!(mouse_wheel_seq(true, 5, 3, true), b"\x1b[<64;5;3M".to_vec());
    assert_eq!(
        mouse_wheel_seq(false, 12, 40, true),
        b"\x1b[<65;12;40M".to_vec()
    );
}

#[test]
fn button_seq_encodes_press_drag_and_release() {
    // SGR press/drag/release: drag adds +32 to the code, release ends in `m`.
    assert_eq!(
        mouse_button_seq(0, MouseSeq::Press, 5, 3, true),
        b"\x1b[<0;5;3M".to_vec()
    );
    assert_eq!(
        mouse_button_seq(0, MouseSeq::Drag, 6, 3, true),
        b"\x1b[<32;6;3M".to_vec()
    );
    assert_eq!(
        mouse_button_seq(0, MouseSeq::Release, 6, 3, true),
        b"\x1b[<0;6;3m".to_vec()
    );
    // Middle button is code 1.
    assert_eq!(
        mouse_button_seq(1, MouseSeq::Press, 1, 1, true),
        b"\x1b[<1;1;1M".to_vec()
    );
    // Legacy X10: release is button 3; bytes are offset by 32 and capped.
    assert_eq!(
        mouse_button_seq(0, MouseSeq::Press, 1, 1, false),
        vec![0x1b, b'[', b'M', 32, 33, 33]
    );
    assert_eq!(
        mouse_button_seq(0, MouseSeq::Release, 1, 1, false),
        vec![0x1b, b'[', b'M', 35, 33, 33]
    );
    // Modifier bits ride on the code (Ctrl = +16) and survive an X10 release.
    assert_eq!(
        mouse_button_seq(16, MouseSeq::Press, 1, 1, true),
        b"\x1b[<16;1;1M".to_vec()
    );
    assert_eq!(
        mouse_button_seq(16, MouseSeq::Release, 1, 1, false),
        vec![0x1b, b'[', b'M', 32 + 19, 33, 33]
    );
    // Hover motion (1003): no button held = code 3, +32 while moving.
    assert_eq!(
        mouse_button_seq(3, MouseSeq::Drag, 2, 2, true),
        b"\x1b[<35;2;2M".to_vec()
    );
}

#[test]
fn any_motion_hover_keeps_its_exact_forwarded_bytes() {
    use crate::terminal::pty::MouseModes;
    use ratatui::crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};

    let event = MouseEvent {
        kind: MouseEventKind::Moved,
        column: 14,
        row: 9,
        modifiers: KeyModifiers::CONTROL,
    };
    let content = Rect::new(10, 5, 40, 20);
    let mode = MouseModes {
        report: true,
        drag: true,
        motion: true,
        sgr: true,
        alternate_scroll: false,
    };

    assert_eq!(
        hover_motion_seq(&event, content, mode),
        Some(b"\x1b[<51;5;5M".to_vec()),
        "1003 hover keeps code 3, Ctrl +16, motion +32, and pane-local coordinates"
    );
    assert_eq!(
        hover_motion_seq(
            &event,
            content,
            MouseModes {
                motion: false,
                ..mode
            }
        ),
        None,
        "1002 drag tracking alone does not receive buttonless hover"
    );
}

#[test]
fn modifier_bits_follow_the_xterm_convention() {
    use ratatui::crossterm::event::KeyModifiers;
    assert_eq!(mouse_mod_bits(KeyModifiers::NONE), 0);
    assert_eq!(mouse_mod_bits(KeyModifiers::SHIFT), 4);
    assert_eq!(mouse_mod_bits(KeyModifiers::ALT), 8);
    assert_eq!(mouse_mod_bits(KeyModifiers::CONTROL), 16);
    assert_eq!(
        mouse_mod_bits(KeyModifiers::SHIFT | KeyModifiers::CONTROL),
        20
    );
}

#[test]
fn legacy_wheel_encodes_offset_bytes_and_caps() {
    // X10: ESC [ M then 32+btn, 32+col, 32+row (each capped at 255).
    assert_eq!(
        mouse_wheel_seq(true, 1, 1, false),
        vec![0x1b, b'[', b'M', 32 + 64, 33, 33]
    );
    // Coordinates past 223 saturate so the byte never overflows.
    assert_eq!(
        mouse_wheel_seq(false, 500, 500, false),
        vec![0x1b, b'[', b'M', 32 + 65, 255, 255]
    );
}
