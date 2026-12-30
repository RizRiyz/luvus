//! Event-driven agent detection and runtime scan scheduling.

use super::projection::*;
use super::*;
use std::sync::Arc;

/// Pane, owner pid, the start marker that was checked, and whether it lives.
type OwnerLiveness = Vec<(PaneId, u32, String, bool)>;
type ForegroundLiveness = Vec<(PaneId, bool)>;

fn resume_liveness(
    parents: Option<&crate::platform::ProcessParents>,
    owners: &[(PaneId, u32, u32, String, String)],
    foreground: &[(PaneId, u32, String, std::path::PathBuf)],
) -> (OwnerLiveness, ForegroundLiveness) {
    let Some(parents) = parents else {
        return (Vec::new(), Vec::new());
    };
    let owners = owners
        .iter()
        .filter_map(|(pane, root, pid, start, root_start)| {
            let alive = owner_still_inside(parents, *root, *pid, start, root_start)?;
            Some((*pane, *pid, start.clone(), alive))
        })
        .collect();
    let foreground = foreground
        .iter()
        .filter_map(|(pane, root, root_start, marker)| {
            foreground_still_running(parents, *root, root_start, marker).map(|alive| (*pane, alive))
        })
        .collect();
    (owners, foreground)
}

/// Start of the oldest process below each root, for deciding which reports a
/// newly started agent can own. One unreadable process makes the answer
/// unknown: it may be the program that sent them.
fn oldest_child_starts(
    parents: Option<&crate::platform::ProcessParents>,
    roots: &[u32],
) -> HashMap<u32, Option<Duration>> {
    let Some(parents) = parents else {
        return HashMap::new();
    };
    roots
        .iter()
        .map(|&root| {
            let starts: Option<Vec<Duration>> = parents
                .keys()
                .filter(|pid| **pid != root && ancestry_reaches(parents, root, **pid) == Some(true))
                .map(|pid| crate::platform::process_started_at(*pid))
                .collect();
            (root, starts.and_then(|starts| starts.into_iter().min()))
        })
        .collect()
}

fn owner_still_inside(
    parents: &std::collections::HashMap<u32, u32>,
    root: u32,
    pid: u32,
    start: &str,
    root_start: &str,
) -> Option<bool> {
    // A live process can be absent from a partial table, and a listed
    // process can temporarily lack a readable start marker. Neither alone
    // proves exit. A changed marker, on the other hand, proves PID reuse.
    let Some(current) = crate::platform::process_start_marker(pid) else {
        return (!parents.contains_key(&pid)).then_some(false);
    };
    if current != start || crate::platform::process_start_marker(root)? != root_start {
        return Some(false);
    }
    ancestry_reaches(parents, root, pid)
}

fn ancestry_reaches(
    parents: &crate::platform::ProcessParents,
    root: u32,
    mut pid: u32,
) -> Option<bool> {
    for _ in 0..=64 {
        if pid == root {
            return Some(true);
        }
        if pid == 0 || pid == 1 {
            return Some(false);
        }
        pid = *parents.get(&pid)?;
    }
    None
}

/// Foreground job liveness follows the private launcher marker file rather
/// than checking for any shell child:
/// - `Some(false)` is one confirmed miss. The exit grace starts only after a
///   second miss, so a snapshot race cannot drop a live job before the next
///   scan arrives.
/// - `None` means the marker or root identity could not be read safely. That
///   observation is omitted and must not count as the job exiting.
/// - Marker absent -> the launcher has exited (or was cleaned up), so the job
///   is gone even if the user's startup file left a background job behind.
/// - Marker empty -> the shell is still in startup (for example a slow profile
///   waiting in built-in `read`) and the launcher has not started yet; keep
///   the hint alive as long as the shell root itself is still running.
/// - Marker contains a pid -> the launcher started; check that the recorded
///   pid is still a descendant of this shell root (protecting against a hard
///   kill that bypassed the launcher's exit trap).
fn foreground_still_running(
    parents: &std::collections::HashMap<u32, u32>,
    root: u32,
    root_start: &str,
    marker: &std::path::Path,
) -> Option<bool> {
    if root == 0 {
        return Some(false);
    }
    match crate::platform::process_start_marker(root).as_deref() {
        Some(current) if current == root_start => {}
        Some(_) => return Some(false),
        None => return None,
    }
    match crate::terminal::program_resume::read_foreground_marker(marker) {
        crate::terminal::program_resume::ForegroundMarker::Missing => Some(false),
        crate::terminal::program_resume::ForegroundMarker::Unknown => None,
        crate::terminal::program_resume::ForegroundMarker::Startup => Some(true),
        crate::terminal::program_resume::ForegroundMarker::Pid(pid) => {
            match ancestry_reaches(parents, root, pid) {
                Some(true) => {}
                Some(false) => return Some(false),
                None if crate::platform::process_start_marker(pid).is_some() => return None,
                None => return Some(false),
            }
            // Re-check that the marker still names this pid so a fast exit
            // cannot be mistaken for a still-running launcher. A failed
            // re-read is uncertain rather than a confirmed exit.
            match crate::terminal::program_resume::read_foreground_marker(marker) {
                crate::terminal::program_resume::ForegroundMarker::Pid(again) if again == pid => {
                    Some(true)
                }
                crate::terminal::program_resume::ForegroundMarker::Missing => Some(false),
                _ => None,
            }
        }
    }
}

impl App {
    /// Retain cached processes for lifecycle recovery, but never let an
    /// unavailable scan's stale snapshot veto current PTY screen evidence.
    pub(crate) fn running_for_detection(&self, id: PaneId) -> &[String] {
        if self.proc_scan_unavailable {
            &[]
        } else {
            self.proc_commands
                .get(&id)
                .map(Vec::as_slice)
                .unwrap_or(&[])
        }
    }

    /// Retained results still label an idle shell, but cannot override a
    /// replacement agent that has no fresh reports of its own.
    pub(crate) fn program_status_has_authority(&self, id: PaneId) -> bool {
        self.status.get(&id).is_some_and(|status| {
            status.program_status.as_ref().is_some_and(|store| {
                store.has_current_reports()
                    || (!self.manifests.is_agent(&status.agent)
                        && status.agent_session.is_none()
                        && self
                            .manifests
                            .agent_in_processes(self.running_for_detection(id))
                            .is_none())
            })
        })
    }

    /// Recover a stale persisted selection before any periodic work indexes it.
    ///
    /// Workspace and tab mutations normally keep these indices valid. A restored
    /// server must still treat its restored selection as untrusted state. Keep
    /// this boundary O(1) on the healthy path and persist a repair immediately so
    /// the same snapshot cannot crash every subsequent launch.
    fn repair_active_location(&mut self) -> bool {
        if self.workspaces.is_empty() {
            return false;
        }

        let mut repaired = false;
        if self.active_ws >= self.workspaces.len() {
            self.active_ws = self.workspaces.len() - 1;
            repaired = true;
        }

        if self.workspaces[self.active_ws].tabs.is_empty() {
            if let Some(workspace) = self
                .workspaces
                .iter()
                .position(|workspace| !workspace.tabs.is_empty())
            {
                self.active_ws = workspace;
                repaired = true;
            }
        }

        let workspace = &mut self.workspaces[self.active_ws];
        if !workspace.tabs.is_empty() && workspace.active_tab >= workspace.tabs.len() {
            workspace.active_tab = workspace.tabs.len() - 1;
            repaired = true;
        }

        if repaired {
            self.session_dirty = true;
            self.persist_session_now = true;
        }
        repaired
    }

