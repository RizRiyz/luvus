use super::ServerMessage;
use super::{
    apply, broadcast, broadcast_effect, broadcast_machine_catalog_changed, dispatch_clipboard,
    ends_client_writer, frame_cadence_ready, frame_wait, handle_client, pty_rearm_interval,
    record_event_render_request, render_clients, shell_workspace_projection, ClientSender,
    ClientState, EventRenderSource, FrameSendError, RenderCause, RenderRequest, RenderScratch,
    FRAME_INTERVAL,
};
use crate::app::App;
use crate::event::{AppEvent, ClientInput};
use crate::ipc::protocol::{FrameDiff, SurfaceInterest};
use crate::terminal::appearance::PaneAppearance;
use crate::terminal::vt::{create_engine, VtEngineKind};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

/// A client built before `Hello` carried anything but these three fields must
/// still receive the version-mismatch `Welcome`. If the server cannot decode
/// the frame it hangs up instead, and the client reports an opaque IO error
/// rather than telling the user to run `luvus server restart`.
#[test]
fn legacy_hello_still_gets_the_version_mismatch_reply() {
    #[derive(serde::Serialize)]
    enum LegacyClientMessage {
        Hello { version: u32, cols: u16, rows: u16 },
    }

    let dir = std::env::temp_dir().join(format!("luvus-legacy-hello-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("s");
    let _ = std::fs::remove_file(&sock);
    let listener = crate::ipc::transport::bind(&sock).unwrap();

    let server = std::thread::spawn(move || {
        let conn = crate::ipc::transport::incoming(&listener).next().unwrap();
        let (tx, _rx) = mpsc::channel();
        handle_client(1, conn, tx, Arc::new(super::HandshakeProbes::default()));
    });

    let mut client = crate::ipc::transport::connect(&sock).unwrap();
    // An older release announces protocol 6 with the frozen three-field shape.
    crate::ipc::protocol::write_message(
        &mut client,
        &LegacyClientMessage::Hello {
            version: 6,
            cols: 80,
            rows: 24,
        },
    )
    .unwrap();

    let mut reader = std::io::BufReader::new(client);
    let reply = crate::ipc::protocol::read_message::<_, ServerMessage>(&mut reader)
        .expect("the server must answer instead of hanging up");
    match reply {
        ServerMessage::Welcome { version, error } => {
            assert_eq!(version, crate::ipc::protocol::PROTOCOL_VERSION);
            assert_eq!(error.as_deref(), Some("protocol version mismatch"));
        }
        _ => panic!("expected a Welcome carrying the mismatch error"),
    }

    server.join().unwrap();
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_dir(&dir);
}

fn host_report(bg: [u8; 3]) -> crate::terminal::theme_probe::TerminalColors {
    crate::terminal::theme_probe::TerminalColors {
        fg: [0xee, 0xee, 0xee],
        bg,
        palette: [[0; 3]; 16],
        palette_mask: 1,
    }
}

fn connect_display(
    id: u64,
    colors: Option<crate::terminal::theme_probe::TerminalColors>,
    colors_known: bool,
    interest: SurfaceInterest,
) -> AppEvent {
    let (messages, _rx) = mpsc::channel();
    AppEvent::ClientConnected {
        id,
        messages,
        frame_pending: Arc::new(AtomicBool::new(false)),
        cols: 80,
        rows: 24,
        terminal_colors: colors,
        colors_known,
        interest,
    }
}

#[test]
fn suspended_handshake_keeps_the_current_display_palette() {
    let _env = crate::persist::test_env("theme-owner-background");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.downsample = false;
    app.apply_theme("terminal");
    let dark = host_report([0x11, 0x11, 0x11]);
    let mut clients = HashMap::new();
    let mut foreground = None;
    let mut size = (80, 24);
    let mut activity = 1;
    assert!(apply(
        connect_display(1, Some(dark.clone()), true, SurfaceInterest::Active),
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    ));
    let light = host_report([0xf8, 0xf8, 0xf8]);
    assert!(apply(
        connect_display(2, Some(light.clone()), true, SurfaceInterest::Suspended),
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    ));
    assert_eq!(foreground, Some(1));
    assert_eq!(clients[&2].interest, SurfaceInterest::Suspended);
    assert_eq!(clients[&2].terminal_colors.as_ref(), Some(&light));
    assert_eq!(app.host_terminal_colors.as_ref(), Some(&dark));
    assert_eq!(app.theme, crate::ui::theme::Theme::terminal_native());
    for color in [
        app.theme.crust,
        app.theme.mantle,
        app.theme.base,
        app.theme.surface0,
        app.theme.surface1,
        app.theme.overlay0,
        app.theme.overlay1,
        app.theme.subtext0,
        app.theme.subtext1,
        app.theme.text,
        app.theme.accent,
        app.theme.sel_bg,
        app.theme.border,
        app.theme.border_focus,
        app.theme.green,
        app.theme.mint,
        app.theme.amber,
        app.theme.coral,
    ] {
        assert!(
            !matches!(color, ratatui::style::Color::Rgb(_, _, _)),
            "terminal UI must stay on Reset or ANSI, not {color:?}"
        );
    }
}

#[test]
fn explicit_empty_foreground_restores_terminal_fallback() {
    let _env = crate::persist::test_env("theme-owner-clear");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.downsample = false;
    app.apply_theme("terminal");
    let dark = host_report([0x11, 0x11, 0x11]);
    let mut clients = HashMap::new();
    let mut foreground = None;
    let mut size = (80, 24);
    let mut activity = 1;
    assert!(apply(
        connect_display(1, Some(dark), true, SurfaceInterest::Active),
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    ));
    assert!(apply(
        connect_display(2, None, true, SurfaceInterest::Active),
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    ));
    assert_eq!(foreground, Some(2));
    assert!(app.host_terminal_colors.is_none());
    assert_eq!(app.config.theme, "terminal");
    assert_eq!(app.theme, crate::ui::theme::Theme::terminal_native());
}

#[test]
fn pending_probe_does_not_clear_and_a_later_report_applies() {
    let _env = crate::persist::test_env("theme-owner-pending");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.downsample = false;
    app.apply_theme("terminal");
    let dark = host_report([0x11, 0x11, 0x11]);
    let mut clients = HashMap::new();
    let mut foreground = None;
    let mut size = (80, 24);
    let mut activity = 1;
    assert!(apply(
        connect_display(1, Some(dark.clone()), true, SurfaceInterest::Active),
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    ));
    assert!(apply(
        connect_display(2, None, false, SurfaceInterest::Active),
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    ));
    assert_eq!(foreground, Some(2));
    assert_eq!(
        app.host_terminal_colors.as_ref(),
        Some(&dark),
        "a probe that has not arrived must not clear the previous display"
    );
    let light = host_report([0xf8, 0xf8, 0xf8]);
    assert!(apply(
        AppEvent::ClientTerminalColors {
            id: 2,
            colors: Some(light.clone()),
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    ));
    assert_eq!(app.host_terminal_colors.as_ref(), Some(&light));
}

#[test]
fn activating_a_suspended_client_replays_its_cached_colors() {
    let _env = crate::persist::test_env("theme-owner-replay");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.downsample = false;
    app.apply_theme("terminal");
    let dark = host_report([0x11, 0x11, 0x11]);
    let light = host_report([0xf8, 0xf8, 0xf8]);
    let mut clients = HashMap::new();
    let mut foreground = None;
    let mut size = (80, 24);
    let mut activity = 1;
    assert!(apply(
        connect_display(1, Some(dark), true, SurfaceInterest::Active),
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    ));
    assert!(apply(
        connect_display(2, Some(light.clone()), true, SurfaceInterest::Suspended),
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    ));
    assert!(apply(
        AppEvent::ClientSurfaceInterest {
            id: 2,
            interest: SurfaceInterest::Active,
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    ));
    assert_eq!(foreground, Some(2));
    assert_eq!(app.host_terminal_colors.as_ref(), Some(&light));
}

fn display_client(
    cols: u16,
    rows: u16,
    activity: u64,
) -> (ClientState, mpsc::Receiver<ServerMessage>) {
    let (messages, rx) = mpsc::channel();
    (
        ClientState::new(
            ClientSender {
                messages,
                frame_pending: Arc::new(AtomicBool::new(false)),
            },
            cols,
            rows,
            0,
            0,
            super::ReportedDisplay {
                terminal_colors: None,
                colors_known: false,
                interest: SurfaceInterest::Active,
            },
            activity,
        ),
        rx,
    )
}

#[test]
fn turning_graphics_on_asks_attached_clients_once() {
    let handshake = super::HandshakeProbes::new(false, false);
    let (first, first_rx) = display_client(80, 24, 1);
    let (second, second_rx) = display_client(80, 24, 2);
    let clients: super::Clients = HashMap::from([(1, first), (2, second)]);
    let probes = |rx: &mpsc::Receiver<ServerMessage>| {
        rx.try_iter()
            .filter(|message| matches!(message, ServerMessage::ProbeHostGraphics))
            .count()
    };

    // Off: nobody is asked, and new attaches are told not to ask.
    super::sync_graphics_probe(&handshake, false, &clients);
    assert_eq!((probes(&first_rx), probes(&second_rx)), (0, 0));
    assert!(!handshake.kitty_graphics.load(Ordering::Relaxed));

    // Turning it on asks every attached client once, not every tick.
    super::sync_graphics_probe(&handshake, true, &clients);
    super::sync_graphics_probe(&handshake, true, &clients);
    assert_eq!((probes(&first_rx), probes(&second_rx)), (1, 1));
    assert!(handshake.kitty_graphics.load(Ordering::Relaxed));

    // Off and on again asks again; each client answers from its cache.
    super::sync_graphics_probe(&handshake, false, &clients);
    super::sync_graphics_probe(&handshake, true, &clients);
    assert_eq!((probes(&first_rx), probes(&second_rx)), (1, 1));
}

#[test]
fn images_without_a_workspace_render_for_a_client_that_cannot_show_them() {
    let _env = crate::persist::test_env("images-no-workspace");
    let (tx, _app_rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.config.kitty_graphics = true;
    app.workspaces.clear();
    app.active_ws = 0;
    let (mut client, _rx) = display_client(80, 24, 1);
    client.graphics_supported = false;
    assert!(
        super::render_client(&mut app, &mut client, true, false, false, &HashMap::new()).enqueued
    );
}

#[test]
fn a_pending_image_that_is_gone_does_not_redraw_forever() {
    let _env = crate::persist::test_env("images-pending-gone");
    let (tx, _app_rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.config.kitty_graphics = true;
    let (mut client, _rx) = display_client(80, 24, 1);
    client.graphics_supported = true;
    super::render_client(&mut app, &mut client, true, false, false, &HashMap::new());
    client.sender.frame_pending.store(false, Ordering::Release);
    client.graphics_pending = true;
    client.graphics_partial = true;
    for _ in 0..2 {
        super::render_client(&mut app, &mut client, true, false, false, &HashMap::new());
        client.sender.frame_pending.store(false, Ordering::Release);
    }
    assert!(!client.graphics_pending && !client.graphics_partial);
}

#[test]
fn toast_occludes_dock_rows_without_claiming_dock_input() {
    let _env = crate::persist::test_env("toast-shell-dock");
    let (tx, _app_rx) = mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    let (mut client, _rx) = display_client(100, 30, 1);
    client.machine_capable = true;
    client.shell_dock_layout.owns_workspaces = true;
    let mut layout = app.sidebars.to_config();
    layout.left.docks = vec!["workspaces".into()];
    client.shell_sidebars = Some(crate::ipc::protocol::ShellSidebars {
        revision: 1,
        layout,
        workspace_paths: false,
    });
    app.show_toast("x".repeat(84));

    assert!(
        super::render_client(&mut app, &mut client, true, false, false, &HashMap::new()).enqueued
    );
    let dock = client.last_shell_dock.unwrap();
    let toast = dock.overlay.expect("toast still covers cells");
    assert!(toast.x < dock.x + dock.width && toast.y < dock.y + dock.height);
    assert!(!dock.workspace_modal, "a toast must not steal dock input");

    client.sender.frame_pending.store(false, Ordering::Release);
    app.help_open = true;
    assert!(
        super::render_client(&mut app, &mut client, true, false, false, &HashMap::new()).enqueued
    );
    assert!(
        client.last_shell_dock.unwrap().workspace_modal,
        "the underlying modal still owns input"
    );
}

#[test]
fn closing_dimmed_settings_sends_a_sampleable_dock_frame() {
    use ratatui::style::Color;

    let _env = crate::persist::test_env("settings-dock-palette");
    let (tx, _app_rx) = mpsc::channel();
    let mut app = App::new(160, 46, tx).unwrap();
    let (mut client, rx) = display_client(160, 46, 1);
    client.machine_capable = true;
    client.shell_dock_layout.owns_workspaces = true;
    let render = |app: &mut App, client: &mut ClientState, force_all: bool| {
        client.sender.frame_pending.store(false, Ordering::Release);
        assert!(
            super::render_client(app, client, true, force_all, false, &HashMap::new()).enqueued
        );
        rx.try_iter().last().unwrap()
    };
    let sample = |frame: crate::ipc::protocol::FrameData,
                  dock: crate::ipc::protocol::ShellDockRect| {
        let cell =
            &frame.cells[usize::from(dock.y) * usize::from(frame.width) + usize::from(dock.x)];
        crate::ipc::protocol::unpack(cell.bg)
    };
    let ServerMessage::Frame(initial) = render(&mut app, &mut client, false) else {
        panic!("expected initial full frame");
    };
    let old = sample(initial, client.last_shell_dock.unwrap());
    app.open_settings();
    let new = Color::Rgb(12, 34, 56);
    app.theme.base = new;
    assert_ne!(old, new);
    client.force_full = true; // e.g. a full frame requested while Settings is open
    let ServerMessage::Frame(dimmed) = render(&mut app, &mut client, true) else {
        panic!("expected full frame while Settings is open");
    };
    let dock = client.last_shell_dock.unwrap();
    assert!(dock.overlay_dims_background);
    assert_ne!(sample(dimmed, dock), new);

    app.close_settings();
    assert!(app.force_redraw);
    let forced = std::mem::take(&mut app.force_redraw);
    let ServerMessage::Frame(restored) = render(&mut app, &mut client, forced) else {
        panic!("a diff cannot refresh the cached dock background");
    };
    assert!(forced, "closing Settings must request a full repaint");
    let dock = client.last_shell_dock.unwrap();
    assert!(!dock.overlay_dims_background);
    assert_eq!(sample(restored, dock), new);
    app.show_toast("Copied");
    assert!(matches!(
        render(&mut app, &mut client, false),
        ServerMessage::FrameDiff(_)
    ));
}

#[test]
fn clipboard_success_toast_requires_foreground_receipt() {
    let _env = crate::persist::test_env("clipboard-receipt");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let (front, front_rx) = display_client(80, 24, 1);
    let (other, other_rx) = display_client(80, 24, 2);
    let mut clients = HashMap::from([(7, front), (8, other)]);
    let mut next_activity = 3;
    dispatch_clipboard(&mut clients, Some(7), &mut next_activity, "text".into());
    let ServerMessage::ClipboardTracked { text, receipt } = front_rx.recv().unwrap() else {
        panic!("foreground copy must carry a receipt");
    };
    assert_eq!(text, "text");
    assert!(matches!(
        other_rx.recv().unwrap(),
        ServerMessage::Clipboard(_)
    ));
    assert!(app.toast.is_none());

    let mut foreground = Some(7);
    let mut interactive_size = (80, 24);
    assert!(!apply(
        AppEvent::ClientClipboardSucceeded { id: 8, receipt },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        &mut next_activity,
    ));
    assert!(!apply(
        AppEvent::ClientClipboardSucceeded {
            id: 7,
            receipt: receipt.wrapping_add(1),
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        &mut next_activity,
    ));
    assert!(app.toast.is_none());
    assert!(apply(
        AppEvent::ClientClipboardSucceeded { id: 7, receipt },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        &mut next_activity,
    ));
    assert_eq!(
        app.toast.as_ref().map(|(text, _)| text.as_str()),
        Some("Copied to Clipboard")
    );
}

#[test]
fn foreground_handoff_discards_commander_draft() {
    let _env = crate::persist::test_env("commander-handoff");
    let (tx, _) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let (first, _first_rx) = display_client(80, 24, 1);
    let (second, _second_rx) = display_client(80, 24, 2);
    let mut clients = HashMap::from([(1, first), (2, second)]);
    let mut foreground = Some(1);
    let mut size = (80, 24);
    let mut activity = 3;
    app.open_commander();
    app.commander.as_mut().unwrap().draft = "private".into();

    apply(
        AppEvent::ClientInput {
            id: 2,
            input: ClientInput::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    );
    assert_eq!(foreground, Some(2));
    assert!(app.commander.is_none());
}

#[test]
fn commander_copy_reaches_only_the_input_client() {
    let _env = crate::persist::test_env("commander-private-copy");
    let (tx, _) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let (first, first_rx) = display_client(80, 24, 1);
    let (second, second_rx) = display_client(80, 24, 2);
    let mut clients = HashMap::from([(1, first), (2, second)]);
    let mut foreground = Some(1);
    let mut size = (80, 24);
    let mut activity = 3;
    app.open_commander();
    let commander = app.commander.as_mut().unwrap();
    commander.draft = "private command".into();
    commander.cursor = commander.draft.len();
    for character in ['a', 'c'] {
        apply(
            AppEvent::ClientInput {
                id: 1,
                input: ClientInput::Key(KeyEvent::new(
                    KeyCode::Char(character),
                    KeyModifiers::SUPER,
                )),
            },
            &mut app,
            &mut clients,
            &mut foreground,
            &mut size,
            &mut activity,
        );
    }
    assert!(matches!(
        first_rx.try_recv(),
        Ok(ServerMessage::Clipboard(text)) if text == "private command"
    ));
    assert!(second_rx.try_recv().is_err());
}

#[test]
fn machine_catalog_changes_reach_only_machine_aware_clients() {
    let (mut machine_client, machine_rx) = display_client(80, 24, 2);
    machine_client.machine_capable = true;
    let (plain_client, plain_rx) = display_client(80, 24, 1);
    let mut clients = HashMap::from([(1, plain_client), (2, machine_client)]);

    broadcast_machine_catalog_changed(&mut clients, 7);

    assert!(matches!(
        machine_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
        ServerMessage::MachineCatalogChanged { revision: 7 }
    ));
    assert!(plain_rx.try_recv().is_err());
    assert_eq!(clients.len(), 2);
}

#[test]
fn clients_removed_by_any_path_release_their_held_pane_keys() {
    use ratatui::crossterm::event::KeyEventKind;

    let _env = crate::persist::test_env("broadcast-held-key-cleanup");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(80, 24, app_tx).expect("app starts");
    let pane = app.layout().focus;
    let (input_tx, input_rx) = mpsc::channel();
    let target = app.panes.get_mut(&pane).expect("focused pane");
    target.replace_input_sender_for_test(input_tx);
    target.engine.lock().expect("engine").advance(b"\x1b[=2u");

    app.handle_client_event(
        7,
        AppEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Up,
            KeyModifiers::NONE,
            KeyEventKind::Press,
        )),
    );
    let crate::terminal::pty::InputAction::Bytes(press) = input_rx.recv().unwrap() else {
        panic!("Press must reach the pane");
    };
    assert_eq!(press, b"\x1b[A");

    // A failed broadcast removes the client without an explicit detach.
    let (client, receiver) = display_client(80, 24, 1);
    drop(receiver);
    let mut clients = HashMap::from([(7, client)]);
    broadcast(&mut clients, ServerMessage::Notify("done".into()));
    assert!(clients.is_empty());
    app.release_absent_client_key_presses(|id| clients.contains_key(&id));

    let crate::terminal::pty::InputAction::Bytes(release) = input_rx.recv().unwrap() else {
        panic!("client removal must release its held key");
    };
    assert_eq!(release, b"\x1b[1;1:3A");
    app.release_absent_client_key_presses(|id| clients.contains_key(&id));
    assert!(input_rx.try_recv().is_err(), "the release is sent once");
}

fn received_frame_size(rx: &mpsc::Receiver<ServerMessage>) -> (u16, u16) {
    match rx.recv_timeout(Duration::from_secs(1)).unwrap() {
        ServerMessage::Frame(frame) => (frame.width, frame.height),
        ServerMessage::FrameDiff(frame) => (frame.width, frame.height),
        _ => panic!("expected rendered frame"),
    }
}

#[test]
fn graphics_and_backpressure_debt_schedule_a_cadenced_idle_wake() {
    let (client, _rx) = display_client(80, 24, 1);
    let mut clients = HashMap::from([(7, client)]);
    for behind in [false, true] {
        let client = clients.get_mut(&7).unwrap();
        client.graphics_pending = !behind;
        client.behind = behind;
        let mut request = super::RenderRequest::default();
        super::schedule_client_frame_debt(&clients, &mut request);
        assert!(request.needs_render());
        assert!(super::frame_wait(Duration::ZERO) >= super::FRAME_INTERVAL);
        assert!(!super::frame_cadence_ready(Duration::ZERO));
        // Clearing a render must not let the next loop entry sleep forever.
        request.clear();
        super::schedule_client_frame_debt(&clients, &mut request);
        assert!(request.needs_render());
        clients.get_mut(&7).unwrap().interest = SurfaceInterest::Suspended;
        request.clear();
        super::schedule_client_frame_debt(&clients, &mut request);
        assert!(!request.needs_render());
        clients.get_mut(&7).unwrap().interest = SurfaceInterest::Active;
    }
}

#[test]
fn unsupported_graphics_client_keeps_notes_without_resending_the_screen() {
    let _env = crate::persist::test_env("unsupported-graphics-damage");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.server_mode = true;
    app.config.kitty_graphics = true;
    app.refresh_host_draw();
    let (mut client, rx) = display_client(80, 24, 1);
    client.graphics_supported = false;
    client.cell_width_px = 10;
    client.cell_height_px = 10;
    let mut clients = HashMap::from([(1, client)]);
    let mut foreground = Some(1);
    let mut size = (80, 24);
    let mut scratch = RenderScratch::default();
    assert!(render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        false,
        false,
        &mut scratch,
    ));
    assert!(matches!(rx.recv().unwrap(), ServerMessage::Frame(_)));
    let pane = app.layout().focus;
    app.panes
        .get(&pane)
        .unwrap()
        .engine
        .lock()
        .unwrap()
        .advance(b"\x1b_Ga=T,f=32,s=1,v=1,i=7,c=12,r=1,C=1,q=2;AAAAAA==\x1b\\");
    let note = &app.catalog.image_unsupported[..12];
    let mut render = |app: &mut App, clients: &mut HashMap<u64, ClientState>| {
        clients
            .get_mut(&1)
            .unwrap()
            .sender
            .frame_pending
            .store(false, Ordering::Release);
        scratch.damage.clear();
        assert!(render_clients(
            app,
            clients,
            &mut foreground,
            &mut size,
            false,
            true,
            &mut scratch,
        ));
        match rx.recv().unwrap() {
            ServerMessage::FrameDiff(diff) => diff,
            _ => panic!("an image note must not resend the screen"),
        }
    };
    let shown = render(&mut app, &mut clients);
    assert!(
        shown
            .runs
            .iter()
            .any(|run| run.symbols.concat().contains(note)),
        "the note arrives as changed cells"
    );
    app.panes
        .get(&pane)
        .unwrap()
        .engine
        .lock()
        .unwrap()
        .advance(b"\x1b[5;1Hmore");
    render(&mut app, &mut clients);
    let buf = &clients[&1].render_buf;
    assert!(
        (0..buf.area.height).any(|y| (0..buf.area.width)
            .map(|x| buf[(x, y)].symbol())
            .collect::<String>()
            .contains(note)),
        "later output keeps the note"
    );
}

#[test]
fn partial_image_upload_survives_a_full_frame_queue() {
    let _env = crate::persist::test_env("graphics-backpressure-continue");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.server_mode = true;
    app.config.kitty_graphics = true;
    app.refresh_host_draw();
    let pane = app.layout().focus;
    let (mut client, rx) = display_client(80, 24, 1);
    client.graphics_supported = true;
    client.cell_width_px = 10;
    client.cell_height_px = 10;
    client.graphics.set_budget_for_test(1);
    let mut clients = HashMap::from([(1, client)]);
    let mut foreground = Some(1);
    let mut size = (80, 24);
    let mut scratch = super::RenderScratch::default();
    assert!(super::render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        false,
        false,
        &mut scratch,
    ));
    let _ = rx.recv().unwrap();
    let engine = app.panes.get(&pane).unwrap().engine.clone();
    for id in [8, 9] {
        let command = format!("\x1b_Ga=T,f=24,s=1,v=1,i={id},c=1,r=1,C=1,q=2;AAAA\x1b\\");
        engine.lock().unwrap().advance(command.as_bytes());
    }
    clients
        .get_mut(&1)
        .unwrap()
        .sender
        .frame_pending
        .store(false, Ordering::Release);
    assert!(super::render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        false,
        false,
        &mut scratch,
    ));
    let first = match rx.recv().unwrap() {
        ServerMessage::Frame(frame) => frame.graphics,
        ServerMessage::FrameDiff(diff) => diff.graphics,
        _ => panic!("expected a frame"),
    };
    let first = String::from_utf8_lossy(&first);
    assert_eq!(first.matches("a=t").count(), 1, "{first}");
    assert!(clients[&1].graphics_partial);
    assert_eq!(clients[&1].graphics.uploaded_count(), 1);

    clients
        .get_mut(&1)
        .unwrap()
        .sender
        .frame_pending
        .store(true, Ordering::Release);
    let outcome = super::render_client(
        &mut app,
        clients.get_mut(&1).unwrap(),
        true,
        false,
        false,
        &HashMap::new(),
    );
    assert!(!outcome.enqueued);
    assert!(
        !clients[&1].behind,
        "a queued continuation must not clear the host"
    );
    assert!(clients[&1].graphics_partial);
    assert_eq!(clients[&1].graphics.uploaded_count(), 1);

    clients
        .get_mut(&1)
        .unwrap()
        .sender
        .frame_pending
        .store(false, Ordering::Release);
    let outcome = super::render_client(
        &mut app,
        clients.get_mut(&1).unwrap(),
        true,
        false,
        false,
        &HashMap::new(),
    );
    assert!(outcome.enqueued);
    let second = match rx.recv().unwrap() {
        ServerMessage::FrameDiff(diff) => diff.graphics,
        ServerMessage::Frame(frame) => {
            panic!(
                "backpressure restarted a full replay: {}",
                String::from_utf8_lossy(&frame.graphics)
            )
        }
        _ => panic!("expected a diff"),
    };
    let second = String::from_utf8_lossy(&second);
    assert!(
        second.contains("a=t") && second.contains("i=10001"),
        "{second}"
    );
    assert_eq!(clients[&1].graphics.uploaded_count(), 2);
    assert!(!clients[&1].graphics_partial);
}

#[test]
fn kitty_renderer_occlusion_is_local_restores_and_survives_replay() {
    use crate::ui;
    use ratatui::layout::Rect;
    let _env = crate::persist::test_env("kitty-renderer-occlusion");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(180, 50, tx).unwrap();
    app.server_mode = true;
    app.config.kitty_graphics = true;
    app.refresh_host_draw();
    app.dispatch("pane.split", &serde_json::json!({"direction":"right"}))
        .unwrap();
    let pane = app.layout().focus;
    let mut clients = HashMap::new();
    let mut receivers = Vec::new();
    for (id, cols, rows) in [(1, 180, 50), (2, 90, 30)] {
        let (mut client, rx) = display_client(cols, rows, id);
        client.graphics_supported = true;
        client.cell_width_px = 10;
        client.cell_height_px = 10;
        clients.insert(id, client);
        receivers.push(rx);
    }
    let mut foreground = Some(1);
    let mut size = (180, 50);
    let mut scratch = RenderScratch::default();
    let render = |app: &mut App,
                  clients: &mut HashMap<u64, ClientState>,
                  foreground: &mut Option<u64>,
                  size: &mut (u16, u16),
                  scratch: &mut RenderScratch| {
        for c in clients.values() {
            c.sender.frame_pending.store(false, Ordering::Release);
        }
        render_clients(app, clients, foreground, size, false, false, scratch);
    };
    render(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut scratch,
    );
    for rx in &receivers {
        rx.recv().unwrap();
    }
    for p in app.panes.values() {
        let payload = "AAAA".repeat(10000);
        let command =
            format!("\x1b[H\x1b_Ga=T,f=24,s=100,v=100,i=8,c=70,r=40,C=1,q=2;{payload}\x1b\\");
        p.engine.lock().unwrap().advance(command.as_bytes());
    }
    render(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut scratch,
    );
    for rx in &receivers {
        rx.recv().unwrap();
    }
    let baseline = clients[&1].graphics.placement_rects();
    let area = clients[&1]
        .retained_pane_content
        .iter()
        .find(|(id, _)| *id == pane)
        .unwrap()
        .1;
    app.open_pane_menu(pane, area.x + 12, area.y + 8);
    app.pane_menu.as_mut().unwrap().move_open = true;
    render(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut scratch,
    );
    for rx in &receivers {
        rx.recv().unwrap();
    }
    let active_hit_geometry = app.active_frame.pane_content_rects.clone();
    assert!(
        !app.active_frame.pane_menu_tab_rects.is_empty(),
        "real submenu was drawn"
    );
    let cover: Vec<_> = app
        .active_frame
        .pane_menu_items
        .iter()
        .map(|(_, r)| *r)
        .chain(app.active_frame.pane_menu_tab_rects.iter().map(|(_, r)| *r))
        .filter(|r| !r.is_empty())
        .collect();
    assert!(clients[&1].graphics.placement_rects().len() > baseline.len());
    for (_, rect) in clients[&1].graphics.placement_rects() {
        assert!(
            cover.iter().all(|r| !r.intersects(rect)),
            "image overlaps real menu row"
        );
    }
    // Passive renderer must use its own freshly drawn geometry and preserve
    // interactive targets and runtime cells, even when the menu clamps left.
    for client in clients.values() {
        for (_, rect) in client.graphics.placement_rects() {
            assert!(
                !client.graphics_occlusion.touches(rect),
                "fragment covers an actual opaque surface"
            );
        }
    }
    let untouched: Vec<_> = clients[&1]
        .graphics
        .placement_rects()
        .into_iter()
        .filter(|(id, _)| *id != pane.0)
        .collect();
    let expected_untouched: Vec<_> = baseline
        .iter()
        .copied()
        .filter(|(id, _)| *id != pane.0)
        .collect();
    assert_eq!(untouched, expected_untouched);
    let runtime = app.runtime_cells.get();
    let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 90, 30));
    let mut target = ui::RenderTarget::new(&mut buf, Rect::new(0, 0, 90, 30));
    let projection = ui::render_projection(&mut target, &app);
    assert_eq!(app.active_frame.pane_content_rects, active_hit_geometry);
    assert_eq!(app.runtime_cells.get(), runtime);
    assert_eq!(projection.pane_content, clients[&2].retained_pane_content);
    let local_occlusion = target.graphics_occlusion();
    for (_, rect) in clients[&2].graphics.placement_rects() {
        assert!(
            !local_occlusion.touches(rect),
            "passive fragments use passive geometry"
        );
    }
    // Stage without committing simulates the one-frame gate rejecting it.
    let before = clients[&2].graphics.clone();
    let replay = super::stage_kitty_frame(&app, &clients[&2], true);
    let retry = super::stage_kitty_frame(&app, &clients[&2], true);
    assert_eq!(replay.bytes, retry.bytes);
    assert_eq!(
        before.placement_rects(),
        clients[&2].graphics.placement_rects()
    );
    // Exercise the actual one-frame send gate: geometry may render, but
    // a rejected enqueue cannot commit the fragment cache.
    let before_gate = clients[&1].graphics.placement_rects();
    app.pane_menu.as_mut().unwrap().anchor = (area.x + 5, area.y + 5);
    clients[&1]
        .sender
        .frame_pending
        .store(true, Ordering::Release);
    let outcome = super::render_client(
        &mut app,
        clients.get_mut(&1).unwrap(),
        true,
        false,
        false,
        &HashMap::new(),
    );
    assert!(!outcome.enqueued);
    assert_eq!(clients[&1].graphics.placement_rects(), before_gate);
    clients[&1]
        .sender
        .frame_pending
        .store(false, Ordering::Release);
    let outcome = super::render_client(
        &mut app,
        clients.get_mut(&1).unwrap(),
        true,
        false,
        false,
        &HashMap::new(),
    );
    assert!(outcome.enqueued);
    receivers[0].recv().unwrap();
    for (_, rect) in clients[&1].graphics.placement_rects() {
        assert!(!clients[&1].graphics_occlusion.touches(rect));
    }
    // Moving and then closing the menu retires pieces, not retained pixels.
    app.pane_menu.as_mut().unwrap().anchor = (area.x + 3, area.y + 3);
    render(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut scratch,
    );
    for rx in &receivers {
        rx.recv().unwrap();
    }
    app.pane_menu = None;
    // A direct render refreshes only presentation geometry before staging.
    let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 180, 50));
    let mut target = ui::RenderTarget::new(&mut buf, Rect::new(0, 0, 180, 50));
    ui::render_into(&mut target, &mut app);
    let client = clients.get_mut(&1).unwrap();
    client.graphics_occlusion = target.graphics_occlusion();
    let restored = super::stage_kitty_frame(&app, client, false);
    assert!(!String::from_utf8_lossy(&restored.bytes).contains("a=t,"));
    let mut rects = restored.cache.placement_rects();
    rects.sort_by_key(|(id, r)| (*id, r.x, r.y));
    let mut expected = baseline;
    expected.sort_by_key(|(id, r)| (*id, r.x, r.y));
    assert_eq!(rects, expected);
    // Full-screen dimmed overlays remain fail-closed.
    app.help_open = true;
    render(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut scratch,
    );
    for rx in &receivers {
        rx.recv().unwrap();
    }
    assert!(clients
        .values()
        .all(|c| c.graphics.placement_rects().is_empty()));
    app.help_open = false;
    app.open_settings();
    render(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut scratch,
    );
    for rx in &receivers {
        rx.recv().unwrap();
    }
    assert!(clients
        .values()
        .all(|c| c.graphics.placement_rects().is_empty()));
    app.settings = None;
    app.toast = Some(("Copied".into(), std::time::Instant::now()));
    render(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut scratch,
    );
    for rx in &receivers {
        rx.recv().unwrap();
    }
    assert!(!clients[&1].graphics.placement_rects().is_empty());
    for c in clients.values() {
        assert!(c
            .graphics
            .placement_rects()
            .iter()
            .all(|(_, rect)| !c.graphics_occlusion.touches(*rect)));
    }
}

