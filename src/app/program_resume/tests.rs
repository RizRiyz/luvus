use super::*;
#[cfg(unix)]
use crate::app::tests::repo_with_sibling_worktree;
use std::sync::mpsc;

// Opt in before App::new so PTY ingestion and snapshot capture see the
// same setting, including on Windows where the feature defaults off.
fn resume_env(tag: &str) -> persist::TestEnv {
    let env = persist::test_env(tag);
    let mut config = crate::config::Config::default();
    config.session.program_resume = true;
    crate::config::save(&config);
    env
}

#[test]
fn program_resume_results_are_fenced_across_disable_and_pty_identity() {
    let _env = resume_env("resume-fence");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    let (root, start, epoch) = {
        let pane = app.panes.get(&id).unwrap();
        let root = pane.child_pid.load(std::sync::atomic::Ordering::SeqCst);
        assert_ne!(root, 0);
        let start = pane
            .terminal_runtime()
            .and_then(|runtime| runtime.start_marker)
            .expect("pty start marker");
        let epoch = pane.resume().lock().unwrap().epoch();
        (root, start, epoch)
    };
    let cwd = std::env::temp_dir();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let report = crate::terminal::program_resume::Report {
        pid: root,
        time: now,
        action: Some(crate::terminal::program_resume::ReportAction::Command {
            argv: vec!["nvim".into()],
            cwd: Some(cwd.display().to_string()),
        }),
    };
    let observed = Some((
        crate::terminal::program_resume::ProcessIdentity {
            start: "start".into(),
            user: "user".into(),
            cwd: Some(cwd),
            direct: true,
        },
        0,
    ));
    app.panes
        .get(&id)
        .unwrap()
        .resume()
        .lock()
        .unwrap()
        .clear_reports();
    assert!(!app.apply_program_resume(
        id,
        epoch,
        root,
        start.clone(),
        vec![(report.clone(), observed.clone())],
    ));
    let epoch = app.panes[&id].resume().lock().unwrap().epoch();
    assert!(!app.apply_program_resume(
        id,
        epoch,
        root.wrapping_add(1),
        start.clone(),
        vec![(report.clone(), observed.clone())],
    ));
    assert!(!app.apply_program_resume(
        id,
        epoch,
        root,
        "replaced-pty".into(),
        vec![(report.clone(), observed.clone())],
    ));
    app.config.session.program_resume = false;
    assert!(!app.apply_program_resume(
        id,
        epoch,
        root,
        start.clone(),
        vec![(report.clone(), observed.clone())],
    ));
    app.config.session.program_resume = true;
    let mut stale = report.clone();
    stale.time = now.saturating_sub(120);
    assert!(
        !app.apply_program_resume(
            id,
            epoch,
            root,
            start.clone(),
            vec![(stale, observed.clone())]
        ),
        "a delayed report must not reinstate a command"
    );
    assert!(app.apply_program_resume(id, epoch, root, start, vec![(report, observed)],));
    assert_eq!(
        app.panes[&id]
            .resume()
            .lock()
            .unwrap()
            .command()
            .unwrap()
            .program_name(),
        "nvim"
    );
}

#[test]
fn resume_report_is_collected_after_send_clears_output_pending() {
    let _env = resume_env("resume-send-pending");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    let token = app.panes[&id].resume().lock().unwrap().token().to_string();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let pid = app.panes[&id]
        .child_pid
        .load(std::sync::atomic::Ordering::SeqCst);
    let body = format!("pid={pid}:time={now}:argv=bnZpbQ==");
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(body.as_bytes());
    hasher.update(b":");
    hasher.update(token.as_bytes());
    let mac = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let frame = format!("\x1b]7577;{body}:mac={mac}\x07");
    // The live shell reader shares the original flag and can set it again
    // between `send` and this assertion. Observe a flag the reader does
    // not own so the clear is deterministic.
    app.panes
        .get_mut(&id)
        .unwrap()
        .isolate_output_pending_for_test();
    app.panes[&id].mark_data_pending_for_test();
    assert!(app.panes[&id].has_data_pending());
    assert!(app.panes[&id].ingest_resume_for_test(frame.as_bytes()));
    app.panes[&id].send(b"typed\n");
    assert!(
        !app.panes[&id].has_data_pending(),
        "send clears output coalescing without dropping the resume wake"
    );
    app.rearm_pty_notify();
    assert!(
        app.panes[&id]
            .resume()
            .lock()
            .unwrap()
            .take_pending()
            .is_empty(),
        "Pane::send must not drop a resume report armed beside data_pending"
    );
}

