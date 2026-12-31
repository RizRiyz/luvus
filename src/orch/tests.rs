use super::*;

// The ledger is memory + orch.json for the life of the server and is
// drivable over the socket — every growth axis must be bounded.
#[test]
fn ledger_growth_is_capped() {
    let mut s = OrchState::default();
    // Task count: adds beyond MAX_TASKS are rejected, not stored.
    for i in 0..MAX_TASKS {
        s.add_task(format!("t{i}"), vec![], vec![], None).unwrap();
    }
    let over = s.add_task("one too many".into(), vec![], vec![], None);
    assert_eq!(over.unwrap_err().code, "task_limit");
    assert_eq!(s.tasks.len(), MAX_TASKS);

    // Outputs/notes: only the newest MAX_TASK_LOG entries survive…
    for i in 0..(MAX_TASK_LOG + 25) {
        s.add_output("t1", format!("out {i}")).unwrap();
        s.add_note("t1", format!("note {i}")).unwrap();
    }
    let t = s.task("t1").unwrap();
    assert_eq!(t.outputs.len(), MAX_TASK_LOG);
    assert_eq!(t.notes.len(), MAX_TASK_LOG);
    assert_eq!(
        t.outputs.last().unwrap(),
        &format!("out {}", MAX_TASK_LOG + 24)
    );
    assert_eq!(
        t.outputs.first().unwrap(),
        "out 25",
        "oldest entries dropped"
    );

    // …and one giant entry is truncated (multi-byte safe).
    let big = "ß".repeat(MAX_LOG_ENTRY); // 2 bytes/char → over the cap
    s.add_output("t2", big).unwrap();
    let stored = s.task("t2").unwrap().outputs.last().unwrap().clone();
    assert!(stored.len() <= MAX_LOG_ENTRY + '…'.len_utf8());
    assert!(stored.ends_with('…'));
}

#[test]
fn task_notes_allow_lines_but_reject_terminal_actions() {
    let mut state = OrchState::default();
    state
        .add_task("Review".into(), vec![], vec![], None)
        .unwrap();
    state
        .add_note("t1", "First line\nSecond line".into())
        .unwrap();
    assert_eq!(
        state.task("t1").unwrap().notes.last().map(String::as_str),
        Some("First line\nSecond line")
    );

    let error = state
        .add_note("t1", "unsafe\u{1b}[2Jnote".into())
        .unwrap_err();
    assert_eq!(error.code, "bad_request");
    assert_eq!(state.task("t1").unwrap().notes.len(), 1);
}

#[test]
fn task_title_and_prompt_are_bounded_and_created_atomically() {
    let mut state = OrchState::default();
    let task = state
        .add_task_with_prompt(
            "Review the authentication migration".into(),
            Some("Check the API contract.\nCover rollback behavior.".into()),
            vec!["src/auth/**".into()],
            vec![],
            None,
        )
        .unwrap();
    assert_eq!(
        task.prompt.as_deref(),
        Some("Check the API contract.\nCover rollback behavior.")
    );

    let too_long_title = "x".repeat(MAX_TASK_TITLE_BYTES + 1);
    let error = state
        .add_task(too_long_title, vec![], vec![], None)
        .unwrap_err();
    assert_eq!(error.code, "bad_request");

    let too_long_prompt = "x".repeat(MAX_TASK_PROMPT_BYTES + 1);
    let error = state
        .add_task_with_prompt(
            "not inserted".into(),
            Some(too_long_prompt),
            vec![],
            vec![],
            None,
        )
        .unwrap_err();
    assert_eq!(error.code, "bad_request");
    assert_eq!(state.tasks.len(), 1, "a rejected prompt creates no task");
}

