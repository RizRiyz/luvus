use super::*;

#[test]
fn defaults_and_aliases_resolve() {
    let m = build_keymap(&HashMap::new());
    assert_eq!(m.get("←"), Some(&Cmd::FocusLeft));
    assert_eq!(m.get("h"), Some(&Cmd::FocusLeft)); // vim alias
    assert_eq!(m.get("⇥"), Some(&Cmd::NextTab));
    assert_eq!(m.get("N"), Some(&Cmd::NewWorkspace));
    // `,` renames the tab (tmux-compatible); Settings moved to `=`.
    assert_eq!(m.get(","), Some(&Cmd::RenameTab));
    assert_eq!(m.get("="), Some(&Cmd::OpenSettings));
    assert_eq!(m.get("Enter"), Some(&Cmd::OpenCommander));
    assert_eq!(Cmd::OpenCommander.id(), "open_commander");
    assert_eq!(m.get("t"), Some(&Cmd::OpenSessions));
    assert_eq!(m.get("y"), Some(&Cmd::CopyMode));
    assert_eq!(m.get(";"), Some(&Cmd::NextPane));
    assert_eq!(m.get("["), Some(&Cmd::FocusBack));
    assert_eq!(m.get("]"), Some(&Cmd::FocusForward));
    assert_eq!(m.get("."), Some(&Cmd::NextAttention));
    assert_eq!(m.get("'"), Some(&Cmd::NextWorkingAgent));
    assert_eq!(m.get(">"), Some(&Cmd::NextDoneAgent));
    assert_eq!(m.get("`"), Some(&Cmd::PaneMenu));
    assert_eq!(m.get("M"), Some(&Cmd::Switcher));
    assert_eq!(m.get("w"), Some(&Cmd::FocusWorkspaces));
    assert_eq!(m.get("u"), Some(&Cmd::NextWorkspace));
    assert_eq!(m.get("U"), Some(&Cmd::PrevWorkspace));
    assert_eq!(m.get("a"), Some(&Cmd::ToggleAgents));
    assert_eq!(m.get("A"), Some(&Cmd::ToggleAgentScope));
    assert_eq!(m.get("+"), Some(&Cmd::SplitAuto));
    assert_eq!(m.get("T"), Some(&Cmd::TransposePane));
    // Every command is reachable by at least one default binding.
    for &c in Cmd::ALL {
        assert!(m.values().any(|v| *v == c), "{c:?} default binding");
    }
}

#[test]
fn workspace_jump_ids_are_stable_and_rebindable() {
    let mut overrides = HashMap::new();
    let defaults = ["!", "@", "#", "$", "%", "^", "&", "*", "("];
    for (position, default) in (1..=9).zip(defaults) {
        let command = Cmd::JumpWorkspace(position);
        assert_eq!(command.id(), format!("jump_workspace_{position}"));
        assert_eq!(command.default_keys(), vec![default]);
    }

    overrides.insert("jump_workspace_4".into(), "u".into());
    assert_eq!(
        build_keymap(&overrides).get("u"),
        Some(&Cmd::JumpWorkspace(4))
    );
    assert!(!build_keymap(&overrides).contains_key("$"));

    overrides.insert("jump_workspace_4".into(), String::new());
    assert!(!build_keymap(&overrides)
        .values()
        .any(|command| *command == Cmd::JumpWorkspace(4)));
}

#[test]
fn workspace_jump_defaults_use_chord_labels_only_for_display() {
    let _env = crate::persist::test_env("workspace-jump-display-labels");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    for position in 1..=9 {
        assert_eq!(
            app.key_for(Cmd::JumpWorkspace(position)),
            format!("Shift+{position}")
        );
    }

    app.config
        .keybindings
        .insert("jump_workspace_1".into(), "u".into());
    app.config
        .keybindings
        .insert("jump_workspace_2".into(), String::new());
    assert_eq!(app.key_for(Cmd::JumpWorkspace(1)), "u");
    assert_eq!(app.key_for(Cmd::JumpWorkspace(2)), "");
}

#[test]
fn workspace_jump_uses_sidebar_order_and_preserves_target_focus() {
    let _env = crate::persist::test_env("jump-workspace-display-order");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.workspaces[0].worktree = None;
    let focus = app.layout().focus;
    for position in 2..=3 {
        app.workspaces.push(Workspace {
            id: crate::ids::public_id("workspace"),
            name: format!("workspace-{position}"),
            cwd: std::path::PathBuf::from(format!("/tmp/workspace-{position}")),
            branch: None,
            git_ahead_behind: None,
            worktree: None,
            tabs: vec![Tab::panes(TileLayout::new(focus))],
            active_tab: 0,
            pinned: position == 3,
        });
    }
    app.workspaces[2]
        .tabs
        .push(Tab::panes(TileLayout::new(focus)));
    app.workspaces[2].active_tab = 1;

    assert_eq!(
        app.workspace_display_order(),
        vec![(2, false), (0, false), (1, false)]
    );
    app.run_cmd(Cmd::JumpWorkspace(1));
    assert_eq!(app.active_ws, 2, "position resolves through sidebar order");
    assert_eq!(app.ws().active_tab, 1, "target active tab is preserved");
    assert_eq!(
        app.layout().focus,
        focus,
        "target focused pane is preserved"
    );

    app.run_cmd(Cmd::JumpWorkspace(9));
    assert_eq!(app.active_ws, 2, "an unavailable position is a no-op");
    app.run_cmd(Cmd::JumpWorkspace(0));
    assert_eq!(app.active_ws, 2, "position zero is a no-op");
    app.run_cmd(Cmd::JumpWorkspace(10));
    assert_eq!(app.active_ws, 2, "an unsupported position is a no-op");
}

#[test]
fn open_sessions_command_opens_the_named_session_menu() {
    let _env = crate::persist::test_env("open-sessions-key");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.server_mode = true;

    app.run_cmd(Cmd::OpenSessions);

    assert!(app.named_session_menu.is_some());
}

#[test]
fn legacy_switcher_override_does_not_mask_mission() {
    let mut config = crate::config::Config {
        version: 1,
        ..Default::default()
    };
    config.keybindings.insert("switcher".into(), "m".into());

    let config = crate::config::normalize_config(config);
    let map = build_keymap(&config.keybindings);
    assert_eq!(map.get("m"), Some(&Cmd::OpenMission));
    assert_eq!(map.get("M"), Some(&Cmd::Switcher));
}

#[test]
fn legacy_m_and_uppercase_m_collisions_keep_both_entrypoints_usable() {
    for occupied in ["m", "M"] {
        let mut config = crate::config::Config {
            version: 1,
            ..Default::default()
        };
        config
            .keybindings
            .insert("open_git".into(), occupied.into());

        let config = crate::config::normalize_config(config);
        let map = build_keymap(&config.keybindings);
        assert_eq!(map.get("m"), Some(&Cmd::OpenMission));
        assert_eq!(map.get("M"), Some(&Cmd::Switcher));
    }
}

#[test]
fn rebind_moves_the_key() {
    let mut o = HashMap::new();
    o.insert(Cmd::NewTab.id().to_string(), "t".to_string());
    let m = build_keymap(&o);
    assert_eq!(m.get("t"), Some(&Cmd::NewTab));
    assert_ne!(m.get("c"), Some(&Cmd::NewTab)); // old default freed
}

#[test]
fn copy_mode_binding_is_editable_like_every_other_prefix_command() {
    let _env = crate::persist::test_env("copy-mode-rebind");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    assert_eq!(app.key_for(Cmd::CopyMode), "y");
    app.rebind(Cmd::CopyMode, "t".into());
    assert_eq!(app.key_for(Cmd::CopyMode), "t");
    assert_eq!(app.keymap.get("t"), Some(&Cmd::CopyMode));

    app.reset_binding(Cmd::CopyMode);
    assert_eq!(app.key_for(Cmd::CopyMode), "y");
    assert_eq!(app.keymap.get("y"), Some(&Cmd::CopyMode));
}

#[test]
fn rebinding_a_command_replaces_only_its_own_keys() {
    // Overriding FocusLeft to `g` drops its default set (← and h) and binds g.
    let mut o = HashMap::new();
    o.insert(Cmd::FocusLeft.id().to_string(), "g".to_string());
    let m = build_keymap(&o);
    assert_eq!(m.get("g"), Some(&Cmd::FocusLeft));
    assert_eq!(m.get("←"), None, "old primary freed");
    assert_eq!(m.get("h"), None, "old alias freed too");
    // Other commands' aliases are untouched.
    assert_eq!(m.get("j"), Some(&Cmd::FocusDown));
}

