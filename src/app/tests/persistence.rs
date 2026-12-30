use super::*;

#[test]
fn session_roundtrip() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    // prefix + v → split into two panes.
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('v', KeyModifiers::NONE));
    assert_eq!(app.layout().len(), 2);
    app.rename_workspace(0, "Luvus website").unwrap();
    app.set_workspace_pinned(0, true).unwrap();

    let json = serde_json::to_string(&persist::snapshot(&app)).unwrap();
    let snap: SessionSnapshot = serde_json::from_str(&json).unwrap();

    let (tx2, _rx2) = mpsc::channel();
    let restored = App::from_snapshot(snap, tx2).expect("restore");
    assert_eq!(restored.workspaces.len(), 1);
    assert_eq!(restored.layout().len(), 2);
    assert_eq!(restored.workspaces[0].name, "Luvus website");
    assert!(restored.workspaces[0].pinned);
}

#[test]
fn backend_restore_policy_omits_external_panes_and_preserves_live_labels() {
    let _env = crate::persist::test_env("backend-restore-policy");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let restorable = app.layout().focus;
    app.backend_labels
        .insert(restorable, "interactive-shell".into());

    let (reply, response) = std::sync::mpsc::channel();
    app.start_backend_create(ApiRequest {
        id: "external-supervisor".into(),
        method: "terminal.backend.create".into(),
        params: json!({
            "cwd": std::env::current_dir().unwrap(),
            "label": "hand-supervisor",
            "placement": {"kind": "workspace"},
            "focus": false,
            "restore": false,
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
    assert_eq!(response["result"]["restore"], false);
    let external = PaneId(
        response["result"]["pane_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
    );
    assert!(app.backend_non_restorable.contains(&external));
    let (inventory_reply, _inventory_response) = std::sync::mpsc::channel();
    let inventory: Value = serde_json::from_str(&app.handle_terminal_backend(&ApiRequest {
        id: "inventory".into(),
        method: "terminal.backend.inventory".into(),
        params: json!({}),
        reply: inventory_reply,
    }))
    .unwrap();
    let pane_id = external.0.to_string();
    let terminal = inventory["result"]["terminals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|terminal| terminal["pane_id"].as_str() == Some(pane_id.as_str()))
        .expect("external terminal is inventoried");
    assert_eq!(terminal["label"], "hand-supervisor");
    assert_eq!(terminal["restore"], false);

    let status = app.status.get_mut(&external).unwrap();
    status.agent = "claude".into();
    status.agent_session = Some(AgentSession {
        agent: "claude".into(),
        session_id: "external-session".into(),
    });

    let snapshot = persist::snapshot(&app);
    let saved = snapshot.workspaces[0]
        .tabs
        .iter()
        .flat_map(|tab| &tab.panes)
        .map(|(id, pane)| (*id, pane))
        .collect::<Vec<_>>();
    assert_eq!(saved.len(), 1, "external pane is absent from the snapshot");
    assert_eq!(saved[0].0, restorable.0);
    assert_eq!(
        saved[0].1.backend_label.as_deref(),
        Some("interactive-shell")
    );
    let json = serde_json::to_string(&snapshot).unwrap();
    assert!(!json.contains("hand-supervisor"));
    assert!(!json.contains("external-session"));

    let (restored_tx, _restored_rx) = std::sync::mpsc::channel();
    let restored = App::from_snapshot(snapshot, restored_tx).expect("surviving pane restores");
    assert_eq!(restored.layout().len(), 1);
    let restored_pane = restored.layout().focus;
    assert_eq!(
        restored
            .backend_labels
            .get(&restored_pane)
            .map(String::as_str),
        Some("interactive-shell")
    );
    assert!(restored.backend_non_restorable.is_empty());
}

#[test]
fn snapshot_keeps_the_active_tab_when_an_earlier_external_tab_is_omitted() {
    let _env = crate::persist::test_env("backend-restore-active-tab");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let external = app.layout().focus;
    app.backend_non_restorable.insert(external);

    app.new_tab();
    let expected_tab = app.ws().tabs[1].id.clone();
    app.new_tab();
    app.workspaces[0].active_tab = 1;

    let snapshot = persist::snapshot(&app);
    assert_eq!(snapshot.workspaces[0].tabs.len(), 2);
    assert_eq!(snapshot.workspaces[0].active_tab, 0);
    assert_eq!(snapshot.workspaces[0].tabs[0].id, expected_tab);

    let (restored_tx, _restored_rx) = std::sync::mpsc::channel();
    let restored = App::from_snapshot(snapshot, restored_tx).expect("remaining tabs restore");
    assert_eq!(
        restored.ws().tabs[restored.ws().active_tab].id,
        expected_tab
    );
}

#[test]
fn pane_screen_opt_out_ignores_and_schedules_scrubbing_of_existing_content() {
    let _env = crate::persist::test_env("pane-screen-restore-opt-out");
    let (tx, _rx) = std::sync::mpsc::channel();
    let app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.panes
        .get(&pane)
        .unwrap()
        .engine
        .lock()
        .unwrap()
        .advance(b"\x1b[2J\x1b[HLUVUS-RESTORE-PRIVATE-MARKER");
    let snapshot = persist::snapshot(&app);
    assert!(snapshot.workspaces.iter().any(|workspace| workspace
        .tabs
        .iter()
        .flat_map(|tab| &tab.panes)
        .any(|(_, pane)| pane
            .screen
            .as_deref()
            .is_some_and(|screen| screen.contains("LUVUS-RESTORE-PRIVATE-MARKER")))));
    drop(app);

    let mut config = crate::config::Config::default();
    config.session.persist_pane_screen = false;
    crate::config::save(&config);

    let (restored_tx, _restored_rx) = std::sync::mpsc::channel();
    let restored = App::from_snapshot(snapshot, restored_tx).expect("layout restores");
    let pane = restored.layout().focus;
    assert!(
        !restored
            .panes
            .get(&pane)
            .unwrap()
            .engine
            .lock()
            .unwrap()
            .detection_text(24)
            .contains("LUVUS-RESTORE-PRIVATE-MARKER"),
        "saved terminal content must not be replayed after opt-out"
    );
    assert!(restored.session_dirty);
    assert!(
        restored.persist_session_now,
        "the old on-disk snapshot is scheduled for immediate scrubbing"
    );
}

#[test]
fn agents_filter_config_controls_fresh_and_restored_apps() {
    let _env = crate::persist::test_env("agents-filter-construction");
    let (tx, _rx) = std::sync::mpsc::channel();
    let app = App::new(80, 24, tx).unwrap();
    assert!(
        !app.agents_active_only,
        "missing preference defaults to All"
    );
    assert!(
        !app.agents_this_workspace,
        "missing scope defaults to All workspaces"
    );
    let snapshot = serde_json::to_string(&persist::snapshot(&app)).unwrap();

    let (tx2, _rx2) = std::sync::mpsc::channel();
    let restored = App::from_snapshot(serde_json::from_str(&snapshot).unwrap(), tx2).unwrap();
    assert!(
        !restored.agents_active_only,
        "snapshot restoration also defaults to All"
    );
    assert!(
        !restored.agents_this_workspace,
        "snapshot restoration also defaults to All workspaces"
    );

    let mut config = crate::config::load();
    config.agents_active_only = true;
    config.agents_this_workspace = true;
    crate::config::save(&config);

    let (tx3, _rx3) = std::sync::mpsc::channel();
    let fresh = App::new(80, 24, tx3).unwrap();
    assert!(fresh.agents_active_only, "fresh construction reads Active");
    assert!(
        fresh.agents_this_workspace,
        "fresh construction reads This workspace"
    );

    let (tx4, _rx4) = std::sync::mpsc::channel();
    let restored = App::from_snapshot(serde_json::from_str(&snapshot).unwrap(), tx4).unwrap();
    assert!(
        restored.agents_active_only,
        "snapshot restoration reads config instead of snapshot state"
    );
    assert!(
        restored.agents_this_workspace,
        "snapshot restoration reads scope from config"
    );
}

#[test]
fn stale_named_app_change_does_not_restore_an_old_theme() {
    let _env = crate::persist::test_env("named-app-config-merge");
    let initial = crate::config::Config {
        theme: "gruvbox-light".into(),
        ..crate::config::Config::default()
    };
    crate::config::save(&initial);

    let (alpha_tx, _alpha_rx) = mpsc::channel();
    let (beta_tx, _beta_rx) = mpsc::channel();
    let mut alpha = App::new(80, 24, alpha_tx).unwrap();
    let mut beta = App::new(80, 24, beta_tx).unwrap();
    assert_eq!(alpha.config.theme, "gruvbox-light");
    assert_eq!(beta.config.theme, "gruvbox-light");

    alpha.apply_theme("quattro-rally");
    assert!(beta.set_agents_filter(true));
    alpha.flush_config_for_test(&_alpha_rx);
    beta.flush_config_for_test(&_beta_rx);

    let merged = crate::config::load();
    assert_eq!(merged.theme, "quattro-rally");
    assert!(merged.agents_active_only);

    let (restarted_tx, _restarted_rx) = mpsc::channel();
    let restarted = App::new(80, 24, restarted_tx).unwrap();
    assert_eq!(restarted.config.theme, "quattro-rally");
}

// A saved pane whose cwd no longer exists (deleted project dir) must not
// cost the user the whole session: the pane falls back to the workspace
// dir / home and everything else restores intact.
#[test]
fn restore_survives_a_deleted_pane_cwd() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('v', KeyModifiers::NONE));
    assert_eq!(app.layout().len(), 2);

    let mut snap = persist::snapshot(&app);
    // Simulate one pane's project dir vanishing between save and restore.
    snap.workspaces[0].tabs[0].panes[0].1.cwd =
        std::path::PathBuf::from("/nonexistent/deleted-project-xyz");

    let (tx2, _rx2) = mpsc::channel();
    let restored = App::from_snapshot(snap, tx2).expect("session survives a missing pane cwd");
    assert_eq!(restored.workspaces.len(), 1, "workspace kept");
    assert_eq!(
        restored.layout().len(),
        2,
        "both panes restored (one fell back)"
    );
    // Every restored pane spawned somewhere real.
    assert_eq!(restored.panes.len(), 2);
}

/// A pane's live name (`pane name`) survives a restart: it is re-attached to
/// the pane's freshly allocated id on restore, so the sidebar/title keep it.
#[test]
fn pane_name_survives_a_restart() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let focus = app.layout().focus;
    app.set_agent_name(focus, Some("backend"));
    assert_eq!(app.agent_name_for(focus), Some("backend"));

    let json = serde_json::to_string(&persist::snapshot(&app)).unwrap();
    let snap: SessionSnapshot = serde_json::from_str(&json).unwrap();
    let (tx2, _rx2) = std::sync::mpsc::channel();
    let restored = App::from_snapshot(snap, tx2).expect("restore");

    // The pane came back under a new id, but its name followed it.
    let rid = restored.layout().focus;
    assert_eq!(restored.agent_name_for(rid), Some("backend"));
}
