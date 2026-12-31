use super::*;

#[test]
fn osc7501_rearm_drains_trailing_reports_on_local_and_server_paths() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-trailing-report");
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
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_engine_for_test(engine.clone());
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=working\x07");
    app.panes[&pane].mark_data_pending_for_test();
    app.handle_event(AppEvent::PtyData(pane));
    // New output while the already-consumed PtyData wake remains armed.
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=blocked:msg=QXBwcm92ZT8=\x07");
    assert!(app.rearm_pty_notify());
    let store = app.status[&pane].program_status.as_ref().unwrap();
    assert_eq!(
        store.effective().unwrap().message.as_deref(),
        Some("Approve?")
    );
    engine.lock().unwrap().advance(b"\x1b]7501;state=clear\x07");
    app.panes[&pane].mark_data_pending_for_test();
    assert!(app.rearm_pty_notify_by_visibility().2);
    assert!(app.status[&pane].program_status.is_none());
}

#[test]
fn osc7501_identity_and_messages_are_independent_of_state_reports() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-identity");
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
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_engine_for_test(engine.clone());
    app.proc_commands.insert(pane, vec!["claude".into()]);
    engine
        .lock()
        .unwrap()
        .advance(b"unrelated screen\r\n\x1b]7501;state=blocked:app=codex:msg=QXBwcm92ZT8=\x07");
    app.handle_event(AppEvent::PtyData(pane));
    let now = Instant::now();
    app.detect_tick(now);
    assert_eq!(app.status[&pane].agent, "claude");
    assert_eq!(app.status[&pane].identity_source, "process_tree");
    assert_eq!(app.status[&pane].state_source, "program_status");
    assert_eq!(app.status[&pane].state, State::Blocked);
    assert_eq!(app.status[&pane].blocked_hint.as_deref(), Some("Approve?"));
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=blocked:msg=4oCuQUJD\x07");
    app.handle_event(AppEvent::PtyData(pane));
    app.detect_tick(now + Duration::from_millis(100));
    assert_eq!(app.status[&pane].blocked_hint.as_deref(), Some("ABC"));
    assert_eq!(
        app.agent_explanation(pane)["program_status"][0]["message"],
        "\u{202e}ABC"
    );
    // A changed message while still blocked must refresh without scraping.
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=blocked\x07");
    app.handle_event(AppEvent::PtyData(pane));
    app.detect_tick(now + Duration::from_millis(200));
    assert_eq!(app.status[&pane].blocked_hint, None);
    app.proc_commands.insert(pane, vec!["codex".into()]);
    app.status.get_mut(&pane).unwrap().force_detect = true;
    app.detect_tick(now + Duration::from_millis(400));
    assert_eq!(app.status[&pane].agent, "codex");
    engine.lock().unwrap().advance(b"\x1b]7501;state=idle\x07");
    app.handle_event(AppEvent::PtyData(pane));
    let quiet = now + Duration::from_millis(600);
    app.detect_tick(quiet);
    assert_eq!(app.status[&pane].state, State::Blocked);
    app.detect_tick(quiet + QUIET_DWELL + Duration::from_millis(100));
    assert_eq!(app.status[&pane].state, State::Idle);
}

#[test]
fn osc7501_confirmed_agent_exit_prunes_engine_and_app_metadata() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-confirmed-exit");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let root = app.panes[&pane]
        .child_pid
        .load(std::sync::atomic::Ordering::SeqCst);
    let shell = app.panes[&pane].command.clone();
    let (tx, _rx) = std::sync::mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        80,
        24,
        tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_engine_for_test(engine.clone());
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=done:id=result\x07");
    app.handle_event(AppEvent::PtyData(pane));
    app.detect_tick(Instant::now()); // result was actually visible/read
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=blocked:id=live\x07");
    app.handle_event(AppEvent::PtyData(pane));
    let status = app.status.get_mut(&pane).unwrap();
    status.agent = "claude".into();
    status.identity_source = "process_tree";
    status.program_status_agent = Some("claude".into());
    app.apply_proc_scan(Some(HashMap::from([(root, vec![shell.clone()])])));
    assert_eq!(
        app.status[&pane]
            .program_status
            .as_ref()
            .unwrap()
            .records()
            .count(),
        2
    );
    // Ordinary detection between confirmations changes the displayed name
    // to the shell but must not forget producer identity or completion reads.
    let now = Instant::now();
    app.detect_tick(now);
    app.apply_proc_scan(Some(HashMap::from([(root, vec![shell])])));
    assert_eq!(
        app.status[&pane]
            .program_status
            .as_ref()
            .unwrap()
            .records()
            .count(),
        1
    );
    assert!(!app.status[&pane]
        .program_status
        .as_ref()
        .unwrap()
        .has_unread_done());
    let other = app
        .split_pane(pane, crate::layout::Axis::Col, true)
        .unwrap();
    assert_eq!(app.layout().focus, other);
    app.detect_tick(now + Duration::from_millis(200));
    app.detect_tick(now + QUIET_DWELL + Duration::from_millis(300));
    assert_eq!(app.status[&pane].state, State::Idle);
    // A later terminal snapshot must not resurrect the exited agent state.
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=idle:id=next\x07");
    app.handle_event(AppEvent::PtyData(pane));
    assert!(app.status[&pane]
        .program_status
        .as_ref()
        .unwrap()
        .records()
        .all(|record| record.id != "live"));
}