#[test]
fn prefix_parse_accepts_safe_function_keys_and_modified_characters() {
    assert_eq!(PrefixSpec::parse("ctrl+space"), Some(PrefixSpec::default()));
    assert_eq!(PrefixSpec::parse("control+b").unwrap().spec(), "ctrl+b");
    assert_eq!(PrefixSpec::parse("f12").unwrap().label(), "F12");
    assert_eq!(PrefixSpec::parse("shift+f12").unwrap().label(), "Shift+F12");
    assert_eq!(PrefixSpec::parse("option+\\").unwrap().spec(), "alt+\\");
    assert_eq!(PrefixSpec::parse("ctrl+plus").unwrap().label(), "Ctrl++");
    // Bare text and Shift-only text are rejected so they cannot swallow typing.
    assert_eq!(PrefixSpec::parse("b"), None);
    assert_eq!(PrefixSpec::parse("space"), None);
    assert_eq!(PrefixSpec::parse("shift+b"), None);
    assert_eq!(PrefixSpec::parse("f13"), None);
    assert_eq!(PrefixSpec::parse("nonsense"), None);
}

#[test]
fn prefix_matches_the_exact_configured_chord() {
    let ctrl = KeyModifiers::CONTROL;
    // Ctrl+Space accepts all three terminal encodings.
    let sp = PrefixSpec::default();
    assert!(sp.matches(&KeyEvent::new(KeyCode::Char(' '), ctrl)));
    assert!(sp.matches(&KeyEvent::new(KeyCode::Char('@'), ctrl)));
    assert!(sp.matches(&KeyEvent::new(KeyCode::Null, KeyModifiers::NONE)));
    assert!(!sp.matches(&KeyEvent::new(KeyCode::Char(' '), ctrl | KeyModifiers::ALT)));
    assert!(!sp.matches(&KeyEvent::new(KeyCode::Char('b'), ctrl)));

    let cb = PrefixSpec::parse("ctrl+b").unwrap();
    assert!(cb.matches(&KeyEvent::new(KeyCode::Char('b'), ctrl)));
    assert!(!cb.matches(&KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE)));
    assert!(!cb.matches(&KeyEvent::new(
        KeyCode::Char('b'),
        ctrl | KeyModifiers::SHIFT
    )));

    assert_eq!(PrefixSpec::parse("ctrl+shift+b"), None);

    let shifted = PrefixSpec::parse("shift+f12").unwrap();
    assert!(shifted.matches(&KeyEvent::new(KeyCode::F(12), KeyModifiers::SHIFT)));
    assert!(!shifted.matches(&KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE)));

    let f12 = PrefixSpec::parse("f12").unwrap();
    assert!(f12.matches(&KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE)));
    assert!(!f12.matches(&KeyEvent::new(KeyCode::F(12), KeyModifiers::SHIFT)));
    assert_eq!(
        f12.key_event(),
        KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE)
    );
}

#[test]
fn direct_bindings_parse_semantic_modified_keys_only() {
    let alt = KeyModifiers::ALT;
    let right = DirectKeySpec::parse("alt+right").unwrap();
    assert_eq!(right.label(), "Alt+Right");
    assert!(!right.is_reserved_by(&PrefixSpec::parse("ctrl+space").unwrap()));
    assert!(right.matches(&KeyEvent::new(KeyCode::Right, alt)));
    assert!(!right.matches(&KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)));
    assert!(!right.matches(&KeyEvent::new(KeyCode::Left, alt)));

    assert_eq!(
        DirectKeySpec::parse("shift+ctrl+pagedown").unwrap().label(),
        "Ctrl+Shift+PageDown"
    );
    assert!(DirectKeySpec::parse("ctrl+alt+left").is_some());
    assert!(DirectKeySpec::parse("shift+f12").is_some());
    assert!(DirectKeySpec::parse("alt+space").is_some());
    assert_eq!(DirectKeySpec::parse("right"), None);
    assert_eq!(DirectKeySpec::parse("shift+x"), None);
    assert_eq!(DirectKeySpec::parse("\x1b[1;3C"), None);

    let ctrl_space = DirectKeySpec::parse("ctrl+space").unwrap();
    assert!(ctrl_space.is_reserved_by(&PrefixSpec::parse("ctrl+space").unwrap()));
    assert!(ctrl_space.is_reserved_by(&PrefixSpec::parse("ctrl+@").unwrap()));
    assert!(DirectKeySpec::parse("ctrl+@")
        .unwrap()
        .is_reserved_by(&PrefixSpec::parse("ctrl+space").unwrap()));
    assert!(ctrl_space.matches(&KeyEvent::new(KeyCode::Null, KeyModifiers::NONE)));
    assert!(ctrl_space.matches(&KeyEvent::new(KeyCode::Null, KeyModifiers::CONTROL)));
    assert!(ctrl_space.matches(&KeyEvent::new(KeyCode::Char('@'), KeyModifiers::CONTROL)));
    assert!(ctrl_space.matches(&KeyEvent::new(
        KeyCode::Char('@'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT
    )));
    assert!(!ctrl_space.matches(&KeyEvent::new(KeyCode::Char('@'), KeyModifiers::SHIFT)));
    assert!(!ctrl_space.matches(&KeyEvent::new(
        KeyCode::Char(' '),
        KeyModifiers::CONTROL | KeyModifiers::SUPER
    )));
}

#[test]
fn direct_bindings_are_opt_in_and_resolve_command_collisions() {
    assert!(build_direct_keymap(&HashMap::new()).is_empty());

    let mut configured = HashMap::new();
    configured.insert(Cmd::PrevTab.id().to_string(), "alt+left".to_string());
    configured.insert(Cmd::NextTab.id().to_string(), "alt+right".to_string());
    let bindings = build_direct_keymap(&configured);
    assert_eq!(
        direct_command(&bindings, &KeyEvent::new(KeyCode::Left, KeyModifiers::ALT)),
        Some(Cmd::PrevTab)
    );
    assert_eq!(
        direct_command(&bindings, &KeyEvent::new(KeyCode::Right, KeyModifiers::ALT)),
        Some(Cmd::NextTab)
    );

    configured.insert(Cmd::PrevTab.id().to_string(), "alt+right".to_string());
    let bindings = build_direct_keymap(&configured);
    assert_eq!(
        direct_command(&bindings, &KeyEvent::new(KeyCode::Right, KeyModifiers::ALT)),
        Some(Cmd::PrevTab),
        "the later command in the stable command list owns a duplicate chord"
    );
}

#[test]
fn focus_navigation_commands_support_direct_bindings() {
    let mut configured = HashMap::new();
    configured.insert(Cmd::FocusBack.id().into(), "alt+[".into());
    configured.insert(Cmd::FocusForward.id().into(), "alt+]".into());
    configured.insert(Cmd::NextDoneAgent.id().into(), "alt+d".into());

    let bindings = build_direct_keymap(&configured);
    assert_eq!(
        direct_command(
            &bindings,
            &KeyEvent::new(KeyCode::Char('['), KeyModifiers::ALT)
        ),
        Some(Cmd::FocusBack)
    );
    assert_eq!(
        direct_command(
            &bindings,
            &KeyEvent::new(KeyCode::Char(']'), KeyModifiers::ALT)
        ),
        Some(Cmd::FocusForward)
    );
    assert_eq!(
        direct_command(
            &bindings,
            &KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT)
        ),
        Some(Cmd::NextDoneAgent)
    );
}

#[test]
fn direct_alt_arrows_switch_tabs_without_changing_prefix_bindings() {
    let _env = crate::persist::test_env("direct-alt-tab-switch");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.run_cmd(Cmd::NewTab);
    app.run_cmd(Cmd::NewTab);
    assert_eq!(app.ws().active_tab, 2);

    app.config
        .direct_keybindings
        .insert(Cmd::PrevTab.id().into(), "alt+left".into());
    app.config
        .direct_keybindings
        .insert(Cmd::NextTab.id().into(), "alt+right".into());
    app.direct_keymap = build_direct_keymap(&app.config.direct_keybindings);

    assert!(app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Left,
        KeyModifiers::ALT,
    ))));
    assert_eq!(app.ws().active_tab, 1);
    assert!(app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Right,
        KeyModifiers::ALT,
    ))));
    assert_eq!(app.ws().active_tab, 2);

    app.direct_keymap.clear();
    assert!(!app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Left,
        KeyModifiers::ALT,
    ))));
    assert_eq!(
        app.ws().active_tab,
        2,
        "unbound Alt+Left returns to the pane"
    );
}

