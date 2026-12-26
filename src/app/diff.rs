//! App-layer orchestration for the native DIFF review surface (docs/88).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;

use crate::app::{App, DiffMenu, DiffMenuItem, DockKind, Tab, ViewKind};
use crate::diff::{DiffKey, DiffListRow, DiffLoad, DiffView, FilesMode};
use crate::event::AppEvent;
use crate::ids::PaneId;
use crate::layout::TileLayout;

use super::files::OpenTarget;

impl App {
    /// Route API methods that need repository status through the same off-loop
    /// scan used by FILES and the interactive DIFF dock. A cached `diff.list`
    /// answers immediately and merely schedules a cadence-gated refresh;
    /// first-use methods and explicit `diff.refresh` park their reply until the
    /// worker result returns to the single writer.
    pub(crate) fn prepare_diff_api(
        &mut self,
        req: crate::ipc::api::ApiRequest,
    ) -> Option<crate::ipc::api::ApiRequest> {
        if !req.method.starts_with("diff.") || req.method == "diff.navigate" {
            return Some(req);
        }
        let refresh = req.method == "diff.refresh";
        let ready = self.diff_snapshot_matches_active_workspace();
        if ready && !refresh {
            if req.method == "diff.list" {
                self.refresh_diff_status(false);
            }
            return Some(req);
        }
        let root = self.ws().cwd.clone();
        self.pending_diff_api.push((root, req));
        self.refresh_diff_status(true);
        None
    }

    /// Complete parked DIFF API calls only after the accepted status result has
    /// been applied. Requests targeting a workspace that lost focus while Git
    /// was running fail closed instead of being redirected to the new root.
    pub(crate) fn finish_pending_diff_api(&mut self) {
        let active_root = self.ws().cwd.clone();
        let scan_complete = !self.diff.status_inflight;
        let mut pending = std::mem::take(&mut self.pending_diff_api);
        for (root, req) in pending.drain(..) {
            if !crate::platform::same_path(&root, &active_root) {
                let _ = req.reply.send(
                    serde_json::json!({"id":req.id,"error":{
                        "code":"diff_error",
                        "message":"active workspace changed while DIFF was refreshing"
                    }})
                    .to_string(),
                );
            } else if scan_complete {
                let response = self.handle_api(&req);
                let _ = req.reply.send(response);
            } else {
                self.pending_diff_api.push((root, req));
            }
        }
    }

    /// Fail parked DIFF requests for one workspace while preserving requests
    /// targeting other open workspace roots.
    pub(crate) fn fail_pending_diff_api_for_root(&mut self, closed_root: &Path, message: &str) {
        let mut pending = std::mem::take(&mut self.pending_diff_api);
        for (root, req) in pending.drain(..) {
            if crate::platform::same_path(&root, closed_root) {
                let _ = req.reply.send(
                    serde_json::json!({"id":req.id,"error":{
                        "code":"diff_error",
                        "message":message
                    }})
                    .to_string(),
                );
            } else {
                self.pending_diff_api.push((root, req));
            }
        }
    }

    /// Fail every parked DIFF request when no workspace remains.
    pub(crate) fn fail_pending_diff_api(&mut self, message: &str) {
        for (_, req) in self.pending_diff_api.drain(..) {
            let _ = req.reply.send(
                serde_json::json!({"id":req.id,"error":{
                    "code":"diff_error",
                    "message":message
                }})
                .to_string(),
            );
        }
    }

    pub(crate) fn ensure_diff_snapshot(&self) -> Result<(), String> {
        if self.diff_snapshot_matches_active_workspace() {
            return Ok(());
        }
        Err(self
            .diff
            .error
            .clone()
            .unwrap_or_else(|| "DIFF is not ready".to_string()))
    }

    pub(crate) fn ensure_diff_notes_sync(&mut self) -> Result<(), String> {
        let snapshot = self
            .diff
            .snapshot
            .as_ref()
            .ok_or_else(|| "DIFF is not ready".to_string())?;
        let review_id = crate::diff::notes::review_id_for(&snapshot.repo_id, &snapshot.worktree_id);
        if self.diff.loaded_review.as_deref() == Some(review_id.as_str()) {
            return Ok(());
        }
        self.diff.notes = crate::diff::notes::load(&snapshot.repo_id, &review_id)?;
        self.diff.progress = crate::diff::notes::load_progress(&snapshot.repo_id, &review_id)?;
        self.diff.loaded_review = Some(review_id);
        self.apply_diff_progress();
        self.refresh_diff_note_counts();
        Ok(())
    }

    pub fn set_files_mode(&mut self, mode: FilesMode) {
        if self.files_mode == mode {
            return;
        }
        self.files_mode = mode;
        if mode != FilesMode::Files {
            self.files_focused = false;
        }
        if mode == FilesMode::Diff {
            self.refresh_diff_status(true);
        }
    }

