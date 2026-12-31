//! On-demand named-session switcher shared by desktop and mobile chrome.
//!
//! Discovery and server startup are explicit user actions and run on short-lived
//! workers. The idle app loop retains only small display rows and hit geometry.

use ratatui::crossterm::event::{KeyCode, KeyEvent};

use super::App;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NamedSessionRow {
    pub name: String,
    pub running: bool,
    pub current: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NamedSessionAction {
    Stop,
    Delete,
}

#[derive(Debug)]
pub struct NamedSessionMenu {
    pub generation: u64,
    pub rows: Vec<NamedSessionRow>,
    pub cursor: usize,
    pub scroll: usize,
    pub loading: bool,
    pub prompt: Option<String>,
    pub error: Option<String>,
    pub preparing: bool,
}

#[derive(Debug)]
pub enum NamedSessionOpenError {
    Exists,
    Failed(String),
}

impl App {
    fn refresh_named_sessions(&self, generation: u64) {
        let tx = self.app_tx.clone();
        std::thread::spawn(move || {
            let result = crate::session::list_sessions().map_err(|error| error.to_string());
            let _ = tx.send(crate::event::AppEvent::NamedSessionsLoaded { generation, result });
        });
    }

    pub fn apply_named_session_stopped(
        &mut self,
        _generation: u64,
        name: String,
        result: Result<(), String>,
    ) {
        self.pending_named_session_actions.remove(&name);
        match result {
            Ok(()) => {
                self.invalidate_named_session_discovery();
                set_session_running(&mut self.named_session_cache, &name, false);
                if let Some(menu) = self.named_session_menu.as_mut() {
                    set_session_running(&mut menu.rows, &name, false);
                    keep_named_session_cursor(menu, &name);
                }
                self.show_toast(format!("{name}: {}", self.catalog.session_stopped));
            }
            Err(error) => {
                if let Some(menu) = self.named_session_menu.as_mut() {
                    menu.error = Some(error.clone());
                }
                self.show_toast(format!(
                    "{name}: {}: {error}",
                    self.catalog.session_stop_failed
                ));
            }
        }
    }

    pub fn apply_named_session_deleted(
        &mut self,
        _generation: u64,
        name: String,
        result: Result<(), String>,
    ) {
        self.pending_named_session_actions.remove(&name);
        match result {
            Ok(()) => {
                self.invalidate_named_session_discovery();
                self.named_session_cache.retain(|row| row.name != name);
                if let Some(menu) = self.named_session_menu.as_mut() {
                    menu.rows.retain(|row| row.name != name);
                    menu.cursor = menu.cursor.min(menu.rows.len());
                }
                self.show_toast(format!("{name}: {}", self.catalog.session_deleted));
            }
            Err(error) => {
                if let Some(menu) = self.named_session_menu.as_mut() {
                    menu.error = Some(error.clone());
                }
                self.show_toast(format!(
                    "{name}: {}: {error}",
                    self.catalog.session_delete_failed
                ));
            }
        }
    }

    /// Fence any in-flight discovery before applying an authoritative action result.
    pub(super) fn invalidate_named_session_discovery(&mut self) {
        self.named_session_generation = self.named_session_generation.wrapping_add(1);
        if let Some(menu) = self.named_session_menu.as_mut() {
            menu.generation = self.named_session_generation;
            menu.loading = false;
        }
    }

    pub fn open_named_session_menu(&mut self) {
        if !self.server_mode {
            self.show_toast(self.catalog.session_open_failed);
            return;
        }
        self.switcher = false;
        self.named_session_generation = self.named_session_generation.wrapping_add(1);
        let generation = self.named_session_generation;
        let current = crate::session::display_name();
        let rows = cached_session_rows(&self.named_session_cache, &current);
        let cursor = rows
            .iter()
            .position(|row| row.current)
            .map_or(0, |index| index + 1);
        self.named_session_menu = Some(NamedSessionMenu {
            generation,
            rows,
            cursor,
            scroll: 0,
            loading: true,
            prompt: None,
            error: None,
            preparing: false,
        });
        self.refresh_named_sessions(generation);
    }

    pub fn close_named_session_menu(&mut self) {
        self.named_session_generation = self.named_session_generation.wrapping_add(1);
        self.named_session_menu = None;
        self.close_session_menu();
        self.session_delete_confirm = None;
    }

    pub fn apply_named_sessions_loaded(
        &mut self,
        generation: u64,
        result: Result<Vec<crate::session::SessionInfo>, String>,
    ) {
        let current = crate::session::display_name();
        if self.named_session_generation != generation {
            return;
        }
        match result {
            Ok(sessions) => {
                let rows = session_rows(sessions, &current);
                self.named_session_cache.clone_from(&rows);
                if let Some(menu) = self.named_session_menu.as_mut() {
                    menu.loading = false;
                    menu.rows = rows;
                    menu.cursor = menu
                        .rows
                        .iter()
                        .position(|row| row.current)
                        .map_or(0, |index| index + 1);
                }
            }
            Err(error) => {
                if let Some(menu) = self.named_session_menu.as_mut() {
                    menu.loading = false;
                    menu.error = Some(format!("{}: {error}", self.catalog.session_open_failed));
                }
            }
        }
    }

    pub fn apply_named_session_prepared(
        &mut self,
        generation: u64,
        name: String,
        result: Result<(), NamedSessionOpenError>,
    ) {
        let Some(menu) = self.named_session_menu.as_mut() else {
            return;
        };
        if menu.generation != generation {
            return;
        }
        menu.preparing = false;
        match result {
            Ok(()) => {
                self.named_session_menu = None;
                self.named_session_generation = self.named_session_generation.wrapping_add(1);
                self.pending_session_switch = Some(name);
            }
            Err(NamedSessionOpenError::Exists) => {
                menu.error = Some(self.catalog.session_exists.to_string());
            }
            Err(NamedSessionOpenError::Failed(error)) => {
                menu.error = Some(format!("{}: {error}", self.catalog.session_open_failed));
            }
        }
    }

    pub fn named_session_key(&mut self, key: KeyEvent) {
        let prompt_open = self
            .named_session_menu
            .as_ref()
            .is_some_and(|menu| menu.prompt.is_some());
        if prompt_open {
            match key.code {
                KeyCode::Esc => {
                    self.named_session_generation = self.named_session_generation.wrapping_add(1);
                    if let Some(menu) = self.named_session_menu.as_mut() {
                        menu.generation = self.named_session_generation;
                        menu.prompt = None;
                        menu.error = None;
                        menu.preparing = false;
                    }
                }
                KeyCode::Enter => self.submit_named_session_prompt(),
                KeyCode::Backspace => {
                    if let Some(menu) = self.named_session_menu.as_mut() {
                        if !menu.preparing {
                            menu.prompt.as_mut().map(String::pop);
                            menu.error = None;
                        }
                    }
                }
                KeyCode::Char(character)
                    if !super::keys::is_ctrl_chord(key.modifiers) && !character.is_control() =>
                {
                    if let Some(menu) = self.named_session_menu.as_mut() {
                        if !menu.preparing {
                            if let Some(prompt) = menu.prompt.as_mut() {
                                if prompt.len() < 64 && is_session_name_character(character) {
                                    prompt.push(character);
                                }
                            }
                            menu.error = None;
                        }
                    }
                }
                _ => {}
            }
            return;
        }

        let count = self
            .named_session_menu
            .as_ref()
            .map_or(0, |menu| menu.rows.len() + 1);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.close_named_session_menu(),
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(menu) = self.named_session_menu.as_mut() {
                    menu.cursor = menu.cursor.saturating_sub(1);
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(menu) = self.named_session_menu.as_mut() {
                    if count > 0 {
                        menu.cursor = (menu.cursor + 1).min(count - 1);
                    }
                }
            }
            KeyCode::Home => {
                if let Some(menu) = self.named_session_menu.as_mut() {
                    menu.cursor = 0;
                }
            }
            KeyCode::End => {
                if let Some(menu) = self.named_session_menu.as_mut() {
                    menu.cursor = count.saturating_sub(1);
                }
            }
            KeyCode::Enter => {
                let cursor = self
                    .named_session_menu
                    .as_ref()
                    .map_or(0, |menu| menu.cursor);
                self.activate_named_session_row(cursor);
            }
            KeyCode::Char('a') => {
                let cursor = self
                    .named_session_menu
                    .as_ref()
                    .map_or(0, |menu| menu.cursor);
                let anchor = self
                    .active_frame
                    .named_session_row_rects
                    .iter()
                    .find(|(index, _)| *index == cursor)
                    .map(|(_, rect)| (rect.x.saturating_add(2), rect.y))
                    .or_else(|| {
                        self.active_frame
                            .named_session_menu_rect
                            .map(|rect| (rect.x.saturating_add(2), rect.y.saturating_add(1)))
                    })
                    .unwrap_or((2, 1));
                self.open_session_menu_for_row(cursor, anchor.0, anchor.1);
                if let Some(menu) = self.session_menu.as_mut() {
                    menu.selected = Some(0);
                }
            }
            _ => {}
        }
    }

    pub fn paste_named_session_prompt(&mut self, text: &str) -> bool {
        let Some(menu) = self.named_session_menu.as_mut() else {
            return false;
        };
        let Some(prompt) = menu.prompt.as_mut() else {
            return true;
        };
        if menu.preparing {
            return true;
        }
        for character in text
            .chars()
            .filter(|character| is_session_name_character(*character))
        {
            if prompt.len() >= 64 {
                break;
            }
            prompt.push(character);
        }
        menu.error = None;
        true
    }

    pub fn named_session_click(&mut self, column: u16, row: u16) {
        let hit = |rect: ratatui::layout::Rect| {
            column >= rect.x && column < rect.right() && row >= rect.y && row < rect.bottom()
        };
        if self.active_frame.named_session_close_rect.is_some_and(hit) {
            self.close_named_session_menu();
            return;
        }
        if let Some(index) = self
            .active_frame
            .named_session_row_rects
            .iter()
            .find(|(_, rect)| hit(*rect))
            .map(|(index, _)| *index)
        {
            self.activate_named_session_row(index);
            return;
        }
        if !self.active_frame.compact && !self.active_frame.named_session_menu_rect.is_some_and(hit)
        {
            self.close_named_session_menu();
        }
    }

    pub fn move_named_session_cursor(&mut self, delta: i32) {
        let Some(menu) = self.named_session_menu.as_mut() else {
            return;
        };
        if menu.prompt.is_some() {
            return;
        }
        let count = menu.rows.len() + 1;
        menu.cursor =
            (menu.cursor as i32 + delta).clamp(0, count.saturating_sub(1) as i32) as usize;
    }

    fn activate_named_session_row(&mut self, index: usize) {
        let Some(menu) = self.named_session_menu.as_mut() else {
            return;
        };
        if menu.preparing {
            return;
        }
        if index == 0 {
            menu.prompt = Some(String::new());
            menu.error = None;
            return;
        }
        let Some((name, current)) = menu
            .rows
            .get(index - 1)
            .map(|row| (row.name.clone(), row.current))
        else {
            return;
        };
        if self.pending_named_session_actions.contains_key(&name) {
            return;
        }
        if current {
            self.close_named_session_menu();
            return;
        }
        self.prepare_named_session(name, false);
    }

    fn submit_named_session_prompt(&mut self) {
        let Some(menu) = self.named_session_menu.as_mut() else {
            return;
        };
        if menu.preparing {
            return;
        }
        let name = menu
            .prompt
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_string();
        if crate::session::validate_name(&name).is_err() {
            menu.error = Some(self.catalog.session_name_hint.to_string());
            return;
        }
        self.prepare_named_session(name, true);
    }

    pub(super) fn prepare_named_session(&mut self, name: String, must_be_new: bool) {
        let Some(menu) = self.named_session_menu.as_mut() else {
            return;
        };
        menu.preparing = true;
        menu.error = None;
        let generation = menu.generation;
        let tx = self.app_tx.clone();
        std::thread::spawn(move || {
            let result = (|| {
                if must_be_new {
                    let sessions = crate::session::list_sessions()
                        .map_err(|err| NamedSessionOpenError::Failed(err.to_string()))?;
                    if sessions.iter().any(|session| session.name == name) {
                        return Err(NamedSessionOpenError::Exists);
                    }
                }
                crate::session::start_client_session(&name)
                    .map(|_| ())
                    .map_err(NamedSessionOpenError::Failed)
            })();
            let _ = tx.send(crate::event::AppEvent::NamedSessionPrepared {
                generation,
                name,
                result,
            });
        });
    }
}

