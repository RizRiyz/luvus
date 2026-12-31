use super::*;

/// What an [`AgentMenu`] targets: a resumable on-disk session (by list index),
/// a live agent pane, or an automation placeholder that does not currently own
/// a live pane.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum AgentTarget {
    Session(usize),
    Live(PaneId),
    Automation(String),
}

/// A right-click context menu on an AGENTS-list row. A resumable session offers
/// **Resume** (reopen) + **Close** (remove from the list); a live agent offers
/// pane actions; and a scheduled placeholder offers definition-safe automation
/// actions until it owns a live pane.
pub struct AgentMenu {
    pub target: AgentTarget,
    pub anchor: (u16, u16),
    /// Keyboard-selected rendered item. Mouse-opened menus start without one.
    pub selected: Option<usize>,
    /// Module actions offered here, snapshotted when the menu opened (docs/13 §3.8).
    pub module_actions: Vec<ModuleMenuAction>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AgentMenuItem {
    /// Toggle between all workspaces and the active workspace in the AGENTS dock.
    ToggleWorkspaceScope,
    Resume,
    /// "Rename" a live agent's pane (sets its live name). Live agents only.
    RenamePane,
    Close,
    AutomationDetails,
    AutomationRun,
    AutomationToggle,
    AutomationDelete,
    /// Pin a live agent to the top of the AGENTS list (per-session).
    Pin,
    Unpin,
    /// Toggle the persisted path/detail line for every AGENTS row.
    TogglePath,
    Divider,
    /// The `i`-th module action declaring `contexts = ["agent"]` (docs/13 §3.8).
    Module(usize),
}

impl AgentMenu {
    /// The built-in items for a given target, in render order.
    pub fn items_for(target: AgentTarget) -> Vec<AgentMenuItem> {
        match target {
            AgentTarget::Session(_) => vec![AgentMenuItem::Resume, AgentMenuItem::Close],
            AgentTarget::Live(_) => vec![AgentMenuItem::RenamePane, AgentMenuItem::Close],
            AgentTarget::Automation(_) => vec![
                AgentMenuItem::AutomationDetails,
                AgentMenuItem::AutomationRun,
                AgentMenuItem::AutomationToggle,
                AgentMenuItem::AutomationDelete,
            ],
        }
    }
}

impl App {
    /// The AGENTS-list context-menu items for `target`, plus module actions
    /// declaring `contexts = ["agent"]`.
    pub fn agent_menu_items(&self, target: AgentTarget) -> Vec<AgentMenuItem> {
        let mut items = AgentMenu::items_for(target.clone());
        // A live agent can be pinned to the top of the AGENTS list, below its
        // Rename/Close actions (per-session, since pane ids are reallocated).
        if let AgentTarget::Live(id) = target {
            items.push(if self.pinned_agents.contains(&id) {
                AgentMenuItem::Unpin
            } else {
                AgentMenuItem::Pin
            });
        }
        items.push(AgentMenuItem::TogglePath);
        items.push(AgentMenuItem::Divider);
        items.push(AgentMenuItem::ToggleWorkspaceScope);
        let extras = self
            .agent_menu
            .as_ref()
            .map_or(0, |m| m.module_actions.len());
        if extras > 0 {
            items.push(AgentMenuItem::Divider);
            items.extend((0..extras).map(AgentMenuItem::Module));
        }
        items
    }

    /// Set (`Some`) or clear (`None`) a pane's live name. One name per pane, one
    /// pane per name. Shared by `agent.name`, `pane name`, and the rename modal.
    pub fn set_agent_name(&mut self, pane: PaneId, name: Option<&str>) {
        match name {
            None => {
                self.agent_names.retain(|_, x| *x != pane);
            }
            Some(n) => {
                self.agent_names.retain(|k, x| k != n && *x != pane);
                self.agent_names.insert(n.to_string(), pane);
            }
        }
        // Persist the change so the name survives a restart (docs/06).
        self.session_dirty = true;
    }

    pub(crate) fn close_agent_menu(&mut self) {
        self.agent_menu = None;
        self.active_frame.clear_agent_menu();
    }

    /// Open the AGENTS-list context menu for `target`, anchored at the click.
    pub fn open_agent_menu(&mut self, target: AgentTarget, col: u16, row: u16) {
        // Only a live agent has a pane for an action to act on.
        let module_actions = match &target {
            AgentTarget::Live(_) => self.module_menu_actions("agent"),
            AgentTarget::Session(_) | AgentTarget::Automation(_) => Vec::new(),
        };
        self.active_frame.clear_agent_menu();
        self.agent_menu = Some(AgentMenu {
            target,
            anchor: (col, row),
            selected: None,
            module_actions,
        });
    }