    /// Give normal-mode keyboard input to the DIFF list. The shared dock is
    /// mounted on its remembered side and revealed, while terminal-pane focus
    /// stays unchanged until a diff is opened.
    pub fn focus_diff_list(&mut self) {
        self.sidebar_focus = None;
        if self.workspaces.is_empty() {
            self.files_focused = false;
            return;
        }
        if self.sidebars.side_of(&DockKind::Files).is_none() {
            let target = self.sidebars.files_side;
            if !self.move_dock(&DockKind::Files, target) {
                self.files_focused = false;
                return;
            }
        }
        let Some(side) = self.sidebars.side_of(&DockKind::Files) else {
            self.files_focused = false;
            return;
        };
        self.sidebars.get_mut(side).visible = true;
        self.set_files_mode(FilesMode::Diff);
        self.files_focused = true;
        self.diff.scroll_detached = false;
        // Start at the active view, like WORKSPACES and AGENTS. This explicit
        // focus transition must not be repeated by background list refreshes.
        if let Some(ViewKind::Diff(view)) = self.views.get(&self.layout().focus) {
            if let Some(row) = self.diff.rows.iter().position(|row| {
                let DiffListRow::File(index) = row else {
                    return false;
                };
                self.diff
                    .snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.files.get(*index))
                    .is_some_and(|file| file.key == view.key)
            }) {
                self.diff.cursor = row;
            }
        }
        if self.diff.selected_file().is_none() {
            self.diff.move_cursor(1);
        }
        self.diff.ensure_cursor_visible();
        self.sync_diff_list_selection();
        self.refresh_diff_status(false);
    }

    /// Keep the list's stable selection key in lockstep with its cursor. The
    /// key is used by asynchronous row rebuilds to restore the highlighted
    /// file, so leaving it at the file most recently opened in a preview can
    /// make a later j/k selection jump back when a refresh completes.
    fn sync_diff_list_selection(&mut self) {
        self.diff.selected_key = self.diff.selected_file().map(|file| file.key.clone());
        // The block protects a file that disappeared under the cursor. After an
        // explicit focus or move, no selection only means the list has no file
        // yet, and the first one to arrive is a normal selection.
        self.diff.activation_blocked = false;
    }

    /// Rebuild the rows after the user changed what the list shows. Losing the
    /// selected file to a filter is the user's own change, so continue at the
    /// first match. A background refresh keeps the selection blocked instead.
    fn rebuild_diff_rows_after_filter(&mut self) {
        self.diff.rebuild_rows();
        if self.diff.activation_blocked {
            self.diff.cursor = 0;
            self.diff.scroll_detached = false;
            if self.diff.selected_file().is_none() {
                self.diff.move_cursor(1);
            }
            self.diff.ensure_cursor_visible();
            self.sync_diff_list_selection();
        }
    }

    pub fn refresh_diff_status(&mut self, force: bool) {
        let visible_root = self.ws().cwd.clone();
        let root_changed = self
            .diff
            .status_root
            .as_deref()
            .is_none_or(|root| !crate::platform::same_path(root, &visible_root));
        if self.git_status_inflight && !root_changed {
            return;
        }
        if !force
            && !root_changed
            && std::time::Instant::now().duration_since(self.last_git_status_at)
                < std::time::Duration::from_secs(2)
        {
            return;
        }
        if root_changed {
            // The list, its row hit targets, review state, and FILES tint all
            // belong to the previous workspace. Drop them before the new scan
            // finishes so a fast click cannot open workspace A's change in B.
            self.diff.snapshot = None;
            self.diff.rows.clear();
            self.diff.selected_key = None;
            self.diff.activation_blocked = false;
            self.diff.cursor = 0;
            self.diff.scroll = 0;
            self.diff.error = None;
            self.diff.loaded_review = None;
            self.diff.notes.clear();
            self.diff.progress = crate::diff::notes::ReviewProgress::default();
            self.diff.selected_notes.clear();
            self.file_git_status.clear();
        }
        self.last_git_status_at = std::time::Instant::now();
        self.git_status_inflight = true;
        self.diff.status_inflight = true;
        self.diff.status_root = Some(visible_root.clone());
        self.diff.status_generation = self.diff.status_generation.wrapping_add(1);
        let token = self.diff.status_generation;
        let scan_root = visible_root.clone();
        let tx = self.app_tx.clone();
        std::thread::spawn(move || {
            let result = crate::diff::git::scan(&scan_root, token);
            let _ = tx.send(AppEvent::DiffStatus {
                token,
                visible_root,
                result,
            });
        });
    }

    pub fn apply_diff_status(
        &mut self,
        token: u64,
        visible_root: PathBuf,
        result: Result<crate::diff::DiffSnapshot, String>,
    ) -> bool {
        if token != self.diff.status_generation {
            return false;
        }
        if !crate::platform::same_path(&visible_root, &self.ws().cwd) {
            // A workspace switch can win the race with the scan result. Never
            // publish that stale result; immediately request the active root.
            self.git_status_inflight = false;
            self.diff.status_inflight = false;
            self.diff.status_root = None;
            self.refresh_diff_status(true);
            return true;
        }
        self.git_status_inflight = false;
        self.diff.status_inflight = false;
        self.diff.status_root = Some(visible_root.clone());
        match result {
            Ok(mut snapshot) => {
                let old_fingerprints = self
                    .diff
                    .snapshot
                    .as_ref()
                    .map(|old| {
                        old.files
                            .iter()
                            .map(|file| (file.key.clone(), file.fingerprint.clone()))
                            .collect::<std::collections::HashMap<_, _>>()
                    })
                    .unwrap_or_default();
                if let Some(old) = self.diff.snapshot.as_ref() {
                    let previous_by_key: HashMap<_, _> =
                        old.files.iter().map(|file| (&file.key, file)).collect();
                    for file in &mut snapshot.files {
                        if let Some(previous) = previous_by_key.get(&file.key) {
                            file.viewed_fingerprint = previous.viewed_fingerprint.clone();
                            file.unresolved_notes = previous.unresolved_notes;
                        }
                    }
                }
                apply_note_counts(&mut snapshot, &self.diff.notes);
                let tint = crate::diff::git::tree_tint(&snapshot, &visible_root);
                let changed = self.diff.snapshot.as_ref().map(|old| &old.fingerprint)
                    != Some(&snapshot.fingerprint)
                    || self.file_git_status != tint;
                self.file_git_status = tint;
                self.diff.error = None;
                let review =
                    crate::diff::notes::review_id_for(&snapshot.repo_id, &snapshot.worktree_id);
                if self.diff.loaded_review.as_deref() != Some(review.as_str()) {
                    self.diff.notes.clear();
                    self.diff.progress = crate::diff::notes::ReviewProgress::default();
                    for file in &mut snapshot.files {
                        file.unresolved_notes = 0;
                    }
                    self.schedule_diff_notes_load(snapshot.repo_id.clone(), review);
                } else {
                    self.reconcile_missing_diff_notes(&snapshot);
                    apply_note_counts(&mut snapshot, &self.diff.notes);
                }
                self.diff.snapshot = Some(snapshot);
                self.apply_diff_progress();
                self.diff.rebuild_rows();
                let live_refresh = self.config.layout.diff_live_refresh;
                let visible: std::collections::HashSet<PaneId> =
                    self.layout().leaves().into_iter().collect();
                let current = self
                    .diff
                    .snapshot
                    .as_ref()
                    .map(|snapshot| {
                        snapshot
                            .files
                            .iter()
                            .map(|file| (file.key.clone(), file.fingerprint.clone()))
                            .collect::<std::collections::HashMap<_, _>>()
                    })
                    .unwrap_or_default();
                let mut reload = Vec::new();
                for (id, view) in &mut self.views {
                    let ViewKind::Diff(view) = view else { continue };
                    let changed_file = current.get(&view.key).is_none_or(|fingerprint| {
                        old_fingerprints.get(&view.key) != Some(fingerprint)
                    });
                    if changed_file {
                        view.dirty = true;
                        if live_refresh && visible.contains(id) && current.contains_key(&view.key) {
                            reload.push(*id);
                        }
                    }
                }
                for id in reload {
                    self.schedule_diff_read(id);
                }
                changed
            }
            Err(error) => {
                let changed = self.diff.error.as_deref() != Some(error.as_str())
                    || self.diff.snapshot.is_some()
                    || !self.file_git_status.is_empty();
                self.diff.error = Some(if error.trim().is_empty() {
                    "not a Git repository".to_string()
                } else {
                    error
                });
                self.diff.snapshot = None;
                self.diff.rows.clear();
                self.file_git_status.clear();
                changed
            }
        }
    }

    pub fn diff_scroll_by(&mut self, delta: isize) {
        self.diff.scroll_detached = true;
        if delta < 0 {
            self.diff.scroll = self.diff.scroll.saturating_sub(delta.unsigned_abs());
        } else {
            self.diff.scroll = self.diff.scroll.saturating_add(delta as usize);
        }
    }

    pub fn open_diff_menu(&mut self, row: usize, col: u16, screen_row: u16) {
        if !self.diff_snapshot_matches_active_workspace() {
            self.refresh_diff_status(true);
            return;
        }
        let Some(key) = self.diff.rows.get(row).and_then(|entry| {
            let DiffListRow::File(index) = entry else {
                return None;
            };
            self.diff
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.files.get(*index))
                .map(|file| file.key.clone())
        }) else {
            return;
        };
        self.diff_menu = Some(DiffMenu {
            key,
            anchor: (col, screen_row),
            items: Vec::new(),
            selected: None,
        });
    }

    fn open_diff_menu_for_keyboard(&mut self) {
        let row = self.diff.cursor;
        let anchor = self
            .diff_row_rects
            .iter()
            .find(|(index, _)| *index == row)
            .map(|(_, rect)| (rect.right().saturating_sub(1), rect.y))
            .unwrap_or((self.files_area.x, self.files_area.y.saturating_add(1)));
        self.open_diff_menu(row, anchor.0, anchor.1);
        if let Some(menu) = self.diff_menu.as_mut() {
            menu.selected = Some(0);
        }
    }

    pub fn diff_menu_click(&mut self, col: u16, row: u16) {
        let hit = self.diff_menu.as_ref().and_then(|menu| {
            menu.items
                .iter()
                .find(|(_, rect)| {
                    col >= rect.x && col < rect.right() && row >= rect.y && row < rect.bottom()
                })
                .map(|(item, _)| *item)
        });
        match hit {
            Some(item) => self.diff_menu_action(item),
            None => self.diff_menu = None,
        }
    }

    fn diff_menu_action(&mut self, item: DiffMenuItem) {
        let Some(menu) = self.diff_menu.take() else {
            return;
        };
        match item {
            DiffMenuItem::OpenPreview => {
                self.files_focused = false;
                self.open_diff_view(menu.key, OpenTarget::Preview);
            }
            DiffMenuItem::OpenPane => {
                self.files_focused = false;
                self.open_diff_view(menu.key, OpenTarget::Pane);
            }
            DiffMenuItem::OpenTab => {
                self.files_focused = false;
                self.open_diff_view(menu.key, OpenTarget::Tab);
            }
            DiffMenuItem::CopyPath => {
                self.pending_clipboard = Some(menu.key.display_path().to_string());
            }
        }
    }

    /// Keyboard navigation for a DIFF row action menu.
    pub fn handle_diff_menu_key(&mut self, key: KeyEvent) {
        if self.diff_menu.is_none() {
            return;
        }
        let items = DiffMenu::ITEMS;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.diff_menu = None,
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Up | KeyCode::Char('k') => {
                let current = self.diff_menu.as_ref().and_then(|menu| menu.selected);
                let next = if matches!(key.code, KeyCode::Up | KeyCode::Char('k')) {
                    current
                        .map(|index| index.checked_sub(1).unwrap_or(items.len() - 1))
                        .unwrap_or(items.len() - 1)
                } else {
                    current.map_or(0, |index| (index + 1) % items.len())
                };
                if let Some(menu) = self.diff_menu.as_mut() {
                    menu.selected = Some(next);
                }
            }
            KeyCode::Enter => {
                let selected = self.diff_menu.as_ref().and_then(|menu| menu.selected);
                if let Some(item) = selected.and_then(|index| items.get(index)).copied() {
                    self.diff_menu_action(item);
                }
            }
            _ => {}
        }
    }

    fn move_diff_list_cursor(&mut self, delta: isize) {
        self.diff.scroll_detached = false;
        self.diff.move_cursor(delta);
        self.diff.ensure_cursor_visible();
        self.sync_diff_list_selection();
    }

    fn move_diff_list_page(&mut self, delta: isize) {
        if self.diff.rows.is_empty() {
            return;
        }
        let target = self
            .diff
            .cursor
            .saturating_add_signed(delta)
            .min(self.diff.rows.len() - 1);
        let row = if delta < 0 {
            self.diff.rows[..=target]
                .iter()
                .rposition(|row| matches!(row, DiffListRow::File(_)))
        } else {
            self.diff.rows[target..]
                .iter()
                .position(|row| matches!(row, DiffListRow::File(_)))
                .map(|offset| target + offset)
        };
        if let Some(row) = row {
            self.diff.cursor = row;
            self.diff.scroll_detached = false;
            self.diff.ensure_cursor_visible();
            self.sync_diff_list_selection();
        }
    }

    fn move_diff_list_to_edge(&mut self, last: bool) {
        let row = if last {
            self.diff
                .rows
                .iter()
                .rposition(|row| matches!(row, DiffListRow::File(_)))
        } else {
            self.diff
                .rows
                .iter()
                .position(|row| matches!(row, DiffListRow::File(_)))
        };
        if let Some(row) = row {
            self.diff.cursor = row;
            self.diff.scroll_detached = false;
            self.diff.ensure_cursor_visible();
            self.sync_diff_list_selection();
        }
    }

    /// Navigate the DIFF list while the shared FILES/DIFF dock owns keyboard
    /// focus. Opening a review returns normal keys to the new native view.
    fn diff_list_can_activate(&self) -> bool {
        if self.diff.activation_blocked {
            return false;
        }
        let Some(file) = self.diff.selected_file() else {
            return false;
        };
        self.diff
            .selected_key
            .as_ref()
            .is_none_or(|key| key == &file.key)
    }

    pub(crate) fn locate_diff_search(&mut self, forward: bool, inclusive: bool) {
        if !self.diff.list_search.active() {
            self.diff.list_search_miss = false;
            return;
        }
        let fuzzy = self.diff.list_search.fuzzy();
        let rows = self.diff.rows.clone();
        let found = crate::search::locate_match(
            rows.len(),
            self.diff.cursor,
            forward,
            inclusive,
            |index| {
                let crate::diff::DiffListRow::File(file_index) = rows[index] else {
                    return false;
                };
                self.diff
                    .snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.files.get(file_index))
                    .is_some_and(|file| crate::diff::model::diff_path_matches(file, &fuzzy))
            },
        );
        if let Some(index) = found {
            self.diff.cursor = index;
            self.diff.scroll_detached = false;
            self.diff.ensure_cursor_visible();
            self.sync_diff_list_selection();
            self.diff.activation_blocked = false;
            self.diff.list_search_miss = false;
        } else {
            self.diff.list_search_miss = true;
        }
    }

    fn restore_diff_search_origin(&mut self) {
        self.diff.selected_key = self.diff.search_origin.clone();
        self.diff.list_search_miss = false;
        let Some(key) = self.diff.selected_key.clone() else {
            // A search begun without a valid selection cannot restore a new
            // occupant when canceled. Explicit navigation can select it.
            self.diff.activation_blocked = true;
            return;
        };
        if let Some(position) = self.diff.rows.iter().position(|row| {
            let crate::diff::DiffListRow::File(index) = row else {
                return false;
            };
            self.diff
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.files.get(*index))
                .is_some_and(|file| file.key == key)
        }) {
            self.diff.cursor = position;
            self.diff.activation_blocked = false;
            self.diff.scroll_detached = false;
            self.diff.ensure_cursor_visible();
        } else {
            self.diff.selected_key = None;
            self.diff.activation_blocked = true;
        }
    }

    /// DIFF list keys. `/` searches paths in the rows left by `f` and `\`.
    /// `\` hides other paths. `f` still cycles the review-state filter. Native
    /// DIFF content search is a different handler and is unchanged.
    pub fn handle_diff_list_key(&mut self, key: KeyEvent) -> bool {
        if self.diff.list_search.editing() {
            match super::dock_filter::edit_query(&mut self.diff.list_search, &key) {
                super::dock_filter::QueryEdit::Updated => self.locate_diff_search(true, true),
                super::dock_filter::QueryEdit::Canceled => self.restore_diff_search_origin(),
                super::dock_filter::QueryEdit::Committed
                | super::dock_filter::QueryEdit::Ignored => {}
            }
            return true;
        }
        if self.diff.list_query.editing() {
            match super::dock_filter::edit_query(&mut self.diff.list_query, &key) {
                super::dock_filter::QueryEdit::Updated
                | super::dock_filter::QueryEdit::Canceled
                | super::dock_filter::QueryEdit::Committed => self.rebuild_diff_rows_after_filter(),
                super::dock_filter::QueryEdit::Ignored => {}
            }
            return true;
        }
        if super::is_key_repeat(&key)
            && (matches!(key.code, KeyCode::Char('f' | 'r'))
                || super::dock_filter::is_list_search_key(&key)
                || super::dock_filter::is_list_filter_key(&key))
        {
            return true;
        }
        if super::dock_filter::is_list_search_key(&key) {
            self.diff.search_origin = self.diff.selected_key.clone();
            self.diff.list_search_miss = false;
            self.diff.list_search.begin();
            return true;
        }
        if super::dock_filter::is_list_filter_key(&key) {
            self.diff.list_query.begin();
            return true;
        }
        if self.diff.list_search.active() {
            if let Some(forward) = super::dock_filter::search_step_key(&key) {
                self.locate_diff_search(forward, false);
                return true;
            }
        }
        let page = self.diff.viewport.max(1) as isize;
        match key.code {
            KeyCode::Esc => {
                if self.diff.list_search.active() {
                    self.diff.list_search.clear_committed();
                    self.diff.list_search_miss = false;
                } else if self.diff.list_query.active() {
                    self.diff.list_query.clear_committed();
                    self.rebuild_diff_rows_after_filter();
                } else {
                    self.files_focused = false;
                }
            }
            KeyCode::Char('q') => self.files_focused = false,
            KeyCode::Up | KeyCode::Char('k') => self.move_diff_list_cursor(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_diff_list_cursor(1),
            KeyCode::PageUp => self.move_diff_list_page(-page),
            KeyCode::PageDown => self.move_diff_list_page(page),
            KeyCode::Home | KeyCode::Char('g') => self.move_diff_list_to_edge(false),
            KeyCode::End | KeyCode::Char('G') => self.move_diff_list_to_edge(true),
            KeyCode::Char('a') if self.diff_list_can_activate() => {
                self.open_diff_menu_for_keyboard()
            }
            KeyCode::Char('f') => {
                self.diff.filter = self.diff.filter.cycle();
                self.rebuild_diff_rows_after_filter();
            }
            KeyCode::Char('r') => {
                if !self.workspaces.is_empty() {
                    self.refresh_diff_status(true);
                }
            }
            KeyCode::Enter if self.diff_list_can_activate() => {
                let target = if key.modifiers.contains(KeyModifiers::SHIFT) {
                    OpenTarget::Pane
                } else {
                    OpenTarget::Preview
                };
                let row = self.diff.cursor;
                self.files_focused = false;
                self.diff_row_activate(row, target);
            }
            _ => {}
        }
        true
    }

    pub(crate) fn diff_hit_is_current(&self, row: usize) -> bool {
        let Some(expected) = self.diff_hit_keys.get(&row) else {
            return false;
        };
        let Some(DiffListRow::File(index)) = self.diff.rows.get(row) else {
            return false;
        };
        self.diff
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.files.get(*index))
            .is_some_and(|file| &file.key == expected)
    }

    pub fn diff_row_activate(&mut self, row: usize, target: OpenTarget) {
        if !self.diff_snapshot_matches_active_workspace() {
            self.refresh_diff_status(true);
            return;
        }
        self.diff.cursor = row.min(self.diff.rows.len().saturating_sub(1));
        self.diff.scroll_detached = false;
        self.diff.ensure_cursor_visible();
        let Some(file) = self.diff.selected_file().cloned() else {
            return;
        };
        self.diff.selected_key = Some(file.key.clone());
        self.diff.activation_blocked = false;
        self.open_diff_view(file.key, target);
    }

    pub(crate) fn diff_file_for_path(
        &self,
        raw: &str,
        layer: Option<&crate::diff::DiffLayer>,
    ) -> Result<crate::diff::DiffFile, String> {
        let snapshot = self
            .diff
            .snapshot
            .as_ref()
            .ok_or_else(|| "DIFF is not ready".to_string())?;
        let path = canonicalize_with_missing_tail(&self.resolve_file_path(raw));
        let repo_root = canonicalize_with_missing_tail(&snapshot.repo_root);
        let relative = path
            .strip_prefix(&repo_root)
            .map_err(|_| "change path must be inside the active repository".to_string())?;
        let wanted = crate::diff::model::RepoPath::from_path(relative)?;
        let matches: Vec<_> = snapshot
            .files
            .iter()
            .filter(|file| {
                layer.is_none_or(|layer| &file.key.layer == layer)
                    && file.key.new_path.as_ref().or(file.key.old_path.as_ref()) == Some(&wanted)
            })
            .cloned()
            .collect();
        match matches.as_slice() {
            [] => Err("path is not present in the selected diff layer".to_string()),
            [file] => Ok(file.clone()),
            _ => Err("path has more than one change layer; pass --layer".to_string()),
        }
    }

    pub(crate) fn load_diff_file_sync(
        &mut self,
        file: &crate::diff::DiffFile,
    ) -> Result<Arc<crate::diff::model::FileDiff>, String> {
        let root = self
            .diff
            .snapshot
            .as_ref()
            .ok_or_else(|| "DIFF is not ready".to_string())?
            .repo_root
            .clone();
        let context = self.config.diff_context_lines();
        if let Some(cached) = self.diff.cache_get(&file.key, context, &file.fingerprint) {
            return Ok(cached);
        }
        let loaded = Arc::new(crate::diff::git::load_diff(&root, file, context)?);
        self.diff
            .cache_insert(context, file.fingerprint.clone(), Arc::clone(&loaded));
        Ok(loaded)
    }

    pub fn open_diff_view(&mut self, key: DiffKey, target: OpenTarget) {
        let dashboard_active =
            self.active_is_git() || self.active_is_orch() || self.active_is_mission();
        let mut effective_target = target;
        let dashboard_diff = if target == OpenTarget::Preview && dashboard_active {
            // Dashboard layouts contain only an invisible placeholder leaf. A
            // preview may reuse a dedicated DIFF tab, but never a DIFF pane
            // embedded beside terminals in a normal tab.
            let existing = self.diff_tab_in_active_workspace();
            if existing.is_none() {
                effective_target = OpenTarget::Tab;
            }
            existing
        } else {
            None
        };
        let focused = self.layout().focus;
        let replace_focused = effective_target == OpenTarget::Preview
            && matches!(self.views.get(&focused), Some(ViewKind::Diff(_)));
        if !dashboard_active && !replace_focused && dashboard_diff.is_none() {
            if let Some(id) = self.diff_view_showing(&key) {
                self.focus_pane_global(id);
                return;
            }
        }
        let root = self
            .diff
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.repo_root.clone())
            .unwrap_or_else(|| self.ws().cwd.clone());
        let view = DiffView::new(
            root,
            key,
            self.config.layout.diff_layout,
            self.config.diff_context_lines(),
            self.config.layout.diff_show_line_numbers,
            self.config.layout.diff_wrap,
        );
        if let Some(id) = dashboard_diff {
            if let Some(previous) = self.active_preview_view() {
                self.preview_views.remove(&previous);
            }
            self.views.insert(id, ViewKind::Diff(Box::new(view)));
            self.preview_views.insert(id);
            self.focus_pane_global(id);
            self.schedule_diff_read(id);
            self.mode = super::Mode::Normal;
            return;
        }
        if effective_target == OpenTarget::Preview {
            if replace_focused {
                // A DIFF view is already the user's active browsing surface.
                // Replace it in place instead of jumping to an older preview
                // pane elsewhere in this workspace.
                if let Some(previous) = self.active_preview_view() {
                    self.preview_views.remove(&previous);
                }
                self.views.insert(focused, ViewKind::Diff(Box::new(view)));
                self.preview_views.insert(focused);
                self.schedule_diff_read(focused);
                self.mode = super::Mode::Normal;
                return;
            }
            if let Some(id) = self.active_preview_view() {
                self.views.insert(id, ViewKind::Diff(Box::new(view)));
                self.focus_pane_global(id);
                self.schedule_diff_read(id);
                return;
            }
        }
        let id = PaneId::alloc();
        self.views.insert(id, ViewKind::Diff(Box::new(view)));
        match effective_target {
            OpenTarget::Tab => {
                let ws = &mut self.workspaces[self.active_ws];
                ws.tabs.push(Tab::panes(TileLayout::new(id)));
                ws.active_tab = ws.tabs.len() - 1;
            }
            OpenTarget::Preview | OpenTarget::Pane => {
                self.split_focused_auto(id);
                self.layout_mut().focus = id;
            }
        }
        if effective_target == OpenTarget::Preview {
            self.preview_views.insert(id);
        }
        self.schedule_diff_read(id);
        self.mode = super::Mode::Normal;
    }

    pub fn schedule_diff_read(&mut self, id: PaneId) {
        let Some(ViewKind::Diff(existing)) = self.views.get(&id) else {
            return;
        };
        let key = existing.key.clone();
        let context = existing.context_lines;
        let file = self
            .diff
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.files.iter().find(|file| file.key == key))
            .cloned();
        let provider = self.config.layout.diff_provider;
        let cached = (provider == crate::diff::model::DiffProvider::Git)
            .then(|| {
                file.as_ref()
                    .and_then(|file| self.diff.cache_get(&key, context, &file.fingerprint))
            })
            .flatten();
        let Some(ViewKind::Diff(view)) = self.views.get_mut(&id) else {
            return;
        };
        view.request_token = view.request_token.wrapping_add(1);
        view.load = DiffLoad::Loading;
        view.dirty = false;
        let token = view.request_token;
        let root = view.root.clone();
        let mut notes: Vec<_> = self
            .diff
            .notes
            .iter()
            .filter(|note| note.anchor.diff_key == key)
            .cloned()
            .collect();
        let tx = self.app_tx.clone();
        std::thread::spawn(move || {
            let result = file
                .map(Ok)
                .unwrap_or_else(|| {
                    crate::diff::git::scan(&root, 0).and_then(|snapshot| {
                        snapshot
                            .files
                            .into_iter()
                            .find(|file| file.key == key)
                            .ok_or_else(|| "change disappeared before the diff loaded".to_string())
                    })
                })
                .and_then(|file| {
                    cached
                        .map_or_else(
                            || {
                                crate::diff::provider::load(&root, &file, context, provider)
                                    .map(Arc::new)
                            },
                            Ok,
                        )
                        .inspect(|diff| {
                            crate::diff::provider::reconcile(&root, &file, &mut notes, diff)
                        })
                })
                .map(|diff| crate::diff::LoadedDiff::prepare(diff, notes));
            let _ = tx.send(AppEvent::DiffLoaded { id, token, result });
        });
    }

    pub fn apply_diff_loaded(
        &mut self,
        id: PaneId,
        token: u64,
        result: Result<crate::diff::LoadedDiff, String>,
    ) -> bool {
        let Some(ViewKind::Diff(view)) = self.views.get(&id) else {
            return false;
        };
        if token != view.request_token {
            return false;
        }
        let context = view.context_lines;
        let old_anchor = self
            .selected_diff_source(id)
            .map(|(side, line, _)| (side, line));
        let Some(ViewKind::Diff(view)) = self.views.get_mut(&id) else {
            return false;
        };
        let mut cache = None;
        let mut reconciled = Vec::new();
        view.load = match result {
            Ok(loaded) => {
                let diff = loaded.diff;
                reconciled = loaded.reconciled_notes;
                view.stack_rows = loaded.stack_rows;
                view.split_rows = loaded.split_rows;
                view.stack_indices = loaded.stack_indices;
                view.split_indices = loaded.split_indices;
                cache = Some(Arc::clone(&diff));
                DiffLoad::Ready(diff)
            }
            Err(error) if view.key.layer == crate::diff::DiffLayer::Conflict => {
                DiffLoad::Conflict(error)
            }
            Err(error) => DiffLoad::Error(error),
        };
        view.scroll = 0;
        view.selected = old_anchor
            .and_then(|anchor| {
                view.stack_rows
                    .iter()
                    .position(|line| source_anchor(line) == Some(anchor))
            })
            .unwrap_or(0);
        view.search_refresh();
        if let Some(diff) = cache {
            let mut fingerprint = String::new();
            if let Some(file) =
                self.diff.snapshot.as_mut().and_then(|snapshot| {
                    snapshot.files.iter_mut().find(|file| file.key == diff.key)
                })
            {
                fingerprint = file.fingerprint.clone();
                file.additions = Some(diff.additions);
                file.deletions = Some(diff.deletions);
                file.binary = diff.binary;
            }
            // Presentation depends on two exact source snapshots, not the status
            // fingerprint. Never mix it into the canonical patch cache.
            if diff.presentation.is_none() {
                self.diff.cache_insert(context, fingerprint, diff);
            }
        }
        for updated in reconciled {
            if let Some(index) = self
                .diff
                .notes
                .iter()
                .position(|note| note.id == updated.id)
            {
                let previous = self.diff.notes[index].revision;
                let reconciled_from = updated.revision.saturating_sub(1);
                if previous == reconciled_from && updated.revision != previous {
                    self.diff.notes[index] = updated.clone();
                    self.save_diff_note_async(updated, Some(previous));
                }
            }
        }
        self.refresh_diff_note_counts();
        true
    }

    pub fn diff_view_showing(&self, key: &DiffKey) -> Option<PaneId> {
        self.ws()
            .tabs
            .iter()
            .flat_map(|tab| tab.layout.leaves())
            .find(|id| matches!(self.views.get(id), Some(ViewKind::Diff(view)) if &view.key == key))
    }

    fn diff_tab_in_active_workspace(&self) -> Option<PaneId> {
        self.ws().tabs.iter().find_map(|tab| {
            let leaves = tab.layout.leaves();
            let id = (leaves.len() == 1).then_some(leaves[0])?;
            matches!(self.views.get(&id), Some(ViewKind::Diff(_))).then_some(id)
        })
    }

    pub(crate) fn diff_snapshot_matches_active_workspace(&self) -> bool {
        self.diff.snapshot.as_ref().is_some_and(|snapshot| {
            crate::platform::same_path(&snapshot.visible_root, &self.ws().cwd)
        })
    }

    pub fn toggle_active_diff_viewed(&mut self) {
        let focus = self.layout().focus;
        let Some(ViewKind::Diff(view)) = self.views.get(&focus) else {
            return;
        };
        let key = view.key.clone();
        if let Some(file) = self
            .diff
            .snapshot
            .as_mut()
            .and_then(|snapshot| snapshot.files.iter_mut().find(|file| file.key == key))
        {
            let viewed = !file.viewed();
            let key = file.key.clone();
            let fingerprint = viewed.then(|| file.fingerprint.clone());
            file.viewed_fingerprint = fingerprint.clone();
            if !viewed {
                self.diff.progress.viewed.retain(|entry| entry.key != key);
            } else if let Some(existing) = self
                .diff
                .progress
                .viewed
                .iter_mut()
                .find(|entry| entry.key == key)
            {
                existing.fingerprint = file.fingerprint.clone();
                existing.viewed_at_ms = crate::diff::notes::now_ms();
            } else {
                self.diff
                    .progress
                    .viewed
                    .push(crate::diff::notes::ViewedChange {
                        key: key.clone(),
                        fingerprint: file.fingerprint.clone(),
                        viewed_at_ms: crate::diff::notes::now_ms(),
                    });
            }
            if let Some(edits) = &mut self.diff.progress_load_edits {
                edits.insert(key.clone(), fingerprint.clone());
            }
            self.diff
                .pending_progress
                .retain(|(pending, _)| pending != &key);
            self.diff.pending_progress.push_back((key, fingerprint));
            self.schedule_diff_progress_save();
            self.diff.rebuild_rows();
            self.show_toast(
                if viewed {
                    "marked viewed"
                } else {
                    "marked unviewed"
                }
                .to_string(),
            );
        }
    }

    pub(crate) fn schedule_diff_progress_save(&mut self) {
        if self.diff.progress_save_inflight {
            return;
        }
        let Some((key, fingerprint)) = self.diff.pending_progress.pop_front() else {
            return;
        };
        self.diff.progress_save_inflight = true;
        let tx = self.app_tx.clone();
        let saved_key = key.clone();
        let saved_fingerprint = fingerprint.clone();
        let worker = std::thread::spawn(move || {
            let result = crate::diff::notes::set_viewed(
                &key.repo_id,
                &crate::diff::notes::review_id(&key),
                &key,
                fingerprint.as_deref(),
            );
            let _ = tx.send(AppEvent::DiffProgressSaved {
                result: result.clone(),
            });
            result
        });
        self.diff.progress_save_worker = Some(crate::diff::model::ProgressSaveWorker {
            key: saved_key,
            fingerprint: saved_fingerprint,
            handle: worker,
        });
    }

    /// Build a shutdown-only barrier. Waiting and final writes stay off the app
    /// loop; joining the in-flight write prevents an old mark winning after undo.
    pub(crate) fn final_diff_progress_save(&mut self) -> impl FnOnce() -> bool + Send + 'static {
        let worker = self.diff.progress_save_worker.take();
        let pending = std::mem::take(&mut self.diff.pending_progress);
        move || {
            let mut saved = worker.is_none_or(|worker| matches!(worker.handle.join(), Ok(Ok(()))));
            for (key, fingerprint) in pending {
                if crate::diff::notes::set_viewed(
                    &key.repo_id,
                    &crate::diff::notes::review_id(&key),
                    &key,
                    fingerprint.as_deref(),
                )
                .is_err()
                {
                    saved = false;
                }
            }
            if !saved {
                eprintln!("Luvus: review progress not saved during shutdown");
            }
            saved
        }
    }

    fn schedule_diff_notes_load(&mut self, repo_id: String, review_id: String) {
        self.diff.loaded_review = Some(review_id.clone());
        self.diff.review_load_generation = self.diff.review_load_generation.wrapping_add(1);
        let generation = self.diff.review_load_generation;
        let mut edits = HashMap::new();
        // Switching reviews must not hide local writes still queued for this one.
        if let Some(worker) = &self.diff.progress_save_worker {
            edits.insert(worker.key.clone(), worker.fingerprint.clone());
        }
        for (key, fingerprint) in &self.diff.pending_progress {
            edits.insert(key.clone(), fingerprint.clone());
        }
        self.diff.progress_load_edits = Some(edits);
        let tx = self.app_tx.clone();
        std::thread::spawn(move || {
            let result = crate::diff::notes::load(&repo_id, &review_id).and_then(|notes| {
                crate::diff::notes::load_progress(&repo_id, &review_id)
                    .map(|progress| (notes, progress))
            });
            let _ = tx.send(AppEvent::DiffNotesLoaded {
                review_id,
                generation,
                result,
            });
        });
    }

    pub fn apply_diff_notes_loaded(
        &mut self,
        review_id: String,
        generation: u64,
        result: Result<
            (
                Vec<crate::diff::ReviewNote>,
                crate::diff::notes::ReviewProgress,
            ),
            String,
        >,
    ) -> bool {
        if self.diff.loaded_review.as_deref() != Some(review_id.as_str())
            || generation != self.diff.review_load_generation
        {
            return false;
        }
        match result {
            Ok((notes, mut progress)) => {
                for (key, fingerprint) in self.diff.progress_load_edits.take().unwrap_or_default() {
                    progress.viewed.retain(|entry| entry.key != key);
                    if crate::diff::notes::review_id(&key) == review_id {
                        if let Some(fingerprint) = fingerprint {
                            progress.viewed.push(crate::diff::notes::ViewedChange {
                                key,
                                fingerprint,
                                viewed_at_ms: crate::diff::notes::now_ms(),
                            });
                        }
                    }
                }
                self.diff.notes = notes;
                self.diff.progress = progress;
                self.apply_diff_progress();
                self.refresh_diff_note_counts();
            }
            Err(error) => self.show_toast(format!("cannot load review notes: {error}")),
        }
        true
    }

    pub fn apply_diff_note_saved(
        &mut self,
        note: crate::diff::ReviewNote,
        result: Result<(), String>,
    ) -> bool {
        match result {
            Ok(()) => {
                if let Some(existing) = self.diff.notes.iter_mut().find(|n| n.id == note.id) {
                    *existing = note;
                } else {
                    self.diff.notes.push(note);
                }
                self.refresh_diff_note_counts();
                self.show_toast("review note saved".to_string());
            }
            Err(error) => self.show_toast(format!("note not saved: {error}")),
        }
        true
    }

    pub fn apply_diff_note_removed(&mut self, id: String, result: Result<(), String>) -> bool {
        match result {
            Ok(()) => {
                self.diff.notes.retain(|note| note.id != id);
                self.refresh_diff_note_counts();
                self.show_toast("review note removed".to_string());
            }
            Err(error) => self.show_toast(format!("note not removed: {error}")),
        }
        true
    }

    pub(crate) fn refresh_diff_note_counts(&mut self) {
        if let Some(snapshot) = self.diff.snapshot.as_mut() {
            apply_note_counts(snapshot, &self.diff.notes);
        }
        self.diff.rebuild_rows();
    }

    fn apply_diff_progress(&mut self) {
        let progress = &self.diff.progress.viewed;
        if let Some(snapshot) = self.diff.snapshot.as_mut() {
            for file in &mut snapshot.files {
                file.viewed_fingerprint = progress
                    .iter()
                    .find(|entry| entry.key == file.key)
                    .map(|entry| entry.fingerprint.clone());
            }
        }
    }

    fn reconcile_missing_diff_notes(&mut self, snapshot: &crate::diff::DiffSnapshot) {
        let exact_keys: HashSet<_> = snapshot.files.iter().map(|file| &file.key).collect();
        let mut by_path: HashMap<
            (&crate::diff::DiffLayer, &crate::diff::RepoPath),
            Vec<&crate::diff::DiffFile>,
        > = HashMap::new();
        for file in &snapshot.files {
            for path in [file.key.old_path.as_ref(), file.key.new_path.as_ref()]
                .into_iter()
                .flatten()
            {
                by_path
                    .entry((&file.key.layer, path))
                    .or_default()
                    .push(file);
            }
        }
        let mut saves = Vec::new();
        for note in &mut self.diff.notes {
            if note.anchor.diff_key.repo_id != snapshot.repo_id
                || note.anchor.diff_key.worktree_id != snapshot.worktree_id
                || exact_keys.contains(&note.anchor.diff_key)
            {
                continue;
            }
            let mut candidates = Vec::new();
            for path in [
                note.anchor.diff_key.old_path.as_ref(),
                note.anchor.diff_key.new_path.as_ref(),
            ]
            .into_iter()
            .flatten()
            {
                for candidate in by_path
                    .get(&(&note.anchor.diff_key.layer, path))
                    .into_iter()
                    .flatten()
                {
                    if !candidates
                        .iter()
                        .any(|existing: &&crate::diff::DiffFile| existing.key == candidate.key)
                    {
                        candidates.push(*candidate);
                    }
                }
            }
            let previous = note.revision;
            if let [candidate] = candidates.as_slice() {
                note.anchor.diff_key = candidate.key.clone();
                note.state = crate::diff::NoteState::Outdated;
            } else if note.state != crate::diff::NoteState::Orphaned {
                note.state = crate::diff::NoteState::Orphaned;
            } else {
                continue;
            }
            note.revision = note.revision.saturating_add(1);
            note.updated_at_ms = crate::diff::notes::now_ms();
            saves.push((note.clone(), previous));
        }
        for (note, previous) in saves {
            self.save_diff_note_async(note, Some(previous));
        }
    }

    fn save_diff_note_async(&mut self, note: crate::diff::ReviewNote, expected: Option<u64>) {
        let tx = self.app_tx.clone();
        std::thread::spawn(move || {
            let result = crate::diff::notes::save(&note, expected);
            let _ = tx.send(AppEvent::DiffNoteSaved { note, result });
        });
    }

    fn selected_diff_source(&self, id: PaneId) -> Option<(crate::diff::DiffSide, u32, String)> {
        let ViewKind::Diff(view) = self.views.get(&id)? else {
            return None;
        };
        let width = self
            .pane_content_rects
            .iter()
            .find(|(pane, _)| *pane == id)
            .map(|(_, rect)| rect.width)
            .unwrap_or(120);
        let split = view.effective_split(width);
        if split {
            let anchor = view.stack_rows.get(view.selected).and_then(source_anchor)?;
            let row = view.split_rows.iter().find(|row| {
                row.new.as_ref().and_then(source_anchor) == Some(anchor)
                    || row.old.as_ref().and_then(source_anchor) == Some(anchor)
            })?;
            let preferred = match view.selected_side {
                crate::diff::DiffSide::Old => row.old.as_ref().and_then(|line| {
                    line.old_line
                        .map(|number| (crate::diff::DiffSide::Old, number, line.text.to_string()))
                }),
                crate::diff::DiffSide::New => row.new.as_ref().and_then(|line| {
                    line.new_line
                        .map(|number| (crate::diff::DiffSide::New, number, line.text.to_string()))
                }),
            };
            if preferred.is_some() {
                return preferred;
            }
            row.new
                .as_ref()
                .and_then(|line| {
                    line.new_line
                        .map(|number| (crate::diff::DiffSide::New, number, line.text.to_string()))
                })
                .or_else(|| {
                    row.old.as_ref().and_then(|line| {
                        line.old_line.map(|number| {
                            (crate::diff::DiffSide::Old, number, line.text.to_string())
                        })
                    })
                })
        } else {
            let line = view.stack_rows.get(view.selected)?;
            match view.selected_side {
                crate::diff::DiffSide::Old => line
                    .old_line
                    .map(|number| (crate::diff::DiffSide::Old, number, line.text.to_string())),
                crate::diff::DiffSide::New => line
                    .new_line
                    .map(|number| (crate::diff::DiffSide::New, number, line.text.to_string())),
            }
            .or_else(|| {
                line.new_line
                    .map(|number| (crate::diff::DiffSide::New, number, line.text.to_string()))
            })
            .or_else(|| {
                line.old_line
                    .map(|number| (crate::diff::DiffSide::Old, number, line.text.to_string()))
            })
        }
    }

    pub(crate) fn press_diff_source(
        &mut self,
        pane: PaneId,
        row: usize,
        side: crate::diff::DiffSide,
    ) {
        self.selection = None;
        self.focus_pane_global(pane);
        let Some(ViewKind::Diff(view)) = self.views.get_mut(&pane) else {
            return;
        };
        view.selected = row;
        view.selected_side = side;
        if !view.note_selecting {
            return;
        }

        let Some(anchor) = view
            .stack_rows
            .get(row)
            .and_then(|line| source_anchor_on_side(line, side))
        else {
            return;
        };
        view.range_anchor = Some(anchor);
        self.diff_note_drag = Some(pane);
    }

    pub(crate) fn drag_diff_source(
        &mut self,
        pane: PaneId,
        row: usize,
        side: crate::diff::DiffSide,
    ) {
        if self.diff_note_drag != Some(pane) {
            return;
        }
        let Some(ViewKind::Diff(view)) = self.views.get_mut(&pane) else {
            return;
        };
        if view.range_anchor.map(|(anchor_side, _)| anchor_side) != Some(side)
            || view
                .stack_rows
                .get(row)
                .and_then(|line| source_anchor_on_side(line, side))
                .is_none()
        {
            return;
        }
        view.selected = row;
        view.selected_side = side;
    }

    pub(crate) fn finish_diff_source_drag(&mut self) {
        let Some(pane) = self.diff_note_drag.take() else {
            return;
        };
        let content = self
            .pane_content_rects
            .iter()
            .find(|(p, _)| *p == pane)
            .map(|(_, rect)| *rect)
            .unwrap_or(Rect::new(0, 0, 80, 22));
        let viewport = content.height.saturating_sub(2) as usize;
        let marker_style = self.config.layout.diff_marker_style;
        let Some(ViewKind::Diff(view)) = self.views.get_mut(&pane) else {
            return;
        };
        view.note_selecting = false;
        view.note_draft = Some(String::new());
        view.scroll = view.selected.saturating_sub(viewport.saturating_sub(9));
        let split = view.effective_split(content.width);
        view.ensure_horizontal_visible(content.width, marker_style, split);
    }

    fn commit_diff_note(&mut self, id: PaneId, body: String) {
        let edit_id = self.views.get_mut(&id).and_then(|view| match view {
            ViewKind::Diff(view) => view.note_edit_id.take(),
            _ => None,
        });
        if let Some(edit_id) = edit_id {
            let Some(existing) = self
                .diff
                .notes
                .iter()
                .find(|note| note.id == edit_id)
                .cloned()
            else {
                self.show_toast("review note disappeared".to_string());
                return;
            };
            let mut updated = existing.clone();
            updated.body = body;
            updated.revision = updated.revision.saturating_add(1);
            updated.updated_at_ms = crate::diff::notes::now_ms();
            self.save_diff_note_async(updated, Some(existing.revision));
            return;
        }
        let Some((side, line, context)) = self.selected_diff_source(id) else {
            self.show_toast("select a source line first".to_string());
            return;
        };
        let Some(ViewKind::Diff(view)) = self.views.get(&id) else {
            return;
        };
        let mut start = line;
        let mut end = line;
        if let Some((range_side, range_start)) = view.range_anchor {
            if range_side == side {
                start = range_start.min(line);
                end = range_start.max(line);
            }
        }
        let key = view.key.clone();
        let review_id = crate::diff::notes::review_id(&key);
        let now = crate::diff::notes::now_ms();
        let note = crate::diff::ReviewNote {
            id: crate::diff::notes::note_id(),
            review_id,
            author: "user".to_string(),
            kind: crate::diff::NoteKind::Issue,
            body,
            anchor: crate::diff::notes::NoteAnchor {
                diff_key: key,
                side,
                start_line: start,
                end_line: end,
                context_sha256: crate::diff::notes::context_hash(&context),
                context: context.chars().take(512).collect(),
            },
            state: crate::diff::NoteState::Open,
            deliveries: Vec::new(),
            revision: 1,
            created_at_ms: now,
            updated_at_ms: now,
        };
        if let Some(ViewKind::Diff(view)) = self.views.get_mut(&id) {
            view.range_anchor = None;
            view.note_selecting = false;
        }
        self.save_diff_note_async(note, None);
    }

    fn current_diff_note_ids(&self, id: PaneId) -> Vec<String> {
        let Some((side, line, _)) = self.selected_diff_source(id) else {
            return Vec::new();
        };
        let Some(ViewKind::Diff(view)) = self.views.get(&id) else {
            return Vec::new();
        };
        self.diff
            .notes
            .iter()
            .filter(|note| {
                note.anchor.diff_key == view.key
                    && note.anchor.side == side
                    && line >= note.anchor.start_line
                    && line <= note.anchor.end_line
            })
            .map(|note| note.id.clone())
            .collect()
    }

    fn toggle_current_diff_note_selection(&mut self, id: PaneId) {
        let Some(note_id) = self.current_diff_note_ids(id).into_iter().next() else {
            self.show_toast("no review note on this line".to_string());
            return;
        };
        if !self.diff.selected_notes.remove(&note_id) {
            self.diff.selected_notes.insert(note_id);
        }
    }

    fn edit_current_diff_note(&mut self, id: PaneId) {
        let Some(note_id) = self.current_diff_note_ids(id).into_iter().next() else {
            self.show_toast("no review note on this line".to_string());
            return;
        };
        self.edit_diff_note(id, &note_id);
    }

    pub(crate) fn edit_diff_note(&mut self, id: PaneId, note_id: &str) {
        let Some(note) = self
            .diff
            .notes
            .iter()
            .find(|note| note.id == note_id)
            .cloned()
        else {
            self.show_toast("review note disappeared".to_string());
            return;
        };
        let Some(selected) = self.views.get(&id).and_then(|view| match view {
            ViewKind::Diff(view) if note.anchor.diff_key == view.key => {
                view.stack_rows.iter().position(|line| {
                    source_anchor_on_side(line, note.anchor.side)
                        == Some((note.anchor.side, note.anchor.end_line))
                })
            }
            _ => None,
        }) else {
            self.show_toast("review note source is no longer visible".to_string());
            return;
        };
        self.selection = None;
        self.diff_note_drag = None;
        self.focus_pane_global(id);
        let viewport = self
            .pane_content_rects
            .iter()
            .find(|(pane, _)| *pane == id)
            .map(|(_, rect)| rect.height.saturating_sub(2) as usize)
            .unwrap_or(20);
        if let Some(ViewKind::Diff(view)) = self.views.get_mut(&id) {
            view.selected = selected;
            view.selected_side = note.anchor.side;
            view.range_anchor = Some((note.anchor.side, note.anchor.start_line));
            view.scroll = selected.saturating_sub(viewport.saturating_sub(9));
            view.note_selecting = false;
            view.note_edit_id = Some(note.id);
            view.note_draft = Some(note.body);
        }
    }

    fn toggle_current_diff_note_resolved(&mut self, id: PaneId) {
        let Some(note_id) = self.current_diff_note_ids(id).into_iter().next() else {
            self.show_toast("no review note on this line".to_string());
            return;
        };
        let Some(existing) = self
            .diff
            .notes
            .iter()
            .find(|note| note.id == note_id)
            .cloned()
        else {
            return;
        };
        let mut updated = existing.clone();
        updated.state = if existing.state == crate::diff::NoteState::Resolved {
            crate::diff::NoteState::Open
        } else {
            crate::diff::NoteState::Resolved
        };
        updated.revision = updated.revision.saturating_add(1);
        updated.updated_at_ms = crate::diff::notes::now_ms();
        self.save_diff_note_async(updated, Some(existing.revision));
    }

    fn remove_current_diff_note(&mut self, id: PaneId) {
        let Some(note_id) = self.current_diff_note_ids(id).into_iter().next() else {
            self.show_toast("no review note on this line".to_string());
            return;
        };
        let Some(note) = self
            .diff
            .notes
            .iter()
            .find(|note| note.id == note_id)
            .cloned()
        else {
            return;
        };
        let tx = self.app_tx.clone();
        std::thread::spawn(move || {
            let result = crate::diff::notes::remove(&note, Some(note.revision));
            let _ = tx.send(AppEvent::DiffNoteRemoved {
                id: note.id,
                result,
            });
        });
    }

    fn open_diff_agent_picker(&mut self, id: PaneId) {
        let default_scope = if self.current_diff_note_ids(id).is_empty() {
            crate::diff::DiffSendScope::CurrentFile
        } else {
            crate::diff::DiffSendScope::CurrentNote
        };
        let mut choices = Vec::new();
        for (pane, status) in &self.status {
            if !self.is_agent_pane(*pane) || !self.panes.contains_key(pane) {
                continue;
            }
            let location = self
                .workspaces
                .iter()
                .enumerate()
                .find_map(|(wi, workspace)| {
                    workspace.tabs.iter().enumerate().find_map(|(ti, tab)| {
                        tab.layout
                            .leaves()
                            .contains(pane)
                            .then(|| (wi, ti, workspace.name.clone()))
                    })
                });
            let (workspace_index, tab, workspace) =
                location.unwrap_or((usize::MAX, 0, "unknown".to_string()));
            let name = self
                .agent_name_for(*pane)
                .map(str::to_string)
                .unwrap_or_else(|| format!("p{}", pane.0));
            choices.push((
                workspace_index != self.active_ws,
                workspace_index,
                crate::diff::DiffAgentChoice {
                    pane: *pane,
                    label: format!(
                        "{name} · {} · {} · {workspace}/tab {}",
                        status.agent,
                        status.state.label(),
                        tab + 1
                    ),
                },
            ));
        }
        choices.sort_by_key(|(outside, workspace, choice)| (*outside, *workspace, choice.pane.0));
        let choices: Vec<_> = choices.into_iter().map(|(_, _, choice)| choice).collect();
        if choices.is_empty() {
            self.show_toast("no live agents available".to_string());
            return;
        }
        self.diff_agent_picker = Some(crate::diff::DiffAgentPicker {
            view: id,
            choices,
            cursor: 0,
            scope: default_scope,
        });
    }

    fn picker_note_ids(&self, picker: &crate::diff::DiffAgentPicker) -> Vec<String> {
        let key = self.views.get(&picker.view).and_then(|view| match view {
            ViewKind::Diff(view) => Some(&view.key),
            _ => None,
        });
        match picker.scope {
            crate::diff::DiffSendScope::CurrentNote => self
                .current_diff_note_ids(picker.view)
                .into_iter()
                .take(1)
                .collect(),
            crate::diff::DiffSendScope::SelectedNotes => {
                self.diff.selected_notes.iter().cloned().collect()
            }
            crate::diff::DiffSendScope::CurrentFile => self
                .diff
                .notes
                .iter()
                .filter(|note| Some(&note.anchor.diff_key) == key)
                .filter(|note| note.state == crate::diff::NoteState::Open)
                .map(|note| note.id.clone())
                .collect(),
            crate::diff::DiffSendScope::EntireReview => self
                .diff
                .notes
                .iter()
                .filter(|note| note.state == crate::diff::NoteState::Open)
                .map(|note| note.id.clone())
                .collect(),
        }
    }

    fn handle_diff_agent_picker_key(&mut self, key: KeyEvent) -> bool {
        let Some(picker) = self.diff_agent_picker.as_mut() else {
            return false;
        };
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.diff_agent_picker = None,
            KeyCode::Tab => picker.scope = picker.scope.cycle(),
            KeyCode::Up | KeyCode::Char('k') => picker.cursor = picker.cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                picker.cursor = (picker.cursor + 1).min(picker.choices.len().saturating_sub(1))
            }
            KeyCode::Enter => {
                let Some(picker) = self.diff_agent_picker.take() else {
                    return true;
                };
                let Some(choice) = picker.choices.get(picker.cursor) else {
                    return true;
                };
                let ids = self.picker_note_ids(&picker);
                match self.deliver_diff_notes(choice.pane, &choice.label, &ids) {
                    Ok(count) => self.show_toast(format!("sent {count} review note(s)")),
                    Err(error) => self.show_toast(format!("review notes not sent: {error}")),
                }
            }
            _ => {}
        }
        true
    }

    pub(crate) fn deliver_diff_notes(
        &mut self,
        target: PaneId,
        target_label: &str,
        ids: &[String],
    ) -> Result<usize, String> {
        if !self.is_agent_pane(target) {
            return Err("target pane is not a running agent".to_string());
        }
        let selected: Vec<_> = self
            .diff
            .notes
            .iter()
            .filter(|note| ids.contains(&note.id))
            .cloned()
            .collect();
        let repo = self
            .diff
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.repo_root.display().to_string())
            .unwrap_or_default();
        let message = crate::diff::message::build_handoff(&repo, &selected)?;
        let pane = self
            .panes
            .get(&target)
            .ok_or_else(|| "target pane closed before delivery".to_string())?;
        pane.try_submit_text_with_settle(&message, super::AGENT_MESSAGE_SETTLE)?;
        let delivered_at = crate::diff::notes::now_ms();
        for selected_note in &selected {
            if let Some(index) = self
                .diff
                .notes
                .iter()
                .position(|note| note.id == selected_note.id)
            {
                let previous = self.diff.notes[index].revision;
                let mut updated = self.diff.notes[index].clone();
                updated.deliveries.push(crate::diff::notes::NoteDelivery {
                    target: target_label.to_string(),
                    delivered_at_ms: delivered_at,
                });
                updated.revision = updated.revision.saturating_add(1);
                updated.updated_at_ms = delivered_at;
                self.diff.notes[index] = updated.clone();
                self.save_diff_note_async(updated, Some(previous));
            }
        }
        Ok(selected.len())
    }

    fn navigate_diff_file(&mut self, id: PaneId, delta: isize) {
        let Some(ViewKind::Diff(view)) = self.views.get(&id) else {
            return;
        };
        let current = view.key.clone();
        let Some(snapshot) = self.diff.snapshot.as_ref() else {
            return;
        };
        let Some(index) = snapshot.files.iter().position(|file| file.key == current) else {
            return;
        };
        let next = (index as isize + delta)
            .clamp(0, snapshot.files.len().saturating_sub(1) as isize) as usize;
        let key = snapshot.files[next].key.clone();
        if key == current {
            return;
        }
        if let Some(ViewKind::Diff(view)) = self.views.get_mut(&id) {
            view.key = key.clone();
            view.range_anchor = None;
            view.note_draft = None;
            view.note_edit_id = None;
        }
        self.diff.selected_key = Some(key);
        self.schedule_diff_read(id);
    }

    fn navigate_diff_note(&mut self, id: PaneId, delta: isize) {
        let Some(ViewKind::Diff(view)) = self.views.get(&id) else {
            return;
        };
        let mut rows: Vec<usize> = self
            .diff
            .notes
            .iter()
            .filter(|note| {
                note.anchor.diff_key == view.key && note.state != crate::diff::NoteState::Resolved
            })
            .filter_map(|note| {
                view.stack_rows.iter().position(|line| {
                    source_anchor(line).is_some_and(|(side, number)| {
                        side == note.anchor.side
                            && number >= note.anchor.start_line
                            && number <= note.anchor.end_line
                    })
                })
            })
            .collect();
        rows.sort_unstable();
        rows.dedup();
        let pane_width = self
            .pane_content_rects
            .iter()
            .find(|(pane, _)| *pane == id)
            .map(|(_, rect)| rect.width)
            .unwrap_or(80);
        let marker_style = self.config.layout.diff_marker_style;
        let is_split = view.effective_split(pane_width);
        let next = if delta > 0 {
            rows.into_iter().find(|row| *row > view.selected)
        } else {
            rows.into_iter().rev().find(|row| *row < view.selected)
        };
        if let (Some(row), Some(ViewKind::Diff(view))) = (next, self.views.get_mut(&id)) {
            view.selected = row;
            view.scroll = row.saturating_sub(2);
            view.ensure_horizontal_visible(pane_width, marker_style, is_split);
        }
    }

    pub fn handle_diff_key(&mut self, id: PaneId, key: KeyEvent) -> bool {
        if self
            .diff_agent_picker
            .as_ref()
            .is_some_and(|picker| picker.view == id)
        {
            return self.handle_diff_agent_picker_key(key);
        }
        let current_anchor = self
            .selected_diff_source(id)
            .map(|(side, line, _)| (side, line));
        let viewport = self
            .pane_content_rects
            .iter()
            .find(|(pane, _)| *pane == id)
            .map(|(_, rect)| rect.height.saturating_sub(2) as usize)
            .unwrap_or(20);
        let pane_width = self
            .pane_content_rects
            .iter()
            .find(|(pane, _)| *pane == id)
            .map(|(_, rect)| rect.width)
            .unwrap_or(80);
        let marker_style = self.config.layout.diff_marker_style;
        let (is_split, wraps_lines) = {
            let Some(ViewKind::Diff(view)) = self.views.get(&id) else {
                return false;
            };
            (
                view.effective_split(pane_width),
                view.effective_wrap(pane_width),
            )
        };

        enum Deferred {
            None,
            Save(String),
            Refresh,
            Viewed,
            Filter,
            SelectNote,
            EditNote,
            ResolveNote,
            RemoveNote,
            Send,
            Context(i16),
            File(isize),
            Note(isize),
            Close,
        }
        // Index note cards once, and only when this key can scroll Stack.
        // `s` is included because it may leave Split or Auto for Stack after
        // the pre-key layout check. Search and the note editor never read it.
        let note_rows = match self.views.get(&id) {
            Some(ViewKind::Diff(view))
                if (!is_split || matches!(key.code, KeyCode::Char('s')))
                    && view.note_draft.is_none()
                    && view.search.is_none()
                    && !view.note_selecting =>
            {
                crate::ui::stack_note_index(view, &self.diff.notes, pane_width)
            }
            _ => std::collections::HashMap::new(),
        };
        let mut deferred = Deferred::None;
        {
            let Some(ViewKind::Diff(view)) = self.views.get_mut(&id) else {
                return false;
            };
            // A held key repeats continuous navigation and text editing only.
            // Toggles, note mutations, file jumps, refreshes, and agent sends
            // leave this DIFF receiver active, so their repeats do nothing.
            if super::is_key_repeat(&key) {
                let ctrl = super::keys::is_ctrl_chord(key.modifiers);
                let action = if view.note_draft.is_some() || view.note_selecting {
                    false
                } else if view.search.is_some() {
                    ctrl && key.code == KeyCode::Char('i')
                } else {
                    matches!(
                        key.code,
                        KeyCode::Char(
                            's' | 'w'
                                | 'v'
                                | '+'
                                | '='
                                | '-'
                                | 'J'
                                | 'K'
                                | 'N'
                                | 'P'
                                | ' '
                                | 'e'
                                | 'x'
                                | 'D'
                                | 'a'
                                | 'r'
                                | 'm'
                                | 'f'
                        )
                    )
                };
                if action {
                    return false;
                }
            }
            if view.note_draft.is_some() {
                match key.code {
                    KeyCode::Char(c) => {
                        if let Some(draft) = view.note_draft.as_mut() {
                            draft.push(c);
                        }
                    }
                    KeyCode::Backspace => {
                        if let Some(draft) = view.note_draft.as_mut() {
                            draft.pop();
                        }
                    }
                    KeyCode::Enter
                        if key
                            .modifiers
                            .contains(ratatui::crossterm::event::KeyModifiers::SHIFT) =>
                    {
                        if let Some(draft) = view.note_draft.as_mut() {
                            draft.push('\n');
                        }
                    }
                    KeyCode::Enter => {
                        let body = view.note_draft.take().unwrap_or_default();
                        if !body.trim().is_empty() {
                            deferred = Deferred::Save(body);
                        } else if view.note_edit_id.is_none() {
                            view.range_anchor = None;
                        }
                    }
                    KeyCode::Esc => {
                        view.note_draft = None;
                        if view.note_edit_id.take().is_none() {
                            view.range_anchor = None;
                        }
                    }
                    _ => return false,
                }
            } else if view.note_selecting {
                let max = view.stack_rows.len().saturating_sub(1);
                match key.code {
                    KeyCode::Char('j') | KeyCode::Down => {
                        view.selected = (view.selected + 1).min(max)
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        view.selected = view.selected.saturating_sub(1)
                    }
                    KeyCode::Char('d') | KeyCode::PageDown => {
                        view.selected = (view.selected + viewport / 2).min(max)
                    }
                    KeyCode::Char('u') | KeyCode::PageUp => {
                        view.selected = view.selected.saturating_sub(viewport / 2)
                    }
                    KeyCode::Char('g') | KeyCode::Home => view.selected = 0,
                    KeyCode::Char('G') | KeyCode::End => view.selected = max,
                    KeyCode::Left => view.selected_side = crate::diff::DiffSide::Old,
                    KeyCode::Right => view.selected_side = crate::diff::DiffSide::New,
                    KeyCode::Enter => {
                        if selected_view_anchor(view).is_some() {
                            view.note_selecting = false;
                            view.note_draft = Some(String::new());
                            view.scroll = view.selected.saturating_sub(viewport.saturating_sub(9));
                        }
                    }
                    KeyCode::Char('n') | KeyCode::Esc => {
                        view.note_selecting = false;
                        view.range_anchor = None;
                    }
                    _ => return false,
                }
                if view.selected < view.scroll {
                    view.scroll = view.selected;
                } else if view.selected >= view.scroll.saturating_add(viewport) {
                    view.scroll = view.selected.saturating_sub(viewport.saturating_sub(1));
                }
                view.ensure_horizontal_visible(pane_width, marker_style, is_split);
            } else if view.search.is_some() {
                let editing = view.search.as_ref().is_some_and(|search| search.editing);
                match key.code {
                    KeyCode::Char('i') if super::keys::is_ctrl_chord(key.modifiers) => {
                        view.search_toggle_case();
                        if !editing {
                            view.scroll = view.selected.saturating_sub(viewport / 2);
                        }
                    }
                    KeyCode::Char('u') if super::keys::is_ctrl_chord(key.modifiers) => {
                        view.search_clear()
                    }
                    KeyCode::Char(c) if editing && !super::keys::is_ctrl_chord(key.modifiers) => {
                        view.search_push(c)
                    }
                    KeyCode::Backspace if editing => view.search_backspace(),
                    KeyCode::Enter if editing => {
                        view.search_commit();
                        view.scroll = view.selected.saturating_sub(viewport / 2);
                        view.ensure_horizontal_visible(pane_width, marker_style, is_split);
                    }
                    KeyCode::Char('n') if !editing => {
                        view.search_step(true);
                        view.scroll = view.selected.saturating_sub(viewport / 2);
                    }
                    KeyCode::Char('N') if !editing => {
                        view.search_step(false);
                        view.scroll = view.selected.saturating_sub(viewport / 2);
                    }
                    KeyCode::Esc => view.search = None,
                    _ => {}
                }
            } else {
                let row_count = view.stack_rows.len();
                let max = row_count.saturating_sub(1);
                let old_selected = view.selected;
                // Only a one-row move may use the previous frame. Jumps such
                // as g/G, paging, and hunk navigation already choose a scroll
                // position for a row that was not drawn.
                let mut single_step = false;
                match key.code {
                    KeyCode::Char('j') | KeyCode::Down => {
                        let next = (view.selected + 1).min(max);
                        single_step = next != view.selected;
                        view.selected = next;
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        let next = view.selected.saturating_sub(1);
                        single_step = next != view.selected;
                        view.selected = next;
                    }
                    KeyCode::Char('d') | KeyCode::PageDown => {
                        view.selected = (view.selected + viewport / 2).min(max)
                    }
                    KeyCode::Char('u') | KeyCode::PageUp => {
                        view.selected = view.selected.saturating_sub(viewport / 2)
                    }
                    KeyCode::Char('g') | KeyCode::Home => view.selected = 0,
                    KeyCode::Char('G') | KeyCode::End => view.selected = max,
                    KeyCode::Left => view.selected_side = crate::diff::DiffSide::Old,
                    KeyCode::Right => view.selected_side = crate::diff::DiffSide::New,
                    KeyCode::Char('h') if !is_split && !wraps_lines => {
                        view.horizontal = view.horizontal.saturating_sub(8)
                    }
                    KeyCode::Char('l') if !is_split && !wraps_lines => {
                        view.horizontal = view.horizontal.saturating_add(8)
                    }
                    KeyCode::Char('h' | 'l') => {}
                    KeyCode::Char('s') => {
                        // When Auto resolves to Split at this viewport width,
                        // skip directly to Stack so the user doesn't need to
                        // press 's' twice to see a visual change.
                        let was_effectively_split = matches!(
                            view.preference,
                            crate::diff::DiffLayoutPreference::Split
                                | crate::diff::DiffLayoutPreference::Auto
                        ) && pane_width >= 96;
                        if was_effectively_split
                            && view.preference == crate::diff::DiffLayoutPreference::Auto
                        {
                            view.preference = crate::diff::DiffLayoutPreference::Stack;
                        } else {
                            view.preference = view.preference.cycle();
                        }
                    }
                    KeyCode::Char('w') => view.wrap = !view.wrap,
                    KeyCode::Char('+') | KeyCode::Char('=') => deferred = Deferred::Context(1),
                    KeyCode::Char('-') => deferred = Deferred::Context(-1),
                    KeyCode::Char('J') => deferred = Deferred::File(1),
                    KeyCode::Char('K') => deferred = Deferred::File(-1),
                    KeyCode::Char('N') => deferred = Deferred::Note(1),
                    KeyCode::Char('P') => deferred = Deferred::Note(-1),
                    KeyCode::Char('}') => {
                        if let Some(next) = view
                            .stack_rows
                            .iter()
                            .enumerate()
                            .skip(view.selected.saturating_add(1))
                            .find_map(|(index, line)| {
                                (line.kind == crate::diff::DiffLineKind::Header).then_some(index)
                            })
                        {
                            view.selected = next;
                            view.ensure_horizontal_visible(pane_width, marker_style, is_split);
                        }
                    }
                    KeyCode::Char('{') => {
                        if let Some(previous) = view
                            .stack_rows
                            .iter()
                            .enumerate()
                            .take(view.selected)
                            .rev()
                            .find_map(|(index, line)| {
                                (line.kind == crate::diff::DiffLineKind::Header).then_some(index)
                            })
                        {
                            view.selected = previous;
                            view.ensure_horizontal_visible(pane_width, marker_style, is_split);
                        }
                    }
                    KeyCode::Char('/') => view.search_begin(),
                    KeyCode::Char('v') => {
                        view.range_anchor = match (view.range_anchor, current_anchor) {
                            (Some(_), _) => None,
                            (None, anchor) => anchor,
                        };
                    }
                    KeyCode::Char('n') => {
                        view.note_selecting = true;
                        view.note_edit_id = None;
                        view.range_anchor = current_anchor;
                    }
                    KeyCode::Char(' ') => deferred = Deferred::SelectNote,
                    KeyCode::Char('e') => deferred = Deferred::EditNote,
                    KeyCode::Char('x') => deferred = Deferred::ResolveNote,
                    KeyCode::Char('D') => deferred = Deferred::RemoveNote,
                    KeyCode::Char('a') => deferred = Deferred::Send,
                    KeyCode::Char('r') => deferred = Deferred::Refresh,
                    KeyCode::Char('m') => deferred = Deferred::Viewed,
                    KeyCode::Char('f') => deferred = Deferred::Filter,
                    KeyCode::Char('q') => deferred = Deferred::Close,
                    KeyCode::Esc => deferred = Deferred::Close,
                    _ => return false,
                }
                if view.effective_split(pane_width) {
                    if view.selected < view.scroll {
                        view.scroll = view.selected;
                    } else if view.selected >= view.scroll.saturating_add(viewport) {
                        view.scroll = view.selected.saturating_sub(viewport.saturating_sub(1));
                    }
                } else {
                    // Stack jumps use rendered height. Unwrapped rows stay one
                    // screen row, so G still pins the last row to the bottom.
                    view.scroll = crate::ui::stack_jump_scroll(
                        view,
                        &note_rows,
                        viewport,
                        pane_width,
                        marker_style,
                    );
                }
                // Source-row counts underestimate height when rows wrap or notes
                // occupy screen space. The previous frame records every rendered
                // stack row, including headers and no-newline markers. A one-row
                // move that was not among them anchors at the top. Longer jumps
                // keep the scroll chosen above.
                if single_step
                    && !self
                        .diff_source_rects
                        .iter()
                        .any(|(pane, row, _, _)| *pane == id && *row == view.selected)
                    && view.stack_rows.get(view.selected).is_some()
                {
                    view.scroll = view.selected;
                }
                // Recompute effective split after s/w may have changed
                // preference or wrap.
                let now_split = view.effective_split(pane_width);
                if view.selected != old_selected
                    || now_split != is_split
                    || matches!(key.code, KeyCode::Char('h' | 'l'))
                {
                    view.ensure_horizontal_visible(pane_width, marker_style, now_split);
                }
            }
        }
        match deferred {
            Deferred::None => {}
            Deferred::Save(body) => self.commit_diff_note(id, body),
            Deferred::Refresh => self.schedule_diff_read(id),
            Deferred::Viewed => self.toggle_active_diff_viewed(),
            Deferred::Filter => {
                self.diff.filter = self.diff.filter.cycle();
                self.rebuild_diff_rows_after_filter();
            }
            Deferred::SelectNote => self.toggle_current_diff_note_selection(id),
            Deferred::EditNote => self.edit_current_diff_note(id),
            Deferred::ResolveNote => self.toggle_current_diff_note_resolved(id),
            Deferred::RemoveNote => self.remove_current_diff_note(id),
            Deferred::Send => self.open_diff_agent_picker(id),
            Deferred::Context(delta) => {
                if let Some(ViewKind::Diff(view)) = self.views.get_mut(&id) {
                    view.context_lines = (view.context_lines as i32 + delta as i32)
                        .clamp(0, i32::from(crate::diff::MAX_CONTEXT_LINES))
                        as u16;
                }
                self.schedule_diff_read(id);
            }
            Deferred::File(delta) => self.navigate_diff_file(id, delta),
            Deferred::Note(delta) => self.navigate_diff_note(id, delta),
            Deferred::Close => self.close_pane(id),
        }
        true
    }
}

