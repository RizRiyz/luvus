use super::*;

pub(super) const PTY_EXIT_GRACE: Duration = Duration::from_secs(2);

pub(super) struct PendingPtyExit {
    io_closed: bool,
    status: Option<PtyExitStatus>,
    pub(super) deadline: Instant,
}

impl App {
    /// Wait briefly for both OS child status and drained PTY output, regardless
    /// of which notification arrives first. The existing runtime deadline wakes
    /// a quiet server if either source fails to report.
    pub(super) fn note_pty_exit(
        &mut self,
        id: PaneId,
        io_closed: bool,
        status: Option<PtyExitStatus>,
    ) -> bool {
        if !self.panes.contains_key(&id) {
            return false;
        }
        let pending = self
            .pending_pty_exits
            .entry(id)
            .or_insert_with(|| PendingPtyExit {
                io_closed: false,
                status: None,
                deadline: Instant::now() + PTY_EXIT_GRACE,
            });
        pending.io_closed |= io_closed;
        if let Some(status) = status {
            pending.status = Some(status);
        }
        if pending.io_closed && pending.status.is_some() {
            self.finish_pty_exit(id);
            return true;
        }
        false
    }

    pub(super) fn finish_pty_exit(&mut self, id: PaneId) {
        let status = self
            .pending_pty_exits
            .get(&id)
            .and_then(|pending| pending.status.as_ref())
            .cloned()
            .unwrap_or_default();
        let class = if status.signal.is_some() {
            crate::logging::ExitClass::Signaled
        } else if status.exit_code.is_some() {
            crate::logging::ExitClass::Exited
        } else {
            crate::logging::ExitClass::Unknown
        };
        crate::logging::event(
            crate::logging::EventKind::PtyExit,
            &[
                crate::logging::Field::PaneId(u64::from(id.0)),
                crate::logging::Field::ExitClass(class),
            ],
        );
        self.emit_backend_terminal_event(
            id,
            "terminal.exited",
            json!({"exit_code":status.exit_code,"signal":status.signal}),
        );
        if let Some(pane) = self.panes.get(&id) {
            pane.program_status_process_exited();
        }
        // Natural exit is irreversible. Keep the exit cause even if the writer is busy.
        self.finalizing_pty_exit = Some(id);
        self.commit_close_pane(id);
        self.finalizing_pty_exit = None;
    }

    pub(super) fn tick_pty_exits(&mut self, now: Instant) -> bool {
        let due = self
            .pending_pty_exits
            .iter()
            .filter_map(|(&id, pending)| (now >= pending.deadline).then_some(id))
            .collect::<Vec<_>>();
        for id in &due {
            self.finish_pty_exit(*id);
        }
        !due.is_empty()
    }

    /// Tear down the per-leaf runtime state shared by every close path.
    pub(super) fn drop_leaf_runtime(&mut self, id: PaneId) {
        let detail = if self.finalizing_pty_exit == Some(id) {
            let status = self
                .pending_pty_exits
                .get(&id)
                .and_then(|pending| pending.status.as_ref())
                .cloned()
                .unwrap_or_default();
            json!({"reason":"exited","exit_code":status.exit_code,"signal":status.signal})
        } else if let Some(status) = self
            .pending_pty_exits
            .get(&id)
            .and_then(|pending| pending.status.as_ref())
        {
            json!({"reason":"closed","exit_code":status.exit_code,"signal":status.signal})
        } else {
            json!({"reason":"closed"})
        };
        self.emit_backend_terminal_event(id, "terminal.closed", detail);
        self.pending_pty_exits.remove(&id);
        self.runtime_cwd_dirty_panes.remove(&id);
        self.backend_terminal_index.retain(|_, pane| *pane != id);
        self.backend_labels.remove(&id);
        self.backend_non_restorable.remove(&id);
        self.forget_automation_worker(id);
        self.resume_jobs.remove(&id);
        self.resume_watches.remove(&id);
        self.pending_native_resume.remove(&id);
        self.backend_published_revisions.remove(&id);
        self.agent_title_panes.remove(&id);
        self.cancel_backend_revision_waits(id);
        let reported = self
            .reported_usage
            .iter()
            .filter_map(|(key, owner)| (owner.pane == id).then_some(key.clone()))
            .collect::<Vec<_>>();
        for key in reported {
            self.reported_usage.remove(&key);
            self.agent_usage.remove(&key);
            self.usage_mtimes.remove(&key);
        }
        self.forwarded_key_presses.retain(|_, held| held.pane != id);
        self.panes.remove(&id);
        self.status.remove(&id);
        self.views.remove(&id);
        // Parked `wait.output` calls can never see new output on a dead pane, and
        // every close path (close_pane, close_tab, close_workspace) funnels
        // through here — so cancellation cannot be forgotten by a new path.
        self.cancel_output_waits(id);
        self.cancel_agent_waits(id);
        self.editor_files.remove(&id); // untrack an editor pane's file (docs/38)
        self.module_panes.remove(&id); // untrack a module pane (MOD-2)
        self.preview_views.remove(&id); // forget a closed reusable preview pane
        if self.scroll_pane == Some(id) {
            self.scroll_pane = None; // don't leave scroll mode pointing at a dead pane
        }
        if self
            .pane_search
            .as_ref()
            .is_some_and(|search| search.pane == id)
        {
            self.pane_search = None;
        }
        if self.copy_mode.is_some_and(|copy| copy.pane == id) {
            self.copy_mode = None; // the pane is gone; there is no viewport to restore
        }
        if self
            .diff_agent_picker
            .as_ref()
            .is_some_and(|picker| picker.view == id)
        {
            self.diff_agent_picker = None; // the picker cannot outlive its DIFF view
        }
        crate::logging::event(
            crate::logging::EventKind::PaneClose,
            &[crate::logging::Field::PaneId(u64::from(id.0))],
        );
    }