#[test]
fn fallback_shell_clears_the_restored_program_label() {
    let _env = resume_env("resume-fallback-label");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    let cwd = app.panes[&id].cwd.clone();
    let record = crate::terminal::program_resume::PrivateResume {
        argv: vec!["missing-program".into(), "secret".into()],
        reported_cwd: Some(cwd.clone()),
        owner_cwd: Some(cwd.clone()),
        owner: 4,
        start: "old".into(),
        user: "user".into(),
        reported_at: 10,
        direct: true,
        depth: 0,
    };
    app.panes[&id]
        .resume()
        .lock()
        .unwrap()
        .install_private(record);
    let token = app.panes[&id].resume().lock().unwrap().token().to_string();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let body = format!("pid=9:time={now}:argv=bnZpbQ==");
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(body.as_bytes());
    hasher.update(b":");
    hasher.update(token.as_bytes());
    let mac = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let frame = format!("\x1b]7577;{body}:mac={mac}\x07");
    assert!(app.panes[&id].ingest_resume_for_test(frame.as_bytes()));
    let epoch = app.panes[&id].resume().lock().unwrap().epoch();
    app.panes.get_mut(&id).unwrap().command = "missing-program".into();
    app.status.get_mut(&id).unwrap().agent = "missing-program".into();
    app.handle_event(crate::event::AppEvent::PtyReady {
        id,
        cwd,
        launched_command: Some("sh".into()),
        used_fallback: true,
    });
    assert!(app.panes[&id].resume().lock().unwrap().command().is_none());
    assert_eq!(
        app.panes[&id].resume().lock().unwrap().epoch(),
        epoch,
        "fallback must not invalidate an in-flight report"
    );
    let still_queued = app.panes[&id].resume().lock().unwrap().take_pending().len();
    let submitted = app.resume_jobs.contains_key(&id);
    assert!(
        still_queued + usize::from(submitted) >= 1,
        "fallback keeps the new root's report queued or in flight, not discarded"
    );
    assert_eq!(app.panes[&id].command, "sh");
    assert_eq!(app.status[&id].agent, "sh");
}

#[test]
fn unresolved_resume_observation_fails_closed_for_that_pane_only() {
    let _env = resume_env("resume-fail-closed");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let affected = app.layout().focus;
    let other_id = crate::ids::PaneId::alloc();
    let other = crate::terminal::pty::Pane::spawn_restored(
        other_id,
        80,
        24,
        std::env::temp_dir(),
        &[],
        app.app_tx.clone(),
        None,
        &crate::platform::resolve_shell(&app.config.shell),
        500,
        crate::terminal::appearance::PaneAppearance::default(),
        &app.graphics,
    );
    let record = |owner| crate::terminal::program_resume::PrivateResume {
        argv: vec!["nvim".into(), "secret".into()],
        reported_cwd: Some(std::env::temp_dir()),
        owner_cwd: Some(std::env::temp_dir()),
        owner,
        start: "start".into(),
        user: "user".into(),
        reported_at: 10,
        direct: true,
        depth: 0,
    };
    app.panes[&affected]
        .resume()
        .lock()
        .unwrap()
        .install_private(record(4));
    other.resume().lock().unwrap().install_private(record(5));
    app.panes.insert(other_id, other);
    app.fail_closed_unresolved_resume();
    assert!(
        app.panes[&affected]
            .resume()
            .lock()
            .unwrap()
            .command()
            .is_some(),
        "a resolved hint is saved"
    );
    assert!(app.panes[&other_id]
        .resume()
        .lock()
        .unwrap()
        .command()
        .is_some());
    app.resume_jobs.insert(affected, ResumeJob::Observing);
    app.fail_closed_unresolved_resume();
    assert!(
        app.panes[&affected]
            .resume()
            .lock()
            .unwrap()
            .command()
            .is_none(),
        "an observation that did not finish is not saved"
    );
    assert!(
        app.panes[&other_id]
            .resume()
            .lock()
            .unwrap()
            .command()
            .is_some(),
        "another pane's hint is unaffected"
    );
    assert!(app.resume_jobs.is_empty());
}

