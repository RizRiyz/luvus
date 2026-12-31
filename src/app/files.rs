//! App-layer file-tree actions (docs/38 FILE-1): keeping the tree pointed at the
//! active node, scheduling directory reads off the loop, and opening a file.

use crate::files::view_text_w;
use std::path::{Path, PathBuf};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::app::{
    App, DockKind, FileMenu, FileMenuItem, FilePrompt, FilePromptKind, Mode, Tab, ViewKind,
    FILE_NAME_MAX,
};
use crate::event::AppEvent;
use crate::files::FileView;
use crate::ids::PaneId;
use crate::layout::TileLayout;

const RECENT_FILE_CAP: usize = 12;

/// Existing native views of one file in the active workspace, split by whether
/// a later click can recycle them. Both can be set at once: opening a tab for a
/// file the preview is showing deliberately leaves the preview alone.
#[derive(Default)]
struct OpenViews {
    /// A view no click will recycle: a tab, or a split promoted out of the
    /// preview.
    permanent: Option<PaneId>,
    /// The workspace's reusable preview, when it happens to show the file.
    preview: Option<PaneId>,
}

/// Where a file opens.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OpenTarget {
    /// A reused single-click preview pane (replaced as you click around).
    Preview,
    /// A new, permanent pane split beside the focus.
    Pane,
    /// A whole new tab.
    Tab,
}

/// What an `Insert Path` did.
///
/// The outcome is returned rather than only toasted so a caller — and the tests
/// for it — can see the exact text that reached the pane and which pane took
/// it, without reaching into the PTY.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InsertPath {
    /// The path was handed to `target`'s paste path, as exactly this text.
    Inserted { target: PaneId, text: String },
    /// Nothing to insert into: the focused leaf is a native view, or the tab
    /// has no pane at all.
    NoPane,
    /// The path holds a terminal control character and cannot be pasted safely.
    ControlCharacter,
    /// The path is not valid UTF-8, so the text that would reach the pane is not
    /// the path that was clicked.
    NotUtf8,
}

impl App {
    /// Keep the FILES dock honest, off the render path. Called from `detect_tick`:
    /// re-roots the tree to the active node, then schedules a worker read for any
    /// directory that should be on screen but has not been read yet. Cheap when
    /// there is nothing to do (a few `HashSet` checks), and a no-op when the dock
    /// isn't mounted.
    pub fn ensure_file_tree(&mut self) {
        let dock_visible = self.files_dock_visible();
        if !dock_visible && !self.diff_view_visible() {
            // Nothing shows the Git status, so stop watching for it.
            self.repo_watch = None;
            return;
        }
        let cwd = self.ws().cwd.clone();
        let root_changed = self.file_tree.root() != cwd.as_path();
        self.file_tree.set_root(cwd);
        if root_changed {
            self.file_located = None;
            self.file_search_origin = None;
        }
        let dirty_views: Vec<_> = self
            .layout()
            .leaves()
            .into_iter()
            .filter(|id| matches!(self.views.get(id), Some(ViewKind::Diff(view)) if view.dirty))
            .collect();
        for id in dirty_views {
            self.schedule_diff_read(id);
        }
        if dock_visible {
            self.load_pending_dirs();
            self.rescan_file_tree();
        }
        self.refresh_git_status();
    }

    /// Re-root FILES as soon as the active workspace changes. The periodic
    /// [`ensure_file_tree`](Self::ensure_file_tree) rides the PTY-driven CWD
    /// scan, which never runs while every pane is quiet, so a workspace switch
    /// could leave the dock showing the previous folder for an unbounded time.
    /// This costs two cheap checks per loop turn; the reads and the git status
    /// scan it schedules stay on worker threads. Returns whether it re-rooted,
    /// so the caller repaints the dock's loading state right away.
    pub(crate) fn follow_active_file_root(&mut self) -> bool {
        let shown = self.git_status_on_screen();
        if shown != self.git_status_shown {
            self.git_status_shown = shown;
            if !shown {
                // Nothing shows the Git status, or no client is attached:
                // stop watching for it.
                self.repo_watch = None;
                return false;
            }
            // Shown again, or a client attached, after a stretch with no
            // checks: read now.
            self.ensure_file_tree();
            return true;
        }
        if !self.files_dock_visible() || self.file_tree.root() == self.ws().cwd.as_path() {
            return false;
        }
        self.ensure_file_tree();
        true
    }

    /// Park a first `files.tree` call until its root listing has returned from
    /// the filesystem worker. Cached trees answer inline; no directory I/O is
    /// ever moved onto the app loop just to make the CLI deterministic.
    pub(crate) fn prepare_files_api(
        &mut self,
        req: crate::ipc::api::ApiRequest,
    ) -> Option<crate::ipc::api::ApiRequest> {
        if req.method != "files.tree" {
            return Some(req);
        }
        self.prepare_file_tree_api(false);
        if self.file_tree.root_loaded() {
            return Some(req);
        }
        self.pending_file_tree_api
            .push((self.ws().cwd.clone(), req));
        None
    }

    pub(crate) fn finish_pending_files_api(&mut self, completed: &Path) {
        let active_root = self.ws().cwd.clone();
        let root_loaded = self.file_tree.root_loaded();
        let mut pending = std::mem::take(&mut self.pending_file_tree_api);
        for (root, req) in pending.drain(..) {
            if !crate::platform::same_path(&root, &active_root) {
                let _ = req.reply.send(
                    serde_json::json!({"id":req.id,"error":{
                        "code":"files_error",
                        "message":"active workspace changed while FILES was loading"
                    }})
                    .to_string(),
                );
            } else if root_loaded && crate::platform::same_path(completed, &root) {
                let response = self.handle_api(&req);
                let _ = req.reply.send(response);
            } else {
                self.pending_file_tree_api.push((root, req));
            }
        }
    }

    /// Fail parked FILES requests for one workspace while preserving requests
    /// whose directory workers still belong to another open workspace.
    pub(crate) fn fail_pending_files_api_for_root(&mut self, closed_root: &Path, message: &str) {
        let mut pending = std::mem::take(&mut self.pending_file_tree_api);
        for (root, req) in pending.drain(..) {
            if crate::platform::same_path(&root, closed_root) {
                let _ = req.reply.send(
                    serde_json::json!({"id":req.id,"error":{
                        "code":"files_error",
                        "message":message
                    }})
                    .to_string(),
                );
            } else {
                self.pending_file_tree_api.push((root, req));
            }
        }
    }

    /// Fail every parked FILES request when no workspace remains.
    pub(crate) fn fail_pending_files_api(&mut self, message: &str) {
        for (_, req) in self.pending_file_tree_api.drain(..) {
            let _ = req.reply.send(
                serde_json::json!({"id":req.id,"error":{
                    "code":"files_error",
                    "message":message
                }})
                .to_string(),
            );
        }
    }

    /// Root and schedule the FILES tree for an explicit API request even when
    /// the dock is hidden. Periodic upkeep deliberately sleeps while no FILES or
    /// DIFF surface is visible, but `files.tree` and `files.refresh` must not
    /// depend on a client attaching after server restore.
    pub(crate) fn prepare_file_tree_api(&mut self, invalidate: bool) {
        let root = self.ws().cwd.clone();
        self.file_tree.set_root(root);
        if invalidate {
            self.file_tree.invalidate();
        }
        self.load_pending_dirs();
    }

