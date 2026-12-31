use super::*;

/// A secondary or differently sized client must not overwrite the active
/// client's dock-divider hit targets. After projections at a much smaller
/// and a much larger size, `begin_dock_resize` still grabs the recorded row.
#[test]
fn render_projection_preserves_active_dock_dividers() {
    let _env = crate::persist::test_env("dock-divider-projection");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents];
    app.sidebars.left.visible = true;
    app.sidebars.left.weights = Vec::new();

    let area = Rect::new(0, 0, 120, 40);
    let mut buffer = Buffer::empty(area);
    let mut target = RenderTarget::new(&mut buffer, area);
    render_into(&mut target, &mut app);

    let recorded = app.dock_dividers.clone();
    assert!(
        !recorded.is_empty(),
        "two stacked docks publish a divider hit target"
    );
    let (side, _, dy) = recorded[0];
    let col = match side {
        Side::Left => app.left_seam.expect("left seam after render").x,
        Side::Right => app.right_seam.expect("right seam after render").x,
    };

    let small = Rect::new(0, 0, 40, 12);
    let mut small_buffer = Buffer::empty(small);
    let mut small_target = RenderTarget::new(&mut small_buffer, small);
    render_projection(&mut small_target, &mut app);
    assert_eq!(
        app.dock_dividers, recorded,
        "a smaller projection cannot replace the active divider hits"
    );

    let large = Rect::new(0, 0, 200, 80);
    let mut large_buffer = Buffer::empty(large);
    let mut large_target = RenderTarget::new(&mut large_buffer, large);
    render_projection(&mut large_target, &mut app);
    assert_eq!(
        app.dock_dividers, recorded,
        "a larger projection cannot replace the active divider hits"
    );

    assert!(
        app.begin_dock_resize(col, dy),
        "the recorded divider row is still a hit target after projection"
    );
}

#[test]
fn early_projection_returns_do_not_export_stale_geometry() {
    let _env = crate::persist::test_env("early-projection-geometry");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.open_settings();

    let stale = Rect::new(5, 4, 12, 3);
    let assert_empty_projection = |projection: ClientProjection| {
        assert!(projection.pane_content.is_empty());
        assert_eq!(projection.shell_dock, None);
        assert_eq!(projection.left_seam, None);
        assert_eq!(projection.right_seam, None);
        assert_eq!(projection.main_area, Rect::ZERO);
        assert_eq!(projection.pane_area, Rect::ZERO);
        assert_eq!(projection.shell_overlay, None);
        assert_eq!(projection.session_slot, None);
        assert_eq!(projection.session_button, None);
    };
    let seed_stale_geometry = |app: &mut App| {
        app.client_shell_dock_rect = Some(stale);
        app.left_seam = Some(stale);
        app.right_seam = Some(stale);
        app.last_main_area = stale;
        app.last_pane_area = stale;
        app.named_session_slot_rect = Some(stale);
        app.named_session_button_rect = Some(stale);
        app.settings_modal_rect = Some(stale);
    };

    seed_stale_geometry(&mut app);
    let small = Rect::new(0, 0, 20, 5);
    let mut small_buffer = Buffer::empty(small);
    assert_empty_projection(render_projection(
        &mut RenderTarget::new(&mut small_buffer, small),
        &mut app,
    ));
    assert_eq!(app.left_seam, Some(stale));

    app.workspaces.clear();
    seed_stale_geometry(&mut app);
    let normal = Rect::new(0, 0, 80, 24);
    let mut normal_buffer = Buffer::empty(normal);
    assert_empty_projection(render_projection(
        &mut RenderTarget::new(&mut normal_buffer, normal),
        &mut app,
    ));
    assert_eq!(app.named_session_button_rect, Some(stale));
}