/// Canonicalize the longest existing prefix, retaining a missing filename or
/// directory tail. Git can report deleted paths, while macOS may spell the
/// workspace and `git rev-parse` root through different `/var` aliases.
fn canonicalize_with_missing_tail(path: &Path) -> PathBuf {
    let mut cursor = path;
    let mut tail = Vec::new();
    loop {
        if let Ok(mut resolved) = cursor.canonicalize() {
            for component in tail.iter().rev() {
                resolved.push(component);
            }
            return resolved;
        }
        let (Some(name), Some(parent)) = (cursor.file_name(), cursor.parent()) else {
            return path.to_path_buf();
        };
        tail.push(name.to_os_string());
        cursor = parent;
    }
}

fn apply_note_counts(snapshot: &mut crate::diff::DiffSnapshot, notes: &[crate::diff::ReviewNote]) {
    let mut counts: HashMap<&crate::diff::DiffKey, usize> = HashMap::new();
    for note in notes {
        if note.state != crate::diff::NoteState::Resolved {
            *counts.entry(&note.anchor.diff_key).or_default() += 1;
        }
    }
    for file in &mut snapshot.files {
        file.unresolved_notes = counts.get(&file.key).copied().unwrap_or(0);
    }
}

fn source_anchor(line: &crate::diff::DiffLine) -> Option<(crate::diff::DiffSide, u32)> {
    line.new_line
        .map(|number| (crate::diff::DiffSide::New, number))
        .or_else(|| {
            line.old_line
                .map(|number| (crate::diff::DiffSide::Old, number))
        })
}