#[test]
fn configured_prefix_takes_precedence_over_a_direct_collision() {
    let _env = crate::persist::test_env("direct-prefix-precedence");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.run_cmd(Cmd::NewTab);
    let active = app.ws().active_tab;
    app.config
        .direct_keybindings
        .insert(Cmd::PrevTab.id().into(), "ctrl+space".into());
    app.direct_keymap = build_direct_keymap(&app.config.direct_keybindings);

    assert!(app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char(' '),
        KeyModifiers::CONTROL,
    ))));
    assert_eq!(app.mode, Mode::Prefix);
    assert_eq!(app.ws().active_tab, active);
}

#[test]
fn direct_shortcuts_remain_global_over_focused_surfaces() {
    let _env = crate::persist::test_env("direct-global-surfaces");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.run_cmd(Cmd::NewTab);
    app.config
        .direct_keybindings
        .insert(Cmd::PrevTab.id().into(), "alt+left".into());
    app.direct_keymap = build_direct_keymap(&app.config.direct_keybindings);

    app.files_focused = true;
    assert!(app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Left,
        KeyModifiers::ALT,
    ))));
    assert_eq!(
        app.ws().active_tab,
        0,
        "FILES does not consume the shortcut"
    );

    app.files_focused = false;
    app.open_mission_control(0);
    assert!(app.active_is_mission());
    assert!(app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Left,
        KeyModifiers::ALT,
    ))));
    assert!(
        !app.active_is_mission(),
        "dashboard input does not consume the shortcut"
    );
}

#[test]
fn apply_tmux_preset_sets_prefix_and_split_keys() {
    let _env = crate::persist::test_env("tmux-preset");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.apply_preset("function"));
    assert_eq!(app.prefix, PrefixSpec::parse("f12").unwrap());
    assert_eq!(app.current_preset(), Some(1));

    assert!(app.apply_preset("tmux"));
    assert_eq!(app.prefix, PrefixSpec::parse("ctrl+b").unwrap());
    assert_eq!(app.keymap.get("%"), Some(&Cmd::SplitRight));
    assert_eq!(app.keymap.get("\""), Some(&Cmd::SplitDown));
    // tmux pane/window/session keys map onto luvus's commands.
    assert_eq!(app.keymap.get("o"), Some(&Cmd::NextPane));
    assert_eq!(app.keymap.get(","), Some(&Cmd::RenameTab));
    assert_eq!(app.keymap.get(")"), Some(&Cmd::NextWorkspace));
    assert_eq!(app.keymap.get("("), Some(&Cmd::PrevWorkspace));
    assert!(app.key_for(Cmd::FocusWorkspaces).is_empty());
    assert!(app.key_for(Cmd::JumpWorkspace(5)).is_empty());
    assert!(app.key_for(Cmd::JumpWorkspace(9)).is_empty());
    assert!(!app
        .keymap
        .values()
        .any(|command| matches!(command, Cmd::JumpWorkspace(5 | 9))));
    // The default split keys are gone under the preset.
    assert_ne!(app.keymap.get("v"), Some(&Cmd::SplitRight));
    // `default` restores luvus's own prefix and keys.
    assert!(app.apply_preset("default"));
    assert_eq!(app.prefix, PrefixSpec::default());
    assert_eq!(app.keymap.get("v"), Some(&Cmd::SplitRight));
    assert!(!app.apply_preset("bogus"));
}

#[test]
fn set_prefix_accepts_function_keys_but_rejects_plain_text() {
    let _env = crate::persist::test_env("set-prefix");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.set_prefix("f12"));
    assert_eq!(app.prefix, PrefixSpec::parse("f12").unwrap());
    assert_eq!(app.config.prefix, "f12");
    // A plain text spec is refused and the previous prefix is kept.
    assert!(!app.set_prefix("x"));
    assert_eq!(app.prefix, PrefixSpec::parse("f12").unwrap());
}

#[test]
fn prefix_question_opens_scrollable_help_and_other_keys_close() {
    use crate::event::AppEvent;
    use ratatui::crossterm::event::KeyModifiers;
    let prefix = || AppEvent::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
    let ch = |c| AppEvent::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(!app.help_open);
    app.handle_event(prefix());
    app.handle_event(ch('?')); // Ctrl+Space ? opens the cheat-sheet
    assert!(app.help_open, "? opened the help overlay");
    app.handle_event(ch('j'));
    assert!(app.help_open, "navigation keeps the overlay open");
    assert_eq!(app.help_scroll, 1);
    app.help_scroll_max = 40;
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::End,
        KeyModifiers::NONE,
    )));
    assert_eq!(app.help_scroll, 40);
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Up,
        KeyModifiers::NONE,
    )));
    assert_eq!(app.help_scroll, 39, "up moves away from the bottom");
    app.handle_event(ch('x')); // a non-navigation key dismisses it (and is swallowed)
    assert!(!app.help_open, "next key closed the overlay");
    // The swallowed key must not have acted (e.g. closed a pane).
    assert_eq!(app.panes.len(), 1);
}

#[test]
fn command_works_as_both_two_step_and_held_chord() {
    let _env = crate::persist::test_env("two-step-chord");
    use crate::event::AppEvent;
    use ratatui::crossterm::event::KeyModifiers;
    let prefix = || AppEvent::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
    let key = |c, m| AppEvent::Key(KeyEvent::new(KeyCode::Char(c), m));

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let tabs = app.ws().tabs.len();

    // Two-step: Ctrl+Space, release, then plain `c`.
    app.handle_event(prefix());
    app.handle_event(key('c', KeyModifiers::NONE));
    assert_eq!(app.ws().tabs.len(), tabs + 1, "two-step prefix opens a tab");

    // Held chord: Ctrl+Space then Ctrl+c (Ctrl never released).
    app.handle_event(prefix());
    app.handle_event(key('c', KeyModifiers::CONTROL));
    assert_eq!(app.ws().tabs.len(), tabs + 2, "held chord opens a tab too");

    // The same held-chord works for `v` (split): Ctrl+Space+Ctrl+v.
    let panes = app.layout().len();
    app.handle_event(prefix());
    app.handle_event(key('v', KeyModifiers::CONTROL));
    assert_eq!(
        app.layout().len(),
        panes + 1,
        "Ctrl+Space+v splits the pane"
    );
}

#[test]
fn status_bar_shows_search_and_the_live_prefix() {
    use ratatui::{backend::TestBackend, Terminal};
    let _env = crate::persist::test_env("status-prefix-hint");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 24, tx).unwrap();

    let screen = |app: &mut App| -> String {
        let mut term = Terminal::new(TestBackend::new(120, 24)).unwrap();
        term.draw(|f| crate::ui::render(f, app)).unwrap();
        term.backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect::<Vec<_>>()
            .join("")
    };

    // Normal mode shows the live prefix chord (default Ctrl+Space).
    assert!(
        screen(&mut app).contains("Ctrl+Space"),
        "default prefix shown"
    );

    // Enter prefix mode: the hint bar includes the search key `/`.
    app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
        KeyCode::Char(' '),
        KeyModifiers::CONTROL,
    )));
    let bar = screen(&mut app);
    assert!(
        bar.contains('/'),
        "prefix hint bar shows the `/` search key"
    );

    // Back in normal mode, after switching to Ctrl+b the readout reflects it.
    app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
        KeyCode::Esc,
        KeyModifiers::NONE,
    )));
    assert!(app.set_prefix("ctrl+b"));
    assert!(
        screen(&mut app).contains("Ctrl+B"),
        "status bar reflects the custom prefix"
    );
}

#[test]
fn a_custom_prefix_drives_command_mode() {
    let _env = crate::persist::test_env("custom-prefix");
    use crate::event::AppEvent;
    let key = |c, m| AppEvent::Key(KeyEvent::new(KeyCode::Char(c), m));

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    // Switch the prefix to Ctrl+b (the tmux chord).
    assert!(app.set_prefix("ctrl+b"));
    let tabs = app.ws().tabs.len();

    // Ctrl+b then `c` opens a tab through the configured prefix.
    app.handle_event(key('b', KeyModifiers::CONTROL));
    app.handle_event(key('c', KeyModifiers::NONE));
    assert_eq!(app.ws().tabs.len(), tabs + 1, "Ctrl+b prefix works");

    // The old Ctrl+Space is no longer the prefix: `c` after it does nothing.
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('c', KeyModifiers::NONE));
    assert_eq!(
        app.ws().tabs.len(),
        tabs + 1,
        "Ctrl+Space no longer opens command mode"
    );
}

