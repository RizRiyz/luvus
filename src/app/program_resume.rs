//! App-side OSC 7577 observation and ordered session saves.
use super::*;
use crate::terminal::program_resume::{ProcessIdentity, Report, ReportAction};

#[cfg(test)]
mod tests;

pub(super) const RESUME_CLOSE_PENDING: &str = "resume_close_pending";

fn send_resume_close_reply(request: crate::ipc::api::ApiRequest, closed: bool, revision: u64) {
    let body = if request.method.starts_with("terminal.backend.") {
        if closed {
            json!({"id":request.id,"result":{
                "type":"terminal_backend_action","state":"succeeded","dispatch":"executed"
            }})
            .to_string()
        } else {
            crate::terminal::backend::BackendError::mutation(
                "close_failed",
                "could not durably forget the resumed program",
                crate::terminal::backend::DispatchEvidence::Rejected,
            )
            .envelope(&request.id)
        }
    } else if closed {
        json!({"id":request.id,"result":{"type":"ok","revision":revision}}).to_string()
    } else {
        json!({"id":request.id,"error":{
            "code":"persist_failed",
            "message":"could not durably forget the resumed program"
        }})
        .to_string()
    };
    let _ = request.reply.send(body);
}

type Observed = (Report, Option<(ProcessIdentity, u16)>);

pub(super) enum ResumeJob {
    Deferred,
    Observing,
    // Do not observe a newer batch until this clear is durable. Keep the
    // original identities even if the reporting processes have since exited.
    Clear {
        epoch: u64,
        root: u32,
        start: String,
        reports: Vec<Observed>,
        /// When the clear was accepted. The save can outlast the acceptance
        /// window, and the old command must not return because of that.
        accepted_at: u64,
    },
}

pub(super) struct ResumeSave {
    panes: Vec<PaneId>,
    action: CloseAction,
    pub(super) reply: Option<ApiRequest>,
}

pub(super) enum CloseAction {
    Pane(PaneId),
    Tab(String, String),
    Workspace {
        id: String,
        suppress_reopen: bool,
        start: Option<Sender<()>>,
    },
    RemoveWorktree(PathBuf, crate::platform::DirectoryIdentity),
}

impl App {
    // Save the post-close layout before replying. A worktree removal still
    // needs Git/provider confirmation, so only retire its restart hints.
    pub(crate) fn closing_panes(&self) -> HashSet<PaneId> {
        self.resume_saves
            .iter()
            .filter(|save| !matches!(save.action, CloseAction::RemoveWorktree(..)))
            .flat_map(|save| save.panes.iter().copied())
            .collect()
    }

    /// End a removal's hold. Saves during the wait left these hints out and
    /// may have consumed a pending save request, so a pane that survived a
    /// failed removal needs a fresh save to put its restart command back.
    pub(super) fn release_resume_removal_hold(&mut self) {
        let held = std::mem::take(&mut self.resume_removal_hold);
        if held.iter().any(|id| self.panes.contains_key(id)) {
            self.session_dirty = true;
        }
    }

    pub(crate) fn omit_resume_hint(&self, id: PaneId) -> bool {
        self.resume_retirement_waiting(id)
            || self.resume_removal_hold.contains(&id)
            || self.resume_jobs.contains_key(&id)
    }

    pub(super) fn resume_retirement_waiting(&self, id: PaneId) -> bool {
        self.resume_saves
            .iter()
            .any(|save| save.panes.contains(&id))
    }

    // Only the serial session writer can publish snapshots. Each acknowledgement
    // covers exactly the prefix and clears captured before that write started.
    pub(super) fn pending_clears(&self) -> Vec<PaneId> {
        self.resume_jobs
            .iter()
            .filter_map(|(&id, job)| matches!(job, ResumeJob::Clear { .. }).then_some(id))
            .collect()
    }