#[test]
fn osc7501_plain_shell_return_clears_reports_left_by_an_exited_program() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-shell-return");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let root = app.panes[&pane]
        .child_pid
        .load(std::sync::atomic::Ordering::SeqCst);
    let (tx, _rx) = std::sync::mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        80,
        24,
        tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_engine_for_test(engine.clone());
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=done:id=build\x07\x1b]7501;state=blocked:app=terraform\x07\x1b]7501;state=idle:id=quiet\x07");
    app.handle_event(AppEvent::PtyData(pane));
    let ids = |app: &App| {
        let mut ids = app.status[&pane]
            .program_status
            .as_ref()
            .map(|store| store.records().map(|r| r.id.clone()).collect::<Vec<_>>())
            .unwrap_or_default();
        ids.sort();
        ids
    };
    let shell_only = || Some(HashMap::from([(root, vec!["-zsh".to_string()])]));
    // A running foreground job, or a non-shell pane root, is a live producer.
    app.apply_proc_scan(Some(HashMap::from([(
        root,
        vec!["-zsh".to_string(), "terraform apply".to_string()],
    )])));
    app.apply_proc_scan(Some(HashMap::from([(root, vec!["terraform".to_string()])])));
    app.apply_proc_scan(Some(HashMap::from([(root, vec!["terraform".to_string()])])));
    assert_eq!(ids(&app), ["", "build", "quiet"]);
    // The first shell-only scan is an observation, not proof.
    app.apply_proc_scan(shell_only());
    assert_eq!(ids(&app), ["", "build", "quiet"]);
    assert!(app.proc_scan_requested);
    // A report made after that observation belongs to whatever runs next.
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=working:id=next\x07");
    app.handle_event(AppEvent::PtyData(pane));
    app.proc_scan_requested = false;
    app.apply_proc_scan(shell_only());
    assert_eq!(ids(&app), ["build", "next"]);
    // That report's output was absorbed by the pending demand. The scan
    // that kept it is its first shell-only observation, so it must arm
    // the next scan itself, which then removes the orphaned report.
    assert!(app.proc_scan_requested);
    app.apply_proc_scan(shell_only());
    assert_eq!(ids(&app), ["build"]);
    // With only retained results left, scanning stops.
    app.proc_scan_requested = false;
    app.apply_proc_scan(shell_only());
    assert!(!app.proc_scan_requested);
}

#[test]
fn osc7501_detached_output_requests_the_scan_that_clears_stale_reports() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-detached-scan");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let root = app.panes[&pane]
        .child_pid
        .load(std::sync::atomic::Ordering::SeqCst);
    let (tx, _rx) = std::sync::mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        80,
        24,
        tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_engine_for_test(engine.clone());
    app.runtime_clients_attached = false;
    app.proc_scan_requested = false;

    // Ordinary output from a pane without reports adds no detached scan.
    engine.lock().unwrap().advance(b"plain output\r\n");
    app.handle_event(AppEvent::PtyData(pane));
    assert!(!app.proc_scan_requested);

    // An interrupted reporter never clears; the prompt that follows its
    // exit must still demand a scan while no client is attached.
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=blocked:app=deployer\x07");
    app.handle_event(AppEvent::PtyData(pane));
    assert!(app.proc_scan_requested);

    // That scan can still see the reporter, which then exits and the shell
    // prints its prompt while the PtyData wake is armed. Those bytes send
    // no new PtyData, so both re-arm boundaries must request the scan.
    let reporter_alive = || {
        Some(HashMap::from([(
            root,
            vec!["-zsh".to_string(), "deployer".to_string()],
        )]))
    };
    app.apply_proc_scan(reporter_alive());
    app.proc_scan_requested = false;
    engine.lock().unwrap().advance(b"$ ");
    app.panes[&pane].mark_data_pending_for_test();
    app.rearm_pty_notify_by_visibility();
    assert!(app.proc_scan_requested);
    app.proc_scan_requested = false;
    engine.lock().unwrap().advance(b"$ ");
    app.panes[&pane].mark_data_pending_for_test();
    assert!(app.rearm_pty_notify());
    assert!(app.proc_scan_requested);
    // A re-arm with no new output requests nothing.
    app.proc_scan_requested = false;
    assert!(!app.rearm_pty_notify());
    assert!(!app.proc_scan_requested);

    // The last client can detach in the same pass as this output, before
    // the tick refreshes the attachment flag; the demand must not depend
    // on that flag.
    app.proc_scan_requested = false;
    app.runtime_clients_attached = true;
    engine.lock().unwrap().advance(b"$ ");
    app.handle_event(AppEvent::PtyData(pane));
    assert!(app.proc_scan_requested);
    app.runtime_clients_attached = false;

    // A status-only wake demands the scan too.
    app.proc_scan_requested = false;
    app.handle_event(AppEvent::ProgramStatusChanged(pane));
    assert!(app.proc_scan_requested);

    // A new demand gets the bounded retry for a failed snapshot...
    app.proc_scan_requested = false;
    app.proc_scan_failure_retries = 0;
    app.handle_event(AppEvent::PtyData(pane));
    assert_eq!(
        app.proc_scan_failure_retries,
        dispatch::PROC_SCAN_FAILURE_RETRIES
    );
    app.proc_scan_requested = false;
    app.proc_scan_demand_inflight = true;
    app.apply_proc_scan(None);
    assert!(app.proc_scan_requested, "failed snapshot retries once");
    app.proc_scan_requested = false;
    app.proc_scan_demand_inflight = true;
    app.apply_proc_scan(None);
    assert!(!app.proc_scan_requested, "the retry budget is bounded");
    // ...but output during an in-flight scan does not refill its budget.
    app.proc_scan_inflight = true;
    app.handle_event(AppEvent::PtyData(pane));
    assert!(app.proc_scan_requested);
    assert_eq!(app.proc_scan_failure_retries, 0);
    app.proc_scan_inflight = false;

    let shell_only = || Some(HashMap::from([(root, vec!["-zsh".to_string()])]));
    app.apply_proc_scan(shell_only());
    app.apply_proc_scan(shell_only());
    assert!(app.status[&pane]
        .program_status
        .as_ref()
        .is_none_or(|store| store.is_empty()));

    // Once the stale reports are gone, detached output stops scanning.
    app.proc_scan_requested = false;
    engine.lock().unwrap().advance(b"$ ");
    app.handle_event(AppEvent::PtyData(pane));
    assert!(!app.proc_scan_requested);
}

