use super::*;

#[test]
fn backend_create_restore_policy_requires_a_boolean() {
    let _env = crate::persist::test_env("backend-create-restore-type");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let (reply, response) = std::sync::mpsc::channel();
    app.start_backend_create(ApiRequest {
        id: "create-restore-type".into(),
        method: "terminal.backend.create".into(),
        params: json!({
            "cwd": std::env::current_dir().unwrap(),
            "placement": {"kind": "workspace"},
            "focus": false,
            "restore": "false",
        }),
        reply,
    });

    let response: Value = serde_json::from_str(
        &response
            .recv_timeout(Duration::from_secs(2))
            .expect("invalid request replies synchronously"),
    )
    .unwrap();
    assert_eq!(response["error"]["code"], "invalid_params");
    assert_eq!(response["error"]["dispatch"], "not_started");
}

#[cfg(unix)]
#[test]
fn backend_worker_uses_current_geometry_and_kitty_setting_before_app_accept() {
    let _env = crate::persist::test_env("backend-current-geometry");
    for (old, enabled) in [((0, 0), true), ((20, 20), true), ((0, 0), false)] {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.config.kitty_graphics = enabled;
        app.refresh_host_draw();
        app.set_client_cell_pixels(old.0, old.1);
        let (reply, _response) = std::sync::mpsc::channel();
        let payload = format!("{}=", "A".repeat(1067));
        // A second upload is gated by input so the live worker can observe
        // a setting flip without ever being inserted into app.panes.
        let script = format!(
            "printf '\\033_Ga=T,f=32,s=20,v=10,i=5,q=2;{payload}\\033\\\\A'; read -r line; printf '\\033[H\\033_Ga=T,f=32,s=20,v=10,i=6,q=2;{payload}\\033\\\\B'; sleep 10"
        );
        app.start_backend_create(ApiRequest {
            id: "geometry-race".into(),
            method: "terminal.backend.create".into(),
            params: json!({"cwd":std::env::current_dir().unwrap(),
                "placement":{"kind":"workspace"}, "focus":false,
                "command":["/bin/sh", "-c", script]}),
            reply,
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if matches!(event, AppEvent::BackendCreatePreflight { .. }) {
                // Worker captured its source already and is blocked here.
                app.set_client_cell_pixels(10, 10);
                app.handle_event(event);
                break;
            }
            app.handle_event(event);
        }
        let pane = loop {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if let AppEvent::BackendCreateReady { result, .. } = event {
                break result.unwrap();
            }
        };
        // Do not accept Ready: the PTY is live while absent from app.panes.
        for (marker, graphics_enabled) in [('A', enabled), ('B', !enabled)] {
            loop {
                let engine = pane.engine.lock().unwrap();
                if engine.screen_rows().join("").contains(marker) {
                    let cursor = engine.cursor();
                    assert_eq!(
                        (cursor.x, cursor.y),
                        if graphics_enabled {
                            (3, 1)
                        } else {
                            // The hidden-image marker precedes the text.
                            (crate::i18n::EN.image_hidden.len() as u16 + 1, 0)
                        }
                    );
                    assert_eq!(
                        engine.retained_kitty_images().len(),
                        usize::from(marker == 'B' || enabled)
                    );
                    break;
                }
                drop(engine);
                assert!(Instant::now() < deadline, "pre-accept PTY output timed out");
                let _ = rx.recv_timeout(Duration::from_millis(10));
            }
            if marker == 'A' {
                app.config.kitty_graphics = !enabled;
                app.refresh_host_draw();
                pane.send(b"\n");
            }
        }
        drop(pane);
    }
}

#[test]
fn backend_create_defaults_to_restorable_without_changing_the_response_shape() {
    let _env = crate::persist::test_env("backend-create-restore-default");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.host_draw
        .store(true, std::sync::atomic::Ordering::Release);
    app.set_client_cell_pixels(10, 20);
    let (reply, response) = std::sync::mpsc::channel();
    app.start_backend_create(ApiRequest {
        id: "create-restore-default".into(),
        method: "terminal.backend.create".into(),
        params: json!({
            "cwd": std::env::current_dir().unwrap(),
            "placement": {"kind": "workspace"},
            "focus": false,
        }),
        reply,
    });

    let deadline = Instant::now() + Duration::from_secs(10);
    let response = loop {
        if let Ok(response) = response.try_recv() {
            break response;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "terminal creation timed out");
        app.handle_event(
            rx.recv_timeout(remaining)
                .expect("terminal creation publishes an app event"),
        );
    };
    let response: Value = serde_json::from_str(&response).unwrap();
    assert!(
        response["result"].get("restore").is_none(),
        "legacy create requests keep the original strict response shape"
    );
    let pane = PaneId(
        response["result"]["pane_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
    );
    assert!(!app.backend_non_restorable.contains(&pane));
    // The creation worker has its own thread-local defaults. Its engine
    // must use the app Arc, not a permanently-false worker-local flag.
    assert!(app.panes[&pane]
        .engine
        .lock()
        .unwrap()
        .host_graphics_ready());
    app.host_draw
        .store(false, std::sync::atomic::Ordering::Release);
    assert!(!app.panes[&pane]
        .engine
        .lock()
        .unwrap()
        .host_graphics_ready());
    let inventory = app.backend_inventory(&json!({})).unwrap();
    let pane_id = pane.0.to_string();
    let terminal = inventory["terminals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|terminal| terminal["pane_id"].as_str() == Some(pane_id.as_str()))
        .expect("created terminal is inventoried");
    assert_eq!(terminal["restore"], true);
    app.close_pane(pane);
}

fn locator(app: &App, pane: PaneId) -> Value {
    let runtime = app.panes[&pane].terminal_runtime().unwrap();
    json!({
        "server_generation":app.backend_server_generation,
        "terminal_id":runtime.terminal_id,
        "pane_id":pane.0.to_string(),
    })
}

fn backend_events_after(app: &App, floor: u64, name: &str) -> Vec<Value> {
    crate::ipc::api::replayed_events_after(&app.events, floor)
        .into_iter()
        .filter(|event| event["event"] == name)
        .collect()
}

#[test]
fn terminal_exit_reports_status_once_for_either_event_order() {
    for io_first in [true, false] {
        let _env = crate::persist::test_env(if io_first {
            "backend-exit-io-first"
        } else {
            "backend-exit-reaper-first"
        });
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let floor = crate::ipc::api::current_sequence(&app.events);
        let io = AppEvent::PtyIoClosed(pane);
        let reaped = AppEvent::PtyReaped(
            pane,
            crate::event::PtyExitStatus::from(portable_pty::ExitStatus::with_exit_code(3)),
        );
        if io_first {
            app.handle_event(io);
            assert!(app.panes.contains_key(&pane));
            app.handle_event(reaped);
        } else {
            app.handle_event(reaped);
            assert!(app.panes.contains_key(&pane));
            app.handle_event(io);
        }
        assert!(!app.panes.contains_key(&pane));
        assert_eq!(
            backend_events_after(&app, floor, "terminal.exited").len(),
            1
        );
        assert_eq!(
            backend_events_after(&app, floor, "terminal.exited")[0]["data"]["detail"],
            json!({"exit_code":3,"signal":null})
        );
        assert_eq!(
            backend_events_after(&app, floor, "terminal.closed")[0]["data"]["detail"],
            json!({"reason":"exited","exit_code":3,"signal":null})
        );
        app.handle_event(AppEvent::PtyIoClosed(pane));
        assert_eq!(
            backend_events_after(&app, floor, "terminal.exited").len(),
            1
        );
    }
}

#[test]
fn terminal_exit_reports_signal_unknown_and_explicit_close() {
    let _env = crate::persist::test_env("backend-exit-reasons");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let floor = crate::ipc::api::current_sequence(&app.events);
    #[cfg(unix)]
    // SAFETY: SIGKILL is a valid signal; strsignal returns a NUL-terminated
    // description, copied before another call can reuse its buffer.
    let killed = unsafe { std::ffi::CStr::from_ptr(libc::strsignal(libc::SIGKILL)) }
        .to_str()
        .unwrap();
    #[cfg(windows)]
    let killed = "Killed";
    app.handle_event(AppEvent::PtyReaped(
        pane,
        portable_pty::ExitStatus::with_signal(killed).into(),
    ));
    app.handle_event(AppEvent::PtyIoClosed(pane));
    let exited = backend_events_after(&app, floor, "terminal.exited");
    let detail = &exited[0]["data"]["detail"];
    assert!(detail["exit_code"].is_null());
    #[cfg(unix)]
    assert_eq!(detail["signal"], "SIGKILL");
    #[cfg(windows)]
    assert_eq!(detail["signal"], "Killed");

    let mut app = App::new(80, 24, std::sync::mpsc::channel().0).unwrap();
    let pane = app.layout().focus;
    let floor = crate::ipc::api::current_sequence(&app.events);
    app.handle_event(AppEvent::PtyIoClosed(pane));
    assert!(app.tick_pty_exits(Instant::now() + PTY_EXIT_GRACE));
    assert_eq!(
        backend_events_after(&app, floor, "terminal.exited")[0]["data"]["detail"],
        json!({"exit_code":null,"signal":null})
    );

    let mut app = App::new(80, 24, std::sync::mpsc::channel().0).unwrap();
    let pane = app.layout().focus;
    let floor = crate::ipc::api::current_sequence(&app.events);
    app.close_pane(pane);
    assert!(backend_events_after(&app, floor, "terminal.exited").is_empty());
    assert_eq!(
        backend_events_after(&app, floor, "terminal.closed")[0]["data"]["detail"],
        json!({"reason":"closed"})
    );

    let mut app = App::new(80, 24, std::sync::mpsc::channel().0).unwrap();
    let pane = app.layout().focus;
    let floor = crate::ipc::api::current_sequence(&app.events);
    app.handle_event(AppEvent::PtyReaped(
        pane,
        portable_pty::ExitStatus::with_exit_code(7).into(),
    ));
    app.close_pane(pane);
    assert!(backend_events_after(&app, floor, "terminal.exited").is_empty());
    assert_eq!(
        backend_events_after(&app, floor, "terminal.closed")[0]["data"]["detail"],
        json!({"reason":"closed","exit_code":7,"signal":null})
    );
}

#[test]
fn rearm_publishes_only_a_new_trailing_terminal_revision() {
    let _env = crate::persist::test_env("backend-output-tail");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let revision = app.panes[&pane].content_revision_handle();
    // The pane runs a real shell. Let its startup output (slow under
    // Windows ConPTY) finish first, so only this test moves the revision.
    let mut settled = revision.load(std::sync::atomic::Ordering::Acquire);
    let mut quiet_since = std::time::Instant::now();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while quiet_since.elapsed() < std::time::Duration::from_millis(300)
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
        let now = revision.load(std::sync::atomic::Ordering::Acquire);
        if now != settled {
            settled = now;
            quiet_since = std::time::Instant::now();
        }
    }
    assert!(
        quiet_since.elapsed() >= std::time::Duration::from_millis(300),
        "the shell's startup output did not settle within five seconds"
    );
    app.panes[&pane].take_data_pending();
    let base = revision.load(std::sync::atomic::Ordering::Acquire);

    revision.fetch_add(1, std::sync::atomic::Ordering::Release);
    app.panes[&pane].mark_data_pending_for_test();
    let floor = crate::ipc::api::current_sequence(&app.events);
    app.backend_output_changed(pane);
    assert_eq!(
        backend_events_after(&app, floor, "terminal.output_ready").len(),
        1
    );

    let floor = crate::ipc::api::current_sequence(&app.events);
    app.rearm_pty_notify_by_visibility();
    assert!(backend_events_after(&app, floor, "terminal.output_ready").is_empty());

    revision.fetch_add(1, std::sync::atomic::Ordering::Release);
    app.panes[&pane].mark_data_pending_for_test();
    let floor = crate::ipc::api::current_sequence(&app.events);
    app.rearm_pty_notify_by_visibility();
    let events = backend_events_after(&app, floor, "terminal.output_ready");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["data"]["content_revision"], base + 2);
}

#[test]
fn module_titles_only_update_matching_session_caches() {
    let _env = crate::persist::test_env("backend-module-title-targets");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.status.get_mut(&pane).unwrap().agent_session = Some(crate::app::AgentSession {
        agent: "cursor-agent".into(),
        session_id: "live".into(),
    });
    let engine = app.panes[&pane].engine.clone();
    engine.lock().unwrap().advance(b"\x1b]2;Pending\x07");
    app.dispatch(
        "ui.agent_title.push",
        &json!({"titles": [
            {"agent": "cursor", "session_id": "other", "title": "History"}
        ]}),
    )
    .unwrap();
    assert!(
        app.handle_pty_data(pane).displayed_title_changed,
        "an unrelated module update must not consume the pending event"
    );

    engine.lock().unwrap().advance(b"\x1b]2;\x07");
    app.handle_pty_data(pane);
    app.dispatch(
        "ui.agent_title.push",
        &json!({"titles": [
            {"agent": "cursor", "session_id": "live", "title": "Live"}
        ]}),
    )
    .unwrap();
    assert_eq!(app.agent_session_title(pane).as_deref(), Some("Live"));
    assert!(!app.publish_agent_session_title_if_changed(pane));
    app.dispatch(
        "ui.agent_title.clear",
        &json!({"agent":"cursor", "session_id":"live"}),
    )
    .unwrap();
    assert!(!app.publish_agent_session_title_if_changed(pane));
}

#[test]
fn module_title_edits_keep_the_published_title_cache() {
    use crate::app::AgentRowTitle;

    let _env = crate::persist::test_env("backend-module-title-cache");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.status.get_mut(&pane).unwrap().agent = "antigravity".into();
    let engine = app.panes[&pane].engine.clone();

    app.dispatch(
        "ui.agent_title.push",
        &serde_json::json!({"titles": [{"pane": pane.0, "title": "Alpha"}]}),
    )
    .unwrap();
    // The same text from OSC 7501 must not look like a new title, and
    // clearing that report leaves the module fallback in the cache.
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=idle:app=agy:title=QWxwaGE=\x07");
    app.handle_pty_data(pane);
    engine.lock().unwrap().advance(b"\x1b]7501;state=clear\x07");
    app.handle_pty_data(pane);

    let floor = crate::ipc::api::current_sequence(&app.events);
    app.dispatch(
        "ui.agent_title.push",
        &serde_json::json!({"titles": [{"pane": pane.0, "title": "Beta"}]}),
    )
    .unwrap();
    let pane_events = |app: &App, floor: u64| {
        crate::ipc::api::replayed_events_after(&app.events, floor)
            .into_iter()
            .filter(|event| {
                event["event"] == "agent.title_changed" && event["data"].get("pane").is_some()
            })
            .collect::<Vec<_>>()
    };
    assert!(
        pane_events(&app, floor).is_empty(),
        "module edits keep the empty title payload"
    );

    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=idle:app=agy:title=QWxwaGE=\x07");
    app.handle_pty_data(pane);
    let events = pane_events(&app, floor);
    assert_eq!(
        events.len(),
        1,
        "returning to Alpha must not match a stale cache"
    );
    assert_eq!(events[0]["data"]["title"], "Alpha");

    app.agent_title_panes.insert(
        pane,
        AgentRowTitle {
            owner: Some("module.alpha".into()),
            text: "Beta".into(),
        },
    );
    app.panes[&pane].note_published_title(&Some("Beta".into()));
    assert!(app.clear_agent_row_titles_for_owner("module.alpha"));
    let floor = crate::ipc::api::current_sequence(&app.events);
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=idle:app=agy:title=QmV0YQ==\x07");
    app.handle_pty_data(pane);
    let events = pane_events(&app, floor);
    assert_eq!(
        events.len(),
        1,
        "owner cleanup must not leave the old title cached"
    );
    assert_eq!(events[0]["data"]["title"], "Beta");
}

#[test]
fn agent_osc_title_change_publishes_one_structural_event() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};

    let _env = crate::persist::test_env("backend-agent-title-event");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.status.get_mut(&pane).unwrap().agent = "pi".into();
    let (tx, _rx) = std::sync::mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        80,
        24,
        tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    app.panes.get_mut(&pane).unwrap().engine = engine.clone();
    app.config.layout.agent_title = false;
    let floor = crate::ipc::api::current_sequence(&app.events);

    engine.lock().unwrap().advance(b"\x1b]2;Reviewing\x07");
    app.handle_pty_data(pane);
    let events = backend_events_after(&app, floor, "agent.title_changed");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["data"]["pane"], pane.0.to_string());
    assert_eq!(events[0]["data"]["title"], "Reviewing");

    app.handle_pty_data(pane);
    assert_eq!(
        backend_events_after(&app, floor, "agent.title_changed").len(),
        1
    );

    engine.lock().unwrap().advance(b"\x1b]2;Done\x07");
    app.handle_pty_data(pane);
    let events = backend_events_after(&app, floor, "agent.title_changed");
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["data"]["title"], "Done");
}

