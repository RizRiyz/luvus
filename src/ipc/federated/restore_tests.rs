//! Resize/recovery races use actual client routing, wire requests, and paint output.
use super::test_support::ClientHarness;
use super::*;
use ratatui::layout::Size;

fn assert_activated(h: &mut ClientHarness) {
    assert!(matches!(h.wire(), ClientMessage::TerminalColors(None)));
    assert!(matches!(
        h.wire(),
        ClientMessage::HostGraphics { supported: false }
    ));
    assert!(matches!(
        h.wire(),
        ClientMessage::SurfaceInterest(SurfaceInterest::Active)
    ));
}

fn frame(cols: u16, rows: u16) -> protocol::FrameData {
    let mut f = protocol::frame_from_buffer(
        &ratatui::buffer::Buffer::empty(Rect::new(0, 0, cols, rows)),
        Some((3, 4)),
        true,
        protocol::HostCursorStyle::default(),
    );
    f.graphics = b"\x1b_Ga=t,i=10000;AAAA\x1b\\\x1b_Ga=p,i=10000,p=1;\x1b\\".to_vec();
    f
}

#[test]
fn restore_resize_replaces_enqueued_ticket_and_timeout_restores_only_active_input() {
    let _env = crate::persist::test_env("modal-resize-replay");
    let mut h = ClientHarness::new();
    h.open_selector();
    h.paint_dock().unwrap();
    h.close_selector().unwrap();
    let ticket = h.candidate.as_ref().unwrap().ticket;
    let deadline = h.candidate.as_ref().unwrap().deadline;
    assert!(
        matches!(h.wire(),ClientMessage::PrepareSurface{ticket:t,cols:80,rows:24} if t==ticket)
    );
    // The first full frame is already enqueued, but physical size changed before
    // the input resize event was dequeued. Reject AND request a new ticket.
    h.terminal.backend_mut().size = Some(Size::new(70, 22));
    let before = h.terminal.backend_mut().bytes.clone();
    h.surface(
        Endpoint::Local,
        ServerMessage::PreparedFrame {
            ticket,
            frame: frame(80, 24),
        },
    )
    .unwrap();
    assert_eq!(h.terminal.backend_mut().bytes, before);
    let refreshed = h.candidate.as_ref().unwrap().ticket;
    assert_ne!(refreshed, ticket);
    assert!(
        matches!(h.wire(),ClientMessage::PrepareSurface{ticket:t,cols:70,rows:22} if t==refreshed)
    );
    // The queued Resize now matches the viewport already re-ticketed by the
    // old PreparedFrame, but still carries a new font/scale pixel pair.
    for pixels in [(12, 24), (15, 30)] {
        assert!(h
            .input(&ClientMessage::Resize {
                cols: 70,
                rows: 22,
                cell_width_px: pixels.0,
                cell_height_px: pixels.1
            })
            .unwrap());
        assert!(
            matches!(h.wire(), ClientMessage::CellPixels { cell_width_px,cell_height_px } if (cell_width_px,cell_height_px)==pixels)
        );
        assert_eq!(h.candidate.as_ref().unwrap().ticket, refreshed);
        assert_eq!(h.candidate.as_ref().unwrap().deadline, deadline);
        assert_eq!(
            h.terminal.backend_mut().bytes,
            before,
            "pixel metadata cannot paint old frames"
        );
    }
    // The very next wire command is the following resize's CellPixels (below),
    // proving the two same-size updates emitted no extra ticket or Resize.
    // Subsequent resize events each consume routing and issue exactly one new
    // PrepareSurface (not an ordinary Resize after a ticket).
    let mut old = vec![(ticket, 80, 24), (refreshed, 70, 22)];
    for (cols, rows) in [(60, 20), (50, 18)] {
        h.terminal.backend_mut().size = Some(Size::new(cols, rows));
        assert!(h
            .input(&ClientMessage::Resize {
                cols,
                rows,
                cell_width_px: 10,
                cell_height_px: 10
            })
            .unwrap());
        let p = h.candidate.as_ref().unwrap();
        assert_eq!(p.deadline, deadline);
        let ticket = p.ticket;
        assert!(matches!(
            h.wire(),
            ClientMessage::CellPixels {
                cell_width_px: 10,
                cell_height_px: 10
            }
        ));
        assert!(
            matches!(h.wire(),ClientMessage::PrepareSurface{ticket:t,cols:c,rows:r} if t==ticket && c==cols && r==rows)
        );
        old.push((ticket, cols, rows));
    }
    let current = h.candidate.as_ref().unwrap().ticket;
    for (old_ticket, cols, rows) in old.into_iter().filter(|(t, _, _)| *t != current) {
        h.surface(
            Endpoint::Local,
            ServerMessage::PreparedFrame {
                ticket: old_ticket,
                frame: frame(cols, rows),
            },
        )
        .unwrap();
    }
    assert_eq!(h.terminal.backend_mut().bytes, before);
    // A forged boot on an otherwise exact ticket never paints.
    h.candidate.as_mut().unwrap().boot_id = Some(9);
    h.surface(
        Endpoint::Local,
        ServerMessage::PreparedFrame {
            ticket: current,
            frame: frame(50, 18),
        },
    )
    .unwrap();
    assert_eq!(h.terminal.backend_mut().bytes, before);
    h.candidate.as_mut().unwrap().boot_id = None;
    h.surface(
        Endpoint::Local,
        ServerMessage::PreparedFrame {
            ticket: current,
            frame: frame(50, 18),
        },
    )
    .unwrap();
    assert!(h.candidate.is_none());
    assert!(!h.dock.modal_restore.blocked());
    assert_eq!(h.active, Endpoint::Local);
    assert_eq!(h.cursor, Some((3, 4)));
    assert_activated(&mut h);
    // Same-endpoint restore timeout reclaims Active, not Suspended; queued
    // ordinary frames and old tickets remain visually fenced afterward.
    h.restore((50, 18)).unwrap();
    let failed = h.candidate.as_ref().unwrap().ticket;
    assert!(matches!(h.wire(), ClientMessage::PrepareSurface { .. }));
    h.candidate.as_mut().unwrap().deadline = Instant::now();
    assert!(h.expire().unwrap());
    assert!(matches!(
        h.wire(),
        ClientMessage::SurfaceInterest(SurfaceInterest::Active)
    ));
    assert!(h.candidate.is_none());
    assert!(h.dock.modal_restore.blocked());
    let before = h.terminal.backend_mut().bytes.clone();
    for message in [
        ServerMessage::Frame(frame(50, 18)),
        ServerMessage::PreparedFrame {
            ticket: failed,
            frame: frame(50, 18),
        },
    ] {
        h.surface(Endpoint::Local, message).unwrap();
    }
    assert_eq!(h.terminal.backend_mut().bytes, before);
    // An explicit resize at the same size retries a failed restore, while an
    // already-pending duplicate is consumed without invalidating its ticket.
    let resize = ClientMessage::Resize {
        cols: 50,
        rows: 18,
        cell_width_px: 10,
        cell_height_px: 10,
    };
    assert!(h.input(&resize).unwrap());
    assert!(matches!(h.wire(), ClientMessage::CellPixels { .. }));
    let retry = h.candidate.as_ref().unwrap().ticket;
    assert!(matches!(h.wire(),ClientMessage::PrepareSurface{ticket,..} if ticket==retry));
    assert!(h.input(&resize).unwrap());
    assert_eq!(h.candidate.as_ref().unwrap().ticket, retry);
    assert!(matches!(
        h.wire(),
        ClientMessage::CellPixels {
            cell_width_px: 10,
            cell_height_px: 10
        }
    ));
    h.surface(
        Endpoint::Local,
        ServerMessage::PreparedFrame {
            ticket: retry,
            frame: frame(50, 18),
        },
    )
    .unwrap();
    assert!(!h.dock.modal_restore.blocked());
    assert!(h.candidate.is_none());
    assert_activated(&mut h);
    // A normal switch toward Local times out while Remote remains h.active:
    // only the failed Local h.candidate is suspended, never activated or painted.
    let active_remote = Endpoint::Remote {
        machine_id: "current".into(),
        session: "review".into(),
    };
    h.candidate = Some(SurfaceCandidate {
        ticket: 999,
        endpoint: Endpoint::Local,
        welcomed: true,
        ready: true,
        shell_dock: None,
        boot_id: None,
        deadline: Instant::now(),
    });
    assert!(h.expire_for(active_remote.clone()).unwrap());
    assert!(matches!(
        h.wire(),
        ClientMessage::SurfaceInterest(SurfaceInterest::Suspended)
    ));
    assert!(h.candidate.is_none());
    assert_eq!(
        active_remote,
        Endpoint::Remote {
            machine_id: "current".into(),
            session: "review".into()
        }
    );
}