#[test]
fn osc7501_integration_authority_wins_until_released() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-authority-precedence");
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
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_engine_for_test(engine.clone());
    app.dispatch("agent.report", &json!({"pane":pane.0.to_string(),"source":"test/hook","agent":"pi","status":"blocked","message":"Hook message"})).unwrap();
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=blocked:msg=T1NDIG1lc3NhZ2U=\x07");
    app.handle_event(AppEvent::PtyData(pane));
    let now = Instant::now();
    app.detect_tick(now);
    assert_eq!(app.status[&pane].state_source, "integration_report");
    assert_eq!(
        app.status[&pane].blocked_hint.as_deref(),
        Some("Hook message")
    );
    app.dispatch(
        "agent.release",
        &json!({"pane":pane.0.to_string(),"source":"test/hook"}),
    )
    .unwrap();
    app.detect_tick(now + Duration::from_millis(200));
    assert_eq!(app.status[&pane].state_source, "program_status");
    assert_eq!(
        app.status[&pane].blocked_hint.as_deref(),
        Some("OSC message")
    );
}

#[test]
fn osc7501_done_uses_the_existing_focus_read_behavior() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-done-read");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let other = app
        .split_pane(pane, crate::layout::Axis::Col, true)
        .unwrap();
    let (tx, _rx) = std::sync::mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        80,
        24,
        tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_engine_for_test(engine.clone());
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=done:app=pi\x07");
    app.handle_event(AppEvent::PtyData(pane));
    let now = Instant::now();
    app.detect_tick(now);
    assert_eq!(app.status[&pane].state, State::Idle);
    assert_eq!(app.status[&pane].candidate, State::Done);
    app.detect_tick(now + Duration::from_millis(2400));
    assert_eq!(app.status[&pane].state, State::Idle);
    app.detect_tick(now + QUIET_DWELL + Duration::from_millis(100));
    assert_eq!(app.status[&pane].state, State::Done);
    // Focus wakes detection even after all ordinary dwell/activity is over,
    // but publication still waits the same quiet dwell as heuristic state.
    app.layout_mut().focus = pane;
    let read = now + Duration::from_secs(10);
    assert!(app.needs_fast_runtime_tick(read));
    app.detect_tick(read);
    assert_eq!(app.status[&pane].state, State::Done);
    assert_eq!(app.status[&pane].candidate, State::Idle);
    app.detect_tick(read + Duration::from_millis(2400));
    assert_eq!(app.status[&pane].state, State::Done);
    app.detect_tick(read + QUIET_DWELL + Duration::from_millis(100));
    assert_eq!(app.status[&pane].state, State::Idle);
    assert_eq!(
        app.agent_explanation(pane)["program_status"][0]["state"],
        "done"
    );
    app.layout_mut().focus = other;
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=idle:id=worker\x07");
    app.handle_event(AppEvent::PtyData(pane));
    app.detect_tick(now + Duration::from_secs(14));
    assert_eq!(app.status[&pane].state, State::Idle);
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=working:app=pi\x07");
    app.handle_event(AppEvent::PtyData(pane));
    app.detect_tick(now + Duration::from_millis(14200));
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=done:app=pi\x07");
    app.handle_event(AppEvent::PtyData(pane));
    let next = now + Duration::from_secs(15);
    app.detect_tick(next);
    assert_eq!(app.status[&pane].state, State::Working);
    app.detect_tick(next + QUIET_DWELL + Duration::from_millis(100));
    assert_eq!(app.status[&pane].state, State::Done);
    app.layout_mut().focus = pane;
    let read = now + Duration::from_secs(18);
    app.detect_tick(read);
    assert_eq!(app.status[&pane].state, State::Done);
    app.detect_tick(read + QUIET_DWELL + Duration::from_millis(100));
    assert_eq!(app.status[&pane].state, State::Idle);
    // Completion arriving while already focused is read immediately too.
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=done:app=pi\x07");
    app.handle_event(AppEvent::PtyData(pane));
    app.detect_tick(now + Duration::from_secs(22));
    assert_eq!(app.status[&pane].state, State::Idle);
}

