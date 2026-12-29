use super::*;
use std::sync::mpsc;

use crate::persist::TEST_ENV_LOCK as ENV_GUARD;

fn host_report(bg: [u8; 3]) -> crate::terminal::theme_probe::TerminalColors {
    crate::terminal::theme_probe::TerminalColors {
        fg: [0xee, 0xee, 0xee],
        bg,
        palette: [[0; 3]; 16],
        palette_mask: 1,
    }
}

#[test]
fn clearing_host_colors_drops_the_probed_pane_background() {
    let _env = crate::persist::test_env("theme-clear-probe");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.downsample = false;
    app.apply_theme("terminal");
    let dark = host_report([0x11, 0x22, 0x33]);
    assert!(app.apply_terminal_colors(&dark));
    assert!(app.probed_appearance.is_some());
    app.clear_host_terminal_colors();
    assert!(app.host_terminal_colors.is_none());
    assert!(
        app.probed_appearance.is_none(),
        "clearing host colors must drop the probed background too"
    );
    assert_ne!(app.pane_appearance.background, dark.bg);
    assert_eq!(
        app.pane_appearance.background,
        crate::terminal::appearance::DEFAULT_BG
    );
    assert!(app.pane_appearance.host.is_none());
    assert_eq!(app.config.theme, "terminal");
}

#[test]
fn clearing_host_colors_restores_a_registered_manual_theme() {
    let _env = crate::persist::test_env("theme-clear-registered");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.downsample = false;
    app.apply_theme("noir");
    let dark = host_report([0x11, 0x22, 0x33]);
    assert!(app.apply_terminal_colors(&dark));
    app.clear_host_terminal_colors();
    let noir = app.theme_registry.theme("noir").unwrap();
    assert_eq!(app.config.theme, "noir");
    assert_eq!(app.theme, noir);
    assert!(app.probed_appearance.is_none());
    assert_ne!(app.pane_appearance.background, dark.bg);
    assert!(app.pane_appearance.host.is_none());
}

#[test]
fn clearing_host_colors_uses_the_default_when_the_saved_theme_is_gone() {
    let _env = crate::persist::test_env("theme-clear-missing");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.downsample = false;
    app.apply_theme("noir");
    let dark = host_report([0x11, 0x22, 0x33]);
    assert!(app.apply_terminal_colors(&dark));
    app.config.theme = "missing-theme".into();
    app.clear_host_terminal_colors();
    let fallback = app.theme_registry.theme_or_default("missing-theme");
    assert_eq!(app.config.theme, "missing-theme");
    assert_eq!(app.theme, fallback);
    assert!(app.probed_appearance.is_none());
    assert_eq!(
        app.pane_appearance,
        child_appearance(&app.theme_registry, "missing-theme", &fallback, None)
    );
    assert_ne!(app.pane_appearance.background, dark.bg);
}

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

#[cfg(unix)]
fn api_call_with_workers(
    app: &mut App,
    events: &mpsc::Receiver<AppEvent>,
    method: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    let (reply, response) = mpsc::channel();
    app.handle_event(AppEvent::Api(ApiRequest {
        id: "test".into(),
        method: method.into(),
        params,
        reply,
    }));
    loop {
        if let Ok(response) = response.try_recv() {
            return serde_json::from_str(&response).unwrap();
        }
        let event = events
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("API worker completion");
        app.handle_event(event);
    }
}

/// Exercise guards for a restore/spawn failure that leaves no layout. Normal
/// user close paths immediately create a neutral home terminal instead.
fn force_empty_session(app: &mut App) {
    let panes: Vec<PaneId> = app
        .workspaces
        .iter()
        .flat_map(|workspace| workspace.tabs.iter())
        .flat_map(|tab| tab.layout.leaves())
        .collect();
    for pane in panes {
        app.drop_leaf_runtime(pane);
    }
    app.workspaces.clear();
    app.active_ws = 0;
}

fn api_call(app: &mut App, method: &str, params: serde_json::Value) -> serde_json::Value {
    let (reply, _rx) = mpsc::channel();
    serde_json::from_str(&app.handle_api(&ApiRequest {
        id: "test".into(),
        method: method.into(),
        params,
        reply,
    }))
    .unwrap()
}

/// The new-pane cwd resolver hands back the chain of directories that still
/// exist, in preference order, and never a directory it has already found
/// missing. Regression for `spawn_cwd`'s old `unwrap_or(root)`, which
/// returned the workspace root even after it failed the existence check.
#[test]
fn spawn_cwds_skips_missing_dirs_and_anchors_on_home() {
    let _env = crate::persist::test_env("spawn-cwds");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    let home = crate::platform::home_dir().expect("the test host has a home directory");
    let missing = std::env::temp_dir().join(format!("luvus-missing-{}", std::process::id()));

    // Both the workspace root and the focused pane's live cwd point at a
    // directory that no longer exists.
    app.workspaces[app.active_ws].cwd = missing.clone();
    let focus = app.layout().focus;
    app.panes
        .get_mut(&focus)
        .expect("the first pane exists")
        .cwd = missing.clone();

    let chain = app.spawn_cwds();
    assert!(
        !chain.contains(&missing),
        "a deleted directory is never handed back: {chain:?}"
    );
    assert!(
        chain.iter().all(|dir| dir.is_dir()),
        "every candidate in the chain still exists: {chain:?}"
    );
    assert_eq!(
        chain.last(),
        Some(&home),
        "the chain anchors on $HOME when nothing nearer survives: {chain:?}"
    );

    // With the opt-out set, an existing workspace root leads the chain and
    // the focused pane's cwd is not consulted.
    let root = std::env::temp_dir();
    app.config.layout.new_pane_to_workspace_root = true;
    app.workspaces[app.active_ws].cwd = root.clone();
    let chain = app.spawn_cwds();
    assert_eq!(
        chain.first(),
        Some(&root),
        "root-first when the opt-out is on: {chain:?}"
    );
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

fn key(c: char, m: KeyModifiers) -> AppEvent {
    AppEvent::Key(KeyEvent::new(KeyCode::Char(c), m))
}

#[test]
fn prefix_chord_variants() {
    let _env = crate::persist::test_env("prefix-chord-variants");
    // Ctrl+Space arrives in different forms across terminals/OSes; each must
    // enter prefix mode and the next key (here `v`) must then split.
    let chords = [
        KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL), // modern Unix
        KeyEvent::new(KeyCode::Char('@'), KeyModifiers::CONTROL), // Ctrl+@ == NUL
        KeyEvent::new(KeyCode::Null, KeyModifiers::NONE),         // bare NUL byte
    ];
    for chord in chords {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.handle_event(AppEvent::Key(chord));
        assert_eq!(
            app.mode,
            Mode::Prefix,
            "chord {:?} should arm the prefix",
            chord.code
        );
        app.handle_event(key('v', KeyModifiers::NONE));
        assert_eq!(
            app.layout().len(),
            2,
            "prefix+v should split after {:?}",
            chord.code
        );
    }
}

#[test]
fn plain_keystroke_does_not_mark_the_ui_dirty() {
    // Typing into a pane must NOT trigger a luvus redraw — the character goes to
    // the shell, whose echo arrives as a separate PtyData event that repaints.
    // Rendering on the keystroke too would double the frame rate while typing.
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    assert!(
        !app.handle_event(key('x', KeyModifiers::NONE)),
        "a plain keystroke forwarded to the pane must not be dirty"
    );
    // The pane's echo of that character is what actually changes the screen.
    let id = app.layout().focus;
    assert!(
        app.handle_event(AppEvent::PtyData(id)),
        "pane output must mark the frame dirty"
    );
    // The prefix chord DOES change the UI (status bar shows PREFIX).
    assert!(
        app.handle_event(key(' ', KeyModifiers::CONTROL)),
        "entering prefix mode must repaint"
    );
}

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
    assert!(engine.lock().unwrap().program_status_state().is_none());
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
    assert!(engine.lock().unwrap().program_status_state().is_some());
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

#[test]
fn pane_osc52_store_queues_pending_clipboard() {
    let _env = crate::persist::test_env("pane-osc52-clipboard");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    if let Ok(mut engine) = app.panes.get(&id).unwrap().engine.lock() {
        engine.advance(b"\x1b]52;c;aGVsbG8tb3NjNTI=\x07");
    }
    assert!(app.handle_event(AppEvent::PtyData(id)));
    assert_eq!(app.pending_clipboard.as_deref(), Some("hello-osc52"));
}

#[test]
fn paste_fills_an_open_text_input_modal_not_the_pane() {
    // Regression: pasting (e.g. an nsec) into a Settings string field leaked
    // to the focused pane instead of the field. A paste while a text-input
    // modal is open must fill that modal.
    let _env = crate::persist::test_env("paste-modal");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.module_setting_edit = Some(crate::app::ModuleSettingEdit {
        module_id: "example.buzz".into(),
        key: "nsec".into(),
        title: "Private key".into(),
        buffer: String::new(),
        secret: true,
    });
    // A paste carrying a newline (multi-line clipboard) — the field is
    // single-line, so control chars are dropped.
    app.handle_event(AppEvent::Paste("nsec1abcdef\n".into()));
    assert_eq!(
        app.module_setting_edit.as_ref().map(|e| e.buffer.as_str()),
        Some("nsec1abcdef"),
        "the paste filled the setting field, newline stripped"
    );
}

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

#[test]
fn splits_both_directions() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let area = Rect::new(0, 0, 80, 24);

    // `v` → side-by-side (vertical divider): same y, different x.
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('v', KeyModifiers::NONE));
    let r = app.layout().panes(area);
    assert_eq!(r.len(), 2);
    assert_eq!(r[0].rect.y, r[1].rect.y);
    assert_ne!(r[0].rect.x, r[1].rect.x);

    // `s` → stacked (horizontal divider): a pair sharing x but different y.
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('s', KeyModifiers::NONE));
    let r = app.layout().panes(area);
    assert_eq!(r.len(), 3);
    let stacked = r.iter().any(|a| {
        r.iter()
            .any(|b| a.rect.x == b.rect.x && a.rect.y != b.rect.y)
    });
    assert!(stacked, "horizontal-divider split not produced by `s`");
}

#[test]
fn border_only_when_split() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    // Isolate `$LUVUS_HOME` so this renders the *default* layout. Without it
    // the test read the developer's real `~/.luvus` config, so a user who had
    // (say) a right sidebar mounted saw its chrome counted as pane borders —
    // failing alone but passing in a full run, purely because some earlier
    // test's `test_env` had already redirected the global env var.
    let _env = crate::persist::test_env("border-split");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    // Borders use ratatui's native box-drawing glyphs, so count cells
    // carrying one of them in the pane area (right of the sidebar).
    let border_cells = |app: &mut App| -> usize {
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|f| crate::ui::render(f, app)).unwrap();
        let buf = term.backend().buffer().clone();
        let px = app.last_pane_area.x;
        buf.content()
            .iter()
            .enumerate()
            .filter(|(i, c)| {
                let x = (*i as u16) % 100;
                x >= px && matches!(c.symbol(), "│" | "─" | "┌" | "┐" | "└" | "┘")
            })
            .count()
    };
    // A lone pane: no border.
    assert_eq!(
        border_cells(&mut app),
        0,
        "single pane should have no border"
    );
    // After a split: the panes are framed.
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('v', KeyModifiers::NONE));
    assert!(border_cells(&mut app) > 0, "split panes should be bordered");
}

#[test]
fn click_focuses_pane() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('v', KeyModifiers::NONE)); // split → 2 panes
    let leaves = app.layout().leaves();
    let (a, b) = (leaves[0], leaves[1]);
    assert_eq!(app.layout().focus, b); // new pane focused after split

    // Simulate the render having recorded pane hitboxes.
    app.pane_rects = vec![(a, Rect::new(0, 0, 10, 10)), (b, Rect::new(10, 0, 10, 10))];
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 3,
        row: 3,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(app.layout().focus, a); // click in pane a focuses it
}

#[test]
fn text_modal_swallowing_a_click_does_not_close_bar_overflow() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let _env = crate::persist::test_env("modal-before-bar");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.worktree_prompt = Some(String::new());
    app.bar.overflow = Some(crate::bar::OverflowPopup {
        region: crate::bar::BarRegion::BottomRight,
        keys: vec![crate::bar::CORE_RUNTIME.to_string()],
        rect: Rect::new(60, 20, 10, 3),
    });
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    }));

    assert!(app.worktree_prompt.is_some());
    assert!(
        app.bar.overflow.is_some(),
        "the modal owns the click before hidden bar hit targets"
    );
}

#[test]
fn close_tab_removes_it_and_its_panes() {
    let _env = crate::persist::test_env("close-tab");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('c', KeyModifiers::NONE)); // new tab (+ its pane)
    assert_eq!(app.ws().tabs.len(), 2);
    let before = app.panes.len();

    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('X', KeyModifiers::NONE)); // close the tab's only pane → tab drops
    assert_eq!(app.ws().tabs.len(), 1);
    assert!(app.panes.len() < before);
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

/// Build a repo with one commit and a **sibling-path** worktree — the layout
/// the old "Open Worktree" folder picker (which only browsed
/// `~/.luvus/worktrees/`) never showed. Returns `(base, repo, worktree)`.
pub(super) fn repo_with_sibling_worktree(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let base = std::env::temp_dir().join(format!("luvus-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q", "-b", "main"]);
    git(&[
        "-c",
        "user.email=t@t",
        "-c",
        "user.name=t",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "x",
    ]);
    let wt = base.join("wt-feature");
    git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "feature",
        wt.to_str().unwrap(),
    ]);
    (base, repo, wt)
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

/// Open the worktree list and apply its scan inline — the bounded worker's
/// job, done synchronously so a test can assert on the rows at once without
/// scheduling duplicate filesystem work.
fn open_worktree_list_now(app: &mut App, repo: &std::path::Path) {
    let generation = app.begin_worktree_list();
    let cwds: Vec<PathBuf> = app.workspaces.iter().map(|w| w.cwd.clone()).collect();
    app.apply_worktree_list(generation, openable_worktrees(repo, &cwds));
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
        app.worktree_open_rects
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

#[test]
fn selection_uses_linear_reading_order_between_lines() {
    // Content rect at (x=2, y=1), 10 wide × 5 tall.
    let content = Rect::new(2, 1, 10, 5);
    let sel = Selection {
        pane: PaneId(1),
        content,
        anchor: (4, 1),
        cursor: (6, 3),
        retained: None,
        scrolled: false,
        dragging: false,
    };
    // First row: from the anchor column to the right edge.
    assert!(sel.contains(4, 1));
    // Last column (right() == 12), but not before the anchor.
    assert!(sel.contains(11, 1));
    assert!(!sel.contains(3, 1));
    // Middle row: selection resumes at the pane's left edge.
    assert!(sel.contains(2, 2) && sel.contains(11, 2));
    // Last row: up to the cursor column.
    assert!(sel.contains(6, 3));
    assert!(!sel.contains(7, 3));
    // Outside the row range / pane.
    assert!(!sel.contains(5, 0) && !sel.contains(5, 4) && !sel.contains(99, 2));
    // Dragging up-left selects the same range (anchor/cursor order-independent).
    let rev = Selection {
        anchor: (6, 3),
        cursor: (4, 1),
        ..sel
    };
    assert!(rev.contains(11, 1) && rev.contains(2, 2) && rev.contains(6, 3) && !rev.contains(7, 3));

    let retained = RetainedSelection {
        anchor: (10, 2),
        cursor: (12, 4),
    };
    assert!(retained.contains(10, 2, 10));
    assert!(retained.contains(11, 0, 10));
    assert!(retained.contains(12, 4, 10));
    assert!(!retained.contains(12, 5, 10));
}

#[test]
fn toast_shows_then_expires() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.toast.is_none());
    app.show_toast("Copied");
    assert!(app.toast.is_some());
    // Not expired yet → no change.
    assert!(!app.tick_toast(Instant::now()));
    assert!(app.toast.is_some());
    // Past the expiry → cleared, returns true so the loop redraws once.
    assert!(app.tick_toast(Instant::now() + Duration::from_secs(5)));
    assert!(app.toast.is_none());
}

/// The reported bug (docs/43 §3.3): open projectA then projectB, close
/// projectA, then close projectB — and **projectA came back** while the app
/// refused to close. `all_workspaces_closed` reset to a fresh node at
/// `std::env::current_dir()`, which in the server is the folder it was
/// launched from, i.e. projectA.
///
/// The server and attached client now remain usable with a neutral terminal
/// at `$HOME`, while the replacement snapshot is persisted immediately.
#[test]
fn closing_the_last_workspace_opens_a_home_terminal_without_resurrecting_one() {
    let _env = crate::persist::test_env("server-outlives");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.server_mode = true;

    // A second node, so this mirrors the report (close one, then the other)
    // rather than the single-node case.
    let dir = std::env::temp_dir().join("luvus-lastnode-4b1c9f");
    std::fs::create_dir_all(&dir).expect("temp dir");
    assert!(app.create_workspace_at(dir.clone()));
    assert_eq!(app.workspaces.len(), 2);

    // Close them both, ending with the last one.
    app.close_workspace(0);
    assert_eq!(app.workspaces.len(), 1, "the other node stays open");
    app.close_workspace(0);

    let home = crate::platform::home_dir().expect("the test host has a home directory");
    assert_eq!(app.workspaces.len(), 1, "a neutral workspace remains");
    assert!(
        crate::platform::same_path(&app.workspaces[0].cwd, &home),
        "the replacement is rooted at home, not a project or server launch folder"
    );
    assert_eq!(app.layout().len(), 1, "the user gets one real terminal");
    assert!(
        app.panes.contains_key(&app.layout().focus),
        "the replacement layout owns a live pane"
    );
    assert!(
        !app.should_quit,
        "the attached client remains connected; `server stop` ends the server"
    );
    assert!(
        app.persist_session_now,
        "the replacement snapshot is persisted without waiting for the debounce"
    );

    // The server keeps ticking while clients remain attached to the home terminal.
    for _ in 0..3 {
        app.detect_tick(Instant::now());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// With no node open, the UHP must answer with an error rather than
/// indexing an empty `workspaces` and taking the server down. `handle_api`
/// already guards this centrally; the session can now *stay* empty rather
/// than being a brief pre-quit window, so this pins that guard in place.
#[test]
fn node_scoped_api_reports_no_session_instead_of_panicking() {
    let _env = crate::persist::test_env("api-no-node");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.server_mode = true;
    force_empty_session(&mut app);
    assert!(app.workspaces.is_empty());

    let call = |app: &mut App, method: &str, params: serde_json::Value| {
        let (reply, _r) = std::sync::mpsc::channel();
        let resp = app.handle_api(&crate::ipc::api::ApiRequest {
            id: "1".into(),
            method: method.into(),
            params,
            reply,
        });
        serde_json::from_str::<serde_json::Value>(&resp).unwrap()
    };

    for method in [
        "workspace.rename",
        "workspace.pin",
        "tab.list",
        "tab.move",
        "tab.swap",
        "tab.close",
        "tab.rename",
        "pane.move",
    ] {
        let res = call(&mut app, method, serde_json::json!({}));
        assert_eq!(
            res.pointer("/error/code").and_then(|v| v.as_str()),
            Some("no_session"),
            "{method} must report the empty session, not panic: {res}"
        );
    }

    // ...but the methods that *open* a node have to get through, or an empty
    // server is a brick only `server stop` can clear. This is the recovery
    // path a client takes when it attaches after a session ended, and the
    // blanket guard used to swallow it.
    let res = call(&mut app, "workspace.list", serde_json::json!({}));
    assert!(
        res.get("error").is_none(),
        "listing nodes with none open is not an error: {res}"
    );

    let res = call(&mut app, "tab.new", serde_json::json!({}));
    assert!(
        res.get("error").is_none(),
        "a tab command from an empty session creates a neutral workspace: {res}"
    );
    assert_eq!(app.workspaces.len(), 1);
    assert_eq!(app.ws().tabs.len(), 1);
    force_empty_session(&mut app);

    let res = call(&mut app, "pane.split", serde_json::json!({}));
    assert!(
        res.get("error").is_none(),
        "a split command from an empty session creates its anchor first: {res}"
    );
    assert_eq!(app.layout().len(), 2);
    force_empty_session(&mut app);

    let dir = std::env::temp_dir().join("luvus-recover-4b1c9f");
    std::fs::create_dir_all(&dir).expect("temp dir");
    let res = call(
        &mut app,
        "workspace.open",
        serde_json::json!({ "path": dir.display().to_string() }),
    );
    assert!(
        res.get("error").is_none(),
        "an empty server must still be able to open a folder: {res}"
    );
    assert_eq!(app.workspaces.len(), 1, "the session is back");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A restore or replacement-shell failure may leave no workspace. Rendering
/// stays safe and does not substitute a landing screen for the terminal.
#[test]
fn an_empty_session_still_renders() {
    let _env = crate::persist::test_env("render-no-node");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.server_mode = true;
    force_empty_session(&mut app);
    assert!(app.workspaces.is_empty());
    app.pane_rects.push((PaneId(999), Rect::new(1, 1, 2, 2)));

    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        !text.contains("No workspace open") && !text.contains("Open Workspace"),
        "an empty session does not replace Luvus with a landing card"
    );
    assert!(app.pane_rects.is_empty(), "stale terminal hits are cleared");
    assert!(app.new_ws_rect.is_none(), "no synthetic action is rendered");
}

#[test]
fn closing_last_pane_opens_a_home_terminal_and_accepts_new_tab() {
    let _env = crate::persist::test_env("close-last-pane");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    app.handle_event(AppEvent::PtyExit(id)); // the only pane's shell exits
    assert!(
        !app.should_quit,
        "closing the last pane keeps the client open"
    );
    assert_eq!(app.workspaces.len(), 1);
    assert_ne!(app.layout().focus, id, "the dead pane is replaced");
    assert!(app.panes.contains_key(&app.layout().focus));
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('c', KeyModifiers::NONE));
    assert_eq!(
        app.ws().tabs.len(),
        2,
        "new tab works immediately in the neutral workspace"
    );
    // A stale exit from the old PTY remains harmless after re-entry.
    app.handle_event(AppEvent::PtyExit(id));
}

#[test]
fn closing_an_auto_opened_workspace_keeps_restored_focus_renderable() {
    let _env = crate::persist::test_env("close-auto-opened-workspace");
    let root = std::env::temp_dir().join(format!(
        "luvus-close-auto-opened-workspace-{}",
        std::process::id()
    ));
    let retained = root.join("retained");
    let automatic = root.join("automatic");
    std::fs::create_dir_all(&retained).unwrap();
    std::fs::create_dir_all(&automatic).unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(retained.clone()));
    let selected_id = app.ws().id.clone();
    let snapshot = crate::persist::snapshot(&app);
    drop(app);

    let (tx2, _rx2) = std::sync::mpsc::channel();
    let mut app = App::from_snapshot(snapshot, tx2).expect("workspaces restore");
    assert_eq!(app.ws().id, selected_id);

    let open = |app: &mut App, focus: bool| {
        let (reply, _rx) = mpsc::channel();
        let response = app.handle_api(&ApiRequest {
            id: "1".into(),
            method: "workspace.open".into(),
            params: json!({
                "path": automatic.display().to_string(),
                "focus": focus,
            }),
            reply,
        });
        let response: Value = serde_json::from_str(&response).unwrap();
        assert!(response.get("error").is_none(), "open failed: {response}");
    };

    open(&mut app, false);
    assert_eq!(
        app.ws().id,
        selected_id,
        "automatic creation preserves the restored selection"
    );
    let automatic_pane = app
        .workspaces
        .iter()
        .find(|workspace| crate::platform::same_path(&workspace.cwd, &automatic))
        .map(|workspace| workspace.tabs[workspace.active_tab].layout.focus)
        .expect("automatic workspace exists");

    // A background shell can exit before the next detection tick. Closing it
    // must leave the restored selection valid for the immediate render.
    app.handle_event(AppEvent::PtyExit(automatic_pane));
    assert_eq!(app.ws().id, selected_id);
    assert!(app.panes.contains_key(&app.layout().focus));

    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();

    // The explicitly focused form follows the same close path and must also
    // fall back to a surviving workspace without waiting for repair.
    open(&mut app, true);
    let focused = app.layout().focus;
    app.handle_event(AppEvent::PtyExit(focused));
    assert!(app.active_ws < app.workspaces.len());
    assert!(app.ws().active_tab < app.ws().tabs.len());
    assert!(app.panes.contains_key(&app.layout().focus));
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();

    drop(app);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn workspace_terminal_cwd_follows_the_focused_pane() {
    let _env = crate::persist::test_env("workspace-focused-pane-cwd");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let root = app.layout().focus;
    app.split(Axis::Col);
    let second = app.layout().focus;
    let root_cwd = app.ws().cwd.join("root-pane");
    let second_cwd = app.ws().cwd.join("focused-pane");
    app.rename_workspace(0, "My project").unwrap();
    app.panes.get_mut(&root).unwrap().cwd = root_cwd.clone();
    app.panes.get_mut(&second).unwrap().cwd = second_cwd;

    app.layout_mut().focus = second;
    assert_eq!(
        app.workspace_terminal_cwd(0),
        app.panes.get(&second).map(|pane| pane.cwd.as_path()),
        "the sidebar follows the terminal the user can type in"
    );
    assert_eq!(
        app.workspaces[0].name, "My project",
        "live pane paths never overwrite a custom workspace label"
    );

    app.layout_mut().focus = root;
    assert_eq!(
        app.workspace_terminal_cwd(0),
        Some(root_cwd.as_path()),
        "moving focus changes the displayed terminal path"
    );
}

#[test]
fn agents_list_is_global() {
    let _env = crate::persist::test_env("agents-global");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('c', KeyModifiers::NONE)); // 2nd tab + its pane
    let ids: Vec<PaneId> = app.panes.keys().copied().collect();
    app.status.get_mut(&ids[0]).unwrap().agent = "claude".into();
    app.status.get_mut(&ids[1]).unwrap().agent = "codex".into();

    let mut term = Terminal::new(TestBackend::new(110, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    // Both agents show even though only one tab is active.
    assert!(text.contains("claude"), "claude agent missing");
    assert!(
        text.contains("codex"),
        "second-tab agent missing from global list"
    );
}

#[test]
fn tabbar_scrolls_when_full() {
    let _env = crate::persist::test_env("tabbar-full");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    // This test covers the desktop tab strip. Automatic mobile presentation
    // intentionally replaces it at this width.
    app.config.layout.mobile_width = 0;
    // Add enough tabs to overflow a narrow tab bar.
    for _ in 0..4 {
        app.handle_event(key(' ', KeyModifiers::CONTROL));
        app.handle_event(key('c', KeyModifiers::NONE));
    }
    let mut term = Terminal::new(TestBackend::new(50, 16)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    // Overflowing tabs render scroll arrows, and the active tab stays visible.
    assert!(
        text.contains('‹') || text.contains('›'),
        "scroll arrows missing when tabs overflow"
    );
    assert!(
        text.contains('5'),
        "active tab (5) not visible after scroll"
    );
}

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

#[test]
fn ws_menu_pins_and_unpins_and_floats_to_top() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    // A fresh node is unpinned, so the menu offers "Pin".
    assert!(app.ws_menu_items(0).contains(&WsMenuItem::Pin));
    assert!(!app.ws_menu_items(0).contains(&WsMenuItem::Unpin));

    // Pin it via the right-click action.
    app.open_ws_menu(0, 0, 0);
    app.ws_menu_action(WsMenuItem::Pin);
    assert!(app.workspaces[0].pinned, "pinned after Pin");
    // Now the menu offers "Unpin" instead.
    assert!(app.ws_menu_items(0).contains(&WsMenuItem::Unpin));
    // A pinned node sorts to the front of the display order.
    assert_eq!(
        app.workspace_display_order().first().map(|&(i, _)| i),
        Some(0)
    );

    // Unpin restores it.
    app.open_ws_menu(0, 0, 0);
    app.ws_menu_action(WsMenuItem::Unpin);
    assert!(!app.workspaces[0].pinned, "unpinned after Unpin");

    // A linked worktree remains nested under its parent. Pinning the child
    // floats that complete group instead of recording a no-op pin.
    let pane = app.layout().focus;
    let common_dir = PathBuf::from("/tmp/luvus-group/.git");
    app.workspaces.push(Workspace {
        id: crate::ids::public_id("workspace"),
        name: "parent".into(),
        cwd: PathBuf::from("/tmp/luvus-group"),
        branch: None,
        git_ahead_behind: None,
        worktree: Some(crate::git::WorktreeMembership {
            common_dir: common_dir.clone(),
            directory_identity: None,
            linked: false,
        }),
        tabs: vec![Tab::panes(TileLayout::new(pane))],
        active_tab: 0,
        pinned: false,
    });
    app.workspaces.push(Workspace {
        id: crate::ids::public_id("workspace"),
        name: "child".into(),
        cwd: PathBuf::from("/tmp/luvus-group-child"),
        branch: None,
        git_ahead_behind: None,
        worktree: Some(crate::git::WorktreeMembership {
            common_dir,
            directory_identity: None,
            linked: true,
        }),
        tabs: vec![Tab::panes(TileLayout::new(pane))],
        active_tab: 0,
        pinned: false,
    });
    app.set_workspace_pinned(2, true).unwrap();
    assert_eq!(
        app.workspace_display_order(),
        vec![(1, false), (2, true), (0, false)]
    );
}

#[test]
fn sidebar_path_toggles_persist_independently() {
    let _env = crate::persist::test_env("sidebar-path-toggles");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;

    assert!(app.config.layout.workspace_paths);
    assert!(app.config.layout.agent_paths);
    assert!(app.ws_menu_items(0).contains(&WsMenuItem::TogglePath));
    assert!(app
        .agent_menu_items(AgentTarget::Live(pane))
        .contains(&AgentMenuItem::TogglePath));

    app.open_ws_menu(0, 0, 0);
    app.ws_menu_action(WsMenuItem::TogglePath);
    app.flush_config_for_test(&_rx);
    let stored = crate::config::load();
    assert!(!stored.layout.workspace_paths);
    assert!(stored.layout.agent_paths);

    app.open_agent_menu(AgentTarget::Live(pane), 0, 0);
    app.agent_menu_action(AgentMenuItem::TogglePath);
    app.flush_config_for_test(&_rx);
    let stored = crate::config::load();
    assert!(!stored.layout.workspace_paths);
    assert!(!stored.layout.agent_paths);

    drop(app);
    let (tx, _rx) = std::sync::mpsc::channel();
    let restarted = App::new(80, 24, tx).unwrap();
    assert!(!restarted.config.layout.workspace_paths);
    assert!(!restarted.config.layout.agent_paths);
}

#[test]
fn ws_menu_quick_actions_holds_the_copy_rows_and_queues_their_values() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.workspaces[0].branch = Some("feature/demo".into());

    // The top level keeps one compact parent row; the contents moved down.
    let items = app.ws_menu_items(0);
    assert_eq!(
        items.iter().position(|i| *i == WsMenuItem::QuickActions),
        items
            .iter()
            .position(|i| *i == WsMenuItem::TogglePath)
            .map(|i| i + 1),
        "Quick Actions follows the path toggle"
    );
    assert!(
        !items.contains(&WsMenuItem::CopyPath),
        "path row moved down"
    );
    assert!(
        !items.contains(&WsMenuItem::CopyBranch),
        "branch row moved down"
    );
    assert_eq!(
        app.ws_quick_actions(0),
        vec![WsMenuItem::CopyPath, WsMenuItem::CopyBranch],
        "Copy Path then Copy Branch"
    );

    app.open_ws_menu(0, 0, 0);
    app.workspaces[0].cwd = PathBuf::from("/tmp/luvus-copy-path-target");
    app.ws_menu_action(WsMenuItem::CopyPath);
    assert_eq!(
        app.pending_clipboard.as_deref(),
        Some("/tmp/luvus-copy-path-target")
    );

    app.open_ws_menu(0, 0, 0);
    app.ws_menu_action(WsMenuItem::CopyBranch);
    assert_eq!(app.pending_clipboard.as_deref(), Some("feature/demo"));
}

#[test]
fn ws_quick_actions_drop_copy_branch_without_a_branch() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();

    // A node without a branch drops the row, so the action stays inert.
    app.workspaces[0].branch = None;
    assert_eq!(app.ws_quick_actions(0), vec![WsMenuItem::CopyPath]);
    app.open_ws_menu(0, 0, 0);
    app.ws_menu_action(WsMenuItem::CopyBranch);
    assert_eq!(app.pending_clipboard, None);
}