    /// A click inside the open AGENTS menu: run the hit item, else dismiss.
    pub fn agent_menu_click(&mut self, col: u16, row: u16) {
        if self.agent_menu.is_none() {
            return;
        }
        let hit = self
            .active_frame
            .agent_menu_items
            .iter()
            .find(|(_, r)| col >= r.x && col < r.right() && row >= r.y && row < r.bottom())
            .map(|(it, _)| *it);
        match hit {
            Some(AgentMenuItem::Divider) => {} // non-interactive; keep the menu open
            Some(it) => self.agent_menu_action(it),
            None => self.close_agent_menu(), // click outside dismisses
        }
    }

    /// Run an AGENTS-menu action, then close the menu. Pane and automation
    /// actions remain distinct so a scheduled placeholder cannot mutate an
    /// unrelated live pane.
    pub fn agent_menu_action(&mut self, item: AgentMenuItem) {
        let Some((target, actions)) = self
            .agent_menu
            .as_ref()
            .map(|m| (m.target.clone(), m.module_actions.clone()))
        else {
            return;
        };
        self.close_agent_menu();
        match (item, target) {
            (AgentMenuItem::ToggleWorkspaceScope, _) => {
                self.set_agents_scope(!self.agents_this_workspace);
            }
            (AgentMenuItem::TogglePath, _) => {
                self.config.layout.agent_paths = !self.config.layout.agent_paths;
                self.persist_config();
            }
            (AgentMenuItem::Resume, AgentTarget::Session(i)) => self.resume_session(i),
            (AgentMenuItem::Close, AgentTarget::Session(i)) => self.dismiss_session(i),
            (AgentMenuItem::Close, AgentTarget::Live(id)) => {
                self.focus_pane_global(id); // switch to its tab so close targets it
                self.close_pane(id);
            }
            (AgentMenuItem::Close, AgentTarget::Automation(_)) => {}
            (AgentMenuItem::AutomationDetails, AgentTarget::Automation(id)) => {
                self.open_automation_detail(&id);
            }
            (AgentMenuItem::AutomationRun, AgentTarget::Automation(id)) => {
                self.orch_run_automation(&id);
            }
            (AgentMenuItem::AutomationToggle, AgentTarget::Automation(id)) => {
                self.orch_toggle_automation(&id);
            }
            (AgentMenuItem::AutomationDelete, AgentTarget::Automation(id)) => {
                self.orch_delete_automation(&id);
            }
            (AgentMenuItem::RenamePane, AgentTarget::Live(id)) => self.open_pane_rename(id),
            (AgentMenuItem::RenamePane, AgentTarget::Session(_) | AgentTarget::Automation(_)) => {}
            (AgentMenuItem::Pin, AgentTarget::Live(id)) => {
                self.pinned_agents.insert(id);
            }
            (AgentMenuItem::Unpin, AgentTarget::Live(id)) => {
                self.pinned_agents.remove(&id);
            }
            (
                AgentMenuItem::Pin | AgentMenuItem::Unpin,
                AgentTarget::Session(_) | AgentTarget::Automation(_),
            ) => {}
            (AgentMenuItem::Resume, AgentTarget::Live(_) | AgentTarget::Automation(_)) => {}
            (AgentMenuItem::Module(i), AgentTarget::Live(id)) => {
                if let Some(a) = actions.get(i).cloned() {
                    self.run_module_menu_action("agent", a, Target::pane(id));
                }
            }
            (AgentMenuItem::Module(_), AgentTarget::Session(_) | AgentTarget::Automation(_)) => {}
            (
                AgentMenuItem::AutomationDetails
                | AgentMenuItem::AutomationRun
                | AgentMenuItem::AutomationToggle
                | AgentMenuItem::AutomationDelete,
                AgentTarget::Session(_) | AgentTarget::Live(_),
            ) => {}
            (AgentMenuItem::Divider, _) => {}
        }
    }

    /// Keyboard navigation for the AGENTS menu, with the same wrapping and
    /// divider-skipping behavior as FILES and DIFF menus.
    pub fn handle_agent_menu_key(&mut self, key: KeyEvent) {
        let Some(target) = self.agent_menu.as_ref().map(|menu| menu.target.clone()) else {
            return;
        };
        let items = self.agent_menu_items(target);
        let selectable: Vec<usize> = items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| (*item != AgentMenuItem::Divider).then_some(index))
            .collect();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.close_agent_menu(),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Up | KeyCode::Char('k') => {
                if selectable.is_empty() {
                    return;
                }
                let current = self
                    .agent_menu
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
                if let Some(menu) = self.agent_menu.as_mut() {
                    menu.selected = Some(selectable[next]);
                }
            }
            KeyCode::Enter => {
                let selected = self.agent_menu.as_ref().and_then(|menu| menu.selected);
                if let Some(item) = selected.and_then(|index| items.get(index)).copied() {
                    self.agent_menu_action(item);
                }
            }
            _ => {}
        }
    }
}