#[test]
fn function_key_prefix_drives_command_mode() {
    let _env = crate::persist::test_env("function-prefix");
    use crate::event::AppEvent;
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.set_prefix("f12"));
    let tabs = app.ws().tabs.len();

    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::F(12),
        KeyModifiers::NONE,
    )));
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::NONE,
    )));
    assert_eq!(app.ws().tabs.len(), tabs + 1, "F12 prefix opens a tab");
}

#[test]
fn next_pane_cycles_and_rename_tab_opens_the_modal() {
    let _env = crate::persist::test_env("next-pane-rename");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    // One pane: cycling is a no-op.
    let only = app.layout().focus;
    app.run_cmd(Cmd::NextPane);
    assert_eq!(app.layout().focus, only, "single pane: no cycle");

    // Split into two, then `o` cycles focus between them and wraps.
    app.run_cmd(Cmd::SplitRight);
    let leaves = app.layout().leaves();
    assert_eq!(leaves.len(), 2);
    let start = app.layout().focus;
    app.run_cmd(Cmd::NextPane);
    let second = app.layout().focus;
    assert_ne!(second, start, "moved to the other pane");
    app.run_cmd(Cmd::NextPane);
    assert_eq!(app.layout().focus, start, "wrapped back");

    // RenameTab opens the tab-rename modal for the active tab.
    assert!(app.tab_rename.is_none());
    app.run_cmd(Cmd::RenameTab);
    assert!(app.tab_rename.is_some(), "rename tab opened the modal");
}

#[test]
fn toggle_agent_scope_command_persists_both_choices() {
    let _env = crate::persist::test_env("toggle-agent-scope-command");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(!app.agents_this_workspace);

    app.agents_scroll = 7;
    app.run_cmd(Cmd::ToggleAgentScope);
    assert!(app.agents_this_workspace);
    assert_eq!(app.agents_scroll, 0);
    app.flush_config_for_test(&_rx);
    assert!(crate::config::load().agents_this_workspace);

    app.agents_scroll = 5;
    app.run_cmd(Cmd::ToggleAgentScope);
    assert!(!app.agents_this_workspace);
    assert_eq!(app.agents_scroll, 0);
    app.flush_config_for_test(&_rx);
    assert!(!crate::config::load().agents_this_workspace);
}

#[test]
fn agents_command_focuses_the_dock_and_filter_key_persists() {
    let _env = crate::persist::test_env("focus-agents-command");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(!app.agents_active_only);

    app.agents_scroll = 7;
    app.run_cmd(Cmd::ToggleAgents);
    assert_eq!(app.sidebar_focus, Some(SidebarListFocus::Agents));
    assert!(!app.agents_active_only, "focus does not change the filter");

    app.handle_agents_key(KeyEvent::new(KeyCode::Char('F'), KeyModifiers::NONE));
    assert!(!app.agents_active_only, "Shift+F is not the state filter");
    app.handle_agents_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
    assert!(app.agents_active_only);
    assert_eq!(app.agents_scroll, 0);
    app.flush_config_for_test(&_rx);
    assert!(crate::config::load().agents_active_only);

    app.agents_scroll = 5;
    app.handle_agents_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
    assert!(!app.agents_active_only);
    assert_eq!(app.agents_scroll, 0);
    app.flush_config_for_test(&_rx);
    assert!(!crate::config::load().agents_active_only);
}

#[test]
fn sidebar_text_filter_keeps_identity_and_swallows_editing_keys() {
    let _env = crate::persist::test_env("sidebar-text-filter");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    app.config
        .direct_keybindings
        .insert("j".into(), "next_pane".into());
    app.direct_keymap = build_direct_keymap(&app.config.direct_keybindings);
    let cwd = std::env::current_dir().unwrap();
    for name in ["one", "two", "three"] {
        app.workspaces.push(Workspace {
            id: crate::ids::public_id("workspace"),
            name: name.into(),
            cwd: cwd.clone(),
            branch: Some(format!("{name}-branch")),
            git_ahead_behind: None,
            worktree: None,
            tabs: vec![Tab::panes(TileLayout::new(app.layout().focus))],
            active_tab: 0,
            pinned: false,
        });
    }
    let focused = app.layout().focus;
    app.run_cmd(Cmd::FocusWorkspaces);
    app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
        KeyCode::Char('f'),
        KeyModifiers::NONE,
    )));
    assert!(
        !app.workspace_query.editing(),
        "f is not the workspace text filter"
    );
    app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
        KeyCode::Char('\\'),
        KeyModifiers::NONE,
    )));
    assert!(app.workspace_query.editing());
    assert!(!app.workspace_search.editing());
    app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
        KeyCode::Char('j'),
        KeyModifiers::NONE,
    )));
    assert_eq!(app.workspace_query.text(), "j");
    assert_eq!(
        app.layout().focus,
        focused,
        "editing does not leak to the pane"
    );
    app.handle_event(crate::event::AppEvent::Paste("t\u{0001}hree".into()));
    assert_eq!(app.workspace_query.text(), "jthree");
    app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
        KeyCode::Char('u'),
        KeyModifiers::CONTROL,
    )));
    assert_eq!(app.workspace_query.text(), "");
    app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
        KeyCode::Char('你'),
        KeyModifiers::NONE,
    )));
    app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
        KeyCode::Backspace,
        KeyModifiers::NONE,
    )));
    for ch in ['t', 'h', 'r', 'e', 'e'] {
        app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        )));
    }
    app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert!(!app.workspace_query.editing());
    assert_eq!(app.active_ws, 0, "committing the query does not switch");
    app.handle_workspaces_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    app.workspaces[0].name = "tent".into();
    app.handle_workspaces_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    app.handle_workspaces_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.workspaces[app.active_ws].name, "three");

    app.run_cmd(Cmd::ToggleAgents);
    let mut repeat = KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE);
    repeat.kind = ratatui::crossterm::event::KeyEventKind::Repeat;
    app.handle_agents_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
    assert!(app.agents_active_only);
    app.handle_agents_key(repeat);
    assert!(app.agents_active_only, "a repeated f does not toggle again");
    app.handle_agents_key(KeyEvent::new(KeyCode::Char('\\'), KeyModifiers::NONE));
    app.handle_event(crate::event::AppEvent::Paste("f/s".into()));
    assert_eq!(app.agent_query.text(), "f/s");
    assert!(!app.agent_search.editing());
    assert!(app.sidebar_focus.is_some());
    app.handle_agents_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        app.agent_query.text(),
        "",
        "editing Esc restores the checkpoint"
    );
    assert!(app.sidebar_focus.is_some());
}

