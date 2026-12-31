#[test]
fn heading_gutter_ends_where_the_label_begins() {
    use super::{in_heading_gutter, ENDPOINT_HEADING_INDENT};
    let label_column = ENDPOINT_HEADING_INDENT + 2;
    for rect_x in [0u16, 1, 7] {
        // The chevron and the space after it fold the group.
        assert!(in_heading_gutter(rect_x, rect_x + ENDPOINT_HEADING_INDENT));
        assert!(in_heading_gutter(
            rect_x,
            rect_x + ENDPOINT_HEADING_INDENT + 1
        ));
        // The first label character switches endpoints instead.
        assert!(!in_heading_gutter(rect_x, rect_x + label_column));
        assert!(!in_heading_gutter(rect_x, rect_x + label_column + 5));
    }
}

use super::*;

#[test]
fn local_reader_keeps_colors_consumed_before_the_probe_deadline() {
    let mut partial = crate::terminal::theme_probe::ColorAccumulator::default();
    partial.push_sequence(b"\x1b]10;rgb:aa/bb/cc\x07");
    let probe = crate::terminal::theme_probe::ProbeResult {
        colors: None,
        pending: Vec::new(),
        partial: partial.clone(),
    };
    let mut retained = local_reader_partial(&probe);
    retained.push_sequence(b"\x1b]11;rgb:01/02/03\x07");
    let colors = retained
        .complete()
        .expect("foreground retained from the probe completes the late background");
    assert_eq!(colors.fg, [0xaa, 0xbb, 0xcc]);
    assert_eq!(colors.bg, [0x01, 0x02, 0x03]);
}

#[test]
fn background_probe_preface_sets_interest_before_colors() {
    let colors = crate::terminal::theme_probe::TerminalColors {
        fg: [1, 2, 3],
        bg: [4, 5, 6],
        palette: [[0; 3]; 16],
        palette_mask: 0,
    };
    for interest in [SurfaceInterest::Prepared, SurfaceInterest::Suspended] {
        let messages = remote_probe_preface(interest, Some(colors.clone()));
        assert!(matches!(messages[0], ClientMessage::SurfaceInterest(seen) if seen == interest));
        assert!(matches!(
            &messages[1],
            ClientMessage::TerminalColors(Some(seen)) if seen.bg == [4, 5, 6]
        ));
    }
}

