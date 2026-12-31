//! Behavioral tests for modal restoration, candidate tickets, resize races,
//! held input ordering, queue backpressure, failover, and warnings driven
//! deterministically through `FederatedShell` with no real sockets or sleeps.

use std::time::Duration;

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;

use crate::ipc::protocol::{
    ClientMessage, ServerMessage, ShellDockRect, ShellWorkspace, SurfaceInterest,
};

use super::dock::{dock_max_scroll, DockHit, FederatedDock, MachinePopup, WARNING_VISIBLE};
use super::shell::{
    Endpoint, HeldInput, MachineState, SendError, ShellCommand, ShellTransport, SurfaceCandidate,
    SURFACE_PREPARE_TIMEOUT,
};
use super::test_support::{empty_frame, ShellFixture};

fn assert_local_activated(f: &mut ShellFixture) {
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::TerminalColors(None))
    ));
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::HostGraphics { supported: false })
    ));
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::SurfaceInterest(SurfaceInterest::Active))
    ));
}

fn remote(machine: &str) -> Endpoint {
    Endpoint::Remote {
        machine_id: machine.into(),
        session: "default".into(),
    }
}

fn typed(ch: char) -> ClientMessage {
    ClientMessage::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE))
}

fn esc() -> ClientMessage {
    ClientMessage::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
}

fn dock_rect() -> ShellDockRect {
    ShellDockRect {
        resize: None,
        session_slot: None,
        session_button: None,
        overlay: None,
        overlay_dims_background: false,
        workspace_focused: false,
        workspace_modal: false,
        x: 0,
        y: 2,
        width: 24,
        height: 20,
        show_paths: false,
        normal_fg: 0,
        secondary_fg: 0,
        active_fg: 0,
        active_secondary_fg: 0,
        active_bg: 0,
        branch_fg: 0,
        chrome: FederatedDock::default().form_theme,
    }
}

fn workspace(id: &str) -> ShellWorkspace {
    ShellWorkspace {
        dot: "●".into(),
        dot_color: 0,
        id: id.into(),
        index: 0,
        name: id.into(),
        cwd: "/work".into(),
        branch: None,
        active: false,
        selected: false,
        nested: false,
    }
}

fn click_workspace(f: &mut ShellFixture, hit: DockHit) {
    f.shell.dock.rect = Some(dock_rect());
    f.shell.dock.hits = vec![(hit, Rect::new(0, 4, 24, 1))];
    f.input(ClientMessage::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 8,
        row: 4,
        modifiers: KeyModifiers::NONE,
    }))
    .unwrap();
}