    /// Release the application-level ownership attached to a pane that is
    /// being closed. Tab and workspace closes remove several leaves at once,
    /// so this must remain separate from layout mutation.
    pub(super) fn release_leaf_ownership(&mut self, id: PaneId) {
        // Drop any live alias for the dead pane so a name never resolves to a
        // reallocated pane id (agent_names is ephemeral by design).
        self.agent_names.retain(|_, pane| *pane != id);
        // Drop an agent pin for the dead pane (per-session, id-keyed).
        self.pinned_agents.remove(&id);
        // Auto-release any orchestration leases the dead pane held (ORCH-2), so a
        // crashed/closed worker can't hold file paths forever.
        let released = self.orch.release_pane_leases(id.0);
        if !released.is_empty() {
            self.orch.save();
            self.emit_event(
                "lease.released",
                serde_json::json!({ "pane": id.0.to_string(), "leases": released }),
            );
        }
        // Durable worktree/workspace bindings remain available to reopen, but
        // the task must stop pointing at a pane that no longer exists.
        self.orch_unbind_pane(id.0);
    }

    pub(super) fn pane_holds_resume_hint(&self, id: PaneId) -> bool {
        self.panes.get(&id).is_some_and(|pane| {
            pane.resume()
                .lock()
                .ok()
                .is_some_and(|resume| resume.command().is_some())
        })
    }