    /// Whether any parked or detection work still has a near-term deadline.
    ///
    /// Idle prompt redraws do not keep the 100 ms cadence. Working panes still
    /// do until `ACTIVITY_WINDOW + QUIET_DWELL` elapses, as do in-flight dwells,
    /// integration leases, and parked API waits.
    #[cfg(test)]
    pub(crate) fn needs_fast_runtime_tick(&self, now: Instant) -> bool {
        self.detection_work_pending(now, self.runtime_clients_attached)
            || !self.output_waits.is_empty()
            || !self.agent_waits.is_empty()
            || !self.agent_starts.is_empty()
            || !self.agent_prompts.is_empty()
            || !self.backend_revision_waits.is_empty()
            || self.toast.is_some()
            || self.search_flash.is_some()
    }

    fn detection_work_pending(&self, now: Instant, clients_attached: bool) -> bool {
        !self.detection_dirty.is_empty()
            || (clients_attached
                && self
                    .workspaces
                    .get(self.active_ws)
                    .and_then(|workspace| workspace.tabs.get(workspace.active_tab))
                    .filter(|tab| self.program_status_has_authority(tab.layout.focus))
                    .and_then(|tab| self.status.get(&tab.layout.focus))
                    .and_then(|status| status.program_status.as_ref())
                    .is_some_and(|store| store.has_unread_done()))
            || self.status.values().any(|status| {
                status.force_detect
                    || status.candidate != status.state
                    || status.agent_report.is_some()
                    || status.last_resize.is_some_and(|t| now >= t + RESIZE_GRACE)
                    || (status.state == State::Working
                        && now.saturating_duration_since(status.last_activity)
                            < ACTIVITY_WINDOW + QUIET_DWELL)
            })
    }

    fn detection_audit_needed(&self) -> bool {
        !self.detection_dirty.is_empty()
            || self.status.values().any(|status| {
                status.force_detect
                    || status.candidate != status.state
                    || status.agent_report.is_some()
                    || matches!(status.state, State::Working | State::Blocked)
            })
    }

    pub(crate) fn mark_runtime_scans_dirty(&mut self) {
        self.runtime_cwd_dirty = true;
        self.runtime_proc_dirty = true;
        self.runtime_sessions_dirty = true;
    }

    pub(crate) fn sooner_deadline(slot: &mut Option<Instant>, candidate: Instant) {
        *slot = Some(match *slot {
            Some(current) => current.min(candidate),
            None => candidate,
        });
    }

    /// Next Instant the event loop must wake if no `AppEvent` arrives.
    /// `None` means block on the channel: PTY, API, client, and signals wake it.
    /// Past Instants become a single due wake only when work remains; detection
    /// cooldowns cap that wake so an expired resize cannot create a 1ms spin.
    pub(crate) fn next_runtime_deadline(
        &self,
        now: Instant,
        clients_attached: bool,
    ) -> Option<Instant> {
        let mut deadline = None;
        if self.config_persistence.dirty && !self.config_persistence.inflight {
            Self::sooner_deadline(
                &mut deadline,
                self.config_persistence.retry_at.unwrap_or(now),
            );
        }
        let mut consider = |candidate: Instant, due: bool| {
            if candidate > now {
                Self::sooner_deadline(&mut deadline, candidate);
            } else if due {
                Self::sooner_deadline(&mut deadline, now);
            }
        };

        if let Some((_, exp)) = self.toast {
            consider(exp, true);
        }
        if let Some(flash) = self.search_flash.as_ref() {
            consider(flash.until, true);
        }
        if let Some(exp) = self.bar.notifications.iter().map(|n| n.expires_at).min() {
            consider(exp, true);
        }
        if let Some(exp) = self
            .pending_pty_exits
            .values()
            .map(|pending| pending.deadline)
            .min()
        {
            consider(exp, true);
        }
        for pane in self
            .resume_watches
            .iter()
            .filter_map(|id| self.panes.get(id))
        {
            if let Some(exp) = pane
                .resume()
                .lock()
                .ok()
                .and_then(|resume| resume.next_deadline())
            {
                consider(exp, true);
            }
        }

        if self.detection_work_pending(now, clients_attached) {
            consider(self.last_detect_at + DETECTION_INTERVAL, true);
        }
        if self.detection_audit_needed() {
            // Overdue audits must still wake the loop. Dropping a past Instant
            // here would `recv()` forever on a quiet Blocked pane. Cap the wake
            // at the next detection tick so this cannot busy-loop at 1 ms.
            let audit_at = self.last_detection_audit_at + DETECTION_AUDIT_INTERVAL;
            let detect_at = self.last_detect_at + DETECTION_INTERVAL;
            consider(audit_at.max(detect_at), true);
        }
        for status in self.status.values() {
            if status.candidate != status.state {
                consider(
                    status.candidate_since + commit_dwell(status.candidate),
                    true,
                );
            }
            if let Some(report) = status.agent_report.as_ref() {
                consider(report.expires_at, true);
            }
            if let Some(resized) = status.last_resize {
                consider(
                    (resized + RESIZE_GRACE).max(self.last_detect_at + DETECTION_INTERVAL),
                    true,
                );
            }
            if status.state == State::Working {
                consider(status.last_activity + ACTIVITY_WINDOW + QUIET_DWELL, false);
            }
        }

        if !self.output_waits.is_empty() {
            consider(self.last_output_wait_scan + WAIT_RETEST_INTERVAL, true);
            for waiter in self.output_waits.values().flatten() {
                if let Some(exp) = waiter.deadline {
                    consider(exp, true);
                }
            }
        }
        for waiter in self.agent_waits.values().flatten() {
            consider(waiter.deadline, true);
        }
        for start in self.agent_starts.values() {
            consider(start.deadline, true);
        }
        for prompt in self.agent_prompts.values().flatten() {
            consider(prompt.deadline, true);
        }
        if !self.backend_revision_waits.is_empty() {
            consider(self.last_backend_wait_scan + WAIT_RETEST_INTERVAL, true);
            if let Some(exp) = self.next_backend_revision_deadline() {
                consider(exp, true);
            }
        }

        if clients_attached {
            if (self.runtime_cwd_dirty || !self.runtime_cwd_dirty_panes.is_empty())
                && !self.cwd_scan_inflight
            {
                consider(self.last_cwd_at + CWD_SCAN_INTERVAL, true);
            }
            if self.runtime_sessions_dirty && !self.sessions_scan_inflight {
                consider(self.last_sessions_at + SESSION_SCAN_INTERVAL, true);
            }
            if let Some(retry) = self.git_status_retry_at() {
                consider(retry, true);
            }
        }
        let proc_demanded = self.proc_scan_demanded();
        if !self.proc_scan_inflight
            && (proc_demanded || (clients_attached && self.runtime_proc_dirty))
        {
            consider(
                self.last_proc_at + PROC_SCAN_INTERVAL,
                proc_demanded || (clients_attached && self.runtime_proc_dirty),
            );
        }

        if let Some(retry) = self.automation_save_deadline() {
            consider(retry, true);
        }
        if let Some(at_utc) = self
            .automation
            .next_deadline()
            .filter(|_| !self.automation_save_pending())
        {
            let now_unix = crate::automation::unix_now();
            let instant = if at_utc <= now_unix {
                now
            } else {
                now + Duration::from_secs(at_utc - now_unix)
            };
            consider(instant, true);
        }

        deadline
    }

