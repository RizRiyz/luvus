use super::*;

#[test]
fn worktree_create_pending_is_carried_in_the_error_message() {
    assert!(is_worktree_create_pending(&(
        "git_error".into(),
        WORKTREE_CREATE_PENDING.into()
    )));
    assert!(!is_worktree_create_pending(&(
        WORKTREE_CREATE_PENDING.into(),
        "ordinary error".into()
    )));
}

/// A worktree groups directly under the node it branched from, wherever that
/// parent sits in the list — not at the worktree's raw creation position.
#[test]
fn worktrees_group_under_their_parent() {
    use std::path::Path;
    let sudos = Path::new("/repo/sudos/.git");
    let agave = Path::new("/repo/agave/.git");
    // Creation order: sudos (main), agave (main), a non-git node, then a
    // worktree of sudos added last — which is where the bug put it at the end.
    let nodes = vec![
        (Some(sudos), false), // 0 sudos main
        (Some(agave), false), // 1 agave main
        (None, false),        // 2 videoscript (not a repo)
        (Some(sudos), true),  // 3 test — a linked worktree of sudos
    ];
    // The worktree (3) nests right under sudos (0), not after videoscript.
    assert_eq!(
        group_worktrees(&nodes),
        vec![(0, false), (3, true), (1, false), (2, false)]
    );
}

/// Several worktrees of one repo stack under it, and a worktree whose main
/// checkout is not open still shows (as its own root, second pass).
#[test]
fn multiple_worktrees_and_an_orphan() {
    use std::path::Path;
    let a = Path::new("/r/a/.git");
    let b = Path::new("/r/b/.git");
    let nodes = vec![
        (Some(b), true),  // 0 orphan worktree of b (main b not open)
        (Some(a), false), // 1 main a
        (Some(a), true),  // 2 worktree a1
        (Some(a), true),  // 3 worktree a2
    ];
    assert_eq!(
        group_worktrees(&nodes),
        vec![(1, false), (2, true), (3, true), (0, false)]
    );
}

/// A plain workspace (not a linked worktree) never offers "Delete worktree" —
/// only worktree nodes can be deleted; a workspace can only be closed.
#[test]
fn delete_worktree_absent_for_a_plain_workspace() {
    let _env = crate::persist::test_env("wt-del-menu");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    // `App::new` uses the test process's cwd. Test runs may themselves be
    // launched from a linked Git worktree, so explicitly construct the plain
    // workspace this test is about instead of depending on the checkout.
    app.workspaces[0].worktree = None;
    let items = app.ws_menu_items(0);
    assert!(
        !items.contains(&WsMenuItem::DeleteWorktree),
        "a non-worktree node has no Delete worktree action"
    );
    assert!(items.contains(&WsMenuItem::Close), "but it can be closed");
}

/// The worktree-delete confirm cancels on any non-confirm key, and confirming
/// on a non-worktree node is a guarded no-op (never deletes a plain workspace).
#[test]
fn worktree_delete_confirm_cancels_and_guards() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let _env = crate::persist::test_env("wt-del-confirm");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    // See `delete_worktree_absent_for_a_plain_workspace`: never let this
    // guard-path test act on the worktree that happens to run the suite.
    app.workspaces[0].worktree = None;

    // A non-confirm key dismisses the modal.
    app.worktree_delete = Some(app.workspaces[0].id.clone());
    app.worktree_delete_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
    assert!(app.worktree_delete.is_none(), "n cancels");

    // Confirming on the default node (a main checkout, not a linked worktree)
    // removes nothing — the guard refuses to delete a plain workspace.
    let before = app.workspaces.len();
    app.worktree_delete = Some(app.workspaces[0].id.clone());
    app.worktree_delete_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    assert!(app.worktree_delete.is_none());
    assert_eq!(
        app.workspaces.len(),
        before,
        "a plain workspace is never deleted"
    );
}