#[test]
fn manual_prompt_is_editable_only_before_start() {
    let mut state = OrchState::default();
    state
        .add_task_with_prompt(
            "Review".into(),
            Some("First briefing".into()),
            vec![],
            vec![],
            None,
        )
        .unwrap();
    state
        .set_prompt("t1", Some("Updated\nbriefing".into()))
        .unwrap();
    assert_eq!(
        state.task("t1").unwrap().prompt.as_deref(),
        Some("Updated\nbriefing")
    );

    state.claim("t1", 7).unwrap();
    let error = state.set_prompt("t1", Some("too late".into())).unwrap_err();
    assert_eq!(error.code, "task_active");
    assert_eq!(
        state.task("t1").unwrap().prompt.as_deref(),
        Some("Updated\nbriefing")
    );
}

#[test]
fn add_claim_done_lifecycle() {
    let mut s = OrchState::default();
    let t = s
        .add_task("auth".into(), vec!["src/auth/**".into()], vec![], None)
        .unwrap();
    assert_eq!(t.id, "t1");
    assert_eq!(t.status, TaskStatus::Queued);

    let c = s.claim("t1", 7).unwrap();
    assert_eq!(c.status, TaskStatus::Claimed);
    assert_eq!(c.assignee, Some(7));

    s.set_status("t1", TaskStatus::Done).unwrap();
    assert_eq!(s.task("t1").unwrap().status, TaskStatus::Done);
}

#[test]
fn workspace_worker_binding_is_branchless_and_persistent() {
    let mut state = OrchState::default();
    state
        .add_task("shared".into(), vec![], vec![], None)
        .unwrap();
    state.claim("t1", 7).unwrap();
    state.bind_workspace(
        "t1",
        WorkspaceWorkerBinding {
            workspace_id: "workspace-a".into(),
            tab_id: "tab-a".into(),
            root: "/repo".into(),
        },
    );
    let task = state.task("t1").unwrap();
    assert_eq!(task.worker_mode, Some(TaskWorkerMode::Workspace));
    assert_eq!(task.worktree, None);
    assert_eq!(task.branch, None);

    let json = serde_json::to_string(&state).unwrap();
    assert!(json.contains("\"mode\":\"workspace\""));
    let restored: OrchState = serde_json::from_str(&json).unwrap();
    let binding = restored
        .task("t1")
        .unwrap()
        .workspace_worker
        .as_ref()
        .unwrap();
    assert_eq!(binding.workspace_id, "workspace-a");
    assert_eq!(binding.tab_id, "tab-a");
}

#[test]
fn integration_lifecycle_is_serial_and_terminal() {
    let mut state = OrchState::default();
    state.add_task("base".into(), vec![], vec![], None).unwrap();
    state
        .add_task("dependent".into(), vec![], vec!["t1".into()], None)
        .unwrap();
    state.bind_worktree("t1", Some("/repo/worktree".into()), Some("luvus/t1".into()));
    state.set_status("t1", TaskStatus::Done).unwrap();

    assert!(
        !state.ready("t2"),
        "branch-backed dependencies wait for integration"
    );
    assert_eq!(state.begin_merge("t1").unwrap(), TaskStatus::Done);
    assert_eq!(state.task("t1").unwrap().status, TaskStatus::Merging);
    assert!(
        !state.ready("t2"),
        "an in-flight integration is not yet available to dependents"
    );
    assert_eq!(state.begin_merge("t1").unwrap_err().code, "merge_busy");

    state.finish_merge("t1", TaskStatus::Merged).unwrap();
    assert_eq!(state.task("t1").unwrap().status, TaskStatus::Merged);
    assert!(state.merge_previous.is_empty());
    assert!(state.ready("t2"));
    assert_eq!(state.begin_merge("t1").unwrap_err().code, "already_merged");
    assert_eq!(state.release_task("t1").unwrap_err().code, "not_releasable");
    assert_eq!(state.claim("t1", 7).unwrap_err().code, "task_complete");
}

#[test]
fn interrupted_integration_recovers_to_done() {
    let mut state = OrchState::default();
    state.add_task("work".into(), vec![], vec![], None).unwrap();
    state.set_status("t1", TaskStatus::Done).unwrap();
    state.begin_merge("t1").unwrap();

    state.recover_interrupted_merges();

    assert_eq!(state.task("t1").unwrap().status, TaskStatus::Done);
    assert!(state.merge_previous.is_empty());
}

