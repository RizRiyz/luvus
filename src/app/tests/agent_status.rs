use super::*;

#[test]
fn failed_process_scan_keeps_cache_but_releases_stale_detection_evidence() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.proc_commands.insert(pane, vec!["zsh".into()]);
    app.runtime_clients_attached = true;
    app.status.get_mut(&pane).unwrap().force_detect = false;
    assert_eq!(app.running_for_detection(pane), &["zsh"]);

    assert!(!app.apply_proc_scan(None));
    assert_eq!(app.proc_commands.get(&pane).unwrap(), &["zsh"]);
    assert!(app.running_for_detection(pane).is_empty());
    assert!(app.status.get(&pane).unwrap().force_detect);

    assert!(!app.apply_proc_scan(Some(HashMap::new())));
    app.proc_commands.insert(pane, vec!["zsh".into()]);
    assert_eq!(app.running_for_detection(pane), &["zsh"]);
}

#[test]
fn detect_tick_keeps_session_brand_when_screen_lacks_name() {
    // Regression: a pane with a resolved agent_session (from the integration
    // hook / disk discovery) must keep its brand — e.g. "claude" — even when
    // the on-screen banner doesn't contain the word "claude" that moment, so
    // classify() falls back to the bare shell name. Otherwise the reported
    // agent identity shown to UI/API consumers flaps to "zsh".
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let focus = app.layout().focus;

    let (reply, _r) = mpsc::channel();
    app.handle_api(&ApiRequest {
        id: "1".into(),
        method: "pane.report_session".into(),
        params: json!({"pane": focus.0.to_string(), "agent": "claude", "session_id": "abc-123"}),
        reply,
    });
    // A fresh shell pane's grid holds no "claude" banner, so the detect tick's
    // classify() falls back to the shell command — the exact trigger.
    app.detect_tick(Instant::now());
    assert_eq!(app.status.get(&focus).unwrap().agent, "claude");
}

#[test]
fn detect_tick_dirties_when_an_idle_non_resumable_agent_appears() {
    let _env = crate::persist::test_env("idle-agent-sidebar-dirty");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let focus = app.layout().focus;
    assert!(
        !crate::agent::is_resumable("aider"),
        "the regression needs an agent whose identity is visible but not persisted"
    );

    app.proc_commands.insert(focus, vec!["aider".into()]);
    let now = Instant::now();
    app.last_detect_at = now - Duration::from_secs(1);
    app.last_proc_at = now;
    app.last_sessions_at = now;
    app.session_dirty = false;

    assert!(
        app.detect_tick(now),
        "an idle identity change adds a sidebar row and must request a frame"
    );
    assert_eq!(app.status.get(&focus).unwrap().agent, "aider");
    assert!(
        !app.session_dirty,
        "a non-resumable identity repaint does not create persistence work"
    );
}

#[test]
fn unchanged_panes_reuse_cached_detection_text() {
    let _env = crate::persist::test_env("detect-generation-cache");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let first = Instant::now();

    // Give the pane a deterministic engine. Its real shell reader keeps its
    // old engine, so stray output between ticks cannot race the extraction
    // counts; only the explicit advance below changes the generation.
    use std::sync::{Arc, Mutex};
    let (response_tx, _response_rx) = std::sync::mpsc::channel();
    app.panes.get_mut(&pane).unwrap().engine = Arc::new(Mutex::new(
        crate::terminal::vt::alacritty::AlacrittyEngine::new(
            80,
            24,
            response_tx,
            crate::config::SCROLLBACK_BYTES_DEFAULT,
        ),
    ));

    app.detect_tick(first);
    let extracted = app.detection_extractions;
    assert!(extracted > 0, "the first tick inspects every pane");

    app.detect_tick(first + Duration::from_millis(200));
    assert_eq!(
        app.detection_extractions, extracted,
        "an unchanged pane does not rebuild title or bottom text"
    );
    assert!(app.detection_skips > 0);

    if let Some(pane) = app.panes.get(&pane) {
        pane.engine.lock().unwrap().advance(b"new output\r\n");
    }
    app.detect_tick(first + Duration::from_millis(400));
    assert_eq!(app.detection_extractions, extracted + 1);
}

