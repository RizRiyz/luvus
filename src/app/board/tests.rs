use super::*;
use crate::event::AppEvent;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[test]
fn board_opens_focuses_and_closes() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let tabs_before = app.ws().tabs.len();

    app.open_orch_board();
    assert!(app.active_is_orch(), "board tab is active after open");
    assert_eq!(app.ws().tabs.len(), tabs_before + 1);

    // Re-opening focuses the existing board rather than adding another.
    app.open_orch_board();
    assert_eq!(app.ws().tabs.len(), tabs_before + 1);

    // `q` closes it.
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char('q'),
        KeyModifiers::NONE,
    )));
    assert!(!app.active_is_orch(), "board closed with q");
    assert_eq!(app.ws().tabs.len(), tabs_before);
}

#[test]
fn wheel_scroll_moves_the_cursor_clamped() {
    let _env = crate::persist::test_env("boardscroll");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    for _ in 0..3 {
        app.orch.add_task("t".into(), vec![], vec![], None).unwrap();
    }
    app.open_orch_board();
    app.orch_scroll_by(-5);
    assert_eq!(app.orch_cursor, 0); // clamped at the top
    app.orch_scroll_by(2);
    assert_eq!(app.orch_cursor, 2);
    app.orch_scroll_by(5);
    assert_eq!(app.orch_cursor, 2); // clamped at the last task (index 2 of 3)

    let workspace_id = app.workspaces[0].id.clone();
    for index in 0..3 {
        app.automation
            .create(
                crate::automation::CreateAutomation {
                    name: format!("automation {index}"),
                    enabled: true,
                    trigger: crate::automation::Trigger::Once {
                        at_utc: 4_000_000_000 + index,
                    },
                    target: crate::automation::AutomationTarget::NewWorker,
                    task: crate::automation::TaskTemplate {
                        title: "review".into(),
                        prompt: "Review changes".into(),
                        agent_id: "codex".into(),
                        workspace_id: workspace_id.clone(),
                        mode: crate::orch::TaskWorkerMode::Workspace,
                        access: crate::automation::AutomationAccess::Workspace,
                        paths: Vec::new(),
                        gate: None,
                    },
                    policy: crate::automation::AutomationPolicy::default(),
                },
                None,
                10,
            )
            .unwrap();
    }
    app.orch_view = crate::app::OrchView::Automations;
    app.orch_scroll_by(2);
    assert_eq!(app.orch_automation_cursor, 2);
    assert_eq!(app.orch_cursor, 2, "task selection stays independent");
    app.orch_scroll_by(-5);
    assert_eq!(app.orch_automation_cursor, 0);
}

#[test]
fn task_start_spawns_a_worktree_worker() {
    // ORCH-3: `task start` creates a worktree + pane, claims the task for it,
    // binds the branch, and leases the task's paths. Needs a real repo (with a
    // commit, since `git worktree add` requires one). `test_env` isolates
    // LUVUS_HOME so the worktree lands in a temp dir.
    let _env = crate::persist::test_env("orch3");
    let base = std::env::temp_dir().join(format!("luvus-orch3-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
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
        "init",
    ]);

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.create_workspace_at(repo.clone()); // the repo becomes the active workspace
    let project = app.task_project_at(app.active_ws).unwrap();
    app.orch
        .add_task_with_prompt_in_project(
            "auth".into(),
            None,
            vec!["src/auth/**".into()],
            vec![],
            None,
            Some(project),
        )
        .unwrap();

    let started = app
        .task_start("t1", None, None, TaskWorkerMode::Worktree, None)
        .expect("worker starts");
    let pane = started.pane;
    let path = started.cwd;

    // The worker's worktree is now the active workspace, under our managed dir.
    assert_eq!(app.ws().cwd, path);
    assert!(path.starts_with(crate::persist::config_dir().join("worktrees")));
    // The task is running in the worker pane and bound to its branch/worktree.
    let t = app.orch.task("t1").unwrap();
    assert_eq!(t.status, crate::orch::TaskStatus::Running);
    assert_eq!(t.assignee, Some(pane.0));
    assert_eq!(t.branch.as_deref(), Some("luvus/t1"));
    assert!(t.worktree.is_some());
    // Its declared paths were auto-leased for the worker.
    assert!(app
        .orch
        .leases
        .iter()
        .any(|l| l.pane == pane.0 && l.task == "t1"));

    // Starting again is rejected — it's already claimed.
    assert_eq!(
        app.task_start("t1", None, None, TaskWorkerMode::Worktree, None)
            .unwrap_err()
            .0,
        "already_claimed"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn task_start_without_focus_preserves_the_view_while_opening_a_worktree() {
    let _env = crate::persist::test_env("orch-start-no-focus");
    let base = crate::persist::config_dir().join("no-focus-repo");
    std::fs::create_dir_all(&base).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(&base)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?} failed");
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
        "init",
    ]);

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(base));
    let original_workspace = app.ws().id.clone();
    let original_tab = app.ws().tabs[app.ws().active_tab].id.clone();
    let original_pane = app.layout().focus;
    app.zoomed = true;
    app.orch
        .add_task("background".into(), vec![], vec![], None)
        .unwrap();

    let started = app
        .task_start_with_focus(
            "t1",
            None,
            None,
            TaskWorkerMode::Worktree,
            Some(original_workspace.clone()),
            false,
        )
        .unwrap();

    assert_ne!(started.workspace_id, original_workspace);
    assert_eq!(app.ws().id, original_workspace);
    assert_eq!(app.ws().tabs[app.ws().active_tab].id, original_tab);
    assert_eq!(app.layout().focus, original_pane);
    assert!(app.zoomed);
    assert!(app
        .workspaces
        .iter()
        .any(|workspace| workspace.id == started.workspace_id));
    assert_eq!(app.orch.task("t1").unwrap().assignee, Some(started.pane.0));
}

#[test]
fn task_start_rejects_a_lease_conflict_before_spawning() {
    let _env = crate::persist::test_env("orch-start-conflict");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.orch
        .add_task("owner".into(), vec!["src/**".into()], vec![], None)
        .unwrap();
    app.orch
        .add_task(
            "conflict".into(),
            vec!["src/auth/token.rs".into()],
            vec![],
            None,
        )
        .unwrap();
    app.orch
        .acquire_lease(pane.0, "t1".into(), vec!["src/**".into()])
        .unwrap();
    let panes_before = app.panes.len();
    let workspaces_before = app.workspaces.len();

    let err = app
        .task_start("t2", None, None, TaskWorkerMode::Worktree, None)
        .unwrap_err();

    assert_eq!(err.0, "lease_conflict");
    assert_eq!(app.panes.len(), panes_before, "no worker pane was spawned");
    assert_eq!(
        app.workspaces.len(),
        workspaces_before,
        "no worktree workspace was created"
    );
    let task = app.orch.task("t2").unwrap();
    assert_eq!(task.status, crate::orch::TaskStatus::Queued);
    assert_eq!(task.assignee, None);
}

#[test]
fn failed_agent_submit_rolls_back_new_worktree_and_selection() {
    let _env = crate::persist::test_env("orch-start-submit-rollback");
    let base = crate::persist::config_dir().join("submit-rollback-repo");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(&base)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {:?} failed", args);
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
        "init",
    ]);

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(base.clone()));
    let original_workspace = app.ws().id.clone();
    let original_tab = app.ws().tabs[app.ws().active_tab].id.clone();
    let original_pane = app.layout().focus;
    let workspace_count = app.workspaces.len();
    let pane_count = app.panes.len();
    let project = app.task_project_at(app.active_ws).unwrap();
    app.orch
        .add_task_with_prompt_in_project(
            "rollback".into(),
            None,
            vec![],
            vec![],
            None,
            Some(project),
        )
        .unwrap();

    let error = app
        .task_start_impl_with_submit(
            "t1",
            None,
            Some("codex".into()),
            TaskWorkerMode::Worktree,
            None,
            None,
            |_pane, _line| Err("injected submit failure".into()),
        )
        .unwrap_err();

    assert_eq!(error.0, "send_failed");
    assert_eq!(error.1, "injected submit failure");
    assert_eq!(app.workspaces.len(), workspace_count);
    assert_eq!(app.panes.len(), pane_count);
    assert_eq!(app.ws().id, original_workspace);
    assert_eq!(app.ws().tabs[app.ws().active_tab].id, original_tab);
    assert_eq!(app.layout().focus, original_pane);
    assert!(!crate::git::local::branch_exists(&base, "luvus/t1"));
    assert!(crate::git::local::worktrees(&base)
        .unwrap()
        .iter()
        .all(|worktree| worktree.branch.as_deref() != Some("luvus/t1")));
    let task = app.orch.task("t1").unwrap();
    assert_eq!(task.status, TaskStatus::Queued);
    assert_eq!(task.assignee, None);

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn failed_agent_submit_does_not_close_a_reused_worker() {
    let _env = crate::persist::test_env("orch-start-reused-rollback");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let workspace_id = app.ws().id.clone();
    let tab_id = app.ws().tabs[app.ws().active_tab].id.clone();
    let root = app.ws().cwd.display().to_string();
    app.orch
        .add_task("reuse".into(), vec![], vec![], None)
        .unwrap();
    app.orch.bind_workspace(
        "t1",
        WorkspaceWorkerBinding {
            workspace_id,
            tab_id,
            root,
        },
    );

    let error = app
        .task_start_impl_with_submit(
            "t1",
            None,
            Some("codex".into()),
            TaskWorkerMode::Workspace,
            None,
            None,
            |_pane, _line| Err("injected submit failure".into()),
        )
        .unwrap_err();

    assert_eq!(error.0, "send_failed");
    assert!(app.panes.contains_key(&pane));
    assert_eq!(app.layout().focus, pane);
    assert_eq!(app.orch.task("t1").unwrap().status, TaskStatus::Queued);
}

#[test]
fn post_submit_failure_releases_claim_and_prepared_resources() {
    let _env = crate::persist::test_env("orch-start-finalize-rollback");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let original_pane = app.layout().focus;
    let original_tabs = app.ws().tabs.len();
    app.orch
        .add_task("finalize rollback".into(), vec![], vec![], None)
        .unwrap();
    let task = app.orch.task("t1").unwrap().clone();
    let selection = app.task_start_selection();
    let prepared = app.start_task_workspace(&task, None).unwrap();
    let worker = prepared.result.pane;
    crate::orch::worker::stage(worker, "t1", "codex", "briefing").unwrap();
    app.orch.claim("t1", worker.0).unwrap();
    app.orch.set_status("t1", TaskStatus::Running).unwrap();

    let error = app.fail_prepared_task_start(
        "t1",
        prepared,
        &selection,
        true,
        "injected_finalize_failure".into(),
        "injected finalize failure".into(),
    );

    assert_eq!(error.0, "injected_finalize_failure");
    assert_eq!(error.1, "injected finalize failure");
    assert_eq!(app.ws().tabs.len(), original_tabs);
    assert_eq!(app.layout().focus, original_pane);
    assert!(!app.panes.contains_key(&worker));
    assert!(!crate::orch::worker::staged_for_test(worker));
    let task = app.orch.task("t1").unwrap();
    assert_eq!(task.status, TaskStatus::Queued);
    assert_eq!(task.assignee, None);
}

#[test]
fn task_start_workspace_creates_a_task_tab_without_a_worktree() {
    let _env = crate::persist::test_env("orch-workspace-worker");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let shared_root = crate::persist::config_dir().join("non-git-project");
    std::fs::create_dir_all(&shared_root).unwrap();
    assert!(app.create_workspace_at(shared_root));
    assert!(!crate::git::local::is_repo(&app.ws().cwd));
    let workspace_id = app.ws().id.clone();
    let root = app.ws().cwd.clone();
    let workspaces_before = app.workspaces.len();
    let tabs_before = app.ws().tabs.len();
    app.orch
        .add_task("shared checkout".into(), vec![], vec![], None)
        .unwrap();

    let started = app
        .task_start(
            "t1",
            None,
            None,
            TaskWorkerMode::Workspace,
            Some(workspace_id.clone()),
        )
        .expect("workspace worker starts");

    assert_eq!(started.mode, TaskWorkerMode::Workspace);
    assert_eq!(started.workspace_id, workspace_id);
    assert_eq!(started.cwd, root);
    assert_eq!(started.worktree, None);
    assert_eq!(started.branch, None);
    assert_eq!(app.workspaces.len(), workspaces_before);
    assert_eq!(app.ws().tabs.len(), tabs_before + 1);
    assert_eq!(app.ws().tabs.last().unwrap().id, started.tab_id);
    assert!(app
        .ws()
        .tabs
        .last()
        .unwrap()
        .name
        .as_deref()
        .is_some_and(|name| name.starts_with("t1 ·")));

    let task = app.orch.task("t1").unwrap();
    assert_eq!(task.status, TaskStatus::Running);
    assert_eq!(task.worker_mode, Some(TaskWorkerMode::Workspace));
    assert_eq!(task.assignee, Some(started.pane.0));
    assert_eq!(task.worktree, None);
    assert_eq!(task.branch, None);
    let binding = task.workspace_worker.as_ref().unwrap();
    assert_eq!(binding.workspace_id, started.workspace_id);
    assert_eq!(binding.tab_id, started.tab_id);
    assert_eq!(binding.root, root.display().to_string());
    assert_eq!(
        app.start_task_merge("t1", None).unwrap_err().0,
        "merge_unavailable"
    );

    let old_tab = started.tab_id;
    let task_tab = app.ws().tabs.len() - 1;
    app.close_tab(task_tab);
    let detached = app.orch.task("t1").unwrap();
    assert_eq!(detached.status, TaskStatus::Running);
    assert_eq!(detached.assignee, None);

    let reopened = app
        .task_start(
            "t1",
            None,
            None,
            TaskWorkerMode::Workspace,
            Some(workspace_id),
        )
        .expect("detached workspace worker reopens");
    assert_ne!(reopened.tab_id, old_tab);
    assert_eq!(app.orch.task("t1").unwrap().assignee, Some(reopened.pane.0));
}