#[test]
fn osc7501_quiet_dwell_cancels_when_active_state_returns() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-quiet-dwell");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.split_pane(pane, crate::layout::Axis::Col, true)
        .unwrap();
    let (tx, _rx) = std::sync::mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        80,
        24,
        tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_engine_for_test(engine.clone());
    let start = Instant::now();
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=working\x07");
    app.handle_event(AppEvent::PtyData(pane));
    app.detect_tick(start);
    assert_eq!(app.status[&pane].state, State::Working);
    engine.lock().unwrap().advance(b"\x1b]7501;state=done\x07");
    app.handle_event(AppEvent::PtyData(pane));
    let quiet = start + Duration::from_millis(200);
    app.detect_tick(quiet);
    assert_eq!(app.status[&pane].state, State::Working);
    assert_eq!(app.status[&pane].candidate, State::Done);
    assert!(app.next_runtime_deadline(quiet, false).is_some());
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=working\x07");
    app.handle_event(AppEvent::PtyData(pane));
    app.detect_tick(quiet + Duration::from_millis(500));
    app.detect_tick(quiet + QUIET_DWELL + Duration::from_millis(100));
    assert_eq!(app.status[&pane].state, State::Working);
    engine.lock().unwrap().advance(b"\x1b]7501;state=done\x07");
    app.handle_event(AppEvent::PtyData(pane));
    let next = quiet + QUIET_DWELL + Duration::from_millis(300);
    app.detect_tick(next);
    app.detect_tick(next + QUIET_DWELL + Duration::from_millis(100));
    assert_eq!(app.status[&pane].state, State::Done);
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=blocked\x07");
    app.handle_event(AppEvent::PtyData(pane));
    app.detect_tick(next + QUIET_DWELL + Duration::from_millis(300));
    assert_eq!(app.status[&pane].state, State::Blocked);
}

