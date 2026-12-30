use super::*;

/// A right-click context menu on a WORKSPACES row: rename / worktree / close the
/// node. Opened by right-clicking a workspace in the sidebar.
pub struct WsMenu {
    /// Stable target identity. Workspace indices shift when another workspace
    /// is closed through the API while this menu is open.
    pub workspace_id: String,
    /// Whether the target was a Git repository when the menu opened. Repository
    /// detection launches `git`, so snapshot it once instead of doing process
    /// I/O on every frame while the popup is visible.
    pub is_repo: bool,
    /// Top-left corner of the popup (the click point, clamped to fit on screen).
    pub anchor: (u16, u16),
    /// Each visible item + its clickable rect, filled in by the renderer.
    pub items: Vec<(WsMenuItem, Rect)>,
    /// Keyboard-selected rendered item. Mouse-opened menus start without one.
    pub selected: Option<usize>,
    /// Module actions offered here, snapshotted when the menu opened (docs/13
    /// §3.8) so a registry change mid-menu can't shift what a click runs.
    pub module_actions: Vec<ModuleMenuAction>,
    /// Whether the Quick Actions submenu is open. Hovering its parent row, or
    /// pressing the key that opens it, sets this.
    pub quick_open: bool,
    /// The Quick Actions rows + their clickable rects, filled in by the renderer.
    pub quick_rects: Vec<(WsMenuItem, Rect)>,
    /// Keyboard cursor inside the Quick Actions submenu, while it is open.
    pub quick_selected: Option<usize>,
}

/// An action offered by the workspace context menu. Worktree / git actions only
/// appear for nodes inside a git repo. `Divider` is a non-interactive separator.
/// `Module(i)` is the `i`-th module action declaring `contexts = ["workspace"]`
/// (docs/13 §3.8), resolved against the live registry when clicked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WsMenuItem {
    Pin,
    Unpin,
    /// Toggle the persisted cwd line for every WORKSPACES row.
    TogglePath,
    /// Parent row of the Quick Actions submenu, which holds the copy rows so the
    /// top level stays compact.
    QuickActions,
    /// Copy the right-clicked node's cwd to the client clipboard.
    CopyPath,
    /// Copy the right-clicked node's git branch. Only offered when it has one.
    CopyBranch,
    Close,
    Rename,
    /// Delete a **linked worktree** and its files (git worktree remove + folder).
    /// Only offered for worktree nodes, never a main checkout / plain workspace.
    DeleteWorktree,
    NewWorktree,
    OpenWorktree,
    Divider,
    OpenGit,
    OpenOrch,
    /// Open the Mission Control dashboard for this node (docs/54).
    OpenMission,
    Module(usize),
}

/// The workspace-rename modal: like [`TabRename`] but for a node's **label** (the
/// folder on disk is never touched). Pre-filled with the current name.
pub struct WsRename {
    /// Stable target identity. Workspace indices can shift while the modal is
    /// open if another workspace closes through the API.
    pub workspace_id: String,
    pub buffer: String,
    /// Caret as a char index into `buffer` (see [`line_edit`]).
    pub cursor: usize,
}

/// Cap a custom workspace name (same reasoning as [`TAB_NAME_MAX`]). Shared
/// with the CLI so local validation and the socket mutation agree.
pub(crate) const WS_NAME_MAX: usize = 40;

impl App {
    // ── workspace context menu (right-click a WORKSPACES row) ──

    /// Open the workspace context menu for row `index`, anchored at the cursor.
    pub fn open_ws_menu(&mut self, index: usize, col: u16, row: u16) {
        if index < self.workspaces.len() {
            let is_repo = crate::git::local::is_repo(&self.workspaces[index].cwd);
            self.ws_menu = Some(WsMenu {
                workspace_id: self.workspaces[index].id.clone(),
                is_repo,
                anchor: (col, row),
                items: Vec::new(),
                selected: None,
                module_actions: self.module_menu_actions("workspace"),
                quick_open: false,
                quick_rects: Vec::new(),
                quick_selected: None,
            });
        }
    }