#[test]
fn worktree_delete_runs_off_loop_and_keeps_the_branch() {
    let _env = crate::persist::test_env("wt-delete-background");
    let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-background");
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(wt.clone()));
    let id = app.ws().id.clone();
    assert!(app
        .ws()
        .worktree
        .as_ref()
        .is_some_and(|membership| membership.linked));

    app.worktree_delete = Some(id.clone());
    app.confirm_worktree_delete();
    assert!(app.worktree_deletes_inflight.contains_key(&id));
    assert!(app.workspaces.iter().any(|workspace| workspace.id == id));
    let progress_key = App::delete_progress_key(&id).canonical();
    assert!(app.bar.widgets.contains_key(&progress_key));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while app.worktree_deletes_inflight.contains_key(&id) {
        let event = rx
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .expect("background deletion completes");
        app.handle_event(event);
    }
    assert!(!wt.exists(), "linked checkout was removed");
    assert!(repo.exists(), "main checkout was preserved");
    assert!(crate::git::local::branch_exists(&repo, "feature"));
    assert!(!app.workspaces.iter().any(|workspace| workspace.id == id));
    assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 1);
    assert!(!app.bar.widgets.contains_key(&progress_key));
    assert_eq!(app.bar.notifications.len(), 1);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn worktree_delete_rejects_a_main_checkout_even_with_stale_sidebar_metadata() {
    let _env = crate::persist::test_env("wt-delete-main-guard");
    let (base, repo, _wt) = repo_with_sibling_worktree("wt-delete-main-guard");
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(repo.clone()));
    let id = app.ws().id.clone();
    app.workspaces[app.active_ws]
        .worktree
        .as_mut()
        .unwrap()
        .linked = true;

    app.worktree_delete = Some(id.clone());
    app.confirm_worktree_delete();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while app.worktree_deletes_inflight.contains_key(&id) {
        app.handle_event(
            rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("background validation completes"),
        );
    }
    assert!(repo.exists());
    assert!(app.workspaces.iter().any(|workspace| workspace.id == id));
    assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 2);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn worktree_delete_full_queue_leaves_workspace_and_checkout_intact() {
    let _env = crate::persist::test_env("wt-delete-queue-full");
    let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-queue-full");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(wt.clone()));
    let id = app.ws().id.clone();
    loop {
        if app
            .io_jobs
            .submit(app.app_tx.clone(), || Box::new(|_| false))
            .is_err()
        {
            break;
        }
    }

    app.worktree_delete = Some(id.clone());
    app.confirm_worktree_delete();
    assert!(!app.worktree_deletes_inflight.contains_key(&id));
    assert!(app.workspaces.iter().any(|workspace| workspace.id == id));
    assert!(wt.exists());
    assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 2);
    assert!(!app
        .bar
        .widgets
        .contains_key(&App::delete_progress_key(&id).canonical()));
    assert_eq!(app.bar.notifications.len(), 1);
    app.drain_io_jobs();
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn worktree_delete_second_admission_rejection_keeps_checkout_open() {
    let _env = crate::persist::test_env("wt-delete-second-queue-full");
    let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-second-queue-full");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(wt.clone()));
    let id = app.ws().id.clone();
    let identity = app
        .ws()
        .worktree
        .as_ref()
        .unwrap()
        .directory_identity
        .unwrap();

    // Model the interval after validation but before admitting the actual
    // removal job. Completed-but-unapplied jobs retain all eight permits.
    app.worktree_deletes_inflight.insert(
        id.clone(),
        PendingWorktreeDelete::capture(wt.clone(), identity).unwrap(),
    );
    loop {
        if app
            .io_jobs
            .submit(app.app_tx.clone(), || Box::new(|_| false))
            .is_err()
        {
            break;
        }
    }
    app.show_worktree_delete_progress(&id, &wt);
    app.continue_worktree_delete(
        id.clone(),
        repo.clone(),
        wt.clone(),
        identity,
        Ok(Some("feature".into())),
    );
    assert!(!app.worktree_deletes_inflight.contains_key(&id));
    assert!(app.workspaces.iter().any(|workspace| workspace.id == id));
    assert!(wt.exists());
    assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 2);
    assert!(!app
        .bar
        .widgets
        .contains_key(&App::delete_progress_key(&id).canonical()));
    assert_eq!(app.bar.notifications.len(), 1);
    app.drain_io_jobs();
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn worktree_delete_pending_path_cannot_be_reopened() {
    let _env = crate::persist::test_env("wt-delete-reopen");
    let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-reopen");
    let nested = wt.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(wt.clone()));
    let id = app.ws().id.clone();
    let identity = app
        .ws()
        .worktree
        .as_ref()
        .unwrap()
        .directory_identity
        .unwrap();

    // The background job remains in flight after its original workspace
    // closes. The same checkout and its alias are blocked; other paths work.
    app.worktree_deletes_inflight.insert(
        id.clone(),
        PendingWorktreeDelete::capture(wt.clone(), identity).unwrap(),
    );
    let index = app.workspaces.iter().position(|ws| ws.id == id).unwrap();
    app.close_workspace(index);
    let count = app.workspaces.len();
    assert!(!app.create_workspace_at(wt.clone()));
    assert_eq!(app.workspaces.len(), count);
    assert!(!app.create_workspace_at(nested.clone()));
    assert_eq!(app.workspaces.len(), count);
    assert!(app.create_workspace_at(repo.clone()));
    assert_eq!(app.workspaces.len(), count + 1);
    #[cfg(unix)]
    {
        let alias = base.join("alias");
        std::os::unix::fs::symlink(&wt, &alias).unwrap();
        assert!(!app.create_workspace_at(alias.clone()));
        assert!(!app.create_workspace_at(alias.join("nested")));
        assert_eq!(app.workspaces.len(), count + 1);
    }

    app.worktree_deletes_inflight.remove(&id);
    assert!(app.create_workspace_at(wt.clone()));
    assert!(repo.exists());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn worktree_delete_pending_blocks_agent_resume_before_pane_spawn() {
    let _env = crate::persist::test_env("wt-delete-resume");
    let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-resume");
    let nested = wt.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(wt.clone()));
    let id = app.ws().id.clone();
    let identity = app
        .ws()
        .worktree
        .as_ref()
        .unwrap()
        .directory_identity
        .unwrap();
    app.worktree_deletes_inflight.insert(
        id.clone(),
        PendingWorktreeDelete::capture(wt.clone(), identity).unwrap(),
    );
    let index = app.workspaces.iter().position(|ws| ws.id == id).unwrap();
    app.close_workspace(index);
    app.resumable = vec![
        crate::agent::SessionInfo {
            agent: "claude".into(),
            session_id: "pending-delete".into(),
            cwd: wt.clone(),
            updated: std::time::SystemTime::now(),
        },
        crate::agent::SessionInfo {
            agent: "claude".into(),
            session_id: "nested-delete".into(),
            cwd: nested,
            updated: std::time::SystemTime::now(),
        },
        crate::agent::SessionInfo {
            agent: "claude".into(),
            session_id: "unrelated".into(),
            cwd: repo.clone(),
            updated: std::time::SystemTime::now(),
        },
    ];
    let before_panes = app.panes.len();
    let before_workspaces = app.workspaces.len();

    app.resume_session(0);
    app.resume_session(1);
    assert_eq!(app.panes.len(), before_panes);
    assert_eq!(app.workspaces.len(), before_workspaces);
    assert_eq!(app.resumable.len(), 3, "resume remains available");
    app.resume_session(2);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while app.panes.len() == before_panes {
        app.handle_event(
            rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("unrelated session path validation completes"),
        );
    }
    assert_eq!(app.panes.len(), before_panes + 1);
    assert_eq!(app.workspaces.len(), before_workspaces + 1);
    assert_eq!(app.resumable.len(), 2);
    assert!(wt.exists());
    app.worktree_deletes_inflight.remove(&id);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn worktree_delete_pending_rejects_backend_create_in_nested_path() {
    let _env = crate::persist::test_env("wt-delete-backend-create");
    let (base, _repo, wt) = repo_with_sibling_worktree("wt-delete-backend-create");
    let nested = wt.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(wt.clone()));
    let id = app.ws().id.clone();
    let identity = app
        .ws()
        .worktree
        .as_ref()
        .unwrap()
        .directory_identity
        .unwrap();
    app.worktree_deletes_inflight.insert(
        id,
        PendingWorktreeDelete::capture(wt.clone(), identity).unwrap(),
    );
    let before_panes = app.panes.len();
    let before_workspaces = app.workspaces.len();
    let (reply, response) = mpsc::channel();
    app.start_backend_create(ApiRequest {
        id: "nested-create".into(),
        method: "terminal.backend.create".into(),
        params: serde_json::json!({
            "cwd": nested,
            "placement": {"kind": "workspace"},
            "focus": false,
        }),
        reply,
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let answer = loop {
        if let Ok(answer) = response.try_recv() {
            break answer;
        }
        app.handle_event(
            rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("backend create replies"),
        );
    };
    let answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(answer["error"]["code"], "create_failed", "{answer}");
    assert_eq!(app.panes.len(), before_panes);
    assert_eq!(app.workspaces.len(), before_workspaces);
    assert!(wt.exists());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn worktree_delete_pending_rejects_backend_sibling_in_checkout() {
    let _env = crate::persist::test_env("wt-delete-backend-sibling");
    let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-backend-sibling");
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(wt.clone()));
    let pane_id = app.layout().focus;
    let runtime = app.panes[&pane_id].terminal_runtime().unwrap();
    let workspace_id = app.ws().id.clone();
    let identity = app
        .ws()
        .worktree
        .as_ref()
        .unwrap()
        .directory_identity
        .unwrap();
    app.worktree_deletes_inflight.insert(
        workspace_id,
        PendingWorktreeDelete::capture(wt.clone(), identity).unwrap(),
    );
    let before_panes = app.panes.len();
    let (reply, response) = mpsc::channel();
    app.start_backend_create(ApiRequest {
        id: "sibling-create".into(),
        method: "terminal.backend.create".into(),
        params: serde_json::json!({
            "cwd": repo,
            "placement": {"kind": "sibling", "of_terminal": {
                "server_generation": app.backend_server_generation,
                "terminal_id": runtime.terminal_id,
                "pane_id": pane_id.0.to_string(),
            }},
            "focus": false,
        }),
        reply,
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let answer = loop {
        if let Ok(answer) = response.try_recv() {
            break answer;
        }
        app.handle_event(
            rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("backend create replies"),
        );
    };
    let answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(answer["error"]["code"], "create_failed", "{answer}");
    assert_eq!(answer["error"]["dispatch"], "not_started", "{answer}");
    assert_eq!(app.panes.len(), before_panes);
    assert!(wt.exists());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn backend_create_discarded_after_spawn_reports_started() {
    let _env = crate::persist::test_env("wt-delete-backend-started");
    let (base, _repo, wt) = repo_with_sibling_worktree("wt-delete-backend-started");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(wt.clone()));
    let workspace_id = app.ws().id.clone();
    let identity = app
        .ws()
        .worktree
        .as_ref()
        .unwrap()
        .directory_identity
        .unwrap();
    let pane_id = PaneId::alloc();
    let shell = crate::platform::resolve_shell(&app.config.shell);
    let pane = Pane::spawn(
        pane_id,
        80,
        24,
        wt.clone(),
        app.app_tx.clone(),
        None,
        &shell,
        app.config.scrollback_bytes(),
        app.pane_appearance,
    )
    .unwrap();
    app.worktree_deletes_inflight.insert(
        workspace_id,
        PendingWorktreeDelete::capture(wt.clone(), identity).unwrap(),
    );
    let before_panes = app.panes.len();
    let (reply, response) = mpsc::channel();
    app.finish_backend_create(
        "discarded-create".into(),
        reply,
        pane_id,
        wt.clone(),
        None,
        None,
        crate::terminal::backend::CreateCommit {
            placement: crate::terminal::backend::CreatePlacement::Workspace,
            focus: false,
            label: None,
            restore: true,
            restore_explicit: false,
        },
        Ok(pane),
    );
    let answer: serde_json::Value = serde_json::from_str(
        &response
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(answer["error"]["dispatch"], "started", "{answer}");
    assert_eq!(app.panes.len(), before_panes);
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn unresolved_worktree_delete_allows_unrelated_workspace_resume_and_backend() {
    let _env = crate::persist::test_env("wt-delete-unresolved");
    let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-unresolved");
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(wt.clone()));
    let id = app.ws().id.clone();
    let identity = app
        .ws()
        .worktree
        .as_ref()
        .unwrap()
        .directory_identity
        .unwrap();
    app.worktree_deletes_inflight.insert(
        id.clone(),
        PendingWorktreeDelete::unresolved(wt.clone(), identity),
    );
    let before = app.panes.len();
    assert!(!app.create_workspace_at(wt.clone()));
    assert!(app.create_workspace_at(repo.clone()));
    // The active-workspace resume preference must not put independent work
    // into the workspace that is about to be closed by deletion.
    app.active_ws = app
        .workspaces
        .iter()
        .position(|workspace| workspace.id == id)
        .unwrap();
    app.config.layout.resume_in_new_workspace = false;
    app.resumable.push(crate::agent::SessionInfo {
        agent: "claude".into(),
        session_id: "unrelated-resume".into(),
        cwd: repo.clone(),
        updated: std::time::SystemTime::now(),
    });
    app.resume_session(app.resumable.len() - 1);
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.panes.len() < before + 2 {
        app.handle_event(
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("unrelated resume completes"),
        );
    }
    assert_ne!(app.ws().id, id);
    let answer = api_call_with_workers(
        &mut app,
        &rx,
        "terminal.backend.create",
        serde_json::json!({"cwd":repo,"placement":{"kind":"workspace"},"focus":false}),
    );
    assert_eq!(answer["result"]["state"], "succeeded", "{answer}");
    assert_eq!(app.panes.len(), before + 3);
    assert!(app.worktree_deletes_inflight[&id].resolved_path.is_none());
    assert!(wt.exists());
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn workspace_open_uses_checked_symlink_target_during_delete() {
    let _env = crate::persist::test_env("wt-delete-symlink-target");
    let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-symlink-target");
    let alias = base.join("alias");
    std::os::unix::fs::symlink(&repo, &alias).unwrap();
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(wt.clone()));
    let workspace_id = app.ws().id.clone();
    let identity = app
        .ws()
        .worktree
        .as_ref()
        .unwrap()
        .directory_identity
        .unwrap();
    app.worktree_deletes_inflight.insert(
        workspace_id,
        PendingWorktreeDelete::capture(wt.clone(), identity).unwrap(),
    );
    app.remember_closed_workspace_path(alias.clone());
    app.remember_closed_workspace_path(std::fs::canonicalize(&repo).unwrap());
    assert!(app.create_workspace_at(alias.clone()));
    assert!(!app.automatic_workspace_open_is_suppressed(&alias));
    assert!(!app.automatic_workspace_open_is_suppressed(&std::fs::canonicalize(&repo).unwrap()));
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&wt, &alias).unwrap();
    let opened = std::fs::canonicalize(&repo).unwrap();
    assert_eq!(app.ws().cwd, opened);
    assert_eq!(app.panes[&app.layout().focus].cwd, opened);
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn resume_uses_resolved_destination_when_alias_changes_before_completion() {
    let _env = crate::persist::test_env("wt-delete-resume-alias");
    let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-resume-alias");
    let alias = base.join("alias");
    std::os::unix::fs::symlink(&repo, &alias).unwrap();
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(wt.clone()));
    let id = app.ws().id.clone();
    let identity = app
        .ws()
        .worktree
        .as_ref()
        .unwrap()
        .directory_identity
        .unwrap();
    app.worktree_deletes_inflight.insert(
        id,
        PendingWorktreeDelete::capture(wt.clone(), identity).unwrap(),
    );
    app.resumable = vec![crate::agent::SessionInfo {
        agent: "claude".into(),
        session_id: "checked-alias".into(),
        cwd: alias.clone(),
        updated: std::time::SystemTime::now(),
    }];
    app.resume_session(0);
    let deadline = Instant::now() + Duration::from_secs(10);
    let completion = loop {
        let event = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        if matches!(event, AppEvent::IoCompleted(_)) {
            break event;
        }
        app.handle_event(event);
    };
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&wt, &alias).unwrap();
    app.handle_event(completion);
    assert_eq!(
        app.panes[&app.layout().focus].cwd,
        std::fs::canonicalize(&repo).unwrap()
    );
    assert!(app.resumable.is_empty());
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn worktree_delete_rechecks_new_nested_workspace_after_resolution() {
    let _env = crate::persist::test_env("wt-delete-late-open");
    for sibling in [false, true] {
        let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-late-open");
        let alias = base.join("alias");
        let nested = wt.join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::os::unix::fs::symlink(&wt, &alias).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(alias));
        let id = app.ws().id.clone();
        app.worktree_delete = Some(id.clone());
        app.confirm_worktree_delete();
        let deadline = Instant::now() + Duration::from_secs(10);
        let completion = loop {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if matches!(event, AppEvent::IoCompleted(_)) {
                break event;
            }
            app.handle_event(event);
        };
        assert!(app.worktree_deletes_inflight[&id].resolved_path.is_none());
        if sibling {
            assert!(app.create_workspace_at(repo.clone()));
            let pane = app.layout().focus;
            let runtime = app.panes[&pane].terminal_runtime().unwrap();
            let generation = app.backend_server_generation.clone();
            let answer = api_call_with_workers(
                &mut app,
                &rx,
                "terminal.backend.create",
                serde_json::json!({"cwd":nested,"focus":false,"placement":{
                    "kind":"sibling","of_terminal":{
                        "server_generation":generation,"terminal_id":runtime.terminal_id,
                        "pane_id":pane.0.to_string()
                    }
                }}),
            );
            assert_eq!(answer["result"]["state"], "succeeded", "{answer}");
        } else {
            assert!(app.create_workspace_at(nested));
        }
        app.handle_event(completion);
        assert!(!app.worktree_deletes_inflight.contains_key(&id));
        assert!(app.workspaces.iter().any(|workspace| workspace.id == id));
        assert!(wt.exists());
        assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[test]
fn worktree_delete_rejects_another_open_workspace_at_the_target() {
    let _env = crate::persist::test_env("wt-delete-duplicate-open");
    let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-duplicate-open");
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(wt.clone()));
    let original = app.ws().id.clone();
    #[cfg(unix)]
    let duplicate_path = {
        let alias = base.join("alias");
        std::os::unix::fs::symlink(&wt, &alias).unwrap();
        alias
    };
    #[cfg(not(unix))]
    let duplicate_path = wt.clone();
    assert!(app.create_workspace_at(duplicate_path));
    let duplicate = app.ws().id.clone();

    app.worktree_delete = Some(original.clone());
    app.confirm_worktree_delete();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while app.worktree_deletes_inflight.contains_key(&original) {
        app.handle_event(
            rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("duplicate workspace validation completes"),
        );
    }
    assert!(!app.worktree_deletes_inflight.contains_key(&original));
    assert!(app.workspaces.iter().any(|ws| ws.id == original));
    assert!(app.workspaces.iter().any(|ws| ws.id == duplicate));
    assert!(wt.exists());
    assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 2);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn worktree_delete_rejects_an_existing_nested_workspace() {
    let _env = crate::persist::test_env("wt-delete-nested-open");
    let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-nested-open");
    let nested = wt.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(wt.clone()));
    let target_id = app.ws().id.clone();
    assert!(app.create_workspace_at(nested));
    let nested_id = app.ws().id.clone();

    app.worktree_delete = Some(target_id.clone());
    app.confirm_worktree_delete();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while app.worktree_deletes_inflight.contains_key(&target_id) {
        app.handle_event(
            rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("nested workspace validation completes"),
        );
    }
    assert!(!app.worktree_deletes_inflight.contains_key(&target_id));
    assert!(app.workspaces.iter().any(|ws| ws.id == target_id));
    assert!(app.workspaces.iter().any(|ws| ws.id == nested_id));
    assert!(wt.exists());
    assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 2);
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn worktree_delete_rejects_an_existing_symlinked_nested_workspace() {
    let _env = crate::persist::test_env("wt-delete-nested-alias");
    let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-nested-alias");
    let nested = wt.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let alias = base.join("alias");
    std::os::unix::fs::symlink(&wt, &alias).unwrap();
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(wt.clone()));
    let target_id = app.ws().id.clone();
    assert!(app.create_workspace_at(alias.join("nested")));
    let nested_id = app.ws().id.clone();

    app.worktree_delete = Some(target_id.clone());
    app.confirm_worktree_delete();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while app.worktree_deletes_inflight.contains_key(&target_id) {
        app.handle_event(
            rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("nested alias validation completes"),
        );
    }
    assert!(app.workspaces.iter().any(|ws| ws.id == target_id));
    assert!(app.workspaces.iter().any(|ws| ws.id == nested_id));
    assert!(wt.exists());
    assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 2);
    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn worktree_delete_rechecks_stale_symlink_workspace_identity() {
    let _env = crate::persist::test_env("wt-delete-stale-alias");
    let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-stale-alias");
    let alias = base.join("alias");
    std::os::unix::fs::symlink(&wt, &alias).unwrap();
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(alias.clone()));
    let alias_id = app.ws().id.clone();
    let old_identity = app.ws().worktree.as_ref().unwrap().directory_identity;

    let original = base.join("original");
    let moved = std::process::Command::new("git")
        .args(["worktree", "move"])
        .arg(&wt)
        .arg(&original)
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(
        moved.status.success(),
        "{}",
        String::from_utf8_lossy(&moved.stderr)
    );
    let added = std::process::Command::new("git")
        .args(["worktree", "add", "-q", "-b", "replacement"])
        .arg(&wt)
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    assert_ne!(old_identity, crate::platform::directory_identity(&alias));

    assert!(app.create_workspace_at(wt.clone()));
    let target_id = app.ws().id.clone();
    app.worktree_delete = Some(target_id.clone());
    app.confirm_worktree_delete();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while app.worktree_deletes_inflight.contains_key(&target_id) {
        app.handle_event(
            rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("alias validation completes"),
        );
    }
    assert!(wt.exists(), "replacement checkout must remain");
    assert!(app.workspaces.iter().any(|ws| ws.id == alias_id));
    assert!(app.workspaces.iter().any(|ws| ws.id == target_id));
    assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 3);
    crate::git::local::worktree_remove_force(&repo, &wt).unwrap();
    crate::git::local::worktree_remove_force(&repo, &original).unwrap();
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn worktree_delete_progress_keys_do_not_collide_for_similar_names() {
    let _env = crate::persist::test_env("wt-delete-progress-keys");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.show_worktree_delete_progress("workspace_a", Path::new("/repo/feat_k"));
    app.show_worktree_delete_progress("workspace_b", Path::new("/repo/feat-k"));
    assert!(app
        .bar
        .widgets
        .contains_key(&App::delete_progress_key("workspace_a").canonical()));
    assert!(app
        .bar
        .widgets
        .contains_key(&App::delete_progress_key("workspace_b").canonical()));
}