    fn proc_scan_demanded(&self) -> bool {
        self.proc_scan_requested || !self.agent_starts.is_empty() || self.has_live_resume_owners()
    }

    pub(super) fn proc_scan_due(&self, now: Instant, include_runtime_dirty: bool) -> bool {
        !self.proc_scan_inflight
            && (self.proc_scan_demanded() || (include_runtime_dirty && self.runtime_proc_dirty))
            && now.saturating_duration_since(self.last_proc_at) >= PROC_SCAN_INTERVAL
    }

    fn start_proc_scan(&mut self, now: Instant) {
        if self.proc_scan_inflight {
            return;
        }
        let owners = self.resume_owners();
        let foreground = self.resume_foreground();
        if !self.proc_scan_requested
            && self.agent_starts.is_empty()
            && (!self.runtime_clients_attached || !self.runtime_proc_dirty)
        {
            // An idle resume watch needs ancestry only, never every pane's argv.
            self.last_proc_at = now;
            if self
                .io_jobs
                .submit_parallel(self.app_tx.clone(), move |_| {
                    let mut pids: Vec<u32> = owners.iter().map(|owner| owner.2).collect();
                    pids.extend(foreground.iter().filter_map(|job| {
                        match crate::terminal::program_resume::read_foreground_marker(&job.3) {
                            crate::terminal::program_resume::ForegroundMarker::Pid(pid) => {
                                Some(pid)
                            }
                            _ => None,
                        }
                    }));
                    let parents = crate::platform::process_ancestry(&pids);
                    let (owners, foreground) =
                        resume_liveness(parents.as_ref(), &owners, &foreground);
                    Box::new(move |app| {
                        app.proc_scan_inflight = false;
                        app.proc_scan_requested |=
                            std::mem::take(&mut app.proc_scan_demand_inflight);
                        app.proc_scan_requested_panes
                            .extend(std::mem::take(&mut app.proc_scan_demand_panes_inflight));
                        app.apply_resume_liveness(owners, foreground);
                        false
                    })
                })
                .is_ok()
            {
                self.proc_scan_inflight = true;
            }
            return;
        }
        self.runtime_proc_dirty = false;
        self.proc_scan_demand_inflight = self.proc_scan_requested;
        self.proc_scan_requested = false;
        self.proc_scan_demand_panes_inflight
            .extend(std::mem::take(&mut self.proc_scan_requested_panes));
        self.last_proc_at = now;
        self.proc_scan_inflight = true;
        self.note_automation_scan_start();
        let pids: Vec<u32> = self
            .panes
            .values()
            .filter_map(|p| {
                let pid = p.child_pid.load(std::sync::atomic::Ordering::SeqCst);
                (pid != 0).then_some(pid)
            })
            .collect();
        let status_roots = self.program_status_roots();
        let tx = self.app_tx.clone();
        std::thread::spawn(move || {
            let mut parents =
                (!owners.is_empty() || !foreground.is_empty() || !status_roots.is_empty())
                    .then(crate::platform::ProcessParents::new);
            let found = crate::platform::descendant_commands(&pids, parents.as_mut());
            let (resume, foreground) =
                resume_liveness(found.as_ref().and(parents.as_ref()), &owners, &foreground);
            let child_started =
                oldest_child_starts(found.as_ref().and(parents.as_ref()), &status_roots);
            let _ = tx.send(AppEvent::ProcScanned(crate::event::ProcScan {
                commands: found,
                resume,
                foreground,
                child_started,
            }));
        });
    }

    /// Pane roots whose current reports may outlive the program that sent them.
    fn program_status_roots(&self) -> Vec<u32> {
        self.panes
            .iter()
            .filter(|(id, _)| {
                self.status
                    .get(id)
                    .and_then(|status| status.program_status.as_ref())
                    .is_some_and(|store| store.has_current_reports())
            })
            .map(|(_, pane)| pane.child_pid.load(std::sync::atomic::Ordering::SeqCst))
            .filter(|pid| *pid != 0)
            .collect()
    }

    pub(crate) fn request_proc_scan_if_stale(&mut self, id: PaneId) {
        if self.proc_scan_inflight {
            // The snapshot may have captured its pid list before this pane
            // existed. Track the exact pane so a successful-but-older result
            // cannot consume its demand without usable evidence.
            self.proc_scan_demand_inflight = true;
            self.proc_scan_demand_panes_inflight.insert(id);
            self.proc_scan_failure_retries = PROC_SCAN_FAILURE_RETRIES;
            return;
        }
        if !self.runtime_proc_dirty && self.proc_commands.contains_key(&id) {
            return;
        }
        self.proc_scan_requested = true;
        self.proc_scan_requested_panes.insert(id);
        self.proc_scan_failure_retries = PROC_SCAN_FAILURE_RETRIES;
        self.start_proc_scan(Instant::now());
    }