#[test]
fn workspace_restart_rejects_an_explicit_different_project() {
    let _env = crate::persist::test_env("orch-workspace-retarget");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let first_root = crate::persist::config_dir().join("workspace-one");
    let second_root = crate::persist::config_dir().join("workspace-two");
    std::fs::create_dir_all(&first_root).unwrap();
    std::fs::create_dir_all(&second_root).unwrap();
    assert!(app.create_workspace_at(first_root));
    let first_workspace = app.ws().id.clone();
    assert!(app.create_workspace_at(second_root));
    let second_workspace = app.ws().id.clone();
    app.orch
        .add_task("move shared worker".into(), vec![], vec![], None)
        .unwrap();

    let first = app
        .task_start(
            "t1",
            None,
            None,
            TaskWorkerMode::Workspace,
            Some(first_workspace.clone()),
        )
        .unwrap();
    app.orch.release_task("t1").unwrap();

    let error = app
        .task_start(
            "t1",
            None,
            None,
            TaskWorkerMode::Workspace,
            Some(second_workspace.clone()),
        )
        .unwrap_err();

    assert_eq!(error.0, "workspace_mismatch");
    let binding = app
        .orch
        .task("t1")
        .unwrap()
        .workspace_worker
        .as_ref()
        .unwrap();
    assert_eq!(binding.workspace_id, first_workspace);
    assert_eq!(binding.tab_id, first.tab_id);
    assert_eq!(app.orch.task("t1").unwrap().assignee, None);
    assert!(app
        .workspaces
        .iter()
        .find(|workspace| workspace.id == first_workspace)
        .unwrap()
        .tabs
        .iter()
        .any(|tab| tab.id == first.tab_id));
}

#[test]
fn reconcile_rebinds_workspace_workers_by_stable_tab_identity() {
    let _env = crate::persist::test_env("orch-workspace-reconcile");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let live = app.layout().focus;
    let workspace_id = app.ws().id.clone();
    let tab_id = app.ws().tabs[app.ws().active_tab].id.clone();
    let root = app.ws().cwd.display().to_string();
    app.orch
        .add_task("restored".into(), vec![], vec![], None)
        .unwrap();
    app.orch.claim("t1", 999).unwrap();
    app.orch.set_status("t1", TaskStatus::Running).unwrap();
    app.orch.bind_workspace(
        "t1",
        WorkspaceWorkerBinding {
            workspace_id,
            tab_id,
            root,
        },
    );

    app.orch_reconcile();

    let task = app.orch.task("t1").unwrap();
    assert_eq!(task.status, TaskStatus::Running);
    assert_eq!(task.assignee, Some(live.0));
}

#[test]
fn start_picker_opens_moves_and_cancels() {
    let _env = crate::persist::test_env("orchpick");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.orch.add_task("x".into(), vec![], vec![], None).unwrap();
    app.open_orch_board();
    let k = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);

    // `s` opens the picker for the selected task.
    app.handle_orch_key(k('s'));
    let start = app.orch_start.as_ref().expect("picker opens");
    assert_eq!(start.task, "t1");

    assert_eq!(start.step, crate::app::OrchStartStep::Mode);
    assert_eq!(start.mode, TaskWorkerMode::Worktree);

    // The first step selects the worker location.
    app.handle_orch_start_key(k('j'));
    assert_eq!(
        app.orch_start.as_ref().unwrap().mode,
        TaskWorkerMode::Workspace
    );
    app.handle_orch_start_key(k('k'));
    assert_eq!(
        app.orch_start.as_ref().unwrap().mode,
        TaskWorkerMode::Worktree
    );
    app.handle_orch_start_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        app.orch_start.as_ref().unwrap().step,
        crate::app::OrchStartStep::Agent
    );

    // j/k now move the agent cursor; esc cancels without starting anything.
    app.handle_orch_start_key(k('j'));
    assert_eq!(app.orch_start.as_ref().unwrap().cursor, 1);
    app.handle_orch_start_key(k('k'));
    assert_eq!(app.orch_start.as_ref().unwrap().cursor, 0);
    app.handle_orch_start_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.orch_start.is_none());
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Queued
    );

    // `s` on a task with unmet deps never opens the picker.
    app.orch
        .add_task("y".into(), vec![], vec!["t1".into()], None)
        .unwrap();
    app.handle_orch_key(k('j'));
    app.handle_orch_key(k('s'));
    assert!(app.orch_start.is_none(), "deps unmet — toast, no picker");
}

#[test]
fn short_start_picker_scrolls_to_every_supported_agent() {
    let _env = crate::persist::test_env("orchpick-scroll");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 16, tx).unwrap();
    app.orch.add_task("x".into(), vec![], vec![], None).unwrap();
    app.open_orch_board();
    app.handle_orch_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
    app.handle_orch_start_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let last = agent_choices().len() - 1;
    app.orch_start.as_mut().unwrap().cursor = last;

    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 16)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let rendered: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();

    assert!(rendered.contains(&format!("{}/{}", last + 1, last + 1)));
    assert!(rendered.contains("shell only"));
    assert!(app
        .active_frame
        .orch_hits
        .iter()
        .any(|(hit, _)| matches!(hit, crate::app::OrchHit::StartChoice(index) if *index == last)));
}

#[test]
fn picker_start_stays_on_the_board() {
    // Full flow on a real repo: `s` → pick "shell" → ⏎ spawns the worker,
    // marks the task Running, and keeps the board focused.
    let _env = crate::persist::test_env("orchstay");
    let base = std::env::temp_dir().join(format!("luvus-orchstay-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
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
        "init",
    ]);

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.create_workspace_at(repo.clone());
    app.orch.add_task("x".into(), vec![], vec![], None).unwrap();
    app.open_orch_board();
    let k = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);

    app.handle_orch_key(k('s'));
    app.handle_orch_start_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    // Select the "shell" choice (last row) and confirm.
    let last = agent_choices().len() - 1;
    if let Some(s) = app.orch_start.as_mut() {
        s.cursor = last;
    }
    app.handle_orch_start_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let t = app.orch.task("t1").unwrap();
    assert_eq!(t.status, crate::orch::TaskStatus::Running);
    assert!(t.assignee.is_some());
    assert!(app.active_is_orch(), "the board keeps focus after start");
    assert_eq!(app.orch_last_agent, last, "the picker remembers the choice");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn task_start_adopts_a_leftover_worktree_for_its_branch() {
    // The reported failure mode: the ledger was reset (fresh t1) but a
    // worktree from an earlier run still has `luvus/t1` checked out — git
    // refuses a second worktree for the branch, so starting kept failing
    // and the task sat at queued. Now the leftover worktree is adopted.
    let _env = crate::persist::test_env("orchadopt");
    let base = std::env::temp_dir().join(format!("luvus-orchadopt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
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
        "init",
    ]);
    // The leftover: a worktree with luvus/t1 checked out, unknown to the ledger.
    let leftover = base.join("leftover-wt");
    git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "luvus/t1",
        leftover.to_str().unwrap(),
    ]);

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.create_workspace_at(repo.clone());
    let project = app.task_project_at(app.active_ws).unwrap();
    app.orch
        .add_task_with_prompt_in_project("auth".into(), None, vec![], vec![], None, Some(project))
        .unwrap();

    let path = app
        .task_start("t1", None, None, TaskWorkerMode::Worktree, None)
        .expect("start adopts")
        .cwd;
    assert_eq!(
        path.canonicalize().unwrap(),
        leftover.canonicalize().unwrap(),
        "the existing worktree is reused, not duplicated"
    );
    let t = app.orch.task("t1").unwrap();
    assert_eq!(t.status, crate::orch::TaskStatus::Running);
    assert_eq!(t.branch.as_deref(), Some("luvus/t1"));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn task_start_rejects_persisted_worktree_from_another_requested_workspace() {
    let _env = crate::persist::test_env("orch-worktree-workspace");
    let base = crate::persist::config_dir().join("worktree-workspace-fixture");
    let _ = std::fs::remove_dir_all(&base);
    let repo_a = base.join("repo-a");
    let repo_b = base.join("repo-b");
    for repo in [&repo_a, &repo_b] {
        std::fs::create_dir_all(repo).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(repo)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {:?} failed", args);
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
            "init",
        ]);
    }
    let worktree_a = base.join("repo-a-task");
    let output = std::process::Command::new("git")
        .args([
            "worktree",
            "add",
            "-q",
            "-b",
            "luvus/t1",
            worktree_a.to_str().unwrap(),
        ])
        .current_dir(&repo_a)
        .output()
        .unwrap();
    assert!(output.status.success());

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(repo_a.clone()));
    assert!(app.create_workspace_at(repo_b.clone()));
    let workspace_b = app
        .workspaces
        .iter()
        .find(|workspace| crate::platform::same_path(&workspace.cwd, &repo_b))
        .unwrap()
        .id
        .clone();
    app.orch
        .add_task("cross-repo".into(), vec![], vec![], None)
        .unwrap();
    app.orch.bind_worktree(
        "t1",
        Some(worktree_a.display().to_string()),
        Some("luvus/t1".into()),
    );

    let error = app
        .task_start(
            "t1",
            None,
            None,
            TaskWorkerMode::Worktree,
            Some(workspace_b),
        )
        .unwrap_err();

    assert_eq!(error.0, "workspace_mismatch");
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Queued
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn reconcile_rebinds_worktree_tasks_and_requeues_dead_claims() {
    let _env = crate::persist::test_env("orchrec");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let live = *app.panes.keys().next().unwrap();
    let live_cwd = app.panes[&live].cwd.display().to_string();

    // t1: worktree-backed, bound to a stale pane id → rebound to the live
    // pane actually running in that folder.
    app.orch.add_task("a".into(), vec![], vec![], None).unwrap();
    app.orch.claim("t1", 9999).unwrap();
    app.orch
        .set_status("t1", crate::orch::TaskStatus::Running)
        .unwrap();
    app.orch
        .bind_worktree("t1", Some(live_cwd), Some("luvus/t1".into()));
    app.orch
        .acquire_lease(9999, "t1".into(), vec!["src/a/**".into()])
        .unwrap();
    // t2: worktree-backed but its folder has no pane → detached, stays Running.
    app.orch.add_task("b".into(), vec![], vec![], None).unwrap();
    app.orch.claim("t2", 9998).unwrap();
    app.orch
        .set_status("t2", crate::orch::TaskStatus::Running)
        .unwrap();
    app.orch.bind_worktree(
        "t2",
        Some("/nonexistent/worktree".into()),
        Some("luvus/t2".into()),
    );
    app.orch
        .acquire_lease(9998, "t2".into(), vec!["src/b/**".into()])
        .unwrap();
    // t3: a pure claim (no worktree) by a dead pane → back to the queue.
    app.orch.add_task("c".into(), vec![], vec![], None).unwrap();
    app.orch.claim("t3", 9997).unwrap();
    app.orch
        .acquire_lease(9997, "t3".into(), vec!["src/c/**".into()])
        .unwrap();
    // A malformed persisted lease for a missing task is also discarded.
    app.orch.leases.push(crate::orch::Lease {
        id: "orphan".into(),
        pane: 9996,
        task: "missing".into(),
        paths: vec!["src/orphan/**".into()],
        acquired: 0,
    });

    app.orch_reconcile();

    let t1 = app.orch.task("t1").unwrap();
    assert_eq!(t1.assignee, Some(live.0), "rebound to the live pane");
    assert_eq!(t1.status, crate::orch::TaskStatus::Running);
    let t2 = app.orch.task("t2").unwrap();
    assert_eq!(t2.assignee, None, "detached — no pane in its worktree");
    assert_eq!(t2.status, crate::orch::TaskStatus::Running, "work persists");
    let t3 = app.orch.task("t3").unwrap();
    assert_eq!(t3.assignee, None);
    assert_eq!(t3.status, crate::orch::TaskStatus::Queued, "requeued");
    assert_eq!(app.orch.leases.len(), 1, "only the live task keeps a lease");
    assert_eq!(app.orch.leases[0].task, "t1");
    assert_eq!(
        app.orch.leases[0].pane, live.0,
        "the lease follows the task's restored pane id"
    );
}

#[test]
fn reconcile_restores_a_missing_worker_lease() {
    let _env = crate::persist::test_env("orch-lease-restore");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let live = *app.panes.keys().next().unwrap();
    let live_cwd = app.panes[&live].cwd.display().to_string();
    app.orch
        .add_task("work".into(), vec!["src/**".into()], vec![], None)
        .unwrap();
    app.orch.claim("t1", 9999).unwrap();
    app.orch
        .set_status("t1", crate::orch::TaskStatus::Running)
        .unwrap();
    app.orch
        .bind_worktree("t1", Some(live_cwd), Some("luvus/t1".into()));

    app.orch_reconcile();

    assert_eq!(app.orch.leases.len(), 1);
    assert_eq!(app.orch.leases[0].task, "t1");
    assert_eq!(app.orch.leases[0].pane, live.0);
    assert_eq!(app.orch.leases[0].paths, vec!["src/**"]);
}

#[test]
fn reconcile_blocks_an_unprotected_legacy_overlap() {
    let _env = crate::persist::test_env("orch-lease-overlap");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let live = *app.panes.keys().next().unwrap();
    let live_cwd = app.panes[&live].cwd.display().to_string();
    for (title, path, stale_pane) in [("owner", "src/**", 9999), ("overlap", "src/lib.rs", 9998)] {
        let task = app
            .orch
            .add_task(title.into(), vec![path.into()], vec![], None)
            .unwrap();
        app.orch.claim(&task.id, stale_pane).unwrap();
        app.orch
            .set_status(&task.id, crate::orch::TaskStatus::Running)
            .unwrap();
        app.orch.bind_worktree(
            &task.id,
            Some(live_cwd.clone()),
            Some(format!("luvus/{}", task.id)),
        );
    }
    app.orch
        .acquire_lease(9999, "t1".into(), vec!["src/**".into()])
        .unwrap();

    app.orch_reconcile();

    assert_eq!(
        app.orch.leases.len(),
        1,
        "the first holder remains exclusive"
    );
    let blocked = app.orch.task("t2").unwrap();
    assert_eq!(blocked.status, crate::orch::TaskStatus::Blocked);
    assert!(blocked
        .outputs
        .last()
        .is_some_and(|line| line.contains("path lease recovery failed")));

    app.orch_reconcile();
    assert_eq!(
        app.orch.task("t2").unwrap().outputs.len(),
        1,
        "repeated startup reconciliation does not duplicate the failure"
    );
}