#[test]
fn machine_capability_without_profiles_preserves_native_workspace_rendering() {
    let _env = crate::persist::test_env("machine-native-workspaces");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    // The pane's shell can print its banner between the two renders. Use a
    // screen that shell does not write to.
    let (response, _response_rx) = std::sync::mpsc::channel();
    let focus = app.layout().focus;
    let pane = app.panes.get_mut(&focus).expect("a pane");
    let (cols, lines) = pane.size();
    pane.engine = crate::terminal::vt::create_engine(
        crate::terminal::vt::VtEngineKind::Alacritty,
        cols,
        lines,
        response,
        4 * 1024 * 1024,
        crate::terminal::appearance::PaneAppearance::default(),
    );
    let area = Rect::new(0, 0, 120, 40);
    let mut before = Buffer::empty(area);
    render_projection(&mut RenderTarget::new(&mut before, area), &mut app);
    app.client_machine_capable = true;
    app.client_shell_owns_workspaces = false;
    let mut after = Buffer::empty(area);
    let projection = render_projection(&mut RenderTarget::new(&mut after, area), &mut app);
    assert_eq!(
        before, after,
        "machine capability must not redesign the ordinary workspace dock"
    );
    assert!(projection.shell_dock.is_some());
}

#[test]
fn passive_projection_reports_session_button_without_moving_active_hit_target() {
    let _env = crate::persist::test_env("machine-session-button-projection");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(140, 40, tx).unwrap();
    app.server_mode = true;
    app.client_machine_capable = true;
    app.client_shell_owns_workspaces = true;

    let desktop = Rect::new(0, 0, 140, 40);
    let mut desktop_buffer = Buffer::empty(desktop);
    render_into(
        &mut RenderTarget::new(&mut desktop_buffer, desktop),
        &mut app,
    );
    let active = app
        .named_session_button_rect
        .expect("active server publishes its named-session control");
    let active_slot = app
        .named_session_slot_rect
        .expect("active server publishes the complete session slot");

    let secondary = Rect::new(0, 0, 100, 30);
    let mut secondary_buffer = Buffer::empty(secondary);
    let projection = render_projection(
        &mut RenderTarget::new(&mut secondary_buffer, secondary),
        &mut app,
    );

    assert!(
        projection.session_button.is_some(),
        "machine shell receives the owner-local named-session control"
    );
    assert!(
        projection.session_slot.is_some(),
        "machine shell receives the complete owner-local session slot"
    );
    assert_eq!(
        app.named_session_button_rect,
        Some(active),
        "a passive machine projection cannot replace active-client input geometry"
    );
    assert_eq!(
        app.named_session_slot_rect,
        Some(active_slot),
        "a passive machine projection cannot replace the active session slot"
    );
}

#[test]
fn endpoint_projection_leaves_session_chrome_blank_and_inert() {
    let _env = crate::persist::test_env("machine-session-chrome-owner");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.server_mode = true;
    app.client_machine_capable = true;
    app.client_shell_owns_workspaces = true;
    app.client_shell_owns_session_chrome = true;

    let area = Rect::new(0, 0, 120, 40);
    let mut buffer = Buffer::empty(area);
    let projection = render_projection(&mut RenderTarget::new(&mut buffer, area), &mut app);

    let slot = projection
        .session_slot
        .expect("remote endpoint reserves the local session slot");
    assert_eq!(projection.session_button, None);
    assert!(
        (slot.x..slot.right()).all(|x| buffer[(x, slot.y)].symbol() == " "),
        "remote endpoint pixels must not leak a backing-session label into the slot"
    );
}