/// Supporting evidence only, not a timing-sensitive CI assertion. Same
/// debug binary, viewport, source pixels, warmup, and iteration count.
#[test]
#[ignore = "bounded 1/15-pane render scaling measurement"]
fn kitty_occlusion_render_scale() {
    use std::time::Instant;
    let _env = crate::persist::test_env("kitty-occlusion-scale");
    for count in [1, 15] {
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(240, 80, tx).unwrap();
        app.server_mode = true;
        app.config.kitty_graphics = true;
        app.refresh_host_draw();
        for _ in 1..count {
            app.dispatch("pane.split", &serde_json::json!({})).unwrap();
        }
        let pane = app.layout().focus;
        fn balanced(ids: &[crate::ids::PaneId], depth: usize) -> crate::layout::LayoutTree {
            if ids.len() == 1 {
                return crate::layout::LayoutTree::Leaf(ids[0].0);
            }
            let mid = ids.len() / 2;
            crate::layout::LayoutTree::Split {
                axis: (depth % 2) as u8,
                ratio: mid as f32 / ids.len() as f32,
                a: Box::new(balanced(&ids[..mid], depth + 1)),
                b: Box::new(balanced(&ids[mid..], depth + 1)),
            }
        }
        let ids = app.layout().leaves();
        let ws = &mut app.workspaces[app.active_ws];
        ws.tabs[ws.active_tab]
            .layout
            .apply_tree(&balanced(&ids, 0), pane)
            .unwrap();
        let (mut client, rx) = display_client(240, 80, 1);
        client.graphics_supported = true;
        client.cell_width_px = 10;
        client.cell_height_px = 10;
        // Warm layout first; replace noisy shell engines with synthetic
        // populated engines of the exact rendered dimensions.
        super::render_client(&mut app, &mut client, true, false, false, &HashMap::new());
        while rx.try_recv().is_ok() {}
        for (id, rect) in &client.retained_pane_content {
            let (tx, _rx) = mpsc::channel();
            let engine = create_engine(
                VtEngineKind::Alacritty,
                rect.width,
                rect.height,
                tx,
                64 * 1024,
                PaneAppearance::default(),
            );
            let command = format!(
                "\x1b[H\x1b_Ga=T,f=24,s=100,v=100,i=8,c={},r={},C=1,q=2;{}\x1b\\",
                rect.width,
                rect.height,
                "AAAA".repeat(10000)
            );
            engine.lock().unwrap().advance(command.as_bytes());
            app.panes.get_mut(id).unwrap().engine = engine;
        }
        assert_eq!(client.retained_pane_content.len(), count);
        let anchor = client
            .retained_pane_content
            .iter()
            .find(|(id, _)| *id == pane)
            .unwrap()
            .1;
        for overlay in [false, true] {
            if overlay {
                app.open_pane_menu(pane, anchor.x + 4, anchor.y + 3);
            }
            for _ in 0..10 {
                client.sender.frame_pending.store(false, Ordering::Release);
                super::render_client(&mut app, &mut client, true, false, false, &HashMap::new());
                while rx.try_recv().is_ok() {}
            }
            let start = Instant::now();
            for _ in 0..100 {
                client.sender.frame_pending.store(false, Ordering::Release);
                super::render_client(&mut app, &mut client, true, false, false, &HashMap::new());
                while rx.try_recv().is_ok() {}
            }
            let render_us = start.elapsed().as_micros() / 100;
            let start = Instant::now();
            for _ in 0..100 {
                std::hint::black_box(super::stage_kitty_frame(&app, &client, false));
            }
            eprintln!("kitty-scale panes={count} menu={overlay} full-render-us={render_us} stage-us={} fragments={}", start.elapsed().as_micros()/100, client.graphics.placement_rects().len());
        }
    }
}

