use super::*;

#[test]
fn agent_menu_pins_and_unpins_a_live_agent() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    // A live agent's menu offers Pin (below Rename/Close); a session cannot pin.
    assert!(app
        .agent_menu_items(AgentTarget::Live(id))
        .contains(&AgentMenuItem::Pin));
    assert!(!app
        .agent_menu_items(AgentTarget::Session(0))
        .contains(&AgentMenuItem::Pin));

    app.open_agent_menu(AgentTarget::Live(id), 0, 0);
    app.agent_menu_action(AgentMenuItem::Pin);
    assert!(app.pinned_agents.contains(&id), "pinned");
    // Now the menu offers Unpin.
    assert!(app
        .agent_menu_items(AgentTarget::Live(id))
        .contains(&AgentMenuItem::Unpin));

    app.open_agent_menu(AgentTarget::Live(id), 0, 0);
    app.agent_menu_action(AgentMenuItem::Unpin);
    assert!(!app.pinned_agents.contains(&id), "unpinned");
}

#[test]
fn mouse_tracking_owns_drags_but_right_click_opens_the_pane_menu() {
    // A pane app that requested mouse tracking (a TUI agent) receives
    // clicks and drags — e.g. clicking a collapsed tool result expands it —
    // instead of luvus starting a text selection. Shift restores luvus
    // selection. A right-click always opens the Luvus pane menu: most
    // agents do nothing with it, so forwarding it would hide the menu.
    let _env = crate::persist::test_env("mouse-forward");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let id = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&id)
        .unwrap()
        .replace_input_sender_for_test(input_tx);
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(pid, _)| *pid == id)
        .map(|(_, r)| *r)
        .expect("pane content rect");

    // The app turns on button-event + SGR mouse tracking.
    app.panes
        .get(&id)
        .unwrap()
        .engine
        .lock()
        .unwrap()
        .advance(b"\x1b[?1002h\x1b[?1006h");

    let mouse = |kind, col, row, mods| MouseEvent {
        kind,
        column: col,
        row,
        modifiers: mods,
    };
    // Press inside the content: forwarded (grab held), no selection begun.
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        content.x + 4,
        content.y + 2,
        KeyModifiers::NONE,
    )));
    let g = app.mouse_grab.expect("press grabbed for the app");
    assert_eq!(g.pane, id);
    assert_eq!(g.button, MouseButton::Left);
    assert_eq!(g.btn, 0);
    assert!(g.drag, "1002: drag tracking cached at press");
    assert!(g.sgr, "1006: SGR encoding cached at press");
    assert!(app.selection.is_none(), "no selection while forwarding");

    // A second button cannot replace or release the active left grab. The
    // child must still receive the matching left release below.
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Down(MouseButton::Right),
        content.x + 5,
        content.y + 2,
        KeyModifiers::NONE,
    )));
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Up(MouseButton::Right),
        content.x + 5,
        content.y + 2,
        KeyModifiers::NONE,
    )));
    let g = app.mouse_grab.expect("secondary button preserves the grab");
    assert_eq!(g.button, MouseButton::Left);
    assert!(app.pane_menu.is_none());

    // Drag + release route to the app and close out the grab.
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        content.x + 6,
        content.y + 2,
        KeyModifiers::NONE,
    )));
    assert!(app.selection.is_none());
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Up(MouseButton::Left),
        content.x + 6,
        content.y + 2,
        KeyModifiers::NONE,
    )));
    assert!(app.mouse_grab.is_none(), "release ends the grab");

    let recv_bytes = || match input_rx.try_recv().unwrap() {
        crate::terminal::pty::InputAction::Bytes(bytes) => bytes,
        crate::terminal::pty::InputAction::Submit { .. } => {
            panic!("mouse input must use raw bytes")
        }
    };
    assert_eq!(recv_bytes(), b"\x1b[<0;5;3M");
    assert_eq!(recv_bytes(), b"\x1b[<32;7;3M");
    assert_eq!(recv_bytes(), b"\x1b[<0;7;3m");

    // A plain right-click inside the mouse-aware app opens the Luvus pane
    // menu and never reaches the app (#464).
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Down(MouseButton::Right),
        content.x + 4,
        content.y + 2,
        KeyModifiers::NONE,
    )));
    assert!(app.pane_menu.is_some(), "right-click opens the pane menu");
    assert!(app.mouse_grab.is_none(), "no gesture is forwarded");
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Up(MouseButton::Right),
        content.x + 4,
        content.y + 2,
        KeyModifiers::NONE,
    )));
    assert!(input_rx.try_recv().is_err(), "the app receives nothing");
    app.pane_menu = None;

    // Shift+click bypasses forwarding: luvus's own selection begins.
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        content.x + 4,
        content.y + 2,
        KeyModifiers::SHIFT,
    )));
    assert!(app.mouse_grab.is_none());
    assert!(app.selection.is_some(), "shift+drag still selects text");

    // With tracking off, a plain click selects as before.
    app.selection = None;
    app.panes
        .get(&id)
        .unwrap()
        .engine
        .lock()
        .unwrap()
        .advance(b"\x1b[?1002l");
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        content.x + 4,
        content.y + 2,
        KeyModifiers::NONE,
    )));
    assert!(app.mouse_grab.is_none());
    assert!(app.selection.is_some(), "no tracking → selection as before");
}

#[test]
fn transpose_menu_preserves_focus_and_ignores_closed_target() {
    let _env = crate::persist::test_env("transpose-menu");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let pane = app.layout().focus;
    app.open_pane_menu(pane, 1, 1);
    assert!(!app.pane_menu_items().contains(&PaneMenuItem::Transpose));
    app.split(Axis::Col);
    let focus = app.layout().focus;
    app.open_pane_menu(pane, 1, 1);
    assert!(app.pane_menu_items().contains(&PaneMenuItem::Transpose));
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let rect = app
        .active_frame
        .pane_menu_items
        .iter()
        .find(|(item, _)| *item == PaneMenuItem::Transpose)
        .unwrap()
        .1;
    app.pane_menu_click(rect.x, rect.y);
    assert!(app.pane_menu.is_none());
    assert_eq!(app.layout().focus, focus);
    let crate::layout::LayoutTree::Split { axis, .. } = app.layout().to_tree() else {
        panic!("split");
    };
    assert_eq!(axis, 1);
    app.open_pane_menu(pane, 1, 1);
    app.close_pane(pane);
    app.pane_menu_action(PaneMenuItem::Transpose);
    assert_eq!(app.layout().focus, focus);
}

