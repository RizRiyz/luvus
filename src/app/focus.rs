use super::*;

pub(super) const FOCUS_HISTORY_LIMIT: usize = 64;

impl App {
    /// Focus a pane anywhere (used when clicking an agent in the global list).
    /// The node a pane lives in, or `None` if the pane is already gone. Used to
    /// label a pane with its node (name / branch) in the API and events.
    pub fn workspace_of_pane(&self, id: PaneId) -> Option<&Workspace> {
        self.workspaces
            .iter()
            .find(|ws| ws.tabs.iter().any(|t| t.layout.leaves().contains(&id)))
    }

    /// The reusable preview owned by the active workspace, if it is still a
    /// live native view. Preview identity is workspace-scoped: focusing a
    /// preview must never change the active workspace as a side effect.
    pub(super) fn active_preview_view(&self) -> Option<PaneId> {
        let workspace = self.ws();
        self.preview_views.iter().copied().find(|id| {
            self.views.contains_key(id) && workspace.tabs.iter().any(|tab| tab.layout.contains(*id))
        })
    }

    pub(super) fn push_focus_history(history: &mut Vec<PaneId>, id: PaneId) {
        if history.last() == Some(&id) {
            return;
        }
        if history.len() == FOCUS_HISTORY_LIMIT {
            history.remove(0);
        }
        history.push(id);
    }

    pub(super) fn set_focus_location(&mut self, workspace: usize, tab: usize, id: PaneId) {
        self.active_ws = workspace;
        self.workspaces[workspace].active_tab = tab;
        self.workspaces[workspace].tabs[tab].layout.focus = id;
        self.cancel_pane_search();
        self.scroll_pane = None;
        self.mode = Mode::Normal;
    }

    pub(crate) fn focus_location(&mut self, workspace: usize, tab: usize, id: PaneId) {
        let current = self.layout().focus;
        let location_changed = self.active_ws != workspace
            || self.workspaces[workspace].active_tab != tab
            || current != id;
        if location_changed {
            Self::push_focus_history(&mut self.focus_history_back, current);
            self.focus_history_forward.clear();
            self.set_focus_location(workspace, tab, id);
        } else {
            self.mode = Mode::Normal;
        }
    }

    pub(super) fn focus_pane_global(&mut self, id: PaneId) {
        let mut found = None;
        for (wi, ws) in self.workspaces.iter().enumerate() {
            for (ti, tab) in ws.tabs.iter().enumerate() {
                if tab.layout.leaves().contains(&id) {
                    found = Some((wi, ti));
                }
            }
        }
        if let Some((wi, ti)) = found {
            self.focus_location(wi, ti, id);
        }
    }

    /// Move backward through pane focus history. Dead panes are discarded
    /// lazily, so closing a tab or workspace cannot strand navigation.
    pub(super) fn focus_history_back(&mut self) {
        let current = self.layout().focus;
        while let Some(target) = self.focus_history_back.pop() {
            if target == current {
                continue;
            }
            if let Some((workspace, tab)) = self.pane_location(target) {
                Self::push_focus_history(&mut self.focus_history_forward, current);
                self.set_focus_location(workspace, tab, target);
                return;
            }
        }
    }

    /// Move forward after one or more history-back jumps. Any ordinary focus
    /// change clears this stack and begins a new history branch.
    pub(super) fn focus_history_forward(&mut self) {
        let current = self.layout().focus;
        while let Some(target) = self.focus_history_forward.pop() {
            if target == current {
                continue;
            }
            if let Some((workspace, tab)) = self.pane_location(target) {
                Self::push_focus_history(&mut self.focus_history_back, current);
                self.set_focus_location(workspace, tab, target);
                return;
            }
        }
    }

    pub(super) fn cycle_workspace(&mut self, delta: isize) {
        let n = self.workspaces.len() as isize;
        let mut workspace = self.active_ws as isize;
        // Skip workspaces without tabs: they have no pane to focus.
        for _ in 0..n {
            workspace = ((workspace + delta) % n + n) % n;
            let ws = &self.workspaces[workspace as usize];
            if let Some(tab) = ws.tabs.get(ws.active_tab) {
                let pane = tab.layout.focus;
                self.focus_pane_global(pane);
                return;
            }
        }
    }

    pub(super) fn focus_dir(&mut self, dir: Dir) {
        let area = self.active_frame.pane_area;
        let current = self.layout().focus;
        self.layout_mut().focus_dir(area, dir);
        let next = self.layout().focus;
        self.layout_mut().focus = current;
        self.focus_pane_global(next);
    }

    /// Cycle focus within the current tab's leaf order, wrapping at both ends.
    /// Used by tmux-style `o` and the mobile header's previous/next halves.
    pub(super) fn cycle_pane(&mut self, delta: isize) {
        let leaves = self.layout().leaves();
        if leaves.len() < 2 {
            return;
        }
        let focus = self.layout().focus;
        let idx = leaves.iter().position(|&id| id == focus).unwrap_or(0);
        let len = leaves.len() as isize;
        let next = leaves[((idx as isize + delta) % len + len) as usize % leaves.len()];
        self.focus_pane_global(next);
    }

    pub(super) fn focus_next_pane(&mut self) {
        self.cycle_pane(1);
    }
}