#[test]
fn interrupted_integration_restores_blocked_and_old_ledgers_fall_back_to_done() {
    let mut state = OrchState::default();
    state.add_task("work".into(), vec![], vec![], None).unwrap();
    state.set_status("t1", TaskStatus::Blocked).unwrap();
    state.begin_merge("t1").unwrap();
    state.recover_interrupted_merges();
    assert_eq!(state.task("t1").unwrap().status, TaskStatus::Blocked);

    state.set_status("t1", TaskStatus::Merging).unwrap();
    state.recover_interrupted_merges();
    assert_eq!(
        state.task("t1").unwrap().status,
        TaskStatus::Done,
        "old ledgers without rollback metadata retain the safe fallback"
    );
}

#[test]
fn explicit_path_roundtrips_and_recovers_an_interrupted_merge() {
    let _env = crate::persist::test_env("orch-path-roundtrip");
    let path = orch_path();
    let mut state = OrchState::load_from(path.clone());
    state.add_task("work".into(), vec![], vec![], None).unwrap();
    state.set_status("t1", TaskStatus::Blocked).unwrap();
    state.begin_merge("t1").unwrap();
    state.save();

    let restored = OrchState::load_from(path);
    assert_eq!(restored.tasks.len(), 1);
    assert_eq!(restored.tasks[0].title, "work");
    assert_eq!(restored.tasks[0].status, TaskStatus::Blocked);
}

#[test]
fn save_stays_on_the_path_captured_at_load() {
    let _env = crate::persist::test_env("orch-captured-path");
    let ambient = orch_path();
    let pinned = ambient.parent().unwrap().join("pinned/orch.json");
    let mut state = OrchState::load_from(pinned.clone());
    state
        .add_task("stays".into(), vec![], vec![], None)
        .unwrap();
    state.save();

    assert!(pinned.exists());
    assert!(!ambient.exists(), "save must not follow the ambient path");
}

#[test]
fn test_load_and_default_state_remain_in_memory() {
    let _env = crate::persist::test_env("orch-in-memory-load");
    let mut first = OrchState::load();
    first
        .add_task("does not leak".into(), vec![], vec![], None)
        .unwrap();
    first.save();

    assert!(first.persist_path.is_none());
    assert!(OrchState::load().tasks.is_empty());
    assert!(
        !orch_path().exists(),
        "in-memory state must not write a ledger"
    );
}

#[test]
fn claim_of_claimed_is_rejected() {
    let mut s = OrchState::default();
    s.add_task("x".into(), vec![], vec![], None).unwrap();
    s.claim("t1", 1).unwrap();
    let err = s.claim("t1", 2).unwrap_err();
    assert_eq!(err.code, "already_claimed");
}

#[test]
fn retry_archives_the_attempt_and_clears_only_live_binding() {
    let mut state = OrchState::default();
    state
        .add_task("retry me".into(), vec!["src/**".into()], vec![], None)
        .unwrap();
    state.claim("t1", 7).unwrap();
    state.bind_worktree(
        "t1",
        Some("/repo/.luvus/worktrees/t1".into()),
        Some("luvus/t1".into()),
    );
    state.bind_task_paths("t1", 7, &["src/**".into()]).unwrap();
    state
        .set_completion_source("t1", TaskCompletionSource::Command)
        .unwrap();
    state.set_status("t1", TaskStatus::Done).unwrap();

    let retried = state.retry_task("t1").unwrap();
    assert_eq!(retried.status, TaskStatus::Queued);
    assert_eq!(retried.attempt, 2);
    assert_eq!(retried.assignee, None);
    assert_eq!(retried.branch, None);
    assert_eq!(retried.worktree, None);
    assert_eq!(retried.worker_mode, Some(TaskWorkerMode::Worktree));
    assert!(state.leases.is_empty());
    let archived = retried.previous_attempts.last().unwrap();
    assert_eq!(archived.number, 1);
    assert_eq!(archived.final_status, TaskStatus::Done);
    assert_eq!(archived.branch.as_deref(), Some("luvus/t1"));
    assert_eq!(
        archived.worktree.as_deref(),
        Some("/repo/.luvus/worktrees/t1")
    );
    assert_eq!(
        archived.completion_source,
        Some(TaskCompletionSource::Command)
    );
}