#[test]
fn pane_menu_splits_closes_and_skips_dashboards() {
    let _env = crate::persist::test_env("pane-menu");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    // Right-click opens the menu; a render fills its clickable item rects.
    let pane = app.layout().focus;
    app.open_pane_menu(pane, 6, 6);
    assert!(app.pane_menu.is_some(), "menu opened");
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    // Clicking "Split vertical" adds a pane and closes the menu.
    let (item, rect) = app.active_frame.pane_menu_items[0];
    assert_eq!(item, PaneMenuItem::SplitVertical);
    let before = app.layout().len();
    app.pane_menu_click(rect.x + 1, rect.y);
    assert!(app.pane_menu.is_none(), "menu closed after a click");
    assert_eq!(
        app.layout().len(),
        before + 1,
        "split vertical added a pane"
    );

    // Split horizontal and close, via the action path.
    app.open_pane_menu(app.layout().focus, 6, 6);
    app.pane_menu_action(PaneMenuItem::SplitHorizontal);
    assert_eq!(
        app.layout().len(),
        before + 2,
        "split horizontal added a pane"
    );
    app.open_pane_menu(app.layout().focus, 6, 6);
    app.pane_menu_action(PaneMenuItem::Close);
    assert_eq!(app.layout().len(), before + 1, "close removed a pane");

    // A dashboard tab has no panes to act on — the menu never opens there.
    app.run_cmd(crate::app::keys::Cmd::OpenBoard);
    app.open_pane_menu(app.layout().focus, 6, 6);
    assert!(app.pane_menu.is_none(), "no pane menu on the orch board");
}

/// Moving a pane to another tab re-parents its id between layout trees — the
/// process/PTY survives (never through `close_pane`) — and if the source tab
/// empties it collapses, with focus following the pane.
#[test]
fn move_pane_to_tab_reparents_and_keeps_the_process() {
    let _env = crate::persist::test_env("pane-move");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    // Tab 0 holds pane `p`. A new tab 1 holds its own pane.
    let p = app.layout().focus;
    app.run_cmd(crate::app::keys::Cmd::NewTab);
    assert_eq!(app.ws().active_tab, 1, "new tab is active");
    let tab1_pane = app.layout().focus;
    assert_ne!(p, tab1_pane);
    app.workspaces[0].active_tab = 0; // back to the pane we'll move

    // The submenu offers tab #1 as a target.
    let targets = app.pane_move_targets(p);
    assert!(
        targets.iter().any(|(t, _)| *t == MoveTarget::Tab(1)),
        "tab 1 is a move target"
    );

    // Move `p` into tab 1. Tab 0 (now empty) is removed, so the target becomes
    // the only tab, holding both panes; the process is untouched.
    app.move_pane_to_tab(p, MoveTarget::Tab(1))
        .expect("valid destination tab");
    assert!(
        app.panes.contains_key(&p),
        "the pane's process survived the move"
    );
    assert_eq!(app.ws().tabs.len(), 1, "the emptied source tab collapsed");
    let leaves = app.ws().tabs[0].layout.leaves();
    assert!(
        leaves.contains(&p) && leaves.contains(&tab1_pane),
        "both panes now live in the target tab"
    );
    assert_eq!(app.ws().active_tab, 0, "focus followed the pane's new tab");
    assert_eq!(app.layout().focus, p, "the moved pane is focused");
}

/// End-to-end: right-click a pane, hover "Move to tab" so the submenu opens
/// and fills its tab rects, then click a tab row to move the pane there.
#[test]
fn move_to_tab_submenu_opens_on_hover_and_moves_on_click() {
    let _env = crate::persist::test_env("pane-move-menu");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let p = app.layout().focus;
    app.run_cmd(crate::app::keys::Cmd::NewTab); // tab 1
    app.workspaces[0].active_tab = 0;

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    app.open_pane_menu(p, 6, 6);
    app.hover = None;
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    // Hover the "Move to tab" row → next render opens the submenu.
    let mrect = app
        .active_frame
        .pane_menu_items
        .iter()
        .find(|(it, _)| *it == PaneMenuItem::MoveToTab)
        .map(|(_, r)| *r)
        .expect("Move to tab row is present");
    app.hover = Some((mrect.x + 1, mrect.y));
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(app.pane_menu.as_ref().unwrap().move_open, "submenu opened");
    let tab_rects = app.active_frame.pane_menu_tab_rects.clone();
    assert!(!tab_rects.is_empty(), "submenu listed tabs");

    // Click the tab #1 row → the pane moves and the menu closes.
    let (_, r) = tab_rects
        .iter()
        .find(|(tg, _)| *tg == MoveTarget::Tab(1))
        .expect("tab 1 offered");
    app.pane_menu_click(r.x + 1, r.y);
    assert!(app.pane_menu.is_none(), "menu closed after moving");
    assert!(app.panes.contains_key(&p), "pane survived");
    assert!(
        app.ws().tabs.iter().any(|t| t.layout.leaves().contains(&p)),
        "pane landed in a tab"
    );
}

#[test]
fn pane_move_validates_before_detaching_and_excludes_dashboards() {
    let _env = crate::persist::test_env("pane-move-validation");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let pane = app.layout().focus;
    let original = app.layout().leaves();

    assert_eq!(
        app.move_pane_to_tab(pane, MoveTarget::Tab(0)),
        Err(PaneMoveError::SameTab)
    );
    assert_eq!(
        app.move_pane_to_tab(pane, MoveTarget::Tab(99)),
        Err(PaneMoveError::TargetOutOfRange)
    );
    assert_eq!(
        app.move_pane_to_tab(pane, MoveTarget::NewTab),
        Err(PaneMoveError::NoChange)
    );
    assert_eq!(app.layout().leaves(), original, "failed moves are atomic");

    app.open_mission_control(0);
    app.workspaces[0].active_tab = 0;
    assert!(
        !app.pane_move_targets(pane)
            .iter()
            .any(|(target, _)| *target == MoveTarget::Tab(1)),
        "dashboard tabs are not offered as pane destinations"
    );
    assert_eq!(
        app.move_pane_to_tab(pane, MoveTarget::Tab(1)),
        Err(PaneMoveError::TargetNotPaneTab)
    );
    assert_eq!(
        app.layout().leaves(),
        original,
        "pane remains in its source tab"
    );
}