#[test]
fn closing_a_worker_pane_detaches_its_task() {
    let _env = crate::persist::test_env("orchclose");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = *app.panes.keys().next().unwrap();

    // A worktree-backed worker: closing its pane detaches but stays Running.
    app.orch.add_task("a".into(), vec![], vec![], None).unwrap();
    app.orch.claim("t1", pane.0).unwrap();
    app.orch
        .set_status("t1", crate::orch::TaskStatus::Running)
        .unwrap();
    app.orch
        .bind_worktree("t1", Some("/tmp/wt".into()), Some("luvus/t1".into()));
    // A pure claim by the same pane: closing requeues it.
    app.orch.add_task("b".into(), vec![], vec![], None).unwrap();
    app.orch.claim("t2", pane.0).unwrap();

    app.close_pane(pane);

    let t1 = app.orch.task("t1").unwrap();
    assert_eq!(t1.assignee, None);
    assert_eq!(t1.status, crate::orch::TaskStatus::Running);
    let t2 = app.orch.task("t2").unwrap();
    assert_eq!(t2.assignee, None);
    assert_eq!(t2.status, crate::orch::TaskStatus::Queued);
}

#[test]
fn detail_overlay_opens_scrolls_and_closes() {
    let _env = crate::persist::test_env("orchdetail");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.orch.add_task("x".into(), vec![], vec![], None).unwrap();
    app.open_orch_board();
    let k = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);

    app.handle_orch_key(k('o'));
    assert_eq!(app.orch_detail.as_deref(), Some("t1"));
    app.handle_orch_detail_key(k('j'));
    assert_eq!(app.orch_detail_scroll, 1);
    app.handle_orch_detail_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.orch_detail.is_none());
}

#[test]
fn board_delete_removes_selected_queued_task() {
    let _env = crate::persist::test_env("orchdel");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.orch.add_task("a".into(), vec![], vec![], None).unwrap();
    app.orch.add_task("b".into(), vec![], vec![], None).unwrap();
    app.open_orch_board();
    let k = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);

    app.handle_orch_key(k('j')); // select t2
    app.handle_orch_key(k('D'));
    assert!(app.orch.task("t2").is_none());
    assert_eq!(app.orch_cursor, 0, "cursor clamped after delete");
}

#[test]
fn manual_agent_launch_keeps_the_briefing_out_of_the_shell_line() {
    let mut s = crate::orch::OrchState::default();
    let mut t = s
        .add_task(
            "fix the auth's bug".into(),
            vec!["src/auth/**".into()],
            vec![],
            Some("cargo test auth".into()),
        )
        .unwrap();
    t.prompt = Some("Review the contract.\nInclude rollback risks.".into());
    t.notes
        .push("First investigation line.\nSecond investigation line.".into());
    let briefing = task_briefing(&t, TaskWorkerMode::Worktree);
    assert!(briefing.contains("Review the contract.\nInclude rollback risks."));
    assert!(briefing.contains(
        "Note from earlier work:\nFirst investigation line.\nSecond investigation line."
    ));
    assert!(briefing.contains("fix the auth's bug"));
    assert!(briefing.contains("luvus task done t1"));
    assert!(briefing.contains("LUVUS_BIN_PATH"));
    assert!(briefing.contains("cargo test auth"));
    assert!(briefing.contains("--context-used <0..1>"));
    assert!(briefing.contains("not 60% task progress"));
    assert!(!briefing.contains("--context <0..1>"));

    let TaskAgentLaunch::Manual { agent, briefing } =
        manual_agent_launch("claude", &t, TaskWorkerMode::Worktree).unwrap()
    else {
        panic!("manual launch must use the private runner")
    };
    let line = manual_agent_runner_line("zsh");
    assert!(!line.contains('\n'), "the shell receives one short line");
    assert!(line.contains("__task-worker"));
    assert!(line.contains("LUVUS_BIN_PATH"));
    assert!(line.len() < 1024, "runner line remains below TTY limits");
    assert!(!line.contains("Review the contract"));
    assert_eq!(agent, "claude");
    assert!(briefing.contains("Review the contract.\nInclude rollback risks."));
}

#[test]
fn task_agent_launch_queues_text_and_enter_as_one_submit() {
    let _env = crate::persist::test_env("orch-agent-submit");
    let (app_tx, _app_rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, app_tx).unwrap();
    let pane = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_input_sender_for_test(input_tx);

    let line = "claude 'review the contract'";
    submit_agent_launch(app.panes.get(&pane).unwrap(), line).unwrap();
    match input_rx.recv().unwrap() {
        crate::terminal::pty::InputAction::Submit { paste, settle } => {
            assert!(
                paste
                    .windows(line.len())
                    .any(|window| window == line.as_bytes()),
                "the complete launch line is kept in the atomic submit"
            );
            assert!(!settle.is_zero(), "Enter is settled after the command text");
        }
        crate::terminal::pty::InputAction::Bytes(_) => {
            panic!("task launch must not split command text and Enter")
        }
    }
    assert!(input_rx.try_recv().is_err(), "only one action is queued");
}

#[cfg(unix)]
#[test]
fn long_prompted_task_start_queues_only_a_short_deferred_shell_command() {
    let _env = crate::persist::test_env("orch-prompted-start");
    let (app_tx, _app_rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, app_tx).unwrap();
    let workspace_id = app.ws().id.clone();
    let prompt = format!("ORCH-LONG-PROMPT\n{}", "x".repeat(8 * 1024));
    app.orch
        .add_task_with_prompt("Prompt delivery".into(), Some(prompt), vec![], vec![], None)
        .unwrap();

    let submitted = std::cell::RefCell::new(String::new());
    // Exercise the real deferred PTY while recording the production launch
    // line. The test process cannot re-enter `main` as `__task-worker`, so a
    // short echo is substituted only for this shell-execution assertion.
    let started = app
        .task_start_impl_with_submit(
            "t1",
            None,
            Some("echo".into()),
            TaskWorkerMode::Workspace,
            Some(workspace_id),
            None,
            |pane, line| {
                submitted.replace(line.to_string());
                pane.try_submit_text("echo ORCH-RUNNER-WAS-SUBMITTED")
            },
        )
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let text = app
            .panes
            .get(&started.pane)
            .unwrap()
            .engine
            .lock()
            .unwrap()
            .detection_text(200);
        let unwrapped = text.replace('\n', "");
        if unwrapped.contains("ORCH-RUNNER-WAS-SUBMITTED") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the prompted task command was not submitted to its shell; terminal text:\n{text}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let submitted = submitted.into_inner();
    assert!(submitted.contains("__task-worker"));
    assert!(submitted.len() < 1024, "{submitted}");
    assert!(!submitted.contains("ORCH-LONG-PROMPT"));
    assert!(!submitted.contains(&"x".repeat(4096)));
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Running
    );
    app.close_pane(started.pane);
}

#[test]
fn task_start_rejects_restored_terminal_controls_before_spawning() {
    let _env = crate::persist::test_env("orch-prompt-control");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.orch
        .add_task("safe title".into(), vec![], vec![], None)
        .unwrap();
    // Simulate a ledger written by an older version before task text was
    // validated on mutation. Launch still fails closed at the PTY boundary.
    app.orch.tasks[0].prompt = Some("review this\rwhoami".into());
    let panes_before = app.panes.len();

    let error = app
        .task_start(
            "t1",
            None,
            Some("codex".into()),
            TaskWorkerMode::Workspace,
            None,
        )
        .unwrap_err();

    assert_eq!(error.0, "invalid_prompt");
    assert_eq!(app.panes.len(), panes_before);
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Queued
    );
}

#[test]
fn agent_task_commands_follow_each_cli_prompt_contract() {
    let expected = [
        ("aider", "aider --message"),
        ("amp", "amp --execute"),
        ("antigravity", "agy -p"),
        ("arc-studio", "arc-studio"),
        ("claude", "claude"),
        ("codex", "codex"),
        ("copilot", "copilot --interactive"),
        ("cursor", "cursor-agent"),
        ("devin", "devin --"),
        ("droid", "droid"),
        ("fx", "fx ask --prompt-permissions"),
        ("gemini", "gemini --prompt-interactive"),
        ("grok", "grok"),
        ("hermes", "hermes --oneshot"),
        ("kimi", "kimi --prompt"),
        ("kilo", "kilo --prompt"),
        ("kiro", "kiro-cli"),
        ("letta", "letta -p"),
        ("muse", "muse"),
        ("omp", "omp"),
        ("opencode", "opencode --prompt"),
        ("pi", "pi"),
        ("qwen", "qwen --prompt-interactive"),
    ];
    assert_eq!(expected.len(), crate::agent::registry::descriptors().len());
    for (agent, command) in expected {
        let descriptor = crate::agent::registry::find(agent).unwrap();
        let actual = std::iter::once(descriptor.launch_command)
            .chain(descriptor.task_prompt_args.iter().copied())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(actual, command, "{agent}");
    }
}

#[test]
fn automation_commands_use_reviewed_headless_access_profiles() {
    use crate::automation::AutomationAccess;

    assert_eq!(
        agent_automation_command("codex", AutomationAccess::ReadOnly).unwrap(),
        "codex exec --sandbox read-only -c approval_policy=never"
    );
    assert_eq!(
        agent_automation_command("fx", AutomationAccess::Workspace).unwrap(),
        "fx ask --auto"
    );
    assert_eq!(
        agent_automation_command("kilo", AutomationAccess::FullAccess).unwrap(),
        "kilo run --auto"
    );
    assert!(agent_automation_command("kilo", AutomationAccess::ReadOnly).is_err());
    assert!(agent_automation_command("kilo", AutomationAccess::Workspace).is_err());
    assert_eq!(
        agent_automation_command("opencode2", AutomationAccess::FullAccess).unwrap(),
        "opencode run --auto"
    );
    assert!(agent_automation_command("opencode2", AutomationAccess::ReadOnly).is_err());
    assert!(agent_automation_command("opencode2", AutomationAccess::Workspace).is_err());
    assert_eq!(
        agent_automation_command("devin", AutomationAccess::ReadOnly).unwrap(),
        "devin --respect-workspace-trust false --permission-mode auto -p"
    );
    assert_eq!(
        agent_automation_command("devin", AutomationAccess::FullAccess).unwrap(),
        "devin --respect-workspace-trust false --permission-mode dangerous -p"
    );
    assert!(agent_automation_command("devin", AutomationAccess::Workspace).is_err());
    assert!(agent_automation_command("aider", AutomationAccess::Workspace).is_err());
    assert!(agent_automation_command("antigravity", AutomationAccess::Workspace).is_err());

    let mut state = crate::orch::OrchState::default();
    let task = state
        .add_task("scheduled review".into(), Vec::new(), Vec::new(), None)
        .unwrap();
    state
        .set_prompt(&task.id, Some("review safely".into()))
        .unwrap();
    state
        .attach_automation(
            &task.id,
            "review safely".into(),
            crate::orch::AutomationProvenance {
                automation_id: "automation_1".into(),
                run_id: "run_1".into(),
                scheduled_at: 10,
            },
        )
        .unwrap();
    let task = state.task(&task.id).unwrap();
    let launch = automation_agent_launch_line("codex", task, AutomationAccess::Workspace).unwrap();
    let line = launch.line("pwsh");
    assert!(line.contains("__automation-worker t1 automation_1 run_1"));
    assert!(!line.contains("LUVUS_BIN_PATH"));
    assert!(!line.contains("review safely"));
    assert!(!line.contains("luvus task done"));
    assert!(!line.contains("codex exec"));
}

fn worker_launch(executable: &str) -> AutomationWorkerLaunch {
    AutomationWorkerLaunch {
        executable: executable.into(),
        task_id: "t1".into(),
        automation_id: "automation_1".into(),
        run_id: "run_1".into(),
    }
}

#[test]
fn worker_shell_classifies_configured_windows_shells() {
    for shell in [
        "pwsh",
        "pwsh.exe",
        "PWSH.EXE",
        "powershell",
        r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
        r"C:\Program Files\PowerShell\7\pwsh.exe",
    ] {
        assert_eq!(
            ShellSyntax::classify(shell),
            ShellSyntax::PowerShell,
            "{shell}"
        );
    }
    for shell in ["cmd", "cmd.exe", r"C:\Windows\System32\cmd.exe"] {
        assert_eq!(ShellSyntax::classify(shell), ShellSyntax::Cmd, "{shell}");
    }
    for shell in ["bash", "/bin/zsh", "fish", "nushell", ""] {
        assert_eq!(ShellSyntax::classify(shell), ShellSyntax::Posix, "{shell}");
    }
    if !cfg!(windows) {
        assert_eq!(ShellSyntax::of("pwsh"), ShellSyntax::Posix);
    }
}

#[test]
fn worker_shell_recognises_nushell_on_every_platform() {
    for shell in [
        "nu",
        "/run/current-system/sw/bin/nu",
        "/nix/store/abc-nushell-0.108.0/bin/nu",
        r"C:\Program Files\nu\bin\nu.exe",
    ] {
        assert_eq!(
            ShellSyntax::classify(shell),
            ShellSyntax::Nushell,
            "{shell}"
        );
        assert_eq!(ShellSyntax::of(shell), ShellSyntax::Nushell, "{shell}");
    }
}

#[test]
fn nushell_quotes_with_raw_strings_that_cannot_close_early() {
    assert_eq!(
        ShellSyntax::Nushell.quote("/opt/my luvus"),
        "r#'/opt/my luvus'#"
    );
    assert_eq!(ShellSyntax::Nushell.quote("it's $x"), "r#'it's $x'#");
    assert_eq!(ShellSyntax::Nushell.quote("a'#b'##c"), "r###'a'#b'##c'###");
    assert_eq!(ShellSyntax::Nushell.quote(""), "r#''#");
}

#[test]
fn automation_worker_line_for_nushell_uses_run_external() {
    let launch = worker_launch("/opt/my luvus/it's/luvus");
    assert_eq!(
        launch.line_for(ShellSyntax::Nushell, true),
        "with-env { LUVUS_TASK_ID: t1 } { run-external r#'/opt/my luvus/it's/luvus'# __automation-worker t1 automation_1 run_1 }"
    );
    let mut odd = worker_launch("/bin/luvus");
    odd.task_id = "t 1".into();
    assert_eq!(
        odd.line_for(ShellSyntax::Nushell, true),
        "with-env { LUVUS_TASK_ID: r#'t 1'# } { run-external r#'/bin/luvus'# __automation-worker r#'t 1'# automation_1 run_1 }"
    );
}