    pub(super) fn commit_close_pane(&mut self, id: PaneId) {
        self.focus_history_back.retain(|pane| *pane != id);
        self.focus_history_forward.retain(|pane| *pane != id);
        crate::orch::worker::discard(id);
        let owner = self.pane_location(id);
        let durable = self
            .automation
            .automations
            .iter()
            .filter_map(|automation| match automation.target {
                crate::automation::AutomationTarget::ActiveAgent {
                    pane_id,
                    durable: Some(_),
                    ..
                } if pane_id == id.0 => Some(automation.id.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        for automation_id in durable {
            self.automation.ready_active_targets.remove(&automation_id);
            self.automation.active_target_states.insert(
                automation_id.clone(),
                crate::automation::ActiveTargetState::NeedsRebind,
            );
            if let Some(automation) = self.automation.automation(&automation_id).cloned() {
                self.emit_event(
                    "automation.rebound",
                    crate::automation::definition_target_event(
                        &automation,
                        crate::automation::ActiveTargetState::NeedsRebind,
                    ),
                );
            }
        }
        self.expire_active_agent_targets(
            Some(id),
            "active-agent automation target pane closed",
            crate::automation::unix_now(),
        );
        let resume_scrub = self.pane_holds_resume_hint(id);
        self.drop_leaf_runtime(id);
        self.release_leaf_ownership(id);
        self.session_dirty = true;
        if resume_scrub {
            self.persist_session_now = true;
        }
        if let Some((workspace, tab)) = owner {
            let tab_is_empty = self.workspaces[workspace].tabs[tab].layout.remove(id);
            if tab_is_empty {
                self.close_empty_tab(workspace, tab);
            }
        }
        self.emit_event("pane.closed", serde_json::json!({"pane": id.0.to_string()}));
    }

    /// Remove an empty tab by location without changing a surviving caller's view.
    pub(super) fn close_empty_tab(&mut self, workspace_index: usize, tab_index: usize) {
        let caller_focus = self.layout().focus;
        let owner_focus = self.workspaces[workspace_index].tabs
            [self.workspaces[workspace_index].active_tab]
            .layout
            .focus;

        self.active_ws = workspace_index;
        self.workspaces[workspace_index].active_tab = tab_index;
        self.close_active_tab();

        if let Some((workspace, tab)) = self.pane_location(owner_focus) {
            self.workspaces[workspace].active_tab = tab;
        }
        if let Some((workspace, tab)) = self.pane_location(caller_focus) {
            self.active_ws = workspace;
            self.workspaces[workspace].active_tab = tab;
        }
    }

    pub(super) fn close_active_tab(&mut self) {
        let workspace_index = self.active_ws;
        let ws = &mut self.workspaces[self.active_ws];
        let tab_index = ws.active_tab;
        let mut removed = false;
        if ws.active_tab < ws.tabs.len() {
            ws.tabs.remove(ws.active_tab);
            removed = true;
        }
        if removed {
            crate::logging::event(
                crate::logging::EventKind::TabClose,
                &[
                    crate::logging::Field::WorkspaceIndex(workspace_index as u64),
                    crate::logging::Field::TabIndex(tab_index as u64),
                ],
            );
        }
        if ws.tabs.is_empty() {
            self.close_active_ws();
        } else if ws.active_tab >= ws.tabs.len() {
            ws.active_tab = ws.tabs.len() - 1;
        }
    }

    pub(super) fn close_active_ws(&mut self) {
        if self.active_ws < self.workspaces.len() {
            self.remove_empty_workspace(self.active_ws, true);
        }
    }

    /// Drop a workspace whose last tab is gone. `suppress_reopen` records that
    /// the user closed it, so launching from its folder does not reopen it.
    pub(super) fn remove_empty_workspace(&mut self, index: usize, suppress_reopen: bool) {
        let closed_workspace_id = self.workspaces[index].id.clone();
        let closed_root = self.workspaces[index].cwd.clone();
        if self.workspaces.len() > 1 {
            self.fail_pending_files_api_for_root(
                &closed_root,
                "workspace closed while FILES was loading",
            );
            self.fail_pending_diff_api_for_root(
                &closed_root,
                "workspace closed while DIFF was refreshing",
            );
        }
        self.clear_workspace_transients(&closed_workspace_id);
        self.workspaces.remove(index);
        if suppress_reopen {
            self.remember_closed_workspace_path(closed_root);
        }
        self.repair_active_workspace_after_removal(index);
        self.emit_event(
            "workspace.closed",
            serde_json::json!({"workspace": index.to_string()}),
        );
        crate::logging::event(
            crate::logging::EventKind::WorkspaceClose,
            &[crate::logging::Field::WorkspaceIndex(index as u64)],
        );
    }

    /// Keep the client usable after its final project closes by immediately
    /// creating a neutral terminal at `$HOME`. It uses the ordinary workspace,
    /// tab, pane, and PTY paths, so there is no separate Home UI or terminal mode.
    pub(super) fn all_workspaces_closed(&mut self) {
        self.session_dirty = true;
        self.persist_session_now = true;
        self.fail_pending_files_api("no active workspace while FILES was loading");
        self.fail_pending_diff_api("no active workspace while DIFF was refreshing");
        self.ensure_workspace_for_terminal();
    }

    /// Close a workspace and all of its panes.
    pub(super) fn close_workspace(&mut self, index: usize) {
        self.close_workspace_with_suppression(index, true);
    }

    /// CWD rehoming may empty a workspace as an implementation detail. That is
    /// not a user removal, so launching from its root later may open it again.
    pub(super) fn close_workspace_after_rehome(&mut self, index: usize) {
        self.close_workspace_with_suppression(index, false);
    }

    pub(super) fn close_workspace_with_suppression(&mut self, index: usize, suppress_reopen: bool) {
        let Some(ws) = self.workspaces.get(index) else {
            return;
        };
        self.close_workspace_when_saved(ws.id.clone(), suppress_reopen, None);
    }

    pub(super) fn close_workspace_when_saved(
        &mut self,
        id: String,
        suppress_reopen: bool,
        start: Option<Sender<()>>,
    ) {
        let Some(ws) = self.workspaces.iter().find(|ws| ws.id == id) else {
            return;
        };
        let panes = ws.tabs.iter().flat_map(|tab| tab.layout.leaves()).collect();
        self.close_or_save(
            panes,
            CloseAction::Workspace {
                id,
                suppress_reopen,
                start,
            },
        );
    }

    pub(super) fn commit_close_workspace(
        &mut self,
        workspace_id: &str,
        suppress_reopen: bool,
        ids: &[PaneId],
    ) {
        let Some(index) = self
            .workspaces
            .iter()
            .position(|workspace| workspace.id == workspace_id)
        else {
            return self.close_original_panes(ids);
        };
        let leaves: Vec<_> = self.workspaces[index]
            .tabs
            .iter()
            .flat_map(|tab| tab.layout.leaves())
            .collect();
        if !same_leaves(ids, &leaves) {
            return self.close_original_panes(ids);
        }
        let closed_workspace_id = self.workspaces[index].id.clone();
        let closed_root = self.workspaces[index].cwd.clone();
        if self.workspaces.len() > 1 {
            self.fail_pending_files_api_for_root(
                &closed_root,
                "workspace closed while FILES was loading",
            );
            self.fail_pending_diff_api_for_root(
                &closed_root,
                "workspace closed while DIFF was refreshing",
            );
        }
        let resume_scrub = ids.iter().any(|id| self.pane_holds_resume_hint(*id));
        for id in ids {
            self.drop_leaf_runtime(*id);
            self.release_leaf_ownership(*id);
        }
        self.clear_workspace_transients(&closed_workspace_id);
        self.workspaces.remove(index);
        self.session_dirty = true;
        if resume_scrub {
            self.persist_session_now = true;
        }
        if suppress_reopen {
            self.remember_closed_workspace_path(closed_root);
        }
        self.repair_active_workspace_after_removal(index);
        self.emit_event(
            "workspace.closed",
            serde_json::json!({"workspace": index.to_string()}),
        );
        crate::logging::event(
            crate::logging::EventKind::WorkspaceClose,
            &[crate::logging::Field::WorkspaceIndex(index as u64)],
        );
    }

    /// Restore a valid active selection before workspace-removal observers run.
    /// Module hooks build their context synchronously during `emit_event`, so
    /// publishing the shortened list with the old index can panic immediately.
    pub(super) fn repair_active_workspace_after_removal(&mut self, removed_index: usize) {
        if self.workspaces.is_empty() {
            self.all_workspaces_closed();
        } else if self.active_ws > removed_index {
            self.active_ws -= 1;
        } else if self.active_ws >= self.workspaces.len() {
            self.active_ws = self.workspaces.len() - 1;
        }
    }

    /// Dismiss deferred UI actions whose stable target is being removed.
    pub(super) fn clear_workspace_transients(&mut self, workspace_id: &str) {
        if self
            .ws_rename
            .as_ref()
            .is_some_and(|rename| rename.workspace_id == workspace_id)
        {
            self.ws_rename = None;
        }
        if self.worktree_delete.as_deref() == Some(workspace_id) {
            self.worktree_delete = None;
        }
    }

    /// Close a tab and all its panes (the "X" button / prefix+X).
    pub(super) fn close_tab(&mut self, index: usize) {
        let ws = &self.workspaces[self.active_ws];
        let Some(tab) = ws.tabs.get(index) else {
            return;
        };
        self.close_or_save(
            tab.layout.leaves(),
            CloseAction::Tab(ws.id.clone(), tab.id.clone()),
        );
    }

    // A split or move can change the topology while the snapshot is being
    // written. Never remove a new leaf or lose a moved original one.
    pub(super) fn close_original_panes(&mut self, ids: &[PaneId]) {
        for &id in ids {
            if self.pane_location(id).is_some() {
                self.commit_close_pane(id);
            }
        }
    }

    pub(super) fn commit_close_tab(&mut self, workspace_id: &str, tab_id: &str, ids: &[PaneId]) {
        let Some(workspace_index) = self.workspaces.iter().position(|ws| ws.id == workspace_id)
        else {
            return self.close_original_panes(ids);
        };
        let Some(index) = self.workspaces[workspace_index]
            .tabs
            .iter()
            .position(|tab| tab.id == tab_id)
        else {
            return self.close_original_panes(ids);
        };
        if !same_leaves(
            ids,
            &self.workspaces[workspace_index].tabs[index].layout.leaves(),
        ) {
            return self.close_original_panes(ids);
        }
        let resume_scrub = ids.iter().any(|id| self.pane_holds_resume_hint(*id));
        for id in ids {
            self.drop_leaf_runtime(*id);
            self.release_leaf_ownership(*id);
        }
        let ws = &mut self.workspaces[workspace_index];
        ws.tabs.remove(index);
        if ws.tabs.is_empty() {
            self.commit_close_workspace(&self.workspaces[workspace_index].id.clone(), true, &[]);
        } else if ws.active_tab >= ws.tabs.len() {
            ws.active_tab = ws.tabs.len() - 1;
        } else if ws.active_tab > index {
            ws.active_tab -= 1;
        }
        self.session_dirty = true;
        if resume_scrub {
            self.persist_session_now = true;
        }
        self.emit_event(
            "tab.closed",
            serde_json::json!({"tab": (index + 1).to_string()}),
        );
        crate::logging::event(
            crate::logging::EventKind::TabClose,
            &[
                crate::logging::Field::WorkspaceIndex(workspace_index as u64),
                crate::logging::Field::TabIndex(index as u64),
            ],
        );
    }
}