#[test]
fn an_animated_title_icon_is_not_announced_as_a_title_change() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};

    let _env = crate::persist::test_env("backend-agent-title-spinner");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.status.get_mut(&pane).unwrap().agent = "claude".into();
    let (tx, _rx) = std::sync::mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        80,
        24,
        tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    app.panes.get_mut(&pane).unwrap().engine = engine.clone();
    let floor = crate::ipc::api::current_sequence(&app.events);

    // A spinner redraws the terminal title many times a second.
    for frame in ["⠂", "⠐", "✳", "⠂", "⠐", "✳"] {
        engine
            .lock()
            .unwrap()
            .advance(format!("\x1b]2;{frame} Ship the release\x07").as_bytes());
        app.handle_pty_data(pane);
    }
    let events = backend_events_after(&app, floor, "agent.title_changed");
    assert_eq!(events.len(), 1, "one announcement for one displayed title");
    assert_eq!(events[0]["data"]["title"], "Ship the release");

    engine
        .lock()
        .unwrap()
        .advance("\x1b]2;⠂ Ship the next release\x07".as_bytes());
    app.handle_pty_data(pane);
    let events = backend_events_after(&app, floor, "agent.title_changed");
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["data"]["title"], "Ship the next release");
}

#[test]
fn osc7501_title_updates_agent_session_title_and_publishes_events() {
    use crate::terminal::program_status::{parse_report, ProgramStatusStore};

    let _env = crate::persist::test_env("backend-osc7501-title");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.status.get_mut(&pane).unwrap().agent = "antigravity".into();
    let floor = crate::ipc::api::current_sequence(&app.events);

    let mut store = ProgramStatusStore::default();
    // "\u{202e}Fix detection" -> 4oCuRml4IGRldGVjdGlvbg==
    store.apply(parse_report(b"state=working:app=agy:title=4oCuRml4IGRldGVjdGlvbg==").unwrap());
    assert!(app.sync_program_status(pane, store.clone()));
    assert_eq!(
        app.agent_session_title(pane).as_deref(),
        Some("Fix detection")
    );
    let events = backend_events_after(&app, floor, "agent.title_changed");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["data"]["pane"], pane.0.to_string());
    assert_eq!(events[0]["data"]["title"], "Fix detection");

    // A state/progress update without a title change must not emit a duplicate event.
    store.apply(parse_report(b"state=working:id=sub:progress=40").unwrap());
    assert!(app.sync_program_status(pane, store.clone()));
    assert_eq!(
        backend_events_after(&app, floor, "agent.title_changed").len(),
        1
    );

    // Updating the title publishes the new title once.
    // "Ship fix" -> U2hpcCBmaXg=
    store.apply(parse_report(b"state=clear:id=sub").unwrap());
    store.apply(parse_report(b"state=idle:app=agy:title=U2hpcCBmaXg=").unwrap());
    assert!(app.sync_program_status(pane, store));
    let events = backend_events_after(&app, floor, "agent.title_changed");
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["data"]["title"], "Ship fix");
}

