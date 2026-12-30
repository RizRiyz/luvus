use super::*;

#[test]
fn agent_session_persists_and_resumes() {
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
    assert!(app.status.get(&focus).unwrap().agent_session.is_some());

    let json = serde_json::to_string(&persist::snapshot(&app)).unwrap();
    let snap: SessionSnapshot = serde_json::from_str(&json).unwrap();
    let (tx2, _rx2) = mpsc::channel();
    let restored = App::from_snapshot(snap, tx2).expect("restore");
    let rid = restored.layout().focus;
    let sess = restored
        .status
        .get(&rid)
        .unwrap()
        .agent_session
        .as_ref()
        .unwrap();
    assert_eq!(sess.agent, "claude");
    assert_eq!(sess.session_id, "abc-123");
}

#[test]
fn reported_session_usage_is_validated_ordered_and_scan_safe() {
    let _env = crate::persist::test_env("reported-session-usage");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let valid = json!({
        "pane": pane.0.to_string(),
        "agent": "opencode",
        "session_id": "ses_live",
        "usage": {
            "model": "anthropic/claude-sonnet-4",
            "tokens_in": 1200,
            "tokens_out": 340,
            "cache_read": 800,
            "cache_write": 40,
            "cost": 0.42,
            "updated_at": 1000
        }
    });
    let response = api_call(&mut app, "pane.report_session", valid);
    assert_eq!(response["result"]["type"], "ok");

    let key = crate::mission::UsageKey::new("opencode", "ses_live");
    let usage = app.agent_usage.get(&key).unwrap();
    assert_eq!(
        (usage.tokens_in, usage.tokens_out, usage.cache),
        (1200, 340, 840)
    );
    assert_eq!(usage.cost, Some(0.42));
    assert_eq!(app.reported_usage[&key].pane, pane);

    let mut stale = json!({
        "pane": pane.0.to_string(), "agent": "opencode", "session_id": "ses_live",
        "usage": {
            "model": "wrong", "tokens_in": 1, "tokens_out": 1,
            "cache_read": 0, "cache_write": 0, "cost": 1.0, "updated_at": 999
        }
    });
    let response = api_call(&mut app, "pane.report_session", stale.clone());
    assert_eq!(response["error"]["code"], "stale_report");
    assert_eq!(app.agent_usage[&key].tokens_in, 1200);

    stale["usage"]["tokens_in"] = json!(1.5);
    stale["usage"]["updated_at"] = json!(1001);
    let response = api_call(&mut app, "pane.report_session", stale);
    assert_eq!(response["error"]["code"], "invalid_request");
    assert_eq!(app.agent_usage[&key].tokens_in, 1200);

    app.handle_event(crate::event::AppEvent::UsageScanned {
        request: crate::mission::MissionUsageRequest {
            id: 0,
            scope: crate::mission::MissionScope::All,
            workspace: 0,
            workspace_id: None,
        },
        scanned: vec![key.clone()],
        usage: std::collections::HashMap::new(),
        mtimes: std::collections::HashMap::new(),
        report_owned: vec![key.clone()],
    });
    assert_eq!(app.agent_usage[&key].tokens_in, 1200);

    let response = api_call(
        &mut app,
        "pane.report_session",
        json!({"pane":pane.0.to_string(),"agent":"opencode","session_id":"ses_next"}),
    );
    assert_eq!(response["result"]["type"], "ok");
    assert!(!app.agent_usage.contains_key(&key));
    assert!(!app.reported_usage.contains_key(&key));
}

#[test]
fn late_native_scan_cannot_reclassify_removed_reported_usage() {
    let _env = crate::persist::test_env("reported-session-late-scan");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let old = crate::mission::UsageKey::new("opencode", "ses_old");
    let response = api_call(
        &mut app,
        "pane.report_session",
        json!({
            "pane": pane.0.to_string(),
            "agent": "opencode",
            "session_id": "ses_old",
            "usage": {
                "model": "openai/gpt-5",
                "tokens_in": 100,
                "tokens_out": 20,
                "cache_read": 5,
                "cache_write": 1,
                "cost": 0.01,
                "updated_at": 100
            }
        }),
    );
    assert_eq!(response["result"]["type"], "ok");
    let stale = app.agent_usage[&old].clone();

    let response = api_call(
        &mut app,
        "pane.report_session",
        json!({
            "pane": pane.0.to_string(),
            "agent": "opencode",
            "session_id": "ses_new"
        }),
    );
    assert_eq!(response["result"]["type"], "ok");
    assert!(!app.reported_usage.contains_key(&old));

    app.handle_event(crate::event::AppEvent::UsageScanned {
        request: crate::mission::MissionUsageRequest {
            id: 0,
            scope: crate::mission::MissionScope::All,
            workspace: 0,
            workspace_id: None,
        },
        scanned: vec![old.clone()],
        usage: [(old.clone(), stale)].into(),
        mtimes: [(old.clone(), std::time::SystemTime::UNIX_EPOCH)].into(),
        report_owned: vec![old.clone()],
    });
    assert!(!app.agent_usage.contains_key(&old));
    assert!(!app.usage_mtimes.contains_key(&old));
}

