use super::*;

/// The tab-rename modal (docs/28): the tab being renamed + its editable buffer,
/// pre-filled with the current name. Opened from a pane tab's context menu.
pub struct TabRename {
    pub target: TabMenuTarget,
    pub buffer: String,
    /// Caret as a char index into `buffer` (see [`line_edit`]).
    pub cursor: usize,
}

/// Stable-enough identity for a tab context-menu target. A tab's complete leaf
/// set is unique inside a live session, including dashboard placeholder leaves.
/// Resolving this snapshot at click time prevents an intervening API reorder
/// from making the menu act on whichever tab later occupies the old index.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TabMenuTarget {
    pub workspace: usize,
    pub leaves: Vec<PaneId>,
}

/// A right-click context menu on a tab. Reorder availability and module actions
/// are snapshotted when it opens, while target identities are resolved against
/// the live tab order when the user clicks.
pub struct TabMenu {
    pub target: TabMenuTarget,
    pub anchor: (u16, u16),
    pub module_actions: Vec<ModuleMenuAction>,
    pub can_rename: bool,
    pub can_move_left: bool,
    pub can_move_right: bool,
    /// Every other tab, snapshotted for the Swap With submenu.
    pub swap_targets: Vec<(TabMenuTarget, String)>,
    pub swap_open: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TabMenuItem {
    Rename,
    MoveLeft,
    MoveRight,
    SwapWith,
    Divider,
    /// The `i`-th module action declaring `contexts = ["tab"]`.
    Module(usize),
}

/// Cap a custom tab name so a pathological paste can't bloat the session.
pub(crate) const TAB_NAME_MAX: usize = 40;

impl App {
    /// Open the rename modal for tab `index` (docs/28). No-op for the git/orch
    /// dashboards or the `+` button (index past the last tab).
    pub fn open_tab_rename(&mut self, index: usize) {
        let workspace = self.active_ws;
        if let Some(tab) = self.workspaces[workspace].tabs.get(index) {
            if tab.is_renameable() {
                let buffer = tab.name.clone().unwrap_or_default();
                if let Some(target) = self.tab_menu_target(workspace, index) {
                    let cursor = buffer.chars().count();
                    self.tab_rename = Some(TabRename {
                        target,
                        buffer,
                        cursor,
                    });
                }
            }
        }
    }

