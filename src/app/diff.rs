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
            // A change can land while Git runs. Scan once more when due.
            self.git_status_pending = true;
            return;
        }
        if !force && !root_changed && !self.git_status_due(&visible_root) {
            return;
        }
        self.git_status_pending = false;
        if root_changed {
            self.git_status_interval = GIT_STATUS_MIN_INTERVAL;
            self.git_status_not_repo = false;
            self.repo_watch = None;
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

    /// Whether a background refresh of the active workspace should scan now.
    /// Scans run every two seconds while the user types or an agent works in
    /// the workspace. Otherwise each unchanged result doubles the wait, up to
    /// `GIT_STATUS_MAX_INTERVAL`. A folder that is not a Git repository is not
    /// scanned again until a `.git` entry appears in it or above it.
    ///
    /// A request that arrives early is kept, and the runtime loop starts it
    /// when it is due, so a change followed by silence is still shown.
    fn git_status_due(&mut self, root: &Path) -> bool {
        let now = std::time::Instant::now();
        if now < self.git_status_due_at() {
            self.git_status_pending = true;
            return false;
        }
        if self.git_status_not_repo && !git_marker_exists(root) {
            // Checking for `.git` costs a few metadata reads, unlike starting
            // Git. Restart the timer so the check also keeps this cadence.
            // Nothing is left to retry until new activity asks again.
            self.last_git_status_at = now;
            self.git_status_pending = false;
            return false;
        }
        true
    }

    /// When the next background scan may start.
    fn git_status_due_at(&self) -> std::time::Instant {
        let wait = if self.git_status_interval <= GIT_STATUS_MIN_INTERVAL
            || self.active_workspace_has_working_agent()
        {
            GIT_STATUS_MIN_INTERVAL
        } else {
            self.git_status_interval
        };
        self.last_git_status_at + wait
    }

    /// When the runtime loop must wake to start a held-back background scan.
    /// `None` while nothing waits, a scan runs, or FILES and DIFF are hidden.
    pub(crate) fn git_status_retry_at(&self) -> Option<std::time::Instant> {
        let has_active_workspace = self
            .workspaces
            .get(self.active_ws)
            .is_some_and(|workspace| !workspace.tabs.is_empty());
        (self.git_status_pending
            && !self.git_status_inflight
            && has_active_workspace
            && self.files_or_diff_visible())
        .then(|| self.git_status_due_at())
    }

    /// Start a held-back background scan once it is due.
    pub(crate) fn retry_pending_git_status(&mut self, now: std::time::Instant) {
        if self.git_status_retry_at().is_some_and(|due| due <= now) {
            self.refresh_diff_status(false);
        }
    }

    fn active_workspace_has_working_agent(&self) -> bool {
        self.ws().tabs.iter().any(|tab| {
            tab.layout.leaves().into_iter().any(|id| {
                self.status
                    .get(&id)
                    .is_some_and(|status| status.state == crate::ui::theme::State::Working)
            })
        })
    }

    /// Typing in a pane can change files, so the next background scan
    /// returns to the shortest interval.
    pub(super) fn note_git_status_activity(&mut self) {
        self.git_status_interval = GIT_STATUS_MIN_INTERVAL;
    }

    /// Input sent to a pane through the API counts as typing once it lands,
    /// but only for a pane in the active workspace: input to a background
    /// workspace never speeds up the foreground scans.
    pub(super) fn note_pane_input<T, E>(&mut self, result: &Result<T, E>, target: Option<PaneId>) {
        let in_active_workspace = target.is_some_and(|id| {
            self.ws()
                .tabs
                .iter()
                .any(|tab| tab.layout.leaves().contains(&id))
        });
        if result.is_ok() && in_active_workspace {
            self.note_git_status_activity();
        }
    }

    /// Whether a working native watch covers the active workspace's
    /// repository. Then only reported changes start background scans.
    pub(super) fn repo_watch_covers_active_root(&self) -> bool {
        let Some(watch) = self.repo_watch.as_ref() else {
            return false;
        };
        watch.status() == crate::diff::watch::WatchStatus::Active
            && !self.git_status_not_repo
            && self
                .diff
                .status_root
                .as_deref()
                .is_some_and(|root| crate::platform::same_path(root, &self.ws().cwd))
            && self.diff.snapshot.as_ref().is_some_and(|snapshot| {
                crate::platform::same_path(&snapshot.repo_root, watch.root())
            })
    }

    /// Keep one native watch on the repository FILES or DIFF shows. A watch
    /// on another repository, one whose ignore rules changed, or one that
    /// skips the folder of a changed file is replaced.
    pub(super) fn sync_repo_watch(&mut self) {
        let wanted = self
            .diff
            .snapshot
            .as_ref()
            .filter(|_| self.files_or_diff_visible())
            .map(|snapshot| snapshot.repo_root.clone());
        let keep = match (self.repo_watch.as_ref(), wanted.as_ref()) {
            (Some(watch), Some(root)) => {
                crate::platform::same_path(watch.root(), root)
                    && watch.status() != crate::diff::watch::WatchStatus::Stale
                    && !self.repo_watch_skips_a_changed_file(watch)
            }
            _ => false,
        };
        if keep {
            return;
        }
        if let Some(old) = self.repo_watch.take() {
            if old.status() != crate::diff::watch::WatchStatus::Stale
                && self.repo_watch_skips_a_changed_file(&old)
            {
                self.repo_watch_skip_restart_at = Some(std::time::Instant::now());
            }
        }
        if let Some(root) = wanted {
            let tx = self.app_tx.clone();
            self.repo_watch = crate::diff::watch::RepoWatch::start(root, move || {
                let _ = tx.send(AppEvent::RepoChanged);
            });
        }
    }

    /// Whether the watch skips the folder of a file the last scan reported
    /// changed, as after `git add -f` inside an ignored folder. Later edits
    /// there would go unseen, so the watch must start again with Git's
    /// current list. At most once a minute, so it can never loop.
    fn repo_watch_skips_a_changed_file(&self, watch: &crate::diff::watch::RepoWatch) -> bool {
        let recently = self
            .repo_watch_skip_restart_at
            .is_some_and(|at| at.elapsed() < REPO_WATCH_SKIP_RESTART_INTERVAL);
        !recently
            && self.diff.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot
                    .files
                    .iter()
                    .filter_map(|file| file.key.new_path.as_ref())
                    .any(|path| watch.skips(&path.display))
            })
    }

    /// The watch saw a relevant change: refresh within the usual limits.
    pub(crate) fn on_repo_changed(&mut self) -> bool {
        if !self
            .repo_watch
            .as_ref()
            .is_some_and(|watch| watch.take_change())
        {
            return false;
        }
        if !self.files_or_diff_visible() {
            // Nothing shows the Git status any more, so stop watching.
            self.repo_watch = None;
            return false;
        }
        self.refresh_diff_status(false);
        false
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
                self.git_status_not_repo = false;
                // Each file's fingerprint includes its size and modification
                // time, so it also catches an edit that keeps the line counts.
                let files_changed = snapshot.files.len() != old_fingerprints.len()
                    || snapshot
                        .files
                        .iter()
                        .any(|file| old_fingerprints.get(&file.key) != Some(&file.fingerprint));
                self.git_status_interval =
                    next_git_status_interval(self.git_status_interval, changed || files_changed);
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
                self.sync_repo_watch();
                changed
            }
            Err(error) => {
                self.git_status_not_repo = crate::diff::git::is_not_a_repository(&error);
                let error = if error.trim().is_empty() {
                    "not a Git repository".to_string()
                } else {
                    error
                };
                let new_error = self.diff.error.as_deref() != Some(error.as_str());
                // A folder outside Git is a normal state, and an error that
                // repeats was already logged when it first appeared.
                if new_error && !self.git_status_not_repo {
                    super::input::log_worker_failed(crate::logging::Worker::Diff, "scan");
                }
                let changed =
                    new_error || self.diff.snapshot.is_some() || !self.file_git_status.is_empty();
                self.git_status_interval =
                    next_git_status_interval(self.git_status_interval, changed);
                self.diff.error = Some(error);
                self.diff.snapshot = None;
                self.diff.rows.clear();
                self.file_git_status.clear();
                self.repo_watch = None;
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

/// Shortest wait between background FILES/DIFF status scans.
pub(super) const GIT_STATUS_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
/// Longest wait between background scans while nothing changes.
pub(super) const GIT_STATUS_MAX_INTERVAL: std::time::Duration = std::time::Duration::from_secs(16);
/// The least time between watch restarts caused by a changed file inside a
/// folder the watch skips.
const REPO_WATCH_SKIP_RESTART_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// A changed result returns to the shortest wait. An unchanged one doubles it,
/// up to the longest.
fn next_git_status_interval(current: std::time::Duration, changed: bool) -> std::time::Duration {
    if changed {
        GIT_STATUS_MIN_INTERVAL
    } else {
        current
            .saturating_mul(2)
            .clamp(GIT_STATUS_MIN_INTERVAL, GIT_STATUS_MAX_INTERVAL)
    }
}

/// Whether `root` or a folder above it has a `.git` entry. Git looks for the
/// same entry, a folder or a worktree's file, when it finds a repository. Git
/// walks up from the real folder, so a linked root is resolved first.
fn git_marker_exists(root: &Path) -> bool {
    let real = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    real.ancestors()
        .any(|dir| std::fs::symlink_metadata(dir.join(".git")).is_ok())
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
mod tests;
