use super::*;

impl App {
    /// Set a sidebar's width, clamped to the supported range, and persist.
    pub fn set_side_width(&mut self, side: Side, cols: u16) {
        self.sidebars.get_mut(side).width = cols.clamp(SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX);
        self.save_sidebars();
    }

    /// Show/hide a sidebar (runtime-only; not persisted, so a session always
    /// starts from the configured layout). The `»`/`«` chevrons use this per side.
    pub fn toggle_side(&mut self, side: Side) {
        let s = self.sidebars.get_mut(side);
        s.visible = !s.visible;
    }

    /// Show/hide **both** sidebars at once (`Ctrl+Space b`): if either is showing,
    /// collapse both for a full-width view; otherwise bring both back. Runtime-only
    /// like [`toggle_side`](Self::toggle_side).
    pub fn toggle_all_sides(&mut self) {
        let target = !(self.sidebars.left.visible || self.sidebars.right.visible);
        self.sidebars.left.visible = target;
        self.sidebars.right.visible = target;
    }

    /// Write the current sidebar layout into `config` and persist it, mirroring
    /// the legacy `sidebar_width` from the left for safe downgrade (docs/29).
    pub fn save_sidebars(&mut self) {
        // Machine-aware input operates on the originating client's layout.
        // The IPC owner captures it after dispatch; never persist it remotely.
        if self.client_sidebar_input {
            return;
        }
        self.config.sidebars = Some(self.sidebars.to_config());
        self.config.sidebar_width = self.sidebars.left.width;
        self.persist_config();
    }

    /// Apply the AGENTS All / Active projection without performing I/O. This is
    /// shared by direct UI changes and whole-config reloads so every control
    /// keeps the runtime filter and its scroll position consistent.
    pub(crate) fn apply_agents_filter(&mut self, active_only: bool) -> bool {
        if self.agents_active_only == active_only {
            return false;
        }
        self.agents_active_only = active_only;
        self.agents_scroll = 0;
        let rows = self.filtered_agent_targets();
        self.align_agent_cursor(&rows);
        if self.agent_selected.is_none() {
            self.remember_agent_selection(&rows);
        }
        true
    }

    /// Persist a direct All / Active selection. This is an infrequent user
    /// interaction, never a render-, detection-, or refresh-path write.
    pub(crate) fn set_agents_filter(&mut self, active_only: bool) -> bool {
        let runtime_changed = self.apply_agents_filter(active_only);
        let config_changed = self.config.agents_active_only != active_only;
        if config_changed {
            self.config.agents_active_only = active_only;
            self.persist_config();
        }
        runtime_changed || config_changed
    }

    /// Whether the AGENTS dock is scoped to the active workspace. Rendering may
    /// hide the chip when only one workspace is open, but the persisted choice
    /// still applies to resumable history: lifecycle and scope preferences do
    /// not silently change as workspaces open or close.
    pub fn agents_scope_active(&self) -> bool {
        self.agents_this_workspace
    }

    /// Apply the AGENTS scope projection without performing I/O. Mirrors
    /// `apply_agents_filter` so config reloads and direct clicks agree.
    pub(crate) fn apply_agents_scope(&mut self, this_workspace: bool) -> bool {
        if self.agents_this_workspace == this_workspace {
            return false;
        }
        self.agents_this_workspace = this_workspace;
        self.agents_scroll = 0;
        let rows = self.filtered_agent_targets();
        self.align_agent_cursor(&rows);
        if self.agent_selected.is_none() {
            self.remember_agent_selection(&rows);
        }
        true
    }

    /// Persist a direct scope selection. Same infrequent-write contract as
    /// `set_agents_filter`.
    pub(crate) fn set_agents_scope(&mut self, this_workspace: bool) -> bool {
        let runtime_changed = self.apply_agents_scope(this_workspace);
        let config_changed = self.config.agents_this_workspace != this_workspace;
        if config_changed {
            self.config.agents_this_workspace = this_workspace;
            self.persist_config();
        }
        runtime_changed || config_changed
    }