#[test]
fn osc7501_skips_state_rules_until_authority_is_cleared() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-skip-heuristics");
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
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_engine_for_test(engine.clone());
    app.proc_commands.insert(pane, vec!["pi".into()]);
    engine
        .lock()
        .unwrap()
        .advance(b"do you want to proceed\r\n\x1b]7501;state=working:app=codex\x07");
    app.handle_event(AppEvent::PtyData(pane));
    let before = detect::state_rule_evaluations_for_test();
    let now = Instant::now();
    app.detect_tick(now);
    assert_eq!(detect::state_rule_evaluations_for_test(), before);
    assert_eq!(app.status[&pane].agent, "pi");
    assert_eq!(app.status[&pane].state, State::Working);
    assert_eq!(app.status[&pane].state_source, "program_status");
    assert!(app.status[&pane].detected_bottom.is_empty());
    assert!(app.agent_prompt_is_ready(pane, false));
    assert!(!app.agent_prompt_is_ready(pane, true));
    assert_eq!(detect::state_rule_evaluations_for_test(), before);
    // Protocol-blocked evidence closes admission before PtyData/detect.
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=blocked\x07");
    assert!(!app.agent_prompt_is_ready(pane, false));
    assert_eq!(detect::state_rule_evaluations_for_test(), before);
    // Composer geometry remains required independently of idle/working.
    app.status.get_mut(&pane).unwrap().agent = "codex".into();
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=working\x07\x1b[2J\x1b[Htranscript");
    assert!(!app.agent_prompt_is_ready(pane, false));
    engine
        .lock()
        .unwrap()
        .advance("\x1b[2J\x1b[2;1H› ".as_bytes());
    assert!(app.agent_prompt_is_ready(pane, true));
    assert_eq!(detect::state_rule_evaluations_for_test(), before);
    // Without a successful process scan, retain bounded text identity
    // fallback without evaluating screen-state rules.
    app.proc_commands.remove(&pane);
    engine.lock().unwrap().advance(b"\x1b]2;Pi\x07");
    app.handle_event(AppEvent::PtyData(pane));
    app.detect_tick(now + Duration::from_millis(200));
    assert_eq!(app.status[&pane].agent, "pi");
    assert_eq!(app.status[&pane].identity_source, "osc_title");
    assert_eq!(detect::state_rule_evaluations_for_test(), before);
    // Clearing authority forces a fresh bounded screen read and fallback.
    app.proc_commands.insert(pane, vec!["pi".into()]);
    engine.lock().unwrap().advance(
        b"\x1b]2;\x07\x1b[2J\x1b[23;1Hdo you want to proceed\r\n\x1b]7501;state=clear\x07",
    );
    app.handle_event(AppEvent::PtyData(pane));
    app.detect_tick(now + Duration::from_millis(400));
    assert!(detect::state_rule_evaluations_for_test() > before);
    assert_eq!(app.status[&pane].state_source, "manifest_rule");
    assert_eq!(app.status[&pane].state, State::Blocked);
}

#[test]
fn osc7501_metadata_wake_survives_input_rearming() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-independent-wake");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let (input, _rx) = std::sync::mpsc::channel();
    let sender = crate::terminal::pty::InputSender::from(input);
    let (notify, received) = std::sync::mpsc::channel();
    sender.set_notice(pane, notify);
    let engine = create_engine(
        VtEngineKind::Alacritty,
        80,
        24,
        sender,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_engine_for_test(engine.clone());
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=working\x07");
    app.panes[&pane].mark_data_pending_for_test();
    app.handle_event(AppEvent::PtyData(pane));
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=blocked\x07");
    app.panes[&pane].rearm_pty_notify(); // input/wait used to strand report
    assert!(!app.panes[&pane].has_data_pending());
    for event in received.try_iter() {
        app.handle_event(event);
    }
    assert_eq!(
        app.status[&pane]
            .program_status
            .as_ref()
            .unwrap()
            .effective_projection()
            .unwrap()
            .0,
        State::Blocked
    );
    engine.lock().unwrap().advance(b"\x1b]7501;state=clear\x07");
    app.handle_event(received.recv_timeout(Duration::from_secs(1)).unwrap());
    assert!(app.status[&pane].program_status.is_none());
}

#[test]
fn osc7501_reported_result_is_not_live_agent_admission() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-live-admission");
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
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_engine_for_test(engine.clone());
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=done:app=claude\x07");
    app.handle_event(AppEvent::PtyData(pane));
    app.proc_commands.insert(pane, vec!["zsh".into()]);
    app.detect_tick(Instant::now());
    assert!(!app.is_agent_pane(pane));
    assert!(app.is_status_reporter_pane(pane));
    // A report cannot borrow a built-in agent's name without process proof.
    assert_eq!(app.status_reporter_label(pane), Some("program"));
    assert_eq!(
        app.agent_explanation(pane)["program_status"][0]["app"],
        "claude"
    );
    assert_eq!(
        app.agent_explanation(pane)["program_status"][0]["state"],
        "done"
    );
    assert!(app
        .resolve_agent_target(&json!({"target":"claude"}))
        .is_err());
    // A result has no authority to reject launch or acquire native capabilities.
    assert!(app.status[&pane]
        .program_status
        .as_ref()
        .unwrap()
        .has_current_reports());
    let (reply, received) = std::sync::mpsc::channel();
    app.start_agent_launch(
        "test".into(),
        json!({"pane":pane.0.to_string(),"name":"new-agent","kind":"pi","timeout_s":1}),
        reply,
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
    assert!(app.agent_starts.contains_key(&pane));
    assert!(received.try_recv().is_err());
    let store = app.status[&pane].program_status.as_ref().unwrap();
    assert!(!store.has_current_reports());
    assert_eq!(store.records().count(), 1, "launch preserves old results");
}

#[test]
fn osc7501_old_producer_binding_survives_new_agent_detection() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-producer-drift");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let root = app.panes[&pane]
        .child_pid
        .load(std::sync::atomic::Ordering::SeqCst);
    let (tx, _rx) = std::sync::mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        80,
        24,
        tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_engine_for_test(engine.clone());
    app.proc_commands.insert(pane, vec!["claude".into()]);
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=blocked:id=old\x07");
    app.handle_event(AppEvent::PtyData(pane));
    let now = Instant::now();
    app.detect_tick(now);
    assert_eq!(
        app.status[&pane].program_status_agent.as_deref(),
        Some("claude")
    );
    app.apply_proc_scan(Some(HashMap::from([(root, vec!["codex".into()])])));
    app.detect_tick(now + Duration::from_millis(200));
    assert_eq!(app.status[&pane].agent, "codex");
    assert_eq!(
        app.status[&pane].program_status_agent.as_deref(),
        Some("claude")
    );
    app.apply_proc_scan(Some(HashMap::from([(root, vec!["codex".into()])])));
    assert!(app.status[&pane].program_status.is_none());
    assert!(engine
        .lock()
        .unwrap()
        .program_status()
        .and_then(|status| status.state())
        .is_none());
}