#[test]
fn machine_rows_follow_the_workspace_dock_without_mutating_active_geometry() {
    let _env = crate::persist::test_env("machine-slot-projection");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.sidebars.left.visible = false;
    app.sidebars.right.visible = true;
    app.sidebars.right.docks = vec![DockKind::Workspaces];
    app.client_machine_capable = true;
    app.client_shell_owns_workspaces = true;
    let pane = app.layout().focus;
    let pty_size = app.panes[&pane].size();

    let area = Rect::new(0, 0, 120, 40);
    let mut buffer = Buffer::empty(area);
    let mut target = RenderTarget::new(&mut buffer, area);
    let projection = render_projection(&mut target, &mut app);
    let slot = projection
        .shell_dock
        .expect("machine-aware client owns the right Workspaces dock");
    let expected_height = area.height - 1 - SIDEBAR_CHROME_ROWS;
    assert_eq!(slot.y, area.y + SIDEBAR_CHROME_ROWS);
    assert_eq!(slot.height, expected_height);
    assert!(slot.x > area.width / 2);
    assert_eq!(app.panes[&pane].size(), pty_size);
    assert!(app.client_shell_dock_rect.is_none());

    app.config.layout.workspace_paths = false;
    let mut compact = Buffer::empty(area);
    let mut target = RenderTarget::new(&mut compact, area);
    let projection = render_projection(&mut target, &mut app);
    assert_eq!(
        projection
            .shell_dock
            .expect("hidden paths retain the client-owned Workspaces dock")
            .height,
        expected_height
    );

    let mut remote = Buffer::empty(area);
    let mut target = RenderTarget::new(&mut remote, area);
    let projection = render_projection(&mut target, &mut app);
    let dock = projection
        .shell_dock
        .expect("projection keeps the complete client-owned dock");
    assert_eq!(dock.height, expected_height);
    assert_eq!(remote[(dock.x + 2, dock.y)].symbol(), " ");
    assert_eq!(app.panes[&pane].size(), pty_size);
}

#[test]
fn machine_projection_reports_modal_bounds_semantically() {
    let _env = crate::persist::test_env("machine-overlay-projection");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.client_machine_capable = true;
    app.client_shell_owns_workspaces = true;
    app.open_settings();

    let area = Rect::new(0, 0, 120, 40);
    let mut buffer = Buffer::empty(area);
    let projection = render_projection(&mut RenderTarget::new(&mut buffer, area), &mut app);
    let overlay = projection
        .shell_overlay
        .expect("open settings publishes an overlay rectangle");
    assert!(overlay.width > 0 && overlay.height > 0);
    assert!(area.contains(overlay.as_position()));
    assert!(overlay.right() <= area.right());
    assert!(overlay.bottom() <= area.bottom());
}

#[test]
fn session_delete_confirmation_publishes_drawn_overlay_bounds() {
    let _env = crate::persist::test_env("session-delete-overlay-projection");
    let area = Rect::new(0, 0, 120, 40);
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(area.width, area.height, tx).unwrap();
    app.client_machine_capable = true;
    app.client_shell_owns_workspaces = true;
    app.named_session_menu = Some(crate::app::session_menu::NamedSessionMenu {
        generation: 1,
        rows: vec![],
        cursor: 0,
        scroll: 0,
        loading: false,
        prompt: None,
        error: None,
        preparing: false,
    });
    app.session_delete_confirm = Some("review".into());
    let mut buffer = Buffer::empty(area);
    let mut target = RenderTarget::new(&mut buffer, area);
    let projection = render_projection(&mut target, &mut app);
    let dock = projection.shell_dock.unwrap();
    let modal = projection.shell_overlay.unwrap();
    assert!(modal.width > 0 && modal.height > 0);
    assert!(modal.right() > dock.x && modal.x < dock.right());
    assert!(target.overlay_dims_background());
    assert!(target.overlay_owns_input());
    assert_eq!(buffer[(modal.x, modal.y)].symbol(), "┌");
}

#[test]
fn machine_picker_projects_only_its_native_modal_rectangle() {
    let _env = crate::persist::test_env("machine-picker-overlay-projection");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.client_machine_capable = true;
    app.client_shell_owns_workspaces = true;
    app.open_folder_picker();

    let area = Rect::new(0, 0, 120, 40);
    let mut buffer = Buffer::empty(area);
    let projection = render_projection(&mut RenderTarget::new(&mut buffer, area), &mut app);
    assert_eq!(
        projection.shell_overlay,
        Some(workspace_picker_modal_rect(area, false)),
        "the owner-local dock remains visible outside the picker"
    );
    assert_ne!(projection.shell_overlay, Some(area));
}