    fn schedule_runtime_scans(&mut self, now: Instant, clients_attached: bool) {
        if !clients_attached {
            if self.proc_scan_due(now, false) {
                self.start_proc_scan(now);
            }
            return;
        }
        // CWD and the owning workspace's branch follow pane activity,
        // throttled to 1s. Quiet panes do not spawn a worker or walk process
        // trees.
        if (self.runtime_cwd_dirty || !self.runtime_cwd_dirty_panes.is_empty())
            && !self.cwd_scan_inflight
            && now.duration_since(self.last_cwd_at) >= CWD_SCAN_INTERVAL
        {
            let full = std::mem::take(&mut self.runtime_cwd_dirty);
            let dirty = std::mem::take(&mut self.runtime_cwd_dirty_panes);
            let (cwd_scope, workspace_scope) = self.cwd_scan_scope(&dirty, full);
            self.last_cwd_at = now;
            self.cwd_scan_inflight = true;
            let include_processes = self.proc_scan_due(now, true);
            if include_processes {
                self.runtime_proc_dirty = false;
                self.proc_scan_demand_inflight = self.proc_scan_requested;
                self.proc_scan_requested = false;
                self.proc_scan_demand_panes_inflight
                    .extend(std::mem::take(&mut self.proc_scan_requested_panes));
                self.last_proc_at = now;
                self.proc_scan_inflight = true;
                self.note_automation_scan_start();
            }
            let panes: Vec<(PaneId, u32)> = self
                .panes
                .iter()
                .filter(|(id, _)| cwd_scope.contains(id))
                .filter_map(|(id, p)| {
                    let pid = p.child_pid.load(std::sync::atomic::Ordering::SeqCst);
                    (pid != 0).then_some((*id, pid))
                })
                .collect();
            let workspaces: Vec<(String, PathBuf)> = self
                .workspaces
                .iter()
                .filter(|ws| workspace_scope.contains(&ws.id))
                .map(|ws| (ws.id.clone(), ws.cwd.clone()))
                .collect();
            // Process identity demand remains fleet-wide. It shares this one
            // OS snapshot without forcing unrelated CWD/Git resolution.
            let process_roots: Vec<u32> = if include_processes {
                self.panes
                    .values()
                    .map(|pane| pane.child_pid.load(std::sync::atomic::Ordering::SeqCst))
                    .filter(|pid| *pid != 0)
                    .collect()
            } else {
                Vec::new()
            };
            let owners = self.resume_owners();
            let foreground = self.resume_foreground();
            let status_roots = self.program_status_roots();
            let tx = self.app_tx.clone();
            std::thread::spawn(move || {
                let pids: Vec<u32> = panes.iter().map(|(_, pid)| *pid).collect();
                let mut parents = (include_processes
                    && (!owners.is_empty() || !foreground.is_empty() || !status_roots.is_empty()))
                .then(crate::platform::ProcessParents::new);
                let (evidence, processes) = crate::platform::scan_pane_runtime_scoped(
                    &pids,
                    include_processes.then_some(process_roots.as_slice()),
                    parents.as_mut(),
                );
                let pane_results: Vec<(PaneId, crate::platform::PaneCwdEvidence)> = panes
                    .into_iter()
                    .zip(evidence)
                    .map(|((id, _), ev)| (id, ev))
                    .collect();
                let branches = workspaces
                    .into_iter()
                    .map(|(id, cwd)| (id, super::git_branch(&cwd)))
                    .collect();
                let _ = tx.send(AppEvent::CwdScanned {
                    panes: pane_results,
                    branches,
                });
                if include_processes {
                    let (resume, foreground) = resume_liveness(
                        processes.as_ref().and(parents.as_ref()),
                        &owners,
                        &foreground,
                    );
                    let child_started = oldest_child_starts(
                        processes.as_ref().and(parents.as_ref()),
                        &status_roots,
                    );
                    let _ = tx.send(AppEvent::ProcScanned(crate::event::ProcScan {
                        commands: processes,
                        resume,
                        foreground,
                        child_started,
                    }));
                }
            });
            // Keep the FILES dock rooted at the active node and its open dirs
            // read (docs/38). Off-loop: this only schedules reads, never blocks.
            self.ensure_file_tree();
            // Live-refresh open file views whose file changed on disk (FILE-5).
            self.ensure_file_views();
        }
        // Resumable-session disk scans run on attach/demand, not a 4s walk.
        if self.runtime_sessions_dirty
            && !self.sessions_scan_inflight
            && now.duration_since(self.last_sessions_at) >= SESSION_SCAN_INTERVAL
        {
            self.runtime_sessions_dirty = false;
            self.last_sessions_at = now;
            self.sessions_scan_inflight = true;
            let tx = self.app_tx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(AppEvent::SessionsScanned(crate::agent::recent_sessions(12)));
            });
        }
        // Process scans are triggered by attached PTY activity or by a bounded
        // identity demand (API inspection, launch readiness, or absence confirmation).
        if self.proc_scan_due(now, true) {
            self.start_proc_scan(now);
        }
    }

    /// Recompute every pane's agent state. Cheap; called when the loop wakes.
    /// Returns whether anything the sidebar shows changed, so the loop repaints a
    /// silent agent's Working→Done transition even when no other event fires.
    pub fn detect_tick(&mut self, now: Instant) -> bool {
        self.detect_tick_with(now, true)
    }

    pub(crate) fn detect_tick_with(&mut self, now: Instant, clients_attached: bool) -> bool {
        self.runtime_clients_attached = clients_attached;
        let exited = self.tick_pty_exits(now);
        let _resume_expired = self.tick_program_resume(now);
        let repaired_location = self.repair_active_location() || exited;
        self.schedule_config_save(now);
        self.schedule_automation_save(now);
        // No node open (docs/43 §3.3 — the session was closed). Closing the last
        // node also closed every pane, so there is nothing to classify, and
        // `layout()` below would index an empty `workspaces`. The server keeps
        // ticking here with no clients attached, so this is a live path, not a
        // theoretical one.
        let has_active_workspace =
            !self.workspaces.is_empty() && !self.workspaces[self.active_ws].tabs.is_empty();
        let repaired_location = if has_active_workspace {
            let repaired_location = self.follow_active_file_root() || repaired_location;
            self.schedule_runtime_scans(now, clients_attached);
            if clients_attached {
                self.retry_pending_git_status(now);
            }
            repaired_location
        } else {
            repaired_location
        };
        // Mission Control usage is demand-driven. Opening/focusing the dashboard,
        // changing scope, or pressing/clicking refresh queues one worker scan;
        // merely retaining a hidden mission tab performs no usage IO.
        self.sync_mission_usage_visibility();
        if self.mission_usage_requested.is_some() && self.mission_usage_inflight.is_none() {
            let request = self
                .mission_usage_requested
                .take()
                .expect("usage request checked above");
            self.mission_usage_requested = self.mission_usage_queued.pop_front();
            self.mission_usage_inflight = Some(request.clone());
            let workspace = self.mission_usage_workspace(&request);
            let targets = self.mission_usage_targets_for(request.scope, workspace);
            let scanned = targets.keys().cloned().collect::<Vec<_>>();
            let overrides = self.config.mission_pricing.clone();
            // Previous results let an explicit refresh reuse unchanged transcripts:
            // one stat per idle session, with no read or parse.
            let prev_usage = self.agent_usage.clone();
            let prev_mtimes = self.usage_mtimes.clone();
            let report_owned = self.reported_usage.keys().cloned().collect::<Vec<_>>();
            let excluded = report_owned
                .iter()
                .cloned()
                .collect::<std::collections::HashSet<_>>();
            let tx = self.app_tx.clone();
            std::thread::spawn(move || {
                let mut usage = std::collections::HashMap::new();
                let mut mtimes = std::collections::HashMap::new();
                for (key, cwd) in targets {
                    if excluded.contains(&key) {
                        continue;
                    }
                    let mtime = crate::agent::session_mtime(&key.agent, &cwd, &key.session_id);
                    if let Some(mt) = mtime {
                        mtimes.insert(key.clone(), mt);
                    }
                    // Unchanged since last scan → reuse the cached figures (one
                    // `stat`, no read/parse).
                    if mtime.is_some() && prev_mtimes.get(&key) == mtime.as_ref() {
                        if let Some(u) = prev_usage.get(&key) {
                            usage.insert(key, u.clone());
                            continue;
                        }
                    }
                    if let Some(mut u) =
                        crate::agent::session_usage(&key.agent, &cwd, &key.session_id)
                    {
                        // Re-price with any user overrides (MC-5); empty ⇒ unchanged.
                        if !overrides.is_empty() {
                            u.cost = crate::mission::estimate_cost_with(
                                &u.model,
                                u.tokens_in,
                                u.tokens_out,
                                u.cache,
                                &overrides,
                            );
                        }
                        usage.insert(key, u);
                    }
                }
                let _ = tx.send(AppEvent::UsageScanned {
                    request,
                    scanned,
                    usage,
                    mtimes,
                    report_owned,
                });
            });
        }
        if !has_active_workspace {
            return repaired_location;
        }
        // The per-pane classification below locks each pane's VT engine + scans its
        // grid; agent state (blocked/working/done) is human-paced, so ~100ms is
        // plenty — running it at the render frame rate (up to 60fps) just burns CPU.
        if now.duration_since(self.last_detect_at) < DETECTION_INTERVAL {
            return repaired_location;
        }
        self.last_detect_at = now;
        let focus = self.layout().focus;
        self.detection_dirty
            .retain(|id| self.panes.contains_key(id));
        let full_audit = self.detection_audit_needed()
            && now.duration_since(self.last_detection_audit_at) >= DETECTION_AUDIT_INTERVAL;
        if full_audit {
            self.last_detection_audit_at = now;
            self.detection_full_fleet_audits = self.detection_full_fleet_audits.saturating_add(1);
        }
        let ids: Vec<PaneId> = self
            .panes
            .keys()
            .copied()
            .filter(|id| {
                full_audit
                    || self.detection_dirty.contains(id)
                    || self.status.get(id).is_some_and(|status| {
                        status.force_detect
                            || status.candidate != status.state
                            || (clients_attached
                                && *id == focus
                                && self.program_status_has_authority(*id)
                                && status
                                    .program_status
                                    .as_ref()
                                    .is_some_and(|store| store.has_unread_done()))
                            || status.agent_report.is_some()
                            || status.last_resize.is_some_and(|t| now >= t + RESIZE_GRACE)
                            || (status.state == State::Working
                                && now.saturating_duration_since(status.last_activity)
                                    < ACTIVITY_WINDOW + QUIET_DWELL)
                    })
            })
            .collect();
        let mut changes: Vec<(PaneId, State, String)> = Vec::new();
        // Panes that just finished a working stretch (Working → Idle/Done) — the
        // selected completion cue fires whether or not the pane is focused.
        let mut finished: Vec<PaneId> = Vec::new();
        // A newly-detected resumable agent means there's a session worth saving;
        // flag a snapshot so it's captured even if we later crash (no clean exit).
        let mut agent_appeared = false;
        // Identity changes alter which rows the AGENTS sidebar shows even when
        // the state remains Idle. Keep this separate from `agent_appeared`:
        // non-resumable agents still need a repaint, but not a persisted session.
        let mut visible_identity_changed = false;
        // OSC title changes can alter tab labels even when their pane is not in
        // the active tab. Hidden PTY bytes do not schedule presentation, so the
        // detector must explicitly surface this metadata-only invalidation.
        let mut presentation_metadata_changed = false;
        let mut title_check_panes: Vec<PaneId> = Vec::new();
        let mut expired_reports: Vec<(PaneId, String)> = Vec::new();
        for id in ids {
            self.detection_panes_considered = self.detection_panes_considered.saturating_add(1);
            let audit_only = full_audit
                && !self.detection_dirty.contains(&id)
                && self.status.get(&id).is_none_or(|status| {
                    !status.force_detect
                        && status.candidate == status.state
                        && status.state != State::Working
                        && status.agent_report.is_none()
                        && status
                            .program_status
                            .as_ref()
                            .is_none_or(|store| store.is_empty())
                });
            self.detection_dirty.remove(&id);
            let Some(pane) = self.panes.get(&id) else {
                continue;
            };
            let mut program_status_changed_this_pane = false;
            if let Some(status) = self.status.get_mut(&id) {
                program_status_changed_this_pane =
                    std::mem::take(&mut status.program_status_presentation_changed);
                presentation_metadata_changed |= program_status_changed_this_pane;
                if status
                    .agent_report
                    .as_ref()
                    .is_some_and(|report| now >= report.expires_at)
                {
                    if let Some(report) = status.agent_report.take() {
                        expired_reports.push((id, report.source));
                    }
                    status.force_detect = true;
                }
            }
            let report = self
                .status
                .get(&id)
                .and_then(|status| status.agent_report.clone());
            let program_status_authority = self.program_status_has_authority(id);
            let mut done_acknowledged = false;
            if clients_attached && id == focus && report.is_none() && program_status_authority {
                if let Some(store) = self
                    .status
                    .get_mut(&id)
                    .and_then(|status| status.program_status.as_mut())
                {
                    done_acknowledged = store.acknowledge_done();
                }
            }
            presentation_metadata_changed |= done_acknowledged;
            let program_status = self
                .status
                .get(&id)
                .and_then(|status| status.program_status.as_ref())
                .filter(|_| program_status_authority)
                .and_then(|store| store.effective_projection())
                .map(|(state, app, message)| {
                    (state, app.map(str::to_string), message.map(str::to_string))
                });
            let program_message = program_status
                .as_ref()
                .and_then(|(_, _, message)| message.as_deref())
                .map(crate::terminal::program_status::display_message);
            let known_agent = self
                .status
                .get(&id)
                .map(|status| {
                    if self.manifests.is_agent(&status.agent) {
                        status.agent.clone()
                    } else {
                        status
                            .agent_session
                            .as_ref()
                            .map(|session| session.agent.clone())
                            .unwrap_or_default()
                    }
                })
                .unwrap_or_default();
            let running_for_detection = self.running_for_detection(id);
            let detection_rows =
                detect::screen_rows(&known_agent, running_for_detection, &self.manifests);
            let non_empty_rows = detect::screen_uses_non_empty_rows(
                &known_agent,
                running_for_detection,
                &self.manifests,
            );
            let probe_arc_studio = running_for_detection.is_empty();
            let composer_agent = if detect::prompt_requires_positive_evidence(&known_agent) {
                Some(known_agent.as_str())
            } else if self
                .manifests
                .process_has_agent(running_for_detection, "codex")
            {
                Some("codex")
            } else if self
                .manifests
                .process_has_agent(running_for_detection, "claude")
            {
                Some("claude")
            } else {
                None
            };
            let (last_generation, force_detect, claude_semantic_ready) = self
                .status
                .get(&id)
                .map(|s| {
                    (
                        s.last_detect_generation,
                        s.force_detect,
                        s.claude_prompt_semantic_ready,
                    )
                })
                .unwrap_or((None, true, false));
            let inspected = if report.is_some() {
                // An explicit lease is the state authority. Keep the cached
                // screen untouched and avoid a needless VT lock/extraction.
                None
            } else {
                match pane.engine.lock() {
                    Ok(engine) => {
                        let generation = engine.output_generation();
                        if force_detect || last_generation != Some(generation) {
                            let text =
                                if program_status.is_some() && !running_for_detection.is_empty() {
                                    // A successful process scan already proves identity;
                                    // OSC state needs no title/screen manifest inputs.
                                    String::new()
                                } else {
                                    detect::screen_text_for_detection(
                                        &*engine,
                                        detection_rows,
                                        non_empty_rows,
                                        probe_arc_studio,
                                    )
                                };
                            let composer_ready = composer_agent.and_then(|agent| {
                                detect::live_composer_ready(agent, &*engine, claude_semantic_ready)
                            });
                            Some((
                                generation,
                                engine.title().map(Arc::<str>::from),
                                Arc::<str>::from(text),
                                composer_ready,
                            ))
                        } else {
                            None
                        }
                    }
                    Err(_) => None,
                }
            };
            let inspected_composer_ready = inspected
                .as_ref()
                .and_then(|(_, _, _, composer_ready)| *composer_ready);
            if let Some(s) = self.status.get_mut(&id) {
                if let Some((generation, title, bottom, composer_ready)) = inspected {
                    if audit_only {
                        self.detection_audit_recoveries =
                            self.detection_audit_recoveries.saturating_add(1);
                    }
                    s.last_detect_generation = Some(generation);
                    presentation_metadata_changed |= s.detected_title != title;
                    s.detected_title = title;
                    s.detected_bottom = bottom;
                    s.detected_composer_ready = composer_ready;
                    s.force_detect = false;
                    self.detection_extractions = self.detection_extractions.saturating_add(1);
                } else {
                    self.detection_skips = self.detection_skips.saturating_add(1);
                }
            }
            let (title, bottom, detected_composer_ready) = self
                .status
                .get(&id)
                .map(|s| {
                    (
                        s.detected_title.clone(),
                        s.detected_bottom.clone(),
                        s.detected_composer_ready,
                    )
                })
                .unwrap_or_else(|| (None, Arc::from(""), None));
            let base = pane.command.as_str();
            let recent = self
                .status
                .get(&id)
                .map(|s| now.duration_since(s.last_activity) < ACTIVITY_WINDOW)
                .unwrap_or(false);
            // The user typed into this pane within the same window, so its recent
            // output is likely keystroke echo, not the agent generating.
            let recent_input = self
                .status
                .get(&id)
                .map(|s| now.duration_since(s.last_input) < ACTIVITY_WINDOW)
                .unwrap_or(false);
            // What this pane is already known to be: the last resolved agent, or
            // the one a hook/disk-discovery bound to it. Keeps identity stable
            // across frames where the agent's UI doesn't show its own name.
            let known = known_agent.as_str();
            // Ground truth for identity, when the last scan could see this pane.
            let running = self.running_for_detection(id);
            let det = match report.as_ref() {
                Some(report) => detect::Detection {
                    state: report.state,
                    agent: report.agent.clone(),
                    prompt_evidence: if report.state == State::Blocked {
                        detect::PromptEvidence::Blocked
                    } else {
                        detect::PromptEvidence::Unknown
                    },
                    identity_source: "integration_report",
                    state_source: "integration_report",
                    rule_priority: None,
                    rule_region: None,
                },
                None if program_status.is_some() => {
                    let (state, _app, _message) = program_status.as_ref().expect("checked above");
                    // OSC owns state, not identity or prompt readiness. Do not
                    // evaluate the legacy state rules just to discard them.
                    let (agent, identity_source) = detect::identity(
                        title.as_deref(),
                        &bottom,
                        base,
                        known,
                        running,
                        &self.manifests,
                    );
                    detect::Detection {
                        state: *state,
                        agent,
                        prompt_evidence: if *state == State::Blocked {
                            detect::PromptEvidence::Blocked
                        } else {
                            detect::PromptEvidence::Unknown
                        },
                        identity_source,
                        state_source: "program_status",
                        rule_priority: None,
                        rule_region: None,
                    }
                }
                None => detect::classify_with_composer(
                    title.as_deref(),
                    &bottom,
                    recent,
                    recent_input,
                    base,
                    known,
                    running,
                    &self.manifests,
                    // Only Claude's own probe can vouch for Claude's screen.
                    composer_agent
                        .filter(|agent| agent.eq_ignore_ascii_case("claude"))
                        .and(detected_composer_ready),
                ),
            };

            let process_has_known_agent = self.manifests.agent_in_processes(running).is_some();

            if let Some(s) = self.status.get_mut(&id) {
                if program_status.is_some()
                    && det.identity_source == "process_tree"
                    && self.manifests.is_agent(&det.agent)
                    && s.program_status_agent.is_none()
                {
                    s.program_status_agent = Some(det.agent.clone());
                }
                s.identity_source = det.identity_source;
                s.state_source = det.state_source;
                s.rule_priority = det.rule_priority;
                s.rule_region = det.rule_region;
                let program_authority = report.is_none() && program_status.is_some();
                if program_authority {
                    // No screen interpretation of protocol msg, even when the
                    // message is absent or changes without a state transition.
                    let hint = (det.state == State::Blocked)
                        .then(|| program_message.clone())
                        .flatten();
                    presentation_metadata_changed |= s.blocked_hint != hint;
                    s.blocked_hint = hint;
                    s.done = false;
                }
                let focused = id == focus;
                if focused {
                    s.seen = true;
                    s.done = false;
                    // Looking at the pane re-arms its bell for the next event.
                    s.notify_armed = true;
                }
                // Freeze the published state briefly after a resize: switching to a
                // tab whose panes have a different geometry repaints the agent, and
                // during that reflow-then-repaint a stale spinner/hint line can
                // surface in the detection region for a tick or two. Committing it
                // would flip an idle agent to "working" for the whole ~2.5s Idle
                // dwell. The pane keeps whatever state it already had until the
                // grid settles (docs/07).
                if report.is_none()
                    && !program_authority
                    && s.last_resize
                        .is_some_and(|t| now.duration_since(t) < RESIZE_GRACE)
                {
                    s.prompt_evidence = if det.prompt_evidence == detect::PromptEvidence::Blocked {
                        detect::PromptEvidence::Blocked
                    } else {
                        detect::PromptEvidence::Unknown
                    };
                    let authority_changed = s.program_status_authority != program_status_authority;
                    s.program_status_authority = program_status_authority;
                    presentation_metadata_changed |= authority_changed;
                    if program_status_changed_this_pane || done_acknowledged || authority_changed {
                        title_check_panes.push(id);
                    }
                    continue;
                }
                s.last_resize = None;
                // The done-latch and working history track the *raw* reading.
                if !program_authority && s.prev_working && det.state == State::Idle && !focused {
                    s.done = true;
                }
                s.prev_working = det.state == State::Working;
                // The screen-scraped name wins only when it's a *known* agent. If
                // the banner text doesn't currently show one (so classify fell back
                // to the bare shell name), don't downgrade a pane that already has a
                // resolved agent_session: keep its disk/hook identity so the brand
                // shown to UI and API consumers stays stable across an agent's
                // quiet moments (Claude showing "Opus 4.8" but not "claude", etc.).
                let detected = if self.manifests.is_agent(&det.agent) {
                    det.agent
                } else {
                    match &s.agent_session {
                        Some(sess) if self.manifests.is_agent(&sess.agent) => sess.agent.clone(),
                        _ => det.agent,
                    }
                };
                let was_visible_agent = self.manifests.is_agent(&s.agent)
                    || s.agent_session.is_some()
                    || s.agent_report.is_some()
                    || s.program_status
                        .as_ref()
                        .is_some_and(|store| !store.is_empty());
                let agent_changed = s.agent != detected;
                let is_visible_agent = self.manifests.is_agent(&detected)
                    || s.agent_session.is_some()
                    || s.agent_report.is_some()
                    || s.program_status
                        .as_ref()
                        .is_some_and(|store| !store.is_empty());
                s.agent = detected;
                if agent_changed && !s.agent.eq_ignore_ascii_case("claude") {
                    s.claude_prompt_semantic_ready = false;
                }
                let composer_ready = composer_agent
                    .filter(|agent| agent.eq_ignore_ascii_case(&s.agent))
                    .and(inspected_composer_ready);
                s.prompt_evidence = if det.prompt_evidence == detect::PromptEvidence::Blocked {
                    detect::PromptEvidence::Blocked
                } else if detect::prompt_requires_positive_evidence(&s.agent) {
                    match composer_ready {
                        Some(true) => detect::PromptEvidence::Ready,
                        Some(false) => detect::PromptEvidence::Unknown,
                        None if agent_changed => {
                            s.force_detect = true;
                            detect::PromptEvidence::Unknown
                        }
                        None => s.prompt_evidence,
                    }
                } else {
                    det.prompt_evidence
                };
                if agent_changed {
                    log_agent_identity(id, &s.agent, s.identity_source);
                    visible_identity_changed |= was_visible_agent || is_visible_agent;
                    if crate::agent::is_resumable(&s.agent) {
                        agent_appeared = true;
                    }
                }
                let authority_after = s.program_status.as_ref().is_some_and(|store| {
                    store.has_current_reports()
                        || (!self.manifests.is_agent(&s.agent)
                            && s.agent_session.is_none()
                            && !process_has_known_agent)
                });
                let authority_changed = s.program_status_authority != authority_after;
                s.program_status_authority = authority_after;
                presentation_metadata_changed |= authority_changed;
                if agent_changed
                    || program_status_changed_this_pane
                    || done_acknowledged
                    || authority_changed
                {
                    title_check_panes.push(id);
                }
                // The state the raw reading wants right now.
                let desired = if !program_authority && s.done && det.state == State::Idle {
                    State::Done
                } else {
                    det.state
                };
                // Debounce with asymmetric hysteresis: a fresh `desired` only
                // becomes the published `state` once it has held for its dwell.
                // Active states (Working/Blocked) commit instantly so the sidebar
                // stays responsive; falling back to Idle/Done needs a sustained
                // quiet period (`QUIET_DWELL`), so the pauses within one agent turn
                // don't flap the status or spam events/notifications.
                if desired != s.candidate {
                    s.candidate = desired;
                    s.candidate_since = now;
                }
                let dwell = if report.is_some() {
                    Duration::ZERO
                } else {
                    commit_dwell(desired)
                };
                let state_committed =
                    s.state != desired && now.duration_since(s.candidate_since) >= dwell;
                if state_committed {
                    let was_working = s.state == State::Working;
                    let previous = s.state;
                    s.state = desired;
                    log_agent_state(id, &s.agent, previous, desired);
                    // Snapshot what a blocked agent is waiting on **once**, at the
                    // moment it enters Blocked (not every tick), for Mission
                    // Control's "why blocked / answer inline" (docs/54); cleared
                    // when it leaves. No per-tick string allocation.
                    s.blocked_hint = if desired != State::Blocked {
                        None
                    } else if program_authority {
                        program_message.clone()
                    } else if let Some(report) = report.as_ref() {
                        report.message.clone()
                    } else {
                        blocking_hint(&bottom)
                    };
                    changes.push((id, s.state, s.agent.clone()));
                    if !program_authority
                        && was_working
                        && matches!(desired, State::Idle | State::Done)
                    {
                        finished.push(id);
                    }
                }
                // Consume visible results even when focus acknowledgment leaves
                // the published state unchanged. Only a committed transition
                // earns a completion cue; old results must not chime later.
                if program_authority
                    && s.state == desired
                    && matches!(desired, State::Idle | State::Done)
                {
                    if let Some(sequence) = s
                        .program_status
                        .as_ref()
                        .and_then(|store| store.visible_result_sequence())
                    {
                        if sequence > s.program_status_completed_through {
                            s.program_status_completed_through = sequence;
                            if state_committed {
                                finished.push(id);
                            }
                        }
                    }
                }
            }
        }
        for id in title_check_panes {
            // A queued status wake may now find its snapshot already consumed.
            let title_changed = self.publish_agent_session_title_if_changed(id);
            presentation_metadata_changed |= self.config.layout.agent_title && title_changed;
        }
        if agent_appeared {
            self.session_dirty = true;
        }
        // A state transition needs presentation only when that state has a
        // rendered consumer: a visible pane, a live AGENTS/Mission row, or an
        // orchestration board. Quiet shells in inactive tabs still publish API
        // events below, but no longer force a known-no-change full projection.
        let state_presentation_changed = changes.iter().any(|(id, _, agent)| {
            self.pane_is_visible(*id)
                || self.manifests.is_agent(agent)
                || self.status.get(id).is_some_and(|status| {
                    status.agent_session.is_some()
                        || status.agent_report.is_some()
                        || status
                            .program_status
                            .as_ref()
                            .is_some_and(|store| !store.is_empty())
                })
                || self.active_is_orch()
                || self.active_is_mission()
        });
        // State and visible identity transitions both change the sidebar. Session
        // persistence remains limited to resumable agents via `agent_appeared`.
        let changed =
            state_presentation_changed || visible_identity_changed || presentation_metadata_changed;
        let (sound_done, sound_blocked) = {
            let n = &self.config.notifications;
            (n.sound_on_done, n.sound_on_blocked)
        };
        for (id, st, agent) in changes {
            // Publishes to subscribers and fires any module `[[events]]` hooks.
            // Carry the pane's cwd + its node's label/branch so API consumers can
            // label the row without a second call.
            // `project` is the **node label**, matching `agent.list` exactly — a
            // consumer that patches rows from both must not see the name change
            // shape (it used to be the cwd basename here, so renaming a node made
            // the label alternate between the two).
            let cwd = self
                .panes
                .get(&id)
                .map(|p| p.cwd.to_string_lossy().to_string())
                .unwrap_or_default();
            let (project, branch) = self
                .workspace_of_pane(id)
                .map(|ws| (ws.name.clone(), ws.branch.clone()))
                .unwrap_or_default();
            self.emit_event(
                "pane.agent_status_changed",
                json!({
                    "pane": id.0.to_string(), "status": state_str(st), "agent": agent,
                    "cwd": cwd, "project": project, "branch": branch,
                    "authority":self.status.get(&id).map(|status| status.identity_source),
                    "state_source":self.status.get(&id).map(|status| status.state_source),
                }),
            );
            let blocked_hint = self
                .status
                .get(&id)
                .and_then(|status| status.blocked_hint.clone());
            self.sync_automation_pane_state(id, st, blocked_hint);
            self.wake_active_agent_automations(id);
            self.check_agent_waits(id);
            // Optional sound cues (off by default). A plain shell going
            // quiet or blocking is not an agent, so it stays silent either way.
            let is_agent_pane = self.manifests.is_agent(&agent)
                || self.status.get(&id).is_some_and(|s| {
                    s.agent_session.is_some()
                        || s.agent_report.is_some()
                        || s.program_status
                            .as_ref()
                            .is_some_and(|store| !store.is_empty())
                });
            // *Done*: one chime per real finish of a working stretch — the
            // debounce already absorbs mid-turn pauses, and it rings whether or
            // not the pane is focused (that's the point: you looked away).
            if sound_done && is_agent_pane && finished.contains(&id) {
                self.queue_sound(crate::sound::SoundCue::Done);
            }
            // *Blocked*: a distinct attention cue, armed per pane — a prompt that
            // flaps while you ignore it rings once, and focusing the pane
            // re-arms it for the next prompt.
            let armed = self.status.get(&id).is_some_and(|s| s.notify_armed);
            if sound_blocked && is_agent_pane && st == State::Blocked && armed {
                self.queue_sound(crate::sound::SoundCue::Blocked);
                if let Some(s) = self.status.get_mut(&id) {
                    s.notify_armed = false;
                }
            }
        }
        for (id, source) in expired_reports {
            self.emit_event(
                "agent.authority_released",
                json!({"pane":id.0.to_string(), "source":source, "reason":"expired"}),
            );
        }
        repaired_location || changed
    }
}

