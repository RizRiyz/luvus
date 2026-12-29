use super::*;

#[test]
fn orchestration_flow_over_the_api() {
    // End-to-end wiring of ORCH-1/2 through the JSON control API (docs/22 M0):
    // add → dep-gated claim → path leases (overlap denied) → done releases the
    // lease + unlocks the dependent. `test_env` gives a fresh empty LUVUS_HOME so
    // orch.json writes to a temp dir and App::new loads a clean ledger.
    let _env = crate::persist::test_env("orch");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let a = app.layout().focus;
    // A second real pane for the lease-conflict case.
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('v', KeyModifiers::NONE));
    let b = *app.layout().leaves().iter().find(|id| **id != a).unwrap();

    fn call(app: &mut App, method: &str, params: Value) -> Value {
        let (reply, _r) = mpsc::channel();
        let resp = app.handle_api(&ApiRequest {
            id: "1".into(),
            method: method.into(),
            params,
            reply,
        });
        serde_json::from_str(&resp).unwrap()
    }

    let r = call(
        &mut app,
        "lease.acquire",
        json!({"paths":["src/**"],"pane":a.0.to_string()}),
    );
    assert_eq!(r["error"]["code"], "invalid_request");

    // Two tasks; t2 depends on t1.
    let r = call(
        &mut app,
        "task.add",
        json!({
            "title":"auth",
            "prompt":"Review the API.\nInclude rollback coverage.",
            "paths":["src/auth/**"]
        }),
    );
    assert_eq!(r["result"]["task"]["id"], "t1");
    assert_eq!(
        r["result"]["task"]["prompt"],
        "Review the API.\nInclude rollback coverage."
    );
    call(&mut app, "task.add", json!({"title":"api","deps":["t1"]}));
    let r = call(
        &mut app,
        "task.update",
        json!({"id":"t2", "prompt":"Implement the API client."}),
    );
    assert_eq!(r["result"]["task"]["prompt"], "Implement the API client.");

    // t2 can't be claimed while its dependency is unfinished.
    let r = call(
        &mut app,
        "task.claim",
        json!({"id":"t2","pane": a.0.to_string()}),
    );
    assert_eq!(r["error"]["code"], "deps_unmet");

    // Claim t1, lease its paths for pane A.
    let r = call(
        &mut app,
        "task.claim",
        json!({"id":"t1","pane": a.0.to_string()}),
    );
    assert_eq!(r["result"]["task"]["status"], "claimed");
    let r = call(
        &mut app,
        "task.update",
        json!({"id":"t1", "prompt":"too late"}),
    );
    assert_eq!(r["error"]["code"], "task_active");
    assert_eq!(
        app.orch.task("t1").unwrap().prompt.as_deref(),
        Some("Review the API.\nInclude rollback coverage.")
    );
    let r = call(
        &mut app,
        "lease.acquire",
        json!({"task":"t1","paths":["src/auth/**"],"pane": a.0.to_string()}),
    );
    assert_eq!(r["result"]["lease"]["id"], "l1");

    // Pane B asking for an overlapping path is denied with the holder.
    let r = call(
        &mut app,
        "lease.acquire",
        json!({"task":"t2","paths":["src/auth/token.rs"],"pane": b.0.to_string()}),
    );
    assert_eq!(r["error"]["code"], "lease_conflict");

    // Finishing t1 releases its lease and unlocks t2.
    let r = call(&mut app, "task.done", json!({"id":"t1"}));
    assert_eq!(r["result"]["task"]["status"], "done");
    let r = call(
        &mut app,
        "task.claim",
        json!({"id":"t2","pane": b.0.to_string()}),
    );
    assert_eq!(r["result"]["task"]["status"], "claimed");
    // The formerly-conflicting path is now free for pane B.
    let r = call(
        &mut app,
        "lease.acquire",
        json!({"task":"t2","paths":["src/auth/token.rs"],"pane": b.0.to_string()}),
    );
    assert!(
        r.get("result").is_some(),
        "lease should be granted after release: {r}"
    );
}