#[test]
fn toast_outside_workspaces_does_not_enlarge_the_menu_overlay() {
    let _env = crate::persist::test_env("workspace-menu-toast");
    let area = Rect::new(0, 0, 160, 46);
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(area.width, area.height, tx).unwrap();
    app.client_machine_capable = true;
    app.client_shell_owns_workspaces = true;
    app.open_ws_menu(0, 2, 4);
    let mut buffer = Buffer::empty(area);
    let mut target = RenderTarget::new(&mut buffer, area);
    let menu_only = render_projection(&mut target, &mut app);
    let menu = menu_only.shell_overlay.unwrap();
    let dock = menu_only.shell_dock.unwrap();
    assert!(!menu.intersection(dock).is_empty());

    app.show_toast("Copied");
    let with_toast = render_projection(&mut target, &mut app);
    assert!(target.overlay_owns_input());
    assert_eq!(with_toast.shell_overlay, Some(menu));
    assert!(buffer.content.iter().any(|cell| cell.symbol() == "✓"));
}

#[test]
fn long_toast_keeps_dock_rows_visible_below_a_workspace_menu() {
    let _env = crate::persist::test_env("workspace-menu-long-toast");
    let area = Rect::new(0, 0, 160, 46);
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(area.width, area.height, tx).unwrap();
    app.client_machine_capable = true;
    app.client_shell_owns_workspaces = true;
    let mut layout = app.sidebars.to_config();
    layout.left.docks = vec!["workspaces".into()];
    for right in [false, true] {
        if right {
            std::mem::swap(&mut layout.left, &mut layout.right);
        }
        app.sidebars = crate::app::Sidebars::from_config(&layout);
        app.open_ws_menu(0, if right { 137 } else { 2 }, 4);
        let mut buffer = Buffer::empty(area);
        let projection = render_projection(&mut RenderTarget::new(&mut buffer, area), &mut app);
        let menu = projection.shell_overlay.unwrap();
        let dock = projection.shell_dock.unwrap();
        assert!(!menu.intersection(dock).is_empty());
        assert!(menu.bottom() < 41 && dock.bottom() > 44);
        let toast_row = 42;
        let dock_row: Vec<_> = (dock.x..dock.right())
            .map(|x| buffer[(x, toast_row)].clone())
            .collect();

        app.show_toast(format!("Copied {}", "x".repeat(160)));
        buffer.reset();
        let mut target = RenderTarget::new(&mut buffer, area);
        let with_toast = render_projection(&mut target, &mut app);
        assert!(target.overlay_owns_input());
        assert_eq!(with_toast.shell_overlay, Some(menu));
        assert!((dock.x..dock.right())
            .map(|x| &buffer[(x, toast_row)])
            .eq(dock_row.iter()));
        let row: String = (area.x..area.right())
            .map(|x| buffer[(x, toast_row)].symbol())
            .collect();
        assert!(row.contains("✓ Copied") && row.contains('…'), "{row}");
        app.toast = None;
    }
}

#[test]
fn global_overlays_preserve_uncovered_workspace_rows() {
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let _env = crate::persist::test_env("global-overlay-projection");
    let (tx, _rx) = std::sync::mpsc::channel();
    let area = Rect::new(0, 0, 160, 46);
    let mut app = App::new(area.width, area.height, tx).unwrap();
    app.client_machine_capable = true;
    app.client_shell_owns_workspaces = true;
    let mut buffer = Buffer::empty(area);
    for (key, expected) in [
        ('/', Rect::new(30, 3, 100, 40)),
        ('?', Rect::new(32, 7, 96, 32)),
        ('M', Rect::new(50, 1, 60, 44)),
    ] {
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char(' '),
            KeyModifiers::CONTROL,
        )));
        app.handle_event(AppEvent::Key(KeyEvent::from(KeyCode::Char(key))));
        let mut target = RenderTarget::new(&mut buffer, area);
        let projection = render_projection(&mut target, &mut app);
        assert_eq!(projection.shell_overlay, Some(expected), "prefix+{key}");
        assert!(target.overlay_dims_background(), "prefix+{key}");
        let dock = projection
            .shell_dock
            .expect("desktop still reserves the dock");
        assert!(dock.right() <= expected.x, "dock lies outside prefix+{key}");
        assert_eq!(buffer[(expected.x, expected.y)].symbol(), "┌");
        app.handle_event(AppEvent::Key(KeyEvent::from(KeyCode::Esc)));
        let mut target = RenderTarget::new(&mut buffer, area);
        let closed = render_projection(&mut target, &mut app);
        assert_eq!(closed.shell_overlay, None, "closed prefix+{key}");
        assert!(!target.overlay_dims_background());
    }
}