#[test]
fn kitty_graphics_stay_hidden_until_the_setting_is_enabled() {
    let _env = crate::persist::test_env("kitty-graphics-setting");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(!app.config.kitty_graphics);
    app.server_mode = true;
    let pane = app.layout().focus;
    let (client, rx) = display_client(80, 24, 1);
    let mut clients = HashMap::from([(1, client)]);
    let mut foreground = Some(1);
    let mut size = (80, 24);
    let mut activity = 2;
    let mut scratch = super::RenderScratch::default();
    apply(
        AppEvent::ClientHostGraphics {
            id: 1,
            supported: true,
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    );
    apply(
        AppEvent::ClientCellPixels {
            id: 1,
            cell_width_px: 10,
            cell_height_px: 10,
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    );
    assert!(!app.host_draw.load(Ordering::Acquire));
    assert!(super::render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        false,
        false,
        &mut scratch,
    ));
    let _ = rx.recv().unwrap();
    let engine = app.panes.get(&pane).unwrap().engine.clone();
    let image = b"\x1b_Ga=T,f=24,s=1,v=1,i=8,c=1,r=1,C=1,q=2;AAAA\x1b\\";
    engine.lock().unwrap().advance(image);
    assert!(!engine.lock().unwrap().has_kitty_graphics());
    clients
        .get_mut(&1)
        .unwrap()
        .sender
        .frame_pending
        .store(false, Ordering::Release);
    let _ = super::render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        false,
        false,
        &mut scratch,
    );
    if let Ok(message) = rx.try_recv() {
        let hidden = match message {
            ServerMessage::Frame(frame) => frame.graphics,
            ServerMessage::FrameDiff(diff) => diff.graphics,
            _ => Vec::new(),
        };
        assert!(
            !String::from_utf8_lossy(&hidden).contains("a=t"),
            "disabled graphics must not upload"
        );
    }
    assert!(!super::stage_kitty_frame(&app, &clients[&1], false)
        .bytes
        .windows(3)
        .any(|window| window == b"a=t"));

    app.config.kitty_graphics = true;
    app.refresh_host_draw();
    assert!(app.host_draw.load(Ordering::Acquire));
    engine.lock().unwrap().advance(image);
    assert!(engine.lock().unwrap().has_kitty_graphics());
    clients
        .get_mut(&1)
        .unwrap()
        .sender
        .frame_pending
        .store(false, Ordering::Release);
    clients.get_mut(&1).unwrap().force_full = true;
    assert!(super::render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        false,
        false,
        &mut scratch,
    ));
    let shown = match rx.recv().unwrap() {
        ServerMessage::Frame(frame) => frame.graphics,
        _ => panic!("expected a full frame"),
    };
    assert_eq!(
        clients[&1].last_frame.as_ref().unwrap().graphics.capacity(),
        0,
        "full-frame text baseline must not retain upload allocation"
    );
    assert!(
        String::from_utf8_lossy(&shown).contains("a=t"),
        "enabling the setting uploads the retained image"
    );
}