#[test]
fn acknowledging_done_publishes_title_change_when_another_record_wins() {
    use crate::terminal::program_status::{parse_report, ProgramStatusStore};

    let _env = crate::persist::test_env("backend-osc7501-ack-title");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let first = app.layout().focus;
    app.run_cmd(crate::app::Cmd::SplitRight);
    let second = app.layout().focus;
    assert_ne!(first, second);
    app.status.get_mut(&first).unwrap().agent = "antigravity".into();
    app.proc_commands
        .insert(first, vec!["/Users/me/.local/bin/agy".into()]);
    let floor = crate::ipc::api::current_sequence(&app.events);

    // Older unread `done` child ("Child" -> Q2hpbGQ=) outranks newer `idle` root ("Root" -> Um9vdA==).
    let mut store = ProgramStatusStore::default();
    store.apply(parse_report(b"state=done:id=sub:app=agy:title=Q2hpbGQ=").unwrap());
    store.apply(parse_report(b"state=idle:app=agy:title=Um9vdA==").unwrap());
    assert!(app.sync_program_status(first, store));
    let now = Instant::now() + Duration::from_secs(1);
    app.detect_tick_with(now, true);
    assert_eq!(app.agent_session_title(first).as_deref(), Some("Child"));
    let events = backend_events_after(&app, floor, "agent.title_changed");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["data"]["title"], "Child");

    // Focusing the pane acknowledges the unread result so the newer idle root ("Root") wins.
    app.layout_mut().focus = first;
    app.detect_tick_with(now + Duration::from_secs(1), true);
    assert_eq!(app.agent_session_title(first).as_deref(), Some("Root"));
    let events = backend_events_after(&app, floor, "agent.title_changed");
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["data"]["title"], "Root");
}