#[test]
fn worktree_delete_rejects_replacement_at_the_confirmed_path() {
    let _env = crate::persist::test_env("wt-delete-replacement");
    let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-replacement");
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let membership = worktree_membership(&wt).unwrap();
    let identity = membership.directory_identity.unwrap();
    let id = crate::ids::public_id("workspace");
    app.workspaces.push(Workspace {
        id: id.clone(),
        name: "confirmed".into(),
        cwd: wt.clone(),
        branch: Some("feature".into()),
        git_ahead_behind: None,
        worktree: Some(membership),
        tabs: vec![],
        active_tab: 0,
        pinned: false,
    });

    // Move the original checkout so its directory identity remains live,
    // then put a different linked checkout at the confirmed path.
    let original = base.join("original");
    let moved = std::process::Command::new("git")
        .args(["worktree", "move"])
        .arg(&wt)
        .arg(&original)
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(
        moved.status.success(),
        "{}",
        String::from_utf8_lossy(&moved.stderr)
    );
    let added = std::process::Command::new("git")
        .args(["worktree", "add", "-q", "-b", "replacement"])
        .arg(&wt)
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    assert_ne!(crate::platform::directory_identity(&wt), Some(identity));

    app.worktree_delete = Some(id.clone());
    app.confirm_worktree_delete();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while app.worktree_deletes_inflight.contains_key(&id) {
        app.handle_event(
            rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("replacement validation completes"),
        );
    }
    assert!(wt.exists(), "the replacement must not be deleted");
    assert!(app.workspaces.iter().any(|workspace| workspace.id == id));

    // A replacement after the first Git scan is also stopped by the
    // worker's identity check before it invokes the removal command.
    app.worktree_deletes_inflight.insert(
        id.clone(),
        PendingWorktreeDelete::capture(wt.clone(), identity).unwrap(),
    );
    app.continue_worktree_delete(
        id.clone(),
        repo.clone(),
        wt.clone(),
        identity,
        Ok(Some("feature".into())),
    );
    while app.worktree_deletes_inflight.contains_key(&id) {
        app.handle_event(
            rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("removal guard completes"),
        );
    }
    assert!(wt.exists(), "the replacement must survive the second guard");
    assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 3);
    crate::git::local::worktree_remove_force(&repo, &wt).unwrap();
    crate::git::local::worktree_remove_force(&repo, &original).unwrap();
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn picker_w_creates_a_worktree_only_on_a_repo() {
    let mk = |path: &str, is_repo: bool| crate::app::FolderPicker {
        path: std::path::PathBuf::from(path),
        entries: Vec::new(),
        cursor: 0,
        creating: None,
        going_to: None,
        go_to_cycle: None,
        go_to_generation: 0,
        go_to_scanning: None,
        error: None,
        is_repo,
        show_hidden: false,
    };

    // On a git repo: `w` closes the picker and opens the branch prompt,
    // targeting the browsed folder.
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.picker = Some(mk("/tmp/some-repo", true));
    app.handle_picker_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
    assert!(app.picker.is_none(), "picker closes");
    assert!(app.worktree_prompt.is_some(), "branch prompt opens");
    assert_eq!(
        app.worktree_repo,
        Some(std::path::PathBuf::from("/tmp/some-repo"))
    );

    // On a plain folder: `w` is inert.
    let (tx2, _rx2) = std::sync::mpsc::channel();
    let mut app2 = App::new(80, 24, tx2).unwrap();
    app2.picker = Some(mk("/tmp/plain", false));
    app2.handle_picker_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
    assert!(app2.picker.is_some(), "non-repo: picker stays open");
    assert!(app2.worktree_prompt.is_none(), "non-repo: no prompt");
}