#[test]
fn preparation_failure_rolls_back_input_without_activating_switch_destination() {
    let mut dock = DockState::default();
    let active = Endpoint::Local;
    let make = |endpoint| {
        Some(SurfaceCandidate {
            ticket: 1,
            endpoint,
            welcomed: true,
            ready: true,
            shell_dock: None,
            boot_id: None,
            deadline: Instant::now(),
        })
    };
    let mut candidate = make(active.clone());
    let mut sent = Vec::new();
    cancel_preparation(&mut candidate, &active, &mut dock, |e, i| {
        sent.push((e.clone(), i));
        Ok(())
    })
    .unwrap();
    assert_eq!(sent, vec![(active.clone(), SurfaceInterest::Active)]);
    assert!(dock.modal_restore.blocked());
    let remote = Endpoint::Remote {
        machine_id: "requested".into(),
        session: "review".into(),
    };
    dock.modal_restore.complete();
    candidate = make(remote.clone());
    sent.clear();
    cancel_preparation(&mut candidate, &active, &mut dock, |e, i| {
        sent.push((e.clone(), i));
        Ok(())
    })
    .unwrap();
    assert_eq!(sent, vec![(remote, SurfaceInterest::Suspended)]);
    assert!(!dock.modal_restore.blocked());
    assert_eq!(active, Endpoint::Local);
    candidate = make(active.clone());
    assert!(
        cancel_preparation(&mut candidate, &active, &mut dock, |_, _| Err(anyhow!(
            "closed control"
        )))
        .is_err()
    );
    assert!(candidate.is_none());
    assert!(dock.modal_restore.blocked());
    // A transient control-queue failure may reject PrepareSurface but accept
    // Active rollback; keep input and the visual fence, with no destination switch.
    let mut calls = Vec::new();
    assert!(modal_restore_with_send(
        &mut dock,
        &active,
        &mut candidate,
        None,
        (80, 24),
        |message| {
            match message {
                ClientMessage::PrepareSurface { .. } => {
                    calls.push("prepare");
                    Err(anyhow!("queue full"))
                }
                ClientMessage::SurfaceInterest(SurfaceInterest::Active) => {
                    calls.push("active");
                    Ok(())
                }
                _ => panic!("unexpected recovery command"),
            }
        }
    )
    .is_ok());
    assert_eq!(calls, vec!["prepare", "active"]);
    assert!(candidate.is_none());
    candidate = make(active.clone());
    calls.clear();
    assert!(
        !forward_restore_pixels(&mut dock, &active, &mut candidate, (12, 24), |message| {
            match message {
                ClientMessage::CellPixels {
                    cell_width_px: 12,
                    cell_height_px: 24,
                } => {
                    calls.push("pixels");
                    Err(anyhow!("queue full"))
                }
                ClientMessage::SurfaceInterest(SurfaceInterest::Active) => {
                    calls.push("active");
                    Ok(())
                }
                _ => panic!("pixel failure must not prepare or resize"),
            }
        })
        .unwrap()
    );
    assert_eq!(calls, vec!["pixels", "active"]);
    assert!(candidate.is_none());
    assert!(dock.modal_restore.blocked());
    candidate = make(active.clone());
    assert!(
        forward_restore_pixels(&mut dock, &active, &mut candidate, (12, 24), |_| Err(
            anyhow!("closed transport")
        ))
        .is_err()
    );
    assert!(candidate.is_none());
    assert!(dock.modal_restore.blocked());
    assert!(
        modal_restore_with_send(&mut dock, &active, &mut candidate, None, (80, 24), |_| Err(
            anyhow!("closed transport")
        ))
        .is_err()
    );
    assert!(candidate.is_none());
    assert!(dock.modal_restore.blocked());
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

#[test]
fn typing_during_a_restore_arrives_in_order_once_the_surface_is_active() {
    let _env = crate::persist::test_env("restore-held-typing");
    let mut h = ClientHarness::new();
    h.open_selector();
    h.paint_dock().unwrap();
    h.close_selector().unwrap();
    let ticket = h.candidate.as_ref().unwrap().ticket;
    assert!(matches!(h.wire(), ClientMessage::PrepareSurface { .. }));

    let mut held = HeldInput::default();
    let mut route = |h: &ClientHarness, message: &ClientMessage| {
        held.route(&Endpoint::Local, message, &h.active, h.candidate.as_ref())
    };
    assert_eq!(route(&h, &typed('l')), InputRoute::Held);
    let paste = ClientMessage::Paste("s -l".into());
    assert_eq!(route(&h, &paste), InputRoute::Held);
    let click = ClientMessage::Mouse(ratatui::crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(
        route(&h, &click),
        InputRoute::Send,
        "a click aimed at the old screen is not kept"
    );

    let mut sent = Vec::new();
    held.deliver(&h.active, h.candidate.as_ref(), Instant::now(), |message| {
        sent.push(message.clone());
        Ok(())
    })
    .unwrap();
    assert!(sent.is_empty(), "the server still discards input");
    h.surface(
        Endpoint::Local,
        ServerMessage::PreparedFrame {
            ticket,
            frame: frame(80, 24),
        },
    )
    .unwrap();
    assert_activated(&mut h);
    held.deliver(&h.active, h.candidate.as_ref(), Instant::now(), |message| {
        sent.push(message.clone());
        Ok(())
    })
    .unwrap();
    assert!(matches!(
        sent.as_slice(),
        [ClientMessage::Key(key), ClientMessage::Paste(text)]
            if key.code == KeyCode::Char('l') && text == "s -l"
    ));
    assert_eq!(
        held.route(
            &Endpoint::Local,
            &typed('x'),
            &h.active,
            h.candidate.as_ref()
        ),
        InputRoute::Send,
        "typing goes straight through again"
    );
}

#[test]
fn held_typing_never_reaches_another_machine() {
    let preparing = |endpoint: Endpoint| {
        Some(SurfaceCandidate {
            ticket: 1,
            endpoint,
            welcomed: true,
            ready: true,
            shell_dock: None,
            boot_id: None,
            deadline: Instant::now(),
        })
    };
    let (box_a, box_b) = (remote("a"), remote("b"));
    let mut held = HeldInput::default();
    // Switching away leaves the active surface taking input as usual.
    let candidate = preparing(box_b.clone());
    let mut route = |to: &Endpoint, candidate: &Option<SurfaceCandidate>| {
        held.route(to, &typed('x'), &box_a, candidate.as_ref())
    };
    assert_eq!(route(&box_a, &candidate), InputRoute::Send);
    let candidate = preparing(box_a.clone());
    assert_eq!(route(&box_b, &candidate), InputRoute::Send);
    assert_eq!(route(&box_a, &candidate), InputRoute::Held);
    for active in [&box_b, &box_a] {
        held.deliver(active, None, Instant::now(), |_| {
            panic!("typed for a machine that is gone")
        })
        .unwrap();
    }

    // Nor does it join what is typed for the next one.
    assert_eq!(held.keep(&typed('a'), &box_a), InputRoute::Held);
    assert_eq!(held.keep(&typed('b'), &box_b), InputRoute::Held);
    let mut sent = Vec::new();
    held.deliver(&box_b, None, Instant::now(), |message| {
        sent.push(message.clone());
        Ok(())
    })
    .unwrap();
    assert!(matches!(sent.as_slice(), [ClientMessage::Key(key)] if key.code == KeyCode::Char('b')));
}

#[test]
fn a_full_queue_delays_input_without_dropping_or_reordering_it() {
    let active = remote("slow");
    let full = || {
        anyhow::Error::from(RemoteSendFailed {
            endpoint: remote("slow"),
            queue_full: true,
            reason: "full".into(),
        })
    };
    let mouse = |kind| {
        ClientMessage::Mouse(ratatui::crossterm::event::MouseEvent {
            kind,
            column: 1,
            row: 1,
            modifiers: KeyModifiers::NONE,
        })
    };
    let mut held = HeldInput::default();
    assert_eq!(
        held.route(&active, &typed('a'), &active, None),
        InputRoute::Send
    );
    // The direct send met a full queue. Later input waits behind it, a click
    // included: it could move the focus before the typing arrives.
    assert_eq!(held.keep(&typed('a'), &active), InputRoute::Held);
    for message in [
        typed('b'),
        mouse(MouseEventKind::Down(MouseButton::Left)),
        mouse(MouseEventKind::Moved),
        mouse(MouseEventKind::Moved),
        typed('c'),
    ] {
        assert_eq!(
            held.route(&active, &message, &active, None),
            InputRoute::Held
        );
    }

    let mut now = Instant::now();
    let mut sent = Vec::new();
    let mut attempts = 0;
    while !held.messages.is_empty() {
        // Room for two messages each time SSH catches up.
        let mut room = 2;
        held.deliver(&active, None, now, |message| {
            attempts += 1;
            if room == 0 {
                return Err(full());
            }
            room -= 1;
            sent.push(message.clone());
            Ok(())
        })
        .unwrap();
        if let Some(at) = held.retry_at {
            assert!(at > now, "the client must sleep until the retry");
            held.deliver(&active, None, now, |_| panic!("retried too early"))
                .unwrap();
            now = at;
        }
    }
    assert_eq!(attempts, 7);
    assert!(held.retry_at.is_none());
    assert!(matches!(
        sent.as_slice(),
        [
            ClientMessage::Key(a),
            ClientMessage::Key(b),
            ClientMessage::Mouse(_),
            ClientMessage::Mouse(_),
            ClientMessage::Key(c),
        ] if [a.code, b.code, c.code] == ['a', 'b', 'c'].map(KeyCode::Char)
    ));

    // Beyond the limit, new input is refused rather than sent ahead.
    for _ in 0..HeldInput::MAX_MESSAGES {
        assert_eq!(held.keep(&typed('x'), &active), InputRoute::Held);
    }
    assert_eq!(
        held.route(&active, &typed('y'), &active, None),
        InputRoute::Refused
    );
    // A connection that is really gone still reaches the usual recovery.
    let lost = held.deliver(&active, None, now, |_| {
        Err(RemoteSendFailed {
            endpoint: remote("slow"),
            queue_full: false,
            reason: "closed".into(),
        }
        .into())
    });
    assert!(lost.is_err() && held.messages.is_empty());
}

#[test]
fn a_restore_that_did_not_start_returns_to_the_local_session() {
    let _env = crate::persist::test_env("restore-not-started");
    let mut h = ClientHarness::new();
    h.after_restore_request(Ok(())).unwrap();
    assert!(
        h.candidate.is_none(),
        "the local session is already on screen"
    );

    h.active = remote("box");
    h.after_restore_request(Ok(())).unwrap();
    assert_eq!(h.candidate.as_ref().unwrap().endpoint, Endpoint::Local);
    assert!(matches!(
        h.wire(),
        ClientMessage::SurfaceInterest(SurfaceInterest::Prepared)
    ));
    assert!(matches!(h.wire(), ClientMessage::PrepareSurface { .. }));
}

#[test]
fn a_switch_that_fails_in_the_selector_still_says_why_after_it_closes() {
    let _env = crate::persist::test_env("restore-warning-selector");
    let mut h = ClientHarness::new();
    h.open_selector();
    h.paint_dock().unwrap();
    let error = h.send_to(&remote("lost"), &typed('x')).unwrap_err();
    h.recover(error).unwrap();
    assert!(h.candidate.is_none(), "the open selector restores on close");
    h.close_selector().unwrap();
    assert!(matches!(h.wire(), ClientMessage::PrepareSurface { .. }));
    let ticket = h.candidate.as_ref().unwrap().ticket;
    h.surface(
        Endpoint::Local,
        ServerMessage::PreparedFrame {
            ticket,
            frame: frame(80, 24),
        },
    )
    .unwrap();
    assert_activated(&mut h);
    assert!(h.dock.warning.is_some());
}

#[test]
fn a_machine_that_takes_no_messages_does_not_end_the_client() {
    let _env = crate::persist::test_env("remote-send-failure");
    let mut h = ClientHarness::new();
    let lost = remote("lost");
    let failed = |h: &ClientHarness| h.send_to(&lost, &typed('x')).unwrap_err();

    // It was only the target of a switch: stay here and repaint.
    let error = failed(&h);
    h.candidate = Some(SurfaceCandidate {
        ticket: 1,
        endpoint: lost.clone(),
        welcomed: true,
        ready: true,
        shell_dock: None,
        boot_id: None,
        deadline: Instant::now(),
    });
    h.recover(error).unwrap();
    assert_eq!(h.active, Endpoint::Local);
    assert_eq!(h.candidate.as_ref().unwrap().endpoint, Endpoint::Local);
    assert!(matches!(h.wire(), ClientMessage::PrepareSurface { .. }));
    let ticket = h.candidate.as_ref().unwrap().ticket;
    h.surface(
        Endpoint::Local,
        ServerMessage::PreparedFrame {
            ticket,
            frame: frame(80, 24),
        },
    )
    .unwrap();
    assert_activated(&mut h);
    assert!(
        h.dock.warning.is_some(),
        "the repaint must not hide why the switch failed"
    );

    // It was on screen: return to the local session.
    h.active = lost.clone();
    h.candidate = None;
    let error = failed(&h);
    h.recover(error).unwrap();
    assert_eq!(h.candidate.as_ref().unwrap().endpoint, Endpoint::Local);
    assert!(matches!(
        h.wire(),
        ClientMessage::SurfaceInterest(SurfaceInterest::Prepared)
    ));
    assert!(matches!(h.wire(), ClientMessage::PrepareSurface { .. }));

    assert!(
        h.recover(anyhow!("local socket closed")).is_err(),
        "losing the local server still ends the client"
    );
}

#[test]
fn an_open_selector_does_not_time_out_the_restore_beneath_it() {
    let _env = crate::persist::test_env("restore-under-selector");
    let mut h = ClientHarness::new();
    h.open_selector();
    h.paint_dock().unwrap();
    h.close_selector().unwrap();
    h.open_selector();
    h.candidate.as_mut().unwrap().deadline = Instant::now();
    assert!(!h.expire().unwrap());
    assert!(h.candidate.as_ref().unwrap().deadline > Instant::now());
    // Closing it again starts a full wait of its own.
    h.candidate.as_mut().unwrap().deadline = Instant::now();
    h.close_selector().unwrap();
    assert!(!h.expire().unwrap());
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
        chrome: DockState::default().form_theme,
    }
}

/// Put one workspace row on screen for the active session and click it.
fn click_workspace(h: &mut ClientHarness, hit: DockHit) {
    h.dock.rect = Some(dock_rect());
    h.dock.hits = vec![(hit, Rect::new(0, 4, 24, 1))];
    let click = ClientMessage::Mouse(ratatui::crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 8,
        row: 4,
        modifiers: KeyModifiers::NONE,
    });
    assert!(h.input(&click).unwrap(), "the dock owns its own rows");
}