#[test]
fn ws_quick_actions_submenu_hover_click_and_keyboard() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.workspaces[0].branch = Some("feature/demo".into());
    app.workspaces[0].cwd = PathBuf::from("/tmp/luvus-quick-actions");
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

    // Hovering the parent row opens the submenu on the next render.
    app.open_ws_menu(0, 6, 6);
    app.hover = None;
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let parent = app
        .ws_menu
        .as_ref()
        .unwrap()
        .items
        .iter()
        .find(|(it, _)| *it == WsMenuItem::QuickActions)
        .map(|(_, rect)| *rect)
        .expect("Quick Actions row is present");
    app.hover = Some((parent.x + 1, parent.y));
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(
        app.ws_menu.as_ref().unwrap().quick_open,
        "submenu opened on hover"
    );
    let quick_rects = app.ws_menu.as_ref().unwrap().quick_rects.clone();
    assert_eq!(
        quick_rects.iter().map(|(it, _)| *it).collect::<Vec<_>>(),
        vec![WsMenuItem::CopyPath, WsMenuItem::CopyBranch],
        "submenu lists both copy rows"
    );

    // Clicking a submenu row runs it and closes the menu.
    let (_, copy_path) = quick_rects
        .iter()
        .find(|(it, _)| *it == WsMenuItem::CopyPath)
        .expect("Copy Path offered");
    app.ws_menu_click(copy_path.x + 1, copy_path.y);
    assert!(app.ws_menu.is_none(), "menu closed after a copy");
    assert_eq!(
        app.pending_clipboard.as_deref(),
        Some("/tmp/luvus-quick-actions")
    );

    // The keyboard reaches the same rows: select the parent with `j`, open
    // it with Enter, then move down and run Copy Branch.
    app.open_ws_menu(0, 6, 6);
    app.pending_clipboard = None;
    app.hover = Some((parent.x, parent.y - 1));
    while app.ws_menu.as_ref().and_then(|menu| menu.selected)
        != Some(
            app.ws_menu_items(0)
                .iter()
                .position(|it| *it == WsMenuItem::QuickActions)
                .unwrap(),
        )
    {
        app.handle_ws_menu_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    }
    app.handle_ws_menu_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(
        app.ws_menu.as_ref().unwrap().quick_open,
        "Enter opened the submenu"
    );
    assert_eq!(
        app.ws_menu.as_ref().unwrap().quick_selected,
        Some(0),
        "the first row is selected"
    );
    app.handle_ws_menu_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    assert_eq!(app.ws_menu.as_ref().unwrap().quick_selected, Some(1));
    app.handle_ws_menu_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.ws_menu.is_none(), "menu closed after a copy");
    assert_eq!(app.pending_clipboard.as_deref(), Some("feature/demo"));

    // Esc closes the submenu first and keeps the menu open.
    app.open_ws_menu(0, 6, 6);
    app.ws_menu.as_mut().unwrap().quick_open = true;
    app.handle_ws_menu_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    let menu = app.ws_menu.as_ref().expect("menu stays open");
    assert!(!menu.quick_open, "Esc closed only the submenu");
    app.handle_ws_menu_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.ws_menu.is_none(), "the second Esc closes the menu");
}

#[test]
fn open_workspace_menu_reuses_snapshotted_repo_capability() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    // A deliberately missing path would fail a fresh `git rev-parse`. The
    // open menu must still use its captured result instead of launching Git
    // again during rendering.
    app.workspaces[0].cwd = std::path::PathBuf::from("luvus-missing-menu-repo");
    app.ws_menu = Some(WsMenu {
        workspace_id: app.workspaces[0].id.clone(),
        is_repo: true,
        anchor: (0, 0),
        items: Vec::new(),
        selected: None,
        module_actions: Vec::new(),
        quick_open: false,
        quick_rects: Vec::new(),
        quick_selected: None,
    });

    assert!(app.ws_menu_items(0).contains(&WsMenuItem::OpenGit));
    assert!(app.ws_menu_items(0).contains(&WsMenuItem::NewWorktree));
}

#[test]
fn workspace_menu_follows_target_identity_after_an_index_shift() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let target_id = crate::ids::public_id("workspace");
    app.workspaces.push(Workspace {
        id: target_id.clone(),
        name: "target".into(),
        cwd: app.workspaces[0].cwd.clone(),
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![Tab::panes(TileLayout::new(PaneId::alloc()))],
        active_tab: 0,
        pinned: false,
    });

    app.open_ws_menu(1, 0, 0);
    app.close_workspace(0);
    assert_eq!(app.ws_menu_target_index(), Some(0));

    app.ws_menu_action(WsMenuItem::Rename);
    let rename = app
        .ws_rename
        .as_ref()
        .expect("rename targets surviving node");
    assert_eq!(rename.workspace_id, target_id);
}

#[test]
fn workspace_rename_keeps_target_identity_while_modal_is_open() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let target_id = crate::ids::public_id("workspace");
    app.workspaces.push(Workspace {
        id: target_id.clone(),
        name: "target".into(),
        cwd: app.workspaces[0].cwd.clone(),
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![Tab::panes(TileLayout::new(PaneId::alloc()))],
        active_tab: 0,
        pinned: false,
    });

    app.open_ws_rename(1);
    app.close_workspace(0);
    app.ws_rename.as_mut().unwrap().buffer = "renamed".into();
    app.handle_ws_rename_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    assert_eq!(app.workspaces[0].id, target_id);
    assert_eq!(app.workspaces[0].name, "renamed");
}

#[test]
fn workspace_rename_arrows_move_the_caret_instead_of_typing_at_the_end() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.workspaces[0].name = "Recall issue".into();
    app.open_ws_rename(0);
    let press =
        |app: &mut App, code| app.handle_ws_rename_key(KeyEvent::new(code, KeyModifiers::NONE));

    for _ in 0.."issue".len() {
        press(&mut app, KeyCode::Left);
    }
    for c in "bot ".chars() {
        press(&mut app, KeyCode::Char(c));
    }
    press(&mut app, KeyCode::Home);
    press(&mut app, KeyCode::Delete);
    press(&mut app, KeyCode::Char('r'));
    press(&mut app, KeyCode::End);
    press(&mut app, KeyCode::Char('s'));
    let rename = app.ws_rename.as_ref().expect("rename modal stays open");
    assert_eq!(rename.buffer, "recall bot issues");
    assert!(
        app.ws_menu.is_none() && app.sidebar_focus.is_none(),
        "no navigation"
    );

    press(&mut app, KeyCode::Enter);
    assert_eq!(app.workspaces[0].name, "recall bot issues");
}

#[test]
fn deferred_workspace_actions_abort_after_target_closes() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let survivor_id = crate::ids::public_id("workspace");
    app.workspaces.push(Workspace {
        id: survivor_id.clone(),
        name: "survivor".into(),
        cwd: app.workspaces[0].cwd.clone(),
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![Tab::panes(TileLayout::new(PaneId::alloc()))],
        active_tab: 0,
        pinned: false,
    });

    let removed_id = app.workspaces[0].id.clone();
    app.open_ws_rename(0);
    app.worktree_delete = Some(removed_id);
    app.close_workspace(0);

    assert_eq!(app.workspaces.len(), 1);
    assert_eq!(app.workspaces[0].id, survivor_id);
    assert_eq!(app.workspaces[0].name, "survivor");
    assert!(app.ws_rename.is_none());
    assert!(app.worktree_delete.is_none());
}

#[test]
fn workspace_menu_dismisses_when_its_target_was_closed() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_ws_menu(0, 0, 0);
    app.close_workspace(0);

    assert_eq!(app.ws_menu_target_index(), None);
    app.ws_menu_action(WsMenuItem::Rename);
    assert!(app.ws_menu.is_none());
    assert!(app.ws_rename.is_none());
}

#[test]
fn agent_menu_pins_and_unpins_a_live_agent() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    // A live agent's menu offers Pin (below Rename/Close); a session cannot pin.
    assert!(app
        .agent_menu_items(AgentTarget::Live(id))
        .contains(&AgentMenuItem::Pin));
    assert!(!app
        .agent_menu_items(AgentTarget::Session(0))
        .contains(&AgentMenuItem::Pin));

    app.open_agent_menu(AgentTarget::Live(id), 0, 0);
    app.agent_menu_action(AgentMenuItem::Pin);
    assert!(app.pinned_agents.contains(&id), "pinned");
    // Now the menu offers Unpin.
    assert!(app
        .agent_menu_items(AgentTarget::Live(id))
        .contains(&AgentMenuItem::Unpin));

    app.open_agent_menu(AgentTarget::Live(id), 0, 0);
    app.agent_menu_action(AgentMenuItem::Unpin);
    assert!(!app.pinned_agents.contains(&id), "unpinned");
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
fn mouse_drag_resizes_pane_and_content_press_still_selects() {
    let _env = crate::persist::test_env("pane-resize-mouse");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.run_cmd(crate::app::keys::Cmd::SplitRight); // two side-by-side panes
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    let area = app.last_pane_area;
    let divs = app.layout().dividers(area);
    assert_eq!(divs.len(), 1, "one vertical divider");
    let line = divs[0].line;
    let leaves = app.layout().leaves();
    let left = leaves[0];
    let width = |app: &App, id| {
        app.layout()
            .panes(area)
            .into_iter()
            .find(|p| p.id == id)
            .unwrap()
            .rect
            .width
    };
    let before = width(&app, left);

    let mouse = |kind, col, row| MouseEvent {
        kind,
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    };
    // Grab the divider and drag it 20 cells left.
    assert!(app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        line,
        area.y + 2,
    ))));
    assert!(app.resize_drag.is_some(), "grabbed the divider");
    let target = line.saturating_sub(20);
    assert!(app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        target,
        area.y + 2,
    ))));
    assert!(app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Up(MouseButton::Left),
        target,
        area.y + 2,
    ))));
    assert!(app.resize_drag.is_none(), "released the drag");
    assert!(
        width(&app, left) < before,
        "left pane narrowed: {before} -> {}",
        width(&app, left)
    );

    // A press deep inside a pane's content still starts a selection (no
    // regression): re-render so content rects reflect the new geometry.
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let right = *app.layout().leaves().last().unwrap();
    let content = app
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == right)
        .map(|(_, r)| *r)
        .expect("right pane content rect");
    assert!(app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        content.x + 3,
        content.y + 3,
    ))));
    assert!(app.resize_drag.is_none(), "content press is not a resize");
    assert!(app.selection.is_some(), "content press starts a selection");
    assert!(app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        content.x + 7,
        content.y + 3,
    ))));
}

#[test]
fn clicking_another_pane_keeps_the_scrolled_pane_at_its_position() {
    let _env = crate::persist::test_env("scroll-focus-keeps-position");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::Terminal;
    use std::sync::{Arc, Mutex};

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.run_cmd(crate::app::keys::Cmd::SplitRight);
    let leaves = app.layout().leaves();
    let (left, right) = (leaves[0], leaves[1]);

    // Give the left pane deterministic history. Its real shell reader keeps
    // its old engine, so it cannot race this viewport assertion.
    let (response_tx, _response_rx) = std::sync::mpsc::channel();
    app.panes.get_mut(&left).unwrap().engine = Arc::new(Mutex::new(
        crate::terminal::vt::alacritty::AlacrittyEngine::new(
            60,
            38,
            response_tx,
            crate::config::SCROLLBACK_BYTES_DEFAULT,
        ),
    ));
    if let Some(pane) = app.panes.get(&left) {
        let mut engine = pane.engine.lock().unwrap();
        for i in 0..200 {
            engine.advance(format!("history {i}\r\n").as_bytes());
        }
    }

    app.layout_mut().focus = left;
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let rect = |app: &App, id| {
        app.pane_content_rects
            .iter()
            .find(|(pane, _)| *pane == id)
            .map(|(_, rect)| *rect)
            .unwrap()
    };
    let left_rect = rect(&app, left);
    let right_rect = rect(&app, right);
    let mouse = |kind, rect: Rect| {
        AppEvent::Mouse(MouseEvent {
            kind,
            column: rect.x + 2,
            row: rect.y + 2,
            modifiers: KeyModifiers::NONE,
        })
    };

    assert!(app.handle_event(mouse(MouseEventKind::ScrollUp, left_rect)));
    let stopped_at = app.panes.get(&left).unwrap().scroll_state().0;
    assert!(stopped_at > 0, "the left pane is stopped in its history");
    assert_eq!(app.scroll_pane, Some(left));

    assert!(app.handle_event(mouse(MouseEventKind::Down(MouseButton::Left), right_rect,)));
    assert_eq!(
        app.layout().focus,
        right,
        "the click focuses the right pane"
    );
    assert!(
        app.scroll_pane.is_none(),
        "the old pane no longer owns keyboard scroll mode"
    );
    assert_eq!(
        app.panes.get(&left).unwrap().scroll_state().0,
        stopped_at,
        "focus leaves the left viewport exactly where the user stopped"
    );

    assert!(!app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
    ))));
    assert_eq!(app.layout().focus, right);
    assert_eq!(
        app.panes.get(&left).unwrap().scroll_state().0,
        stopped_at,
        "typing in the right pane cannot snap the left pane to live"
    );
}

#[test]
fn dragging_the_left_sidebar_edge_resizes_and_persists() {
    let _env = crate::persist::test_env("sidebar-edge-drag");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    let seam = app
        .left_seam
        .expect("left sidebar is shown, so it has a seam");
    let before = app.sidebars.left.width;

    let mouse = |kind, col, row| MouseEvent {
        kind,
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    };
    // Grab the seam and drag it 6 columns to the right (wider).
    assert!(app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        seam.x,
        seam.y + 3,
    ))));
    assert_eq!(
        app.sidebar_resize,
        Some(Side::Left),
        "grabbed the left sidebar edge"
    );
    assert!(app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        seam.x + 6,
        seam.y + 3,
    ))));
    assert!(app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Up(MouseButton::Left),
        seam.x + 6,
        seam.y + 3,
    ))));
    assert!(app.sidebar_resize.is_none(), "released the drag");
    assert_eq!(
        app.sidebars.left.width,
        before + 6,
        "the left sidebar widened by the drag distance"
    );
    // Released width is persisted for the next launch.
    app.flush_config_for_test(&_rx);
    assert_eq!(
        crate::config::load().sidebars.unwrap().left.width,
        before + 6,
        "the new width was written to config"
    );
}

#[test]
fn sidebar_drag_clamps_and_never_crushes_the_content() {
    let _env = crate::persist::test_env("sidebar-edge-clamp");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let seam = app.left_seam.unwrap();

    let mouse = |kind, col, row| MouseEvent {
        kind,
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        seam.x,
        seam.y + 3,
    )));
    // Drag far past the right edge: width caps at MAX, never eats the content.
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        119,
        seam.y + 3,
    )));
    assert!(
        app.sidebars.left.width <= SIDEBAR_WIDTH_MAX,
        "width never exceeds the max ({} > {SIDEBAR_WIDTH_MAX})",
        app.sidebars.left.width
    );
    assert!(
        120 - app.sidebars.left.width >= 24,
        "the content keeps at least 24 columns"
    );
    // Drag hard left: width floors at MIN rather than collapsing to nothing.
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        0,
        seam.y + 3,
    )));
    assert_eq!(
        app.sidebars.left.width, SIDEBAR_WIDTH_MIN,
        "a leftward drag floors at the minimum, not zero (closing is the chevron's job)"
    );
}

#[test]
fn a_pane_click_does_not_start_a_sidebar_resize() {
    let _env = crate::persist::test_env("sidebar-edge-nopane");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let pane = app.last_pane_area;

    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: pane.x + 5,
        row: pane.y + 5,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(
        app.sidebar_resize.is_none(),
        "a click inside a pane never grabs the sidebar edge"
    );
}

#[test]
fn pane_content_edge_starts_selection_instead_of_sidebar_resize() {
    let _env = crate::persist::test_env("sidebar-edge-selection");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let pane = app.layout().focus;
    // The live shell reader keeps its original engine, away from this fixture.
    let (response_tx, _response_rx) = std::sync::mpsc::channel();
    app.panes.get_mut(&pane).unwrap().engine = std::sync::Arc::new(std::sync::Mutex::new(
        crate::terminal::vt::alacritty::AlacrittyEngine::new(
            120,
            40,
            response_tx,
            crate::config::SCROLLBACK_BYTES_DEFAULT,
        ),
    ));
    app.panes
        .get(&pane)
        .expect("focused pane exists")
        .engine
        .lock()
        .expect("terminal engine lock")
        .advance(b"\x1b[H\x1b[2Jedge");
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let seam = app.left_seam.expect("visible left sidebar has a seam");
    let content = app
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("focused pane has a content rect");
    assert!(
        content.x > seam.x,
        "the first content column is on the pane side of the rule"
    );

    let mouse = |kind, column| {
        AppEvent::Mouse(MouseEvent {
            kind,
            column,
            row: content.y,
            modifiers: KeyModifiers::NONE,
        })
    };
    app.handle_event(mouse(MouseEventKind::Down(MouseButton::Left), content.x));

    assert!(
        app.sidebar_resize.is_none(),
        "pane content must not begin a sidebar resize"
    );
    assert!(
        app.selection.is_some(),
        "the first content column begins text selection"
    );
    app.handle_event(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        content.x + 3,
    ));
    app.handle_event(mouse(MouseEventKind::Up(MouseButton::Left), content.x + 3));
    assert_eq!(app.pending_clipboard.as_deref(), Some("edge"));
}

