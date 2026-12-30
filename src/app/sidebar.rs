use super::*;

/// Sidebar width in columns. `sidebar_width` is adjustable at runtime and in the
/// Settings → Layout tab; these bound it. Colors come from the `Theme`, also
/// selectable in Settings → Theme (see docs/15).
pub const SIDEBAR_WIDTH_DEFAULT: u16 = 26;

pub const SIDEBAR_WIDTH_MIN: u16 = 18;

pub const SIDEBAR_WIDTH_MAX: u16 = 44;

/// The most docks a single sidebar may hold (docs/29). A side that is full rejects
/// further placements — the dock stays where it was and the user rearranges in
/// Settings → Layout. Overflow in a loaded config is truncated to "off". (If this
/// changes, the `sidebar_full` toast copy in `i18n` stays number-free on purpose.)
pub const MAX_DOCKS_PER_SIDE: usize = 3;

/// A relocatable sidebar section (docs/29). Built-ins are `Workspaces` and
/// `Agents`; `Module` is reserved for extension-contributed docks (DOCK-4).
/// Deliberately distinct from a *pane* (a terminal tile).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum DockKind {
    Workspaces,
    Agents,
    /// The native file tree of the active node (docs/38).
    Files,
    Module(String),
}

/// A built-in sidebar list that currently owns normal-mode keyboard input.
/// Pane focus stays unchanged so Esc/q can return directly to the terminal.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SidebarListFocus {
    Workspaces,
    Agents,
}

/// One row in the AGENTS dock's keyboard projection, in rendered order.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum AgentDockTarget {
    Live(PaneId),
    Automation(String),
    Session(usize),
    Elsewhere(PaneId),
}

impl DockKind {
    /// Stable id used in `config.json` and the UHP.
    pub fn id(&self) -> &str {
        match self {
            DockKind::Workspaces => "workspaces",
            DockKind::Agents => "agents",
            DockKind::Files => "files",
            DockKind::Module(id) => id,
        }
    }

    /// Parse a config/API id back into a built-in dock. Module ids resolve to
    /// `Module(id)`; the caller validates against installed modules.
    pub fn from_id(id: &str) -> DockKind {
        match id {
            "workspaces" => DockKind::Workspaces,
            "agents" => DockKind::Agents,
            "files" => DockKind::Files,
            other => DockKind::Module(other.to_string()),
        }
    }
}

/// Which sidebar a dock lives in (docs/29).
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Left,
    Right,
}

/// One row a module pushes into its dock (docs/29, DOCK-4). `dot` is an optional
/// state name (`working`/`blocked`/`done`/`idle`) rendered as a coloured dot;
/// `action` is a module action id invoked when the row is clicked.
#[derive(Clone)]
pub struct DockRow {
    pub text: String,
    pub dot: Option<String>,
    /// Optional Luvus Bar tone name (`normal`/`muted`/`accent`/`success`/
    /// `warning`/`error`) for the row text. Absent keeps the default row
    /// colour, so every pre-existing module renders exactly as before.
    pub tone: Option<String>,
    /// Optional per-segment text with its own tone. When non-empty it is drawn
    /// instead of `text`, left to right, each span in its tone (or the row's
    /// `tone`, or the default row colour). `text` stays the plain fallback and
    /// what a click hands to the action as `LUVUS_MODULE_ROW_TEXT`.
    pub spans: Vec<DockSpan>,
    /// Action id to invoke when this row is clicked.
    pub action: Option<String>,
    /// Opaque per-row payload handed to that action as `LUVUS_MODULE_ROW_VALUE`
    /// — what turns a list of branches into a list of *buttons* (docs/13 §3.10).
    pub value: Option<String>,
    /// Extra actions offered when this row is **right-clicked** (docs/52).
    ///
    /// Empty — the default, and what every pre-existing module pushes — means the
    /// row has no context menu, exactly as before. luvus cannot infer a menu for
    /// a row it does not understand (unlike a FILES row, which is a path), so the
    /// module declares one per row: a device row can offer "flash this board"
    /// while a command row in the same dock offers nothing.
    pub menu: Vec<DockRowMenuItem>,
}

/// One coloured segment of a dock row's text (see [`DockRow::spans`]).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DockSpan {
    pub text: String,
    pub tone: Option<String>,
}

/// One entry in a dock row's right-click menu (docs/52). `destructive` only
/// tints the label — luvus does not confirm on the module's behalf.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DockRowMenuItem {
    pub title: String,
    /// Action id to invoke. Empty means a non-interactive divider.
    pub action: String,
    /// Payload for *this item*, overriding the row's `value` when present.
    ///
    /// The row's `value` says which thing the row is (a port, a branch); an
    /// item's says which variant of the action to run. Without it every entry
    /// in a menu would need its own action id — the same row-explosion the
    /// row-level `value` exists to prevent, one level down.
    pub value: Option<String>,
    pub destructive: bool,
}