#[test]
fn working_agent_shows_filled_status() {
    use ratatui::{backend::TestBackend, Terminal};
    // Isolate `$LUVUS_HOME`: with the developer's real config a different
    // dock layout can push the AGENTS rows out of view, so the status is
    // never drawn and this fails depending on test order.
    let _env = crate::persist::test_env("spinner");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    // Make the default pane a working "claude" agent so it lists as active.
    let pid = *app.panes.keys().next().unwrap();
    let mut ps = PaneStatus::new("claude".into());
    ps.state = crate::ui::theme::State::Working;
    app.status.insert(pid, ps);

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let buf = term.backend().buffer();
    let rows = (0..buf.area.height)
        .map(|r| {
            (0..buf.area.width)
                .map(|c| buf.cell((c, r)).map(|cell| cell.symbol()).unwrap_or(" "))
                .collect::<String>()
        })
        .collect::<Vec<_>>();
    assert!(
        rows.iter()
            .any(|row| row.contains("● working") && row.contains("claude")),
        "a working agent shows a static filled status marker"
    );
}

// An agent that finishes a working stretch (Working → Idle) queues the
// selected completion cue, whether or not its pane is focused.
#[test]
fn agent_finish_plays_sound() {
    let _env = crate::persist::test_env("chime");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    // The chime is optional: both sounds ship disabled.
    assert!(
        !app.config.notifications.sound_on_done && !app.config.notifications.sound_on_blocked,
        "sounds are off by default"
    );
    app.config.notifications.sound_on_done = true;

    let pid = *app.panes.keys().next().unwrap();
    let now = std::time::Instant::now() + std::time::Duration::from_millis(200);
    let mut ps = PaneStatus::new("claude".into());
    ps.state = crate::ui::theme::State::Working; // currently working
    ps.candidate = crate::ui::theme::State::Idle; // wants idle…
    ps.candidate_since = now - std::time::Duration::from_secs(5); // …and has held long enough
    ps.last_activity = now - std::time::Duration::from_secs(5); // quiet → classifies Idle
    ps.agent_session = Some(AgentSession {
        agent: "claude".into(),
        session_id: "s".into(),
    });
    app.status.insert(pid, ps);

    assert!(app.pending_sound.is_none());
    app.detect_tick(now);
    assert_eq!(
        app.pending_sound.map(|signal| signal.cue),
        Some(crate::sound::SoundCue::Done),
        "an agent finishing its working stretch plays the chime"
    );
}

// docs/07 regression: scrolling a pane back into history must never report
// the agent as working. Scrollback preserves the spinner / "esc to interrupt"
// frames of earlier turns, so reading the *scrolled* viewport made an idle
// agent flip to Working the moment the user scrolled up to read something.
#[test]
fn scrolling_back_does_not_read_as_working() {
    use crate::ui::theme::State;
    let _env = crate::persist::test_env("scroll-state");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;

    // An earlier turn printed a spinner + interrupt hint; it has long since
    // scrolled off, and the live screen is a quiet prompt.
    if let Some(p) = app.panes.get(&id) {
        if let Ok(mut e) = p.engine.lock() {
            e.advance("⠹ Thinking… (esc to interrupt)\r\n".as_bytes());
            for i in 0..60 {
                e.advance(format!("output line {i}\r\n").as_bytes());
            }
            e.advance(b"$ \r\n");
        }
    }
    {
        let s = app.status.get_mut(&id).unwrap();
        s.agent = "claude".into();
        s.state = State::Idle;
        s.last_activity = std::time::Instant::now() - Duration::from_secs(5);
    }
    let t0 = std::time::Instant::now();
    app.detect_tick(t0);
    assert_eq!(
        app.status.get(&id).unwrap().state,
        State::Idle,
        "a quiet agent starts idle"
    );

    // Scroll up until that old marker is genuinely back on screen.
    if let Some(p) = app.panes.get(&id) {
        p.scroll(60);
    }
    app.detection_dirty.insert(id);
    let visible = app
        .panes
        .get(&id)
        .and_then(|p| p.engine.lock().ok().map(|e| e.visible_rows().join("\n")))
        .unwrap_or_default();
    assert!(
        visible.contains("esc to interrupt"),
        "precondition: the stale marker is visible in the scrolled viewport"
    );

    // It is on screen, but it is history — the agent is still idle.
    app.detect_tick(t0 + Duration::from_millis(200));
    assert_eq!(
        app.status.get(&id).unwrap().state,
        State::Idle,
        "scrolling into history must not report the agent as working"
    );
}