    /// Mount and reveal a built-in dock so an explicit focus command is always
    /// useful, including after the user has hidden or unmounted that dock.
    pub(super) fn reveal_builtin_dock(&mut self, kind: DockKind) -> bool {
        if self.sidebars.side_of(&kind).is_none() {
            let target = if self.sidebars.has_room(Side::Left) {
                Side::Left
            } else {
                Side::Right
            };
            if !self.move_dock(&kind, target) {
                return false;
            }
        }
        let Some(side) = self.sidebars.side_of(&kind) else {
            return false;
        };
        self.sidebars.get_mut(side).visible = true;
        true
    }

    /// Give normal-mode keyboard input to the WORKSPACES list without moving
    /// terminal-pane focus. Esc/q returns input to the same pane.
    pub fn focus_workspaces_dock(&mut self) {
        if !self.reveal_builtin_dock(DockKind::Workspaces) {
            return;
        }
        self.files_focused = false;
        self.sidebar_focus = Some(SidebarListFocus::Workspaces);
        let rows = self.filtered_workspace_rows();
        self.workspace_cursor = rows
            .iter()
            .position(|(index, _)| *index == self.active_ws)
            .unwrap_or(0);
        self.remember_workspace_selection(&rows);
    }

    /// Give normal-mode keyboard input to the AGENTS list. The cursor starts at
    /// the currently focused live agent when that row is visible.
    pub fn focus_agents_dock(&mut self) {
        if !self.reveal_builtin_dock(DockKind::Agents) {
            return;
        }
        self.files_focused = false;
        self.sidebar_focus = Some(SidebarListFocus::Agents);
        let current = self
            .workspaces
            .get(self.active_ws)
            .and_then(|workspace| workspace.tabs.get(workspace.active_tab))
            .map(|tab| tab.layout.focus);
        let rows = self.filtered_agent_targets();
        self.agent_cursor = current
            .and_then(|pane| {
                rows.iter()
                    .position(|target| *target == AgentDockTarget::Live(pane))
            })
            .unwrap_or_else(|| self.agent_cursor.min(rows.len().saturating_sub(1)));
        self.remember_agent_selection(&rows);
    }

    /// Build the AGENTS rows in the same order as the renderer. This runs only
    /// for explicit keyboard input, not on the app loop or detection path.
    pub fn agent_dock_targets(&self) -> Vec<AgentDockTarget> {
        self.agent_rows(true)
    }

    /// `include_program_reporters` adds the program-status rows the dock paints.
    /// The text filter uses that wider set so the keyboard projection and the
    /// pixels stay the same list. Elsewhere is always retained: workspace scope
    /// does not hide blocked agents in other workspaces.
    pub(super) fn agent_rows(&self, include_program_reporters: bool) -> Vec<AgentDockTarget> {
        let scoped = self.agents_scope_active();
        let mut live = Vec::new();
        let mut blocked_elsewhere = Vec::new();
        for (workspace_index, workspace) in self.workspaces.iter().enumerate() {
            let visible = !scoped || workspace_index == self.active_ws;
            for tab in &workspace.tabs {
                for pane in tab.layout.leaves() {
                    let Some(status) = self.status.get(&pane) else {
                        continue;
                    };
                    let recognized =
                        self.manifests.is_agent(&status.agent) || status.agent_session.is_some();
                    let program = include_program_reporters && self.is_status_reporter_pane(pane);
                    if visible && (recognized || program) {
                        live.push(pane);
                    } else if (recognized || program) && status.state == State::Blocked {
                        blocked_elsewhere.push(pane);
                    }
                }
            }
        }
        if !self.pinned_agents.is_empty() {
            live.sort_by_key(|pane| !self.pinned_agents.contains(pane));
        }

        let mut rows: Vec<AgentDockTarget> = live.into_iter().map(AgentDockTarget::Live).collect();
        let mut scheduled: Vec<(u64, String)> = self
            .automation
            .automations
            .iter()
            .filter_map(|automation| {
                if !automation.enabled {
                    return None;
                }
                let (workspace_index, _) = self
                    .workspaces
                    .iter()
                    .enumerate()
                    .find(|(_, workspace)| workspace.id == automation.task.workspace_id)?;
                if scoped && workspace_index != self.active_ws {
                    return None;
                }
                let live_run = self
                    .automation
                    .runs
                    .iter()
                    .rev()
                    .find(|run| run.automation_id == automation.id && run.status.is_live());
                let pane_backed = live_run
                    .and_then(|run| run.task_id.as_deref())
                    .and_then(|task| self.orch.task(task))
                    .and_then(|task| task.assignee)
                    .is_some_and(|pane| self.panes.contains_key(&PaneId(pane)));
                if pane_backed
                    || live_run.is_some_and(|run| {
                        matches!(
                            run.status,
                            crate::automation::RunStatus::Running
                                | crate::automation::RunStatus::Review
                        )
                    })
                {
                    return None;
                }
                let deadline = live_run
                    .map(|run| run.scheduled_at)
                    .or(automation.next_run_at)?;
                Some((deadline, automation.id.clone()))
            })
            .collect();
        scheduled.sort_by_key(|item| item.0);
        rows.extend(
            scheduled
                .into_iter()
                .map(|(_, id)| AgentDockTarget::Automation(id)),
        );

        if !self.agents_active_only {
            let session_owner = |cwd: &std::path::Path| {
                self.workspaces
                    .iter()
                    .enumerate()
                    .filter(|(_, workspace)| crate::platform::is_subpath(cwd, &workspace.cwd))
                    .max_by_key(|(_, workspace)| workspace.cwd.as_os_str().len())
                    .map(|(workspace_index, _)| workspace_index)
            };
            rows.extend(
                self.resumable
                    .iter()
                    .enumerate()
                    .filter(|(_, session)| {
                        !scoped || session_owner(&session.cwd) == Some(self.active_ws)
                    })
                    .map(|(index, _)| AgentDockTarget::Session(index)),
            );
        }
        if scoped {
            if let Some(pane) = blocked_elsewhere.first().copied() {
                rows.push(AgentDockTarget::Elsewhere(pane));
            }
        }
        rows
    }

