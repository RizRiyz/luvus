use super::*;

/// Why an active agent session could not be forked into a sibling pane.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AgentForkError {
    PaneNotFound,
    SourceNotPaneTab,
    UnsupportedAgent,
    SessionUnknown,
    SpawnFailed,
}

/// The live pane and location created by an agent-session fork.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AgentForkResult {
    pub from: PaneId,
    pub pane: PaneId,
    pub agent: String,
    pub workspace: usize,
    pub tab: usize,
}

impl App {
    /// The ordered chain of directories a newly opened tab or split may start
    /// in: the first that still exists is where it lands, and the rest are
    /// fallbacks the deferred worker retries if that directory vanishes before
    /// it forks. By default the chain is the focused pane's live cwd, then the
    /// workspace root, then `$HOME`, so a new pane starts where the user is
    /// working; with `layout.new_pane_to_workspace_root` set it starts at the
    /// workspace root instead. Only existing directories are kept (de-duplicated,
    /// order preserved), so a deleted workspace root is never handed back as a
    /// dead cwd; `$HOME` anchors the chain when nothing nearer survives, matching
    /// the synchronous spawn path's own fallback. Shared by `new_tab` and `split`
    /// so the two stay aligned.
    pub(super) fn spawn_cwds(&self) -> Vec<PathBuf> {
        self.spawn_cwds_for(self.active_ws, self.layout().focus, None)
    }

    /// Resolve the spawn directory chain for a specific pane and its workspace.
    /// Socket callers may target an inactive pane, so this cannot rely on the
    /// active workspace or tab.
    pub(super) fn spawn_cwds_for(
        &self,
        workspace: usize,
        pane: PaneId,
        cwd: Option<PathBuf>,
    ) -> Vec<PathBuf> {
        let home = crate::platform::home_dir().unwrap_or_default();
        let root = self.workspaces[workspace].cwd.clone();
        let ordered = if let Some(cwd) = cwd {
            vec![cwd, root, home.clone()]
        } else if self.config.layout.new_pane_to_workspace_root {
            vec![root, home.clone()]
        } else {
            let pane_cwd = self.pane_start_cwd(pane).unwrap_or_else(|| root.clone());
            vec![pane_cwd, root, home.clone()]
        };
        let mut chain: Vec<PathBuf> = Vec::new();
        for candidate in ordered {
            if candidate.is_dir() && !chain.contains(&candidate) {
                chain.push(candidate);
            }
        }
        if chain.is_empty() {
            chain.push(home);
        }
        chain
    }

    // ── mutations ─────────────────────────────────────────────────────────────

    pub(super) fn spawn_into(&mut self, cwd: PathBuf) -> Option<PaneId> {
        let id = PaneId::alloc();
        let shell = crate::platform::resolve_shell(&self.config.shell);
        let history_budget_bytes = self.config.scrollback_bytes();
        match Pane::spawn(
            id,
            80,
            24,
            cwd,
            self.app_tx.clone(),
            None,
            &shell,
            history_budget_bytes,
            self.pane_appearance,
            &self.graphics,
        ) {
            Ok(pane) => {
                let cmd = pane.command.clone();
                self.panes.insert(id, pane);
                self.status.insert(id, PaneStatus::new(cmd));
                self.zoomed = false;
                self.session_dirty = true;
                self.emit_event(
                    "pane.created",
                    serde_json::json!({"pane": id.0.to_string()}),
                );
                crate::logging::event(
                    crate::logging::EventKind::PaneOpen,
                    &[
                        crate::logging::Field::PaneId(u64::from(id.0)),
                        crate::logging::Field::SpawnKind(crate::logging::SpawnKind::Shell),
                    ],
                );
                Some(id)
            }
            Err(_) => {
                crate::logging::event(
                    crate::logging::EventKind::PtySpawnFailed,
                    &[
                        crate::logging::Field::PaneId(u64::from(id.0)),
                        crate::logging::Field::SpawnKind(crate::logging::SpawnKind::Shell),
                        crate::logging::Field::ErrorCode(
                            crate::logging::SafeId::new("pty").expect("static id is valid"),
                        ),
                    ],
                );
                None
            }
        }
    }