#[test]
fn tab_move_preserves_the_active_tab_identity() {
    let _env = crate::persist::test_env("tab-move");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.workspaces[0].tabs[0].name = Some("a".into());
    app.run_cmd(crate::app::keys::Cmd::NewTab);
    app.workspaces[0].tabs[1].name = Some("b".into());
    app.run_cmd(crate::app::keys::Cmd::NewTab);
    app.workspaces[0].tabs[2].name = Some("c".into());
    assert_eq!(app.ws().active_tab, 2);

    // Move A from first to last. C stays active and shifts from slot 3 to 2.
    assert_eq!(app.move_tab(0, 2), Ok(1));
    let names = app
        .ws()
        .tabs
        .iter()
        .map(|tab| tab.name.clone().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["b", "c", "a"]);
    assert_eq!(
        app.ws().tabs[app.ws().active_tab].name.as_deref(),
        Some("c")
    );

    // Move the active C to the first slot; focus follows that same tab.
    assert_eq!(app.move_tab(1, 0), Ok(0));
    let names = app
        .ws()
        .tabs
        .iter()
        .map(|tab| tab.name.clone().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["c", "b", "a"]);
    assert_eq!(app.ws().active_tab, 0);
    assert!(app.session_dirty);

    let before = names;
    assert_eq!(app.move_tab(0, 0), Err(TabMoveError::SamePosition));
    assert_eq!(app.move_tab(0, 9), Err(TabMoveError::PositionOutOfRange));
    let after = app
        .ws()
        .tabs
        .iter()
        .map(|tab| tab.name.clone().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(after, before, "failed tab moves leave the order untouched");
}

#[test]
fn tab_move_is_correct_for_every_source_destination_and_active_position() {
    let _env = crate::persist::test_env("tab-move-exhaustive");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let original = ["a", "b", "c", "d"];

    for active in 0..original.len() {
        for from in 0..original.len() {
            for to in 0..original.len() {
                if from == to {
                    continue;
                }
                app.workspaces[0].tabs = original
                    .iter()
                    .map(|name| {
                        let mut tab = Tab::panes(TileLayout::new(PaneId::alloc()));
                        tab.name = Some((*name).to_string());
                        tab
                    })
                    .collect();
                app.workspaces[0].active_tab = active;

                let active_name = original[active];
                let mut expected = original.to_vec();
                let moved = expected.remove(from);
                expected.insert(to, moved);

                let new_active = app.move_tab(from, to).expect("valid permutation");
                let actual = app
                    .ws()
                    .tabs
                    .iter()
                    .map(|tab| tab.name.as_deref().unwrap())
                    .collect::<Vec<_>>();
                assert_eq!(actual, expected, "active={active}, from={from}, to={to}");
                assert_eq!(
                    app.ws().tabs[new_active].name.as_deref(),
                    Some(active_name),
                    "active tab identity changed: active={active}, from={from}, to={to}"
                );
            }
        }
    }
}

#[test]
fn tab_context_menu_reorders_swaps_and_renames_its_exact_target() {
    let _env = crate::persist::test_env("tab-context-menu");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.workspaces[0].tabs = ["a", "b", "c"]
        .into_iter()
        .map(|name| {
            let mut tab = Tab::panes(TileLayout::new(PaneId::alloc()));
            tab.name = Some(name.to_string());
            tab
        })
        .collect();
    app.workspaces[0].active_tab = 2;

    app.open_tab_menu(1, 10, 2);
    assert_eq!(
        app.tab_menu_items(),
        [
            TabMenuItem::Rename,
            TabMenuItem::MoveLeft,
            TabMenuItem::MoveRight,
            TabMenuItem::SwapWith,
        ]
    );
    app.tab_menu_action(TabMenuItem::MoveLeft);
    let names = app
        .ws()
        .tabs
        .iter()
        .map(|tab| tab.name.as_deref().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["b", "a", "c"]);
    assert_eq!(app.ws().active_tab, 2, "active C stays active");

    // The open menu follows B by identity even if an API reorder occurs
    // before its action is clicked.
    app.open_tab_menu(0, 10, 2);
    app.move_tab(0, 2).unwrap();
    app.tab_menu_action(TabMenuItem::MoveLeft);
    let names = app
        .ws()
        .tabs
        .iter()
        .map(|tab| tab.name.as_deref().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["a", "b", "c"]);

    // Swap With resolves both snapshots after an intervening reorder,
    // then swaps those exact tabs rather than their old numeric positions.
    app.open_tab_menu(0, 10, 2);
    let target = app
        .tab_menu
        .as_ref()
        .unwrap()
        .swap_targets
        .iter()
        .find(|(_, label)| label == "c")
        .unwrap()
        .0
        .clone();
    app.active_frame.tab_menu_swap_rects = vec![(target, Rect::new(20, 4, 8, 1))];
    app.move_tab(0, 1).unwrap();
    app.tab_menu_click(21, 4);
    let names = app
        .ws()
        .tabs
        .iter()
        .map(|tab| tab.name.as_deref().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["b", "c", "a"]);
    assert_eq!(app.ws().active_tab, 1, "active C follows its new position");

    app.open_tab_menu(1, 10, 2);
    app.tab_menu_action(TabMenuItem::Rename);
    let rename_target = app.tab_rename.as_ref().unwrap().target.clone();
    assert_eq!(app.resolve_tab_menu_target(&rename_target), Some((0, 1)));

    app.tab_menu = None;
    app.open_tab_menu(3, 10, 2); // the tab bar's `+` pseudo-index
    assert!(app.tab_menu.is_none());
}

#[test]
fn keyboard_resize_mode_enters_resizes_and_exits() {
    let _env = crate::persist::test_env("pane-resize-keys");
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.active_frame.pane_area = Rect::new(0, 0, 120, 40);
    app.run_cmd(crate::app::keys::Cmd::SplitRight);
    let key = |code, m| AppEvent::Key(KeyEvent::new(code, m));

    // Ctrl+Space then `r` enters resize mode.
    app.handle_event(key(KeyCode::Char(' '), KeyModifiers::CONTROL));
    app.handle_event(key(KeyCode::Char('r'), KeyModifiers::NONE));
    assert_eq!(app.mode, Mode::Resize);

    let area = app.active_frame.pane_area;
    let focus = app.layout().focus; // the new (right) pane
    let width = |app: &App| {
        app.layout()
            .panes(area)
            .into_iter()
            .find(|p| p.id == focus)
            .unwrap()
            .rect
            .width
    };
    let before = width(&app);
    // Left arrow grows the focused right pane (moves the divider left).
    app.handle_event(key(KeyCode::Left, KeyModifiers::NONE));
    assert!(width(&app) > before, "arrow resized the focused pane");

    // Esc leaves resize mode.
    app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.mode, Mode::Normal);
}

