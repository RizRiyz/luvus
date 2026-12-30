use super::*;

pub(super) const MAX_CLOSED_WORKSPACE_PATHS: usize = 128;

pub(crate) fn remember_closed_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    paths.retain(|closed| !crate::platform::same_path(closed, &path));
    if paths.len() >= MAX_CLOSED_WORKSPACE_PATHS {
        paths.remove(0);
    }
    paths.push(path);
}

/// Why workspace metadata could not be changed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WorkspaceUpdateError {
    NotFound,
    EmptyName,
    NameTooLong,
}

impl App {
    pub(super) fn new_workspace(&mut self) {
        // No path chosen (CLI and API): the focused pane's own folder, or the
        // nearest one that still exists.
        let cwd = [
            self.pane_start_cwd(self.layout().focus),
            Some(self.ws().cwd.clone()),
            crate::platform::home_dir(),
        ]
        .into_iter()
        .flatten()
        .find(|dir| dir.is_dir())
        .unwrap_or_else(|| self.ws().cwd.clone());
        self.create_workspace_at(cwd);
    }

    /// Change only a workspace's display label. The folder on disk remains
    /// untouched. The same validation is shared by the TUI and UHP.
    pub fn rename_workspace(
        &mut self,
        index: usize,
        raw_name: &str,
    ) -> Result<(), WorkspaceUpdateError> {
        let name = raw_name.trim();
        if name.is_empty() {
            return Err(WorkspaceUpdateError::EmptyName);
        }
        if name.chars().count() > WS_NAME_MAX {
            return Err(WorkspaceUpdateError::NameTooLong);
        }
        let workspace = self
            .workspaces
            .get_mut(index)
            .ok_or(WorkspaceUpdateError::NotFound)?;
        if workspace.name != name {
            workspace.name = name.to_string();
            self.session_dirty = true;
        }
        Ok(())
    }

    /// Pin or unpin a workspace in the sidebar. Indices stay in storage order;
    /// only [`Self::workspace_display_order`] changes.
    pub fn set_workspace_pinned(
        &mut self,
        index: usize,
        pinned: bool,
    ) -> Result<(), WorkspaceUpdateError> {
        let workspace = self
            .workspaces
            .get_mut(index)
            .ok_or(WorkspaceUpdateError::NotFound)?;
        if workspace.pinned != pinned {
            workspace.pinned = pinned;
            self.session_dirty = true;
        }
        Ok(())
    }

    /// Open `cwd` as a new **static** workspace (a workspace) and focus it. The folder
    /// is fixed — its name/cwd won't change as the pane's process `cd`s around.
    ///
    /// Returns whether the node was opened. Opening fails when the shell can't
    /// spawn there (a folder that vanished, no permission, a bad `config.shell`).
    /// That used to be swallowed: the caller carried on, `active_ws` still
    /// pointed at whatever was focused before, and the user saw the *previous*
    /// folder with no error anywhere — indistinguishable from luvus ignoring
    /// them. A toast is raised here so every caller reports it the same way.
    pub fn create_workspace_at(&mut self, cwd: PathBuf) -> bool {
        self.create_workspace_at_with_focus(cwd, true)
    }

    /// Open a static workspace while optionally preserving the current selection.
    ///
    /// Automatic attach-open uses `focus = false`: the new workspace must exist in
    /// the sidebar, but attaching another client must not move every client away
    /// from the workspace the server already had selected. Remember the selection
    /// by stable ID so this stays correct if workspace ordering changes later.
    pub(super) fn create_workspace_at_with_focus(&mut self, cwd: PathBuf, focus: bool) -> bool {
        if self.worktree_delete_pending_for(&cwd, None) {
            self.show_toast("worktree deletion is still pending");
            return false;
        }
        // Workspace.open has a synchronous spawn result. When deletion is in
        // flight, reuse its ordinary membership discovery and canonicalization
        // before spawning; do not add another Git lookup on the app loop.
        let pending_probe = (!self.worktree_deletes_inflight.is_empty())
            .then(|| worktree_membership_probe(&cwd, true));
        let resolved = pending_probe
            .as_ref()
            .and_then(|(_, resolved)| resolved.as_deref());
        if pending_probe.is_some() && resolved.is_none() {
            self.show_toast("could not verify workspace path during worktree deletion");
            return false;
        }
        if self.worktree_delete_pending_for(&cwd, resolved) {
            self.show_toast("worktree deletion is still pending");
            return false;
        }
        // A symlink may be retargeted after validation. Spawn and retain the
        // resolved destination while deletion is pending, so the checked path
        // cannot silently turn into the checkout being removed.
        let opened_cwd = resolved.unwrap_or(&cwd).to_path_buf();
        let previous_selection = if focus {
            None
        } else {
            self.workspaces
                .get(self.active_ws)
                .map(|ws| (ws.id.clone(), self.zoomed))
        };
        let name = ws_name(&opened_cwd);
        let branch = git_branch(&opened_cwd);
        let Some(id) = self.spawn_into(opened_cwd.clone()) else {
            self.show_toast(format!("couldn't open {} — shell failed to start", name));
            return false;
        };
        self.forget_closed_workspace_path(&cwd);
        self.forget_closed_workspace_path(&opened_cwd);
        self.workspaces.push(Workspace {
            id: crate::ids::public_id("workspace"),
            name,
            worktree: pending_probe
                .map(|(membership, _)| membership)
                .unwrap_or_else(|| worktree_membership(&cwd)),
            cwd: opened_cwd,
            branch,
            git_ahead_behind: None,
            pinned: false,
            tabs: vec![Tab::panes(TileLayout::new(id))],
            active_tab: 0,
        });
        self.active_ws = self.workspaces.len() - 1;
        self.session_dirty = true;
        let ws = self.active_ws;
        self.emit_event(
            "workspace.created",
            serde_json::json!({"workspace": ws.to_string()}),
        );
        crate::logging::event(
            crate::logging::EventKind::WorkspaceOpen,
            &[crate::logging::Field::WorkspaceIndex(ws as u64)],
        );
        if let Some((previous_active_id, previous_zoomed)) = previous_selection {
            if let Some(previous_active) = self
                .workspaces
                .iter()
                .position(|workspace| workspace.id == previous_active_id)
            {
                self.active_ws = previous_active;
                self.zoomed = previous_zoomed;
            }
        }
        true
    }