#[test]
fn reported_session_rejects_unknown_fields_agents_and_unsafe_ids_without_mutation() {
    let _env = crate::persist::test_env("reported-session-invalid");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    for params in [
        json!({"pane":pane.0.to_string(),"agent":"claude","session_id":"ok","extra":true}),
        json!({"pane":pane.0.to_string(),"agent":"manifest-only","session_id":"ok"}),
        json!({"pane":pane.0.to_string(),"agent":"claude","session_id":"unsafe id"}),
        json!({"pane":pane.0.to_string(),"agent":"claude","session_id":""}),
    ] {
        let response = api_call(&mut app, "pane.report_session", params);
        assert!(
            response.get("error").is_some(),
            "unexpected response: {response}"
        );
        assert!(app.status[&pane].agent_session.is_none());
    }
}

#[test]
fn reported_session_release_is_idempotent_identity_fenced_and_persistent() {
    let _env = crate::persist::test_env("reported-session-release");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let report = |session: &str| {
        json!({
            "pane": pane.0.to_string(),
            "agent": "opencode",
            "session_id": session,
            "usage": {
                "model": "openai/gpt-5",
                "tokens_in": 10,
                "tokens_out": 5,
                "cache_read": 2,
                "cache_write": 1,
                "cost": 0.01,
                "updated_at": 100
            }
        })
    };
    let release = |agent: &str, session: &str| {
        json!({
            "pane": pane.0.to_string(),
            "agent": agent,
            "session_id": session,
        })
    };

    assert_eq!(
        api_call(&mut app, "pane.report_session", report("ses_a"))["result"]["type"],
        "ok"
    );
    let stale = api_call(
        &mut app,
        "pane.release_session",
        release("opencode", "ses_old"),
    );
    assert_eq!(stale["error"]["code"], "ownership_conflict");
    assert_eq!(
        app.status[&pane].agent_session.as_ref().unwrap().session_id,
        "ses_a"
    );

    assert_eq!(
        api_call(&mut app, "pane.report_session", report("ses_b"))["result"]["type"],
        "ok"
    );
    let delayed = api_call(
        &mut app,
        "pane.release_session",
        release("opencode", "ses_a"),
    );
    assert_eq!(delayed["error"]["code"], "ownership_conflict");
    assert_eq!(
        app.status[&pane].agent_session.as_ref().unwrap().session_id,
        "ses_b"
    );

    let released = api_call(
        &mut app,
        "pane.release_session",
        release("opencode2", "ses_b"),
    );
    assert_eq!(released["result"]["released"], true);
    assert!(app.status[&pane].agent_session.is_none());
    assert!(!app
        .reported_usage
        .contains_key(&crate::mission::UsageKey::new("opencode", "ses_b")));

    let repeated = api_call(
        &mut app,
        "pane.release_session",
        release("opencode", "ses_b"),
    );
    assert_eq!(repeated["result"]["released"], false);

    let snapshot = persist::snapshot(&app);
    let (restored_tx, _restored_rx) = std::sync::mpsc::channel();
    let restored = App::from_snapshot(snapshot, restored_tx).unwrap();
    assert!(restored.status[&restored.layout().focus]
        .agent_session
        .is_none());
}

#[test]
fn reported_session_has_one_owner_and_closing_that_pane_prunes_its_usage() {
    let _env = crate::persist::test_env("reported-session-owner");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.run_cmd(crate::app::keys::Cmd::SplitRight);
    let panes = app.layout().leaves();
    assert_eq!(panes.len(), 2);
    let owner = panes[0];
    let other = panes[1];
    let payload = |pane: PaneId| {
        json!({
            "pane": pane.0.to_string(),
            "agent": "opencode",
            "session_id": "ses_owned",
            "usage": {
                "model": "openai/gpt-5",
                "tokens_in": 10,
                "tokens_out": 5,
                "cache_read": 2,
                "cache_write": 1,
                "cost": 0.01,
                "updated_at": 100
            }
        })
    };

    assert_eq!(
        api_call(&mut app, "pane.report_session", payload(owner))["result"]["type"],
        "ok"
    );
    let key = crate::mission::UsageKey::new("opencode", "ses_owned");
    let rejected = api_call(&mut app, "pane.report_session", payload(other));
    assert_eq!(rejected["error"]["code"], "conflict");
    assert_eq!(app.reported_usage[&key].pane, owner);
    assert!(app.status[&other].agent_session.is_none());

    app.close_pane(owner);
    assert!(!app.reported_usage.contains_key(&key));
    assert!(!app.agent_usage.contains_key(&key));
}

#[test]
fn reported_usage_uses_the_same_pricing_override_as_native_usage() {
    let _env = crate::persist::test_env("reported-session-pricing");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.config
        .mission_pricing
        .insert("custom-model".to_string(), [2.0, 8.0, 1.0]);
    let pane = app.layout().focus;
    let response = api_call(
        &mut app,
        "pane.report_session",
        json!({
            "pane": pane.0.to_string(),
            "agent": "opencode",
            "session_id": "ses_priced",
            "usage": {
                "model": "provider/custom-model-v1",
                "tokens_in": 1_000_000,
                "tokens_out": 1_000_000,
                "cache_read": 1_000_000,
                "cache_write": 0,
                "cost": 999.0,
                "updated_at": 100
            }
        }),
    );
    assert_eq!(response["result"]["type"], "ok");
    let key = crate::mission::UsageKey::new("opencode", "ses_priced");
    assert_eq!(app.agent_usage[&key].cost, Some(11.0));
}