fn session_rows(sessions: Vec<crate::session::SessionInfo>, current: &str) -> Vec<NamedSessionRow> {
    let mut rows: Vec<_> = sessions
        .into_iter()
        .map(|session| NamedSessionRow {
            current: session.name == current,
            name: session.name,
            running: session.running,
        })
        .collect();
    if !rows.iter().any(|row| row.current) {
        rows.push(NamedSessionRow {
            name: current.to_string(),
            running: true,
            current: true,
        });
    }
    sort_session_rows(&mut rows);
    rows
}

fn cached_session_rows(cache: &[NamedSessionRow], current: &str) -> Vec<NamedSessionRow> {
    let mut rows = cache.to_vec();
    for row in &mut rows {
        row.current = row.name == current;
    }
    if !rows.iter().any(|row| row.current) {
        rows.push(NamedSessionRow {
            name: current.to_string(),
            running: true,
            current: true,
        });
    }
    sort_session_rows(&mut rows);
    rows
}

fn sort_session_rows(rows: &mut [NamedSessionRow]) {
    rows.sort_by(|left, right| {
        (!left.current, !left.running, left.name.to_ascii_lowercase()).cmp(&(
            !right.current,
            !right.running,
            right.name.to_ascii_lowercase(),
        ))
    });
}

fn set_session_running(rows: &mut [NamedSessionRow], name: &str, running: bool) {
    if let Some(row) = rows.iter_mut().find(|row| row.name == name) {
        row.running = running;
    }
    sort_session_rows(rows);
}

fn keep_named_session_cursor(menu: &mut NamedSessionMenu, name: &str) {
    menu.cursor = menu
        .rows
        .iter()
        .position(|row| row.name == name)
        .map_or_else(|| menu.cursor.min(menu.rows.len()), |index| index + 1);
}

fn is_session_name_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-')
}

#[cfg(test)]
mod tests;