    pub(super) fn finish_resume_saves(&mut self, count: usize, clears: Vec<PaneId>, saved: bool) {
        let actions: Vec<_> = self.resume_saves.drain(..count).collect();
        for save in actions {
            let ok = saved
                && save
                    .panes
                    .iter()
                    .all(|id| self.mark_hint_saved_without(*id));
            if ok {
                if let CloseAction::RemoveWorktree(path, identity) = &save.action {
                    if crate::platform::directory_identity(path) == Some(*identity) {
                        if let Some(mut request) = save.reply {
                            // The revision was checked when the removal was
                            // accepted. Events during the save must not reject
                            // it after its restart commands are gone.
                            if let Some(params) = request.params.as_object_mut() {
                                params.remove("if_revision");
                            }
                            // A provider removal finishes later. Keep the
                            // retired hints out of every save until it does.
                            self.resume_removal_hold.extend(save.panes.iter().copied());
                            self.handle_api_request(request);
                            if !self.worktree_provider_inflight {
                                self.release_resume_removal_hold();
                            }
                            continue;
                        }
                    }
                } else {
                    self.commit_close(save.action, &save.panes);
                    if let Some(reply) = save.reply {
                        let revision = crate::ipc::api::current_sequence(&self.events);
                        send_resume_close_reply(reply, true, revision);
                    }
                    continue;
                }
            }
            self.show_toast("could not save the close operation");
            if let Some(reply) = save.reply {
                let revision = crate::ipc::api::current_sequence(&self.events);
                send_resume_close_reply(reply, false, revision);
            }
        }
        if saved {
            for id in clears {
                if !self.mark_hint_saved_without(id) {
                    continue;
                }
                if let Some(ResumeJob::Clear {
                    epoch,
                    root,
                    start,
                    reports,
                    accepted_at,
                }) = self.resume_jobs.remove(&id)
                {
                    self.apply_resume_reports(id, epoch, root, start, reports, accepted_at);
                    self.collect_program_resume(id);
                }
            }
        }
    }

    fn mark_hint_saved_without(&self, id: PaneId) -> bool {
        self.panes.get(&id).is_none_or(|pane| {
            pane.resume().lock().is_ok_and(|mut state| {
                state.may_be_saved = false;
                true
            })
        })
    }

    pub(super) fn close_or_save(&mut self, panes: Vec<PaneId>, action: CloseAction) -> bool {
        let mut needs_save = false;
        for id in &panes {
            if self.resume_retirement_waiting(*id) {
                return false;
            }
            if let Some(pane) = self.panes.get(id) {
                let Ok(resume) = pane.resume().lock() else {
                    return false;
                };
                needs_save |= resume.may_be_saved;
            }
        }
        if !needs_save {
            self.commit_close(action, &panes);
            return true;
        }
        self.resume_saves.push(ResumeSave {
            panes,
            action,
            reply: None,
        });
        self.schedule_session_save();
        false
    }

    fn commit_close(&mut self, action: CloseAction, panes: &[PaneId]) {
        match action {
            // A paired natural exit may already have removed it during the write.
            CloseAction::Pane(id) => {
                if self.pane_location(id).is_some() {
                    self.commit_close_pane(id);
                }
            }
            CloseAction::Tab(workspace, tab) => self.commit_close_tab(&workspace, &tab, panes),
            CloseAction::Workspace {
                id,
                suppress_reopen,
                start,
            } => {
                self.commit_close_workspace(&id, suppress_reopen, panes);
                if !self.workspaces.iter().any(|ws| ws.id == id) {
                    if let Some(start) = start {
                        let _ = start.send(());
                    }
                }
            }
            CloseAction::RemoveWorktree(..) => {} // caller proceeds synchronously
        }
    }

    pub(super) fn close_pane(&mut self, id: PaneId) {
        self.close_or_save(vec![id], CloseAction::Pane(id));
    }

    pub(super) fn resume_close_status(&self, ids: &[PaneId]) -> Result<(), (String, String)> {
        if ids.iter().all(|id| !self.panes.contains_key(id)) {
            return Ok(());
        }
        if ids.iter().any(|id| self.resume_retirement_waiting(*id)) {
            return Err((RESUME_CLOSE_PENDING.into(), "saving session".into()));
        }
        Err((
            "persist_failed".into(),
            "could not save the close operation".into(),
        ))
    }

    pub(super) fn has_live_resume_owners(&self) -> bool {
        self.resume_watches
            .iter()
            .filter_map(|id| self.panes.get(id))
            .any(|pane| {
                pane.resume()
                    .lock()
                    .is_ok_and(|state| state.needs_liveness())
            })
    }