    pub(super) fn move_sidebar_cursor(cursor: &mut usize, len: usize, delta: isize) {
        if len == 0 {
            *cursor = 0;
            return;
        }
        *cursor = cursor
            .saturating_add_signed(delta)
            .min(len.saturating_sub(1));
    }

    /// Keyboard navigation for WORKSPACES. `/` searches the current projection
    /// without hiding rows. `\` hides non-matching rows. Esc cancels an edit,
    /// then clears search, then clears the filter, then leaves. `q` leaves
    /// immediately. While editing, `/`, `\`, `n`, and letters are query text.
    pub fn handle_workspaces_key(&mut self, key: KeyEvent) -> bool {
        if self.workspace_search.editing() {
            if self.prefix_while_editing(&key) {
                return true;
            }
            match dock_filter::edit_query(&mut self.workspace_search, &key) {
                dock_filter::QueryEdit::Updated => self.locate_workspace_search(true, true),
                dock_filter::QueryEdit::Canceled => {
                    self.workspace_selected_id = self.workspace_search_origin.clone();
                    let rows = self.filtered_workspace_rows();
                    self.align_workspace_cursor(&rows);
                    self.workspace_search_miss = false;
                }
                dock_filter::QueryEdit::Committed | dock_filter::QueryEdit::Ignored => {}
            }
            return true;
        }
        if self.workspace_query.editing() {
            if self.prefix_while_editing(&key) {
                return true;
            }
            match dock_filter::edit_query(&mut self.workspace_query, &key) {
                dock_filter::QueryEdit::Updated
                | dock_filter::QueryEdit::Canceled
                | dock_filter::QueryEdit::Committed => {
                    let rows = self.filtered_workspace_rows();
                    self.align_workspace_cursor(&rows);
                }
                dock_filter::QueryEdit::Ignored => {}
            }
            return true;
        }
        if dock_filter::action_repeat(&key, &['a'])
            || (is_key_repeat(&key)
                && (dock_filter::is_list_search_key(&key) || dock_filter::is_list_filter_key(&key)))
        {
            return true;
        }
        let order = self.filtered_workspace_rows();
        self.align_workspace_cursor(&order);
        if dock_filter::is_list_search_key(&key) {
            self.workspace_search_origin = self.workspace_selected_id.clone();
            self.workspace_search_miss = false;
            self.workspace_search.begin();
            return true;
        }
        if dock_filter::is_list_filter_key(&key) {
            self.workspace_query.begin();
            return true;
        }
        if self.workspace_search.active() {
            if let Some(forward) = dock_filter::search_step_key(&key) {
                self.locate_workspace_search(forward, false);
                return true;
            }
        }
        let page = (usize::from(self.workspaces_area.height) / 2).max(1) as isize;
        match key.code {
            KeyCode::Esc => {
                if self.workspace_search.active() {
                    self.workspace_search.clear_committed();
                    self.workspace_search_miss = false;
                } else if self.workspace_query.active() {
                    self.workspace_query.clear_committed();
                    let rows = self.filtered_workspace_rows();
                    self.align_workspace_cursor(&rows);
                } else {
                    self.sidebar_focus = None;
                }
            }
            KeyCode::Char('q') => self.sidebar_focus = None,
            KeyCode::Up | KeyCode::Char('k') => {
                Self::move_sidebar_cursor(&mut self.workspace_cursor, order.len(), -1);
                self.remember_workspace_selection(&order);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                Self::move_sidebar_cursor(&mut self.workspace_cursor, order.len(), 1);
                self.remember_workspace_selection(&order);
            }
            KeyCode::PageUp => {
                Self::move_sidebar_cursor(&mut self.workspace_cursor, order.len(), -page);
                self.remember_workspace_selection(&order);
            }
            KeyCode::PageDown => {
                Self::move_sidebar_cursor(&mut self.workspace_cursor, order.len(), page);
                self.remember_workspace_selection(&order);
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.workspace_cursor = 0;
                self.remember_workspace_selection(&order);
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.workspace_cursor = order.len().saturating_sub(1);
                self.remember_workspace_selection(&order);
            }
            KeyCode::Enter => {
                if let Some(&(workspace, _)) = order.get(self.workspace_cursor) {
                    if self.workspace_row_selected(workspace) {
                        if let Some(workspace) = self.workspaces.get(workspace) {
                            let tab = workspace.active_tab;
                            let pane = workspace.tabs[tab].layout.focus;
                            let index = order[self.workspace_cursor].0;
                            self.focus_location(index, tab, pane);
                            self.sidebar_focus = None;
                        }
                    }
                }
            }
            KeyCode::Char('a') => {
                if let Some(&(workspace, _)) = order.get(self.workspace_cursor) {
                    if !self.workspace_row_selected(workspace) {
                        return true;
                    }
                    let anchor = self
                        .ws_rects
                        .iter()
                        .find(|(index, _)| *index == workspace)
                        .map(|(_, rect)| (rect.x.saturating_add(2), rect.y))
                        .unwrap_or((
                            self.workspaces_area.x.saturating_add(2),
                            self.workspaces_area.y,
                        ));
                    self.open_ws_menu(workspace, anchor.0, anchor.1);
                    if let Some(menu) = self.ws_menu.as_mut() {
                        menu.selected = Some(0);
                    }
                }
            }
            _ => {}
        }
        true
    }

