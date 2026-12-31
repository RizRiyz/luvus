use super::*;

fn automation_input(
    workspace_id: String,
    trigger: crate::automation::Trigger,
) -> crate::automation::CreateAutomation {
    crate::automation::CreateAutomation {
        name: "review".into(),
        enabled: true,
        trigger,
        target: crate::automation::AutomationTarget::NewWorker,
        task: crate::automation::TaskTemplate {
            title: "review".into(),
            prompt: "review the changes".into(),
            agent_id: "codex".into(),
            workspace_id,
            mode: crate::orch::TaskWorkerMode::Workspace,
            access: crate::automation::AutomationAccess::Workspace,
            paths: Vec::new(),
            gate: None,
        },
        policy: crate::automation::AutomationPolicy::default(),
    }
}

fn active_agent_input(
    app: &mut App,
    state: crate::ui::theme::State,
    if_busy: crate::automation::ActiveAgentBusyPolicy,
) -> (PaneId, crate::automation::CreateAutomation) {
    let pane = *app.panes.keys().next().unwrap();
    let terminal_id = app
        .panes
        .get(&pane)
        .and_then(|pane| pane.terminal_runtime())
        .expect("test pane has a live terminal")
        .terminal_id;
    let status = app.status.get_mut(&pane).unwrap();
    status.agent = "codex".into();
    status.state = state;
    let workspace_id = app.workspace_of_pane(pane).unwrap().id.clone();
    (
        pane,
        crate::automation::CreateAutomation {
            name: "continue review".into(),
            enabled: true,
            trigger: crate::automation::Trigger::Once {
                at_utc: 4_000_000_000,
            },
            target: crate::automation::AutomationTarget::ActiveAgent {
                pane_id: pane.0,
                terminal_id,
                if_busy,
                durable: None,
            },
            task: crate::automation::TaskTemplate {
                title: "continue review".into(),
                prompt: ":".into(),
                agent_id: "codex".into(),
                workspace_id,
                mode: crate::orch::TaskWorkerMode::Workspace,
                access: crate::automation::AutomationAccess::Workspace,
                paths: Vec::new(),
                gate: None,
            },
            policy: crate::automation::AutomationPolicy::default(),
        },
    )
}

fn durable_active_agent_input(
    app: &mut App,
    state: crate::ui::theme::State,
) -> (PaneId, crate::automation::CreateAutomation) {
    let (pane, mut input) =
        active_agent_input(app, state, crate::automation::ActiveAgentBusyPolicy::Wait);
    app.status.get_mut(&pane).unwrap().agent_session = Some(AgentSession {
        agent: "codex".into(),
        session_id: "native-session-1".into(),
    });
    app.prepare_active_agent_target(&mut input.target, &mut input.task)
        .unwrap();
    (pane, input)
}

fn running_automation_task(app: &mut App) -> (PaneId, String, String) {
    let pane = *app.panes.keys().next().unwrap();
    let workspace_id = app.workspaces[0].id.clone();
    let tab_id = app.workspaces[0].tabs[0].id.clone();
    let root = app.workspaces[0].cwd.display().to_string();
    let definition = app
        .automation
        .create(
            automation_input(
                workspace_id.clone(),
                crate::automation::Trigger::Once {
                    at_utc: 4_000_000_000,
                },
            ),
            None,
            10,
        )
        .unwrap();
    let run = app
        .automation
        .request_run(&definition.id, None, 20)
        .unwrap();
    let task = app
        .orch
        .add_task("review".into(), Vec::new(), Vec::new(), None)
        .unwrap();
    app.orch
        .attach_automation(
            &task.id,
            "review the changes".into(),
            AutomationProvenance {
                automation_id: definition.id,
                run_id: run.id.clone(),
                scheduled_at: run.scheduled_at,
            },
        )
        .unwrap();
    app.automation
        .bind_task(&run.id, task.id.clone(), 20)
        .unwrap();
    app.automation
        .set_run_status(&run.id, RunStatus::Running, None, 20)
        .unwrap();
    app.orch.claim(&task.id, pane.0).unwrap();
    app.orch.set_status(&task.id, TaskStatus::Running).unwrap();
    app.orch.bind_workspace(
        &task.id,
        crate::orch::WorkspaceWorkerBinding {
            workspace_id,
            tab_id,
            root,
        },
    );
    (pane, task.id, run.id)
}