    pub(super) fn apply_resume_liveness(
        &mut self,
        owners: Vec<(PaneId, u32, String, bool)>,
        foreground: Vec<(PaneId, bool)>,
    ) {
        let now = Instant::now();
        for (id, pid, start, alive) in owners {
            self.note_program_resume_owner(id, pid, &start, alive, now);
        }
        for (id, alive) in foreground {
            self.note_program_resume_foreground(id, alive, now);
        }
    }

    pub(super) fn resume_owners(&self) -> Vec<(PaneId, u32, u32, String, String)> {
        if !self.config.session.program_resume {
            return Vec::new();
        }
        self.resume_watches
            .iter()
            .filter_map(|id| self.panes.get(id).map(|pane| (id, pane)))
            .flat_map(|(id, pane)| {
                let root = pane.child_pid.load(std::sync::atomic::Ordering::SeqCst);
                let root_start = pane
                    .terminal_runtime()
                    .and_then(|runtime| runtime.start_marker)
                    .unwrap_or_default();
                let owners = pane
                    .resume()
                    .lock()
                    .ok()
                    .map(|resume| resume.live_owners())
                    .unwrap_or_default();
                owners.into_iter().filter_map(move |(pid, start)| {
                    (root != 0 && !root_start.is_empty())
                        .then(|| (*id, root, pid, start, root_start.clone()))
                })
            })
            .collect()
    }

    pub(super) fn resume_foreground(&self) -> Vec<(PaneId, u32, String, PathBuf)> {
        if !self.config.session.program_resume {
            return Vec::new();
        }
        self.resume_watches
            .iter()
            .filter_map(|id| self.panes.get(id).map(|pane| (id, pane)))
            .filter_map(|(id, pane)| {
                let root = pane.child_pid.load(std::sync::atomic::Ordering::SeqCst);
                let (watch_root, start, marker) = pane.resume().lock().ok()?.foreground_watch()?;
                (watch_root == root).then_some((*id, watch_root, start, marker))
            })
            .collect()
    }

    pub(super) fn note_program_resume_owner(
        &mut self,
        id: PaneId,
        pid: u32,
        start: &str,
        alive: bool,
        now: Instant,
    ) {
        let Some(pane) = self.panes.get(&id) else {
            return;
        };
        let changed = pane
            .resume()
            .lock()
            .ok()
            .is_some_and(|mut resume| resume.note_owner(pid, start, alive, now));
        if changed {
            self.session_dirty = true;
        }
    }

    pub(super) fn note_program_resume_foreground(&mut self, id: PaneId, alive: bool, now: Instant) {
        let Some(pane) = self.panes.get(&id) else {
            return;
        };
        let changed = pane
            .resume()
            .lock()
            .ok()
            .is_some_and(|mut resume| resume.note_foreground(alive, now));
        if changed {
            self.session_dirty = true;
        }
    }

    pub(super) fn tick_program_resume(&mut self, now: Instant) -> bool {
        let mut changed = false;
        self.resume_watches.retain(|id| {
            let Some(pane) = self.panes.get(id) else {
                return false;
            };
            let Ok(mut resume) = pane.resume().lock() else {
                return false;
            };
            changed |= resume.tick(now);
            resume.command().is_some()
                || resume.next_deadline().is_some()
                || resume.watches_restored_job()
        });
        if changed {
            self.session_dirty = true;
        }
        changed
    }