#[test]
fn a_new_agent_does_not_inherit_the_status_of_an_exited_program() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-inherited-status");
    let Some(clock) = crate::platform::process_clock() else {
        return;
    };
    let minute = Duration::from_secs(60);
    // When the oldest process below the shell started, and whether the
    // report made in between survives.
    for (started, bound, kept) in [
        (Some(Some(clock + minute)), false, false),
        (Some(Some(clock + minute)), true, false),
        // A program may report right after it starts.
        (Some(Some(clock)), false, true),
        (Some(Some(clock.saturating_sub(minute))), false, true),
        (Some(None), false, true),
        (None, false, true),
    ] {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let root = app.panes[&pane]
            .child_pid
            .load(std::sync::atomic::Ordering::SeqCst);
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=blocked\x07");
        app.handle_event(AppEvent::PtyData(pane));
        if bound {
            // A session hook can name the agent before the next scan.
            app.status.get_mut(&pane).unwrap().program_status_agent = Some("claude".into());
        }
        app.proc_scan_requested = false;
        app.proc_child_started = started.map(|at| (root, at)).into_iter().collect();
        let running = vec!["zsh".to_string(), "claude".to_string()];
        app.apply_proc_scan(Some(HashMap::from([(root, running.clone())])));
        let current = |app: &App| {
            app.status[&pane]
                .program_status
                .as_ref()
                .is_some_and(|store| store.has_current_reports())
        };
        assert_eq!(current(&app), kept, "{started:?} bound={bound}");
        assert_eq!(
            app.proc_scan_requested,
            started.is_none(),
            "only a scan without start times is repeated"
        );
        if kept {
            continue;
        }
        // The agent's own report still counts.
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=working\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.proc_child_started = HashMap::from([(root, Some(clock.saturating_sub(minute)))]);
        app.apply_proc_scan(Some(HashMap::from([(root, running)])));
        assert!(current(&app));
    }
}

#[test]
fn a_blocked_program_in_another_workspace_is_listed_for_the_keyboard() {
    let _env = crate::persist::test_env("agents-elsewhere-program");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let reporter = app.layout().focus;
    let mut store = crate::terminal::program_status::ProgramStatusStore::default();
    store.apply(
        crate::terminal::program_status::parse_report(b"state=blocked:app=terraform").unwrap(),
    );
    let status = app.status.get_mut(&reporter).unwrap();
    status.program_status = Some(store);
    status.state = State::Blocked;
    assert!(app.is_status_reporter_pane(reporter));
    assert!(app.create_workspace_at(std::env::temp_dir()));
    app.agents_this_workspace = true;
    assert!(app
        .agent_dock_targets()
        .contains(&AgentDockTarget::Elsewhere(reporter)));
}

#[test]
fn osc7501_metadata_only_hint_updates_request_presentation() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-metadata-redraw");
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
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_engine_for_test(engine.clone());
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=blocked:msg=Zmlyc3Q=\x07");
    app.handle_event(AppEvent::PtyData(pane));
    let now = Instant::now();
    app.detect_tick(now);
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=blocked:msg=c2Vjb25k\x07");
    app.handle_event(AppEvent::PtyData(pane));
    assert!(
        app.detect_tick(now + Duration::from_millis(200)),
        "message-only metadata needs redraw"
    );
    assert_eq!(app.status[&pane].blocked_hint.as_deref(), Some("second"));
}

#[test]
fn osc7501_idle_is_not_a_completion_but_error_is_readable() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-result-sound");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.split_pane(pane, crate::layout::Axis::Col, true)
        .unwrap();
    let (tx, _rx) = std::sync::mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        80,
        24,
        tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_engine_for_test(engine.clone());
    app.config.notifications.sound_on_done = true;
    let now = Instant::now();
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=working\x07");
    app.handle_event(AppEvent::PtyData(pane));
    app.detect_tick(now);
    engine.lock().unwrap().advance(b"\x1b]7501;state=idle\x07");
    app.handle_event(AppEvent::PtyData(pane));
    app.detect_tick(now + Duration::from_millis(200));
    app.detect_tick(now + QUIET_DWELL + Duration::from_millis(300));
    assert_eq!(app.status[&pane].state, State::Idle);
    assert!(app.pending_sound.is_none());
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=working\x07");
    app.handle_event(AppEvent::PtyData(pane));
    app.detect_tick(now + Duration::from_secs(4));
    engine.lock().unwrap().advance(b"\x1b]7501;state=error\x07");
    app.handle_event(AppEvent::PtyData(pane));
    app.detect_tick(now + Duration::from_secs(5));
    app.detect_tick(now + Duration::from_secs(5) + QUIET_DWELL + Duration::from_millis(100));
    assert_eq!(app.status[&pane].state, State::Done);
    assert!(app.pending_sound.is_some());
    app.layout_mut().focus = pane;
    app.detect_tick(now + Duration::from_secs(8));
    app.detect_tick(now + Duration::from_secs(8) + QUIET_DWELL + Duration::from_millis(100));
    assert_eq!(app.status[&pane].state, State::Idle);
    assert_eq!(
        app.agent_explanation(pane)["program_status"][0]["state"],
        "error"
    );
}

