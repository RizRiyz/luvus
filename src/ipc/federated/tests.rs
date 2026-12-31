//! Behavioral tests for `FederatedShell`, `FederatedDock`, and `HostDisplay`
//! handshake, endpoint lifecycle, filtering/search, form editing, and chrome.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::buffer::Cell;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
#[cfg(unix)]
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::Color;

use crate::ipc::protocol::{
    self, ClientMessage, DiffRun, FrameData, FrameDiff, HostCursorStyle, MachineFormTheme,
    ServerMessage, ShellDockBlock, ShellDockRect, ShellResize, ShellSidebars, ShellWorkspace,
    SurfaceInterest, PROTOCOL_VERSION,
};
use crate::machine::catalog::MachineProfile;

use super::dock::{
    active_shell_rect, candidate_shell_rect, display_columns, dock_row_height, dock_row_hit,
    federated_key_identity, frame_diff_intersects_rect, in_heading_gutter, install_prompt_choice,
    machine_dock_rows, machine_form_label_x, machine_form_value_window, machine_header_active,
    move_machine_popup_selection, resized_workspace_width, selector_endpoints,
    shell_rect_matches_sidebar_state, shell_workspace_matches, truncate_form_tail, DockAction,
    DockHit, FederatedDock, KeyOwner, MachineDockRow, MachineForm, OwnedKeyPhase,
    ENDPOINT_HEADING_INDENT,
};
use super::host_display::{self, ClientExit, HandshakeProbes, HostCapabilities};
use super::negotiate_local;
use super::shell::{
    activate_surface_messages, allow_host_file_links, dock_layout, machine_can_disconnect,
    new_machine_runtime, new_session_runtime, owner_local_session_switch, prepare_surface_messages,
    projected_dock_row_count, reconnect_delay, remote_probe_preface, same_selection,
    transition_disconnected_endpoint, Endpoint, MachineRuntime, MachineState,
};
#[cfg(unix)]
use super::shell::{
    ShellCommand, ShellEvent, ShellTransport, LINK_HANDSHAKE_TIMEOUT, LINK_HEALTH_IDLE,
    LINK_HEALTH_TIMEOUT,
};
#[cfg(unix)]
use super::test_support::ShellFixture;