#[test]
fn retry_rejects_active_integrated_and_started_dependency_states() {
    for status in [
        TaskStatus::Queued,
        TaskStatus::Claimed,
        TaskStatus::Running,
        TaskStatus::Merging,
        TaskStatus::Merged,
    ] {
        let mut state = OrchState::default();
        state.add_task("task".into(), vec![], vec![], None).unwrap();
        state.set_status("t1", status).unwrap();
        assert_eq!(state.retry_task("t1").unwrap_err().code, "not_retryable");
    }

    let mut state = OrchState::default();
    state.add_task("base".into(), vec![], vec![], None).unwrap();
    state
        .add_task("dependent".into(), vec![], vec!["t1".into()], None)
        .unwrap();
    state.set_status("t1", TaskStatus::Done).unwrap();
    state.set_status("t2", TaskStatus::Running).unwrap();
    assert_eq!(
        state.retry_task("t1").unwrap_err().code,
        "dependent_started"
    );
    assert_eq!(state.task("t1").unwrap().status, TaskStatus::Done);
}

#[test]
fn retry_rejects_a_released_dependent_that_already_started() {
    let mut state = OrchState::default();
    state.add_task("base".into(), vec![], vec![], None).unwrap();
    state
        .add_task("dependent".into(), vec![], vec!["t1".into()], None)
        .unwrap();
    state.set_status("t1", TaskStatus::Done).unwrap();
    state.claim("t2", 7).unwrap();
    state.bind_worktree(
        "t2",
        Some("/repo/.luvus/worktrees/t2".into()),
        Some("luvus/t2".into()),
    );
    state.release_task("t2").unwrap();

    assert_eq!(state.task("t2").unwrap().status, TaskStatus::Queued);
    assert_eq!(
        state.retry_task("t1").unwrap_err().code,
        "dependent_started"
    );
}

#[test]
fn legacy_tasks_deserialize_as_attempt_one() {
    let value = serde_json::json!({
        "id":"t1", "title":"legacy", "status":"done", "assignee":null,
        "deps":[], "paths":[], "gate":null, "outputs":[], "notes":[],
        "worktree":null, "branch":null, "context":null,
        "created":1, "updated":2
    });
    let task: Task = serde_json::from_value(value).unwrap();
    assert_eq!(task.attempt, 1);
    assert!(task.previous_attempts.is_empty());
    assert!(task.project.is_none());
}

#[test]
fn deps_gate_claimability() {
    let mut s = OrchState::default();
    s.add_task("base".into(), vec![], vec![], None).unwrap(); // t1
    s.add_task("dependent".into(), vec![], vec!["t1".into()], None)
        .unwrap(); // t2
    assert!(!s.ready("t2"));
    assert_eq!(s.claim("t2", 1).unwrap_err().code, "deps_unmet");

    s.claim("t1", 1).unwrap();
    s.set_status("t1", TaskStatus::Done).unwrap();
    assert!(s.ready("t2"));
    assert!(s.claim("t2", 1).is_ok());
}

#[test]
fn completing_a_dep_reports_newly_ready_dependents() {
    let mut s = OrchState::default();
    s.add_task("base".into(), vec![], vec![], None).unwrap(); // t1
    s.add_task("a".into(), vec![], vec!["t1".into()], None)
        .unwrap(); // t2
    s.add_task("b".into(), vec![], vec!["t1".into(), "t2".into()], None)
        .unwrap(); // t3 needs both
                   // Nothing ready until t1 is done.
    assert!(s.newly_ready("t1").is_empty());
    s.claim("t1", 1).unwrap();
    s.set_status("t1", TaskStatus::Done).unwrap();
    // t2 (deps: t1) is now ready; t3 still waits on t2.
    assert_eq!(s.newly_ready("t1"), vec!["t2".to_string()]);
}