#[test]
fn automation_worker_line_uses_the_powershell_call_operator() {
    let launch = worker_launch(r"C:\Program Files\Luvus\luvus.exe");
    assert_eq!(
        launch.line_for(ShellSyntax::PowerShell, false),
        r"& 'C:\Program Files\Luvus\luvus.exe' __automation-worker t1 automation_1 run_1"
    );
    // A single-quoted PowerShell string expands nothing, and doubling is
    // its only escape, so `$`, backticks, and quotes stay literal.
    let launch = worker_launch(r"C:\Users\O'Neil $x `y\luvus.exe");
    assert_eq!(
        launch.line_for(ShellSyntax::PowerShell, false),
        r"& 'C:\Users\O''Neil $x `y\luvus.exe' __automation-worker t1 automation_1 run_1"
    );
    let mut odd = worker_launch(r"C:\luvus.exe");
    odd.run_id = "run 1;rm".into();
    odd.automation_id = "it\u{2019}s".into();
    assert_eq!(
        odd.line_for(ShellSyntax::PowerShell, false),
        "& 'C:\\luvus.exe' __automation-worker t1 'it\u{2019}\u{2019}s' 'run 1;rm'"
    );
}

#[test]
fn automation_worker_line_for_cmd_quotes_without_call_operator() {
    let launch = worker_launch(r"C:\Program Files\Luvus\luvus.exe");
    assert_eq!(
        launch.line_for(ShellSyntax::Cmd, false),
        r#""C:\Program Files\Luvus\luvus.exe" __automation-worker t1 automation_1 run_1"#
    );
    let mut odd = worker_launch(r"C:\luvus.exe");
    odd.run_id = "run 1&x".into();
    assert_eq!(
        odd.line_for(ShellSyntax::Cmd, false),
        r#""C:\luvus.exe" __automation-worker t1 automation_1 "run 1&x""#
    );
}

#[test]
fn automation_worker_line_for_posix_shells_single_quotes() {
    let launch = worker_launch("/opt/my luvus/it's/luvus");
    assert_eq!(
        launch.line_for(ShellSyntax::Posix, true),
        r"LUVUS_TASK_ID=t1 '/opt/my luvus/it'\''s/luvus' __automation-worker t1 automation_1 run_1"
    );
    // Git Bash on Windows keeps the prefix-free form used before.
    assert_eq!(
        worker_launch(r"C:\Program Files\Luvus\luvus.exe").line_for(ShellSyntax::Posix, false),
        r"'C:'\\'Program Files'\\'Luvus'\\'luvus.exe' __automation-worker t1 automation_1 run_1"
    );
    let mut odd = worker_launch("/bin/luvus");
    odd.task_id = "t 1".into();
    assert_eq!(
        odd.line_for(ShellSyntax::Posix, true),
        "LUVUS_TASK_ID='t 1' '/bin/luvus' __automation-worker 't 1' automation_1 run_1"
    );
}

#[test]
fn manual_runner_line_matches_the_shell_family() {
    if cfg!(windows) {
        assert_eq!(
            manual_agent_runner_line("pwsh"),
            "& \"$env:LUVUS_BIN_PATH\" __task-worker"
        );
        assert_eq!(
            manual_agent_runner_line("powershell.exe"),
            "& \"$env:LUVUS_BIN_PATH\" __task-worker"
        );
        assert_eq!(
            manual_agent_runner_line("cmd.exe"),
            "\"%LUVUS_BIN_PATH%\" __task-worker"
        );
    }
    assert_eq!(
        manual_agent_runner_line("bash"),
        "\"$LUVUS_BIN_PATH\" __task-worker"
    );
    assert_eq!(
        manual_agent_runner_line("/run/current-system/sw/bin/nu"),
        "run-external $env.LUVUS_BIN_PATH __task-worker"
    );
}

#[test]
fn start_picker_agents_follow_the_builtin_registry() {
    let choices = agent_choices();
    let agents = &choices[..choices.len() - 1];
    assert_eq!(
        agents.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        crate::agent::registry::local_task_descriptors()
            .map(|descriptor| descriptor.id)
            .collect::<Vec<_>>()
    );
    assert!(agents.iter().all(|(_, command)| command.is_some()));
    assert_eq!(choices.last(), Some(&("shell", None)));
    assert!(choices.contains(&("cursor", Some("cursor"))));
    assert!(choices.contains(&("kiro", Some("kiro"))));
    assert_eq!(
        task_agent_choices(),
        crate::agent::registry::local_task_descriptors()
            .map(|descriptor| descriptor.id)
            .collect::<Vec<_>>()
    );
    assert!(!task_agent_choices().contains(&"arc-studio"));
}

#[test]
fn gate_command_runner_reports_exit_and_output() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    assert_eq!(run_gate_command(dir, "exit 0", &cancelled).0, Some(0));
    assert_eq!(run_gate_command(dir, "exit 7", &cancelled).0, Some(7));
    let (code, out) = run_gate_command(dir, "echo hello", &cancelled);
    assert_eq!(code, Some(0));
    assert!(out.contains("hello"));
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
#[test]
fn gate_command_runner_terminates_a_detached_session() {
    let executable = ShellSyntax::Posix.quote(&std::env::current_exe().unwrap().to_string_lossy());
    let command = format!(
        "LUVUS_GATE_DETACH_HELPER=1 {executable} --exact app::board::tests::gate_detached_child_helper & sleep 0.05; exit 0"
    );
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    let started = std::time::Instant::now();
    for _ in 0..3 {
        let (code, out) = run_gate_command(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
            &command,
            &cancelled,
        );
        assert_eq!(code, Some(0));
        assert!(out.contains("detached-helper-ready"));
    }
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "an escaped descendant kept the gate output pipe open"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
#[test]
fn gate_detached_child_helper() {
    use std::io::Write;

    if std::env::var_os("LUVUS_GATE_DETACH_HELPER").is_none() {
        return;
    }
    assert!(unsafe { libc::setsid() } >= 0);
    writeln!(std::io::stdout(), "detached-helper-ready").unwrap();
    std::io::stdout().flush().unwrap();
    std::thread::sleep(std::time::Duration::from_secs(30));
}

#[test]
fn gate_command_cancellation_terminates_the_process_tree() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let cancelled = std::sync::atomic::AtomicBool::new(true);
    let command = if cfg!(windows) {
        "ping -n 31 127.0.0.1 >NUL"
    } else {
        "sleep 30"
    };
    let started = std::time::Instant::now();
    let (code, out) = run_gate_command(dir, command, &cancelled);
    assert_eq!(code, None);
    assert!(out.contains("gate cancelled"));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "cancellation must not wait for the gate command"
    );
}

#[test]
fn no_gate_completes_immediately() {
    let _env = crate::persist::test_env("gate0");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.orch.add_task("x".into(), vec![], vec![], None).unwrap();
    assert_eq!(app.complete_task("t1"), Ok(false));
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Done
    );
}

#[test]
fn gate_pass_marks_done_and_gate_fail_holds_at_review() {
    let _env = crate::persist::test_env("gate1");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let focus = app.layout().focus;

    // A gated task: `done` launches the gate async and holds at Running.
    app.orch
        .add_task("x".into(), vec![], vec![], Some("true".into()))
        .unwrap();
    app.orch.claim("t1", focus.0).unwrap();
    assert_eq!(app.complete_task("t1"), Ok(true));
    let passing_run = app.task_gates_inflight["t1"].run;
    assert_eq!(
        app.complete_task("t1"),
        Err((
            "gate_running".into(),
            "quality gate is already running for t1".into()
        ))
    );
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Running
    );
    // A passing gate finalizes it to Done.
    app.task_gate_finished("t1", passing_run, Some(0), String::new());
    assert!(!app.task_gates_inflight.contains_key("t1"));
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Done
    );

    // A failing gate holds the task at Review and records the output.
    app.orch
        .add_task("y".into(), vec![], vec![], Some("false".into()))
        .unwrap();
    assert_eq!(app.complete_task("t2"), Ok(true));
    let failing_run = app.task_gates_inflight["t2"].run;
    app.task_gate_finished("t2", failing_run, Some(1), "boom\n".into());
    let t2 = app.orch.task("t2").unwrap();
    assert_eq!(t2.status, crate::orch::TaskStatus::Review);
    assert!(t2.outputs.iter().any(|o| o.contains("gate failed")));
}

#[test]
fn stale_gate_result_cannot_finish_a_retried_attempt() {
    let _env = crate::persist::test_env("gate-retry-fence");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.orch
        .add_task("retry".into(), vec![], vec![], Some("true".into()))
        .unwrap();

    assert_eq!(app.complete_task("t1"), Ok(true));
    let first_run = app.task_gates_inflight["t1"].run;
    app.orch
        .set_status("t1", crate::orch::TaskStatus::Review)
        .unwrap();
    let retry = app.retry_task("t1").unwrap();
    assert!(matches!(retry, TaskRetryResult::Task(_)));
    assert!(app.task_gates_inflight["t1"]
        .cancelled
        .load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(
        app.complete_task("t1"),
        Err((
            "gate_running".into(),
            "quality gate is stopping for t1".into()
        ))
    );

    app.task_gate_finished("t1", first_run, None, "gate cancelled".into());
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Queued
    );

    assert_eq!(app.complete_task("t1"), Ok(true));
    let second_run = app.task_gates_inflight["t1"].run;
    assert_ne!(second_run, first_run);
    app.task_gate_finished("t1", first_run, Some(0), String::new());
    assert_eq!(
        app.task_gates_inflight.get("t1").map(|active| active.run),
        Some(second_run)
    );
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Running
    );
    app.task_gate_finished("t1", second_run, Some(0), String::new());
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Done
    );
}

/// Issue #429, cause 2: a second `task done` while the first gate is still
/// running must not start another gate for the same task.
#[test]
fn a_second_done_while_a_gate_runs_is_refused() {
    let _env = crate::persist::test_env("gate-429-second-done");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.orch
        .add_task("gate race".into(), vec![], vec![], Some("true".into()))
        .unwrap();

    assert_eq!(app.complete_task("t1"), Ok(true));
    let first_run = app.task_gates_inflight["t1"].run;
    assert_eq!(
        app.complete_task("t1"),
        Err((
            "gate_running".into(),
            "quality gate is already running for t1".into()
        ))
    );
    assert_eq!(
        app.task_gates_inflight["t1"].run, first_run,
        "the refused call must not replace the running gate"
    );

    app.task_gate_finished("t1", first_run, Some(0), String::new());
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Done
    );
    assert!(app.task_gates_inflight.is_empty());
}

/// Issue #429, cause 1: a gate result that lands after its task merged must
/// leave the task merged. A failing result used to reopen it for review,
/// and a passing one must not re-complete it either. Neither may add a
/// "gate failed" note to a task that was integrated.
#[test]
fn a_gate_result_after_merge_leaves_the_task_merged() {
    for (code, outcome) in [(Some(1), "failing"), (Some(0), "passing")] {
        let _env = crate::persist::test_env("gate-429-after-merge");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch
            .add_task("gate race".into(), vec![], vec![], Some("true".into()))
            .unwrap();
        assert_eq!(app.complete_task("t1"), Ok(true));
        let run = app.task_gates_inflight["t1"].run;
        let outputs_before = app.orch.task("t1").unwrap().outputs.len();

        // The task is integrated while this gate is still in flight.
        app.orch
            .set_status("t1", crate::orch::TaskStatus::Merged)
            .unwrap();
        app.task_gate_finished("t1", run, code, "late gate output".into());

        let task = app.orch.task("t1").unwrap();
        assert_eq!(
            task.status,
            crate::orch::TaskStatus::Merged,
            "a late {outcome} gate changed a merged task"
        );
        assert_eq!(
            task.outputs.len(),
            outputs_before,
            "a late {outcome} gate annotated a merged task"
        );
        assert!(
            app.task_gates_inflight.is_empty(),
            "the finished gate must not stay registered"
        );
    }
}

#[test]
fn releasing_a_task_invalidates_its_running_gate() {
    let _env = crate::persist::test_env("gate-release-fence");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.orch
        .add_task("release".into(), vec![], vec![], Some("true".into()))
        .unwrap();

    assert_eq!(app.complete_task("t1"), Ok(true));
    let released_run = app.task_gates_inflight["t1"].run;
    app.release_task_to_queue("t1").unwrap();
    assert!(app.task_gates_inflight["t1"]
        .cancelled
        .load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(
        app.complete_task("t1"),
        Err((
            "gate_running".into(),
            "quality gate is stopping for t1".into()
        ))
    );
    app.task_gate_finished("t1", released_run, None, "gate cancelled".into());
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Queued
    );

    assert_eq!(app.complete_task("t1"), Ok(true));
    let current_run = app.task_gates_inflight["t1"].run;
    app.task_gate_finished("t1", released_run, Some(0), String::new());
    assert_eq!(
        app.task_gates_inflight.get("t1").map(|active| active.run),
        Some(current_run)
    );
    app.task_gate_finished("t1", current_run, Some(0), String::new());
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Done
    );
}

#[test]
fn deleting_a_blocked_task_cancels_its_running_gate() {
    let _env = crate::persist::test_env("gate-delete-fence");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.orch
        .add_task("delete".into(), vec![], vec![], Some("true".into()))
        .unwrap();

    assert_eq!(app.complete_task("t1"), Ok(true));
    let run = app.task_gates_inflight["t1"].run;
    app.orch
        .set_status("t1", crate::orch::TaskStatus::Blocked)
        .unwrap();

    app.orch_cursor = 0;
    app.orch_action_delete();

    assert!(app.orch.task("t1").is_none());
    assert!(app.task_gates_inflight["t1"]
        .cancelled
        .load(std::sync::atomic::Ordering::Acquire));
    app.task_gate_finished("t1", run, None, "gate cancelled".into());
    assert!(!app.task_gates_inflight.contains_key("t1"));
    assert!(app.orch.task("t1").is_none());
}