#[test]
fn osc7501_exit_boundary_preserves_replacement_reports() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-replacement-reports");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let root = app.panes[&pane]
        .child_pid
        .load(std::sync::atomic::Ordering::SeqCst);
    let (tx, _rx) = std::sync::mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        80,
        24,
        tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_engine_for_test(engine.clone());
    app.proc_commands.insert(pane, vec!["claude".into()]);
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=blocked:id=old\x07");
    app.handle_event(AppEvent::PtyData(pane));
    let now = Instant::now();
    app.detect_tick(now);
    app.apply_proc_scan(Some(HashMap::from([(root, vec!["codex".into()])])));
    app.detect_tick(now + Duration::from_millis(200));
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=blocked:id=new\x07");
    app.handle_event(AppEvent::PtyData(pane));
    app.apply_proc_scan(Some(HashMap::from([(root, vec!["codex".into()])])));
    let store = app.status[&pane].program_status.as_ref().unwrap();
    assert_eq!(store.records().count(), 1);
    assert_eq!(store.records().next().unwrap().id, "new");
    app.detect_tick(now + Duration::from_millis(400));
    assert_eq!(app.status[&pane].state_source, "program_status");
    assert_eq!(
        app.status[&pane].program_status_agent.as_deref(),
        Some("codex")
    );
}

#[test]
fn osc7501_focused_explicit_result_still_plays_done_sound() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-focused-sound");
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
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_engine_for_test(engine.clone());
    app.config.notifications.sound_on_done = true;
    let mut now = Instant::now();
    for result in ["done", "error"] {
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=working\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now);
        engine
            .lock()
            .unwrap()
            .advance(format!("\x1b]7501;state={result}\x07").as_bytes());
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now + Duration::from_millis(200));
        app.detect_tick(now + QUIET_DWELL + Duration::from_millis(300));
        assert_eq!(app.status[&pane].state, State::Idle);
        assert!(
            app.pending_sound.take().is_some(),
            "focused {result} is explicit completion"
        );
        now += Duration::from_secs(4);
    }
}

#[test]
fn osc7501_old_result_does_not_chime_for_a_later_idle_job() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-old-result-sound");
    for (detect_old_result, detect_working) in [(true, true), (false, true), (false, false)] {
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
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        app.config.notifications.sound_on_done = true;
        let now = Instant::now();
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=done:id=old\x07");
        app.handle_event(AppEvent::PtyData(pane));
        if detect_old_result {
            app.detect_tick(now);
            assert_eq!(app.status[&pane].state, State::Idle);
            assert!(app.pending_sound.is_none());
            assert!(app.status[&pane].program_status_completed_through > 0);
        }
        // Also cover coalescing: a new stretch can start before detection
        // has ever seen the previous result. No OSC 133 clears it for us.
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=working:id=job\x07");
        app.handle_event(AppEvent::PtyData(pane));
        if detect_working {
            app.detect_tick(now + Duration::from_millis(200));
            assert_eq!(app.status[&pane].state, State::Working);
        }
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=idle:id=job\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now + Duration::from_millis(400));
        app.detect_tick(now + QUIET_DWELL + Duration::from_millis(500));
        assert_eq!(app.status[&pane].state, State::Idle);
        assert!(
            app.pending_sound.is_none(),
            "old result must not complete a later idle job (detected={detect_old_result}/{detect_working})"
        );
        // A real result in the next stretch still chimes exactly once.
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=working:id=job\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now + Duration::from_secs(4));
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=done:id=job\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now + Duration::from_millis(4200));
        app.detect_tick(now + Duration::from_secs(4) + QUIET_DWELL + Duration::from_millis(300));
        assert!(app.pending_sound.take().is_some());
        app.detect_tick(now + Duration::from_secs(8));
        assert!(app.pending_sound.is_none());
    }
}

#[test]
fn osc7501_detached_results_remain_unread_until_viewed() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-detached-result");
    for result in ["done", "error"] {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        engine
            .lock()
            .unwrap()
            .advance(format!("\x1b]7501;state={result}\x07").as_bytes());
        app.handle_event(AppEvent::PtyData(pane));
        let now = Instant::now();
        app.detect_tick_with(now, false);
        app.detect_tick_with(now + QUIET_DWELL + Duration::from_millis(200), false);
        assert!(app.status[&pane]
            .program_status
            .as_ref()
            .unwrap()
            .has_unread_done());
        assert_eq!(app.status[&pane].state, State::Done);
        assert!(!app.needs_fast_runtime_tick(now + Duration::from_secs(3)));
        app.detect_tick_with(now + Duration::from_secs(4), true);
        assert!(!app.status[&pane]
            .program_status
            .as_ref()
            .unwrap()
            .has_unread_done());
        app.detect_tick_with(
            now + Duration::from_secs(4) + QUIET_DWELL + Duration::from_millis(200),
            true,
        );
        assert_eq!(app.status[&pane].state, State::Idle);
    }
}