#[test]
fn kitty_missing_geometry_fails_closed_even_after_host_agrees() {
    let _env = crate::persist::test_env("kitty-no-geometry");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.config.kitty_graphics = true;
    app.refresh_host_draw();
    let (client, _frames) = display_client(80, 24, 1);
    let mut clients = HashMap::from([(7, client)]);
    let mut foreground = Some(7);
    let mut size = (80, 24);
    let mut activity = 2;
    apply(
        AppEvent::ClientHostGraphics {
            id: 7,
            supported: true,
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    );
    assert!(!app.host_draw.load(Ordering::Acquire));
    let query = b"\x1b_Ga=q,i=9;AAAA\x1b\\";
    let (reply_tx, replies) = mpsc::channel();
    let mut engine =
        crate::terminal::vt::alacritty::AlacrittyEngine::new(20, 5, reply_tx, 64 * 1024);
    use crate::terminal::vt::VtEngine;
    engine.advance(query);
    let crate::terminal::pty::InputAction::Bytes(bytes) = replies.try_recv().unwrap() else {
        panic!("query reply")
    };
    assert!(String::from_utf8_lossy(&bytes).contains("ENOTSUPPORTED"));
    assert!(super::stage_kitty_frame(&app, &clients[&7], true)
        .bytes
        .is_empty());
    // A passive display's usable geometry must not enable this foreground.
    let (mut passive, _rx) = display_client(80, 24, 0);
    passive.graphics_supported = true;
    passive.cell_width_px = 5;
    passive.cell_height_px = 5;
    clients.insert(8, passive);
    assert!(!app.host_draw.load(Ordering::Acquire));
    apply(
        AppEvent::ClientCellPixels {
            id: 7,
            cell_width_px: 10,
            cell_height_px: 20,
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    );
    assert!(app.host_draw.load(Ordering::Acquire));
    engine.advance(query);
    let crate::terminal::pty::InputAction::Bytes(bytes) = replies.try_recv().unwrap() else {
        panic!("query reply")
    };
    assert!(String::from_utf8_lossy(&bytes).contains("OK"));
}

#[test]
fn prepared_frame_echoes_latest_ticket_without_taking_input_ownership() {
    let _env = crate::persist::test_env("prepared-frame-ticket");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(80, 24, app_tx).unwrap();
    let (client, rx) = display_client(80, 24, 1);
    let mut clients = HashMap::from([(7, client)]);
    let mut foreground = Some(7);
    let mut interactive_size = (80, 24);
    let mut activity = 2;
    for ticket in [10, 11] {
        assert!(apply(
            AppEvent::ClientPrepareSurface {
                id: 7,
                ticket,
                cols: 60,
                rows: 20
            },
            &mut app,
            &mut clients,
            &mut foreground,
            &mut interactive_size,
            &mut activity,
        ));
    }
    assert_eq!(foreground, None);
    assert_eq!(clients[&7].interest, SurfaceInterest::Prepared);
    assert!(apply(
        AppEvent::ClientInput {
            id: 7,
            input: ClientInput::Resize {
                cols: 60,
                rows: 20,
                cell_width_px: 9,
                cell_height_px: 18
            },
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        &mut activity,
    ));
    assert_eq!(
        (clients[&7].cell_width_px, clients[&7].cell_height_px),
        (9, 18)
    );
    assert_eq!(foreground, None, "candidate geometry cannot claim input");
    let mut scratch = RenderScratch::default();
    // The modal replay ticket must survive a full one-pending-frame gate.
    clients[&7]
        .sender
        .frame_pending
        .store(true, Ordering::Release);
    render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        false,
        false,
        &mut scratch,
    );
    assert_eq!(clients[&7].prepare_ticket, Some(11));
    assert!(rx.try_recv().is_err());
    clients[&7]
        .sender
        .frame_pending
        .store(false, Ordering::Release);
    assert!(render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        false,
        false,
        &mut scratch
    ));
    match rx.recv_timeout(Duration::from_secs(1)).unwrap() {
        ServerMessage::PreparedFrame { ticket, frame } => {
            assert_eq!(ticket, 11);
            assert_eq!((frame.width, frame.height), (60, 20));
        }
        _ => panic!("expected ticketed candidate frame"),
    }
    assert!(clients[&7].prepare_ticket.is_none());
    assert_eq!(foreground, None);
}

/// A machine-aware client switching back to this surface keeps the previous
/// surface's dock rect until a ShellDock says otherwise, so re-preparing
/// must resend ours even when it has not changed (else a fold layout that
/// differs between machines leaves a gap or an overlap in WORKSPACES).
#[test]
fn reprepared_machine_client_gets_its_dock_rect_again() {
    let _env = crate::persist::test_env("reprepared-shell-dock");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(80, 24, app_tx).unwrap();
    let (mut client, rx) = display_client(80, 24, 1);
    client.machine_capable = true;
    client.shell_dock_layout.owns_workspaces = true;
    let mut clients = HashMap::from([(7, client)]);
    let mut foreground = Some(7);
    let mut interactive_size = (80, 24);
    let mut next_activity = 2;
    let mut scratch = RenderScratch::default();
    let mut render = |app: &mut App, clients: &mut HashMap<_, ClientState>, foreground: &mut _| {
        if let Some(client) = clients.get(&7) {
            client.sender.frame_pending.store(false, Ordering::Release);
        }
        render_clients(
            app,
            clients,
            foreground,
            &mut interactive_size,
            true,
            false,
            &mut scratch,
        )
    };

    let sent_dock = |rx: &mpsc::Receiver<ServerMessage>| {
        rx.try_iter()
            .any(|message| matches!(message, ServerMessage::ShellDock(Some(_))))
    };
    assert!(render(&mut app, &mut clients, &mut foreground));
    assert!(sent_dock(&rx), "the first frame carries the rect");

    for interest in [SurfaceInterest::Suspended, SurfaceInterest::Prepared] {
        assert!(apply(
            AppEvent::ClientSurfaceInterest { id: 7, interest },
            &mut app,
            &mut clients,
            &mut foreground,
            &mut (80, 24),
            &mut next_activity,
        ));
    }
    assert!(render(&mut app, &mut clients, &mut foreground));
    assert!(sent_dock(&rx), "the unchanged rect is sent again");
}

#[test]
fn suspended_surface_releases_frames_and_receives_no_render_or_effect() {
    let _env = crate::persist::test_env("suspended-surface");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(80, 24, app_tx).unwrap();
    let (client, rx) = display_client(80, 24, 1);
    let mut clients = HashMap::from([(7, client)]);
    let mut foreground = Some(7);
    let mut interactive_size = (80, 24);
    let mut next_activity = 2;
    let mut scratch = RenderScratch::default();

    assert!(render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        true,
        false,
        &mut scratch,
    ));
    assert!(matches!(rx.recv().unwrap(), ServerMessage::Frame(_)));
    clients[&7]
        .sender
        .frame_pending
        .store(false, Ordering::Release);

    assert!(apply(
        AppEvent::ClientSurfaceInterest {
            id: 7,
            interest: SurfaceInterest::Suspended,
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        &mut next_activity,
    ));
    assert_eq!(foreground, None);
    assert!(clients[&7].last_frame.is_none());
    assert_eq!(
        clients[&7].render_buf.area,
        ratatui::layout::Rect::new(0, 0, 1, 1)
    );
    assert!(!render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        true,
        false,
        &mut scratch,
    ));
    broadcast_effect(&mut clients, ServerMessage::Notify("hidden".into()));
    assert!(rx.try_recv().is_err());

    assert!(apply(
        AppEvent::ClientSurfaceInterest {
            id: 7,
            interest: SurfaceInterest::Prepared,
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        &mut next_activity,
    ));
    assert!(render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        true,
        false,
        &mut scratch,
    ));
    assert!(matches!(rx.recv().unwrap(), ServerMessage::Frame(_)));
}