    pub(super) fn collect_program_resume(&mut self, id: PaneId) {
        if matches!(
            self.resume_jobs.get(&id),
            Some(ResumeJob::Observing | ResumeJob::Clear { .. })
        ) {
            return;
        }
        self.resume_jobs.remove(&id);
        let Some(pane) = self.panes.get(&id) else {
            return;
        };
        let root = pane.child_pid.load(std::sync::atomic::Ordering::SeqCst);
        let root_start = pane
            .terminal_runtime()
            .and_then(|runtime| runtime.start_marker);
        let Ok(mut resume) = pane.resume().lock() else {
            return;
        };
        if !self.config.session.program_resume {
            let cleanup = resume.clear_reports();
            drop(resume);
            crate::terminal::program_resume::remove_resume_paths(&cleanup);
            return;
        }
        let epoch = resume.epoch();
        let pending = resume.take_pending();
        drop(resume);
        if pending.is_empty() {
            return;
        }
        let Some(root_start) = root_start else {
            self.defer_program_resume(id, pending);
            return;
        };
        if root == 0 {
            self.defer_program_resume(id, pending);
            return;
        }
        let queued = pending.clone();
        let tx = self.app_tx.clone();
        // A slow process query must never block the serial worker that writes the final snapshot.
        let submitted = self.io_jobs.submit_parallel(tx, move |_| {
            let observed = crate::terminal::program_resume::observe_batch(
                root,
                Some(root_start.as_str()),
                &queued,
            );
            let resolved: Vec<_> = queued.into_iter().zip(observed).collect();
            Box::new(move |app: &mut App| {
                app.resume_jobs.remove(&id);
                let changed = app.apply_program_resume(id, epoch, root, root_start, resolved);
                app.collect_program_resume(id);
                app.resave_released_resume_hint(id);
                changed
            })
        });
        if submitted.is_err() {
            self.defer_program_resume(id, pending);
        } else {
            self.resume_jobs.insert(id, ResumeJob::Observing);
        }
    }

    fn defer_program_resume(
        &mut self,
        id: PaneId,
        pending: Vec<crate::terminal::program_resume::Report>,
    ) {
        if let Some(pane) = self.panes.get(&id) {
            if let Ok(mut resume) = pane.resume().lock() {
                resume.restore_pending(pending);
            }
        }
        self.resume_jobs.insert(id, ResumeJob::Deferred);
    }

    pub(super) fn retry_program_resume(&mut self) {
        let ids: Vec<_> = self
            .resume_jobs
            .iter()
            .filter_map(|(&id, state)| matches!(state, ResumeJob::Deferred).then_some(id))
            .collect();
        for id in ids {
            self.collect_program_resume(id);
            self.resave_released_resume_hint(id);
        }
    }

    /// Saves taken while a report was checked or deferred left this pane's
    /// hint out. Once nothing holds it back, save the retained hint again,
    /// even when the report itself changed nothing.
    pub(super) fn resave_released_resume_hint(&mut self, id: PaneId) {
        if self.omit_resume_hint(id) {
            return;
        }
        let retained = self.panes.get(&id).is_some_and(|pane| {
            pane.resume()
                .lock()
                .is_ok_and(|resume| resume.command().is_some())
        });
        if retained {
            self.session_dirty = true;
        }
    }

    /// Queue pane-local reports that have not been submitted yet. The process
    /// snapshot runs on the filesystem worker; shutdown must not call `ps`
    /// on the app thread.
    fn prepare_resume_shutdown(&mut self) {
        if !self.config.session.program_resume {
            return;
        }
        self.retry_program_resume();
        let ids: Vec<PaneId> = self.panes.keys().copied().collect();
        for id in ids {
            let pending = self
                .panes
                .get(&id)
                .and_then(|pane| pane.resume().lock().ok())
                .is_some_and(|resume| resume.has_pending());
            if pending {
                self.collect_program_resume(id);
            }
        }
    }

    pub(super) fn resume_shutdown_blocked(&self) -> bool {
        !self.resume_jobs.is_empty() || !self.resume_saves.is_empty()
    }

    /// Drop hints whose latest report could not be observed before the
    /// snapshot. Panes with no outstanding report keep the command already
    /// applied. A report that is still pending, even if it was never queued
    /// as tracked work, is unresolved too.
    pub(super) fn fail_closed_unresolved_resume(&mut self) {
        let mut ids: Vec<PaneId> = self.resume_jobs.keys().copied().collect();
        ids.extend(self.panes.iter().filter_map(|(id, pane)| {
            pane.resume()
                .lock()
                .ok()
                .is_some_and(|resume| resume.has_pending())
                .then_some(*id)
        }));
        ids.sort_by_key(|id| id.0);
        ids.dedup();
        for id in ids {
            let Some(pane) = self.panes.get(&id) else {
                continue;
            };
            let cleanup = pane
                .resume()
                .lock()
                .ok()
                .map(|mut resume| resume.clear_reports())
                .unwrap_or_default();
            crate::terminal::program_resume::remove_resume_paths(&cleanup);
        }
        self.resume_jobs.clear();
    }