#[test]
fn prefix_arrow_previews_panes_until_enter_or_escape() {
    let _env = crate::persist::test_env("pane-navigation-keys");
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.active_frame.pane_area = Rect::new(0, 0, 120, 40);
    let left = app.layout().focus;
    app.run_cmd(crate::app::keys::Cmd::SplitRight);
    let right = app.layout().focus;
    app.focus_pane_global(left);
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&left)
        .unwrap()
        .replace_input_sender_for_test(input_tx);
    let key = |code| AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE));

    app.handle_event(AppEvent::Key(app.prefix.key_event()));
    app.handle_event(key(KeyCode::Right));
    assert_eq!(app.mode, Mode::PaneNavigate);
    assert!(
        matches!(app.pane_navigation.unwrap().candidate, PaneNavigationTarget::Pane(id) if id == right)
    );
    assert_eq!(
        app.layout().focus,
        left,
        "preview did not change real focus"
    );

    app.handle_event(key(KeyCode::Left));
    assert!(
        matches!(app.pane_navigation.unwrap().candidate, PaneNavigationTarget::Pane(id) if id == left)
    );
    app.handle_event(key(KeyCode::Right));
    app.handle_event(key(KeyCode::Char('x')));
    assert!(
        matches!(app.pane_navigation.unwrap().candidate, PaneNavigationTarget::Pane(id) if id == right)
    );
    assert_eq!(app.layout().focus, left);
    assert!(
        input_rx.try_recv().is_err(),
        "navigation did not type into the original pane"
    );
    app.handle_event(key(KeyCode::Enter));
    assert_eq!(app.mode, Mode::Normal);
    assert!(app.pane_navigation.is_none());
    assert_eq!(app.layout().focus, right);

    app.handle_event(AppEvent::Key(app.prefix.key_event()));
    app.handle_event(key(KeyCode::Left));
    assert!(
        matches!(app.pane_navigation.unwrap().candidate, PaneNavigationTarget::Pane(id) if id == left)
    );
    app.handle_event(key(KeyCode::Esc));
    assert_eq!(app.mode, Mode::Normal);
    assert!(app.pane_navigation.is_none());
    assert_eq!(app.layout().focus, right, "Esc kept the original focus");
}

#[test]
fn pane_navigation_stays_in_current_tab_and_hjkl_remains_one_step() {
    let _env = crate::persist::test_env("pane-navigation-scope");
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.active_frame.pane_area = Rect::new(0, 0, 120, 40);
    let left = app.layout().focus;
    let key = |code| AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE));
    app.handle_event(AppEvent::Key(app.prefix.key_event()));
    app.handle_event(key(KeyCode::Right));
    assert_eq!(app.mode, Mode::Normal);
    assert_eq!(app.layout().focus, left);
    app.run_cmd(crate::app::keys::Cmd::SplitRight);
    let right = app.layout().focus;
    app.focus_pane_global(left);

    app.handle_event(AppEvent::Key(app.prefix.key_event()));
    app.handle_event(key(KeyCode::Char('l')));
    assert_eq!(app.layout().focus, right);
    assert_eq!(app.mode, Mode::Normal);
    assert!(app.pane_navigation.is_none());

    app.focus_pane_global(left);
    app.zoomed = true;
    app.handle_event(AppEvent::Key(app.prefix.key_event()));
    app.handle_event(key(KeyCode::Right));
    assert_eq!(app.mode, Mode::Normal);
    assert_eq!(app.layout().focus, right);
    app.zoomed = false;

    app.handle_event(AppEvent::Key(app.prefix.key_event()));
    app.handle_event(key(KeyCode::Left));
    assert!(
        matches!(app.pane_navigation.unwrap().candidate, PaneNavigationTarget::Pane(id) if id == left)
    );
    app.new_tab();
    let new_tab_focus = app.layout().focus;
    app.handle_event(key(KeyCode::Enter));
    assert_eq!(app.mode, Mode::Normal);
    assert!(app.pane_navigation.is_none());
    assert_eq!(app.layout().focus, new_tab_focus);
}