#[test]
fn next_ready_hands_out_earliest_claimable() {
    let mut s = OrchState::default();
    s.add_task("a".into(), vec![], vec![], None).unwrap(); // t1
    s.add_task("b".into(), vec![], vec!["t1".into()], None)
        .unwrap(); // t2 (dep t1)
    s.add_task("c".into(), vec![], vec![], None).unwrap(); // t3
                                                           // t1 and t3 are ready; t2 isn't. Earliest = t1.
    assert_eq!(s.next_ready().as_deref(), Some("t1"));
    s.claim("t1", 1).unwrap();
    s.set_status("t1", TaskStatus::Done).unwrap();
    // Now t2 (dep satisfied) and t3 are ready; earliest = t2.
    assert_eq!(s.next_ready().as_deref(), Some("t2"));
}

#[test]
fn next_ready_is_scoped_to_the_requested_project() {
    let mut state = OrchState::default();
    let project_a = TaskProject {
        workspace_id: "workspace-a".into(),
        root: "/repos/a/.git".into(),
    };
    let project_b = TaskProject {
        workspace_id: "workspace-b".into(),
        root: "/repos/b/.git".into(),
    };
    state
        .add_task_with_prompt_in_project(
            "A".into(),
            None,
            vec![],
            vec![],
            None,
            Some(project_a.clone()),
        )
        .unwrap();
    state
        .add_task_with_prompt_in_project(
            "B".into(),
            None,
            vec![],
            vec![],
            None,
            Some(project_b.clone()),
        )
        .unwrap();

    assert_eq!(
        state.next_ready_in_project(&project_b).as_deref(),
        Some("t2")
    );
    assert_eq!(
        state.next_ready_in_project(&project_a).as_deref(),
        Some("t1")
    );
}

#[test]
fn path_leases_conflict_within_a_project_not_across_projects() {
    let mut state = OrchState::default();
    for (workspace, root) in [
        ("workspace-a", "/repos/a/.git"),
        ("workspace-b", "/repos/b/.git"),
        ("workspace-a-worktree", "/repos/a/.git"),
    ] {
        state
            .add_task_with_prompt_in_project(
                workspace.into(),
                None,
                vec![],
                vec![],
                None,
                Some(TaskProject {
                    workspace_id: workspace.into(),
                    root: root.into(),
                }),
            )
            .unwrap();
    }
    state
        .acquire_lease(1, "t1".into(), vec!["src/**".into()])
        .unwrap();
    state
        .acquire_lease(2, "t2".into(), vec!["src/lib.rs".into()])
        .expect("another project has an independent path namespace");
    assert_eq!(
        state
            .acquire_lease(3, "t3".into(), vec!["src/lib.rs".into()])
            .unwrap_err()
            .code,
        "lease_conflict",
        "worktrees of one repository must still coordinate"
    );
}

#[test]
fn heartbeat_records_and_flags_the_threshold() {
    let mut s = OrchState::default();
    s.add_task("x".into(), vec![], vec![], None).unwrap();
    assert!(!s.heartbeat("t1", 0.5).unwrap());
    assert!(s.heartbeat("t1", 0.9).unwrap());
    assert_eq!(s.task("t1").unwrap().context, Some(0.9));
    // Clamped to [0,1].
    assert!(s.heartbeat("t1", 1.5).unwrap());
    assert_eq!(s.task("t1").unwrap().context, Some(1.0));
}