#[test]
fn client_sidebars_follow_native_files_input_without_changing_server_settings() {
    use super::render_client;
    use crate::ipc::protocol;
    let _env = crate::persist::test_env("machine-both-docks");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(120, 30, tx).unwrap();
    let saved = app.sidebars.to_config();
    let saved_config = app.config.sidebars();
    let (mut client, _client_rx) = display_client(120, 30, 1);
    client.machine_capable = true;
    client.shell_dock_layout.owns_workspaces = true;
    let mut layout = saved.clone();
    layout.left.width = 34;
    layout.right.width = 30;
    layout.files_side = Some(crate::app::Side::Right);
    client.shell_sidebars = Some(protocol::ShellSidebars {
        revision: 5,
        layout,
        workspace_paths: true,
    });
    let mut clients = HashMap::from([(7, client)]);
    let mut foreground = Some(7);
    let mut size = (120, 30);
    let mut activity = 2;
    app.mode = crate::app::Mode::Prefix;
    apply(
        AppEvent::ClientInput {
            id: 7,
            input: ClientInput::Key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE)),
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    );
    let updated = clients[&7].shell_sidebars.as_ref().unwrap().clone();
    assert_eq!(updated.revision, 6);
    assert!(updated.layout.right.visible);
    assert!(updated
        .layout
        .right
        .docks
        .iter()
        .any(|dock| dock == "files"));
    assert_eq!(updated.layout.left.width, 34);
    assert_eq!(updated.layout.right.width, 30);
    assert!(updated.workspace_paths);
    assert_eq!(app.sidebars.to_config(), saved);
    assert_eq!(app.config.sidebars(), saved_config);

    // A second endpoint starts with different server defaults but receives
    // the client's exact layout before rendering its own file content.
    let (mut remote, _remote_rx) = display_client(120, 30, 1);
    remote.machine_capable = true;
    remote.shell_dock_layout.owns_workspaces = true;
    remote.shell_sidebars = Some(updated);
    render_client(&mut app, &mut remote, true, true, false, &HashMap::new());
    assert_eq!(remote.last_shell_dock.unwrap().width, 34);
    assert!(
        remote
            .last_shell_sidebars
            .as_ref()
            .unwrap()
            .layout
            .right
            .visible
    );
    assert_eq!(app.sidebars.to_config(), saved);
    assert_eq!(app.config.sidebars(), saved_config);

    // An old broadcast cannot roll back newer native input from this client.
    assert!(!apply(
        AppEvent::ClientShellSidebars {
            id: 7,
            state: protocol::ShellSidebars {
                revision: 5,
                layout: saved.clone(),
                workspace_paths: false,
            }
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    ));
    assert_eq!(clients[&7].shell_sidebars.as_ref().unwrap().revision, 6);
}

#[test]
fn client_sidebar_state_keeps_the_existing_frame_diff_baseline() {
    use crate::ipc::protocol;

    let _env = crate::persist::test_env("machine-sidebar-frame-diff");
    let (tx, _app_rx) = mpsc::channel();
    let mut app = App::new(120, 30, tx).unwrap();
    let (mut client, rx) = display_client(120, 30, 1);
    client.machine_capable = true;
    client.shell_dock_layout.owns_workspaces = true;
    let mut clients = HashMap::from([(7, client)]);
    let mut foreground = Some(7);
    let mut size = (120, 30);
    let mut activity = 2;
    let mut scratch = RenderScratch::default();

    assert!(render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        true,
        false,
        &mut scratch,
    ));
    while !matches!(rx.recv().unwrap(), ServerMessage::Frame(_)) {}
    clients[&7]
        .sender
        .frame_pending
        .store(false, Ordering::Release);

    let mut layout = clients[&7].shell_sidebars.as_ref().unwrap().layout.clone();
    layout.left.width = 36;
    assert!(apply(
        AppEvent::ClientShellSidebars {
            id: 7,
            state: protocol::ShellSidebars {
                revision: 1,
                layout,
                workspace_paths: true,
            },
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    ));
    assert!(!clients[&7].force_full);
    assert!(render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        false,
        false,
        &mut scratch,
    ));
    let mut rendered = None;
    for _ in 0..4 {
        match rx.recv_timeout(Duration::from_secs(1)).unwrap() {
            ServerMessage::Frame(_) => panic!("sidebar update sent an avoidable full frame"),
            ServerMessage::FrameDiff(diff) => {
                rendered = Some(diff);
                break;
            }
            _ => {}
        }
    }
    assert!(rendered.is_some(), "sidebar update produced a frame diff");
}