    /// `spawn_into`, but with the shell forked off-loop (docs/82): the pane
    /// exists immediately so `pane split` answers before paying the fork.
    /// Used only where synchronous failure reporting is not required — the
    /// sync `spawn_into` keeps `workspace.open`'s "shell failed to start"
    /// contract.
    pub(super) fn spawn_into_deferred(
        &mut self,
        cwd: PathBuf,
        fallback_cwds: &[PathBuf],
    ) -> Option<PaneId> {
        let id = PaneId::alloc();
        let shell = crate::platform::resolve_shell(&self.config.shell);
        let history_budget_bytes = self.config.scrollback_bytes();
        let pane = Pane::spawn_deferred(
            id,
            80,
            24,
            cwd,
            fallback_cwds,
            self.app_tx.clone(),
            &shell,
            history_budget_bytes,
            self.pane_appearance,
            &self.graphics,
        );
        let cmd = pane.command.clone();
        self.panes.insert(id, pane);
        self.status.insert(id, PaneStatus::new(cmd));
        self.zoomed = false;
        self.session_dirty = true;
        self.emit_event(
            "pane.created",
            serde_json::json!({"pane": id.0.to_string()}),
        );
        Some(id)
    }

    /// `spawn_into`, but queues an agent resume/fork command. POSIX and custom
    /// shells receive it through a normal interactive PTY so profile-managed
    /// executables are available; PowerShell can launch it directly.
    pub(super) fn spawn_resume_pane(&mut self, cwd: PathBuf, resume: &str) -> Option<PaneId> {
        let id = PaneId::alloc();
        let shell = crate::platform::resolve_shell(&self.config.shell);
        let history_budget_bytes = self.config.scrollback_bytes();
        let argv = crate::platform::shell_run_then_interactive(&shell, resume.trim());
        let spawned = match &argv {
            Some(a) => Pane::spawn_shell_with(
                id,
                80,
                24,
                cwd,
                self.app_tx.clone(),
                None,
                &shell,
                a,
                history_budget_bytes,
                self.pane_appearance,
                &self.graphics,
            ),
            None => Pane::spawn(
                id,
                80,
                24,
                cwd,
                self.app_tx.clone(),
                None,
                &shell,
                history_budget_bytes,
                self.pane_appearance,
                &self.graphics,
            ),
        };
        match spawned {
            Ok(pane) => {
                if argv.is_none() {
                    pane.send(resume.as_bytes());
                }
                let cmd = pane.command.clone();
                self.panes.insert(id, pane);
                self.status.insert(id, PaneStatus::new(cmd));
                self.zoomed = false;
                self.session_dirty = true;
                self.emit_event(
                    "pane.created",
                    serde_json::json!({"pane": id.0.to_string()}),
                );
                crate::logging::event(
                    crate::logging::EventKind::PaneOpen,
                    &[
                        crate::logging::Field::PaneId(u64::from(id.0)),
                        crate::logging::Field::SpawnKind(crate::logging::SpawnKind::Resume),
                    ],
                );
                Some(id)
            }
            Err(_) => {
                crate::logging::event(
                    crate::logging::EventKind::PtySpawnFailed,
                    &[
                        crate::logging::Field::PaneId(u64::from(id.0)),
                        crate::logging::Field::SpawnKind(crate::logging::SpawnKind::Resume),
                        crate::logging::Field::ErrorCode(
                            crate::logging::SafeId::new("pty").expect("static id is valid"),
                        ),
                    ],
                );
                None
            }
        }
    }

    /// Split the focused pane and follow the newly attached sibling.
    pub(super) fn split(&mut self, axis: Axis) {
        let pane = self.layout().focus;
        let _ = self.split_pane(pane, axis, true);
    }

    /// Split the focused pane along its longer side.
    pub(super) fn split_auto(&mut self) {
        let pane = self.layout().focus;
        let axis = self.auto_split_axis_for(pane);
        let _ = self.split_pane(pane, axis, true);
    }

    /// Has an interactive client painted a usable pane area yet? Automatic splits
    /// only trust reported cell geometry once one has; before that the square
    /// logical area keeps the historical left/right default.
    pub(super) fn has_painted_area(&self) -> bool {
        self.last_pane_area.width > 1 && self.last_pane_area.height > 1
    }

    /// Geometry used when choosing an automatic split. Prefer the last rendered
    /// pane area so a live client decides; fall back to the square logical area
    /// used by headless topology queries.
    pub(super) fn split_area(&self) -> Rect {
        if self.has_painted_area() {
            self.last_pane_area
        } else {
            crate::api::topology::logical_area()
        }
    }