#[test]
fn background_interest_arrives_before_cached_colors() {
    let dir = std::env::temp_dir().join(format!("luvus-background-colors-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("s");
    let _ = std::fs::remove_file(&sock);
    let listener = crate::ipc::transport::bind(&sock).unwrap();
    let (app_tx, app_rx) = std::sync::mpsc::channel();
    let terminal_theme = Arc::new(crate::ipc::server::HandshakeProbes::new(true, false));
    std::thread::spawn(move || {
        let conn = crate::ipc::transport::incoming(&listener).next().unwrap();
        crate::ipc::server::handle_client(7, conn, app_tx, terminal_theme);
    });
    let mut client = crate::ipc::transport::connect(&sock).unwrap();
    protocol::write_message(
        &mut client,
        &ClientMessage::Hello {
            version: PROTOCOL_VERSION,
            cols: 80,
            rows: 24,
        },
    )
    .unwrap();
    let mut reader = std::io::BufReader::new(client.clone());
    assert!(matches!(
        protocol::read_message::<_, ServerMessage>(&mut reader).unwrap(),
        ServerMessage::Welcome { error: None, .. }
    ));
    assert!(matches!(
        protocol::read_message::<_, ServerMessage>(&mut reader).unwrap(),
        ServerMessage::Ready {
            probe_terminal: true,
            ..
        }
    ));
    assert!(matches!(
        protocol::read_message::<_, ServerMessage>(&mut reader).unwrap(),
        ServerMessage::EndpointIdentity { .. }
    ));
    protocol::write_message(
        &mut client,
        &ClientMessage::SurfaceInterest(SurfaceInterest::Suspended),
    )
    .unwrap();
    protocol::write_message(
        &mut client,
        &ClientMessage::TerminalColors(Some(crate::terminal::theme_probe::TerminalColors {
            fg: [1, 1, 1],
            bg: [2, 2, 2],
            palette: [[0; 3]; 16],
            palette_mask: 0,
        })),
    )
    .unwrap();
    let event = app_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("background handshake must register without taking the display");
    match event {
        crate::event::AppEvent::ClientConnected {
            interest,
            colors_known,
            terminal_colors,
            ..
        } => {
            assert_eq!(interest, SurfaceInterest::Suspended);
            assert!(colors_known);
            assert_eq!(terminal_colors.unwrap().bg, [2, 2, 2]);
        }
        _ => panic!("background handshake did not register the suspended client"),
    }
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_dir(&dir);
}

#[test]
fn local_and_remote_activation_replay_cached_host_colors() {
    let colors = Some(crate::terminal::theme_probe::TerminalColors {
        fg: [9, 9, 9],
        bg: [8, 8, 8],
        palette: [[0; 3]; 16],
        palette_mask: 0,
    });
    let prepare = prepare_surface_messages(&colors, true);
    assert!(matches!(
        prepare[0],
        ClientMessage::SurfaceInterest(SurfaceInterest::Prepared)
    ));
    assert!(
        matches!(&prepare[1], ClientMessage::TerminalColors(Some(seen)) if seen.bg == [8, 8, 8])
    );
    assert!(matches!(
        prepare[2],
        ClientMessage::HostGraphics { supported: true }
    ));
    let activate = activate_surface_messages(&colors, true);
    assert!(
        matches!(&activate[0], ClientMessage::TerminalColors(Some(seen)) if seen.bg == [8, 8, 8])
    );
    assert!(matches!(
        activate[1],
        ClientMessage::HostGraphics { supported: true }
    ));
    assert!(matches!(
        activate[2],
        ClientMessage::SurfaceInterest(SurfaceInterest::Active)
    ));
}

#[test]
fn local_negotiation_reads_server_identity_before_sending_metadata() {
    // Windows named-pipe flushes wait for the peer to read. The server sends
    // EndpointIdentity after Ready, so a client that writes CellPixels before
    // reading deadlocks with the server and never attaches.
    for (probe_terminal, probe_graphics) in
        [(false, false), (true, false), (false, true), (true, true)]
    {
        let dir = std::env::temp_dir().join(format!(
            "luvus-local-negotiation-{}-{probe_terminal}-{probe_graphics}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s");
        let _ = std::fs::remove_file(&sock);
        let listener = crate::ipc::transport::bind(&sock).unwrap();
        let (app_tx, app_rx) = std::sync::mpsc::channel();
        let terminal_theme = Arc::new(crate::ipc::server::HandshakeProbes::new(
            probe_terminal,
            probe_graphics,
        ));
        std::thread::spawn(move || {
            let conn = crate::ipc::transport::incoming(&listener).next().unwrap();
            crate::ipc::server::handle_client(1, conn, app_tx, terminal_theme);
        });

        let client = crate::ipc::transport::connect(&sock).unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let graphics_probed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let graphics_probe_flag = graphics_probed.clone();
        std::thread::spawn(move || {
            let mut writer = client.clone();
            let result = negotiate_local(
                client,
                &mut writer,
                (80, 24),
                0,
                crate::terminal::theme_probe::ProbeResult::default,
                || {
                    graphics_probe_flag.store(true, std::sync::atomic::Ordering::Release);
                    (None, Vec::new())
                },
                || (None, Vec::new()),
            );
            let result = result.map(|_| ()).map_err(|error| error.to_string());
            // Hand the writer back so the connection stays open while the test waits.
            let _ = done_tx.send((result, writer));
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        let (mut connected, mut cell_pixels) = (false, false);
        while !(connected && cell_pixels) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match app_rx.recv_timeout(remaining) {
                Ok(crate::event::AppEvent::ClientConnected { .. }) => connected = true,
                Ok(crate::event::AppEvent::ClientCellPixels { .. }) => cell_pixels = true,
                Ok(_) => {}
                Err(_) => panic!(
                    "local handshake stalled (probe_terminal={probe_terminal}, \
                         connected={connected}, cell_pixels={cell_pixels})"
                ),
            }
        }
        let (result, _writer) = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("client negotiation must finish");
        assert_eq!(result, Ok(()));
        assert_eq!(
            graphics_probed.load(std::sync::atomic::Ordering::Acquire),
            probe_graphics,
            "the terminal is asked about graphics only while they are on, \
                 independently of the palette probe"
        );
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_dir(&dir);
    }
}

#[test]
fn local_handshake_decodes_v0141_mismatch_as_actionable_error() {
    #[allow(dead_code)]
    #[derive(serde::Serialize)]
    enum V0141ServerMessage {
        ShellSidebars,
        Welcome { version: u32, error: Option<String> },
    }

    let mut bytes = Vec::new();
    protocol::write_message(
        &mut bytes,
        &V0141ServerMessage::Welcome {
            version: 17,
            error: Some("protocol version mismatch".into()),
        },
    )
    .unwrap();

    let error = validate_local_welcome(&mut &bytes[..]).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("protocol version mismatch"));
    assert!(message.contains("luvus server restart"));
}

#[test]
fn frame_diff_repaints_only_when_it_touches_the_client_dock() {
    let dock = Rect::new(0, 2, 24, 12);
    let diff = |start, cells| protocol::FrameDiff {
        width: 100,
        height: 30,
        runs: vec![protocol::DiffRun {
            start,
            fg: 0,
            bg: 0,
            mods: 0,
            symbols: vec![" ".to_string(); cells],
        }],
        cursor: None,
        cursor_visible: false,
        cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    assert!(frame_diff_intersects_rect(&diff(205, 4), dock));
    assert!(frame_diff_intersects_rect(&diff(195, 10), dock));
    assert!(!frame_diff_intersects_rect(&diff(250, 20), dock));
    assert!(!frame_diff_intersects_rect(&diff(1_500, 20), dock));
}

fn shell_rect(overlay: Option<protocol::ShellDockBlock>, dims: bool) -> ShellDockRect {
    ShellDockRect {
        resize: None,
        session_slot: None,
        session_button: None,
        overlay,
        overlay_dims_background: dims,
        workspace_focused: false,
        workspace_modal: overlay.is_some(),
        x: 0,
        y: 2,
        width: 24,
        height: 12,
        show_paths: false,
        normal_fg: 0,
        secondary_fg: 0,
        active_fg: 0,
        active_secondary_fg: 0,
        active_bg: 0,
        branch_fg: 0,
        chrome: protocol::MachineFormTheme {
            surface: 0,
            border: 0,
            text: 0,
            subtext0: 0,
            subtext1: 0,
            accent: 0,
            accent_text: 0,
            divider: 0,
            rule: 0,
            error: 0,
        },
    }
}

fn dark_owner_base() -> Cell {
    let mut dark = Cell::default();
    dark.set_bg(Color::Rgb(20, 20, 20));
    dark
}

#[test]
fn frame_diff_resamples_a_light_space_over_the_previous_owner_base() {
    let dark = dark_owner_base();
    let mut dock = DockState {
        rect: Some(shell_rect(None, false)),
        base: dark.clone(),
        owner_base: Some(dark),
        dirty: false,
        ..Default::default()
    };
    let light = Color::Rgb(250, 240, 220);
    let diff = protocol::FrameDiff {
        width: 100,
        height: 30,
        runs: vec![protocol::DiffRun {
            start: 2 * 100,
            fg: protocol::pack(Color::Reset),
            bg: protocol::pack(light),
            mods: 0,
            symbols: vec![" ".to_string()],
        }],
        cursor: None,
        cursor_visible: false,
        cursor_style: protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    assert!(resample_dock_base_from_diff(&mut dock, &diff, true));
    assert_eq!(dock.owner_base.as_ref().map(|cell| cell.bg), Some(light));
    assert_eq!(dock.base.bg, light);
    assert!(dock.dirty);
}

#[test]
fn frame_diff_ignores_spaces_inside_the_workspace_popup() {
    let dark = dark_owner_base();
    let mut dock = DockState {
        rect: Some(shell_rect(
            Some(protocol::ShellDockBlock {
                x: 2,
                y: 4,
                width: 10,
                height: 4,
            }),
            false,
        )),
        base: dark.clone(),
        owner_base: Some(dark),
        dirty: false,
        ..Default::default()
    };
    let light = Color::Rgb(250, 240, 220);
    let diff = protocol::FrameDiff {
        width: 100,
        height: 30,
        runs: vec![protocol::DiffRun {
            start: 4 * 100 + 2,
            fg: protocol::pack(Color::Reset),
            bg: protocol::pack(light),
            mods: 0,
            symbols: vec![" ".to_string()],
        }],
        cursor: None,
        cursor_visible: false,
        cursor_style: protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    assert!(!resample_dock_base_from_diff(&mut dock, &diff, true));
    assert_eq!(
        dock.owner_base.as_ref().map(|cell| cell.bg),
        Some(Color::Rgb(20, 20, 20))
    );
    assert_eq!(dock.base.bg, Color::Rgb(20, 20, 20));
    assert!(!dock.dirty);
}

#[test]
fn frame_diff_ignores_dimmed_sidebar_spaces_outside_the_popup() {
    let dark = dark_owner_base();
    let mut dock = DockState {
        rect: Some(shell_rect(
            Some(protocol::ShellDockBlock {
                x: 2,
                y: 4,
                width: 10,
                height: 4,
            }),
            true,
        )),
        base: dark.clone(),
        owner_base: Some(dark),
        dirty: false,
        ..Default::default()
    };
    let light = Color::Rgb(250, 240, 220);
    let diff = protocol::FrameDiff {
        width: 100,
        height: 30,
        runs: vec![protocol::DiffRun {
            start: 2 * 100,
            fg: protocol::pack(Color::Reset),
            bg: protocol::pack(light),
            mods: 0,
            symbols: vec![" ".to_string()],
        }],
        cursor: None,
        cursor_visible: false,
        cursor_style: protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    assert!(!resample_dock_base_from_diff(&mut dock, &diff, true));
    assert_eq!(
        dock.owner_base.as_ref().map(|cell| cell.bg),
        Some(Color::Rgb(20, 20, 20))
    );
    assert_eq!(dock.base.bg, Color::Rgb(20, 20, 20));
    assert!(!dock.dirty);
}

#[test]
fn full_frame_keeps_the_owner_base_while_the_sidebar_is_dimmed() {
    let dark = dark_owner_base();
    let rect = shell_rect(None, true);
    let mut dock = DockState {
        rect: Some(rect),
        owner_style: Some(rect),
        base: dark.clone(),
        owner_base: Some(dark),
        ..Default::default()
    };
    let light = Color::Rgb(250, 240, 220);
    let frame = protocol::FrameData {
        width: 1,
        height: 3,
        cells: vec![
            protocol::CellData {
                symbol: " ".into(),
                fg: 0,
                bg: 0,
                mods: 0,
            },
            protocol::CellData {
                symbol: " ".into(),
                fg: 0,
                bg: 0,
                mods: 0,
            },
            protocol::CellData {
                symbol: " ".into(),
                fg: 0,
                bg: protocol::pack(light),
                mods: 0,
            },
        ],
        hyperlinks: Vec::new(),
        cursor: None,
        cursor_visible: false,
        cursor_style: protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    cache_dock_projection(&mut dock, &frame, true, true);
    assert_eq!(
        dock.owner_base.as_ref().map(|cell| cell.bg),
        Some(Color::Rgb(20, 20, 20))
    );
    assert_eq!(dock.base.bg, Color::Rgb(20, 20, 20));
}

#[test]
fn machine_form_labels_align_their_colons() {
    let labels = ["Machine name:", "SSH host:", "Session name:"];
    let width = labels
        .iter()
        .map(|label| display_columns(label))
        .max()
        .unwrap();
    let colon_columns = labels.map(|label| {
        machine_form_label_x(label, width)
            .saturating_add(display_columns(label))
            .saturating_sub(1)
    });
    assert!(colon_columns
        .windows(2)
        .all(|columns| columns[0] == columns[1]));
}

#[test]
fn machine_catalog_notifications_are_revision_fenced() {
    let mut dock = DockState::default();
    assert!(note_catalog_revision(&mut dock, 5));
    assert_eq!(dock.catalog_revision, 5);
    assert!(dock.refresh_catalog);

    dock.refresh_catalog = false;
    assert!(!note_catalog_revision(&mut dock, 5));
    assert!(!note_catalog_revision(&mut dock, 4));
    assert!(!dock.refresh_catalog);
    assert!(note_catalog_revision(&mut dock, 6));
    assert!(dock.refresh_catalog);
}

#[test]
fn machine_connection_menu_tracks_runtime_not_saved_enabled_flag() {
    assert!(!machine_can_disconnect(&MachineState::Disabled));
    assert!(!machine_can_disconnect(&MachineState::Attention(
        "offline".into()
    )));
    assert!(machine_can_disconnect(&MachineState::Online));
    assert!(machine_can_disconnect(&MachineState::Connecting {
        deadline: Instant::now()
    }));
    assert!(machine_can_disconnect(&MachineState::Reconnecting {
        at: Instant::now()
    }));
}

#[test]
fn dock_query_repeats_text_and_backspace_but_not_activation() {
    let mut dock = DockState {
        navigation: Some(0),
        ..DockState::default()
    };
    let phase = |dock: &mut DockState, code| {
        let key = KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Repeat);
        dock.key_owners
            .insert(federated_key_identity(key), KeyOwner::Client);
        owned_key_phase(&ClientMessage::Key(key), dock, &Endpoint::Local)
    };
    dock.workspace_search.begin();
    assert_eq!(
        phase(&mut dock, KeyCode::Char('x')),
        OwnedKeyPhase::ClientRepeat
    );
    assert_eq!(
        phase(&mut dock, KeyCode::Backspace),
        OwnedKeyPhase::ClientRepeat
    );
    assert_eq!(phase(&mut dock, KeyCode::Enter), OwnedKeyPhase::Consume);
    dock.workspace_search.commit();
    assert_eq!(
        phase(&mut dock, KeyCode::Down),
        OwnedKeyPhase::ClientRepeat,
        "navigation repeats stay available outside query editing"
    );
    assert_eq!(phase(&mut dock, KeyCode::Char('x')), OwnedKeyPhase::Consume);
    assert_eq!(phase(&mut dock, KeyCode::Backspace), OwnedKeyPhase::Consume);
    dock.workspace_query.begin();
    assert_eq!(
        phase(&mut dock, KeyCode::Char('你')),
        OwnedKeyPhase::ClientRepeat
    );
}

#[test]
fn federated_docks_keep_repeat_and_release_with_the_press_owner() {
    let mut dock = DockState::default();
    let key =
        |code, kind| ClientMessage::Key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind));
    let down = federated_key_identity(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    let pressed_endpoint = Endpoint::Local;
    let active = Endpoint::Remote {
        machine_id: "other".into(),
        session: "default".into(),
    };

    // A server-owned Press stays with its exact endpoint if an overlay
    // opens or another surface becomes active before its trailing phases.
    dock.key_owners
        .insert(down, KeyOwner::Server(pressed_endpoint.clone()));
    dock.selector_open = true;
    assert_eq!(
        owned_key_phase(
            &key(KeyCode::Down, KeyEventKind::Repeat),
            &mut dock,
            &active,
        ),
        OwnedKeyPhase::Server(pressed_endpoint.clone())
    );
    assert_eq!(
        owned_key_phase(
            &key(KeyCode::Down, KeyEventKind::Release),
            &mut dock,
            &active,
        ),
        OwnedKeyPhase::Server(pressed_endpoint)
    );
    assert!(!dock.key_owners.contains_key(&down));

    // A client-owned navigation Press may repeat while its selector is
    // open, and its Release never leaks to the selected server even if the
    // selector closes first.
    dock.key_owners.insert(down, KeyOwner::Client);
    assert_eq!(
        owned_key_phase(
            &key(KeyCode::Down, KeyEventKind::Repeat),
            &mut dock,
            &active,
        ),
        OwnedKeyPhase::ClientRepeat
    );
    dock.selector_open = false;
    assert_eq!(
        owned_key_phase(
            &key(KeyCode::Down, KeyEventKind::Repeat),
            &mut dock,
            &active,
        ),
        OwnedKeyPhase::Consume
    );
    assert_eq!(
        owned_key_phase(
            &key(KeyCode::Down, KeyEventKind::Release),
            &mut dock,
            &active,
        ),
        OwnedKeyPhase::Consume
    );
    assert!(!dock.key_owners.contains_key(&down));

    // Action repeats remain suppressed even while their client-owned Press
    // is held.
    let enter = federated_key_identity(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    dock.selector_open = true;
    dock.key_owners.insert(enter, KeyOwner::Client);
    assert_eq!(
        owned_key_phase(
            &key(KeyCode::Enter, KeyEventKind::Repeat),
            &mut dock,
            &active,
        ),
        OwnedKeyPhase::Consume
    );
}

#[test]
fn machine_menu_accepts_native_keyboard_navigation() {
    for code in [
        KeyCode::Up,
        KeyCode::Down,
        KeyCode::Tab,
        KeyCode::BackTab,
        KeyCode::Char('j'),
        KeyCode::Char('k'),
    ] {
        let mut selected = 0;
        assert!(move_machine_popup_selection(&mut selected, &code));
        assert_eq!(selected, 1);
        assert!(move_machine_popup_selection(&mut selected, &code));
        assert_eq!(selected, 0);
    }

    let mut selected = 0;
    assert!(!move_machine_popup_selection(
        &mut selected,
        &KeyCode::Enter
    ));
    assert_eq!(selected, 0);
}

/// Connect on a machine that gave up (or was disconnected) retries it now;
/// a live link is left alone.
#[test]
fn connect_revives_a_parked_machine_but_not_a_live_one() {
    let parked = [
        MachineState::Attention("connection failed repeatedly".into()),
        MachineState::Disabled,
    ];
    for state in parked {
        let mut machine = machine_with_sessions("box", &["default"], state);
        machine.runtime.handshake_failures = 3;
        machine.runtime.backoff = Duration::from_secs(30);
        let mut machines = HashMap::from([("box".to_string(), machine)]);
        revive_enabled_machine(&mut machines, "box");
        let runtime = &machines["box"].runtime;
        assert!(matches!(runtime.state, MachineState::Reconnecting { at } if at <= Instant::now()));
        assert_eq!(runtime.handshake_failures, 0);
        assert_eq!(runtime.backoff, Duration::from_secs(1));
    }
    let mut machines = HashMap::from([(
        "box".to_string(),
        machine_with_sessions("box", &["default"], MachineState::Online),
    )]);
    revive_enabled_machine(&mut machines, "box");
    assert!(matches!(
        machines["box"].runtime.state,
        MachineState::Online
    ));
    revive_enabled_machine(&mut machines, "unknown");

    let mut saved_disabled = machine_with_sessions("box", &["default"], MachineState::Disabled);
    saved_disabled.profile.enabled = false;
    let mut machines = HashMap::from([("box".to_string(), saved_disabled)]);
    revive_enabled_machine(&mut machines, "box");
    assert!(
        matches!(machines["box"].runtime.state, MachineState::Disabled),
        "the catalog refresh replaces it"
    );
}

#[test]
fn machine_disconnect_fences_events_and_stops_retry_without_clearing_workspaces() {
    let mut runtime = new_session_runtime(true, next_connection_generation());
    let generation = runtime.generation;
    disconnect_machine_runtime(&mut runtime);
    assert_ne!(runtime.generation, generation);
    assert!(matches!(runtime.state, MachineState::Disabled));
    assert!(runtime.control.is_none());
    assert!(runtime.reader.is_none());
}

#[test]
fn saved_machine_navigation_preserves_fields_and_uses_catalog_identity() {
    let mut dock = DockState {
        machine_form: Some(MachineForm::default()),
        saved_ids: vec!["first".into(), "second".into()],
        ..DockState::default()
    };
    append_machine_form_text(&mut dock, "unfinished name");
    move_machine_form_cursor(&mut dock, 3);
    assert_eq!(
        dock.machine_form
            .as_ref()
            .unwrap()
            .selected_saved
            .as_deref(),
        Some("first")
    );
    append_machine_form_text(&mut dock, "must not edit a saved row");
    assert_eq!(
        dock.machine_form.as_ref().unwrap().fields[0],
        "unfinished name"
    );
    move_machine_form_cursor(&mut dock, 1);
    assert_eq!(
        dock.machine_form
            .as_ref()
            .unwrap()
            .selected_saved
            .as_deref(),
        Some("second")
    );
    move_machine_form_cursor(&mut dock, -4);
    assert!(dock.machine_form.as_ref().unwrap().selected_saved.is_none());
    assert_eq!(
        dock.machine_form.as_ref().unwrap().fields[0],
        "unfinished name"
    );
}

#[test]
fn machine_install_prompt_is_explicit_and_defaults_to_cancel() {
    for code in [KeyCode::Char('y'), KeyCode::Char('Y')] {
        assert_eq!(install_prompt_choice(&code), Some(true));
    }
    for code in [
        KeyCode::Char('n'),
        KeyCode::Char('N'),
        KeyCode::Enter,
        KeyCode::Esc,
    ] {
        assert_eq!(install_prompt_choice(&code), Some(false));
    }
    assert_eq!(install_prompt_choice(&KeyCode::Tab), None);
}

#[test]
fn saved_machine_open_reuses_existing_endpoint_without_catalog_mutation() {
    let mut dock = DockState {
        machine_form: Some(MachineForm {
            selected_saved: Some("box".into()),
            ..MachineForm::default()
        }),
        ..DockState::default()
    };
    let machine = machine_with_sessions("box", &["default"], MachineState::Online);
    let mut machines = HashMap::from([("box".into(), machine)]);
    let (tx, _rx) = mpsc::sync_channel(1);
    let mut pending = None;
    activate_machine_form(&mut dock, &tx, &mut pending, &mut machines, false).unwrap();
    assert_eq!(machines.len(), 1);
    assert_eq!(
        pending,
        Some(Endpoint::Remote {
            machine_id: "box".into(),
            session: "default".into()
        })
    );
    assert!(dock.machine_form.as_ref().unwrap().submitting);
    machines.clear();
    activate_machine_form(&mut dock, &tx, &mut pending, &mut machines, false).unwrap();
    assert!(dock.machine_form.as_ref().unwrap().error.is_some());
}

#[test]
fn workspace_drag_width_obeys_both_native_seams_and_bounds() {
    let mut seam = protocol::ShellResize {
        left: true,
        column: 25,
        top: 2,
        bottom: 29,
        origin: 0,
        maximum: 44,
    };
    assert_eq!(resized_workspace_width(seam, 35), 36);
    assert_eq!(resized_workspace_width(seam, 200), 44);
    seam.left = false;
    seam.origin = 120;
    assert_eq!(resized_workspace_width(seam, 84), 36);
    assert_eq!(
        resized_workspace_width(seam, 120),
        crate::app::SIDEBAR_WIDTH_MIN
    );
}

#[test]
fn remote_sidebar_drag_does_not_paint_ahead_of_the_endpoint_frame() {
    let mut dock = DockState::default();
    let theme = dock.form_theme;
    let resize = protocol::ShellResize {
        left: true,
        column: 25,
        top: 2,
        bottom: 29,
        origin: 0,
        maximum: 44,
    };
    dock.width_drag = Some(resize);
    dock.sidebars = Some(protocol::ShellSidebars {
        revision: 7,
        layout: crate::config::Config::default().sidebars(),
        workspace_paths: true,
    });
    dock.rect = Some(ShellDockRect {
        resize: Some(resize),
        session_slot: None,
        session_button: None,
        overlay: None,
        overlay_dims_background: false,
        workspace_focused: false,
        workspace_modal: false,
        x: 0,
        y: 2,
        width: 26,
        height: 27,
        show_paths: true,
        normal_fg: 0,
        secondary_fg: 0,
        active_fg: 0,
        active_secondary_fg: 0,
        active_bg: 0,
        branch_fg: 0,
        chrome: theme,
    });
    dock.dirty = false;

    assert!(update_client_sidebar_drag(&mut dock, 35));
    let state = dock.sidebars.as_ref().unwrap();
    assert_eq!(state.revision, 8);
    assert_eq!(state.layout.left.width, 36);
    assert_eq!(dock.workspace_width, None);
    let rect = dock.rect.unwrap();
    assert_eq!((rect.x, rect.width), (0, 26));
    assert_eq!(rect.resize.unwrap().column, 25);
    assert!(!dock.dirty);
}

#[test]
fn rendered_sidebar_geometry_acknowledges_only_the_matching_width() {
    let mut state = protocol::ShellSidebars {
        revision: 8,
        layout: crate::config::Config::default().sidebars(),
        workspace_paths: true,
    };
    state.layout.left.width = 36;
    let resize = protocol::ShellResize {
        left: true,
        column: 35,
        top: 2,
        bottom: 29,
        origin: 0,
        maximum: 44,
    };
    let rect = ShellDockRect {
        resize: Some(resize),
        session_slot: None,
        session_button: None,
        overlay: None,
        overlay_dims_background: false,
        workspace_focused: false,
        workspace_modal: false,
        x: 0,
        y: 2,
        width: 36,
        height: 27,
        show_paths: true,
        normal_fg: 0,
        secondary_fg: 0,
        active_fg: 0,
        active_secondary_fg: 0,
        active_bg: 0,
        branch_fg: 0,
        chrome: DockState::default().form_theme,
    };

    assert!(shell_rect_matches_sidebar_state(rect, &state));
    state.layout.left.width = 26;
    assert!(!shell_rect_matches_sidebar_state(rect, &state));
}

#[test]
fn full_frames_do_not_cache_dimmed_or_occluded_dock_cells() {
    let mut dock = DockState::default();
    let mut rect = ShellDockRect {
        resize: None,
        session_slot: None,
        session_button: None,
        overlay: None,
        overlay_dims_background: false,
        workspace_focused: false,
        workspace_modal: false,
        x: 0,
        y: 0,
        width: 2,
        height: 1,
        show_paths: false,
        normal_fg: 0,
        secondary_fg: 0,
        active_fg: 0,
        active_secondary_fg: 0,
        active_bg: 0,
        branch_fg: 0,
        chrome: dock.form_theme,
    };
    let frame = |color| {
        let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 2, 1));
        buf[(0, 0)].set_bg(color);
        protocol::frame_from_buffer(&buf, None, false, protocol::HostCursorStyle::default())
    };
    let normal = Color::Rgb(25, 45, 65);
    let restored = Color::Rgb(20, 45, 55);
    dock.rect = Some(rect);
    cache_dock_projection(&mut dock, &frame(normal), true, true);
    assert_eq!(dock.base.bg, normal);
    for (x, dim) in [(1, true), (0, false)] {
        rect.overlay = Some(protocol::ShellDockBlock {
            x,
            y: 0,
            width: 1,
            height: 1,
        });
        rect.overlay_dims_background = dim;
        dock.rect = Some(rect);
        cache_dock_projection(&mut dock, &frame(Color::Red), true, true);
        assert_eq!(dock.base.bg, normal);
        assert_eq!(dock.owner_base.as_ref().unwrap().bg, normal);
    }
    rect.overlay = None;
    dock.rect = Some(rect);
    cache_dock_projection(&mut dock, &frame(restored), true, true);
    assert_eq!(dock.owner_base.as_ref().unwrap().bg, restored);
}

#[test]
fn acknowledged_sidebar_revision_is_not_resent() {
    let mut dock = DockState {
        sidebars: Some(protocol::ShellSidebars {
            revision: 8,
            layout: crate::config::Config::default().sidebars(),
            workspace_paths: true,
        }),
        ..DockState::default()
    };

    assert!(!has_newer_sidebar_revision(&dock, 8));
    dock.sidebars.as_mut().unwrap().revision = 9;
    assert!(has_newer_sidebar_revision(&dock, 8));
}

#[test]
fn owner_session_chrome_uses_the_active_minimum_width_slot() {
    let active_slot = protocol::ShellDockBlock {
        x: 5,
        y: 0,
        width: 14,
        height: 1,
    };
    let dock = DockState {
        local_session: "uxfix".into(),
        owner_session_slot: Some(Rect::new(5, 0, 24, 1)),
        owner_session_button: Some(Rect::new(5, 0, 7, 1)),
        rect: Some(ShellDockRect {
            resize: None,
            session_slot: Some(active_slot),
            session_button: None,
            overlay: None,
            overlay_dims_background: false,
            workspace_focused: false,
            workspace_modal: false,
            x: 0,
            y: 2,
            width: 26,
            height: 27,
            show_paths: true,
            normal_fg: 0,
            secondary_fg: 0,
            active_fg: 0,
            active_secondary_fg: 0,
            active_bg: 0,
            branch_fg: 0,
            chrome: DockState::default().form_theme,
        }),
        ..DockState::default()
    };

    let (slot, button, label) = owner_session_projection(&dock).unwrap();
    assert_eq!(slot, Rect::new(5, 0, 14, 1));
    assert_eq!(button, Rect::new(5, 0, 7, 1));
    assert_eq!(label, " uxfix ");
    assert_eq!(slot.right(), 19, "the adjacent Menu starts at column 19");
    assert!(button.right() <= slot.right());
}

#[test]
fn shell_geometry_commits_atomically_with_the_next_frame() {
    let theme = DockState::default().form_theme;
    let resize = protocol::ShellResize {
        left: false,
        column: 84,
        top: 2,
        bottom: 29,
        origin: 120,
        maximum: 44,
    };
    let current = ShellDockRect {
        resize: Some(resize),
        session_slot: None,
        session_button: None,
        overlay: None,
        overlay_dims_background: false,
        workspace_focused: false,
        workspace_modal: false,
        x: 84,
        y: 2,
        width: 36,
        height: 27,
        show_paths: true,
        normal_fg: 0,
        secondary_fg: 0,
        active_fg: 0,
        active_secondary_fg: 0,
        active_bg: 0,
        branch_fg: 0,
        chrome: theme,
    };
    let next = ShellDockRect {
        x: 94,
        width: 26,
        resize: Some(protocol::ShellResize {
            column: 94,
            ..resize
        }),
        ..current
    };
    let mut dock = DockState {
        rect: Some(current),
        pending_rect: Some(Some(next)),
        dirty: false,
        ..DockState::default()
    };
    assert_eq!(dock.rect, Some(current));

    apply_pending_shell_rect(&mut dock);
    assert_eq!(dock.rect, Some(next));
    assert!(dock.pending_rect.is_none());
    assert!(dock.dirty);
}

#[test]
fn active_highlight_moves_to_machine_only_when_collapsed() {
    assert!(!machine_header_active(true, false));
    assert!(machine_header_active(true, true));
    assert!(!machine_header_active(false, true));
    assert!(!machine_header_active(false, false));
}

#[test]
fn pointer_activation_releases_stale_keyboard_selection() {
    let mut dock = DockState {
        navigation: Some(2),
        hover: Some(DockHit::LocalWorkspace(0)),
        dirty: false,
        ..DockState::default()
    };
    let remote = DockHit::RemoteWorkspace(
        Endpoint::Remote {
            machine_id: "box".into(),
            session: "default".into(),
        },
        0,
    );

    assert!(claim_pointer_navigation(&mut dock, Some(&remote)));
    assert!(dock.navigation.is_none());
    assert_eq!(dock.hover, Some(remote));
    assert!(dock.dirty);
}

fn machine_with_sessions(id: &str, sessions: &[&str], state: MachineState) -> MachineRuntime {
    let mut profile = MachineProfile::new(id.to_string(), id.to_string());
    profile.preferred_session = sessions.first().map(|session| (*session).to_string());
    profile.sessions = sessions
        .iter()
        .map(|session| (*session).to_string())
        .collect();
    let mut machine = new_machine_runtime(profile);
    machine.runtime.state = state;
    machine
}

fn shell_workspace(index: u16, name: &str) -> protocol::ShellWorkspace {
    protocol::ShellWorkspace {
        dot: "●".into(),
        dot_color: 0,
        id: format!("{name}-{index}"),
        index,
        name: name.into(),
        cwd: format!("/work/{name}"),
        branch: Some("main".into()),
        active: false,
        selected: false,
        nested: false,
    }
}

#[test]
fn federated_text_filter_keeps_the_endpoint_for_equal_indexes() {
    let local = MachineDockRow::LocalWorkspace(shell_workspace(0, "alpha"));
    let remote = MachineDockRow::RemoteWorkspace(
        Endpoint::Remote {
            machine_id: "box".into(),
            session: "default".into(),
        },
        shell_workspace(0, "beta"),
    );
    let query = crate::search::FuzzyQuery::new("beta", false);
    let kept = [local, remote]
        .into_iter()
        .filter(|row| match row {
            MachineDockRow::LocalWorkspace(workspace)
            | MachineDockRow::RemoteWorkspace(_, workspace) => {
                shell_workspace_matches(&query, workspace)
            }
            MachineDockRow::LocalHeading | MachineDockRow::Machine(_) => true,
        })
        .collect::<Vec<_>>();
    assert_eq!(kept.len(), 1);
    assert_eq!(
        dock_row_hit(&kept[0]),
        DockHit::RemoteWorkspace(
            Endpoint::Remote {
                machine_id: "box".into(),
                session: "default".into(),
            },
            0,
        )
    );
    let mut dock = DockState {
        navigation: Some(0),
        selected_hit: Some(DockHit::RemoteWorkspace(
            Endpoint::Remote {
                machine_id: "box".into(),
                session: "default".into(),
            },
            0,
        )),
        ..DockState::default()
    };
    let unfiltered = vec![
        MachineDockRow::LocalWorkspace(shell_workspace(0, "alpha")),
        MachineDockRow::RemoteWorkspace(
            Endpoint::Remote {
                machine_id: "box".into(),
                session: "default".into(),
            },
            shell_workspace(0, "beta"),
        ),
    ];
    remember_dock_selection(&mut dock, &unfiltered);
    assert_eq!(dock.navigation, Some(1));
    remember_dock_selection(&mut dock, &kept);
    assert_eq!(dock.navigation, Some(0));
    assert_eq!(
        dock.selected_hit,
        Some(dock_row_hit(&kept[0])),
        "filtering must not retarget the other index-0 workspace"
    );
    let local_only = vec![MachineDockRow::LocalWorkspace(shell_workspace(0, "alpha"))];
    remember_dock_selection(&mut dock, &local_only);
    assert!(dock.activation_blocked);
    assert!(dock.selected_hit.is_none());
    dock.workspace_search.begin();
    dock.workspace_search.append("alpha");
    locate_shell_search(&mut dock, &kept, true, true);
    assert!(
        dock.search_miss,
        "search cannot select a workspace the filter hid"
    );
    assert!(dock.selected_hit.is_none());
}

#[test]
fn toast_blocks_new_dock_resizes_but_not_an_owned_drag() {
    let _env = crate::persist::test_env("dock-toast-resize");
    let socket = crate::persist::ensure_config_dir().join("sock");
    let _listener = crate::ipc::transport::bind(&socket).unwrap();
    let writer = Arc::new(Mutex::new(crate::ipc::transport::connect(&socket).unwrap()));
    let mut terminal = ratatui::Terminal::with_options(
        ratatui::backend::CrosstermBackend::new(std::io::stdout()),
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, 80, 24)),
        },
    )
    .unwrap();
    let (events, _receiver) = std::sync::mpsc::sync_channel(1);
    let mut machines = HashMap::from([(
        "box".into(),
        machine_with_sessions("box", &["default"], MachineState::Online),
    )]);
    let remote = Endpoint::Remote {
        machine_id: "box".into(),
        session: "default".into(),
    };
    let layout = crate::config::Config::default().sidebars();
    let width = layout.left.width;
    let seam = protocol::ShellResize {
        left: true,
        column: width - 1,
        top: 2,
        bottom: 23,
        origin: 0,
        maximum: 44,
    };
    for scoped in [true, false] {
        let mut dock = DockState {
            sidebars: scoped.then(|| protocol::ShellSidebars {
                revision: 1,
                layout: layout.clone(),
                workspace_paths: false,
            }),
            workspace_width: Some(width),
            rect: Some(ShellDockRect {
                resize: Some(seam),
                session_slot: None,
                session_button: None,
                overlay: Some(protocol::ShellDockBlock {
                    x: seam.column - 1,
                    y: 19,
                    width: 12,
                    height: 3,
                }),
                overlay_dims_background: false,
                workspace_focused: false,
                workspace_modal: false,
                x: 0,
                y: 2,
                width,
                height: 21,
                show_paths: false,
                normal_fg: 0,
                secondary_fg: 0,
                active_fg: 0,
                active_secondary_fg: 0,
                active_bg: 0,
                branch_fg: 0,
                chrome: DockState::default().form_theme,
            }),
            ..DockState::default()
        };
        let mut mouse = |dock: &mut DockState, kind, row| {
            handle_dock_input(
                &ClientMessage::Mouse(ratatui::crossterm::event::MouseEvent {
                    kind,
                    column: seam.column,
                    row,
                    modifiers: KeyModifiers::NONE,
                }),
                dock,
                &mut HeldInput::default(),
                &remote,
                &mut None,
                &mut None,
                &mut machines,
                &writer,
                &mut terminal,
                &events,
            )
            .unwrap()
        };
        assert!(
            mouse(&mut dock, MouseEventKind::Down(MouseButton::Left), 20),
            "a covered seam press must not be forwarded to the server"
        );
        assert!(
            dock.width_drag.is_none(),
            "a covered seam must not start a drag (scoped: {scoped})"
        );
        assert!(mouse(&mut dock, MouseEventKind::Down(MouseButton::Left), 6));
        assert_eq!(dock.width_drag, Some(seam));
        assert!(mouse(&mut dock, MouseEventKind::Up(MouseButton::Left), 20));
        assert!(
            dock.width_drag.is_none(),
            "release over a toast still ends an existing drag"
        );
    }
}

#[test]
fn native_workspace_popup_receives_keys_and_paste_over_dock_filter() {
    let _env = crate::persist::test_env("dock-modal");
    let socket = crate::persist::ensure_config_dir().join("sock");
    let _listener = crate::ipc::transport::bind(&socket).unwrap();
    let writer = Arc::new(Mutex::new(crate::ipc::transport::connect(&socket).unwrap()));
    let mut terminal = ratatui::Terminal::with_options(
        ratatui::backend::CrosstermBackend::new(std::io::stdout()),
        ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, 80, 24)),
        },
    )
    .unwrap();
    let (events, _receiver) = std::sync::mpsc::sync_channel(1);
    let mut machines = HashMap::from([(
        "box".into(),
        machine_with_sessions("box", &["default"], MachineState::Online),
    )]);
    let mut dock = DockState {
        rect: Some(ShellDockRect {
            resize: None,
            session_slot: None,
            session_button: None,
            overlay: None,
            overlay_dims_background: false,
            workspace_focused: false,
            workspace_modal: true,
            x: 0,
            y: 2,
            width: 26,
            height: 20,
            show_paths: true,
            normal_fg: 0,
            secondary_fg: 0,
            active_fg: 0,
            active_secondary_fg: 0,
            active_bg: 0,
            branch_fg: 0,
            chrome: DockState::default().form_theme,
        }),
        navigation: Some(0),
        focus_seen: true,
        ..DockState::default()
    };
    dock.workspace_query.begin();
    for message in [
        ClientMessage::Key(KeyCode::Char('a').into()),
        ClientMessage::Key(KeyCode::Down.into()),
        ClientMessage::Key(KeyCode::Enter.into()),
        ClientMessage::Key(KeyCode::Esc.into()),
        ClientMessage::Paste("branch-name".into()),
    ] {
        assert!(
            !handle_dock_input(
                &message,
                &mut dock,
                &mut HeldInput::default(),
                &Endpoint::Local,
                &mut None,
                &mut None,
                &mut machines,
                &writer,
                &mut terminal,
                &events,
            )
            .unwrap(),
            "the native popup owns input"
        );
    }
    assert!(dock.workspace_query.editing());
}