#[test]
fn restore_resize_replaces_enqueued_ticket_and_timeout_restores_only_active_input() {
    let mut f = ShellFixture::new();
    f.local(ServerMessage::OpenMachineSelector).unwrap();
    f.tick().unwrap();
    f.input(esc()).unwrap();

    let ticket = f.shell.candidate.as_ref().unwrap().ticket;
    let deadline = f.shell.candidate.as_ref().unwrap().deadline;
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::PrepareSurface { ticket: t, cols: 80, rows: 24 }) if t == ticket
    ));

    // Physical size changed before the queued Resize event arrived. Reject the
    // stale-sized PreparedFrame AND immediately issue a refreshed ticket while
    // preserving the original deadline even as time advances.
    f.advance(Duration::from_secs(1));
    f.set_viewport(70, 22);
    let before = f.output_bytes().to_vec();
    f.local(ServerMessage::PreparedFrame {
        ticket,
        frame: empty_frame(80, 24),
    })
    .unwrap();
    assert_eq!(f.output_bytes(), before);
    let refreshed = f.shell.candidate.as_ref().unwrap().ticket;
    assert_ne!(refreshed, ticket);
    assert_eq!(f.shell.candidate.as_ref().unwrap().deadline, deadline);
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::PrepareSurface { ticket: t, cols: 70, rows: 22 }) if t == refreshed
    ));

    // Same-size Resize events carrying updated font/scale cell pixels forward
    // only CellPixels without issuing an extra ticket or ordinary Resize.
    for pixels in [(12, 24), (15, 30)] {
        f.advance(Duration::from_secs(1));
        f.input(ClientMessage::Resize {
            cols: 70,
            rows: 22,
            cell_width_px: pixels.0,
            cell_height_px: pixels.1,
        })
        .unwrap();
        assert!(matches!(
            f.take_local(),
            Some(ClientMessage::CellPixels { cell_width_px, cell_height_px })
                if (cell_width_px, cell_height_px) == pixels
        ));
        assert!(f.take_local().is_none());
        assert_eq!(f.shell.candidate.as_ref().unwrap().ticket, refreshed);
        assert_eq!(f.shell.candidate.as_ref().unwrap().deadline, deadline);
        assert_eq!(f.output_bytes(), before);
    }

    // Subsequent resize bursts preserve the original deadline and emit
    // CellPixels + PrepareSurface (never an ordinary Resize).
    let mut old = vec![(ticket, 80, 24), (refreshed, 70, 22)];
    for (cols, rows) in [(60, 20), (50, 18)] {
        f.advance(Duration::from_secs(1));
        f.set_viewport(cols, rows);
        f.input(ClientMessage::Resize {
            cols,
            rows,
            cell_width_px: 10,
            cell_height_px: 10,
        })
        .unwrap();
        let pending = f.shell.candidate.as_ref().unwrap();
        assert_eq!(pending.deadline, deadline);
        let next_ticket = pending.ticket;
        assert!(matches!(
            f.take_local(),
            Some(ClientMessage::CellPixels {
                cell_width_px: 10,
                cell_height_px: 10,
            })
        ));
        assert!(matches!(
            f.take_local(),
            Some(ClientMessage::PrepareSurface { ticket: t, cols: c, rows: r })
                if t == next_ticket && c == cols && r == rows
        ));
        assert!(f.take_local().is_none());
        old.push((next_ticket, cols, rows));
    }

    // Old tickets never paint.
    let current = f.shell.candidate.as_ref().unwrap().ticket;
    for (old_ticket, cols, rows) in old.into_iter().filter(|(t, _, _)| *t != current) {
        f.local(ServerMessage::PreparedFrame {
            ticket: old_ticket,
            frame: empty_frame(cols, rows),
        })
        .unwrap();
    }
    assert_eq!(f.output_bytes(), before);

    // A forged boot_id on an otherwise matching ticket never paints.
    f.shell.candidate.as_mut().unwrap().boot_id = Some(9);
    f.local(ServerMessage::PreparedFrame {
        ticket: current,
        frame: empty_frame(50, 18),
    })
    .unwrap();
    assert_eq!(f.output_bytes(), before);

    f.shell.candidate.as_mut().unwrap().boot_id = None;
    f.local(ServerMessage::PreparedFrame {
        ticket: current,
        frame: empty_frame(50, 18),
    })
    .unwrap();
    assert!(f.shell.candidate.is_none());
    assert!(!f.shell.restore_blocked());
    assert_eq!(*f.endpoint(), Endpoint::Local);
    assert_eq!(f.display.last_cursor(), Some((3, 4)));
    assert_local_activated(&mut f);

    // Same-endpoint restore timeout reclaims Active (not Suspended) and keeps
    // queued ordinary frames / stale tickets visually fenced until retried.
    f.local(ServerMessage::OpenMachineSelector).unwrap();
    f.tick().unwrap();
    f.input(esc()).unwrap();
    let failed = f.shell.candidate.as_ref().unwrap().ticket;
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::PrepareSurface { .. })
    ));
    f.advance(SURFACE_PREPARE_TIMEOUT);
    f.tick().unwrap();
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::SurfaceInterest(SurfaceInterest::Active))
    ));
    assert!(f.shell.candidate.is_none());
    assert!(f.shell.restore_blocked());

    let before = f.output_bytes().to_vec();
    for message in [
        ServerMessage::Frame(empty_frame(50, 18)),
        ServerMessage::PreparedFrame {
            ticket: failed,
            frame: empty_frame(50, 18),
        },
    ] {
        f.local(message).unwrap();
    }
    assert_eq!(f.output_bytes(), before);

    // An explicit Resize at the same size retries a failed restore; a duplicate
    // while already pending forwards CellPixels without re-ticketing.
    let resize = ClientMessage::Resize {
        cols: 50,
        rows: 18,
        cell_width_px: 10,
        cell_height_px: 10,
    };
    f.input(resize.clone()).unwrap();
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::CellPixels { .. })
    ));
    let retry = f.shell.candidate.as_ref().unwrap().ticket;
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::PrepareSurface { ticket, .. }) if ticket == retry
    ));
    f.input(resize).unwrap();
    assert_eq!(f.shell.candidate.as_ref().unwrap().ticket, retry);
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::CellPixels {
            cell_width_px: 10,
            cell_height_px: 10,
        })
    ));
    assert!(f.take_local().is_none());

    f.local(ServerMessage::PreparedFrame {
        ticket: retry,
        frame: empty_frame(50, 18),
    })
    .unwrap();
    assert!(!f.shell.restore_blocked());
    assert!(f.shell.candidate.is_none());
    assert_local_activated(&mut f);

    // Switch timeout toward Local while Remote is active suspends only the
    // failed Local candidate and leaves Remote active.
    f.add_online_machine("current", None, None);
    f.shell.active = remote("current");
    f.shell.candidate = Some(SurfaceCandidate {
        ticket: 999,
        endpoint: Endpoint::Local,
        welcomed: true,
        ready: true,
        shell_dock: None,
        boot_id: None,
        deadline: f.now,
    });
    f.tick().unwrap();
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::SurfaceInterest(SurfaceInterest::Suspended))
    ));
    assert_eq!(*f.endpoint(), remote("current"));
    assert_eq!(
        f.shell.candidate.as_ref().map(|c| &c.endpoint),
        Some(&remote("current")),
        "after a switch timeout, the active surface restores itself"
    );
}

#[test]
fn preparation_failure_rolls_back_input_without_activating_switch_destination() {
    let mut f = ShellFixture::new();
    // Transient PrepareSurface failure on Local rolls back to Active and sets
    // the visual fence (without terminating).
    f.transport
        .local_fail_next
        .push_back(Some(SendError::RemoteClosed("transient".into())));
    f.local(ServerMessage::OpenMachineSelector).unwrap();
    f.tick().unwrap();
    f.input(esc()).unwrap();
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::SurfaceInterest(SurfaceInterest::Active))
    ));
    assert!(f.shell.candidate.is_none());
    assert!(f.shell.restore_blocked());

    // CellPixels failure during restore rolls back to Active without sending
    // PrepareSurface or Resize.
    f.transport
        .local_fail_next
        .push_back(Some(SendError::RemoteClosed("transient".into())));
    f.input(ClientMessage::Resize {
        cols: 80,
        rows: 24,
        cell_width_px: 12,
        cell_height_px: 24,
    })
    .unwrap();
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::SurfaceInterest(SurfaceInterest::Active))
    ));
    assert!(f.take_local().is_none());
    assert!(f.shell.candidate.is_none());
    assert!(f.shell.restore_blocked());

    // Double transport failure (both CellPixels and Active rollback fail)
    // propagates fatal Local error.
    f.transport.local_closed = true;
    assert!(f
        .input(ClientMessage::Resize {
            cols: 80,
            rows: 24,
            cell_width_px: 12,
            cell_height_px: 24,
        })
        .is_err());
    assert!(f.shell.candidate.is_none());
    assert!(f.shell.restore_blocked());
}