#[test]
fn pane_navigation_includes_commander_and_restores_origin_on_escape() {
    let _env = crate::persist::test_env("pane-navigation-commander");
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    let pane = app.layout().focus;
    app.active_frame.pane_area = Rect::new(0, 0, 100, 23);
    app.active_frame.commander_area = Some(Rect::new(0, 23, 100, 5));
    app.open_commander();
    app.commander.as_mut().unwrap().focused = false;
    let key = |code| AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE));

    app.handle_event(AppEvent::Key(app.prefix.key_event()));
    app.handle_event(key(KeyCode::Down));
    assert_eq!(app.mode, Mode::PaneNavigate);
    assert_eq!(
        app.pane_navigation.unwrap().candidate,
        PaneNavigationTarget::Commander
    );
    assert_eq!(app.layout().focus, pane);
    assert!(!app.commander.as_ref().unwrap().focused);
    app.handle_event(key(KeyCode::Up));
    assert_eq!(
        app.pane_navigation.unwrap().candidate,
        PaneNavigationTarget::Pane(pane)
    );
    app.handle_event(key(KeyCode::Down));
    app.handle_event(key(KeyCode::Enter));
    assert_eq!(app.mode, Mode::Normal);
    assert!(app.commander.as_ref().unwrap().focused);
    assert_eq!(app.layout().focus, pane);

    app.handle_event(AppEvent::Key(app.prefix.key_event()));
    app.handle_event(key(KeyCode::Up));
    assert_eq!(
        app.pane_navigation.unwrap().candidate,
        PaneNavigationTarget::Pane(pane)
    );
    assert!(!app.commander.as_ref().unwrap().focused);
    app.handle_event(key(KeyCode::Esc));
    assert!(app.commander.as_ref().unwrap().focused);
    assert_eq!(app.layout().focus, pane);

    app.handle_event(AppEvent::Key(app.prefix.key_event()));
    app.handle_event(key(KeyCode::Up));
    app.handle_event(key(KeyCode::Enter));
    assert!(!app.commander.as_ref().unwrap().focused);
    assert_eq!(app.layout().focus, pane);
}

#[test]
fn pane_navigation_passes_the_first_mouse_event_to_its_target() {
    let _env = crate::persist::test_env("pane-navigation-mouse");
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    app.active_frame.pane_area = Rect::new(0, 0, 100, 23);
    app.active_frame.commander_area = Some(Rect::new(0, 23, 100, 5));
    app.active_frame.workspaces_area = Rect::new(0, 0, 10, 10);
    app.open_commander();
    app.commander.as_mut().unwrap().focused = false;
    let enter_preview = |app: &mut App| {
        app.handle_event(AppEvent::Key(app.prefix.key_event()));
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Down,
            KeyModifiers::NONE,
        )));
        assert_eq!(app.mode, Mode::PaneNavigate);
    };
    let mouse = |kind, column, row| {
        AppEvent::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };

    enter_preview(&mut app);
    app.handle_event(mouse(MouseEventKind::Down(MouseButton::Left), 50, 25));
    assert_eq!(app.mode, Mode::Normal);
    assert!(app.commander.as_ref().unwrap().focused);

    app.commander.as_mut().unwrap().focused = false;
    enter_preview(&mut app);
    app.handle_event(mouse(MouseEventKind::ScrollDown, 1, 1));
    assert_eq!(app.mode, Mode::Normal);
    assert_eq!(app.workspaces_scroll, 1);
}

#[test]
fn tab_rename_sets_name_persists_and_excludes_dashboards() {
    let _env = crate::persist::test_env("tab-rename");
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let ch = |c| AppEvent::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    let code = |c| AppEvent::Key(KeyEvent::new(c, KeyModifiers::NONE));

    // Rename tab 0 → "build".
    app.open_tab_rename(0);
    assert!(app.tab_rename.is_some(), "rename modal opened");
    for c in "build".chars() {
        app.handle_event(ch(c));
    }
    app.handle_event(code(KeyCode::Enter));
    assert!(app.tab_rename.is_none(), "modal closed on Enter");
    assert_eq!(app.ws().tabs[0].name.as_deref(), Some("build"));

    // Persists across snapshot → restore.
    let json = serde_json::to_string(&persist::snapshot(&app)).unwrap();
    let snap: SessionSnapshot = serde_json::from_str(&json).unwrap();
    let (tx2, _rx2) = std::sync::mpsc::channel();
    let restored = App::from_snapshot(snap, tx2).unwrap();
    assert_eq!(restored.ws().tabs[0].name.as_deref(), Some("build"));

    // Clearing the name (empty on Enter) reverts to the number.
    app.open_tab_rename(0);
    for _ in 0.."build".len() {
        app.handle_event(code(KeyCode::Backspace));
    }
    app.handle_event(code(KeyCode::Enter));
    assert_eq!(app.ws().tabs[0].name, None, "empty name clears the label");

    // The orchestration board (a dashboard tab) cannot be renamed.
    app.run_cmd(crate::app::keys::Cmd::OpenBoard);
    let board_idx = app.ws().active_tab;
    assert!(app.ws().tabs[board_idx].is_orch());
    app.open_tab_rename(board_idx);
    assert!(app.tab_rename.is_none(), "dashboard tab is not renameable");
}

#[test]
fn fork_down_stacks_the_fork_below_and_the_menu_offers_both_directions() {
    let _env = crate::persist::test_env("fork-pane-down");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let src = app.layout().focus;
    {
        let st = app.status.get_mut(&src).unwrap();
        st.agent = "claude".into();
        st.agent_session = Some(AgentSession {
            agent: "claude".into(),
            session_id: "sess-down".into(),
        });
    }
    app.open_pane_menu(src, 1, 1);
    let items = app.pane_menu_items();
    assert!(
        items.contains(&PaneMenuItem::ForkPane),
        "Fork Right is offered"
    );
    assert!(
        items.contains(&PaneMenuItem::ForkPaneDown),
        "Fork Down is offered"
    );
    app.pane_menu_action(PaneMenuItem::ForkPaneDown);

    let fork = app.layout().focus;
    assert_ne!(fork, src, "the fork is focused");
    let area = Rect::new(0, 0, 120, 40);
    let rs = app.layout().pane_rect(area, src).unwrap();
    let rf = app.layout().pane_rect(area, fork).unwrap();
    assert_eq!(
        (rf.x, rf.width),
        (rs.x, rs.width),
        "the fork shares the column"
    );
    assert!(rf.y > rs.y, "the fork sits below its source");

    // The shortcut forks the focused pane downward too.
    app.layout_mut().focus = src;
    app.run_cmd(crate::app::keys::Cmd::ForkSessionDown);
    assert_eq!(app.layout().len(), 3, "Ctrl+Space F forks again");

    // A plain shell offers neither fork row.
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut plain = App::new(80, 24, tx).unwrap();
    let pane = plain.layout().focus;
    plain.open_pane_menu(pane, 1, 1);
    let items = plain.pane_menu_items();
    assert!(!items.contains(&PaneMenuItem::ForkPane));
    assert!(!items.contains(&PaneMenuItem::ForkPaneDown));
}