    /// Keyboard navigation for AGENTS. `/` searches the rows that remain after
    /// scope, All/Active, and `\`. `\` hides non-matching rows. Lowercase `f`
    /// changes All/Active and `s` changes workspace scope. Search cannot select
    /// the blocked-elsewhere attention row.
    pub fn handle_agents_key(&mut self, key: KeyEvent) -> bool {
        if self.agent_search.editing() {
            if self.prefix_while_editing(&key) {
                return true;
            }
            match dock_filter::edit_query(&mut self.agent_search, &key) {
                dock_filter::QueryEdit::Updated => self.locate_agent_search(true, true),
                dock_filter::QueryEdit::Canceled => {
                    self.agent_selected = self.agent_search_origin.clone();
                    let rows = self.filtered_agent_targets();
                    self.align_agent_cursor(&rows);
                    self.agent_search_miss = false;
                }
                dock_filter::QueryEdit::Committed | dock_filter::QueryEdit::Ignored => {}
            }
            return true;
        }
        if self.agent_query.editing() {
            if self.prefix_while_editing(&key) {
                return true;
            }
            match dock_filter::edit_query(&mut self.agent_query, &key) {
                dock_filter::QueryEdit::Updated
                | dock_filter::QueryEdit::Canceled
                | dock_filter::QueryEdit::Committed => {
                    let rows = self.filtered_agent_targets();
                    self.align_agent_cursor(&rows);
                }
                dock_filter::QueryEdit::Ignored => {}
            }
            return true;
        }
        if dock_filter::action_repeat(&key, &['a', 'f', 's'])
            || (is_key_repeat(&key)
                && (dock_filter::is_list_search_key(&key) || dock_filter::is_list_filter_key(&key)))
        {
            return true;
        }
        let rows = self.filtered_agent_targets();
        self.align_agent_cursor(&rows);
        if dock_filter::is_list_search_key(&key) {
            self.agent_search_origin = self.agent_selected.clone();
            self.agent_search_miss = false;
            self.agent_search.begin();
            return true;
        }
        if dock_filter::is_list_filter_key(&key) {
            self.agent_query.begin();
            return true;
        }
        match dock_filter::command_letter(&key) {
            Some('f') => {
                self.set_agents_filter(!self.agents_active_only);
                let rows = self.filtered_agent_targets();
                self.align_agent_cursor(&rows);
                return true;
            }
            Some('s') => {
                self.set_agents_scope(!self.agents_this_workspace);
                let rows = self.filtered_agent_targets();
                self.align_agent_cursor(&rows);
                return true;
            }
            _ => {}
        }
        if self.agent_search.active() {
            if let Some(forward) = dock_filter::search_step_key(&key) {
                self.locate_agent_search(forward, false);
                return true;
            }
        }
        let page = (usize::from(self.agents_area.height) / 2).max(1) as isize;
        match key.code {
            KeyCode::Esc => {
                if self.agent_search.active() {
                    self.agent_search.clear_committed();
                    self.agent_search_miss = false;
                } else if self.agent_query.active() {
                    self.agent_query.clear_committed();
                    let rows = self.filtered_agent_targets();
                    self.align_agent_cursor(&rows);
                } else {
                    self.sidebar_focus = None;
                }
            }
            KeyCode::Char('q') => self.sidebar_focus = None,
            KeyCode::Up | KeyCode::Char('k') => {
                Self::move_sidebar_cursor(&mut self.agent_cursor, rows.len(), -1);
                self.remember_agent_selection(&rows);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                Self::move_sidebar_cursor(&mut self.agent_cursor, rows.len(), 1);
                self.remember_agent_selection(&rows);
            }
            KeyCode::PageUp => {
                Self::move_sidebar_cursor(&mut self.agent_cursor, rows.len(), -page);
                self.remember_agent_selection(&rows);
            }
            KeyCode::PageDown => {
                Self::move_sidebar_cursor(&mut self.agent_cursor, rows.len(), page);
                self.remember_agent_selection(&rows);
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.agent_cursor = 0;
                self.remember_agent_selection(&rows);
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.agent_cursor = rows.len().saturating_sub(1);
                self.remember_agent_selection(&rows);
            }
            KeyCode::Enter => {
                if let Some(target) = rows.get(self.agent_cursor).cloned() {
                    if self.agent_row_selected(&target) {
                        self.sidebar_focus = None;
                        self.activate_agent_dock_target(target);
                    }
                }
            }
            KeyCode::Char('a') => {
                if let Some(target) = rows.get(self.agent_cursor).cloned() {
                    if self.agent_row_selected(&target) {
                        self.open_agent_dock_action(target);
                    }
                }
            }
            _ => {}
        }
        true
    }