#[test]
fn shutdown_snapshot_keeps_spawn_results() {
    let id = crate::ids::PaneId::alloc();
    assert!(crate::event::settles_before_snapshot(
        &crate::event::AppEvent::PtyExit(id)
    ));
    assert!(crate::event::settles_before_snapshot(
        &crate::event::AppEvent::PtyReady {
            id,
            cwd: std::env::temp_dir(),
            launched_command: Some("sh".into()),
            used_fallback: true,
        }
    ));
    assert!(crate::event::settles_before_snapshot(
        &crate::event::AppEvent::PtyReaped(id, PtyExitStatus::default())
    ));
    assert!(crate::event::settles_before_snapshot(
        &crate::event::AppEvent::PtyIoClosed(id)
    ));
    assert!(!crate::event::settles_before_snapshot(
        &crate::event::AppEvent::PtyData(id)
    ));
}

#[test]
fn resume_opt_out_at_startup_scrubs_the_previous_hint() {
    let _env = resume_env("resume-startup-disabled");
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx.clone()).unwrap();
    let id = app.layout().focus;
    install_resume_hint(&mut app, id, "vim", 42);
    assert!(persist::capture_session(&app).write());
    assert_eq!(saved_resume_programs(&persist::load().unwrap()), ["vim"]);
    app.config.session.program_resume = false;
    crate::config::save(&app.config);
    drop(app);
    let mut restored = App::from_snapshot(persist::load().unwrap(), tx).unwrap();
    assert!(restored.persist_session_now && restored.session_dirty);
    restored.schedule_session_save();
    pump_resume_io(&mut restored, &rx);
    assert!(saved_resume_programs(&persist::load().unwrap()).is_empty());
    restored.drain_io_jobs();
}

#[test]
fn resume_private_argv_never_becomes_native_agent_flags() {
    let _env = resume_env("resume-private-args");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    app.status.get_mut(&id).unwrap().agent_session = Some(AgentSession {
        agent: "claude".into(),
        session_id: "s-flags".into(),
    });
    app.proc_commands
        .insert(id, vec!["claude --model private_marker".into()]);
    let snapshot = |app: &App| serde_json::to_string(&persist::snapshot(app)).unwrap();
    assert!(snapshot(&app).contains("private_marker"));
    install_resume_hint(&mut app, id, "claude", 42);
    for enabled in [true, false] {
        app.config.session.program_resume = enabled;
        assert!(!snapshot(&app).contains("private_marker"));
    }
}

fn install_resume_hint(app: &mut App, id: PaneId, program: &str, owner: u32) {
    let cwd = app.panes[&id].cwd.clone();
    app.panes[&id].resume().lock().unwrap().install_private(
        crate::terminal::program_resume::PrivateResume {
            argv: vec![program.into(), "secret-marker".into()],
            reported_cwd: Some(cwd.clone()),
            owner_cwd: Some(cwd),
            owner,
            start: format!("start-{owner}"),
            user: "user".into(),
            reported_at: 10 + u64::from(owner),
            direct: true,
            depth: 0,
        },
    );
}

fn saved_resume_programs(snap: &persist::SessionSnapshot) -> Vec<String> {
    let mut programs = snap
        .workspaces
        .iter()
        .flat_map(|workspace| &workspace.tabs)
        .flat_map(|tab| &tab.panes)
        .filter_map(|(_, pane)| {
            pane.program_resume
                .as_ref()
                .and_then(|record| record.argv.first().cloned())
        })
        .collect::<Vec<_>>();
    programs.sort();
    programs
}

fn pump_resume_io(app: &mut App, rx: &mpsc::Receiver<AppEvent>) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let busy = app.session_save_inflight
            || app
                .resume_jobs
                .values()
                .any(|job| !matches!(job, ResumeJob::Clear { .. }));
        if !busy {
            match rx.try_recv() {
                Ok(event) => {
                    app.handle_event(event);
                    continue;
                }
                Err(_) => break,
            }
        }
        if let Ok(event) = rx.recv_timeout(Duration::from_millis(100)) {
            app.handle_event(event);
        }
    }
}

fn queue_resume_report(app: &App, id: PaneId) {
    let token = app.panes[&id].resume().lock().unwrap().token().to_string();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let body = format!("pid=9:time={now}:clear=1");
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(body.as_bytes());
    hasher.update(b":");
    hasher.update(token.as_bytes());
    let mac = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let frame = format!("\x1b]7577;{body}:mac={mac}\x07");
    assert!(
        app.panes[&id].ingest_resume_for_test(frame.as_bytes()),
        "the report must stay pending"
    );
}