#[test]
fn delete_removes_task_leases_and_dep_references() {
    let mut s = OrchState::default();
    s.add_task("base".into(), vec![], vec![], None).unwrap(); // t1
    s.add_task("dep".into(), vec![], vec!["t1".into()], None)
        .unwrap(); // t2
    s.acquire_lease(1, "t1".into(), vec!["src/**".into()])
        .unwrap();

    // Active tasks can't be deleted — release/finish first.
    s.claim("t1", 1).unwrap();
    assert_eq!(s.delete_task("t1").unwrap_err().code, "task_active");
    s.release_task("t1").unwrap();

    let deleted = s.delete_task("t1").unwrap();
    assert_eq!(deleted.id, "t1");
    assert!(s.task("t1").is_none());
    assert!(s.leases.is_empty(), "its leases are dropped");
    // t2 no longer references the deleted dep, so it's claimable.
    assert!(s.task("t2").unwrap().deps.is_empty());
    assert!(s.ready("t2"));

    assert_eq!(s.delete_task("nope").unwrap_err().code, "not_found");
}

#[test]
fn unknown_dep_rejected() {
    let mut s = OrchState::default();
    let err = s
        .add_task("x".into(), vec![], vec!["t99".into()], None)
        .unwrap_err();
    assert_eq!(err.code, "unknown_dep");
}

#[test]
fn non_overlapping_leases_both_granted() {
    let mut s = OrchState::default();
    s.add_task("auth".into(), vec![], vec![], None).unwrap();
    s.add_task("api".into(), vec![], vec![], None).unwrap();
    assert!(s
        .acquire_lease(1, "t1".into(), vec!["src/auth/**".into()])
        .is_ok());
    assert!(s
        .acquire_lease(2, "t2".into(), vec!["src/api/**".into()])
        .is_ok());
}

#[test]
fn overlapping_lease_denied_with_holder() {
    let mut s = OrchState::default();
    s.add_task("auth".into(), vec![], vec![], None).unwrap();
    s.add_task("token".into(), vec![], vec![], None).unwrap();
    s.acquire_lease(1, "t1".into(), vec!["src/auth/**".into()])
        .unwrap();
    let err = s
        .acquire_lease(2, "t2".into(), vec!["src/auth/token.rs".into()])
        .unwrap_err();
    assert_eq!(err.code, "lease_conflict");
    assert!(err.message.contains("pane 1"));
}

#[test]
fn same_pane_can_extend_its_own_leases() {
    // A task re-leasing overlapping paths isn't a conflict with itself.
    let mut s = OrchState::default();
    s.add_task("auth".into(), vec![], vec![], None).unwrap();
    s.acquire_lease(1, "t1".into(), vec!["src/auth/**".into()])
        .unwrap();
    assert!(s
        .acquire_lease(1, "t1".into(), vec!["src/auth/token.rs".into()])
        .is_ok());
}

#[test]
fn pane_death_releases_leases() {
    let mut s = OrchState::default();
    s.add_task("auth".into(), vec![], vec![], None).unwrap();
    s.add_task("replacement".into(), vec![], vec![], None)
        .unwrap();
    s.acquire_lease(1, "t1".into(), vec!["src/auth/**".into()])
        .unwrap();
    let released = s.release_pane_leases(1);
    assert_eq!(released.len(), 1);
    // Now another pane can take the same paths.
    assert!(s
        .acquire_lease(2, "t2".into(), vec!["src/auth/**".into()])
        .is_ok());
}

#[test]
fn leases_are_task_exclusive_and_require_a_real_task() {
    let mut s = OrchState::default();
    s.add_task("first".into(), vec![], vec![], None).unwrap();
    s.add_task("second".into(), vec![], vec![], None).unwrap();
    s.acquire_lease(7, "t1".into(), vec!["src/**".into()])
        .unwrap();

    let same_pane = s
        .acquire_lease(7, "t2".into(), vec!["src/lib.rs".into()])
        .unwrap_err();
    assert_eq!(same_pane.code, "lease_conflict");
    assert_eq!(
        s.acquire_lease(8, "missing".into(), vec!["docs/**".into()])
            .unwrap_err()
            .code,
        "not_found"
    );

    s.claim("t2", 9).unwrap();
    assert_eq!(
        s.acquire_lease(8, "t2".into(), vec!["docs/**".into()])
            .unwrap_err()
            .code,
        "lease_owner"
    );

    s.set_status("t2", TaskStatus::Done).unwrap();
    assert_eq!(
        s.acquire_lease(9, "t2".into(), vec!["docs/**".into()])
            .unwrap_err()
            .code,
        "task_complete"
    );
}