#[test]
fn matching_gate_result_settles_a_temporarily_blocked_task() {
    let _env = crate::persist::test_env("gate-blocked-result");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.orch
        .add_task("blocked".into(), vec![], vec![], Some("false".into()))
        .unwrap();

    assert_eq!(app.complete_task("t1"), Ok(true));
    let run = app.task_gates_inflight["t1"].run;
    app.orch
        .set_status("t1", crate::orch::TaskStatus::Blocked)
        .unwrap();
    app.task_gate_finished("t1", run, Some(7), "failed while blocked".into());

    let task = app.orch.task("t1").unwrap();
    assert_eq!(task.status, crate::orch::TaskStatus::Review);
    assert!(task
        .outputs
        .iter()
        .any(|line| line.contains("failed while blocked")));
}

#[test]
fn board_cursor_navigates_and_acts_on_the_selected_task() {
    let _env = crate::persist::test_env("boardui");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.orch.add_task("a".into(), vec![], vec![], None).unwrap(); // t1
    app.orch.add_task("b".into(), vec![], vec![], None).unwrap(); // t2
    app.open_orch_board();
    let k = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);

    // j/k move the selection cursor.
    assert_eq!(app.orch_cursor, 0);
    app.handle_orch_key(k('j'));
    assert_eq!(app.orch_cursor, 1);
    app.handle_orch_key(k('k'));
    assert_eq!(app.orch_cursor, 0);

    // `d` completes the selected (no-gate) task straight from the UI.
    app.handle_orch_key(k('d'));
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Done
    );

    // Select t2, claim it, then `x` releases it — all without the CLI.
    app.handle_orch_key(k('j'));
    app.orch.claim("t2", 1).unwrap();
    app.handle_orch_key(k('x'));
    assert_eq!(app.orch.task("t2").unwrap().assignee, None);
}

#[test]
fn new_task_form_creates_a_task_from_the_ui() {
    let _env = crate::persist::test_env("orchform");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_orch_board();
    let k = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);

    // `a` on the board opens the form.
    app.handle_orch_key(k('a'));
    assert!(app.orch_form.is_some());

    // Task is selected first with Title focused; Down advances to Paths.
    for c in "auth".chars() {
        app.handle_orch_form_key(k(c));
    }
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    for c in "src/auth/**".chars() {
        app.handle_orch_form_key(k(c));
    }
    for _ in 0..4 {
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    assert_eq!(
        app.orch_form.as_ref().unwrap().field,
        crate::app::OrchFormField::Prompt
    );
    for c in "Implement token validation".chars() {
        app.handle_orch_form_key(k(c));
    }
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    for c in "Cover rollback behavior".chars() {
        app.handle_orch_form_key(k(c));
    }
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    assert!(
        app.orch_form.is_none(),
        "form closes after a successful submit"
    );
    let t = app.orch.task("t1").expect("task was created from the UI");
    assert_eq!(t.title, "auth");
    assert_eq!(t.paths, vec!["src/auth/**".to_string()]);
    assert_eq!(
        t.prompt.as_deref(),
        Some("Implement token validation\nCover rollback behavior")
    );
}

#[test]
fn immediate_task_form_honors_its_selected_run_mode() {
    let _env = crate::persist::test_env("orchform-now-mode");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.orch_flow_mode = TaskWorkerMode::Worktree;
    app.orch_form = Some(crate::app::OrchForm {
        kind: crate::app::OrchFormKind::Task,
        title: "shared review".into(),
        prompt: "Review the active workspace.".into(),
        agent: task_agent_choices()[0].into(),
        mode: TaskWorkerMode::Workspace,
        start: crate::app::OrchFormStart::Now,
        ..crate::app::OrchForm::default()
    });

    app.submit_orch_form();

    assert!(app.orch_form.is_none(), "successful submission closes");
    let task = app.orch.task("t1").expect("form created a task");
    assert_eq!(task.worker_mode, Some(TaskWorkerMode::Workspace));
    assert!(
        task.workspace_worker.is_some(),
        "the form mode, not the board default, controls the launch"
    );
}

#[test]
fn new_task_form_requires_a_title() {
    let _env = crate::persist::test_env("orchform2");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_orch_form();
    // Submitting an empty title keeps the form open with an error.
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.orch_form.as_ref().is_some_and(|f| f.error.is_some()));
    assert!(app.orch.tasks.is_empty());
}

#[test]
fn creation_form_separates_task_and_automation_fields() {
    let _env = crate::persist::test_env("orch-form-kinds");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_orch_board();
    app.orch_flow_mode = TaskWorkerMode::Workspace;

    app.open_orch_form();
    let form = app.orch_form.as_ref().unwrap();
    assert_eq!(form.kind, crate::app::OrchFormKind::Task);
    assert!(form.fields().contains(&crate::app::OrchFormField::Deps));
    assert!(!form.fields().contains(&crate::app::OrchFormField::Schedule));

    app.orch_activate_hit(crate::app::OrchHit::FormKind(
        crate::app::OrchFormKind::Automation,
    ));
    let form = app.orch_form.as_ref().unwrap();
    assert_eq!(form.kind, crate::app::OrchFormKind::Automation);
    assert_eq!(form.start, crate::app::OrchFormStart::Once);
    assert!(jiff::tz::db().get(&form.timezone).is_ok());
    assert_eq!(
        form.agent,
        automation_agent_choices_for(crate::automation::AutomationAccess::Workspace)[0]
    );
    assert_eq!(form.mode, TaskWorkerMode::Workspace);
    assert!(crate::automation::parse_local_instant(&form.schedule, &form.timezone).is_ok());
    assert_eq!(form.field, crate::app::OrchFormField::Title);
    assert!(!form.fields().contains(&crate::app::OrchFormField::Deps));
    assert!(form.fields().contains(&crate::app::OrchFormField::RunIn));
    assert!(form.fields().contains(&crate::app::OrchFormField::Access));
    assert_eq!(form.access, crate::automation::AutomationAccess::Workspace);
    assert!(form.fields().contains(&crate::app::OrchFormField::Schedule));

    app.orch_form = None;
    app.orch_view = crate::app::OrchView::Automations;
    app.open_orch_form();
    assert_eq!(
        app.orch_form.as_ref().unwrap().kind,
        crate::app::OrchFormKind::Automation
    );
}

#[test]
fn automation_form_selects_a_live_agent_and_preserves_both_drafts() {
    let _env = crate::persist::test_env("orch-form-active-agent");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = *app.panes.keys().next().unwrap();
    app.status.get_mut(&pane).unwrap().agent = "codex".into();
    app.orch_view = crate::app::OrchView::Automations;
    app.open_orch_form();

    let form = app.orch_form.as_ref().unwrap();
    assert_eq!(form.active_agents.len(), 1);
    assert_eq!(form.active_agents[0].pane, pane);
    assert_eq!(form.active_agents[0].agent, "codex");
    assert_eq!(form.active_agents[0].terminal_id.len(), 32);

    {
        let form = app.orch_form.as_mut().unwrap();
        form.title = "existing title".into();
        form.prompt = "continue here".into();
        form.field = crate::app::OrchFormField::Target;
    }
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    let form = app.orch_form.as_ref().unwrap();
    assert_eq!(
        form.automation_target,
        crate::app::OrchAutomationTarget::ActiveAgent
    );
    assert!(form
        .fields()
        .contains(&crate::app::OrchFormField::ActiveAgent));
    assert!(!form.fields().contains(&crate::app::OrchFormField::RunIn));
    assert!(!form.fields().contains(&crate::app::OrchFormField::Access));

    app.handle_orch_form_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    app.orch_form.as_mut().unwrap().title = "task title".into();
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    let form = app.orch_form.as_ref().unwrap();
    assert_eq!(form.title, "existing title");
    assert_eq!(form.prompt, "continue here");
    assert_eq!(
        form.automation_target,
        crate::app::OrchAutomationTarget::ActiveAgent
    );
}

#[test]
fn creation_form_uses_tab_for_type_and_arrows_for_fields() {
    let _env = crate::persist::test_env("orch-form-navigation");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_orch_form();

    assert_eq!(
        app.orch_form.as_ref().unwrap().field,
        crate::app::OrchFormField::Title
    );
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(
        app.orch_form.as_ref().unwrap().field,
        crate::app::OrchFormField::Paths
    );
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(
        app.orch_form.as_ref().unwrap().field,
        crate::app::OrchFormField::Deps
    );
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(
        app.orch_form.as_ref().unwrap().field,
        crate::app::OrchFormField::Paths
    );

    app.handle_orch_form_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    let form = app.orch_form.as_ref().unwrap();
    assert_eq!(form.kind, crate::app::OrchFormKind::Automation);
    assert_eq!(form.field, crate::app::OrchFormField::Title);

    app.orch_form.as_mut().unwrap().field = crate::app::OrchFormField::Schedule;
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    let form = app.orch_form.as_ref().unwrap();
    assert_eq!(form.kind, crate::app::OrchFormKind::Task);
    assert_eq!(form.field, crate::app::OrchFormField::Paths);

    app.orch_form.as_mut().unwrap().field = crate::app::OrchFormField::Start;
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(
        app.orch_form.as_ref().unwrap().start,
        crate::app::OrchFormStart::Now
    );

    {
        let form = app.orch_form.as_mut().unwrap();
        form.set_kind(crate::app::OrchFormKind::Automation);
        form.field = crate::app::OrchFormField::Start;
    }
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(
        app.orch_form.as_ref().unwrap().start,
        crate::app::OrchFormStart::Hourly
    );
    assert_eq!(app.orch_form.as_ref().unwrap().schedule, "00");
    app.orch_form.as_mut().unwrap().field = crate::app::OrchFormField::Schedule;
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Char('0'), KeyModifiers::NONE));
    assert_eq!(app.orch_form.as_ref().unwrap().schedule, "30");
    app.orch_form.as_mut().unwrap().field = crate::app::OrchFormField::Start;
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    assert_eq!(
        app.orch_form.as_ref().unwrap().start,
        crate::app::OrchFormStart::Once
    );
    assert!(app.orch_form.as_ref().unwrap().schedule.contains(' '));

    app.orch_form.as_mut().unwrap().field = crate::app::OrchFormField::Agent;
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(
        app.orch_form.as_ref().unwrap().agent,
        task_agent_choices()[1]
    );
    app.orch_form.as_mut().unwrap().field = crate::app::OrchFormField::RunIn;
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert_eq!(
        app.orch_form.as_ref().unwrap().mode,
        TaskWorkerMode::Workspace
    );

    {
        let form = app.orch_form.as_mut().unwrap();
        form.agent = "fx".into();
        form.field = crate::app::OrchFormField::Access;
    }
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    let form = app.orch_form.as_ref().unwrap();
    assert_eq!(form.access, crate::automation::AutomationAccess::ReadOnly);
    assert_eq!(form.agent, "fx");
    assert!(!automation_agent_supports(&form.agent, form.access));

    app.orch_activate_hit(crate::app::OrchHit::FormField(
        crate::app::OrchFormField::Access,
    ));
    assert_eq!(
        app.orch_form.as_ref().unwrap().access,
        crate::automation::AutomationAccess::Workspace
    );
}

#[test]
fn automation_agent_picker_keeps_all_launch_capable_agents_visible() {
    use crate::automation::AutomationAccess;

    assert_eq!(automation_agent_choices().len(), 19);
    assert!(automation_agent_choices().contains(&"kilo"));
    assert!(automation_agent_choices().contains(&"devin"));
    assert!(automation_agent_choices().contains(&"pi"));
    assert!(!automation_agent_choices().contains(&"antigravity"));
    assert!(!automation_agent_choices().contains(&"amp"));

    let mut form = crate::app::OrchForm::for_kind(crate::app::OrchFormKind::Automation);
    form.access = AutomationAccess::ReadOnly;
    form.agent = "opencode".into();
    form.field = crate::app::OrchFormField::Agent;
    form.cycle_choice(false);

    assert_eq!(form.agent, "copilot");
    assert_eq!(form.access, AutomationAccess::ReadOnly);
    assert!(automation_agent_supports(&form.agent, form.access));
    assert!(automation_agent_supports(
        "opencode2",
        AutomationAccess::FullAccess
    ));
}

#[test]
fn automation_form_rejects_an_incompatible_visible_agent() {
    let _env = crate::persist::test_env("orch-automation-access-mismatch");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    app.open_orch_board();
    app.orch_form = Some(crate::app::OrchForm {
        kind: crate::app::OrchFormKind::Automation,
        title: "OpenCode review".into(),
        prompt: "Review the workspace.".into(),
        agent: "opencode".into(),
        access: crate::automation::AutomationAccess::ReadOnly,
        start: crate::app::OrchFormStart::Daily,
        schedule: "08:00".into(),
        timezone: "Asia/Makassar".into(),
        mode: TaskWorkerMode::Workspace,
        ..crate::app::OrchForm::default()
    });

    app.submit_orch_form();

    let form = app
        .orch_form
        .as_ref()
        .expect("an invalid access choice keeps the form open");
    assert!(form
        .error
        .as_deref()
        .is_some_and(|error| error.contains("does not support read only")));
    assert!(app.automation.automations.is_empty());
    assert!(app.orch.tasks.is_empty());
}

#[test]
fn task_and_automation_prompt_shift_enter_insert_a_newline_without_submitting() {
    let _env = crate::persist::test_env("orch-form-multiline-prompt");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.orch_form = Some(crate::app::OrchForm {
        kind: crate::app::OrchFormKind::Task,
        field: crate::app::OrchFormField::Prompt,
        prompt: "Review the changes".into(),
        ..crate::app::OrchForm::default()
    });

    app.handle_orch_form_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    for value in "and report risks".chars() {
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Char(value), KeyModifiers::NONE));
    }

    let form = app
        .orch_form
        .as_ref()
        .expect("Shift+Enter keeps the task form open");
    assert_eq!(form.prompt, "Review the changes\nand report risks");
    assert!(app.automation.automations.is_empty());
    assert!(app.orch.tasks.is_empty());

    app.handle_orch_form_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
    assert_eq!(
        app.orch_form.as_ref().unwrap().prompt,
        "Review the changes\nand report risks\n",
        "Alt+Enter is the ESC-CR fallback used when a terminal cannot report Shift+Enter"
    );

    app.orch_form.as_mut().unwrap().kind = crate::app::OrchFormKind::Automation;
    app.handle_orch_form_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    assert!(app.orch_form.as_ref().unwrap().prompt.ends_with("\n\n"));
}