#[test]
fn worktree_prompt_surfaces_errors_instead_of_silently_failing() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    // A non-repo target → create_worktree fails at the is_repo check.
    app.worktree_repo = Some(std::path::PathBuf::from("/definitely/not/a/repo"));
    app.worktree_prompt = Some("feature".to_string());

    app.handle_worktree_prompt_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        app.worktree_error.is_some(),
        "the failure is shown, not swallowed"
    );
    assert!(
        app.worktree_prompt.is_some(),
        "prompt stays open so you can retry"
    );
    assert!(
        app.worktree_repo.is_some(),
        "target repo is retained for the retry"
    );

    // Editing the branch clears the stale error.
    app.handle_worktree_prompt_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    assert!(app.worktree_error.is_none(), "editing clears the error");

    // Esc tears the whole prompt down.
    app.handle_worktree_prompt_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.worktree_prompt.is_none() && app.worktree_repo.is_none());
}

#[test]
fn api_worktree_remove_protects_live_agent_task_and_lease() {
    let _env = crate::persist::test_env("worktree-remove-in-use");
    let (base, _repo, worktree) = repo_with_sibling_worktree("worktree-remove-in-use");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(worktree.clone()));
    let workspace_id = app.ws().id.clone();
    let pane = app.layout().focus;
    let alternate_spelling = worktree.join("..").join("wt-feature");

    let status = app.status.get_mut(&pane).unwrap();
    status.agent = "codex".into();
    status.state = State::Working;

    let added = api_call(
        &mut app,
        "task.add",
        json!({"title":"active worktree task", "workspace_id":workspace_id}),
    );
    assert_eq!(added["result"]["task"]["id"], "t1", "{added}");
    let claimed = api_call(
        &mut app,
        "task.claim",
        json!({"id":"t1", "pane":pane.0.to_string()}),
    );
    assert_eq!(claimed["result"]["task"]["status"], "claimed", "{claimed}");
    app.orch.bind_worktree(
        "t1",
        Some(worktree.to_string_lossy().into_owned()),
        Some("feature".into()),
    );
    app.orch
        .set_status("t1", crate::orch::TaskStatus::Running)
        .unwrap();
    let lease = api_call(
        &mut app,
        "lease.acquire",
        json!({"task":"t1", "paths":["src/**"], "pane":pane.0.to_string()}),
    );
    assert_eq!(lease["result"]["lease"]["id"], "l1", "{lease}");

    let refused = api_call(
        &mut app,
        "worktree.remove",
        json!({"path":alternate_spelling}),
    );
    assert_eq!(refused["error"]["code"], "worktree_in_use", "{refused}");
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(message.contains(&format!("{}:codex:working", pane.0)));
    assert!(message.contains("t1:running"));
    assert!(message.contains(&format!("l1:pane={}:task=t1", pane.0)));
    assert!(
        worktree.exists(),
        "refusal happens before filesystem deletion"
    );
    assert!(app
        .workspaces
        .iter()
        .any(|workspace| workspace.id == workspace_id));
    assert_eq!(app.orch.task("t1").unwrap().assignee, Some(pane.0));
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Running
    );
    assert_eq!(app.orch.leases.len(), 1);

    let unknown_field = api_call(
        &mut app,
        "worktree.remove",
        json!({"path":worktree, "recursive":true}),
    );
    assert_eq!(unknown_field["error"]["code"], "invalid_request");
    let empty_path = api_call(&mut app, "worktree.remove", json!({"path":""}));
    assert_eq!(empty_path["error"]["code"], "invalid_request");

    let invalid_force = api_call(
        &mut app,
        "worktree.remove",
        json!({"path":worktree, "force":"yes"}),
    );
    assert_eq!(invalid_force["error"]["code"], "invalid_request");
    assert!(worktree.exists());

    let forced = api_call(
        &mut app,
        "worktree.remove",
        json!({"path":worktree.join("..").join("wt-feature"), "force":true}),
    );
    assert_eq!(forced["result"]["type"], "ok", "{forced}");
    assert!(!worktree.exists());
    assert!(!app
        .workspaces
        .iter()
        .any(|workspace| workspace.id == workspace_id));
    assert!(app.orch.leases.is_empty());

    drop(app);
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn forced_worktree_remove_closes_cross_workspace_pane_in_deleted_cwd() {
    let _env = crate::persist::test_env("worktree-remove-cross-workspace");
    let (base, _repo, worktree) = repo_with_sibling_worktree("worktree-remove-cross-workspace");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let workspace_id = app.ws().id.clone();
    let stable_pane = app.layout().focus;
    let cross_workspace_pane = app
        .split_pane(stable_pane, Axis::Col, true)
        .expect("split pane");
    let nested_cwd = worktree.join("nested");
    std::fs::create_dir_all(&nested_cwd).unwrap();
    app.panes.get_mut(&cross_workspace_pane).unwrap().cwd = nested_cwd;

    assert!(app.create_workspace_at(worktree.clone()));
    let removed_workspace_id = app.ws().id.clone();
    let status = app.status.get_mut(&cross_workspace_pane).unwrap();
    status.agent = "codex".into();
    status.state = State::Working;

    let added = api_call(
        &mut app,
        "task.add",
        json!({"title":"cross workspace worker", "workspace_id":workspace_id}),
    );
    assert_eq!(added["result"]["task"]["id"], "t1", "{added}");
    let claimed = api_call(
        &mut app,
        "task.claim",
        json!({"id":"t1", "pane":cross_workspace_pane.0.to_string()}),
    );
    assert_eq!(claimed["result"]["task"]["status"], "claimed", "{claimed}");
    app.orch
        .set_status("t1", crate::orch::TaskStatus::Running)
        .unwrap();
    let lease = api_call(
        &mut app,
        "lease.acquire",
        json!({
            "task":"t1",
            "paths":["src/**"],
            "pane":cross_workspace_pane.0.to_string()
        }),
    );
    assert_eq!(lease["result"]["lease"]["id"], "l1", "{lease}");

    let forced = api_call(
        &mut app,
        "worktree.remove",
        json!({"path":worktree.join("..").join("wt-feature"), "force":true}),
    );
    assert_eq!(forced["result"]["type"], "ok", "{forced}");
    assert!(!worktree.exists());
    assert!(app.panes.contains_key(&stable_pane));
    assert!(!app.panes.contains_key(&cross_workspace_pane));
    assert!(!app
        .workspaces
        .iter()
        .any(|workspace| workspace.id == removed_workspace_id));
    assert_eq!(app.orch.task("t1").unwrap().assignee, None);
    assert!(app.orch.leases.is_empty());

    drop(app);
    std::fs::remove_dir_all(base).unwrap();
}