#[test]
fn search_projection_includes_file_menu_and_preserves_scope_hits() {
    let _env = crate::persist::test_env("search-menu-projection");
    let (tx, _rx) = std::sync::mpsc::channel();
    let area = Rect::new(0, 0, 160, 46);
    let mut app = App::new(area.width, area.height, tx).unwrap();
    app.open_search();
    app.open_file_path_menu(app.workspaces[0].cwd.join("Cargo.toml"), (138, 30));
    let mut buffer = Buffer::empty(area);
    let mut target = RenderTarget::new(&mut buffer, area);
    render_into(&mut target, &mut app);
    let scope_hits = app.search.as_ref().unwrap().scope_rects.clone();
    let search_rect = Rect::new(30, 3, 100, 40);
    let menu = app
        .menu_scroll
        .popup_rect(crate::app::PopupId::File)
        .unwrap();
    assert!(menu.right() > search_rect.right());
    assert_eq!(target.overlay(), Some(search_rect.union(menu)));

    let passive = Rect::new(0, 0, 100, 30);
    let mut buffer = Buffer::empty(passive);
    let projection = render_projection(&mut RenderTarget::new(&mut buffer, passive), &mut app);
    assert_ne!(projection.shell_overlay, Some(search_rect.union(menu)));
    assert_eq!(app.search.as_ref().unwrap().scope_rects, scope_hits);
    assert_eq!(
        app.menu_scroll.popup_rect(crate::app::PopupId::File),
        Some(menu)
    );
}

#[test]
fn rename_and_board_forms_publish_their_drawn_bounds() {
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{KeyCode, KeyEvent};

    let _env = crate::persist::test_env("rename-board-projection");
    let (tx, _rx) = std::sync::mpsc::channel();
    let area = Rect::new(0, 0, 160, 46);
    let mut app = App::new(area.width, area.height, tx).unwrap();
    app.client_machine_capable = true;
    app.client_shell_owns_workspaces = true;
    for (open, title) in [
        (App::open_orch_form as fn(&mut App), "New task"),
        (|app: &mut App| app.open_tab_rename(0), "Rename tab"),
        (
            |app: &mut App| app.open_pane_rename(app.layout().focus),
            "Rename pane",
        ),
    ] {
        open(&mut app);
        let mut buffer = Buffer::empty(area);
        let mut target = RenderTarget::new(&mut buffer, area);
        let projection = render_projection(&mut target, &mut app);
        assert!(target.overlay_dims_background());
        let dock = projection.shell_dock.unwrap();
        let modal = projection.shell_overlay.unwrap();
        assert!(dock.right() <= modal.x, "{title}: {modal:?}");
        assert_eq!(buffer[(modal.x, modal.y)].symbol(), "┌");
        assert_eq!(
            buffer[(modal.right() - 1, modal.bottom() - 1)].symbol(),
            "┘"
        );
        app.handle_event(AppEvent::Key(KeyEvent::from(KeyCode::Esc)));
        let mut target = RenderTarget::new(&mut buffer, area);
        let closed = render_projection(&mut target, &mut app);
        assert_eq!(closed.shell_overlay, None);
        assert!(!target.overlay_dims_background());
    }
}