#[test]
fn losing_program_status_authority_publishes_fallback_osc2_title() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::program_status::{parse_report, ProgramStatusStore};
    use crate::terminal::vt::{create_engine, VtEngineKind};

    let _env = crate::persist::test_env("backend-osc7501-authority-title");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.status.get_mut(&pane).unwrap().agent = "antigravity".into();
    let (tx, _rx) = std::sync::mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        80,
        24,
        tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    engine.lock().unwrap().advance(b"\x1b]2;other\x07");
    app.panes.get_mut(&pane).unwrap().engine = engine;
    let floor = crate::ipc::api::current_sequence(&app.events);

    // Unread left-behind result ("needle7501" -> bmVlZGxlNzUwMQ==) plus a current idle record.
    let mut store = ProgramStatusStore::default();
    store.apply(parse_report(b"state=done:id=old:title=bmVlZGxlNzUwMQ==").unwrap());
    let boundary = store.revision();
    store.clear_transient_through(boundary);
    store.apply(parse_report(b"state=idle:id=cur").unwrap());
    assert!(app.sync_program_status(pane, store.clone()));
    assert_eq!(app.agent_session_title(pane).as_deref(), Some("needle7501"));
    let events = backend_events_after(&app, floor, "agent.title_changed");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["data"]["title"], "needle7501");

    // Clearing the last current record leaves the summary unchanged, but drops authority.
    store.apply(parse_report(b"state=clear:id=cur").unwrap());
    assert!(app.sync_program_status(pane, store));
    assert_eq!(app.agent_session_title(pane).as_deref(), Some("other"));
    let events = backend_events_after(&app, floor, "agent.title_changed");
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["data"]["title"], "other");
}

#[test]
fn exiting_an_agent_resets_published_title_for_a_later_agent_with_the_same_title() {
    use crate::terminal::program_status::{parse_report, ProgramStatusStore};

    let _env = crate::persist::test_env("backend-osc7501-reset-title");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.status.get_mut(&pane).unwrap().agent = "antigravity".into();
    let floor = crate::ipc::api::current_sequence(&app.events);

    // First agent publishes "Build" (QnVpbGQ=).
    let mut store = ProgramStatusStore::default();
    store.apply(parse_report(b"state=working:app=agy:title=QnVpbGQ=").unwrap());
    assert!(app.sync_program_status(pane, store.clone()));
    assert_eq!(
        backend_events_after(&app, floor, "agent.title_changed").len(),
        1
    );

    // Agent exits back to shell: ownership ends and cached published title clears.
    app.status.get_mut(&pane).unwrap().agent = "zsh".into();
    app.status.get_mut(&pane).unwrap().program_status = None;
    assert!(!app.publish_agent_session_title_if_changed(pane));
    assert_eq!(
        backend_events_after(&app, floor, "agent.title_changed").len(),
        1
    );

    // A subsequent agent in the same pane using "Build" publishes again.
    app.status.get_mut(&pane).unwrap().agent = "antigravity".into();
    assert!(app.sync_program_status(pane, store));
    let events = backend_events_after(&app, floor, "agent.title_changed");
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["data"]["title"], "Build");
}

#[test]
fn detection_publishes_an_existing_osc7501_title_without_a_new_generation() {
    let _env = crate::persist::test_env("detect-existing-osc7501");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.panes[&pane]
        .engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=idle:app=agy:title=Qw==\x07");
    assert!(!app.handle_event(AppEvent::ProgramStatusChanged(pane)));
    let floor = crate::ipc::api::current_sequence(&app.events);
    app.proc_commands.insert(pane, vec!["agy".into()]);
    app.detect_tick_with(Instant::now() + Duration::from_secs(1), true);
    let events = backend_events_after(&app, floor, "agent.title_changed");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["data"]["title"], "C");
}