#[test]
fn only_the_rendered_sidebar_rules_resize_and_highlight() {
    let _env = crate::persist::test_env("sidebar-exact-resize-rule");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.move_dock(&DockKind::Agents, Side::Right);
    app.sidebars.right.visible = true;
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    let pane = app.layout().focus;
    let content = app
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("focused pane has a content rect");
    let row = content.y + 1;
    let left = app.left_seam.expect("left rule is rendered");
    let right = app.right_seam.expect("right rule is rendered");
    let cases = [
        (Side::Left, left.x, left.x + 1, content.x),
        (
            Side::Right,
            right.x,
            right.x.saturating_sub(1),
            content.right().saturating_sub(1),
        ),
    ];

    for (side, rule, pane_border, content_edge) in cases {
        app.update_hover_sidebar(rule, row);
        assert_eq!(app.hover_sidebar, Some(side), "{side:?} rule highlights");
        assert!(
            app.begin_sidebar_resize(rule, row),
            "{side:?} rule begins resizing"
        );
        assert_eq!(app.sidebar_resize, Some(side));
        app.end_sidebar_resize();

        for column in [pane_border, content_edge] {
            app.update_hover_sidebar(column, row);
            assert_eq!(
                app.hover_sidebar, None,
                "{side:?} pane column {column} does not highlight the sidebar rule"
            );
            assert!(
                !app.begin_sidebar_resize(column, row),
                "{side:?} pane column {column} does not begin sidebar resizing"
            );
        }
    }
}

#[test]
fn mouse_tracking_owns_drags_but_right_click_opens_the_pane_menu() {
    // A pane app that requested mouse tracking (a TUI agent) receives
    // clicks and drags — e.g. clicking a collapsed tool result expands it —
    // instead of luvus starting a text selection. Shift restores luvus
    // selection. A right-click always opens the Luvus pane menu: most
    // agents do nothing with it, so forwarding it would hide the menu.
    let _env = crate::persist::test_env("mouse-forward");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let id = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&id)
        .unwrap()
        .replace_input_sender_for_test(input_tx);
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let content = app
        .pane_content_rects
        .iter()
        .find(|(pid, _)| *pid == id)
        .map(|(_, r)| *r)
        .expect("pane content rect");

    // The app turns on button-event + SGR mouse tracking.
    app.panes
        .get(&id)
        .unwrap()
        .engine
        .lock()
        .unwrap()
        .advance(b"\x1b[?1002h\x1b[?1006h");

    let mouse = |kind, col, row, mods| MouseEvent {
        kind,
        column: col,
        row,
        modifiers: mods,
    };
    // Press inside the content: forwarded (grab held), no selection begun.
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        content.x + 4,
        content.y + 2,
        KeyModifiers::NONE,
    )));
    let g = app.mouse_grab.expect("press grabbed for the app");
    assert_eq!(g.pane, id);
    assert_eq!(g.button, MouseButton::Left);
    assert_eq!(g.btn, 0);
    assert!(g.drag, "1002: drag tracking cached at press");
    assert!(g.sgr, "1006: SGR encoding cached at press");
    assert!(app.selection.is_none(), "no selection while forwarding");

    // A second button cannot replace or release the active left grab. The
    // child must still receive the matching left release below.
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Down(MouseButton::Right),
        content.x + 5,
        content.y + 2,
        KeyModifiers::NONE,
    )));
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Up(MouseButton::Right),
        content.x + 5,
        content.y + 2,
        KeyModifiers::NONE,
    )));
    let g = app.mouse_grab.expect("secondary button preserves the grab");
    assert_eq!(g.button, MouseButton::Left);
    assert!(app.pane_menu.is_none());

    // Drag + release route to the app and close out the grab.
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        content.x + 6,
        content.y + 2,
        KeyModifiers::NONE,
    )));
    assert!(app.selection.is_none());
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Up(MouseButton::Left),
        content.x + 6,
        content.y + 2,
        KeyModifiers::NONE,
    )));
    assert!(app.mouse_grab.is_none(), "release ends the grab");

    let recv_bytes = || match input_rx.try_recv().unwrap() {
        crate::terminal::pty::InputAction::Bytes(bytes) => bytes,
        crate::terminal::pty::InputAction::Submit { .. } => {
            panic!("mouse input must use raw bytes")
        }
    };
    assert_eq!(recv_bytes(), b"\x1b[<0;5;3M");
    assert_eq!(recv_bytes(), b"\x1b[<32;7;3M");
    assert_eq!(recv_bytes(), b"\x1b[<0;7;3m");

    // A plain right-click inside the mouse-aware app opens the Luvus pane
    // menu and never reaches the app (#464).
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Down(MouseButton::Right),
        content.x + 4,
        content.y + 2,
        KeyModifiers::NONE,
    )));
    assert!(app.pane_menu.is_some(), "right-click opens the pane menu");
    assert!(app.mouse_grab.is_none(), "no gesture is forwarded");
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Up(MouseButton::Right),
        content.x + 4,
        content.y + 2,
        KeyModifiers::NONE,
    )));
    assert!(input_rx.try_recv().is_err(), "the app receives nothing");
    app.pane_menu = None;

    // Shift+click bypasses forwarding: luvus's own selection begins.
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        content.x + 4,
        content.y + 2,
        KeyModifiers::SHIFT,
    )));
    assert!(app.mouse_grab.is_none());
    assert!(app.selection.is_some(), "shift+drag still selects text");

    // With tracking off, a plain click selects as before.
    app.selection = None;
    app.panes
        .get(&id)
        .unwrap()
        .engine
        .lock()
        .unwrap()
        .advance(b"\x1b[?1002l");
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        content.x + 4,
        content.y + 2,
        KeyModifiers::NONE,
    )));
    assert!(app.mouse_grab.is_none());
    assert!(app.selection.is_some(), "no tracking → selection as before");
}

/// Tapping a split pane's ⤢ button zooms it to fullscreen, and tapping again
/// restores the split — the touch-reachable equivalent of `Ctrl+Space z`
/// (docs/18), so a phone with no keyboard can still expand a pane.
#[test]
fn tapping_the_zoom_button_toggles_fullscreen() {
    let _env = crate::persist::test_env("pane-zoom-tap");
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.run_cmd(crate::app::keys::Cmd::SplitRight); // two side-by-side panes
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert_eq!(app.layout().len(), 2);
    assert!(!app.zoomed);

    // The focused pane shows a zoom button (the split panes are wide enough).
    let z = app.pane_zoom_rect.expect("focused pane has a ⤢ button");
    let tap = |app: &mut App, r: Rect| {
        app.handle_event(crate::event::AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x + 1,
            row: r.y,
            modifiers: KeyModifiers::NONE,
        }));
    };
    tap(&mut app, z);
    assert!(app.zoomed, "tapping ⤢ zoomed the pane");

    // Zoomed: only one pane renders, and its button now restores the split.
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let z2 = app
        .pane_zoom_rect
        .expect("the zoomed pane keeps its button");
    tap(&mut app, z2);
    assert!(!app.zoomed, "tapping again restored the split");
}

/// The divider grab band must not reach into a pane's content.
///
/// `RESIZE_GRAB_TOL` is ±2 cells so the seam is comfortable to hit, but the
/// gap between panes is a single column — so the band used to overlap ~2
/// columns of each neighbour's terminal content. Because `begin_resize` runs
/// *before* selection and mouse-forwarding, a click a couple of cells from
/// the seam started a divider drag instead of reaching the pane: it stole
/// text selections and clicks meant for the agent underneath.
#[test]
fn resize_grab_zone_does_not_reach_into_pane_content() {
    let _env = crate::persist::test_env("resize-grab-content");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.run_cmd(crate::app::keys::Cmd::SplitRight); // two side-by-side panes
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert_eq!(app.layout().len(), 2);

    // Every cell that belongs to a pane's content must be the pane's, even
    // the columns hugging the seam that the ±2 tolerance used to swallow.
    let rects: Vec<Rect> = app.pane_content_rects.iter().map(|(_, r)| *r).collect();
    assert_eq!(rects.len(), 2, "two content rects after the split");
    for rc in &rects {
        let mid = rc.y + rc.height / 2;
        for x in [rc.x, rc.right().saturating_sub(1)] {
            assert!(
                !app.begin_resize(x, mid),
                "clicking pane content at ({x},{mid}) must not grab a divider"
            );
            assert!(app.resize_drag.is_none());
            app.end_resize();
        }
    }

    // The seam itself is still grabbable: the gap/border column between the
    // two content rects belongs to no pane.
    let left = rects.iter().min_by_key(|r| r.x).unwrap();
    let right = rects.iter().max_by_key(|r| r.x).unwrap();
    let seam = (left.right() + right.x) / 2;
    let mid = left.y + left.height / 2;
    assert!(
        app.begin_resize(seam, mid),
        "the seam at ({seam},{mid}) still grabs the divider"
    );
    assert!(app.resize_drag.is_some(), "a drag started from the seam");
    app.end_resize();
}

#[test]
fn resize_yields_to_pane_close_button() {
    let _env = crate::persist::test_env("resize-close-x");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.run_cmd(crate::app::keys::Cmd::SplitDown); // two stacked panes; focus = bottom
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert_eq!(app.layout().len(), 2);

    // The focused (bottom) pane's close ✕ sits on the top border — which is
    // the horizontal divider. Clicking it must close the pane, not resize.
    let x = app
        .pane_close_rect
        .expect("focused pane has a close button");
    let down = AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: x.x + 1,
        row: x.y,
        modifiers: KeyModifiers::NONE,
    });
    app.handle_event(down);
    assert!(app.resize_drag.is_none(), "✕ click did not grab a divider");
    assert_eq!(app.layout().len(), 1, "✕ click closed the pane");
}

/// On a stacked split the horizontal divider lands on the lower pane's top
/// border — the very row that holds its title, ⤢ zoom, and ✕ close. A resize
/// grab must yield to all of that chrome (not just ✕), or those controls are
/// unclickable; the non-chrome part of the seam must still grab the divider.
#[test]
fn resize_yields_to_pane_title_and_zoom_but_still_grabs_the_seam() {
    let _env = crate::persist::test_env("resize-title-zoom");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.run_cmd(crate::app::keys::Cmd::SplitDown); // two stacked panes; focus = bottom
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert_eq!(app.layout().len(), 2);

    // The focused (bottom) pane's chrome all sits on its top border = the
    // divider row. Every piece must yield to the click, not grab a resize.
    let zoom = app
        .pane_zoom_rect
        .expect("focused pane has a ⤢ zoom button");
    let (_, title) = *app
        .pane_title_rects
        .iter()
        .max_by_key(|(_, rc)| rc.y) // the lower pane's title
        .expect("the lower pane has a title strip");
    for (name, rc) in [("zoom", zoom), ("title", title)] {
        assert!(
            !app.begin_resize(rc.x + 1, rc.y),
            "clicking the {name} must not grab the divider"
        );
        assert!(app.resize_drag.is_none(), "{name}: no resize started");
        app.end_resize();
    }

    // The bare middle of the same border row (between the title and the
    // buttons) is not chrome, so it still grabs the divider to resize.
    let divider_row = zoom.y;
    let bare = 60u16; // mid-width: past the title, before the right-edge buttons
    assert!(
        !app.on_pane_chrome(bare, divider_row),
        "the chosen seam cell is genuinely not chrome"
    );
    assert!(
        app.begin_resize(bare, divider_row),
        "the non-chrome seam at ({bare},{divider_row}) still grabs the divider"
    );
    assert!(app.resize_drag.is_some(), "a drag started from the seam");
    app.end_resize();
}

/// End-to-end through the real mouse pipeline (`handle_event`), the user's
/// exact report: on a stacked split, clicking the bottom pane's title focuses
/// it, clicking its ⤢ zoom toggles zoom, and clicking its content focuses it.
/// None of them get eaten by a divider resize.
#[test]
fn stacked_bottom_pane_title_zoom_and_body_are_all_clickable() {
    let _env = crate::persist::test_env("stacked-clickable");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let top = app.layout().focus;
    app.run_cmd(crate::app::keys::Cmd::SplitDown); // bottom pane, now focused
    let bottom = app.layout().focus;
    assert_ne!(top, bottom);
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    let render = |app: &mut App, term: &mut Terminal<TestBackend>| {
        term.draw(|f| crate::ui::render(f, app)).unwrap();
    };
    let click = |app: &mut App, x: u16, y: u16| {
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }));
    };
    render(&mut app, &mut term);

    // 1. The ⤢ zoom button on the bottom pane's top border toggles zoom.
    let zoom = app.pane_zoom_rect.expect("bottom pane has a ⤢ button");
    click(&mut app, zoom.x + 1, zoom.y);
    assert!(app.zoomed, "clicking ⤢ zoomed the split");
    assert!(app.resize_drag.is_none(), "⤢ did not start a resize");
    app.zoomed = false;
    render(&mut app, &mut term);

    // 2. The title strip focuses its pane without opening an overlay.
    let (_, title) = *app
        .pane_title_rects
        .iter()
        .max_by_key(|(_, rc)| rc.y)
        .expect("bottom pane has a title strip");
    app.layout_mut().focus = top;
    click(&mut app, title.x + 1, title.y);
    assert_eq!(app.layout().focus, bottom, "title click focused its pane");
    assert!(app.cmd_inspect.is_none(), "title click opened no overlay");
    assert!(app.resize_drag.is_none(), "title did not start a resize");
    render(&mut app, &mut term);

    // 3. Focus the top pane, then a click in the bottom pane's *body* focuses
    //    it back — the pane is clickable, not blocked by the divider band.
    app.layout_mut().focus = top;
    let body = app
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == bottom)
        .map(|(_, r)| *r)
        .expect("bottom pane has a content rect");
    // A cell near the top of the body, inside the ±2 divider band — the case
    // most likely to be wrongly swallowed.
    click(&mut app, body.x + 2, body.y);
    assert_eq!(
        app.layout().focus,
        bottom,
        "a click in the bottom pane body focused it"
    );
    assert!(
        app.resize_drag.is_none(),
        "body click did not start a resize"
    );
}

/// A node that can't be opened must say so. `create_workspace_at` used to
/// swallow a failed shell spawn: it returned normally, `active_ws` still
/// pointed at the previously focused node, and the user was left looking at
/// the *wrong folder* with no error anywhere.
///
/// An unresolvable shell is the failure that actually reaches this branch,
/// and it is the plausible Windows one: `resolve_shell` tries `pwsh.exe`,
/// then `powershell.exe`, then `%COMSPEC%`, and a bad `config.shell` or
/// `LUVUS_SHELL` defeats all three. (A *missing directory*, by contrast,
/// still spawns — the child only fails once it execs — so it is deliberately
/// not what this asserts on.)
#[test]
fn failing_to_open_a_node_is_reported_not_swallowed() {
    let _env = crate::persist::test_env("ws-open-failure");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).expect("spawn pane");
    let before = app.workspaces.len();
    let active_before = app.active_ws;

    app.config.shell = "luvus-not-a-real-shell-4b1c9f".to_string();
    assert!(
        !app.create_workspace_at(std::env::temp_dir()),
        "opening a node whose shell cannot start must report failure"
    );
    assert_eq!(app.workspaces.len(), before, "no half-built node is added");
    assert_eq!(app.active_ws, active_before, "focus must not move");
    // The UHP must not answer with the *previously* active node, which
    // read as success to `luvus` itself and to any scripting agent.
    let (reply, _r) = std::sync::mpsc::channel();
    let resp = app.handle_api(&crate::ipc::api::ApiRequest {
        id: "1".into(),
        method: "workspace.open".into(),
        params: serde_json::json!({ "path": std::env::temp_dir().display().to_string() }),
        reply,
    });
    let res: serde_json::Value = serde_json::from_str(&resp).unwrap();
    assert_eq!(
        res.pointer("/error/code").and_then(|v| v.as_str()),
        Some("spawn_failed"),
        "a failed open is an API error, not a fake success: {res}"
    );

    assert!(
        app.toast
            .as_ref()
            .is_some_and(|(t, _)| t.contains("couldn't open")),
        "the user is told, rather than silently shown the previous folder"
    );
}

/// docs/43 WIN-6: `workspace.open` matched nodes with raw `PathBuf` equality,
/// so a different *spelling* of an open folder added a duplicate node instead
/// of focusing it.
///
/// The spelling used here is the `\\?\` verbatim prefix, because it is the
/// one that discriminates on *every* platform: `Path`'s own `==` already
/// normalizes trailing separators, and case-folding is Windows-only (both
/// are covered directly in `platform`'s tests). Without `same_path` this
/// test sees two nodes.
#[test]
fn opening_an_already_open_node_focuses_it_instead_of_duplicating() {
    let _env = crate::persist::test_env("ws-open-dedupe");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).expect("spawn pane");

    let dir = std::env::temp_dir().join("luvus-dedupe-4b1c9f");
    std::fs::create_dir_all(&dir).expect("temp dir");
    assert!(app.create_workspace_at(dir.clone()), "first open succeeds");
    let count = app.workspaces.len();
    let opened = app.active_ws;

    // The same folder as `canonicalize` would hand it back on Windows.
    let spelled = format!(r"\\?\{}", dir.display());
    let (reply, _r) = std::sync::mpsc::channel();
    let resp = app.handle_api(&crate::ipc::api::ApiRequest {
        id: "1".into(),
        method: "workspace.open".into(),
        params: serde_json::json!({ "path": spelled }),
        reply,
    });
    let res: serde_json::Value = serde_json::from_str(&resp).unwrap();

    assert!(
        res.get("error").is_none(),
        "re-opening an open node is not an error: {res}"
    );
    assert_eq!(
        app.workspaces.len(),
        count,
        "the existing node is focused, not duplicated"
    );
    assert_eq!(app.active_ws, opened, "focus lands on the existing node");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Selecting a workspace without tabs used to make the next frame index an
/// empty tab list and panic. Clicks, cycling and the API now skip it.
#[test]
fn workspace_without_tabs_cannot_be_selected() {
    let _env = crate::persist::test_env("workspace-without-tabs");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    assert!(app.create_workspace_at(std::env::temp_dir()));
    app.workspaces.push(Workspace {
        id: crate::ids::public_id("workspace"),
        name: "empty".into(),
        cwd: std::env::current_dir().unwrap().join("src"),
        branch: None,
        git_ahead_behind: None,
        pinned: false,
        worktree: None,
        tabs: vec![],
        active_tab: 0,
    });
    let empty = app.workspaces.len() - 1;
    app.active_ws = 0;

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let row = app
        .ws_rects
        .iter()
        .find(|(index, _)| *index == empty)
        .map(|(_, rect)| *rect)
        .expect("the empty workspace row is visible");
    app.sidebar_focus = Some(SidebarListFocus::Workspaces);
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: row.x + 1,
        row: row.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(app.active_ws, 0, "clicking the empty row keeps focus");
    assert_eq!(
        app.sidebar_focus,
        Some(SidebarListFocus::Workspaces),
        "the ignored click leaves keyboard focus in the sidebar"
    );
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();

    app.active_ws = 1;
    app.cycle_workspace(1);
    assert_eq!(app.active_ws, 0, "next workspace skips the empty one");
    app.cycle_workspace(-1);
    assert_eq!(app.active_ws, 1, "previous workspace skips the empty one");

    let id = app.workspaces[empty].id.clone();
    let err = app
        .dispatch("workspace.focus", &serde_json::json!({"workspace_id": id}))
        .unwrap_err();
    assert_eq!(
        err.0, "invalid_request",
        "workspace.focus reports the empty one"
    );
    assert_eq!(app.active_ws, 1, "workspace.focus leaves focus unchanged");

    let cwd = app.workspaces[empty].cwd.clone();
    let err = app
        .dispatch("workspace.open", &serde_json::json!({"path": cwd}))
        .unwrap_err();
    assert_eq!(
        err.0, "invalid_request",
        "workspace.open reports the empty one"
    );
    assert_eq!(app.active_ws, 1, "workspace.open leaves focus unchanged");
    // The automatic attach-open does not focus, so it still succeeds.
    let reply = app
        .dispatch(
            "workspace.open",
            &serde_json::json!({"path": cwd, "focus": false}),
        )
        .unwrap();
    assert_eq!(reply["workspace"], "1");
    assert_eq!(
        app.workspaces.iter().filter(|ws| ws.cwd == cwd).count(),
        1,
        "no duplicate workspace"
    );
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
}

/// The reported bug: a relocated WORKSPACES dock's rows opened files instead
/// of switching workspace. Root cause — the FILES dock's hit geometry
/// (`file_tree_rects`/`files_area`) was the one dock geometry *not* zeroed at
/// the top of a frame, so when the FILES dock isn't drawn its stale row rects
/// linger and, since a left click tests `file_tree_rects` before `ws_rects`,
/// swallow clicks meant for a WORKSPACES row sitting in the same cells.
#[test]
fn stale_files_rects_do_not_swallow_workspace_clicks() {
    let _env = crate::persist::test_env("ws-dock-stale-files");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::layout::Rect;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    // A second workspace so there is another row to switch to.
    app.create_workspace_at(std::env::temp_dir());
    assert!(
        app.workspaces.len() >= 2,
        "two workspaces to switch between"
    );

    // Simulate stale FILES geometry left from a frame where the dock *was*
    // drawn (the FILES dock is not in the default sidebars, so it won't draw
    // now). Cover the whole screen so it would otherwise eat every click.
    app.file_tree_rects = vec![(0, Rect::new(0, 0, 120, 40))];
    app.files_area = Rect::new(0, 0, 120, 40);

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    // The fix zeroes the FILES geometry because the dock wasn't drawn.
    assert!(
        app.file_tree_rects.is_empty(),
        "stale FILES row rects were cleared"
    );
    assert_eq!(app.files_area, Rect::ZERO, "stale FILES area was cleared");

    // So clicking a WORKSPACES row now switches to it instead of opening a file.
    assert!(
        !app.ws_rects.is_empty(),
        "the WORKSPACES dock drew its rows"
    );
    let (target, rect) = app
        .ws_rects
        .iter()
        .find(|(i, _)| *i != app.active_ws)
        .map(|(i, r)| (*i, *r))
        .expect("a different workspace row to click");
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x + 1,
        row: rect.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(
        app.active_ws, target,
        "the workspace-row click switched workspace (did not open a file)"
    );
}

#[test]
fn clicking_workspace_branch_text_focuses_workspace_without_opening_git() {
    let _env = crate::persist::test_env("workspace-branch-display-only");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.workspaces[0].name = "target".into();
    app.workspaces[0].branch = Some("feat/branch".into());
    assert!(app.create_workspace_at(std::env::current_dir().unwrap().join("src")));
    assert_ne!(app.active_ws, 0, "the second workspace starts focused");

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let row = app
        .ws_rects
        .iter()
        .find(|(index, _)| *index == 0)
        .map(|(_, rect)| *rect)
        .expect("the target workspace row is visible");
    let branch_column = row.x + 6 + crate::ui::display_width("target") as u16;

    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: branch_column,
        row: row.y,
        modifiers: KeyModifiers::NONE,
    }));

    assert_eq!(app.active_ws, 0, "the row focuses the target workspace");
    assert_eq!(app.workspaces[0].tabs.len(), 1, "no Git tab was created");
    assert!(
        !app.workspaces[0].tabs[0].is_git(),
        "the existing terminal tab stays active"
    );
}

/// Stability guard for the whole dock system (docs/29): whatever a dock — a
/// built-in *or* a user module dock — leaves in the app's click geometry, one
/// frame where that dock isn't drawn (its sidebar hidden) must zero it, so no
/// stale rect can fire under a widened pane area or a relocated dock. This is
/// Weights are only trusted when they still describe the mounted docks.
/// A dock added or removed since, or a zero that would collapse one to
/// nothing, falls back to an even split rather than to a broken sidebar.
#[test]
fn stale_or_degenerate_dock_weights_fall_back_to_an_even_split() {
    let mut side = SideState {
        visible: true,
        width: 30,
        docks: vec![DockKind::Workspaces, DockKind::Agents],
        weights: vec![3, 1],
    };
    assert_eq!(side.dock_weights(), vec![3, 1], "a matching set is used");

    side.docks.push(DockKind::Files);
    assert_eq!(
        side.dock_weights(),
        vec![1, 1, 1],
        "a dock was mounted since; the stale pair is discarded"
    );

    side.weights = vec![1, 0, 1];
    assert_eq!(
        side.dock_weights(),
        vec![1, 1, 1],
        "a zero would collapse a dock to nothing"
    );
}