#[test]
fn slash_text_filter_does_not_capture_pty_scroll_or_prefix_search() {
    let _env = crate::persist::test_env("slash-filter-priority");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_input_sender_for_test(input_tx);
    let key = |code| crate::event::AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE));

    app.handle_event(key(KeyCode::Char('/')));
    let crate::terminal::pty::InputAction::Bytes(bytes) = input_rx.try_recv().unwrap() else {
        panic!("normal / must reach the pty");
    };
    assert_eq!(bytes, b"/");
    app.handle_event(key(KeyCode::Char('\\')));
    let crate::terminal::pty::InputAction::Bytes(bytes) = input_rx.try_recv().unwrap() else {
        panic!("normal \\ must reach the pty");
    };
    assert_eq!(bytes, b"\\");
    assert!(!app.workspace_query.editing());
    assert!(!app.workspace_search.editing());
    assert!(app.file_tree.filter.is_none());

    app.run_cmd(Cmd::FocusWorkspaces);
    let before_rows = app.filtered_workspace_rows().len();
    app.handle_event(key(KeyCode::Char('/')));
    assert!(app.workspace_search.editing());
    assert!(!app.workspace_query.editing());
    assert!(input_rx.try_recv().is_err());
    app.workspace_search.cancel_edit();
    app.handle_event(key(KeyCode::Char('\\')));
    assert!(app.workspace_query.editing());
    assert_eq!(app.filtered_workspace_rows().len(), before_rows);
    app.workspace_query.cancel_edit();
    app.sidebar_focus = None;

    app.run_cmd(Cmd::ToggleAgents);
    app.handle_event(key(KeyCode::Char('/')));
    assert!(app.agent_search.editing());
    assert!(!app.agents_active_only, "/ does not toggle All/Active");
    app.agent_search.cancel_edit();
    app.handle_event(key(KeyCode::Char('\\')));
    assert!(app.agent_query.editing());
    app.agent_query.cancel_edit();
    app.sidebar_focus = None;

    app.files_focused = true;
    app.handle_event(key(KeyCode::Char('/')));
    assert!(
        app.file_search.editing(),
        "FILES / searches and does not hide"
    );
    assert!(app.file_tree.filter.is_none());
    app.file_search.cancel_edit();
    app.handle_event(key(KeyCode::Char('\\')));
    assert!(app.file_tree.filter.is_some());
    app.file_tree.clear_filter();
    app.files_mode = crate::diff::FilesMode::Diff;
    let before = app.diff.filter;
    app.handle_event(key(KeyCode::Char('f')));
    assert_ne!(app.diff.filter, before, "DIFF f still cycles state");
    let cycled = app.diff.filter;
    app.handle_event(key(KeyCode::Char('/')));
    assert!(app.diff.list_search.editing());
    assert_eq!(app.diff.filter, cycled, "DIFF / does not cycle state");
    app.diff.list_search.cancel_edit();
    app.handle_event(key(KeyCode::Char('\\')));
    assert!(app.diff.list_query.editing());
    assert_eq!(app.diff.filter, cycled);
    app.diff.list_query.cancel_edit();
    assert!(app.file_tree.filter.is_none());
    app.files_focused = false;

    app.scroll_pane = Some(pane);
    app.handle_event(key(KeyCode::Char('/')));
    assert!(
        app.pane_search.is_some(),
        "scroll / stays pane history search"
    );
    assert!(app.search.is_none());
    app.handle_event(key(KeyCode::Char('\\')));
    assert!(
        app.pane_search.is_some(),
        "scroll \\ does not leave history search"
    );
    assert!(!app.workspace_query.editing());
    app.scroll_pane = None;
    app.pane_search = None;

    app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
        KeyCode::Char(' '),
        KeyModifiers::CONTROL,
    )));
    app.handle_event(key(KeyCode::Char('/')));
    assert!(app.search.is_some(), "prefix / stays the global finder");
    assert!(!app.workspace_query.editing());
    assert!(!app.workspace_search.editing());
    assert!(app.file_tree.filter.is_none());
}

#[test]
fn slash_searches_without_hiding_and_backslash_filters_inside_scope() {
    let _env = crate::persist::test_env("slash-search-vs-filter");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    app.workspaces[0].worktree = None;
    app.workspaces[0].name = "root".into();
    let pane = app.layout().focus;
    for name in ["beta-one", "beta-two", "gamma"] {
        app.workspaces.push(Workspace {
            id: crate::ids::public_id("workspace"),
            name: name.into(),
            cwd: std::path::PathBuf::from(format!("/{name}")),
            branch: None,
            git_ahead_behind: None,
            worktree: None,
            tabs: vec![Tab::panes(TileLayout::new(pane))],
            active_tab: 0,
            pinned: false,
        });
    }
    let total = app.filtered_workspace_rows().len();
    app.run_cmd(Cmd::FocusWorkspaces);
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    app.handle_workspaces_key(key(KeyCode::Char('\\')));
    for ch in ['b', 'e', 't', 'a'] {
        app.handle_workspaces_key(key(KeyCode::Char(ch)));
    }
    app.handle_workspaces_key(key(KeyCode::Char('n')));
    assert_eq!(
        app.workspace_query.text(),
        "betan",
        "n is text while editing"
    );
    app.handle_workspaces_key(key(KeyCode::Backspace));
    app.handle_workspaces_key(key(KeyCode::Enter));
    let filtered = app.filtered_workspace_rows();
    assert!(filtered.len() < total);
    assert!(filtered
        .iter()
        .all(|(index, _)| app.workspaces[*index].name.contains("beta")));
    app.handle_workspaces_key(key(KeyCode::Esc));
    assert!(!app.workspace_query.active());
    assert_eq!(app.filtered_workspace_rows().len(), total);

    app.handle_workspaces_key(key(KeyCode::Char('/')));
    for ch in ['b', 'e', 't', 'a'] {
        app.handle_workspaces_key(key(KeyCode::Char(ch)));
    }
    app.handle_workspaces_key(key(KeyCode::Enter));
    assert_eq!(
        app.filtered_workspace_rows().len(),
        total,
        "search keeps every row"
    );
    let selected = app.workspace_selected_id.clone().unwrap();
    let selected_name = app
        .workspaces
        .iter()
        .find(|workspace| workspace.id == selected)
        .unwrap()
        .name
        .clone();
    assert!(selected_name.contains("beta"), "{selected_name}");
    app.handle_workspaces_key(key(KeyCode::Char('n')));
    let next = app.workspace_selected_id.clone().unwrap();
    assert_ne!(next, selected);
    app.handle_workspaces_key(key(KeyCode::Char('n')));
    assert_eq!(
        app.workspace_selected_id.as_deref(),
        Some(selected.as_str())
    );
    app.handle_workspaces_key(key(KeyCode::Char('N')));
    assert_eq!(app.workspace_selected_id.as_deref(), Some(next.as_str()));
    let stayed = app.workspace_selected_id.clone();
    app.handle_workspaces_key(key(KeyCode::Char('/')));
    for ch in ['z', 'z', 'z'] {
        app.handle_workspaces_key(key(KeyCode::Char(ch)));
    }
    assert!(app.workspace_search_miss);
    assert_eq!(
        app.workspace_selected_id, stayed,
        "a miss does not retarget"
    );
    app.handle_workspaces_key(key(KeyCode::Esc));
    assert_eq!(app.workspace_search.text(), "beta");

    app.workspace_query.begin();
    app.workspace_query.append("gamma");
    app.workspace_query.commit();
    let hidden = app.filtered_workspace_rows();
    assert!(hidden
        .iter()
        .all(|(index, _)| app.workspaces[*index].name.contains("gamma")));
    app.handle_workspaces_key(key(KeyCode::Char('n')));
    assert!(
        app.workspace_search_miss,
        "beta search cannot select hidden beta rows"
    );
    app.handle_workspaces_key(key(KeyCode::Home));
    let remove = app
        .workspaces
        .iter()
        .position(|workspace| {
            app.workspace_selected_id
                .as_ref()
                .is_some_and(|id| workspace.id == *id)
        })
        .unwrap();
    app.workspaces.remove(remove);
    app.handle_workspaces_key(key(KeyCode::Enter));
    assert_eq!(
        app.active_ws, 0,
        "search must not activate the row that slid in"
    );
}

#[test]
fn workspace_focus_navigates_without_switching_until_enter() {
    let _env = crate::persist::test_env("focus-workspaces-command");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    // This checkout may itself be a linked worktree. The test is about
    // creation order, so clear that grouping before adding the next row.
    app.workspaces[0].worktree = None;
    app.workspaces.push(Workspace {
        id: crate::ids::public_id("workspace"),
        name: "second".into(),
        cwd: std::env::current_dir().unwrap(),
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![Tab::panes(TileLayout::new(pane))],
        active_tab: 0,
        pinned: false,
    });

    app.run_cmd(Cmd::FocusWorkspaces);
    assert_eq!(app.sidebar_focus, Some(SidebarListFocus::Workspaces));
    app.handle_workspaces_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    assert_eq!(app.active_ws, 0, "moving the cursor does not switch early");
    app.handle_workspaces_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.active_ws, 1);
    assert_eq!(app.sidebar_focus, None);
}