#[test]
fn switch_failure_cannot_clear_an_existing_visual_fence() {
    let mut f = ShellFixture::new();
    // Establish a visual fence via a same-endpoint restore timeout on Local.
    f.local(ServerMessage::OpenMachineSelector).unwrap();
    f.tick().unwrap();
    f.input(esc()).unwrap();
    let _ = f.take_local();
    f.advance(SURFACE_PREPARE_TIMEOUT);
    f.tick().unwrap();
    let _ = f.take_local();
    assert!(f.shell.restore_blocked());

    f.add_online_machine("chosen", None, None);
    // Start a switch toward `chosen` and let it time out; the switch timeout
    // suspends `chosen` and triggers a restore of Local, never dropping the
    // fence before a fresh PreparedFrame arrives.
    f.shell.candidate = Some(SurfaceCandidate {
        ticket: 42,
        endpoint: remote("chosen"),
        welcomed: true,
        ready: true,
        shell_dock: None,
        boot_id: Some(1),
        deadline: f.now,
    });
    // Fail the follow-up restore PrepareSurface so we can observe the fence
    // directly without an in-flight replacement ticket.
    f.transport
        .local_fail_next
        .push_back(Some(SendError::RemoteClosed("transient".into())));
    f.tick().unwrap();
    assert!(matches!(
        f.take_remote("chosen", "default"),
        Some(ClientMessage::SurfaceInterest(SurfaceInterest::Suspended))
    ));
    assert!(
        f.shell.restore_blocked(),
        "switch failure cannot clear an existing visual fence"
    );
}

#[test]
fn typing_during_a_restore_arrives_in_order_once_the_surface_is_active() {
    let mut f = ShellFixture::new();
    f.local(ServerMessage::OpenMachineSelector).unwrap();
    f.tick().unwrap();
    f.input(esc()).unwrap();
    let ticket = f.shell.candidate.as_ref().unwrap().ticket;
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::PrepareSurface { .. })
    ));

    // Typing and paste are held during restore; mouse clicks are NOT held.
    f.input(typed('l')).unwrap();
    f.input(ClientMessage::Paste("s -l".into())).unwrap();
    let click = ClientMessage::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    });
    f.input(click.clone()).unwrap();
    f.tick().unwrap();

    // Only the click reached the server; typing stays held while restoring.
    assert!(matches!(f.take_local(), Some(ClientMessage::Mouse(_))));
    assert!(f.take_local().is_none());

    // PreparedFrame activates the surface, then tick delivers held typing in order.
    f.local(ServerMessage::PreparedFrame {
        ticket,
        frame: empty_frame(80, 24),
    })
    .unwrap();
    assert_local_activated(&mut f);
    f.tick().unwrap();

    let delivered = [f.take_local().unwrap(), f.take_local().unwrap()];
    assert!(matches!(
        &delivered,
        [ClientMessage::Key(key), ClientMessage::Paste(text)]
            if key.code == KeyCode::Char('l') && text == "s -l"
    ));

    // Subsequent typing goes straight through again.
    f.input(typed('x')).unwrap();
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::Key(key)) if key.code == KeyCode::Char('x')
    ));
}

#[test]
fn held_typing_never_reaches_another_machine() {
    let mut f = ShellFixture::new();
    f.add_online_machine("a", None, None);
    f.add_online_machine("b", None, None);
    f.shell.active = remote("a");

    // Switching away leaves the active surface taking input directly.
    f.shell.candidate = Some(SurfaceCandidate {
        ticket: 1,
        endpoint: remote("b"),
        welcomed: true,
        ready: true,
        shell_dock: None,
        boot_id: Some(1),
        deadline: f.now + SURFACE_PREPARE_TIMEOUT,
    });
    f.input(typed('x')).unwrap();
    assert!(matches!(
        f.take_remote("a", "default"),
        Some(ClientMessage::Key(k)) if k.code == KeyCode::Char('x')
    ));

    // Hold typing during a same-endpoint restore of `a`, then switch to `b`:
    // `b` must never receive `a`'s held typing, and a warning reports the drop.
    f.shell.candidate = None;
    f.shell.open_selector();
    f.tick().unwrap();
    f.input(esc()).unwrap();
    let _ = f.take_remote("a", "default");
    f.input(typed('y')).unwrap();
    assert!(f.take_remote("a", "default").is_none());

    // Switch finishes to `b`.
    f.shell.candidate = Some(SurfaceCandidate {
        ticket: 2,
        endpoint: remote("b"),
        welcomed: true,
        ready: true,
        shell_dock: None,
        boot_id: Some(1),
        deadline: f.now + SURFACE_PREPARE_TIMEOUT,
    });
    f.remote(
        "b",
        "default",
        ServerMessage::PreparedFrame {
            ticket: 2,
            frame: empty_frame(80, 24),
        },
    )
    .unwrap();
    let activation = f.drain_remote("b", "default");
    assert!(
        matches!(
            activation.as_slice(),
            [
                ClientMessage::TerminalColors(None),
                ClientMessage::HostGraphics { supported: false },
                ClientMessage::SurfaceInterest(SurfaceInterest::Active),
            ]
        ),
        "only expected activation messages (never held typing) may be sent to machine b (got {})",
        activation.len()
    );
    f.tick().unwrap();
    assert!(
        f.take_remote("b", "default").is_none(),
        "typing held for machine a must never reach machine b"
    );
    assert!(f
        .shell
        .dock
        .warning
        .as_deref()
        .is_some_and(|w| w.contains("unsent typing was dropped")));
}