    /// Axis that cuts the longer physical side of `pane` in its current tab.
    /// Painted clients use reported cell pixels when available, else the
    /// documented 2:1 fallback. The square logical area used before any client
    /// has painted keeps the historical left/right split.
    pub(super) fn auto_split_axis_for(&self, pane: PaneId) -> Axis {
        let painted = self.has_painted_area();
        let area = self.split_area();
        let rect = self
            .pane_location(pane)
            .and_then(|(workspace, tab)| {
                self.workspaces[workspace].tabs[tab]
                    .layout
                    .pane_rect(area, pane)
            })
            .unwrap_or(area);
        if painted {
            crate::layout::auto_split_axis_with_cell_aspect(
                rect.width,
                rect.height,
                self.painted_cell_aspect(),
            )
        } else {
            crate::layout::auto_split_axis(rect.width, rect.height)
        }
    }

    /// Attach a newly allocated leaf beside the focused pane, choosing the split
    /// axis from that pane's current aspect ratio.
    pub(super) fn split_focused_auto(&mut self, new_id: PaneId) {
        let focus = self.layout().focus;
        let axis = self.auto_split_axis_for(focus);
        self.layout_mut().split_focused(axis, new_id);
    }

    /// Spawn and attach a sibling beside `target`, preserving inactive view state
    /// when the caller requests a background operation.
    pub(super) fn spawn_and_attach_new_pane(
        &mut self,
        workspace: usize,
        tab: usize,
        target: PaneId,
        axis: Axis,
        focus: bool,
        spawn: impl FnOnce(&mut Self) -> Option<PaneId>,
    ) -> Option<PaneId> {
        let previous_zoom = self.zoomed;
        let caller_focus = self.layout().focus;
        let previous_target_focus = self.workspaces[workspace].tabs[tab].layout.focus;
        let new_id = spawn(self)?;
        {
            let layout = &mut self.workspaces[workspace].tabs[tab].layout;
            layout.focus = target;
            layout.split_focused(axis, new_id);
            if !focus {
                layout.focus = previous_target_focus;
            }
        }
        if focus {
            if caller_focus != new_id {
                Self::push_focus_history(&mut self.focus_history_back, caller_focus);
                self.focus_history_forward.clear();
            }
            self.active_ws = workspace;
            self.workspaces[workspace].active_tab = tab;
            self.cancel_pane_search();
            self.scroll_pane = None;
            self.zoomed = false;
        } else {
            self.zoomed = previous_zoom;
        }
        Some(new_id)
    }

    /// Split beside a pane in the workspace and tab that actually own it.
    /// With focus disabled, the current view and the target tab's prior focus are
    /// preserved even when the target belongs to another workspace.
    pub(crate) fn split_pane(&mut self, pane: PaneId, axis: Axis, focus: bool) -> Option<PaneId> {
        self.split_pane_in(pane, axis, focus, None)
    }

    /// Split with an optional starting directory that overrides layout defaults.
    pub(crate) fn split_pane_in(
        &mut self,
        pane: PaneId,
        axis: Axis,
        focus: bool,
        cwd: Option<PathBuf>,
    ) -> Option<PaneId> {
        let (wsi, ti) = self.pane_location(pane)?;
        // Resolve the candidate chain up front (explicit cwd or target pane → target workspace
        // root → $HOME, existing only) and hand the primary plus its fallbacks to
        // the deferred worker. If the primary vanishes before the fork, the
        // worker retries the fallbacks instead of spawning in a dead directory.
        let cwds = self.spawn_cwds_for(wsi, pane, cwd);
        let (cwd, fallback_cwds) = cwds.split_first()?;
        self.spawn_and_attach_new_pane(wsi, ti, pane, axis, focus, |app| {
            app.spawn_into_deferred(cwd.clone(), fallback_cwds)
        })
    }

    /// Transpose only the target pane's parent split without changing focus,
    /// zoom, terminal lifetime, or any other tab.
    pub(crate) fn transpose_pane(&mut self, pane: PaneId) -> Option<bool> {
        let (workspace, tab) = self.pane_location(pane)?;
        let target = &mut self.workspaces[workspace].tabs[tab];
        if !target.is_renameable() {
            return None;
        }
        let changed = target.layout.transpose_pane(pane);
        if changed {
            self.session_dirty = true;
            self.emit_event(
                "pane.transposed",
                serde_json::json!({"pane":pane.0.to_string()}),
            );
        }
        Some(changed)
    }