pub(in crate::app::dispatch) fn log_agent_identity(id: PaneId, agent: &str, source: &str) {
    let authority = match source {
        "integration_report" => crate::logging::Authority::Hook,
        source if source.contains("process") => crate::logging::Authority::Process,
        "command_fallback" => crate::logging::Authority::None,
        _ => crate::logging::Authority::Text,
    };
    let mut fields = [crate::logging::Field::IdOmitted(false); 4];
    fields[0] = crate::logging::Field::PaneId(u64::from(id.0));
    fields[1] = crate::logging::Field::Authority(authority);
    let count = if let Some(agent) = crate::logging::SafeId::new(agent) {
        fields[2] = crate::logging::Field::Agent(agent);
        3
    } else {
        fields[2] = crate::logging::Field::IdOmitted(true);
        3
    };
    crate::logging::event(crate::logging::EventKind::AgentIdentity, &fields[..count]);
}

pub(in crate::app::dispatch) fn log_agent_state(id: PaneId, agent: &str, from: State, to: State) {
    fn map(state: State) -> crate::logging::AgentState {
        match state {
            State::Blocked => crate::logging::AgentState::Blocked,
            State::Working => crate::logging::AgentState::Working,
            State::Done => crate::logging::AgentState::Done,
            State::Idle | State::Unknown => crate::logging::AgentState::Idle,
        }
    }

    let mut fields = [crate::logging::Field::IdOmitted(false); 5];
    fields[0] = crate::logging::Field::PaneId(u64::from(id.0));
    fields[1] = crate::logging::Field::FromState(map(from));
    fields[2] = crate::logging::Field::AgentState(map(to));
    let count = if let Some(agent) = crate::logging::SafeId::new(agent) {
        fields[3] = crate::logging::Field::Agent(agent);
        4
    } else {
        fields[3] = crate::logging::Field::IdOmitted(true);
        4
    };
    crate::logging::event(crate::logging::EventKind::AgentState, &fields[..count]);
}