#[test]
fn exited_agent_becomes_shell_and_is_not_resumed() {
    let _env = crate::persist::test_env("agent-exit-shell");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    let root = app
        .panes
        .get(&id)
        .unwrap()
        .child_pid
        .load(std::sync::atomic::Ordering::SeqCst);
    assert_ne!(root, 0, "the fresh pane has a spawned child");
    let shell = app.panes.get(&id).unwrap().command.clone();
    {
        let st = app.status.get_mut(&id).unwrap();
        st.agent = "claude".into();
        st.agent_session = Some(AgentSession {
            agent: "claude".into(),
            session_id: "finished-session".into(),
        });
    }
    let scan = |commands: &[&str]| {
        Some(HashMap::from([(
            root,
            commands.iter().map(|s| s.to_string()).collect(),
        )]))
    };

    // One shell-only observation is not enough: an agent may be starting or
    // re-execing. Seeing it again resets the exit candidate, even when a
    // different recognised agent appears earlier in the same process tree.
    let first_absence_at = Instant::now();
    app.last_proc_at = first_absence_at;
    assert!(
        !app.apply_proc_scan(scan(&[&shell])),
        "the first missing scan only updates the process cache"
    );
    assert!(app.status.get(&id).unwrap().agent_session.is_some());
    assert_eq!(app.status.get(&id).unwrap().agent_absent_scans, 1);
    assert!(
        app.proc_scan_requested,
        "the first confirmed absence queues exactly one follow-up scan"
    );
    for status in app.status.values_mut() {
        status.force_detect = false;
        status.candidate = status.state;
        status.last_activity = first_absence_at - Duration::from_secs(60);
    }
    app.last_detection_audit_at = first_absence_at;
    let follow_up = app
        .next_runtime_deadline(first_absence_at, false)
        .expect("the follow-up scan must wake a detached server");
    assert!(follow_up > first_absence_at);
    assert!(follow_up <= first_absence_at + Duration::from_secs(2));
    app.proc_scan_requested = false;
    assert!(
        !app.apply_proc_scan(scan(&[&shell, "codex", "claude"])),
        "seeing the bound agent again does not change visible lifecycle state"
    );
    assert!(app.status.get(&id).unwrap().agent_session.is_some());
    assert_eq!(app.status.get(&id).unwrap().agent_absent_scans, 0);

    // Two confirmed scans back at the shell clear the resume binding and
    // dirty persistence. A detach may now leave this pane alive as a shell;
    // a later server restart must not relaunch the exited agent.
    app.session_dirty = false;
    assert!(
        !app.handle_event(AppEvent::ProcScanned(crate::event::ProcScan::commands(
            scan(&[&shell])
        )))
    );
    assert!(app.status.get(&id).unwrap().agent_session.is_some());
    assert!(
        app.proc_scan_requested,
        "the first absence re-arms confirmation"
    );
    app.proc_scan_requested = false;
    assert!(
        app.handle_event(AppEvent::ProcScanned(crate::event::ProcScan::commands(
            scan(&[&shell])
        ))),
        "the confirmed exit dirties the sidebar through the event path"
    );
    let st = app.status.get(&id).unwrap();
    assert!(st.agent_session.is_none());
    assert_eq!(st.agent, shell);
    assert!(app.session_dirty);

    let pane = persist::snapshot(&app)
        .workspaces
        .into_iter()
        .flat_map(|ws| ws.tabs)
        .flat_map(|tab| tab.panes)
        .find(|(raw, _)| *raw == id.0)
        .map(|(_, pane)| pane)
        .unwrap();
    assert_eq!(
        pane.agent_session, None,
        "the exited agent is not resumable"
    );
}

/// The flags an agent pane was launched with (docs/62) are pulled from the
/// captured process argv into the snapshot, and survive a JSON round-trip. An
/// older snapshot with no such field loads as `None` (serde default), so the
/// change is backward compatible.
#[test]
fn agent_launch_flags_are_captured_in_the_snapshot() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let focus = app.layout().focus;
    // Stand in for the detection scan: a claude pane started with flags.
    //
    // The session is set **explicitly**. The options are keyed off the agent in
    // `agent_session`, and without one that resolves by scanning `~/.claude`,
    // which makes the test pass or fail on whether the machine running it
    // happens to have Claude sessions on disk.
    let st = app.status.get_mut(&focus).unwrap();
    st.agent = "claude".into();
    st.agent_session = Some(AgentSession {
        agent: "claude".into(),
        session_id: "s-flags".into(),
    });
    app.proc_commands.insert(
        focus,
        vec!["claude --model opus --permission-mode bypassPermissions".into()],
    );

    let launch_of = |snap: &SessionSnapshot| -> Option<Vec<String>> {
        snap.workspaces
            .iter()
            .flat_map(|w| &w.tabs)
            .flat_map(|t| &t.panes)
            .find(|(id, _)| *id == focus.0)
            .and_then(|(_, ps)| ps.agent_launch.clone())
    };

    let snap = persist::snapshot(&app);
    assert_eq!(
        launch_of(&snap),
        Some(vec![
            "--model".into(),
            "opus".into(),
            "--permission-mode".into(),
            "bypassPermissions".into(),
        ])
    );

    // Survives serialization.
    let json = serde_json::to_string(&snap).unwrap();
    let back: SessionSnapshot = serde_json::from_str(&json).unwrap();
    assert_eq!(launch_of(&back).unwrap().len(), 4);

    // A PaneSnap written before this field existed still loads (serde default
    // -> None), so old sessions are unaffected.
    let old: persist::PaneSnap =
        serde_json::from_str(r#"{"cwd":"/tmp/x","command":"sh"}"#).unwrap();
    assert_eq!(old.agent_launch, None);
    assert_eq!(old.backend_label, None);
}