    /// The items shown for workspace `index`, in render order: node actions
    /// (close / rename / worktrees) above a divider, then the open-tab actions
    /// (git / orch). The copy rows live one level down, under `QuickActions`, so
    /// the top level stays short. Worktree + git actions only appear for nodes in
    /// a git repo.
    pub fn ws_menu_items(&self, index: usize) -> Vec<WsMenuItem> {
        let ws = self.workspaces.get(index);
        let is_repo = self
            .ws_menu
            .as_ref()
            .filter(|menu| {
                ws.is_some_and(|workspace| workspace.id.as_str() == menu.workspace_id.as_str())
            })
            .map(|menu| menu.is_repo)
            // Keep this helper useful to callers that inspect rows before
            // opening a menu. The renderer always takes the cached branch.
            .unwrap_or_else(|| ws.is_some_and(|w| crate::git::local::is_repo(&w.cwd)));
        // A linked worktree (a `git worktree add` checkout) can be deleted; a main
        // checkout or plain workspace cannot — only closed.
        let is_worktree = ws
            .and_then(|w| w.worktree.as_ref())
            .is_some_and(|m| m.linked);
        let pin = if ws.is_some_and(|w| w.pinned) {
            WsMenuItem::Unpin
        } else {
            WsMenuItem::Pin
        };
        let mut items = vec![
            WsMenuItem::Close,
            WsMenuItem::Rename,
            pin,
            WsMenuItem::TogglePath,
            WsMenuItem::QuickActions,
        ];
        if is_worktree {
            items.push(WsMenuItem::DeleteWorktree);
        }
        if is_repo {
            items.push(WsMenuItem::NewWorktree);
            items.push(WsMenuItem::OpenWorktree);
        }
        items.push(WsMenuItem::Divider);
        if is_repo {
            items.push(WsMenuItem::OpenGit);
        }
        items.push(WsMenuItem::OpenOrch);
        items.push(WsMenuItem::OpenMission);
        // Module actions declaring `contexts = ["workspace"]`, below a divider.
        let extras = self.ws_menu.as_ref().map_or(0, |m| m.module_actions.len());
        if extras > 0 {
            items.push(WsMenuItem::Divider);
            items.extend((0..extras).map(WsMenuItem::Module));
        }
        items
    }

    /// The rows inside the Quick Actions submenu for workspace `index`, in render
    /// order. Copy Branch only appears when the node has a value to copy, so the
    /// submenu never offers a dead click.
    pub fn ws_quick_actions(&self, index: usize) -> Vec<WsMenuItem> {
        let mut items = vec![WsMenuItem::CopyPath];
        // No subprocess: `branch` is already refreshed from `.git/HEAD`, and a
        // detached HEAD stores a short SHA, so any value is worth copying.
        if self
            .workspaces
            .get(index)
            .and_then(|w| w.branch.as_deref())
            .is_some_and(|branch| !branch.is_empty())
        {
            items.push(WsMenuItem::CopyBranch);
        }
        items
    }

    /// Resolve the open menu's stable target after any API-driven workspace
    /// mutation. A missing target means the menu is stale and must be dismissed.
    pub fn ws_menu_target_index(&self) -> Option<usize> {
        let target = &self.ws_menu.as_ref()?.workspace_id;
        self.workspaces
            .iter()
            .position(|workspace| workspace.id == *target)
    }

    /// A click inside the open context menu: run the hit row, else dismiss. The
    /// Quick Actions submenu is tested first because it overlaps the parent.
    pub fn ws_menu_click(&mut self, col: u16, row: u16) {
        let in_rect = |r: &Rect| col >= r.x && col < r.right() && row >= r.y && row < r.bottom();
        let quick_hit = self.ws_menu.as_ref().and_then(|m| {
            m.quick_rects
                .iter()
                .find(|(_, r)| in_rect(r))
                .map(|(it, _)| *it)
        });
        if let Some(it) = quick_hit {
            self.ws_menu_action(it);
            return;
        }
        let hit = self
            .ws_menu
            .as_ref()
            .and_then(|m| m.items.iter().find(|(_, r)| in_rect(r)).map(|(it, _)| *it));
        match hit {
            Some(WsMenuItem::QuickActions) => {
                if let Some(menu) = self.ws_menu.as_mut() {
                    menu.quick_open = true;
                }
            }
            Some(WsMenuItem::Divider) => {} // non-interactive; keep the menu open
            Some(it) => self.ws_menu_action(it),
            None => self.ws_menu = None, // click outside dismisses
        }
    }