impl DockRowMenuItem {
    pub fn is_divider(&self) -> bool {
        self.action.is_empty()
    }
}

/// A right-click context menu on a module dock row (docs/52).
///
/// Everything needed to run a click is **snapshotted here when the menu opens**,
/// never re-read from `module_docks` afterwards. Module dock rows are the most
/// volatile thing luvus renders — any `ui.dock.push` replaces the whole list, and
/// pollers do that on a timer — so indexing back into the live rows at click time
/// could run a *different* row's action. With `erase flash` on one of them, that
/// is a destructive mistake, not a cosmetic one.
pub struct DockMenu {
    pub dock_id: String,
    pub row_index: usize,
    /// Top-left corner of the popup (the click point, clamped to fit on screen).
    pub anchor: (u16, u16),
    /// The row's menu, snapshotted at open time.
    pub items: Vec<DockRowMenuItem>,
    /// The row's identity at open time, replayed into the action's env.
    pub row_text: String,
    pub row_value: Option<String>,
    /// Module that owns the dock, resolved at open time.
    pub owner: Option<String>,
}

/// A module-contributed dock's cached content (title + rows). luvus owns the
/// rendering; the module only pushes data via `ui.dock.push`.
#[derive(Clone)]
pub struct ModuleDock {
    pub title: String,
    pub rows: Vec<DockRow>,
}

/// One sidebar's live state: shown/hidden, width, and its ordered docks.
#[derive(Clone)]
pub struct SideState {
    pub visible: bool,
    pub width: u16,
    pub docks: Vec<DockKind>,
    /// Relative height share per mounted dock, parallel to `docks`. Empty means
    /// an equal split. Topology changes go through [`SideState::push_dock`] /
    /// [`SideState::remove_dock`], which keep this vector aligned by dock
    /// identity — or clear it when it was already unusable — so a stale list
    /// cannot be reassigned positionally. See [`SideState::dock_weights`].
    pub weights: Vec<u16>,
}

impl SideState {
    /// Load a sidebar. Dock ids beyond [`MAX_DOCKS_PER_SIDE`] are dropped.
    /// Weights are kept only when they already match the mounted docks
    /// one-for-one and every share is positive; any other list (wrong length
    /// after the cap truncation, or a zero) is discarded so it cannot be
    /// reassigned to different docks.
    pub(super) fn from_config(c: &crate::config::SideConfig) -> SideState {
        let mut docks: Vec<DockKind> = c.docks.iter().map(|s| DockKind::from_id(s)).collect();
        // Enforce the per-side cap on load: a hand-edited or pre-cap config with
        // more than `MAX_DOCKS_PER_SIDE` here keeps the first few; the overflow
        // falls to "off" (unmounted, still in the registry to re-place).
        docks.truncate(MAX_DOCKS_PER_SIDE);
        let weights =
            if c.dock_weights.len() == docks.len() && c.dock_weights.iter().all(|w| *w > 0) {
                c.dock_weights.clone()
            } else {
                Vec::new()
            };
        SideState {
            visible: c.visible,
            width: c.width.clamp(SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX),
            docks,
            weights,
        }
    }
    pub(super) fn to_config(&self) -> crate::config::SideConfig {
        crate::config::SideConfig {
            visible: self.visible,
            width: self.width,
            docks: self.docks.iter().map(|d| d.id().to_string()).collect(),
            dock_weights: self.weights.clone(),
        }
    }
    /// Height shares for the mounted docks, always exactly `docks.len()` long.
    ///
    /// Anything unusable — never set, gone stale because a dock was mounted or
    /// removed since, or containing a zero that would collapse a dock to
    /// nothing — falls back to an equal split rather than to a broken layout.
    pub fn dock_weights(&self) -> Vec<u16> {
        if self.weights.len() == self.docks.len() && self.weights.iter().all(|w| *w > 0) {
            self.weights.clone()
        } else {
            vec![1; self.docks.len()]
        }
    }
    /// True if this sidebar should occupy screen space (shown and non-empty).
    pub fn shown(&self) -> bool {
        self.visible && !self.docks.is_empty()
    }
    /// True if `kind` is mounted in this sidebar.
    pub fn has(&self, kind: &DockKind) -> bool {
        self.docks.contains(kind)
    }