fn workspace(id: &str) -> protocol::ShellWorkspace {
    protocol::ShellWorkspace {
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

fn machine(id: &str) -> MachineRuntime {
    let mut machine = new_machine_runtime(MachineProfile::new(id.into(), id.into()));
    machine.selected_session = "default".into();
    machine
}

#[test]
fn a_workspace_click_during_a_restore_waits_for_the_typing_before_it() {
    let _env = crate::persist::test_env("restore-click-order");
    let mut h = ClientHarness::new();
    h.dock.local_workspaces = vec![workspace("next")];
    // The client draws the workspace rows once a machine is saved.
    h.machines.insert("box".into(), machine("box"));
    h.open_selector();
    h.paint_dock().unwrap();
    h.close_selector().unwrap();
    let ticket = h.candidate.as_ref().unwrap().ticket;
    assert!(matches!(h.wire(), ClientMessage::PrepareSurface { .. }));
    let route = |h: &mut ClientHarness, ch| {
        h.held
            .route(&h.active, &typed(ch), &h.active, h.candidate.as_ref())
    };

    assert_eq!(route(&mut h, 'a'), InputRoute::Held);
    click_workspace(&mut h, DockHit::LocalWorkspace(0));
    assert_eq!(route(&mut h, 'b'), InputRoute::Held);
    h.surface(
        Endpoint::Local,
        ServerMessage::PreparedFrame {
            ticket,
            frame: frame(80, 24),
        },
    )
    .unwrap();
    // Nothing reached the server before the surface was active again.
    assert_activated(&mut h);
    h.deliver_held().unwrap();
    let sent = [h.wire(), h.wire(), h.wire()];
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
    let _env = crate::persist::test_env("slow-click-order");
    let mut h = ClientHarness::new();
    let slow = remote("slow");
    let (control, unread) = crate::machine::link::LinkControl::unread(1, 0);
    let mut machine = machine("slow");
    machine.runtime.state = MachineState::Online;
    machine.runtime.workspaces = vec![workspace("next")];
    machine.runtime.control = Some(control);
    h.machines.insert("slow".into(), machine);
    h.active = slow.clone();
    let taken = || {
        let bytes = unread.try_recv().unwrap().unwrap();
        protocol::read_message::<_, ClientMessage>(&mut bytes.as_slice()).unwrap()
    };
    let row = DockHit::RemoteWorkspace(slow.clone(), 0);

    // SSH made room again, but the typing before the click still waits.
    assert_eq!(h.held.keep(&typed('a'), &slow), InputRoute::Held);
    h.candidate = Some(SurfaceCandidate {
        ticket: 1,
        endpoint: Endpoint::Local,
        welcomed: true,
        ready: true,
        shell_dock: None,
        boot_id: None,
        deadline: Instant::now(),
    });
    click_workspace(&mut h, row.clone());
    assert!(unread.try_recv().is_err(), "the click must not go first");
    assert!(h.candidate.is_none(), "the click ends the switch away");
    click_workspace(&mut h, DockHit::AddWorkspace);
    let mut sent = Vec::new();
    while !h.held.messages.is_empty() {
        h.held.retry_at = None;
        h.deliver_held().unwrap();
        sent.push(taken());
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
        "the clicks arrive after the typing, in order"
    );

    // With nothing typed, a full queue delays the click and keeps the machine.
    h.send_to(&slow, &typed('x')).unwrap();
    click_workspace(&mut h, row);
    assert!(matches!(taken(), ClientMessage::Key(_)));
    h.deliver_held().unwrap();
    assert!(matches!(taken(), ClientMessage::ShellWorkspaceFocus { .. }));
    assert!(h.candidate.is_none() && h.dock.warning.is_none());
}

#[test]
fn a_warning_is_readable_in_the_dock_for_a_while() {
    let _env = crate::persist::test_env("dock-warning");
    let mut h = ClientHarness::new();
    h.machines.insert("box".into(), machine("box"));
    let painted = |h: &mut ClientHarness| {
        h.dock.rect = Some(dock_rect());
        h.terminal.backend_mut().bytes.clear();
        h.paint_dock().unwrap();
        let bytes = std::mem::take(&mut h.terminal.backend_mut().bytes);
        let mut text = String::new();
        let mut escape = false;
        for ch in String::from_utf8(bytes).unwrap().chars() {
            match ch {
                '\x1b' => escape = true,
                _ if escape => escape = !ch.is_ascii_alphabetic(),
                _ => text.push(ch),
            }
        }
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    assert!(!painted(&mut h).contains("not keeping up"));

    // Input is refused during a restore: its repaint must not hide that.
    h.open_selector();
    h.paint_dock().unwrap();
    h.close_selector().unwrap();
    let ticket = h.candidate.as_ref().unwrap().ticket;
    assert!(matches!(h.wire(), ClientMessage::PrepareSurface { .. }));
    for _ in 0..HeldInput::MAX_MESSAGES {
        h.held.keep(&typed('x'), &Endpoint::Local);
    }
    click_workspace(&mut h, DockHit::AddWorkspace);
    h.surface(
        Endpoint::Local,
        ServerMessage::PreparedFrame {
            ticket,
            frame: frame(80, 24),
        },
    )
    .unwrap();
    assert_activated(&mut h);
    let text = painted(&mut h);
    let warning = "session is not keeping up; input was dropped";
    assert!(text.contains(warning), "{text:?}");

    // It leaves on its own, and comes back when it happens again.
    expire_warning(&mut h.dock, Instant::now());
    assert!(!h.dock.dirty && warning_deadline(&h.dock).is_some());
    expire_warning(&mut h.dock, Instant::now() + WARNING_VISIBLE);
    assert!(h.dock.dirty && warning_deadline(&h.dock).is_none());
    assert!(!painted(&mut h).contains("not keeping up"));
    warn_input_refused(&mut h.dock);
    assert!(painted(&mut h).contains("not keeping up"));

    // One that nobody could see does not turn up with the dock later.
    warn(&mut h.dock, "active machine connection lost");
    h.dock.rect = None;
    h.paint_dock().unwrap();
    expire_warning(&mut h.dock, Instant::now() + WARNING_VISIBLE);
    assert!(!painted(&mut h).contains("connection lost"));
}

fn pending(endpoint: Endpoint) -> SurfaceCandidate {
    SurfaceCandidate {
        ticket: 1,
        endpoint,
        welcomed: true,
        ready: true,
        shell_dock: None,
        boot_id: None,
        deadline: Instant::now() + SURFACE_PREPARE_TIMEOUT,
    }
}

#[test]
fn a_click_that_ends_a_switch_repaints_the_session_it_stays_on() {
    let _env = crate::persist::test_env("click-ends-switch");
    let mut h = ClientHarness::new();
    let slow = remote("slow");
    let (control, unread) = crate::machine::link::LinkControl::unread(1, 0);
    let mut machine = machine("slow");
    machine.runtime.state = MachineState::Online;
    machine.runtime.workspaces = vec![workspace("next")];
    machine.runtime.control = Some(control);
    h.machines.insert("slow".into(), machine);
    h.active = slow.clone();
    let taken = || {
        let bytes = unread.try_recv().unwrap().unwrap();
        protocol::read_message::<_, ClientMessage>(&mut bytes.as_slice()).unwrap()
    };

    // Choosing another session interrupted this one's repaint, with typing held.
    h.dock.modal_restore.cancel(true);
    h.held.keep(&typed('a'), &slow);
    h.candidate = Some(pending(Endpoint::Local));
    click_workspace(&mut h, DockHit::RemoteWorkspace(slow.clone(), 0));
    assert!(h.candidate.is_none() && h.dock.modal_restore.blocked());

    // The queue takes one message at a time. A full one delays the repaint and
    // must not send the user back to the local session.
    h.deliver_held().unwrap();
    h.resume(Instant::now()).unwrap();
    assert!(h.candidate.is_none(), "no room to ask yet");
    assert!(matches!(taken(), ClientMessage::Key(_)));
    h.held.retry_at = None;
    h.deliver_held().unwrap();
    h.resume(Instant::now() + HeldInput::RETRY).unwrap();
    assert!(h.candidate.is_none(), "still no room to ask");
    assert!(matches!(taken(), ClientMessage::ShellWorkspaceFocus { .. }));
    h.resume(Instant::now()).unwrap();
    assert!(h.candidate.is_none(), "it does not retry in a tight loop");
    h.resume(Instant::now() + HeldInput::RETRY).unwrap();
    assert!(matches!(taken(), ClientMessage::PrepareSurface { .. }));
    assert_eq!(h.candidate.as_ref().unwrap().endpoint, slow);
    assert!(!h.dock.modal_restore.blocked());
    assert!(h.dock.restore_at.is_none() && h.dock.warning.is_none());
}

#[test]
fn a_lost_connection_says_so_and_leaves_no_frozen_screen() {
    let _env = crate::persist::test_env("disconnect-warning");
    let mut h = ClientHarness::new();
    let slow = remote("slow");
    h.machines.insert("slow".into(), machine("slow"));

    // It was only the target of a switch: repaint where the user stays.
    h.dock.modal_restore.cancel(true);
    h.candidate = Some(pending(slow.clone()));
    h.disconnect("slow");
    let lost_target = "machine connection lost while switching";
    assert_eq!(h.dock.warning.as_deref(), Some(lost_target));
    h.resume(Instant::now()).unwrap();
    let ticket = h.candidate.as_ref().unwrap().ticket;
    assert!(matches!(h.wire(), ClientMessage::PrepareSurface { .. }));
    h.surface(
        Endpoint::Local,
        ServerMessage::PreparedFrame {
            ticket,
            frame: frame(80, 24),
        },
    )
    .unwrap();
    assert_activated(&mut h);
    assert!(!h.dock.modal_restore.blocked());
    assert_eq!(h.dock.warning.as_deref(), Some(lost_target));

    // It was on screen: say why the local session comes back.
    h.dock.warning = None;
    h.active = slow.clone();
    h.disconnect("slow");
    assert_eq!(h.candidate.as_ref().unwrap().endpoint, Endpoint::Local);
    let lost = "active machine connection lost";
    assert_eq!(h.dock.warning.as_deref(), Some(lost));
    assert!(h.dock.keep_warning, "the local frame must not hide it");

    // A machine that already said why it stopped keeps that reason.
    warn(&mut h.dock, "remote session stopped");
    h.disconnect("slow");
    assert_eq!(h.dock.warning.as_deref(), Some("remote session stopped"));
}

#[test]
fn the_wheel_reaches_the_last_workspace_beside_a_warning() {
    let _env = crate::persist::test_env("warning-wheel");
    let mut h = ClientHarness::new();
    h.machines.insert("box".into(), machine("box"));
    h.dock.local_workspaces = (0..40)
        .map(|index| protocol::ShellWorkspace {
            index,
            ..workspace(&format!("w{index}"))
        })
        .collect();
    let last = |h: &mut ClientHarness| {
        for _ in 0..40 {
            h.dock.rect = Some(dock_rect());
            let wheel = ClientMessage::Mouse(ratatui::crossterm::event::MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 8,
                row: 6,
                modifiers: KeyModifiers::NONE,
            });
            assert!(h.input(&wheel).unwrap());
            h.paint_dock().unwrap();
        }
        let rows = visible_dock_rows(&h.machines, &h.active, &h.dock);
        dock_max_scroll(&rows, h.dock.list_height, false) == h.dock.scroll
    };
    h.dock.rect = Some(dock_rect());
    h.paint_dock().unwrap();
    assert!(last(&mut h));
    let (scroll, height) = (h.dock.scroll, h.dock.list_height);
    warn(&mut h.dock, "session is not keeping up; input was dropped");
    assert!(
        last(&mut h),
        "the rows the warning covers can be scrolled to"
    );
    assert!(h.dock.list_height < height && h.dock.scroll > scroll);
}

/// An online machine on a link with this much room, and its SSH side.
fn online(
    h: &mut ClientHarness,
    id: &str,
    input: usize,
    control: usize,
) -> crate::machine::link::Unread {
    let (control, unread) = crate::machine::link::LinkControl::unread(input, control);
    let mut machine = machine(id);
    machine.runtime.state = MachineState::Online;
    machine.runtime.control = Some(control);
    h.machines.insert(id.into(), machine);
    unread
}

fn take(unread: &crate::machine::link::Unread) -> ClientMessage {
    let bytes = unread.try_recv().unwrap().unwrap();
    protocol::read_message::<_, ClientMessage>(&mut bytes.as_slice()).unwrap()
}

#[test]
fn a_machine_that_comes_online_does_not_cost_the_typing_before_the_switch() {
    let _env = crate::persist::test_env("pending-switch-typing");
    let mut h = ClientHarness::new();
    let here = online(&mut h, "here", 2, 8);
    let there = online(&mut h, "there", 2, 8);
    h.active = remote("here");
    h.restore((80, 24)).unwrap();
    assert!(matches!(take(&here), ClientMessage::PrepareSurface { .. }));
    for ch in ['a', 'b', 'c'] {
        h.held.keep(&typed(ch), &remote("here"));
    }

    // SSH is behind too: mouse movement filled what input may use. The session
    // still hears that it takes input again, and stays on screen.
    let mouse = ClientMessage::Mouse(ratatui::crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    });
    for _ in 0..2 {
        h.send_to(&remote("here"), &mouse).unwrap();
    }
    h.open_pending(remote("there")).unwrap();
    assert!(h.candidate.is_none() && h.dock.warning.is_none());

    // The switch waits until every key is on its way, and nothing sleeps
    // through that.
    let mut sent = Vec::new();
    while !h.held.messages.is_empty() {
        assert!(h.held.retry_at.is_some() && h.waits_to_open());
        assert!(there.try_recv().is_err(), "the switch must not start yet");
        while let Ok(bytes) = here.try_recv() {
            sent.push(
                protocol::read_message::<_, ClientMessage>(&mut bytes.unwrap().as_slice()).unwrap(),
            );
        }
        h.held.retry_at = None;
        assert!(!h.deliver_held().unwrap());
        if !h.held.messages.is_empty() {
            h.open_pending(remote("there")).unwrap();
        }
    }
    while let Ok(bytes) = here.try_recv() {
        sent.push(
            protocol::read_message::<_, ClientMessage>(&mut bytes.unwrap().as_slice()).unwrap(),
        );
    }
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

    // A test host may have no terminal to size the target with. Either way the
    // machine now hears about the switch.
    let _ = h.open_pending(remote("there"));
    assert!(h.held.retry_at.is_none(), "nothing holds the switch back");
    assert!(crossterm::terminal::size().is_err() || there.try_recv().is_ok());
}

#[test]
fn a_restore_is_kept_until_the_session_can_be_told_it_ended() {
    let _env = crate::persist::test_env("restore-kept");
    let mut h = ClientHarness::new();
    let here = online(&mut h, "here", 1, 0);
    let there = online(&mut h, "there", 1, 8);
    h.active = remote("here");
    // The request to restore takes all the room there is.
    h.restore((80, 24)).unwrap();
    let ticket = h.candidate.as_ref().unwrap().ticket;
    h.held.keep(&typed('a'), &remote("here"));

    h.open_pending(remote("there")).unwrap();
    assert_eq!(h.candidate.as_ref().unwrap().ticket, ticket);
    assert!(h.dock.warning.is_none(), "it is behind, not disconnected");
    assert!(h.held.retry_at.is_some_and(|at| at > Instant::now()));
    assert!(matches!(take(&here), ClientMessage::PrepareSurface { .. }));

    h.open_pending(remote("there")).unwrap();
    assert!(h.candidate.is_none() && h.waits_to_open());
    assert!(matches!(
        take(&here),
        ClientMessage::SurfaceInterest(SurfaceInterest::Active)
    ));
    h.held.retry_at = None;
    assert!(!h.deliver_held().unwrap());
    assert!(matches!(take(&here), ClientMessage::Key(_)));
    assert!(there.try_recv().is_err());
}

#[test]
fn a_finished_switch_completes_on_a_machine_whose_input_queue_is_full() {
    let _env = crate::persist::test_env("full-queue-commit");
    let mut h = ClientHarness::new();
    let slow = remote("slow");
    let ssh = online(&mut h, "slow", 1, 8);
    h.candidate = Some(pending(slow.clone()));
    h.send_to(&slow, &typed('x')).unwrap();
    h.surface(
        slow.clone(),
        ServerMessage::PreparedFrame {
            ticket: 1,
            frame: frame(80, 24),
        },
    )
    .unwrap();
    assert_eq!(h.active, slow);
    assert!(h.candidate.is_none() && h.dock.warning.is_none());
    assert!(matches!(take(&ssh), ClientMessage::Key(_)));
    let activated = std::iter::from_fn(|| ssh.try_recv().ok()).any(|bytes| {
        matches!(
            protocol::read_message::<_, ClientMessage>(&mut bytes.unwrap().as_slice()).unwrap(),
            ClientMessage::SurfaceInterest(SurfaceInterest::Active)
        )
    });
    assert!(activated, "the machine must take input");
}

#[test]
fn typing_that_cannot_be_sent_any_more_is_not_lost_silently() {
    let _env = crate::persist::test_env("dropped-typing");
    let mut h = ClientHarness::new();
    let slow = remote("slow");
    let mouse = ClientMessage::Mouse(ratatui::crossterm::event::MouseEvent {
        kind: MouseEventKind::Moved,
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    });
    // The local session is on screen by now.
    h.held.keep(&mouse, &slow);
    assert!(
        !h.deliver_held().unwrap(),
        "movement is not worth a warning"
    );
    h.held.keep(&typed('a'), &slow);
    assert!(h.deliver_held().unwrap());
    assert!(!h.deliver_held().unwrap(), "it is reported once");

    let dropped = "unsent typing was dropped";
    warn_typing_dropped(&mut h.dock);
    assert_eq!(h.dock.warning.as_deref(), Some(dropped));
    h.dock.warning = Some("active machine connection lost".into());
    warn_typing_dropped(&mut h.dock);
    let both = format!("active machine connection lost; {dropped}");
    assert_eq!(h.dock.warning.as_deref(), Some(both.as_str()));
}