    /// Run a context-menu action for the menu's target, then close the menu.
    pub fn ws_menu_action(&mut self, item: WsMenuItem) {
        let Some((workspace_id, actions)) = self
            .ws_menu
            .as_ref()
            .map(|m| (m.workspace_id.clone(), m.module_actions.clone()))
        else {
            return;
        };
        self.ws_menu = None;
        let Some(index) = self
            .workspaces
            .iter()
            .position(|workspace| workspace.id == workspace_id)
        else {
            return;
        };
        let cwd = self.workspaces.get(index).map(|w| w.cwd.clone());
        let branch = self.workspaces.get(index).and_then(|w| w.branch.clone());
        match item {
            // A parent row only opens its submenu, which the click and key paths
            // handle; nothing to run here.
            WsMenuItem::QuickActions | WsMenuItem::Divider => {}
            // Pin/Unpin the right-clicked node: float it to the top of the list
            // (docs), persisted across restarts.
            WsMenuItem::Pin | WsMenuItem::Unpin => {
                let _ = self.set_workspace_pinned(index, item == WsMenuItem::Pin);
            }
            WsMenuItem::TogglePath => {
                self.config.layout.workspace_paths = !self.config.layout.workspace_paths;
                // A machine-aware client owns one combined Local/Machines
                // Workspaces shell. Its per-client state is captured by the
                // server after input dispatch and broadcast to every endpoint;
                // do not leak that display preference into one server's
                // persistent configuration.
                if !self.client_sidebar_input {
                    self.persist_config();
                }
            }
            // The right-clicked node, which needn't be the focused one.
            WsMenuItem::Module(i) => {
                if let Some(a) = actions.get(i).cloned() {
                    self.run_module_menu_action("workspace", a, Target::workspace(index));
                }
            }
            WsMenuItem::CopyPath => {
                if let Some(cwd) = cwd {
                    self.pending_clipboard = Some(cwd.to_string_lossy().into_owned());
                }
            }
            WsMenuItem::CopyBranch => {
                if let Some(branch) = branch.filter(|branch| !branch.is_empty()) {
                    self.pending_clipboard = Some(branch);
                }
            }
            WsMenuItem::Rename => self.open_ws_rename(index),
            WsMenuItem::Close => self.close_workspace(index),
            // Destructive: arm the confirm modal rather than delete immediately.
            WsMenuItem::DeleteWorktree => self.worktree_delete = Some(workspace_id),
            WsMenuItem::NewWorktree => {
                if let Some(cwd) = cwd.filter(|p| crate::git::local::is_repo(p)) {
                    self.worktree_repo = Some(cwd);
                    self.worktree_prompt = Some(String::new());
                    self.worktree_error = None;
                }
            }
            // No repo check here: it would run git on the loop, and the worker
            // reports "not a git repository" in the modal anyway.
            WsMenuItem::OpenWorktree => {
                if let Some(cwd) = cwd {
                    self.open_worktree_list(&cwd);
                }
            }
            // Both switch to the node first, then open (or focus) its dashboard.
            WsMenuItem::OpenGit => self.open_git_tab(index), // no-op for non-repos
            WsMenuItem::OpenOrch => {
                if index < self.workspaces.len() {
                    self.active_ws = index;
                    self.open_orch_board();
                }
            }
            WsMenuItem::OpenMission => self.open_mission_control(index),
        }
    }

    /// Open the rename modal for workspace `index`, pre-filled with its label.
    pub fn open_ws_rename(&mut self, index: usize) {
        if let Some(w) = self.workspaces.get(index) {
            self.ws_rename = Some(WsRename {
                workspace_id: w.id.clone(),
                buffer: w.name.clone(),
                cursor: w.name.chars().count(),
            });
        }
    }