#[test]
fn a_full_queue_delays_input_without_dropping_or_reordering_it() {
    let mut f = ShellFixture::new();
    f.add_online_machine("slow", Some(1), Some(8));
    f.shell.active = remote("slow");
    let mouse = |kind| {
        ClientMessage::Mouse(MouseEvent {
            kind,
            column: 1,
            row: 1,
            modifiers: KeyModifiers::NONE,
        })
    };

    // First key fills the 1-slot input queue.
    f.input(typed('0')).unwrap();
    // Subsequent keys, click, and coalesced hover moves wait behind it in order.
    for message in [
        typed('a'),
        typed('b'),
        mouse(MouseEventKind::Down(MouseButton::Left)),
        mouse(MouseEventKind::Moved),
        mouse(MouseEventKind::Moved),
        typed('c'),
    ] {
        f.input(message).unwrap();
    }

    // Drain 1 message per retry tick.
    let mut sent = Vec::new();
    while !f.shell.held_input.messages.is_empty()
        || !f.transport.remotes[&("slow".into(), "default".into())]
            .queued
            .is_empty()
    {
        while let Some(msg) = f.take_remote("slow", "default") {
            sent.push(msg);
        }
        if !f.shell.held_input.messages.is_empty() {
            if let Some(at) = f.shell.held_input.retry_at {
                assert!(at >= f.now);
                f.now = at;
            }
            f.tick().unwrap();
        }
    }
    assert!(f.shell.held_input.retry_at.is_none());
    assert!(matches!(
        sent.as_slice(),
        [
            ClientMessage::Key(k0),
            ClientMessage::Key(a),
            ClientMessage::Key(b),
            ClientMessage::Mouse(_),
            ClientMessage::Mouse(_),
            ClientMessage::Key(c),
        ] if [k0.code, a.code, b.code, c.code] == ['0', 'a', 'b', 'c'].map(KeyCode::Char)
    ));

    // Beyond MAX_MESSAGES, new input is refused with a warning rather than sent ahead.
    f.input(typed('z')).unwrap();
    for _ in 0..HeldInput::MAX_MESSAGES {
        f.input(typed('x')).unwrap();
    }
    f.input(typed('y')).unwrap();
    assert_eq!(
        f.shell.dock.warning.as_deref(),
        Some("session is not keeping up; input was dropped")
    );

    // If the link actually disconnects while held input drains, failover occurs.
    f.transport
        .remotes
        .get_mut(&("slow".into(), "default".into()))
        .unwrap()
        .connected = false;
    f.advance(HeldInput::RETRY);
    f.tick().unwrap();
    assert!(f.shell.held_input.messages.is_empty());
    assert_eq!(
        f.shell.candidate.as_ref().map(|c| &c.endpoint),
        Some(&Endpoint::Local)
    );
}

#[test]
fn a_switch_that_fails_in_the_selector_still_says_why_after_it_closes() {
    let mut f = ShellFixture::new();
    f.add_online_machine("lost", None, None);
    f.transport.close_remote("lost", "default");
    f.local(ServerMessage::OpenMachineSelector).unwrap();
    f.tick().unwrap();

    // Selecting the disconnected machine in the selector triggers recovery,
    // keeping the warning visible after the selector closes and Local repaints.
    f.input(ClientMessage::Key(KeyEvent::new(
        KeyCode::Down,
        KeyModifiers::NONE,
    )))
    .unwrap();
    f.input(ClientMessage::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )))
    .unwrap();
    assert!(
        f.shell.candidate.is_none(),
        "open selector restores on close"
    );
    assert!(f.shell.dock.warning.is_some());

    f.input(esc()).unwrap();
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::PrepareSurface { .. })
    ));
    let ticket = f.shell.candidate.as_ref().unwrap().ticket;
    f.local(ServerMessage::PreparedFrame {
        ticket,
        frame: empty_frame(80, 24),
    })
    .unwrap();
    assert_local_activated(&mut f);
    assert!(f.shell.dock.warning.is_some());
}

#[test]
fn a_machine_that_takes_no_messages_does_not_end_the_client() {
    let mut f = ShellFixture::new();
    f.add_online_machine("lost", None, None);
    f.transport.close_remote("lost", "default");

    // When `lost` is only a switch target, stay on Local and repaint it while
    // preserving why the switch failed.
    f.shell.dock.rect = Some(dock_rect());
    f.shell.dock.hits = vec![(DockHit::Machine("lost".into()), Rect::new(0, 4, 24, 1))];
    f.input(ClientMessage::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 8,
        row: 4,
        modifiers: KeyModifiers::NONE,
    }))
    .unwrap();
    assert_eq!(*f.endpoint(), Endpoint::Local);
    assert_eq!(
        f.shell.candidate.as_ref().map(|c| &c.endpoint),
        Some(&Endpoint::Local)
    );
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::PrepareSurface { .. })
    ));
    let ticket = f.shell.candidate.as_ref().unwrap().ticket;
    f.local(ServerMessage::PreparedFrame {
        ticket,
        frame: empty_frame(80, 24),
    })
    .unwrap();
    assert_local_activated(&mut f);
    assert!(
        f.shell.dock.warning.is_some(),
        "repaint must not hide why the switch failed"
    );

    // When `lost` is on screen, sending input fails over to Local without ending the client.
    f.shell.active = remote("lost");
    f.shell.candidate = None;
    f.input(typed('x')).unwrap();
    assert_eq!(
        f.shell.candidate.as_ref().map(|c| &c.endpoint),
        Some(&Endpoint::Local)
    );

    // Losing the local server still ends the client.
    f.shell.active = Endpoint::Local;
    f.shell.candidate = None;
    f.transport.local_closed = true;
    assert!(f.input(typed('x')).is_err());
}

#[test]
fn an_open_selector_does_not_time_out_the_restore_beneath_it() {
    let mut f = ShellFixture::new();
    f.local(ServerMessage::OpenMachineSelector).unwrap();
    f.tick().unwrap();
    f.input(esc()).unwrap();
    f.local(ServerMessage::OpenMachineSelector).unwrap();

    f.advance(SURFACE_PREPARE_TIMEOUT);
    f.tick().unwrap();
    assert!(f.shell.candidate.is_some());
    assert!(f.shell.candidate.as_ref().unwrap().deadline > f.now);

    // Closing it again gives a fresh timeout window.
    f.advance(SURFACE_PREPARE_TIMEOUT);
    f.input(esc()).unwrap();
    f.tick().unwrap();
    assert!(f.shell.candidate.is_some());
}