    pub(super) fn automatic_workspace_open_is_suppressed(&self, path: &std::path::Path) -> bool {
        self.closed_workspace_paths
            .iter()
            .any(|closed| crate::platform::same_path(closed, path))
    }

    pub(super) fn remember_closed_workspace_path(&mut self, path: PathBuf) {
        remember_closed_path(&mut self.closed_workspace_paths, path);
        self.session_dirty = true;
        self.persist_session_now = true;
    }

    pub(super) fn forget_closed_workspace_path(&mut self, path: &std::path::Path) {
        let before = self.closed_workspace_paths.len();
        self.closed_workspace_paths
            .retain(|closed| !crate::platform::same_path(closed, path));
        if self.closed_workspace_paths.len() != before {
            self.session_dirty = true;
        }
    }

    /// Restore the workspace hierarchy when an exceptional empty state reaches
    /// an action that needs a terminal. Normal close paths create this neutral
    /// home terminal immediately; this guard also covers restore/spawn failures.
    pub(crate) fn ensure_workspace_for_terminal(&mut self) -> bool {
        if !self.workspaces.is_empty() {
            return true;
        }
        let Some(home) = crate::platform::home_dir().filter(|path| path.is_dir()) else {
            self.show_toast(self.catalog.home_unavailable);
            return false;
        };
        self.create_workspace_at(home)
    }

    /// The order the WORKSPACES sidebar draws nodes in: each linked worktree is
    /// grouped **right under the node it branched from** (its main checkout, by
    /// shared git common dir) instead of at its raw creation position, so a
    /// worktree and its parent stay visually correlated. Returns `(index,
    /// is_member)` where `index` is the position in `self.workspaces` (kept for
    /// hit-testing) and `is_member` marks a nested worktree row.
    pub fn workspace_display_order(&self) -> Vec<(usize, bool)> {
        let order = {
            let nodes: Vec<(Option<&std::path::Path>, bool)> = self
                .workspaces
                .iter()
                .map(|w| {
                    (
                        w.worktree.as_ref().map(|m| m.common_dir.as_path()),
                        w.worktree.as_ref().is_some_and(|m| m.linked),
                    )
                })
                .collect();
            group_worktrees(&nodes)
        };
        // Pinned nodes (with their worktree group) float to the top. A pin on
        // either the parent or a linked child pins the complete group, while a
        // stable sort preserves internal group order and the unpinned order.
        let mut group_pinned = vec![false; self.workspaces.len()];
        let mut leader = 0usize;
        for &(idx, is_child) in &order {
            if !is_child {
                leader = idx;
            }
            if self.workspaces.get(idx).is_some_and(|w| w.pinned) {
                group_pinned[leader] = true;
            }
        }
        leader = 0;
        let mut keyed: Vec<(bool, usize, bool)> = order
            .into_iter()
            .map(|(idx, is_child)| {
                if !is_child {
                    leader = idx;
                }
                let pinned = group_pinned.get(leader).copied().unwrap_or(false);
                (!pinned, idx, is_child) // !pinned => pinned groups sort first
            })
            .collect();
        keyed.sort_by_key(|&(k, _, _)| k);
        keyed
            .into_iter()
            .map(|(_, idx, is_child)| (idx, is_child))
            .collect()
    }

    /// A workspace's 0-based position in the sidebar after pin/group ordering.
    pub fn workspace_display_position(&self, index: usize) -> Option<usize> {
        self.workspace_display_order()
            .iter()
            .position(|&(workspace, _)| workspace == index)
    }

    /// The workspace already showing `path`, if any (see [`checkout_idx_in`]).
    /// Stats `path` and every workspace root, so it's for the user's own pick
    /// on ⏎ — the listing resolves its badges on the worker instead.
    pub(super) fn workspace_idx_for_path(&self, path: &std::path::Path) -> Option<usize> {
        checkout_idx_in(path, self.workspaces.iter().map(|w| w.cwd.as_path()))
    }
}