/// Removing a dock drops the weight at the same index; a config round-trip
/// keeps that identity mapping instead of truncating positionally.
#[test]
fn removing_a_dock_keeps_sibling_weights_and_round_trips() {
    let mut side = SideState {
        visible: true,
        width: 30,
        docks: vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files],
        weights: vec![5, 3, 2],
    };
    side.remove_dock(&DockKind::Agents);
    assert_eq!(
        side.docks,
        vec![DockKind::Workspaces, DockKind::Files],
        "the middle dock is gone"
    );
    assert_eq!(side.weights, vec![5, 2], "its neighbours keep their shares");

    let loaded = SideState::from_config(&side.to_config());
    assert_eq!(loaded.docks, side.docks);
    assert_eq!(loaded.weights, side.weights);
}

/// A persisted weight list of the wrong length is discarded, not truncated
/// onto whichever docks happen to remain.
#[test]
fn from_config_discards_a_weight_list_of_the_wrong_length() {
    let cfg = crate::config::SideConfig {
        visible: true,
        width: 30,
        docks: vec!["workspaces".into(), "agents".into()],
        dock_weights: vec![5, 3, 2],
    };
    let side = SideState::from_config(&cfg);
    assert!(
        side.weights.is_empty(),
        "stale weights are not kept: {:?}",
        side.weights
    );
    assert_eq!(
        side.dock_weights(),
        vec![1, 1],
        "the even-split fallback applies"
    );
}

/// A newly mounted dock on a weighted side gets the rounded average of the
/// existing shares, not a leftover sliver.
#[test]
fn mounting_a_dock_appends_the_rounded_average_weight() {
    let mut side = SideState {
        visible: true,
        width: 30,
        docks: vec![DockKind::Workspaces, DockKind::Agents],
        weights: vec![5, 3],
    };
    side.push_dock(DockKind::Files);
    assert_eq!(
        side.docks,
        vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files]
    );
    assert_eq!(
        side.weights,
        vec![5, 3, 4],
        "the new dock gets round((5+3)/2) = 4"
    );
}

/// Moving a dock to the other side keeps the source weights aligned with
/// the docks that stayed, and the destination receives the dock without
/// inheriting a positional leftover.
#[test]
fn move_dock_keeps_remaining_weights_aligned_on_both_sides() {
    let _env = crate::persist::test_env("dock-move-weights");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files];
    app.sidebars.left.weights = vec![5, 3, 2];
    app.sidebars.right.docks = Vec::new();
    app.sidebars.right.weights = Vec::new();

    assert!(app.move_dock(&DockKind::Agents, Side::Right));
    assert_eq!(
        app.sidebars.left.docks,
        vec![DockKind::Workspaces, DockKind::Files]
    );
    assert_eq!(
        app.sidebars.left.weights,
        vec![5, 2],
        "source keeps the weights of the docks that stayed"
    );
    assert_eq!(app.sidebars.right.docks, vec![DockKind::Agents]);
    assert!(
        app.sidebars.right.weights.is_empty(),
        "empty destination stays on the even-split fallback: {:?}",
        app.sidebars.right.weights
    );
    assert_eq!(app.sidebars.right.dock_weights(), vec![1]);
}

/// Moving a dock onto the side it already occupies is the documented
/// no-op: its position in the stack and its share must both survive.
#[test]
fn move_dock_onto_its_own_side_keeps_order_and_weights() {
    let _env = crate::persist::test_env("dock-move-same-side");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files];
    app.sidebars.left.weights = vec![5, 3, 2];

    assert!(app.move_dock(&DockKind::Agents, Side::Left));
    assert_eq!(
        app.sidebars.left.docks,
        vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files],
        "the dock stays where it was, not at the bottom"
    );
    assert_eq!(
        app.sidebars.left.weights,
        vec![5, 3, 2],
        "its share is untouched"
    );
}

/// Dragging a divider moves the boundary between the two docks it separates
/// and leaves the rest of the sidebar alone. Neither side can be squeezed
/// past `MIN_DOCK_HEIGHT`, so a dock can always be grabbed back.
#[test]
fn dragging_a_dock_divider_trades_rows_between_its_pair_only() {
    let _env = crate::persist::test_env("dock-divider-drag");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 40, tx).unwrap();

    app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents];
    app.sidebars.left.weights = Vec::new();
    // Stand in for a frame: a 30-row sidebar whose chrome and blank row sit
    // above the dock body. The pair owns 27 rows (chrome plus the divider
    // itself take the rest); the rule sits at row 15.
    app.left_seam = Some(Rect::new(29, 0, 1, 30));
    app.dock_dividers = vec![(Side::Left, 0, 15)];

    app.dock_resize = Some((Side::Left, 0));
    app.update_dock_resize(10, 22);
    let weights = app.sidebars.left.weights.clone();
    assert_eq!(weights.len(), 2);
    assert!(
        weights[0] > weights[1],
        "dragging down grows the upper dock: {weights:?}"
    );
    assert_eq!(
        weights[0] + weights[1],
        30 - crate::ui::SIDEBAR_CHROME_ROWS - 1,
        "the pair's combined rows are conserved"
    );

    // Far past the top: the upper dock stops at the floor instead of vanishing.
    app.update_dock_resize(10, 0);
    assert_eq!(
        app.sidebars.left.weights[0], MIN_DOCK_HEIGHT,
        "the upper dock keeps its floor"
    );
    // ...and the other one never falls under it either.
    assert!(
        app.sidebars.left.weights[1] >= MIN_DOCK_HEIGHT,
        "the lower dock keeps its floor too: {:?}",
        app.sidebars.left.weights
    );
}

/// A pair with fewer rows than two floors cannot be split without pushing
/// one dock under the minimum, so the drag must decline rather than
/// produce a dock the user can no longer grab.
#[test]
fn a_pair_too_small_for_two_floors_refuses_the_drag() {
    let _env = crate::persist::test_env("dock-divider-too-small");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 40, tx).unwrap();

    app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents];
    app.sidebars.left.weights = Vec::new();
    // Five rows for two docks: 2 * MIN_DOCK_HEIGHT would need six.
    app.left_seam = Some(Rect::new(29, 0, 1, 5));
    app.dock_dividers = vec![(Side::Left, 0, 2)];

    app.dock_resize = Some((Side::Left, 0));
    app.update_dock_resize(10, 4);
    assert!(
        app.sidebars.left.weights.is_empty(),
        "no split was written: {:?}",
        app.sidebars.left.weights
    );
}

/// Dragging a rendered divider by exactly one row must move that published
/// rule by one row, not jump, and must conserve the pair's combined height.
/// Fails while `dock_heights` measures from the seam origin (chrome rows
/// inflate the first dock) and passes once it starts at the dock body.
#[test]
fn dragging_a_rendered_dock_divider_by_one_row_moves_it_exactly_one_row() {
    let _env = crate::persist::test_env("dock-divider-one-row");
    use ratatui::{backend::TestBackend, Terminal};

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 40, tx).unwrap();
    app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents];
    app.sidebars.left.visible = true;
    app.sidebars.left.weights = Vec::new();

    let mut term = Terminal::new(TestBackend::new(80, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    let dy = app
        .dock_dividers
        .iter()
        .find(|(side, _, _)| *side == Side::Left)
        .map(|(_, _, y)| *y)
        .expect("two stacked docks publish a left divider");
    let col = app
        .left_seam
        .expect("left sidebar is shown")
        .x
        .saturating_sub(1);
    let sum_before: u16 = app.dock_heights(Side::Left).iter().sum();
    assert!(
        sum_before > 0,
        "rendered docks have a measurable pair: {:?}",
        app.dock_heights(Side::Left)
    );

    assert!(
        app.begin_dock_resize(col, dy),
        "the published divider is a hit target"
    );
    app.update_dock_resize(col, dy + 1);
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let down = app
        .dock_dividers
        .iter()
        .find(|(side, _, _)| *side == Side::Left)
        .map(|(_, _, y)| *y)
        .expect("divider still published after a one-row drag down");
    assert_eq!(down, dy + 1, "the rule moved down by exactly one row");
    assert_eq!(
        app.dock_heights(Side::Left).iter().sum::<u16>(),
        sum_before,
        "the pair's combined rows are conserved after dragging down"
    );

    app.sidebars.left.weights = Vec::new();
    app.end_dock_resize();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let reset = app
        .dock_dividers
        .iter()
        .find(|(side, _, _)| *side == Side::Left)
        .map(|(_, _, y)| *y)
        .expect("even split republishes a divider");
    assert_eq!(reset, dy, "clearing weights restores the original split");

    assert!(app.begin_dock_resize(col, dy));
    app.update_dock_resize(col, dy - 1);
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let up = app
        .dock_dividers
        .iter()
        .find(|(side, _, _)| *side == Side::Left)
        .map(|(_, _, y)| *y)
        .expect("divider still published after a one-row drag up");
    assert_eq!(up, dy - 1, "the rule moved up by exactly one row");
    assert_eq!(
        app.dock_heights(Side::Left).iter().sum::<u16>(),
        sum_before,
        "the pair's combined rows are conserved after dragging up"
    );
}

/// Three stacked docks: dragging one divider must not resize the dock that
/// is not in the pair, the divider must follow the cursor by one row, and
/// a second render must not drift. Covers both dividers.
#[test]
fn dragging_one_of_three_dock_dividers_leaves_the_untouched_dock_still() {
    let _env = crate::persist::test_env("dock-divider-three");
    use ratatui::{backend::TestBackend, Terminal};

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 40, tx).unwrap();
    app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files];
    app.sidebars.left.visible = true;
    app.sidebars.left.weights = Vec::new();

    let mut term = Terminal::new(TestBackend::new(80, 40)).unwrap();
    let col = {
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        app.left_seam
            .expect("left sidebar is shown")
            .x
            .saturating_sub(1)
    };

    for index in 0..2 {
        app.sidebars.left.weights = Vec::new();
        app.end_dock_resize();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        let before = app.dock_heights(Side::Left);
        assert_eq!(before.len(), 3, "three docks after even split: {before:?}");
        let dy = app
            .dock_dividers
            .iter()
            .find(|(side, i, _)| *side == Side::Left && *i == index)
            .map(|(_, _, y)| *y)
            .unwrap_or_else(|| panic!("divider {index} is published"));
        let untouched = if index == 0 { 2 } else { 0 };

        assert!(
            app.begin_dock_resize(col, dy),
            "divider {index} is a hit target"
        );
        app.update_dock_resize(col, dy + 1);
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        let after = app.dock_heights(Side::Left);
        assert_eq!(
            after[untouched], before[untouched],
            "divider {index}: dock {untouched} is not in the pair: before={before:?} after={after:?}"
        );
        assert_eq!(
            after[index].saturating_add(after[index + 1]),
            before[index].saturating_add(before[index + 1]),
            "divider {index}: the pair's rows are conserved: before={before:?} after={after:?}"
        );
        let moved = app
            .dock_dividers
            .iter()
            .find(|(side, i, _)| *side == Side::Left && *i == index)
            .map(|(_, _, y)| *y)
            .unwrap_or_else(|| panic!("divider {index} still published after the drag"));
        assert_eq!(
            moved,
            dy + 1,
            "divider {index} followed the cursor by exactly one row"
        );

        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let again = app.dock_heights(Side::Left);
        assert_eq!(
            again, after,
            "divider {index}: a second render must not drift: {after:?} -> {again:?}"
        );
        let still = app
            .dock_dividers
            .iter()
            .find(|(side, i, _)| *side == Side::Left && *i == index)
            .map(|(_, _, y)| *y)
            .unwrap_or_else(|| panic!("divider {index} still published after a second render"));
        assert_eq!(
            still, moved,
            "divider {index} must not walk on a second render"
        );
    }
}

/// the invariant the WORKSPACES-vs-FILES bug violated; it now covers every
/// dock geometry field at once, so a future dock can't reintroduce it.
#[test]
fn hidden_sidebar_zeroes_all_dock_geometry_including_module_docks() {
    let _env = crate::persist::test_env("dock-geometry-reset");
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    // Seed every dock's hit geometry with stale rects, as if each had drawn.
    let junk = Rect::new(0, 0, 40, 40);
    app.workspaces_area = junk;
    app.agents_area = junk;
    app.files_area = junk;
    app.file_tree_rects = vec![(0, junk)];
    app.agents_filter_rects = vec![(true, junk)];
    app.agents_elsewhere_rect = Some((app.layout().focus, junk));
    app.module_dock_rects = vec![("example.buzz".into(), 0, junk)]; // a user module dock

    // Hide both sidebars so no dock draws this frame — the worst stale case.
    app.sidebars.left.visible = false;
    app.sidebars.right.visible = false;

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    assert_eq!(app.workspaces_area, Rect::ZERO, "WORKSPACES area cleared");
    assert_eq!(app.agents_area, Rect::ZERO, "AGENTS area cleared");
    assert_eq!(app.files_area, Rect::ZERO, "FILES area cleared");
    assert!(app.file_tree_rects.is_empty(), "FILES row rects cleared");
    assert!(app.agents_filter_rects.is_empty(), "AGENTS filter cleared");
    assert!(
        app.agents_elsewhere_rect.is_none(),
        "AGENTS overflow line cleared"
    );
    assert!(
        app.module_dock_rects.is_empty(),
        "user module dock rects cleared — a stale module dock can't fire"
    );
}

#[test]
fn transpose_menu_preserves_focus_and_ignores_closed_target() {
    let _env = crate::persist::test_env("transpose-menu");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let pane = app.layout().focus;
    app.open_pane_menu(pane, 1, 1);
    assert!(!app.pane_menu_items().contains(&PaneMenuItem::Transpose));
    app.split(Axis::Col);
    let focus = app.layout().focus;
    app.open_pane_menu(pane, 1, 1);
    assert!(app.pane_menu_items().contains(&PaneMenuItem::Transpose));
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
    term.draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let rect = app
        .pane_menu
        .as_ref()
        .unwrap()
        .items
        .iter()
        .find(|(item, _)| *item == PaneMenuItem::Transpose)
        .unwrap()
        .1;
    app.pane_menu_click(rect.x, rect.y);
    assert!(app.pane_menu.is_none());
    assert_eq!(app.layout().focus, focus);
    let crate::layout::LayoutTree::Split { axis, .. } = app.layout().to_tree() else {
        panic!("split");
    };
    assert_eq!(axis, 1);
    app.open_pane_menu(pane, 1, 1);
    app.close_pane(pane);
    app.pane_menu_action(PaneMenuItem::Transpose);
    assert_eq!(app.layout().focus, focus);
}

#[test]
fn pane_menu_splits_closes_and_skips_dashboards() {
    let _env = crate::persist::test_env("pane-menu");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    // Right-click opens the menu; a render fills its clickable item rects.
    let pane = app.layout().focus;
    app.open_pane_menu(pane, 6, 6);
    assert!(app.pane_menu.is_some(), "menu opened");
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    // Clicking "Split vertical" adds a pane and closes the menu.
    let (item, rect) = app.pane_menu.as_ref().unwrap().items[0];
    assert_eq!(item, PaneMenuItem::SplitVertical);
    let before = app.layout().len();
    app.pane_menu_click(rect.x + 1, rect.y);
    assert!(app.pane_menu.is_none(), "menu closed after a click");
    assert_eq!(
        app.layout().len(),
        before + 1,
        "split vertical added a pane"
    );

    // Split horizontal and close, via the action path.
    app.open_pane_menu(app.layout().focus, 6, 6);
    app.pane_menu_action(PaneMenuItem::SplitHorizontal);
    assert_eq!(
        app.layout().len(),
        before + 2,
        "split horizontal added a pane"
    );
    app.open_pane_menu(app.layout().focus, 6, 6);
    app.pane_menu_action(PaneMenuItem::Close);
    assert_eq!(app.layout().len(), before + 1, "close removed a pane");

    // A dashboard tab has no panes to act on — the menu never opens there.
    app.run_cmd(crate::app::keys::Cmd::OpenBoard);
    app.open_pane_menu(app.layout().focus, 6, 6);
    assert!(app.pane_menu.is_none(), "no pane menu on the orch board");
}

/// A module dock row shows the menu **it declared** (docs/52), and that menu
/// is a snapshot: a `ui.dock.push` while it is open — which pollers do on a
/// timer — cannot make a click run a different row's action.
#[test]
fn dock_row_menu_is_declared_per_row_and_survives_a_repaint() {
    let _env = crate::persist::test_env("dock-menu");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    let row = |text: &str, value: &str, menu: Vec<DockRowMenuItem>| DockRow {
        text: text.into(),
        dot: None,
        tone: None,
        spans: Vec::new(),
        action: Some("select".into()),
        value: Some(value.into()),
        menu,
    };
    let item = |title: &str, action: &str, destructive: bool| DockRowMenuItem {
        title: title.into(),
        action: action.into(),
        value: None,
        destructive,
    };
    let board_menu = || {
        vec![
            item("Flash this board", "flash", false),
            item("", "", false), // divider
            item("Erase flash", "erase", true),
        ]
    };

    app.push_module_dock(
        "devices",
        Some("DEVICES".into()),
        Side::Left,
        vec![
            row("esp32s3", "/dev/ttyA", board_menu()),
            row("build", "build", Vec::new()), // a command row: no menu
        ],
    );

    // Rows in one dock differ: a device offers actions, a command offers
    // none. luvus cannot invent items for a row it does not understand, so
    // an undeclared menu opens nothing rather than an empty popup.
    app.open_dock_menu("devices", 1, 6, 6);
    assert!(app.dock_menu.is_none(), "row without a menu opens nothing");

    app.open_dock_menu("devices", 0, 6, 6);
    {
        let menu = app.dock_menu.as_ref().expect("declared menu opens");
        assert_eq!(menu.items.len(), 3);
        assert_eq!(menu.row_value.as_deref(), Some("/dev/ttyA"));
    }

    // A render fills the clickable rects.
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert_eq!(app.dock_menu.as_ref().unwrap().rects.len(), 3);

    // ── the property that matters (docs/52 §5) ──────────────────────────
    // A poller replaces the whole row list underneath the open menu.
    app.push_module_dock(
        "devices",
        None,
        Side::Left,
        vec![row("esp32c6", "/dev/ttyZ", board_menu())],
    );
    {
        let menu = app.dock_menu.as_ref().expect("a repaint doesn't close it");
        assert_eq!(menu.row_text, "esp32s3", "still the row that was clicked");
        assert_eq!(menu.row_value.as_deref(), Some("/dev/ttyA"));
        assert_eq!(menu.items[2].title, "Erase flash");
    }

    // A divider is inert: clicking it keeps the menu open.
    let d = app.dock_menu.as_ref().unwrap().rects[1];
    app.dock_menu_click(d.x + 1, d.y);
    assert!(
        app.dock_menu.is_some(),
        "a divider click keeps the menu open"
    );

    // Clicking a real item runs *that* item and closes the menu. No module
    // is installed in this test, so the invocation surfaces as a toast
    // naming the action it tried — which is the snapshotted `erase`, not
    // whatever the repainted row at index 0 would have given.
    let r = app.dock_menu.as_ref().unwrap().rects[2];
    app.dock_menu_click(r.x + 1, r.y);
    assert!(app.dock_menu.is_none(), "menu closed after an item click");
    let toast = app
        .toast
        .as_ref()
        .map(|(t, _)| t.clone())
        .unwrap_or_default();
    assert!(
        toast.contains("erase"),
        "ran the snapshotted action; toast was {toast:?}"
    );

    // Clicking outside dismisses without running anything.
    app.open_dock_menu("devices", 0, 6, 6);
    assert!(app.dock_menu.is_some());
    app.dock_menu_click(119, 39);
    assert!(app.dock_menu.is_none(), "a click outside dismisses");
}

/// A real right-click on a rendered module dock row reaches the dock menu
/// (docs/52) — and a row with no declared menu does **not** fall through to
/// the pane menu sitting underneath the sidebar.
#[test]
fn right_click_on_a_module_dock_row_opens_its_menu() {
    let _env = crate::persist::test_env("dock-menu-rclick");
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.push_module_dock(
        "devices",
        Some("DEVICES".into()),
        Side::Left,
        vec![
            DockRow {
                text: "esp32s3".into(),
                dot: Some("done".into()),
                tone: None,
                spans: Vec::new(),
                action: Some("select".into()),
                value: Some("/dev/ttyA".into()),
                menu: vec![DockRowMenuItem {
                    title: "Flash this board".into(),
                    action: "flash".into(),
                    value: None,
                    destructive: false,
                }],
            },
            DockRow {
                text: "build".into(),
                dot: None,
                tone: None,
                spans: Vec::new(),
                action: Some("build".into()),
                value: None,
                menu: Vec::new(),
            },
        ],
    );

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    let rect_for = |app: &App, i: usize| {
        app.module_dock_rects
            .iter()
            .find(|(d, r, _)| d == "devices" && *r == i)
            .map(|(_, _, rect)| *rect)
            .expect("dock row drew")
    };
    let rclick = |app: &mut App, rect: Rect| {
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Right),
            column: rect.x + 1,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        }));
    };

    let r0 = rect_for(&app, 0);
    rclick(&mut app, r0);
    let menu = app.dock_menu.as_ref().expect("right-click opened the menu");
    assert_eq!(menu.items[0].title, "Flash this board");
    assert_eq!(menu.row_value.as_deref(), Some("/dev/ttyA"));
    app.dock_menu = None;

    // The command row declares no menu: nothing opens, and crucially the
    // click does not leak through to the pane menu.
    let r1 = rect_for(&app, 1);
    rclick(&mut app, r1);
    assert!(app.dock_menu.is_none(), "no menu for an undeclared row");
    assert!(app.pane_menu.is_none(), "and no pane menu underneath it");
}

/// Moving a pane to another tab re-parents its id between layout trees — the
/// process/PTY survives (never through `close_pane`) — and if the source tab
/// empties it collapses, with focus following the pane.
#[test]
fn move_pane_to_tab_reparents_and_keeps_the_process() {
    let _env = crate::persist::test_env("pane-move");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    // Tab 0 holds pane `p`. A new tab 1 holds its own pane.
    let p = app.layout().focus;
    app.run_cmd(crate::app::keys::Cmd::NewTab);
    assert_eq!(app.ws().active_tab, 1, "new tab is active");
    let tab1_pane = app.layout().focus;
    assert_ne!(p, tab1_pane);
    app.workspaces[0].active_tab = 0; // back to the pane we'll move

    // The submenu offers tab #1 as a target.
    let targets = app.pane_move_targets(p);
    assert!(
        targets.iter().any(|(t, _)| *t == MoveTarget::Tab(1)),
        "tab 1 is a move target"
    );

    // Move `p` into tab 1. Tab 0 (now empty) is removed, so the target becomes
    // the only tab, holding both panes; the process is untouched.
    app.move_pane_to_tab(p, MoveTarget::Tab(1))
        .expect("valid destination tab");
    assert!(
        app.panes.contains_key(&p),
        "the pane's process survived the move"
    );
    assert_eq!(app.ws().tabs.len(), 1, "the emptied source tab collapsed");
    let leaves = app.ws().tabs[0].layout.leaves();
    assert!(
        leaves.contains(&p) && leaves.contains(&tab1_pane),
        "both panes now live in the target tab"
    );
    assert_eq!(app.ws().active_tab, 0, "focus followed the pane's new tab");
    assert_eq!(app.layout().focus, p, "the moved pane is focused");
}

/// End-to-end: right-click a pane, hover "Move to tab" so the submenu opens
/// and fills its tab rects, then click a tab row to move the pane there.
#[test]
fn move_to_tab_submenu_opens_on_hover_and_moves_on_click() {
    let _env = crate::persist::test_env("pane-move-menu");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let p = app.layout().focus;
    app.run_cmd(crate::app::keys::Cmd::NewTab); // tab 1
    app.workspaces[0].active_tab = 0;

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    app.open_pane_menu(p, 6, 6);
    app.hover = None;
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    // Hover the "Move to tab" row → next render opens the submenu.
    let mrect = app
        .pane_menu
        .as_ref()
        .unwrap()
        .items
        .iter()
        .find(|(it, _)| *it == PaneMenuItem::MoveToTab)
        .map(|(_, r)| *r)
        .expect("Move to tab row is present");
    app.hover = Some((mrect.x + 1, mrect.y));
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(app.pane_menu.as_ref().unwrap().move_open, "submenu opened");
    let tab_rects = app.pane_menu.as_ref().unwrap().tab_rects.clone();
    assert!(!tab_rects.is_empty(), "submenu listed tabs");

    // Click the tab #1 row → the pane moves and the menu closes.
    let (_, r) = tab_rects
        .iter()
        .find(|(tg, _)| *tg == MoveTarget::Tab(1))
        .expect("tab 1 offered");
    app.pane_menu_click(r.x + 1, r.y);
    assert!(app.pane_menu.is_none(), "menu closed after moving");
    assert!(app.panes.contains_key(&p), "pane survived");
    assert!(
        app.ws().tabs.iter().any(|t| t.layout.leaves().contains(&p)),
        "pane landed in a tab"
    );
}