#[test]
fn sidebar_action_key_opens_keyboard_selected_context_menus() {
    let _env = crate::persist::test_env("sidebar-action-menus");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    app.run_cmd(Cmd::FocusWorkspaces);
    app.handle_workspaces_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    assert_eq!(app.ws_menu.as_ref().and_then(|menu| menu.selected), Some(0));
    app.handle_ws_menu_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    assert_eq!(app.ws_menu.as_ref().and_then(|menu| menu.selected), Some(1));

    app.ws_menu = None;
    app.resumable.push(crate::agent::SessionInfo {
        agent: "claude".into(),
        session_id: "keyboard-menu".into(),
        cwd: std::env::current_dir().unwrap(),
        updated: std::time::SystemTime::now(),
    });
    app.run_cmd(Cmd::ToggleAgents);
    app.handle_agents_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    assert!(matches!(
        app.agent_menu.as_ref().map(|menu| menu.target.clone()),
        Some(AgentTarget::Session(0))
    ));
    assert_eq!(
        app.agent_menu.as_ref().and_then(|menu| menu.selected),
        Some(0)
    );
    app.handle_agent_menu_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    app.handle_agent_menu_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    app.handle_agent_menu_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    assert_eq!(
        app.agent_menu.as_ref().and_then(|menu| menu.selected),
        Some(4),
        "keyboard navigation skips the divider"
    );
}

#[test]
fn mission_command_opens_the_dashboard_in_the_active_workspace() {
    let _env = crate::persist::test_env("mission-prefix-command");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    assert!(!app.active_is_mission());
    app.run_cmd(Cmd::OpenMission);
    assert!(app.active_is_mission());
}

#[test]
fn shifted_period_prefix_key_runs_next_done_agent() {
    let _env = crate::persist::test_env("next-done-agent-shifted-period");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.run_cmd(Cmd::SplitRight);
    let panes = app.layout().leaves();
    for pane in &panes {
        let mut status = PaneStatus::new("claude".to_string());
        status.state = crate::ui::theme::State::Done;
        app.status.insert(*pane, status);
    }
    let origin = app.layout().focus;

    assert_eq!(
        key_string(&KeyEvent::new(KeyCode::Char('.'), KeyModifiers::SHIFT)),
        Some(">".to_string())
    );
    assert_eq!(
        key_string(&KeyEvent::new(KeyCode::Char('.'), KeyModifiers::NONE)),
        Some(".".to_string())
    );
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char(' '),
        KeyModifiers::CONTROL,
    )));
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char('.'),
        KeyModifiers::SHIFT,
    )));

    assert_ne!(app.layout().focus, origin, "Shift+. runs NextDoneAgent");
}

#[test]
fn default_prefix_keys_navigate_focus_history() {
    let _env = crate::persist::test_env("focus-history-prefix-keys");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let second = crate::ids::PaneId::alloc();
    let third = crate::ids::PaneId::alloc();
    app.workspaces[0]
        .tabs
        .push(Tab::panes(TileLayout::new(second)));
    app.workspaces[0]
        .tabs
        .push(Tab::panes(TileLayout::new(third)));
    app.focus_tab(1).unwrap();
    app.focus_tab(2).unwrap();

    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char(' '),
        KeyModifiers::CONTROL,
    )));
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char('['),
        KeyModifiers::NONE,
    )));
    assert_eq!(app.layout().focus, second);

    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char(' '),
        KeyModifiers::CONTROL,
    )));
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char(']'),
        KeyModifiers::NONE,
    )));
    assert_eq!(app.layout().focus, third);
}

#[test]
fn focus_history_moves_back_and_forward_across_tabs() {
    let _env = crate::persist::test_env("focus-history-tabs");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let first = app.layout().focus;
    let second = crate::ids::PaneId::alloc();
    let third = crate::ids::PaneId::alloc();
    app.workspaces[0]
        .tabs
        .push(Tab::panes(TileLayout::new(second)));
    app.workspaces[0]
        .tabs
        .push(Tab::panes(TileLayout::new(third)));

    app.focus_tab(1).unwrap();
    app.focus_tab(2).unwrap();
    app.run_cmd(Cmd::FocusBack);
    assert_eq!(app.layout().focus, second);
    app.run_cmd(Cmd::FocusBack);
    assert_eq!(app.layout().focus, first);
    app.run_cmd(Cmd::FocusForward);
    assert_eq!(app.layout().focus, second);
    app.run_cmd(Cmd::FocusForward);
    assert_eq!(app.layout().focus, third);
}

#[test]
fn ordinary_focus_after_history_back_clears_forward_branch() {
    let _env = crate::persist::test_env("focus-history-branch");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let first = app.layout().focus;
    let second = crate::ids::PaneId::alloc();
    let third = crate::ids::PaneId::alloc();
    app.workspaces[0]
        .tabs
        .push(Tab::panes(TileLayout::new(second)));
    app.workspaces[0]
        .tabs
        .push(Tab::panes(TileLayout::new(third)));

    app.focus_tab(1).unwrap();
    app.focus_tab(2).unwrap();
    app.run_cmd(Cmd::FocusBack);
    assert_eq!(app.layout().focus, second);
    app.focus_pane_global(first);
    app.run_cmd(Cmd::FocusForward);
    assert_eq!(
        app.layout().focus,
        first,
        "new navigation clears forward history"
    );
}

#[test]
fn next_working_agent_cycles_only_running_agents() {
    let _env = crate::persist::test_env("next-working-agent");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.run_cmd(Cmd::SplitRight);
    app.run_cmd(Cmd::SplitDown);
    let ids = app.layout().leaves();
    assert_eq!(ids.len(), 3, "splits gave three panes");
    for (index, id) in ids.iter().enumerate() {
        let mut status = PaneStatus::new("claude".to_string());
        status.state = if index == 1 {
            crate::ui::theme::State::Done
        } else {
            crate::ui::theme::State::Working
        };
        app.status.insert(*id, status);
    }

    let origin = app.layout().focus;
    app.run_cmd(Cmd::NextWorkingAgent);
    let running = app.layout().focus;
    assert_ne!(running, origin);
    assert_ne!(running, ids[1], "done agents are not running panes");
    app.run_cmd(Cmd::FocusBack);
    assert_eq!(app.layout().focus, origin);

    for id in ids {
        app.status.get_mut(&id).unwrap().state = crate::ui::theme::State::Blocked;
    }
    let before = app.layout().focus;
    app.focus_next_working_agent();
    assert_eq!(app.layout().focus, before, "blocked agents are not running");
}

#[test]
fn next_working_agent_includes_program_status_but_skips_plain_panes() {
    use crate::terminal::program_status::{parse_report, ProgramStatusStore};

    let _env = crate::persist::test_env("next-working-program-status");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let plain = app.layout().focus;
    app.run_cmd(Cmd::SplitRight);
    let reporter = app.layout().focus;
    for id in [plain, reporter] {
        let mut status = PaneStatus::new("sh".to_string());
        status.state = crate::ui::theme::State::Working;
        app.status.insert(id, status);
        assert!(!app.is_agent_pane(id));
    }
    let mut store = ProgramStatusStore::default();
    store.apply(parse_report(b"state=working:app=build").unwrap());
    app.status.get_mut(&reporter).unwrap().program_status = Some(store);
    assert!(app.is_status_reporter_pane(reporter));
    assert!(app.status[&plain].program_status.is_none());
    assert!(!app.is_status_reporter_pane(plain));
    app.focus_pane_global(plain);

    app.run_cmd(Cmd::NextWorkingAgent);
    assert_eq!(app.layout().focus, reporter, "working program is included");
    app.run_cmd(Cmd::NextWorkingAgent);
    assert_eq!(
        app.layout().focus,
        reporter,
        "plain pane is skipped on wrap"
    );
}

#[test]
fn pane_menu_opens_from_the_prefix_and_runs_the_selected_action() {
    let _env = crate::persist::test_env("pane-menu-key");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let before = app.layout().leaves().len();
    app.run_cmd(Cmd::PaneMenu);
    assert!(app.pane_menu.is_some(), "the focused pane menu opens");
    assert_eq!(
        app.pane_menu.as_ref().and_then(|menu| menu.selected),
        Some(0)
    );
    app.handle_pane_menu_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        app.pane_menu.is_none(),
        "choosing an action closes the menu"
    );
    assert_eq!(
        app.layout().leaves().len(),
        before + 1,
        "the first row splits"
    );

    app.run_cmd(Cmd::PaneMenu);
    app.handle_pane_menu_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.pane_menu.is_none());
}

#[test]
fn pointer_motion_releases_a_keyboard_selected_pane_menu() {
    let _env = crate::persist::test_env("pane-menu-pointer");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.run_cmd(Cmd::PaneMenu);
    assert!(app.pane_menu.as_ref().unwrap().selected.is_some());
    app.handle_event(crate::event::AppEvent::Mouse(
        ratatui::crossterm::event::MouseEvent {
            kind: ratatui::crossterm::event::MouseEventKind::Moved,
            column: 2,
            row: 2,
            modifiers: KeyModifiers::NONE,
        },
    ));
    let menu = app.pane_menu.as_ref().unwrap();
    assert!(menu.selected.is_none());
    assert!(menu.move_selected.is_none());
}