#[test]
fn lease_input_and_count_are_bounded() {
    let mut s = OrchState::default();
    s.add_task("work".into(), vec![], vec![], None).unwrap();

    assert_eq!(
        s.acquire_lease(1, "t1".into(), vec![" ".into()])
            .unwrap_err()
            .code,
        "bad_request"
    );
    assert_eq!(
        s.acquire_lease(
            1,
            "t1".into(),
            (0..=MAX_LEASE_PATHS).map(|i| format!("src/{i}")).collect(),
        )
        .unwrap_err()
        .code,
        "path_limit"
    );
    assert_eq!(
        s.acquire_lease(1, "t1".into(), vec!["x".repeat(MAX_LEASE_PATH_BYTES + 1)],)
            .unwrap_err()
            .code,
        "path_limit"
    );

    for i in 0..MAX_LEASES {
        s.acquire_lease(1, "t1".into(), vec![format!("src/{i}")])
            .unwrap();
    }
    assert_eq!(
        s.acquire_lease(1, "t1".into(), vec!["one-more".into()])
            .unwrap_err()
            .code,
        "lease_limit"
    );
}

#[test]
fn reconciliation_drops_stale_invalid_and_conflicting_leases() {
    let mut s = OrchState::default();
    s.add_task("first".into(), vec![], vec![], None).unwrap();
    s.add_task("second".into(), vec![], vec![], None).unwrap();
    s.claim("t1", 1).unwrap();
    s.claim("t2", 2).unwrap();
    s.acquire_lease(1, "t1".into(), vec!["src/**".into()])
        .unwrap();
    // Simulate unsafe state persisted by an older release.
    s.leases.push(Lease {
        id: "old-conflict".into(),
        pane: 999,
        task: "t2".into(),
        paths: vec!["src/lib.rs".into()],
        acquired: 0,
    });
    s.leases.push(Lease {
        id: "old-invalid".into(),
        pane: 1,
        task: "t1".into(),
        paths: vec![" ".into()],
        acquired: 0,
    });

    assert!(s.reconcile_leases());
    assert_eq!(s.leases.len(), 1);
    assert_eq!(s.leases[0].id, "l1");
    assert_eq!(s.leases[0].pane, 1);
}

#[test]
fn binding_a_task_keeps_explicit_and_declared_paths() {
    let mut s = OrchState::default();
    let task = s
        .add_task("work".into(), vec!["src/**".into()], vec![], None)
        .unwrap();
    s.acquire_lease(7, task.id.clone(), vec!["docs/**".into()])
        .unwrap();
    s.claim(&task.id, 9).unwrap();

    s.bind_task_paths(&task.id, 9, &task.paths).unwrap();

    assert_eq!(s.leases.len(), 2);
    assert!(s.leases.iter().all(|lease| lease.pane == 9));
    assert!(s
        .leases
        .iter()
        .flat_map(|lease| &lease.paths)
        .any(|path| path == "docs/**"));
    assert!(s
        .leases
        .iter()
        .flat_map(|lease| &lease.paths)
        .any(|path| path == "src/**"));
}

#[test]
fn overlap_rules() {
    assert!(paths_overlap("src/auth/**", "src/auth/token.rs"));
    assert!(paths_overlap("src/auth", "src/auth/**"));
    assert!(paths_overlap("src/auth/**", "src/auth/**"));
    assert!(!paths_overlap("src/auth/**", "src/api/**"));
    assert!(!paths_overlap("src/a", "src/ab")); // segment boundary
    assert!(paths_overlap("src", "src/anything/deep"));
    assert!(paths_overlap("src/**/token.rs", "src/api/client.rs"));
    assert!(paths_overlap("src/*.rs", "src/bin/main.rs"));
    assert!(paths_overlap("*.rs", "docs/readme.md"));
    assert!(paths_overlap(r"src\auth\**", "src/auth/token.rs"));
}
