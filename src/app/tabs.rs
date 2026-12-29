use super::*;

/// Why a tab could not be moved to a new position.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TabMoveError {
    PositionOutOfRange,
    SamePosition,
    AlreadyFirst,
    AlreadyLast,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TabMoveDirection {
    Left,
    Right,
}

/// Why an explicit tab focus request could not be applied.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TabFocusError {
    PositionOutOfRange,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TabRenameError {
    PositionOutOfRange,
    Dashboard,
    NameTooLong,
}

impl App {
    pub(super) fn new_tab(&mut self) {
        // A new tab starts where the user is: the first existing directory in the
        // candidate chain (focused pane's cwd → workspace root → $HOME), the same
        // way `split` and `new_workspace` do, or the workspace root when
        // `layout.new_pane_to_workspace_root` is set. The synchronous spawn path
        // falls back to $HOME internally, so the chain's head is enough here. The
        // workspace root itself stays fixed, so the static-workspace model holds.
        let Some(cwd) = self.spawn_cwds().into_iter().next() else {
            return;
        };
        if let Some(id) = self.spawn_into(cwd) {
            let ws = &mut self.workspaces[self.active_ws];
            ws.tabs.push(Tab::panes(TileLayout::new(id)));
            ws.active_tab = ws.tabs.len() - 1;
            let tab = self.ws().active_tab + 1;
            crate::logging::event(
                crate::logging::EventKind::TabOpen,
                &[
                    crate::logging::Field::WorkspaceIndex(self.active_ws as u64),
                    crate::logging::Field::TabIndex((tab - 1) as u64),
                ],
            );
            self.emit_event("tab.created", serde_json::json!({"tab": tab.to_string()}));
        }
    }

    /// Move a tab within the active workspace. `from` and `to` are zero-based
    /// final positions. The active tab follows the same tab object rather than
    /// staying on the old numeric slot.
    pub fn move_tab(&mut self, from: usize, to: usize) -> Result<usize, TabMoveError> {
        self.move_tab_in_workspace(self.active_ws, from, to)
    }

    /// Swap two tab positions in the active workspace. The active tab follows
    /// the same tab object when either swapped position contains it.
    pub fn swap_tabs(&mut self, first: usize, second: usize) -> Result<usize, TabMoveError> {
        self.swap_tabs_in_workspace(self.active_ws, first, second)
    }

    /// Move one tab by one adjacent position. `from = None` targets the active
    /// tab, which powers `luvus tab move left|right`; an explicit zero-based
    /// source powers `--tab N` and the right-click menu.
    pub fn move_tab_direction(
        &mut self,
        from: Option<usize>,
        direction: TabMoveDirection,
    ) -> Result<(usize, usize, usize), TabMoveError> {
        let from = from.unwrap_or(self.ws().active_tab);
        let to = self.adjacent_tab_position(self.active_ws, from, direction)?;
        let active = self.move_tab_in_workspace(self.active_ws, from, to)?;
        Ok((from, to, active))
    }

    pub(super) fn move_tab_direction_in_workspace(
        &mut self,
        workspace: usize,
        from: usize,
        direction: TabMoveDirection,
    ) -> Result<usize, TabMoveError> {
        let to = self.adjacent_tab_position(workspace, from, direction)?;
        self.move_tab_in_workspace(workspace, from, to)
    }

    pub(super) fn adjacent_tab_position(
        &self,
        workspace: usize,
        from: usize,
        direction: TabMoveDirection,
    ) -> Result<usize, TabMoveError> {
        let len = self
            .workspaces
            .get(workspace)
            .map(|ws| ws.tabs.len())
            .ok_or(TabMoveError::PositionOutOfRange)?;
        if from >= len {
            return Err(TabMoveError::PositionOutOfRange);
        }
        match direction {
            TabMoveDirection::Left => from.checked_sub(1).ok_or(TabMoveError::AlreadyFirst),
            TabMoveDirection::Right if from + 1 < len => Ok(from + 1),
            TabMoveDirection::Right => Err(TabMoveError::AlreadyLast),
        }
    }