// docs/07 regression: switching tabs / clicking into an agent pane makes the
// agent repaint, and that repaint rarely contains the agent's own name. The
// pane's identity has to stay sticky, or it gets re-classified as a plain
// shell and the repaint's output reads as "working".
#[test]
fn repaint_without_the_agent_name_stays_idle() {
    use crate::ui::theme::State;
    let _env = crate::persist::test_env("repaint-identity");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;

    // The pane is a known agent (as a hook or disk discovery would bind it)…
    {
        let s = app.status.get_mut(&id).unwrap();
        s.agent = "claude".into();
        s.state = State::Idle;
    }
    // …and it repaints a prompt box that never says "claude" and has no
    // working marker — exactly what a tab switch produces.
    if let Some(p) = app.panes.get(&id) {
        if let Ok(mut e) = p.engine.lock() {
            let mut buf = vec![b'\n'; 20];
            buf.extend_from_slice(b"> \r\n  ? for shortcuts\r\n");
            e.advance(&buf);
        }
    }
    let now = std::time::Instant::now();
    app.status.get_mut(&id).unwrap().last_activity = now; // the repaint is output

    app.detect_tick(now);
    assert_eq!(
        app.status.get(&id).unwrap().state,
        State::Idle,
        "a repaint must not read as the agent working"
    );
    assert_eq!(
        app.status.get(&id).unwrap().agent,
        "claude",
        "and the pane keeps its identity"
    );
}

// docs/07: the same recent output reads Idle while the user is typing (echo)
// but Working when the agent is generating (no recent input).
#[test]
fn typing_is_not_mistaken_for_agent_working() {
    use crate::ui::theme::State;
    let _env = crate::persist::test_env("typing");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    let now = std::time::Instant::now() + std::time::Duration::from_millis(200);

    // There is recent output on the pane either way (fresh last_activity).
    app.status.get_mut(&id).unwrap().state = State::Idle;
    app.status.get_mut(&id).unwrap().last_activity = now;

    // The user just typed: the recent output is keystroke echo → stays Idle.
    app.status.get_mut(&id).unwrap().last_input = now;
    app.detection_dirty.insert(id);
    app.detect_tick(now);
    assert_eq!(
        app.status.get(&id).unwrap().state,
        State::Idle,
        "typing echo must not read as agent working"
    );

    // No recent input: the same fresh output is the agent generating → Working.
    let later = now + std::time::Duration::from_millis(150);
    app.status.get_mut(&id).unwrap().last_activity = later;
    app.status.get_mut(&id).unwrap().last_input = now - std::time::Duration::from_secs(5);
    app.detection_dirty.insert(id);
    app.detect_tick(later);
    assert_eq!(
        app.status.get(&id).unwrap().state,
        State::Working,
        "output without recent typing is the agent working"
    );
}