/// A Devin pane restores from the exact binding Luvus persisted (it has no
/// session discovery), and the restore never replays the `-- <briefing>`
/// the pane was launched with: only the options before the separator come
/// back.
#[test]
fn devin_restores_its_exact_binding_without_replaying_the_briefing() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let focus = app.layout().focus;
    let st = app.status.get_mut(&focus).unwrap();
    st.agent = "devin".into();
    st.agent_session = Some(AgentSession {
        agent: "devin".into(),
        session_id: "quiet-meadow".into(),
    });
    app.proc_commands.insert(
        focus,
        vec!["devin --permission-mode auto -- fix the login bug".into()],
    );

    let snap = persist::snapshot(&app);
    let ps = snap
        .workspaces
        .iter()
        .flat_map(|w| &w.tabs)
        .flat_map(|t| &t.panes)
        .find(|(id, _)| *id == focus.0)
        .map(|(_, ps)| ps)
        .unwrap();
    assert_eq!(
        ps.agent_session,
        Some(("devin".to_string(), "quiet-meadow".to_string()))
    );
    assert_eq!(
        ps.agent_launch.as_deref(),
        Some(
            &[
                "--permission-mode".to_string(),
                "auto".into(),
                "--".into(),
                "fix".into(),
                "the".into(),
                "login".into(),
                "bug".into(),
            ][..]
        )
    );

    let (agent, sid) = ps.agent_session.clone().unwrap();
    assert_eq!(
        crate::agent::resume_for(&agent, &sid, ps.agent_launch.as_deref(), true, "sh").as_deref(),
        Some("devin --resume 'quiet-meadow' '--permission-mode' 'auto'\r")
    );
    assert_eq!(
        crate::agent::resume_for(&agent, &sid, ps.agent_launch.as_deref(), false, "sh").as_deref(),
        Some("devin --resume 'quiet-meadow'\r")
    );
}

/// The captured CLI options are **per pane**, not one global set (docs/62).
///
/// `proc_commands` is keyed by `PaneId` and filled from each pane's own
/// `child_pid`, so two agents launched differently must each get their own
/// options back. A regression here would replay one pane's `--sandbox
/// danger-full-access` into a neighbour that never asked for it.
#[test]
fn launch_options_are_captured_per_pane_not_shared() {
    let _env = crate::persist::test_env("per-pane-flags");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let a = app.layout().focus;
    app.split(Axis::Col);
    let b = app.layout().focus;
    assert_ne!(a, b, "two distinct panes");

    // Each pane runs its own agent, with its own hook-reported session, so the
    // options are stored against the agent that will actually be resumed.
    let st = app.status.get_mut(&a).unwrap();
    st.agent = "claude".into();
    st.agent_session = Some(AgentSession {
        agent: "claude".into(),
        session_id: "s-a".into(),
    });
    app.proc_commands
        .insert(a, vec!["claude --model opus".into()]);
    let st = app.status.get_mut(&b).unwrap();
    st.agent = "codex".into();
    st.agent_session = Some(AgentSession {
        agent: "codex".into(),
        session_id: "s-b".into(),
    });
    app.proc_commands
        .insert(b, vec!["codex --sandbox danger-full-access".into()]);

    let snap = persist::snapshot(&app);
    let launch = |id: PaneId| -> Option<Vec<String>> {
        snap.workspaces
            .iter()
            .flat_map(|w| &w.tabs)
            .flat_map(|t| &t.panes)
            .find(|(pid, _)| *pid == id.0)
            .and_then(|(_, ps)| ps.agent_launch.clone())
    };
    assert_eq!(launch(a), Some(vec!["--model".into(), "opus".into()]));
    assert_eq!(
        launch(b),
        Some(vec!["--sandbox".into(), "danger-full-access".into()])
    );

    // With the feature switched **on**, each pane's resume command carries
    // only its own agent's options. The switch turns the feature on; it never
    // pools options across agents, so codex can never be handed claude's
    // `--model opus`.
    let cmd = |id: PaneId| -> String {
        let ps = snap
            .workspaces
            .iter()
            .flat_map(|w| &w.tabs)
            .flat_map(|t| &t.panes)
            .find(|(pid, _)| *pid == id.0)
            .map(|(_, ps)| ps)
            .unwrap();
        let (agent, sid) = ps.agent_session.clone().unwrap();
        crate::agent::resume_for(&agent, &sid, ps.agent_launch.as_deref(), true, "sh").unwrap()
    };
    let (ca, cb) = (cmd(a), cmd(b));
    assert!(ca.contains("'--model' 'opus'"), "{ca}");
    assert!(!ca.contains("sandbox"), "claude has none of codex's: {ca}");
    assert!(cb.contains("'--sandbox' 'danger-full-access'"), "{cb}");
    assert!(
        !cb.contains("model") && !cb.contains("opus"),
        "codex must never run claude's model: {cb}"
    );
}