#[test]
fn pane_move_validates_before_detaching_and_excludes_dashboards() {
    let _env = crate::persist::test_env("pane-move-validation");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let pane = app.layout().focus;
    let original = app.layout().leaves();

    assert_eq!(
        app.move_pane_to_tab(pane, MoveTarget::Tab(0)),
        Err(PaneMoveError::SameTab)
    );
    assert_eq!(
        app.move_pane_to_tab(pane, MoveTarget::Tab(99)),
        Err(PaneMoveError::TargetOutOfRange)
    );
    assert_eq!(
        app.move_pane_to_tab(pane, MoveTarget::NewTab),
        Err(PaneMoveError::NoChange)
    );
    assert_eq!(app.layout().leaves(), original, "failed moves are atomic");

    app.open_mission_control(0);
    app.workspaces[0].active_tab = 0;
    assert!(
        !app.pane_move_targets(pane)
            .iter()
            .any(|(target, _)| *target == MoveTarget::Tab(1)),
        "dashboard tabs are not offered as pane destinations"
    );
    assert_eq!(
        app.move_pane_to_tab(pane, MoveTarget::Tab(1)),
        Err(PaneMoveError::TargetNotPaneTab)
    );
    assert_eq!(
        app.layout().leaves(),
        original,
        "pane remains in its source tab"
    );
}

#[test]
fn tab_move_preserves_the_active_tab_identity() {
    let _env = crate::persist::test_env("tab-move");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.workspaces[0].tabs[0].name = Some("a".into());
    app.run_cmd(crate::app::keys::Cmd::NewTab);
    app.workspaces[0].tabs[1].name = Some("b".into());
    app.run_cmd(crate::app::keys::Cmd::NewTab);
    app.workspaces[0].tabs[2].name = Some("c".into());
    assert_eq!(app.ws().active_tab, 2);

    // Move A from first to last. C stays active and shifts from slot 3 to 2.
    assert_eq!(app.move_tab(0, 2), Ok(1));
    let names = app
        .ws()
        .tabs
        .iter()
        .map(|tab| tab.name.clone().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["b", "c", "a"]);
    assert_eq!(
        app.ws().tabs[app.ws().active_tab].name.as_deref(),
        Some("c")
    );

    // Move the active C to the first slot; focus follows that same tab.
    assert_eq!(app.move_tab(1, 0), Ok(0));
    let names = app
        .ws()
        .tabs
        .iter()
        .map(|tab| tab.name.clone().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["c", "b", "a"]);
    assert_eq!(app.ws().active_tab, 0);
    assert!(app.session_dirty);

    let before = names;
    assert_eq!(app.move_tab(0, 0), Err(TabMoveError::SamePosition));
    assert_eq!(app.move_tab(0, 9), Err(TabMoveError::PositionOutOfRange));
    let after = app
        .ws()
        .tabs
        .iter()
        .map(|tab| tab.name.clone().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(after, before, "failed tab moves leave the order untouched");
}

#[test]
fn tab_move_is_correct_for_every_source_destination_and_active_position() {
    let _env = crate::persist::test_env("tab-move-exhaustive");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let original = ["a", "b", "c", "d"];

    for active in 0..original.len() {
        for from in 0..original.len() {
            for to in 0..original.len() {
                if from == to {
                    continue;
                }
                app.workspaces[0].tabs = original
                    .iter()
                    .map(|name| {
                        let mut tab = Tab::panes(TileLayout::new(PaneId::alloc()));
                        tab.name = Some((*name).to_string());
                        tab
                    })
                    .collect();
                app.workspaces[0].active_tab = active;

                let active_name = original[active];
                let mut expected = original.to_vec();
                let moved = expected.remove(from);
                expected.insert(to, moved);

                let new_active = app.move_tab(from, to).expect("valid permutation");
                let actual = app
                    .ws()
                    .tabs
                    .iter()
                    .map(|tab| tab.name.as_deref().unwrap())
                    .collect::<Vec<_>>();
                assert_eq!(actual, expected, "active={active}, from={from}, to={to}");
                assert_eq!(
                    app.ws().tabs[new_active].name.as_deref(),
                    Some(active_name),
                    "active tab identity changed: active={active}, from={from}, to={to}"
                );
            }
        }
    }
}

#[test]
fn tab_context_menu_reorders_swaps_and_renames_its_exact_target() {
    let _env = crate::persist::test_env("tab-context-menu");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.workspaces[0].tabs = ["a", "b", "c"]
        .into_iter()
        .map(|name| {
            let mut tab = Tab::panes(TileLayout::new(PaneId::alloc()));
            tab.name = Some(name.to_string());
            tab
        })
        .collect();
    app.workspaces[0].active_tab = 2;

    app.open_tab_menu(1, 10, 2);
    assert_eq!(
        app.tab_menu_items(),
        [
            TabMenuItem::Rename,
            TabMenuItem::MoveLeft,
            TabMenuItem::MoveRight,
            TabMenuItem::SwapWith,
        ]
    );
    app.tab_menu_action(TabMenuItem::MoveLeft);
    let names = app
        .ws()
        .tabs
        .iter()
        .map(|tab| tab.name.as_deref().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["b", "a", "c"]);
    assert_eq!(app.ws().active_tab, 2, "active C stays active");

    // The open menu follows B by identity even if an API reorder occurs
    // before its action is clicked.
    app.open_tab_menu(0, 10, 2);
    app.move_tab(0, 2).unwrap();
    app.tab_menu_action(TabMenuItem::MoveLeft);
    let names = app
        .ws()
        .tabs
        .iter()
        .map(|tab| tab.name.as_deref().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["a", "b", "c"]);

    // Swap With resolves both snapshots after an intervening reorder,
    // then swaps those exact tabs rather than their old numeric positions.
    app.open_tab_menu(0, 10, 2);
    let target = app
        .tab_menu
        .as_ref()
        .unwrap()
        .swap_targets
        .iter()
        .find(|(_, label)| label == "c")
        .unwrap()
        .0
        .clone();
    app.tab_menu.as_mut().unwrap().swap_rects = vec![(target, Rect::new(20, 4, 8, 1))];
    app.move_tab(0, 1).unwrap();
    app.tab_menu_click(21, 4);
    let names = app
        .ws()
        .tabs
        .iter()
        .map(|tab| tab.name.as_deref().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["b", "c", "a"]);
    assert_eq!(app.ws().active_tab, 1, "active C follows its new position");

    app.open_tab_menu(1, 10, 2);
    app.tab_menu_action(TabMenuItem::Rename);
    let rename_target = app.tab_rename.as_ref().unwrap().target.clone();
    assert_eq!(app.resolve_tab_menu_target(&rename_target), Some((0, 1)));

    app.tab_menu = None;
    app.open_tab_menu(3, 10, 2); // the tab bar's `+` pseudo-index
    assert!(app.tab_menu.is_none());
}

#[test]
fn keyboard_resize_mode_enters_resizes_and_exits() {
    let _env = crate::persist::test_env("pane-resize-keys");
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.last_pane_area = Rect::new(0, 0, 120, 40);
    app.run_cmd(crate::app::keys::Cmd::SplitRight);
    let key = |code, m| AppEvent::Key(KeyEvent::new(code, m));

    // Ctrl+Space then `r` enters resize mode.
    app.handle_event(key(KeyCode::Char(' '), KeyModifiers::CONTROL));
    app.handle_event(key(KeyCode::Char('r'), KeyModifiers::NONE));
    assert_eq!(app.mode, Mode::Resize);

    let area = app.last_pane_area;
    let focus = app.layout().focus; // the new (right) pane
    let width = |app: &App| {
        app.layout()
            .panes(area)
            .into_iter()
            .find(|p| p.id == focus)
            .unwrap()
            .rect
            .width
    };
    let before = width(&app);
    // Left arrow grows the focused right pane (moves the divider left).
    app.handle_event(key(KeyCode::Left, KeyModifiers::NONE));
    assert!(width(&app) > before, "arrow resized the focused pane");

    // Esc leaves resize mode.
    app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.mode, Mode::Normal);
}

#[test]
fn prefix_arrow_previews_panes_until_enter_or_escape() {
    let _env = crate::persist::test_env("pane-navigation-keys");
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.last_pane_area = Rect::new(0, 0, 120, 40);
    let left = app.layout().focus;
    app.run_cmd(crate::app::keys::Cmd::SplitRight);
    let right = app.layout().focus;
    app.focus_pane_global(left);
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&left)
        .unwrap()
        .replace_input_sender_for_test(input_tx);
    let key = |code| AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE));

    app.handle_event(AppEvent::Key(app.prefix.key_event()));
    app.handle_event(key(KeyCode::Right));
    assert_eq!(app.mode, Mode::PaneNavigate);
    assert!(
        matches!(app.pane_navigation.unwrap().candidate, PaneNavigationTarget::Pane(id) if id == right)
    );
    assert_eq!(
        app.layout().focus,
        left,
        "preview did not change real focus"
    );

    app.handle_event(key(KeyCode::Left));
    assert!(
        matches!(app.pane_navigation.unwrap().candidate, PaneNavigationTarget::Pane(id) if id == left)
    );
    app.handle_event(key(KeyCode::Right));
    app.handle_event(key(KeyCode::Char('x')));
    assert!(
        matches!(app.pane_navigation.unwrap().candidate, PaneNavigationTarget::Pane(id) if id == right)
    );
    assert_eq!(app.layout().focus, left);
    assert!(
        input_rx.try_recv().is_err(),
        "navigation did not type into the original pane"
    );
    app.handle_event(key(KeyCode::Enter));
    assert_eq!(app.mode, Mode::Normal);
    assert!(app.pane_navigation.is_none());
    assert_eq!(app.layout().focus, right);

    app.handle_event(AppEvent::Key(app.prefix.key_event()));
    app.handle_event(key(KeyCode::Left));
    assert!(
        matches!(app.pane_navigation.unwrap().candidate, PaneNavigationTarget::Pane(id) if id == left)
    );
    app.handle_event(key(KeyCode::Esc));
    assert_eq!(app.mode, Mode::Normal);
    assert!(app.pane_navigation.is_none());
    assert_eq!(app.layout().focus, right, "Esc kept the original focus");
}

#[test]
fn pane_navigation_stays_in_current_tab_and_hjkl_remains_one_step() {
    let _env = crate::persist::test_env("pane-navigation-scope");
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.last_pane_area = Rect::new(0, 0, 120, 40);
    let left = app.layout().focus;
    let key = |code| AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE));
    app.handle_event(AppEvent::Key(app.prefix.key_event()));
    app.handle_event(key(KeyCode::Right));
    assert_eq!(app.mode, Mode::Normal);
    assert_eq!(app.layout().focus, left);
    app.run_cmd(crate::app::keys::Cmd::SplitRight);
    let right = app.layout().focus;
    app.focus_pane_global(left);

    app.handle_event(AppEvent::Key(app.prefix.key_event()));
    app.handle_event(key(KeyCode::Char('l')));
    assert_eq!(app.layout().focus, right);
    assert_eq!(app.mode, Mode::Normal);
    assert!(app.pane_navigation.is_none());

    app.focus_pane_global(left);
    app.zoomed = true;
    app.handle_event(AppEvent::Key(app.prefix.key_event()));
    app.handle_event(key(KeyCode::Right));
    assert_eq!(app.mode, Mode::Normal);
    assert_eq!(app.layout().focus, right);
    app.zoomed = false;

    app.handle_event(AppEvent::Key(app.prefix.key_event()));
    app.handle_event(key(KeyCode::Left));
    assert!(
        matches!(app.pane_navigation.unwrap().candidate, PaneNavigationTarget::Pane(id) if id == left)
    );
    app.new_tab();
    let new_tab_focus = app.layout().focus;
    app.handle_event(key(KeyCode::Enter));
    assert_eq!(app.mode, Mode::Normal);
    assert!(app.pane_navigation.is_none());
    assert_eq!(app.layout().focus, new_tab_focus);
}

#[test]
fn pane_navigation_includes_commander_and_restores_origin_on_escape() {
    let _env = crate::persist::test_env("pane-navigation-commander");
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    let pane = app.layout().focus;
    app.last_pane_area = Rect::new(0, 0, 100, 23);
    app.commander_area = Some(Rect::new(0, 23, 100, 5));
    app.open_commander();
    app.commander.as_mut().unwrap().focused = false;
    let key = |code| AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE));

    app.handle_event(AppEvent::Key(app.prefix.key_event()));
    app.handle_event(key(KeyCode::Down));
    assert_eq!(app.mode, Mode::PaneNavigate);
    assert_eq!(
        app.pane_navigation.unwrap().candidate,
        PaneNavigationTarget::Commander
    );
    assert_eq!(app.layout().focus, pane);
    assert!(!app.commander.as_ref().unwrap().focused);
    app.handle_event(key(KeyCode::Up));
    assert_eq!(
        app.pane_navigation.unwrap().candidate,
        PaneNavigationTarget::Pane(pane)
    );
    app.handle_event(key(KeyCode::Down));
    app.handle_event(key(KeyCode::Enter));
    assert_eq!(app.mode, Mode::Normal);
    assert!(app.commander.as_ref().unwrap().focused);
    assert_eq!(app.layout().focus, pane);

    app.handle_event(AppEvent::Key(app.prefix.key_event()));
    app.handle_event(key(KeyCode::Up));
    assert_eq!(
        app.pane_navigation.unwrap().candidate,
        PaneNavigationTarget::Pane(pane)
    );
    assert!(!app.commander.as_ref().unwrap().focused);
    app.handle_event(key(KeyCode::Esc));
    assert!(app.commander.as_ref().unwrap().focused);
    assert_eq!(app.layout().focus, pane);

    app.handle_event(AppEvent::Key(app.prefix.key_event()));
    app.handle_event(key(KeyCode::Up));
    app.handle_event(key(KeyCode::Enter));
    assert!(!app.commander.as_ref().unwrap().focused);
    assert_eq!(app.layout().focus, pane);
}

#[test]
fn pane_navigation_passes_the_first_mouse_event_to_its_target() {
    let _env = crate::persist::test_env("pane-navigation-mouse");
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    app.last_pane_area = Rect::new(0, 0, 100, 23);
    app.commander_area = Some(Rect::new(0, 23, 100, 5));
    app.workspaces_area = Rect::new(0, 0, 10, 10);
    app.open_commander();
    app.commander.as_mut().unwrap().focused = false;
    let enter_preview = |app: &mut App| {
        app.handle_event(AppEvent::Key(app.prefix.key_event()));
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Down,
            KeyModifiers::NONE,
        )));
        assert_eq!(app.mode, Mode::PaneNavigate);
    };
    let mouse = |kind, column, row| {
        AppEvent::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };

    enter_preview(&mut app);
    app.handle_event(mouse(MouseEventKind::Down(MouseButton::Left), 50, 25));
    assert_eq!(app.mode, Mode::Normal);
    assert!(app.commander.as_ref().unwrap().focused);

    app.commander.as_mut().unwrap().focused = false;
    enter_preview(&mut app);
    app.handle_event(mouse(MouseEventKind::ScrollDown, 1, 1));
    assert_eq!(app.mode, Mode::Normal);
    assert_eq!(app.workspaces_scroll, 1);
}

#[test]
fn tab_rename_sets_name_persists_and_excludes_dashboards() {
    let _env = crate::persist::test_env("tab-rename");
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let ch = |c| AppEvent::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    let code = |c| AppEvent::Key(KeyEvent::new(c, KeyModifiers::NONE));

    // Rename tab 0 → "build".
    app.open_tab_rename(0);
    assert!(app.tab_rename.is_some(), "rename modal opened");
    for c in "build".chars() {
        app.handle_event(ch(c));
    }
    app.handle_event(code(KeyCode::Enter));
    assert!(app.tab_rename.is_none(), "modal closed on Enter");
    assert_eq!(app.ws().tabs[0].name.as_deref(), Some("build"));

    // Persists across snapshot → restore.
    let json = serde_json::to_string(&persist::snapshot(&app)).unwrap();
    let snap: SessionSnapshot = serde_json::from_str(&json).unwrap();
    let (tx2, _rx2) = std::sync::mpsc::channel();
    let restored = App::from_snapshot(snap, tx2).unwrap();
    assert_eq!(restored.ws().tabs[0].name.as_deref(), Some("build"));

    // Clearing the name (empty on Enter) reverts to the number.
    app.open_tab_rename(0);
    for _ in 0.."build".len() {
        app.handle_event(code(KeyCode::Backspace));
    }
    app.handle_event(code(KeyCode::Enter));
    assert_eq!(app.ws().tabs[0].name, None, "empty name clears the label");

    // The orchestration board (a dashboard tab) cannot be renamed.
    app.run_cmd(crate::app::keys::Cmd::OpenBoard);
    let board_idx = app.ws().active_tab;
    assert!(app.ws().tabs[board_idx].is_orch());
    app.open_tab_rename(board_idx);
    assert!(app.tab_rename.is_none(), "dashboard tab is not renameable");
}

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

#[test]
fn workspace_open_focuses_existing_or_creates_new() {
    // `luvus` attaching from a new folder → `workspace.open` adds it; from a
    // folder that's already a workspace → it just focuses it (no duplicate).
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let initial = app.ws().cwd.clone();
    let n = app.workspaces.len();

    let open = |app: &mut App, path: &std::path::Path| {
        let (reply, _r) = mpsc::channel();
        app.handle_api(&ApiRequest {
            id: "1".into(),
            method: "workspace.open".into(),
            params: json!({ "path": path.display().to_string() }),
            reply,
        });
    };

    // Re-opening the initial folder just focuses it — no new workspace.
    open(&mut app, &initial);
    assert_eq!(app.workspaces.len(), n, "existing folder isn't duplicated");

    // Opening a different folder adds + focuses it.
    let other = std::env::temp_dir();
    open(&mut app, &other);
    assert_eq!(
        app.workspaces.len(),
        n + 1,
        "new folder becomes a workspace"
    );
    assert_eq!(app.ws().cwd, other, "the new workspace is focused");
}