// docs/07: switching to a tab whose panes resize repaints the agent; that
// burst must not flip an idle pane to a lingering "working". Detection is
// frozen for `RESIZE_GRACE` after a resize, then resumes normally.
#[test]
fn resize_grace_expiry_wakes_and_reclassifies_once() {
    use crate::ui::theme::State;
    let _env = crate::persist::test_env("resize-grace");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    let t0 = std::time::Instant::now() + std::time::Duration::from_millis(200);

    // Recent output, no recent typing → the pane *wants* Working, but it was
    // just resized (switched into this tab), so it's inside the grace window.
    {
        let s = app.status.get_mut(&id).unwrap();
        s.state = State::Idle;
        s.last_activity = t0;
        s.last_input = t0 - std::time::Duration::from_secs(5);
        s.last_resize = Some(t0);
    }
    app.detection_dirty.insert(id);
    app.detect_tick(t0);
    assert_eq!(
        app.status.get(&id).unwrap().state,
        State::Idle,
        "a repaint right after a resize must not flip the pane to working"
    );

    let considered = app.detection_panes_considered;

    // Past the grace window the same reading commits normally.
    let t1 = t0 + RESIZE_GRACE + std::time::Duration::from_millis(150);
    {
        let s = app.status.get_mut(&id).unwrap();
        s.last_activity = t1;
        s.last_input = t1 - std::time::Duration::from_secs(5);
    }
    assert_eq!(
        app.next_runtime_deadline(t1, false),
        Some(t1),
        "expired resize grace is a due event even without a TUI"
    );
    app.detect_tick(t1);
    assert_eq!(
        app.status.get(&id).unwrap().state,
        State::Working,
        "once the grid settles, a genuinely active pane reads working again"
    );
    assert_eq!(app.status.get(&id).unwrap().last_resize, None);
    assert_eq!(app.detection_panes_considered, considered + 1);
}

#[test]
fn blocked_transition_plays_sound_when_enabled() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    // Drive the pane's screen to a permission prompt so detection sees
    // Blocked. Newlines push it to the bottom rows that detection scans.
    if let Some(p) = app.panes.get(&id) {
        if let Ok(mut e) = p.engine.lock() {
            let mut buf = vec![b'\n'; 30];
            buf.extend_from_slice(b"Do you want to proceed? (y/n) ");
            e.advance(&buf);
        }
    }
    // The chime only rings for agent panes.
    app.status.get_mut(&id).unwrap().agent_session = Some(AgentSession {
        agent: "claude".into(),
        session_id: "s".into(),
    });

    // Successive ticks must each clear the detection cadence gate (~100ms),
    // so drive them with explicitly advancing instants.
    let t0 = std::time::Instant::now();

    // Off by default: the same transition stays silent.
    app.status.get_mut(&id).unwrap().state = State::Idle;
    app.detect_tick(t0);
    assert!(
        app.pending_sound.is_none(),
        "sound on blocked is off by default"
    );

    // Enabled → a transition to Blocked rings once…
    app.config.notifications.sound_on_blocked = true;
    app.status.get_mut(&id).unwrap().state = State::Idle; // re-run the transition
    app.detect_tick(t0 + Duration::from_millis(200));
    assert_eq!(
        app.pending_sound.map(|signal| signal.cue),
        Some(crate::sound::SoundCue::Blocked),
        "blocked transition rings when enabled"
    );

    // …and is disarmed: a flap back into Blocked doesn't ring again until
    // the user looks at the pane (focus re-arms; this pane is focused, so
    // simulate the unfocused case by moving focus away).
    app.pending_sound = None;
    let bogus = PaneId::alloc();
    app.layout_mut().focus = bogus; // unfocused → no auto re-arm
    app.status.get_mut(&id).unwrap().state = State::Idle;
    app.detect_tick(t0 + Duration::from_millis(400));
    assert!(
        app.pending_sound.is_none(),
        "an ignored prompt doesn't ring twice"
    );
}