/// The captured options must belong to the agent being **resumed**, not to
/// whatever detection currently sees in the pane (docs/62).
///
/// The two can disagree: a hook reports a session precisely, while detection
/// reads the screen. Keying the options off the detected name handed one
/// agent's CLI options to another agent's resume command, e.g.
/// `codex resume <id> --model opus` from a neighbouring claude.
#[test]
fn launch_options_never_cross_between_agents() {
    let _env = crate::persist::test_env("no-bleed");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    // Detection says claude; the hook reported a *codex* session.
    let st = app.status.get_mut(&id).unwrap();
    st.agent = "claude".into();
    st.agent_session = Some(AgentSession {
        agent: "codex".into(),
        session_id: "sess-1".into(),
    });
    app.proc_commands
        .insert(id, vec!["claude --model opus".into()]);

    let snap = persist::snapshot(&app);
    let ps = snap
        .workspaces
        .iter()
        .flat_map(|w| &w.tabs)
        .flat_map(|t| &t.panes)
        .find(|(p, _)| *p == id.0)
        .map(|(_, ps)| ps)
        .expect("the pane is in the snapshot");

    assert_eq!(
        ps.agent_session,
        Some(("codex".into(), "sess-1".into())),
        "codex is what gets resumed"
    );
    assert_eq!(
        ps.agent_launch, None,
        "claude's options must not ride along with codex's resume"
    );

    // And the command that would actually run carries no stray options.
    let (a, sid) = ps.agent_session.clone().unwrap();
    let cmd = crate::agent::resume_for(&a, &sid, ps.agent_launch.as_deref(), true, "sh").unwrap();
    assert!(!cmd.contains("opus"), "{cmd}");
    assert_eq!(cmd, crate::agent::resume_command(&a, &sid).unwrap());
}

