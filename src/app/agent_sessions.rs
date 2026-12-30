use super::*;

/// One volatile AGENTS-row title and its authenticated publishing module.
/// `None` is reserved for direct local control-API calls.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct AgentRowTitle {
    pub(crate) owner: Option<String>,
    pub(crate) text: String,
}

#[derive(Default)]
pub(super) struct AgentTitleChanges {
    pub(super) panes: HashSet<PaneId>,
    sessions: HashMap<String, HashSet<String>>,
}

impl AgentTitleChanges {
    pub(super) fn session(&mut self, agent: &str, session_id: &str) {
        self.sessions
            .entry(agent.to_owned())
            .or_default()
            .insert(session_id.to_owned());
    }
}

pub(crate) const MAX_AGENT_ROW_TITLE_BYTES: usize = 256;

pub(crate) const MAX_AGENT_ROW_TITLES: usize = 256;

pub(crate) const MAX_AGENT_ROW_TITLE_AGENT_BYTES: usize = 64;

pub(crate) fn agent_session_title_count(
    titles: &HashMap<String, HashMap<String, AgentRowTitle>>,
) -> usize {
    titles.values().map(HashMap::len).sum()
}

pub(crate) fn set_owned_agent_row_title(
    titles: &mut HashMap<PaneId, AgentRowTitle>,
    pane: PaneId,
    text: Option<String>,
    owner: Option<&str>,
) -> Result<bool, String> {
    if let Some(existing) = titles.get(&pane) {
        if existing.owner.as_deref() != owner {
            return Err("agent row title belongs to another publisher".into());
        }
    }
    match text {
        Some(text) => {
            let title = AgentRowTitle {
                owner: owner.map(String::from),
                text,
            };
            if titles.get(&pane) == Some(&title) {
                Ok(false)
            } else {
                titles.insert(pane, title);
                Ok(true)
            }
        }
        None => Ok(titles.remove(&pane).is_some()),
    }
}

pub(crate) fn set_owned_agent_session_title(
    titles: &mut HashMap<String, HashMap<String, AgentRowTitle>>,
    agent: String,
    session_id: String,
    text: Option<String>,
    owner: Option<&str>,
) -> Result<bool, String> {
    let existing = titles
        .get(&agent)
        .and_then(|sessions| sessions.get(&session_id));
    if let Some(existing) = existing {
        if existing.owner.as_deref() != owner {
            return Err("agent row title belongs to another publisher".into());
        }
    }
    match text {
        Some(text) => {
            let title = AgentRowTitle {
                owner: owner.map(String::from),
                text,
            };
            if existing == Some(&title) {
                return Ok(false);
            }
            titles.entry(agent).or_default().insert(session_id, title);
            Ok(true)
        }
        None => {
            let Some(sessions) = titles.get_mut(&agent) else {
                return Ok(false);
            };
            let changed = sessions.remove(&session_id).is_some();
            if sessions.is_empty() {
                titles.remove(&agent);
            }
            Ok(changed)
        }
    }
}

impl App {
    /// Rescan the agents' on-disk session stores for sessions you can reopen,
    /// dropping any whose project already has that agent running live, and any
    /// the user has dismissed from the list.
    /// Synchronous rescan — used by on-demand API calls (`agent.sessions`) and
    /// tests. The periodic path in `detect_tick` runs the same scan on a worker
    /// thread instead and applies it via [`Self::apply_scanned_sessions`].
    pub(super) fn refresh_resumable(&mut self) {
        let found = crate::agent::recent_sessions(12);
        self.apply_scanned_sessions(found);
    }