#[test]
fn detection_prefers_pending_osc7501_when_an_agent_appears() {
    let _env = crate::persist::test_env("detect-pending-osc7501");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.config.layout.agent_title = true;
    app.proc_commands.insert(pane, vec!["agy".into()]);
    app.status.get_mut(&pane).unwrap().force_detect = true;
    let floor = crate::ipc::api::current_sequence(&app.events);

    // The reader committed both titles, but detection runs before the wake.
    app.panes[&pane]
        .engine
        .lock()
        .unwrap()
        .advance(b"\x1b]2;Shell\x07\x1b]7501;state=idle:app=agy:title=Qw==\x07");
    assert!(app.detect_tick_with(Instant::now() + Duration::from_secs(1), true));
    assert_eq!(app.status[&pane].agent, "antigravity");
    let events = backend_events_after(&app, floor, "agent.title_changed");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["data"]["title"], "C");
    assert!(!app.handle_event(AppEvent::ProgramStatusChanged(pane)));
    assert_eq!(
        backend_events_after(&app, floor, "agent.title_changed").len(),
        1
    );
}

#[test]
fn process_authority_loss_under_custom_agent_report_publishes_fallback_title() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::program_status::{parse_report, ProgramStatusStore};
    use crate::terminal::vt::{create_engine, VtEngineKind};
    use crate::ui::theme::State;

    let _env = crate::persist::test_env("backend-osc7501-custom-report-authority");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let (tx, _rx) = std::sync::mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        80,
        24,
        tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    engine.lock().unwrap().advance(b"\x1b]2;B\x07");
    app.panes.get_mut(&pane).unwrap().engine = engine;

    let now = Instant::now() + Duration::from_secs(1);
    {
        let status = app.status.get_mut(&pane).unwrap();
        status.agent = "custom-agent".into();
        status.agent_report = Some(crate::app::AgentReport {
            source: "plugin".into(),
            agent: "custom-agent".into(),
            state: State::Working,
            message: None,
            sequence: 1,
            expires_at: now + Duration::from_secs(60),
        });
    }
    app.proc_commands.insert(pane, vec!["-zsh".into()]);
    let floor = crate::ipc::api::current_sequence(&app.events);

    // Left-behind OSC 7501 result ("A" -> QQ==) has authority while only a shell runs.
    let mut store = ProgramStatusStore::default();
    store.apply(parse_report(b"state=done:id=old:title=QQ==").unwrap());
    let boundary = store.revision();
    store.clear_transient_through(boundary);
    assert!(app.sync_program_status(pane, store));
    app.detect_tick_with(now, true);
    assert_eq!(app.agent_session_title(pane).as_deref(), Some("A"));
    let events = backend_events_after(&app, floor, "agent.title_changed");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["data"]["title"], "A");

    // A process scan discovers `codex`: the active custom report keeps `agent_changed`
    // false, yet program-status authority drops and OSC 2 title "B" takes over.
    app.proc_commands
        .insert(pane, vec!["/usr/local/bin/codex".into()]);
    app.status.get_mut(&pane).unwrap().force_detect = true;
    app.detect_tick_with(now + Duration::from_secs(1), true);
    assert_eq!(app.agent_session_title(pane).as_deref(), Some("B"));
    let events = backend_events_after(&app, floor, "agent.title_changed");
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["data"]["title"], "B");
}

#[test]
fn resize_grace_still_publishes_program_status_title_fallback() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::program_status::{parse_report, ProgramStatusStore};
    use crate::terminal::vt::{create_engine, VtEngineKind};

    let _env = crate::persist::test_env("backend-osc7501-resize-grace-title");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.status.get_mut(&pane).unwrap().agent = "antigravity".into();
    let (tx, _rx) = std::sync::mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        80,
        24,
        tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    engine.lock().unwrap().advance(b"\x1b]2;B\x07");
    app.panes.get_mut(&pane).unwrap().engine = engine;
    let floor = crate::ipc::api::current_sequence(&app.events);

    // Start with an authoritative OSC 7501 title "A".
    let mut store = ProgramStatusStore::default();
    store.apply(parse_report(b"state=done:id=old:title=QQ==").unwrap());
    let boundary = store.revision();
    store.clear_transient_through(boundary);
    store.apply(parse_report(b"state=idle:id=cur").unwrap());
    assert!(app.sync_program_status(pane, store.clone()));
    assert_eq!(app.agent_session_title(pane).as_deref(), Some("A"));

    // Clear the current record directly on PaneStatus (mimicking deferred runtime
    // sync) while the pane is within RESIZE_GRACE and has lost program authority.
    let now = Instant::now() + Duration::from_secs(1);
    store.apply(parse_report(b"state=clear:id=cur").unwrap());
    {
        let status = app.status.get_mut(&pane).unwrap();
        status.program_status = Some(store);
        status.program_status_presentation_changed = true;
        status.last_resize = Some(now);
        status.force_detect = true;
    }
    app.detect_tick_with(now, true);
    assert_eq!(app.agent_session_title(pane).as_deref(), Some("B"));
    let events = backend_events_after(&app, floor, "agent.title_changed");
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["data"]["title"], "B");
}

fn assert_capture_succeeds(app: &mut App, mut params: Value) {
    params["mode"] = json!("visible");
    params["lines"] = json!(24);
    params["ansi"] = json!(false);
    let (reply, response) = std::sync::mpsc::channel();
    app.start_backend_capture(ApiRequest {
        id: "capture-sync-pane".into(),
        method: "terminal.backend.capture".into(),
        params,
        reply,
    });
    let response: Value = serde_json::from_str(
        &response
            .recv_timeout(Duration::from_secs(2))
            .expect("capture worker replies"),
    )
    .unwrap();
    assert_eq!(response["result"]["type"], "terminal_backend_capture");
}