fn shell_rect(overlay: Option<ShellDockBlock>, dims: bool) -> ShellDockRect {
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
        chrome: MachineFormTheme {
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

fn machine_with_sessions(id: &str, sessions: &[&str], state: MachineState) -> MachineRuntime {
    let mut profile = MachineProfile::new(id.to_string(), id.to_string());
    profile.preferred_session = sessions.first().map(|session| (*session).to_string());
    profile.sessions = sessions
        .iter()
        .map(|session| (*session).to_string())
        .collect();
    let mut machine = new_machine_runtime(profile, Instant::now());
    machine.runtime.state = state;
    machine
}

fn shell_workspace(index: u16, name: &str) -> ShellWorkspace {
    ShellWorkspace {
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
fn heading_gutter_ends_where_the_label_begins() {
    let label_column = ENDPOINT_HEADING_INDENT + 2;
    for rect_x in [0u16, 1, 7] {
        assert!(in_heading_gutter(rect_x, rect_x + ENDPOINT_HEADING_INDENT));
        assert!(in_heading_gutter(
            rect_x,
            rect_x + ENDPOINT_HEADING_INDENT + 1
        ));
        assert!(!in_heading_gutter(rect_x, rect_x + label_column));
        assert!(!in_heading_gutter(rect_x, rect_x + label_column + 5));
    }
}

#[cfg(not(windows))]
#[test]
fn handshake_preserves_partial_colors_consumed_before_probe_deadline() {
    let mut server_bytes = Vec::new();
    protocol::write_message(
        &mut server_bytes,
        &ServerMessage::Welcome {
            version: PROTOCOL_VERSION,
            error: None,
        },
    )
    .unwrap();
    protocol::write_message(
        &mut server_bytes,
        &ServerMessage::Ready {
            probe_terminal: true,
            probe_graphics: false,
        },
    )
    .unwrap();

    let mut partial = crate::terminal::theme_probe::ColorAccumulator::default();
    partial.push_sequence(b"\x1b]10;rgb:aa/bb/cc\x07");
    let capabilities = HostCapabilities::default();
    let mut client_out = Vec::new();
    let outcome = host_display::negotiate_session(
        std::io::Cursor::new(server_bytes),
        &mut client_out,
        host_display::HandshakeRequest {
            cols: 80,
            rows: 24,
            input_started: false,
        },
        &capabilities,
        Ok,
        HandshakeProbes {
            probe_colors: move || crate::terminal::theme_probe::ProbeResult {
                colors: None,
                pending: Vec::new(),
                partial,
            },
            probe_graphics: || (None, Vec::new()),
            probe_cell_size: || (None, Vec::new()),
            request_graphics: || false,
        },
    )
    .unwrap();

    let mut retained = outcome.partial;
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
            let capabilities = HostCapabilities::default();
            let result = negotiate_local(
                client,
                &mut writer,
                (80, 24),
                0,
                &capabilities,
                HandshakeProbes {
                    probe_colors: crate::terminal::theme_probe::ProbeResult::default,
                    probe_graphics: move || {
                        graphics_probe_flag.store(true, std::sync::atomic::Ordering::Release);
                        (None, Vec::new())
                    },
                    probe_cell_size: || (None, Vec::new()),
                    request_graphics: || false,
                },
            );
            let result = result.map(|_| ()).map_err(|error| error.to_string());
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
            probe_graphics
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

    let (version, err) = host_display::read_welcome_message(&mut &bytes[..]).unwrap();
    let error = host_display::validate_welcome(version, err).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("protocol version mismatch"));
    assert!(message.contains("luvus server restart"));
}

#[test]
fn frame_diff_repaints_only_when_it_touches_the_client_dock() {
    let dock = Rect::new(0, 2, 24, 12);
    let diff = |start, cells| FrameDiff {
        width: 100,
        height: 30,
        runs: vec![DiffRun {
            start,
            fg: 0,
            bg: 0,
            mods: 0,
            symbols: vec![" ".to_string(); cells],
        }],
        cursor: None,
        cursor_visible: false,
        cursor_style: HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    assert!(frame_diff_intersects_rect(&diff(205, 4), dock));
    assert!(frame_diff_intersects_rect(&diff(195, 10), dock));
    assert!(!frame_diff_intersects_rect(&diff(250, 20), dock));
    assert!(!frame_diff_intersects_rect(&diff(1_500, 20), dock));
}

#[test]
fn frame_diff_resamples_a_light_space_over_the_previous_owner_base() {
    let dark = dark_owner_base();
    let mut dock = FederatedDock::default();
    dock.rect = Some(shell_rect(None, false));
    dock.base = dark.clone();
    dock.owner_base = Some(dark);
    dock.dirty = false;
    let light = Color::Rgb(250, 240, 220);
    let diff = FrameDiff {
        width: 100,
        height: 30,
        runs: vec![DiffRun {
            start: 2 * 100,
            fg: protocol::pack(Color::Reset),
            bg: protocol::pack(light),
            mods: 0,
            symbols: vec![" ".to_string()],
        }],
        cursor: None,
        cursor_visible: false,
        cursor_style: HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    assert!(dock.resample_base_from_diff(&diff, true));
    assert_eq!(dock.owner_base.as_ref().map(|cell| cell.bg), Some(light));
    assert_eq!(dock.base.bg, light);
    assert!(dock.dirty);
}

#[test]
fn frame_diff_ignores_spaces_inside_the_workspace_popup_or_dimmed_backdrop() {
    let light = Color::Rgb(250, 240, 220);
    for (start, dims) in [(4 * 100 + 2, false), (2 * 100, true)] {
        let dark = dark_owner_base();
        let mut dock = FederatedDock::default();
        dock.rect = Some(shell_rect(
            Some(ShellDockBlock {
                x: 2,
                y: 4,
                width: 10,
                height: 4,
            }),
            dims,
        ));
        dock.base = dark.clone();
        dock.owner_base = Some(dark);
        dock.dirty = false;
        let diff = FrameDiff {
            width: 100,
            height: 30,
            runs: vec![DiffRun {
                start,
                fg: protocol::pack(Color::Reset),
                bg: protocol::pack(light),
                mods: 0,
                symbols: vec![" ".to_string()],
            }],
            cursor: None,
            cursor_visible: false,
            cursor_style: HostCursorStyle::default(),
            graphics: Vec::new(),
        };
        assert!(!dock.resample_base_from_diff(&diff, true));
        assert_eq!(
            dock.owner_base.as_ref().map(|cell| cell.bg),
            Some(Color::Rgb(20, 20, 20))
        );
        assert_eq!(dock.base.bg, Color::Rgb(20, 20, 20));
        assert!(!dock.dirty);
    }
}

#[test]
fn full_frames_do_not_cache_dimmed_or_occluded_dock_cells() {
    let dark = dark_owner_base();
    let dimmed_rect = shell_rect(None, true);
    let mut dimmed = FederatedDock::default();
    dimmed.rect = Some(dimmed_rect);
    dimmed.owner_style = Some(dimmed_rect);
    dimmed.base = dark.clone();
    dimmed.owner_base = Some(dark);
    let light = Color::Rgb(250, 240, 220);
    let frame = FrameData {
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
        cursor_style: HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    dimmed.cache_projection(&frame, true, true);
    assert_eq!(
        dimmed.owner_base.as_ref().map(|cell| cell.bg),
        Some(Color::Rgb(20, 20, 20))
    );

    let mut dock = FederatedDock::default();
    let mut rect = shell_rect(None, false);
    rect.y = 0;
    rect.width = 2;
    rect.height = 1;
    let make_frame = |color| {
        let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 2, 1));
        buf[(0, 0)].set_bg(color);
        protocol::frame_from_buffer(&buf, None, false, HostCursorStyle::default())
    };
    let normal = Color::Rgb(25, 45, 65);
    let restored = Color::Rgb(20, 45, 55);
    dock.rect = Some(rect);
    dock.cache_projection(&make_frame(normal), true, true);
    assert_eq!(dock.base.bg, normal);
    for (x, dim) in [(1, true), (0, false)] {
        rect.overlay = Some(ShellDockBlock {
            x,
            y: 0,
            width: 1,
            height: 1,
        });
        rect.overlay_dims_background = dim;
        dock.rect = Some(rect);
        dock.cache_projection(&make_frame(Color::Red), true, true);
        assert_eq!(dock.base.bg, normal);
        assert_eq!(dock.owner_base.as_ref().unwrap().bg, normal);
    }
    rect.overlay = None;
    dock.rect = Some(rect);
    dock.cache_projection(&make_frame(restored), true, true);
    assert_eq!(dock.owner_base.as_ref().unwrap().bg, restored);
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

#[cfg(unix)]
#[test]
fn machine_catalog_notifications_are_revision_fenced() {
    let mut f = ShellFixture::new();
    f.local(ServerMessage::MachineCatalogChanged { revision: 5 })
        .unwrap();
    assert_eq!(f.shell.catalog_revision, 5);
    assert!(f.shell.refresh_catalog);

    f.shell.refresh_catalog = false;
    f.local(ServerMessage::MachineCatalogChanged { revision: 5 })
        .unwrap();
    f.local(ServerMessage::MachineCatalogChanged { revision: 4 })
        .unwrap();
    assert!(!f.shell.refresh_catalog);

    f.local(ServerMessage::MachineCatalogChanged { revision: 6 })
        .unwrap();
    assert!(f.shell.refresh_catalog);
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
    let mut dock = FederatedDock::default();
    dock.navigation = Some(0);
    let phase = |dock: &mut FederatedDock, code| {
        let key = KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Repeat);
        dock.key_owners
            .insert(federated_key_identity(key), KeyOwner::Client);
        dock.owned_key_phase(&ClientMessage::Key(key), &Endpoint::Local)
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
    assert_eq!(phase(&mut dock, KeyCode::Down), OwnedKeyPhase::ClientRepeat);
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
    let mut dock = FederatedDock::default();
    let key =
        |code, kind| ClientMessage::Key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind));
    let down = federated_key_identity(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    let pressed_endpoint = Endpoint::Local;
    let active = Endpoint::Remote {
        machine_id: "other".into(),
        session: "default".into(),
    };

    dock.key_owners
        .insert(down, KeyOwner::Server(pressed_endpoint.clone()));
    dock.selector_open = true;
    assert_eq!(
        dock.owned_key_phase(&key(KeyCode::Down, KeyEventKind::Repeat), &active),
        OwnedKeyPhase::Server(pressed_endpoint.clone())
    );
    assert_eq!(
        dock.owned_key_phase(&key(KeyCode::Down, KeyEventKind::Release), &active),
        OwnedKeyPhase::Server(pressed_endpoint)
    );
    assert!(!dock.key_owners.contains_key(&down));

    dock.key_owners.insert(down, KeyOwner::Client);
    assert_eq!(
        dock.owned_key_phase(&key(KeyCode::Down, KeyEventKind::Repeat), &active),
        OwnedKeyPhase::ClientRepeat
    );
    dock.selector_open = false;
    assert_eq!(
        dock.owned_key_phase(&key(KeyCode::Down, KeyEventKind::Repeat), &active),
        OwnedKeyPhase::Consume
    );
    assert_eq!(
        dock.owned_key_phase(&key(KeyCode::Down, KeyEventKind::Release), &active),
        OwnedKeyPhase::Consume
    );
    assert!(!dock.key_owners.contains_key(&down));

    let enter = federated_key_identity(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    dock.selector_open = true;
    dock.key_owners.insert(enter, KeyOwner::Client);
    assert_eq!(
        dock.owned_key_phase(&key(KeyCode::Enter, KeyEventKind::Repeat), &active),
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

#[cfg(unix)]
#[test]
fn connect_revives_a_parked_machine_but_not_a_live_one() {
    for state in [
        MachineState::Attention("connection failed repeatedly".into()),
        MachineState::Disabled,
    ] {
        let mut f = ShellFixture::new();
        let mut machine = machine_with_sessions("box", &["default"], state);
        machine.runtime.handshake_failures = 3;
        machine.runtime.backoff = Duration::from_secs(30);
        let profile = machine.profile.clone();
        f.shell.machines.insert("box".into(), machine);
        f.handle(ShellEvent::MachineCreated(Ok(
            crate::machine::ProfileSetupOutcome::Ready(profile),
        )))
        .unwrap();
        let runtime = &f.shell.machines["box"].runtime;
        assert!(matches!(runtime.state, MachineState::Reconnecting { at } if at <= f.now));
        assert_eq!(runtime.handshake_failures, 0);
        assert_eq!(runtime.backoff, Duration::from_secs(1));
    }

    // Online machine stays Online when selected again.
    let mut f = ShellFixture::new();
    f.add_online_machine("box", None, None);
    let profile = f.shell.machines["box"].profile.clone();
    f.handle(ShellEvent::MachineCreated(Ok(
        crate::machine::ProfileSetupOutcome::Ready(profile),
    )))
    .unwrap();
    assert!(matches!(
        f.shell.machines["box"].runtime.state,
        MachineState::Online
    ));
}

#[cfg(unix)]
#[test]
fn machine_disconnect_fences_events_and_stops_retry_without_clearing_workspaces() {
    let mut f = ShellFixture::new();
    f.add_online_machine("box", None, None);
    f.shell.machines.get_mut("box").unwrap().runtime.workspaces = vec![shell_workspace(0, "repo")];
    let generation = f.shell.machines["box"].runtime.generation;
    f.shell.dock.machine_popup = Some(super::dock::MachinePopup::Menu {
        machine_id: "box".into(),
        label: "box".into(),
        anchor: (5, 5),
        rect: None,
        remove_rect: None,
        selected: 0,
    });
    f.input(ClientMessage::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )))
    .unwrap();
    let runtime = &f.shell.machines["box"].runtime;
    assert_ne!(runtime.generation, generation);
    assert!(matches!(runtime.state, MachineState::Disabled));
    assert!(!f.transport.is_remote_connected("box", "default"));
    assert_eq!(runtime.workspaces.len(), 1);
}

#[test]
fn saved_machine_navigation_preserves_fields_and_uses_catalog_identity() {
    let mut dock = FederatedDock::default();
    dock.machine_form = Some(MachineForm::default());
    dock.saved_ids = vec!["first".into(), "second".into()];
    dock.append_machine_form_text("unfinished name");
    dock.move_machine_form_cursor(3);
    assert_eq!(
        dock.machine_form
            .as_ref()
            .unwrap()
            .selected_saved
            .as_deref(),
        Some("first")
    );
    dock.append_machine_form_text("must not edit a saved row");
    assert_eq!(
        dock.machine_form.as_ref().unwrap().fields[0],
        "unfinished name"
    );
    dock.move_machine_form_cursor(1);
    assert_eq!(
        dock.machine_form
            .as_ref()
            .unwrap()
            .selected_saved
            .as_deref(),
        Some("second")
    );
    dock.move_machine_form_cursor(-4);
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
    let mut dock = FederatedDock::default();
    dock.machine_form = Some(MachineForm {
        selected_saved: Some("box".into()),
        ..MachineForm::default()
    });
    let machine = machine_with_sessions("box", &["default"], MachineState::Online);
    let mut machines = HashMap::from([("box".into(), machine)]);
    let mut actions = Vec::new();
    dock.activate_machine_form(&machines, false, &mut actions);
    assert!(matches!(
        actions.as_slice(),
        [DockAction::OpenPendingEndpoint(Endpoint::Remote { machine_id, session })]
            if machine_id == "box" && session == "default"
    ));
    assert!(dock.machine_form.as_ref().unwrap().submitting);
    machines.clear();
    actions.clear();
    dock.activate_machine_form(&machines, false, &mut actions);
    assert!(dock.machine_form.as_ref().unwrap().error.is_some());
}

#[test]
fn workspace_drag_width_obeys_both_native_seams_and_bounds() {
    let mut seam = ShellResize {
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
    let mut dock = FederatedDock::default();
    let theme = dock.form_theme;
    let resize = ShellResize {
        left: true,
        column: 25,
        top: 2,
        bottom: 29,
        origin: 0,
        maximum: 44,
    };
    dock.width_drag = Some(resize);
    dock.sidebars = Some(ShellSidebars {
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

    assert!(dock.update_client_sidebar_drag(35));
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
    let mut state = ShellSidebars {
        revision: 8,
        layout: crate::config::Config::default().sidebars(),
        workspace_paths: true,
    };
    state.layout.left.width = 36;
    let resize = ShellResize {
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
        chrome: FederatedDock::default().form_theme,
    };

    assert!(shell_rect_matches_sidebar_state(rect, &state));
    state.layout.left.width = 26;
    assert!(!shell_rect_matches_sidebar_state(rect, &state));
}

#[test]
fn acknowledged_sidebar_revision_is_not_resent() {
    let mut dock = FederatedDock::default();
    dock.sidebars = Some(ShellSidebars {
        revision: 8,
        layout: crate::config::Config::default().sidebars(),
        workspace_paths: true,
    });

    assert!(!dock.has_newer_sidebar_revision(8));
    dock.sidebars.as_mut().unwrap().revision = 9;
    assert!(dock.has_newer_sidebar_revision(8));
}

#[test]
fn owner_session_chrome_uses_the_active_minimum_width_slot() {
    let active_slot = ShellDockBlock {
        x: 5,
        y: 0,
        width: 14,
        height: 1,
    };
    let mut dock = FederatedDock::default();
    dock.local_session = "uxfix".into();
    dock.owner_session_slot = Some(Rect::new(5, 0, 24, 1));
    dock.owner_session_button = Some(Rect::new(5, 0, 7, 1));
    dock.rect = Some(ShellDockRect {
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
        chrome: FederatedDock::default().form_theme,
    });

    let (slot, button, label) = dock.owner_session_projection().unwrap();
    assert_eq!(slot, Rect::new(5, 0, 14, 1));
    assert_eq!(button, Rect::new(5, 0, 7, 1));
    assert_eq!(label, " uxfix ");
    assert_eq!(slot.right(), 19);
    assert!(button.right() <= slot.right());
}

#[test]
fn shell_geometry_commits_atomically_with_the_next_frame() {
    let theme = FederatedDock::default().form_theme;
    let resize = ShellResize {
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
        resize: Some(ShellResize {
            column: 94,
            ..resize
        }),
        ..current
    };
    let mut dock = FederatedDock::default();
    dock.rect = Some(current);
    dock.pending_rect = Some(Some(next));
    dock.dirty = false;
    assert_eq!(dock.rect, Some(current));
    dock.apply_pending_shell_rect();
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
    let mut dock = FederatedDock::default();
    dock.navigation = Some(2);
    dock.hover = Some(DockHit::LocalWorkspace(0));
    dock.dirty = false;
    let remote = DockHit::RemoteWorkspace(
        Endpoint::Remote {
            machine_id: "box".into(),
            session: "default".into(),
        },
        0,
    );
    assert!(dock.claim_pointer_navigation(Some(&remote)));
    assert!(dock.navigation.is_none());
    assert_eq!(dock.hover, Some(remote));
    assert!(dock.dirty);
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
    let mut dock = FederatedDock::default();
    dock.navigation = Some(0);
    dock.selected_hit = Some(DockHit::RemoteWorkspace(
        Endpoint::Remote {
            machine_id: "box".into(),
            session: "default".into(),
        },
        0,
    ));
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
    dock.remember_selection(&unfiltered);
    assert_eq!(dock.navigation, Some(1));
    dock.remember_selection(&kept);
    assert_eq!(dock.navigation, Some(0));
    assert_eq!(dock.selected_hit, Some(dock_row_hit(&kept[0])));

    let local_only = vec![MachineDockRow::LocalWorkspace(shell_workspace(0, "alpha"))];
    dock.remember_selection(&local_only);
    assert!(dock.activation_blocked);
    assert!(dock.selected_hit.is_none());
    dock.workspace_search.begin();
    dock.workspace_search.append("alpha");
    dock.locate_shell_search(&kept, true, true);
    assert!(dock.search_miss);
    assert!(dock.selected_hit.is_none());
}

#[cfg(unix)]
#[test]
fn toast_blocks_new_dock_resizes_but_not_an_owned_drag() {
    let layout = crate::config::Config::default().sidebars();
    let width = layout.left.width;
    let seam = ShellResize {
        left: true,
        column: width - 1,
        top: 2,
        bottom: 23,
        origin: 0,
        maximum: 44,
    };
    for scoped in [true, false] {
        let mut f = ShellFixture::new();
        f.add_online_machine("box", None, None);
        f.shell.active = Endpoint::Remote {
            machine_id: "box".into(),
            session: "default".into(),
        };
        f.shell.dock.sidebars = scoped.then(|| ShellSidebars {
            revision: 1,
            layout: layout.clone(),
            workspace_paths: false,
        });
        f.shell.dock.workspace_width = Some(width);
        f.shell.dock.rect = Some(ShellDockRect {
            resize: Some(seam),
            session_slot: None,
            session_button: None,
            overlay: Some(ShellDockBlock {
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
            chrome: FederatedDock::default().form_theme,
        });
        let click = |kind, row| {
            ClientMessage::Mouse(MouseEvent {
                kind,
                column: seam.column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        f.input(click(MouseEventKind::Down(MouseButton::Left), 20))
            .unwrap();
        assert!(
            f.take_remote("box", "default").is_none(),
            "covered seam press must not be forwarded"
        );
        assert!(f.shell.dock.width_drag.is_none());

        f.input(click(MouseEventKind::Down(MouseButton::Left), 6))
            .unwrap();
        assert_eq!(f.shell.dock.width_drag, Some(seam));
        f.input(click(MouseEventKind::Up(MouseButton::Left), 20))
            .unwrap();
        assert!(
            f.shell.dock.width_drag.is_none(),
            "release over a toast ends an existing drag"
        );
    }
}

#[cfg(unix)]
#[test]
fn native_workspace_popup_receives_keys_and_paste_over_dock_filter() {
    let mut f = ShellFixture::new();
    f.add_online_machine("box", None, None);
    f.shell.dock.rect = Some(ShellDockRect {
        workspace_modal: true,
        ..shell_rect(None, false)
    });
    f.shell.dock.navigation = Some(0);
    f.shell.dock.focus_seen = true;
    f.shell.dock.workspace_query.begin();

    for message in [
        ClientMessage::Key(KeyCode::Char('a').into()),
        ClientMessage::Key(KeyCode::Down.into()),
        ClientMessage::Key(KeyCode::Enter.into()),
        ClientMessage::Key(KeyCode::Esc.into()),
        ClientMessage::Paste("branch-name".into()),
    ] {
        f.input(message.clone()).unwrap();
        assert!(
            f.take_local().is_some(),
            "native popup owns input and receives it directly"
        );
    }
    assert!(f.shell.dock.workspace_query.editing());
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
    let mut dock = FederatedDock::default();
    dock.workspace_query.begin();
    dock.workspace_query.append("bld");
    dock.workspace_query.commit();
    let rows = dock.visible_rows(&machines, &Endpoint::Local);
    assert_eq!(
        rows.iter()
            .filter(|row| matches!(row, MachineDockRow::RemoteWorkspace(..)))
            .count(),
        1
    );
    dock.workspace_search.begin();
    dock.workspace_search.append("bld");
    dock.locate_shell_search(&rows, true, true);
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
    let mut dock = FederatedDock::default();
    dock.local_workspaces = vec![other, parent, child];
    dock.workspace_query.begin();
    dock.workspace_query.append("feature");
    dock.workspace_query.commit();
    let rows = dock.visible_rows(&machines, &Endpoint::Local);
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
fn federated_search_cancel_reveals_origin_and_keeps_hidden_identity_blocked() {
    let mut dock = FederatedDock::default();
    dock.local_workspaces = (0..8)
        .map(|index| shell_workspace(index, &format!("row{index}")))
        .collect();
    dock.navigation = Some(0);
    dock.selected_hit = Some(DockHit::LocalWorkspace(0));
    dock.selected_workspace_id = Some("local:row0-0".into());
    dock.scroll = 0;
    let rows = dock.visible_rows(&HashMap::new(), &Endpoint::Local);
    dock.search_origin = dock.selected_hit.clone();
    dock.search_origin_id = dock.selected_workspace_id.clone();
    dock.workspace_search.begin();
    dock.workspace_search.append("row7");
    dock.locate_shell_search(&rows, true, true);
    dock.reveal_workspace(&rows, &Endpoint::Local, 2, false);
    let match_scroll = dock.scroll;
    assert!(match_scroll > 1);
    assert!(!dock.navigation_reveal);

    dock.restore_canceled_shell_search(&rows);
    assert_eq!(dock.navigation, Some(1));
    assert!(dock.navigation_reveal);
    dock.reveal_workspace(&rows, &Endpoint::Local, 2, false);
    assert!(dock.scroll <= 1 && dock.scroll < match_scroll);

    dock.scroll = 3;
    dock.reveal_workspace(&rows, &Endpoint::Local, 2, false);
    assert_eq!(dock.scroll, 3);

    // Search/filter ID stability across reorders and replacements.
    let mut dock2 = FederatedDock::default();
    dock2.local_workspaces = vec![shell_workspace(0, "alpha"), shell_workspace(1, "beta")];
    dock2.navigation = Some(1);
    dock2.selected_hit = Some(DockHit::LocalWorkspace(0));
    dock2.selected_workspace_id = Some("local:alpha-0".into());
    let machines = HashMap::new();
    let rows2 = dock2.visible_rows(&machines, &Endpoint::Local);
    dock2.workspace_search.begin();
    dock2.workspace_search.append("beta");
    dock2.locate_shell_search(&rows2, true, true);
    assert_eq!(dock2.selected_hit, Some(DockHit::LocalWorkspace(1)));
    assert_eq!(
        dock2.visible_rows(&machines, &Endpoint::Local).len(),
        rows2.len()
    );
    dock2.workspace_query.begin();
    dock2.workspace_query.append("alpha");
    dock2.workspace_query.commit();
    let filtered = dock2.visible_rows(&machines, &Endpoint::Local);
    dock2.remember_selection(&filtered);
    assert!(dock2.activation_blocked);
    dock2.locate_shell_search(&filtered, true, false);
    assert!(dock2.search_miss);
    dock2.workspace_query.clear_committed();
    dock2.selected_hit = Some(DockHit::LocalWorkspace(1));
    dock2.selected_workspace_id = Some("local:beta-1".into());
    dock2.local_workspaces[1].index = 4;
    let reordered = dock2.visible_rows(&machines, &Endpoint::Local);
    dock2.remember_selection(&reordered);
    assert_eq!(dock2.selected_hit, Some(DockHit::LocalWorkspace(4)));
    dock2.local_workspaces[1] = shell_workspace(4, "replacement");
    let replaced = dock2.visible_rows(&machines, &Endpoint::Local);
    dock2.remember_selection(&replaced);
    assert!(dock2.activation_blocked);
}

#[test]
fn machine_form_editing_bounds_unicode_cursor_and_windowing() {
    let mut dock = FederatedDock::default();
    dock.machine_form = Some(MachineForm::default());
    dock.append_machine_form_text("Build\nServer");
    assert_eq!(dock.machine_form.as_ref().unwrap().fields[0], "BuildServer");
    dock.move_machine_form_cursor(1);
    dock.append_machine_form_text(&"h".repeat(300));
    assert_eq!(
        dock.machine_form.as_ref().unwrap().fields[1]
            .chars()
            .count(),
        255
    );

    let mut dock = FederatedDock::default();
    dock.machine_form = Some(MachineForm::default());
    dock.append_machine_form_text("ab界d");
    dock.move_machine_form_edit_cursor(-2, KeyModifiers::NONE);
    dock.append_machine_form_text("X");
    assert_eq!(dock.machine_form.as_ref().unwrap().fields[0], "abX界d");
    dock.delete_machine_form_text(false, KeyModifiers::NONE);
    assert_eq!(dock.machine_form.as_ref().unwrap().fields[0], "ab界d");
    dock.delete_machine_form_text(true, KeyModifiers::NONE);
    assert_eq!(dock.machine_form.as_ref().unwrap().fields[0], "abd");
    dock.move_machine_form_edit_cursor_to_edge(false);
    dock.append_machine_form_text("界");
    assert_eq!(dock.machine_form.as_ref().unwrap().fields[0], "界abd");
    dock.move_machine_form_edit_cursor_to_edge(true);
    assert_eq!(dock.machine_form.as_ref().unwrap().edit_cursors[0], 4);

    let mut dock = FederatedDock::default();
    dock.machine_form = Some(MachineForm::default());
    dock.append_machine_form_text("Build server alpha");
    dock.delete_machine_form_text(false, KeyModifiers::ALT);
    assert_eq!(
        dock.machine_form.as_ref().unwrap().fields[0],
        "Build server "
    );
    dock.delete_machine_form_text(false, KeyModifiers::CONTROL);
    assert_eq!(dock.machine_form.as_ref().unwrap().fields[0], "Build ");
    dock.delete_machine_form_text(false, KeyModifiers::SUPER);
    assert_eq!(dock.machine_form.as_ref().unwrap().fields[0], "");
    dock.append_machine_form_text("one two three");
    dock.move_machine_form_edit_cursor_to_edge(false);
    dock.delete_machine_form_text(true, KeyModifiers::CONTROL);
    assert_eq!(dock.machine_form.as_ref().unwrap().fields[0], " two three");
    dock.delete_machine_form_text(true, KeyModifiers::SUPER);
    assert_eq!(dock.machine_form.as_ref().unwrap().fields[0], "");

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

#[cfg(unix)]
#[test]
fn shell_deadlines_health_probe_and_handshake_retry_budget_are_deterministic() {
    // Disabled machine has no runtime deadline.
    let mut profile = MachineProfile::new("box".into(), "box".into());
    profile.enabled = false;
    let f = ShellFixture::with_profiles(vec![profile]);
    assert!(f.shell.next_deadline().is_none());

    // Quiet online machine schedules one health probe at LINK_HEALTH_IDLE, then
    // sends HealthCheck, and fails over to Local if the probe times out.
    let mut f = ShellFixture::new();
    f.add_online_machine("box", None, None);
    f.shell.active = Endpoint::Remote {
        machine_id: "box".into(),
        session: "default".into(),
    };
    assert_eq!(f.shell.next_deadline(), Some(f.now + LINK_HEALTH_IDLE));
    f.advance(LINK_HEALTH_IDLE);
    f.tick().unwrap();
    assert!(matches!(
        f.take_remote("box", "default"),
        Some(ClientMessage::HealthCheck { .. })
    ));
    assert_eq!(f.shell.next_deadline(), Some(f.now + LINK_HEALTH_TIMEOUT));
    f.advance(LINK_HEALTH_TIMEOUT);
    f.tick().unwrap();
    assert_eq!(
        f.shell.candidate.as_ref().map(|c| &c.endpoint),
        Some(&Endpoint::Local)
    );
    assert_eq!(
        f.shell.dock.warning.as_deref(),
        Some("active machine connection timed out")
    );

    // Handshake timeouts exhaust 3-strike budget into Attention with no idle deadline.
    let mut f = ShellFixture::new();
    f.shell.machines.insert(
        "box".into(),
        machine_with_sessions("box", &["default"], MachineState::Disabled),
    );
    for attempt in 1..=3 {
        let old_gen = f.shell.machines["box"].runtime.generation;
        f.shell.machines.get_mut("box").unwrap().runtime.state = MachineState::Connecting {
            deadline: f.now + LINK_HANDSHAKE_TIMEOUT,
        };
        f.advance(LINK_HANDSHAKE_TIMEOUT);
        f.tick().unwrap();
        let runtime = &f.shell.machines["box"].runtime;
        assert_ne!(runtime.generation, old_gen);
        assert_eq!(runtime.handshake_failures, attempt);
        if attempt < 3 {
            assert!(matches!(runtime.state, MachineState::Reconnecting { .. }));
        } else {
            assert!(matches!(runtime.state, MachineState::Attention(_)));
            assert!(f.shell.next_deadline().is_none());
        }
    }
}

#[test]
fn handshake_eof_protocol_error_disabled_and_sibling_isolation() {
    let now = Instant::now();
    let mut runtime = new_session_runtime(true, 1, now);
    for attempt in 1..=3 {
        runtime.state = MachineState::Connecting {
            deadline: now + Duration::from_secs(10),
        };
        transition_disconnected_endpoint(
            "box",
            "default",
            &mut runtime,
            true,
            "SSH connection closed".into(),
            now,
        );
        assert_eq!(runtime.handshake_failures, attempt);
        if attempt < 3 {
            assert!(matches!(runtime.state, MachineState::Reconnecting { .. }));
        } else {
            assert!(matches!(runtime.state, MachineState::Attention(_)));
        }
    }

    let mut corrupt = new_session_runtime(true, 2, now);
    corrupt.state = MachineState::Online;
    transition_disconnected_endpoint(
        "box",
        "default",
        &mut corrupt,
        true,
        "remote session protocol failed".into(),
        now,
    );
    assert!(matches!(corrupt.state, MachineState::Attention(_)));

    let mut disabled = new_session_runtime(true, 3, now);
    disabled.state = MachineState::Online;
    transition_disconnected_endpoint(
        "box",
        "default",
        &mut disabled,
        false,
        "SSH connection closed".into(),
        now,
    );
    assert!(matches!(disabled.state, MachineState::Disabled));

    let mut sibling = new_session_runtime(true, 4, now);
    sibling.state = MachineState::Online;
    sibling.boot_id = Some(42);
    assert!(matches!(sibling.state, MachineState::Online));
    assert_eq!(sibling.boot_id, Some(42));
}

#[test]
fn workspace_reveal_tracks_keyboard_without_fighting_wheel_scroll() {
    let mut rows = vec![MachineDockRow::LocalHeading];
    rows.extend((0..10).map(|index| {
        MachineDockRow::LocalWorkspace(ShellWorkspace {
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
    let mut dock = FederatedDock::default();
    dock.reveal_workspace(&rows, &Endpoint::Local, 6, true);
    assert_eq!(dock.scroll, 8);
    dock.scroll = 2;
    dock.reveal_workspace(&rows, &Endpoint::Local, 6, true);
    assert_eq!(dock.scroll, 2);
    for row in &mut rows {
        if let MachineDockRow::LocalWorkspace(ws) = row {
            ws.selected = ws.index == 1;
        }
    }
    dock.reveal_workspace(&rows, &Endpoint::Local, 6, true);
    assert_eq!(dock.scroll, 2);
    dock.scroll = 8;
    dock.revealed_workspace = None;
    dock.reveal_workspace(&rows, &Endpoint::Local, 0, false);
    assert_eq!(dock.scroll, 2);
}

#[test]
fn one_machine_projects_workspaces_and_single_selected_session() {
    let mut machine =
        machine_with_sessions("box", &["default", "review", "t03"], MachineState::Online);
    machine.runtime.workspaces = (0..11)
        .map(|index| ShellWorkspace {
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
    assert!(rows[2..].iter().all(|row| matches!(
        row,
        MachineDockRow::RemoteWorkspace(Endpoint::Remote { session, .. }, _) if session == "default"
    )));
    assert!(machines["box"].endpoint("review").is_none());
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
    assert_eq!(dock_row_height(&MachineDockRow::LocalHeading, true), 1);
    assert_eq!(
        dock_row_height(&MachineDockRow::Machine("box".into()), true),
        2
    );

    let mut keyboard = FederatedDock::default();
    keyboard.navigation = Some(12);
    keyboard.navigation_reveal = true;
    keyboard.reveal_workspace(&rows, &Endpoint::Local, 3, false);
    assert_eq!(keyboard.scroll, 10);
    keyboard.scroll = 2;
    keyboard.reveal_workspace(&rows, &Endpoint::Local, 3, false);
    assert_eq!(keyboard.scroll, 2);
    keyboard.navigation = Some(0);
    keyboard.navigation_reveal = true;
    keyboard.reveal_workspace(&rows, &Endpoint::Local, 3, false);
    assert_eq!(keyboard.scroll, 0);
    assert_eq!(projected_dock_row_count(&machines, &Endpoint::Local, 0), 1);

    let mut dock = FederatedDock::default();
    dock.collapsed_machines.insert("box".into());
    assert_eq!(dock.visible_rows(&machines, &Endpoint::Local).len(), 2);
    assert!(!dock_layout(&Endpoint::Local, &HashMap::new(), 0).owns_workspaces);
    assert!(!dock_layout(&Endpoint::Local, &machines, 0).owns_session_chrome);
    assert!(
        dock_layout(
            &Endpoint::Remote {
                machine_id: "box".into(),
                session: "default".into(),
            },
            &machines,
            0,
        )
        .owns_session_chrome
    );
}

#[test]
fn endpoint_identity_file_links_session_switch_and_geometry_invariants() {
    let review = Endpoint::Remote {
        machine_id: "box".into(),
        session: "review".into(),
    };
    let default = Endpoint::Remote {
        machine_id: "box".into(),
        session: "default".into(),
    };
    assert!(same_selection(&review, &review));
    assert!(!same_selection(&review, &default));

    assert!(allow_host_file_links(&Endpoint::Local, true));
    assert!(!allow_host_file_links(&Endpoint::Local, false));
    assert!(!allow_host_file_links(&default, true));

    assert!(matches!(
        owner_local_session_switch(&Endpoint::Local, "review".into()),
        Some(ClientExit::SwitchSession(name)) if name == "review"
    ));
    assert!(owner_local_session_switch(&default, "remote-review".into()).is_none());

    let owner = shell_rect(None, false);
    let mut remote_rect = shell_rect(None, false);
    remote_rect.width = 40;
    remote_rect.height = 8;
    remote_rect.show_paths = true;
    assert_eq!(active_shell_rect(Some(remote_rect)), Some(remote_rect));
    assert_eq!(active_shell_rect(None), None);
    assert_eq!(
        candidate_shell_rect(&default, None, Some(owner), Some(owner)),
        Some(owner)
    );
    assert_eq!(
        candidate_shell_rect(&Endpoint::Local, None, Some(owner), Some(owner)),
        Some(owner)
    );
    for ep in [&default, &Endpoint::Local] {
        assert_eq!(
            candidate_shell_rect(ep, Some(None), Some(owner), Some(owner)),
            None
        );
    }
}

#[cfg(unix)]
#[test]
fn remote_server_shutdown_fails_over_to_local_without_exiting_client() {
    let mut f = ShellFixture::new();
    f.add_online_machine("box", None, None);
    f.shell.active = Endpoint::Remote {
        machine_id: "box".into(),
        session: "default".into(),
    };
    f.remote(
        "box",
        "default",
        ServerMessage::ServerShutdown {
            reason: "stopped".into(),
        },
    )
    .unwrap();
    assert!(f.exits().is_empty(), "remote stop must not end the client");
    assert_eq!(
        f.shell.candidate.as_ref().map(|c| &c.endpoint),
        Some(&Endpoint::Local)
    );
    assert_eq!(
        f.shell.dock.warning.as_deref(),
        Some("remote session stopped")
    );
    assert!(matches!(
        f.shell.machines["box"].runtime.state,
        MachineState::Attention(ref reason) if reason == "session stopped"
    ));

    // Local shutdown while Local is active exits the client.
    f.shell.active = Endpoint::Local;
    f.local(ServerMessage::ServerShutdown {
        reason: "stopped".into(),
    })
    .unwrap();
    assert!(matches!(f.exits().as_slice(), [ClientExit::ServerStopped]));
}

#[cfg(unix)]
#[test]
fn due_links_wait_for_initial_local_frame_and_enforce_concurrency_cap() {
    let profiles = ["a", "b", "c"]
        .into_iter()
        .map(|id| MachineProfile::new(id.into(), id.into()))
        .collect();
    let mut f = ShellFixture::with_profiles(profiles);
    // Before initial local frame paints, no SSH children are launched.
    f.tick().unwrap();
    let started_before = f
        .commands
        .iter()
        .filter(|c| matches!(c, ShellCommand::StartLink { .. }))
        .count();
    assert_eq!(started_before, 0);

    // First local frame unlocks launching up to 2 links concurrently.
    f.local(ServerMessage::Frame(super::test_support::empty_frame(
        80, 24,
    )))
    .unwrap();
    f.tick().unwrap();
    let started_after = f
        .commands
        .iter()
        .filter(|c| matches!(c, ShellCommand::StartLink { .. }))
        .count();
    assert_eq!(started_after, 2);
}