#[test]
fn machine_workspace_path_toggle_is_client_owned_across_endpoints() {
    use crate::ipc::protocol;

    let _env = crate::persist::test_env("machine-workspace-path-owner");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(120, 30, tx).unwrap();
    let persistent_workspace_paths = app.config.layout.workspace_paths;
    let (mut client, _client_rx) = display_client(120, 30, 1);
    client.machine_capable = true;
    client.shell_dock_layout.owns_workspaces = true;
    client.shell_sidebars = Some(protocol::ShellSidebars {
        revision: 5,
        layout: app.sidebars.to_config(),
        workspace_paths: true,
    });
    let mut clients = HashMap::from([(7, client)]);
    let mut foreground = Some(7);
    let mut size = (120, 30);
    let mut activity = 2;

    app.open_ws_menu(0, 10, 5);
    app.ws_menu.as_mut().unwrap().selected = Some(3);
    assert!(apply(
        AppEvent::ClientInput {
            id: 7,
            input: ClientInput::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    ));

    let state = clients[&7].shell_sidebars.as_ref().unwrap();
    assert_eq!(state.revision, 6);
    assert!(!state.workspace_paths);
    assert_eq!(
        app.config.layout.workspace_paths, persistent_workspace_paths,
        "the endpoint server config must not absorb client shell state"
    );
}

#[test]
fn workspace_width_override_is_per_client_and_never_persisted() {
    use super::render_client;
    use crate::ipc::protocol::ShellDockLayout;
    let _env = crate::persist::test_env("machine-width-owner");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(120, 30, tx).unwrap();
    let saved = (app.sidebars.left.width, app.sidebars.right.width);
    let (mut first, _first_rx) = display_client(120, 30, 1);
    let (mut second, _second_rx) = display_client(120, 30, 2);
    first.machine_capable = true;
    second.machine_capable = true;
    first.shell_dock_layout = ShellDockLayout {
        owns_workspaces: true,
        workspace_width: Some(34),
        ..ShellDockLayout::default()
    };
    second.shell_dock_layout = ShellDockLayout {
        owns_workspaces: true,
        workspace_width: Some(42),
        ..ShellDockLayout::default()
    };
    render_client(&mut app, &mut first, true, true, false, &HashMap::new());
    assert_eq!(first.last_shell_dock.unwrap().width, 34);
    assert_eq!(first.last_shell_dock.unwrap().resize.unwrap().column, 33);
    assert_eq!((app.sidebars.left.width, app.sidebars.right.width), saved);
    for width in [44, 26] {
        let state = first.shell_sidebars.as_mut().unwrap();
        state.layout.left.width = width;
        first.sidebar_cache = Some(crate::app::Sidebars::from_config(&state.layout));
        first.retained_ready = false;
        render_client(&mut app, &mut first, false, true, false, &HashMap::new());
        let dock = first.last_shell_dock.unwrap();
        assert_eq!(dock.width, width);
        let resize = dock.resize.expect("resized left dock retains its seam");
        assert!(resize.left);
        assert_eq!(resize.column, width - 1);
    }
    render_client(&mut app, &mut second, false, true, false, &HashMap::new());
    assert_eq!(second.last_shell_dock.unwrap().width, 42);
    assert_eq!(first.last_shell_dock.unwrap().width, 26);
    assert_eq!((app.sidebars.left.width, app.sidebars.right.width), saved);
}

#[test]
fn machine_endpoint_rows_follow_workspace_paths_without_resizing_the_pty() {
    let _env = crate::persist::test_env("machine-dock-slot");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(100, 30, app_tx).unwrap();
    let pane = app.layout().focus;
    let (client, rx) = display_client(100, 30, 1);
    let mut clients = HashMap::from([(7, client)]);
    let mut foreground = Some(7);
    let mut interactive_size = (100, 30);
    let mut next_activity = 2;
    let mut scratch = RenderScratch::default();

    assert!(render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        true,
        false,
        &mut scratch,
    ));
    assert!(matches!(rx.recv().unwrap(), ServerMessage::Frame(_)));
    clients[&7]
        .sender
        .frame_pending
        .store(false, Ordering::Release);
    let pty_size = app.panes[&pane].size();

    assert!(apply(
        AppEvent::ClientShellDockLayout {
            id: 7,
            layout: crate::ipc::protocol::ShellDockLayout {
                workspace_width: None,
                owns_workspaces: true,
                owns_session_chrome: false,
                rows: 4,
                leading: false,
                indent_workspaces: false,
            },
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        &mut next_activity,
    ));
    assert!(render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        true,
        false,
        &mut scratch,
    ));
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(1)).unwrap(),
        ServerMessage::ShellSidebars(_)
    ));
    let workspaces = match rx.recv_timeout(Duration::from_secs(1)).unwrap() {
        ServerMessage::ShellWorkspaces(workspaces) => workspaces,
        _ => panic!("machine-aware clients receive the local workspace projection first"),
    };
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0].index, 0);
    assert!(workspaces[0].active);
    let slot = match rx.recv_timeout(Duration::from_secs(1)).unwrap() {
        ServerMessage::ShellDock(Some(slot)) => slot,
        _ => panic!("machine-aware clients receive dock geometry before their frame"),
    };
    // The desktop status row and sidebar chrome are outside the two
    // equally weighted dock slots.
    let body_rows = interactive_size.1 - 1 - crate::ui::SIDEBAR_CHROME_ROWS;
    assert_eq!(slot.y, crate::ui::SIDEBAR_CHROME_ROWS);
    assert_eq!(slot.height, body_rows / 2);
    assert!(slot.show_paths);
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(1)).unwrap(),
        ServerMessage::Frame(_)
    ));
    assert_eq!(app.panes[&pane].size(), pty_size);
}

#[test]
fn machine_workspace_projection_keeps_the_stored_root() {
    let _env = crate::persist::test_env("machine-static-workspace-root");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    let pane = app.layout().focus;
    let root = std::path::PathBuf::from("stable-workspace-root");
    let live = std::path::PathBuf::from("live-pane-cwd");
    app.workspaces[0].cwd = root.clone();
    app.panes.get_mut(&pane).unwrap().cwd = live.clone();

    let projection = shell_workspace_projection(&app);
    assert_eq!(projection.len(), 1);
    assert_eq!(projection[0].cwd, crate::ui::short_path(&root, u16::MAX));
    assert_eq!(app.workspace_terminal_cwd(0), Some(live.as_path()));
}