#[test]
fn a_workspace_click_during_a_restore_waits_for_the_typing_before_it() {
    let mut f = ShellFixture::new();
    f.shell.dock.local_workspaces = vec![workspace("next")];
    f.add_online_machine("box", None, None);

    f.local(ServerMessage::OpenMachineSelector).unwrap();
    f.tick().unwrap();
    f.input(esc()).unwrap();
    let ticket = f.shell.candidate.as_ref().unwrap().ticket;
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::PrepareSurface { .. })
    ));

    f.input(typed('a')).unwrap();
    click_workspace(&mut f, DockHit::LocalWorkspace(0));
    f.input(typed('b')).unwrap();
    assert!(f.take_local().is_none());

    f.local(ServerMessage::PreparedFrame {
        ticket,
        frame: empty_frame(80, 24),
    })
    .unwrap();
    assert_local_activated(&mut f);
    f.tick().unwrap();

    let sent = [
        f.take_local().unwrap(),
        f.take_local().unwrap(),
        f.take_local().unwrap(),
    ];
    assert!(
        matches!(
            &sent,
            [
                ClientMessage::Key(a),
                ClientMessage::ShellWorkspaceFocus { workspace_id },
                ClientMessage::Key(b),
            ] if [a.code, b.code] == ['a', 'b'].map(KeyCode::Char) && workspace_id == "next"
        ),
        "each key reaches the workspace it was typed in"
    );
}

#[test]
fn a_dock_click_on_a_slow_machine_stays_behind_the_typing_before_it() {
    let mut f = ShellFixture::new();
    f.add_online_machine("slow", Some(1), Some(0));
    let slow = remote("slow");
    f.shell.machines.get_mut("slow").unwrap().runtime.workspaces = vec![workspace("next")];
    f.shell.active = slow.clone();
    let row = DockHit::RemoteWorkspace(slow.clone(), 0);

    // Fill the 1-slot queue with a key, then hold 'a'.
    f.shell.held_input.keep(&typed('a'), &slow);
    f.shell.candidate = Some(SurfaceCandidate {
        ticket: 1,
        endpoint: Endpoint::Local,
        welcomed: true,
        ready: true,
        shell_dock: None,
        boot_id: None,
        deadline: f.now + SURFACE_PREPARE_TIMEOUT,
    });
    click_workspace(&mut f, row.clone());
    assert!(
        f.take_remote("slow", "default").is_none(),
        "the click must not jump ahead of held typing"
    );
    assert!(f.shell.candidate.is_none(), "click ends the switch away");
    click_workspace(&mut f, DockHit::AddWorkspace);

    let mut sent = Vec::new();
    while !f.shell.held_input.messages.is_empty() {
        f.shell.held_input.retry_at = None;
        f.tick().unwrap();
        sent.push(f.take_remote("slow", "default").unwrap());
    }
    assert!(
        matches!(
            sent.as_slice(),
            [
                ClientMessage::Key(_),
                ClientMessage::ShellWorkspaceFocus { .. },
                ClientMessage::OpenWorkspacePicker,
            ]
        ),
        "clicks arrive after typing, in order"
    );

    // With nothing held, a full queue delays the click and keeps the machine.
    f.input(typed('x')).unwrap();
    click_workspace(&mut f, row);
    assert!(matches!(
        f.take_remote("slow", "default"),
        Some(ClientMessage::Key(_))
    ));
    f.tick().unwrap();
    assert!(matches!(
        f.take_remote("slow", "default"),
        Some(ClientMessage::ShellWorkspaceFocus { .. })
    ));
    assert!(f.shell.candidate.is_none() && f.shell.dock.warning.is_none());
}

#[test]
fn a_warning_is_readable_in_the_dock_for_a_while() {
    let mut f = ShellFixture::new();
    f.add_online_machine("box", None, None);
    let painted = |f: &mut ShellFixture| {
        f.shell.dock.rect = Some(dock_rect());
        f.clear_output();
        f.paint_dock().unwrap();
        f.output_plain_text()
    };
    assert!(!painted(&mut f).contains("not keeping up"));

    // Input refused during restore keeps the warning after the restore paints.
    f.local(ServerMessage::OpenMachineSelector).unwrap();
    f.tick().unwrap();
    f.input(esc()).unwrap();
    let ticket = f.shell.candidate.as_ref().unwrap().ticket;
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::PrepareSurface { .. })
    ));
    for _ in 0..HeldInput::MAX_MESSAGES {
        f.shell.held_input.keep(&typed('x'), &Endpoint::Local);
    }
    click_workspace(&mut f, DockHit::AddWorkspace);
    f.local(ServerMessage::PreparedFrame {
        ticket,
        frame: empty_frame(80, 24),
    })
    .unwrap();
    assert_local_activated(&mut f);
    let text = painted(&mut f);
    assert!(
        text.contains("session is not keeping up; input was dropped"),
        "{text:?}"
    );

    // Warning expires deterministically via clock advance and returns on repeat.
    f.shell.dock.expire_warning(f.now);
    assert!(!f.shell.dock.dirty && f.shell.dock.warning_deadline().is_some());
    f.advance(WARNING_VISIBLE);
    f.shell.dock.expire_warning(f.now);
    assert!(f.shell.dock.dirty && f.shell.dock.warning_deadline().is_none());
    assert!(!painted(&mut f).contains("not keeping up"));
    f.shell.dock.warn_input_refused();
    assert!(painted(&mut f).contains("not keeping up"));

    // A warning whose timer expired while the dock was hidden never appears later.
    f.shell.dock.warn("active machine connection lost");
    f.shell.dock.rect = None;
    f.paint_dock().unwrap();
    f.advance(WARNING_VISIBLE);
    f.shell.dock.expire_warning(f.now);
    assert!(!painted(&mut f).contains("connection lost"));
}