#[test]
fn claude_prompt_methods_reject_theme_picker_but_accept_live_composer() {
    let _env = crate::persist::test_env("claude-prompt-readiness");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(40, 40, tx).unwrap();
    let id = app.layout().focus;
    app.status.get_mut(&id).unwrap().agent = "claude".into();
    {
        let mut engine = app.panes.get(&id).unwrap().engine.lock().unwrap();
        engine.advance(b"\x1b[2J\x1b[HChoose the text style that looks best\x1b[7;1H\xe2\x9d\xaf 2. Dark mode\x1b[7;4H");
    }
    {
        let status = app.status.get_mut(&id).unwrap();
        status.prompt_evidence = crate::detect::PromptEvidence::Ready;
        status.last_resize = Some(Instant::now());
        status.force_detect = true;
    }
    app.detection_dirty.insert(id);
    app.detect_tick(Instant::now());
    assert_eq!(
        app.status.get(&id).unwrap().prompt_evidence,
        crate::detect::PromptEvidence::Unknown,
    );
    assert!(!app.agent_prompt_is_ready(id, false));

    let target = id.0.to_string();
    let sent = api_call(
        &mut app,
        "agent.send",
        json!({"target":target,"text":"hello"}),
    );
    assert_eq!(sent["error"]["code"], "agent_not_ready");

    let (reply, response) = mpsc::channel();
    app.start_agent_prompt(
        "test".into(),
        json!({"target":target,"text":"hello"}),
        reply,
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
    let prompted: serde_json::Value = serde_json::from_str(&response.recv().unwrap()).unwrap();
    assert_eq!(prompted["error"]["code"], "agent_not_ready");

    let rail = "─".repeat(40);
    // A completed old composer followed by an unrelated interaction has
    // the same rail geometry as divider text inside a live prompt. Without
    // lifecycle evidence, that ambiguous screen must remain closed.
    {
        let mut engine = app.panes.get(&id).unwrap().engine.lock().unwrap();
        engine.advance(
            format!("\x1b[2J\x1b[1;1H{rail}\x1b[2;1H❯ old prompt\x1b[3;1H{rail}\x1b[32;1HUnrelated interaction\x1b[34;1H{rail}\x1b[32;8H")
                .as_bytes(),
        );
    }
    assert!(!app.agent_prompt_is_ready(id, false));

    // A real multiline composer may contain a full-width divider directly
    // after the prompt. The Stop hook identifies it as the current input
    // region without relying on visible-text heuristics.
    {
        let mut engine = app.panes.get(&id).unwrap().engine.lock().unwrap();
        engine.advance(
            format!("\x1b[2J\x1b[1;1H{rail}\x1b[2;1H❯\u{a0} input\x1b[3;1H{rail}\x1b[5;1Hmore input\x1b[36;1H{rail}\x1b[24;3H")
                .as_bytes(),
        );
    }
    assert!(!app.agent_prompt_is_ready(id, false));
    let reported = api_call(
        &mut app,
        "pane.report_event",
        json!({"pane":target,"agent":"claude","kind":"Notification","notification_type":"idle_prompt"}),
    );
    assert_eq!(reported["result"]["type"], "ok");
    assert!(
        !app.agent_prompt_is_ready(id, false),
        "idle notification alone does not establish composer readiness"
    );
    let reported = api_call(
        &mut app,
        "pane.report_event",
        json!({"pane":target,"agent":"claude","kind":"Stop"}),
    );
    assert_eq!(reported["result"]["type"], "ok");
    assert!(app.agent_prompt_is_ready(id, false));
    assert!(app.agent_prompt_is_ready(id, true));
    for notification_type in ["idle_prompt", "auth_success", "", "future_notification"] {
        let sequence = crate::ipc::api::current_sequence(&app.events);
        let reported = api_call(
            &mut app,
            "pane.report_event",
            json!({"pane":target,"agent":"claude","kind":"Notification","notification_type":notification_type}),
        );
        assert_eq!(reported["result"]["type"], "ok");
        let events = crate::ipc::api::replayed_events_after(&app.events, sequence);
        let hook = events
            .iter()
            .find(|event| event["event"] == "agent.hook")
            .unwrap();
        assert_eq!(hook["data"]["notification_type"], notification_type);
        assert!(app.agent_prompt_is_ready(id, false), "{notification_type}");
        assert!(app.agent_prompt_is_ready(id, true), "{notification_type}");
    }
    let (input_tx, input_rx) = mpsc::channel();
    app.panes
        .get_mut(&id)
        .unwrap()
        .replace_input_sender_for_test(input_tx);
    let sent = api_call(
        &mut app,
        "agent.send",
        json!({"target":target,"text":"hello","strict":true}),
    );
    assert_eq!(sent["result"]["pane"], id.0.to_string());
    assert!(matches!(
        input_rx.try_recv().unwrap(),
        crate::terminal::pty::InputAction::Submit { .. }
    ));
    let (reply, response) = mpsc::channel();
    app.start_agent_prompt(
        "strict-ready".into(),
        json!({"target":target,"text":"hello again","strict":true}),
        reply,
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
    let prompted: serde_json::Value = serde_json::from_str(&response.recv().unwrap()).unwrap();
    assert_eq!(prompted["result"]["submitted"], true);
    assert!(matches!(
        input_rx.try_recv().unwrap(),
        crate::terminal::pty::InputAction::Submit { .. }
    ));

    let reported = api_call(
        &mut app,
        "pane.report_event",
        json!({"pane":target,"agent":"claude","kind":"UserPromptSubmit"}),
    );
    assert_eq!(reported["result"]["type"], "ok");
    assert!(
        !app.agent_prompt_is_ready(id, false),
        "prompt submission clears ambiguous composer readiness"
    );
    for notification_type in [
        "permission_prompt",
        "elicitation_dialog",
        "elicitation_url_dialog",
    ] {
        api_call(
            &mut app,
            "pane.report_event",
            json!({"pane":target,"agent":"claude","kind":"Stop"}),
        );
        assert!(app.agent_prompt_is_ready(id, true));
        api_call(
            &mut app,
            "pane.report_event",
            json!({"pane":target,"agent":"claude","kind":"Notification","notification_type":notification_type}),
        );
        assert!(!app.agent_prompt_is_ready(id, false), "{notification_type}");
        assert!(!app.agent_prompt_is_ready(id, true), "{notification_type}");
    }
}

#[test]
fn opencode_prompt_methods_wait_for_live_composer() {
    let _env = crate::persist::test_env("opencode-prompt-readiness");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(40, 20, tx).unwrap();
    let id = app.layout().focus;
    app.status.get_mut(&id).unwrap().agent = "opencode".into();
    let (input_tx, input_rx) = mpsc::channel();
    app.panes
        .get_mut(&id)
        .unwrap()
        .replace_input_sender_for_test(input_tx);
    let target = id.0.to_string();

    assert!(!app.agent_prompt_is_ready(id, false));
    let sent = api_call(
        &mut app,
        "agent.send",
        json!({"target":target,"text":"too early"}),
    );
    assert_eq!(sent["error"]["code"], "agent_not_ready");
    let (reply, response) = mpsc::channel();
    app.start_agent_prompt(
        "before-composer".into(),
        json!({"target":target,"text":"too early"}),
        reply,
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
    let prompted: serde_json::Value = serde_json::from_str(&response.recv().unwrap()).unwrap();
    assert_eq!(prompted["error"]["code"], "agent_not_ready");
    assert!(input_rx.try_recv().is_err(), "startup must queue no input");

    {
        let mut engine = app.panes.get(&id).unwrap().engine.lock().unwrap();
        for row in 10..=13 {
            engine.advance(format!("\x1b[{row};5H┃").as_bytes());
        }
        engine.advance(b"\x1b[11;8H");
    }
    assert!(!app.agent_prompt_is_ready(id, false));
    let (reply, response) = mpsc::channel();
    app.start_agent_prompt(
        "partial-composer".into(),
        json!({"target":target,"text":"still too early"}),
        reply,
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
    let prompted: serde_json::Value = serde_json::from_str(&response.recv().unwrap()).unwrap();
    assert_eq!(prompted["error"]["code"], "agent_not_ready");
    assert!(
        input_rx.try_recv().is_err(),
        "partial box must queue no input"
    );

    {
        let mut engine = app.panes.get(&id).unwrap().engine.lock().unwrap();
        engine.advance(format!("\x1b[14;5H╹{}\x1b[11;8H", "▀".repeat(35)).as_bytes());
    }
    assert!(app.agent_prompt_is_ready(id, false));
    assert!(app.agent_prompt_is_ready(id, true));
    let (reply, response) = mpsc::channel();
    app.start_agent_prompt(
        "after-composer".into(),
        json!({"target":target,"text":"hello"}),
        reply,
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
    let prompted: serde_json::Value = serde_json::from_str(&response.recv().unwrap()).unwrap();
    assert_eq!(prompted["result"]["submitted"], true);
    assert!(matches!(
        input_rx.try_recv().unwrap(),
        crate::terminal::pty::InputAction::Submit { .. }
    ));
}

// A bursty/streaming agent has long pauses *within* one turn. The debounce
// (QUIET_DWELL) must hold the status at Working through those pauses and
// only commit Done — and chime — on sustained quiet, once per real finish.
#[test]
fn done_chime_debounced_and_rings_per_finish() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.config.notifications.sound_on_done = true;
    let id = app.layout().focus;
    // The chime only rings for agent panes.
    app.status.get_mut(&id).unwrap().agent_session = Some(AgentSession {
        agent: "claude".into(),
        session_id: "s".into(),
    });
    // Treat the pane as unfocused so it can reach the Done state.
    let bogus = PaneId::alloc();
    app.layout_mut().focus = bogus;

    let t0 = std::time::Instant::now();
    // Drive the state through the *real* detection path. An agent is Working
    // only while a marker is on screen — raw output does not imply work (see
    // `repaint_without_the_agent_name_stays_idle`) — so paint and clear a
    // spinner rather than just poking `last_activity`.
    // Newlines scroll the previous marker away and land the new text in the
    // bottom rows, which is the region detection actually scans.
    let paint = |app: &mut App, text: &str| {
        {
            if let Some(p) = app.panes.get(&id) {
                if let Ok(mut e) = p.engine.lock() {
                    let mut buf = vec![b'\n'; 30];
                    buf.extend_from_slice(text.as_bytes());
                    e.advance(&buf);
                }
            }
        }
        // Production output reaches detection through `PtyData`, which marks
        // the pane dirty. This direct VT mutation must model the same event.
        app.detection_dirty.insert(id);
    };
    let go_working = |app: &mut App, base: std::time::Instant| {
        paint(app, "⠋ Thinking… (esc to interrupt)\r\n");
        app.status.get_mut(&id).unwrap().last_activity = base;
    };
    // Marker gone + stale output → the pane reads raw-Idle.
    let go_quiet = |app: &mut App, base: std::time::Instant| {
        paint(app, "> \r\n");
        app.status.get_mut(&id).unwrap().last_activity =
            base - ACTIVITY_WINDOW - Duration::from_millis(50);
    };
    let state = |app: &App| app.status.get(&id).unwrap().state;

    // Prime: the pane was Working.
    {
        let s = app.status.get_mut(&id).unwrap();
        s.state = State::Working;
        s.prev_working = true;
    }

    // (1) A pause shorter than the dwell must NOT flip to Done — the whole
    // point: status stays steady through a streaming gap, and no bell.
    go_quiet(&mut app, t0);
    app.detect_tick(t0); // candidate=Done, but not yet committed
    app.detect_tick(t0 + Duration::from_millis(500));
    assert_eq!(state(&app), State::Working, "a short pause stays Working");
    assert!(app.pending_sound.is_none(), "a short pause does not chime");

    // (2) Sustained quiet past the dwell → Done, chiming.
    app.detect_tick(t0 + QUIET_DWELL + Duration::from_millis(100));
    assert_eq!(state(&app), State::Done, "sustained quiet commits Done");
    assert_eq!(
        app.pending_sound.map(|signal| signal.cue),
        Some(crate::sound::SoundCue::Done),
        "a genuine completion chimes"
    );

    // (3) Work again, then complete again → a second genuine finish chimes
    // too (the chime is per finish; the debounce is what stops mid-turn
    // pauses from ringing).
    app.pending_sound = None;
    let t1 = t0 + QUIET_DWELL + Duration::from_millis(300);
    go_working(&mut app, t1); // spinner back on screen → Working
    app.detect_tick(t1); // commits Working instantly
    assert_eq!(
        state(&app),
        State::Working,
        "activity returns to Working at once"
    );
    go_quiet(&mut app, t1);
    app.detect_tick(t1 + QUIET_DWELL + Duration::from_millis(100)); // arm candidate=Done
    app.detect_tick(t1 + 2 * QUIET_DWELL + Duration::from_millis(200)); // commit Done
    assert_eq!(
        state(&app),
        State::Done,
        "second completion still reaches Done"
    );
    assert_eq!(
        app.pending_sound.map(|signal| signal.cue),
        Some(crate::sound::SoundCue::Done),
        "each real finish chimes"
    );
}