fn source_anchor_on_side(
    line: &crate::diff::DiffLine,
    side: crate::diff::DiffSide,
) -> Option<(crate::diff::DiffSide, u32)> {
    match side {
        crate::diff::DiffSide::Old => line
            .old_line
            .map(|number| (crate::diff::DiffSide::Old, number)),
        crate::diff::DiffSide::New => line
            .new_line
            .map(|number| (crate::diff::DiffSide::New, number)),
    }
}

fn selected_view_anchor(view: &crate::diff::DiffView) -> Option<(crate::diff::DiffSide, u32)> {
    let line = view.stack_rows.get(view.selected)?;
    match view.selected_side {
        crate::diff::DiffSide::Old => line
            .old_line
            .map(|number| (crate::diff::DiffSide::Old, number)),
        crate::diff::DiffSide::New => line
            .new_line
            .map(|number| (crate::diff::DiffSide::New, number)),
    }
    .or_else(|| source_anchor(line))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    use super::*;
    use crate::diff::model::{DiffHunk, FileDiff};
    use crate::diff::{
        DiffFile, DiffFileStatus, DiffLayer, DiffLine, DiffLineKind, DiffLoad, DiffSnapshot,
        RepoPath,
    };

    #[test]
    fn viewed_toggle_updates_filters_and_persists_latest_rapid_intent() {
        let _env = crate::persist::test_env("diff-viewed-toggle");
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 32, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key.clone(), OpenTarget::Tab);
        let id = app.layout().focus;
        app.diff.filter = crate::diff::model::DiffFilter::Unviewed;
        let press = KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE);
        assert!(app.handle_diff_key(id, press));
        assert!(app.diff.snapshot.as_ref().unwrap().files[0].viewed());
        assert!(app
            .diff
            .progress
            .viewed
            .iter()
            .any(|entry| entry.key == key));
        assert!(!app
            .diff
            .rows
            .iter()
            .any(|row| matches!(row, crate::diff::DiffListRow::File(_))));
        let repeat = KeyEvent {
            kind: ratatui::crossterm::event::KeyEventKind::Repeat,
            ..press
        };
        app.handle_diff_key(id, repeat);
        assert!(app.diff.snapshot.as_ref().unwrap().files[0].viewed());
        // Toggle repeatedly before consuming completion events. Saves must not
        // race and restore an older viewed fingerprint on disk.
        for _ in 0..3 {
            app.handle_diff_key(id, press);
        }
        assert!(!app.diff.snapshot.as_ref().unwrap().files[0].viewed());
        assert!(app.diff.progress.viewed.is_empty());
        assert!(app
            .diff
            .rows
            .iter()
            .any(|row| matches!(row, crate::diff::DiffListRow::File(_))));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.diff.progress_save_inflight {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap();
            if let AppEvent::DiffProgressSaved { .. } = event {
                app.handle_event(event);
            }
        }
        assert!(crate::diff::notes::load_progress(
            &key.repo_id,
            &crate::diff::notes::review_id(&key)
        )
        .unwrap()
        .viewed
        .is_empty());
        // A previously viewed version that has changed is marked current, not
        // cleared, on the next press.
        app.diff.snapshot.as_mut().unwrap().files[0].viewed_fingerprint =
            Some("older-version".into());
        app.handle_diff_key(id, press);
        assert!(app.diff.snapshot.as_ref().unwrap().files[0].viewed());
        while app.diff.progress_save_inflight {
            let event = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            if let AppEvent::DiffProgressSaved { .. } = event {
                app.handle_event(event);
            }
        }
        let progress =
            crate::diff::notes::load_progress(&key.repo_id, &crate::diff::notes::review_id(&key))
                .unwrap();
        assert_eq!(progress.viewed[0].fingerprint, "file");
    }

    #[test]
    fn diff_progress_shutdown_saves_queued_undo_without_completion_dispatch() {
        let _env = crate::persist::test_env("diff-progress-shutdown");
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 32, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key.clone(), OpenTarget::Tab);
        app.toggle_active_diff_viewed();
        app.toggle_active_diff_viewed();
        // The event loop can stop before dispatching the first completion.
        loop {
            if matches!(
                rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(),
                AppEvent::DiffProgressSaved { .. }
            ) {
                break;
            }
        }
        assert_eq!(app.diff.pending_progress.len(), 1);
        app.finish_session_persistence();
        assert!(crate::diff::notes::load_progress(
            &key.repo_id,
            &crate::diff::notes::review_id(&key)
        )
        .unwrap()
        .viewed
        .is_empty());
    }

    #[test]
    fn diff_progress_completion_without_workspace_drains_other_review() {
        let _env = crate::persist::test_env("diff-progress-no-workspace");
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 32, tx).unwrap();
        let first = install_snapshot(&mut app);
        app.open_diff_view(first.clone(), OpenTarget::Tab);
        app.toggle_active_diff_viewed();
        app.toggle_active_diff_viewed();
        let mut other = first.clone();
        other.worktree_id = "other-workspace".into();
        app.diff
            .pending_progress
            .push_back((other.clone(), Some("other".into())));
        app.workspaces.clear();
        while app.diff.progress_save_inflight {
            let event = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            if matches!(event, AppEvent::DiffProgressSaved { .. }) {
                assert!(
                    app.handle_event(event),
                    "completion must settle without a workspace"
                );
            }
        }
        assert!(app.diff.pending_progress.is_empty());
        assert!(crate::diff::notes::load_progress(
            &first.repo_id,
            &crate::diff::notes::review_id(&first)
        )
        .unwrap()
        .viewed
        .is_empty());
        let progress = crate::diff::notes::load_progress(
            &other.repo_id,
            &crate::diff::notes::review_id(&other),
        )
        .unwrap();
        assert_eq!(progress.viewed[0].key, other);
    }

    #[test]
    fn diff_progress_replaced_load_cannot_consume_current_toggle_edits() {
        let _env = crate::persist::test_env("diff-progress-replaced-load");
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 32, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key.clone(), OpenTarget::Tab);
        let review = crate::diff::notes::review_id(&key);
        app.schedule_diff_notes_load(key.repo_id.clone(), review.clone());
        let old = loop {
            let event = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            if matches!(event, AppEvent::DiffNotesLoaded { .. }) {
                break event;
            }
        };
        // An A -> B -> A workspace switch can issue another load for A.
        app.schedule_diff_notes_load(key.repo_id.clone(), review);
        let current = loop {
            let event = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            if matches!(event, AppEvent::DiffNotesLoaded { .. }) {
                break event;
            }
        };
        app.toggle_active_diff_viewed();
        app.handle_event(old);
        app.handle_event(current);
        assert!(app.diff.snapshot.as_ref().unwrap().files[0].viewed());
        app.finish_session_persistence();
    }

    #[test]
    fn diff_progress_failed_write_reports_error_and_allows_later_saves() {
        let _env = crate::persist::test_env("diff-progress-write-failure");
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 32, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key.clone(), OpenTarget::Tab);
        let review = crate::diff::notes::review_id(&key);
        let path = crate::diff::notes::notes_root()
            .join(&key.repo_id)
            .join(&review)
            .join("review.json");
        // A directory at the file path makes persistence fail on every OS.
        std::fs::create_dir_all(&path).unwrap();
        app.toggle_active_diff_viewed();
        loop {
            let event = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            if let AppEvent::DiffProgressSaved { ref result } = event {
                assert!(result.is_err());
                app.workspaces.clear();
                assert!(app.handle_event(event));
                break;
            }
        }
        assert!(!app.diff.progress_save_inflight);
        assert!(app
            .toast
            .as_ref()
            .unwrap()
            .0
            .starts_with("review progress not saved:"));
        std::fs::remove_dir(&path).unwrap();
        app.diff
            .pending_progress
            .push_back((key.clone(), Some("recovered".into())));
        app.schedule_diff_progress_save();
        loop {
            let event = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            if let AppEvent::DiffProgressSaved { ref result } = event {
                assert!(result.is_ok());
                assert!(app.handle_event(event));
                break;
            }
        }
        assert_eq!(
            crate::diff::notes::load_progress(&key.repo_id, &review)
                .unwrap()
                .viewed[0]
                .fingerprint,
            "recovered"
        );
    }

    #[test]
    fn diff_progress_load_does_not_overwrite_toggle_while_loading() {
        let _env = crate::persist::test_env("diff-progress-load-toggle");
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 32, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key.clone(), OpenTarget::Tab);
        let review = crate::diff::notes::review_id(&key);
        app.schedule_diff_notes_load(key.repo_id.clone(), review);
        // Hold the old load result while the user toggles the visible file.
        let loaded = loop {
            let event = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            if let AppEvent::DiffNotesLoaded { .. } = event {
                break event;
            }
        };
        app.toggle_active_diff_viewed();
        while app.diff.progress_save_inflight {
            let event = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            if matches!(event, AppEvent::DiffProgressSaved { .. }) {
                app.handle_event(event);
            }
        }
        app.handle_event(loaded);
        assert!(app.diff.snapshot.as_ref().unwrap().files[0].viewed());
        // The same race must preserve removal, not only newly viewed marks.
        app.schedule_diff_notes_load(key.repo_id.clone(), crate::diff::notes::review_id(&key));
        let loaded = loop {
            let event = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            if matches!(event, AppEvent::DiffNotesLoaded { .. }) {
                break event;
            }
        };
        app.toggle_active_diff_viewed();
        app.handle_event(loaded);
        assert!(!app.diff.snapshot.as_ref().unwrap().files[0].viewed());
        app.finish_session_persistence();
    }

    fn run_git(repo: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("git should run");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn install_snapshot(app: &mut App) -> DiffKey {
        let path = RepoPath::from_path(Path::new("src/lib.rs")).unwrap();
        let key = DiffKey {
            repo_id: "repo".into(),
            worktree_id: "tree".into(),
            layer: DiffLayer::Worktree,
            old_path: Some(path.clone()),
            new_path: Some(path),
        };
        app.diff.snapshot = Some(DiffSnapshot {
            generation: 1,
            fingerprint: "snapshot".into(),
            repo_id: "repo".into(),
            worktree_id: "tree".into(),
            visible_root: app.ws().cwd.clone(),
            repo_root: app.ws().cwd.clone(),
            branch: "main".into(),
            files: vec![DiffFile {
                key: key.clone(),
                status: DiffFileStatus::Modified,
                additions: Some(1),
                deletions: Some(1),
                binary: false,
                unresolved_notes: 0,
                viewed_fingerprint: None,
                fingerprint: "file".into(),
            }],
            omitted_files: 0,
        });
        app.diff.status_root = Some(app.ws().cwd.clone());
        app.diff.rebuild_rows();
        key
    }

    fn add_snapshot_file(app: &mut App, path: &str) -> DiffKey {
        let path = RepoPath::from_path(Path::new(path)).unwrap();
        let snapshot = app.diff.snapshot.as_mut().expect("installed snapshot");
        let key = DiffKey {
            repo_id: snapshot.repo_id.clone(),
            worktree_id: snapshot.worktree_id.clone(),
            layer: DiffLayer::Worktree,
            old_path: Some(path.clone()),
            new_path: Some(path),
        };
        snapshot.files.push(DiffFile {
            key: key.clone(),
            status: DiffFileStatus::Modified,
            additions: Some(1),
            deletions: Some(1),
            binary: false,
            unresolved_notes: 0,
            viewed_fingerprint: None,
            fingerprint: format!("file-{}", snapshot.files.len()),
        });
        app.diff.rebuild_rows();
        key
    }

    fn add_test_workspace(app: &mut App, cwd: PathBuf) -> usize {
        let id = PaneId::alloc();
        app.workspaces.push(crate::app::Workspace {
            id: crate::ids::public_id("workspace"),
            name: cwd
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("workspace")
                .to_string(),
            cwd,
            branch: None,
            git_ahead_behind: None,
            worktree: None,
            tabs: vec![Tab::panes(TileLayout::new(id))],
            active_tab: 0,
            pinned: false,
        });
        app.workspaces.len() - 1
    }

    #[test]
    fn diff_api_status_scan_is_off_loop_and_cached_lists_answer_immediately() {
        let _env = crate::persist::test_env("diff-api-off-loop");
        let repo = PathBuf::from(std::env::var_os("LUVUS_HOME").unwrap()).join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q"]);
        run_git(&repo, &["config", "user.name", "Luvus Test"]);
        run_git(&repo, &["config", "user.email", "luvus@example.invalid"]);
        std::fs::write(repo.join("file.txt"), "base\n").unwrap();
        run_git(&repo, &["add", "file.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "base"]);
        std::fs::write(repo.join("file.txt"), "changed\n").unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        app.workspaces[0].cwd = repo;
        let (reply, response) = std::sync::mpsc::channel();
        let request = crate::ipc::api::ApiRequest {
            id: "first-list".to_string(),
            method: "diff.list".to_string(),
            params: serde_json::json!({}),
            reply,
        };

        assert!(
            app.prepare_diff_api(request).is_none(),
            "first list is parked"
        );
        assert!(app.diff.status_inflight, "the worker scan is in flight");
        assert!(
            response
                .recv_timeout(std::time::Duration::from_millis(10))
                .is_err(),
            "the reply waits for the app loop to apply the worker result"
        );
        assert!(app.dispatch("ping", &serde_json::json!({})).is_ok());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let event = rx
                .recv_timeout(std::time::Duration::from_millis(250))
                .expect("status worker event");
            let completed = matches!(&event, AppEvent::DiffStatus { .. });
            app.handle_event(event);
            if completed {
                break;
            }
        }
        let first: serde_json::Value = serde_json::from_str(
            &response
                .recv_timeout(std::time::Duration::from_secs(1))
                .expect("parked list response"),
        )
        .unwrap();
        assert_eq!(first["result"]["files"][0]["path"], "file.txt");
        assert_eq!(first["result"]["refreshing"], false);

        let (reply, _response) = std::sync::mpsc::channel();
        let cached = crate::ipc::api::ApiRequest {
            id: "cached-list".to_string(),
            method: "diff.list".to_string(),
            params: serde_json::json!({}),
            reply,
        };
        assert!(
            app.prepare_diff_api(cached).is_some(),
            "a matching cached snapshot never waits on Git"
        );
    }

    #[test]
    fn diff_search_consumes_non_search_shortcuts_before_and_after_commit() {
        let _env = crate::persist::test_env("diff-search-input-owner");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 30, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key, OpenTarget::Tab);
        let id = app.layout().focus;
        let tab_count = app.ws().tabs.len();
        let preference = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view.preference,
            _ => panic!("expected DIFF view"),
        };

        assert!(app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)));
        assert!(app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)));
        assert!(matches!(
            app.views.get(&id),
            Some(ViewKind::Diff(view)) if view.search.as_ref().is_some_and(|search| search.query.is_empty())
        ));

        assert!(app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)));
        assert!(app.handle_diff_key(id, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        for shortcut in ['q', 's', 'm', 'a'] {
            assert!(app.handle_diff_key(
                id,
                KeyEvent::new(KeyCode::Char(shortcut), KeyModifiers::NONE)
            ));
        }
        assert_eq!(app.ws().tabs.len(), tab_count, "q must not close DIFF");
        assert!(matches!(
            app.views.get(&id),
            Some(ViewKind::Diff(view)) if view.search.is_some() && view.preference == preference
        ));
    }

    #[test]
    fn opening_diff_from_context_menu_creates_a_native_leaf_without_a_pty() {
        let _env = crate::persist::test_env("diff-native-view");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let key = install_snapshot(&mut app);
        let pane_count = app.panes.len();

        app.open_diff_menu(1, 10, 5);
        assert_eq!(app.diff_menu.as_ref().map(|menu| &menu.key), Some(&key));
        app.diff_menu_action(crate::app::DiffMenuItem::OpenPane);

        assert_eq!(app.panes.len(), pane_count);
        assert!(app
            .views
            .values()
            .any(|view| matches!(view, ViewKind::Diff(diff) if diff.key == key)));
    }

    #[test]
    fn diff_command_mounts_and_focuses_the_shared_dock() {
        let _env = crate::persist::test_env("diff-keyboard-focus");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        assert!(app.move_dock(&DockKind::Files, crate::app::Side::Right));
        app.unmount_dock(&DockKind::Files);
        app.sidebars.right.visible = false;

        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char(' '),
            KeyModifiers::CONTROL,
        )));
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char('i'),
            KeyModifiers::NONE,
        )));

        assert!(app.files_focused);
        assert_eq!(app.files_mode, FilesMode::Diff);
        assert_eq!(
            app.sidebars.side_of(&DockKind::Files),
            Some(crate::app::Side::Right)
        );
        assert!(app.sidebars.right.visible);

        app.workspaces.clear();
        app.run_cmd(crate::app::Cmd::OpenDiff);
        assert!(!app.files_focused, "no workspace is a safe no-op");
    }

    #[test]
    fn diff_list_keyboard_skips_groups_and_controls_its_action_menu() {
        let _env = crate::persist::test_env("diff-list-keyboard");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        install_snapshot(&mut app);
        add_snapshot_file(&mut app, "src/second.rs");
        app.diff.snapshot.as_mut().unwrap().files[1].key.layer = DiffLayer::Staged;
        app.diff.rebuild_rows();
        app.files_mode = FilesMode::Diff;
        app.files_focused = true;
        app.diff.viewport = 3;

        app.handle_diff_list_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        let first = app.diff.cursor;
        assert!(matches!(app.diff.rows[first], DiffListRow::File(_)));
        app.handle_diff_list_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        let second = app.diff.cursor;
        assert!(second > first + 1, "navigation skipped the group heading");
        assert!(matches!(app.diff.rows[second], DiffListRow::File(_)));
        app.handle_diff_list_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        assert_eq!(app.diff.cursor, first);
        app.handle_diff_list_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
        assert_eq!(app.diff.cursor, second);

        app.handle_diff_list_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert_eq!(
            app.diff_menu.as_ref().and_then(|menu| menu.selected),
            Some(0)
        );
        app.handle_diff_menu_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            app.diff_menu.as_ref().and_then(|menu| menu.selected),
            Some(1)
        );
        app.handle_diff_menu_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.diff_menu.is_none());
        assert!(app.files_focused);
    }

    #[test]
    fn diff_list_f_cycle_renders_current_state_even_when_empty_or_querying() {
        let _env = crate::persist::test_env("diff-visible-filter-state");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        install_snapshot(&mut app);
        app.diff.snapshot.as_mut().unwrap().files.clear();
        app.diff.rebuild_rows();
        app.files_mode = FilesMode::Diff;
        app.files_focused = true;
        app.move_dock(&DockKind::Files, crate::app::Side::Right);
        app.sidebars.right.visible = true;
        app.sidebars.right.width = 48;
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let labels = [
            "All",
            "Unviewed",
            "Modified since review",
            "Has notes",
            "All",
        ];
        for (step, expected) in labels.into_iter().enumerate() {
            if step > 0 {
                app.handle_diff_list_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
            }
            for query in 0..4 {
                app.diff.list_search.clear_committed();
                app.diff.list_query.clear_committed();
                if query == 1 || query == 3 {
                    app.diff.list_search.begin();
                    app.diff.list_search.append("missing");
                    app.diff.list_search.commit();
                }
                if query == 2 || query == 3 {
                    app.diff.list_query.begin();
                    app.diff.list_query.append("missing");
                    app.diff.list_query.commit();
                }
                terminal
                    .draw(|frame| crate::ui::render(frame, &mut app))
                    .unwrap();
                let area = app.files_area;
                let status: String = (area.x..area.right())
                    .map(|x| {
                        terminal.backend().buffer()[(x, area.y + crate::ui::DOCK_HEADER_ROWS)]
                            .symbol()
                    })
                    .collect();
                assert!(
                    status.contains(&format!("f: {expected}")),
                    "cycle {step}, query {query}: {status}"
                );
                let header: String = (area.x..area.right())
                    .map(|x| terminal.backend().buffer()[(x, area.y)].symbol())
                    .collect();
                assert!(header.contains("FILES") && header.contains("DIFF"));
                assert!(!header.contains('/') && !header.contains('\\'));
            }
        }
    }

    #[test]
    fn diff_search_cancel_and_query_row_reveal_the_selection() {
        let _env = crate::persist::test_env("diff-search-reveal");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        install_snapshot(&mut app);
        for index in 0..12 {
            add_snapshot_file(&mut app, &format!("src/file-{index:02}.rs"));
        }
        app.files_mode = FilesMode::Diff;
        app.files_focused = true;
        app.diff.viewport = 8;
        app.handle_diff_list_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        app.handle_diff_list_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        app.handle_event(crate::event::AppEvent::Paste("file-11".into()));
        assert!(app.diff.scroll > 0);
        app.handle_diff_list_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.diff.cursor, 1);
        assert!(app.diff.cursor < app.diff.scroll + app.diff.viewport);
        app.diff.viewport = 8;
        app.diff.scroll = 0;
        app.diff.cursor = 7;
        app.diff.scroll_detached = false;
        app.handle_diff_list_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        app.diff.viewport = 7;
        app.diff.ensure_cursor_visible();
        assert!(app.diff.cursor >= app.diff.scroll && app.diff.cursor < app.diff.scroll + 7);
    }

    #[test]
    fn diff_list_enter_opens_the_native_review_and_returns_pane_input() {
        let _env = crate::persist::test_env("diff-list-enter");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.files_mode = FilesMode::Diff;
        app.files_focused = true;

        app.handle_diff_list_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert!(!app.files_focused);
        assert!(app
            .views
            .values()
            .any(|view| matches!(view, ViewKind::Diff(diff) if diff.key == key)));
    }

    #[test]
    fn the_first_file_opens_when_the_list_loads_after_it_was_focused() {
        let _env = crate::persist::test_env("diff-first-enter");
        for keys in [&[KeyCode::Enter][..], &[KeyCode::Char('k'), KeyCode::Enter]] {
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut app = App::new(100, 30, tx).unwrap();
            app.focus_diff_list();
            assert!(app.diff.selected_file().is_none(), "nothing is loaded yet");
            let first = install_snapshot(&mut app);
            add_snapshot_file(&mut app, "src/second.rs");
            for code in keys {
                app.handle_diff_list_key(KeyEvent::new(*code, KeyModifiers::NONE));
            }
            assert!(
                app.views
                    .values()
                    .any(|view| matches!(view, ViewKind::Diff(view) if view.key == first)),
                "{keys:?} must open the first file"
            );
        }
    }

    #[test]
    fn changing_the_diff_filter_moves_to_a_file_it_still_shows() {
        let _env = crate::persist::test_env("diff-filter-selection");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        install_snapshot(&mut app);
        let second = add_snapshot_file(&mut app, "src/second.rs");
        app.focus_diff_list();
        let file = &mut app.diff.snapshot.as_mut().unwrap().files[0];
        file.viewed_fingerprint = Some(file.fingerprint.clone());
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.handle_diff_list_key(key(KeyCode::Char('f')));
        assert_eq!(app.diff.selected_key.as_ref(), Some(&second));
        app.handle_diff_list_key(key(KeyCode::Enter));
        assert!(app
            .views
            .values()
            .any(|view| matches!(view, ViewKind::Diff(view) if view.key == second)));
    }

    #[test]
    fn a_diff_that_fits_does_not_scroll_with_the_wheel() {
        use ratatui::{backend::TestBackend, Terminal};
        let _env = crate::persist::test_env("diff-wheel-short");
        for (preference, lines) in [
            (crate::diff::DiffLayoutPreference::Stack, 5),
            (crate::diff::DiffLayoutPreference::Split, 5),
            (crate::diff::DiffLayoutPreference::Stack, 60),
            (crate::diff::DiffLayoutPreference::Split, 60),
        ] {
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut app = App::new(120, 24, tx).unwrap();
            let key = install_snapshot(&mut app);
            app.open_diff_view(key.clone(), OpenTarget::Pane);
            let id = app.layout().focus;
            let token = match app.views.get_mut(&id) {
                Some(ViewKind::Diff(view)) => {
                    view.preference = preference;
                    view.request_token
                }
                _ => panic!("diff view"),
            };
            let diff = std::sync::Arc::new(FileDiff {
                key,
                additions: 0,
                deletions: 0,
                omitted_lines: 0,
                binary: false,
                status: DiffFileStatus::Modified,
                truncated: false,
                presentation: None,
                hunks: vec![DiffHunk {
                    id: "h".into(),
                    old_start: 1,
                    new_start: 1,
                    header: "@@ -1 +1 @@".into(),
                    lines: (1..=lines)
                        .map(|line| DiffLine {
                            kind: DiffLineKind::Context,
                            old_line: Some(line),
                            new_line: Some(line),
                            text: format!("context {line}").into(),
                        })
                        .collect(),
                }],
            });
            app.apply_diff_loaded(
                id,
                token,
                Ok(crate::diff::LoadedDiff::prepare(diff, Vec::new())),
            );
            let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
            let mut draw = |app: &mut App| {
                terminal
                    .draw(|frame| crate::ui::render(frame, app))
                    .unwrap();
            };
            draw(&mut app);
            let rect = app
                .pane_content_rects
                .iter()
                .find(|(pane, _)| *pane == id)
                .unwrap()
                .1;
            for _ in 0..40 {
                app.handle_event(AppEvent::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: rect.x + 1,
                    row: rect.y + 1,
                    modifiers: KeyModifiers::NONE,
                }));
                draw(&mut app);
            }
            let Some(ViewKind::Diff(view)) = app.views.get(&id) else {
                panic!("diff view");
            };
            let last = view.stack_rows.len() - 1;
            let shown = app
                .diff_source_rects
                .iter()
                .filter(|(pane, ..)| *pane == id)
                .count();
            assert!(
                app.diff_source_rects
                    .iter()
                    .any(|(pane, row, _, _)| *pane == id && *row == last),
                "{preference:?} {lines}: the last row is in view"
            );
            if lines == 5 {
                assert_eq!(view.scroll, 0, "{preference:?}: everything already fits");
            } else {
                assert!(view.scroll > 0);
                assert!(
                    shown + 3 >= usize::from(rect.height),
                    "{preference:?}: the viewport stays full, {shown} rows shown"
                );
            }
        }
    }

    #[test]
    fn diff_list_search_keeps_rows_and_filter_composes_with_state() {
        let _env = crate::persist::test_env("diff-list-search-filter");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        let first = install_snapshot(&mut app);
        let second = add_snapshot_file(&mut app, "src/second.rs");
        app.diff.snapshot.as_mut().unwrap().files[1].key.layer = DiffLayer::Staged;
        app.diff.snapshot.as_mut().unwrap().files[0].viewed_fingerprint = Some(
            app.diff.snapshot.as_ref().unwrap().files[0]
                .fingerprint
                .clone(),
        );
        app.diff.rebuild_rows();
        app.files_mode = FilesMode::Diff;
        app.files_focused = true;
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let all_rows = app.diff.rows.len();
        app.handle_diff_list_key(key(KeyCode::Char('f')));
        assert_eq!(app.diff.filter, crate::diff::model::DiffFilter::Unviewed);
        assert!(app
            .diff
            .rows
            .iter()
            .any(|row| matches!(row, DiffListRow::Group(DiffLayer::Staged))));
        assert!(app.diff.rows.iter().all(|row| match row {
            DiffListRow::File(index) =>
                app.diff.snapshot.as_ref().unwrap().files[*index].key != first,
            DiffListRow::Group(_) => true,
        }));
        app.handle_diff_list_key(key(KeyCode::Char('\\')));
        for ch in ['s', 'e', 'c', 'o', 'n', 'd'] {
            app.handle_diff_list_key(key(KeyCode::Char(ch)));
        }
        app.handle_diff_list_key(key(KeyCode::Char('f')));
        assert_eq!(app.diff.list_query.text(), "secondf");
        app.handle_diff_list_key(key(KeyCode::Backspace));
        app.handle_diff_list_key(key(KeyCode::Enter));
        assert!(app
            .diff
            .rows
            .iter()
            .any(|row| matches!(row, DiffListRow::Group(DiffLayer::Staged))));
        assert!(!app
            .diff
            .rows
            .iter()
            .any(|row| matches!(row, DiffListRow::Group(DiffLayer::Worktree))));
        app.handle_diff_list_key(key(KeyCode::Char('/')));
        app.handle_diff_list_key(key(KeyCode::Char('z')));
        assert!(app.diff.list_search_miss);
        assert_eq!(app.diff.rows.len(), 2, "one heading and one file remain");
        app.handle_diff_list_key(key(KeyCode::Esc));
        app.handle_diff_list_key(key(KeyCode::Esc));
        app.handle_diff_list_key(key(KeyCode::Char('f')));
        app.handle_diff_list_key(key(KeyCode::Char('f')));
        app.handle_diff_list_key(key(KeyCode::Char('f')));
        assert_eq!(app.diff.filter, crate::diff::model::DiffFilter::All);
        app.handle_diff_list_key(key(KeyCode::Char('/')));
        for ch in ['l', 'i', 'b'] {
            app.handle_diff_list_key(key(KeyCode::Char(ch)));
        }
        app.handle_diff_list_key(key(KeyCode::Enter));
        assert_eq!(
            app.diff.rows.len(),
            all_rows,
            "search does not hide DIFF rows"
        );
        assert_eq!(app.diff.selected_key.as_ref(), Some(&first));
        app.handle_diff_list_key(key(KeyCode::Char('n')));
        assert_eq!(
            app.diff.selected_key.as_ref(),
            Some(&first),
            "only one path matches"
        );
        app.diff.snapshot.as_mut().unwrap().files.swap(0, 1);
        app.diff.rebuild_rows();
        assert_eq!(
            app.diff.selected_file().map(|file| &file.key),
            Some(&first),
            "refresh reorder retains layer/path identity"
        );
        let removed = app
            .diff
            .snapshot
            .as_ref()
            .unwrap()
            .files
            .iter()
            .position(|file| file.key == first)
            .unwrap();
        app.diff.snapshot.as_mut().unwrap().files.remove(removed);
        app.diff.rebuild_rows();
        app.diff.rebuild_rows(); // a second refresh must not adopt the replacement
        app.handle_diff_list_key(key(KeyCode::Enter));
        assert!(
            !app.views
                .values()
                .any(|view| matches!(view, ViewKind::Diff(_))),
            "Enter must not open the file that replaced the deleted row"
        );
        app.handle_diff_list_key(key(KeyCode::Char('a')));
        assert!(app.diff_menu.is_none());
        let surviving = app.diff.snapshot.as_ref().unwrap().files[0].key.clone();
        assert_eq!(surviving.display_path(), second.display_path());
        app.open_diff_view(surviving, OpenTarget::Tab);
        let id = app.layout().focus;
        assert!(app.handle_diff_key(id, key(KeyCode::Char('/'))));
        assert!(matches!(
            app.views.get(&id),
            Some(ViewKind::Diff(view)) if view.search.is_some()
        ));
        assert!(
            !app.diff.list_search.editing(),
            "content / is not the list search"
        );
    }

    #[test]
    fn diff_list_navigation_updates_selection_after_opening_a_file() {
        let _env = crate::persist::test_env("diff-list-selection-after-open");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        let first_key = install_snapshot(&mut app);
        let second_key = add_snapshot_file(&mut app, "src/second.rs");
        app.files_mode = FilesMode::Diff;
        app.files_focused = true;

        app.handle_diff_list_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(
            app.diff.selected_file().map(|file| &file.key),
            Some(&first_key)
        );
        app.handle_diff_list_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.diff.selected_key.as_ref(), Some(&first_key));

        // Returning to the list and preselecting another file must supersede
        // the key remembered when the first file was opened. A later status or
        // note refresh rebuilds rows asynchronously, which is where the stale
        // key used to move the highlight back to the first file.
        app.files_focused = true;
        app.handle_diff_list_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(
            app.diff.selected_file().map(|file| &file.key),
            Some(&second_key)
        );

        app.diff.rebuild_rows();
        assert_eq!(
            app.diff.selected_file().map(|file| &file.key),
            Some(&second_key)
        );
    }

    #[test]
    fn diff_list_highlight_follows_open_view_after_leaving_keyboard_selection() {
        let _env = crate::persist::test_env("diff-list-open-view-highlight");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        let first_key = install_snapshot(&mut app);
        add_snapshot_file(&mut app, "src/second.rs");
        app.move_dock(&DockKind::Files, crate::app::Side::Right);
        app.sidebars.right.visible = true;
        app.files_mode = FilesMode::Diff;
        app.open_diff_view(first_key, OpenTarget::Preview);
        app.files_focused = true;
        app.handle_diff_list_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        let preselected = app.diff.cursor;
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let assert_highlight = |app: &mut App, terminal: &mut Terminal<TestBackend>, selected| {
            terminal
                .draw(|frame| crate::ui::render(frame, app))
                .unwrap();
            for (index, rect) in &app.diff_row_rects {
                assert_eq!(
                    terminal.backend().buffer()[(rect.x, rect.y)].bg,
                    if selected == Some(*index) {
                        app.theme.surface1
                    } else if *index == 1 {
                        app.theme.sel_bg
                    } else {
                        app.theme.base
                    },
                    "highlight for row {index}"
                );
                assert_eq!(
                    terminal.backend().buffer()[(rect.x + 6, rect.y)].fg,
                    if selected == Some(*index) || *index == 1 {
                        app.theme.accent
                    } else {
                        app.theme.subtext0
                    },
                    "path color for row {index}"
                );
            }
        };
        assert_highlight(&mut app, &mut terminal, Some(preselected));
        let (_, active_rect) = app
            .diff_row_rects
            .iter()
            .find(|(row, _)| *row == 1)
            .unwrap();
        assert_eq!(
            terminal.backend().buffer()[(active_rect.x + 4, active_rect.y)].fg,
            app.theme.amber,
            "active status badge retains its Git color"
        );
        let hovered_rect = app
            .diff_row_rects
            .iter()
            .find(|(row, _)| *row == preselected)
            .unwrap()
            .1;
        app.handle_diff_list_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.hover = Some((hovered_rect.x, hovered_rect.y));
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        assert_eq!(
            terminal.backend().buffer()[(hovered_rect.x, hovered_rect.y)].bg,
            app.theme.surface1
        );
        app.hover = None;
        assert_highlight(&mut app, &mut terminal, None);

        app.handle_diff_list_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_highlight(&mut app, &mut terminal, None);
        assert_eq!(
            app.diff.cursor, preselected,
            "rendering preserves preselection"
        );
        app.diff.rebuild_rows();
        assert_highlight(&mut app, &mut terminal, None);

        app.git_status_inflight = true;
        app.focus_diff_list();
        assert_eq!(
            app.diff.cursor, 1,
            "focus starts at the currently open diff"
        );
        assert_highlight(&mut app, &mut terminal, Some(1));
        app.handle_diff_list_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert_highlight(&mut app, &mut terminal, None);

        let terminal_pane = app
            .layout()
            .leaves()
            .into_iter()
            .find(|id| app.panes.contains_key(id))
            .unwrap();
        app.layout_mut().focus = terminal_pane;
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        for (_, rect) in &app.diff_row_rects {
            assert_eq!(
                terminal.backend().buffer()[(rect.x, rect.y)].bg,
                app.theme.base
            );
        }
    }

    #[test]
    fn matching_diff_views_are_reused_only_inside_the_active_workspace() {
        let _env = crate::persist::test_env("diff-view-workspace-scope");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key.clone(), OpenTarget::Tab);
        let first_view = app.diff_view_showing(&key).expect("workspace A view");
        let workspace_b = add_test_workspace(&mut app, PathBuf::from("/workspace-b"));

        app.active_ws = workspace_b;
        assert_eq!(
            app.diff_view_showing(&key),
            None,
            "workspace A's view must not steal focus from workspace B"
        );

        app.open_diff_view(key.clone(), OpenTarget::Tab);
        let second_view = app.diff_view_showing(&key).expect("workspace B view");
        assert_ne!(second_view, first_view);
        assert_eq!(app.active_ws, workspace_b);
    }

    #[test]
    fn diff_preview_is_reused_only_inside_its_workspace() {
        let _env = crate::persist::test_env("diff-preview-workspace-scope");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();

        let key = install_snapshot(&mut app);
        app.open_diff_view(key.clone(), OpenTarget::Preview);
        let preview_a = app.active_preview_view().expect("workspace A preview");

        let workspace_b = add_test_workspace(&mut app, PathBuf::from("/workspace-b"));
        app.active_ws = workspace_b;
        install_snapshot(&mut app);
        app.open_diff_view(key, OpenTarget::Preview);
        let preview_b = app.active_preview_view().expect("workspace B preview");

        assert_eq!(app.active_ws, workspace_b, "opening B must not focus A");
        assert_ne!(preview_b, preview_a, "each workspace owns its preview");
        assert_eq!(app.preview_views.len(), 2);
        assert!(app.workspaces[0]
            .tabs
            .iter()
            .any(|tab| tab.layout.contains(preview_a)));
        assert!(app.workspaces[workspace_b]
            .tabs
            .iter()
            .any(|tab| tab.layout.contains(preview_b)));

        app.active_ws = 0;
        assert_eq!(app.active_preview_view(), Some(preview_a));
    }

    /// `preview_views` is shared between DIFF and FILES, and a plain FILES
    /// click now previews. Browsing a diff and then clicking a file must
    /// repoint that one preview at the file: matching only `ViewKind::File`
    /// when swapping content left the diff on screen and the click looked dead.
    #[test]
    fn a_file_preview_takes_over_the_diff_preview_pane() {
        let _env = crate::persist::test_env("preview-diff-then-file");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key, OpenTarget::Preview);
        let preview = app.active_preview_view().expect("a diff preview is open");

        let dir = std::env::temp_dir().join(format!("luvus-pvswap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, b"body\n").unwrap();

        app.open_file_view(file.clone(), OpenTarget::Preview);

        assert_eq!(app.layout().focus, preview, "the same preview leaf");
        assert_eq!(app.preview_views.len(), 1, "still one preview");
        assert!(
            matches!(app.views.get(&preview), Some(ViewKind::File(view)) if view.path == file),
            "the file replaced the diff instead of being swallowed"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_click_replaces_the_focused_diff_tab_in_place() {
        let _env = crate::persist::test_env("diff-focused-tab-preview");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let preview_key = install_snapshot(&mut app);
        let tab_key = add_snapshot_file(&mut app, "src/tab.rs");
        let next_key = add_snapshot_file(&mut app, "src/next.rs");

        app.open_diff_view(preview_key, OpenTarget::Preview);
        let old_preview = app.active_preview_view().expect("initial preview");
        app.open_diff_view(tab_key, OpenTarget::Tab);
        let tab_index = app.workspaces[app.active_ws].active_tab;
        let tab_view = app.layout().focus;
        assert_ne!(tab_view, old_preview);

        app.open_diff_view(next_key.clone(), OpenTarget::Preview);

        assert_eq!(app.workspaces[app.active_ws].active_tab, tab_index);
        assert_eq!(app.layout().focus, tab_view);
        assert_eq!(app.active_preview_view(), Some(tab_view));
        assert!(!app.preview_views.contains(&old_preview));
        assert!(matches!(
            app.views.get(&tab_view),
            Some(ViewKind::Diff(view)) if view.key == next_key
        ));
    }

    #[test]
    fn dashboard_diff_click_opens_a_tab_then_reuses_it() {
        let _env = crate::persist::test_env("diff-dashboard-tab");

        for dashboard in ["git", "orch", "mission"] {
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut app = App::new(120, 40, tx).unwrap();
            let pane_key = install_snapshot(&mut app);
            let first_key = add_snapshot_file(&mut app, "src/dedicated.rs");
            let next_key = add_snapshot_file(&mut app, &format!("src/{dashboard}.rs"));

            app.open_diff_view(pane_key, OpenTarget::Preview);
            let normal_tab = app.ws().active_tab;
            let pane_diff = app.layout().focus;
            assert!(app.layout().len() > 1, "normal tab contains a DIFF pane");

            match dashboard {
                "git" => app.open_git_tab(app.active_ws),
                "orch" => app.open_orch_board(),
                "mission" => app.open_mission_control(app.active_ws),
                _ => unreachable!(),
            }
            assert!(
                app.active_is_git() || app.active_is_orch() || app.active_is_mission(),
                "{dashboard} dashboard opened"
            );
            let dashboard_tab = app.ws().active_tab;
            let before = app.ws().tabs.len();

            app.open_diff_view(first_key, OpenTarget::Preview);

            assert_eq!(app.ws().tabs.len(), before + 1, "{dashboard}: new tab");
            assert_ne!(app.ws().active_tab, dashboard_tab);
            assert_ne!(app.ws().active_tab, normal_tab);
            let diff_tab = app.ws().active_tab;
            let diff_id = app.layout().focus;
            assert_ne!(diff_id, pane_diff, "do not reuse the normal-tab pane");
            assert!(matches!(app.views.get(&diff_id), Some(ViewKind::Diff(_))));

            app.workspaces[app.active_ws].active_tab = dashboard_tab;
            app.open_diff_view(next_key.clone(), OpenTarget::Preview);

            assert_eq!(
                app.ws().tabs.len(),
                before + 1,
                "{dashboard}: reuse the existing DIFF tab"
            );
            assert_eq!(app.ws().active_tab, diff_tab);
            assert_eq!(app.layout().focus, diff_id);
            assert!(matches!(
                app.views.get(&diff_id),
                Some(ViewKind::Diff(view)) if view.key == next_key
            ));
        }
    }

    #[test]
    fn normal_tab_diff_click_opens_a_pane_in_the_current_tab() {
        let _env = crate::persist::test_env("diff-normal-tab-pane");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let key = install_snapshot(&mut app);
        let tab = app.ws().active_tab;
        let tabs_before = app.ws().tabs.len();
        let leaves_before = app.layout().len();

        app.open_diff_view(key.clone(), OpenTarget::Preview);

        assert_eq!(app.ws().active_tab, tab);
        assert_eq!(app.ws().tabs.len(), tabs_before);
        assert_eq!(app.layout().len(), leaves_before + 1);
        assert!(matches!(
            app.views.get(&app.layout().focus),
            Some(ViewKind::Diff(view)) if view.key == key
        ));
    }

    #[test]
    fn changing_workspace_replaces_an_inflight_status_scan_and_clears_stale_rows() {
        let _env = crate::persist::test_env("diff-workspace-refresh");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        install_snapshot(&mut app);
        let old_root = PathBuf::from("/workspace-a");
        app.workspaces[0].cwd = old_root.clone();
        if let Some(snapshot) = app.diff.snapshot.as_mut() {
            snapshot.visible_root = old_root.clone();
        }
        app.diff.status_root = Some(old_root);
        app.diff.status_generation = 41;
        app.diff.status_inflight = true;
        app.git_status_inflight = true;

        let current_root = std::env::current_dir().unwrap();
        let workspace_b = add_test_workspace(&mut app, current_root.clone());
        app.active_ws = workspace_b;
        app.refresh_diff_status(false);

        assert_eq!(app.diff.status_generation, 42);
        assert!(app.diff.status_inflight);
        assert!(app.git_status_inflight);
        assert_eq!(
            app.diff.status_root.as_deref(),
            Some(current_root.as_path())
        );
        assert!(app.diff.snapshot.is_none());
        assert!(app.diff.rows.is_empty());
        assert!(app.diff.selected_key.is_none());
    }

    #[test]
    fn activating_a_stale_diff_row_refreshes_without_leaving_the_workspace() {
        let _env = crate::persist::test_env("diff-stale-row-activation");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        install_snapshot(&mut app);
        let old_root = PathBuf::from("/workspace-a");
        app.workspaces[0].cwd = old_root.clone();
        if let Some(snapshot) = app.diff.snapshot.as_mut() {
            snapshot.visible_root = old_root.clone();
        }
        app.diff.status_root = Some(old_root);
        let stale_row = app
            .diff
            .rows
            .iter()
            .position(|row| matches!(row, DiffListRow::File(_)))
            .expect("stale file row");
        let view_count = app.views.len();

        let workspace_b = add_test_workspace(&mut app, std::env::current_dir().unwrap());
        app.active_ws = workspace_b;
        app.diff_row_activate(stale_row, OpenTarget::Preview);

        assert_eq!(app.active_ws, workspace_b);
        assert_eq!(app.views.len(), view_count);
        assert!(app.diff.snapshot.is_none());
        assert!(app.diff.rows.is_empty());
        assert!(app.diff.status_inflight);
    }

    #[test]
    fn note_mode_supports_single_line_click_and_multi_line_drag() {
        let _env = crate::persist::test_env("diff-source-click");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(180, 40, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key.clone(), OpenTarget::Tab);
        let id = app.layout().focus;
        let old = DiffLine {
            kind: DiffLineKind::Deletion,
            old_line: Some(7),
            new_line: None,
            text: "old".into(),
        };
        let new = DiffLine {
            kind: DiffLineKind::Addition,
            old_line: None,
            new_line: Some(8),
            text: "new".into(),
        };
        let new_second = DiffLine {
            kind: DiffLineKind::Addition,
            old_line: None,
            new_line: Some(9),
            text: "new second".into(),
        };
        let file_diff = FileDiff {
            presentation: None,
            key,
            status: DiffFileStatus::Modified,
            additions: 2,
            deletions: 1,
            binary: false,
            truncated: false,
            omitted_lines: 0,
            hunks: vec![DiffHunk {
                id: "hunk".into(),
                old_start: 7,
                new_start: 8,
                header: "@@ -7 +8 @@".into(),
                lines: vec![old, new, new_second],
            }],
        };
        let stack_rows = crate::diff::rows::stack_rows(&file_diff);
        let split_rows = crate::diff::rows::split_rows(&file_diff);
        let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) else {
            panic!("native DIFF view");
        };
        view.preference = crate::diff::DiffLayoutPreference::Split;
        view.stack_rows = stack_rows;
        view.split_rows = split_rows;
        view.rebuild_row_indices();
        view.horizontal = usize::MAX;
        view.load = DiffLoad::Ready(Arc::new(file_diff));

        let mut terminal = Terminal::new(TestBackend::new(180, 40)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let mut new_hits: Vec<_> = app
            .diff_source_rects
            .iter()
            .filter(|(pane, _, side, rect)| {
                *pane == id && *side == crate::diff::DiffSide::New && rect.width > 0
            })
            .copied()
            .collect();
        new_hits.sort_by_key(|(_, row, _, _)| *row);
        let (_, first_row, _, first_rect) = new_hits[0];
        let (_, last_row, _, last_rect) = *new_hits.last().expect("second new-side source hit");
        assert!(app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)));
        assert!(matches!(
            app.views.get(&id),
            Some(ViewKind::Diff(view)) if view.note_selecting && view.note_draft.is_none()
        ));
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: first_rect.x + 1,
            row: first_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(
            app.views.get(&id),
            Some(ViewKind::Diff(view))
                if view.selected == first_row
                    && view.note_selecting
                    && view.note_draft.is_none()
                    && view.range_anchor == Some((crate::diff::DiffSide::New, 8))
        ));
        assert_eq!(app.diff_note_drag, Some(id));

        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: last_rect.x + 1,
            row: last_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(
            app.views.get(&id),
            Some(ViewKind::Diff(view))
                if view.selected == last_row
                    && view.note_selecting
                    && view.note_draft.is_none()
                    && view.range_anchor == Some((crate::diff::DiffSide::New, 8))
        ));

        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: last_rect.x + 1,
            row: last_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.diff_note_drag, None);
        assert!(matches!(
            app.views.get(&id),
            Some(ViewKind::Diff(view))
                if view.selected == last_row
                    && view.note_draft.as_deref() == Some("")
                    && view.horizontal < view.stack_rows[last_row].text.chars().count()
        ));

        // A press and release on the same row is the one-line form of the same
        // gesture and opens the editor without inventing a range.
        assert!(app.handle_diff_key(id, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)));
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            app.handle_event(AppEvent::Mouse(MouseEvent {
                kind,
                column: last_rect.x + 1,
                row: last_rect.y,
                modifiers: KeyModifiers::NONE,
            }));
        }
        assert!(matches!(
            app.views.get(&id),
            Some(ViewKind::Diff(view))
                if view.note_draft.as_deref() == Some("")
                    && view.range_anchor == Some((crate::diff::DiffSide::New, 9))
        ));
    }

    #[test]
    fn repeated_horizontal_navigation_stays_inside_the_selected_line() {
        let _env = crate::persist::test_env("diff-horizontal-keys");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(40, 20, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key, OpenTarget::Tab);
        let id = app.layout().focus;
        app.pane_content_rects = vec![(id, Rect::new(0, 0, 20, 12))];
        let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) else {
            panic!("native DIFF view");
        };
        view.preference = crate::diff::DiffLayoutPreference::Stack;
        view.stack_rows = vec![DiffLine {
            kind: DiffLineKind::Context,
            old_line: Some(1),
            new_line: Some(1),
            text: "abcdefghijklmnopqrstuvwxyz".into(),
        }];

        for _ in 0..20 {
            assert!(app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE)));
        }
        let max = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view.horizontal,
            _ => unreachable!(),
        };
        assert!(max < 26, "selected line retains visible text");

        for _ in 0..20 {
            assert!(app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE)));
        }
        assert!(matches!(
            app.views.get(&id),
            Some(ViewKind::Diff(view)) if view.horizontal == 0
        ));
    }

    #[test]
    fn long_git_diff_keeps_keyboard_selection_visible_after_wheel_scroll() {
        let _env = crate::persist::test_env("diff-long-follow");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(160, 24, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key.clone(), OpenTarget::Tab);
        let id = app.layout().focus;
        let hunks = (0..30)
            .map(|i| DiffHunk {
                id: format!("h{i}"),
                old_start: i + 1,
                new_start: i + 1,
                header: format!("@@ -{} +{} @@", i + 1, i + 1),
                lines: vec![
                    DiffLine {
                        kind: DiffLineKind::Deletion,
                        old_line: Some(i + 1),
                        new_line: None,
                        text: format!("old {i} {}", "wide content ".repeat(12)).into(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Addition,
                        old_line: None,
                        new_line: Some(i + 1),
                        text: format!("new {i} {}", "wide content ".repeat(12)).into(),
                    },
                ],
            })
            .collect();
        let diff = Arc::new(FileDiff {
            key,
            status: DiffFileStatus::Modified,
            additions: 30,
            deletions: 30,
            binary: false,
            truncated: false,
            omitted_lines: 0,
            hunks,
            presentation: None,
        });
        let loaded = crate::diff::LoadedDiff::prepare(diff, Vec::new());
        let token = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view.request_token,
            _ => unreachable!(),
        };
        app.apply_diff_loaded(id, token, Ok(loaded));
        for (preference, width) in [
            (crate::diff::DiffLayoutPreference::Split, 160),
            (crate::diff::DiffLayoutPreference::Stack, 160),
            (crate::diff::DiffLayoutPreference::Auto, 80),
        ] {
            if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
                view.preference = preference;
                view.wrap = true;
                view.scroll = 0;
                view.selected = 0;
            }
            let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
            terminal
                .draw(|frame| crate::ui::render(frame, &mut app))
                .unwrap();
            // A source-less hunk header must still resolve to its split row,
            // rather than making the renderer restart from the first hunk.
            if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
                view.scroll = 60;
                view.selected = 61;
            }
            terminal
                .draw(|frame| crate::ui::render(frame, &mut app))
                .unwrap();
            assert!(
                app.diff_source_rects
                    .iter()
                    .any(|(pane, row, _, _)| *pane == id && *row == 61),
                "scrolling to a later hunk header must not jump to the beginning"
            );
            if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
                view.scroll = 0;
                view.selected = 0;
            }
            terminal
                .draw(|frame| crate::ui::render(frame, &mut app))
                .unwrap();
            let rect = app
                .pane_content_rects
                .iter()
                .find(|(pane, _)| *pane == id)
                .unwrap()
                .1;
            app.handle_event(AppEvent::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: rect.x + 1,
                row: rect.y + 1,
                modifiers: KeyModifiers::NONE,
            }));
            for _ in 0..90 {
                app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
                terminal
                    .draw(|frame| crate::ui::render(frame, &mut app))
                    .unwrap();
                let view = match app.views.get(&id) {
                    Some(ViewKind::Diff(view)) => view,
                    _ => unreachable!(),
                };
                if view.stack_rows[view.selected].kind == DiffLineKind::Header {
                    continue;
                }
                assert!(
                    app.diff_source_rects
                        .iter()
                        .any(|(pane, row, _, _)| *pane == id && *row == view.selected),
                    "selected row {} is off screen (scroll={})",
                    view.selected,
                    view.scroll
                );
            }
            for _ in 0..60 {
                app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
                terminal
                    .draw(|frame| crate::ui::render(frame, &mut app))
                    .unwrap();
                let view = match app.views.get(&id) {
                    Some(ViewKind::Diff(view)) => view,
                    _ => unreachable!(),
                };
                if view.stack_rows[view.selected].kind != DiffLineKind::Header {
                    assert!(
                        app.diff_source_rects
                            .iter()
                            .any(|(pane, row, _, _)| *pane == id && *row == view.selected),
                        "upward navigation must keep source visible"
                    );
                }
            }
            for _ in 0..100 {
                app.handle_event(AppEvent::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: rect.x + 1,
                    row: rect.y + 1,
                    modifiers: KeyModifiers::NONE,
                }));
                terminal
                    .draw(|frame| crate::ui::render(frame, &mut app))
                    .unwrap();
            }
            let view = match app.views.get(&id) {
                Some(ViewKind::Diff(view)) => view,
                _ => unreachable!(),
            };
            assert!(
                app.diff_source_rects
                    .iter()
                    .any(|(pane, row, _, _)| *pane == id && *row == view.stack_rows.len() - 1),
                "wheel must reach final wrapped row"
            );
        }
    }

    #[test]
    fn end_jump_keeps_the_viewport_scroll_position() {
        let _env = crate::persist::test_env("diff-end-jump");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(160, 24, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key.clone(), OpenTarget::Tab);
        let id = app.layout().focus;
        let diff = Arc::new(FileDiff {
            key,
            status: DiffFileStatus::Modified,
            additions: 0,
            deletions: 0,
            binary: false,
            truncated: false,
            omitted_lines: 0,
            presentation: None,
            hunks: vec![DiffHunk {
                id: "h".into(),
                old_start: 1,
                new_start: 1,
                header: "@@ -1,80 +1,80 @@".into(),
                lines: (1..=80)
                    .map(|line| DiffLine {
                        kind: DiffLineKind::Context,
                        old_line: Some(line),
                        new_line: Some(line),
                        text: format!("context {line}").into(),
                    })
                    .collect(),
            }],
        });
        let loaded = crate::diff::LoadedDiff::prepare(diff, Vec::new());
        let token = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view.request_token,
            _ => unreachable!(),
        };
        app.apply_diff_loaded(id, token, Ok(loaded));
        if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
            view.preference = crate::diff::DiffLayoutPreference::Stack;
            view.wrap = false;
        }
        let mut terminal = Terminal::new(TestBackend::new(160, 24)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
        let view = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view,
            _ => unreachable!(),
        };
        let last = view.stack_rows.len() - 1;
        let viewport = app
            .pane_content_rects
            .iter()
            .find(|(pane, _)| *pane == id)
            .map(|(_, rect)| rect.height.saturating_sub(2) as usize)
            .unwrap();
        let expected = last.saturating_sub(viewport.saturating_sub(1));
        assert_eq!(view.selected, last);
        assert_ne!(expected, last);
        assert_eq!(
            view.scroll, expected,
            "G must not pin the final row to the top"
        );
    }

    #[test]
    fn wrapped_stack_end_jump_shows_the_selected_row() {
        let _env = crate::persist::test_env("diff-wrapped-end-jump");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(160, 24, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key.clone(), OpenTarget::Tab);
        let id = app.layout().focus;
        let wide = format!("wide {}", "content ".repeat(80));
        let diff = Arc::new(FileDiff {
            key,
            status: DiffFileStatus::Modified,
            additions: 4,
            deletions: 0,
            binary: false,
            truncated: false,
            omitted_lines: 0,
            presentation: None,
            hunks: vec![DiffHunk {
                id: "h".into(),
                old_start: 1,
                new_start: 1,
                header: "@@ -1,4 +1,4 @@".into(),
                lines: (1..=4)
                    .map(|line| DiffLine {
                        kind: DiffLineKind::Addition,
                        old_line: None,
                        new_line: Some(line),
                        text: format!("{wide} {line}").into(),
                    })
                    .collect(),
            }],
        });
        let loaded = crate::diff::LoadedDiff::prepare(diff, Vec::new());
        let token = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view.request_token,
            _ => unreachable!(),
        };
        app.apply_diff_loaded(id, token, Ok(loaded));
        if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
            view.preference = crate::diff::DiffLayoutPreference::Stack;
            view.wrap = true;
        }
        let mut terminal = Terminal::new(TestBackend::new(160, 24)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let view = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view,
            _ => unreachable!(),
        };
        assert_eq!(view.selected, view.stack_rows.len() - 1);
        assert!(
            app.diff_source_rects
                .iter()
                .any(|(pane, row, _, _)| *pane == id && *row == view.selected),
            "wrapped G left selected row {} off screen (scroll={})",
            view.selected,
            view.scroll
        );
    }

    #[test]
    fn wrapped_stack_end_jump_keeps_the_selected_note_in_view() {
        let _env = crate::persist::test_env("diff-wrapped-note-tail");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(160, 24, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key.clone(), OpenTarget::Tab);
        let id = app.layout().focus;
        let mut lines: Vec<_> = (1..40)
            .map(|line| DiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(line),
                new_line: Some(line),
                text: format!("context {line}").into(),
            })
            .collect();
        lines.push(DiffLine {
            kind: DiffLineKind::Addition,
            old_line: None,
            new_line: Some(40),
            text: format!("tail {}", "wide ".repeat(70)).into(),
        });
        let diff = Arc::new(FileDiff {
            key: key.clone(),
            status: DiffFileStatus::Modified,
            additions: 1,
            deletions: 0,
            binary: false,
            truncated: false,
            omitted_lines: 0,
            presentation: None,
            hunks: vec![DiffHunk {
                id: "h".into(),
                old_start: 1,
                new_start: 1,
                header: "@@ -1,40 +1,40 @@".into(),
                lines,
            }],
        });
        let loaded = crate::diff::LoadedDiff::prepare(diff, Vec::new());
        let token = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view.request_token,
            _ => unreachable!(),
        };
        app.apply_diff_loaded(id, token, Ok(loaded));
        app.diff.notes.push(crate::diff::ReviewNote {
            id: "tail-note".into(),
            review_id: "review".into(),
            author: "user".into(),
            kind: crate::diff::NoteKind::Issue,
            body: "keep the tail\nand this card".into(),
            anchor: crate::diff::notes::NoteAnchor {
                diff_key: key,
                side: crate::diff::DiffSide::New,
                start_line: 40,
                end_line: 40,
                context: "tail".into(),
                context_sha256: "hash".into(),
            },
            state: crate::diff::NoteState::Open,
            deliveries: Vec::new(),
            revision: 1,
            created_at_ms: 1,
            updated_at_ms: 1,
        });
        if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
            view.preference = crate::diff::DiffLayoutPreference::Stack;
            view.wrap = true;
        }
        let mut terminal = Terminal::new(TestBackend::new(160, 24)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let selected = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view.selected,
            _ => unreachable!(),
        };
        let source_hits = app
            .diff_source_rects
            .iter()
            .filter(|(pane, row, _, _)| *pane == id && *row == selected)
            .count();
        assert!(
            source_hits > 1,
            "wrapped tail was clipped ({source_hits} fragments visible)"
        );
        let content = app
            .pane_content_rects
            .iter()
            .find(|(pane, _)| *pane == id)
            .unwrap()
            .1;
        let note = app
            .diff_note_rects
            .iter()
            .find(|(pane, note_id, _)| *pane == id && note_id == "tail-note")
            .map(|(_, _, rect)| *rect)
            .expect("selected note card");
        assert!(
            note.height >= 4 && note.bottom() <= content.bottom().saturating_sub(1),
            "note card {note:?} is clipped by the viewport bottom {}",
            content.bottom().saturating_sub(1)
        );
    }

    #[test]
    fn wrapped_stack_end_jump_reaches_six_digit_line_numbers() {
        let _env = crate::persist::test_env("diff-wide-line-numbers");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(160, 24, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key.clone(), OpenTarget::Tab);
        let id = app.layout().focus;
        let diff = Arc::new(FileDiff {
            key,
            status: DiffFileStatus::Modified,
            additions: 0,
            deletions: 0,
            binary: false,
            truncated: false,
            omitted_lines: 0,
            presentation: None,
            hunks: vec![DiffHunk {
                id: "h".into(),
                old_start: 100_000,
                new_start: 100_000,
                header: "@@ -100000,16 +100000,16 @@".into(),
                lines: (100_000..100_016)
                    .map(|line| DiffLine {
                        kind: DiffLineKind::Context,
                        old_line: Some(line),
                        new_line: Some(line),
                        text: "n".repeat(117).into(),
                    })
                    .collect(),
            }],
        });
        let loaded = crate::diff::LoadedDiff::prepare(diff, Vec::new());
        let token = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view.request_token,
            _ => unreachable!(),
        };
        app.apply_diff_loaded(id, token, Ok(loaded));
        if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
            view.preference = crate::diff::DiffLayoutPreference::Stack;
            view.wrap = true;
            view.show_line_numbers = true;
        }
        let mut terminal = Terminal::new(TestBackend::new(160, 24)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let selected = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view.selected,
            _ => unreachable!(),
        };
        assert!(
            app.diff_source_rects
                .iter()
                .any(|(pane, row, _, _)| *pane == id && *row == selected),
            "six-digit line numbers left selected row {selected} off screen"
        );
    }

    #[test]
    fn switching_wide_split_to_stack_keeps_the_selected_row_visible() {
        let _env = crate::persist::test_env("diff-split-to-stack-notes");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(160, 24, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key.clone(), OpenTarget::Tab);
        let id = app.layout().focus;
        let diff = Arc::new(FileDiff {
            key: key.clone(),
            status: DiffFileStatus::Modified,
            additions: 0,
            deletions: 0,
            binary: false,
            truncated: false,
            omitted_lines: 0,
            presentation: None,
            hunks: vec![DiffHunk {
                id: "h".into(),
                old_start: 1,
                new_start: 1,
                header: "@@ -1,8 +1,8 @@".into(),
                lines: (1..=8)
                    .map(|line| DiffLine {
                        kind: DiffLineKind::Context,
                        old_line: Some(line),
                        new_line: Some(line),
                        text: format!("context {line}").into(),
                    })
                    .collect(),
            }],
        });
        let loaded = crate::diff::LoadedDiff::prepare(diff, Vec::new());
        let token = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view.request_token,
            _ => unreachable!(),
        };
        app.apply_diff_loaded(id, token, Ok(loaded));
        let body = "note line\n".repeat(6);
        for index in 0..3 {
            app.diff.notes.push(crate::diff::ReviewNote {
                id: format!("early-note-{index}"),
                review_id: "review".into(),
                author: "user".into(),
                kind: crate::diff::NoteKind::Issue,
                body: body.clone(),
                anchor: crate::diff::notes::NoteAnchor {
                    diff_key: key.clone(),
                    side: crate::diff::DiffSide::New,
                    start_line: 1,
                    end_line: 1,
                    context: "context 1".into(),
                    context_sha256: "hash".into(),
                },
                state: crate::diff::NoteState::Open,
                deliveries: Vec::new(),
                revision: 1,
                created_at_ms: 1,
                updated_at_ms: 1,
            });
        }
        if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
            view.preference = crate::diff::DiffLayoutPreference::Split;
            view.wrap = false;
            view.scroll = 0;
            view.selected = view.stack_rows.len() - 1;
        }
        let mut terminal = Terminal::new(TestBackend::new(160, 24)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let (selected, split) = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => {
                let width = app
                    .pane_content_rects
                    .iter()
                    .find(|(pane, _)| *pane == id)
                    .map(|(_, rect)| rect.width)
                    .unwrap_or(160);
                (view.selected, view.effective_split(width))
            }
            _ => unreachable!(),
        };
        assert!(!split, "s from wide Split must land on Stack");
        assert!(
            app.diff_source_rects
                .iter()
                .any(|(pane, row, _, _)| *pane == id && *row == selected),
            "switching to Stack hid selected row {selected}"
        );
    }

    #[test]
    fn marker_and_header_selection_stays_visible_without_blank_overscroll() {
        let _env = crate::persist::test_env("diff-marker-follow");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(160, 24, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key.clone(), OpenTarget::Tab);
        let id = app.layout().focus;
        let marker = |text: &str| DiffLine {
            kind: DiffLineKind::NoNewline,
            old_line: None,
            new_line: None,
            text: text.into(),
        };
        let diff = Arc::new(FileDiff {
            key,
            status: DiffFileStatus::Modified,
            additions: 2,
            deletions: 1,
            binary: false,
            truncated: false,
            omitted_lines: 0,
            presentation: None,
            hunks: vec![
                DiffHunk {
                    id: "h1".into(),
                    old_start: 1,
                    new_start: 1,
                    header: "@@ -1 +1 @@".into(),
                    lines: vec![
                        DiffLine {
                            kind: DiffLineKind::Deletion,
                            old_line: Some(1),
                            new_line: None,
                            text: format!("old {}", "wide content ".repeat(24)).into(),
                        },
                        marker("\\ No newline at end of file"),
                    ],
                },
                DiffHunk {
                    id: "pad".into(),
                    old_start: 2,
                    new_start: 2,
                    header: "@@ -2,20 +2,20 @@".into(),
                    lines: (2..22)
                        .map(|line| DiffLine {
                            kind: DiffLineKind::Context,
                            old_line: Some(line),
                            new_line: Some(line),
                            text: format!("context {line}").into(),
                        })
                        .collect(),
                },
                DiffHunk {
                    id: "h2".into(),
                    old_start: 8,
                    new_start: 8,
                    header: "@@ -8 +8 @@".into(),
                    lines: vec![
                        DiffLine {
                            kind: DiffLineKind::Addition,
                            old_line: None,
                            new_line: Some(8),
                            text: "short addition".into(),
                        },
                        marker("\\ No newline at end of file"),
                    ],
                },
            ],
        });
        let loaded = crate::diff::LoadedDiff::prepare(diff, Vec::new());
        let token = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view.request_token,
            _ => unreachable!(),
        };
        app.apply_diff_loaded(id, token, Ok(loaded));
        if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
            view.preference = crate::diff::DiffLayoutPreference::Split;
            view.wrap = true;
        }
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let header = app
            .diff_source_rects
            .iter()
            .find(|(pane, row, _, _)| *pane == id && *row == 0)
            .map(|(_, _, _, rect)| *rect)
            .expect("rendered hunk header");
        assert_eq!(header.width, 0, "structural rows must not accept clicks");
        let selected_before = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view.selected,
            _ => unreachable!(),
        };
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: header.x.saturating_add(1),
            row: header.y,
            modifiers: KeyModifiers::NONE,
        }));
        let selected_after = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view.selected,
            _ => unreachable!(),
        };
        assert_eq!(
            selected_after, selected_before,
            "clicking a structural row must not move selection"
        );
        app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let view = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view,
            _ => unreachable!(),
        };
        assert_eq!(view.stack_rows[view.selected].kind, DiffLineKind::NoNewline);
        assert!(
            app.diff_source_rects
                .iter()
                .any(|(pane, row, _, _)| *pane == id && *row == view.selected),
            "selected no-newline marker is off screen (scroll={})",
            view.scroll
        );
        assert!(
            app.diff_source_rects
                .iter()
                .any(|(pane, row, _, _)| *pane == id && *row == view.selected),
            "selected no-newline marker is off screen (scroll={})",
            view.scroll
        );

        // A wrapped row can consume the remaining body before the next header.
        if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
            view.scroll = 0;
            view.selected = 2;
        }
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let view = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view,
            _ => unreachable!(),
        };
        assert_eq!(view.stack_rows[view.selected].kind, DiffLineKind::Header);
        assert!(
            app.diff_source_rects
                .iter()
                .any(|(pane, row, _, _)| *pane == id && *row == view.selected),
            "selected hunk header is off screen (scroll={})",
            view.scroll
        );

        // The widened wheel bound must stop on the final marker instead of
        // leaving an all-blank viewport once no further row exists.
        let rect = app
            .pane_content_rects
            .iter()
            .find(|(pane, _)| *pane == id)
            .unwrap()
            .1;
        for _ in 0..20 {
            app.handle_event(AppEvent::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: rect.x + 1,
                row: rect.y + 1,
                modifiers: KeyModifiers::NONE,
            }));
        }
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let view = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view,
            _ => unreachable!(),
        };
        let last = view.stack_rows.len() - 1;
        assert!(
            view.scroll > 0 && view.scroll < last,
            "scrolling stops with a full viewport, not with one row left: {}",
            view.scroll
        );
        assert_eq!(view.stack_rows[last].kind, DiffLineKind::NoNewline);
        let before = view.scroll;
        for _ in 0..3 {
            app.handle_event(AppEvent::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: rect.x + 1,
                row: rect.y + 1,
                modifiers: KeyModifiers::NONE,
            }));
        }
        let view = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view,
            _ => unreachable!(),
        };
        assert_eq!(
            view.scroll, before,
            "wheel must not advance past the final row"
        );
        assert!(
            app.diff_source_rects
                .iter()
                .any(|(pane, row, _, _)| *pane == id && *row == last),
            "final no-newline marker is not rendered"
        );

        // Several keys before one draw use only the last geometry. A tall
        // wrapped source row must not hide the marker reached after it.
        if let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) {
            view.scroll = 0;
            view.selected = 0;
        }
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        for _ in 0..2 {
            app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        }
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let view = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view,
            _ => unreachable!(),
        };
        assert_eq!(view.selected, 2);
        assert!(
            app.diff_source_rects
                .iter()
                .any(|(pane, row, _, _)| *pane == id && *row == 2),
            "batched navigation must still reveal the selected marker"
        );

        // A passive projection must not replace the interactive geometry used
        // by the next key. Render it at a size that hides the active selection.
        let active_rects = app.diff_source_rects.clone();
        let mut passive = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 40, 8));
        let passive_area = passive.area;
        crate::ui::render_projection(
            &mut crate::ui::RenderTarget::new(&mut passive, passive_area),
            &mut app,
        );
        assert_eq!(app.diff_source_rects, active_rects);
        app.handle_diff_key(id, KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let view = match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view,
            _ => unreachable!(),
        };
        assert_eq!(view.selected, 1);
        assert!(
            app.diff_source_rects
                .iter()
                .any(|(pane, row, _, _)| *pane == id && *row == 1),
            "passive geometry must not move the active selection off screen"
        );
    }

    #[test]
    fn split_wheel_scroll_maps_visible_rows_back_to_stack_selection() {
        let _env = crate::persist::test_env("diff-split-wheel");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 20, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key.clone(), OpenTarget::Tab);
        let id = app.layout().focus;
        let file_diff = FileDiff {
            presentation: None,
            key,
            status: DiffFileStatus::Modified,
            additions: 1,
            deletions: 2,
            binary: false,
            truncated: false,
            omitted_lines: 0,
            hunks: vec![DiffHunk {
                id: "hunk".into(),
                old_start: 1,
                new_start: 1,
                header: "@@ -1,2 +1 @@".into(),
                lines: vec![
                    DiffLine {
                        kind: DiffLineKind::Deletion,
                        old_line: Some(1),
                        new_line: None,
                        text: "old one".into(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Deletion,
                        old_line: Some(2),
                        new_line: None,
                        text: "old two".into(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Addition,
                        old_line: None,
                        new_line: Some(1),
                        text: "new".into(),
                    },
                ],
            }],
        };
        let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) else {
            panic!("native DIFF view");
        };
        view.preference = crate::diff::DiffLayoutPreference::Split;
        view.stack_rows = crate::diff::rows::stack_rows(&file_diff);
        view.split_rows = crate::diff::rows::split_rows(&file_diff);
        view.selected_side = crate::diff::DiffSide::New;
        view.rebuild_row_indices();
        view.load = DiffLoad::Ready(Arc::new(file_diff));
        app.pane_content_rects = vec![(id, Rect::new(0, 0, 120, 4))];

        assert!(app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 1,
            row: 1,
            modifiers: KeyModifiers::NONE,
        })));
        assert!(matches!(
            app.views.get(&id),
            Some(ViewKind::Diff(view)) if view.selected == 3 && view.scroll == 3
        ));
    }

    fn seed_saved_note(app: &mut App) -> (PaneId, usize) {
        let key = install_snapshot(app);
        app.open_diff_view(key.clone(), OpenTarget::Tab);
        let id = app.layout().focus;
        let changed = DiffLine {
            kind: DiffLineKind::Addition,
            old_line: None,
            new_line: Some(8),
            text: "let corrected = true;".into(),
        };
        let file_diff = FileDiff {
            presentation: None,
            key: key.clone(),
            status: DiffFileStatus::Modified,
            additions: 1,
            deletions: 0,
            binary: false,
            truncated: false,
            omitted_lines: 0,
            hunks: vec![DiffHunk {
                id: "hunk".into(),
                old_start: 7,
                new_start: 8,
                header: "@@ -7,0 +8 @@".into(),
                lines: vec![changed],
            }],
        };
        let stack_rows = crate::diff::rows::stack_rows(&file_diff);
        let split_rows = crate::diff::rows::split_rows(&file_diff);
        let selected = stack_rows
            .iter()
            .position(|line| line.new_line == Some(8))
            .expect("new source row");
        let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) else {
            panic!("native DIFF view");
        };
        view.preference = crate::diff::DiffLayoutPreference::Stack;
        view.stack_rows = stack_rows;
        view.split_rows = split_rows;
        view.selected = selected;
        view.load = DiffLoad::Ready(Arc::new(file_diff));
        app.diff.notes.push(crate::diff::ReviewNote {
            id: "clicked-note".into(),
            review_id: "review".into(),
            author: "user".into(),
            kind: crate::diff::NoteKind::Issue,
            body: "Please keep this behavior".into(),
            anchor: crate::diff::notes::NoteAnchor {
                diff_key: key,
                side: crate::diff::DiffSide::New,
                start_line: 8,
                end_line: 8,
                context: "let corrected = true;".into(),
                context_sha256: "hash".into(),
            },
            state: crate::diff::NoteState::Open,
            deliveries: Vec::new(),
            revision: 1,
            created_at_ms: 1,
            updated_at_ms: 1,
        });
        (id, selected)
    }

    #[test]
    fn diff_view_left_and_right_repeat_source_side_selection() {
        use ratatui::crossterm::event::KeyEventKind;

        let _env = crate::persist::test_env("diff-side-navigation");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 32, tx).unwrap();
        let (id, _) = seed_saved_note(&mut app);
        let side = |app: &App| match app.views.get(&id) {
            Some(ViewKind::Diff(view)) => view.selected_side,
            _ => panic!("native DIFF view"),
        };
        let event =
            |code, kind| AppEvent::Key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind));

        app.handle_event(event(KeyCode::Left, KeyEventKind::Press));
        assert_eq!(side(&app), crate::diff::DiffSide::Old);
        app.handle_event(event(KeyCode::Left, KeyEventKind::Release));
        app.handle_event(event(KeyCode::Right, KeyEventKind::Press));
        assert_eq!(side(&app), crate::diff::DiffSide::New);
        app.handle_event(event(KeyCode::Right, KeyEventKind::Release));

        // Held navigation is continuous: the Repeat reaches the same view.
        app.handle_event(event(KeyCode::Left, KeyEventKind::Press));
        app.handle_event(event(KeyCode::Right, KeyEventKind::Press));
        app.handle_event(event(KeyCode::Left, KeyEventKind::Repeat));
        assert_eq!(side(&app), crate::diff::DiffSide::Old);
    }

    #[test]
    fn diff_view_space_repeat_does_not_toggle_note_selection() {
        use ratatui::crossterm::event::KeyEventKind;

        let _env = crate::persist::test_env("diff-note-space-repeat");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 32, tx).unwrap();
        let _ = seed_saved_note(&mut app);
        let event = |kind| {
            AppEvent::Key(KeyEvent::new_with_kind(
                KeyCode::Char(' '),
                KeyModifiers::NONE,
                kind,
            ))
        };

        app.handle_event(event(KeyEventKind::Press));
        assert!(app.diff.selected_notes.contains("clicked-note"));
        app.handle_event(event(KeyEventKind::Repeat));
        assert!(
            app.diff.selected_notes.contains("clicked-note"),
            "held Space cannot toggle review-note send selection"
        );
    }

    #[test]
    fn clicking_saved_note_card_opens_that_note_in_the_inline_editor() {
        let _env = crate::persist::test_env("diff-note-card-click");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 32, tx).unwrap();
        let key = install_snapshot(&mut app);
        app.open_diff_view(key.clone(), OpenTarget::Tab);
        let id = app.layout().focus;
        let changed = DiffLine {
            kind: DiffLineKind::Addition,
            old_line: None,
            new_line: Some(8),
            text: "let corrected = true;".into(),
        };
        let file_diff = FileDiff {
            presentation: None,
            key: key.clone(),
            status: DiffFileStatus::Modified,
            additions: 1,
            deletions: 0,
            binary: false,
            truncated: false,
            omitted_lines: 0,
            hunks: vec![DiffHunk {
                id: "hunk".into(),
                old_start: 7,
                new_start: 8,
                header: "@@ -7,0 +8 @@".into(),
                lines: vec![changed],
            }],
        };
        let stack_rows = crate::diff::rows::stack_rows(&file_diff);
        let split_rows = crate::diff::rows::split_rows(&file_diff);
        let selected = stack_rows
            .iter()
            .position(|line| line.new_line == Some(8))
            .expect("new source row");
        let Some(ViewKind::Diff(view)) = app.views.get_mut(&id) else {
            panic!("native DIFF view");
        };
        view.preference = crate::diff::DiffLayoutPreference::Stack;
        view.stack_rows = stack_rows;
        view.split_rows = split_rows;
        view.load = DiffLoad::Ready(Arc::new(file_diff));
        app.diff.notes.push(crate::diff::ReviewNote {
            id: "clicked-note".into(),
            review_id: "review".into(),
            author: "user".into(),
            kind: crate::diff::NoteKind::Issue,
            body: "Please keep this behavior".into(),
            anchor: crate::diff::notes::NoteAnchor {
                diff_key: key,
                side: crate::diff::DiffSide::New,
                start_line: 8,
                end_line: 8,
                context: "let corrected = true;".into(),
                context_sha256: "hash".into(),
            },
            state: crate::diff::NoteState::Open,
            deliveries: Vec::new(),
            revision: 1,
            created_at_ms: 1,
            updated_at_ms: 1,
        });

        let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let (_, note_id, rect) = app
            .diff_note_rects
            .iter()
            .find(|(pane, note_id, _)| *pane == id && note_id == "clicked-note")
            .cloned()
            .expect("visible note card hit target");

        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 1,
            row: rect.y + 1,
            modifiers: KeyModifiers::NONE,
        }));

        assert_eq!(note_id, "clicked-note");
        assert!(matches!(
            app.views.get(&id),
            Some(ViewKind::Diff(view))
                if view.selected == selected
                    && view.selected_side == crate::diff::DiffSide::New
                    && view.note_edit_id.as_deref() == Some("clicked-note")
                    && view.note_draft.as_deref() == Some("Please keep this behavior")
                    && view.range_anchor == Some((crate::diff::DiffSide::New, 8))
        ));
    }
}