#[test]
fn remaining_native_overlays_publish_drawn_bounds() {
    use crate::app::{CmdInspect, FilePrompt, FilePromptKind, OrchStart, OrchStartStep};
    use crate::orch::TaskWorkerMode;
    use crate::ui::theme::State;

    let _env = crate::persist::test_env("native-overlay-bounds");
    let area = Rect::new(0, 0, 160, 46);
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(area.width, area.height, tx).unwrap();
    app.client_machine_capable = true;
    app.client_shell_owns_workspaces = true;
    let pane = app.layout().focus;
    let cwd = app.workspaces[0].cwd.clone();
    let check = |app: &mut App, name: &str| {
        let mut buffer = Buffer::empty(area);
        let projection = render_projection(&mut RenderTarget::new(&mut buffer, area), app);
        let dock = projection.shell_dock.unwrap();
        let modal = projection.shell_overlay.unwrap();
        assert!(dock.right() <= modal.x, "{name} hides the dock: {modal:?}");
        assert_eq!(buffer[(modal.x, modal.y)].symbol(), "┌", "{name}");
        assert_eq!(
            buffer[(modal.right() - 1, modal.bottom() - 1)].symbol(),
            "┘",
            "{name}"
        );
    };

    app.cmd_inspect = Some(CmdInspect {
        pane,
        cwd: cwd.clone(),
        procs: Vec::new(),
        scroll: 0,
    });
    check(&mut app, "command inspection");
    app.cmd_inspect = None;
    app.file_prompt = Some(FilePrompt {
        kind: FilePromptKind::NewFile,
        dir: cwd.clone(),
        target: None,
        buffer: String::new(),
        error: None,
    });
    check(&mut app, "file prompt");
    app.file_prompt = None;
    app.file_delete = Some(cwd.join("fixture.txt"));
    check(&mut app, "file deletion confirmation");
    app.file_delete = None;
    app.open_orch_board();
    let task = app
        .orch
        .add_task("projection fixture".into(), vec![], vec![], None)
        .unwrap();
    for step in [OrchStartStep::Mode, OrchStartStep::Agent] {
        app.orch_start = Some(OrchStart {
            task: task.id.clone(),
            cursor: 0,
            step,
            mode: TaskWorkerMode::Workspace,
            shared_workers: 0,
        });
        check(&mut app, "task start");
    }
    app.orch_start = None;
    app.orch_detail = Some(task.id);
    check(&mut app, "task detail");
    app.orch_detail = None;
    let status = app.status.get_mut(&pane).unwrap();
    status.agent = "claude".into();
    status.state = State::Blocked;
    app.open_mission_control(0);
    app.mission_rows = app.build_mission_rows();
    assert!(!app.mission_rows.is_empty());
    app.mission_detail = Some(0);
    check(&mut app, "Mission Control detail");
    app.mission_detail = None;
    app.mission_answer = Some("fixture".into());
    check(&mut app, "Mission Control answer");
    app.mission_answer = None;
    app.bar.overflow = Some(crate::bar::OverflowPopup {
        region: crate::bar::BarRegion::TopRight,
        keys: vec!["module:status".into()],
        rect: Rect::ZERO,
    });
    check(&mut app, "bar overflow");
}

#[test]
fn workspace_dialogs_preserve_dock_rows_outside_their_bounds() {
    use crate::app::WsMenuItem;
    let _env = crate::persist::test_env("workspace-dialog-projection");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.client_machine_capable = true;
    app.client_shell_owns_workspaces = true;
    let area = Rect::new(0, 0, 120, 40);
    for action in [
        WsMenuItem::NewWorktree,
        WsMenuItem::OpenWorktree,
        WsMenuItem::DeleteWorktree,
        WsMenuItem::Rename,
    ] {
        app.open_ws_menu(0, 2, 4);
        app.ws_menu_action(action);
        let mut buffer = Buffer::empty(area);
        let projection = render_projection(&mut RenderTarget::new(&mut buffer, area), &mut app);
        let overlay = projection.shell_overlay.expect("dialog owns a rectangle");
        assert!(
            overlay.x > 0 && overlay.y > 0,
            "{action:?} covers the dock: {overlay:?}"
        );
        app.handle_event(crate::event::AppEvent::Key(
            ratatui::crossterm::event::KeyEvent::from(ratatui::crossterm::event::KeyCode::Esc),
        ));
    }
}