#[cfg(unix)]
#[test]
fn forced_worktree_remove_preserves_pane_through_outbound_symlink() {
    let _env = crate::persist::test_env("worktree-remove-outbound-symlink");
    let (base, _repo, worktree) = repo_with_sibling_worktree("worktree-remove-outbound-symlink");
    let outside = base.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let link = worktree.join("outside-link");
    std::os::unix::fs::symlink(&outside, &link).unwrap();

    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let stable = app.layout().focus;
    let outside_pane = app.split_pane(stable, Axis::Col, true).unwrap();
    app.panes.get_mut(&outside_pane).unwrap().cwd = link;
    let status = app.status.get_mut(&outside_pane).unwrap();
    status.agent = "codex".into();
    status.state = State::Working;

    assert!(app.worktree_remove_blockers(&worktree).is_empty());
    let forced = api_call(
        &mut app,
        "worktree.remove",
        json!({"path":worktree, "force":true}),
    );
    assert_eq!(forced["result"]["type"], "ok", "{forced}");
    assert!(!worktree.exists());
    assert!(outside.exists());
    assert!(app.panes.contains_key(&outside_pane));

    drop(app);
    std::fs::remove_dir_all(base).unwrap();
}

#[cfg(unix)]
#[test]
fn forced_worktree_remove_closes_nested_symlink_owners() {
    let _env = crate::persist::test_env("worktree-remove-nested-symlink");
    let (base, _repo, worktree) = repo_with_sibling_worktree("worktree-remove-nested-symlink");
    let nested = worktree.join("nested");
    std::fs::create_dir_all(nested.join("child")).unwrap();
    let alias = base.join("nested-alias");
    std::os::unix::fs::symlink(&nested, &alias).unwrap();

    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let stable = app.layout().focus;
    let cross_workspace_pane = app.split_pane(stable, Axis::Col, true).unwrap();
    app.panes.get_mut(&cross_workspace_pane).unwrap().cwd = alias.join("child");
    assert!(app.create_workspace_at(worktree.clone()));
    let removed_workspace = app.ws().id.clone();
    let removed_pane = app.layout().focus;
    app.workspaces[app.active_ws].cwd = alias.clone();
    app.panes.get_mut(&removed_pane).unwrap().cwd = alias;

    let forced = api_call(
        &mut app,
        "worktree.remove",
        json!({"path":worktree, "force":true}),
    );
    assert_eq!(forced["result"]["type"], "ok", "{forced}");
    assert!(!worktree.exists());
    assert!(app.panes.contains_key(&stable));
    assert!(!app.panes.contains_key(&cross_workspace_pane));
    assert!(!app.panes.contains_key(&removed_pane));
    assert!(!app
        .workspaces
        .iter()
        .any(|workspace| workspace.id == removed_workspace));

    drop(app);
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn worktree_remove_completion_reconciles_changed_ownership() {
    let _env = crate::persist::test_env("worktree-remove-reconcile-ownership");
    let (base, repo, worktree) = repo_with_sibling_worktree("worktree-remove-reconcile-ownership");
    let outside = base.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let stable_pane = app.layout().focus;

    assert!(app.create_workspace_at(worktree.clone()));
    let moved_workspace = app.ws().id.clone();
    let moved_pane = app.layout().focus;
    let ownership = app.capture_worktree_remove_ownership(&worktree);

    app.workspaces[app.active_ws].cwd = outside.clone();
    app.panes.get_mut(&moved_pane).unwrap().cwd = outside;
    app.active_ws = 0;
    let entered_pane = app
        .split_pane(stable_pane, Axis::Col, true)
        .expect("split pane");
    app.panes.get_mut(&entered_pane).unwrap().cwd = worktree.join("nested");
    assert!(app.create_workspace_at(worktree.clone()));
    let entered_workspace = app.ws().id.clone();

    crate::git::local::worktree_remove_force(&repo, &worktree).unwrap();
    app.finish_explicit_worktree_remove(ownership);

    assert!(app
        .workspaces
        .iter()
        .any(|workspace| workspace.id == moved_workspace));
    assert!(app.panes.contains_key(&moved_pane));
    assert!(!app
        .workspaces
        .iter()
        .any(|workspace| workspace.id == entered_workspace));
    assert!(!app.panes.contains_key(&entered_pane));
    assert!(app.panes.contains_key(&stable_pane));

    drop(app);
    std::fs::remove_dir_all(base).unwrap();
}

#[cfg(unix)]
#[test]
fn api_worktree_create_uses_configured_module_provider() {
    use std::os::unix::fs::PermissionsExt;

    let _env = crate::persist::test_env("module-provider-api-create");
    let (base, repo, _sibling) = repo_with_sibling_worktree("module-provider-api-create");
    let path = base.join("wt-topic");
    let module = base.join("module");
    std::fs::create_dir_all(&module).unwrap();
    let fake = module.join("create-worktree");
    std::fs::write(
        &fake,
        r#"#!/bin/sh
if env | grep -q '^LUVUS_WORKTREE_'; then
  printf '%s\n' 'legacy worktree request environment was set' >&2
  exit 3
fi
request="$LUVUS_MODULE_STATE_DIR/request.json"
cat > "$request"
repo=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["repository"])' "$request")
branch=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["branch"])' "$request")
branch_exists=$(python3 -c 'import json,sys; print(str(json.load(open(sys.argv[1]))["branch_exists"]).lower())' "$request")
if [ "$branch" = hook-error ]; then
  printf '%s\n' 'provider needs interactive approval' >&2
  exit 2
fi
if [ "$branch_exists" = false ]; then create='-b'; fi
safe=$(printf '%s' "$branch" | tr '/ ' '--')
target="$(dirname "$repo")/wt-$safe"
git -C "$repo" worktree add -q $create "$branch" "$target"
if [ "$branch" = post-create-error ]; then
  printf '%s\n' 'uncommitted provider work' > "$target/uncommitted.txt"
  printf '%s\n' 'provider failed after creating the worktree' >&2
  exit 2
fi
if [ "$branch" = invalid-json ]; then
  printf '%s\n' 'uncommitted provider work' > "$target/uncommitted.txt"
  printf '%s\n' 'provider log on stdout'
  exit 0
fi
printf '%s\n' "{\"path\":\"$target\"}"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        module.join("luvus-module.toml"),
        r#"id = "example.worktree"
name = "Worktree provider"
version = "0.1.0"
min_luvus_version = "0.14.0"
[worktree_provider]
command = ["./create-worktree"]
remove_command = ["./remove-worktree"]
identity_bound_remove = true
"#,
    )
    .unwrap();
    let remove = module.join("remove-worktree");
    std::fs::write(
        &remove,
        r#"#!/bin/sh
if env | grep -q '^LUVUS_WORKTREE_'; then
  printf '%s\n' 'legacy worktree request environment was set' >&2
  exit 3
fi
request="$LUVUS_MODULE_STATE_DIR/remove-request.json"
cat > "$request"
repo=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["repository"])' "$request")
path=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["path"])' "$request")
branch=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["branch"])' "$request")
force=$(python3 -c 'import json,sys; print(str(json.load(open(sys.argv[1]))["force"]).lower())' "$request")
expected=$(python3 -c 'import json,sys; print("yes" if json.load(open(sys.argv[1])).get("expected_identity") else "no")' "$request")
if [ "$expected" = yes ]; then
  # Move first, then verify the moved directory before removing it. A changed
  # path may be moved temporarily, but it must never be the deletion target.
  quarantine="${path}.removing.$$"
  git -C "$repo" worktree move "$path" "$quarantine" || exit 4
  if ! python3 -c 'import json,os,sys; e=json.load(open(sys.argv[1]))["expected_identity"]; s=os.stat(sys.argv[2]); sys.exit(0 if (s.st_dev == e["volume"] and s.st_ino == e["file"]) else 4)' "$request" "$quarantine"; then
    git -C "$repo" worktree move "$quarantine" "$path"
    exit 4
  fi
  path="$quarantine"
fi
if [ "$branch" = stdout-remove ]; then
  git -C "$repo" worktree remove "$path"
  printf noise
  exit 0
fi
if [ "$branch" = stdout-no-remove ]; then printf noise; exit 0; fi
if [ "$branch" = no-remove ]; then exit 0; fi
if [ "$force" = true ]; then force_arg='--force'; fi
git -C "$repo" worktree remove $force_arg "$path"
if [ "$branch" = post-remove-error ]; then
  printf '%s\n' 'provider failed after removing the worktree' >&2
  exit 2