    /// Fold a finished process scan into `proc_commands`, re-keyed from child
    /// pids to panes. Returns whether the scan directly changed visible agent
    /// lifecycle state. Process-cache churn alone stays clean because the next
    /// detection tick decides whether it changes an identity or status. A
    /// `None` result means the scan could not run at all, so the previous mapping
    /// is *kept* rather than cleared — dropping it would silently demote every
    /// agent back to text-only detection.
    pub(crate) fn apply_proc_scan(&mut self, found: Option<HashMap<u32, Vec<String>>>) -> bool {
        self.proc_scan_inflight = false;
        let demand_inflight = std::mem::take(&mut self.proc_scan_demand_inflight);
        let demanded_panes = std::mem::take(&mut self.proc_scan_demand_panes_inflight);
        let Some(by_pid) = found else {
            self.proc_scan_unavailable = true;
            if self.runtime_clients_attached {
                for status in self.status.values_mut() {
                    status.force_detect = true;
                }
            }
            if demand_inflight && self.proc_scan_failure_retries > 0 {
                self.proc_scan_failure_retries -= 1;
                self.proc_scan_requested = true;
                self.proc_scan_requested_panes.extend(
                    demanded_panes
                        .into_iter()
                        .filter(|id| self.panes.contains_key(id)),
                );
            } else {
                self.proc_scan_failure_retries = 0;
                let affected = self
                    .automation
                    .automations
                    .iter()
                    .filter_map(|automation| match automation.target {
                        crate::automation::AutomationTarget::ActiveAgent {
                            pane_id,
                            durable: Some(_),
                            ..
                        } if demanded_panes.contains(&PaneId(pane_id)) => {
                            Some(automation.id.clone())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                let changed = !affected.is_empty();
                for id in affected {
                    self.automation.ready_active_targets.remove(&id);
                    self.automation
                        .active_target_states
                        .insert(id, crate::automation::ActiveTargetState::NeedsRebind);
                }
                return changed;
            }
            return false;
        };
        let was_unavailable = std::mem::replace(&mut self.proc_scan_unavailable, false);
        let mut next: HashMap<PaneId, Vec<String>> = HashMap::new();
        for (id, pane) in self.panes.iter() {
            let pid = pane.child_pid.load(std::sync::atomic::Ordering::SeqCst);
            if let Some(cmds) = (pid != 0).then(|| by_pid.get(&pid)).flatten() {
                next.insert(*id, cmds.clone());
            }
        }
        let missing_demanded_panes: Vec<PaneId> = demanded_panes
            .into_iter()
            .filter(|id| self.panes.contains_key(id) && !next.contains_key(id))
            .collect();
        if !missing_demanded_panes.is_empty() && self.proc_scan_failure_retries > 0 {
            self.proc_scan_failure_retries -= 1;
            self.proc_scan_requested = true;
            self.proc_scan_requested_panes
                .extend(missing_demanded_panes);
        } else if demand_inflight {
            self.proc_scan_failure_retries = 0;
        }
        let mut lifecycle_changed = false;
        let child_started = std::mem::take(&mut self.proc_child_started);
        for (id, cmds) in &next {
            // A successful Unix scan includes at least the pane's shell. Empty
            // means the process table could not see this root, so it is not
            // evidence that an agent exited.
            if cmds.is_empty() {
                continue;
            }
            self.drop_reports_older_than_agent(*id, cmds, &child_started);
            lifecycle_changed |= self.note_automation_worker_processes(*id, cmds);
            let base = self
                .panes
                .get(id)
                .map(|p| p.command.clone())
                .unwrap_or_default();
            let Some(st) = self.status.get_mut(id) else {
                continue;
            };
            let bound_agent = st
                .agent_session
                .as_ref()
                .map(|s| s.agent.as_str())
                .or(st.program_status_agent.as_deref());
            let Some(bound_agent) = bound_agent else {
                st.agent_absent_scans = 0;
                // Any program can report from a plain shell, and a Ctrl+C or
                // crash never sends the clear. Once two scans see only the
                // shell root, reports before the first one lost their producer.
                // Also mark result-only producers as left behind, so their
                // retained results cannot own a replacement agent's state.
                let returned_to_shell = cmds.len() == 1
                    && detect::is_shell_command(&cmds[0])
                    && st
                        .program_status
                        .as_ref()
                        .is_some_and(|store| store.has_current_reports());
                if !returned_to_shell {
                    st.program_status_exit_boundary = None;
                    continue;
                }
                let Some(pane) = self.panes.get(id) else {
                    continue;
                };
                let Some(boundary) = st.program_status_exit_boundary.take() else {
                    st.program_status_exit_boundary = Some(pane.program_status_revision());
                    self.proc_scan_requested = true;
                    self.proc_scan_failure_retries = dispatch::PROC_SCAN_FAILURE_RETRIES;
                    continue;
                };
                pane.program_status_process_exited_through(boundary);
                if let Some(store) = pane.take_pending_program_status() {
                    st.sync_program_status(store, &self.manifests);
                }
                // Reports made during the observation window survive this
                // boundary, and their output may already have been consumed
                // by the pending demand. This shell-only scan is their first
                // observation, so arm one more throttled scan for them.
                if st
                    .program_status
                    .as_ref()
                    .is_some_and(|store| store.has_current_reports())
                {
                    st.program_status_exit_boundary = Some(pane.program_status_revision());
                    self.proc_scan_requested = true;
                    self.proc_scan_failure_retries = dispatch::PROC_SCAN_FAILURE_RETRIES;
                }
                self.detection_dirty.insert(*id);
                continue;
            };
            if self.manifests.process_has_agent(cmds, bound_agent) {
                st.agent_absent_scans = 0;
                st.program_status_exit_boundary = None;
                continue;
            }
            if st.program_status_exit_boundary.is_none() {
                st.program_status_exit_boundary = self
                    .panes
                    .get(id)
                    .map(|pane| pane.program_status_revision());
            }

            st.agent_absent_scans = st.agent_absent_scans.saturating_add(1);
            if st.agent_absent_scans < 2 {
                self.proc_scan_requested = true;
                self.proc_scan_failure_retries = dispatch::PROC_SCAN_FAILURE_RETRIES;
                continue;
            }

            // The agent process has been absent from two real process-table
            // snapshots. Treat that as an intentional/complete return to the
            // shell: keeping the session here would make persistence relaunch
            // it after a detach + later restart. If another recognised agent is
            // already running, publish that identity while its own session hook
            // catches up; otherwise this is now a plain shell pane.
            st.agent_session = None;
            st.program_status_agent = None;
            st.agent_absent_scans = 0;
            st.agent = self.manifests.agent_in_processes(cmds).unwrap_or(base);
            if let Some(pane) = self.panes.get(id) {
                if !self.manifests.is_agent(&st.agent) && st.agent_report.is_none() {
                    pane.note_published_title(&None);
                }
                pane.program_status_process_exited_through(
                    st.program_status_exit_boundary.take().unwrap_or(0),
                );
                if let Some(store) = pane.take_pending_program_status() {
                    st.sync_program_status(store, &self.manifests);
                }
            }
            st.force_detect = true;
            self.detection_dirty.insert(*id);
            lifecycle_changed = true;
        }
        let processes_changed = self.proc_commands != next;
        self.proc_commands = next;
        if processes_changed || was_unavailable {
            for status in self.status.values_mut() {
                status.force_detect = true;
            }
        }
        if lifecycle_changed {
            self.session_dirty = true;
        }
        lifecycle_changed
    }

    /// An agent started from a shell cannot own a report that was already there
    /// before it, and neither can anything else still running in the pane when
    /// every process is newer than the report. The program that sent it exited
    /// without clearing it, so it must not decide the agent's state.
    pub(super) fn drop_reports_older_than_agent(
        &mut self,
        id: PaneId,
        cmds: &[String],
        child_started: &HashMap<u32, Option<Duration>>,
    ) {
        let (Some(pane), Some(st)) = (self.panes.get(&id), self.status.get_mut(&id)) else {
            return;
        };
        if !st
            .program_status
            .as_ref()
            .is_some_and(|store| store.has_current_reports())
            || !detect::is_shell_command(&cmds[0])
            || self.manifests.agent_in_processes(cmds).is_none()
        {
            return;
        }
        let root = pane.child_pid.load(std::sync::atomic::Ordering::SeqCst);
        if root == 0 {
            return;
        }
        let started = match child_started.get(&root) {
            Some(Some(started)) => *started,
            Some(None) => return,
            None => {
                // This scan began before the report was known. Ask for one
                // that also reads start times.
                self.proc_scan_requested = true;
                self.proc_scan_failure_retries = dispatch::PROC_SCAN_FAILURE_RETRIES;
                return;
            }
        };
        let Some(boundary) = pane.program_status_revision_before(started) else {
            return;
        };
        pane.program_status_process_exited_through(boundary);
        if let Some(store) = pane.take_pending_program_status() {
            st.sync_program_status(store, &self.manifests);
        }
        self.detection_dirty.insert(id);
    }

    /// Fold a finished session scan into the sidebar list. Returns whether the
    /// visible list changed (→ repaint). Also prunes `dismissed_sessions` to
    /// ids the scan still sees, so the set can't grow for the life of the
    /// server (a dismissal only means anything while its session is on disk).
    pub(crate) fn apply_scanned_sessions(&mut self, found: Vec<crate::agent::SessionInfo>) -> bool {
        self.sessions_scan_inflight = false;
        let on_disk: HashSet<&str> = found.iter().map(|s| s.session_id.as_str()).collect();
        self.dismissed_sessions
            .retain(|id| on_disk.contains(id.as_str()));
        let open: HashSet<(String, PathBuf)> = self
            .status
            .iter()
            .filter(|(_, s)| crate::agent::is_resumable(&s.agent))
            .filter_map(|(id, s)| self.panes.get(id).map(|p| (s.agent.clone(), p.cwd.clone())))
            .collect();
        let dismissed = &self.dismissed_sessions;
        let fresh: Vec<crate::agent::SessionInfo> = found
            .into_iter()
            .filter(|s| {
                !dismissed.contains(&s.session_id)
                    && !open.contains(&(s.agent.clone(), s.cwd.clone()))
            })
            .collect();
        let changed = fresh.len() != self.resumable.len()
            || fresh
                .iter()
                .zip(&self.resumable)
                .any(|(a, b)| a.session_id != b.session_id);
        self.resumable = fresh;
        changed
    }

    #[cfg(test)]
    pub(crate) fn set_agent_row_title_for_session(
        &mut self,
        agent: String,
        session_id: String,
        title: Option<String>,
    ) -> bool {
        set_owned_agent_session_title(
            &mut self.agent_title_sessions,
            agent,
            session_id,
            title,
            None,
        )
        .expect("the test helper writes only unowned title keys")
    }

    pub(crate) fn clear_agent_row_titles_for_owner(&mut self, owner: &str) -> bool {
        let mut changes = AgentTitleChanges::default();
        self.agent_title_panes.retain(|&id, title| {
            let remove = title.owner.as_deref() == Some(owner);
            if remove {
                changes.panes.insert(id);
            }
            !remove
        });
        self.agent_title_sessions.retain(|agent, sessions| {
            sessions.retain(|session_id, title| {
                let remove = title.owner.as_deref() == Some(owner);
                if remove {
                    changes.session(agent, session_id);
                }
                !remove
            });
            !sessions.is_empty()
        });
        self.publish_agent_row_title_changes(changes)
    }

    /// Module events ask clients to refresh the snapshot. Only update caches
    /// for affected panes, or an unrelated edit can swallow a pending OSC event.
    pub(super) fn publish_agent_row_title_changes(&self, mut changes: AgentTitleChanges) -> bool {
        if changes.panes.is_empty() && changes.sessions.is_empty() {
            return false;
        }
        if !changes.sessions.is_empty() {
            for (&id, status) in &self.status {
                let Some(session) = &status.agent_session else {
                    continue;
                };
                if crate::agent::canonical_builtin(&session.agent)
                    .and_then(|agent| changes.sessions.get(agent))
                    .is_some_and(|ids| ids.contains(&session.session_id))
                {
                    changes.panes.insert(id);
                }
            }
        }
        for id in changes.panes {
            if let Some(pane) = self.panes.get(&id) {
                pane.note_published_title(&self.agent_session_title(id));
            }
        }
        crate::ipc::api::publish_event(&self.events, "agent.title_changed", json!({}));
        true
    }

    pub(crate) fn agent_row_title_for_session(
        &self,
        agent: &str,
        session_id: &str,
    ) -> Option<&str> {
        let agent = crate::agent::canonical_builtin(agent)?;
        self.agent_title_sessions
            .get(agent)?
            .get(session_id)
            .map(|title| title.text.as_str())
            .filter(|title| !title.is_empty())
    }

    /// Remove a resumable session from the sidebar list. Hides it for the rest of
    /// the run (so the periodic rescan doesn't bring it back) — it does NOT touch
    /// the agent's stored session on disk.
    pub fn dismiss_session(&mut self, idx: usize) {
        if idx >= self.resumable.len() {
            return;
        }
        let s = self.resumable.remove(idx);
        self.dismissed_sessions.insert(s.session_id);
    }

    /// Reopen a resumable session (from the AGENTS sidebar): spawn a pane in the
    /// session's directory — reusing its workspace if one exists, else a new workspace —
    /// and run the agent's resume command.
    pub fn resume_session(&mut self, idx: usize) {
        let Some(s) = self.resumable.get(idx).cloned() else {
            return;
        };
        if self.worktree_delete_pending_for(&s.cwd, None) {
            self.show_toast("worktree deletion is still pending");
            return;
        }
        if !self.worktree_deletes_inflight.is_empty() {
            let pending = self.worktree_deletes_inflight.clone();
            let cwd = s.cwd.clone();
            let result = self.io_jobs.submit_parallel(self.app_tx.clone(), move |_| {
                let (membership, resolved) = worktree_membership_probe(&cwd, true);
                Box::new(move |app| {
                    let Some(current) = app.resumable.iter().position(|candidate| {
                        candidate.agent == s.agent
                            && candidate.session_id == s.session_id
                            && crate::platform::same_path(&candidate.cwd, &s.cwd)
                    }) else {
                        return false;
                    };
                    // A deletion may have completed or another one started
                    // while the path was resolved. Check the new set afresh.
                    if app.worktree_deletes_inflight != pending {
                        app.resume_session(current);
                    } else if resolved.is_none() {
                        app.show_toast("could not verify session path during worktree deletion");
                    } else if app.worktree_delete_pending_for(&cwd, resolved.as_deref()) {
                        app.show_toast("worktree deletion is still pending");
                    } else {
                        app.resume_session_checked(s, Some((membership, resolved.unwrap())));
                    }
                    true
                })
            });
            if let Err(error) = result {
                self.show_toast(format!("could not check session path: {error}"));
            }
            return;
        }
        self.resume_session_checked(s, None);
    }

    pub(super) fn resume_session_checked(
        &mut self,
        s: crate::agent::SessionInfo,
        checked_path: Option<(Option<crate::git::WorktreeMembership>, PathBuf)>,
    ) {
        let Some(resume) = crate::agent::resume_command(&s.agent, &s.session_id) else {
            return;
        };
        let cwd = checked_path
            .as_ref()
            .map(|(_, cwd)| cwd)
            .unwrap_or(&s.cwd)
            .clone();
        let Some(id) = self.spawn_resume_pane(cwd.clone(), &resume) else {
            return;
        };
        let tab = Tab::panes(TileLayout::new(id));
        // Per the Layout setting, reuse the session's own workspace (or the workspace at
        // its cwd); otherwise open it as a tab in the currently active workspace.
        let target = if self.config.layout.resume_in_new_workspace {
            self.workspaces.iter().position(|w| {
                crate::platform::same_path(&w.cwd, &s.cwd)
                    || crate::platform::same_path(&w.cwd, &cwd)
            })
        } else {
            (!self.workspaces.is_empty()).then_some(self.active_ws)
        }
        .filter(|&index| !self.workspace_delete_pending(index));
        if let Some(wi) = target {
            self.active_ws = wi;
            let ws = &mut self.workspaces[wi];
            ws.tabs.push(tab);
            ws.active_tab = ws.tabs.len() - 1;
        } else {
            let branch = git_branch(&cwd);
            self.workspaces.push(Workspace {
                id: crate::ids::public_id("workspace"),
                name: ws_name(&cwd),
                cwd: cwd.clone(),
                branch,
                git_ahead_behind: None,
                pinned: false,
                worktree: checked_path
                    .map(|(membership, _)| membership)
                    .unwrap_or_else(|| worktree_membership(&cwd)),
                tabs: vec![tab],
                active_tab: 0,
            });
            self.active_ws = self.workspaces.len() - 1;
        }
        if let Some(st) = self.status.get_mut(&id) {
            st.agent = s.agent.clone();
            st.agent_session = Some(AgentSession {
                agent: s.agent.clone(),
                session_id: s.session_id.clone(),
            });
        }
        self.mode = Mode::Normal;
        self.resumable.retain(|r| r.session_id != s.session_id);
    }
}