#[test]
fn inventory_is_global_and_stable_across_a_pane_move() {
    let _env = crate::persist::test_env("backend-global-inventory");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let runtime = app.panes[&pane].terminal_runtime().unwrap();
    let before = app.backend_inventory(&json!({})).unwrap();
    assert_eq!(before["terminals"].as_array().unwrap().len(), 1);
    app.run_cmd(crate::app::keys::Cmd::NewTab);
    let new_pane = app.layout().focus;
    let original_locator = locator(&app, pane);
    let new_locator = locator(&app, new_pane);
    assert_eq!(
        app.backend_validate(&original_locator).unwrap()["state"],
        "alive"
    );
    assert_eq!(
        app.backend_validate(&new_locator).unwrap()["state"],
        "alive"
    );
    app.workspaces[0].active_tab = 0;
    app.move_pane_to_tab(pane, MoveTarget::Tab(1)).unwrap();
    let after = app.backend_inventory(&json!({})).unwrap();
    assert_eq!(after["terminals"][0]["terminal_id"], runtime.terminal_id);
    assert_eq!(after["terminals"][0]["tab"]["index"], 1);
    assert_eq!(
        app.backend_validate(&original_locator).unwrap()["state"],
        "alive"
    );
    assert_eq!(
        app.backend_validate(&new_locator).unwrap()["state"],
        "alive"
    );
}

#[test]
fn synchronous_tab_terminal_supports_validate_capture_and_observe() {
    let _env = crate::persist::test_env("backend-sync-tab");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let startup = app.layout().focus;
    app.run_cmd(crate::app::keys::Cmd::NewTab);
    let pane = app.layout().focus;
    let target = locator(&app, pane);

    assert_eq!(app.backend_validate(&target).unwrap()["state"], "alive");
    assert_eq!(
        app.prepare_backend_observe(&target).unwrap().pane_id,
        pane.0.to_string()
    );
    assert_capture_succeeds(&mut app, target);
    assert_eq!(
        app.backend_validate(&locator(&app, startup)).unwrap()["state"],
        "alive",
        "the previously registered startup terminal stays addressable"
    );
}

#[test]
fn workspace_open_and_resume_spawn_register_backend_terminals() {
    let _env = crate::persist::test_env("backend-sync-workspace-resume");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let workspace = crate::persist::config_dir().join("opened-workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    app.dispatch(
        "workspace.open",
        &json!({"path":workspace.display().to_string()}),
    )
    .unwrap();
    let opened = app.layout().focus;
    assert_eq!(
        app.backend_validate(&locator(&app, opened)).unwrap()["state"],
        "alive"
    );

    let resumed = app
        .spawn_resume_pane(workspace, "")
        .expect("resume terminal spawns");
    assert_eq!(
        app.backend_validate(&locator(&app, resumed)).unwrap()["state"],
        "alive"
    );
}

#[test]
fn lifecycle_registration_handles_deferred_and_synchronous_panes_once() {
    let _env = crate::persist::test_env("backend-lifecycle-registration");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let cwd = app.ws().cwd.clone();
    let valid_shell = crate::platform::resolve_shell(&app.config.shell);
    app.config.shell = "luvus-backend-test-shell-that-does-not-exist".into();
    let before = app.backend_terminal_index.clone();
    let floor = crate::ipc::api::current_sequence(&app.events);
    let deferred = app
        .spawn_into_deferred(cwd.clone(), &[])
        .expect("deferred pane is allocated before spawn");
    assert!(app.panes[&deferred].terminal_runtime().is_none());
    assert_eq!(app.backend_terminal_index, before);
    assert!(backend_events_after(&app, floor, "terminal.created").is_empty());

    let ready = Pane::spawn(
        deferred,
        80,
        24,
        cwd.clone(),
        app.app_tx.clone(),
        None,
        &valid_shell,
        app.config.scrollback_bytes(),
        app.pane_appearance,
    )
    .unwrap();
    app.panes.insert(deferred, ready);
    app.handle_event(AppEvent::PtyReady {
        id: deferred,
        cwd,
        launched_command: None,
        used_fallback: false,
    });
    assert_eq!(
        app.backend_terminal_index
            .get(&app.panes[&deferred].terminal_runtime().unwrap().terminal_id),
        Some(&deferred)
    );
    assert_eq!(
        backend_events_after(&app, floor, "terminal.created").len(),
        1
    );

    app.config.shell = valid_shell;
    let floor = crate::ipc::api::current_sequence(&app.events);
    let synchronous = app.spawn_into(app.ws().cwd.clone()).unwrap();
    assert_eq!(
        app.backend_terminal_index.get(
            &app.panes[&synchronous]
                .terminal_runtime()
                .unwrap()
                .terminal_id
        ),
        Some(&synchronous),
        "the pane.created lifecycle is the synchronous registration choke point"
    );
    assert_eq!(
        backend_events_after(&app, floor, "terminal.created").len(),
        1
    );
}

#[test]
fn missing_existing_and_closed_registration_paths_leave_consistent_state() {
    let _env = crate::persist::test_env("backend-registration-edges");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let missing = PaneId::alloc();
    let before = app.backend_terminal_index.clone();
    let floor = crate::ipc::api::current_sequence(&app.events);
    app.emit_backend_lifecycle_from_pane_event(
        "pane.created",
        &json!({"pane":missing.0.to_string()}),
    );
    assert_eq!(app.backend_terminal_index, before);
    assert!(backend_events_after(&app, floor, "terminal.created").is_empty());

    let existing = app.layout().focus;
    let existing_runtime = app.panes[&existing].terminal_runtime().unwrap();
    let before = app.backend_terminal_index.clone();
    let floor = crate::ipc::api::current_sequence(&app.events);
    app.emit_backend_lifecycle_from_pane_event(
        "pane.created",
        &json!({"pane":existing.0.to_string()}),
    );
    assert_eq!(app.backend_terminal_index, before);
    assert_eq!(
        app.backend_terminal_index
            .get(&existing_runtime.terminal_id),
        Some(&existing)
    );
    assert!(backend_events_after(&app, floor, "terminal.created").is_empty());

    app.run_cmd(crate::app::keys::Cmd::NewTab);
    let closing = app.layout().focus;
    let closing_runtime = app.panes[&closing].terminal_runtime().unwrap();
    assert_eq!(
        app.backend_terminal_index.get(&closing_runtime.terminal_id),
        Some(&closing)
    );
    let floor = crate::ipc::api::current_sequence(&app.events);
    app.close_pane(closing);
    assert!(!app.panes.contains_key(&closing));
    assert!(!app
        .backend_terminal_index
        .contains_key(&closing_runtime.terminal_id));
    assert_eq!(
        backend_events_after(&app, floor, "terminal.closed").len(),
        1
    );
}