    /// The configured prefix still leaves a dock, including while a query is
    /// being edited. The in-progress query is kept.
    pub(super) fn prefix_while_editing(&mut self, key: &KeyEvent) -> bool {
        if !self.prefix.matches(key) {
            return false;
        }
        self.workspace_query.commit();
        self.agent_query.commit();
        self.workspace_search.commit();
        self.agent_search.commit();
        self.sidebar_focus = None;
        self.mode = Mode::Prefix;
        true
    }

    pub(super) fn activate_agent_dock_target(&mut self, target: AgentDockTarget) {
        match target {
            AgentDockTarget::Live(pane) | AgentDockTarget::Elsewhere(pane) => {
                self.focus_pane_global(pane)
            }
            AgentDockTarget::Automation(id) => self.open_automation_detail(&id),
            AgentDockTarget::Session(index) => self.resume_session(index),
        }
    }

    pub(super) fn open_agent_dock_action(&mut self, target: AgentDockTarget) {
        match target {
            AgentDockTarget::Live(pane) => {
                let anchor = self
                    .agent_rects
                    .iter()
                    .find(|(id, _)| *id == pane)
                    .map(|(_, rect)| (rect.x.saturating_add(2), rect.y))
                    .unwrap_or((self.agents_area.x.saturating_add(2), self.agents_area.y));
                self.open_agent_menu(AgentTarget::Live(pane), anchor.0, anchor.1);
                if let Some(menu) = self.agent_menu.as_mut() {
                    menu.selected = Some(0);
                }
            }
            AgentDockTarget::Session(index) => {
                let anchor = self
                    .session_rects
                    .iter()
                    .find(|(session, _)| *session == index)
                    .map(|(_, rect)| (rect.x.saturating_add(2), rect.y))
                    .unwrap_or((self.agents_area.x.saturating_add(2), self.agents_area.y));
                self.open_agent_menu(AgentTarget::Session(index), anchor.0, anchor.1);
                if let Some(menu) = self.agent_menu.as_mut() {
                    menu.selected = Some(0);
                }
            }
            AgentDockTarget::Automation(id) => self.open_automation_detail(&id),
            AgentDockTarget::Elsewhere(pane) => self.focus_pane_global(pane),
        }
    }