#[test]
fn federated_dock_finds_later_dense_path_alignments() {
    let mut machine = machine_with_sessions("box", &["default"], MachineState::Online);
    let mut service = shell_workspace(0, "service");
    service.cwd = "/backup/build/service".into();
    let mut sparse = shell_workspace(1, "other");
    sparse.cwd = "/backup/b12l34d/other".into();
    machine.runtime.workspaces = vec![service, sparse];
    let machines = HashMap::from([("box".into(), machine)]);
    let mut dock = DockState::default();
    dock.workspace_query.begin();
    dock.workspace_query.append("bld");
    dock.workspace_query.commit();
    let rows = visible_dock_rows(&machines, &Endpoint::Local, &dock);
    assert_eq!(
        rows.iter()
            .filter(|row| matches!(row, MachineDockRow::RemoteWorkspace(..)))
            .count(),
        1,
        "keep the dense match but not the sparse one"
    );
    dock.workspace_search.begin();
    dock.workspace_search.append("bld");
    locate_shell_search(&mut dock, &rows, true, true);
    assert_eq!(
        dock.selected_hit,
        Some(DockHit::RemoteWorkspace(
            Endpoint::Remote {
                machine_id: "box".into(),
                session: "default".into()
            },
            0,
        )),
    );
}

#[test]
fn federated_filter_keeps_the_parent_of_a_matching_worktree() {
    let parent = shell_workspace(0, "repo");
    let mut child = shell_workspace(1, "repo-feature");
    child.nested = true;
    let other = shell_workspace(2, "other");
    let remote_parent = shell_workspace(0, "remote-repo");
    let mut remote_child = shell_workspace(1, "remote-feature");
    remote_child.nested = true;
    let mut machine = machine_with_sessions("box", &["default"], MachineState::Online);
    machine.runtime.workspaces = vec![remote_parent, remote_child];
    let machines = HashMap::from([("box".into(), machine)]);
    let mut dock = DockState {
        local_workspaces: vec![other, parent, child],
        ..DockState::default()
    };
    dock.workspace_query.begin();
    dock.workspace_query.append("feature");
    dock.workspace_query.commit();
    let rows = visible_dock_rows(&machines, &Endpoint::Local, &dock);
    let names: Vec<_> = rows
        .iter()
        .filter_map(|row| match row {
            MachineDockRow::LocalWorkspace(workspace)
            | MachineDockRow::RemoteWorkspace(_, workspace) => {
                Some((workspace.name.as_str(), workspace.nested))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        names,
        vec![
            ("repo", false),
            ("repo-feature", true),
            ("remote-repo", false),
            ("remote-feature", true),
        ]
    );
}

#[test]
fn federated_search_cancel_reveals_the_restored_origin() {
    let mut dock = DockState {
        local_workspaces: (0..8)
            .map(|index| shell_workspace(index, &format!("row{index}")))
            .collect(),
        navigation: Some(0),
        selected_hit: Some(DockHit::LocalWorkspace(0)),
        selected_workspace_id: Some("local:row0-0".into()),
        scroll: 0,
        ..DockState::default()
    };
    let rows = visible_dock_rows(&HashMap::new(), &Endpoint::Local, &dock);
    dock.search_origin = dock.selected_hit.clone();
    dock.search_origin_id = dock.selected_workspace_id.clone();
    dock.workspace_search.begin();
    dock.workspace_search.append("row7");
    locate_shell_search(&mut dock, &rows, true, true);
    reveal_workspace(&rows, &Endpoint::Local, &mut dock, 2, false);
    let match_scroll = dock.scroll;
    assert!(match_scroll > 1, "the off-screen match moves the viewport");
    assert!(
        !dock.navigation_reveal,
        "painting consumes the search reveal"
    );

    restore_canceled_shell_search(&mut dock, &rows);
    assert_eq!(dock.navigation, Some(1), "origin is the first workspace");
    assert!(
        dock.navigation_reveal,
        "canceling search must reveal the restored origin"
    );
    reveal_workspace(&rows, &Endpoint::Local, &mut dock, 2, false);
    assert!(dock.scroll <= 1 && dock.scroll < match_scroll);

    dock.scroll = 3;
    reveal_workspace(&rows, &Endpoint::Local, &mut dock, 2, false);
    assert_eq!(
        dock.scroll, 3,
        "wheel scrolling stays until the next reveal"
    );
}

#[test]
fn federated_search_reveals_and_keeps_a_hidden_identity_blocked() {
    let mut dock = DockState {
        local_workspaces: vec![shell_workspace(0, "alpha"), shell_workspace(1, "beta")],
        navigation: Some(0),
        selected_hit: Some(DockHit::LocalWorkspace(0)),
        selected_workspace_id: Some("local:alpha-0".into()),
        scroll: 0,
        ..DockState::default()
    };
    let rows = visible_dock_rows(&HashMap::new(), &Endpoint::Local, &dock);
    dock.workspace_search.begin();
    dock.workspace_search.append("beta");
    locate_shell_search(&mut dock, &rows, true, true);
    assert!(dock.navigation_reveal);
    dock.workspace_query.begin();
    dock.workspace_query.append("beta");
    dock.workspace_query.commit();
    dock.selected_hit = None;
    dock.selected_workspace_id = Some("local:alpha-0".into());
    let filtered = visible_dock_rows(&HashMap::new(), &Endpoint::Local, &dock);
    remember_dock_selection(&mut dock, &filtered);
    assert!(dock.activation_blocked);
    assert!(dock.selected_hit.is_none());
    dock.clear_label = "effacer";
    assert!((crate::ui::display_width(dock.clear_label) as u16) + 2 > 5);
}

#[test]
fn federated_search_keeps_rows_and_restores_by_workspace_id() {
    let mut dock = DockState {
        local_workspaces: vec![shell_workspace(0, "alpha"), shell_workspace(1, "beta")],
        navigation: Some(1),
        selected_hit: Some(DockHit::LocalWorkspace(0)),
        selected_workspace_id: Some("local:alpha-0".into()),
        ..DockState::default()
    };
    let machines = HashMap::new();
    let rows = visible_dock_rows(&machines, &Endpoint::Local, &dock);
    dock.workspace_search.begin();
    dock.workspace_search.append("beta");
    locate_shell_search(&mut dock, &rows, true, true);
    assert_eq!(dock.selected_hit, Some(DockHit::LocalWorkspace(1)));
    assert_eq!(
        visible_dock_rows(&machines, &Endpoint::Local, &dock).len(),
        rows.len()
    );
    dock.workspace_query.begin();
    dock.workspace_query.append("alpha");
    dock.workspace_query.commit();
    let filtered = visible_dock_rows(&machines, &Endpoint::Local, &dock);
    remember_dock_selection(&mut dock, &filtered);
    assert!(dock.activation_blocked);
    locate_shell_search(&mut dock, &filtered, true, false);
    assert!(dock.search_miss);
    dock.workspace_query.clear_committed();
    dock.selected_hit = Some(DockHit::LocalWorkspace(1));
    dock.selected_workspace_id = Some("local:beta-1".into());
    dock.local_workspaces[1].index = 4;
    let reordered = visible_dock_rows(&machines, &Endpoint::Local, &dock);
    remember_dock_selection(&mut dock, &reordered);
    assert_eq!(dock.selected_hit, Some(DockHit::LocalWorkspace(4)));
    dock.local_workspaces[1] = shell_workspace(4, "replacement");
    let replaced = visible_dock_rows(&machines, &Endpoint::Local, &dock);
    remember_dock_selection(&mut dock, &replaced);
    assert!(
        dock.activation_blocked,
        "same endpoint/index does not mean the same workspace"
    );
}

#[test]
fn machine_form_input_is_bounded_and_control_free() {
    let mut dock = DockState {
        machine_form: Some(MachineForm::default()),
        ..DockState::default()
    };
    append_machine_form_text(&mut dock, "Build\nServer");
    assert_eq!(dock.machine_form.as_ref().unwrap().fields[0], "BuildServer");
    move_machine_form_cursor(&mut dock, 1);
    append_machine_form_text(&mut dock, &"h".repeat(300));
    assert_eq!(
        dock.machine_form.as_ref().unwrap().fields[1]
            .chars()
            .count(),
        255
    );
}

#[test]
fn machine_form_edits_at_unicode_cursor_and_supports_navigation() {
    let mut dock = DockState {
        machine_form: Some(MachineForm::default()),
        ..DockState::default()
    };
    append_machine_form_text(&mut dock, "ab界d");
    move_machine_form_edit_cursor(&mut dock, -2, KeyModifiers::NONE);
    append_machine_form_text(&mut dock, "X");
    assert_eq!(dock.machine_form.as_ref().unwrap().fields[0], "abX界d");

    delete_machine_form_text(&mut dock, false, KeyModifiers::NONE);
    assert_eq!(dock.machine_form.as_ref().unwrap().fields[0], "ab界d");
    delete_machine_form_text(&mut dock, true, KeyModifiers::NONE);
    assert_eq!(dock.machine_form.as_ref().unwrap().fields[0], "abd");

    move_machine_form_edit_cursor_to_edge(&mut dock, false);
    append_machine_form_text(&mut dock, "界");
    assert_eq!(dock.machine_form.as_ref().unwrap().fields[0], "界abd");
    move_machine_form_edit_cursor_to_edge(&mut dock, true);
    assert_eq!(dock.machine_form.as_ref().unwrap().edit_cursors[0], 4);
}

#[test]
fn machine_form_modified_delete_uses_word_and_line_boundaries() {
    let mut dock = DockState {
        machine_form: Some(MachineForm::default()),
        ..DockState::default()
    };
    append_machine_form_text(&mut dock, "Build server alpha");
    delete_machine_form_text(&mut dock, false, KeyModifiers::ALT);
    assert_eq!(
        dock.machine_form.as_ref().unwrap().fields[0],
        "Build server "
    );
    delete_machine_form_text(&mut dock, false, KeyModifiers::CONTROL);
    assert_eq!(dock.machine_form.as_ref().unwrap().fields[0], "Build ");
    delete_machine_form_text(&mut dock, false, KeyModifiers::SUPER);
    assert_eq!(dock.machine_form.as_ref().unwrap().fields[0], "");

    append_machine_form_text(&mut dock, "one two three");
    move_machine_form_edit_cursor_to_edge(&mut dock, false);
    delete_machine_form_text(&mut dock, true, KeyModifiers::CONTROL);
    assert_eq!(dock.machine_form.as_ref().unwrap().fields[0], " two three");
    delete_machine_form_text(&mut dock, true, KeyModifiers::SUPER);
    assert_eq!(dock.machine_form.as_ref().unwrap().fields[0], "");
}

#[test]
fn machine_form_value_window_keeps_cursor_visible_on_long_wide_text() {
    assert_eq!(
        machine_form_value_window("alpha界beta", 0, 5),
        ("alpha".into(), 0)
    );
    assert_eq!(
        machine_form_value_window("alpha界beta", 6, 5),
        ("pha界".into(), 5)
    );
    assert_eq!(
        machine_form_value_window("alpha界beta", 10, 5),
        ("beta".into(), 4)
    );
}

#[test]
fn form_tail_truncation_preserves_wide_character_boundaries() {
    assert_eq!(truncate_form_tail("alpha界", 5), "…ha界");
    assert_eq!(display_columns(&truncate_form_tail("alpha界", 5)), 5);
}

#[test]
fn reconnect_backoff_is_bounded_and_jittered_per_endpoint() {
    let base = Duration::from_secs(10);
    let first = reconnect_delay("alpha:default", 1, base);
    let second = reconnect_delay("alpha:review", 1, base);
    assert!((Duration::from_secs(8)..=Duration::from_secs(12)).contains(&first));
    assert!((Duration::from_secs(8)..=Duration::from_secs(12)).contains(&second));
    assert_ne!(first, second);
}

#[test]
fn disabled_endpoints_have_no_runtime_deadline() {
    let machine = machine_with_sessions("box", &["default"], MachineState::Disabled);
    let machines = HashMap::from([("box".to_string(), machine)]);
    assert!(next_deadline(&machines, None).is_none());
}

#[test]
fn quiet_online_endpoint_schedules_one_health_deadline() {
    let mut machine = machine_with_sessions("box", &["default"], MachineState::Online);
    let evidence = Instant::now();
    machine.runtime.last_evidence = evidence;
    let machines = HashMap::from([("box".to_string(), machine)]);
    let deadline = next_deadline(&machines, None).expect("online health deadline");
    assert_eq!(deadline, evidence + LINK_HEALTH_IDLE);
}

#[test]
fn handshake_timeouts_exhaust_budget_without_idle_retries() {
    let machine = machine_with_sessions("box", &["default"], MachineState::Disabled);
    let mut machines = HashMap::from([("box".to_string(), machine)]);
    for attempt in 1..=3 {
        let old_generation = machines["box"].runtime.generation;
        machines.get_mut("box").unwrap().runtime.state = MachineState::Connecting {
            deadline: Instant::now(),
        };
        expire_connecting(&mut machines);
        let runtime = &machines["box"].runtime;
        assert_ne!(runtime.generation, old_generation);
        assert_eq!(runtime.handshake_failures, attempt);
        if attempt < 3 {
            assert!(matches!(runtime.state, MachineState::Reconnecting { .. }));
        } else {
            assert!(matches!(runtime.state, MachineState::Attention(_)));
            assert!(next_deadline(&machines, None).is_none());
        }
    }
    expire_connecting(&mut machines);
    assert_eq!(machines["box"].runtime.handshake_failures, 3);
    assert!(matches!(
        machines["box"].runtime.state,
        MachineState::Attention(_)
    ));
}

#[test]
fn handshake_eof_uses_the_same_bounded_retry_budget_as_timeout() {
    let mut runtime = new_session_runtime(true, next_connection_generation());
    for attempt in 1..=3 {
        runtime.state = MachineState::Connecting {
            deadline: Instant::now() + Duration::from_secs(10),
        };
        transition_disconnected_endpoint(
            "box",
            "default",
            &mut runtime,
            true,
            "SSH connection closed".into(),
            Instant::now(),
        );
        assert_eq!(runtime.handshake_failures, attempt);
        if attempt < 3 {
            assert!(matches!(runtime.state, MachineState::Reconnecting { .. }));
        } else {
            assert!(matches!(runtime.state, MachineState::Attention(_)));
        }
    }
}

#[test]
fn protocol_failure_and_disabled_machine_never_enter_retry_loop() {
    let mut corrupt = new_session_runtime(true, next_connection_generation());
    corrupt.state = MachineState::Online;
    transition_disconnected_endpoint(
        "box",
        "default",
        &mut corrupt,
        true,
        "remote session protocol failed".into(),
        Instant::now(),
    );
    assert!(matches!(corrupt.state, MachineState::Attention(_)));

    let mut disabled = new_session_runtime(true, next_connection_generation());
    disabled.state = MachineState::Online;
    transition_disconnected_endpoint(
        "box",
        "default",
        &mut disabled,
        false,
        "SSH connection closed".into(),
        Instant::now(),
    );
    assert!(matches!(disabled.state, MachineState::Disabled));
}

#[test]
fn one_endpoint_disconnect_does_not_mutate_a_sibling_runtime() {
    let now = Instant::now();
    let mut failed = new_session_runtime(true, next_connection_generation());
    failed.state = MachineState::Online;
    let mut sibling = new_session_runtime(true, next_connection_generation());
    sibling.state = MachineState::Online;
    sibling.boot_id = Some(42);
    sibling.last_evidence = now;

    transition_disconnected_endpoint(
        "alpha",
        "default",
        &mut failed,
        true,
        "SSH connection closed".into(),
        now,
    );

    assert!(matches!(failed.state, MachineState::Reconnecting { .. }));
    assert!(matches!(sibling.state, MachineState::Online));
    assert_eq!(sibling.boot_id, Some(42));
    assert_eq!(sibling.last_evidence, now);
}

#[test]
fn workspace_reveal_tracks_keyboard_without_fighting_wheel_scroll() {
    let mut rows = vec![MachineDockRow::LocalHeading];
    rows.extend((0..10).map(|index| {
        MachineDockRow::LocalWorkspace(protocol::ShellWorkspace {
            id: format!("w{index}"),
            index,
            name: format!("project{index}"),
            cwd: "~/project".into(),
            branch: None,
            active: index == 0,
            selected: index == 9,
            nested: false,
            dot: "○".into(),
            dot_color: 0,
        })
    }));
    let mut dock = DockState::default();
    reveal_workspace(&rows, &Endpoint::Local, &mut dock, 6, true);
    assert_eq!(dock.scroll, 8);
    dock.scroll = 2;
    reveal_workspace(&rows, &Endpoint::Local, &mut dock, 6, true);
    assert_eq!(
        dock.scroll, 2,
        "unchanged selection must not undo wheel scrolling"
    );
    for row in &mut rows {
        if let MachineDockRow::LocalWorkspace(ws) = row {
            ws.selected = ws.index == 1;
        }
    }
    reveal_workspace(&rows, &Endpoint::Local, &mut dock, 6, true);
    assert_eq!(dock.scroll, 2);
    dock.scroll = 8;
    dock.revealed_workspace = None;
    reveal_workspace(&rows, &Endpoint::Local, &mut dock, 0, false);
    assert_eq!(dock.scroll, 2, "short layouts remain bounded");
}

#[test]
fn one_machine_projects_workspaces_not_saved_session_rows() {
    let mut machine =
        machine_with_sessions("box", &["default", "review", "t03"], MachineState::Online);
    machine.runtime.workspaces = (0..11)
        .map(|index| protocol::ShellWorkspace {
            dot: "○".into(),
            dot_color: protocol::pack(Color::Gray),
            id: format!("workspace-{index}"),
            index,
            name: format!("project-{index}"),
            cwd: "/work/project".into(),
            branch: None,
            active: index == 0,
            selected: false,
            nested: false,
        })
        .collect();
    let machines = HashMap::from([("box".into(), machine)]);
    let rows = machine_dock_rows(&machines, &Endpoint::Local, &[]);
    assert_eq!(rows.len(), 13);
    assert!(matches!(&rows[0], MachineDockRow::LocalHeading));
    assert!(matches!(&rows[1], MachineDockRow::Machine(id) if id == "box"));
    assert!(rows[2..].iter().all(|row| matches!(row, MachineDockRow::RemoteWorkspace(Endpoint::Remote { session, .. }, _) if session == "default")));
    assert!(machines["box"].endpoint("review").is_none());
    assert_eq!(selector_endpoints(&machines).len(), 2);
    let mut keyboard = DockState {
        navigation: Some(12),
        navigation_reveal: true,
        ..DockState::default()
    };
    reveal_workspace(&rows, &Endpoint::Local, &mut keyboard, 3, false);
    assert_eq!(
        keyboard.scroll, 10,
        "Local focus can reach remote workspace rows"
    );
    keyboard.scroll = 2;
    reveal_workspace(&rows, &Endpoint::Local, &mut keyboard, 3, false);
    assert_eq!(
        keyboard.scroll, 2,
        "wheel scrolling is retained until another navigation key"
    );
    keyboard.navigation = Some(0);
    keyboard.navigation_reveal = true;
    reveal_workspace(&rows, &Endpoint::Local, &mut keyboard, 3, false);
    assert_eq!(keyboard.scroll, 0);
    assert_eq!(projected_dock_row_count(&machines, &Endpoint::Local, 0), 1);
    let mut dock = DockState::default();
    dock.collapsed_machines.insert("box".into());
    assert_eq!(
        visible_dock_rows(&machines, &Endpoint::Local, &dock).len(),
        2
    );
    assert_eq!(machines["box"].runtime.workspaces.len(), 11);
    assert!(!dock_layout(&Endpoint::Local, &HashMap::new(), 0).owns_workspaces);
    assert!(
        !dock_layout(&Endpoint::Local, &machines, 0).owns_session_chrome,
        "the local server keeps its native named-session control"
    );
    assert!(
        dock_layout(
            &Endpoint::Remote {
                machine_id: "box".into(),
                session: "default".into(),
            },
            &machines,
            0,
        )
        .owns_session_chrome,
        "remote servers leave session chrome to the owner-local client"
    );
}

#[test]
fn legacy_session_list_does_not_create_runtime_endpoints() {
    let machine = machine_with_sessions(
        "box",
        &["default", "review", "t03", "t04"],
        MachineState::Online,
    );
    let machines = HashMap::from([("box".into(), machine)]);
    assert_eq!(
        selector_endpoints(&machines),
        vec![
            Endpoint::Local,
            Endpoint::Remote {
                machine_id: "box".into(),
                session: "default".into()
            }
        ]
    );
    assert!(machines["box"].endpoint("review").is_none());
    assert_eq!(dock_row_height(&MachineDockRow::LocalHeading, true), 1);
    assert_eq!(
        dock_row_height(&MachineDockRow::Machine("box".into()), true),
        2
    );
}

#[test]
fn endpoint_identity_is_machine_and_session_without_channels() {
    let review = Endpoint::Remote {
        machine_id: "box".into(),
        session: "review".into(),
    };
    let same = Endpoint::Remote {
        machine_id: "box".into(),
        session: "review".into(),
    };
    let other = Endpoint::Remote {
        machine_id: "box".into(),
        session: "default".into(),
    };
    assert!(same_selection(&review, &same));
    assert!(!same_selection(&review, &other));
}

#[test]
fn file_links_require_both_local_endpoint_and_terminal_filesystem() {
    let remote = Endpoint::Remote {
        machine_id: "box".into(),
        session: "default".into(),
    };
    assert!(allow_host_file_links(&Endpoint::Local, true));
    assert!(!allow_host_file_links(&Endpoint::Local, false));
    assert!(!allow_host_file_links(&remote, true));
}

#[test]
fn only_the_owner_local_endpoint_can_switch_named_sessions() {
    assert!(matches!(
        owner_local_session_switch(&Endpoint::Local, "review".into()),
        Some(super::super::client::ClientExit::SwitchSession(name)) if name == "review"
    ));
    assert!(
        owner_local_session_switch(
            &Endpoint::Remote {
                machine_id: "box".into(),
                session: "default".into(),
            },
            "remote-review".into(),
        )
        .is_none(),
        "a remote server cannot reinterpret its session menu as local navigation"
    );
}

#[test]
fn endpoint_switches_use_active_native_geometry_over_stale_local_bounds() {
    let rect = |width, height| ShellDockRect {
        resize: None,
        session_slot: None,
        session_button: None,
        overlay: None,
        overlay_dims_background: false,
        workspace_focused: false,
        branch_fg: 0,
        workspace_modal: false,
        x: 0,
        y: 1,
        width,
        height,
        show_paths: false,
        normal_fg: 0,
        secondary_fg: 0,
        active_fg: 0,
        active_secondary_fg: 0,
        active_bg: 0,
        chrome: protocol::MachineFormTheme {
            surface: 0,
            border: 0,
            text: 0,
            subtext0: 0,
            subtext1: 0,
            accent: 0,
            accent_text: 0,
            divider: 0,
            rule: 0,
            error: 0,
        },
    };
    let owner = rect(28, 12);
    let mut remote = rect(40, 8);
    remote.show_paths = true;
    let endpoint = Endpoint::Remote {
        machine_id: "box".into(),
        session: "default".into(),
    };

    assert_eq!(active_shell_rect(Some(remote)), Some(remote));
    remote.show_paths = false;
    assert_eq!(
        active_shell_rect(Some(remote)),
        Some(remote),
        "remote Hide Path must not inherit Local settings"
    );
    assert_eq!(
        active_shell_rect(None),
        None,
        "an active compact endpoint must clear stale desktop dock geometry"
    );
    assert_eq!(
        candidate_shell_rect(&endpoint, None, Some(owner), Some(owner)),
        Some(owner)
    );
    assert_eq!(
        candidate_shell_rect(&Endpoint::Local, None, Some(owner), Some(owner)),
        Some(owner)
    );
    for endpoint in [&endpoint, &Endpoint::Local] {
        assert_eq!(
            candidate_shell_rect(endpoint, Some(None), Some(owner), Some(owner)),
            None,
            "a hidden sidebar must not be covered with another endpoint's dock"
        );
    }
    assert_eq!(active_shell_rect(None), None);
}

#[test]
fn local_failover_replaces_only_the_pending_selection() {
    let mut candidate = Some(SurfaceCandidate {
        ticket: 1,
        endpoint: Endpoint::Remote {
            machine_id: "box".into(),
            session: "review".into(),
        },
        welcomed: true,
        ready: false,
        shell_dock: None,
        boot_id: Some(7),
        deadline: Instant::now() + Duration::from_secs(1),
    });
    replace_candidate_with_local(&mut candidate);
    assert!(matches!(
        candidate.as_ref().map(|candidate| &candidate.endpoint),
        Some(Endpoint::Local)
    ));
}

#[test]
fn a_failed_local_write_keeps_the_servers_shutdown_reason() {
    use crate::ipc::client::ClientExit;
    let wait = Duration::from_millis(200);
    let reason = |reason: &str| ServerMessage::ServerShutdown {
        reason: reason.to_string(),
    };
    let (events, queue) = mpsc::sync_channel(8);
    events.send(ShellEvent::LocalClosed(7)).unwrap();
    events
        .send(ShellEvent::Local(7, reason(protocol::SHUTDOWN_STOPPED)))
        .unwrap();
    events
        .send(ShellEvent::Local(0, reason(protocol::SHUTDOWN_RESTARTING)))
        .unwrap();
    // Other connections' events are skipped; the restart keeps its long wait.
    assert!(matches!(
        local_exit_after_send_failure(&queue, 0, wait),
        ClientExit::ServerGone { announced: true }
    ));

    events
        .send(ShellEvent::Local(0, reason(protocol::SHUTDOWN_STOPPED)))
        .unwrap();
    assert!(matches!(
        local_exit_after_send_failure(&queue, 0, wait),
        ClientExit::ServerStopped
    ));

    events.send(ShellEvent::LocalClosed(0)).unwrap();
    assert!(matches!(
        local_exit_after_send_failure(&queue, 0, wait),
        ClientExit::ServerGone { announced: false }
    ));

    // Nothing arrives: give up after the bounded wait.
    let started = Instant::now();
    assert!(matches!(
        local_exit_after_send_failure(&queue, 0, wait),
        ClientExit::ServerGone { announced: false }
    ));
    assert!(started.elapsed() >= wait);
}

#[test]
fn only_a_failed_local_write_counts_as_a_lost_server() {
    use crate::ipc::client::ClientExit;
    let failed = || LocalSendFailed(std::io::ErrorKind::BrokenPipe.into()).into();
    let other = local_connection_lost(anyhow!("terminal error"), None, None);
    assert!(other.is_err());
    let lost = local_connection_lost(failed(), None, None);
    assert!(matches!(
        lost,
        Ok(ClientExit::ServerGone { announced: false })
    ));
    // A notice the loop already read decides, without waiting on the queue.
    let restarted = local_connection_lost(failed(), Some(protocol::SHUTDOWN_RESTARTING), None);
    assert!(matches!(
        restarted,
        Ok(ClientExit::ServerGone { announced: true })
    ));
    let (_events, queue) = mpsc::sync_channel::<ShellEvent>(1);
    let started = Instant::now();
    let stopped = local_connection_lost(failed(), Some(protocol::SHUTDOWN_STOPPED), Some(&queue));
    assert!(matches!(stopped, Ok(ClientExit::ServerStopped)));
    assert!(started.elapsed() < SHUTDOWN_NOTICE_WAIT);
}