#[test]
fn attach_open_does_not_steal_focus_from_the_active_workspace() {
    // The automatic attach-open (`focus: false`) must add the launch folder if
    // new, but never yank you off the workspace a restored session left you on.
    // This is the "reopen snaps back to the first workspace" bug.
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let first = app.ws().cwd.clone();
    // A second workspace, now the active one (like being on a non-first node).
    let other = std::env::temp_dir();
    let open = |app: &mut App, path: &std::path::Path, focus: bool| {
        let (reply, _r) = mpsc::channel();
        app.handle_api(&ApiRequest {
            id: "1".into(),
            method: "workspace.open".into(),
            params: json!({ "path": path.display().to_string(), "focus": focus }),
            reply,
        });
    };
    open(&mut app, &other, true);
    let active = app.active_ws;
    assert!(active > 0, "on a non-first workspace");

    // Attach-open of the launch (first) folder must NOT switch away from it.
    open(&mut app, &first, false);
    assert_eq!(
        app.active_ws, active,
        "focus:false kept the active workspace on reopen"
    );

    // Adding a previously unknown folder must preserve the same selection.
    // The already-open assertion above used to pass while this case still
    // activated the appended workspace unconditionally.
    let background = std::env::temp_dir().join(format!(
        "luvus-attach-open-background-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&background).unwrap();
    let selected_id = app.ws().id.clone();
    let before = app.workspaces.len();
    app.zoomed = true;
    open(&mut app, &background, false);
    assert_eq!(app.workspaces.len(), before + 1, "new folder is added");
    assert_eq!(
        app.ws().id,
        selected_id,
        "focus:false preserves selection when it creates a workspace"
    );
    assert!(
        app.zoomed,
        "focus:false preserves the selected workspace's zoom state"
    );
    assert!(app
        .workspaces
        .iter()
        .any(|workspace| crate::platform::same_path(&workspace.cwd, &background)));

    // Explicit open keeps the existing focus behavior for the same folder.
    open(&mut app, &background, true);
    assert!(crate::platform::same_path(&app.ws().cwd, &background));

    // An explicit open (focus:true) still focuses the folder.
    open(&mut app, &first, true);
    assert_eq!(app.ws().cwd, first, "explicit open still focuses");
    drop(app);
    let _ = std::fs::remove_dir_all(background);
}

#[test]
fn attach_open_does_not_restore_an_explicitly_closed_workspace() {
    let _env = crate::persist::test_env("closed-launch-workspace");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let launch_cwd = app.ws().cwd.clone();
    let other = std::env::temp_dir().join(format!(
        "luvus-closed-launch-workspace-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&other).unwrap();
    assert!(app.create_workspace_at(other.clone()));

    app.close_workspace(0);
    assert_eq!(app.workspaces.len(), 1);
    assert!(app.automatic_workspace_open_is_suppressed(&launch_cwd));
    assert!(
        app.persist_session_now,
        "an explicit removal is persisted without a debounce race"
    );

    let snapshot = crate::persist::snapshot(&app);
    drop(app);
    let (tx2, _rx2) = std::sync::mpsc::channel();
    let mut restored = App::from_snapshot(snapshot, tx2).expect("remaining workspace restores");

    let open = |app: &mut App, focus: bool| {
        let (reply, _r) = mpsc::channel();
        app.handle_api(&ApiRequest {
            id: "1".into(),
            method: "workspace.open".into(),
            params: json!({
                "path": launch_cwd.display().to_string(),
                "focus": focus,
            }),
            reply,
        });
    };

    open(&mut restored, false);
    assert_eq!(
        restored.workspaces.len(),
        1,
        "automatic attach does not resurrect the removed launch folder"
    );
    assert!(restored
        .workspaces
        .iter()
        .all(|workspace| !crate::platform::same_path(&workspace.cwd, &launch_cwd)));

    open(&mut restored, true);
    assert_eq!(restored.workspaces.len(), 2);
    assert!(crate::platform::same_path(&restored.ws().cwd, &launch_cwd));
    assert!(
        !restored.automatic_workspace_open_is_suppressed(&launch_cwd),
        "an explicit reopen clears the remembered removal"
    );

    drop(restored);
    let _ = std::fs::remove_dir_all(other);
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
fn fork_down_stacks_the_fork_below_and_the_menu_offers_both_directions() {
    let _env = crate::persist::test_env("fork-pane-down");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let src = app.layout().focus;
    {
        let st = app.status.get_mut(&src).unwrap();
        st.agent = "claude".into();
        st.agent_session = Some(AgentSession {
            agent: "claude".into(),
            session_id: "sess-down".into(),
        });
    }
    app.open_pane_menu(src, 1, 1);
    let items = app.pane_menu_items();
    assert!(
        items.contains(&PaneMenuItem::ForkPane),
        "Fork Right is offered"
    );
    assert!(
        items.contains(&PaneMenuItem::ForkPaneDown),
        "Fork Down is offered"
    );
    app.pane_menu_action(PaneMenuItem::ForkPaneDown);

    let fork = app.layout().focus;
    assert_ne!(fork, src, "the fork is focused");
    let area = Rect::new(0, 0, 120, 40);
    let rs = app.layout().pane_rect(area, src).unwrap();
    let rf = app.layout().pane_rect(area, fork).unwrap();
    assert_eq!(
        (rf.x, rf.width),
        (rs.x, rs.width),
        "the fork shares the column"
    );
    assert!(rf.y > rs.y, "the fork sits below its source");

    // The shortcut forks the focused pane downward too.
    app.layout_mut().focus = src;
    app.run_cmd(crate::app::keys::Cmd::ForkSessionDown);
    assert_eq!(app.layout().len(), 3, "Ctrl+Space F forks again");

    // A plain shell offers neither fork row.
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut plain = App::new(80, 24, tx).unwrap();
    let pane = plain.layout().focus;
    plain.open_pane_menu(pane, 1, 1);
    let items = plain.pane_menu_items();
    assert!(!items.contains(&PaneMenuItem::ForkPane));
    assert!(!items.contains(&PaneMenuItem::ForkPaneDown));
}

#[test]
fn move_menu_offers_beside_and_below_every_other_pane_in_the_workspace() {
    let _env = crate::persist::test_env("pane-move-next-to-menu");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let a = app.layout().focus;
    app.split(Axis::Col);
    let b = app.layout().focus;
    app.run_cmd(crate::app::keys::Cmd::NewTab);
    let c = app.layout().focus;
    app.workspaces[0].active_tab = 0;

    let targets = app.pane_move_targets(a);
    let label = |target: MoveTarget| {
        targets
            .iter()
            .find(|(t, _)| *t == target)
            .map(|(_, label)| label.clone())
    };
    let below_b = label(MoveTarget::NextTo {
        pane: b,
        axis: Axis::Row,
    })
    .expect("below b");
    assert!(below_b.starts_with("Below "), "{below_b}");
    assert!(below_b.contains(&b.0.to_string()), "{below_b}");
    assert!(label(MoveTarget::NextTo {
        pane: b,
        axis: Axis::Col
    })
    .is_some());
    let beside_c = label(MoveTarget::NextTo {
        pane: c,
        axis: Axis::Col,
    })
    .expect("beside c");
    assert!(
        beside_c.ends_with(" · #2"),
        "another tab's pane names its tab: {beside_c}"
    );
    assert!(
        label(MoveTarget::NextTo {
            pane: a,
            axis: Axis::Col
        })
        .is_none(),
        "a pane is never offered next to itself"
    );
    let first_pane_row = targets
        .iter()
        .position(|(t, _)| matches!(t, MoveTarget::NextTo { .. }))
        .unwrap();
    assert_eq!(
        targets[first_pane_row].0,
        MoveTarget::NextTo {
            pane: b,
            axis: Axis::Col
        },
        "panes in the current tab come first"
    );
}

#[test]
fn move_next_to_a_pane_in_another_tab_collapses_the_emptied_source_tab() {
    let _env = crate::persist::test_env("pane-move-next-to-tab");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let a = app.layout().focus;
    app.run_cmd(crate::app::keys::Cmd::NewTab);
    let b = app.layout().focus;
    app.run_cmd(crate::app::keys::Cmd::NewTab);
    let c = app.layout().focus;

    // `a` is alone in tab 0; moving it below `c` removes tab 0, so `c`'s tab
    // shifts from index 2 to 1.
    let moved = app
        .move_pane_to_tab(
            a,
            MoveTarget::NextTo {
                pane: c,
                axis: Axis::Row,
            },
        )
        .unwrap();
    assert_eq!(moved.tab, 1);
    assert_eq!(app.ws().tabs.len(), 2);
    assert_eq!(app.ws().active_tab, 1);
    assert!(app.ws().tabs[0].layout.contains(b));
    assert!(app.ws().tabs[1].layout.contains(a) && app.ws().tabs[1].layout.contains(c));
    assert_eq!(app.layout().focus, a);
    let area = Rect::new(0, 0, 120, 40);
    assert!(
        app.layout().pane_rect(area, a).unwrap().y > app.layout().pane_rect(area, c).unwrap().y
    );
    assert!(app.panes.contains_key(&a), "the moved pane keeps its PTY");

    assert_eq!(
        app.move_pane_to_tab(
            a,
            MoveTarget::NextTo {
                pane: a,
                axis: Axis::Col
            }
        ),
        Err(PaneMoveError::SamePane)
    );
    let before = app.ws().tabs[1].layout.leaves();
    assert_eq!(
        app.move_pane_to_tab(
            a,
            MoveTarget::NextTo {
                pane: PaneId(u32::MAX),
                axis: Axis::Col
            }
        ),
        Err(PaneMoveError::TargetPaneNotFound)
    );
    assert_eq!(
        app.workspaces[0].tabs[1].layout.leaves(),
        before,
        "failure is atomic"
    );
}

/// An app whose workspaces hold one tab per entry of `tabs`, each with one
/// pane, plus those panes grouped by workspace.
fn app_with_workspaces(tabs: &[usize]) -> (App, Vec<Vec<PaneId>>) {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let mut panes = Vec::new();
    for (index, count) in tabs.iter().enumerate() {
        if index > 0 {
            let root = crate::persist::config_dir().join(format!("project-{index}"));
            std::fs::create_dir_all(&root).unwrap();
            assert!(app.create_workspace_at(root));
        }
        let mut own = vec![app.layout().focus];
        for _ in 1..*count {
            app.run_cmd(crate::app::keys::Cmd::NewTab);
            own.push(app.layout().focus);
        }
        panes.push(own);
    }
    (app, panes)
}

#[test]
fn moving_a_pane_to_another_workspace_keeps_the_source_view_and_the_process() {
    let _env = crate::persist::test_env("pane-move-workspace");
    let (mut app, panes) = app_with_workspaces(&[3, 1]);
    let moved = panes[0][0];
    let runtime = app.panes[&moved].terminal_runtime().unwrap().terminal_id;
    let cwd = app.panes[&moved].cwd.clone();
    app.workspaces[0].tabs[0].name = Some("server".into());
    let tab_id = app.workspaces[0].tabs[0].id.clone();
    // The source shows its last tab, which the removed first tab shifts.
    app.workspaces[0].active_tab = 2;
    app.active_ws = 1;
    let destination = app.workspaces[1].id.clone();

    let result = app
        .move_pane_to_tab(
            moved,
            MoveTarget::Workspace {
                id: destination.clone(),
                tab: None,
            },
        )
        .unwrap();

    assert_eq!((result.workspace, result.tab), (1, 1));
    assert_eq!(app.workspaces.len(), 2);
    assert_eq!(app.workspaces[0].tabs.len(), 2);
    assert_eq!(app.workspaces[0].active_tab, 1);
    assert_eq!(
        app.workspaces[0].tabs[1].layout.focus, panes[0][2],
        "the source workspace still shows the same tab"
    );
    let tab = &app.workspaces[1].tabs[1];
    assert_eq!(tab.layout.leaves(), vec![moved]);
    assert_eq!(tab.name.as_deref(), Some("server"), "the tab name travels");
    assert_eq!(tab.id, tab_id, "and so does its public ID");
    assert_eq!((app.active_ws, app.layout().focus), (1, moved));
    assert_eq!(
        app.panes[&moved].terminal_runtime().unwrap().terminal_id,
        runtime,
        "the process was not restarted"
    );
    assert_eq!(app.panes[&moved].cwd, cwd);

    // Focus history leads back to the pane the user was on.
    app.focus_history_back();
    assert_eq!(app.layout().focus, panes[1][0]);

    // Beside a pane and into an existing tab, back in the first workspace.
    let result = app
        .move_pane_to_tab(
            moved,
            MoveTarget::NextTo {
                pane: panes[0][1],
                axis: Axis::Row,
            },
        )
        .unwrap();
    assert_eq!((result.workspace, result.tab), (0, 0));
    assert_eq!(
        app.workspaces[0].tabs[0].layout.leaves(),
        vec![panes[0][1], moved]
    );
    let result = app
        .move_pane_to_tab(
            moved,
            MoveTarget::Workspace {
                id: destination,
                tab: Some(0),
            },
        )
        .unwrap();
    assert_eq!((result.workspace, result.tab), (1, 0));
    assert_eq!(
        app.workspaces[1].tabs[0].layout.leaves(),
        vec![panes[1][0], moved]
    );
    assert_eq!(app.workspaces[0].tabs[0].layout.leaves(), vec![panes[0][1]]);
}

#[test]
fn moving_the_last_pane_out_closes_its_workspace() {
    let _env = crate::persist::test_env("pane-move-last");
    // The emptied workspace is before, then after, the destination.
    for (source, destination, expected) in [(0, 2, 1), (2, 0, 0)] {
        let (mut app, panes) = app_with_workspaces(&[1, 1, 1]);
        let moved = panes[source][0];
        let root = app.workspaces[source].cwd.clone();
        let floor = crate::ipc::api::current_sequence(&app.events);
        let target = app.workspaces[destination].id.clone();
        let kept = app.workspaces[1].id.clone();

        let result = app
            .move_pane_to_tab(
                moved,
                MoveTarget::Workspace {
                    id: target.clone(),
                    tab: None,
                },
            )
            .unwrap();

        assert_eq!((result.workspace, result.tab), (expected, 1));
        assert_eq!(app.workspaces.len(), 2);
        assert!(app.workspaces.iter().any(|ws| ws.id == kept));
        assert_eq!(app.workspaces[expected].id, target);
        assert_eq!((app.active_ws, app.layout().focus), (expected, moved));
        assert!(app.panes.contains_key(&moved));
        assert!(
            !app.automatic_workspace_open_is_suppressed(&root),
            "a move is not a request to keep the folder closed"
        );
        let events = crate::ipc::api::replayed_events_after(&app.events, floor)
            .into_iter()
            .filter(|event| event["event"] == "workspace.closed" || event["event"] == "pane.moved")
            .map(|event| (event["event"].clone(), event["data"].clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            events,
            vec![
                (
                    "workspace.closed".into(),
                    serde_json::json!({"workspace": source.to_string()})
                ),
                (
                    "pane.moved".into(),
                    serde_json::json!({
                        "pane": moved.0.to_string(),
                        "workspace": expected.to_string(),
                        "tab": "2",
                    })
                ),
            ]
        );
    }
}

#[test]
fn a_workspace_left_with_a_dashboard_stays_open() {
    let _env = crate::persist::test_env("pane-move-dashboard");
    let (mut app, panes) = app_with_workspaces(&[1, 1]);
    app.open_mission_control(0);
    let (source, target) = (app.workspaces[0].id.clone(), app.workspaces[1].id.clone());

    let result = app
        .move_pane_to_tab(
            panes[0][0],
            MoveTarget::Workspace {
                id: target,
                tab: None,
            },
        )
        .unwrap();

    assert_eq!((result.workspace, result.tab), (1, 1));
    assert_eq!(app.workspaces.len(), 2);
    assert_eq!(app.workspaces[0].id, source);
    assert_eq!(app.workspaces[0].tabs.len(), 1);
    assert_eq!(app.workspaces[0].active_tab, 0);
    assert!(!app.workspaces[0].tabs[0].is_renameable());
}

#[test]
fn a_workspace_move_is_refused_before_anything_changes() {
    let _env = crate::persist::test_env("pane-move-workspace-refused");
    let (mut app, panes) = app_with_workspaces(&[1, 1]);
    let pane = panes[0][0];
    app.open_mission_control(1);
    let id = app.workspaces[1].id.clone();
    let target = |id: &str, tab| MoveTarget::Workspace { id: id.into(), tab };
    for (target, error) in [
        (target("gone", None), PaneMoveError::WorkspaceNotFound),
        (target(&id, Some(1)), PaneMoveError::TargetNotPaneTab),
        (target(&id, Some(9)), PaneMoveError::TargetOutOfRange),
        (target(&app.workspaces[0].id, None), PaneMoveError::NoChange),
    ] {
        assert_eq!(app.move_pane_to_tab(pane, target), Err(error));
        assert_eq!(app.workspaces[0].tabs[0].layout.leaves(), vec![pane]);
    }

    let identity = crate::platform::directory_identity(&app.workspaces[1].cwd).unwrap();
    app.worktree_deletes_inflight.insert(
        "remove".into(),
        PendingWorktreeDelete::capture(app.workspaces[1].cwd.clone(), identity).unwrap(),
    );
    assert_eq!(
        app.move_pane_to_tab(pane, target(&id, None)),
        Err(PaneMoveError::WorkspaceDeleting)
    );
    app.active_ws = 0;
    assert!(
        app.pane_move_targets(pane).is_empty(),
        "a workspace being deleted is not offered"
    );
    assert_eq!(app.workspaces.len(), 2);
}

/// The menu keeps working when workspaces change while it is open.
#[test]
fn move_menu_sends_a_pane_to_the_workspace_it_names() {
    let _env = crate::persist::test_env("pane-move-workspace-menu");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let (mut app, panes) = app_with_workspaces(&[1, 1, 1]);
    let pane = panes[0][0];
    app.active_ws = 0;
    app.workspaces[1].name = "api".into();
    app.workspaces[2].name = "web".into();
    let web = app.workspaces[2].id.clone();
    let labels = |app: &App| {
        app.pane_move_targets(pane)
            .into_iter()
            .map(|(_, label)| label)
            .collect::<Vec<_>>()
    };
    assert_eq!(labels(&app), ["New Tab in api", "New Tab in web"]);
    app.workspaces[2].name = "api".into();
    let folder = crate::persist::config_dir();
    let folder = folder.file_name().unwrap().to_string_lossy();
    assert_eq!(
        labels(&app),
        [
            format!("New Tab in api ({folder})"),
            format!("New Tab in api ({folder})")
        ],
        "equal names show their parent folder"
    );
    app.workspaces[2].name = "web".into();

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    app.open_pane_menu(pane, 6, 6);
    app.pane_menu.as_mut().unwrap().move_open = true;
    app.hover = None;
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let row = app
        .pane_menu
        .as_ref()
        .unwrap()
        .tab_rects
        .iter()
        .find(|(target, _)| matches!(target, MoveTarget::Workspace { id, .. } if *id == web))
        .map(|(_, rect)| *rect)
        .expect("the other workspace is listed");
    // `api` closes while the menu is open, so `web` is now at its index.
    app.close_workspace(1);
    app.pane_menu_click(row.x + 1, row.y);

    assert!(app.pane_menu.is_none());
    assert_eq!(app.workspaces.len(), 1, "the emptied source closed");
    assert_eq!(app.ws().id, web);
    assert_eq!(app.layout().leaves(), vec![pane]);
}

#[test]
fn fork_pane_splits_a_fork_capable_agent() {
    let _env = crate::persist::test_env("fork-pane");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let src = app.layout().focus;
    let before = app.layout().len();

    // A plain pane can't fork: no agent, no session.
    assert!(!app.fork_pane(src), "non-agent pane does not fork");
    assert_eq!(app.layout().len(), before);

    // Mark it as a live Claude pane with a known session id (as the hook
    // would), then fork: a new pane splits in beside it, source untouched.
    {
        let st = app.status.get_mut(&src).unwrap();
        st.agent = "claude".into();
        st.agent_session = Some(AgentSession {
            agent: "claude".into(),
            session_id: "sess-abc".into(),
        });
    }
    assert!(app.fork_pane(src), "fork-capable agent forks");
    assert_eq!(app.layout().len(), before + 1, "a fork pane was spawned");
    // Both the source and the new fork pane are present in the same tab.
    let leaves = app.layout().leaves();
    assert!(leaves.contains(&src), "source pane survives the fork");
    assert_eq!(leaves.len(), before + 1);
    // The focused (new) pane is tagged as the same agent.
    let new = app.layout().focus;
    assert_ne!(new, src);
    assert_eq!(app.status.get(&new).unwrap().agent, "claude");
}

#[test]
fn fork_pane_splits_a_grok_session() {
    let _env = crate::persist::test_env("fork-pane-grok");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let src = app.layout().focus;
    {
        let st = app.status.get_mut(&src).unwrap();
        st.agent = "grok".into();
        st.agent_session = Some(AgentSession {
            agent: "grok".into(),
            session_id: "sess-grok".into(),
        });
    }
    assert!(app.fork_pane(src), "grok sessions fork natively");
    let new = app.layout().focus;
    assert_ne!(new, src);
    assert_eq!(app.status.get(&new).unwrap().agent, "grok");
    assert_eq!(
        app.status
            .get(&src)
            .unwrap()
            .agent_session
            .as_ref()
            .unwrap()
            .session_id,
        "sess-grok"
    );
}

#[test]
fn fork_from_mission_control_uses_the_agents_real_tab() {
    let _env = crate::persist::test_env("fork-pane-mission");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let source = app.layout().focus;
    {
        let status = app.status.get_mut(&source).unwrap();
        status.agent = "claude".into();
        status.agent_session = Some(AgentSession {
            agent: "claude".into(),
            session_id: "sess-mission-fork".into(),
        });
    }

    app.open_mission_control(0);
    assert!(app.active_is_mission());
    assert!(app.fork_pane(source), "Mission Control can fork its row");
    assert!(
        !app.active_is_mission(),
        "focus follows the fork's real tab"
    );
    let leaves = app.layout().leaves();
    assert_eq!(leaves.len(), 2);
    assert!(leaves.contains(&source));
    assert_ne!(app.layout().focus, source, "the fork is focused");
}

#[test]
fn codex_pane_menu_offers_and_runs_native_fork() {
    let _env = crate::persist::test_env("fork-codex-pane-menu");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let src = app.layout().focus;
    let before = app.layout().len();
    {
        let st = app.status.get_mut(&src).unwrap();
        st.agent = "codex".into();
        st.agent_session = Some(AgentSession {
            agent: "codex".into(),
            session_id: "019c1234-abcd-7890-abcd-ef0123456789".into(),
        });
    }

    app.open_pane_menu(src, 1, 1);
    assert!(
        app.pane_menu_items().contains(&PaneMenuItem::ForkPane),
        "right-click menu exposes fork for Codex"
    );
    app.pane_menu_action(PaneMenuItem::ForkPane);

    assert_eq!(app.layout().len(), before + 1, "Codex fork opens a pane");
    let fork = app.layout().focus;
    assert_ne!(fork, src);
    assert_eq!(app.status.get(&fork).unwrap().agent, "codex");
}

#[test]
fn codex_pane_menu_hides_fork_without_an_exact_session() {
    let _env = crate::persist::test_env("fork-codex-menu-unbound");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.status.get_mut(&pane).unwrap().agent = "codex".into();

    app.open_pane_menu(pane, 1, 1);

    assert!(
        !app.pane_menu_items().contains(&PaneMenuItem::ForkPane),
        "Codex needs the exact session bound to this pane before Fork is offered"
    );
}

#[test]
fn sidebar_lists_scroll() {
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    for _ in 0..9 {
        app.new_workspace(); // 10 workspaces — more than fit in a short sidebar
    }
    app.active_ws = 0;
    app.last_active_ws_shown = 0;

    let mut term = Terminal::new(TestBackend::new(80, 18)).unwrap();
    let mut draw = |app: &mut App| {
        term.draw(|f| crate::ui::render(f, app))
            .map(|_| ())
            .unwrap()
    };
    draw(&mut app);
    assert!(
        app.workspaces_area.height > 0,
        "the workspaces list was measured"
    );
    assert_eq!(app.workspaces_scroll, 0);

    let na = app.workspaces_area;
    let wheel = |app: &mut App, kind| {
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind,
            column: na.x + 2,
            row: na.y + 1,
            modifiers: KeyModifiers::NONE,
        }))
    };
    // Wheel down over the WORKSPACES list → it scrolls.
    assert!(wheel(&mut app, MouseEventKind::ScrollDown));
    assert!(wheel(&mut app, MouseEventKind::ScrollDown));
    draw(&mut app);
    assert_eq!(
        app.workspaces_scroll, 2,
        "wheel scrolled the workspaces list down"
    );
    // Wheel up past the top → clamps at 0.
    for _ in 0..5 {
        wheel(&mut app, MouseEventKind::ScrollUp);
    }
    draw(&mut app);
    assert_eq!(app.workspaces_scroll, 0, "scroll clamps at the top");
    // Selecting an off-screen workspace auto-reveals it.
    app.active_ws = 9;
    draw(&mut app);
    assert!(
        app.workspaces_scroll > 0,
        "the active workspace was scrolled into view"
    );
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
    let row = app.session_rects.iter().find(|(i, _)| *i == 1).unwrap().1;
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
    let items = &app.agent_menu.as_ref().unwrap().items;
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
    let close = app.agent_menu.as_ref().unwrap().items[1].1;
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

#[test]
fn settings_modal_interactions() {
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    // Isolate config I/O to a temp dir so this is deterministic.
    let _env = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = std::env::temp_dir().join(format!("luvus-settings-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::env::set_var("LUVUS_HOME", &tmp);

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();

    assert!(app.settings.is_none());
    app.open_settings();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert_eq!(app.settings_tab_rects.len(), 7, "seven tabs");
    assert!(
        !app.settings_ctl_rects.is_empty(),
        "the opening tab lists controls"
    );
    // Settings opens on General (the first tab); step to Theme for the
    // live-preview assertions below.
    assert_eq!(
        app.settings.as_ref().unwrap().tab,
        crate::app::SettingsTab::General
    );
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Tab,
        KeyModifiers::NONE,
    )));
    assert_eq!(
        app.settings.as_ref().unwrap().tab,
        crate::app::SettingsTab::Theme
    );
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(text.contains("Settings") && text.contains("Theme") && text.contains("Agents"));

    // Moving the selection down live-applies the next theme.
    assert_eq!(app.config.theme, "quattro-rally");
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Down,
        KeyModifiers::NONE,
    )));
    assert_eq!(app.config.theme, crate::ui::theme::THEMES[1]); // next after noir

    let click = |app: &mut App, x, y| {
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }));
    };
    // Click the Layout tab, then toggle "Pane titles". Its index is derived
    // from `layout_rows()` rather than hardcoded, so inserting a row above it
    // (e.g. Scrollback) can't silently point this test at the wrong control.
    let layout = app
        .settings_tab_rects
        .iter()
        .find(|(t, _)| *t == SettingsTab::Layout)
        .unwrap()
        .1;
    click(&mut app, layout.x + 1, layout.y);
    assert_eq!(app.settings.as_ref().unwrap().tab, SettingsTab::Layout);
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let before = app.config.layout.show_titles;
    let titles_idx = app
        .layout_rows()
        .iter()
        .position(|r| matches!(r, LayoutRow::PaneTitles))
        .expect("the Layout tab has a Pane titles row");
    let row = app
        .settings_ctl_rects
        .iter()
        .find(|(i, _)| *i == titles_idx)
        .unwrap()
        .1;
    click(&mut app, row.x + 2, row.y);
    assert_ne!(
        app.config.layout.show_titles, before,
        "click toggles pane titles"
    );

    // Esc closes.
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Esc,
        KeyModifiers::NONE,
    )));
    assert!(app.settings.is_none());

    std::env::remove_var("LUVUS_HOME");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn ui_renders_in_the_selected_language() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let text = |term: &Terminal<TestBackend>| -> String {
        term.backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    };

    // English baseline shows the English sidebar header.
    app.catalog = crate::i18n::by_code("en");
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(text(&term).contains("WORKSPACES"), "EN header");

    // A Latin language swaps the header text (ESPACIOS = WORKSPACES, contiguous).
    app.catalog = crate::i18n::by_code("es");
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let es = text(&term);
    assert!(es.contains("ESPACIOS"), "translated header appears");
    assert!(!es.contains("WORKSPACES"), "English header replaced");

    // CJK renders too (`工` = first char of the zh header). A wide char's
    // trailing cell is a space, so we check the lead glyph, not the pair.
    app.catalog = crate::i18n::by_code("zh");
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(text(&term).contains('工'), "CJK header renders");
}

#[test]
fn modals_render_in_the_selected_language() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.catalog = crate::i18n::by_code("es");
    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let text = |term: &Terminal<TestBackend>| -> String {
        term.backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    };

    // The menu button (sidebar) is translated.
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(text(&term).contains("Menú"), "menu button translated");

    // The folder picker ("open new workspace" modal) is translated.
    app.open_folder_picker();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(
        text(&term).contains("Abrir esta carpeta"),
        "picker rows translated"
    );
    assert!(
        text(&term).contains("Abrir espacio"),
        "picker title translated"
    );
    app.close_folder_picker();

    // The cheat sheet grows with the command registry. Verify the translated
    // close label on whichever scroll page contains it, not just page one.
    app.help_open = true;
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let mut translated = text(&term).contains("Cerrar panel");
    for scroll in 1..=app.help_scroll_max {
        if translated {
            break;
        }
        app.help_scroll = scroll;
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        translated = text(&term).contains("Cerrar panel");
    }
    assert!(translated, "cheat-sheet command labels translated");
}

#[test]
fn settings_modal_widens_to_fit_wide_language_tabs() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    // Japanese tab labels (CJK, width-2) are wider than the old 74-col cap.
    app.catalog = crate::i18n::by_code("ja");
    app.open_settings();
    // A terminal with room: the modal must grow so all 7 tabs render (the
    // Language tab was previously clipped off the right edge).
    let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let modal = app.settings_modal_rect.expect("settings modal is rendered");
    assert_eq!(modal.height, 28, "the taller modal uses the available room");
    assert!(modal.width <= 120 && modal.right() <= 120);
    assert_eq!(
        app.settings_tab_rects.len(),
        7,
        "all 7 tabs render (none clipped)"
    );
    assert!(
        app.settings_tab_rects
            .iter()
            .any(|(t, _)| *t == SettingsTab::Language),
        "the Language tab is present"
    );

    // Small terminals still clamp the enlarged modal to the viewport.
    let mut narrow = Terminal::new(TestBackend::new(32, 12)).unwrap();
    narrow.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let modal = app.settings_modal_rect.expect("narrow settings modal");
    assert!(modal.width <= 32 && modal.height <= 12);
    assert!(modal.right() <= 32 && modal.bottom() <= 12);
}