#[test]
fn orchestration_routes_tasks_and_leases_by_project() {
    let _env = crate::persist::test_env("orch-project-scope");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let workspace_a = app.ws().id.clone();
    let other_root = crate::persist::config_dir().join("other-project");
    std::fs::create_dir_all(&other_root).unwrap();
    assert!(app.create_workspace_at(other_root));
    let workspace_b = app.ws().id.clone();
    let pane_b = app.layout().focus;

    fn call(app: &mut App, method: &str, params: Value) -> Value {
        let (reply, _rx) = mpsc::channel();
        let response = app.handle_api(&ApiRequest {
            id: "1".into(),
            method: method.into(),
            params,
            reply,
        });
        serde_json::from_str(&response).unwrap()
    }

    let ambiguous = call(&mut app, "task.add", json!({"title":"ambiguous"}));
    assert_eq!(ambiguous["error"]["code"], "workspace_required");

    let task_a = call(
        &mut app,
        "task.add",
        json!({"title":"A", "paths":["src/**"], "workspace_id":workspace_a}),
    );
    let task_b = call(
        &mut app,
        "task.add",
        json!({"title":"B", "paths":["src/**"], "workspace_id":workspace_b}),
    );
    assert_eq!(
        task_a["result"]["task"]["project"]["workspace_id"],
        workspace_a
    );
    assert_eq!(
        task_b["result"]["task"]["project"]["workspace_id"],
        workspace_b
    );

    let ambiguous_next = call(&mut app, "task.next", json!({}));
    assert_eq!(ambiguous_next["error"]["code"], "workspace_required");

    let wrong_project = call(
        &mut app,
        "task.start",
        json!({"id":"t1", "mode":"workspace", "workspace_id":workspace_b}),
    );
    assert_eq!(wrong_project["error"]["code"], "workspace_mismatch");

    // `task.next` must validate its focused-pane fallback against the
    // selected workspace before claiming the next task.
    app.active_ws = 0;
    let mismatched_next = call(&mut app, "task.next", json!({"workspace_id":workspace_b}));
    assert_eq!(mismatched_next["error"]["code"], "workspace_mismatch");
    assert_eq!(
        app.orch.task("t2").unwrap().status,
        crate::orch::TaskStatus::Queued
    );

    let next_b = call(
        &mut app,
        "task.next",
        json!({"workspace_id":workspace_b, "pane":pane_b.0.to_string()}),
    );
    assert_eq!(next_b["result"]["task"]["id"], "t2");

    app.orch
        .add_task("legacy".into(), vec![], vec![], None)
        .unwrap();
    app.active_ws = 0;
    let rejected_legacy = call(&mut app, "task.next", json!({"workspace_id":workspace_b}));
    assert_eq!(rejected_legacy["error"]["code"], "workspace_mismatch");
    let legacy = app.orch.task("t3").unwrap();
    assert_eq!(legacy.status, crate::orch::TaskStatus::Queued);
    assert!(legacy.project.is_none());
    let persisted = serde_json::to_value(&app.orch).unwrap();
    assert!(persisted["tasks"][2]["project"].is_null());

    let lease_b = call(
        &mut app,
        "lease.acquire",
        json!({"task":"t2", "paths":["src/**"], "pane":pane_b.0.to_string()}),
    );
    assert!(lease_b.get("result").is_some(), "{lease_b}");

    let start_a = call(
        &mut app,
        "task.start",
        json!({"id":"t1", "mode":"workspace"}),
    );
    assert_eq!(start_a["result"]["workspace_id"], workspace_a);
    assert_eq!(start_a["result"]["task"]["status"], "running");
    assert_eq!(app.orch.leases.len(), 2);
    assert!(app.orch.leases.iter().any(|lease| lease.pane == pane_b.0));
    assert!(app.orch.leases.iter().any(|lease| lease.pane != pane_b.0));
}