#[test]
fn capture_omits_a_pending_resume_hint_and_keeps_the_other_pane() {
    let _env = resume_env("resume-capture-pending");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let affected = app.layout().focus;
    install_resume_hint(&mut app, affected, "nvim", 4);
    let other = app
        .split_pane(affected, Axis::Col, false)
        .expect("sibling pane");
    install_resume_hint(&mut app, other, "vim", 5);
    queue_resume_report(&app, affected);
    assert!(
        app.panes[&affected]
            .resume()
            .lock()
            .unwrap()
            .command()
            .is_some(),
        "a pending report does not erase the in-memory command by itself"
    );
    assert!(persist::capture_session(&app).write());
    assert_eq!(
        saved_resume_programs(&persist::load().unwrap()),
        vec!["vim".to_string()],
        "the unresolved pane is omitted and the sibling hint is kept"
    );
    app.drain_io_jobs();
}

#[test]
fn shutdown_clears_a_trailing_pending_report_without_the_other_pane() {
    let _env = resume_env("resume-shutdown-pending");
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let affected = app.layout().focus;
    install_resume_hint(&mut app, affected, "nvim", 4);
    let other = app
        .split_pane(affected, Axis::Col, false)
        .expect("sibling pane");
    install_resume_hint(&mut app, other, "vim", 5);
    queue_resume_report(&app, affected);
    app.settle_shutdown_for_snapshot(&rx, Instant::now());
    assert!(
        app.panes[&affected]
            .resume()
            .lock()
            .unwrap()
            .command()
            .is_none(),
        "an unresolved trailing report is not saved"
    );
    assert_eq!(
        app.panes[&other]
            .resume()
            .lock()
            .unwrap()
            .command()
            .unwrap()
            .program_name(),
        "vim"
    );
    assert!(app.resume_jobs.is_empty());
    app.drain_io_jobs();
}

#[test]
fn shutdown_settles_paired_pty_exit_in_either_order() {
    for io_first in [true, false] {
        let _env = resume_env(&format!("resume-exit-order-{io_first}"));
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx.clone()).unwrap();
        let hinted = app.layout().focus;
        install_resume_hint(&mut app, hinted, "nvim", 4);
        let other = app
            .split_pane(hinted, Axis::Col, false)
            .expect("sibling pane");
        install_resume_hint(&mut app, other, "vim", 5);
        let status = PtyExitStatus {
            exit_code: Some(0),
            signal: None,
        };
        if io_first {
            tx.send(AppEvent::PtyIoClosed(hinted)).unwrap();
            tx.send(AppEvent::PtyReaped(hinted, status)).unwrap();
        } else {
            tx.send(AppEvent::PtyReaped(hinted, status)).unwrap();
            tx.send(AppEvent::PtyIoClosed(hinted)).unwrap();
        }
        app.settle_shutdown_for_snapshot(&rx, Instant::now() + Duration::from_secs(2));
        assert!(
            !app.panes.contains_key(&hinted),
            "both exit halves close the pane before the snapshot, io_first={io_first}"
        );
        assert_eq!(
            app.panes[&other]
                .resume()
                .lock()
                .unwrap()
                .command()
                .unwrap()
                .program_name(),
            "vim"
        );
        app.drain_io_jobs();
    }
}

#[test]
fn shutdown_keeps_a_pane_after_only_one_exit_event() {
    let _env = resume_env("resume-exit-half");
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx.clone()).unwrap();
    let hinted = app.layout().focus;
    install_resume_hint(&mut app, hinted, "nvim", 4);
    tx.send(AppEvent::PtyReaped(
        hinted,
        PtyExitStatus {
            exit_code: Some(0),
            signal: None,
        },
    ))
    .unwrap();
    app.settle_shutdown_for_snapshot(&rx, Instant::now() + Duration::from_secs(2));
    assert!(
        app.panes.contains_key(&hinted),
        "one half of a normal exit does not close the pane"
    );
    assert_eq!(
        app.panes[&hinted]
            .resume()
            .lock()
            .unwrap()
            .command()
            .unwrap()
            .program_name(),
        "nvim"
    );
    app.drain_io_jobs();
}