#[test]
fn settings_language_tab_swaps_catalog_and_persists() {
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let _env = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = std::env::temp_dir().join(format!("luvus-lang-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::env::set_var("LUVUS_HOME", &tmp);

    let (tx, _rx) = std::sync::mpsc::channel();
    // Wide enough that all 8 tabs render (Language is the last one).
    let mut app = App::new(120, 24, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(120, 24)).unwrap();
    app.open_settings();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert_eq!(app.config.language, "en");

    // Click the Language tab.
    let lang = app
        .settings_tab_rects
        .iter()
        .find(|(t, _)| *t == SettingsTab::Language)
        .unwrap()
        .1;
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: lang.x + 1,
        row: lang.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(app.settings.as_ref().unwrap().tab, SettingsTab::Language);
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    // Moving the selection picks the next language — applied live + persisted.
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Down,
        KeyModifiers::NONE,
    )));
    assert_ne!(
        app.config.language, "en",
        "a non-default language is selected"
    );
    assert_eq!(
        app.catalog.workspaces,
        crate::i18n::by_code(&app.config.language).workspaces,
        "catalog swapped live"
    );
    app.flush_config_for_test(&_rx);
    assert_eq!(
        crate::config::load().language,
        app.config.language,
        "persisted to config.json"
    );

    std::env::remove_var("LUVUS_HOME");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn arrow_keys_focus_panes_and_rebinding_works() {
    let _env = crate::persist::test_env("arrow-keys");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.last_pane_area = Rect::new(0, 0, 80, 24);

    // Split right (Ctrl+Space v) → focus moves to the new right pane.
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('v', KeyModifiers::NONE));
    let right = app.layout().focus;
    // Prefix + ← previews the left pane; Enter commits focus.
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Left,
        KeyModifiers::NONE,
    )));
    assert_eq!(app.mode, Mode::PaneNavigate);
    assert_eq!(app.layout().focus, right, "preview preserves real focus");
    let PaneNavigationTarget::Pane(left) = app.pane_navigation.unwrap().candidate else {
        panic!("left arrow previews a pane");
    };
    assert_ne!(left, right);
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert_ne!(
        app.layout().focus,
        right,
        "Enter focused the previewed left pane"
    );

    // Rebind "New tab" from `c` to `t` through Settings → Keys.
    app.open_settings();
    app.handle_event(key('4', KeyModifiers::NONE)); // Keys tab (Theme/Layout/Notify/Keys)
    assert_eq!(app.settings.as_ref().unwrap().tab, SettingsTab::Keys);
    let idx = Cmd::ALL.iter().position(|c| *c == Cmd::NewTab).unwrap();
    if let Some(ui) = app.settings.as_mut() {
        ui.cursor = idx + crate::app::KEYS_HEADER_ROWS;
    }
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    ))); // capture
    assert!(app.settings.as_ref().unwrap().capturing);
    app.handle_event(key('t', KeyModifiers::NONE)); // bind to `t`
    assert!(!app.settings.as_ref().unwrap().capturing);
    assert_eq!(app.key_for(Cmd::NewTab), "t");
    app.close_settings();

    // `t` now makes a tab; the old `c` no longer does.
    let tabs = app.ws().tabs.len();
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('t', KeyModifiers::NONE));
    assert_eq!(app.ws().tabs.len(), tabs + 1, "rebound key works");
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('c', KeyModifiers::NONE));
    assert_eq!(app.ws().tabs.len(), tabs + 1, "old default freed");
}

#[test]
fn settings_slider_arrows_step_both_ways() {
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let _env = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = std::env::temp_dir().join(format!("luvus-slider-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::env::set_var("LUVUS_HOME", &tmp);

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    app.open_settings(); // General
    for _ in 0..2 {
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Tab,
            KeyModifiers::NONE,
        ))); // General → Theme → Layout
    }
    assert_eq!(
        app.settings.as_ref().unwrap().tab,
        crate::app::SettingsTab::Layout
    );
    let sidebar_width_row = app
        .layout_rows()
        .iter()
        .position(|row| matches!(row, crate::app::settings::LayoutRow::SidebarWidth))
        .expect("the Layout tab has a Left sidebar width row");
    app.settings.as_mut().unwrap().cursor = sidebar_width_row;
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let left = app
        .settings_arrow_rects
        .iter()
        .find(|(row, d, _)| *row == sidebar_width_row && *d < 0)
        .unwrap()
        .2;
    let right = app
        .settings_arrow_rects
        .iter()
        .find(|(row, d, _)| *row == sidebar_width_row && *d > 0)
        .unwrap()
        .2;
    let click = |app: &mut App, r: Rect| {
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x,
            row: r.y,
            modifiers: KeyModifiers::NONE,
        }));
    };
    let start = app.sidebars.left.width;
    click(&mut app, left);
    assert!(
        app.sidebars.left.width < start,
        "left arrow decreases width"
    );
    let low = app.sidebars.left.width;
    click(&mut app, right);
    assert!(app.sidebars.left.width > low, "right arrow increases width");

    std::env::remove_var("LUVUS_HOME");
    let _ = std::fs::remove_dir_all(&tmp);
}

// The pane context menu keeps the running-command overlay available. The
// command comes from the OS, not the screen, because an agent's own UI can
// elide characters before they ever reach luvus.
#[test]
fn pane_menu_shows_the_real_running_command() {
    use ratatui::{backend::TestBackend, Terminal};
    let _env = crate::persist::test_env("cmd-inspect");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    // Split first so this continues to exercise the same live child process
    // setup as the pane-title regression tests.
    app.split(Axis::Col);
    let id = app.layout().focus;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(!remaining.is_zero(), "the split pane never became ready");
        match rx.recv_timeout(remaining) {
            Ok(AppEvent::PtyReady { id: ready, .. }) if ready == id => break,
            Ok(AppEvent::PtyExit(exited)) if exited == id => {
                panic!("the split pane exited before becoming ready")
            }
            Ok(_) => {}
            Err(error) => panic!("the split pane never became ready: {error}"),
        }
    }
    // The right-click menu action remains the explicit path to inspection.
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert!(app.cmd_inspect.is_none());
    app.open_pane_menu(id, 1, 1);
    assert!(
        app.pane_menu_items().contains(&PaneMenuItem::RunningCmd),
        "the pane menu offers running-command inspection"
    );
    app.pane_menu_action(PaneMenuItem::RunningCmd);
    let c = app.cmd_inspect.as_ref().expect("the overlay opened");
    assert_eq!(c.pane, id);
    // The pane's own shell is the root of the tree, with its real argv.
    assert!(
        c.procs.first().is_some_and(|p| p.depth == 0),
        "the pane's shell is the root: {:?}",
        c.procs
    );
    // It renders, and any key dismisses it.
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    app.handle_event(key('q', KeyModifiers::NONE));
    assert!(app.cmd_inspect.is_none(), "any key closes the overlay");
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

// docs/29: config with no `sidebars` migrates to today's default layout.
#[test]
fn sidebars_migrate_from_legacy_width() {
    let cfg = crate::config::Config {
        sidebars: None,
        sidebar_width: 30,
        ..Default::default()
    };
    let s = cfg.sidebars();
    assert!(s.left.visible);
    assert_eq!(s.left.width, 30, "migration carries the legacy width");
    assert_eq!(s.left.docks, vec!["workspaces", "agents"]);
    assert!(!s.right.visible);
    assert!(s.right.docks.is_empty());
}

// docs/29 DOCK-3/4: move a built-in dock across sides, then push + retire a
// module dock — the layout and cache track it.
#[test]
fn docks_move_and_module_dock_lifecycle() {
    let _env = crate::persist::test_env("docks");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    assert_eq!(
        app.sidebars.left.docks,
        vec![DockKind::Workspaces, DockKind::Agents]
    );
    assert!(app.sidebars.right.docks.is_empty());

    // Move Agents to the right sidebar (as the settings tab does).
    app.move_dock(&DockKind::Agents, Side::Right);
    assert_eq!(app.sidebars.left.docks, vec![DockKind::Workspaces]);
    assert_eq!(app.sidebars.right.docks, vec![DockKind::Agents]);
    assert!(
        app.config.sidebars.is_some(),
        "the move persisted to config"
    );

    // A module pushes a dock: it caches + auto-mounts on the requested side.
    let k = DockKind::Module("mod:status".into());
    app.push_module_dock(
        "mod:status",
        Some("Status".into()),
        Side::Right,
        vec![DockRow {
            text: "build ok".into(),
            dot: Some("done".into()),
            tone: None,
            spans: Vec::new(),
            action: None,
            value: None,
            menu: Vec::new(),
        }],
    );
    assert_eq!(app.sidebars.side_of(&k), Some(Side::Right));
    assert_eq!(app.dock_label(&k), "Status");

    // Retiring the module removes its dock + cache.
    app.remove_module_docks(&["mod:status".into()]);
    assert_eq!(app.sidebars.side_of(&k), None);
    assert!(!app.module_docks.contains_key("mod:status"));
}

// docs/29: a sidebar holds at most MAX_DOCKS_PER_SIDE docks. A move onto a
// full side is rejected (the dock keeps its spot), and an over-full config is
// truncated to "off" on load.
#[test]
fn sidebar_dock_cap_is_enforced() {
    let _env = crate::persist::test_env("dock-cap");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    // Fill the left side to the cap: workspaces, agents, files.
    assert!(app.move_dock(&DockKind::Files, Side::Left));
    assert_eq!(app.sidebars.left.docks.len(), MAX_DOCKS_PER_SIDE);

    // A module dock now can't auto-mount onto the full left side — it stays off.
    let m = DockKind::Module("mod:x".into());
    app.push_module_dock("mod:x", None, Side::Left, Vec::new());
    assert_eq!(app.sidebars.side_of(&m), None, "no room → dock stays off");

    // Put it on the right, then try to move it onto the full left: rejected,
    // and it keeps its right-hand spot.
    assert!(app.move_dock(&m, Side::Right));
    assert!(
        !app.move_dock(&m, Side::Left),
        "moving onto a full side is rejected"
    );
    assert_eq!(
        app.sidebars.side_of(&m),
        Some(Side::Right),
        "the rejected dock keeps its original side"
    );
    assert_eq!(app.sidebars.left.docks.len(), MAX_DOCKS_PER_SIDE);

    // A config with more than the cap on one side truncates the overflow off.
    let cfg = crate::config::SidebarsConfig {
        left: crate::config::SideConfig {
            visible: true,
            width: 26,
            docks: vec![
                "workspaces".into(),
                "agents".into(),
                "files".into(),
                "mod:y".into(),
            ],
            dock_weights: Vec::new(),
        },
        right: crate::config::SideConfig {
            visible: false,
            width: 26,
            docks: Vec::new(),
            dock_weights: Vec::new(),
        },
        files_side: None,
    };
    let sidebars = Sidebars::from_config(&cfg);
    assert_eq!(
        sidebars.left.docks.len(),
        MAX_DOCKS_PER_SIDE,
        "load truncates the over-cap side"
    );
    assert!(
        !sidebars.left.has(&DockKind::Module("mod:y".into())),
        "the overflow dock is dropped to off"
    );
}

// Regression the cap could introduce: cycling (Enter) a dock whose next side is
// full must skip to the next state, not get stuck. Left dock + full Right → Off.
#[test]
fn dock_cycle_skips_a_full_side() {
    use crate::app::settings::{LayoutRow, SettingsTab, SettingsUi};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let _env = crate::persist::test_env("dock-cycle");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    // Left = [workspaces]; Right = [agents, files, mod:a] (full).
    app.move_dock(&DockKind::Agents, Side::Right);
    app.move_dock(&DockKind::Files, Side::Right);
    app.push_module_dock("mod:a", None, Side::Right, Vec::new());
    assert_eq!(app.sidebars.right.docks.len(), MAX_DOCKS_PER_SIDE);
    assert_eq!(app.sidebars.left.docks, vec![DockKind::Workspaces]);

    // Put the cursor on the Workspaces dock row and press Enter (cycle).
    let idx = app
        .layout_rows()
        .iter()
        .position(|r| matches!(r, LayoutRow::Dock(k) if *k == DockKind::Workspaces))
        .unwrap();
    app.settings = Some(SettingsUi {
        tab: SettingsTab::Layout,
        cursor: idx,
        prefix_candidate: None,
        list_scroll: 0,
        capturing: false,
    });
    app.handle_settings_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    // Right was full, so the cycle skipped it and went straight to off — the
    // dock is not stuck on the left.
    assert_eq!(
        app.sidebars.side_of(&DockKind::Workspaces),
        None,
        "a Left dock cycles to off when the Right side is full"
    );
}

// docs/29 DOCK-2: with a dock on the right sidebar, it draws on the right and
// the panes still keep at least 24 columns.
#[test]
fn right_sidebar_draws_and_guards_panes() {
    use ratatui::{backend::TestBackend, Terminal};
    let _env = crate::persist::test_env("rsb");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.move_dock(&DockKind::Agents, Side::Right);
    app.sidebars.right.visible = true;

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    assert!(
        app.agents_area.x > 60,
        "agents dock drawn on the right half"
    );
    assert!(
        app.last_pane_area.width >= 24,
        "panes keep at least 24 columns"
    );
}

// docs/54 MC-1: Mission Control opens as a dashboard tab, lists the node's
// live agents, renders them, and Enter jumps back to the agent's pane.
#[test]
/// Every dashboard must survive a hostile terminal. Mission Control lays its
/// rows out in fixed-width columns, which is exactly the shape that panics on
/// a subtract-overflow when the pane is narrower than the columns assume — so
/// render each dashboard, and a file view, from tiny up to wide.
fn dashboards_render_at_extreme_sizes() {
    use ratatui::{backend::TestBackend, Terminal};
    let _env = crate::persist::test_env("dash-sizes");
    for (w, h) in [
        (20u16, 6u16),
        (24, 8),
        (40, 10),
        (60, 5),
        (80, 24),
        (200, 60),
    ] {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(w.max(20), h.max(5), tx).unwrap();
        let focus = app.layout().focus;
        if let Some(st) = app.status.get_mut(&focus) {
            st.agent = "claude".into();
        }

        app.open_mission_control(0);
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        app.open_orch_board();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        // …and with a sidebar hidden, which changes every width downstream.
        app.sidebars.left.visible = false;
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        app.sidebars.right.visible = false;
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    }
}

#[test]
fn mission_control_lists_agents_and_jumps() {
    use crate::mission::MissionRow;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{backend::TestBackend, Terminal};
    let _env = crate::persist::test_env("mission");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let agent_pane = app.layout().focus;
    let agent_tab = app.ws().active_tab;
    app.status.get_mut(&agent_pane).unwrap().agent = "claude".into();

    // Open Mission Control for the node (the right-click menu action).
    app.open_mission_control(0);
    assert!(app.active_is_mission(), "the mission tab is focused");
    assert_ne!(
        app.ws().active_tab,
        agent_tab,
        "it opened as a new dashboard tab"
    );

    // It lists the live agent.
    let rows = app.build_mission_rows();
    assert_eq!(rows.len(), 1, "one agent row");
    assert_eq!(rows[0].agent, "claude");
    assert_eq!(rows[0].row, MissionRow::Live(agent_pane));

    // It renders with the title and the agent visible.
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let buf = term.backend().buffer();
    let text: String = (0..buf.area.height)
        .flat_map(|r| {
            (0..buf.area.width).map(move |c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
        })
        .collect();
    assert!(
        text.contains("Mission Control"),
        "the dashboard title shows"
    );
    assert!(text.contains("BETA"), "the dashboard beta badge shows");
    assert!(text.contains("claude"), "the agent row shows");

    // ⏎ jumps back to the agent's pane (leaving the dashboard).
    app.handle_mission_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!app.active_is_mission(), "jumped off the dashboard");
    assert_eq!(app.ws().active_tab, agent_tab, "landed on the agent's tab");
    assert_eq!(app.layout().focus, agent_pane, "focused the agent's pane");
}

#[test]
fn mission_usage_refresh_is_demand_driven() {
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("mission-demand-refresh");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let normal_tab = app.ws().active_tab;
    app.open_mission_control(0);
    let mission_tab = app.ws().active_tab;
    assert!(
        app.mission_usage_requested.is_some(),
        "opening requests one refresh"
    );

    app.sync_mission_usage_visibility();
    app.mission_usage_requested = None; // simulate the worker consuming it
    app.sync_mission_usage_visibility();
    assert!(
        app.mission_usage_requested.is_none(),
        "remaining on Mission Control does not poll"
    );

    app.handle_mission_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(
        app.mission_usage_requested.is_some(),
        "r requests a refresh"
    );

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let refresh = app
        .mission_refresh_rect
        .expect("wide dashboard exposes refresh button");
    app.mission_usage_requested = None;
    app.handle_event(crate::event::AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: refresh.x,
        row: refresh.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(
        app.mission_usage_requested.is_some(),
        "click requests a refresh"
    );

    app.mission_usage_requested = None;
    app.focus_tab(normal_tab).unwrap();
    app.sync_mission_usage_visibility();
    app.focus_tab(mission_tab).unwrap();
    app.sync_mission_usage_visibility();
    assert!(
        app.mission_usage_requested.is_some(),
        "returning to Mission Control requests one fresh snapshot"
    );
}

#[test]
fn scoped_mission_usage_refresh_preserves_other_workspace_cache_entries() {
    let _env = crate::persist::test_env("mission-scoped-cache");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let first = crate::mission::UsageKey::new("codex", "first");
    let second = crate::mission::UsageKey::new("claude", "second");
    let first_cwd = app.workspaces[0].cwd.clone();
    let second_cwd = crate::persist::config_dir().join("second-workspace");
    app.workspaces.push(Workspace {
        id: crate::ids::public_id("workspace"),
        name: "second".into(),
        cwd: second_cwd.clone(),
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![Tab::panes(TileLayout::new(PaneId::alloc()))],
        active_tab: 0,
        pinned: false,
    });
    app.resumable.extend([
        crate::agent::SessionInfo {
            agent: first.agent.clone(),
            session_id: first.session_id.clone(),
            cwd: first_cwd,
            updated: std::time::SystemTime::now(),
        },
        crate::agent::SessionInfo {
            agent: second.agent.clone(),
            session_id: second.session_id.clone(),
            cwd: second_cwd,
            updated: std::time::SystemTime::now(),
        },
    ]);
    let original = std::time::SystemTime::UNIX_EPOCH;
    let refreshed = original + std::time::Duration::from_secs(1);
    app.agent_usage.insert(
        first.clone(),
        crate::mission::AgentUsage {
            tokens_in: 1,
            ..Default::default()
        },
    );
    app.agent_usage.insert(
        second.clone(),
        crate::mission::AgentUsage {
            tokens_in: 2,
            ..Default::default()
        },
    );
    app.usage_mtimes.insert(first.clone(), original);
    app.usage_mtimes.insert(second.clone(), original);

    app.handle_event(crate::event::AppEvent::UsageScanned {
        request: crate::mission::MissionUsageRequest {
            id: 0,
            scope: crate::mission::MissionScope::Workspace,
            workspace: 0,
            workspace_id: None,
        },
        scanned: vec![first.clone()],
        usage: [(
            first.clone(),
            crate::mission::AgentUsage {
                tokens_in: 3,
                ..Default::default()
            },
        )]
        .into(),
        mtimes: [(first.clone(), refreshed)].into(),
        report_owned: Vec::new(),
    });
    assert_eq!(app.agent_usage[&first].tokens_in, 3);
    assert_eq!(app.agent_usage[&second].tokens_in, 2);
    assert_eq!(app.usage_mtimes[&second], original);
    let rows = app.build_mission_rows_for(crate::mission::MissionScope::All, 0);
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .any(|row| row.usage.as_ref().is_some_and(|usage| usage.tokens_in == 2)));

    app.handle_event(crate::event::AppEvent::UsageScanned {
        request: crate::mission::MissionUsageRequest {
            id: 0,
            scope: crate::mission::MissionScope::All,
            workspace: 0,
            workspace_id: None,
        },
        scanned: vec![first.clone()],
        usage: [(first.clone(), app.agent_usage[&first].clone())].into(),
        mtimes: [(first.clone(), refreshed)].into(),
        report_owned: Vec::new(),
    });
    assert!(app.agent_usage.contains_key(&first));
    assert!(!app.agent_usage.contains_key(&second));
    assert!(!app.usage_mtimes.contains_key(&second));
}

#[test]
fn all_workspace_mission_scope_ignores_a_stale_anchor() {
    let _env = crate::persist::test_env("mission-all-stale-anchor");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let pane = app.layout().focus;
    app.status.get_mut(&pane).unwrap().agent = "codex".into();

    assert_eq!(
        app.build_mission_rows_for(crate::mission::MissionScope::All, usize::MAX)
            .len(),
        1
    );
    app.request_mission_usage_refresh_for(crate::mission::MissionScope::All, usize::MAX);
    assert_eq!(
        app.mission_usage_requested,
        Some(crate::mission::MissionUsageRequest {
            id: 1,
            scope: crate::mission::MissionScope::All,
            workspace: usize::MAX,
            workspace_id: None,
        })
    );
}

#[test]
fn mission_usage_refreshes_when_switching_between_workspace_dashboards() {
    let _env = crate::persist::test_env("mission-workspace-refresh");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let second = PaneId::alloc();
    app.workspaces.push(Workspace {
        id: crate::ids::public_id("workspace"),
        name: "beta".into(),
        cwd: PathBuf::from("/tmp/luvus-mission-beta"),
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![Tab::panes(TileLayout::new(second))],
        active_tab: 0,
        pinned: false,
    });

    app.open_mission_control(0);
    app.open_mission_control(1);
    app.sync_mission_usage_visibility();
    app.mission_usage_requested = None;

    app.active_ws = 0;
    app.sync_mission_usage_visibility();

    assert!(
        app.mission_usage_requested.is_some(),
        "switching directly to another workspace dashboard requests fresh usage"
    );
}

#[test]
fn mission_control_scope_tabs_include_every_workspace_without_row_clicks() {
    use crate::mission::{MissionRow, MissionScope};
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("mission-scope");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let first = app.layout().focus;
    app.workspaces[0].name = "alpha".into();
    app.status.get_mut(&first).unwrap().agent = "claude".into();

    let second = PaneId::alloc();
    let mut second_status = PaneStatus::new("codex".into());
    second_status.agent_session = Some(AgentSession {
        agent: "codex".into(),
        session_id: "beta-session".into(),
    });
    app.status.insert(second, second_status);
    app.workspaces.push(Workspace {
        id: crate::ids::public_id("workspace"),
        name: "beta".into(),
        cwd: PathBuf::from("/tmp/luvus-mission-beta"),
        branch: None,
        git_ahead_behind: None,
        worktree: None,
        tabs: vec![Tab::panes(TileLayout::new(second))],
        active_tab: 0,
        pinned: false,
    });

    app.open_mission_control(0);
    assert_eq!(app.mission_scope, MissionScope::Workspace);
    assert_eq!(app.build_mission_rows().len(), 1, "current workspace only");

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let all = app
        .mission_scope_rects
        .iter()
        .find(|(scope, _)| *scope == MissionScope::All)
        .expect("all-workspaces scope tab is rendered")
        .1;
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: all.x + 1,
        row: all.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(app.mission_scope, MissionScope::All);
    let rows = app.build_mission_rows();
    assert_eq!(rows.len(), 2, "both workspaces contribute agents");
    assert!(rows.iter().any(|row| {
        row.row == MissionRow::Live(second) && row.location.starts_with("beta · t1")
    }));

    app.handle_mission_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(
        app.mission_scope,
        MissionScope::Workspace,
        "Tab provides a keyboard equivalent"
    );
}

