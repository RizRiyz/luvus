use super::*;

impl App {
    /// Re-arm every pane's PTY wake-coalescing flag (see `Pane.data_pending`),
    /// letting the readers announce fresh output again. Returns whether any
    /// flag was set — output arrived since the last re-arm, so the caller may
    /// owe one more render for the tail of a burst. Non-short-circuiting `|`:
    /// every flag must be consumed.
    pub fn rearm_pty_notify(&mut self) -> bool {
        let mut output = Vec::new();
        let mut resume_ids = Vec::new();
        for (id, pane) in &self.panes {
            let data = pane.take_data_pending();
            let resume = pane.take_resume_pending();
            if !data && !resume {
                continue;
            }
            if data {
                output.push(*id);
                if let Some(store) = pane.take_pending_program_status() {
                    if let Some(status) = self.status.get_mut(id) {
                        status.sync_program_status(store, &self.manifests);
                        self.detection_dirty.insert(*id);
                    }
                }
            }
            if resume {
                resume_ids.push(*id);
            }
        }
        for id in output.iter().chain(resume_ids.iter()) {
            self.collect_program_resume(*id);
        }
        for id in &output {
            self.request_program_status_cleanup_scan(*id);
        }
        !output.is_empty()
    }

    /// Detached servers scan processes only on demand. An interrupted OSC 7501
    /// reporter never sends its clear, so output from a pane that still holds
    /// current reports (including the shell prompt after the reporter exits)
    /// demands the throttled scan that removes them. Called at every output
    /// boundary: the `PtyData` wake, a status-only wake, and the re-arm that
    /// consumes bytes arriving while a wake was still armed. The demand does
    /// not depend on attachment: a client can detach in the same pass, and an
    /// attached server already scans after output at the same interval.
    pub(crate) fn request_program_status_cleanup_scan(&mut self, id: PaneId) {
        if self.proc_scan_requested
            || !self
                .status
                .get(&id)
                .and_then(|status| status.program_status.as_ref())
                .is_some_and(|store| store.has_current_reports())
        {
            return;
        }
        self.proc_scan_requested = true;
        // Give a new demand the bounded retry for a failed snapshot, but do
        // not refill the budget of a scan that is already in flight.
        if !self.proc_scan_inflight {
            self.proc_scan_failure_retries = dispatch::PROC_SCAN_FAILURE_RETRIES;
        }
    }

    /// Re-arm PTY notifications while distinguishing output visible in the
    /// active tab from output owned by another tab or workspace. The server
    /// uses this to keep focused rendering responsive without repeatedly
    /// diffing an unchanged UI for background-only bursts.
    pub fn rearm_pty_notify_by_visibility(&mut self) -> (bool, bool, bool) {
        let layout = self.workspaces.get(self.active_ws).and_then(|workspace| {
            workspace
                .tabs
                .get(workspace.active_tab)
                .map(|tab| &tab.layout)
        });
        let mut visible = false;
        let mut background = false;
        let mut title_changed = false;
        let mut pending = Vec::new();
        let mut resumed = Vec::new();
        for (&id, pane) in &self.panes {
            // Clear the wake flags before taking metadata. A reader that races
            // after this boundary will send a fresh wake rather than park a
            // final report behind an already-consumed notification.
            let data = pane.take_data_pending();
            let resume = pane.take_resume_pending();
            if data {
                let hidden = !layout.is_some_and(|layout| layout.contains(id));
                visible |= !hidden;
                background |= hidden;
                pending.push((id, hidden));
            }
            if data || resume {
                resumed.push(id);
            }
        }
        for &(id, hidden) in &pending {
            let sync = self.sync_consistent_program_title(id);
            title_changed |= sync.presentation_changed
                || (hidden && self.config.layout.agent_title && sync.displayed_title_changed);
        }
        // A reader can append more bytes while its wake flag is already set.
        // Publish at the re-arm boundary so backend observers receive that
        // final revision even when no later command produces another wake.
        for id in resumed {
            self.collect_program_resume(id);
        }
        for (id, _) in pending {
            self.request_program_status_cleanup_scan(id);
            // Include any trailing revision coalesced behind the original wake.
            self.backend_output_changed(id);
        }
        (visible, background, title_changed)
    }

    /// Apply a pending OSC 7501 store and publish the title resolved from the
    /// OSC 0/2 text captured in the same snapshot.
    pub(crate) fn sync_consistent_program_title(&mut self, id: PaneId) -> ConsistentTitleSync {
        self.sync_program_title(id, false)
    }

    /// Identity, authority or acknowledgement can change the selected title
    /// without any new terminal output. Resolve it even on a quiet generation.
    pub(crate) fn publish_agent_session_title_if_changed(&mut self, id: PaneId) -> bool {
        self.sync_program_title(id, true).displayed_title_changed
    }

    pub(super) fn sync_program_title(&mut self, id: PaneId, force: bool) -> ConsistentTitleSync {
        let snapshot = self
            .panes
            .get(&id)
            .map(|pane| pane.take_title_snapshot(self.is_agent_pane(id), force))
            .unwrap_or_default();
        let presentation_changed = snapshot
            .pending_status
            .is_some_and(|store| self.apply_program_status(id, store));
        let displayed_title_changed = (force
            || presentation_changed
            || snapshot.title_generation_changed)
            && self
                .publish_agent_session_title_with_terminal(id, snapshot.terminal_title.as_deref());
        ConsistentTitleSync {
            presentation_changed,
            displayed_title_changed,
        }
    }

    pub(super) fn publish_agent_session_title_with_terminal(
        &self,
        id: PaneId,
        terminal_title: Option<&str>,
    ) -> bool {
        let Some(pane) = self.panes.get(&id) else {
            return false;
        };
        if !self.is_agent_pane(id) {
            pane.note_published_title(&None);
            return false;
        }
        let title = self
            .pane_title_with_terminal(id, terminal_title)
            .and_then(displayed_agent_title);
        if pane.note_published_title(&title) {
            crate::ipc::api::publish_event(
                &self.events,
                "agent.title_changed",
                json!({"pane": id.0.to_string(), "title": title}),
            );
            return true;
        }
        false
    }

    /// The live agent session title every public projection shares: the
    /// session snapshot, `agent.list`, `agent.get`, and `agent.title_changed`.
    /// A single line of at most 160 characters with leading status icons
    /// removed, or `None` when the pane is not an agent or has no title.
    /// Reading it never consumes a pending title change or publishes an event.
    pub(crate) fn agent_session_title(&self, id: PaneId) -> Option<String> {
        self.is_agent_pane(id)
            .then(|| self.pane_title(id))
            .flatten()
            .and_then(displayed_agent_title)
    }

    /// Whether any PTY reader is currently coalescing an output notification.
    pub fn has_pending_pty_output(&self) -> bool {
        self.panes.values().any(|pane| pane.has_data_pending())
    }

    pub(crate) fn has_history_maintenance(&self) -> bool {
        self.panes
            .values()
            .any(|pane| pane.has_history_maintenance())
    }
}