#[test]
fn empty_machine_catalog_still_enables_first_time_workspace_picker_tab() {
    let _env = crate::persist::test_env("machine-empty-catalog-capability");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(80, 24, app_tx).unwrap();
    let (client, _rx) = display_client(80, 24, 1);
    let mut clients = HashMap::from([(7, client)]);
    let mut foreground = Some(7);
    let mut interactive_size = (80, 24);
    let mut next_activity = 2;

    assert!(apply(
        AppEvent::ClientShellDockLayout {
            id: 7,
            layout: crate::ipc::protocol::ShellDockLayout::default(),
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        &mut next_activity,
    ));
    assert!(clients[&7].machine_capable);
    assert_eq!(clients[&7].shell_dock_layout.rows, 0);
}

#[test]
fn machine_client_can_focus_local_workspace_while_surface_is_suspended() {
    let _env = crate::persist::test_env("machine-local-workspace-focus");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(80, 24, app_tx).unwrap();
    let (client, _rx) = display_client(80, 24, 1);
    let mut clients = HashMap::from([(7, client)]);
    let mut foreground = Some(7);
    let mut interactive_size = (80, 24);
    let mut next_activity = 2;

    assert!(apply(
        AppEvent::ClientShellDockLayout {
            id: 7,
            layout: crate::ipc::protocol::ShellDockLayout::default(),
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        &mut next_activity,
    ));
    assert!(apply(
        AppEvent::ClientSurfaceInterest {
            id: 7,
            interest: SurfaceInterest::Suspended,
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        &mut next_activity,
    ));
    app.sidebar_focus = Some(crate::app::SidebarListFocus::Workspaces);
    assert!(apply(
        AppEvent::ClientShellWorkspaceFocus {
            id: 7,
            workspace_id: app.workspaces[0].id.clone()
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        &mut next_activity,
    ));
    assert_eq!(app.active_ws, 0);
    assert_eq!(app.sidebar_focus, None);
    assert_eq!(
        foreground, None,
        "focus does not prematurely activate the surface"
    );
    assert!(apply(
        AppEvent::ClientOpenWorkspacePicker { id: 7 },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        &mut next_activity,
    ));
    assert!(app.picker.is_some());
    assert!(!apply(
        AppEvent::ClientShellWorkspaceFocus {
            id: 7,
            workspace_id: "missing-workspace".into()
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        &mut next_activity,
    ));
}

#[test]
fn machine_client_cannot_focus_a_workspace_without_tabs() {
    let _env = crate::persist::test_env("machine-empty-workspace-focus");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(80, 24, app_tx).unwrap();
    let workspace_id = crate::ids::public_id("workspace");
    app.workspaces.push(crate::app::Workspace {
        id: workspace_id.clone(),
        name: "empty".into(),
        cwd: std::env::temp_dir(),
        branch: None,
        git_ahead_behind: None,
        pinned: false,
        worktree: None,
        tabs: vec![],
        active_tab: 0,
    });
    let (mut client, _rx) = display_client(80, 24, 1);
    client.machine_capable = true;
    let mut clients = HashMap::from([(7, client)]);
    let mut foreground = Some(7);
    let mut size = (80, 24);
    let mut activity = 2;

    assert!(!apply(
        AppEvent::ClientShellWorkspaceFocus {
            id: 7,
            workspace_id
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity,
    ));
    assert_eq!(app.active_ws, 0, "the empty workspace is not selected");
    let _ = app.layout();
}

#[test]
fn machine_workspace_menu_uses_native_identity_and_requires_active_surface() {
    let _env = crate::persist::test_env("machine-workspace-menu");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(80, 24, app_tx).unwrap();
    let workspace_id = app.workspaces[0].id.clone();
    let (mut client, _rx) = display_client(80, 24, 1);
    client.machine_capable = true;
    client.interest = SurfaceInterest::Suspended;
    let mut clients = HashMap::from([(7, client)]);
    let mut foreground = Some(7);
    let mut size = (80, 24);
    let mut activity = 2;
    let menu = |workspace_id| AppEvent::ClientShellWorkspaceMenu {
        id: 7,
        workspace_id,
        col: 10,
        row: 5,
    };
    assert!(!apply(
        menu(workspace_id.clone()),
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity
    ));
    assert!(app.ws_menu.is_none());
    clients.get_mut(&7).unwrap().interest = SurfaceInterest::Active;
    assert!(!apply(
        menu("stale-workspace".into()),
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity
    ));
    assert!(app.ws_menu.is_none());
    assert!(apply(
        menu(workspace_id.clone()),
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        &mut activity
    ));
    assert_eq!(app.ws_menu.as_ref().unwrap().workspace_id, workspace_id);
    assert_eq!(app.ws_menu_target_index(), Some(0));
    assert_eq!(app.active_ws, 0);
}

#[test]
fn hidden_agent_titles_present_once_including_coalesced_output() {
    let _env = crate::persist::test_env("hidden-agent-title");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    let hidden = app.layout().focus;
    app.status.get_mut(&hidden).unwrap().agent = "claude".into();
    let (tx, _rx) = mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        100,
        30,
        tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    app.panes.get_mut(&hidden).unwrap().engine = engine.clone();
    app.dispatch("tab.new", &serde_json::json!({})).unwrap();
    assert!(!app.pane_is_visible(hidden));
    app.config.layout.agent_title = true;

    engine.lock().unwrap().advance(b"\x1b]2;reviewing\x07");
    let source = super::apply_pty_data(&mut app, hidden);
    let mut request = RenderRequest::default();
    record_event_render_request(source, true, &mut request);
    assert!(request.needs_render());
    assert!(matches!(
        source,
        EventRenderSource::Cause(RenderCause::Metadata)
    ));
    engine
        .lock()
        .unwrap()
        .advance(b"ordinary output\x1b]2;reviewing\x07");
    assert!(matches!(
        super::apply_pty_data(&mut app, hidden),
        EventRenderSource::HiddenPty
    ));

    // Output may arrive while the reader's notification is already set.
    engine.lock().unwrap().advance(b"\x1b]2;finished\x07");
    app.panes[&hidden].mark_data_pending_for_test();
    assert!(app.rearm_pty_notify_by_visibility().2);
    app.panes[&hidden].mark_data_pending_for_test();
    assert!(!app.rearm_pty_notify_by_visibility().2);
}

#[test]
fn hidden_pane_applies_pending_osc7501_before_osc2_title_publication() {
    let _env = crate::persist::test_env("hidden-agent-osc7501-order");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    let hidden = app.layout().focus;
    app.status.get_mut(&hidden).unwrap().agent = "antigravity".into();
    let engine = app.panes[&hidden].engine.clone();
    app.dispatch("tab.new", &serde_json::json!({})).unwrap();
    assert!(!app.pane_is_visible(hidden));
    app.config.layout.agent_title = true;
    let floor = crate::ipc::api::current_sequence(&app.events);

    // Both an OSC 2 title and an OSC 7501 title ("Authoritative" -> QXV0aG9yaXRhdGl2ZQ==)
    // arrive in one PtyData wake on a hidden pane.
    engine.lock().unwrap().advance(
        b"\x1b]2;stale-osc2\x07\x1b]7501;state=working:app=agy:title=QXV0aG9yaXRhdGl2ZQ==\x07",
    );
    let source = super::apply_pty_data(&mut app, hidden);
    assert!(matches!(
        source,
        EventRenderSource::Cause(RenderCause::Metadata)
    ));
    // The queued status wake must not publish the same title again.
    assert!(!app.handle_event(AppEvent::ProgramStatusChanged(hidden)));
    let events: Vec<_> = crate::ipc::api::replayed_events_after(&app.events, floor)
        .into_iter()
        .filter(|event| event["event"] == "agent.title_changed")
        .collect();
    assert_eq!(events.len(), 1, "stale OSC 2 title must not be published");
    assert_eq!(events[0]["data"]["title"], "Authoritative");

    // Same ordering guarantee at the coalesced re-arm boundary
    // ("Authoritative-2" -> QXV0aG9yaXRhdGl2ZS0y).
    let floor = crate::ipc::api::current_sequence(&app.events);
    engine.lock().unwrap().advance(
        b"\x1b]2;stale-osc2-2\x07\x1b]7501;state=working:app=agy:title=QXV0aG9yaXRhdGl2ZS0y\x07",
    );
    app.panes[&hidden].mark_data_pending_for_test();
    assert!(app.rearm_pty_notify_by_visibility().2);
    let events: Vec<_> = crate::ipc::api::replayed_events_after(&app.events, floor)
        .into_iter()
        .filter(|event| event["event"] == "agent.title_changed")
        .collect();
    assert_eq!(
        events.len(),
        1,
        "coalesced re-arm must not publish stale OSC 2 before syncing OSC 7501"
    );
    assert_eq!(events[0]["data"]["title"], "Authoritative-2");
}

#[test]
fn program_status_wake_redraws_a_hidden_osc2_title_change() {
    let _env = crate::persist::test_env("hidden-agent-status-title-render");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    let hidden = app.layout().focus;
    app.status.get_mut(&hidden).unwrap().agent = "antigravity".into();
    // An integration lease skips detection's terminal-title read, so this
    // wake cannot rely on a later detection pass to repaint the sidebar.
    app.status.get_mut(&hidden).unwrap().agent_report = Some(crate::app::AgentReport {
        source: "test".into(),
        agent: "antigravity".into(),
        state: crate::ui::theme::State::Idle,
        message: None,
        sequence: 1,
        expires_at: std::time::Instant::now() + std::time::Duration::from_secs(60),
    });
    let engine = app.panes[&hidden].engine.clone();
    app.dispatch("tab.new", &serde_json::json!({})).unwrap();
    assert!(!app.pane_is_visible(hidden));
    app.config.layout.agent_title = true;

    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]2;Alpha\x07\x1b]7501;state=idle:app=agy\x07");
    assert!(app.handle_event(AppEvent::ProgramStatusChanged(hidden)));

    let floor = crate::ipc::api::current_sequence(&app.events);
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]2;Beta\x07\x1b]7501;state=idle:app=agy\x07");
    let source = super::event_render_source(&AppEvent::ProgramStatusChanged(hidden));
    let changed = app.handle_event(AppEvent::ProgramStatusChanged(hidden));
    let mut request = RenderRequest::default();
    record_event_render_request(source, changed, &mut request);
    assert!(
        request.needs_render(),
        "hidden OSC 2 title must request a frame"
    );
    let events: Vec<_> = crate::ipc::api::replayed_events_after(&app.events, floor)
        .into_iter()
        .filter(|event| event["event"] == "agent.title_changed")
        .collect();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["data"]["title"], "Beta");
    // The generation was consumed above, so the following hidden output
    // no longer carries a title-render signal of its own.
    assert!(matches!(
        super::apply_pty_data(&mut app, hidden),
        EventRenderSource::HiddenPty
    ));

    engine
        .lock()
        .unwrap()
        .advance("\x1b]2;\u{2736} Beta\x07\x1b]7501;state=idle:app=agy\x07".as_bytes());
    assert!(
        !app.handle_event(AppEvent::ProgramStatusChanged(hidden)),
        "a spinner frame that keeps the displayed title must not redraw"
    );
}

#[test]
fn passive_retained_frames_match_full_projection_at_each_client_size() {
    use ratatui::{buffer::Buffer, layout::Rect};
    let _env = crate::persist::test_env("passive-retained-frames");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    app.server_mode = true;
    let pane = app.layout().focus;
    let (tx, _rx) = mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        100,
        30,
        tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    app.panes.get_mut(&pane).unwrap().engine = engine.clone();
    let mut clients = HashMap::new();
    let mut receivers = Vec::new();
    for (id, cols, rows) in [(1, 100, 30), (2, 100, 30), (3, 60, 20)] {
        let (client, rx) = display_client(cols, rows, id);
        clients.insert(id, client);
        receivers.push(rx);
    }
    let mut foreground = Some(1);
    let mut size = (100, 30);
    let mut scratch = RenderScratch::default();
    render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut size,
        false,
        false,
        &mut scratch,
    );
    for rx in &receivers {
        rx.recv_timeout(Duration::from_secs(1)).unwrap();
    }
    let geometry = app.active_frame.pane_content_rects.clone();
    let pty_size = app.panes[&pane].size();

    for bytes in [
        "界e\u{301} text",
        "\rshort\x1b[K",
        "\x1b]2;new title\x07!",
        "\rnext",
    ] {
        for client in clients.values() {
            client.sender.frame_pending.store(false, Ordering::Release);
        }
        engine.lock().unwrap().advance(bytes.as_bytes());
        let partial_before = super::PARTIAL_TERMINAL_PROJECTIONS.load(Ordering::Relaxed);
        render_clients(
            &mut app,
            &mut clients,
            &mut foreground,
            &mut size,
            false,
            true,
            &mut scratch,
        );
        for rx in &receivers {
            rx.recv_timeout(Duration::from_secs(1)).unwrap();
        }
        if !bytes.contains("\x1b]2;") {
            assert!(
                super::PARTIAL_TERMINAL_PROJECTIONS.load(Ordering::Relaxed) >= partial_before + 3,
                "all three clients must patch their own retained geometry"
            );
        }
        for client in clients.values() {
            let area = Rect::new(0, 0, client.size.0, client.size.1);
            let mut expected = Buffer::empty(area);
            let mut target = crate::ui::RenderTarget::new(&mut expected, area);
            crate::ui::render_projection(&mut target, &app);
            let cursor = (target.cursor(), target.cursor_visible());
            assert_eq!(client.render_buf, expected, "client size {:?}", client.size);
            let frame = client.last_frame.as_ref().unwrap();
            assert_eq!((frame.cursor, frame.cursor_visible), cursor);
            assert!(client.retained_ready);
        }
        assert_eq!(app.active_frame.pane_content_rects, geometry);
        assert_eq!(app.panes[&pane].size(), pty_size);
        assert_eq!(app.layout().focus, pane);
    }
}

#[test]
fn visible_pty_only_frame_uses_retained_rows_after_full_baseline() {
    let _env = crate::persist::test_env("server-retained-terminal-rows");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(100, 30, app_tx).expect("app starts");
    app.server_mode = true;
    app.config.layout.agent_title = true;
    let focus = app.layout().focus;
    let (response_tx, _response_rx) = mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        100,
        30,
        response_tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    app.panes.get_mut(&focus).expect("focused pane").engine = engine.clone();

    let (client, rx) = display_client(100, 30, 1);
    let mut clients = HashMap::from([(1, client)]);
    let mut foreground = Some(1);
    let mut interactive_size = (100, 30);
    let mut scratch = RenderScratch::default();
    assert!(render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        false,
        false,
        &mut scratch,
    ));
    assert!(matches!(rx.recv().unwrap(), ServerMessage::Frame(_)));
    clients[&1]
        .sender
        .frame_pending
        .store(false, Ordering::Release);

    engine
        .lock()
        .expect("engine lock")
        .advance(b"one changed row");
    let before = super::PARTIAL_TERMINAL_PROJECTIONS.load(Ordering::Relaxed);
    assert!(render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        false,
        true,
        &mut scratch,
    ));
    assert!(matches!(rx.recv().unwrap(), ServerMessage::FrameDiff(_)));
    assert!(
        super::PARTIAL_TERMINAL_PROJECTIONS.load(Ordering::Relaxed) > before,
        "PTY-only render patched the retained client buffer"
    );
    assert!(!clients[&1].behind);

    // A slow client may reject the next partial frame. Its retained buffer
    // is then deliberately abandoned and the next accepted render is a
    // complete resynchronization, so acknowledging shared VT damage cannot
    // leave that client permanently behind.
    engine.lock().expect("engine lock").advance(b" more");
    assert!(!render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        false,
        true,
        &mut scratch,
    ));
    assert!(clients[&1].behind);
    assert!(!clients[&1].retained_ready);
    clients[&1]
        .sender
        .frame_pending
        .store(false, Ordering::Release);
    assert!(render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        false,
        false,
        &mut scratch,
    ));
    assert!(matches!(rx.recv().unwrap(), ServerMessage::Frame(_)));
    assert!(!clients[&1].behind);
}

#[test]
fn hidden_pty_activity_does_not_request_presentation() {
    let mut request = RenderRequest::default();
    record_event_render_request(EventRenderSource::HiddenPty, true, &mut request);
    assert!(request.hidden_pty_activity);
    assert!(!request.needs_render());

    record_event_render_request(EventRenderSource::VisiblePty, true, &mut request);
    assert!(request.visible_pty_activity);
    assert!(request.needs_render());
}

#[test]
fn forced_and_resync_causes_request_repair_frames() {
    let mut request = RenderRequest::default();
    request.record(RenderCause::ForcedRepair);
    request.record(RenderCause::ClientResync);
    assert!(request.needs_render());
    request.clear();
    assert!(!request.needs_render());
}

#[test]
fn unchanged_normal_render_attempts_remain_frame_capped() {
    let mut request = RenderRequest::default();
    request.record(RenderCause::VisiblePty);

    // An unchanged projection clears the request but still resets the
    // attempt clock. A new normal request must wait for the same frame cap.
    for _ in 0..2 {
        assert!(request.needs_render());
        assert_eq!(frame_wait(Duration::ZERO), FRAME_INTERVAL);
        assert!(!frame_cadence_ready(Duration::ZERO));
        request.clear();
        request.record(RenderCause::VisiblePty);
    }

    assert!(!frame_cadence_ready(
        FRAME_INTERVAL - Duration::from_millis(1)
    ));
    assert!(frame_cadence_ready(FRAME_INTERVAL));
}

#[test]
fn terminal_streams_rearm_at_frame_cadence_without_changing_idle_cost() {
    assert_eq!(pty_rearm_interval(false, 0), Duration::from_millis(100));
    assert_eq!(pty_rearm_interval(false, 1), FRAME_INTERVAL);
    assert_eq!(pty_rearm_interval(true, 0), Duration::from_millis(1));
}