    /// Re-read the directories currently on screen so files created or removed
    /// outside luvus (by an agent, a terminal command, another process) appear.
    /// Gated to ~1.5s and never descends into collapsed folders, so it stays
    /// cheap even on a big repo; `apply_dir` drops an unchanged listing, so a
    /// quiet tree costs one `read_dir` per open folder and no re-render.
    fn rescan_file_tree(&mut self) {
        if std::time::Instant::now().duration_since(self.last_file_scan_at)
            < std::time::Duration::from_millis(1500)
        {
            return;
        }
        self.last_file_scan_at = std::time::Instant::now();
        let dirs = self.file_tree.loaded_visible_dirs();
        if dirs.is_empty() {
            return;
        }
        let tx = self.app_tx.clone();
        std::thread::spawn(move || {
            for path in dirs {
                let entries = crate::files::try_read_dir_entries(&path).ok();
                let _ = tx.send(AppEvent::DirRead { path, entries });
            }
        });
    }

    /// Refresh the shared FILES tint and DIFF index off the loop (docs/88).
    /// Pane activity asks for this. A working native watch replaces it, so
    /// then only real changes in the repository start a scan.
    fn refresh_git_status(&mut self) {
        if self.repo_watch_covers_active_root() {
            // A few file reads notice what the watch cannot see: an edit to
            // the global ignore or config files, or a checkout moved away
            // and replaced at the same path.
            let out_of_date = self
                .repo_watch
                .as_ref()
                .is_some_and(|watch| watch.out_of_date());
            if !out_of_date {
                return;
            }
        }
        self.refresh_diff_status(false);
    }