    /// Remove every occurrence of `kind`, dropping the weight at the same
    /// index when the two vectors still line up. A stale or mismatched weight
    /// list is cleared instead of being left for a later positional truncate.
    pub fn remove_dock(&mut self, kind: &DockKind) {
        if self.weights.len() == self.docks.len() {
            let mut i = 0;
            while i < self.docks.len() {
                if self.docks[i] == *kind {
                    self.docks.remove(i);
                    self.weights.remove(i);
                } else {
                    i += 1;
                }
            }
        } else {
            self.docks.retain(|d| d != kind);
            self.weights.clear();
        }
    }

    /// Append `kind`. When the existing weights already describe the mounted
    /// docks, the new dock gets the rounded average of those shares (minimum 1)
    /// so it opens at a fair size instead of a sliver. Empty or unusable
    /// weights stay empty so [`SideState::dock_weights`] falls back to an even
    /// split.
    pub fn push_dock(&mut self, kind: DockKind) {
        let append_weight = !self.weights.is_empty()
            && self.weights.len() == self.docks.len()
            && self.weights.iter().all(|w| *w > 0);
        if append_weight {
            let sum: u32 = self.weights.iter().map(|w| u32::from(*w)).sum();
            let n = self.weights.len() as u32;
            let avg = sum.saturating_add(n / 2).checked_div(n).unwrap_or(1).max(1) as u16;
            self.weights.push(avg);
        } else {
            self.weights.clear();
        }
        self.docks.push(kind);
    }
}

/// The left + right sidebars and their docks (docs/29).
#[derive(Clone)]
pub struct Sidebars {
    pub left: SideState,
    pub right: SideState,
    /// Last explicit FILES placement. Unlike the mounted dock vectors, this
    /// survives turning FILES off so the toggle can restore the user's side.
    pub files_side: Side,
}

impl Sidebars {
    pub fn get(&self, side: Side) -> &SideState {
        match side {
            Side::Left => &self.left,
            Side::Right => &self.right,
        }
    }
    pub fn get_mut(&mut self, side: Side) -> &mut SideState {
        match side {
            Side::Left => &mut self.left,
            Side::Right => &mut self.right,
        }
    }
    pub(crate) fn from_config(cfg: &crate::config::SidebarsConfig) -> Sidebars {
        let left = SideState::from_config(&cfg.left);
        let right = SideState::from_config(&cfg.right);
        let files_side = if left.has(&DockKind::Files) {
            Side::Left
        } else if right.has(&DockKind::Files) {
            Side::Right
        } else {
            cfg.files_side.unwrap_or(Side::Left)
        };
        Sidebars {
            left,
            right,
            files_side,
        }
    }
    pub(crate) fn to_config(&self) -> crate::config::SidebarsConfig {
        crate::config::SidebarsConfig {
            left: self.left.to_config(),
            right: self.right.to_config(),
            files_side: Some(self.files_side),
        }
    }
    /// Whether `side` has a free dock slot (below `MAX_DOCKS_PER_SIDE`, docs/29).
    pub fn has_room(&self, side: Side) -> bool {
        self.get(side).docks.len() < MAX_DOCKS_PER_SIDE
    }
    /// Which side, if any, currently holds `kind`.
    pub fn side_of(&self, kind: &DockKind) -> Option<Side> {
        if self.left.has(kind) {
            Some(Side::Left)
        } else if self.right.has(kind) {
            Some(Side::Right)
        } else {
            None
        }
    }
}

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
        let page = (usize::from(self.active_frame.workspaces_area.height) / 2).max(1) as isize;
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
                        .active_frame
                        .ws_rects
                        .iter()
                        .find(|(index, _)| *index == workspace)
                        .map(|(_, rect)| (rect.x.saturating_add(2), rect.y))
                        .unwrap_or((
                            self.active_frame.workspaces_area.x.saturating_add(2),
                            self.active_frame.workspaces_area.y,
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
        let page = (usize::from(self.active_frame.agents_area.height) / 2).max(1) as isize;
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
                    .active_frame
                    .agent_rects
                    .iter()
                    .find(|(id, _)| *id == pane)
                    .map(|(_, rect)| (rect.x.saturating_add(2), rect.y))
                    .unwrap_or((
                        self.active_frame.agents_area.x.saturating_add(2),
                        self.active_frame.agents_area.y,
                    ));
                self.open_agent_menu(AgentTarget::Live(pane), anchor.0, anchor.1);
                if let Some(menu) = self.agent_menu.as_mut() {
                    menu.selected = Some(0);
                }
            }
            AgentDockTarget::Session(index) => {
                let anchor = self
                    .active_frame
                    .session_rects
                    .iter()
                    .find(|(session, _)| *session == index)
                    .map(|(_, rect)| (rect.x.saturating_add(2), rect.y))
                    .unwrap_or((
                        self.active_frame.agents_area.x.saturating_add(2),
                        self.active_frame.agents_area.y,
                    ));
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