    pub(super) fn move_tab_in_workspace(
        &mut self,
        workspace: usize,
        from: usize,
        to: usize,
    ) -> Result<usize, TabMoveError> {
        let Some(ws) = self.workspaces.get(workspace) else {
            return Err(TabMoveError::PositionOutOfRange);
        };
        let len = ws.tabs.len();
        if from >= len || to >= len {
            return Err(TabMoveError::PositionOutOfRange);
        }
        if from == to {
            return Err(TabMoveError::SamePosition);
        }

        let active = ws.active_tab;
        let new_active = {
            let ws = &mut self.workspaces[workspace];
            let tab = ws.tabs.remove(from);
            ws.tabs.insert(to, tab);
            ws.active_tab = if active == from {
                to
            } else if from < active && active <= to {
                active - 1
            } else if to <= active && active < from {
                active + 1
            } else {
                active
            };
            ws.active_tab
        };
        self.session_dirty = true;
        self.emit_event(
            "tab.moved",
            serde_json::json!({
                "workspace": workspace.to_string(),
                "from": (from + 1).to_string(),
                "to": (to + 1).to_string(),
                "active": (new_active + 1).to_string(),
            }),
        );
        Ok(new_active)
    }

    pub(super) fn swap_tabs_in_workspace(
        &mut self,
        workspace: usize,
        first: usize,
        second: usize,
    ) -> Result<usize, TabMoveError> {
        let Some(ws) = self.workspaces.get(workspace) else {
            return Err(TabMoveError::PositionOutOfRange);
        };
        if first >= ws.tabs.len() || second >= ws.tabs.len() {
            return Err(TabMoveError::PositionOutOfRange);
        }
        if first == second {
            return Err(TabMoveError::SamePosition);
        }

        let new_active = {
            let ws = &mut self.workspaces[workspace];
            ws.tabs.swap(first, second);
            ws.active_tab = if ws.active_tab == first {
                second
            } else if ws.active_tab == second {
                first
            } else {
                ws.active_tab
            };
            ws.active_tab
        };
        self.session_dirty = true;
        self.emit_event(
            "tab.moved",
            serde_json::json!({
                "workspace": workspace.to_string(),
                "from": (first + 1).to_string(),
                "to": (second + 1).to_string(),
                "active": (new_active + 1).to_string(),
                "mode": "swap",
            }),
        );
        Ok(new_active)
    }

    /// Focus an exact zero-based tab position in the active workspace.
    pub fn focus_tab(&mut self, index: usize) -> Result<(), TabFocusError> {
        self.focus_tab_in_workspace(self.active_ws, index)
    }

    /// Rename an exact zero-based tab in the active workspace. Empty text clears
    /// the custom label; dashboards retain their fixed product labels.
    pub fn rename_tab(&mut self, index: usize, name: &str) -> Result<(), TabRenameError> {
        self.rename_tab_in_workspace(self.active_ws, index, name)
    }

    pub(super) fn rename_tab_in_workspace(
        &mut self,
        workspace: usize,
        index: usize,
        name: &str,
    ) -> Result<(), TabRenameError> {
        let name = name.trim();
        if name.chars().count() > TAB_NAME_MAX {
            return Err(TabRenameError::NameTooLong);
        }
        let tab = self
            .workspaces
            .get_mut(workspace)
            .and_then(|ws| ws.tabs.get_mut(index))
            .ok_or(TabRenameError::PositionOutOfRange)?;
        if !tab.is_renameable() {
            return Err(TabRenameError::Dashboard);
        }
        tab.name = (!name.is_empty()).then(|| name.to_string());
        self.session_dirty = true;
        Ok(())
    }

    pub(super) fn focus_tab_in_workspace(
        &mut self,
        workspace: usize,
        index: usize,
    ) -> Result<(), TabFocusError> {
        if self
            .workspaces
            .get(workspace)
            .is_none_or(|ws| index >= ws.tabs.len())
        {
            return Err(TabFocusError::PositionOutOfRange);
        }
        let pane = self.workspaces[workspace].tabs[index].layout.focus;
        self.focus_location(workspace, index, pane);
        Ok(())
    }

    pub(super) fn switch_tab(&mut self, i: usize) {
        let _ = self.focus_tab(i);
    }

    pub(super) fn cycle_tab(&mut self, delta: isize) {
        let workspace = self.active_ws;
        let ws = &self.workspaces[workspace];
        let n = ws.tabs.len() as isize;
        if n > 0 {
            let tab = (((ws.active_tab as isize + delta) % n + n) % n) as usize;
            let pane = ws.tabs[tab].layout.focus;
            self.focus_location(workspace, tab, pane);
        }
    }
}