    /// Resolve a possibly-relative path (from the API/CLI) against the active
    /// node's folder.
    pub fn resolve_file_path(&self, raw: &str) -> PathBuf {
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            p
        } else {
            self.ws().cwd.join(p)
        }
    }

    /// Live refresh uses one bounded metadata job, never filesystem calls on
    /// the app loop. Results are fenced by path and read token.
    pub fn ensure_file_views(&mut self) {
        self.schedule_file_metadata();
    }

    /// Give normal-mode keyboard input to the FILES tree. The dock is mounted
    /// on its remembered side and that side is revealed when needed, but this
    /// command does not hide any sidebar. `Ctrl+Space b` remains the visibility
    /// control; Esc/q return input to the unchanged terminal-pane focus.
    pub fn focus_files_tree(&mut self) {
        self.sidebar_focus = None;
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
        self.files_mode = crate::diff::FilesMode::Files;
        self.files_focused = true;
        if !self.workspaces.is_empty() {
            self.ensure_file_tree();
            let len = self.file_tree.visible_rows().len();
            self.file_tree.cursor = self.file_tree.cursor.min(len.saturating_sub(1));
            // Focusing the dock is an explicit choice of the highlighted row,
            // unless a search or filter still owns the selection.
            if !self.follow_located_file()
                && self.file_tree.filter.is_none()
                && !self.file_search.active()
            {
                self.note_file_search_move();
            }
        }
    }

    /// Move the cursor to the row of the selected path after rows changed
    /// around it. Returns whether that path is still listed.
    pub(super) fn follow_located_file(&mut self) -> bool {
        if self.file_tree.filter.is_some() {
            return false;
        }
        let Some(path) = self.file_located.clone() else {
            return false;
        };
        let Some(index) = self
            .file_tree
            .visible_rows()
            .iter()
            .position(|row| row.path == path)
        else {
            return false;
        };
        self.file_tree.cursor = index;
        true
    }

    /// The row Enter and the action menu act on, for the highlight. A selected
    /// file that disappeared leaves no highlighted replacement.
    pub(crate) fn selected_file_row_for(
        &self,
        rows: &[crate::files::VisibleRow],
        cursor: usize,
    ) -> Option<usize> {
        if !self.files_focused {
            return None;
        }
        let selected = match &self.file_tree.filter {
            Some(filter) if filter.activation_blocked => return None,
            Some(filter) => filter.selected_path.as_deref(),
            None => self.file_located.as_deref(),
        };
        let Some(selected) = selected else {
            return Some(cursor);
        };
        rows.get(cursor)
            .is_some_and(|row| row.path == selected)
            .then_some(cursor)
    }

    #[cfg(test)]
    pub(crate) fn selected_file_row(&mut self) -> Option<usize> {
        let cursor = self.file_tree.cursor;
        let _ = self.file_tree.visible_rows();
        let rows = self.file_tree.visible_rows_ro();
        self.selected_file_row_for(&rows, cursor)
    }

    /// Keep the selection on a file the user renamed or deleted here. A file
    /// that vanished for any other reason stays selected, so its replacement
    /// row is not acted on by accident.
    pub(super) fn follow_file_mutation(
        &mut self,
        source: &std::path::Path,
        destination: Option<&std::path::Path>,
    ) {
        for selected in [&mut self.file_located, &mut self.file_search_origin] {
            let Some(rest) = selected
                .as_deref()
                .and_then(|path| path.strip_prefix(source).ok())
            else {
                continue;
            };
            *selected = destination.map(|destination| {
                if rest.as_os_str().is_empty() {
                    destination.to_path_buf()
                } else {
                    destination.join(rest)
                }
            });
        }
    }

    /// Toggle whether dotfiles show in the FILES tree, and remember the choice.
    /// `.git` stays hidden either way. No re-read: `visible_rows` re-flattens the
    /// already-cached listing when `show_hidden` flips (docs/38).
    pub fn toggle_files_hidden(&mut self) {
        let show = !self.file_tree.show_hidden;
        self.file_tree.show_hidden = show;
        self.file_tree.scroll = 0;
        self.follow_located_file();
        self.config.layout.files_show_hidden = show;
        self.persist_config();
    }

    /// What a plain left click on a FILES row does, from `layout.file_click`
    /// (docs/38) — and a `Ctrl`+click on a path printed in a pane (docs/58),
    /// which is the same "open this file" with a different pointer. `Preview`
    /// is the default: one reused native read-only pane, VS Code style. `Tab`
    /// is what a click did before this setting existed and the *only* mode
    /// that consults `layout.file_open`, so it is also the only mode that can
    /// launch an editor PTY. An unrecognized value — a config touched by a
    /// newer Luvus — reads back as the default rather than leaving a click
    /// doing nothing.
    pub fn file_click_target(&self) -> OpenTarget {
        match self.config.layout.file_click.trim() {
            crate::config::FILE_CLICK_TAB => OpenTarget::Tab,
            _ => OpenTarget::Preview,
        }
    }

    /// A FILES row was clicked: expand/collapse a folder, or open a file at
    /// `target` — the click behavior for a plain click, `Pane` for Shift+click.
    pub fn file_row_activate(&mut self, index: usize, target: OpenTarget) {
        self.file_tree.cursor = index;
        // A click selects its row, so a later Enter or action menu must not
        // return to the row the keyboard selected before it.
        self.note_file_search_move();
        let Some(row) = self.file_tree.visible_rows().get(index).cloned() else {
            return;
        };
        if row.is_dir {
            self.file_tree.toggle(&row.path);
            // Schedule the read *now* so an expand feels instant — don't wait for
            // the 1 Hz `ensure_file_tree` tick (that cadence is for background
            // re-root/refresh, not a user click).
            self.load_pending_dirs();
        } else if target == OpenTarget::Tab {
            // "Open in tab" honors the configured viewer (read-only or an editor).
            self.open_file_at(row.path, None);
        } else {
            // Shift+click (Pane) and Preview stay inside Luvus: the native
            // read-only view, never an external editor process.
            self.open_file_view(row.path, target);
        }
    }

    /// Open `path` in a new **tab** (docs/38), through the configured viewer:
    /// read-only or a terminal editor. This is the "open in tab" click
    /// behavior, the fuzzy finder's action, and the tab half of `Ctrl`+clicking
    /// a path printed in a pane (docs/58, [`open_file_link`](Self::open_file_link))
    /// — a *preview* never comes through here, which is why it can never reach
    /// an editor.
    ///
    /// `line` scrolls the built-in viewer to that line. It survives the async read
    /// because `FileView::apply` keeps `scroll` and clamps it to the file's length.
    /// A configured *editor* opens at the top: the flag for "start at line N"
    /// differs per editor, and guessing it wrong is worse than not jumping.
    pub fn open_file_at(&mut self, path: PathBuf, line: Option<u32>) {
        match self.file_open_editor() {
            Some(cmd) => self.open_file_in_editor(path, &cmd),
            None => {
                self.open_file_view(path.clone(), OpenTarget::Tab);
                if let Some(l) = line {
                    // The tab, never a preview that happens to show the same
                    // file: `Tab` always lands on the permanent view.
                    if let Some(id) = self.views_showing(&path).permanent {
                        if let Some(crate::app::ViewKind::File(v)) = self.views.get_mut(&id) {
                            v.scroll = l.saturating_sub(1) as usize;
                        }
                    }
                }
            }
        }
    }

    /// Open a path activated from a pane (docs/58) at `target`. `Tab` is
    /// [`open_file_at`](Self::open_file_at): the configured viewer, editor
    /// included. `Preview` and `Pane` mirror the FILES gestures they share a
    /// name with and stay in the native viewer, so a `Ctrl`+click under the
    /// default click behavior lands beside the pane that printed the path
    /// instead of in a tab that hides it.
    ///
    /// `line` is honored in every placement that ends in a native view. It is
    /// **not** honored by a configured terminal editor: `open_file_at`
    /// deliberately does not pass it on, because the flag for starting at a
    /// line differs per editor and guessing it wrong is worse than not
    /// jumping. So a `Tab` target preserves the line only when `Open files
    /// with` is the built-in read-only viewer.
    ///
    /// Where it is honored, the line lands on whichever view `open_file_view`
    /// left focused — the one it opened, the preview it recycled, or the
    /// permanent view it deferred to — checked against `path` so a reused leaf
    /// that is still loading something else is never scrolled.
    pub fn open_file_link(&mut self, path: PathBuf, line: Option<u32>, target: OpenTarget) {
        if target == OpenTarget::Tab {
            self.open_file_at(path, line);
            return;
        }
        self.open_file_view(path.clone(), target);
        let Some(l) = line else {
            return;
        };
        let id = self.layout().focus;
        if let Some(crate::app::ViewKind::File(v)) = self.views.get_mut(&id) {
            if v.path == path {
                v.scroll = l.saturating_sub(1) as usize;
            }
        }
    }

    /// Open a fuzzy-finder file result in a whole tab in its owning workspace.
    /// Reuse an existing whole-file tab, but never redirect the user into a
    /// preview or split pane that happens to show the same path.
    pub fn open_file_search_result(&mut self, path: PathBuf) {
        match self.file_open_editor() {
            Some(cmd) => self.open_file_in_editor(path, &cmd),
            None => {
                self.remember_file(&path);
                if let Some(id) = self.file_tab_showing(&path) {
                    self.focus_pane_global(id);
                } else {
                    self.create_file_view(path, OpenTarget::Tab);
                }
            }
        }
    }

    /// The configured default open action (docs/38), resolved to an editor
    /// run-command — or `None` for the read-only viewer. A configured editor
    /// that is no longer installed degrades to read-only, so opening a file
    /// never silently does nothing. Only consulted on the tab path.
    fn file_open_editor(&self) -> Option<String> {
        let choice = self.config.layout.file_open.trim();
        if choice.is_empty() || choice == crate::config::FILE_OPEN_READONLY {
            return None;
        }
        self.editors
            .iter()
            .find(|(cmd, _)| cmd == choice)
            .map(|(cmd, _)| cmd.clone())
    }

    /// Open `path` in a terminal editor in a **new tab** (docs/38). `editor` is a
    /// run-command such as `"vim"` or `"emacs -nw"`; it runs as a real PTY pane
    /// (argv = the editor's words + the file path — a literal argument, so no
    /// shell quoting is involved), so quitting the editor fires `PtyExit` and the
    /// tab closes. The pane's cwd is the file's folder.
    ///
    /// Re-opening a file in the editor it is *already* open in focuses that tab
    /// instead of launching a second one (docs/38): the read-only viewer has
    /// always de-duplicated this way, and a second `vim` on one file would only
    /// fight the first over its swap file. A **different** editor is not a
    /// duplicate — `Open With` is an explicit per-file override — so it opens its
    /// own tab.
    pub fn open_file_in_editor(&mut self, path: PathBuf, editor: &str) {
        if let Some(id) = self.editor_tab_showing(&path, editor) {
            self.remember_file(&path);
            self.focus_pane_global(id);
            return;
        }
        let cwd = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.ws().cwd.clone());
        let mut argv: Vec<String> = editor.split_whitespace().map(str::to_string).collect();
        if argv.is_empty() {
            return;
        }
        argv.push(path.to_string_lossy().into_owned());
        let id = PaneId::alloc();
        let history_budget_bytes = self.config.scrollback_bytes();
        match crate::terminal::pty::Pane::spawn_command(
            id,
            80,
            24,
            cwd,
            self.app_tx.clone(),
            &argv,
            &[],
            history_budget_bytes,
            self.pane_appearance,
        ) {
            Ok(pane) => {
                let cmd = pane.command.clone();
                self.panes.insert(id, pane);
                self.status.insert(id, crate::app::PaneStatus::new(cmd));
                // Track the file so the tab bar labels this tab `■ name`, exactly
                // like a read-only view tab. An editor pane is an ordinary PTY
                // pane with no file view behind it, so without this the tab bar
                // has nothing to derive a name from and falls back to the number.
                self.editor_files.insert(
                    id,
                    crate::app::EditorFile {
                        path: path.clone(),
                        command: editor.to_string(),
                    },
                );
                self.remember_file(&path);
                let ws = &mut self.workspaces[self.active_ws];
                ws.tabs.push(Tab::panes(TileLayout::new(id)));
                ws.active_tab = ws.tabs.len() - 1;
                self.zoomed = false;
                self.session_dirty = true;
                self.mode = Mode::Normal;
                self.emit_event(
                    "pane.created",
                    serde_json::json!({"pane": id.0.to_string()}),
                );
            }
            Err(e) => self.show_toast(format!("cannot open editor: {e}")),
        }
    }

    /// Schedule an off-loop `read_dir` for every directory that should be on
    /// screen but hasn't been read yet. Shared by the periodic `ensure_file_tree`
    /// and the immediate on-expand path so a click loads without a visible lag.
    fn load_pending_dirs(&mut self) {
        for path in self.file_tree.needs_load() {
            self.file_tree.mark_pending(path.clone());
            let tx = self.app_tx.clone();
            std::thread::spawn(move || {
                let entries = crate::files::try_read_dir_entries(&path).ok();
                let _ = tx.send(AppEvent::DirRead { path, entries });
            });
        }
    }

    // ── FILES-dock right-click CRUD (docs/38 FILE-6) ─────────────────────────

    pub(crate) fn close_file_menu(&mut self) {
        self.file_menu = None;
        self.active_frame.clear_file_menu();
    }

    /// Open the file context menu for visible row `index`, anchored at the cursor.
    pub fn open_file_menu(&mut self, index: usize, col: u16, row: u16) {
        if let Some(r) = self.file_tree.visible_rows().get(index).cloned() {
            // Snapshot the editor list for a file (open actions are file-only), so
            // an `OpenWith(i)` picked from this menu maps to the same editor even
            // if the cache changes underneath it.
            let editors = if r.is_dir {
                Vec::new()
            } else {
                self.editors.clone()
            };
            self.active_frame.clear_file_menu();
            self.file_menu = Some(FileMenu {
                path: r.path,
                is_dir: r.is_dir,
                anchor: (col, row),
                selected: None,
                editors,
            });
        }
    }

    /// Open an indexed file's shared action menu without depending on tree rows.
    pub(crate) fn open_file_path_menu(&mut self, path: PathBuf, anchor: (u16, u16)) {
        let mut menu = FileMenu {
            path,
            is_dir: false,
            anchor,
            selected: None,
            editors: self.editors.clone(),
        };
        menu.selected = menu
            .build_items()
            .iter()
            .position(|item| *item != FileMenuItem::Divider);
        self.active_frame.clear_file_menu();
        self.file_menu = Some(menu);
    }

    /// Open the selected row's action menu with an initial keyboard selection.
    fn open_file_menu_for_keyboard(&mut self) {
        self.clamp_file_cursor();
        let index = self.file_tree.cursor;
        let anchor = self
            .active_frame
            .file_tree_rects
            .iter()
            .find(|(row, _)| *row == index)
            .map(|(_, rect)| (rect.right().saturating_sub(1), rect.y))
            .unwrap_or((
                self.active_frame.files_area.x,
                self.active_frame.files_area.y.saturating_add(1),
            ));
        self.open_file_menu(index, anchor.0, anchor.1);
        if let Some(menu) = self.file_menu.as_mut() {
            menu.selected = menu
                .build_items()
                .iter()
                .position(|item| *item != FileMenuItem::Divider);
        }
    }

    fn clamp_file_cursor(&mut self) {
        let len = self.file_tree.visible_rows().len();
        self.file_tree.cursor = self.file_tree.cursor.min(len.saturating_sub(1));
        self.reveal_file_cursor();
    }

    fn file_tree_page(&self) -> usize {
        let filter_rows = if self.file_tree.filter.is_some() {
            2
        } else {
            0
        };
        let search_rows = u16::from(self.file_search.editing() || self.file_search.active());
        self.active_frame
            .files_area
            .height
            .saturating_sub(crate::ui::DOCK_HEADER_ROWS.saturating_add(filter_rows + search_rows))
            .max(1) as usize
    }

    fn reveal_file_cursor(&mut self) {
        let page = self.file_tree_page();
        let cursor = self.file_tree.cursor;
        if cursor < self.file_tree.scroll {
            self.file_tree.scroll = cursor;
        } else if cursor >= self.file_tree.scroll.saturating_add(page) {
            self.file_tree.scroll = cursor.saturating_add(1).saturating_sub(page);
        }
    }

    fn move_file_cursor(&mut self, delta: isize) {
        let len = self.file_tree.visible_rows().len();
        if len == 0 {
            self.file_tree.cursor = 0;
            self.file_tree.scroll = 0;
            return;
        }
        self.file_tree.cursor = self
            .file_tree
            .cursor
            .saturating_add_signed(delta)
            .min(len - 1);
        self.reveal_file_cursor();
    }

    fn collapse_file_row_or_parent(&mut self) {
        self.clamp_file_cursor();
        let index = self.file_tree.cursor;
        let Some(row) = self.file_tree.visible_rows().get(index).cloned() else {
            return;
        };
        if row.is_dir && row.expanded {
            self.file_tree.toggle(&row.path);
            self.clamp_file_cursor();
            return;
        }
        let Some(parent) = row.path.parent() else {
            return;
        };
        if let Some(parent_index) = self
            .file_tree
            .visible_rows()
            .iter()
            .position(|candidate| candidate.path == parent)
        {
            self.file_tree.cursor = parent_index;
            self.reveal_file_cursor();
        }
    }

    fn expand_file_row_or_child(&mut self) {
        self.clamp_file_cursor();
        let index = self.file_tree.cursor;
        let Some(row) = self.file_tree.visible_rows().get(index).cloned() else {
            return;
        };
        if !row.is_dir {
            return;
        }
        if !row.expanded {
            self.file_tree.toggle(&row.path);
            self.load_pending_dirs();
            return;
        }
        if self
            .file_tree
            .visible_rows()
            .get(index.saturating_add(1))
            .is_some_and(|child| child.depth == row.depth.saturating_add(1))
        {
            self.file_tree.cursor = index + 1;
            self.reveal_file_cursor();
        }
    }

    /// Navigate the FILES tree while it owns keyboard focus. Returns to the
    /// pane before opening a file so its native view receives subsequent keys.
    pub(crate) fn locate_file_search(&mut self, forward: bool, inclusive: bool) {
        if !self.file_search.active() {
            self.file_search_miss = false;
            return;
        }
        let fuzzy = self.file_search.fuzzy();
        let root = self.file_tree.root().to_path_buf();
        let rows = self.file_tree.visible_rows().to_vec();
        let found = crate::search::locate_match(
            rows.len(),
            self.file_tree.cursor,
            forward,
            inclusive,
            |index| {
                let row = &rows[index];
                let path = row
                    .path
                    .strip_prefix(&root)
                    .unwrap_or(&row.path)
                    .display()
                    .to_string();
                let fields = [
                    crate::search::PreparedText::new(&row.name),
                    crate::search::PreparedText::new(&path),
                ];
                crate::search::prepared_hit(&fuzzy, &fields)
            },
        );
        if let Some(index) = found {
            self.file_tree.cursor = index;
            self.file_located = Some(rows[index].path.clone());
            if let Some(filter) = self.file_tree.filter.as_mut() {
                filter.selected_path = Some(rows[index].path.clone());
                filter.activation_blocked = false;
            }
            self.file_search_miss = false;
            self.reveal_file_cursor();
        } else {
            self.file_search_miss = true;
        }
    }

    fn note_file_search_move(&mut self) {
        let cursor = self.file_tree.cursor;
        if let Some(filter) = self.file_tree.filter.as_mut() {
            filter.selected_path = filter.rows.get(cursor).map(|row| row.path.clone());
            filter.activation_blocked = filter.selected_path.is_none();
        }
        let cursor = self.file_tree.cursor;
        self.file_located = self
            .file_tree
            .visible_rows()
            .get(cursor)
            .map(|row| row.path.clone());
    }

    pub(crate) fn file_hit_is_current(&mut self, index: usize) -> bool {
        let Some(path) = self.active_frame.file_hit_paths.get(&index) else {
            return false;
        };
        self.file_tree
            .visible_rows()
            .get(index)
            .is_some_and(|row| &row.path == path)
    }

    fn file_search_target_ok(&mut self) -> bool {
        if let Some(filter) = self.file_tree.filter.as_ref() {
            return !filter.loading
                && !filter.activation_blocked
                && filter
                    .rows
                    .get(self.file_tree.cursor)
                    .is_some_and(|row| filter.selected_path.as_ref() == Some(&row.path));
        }
        let Some(path) = &self.file_located else {
            return !self.file_search.active();
        };
        if let Some(index) = self
            .file_tree
            .visible_rows()
            .iter()
            .position(|row| &row.path == path)
        {
            self.file_tree.cursor = index;
            self.reveal_file_cursor();
            true
        } else {
            false
        }
    }

    pub fn handle_file_tree_key(&mut self, key: KeyEvent) -> bool {
        if self
            .file_tree
            .filter
            .as_ref()
            .is_some_and(|filter| filter.editing)
        {
            let filter = self.file_tree.filter.as_mut().expect("editing filter");
            if super::dock_filter::is_query_clear(&key) {
                crate::search::clear_query(&mut filter.query);
                filter.recompute();
                self.file_tree.cursor = 0;
                self.file_tree.scroll = 0;
                return true;
            }
            match key.code {
                KeyCode::Esc => self.clear_retained_file_filter(),
                KeyCode::Tab => {
                    filter.editing = false;
                    self.note_file_search_move();
                }
                KeyCode::Enter => {
                    if self.file_search_target_ok() {
                        self.open_file_menu_for_keyboard();
                    }
                }
                KeyCode::Backspace => {
                    crate::search::backspace_query(&mut filter.query);
                    filter.recompute();
                    self.file_tree.cursor = 0;
                    self.file_tree.scroll = 0;
                }
                KeyCode::Char(ch) if super::dock_filter::query_text_char(&key) == Some(ch) => {
                    filter.append(&ch.to_string());
                    self.file_tree.cursor = 0;
                    self.file_tree.scroll = 0;
                }
                KeyCode::Up => {
                    self.move_file_cursor(-1);
                    self.note_file_search_move();
                }
                KeyCode::Down => {
                    self.move_file_cursor(1);
                    self.note_file_search_move();
                }
                KeyCode::PageUp => {
                    self.move_file_cursor(-(self.file_tree_page() as isize));
                    self.note_file_search_move();
                }
                KeyCode::PageDown => {
                    self.move_file_cursor(self.file_tree_page() as isize);
                    self.note_file_search_move();
                }
                _ => {}
            }
            return true;
        }
        if self.file_search.editing() {
            match super::dock_filter::edit_query(&mut self.file_search, &key) {
                super::dock_filter::QueryEdit::Updated => self.locate_file_search(true, true),
                super::dock_filter::QueryEdit::Canceled => {
                    self.file_located = self.file_search_origin.clone();
                    self.file_search_miss = false;
                    if let Some(path) = self.file_located.clone() {
                        if let Some(index) = self
                            .file_tree
                            .visible_rows()
                            .iter()
                            .position(|row| row.path == path)
                        {
                            self.file_tree.cursor = index;
                            if let Some(filter) = self.file_tree.filter.as_mut() {
                                filter.selected_path = Some(path);
                                filter.activation_blocked = false;
                            }
                            self.reveal_file_cursor();
                        } else if let Some(filter) = self.file_tree.filter.as_mut() {
                            filter.activation_blocked = true;
                        }
                    }
                }
                super::dock_filter::QueryEdit::Committed
                | super::dock_filter::QueryEdit::Ignored => {}
            }
            return true;
        }
        let page = self.file_tree_page() as isize;
        if super::is_key_repeat(&key)
            && (super::dock_filter::is_list_search_key(&key)
                || super::dock_filter::is_list_filter_key(&key))
        {
            return true;
        }
        if super::dock_filter::is_list_search_key(&key) {
            let cursor = self.file_tree.cursor;
            self.file_search_origin = self
                .file_tree
                .visible_rows()
                .get(cursor)
                .map(|row| row.path.clone());
            self.file_search_miss = false;
            self.file_search.begin();
            return true;
        }
        if super::dock_filter::is_list_filter_key(&key) {
            if let Some(filter) = self.file_tree.filter.as_mut() {
                filter.editing = true;
                return true;
            }
            let cursor = self.file_tree.cursor;
            let selected = self.file_located.clone().or_else(|| {
                let row = self.file_tree.visible_rows().get(cursor)?;
                Some(row.path.clone())
            });
            let mut filter = crate::files::filter::FileFilter::start(
                self.file_tree.root().to_path_buf(),
                self.app_tx.clone(),
                (cursor, self.file_tree.scroll),
            );
            filter.saved_path = selected;
            self.file_tree.filter = Some(filter);
            self.file_tree.cursor = 0;
            self.file_tree.scroll = 0;
            return true;
        }
        if self.file_search.active() {
            if let Some(forward) = super::dock_filter::search_step_key(&key) {
                self.locate_file_search(forward, false);
                return true;
            }
        }
        match key.code {
            KeyCode::Esc => {
                if self.file_search.active() {
                    self.file_search.clear_committed();
                    self.file_search_miss = false;
                    self.file_located = None;
                } else if self.file_tree.filter.is_some() {
                    self.clear_retained_file_filter();
                } else {
                    self.files_focused = false;
                }
            }
            KeyCode::Char('q') => self.files_focused = false,
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_file_cursor(-1);
                self.note_file_search_move();
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_file_cursor(1);
                self.note_file_search_move();
            }
            KeyCode::PageUp => {
                self.move_file_cursor(-page);
                self.note_file_search_move();
            }
            KeyCode::PageDown => {
                self.move_file_cursor(page);
                self.note_file_search_move();
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.file_tree.cursor = 0;
                self.reveal_file_cursor();
                self.note_file_search_move();
            }
            KeyCode::End | KeyCode::Char('G') => {
                let len = self.file_tree.visible_rows().len();
                self.file_tree.cursor = len.saturating_sub(1);
                self.reveal_file_cursor();
                self.note_file_search_move();
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.collapse_file_row_or_parent();
                self.note_file_search_move();
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.expand_file_row_or_child();
                self.note_file_search_move();
            }
            KeyCode::Char('a') => {
                if self.file_search_target_ok() {
                    self.open_file_menu_for_keyboard();
                }
            }
            KeyCode::Enter => {
                if !self.file_search_target_ok() {
                    return true;
                }
                if self.file_tree.filter.is_some() {
                    self.open_file_menu_for_keyboard();
                    return true;
                }
                let target = if key.modifiers.contains(KeyModifiers::SHIFT) {
                    OpenTarget::Pane
                } else {
                    self.file_click_target()
                };
                let index = self.file_tree.cursor;
                let is_file = self
                    .file_tree
                    .visible_rows()
                    .get(index)
                    .is_some_and(|row| !row.is_dir);
                if is_file {
                    self.files_focused = false;
                }
                self.file_row_activate(index, target);
            }
            _ => {}
        }
        true
    }

    /// Keyboard navigation for a FILES row action menu. Dividers are skipped;
    /// mouse-opened menus acquire a selection on the first navigation key.
    pub fn handle_file_menu_key(&mut self, key: KeyEvent) {
        let Some(menu) = self.file_menu.as_ref() else {
            return;
        };
        let items = menu.build_items();
        let selectable: Vec<usize> = items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| (*item != FileMenuItem::Divider).then_some(index))
            .collect();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.cancel_file_menu(),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Up | KeyCode::Char('k') => {
                if selectable.is_empty() {
                    return;
                }
                let current = self
                    .file_menu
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
                if let Some(menu) = self.file_menu.as_mut() {
                    menu.selected = Some(selectable[next]);
                }
            }
            KeyCode::Enter => {
                let selected = self.file_menu.as_ref().and_then(|menu| menu.selected);
                if let Some(item) = selected.and_then(|index| items.get(index)).copied() {
                    self.file_menu_action(item);
                }
            }
            _ => {}
        }
    }

    /// A click inside the open file menu: run the hit item, else dismiss.
    pub fn file_menu_click(&mut self, col: u16, row: u16) {
        if self.file_menu.is_none() {
            return;
        }
        let hit = self
            .active_frame
            .file_menu_items
            .iter()
            .find(|(_, r)| col >= r.x && col < r.right() && row >= r.y && row < r.bottom())
            .map(|(it, _)| *it);
        match hit {
            Some(FileMenuItem::Divider) => {}
            Some(it) => self.file_menu_action(it),
            None => self.cancel_file_menu(),
        }
    }

    fn cancel_file_menu(&mut self) {
        self.close_file_menu();
        if let Some(search) = self.search.as_mut() {
            search.file_action = None;
        } else {
            self.clear_retained_file_filter();
        }
    }

    pub(super) fn clear_retained_file_filter(&mut self) {
        let Some(filter) = self.file_tree.filter.as_mut() else {
            return;
        };
        let selected = filter.saved_path.take();
        self.file_tree.clear_filter();
        if selected.is_none() {
            self.note_file_search_move();
            return;
        }
        // Rows can have moved while the filter hid them. A file that is gone
        // stays selected, so the one in its place is not acted on.
        self.file_located = selected;
        if self.follow_located_file() {
            self.reveal_file_cursor();
        }
    }

    #[cfg(test)]
    pub fn file_menu_action_pub(&mut self, item: FileMenuItem) {
        self.file_menu_action(item);
    }
    fn file_menu_action(&mut self, item: FileMenuItem) {
        let Some(menu) = self.file_menu.take() else {
            return;
        };
        self.active_frame.clear_file_menu();
        if self.search.is_some() && !self.finish_search_file_action(&menu.path) {
            return;
        }
        self.clear_retained_file_filter();
        // New entries land *inside* a folder, or beside a clicked file.
        let dir = if menu.is_dir {
            menu.path.clone()
        } else {
            menu.path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| menu.path.clone())
        };
        let prompt = |kind, dir, target, buffer| {
            Some(FilePrompt {
                kind,
                dir,
                target,
                buffer,
                error: None,
            })
        };
        match item {
            // Open actions target the clicked file (never a folder).
            FileMenuItem::OpenReadonly => {
                self.files_focused = false;
                self.open_file_view(menu.path.clone(), OpenTarget::Tab);
            }
            FileMenuItem::OpenWith(i) => {
                if let Some((cmd, _)) = menu.editors.get(i).cloned() {
                    self.files_focused = false;
                    self.open_file_in_editor(menu.path.clone(), &cmd);
                }
            }
            FileMenuItem::OpenMarkdownPreview => {
                self.files_focused = false;
                self.open_document_preview_tab(
                    menu.path.clone(),
                    crate::files::preview::PreviewKind::Markdown,
                );
            }
            FileMenuItem::OpenMermaidPreview => {
                self.files_focused = false;
                self.open_document_preview_tab(
                    menu.path.clone(),
                    crate::files::preview::PreviewKind::Mermaid,
                );
            }
            FileMenuItem::NewFile => {
                self.file_prompt = prompt(FilePromptKind::NewFile, dir, None, String::new())
            }
            FileMenuItem::NewFolder => {
                self.file_prompt = prompt(FilePromptKind::NewFolder, dir, None, String::new())
            }
            FileMenuItem::Rename => {
                let parent = menu
                    .path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| menu.path.clone());
                let name = menu
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.file_prompt = prompt(
                    FilePromptKind::Rename,
                    parent,
                    Some(menu.path.clone()),
                    name,
                )
            }
            FileMenuItem::CopyPath => {
                self.pending_clipboard = Some(menu.path.to_string_lossy().into_owned());
            }
            FileMenuItem::InsertPath => {
                match self.insert_path(&menu.path) {
                    InsertPath::Inserted { .. } => {}
                    // Both refusals are silent-looking otherwise: the menu closes
                    // and nothing appears in the prompt.
                    InsertPath::NoPane => self.show_toast("no pane to insert into"),
                    InsertPath::ControlCharacter => {
                        self.show_toast("path contains a control character")
                    }
                    InsertPath::NotUtf8 => self.show_toast("path is not valid UTF-8"),
                }
            }
            FileMenuItem::OpenAsNewWorkspace => {
                self.files_focused = false;
                // Focus-or-create like `workspace.open`, but resolve symlinks
                // first. `same_path` is lexical only (no IO), so a FILES row
                // reached through a symlink-spelled root would otherwise miss a
                // workspace that stores the canonical cwd and open a duplicate.
                // One click can afford the canonicalize; hot-path lookups cannot.
                let target =
                    std::fs::canonicalize(&menu.path).unwrap_or_else(|_| menu.path.clone());
                match self.workspaces.iter().position(|w| {
                    let cwd = std::fs::canonicalize(&w.cwd).unwrap_or_else(|_| w.cwd.clone());
                    crate::platform::same_path(&cwd, &target)
                }) {
                    Some(i) => self.active_ws = i,
                    None => {
                        let _ = self.create_workspace_at(menu.path);
                    }
                }
                // `active_ws` / `create_workspace_at` alone leave `file_tree` on
                // the previous root until the next `detect_tick`. Re-root now so
                // the dock the user just clicked in matches the new workspace.
                self.ensure_file_tree();
            }
            FileMenuItem::Delete => self.file_delete = Some(menu.path),
            FileMenuItem::Divider => {}
        }
    }

    /// Type `path` into the focused pane's prompt, leaving it unsubmitted.
    ///
    /// The path is absolute, exactly as `Copy Path` gives it, so it stays right
    /// even when the pane has since changed its working directory. It arrives
    /// through [`App::paste_into_focused_pane`] rather than a write at the pane,
    /// which is what keeps bracketed paste, scroll position and activity
    /// tracking the same as any other paste — and no `\r` follows it, because
    /// composing the rest of the command line is the user's job.
    ///
    /// The target is whatever the active tab already had focused: opening the
    /// FILES dock and its context menu never moves pane focus, so the pane the
    /// user was typing in is still the one that receives this.
    ///
    /// A path holding a control character is refused rather than trimmed.
    /// Besides `\n` and `\r` submitting a prompt, Escape and other controls can
    /// alter terminal input or terminate bracketed-paste mode. These characters
    /// are legal in Unix filenames, but no truncation of the path is a better
    /// answer than inserting unsafe or incorrect text.
    ///
    /// A path that is not valid UTF-8 is refused for the same reason. Unix
    /// paths are bytes, not text, so `to_string_lossy` would replace the
    /// invalid ones with U+FFFD and hand the pane a path that reads plausibly
    /// and does not exist — a wrong path is worse than no path.
    pub(crate) fn insert_path(&mut self, path: &Path) -> InsertPath {
        let Some(text) = path.to_str() else {
            return InsertPath::NotUtf8;
        };
        if text.chars().any(char::is_control) {
            return InsertPath::ControlCharacter;
        }
        match self.paste_into_focused_pane(text) {
            Some(target) => InsertPath::Inserted {
                target,
                text: text.to_owned(),
            },
            None => InsertPath::NoPane,
        }
    }

    /// Keys for the create/rename prompt: type the name, `⏎` commit, `Esc` cancel.
    pub fn file_prompt_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.file_prompt = None,
            KeyCode::Enter => self.commit_file_prompt(),
            KeyCode::Backspace => {
                if let Some(p) = self.file_prompt.as_mut() {
                    p.buffer.pop();
                    p.error = None;
                }
            }
            KeyCode::Char(c) => {
                if let Some(p) = self.file_prompt.as_mut() {
                    if p.buffer.chars().count() < FILE_NAME_MAX {
                        p.buffer.push(c);
                        p.error = None;
                    }
                }
            }
            _ => {}
        }
    }

    fn commit_file_prompt(&mut self) {
        let Some(p) = self.file_prompt.as_ref() else {
            return;
        };
        let name = p.buffer.trim().to_string();
        if name.is_empty() {
            return;
        }
        // No path separators or `..` — a name, not a path.
        if name.contains(['/', '\\']) || name == ".." || name == "." {
            if let Some(pr) = self.file_prompt.as_mut() {
                pr.error = Some("name can't contain a path".into());
            }
            return;
        }
        let dest = p.dir.join(&name);
        let (kind, target) = (p.kind, p.target.clone());
        use super::file_jobs::FileMutation;
        let operation = match kind {
            FilePromptKind::NewFile => FileMutation::CreateFile(dest),
            FilePromptKind::NewFolder => FileMutation::CreateFolder(dest),
            FilePromptKind::Rename => {
                let Some(source) = target else { return };
                FileMutation::Rename {
                    source,
                    destination: dest,
                }
            }
        };
        match self.schedule_file_mutation(operation) {
            Ok(()) => {
                self.file_prompt = None;
            }
            Err(e) => {
                if let Some(pr) = self.file_prompt.as_mut() {
                    pr.error = Some(e.to_string());
                }
            }
        }
    }

    /// Keys for the delete-confirm modal: `y`/`⏎` delete, anything else cancels.
    pub fn file_delete_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => self.confirm_delete(),
            _ => self.file_delete = None,
        }
    }

    fn confirm_delete(&mut self) {
        let Some(path) = self.file_delete.take() else {
            return;
        };
        if let Err(error) =
            self.schedule_file_mutation(super::file_jobs::FileMutation::Delete(path.clone()))
        {
            self.file_delete = Some(path);
            self.show_toast(error);
        }
    }

    /// Whether the FILES dock is on screen: shown by a client, or mounted in
    /// a sidebar that is shown. A dock in a hidden sidebar (`Ctrl+Space b`)
    /// is not.
    fn files_dock_visible(&self) -> bool {
        self.client_files_visible
            || self
                .sidebars
                .side_of(&DockKind::Files)
                .is_some_and(|side| self.sidebars.get(side).shown())
    }

    /// Whether a DIFF view is open in the active tab.
    fn diff_view_visible(&self) -> bool {
        self.layout()
            .leaves()
            .into_iter()
            .any(|id| matches!(self.views.get(&id), Some(ViewKind::Diff(_))))
    }

    /// Whether anything shows the shared FILES/DIFF Git status.
    pub(super) fn files_or_diff_visible(&self) -> bool {
        self.files_dock_visible() || self.diff_view_visible()
    }

    /// Whether an attached client can show the Git status. A server with no
    /// client keeps its layout, so FILES or DIFF can still count as visible
    /// there, but nobody sees a scan's result.
    pub(super) fn git_status_on_screen(&self) -> bool {
        self.runtime_clients_attached && self.files_or_diff_visible()
    }

    /// After a create/rename/delete: re-read the tree, reveal the path, re-tint.
    pub(super) fn after_fs_change(&mut self, path: &Path) {
        self.file_tree.invalidate();
        self.load_pending_dirs();
        self.file_tree.reveal(path);
        // Re-tint on the next tick, even after idle scans have slowed down.
        self.note_git_status_activity();
        self.last_git_status_at = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(10))
            .unwrap_or_else(std::time::Instant::now);
        self.refresh_diff_status(false);
    }

    /// Where `path` is already open in the active workspace, told apart by
    /// durability. Reuse has to make that distinction: a permanent view is a
    /// home the user chose, so it answers any later request for the same file,
    /// while the preview is scratch space the next click recycles and so only
    /// answers a request for what it already is.
    fn views_showing(&self, path: &std::path::Path) -> OpenViews {
        let mut found = OpenViews::default();
        for id in self.ws().tabs.iter().flat_map(|tab| tab.layout.leaves()) {
            if !matches!(self.views.get(&id), Some(ViewKind::File(view)) if view.path == path) {
                continue;
            }
            if self.preview_views.contains(&id) {
                found.preview.get_or_insert(id);
            } else {
                found.permanent.get_or_insert(id);
            }
        }
        found
    }

    /// A native file view that owns its whole tab, excluding preview/split panes.
    fn file_tab_showing(&self, path: &std::path::Path) -> Option<PaneId> {
        self.ws().tabs.iter().find_map(|tab| {
            let leaves = tab.layout.leaves();
            let [id] = leaves.as_slice() else {
                return None;
            };
            matches!(self.views.get(id), Some(ViewKind::File(view)) if view.path == path)
                .then_some(*id)
        })
    }

    /// A tab whose whole content is `editor` already running on `path` — the
    /// terminal-editor twin of `file_tab_showing`. An editor tab has no `views`
    /// entry to match against (it is an ordinary PTY pane), so `editor_files` is
    /// the only record of what a tab is editing. That map is cleared by
    /// `drop_leaf_runtime`, so a quit editor stops matching here and the next
    /// click gets a fresh one rather than focus into a dead pane.
    ///
    /// The command comparison is exact, not normalized: every caller passes a
    /// run-command taken straight out of `self.editors` (the default resolved by
    /// `file_open_editor`, or the one `Open With` snapshotted from the same
    /// list), so both sides are the same canonical string.
    fn editor_tab_showing(&self, path: &std::path::Path, editor: &str) -> Option<PaneId> {
        self.ws().tabs.iter().find_map(|tab| {
            let leaves = tab.layout.leaves();
            let [id] = leaves.as_slice() else {
                return None;
            };
            self.editor_files
                .get(id)
                .is_some_and(|open| open.path == path && open.command == editor)
                .then_some(*id)
        })
    }

    /// Open `path` in a native file view (docs/38 FILE-3). `Preview` reuses the
    /// one preview pane in the active workspace; `Pane` splits a fresh permanent
    /// pane; `Tab` opens a new tab. The file is read on a worker thread and
    /// applied via `FileRead`. No target ever spawns a process — an external
    /// editor only ever comes from `open_file_at`.
    pub fn open_file_view(&mut self, path: PathBuf, target: OpenTarget) {
        self.remember_file(&path);
        let open = self.views_showing(&path);
        // A permanent view answers every request: the file already has a home
        // the user chose, and a second copy of one file helps nobody.
        if let Some(id) = open.permanent {
            self.focus_pane_global(id);
            return;
        }
        // The preview showing this file is a weaker match — it answers only the
        // request that asks for what it already is. Reusing it for the others is
        // what made "make this one stick" gestures silently do nothing.
        if let Some(id) = open.preview {
            match target {
                // The file is already on screen: this is what keeps a second
                // click on the same row a no-op.
                OpenTarget::Preview => {
                    self.focus_pane_global(id);
                    return;
                }
                // Shift+click on the previewed file means "keep this one". The
                // preview *is* a pane, so promote it where it stands instead of
                // opening a second pane on the same file — dropping it from
                // `preview_views` is the whole of becoming permanent, and the
                // next preview click then starts a fresh one. (A preview that
                // was redirected to its own tab, from a dashboard, promotes to
                // a permanent tab. Placement is not what the user asked to
                // change; durability is.)
                OpenTarget::Pane => {
                    self.preview_views.remove(&id);
                    self.focus_pane_global(id);
                    return;
                }
                // A tab is a different placement, not a state the preview can
                // be talked into, so open one. The preview is left alone rather
                // than closed: it is a pane the user did not ask to lose, and
                // the next click recycles it anyway.
                OpenTarget::Tab => {}
            }
        }
        // Reuse the live preview pane: just swap its content.
        if target == OpenTarget::Preview {
            if let Some(id) = self.active_preview_view() {
                self.set_view_file(id, path);
                self.focus_pane_global(id);
                return;
            }
        }

        self.create_file_view(path, target);
    }

    fn create_file_view(&mut self, path: PathBuf, mut target: OpenTarget) {
        // Remember what was *asked* for: a preview redirected to its own tab is
        // still the workspace's preview, so the next click reuses it instead of
        // stacking a tab per file.
        let preview = target == OpenTarget::Preview;
        // A Git/Board/Mission tab is a whole-tab dashboard over an invisible
        // placeholder leaf: splitting it would wedge a file view into half a
        // dashboard. The first preview opened from one gets its own tab and
        // becomes the workspace's preview from then on. Mirrors the same guard
        // in `open_diff_view`, which now matters for FILES too because Preview
        // is what a plain click does.
        if target == OpenTarget::Preview
            && (self.active_is_git() || self.active_is_orch() || self.active_is_mission())
        {
            target = OpenTarget::Tab;
        }
        let id = PaneId::alloc();
        self.views
            .insert(id, ViewKind::File(FileView::new(path.clone())));
        match target {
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
        if preview {
            self.preview_views.insert(id);
        }
        self.schedule_file_read(id, path);
        self.mode = Mode::Normal;
    }

    /// Point an existing view leaf at a different file and re-read it. The leaf
    /// is *replaced*, not patched: `preview_views` is shared with DIFF, so the
    /// reused preview may currently hold a `ViewKind::Diff` (browse a diff, then
    /// click a file). Matching only `File` there would leave the diff on screen
    /// and make the click look dead.
    fn set_view_file(&mut self, id: PaneId, path: PathBuf) {
        self.remember_file(&path);
        // Carry the read token across the replacement. A fresh `FileView`
        // restarts at 0, and a read still in flight for the file being replaced
        // would then match the new view by coincidence — which is the very race
        // the token exists to stop.
        let previous = match self.views.get(&id) {
            Some(ViewKind::File(view)) => view.read_token,
            _ => 0,
        };
        let mut view = FileView::new(path.clone());
        view.read_token = previous;
        self.views.insert(id, ViewKind::File(view));
        self.schedule_file_read(id, path);
    }

    fn remember_file(&mut self, path: &Path) {
        let workspace = self.ws().cwd.clone();
        self.recent_files
            .retain(|(cwd, existing)| cwd != &workspace || existing != path);
        self.recent_files
            .push_front((workspace, path.to_path_buf()));
        self.recent_files.truncate(RECENT_FILE_CAP);
    }

    pub(super) fn schedule_file_read(&mut self, id: PaneId, path: PathBuf) {
        // Claim the next token for this view and record the mtime now, so live
        // refresh (FILE-5) only re-reads on a real change rather than
        // immediately after this read. No view means nothing could apply the
        // result, so there is nothing worth spawning a thread for.
        let Some(ViewKind::File(v)) = self.views.get_mut(&id) else {
            return;
        };
        v.read_token = v.read_token.wrapping_add(1);
        v.mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        let token = v.read_token;
        let tx = self.app_tx.clone();
        std::thread::spawn(move || {
            let load = crate::files::read_file(&path);
            // Both events carry the token they were issued with and the file
            // they are about. This worker cannot be cancelled, so the handler is
            // what drops a result the view has moved past.
            let _ = tx.send(AppEvent::FileRead {
                id,
                path: path.clone(),
                token,
                load,
            });
            // Change markers ride the same worker, *after* the text: the file
            // must render immediately even in a huge repo where `git diff` is
            // slow, and markers simply appear a moment later.
            let changes = crate::git::local::file_changes(&path);
            let _ = tx.send(AppEvent::FileChanges {
                id,
                path,
                token,
                changes,
            });
        });
    }

    /// Copy the whole file to the clipboard, via the same mechanism as a pane
    /// text selection: queue `pending_clipboard` (the loop broadcasts it, the
    /// client writes the native clipboard + OSC 52) and flash a toast. Only
    /// text files copy; binary / too-large / errored views toast a reason.
    pub fn copy_file_view(&mut self, id: PaneId) {
        let text = match self.views.get(&id) {
            Some(ViewKind::File(v)) => match &v.load {
                crate::files::FileLoad::Text(lines) => Some(lines.join("\n")),
                _ => None,
            },
            Some(ViewKind::Diff(_)) => None,
            Some(ViewKind::Preview(view)) => {
                view.document().map(|document| document.source.to_string())
            }
            None => return,
        };
        match text {
            Some(t) => {
                self.pending_clipboard = Some(t);
            }
            None => self.show_toast("nothing to copy"),
        }
    }

    /// Keys for a focused file view: scroll, wrap, close. Returns whether the
    /// frame should repaint.
    pub fn handle_file_key(&mut self, id: PaneId, key: KeyEvent) -> bool {
        // Rows visible in the view = its pane content height minus the footer.
        let rect = self
            .active_frame
            .pane_content_rects
            .iter()
            .find(|(pid, _)| *pid == id)
            .map(|(_, r)| *r);
        let viewport = rect
            .map(|r| r.height.saturating_sub(1) as usize)
            .unwrap_or(20);
        let Some(ViewKind::File(v)) = self.views.get_mut(&id) else {
            return false;
        };
        // Text column width: the scroll clamp needs it to measure how many rows a
        // soft-wrapped line really occupies.
        let text_w = rect.map(|r| view_text_w(v, r.width)).unwrap_or(0);
        // Case, wrap, and copy toggle or copy in place; a held key runs once.
        if super::is_key_repeat(&key) {
            let ctrl = super::keys::is_ctrl_chord(key.modifiers);
            let action = if v.search.is_some() {
                ctrl && key.code == KeyCode::Char('i')
            } else {
                matches!(key.code, KeyCode::Char('w' | 'y' | 'c'))
            };
            if action {
                return true;
            }
        }
        // Active search owns all input. Editing accepts query text; committed
        // search accepts only navigation and search controls. Everything else
        // is swallowed so FILE commands cannot mutate or close the view under
        // the search footer.
        if v.search.is_some() {
            let editing = v.search.as_ref().is_some_and(|search| search.editing);
            match key.code {
                KeyCode::Char('i') if super::keys::is_ctrl_chord(key.modifiers) => {
                    v.search_toggle_case()
                }
                KeyCode::Char('u') if super::keys::is_ctrl_chord(key.modifiers) => v.search_clear(),
                KeyCode::Char(c) if editing && !super::keys::is_ctrl_chord(key.modifiers) => {
                    v.search_push(c)
                }
                KeyCode::Backspace if editing => v.search_backspace(),
                KeyCode::Enter if editing => {
                    v.search_commit();
                    v.reveal_current_match(viewport);
                }
                KeyCode::Char('n') if !editing => v.search_step(true, viewport),
                KeyCode::Char('N') if !editing => v.search_step(false, viewport),
                KeyCode::Esc => v.search_cancel(),
                _ => {}
            }
            return true;
        }
        match key.code {
            KeyCode::Char('i')
                if super::keys::is_ctrl_chord(key.modifiers) && v.search.is_some() =>
            {
                v.search_toggle_case()
            }
            KeyCode::Char('u')
                if super::keys::is_ctrl_chord(key.modifiers) && v.search.is_some() =>
            {
                v.search_clear()
            }
            KeyCode::Char('j') | KeyCode::Down => v.scroll_by(1, viewport, text_w),
            KeyCode::Char('k') | KeyCode::Up => v.scroll_by(-1, viewport, text_w),
            KeyCode::Char('d') => v.scroll_by(viewport as i32 / 2, viewport, text_w),
            KeyCode::Char('u') => v.scroll_by(-(viewport as i32) / 2, viewport, text_w),
            KeyCode::PageDown | KeyCode::Char(' ') => {
                v.scroll_by(viewport as i32, viewport, text_w)
            }
            KeyCode::PageUp => v.scroll_by(-(viewport as i32), viewport, text_w),
            KeyCode::Char('g') | KeyCode::Home => v.goto_top(),
            KeyCode::Char('G') | KeyCode::End => v.goto_bottom(viewport, text_w),
            KeyCode::Char('h') | KeyCode::Left => v.scroll_right(-8),
            KeyCode::Char('l') | KeyCode::Right => v.scroll_right(8),
            KeyCode::Char('w') => v.wrap = !v.wrap,
            KeyCode::Char('/') => v.search_begin(),
            // `y` copies the whole file to the clipboard, through the same path
            // as a pane text selection (native clipboard + OSC 52 + a toast).
            KeyCode::Char('y') | KeyCode::Char('c') => {
                self.copy_file_view(id);
                return true;
            }
            KeyCode::Char('q') | KeyCode::Char('x') => self.close_pane(id),
            KeyCode::Esc => self.close_pane(id),
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests;