#[test]
fn creation_form_preserves_independent_task_and_automation_drafts() {
    let mut form = crate::app::OrchForm::for_kind(crate::app::OrchFormKind::Automation);
    form.title = "scheduled review".into();
    form.prompt = "Review the release.".into();
    form.agent = "codex".into();
    form.mode = TaskWorkerMode::Workspace;
    form.access = crate::automation::AutomationAccess::ReadOnly;
    form.start = crate::app::OrchFormStart::Daily;
    form.schedule = "08:30".into();
    form.schedule_prefilled = false;
    form.timezone = "Asia/Makassar".into();
    form.paths = "src/**".into();
    form.gate = "cargo test".into();
    form.field = crate::app::OrchFormField::Agent;

    form.set_kind(crate::app::OrchFormKind::Task);
    form.title = "manual fix".into();
    form.paths = "tests/**".into();
    form.deps = "t1".into();
    form.start = crate::app::OrchFormStart::Now;
    form.agent = "claude".into();
    form.prompt = "Fix the regression.".into();
    form.field = crate::app::OrchFormField::Prompt;

    form.set_kind(crate::app::OrchFormKind::Automation);
    assert_eq!(form.title, "scheduled review");
    assert_eq!(form.prompt, "Review the release.");
    assert_eq!(form.agent, "codex");
    assert_eq!(form.mode, TaskWorkerMode::Workspace);
    assert_eq!(form.access, crate::automation::AutomationAccess::ReadOnly);
    assert_eq!(form.start, crate::app::OrchFormStart::Daily);
    assert_eq!(form.schedule, "08:30");
    assert!(!form.schedule_prefilled);
    assert_eq!(form.timezone, "Asia/Makassar");
    assert_eq!(form.paths, "src/**");
    assert_eq!(form.gate, "cargo test");
    assert_eq!(form.field, crate::app::OrchFormField::Agent);

    form.set_kind(crate::app::OrchFormKind::Task);
    assert_eq!(form.title, "manual fix");
    assert_eq!(form.paths, "tests/**");
    assert_eq!(form.deps, "t1");
    assert_eq!(form.start, crate::app::OrchFormStart::Now);
    assert_eq!(form.agent, "claude");
    assert_eq!(form.prompt, "Fix the regression.");
    assert_eq!(form.field, crate::app::OrchFormField::Prompt);
}

#[test]
fn new_task_form_can_arm_a_timezone_safe_automation() {
    let _env = crate::persist::test_env("orch-automation-form");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    app.open_orch_board();
    app.orch_form = Some(crate::app::OrchForm {
        kind: crate::app::OrchFormKind::Automation,
        title: "Morning review".into(),
        prompt: "Review the workspace and report risks.".into(),
        agent: "CODEX".into(),
        start: crate::app::OrchFormStart::Daily,
        schedule: "08:00".into(),
        timezone: "Asia/Makassar".into(),
        mode: TaskWorkerMode::Workspace,
        ..crate::app::OrchForm::default()
    });

    app.handle_orch_form_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    assert!(app.orch_form.is_none());
    assert_eq!(app.orch_view, crate::app::OrchView::Automations);
    let automation = app.automation.automation("a1").unwrap();
    assert_eq!(automation.task.agent_id, "codex");
    assert_eq!(automation.task.mode, TaskWorkerMode::Workspace);
    assert_eq!(
        automation.task.access,
        crate::automation::AutomationAccess::Workspace
    );
    assert!(matches!(
        &automation.trigger,
        crate::automation::Trigger::Daily { timezone, .. }
            if timezone == "Asia/Makassar"
    ));
    assert!(
        app.orch.tasks.is_empty(),
        "future work is not a sleeping task"
    );
}

#[test]
fn board_durable_target_waits_for_fresh_readiness_evidence() {
    let _env = crate::persist::test_env("orch-automation-durable-readiness");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    let pane = app.layout().focus;
    app.status.get_mut(&pane).unwrap().agent = "codex".into();
    app.status.get_mut(&pane).unwrap().agent_session = Some(AgentSession {
        agent: "codex".into(),
        session_id: "board-native-session".into(),
    });
    app.proc_scan_inflight = true;
    let terminal_id = app
        .panes
        .get(&pane)
        .and_then(|pane| pane.terminal_runtime())
        .unwrap()
        .terminal_id;
    let workspace_id = app.workspace_of_pane(pane).unwrap().id.clone();

    app.submit_scheduled_orch_task(
        "Continue review".into(),
        "Check the latest changes.".into(),
        "codex".into(),
        crate::app::OrchAutomationTarget::ActiveAgent,
        Some(crate::app::OrchActiveAgent {
            pane,
            terminal_id,
            agent: "codex".into(),
            workspace_id,
            label: "codex".into(),
        }),
        TaskWorkerMode::Workspace,
        crate::automation::AutomationAccess::Workspace,
        crate::app::OrchFormStart::Daily,
        "08:00".into(),
        "Asia/Makassar".into(),
        Vec::new(),
        None,
        None,
    )
    .unwrap();

    assert_eq!(
        app.automation.active_target_states.get("a1"),
        Some(&crate::automation::ActiveTargetState::Restoring)
    );
    assert!(!app.automation.ready_active_targets.contains("a1"));
    assert!(app.proc_scan_demand_panes_inflight.contains(&pane));
}

#[test]
fn form_schedule_choices_parse_local_wall_clock_inputs() {
    let local_once = parse_orch_schedule(
        crate::app::OrchFormStart::Once,
        "2026-09-03 08:00",
        "Asia/Makassar",
        1,
    )
    .unwrap();
    let expected_once = crate::automation::parse_utc_instant("2026-09-03T00:00:00Z").unwrap();
    assert_eq!(
        local_once,
        crate::automation::Trigger::Once {
            at_utc: expected_once
        }
    );

    let now = crate::automation::parse_utc_instant("2026-09-03T00:12:30Z").unwrap();
    assert_eq!(
        parse_orch_schedule(
            crate::app::OrchFormStart::Hourly,
            "15",
            "Asia/Makassar",
            now,
        )
        .unwrap(),
        crate::automation::Trigger::Interval {
            every_seconds: 3_600,
            anchor_utc: now + 150,
        }
    );
    assert_eq!(
        parse_orch_schedule(
            crate::app::OrchFormStart::Daily,
            "08:30",
            "Asia/Makassar",
            now,
        )
        .unwrap(),
        crate::automation::Trigger::Daily {
            timezone: "Asia/Makassar".into(),
            second_of_day: 8 * 3_600 + 30 * 60,
        }
    );
    assert_eq!(
        parse_orch_schedule(
            crate::app::OrchFormStart::Weekly,
            "mon,fri 09:45",
            "Asia/Makassar",
            now,
        )
        .unwrap(),
        crate::automation::Trigger::Weekly {
            timezone: "Asia/Makassar".into(),
            weekdays: vec![1, 5],
            second_of_day: 9 * 3_600 + 45 * 60,
        }
    );
}

#[test]
fn automation_form_shows_detected_timezone_beside_start() {
    let _env = crate::persist::test_env("orch-automation-form-render");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    app.open_orch_board();
    app.orch_view = crate::app::OrchView::Automations;
    app.open_orch_form();
    {
        let form = app.orch_form.as_mut().unwrap();
        form.timezone = "Asia/Makassar".into();
        form.schedule = "2026-09-03 14:00".into();
    }

    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let rendered: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();

    assert!(rendered.contains("Once later"));
    assert!(rendered.contains("Once later · Asia/Makassar"));
    assert!(rendered.contains("run in"));
    assert!(rendered.contains("worktree"));
    assert!(rendered.contains("2026-09-03 14:00"));
    assert!(rendered.contains(task_agent_choices()[0]));
    assert!(rendered.contains("switch type"));
    let schedule = app
        .active_frame
        .orch_hits
        .iter()
        .find_map(|(hit, rect)| {
            matches!(
                hit,
                crate::app::OrchHit::FormField(crate::app::OrchFormField::Schedule)
            )
            .then_some(*rect)
        })
        .unwrap();
    let prompt = app
        .active_frame
        .orch_hits
        .iter()
        .find_map(|(hit, rect)| {
            matches!(
                hit,
                crate::app::OrchHit::FormField(crate::app::OrchFormField::Prompt)
            )
            .then_some(*rect)
        })
        .unwrap();
    assert_eq!(prompt.height, 3);
    assert!(prompt.y > schedule.y);
}