#[test]
fn a_click_that_ends_a_switch_repaints_the_session_it_stays_on() {
    let mut f = ShellFixture::new();
    f.add_online_machine("slow", Some(1), Some(0));
    let slow = remote("slow");
    f.shell.machines.get_mut("slow").unwrap().runtime.workspaces = vec![workspace("next")];
    f.shell.active = slow.clone();

    // Choosing another session interrupted this one's repaint, with typing held.
    f.shell.open_selector();
    f.tick().unwrap();
    f.input(esc()).unwrap();
    let _ = f.take_remote("slow", "default");
    f.advance(SURFACE_PREPARE_TIMEOUT);
    f.shell
        .machines
        .get_mut("slow")
        .unwrap()
        .runtime
        .last_evidence = f.now;
    f.tick().unwrap();
    let _ = f.take_remote("slow", "default");
    f.shell.dock.warning = None;
    assert!(f.shell.restore_blocked());

    f.shell.held_input.keep(&typed('a'), &slow);
    f.shell.candidate = Some(SurfaceCandidate {
        ticket: 99,
        endpoint: Endpoint::Local,
        welcomed: true,
        ready: true,
        shell_dock: None,
        boot_id: None,
        deadline: f.now + SURFACE_PREPARE_TIMEOUT,
    });
    click_workspace(&mut f, DockHit::RemoteWorkspace(slow.clone(), 0));
    assert!(f.shell.candidate.is_none() && f.shell.restore_blocked());

    // Queue takes 1 message at a time: full queue delays repaint without
    // kicking the user back to Local.
    f.tick().unwrap();
    assert!(f.shell.candidate.is_none(), "no room to ask yet");
    assert!(matches!(
        f.take_remote("slow", "default"),
        Some(ClientMessage::Key(_))
    ));
    f.advance(HeldInput::RETRY);
    f.tick().unwrap();
    assert!(f.shell.candidate.is_none(), "still no room to ask");
    assert!(matches!(
        f.take_remote("slow", "default"),
        Some(ClientMessage::ShellWorkspaceFocus { .. })
    ));
    f.tick().unwrap();
    assert!(f.shell.candidate.is_none(), "no tight retry loop");
    f.advance(HeldInput::RETRY);
    f.tick().unwrap();
    assert!(matches!(
        f.take_remote("slow", "default"),
        Some(ClientMessage::PrepareSurface { .. })
    ));
    assert_eq!(f.shell.candidate.as_ref().unwrap().endpoint, slow);
    assert!(!f.shell.restore_blocked());
    assert!(f.shell.restore_at.is_none() && f.shell.dock.warning.is_none());
}

#[test]
fn a_lost_connection_says_so_and_leaves_no_frozen_screen() {
    let mut f = ShellFixture::new();
    f.add_online_machine("slow", None, None);
    let slow = remote("slow");

    // Put Local in a fenced restore state, then attempt switch to `slow` and disconnect `slow`.
    f.local(ServerMessage::OpenMachineSelector).unwrap();
    f.tick().unwrap();
    f.input(esc()).unwrap();
    let _ = f.take_local();
    f.advance(SURFACE_PREPARE_TIMEOUT);
    f.tick().unwrap();
    let _ = f.take_local();
    assert!(f.shell.restore_blocked());

    f.shell.candidate = Some(SurfaceCandidate {
        ticket: 77,
        endpoint: slow.clone(),
        welcomed: true,
        ready: true,
        shell_dock: None,
        boot_id: Some(1),
        deadline: f.now + SURFACE_PREPARE_TIMEOUT,
    });
    f.disconnect("slow", "default", "closed").unwrap();
    let lost_target = "machine connection lost while switching";
    assert_eq!(f.shell.dock.warning.as_deref(), Some(lost_target));
    f.tick().unwrap();
    let ticket = f.shell.candidate.as_ref().unwrap().ticket;
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::PrepareSurface { .. })
    ));
    f.local(ServerMessage::PreparedFrame {
        ticket,
        frame: empty_frame(80, 24),
    })
    .unwrap();
    assert_local_activated(&mut f);
    assert!(!f.shell.restore_blocked());
    assert_eq!(f.shell.dock.warning.as_deref(), Some(lost_target));

    // When `slow` is on screen, disconnect fails over to Local with a kept warning.
    f.shell.dock.warning = None;
    f.shell.active = slow.clone();
    f.disconnect("slow", "default", "closed").unwrap();
    assert_eq!(
        f.shell.candidate.as_ref().unwrap().endpoint,
        Endpoint::Local
    );
    assert_eq!(
        f.shell.dock.warning.as_deref(),
        Some("active machine connection lost")
    );
    assert!(f.shell.dock.keep_warning);

    // An explicit remote ServerShutdown keeps its more specific reason across
    // the ensuing EOF disconnect.
    f.shell.dock.warn("remote session stopped");
    f.disconnect("slow", "default", "closed").unwrap();
    assert_eq!(
        f.shell.dock.warning.as_deref(),
        Some("remote session stopped")
    );
}