#[test]
fn resume_background_close_preserves_focus_and_waits_for_module_reply() {
    let _env = resume_env("resume-background-close");
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    for method in ["terminal.backend.close", "module.pane.close"] {
        let target = app.layout().focus;
        let focus = app.split_pane(target, Axis::Col, false).unwrap();
        app.focus_pane_global(focus);
        let params = if method == "module.pane.close" {
            install_resume_hint(&mut app, target, "vim", 10);
            json!({"pane":target.0.to_string()})
        } else {
            let runtime = app.panes[&target].terminal_runtime().unwrap();
            json!({"server_generation":app.backend_server_generation,"terminal_id":runtime.terminal_id,"pane_id":target.0.to_string()})
        };
        let (reply, result) = mpsc::channel();
        app.handle_event(AppEvent::Api(ApiRequest {
            id: "close".into(),
            method: method.into(),
            params,
            reply,
        }));
        assert_eq!(app.layout().focus, focus);
        if method == "module.pane.close" {
            assert!(result.try_recv().is_err());
            pump_resume_io(&mut app, &rx);
        }
        let response = result.try_recv().unwrap();
        assert!(response.contains("result"), "{response}");
        assert!(!app.panes.contains_key(&target));
        assert_eq!(app.layout().focus, focus);
    }
    app.drain_io_jobs();
}

#[test]
fn resume_last_tab_close_persists_the_closed_workspace_before_reply() {
    let _env = resume_env("resume-last-tab");
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    let cwd = app.ws().cwd.clone();
    install_resume_hint(&mut app, id, "vim", 10);
    let (reply, result) = mpsc::channel();
    app.handle_event(AppEvent::Api(ApiRequest {
        id: "last".into(),
        method: "tab.close".into(),
        params: json!({}),
        reply,
    }));
    assert!(result.try_recv().is_err());
    pump_resume_io(&mut app, &rx);
    assert!(result.try_recv().unwrap().contains("result"));
    let snapshot = persist::load().unwrap();
    assert!(snapshot.closed_workspace_paths.contains(&cwd));
    assert!(snapshot.workspaces.is_empty());
    app.drain_io_jobs();
}

#[test]
fn resume_close_targets_original_panes_across_splits_and_moves() {
    let _env = resume_env("resume-close-layout");
    for action in ["tab.close", "workspace.close", "move"] {
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        let original = app.layout().focus;
        install_resume_hint(&mut app, original, "vim", 10);
        let other = if action == "move" {
            app.run_cmd(crate::app::keys::Cmd::NewTab);
            let other = app.layout().focus;
            app.close_tab(0);
            app.move_pane_to_tab(original, MoveTarget::Tab(1)).unwrap();
            other
        } else {
            assert_eq!(
                app.dispatch(action, &json!({})).unwrap_err().0,
                RESUME_CLOSE_PENDING
            );
            app.split_pane(original, Axis::Col, false).unwrap()
        };
        pump_resume_io(&mut app, &rx);
        assert!(!app.panes.contains_key(&original));
        assert!(app.panes.contains_key(&other));
        assert_eq!(app.layout().leaves(), vec![other]);
        assert!(saved_resume_programs(&persist::load().unwrap()).is_empty());
        app.drain_io_jobs();
    }
}