#[test]
fn stale_generation_and_route_fail_closed() {
    let _env = crate::persist::test_env("backend-stale-runtime");
    let (tx, _rx) = std::sync::mpsc::channel();
    let app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let runtime = app.panes[&pane].terminal_runtime().unwrap();
    let mut locator = json!({
        "server_generation":app.backend_server_generation,
        "terminal_id":runtime.terminal_id,
        "pane_id":pane.0.to_string(),
    });
    assert_eq!(app.backend_validate(&locator).unwrap()["state"], "alive");
    locator["expected_root"] = json!({"pid":runtime.pid,"start_marker":null});
    assert_eq!(app.backend_validate(&locator).unwrap()["state"], "alive");
    locator.as_object_mut().unwrap().remove("expected_root");
    locator["server_generation"] = json!(backend::random_id().unwrap());
    assert_eq!(
        app.backend_validate(&locator).unwrap_err().code,
        "stale_server"
    );
    locator["server_generation"] = json!(app.backend_server_generation);
    locator["pane_id"] = json!("4294967295");
    assert_eq!(
        app.backend_validate(&locator).unwrap_err().code,
        "stale_route"
    );
}

#[test]
fn process_inspection_returns_cached_identity_and_refreshes_when_dirty() {
    let _env = crate::persist::test_env("backend-process-inspection");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let runtime = app.panes[&pane].terminal_runtime().unwrap();
    app.proc_commands.insert(
        pane,
        vec![
            "/bin/zsh -l".into(),
            "/opt/bin/codex --api-key hidden".into(),
        ],
    );
    app.runtime_proc_dirty = true;
    let result = app
        .backend_processes(&json!({
            "server_generation":app.backend_server_generation,
            "terminal_id":runtime.terminal_id,
            "pane_id":pane.0.to_string(),
        }))
        .unwrap();
    assert_eq!(result["type"], "terminal_backend_processes");
    assert_eq!(result["executables"], json!(["zsh", "codex"]));
    assert_eq!(result["arguments_exposed"], false);
    assert!(!result.to_string().contains("hidden"));
    assert!(
        app.proc_scan_inflight,
        "dirty backend process identity must trigger an off-loop refresh"
    );
}

#[test]
fn private_restored_argv_is_not_projected_from_the_scan_cache() {
    let _env = crate::persist::test_env("backend-private-process-argv");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let runtime = app.panes[&pane].terminal_runtime().unwrap();
    let cwd = app.panes[&pane].cwd.clone();
    app.panes.get_mut(&pane).unwrap().command = "zsh".into();
    app.panes[&pane].resume().lock().unwrap().install_private(
        crate::terminal::program_resume::PrivateResume {
            argv: vec![
                cwd.join("My Name/bin/python").display().to_string(),
                "-c".into(),
                "secret_marker=1;__import__('time').sleep(999)".into(),
            ],
            reported_cwd: Some(cwd.clone()),
            owner_cwd: Some(cwd),
            owner: 4,
            start: "old".into(),
            user: "user".into(),
            reported_at: 10,
            direct: true,
            depth: 0,
        },
    );
    app.proc_commands.insert(
        pane,
        vec![
            "python3 -c secret_marker=1;__import__('time').sleep(999)".into(),
            "/Users/My Name/bin/python -c other_secret".into(),
            "git".into(),
            "/usr/bin/tool --token=/private/SECRET".into(),
            r"tool.exe --config=C:\Users\me\VALUE".into(),
        ],
    );
    let api = app.pane_processes(pane);
    let backend = app
        .backend_processes(&json!({
            "server_generation":app.backend_server_generation,
            "terminal_id":runtime.terminal_id,
            "pane_id":pane.0.to_string(),
        }))
        .unwrap();
    assert_eq!(api["executables"], json!(["zsh", "python"]));
    assert_eq!(backend["executables"], api["executables"]);
    assert_eq!(api["arguments_exposed"], false);
    assert_eq!(backend["arguments_exposed"], false);
    let rendered = format!("{api}{backend}");
    assert!(!rendered.contains("secret_marker"));
    assert!(!rendered.contains("other_secret"));
    assert!(!rendered.contains("My Name"));
}

#[test]
fn set_viewport_resizes_only_without_native_geometry() {
    let _env = crate::persist::test_env("backend-set-viewport");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let runtime = app.panes[&pane].terminal_runtime().unwrap();
    let params = json!({
        "server_generation":app.backend_server_generation,
        "terminal_id":runtime.terminal_id,
        "pane_id":pane.0.to_string(),
        "cols":40,
        "rows":18,
    });
    let native_size = app.panes[&pane].size();
    assert_ne!(native_size, (40, 18));

    let refused = app.backend_set_viewport(&params, true).err().unwrap();
    assert_eq!(refused.code, "unavailable");
    assert_eq!(refused.dispatch, Some(DispatchEvidence::Rejected));
    assert_eq!(
        app.panes[&pane].size(),
        native_size,
        "a native client keeps geometry authority"
    );

    let revision = app.panes[&pane].content_revision();
    let applied = app.backend_set_viewport(&params, false).unwrap();
    assert_eq!(applied["type"], "terminal_backend_action");
    assert_eq!(applied["dispatch"], "executed");
    assert_eq!(app.panes[&pane].size(), (40, 18));
    assert!(
        app.panes[&pane].content_revision() > revision,
        "a reflow publishes a new revision so quiet panes still send a frame"
    );
    assert_eq!(app.layout().focus, pane, "sizing never moves focus");

    for (cols, rows) in [
        (json!(1), json!(18)),
        (json!(40), json!(1)),
        (json!(backend::MAX_VIEWPORT_COLS + 1), json!(18)),
        (json!(40), json!(backend::MAX_VIEWPORT_ROWS + 1)),
        (json!("40"), json!(18)),
        (json!(40.5), json!(18)),
    ] {
        let mut invalid = params.clone();
        invalid["cols"] = cols;
        invalid["rows"] = rows;
        let error = app.backend_set_viewport(&invalid, false).err().unwrap();
        assert_eq!(error.code, "invalid_params");
        assert_eq!(error.dispatch, Some(DispatchEvidence::NotStarted));
    }
    let mut extra = params.clone();
    extra["text"] = json!("ls");
    assert_eq!(
        app.backend_set_viewport(&extra, false).err().unwrap().code,
        "invalid_params"
    );
    let mut stale = params;
    stale["terminal_id"] = json!(backend::random_id().unwrap());
    assert_eq!(
        app.backend_set_viewport(&stale, false).err().unwrap().code,
        "stale_terminal"
    );
    assert_eq!(app.panes[&pane].size(), (40, 18));
}