#[test]
fn orchestration_uses_the_focused_repository_beside_a_non_repo_workspace() {
    let _env = crate::persist::test_env("orch-focused-repository");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.workspaces[0].cwd = crate::persist::config_dir().join("launch-home");
    app.workspaces[0].worktree = None;
    assert!(app.ws().worktree.is_none());

    let repo = crate::persist::config_dir().join("solo");
    let repo_id = crate::ids::public_id("workspace");
    app.workspaces.push(Workspace {
        id: repo_id.clone(),
        name: "solo".into(),
        cwd: repo.clone(),
        branch: Some("main".into()),
        git_ahead_behind: None,
        worktree: Some(crate::git::WorktreeMembership {
            common_dir: repo.join(".git"),
            directory_identity: None,
            linked: false,
        }),
        tabs: vec![],
        active_tab: 0,
        pinned: false,
    });
    app.active_ws = 1;

    let call = |app: &mut App, method: &str, params: Value| {
        let (reply, _rx) = mpsc::channel();
        let response = app.handle_api(&ApiRequest {
            id: "1".into(),
            method: method.into(),
            params,
            reply,
        });
        serde_json::from_str::<Value>(&response).unwrap()
    };
    let added = call(&mut app, "task.add", json!({"title":"repository work"}));
    assert_eq!(added["result"]["task"]["project"]["workspace_id"], repo_id);

    app.active_ws = 0;
    let ambiguous = call(&mut app, "task.add", json!({"title":"ambiguous"}));
    assert_eq!(ambiguous["error"]["code"], "workspace_required");

    let other_repo = crate::persist::config_dir().join("other-project");
    app.workspaces.push(Workspace {
        id: crate::ids::public_id("workspace"),
        name: "other-project".into(),
        cwd: other_repo.clone(),
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![],
        active_tab: 0,
        pinned: false,
    });
    app.active_ws = 1;
    let multiple_non_git = call(&mut app, "task.add", json!({"title":"non-Git ambiguity"}));
    assert_eq!(multiple_non_git["error"]["code"], "workspace_required");

    app.workspaces[2].branch = Some("main".into());
    app.workspaces[2].worktree = Some(crate::git::WorktreeMembership {
        common_dir: other_repo.join(".git"),
        directory_identity: None,
        linked: false,
    });
    let two_repositories = call(&mut app, "task.add", json!({"title":"still ambiguous"}));
    assert_eq!(two_repositories["error"]["code"], "workspace_required");
}

#[test]
fn task_update_rejects_all_fields_after_merge_starts() {
    let _env = crate::persist::test_env("orch-update-complete");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.orch
        .add_task("work".into(), vec![], vec![], None)
        .unwrap();

    let call = |app: &mut App, params: Value| {
        let (reply, _r) = mpsc::channel();
        let resp = app.handle_api(&ApiRequest {
            id: "1".into(),
            method: "task.update".into(),
            params,
            reply,
        });
        serde_json::from_str::<Value>(&resp).unwrap()
    };

    app.orch
        .set_status("t1", crate::orch::TaskStatus::Merging)
        .unwrap();
    let response = call(&mut app, json!({"id":"t1", "output":"late output"}));
    assert_eq!(response["error"]["code"], "task_complete");

    app.orch
        .set_status("t1", crate::orch::TaskStatus::Merged)
        .unwrap();
    let response = call(&mut app, json!({"id":"t1", "note":"late note"}));
    assert_eq!(response["error"]["code"], "task_complete");
    assert!(app.orch.task("t1").unwrap().outputs.is_empty());
    assert!(app.orch.task("t1").unwrap().notes.is_empty());

    let response = call(&mut app, json!({"id":"t1", "status":"merged"}));
    assert_eq!(response["error"]["code"], "protected_status");
}
