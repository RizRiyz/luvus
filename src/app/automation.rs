use super::*;
use crate::automation::{AutomationRun, RunStatus};
use crate::orch::{AutomationProvenance, TaskStatus};

impl App {
    /// Recover persisted run/task links once the detached server owns the app.
    /// No timer, worker, or client is created by this bookkeeping step.
    pub fn reconcile_automations(&mut self) -> bool {
        let now = crate::automation::unix_now();
        self.automation.ready_active_targets.clear();
        self.automation.active_target_states.clear();
        let durable_ids = self
            .automation
            .automations
            .iter()
            .filter(|automation| automation.target.is_durable_active_agent())
            .map(|automation| automation.id.clone())
            .collect::<Vec<_>>();
        for id in durable_ids {
            self.automation
                .active_target_states
                .insert(id, crate::automation::ActiveTargetState::NeedsRebind);
        }
        let expired_active = self.expire_active_agent_targets(
            None,
            "active-agent automation target belonged to the previous server lifetime",
            now,
        );
        // PTYs are children of one server lifetime. Even when session restore
        // recreates a tab or worktree at the same location, it cannot prove
        // that the scheduled agent process survived. Fail those durable tasks
        // before reconciling run links so they cannot remain falsely Running
        // or be launched a second time after restart.
        let interrupted: Vec<String> = self
            .orch
            .tasks
            .iter()
            .filter(|task| {
                task.automation.is_some()
                    && matches!(
                        task.status,
                        TaskStatus::Claimed
                            | TaskStatus::Running
                            | TaskStatus::Blocked
                            | TaskStatus::Review
                    )
            })
            .map(|task| task.id.clone())
            .collect();
        let interrupted = self.mark_automation_tasks_interrupted(
            &interrupted,
            "automation worker did not survive the previous server lifetime",
        );
        let run_ids: Vec<String> = self
            .automation
            .runs
            .iter()
            .filter(|run| run.status.is_live())
            .map(|run| run.id.clone())
            .collect();
        let mut changed = expired_active || !interrupted.is_empty();
        for run_id in run_ids {
            let linked = self
                .automation
                .run(&run_id)
                .and_then(|run| run.task_id.as_deref())
                .and_then(|task_id| self.orch.task(task_id))
                .or_else(|| self.orch.task_for_automation_run(&run_id))
                .cloned();
            if let Some(task) = linked {
                let task_id = task.id.clone();
                if self
                    .automation
                    .run(&run_id)
                    .is_some_and(|run| run.task_id.as_deref() != Some(task_id.as_str()))
                {
                    let _ = self.automation.bind_task(&run_id, task_id.clone(), now);
                    changed = true;
                }
                if task.status == TaskStatus::Queued
                    && task.assignee.is_none()
                    && task.worker_mode.is_none()
                    && task.worktree.is_none()
                    && task.workspace_worker.is_none()
                {
                    // The server stopped after the durable ORCH provenance was
                    // written but before the worker launch committed. Reuse the
                    // same task/run pair and return it to the launch queue.
                    let _ = self.automation.set_run_status(
                        &run_id,
                        RunStatus::Pending,
                        Some("recovering an interrupted agent launch".into()),
                        now,
                    );
                    changed = true;
                } else {
                    changed |= self.sync_automation_task(&task_id);
                }
            } else if self
                .automation
                .run(&run_id)
                .is_some_and(|run| run.status != RunStatus::Pending)
            {
                let _ = self.automation.set_run_status(
                    &run_id,
                    RunStatus::Pending,
                    Some("recovering an interrupted task materialization".into()),
                    now,
                );
                changed = true;
            }
        }
        if changed {
            self.persist_automation();
        }
        changed |= self.reconcile_durable_active_targets(None);
        let restoring_panes = self
            .automation
            .automations
            .iter()
            .filter(|automation| {
                self.automation.active_target_states.get(&automation.id)
                    == Some(&crate::automation::ActiveTargetState::Restoring)
            })
            .filter_map(|automation| match automation.target {
                crate::automation::AutomationTarget::ActiveAgent { pane_id, .. } => {
                    Some(crate::ids::PaneId(pane_id))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        for pane in restoring_panes {
            self.request_proc_scan_if_stale(pane);
        }
        let started = self.start_pending_automation_runs(now);
        changed || started
    }

    /// Move automation-owned ORCH tasks out of a live state after their
    /// execution context disappears. The ORCH record is persisted first; if a
    /// crash lands between the two ledgers, startup reconciliation derives the
    /// automation run's terminal state from this task provenance.
    pub(crate) fn mark_automation_tasks_interrupted(
        &mut self,
        task_ids: &[String],
        message: &str,
    ) -> Vec<String> {
        let mut changed = Vec::new();
        for task_id in task_ids {
            let eligible = self.orch.task(task_id).is_some_and(|task| {
                task.automation.is_some()
                    && matches!(
                        task.status,
                        TaskStatus::Claimed
                            | TaskStatus::Running
                            | TaskStatus::Blocked
                            | TaskStatus::Review
                    )
            });
            if !eligible {
                continue;
            }
            if let Some(task) = self.orch.tasks.iter_mut().find(|task| task.id == *task_id) {
                task.assignee = None;
            }
            if self
                .orch
                .task(task_id)
                .and_then(|task| task.outputs.last())
                .map(String::as_str)
                != Some(message)
            {
                let _ = self.orch.add_output(task_id, message.to_string());
            }
            let _ = self.orch.set_status(task_id, TaskStatus::Failed);
            self.orch.release_task_leases(task_id);
            changed.push(task_id.clone());
        }
        if changed.is_empty() {
            return changed;
        }
        self.orch.save();
        for task_id in &changed {
            let task = self
                .orch
                .task(task_id)
                .map(super::dispatch::task_json)
                .unwrap_or(serde_json::Value::Null);
            self.emit_event("task.updated", task);
        }
        changed
    }

    /// O(1) on ordinary server ticks. Definition scans happen only when the
    /// cached nearest UTC deadline is due.
    pub fn tick_automations(&mut self, now: u64) -> bool {
        if self.automation_save_pending() {
            return false;
        }
        let due = self
            .automation
            .next_deadline()
            .is_some_and(|deadline| deadline <= now);
        if !due {
            return false;
        }
        self.automation.collect_due(now);
        // Persist the advanced deadline and every occurrence outcome before an
        // ORCH task or PTY can be created. A skipped overlap has no pending run
        // to launch, but its occurrence key and next deadline are still durable.
        self.persist_automation();
        self.start_pending_automation_runs(now);
        true
    }

    pub fn start_pending_automation_runs(&mut self, now: u64) -> bool {
        if self.automation_save_pending() {
            return false;
        }
        let pending = self.automation.pending_runs();
        let mut changed = false;
        for run_id in pending {
            changed |= self.start_automation_run(&run_id, now);
        }
        changed
    }

    pub fn start_automation_run(&mut self, run_id: &str, now: u64) -> bool {
        if self.automation_save_pending() {
            return false;
        }
        let Some(run) = self.automation.run(run_id).cloned() else {
            return false;
        };
        if run.status != RunStatus::Pending {
            return false;
        }

        if matches!(
            run.target,
            crate::automation::AutomationTarget::ActiveAgent { .. }
        ) {
            return self.deliver_active_agent_run(&run, now);
        }

        // Module-backed worktree creation has one ordered provider slot. A run
        // already owns that slot until its deferred callback retries it; leave
        // every other worktree occurrence Pending instead of turning ordinary
        // provider contention into a durable automation failure.
        if run.task.mode == crate::orch::TaskWorkerMode::Worktree
            && (self.worktree_provider_inflight || self.pending_worktree_provider.is_some())
        {
            return false;
        }

        if self.workspaces.is_empty() {
            let message = "no active session".to_string();
            let _ = self.automation.set_run_status(
                run_id,
                RunStatus::Failed,
                Some(message.clone()),
                now,
            );
            self.persist_automation();
            self.emit_event(
                "automation.run_failed",
                json!({"run_id": run_id, "automation_id": run.automation_id, "code": "no_session"}),
            );
            self.pending_notify
                .push(format!("Automation {} could not start", run.automation_id));
            return true;
        }

        let task_id = match self.ensure_automation_task(&run, now) {
            Ok(task_id) => task_id,
            Err((code, message)) => {
                let _ = self.automation.set_run_status(
                    run_id,
                    RunStatus::Failed,
                    Some(message.clone()),
                    now,
                );
                self.persist_automation();
                self.emit_event(
                    "automation.run_failed",
                    json!({"run_id": run_id, "automation_id": run.automation_id, "code": code}),
                );
                self.pending_notify
                    .push(format!("Automation {} could not start", run.automation_id));
                return true;
            }
        };

        // A new ORCH provenance/link checkpoint must become durable before the
        // worker is started. Acknowledgement re-enters this path with the same
        // run/task IDs, so no second task is materialized.
        if self.automation_save_pending() {
            return true;
        }

        // A scheduled launch must not steal the attached client's workspace or
        // active tab. Snapshot presentation selection and restore it afterwards.
        let active_workspace = self
            .workspaces
            .get(self.active_ws)
            .map(|workspace| workspace.id.clone());
        let active_tabs: Vec<(String, usize)> = self
            .workspaces
            .iter()
            .map(|workspace| (workspace.id.clone(), workspace.active_tab))
            .collect();
        let mut started = self.task_start_automation(
            &task_id,
            run.task.agent_id.clone(),
            run.task.mode,
            run.task.workspace_id.clone(),
            run.task.access,
        );
        for (workspace_id, active_tab) in active_tabs {
            if let Some(workspace) = self
                .workspaces
                .iter_mut()
                .find(|workspace| workspace.id == workspace_id)
            {
                workspace.active_tab = active_tab.min(workspace.tabs.len().saturating_sub(1));
            }
        }
        if let Some(workspace_id) = active_workspace {
            if let Some(index) = self
                .workspaces
                .iter()
                .position(|workspace| workspace.id == workspace_id)
            {
                self.active_ws = index;
            }
        }

        if started.as_ref().is_err_and(is_worktree_create_pending) {
            let retry_run = run_id.to_string();
            match self.schedule_pending_worktree(move |app, result| {
                let now = crate::automation::unix_now();
                match result {
                    Ok(()) => {
                        app.start_automation_run(&retry_run, now);
                        app.discard_ready_worktree();
                    }
                    Err(message) => {
                        app.fail_deferred_automation_start(&retry_run, message, now);
                    }
                }
                true
            }) {
                Ok(()) => return true,
                Err(message) => started = Err(("busy".into(), message)),
            }
        }

        match started {
            Ok(started) => {
                let _ = self
                    .automation
                    .set_run_status(run_id, RunStatus::Running, None, now);
                self.persist_automation();
                self.emit_event(
                    "automation.run_started",
                    json!({
                        "automation_id": run.automation_id,
                        "run_id": run_id,
                        "task_id": task_id,
                        "pane": started.pane.0.to_string(),
                    }),
                );
            }
            Err((code, message)) => {
                let _ = self.orch.set_status(&task_id, TaskStatus::Failed);
                let _ = self.orch.add_output(&task_id, message.clone());
                self.orch.save();
                let _ =
                    self.automation
                        .set_run_status(run_id, RunStatus::Failed, Some(message), now);
                self.persist_automation();
                self.emit_event(
                    "automation.run_failed",
                    json!({"automation_id": run.automation_id, "run_id": run_id, "task_id": task_id, "code": code}),
                );
                self.pending_notify
                    .push(format!("Automation {} failed to start", run.automation_id));
            }
        }
        true
    }

    fn fail_deferred_automation_start(&mut self, run_id: &str, message: String, now: u64) {
        let Some(run) = self.automation.run(run_id).cloned() else {
            return;
        };
        if let Some(task_id) = run.task_id.as_deref() {
            let _ = self.orch.set_status(task_id, TaskStatus::Failed);
            let _ = self.orch.add_output(task_id, message.clone());
            self.orch.save();
            let task = self
                .orch
                .task(task_id)
                .map(super::dispatch::task_json)
                .unwrap_or(serde_json::Value::Null);
            self.emit_event("task.updated", task);
        }
        let _ =
            self.automation
                .set_run_status(run_id, RunStatus::Failed, Some(message.clone()), now);
        self.persist_automation();
        self.emit_event(
            "automation.run_failed",
            json!({"automation_id": run.automation_id, "run_id": run_id,
                "task_id": run.task_id, "code": "git_error", "message": message}),
        );
        self.pending_notify
            .push(format!("Automation {} failed to start", run.automation_id));
    }

    pub(crate) fn validate_active_agent_target(
        &self,
        target: &crate::automation::AutomationTarget,
        task: &crate::automation::TaskTemplate,
    ) -> Result<(crate::ids::PaneId, crate::ui::theme::State), (String, String)> {
        let crate::automation::AutomationTarget::ActiveAgent {
            pane_id,
            terminal_id,
            ..
        } = target
        else {
            return Err((
                "invalid_target".into(),
                "automation target is not an active agent".into(),
            ));
        };
        if !task.paths.is_empty() || task.gate.is_some() {
            return Err((
                "invalid_target".into(),
                "active-agent automation does not create ORCH leases or quality gates".into(),
            ));
        }
        let pane = crate::ids::PaneId(*pane_id);
        self.panes
            .get(&pane)
            .and_then(|pane| pane.terminal_runtime())
            .filter(|runtime| runtime.terminal_id == *terminal_id)
            .ok_or_else(|| {
                (
                    "stale_target".into(),
                    "target pane closed or its terminal lifetime changed".into(),
                )
            })?;
        let status = self
            .status
            .get(&pane)
            .filter(|_| self.is_agent_pane(pane))
            .ok_or_else(|| {
                (
                    "agent_not_ready".into(),
                    "target pane is no longer a running agent".into(),
                )
            })?;
        if !status.agent.eq_ignore_ascii_case(&task.agent_id) {
            return Err((
                "stale_target".into(),
                format!("target now runs {}, not {}", status.agent, task.agent_id),
            ));
        }
        let workspace_id = self
            .workspace_of_pane(pane)
            .map(|workspace| workspace.id.as_str())
            .ok_or_else(|| {
                (
                    "stale_target".into(),
                    "target agent is no longer in a workspace".into(),
                )
            })?;
        if workspace_id != task.workspace_id {
            return Err((
                "stale_target".into(),
                "target agent moved to a different workspace".into(),
            ));
        }
        if let crate::automation::AutomationTarget::ActiveAgent {
            durable: Some(identity),
            ..
        } = target
        {
            if !self.pane_matches_durable_identity(pane, identity) {
                return Err((
                    "identity_mismatch".into(),
                    "target pane no longer owns the durable native conversation".into(),
                ));
            }
        }
        Ok((pane, status.state))
    }

    /// Keep schedules that prompt this pane's agent working after the pane moves
    /// to another workspace. Its terminal and conversation are unchanged.
    pub(crate) fn retarget_moved_agent(&mut self, pane: crate::ids::PaneId, from: &str, to: &str) {
        let terminal = self
            .panes
            .get(&pane)
            .and_then(|pane| pane.terminal_runtime())
            .map(|runtime| runtime.terminal_id);
        // Right after a restart the saved route names a terminal that is gone, so
        // the conversation identifies the agent, unless another pane has the same
        // one: its prompts could then reach the wrong pane.
        let conversation = self
            .automation
            .automations
            .iter()
            .map(|automation| &automation.target)
            .chain(self.automation.runs.iter().map(|run| &run.target))
            .filter_map(|target| match target {
                crate::automation::AutomationTarget::ActiveAgent { durable, .. } => {
                    durable.as_ref()
                }
                crate::automation::AutomationTarget::NewWorker => None,
            })
            .find(|identity| {
                identity.workspace_id == from
                    && self.pane_owns_conversation(pane, identity)
                    && !self.panes.keys().any(|other| {
                        *other != pane && self.pane_owns_conversation(*other, identity)
                    })
            })
            .cloned();
        let now = crate::automation::unix_now();
        let Some(moved) = self.automation.move_active_target(
            pane.0,
            terminal.as_deref(),
            conversation.as_ref(),
            from,
            to,
            now,
        ) else {
            return;
        };
        self.persist_automation();
        for automation in moved {
            self.emit_event(
                "automation.updated",
                crate::automation::definition_event(&automation),
            );
        }
    }

    /// Resolve the pane a detail overlay should open without guessing. Active
    /// targets must still match their exact terminal/session identity; worker
    /// targets come only from the latest live run's bound ORCH task.
    pub(crate) fn automation_live_pane(&self, automation_id: &str) -> Option<crate::ids::PaneId> {
        let automation = self.automation.automation(automation_id)?;
        match &automation.target {
            crate::automation::AutomationTarget::ActiveAgent { .. } => self
                .validate_active_agent_target(&automation.target, &automation.task)
                .ok()
                .map(|(pane, _)| pane),
            crate::automation::AutomationTarget::NewWorker => self
                .automation
                .runs
                .iter()
                .rev()
                .find(|run| run.automation_id == automation_id && run.status.is_live())
                .and_then(|run| run.task_id.as_deref())
                .and_then(|task_id| self.orch.task(task_id))
                .and_then(|task| task.assignee)
                .map(crate::ids::PaneId)
                .filter(|pane| self.panes.contains_key(pane)),
        }
    }

    /// Upgrade a live, process-bound target to a durable native conversation
    /// only when the pane already carries exact trusted session evidence.
    pub(crate) fn prepare_active_agent_target(
        &self,
        target: &mut crate::automation::AutomationTarget,
        task: &mut crate::automation::TaskTemplate,
    ) -> Result<(), (String, String)> {
        let (pane, _) = self.validate_active_agent_target(target, task)?;
        let status = self.status.get(&pane).ok_or_else(|| {
            (
                "agent_not_ready".into(),
                "target pane has no agent status".into(),
            )
        })?;
        let Some(session) = status.agent_session.as_ref() else {
            return Ok(());
        };
        if !session.agent.eq_ignore_ascii_case(&task.agent_id) {
            return Err((
                "identity_mismatch".into(),
                "target pane agent and native session owner disagree".into(),
            ));
        }
        let descriptor = crate::agent::registry::find(&session.agent).ok_or_else(|| {
            (
                "unsupported_agent".into(),
                format!("{} is not a built-in agent", session.agent),
            )
        })?;
        if descriptor.sessions.is_none() || session.session_id.trim().is_empty() {
            return Ok(());
        }
        task.agent_id = descriptor.id.to_string();
        let workspace = self.workspace_of_pane(pane).ok_or_else(|| {
            (
                "stale_target".into(),
                "target agent is no longer in a workspace".into(),
            )
        })?;
        let cwd = self
            .panes
            .get(&pane)
            .map(|pane| std::fs::canonicalize(&pane.cwd).unwrap_or_else(|_| pane.cwd.clone()))
            .ok_or_else(|| ("stale_target".into(), "target pane closed".into()))?;
        let crate::automation::AutomationTarget::ActiveAgent { durable, .. } = target else {
            unreachable!("validated active-agent target changed kind")
        };
        *durable = Some(crate::automation::DurableAgentIdentity {
            agent_id: descriptor.id.to_string(),
            native_session_id: session.session_id.clone(),
            workspace_id: workspace.id.clone(),
            cwd,
        });
        Ok(())
    }

    fn pane_matches_durable_identity(
        &self,
        pane: crate::ids::PaneId,
        identity: &crate::automation::DurableAgentIdentity,
    ) -> bool {
        self.pane_owns_conversation(pane, identity)
            && self
                .workspace_of_pane(pane)
                .is_some_and(|workspace| workspace.id == identity.workspace_id)
    }

    /// The exact native session and folder of `identity`, in any workspace.
    fn pane_owns_conversation(
        &self,
        pane: crate::ids::PaneId,
        identity: &crate::automation::DurableAgentIdentity,
    ) -> bool {
        let Some(status) = self.status.get(&pane) else {
            return false;
        };
        let Some(session) = status.agent_session.as_ref() else {
            return false;
        };
        if !session.agent.eq_ignore_ascii_case(&identity.agent_id)
            || session.session_id != identity.native_session_id
        {
            return false;
        }
        self.panes
            .get(&pane)
            .is_some_and(|current| crate::platform::same_path(&current.cwd, &identity.cwd))
    }

    fn durable_target_has_ready_evidence(
        &self,
        pane: crate::ids::PaneId,
        identity: &crate::automation::DurableAgentIdentity,
    ) -> bool {
        if !self.pane_matches_durable_identity(pane, identity) {
            return false;
        }
        let reported = self.status.get(&pane).is_some_and(|status| {
            status
                .agent_report
                .as_ref()
                .is_some_and(|report| report.agent.eq_ignore_ascii_case(&identity.agent_id))
        });
        reported
            || self.proc_commands.get(&pane).is_some_and(|commands| {
                !commands.is_empty()
                    && self
                        .manifests
                        .process_has_agent(commands, &identity.agent_id)
            })
    }

    /// Initialize the ephemeral readiness state for a durable target after its
    /// definition has been persisted. Native session identity proves which
    /// conversation owns the pane, but a fresh report or process snapshot must
    /// still prove that the agent is currently ready to receive input.
    pub(crate) fn initialize_durable_active_target_state(
        &mut self,
        automation: &crate::automation::Automation,
    ) {
        let crate::automation::AutomationTarget::ActiveAgent {
            pane_id,
            durable: Some(identity),
            ..
        } = &automation.target
        else {
            return;
        };
        let pane = crate::ids::PaneId(*pane_id);
        let ready = self.durable_target_has_ready_evidence(pane, identity);
        if ready {
            self.automation
                .ready_active_targets
                .insert(automation.id.clone());
        } else {
            self.automation.ready_active_targets.remove(&automation.id);
        }
        self.automation.active_target_states.insert(
            automation.id.clone(),
            if ready {
                crate::automation::ActiveTargetState::Bound
            } else {
                crate::automation::ActiveTargetState::Restoring
            },
        );
        if !ready {
            // A cached non-agent command snapshot cannot satisfy readiness and
            // must not suppress the demand for fresh process evidence.
            self.proc_commands.remove(&pane);
            self.request_proc_scan_if_stale(pane);
        }
    }

    pub(crate) fn durable_active_target_state(
        &self,
        automation: &crate::automation::Automation,
    ) -> Option<&'static str> {
        let crate::automation::AutomationTarget::ActiveAgent {
            pane_id,
            terminal_id,
            durable: Some(identity),
            ..
        } = &automation.target
        else {
            return None;
        };
        if let Some(state) = self
            .automation
            .active_target_states
            .get(&automation.id)
            .copied()
        {
            return Some(state.as_str());
        }
        let pane = crate::ids::PaneId(*pane_id);
        let route_matches = self
            .panes
            .get(&pane)
            .and_then(|pane| pane.terminal_runtime())
            .is_some_and(|runtime| runtime.terminal_id == *terminal_id)
            && self.pane_matches_durable_identity(pane, identity);
        if !route_matches {
            Some("needs_rebind")
        } else if self
            .automation
            .ready_active_targets
            .contains(&automation.id)
        {
            Some("bound")
        } else {
            Some("restoring")
        }
    }

    pub(crate) fn durable_target_requires_readiness_scan(&self, pane: crate::ids::PaneId) -> bool {
        self.automation.automations.iter().any(|automation| {
            matches!(
                automation.target,
                crate::automation::AutomationTarget::ActiveAgent { pane_id, durable: Some(_), .. }
                    if pane_id == pane.0
            ) && self.automation.active_target_states.get(&automation.id)
                == Some(&crate::automation::ActiveTargetState::Restoring)
        })
    }

    pub(crate) fn confirm_durable_active_target(&mut self, pane: crate::ids::PaneId) -> bool {
        self.reconcile_durable_active_targets(Some(pane));
        let ids = self
            .automation
            .automations
            .iter()
            .filter_map(|automation| match &automation.target {
                crate::automation::AutomationTarget::ActiveAgent {
                    pane_id,
                    durable: Some(identity),
                    ..
                } if *pane_id == pane.0 && self.pane_matches_durable_identity(pane, identity) => {
                    Some(automation.id.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut changed = false;
        for id in ids {
            changed |= self.automation.ready_active_targets.insert(id.clone());
            let state_changed = self
                .automation
                .active_target_states
                .insert(id.clone(), crate::automation::ActiveTargetState::Bound)
                != Some(crate::automation::ActiveTargetState::Bound);
            changed |= state_changed;
            if state_changed {
                if let Some(automation) = self.automation.automation(&id).cloned() {
                    self.emit_event(
                        "automation.rebound",
                        crate::automation::definition_target_event(
                            &automation,
                            crate::automation::ActiveTargetState::Bound,
                        ),
                    );
                }
            }
        }
        if changed {
            self.wake_active_agent_automations(pane);
        }
        changed
    }

    /// Rebuild ephemeral active-agent routes from exact native conversation
    /// identity. This is called only by restore, PTY, process, and integration
    /// events; it adds no polling path or background worker.
    pub(crate) fn reconcile_durable_active_targets(
        &mut self,
        preferred: Option<crate::ids::PaneId>,
    ) -> bool {
        let definitions = self
            .automation
            .automations
            .iter()
            .filter_map(|automation| match &automation.target {
                crate::automation::AutomationTarget::ActiveAgent {
                    durable: Some(identity),
                    ..
                } => Some((automation.id.clone(), identity.clone())),
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut changed = false;
        let mut wake = Vec::new();
        let mut events = Vec::new();
        for (id, identity) in definitions {
            if let Some(preferred) = preferred {
                if !self.pane_matches_durable_identity(preferred, &identity) {
                    let routes_through_preferred =
                        self.automation.automation(&id).is_some_and(|automation| {
                            matches!(
                                automation.target,
                                crate::automation::AutomationTarget::ActiveAgent { pane_id, .. }
                                    if pane_id == preferred.0
                            )
                        });
                    if routes_through_preferred {
                        changed |= self.automation.ready_active_targets.remove(&id);
                        let state_changed =
                            self.automation.active_target_states.insert(
                                id.clone(),
                                crate::automation::ActiveTargetState::NeedsRebind,
                            ) != Some(crate::automation::ActiveTargetState::NeedsRebind);
                        changed |= state_changed;
                        if state_changed {
                            events.push((
                                id.clone(),
                                crate::automation::ActiveTargetState::NeedsRebind,
                            ));
                        }
                    }
                    continue;
                }
            }
            let candidates = self
                .panes
                .keys()
                .copied()
                .filter(|pane| preferred.is_none_or(|preferred| preferred == *pane))
                .filter(|pane| self.pane_matches_durable_identity(*pane, &identity))
                .filter_map(|pane| {
                    self.panes
                        .get(&pane)
                        .and_then(|pane_ref| pane_ref.terminal_runtime())
                        .map(|runtime| (pane, runtime.terminal_id.clone()))
                })
                .collect::<Vec<_>>();
            if candidates.len() != 1 {
                changed |= self.automation.ready_active_targets.remove(&id);
                let state_changed = self.automation.active_target_states.insert(
                    id.clone(),
                    crate::automation::ActiveTargetState::NeedsRebind,
                ) != Some(crate::automation::ActiveTargetState::NeedsRebind);
                changed |= state_changed;
                if state_changed {
                    events.push((id, crate::automation::ActiveTargetState::NeedsRebind));
                }
                continue;
            }
            let (pane, terminal_id) = candidates[0].clone();
            let route_changed = self.automation.automation(&id).is_some_and(|automation| {
                match &automation.target {
                    crate::automation::AutomationTarget::ActiveAgent {
                        pane_id,
                        terminal_id: current,
                        ..
                    } => *pane_id != pane.0 || *current != terminal_id,
                    _ => false,
                }
            });
            if route_changed {
                let _ = self.automation.set_active_route(
                    &id,
                    pane.0,
                    terminal_id,
                    crate::automation::unix_now(),
                );
                changed = true;
            }
            let ready = self.durable_target_has_ready_evidence(pane, &identity);
            let readiness_changed = if ready {
                self.automation.ready_active_targets.insert(id.clone())
            } else {
                self.automation.ready_active_targets.remove(&id)
            };
            let target_state = if ready {
                crate::automation::ActiveTargetState::Bound
            } else {
                crate::automation::ActiveTargetState::Restoring
            };
            let state_changed = self
                .automation
                .active_target_states
                .insert(id.clone(), target_state)
                != Some(target_state);
            changed |= state_changed;
            changed |= readiness_changed;
            if route_changed || state_changed {
                events.push((id.clone(), target_state));
            }
            if ready {
                wake.push(pane);
            }
        }
        if changed {
            self.persist_automation();
        }
        for (id, state) in events {
            if let Some(automation) = self.automation.automation(&id).cloned() {
                self.emit_event(
                    "automation.rebound",
                    crate::automation::definition_target_event(&automation, state),
                );
            }
        }
        for pane in wake {
            self.wake_active_agent_automations(pane);
        }
        changed
    }

    pub(crate) fn rebind_active_agent_automation(
        &mut self,
        automation_id: &str,
        pane: crate::ids::PaneId,
        expected_terminal_id: Option<&str>,
    ) -> Result<crate::automation::Automation, (String, String)> {
        let existing = self
            .automation
            .automation(automation_id)
            .cloned()
            .ok_or_else(|| {
                (
                    "not_found".into(),
                    format!("no such automation: {automation_id}"),
                )
            })?;
        let crate::automation::AutomationTarget::ActiveAgent {
            if_busy,
            durable: previous_identity,
            ..
        } = &existing.target
        else {
            return Err((
                "invalid_target".into(),
                "only active-agent automations can be rebound".into(),
            ));
        };
        let terminal_id = self
            .panes
            .get(&pane)
            .and_then(|pane| pane.terminal_runtime())
            .map(|runtime| runtime.terminal_id.clone())
            .ok_or_else(|| {
                (
                    "stale_target".into(),
                    "target pane has no live terminal".into(),
                )
            })?;
        if expected_terminal_id.is_some_and(|expected| expected != terminal_id) {
            return Err((
                "stale_target".into(),
                "target terminal lifetime changed".into(),
            ));
        }
        let mut task = existing.task.clone();
        let mut target = crate::automation::AutomationTarget::ActiveAgent {
            pane_id: pane.0,
            terminal_id,
            if_busy: *if_busy,
            durable: None,
        };
        self.prepare_active_agent_target(&mut target, &mut task)?;
        let crate::automation::AutomationTarget::ActiveAgent {
            durable: Some(next_identity),
            ..
        } = &target
        else {
            return Err((
                "identity_unavailable".into(),
                "target pane has no trusted native agent session identity".into(),
            ));
        };
        let next_identity = next_identity.clone();
        if previous_identity.as_ref().is_some_and(|previous| {
            !previous
                .agent_id
                .eq_ignore_ascii_case(&next_identity.agent_id)
                || previous.native_session_id != next_identity.native_session_id
                || previous.workspace_id != next_identity.workspace_id
                || !crate::platform::same_path(&previous.cwd, &next_identity.cwd)
        }) {
            return Err((
                "identity_mismatch".into(),
                "selected pane belongs to a different native agent conversation".into(),
            ));
        }
        let item = self
            .automation
            .replace_active_target(automation_id, target, crate::automation::unix_now())
            .map_err(automation_err)?;
        let ready = self.durable_target_has_ready_evidence(pane, &next_identity);
        if ready {
            self.automation
                .ready_active_targets
                .insert(automation_id.to_string());
        } else {
            self.automation.ready_active_targets.remove(automation_id);
        }
        self.automation.active_target_states.insert(
            automation_id.to_string(),
            if ready {
                crate::automation::ActiveTargetState::Bound
            } else {
                crate::automation::ActiveTargetState::Restoring
            },
        );
        self.persist_automation();
        if ready {
            self.wake_active_agent_automations(pane);
        } else {
            self.proc_commands.remove(&pane);
            self.request_proc_scan_if_stale(pane);
        }
        Ok(item)
    }

    fn deliver_active_agent_run(&mut self, run: &AutomationRun, now: u64) -> bool {
        use crate::automation::{ActiveAgentBusyPolicy, AutomationTarget};
        use crate::ui::theme::State;

        let AutomationTarget::ActiveAgent {
            pane_id,
            terminal_id: _,
            if_busy,
            ..
        } = &run.target
        else {
            return false;
        };
        let pane_id = crate::ids::PaneId(*pane_id);
        let state = match self.validate_active_agent_target(&run.target, &run.task) {
            Ok((_, state)) => state,
            Err((_, message)) if run.target.is_durable_active_agent() => {
                return self.wait_for_durable_active_target(run, message, now);
            }
            Err((_, message)) => {
                self.finish_active_agent_run(run, RunStatus::Failed, Some(message), now, true);
                return true;
            }
        };
        if run.target.is_durable_active_agent()
            && !self
                .automation
                .ready_active_targets
                .contains(&run.automation_id)
        {
            return self.wait_for_durable_active_target(
                run,
                "waiting for restored agent readiness evidence".into(),
                now,
            );
        }

        if !matches!(state, State::Idle | State::Done) {
            if *if_busy == ActiveAgentBusyPolicy::Skip {
                self.finish_active_agent_run(
                    run,
                    RunStatus::Skipped,
                    Some(format!(
                        "target agent is {}",
                        super::dispatch::state_str(state)
                    )),
                    now,
                    false,
                );
                return true;
            }
            let waiting = format!(
                "waiting for target agent to become idle (currently {})",
                super::dispatch::state_str(state)
            );
            let already_waiting = self
                .automation
                .run(&run.id)
                .and_then(|current| current.error.as_deref())
                == Some(waiting.as_str());
            if !already_waiting {
                let _ =
                    self.automation
                        .set_run_status(&run.id, RunStatus::Pending, Some(waiting), now);
                self.persist_automation();
                self.emit_event(
                    "automation.run_updated",
                    serde_json::json!({
                        "automation_id":run.automation_id,
                        "run_id":run.id,
                        "pane":pane_id.0.to_string(),
                        "status":"pending",
                    }),
                );
                return true;
            }
            return false;
        }

        // Persist a dispatch-intent state before touching the PTY. If the
        // server stops after this point, startup recovery fails the occurrence
        // instead of replaying a prompt whose delivery cannot be proven.
        let _ = self
            .automation
            .set_run_status(&run.id, RunStatus::Starting, None, now);
        self.persist_automation();
        let run = run.clone();
        let was_enabled = self
            .automation
            .automation(&run.automation_id)
            .is_some_and(|a| a.enabled);
        self.after_automation_save(move |app, result| {
            app.deliver_checkpointed_active_run(&run, was_enabled, result);
        });
        true
    }

    fn deliver_checkpointed_active_run(
        &mut self,
        run: &AutomationRun,
        was_enabled: bool,
        saved: Result<(), String>,
    ) {
        // The app kept processing input and lifecycle events during storage I/O.
        // Never revive a cancelled run or deliver to a replaced/rebound target.
        // A target pane that only moved to another workspace is still the same.
        let Some(current) = self
            .automation
            .run(&run.id)
            .filter(|current| {
                current.status == RunStatus::Starting && current.target.same_agent(&run.target)
            })
            .cloned()
        else {
            return;
        };
        let run = &current;
        let now = crate::automation::unix_now();
        if was_enabled
            && !self
                .automation
                .automation(&run.automation_id)
                .is_some_and(|a| a.enabled)
        {
            self.finish_active_agent_run(
                run,
                RunStatus::Cancelled,
                Some("automation was disabled while saving dispatch intent".into()),
                now,
                false,
            );
            return;
        }
        if let Err(message) = saved {
            self.finish_active_agent_run(run, RunStatus::Failed, Some(message), now, false);
            return;
        }
        let (pane_id, state) = match self.validate_active_agent_target(&run.target, &run.task) {
            Ok(valid) => valid,
            Err((_, message)) => {
                self.finish_active_agent_run(run, RunStatus::Failed, Some(message), now, true);
                return;
            }
        };
        if !matches!(state, State::Idle | State::Done)
            || (run.target.is_durable_active_agent()
                && !self
                    .automation
                    .ready_active_targets
                    .contains(&run.automation_id))
        {
            let _ = self.automation.set_run_status(
                &run.id,
                RunStatus::Pending,
                Some("target readiness changed while saving dispatch intent".into()),
                now,
            );
            self.persist_automation();
            return;
        }
        self.emit_event(
            "automation.run_updated",
            serde_json::json!({
                "automation_id":run.automation_id,
                "run_id":run.id,
                "pane":pane_id.0.to_string(),
                "status":"starting",
            }),
        );

        let delivery = self
            .panes
            .get(&pane_id)
            .ok_or_else(|| "target pane closed before prompt delivery".to_string())
            .and_then(|pane| pane.try_submit_text(&run.task.prompt));
        match delivery {
            Ok(()) => self.finish_active_agent_run(run, RunStatus::Delivered, None, now, false),
            Err(message) => {
                self.finish_active_agent_run(run, RunStatus::Failed, Some(message), now, true)
            }
        }
    }

    fn wait_for_durable_active_target(
        &mut self,
        run: &AutomationRun,
        message: String,
        now: u64,
    ) -> bool {
        let waiting = format!("durable target unavailable: {message}");
        if self
            .automation
            .run(&run.id)
            .and_then(|current| current.error.as_deref())
            == Some(waiting.as_str())
        {
            return false;
        }
        let _ = self
            .automation
            .set_run_status(&run.id, RunStatus::Pending, Some(waiting), now);
        self.persist_automation();
        self.emit_event(
            "automation.run_updated",
            serde_json::json!({
                "automation_id":run.automation_id,
                "run_id":run.id,
                "status":"pending",
                "target_state":"needs_rebind",
            }),
        );
        true
    }

    fn finish_active_agent_run(
        &mut self,
        run: &AutomationRun,
        status: RunStatus,
        detail: Option<String>,
        now: u64,
        disable: bool,
    ) {
        let _ = self.automation.set_run_status(&run.id, status, detail, now);
        if disable {
            let _ = self.automation.set_enabled(&run.automation_id, false, now);
        }
        self.persist_automation();
        self.emit_event(
            if status == RunStatus::Failed {
                "automation.run_failed"
            } else {
                "automation.run_finished"
            },
            serde_json::json!({
                "automation_id":run.automation_id,
                "run_id":run.id,
                "status":match status {
                    RunStatus::Delivered => "delivered",
                    RunStatus::Skipped => "skipped",
                    RunStatus::Failed => "failed",
                    _ => "finished",
                },
            }),
        );
        self.pending_notify.push(format!(
            "Automation {}: {}",
            run.automation_id,
            match status {
                RunStatus::Delivered => "prompt delivered",
                RunStatus::Skipped => "skipped",
                RunStatus::Failed => "target unavailable",
                _ => "finished",
            }
        ));
    }

    /// Retry only occurrences waiting on this pane. Agent-state changes are the
    /// wakeup; no scheduler poll or per-definition timer is added.
    pub(crate) fn wake_active_agent_automations(&mut self, pane: crate::ids::PaneId) -> bool {
        let ids = self
            .automation
            .runs
            .iter()
            .filter(|run| {
                run.status == RunStatus::Pending
                    && matches!(
                        run.target,
                        crate::automation::AutomationTarget::ActiveAgent { pane_id, .. }
                            if pane_id == pane.0
                    )
            })
            .map(|run| run.id.clone())
            .collect::<Vec<_>>();
        let now = crate::automation::unix_now();
        let mut changed = false;
        for id in ids {
            changed |= self.start_automation_run(&id, now);
        }
        changed
    }

    /// Disable process-bound definitions and fail their waiting occurrences
    /// when the exact target disappears or a new server lifetime begins.
    pub(crate) fn expire_active_agent_targets(
        &mut self,
        pane: Option<crate::ids::PaneId>,
        message: &str,
        now: u64,
    ) -> bool {
        let ids = self
            .automation
            .automations
            .iter()
            .filter(|automation| {
                matches!(
                    automation.target,
                    crate::automation::AutomationTarget::ActiveAgent {
                        pane_id,
                        durable: None,
                        ..
                    } if pane.is_none_or(|pane| pane.0 == pane_id)
                )
            })
            .map(|automation| automation.id.clone())
            .collect::<Vec<_>>();
        if ids.is_empty() {
            return false;
        }
        for id in &ids {
            let runs = self
                .automation
                .runs
                .iter()
                .filter(|run| run.automation_id == *id && run.status.is_live())
                .map(|run| run.id.clone())
                .collect::<Vec<_>>();
            for run_id in runs {
                let _ = self.automation.set_run_status(
                    &run_id,
                    RunStatus::Failed,
                    Some(message.to_string()),
                    now,
                );
                self.emit_event(
                    "automation.run_failed",
                    serde_json::json!({"automation_id":id,"run_id":run_id,"code":"stale_target"}),
                );
            }
            if self
                .automation
                .automation(id)
                .is_some_and(|automation| automation.enabled)
            {
                if let Ok(item) = self.automation.set_enabled(id, false, now) {
                    self.emit_event(
                        "automation.disabled",
                        crate::automation::definition_event(&item),
                    );
                }
            }
        }
        self.persist_automation();
        true
    }

    fn ensure_automation_task(
        &mut self,
        run: &AutomationRun,
        now: u64,
    ) -> Result<String, (String, String)> {
        if let Some(task) = self.orch.task_for_automation_run(&run.id) {
            let task_id = task.id.clone();
            if run.task_id.as_deref() != Some(task_id.as_str()) {
                self.automation
                    .bind_task(&run.id, task_id.clone(), now)
                    .map_err(automation_err)?;
                self.automation
                    .set_run_status(&run.id, RunStatus::Pending, None, now)
                    .map_err(automation_err)?;
                self.persist_automation();
            }
            return Ok(task_id);
        }

        let workspace = self
            .workspaces
            .iter()
            .position(|workspace| workspace.id == run.task.workspace_id)
            .ok_or_else(|| {
                (
                    "workspace_not_found".to_string(),
                    format!("workspace id {} not found", run.task.workspace_id),
                )
            })?;
        let project = self.task_project_at(workspace).ok_or_else(|| {
            (
                "workspace_not_found".to_string(),
                "automation workspace is unavailable".to_string(),
            )
        })?;
        let before = self.orch.clone();
        let task = self
            .orch
            .add_task_with_prompt_in_project(
                run.task.title.clone(),
                None,
                run.task.paths.clone(),
                Vec::new(),
                run.task.gate.clone(),
                Some(project),
            )
            .map_err(|reject| (reject.code.to_string(), reject.message))?;
        let task = self
            .orch
            .attach_automation(
                &task.id,
                run.task.prompt.clone(),
                AutomationProvenance {
                    automation_id: run.automation_id.clone(),
                    run_id: run.id.clone(),
                    scheduled_at: run.scheduled_at,
                },
            )
            .map_err(|reject| (reject.code.to_string(), reject.message))?;
        if let Err(error) = self.orch.try_save() {
            self.orch = before;
            return Err(persistence_err(error));
        }
        // If this second save is interrupted, the ORCH provenance above lets
        // startup reconciliation recover the link without duplicating the task.
        self.automation
            .bind_task(&run.id, task.id.clone(), now)
            .map_err(automation_err)?;
        // Linking is not launching. Keep this occurrence eligible for the
        // checkpoint acknowledgement's pending-run pump (and cancellation or
        // failed-checkpoint terminalization) until the worker actually starts.
        self.automation
            .set_run_status(&run.id, RunStatus::Pending, None, now)
            .map_err(automation_err)?;
        self.persist_automation();
        self.emit_event(
            "automation.run_materialized",
            json!({"automation_id": run.automation_id, "run_id": run.id, "task_id": task.id}),
        );
        Ok(task.id)
    }

    /// Mirror an automation-owned ORCH task into bounded run history.
    pub fn sync_automation_task(&mut self, task_id: &str) -> bool {
        let Some(task) = self.orch.task(task_id) else {
            return false;
        };
        if task.automation.is_none() {
            return false;
        }
        let (status, error) = match task.status {
            TaskStatus::Queued => (
                RunStatus::Cancelled,
                Some("automation task was released before completion".into()),
            ),
            TaskStatus::Claimed => (RunStatus::Starting, None),
            TaskStatus::Running | TaskStatus::Merging => (RunStatus::Running, None),
            TaskStatus::Review | TaskStatus::Blocked => {
                (RunStatus::Review, task.outputs.last().cloned())
            }
            TaskStatus::Done | TaskStatus::Merged => (RunStatus::Succeeded, None),
            TaskStatus::Failed => (RunStatus::Failed, task.outputs.last().cloned()),
        };
        let now = crate::automation::unix_now();
        let Some(run) = self.automation.run_for_task_mut(task_id) else {
            return false;
        };
        if run.status == status && run.error == error {
            return false;
        }
        let run_id = run.id.clone();
        let automation_id = run.automation_id.clone();
        let terminal = !status.is_live();
        let _ = self.automation.set_run_status(&run_id, status, error, now);
        self.persist_automation();
        self.emit_event(
            if terminal {
                "automation.run_finished"
            } else {
                "automation.run_updated"
            },
            json!({"automation_id": automation_id, "run_id": run_id, "task_id": task_id, "status": status}),
        );
        if terminal {
            self.pending_notify.push(format!(
                "Automation {automation_id}: {}",
                match status {
                    RunStatus::Succeeded => "done",
                    RunStatus::Failed => "failed",
                    RunStatus::Skipped => "skipped",
                    RunStatus::Cancelled => "cancelled",
                    _ => "finished",
                }
            ));
            self.start_pending_automation_runs(now);
        }
        true
    }

    pub(super) fn forget_automation_worker(&mut self, pane: crate::ids::PaneId) {
        self.automation_worker_ended.remove(&pane);
        self.automation_worker_panes.remove(&pane);
        self.automation_reused_panes.remove(&pane);
        self.automation_run_sessions.remove(&pane);
    }

    /// Hand a finished worker pane to the agent started in it next. That agent
    /// is resumable once it reports a session of its own: the run's session is
    /// dropped here, and discovery cannot tell the two conversations apart.
    /// Returns whether the pane was a worker.
    pub(super) fn reuse_automation_worker(&mut self, pane: crate::ids::PaneId) -> bool {
        let current = self.reported_session(pane);
        // Without an observed end the only session known here is the run's.
        let run = match self.automation_worker_ended.remove(&pane) {
            Some(run) => run,
            None => current.clone(),
        };
        self.automation_run_sessions.remove(&pane);
        if !self.automation_worker_panes.remove(&pane) {
            return false;
        }
        if run.is_some() && run == current {
            if let Some(status) = self.status.get_mut(&pane) {
                status.agent_session = None;
                status.agent_absent_scans = 0;
            }
        }
        self.automation_reused_panes.insert(pane, run);
        true
    }

    /// Whether a scheduled run still owns this pane.
    pub(super) fn automation_run_active(&self, pane: crate::ids::PaneId) -> bool {
        self.orch.tasks.iter().any(|task| {
            task.assignee == Some(pane.0)
                && task.automation.is_some()
                && matches!(
                    task.status,
                    TaskStatus::Claimed | TaskStatus::Running | TaskStatus::Blocked
                )
        })
    }

    /// Remember which session each worker pane had as a process scan starts. By
    /// the time a slow scan reports only a shell, the next agent may already
    /// have reported its own.
    pub(super) fn note_automation_scan_start(&mut self) {
        self.automation_scan_sessions = self
            .automation_worker_panes
            .iter()
            .map(|pane| (*pane, self.reported_session(*pane)))
            .collect();
    }

    /// Remember the session a scheduled run reports. A run can report it and end
    /// while one process scan is under way, which that scan's start cannot show.
    pub(super) fn note_automation_run_session(&mut self, pane: crate::ids::PaneId) {
        if !self.automation_worker_panes.contains(&pane) || !self.automation_run_active(pane) {
            return;
        }
        if let Some(session) = self.reported_session(pane) {
            self.automation_run_sessions.insert(pane, session);
        }
    }

    fn reported_session(&self, pane: crate::ids::PaneId) -> Option<crate::app::AgentSession> {
        self.status
            .get(&pane)
            .and_then(|status| status.agent_session.clone())
    }

    /// End the worker mark once the user starts an agent in a pane whose
    /// scheduled run is over. The mark stays while the pane is only a shell:
    /// its screen still shows the run, which must not be resumed. Returns
    /// whether the mark was removed.
    pub(super) fn note_automation_worker_processes(
        &mut self,
        pane: crate::ids::PaneId,
        commands: &[String],
    ) -> bool {
        if !self.automation_worker_panes.contains(&pane) {
            return false;
        }
        if self.automation_run_active(pane) {
            self.automation_worker_ended.remove(&pane);
            return false;
        }
        if self.manifests.agent_in_processes(commands).is_none() {
            // The first scan still sees the run's session; later ones retire it.
            if !self.automation_worker_ended.contains_key(&pane) {
                let current = self.reported_session(pane);
                let run = self.automation_run_sessions.get(&pane).cloned();
                let run = if run.is_some() && run == current {
                    run
                } else {
                    match self.automation_scan_sessions.get(&pane) {
                        Some(at_start) => at_start.clone(),
                        None => current,
                    }
                    .or(run)
                };
                self.automation_worker_ended.insert(pane, run);
            }
            return false;
        }
        self.automation_worker_ended.contains_key(&pane) && self.reuse_automation_worker(pane)
    }

    /// Mirror native agent attention transitions into the automation-owned
    /// ORCH task. This consumes the existing detector event; it adds no timer,
    /// watcher, or process scan. A worker that resumes after attention is
    /// restored to Running, while Luvus never guesses or sends an approval key.
    pub fn sync_automation_pane_state(
        &mut self,
        pane: crate::ids::PaneId,
        state: crate::ui::theme::State,
        blocked_hint: Option<String>,
    ) -> bool {
        let Some(task) = self
            .orch
            .tasks
            .iter()
            .find(|task| task.assignee == Some(pane.0) && task.automation.is_some())
            .cloned()
        else {
            return false;
        };
        let next = match (task.status, state) {
            (TaskStatus::Running, crate::ui::theme::State::Blocked) => TaskStatus::Blocked,
            (TaskStatus::Blocked, crate::ui::theme::State::Working) => TaskStatus::Running,
            _ => return false,
        };
        if next == TaskStatus::Blocked {
            let message = blocked_hint
                .filter(|hint| !hint.trim().is_empty())
                .map(|hint| format!("agent requires attention: {hint}"))
                .unwrap_or_else(|| "agent requires attention".to_string());
            if task.outputs.last() != Some(&message) {
                let _ = self.orch.add_output(&task.id, message);
            }
        }
        let _ = self.orch.set_status(&task.id, next);
        self.orch.save();
        let task_json = self
            .orch
            .task(&task.id)
            .map(super::dispatch::task_json)
            .unwrap_or(serde_json::Value::Null);
        self.emit_event("task.updated", task_json);
        self.sync_automation_task(&task.id);
        true
    }
}

fn automation_err(reject: crate::automation::Reject) -> (String, String) {
    (reject.code.to_string(), reject.message)
}

fn persistence_err(error: std::io::Error) -> (String, String) {
    (
        "persistence_failed".into(),
        format!("could not persist automation state: {error}"),
    )
}

#[cfg(test)]
mod tests;
