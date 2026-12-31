use super::*;

/// Right-click context menu on a named-session row (sessions switcher).
pub struct SessionMenu {
    pub name: String,
    pub anchor: (u16, u16),
    pub actions: Vec<SessionMenuItem>,
    /// Keyboard-selected rendered item. Mouse-opened menus start without one.
    pub selected: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SessionMenuItem {
    Start,
    Stop,
    Delete,
}

impl App {
    pub(crate) fn close_session_menu(&mut self) {
        self.session_menu = None;
        self.active_frame.clear_session_menu();
    }

    pub fn open_session_menu(
        &mut self,
        name: String,
        col: u16,
        row: u16,
        running: bool,
        current: bool,
    ) {
        self.active_frame.clear_session_menu();
        if current || self.pending_named_session_actions.contains_key(&name) {
            self.session_menu = None;
            return;
        }
        let actions = if running {
            vec![SessionMenuItem::Stop]
        } else {
            let mut actions = vec![SessionMenuItem::Start];
            if name != crate::session::DEFAULT_SESSION_NAME {
                actions.push(SessionMenuItem::Delete);
            }
            actions
        };
        self.session_menu = Some(SessionMenu {
            name,
            anchor: (col, row),
            actions,
            selected: None,
        });
    }

    pub fn open_session_menu_for_row(&mut self, index: usize, col: u16, row: u16) {
        let candidate = self
            .named_session_menu
            .as_ref()
            .filter(|menu| !menu.preparing && index > 0)
            .and_then(|menu| menu.rows.get(index - 1))
            .map(|row| (row.name.clone(), row.running, row.current));
        if let Some((name, running, current)) = candidate {
            self.open_session_menu(name, col, row, running, current);
        } else {
            self.close_session_menu();
        }
    }

    pub fn session_menu_click(&mut self, col: u16, row: u16) {
        if self.session_menu.is_none() {
            return;
        }
        let hit = self
            .active_frame
            .session_menu_items
            .iter()
            .find(|(_, r)| col >= r.x && col < r.right() && row >= r.y && row < r.bottom())
            .map(|(it, _)| *it);
        match hit {
            Some(it) => self.session_menu_action(it),
            None => self.close_session_menu(),
        }
    }

    pub fn session_menu_action(&mut self, item: SessionMenuItem) {
        let Some(menu) = self.session_menu.take() else {
            return;
        };
        self.active_frame.clear_session_menu();
        match item {
            SessionMenuItem::Start => self.prepare_named_session(menu.name, false),
            SessionMenuItem::Stop => self.stop_named_session(menu.name),
            SessionMenuItem::Delete => self.session_delete_confirm = Some(menu.name),
        }
    }

    pub fn handle_session_menu_key(&mut self, key: KeyEvent) {
        let Some(actions) = self.session_menu.as_ref().map(|menu| menu.actions.clone()) else {
            return;
        };
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.close_session_menu(),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Up | KeyCode::Char('k') => {
                if actions.is_empty() {
                    return;
                }
                let current = self.session_menu.as_ref().and_then(|menu| menu.selected);
                let next = if matches!(key.code, KeyCode::Up | KeyCode::Char('k')) {
                    current
                        .map(|index| index.checked_sub(1).unwrap_or(actions.len() - 1))
                        .unwrap_or(actions.len() - 1)
                } else {
                    current.map_or(0, |index| (index + 1) % actions.len())
                };
                if let Some(menu) = self.session_menu.as_mut() {
                    menu.selected = Some(next);
                }
            }
            KeyCode::Enter => {
                let selected = self.session_menu.as_ref().and_then(|menu| menu.selected);
                if let Some(item) = selected.and_then(|index| actions.get(index)).copied() {
                    self.session_menu_action(item);
                }
            }
            _ => {}
        }
    }

    pub(super) fn stop_named_session(&mut self, name: String) {
        // Must match CLI behavior: stop only the named session, never the
        // current one. Current is already excluded at open time, but keep
        // a second guard here.
        let current = crate::session::display_name();
        if name == current {
            self.show_toast(self.catalog.session_open_failed);
            return;
        }
        let Some(generation) =
            self.begin_named_session_action(&name, session_menu::NamedSessionAction::Stop)
        else {
            return;
        };
        let tx = self.app_tx.clone();
        self.show_toast(format!("{} {name}…", self.catalog.menu_stop_session));
        // Keep the sessions list visible while stopping; close the context menu
        // but not the sessions popup itself.
        std::thread::spawn(move || {
            let result = crate::session::stop_session(Some(&name))
                .map(|_| ())
                .map_err(|e| e.to_string());
            let _ = tx.send(crate::event::AppEvent::NamedSessionStopped {
                generation,
                name,
                result,
            });
        });
    }

    pub fn session_delete_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                self.confirm_named_session_delete()
            }
            _ => self.session_delete_confirm = None,
        }
    }

    pub(super) fn confirm_named_session_delete(&mut self) {
        let Some(name) = self.session_delete_confirm.take() else {
            return;
        };
        let current = crate::session::display_name();
        if name == current || name == crate::session::DEFAULT_SESSION_NAME {
            self.show_toast(self.catalog.session_open_failed);
            return;
        }
        let Some(generation) =
            self.begin_named_session_action(&name, session_menu::NamedSessionAction::Delete)
        else {
            return;
        };
        let tx = self.app_tx.clone();
        self.show_toast(format!("{} {name}…", self.catalog.act_delete));
        std::thread::spawn(move || {
            let result = crate::session::delete_session(&name)
                .map(|_| ())
                .map_err(|error| error.to_string());
            let _ = tx.send(crate::event::AppEvent::NamedSessionDeleted {
                generation,
                name,
                result,
            });
        });
    }

    /// Register one lifecycle mutation and invalidate an older list refresh.
    /// The action result becomes authoritative for its row without a second
    /// filesystem or socket scan.
    pub(super) fn begin_named_session_action(
        &mut self,
        name: &str,
        action: session_menu::NamedSessionAction,
    ) -> Option<u64> {
        if self
            .pending_named_session_actions
            .insert(name.to_string(), action)
            .is_some()
        {
            return None;
        }
        self.invalidate_named_session_discovery();
        Some(self.named_session_generation)
    }
}