    /// Key handling while the tab-rename modal is open. `Enter` commits (an empty
    /// name clears the custom name, reverting to the number); `Esc` cancels.
    pub fn handle_tab_rename_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.tab_rename = None,
            KeyCode::Enter => {
                if let Some(r) = self.tab_rename.take() {
                    let target = self.resolve_tab_menu_target(&r.target);
                    if let Some((workspace, index)) = target {
                        let _ = self.rename_tab_in_workspace(workspace, index, &r.buffer);
                    } else {
                        self.show_toast(self.catalog.tab_changed_rename_cancelled);
                    }
                }
            }
            _ => {
                if let Some(r) = self.tab_rename.as_mut() {
                    line_edit::edit_line(&mut r.buffer, &mut r.cursor, key, TAB_NAME_MAX, |_| true);
                }
            }
        }
    }

    // ── tab context menu (right-click a tab) ──

    pub(super) fn tab_menu_target(&self, workspace: usize, index: usize) -> Option<TabMenuTarget> {
        let tab = self.workspaces.get(workspace)?.tabs.get(index)?;
        Some(TabMenuTarget {
            workspace,
            leaves: tab.layout.leaves(),
        })
    }

    pub(super) fn resolve_tab_menu_target(&self, target: &TabMenuTarget) -> Option<(usize, usize)> {
        let ws = self.workspaces.get(target.workspace)?;
        let index = ws
            .tabs
            .iter()
            .position(|tab| tab.layout.leaves() == target.leaves)?;
        Some((target.workspace, index))
    }

    pub(super) fn tab_menu_label(tab: &Tab, index: usize) -> String {
        if let Some(name) = tab.name.as_deref() {
            name.to_string()
        } else if tab.is_git() {
            "git".to_string()
        } else if tab.is_orch() {
            "orch".to_string()
        } else if tab.is_mission() {
            "ctrl".to_string()
        } else {
            format!("#{}", index + 1)
        }
    }

    pub(crate) fn close_tab_menu(&mut self) {
        self.tab_menu = None;
        self.active_frame.clear_tab_menu();
    }

    /// Open the context menu for the exact tab that was right-clicked. The `+`
    /// button shares `tab_rects`, so an index past the real tabs is rejected.
    pub fn open_tab_menu(&mut self, index: usize, col: u16, row: u16) {
        let workspace = self.active_ws;
        let Some(target) = self.tab_menu_target(workspace, index) else {
            return;
        };
        let ws = &self.workspaces[workspace];
        let tab = &ws.tabs[index];
        let can_rename = tab.is_renameable();
        let can_move_left = index > 0;
        let can_move_right = index + 1 < ws.tabs.len();
        let swap_targets = ws
            .tabs
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != index)
            .filter_map(|(other, tab)| {
                self.tab_menu_target(workspace, other)
                    .map(|target| (target, Self::tab_menu_label(tab, other)))
            })
            .collect();
        self.active_frame.clear_tab_menu();
        self.tab_menu = Some(TabMenu {
            target,
            anchor: (col, row),
            module_actions: self.module_menu_actions("tab"),
            can_rename,
            can_move_left,
            can_move_right,
            swap_targets,
            swap_open: false,
        });
    }

    /// Stable rows for the open tab menu. Availability is snapshotted at open so
    /// a background socket request cannot shift which action an old hitbox means.
    pub fn tab_menu_items(&self) -> Vec<TabMenuItem> {
        let Some(menu) = self.tab_menu.as_ref() else {
            return Vec::new();
        };
        let mut items = Vec::new();
        if menu.can_rename {
            items.push(TabMenuItem::Rename);
        }
        if menu.can_move_left {
            items.push(TabMenuItem::MoveLeft);
        }
        if menu.can_move_right {
            items.push(TabMenuItem::MoveRight);
        }
        if !menu.swap_targets.is_empty() {
            items.push(TabMenuItem::SwapWith);
        }
        if !menu.module_actions.is_empty() {
            if !items.is_empty() {
                items.push(TabMenuItem::Divider);
            }
            items.extend((0..menu.module_actions.len()).map(TabMenuItem::Module));
        }
        items
    }

    /// Route a click to the Swap With submenu or the main tab-menu rows.
    pub fn tab_menu_click(&mut self, col: u16, row: u16) {
        let Some(source) = self.tab_menu.as_ref().map(|menu| menu.target.clone()) else {
            return;
        };
        let in_rect = |r: &Rect| col >= r.x && col < r.right() && row >= r.y && row < r.bottom();
        let swap_hit = self
            .active_frame
            .tab_menu_swap_rects
            .iter()
            .find(|(_, rect)| in_rect(rect))
            .map(|(target, _)| (source, target.clone()));
        if let Some((source, target)) = swap_hit {
            self.close_tab_menu();
            let source = self.resolve_tab_menu_target(&source);
            let target = self.resolve_tab_menu_target(&target);
            match (source, target) {
                (Some((workspace, from)), Some((target_workspace, to)))
                    if workspace == target_workspace =>
                {
                    let _ = self.swap_tabs_in_workspace(workspace, from, to);
                }
                _ => self.show_toast(self.catalog.tab_changed_reopen_menu),
            }
            return;
        }

        let hit = self
            .active_frame
            .tab_menu_items
            .iter()
            .find(|(_, rect)| in_rect(rect))
            .map(|(item, _)| *item);
        match hit {
            Some(TabMenuItem::SwapWith) => {
                if let Some(menu) = self.tab_menu.as_mut() {
                    menu.swap_open = true;
                }
            }
            Some(TabMenuItem::Divider) => {}
            Some(item) => self.tab_menu_action(item),
            None => self.close_tab_menu(),
        }
    }

    /// Run a tab-menu action on the snapshotted tab, then close the menu.
    pub fn tab_menu_action(&mut self, item: TabMenuItem) {
        let Some((target, actions)) = self
            .tab_menu
            .as_ref()
            .map(|menu| (menu.target.clone(), menu.module_actions.clone()))
        else {
            return;
        };
        self.close_tab_menu();
        let Some((workspace, index)) = self.resolve_tab_menu_target(&target) else {
            self.show_toast(self.catalog.tab_changed_reopen_menu);
            return;
        };
        match item {
            TabMenuItem::Rename => {
                if workspace == self.active_ws {
                    self.open_tab_rename(index);
                }
            }
            TabMenuItem::MoveLeft => {
                if self
                    .move_tab_direction_in_workspace(workspace, index, TabMoveDirection::Left)
                    .is_err()
                {
                    self.show_toast(self.catalog.tab_cannot_move_left);
                }
            }
            TabMenuItem::MoveRight => {
                if self
                    .move_tab_direction_in_workspace(workspace, index, TabMoveDirection::Right)
                    .is_err()
                {
                    self.show_toast(self.catalog.tab_cannot_move_right);
                }
            }
            TabMenuItem::SwapWith | TabMenuItem::Divider => {}
            TabMenuItem::Module(i) => {
                if let Some(action) = actions.get(i).cloned() {
                    self.run_module_menu_action("tab", action, Target::tab(workspace, index));
                }
            }
        }
    }

    pub fn handle_tab_menu_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc {
            self.close_tab_menu();
        }
    }
}