#[test]
fn move_menu_offers_beside_and_below_every_other_pane_in_the_workspace() {
    let _env = crate::persist::test_env("pane-move-next-to-menu");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let a = app.layout().focus;
    app.split(Axis::Col);
    let b = app.layout().focus;
    app.run_cmd(crate::app::keys::Cmd::NewTab);
    let c = app.layout().focus;
    app.workspaces[0].active_tab = 0;

    let targets = app.pane_move_targets(a);
    let label = |target: MoveTarget| {
        targets
            .iter()
            .find(|(t, _)| *t == target)
            .map(|(_, label)| label.clone())
    };
    let below_b = label(MoveTarget::NextTo {
        pane: b,
        axis: Axis::Row,
    })
    .expect("below b");
    assert!(below_b.starts_with("Below "), "{below_b}");
    assert!(below_b.contains(&b.0.to_string()), "{below_b}");
    assert!(label(MoveTarget::NextTo {
        pane: b,
        axis: Axis::Col
    })
    .is_some());
    let beside_c = label(MoveTarget::NextTo {
        pane: c,
        axis: Axis::Col,
    })
    .expect("beside c");
    assert!(
        beside_c.ends_with(" · #2"),
        "another tab's pane names its tab: {beside_c}"
    );
    assert!(
        label(MoveTarget::NextTo {
            pane: a,
            axis: Axis::Col
        })
        .is_none(),
        "a pane is never offered next to itself"
    );
    let first_pane_row = targets
        .iter()
        .position(|(t, _)| matches!(t, MoveTarget::NextTo { .. }))
        .unwrap();
    assert_eq!(
        targets[first_pane_row].0,
        MoveTarget::NextTo {
            pane: b,
            axis: Axis::Col
        },
        "panes in the current tab come first"
    );
}

#[test]
fn move_next_to_a_pane_in_another_tab_collapses_the_emptied_source_tab() {
    let _env = crate::persist::test_env("pane-move-next-to-tab");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let a = app.layout().focus;
    app.run_cmd(crate::app::keys::Cmd::NewTab);
    let b = app.layout().focus;
    app.run_cmd(crate::app::keys::Cmd::NewTab);
    let c = app.layout().focus;

    // `a` is alone in tab 0; moving it below `c` removes tab 0, so `c`'s tab
    // shifts from index 2 to 1.
    let moved = app
        .move_pane_to_tab(
            a,
            MoveTarget::NextTo {
                pane: c,
                axis: Axis::Row,
            },
        )
        .unwrap();
    assert_eq!(moved.tab, 1);
    assert_eq!(app.ws().tabs.len(), 2);
    assert_eq!(app.ws().active_tab, 1);
    assert!(app.ws().tabs[0].layout.contains(b));
    assert!(app.ws().tabs[1].layout.contains(a) && app.ws().tabs[1].layout.contains(c));
    assert_eq!(app.layout().focus, a);
    let area = Rect::new(0, 0, 120, 40);
    assert!(
        app.layout().pane_rect(area, a).unwrap().y > app.layout().pane_rect(area, c).unwrap().y
    );
    assert!(app.panes.contains_key(&a), "the moved pane keeps its PTY");

    assert_eq!(
        app.move_pane_to_tab(
            a,
            MoveTarget::NextTo {
                pane: a,
                axis: Axis::Col
            }
        ),
        Err(PaneMoveError::SamePane)
    );
    let before = app.ws().tabs[1].layout.leaves();
    assert_eq!(
        app.move_pane_to_tab(
            a,
            MoveTarget::NextTo {
                pane: PaneId(u32::MAX),
                axis: Axis::Col
            }
        ),
        Err(PaneMoveError::TargetPaneNotFound)
    );
    assert_eq!(
        app.workspaces[0].tabs[1].layout.leaves(),
        before,
        "failure is atomic"
    );
}

#[test]
fn moving_a_pane_to_another_workspace_keeps_the_source_view_and_the_process() {
    let _env = crate::persist::test_env("pane-move-workspace");
    let (mut app, panes) = app_with_workspaces(&[3, 1]);
    let moved = panes[0][0];
    let runtime = app.panes[&moved].terminal_runtime().unwrap().terminal_id;
    let cwd = app.panes[&moved].cwd.clone();
    app.workspaces[0].tabs[0].name = Some("server".into());
    let tab_id = app.workspaces[0].tabs[0].id.clone();
    // The source shows its last tab, which the removed first tab shifts.
    app.workspaces[0].active_tab = 2;
    app.active_ws = 1;
    let destination = app.workspaces[1].id.clone();

    let result = app
        .move_pane_to_tab(
            moved,
            MoveTarget::Workspace {
                id: destination.clone(),
                tab: None,
            },
        )
        .unwrap();

    assert_eq!((result.workspace, result.tab), (1, 1));
    assert_eq!(app.workspaces.len(), 2);
    assert_eq!(app.workspaces[0].tabs.len(), 2);
    assert_eq!(app.workspaces[0].active_tab, 1);
    assert_eq!(
        app.workspaces[0].tabs[1].layout.focus, panes[0][2],
        "the source workspace still shows the same tab"
    );
    let tab = &app.workspaces[1].tabs[1];
    assert_eq!(tab.layout.leaves(), vec![moved]);
    assert_eq!(tab.name.as_deref(), Some("server"), "the tab name travels");
    assert_eq!(tab.id, tab_id, "and so does its public ID");
    assert_eq!((app.active_ws, app.layout().focus), (1, moved));
    assert_eq!(
        app.panes[&moved].terminal_runtime().unwrap().terminal_id,
        runtime,
        "the process was not restarted"
    );
    assert_eq!(app.panes[&moved].cwd, cwd);

    // Focus history leads back to the pane the user was on.
    app.focus_history_back();
    assert_eq!(app.layout().focus, panes[1][0]);

    // Beside a pane and into an existing tab, back in the first workspace.
    let result = app
        .move_pane_to_tab(
            moved,
            MoveTarget::NextTo {
                pane: panes[0][1],
                axis: Axis::Row,
            },
        )
        .unwrap();
    assert_eq!((result.workspace, result.tab), (0, 0));
    assert_eq!(
        app.workspaces[0].tabs[0].layout.leaves(),
        vec![panes[0][1], moved]
    );
    let result = app
        .move_pane_to_tab(
            moved,
            MoveTarget::Workspace {
                id: destination,
                tab: Some(0),
            },
        )
        .unwrap();
    assert_eq!((result.workspace, result.tab), (1, 0));
    assert_eq!(
        app.workspaces[1].tabs[0].layout.leaves(),
        vec![panes[1][0], moved]
    );
    assert_eq!(app.workspaces[0].tabs[0].layout.leaves(), vec![panes[0][1]]);
}