#[test]
fn the_wheel_reaches_the_last_workspace_beside_a_warning() {
    let mut f = ShellFixture::new();
    f.add_online_machine("box", None, None);
    f.shell.dock.local_workspaces = (0..40)
        .map(|index| ShellWorkspace {
            index,
            ..workspace(&format!("w{index}"))
        })
        .collect();
    let last = |f: &mut ShellFixture| {
        for _ in 0..40 {
            f.shell.dock.rect = Some(dock_rect());
            f.input(ClientMessage::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 8,
                row: 6,
                modifiers: KeyModifiers::NONE,
            }))
            .unwrap();
            f.paint_dock().unwrap();
        }
        let rows = f
            .shell
            .dock
            .visible_rows(&f.shell.machines, &f.shell.active);
        dock_max_scroll(&rows, f.shell.dock.list_height, false) == f.shell.dock.scroll
    };
    f.shell.dock.rect = Some(dock_rect());
    f.paint_dock().unwrap();
    assert!(last(&mut f));
    let (scroll, height) = (f.shell.dock.scroll, f.shell.dock.list_height);
    f.shell
        .dock
        .warn("session is not keeping up; input was dropped");
    assert!(
        last(&mut f),
        "rows covered by the warning remain scrollable"
    );
    assert!(f.shell.dock.list_height < height && f.shell.dock.scroll > scroll);
}

#[test]
fn a_machine_that_comes_online_does_not_cost_the_typing_before_the_switch() {
    let mut f = ShellFixture::new();
    f.add_online_machine("here", Some(2), Some(8));
    f.add_online_machine("there", Some(2), Some(8));
    f.shell.active = remote("here");
    f.shell
        .request_modal_restore((80, 24), f.now, &mut f.transport)
        .unwrap();
    assert!(matches!(
        f.take_remote("here", "default"),
        Some(ClientMessage::PrepareSurface { .. })
    ));
    for ch in ['a', 'b', 'c'] {
        f.input(typed(ch)).unwrap();
    }

    // Fill the 2-slot input queue with mouse clicks; control room still lets
    // SurfaceInterest::Active through.
    let mouse = ClientMessage::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    });
    for _ in 0..2 {
        f.input(mouse.clone()).unwrap();
    }

    f.shell.pending_endpoint = Some(remote("there"));
    f.tick().unwrap();
    assert!(f.shell.candidate.is_none() && f.shell.dock.warning.is_none());

    let mut sent = Vec::new();
    while !f.shell.held_input.messages.is_empty() {
        assert!(f.shell.held_input.retry_at.is_some());
        assert!(f.shell.pending_endpoint.is_some());
        assert!(
            f.take_remote("there", "default").is_none(),
            "switch must not start while held typing remains"
        );
        sent.extend(f.drain_remote("here", "default"));
        if let Some(at) = f.shell.held_input.retry_at {
            f.now = at;
        }
        f.tick().unwrap();
    }
    sent.extend(f.drain_remote("here", "default"));
    assert!(matches!(
        sent.as_slice(),
        [
            ClientMessage::Mouse(_),
            ClientMessage::Mouse(_),
            ClientMessage::SurfaceInterest(SurfaceInterest::Active),
            ClientMessage::Key(a),
            ClientMessage::Key(b),
            ClientMessage::Key(c),
        ] if [a.code, b.code, c.code] == ['a', 'b', 'c'].map(KeyCode::Char)
    ));

    // Once held typing finishes draining, the switch to `there` begins deterministically.
    assert!(f.shell.held_input.retry_at.is_none());
    assert!(f.shell.pending_endpoint.is_none());
    assert_eq!(
        f.shell.candidate.as_ref().map(|c| &c.endpoint),
        Some(&remote("there"))
    );
    assert!(
        f.drain_remote("there", "default")
            .iter()
            .any(|msg| matches!(msg, ClientMessage::PrepareSurface { .. })),
        "target machine receives PrepareSurface once held typing drained"
    );
}

#[test]
fn a_restore_is_kept_until_the_session_can_be_told_it_ended() {
    let mut f = ShellFixture::new();
    f.add_online_machine("here", Some(1), Some(0));
    f.add_online_machine("there", Some(1), Some(8));
    f.shell.active = remote("here");
    f.shell
        .request_modal_restore((80, 24), f.now, &mut f.transport)
        .unwrap();
    let ticket = f.shell.candidate.as_ref().unwrap().ticket;
    f.input(typed('a')).unwrap();

    f.shell.pending_endpoint = Some(remote("there"));
    f.tick().unwrap();
    assert_eq!(f.shell.candidate.as_ref().unwrap().ticket, ticket);
    assert!(f.shell.dock.warning.is_none(), "behind, not disconnected");
    assert!(f.shell.held_input.retry_at.is_some_and(|at| at > f.now));
    assert!(matches!(
        f.take_remote("here", "default"),
        Some(ClientMessage::PrepareSurface { .. })
    ));

    f.advance(HeldInput::RETRY);
    f.tick().unwrap();
    assert!(f.shell.candidate.is_none() && f.shell.pending_endpoint.is_some());
    assert!(matches!(
        f.take_remote("here", "default"),
        Some(ClientMessage::SurfaceInterest(SurfaceInterest::Active))
    ));
    assert!(
        f.take_remote("there", "default").is_none(),
        "switch waits while held typing still has not reached `here`"
    );
    f.advance(HeldInput::RETRY);
    f.tick().unwrap();
    assert!(matches!(
        f.take_remote("here", "default"),
        Some(ClientMessage::Key(_))
    ));
    assert!(
        f.drain_remote("there", "default")
            .iter()
            .any(|msg| matches!(msg, ClientMessage::PrepareSurface { .. })),
        "once held typing drains, the pending switch proceeds"
    );
}