#[test]
fn osc7501_exited_results_do_not_override_replacement_agent() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-replacement-state");
    for producer in [None, Some("claude")] {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let root = app.panes[&pane]
            .child_pid
            .load(std::sync::atomic::Ordering::SeqCst);
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        if let Some(producer) = producer {
            app.proc_commands.insert(pane, vec![producer.into()]);
        }
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=done:id=old\x07");
        app.handle_event(AppEvent::PtyData(pane));
        let now = Instant::now();
        app.detect_tick_with(now, false);
        let shell = app.panes[&pane].command.clone();
        app.apply_proc_scan(Some(HashMap::from([(root, vec![shell.clone()])])));
        app.apply_proc_scan(Some(HashMap::from([(root, vec![shell])])));
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b[2J\x1b[HWorking (esc to interrupt)");
        app.handle_event(AppEvent::PtyData(pane));
        app.apply_proc_scan(Some(HashMap::from([(root, vec!["codex".into()])])));
        app.detect_tick(now + Duration::from_millis(200));
        assert_eq!(app.status[&pane].agent, "codex");
        assert_eq!(app.status[&pane].state, State::Working);
        assert_ne!(app.status[&pane].state_source, "program_status");
        assert!(app.status[&pane]
            .program_status
            .as_ref()
            .unwrap()
            .has_unread_done());
        assert_eq!(
            app.agent_explanation(pane)["program_status"][0]["state"],
            "done"
        );
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b[2J\x1b[HTrust this folder?\r\nTrust and continue\r\nenter continue");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now + Duration::from_millis(400));
        assert_eq!(app.status[&pane].state, State::Blocked);
        // New protocol reports must restore authority, not remain suppressed.
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=working:id=new\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now + Duration::from_millis(600));
        assert_eq!(app.status[&pane].state_source, "program_status");
        assert_eq!(app.status[&pane].state, State::Working);
    }
}

#[test]
fn osc7501_exited_results_do_not_bypass_replacement_prompt_checks() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-replacement-prompt");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let root = app.panes[&pane]
        .child_pid
        .load(std::sync::atomic::Ordering::SeqCst);
    let (tx, _rx) = std::sync::mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        80,
        24,
        tx,
        1024 * 1024,
        PaneAppearance::default(),
    );
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_engine_for_test(engine.clone());
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=done:id=old\x07");
    app.handle_event(AppEvent::PtyData(pane));
    let now = Instant::now();
    app.detect_tick_with(now, false);
    let shell = app.panes[&pane].command.clone();
    app.apply_proc_scan(Some(HashMap::from([(root, vec![shell.clone()])])));
    app.apply_proc_scan(Some(HashMap::from([(root, vec![shell])])));
    app.apply_proc_scan(Some(HashMap::from([(root, vec!["pi".into()])])));
    app.detect_tick(now + Duration::from_millis(200));
    assert_eq!(app.status[&pane].agent, "pi");
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b[2J\x1b[22HAllow this command?\r\nenter to select, esc to cancel");
    app.handle_event(AppEvent::PtyData(pane));
    app.detect_tick(now + Duration::from_millis(400));
    assert_eq!(app.status[&pane].state, State::Blocked);
    assert!(engine
        .lock()
        .unwrap()
        .program_status()
        .and_then(|status| status.state())
        .is_some());
    assert!(!app.agent_prompt_is_ready(pane, false));
    // A fresh blocked report keeps refusing input under restored authority.
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b]7501;state=blocked:id=new\x07");
    app.handle_event(AppEvent::PtyData(pane));
    app.detect_tick(now + Duration::from_millis(400));
    assert!(!app.agent_prompt_is_ready(pane, false));
}

#[test]
fn osc7501_integration_hidden_results_are_not_acknowledged() {
    use crate::terminal::appearance::PaneAppearance;
    use crate::terminal::vt::{create_engine, VtEngineKind};
    let _env = crate::persist::test_env("osc7501-hidden-result");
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
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_engine_for_test(engine.clone());
    app.dispatch(
        "agent.report",
        &json!({"pane":pane.0.to_string(),"source":"test/hook","agent":"pi","status":"working"}),
    )
    .unwrap();
    engine.lock().unwrap().advance(b"\x1b]7501;state=error\x07");
    app.handle_event(AppEvent::PtyData(pane));
    let now = Instant::now();
    app.detect_tick(now);
    assert!(app.status[&pane]
        .program_status
        .as_ref()
        .unwrap()
        .has_unread_done());
    app.split_pane(pane, crate::layout::Axis::Col, true)
        .unwrap();
    app.dispatch(
        "agent.release",
        &json!({"pane":pane.0.to_string(),"source":"test/hook"}),
    )
    .unwrap();
    app.detect_tick(now + Duration::from_millis(200));
    app.detect_tick(now + QUIET_DWELL + Duration::from_millis(300));
    assert_eq!(app.status[&pane].state, State::Done);
}