    /// Key handling while the workspace-rename modal is open (mirrors tab rename).
    /// `Enter` commits a non-empty name (the on-disk folder is never renamed);
    /// `Esc` cancels.
    pub fn handle_ws_rename_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.ws_rename = None,
            KeyCode::Enter => {
                if let Some(r) = self.ws_rename.take() {
                    if let Some(index) = self
                        .workspaces
                        .iter()
                        .position(|workspace| workspace.id == r.workspace_id)
                    {
                        let _ = self.rename_workspace(index, &r.buffer);
                    }
                }
            }
            _ => {
                if let Some(r) = self.ws_rename.as_mut() {
                    line_edit::edit_line(&mut r.buffer, &mut r.cursor, key, WS_NAME_MAX, |_| true);
                }
            }
        }
    }

    /// Keyboard navigation for the workspace context menu. Dividers are skipped;
    /// mouse-opened menus acquire a selection on the first navigation key.
    pub fn handle_ws_menu_key(&mut self, key: KeyEvent) {
        // A stationary pointer over a different row must not undo keyboard
        // navigation when the popup is drawn again.
        self.hover = None;
        let Some(index) = self.ws_menu_target_index() else {
            self.ws_menu = None;
            return;
        };
        let items = self.ws_menu_items(index);
        let quick = self.ws_quick_actions(index);
        // While the submenu is open it owns the navigation keys, so a keyboard
        // user can reach the copy rows the mouse opens by hovering.
        if self.ws_menu.as_ref().is_some_and(|menu| menu.quick_open) && !quick.is_empty() {
            match key.code {
                KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => {
                    if let Some(menu) = self.ws_menu.as_mut() {
                        menu.quick_open = false;
                        menu.quick_selected = None;
                    }
                    return;
                }
                KeyCode::Down | KeyCode::Char('j') | KeyCode::Up | KeyCode::Char('k') => {
                    let current = self.ws_menu.as_ref().and_then(|menu| menu.quick_selected);
                    let next = if matches!(key.code, KeyCode::Up | KeyCode::Char('k')) {
                        current
                            .map(|position| position.checked_sub(1).unwrap_or(quick.len() - 1))
                            .unwrap_or(quick.len() - 1)
                    } else {
                        current.map_or(0, |position| (position + 1) % quick.len())
                    };
                    if let Some(menu) = self.ws_menu.as_mut() {
                        menu.quick_selected = Some(next);
                    }
                    return;
                }
                KeyCode::Enter => {
                    if let Some(item) = self
                        .ws_menu
                        .as_ref()
                        .and_then(|menu| menu.quick_selected)
                        .and_then(|position| quick.get(position))
                        .copied()
                    {
                        self.ws_menu_action(item);
                    }
                    return;
                }
                // Already open, so the "open the submenu" keys must not fall
                // through and reset the cursor to the first row.
                KeyCode::Right | KeyCode::Char('l') => return,
                _ => {}
            }
        }
        let selectable: Vec<usize> = items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| (*item != WsMenuItem::Divider).then_some(index))
            .collect();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.ws_menu = None,
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Up | KeyCode::Char('k') => {
                if selectable.is_empty() {
                    return;
                }
                let current = self
                    .ws_menu
                    .as_ref()
                    .and_then(|menu| menu.selected)
                    .and_then(|selected| selectable.iter().position(|index| *index == selected));
                let next = if matches!(key.code, KeyCode::Up | KeyCode::Char('k')) {
                    current
                        .map(|position| position.checked_sub(1).unwrap_or(selectable.len() - 1))
                        .unwrap_or(selectable.len() - 1)
                } else {
                    current.map_or(0, |position| (position + 1) % selectable.len())
                };
                if let Some(menu) = self.ws_menu.as_mut() {
                    menu.selected = Some(selectable[next]);
                }
            }
            KeyCode::Enter => {
                let selected = self.ws_menu.as_ref().and_then(|menu| menu.selected);
                match selected.and_then(|index| items.get(index)).copied() {
                    Some(WsMenuItem::QuickActions) if !quick.is_empty() => {
                        if let Some(menu) = self.ws_menu.as_mut() {
                            menu.quick_open = true;
                            menu.quick_selected = Some(0);
                        }
                    }
                    Some(item) => self.ws_menu_action(item),
                    None => {}
                }
            }
            // Right / `l` only opens the submenu; other rows ignore it, so a
            // stray `l` can never run an action.
            KeyCode::Right | KeyCode::Char('l') => {
                let on_parent = self
                    .ws_menu
                    .as_ref()
                    .and_then(|menu| menu.selected)
                    .and_then(|index| items.get(index))
                    .is_some_and(|item| *item == WsMenuItem::QuickActions);
                if on_parent && !quick.is_empty() {
                    if let Some(menu) = self.ws_menu.as_mut() {
                        menu.quick_open = true;
                        menu.quick_selected = Some(0);
                    }
                }
            }
            _ => {}
        }
    }
}