    /// Apply queued PTY lifecycle results and in-flight OSC observations
    /// before the final snapshot. The wait shares the caller's shutdown
    /// deadline and leaves time for the snapshot write.
    pub(crate) fn settle_shutdown_for_snapshot(
        &mut self,
        events: &std::sync::mpsc::Receiver<crate::event::AppEvent>,
        deadline: std::time::Instant,
    ) {
        use std::sync::mpsc::RecvTimeoutError;
        use std::time::Duration;
        let observe_end = deadline
            .checked_sub(Duration::from_millis(750))
            .unwrap_or(deadline);
        self.prepare_resume_shutdown();
        loop {
            while Instant::now() < observe_end {
                let Ok(event) = events.try_recv() else { break };
                if crate::event::settles_before_snapshot(&event) {
                    self.handle_event(event);
                }
            }
            // A report can arrive after the previous collection, including
            // while the last observation is finishing. Recollect before
            // deciding that shutdown has nothing left to wait for.
            self.prepare_resume_shutdown();
            if !self.resume_shutdown_blocked() || std::time::Instant::now() >= observe_end {
                break;
            }
            let slice = Duration::from_millis(20)
                .min(observe_end.saturating_duration_since(std::time::Instant::now()));
            if slice.is_zero() {
                break;
            }
            match events.recv_timeout(slice) {
                Ok(event) if crate::event::settles_before_snapshot(&event) => {
                    self.handle_event(event);
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        self.fail_closed_unresolved_resume();
    }

    pub(super) fn apply_program_resume(
        &mut self,
        id: PaneId,
        epoch: u64,
        root: u32,
        root_start: String,
        reports: Vec<Observed>,
    ) -> bool {
        let now = crate::automation::unix_now();
        self.apply_resume_reports(id, epoch, root, root_start, reports, now)
    }

    /// `accepted_at` judges the age of clears only. A command is always judged
    /// at the current time, so a delay can forget one but never bring it back.
    fn apply_resume_reports(
        &mut self,
        id: PaneId,
        epoch: u64,
        root: u32,
        root_start: String,
        reports: Vec<Observed>,
        accepted_at: u64,
    ) -> bool {
        if !self.config.session.program_resume {
            return false;
        }
        let Some(pane) = self.panes.get(&id) else {
            return false;
        };
        if pane.child_pid.load(std::sync::atomic::Ordering::SeqCst) != root {
            return false;
        }
        let current_start = pane
            .terminal_runtime()
            .and_then(|runtime| runtime.start_marker);
        if current_start.as_deref() != Some(root_start.as_str()) {
            return false;
        }
        let Ok(mut resume) = pane.resume().lock() else {
            return false;
        };
        if resume.epoch() != epoch {
            return false;
        }
        let mut changed = false;
        let mut program = None;
        let now = crate::automation::unix_now();
        let mut reports = reports.into_iter();
        while let Some((report, observed)) = reports.next() {
            let judged_at = match report.action {
                Some(ReportAction::Command { .. }) => now,
                _ => accepted_at,
            };
            if resume.retires_command(
                &report,
                observed.as_ref().map(|(process, _)| process),
                judged_at,
            ) {
                let reports = std::iter::once((report, observed)).chain(reports).collect();
                self.resume_jobs.insert(
                    id,
                    ResumeJob::Clear {
                        epoch,
                        root,
                        start: root_start,
                        reports,
                        accepted_at,
                    },
                );
                break;
            }
            let (process, depth) = match observed {
                Some((process, depth)) => (Some(process), Some(depth)),
                None => (None, None),
            };
            if resume.apply_observed_at(report, process, depth, judged_at) {
                changed = true;
                program = resume
                    .command()
                    .map(|command| command.program_name().to_string());
            }
        }
        if changed {
            self.resume_watches.insert(id);
        }
        drop(resume);
        if matches!(self.resume_jobs.get(&id), Some(ResumeJob::Clear { .. })) {
            self.session_dirty = true;
            self.schedule_session_save();
        }
        if changed {
            self.session_dirty = true;
            if let Some(program) = program.as_deref() {
                if let Some(name) = crate::logging::SafeId::new(program) {
                    crate::logging::event(
                        crate::logging::EventKind::ProgramResume,
                        &[
                            crate::logging::Field::PaneId(u64::from(id.0)),
                            crate::logging::Field::Program(name),
                        ],
                    );
                }
            }
        }
        changed
    }
}