    /// Fork `pane`'s agent session into a new sibling on its right, preserving
    /// the parent conversation. The source is resolved globally so Mission
    /// Control and socket callers can fork an inactive pane safely. With
    /// `focus=false`, the current UI focus and zoom state are preserved.
    pub fn fork_agent_pane(
        &mut self,
        pane: PaneId,
        axis: Axis,
        focus: bool,
    ) -> Result<AgentForkResult, AgentForkError> {
        if !self.panes.contains_key(&pane) {
            return Err(AgentForkError::PaneNotFound);
        }
        let (wsi, ti) = self
            .workspaces
            .iter()
            .enumerate()
            .find_map(|(wi, ws)| {
                ws.tabs
                    .iter()
                    .position(|tab| tab.layout.leaves().contains(&pane))
                    .map(|tab| (wi, tab))
            })
            .ok_or(AgentForkError::SourceNotPaneTab)?;
        if !self.workspaces[wsi].tabs[ti].is_renameable() {
            return Err(AgentForkError::SourceNotPaneTab);
        }

        let st = self
            .status
            .get(&pane)
            .ok_or(AgentForkError::UnsupportedAgent)?;
        let agent = st.agent.clone();
        if !crate::agent::can_fork(&agent) {
            return Err(AgentForkError::UnsupportedAgent);
        }
        let cwd = self
            .panes
            .get(&pane)
            .map(|p| p.cwd.clone())
            .ok_or(AgentForkError::PaneNotFound)?;
        let sid = crate::agent::fork_session_id(
            &agent,
            st.agent_session.as_ref().map(|s| s.session_id.as_str()),
            &cwd,
        )
        .ok_or(AgentForkError::SessionUnknown)?;
        let fork =
            crate::agent::fork_command(&agent, &sid).ok_or(AgentForkError::UnsupportedAgent)?;

        let new_id = self
            .spawn_and_attach_new_pane(wsi, ti, pane, axis, focus, |app| {
                app.spawn_resume_pane(cwd, &fork)
            })
            .ok_or(AgentForkError::SpawnFailed)?;
        // Label the new pane as the same agent right away (detection will confirm
        // it, and pick up the fork's fresh session id, on the next tick).
        if let Some(nst) = self.status.get_mut(&new_id) {
            nst.agent = agent.clone();
        }
        // Pin the *source* pane to the session we just forked from. The fork is
        // about to create another session in the same folder, and disk discovery
        // deliberately refuses ambiguous ownership at save time. Recording this
        // exact binding keeps the parent resumable until the fork reports its own
        // session. A hook report still wins because we only fill an empty binding.
        if let Some(st) = self.status.get_mut(&pane) {
            if st.agent_session.is_none() {
                st.agent_session = Some(AgentSession {
                    agent: agent.clone(),
                    session_id: sid.clone(),
                });
            }
        }
        self.session_dirty = true;
        self.show_toast(format!("forked {agent} session"));
        self.emit_event(
            "pane.forked",
            serde_json::json!({
                "from": pane.0.to_string(),
                "to": new_id.0.to_string(),
                "agent": agent,
                "workspace": wsi.to_string(),
                "tab": (ti + 1).to_string(),
            }),
        );
        Ok(AgentForkResult {
            from: pane,
            pane: new_id,
            agent,
            workspace: wsi,
            tab: ti,
        })
    }

    /// TUI compatibility wrapper: the existing pane/mission actions fork and
    /// follow the new sibling, while unsupported panes remain a quiet no-op.
    pub fn fork_pane(&mut self, pane: PaneId) -> bool {
        self.fork_pane_toward(pane, Axis::Col)
    }

    /// Fork beside (`Axis::Col`) or below (`Axis::Row`) the source pane and
    /// follow the new sibling, as the pane menu and fork shortcuts do.
    pub fn fork_pane_toward(&mut self, pane: PaneId, axis: Axis) -> bool {
        self.fork_agent_pane(pane, axis, true).is_ok()
    }