    /// Every mounted dock in display order: left sidebar top→bottom, then right.
    pub fn docks_flat(&self) -> Vec<DockKind> {
        let mut v = self.sidebars.left.docks.clone();
        v.extend(self.sidebars.right.docks.clone());
        v
    }

    /// Move a dock to `target` (removed from its current side, appended to the
    /// target's end) and persist. A no-op if it is already the only place.
    ///
    /// Returns `false` without changing anything when `target` is already full
    /// (`MAX_DOCKS_PER_SIDE`, docs/29): the dock keeps its current spot and a toast
    /// asks the user to free a slot, rather than silently dropping it or overflowing
    /// the side. Placing a dock onto the side it already occupies is never "full".
    pub fn move_dock(&mut self, kind: &DockKind, target: Side) -> bool {
        let dst = self.sidebars.get(target);
        // Already there: honour the no-op. Removing and re-appending would
        // push the dock to the bottom of its stack and, now that weights
        // follow dock identity, swap its share for the average of the rest.
        if dst.has(kind) {
            return true;
        }
        if dst.docks.len() >= MAX_DOCKS_PER_SIDE {
            let msg = self.catalog.sidebar_full;
            self.show_toast(msg);
            return false;
        }
        for side in [Side::Left, Side::Right] {
            self.sidebars.get_mut(side).remove_dock(kind);
        }
        self.sidebars.get_mut(target).push_dock(kind.clone());
        if kind == &DockKind::Files {
            self.sidebars.files_side = target;
        }
        // Placing a module dock on a side is the user opting it back in, so clear
        // any explicit "off" flag (the inverse of `unmount_dock`).
        if let DockKind::Module(id) = kind {
            self.config.docks_off.retain(|d| d != id);
        }
        self.save_sidebars();
        true
    }

    /// The "off" state (docs/29): remove a dock from both sidebars so it shows
    /// nowhere, without dropping any module content cache (it stays in the
    /// registry and can be re-placed). Persists.
    pub fn unmount_dock(&mut self, kind: &DockKind) {
        if matches!(
            (self.sidebar_focus, kind),
            (Some(SidebarListFocus::Workspaces), DockKind::Workspaces)
                | (Some(SidebarListFocus::Agents), DockKind::Agents)
        ) {
            self.sidebar_focus = None;
        }
        for side in [Side::Left, Side::Right] {
            self.sidebars.get_mut(side).remove_dock(kind);
        }
        // Remember an explicit "off" for a module dock so its own `ui.dock.push`
        // (startup / `workspace.created` / a refresh) can't resurrect it on the
        // next push or restart — without this, "off" is indistinguishable from
        // "never placed" and `push_module_dock` re-mounts it on its default side.
        if let DockKind::Module(id) = kind {
            if !self.config.docks_off.iter().any(|d| d == id) {
                self.config.docks_off.push(id.clone());
            }
        }
        self.save_sidebars();
    }