#[test]
fn a_finished_switch_completes_on_a_machine_whose_input_queue_is_full() {
    let mut f = ShellFixture::new();
    f.add_online_machine("slow", Some(1), Some(8));
    let slow = remote("slow");
    f.shell.candidate = Some(SurfaceCandidate {
        ticket: 1,
        endpoint: slow.clone(),
        welcomed: true,
        ready: true,
        shell_dock: None,
        boot_id: Some(1),
        deadline: f.now + SURFACE_PREPARE_TIMEOUT,
    });
    // Fill the 1-slot input queue directly.
    f.transport
        .remotes
        .get_mut(&("slow".into(), "default".into()))
        .unwrap()
        .queued
        .push_back(typed('x'));

    f.remote(
        "slow",
        "default",
        ServerMessage::PreparedFrame {
            ticket: 1,
            frame: empty_frame(80, 24),
        },
    )
    .unwrap();
    assert_eq!(*f.endpoint(), slow);
    assert!(f.shell.candidate.is_none() && f.shell.dock.warning.is_none());
    let messages = f.drain_remote("slow", "default");
    assert!(matches!(messages.first(), Some(ClientMessage::Key(_))));
    assert!(
        messages
            .iter()
            .any(|msg| matches!(msg, ClientMessage::SurfaceInterest(SurfaceInterest::Active))),
        "the machine must take input despite a full input queue"
    );
}

#[test]
fn typing_that_cannot_be_sent_any_more_is_not_lost_silently() {
    let mut f = ShellFixture::new();
    let slow = remote("slow");
    let mouse = ClientMessage::Mouse(MouseEvent {
        kind: MouseEventKind::Moved,
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    });

    // Local is on screen; stale mouse move for another endpoint causes no warning.
    f.shell.held_input.keep(&mouse, &slow);
    f.tick().unwrap();
    assert!(f.shell.dock.warning.is_none());

    // Stale typing for another endpoint triggers a warning once.
    f.shell.held_input.keep(&typed('a'), &slow);
    f.tick().unwrap();
    assert_eq!(
        f.shell.dock.warning.as_deref(),
        Some("unsent typing was dropped")
    );
    f.shell.dock.warning = None;
    f.tick().unwrap();
    assert!(f.shell.dock.warning.is_none(), "reported once");

    // Appends to an existing disconnect reason rather than replacing it.
    f.shell.dock.warning = Some("active machine connection lost".into());
    f.shell.held_input.keep(&typed('b'), &slow);
    f.tick().unwrap();
    assert_eq!(
        f.shell.dock.warning.as_deref(),
        Some("active machine connection lost; unsent typing was dropped")
    );
}

#[test]
fn committing_surface_switch_preserves_unrelated_machine_popup() {
    let mut f = ShellFixture::new();
    f.add_online_machine("a", None, None);
    f.add_online_machine("b", None, None);
    f.shell.dock.rect = Some(dock_rect());

    // A pending switch to `a` completes while an unrelated confirmation/error
    // popup for `b` is open. Selector/form state must close, but the popup must
    // remain intact and stay painted over the committed surface.
    f.shell.candidate = Some(SurfaceCandidate {
        ticket: 1,
        endpoint: remote("a"),
        welcomed: true,
        ready: true,
        shell_dock: None,
        boot_id: Some(1),
        deadline: f.now + SURFACE_PREPARE_TIMEOUT,
    });
    f.shell.dock.selector_open = true;
    f.shell.dock.machine_popup = Some(MachinePopup::Confirm {
        machine_id: "b".into(),
        label: "b".into(),
        rect: None,
        confirm_rect: None,
        cancel_rect: None,
        removing: false,
        error: Some("remove failed".into()),
    });

    f.clear_output();
    f.remote(
        "a",
        "default",
        ServerMessage::PreparedFrame {
            ticket: 1,
            frame: empty_frame(80, 24),
        },
    )
    .unwrap();
    assert!(
        String::from_utf8_lossy(f.output_bytes()).contains("a=d,d=i,i=10000,q=2"),
        "candidate frame must hide graphics placements beneath preserved machine_popup before dock repaint"
    );
    f.tick().unwrap();

    assert_eq!(*f.endpoint(), remote("a"));
    assert!(f.shell.candidate.is_none());
    assert!(!f.shell.dock.selector_open);
    assert!(f.shell.dock.machine_form.is_none());
    assert!(f.shell.dock.overlay_open());
    assert!(matches!(
        &f.shell.dock.machine_popup,
        Some(MachinePopup::Confirm {
            machine_id,
            removing: false,
            error: Some(message),
            ..
        }) if machine_id == "b" && message == "remove failed"
    ));
    assert!(
        f.output_plain_text().contains("remove failed"),
        "preserved machine_popup error must be painted over the switched surface"
    );
}

#[test]
fn rejecting_disabled_machine_marks_dock_dirty_and_schedules_paint_dock() {
    let mut f = ShellFixture::new();
    f.add_online_machine("parked", None, None);
    f.shell.machines.get_mut("parked").unwrap().runtime.state = MachineState::Disabled;
    f.shell.dock.rect = Some(dock_rect());
    f.shell.dock.hits = vec![(DockHit::Machine("parked".into()), Rect::new(0, 4, 24, 1))];
    // Pre-establish hover on the clicked row so claim_pointer_navigation does
    // not already dirty the dock before the disabled-machine branch runs.
    f.shell.dock.hover = Some(DockHit::Machine("parked".into()));
    f.shell.dock.navigation = None;
    f.shell.dock.dirty = false;
    f.clear_output();

    f.input(ClientMessage::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 8,
        row: 4,
        modifiers: KeyModifiers::NONE,
    }))
    .unwrap();

    assert_eq!(*f.endpoint(), Endpoint::Local);
    assert!(f.shell.candidate.is_none());
    assert!(f.shell.pending_endpoint.is_none());
    assert_eq!(f.shell.dock.warning.as_deref(), Some("parked is disabled"));
    assert!(f.shell.dock.dirty);

    let commands = f.shell.tick(f.now, &mut f.transport, &mut f.env).unwrap();
    assert!(
        commands
            .iter()
            .any(|command| matches!(command, ShellCommand::PaintDock)),
        "rejecting a disabled machine must schedule PaintDock on settle"
    );
    f.paint_dock().unwrap();
    assert!(
        f.output_plain_text().contains("parked is disabled"),
        "PaintDock must render the disabled-machine warning"
    );
}