fn visible_pane_popup(app: &App) -> ratatui::layout::Rect {
    let rects: Vec<ratatui::layout::Rect> = app
        .pane_menu
        .as_ref()
        .unwrap()
        .items
        .iter()
        .map(|(_, rect)| *rect)
        .filter(|rect| rect.height > 0)
        .collect();
    assert!(!rects.is_empty(), "the pane menu drew no rows");
    let top = rects[0];
    let bottom = *rects.last().unwrap();
    ratatui::layout::Rect::new(
        top.x.saturating_sub(1),
        top.y.saturating_sub(1),
        top.width.saturating_add(2),
        bottom.bottom().saturating_sub(top.y).saturating_add(2),
    )
}

fn rect_center(rect: ratatui::layout::Rect) -> (u16, u16) {
    (
        rect.x.saturating_add(rect.width / 2),
        rect.y.saturating_add(rect.height / 2),
    )
}

#[test]
fn keyboard_pane_menu_is_centered_on_its_pane() {
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("pane-menu-center");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let pane = app.layout().focus;
    let pane_rect = app
        .pane_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .expect("focused pane geometry")
        .1;

    app.run_cmd(Cmd::PaneMenu);
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let popup = visible_pane_popup(&app);
    assert_eq!(
        rect_center(popup),
        rect_center(pane_rect),
        "the keyboard menu is centered on the pane, not hung from its center"
    );
    assert!(popup.right() <= 120 && popup.bottom() <= 40);

    app.pane_menu = None;
    let click = (pane_rect.x.saturating_add(1), pane_rect.y.saturating_add(1));
    app.open_pane_menu(pane, click.0, click.1);
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let popup = visible_pane_popup(&app);
    assert_eq!(
        (popup.x, popup.y),
        click,
        "a right-click menu still starts at the click"
    );

    app.pane_menu = None;
    app.pane_rects = vec![(pane, ratatui::layout::Rect::new(0, 0, 6, 4))];
    app.open_focused_pane_menu();
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let popup = visible_pane_popup(&app);
    assert_eq!((popup.x, popup.y), (0, 0));
    assert!(popup.right() <= 120 && popup.bottom() <= 40);
    assert_ne!(
        (popup.x, popup.y),
        (3, 2),
        "an edge menu is clamped as a whole, not by its top-left"
    );
}

fn open_scrollable_pane_menu(app: &mut App) -> crate::ids::PaneId {
    app.run_cmd(Cmd::SplitRight);
    let pane = app.layout().focus;
    app.open_pane_menu(pane, 2, 2);
    app.pane_menu.as_mut().unwrap().module_actions = (0..16)
        .map(|index| crate::app::ModuleMenuAction {
            module_id: format!("module-{index}"),
            action_id: format!("action-{index}"),
            title: format!("Action {index}"),
        })
        .collect();
    pane
}

fn move_to_tab_rect(app: &App) -> ratatui::layout::Rect {
    app.pane_menu
        .as_ref()
        .unwrap()
        .items
        .iter()
        .find(|(item, _)| *item == crate::app::PaneMenuItem::MoveToTab)
        .expect("Move to Tab row")
        .1
}

fn scroll_move_to_tab_offscreen(
    app: &mut App,
    term: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
) {
    use ratatui::crossterm::event::MouseEventKind;

    for _ in 0..40 {
        term.draw(|frame| crate::ui::render(frame, app)).unwrap();
        if move_to_tab_rect(app).height == 0 {
            return;
        }
        let row = app
            .pane_menu
            .as_ref()
            .unwrap()
            .items
            .iter()
            .find(|(_, rect)| rect.height > 0)
            .expect("a visible menu row")
            .1;
        app.handle_event(AppEvent::Mouse(ratatui::crossterm::event::MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: row.x.saturating_add(1),
            row: row.y,
            modifiers: KeyModifiers::NONE,
        }));
    }
    panic!("Move to Tab stayed on screen");
}

#[test]
fn undrawn_move_to_tab_parent_does_not_move_on_enter() {
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("pane-menu-hidden-parent");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 16, tx).unwrap();
    let pane = open_scrollable_pane_menu(&mut app);
    let mut term = Terminal::new(TestBackend::new(80, 16)).unwrap();
    scroll_move_to_tab_offscreen(&mut app, &mut term);
    assert!(app.pane_menu.as_ref().unwrap().selected.is_none());
    assert_eq!(move_to_tab_rect(&app).height, 0);

    let menu = app.pane_menu.as_mut().unwrap();
    menu.move_open = true;
    menu.move_selected = Some(0);
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let menu = app.pane_menu.as_ref().unwrap();
    assert!(
        !menu.move_open && menu.move_selected.is_none() && menu.tab_rects.is_empty(),
        "a hidden parent closes the submenu"
    );

    let menu = app.pane_menu.as_mut().unwrap();
    menu.move_open = true;
    menu.move_selected = Some(0);
    app.hover = None;
    let tabs = app.ws().tabs.len();
    let active = app.ws().active_tab;
    app.handle_pane_menu_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        app.ws().tabs.len(),
        tabs,
        "Enter does not use an undrawn tab"
    );
    assert_eq!(app.ws().active_tab, active);
    assert!(app.layout().leaves().contains(&pane));
    let menu = app.pane_menu.as_ref().unwrap();
    assert!(!menu.move_open);
    assert!(menu.move_selected.is_none());
}

#[test]
fn keyboard_selection_reveals_move_to_tab_before_drawing_submenu() {
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("pane-menu-reveal-parent");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 16, tx).unwrap();
    open_scrollable_pane_menu(&mut app);
    let mut term = Terminal::new(TestBackend::new(80, 16)).unwrap();
    scroll_move_to_tab_offscreen(&mut app, &mut term);
    let parent = app
        .pane_menu_items()
        .iter()
        .position(|item| *item == crate::app::PaneMenuItem::MoveToTab)
        .unwrap();
    let menu = app.pane_menu.as_mut().unwrap();
    menu.selected = Some(parent);
    menu.move_open = true;
    menu.move_selected = Some(0);
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    assert!(
        move_to_tab_rect(&app).height > 0,
        "selection brings the parent back"
    );
    let menu = app.pane_menu.as_ref().unwrap();
    assert!(menu.move_open);
    assert_eq!(menu.move_selected, Some(0));
    assert!(
        menu.tab_rects.iter().any(|(_, rect)| rect.height > 0),
        "the submenu is drawn only after its parent is visible"
    );
}

#[test]
fn queued_down_keeps_the_hidden_move_submenu_while_its_parent_stays_selected() {
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("pane-menu-queued-submenu");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 16, tx).unwrap();
    app.run_cmd(Cmd::SplitRight);
    app.run_cmd(Cmd::NewTab);
    app.focus_tab(0).unwrap();
    app.open_pane_menu(app.layout().focus, 2, 2);
    app.pane_menu.as_mut().unwrap().module_actions = (0..16)
        .map(|index| crate::app::ModuleMenuAction {
            module_id: format!("module-{index}"),
            action_id: format!("action-{index}"),
            title: format!("Action {index}"),
        })
        .collect();
    assert!(
        app.pane_menu.as_ref().unwrap().move_targets.len() >= 2,
        "Down needs another submenu row to land on"
    );
    let mut term = Terminal::new(TestBackend::new(80, 16)).unwrap();
    scroll_move_to_tab_offscreen(&mut app, &mut term);
    let parent = app
        .pane_menu_items()
        .iter()
        .position(|item| *item == crate::app::PaneMenuItem::MoveToTab)
        .unwrap();
    let menu = app.pane_menu.as_mut().unwrap();
    menu.selected = Some(parent);
    menu.move_open = true;
    menu.move_selected = Some(0);
    assert_eq!(move_to_tab_rect(&app).height, 0);

    app.handle_pane_menu_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    let menu = app.pane_menu.as_ref().unwrap();
    assert_eq!(
        menu.selected,
        Some(parent),
        "Down stays out of the main menu"
    );
    assert!(menu.move_open);
    assert_eq!(menu.move_selected, Some(1), "Down moves inside the submenu");
}