/// Two agent panes in one folder must not both restore the *same* session.
///
/// With no hook-reported id, `persist::snapshot` falls back to
/// `agent::latest_session(agent, cwd)` — "the newest session for this agent
/// in this folder". That key is identical for every pane sharing a cwd, and
/// tabs are not part of it at all, so both panes recorded the same session
/// id and restored into the same conversation: the reported "a session from
/// another pane/tab was resumed here". It also corrupts the transcript, as
/// two agents then append to one file. A pane with no session of its own has
/// to come back as a plain shell instead.
#[test]
fn two_panes_in_one_folder_do_not_resume_the_same_session() {
    let _env = crate::persist::test_env("dup-session");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.run_cmd(crate::app::keys::Cmd::SplitRight);
    let ids = app.layout().leaves();
    assert_eq!(ids.len(), 2, "two panes in one tab");

    // Both panes share a cwd (a split inherits it), which is the whole key.
    let cwd = app.panes.get(&ids[0]).unwrap().cwd.clone();
    assert_eq!(app.panes.get(&ids[1]).unwrap().cwd, cwd, "same folder");

    // A Claude store holding exactly one session for that folder.
    let store = std::env::temp_dir().join(format!("luvus-dupsess-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&store);
    // The real encoder, so a test can never drift from what luvus looks up.
    let proj = crate::agent::claude_project_dir(&store, &cwd);
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("only-session.jsonl"), "{}").unwrap();
    std::env::set_var("CLAUDE_CONFIG_DIR", &store);

    // Neither pane has a hook-reported session, so both fall back to the guess.
    for id in &ids {
        let st = app.status.get_mut(id).unwrap();
        st.agent = "claude".into();
        st.agent_session = None;
    }

    let snap = crate::persist::snapshot(&app);
    let sessions: Vec<Option<String>> = snap.workspaces[0].tabs[0]
        .panes
        .iter()
        .map(|(_, ps)| ps.agent_session.as_ref().map(|(_, sid)| sid.clone()))
        .collect();
    std::env::remove_var("CLAUDE_CONFIG_DIR");
    let _ = std::fs::remove_dir_all(&store);

    let claimed: Vec<&String> = sessions.iter().flatten().collect();
    assert!(
        claimed.len() <= 1,
        "one session must not be claimed by two panes, got {sessions:?}"
    );
}

/// A hook-reported session belongs to its pane and must never be taken by
/// another pane's cwd guess — even when the guesser is resolved first.
/// Precise ids are claimed in a pass of their own before any guessing.
#[test]
fn a_hook_reported_session_outranks_another_panes_guess() {
    let _env = crate::persist::test_env("dup-session-hook");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.run_cmd(crate::app::keys::Cmd::SplitRight);
    let mut ids = app.layout().leaves();
    ids.sort_by_key(|p| p.0);
    let (older, newer) = (ids[0], ids[1]);

    let cwd = app.panes.get(&older).unwrap().cwd.clone();
    let store = std::env::temp_dir().join(format!("luvus-hooksess-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&store);
    // The real encoder, so a test can never drift from what luvus looks up.
    let proj = crate::agent::claude_project_dir(&store, &cwd);
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("owned.jsonl"), "{}").unwrap();
    std::env::set_var("CLAUDE_CONFIG_DIR", &store);

    // The *newer* pane owns the session (the hook said so); the older pane
    // has none and would otherwise guess that very id first.
    for id in [older, newer] {
        app.status.get_mut(&id).unwrap().agent = "claude".into();
    }
    app.status.get_mut(&older).unwrap().agent_session = None;
    app.status.get_mut(&newer).unwrap().agent_session = Some(AgentSession {
        agent: "claude".into(),
        session_id: "owned".into(),
    });

    let snap = crate::persist::snapshot(&app);
    let by_pane: std::collections::HashMap<u32, Option<String>> = snap.workspaces[0].tabs[0]
        .panes
        .iter()
        .map(|(raw, ps)| (*raw, ps.agent_session.as_ref().map(|(_, s)| s.clone())))
        .collect();
    std::env::remove_var("CLAUDE_CONFIG_DIR");
    let _ = std::fs::remove_dir_all(&store);

    assert_eq!(
        by_pane.get(&newer.0),
        Some(&Some("owned".to_string())),
        "the pane the hook named keeps its own session"
    );
    assert_eq!(
        by_pane.get(&older.0),
        Some(&None),
        "the other pane must not steal it, and restores as a plain shell"
    );
}

/// Forking then restarting must restore *two different* conversations.
///
/// A fork shares its parent's folder and gets a brand new session id from the
/// agent, so the fork's session immediately becomes the newest in that
/// folder. With sessions resolved by "newest in this folder", the parent
/// would be handed its own child's conversation and the fork would get
/// nothing. Forking pins the parent to the session it was forked from, which
/// leaves the fork free to claim the newer one.
#[test]
fn forking_then_restoring_keeps_parent_and_fork_on_their_own_sessions() {
    let _env = crate::persist::test_env("fork-session-split");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let parent = app.layout().focus;
    let cwd = app.panes.get(&parent).unwrap().cwd.clone();

    // A Claude store holding the parent's session.
    let store = std::env::temp_dir().join(format!("luvus-forksess-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&store);
    // The real encoder, so a test can never drift from what luvus looks up.
    let proj = crate::agent::claude_project_dir(&store, &cwd);
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("parent-sess.jsonl"), "{}").unwrap();
    std::env::set_var("CLAUDE_CONFIG_DIR", &store);

    // The parent runs claude with no hook-reported id (the common case).
    {
        let st = app.status.get_mut(&parent).unwrap();
        st.agent = "claude".into();
        st.agent_session = None;
    }
    assert!(app.fork_pane(parent), "claude forks");
    let fork = app.layout().focus;
    assert_ne!(fork, parent);

    // Forking pinned the parent to the session it forked from.
    assert_eq!(
        app.status
            .get(&parent)
            .unwrap()
            .agent_session
            .as_ref()
            .map(|a| a.session_id.as_str()),
        Some("parent-sess"),
        "the parent keeps the conversation it was forked from"
    );

    // The agent now writes the fork's own (newer) session into the folder.
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(proj.join("fork-sess.jsonl"), "{}").unwrap();
    app.status.get_mut(&fork).unwrap().agent = "claude".into();

    let snap = crate::persist::snapshot(&app);
    let by_pane: std::collections::HashMap<u32, Option<String>> = snap.workspaces[0].tabs[0]
        .panes
        .iter()
        .map(|(raw, ps)| (*raw, ps.agent_session.as_ref().map(|(_, s)| s.clone())))
        .collect();
    std::env::remove_var("CLAUDE_CONFIG_DIR");
    let _ = std::fs::remove_dir_all(&store);

    assert_eq!(
        by_pane.get(&parent.0),
        Some(&Some("parent-sess".to_string())),
        "parent restores its own conversation, not the fork's"
    );
    assert_eq!(
        by_pane.get(&fork.0),
        Some(&Some("fork-sess".to_string())),
        "the fork restores the session it created"
    );
}

/// Reproduces: fork, restart, and the fork comes back as a bare shell.
///
/// The parent is live, so its transcript keeps being appended to and is the
/// *newest* file in the folder. The fork therefore guesses the parent's
/// session, which the parent already claimed, and is left with nothing. The
/// guess must fall through to the newest session **not already spoken for**.
#[test]
fn a_fork_resumes_even_when_the_parent_transcript_is_newer() {
    let _env = crate::persist::test_env("fork-newer-parent");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let parent = app.layout().focus;
    let cwd = app.panes.get(&parent).unwrap().cwd.clone();

    let store = std::env::temp_dir().join(format!("luvus-forknewer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&store);
    // The real encoder, so a test can never drift from what luvus looks up.
    let proj = crate::agent::claude_project_dir(&store, &cwd);
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("parent-sess.jsonl"), "{}").unwrap();
    std::env::set_var("CLAUDE_CONFIG_DIR", &store);

    {
        let st = app.status.get_mut(&parent).unwrap();
        st.agent = "claude".into();
        st.agent_session = None;
    }
    assert!(app.fork_pane(parent), "claude forks");
    let fork = app.layout().focus;
    app.status.get_mut(&fork).unwrap().agent = "claude".into();

    // The fork writes its session, then the *parent* keeps working — so the
    // parent's transcript ends up with the newer mtime.
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(proj.join("fork-sess.jsonl"), "{}").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(proj.join("parent-sess.jsonl"), "{}{}").unwrap();

    let snap = crate::persist::snapshot(&app);
    let by_pane: std::collections::HashMap<u32, Option<String>> = snap.workspaces[0].tabs[0]
        .panes
        .iter()
        .map(|(raw, ps)| (*raw, ps.agent_session.as_ref().map(|(_, s)| s.clone())))
        .collect();
    std::env::remove_var("CLAUDE_CONFIG_DIR");
    let _ = std::fs::remove_dir_all(&store);

    assert_eq!(
        by_pane.get(&parent.0),
        Some(&Some("parent-sess".to_string()))
    );
    assert_eq!(
        by_pane.get(&fork.0),
        Some(&Some("fork-sess".to_string())),
        "the fork must still resume its own session, not fall back to a shell"
    );
}

/// Disk discovery cannot prove which of multiple sessions belongs to which
/// unbound pane, even if their pane and session creation orders happen to
/// match. It must preserve safety by leaving both panes unbound.
#[test]
fn ambiguous_unbound_sessions_do_not_guess_by_pane_age() {
    let _env = crate::persist::test_env("session-pairing");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let older = app.layout().focus;
    let cwd = app.panes.get(&older).unwrap().cwd.clone();

    let store = std::env::temp_dir().join(format!("luvus-pairing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&store);
    // The real encoder, so a test can never drift from what luvus looks up.
    let proj = crate::agent::claude_project_dir(&store, &cwd);
    std::fs::create_dir_all(&proj).unwrap();
    // The older pane's session was written first.
    std::fs::write(proj.join("old-sess.jsonl"), "{}").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(proj.join("new-sess.jsonl"), "{}").unwrap();
    std::env::set_var("CLAUDE_CONFIG_DIR", &store);

    app.run_cmd(crate::app::keys::Cmd::SplitRight);
    let mut ids = app.layout().leaves();
    ids.sort_by_key(|p| p.0);
    let newer = *ids.last().unwrap();
    for id in [older, newer] {
        let st = app.status.get_mut(&id).unwrap();
        st.agent = "claude".into();
        st.agent_session = None;
    }

    let snap = crate::persist::snapshot(&app);
    let by_pane: std::collections::HashMap<u32, Option<String>> = snap.workspaces[0].tabs[0]
        .panes
        .iter()
        .map(|(raw, ps)| (*raw, ps.agent_session.as_ref().map(|(_, s)| s.clone())))
        .collect();
    std::env::remove_var("CLAUDE_CONFIG_DIR");
    let _ = std::fs::remove_dir_all(&store);

    assert_eq!(by_pane.get(&newer.0), Some(&None));
    assert_eq!(by_pane.get(&older.0), Some(&None));
}

/// Regression: tabs do not establish a native agent-session boundary. A user
/// can create the second tab first and then start its agent before starting
/// one in the first tab, so global pane ids cannot be used to pair the two
/// session files. Restarting must not move either conversation across tabs.
#[test]
fn ambiguous_sessions_across_tabs_are_not_reassigned() {
    let _env = crate::persist::test_env("cross-tab-session-pairing");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let first_tab_pane = app.layout().focus;
    let cwd = app.panes.get(&first_tab_pane).unwrap().cwd.clone();

    app.run_cmd(crate::app::keys::Cmd::NewTab);
    let second_tab_pane = app.layout().focus;
    assert_ne!(first_tab_pane, second_tab_pane);
    assert_eq!(app.ws().tabs.len(), 2, "two tabs are present");
    assert_eq!(app.panes.get(&second_tab_pane).unwrap().cwd, cwd);

    let store =
        std::env::temp_dir().join(format!("luvus-cross-tab-pairing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&store);
    // The real encoder, so a test can never drift from what luvus looks up.
    let proj = crate::agent::claude_project_dir(&store, &cwd);
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("first-session.jsonl"), "{}").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(proj.join("second-session.jsonl"), "{}").unwrap();
    std::env::set_var("CLAUDE_CONFIG_DIR", &store);

    for id in [first_tab_pane, second_tab_pane] {
        let status = app.status.get_mut(&id).unwrap();
        status.agent = "claude".into();
        status.agent_session = None;
    }

    let snap = crate::persist::snapshot(&app);
    let by_pane: std::collections::HashMap<u32, Option<String>> = snap.workspaces[0]
        .tabs
        .iter()
        .flat_map(|tab| &tab.panes)
        .map(|(raw, ps)| (*raw, ps.agent_session.as_ref().map(|(_, sid)| sid.clone())))
        .collect();
    std::env::remove_var("CLAUDE_CONFIG_DIR");
    let _ = std::fs::remove_dir_all(&store);

    assert_eq!(by_pane.get(&first_tab_pane.0), Some(&None));
    assert_eq!(by_pane.get(&second_tab_pane.0), Some(&None));
}

#[test]
fn module_agent_title_owners_cannot_overwrite_or_clear_each_other() {
    let _env = crate::persist::test_env("module-agent-title-owners");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    set_owned_agent_session_title(
        &mut app.agent_title_sessions,
        "pi".into(),
        "shared".into(),
        Some("Alpha".into()),
        Some("module.alpha"),
    )
    .unwrap();
    assert!(set_owned_agent_session_title(
        &mut app.agent_title_sessions,
        "pi".into(),
        "shared".into(),
        Some("Beta".into()),
        Some("module.beta"),
    )
    .is_err());
    set_owned_agent_session_title(
        &mut app.agent_title_sessions,
        "pi".into(),
        "beta-only".into(),
        Some("Beta".into()),
        Some("module.beta"),
    )
    .unwrap();
    assert!(app.clear_agent_row_titles_for_owner("module.alpha"));
    assert!(app.agent_row_title_for_session("pi", "shared").is_none());
    assert_eq!(
        app.agent_row_title_for_session("pi", "beta-only"),
        Some("Beta")
    );
}

#[test]
fn module_agent_titles_apply_to_live_and_resumable_without_using_alias() {
    let _env = crate::persist::test_env("module-agent-titles");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    {
        let status = app.status.get_mut(&pane).unwrap();
        status.agent = "pi".into();
        status.agent_session = Some(AgentSession {
            agent: "pi".into(),
            session_id: "live-1".into(),
        });
    }
    app.agent_names.insert("chezmoi".into(), pane);
    assert!(app.set_agent_row_title_for_session(
        "pi".into(),
        "live-1".into(),
        Some("Live module title".into()),
    ));
    assert!(app.set_agent_row_title_for_session(
        "pi".into(),
        "old-1".into(),
        Some("History title".into()),
    ));
    assert_eq!(app.pane_title(pane).as_deref(), Some("Live module title"));
    assert_eq!(app.agent_name_for(pane), Some("chezmoi"));
    assert_eq!(
        app.agent_row_title_for_session("pi", "old-1"),
        Some("History title")
    );
    assert!(app.set_agent_row_title_for_session("pi".into(), "live-1".into(), None));
    assert!(app.pane_title(pane).is_none());
}

#[test]
fn resume_session_opens_pane() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let before_panes = app.panes.len();
    let before_ws = app.workspaces.len();

    app.resumable = vec![crate::agent::SessionInfo {
        agent: "claude".into(),
        session_id: "abc".into(),
        cwd: std::env::temp_dir().join("luvus-resume-test"),
        updated: std::time::SystemTime::now(),
    }];
    app.resume_session(0);

    assert_eq!(app.panes.len(), before_panes + 1, "a pane was spawned");
    assert_eq!(
        app.workspaces.len(),
        before_ws + 1,
        "a new workspace for the cwd"
    );
    let s = app.status.get(&app.layout().focus).unwrap();
    assert_eq!(s.agent, "claude");
    assert_eq!(s.agent_session.as_ref().unwrap().session_id, "abc");
    assert!(app.resumable.is_empty(), "session dropped from the list");
}

#[test]
fn resume_session_from_empty_creates_its_workspace() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.config.layout.resume_in_new_workspace = false;
    force_empty_session(&mut app);
    assert!(app.workspaces.is_empty());

    app.resumable = vec![crate::agent::SessionInfo {
        agent: "claude".into(),
        session_id: "empty-session-resume".into(),
        cwd: std::env::current_dir().expect("repository directory"),
        updated: std::time::SystemTime::now(),
    }];
    app.resume_session(0);

    assert_eq!(app.workspaces.len(), 1);
    assert_eq!(app.ws().tabs.len(), 1);
    assert!(app.resumable.is_empty());
}

#[test]
fn agent_menu_resumes_and_dismisses_a_session() {
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let _env = crate::persist::test_env("agent-menu-resume-dismiss");

    let sess = |id: &str, p: &str| crate::agent::SessionInfo {
        agent: "claude".into(),
        session_id: id.into(),
        cwd: PathBuf::from(p),
        updated: std::time::SystemTime::now(),
    };
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.resumable = vec![sess("s0", "/p/a"), sess("s1", "/p/b")];
    app.agents_active_only = false; // show the resumable history

    let mut term = Terminal::new(TestBackend::new(80, 20)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    // Right-click the second session row → its normal actions plus the
    // workspace-scope toggle.
    let row = app
        .active_frame
        .session_rects
        .iter()
        .find(|(i, _)| *i == 1)
        .unwrap()
        .1;
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Right),
        column: row.x + 1,
        row: row.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(
        app.agent_menu.is_some(),
        "right-click opened the agent menu"
    );
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let items = &app.active_frame.agent_menu_items;
    assert_eq!(
        items.len(),
        5,
        "session menu has Resume + Close + path + divider + workspace scope"
    );
    assert_eq!(items[0].0, AgentMenuItem::Resume);
    assert_eq!(items[2].0, AgentMenuItem::TogglePath);
    assert_eq!(items[3].0, AgentMenuItem::Divider);
    assert_eq!(items[4].0, AgentMenuItem::ToggleWorkspaceScope);
    let rendered = |term: &Terminal<TestBackend>| {
        term.backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
    };
    assert!(rendered(&term).contains("Show Workspace Only"));

    // The scope row describes the action that will be taken. Clicking it
    // persists the choice; reopening any AGENTS row offers the inverse.
    let scope = items[4].1;
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: scope.x + 1,
        row: scope.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.agents_this_workspace);
    app.flush_config_for_test(&_rx);
    assert!(crate::config::load().agents_this_workspace);
    app.open_agent_menu(AgentTarget::Session(1), row.x + 1, row.y);
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(rendered(&term).contains("Show All Workspaces"));
    app.agent_menu_action(AgentMenuItem::ToggleWorkspaceScope);
    assert!(!app.agents_this_workspace);

    // Reopen the row menu and click Close: the session leaves the list and
    // stays dismissed.
    app.open_agent_menu(AgentTarget::Session(1), row.x + 1, row.y);
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let close = app.active_frame.agent_menu_items[1].1;
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: close.x + 1,
        row: close.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.agent_menu.is_none(), "menu closed after a click");
    assert!(
        app.resumable.iter().all(|s| s.session_id != "s1"),
        "session removed from the list"
    );
    assert!(
        app.dismissed_sessions.contains("s1"),
        "stays dismissed across rescans"
    );
}