    /// Human label for a dock (localized for built-ins; the module dock's title
    /// for modules).
    pub fn dock_label(&self, kind: &DockKind) -> String {
        match kind {
            DockKind::Workspaces => self.catalog.workspaces.to_string(),
            DockKind::Agents => self.catalog.agents.to_string(),
            DockKind::Files => self.catalog.files.to_string(),
            DockKind::Module(id) => self.module_dock_title(id),
        }
    }

    /// A module dock's title: its pushed/cached title, else the title declared in
    /// an installed module's manifest, else the id (docs/29, DOCK-4).
    pub fn module_dock_title(&self, id: &str) -> String {
        if let Some(d) = self.module_docks.get(id) {
            return d.title.clone();
        }
        for m in &self.modules.modules {
            if let Some(d) = m.manifest.docks.iter().find(|d| d.id == id) {
                return d.title.clone();
            }
        }
        id.to_string()
    }

    /// The **dock registry** (docs/29): every dock the settings can place —
    /// built-ins plus every dock declared by an installed, runnable module, then
    /// live/configured fallback docks sorted by id. The fallback order is
    /// deliberately independent from sidebar placement: moving a dock appends it
    /// on that side, but must not move its Settings row under the pointer.
    /// Deduplicated, built-ins first. Its current side is `sidebars.side_of(kind)`
    /// (`None` = not placed yet).
    pub fn available_docks(&self) -> Vec<DockKind> {
        let mut v = vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files];
        for m in self.modules.modules.iter().filter(|m| m.is_runnable()) {
            for d in &m.manifest.docks {
                let k = DockKind::Module(d.id.clone());
                if !v.contains(&k) {
                    v.push(k);
                }
            }
        }

        // A live API dock can exist without a currently-runnable declaration,
        // and an explicitly-off stale dock exists only in `docks_off`. Keep all
        // of them placeable, but sort this fallback set instead of deriving its
        // order from left/right sidebar vectors that placement mutates.
        let mut fallback: Vec<DockKind> = self
            .module_docks
            .keys()
            .chain(self.config.docks_off.iter())
            .map(|id| DockKind::Module(id.clone()))
            .chain(self.docks_flat())
            .collect();
        fallback.sort_by(|a, b| a.id().cmp(b.id()));
        fallback.dedup();
        for k in fallback {
            if !v.contains(&k) {
                v.push(k);
            }
        }
        v
    }

    /// Cache a module dock's content (`ui.dock.push`) and, the first time, mount
    /// it into `placement` so it appears without the user wiring it up (docs/29,
    /// DOCK-4). Subsequent pushes only refresh the rows/title.
    pub fn push_module_dock(
        &mut self,
        id: &str,
        title: Option<String>,
        placement: Side,
        rows: Vec<DockRow>,
    ) {
        let entry = self
            .module_docks
            .entry(id.to_string())
            .or_insert_with(|| ModuleDock {
                title: id.to_string(),
                rows: Vec::new(),
            });
        if let Some(tt) = title {
            entry.title = tt;
        }
        entry.rows = rows;
        let kind = DockKind::Module(id.to_string());
        // Auto-mount to the module's default side only if the user has not turned
        // it off, it is not already placed, and the side has a free slot;
        // otherwise the dock stays "off" (cached, placeable from Settings). The
        // `docks_off` check is what stops a re-push (startup / `workspace.created`
        // / refresh) from resurrecting a dock the user turned off (docs/29). We
        // check room here rather than letting `move_dock` reject it, so a module
        // pushing on startup never flashes the "sidebar full" toast at the user.
        let off = self.config.docks_off.iter().any(|d| d == id);
        if !off && self.sidebars.side_of(&kind).is_none() && self.sidebars.has_room(placement) {
            self.move_dock(&kind, placement);
        }
    }

    /// Remove module docks (by id) from both sidebars and drop their cache — on
    /// module disable / unlink / uninstall (docs/29, DOCK-4).
    pub fn remove_module_docks(&mut self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        for id in ids {
            let kind = DockKind::Module(id.clone());
            for side in [Side::Left, Side::Right] {
                self.sidebars.get_mut(side).remove_dock(&kind);
            }
            self.module_docks.remove(id);
        }
        self.save_sidebars();
    }
}