fi
"#,
    )
    .unwrap();
    std::fs::set_permissions(&remove, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (tx, events) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.module_link_with(&module, true, None).unwrap();
    let info = api_call(
        &mut app,
        "module.info",
        serde_json::json!({"id":"example.worktree"}),
    );
    assert_eq!(info["result"]["worktree_provider"], true);
    assert_eq!(info["result"]["worktree_remove_provider"], true);
    app.workspaces[0].cwd = repo.clone();
    app.config.worktree = crate::config::WorktreeConfig {
        provider: "example.worktree".into(),
    };
    let (reply, response) = mpsc::channel();
    app.handle_event(AppEvent::Api(ApiRequest {
        id: "create".into(),
        method: "worktree.create".into(),
        params: serde_json::json!({"branch":"topic"}),
        reply,
    }));
    assert!(response.try_recv().is_err(), "provider request is parked");
    let ping = api_call(&mut app, "ping", serde_json::json!({}));
    assert_eq!(ping["result"]["type"], "pong");
    let response = loop {
        if let Ok(response) = response.try_recv() {
            break serde_json::from_str::<serde_json::Value>(&response).unwrap();
        }
        app.handle_event(
            events
                .recv_timeout(std::time::Duration::from_secs(3))
                .expect("provider completion"),
        );
    };
    assert_eq!(
        response["result"]["path"],
        path.display().to_string(),
        "{response}"
    );
    assert!(crate::platform::same_path(&app.ws().cwd, &path));
    let request: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            crate::module::paths::state_dir("example.worktree").join("request.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(request["version"], 1);
    assert_eq!(request["operation"], "create");
    assert_eq!(request["repository"], repo.display().to_string());
    assert_eq!(request["branch"], "topic");
    assert_eq!(request["branch_exists"], false);

    app.orch
        .add_task("module worker".into(), vec![], vec![], None)
        .unwrap();
    let workspace_id = app.ws().id.clone();
    let started = api_call_with_workers(
        &mut app,
        &events,
        "task.start",
        serde_json::json!({
            "id":"t1",
            "mode":"worktree",
            "workspace_id":workspace_id
        }),
    );
    assert_eq!(started["result"]["branch"], "luvus/t1");
    assert_eq!(started["result"]["mode"], "worktree");
    assert!(started["result"]["pane"].as_str().is_some());
    let task_path = std::path::PathBuf::from(started["result"]["worktree"].as_str().unwrap());
    assert!(crate::platform::same_path(&app.ws().cwd, &task_path));

    let topic_workspace = app
        .workspaces
        .iter()
        .find(|workspace| crate::platform::same_path(&workspace.cwd, &path))
        .unwrap()
        .id
        .clone();
    let alternate_topic = path.join("..").join("wt-topic");
    assert!(path.exists(), "topic worktree still exists before removal");
    let listed = crate::git::local::worktrees(&repo).unwrap();
    let canonical_topic = std::fs::canonicalize(&path).unwrap();
    assert!(
        listed.iter().any(|worktree| {
            !worktree.is_main
                && std::fs::canonicalize(&worktree.path)
                    .map(|candidate| crate::platform::same_path(&candidate, &canonical_topic))
                    .unwrap_or(false)
        }),
        "topic worktree is registered: {listed:?}"
    );
    let removed = api_call_with_workers(
        &mut app,
        &events,
        "worktree.remove",
        serde_json::json!({"path":alternate_topic}),
    );
    assert_eq!(removed["result"]["type"], "ok", "{removed}");
    assert!(!path.exists());
    assert!(!app
        .workspaces
        .iter()
        .any(|workspace| workspace.id == topic_workspace));
    let remove_request: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            crate::module::paths::state_dir("example.worktree").join("remove-request.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(remove_request["version"], 1);
    assert_eq!(remove_request["operation"], "remove");
    assert_eq!(
        std::fs::canonicalize(remove_request["repository"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(&repo).unwrap(),
    );
    assert_eq!(
        std::path::Path::new(remove_request["path"].as_str().unwrap()),
        std::path::Path::new(&alternate_topic),
    );
    assert_eq!(remove_request["branch"], "topic");
    assert_eq!(remove_request["force"], false);

    let add_worktree = |branch: &str| {
        let target = base.join(format!("wt-{branch}"));
        let output = std::process::Command::new("git")
            .args(["worktree", "add", "-q", "-b", branch])
            .arg(&target)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(output.status.success());
        target
    };
    let stdout_removed = add_worktree("stdout-remove");
    let stdout_workspace = app.workspaces[0].id.clone();
    app.workspaces[0].cwd = stdout_removed.clone();
    let removed_with_stdout = api_call_with_workers(
        &mut app,
        &events,
        "worktree.remove",
        serde_json::json!({"path":stdout_removed}),
    );
    assert_eq!(removed_with_stdout["result"]["type"], "ok");
    assert!(!stdout_removed.exists());
    assert!(!app
        .workspaces
        .iter()
        .any(|workspace| workspace.id == stdout_workspace));
    crate::git::local::branch_delete_force(&repo, "stdout-remove").unwrap();
    app.active_ws = app
        .workspaces
        .iter()
        .position(|workspace| crate::platform::same_path(&workspace.cwd, &task_path))
        .unwrap();

    let failed_after_remove = add_worktree("post-remove-error");
    let post_remove_result = api_call_with_workers(
        &mut app,
        &events,
        "worktree.remove",
        serde_json::json!({"path":failed_after_remove}),
    );
    assert_eq!(post_remove_result["result"]["type"], "ok");
    assert!(!failed_after_remove.exists());
    crate::git::local::branch_delete_force(&repo, "post-remove-error").unwrap();

    for (branch, expected) in [
        ("stdout-no-remove", "must not write to stdout"),
        ("no-remove", "left the directory in place"),
    ] {
        let target = add_worktree(branch);
        let failed_remove = api_call_with_workers(
            &mut app,
            &events,
            "worktree.remove",
            serde_json::json!({"path":target}),
        );
        assert!(
            failed_remove["error"]["message"]
                .as_str()
                .unwrap()
                .contains(expected),
            "{failed_remove}"
        );
        assert!(target.exists());
        crate::git::local::worktree_remove_force(&repo, &target).unwrap();
        crate::git::local::branch_delete_force(&repo, branch).unwrap();
    }

    let revision_remove = add_worktree("revision-remove");
    let expected_revision = crate::ipc::api::current_sequence(&app.events);
    let (reply, revision_remove_response) = mpsc::channel();
    app.handle_event(AppEvent::Api(ApiRequest {
        id: "revision-remove".into(),
        method: "worktree.remove".into(),
        params: serde_json::json!({
            "path":revision_remove,
            "if_revision":expected_revision
        }),
        reply,
    }));
    assert!(revision_remove_response.try_recv().is_err());
    app.emit_event("test.remove-revision", serde_json::json!({}));
    let revision_removed = loop {
        if let Ok(response) = revision_remove_response.try_recv() {
            break serde_json::from_str::<serde_json::Value>(&response).unwrap();
        }
        app.handle_event(
            events
                .recv_timeout(std::time::Duration::from_secs(3))
                .expect("revisioned remove provider completion"),
        );
    };
    assert_eq!(
        revision_removed["result"]["type"], "ok",
        "{revision_removed}"
    );
    assert!(!revision_remove.exists());
    crate::git::local::branch_delete_force(&repo, "revision-remove").unwrap();

    let managed_parent = crate::persist::config_dir().join("worktrees").join("repo");
    std::fs::create_dir_all(&managed_parent).unwrap();
    let ui_target = managed_parent.join("ui-delete");
    let added = std::process::Command::new("git")
        .args(["worktree", "add", "-q", "-b", "ui-delete"])
        .arg(&ui_target)
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    assert!(app.create_workspace_at(ui_target.clone()));
    let ui_id = app.ws().id.clone();
    let ui_identity = app
        .ws()
        .worktree
        .as_ref()
        .unwrap()
        .directory_identity
        .unwrap();
    app.worktree_delete = Some(ui_id.clone());
    app.confirm_worktree_delete();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while app.worktree_deletes_inflight.contains_key(&ui_id) {
        app.handle_event(
            events
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("UI module removal completes"),
        );
    }
    assert!(!ui_target.exists());
    assert!(
        !managed_parent.exists(),
        "empty managed parent was cleaned up"
    );
    assert!(!app.workspaces.iter().any(|workspace| workspace.id == ui_id));
    let ui_request: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            crate::module::paths::state_dir("example.worktree").join("remove-request.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(ui_request["branch"], "ui-delete");
    assert_eq!(ui_request["force"], true);
    assert_eq!(ui_request["expected_identity"], json!(ui_identity));
    crate::git::local::branch_delete_force(&repo, "ui-delete").unwrap();

    app.modules
        .find_mut("example.worktree")
        .unwrap()
        .manifest
        .worktree_provider
        .as_mut()
        .unwrap()
        .identity_bound_remove = false;
    let legacy_ui = add_worktree("legacy-ui-remove");
    assert!(app.create_workspace_at(legacy_ui.clone()));
    let legacy_id = app.ws().id.clone();
    app.worktree_delete = Some(legacy_id.clone());
    app.confirm_worktree_delete();
    while app.worktree_deletes_inflight.contains_key(&legacy_id) {
        app.handle_event(
            events
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("built-in removal completes"),
        );
    }
    assert!(!legacy_ui.exists());
    let last_request: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            crate::module::paths::state_dir("example.worktree").join("remove-request.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(last_request["branch"], "ui-delete");
    crate::git::local::branch_delete_force(&repo, "legacy-ui-remove").unwrap();

    let fallback = add_worktree("fallback-remove");
    app.modules
        .find_mut("example.worktree")
        .unwrap()
        .manifest
        .worktree_provider
        .as_mut()
        .unwrap()
        .remove_command = None;
    let fallback_result = api_call(
        &mut app,
        "worktree.remove",
        serde_json::json!({"path":fallback}),
    );
    assert_eq!(fallback_result["result"]["type"], "ok");
    assert!(!fallback.exists());
    crate::git::local::branch_delete_force(&repo, "fallback-remove").unwrap();

    app.modules.find_mut("example.worktree").unwrap().enabled = false;
    let disabled = api_call(
        &mut app,
        "worktree.create",
        serde_json::json!({"branch":"disabled-topic"}),
    );
    assert!(
        disabled["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not enabled"),
        "{disabled}"
    );
    app.modules.find_mut("example.worktree").unwrap().enabled = true;

    let failed = api_call_with_workers(
        &mut app,
        &events,
        "worktree.create",
        serde_json::json!({"branch":"hook-error"}),
    );
    assert_eq!(
        failed["error"]["message"],
        "provider needs interactive approval"
    );

    for branch in ["post-create-error", "invalid-json"] {
        let failed = api_call_with_workers(
            &mut app,
            &events,
            "worktree.create",
            serde_json::json!({"branch":branch}),
        );
        let message = failed["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("ownership could not be proven"),
            "{failed}"
        );
        let orphan = base.join(format!("wt-{branch}"));
        assert!(orphan.exists());
        assert_eq!(
            std::fs::read_to_string(orphan.join("uncommitted.txt")).unwrap(),
            "uncommitted provider work\n"
        );
        assert!(crate::git::local::branch_exists(&repo, branch));
        crate::git::local::worktree_remove_force(&repo, &orphan).unwrap();
        crate::git::local::branch_delete_force(&repo, branch).unwrap();
    }

    let expected_revision = crate::ipc::api::current_sequence(&app.events);
    let (reply, revision_response) = mpsc::channel();
    app.handle_event(AppEvent::Api(ApiRequest {
        id: "revision".into(),
        method: "worktree.create".into(),
        params: serde_json::json!({
            "branch":"revision-topic",
            "if_revision":expected_revision
        }),
        reply,
    }));
    assert!(revision_response.try_recv().is_err());
    app.emit_event("test.revision", serde_json::json!({}));
    let conflict = loop {
        if let Ok(response) = revision_response.try_recv() {
            break serde_json::from_str::<serde_json::Value>(&response).unwrap();
        }
        app.handle_event(
            events
                .recv_timeout(std::time::Duration::from_secs(3))
                .expect("revisioned provider completion"),
        );
    };
    assert_eq!(conflict["error"]["code"], "revision_conflict");
    assert!(!base.join("wt-revision-topic").exists());
    assert!(!crate::git::local::branch_exists(&repo, "revision-topic"));

    app.config.worktree.provider = "missing.provider".into();
    let rejected = api_call(
        &mut app,
        "worktree.create",
        serde_json::json!({"branch":"another-topic"}),
    );
    assert!(rejected["error"]["message"]
        .as_str()
        .unwrap()
        .contains("not installed"));
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn open_worktree_list_scans_off_loop_on_the_bounded_executor() {
    let _env = crate::persist::test_env("worktree-open-event");
    let (base, repo, _wt) = repo_with_sibling_worktree("wtevent");

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_worktree_list(&repo);
    let list = app.worktree_open.as_ref().expect("modal opens at once");
    assert!(list.loading, "rows arrive later; the modal shows loading");
    assert!(list.entries.is_empty());

    // ⏎ while loading is a no-op: there's nothing to pick yet, and the
    // modal must not close under the user.
    app.handle_worktree_open_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.worktree_open.is_some());

    // The bounded worker's completion comes back through the app event
    // channel (other events may be interleaved; wait for ours) and fills
    // the rows on the single-writer loop.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let ev = rx
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .expect("worktree scan result arrives");
        let ours = matches!(&ev, AppEvent::IoCompleted(_));
        app.handle_event(ev);
        if ours {
            break;
        }
    }
    let list = app.worktree_open.as_ref().expect("modal stays open");
    assert!(!list.loading);
    assert_eq!(list.entries.len(), 2, "main + sibling worktree both list");
    assert!(list.entries[0].is_main);
    assert_eq!(list.entries[1].branch.as_deref(), Some("feature"));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn open_worktree_list_reports_a_full_filesystem_queue() {
    let _env = crate::persist::test_env("worktree-open-queue-full");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    // Completed-but-unapplied jobs retain their permits, so this reaches
    // the executor's real admission bound without timing assumptions.
    loop {
        if app
            .io_jobs
            .submit(app.app_tx.clone(), || Box::new(|_| false))
            .is_err()
        {
            break;
        }
    }

    app.open_worktree_list(std::path::Path::new("/not/read/when-full"));
    let list = app.worktree_open.as_ref().expect("modal remains visible");
    assert!(!list.loading, "rejected work must not load forever");
    assert_eq!(list.error.as_deref(), Some("filesystem work queue is full"));
    app.drain_io_jobs();
}

#[test]
fn stale_worktree_list_result_is_dropped() {
    let _env = crate::persist::test_env("worktree-open-stale");
    let (base, repo, _wt) = repo_with_sibling_worktree("wtstale");

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    // Closed before the scan landed: the result must not reopen the modal.
    let first = app.begin_worktree_list();
    app.handle_worktree_open_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.worktree_open.is_none());
    assert!(!app.apply_worktree_list(first, openable_worktrees(&repo, &[])));
    assert!(app.worktree_open.is_none(), "a closed modal stays closed");

    // Reopened before the first scan landed: the old result is ignored and
    // the modal keeps waiting for its own.
    let stale = app.begin_worktree_list();
    let second = app.begin_worktree_list();
    assert_ne!(first, second);
    assert_ne!(stale, second);
    assert!(!app.apply_worktree_list(stale, openable_worktrees(&repo, &[])));
    assert!(app.worktree_open.as_ref().unwrap().loading, "still waiting");
    assert!(app.apply_worktree_list(second, openable_worktrees(&repo, &[])));
    let list = app.worktree_open.as_ref().unwrap();
    assert!(!list.loading);
    assert_eq!(list.entries.len(), 2);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn worktree_list_shows_the_git_error_in_the_modal() {
    use ratatui::{backend::TestBackend, Terminal};
    let _env = crate::persist::test_env("worktree-open-error");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let generation = app.begin_worktree_list();
    app.apply_worktree_list(generation, Err("fatal: not a git repository".into()));
    let list = app
        .worktree_open
        .as_ref()
        .expect("modal stays open with the error");
    assert!(!list.loading);
    assert_eq!(list.error.as_deref(), Some("fatal: not a git repository"));

    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let screen: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        screen.contains("not a git repository"),
        "error renders in the modal"
    );

    // ⏎ on an empty (errored) list just closes it.
    app.handle_worktree_open_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.worktree_open.is_none());
}

#[test]
fn worktree_list_resolves_the_open_badge_on_the_worker() {
    // The badge is matched against the workspace roots snapshotted at
    // request time, on the worker — nothing in `apply_worktree_list`
    // stats a path. A symlinked spelling of the root still matches.
    let _env = crate::persist::test_env("worktree-open-badge");
    let (base, repo, wt) = repo_with_sibling_worktree("wtbadge");
    let feature = |entries: &[WorktreeOpenEntry]| {
        entries
            .iter()
            .find(|e| e.branch.as_deref() == Some("feature"))
            .map(|e| e.open)
            .expect("sibling worktree listed")
    };
    assert!(!feature(&openable_worktrees(&repo, &[]).unwrap()));
    assert!(feature(
        &openable_worktrees(&repo, std::slice::from_ref(&wt)).unwrap()
    ));
    #[cfg(unix)]
    {
        let link = base.join("wt-link");
        std::os::unix::fs::symlink(&wt, &link).unwrap();
        assert!(feature(&openable_worktrees(&repo, &[link]).unwrap()));
    }
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn worktree_list_renders_control_characters_in_paths_visibly() {
    use ratatui::{backend::TestBackend, Terminal};
    // `git worktree list -z` keeps a newline inside a path; the cell
    // writer would drop it, gluing the halves together. It renders as
    // its escape instead, so the row shows what the path really is.
    let _env = crate::persist::test_env("worktree-open-ctrl");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.worktree_open = Some(WorktreeOpenList {
        generation: 1,
        loading: false,
        error: None,
        entries: vec![WorktreeOpenEntry {
            path: PathBuf::from("/repo/odd\nname"),
            branch: Some("odd".into()),
            head: "bbbb2222".into(),
            is_main: false,
            open: false,
        }],
        cursor: 0,
    });
    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let screen: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        screen.contains("/repo/odd\\nname"),
        "newline shows as its escape"
    );
    assert!(
        !screen.contains("/repo/oddname"),
        "halves are not glued together"
    );
}

#[test]
fn worktree_list_renders_its_loading_row() {
    use ratatui::{backend::TestBackend, Terminal};
    let _env = crate::persist::test_env("worktree-open-loading");
    let (base, repo, _wt) = repo_with_sibling_worktree("wtloading");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_worktree_list(&repo);

    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let screen: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(screen.contains(app.catalog.menu_open_worktree));
    assert!(screen.contains(app.catalog.worktree_loading));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn open_worktree_lists_every_checkout_and_opens_one() {
    let _env = crate::persist::test_env("worktree-open-list");
    let (base, repo, wt) = repo_with_sibling_worktree("wtopen");

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    open_worktree_list_now(&mut app, &repo);
    let list = app.worktree_open.as_ref().expect("modal opens");
    assert_eq!(list.entries.len(), 2, "main + sibling worktree both list");
    assert!(list.entries[0].is_main);
    assert_eq!(list.entries[1].branch.as_deref(), Some("feature"));
    assert!(!list.entries[1].open);

    // ⏎ on the sibling worktree opens it as a workspace.
    let before = app.workspaces.len();
    app.worktree_open.as_mut().unwrap().cursor = 1;
    app.handle_worktree_open_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.worktree_open.is_none(), "modal closes");
    assert_eq!(app.workspaces.len(), before + 1);
    assert_eq!(
        std::fs::canonicalize(&app.workspaces.last().unwrap().cwd).unwrap(),
        std::fs::canonicalize(&wt).unwrap()
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn open_worktree_modal_click_opens_the_row_under_the_pointer() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("worktree-open-click");
    let (base, repo, wt) = repo_with_sibling_worktree("wtclick");

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    open_worktree_list_now(&mut app, &repo);

    // Render once so the modal records its clickable rects.
    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let row1 = app
        .active_frame
        .worktree_open_rects
        .iter()
        .find_map(|(hit, rect)| matches!(*hit, PickerHit::Row(1)).then_some(*rect))
        .expect("the sibling worktree row is clickable");

    // The keyboard cursor still sits on row 0, so a click that opened the
    // *highlighted* row instead of the clicked one would fail here.
    let before = app.workspaces.len();
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: row1.x + 2,
        row: row1.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.worktree_open.is_none(), "modal closes");
    assert_eq!(app.workspaces.len(), before + 1);
    assert_eq!(
        std::fs::canonicalize(&app.workspaces.last().unwrap().cwd).unwrap(),
        std::fs::canonicalize(&wt).unwrap()
    );

    // The dimmed backdrop cancels, like the folder picker's.
    open_worktree_list_now(&mut app, &repo);
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let after = app.workspaces.len();
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.worktree_open.is_none(), "backdrop click cancels");
    assert_eq!(app.workspaces.len(), after, "cancelling opens nothing");

    let _ = std::fs::remove_dir_all(&base);
}

/// The new-worktree prompt cancels on a backdrop click like the
/// open-worktree list does, so the two worktree modals share one gesture. A
/// click on the modal body (off the footer buttons) is inert: it must not
/// close the prompt or lose what was typed.
#[test]
fn new_worktree_prompt_backdrop_click_cancels_but_body_click_is_inert() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("worktree-prompt-click");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.worktree_prompt = Some("feature".into());
    app.worktree_repo = Some(std::path::PathBuf::from("/definitely/not/a/repo"));

    // Render once so the prompt records its modal rect.
    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let modal = app
        .active_frame
        .worktree_prompt_rect
        .expect("prompt records its modal rect");
    let click = |column, row| {
        AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };

    // The title row of the modal body: neither a footer button nor backdrop.
    app.handle_event(click(modal.x + 2, modal.y + 1));
    assert_eq!(
        app.worktree_prompt.as_deref(),
        Some("feature"),
        "a click on the modal body keeps the prompt and its text"
    );

    // The dimmed backdrop cancels, like the open-worktree list's.
    assert!(
        modal.x > 0 && modal.y > 0,
        "the modal is centered, so (0,0) is backdrop"
    );
    app.handle_event(click(0, 0));
    assert!(app.worktree_prompt.is_none(), "backdrop click cancels");
    assert!(
        app.worktree_repo.is_none(),
        "cancel clears the pending repo"
    );
    assert!(app.worktree_error.is_none());
}

#[test]
fn open_worktree_modal_hovering_a_row_repaints_it() {
    use ratatui::crossterm::event::{MouseEvent, MouseEventKind};
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("worktree-open-hover");
    let (base, repo, _wt) = repo_with_sibling_worktree("wthover");

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    open_worktree_list_now(&mut app, &repo);

    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let row_rect = |app: &App, i: usize| {
        app.active_frame
            .worktree_open_rects
            .iter()
            .find_map(|(hit, rect)| matches!(*hit, PickerHit::Row(n) if n == i).then_some(*rect))
            .expect("row is recorded")
    };
    let (row0, row1) = (row_rect(&app, 0), row_rect(&app, 1));

    // Moving onto a row is a changed frame: without it the highlight would
    // never repaint, which is what "hover does nothing" looked like.
    let moved = |column, row| {
        AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };
    assert!(
        app.handle_event(moved(row1.x + 2, row1.y)),
        "moving onto a row redraws"
    );
    assert!(
        !app.handle_event(moved(row1.x + 5, row1.y)),
        "moving within one row does not"
    );
    assert!(
        app.handle_event(moved(row0.x + 2, row0.y)),
        "crossing to another row redraws"
    );

    // And the hovered row is actually painted: the pointer sits on row 0,
    // the keyboard cursor too, so hovering row 1 must light a *second* row.
    app.handle_event(moved(row1.x + 2, row1.y));
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let buf = term.backend().buffer().clone();
    let bg_of = |rect: Rect| buf[(rect.x + 2, rect.y)].bg;
    assert_ne!(
        bg_of(row1),
        bg_of(row0),
        "the hovered row is filled differently from the cursor row"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn open_worktree_enter_focuses_an_already_open_checkout() {
    let _env = crate::persist::test_env("worktree-open-focus");
    let (base, repo, wt) = repo_with_sibling_worktree("wtfocus");

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    // The worktree is already open as workspace 0; the repo is workspace 1
    // (and focused, so the ⏎ below must actually switch focus).
    app.workspaces[0].cwd = wt.clone();
    assert!(app.create_workspace_at(repo.clone()));
    assert_eq!(app.active_ws, 1);

    open_worktree_list_now(&mut app, &repo);
    let list = app.worktree_open.as_ref().expect("modal opens");
    let idx = list
        .entries
        .iter()
        .position(|e| e.branch.as_deref() == Some("feature"))
        .unwrap();
    assert!(list.entries[idx].open, "already-open checkout is badged");

    let before = app.workspaces.len();
    app.worktree_open.as_mut().unwrap().cursor = idx;
    app.handle_worktree_open_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.workspaces.len(), before, "no duplicate workspace");
    assert_eq!(app.active_ws, 0, "the existing workspace is focused");

    // Esc just closes the modal.
    open_worktree_list_now(&mut app, &repo);
    app.handle_worktree_open_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.worktree_open.is_none());

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn open_worktree_modal_renders_branches_and_badges() {
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("worktree-open-render");
    let (base, repo, wt) = repo_with_sibling_worktree("wtrender");

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.workspaces[0].cwd = wt; // the sibling worktree is already open
    open_worktree_list_now(&mut app, &repo);

    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let screen: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(screen.contains("Open Worktree"), "modal title renders");
    assert!(screen.contains("feature"), "the sibling worktree row lists");
    assert!(screen.contains("● open"), "already-open badge renders");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn open_worktree_modal_truncates_wide_glyph_paths_by_columns() {
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("worktree-open-cjk");
    let (base, repo, _wt) = repo_with_sibling_worktree("wtcjk");
    // A worktree whose path is mostly double-width glyphs: 40 CJK chars are
    // 80 columns, far past the row's path budget, so the path must be
    // truncated by *columns* — char-count truncation overflows the row and
    // clips the trailing "open" badge.
    let cjk = base.join(format!("树{}", "宽".repeat(40)));
    let out = std::process::Command::new("git")
        .args(["worktree", "add", "-q", "-b", "wide", cjk.to_str().unwrap()])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git worktree add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.workspaces[0].cwd = cjk; // the wide-path worktree is already open
    open_worktree_list_now(&mut app, &repo);

    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let screen: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(screen.contains("wide"), "the wide-path worktree row lists");
    assert!(
        screen.contains("● open"),
        "badge survives a wide-glyph path (column-aware truncation)"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn open_worktree_modal_keeps_path_and_badge_under_a_long_branch_name() {
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("worktree-open-long-branch");
    let (base, repo, _wt) = repo_with_sibling_worktree("wtlong");
    // A 70-column branch name is wider than the whole row budget. The label
    // must be truncated to share the row with the path's tail and the
    // "open" badge — an untruncated label pushes both off the row.
    let branch = format!("topic/{}", "x".repeat(64));
    let long = base.join("wt-long");
    let out = std::process::Command::new("git")
        .args([
            "worktree",
            "add",
            "-q",
            "-b",
            &branch,
            long.to_str().unwrap(),
        ])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git worktree add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.workspaces[0].cwd = long; // the long-branch worktree is already open
    open_worktree_list_now(&mut app, &repo);

    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let screen: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        screen.contains("topic/xxx"),
        "the branch label still leads the row"
    );
    assert!(
        screen.contains("wt-long"),
        "the path's tail survives a long branch name"
    );
    assert!(
        screen.contains("● open"),
        "the badge survives a long branch name"
    );

    let _ = std::fs::remove_dir_all(&base);
}