// docs/54 MC-2/MC-4: live rows carry cached usage (tokens/cost/context), and
// the node's resumable on-disk sessions appear as their own rows.
#[test]
fn mission_control_shows_usage_and_resumables() {
    use crate::mission::{AgentUsage, MissionRow};
    let _env = crate::persist::test_env("mission-usage");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let pane = app.layout().focus;
    let node_cwd = app.ws().cwd.clone();
    {
        let s = app.status.get_mut(&pane).unwrap();
        s.agent = "claude".into();
        s.agent_session = Some(AgentSession {
            agent: "claude".into(),
            session_id: "live-1".into(),
        });
    }
    // Seed the usage cache (what the async scan produces), keyed by agent and
    // session id.
    app.agent_usage.insert(
        crate::mission::UsageKey::new("claude", "live-1"),
        AgentUsage {
            model: "claude-opus-4-8".into(),
            tokens_in: 4000,
            tokens_out: 1200,
            cache: 300,
            context: Some(0.9),
            cost: Some(0.12),
        },
    );
    // A resumable session in the same node, with historical usage.
    app.resumable = vec![crate::agent::SessionInfo {
        agent: "claude".into(),
        session_id: "resume-1".into(),
        cwd: node_cwd,
        updated: std::time::SystemTime::now(),
    }];
    app.agent_usage.insert(
        crate::mission::UsageKey::new("claude", "resume-1"),
        AgentUsage {
            model: "claude-sonnet-4".into(),
            tokens_in: 1000,
            tokens_out: 200,
            cache: 0,
            context: Some(0.3),
            cost: Some(0.02),
        },
    );
    app.open_mission_control(0);
    let rows = app.build_mission_rows();

    let live = rows
        .iter()
        .find(|r| matches!(r.row, MissionRow::Live(_)))
        .expect("a live row");
    assert_eq!(
        live.usage.as_ref().and_then(|u| u.cost),
        Some(0.12),
        "the live row carries its cached cost"
    );
    let res = rows
        .iter()
        .find(|r| matches!(r.row, MissionRow::Session(_)))
        .expect("a resumable row");
    assert!(res.resumable, "flagged resumable");
    assert_eq!(res.agent, "claude");
    assert_eq!(
        res.usage.as_ref().and_then(|u| u.cost),
        Some(0.02),
        "the resumable row carries its historical cost"
    );

    // Render the dashboard and confirm the full command deck draws: agent
    // sessions, selected agent, status summary, and model-spend telemetry.
    {
        use ratatui::{backend::TestBackend, Terminal};
        let mut term = Terminal::new(TestBackend::new(140, 30)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let text: String = (0..buf.area.height)
            .flat_map(|r| {
                (0..buf.area.width)
                    .map(move |c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
            })
            .collect();
        assert!(text.contains("AGENT SESSIONS"), "the agent panel draws");
        assert!(text.contains("LOCATION"), "the table location header draws");
        assert!(text.contains("TOKENS"), "the table usage header draws");
        assert!(
            text.contains("SELECTED AGENT"),
            "the selected-agent panel draws"
        );
        assert!(
            text.contains("COST BY MODEL"),
            "the model-spend panel draws"
        );
        assert!(text.contains("AGENT STATUS"), "the state panel draws");
        assert!(text.contains('█'), "a telemetry bar draws");
    }

    let wide_second_row = app
        .mission_row_rects
        .iter()
        .find_map(|(index, rect)| (*index == 1).then_some(*rect))
        .expect("wide dashboard exposes the second session row");
    app.handle_event(crate::event::AppEvent::Mouse(
        ratatui::crossterm::event::MouseEvent {
            kind: ratatui::crossterm::event::MouseEventKind::Down(
                ratatui::crossterm::event::MouseButton::Left,
            ),
            column: wide_second_row.x.saturating_add(1),
            row: wide_second_row.y,
            modifiers: KeyModifiers::NONE,
        },
    ));
    assert_eq!(app.mission_cursor, 1, "wide row click selects the session");
    app.mission_cursor = 0;

    // A narrow terminal falls back to a full-width, single-column agent list.
    {
        use ratatui::{backend::TestBackend, Terminal};
        let mut term = Terminal::new(TestBackend::new(60, 18)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let text: String = (0..buf.area.height)
            .flat_map(|r| {
                (0..buf.area.width)
                    .map(move |c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
            })
            .collect();
        assert!(text.contains("AGENT SESSIONS"), "compact agent panel draws");
    }

    // A plain click selects the exact rendered row without activating it.
    // Enter remains the explicit open/resume action.
    let active_tab = app.ws().active_tab;
    app.mission_cursor = 0;
    let second_row = app
        .mission_row_rects
        .iter()
        .find_map(|(index, rect)| (*index == 1).then_some(*rect))
        .expect("second visible session row has a hit target");
    app.handle_event(crate::event::AppEvent::Mouse(
        ratatui::crossterm::event::MouseEvent {
            kind: ratatui::crossterm::event::MouseEventKind::Down(
                ratatui::crossterm::event::MouseButton::Left,
            ),
            column: second_row.x.saturating_add(1),
            row: second_row.y,
            modifiers: KeyModifiers::NONE,
        },
    ));
    assert!(app.active_is_mission(), "click stays in Mission Control");
    assert_eq!(
        app.ws().active_tab,
        active_tab,
        "click does not open a pane"
    );
    assert_eq!(app.mission_cursor, 1, "click selects the rendered row");

    // The detail overlay opens on `o` and closes on esc. (`render` publishes
    // `mission_rows`, so it's set now.)
    app.handle_mission_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE));
    assert!(app.mission_detail.is_some(), "detail overlay opened");
    app.handle_mission_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.mission_detail.is_none(), "detail overlay closed");
}

// docs/54: a blocked agent shows what it's waiting on, and the inline answer
// input captures typing (including keys that are otherwise row shortcuts).
#[test]
fn mission_control_blocked_hint_and_answer_input() {
    use crate::ui::theme::State;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let _env = crate::persist::test_env("mission-answer");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let pane = app.layout().focus;
    {
        let s = app.status.get_mut(&pane).unwrap();
        s.agent = "claude".into();
        s.state = State::Blocked;
        s.blocked_hint = Some("Do you want to proceed? (y/n)".into());
    }
    app.open_mission_control(0);
    app.mission_rows = app.build_mission_rows();
    assert_eq!(
        app.mission_rows[0].blocked_hint.as_deref(),
        Some("Do you want to proceed? (y/n)"),
        "the row carries the blocking prompt"
    );

    // Render the tab with both overlays open + a budget set (exercises the
    // blocked-hint row, the detail modal, the answer input, and the header).
    {
        use ratatui::{backend::TestBackend, Terminal};
        app.config.mission_budget = Some(1.0);
        app.mission_detail = Some(0);
        app.mission_answer = Some("hi".into());
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        app.mission_detail = None;
        app.mission_answer = None;
    }

    let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
    // `a` opens the inline answer input.
    app.mission_cursor = 0;
    app.handle_mission_key(key(KeyCode::Char('a')));
    assert_eq!(
        app.mission_answer.as_deref(),
        Some(""),
        "answer input opened"
    );
    // While answering, ordinary shortcut keys are typed, not acted on: `q`
    // types a q rather than closing the tab.
    app.handle_mission_key(key(KeyCode::Char('q')));
    app.handle_mission_key(key(KeyCode::Char('!')));
    assert_eq!(app.mission_answer.as_deref(), Some("q!"));
    assert!(app.active_is_mission(), "still on the mission tab");
    // Enter sends it and closes the input.
    app.handle_mission_key(key(KeyCode::Enter));
    assert!(app.mission_answer.is_none(), "answer sent, input closed");

    // `x` closes the selected live agent's pane.
    app.mission_rows = app.build_mission_rows();
    app.handle_mission_key(key(KeyCode::Char('x')));
    assert!(!app.panes.contains_key(&pane), "x closed the agent's pane");
}

// The Shell picker is Windows-only (control row 5 doesn't exist elsewhere).
#[cfg(windows)]
#[test]
fn settings_shell_choice_cycles_and_persists() {
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let _env = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = std::env::temp_dir().join(format!("luvus-shell-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::env::set_var("LUVUS_HOME", &tmp);

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    app.open_settings();
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char('2'),
        KeyModifiers::NONE,
    ))); // Layout
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    assert_eq!(app.config.shell, "default");
    // The Shell row (control index 5) cycles forward on click.
    let row = app
        .settings_ctl_rects
        .iter()
        .find(|(i, _)| *i == 5)
        .unwrap()
        .1;
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: row.x + 2,
        row: row.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_ne!(
        app.config.shell, "default",
        "clicking the Shell row cycles it"
    );
    // …and the choice is persisted.
    assert_eq!(crate::config::load().shell, app.config.shell);

    std::env::remove_var("LUVUS_HOME");
    let _ = std::fs::remove_dir_all(&tmp);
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

// Keyboard scroll mode: Shift+↑ enters, plain keys navigate the scrollback
// (numbers jump, j/k lines), and `q`/`0` return to live + exit — no prefix.
#[test]
fn scroll_mode_navigates_and_exits() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    // Give the focused pane real scrollback history.
    if let Some(p) = app.panes.get(&id) {
        if let Ok(mut e) = p.engine.lock() {
            for i in 0..200 {
                e.advance(format!("line {i}\r\n").as_bytes());
            }
        }
    }
    let off = |app: &App| app.panes.get(&id).unwrap().scroll_state().0;
    let plain = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    let send = |app: &mut App, k: KeyEvent| {
        app.handle_event(AppEvent::Key(k));
    };

    assert!(app.scroll_pane.is_none());
    // Shift+↑ enters scroll mode and scrolls up — no Ctrl+Space needed.
    send(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
    assert_eq!(app.scroll_pane, Some(id), "Shift+Up enters scroll mode");
    assert!(off(&app) > 0, "and scrolls up into history");

    // `1` jumps to the oldest, `9` near the newest.
    send(&mut app, plain('1'));
    let top = off(&app);
    assert!(top > 3, "1 jumps to the top of history: {top}");
    send(&mut app, plain('9'));
    assert!(off(&app) < top, "9 is nearer the live bottom");

    // `k`/`j` move one line.
    let before = off(&app);
    send(&mut app, plain('k'));
    assert_eq!(off(&app), before + 1, "k scrolls up a line");
    send(&mut app, plain('j'));
    assert_eq!(off(&app), before, "j scrolls down a line");

    // `q` returns to live and leaves the mode.
    send(&mut app, plain('q'));
    assert!(app.scroll_pane.is_none(), "q exits scroll mode");
    assert_eq!(off(&app), 0, "and snaps back to live");

    // `0` also returns to live and exits.
    send(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
    assert_eq!(app.scroll_pane, Some(id));
    send(&mut app, plain('0'));
    assert!(app.scroll_pane.is_none(), "0 returns to live and exits");
    assert_eq!(off(&app), 0);
}

#[test]
fn keyboard_copy_mode_yanks_history_and_cancel_restores_its_viewport() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    // The live shell reader keeps its original engine, away from this fixture.
    let (response_tx, _response_rx) = std::sync::mpsc::channel();
    app.panes.get_mut(&id).unwrap().engine = std::sync::Arc::new(std::sync::Mutex::new(
        crate::terminal::vt::alacritty::AlacrittyEngine::new(
            80,
            24,
            response_tx,
            crate::config::SCROLLBACK_BYTES_DEFAULT,
        ),
    ));
    if let Some(pane) = app.panes.get(&id) {
        if let Ok(mut engine) = pane.engine.lock() {
            for i in 0..80 {
                engine.advance(format!("line {i}\r\n").as_bytes());
            }
        }
    }
    let send = |app: &mut App, code, modifiers| {
        app.handle_event(AppEvent::Key(KeyEvent::new(code, modifiers)));
    };
    let offset = |app: &App| app.panes.get(&id).unwrap().scroll_state().0;

    send(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
    send(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    assert!(
        app.copy_mode.is_some(),
        "the default prefix then y enters keyboard copy mode"
    );
    send(&mut app, KeyCode::Char('g'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('v'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('l'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    assert_eq!(app.pending_clipboard.as_deref(), Some("li"));
    assert!(app.copy_mode.is_none(), "y exits copy mode");
    assert_eq!(offset(&app), 0, "copy returns to live output");

    app.panes.get(&id).unwrap().scroll(8);
    let saved = offset(&app);
    send(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
    send(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('q'), KeyModifiers::NONE);
    assert!(app.copy_mode.is_none(), "q cancels copy mode");
    assert_eq!(offset(&app), saved, "cancel restores the prior viewport");
}

#[test]
fn keyboard_copy_mode_navigates_and_yanks_wide_cells() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(40, 8, tx).unwrap();
    let pane = app.layout().focus;
    app.panes
        .get(&pane)
        .expect("pane")
        .engine
        .lock()
        .expect("engine")
        .advance("\x1b[H\x1b[2J你好，hello.".as_bytes());
    let mut target_row = None;
    app.panes
        .get(&pane)
        .expect("pane")
        .for_each_retained_row(&mut |row, _, _, text| {
            if text == "你好，hello." {
                target_row = Some(row);
            }
        });
    let row = target_row.expect("fixture row");
    app.copy_mode = Some(CopyMode {
        pane,
        anchor: (row, 0),
        cursor: (row, 0),
        saved_scroll: 0,
        pending_count: 0,
    });

    for _ in 0..3 {
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char('l'),
            KeyModifiers::NONE,
        )));
    }
    assert_eq!(app.copy_mode.expect("copy mode").cursor, (row, 3));
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char('y'),
        KeyModifiers::NONE,
    )));

    assert_eq!(app.pending_clipboard.as_deref(), Some("你好"));
}

#[test]
fn keyboard_copy_word_navigation_uses_visual_columns() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(40, 8, tx).unwrap();
    let pane = app.layout().focus;
    app.panes
        .get(&pane)
        .expect("pane")
        .engine
        .lock()
        .expect("engine")
        .advance("\x1b[H\x1b[2J你好 world".as_bytes());
    let mut target_row = None;
    app.panes
        .get(&pane)
        .expect("pane")
        .for_each_retained_row(&mut |row, _, _, text| {
            if text == "你好 world" {
                target_row = Some(row);
            }
        });
    let row = target_row.expect("fixture row");
    app.copy_mode = Some(CopyMode {
        pane,
        anchor: (row, 0),
        cursor: (row, 0),
        saved_scroll: 0,
        pending_count: 0,
    });

    let send = |app: &mut App, character| {
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char(character),
            KeyModifiers::NONE,
        )));
    };
    send(&mut app, 'w');
    assert_eq!(app.copy_mode.expect("copy mode").cursor, (row, 5));
    send(&mut app, 'B');
    assert_eq!(app.copy_mode.expect("copy mode").cursor, (row, 0));
    send(&mut app, '$');
    assert_eq!(app.copy_mode.expect("copy mode").cursor, (row, 9));
}

/// Copy mode's reference block in Settings -> Keys and its key handler have
/// to stay in step, and nothing else notices when they drift apart. The
/// parity test only counts rows against descriptions, so dropping a row
/// together with its eight translations keeps it quiet, and the clipping
/// test walks whatever rows happen to exist. That pairing is how copy mode
/// shipped without a `g / G` row while scroll mode carried one all along.
///
/// Each case names a motion family, the key that leads it, and the change
/// that proves the handler still answers. Aliases stay out on purpose: `f`,
/// `Home`, `End`, the page keys, and the ctrl variants all work without
/// rows of their own, because the panel is a curated subset whose key
/// column has a width budget to respect.
#[test]
fn every_copy_mode_motion_family_has_a_reference_row_and_a_live_handler() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[derive(Clone, Copy)]
    enum Proves {
        Row,
        Column,
        Count,
        Anchor,
        Exit,
    }

    let cases = [
        ("hjkl", KeyCode::Char('j'), KeyModifiers::NONE, Proves::Row),
        (
            "w / e / B",
            KeyCode::Char('w'),
            KeyModifiers::NONE,
            Proves::Column,
        ),
        (
            "Space / b",
            KeyCode::Char(' '),
            KeyModifiers::NONE,
            Proves::Row,
        ),
        (
            "^D / ^U",
            KeyCode::Char('d'),
            KeyModifiers::CONTROL,
            Proves::Row,
        ),
        ("g / G", KeyCode::Char('G'), KeyModifiers::NONE, Proves::Row),
        (
            "1\u{2013}9",
            KeyCode::Char('3'),
            KeyModifiers::NONE,
            Proves::Count,
        ),
        ("v", KeyCode::Char('v'), KeyModifiers::NONE, Proves::Anchor),
        ("y", KeyCode::Enter, KeyModifiers::NONE, Proves::Exit),
        ("q", KeyCode::Esc, KeyModifiers::NONE, Proves::Exit),
    ];

    let rows = crate::i18n::settings::KEY_REFERENCE_KEYS[2];
    let _env = crate::persist::test_env("copy-mode-families");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(40, 8, tx).unwrap();
    let pane = app.layout().focus;
    if let Some(p) = app.panes.get(&pane) {
        if let Ok(mut engine) = p.engine.lock() {
            for i in 0..30 {
                engine.advance(format!("row {i} alpha beta gamma\r\n").as_bytes());
            }
        }
    }
    let mid = app.panes.get(&pane).expect("pane").retained_row_count() / 2;

    for (label, code, mods, proves) in cases {
        assert!(
            rows.iter().any(|row| row.contains(label)),
            "copy mode's reference block lost its {label} row"
        );

        // `v` only shows its work when the anchor sits away from the cursor.
        let anchor = if matches!(proves, Proves::Anchor) {
            (mid.saturating_sub(2), 0)
        } else {
            (mid, 4)
        };
        let start = CopyMode {
            pane,
            anchor,
            cursor: (mid, 4),
            saved_scroll: 0,
            pending_count: 0,
        };
        app.copy_mode = Some(start);
        app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(code, mods)));

        if matches!(proves, Proves::Exit) {
            assert!(
                app.copy_mode.is_none(),
                "{label} no longer leaves copy mode"
            );
            continue;
        }
        let Some(now) = app.copy_mode else {
            panic!("{label} left copy mode instead of moving");
        };
        let answered = match proves {
            Proves::Row => now.cursor.0 != start.cursor.0,
            Proves::Column => now.cursor.1 != start.cursor.1,
            Proves::Count => now.pending_count != 0,
            Proves::Anchor => now.anchor == now.cursor,
            Proves::Exit => unreachable!("handled above"),
        };
        assert!(answered, "{label} no longer answers in copy mode");
    }
}

#[test]
fn copy_mode_word_end_stops_on_the_last_cell_of_each_word() {
    let _env = crate::persist::test_env("copy-mode-word-end");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(40, 8, tx).unwrap();
    let pane = app.layout().focus;
    app.panes
        .get(&pane)
        .expect("pane")
        .engine
        .lock()
        .expect("engine")
        .advance("\x1b[H\x1b[2J你好 world again\r\na bb ccc".as_bytes());
    let mut target_row = None;
    let mut narrow_row = None;
    app.panes
        .get(&pane)
        .expect("pane")
        .for_each_retained_row(&mut |row, _, _, text| {
            if text == "你好 world again" {
                target_row = Some(row);
            }
            if text == "a bb ccc" {
                narrow_row = Some(row);
            }
        });
    let row = target_row.expect("fixture row");
    let narrow = narrow_row.expect("single-cell fixture row");
    let start = CopyMode {
        pane,
        anchor: (row, 0),
        cursor: (row, 0),
        saved_scroll: 0,
        pending_count: 0,
    };
    app.copy_mode = Some(start);

    let send = |app: &mut App, character| {
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char(character),
            KeyModifiers::NONE,
        )));
    };

    // Cell columns, not scalar counts: 你好 ends at column 3, `world` at 9.
    send(&mut app, 'e');
    assert_eq!(app.copy_mode.expect("copy mode").cursor, (row, 3));
    send(&mut app, 'e');
    assert_eq!(app.copy_mode.expect("copy mode").cursor, (row, 9));

    // A count repeats the motion and is consumed by it.
    app.copy_mode = Some(start);
    send(&mut app, '2');
    let counted = app.copy_mode.expect("copy mode");
    assert_eq!(counted.pending_count, 2, "a digit is held for the motion");
    assert_eq!(counted.cursor, (row, 0), "a count alone never moves");
    send(&mut app, 'e');
    let moved = app.copy_mode.expect("copy mode");
    assert_eq!(moved.cursor, (row, 9), "2e lands where e e does");
    assert_eq!(moved.pending_count, 0, "the motion consumed the count");

    // A count is exactly repetition: `12e` must land where twelve presses do,
    // including where the motion saturates. No magic column here, because the
    // saturation point belongs to the fixture, not to the contract.
    app.copy_mode = Some(start);
    for _ in 0..12 {
        send(&mut app, 'e');
    }
    let stepwise = app.copy_mode.expect("copy mode").cursor;
    assert_ne!(stepwise, (row, 3), "twelve presses outrun a single step");

    app.copy_mode = Some(start);
    send(&mut app, '1');
    send(&mut app, '2');
    assert_eq!(
        app.copy_mode.expect("copy mode").pending_count,
        12,
        "digits stack into one count instead of replacing it"
    );
    send(&mut app, 'e');
    assert_eq!(
        app.copy_mode.expect("copy mode").cursor,
        stepwise,
        "12e lands where twelve e presses land"
    );

    // A one-cell word leaves the cursor already sitting on its own word end,
    // so `e` has nowhere to stop inside it and moves to the next word's end.
    // Vim does the same: on `a bb ccc` from column 0, `e` lands on 3 and then
    // 7, never on 0. Staying put would make `e` a dead key on short words.
    app.copy_mode = Some(CopyMode {
        pane,
        anchor: (narrow, 0),
        cursor: (narrow, 0),
        saved_scroll: 0,
        pending_count: 0,
    });
    send(&mut app, 'e');
    assert_eq!(
        app.copy_mode.expect("copy mode").cursor,
        (narrow, 3),
        "e off a one-cell word ends the next word, like vim"
    );
    send(&mut app, 'e');
    assert_eq!(
        app.copy_mode.expect("copy mode").cursor,
        (narrow, 7),
        "the following e keeps advancing by whole words"
    );
}

#[test]
fn copy_mode_counts_rows_and_moves_by_half_pages() {
    let _env = crate::persist::test_env("copy-mode-counts");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(40, 8, tx).unwrap();
    let pane = app.layout().focus;
    {
        let held = app.panes.get(&pane).expect("pane");
        let mut engine = held.engine.lock().expect("engine");
        engine.advance(b"\x1b[H\x1b[2J");
        for line in 0..40 {
            engine.advance(format!("line-{line:03}\r\n").as_bytes());
        }
    }
    let last_row = app
        .panes
        .get(&pane)
        .expect("pane")
        .retained_row_count()
        .saturating_sub(1);
    assert!(
        last_row > 20,
        "the fixture has real history to move through"
    );
    app.copy_mode = Some(CopyMode {
        pane,
        anchor: (0, 0),
        cursor: (0, 0),
        saved_scroll: 0,
        pending_count: 0,
    });

    let send = |app: &mut App, code, mods| {
        app.handle_event(AppEvent::Key(KeyEvent::new(code, mods)));
    };
    let row = |app: &App| app.copy_mode.expect("copy mode").cursor.0;

    send(&mut app, KeyCode::Char('1'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('2'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
    assert_eq!(row(&app), 12, "12j moves twelve rows, not one");

    // Derive half a page from the rendered pane, not from `focused_page`'s
    // unrendered fallback: otherwise this test pins an unrelated default
    // instead of the contract, and passes even if the page math is wrong.
    let mut term =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 8)).expect("terminal");
    term.draw(|f| crate::ui::render(f, &mut app))
        .expect("render");
    let content = app
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("pane content rect");
    // A page is the content height minus one row of overlap; half rounds up.
    let page = content.height as usize - 1;
    let half = page.div_ceil(2).max(1);
    assert!(
        half < page,
        "the fixture must distinguish a half page from a whole one"
    );

    send(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    assert_eq!(row(&app), 12 - half, "Ctrl+U is half a page up");
    send(&mut app, KeyCode::Char('d'), KeyModifiers::CONTROL);
    assert_eq!(row(&app), 12, "Ctrl+D is half a page down");

    send(&mut app, KeyCode::Char('d'), KeyModifiers::NONE);
    assert_eq!(row(&app), 12, "a bare d stays unbound");

    // An unrecognised key must clear a pending count, or the next motion
    // silently inherits it.
    send(&mut app, KeyCode::Char('5'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
    assert_eq!(row(&app), 13, "a swallowed key drops the count it followed");

    send(&mut app, KeyCode::Char('5'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('G'), KeyModifiers::NONE);
    assert_eq!(row(&app), 4, "5G is vim's absolute line jump");

    // `0` keeps its own meaning while no count is being typed. Asserted on a
    // row that holds text: the newest retained row is the blank line the
    // cursor sits on, where every column motion is already clamped to zero.
    send(&mut app, KeyCode::Char('$'), KeyModifiers::NONE);
    assert!(app.copy_mode.expect("copy mode").cursor.1 > 0);
    send(&mut app, KeyCode::Char('0'), KeyModifiers::NONE);
    let copy = app.copy_mode.expect("copy mode");
    assert_eq!(copy.cursor, (4, 0), "0 is still the first column");
    assert_eq!(copy.pending_count, 0, "and never starts a count");

    send(&mut app, KeyCode::Char('G'), KeyModifiers::NONE);
    assert_eq!(row(&app), last_row, "a bare G is still the newest row");
}

#[test]
fn keyboard_copy_preserves_selected_transcript_indentation() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(40, 8, tx).unwrap();
    let pane = app.layout().focus;
    app.panes
        .get(&pane)
        .expect("pane")
        .engine
        .lock()
        .expect("engine")
        .advance(b"\x1b[H\x1b[2J Hello\r\n world");
    app.copy_mode = Some(CopyMode {
        pane,
        anchor: (1, 0),
        cursor: (2, 5),
        saved_scroll: 0,
        pending_count: 0,
    });

    app.finish_copy_mode();

    assert_eq!(app.pending_clipboard.as_deref(), Some(" Hello\n world"));
}

#[test]
fn shift_v_never_enters_copy_mode() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(40, 8, tx).unwrap();
    let pane = app.layout().focus;
    app.panes
        .get(&pane)
        .expect("pane")
        .engine
        .lock()
        .expect("engine")
        .advance(b"terminal input");

    assert!(
        !app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char('V'),
            KeyModifiers::SHIFT,
        ))),
        "forwarded terminal input waits for child output to repaint"
    );
    assert!(
        app.copy_mode.is_none(),
        "uppercase V never enters copy mode"
    );
}

#[test]
fn prefix_y_starts_copy_mode() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(40, 8, tx).unwrap();
    let pane = app.layout().focus;
    app.status.get_mut(&pane).expect("pane status").agent = "codex".into();
    app.panes
        .get(&pane)
        .expect("pane")
        .engine
        .lock()
        .expect("engine")
        .advance(b"build finished successfully");

    assert!(app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char(' '),
        KeyModifiers::CONTROL,
    ))));
    assert!(
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char('y'),
            KeyModifiers::NONE,
        ))),
        "the default prefix then y starts copy mode over a Codex transcript"
    );
    assert!(app.copy_mode.is_some());
}