#[test]
fn moving_the_last_pane_out_closes_its_workspace() {
    let _env = crate::persist::test_env("pane-move-last");
    // The emptied workspace is before, then after, the destination.
    for (source, destination, expected) in [(0, 2, 1), (2, 0, 0)] {
        let (mut app, panes) = app_with_workspaces(&[1, 1, 1]);
        let moved = panes[source][0];
        let root = app.workspaces[source].cwd.clone();
        let floor = crate::ipc::api::current_sequence(&app.events);
        let target = app.workspaces[destination].id.clone();
        let kept = app.workspaces[1].id.clone();

        let result = app
            .move_pane_to_tab(
                moved,
                MoveTarget::Workspace {
                    id: target.clone(),
                    tab: None,
                },
            )
            .unwrap();

        assert_eq!((result.workspace, result.tab), (expected, 1));
        assert_eq!(app.workspaces.len(), 2);
        assert!(app.workspaces.iter().any(|ws| ws.id == kept));
        assert_eq!(app.workspaces[expected].id, target);
        assert_eq!((app.active_ws, app.layout().focus), (expected, moved));
        assert!(app.panes.contains_key(&moved));
        assert!(
            !app.automatic_workspace_open_is_suppressed(&root),
            "a move is not a request to keep the folder closed"
        );
        let events = crate::ipc::api::replayed_events_after(&app.events, floor)
            .into_iter()
            .filter(|event| event["event"] == "workspace.closed" || event["event"] == "pane.moved")
            .map(|event| (event["event"].clone(), event["data"].clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            events,
            vec![
                (
                    "workspace.closed".into(),
                    serde_json::json!({"workspace": source.to_string()})
                ),
                (
                    "pane.moved".into(),
                    serde_json::json!({
                        "pane": moved.0.to_string(),
                        "workspace": expected.to_string(),
                        "tab": "2",
                    })
                ),
            ]
        );
    }
}

#[test]
fn a_workspace_left_with_a_dashboard_stays_open() {
    let _env = crate::persist::test_env("pane-move-dashboard");
    let (mut app, panes) = app_with_workspaces(&[1, 1]);
    app.open_mission_control(0);
    let (source, target) = (app.workspaces[0].id.clone(), app.workspaces[1].id.clone());

    let result = app
        .move_pane_to_tab(
            panes[0][0],
            MoveTarget::Workspace {
                id: target,
                tab: None,
            },
        )
        .unwrap();

    assert_eq!((result.workspace, result.tab), (1, 1));
    assert_eq!(app.workspaces.len(), 2);
    assert_eq!(app.workspaces[0].id, source);
    assert_eq!(app.workspaces[0].tabs.len(), 1);
    assert_eq!(app.workspaces[0].active_tab, 0);
    assert!(!app.workspaces[0].tabs[0].is_renameable());
}

#[test]
fn a_workspace_move_is_refused_before_anything_changes() {
    let _env = crate::persist::test_env("pane-move-workspace-refused");
    let (mut app, panes) = app_with_workspaces(&[1, 1]);
    let pane = panes[0][0];
    app.open_mission_control(1);
    let id = app.workspaces[1].id.clone();
    let target = |id: &str, tab| MoveTarget::Workspace { id: id.into(), tab };
    for (target, error) in [
        (target("gone", None), PaneMoveError::WorkspaceNotFound),
        (target(&id, Some(1)), PaneMoveError::TargetNotPaneTab),
        (target(&id, Some(9)), PaneMoveError::TargetOutOfRange),
        (target(&app.workspaces[0].id, None), PaneMoveError::NoChange),
    ] {
        assert_eq!(app.move_pane_to_tab(pane, target), Err(error));
        assert_eq!(app.workspaces[0].tabs[0].layout.leaves(), vec![pane]);
    }

    let identity = crate::platform::directory_identity(&app.workspaces[1].cwd).unwrap();
    app.worktree_deletes_inflight.insert(
        "remove".into(),
        PendingWorktreeDelete::capture(app.workspaces[1].cwd.clone(), identity).unwrap(),
    );
    assert_eq!(
        app.move_pane_to_tab(pane, target(&id, None)),
        Err(PaneMoveError::WorkspaceDeleting)
    );
    app.active_ws = 0;
    assert!(
        app.pane_move_targets(pane).is_empty(),
        "a workspace being deleted is not offered"
    );
    assert_eq!(app.workspaces.len(), 2);
}

/// The menu keeps working when workspaces change while it is open.
#[test]
fn move_menu_sends_a_pane_to_the_workspace_it_names() {
    let _env = crate::persist::test_env("pane-move-workspace-menu");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let (mut app, panes) = app_with_workspaces(&[1, 1, 1]);
    let pane = panes[0][0];
    app.active_ws = 0;
    app.workspaces[1].name = "api".into();
    app.workspaces[2].name = "web".into();
    let web = app.workspaces[2].id.clone();
    let labels = |app: &App| {
        app.pane_move_targets(pane)
            .into_iter()
            .map(|(_, label)| label)
            .collect::<Vec<_>>()
    };
    assert_eq!(labels(&app), ["New Tab in api", "New Tab in web"]);
    app.workspaces[2].name = "api".into();
    let folder = crate::persist::config_dir();
    let folder = folder.file_name().unwrap().to_string_lossy();
    assert_eq!(
        labels(&app),
        [
            format!("New Tab in api ({folder})"),
            format!("New Tab in api ({folder})")
        ],
        "equal names show their parent folder"
    );
    app.workspaces[2].name = "web".into();

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    app.open_pane_menu(pane, 6, 6);
    app.pane_menu.as_mut().unwrap().move_open = true;
    app.hover = None;
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let row = app
        .active_frame
        .pane_menu_tab_rects
        .iter()
        .find(|(target, _)| matches!(target, MoveTarget::Workspace { id, .. } if *id == web))
        .map(|(_, rect)| *rect)
        .expect("the other workspace is listed");
    // `api` closes while the menu is open, so `web` is now at its index.
    app.close_workspace(1);
    app.pane_menu_click(row.x + 1, row.y);

    assert!(app.pane_menu.is_none());
    assert_eq!(app.workspaces.len(), 1, "the emptied source closed");
    assert_eq!(app.ws().id, web);
    assert_eq!(app.layout().leaves(), vec![pane]);
}

#[test]
fn fork_pane_splits_a_fork_capable_agent() {
    let _env = crate::persist::test_env("fork-pane");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let src = app.layout().focus;
    let before = app.layout().len();

    // A plain pane can't fork: no agent, no session.
    assert!(!app.fork_pane(src), "non-agent pane does not fork");
    assert_eq!(app.layout().len(), before);

    // Mark it as a live Claude pane with a known session id (as the hook
    // would), then fork: a new pane splits in beside it, source untouched.
    {
        let st = app.status.get_mut(&src).unwrap();
        st.agent = "claude".into();
        st.agent_session = Some(AgentSession {
            agent: "claude".into(),
            session_id: "sess-abc".into(),
        });
    }
    assert!(app.fork_pane(src), "fork-capable agent forks");
    assert_eq!(app.layout().len(), before + 1, "a fork pane was spawned");
    // Both the source and the new fork pane are present in the same tab.
    let leaves = app.layout().leaves();
    assert!(leaves.contains(&src), "source pane survives the fork");
    assert_eq!(leaves.len(), before + 1);
    // The focused (new) pane is tagged as the same agent.
    let new = app.layout().focus;
    assert_ne!(new, src);
    assert_eq!(app.status.get(&new).unwrap().agent, "claude");
}

#[test]
fn fork_pane_splits_a_grok_session() {
    let _env = crate::persist::test_env("fork-pane-grok");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let src = app.layout().focus;
    {
        let st = app.status.get_mut(&src).unwrap();
        st.agent = "grok".into();
        st.agent_session = Some(AgentSession {
            agent: "grok".into(),
            session_id: "sess-grok".into(),
        });
    }
    assert!(app.fork_pane(src), "grok sessions fork natively");
    let new = app.layout().focus;
    assert_ne!(new, src);
    assert_eq!(app.status.get(&new).unwrap().agent, "grok");
    assert_eq!(
        app.status
            .get(&src)
            .unwrap()
            .agent_session
            .as_ref()
            .unwrap()
            .session_id,
        "sess-grok"
    );
}

#[test]
fn codex_pane_menu_offers_and_runs_native_fork() {
    let _env = crate::persist::test_env("fork-codex-pane-menu");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let src = app.layout().focus;
    let before = app.layout().len();
    {
        let st = app.status.get_mut(&src).unwrap();
        st.agent = "codex".into();
        st.agent_session = Some(AgentSession {
            agent: "codex".into(),
            session_id: "019c1234-abcd-7890-abcd-ef0123456789".into(),
        });
    }

    app.open_pane_menu(src, 1, 1);
    assert!(
        app.pane_menu_items().contains(&PaneMenuItem::ForkPane),
        "right-click menu exposes fork for Codex"
    );
    app.pane_menu_action(PaneMenuItem::ForkPane);

    assert_eq!(app.layout().len(), before + 1, "Codex fork opens a pane");
    let fork = app.layout().focus;
    assert_ne!(fork, src);
    assert_eq!(app.status.get(&fork).unwrap().agent, "codex");
}

#[test]
fn codex_pane_menu_hides_fork_without_an_exact_session() {
    let _env = crate::persist::test_env("fork-codex-menu-unbound");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.status.get_mut(&pane).unwrap().agent = "codex".into();

    app.open_pane_menu(pane, 1, 1);

    assert!(
        !app.pane_menu_items().contains(&PaneMenuItem::ForkPane),
        "Codex needs the exact session bound to this pane before Fork is offered"
    );
}

// The pane context menu keeps the running-command overlay available. The
// command comes from the OS, not the screen, because an agent's own UI can
// elide characters before they ever reach luvus.
#[test]
fn pane_menu_shows_the_real_running_command() {
    use ratatui::{backend::TestBackend, Terminal};
    let _env = crate::persist::test_env("cmd-inspect");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    // Split first so this continues to exercise the same live child process
    // setup as the pane-title regression tests.
    app.split(Axis::Col);
    let id = app.layout().focus;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(!remaining.is_zero(), "the split pane never became ready");
        match rx.recv_timeout(remaining) {
            Ok(AppEvent::PtyReady { id: ready, .. }) if ready == id => break,
            Ok(AppEvent::PtyExit(exited)) if exited == id => {
                panic!("the split pane exited before becoming ready")
            }
            Ok(_) => {}
            Err(error) => panic!("the split pane never became ready: {error}"),
        }
    }
    // The right-click menu action remains the explicit path to inspection.
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(app.cmd_inspect.is_none());
    app.open_pane_menu(id, 1, 1);
    assert!(
        app.pane_menu_items().contains(&PaneMenuItem::RunningCmd),
        "the pane menu offers running-command inspection"
    );
    app.pane_menu_action(PaneMenuItem::RunningCmd);
    let c = app.cmd_inspect.as_ref().expect("the overlay opened");
    assert_eq!(c.pane, id);
    // The pane's own shell is the root of the tree, with its real argv.
    assert!(
        c.procs.first().is_some_and(|p| p.depth == 0),
        "the pane's shell is the root: {:?}",
        c.procs
    );
    // It renders, and any key dismisses it.
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    app.handle_event(key('q', KeyModifiers::NONE));
    assert!(app.cmd_inspect.is_none(), "any key closes the overlay");
}