pub(in crate::app::dispatch) fn log_agent_authority(
    id: PaneId,
    agent: &str,
    outcome: crate::logging::Outcome,
) {
    let mut fields = [crate::logging::Field::IdOmitted(false); 5];
    fields[0] = crate::logging::Field::PaneId(u64::from(id.0));
    fields[1] = crate::logging::Field::Authority(crate::logging::Authority::Hook);
    fields[2] = crate::logging::Field::Outcome(outcome);
    let count = if let Some(agent) = crate::logging::SafeId::new(agent) {
        fields[3] = crate::logging::Field::Agent(agent);
        4
    } else {
        fields[3] = crate::logging::Field::IdOmitted(true);
        4
    };
    crate::logging::event(crate::logging::EventKind::AgentAuthority, &fields[..count]);
}

#[cfg(test)]
mod foreground_liveness_tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn marker_tracks_launcher_startup_and_exit_independently_of_other_children() {
        let dir = std::env::temp_dir().join(format!(
            "luvus-fg-live-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("resume.live");
        let root = std::process::id();
        let root_start = crate::platform::process_start_marker(root).expect("self start marker");

        // 1. Slow startup (e.g. shell waiting in built-in `read`): marker is
        //    present and empty, and the shell has NO children yet -> still alive.
        crate::platform::create_private_file(&marker).unwrap();
        let empty_parents = HashMap::new();
        assert_eq!(
            foreground_still_running(&empty_parents, root, &root_start, &marker),
            Some(true),
            "empty marker must preserve hint during childless shell startup"
        );

        // 2. Launcher started and wrote its pid (a child of root): alive.
        let launcher_pid = root.saturating_add(1000).max(2);
        let bg_pid = root.saturating_add(2000).max(3);
        let mut parents = HashMap::new();
        parents.insert(launcher_pid, root);
        parents.insert(bg_pid, root);
        std::fs::write(&marker, format!("{launcher_pid}\n")).unwrap();
        assert_eq!(
            foreground_still_running(&parents, root, &root_start, &marker),
            Some(true)
        );

        // 3. Launcher exited cleanly (removed marker), while an unrelated
        //    background child from the user's profile is still running: gone.
        std::fs::remove_file(&marker).unwrap();
        assert_eq!(
            foreground_still_running(&parents, root, &root_start, &marker),
            Some(false),
            "unrelated background child must not keep hint alive after launcher exits"
        );

        // 4. Launcher hard-killed (marker lingers with stale pid no longer in
        //    root's descendants): one confirmed miss, not an unreadable marker.
        crate::platform::create_private_file(&marker).unwrap();
        std::fs::write(&marker, format!("{launcher_pid}\n")).unwrap();
        parents.remove(&launcher_pid);
        assert_eq!(
            foreground_still_running(&parents, root, &root_start, &marker),
            Some(false),
            "dead launcher pid must not keep hint alive"
        );

        // 5. An unreadable marker is not a confirmed exit.
        std::fs::remove_file(&marker).unwrap();
        std::fs::create_dir(&marker).unwrap();
        assert_eq!(
            foreground_still_running(&parents, root, &root_start, &marker),
            None
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_owner_ancestry_is_not_limited_by_sibling_count() {
        let mut parents: HashMap<_, _> = (100..=164).map(|pid| (pid, 42)).collect();
        assert_eq!(ancestry_reaches(&parents, 42, 164), Some(true));
        parents.insert(164, 43);
        assert_eq!(ancestry_reaches(&parents, 42, 164), None);
        parents.insert(43, 1);
        assert_eq!(ancestry_reaches(&parents, 42, 164), Some(false));
        parents.insert(43, 164);
        assert_eq!(ancestry_reaches(&parents, 42, 164), None);
    }

    #[test]
    fn no_resume_watches_do_not_need_a_parent_snapshot() {
        let (owners, foreground) = resume_liveness(None, &[], &[]);
        assert!(owners.is_empty());
        assert!(foreground.is_empty());
    }
}