#[test]
fn pane_menu_same_row_motion_redraws_only_when_selection_is_cleared() {
    use ratatui::{backend::TestBackend, crossterm::event::MouseEventKind, Terminal};

    let _env = crate::persist::test_env("pane-menu-same-row");
    for submenu in [false, true] {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.run_cmd(Cmd::SplitRight);
        app.run_cmd(Cmd::PaneMenu);
        if submenu {
            let menu = app.pane_menu.as_mut().unwrap();
            menu.selected = None;
            menu.move_open = true;
            menu.move_selected = Some(0);
        }
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let menu = app.pane_menu.as_ref().unwrap();
        let rect = if submenu {
            menu.tab_rects[0].1
        } else {
            menu.items[1].1
        };
        assert!(rect.width > 2 && rect.height > 0);
        app.hover = Some((rect.x, rect.y));
        let motion = AppEvent::Mouse(ratatui::crossterm::event::MouseEvent {
            kind: MouseEventKind::Moved,
            column: rect.x + 1,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        });
        assert!(app.handle_event(motion), "clearing selection must redraw");
        let menu = app.pane_menu.as_ref().unwrap();
        assert!(menu.selected.is_none());
        assert!(menu.move_selected.is_none());
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(
            !app.handle_event(AppEvent::Mouse(ratatui::crossterm::event::MouseEvent {
                kind: MouseEventKind::Moved,
                column: rect.x + 2,
                row: rect.y,
                modifiers: KeyModifiers::NONE,
            })),
            "unchanged hover and selection need no redraw"
        );
    }
}

#[test]
fn pane_menu_enter_activates_hover_after_pointer_clears_selection() {
    use ratatui::{backend::TestBackend, crossterm::event::MouseEventKind, Terminal};

    let _env = crate::persist::test_env("pane-menu-hover-enter");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.run_cmd(Cmd::PaneMenu);
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let rect = app
        .pane_menu
        .as_ref()
        .unwrap()
        .items
        .iter()
        .find(|(item, _)| *item == crate::app::PaneMenuItem::RenamePane)
        .unwrap()
        .1;
    app.handle_event(AppEvent::Mouse(ratatui::crossterm::event::MouseEvent {
        kind: MouseEventKind::Moved,
        column: rect.x + 1,
        row: rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(app.pane_menu.as_ref().unwrap().selected.is_none());
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert!(app.pane_menu.is_none());
    assert!(
        app.pane_rename.is_some(),
        "Enter runs the hovered rename row"
    );
}

#[test]
fn pane_menu_submenu_enter_activates_hover_after_pointer_clears_selection() {
    use ratatui::{backend::TestBackend, crossterm::event::MouseEventKind, Terminal};

    let _env = crate::persist::test_env("pane-menu-submenu-hover-enter");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.run_cmd(Cmd::SplitRight);
    let pane = app.layout().focus;
    app.run_cmd(Cmd::NewTab);
    app.focus_tab(0).unwrap();
    app.run_cmd(Cmd::PaneMenu);
    let parent = app
        .pane_menu_items()
        .iter()
        .position(|item| *item == crate::app::PaneMenuItem::MoveToTab)
        .unwrap();
    app.pane_menu.as_mut().unwrap().selected = Some(parent);
    app.handle_pane_menu_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let rect = app
        .pane_menu
        .as_ref()
        .unwrap()
        .tab_rects
        .iter()
        .find(|(target, _)| *target == crate::app::MoveTarget::NewTab)
        .unwrap()
        .1;
    app.handle_event(AppEvent::Mouse(ratatui::crossterm::event::MouseEvent {
        kind: MouseEventKind::Moved,
        column: rect.x + 1,
        row: rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let menu = app.pane_menu.as_ref().unwrap();
    assert!(menu.selected.is_none());
    assert!(menu.move_selected.is_none());
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert!(app.pane_menu.is_none());
    assert_eq!(app.ws().tabs.len(), 3, "Enter runs the hovered New Tab row");
    assert_eq!(app.layout().focus, pane);
    assert_eq!(app.ws().active_tab, 2);
}

#[test]
fn leaving_move_to_tab_by_keyboard_keeps_the_parent_selected() {
    let _env = crate::persist::test_env("pane-menu-back-to-parent");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.run_cmd(Cmd::SplitRight);
    app.run_cmd(Cmd::PaneMenu);
    let parent = app
        .pane_menu_items()
        .iter()
        .position(|item| *item == crate::app::PaneMenuItem::MoveToTab)
        .expect("a split pane can move to a new tab");
    app.pane_menu.as_mut().unwrap().selected = None;
    app.pane_menu.as_mut().unwrap().move_open = true;
    app.pane_menu.as_mut().unwrap().move_selected = Some(0);
    app.handle_pane_menu_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
    let menu = app.pane_menu.as_ref().unwrap();
    assert!(!menu.move_open);
    assert!(menu.move_selected.is_none());
    assert_eq!(menu.selected, Some(parent));
}

#[test]
fn next_done_agent_cycles_and_records_focus_history() {
    let _env = crate::persist::test_env("next-done-agent");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    app.run_cmd(Cmd::SplitRight);
    let ids = app.layout().leaves();
    assert_eq!(ids.len(), 2, "split gave two panes");
    for &id in &ids {
        let mut status = PaneStatus::new("claude".to_string());
        status.state = crate::ui::theme::State::Done;
        app.status.insert(id, status);
    }

    let origin = app.layout().focus;
    app.run_cmd(Cmd::NextDoneAgent);
    let done = app.layout().focus;
    assert_ne!(done, origin, "jumped to the other done agent");

    app.run_cmd(Cmd::FocusBack);
    assert_eq!(app.layout().focus, origin, "returned through focus history");
    app.run_cmd(Cmd::FocusForward);
    assert_eq!(app.layout().focus, done, "advanced through focus history");
}

#[test]
fn focus_history_skips_closed_panes() {
    let _env = crate::persist::test_env("focus-history-closed");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let first = app.layout().focus;
    app.run_cmd(Cmd::SplitRight);
    let second = app.layout().focus;
    app.focus_pane_global(first);
    app.close_pane(second);

    app.run_cmd(Cmd::FocusBack);
    assert_eq!(app.layout().focus, first);
}

#[test]
fn focus_history_returns_across_tabs() {
    let _env = crate::persist::test_env("previous-focus-tabs");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let origin = app.layout().focus;
    let other = crate::ids::PaneId::alloc();
    app.workspaces[0]
        .tabs
        .push(Tab::panes(TileLayout::new(other)));

    app.focus_tab(1).unwrap();
    assert_eq!(app.layout().focus, other);
    app.run_cmd(Cmd::FocusBack);

    assert_eq!(app.ws().active_tab, 0);
    assert_eq!(app.layout().focus, origin);
}

#[test]
fn next_done_agent_ignores_non_agents_and_other_states() {
    let _env = crate::persist::test_env("next-done-agent-none");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.run_cmd(Cmd::SplitRight);
    let before = app.layout().focus;
    let history_back = app.focus_history_back.clone();
    let history_forward = app.focus_history_forward.clone();

    app.focus_next_done_agent();

    assert_eq!(app.layout().focus, before);
    assert_eq!(app.focus_history_back, history_back);
    assert_eq!(app.focus_history_forward, history_forward);
}

#[test]
fn next_attention_cycles_blocked_agents() {
    let _env = crate::persist::test_env("next-attention");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    // Two panes in the tab, both marked as blocked agents.
    app.run_cmd(Cmd::SplitRight);
    let ids = app.layout().leaves();
    assert_eq!(ids.len(), 2, "split gave two panes");
    for &id in &ids {
        let mut st = PaneStatus::new("claude".to_string());
        st.state = crate::ui::theme::State::Blocked;
        app.status.insert(id, st);
    }

    // From whichever pane is focused, cycling reaches the other, then wraps.
    let start = app.layout().focus;
    app.focus_next_attention();
    let second = app.layout().focus;
    assert_ne!(second, start, "moved to the other waiting agent");
    app.focus_next_attention();
    assert_eq!(app.layout().focus, start, "wrapped back to the first");
}

#[test]
fn next_attention_no_blocked_keeps_focus() {
    let _env = crate::persist::test_env("next-attention-none");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.run_cmd(Cmd::SplitRight);
    let before = app.layout().focus;
    // No pane is in the Blocked state → focus must not move.
    app.focus_next_attention();
    assert_eq!(
        app.layout().focus,
        before,
        "no waiting agents: focus unchanged"
    );
}