#[test]
fn reconciliation_recovers_orch_provenance_without_duplicate_task() {
    let _env = crate::persist::test_env("automation-reconcile");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let workspace_id = app.workspaces[0].id.clone();
    let definition = app
        .automation
        .create(
            crate::automation::CreateAutomation {
                name: "review".into(),
                enabled: true,
                trigger: crate::automation::Trigger::Once {
                    at_utc: 4_000_000_000,
                },
                target: crate::automation::AutomationTarget::NewWorker,
                task: crate::automation::TaskTemplate {
                    title: "review".into(),
                    prompt: "review the changes".into(),
                    agent_id: "codex".into(),
                    workspace_id,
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
    let run = app
        .automation
        .request_run(&definition.id, None, 20)
        .unwrap();
    let task = app
        .orch
        .add_task("review".into(), Vec::new(), Vec::new(), None)
        .unwrap();
    app.orch
        .attach_automation(
            &task.id,
            "review the changes".into(),
            AutomationProvenance {
                automation_id: definition.id,
                run_id: run.id.clone(),
                scheduled_at: run.scheduled_at,
            },
        )
        .unwrap();
    app.orch.set_status(&task.id, TaskStatus::Done).unwrap();

    assert!(app.reconcile_automations());
    assert_eq!(app.orch.tasks.len(), 1);
    let recovered = app.automation.run(&run.id).unwrap();
    assert_eq!(recovered.task_id.as_deref(), Some(task.id.as_str()));
    assert_eq!(recovered.status, RunStatus::Succeeded);
}

#[test]
fn reconciliation_retries_the_same_task_after_a_prelaunch_crash() {
    let _env = crate::persist::test_env("automation-reconcile-prelaunch");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let workspace_id = app.workspaces[0].id.clone();
    let definition = app
        .automation
        .create(
            crate::automation::CreateAutomation {
                name: "review".into(),
                enabled: true,
                trigger: crate::automation::Trigger::Once {
                    at_utc: 4_000_000_000,
                },
                target: crate::automation::AutomationTarget::NewWorker,
                task: crate::automation::TaskTemplate {
                    title: "review".into(),
                    prompt: "review the changes".into(),
                    agent_id: "codex".into(),
                    workspace_id,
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
    let run = app
        .automation
        .request_run(&definition.id, None, 20)
        .unwrap();
    let task = app
        .orch
        .add_task("review".into(), Vec::new(), Vec::new(), None)
        .unwrap();
    app.orch
        .attach_automation(
            &task.id,
            "review the changes".into(),
            AutomationProvenance {
                automation_id: definition.id,
                run_id: run.id.clone(),
                scheduled_at: run.scheduled_at,
            },
        )
        .unwrap();
    app.automation.bind_task(&run.id, task.id, 20).unwrap();

    assert!(app.reconcile_automations());
    assert_eq!(app.orch.tasks.len(), 1);
    assert_eq!(
        app.automation.run(&run.id).unwrap().status,
        RunStatus::Running
    );
    assert!(app.orch.task("t1").unwrap().assignee.is_some());
}

#[test]
fn reconciliation_fails_a_worker_from_the_previous_server_lifetime() {
    let _env = crate::persist::test_env("automation-reconcile-live-worker");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let (_pane, task_id, run_id) = running_automation_task(&mut app);

    assert!(app.reconcile_automations());
    let task = app.orch.task(&task_id).unwrap();
    assert_eq!(task.status, TaskStatus::Failed);
    assert_eq!(task.assignee, None);
    assert_eq!(
        task.outputs.last().map(String::as_str),
        Some("automation worker did not survive the previous server lifetime")
    );
    let run = app.automation.run(&run_id).unwrap();
    assert_eq!(run.status, RunStatus::Failed);
    assert_eq!(run.error, task.outputs.last().cloned());
    assert!(run.finished_at.is_some());

    assert!(!app.reconcile_automations());
    assert_eq!(app.orch.task(&task_id).unwrap().outputs.len(), 1);
}

#[test]
fn closing_an_automation_worker_pane_fails_its_task_and_run() {
    let _env = crate::persist::test_env("automation-close-live-worker");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let (pane, task_id, run_id) = running_automation_task(&mut app);

    app.close_pane(pane);

    let task = app.orch.task(&task_id).unwrap();
    assert_eq!(task.status, TaskStatus::Failed);
    assert_eq!(task.assignee, None);
    assert_eq!(
        task.outputs.last().map(String::as_str),
        Some("automation worker pane closed before task completion")
    );
    let run = app.automation.run(&run_id).unwrap();
    assert_eq!(run.status, RunStatus::Failed);
    assert_eq!(run.error, task.outputs.last().cloned());
    assert!(run.finished_at.is_some());
}

#[test]
fn automation_task_mirrors_agent_attention_without_approving_it() {
    let _env = crate::persist::test_env("automation-agent-attention");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let pane = *app.panes.keys().next().unwrap();
    let workspace_id = app.workspaces[0].id.clone();
    let definition = app
        .automation
        .create(
            automation_input(
                workspace_id,
                crate::automation::Trigger::Once {
                    at_utc: 4_000_000_000,
                },
            ),
            None,
            10,
        )
        .unwrap();
    let run = app
        .automation
        .request_run(&definition.id, None, 20)
        .unwrap();
    let task = app
        .orch
        .add_task("review".into(), Vec::new(), Vec::new(), None)
        .unwrap();
    app.orch
        .attach_automation(
            &task.id,
            "review the changes".into(),
            AutomationProvenance {
                automation_id: definition.id,
                run_id: run.id.clone(),
                scheduled_at: run.scheduled_at,
            },
        )
        .unwrap();
    app.automation
        .bind_task(&run.id, task.id.clone(), 20)
        .unwrap();
    app.orch.claim(&task.id, pane.0).unwrap();
    app.orch.set_status(&task.id, TaskStatus::Running).unwrap();

    assert!(app.sync_automation_pane_state(
        pane,
        crate::ui::theme::State::Blocked,
        Some("Approve command?".into()),
    ));
    assert_eq!(app.orch.task(&task.id).unwrap().status, TaskStatus::Blocked);
    assert_eq!(
        app.automation.run(&run.id).unwrap().status,
        RunStatus::Review
    );
    assert!(app
        .orch
        .task(&task.id)
        .unwrap()
        .outputs
        .last()
        .is_some_and(|message| message.contains("Approve command?")));

    assert!(app.sync_automation_pane_state(pane, crate::ui::theme::State::Working, None,));
    assert_eq!(app.orch.task(&task.id).unwrap().status, TaskStatus::Running);
    assert_eq!(
        app.automation.run(&run.id).unwrap().status,
        RunStatus::Running
    );
}

#[test]
fn deferred_worktree_failure_updates_linked_task_and_notifies() {
    let _env = crate::persist::test_env("automation-deferred-worktree-failure");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let mut input = automation_input(
        app.workspaces[0].id.clone(),
        crate::automation::Trigger::Once {
            at_utc: 4_000_000_000,
        },
    );
    input.task.mode = crate::orch::TaskWorkerMode::Worktree;
    let definition = app.automation.create(input, None, 10).unwrap();
    let run = app
        .automation
        .request_run(&definition.id, None, 20)
        .unwrap();
    let task = app
        .orch
        .add_task("review".into(), Vec::new(), Vec::new(), None)
        .unwrap();
    app.orch
        .attach_automation(
            &task.id,
            "review the changes".into(),
            AutomationProvenance {
                automation_id: definition.id.clone(),
                run_id: run.id.clone(),
                scheduled_at: run.scheduled_at,
            },
        )
        .unwrap();
    app.automation
        .bind_task(&run.id, task.id.clone(), 20)
        .unwrap();

    app.fail_deferred_automation_start(&run.id, "provider failed".into(), 21);

    let task = app.orch.task(&task.id).unwrap();
    assert_eq!(task.status, TaskStatus::Failed);
    assert_eq!(
        task.outputs.last().map(String::as_str),
        Some("provider failed")
    );
    let run = app.automation.run(&run.id).unwrap();
    assert_eq!(run.status, RunStatus::Failed);
    assert_eq!(run.error.as_deref(), Some("provider failed"));
    assert!(app
        .pending_notify
        .iter()
        .any(|message| message == &format!("Automation {} failed to start", definition.id)));
}

#[test]
fn worktree_provider_contention_keeps_automation_pending() {
    let _env = crate::persist::test_env("automation-worktree-provider-contention");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let mut input = automation_input(
        app.workspaces[0].id.clone(),
        crate::automation::Trigger::Once {
            at_utc: 4_000_000_000,
        },
    );
    input.task.mode = crate::orch::TaskWorkerMode::Worktree;
    let definition = app.automation.create(input, None, 10).unwrap();
    let run = app
        .automation
        .request_run(&definition.id, None, 20)
        .unwrap();
    app.worktree_provider_inflight = true;

    assert!(!app.start_automation_run(&run.id, 20));
    let pending = app.automation.run(&run.id).unwrap();
    assert_eq!(pending.status, RunStatus::Pending);
    assert!(pending.task_id.is_none());
    assert!(app.orch.tasks.is_empty());
    assert!(app.pending_notify.is_empty());
}

#[test]
fn worker_link_checkpoint_resumes_once_or_fails_closed() {
    for scenario in ["resume", "failure", "disable"] {
        let _env = crate::persist::test_env(&format!("worker-link-{scenario}"));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let mut input = automation_input(
            app.workspaces[0].id.clone(),
            crate::automation::Trigger::Once {
                at_utc: 4_000_000_000,
            },
        );
        // Reach the launch validation path without spawning a real agent.
        input.task.agent_id = "checkpoint-test-unknown-agent".into();
        let definition = app.automation.create(input, None, 10).unwrap();
        let run = app
            .automation
            .request_run(&definition.id, None, 20)
            .unwrap();
        let path = crate::persist::session_dir().join("automations.json");
        if scenario == "failure" {
            std::fs::create_dir_all(&path).unwrap();
        }
        app.automation.persist_path = Some(path.clone());

        assert!(app.start_automation_run(&run.id, 20));
        let linked = app.automation.run(&run.id).unwrap();
        assert_eq!(linked.status, RunStatus::Pending);
        let task_id = linked.task_id.clone().unwrap();
        assert_eq!(app.orch.task(&task_id).unwrap().status, TaskStatus::Queued);
        assert!(!app.start_automation_run(&run.id, 21));
        assert_eq!(app.orch.tasks.len(), 1);
        if scenario == "disable" {
            app.automation
                .set_enabled(&definition.id, false, 21)
                .unwrap();
            app.persist_automation();
        }
        loop {
            if let AppEvent::IoCompleted(done) = rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                done.apply(&mut app);
                break;
            }
        }
        if scenario == "failure" {
            assert_eq!(
                app.automation.run(&run.id).unwrap().status,
                RunStatus::Failed
            );
            std::fs::remove_dir(&path).unwrap();
            app.schedule_automation_save(Instant::now() + Duration::from_secs(3));
        }
        app.flush_automation_for_test(&rx);
        assert_eq!(app.orch.tasks.len(), 1, "{scenario}: no duplicate task");
        let task = app.orch.task(&task_id).unwrap();
        assert_eq!(task.automation.as_ref().unwrap().run_id, run.id);
        if scenario == "resume" {
            // Failed launch validation proves acknowledgement resumed the
            // linked run, rather than leaving it stranded before launch.
            assert_eq!(task.status, TaskStatus::Failed);
        } else {
            assert_eq!(task.status, TaskStatus::Queued, "must not attempt launch");
        }
        let expected = if scenario == "disable" {
            RunStatus::Cancelled
        } else {
            RunStatus::Failed
        };
        assert_eq!(app.automation.run(&run.id).unwrap().status, expected);
        let saved: crate::automation::AutomationState =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(saved.run(&run.id).unwrap().status, expected);
        assert!(!app.start_pending_automation_runs(30));
    }
}

#[test]
fn skipped_overlap_and_advanced_deadline_are_persisted() {
    let _env = crate::persist::test_env("automation-persist-skipped-overlap");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let path = crate::persist::session_dir().join("automations.json");
    app.automation.persist_path = Some(path.clone());
    let workspace_id = app.workspaces[0].id.clone();
    let automation = app
        .automation
        .create(
            automation_input(
                workspace_id,
                crate::automation::Trigger::Interval {
                    every_seconds: 60,
                    anchor_utc: 100,
                },
            ),
            None,
            10,
        )
        .unwrap();
    let first = app.automation.collect_due(100).pop().unwrap();
    app.automation
        .set_run_status(&first, RunStatus::Running, None, 100)
        .unwrap();
    app.automation.save().unwrap();

    assert!(app.tick_automations(160));
    app.flush_automation_for_test(&rx);

    let persisted: crate::automation::AutomationState =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(
        persisted.automation(&automation.id).unwrap().next_run_at,
        Some(220)
    );
    assert_eq!(persisted.runs.last().unwrap().status, RunStatus::Skipped);
}

#[test]
fn scheduled_run_without_workspace_does_not_create_orch_task() {
    let _env = crate::persist::test_env("automation-no-workspace");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let workspace_id = app.workspaces[0].id.clone();
    let automation = app
        .automation
        .create(
            automation_input(
                workspace_id,
                crate::automation::Trigger::Once { at_utc: 100 },
            ),
            None,
            10,
        )
        .unwrap();
    let run = app
        .automation
        .request_run(&automation.id, None, 20)
        .unwrap();
    app.workspaces.clear();

    assert!(app.start_automation_run(&run.id, 20));
    assert!(app.orch.tasks.is_empty());
    assert_eq!(
        app.automation.run(&run.id).unwrap().status,
        RunStatus::Failed
    );
    assert_eq!(
        app.automation.run(&run.id).unwrap().error.as_deref(),
        Some("no active session")
    );
}

#[test]
fn active_agent_schedules_follow_a_pane_to_another_workspace() {
    for durable in [false, true] {
        let _env = crate::persist::test_env("automation-pane-move");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let state = crate::ui::theme::State::Idle;
        let (pane, input) = if durable {
            durable_active_agent_input(&mut app, state)
        } else {
            let wait = crate::automation::ActiveAgentBusyPolicy::Wait;
            active_agent_input(&mut app, state, wait)
        };
        let source = app.workspaces[0].id.clone();
        let mut elsewhere = input.clone();
        if let crate::automation::AutomationTarget::ActiveAgent {
            pane_id, durable, ..
        } = &mut elsewhere.target
        {
            *pane_id += 1000;
            if let Some(identity) = durable {
                identity.native_session_id = "native-session-2".into();
            }
        }
        let elsewhere = app.automation.create(elsewhere, None, 10).unwrap();
        let definition = app.automation.create(input, None, 10).unwrap();
        app.automation
            .ready_active_targets
            .insert(definition.id.clone());
        let pending = app
            .automation
            .request_run(&definition.id, None, 20)
            .unwrap();
        // This run's dispatch intent is being saved while the pane moves.
        app.automation
            .set_run_status(&pending.id, RunStatus::Starting, None, 20)
            .unwrap();
        let captured = app.automation.run(&pending.id).unwrap().clone();

        let root = crate::persist::config_dir().join("other");
        std::fs::create_dir_all(&root).unwrap();
        assert!(app.create_workspace_at(root));
        let destination = app.ws().id.clone();
        let floor = crate::ipc::api::current_sequence(&app.events);
        app.move_pane_to_tab(
            pane,
            crate::app::MoveTarget::Workspace {
                id: destination.clone(),
                tab: None,
            },
        )
        .unwrap();

        let moved = app.automation.automation(&definition.id).unwrap();
        assert_eq!(moved.task.workspace_id, destination);
        assert!(app
            .validate_active_agent_target(&moved.target, &moved.task)
            .is_ok());
        assert_eq!(
            app.automation
                .automation(&elsewhere.id)
                .unwrap()
                .task
                .workspace_id,
            source,
            "a schedule for another pane is untouched"
        );
        let updated = crate::ipc::api::replayed_events_after(&app.events, floor)
            .into_iter()
            .filter(|event| event["event"] == "automation.updated")
            .map(|event| event["data"]["id"].clone())
            .collect::<Vec<_>>();
        assert_eq!(updated, vec![serde_json::json!(definition.id)]);

        app.deliver_checkpointed_active_run(&captured, true, Ok(()));
        let run = app.automation.run(&pending.id).unwrap();
        assert_eq!(run.status, RunStatus::Delivered, "{:?}", run.error);
        assert!(app.automation.automation(&definition.id).unwrap().enabled);
    }
}

#[test]
fn schedules_follow_a_restored_pane_moved_before_its_terminal_starts() {
    // Another pane with the same conversation, in either workspace, makes the
    // moved agent ambiguous.
    for duplicate in [None, Some("source"), Some("destination")] {
        let _env = crate::persist::test_env("automation-pane-move-restored");
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let (pane, input) = durable_active_agent_input(&mut app, crate::ui::theme::State::Idle);
        let source = app.workspaces[0].id.clone();
        let definition = app.automation.create(input, None, 10).unwrap();
        let run = app
            .automation
            .request_run(&definition.id, None, 20)
            .unwrap();
        let copy_conversation = |app: &mut App| {
            let other = app.layout().focus;
            assert_ne!(other, pane);
            app.panes.get_mut(&other).unwrap().cwd = app.panes[&pane].cwd.clone();
            let session = app.status[&pane].agent_session.clone();
            app.status.get_mut(&other).unwrap().agent_session = session;
            other
        };
        let mut other = None;
        if duplicate == Some("source") {
            app.split(Axis::Col);
            other = Some(copy_conversation(&mut app));
        }
        // A restart: the pane is back, but the saved terminal is gone and the
        // new one has not been announced.
        let restored = crate::terminal::pty::Pane::spawn_deferred(
            pane,
            80,
            24,
            app.panes[&pane].cwd.clone(),
            &[],
            app.app_tx.clone(),
            &crate::platform::resolve_shell(&app.config.shell),
            app.config.scrollback_bytes(),
            app.pane_appearance,
        );
        app.panes.insert(pane, restored);

        let root = crate::persist::config_dir().join("other");
        std::fs::create_dir_all(&root).unwrap();
        assert!(app.create_workspace_at(root));
        let destination = app.ws().id.clone();
        if duplicate == Some("destination") {
            other = Some(copy_conversation(&mut app));
        }
        app.move_pane_to_tab(
            pane,
            crate::app::MoveTarget::Workspace {
                id: destination.clone(),
                tab: None,
            },
        )
        .unwrap();
        let workspace = |app: &App| {
            let moved = app.automation.automation(&definition.id).unwrap();
            moved.task.workspace_id.clone()
        };
        if let Some(other) = other {
            assert_eq!(workspace(&app), source, "{duplicate:?}");
            if duplicate == Some("destination") {
                // It is ready first, and must not receive the waiting prompt.
                app.proc_commands.insert(other, vec!["codex".into()]);
                app.reconcile_durable_active_targets(Some(other));
                let run = app.automation.run(&run.id).unwrap();
                assert_eq!(run.status, RunStatus::Pending);
                assert!(matches!(
                    run.target,
                    crate::automation::AutomationTarget::ActiveAgent { pane_id, .. }
                        if pane_id == pane.0
                ));
            }
            continue;
        }
        assert_eq!(workspace(&app), destination);

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("the restored terminal never started");
            if matches!(&event, AppEvent::PtyReady { id, .. } if *id == pane) {
                app.handle_event(event);
                break;
            }
        }
        let live = app.panes[&pane].terminal_runtime().unwrap().terminal_id;
        let moved = app.automation.automation(&definition.id).unwrap();
        assert!(matches!(
            &moved.target,
            crate::automation::AutomationTarget::ActiveAgent { terminal_id, .. }
                if *terminal_id == live
        ));
        assert_ne!(
            app.automation.active_target_states.get(&definition.id),
            Some(&crate::automation::ActiveTargetState::NeedsRebind)
        );
    }
}

#[test]
fn a_pane_move_saves_a_run_its_edited_schedule_left_behind() {
    let _env = crate::persist::test_env("automation-pane-move-run");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let (pane, input) = active_agent_input(
        &mut app,
        crate::ui::theme::State::Idle,
        crate::automation::ActiveAgentBusyPolicy::Wait,
    );
    let mut elsewhere = input.clone();
    if let crate::automation::AutomationTarget::ActiveAgent { pane_id, .. } = &mut elsewhere.target
    {
        *pane_id += 1000;
    }
    let definition = app.automation.create(input, None, 10).unwrap();
    app.automation
        .ready_active_targets
        .insert(definition.id.clone());
    let run = app
        .automation
        .request_run(&definition.id, None, 20)
        .unwrap();
    // The schedule now prompts another pane; its waiting run still names this one.
    app.automation
        .update(&definition.id, elsewhere, 30)
        .unwrap();

    let root = crate::persist::config_dir().join("other");
    std::fs::create_dir_all(&root).unwrap();
    assert!(app.create_workspace_at(root));
    let destination = app.ws().id.clone();
    app.automation.persist_path = Some(crate::persist::config_dir().join("moved-run.json"));
    assert!(!app.automation_save_pending());
    let floor = crate::ipc::api::current_sequence(&app.events);
    app.move_pane_to_tab(
        pane,
        crate::app::MoveTarget::Workspace {
            id: destination.clone(),
            tab: None,
        },
    )
    .unwrap();

    assert_eq!(
        app.automation.run(&run.id).unwrap().task.workspace_id,
        destination
    );
    assert!(app.automation_save_pending(), "the moved run must be saved");
    assert!(
        !crate::ipc::api::replayed_events_after(&app.events, floor)
            .iter()
            .any(|event| event["event"] == "automation.updated"),
        "the schedule itself did not change"
    );
}

#[test]
fn active_agent_run_delivers_without_creating_an_orch_worker() {
    let _env = crate::persist::test_env("automation-existing-delivery");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let (_, input) = active_agent_input(
        &mut app,
        crate::ui::theme::State::Idle,
        crate::automation::ActiveAgentBusyPolicy::Wait,
    );
    let definition = app.automation.create(input, None, 10).unwrap();
    let run = app
        .automation
        .request_run(&definition.id, None, 20)
        .unwrap();

    assert!(app.start_automation_run(&run.id, 20));
    let run = app.automation.run(&run.id).unwrap();
    assert_eq!(run.status, RunStatus::Delivered);
    assert!(run.task_id.is_none());
    assert!(run.error.is_none());
    assert!(app.orch.tasks.is_empty());
    assert!(
        app.automation_worker_panes.is_empty(),
        "an active-agent target is the user's pane, not a scheduled worker"
    );
}

#[test]
fn active_checkpoint_revalidates_cancel_busy_identity_and_storage_failure() {
    for scenario in [
        "deliver", "disable", "toggle", "busy", "identity", "failure",
    ] {
        let _env = crate::persist::test_env(&format!("automation-checkpoint-{scenario}"));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let (pane, input) = active_agent_input(
            &mut app,
            State::Idle,
            crate::automation::ActiveAgentBusyPolicy::Wait,
        );
        let definition = app.automation.create(input, None, 10).unwrap();
        let run = app
            .automation
            .request_run(&definition.id, None, 20)
            .unwrap();
        let path = crate::persist::session_dir().join("automations.json");
        if scenario == "failure" {
            std::fs::create_dir_all(&path).unwrap();
        }
        app.automation.persist_path = Some(path.clone());
        let (release, wait) = std::sync::mpsc::channel();
        app.io_jobs
            .submit(app.app_tx.clone(), move || {
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                Box::new(|_| false)
            })
            .unwrap();
        assert!(app.start_automation_run(&run.id, 20));
        assert_eq!(
            app.automation.run(&run.id).unwrap().status,
            RunStatus::Starting
        );
        assert!(!app.start_automation_run(&run.id, 21));
        match scenario {
            "disable" | "toggle" => {
                app.automation
                    .set_enabled(&definition.id, false, 21)
                    .unwrap();
                if scenario == "toggle" {
                    app.automation
                        .set_enabled(&definition.id, true, 22)
                        .unwrap();
                }
                app.persist_automation();
            }
            "busy" => app.status.get_mut(&pane).unwrap().state = State::Working,
            "identity" => app.status.get_mut(&pane).unwrap().agent = "claude".into(),
            _ => {}
        }
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.automation.run(&run.id).unwrap().status == RunStatus::Starting {
            if let AppEvent::IoCompleted(done) = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
            {
                done.apply(&mut app);
            }
        }
        let expected = match scenario {
            "deliver" => RunStatus::Delivered,
            "disable" | "toggle" => RunStatus::Cancelled,
            "busy" => RunStatus::Pending,
            _ => RunStatus::Failed,
        };
        assert_eq!(
            app.automation.run(&run.id).unwrap().status,
            expected,
            "{scenario}"
        );
        assert!(app.orch.tasks.is_empty());
        if scenario != "failure" {
            app.flush_automation_for_test(&rx);
            let saved: crate::automation::AutomationState =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(saved.run(&run.id).unwrap().status, expected);
        }
    }
}

#[test]
fn active_agent_wait_is_woken_only_by_that_panes_state_change() {
    let _env = crate::persist::test_env("automation-existing-wait");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let (pane, input) = active_agent_input(
        &mut app,
        crate::ui::theme::State::Working,
        crate::automation::ActiveAgentBusyPolicy::Wait,
    );
    let definition = app.automation.create(input, None, 10).unwrap();
    let run = app
        .automation
        .request_run(&definition.id, None, 20)
        .unwrap();

    assert!(app.start_automation_run(&run.id, 20));
    assert_eq!(
        app.automation.run(&run.id).unwrap().status,
        RunStatus::Pending
    );
    assert!(app
        .automation
        .run(&run.id)
        .unwrap()
        .error
        .as_deref()
        .is_some_and(|detail| detail.contains("waiting for target agent to become idle")));

    app.status.get_mut(&pane).unwrap().state = crate::ui::theme::State::Idle;
    assert!(app.wake_active_agent_automations(pane));
    assert_eq!(
        app.automation.run(&run.id).unwrap().status,
        RunStatus::Delivered
    );
}

#[test]
fn active_agent_skip_does_not_wait_for_a_busy_agent() {
    let _env = crate::persist::test_env("automation-existing-skip");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let (_, input) = active_agent_input(
        &mut app,
        crate::ui::theme::State::Working,
        crate::automation::ActiveAgentBusyPolicy::Skip,
    );
    let definition = app.automation.create(input, None, 10).unwrap();
    let run = app
        .automation
        .request_run(&definition.id, None, 20)
        .unwrap();

    assert!(app.start_automation_run(&run.id, 20));
    assert_eq!(
        app.automation.run(&run.id).unwrap().status,
        RunStatus::Skipped
    );
}

#[test]
fn stale_active_agent_target_fails_and_disables_definition() {
    let _env = crate::persist::test_env("automation-existing-stale");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let (_, mut input) = active_agent_input(
        &mut app,
        crate::ui::theme::State::Idle,
        crate::automation::ActiveAgentBusyPolicy::Wait,
    );
    let crate::automation::AutomationTarget::ActiveAgent { terminal_id, .. } = &mut input.target
    else {
        unreachable!();
    };
    *terminal_id = "00000000000000000000000000000000".into();
    let definition = app.automation.create(input, None, 10).unwrap();
    let run = app
        .automation
        .request_run(&definition.id, None, 20)
        .unwrap();

    assert!(app.start_automation_run(&run.id, 20));
    assert_eq!(
        app.automation.run(&run.id).unwrap().status,
        RunStatus::Failed
    );
    assert!(!app.automation.automation(&definition.id).unwrap().enabled);
    assert!(app.orch.tasks.is_empty());
}

#[test]
fn startup_reconciliation_expires_process_bound_targets() {
    let _env = crate::persist::test_env("automation-existing-reconcile");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let (_, input) = active_agent_input(
        &mut app,
        crate::ui::theme::State::Working,
        crate::automation::ActiveAgentBusyPolicy::Wait,
    );
    let definition = app.automation.create(input, None, 10).unwrap();
    let run = app
        .automation
        .request_run(&definition.id, None, 20)
        .unwrap();

    assert!(app.reconcile_automations());
    assert_eq!(
        app.automation.run(&run.id).unwrap().status,
        RunStatus::Failed
    );
    assert!(!app.automation.automation(&definition.id).unwrap().enabled);
    assert!(app
        .automation
        .run(&run.id)
        .unwrap()
        .error
        .as_deref()
        .is_some_and(|detail| detail.contains("previous server lifetime")));
}

#[test]
fn durable_target_rebinds_exact_native_session_and_refreshes_pending_route() {
    let _env = crate::persist::test_env("automation-durable-rebind");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let (pane, input) = durable_active_agent_input(&mut app, crate::ui::theme::State::Idle);
    let definition = app.automation.create(input, None, 10).unwrap();
    let run = app
        .automation
        .request_run(&definition.id, None, 20)
        .unwrap();
    if let crate::automation::AutomationTarget::ActiveAgent { terminal_id, .. } =
        &mut app.automation.automations[0].target
    {
        *terminal_id = "00000000000000000000000000000000".into();
    }
    if let crate::automation::AutomationTarget::ActiveAgent { terminal_id, .. } =
        &mut app.automation.runs[0].target
    {
        *terminal_id = "00000000000000000000000000000000".into();
    }
    app.proc_commands.insert(pane, vec!["codex".into()]);

    assert!(app.reconcile_durable_active_targets(None));
    let live_terminal = app
        .panes
        .get(&pane)
        .unwrap()
        .terminal_runtime()
        .unwrap()
        .terminal_id
        .clone();
    let crate::automation::AutomationTarget::ActiveAgent { terminal_id, .. } =
        &app.automation.automation(&definition.id).unwrap().target
    else {
        unreachable!();
    };
    assert_eq!(terminal_id, &live_terminal);
    let crate::automation::AutomationTarget::ActiveAgent { terminal_id, .. } =
        &app.automation.run(&run.id).unwrap().target
    else {
        unreachable!();
    };
    assert_eq!(terminal_id, &live_terminal);
    assert!(app.automation.ready_active_targets.contains(&definition.id));
}

#[test]
fn durable_pending_run_waits_instead_of_disabling_on_stale_route() {
    let _env = crate::persist::test_env("automation-durable-waits");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let (_, input) = durable_active_agent_input(&mut app, crate::ui::theme::State::Idle);
    let definition = app.automation.create(input, None, 10).unwrap();
    let run = app
        .automation
        .request_run(&definition.id, None, 20)
        .unwrap();
    if let crate::automation::AutomationTarget::ActiveAgent { terminal_id, .. } =
        &mut app.automation.runs[0].target
    {
        *terminal_id = "00000000000000000000000000000000".into();
    }

    assert!(app.start_automation_run(&run.id, 20));
    assert_eq!(
        app.automation.run(&run.id).unwrap().status,
        RunStatus::Pending
    );
    assert!(app.automation.automation(&definition.id).unwrap().enabled);
}

#[test]
fn failed_readiness_scan_keeps_durable_target_needing_rebind() {
    let _env = crate::persist::test_env("automation-durable-scan-failure");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let (pane, input) = durable_active_agent_input(&mut app, crate::ui::theme::State::Idle);
    let definition = app.automation.create(input, None, 10).unwrap();
    app.automation.active_target_states.insert(
        definition.id.clone(),
        crate::automation::ActiveTargetState::Restoring,
    );
    app.proc_scan_demand_inflight = true;
    app.proc_scan_demand_panes_inflight.insert(pane);
    app.proc_scan_failure_retries = 0;

    assert!(
        app.handle_event(AppEvent::ProcScanned(crate::event::ProcScan::commands(
            None
        )))
    );
    assert_eq!(
        app.automation.active_target_states.get(&definition.id),
        Some(&crate::automation::ActiveTargetState::NeedsRebind)
    );
    assert!(!app.automation.ready_active_targets.contains(&definition.id));
}

#[test]
fn manual_rebind_rejects_a_different_native_conversation() {
    let _env = crate::persist::test_env("automation-durable-manual-mismatch");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let (pane, input) = durable_active_agent_input(&mut app, crate::ui::theme::State::Idle);
    let definition = app.automation.create(input, None, 10).unwrap();
    app.status.get_mut(&pane).unwrap().agent_session = Some(AgentSession {
        agent: "codex".into(),
        session_id: "another-session".into(),
    });

    let error = app
        .rebind_active_agent_automation(&definition.id, pane, None)
        .unwrap_err();
    assert_eq!(error.0, "identity_mismatch");
}