/// A tab switch requests a frame at the same time a finished selection sends
/// its clipboard payload. Frames may be dropped and repaired, but clipboard
/// writes must remain queued or the next paste uses stale clipboard content.
#[test]
fn clipboard_is_reliable_when_a_tab_frame_is_already_queued() {
    let (messages, rx) = mpsc::channel();
    let client = ClientState::new(
        ClientSender {
            messages,
            frame_pending: Arc::new(AtomicBool::new(false)),
        },
        120,
        32,
        0,
        0,
        super::ReportedDisplay {
            terminal_colors: None,
            colors_known: false,
            interest: SurfaceInterest::Active,
        },
        1,
    );
    let frame = || {
        ServerMessage::FrameDiff(FrameDiff {
            width: 120,
            height: 32,
            runs: Vec::new(),
            cursor: None,
            cursor_visible: false,
            cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        })
    };

    assert!(client.sender.try_send_frame(frame()).is_ok());
    // Frame backpressure is still one deep, so output bursts cannot build an
    // unbounded queue while a client is slow.
    assert!(
        matches!(
            client.sender.try_send_frame(frame()),
            Err(FrameSendError::Full)
        ),
        "a second frame remains coalesced into the resync path"
    );

    let mut clients = HashMap::from([(7, client)]);
    broadcast(
        &mut clients,
        ServerMessage::Clipboard("exact selection".into()),
    );

    assert!(
        matches!(rx.recv().unwrap(), ServerMessage::FrameDiff(_)),
        "the already queued tab frame stays first"
    );
    assert!(
        matches!(
            rx.recv().unwrap(),
            ServerMessage::Clipboard(text) if text == "exact selection"
        ),
        "clipboard control data cannot be dropped behind a frame"
    );
}

#[test]
fn image_staged_for_a_removed_client_is_discarded() {
    let _env = crate::persist::test_env("removed-client-image");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(80, 24, app_tx).expect("app starts");
    let png =
        crate::clipboard_image::encode_rgba_png(1, 1, |_, _| [1, 2, 3, 255]).expect("fixture PNG");
    let staged = crate::clipboard_image::stage_png(&png).expect("staged image");
    let mut clients = HashMap::new();
    let mut foreground = None;
    let mut interactive_size = (80, 24);
    let mut next_activity = 1;

    assert!(!apply(
        AppEvent::ClientInput {
            id: 7,
            input: ClientInput::PasteImage(staged.clone()),
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        &mut next_activity,
    ));
    assert!(!staged.exists());
}

/// Explicit client detach is carried by the same reliable control path and
/// cannot be lost behind a queued frame.
#[test]
fn explicit_detach_is_delivered_behind_a_queued_frame() {
    let (messages, rx) = mpsc::channel();
    let client = ClientSender {
        messages,
        frame_pending: Arc::new(AtomicBool::new(false)),
    };
    assert!(client
        .try_send_frame(ServerMessage::FrameDiff(FrameDiff {
            width: 1,
            height: 1,
            runs: Vec::new(),
            cursor: None,
            cursor_visible: false,
            cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
            graphics: Vec::new(),
        }))
        .is_ok());
    assert!(client.send_control(ServerMessage::Detach).is_ok());

    assert!(matches!(rx.recv().unwrap(), ServerMessage::FrameDiff(_)));
    assert!(matches!(rx.recv().unwrap(), ServerMessage::Detach));
}

#[test]
fn machine_selector_does_not_end_the_client_writer() {
    assert!(!ends_client_writer(&ServerMessage::OpenMachineSelector));
    assert!(!ends_client_writer(&ServerMessage::OpenMachineCreate {
        theme: crate::ipc::protocol::MachineFormTheme {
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
        modal: crate::ipc::protocol::ShellDockBlock {
            x: 2,
            y: 2,
            width: 40,
            height: 20,
        },
    }));
    assert!(ends_client_writer(&ServerMessage::Detach));
    assert!(!ends_client_writer(&ServerMessage::SwitchSession {
        name: "review".into(),
    }));
}

#[test]
fn different_client_sizes_receive_independent_frames_and_active_geometry() {
    let _env = crate::persist::test_env("multi-client-resolution");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(120, 40, app_tx).expect("app starts");
    app.server_mode = true;

    let (large, large_rx) = display_client(120, 40, 2);
    let (small, small_rx) = display_client(40, 18, 1);
    let mut clients = HashMap::from([(1, large), (2, small)]);
    let mut foreground = Some(1);
    let mut interactive_size = (120, 40);
    let mut scratch = RenderScratch::default();

    render_clients(
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        false,
        false,
        &mut scratch,
    );

    assert_eq!(received_frame_size(&large_rx), (120, 40));
    assert_eq!(received_frame_size(&small_rx), (40, 18));
    assert_eq!(clients[&1].last_frame.as_ref().unwrap().width, 120);
    assert_eq!(clients[&2].last_frame.as_ref().unwrap().width, 40);
    assert_eq!(interactive_size, (120, 40));
    assert!(
        !app.active_frame.compact,
        "secondary compact projection must not leak"
    );

    let focus = app.layout().focus;
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find_map(|(id, rect)| (*id == focus).then_some(*rect))
        .expect("active pane content");
    assert_eq!(
        app.panes[&focus].size(),
        (content.width, content.height),
        "secondary projection must not resize the shared PTY"
    );
}

#[test]
fn api_viewport_applies_only_while_no_client_renders() {
    let _env = crate::persist::test_env("api-viewport-gate");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(120, 40, app_tx).expect("app starts");
    app.server_mode = true;
    let pane = app.layout().focus;
    let runtime = app.panes[&pane].terminal_runtime().expect("runtime");
    let params = serde_json::json!({
        "server_generation":app.backend_server_generation,
        "terminal_id":runtime.terminal_id,
        "pane_id":pane.0.to_string(),
        "cols":40,
        "rows":18,
    });
    let native_size = app.panes[&pane].size();
    let (client, _client_rx) = display_client(120, 40, 1);
    let mut clients = HashMap::from([(1, client)]);
    let mut foreground = Some(1);
    let mut interactive_size = (120, 40);
    let mut next_activity = 2;
    let mut request = |app: &mut App, clients: &mut HashMap<u64, ClientState>| {
        let (reply, result) = mpsc::channel();
        assert!(!apply(
            AppEvent::BackendViewport {
                params: params.clone(),
                reply,
            },
            app,
            clients,
            &mut foreground,
            &mut interactive_size,
            &mut next_activity,
        ));
        result.recv().expect("viewport reply")
    };

    let refused = request(&mut app, &mut clients).expect_err("native client owns geometry");
    assert_eq!(refused.code, "unavailable");
    assert_eq!(app.panes[&pane].size(), native_size);

    // A suspended endpoint renders nothing, so it holds no geometry.
    clients.get_mut(&1).unwrap().interest = SurfaceInterest::Suspended;
    request(&mut app, &mut clients).expect("suspended clients do not block a viewport");
    assert_eq!(app.panes[&pane].size(), (40, 18));

    clients.clear();
    request(&mut app, &mut clients).expect("a detached server accepts a viewport");
    assert_eq!(app.panes[&pane].size(), (40, 18));
}

#[test]
fn background_resize_is_local_and_interaction_promotes_its_view() {
    let _env = crate::persist::test_env("multi-client-promotion");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(120, 40, app_tx).expect("app starts");
    app.server_mode = true;
    let (large, _large_rx) = display_client(120, 40, 2);
    let (small, small_rx) = display_client(50, 20, 1);
    let mut clients = HashMap::from([(1, large), (2, small)]);
    let mut foreground = Some(1);
    let mut interactive_size = (120, 40);
    let mut next_activity = 3;

    assert!(apply(
        AppEvent::ClientInput {
            id: 2,
            input: ClientInput::Resize {
                cols: 46,
                rows: 16,
                cell_width_px: 0,
                cell_height_px: 0,
            },
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        &mut next_activity,
    ));
    assert_eq!(foreground, Some(1), "background resize cannot steal input");
    assert_eq!(clients[&2].size, (46, 16));
    assert_eq!(interactive_size, (120, 40));

    assert!(!apply(
        AppEvent::ClientInput {
            id: 2,
            input: ClientInput::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE,)),
        },
        &mut app,
        &mut clients,
        &mut foreground,
        &mut interactive_size,
        &mut next_activity,
    ));
    assert_eq!(foreground, Some(2));
    assert_eq!(interactive_size, (46, 16));
    assert!(
        app.active_frame.compact,
        "the newly active narrow client owns its view"
    );
    assert_eq!(received_frame_size(&small_rx), (46, 16));
}

#[test]
fn passive_render_client_preserves_active_bar_hits_and_overflow_after_state_change() {
    let _env = crate::persist::test_env("passive-render-client-bar-isolation");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(140, 40, app_tx).expect("app starts");
    app.server_mode = true;

    let mut seg = crate::bar::BarSegment::text("status", crate::bar::BarTone::Accent);
    seg.action = Some("open".into());
    let widget = crate::bar::BarWidget::new(
        crate::bar::BarWidgetKey::new("module", "status"),
        crate::bar::BarRegion::BottomRight,
        vec![seg],
        Vec::new(),
        50,
    )
    .expect("valid bar widget");
    app.bar.push_widget(widget).expect("push bar widget");

    let (mut active, active_rx) = display_client(140, 40, 2);
    let (mut passive, passive_rx) = display_client(80, 24, 1);
    let damage = HashMap::new();

    // Active render populates bar hits and synchronizes bar_generation.
    super::render_client(&mut app, &mut active, true, false, false, &damage);
    let _ = active_rx.try_recv().expect("active frame");
    active.sender.frame_pending.store(false, Ordering::Release);
    app.bar.overflow = Some(crate::bar::OverflowPopup {
        region: crate::bar::BarRegion::BottomRight,
        keys: vec!["module:hidden".into()],
        rect: ratatui::layout::Rect::new(80, 20, 24, 6),
    });
    super::render_client(&mut app, &mut active, true, false, false, &damage);
    let _ = active_rx.try_recv().expect("active frame with overflow");

    let active_gen = app.bar.geometry_generation;
    let active_hits = app.active_frame.bar_hits_for(active_gen).to_vec();
    let active_overflow = app.bar.overflow.clone().expect("overflow popup open");
    assert!(
        !active_hits.is_empty(),
        "active client published clickable bar hits"
    );

    // Mutate state that changes both CORE_RUNTIME (pane count) and CORE_AGENTS
    // before rendering a passive client while the active client has not redrawn.
    app.dispatch("pane.split", &serde_json::json!({"direction":"right"}))
        .expect("split pane");
    let focus = app.layout().focus;
    if let Some(status) = app.status.get_mut(&focus) {
        status.agent = "claude".into();
        status.state = crate::ui::theme::State::Working;
    }

    super::render_client(&mut app, &mut passive, false, false, false, &damage);
    let _ = passive_rx.try_recv().expect("passive frame");

    assert_eq!(
        app.bar.geometry_generation, active_gen,
        "passive render must not invalidate active bar geometry generation"
    );
    assert_eq!(
        app.active_frame.bar_hits_for(app.bar.geometry_generation),
        active_hits.as_slice(),
        "active bar hits must remain valid after passive render_client"
    );
    assert_eq!(
        app.bar
            .overflow
            .as_ref()
            .map(|open| (open.region, open.rect)),
        Some((active_overflow.region, active_overflow.rect)),
        "passive render must not close or move the active bar overflow popup"
    );
}