#[test]
fn observe_target_is_identity_safe_bounded_and_focus_preserving() {
    let _env = crate::persist::test_env("backend-observe-target");
    let (tx, _rx) = std::sync::mpsc::channel();
    let app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let runtime = app.panes[&pane].terminal_runtime().unwrap();
    let locator = json!({
        "server_generation":app.backend_server_generation,
        "terminal_id":runtime.terminal_id,
        "pane_id":pane.0.to_string(),
    });
    let target = app.prepare_backend_observe(&locator).unwrap();
    assert_eq!(target.pane_id, pane.0.to_string());
    assert_eq!(target.lines, 80);
    assert!(target.ansi);
    assert!(!target.cursor);
    assert_eq!(app.layout().focus, pane);

    let mut with_cursor = locator.clone();
    with_cursor["cursor"] = json!(true);
    assert!(app.prepare_backend_observe(&with_cursor).unwrap().cursor);
    with_cursor["cursor"] = json!("yes");
    assert_eq!(
        app.prepare_backend_observe(&with_cursor)
            .err()
            .unwrap()
            .code,
        "invalid_params"
    );

    let mut oversized = locator.clone();
    oversized["lines"] = json!(backend::MAX_OBSERVE_LINES + 1);
    assert_eq!(
        app.prepare_backend_observe(&oversized).err().unwrap().code,
        "invalid_params"
    );
    for invalid in [json!("detection"), json!("unknown"), json!(false)] {
        let mut params = locator.clone();
        params["mode"] = invalid;
        assert_eq!(
            app.prepare_backend_observe(&params).err().unwrap().code,
            "invalid_params"
        );
    }
    let mut stale = locator;
    stale["terminal_id"] = json!(backend::random_id().unwrap());
    assert_eq!(
        app.prepare_backend_observe(&stale).err().unwrap().code,
        "stale_terminal"
    );
    assert_eq!(app.layout().focus, pane);
}

#[test]
fn logical_keys_are_strict_and_mode_aware() {
    use crate::terminal::keyboard::{KeyboardProtocol, KittyKeyboardFlags};
    let legacy = |key: &str, app_cursor: bool| {
        backend_key_bytes(key, app_cursor, KeyboardProtocol::Legacy, b"\n")
    };
    assert_eq!(legacy("left", false).unwrap(), b"\x1b[D");
    assert_eq!(legacy("left", true).unwrap(), b"\x1bOD");
    assert_eq!(legacy("ctrl-k", false).unwrap(), b"\x0b");
    assert_eq!(legacy("alt-d", false).unwrap(), b"\x1bd");
    assert_eq!(legacy("ctrl-a", false).unwrap(), b"\x01");
    for letter in b'a'..=b'z' {
        let key = format!("ctrl-{}", char::from(letter));
        assert_eq!(legacy(&key, false).unwrap(), [letter - b'a' + 1]);
    }
    assert_eq!(legacy("ctrl-space", false).unwrap(), b"\x00");
    assert_eq!(legacy("ctrl-shift-space", false).unwrap(), b"\x00");
    assert_eq!(legacy("ctrl-left", true).unwrap(), b"\x1b[1;5D");
    assert_eq!(legacy("ctrl-shift-right", false).unwrap(), b"\x1b[1;6C");
    assert_eq!(legacy("shift-enter", false).unwrap(), b"\n");
    assert_eq!(legacy("shift-tab", false).unwrap(), b"\x1b[Z");
    assert!(legacy("raw-escape", false).is_none());
    let kitty = KeyboardProtocol::Kitty {
        flags: KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES,
    };
    for (key, bytes) in [
        ("ctrl-a", &b"\x1b[97;5u"[..]),
        ("ctrl-space", &b"\x1b[32;5u"[..]),
        ("ctrl-shift-space", &b"\x1b[32;6u"[..]),
        ("shift-enter", &b"\x1b[13;2u"[..]),
        ("ctrl-enter", &b"\x1b[13;5u"[..]),
        ("ctrl-shift-enter", &b"\x1b[13;6u"[..]),
    ] {
        assert_eq!(backend_key_bytes(key, false, kitty, b"\n").unwrap(), bytes);
    }
    let report_all = KeyboardProtocol::Kitty {
        flags: KittyKeyboardFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES,
    };
    assert_eq!(
        backend_key_bytes("ctrl-shift-space", false, report_all, b"\n").unwrap(),
        b"\x1b[32;6u"
    );
    let events = KeyboardProtocol::Kitty {
        flags: KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES
            | KittyKeyboardFlags::REPORT_EVENT_TYPES,
    };
    assert_eq!(
        backend_key_bytes("ctrl-enter", false, events, b"\n").unwrap(),
        b"\x1b[13;5u\x1b[13;5:3u"
    );
    assert_eq!(
        backend_key_bytes("ctrl-shift-a", false, events, b"\n").unwrap(),
        b"\x1b[97;6u\x1b[97;6:3u"
    );
    assert_eq!(
        backend_key_bytes("ctrl-shift-space", false, events, b"\n").unwrap(),
        b"\x1b[32;6u\x1b[32;6:3u"
    );
    assert_eq!(
        backend_key_bytes("ctrl-left", false, events, b"\n").unwrap(),
        b"\x1b[1;5D\x1b[1;5:3D"
    );
    assert_eq!(
        backend_key_bytes("backspace", false, events, b"\n").unwrap(),
        b"\x7f"
    );
}

#[test]
fn mutation_parameter_rejection_includes_not_started_evidence() {
    let _env = crate::persist::test_env("backend-mutation-fields");
    let (tx, _rx) = std::sync::mpsc::channel();
    let app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let runtime = app.panes[&pane].terminal_runtime().unwrap();
    let error = app
        .backend_type_literal(&json!({
            "server_generation":app.backend_server_generation,
            "terminal_id":runtime.terminal_id,
            "pane_id":pane.0.to_string(),
            "text":"safe",
            "unknown":true,
        }))
        .unwrap_err();
    assert_eq!(error.code, "invalid_params");
    assert_eq!(error.dispatch, Some(DispatchEvidence::NotStarted));
}