    /// Move `pane` to another tab, next to another pane, or into another
    /// workspace, keeping its process alive. Validation happens before any layout
    /// is touched, so a stale socket request cannot detach a pane. Existing-tab
    /// indices refer to the pre-move tab order. A source tab left empty is
    /// removed, and so is a source workspace left without tabs. Focus follows the
    /// pane, matching the TUI context-menu behavior.
    pub fn move_pane_to_tab(
        &mut self,
        pane: PaneId,
        target: MoveTarget,
    ) -> Result<PaneMoveResult, PaneMoveError> {
        let (src_ws, src) = self
            .pane_location(pane)
            .ok_or(PaneMoveError::PaneNotFound)?;
        if !self.workspaces[src_ws].tabs[src].is_renameable() {
            return Err(PaneMoveError::SourceNotPaneTab);
        }
        // Destination workspace, its tab (`None` = a new one), and the pane to
        // split there (`None` = that tab's focused pane).
        let (dst_ws, tab, beside) = match target {
            MoveTarget::Tab(ti) => (src_ws, Some(ti), None),
            MoveTarget::NewTab => (src_ws, None, None),
            MoveTarget::Workspace { id, tab } => {
                let index = self
                    .workspaces
                    .iter()
                    .position(|workspace| workspace.id == id)
                    .ok_or(PaneMoveError::WorkspaceNotFound)?;
                (index, tab, None)
            }
            MoveTarget::NextTo { pane: anchor, axis } => {
                if anchor == pane {
                    return Err(PaneMoveError::SamePane);
                }
                let (index, ti) = self
                    .pane_location(anchor)
                    .filter(|&(wi, ti)| self.workspaces[wi].tabs[ti].is_renameable())
                    .ok_or(PaneMoveError::TargetPaneNotFound)?;
                (index, Some(ti), Some((anchor, axis)))
            }
        };
        let same_ws = dst_ws == src_ws;
        if !same_ws && self.workspace_delete_pending(dst_ws) {
            return Err(PaneMoveError::WorkspaceDeleting);
        }
        match tab {
            Some(ti) => {
                let destination = self.workspaces[dst_ws]
                    .tabs
                    .get(ti)
                    .ok_or(PaneMoveError::TargetOutOfRange)?;
                if beside.is_none() && same_ws && ti == src {
                    return Err(PaneMoveError::SameTab);
                }
                if !destination.is_renameable() {
                    return Err(PaneMoveError::TargetNotPaneTab);
                }
            }
            None => {
                let source = &self.workspaces[src_ws];
                if same_ws && source.tabs.len() == 1 && source.tabs[src].layout.len() == 1 {
                    return Err(PaneMoveError::NoChange);
                }
            }
        }

        // Detach only after every fallible check has passed. The pane remains in
        // `App.panes`; only its layout-tree parent changes.
        let previous_focus = self.layout().focus;
        let source_id = self.workspaces[src_ws].id.clone();
        let source = &mut self.workspaces[src_ws];
        let emptied_tab = source.tabs[src].layout.remove(pane).then(|| {
            let emptied = source.tabs.remove(src);
            // Keep the source workspace on the tab it was showing.
            if source.active_tab > src || source.active_tab == source.tabs.len() {
                source.active_tab = source.active_tab.saturating_sub(1);
            }
            emptied
        });
        let destination = &mut self.workspaces[dst_ws];
        let final_tab = match tab {
            Some(ti) => {
                // Removing an earlier tab of this workspace shifts later ones down.
                let shifted = same_ws && emptied_tab.is_some() && src < ti;
                let ti = ti - usize::from(shifted);
                let layout = &mut destination.tabs[ti].layout;
                let axis = beside.map_or(Axis::Col, |(anchor, axis)| {
                    layout.focus = anchor;
                    axis
                });
                layout.split_focused(axis, pane);
                ti
            }
            None => {
                // A pane that was alone in its tab brings that tab along, so its
                // name and public ID survive.
                let tab = emptied_tab.unwrap_or_else(|| Tab::panes(TileLayout::new(pane)));
                destination.tabs.push(tab);
                destination.tabs.len() - 1
            }
        };
        destination.active_tab = final_tab;
        let destination_id = destination.id.clone();
        self.active_ws = dst_ws;
        if previous_focus != pane {
            Self::push_focus_history(&mut self.focus_history_back, previous_focus);
            self.focus_history_forward.clear();
        }
        self.zoomed = false;
        self.cancel_pane_search();
        self.scroll_pane = None;
        self.session_dirty = true;
        if self.workspaces[src_ws].tabs.is_empty() {
            // Emptied by a move, not closed by the user, so opening its folder
            // later may create it again. This also shifts `active_ws` if needed.
            self.remove_empty_workspace(src_ws, false);
        }
        if !same_ws {
            self.retarget_moved_agent(pane, &source_id, &destination_id);
        }
        let workspace = self.active_ws;
        self.emit_event(
            "pane.moved",
            serde_json::json!({
                "pane": pane.0.to_string(),
                "workspace": workspace.to_string(),
                "tab": (final_tab + 1).to_string(),
            }),
        );
        Ok(PaneMoveResult {
            workspace,
            tab: final_tab,
        })
    }
}