#[test]
fn resume_close_waits_for_save_and_never_releases_a_failed_delete() {
    let _env = resume_env("resume-delete");
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    install_resume_hint(&mut app, id, "vim", 42);
    let (start, ready) = mpsc::channel();
    std::fs::create_dir_all(persist::session_dir().join("session.json")).unwrap();
    app.close_workspace_when_saved(app.ws().id.clone(), true, Some(start));
    assert!(matches!(ready.try_recv(), Err(mpsc::TryRecvError::Empty)));
    pump_resume_io(&mut app, &rx);
    assert!(matches!(
        ready.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
    assert_eq!(app.layout().focus, id);
    app.drain_io_jobs();
}

#[cfg(unix)]
#[test]
fn resume_worktree_remove_waits_for_snapshot_before_git() {
    let _env = resume_env("resume-remove");
    let (base, _, path) = repo_with_sibling_worktree("resume-remove");
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    assert!(app.create_workspace_at(path.clone()));
    let id = app.layout().focus;
    install_resume_hint(&mut app, id, "vim", 42);
    let snapshot = persist::session_dir().join("session.json");
    std::fs::create_dir_all(&snapshot).unwrap();
    for success in [false, true] {
        if success {
            std::fs::remove_dir(&snapshot).unwrap();
        }
        let (reply, result) = mpsc::channel();
        app.handle_event(AppEvent::Api(ApiRequest {
            id: "remove".into(),
            method: "worktree.remove".into(),
            params: json!({
                "path":path,
                "force":true,
                "if_revision":crate::ipc::api::current_sequence(&app.events)
            }),
            reply,
        }));
        assert!(path.exists());
        assert!(result.try_recv().is_err());
        // Unrelated activity while the session is being saved.
        app.emit_event("test.activity", json!({}));
        pump_resume_io(&mut app, &rx);
        let response = result.try_recv().unwrap();
        assert!(
            response.contains(if success { "result" } else { "persist_failed" }),
            "{response}"
        );
        assert_eq!(path.exists(), !success);
        assert_eq!(app.panes.contains_key(&id), !success);
    }
    app.drain_io_jobs();
    drop(app);
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn closed_and_cleared_resume_hints_do_not_return_from_a_stale_snapshot() {
    let _env = resume_env("resume-close-suppress");
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let affected = app.layout().focus;
    install_resume_hint(&mut app, affected, "nvim", 4);
    let other = app
        .split_pane(affected, Axis::Col, false)
        .expect("sibling pane");
    install_resume_hint(&mut app, other, "vim", 5);
    // An older capture already queued on the serial worker must finish first.
    app.schedule_session_save();
    let root = app.panes[&affected]
        .child_pid
        .load(std::sync::atomic::Ordering::SeqCst);
    let start = app.panes[&affected]
        .terminal_runtime()
        .and_then(|runtime| runtime.start_marker)
        .expect("synchronous pane has a start marker");
    let epoch = app.panes[&affected].resume().lock().unwrap().epoch();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let cwd = app.panes[&affected].cwd.clone();
    let _ = app.apply_program_resume(
        affected,
        epoch,
        root,
        start,
        vec![(
            crate::terminal::program_resume::Report {
                pid: root,
                time: now,
                action: Some(crate::terminal::program_resume::ReportAction::Clear),
            },
            Some((
                crate::terminal::program_resume::ProcessIdentity {
                    start: "live".into(),
                    user: "user".into(),
                    cwd: Some(cwd),
                    direct: true,
                },
                0,
            )),
        )],
    );
    pump_resume_io(&mut app, &rx);
    assert!(
        app.panes[&affected]
            .resume()
            .lock()
            .unwrap()
            .command()
            .is_none(),
        "a durable clear removes the in-memory hint"
    );

    assert_eq!(
        saved_resume_programs(&persist::load().unwrap()),
        vec!["vim".to_string()],
        "the cleared hint does not return, and the other pane stays"
    );

    install_resume_hint(&mut app, affected, "nvim", 6);
    assert!(persist::capture_session(&app).write());
    let path = crate::persist::session_dir().join("session.json");
    let mut value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for workspace in value["workspaces"].as_array_mut().unwrap() {
        for tab in workspace["tabs"].as_array_mut().unwrap() {
            for pane in tab["panes"].as_array_mut().unwrap() {
                if pane[1]["program_resume"]["argv"][0].as_str() == Some("nvim") {
                    pane[0] = json!(424_242);
                }
            }
        }
    }
    std::fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    app.close_pane(affected);
    pump_resume_io(&mut app, &rx);
    assert!(!app.panes.contains_key(&affected));
    assert_eq!(
        app.panes[&other]
            .resume()
            .lock()
            .unwrap()
            .command()
            .unwrap()
            .program_name(),
        "vim"
    );
    assert_eq!(
        saved_resume_programs(&persist::load().unwrap()),
        vec!["vim".to_string()],
        "a remapped id does not resurrect a closed hint"
    );
    app.drain_io_jobs();
}

#[test]
fn close_stays_open_when_resume_retirement_cannot_be_saved() {
    let _env = resume_env("resume-close-persist-failed");
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    install_resume_hint(&mut app, id, "nvim", 4);
    std::fs::create_dir_all(persist::session_dir().join("session.json")).unwrap();
    let (reply_tx, reply_rx) = mpsc::channel();
    app.handle_event(AppEvent::Api(crate::ipc::api::ApiRequest {
        id: "close".into(),
        method: "pane.close".into(),
        params: json!({}),
        reply: reply_tx,
    }));
    assert!(
        reply_rx.try_recv().is_err(),
        "the close is not reported before retirement is durable"
    );
    pump_resume_io(&mut app, &rx);
    let response = reply_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("retirement replies");
    assert!(response.contains("persist_failed"), "{response}");
    assert!(app.panes.contains_key(&id));
    assert_eq!(
        app.panes[&id]
            .resume()
            .lock()
            .unwrap()
            .command()
            .unwrap()
            .program_name(),
        "nvim"
    );
    let tab_error = app
        .dispatch("tab.close", &json!({}))
        .expect_err("tab close waits for retirement");
    assert_eq!(tab_error.0, RESUME_CLOSE_PENDING);
    pump_resume_io(&mut app, &rx);
    assert!(app.panes.contains_key(&id));
    let workspace_error = app
        .dispatch("workspace.close", &json!({}))
        .expect_err("workspace close waits for retirement");
    assert_eq!(workspace_error.0, RESUME_CLOSE_PENDING);
    pump_resume_io(&mut app, &rx);
    assert!(app.panes.contains_key(&id));
    app.drain_io_jobs();
}

#[test]
fn failed_clear_retirement_keeps_report_order_and_observation() {
    let _env = resume_env("resume-replay-order");
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    install_resume_hint(&mut app, id, "nvim", 4);
    std::fs::create_dir_all(persist::session_dir().join("session.json")).unwrap();
    let root = app.panes[&id]
        .child_pid
        .load(std::sync::atomic::Ordering::SeqCst);
    let start = app.panes[&id]
        .terminal_runtime()
        .and_then(|runtime| runtime.start_marker)
        .unwrap();
    let epoch = app.panes[&id].resume().lock().unwrap().epoch();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let cwd = app.panes[&id].cwd.clone();
    let clear = (
        crate::terminal::program_resume::Report {
            pid: root,
            time: now,
            action: Some(crate::terminal::program_resume::ReportAction::Clear),
        },
        Some((
            crate::terminal::program_resume::ProcessIdentity {
                start: "live".into(),
                user: "user".into(),
                cwd: Some(cwd.clone()),
                direct: true,
            },
            0,
        )),
    );
    let followed = (
        crate::terminal::program_resume::Report {
            pid: root,
            time: now,
            action: Some(crate::terminal::program_resume::ReportAction::Command {
                argv: vec!["vim".into()],
                cwd: Some(cwd.display().to_string()),
            }),
        },
        Some((
            crate::terminal::program_resume::ProcessIdentity {
                start: "followed".into(),
                user: "user".into(),
                cwd: Some(cwd),
                direct: false,
            },
            3,
        )),
    );
    let _ = app.apply_program_resume(id, epoch, root, start, vec![clear, followed]);
    pump_resume_io(&mut app, &rx);
    let ResumeJob::Clear { reports, .. } = &app.resume_jobs[&id] else {
        panic!("clear must be retained")
    };
    assert_eq!(reports.len(), 2);
    assert!(matches!(
        reports[0].0.action,
        Some(crate::terminal::program_resume::ReportAction::Clear)
    ));
    assert_eq!(reports[0].1.as_ref().unwrap().0.start, "live");
    assert_eq!(reports[1].1.as_ref().unwrap().1, 3);
    assert_eq!(reports[1].1.as_ref().unwrap().0.start, "followed");
    assert_eq!(
        app.panes[&id]
            .resume()
            .lock()
            .unwrap()
            .command()
            .unwrap()
            .program_name(),
        "nvim",
        "a failed retirement does not drop the hint"
    );
    std::fs::remove_dir(persist::session_dir().join("session.json")).unwrap();
    app.collect_program_resume(id);
    assert!(matches!(
        app.resume_jobs.get(&id),
        Some(ResumeJob::Clear { .. })
    ));
    app.schedule_session_save();
    pump_resume_io(&mut app, &rx);
    assert_eq!(
        app.panes[&id]
            .resume()
            .lock()
            .unwrap()
            .command()
            .unwrap()
            .program_name(),
        "vim"
    );
    app.drain_io_jobs();
}

#[test]
fn an_accepted_clear_survives_a_save_longer_than_the_acceptance_window() {
    let _env = resume_env("resume-late-clear");
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    install_resume_hint(&mut app, id, "nvim", 4);
    let root = app.panes[&id]
        .child_pid
        .load(std::sync::atomic::Ordering::SeqCst);
    let start = app.panes[&id]
        .terminal_runtime()
        .and_then(|runtime| runtime.start_marker)
        .unwrap();
    let epoch = app.panes[&id].resume().lock().unwrap().epoch();
    let accepted_at = crate::automation::unix_now() - 300;
    let observed = |pid, action| {
        (
            Report {
                pid,
                time: accepted_at,
                action: Some(action),
            },
            Some((
                ProcessIdentity {
                    start: "live".into(),
                    user: "user".into(),
                    cwd: None,
                    direct: false,
                },
                1,
            )),
        )
    };
    let reports = vec![
        observed(root, ReportAction::Clear),
        observed(
            root + 1,
            ReportAction::Command {
                argv: vec!["vim".into()],
                cwd: None,
            },
        ),
    ];
    app.apply_resume_reports(id, epoch, root, start, reports, accepted_at);
    assert!(matches!(
        app.resume_jobs.get(&id),
        Some(ResumeJob::Clear { .. })
    ));
    pump_resume_io(&mut app, &rx);
    assert!(!app.resume_jobs.contains_key(&id));
    assert!(
        app.panes[&id].resume().lock().unwrap().command().is_none(),
        "the old command is gone, and a late new one is refused"
    );
    assert!(persist::capture_session(&app).write());
    assert!(saved_resume_programs(&persist::load().unwrap()).is_empty());
    app.drain_io_jobs();
}

#[test]
fn a_close_that_waits_for_a_save_replies_with_the_revision() {
    let _env = resume_env("resume-close-revision");
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let first = app.layout().focus;
    let id = app.split_pane(first, Axis::Col, false).expect("sibling");
    install_resume_hint(&mut app, id, "nvim", 4);
    let (reply_tx, reply_rx) = mpsc::channel();
    app.handle_event(AppEvent::Api(crate::ipc::api::ApiRequest {
        id: "close".into(),
        method: "pane.close".into(),
        params: json!({"pane": id.0.to_string()}),
        reply: reply_tx,
    }));
    assert!(reply_rx.try_recv().is_err(), "the close waits for the save");
    while app.session_save_inflight {
        let event = rx.recv_timeout(Duration::from_secs(5)).expect("save");
        app.handle_event(event);
    }
    let response: Value =
        serde_json::from_str(&reply_rx.recv_timeout(Duration::from_secs(1)).unwrap()).unwrap();
    assert!(!app.panes.contains_key(&id));
    assert_eq!(response["result"]["type"], "ok", "{response}");
    let revision = response["result"]["revision"].as_u64().expect("revision");
    assert!(revision > 0 && revision <= crate::ipc::api::current_sequence(&app.events));
    app.drain_io_jobs();
}

#[test]
fn a_hint_held_for_a_provider_removal_stays_out_of_every_save() {
    let _env = resume_env("resume-removal-hold");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    install_resume_hint(&mut app, id, "vim", 42);
    assert_eq!(saved_resume_programs(&persist::snapshot(&app)), ["vim"]);
    // The removal's first save retired the hint; the provider is still running.
    app.resume_removal_hold.insert(id);
    assert!(saved_resume_programs(&persist::snapshot(&app)).is_empty());
    // A failed removal keeps the pane: its hint is saved again, promptly.
    app.session_dirty = false;
    app.release_resume_removal_hold();
    assert!(app.session_dirty);
    assert_eq!(saved_resume_programs(&persist::snapshot(&app)), ["vim"]);
    // A successful removal closed the pane, so there is nothing to resave.
    app.resume_removal_hold.insert(PaneId(u32::MAX));
    app.session_dirty = false;
    app.release_resume_removal_hold();
    assert!(!app.session_dirty);
}

#[test]
fn a_hint_left_out_while_its_report_is_checked_is_saved_again() {
    let _env = resume_env("resume-check-resave");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    install_resume_hint(&mut app, id, "vim", 42);
    // A save taken while the report is checked leaves the hint out.
    app.resume_jobs.insert(id, ResumeJob::Observing);
    assert!(saved_resume_programs(&persist::snapshot(&app)).is_empty());
    // The check rejects the report without changing the hint: save it again.
    app.session_dirty = false;
    app.resume_jobs.remove(&id);
    app.resave_released_resume_hint(id);
    assert!(app.session_dirty);
    assert_eq!(saved_resume_programs(&persist::snapshot(&app)), ["vim"]);
    // A deferred report that comes to nothing on retry is resaved too.
    app.resume_jobs.insert(id, ResumeJob::Deferred);
    assert!(saved_resume_programs(&persist::snapshot(&app)).is_empty());
    app.session_dirty = false;
    app.retry_program_resume();
    assert!(!app.resume_jobs.contains_key(&id));
    assert!(app.session_dirty);
    assert_eq!(saved_resume_programs(&persist::snapshot(&app)), ["vim"]);
    // A pane with no retained command has nothing to save again.
    let other = PaneId(u32::MAX);
    app.session_dirty = false;
    app.resave_released_resume_hint(other);
    assert!(!app.session_dirty);
}