#[test]
fn automation_view_is_keyboard_and_mouse_addressable() {
    let _env = crate::persist::test_env("orch-automation-view");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(110, 28, tx).unwrap();
    let workspace_id = app.workspaces[0].id.clone();
    app.automation
        .create(
            crate::automation::CreateAutomation {
                name: "Review".into(),
                enabled: true,
                trigger: crate::automation::Trigger::Daily {
                    timezone: "UTC".into(),
                    second_of_day: 0,
                },
                target: crate::automation::AutomationTarget::NewWorker,
                task: crate::automation::TaskTemplate {
                    title: "Review".into(),
                    prompt: "Review changes".into(),
                    agent_id: "codex".into(),
                    workspace_id,
                    mode: TaskWorkerMode::Workspace,
                    access: crate::automation::AutomationAccess::Workspace,
                    paths: Vec::new(),
                    gate: None,
                },
                policy: crate::automation::AutomationPolicy::default(),
            },
            None,
            crate::automation::unix_now(),
        )
        .unwrap();
    app.open_orch_board();
    app.handle_orch_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.orch_view, crate::app::OrchView::Automations);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 28)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let rendered: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(rendered.contains("daily 00:00"));
    assert!(!rendered.contains("daily 00:00 UTC"));
    assert!(app
        .active_frame
        .orch_hits
        .iter()
        .any(|(hit, _)| matches!(hit, crate::app::OrchHit::Automation(id) if id == "a1")));
    assert!(rendered.contains("AUTOMATIONS BETA"));
    app.handle_orch_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE));
    assert_eq!(app.orch_detail.as_deref(), Some("a1"));
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let detail: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(detail.contains("next 5"));
    assert!(detail.contains("Review changes"));
    app.handle_orch_detail_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    let scheduled = app
        .active_frame
        .automation_rects
        .iter()
        .find(|(id, _)| id == "a1")
        .unwrap()
        .1;
    app.handle_event(AppEvent::Mouse(ratatui::crossterm::event::MouseEvent {
        kind: ratatui::crossterm::event::MouseEventKind::Down(
            ratatui::crossterm::event::MouseButton::Left,
        ),
        column: scheduled.x + 1,
        row: scheduled.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(app.orch_detail.as_deref(), Some("a1"));
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    assert!(!app
        .active_frame
        .orch_hits
        .iter()
        .any(|(hit, _)| matches!(hit, crate::app::OrchHit::DetailClose)));
    let modal = app
        .active_frame
        .orch_hits
        .iter()
        .find_map(|(hit, rect)| matches!(hit, crate::app::OrchHit::DetailModal).then_some(*rect))
        .expect("automation detail surface is published");
    app.handle_event(AppEvent::Mouse(ratatui::crossterm::event::MouseEvent {
        kind: ratatui::crossterm::event::MouseEventKind::Down(
            ratatui::crossterm::event::MouseButton::Left,
        ),
        column: modal.x + 1,
        row: modal.y + 1,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(app.orch_detail.as_deref(), Some("a1"));
    app.handle_event(AppEvent::Mouse(ratatui::crossterm::event::MouseEvent {
        kind: ratatui::crossterm::event::MouseEventKind::Down(
            ratatui::crossterm::event::MouseButton::Left,
        ),
        column: modal.x.saturating_sub(1),
        row: modal.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(app.orch_detail.is_none());
    app.handle_orch_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
    assert!(!app.automation.automation("a1").unwrap().enabled);
}

#[test]
fn task_menu_is_state_aware_and_keeps_its_original_task() {
    let _env = crate::persist::test_env("orch-menu");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.orch
        .add_task("first".into(), vec![], vec![], None)
        .unwrap();
    app.orch
        .add_task("second".into(), vec![], vec![], None)
        .unwrap();

    let queued = app.orch_menu_items("t1");
    assert!(queued.contains(&crate::app::OrchMenuItem::Start));
    assert!(queued.contains(&crate::app::OrchMenuItem::Details));
    assert!(queued.contains(&crate::app::OrchMenuItem::Delete));
    assert!(!queued.contains(&crate::app::OrchMenuItem::Done));
    assert!(!queued.contains(&crate::app::OrchMenuItem::Retry));

    app.orch
        .set_status("t1", crate::orch::TaskStatus::Failed)
        .unwrap();
    let failed = app.orch_menu_items("t1");
    assert!(failed.contains(&crate::app::OrchMenuItem::Retry));

    app.open_orch_menu("t1", 4, 4);
    app.orch_cursor = 1;
    app.orch_menu_action(crate::app::OrchMenuItem::CopyId);
    assert_eq!(app.pending_clipboard.as_deref(), Some("t1"));
    assert_eq!(app.orch_cursor, 0, "the menu stayed bound to t1");
}

#[test]
fn retry_attempts_receive_a_fresh_default_branch() {
    let mut state = crate::orch::OrchState::default();
    let first = state
        .add_task("branch".into(), vec![], vec![], None)
        .unwrap();
    assert_eq!(task_branch_name(&first, None), "luvus/t1");
    state
        .set_status("t1", crate::orch::TaskStatus::Failed)
        .unwrap();
    let retry = state.retry_task("t1").unwrap();
    assert_eq!(task_branch_name(&retry, None), "luvus/t1-retry-2");
    assert_eq!(
        task_branch_name(&retry, Some("feat/custom".into())),
        "feat/custom"
    );
}

#[test]
fn retry_detaches_but_does_not_close_the_previous_worker_pane() {
    let _env = crate::persist::test_env("orch-retry-keeps-pane");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.orch
        .add_task("retry".into(), vec![], vec![], None)
        .unwrap();
    app.orch.claim("t1", pane.0).unwrap();
    app.orch
        .set_status("t1", crate::orch::TaskStatus::Failed)
        .unwrap();

    let result = app.retry_task("t1").unwrap();
    assert!(matches!(result, TaskRetryResult::Task(_)));
    assert!(app.panes.contains_key(&pane));
    assert_eq!(app.orch.task("t1").unwrap().assignee, None);
}

#[test]
fn integration_result_persists_a_terminal_state_and_exact_commit() {
    let _env = crate::persist::test_env("orch-merge-result");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.orch
        .add_task("merge me".into(), vec![], vec![], None)
        .unwrap();
    app.orch
        .add_task("dependent".into(), vec![], vec!["t1".into()], None)
        .unwrap();
    app.orch
        .bind_worktree("t1", Some("/repo/worktree".into()), Some("luvus/t1".into()));
    app.orch
        .set_status("t1", crate::orch::TaskStatus::Done)
        .unwrap();
    assert!(!app.orch.ready("t2"));
    app.orch.begin_merge("t1").unwrap();
    let commit = "a".repeat(40);

    app.task_merge_finished(
        "t1".into(),
        "luvus/t1".into(),
        crate::orch::TaskStatus::Done,
        "luvus/integration".into(),
        Ok(crate::git::local::MergeOutcome::Merged {
            commit: commit.clone(),
        }),
        None,
    );

    let task = app.orch.task("t1").unwrap();
    assert_eq!(task.status, crate::orch::TaskStatus::Merged);
    assert!(app.orch.ready("t2"));
    assert!(task
        .notes
        .last()
        .is_some_and(|note| note.contains(&commit[..12])));
    let menu = app.orch_menu_items("t1");
    assert!(!menu.contains(&crate::app::OrchMenuItem::Merge));
    assert!(!menu.contains(&crate::app::OrchMenuItem::Release));
    assert!(menu.contains(&crate::app::OrchMenuItem::Delete));
}

#[test]
fn integration_conflict_blocks_and_reports_files_to_api() {
    let _env = crate::persist::test_env("orch-merge-conflict");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.orch
        .add_task("conflict".into(), vec![], vec![], None)
        .unwrap();
    app.orch
        .set_status("t1", crate::orch::TaskStatus::Done)
        .unwrap();
    app.orch.begin_merge("t1").unwrap();
    let (reply, response) = std::sync::mpsc::channel();

    app.task_merge_finished(
        "t1".into(),
        "luvus/t1".into(),
        crate::orch::TaskStatus::Done,
        "luvus/integration".into(),
        Ok(crate::git::local::MergeOutcome::Conflict(vec![
            "src/auth.rs".into(),
        ])),
        Some(("merge-1".into(), reply)),
    );

    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Blocked
    );
    assert!(app
        .orch
        .task("t1")
        .unwrap()
        .outputs
        .last()
        .is_some_and(|output| output.contains("src/auth.rs")));
    let response: serde_json::Value = serde_json::from_str(&response.recv().unwrap()).unwrap();
    assert_eq!(response["result"]["outcome"], "conflict");
    assert_eq!(response["result"]["files"][0], "src/auth.rs");
}

#[test]
fn board_render_exposes_only_visible_stable_controls() {
    let _env = crate::persist::test_env("orch-hit-geometry");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 32, tx).unwrap();
    app.orch
        .add_task("first".into(), vec![], vec![], None)
        .unwrap();
    app.open_orch_board();
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 32)).unwrap();

    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    assert!(app
        .active_frame
        .orch_hits
        .iter()
        .any(|(hit, _)| matches!(hit, crate::app::OrchHit::NewTask)));
    assert!(app
        .active_frame
        .orch_hits
        .iter()
        .any(|(hit, _)| matches!(hit, crate::app::OrchHit::Task(id) if id == "t1")));

    app.open_orch_form();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    assert!(app.active_frame.orch_hits.iter().any(|(hit, _)| matches!(
        hit,
        crate::app::OrchHit::FormField(crate::app::OrchFormField::Title)
    )));
    assert!(app.active_frame.orch_hits.iter().any(|(hit, _)| matches!(
        hit,
        crate::app::OrchHit::FormKind(crate::app::OrchFormKind::Task)
    )));
    assert!(app
        .active_frame
        .orch_hits
        .iter()
        .any(|(hit, _)| matches!(hit, crate::app::OrchHit::FormCreate)));
    assert!(!app
        .active_frame
        .orch_hits
        .iter()
        .any(|(hit, _)| matches!(hit, crate::app::OrchHit::Task(_))));
}

#[test]
fn empty_wide_board_uses_the_detail_column_for_the_flow() {
    let _env = crate::persist::test_env("orch-empty-flow");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(180, 32, tx).unwrap();
    app.open_orch_board();
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(180, 32)).unwrap();

    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let rendered: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();

    assert!(rendered.contains("FLOW"));
    assert!(rendered.contains("TASK QUEUE"));
    assert!(rendered.contains("AGENT A"), "{rendered}");
    assert!(rendered.contains("AGENT B"));
    assert!(rendered.contains("WORKTREE A"));
    assert!(rendered.contains("QUALITY GATE"));
    assert!(rendered.contains("pass"));
    assert!(rendered.contains("◆ MERGED"));

    assert!(app.active_frame.orch_hits.iter().any(|(hit, _)| matches!(
        hit,
        crate::app::OrchHit::FlowMode(TaskWorkerMode::Workspace)
    )));
    app.orch_flow_mode = TaskWorkerMode::Workspace;
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let workspace_flow: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(workspace_flow.contains("SHARED CHECKOUT"));
    assert!(workspace_flow.contains("AGENT A"));
    assert!(workspace_flow.contains("AGENT B"));
    assert!(workspace_flow.contains("TAB A"));
    assert!(workspace_flow.contains("TAB B"));
    assert!(workspace_flow.contains('┌'));
    assert!(workspace_flow.contains('┴'));
    assert!(workspace_flow.contains("QUALITY GATE"));
    assert!(workspace_flow.contains("◆ DONE"));
}

#[test]
fn saturated_context_blocks_completion() {
    let _env = crate::persist::test_env("gate2");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.orch.add_task("x".into(), vec![], vec![], None).unwrap();
    // Over the compaction threshold → done is refused.
    app.orch.heartbeat("t1", 0.92).unwrap();
    let error = app.complete_task("t1").unwrap_err();
    assert_eq!(error.0, "needs_compaction");
    assert!(error.1.contains("model context window"));
    assert!(error.1.contains("--context-used"));
    assert_ne!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Done
    );
    // After compacting (context drops), it completes.
    app.orch.heartbeat("t1", 0.4).unwrap();
    assert_eq!(app.complete_task("t1"), Ok(false));
    assert_eq!(
        app.orch.task("t1").unwrap().status,
        crate::orch::TaskStatus::Done
    );
}

/// A temporary Codex store holding one rollout per session in `cwd`.
/// Callers hold `persist::test_env`, which serializes environment edits.
struct FakeCodexHome {
    dir: std::path::PathBuf,
    previous: Option<std::ffi::OsString>,
}

impl FakeCodexHome {
    fn new(tag: &str, cwd: &std::path::Path, sessions: &[&str]) -> Self {
        let dir =
            std::env::temp_dir().join(format!("luvus-worker-codex-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let day = dir.join("sessions/2026/10/08");
        std::fs::create_dir_all(&day).unwrap();
        for id in sessions {
            let meta = serde_json::json!({
                "type": "session_meta",
                "payload": {"id": id, "cwd": cwd, "source": "exec"},
            });
            std::fs::write(
                day.join(format!("rollout-2026-10-08T10-00-00-{id}.jsonl")),
                format!("{meta}\n"),
            )
            .unwrap();
        }
        let previous = std::env::var_os("CODEX_HOME");
        std::env::set_var("CODEX_HOME", &dir);
        Self { dir, previous }
    }
}

impl Drop for FakeCodexHome {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(value) => std::env::set_var("CODEX_HOME", value),
            None => std::env::remove_var("CODEX_HOME"),
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Start a scheduled worker through the production task-start path, with
/// the PTY submit stubbed out so no agent process is launched.
fn start_scheduled_worker(app: &mut App, run_id: &str) -> TaskStartResult {
    let workspace_id = app.ws().id.clone();
    let task = app
        .orch
        .add_task("scheduled".into(), vec![], vec![], None)
        .unwrap();
    app.orch
        .attach_automation(
            &task.id,
            "summarize the readme".into(),
            crate::orch::AutomationProvenance {
                automation_id: "a1".into(),
                run_id: run_id.into(),
                scheduled_at: 10,
            },
        )
        .unwrap();
    app.task_start_impl_with_submit(
        &task.id,
        None,
        Some("codex".into()),
        TaskWorkerMode::Workspace,
        Some(workspace_id),
        Some(crate::automation::AutomationAccess::ReadOnly),
        |_pane, _line| Ok(()),
    )
    .unwrap()
}

fn report_session(app: &mut App, pane: PaneId, agent: &str, session_id: &str) {
    let (reply, _r) = std::sync::mpsc::channel();
    app.handle_api(&crate::ipc::api::ApiRequest {
        id: "1".into(),
        method: "pane.report_session".into(),
        params: serde_json::json!({
            "pane": pane.0.to_string(),
            "agent": agent,
            "session_id": session_id,
        }),
        reply,
    });
    assert!(
        app.status[&pane].agent_session.is_some(),
        "the live report is accepted"
    );
}

/// The session a snapshot will resume in `pane`. A pane left out of the
/// snapshot resumes nothing either.
fn saved_session(snap: &crate::persist::SessionSnapshot, pane: PaneId) -> Option<(String, String)> {
    snap.workspaces
        .iter()
        .flat_map(|workspace| &workspace.tabs)
        .flat_map(|tab| &tab.panes)
        .find(|(raw, _)| *raw == pane.0)
        .and_then(|(_, saved)| saved.agent_session.clone())
}

#[test]
fn a_scheduled_worker_does_not_save_its_reported_session_for_resume() {
    let _env = crate::persist::test_env("worker-reported-session");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let worker = start_scheduled_worker(&mut app, "r1").pane;

    report_session(&mut app, worker, "codex", "worker-session");

    let snap = crate::persist::snapshot(&app);
    assert_eq!(
        saved_session(&snap, worker),
        None,
        "a restart must not reopen the headless run as an interactive session"
    );
}

#[test]
fn a_scheduled_worker_is_not_bound_to_its_discovered_session() {
    let _env = crate::persist::test_env("worker-discovered-session");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let worker = start_scheduled_worker(&mut app, "r1").pane;
    let cwd = app.panes[&worker].cwd.clone();
    let _codex = FakeCodexHome::new("discovered", &cwd, &["worker-exec"]);
    // Detection identified the finished worker from its screen text.
    app.status.get_mut(&worker).unwrap().agent = "codex".into();

    let snap = crate::persist::snapshot(&app);
    assert_eq!(
        saved_session(&snap, worker),
        None,
        "the only session in the worker's directory is still its own run"
    );
}

#[test]
fn an_interactive_pane_does_not_inherit_a_workers_session() {
    let _env = crate::persist::test_env("worker-session-not-inherited");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let interactive = app.layout().focus;
    let worker = start_scheduled_worker(&mut app, "r1").pane;
    let cwd = app.panes[&worker].cwd.clone();
    assert_eq!(
        app.panes[&interactive].cwd, cwd,
        "workspace mode shares the directory"
    );
    let _codex = FakeCodexHome::new("not-inherited", &cwd, &["worker-exec"]);
    app.status.get_mut(&interactive).unwrap().agent = "codex".into();

    // Discovery: the worker's exec rollout is the directory's only session.
    app.status.get_mut(&worker).unwrap().agent = "codex".into();
    let snap = crate::persist::snapshot(&app);
    assert_eq!(saved_session(&snap, interactive), None);
    assert_eq!(saved_session(&snap, worker), None);

    // Report: the worker's own session stays out of discovery as well.
    report_session(&mut app, worker, "codex", "worker-exec");
    let snap = crate::persist::snapshot(&app);
    assert_eq!(saved_session(&snap, interactive), None);
    assert_eq!(saved_session(&snap, worker), None);
}

#[test]
fn a_restored_scheduled_worker_stays_unbound_when_identified_again() {
    let _env = crate::persist::test_env("worker-restored-identity");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let started = start_scheduled_worker(&mut app, "r1");
    let cwd = app.panes[&started.pane].cwd.clone();
    let _codex = FakeCodexHome::new("restored", &cwd, &["worker-exec"]);

    let snap = crate::persist::snapshot(&app);
    assert_eq!(saved_session(&snap, started.pane), None);
    let (tx2, _rx2) = std::sync::mpsc::channel();
    let mut restored = App::from_snapshot(snap, tx2).expect("restore");

    // Pane ids are reallocated on restore; the worker keeps its tab id.
    let Some(worker) = restored
        .workspaces
        .iter()
        .flat_map(|workspace| &workspace.tabs)
        .find(|tab| tab.id == started.tab_id)
        .map(|tab| tab.layout.focus)
    else {
        // Leaving the finished worker out of restore also never resumes it.
        return;
    };
    // The restored screen still shows the run, so detection can name the
    // agent again in the next server lifetime.
    restored.status.get_mut(&worker).unwrap().agent = "codex".into();

    let snap = crate::persist::snapshot(&restored);
    assert_eq!(
        saved_session(&snap, worker),
        None,
        "the second restart must not resume the worker either"
    );
}

#[test]
fn closing_a_scheduled_worker_forgets_it() {
    let _env = crate::persist::test_env("worker-mark-closed");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let worker = start_scheduled_worker(&mut app, "r1").pane;
    assert!(app.automation_worker_panes.contains(&worker));

    app.close_pane(worker);

    assert!(!app.automation_worker_panes.contains(&worker));
}

#[test]
fn a_manual_task_worker_still_saves_its_reported_session() {
    let _env = crate::persist::test_env("manual-worker-session");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let workspace_id = app.ws().id.clone();
    app.orch
        .add_task("manual".into(), vec![], vec![], None)
        .unwrap();
    let worker = app
        .task_start_impl_with_submit(
            "t1",
            None,
            Some("codex".into()),
            TaskWorkerMode::Workspace,
            Some(workspace_id),
            None,
            |_pane, _line| Ok(()),
        )
        .unwrap()
        .pane;

    report_session(&mut app, worker, "codex", "manual-session");

    let snap = crate::persist::snapshot(&app);
    assert_eq!(
        saved_session(&snap, worker),
        Some(("codex".into(), "manual-session".into())),
        "interactive ORCH workers keep resuming as before"
    );
    crate::orch::worker::discard(worker);
}

#[test]
fn a_worktree_scheduled_worker_is_marked_and_not_resumed() {
    let _env = crate::persist::test_env("worker-worktree-mode");
    let base = crate::persist::config_dir().join("worker-worktree-repo");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(&base)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {:?} failed", args);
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
        "init",
    ]);
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(base.clone()));
    let workspace_id = app.ws().id.clone();
    let project = app.task_project_at(app.active_ws).unwrap();
    let task = app
        .orch
        .add_task_with_prompt_in_project(
            "scheduled".into(),
            None,
            vec![],
            vec![],
            None,
            Some(project),
        )
        .unwrap();
    app.orch
        .attach_automation(
            &task.id,
            "summarize the readme".into(),
            crate::orch::AutomationProvenance {
                automation_id: "a1".into(),
                run_id: "r1".into(),
                scheduled_at: 10,
            },
        )
        .unwrap();
    let started = app
        .task_start_impl_with_submit(
            &task.id,
            None,
            Some("codex".into()),
            TaskWorkerMode::Worktree,
            Some(workspace_id),
            Some(crate::automation::AutomationAccess::ReadOnly),
            |_pane, _line| Ok(()),
        )
        .unwrap();
    assert!(app.automation_worker_panes.contains(&started.pane));

    report_session(&mut app, started.pane, "codex", "worktree-run");
    let snap = crate::persist::snapshot(&app);
    assert_eq!(saved_session(&snap, started.pane), None);

    app.close_pane(started.pane);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_failed_scheduled_start_leaves_no_worker_mark() {
    let _env = crate::persist::test_env("worker-failed-start");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let workspace_id = app.ws().id.clone();
    let task = app
        .orch
        .add_task("scheduled".into(), vec![], vec![], None)
        .unwrap();
    app.orch
        .attach_automation(
            &task.id,
            "summarize the readme".into(),
            crate::orch::AutomationProvenance {
                automation_id: "a1".into(),
                run_id: "r1".into(),
                scheduled_at: 10,
            },
        )
        .unwrap();

    let error = app
        .task_start_impl_with_submit(
            &task.id,
            None,
            Some("codex".into()),
            TaskWorkerMode::Workspace,
            Some(workspace_id),
            Some(crate::automation::AutomationAccess::ReadOnly),
            |_pane, _line| Err("injected submit failure".into()),
        )
        .unwrap_err();

    assert_eq!(error.0, "send_failed");
    assert!(app.automation_worker_panes.is_empty());
}

#[test]
fn the_worker_mark_is_saved_only_for_workers() {
    let _env = crate::persist::test_env("worker-mark-serialized");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let interactive = app.layout().focus;
    let worker = start_scheduled_worker(&mut app, "r1").pane;

    let snap = crate::persist::snapshot(&app);
    let saved = |pane: PaneId| {
        snap.workspaces
            .iter()
            .flat_map(|workspace| &workspace.tabs)
            .flat_map(|tab| &tab.panes)
            .find(|(raw, _)| *raw == pane.0)
            .map(|(_, saved)| serde_json::to_value(saved).unwrap())
            .unwrap()
    };
    assert_eq!(saved(worker)["automation_worker"], serde_json::json!(true));
    assert!(
        saved(interactive).get("automation_worker").is_none(),
        "ordinary panes keep the existing session.json shape"
    );

    // A snapshot written before the field existed still loads.
    let mut legacy = saved(worker);
    legacy.as_object_mut().unwrap().remove("automation_worker");
    let legacy: crate::persist::PaneSnap = serde_json::from_value(legacy).unwrap();
    assert!(!legacy.automation_worker);
}

#[test]
fn a_worker_does_not_save_or_restore_a_program_resume_hint() {
    let _env = crate::persist::test_env("worker-program-resume");
    let mut config = crate::config::Config::default();
    config.session.program_resume = true;
    crate::config::save(&config);
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let interactive = app.layout().focus;
    let worker = start_scheduled_worker(&mut app, "r1").pane;
    let cwd = app.panes[&interactive].cwd.clone();
    let Some(user) = crate::terminal::program_resume::current_user_marker() else {
        // Root cannot prove the ordinary-user control that this hint would launch.
        return;
    };
    let program = std::env::current_exe().unwrap().display().to_string();
    let record = crate::terminal::program_resume::PrivateResume {
        argv: vec![program, "secret arg".into()],
        reported_cwd: Some(cwd.clone()),
        owner_cwd: Some(cwd),
        owner: 4,
        start: "start".into(),
        user,
        reported_at: 10,
        direct: true,
        depth: 0,
    };
    for id in [interactive, worker] {
        app.panes[&id]
            .resume()
            .lock()
            .unwrap()
            .install_private(record.clone());
    }
    let mut snap = crate::persist::snapshot(&app);
    let hint = |snap: &crate::persist::SessionSnapshot, pane: PaneId| {
        snap.workspaces
            .iter()
            .flat_map(|workspace| &workspace.tabs)
            .flat_map(|tab| &tab.panes)
            .find(|(raw, _)| *raw == pane.0)
            .and_then(|(_, saved)| saved.program_resume.clone())
    };
    assert!(hint(&snap, interactive).is_some());
    assert!(hint(&snap, worker).is_none());
    for pane in snap
        .workspaces
        .iter_mut()
        .flat_map(|workspace| &mut workspace.tabs)
        .flat_map(|tab| &mut tab.panes)
        .map(|(_, pane)| pane)
    {
        if pane.automation_worker {
            pane.program_resume = Some(record.clone());
        }
    }
    let (tx, _rx) = std::sync::mpsc::channel();
    let restored = App::from_snapshot(snap, tx).expect("worker layout restores");
    let restored_worker = *restored
        .automation_worker_panes
        .iter()
        .next()
        .expect("worker mark restored");
    assert!(
        restored.panes[&restored_worker]
            .resume()
            .lock()
            .unwrap()
            .command()
            .is_none(),
        "a scheduled worker must not resume an OSC 7577 hint"
    );
}

#[test]
fn a_restored_worker_keeps_its_mark_across_restarts() {
    let _env = crate::persist::test_env("worker-mark-restored");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let started = start_scheduled_worker(&mut app, "r1");

    let mut current = app;
    for restart in 1..=2 {
        let snap = crate::persist::snapshot(&current);
        let (tx, _rx) = std::sync::mpsc::channel();
        current = App::from_snapshot(snap, tx).expect("restore");
        let worker = current
            .workspaces
            .iter()
            .flat_map(|workspace| &workspace.tabs)
            .find(|tab| tab.id == started.tab_id)
            .map(|tab| tab.layout.focus)
            .expect("the worker tab is restored");
        assert!(
            current.automation_worker_panes.contains(&worker),
            "restart {restart} keeps the worker mark"
        );
        assert_eq!(current.automation_worker_panes.len(), 1);
        assert!(current.status[&worker].agent_session.is_none());
    }
}

#[test]
fn a_worker_snapshot_that_names_a_session_does_not_resume_it() {
    let _env = crate::persist::test_env("worker-mixed-snapshot");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let started = start_scheduled_worker(&mut app, "r1");

    // A hand-edited or mixed-version snapshot carries both.
    let mut snap = crate::persist::snapshot(&app);
    for (raw, saved) in snap
        .workspaces
        .iter_mut()
        .flat_map(|workspace| &mut workspace.tabs)
        .flat_map(|tab| &mut tab.panes)
    {
        if *raw == started.pane.0 {
            assert!(saved.automation_worker);
            saved.agent_session = Some(("codex".into(), "stale-run".into()));
        }
    }
    let (tx, _rx) = std::sync::mpsc::channel();
    let restored = App::from_snapshot(snap, tx).expect("restore");

    let worker = restored
        .workspaces
        .iter()
        .flat_map(|workspace| &workspace.tabs)
        .find(|tab| tab.id == started.tab_id)
        .map(|tab| tab.layout.focus)
        .expect("the worker tab is restored");
    assert!(restored.automation_worker_panes.contains(&worker));
    assert!(restored.status[&worker].agent_session.is_none());
    assert_ne!(restored.status[&worker].agent, "codex");
}

#[test]
fn an_interactive_pane_keeps_its_own_session_beside_a_reported_worker() {
    let _env = crate::persist::test_env("worker-reported-beside-owner");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let interactive = app.layout().focus;
    let worker = start_scheduled_worker(&mut app, "r1").pane;
    let cwd = app.panes[&worker].cwd.clone();
    assert_eq!(app.panes[&interactive].cwd, cwd);
    let _codex = FakeCodexHome::new("beside-owner", &cwd, &["worker-run", "interactive-run"]);
    app.status.get_mut(&interactive).unwrap().agent = "codex".into();
    report_session(&mut app, worker, "codex", "worker-run");

    // Before the worker mark existed, the reported run bound the worker and
    // left the directory's other session to this pane. That must not change.
    let snap = crate::persist::snapshot(&app);
    assert_eq!(
        saved_session(&snap, interactive),
        Some(("codex".into(), "interactive-run".into()))
    );
    assert_eq!(saved_session(&snap, worker), None);
}

#[test]
fn an_agent_in_a_reused_worker_pane_never_saves_the_scheduled_conversation() {
    let _env = crate::persist::test_env("worker-reused-session");
    // The user's agent reports its session after the next scan, before it,
    // or while a slow scan that saw only the shell is still on its way.
    for (reports_first, slow_scan) in [(false, false), (true, false), (true, true)] {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let worker = start_scheduled_worker(&mut app, "r1").pane;
        let cwd = app.panes[&worker].cwd.clone();
        let _codex = FakeCodexHome::new("reused", &cwd, &["worker-run"]);
        let root = app.panes[&worker]
            .child_pid
            .load(std::sync::atomic::Ordering::SeqCst);
        let scan = |app: &mut App, commands: &[&str]| {
            let commands = commands.iter().map(|command| command.to_string()).collect();
            app.apply_proc_scan(Some(std::collections::HashMap::from([(root, commands)])));
        };
        scan(&mut app, &["zsh", "codex"]);
        report_session(&mut app, worker, "codex", "worker-run");
        for task in &mut app.orch.tasks {
            task.status = crate::orch::TaskStatus::Done;
        }
        // One scan sees the shell, the next already the user's agent.
        app.note_automation_scan_start();
        if !slow_scan {
            scan(&mut app, &["zsh"]);
        }
        if reports_first {
            report_session(&mut app, worker, "codex", "user-run");
        }
        if slow_scan {
            scan(&mut app, &["zsh"]);
        }
        scan(&mut app, &["zsh", "codex"]);
        assert!(!app.automation_worker_panes.contains(&worker));
        if !reports_first {
            // Neither the old report nor the run found on disk is its own.
            let snap = crate::persist::snapshot(&app);
            assert_eq!(saved_session(&snap, worker), None);
            report_session(&mut app, worker, "codex", "user-run");
        }
        let snap = crate::persist::snapshot(&app);
        assert_eq!(
            saved_session(&snap, worker),
            Some(("codex".into(), "user-run".into()))
        );
    }
}

#[test]
fn a_run_that_reports_and_ends_during_one_scan_is_not_saved_for_the_next_agent() {
    let _env = crate::persist::test_env("worker-report-in-scan");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let worker = start_scheduled_worker(&mut app, "r1").pane;
    let root = app.panes[&worker]
        .child_pid
        .load(std::sync::atomic::Ordering::SeqCst);
    let scan = |app: &mut App, commands: &[&str]| {
        let commands = commands.iter().map(|command| command.to_string()).collect();
        app.apply_proc_scan(Some(std::collections::HashMap::from([(root, commands)])));
    };
    scan(&mut app, &["zsh", "codex"]);
    // The next scan starts before the run names its session, and sees only
    // the shell because the run ends in the meantime.
    app.note_automation_scan_start();
    report_session(&mut app, worker, "codex", "worker-run");
    for task in &mut app.orch.tasks {
        task.status = crate::orch::TaskStatus::Done;
    }
    scan(&mut app, &["zsh"]);
    // The user starts the same agent there.
    scan(&mut app, &["zsh", "codex"]);
    assert!(!app.automation_worker_panes.contains(&worker));
    let snap = crate::persist::snapshot(&app);
    assert_eq!(saved_session(&snap, worker), None);

    report_session(&mut app, worker, "codex", "user-run");
    let snap = crate::persist::snapshot(&app);
    assert_eq!(
        saved_session(&snap, worker),
        Some(("codex".into(), "user-run".into()))
    );
}

#[test]
fn a_shell_only_restart_keeps_the_worker_mark() {
    let _env = crate::persist::test_env("worker-shell-only-restart");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let started = start_scheduled_worker(&mut app, "r1");
    report_session(&mut app, started.pane, "codex", "worker-run");
    let task = app.orch.tasks.last().unwrap().id.clone();
    app.release_task_to_queue(&task).unwrap();
    let again = app
        .task_start_impl_with_submit(
            &task,
            None,
            None,
            TaskWorkerMode::Workspace,
            Some(started.workspace_id.clone()),
            None,
            |_pane, _line| panic!("a shell-only start submits nothing"),
        )
        .unwrap();
    assert_eq!(again.pane, started.pane);
    assert!(app.automation_worker_panes.contains(&started.pane));
    let snap = crate::persist::snapshot(&app);
    assert_eq!(saved_session(&snap, started.pane), None);
}

#[test]
fn an_agent_started_after_the_scheduled_run_ends_the_worker_mark() {
    let _env = crate::persist::test_env("worker-mark-ends");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let worker = start_scheduled_worker(&mut app, "r1").pane;
    let shell = vec!["zsh".to_string()];
    let agent = vec!["zsh".to_string(), "codex".to_string()];

    // While the run owns the pane, its agent coming and going changes nothing.
    for commands in [&agent, &shell, &agent] {
        assert!(!app.note_automation_worker_processes(worker, commands));
    }
    for task in &mut app.orch.tasks {
        task.status = crate::orch::TaskStatus::Done;
    }
    // The scheduled agent may still be open after its run.
    assert!(!app.note_automation_worker_processes(worker, &agent));
    assert!(!app.note_automation_worker_processes(worker, &shell));
    assert!(app.automation_worker_panes.contains(&worker));
    // The next agent was started by the user, so it can be resumed.
    assert!(app.note_automation_worker_processes(worker, &agent));
    assert!(!app.automation_worker_panes.contains(&worker));
}
