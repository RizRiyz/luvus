//! Input handling for [`App`](super::App): key & mouse events, the prefix-key
//! command map, and crossterm→PTY key encoding.

use super::*;
use crate::files::view_text_w;
use crate::terminal::keyboard::KeyboardProtocol;
#[cfg(test)]
use crate::terminal::keyboard::KittyKeyboardFlags;
use ratatui::crossterm::event::KeyEventState;
use unicode_width::UnicodeWidthChar;

/// Keep the command overlay useful when a just-spawned child has not appeared
/// in the platform process snapshot yet. The OS tree remains authoritative for
/// every process it reports; the pane's launch command only fills a missing
/// depth-zero root.
fn ensure_process_tree_root(
    pid: u32,
    command: &str,
    mut processes: Vec<crate::platform::ProcInfo>,
) -> Vec<crate::platform::ProcInfo> {
    if pid != 0
        && !command.trim().is_empty()
        && !processes
            .iter()
            .any(|process| process.pid == pid && process.depth == 0)
    {
        processes.insert(
            0,
            crate::platform::ProcInfo {
                pid,
                depth: 0,
                command: command.to_string(),
            },
        );
    }
    processes
}

fn copy_word_forward(
    row_count: usize,
    mut row_layout: impl FnMut(usize) -> Option<crate::terminal::vt::RetainedRowLayout>,
    mut at: (usize, usize),
) -> (usize, usize) {
    while at.0 < row_count {
        let Some(layout) = row_layout(at.0) else {
            at.0 += 1;
            at.1 = 0;
            continue;
        };
        let last = layout.last_column();
        while at.1 <= last && !layout.is_whitespace(at.1) {
            at.1 += 1;
        }
        while at.1 <= last && layout.is_whitespace(at.1) {
            at.1 += 1;
        }
        if at.1 <= last {
            return at;
        }
        at.0 += 1;
        at.1 = 0;
    }
    let last = row_count.saturating_sub(1);
    let column = row_layout(last).map_or(0, |layout| layout.last_column());
    (last, column)
}

/// Vim `E`: the last cell of the word under the cursor, or of the next word when
/// the cursor already sits on that cell.
///
/// Copy mode's whole word family is whitespace-delimited, with no `iskeyword`
/// notion: `w` is really vim's `W`, `B` is vim's `b`, and both `e` and `E` land
/// here. One rule for all three, so they always agree on where a word ends.
///
/// Row-local on purpose: a retained row is a physical terminal row, and `w`
/// already treats a row edge as a break, so the trailing scan never crosses one.
fn copy_word_end(
    row_count: usize,
    mut row_layout: impl FnMut(usize) -> Option<crate::terminal::vt::RetainedRowLayout>,
    at: (usize, usize),
) -> (usize, usize) {
    // Step off the current cell first, so pressing `e` again advances instead of
    // parking on the same word end.
    let mut cur = (at.0, at.1.saturating_add(1));
    while cur.0 < row_count {
        let Some(layout) = row_layout(cur.0) else {
            cur = (cur.0 + 1, 0);
            continue;
        };
        let last = layout.last_column();
        if cur.1 > last || layout.is_whitespace(cur.1) {
            if cur.1 >= last {
                cur = (cur.0 + 1, 0);
            } else {
                cur.1 += 1;
            }
            continue;
        }
        while cur.1 < last && !layout.is_whitespace(cur.1 + 1) {
            cur.1 += 1;
        }
        return cur;
    }
    let last = row_count.saturating_sub(1);
    (
        last,
        row_layout(last).map_or(0, |layout| layout.last_column()),
    )
}

fn copy_word_back(
    mut row_layout: impl FnMut(usize) -> Option<crate::terminal::vt::RetainedRowLayout>,
    mut at: (usize, usize),
) -> (usize, usize) {
    loop {
        let Some(layout) = row_layout(at.0) else {
            if at.0 == 0 {
                return (0, 0);
            }
            at.0 -= 1;
            at.1 = row_layout(at.0).map_or(0, |layout| layout.last_column().saturating_add(1));
            continue;
        };
        let mut col = at.1.min(layout.last_column().saturating_add(1));
        while col > 0 && layout.is_whitespace(col - 1) {
            col -= 1;
        }
        while col > 0 && !layout.is_whitespace(col - 1) {
            col -= 1;
        }
        if col > 0 || layout.has_text() {
            return (at.0, col.min(layout.last_column()));
        }
        if at.0 == 0 {
            return (0, 0);
        }
        at.0 -= 1;
        at.1 = row_layout(at.0).map_or(0, |layout| layout.last_column().saturating_add(1));
    }
}

/// Apply a copy-mode motion `count` times, stopping as soon as it stops moving.
/// A motion that has saturated at the edge of retained history must not keep
/// re-scanning the grid: every word step takes the engine lock the PTY reader
/// also needs, so `9999e` near the bottom has to cost one step, not 9999.
fn repeat_motion(
    count: usize,
    mut at: (usize, usize),
    mut step: impl FnMut((usize, usize)) -> (usize, usize),
) -> (usize, usize) {
    for _ in 0..count {
        let next = step(at);
        if next == at {
            break;
        }
        at = next;
    }
    at
}

fn finish_selected_text(mut out: String) -> Option<String> {
    let trimmed_len = out.trim_end_matches('\n').len();
    out.truncate(trimmed_len);
    (!out.trim().is_empty()).then_some(out)
}

/// A second left click within this of the first, on the same cell (±1), is a
/// double-click. Terminals emit no native double-click, so luvus times it.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
const COPY_HIGHLIGHT_DURATION: Duration = Duration::from_millis(1400);

/// A run of grid cells on one row: `(row, start_col, end_col)`, `end_col`
/// exclusive — the same shape as [`crate::links::Link::spans`].
type CellSpan = (u16, u16, u16);

/// Convert rendered native-view rows to the same cell-aligned representation
/// used by terminal token lookup. This runs only on a double-click, never on a
/// frame, and keeps wide and zero-width characters from shifting the clicked
/// cell away from its word.
fn align_plain_rows(rows: Vec<String>) -> crate::terminal::vt::AlignedRows {
    let mut aligned = crate::terminal::vt::AlignedRows::new(rows.len());
    for (row, line) in rows.into_iter().enumerate() {
        let mut column = 0u16;
        let mut base: Option<(char, usize, Vec<char>)> = None;
        let flush = |base: &mut Option<(char, usize, Vec<char>)>,
                     aligned: &mut crate::terminal::vt::AlignedRows,
                     column: &mut u16| {
            let Some((character, width, zero_width)) = base.take() else {
                return;
            };
            aligned.push_cell(
                row as u16,
                *column,
                character,
                (!zero_width.is_empty()).then_some(zero_width.as_slice()),
            );
            for offset in 1..width {
                aligned.push_cell(
                    row as u16,
                    column.saturating_add(offset as u16),
                    crate::terminal::vt::ALIGNED_WIDE_CELL,
                    None,
                );
            }
            *column = column.saturating_add(width as u16);
        };

        for character in line.chars() {
            let width = character.width().unwrap_or(0);
            if width == 0 {
                if let Some((_, _, zero_width)) = base.as_mut() {
                    zero_width.push(character);
                }
                continue;
            }
            flush(&mut base, &mut aligned, &mut column);
            base = Some((character, width, Vec::new()));
        }
        flush(&mut base, &mut aligned, &mut column);
    }
    aligned
}

/// The whitespace-delimited word covering grid cell (`col`, `row`), and the one
/// span it occupies. `None` on a whitespace or out-of-range cell. Wide-cell
/// continuation markers participate in the word boundary and are removed from
/// the copied text, so either cell of `你` selects the same complete word. Char
/// indices are the columns, matching how [`crate::links::link_at`] and the grid
/// renderer address cells.
fn word_at_grid(
    rows: &crate::terminal::vt::AlignedRows,
    col: u16,
    row: u16,
) -> Option<(String, Vec<CellSpan>)> {
    let line = rows.rows().get(row as usize)?;
    let chars: Vec<char> = line.chars().collect();
    let idx = col as usize;
    if idx >= chars.len() || chars[idx].is_whitespace() {
        return None;
    }
    let mut lo = idx;
    while lo > 0 && !chars[lo - 1].is_whitespace() {
        lo -= 1;
    }
    let mut hi = idx + 1;
    while hi < chars.len() && !chars[hi].is_whitespace() {
        hi += 1;
    }
    let mut text = String::new();
    for (offset, character) in chars[lo..hi].iter().copied().enumerate() {
        if character == crate::terminal::vt::ALIGNED_WIDE_CELL {
            continue;
        }
        text.push(character);
        text.extend(rows.zero_width_at(row, (lo + offset) as u16));
    }
    if text.is_empty() {
        return None;
    }
    Some((text, vec![(row, lo as u16, hi as u16)]))
}

/// The URL or path covering a grid cell, reconstructed from its original
/// graphemes. Link parsing remains deliberately ASCII-only for opening
/// untrusted terminal output, but copying must also keep Unicode path segments.
/// A searchable projection maps Unicode letters/digits and wide-cell
/// continuations to ASCII while retaining one character per physical cell;
/// the returned spans are then used to recover the exact displayed text.
fn copy_link_at_grid(
    rows: &crate::terminal::vt::AlignedRows,
    col: u16,
    row: u16,
) -> Option<(String, Vec<CellSpan>)> {
    let searchable: Vec<String> = rows
        .rows()
        .iter()
        .map(|line| {
            line.chars()
                .map(|character| {
                    if character == crate::terminal::vt::ALIGNED_WIDE_CELL
                        || (!character.is_ascii() && character.is_alphanumeric())
                    {
                        'x'
                    } else {
                        character
                    }
                })
                .collect()
        })
        .collect();
    let link = crate::links::link_at(&searchable, col, row)?;

    let mut text = String::new();
    for (span_row, start, end) in &link.spans {
        let line: Vec<char> = rows.rows().get(*span_row as usize)?.chars().collect();
        for column in *start..*end {
            let character = *line.get(column as usize)?;
            if character == crate::terminal::vt::ALIGNED_WIDE_CELL {
                continue;
            }
            text.push(character);
            text.extend(rows.zero_width_at(*span_row, column));
        }
    }
    (!text.is_empty()).then_some((text, link.spans))
}

impl App {
    pub(super) fn handle_api_request(&mut self, req: crate::ipc::api::ApiRequest) -> bool {
        if req.method == "terminal.backend.create" {
            self.start_backend_create(req);
            return true;
        }
        if req.method == "terminal.backend.capture" {
            self.start_backend_capture(req);
            return true;
        }
        if matches!(
            req.method.as_str(),
            "terminal.backend.wait_change" | "terminal.backend.wait_output"
        ) {
            self.start_backend_wait(req);
            return true;
        }
        if req.method == "search.query" {
            self.start_search_api(req);
            return true;
        }
        if req.method == "search.activate" {
            let response = self.handle_search_activate(&req);
            let _ = req.reply.send(response);
            return true;
        }
        if req.method == "task.merge" {
            return self.handle_task_merge_request(req);
        }
        let Some(req) = self.prepare_files_api(req) else {
            return true;
        };
        let Some(req) = self.prepare_diff_api(req) else {
            return true;
        };
        let before = self.resume_saves.len();
        let response = self.handle_api(&req);
        if self.resume_saves.len() > before {
            self.resume_saves[before].reply = Some(req);
            return true;
        }
        let pending = serde_json::from_str::<serde_json::Value>(&response)
            .ok()
            .and_then(|value| {
                value
                    .pointer("/error/message")
                    .and_then(|message| message.as_str())
                    .map(str::to_string)
            });
        if pending.as_deref() == Some(WORKTREE_REMOVE_PENDING) {
            let ownership = req
                .params
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(std::path::Path::new)
                .map(|path| self.capture_worktree_remove_ownership(path));
            let mut retry = req.clone();
            if let Some(params) = retry.params.as_object_mut() {
                // Removal is irreversible once the provider starts. The
                // optimistic precondition was checked before launch, which is
                // this mutation's linearization point; replay only applies the
                // already-completed result to server-owned state.
                params.remove("if_revision");
            }
            let parked = req.clone();
            let scheduled = self.schedule_pending_worktree_remove(move |app, result| {
                let response = match result {
                    Ok(()) => {
                        let response = app.handle_api(&retry);
                        let succeeded = serde_json::from_str::<serde_json::Value>(&response)
                            .ok()
                            .is_some_and(|value| value.get("error").is_none());
                        if succeeded {
                            if let Some(ownership) = ownership {
                                app.finish_explicit_worktree_remove(ownership);
                            }
                        }
                        response
                    }
                    Err(message) => json!({"id":parked.id,"error":{
                        "code":"git_error", "message":message
                    }})
                    .to_string(),
                };
                app.reply_after_automation_save(parked, response);
                true
            });
            if let Err(message) = scheduled {
                let _ = req.reply.send(
                    json!({"id":req.id,"error":{"code":"busy","message":message}}).to_string(),
                );
            }
            return true;
        }
        if pending.as_deref() == Some(WORKTREE_CREATE_PENDING) {
            let retry = req.clone();
            let parked = req.clone();
            let scheduled = self.schedule_pending_worktree(move |app, result| {
                let response = match result {
                    Ok(()) => {
                        let response = app.handle_api(&retry);
                        app.discard_ready_worktree();
                        response
                    }
                    Err(message) => json!({"id":parked.id,"error":{
                        "code":"git_error", "message":message
                    }})
                    .to_string(),
                };
                app.reply_after_automation_save(parked, response);
                true
            });
            if let Err(message) = scheduled {
                let _ = req.reply.send(
                    json!({"id":req.id,"error":{"code":"busy","message":message}}).to_string(),
                );
            }
            return true;
        }
        self.reply_after_automation_save(req, response);
        true
    }

    /// Park `task.merge` until its off-loop Git job returns. This preserves the
    /// ordinary one-request/one-response API while keeping repository work away
    /// from the single app owner.
    fn handle_task_merge_request(&mut self, mut req: crate::ipc::api::ApiRequest) -> bool {
        if self.workspaces.is_empty() {
            let _ = req.reply.send(
                json!({"id":req.id,"error":{"code":"no_session","message":"no active session"}})
                    .to_string(),
            );
            return true;
        }
        let expected_revision = req
            .params
            .as_object_mut()
            .and_then(|params| params.remove("if_revision"));
        if let Some(expected) = expected_revision {
            let actual = crate::ipc::api::current_sequence(&self.events);
            if expected.as_u64() != Some(actual) {
                let _ = req.reply.send(
                    json!({"id":req.id,"error":{"code":"revision_conflict",
                        "message":"socket state changed before this mutation",
                        "expected":expected,"actual":actual}})
                    .to_string(),
                );
                return true;
            }
        }
        let Some(id) = req
            .params
            .get("id")
            .and_then(|value| value.as_str())
            .filter(|id| !id.is_empty())
            .map(str::to_string)
        else {
            let _ = req.reply.send(
                json!({"id":req.id,"error":{"code":"invalid_request","message":"id is required"}})
                    .to_string(),
            );
            return true;
        };
        let error_reply = req.reply.clone();
        let request_id = req.id.clone();
        if let Err((code, message)) = self.start_task_merge(&id, Some((req.id, req.reply))) {
            let _ = error_reply
                .send(json!({"id":request_id,"error":{"code":code,"message":message}}).to_string());
        }
        true
    }

    fn handle_theme_reloaded(
        &mut self,
        id: String,
        registry: crate::theme::ThemeRegistry,
        reply: std::sync::mpsc::Sender<String>,
    ) -> bool {
        let count = registry.entries().len();
        let problems = registry.problems().to_vec();
        let selected = self.replace_theme_registry(registry);
        let _ = reply.send(
            json!({"id": id, "result": {
                "type": "themes_reloaded",
                "count": count,
                "selected_available": selected,
                "problems": problems,
            }})
            .to_string(),
        );
        true
    }

    /// Apply one display-client input with a transient source identity. This
    /// keeps Kitty press/release ownership independent across simultaneously
    /// active clients without changing the public IPC event shape.
    pub(crate) fn handle_client_event(&mut self, client_id: u64, ev: AppEvent) -> bool {
        let previous = self.input_client_id.replace(client_id);
        let changed = self.handle_event(ev);
        self.input_client_id = previous;
        changed
    }

    /// Forget one client's held keys. Pane-owned keys receive a synthetic
    /// Release built from their original Press, because the host will never
    /// deliver the real one after detach, disconnect, or surface suspension.
    pub(crate) fn release_client_key_presses(&mut self, client_id: u64) {
        self.ui_repeat_leases
            .retain(|identity, _| identity.0 != Some(client_id));
        let releases = self
            .forwarded_key_presses
            .iter()
            .filter_map(|(identity, held)| {
                (identity.0 == Some(client_id)).then_some((*identity, *held))
            })
            .collect::<Vec<_>>();
        let previous = self.input_client_id.replace(client_id);
        for (identity, held) in releases {
            self.forwarded_key_presses.remove(&identity);
            self.release_forwarded_key_press(held);
        }
        self.input_client_id = previous;
    }

    /// Release keys held by clients the server no longer tracks. Called once
    /// per server loop pass; with no held keys this is an empty-map check.
    pub(crate) fn release_absent_client_key_presses(&mut self, registered: impl Fn(u64) -> bool) {
        let absent = |identity: &(Option<u64>, KeyCode, bool)| {
            identity.0.is_some_and(|client| !registered(client))
        };
        if !self.forwarded_key_presses.keys().any(absent)
            && !self.ui_repeat_leases.keys().any(absent)
        {
            return;
        }
        let mut clients = self
            .forwarded_key_presses
            .keys()
            .chain(self.ui_repeat_leases.keys())
            .filter(|identity| absent(identity))
            .filter_map(|identity| identity.0)
            .collect::<Vec<_>>();
        clients.sort_unstable();
        clients.dedup();
        for client in clients {
            self.release_client_key_presses(client);
        }
    }

    pub(crate) fn apply_program_status(
        &mut self,
        id: PaneId,
        store: crate::terminal::program_status::ProgramStatusStore,
    ) -> bool {
        let Some(status) = self.status.get_mut(&id) else {
            return false;
        };
        let presentation_changed = status.sync_program_status(store, &self.manifests);
        self.detection_dirty.insert(id);
        presentation_changed
    }

    pub(crate) fn sync_program_status(
        &mut self,
        id: PaneId,
        store: crate::terminal::program_status::ProgramStatusStore,
    ) -> bool {
        let presentation_changed = self.apply_program_status(id, store);
        if presentation_changed {
            self.publish_agent_session_title_if_changed(id);
        }
        presentation_changed
    }

    /// Apply one output wake. The server uses the same snapshot to classify
    /// sidebar damage, so it never consumes a second title change in this wake.
    pub(crate) fn handle_pty_data(&mut self, id: PaneId) -> ConsistentTitleSync {
        if let Some(search) = self.pane_search.as_mut().filter(|search| search.pane == id) {
            search.invalidate_matches();
        }
        // The reader's coalescing flag is deliberately NOT cleared here
        // — it re-arms on the frame/detect cadence (`rearm_pty_notify`),
        // so a saturated pane wakes the loop at the render rate, not
        // once per PTY read.
        if let Some(s) = self.status.get_mut(&id) {
            s.last_activity = Instant::now();
        }
        if let Some(pane) = self.panes.get(&id) {
            let _ = pane.take_resume_pending();
            if let Some(text) = pane.take_pending_clipboard() {
                self.pending_clipboard = Some(text);
            }
        }
        let sync = self.sync_consistent_program_title(id);
        // Every output path, including the server's direct one, collects
        // OSC 7577 reports after the status they may depend on.
        self.collect_program_resume(id);
        // The PTY grid has already advanced by the time this event is
        // delivered. A path resolved under the pointer before that
        // output is no longer authoritative, even when the replacement
        // happens to occupy the same screen cells. Require another
        // deliberate mouse move to resolve the new contents.
        if self
            .hover_link
            .as_ref()
            .is_some_and(|hover| hover.pane == id)
        {
            self.hover_link = None;
            self.link_scan_at = None;
            // Retained PTY patching only repaints the engine's damaged
            // rows. The hover may span other rows, so repair the whole
            // client projection once to remove every OSC 8 target and
            // underline that belonged to the old path.
            self.force_redraw = true;
        }
        self.detection_dirty.insert(id);
        if self.panes.contains_key(&id) {
            self.runtime_cwd_dirty_panes.insert(id);
        }
        self.runtime_proc_dirty = true;
        self.request_program_status_cleanup_scan(id);
        // A parked `wait.output` for this pane just got new output to
        // test against — resolve it on the same wake (docs/81).
        self.check_output_waits(id);
        self.backend_output_changed(id);
        sync
    }

    /// Apply an event; returns whether it changed the rendered UI (→ the loop
    /// should redraw). Input forwarded to a pane returns `false` — the screen only
    /// changes when the pane echoes (a separate `PtyData` event), so we don't waste
    /// a full render per keystroke.
    pub fn handle_event(&mut self, ev: AppEvent) -> bool {
        // Theme removal starts in Settings but performs bounded filesystem work
        // off-loop. Apply its completed registry before the empty-workspace guard
        // so the single writer always observes the result.
        let ev = match ev {
            AppEvent::LocalClipboardSucceeded => {
                self.show_toast(self.catalog.copied);
                return true;
            }
            AppEvent::ProgramStatusChanged(id) => {
                let sync = self.sync_consistent_program_title(id);
                self.request_program_status_cleanup_scan(id);
                // This wake is queued before PtyData and consumes the OSC title
                // generation. An unchanged report gives detection nothing to
                // repaint, and hidden output does not redraw the sidebar, so a
                // real title change has to request the frame itself. A repeated
                // report whose displayed title is unchanged stays render-free.
                return self.config.layout.agent_title && sync.displayed_title_changed;
            }
            AppEvent::IoCompleted(completion) => {
                let changed = completion.apply(self);
                self.retry_program_resume();
                return changed;
            }
            AppEvent::BackendCreateReady {
                id,
                reply,
                pane_id,
                cwd,
                branch,
                worktree,
                commit,
                result,
            } => {
                self.finish_backend_create(
                    id, reply, pane_id, cwd, branch, worktree, commit, result,
                );
                return true;
            }
            AppEvent::BackendCreatePreflight {
                cwd,
                placement,
                reply,
            } => {
                let _ = reply.send(self.backend_create_preflight(&cwd, &placement));
                return false;
            }
            AppEvent::PtyReady {
                id,
                cwd,
                launched_command,
                used_fallback,
            } => {
                if let Some(pane) = self.panes.get_mut(&id) {
                    pane.cwd = cwd;
                    self.pane_own_cwds.remove(&id);
                    if used_fallback {
                        if let Some(command) = launched_command.as_ref() {
                            pane.command.clone_from(command);
                        }
                    }
                }
                if used_fallback {
                    if let Some(command) = launched_command {
                        if let Some(status) = self.status.get_mut(&id) {
                            status.agent = command;
                        }
                    }
                    let cleanup = self
                        .panes
                        .get(&id)
                        .and_then(|pane| pane.resume().lock().ok())
                        .map(|mut resume| resume.discard_failed_restore())
                        .unwrap_or_default();
                    crate::terminal::program_resume::remove_resume_paths(&cleanup);
                    if let Some(text) = self.pending_native_resume.remove(&id) {
                        if let Some(pane) = self.panes.get(&id) {
                            pane.send(text.as_bytes());
                        }
                    }
                    self.session_dirty = true;
                } else if let Some(pane) = self.panes.get(&id) {
                    self.pending_native_resume.remove(&id);
                    let root = pane.child_pid.load(std::sync::atomic::Ordering::SeqCst);
                    let root_start = pane
                        .terminal_runtime()
                        .and_then(|runtime| runtime.start_marker);
                    if let Some(root_start) = root_start {
                        let cleanup = pane
                            .resume()
                            .lock()
                            .map(|mut resume| resume.adopt_spawned_root(root, &root_start, false))
                            .unwrap_or_default();
                        crate::terminal::program_resume::remove_resume_paths(&cleanup);
                    }
                }
                self.collect_program_resume(id);
                self.runtime_cwd_dirty = true;
                self.runtime_proc_dirty = true;
                self.register_backend_terminal(id);
                self.reconcile_durable_active_targets(Some(id));
                if self.durable_target_requires_readiness_scan(id) {
                    self.request_proc_scan_if_stale(id);
                }
                crate::logging::event(
                    crate::logging::EventKind::PaneOpen,
                    &[
                        crate::logging::Field::PaneId(u64::from(id.0)),
                        crate::logging::Field::SpawnKind(crate::logging::SpawnKind::Deferred),
                    ],
                );
                return true;
            }
            AppEvent::BackendObserve { params, reply } => {
                let _ = reply.send(self.prepare_backend_observe(&params));
                return false;
            }
            // Reached only without a server loop: this process is the native
            // client, and it owns terminal geometry.
            AppEvent::BackendViewport { params, reply } => {
                let _ = reply.send(self.backend_set_viewport(&params, true));
                return false;
            }
            AppEvent::ThemeUninstalled { id, result } => {
                self.finish_theme_uninstall(id, result);
                return true;
            }
            AppEvent::ConfigReloaded { id, config, reply } => {
                if self.config_save_pending() {
                    self.defer_config_reload(id, reply);
                    return false;
                }
                let response = match self.apply_socket_config(*config, None) {
                    Ok(()) => {
                        json!({"id":id,"result":{"type":"config_reloaded","config":self.config}})
                    }
                    Err((code, message)) => {
                        json!({"id":id,"error":{"code":code,"message":message}})
                    }
                };
                let _ = reply.send(response.to_string());
                return true;
            }
            AppEvent::ManifestsReloaded {
                id,
                manifests,
                reply,
            } => {
                self.apply_socket_manifests(manifests);
                crate::logging::event(
                    crate::logging::EventKind::ManifestReload,
                    &[crate::logging::Field::Outcome(crate::logging::Outcome::Ok)],
                );
                let _ = reply.send(
                    json!({"id":id,"result":{
                        "type":"agent_manifests_reloaded","rules":self.manifests.rule_count()
                    }})
                    .to_string(),
                );
                return true;
            }
            AppEvent::SearchFilesIndexed { instance, catalogs } => {
                return self.apply_search_files(instance, catalogs);
            }
            AppEvent::SearchResults {
                instance,
                generation,
                matches,
                total,
                capped,
            } => {
                return self.apply_search_results(instance, generation, matches, total, capped);
            }
            AppEvent::SearchFederatedResults {
                instance,
                generation,
                matches,
                total,
                partial,
            } => {
                return self
                    .apply_search_federated_results(instance, generation, matches, total, partial);
            }
            AppEvent::SearchHandoffReady { session, result } => {
                match result {
                    Ok(()) => self.pending_session_switch = Some(session),
                    Err(error) => {
                        log_worker_failed(crate::logging::Worker::Search, "handoff");
                        self.show_toast(format!("session switch failed: {error}"));
                    }
                }
                return true;
            }
            AppEvent::NamedSessionsLoaded { generation, result } => {
                self.apply_named_sessions_loaded(generation, result);
                return true;
            }
            AppEvent::NamedSessionPrepared {
                generation,
                name,
                result,
            } => {
                self.apply_named_session_prepared(generation, name, result);
                return true;
            }
            AppEvent::NamedSessionStopped {
                generation,
                name,
                result,
            } => {
                self.apply_named_session_stopped(generation, name, result);
                return true;
            }
            AppEvent::NamedSessionDeleted {
                generation,
                name,
                result,
            } => {
                self.apply_named_session_deleted(generation, name, result);
                return true;
            }
            // Quality gates belong to the server-owned task ledger rather than
            // workspace geometry. Always settle the exact run, including while
            // the server has no workspace after a failed replacement spawn.
            AppEvent::TaskGateFinished {
                task,
                generation,
                attempt,
                code,
                out,
            } => {
                self.task_gate_finished(
                    &task,
                    crate::app::TaskGateRun {
                        generation,
                        attempt,
                    },
                    code,
                    out,
                );
                return true;
            }
            AppEvent::DiffProgressSaved { result } => {
                self.diff.progress_save_worker.take();
                self.diff.progress_save_inflight = false;
                self.schedule_diff_progress_save();
                if let Err(error) = result {
                    log_worker_failed(crate::logging::Worker::Diff, "progress_save");
                    self.show_toast(format!("review progress not saved: {error}"));
                }
                return true;
            }
            AppEvent::HostTerminalColors(colors) => {
                return self.apply_terminal_colors(&colors);
            }
            other => other,
        };
        // Control-API requests and parked `wait.output` replies must be answered
        // even if restore or shell startup left no workspace. Normal close paths
        // immediately create a neutral home terminal; this guard keeps the
        // exceptional recovery path from dropping replies or indexing a layout.
        if self.workspaces.is_empty() {
            match ev {
                AppEvent::ThemeReloaded {
                    id,
                    registry,
                    reply,
                } => return self.handle_theme_reloaded(id, registry, reply),
                AppEvent::Api(req) => {
                    if req.method == "terminal.backend.create" {
                        self.start_backend_create(req);
                        return true;
                    }
                    if req.method == "terminal.backend.capture" {
                        self.start_backend_capture(req);
                        return true;
                    }
                    if matches!(
                        req.method.as_str(),
                        "terminal.backend.wait_change" | "terminal.backend.wait_output"
                    ) {
                        self.start_backend_wait(req);
                        return true;
                    }
                    if req.method == "search.query" {
                        self.start_search_api(req);
                        return true;
                    }
                    if req.method == "search.activate" {
                        let response = self.handle_search_activate(&req);
                        let _ = req.reply.send(response);
                        return true;
                    }
                    let resp = self.handle_api(&req);
                    self.reply_after_automation_save(req, resp);
                    return true;
                }
                AppEvent::WaitOutput { id, reply, .. } => {
                    let _ = reply.send(
                        json!({ "id": id, "error": {
                            "code": "no_session", "message": "no active session"
                        }})
                        .to_string(),
                    );
                    return true;
                }
                AppEvent::AgentWait { id, reply, .. } => {
                    let _ = reply.send(
                        json!({ "id": id, "error": {
                            "code": "no_session", "message": "no active session"
                        }})
                        .to_string(),
                    );
                    return true;
                }
                AppEvent::AgentStart { id, reply, .. }
                | AppEvent::AgentPrompt { id, reply, .. } => {
                    let _ = reply.send(
                        json!({ "id": id, "error": {
                            "code": "no_session", "message": "no active session"
                        }})
                        .to_string(),
                    );
                    return true;
                }
                // Integration belongs to the server-owned task ledger, not a
                // workspace. Settle it even if replacement-pane startup left
                // the server temporarily without a workspace.
                AppEvent::TaskMergeFinished {
                    task,
                    branch,
                    previous,
                    integration_branch,
                    result,
                    reply,
                } => {
                    self.task_merge_finished(
                        task,
                        branch,
                        previous,
                        integration_branch,
                        result,
                        reply,
                    );
                    return true;
                }
                // A worker may finish after the previous workspace closes while
                // replacement shell startup fails. Drop its stale result, but
                // release the guard so CWD tracking can recover later.
                AppEvent::CwdScanned { .. } => {
                    self.cwd_scan_inflight = false;
                    return false;
                }
                // Late pane and worker events may arrive after the final project
                // closes. If replacement startup failed, ignore them rather than
                // indexing a layout that does not exist.
                _ => return false,
            }
        }
        match ev {
            AppEvent::Key(k) => self.handle_key(k),
            AppEvent::Mouse(m) => {
                // Pointer interaction may close and reopen the same kind of UI
                // receiver without a key dispatch observing the transition.
                // Held UI keys stop repeating; their Releases still pair.
                if !matches!(m.kind, ratatui::crossterm::event::MouseEventKind::Moved) {
                    self.suppress_ui_repeats();
                }
                self.handle_mouse(m)
            }
            AppEvent::Paste(s) => {
                // Modal input has the same precedence for paste as for keys.
                // In particular, a global search opened over a native view must
                // not append to that view's retained local-search query.
                if self.paste_into_modal(&s) {
                    return true;
                }
                if self
                    .copy_mode
                    .is_some_and(|copy| copy.pane != self.layout().focus)
                {
                    self.cancel_pane_search();
                    self.cancel_copy_mode();
                }
                self.cancel_orphaned_pane_search();
                if self.commander_paste(&s) {
                    return true;
                }
                // Inline pane search owns pasted query text just like typed text;
                // it must never reach the PTY underneath.
                if let Some(search) = self.pane_search.as_mut() {
                    if search.editing {
                        search.extend_text(&s);
                    }
                    return true;
                }
                let focused_view = self
                    .workspaces
                    .get(self.active_ws)
                    .and_then(|workspace| workspace.tabs.get(workspace.active_tab))
                    .map(|tab| tab.layout.focus);
                if let Some(view) = focused_view.and_then(|pane| self.views.get_mut(&pane)) {
                    let search = match view {
                        ViewKind::File(view) => view.search.as_mut(),
                        ViewKind::Preview(view) => view.search.as_mut(),
                        ViewKind::Diff(view) => view.search.as_mut(),
                    };
                    if let Some(search) = search {
                        if search.editing {
                            search.extend_text(&s);
                        }
                        return true;
                    }
                }
                // Copy mode owns input just like scroll mode: never leak a
                // pasted command into the pane while the user is selecting.
                if self.copy_mode.is_some() {
                    return true;
                }
                if self.commander.is_some() && !self.commander_accepts_input() {
                    return true; // a non-text overlay owns input; do not paste behind it
                }
                // Otherwise it goes to the focused pane.
                self.paste_into_focused_pane(&s);
                false // goes to the pane; its echo (PtyData) renders it
            }
            AppEvent::PasteImage(path) => {
                if self.commander_image_paste(&path) {
                    return true;
                }
                // Image paths are terminal input, never modal text. Restrict
                // delivery to the same normal focused-pane state that accepts
                // ordinary typing so an image cannot leak through an overlay,
                // native view, dashboard, or navigation mode.
                if !self.focused_pane_accepts_image_paste() {
                    crate::clipboard_image::discard_staged_png(&path);
                    return false;
                }
                self.paste_into_focused_pane(&path.to_string_lossy());
                false // the pane's echo is the event that changes the frame
            }
            AppEvent::Resize => {
                // A resize (or a same-size resize event a terminal emits on a
                // move/expose) may have damaged the screen — force a full repaint.
                self.force_redraw = true;
                if let Some((width, height)) = crate::platform::terminal_cell_pixels() {
                    self.set_client_cell_pixels(width, height);
                }
                true
            }
            AppEvent::PtyInputRejected(id) => {
                crate::logging::event(
                    crate::logging::EventKind::PtyInputRejected,
                    &[crate::logging::Field::PaneId(u64::from(id.0))],
                );
                if let Some(pane) = self.panes.get(&id) {
                    pane.acknowledge_input_rejection();
                    self.show_toast(format!(
                        "pane {} input queue full: input rejected; wait for the child to read",
                        id.0
                    ));
                }
                true
            }
            AppEvent::PtyData(id) => {
                self.handle_pty_data(id);
                true // the pane's screen advanced
            }
            AppEvent::PtyExit(id) => {
                // Spawn failures have no child status or readable PTY.
                self.note_pty_exit(id, true, Some(Default::default()))
            }
            AppEvent::PtyIoClosed(id) => self.note_pty_exit(id, true, None),
            AppEvent::PtyReaped(id, status) => self.note_pty_exit(id, false, Some(status)),
            // Control-API requests arrive on the event channel so the loop wakes
            // for them immediately (docs/81). Answer inline: like the old
            // server-side drain, an answered request counts as activity.
            AppEvent::Api(req) => self.handle_api_request(req),
            AppEvent::ThemeReloaded {
                id,
                registry,
                reply,
            } => self.handle_theme_reloaded(id, registry, reply),
            // A `wait.output` connection parks its reply here and blocks until
            // the pane's output matches (docs/81) — no polling on either side.
            AppEvent::WaitOutput {
                id: request_id,
                pane,
                needle,
                reply,
                timeout,
                cancelled,
            } => {
                let params = json!({ "pane": pane });
                match self.resolve_pane(&params) {
                    Ok(Some(id)) => {
                        self.register_output_wait(
                            id, request_id, needle, reply, timeout, cancelled,
                        );
                    }
                    Ok(None) => {
                        let _ = reply.send(
                            json!({ "id": request_id, "error": {
                                "code": "not_found", "message": "pane not found"
                            }})
                            .to_string(),
                        );
                    }
                    Err((code, message)) => {
                        let _ = reply.send(
                            json!({ "id": request_id, "error": {
                                "code": code, "message": message
                            }})
                            .to_string(),
                        );
                    }
                }
                true
            }
            AppEvent::AgentWait {
                id: request_id,
                pane,
                states,
                reply,
                timeout,
                cancelled,
            } => {
                let params = json!({"pane":pane});
                let parsed_states: Option<Vec<_>> = (!states.is_empty())
                    .then(|| {
                        states
                            .iter()
                            .map(|state| crate::app::dispatch::parse_agent_wait_state(state))
                            .collect()
                    })
                    .flatten();
                match (self.resolve_pane(&params), parsed_states) {
                    (Ok(Some(id)), Some(states)) => {
                        self.register_agent_wait(id, request_id, states, reply, timeout, cancelled);
                    }
                    (Ok(None), _) => {
                        let _ = reply.send(
                            json!({"id":request_id,"error":{"code":"not_found","message":"pane not found"}})
                                .to_string(),
                        );
                    }
                    (Ok(Some(_)), None) => {
                        let _ = reply.send(
                            json!({"id":request_id,"error":{"code":"invalid_request","message":"statuses must be a non-empty set of idle, working, blocked, or done"}})
                                .to_string(),
                        );
                    }
                    (Err((code, message)), _) => {
                        let _ = reply.send(
                            json!({"id":request_id,"error":{"code":code,"message":message}})
                                .to_string(),
                        );
                    }
                }
                true
            }
            AppEvent::AgentStart {
                id,
                params,
                reply,
                cancelled,
            } => {
                self.start_agent_launch(id, params, reply, cancelled);
                true
            }
            AppEvent::AgentPrompt {
                id,
                params,
                reply,
                cancelled,
            } => {
                self.start_agent_prompt(id, params, reply, cancelled);
                true
            }
            AppEvent::ModuleCommandFinished {
                log_id,
                code,
                out,
                err,
            } => {
                if code != Some(0) {
                    log_worker_failed(crate::logging::Worker::Module, "exit");
                }
                self.module_command_finished(log_id, code, out, err);
                true
            }
            // Repaint only when the visible sidebar list actually changed —
            // most 4s scans find nothing new.
            AppEvent::SessionsScanned(found) => self.apply_scanned_sessions(found),
            // Process-table churn is only a cache update, but a confirmed agent
            // exit changes the visible sidebar immediately. `apply_proc_scan`
            // distinguishes those cases so the common scan stays render-free.
            AppEvent::ProcScanned(found) => {
                let scan_succeeded = found.commands.is_some();
                self.apply_resume_liveness(found.resume, found.foreground);
                self.proc_child_started = found.child_started;
                let changed = self.apply_proc_scan(found.commands);
                if scan_succeeded {
                    changed | self.reconcile_durable_active_targets(None)
                } else {
                    changed
                }
            }
            AppEvent::CwdScanned { panes, branches } => self.apply_cwd_scan(panes, branches),
            // Mission Control usage (docs/54, MC-2): replace a fleet scan or
            // merge only the keys covered by a workspace scan. Repaint so a
            // visible mission tab updates.
            AppEvent::UsageScanned {
                request,
                scanned,
                mut usage,
                mut mtimes,
                report_owned,
            } => {
                if request.id != 0 && self.mission_usage_inflight.as_ref() != Some(&request) {
                    return false;
                }
                self.mission_usage_inflight = None;
                if request.id != 0 {
                    self.mission_usage_completed_id = request.id;
                    self.mission_usage_completed_at = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .ok()
                        .map(|elapsed| elapsed.as_secs());
                }
                self.prune_reported_usage();
                let excluded = report_owned
                    .into_iter()
                    .chain(self.reported_usage.keys().cloned())
                    .collect::<std::collections::HashSet<_>>();
                usage.retain(|key, _| !excluded.contains(key));
                mtimes.retain(|key, _| !excluded.contains(key));
                if request.scope == crate::mission::MissionScope::All {
                    self.mission_usage_attempted = scanned.iter().cloned().collect();
                    let mut next = usage;
                    for key in self.reported_usage.keys() {
                        if let Some(value) = self.agent_usage.get(key) {
                            next.insert(key.clone(), value.clone());
                        }
                    }
                    self.agent_usage = next;
                    self.usage_mtimes = mtimes;
                } else {
                    self.mission_usage_attempted.extend(scanned.iter().cloned());
                    for key in scanned {
                        if !self.reported_usage.contains_key(&key) {
                            self.agent_usage.remove(&key);
                        }
                        self.usage_mtimes.remove(&key);
                    }
                    self.agent_usage.extend(
                        usage
                            .into_iter()
                            .filter(|(key, _)| !self.reported_usage.contains_key(key)),
                    );
                    self.usage_mtimes.extend(mtimes);
                }
                // Drop identities no longer represented by a live or resumable
                // row; historical refreshes must not grow this cache forever.
                let current = self.mission_usage_targets_for(crate::mission::MissionScope::All, 0);
                self.mission_usage_attempted
                    .retain(|key| current.contains_key(key));

                // Rates need two complete, comparable samples for the same
                // scope and priced session set. A partial workspace refresh or
                // an unavailable row must not produce a fabricated burn rate.
                let workspace = self.mission_usage_workspace(&request);
                let rows = self.build_mission_rows_for(request.scope, workspace);
                let complete = !rows.is_empty()
                    && rows
                        .iter()
                        .all(|row| row.usage.as_ref().and_then(|usage| usage.cost).is_some());
                let usage = self
                    .mission_usage_targets_for(request.scope, workspace)
                    .into_keys()
                    .filter_map(|key| {
                        let entry = self.agent_usage.get(&key)?;
                        // Copilot's native reader sums costs by model. Other
                        // readers, integration reports, and pricing overrides
                        // may reprice earlier tokens when the model changes.
                        let cost_additive_across_models = key.agent == "copilot"
                            && !self.reported_usage.contains_key(&key)
                            && self.config.mission_pricing.is_empty();
                        Some((
                            key,
                            crate::mission::MissionBurnPoint {
                                model: entry.model.clone(),
                                cost_additive_across_models,
                                tokens_in: entry.tokens_in,
                                tokens_out: entry.tokens_out,
                                cache: entry.cache,
                                cost: entry.cost?,
                            },
                        ))
                    })
                    .collect::<HashMap<_, _>>();
                let total: f64 = usage.values().map(|entry| entry.cost).sum();
                let now = std::time::Instant::now();
                let sample = complete.then_some(crate::mission::MissionBurnSample {
                    scope: request.scope,
                    workspace_id: request.workspace_id,
                    usage,
                    total,
                    at: now,
                });
                self.mission_burn = self
                    .mission_last_cost
                    .as_ref()
                    .zip(sample.as_ref())
                    .and_then(|(previous, current)| previous.rate_to(current));
                self.mission_last_cost = sample;
                self.active_is_mission()
            }
            AppEvent::FileFilterResults {
                instance,
                generation,
                rows,
                partial,
            } => {
                if let Some(filter) = self
                    .file_tree
                    .filter
                    .as_mut()
                    .filter(|f| f.instance == instance && f.generation == generation)
                {
                    let selected = filter.selected_path.clone();
                    filter.rows = rows;
                    if let Some(selected) = selected {
                        if let Some(index) = filter.rows.iter().position(|row| row.path == selected)
                        {
                            self.file_tree.cursor = index;
                            filter.activation_blocked = false;
                        } else {
                            filter.activation_blocked = true;
                        }
                    } else {
                        self.file_tree.cursor = 0;
                        filter.selected_path = filter.rows.first().map(|row| row.path.clone());
                        filter.activation_blocked = filter.selected_path.is_none();
                    }
                    filter.partial = partial;
                    filter.loading = false;
                    true
                } else {
                    false
                }
            }
            AppEvent::DirRead { path, entries } => {
                match entries {
                    Some(entries) => self.file_tree.apply_dir(path.clone(), entries),
                    None => self.file_tree.apply_dir_failed(path.clone()),
                }
                self.follow_located_file();
                self.finish_pending_files_api(&path);
                true
            }
            AppEvent::DiffStatus {
                token,
                visible_root,
                result,
            } => {
                let changed = self.apply_diff_status(token, visible_root, result);
                self.finish_pending_diff_api();
                changed
            }
            AppEvent::RepoChanged => self.on_repo_changed(),
            AppEvent::DiffLoaded { id, token, result } => {
                if result.is_err() {
                    log_worker_failed(crate::logging::Worker::Diff, "load");
                }
                self.apply_diff_loaded(id, token, result)
            }
            AppEvent::DiffNotesLoaded {
                review_id,
                generation,
                result,
            } => {
                if result.is_err() {
                    log_worker_failed(crate::logging::Worker::Diff, "notes");
                }
                self.apply_diff_notes_loaded(review_id, generation, result)
            }
            AppEvent::DiffNoteSaved { note, result } => {
                if result.is_err() {
                    log_worker_failed(crate::logging::Worker::Diff, "note_save");
                }
                self.apply_diff_note_saved(note, result)
            }
            AppEvent::DiffNoteRemoved { id, result } => {
                if result.is_err() {
                    log_worker_failed(crate::logging::Worker::Diff, "note_remove");
                }
                self.apply_diff_note_removed(id, result)
            }
            AppEvent::FileChanges {
                id,
                path,
                token,
                changes,
            } => {
                match self.views.get_mut(&id) {
                    // Markers from a superseded read would tint the wrong lines
                    // — and they are the later half of their worker, so they are
                    // the likelier half to arrive stale.
                    Some(crate::app::ViewKind::File(v))
                        if v.read_token == token && v.path == path =>
                    {
                        v.changes = changes;
                        true
                    }
                    // The leaf closed, became a diff, or has asked for a newer
                    // read since: drop it.
                    _ => false,
                }
            }
            AppEvent::FileRead {
                id,
                path,
                token,
                load,
            } => {
                match self.views.get_mut(&id) {
                    // Only the newest read the leaf asked for may apply. One
                    // preview browsing A → B → A finishes those reads in any
                    // order, and the first A read landing last would quietly
                    // restore contents from before the file changed.
                    Some(crate::app::ViewKind::File(v))
                        if v.read_token == token && v.path == path =>
                    {
                        v.apply(load);
                        true
                    }
                    // The leaf closed, became a diff, or has asked for a newer
                    // read since: drop it.
                    _ => false,
                }
            }
            AppEvent::PreviewRead {
                id,
                path,
                kind,
                token,
                load,
            } => self.apply_preview_read(id, path, kind, token, load),
            AppEvent::PreviewLayout {
                id,
                path,
                kind,
                token,
                key,
                layout,
            } => self.apply_preview_layout(id, path, kind, token, key, layout),
            AppEvent::GitData { view, payload } => {
                self.git_data(view, payload);
                true
            }
            AppEvent::TaskGateFinished { .. } | AppEvent::DiffProgressSaved { .. } => {
                unreachable!("ledger completions are handled before workspace routing")
            }
            AppEvent::TaskMergeFinished {
                task,
                branch,
                previous,
                integration_branch,
                result,
                reply,
            } => {
                self.task_merge_finished(task, branch, previous, integration_branch, result, reply);
                true
            }
            AppEvent::UpdateAvailable(version) => {
                let changed = self.update_available.as_deref() != Some(version.as_str());
                self.update_available = Some(version);
                changed // repaint to show the dot only if it's news
            }
            // The asked-for check always answers, including "nothing new", since a
            // button that can silently do nothing reads as broken.
            AppEvent::UpdateChecked(outcome) => {
                match outcome {
                    crate::update::CheckOutcome::Newer(v) => {
                        let msg = format!("{} v{v}", self.catalog.update_available);
                        self.update_available = Some(v);
                        self.show_toast(msg);
                    }
                    crate::update::CheckOutcome::Current => {
                        self.show_toast(self.catalog.update_current)
                    }
                    crate::update::CheckOutcome::Failed => {
                        self.show_toast(self.catalog.update_failed)
                    }
                }
                true
            }
            // Handled before the empty-workspace guard, or by the server loop.
            AppEvent::HostTerminalColors(_)
            | AppEvent::ClientConnected { .. }
            | AppEvent::ClientTerminalColors { .. }
            | AppEvent::ClientDetach { .. }
            | AppEvent::ClientSurfaceInterest { .. }
            | AppEvent::ClientPrepareSurface { .. }
            | AppEvent::ClientShellDockLayout { .. }
            | AppEvent::ClientShellSidebars { .. }
            | AppEvent::ClientShellWorkspaceFocus { .. }
            | AppEvent::ClientShellWorkspaceMenu { .. }
            | AppEvent::ClientOpenWorkspacePicker { .. }
            | AppEvent::ClientCellPixels { .. }
            | AppEvent::ClientHostGraphics { .. }
            | AppEvent::ClientInput { .. }
            | AppEvent::ClientClipboardSucceeded { .. }
            | AppEvent::Shutdown => false,
            // Consumed by the pre-dispatch worker-result branch above.
            AppEvent::IoCompleted(_)
            | AppEvent::ProgramStatusChanged(_)
            | AppEvent::ThemeUninstalled { .. }
            | AppEvent::ConfigReloaded { .. }
            | AppEvent::ManifestsReloaded { .. }
            | AppEvent::BackendCreateReady { .. }
            | AppEvent::BackendCreatePreflight { .. }
            | AppEvent::BackendObserve { .. }
            | AppEvent::BackendViewport { .. }
            | AppEvent::PtyReady { .. }
            | AppEvent::SearchFilesIndexed { .. }
            | AppEvent::SearchResults { .. }
            | AppEvent::SearchFederatedResults { .. }
            | AppEvent::SearchHandoffReady { .. } => unreachable!(),
            AppEvent::LocalClipboardSucceeded => unreachable!(),
            AppEvent::NamedSessionsLoaded { .. }
            | AppEvent::NamedSessionPrepared { .. }
            | AppEvent::NamedSessionStopped { .. }
            | AppEvent::NamedSessionDeleted { .. } => {
                unreachable!()
            }
        }
    }

    /// The key a click maps to on an open text-input modal's footer: `⏎` on the
    /// commit button, `Esc` on cancel, `None` anywhere else. Lets the mouse drive
    /// the same commit/cancel path as the keyboard.
    fn modal_button_key(
        &self,
        m: &ratatui::crossterm::event::MouseEvent,
    ) -> Option<ratatui::crossterm::event::KeyEvent> {
        use ratatui::crossterm::event::{
            KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind,
        };
        if let MouseEventKind::Down(MouseButton::Left) = m.kind {
            let (c, r) = (m.column, m.row);
            let on = |rect: Option<Rect>| {
                rect.is_some_and(|x| c >= x.x && c < x.right() && r >= x.y && r < x.bottom())
            };
            if on(self.active_frame.modal_commit_rect) {
                return Some(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            }
            if on(self.active_frame.modal_cancel_rect) {
                return Some(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            }
        }
        None
    }

    /// Route pasted text into an open text-input modal by replaying it as
    /// keypresses, so a paste fills the field instead of leaking to the pane
    /// underneath. Mirrors `handle_key`'s text-input precedence; returns whether
    /// a modal consumed it. Control characters are dropped from single-line
    /// fields; the ORCH prompt preserves normalized line feeds.
    fn paste_into_modal(&mut self, s: &str) -> bool {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        if self.named_session_menu.is_some() {
            return self.paste_named_session_prompt(s);
        }
        if self.module_setting_edit.is_some() {
            for character in s.chars().filter(|character| !character.is_control()) {
                self.handle_module_setting_key(KeyEvent::new(
                    KeyCode::Char(character),
                    KeyModifiers::NONE,
                ));
            }
            return true;
        }
        // Search can rank a large catalog, so append the whole paste and launch
        // one recomputation instead of replaying one query per character.
        if self.search.is_some() {
            if self.file_menu.is_none() {
                self.search_paste(s);
            }
            return true;
        }
        // The picker owns both text sub-modes and direct path navigation.
        if self.picker.is_some() {
            self.picker_paste(s);
            return true;
        }
        // The open-worktree list has no text input; swallow the paste so it
        // can't leak into the pane under the modal.
        if self.worktree_open.is_some() {
            return true;
        }
        if self.orch_form.is_some() {
            let multiline = self
                .orch_form
                .as_ref()
                .is_some_and(|form| form.field == crate::app::OrchFormField::Prompt);
            for character in s.replace("\r\n", "\n").replace('\r', "\n").chars() {
                if character == '\n' && multiline {
                    if let Some(form) = self.orch_form.as_mut() {
                        form.push_char('\n');
                    }
                } else if !character.is_control() {
                    self.handle_orch_form_key(KeyEvent::new(
                        KeyCode::Char(character),
                        KeyModifiers::NONE,
                    ));
                }
            }
            return true;
        }
        let handler: fn(&mut Self, KeyEvent) = if self.worktree_prompt.is_some() {
            Self::handle_worktree_prompt_key
        } else if self.tab_rename.is_some() {
            Self::handle_tab_rename_key
        } else if self.file_prompt.is_some() {
            Self::file_prompt_key
        } else if self.ws_rename.is_some() {
            Self::handle_ws_rename_key
        } else if self.pane_rename.is_some() {
            Self::handle_pane_rename_key
        } else {
            if self.files_focused && self.files_mode == crate::diff::FilesMode::Files {
                if let Some(filter) = self
                    .file_tree
                    .filter
                    .as_mut()
                    .filter(|filter| filter.editing)
                {
                    if self.file_menu.is_none() {
                        filter.append(s);
                        self.file_tree.cursor = 0;
                        self.file_tree.scroll = 0;
                    }
                    return true;
                }
                if self.file_search.editing() {
                    self.file_search.append(s);
                    self.locate_file_search(true, true);
                    return true;
                }
            }
            if self.files_focused && self.files_mode == crate::diff::FilesMode::Diff {
                if self.diff.list_search.editing() {
                    self.diff.list_search.append(s);
                    self.locate_diff_search(true, true);
                    return true;
                }
                if self.diff.list_query.editing() {
                    self.diff.list_query.append(s);
                    self.diff.rebuild_rows();
                    return true;
                }
            }
            if self.sidebar_query_paste(s) {
                return true;
            }
            // A focused FILES or DIFF list owns paste even after its query is
            // committed. Falling through would type into the pane underneath.
            return self.files_focused || self.sidebar_focus.is_some();
        };
        for c in s.chars().filter(|c| !c.is_control()) {
            handler(self, KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        true
    }

    /// Apply a mouse event and report whether it changed anything Luvus draws.
    ///
    /// Button, drag, release, and wheel events stay conservative because they
    /// are low-frequency interactions and can change state through many modal
    /// handlers. Motion is the hot path: compare only the hover state the
    /// renderer consumes, so moving across ordinary pane cells does not request
    /// frames while links, menus, FILES rows, and resize seams still repaint.
    fn handle_mouse(&mut self, m: ratatui::crossterm::event::MouseEvent) -> bool {
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};

        let kind = m.kind;
        // A pane can close while it owns a forwarded gesture. Stop targeting
        // the dead pane and remember its button so the eventual release cannot
        // fall through as an unmatched Luvus action.
        if self
            .mouse_grab
            .is_some_and(|grab| !self.panes.contains_key(&grab.pane))
        {
            if let Some(grab) = self.mouse_grab.take() {
                self.suppressed_mouse_buttons |= mouse_button_bit(grab.button);
            }
        }
        // A forwarded gesture owns the pointer until its button comes up, like
        // pointer capture. This runs before every overlay, modal, Commander,
        // copy mode, and layout control, so none of them can swallow the
        // owning release (leaving a stale grab that drops later clicks) or act
        // on a press mid-gesture (a compact pane switch would take the grabbed
        // pane off screen). The child protocol permits several held buttons,
        // but Luvus tracks one forwarded gesture at a time, so every other
        // button's press, drag, and release is consumed.
        if let Some(g) = self.mouse_grab {
            match kind {
                MouseEventKind::Drag(button) => {
                    if button == g.button && g.drag {
                        self.send_grabbed_mouse(g, MouseSeq::Drag, m.column, m.row);
                    }
                    return true;
                }
                MouseEventKind::Up(button) => {
                    if button == g.button {
                        self.mouse_grab = None;
                        self.send_grabbed_mouse(g, MouseSeq::Release, m.column, m.row);
                    } else {
                        self.suppressed_mouse_buttons &= !mouse_button_bit(button);
                    }
                    return true;
                }
                MouseEventKind::Down(button) if button == g.button => {
                    // Held-button motion arrives as `Drag`, so a new press of
                    // the grabbed button means the terminal dropped its release.
                    // Finish the stale gesture for the child, then route this
                    // press normally so the click is not lost.
                    self.mouse_grab = None;
                    self.send_grabbed_mouse(g, MouseSeq::Release, m.column, m.row);
                }
                MouseEventKind::Down(button) => {
                    self.suppressed_mouse_buttons |= mouse_button_bit(button);
                    return true;
                }
                _ => {}
            }
        }
        match kind {
            MouseEventKind::Up(button)
                if self.suppressed_mouse_buttons & mouse_button_bit(button) != 0 =>
            {
                self.suppressed_mouse_buttons &= !mouse_button_bit(button);
                return true;
            }
            MouseEventKind::Drag(button)
                if self.suppressed_mouse_buttons & mouse_button_bit(button) != 0 =>
            {
                return true;
            }
            // A new press starts a new physical gesture. If the terminal never
            // delivered an older matching release, do not let that stale state
            // swallow the new gesture's eventual release.
            MouseEventKind::Down(button) => {
                self.suppressed_mouse_buttons &= !mouse_button_bit(button);
            }
            _ => {}
        }
        self.cancel_orphaned_pane_search();
        // Pane search is keyboard-owned too. A deliberate mouse action cancels
        // it back to its saved viewport and is swallowed, so neither focus nor
        // terminal mouse reporting can escape the pane-bound search.
        if self.pane_search.is_some() && !matches!(kind, MouseEventKind::Moved) {
            self.cancel_pane_search();
            return true;
        }
        if self.mode == Mode::PaneNavigate && !matches!(kind, MouseEventKind::Moved) {
            self.pane_navigation = None;
            self.mode = Mode::Normal;
            // Preview never owns the pointer. Let this same click or wheel
            // event reach its destination after cancelling keyboard preview.
        }
        if self.commander.is_none() {
            self.commander_resize = false;
        }
        if self.commander_resize {
            match kind {
                MouseEventKind::Drag(MouseButton::Left) => {
                    self.update_commander_resize(m.row);
                    return true;
                }
                MouseEventKind::Up(_) => {
                    self.commander_resize = false;
                    return true;
                }
                _ => return false,
            }
        }
        // The strip is persistent, not modal. Its own hitbox focuses editing;
        // clicks outside hand the event to normal tab/sidebar/pane hit testing.
        if self.commander_accepts_mouse_focus() {
            if let Some((popup, first, count)) = self
                .commander_slash_popup()
                .or_else(|| self.commander_module_popup())
            {
                let module_popup = self.commander_module_popup().is_some();
                let inside_popup = m.column >= popup.x
                    && m.column < popup.right()
                    && m.row >= popup.y
                    && m.row < popup.bottom();
                if inside_popup {
                    match kind {
                        MouseEventKind::ScrollUp => {
                            if module_popup {
                                self.commander_move_module_selection(-1);
                            } else {
                                self.commander_move_slash_selection(-1);
                            }
                            return true;
                        }
                        MouseEventKind::ScrollDown => {
                            if module_popup {
                                self.commander_move_module_selection(1);
                            } else {
                                self.commander_move_slash_selection(1);
                            }
                            return true;
                        }
                        MouseEventKind::Down(MouseButton::Left) => {
                            let row = m.row.saturating_sub(popup.y + 1) as usize;
                            if m.row > popup.y && row < popup.height.saturating_sub(3) as usize {
                                let index = first + row;
                                if index < count {
                                    if let Some(commander) = self.commander.as_mut() {
                                        if module_popup {
                                            commander.module_selection = Some(index);
                                        } else {
                                            commander.slash_selection = Some(index);
                                        }
                                        commander.focused = true;
                                    }
                                }
                            }
                            return true;
                        }
                        MouseEventKind::Down(_) => return true,
                        MouseEventKind::Moved => return false,
                        _ => return true,
                    }
                }
            }
            if matches!(kind, MouseEventKind::Down(MouseButton::Left))
                && self.begin_commander_resize(m.column, m.row)
            {
                return true;
            }
            if let Some(commander) = self.commander.as_mut() {
                let inside = self.active_frame.commander_area.is_some_and(|rect| {
                    m.column >= rect.x
                        && m.column < rect.right()
                        && m.row >= rect.y
                        && m.row < rect.bottom()
                });
                if inside {
                    if matches!(kind, MouseEventKind::Down(_)) {
                        self.mode = Mode::Normal;
                        commander.focused = true;
                        return true;
                    }
                    return false;
                }
                if matches!(kind, MouseEventKind::Down(_)) {
                    commander.focused = false;
                    if self.mode == Mode::Prefix {
                        self.mode = Mode::Normal;
                    }
                }
            }
        }
        // Copy mode is keyboard-owned. Any deliberate mouse action cancels it
        // and restores its saved viewport rather than forwarding a click/wheel
        // into the child while a selection is active.
        if self.copy_mode.is_some() && !matches!(kind, MouseEventKind::Moved) {
            self.cancel_copy_mode();
            return true;
        }
        let hover_before = self.rendered_hover_rect(self.hover);
        let divider_before = self
            .hover_divider
            .as_ref()
            .map(|d| (d.path.clone(), d.axis, d.line, d.span));
        let sidebar_before = self.hover_sidebar;
        let link_before = self.hover_link.clone();
        let focus_before = self.layout().focus;
        let pane_menu_selection_before = self
            .pane_menu
            .as_ref()
            .map(|menu| (menu.selected, menu.move_selected));

        self.apply_mouse(m);

        if !matches!(kind, MouseEventKind::Moved) {
            return true;
        }

        let divider_after = self
            .hover_divider
            .as_ref()
            .map(|d| (d.path.clone(), d.axis, d.line, d.span));
        hover_before != self.rendered_hover_rect(self.hover)
            || divider_before != divider_after
            || sidebar_before != self.hover_sidebar
            || link_before != self.hover_link
            || focus_before != self.layout().focus
            || pane_menu_selection_before
                != self
                    .pane_menu
                    .as_ref()
                    .map(|menu| (menu.selected, menu.move_selected))
    }

    /// The hover-highlighted rectangle containing `at`, if any. Moving within
    /// one rectangle does not alter the rendered frame; entering, leaving, or
    /// crossing into another one does. Keep this list aligned with renderers
    /// that consume `App.hover`.
    fn rendered_hover_rect(&self, at: Option<(u16, u16)>) -> Option<Rect> {
        let (c, r) = at?;
        let frame = &self.active_frame;
        let hit = |rect: Rect| crate::ui::FrameGeometry::rect_contains(rect, c, r);
        let first = |rects: &[Rect]| rects.iter().copied().find(|rect| hit(*rect));

        if self.session_delete_confirm.is_some() {
            return [frame.modal_commit_rect, frame.modal_cancel_rect]
                .into_iter()
                .flatten()
                .find(|rect| hit(*rect));
        }
        if self.named_session_menu.is_some() {
            if self.session_menu.is_some() {
                if let Some(rect) = frame
                    .session_menu_items
                    .iter()
                    .map(|(_, r)| *r)
                    .find(|r| hit(*r))
                {
                    return Some(rect);
                }
                // Hover stays inside the Stop menu while it is open — do not
                // highlight the session list behind it when moving the mouse.
                return frame.named_session_close_rect.filter(|rect| hit(*rect));
            }
            return frame
                .named_session_close_rect
                .filter(|rect| hit(*rect))
                .or_else(|| {
                    frame
                        .named_session_row_rects
                        .iter()
                        .map(|(_, rect)| *rect)
                        .find(|rect| hit(*rect))
                });
        }

        if self.changelog_open {
            return frame
                .changelog_check_rect
                .filter(|rect| hit(*rect))
                .or_else(|| {
                    frame
                        .changelog_copy_rects
                        .iter()
                        .map(|(rect, _)| *rect)
                        .find(|rect| hit(*rect))
                });
        }
        if self.tab_menu.is_some() {
            return frame
                .tab_menu_items
                .iter()
                .map(|(_, rect)| *rect)
                .chain(frame.tab_menu_swap_rects.iter().map(|(_, rect)| *rect))
                .find(|rect| hit(*rect));
        }
        if self.pane_menu.is_some() {
            return frame
                .pane_menu_items
                .iter()
                .map(|(_, rect)| *rect)
                .chain(frame.pane_menu_tab_rects.iter().map(|(_, rect)| *rect))
                .find(|rect| hit(*rect));
        }
        if self.agent_menu.is_some() {
            return frame
                .agent_menu_items
                .iter()
                .map(|(_, rect)| *rect)
                .find(|rect| hit(*rect));
        }
        if self.ws_menu.is_some() {
            return frame
                .ws_menu_items
                .iter()
                .map(|(_, rect)| *rect)
                .chain(frame.ws_menu_quick_rects.iter().map(|(_, rect)| *rect))
                .find(|rect| hit(*rect));
        }
        if self.file_menu.is_some() {
            return frame
                .file_menu_items
                .iter()
                .map(|(_, rect)| *rect)
                .find(|rect| hit(*rect));
        }
        if self.diff_menu.is_some() {
            return frame
                .diff_menu_items
                .iter()
                .map(|(_, rect)| *rect)
                .find(|rect| hit(*rect));
        }
        if self.orch_menu.is_some() {
            return frame
                .orch_menu_items
                .iter()
                .map(|(_, rect)| *rect)
                .find(|rect| hit(*rect));
        }
        if self.orch_form.is_some() || self.orch_start.is_some() || self.orch_detail.is_some() {
            return frame
                .orch_hits
                .iter()
                .map(|(_, rect)| *rect)
                .find(|rect| hit(*rect));
        }
        if self.dock_menu.is_some() {
            return first(&frame.dock_menu_rects);
        }
        // The open-worktree list hovers per row, not just on its footer buttons:
        // without the row rects here, crossing from one row to the next would not
        // count as a changed frame and the highlight would never repaint.
        if self.worktree_open.is_some() {
            return frame
                .worktree_open_rects
                .iter()
                .filter(|(target, _)| matches!(*target, PickerHit::Row(_)))
                .map(|(_, rect)| *rect)
                .chain(
                    [frame.modal_commit_rect, frame.modal_cancel_rect]
                        .into_iter()
                        .flatten(),
                )
                .find(|rect| hit(*rect));
        }
        let modal_owns_mouse = self.file_prompt.is_some()
            || self.file_delete.is_some()
            || self.worktree_delete.is_some()
            || self.worktree_prompt.is_some()
            || self.tab_rename.is_some()
            || self.ws_rename.is_some()
            || self.pane_rename.is_some();
        if modal_owns_mouse {
            return [frame.modal_commit_rect, frame.modal_cancel_rect]
                .into_iter()
                .flatten()
                .find(|rect| hit(*rect));
        }

        if self.switcher {
            return frame
                .switcher_rects
                .iter()
                .map(|(_, rect)| *rect)
                .chain(frame.switcher_scope_rects.iter().map(|(_, rect)| *rect))
                .chain(frame.switcher_close_rect)
                .find(|rect| hit(*rect));
        }

        if let Some(popup) = self.bar.overflow.as_ref() {
            let rect = frame.bar_overflow_rect.unwrap_or(popup.rect);
            return hit(rect).then_some(rect);
        }
        let generation = self.bar.geometry_generation;
        if let Some(rect) = frame
            .bar_hits_for(generation)
            .iter()
            .map(|hit| hit.rect)
            .chain(
                frame
                    .bar_overflow_hits_for(generation)
                    .iter()
                    .map(|hit| hit.rect),
            )
            .find(|rect| hit(*rect))
        {
            return Some(rect);
        }

        frame
            .file_tree_rects
            .iter()
            .map(|(_, rect)| *rect)
            .chain(frame.files_mode_rects.iter().map(|(_, rect)| *rect))
            .chain(frame.diff_row_rects.iter().map(|(_, rect)| *rect))
            .chain(
                [
                    frame.named_session_button_rect,
                    frame.switcher_button_rect,
                    frame.mobile_pane_prev_rect,
                    frame.mobile_pane_next_rect,
                    frame.sidebar_toggle_rect,
                    frame.right_sidebar_toggle_rect,
                    frame.version_rect,
                    frame.settings_icon_rect,
                ]
                .into_iter()
                .flatten(),
            )
            .find(|rect| hit(*rect))
    }

    fn diff_source_hit_at(
        &self,
        column: u16,
        row: u16,
    ) -> Option<(PaneId, usize, crate::diff::DiffSide)> {
        self.active_frame.diff_source_at(column, row)
    }

    fn diff_note_hit_at(&self, column: u16, row: u16) -> Option<(PaneId, String)> {
        self.active_frame.diff_note_at(column, row)
    }

    fn apply_mouse(&mut self, m: ratatui::crossterm::event::MouseEvent) {
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};
        // A new primary-button gesture replaces any copied mouse selection,
        // even when a modal, menu, resize handle, or child TUI claims the press
        // below. This keeps the delayed highlight from surviving an unrelated
        // click through one of those early-return paths.
        if matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) {
            self.clear_selection();
        }
        // Track the cursor for hover affordances (e.g. the session delete ✕).
        self.hover = Some((m.column, m.row));
        // A pointer gesture takes the pane menu back from the keyboard. Leaving
        // the selected row set makes the next frame scroll that row into view
        // and ignore hover, including a wheel the user just aimed at the menu.
        if self
            .pane_menu
            .as_ref()
            .is_some_and(|menu| menu.selected.is_some() || menu.move_selected.is_some())
        {
            if let Some(menu) = self.pane_menu.as_mut() {
                menu.selected = None;
                menu.move_selected = None;
            }
        }
        if let MouseEventKind::Down(_) = m.kind {
            self.menu_scroll.press(&self.active_frame, m.column, m.row);
        }
        // The shortcut reference scrolls with the wheel; a click dismisses it.
        if self.help_open {
            let max = self.active_frame.help_scroll_max;
            match m.kind {
                MouseEventKind::ScrollUp => {
                    self.help_scroll = self.help_scroll.min(max).saturating_sub(2)
                }
                MouseEventKind::ScrollDown => {
                    self.help_scroll = self.help_scroll.saturating_add(2).min(max)
                }
                MouseEventKind::Down(MouseButton::Left) => self.help_open = false,
                _ => {}
            }
            return;
        }
        if self.session_delete_confirm.is_some() {
            if let Some(key) = self.modal_button_key(&m) {
                self.session_delete_key(key);
            }
            return;
        }
        if self.named_session_menu.is_some() {
            // Context menu on a session row owns the click first.
            if self.session_menu.is_some() {
                match m.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        // If this press scrolls the session popup, keep the
                        // context menu under the cursor like other menus.
                        if self
                            .menu_scroll
                            .wheel(&self.active_frame, m.column, m.row, 0)
                        {
                            // no-op: just update hover for menu_scroll internal state
                        }
                        self.session_menu_click(m.column, m.row);
                    }
                    MouseEventKind::Down(MouseButton::Right) => {
                        // Re-anchor: right-clicking another row moves the menu, like Agents.
                        if let Some(idx) = self
                            .active_frame
                            .named_session_row_rects
                            .iter()
                            .find(|(_, r)| {
                                m.column >= r.x
                                    && m.column < r.right()
                                    && m.row >= r.y
                                    && m.row < r.bottom()
                            })
                            .map(|(i, _)| *i)
                        {
                            self.open_session_menu_for_row(idx, m.column, m.row);
                        } else if !self.active_frame.session_menu_items.iter().any(|(_, r)| {
                            m.column >= r.x
                                && m.column < r.right()
                                && m.row >= r.y
                                && m.row < r.bottom()
                        }) {
                            self.close_session_menu();
                        }
                    }
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                        let _ = self
                            .menu_scroll
                            .wheel(&self.active_frame, m.column, m.row, 0);
                    }
                    _ => {}
                }
                return;
            }
            match m.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    self.named_session_click(m.column, m.row)
                }
                MouseEventKind::Down(MouseButton::Right) => {
                    // Right-click exposes the action valid for this row's state.
                    if let Some(idx) = self
                        .active_frame
                        .named_session_row_rects
                        .iter()
                        .find(|(_, r)| {
                            m.column >= r.x
                                && m.column < r.right()
                                && m.row >= r.y
                                && m.row < r.bottom()
                        })
                        .map(|(i, _)| *i)
                    {
                        self.open_session_menu_for_row(idx, m.column, m.row);
                    }
                }
                MouseEventKind::ScrollUp => self.move_named_session_cursor(-1),
                MouseEventKind::ScrollDown => self.move_named_session_cursor(1),
                _ => {}
            }
            return;
        }
        // The changelog modal owns the mouse. Its content is safe to click without
        // closing; only the close button or a click on the dimmed backdrop dismisses
        // it. References stay openable and the wheel scrolls the notes.
        if self.changelog_open {
            match m.kind {
                MouseEventKind::ScrollUp => {
                    self.changelog_scroll = self.changelog_scroll.saturating_sub(2)
                }
                MouseEventKind::ScrollDown => {
                    self.changelog_scroll = self.changelog_scroll.saturating_add(2)
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    let hit_rect = |r: ratatui::layout::Rect| {
                        m.row >= r.y
                            && m.row < r.bottom()
                            && m.column >= r.x
                            && m.column < r.right()
                    };
                    if self.active_frame.changelog_close_rect.is_some_and(hit_rect) {
                        self.changelog_open = false;
                        return;
                    }
                    // "Check for updates" asks now and leaves the modal up, so the
                    // answer lands where it was asked for.
                    if self.active_frame.changelog_check_rect.is_some_and(hit_rect) {
                        crate::update::check_now_reporting(self.app_tx.clone());
                        return;
                    }
                    // Installer/update rows copy the exact command, even when a
                    // narrow modal clips its visual representation.
                    if let Some(command) = self
                        .active_frame
                        .changelog_copy_rects
                        .iter()
                        .find(|(rect, _)| hit_rect(*rect))
                        .map(|(_, command)| command.clone())
                    {
                        self.pending_clipboard = Some(command);
                        return;
                    }
                    // A click on a commit/PR reference (or the website row at the
                    // end) opens it and **leaves the modal up**, so several can be
                    // followed in a row.
                    let hit = self
                        .active_frame
                        .changelog_link_rects
                        .iter()
                        .find(|(r, _)| hit_rect(*r))
                        .map(|(_, url)| url.clone());
                    match hit {
                        Some(url) => self.open_url(url),
                        None if !self.active_frame.changelog_modal_rect.is_some_and(hit_rect) => {
                            self.changelog_open = false
                        }
                        None => {}
                    }
                }
                _ => {}
            }
            return;
        }
        // The running-command overlay owns the mouse while open.
        if self.cmd_inspect.is_some() {
            match m.kind {
                MouseEventKind::Down(MouseButton::Left) => self.close_cmd_inspect(),
                MouseEventKind::ScrollUp => {
                    if let Some(c) = self.cmd_inspect.as_mut() {
                        c.scroll = c.scroll.saturating_sub(2);
                    }
                }
                MouseEventKind::ScrollDown => {
                    if let Some(c) = self.cmd_inspect.as_mut() {
                        c.scroll += 2;
                    }
                }
                _ => {}
            }
            return;
        }
        // A module-setting prompt sits on top of the Settings modal: a click
        // anywhere cancels it rather than reaching the rows underneath.
        if self.module_setting_edit.is_some() {
            if let MouseEventKind::Down(MouseButton::Left) = m.kind {
                self.module_setting_edit = None;
            }
            return;
        }
        // While the Settings modal is open it owns the mouse: clicks hit the
        // modal (or dismiss it), and the wheel scrolls the current tab's list by
        // moving the selection (which drives the scroll) — so a long list like the
        // Keys reference doesn't need the arrow keys held down.
        if self.settings.is_some() {
            match m.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    self.handle_settings_click(m.column, m.row)
                }
                MouseEventKind::ScrollUp => self.settings_scroll(-1),
                MouseEventKind::ScrollDown => self.settings_scroll(1),
                _ => {}
            }
            return;
        }
        // ORCH overlays own the mouse. Visible controls act through the same
        // board methods as keyboard input; clicks elsewhere never fall through
        // to the dashboard behind the modal.
        if self.orch_form.is_some() || self.orch_start.is_some() || self.orch_detail.is_some() {
            match m.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    let hit = self
                        .active_frame
                        .orch_hits
                        .iter()
                        .find(|(_, rect)| {
                            m.column >= rect.x
                                && m.column < rect.right()
                                && m.row >= rect.y
                                && m.row < rect.bottom()
                        })
                        .map(|(hit, _)| hit.clone());
                    if let Some(hit) = hit {
                        self.orch_activate_hit(hit);
                    } else if self.orch_form.is_some() || self.orch_detail.is_some() {
                        // Match Settings and the folder picker: the modal
                        // surface is inert, while its dimmed backdrop cancels.
                        self.close_orch_form();
                        self.orch_detail = None;
                    }
                }
                MouseEventKind::ScrollUp if self.orch_detail.is_some() => {
                    self.orch_detail_scroll = self.orch_detail_scroll.saturating_sub(2)
                }
                MouseEventKind::ScrollDown if self.orch_detail.is_some() => {
                    self.orch_detail_scroll += 2
                }
                _ => {}
            }
            return;
        }
        // The global-search overlay (docs/63) owns the mouse while open: a click
        // on a result jumps to it, a click outside dismisses, the wheel moves the
        // result cursor.
        if self.search.is_some() && self.file_menu.is_none() {
            match m.kind {
                MouseEventKind::Down(MouseButton::Left) => self.search_click(m.column, m.row),
                MouseEventKind::Down(MouseButton::Right) => {
                    self.search_context_click(m.column, m.row)
                }
                MouseEventKind::ScrollUp => self.search_move(-1),
                MouseEventKind::ScrollDown => self.search_move(1),
                _ => {}
            }
            return;
        }
        // The folder picker likewise owns the mouse while open.
        if self.picker.is_some() {
            match m.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    let (c, r) = (m.column, m.row);
                    let hit = self
                        .active_frame
                        .picker_rects
                        .iter()
                        .find(|(_, rect)| {
                            c >= rect.x && c < rect.right() && r >= rect.y && r < rect.bottom()
                        })
                        .map(|(hit, _)| *hit);
                    match hit {
                        Some(PickerHit::OpenWorkspaceTab) => {}
                        Some(PickerHit::RemoteMachineTab) => self.picker_open_remote_machine(),
                        Some(PickerHit::Row(i)) => self.picker_click(i),
                        Some(PickerHit::Hint(k)) => {
                            self.handle_picker_key(KeyEvent::new(k, KeyModifiers::NONE))
                        }
                        Some(PickerHit::Modal) => {}
                        None => self.close_folder_picker(), // click outside cancels
                    }
                }
                // Wheel scrolls the browse list (moves the cursor, which the
                // render keeps in view).
                MouseEventKind::ScrollUp => self.picker_scroll(-1),
                MouseEventKind::ScrollDown => self.picker_scroll(1),
                _ => {}
            }
            return;
        }
        // A context menu taller than the space it has scrolls under the wheel:
        // menus are mouse-only, so this is the only way to reach a row that does
        // not fit. Only a popup actually under the cursor takes the event, so the
        // wheel goes on doing what it did before everywhere else.
        if let MouseEventKind::ScrollUp | MouseEventKind::ScrollDown = m.kind {
            let delta = if matches!(m.kind, MouseEventKind::ScrollUp) {
                -1
            } else {
                1
            };
            if self
                .menu_scroll
                .wheel(&self.active_frame, m.column, m.row, delta)
            {
                return;
            }
        }
        // The tab context menu owns the mouse while open.
        if self.tab_menu.is_some() {
            if let MouseEventKind::Down(_) = m.kind {
                self.tab_menu_click(m.column, m.row);
            }
            return;
        }
        // The workspace context menu / rename modal own the mouse while open.
        if self.ws_menu.is_some() {
            if let MouseEventKind::Down(_) = m.kind {
                self.ws_menu_click(m.column, m.row); // an item, or dismiss
            }
            return;
        }
        // The pane context menu (docs/28) likewise owns the mouse while open.
        if self.pane_menu.is_some() {
            if let MouseEventKind::Down(_) = m.kind {
                self.pane_menu_click(m.column, m.row); // an item, or dismiss
            }
            return;
        }
        // The AGENTS-list context menu (docs/28) owns the mouse while open.
        if self.agent_menu.is_some() {
            if let MouseEventKind::Down(_) = m.kind {
                self.agent_menu_click(m.column, m.row); // an item, or dismiss
            }
            return;
        }
        // FILES-dock menu owns the mouse while open (docs/38); its modals swallow
        // clicks (they own the screen; use the keyboard).
        if self.file_menu.is_some() {
            if let MouseEventKind::Down(_) = m.kind {
                self.file_menu_click(m.column, m.row);
            }
            return;
        }
        if self.diff_menu.is_some() {
            if let MouseEventKind::Down(_) = m.kind {
                self.diff_menu_click(m.column, m.row);
            }
            return;
        }
        if self.orch_menu.is_some() {
            if let MouseEventKind::Down(_) = m.kind {
                self.orch_menu_click(m.column, m.row);
            }
            return;
        }
        // A module dock row's menu (docs/52) owns the mouse while open.
        if self.dock_menu.is_some() {
            if let MouseEventKind::Down(_) = m.kind {
                self.dock_menu_click(m.column, m.row); // an item, or dismiss
            }
            return;
        }
        if self.file_prompt.is_some() {
            if let Some(k) = self.modal_button_key(&m) {
                self.file_prompt_key(k);
            }
            return;
        }
        if self.file_delete.is_some() {
            if let Some(k) = self.modal_button_key(&m) {
                self.file_delete_key(k);
            }
            return;
        }
        if self.worktree_delete.is_some() {
            if let Some(k) = self.modal_button_key(&m) {
                self.worktree_delete_key(k);
            }
            return;
        }
        // The touch switcher overlay (docs/18): tap a row to jump, wheel scrolls
        // (by moving the cursor, which the renderer keeps in view), else dismiss.
        if self.switcher {
            match m.kind {
                MouseEventKind::Down(_) => self.switcher_click(m.column, m.row),
                MouseEventKind::ScrollUp => self.switcher_move(-1),
                MouseEventKind::ScrollDown => self.switcher_move(1),
                _ => {}
            }
            return;
        }
        // Tapping the mobile MENU button opens the full-screen navigator.
        if let (MouseEventKind::Down(MouseButton::Left), Some(r)) =
            (m.kind, self.active_frame.switcher_button_rect)
        {
            if m.column >= r.x && m.column < r.right() && m.row >= r.y && m.row < r.bottom() {
                self.open_switcher();
                return;
            }
        }
        if let MouseEventKind::Down(MouseButton::Left) = m.kind {
            let hit = |rect: Rect| {
                m.column >= rect.x
                    && m.column < rect.right()
                    && m.row >= rect.y
                    && m.row < rect.bottom()
            };
            if self.active_frame.mobile_pane_prev_rect.is_some_and(hit) {
                self.cycle_pane(-1);
                return;
            }
            if self.active_frame.mobile_pane_next_rect.is_some_and(hit) {
                self.cycle_pane(1);
                return;
            }
        }
        // The complete two-row mobile header is chrome. Only MENU acts; every
        // other header tap is consumed instead of leaking into a mouse-aware PTY.
        if self.active_frame.compact && m.row < self.active_frame.pane_area.y {
            return;
        }
        // The new-worktree prompt: the ⏎/esc footer buttons act as those keys,
        // a click on the modal body is inert, and a click on the dimmed backdrop
        // cancels — the same gesture as the open-worktree list below.
        if self.worktree_prompt.is_some() {
            if let Some(k) = self.modal_button_key(&m) {
                self.handle_worktree_prompt_key(k);
            } else if let MouseEventKind::Down(MouseButton::Left) = m.kind {
                // Only a rendered prompt knows where its body is; until then
                // the click is swallowed rather than guessed as "outside".
                let outside = self.active_frame.worktree_prompt_rect.is_some_and(|rect| {
                    m.column < rect.x
                        || m.column >= rect.right()
                        || m.row < rect.y
                        || m.row >= rect.bottom()
                });
                if outside {
                    self.handle_worktree_prompt_key(KeyEvent::new(
                        KeyCode::Esc,
                        KeyModifiers::NONE,
                    ));
                }
            }
            return;
        }
        // The open-worktree list is a list, not a text field: it owns the mouse
        // the way the folder picker does — a click opens the row under it, the
        // wheel moves the cursor, and the dimmed backdrop cancels.
        if self.worktree_open.is_some() {
            match m.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    // The footer buttons come first: they overlay the modal body,
                    // which would otherwise swallow them as inert chrome.
                    if let Some(k) = self.modal_button_key(&m) {
                        self.handle_worktree_open_key(k);
                        return;
                    }
                    let (c, r) = (m.column, m.row);
                    let hit = self
                        .active_frame
                        .worktree_open_rects
                        .iter()
                        .find(|(_, rect)| {
                            c >= rect.x && c < rect.right() && r >= rect.y && r < rect.bottom()
                        })
                        .map(|(hit, _)| *hit);
                    match hit {
                        Some(PickerHit::Row(i)) => self.worktree_open_click(i),
                        // Inert modal surface; the footer is handled above.
                        Some(PickerHit::OpenWorkspaceTab)
                        | Some(PickerHit::RemoteMachineTab)
                        | Some(PickerHit::Hint(_))
                        | Some(PickerHit::Modal) => {}
                        None => self.close_worktree_list(), // click outside cancels
                    }
                }
                MouseEventKind::ScrollUp => {
                    self.handle_worktree_open_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
                }
                MouseEventKind::ScrollDown => {
                    self.handle_worktree_open_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
                }
                _ => {}
            }
            return;
        }
        // Text-input modals: only the ⏎/esc footer buttons respond to the mouse;
        // any other click is swallowed (the centered modal owns the screen).
        if self.tab_rename.is_some() {
            if let Some(k) = self.modal_button_key(&m) {
                self.handle_tab_rename_key(k);
            }
            return;
        }
        if self.ws_rename.is_some() {
            if let Some(k) = self.modal_button_key(&m) {
                self.handle_ws_rename_key(k);
            }
            return;
        }
        if self.pane_rename.is_some() {
            if let Some(k) = self.modal_button_key(&m) {
                self.handle_pane_rename_key(k);
            }
            return;
        }
        // Pointer interaction outside the FILES dock returns keyboard input to
        // the pane or control the user actually clicked. A click inside keeps
        // the tree focus and its cursor intact.
        if matches!(m.kind, MouseEventKind::Down(_)) && self.files_focused {
            let inside_files = crate::ui::FrameGeometry::rect_contains(
                self.active_frame.files_area,
                m.column,
                m.row,
            );
            if !inside_files {
                self.files_focused = false;
            }
        }
        // WORKSPACES/AGENTS keyboard ownership follows the same rule as FILES:
        // a pointer press outside the focused list returns input to the pane.
        if matches!(m.kind, MouseEventKind::Down(_)) {
            let area = match self.sidebar_focus {
                Some(SidebarListFocus::Workspaces) => Some(self.active_frame.workspaces_area),
                Some(SidebarListFocus::Agents) => Some(self.active_frame.agents_area),
                None => None,
            };
            if area.is_some_and(|area| {
                m.column < area.x
                    || m.column >= area.right()
                    || m.row < area.y
                    || m.row >= area.bottom()
            }) {
                self.sidebar_focus = None;
            }
        }
        // Bar actions and the read-only overflow popup own their rendered
        // rectangles. This sits below every modal guard: while a modal is open,
        // it owns the screen and a click must never invoke a hidden bar action.
        // An open overflow popup still consumes the next click, closing when it
        // is outside, so input never falls through to a pane behind it.
        let bar_press = matches!(m.kind, MouseEventKind::Down(MouseButton::Left))
            || (self.bar.overflow.is_some() && matches!(m.kind, MouseEventKind::Down(_)));
        if bar_press && self.bar_click(m.column, m.row) {
            return;
        }
        // Track which divider (if any) the cursor is over, for the hover
        // highlight (docs/27, RESIZE-4), plus the sidebar edge seam (docs/29).
        self.update_hover_divider(m.column, m.row);
        self.update_hover_sidebar(m.column, m.row);
        // Right-click a pane tab, WORKSPACES row, live/scheduled agent, ORCH
        // row, file, dock row, or pane to open the matching context menu. A
        // right-click is always Luvus's, even inside a mouse-aware application:
        // most agents do nothing with it, so forwarding it would hide the menu.
        if let MouseEventKind::Down(MouseButton::Right) = m.kind {
            let (c, r) = (m.column, m.row);
            let hit = |rect: Rect| crate::ui::FrameGeometry::rect_contains(rect, c, r);
            if let Some(i) = self.active_frame.tab_at(c, r) {
                self.open_tab_menu(i, c, r);
            } else if let Some(i) = self.active_frame.workspace_at(c, r) {
                if self
                    .workspaces
                    .get(i)
                    .is_some_and(|ws| self.active_frame.workspace_hit_ids.get(&i) == Some(&ws.id))
                {
                    self.open_ws_menu(i, c, r);
                }
            } else if let Some(id) = self.active_frame.agent_at(c, r) {
                self.open_agent_menu(AgentTarget::Live(id), c, r); // live agent → Close
            } else if let Some(id) = self.active_frame.automation_at(c, r).map(str::to_string) {
                if let Some(pane) = self.automation_live_pane(&id) {
                    self.open_agent_menu(AgentTarget::Live(pane), c, r);
                } else {
                    self.open_agent_menu(AgentTarget::Automation(id), c, r);
                }
            } else if let Some(i) = self.active_frame.session_at(c, r) {
                if self.resumable.get(i).is_some_and(|session| {
                    self.active_frame.session_hit_ids.get(&i) == Some(&session.session_id)
                }) {
                    self.open_agent_menu(AgentTarget::Session(i), c, r);
                } // session → Resume/Close
            } else if let Some(row) = self.active_frame.diff_row_at(c, r) {
                if self.diff_hit_is_current(row) {
                    self.open_diff_menu(row, c, r);
                }
            } else if let Some(i) = self.active_frame.file_row_at(c, r) {
                if self.file_hit_is_current(i) {
                    self.open_file_menu(i, c, r);
                }
            } else if let Some(automation) =
                self.active_frame
                    .orch_hits
                    .iter()
                    .find_map(|(target, rect)| match target {
                        OrchHit::Automation(automation) if hit(*rect) => Some(automation.clone()),
                        _ => None,
                    })
            {
                if let Some(pane) = self.automation_live_pane(&automation) {
                    self.open_agent_menu(AgentTarget::Live(pane), c, r);
                } else {
                    self.open_agent_menu(AgentTarget::Automation(automation), c, r);
                }
            } else if let Some((task, _)) =
                self.active_frame
                    .orch_hits
                    .iter()
                    .find_map(|(target, rect)| match target {
                        OrchHit::Task(task) if hit(*rect) => Some((task.clone(), *rect)),
                        _ => None,
                    })
            {
                self.open_orch_menu(&task, c, r);
            } else if let Some((dock, row_i)) = self
                .active_frame
                .module_dock_at(c, r)
                .map(|(dock, row_i)| (dock.to_string(), row_i))
            {
                // A module dock row → the menu that row declared (docs/52). Rows
                // without one open nothing, and deliberately do not fall through
                // to the pane menu underneath.
                self.open_dock_menu(&dock, row_i, c, r);
            } else if let Some(id) = self.active_frame.pane_at(c, r) {
                self.open_pane_menu(id, c, r); // no-op on a git/orch dashboard tab
            }
            return;
        }
        // Once `n` arms annotation mode, the source press owns the complete
        // left-button gesture. Dragging extends the range on the same diff
        // side; releasing opens the inline editor. A press/release without
        // movement naturally creates a one-line note.
        if matches!(m.kind, MouseEventKind::Drag(MouseButton::Left))
            && self.diff_note_drag.is_some()
        {
            if let Some((pane, row, side)) = self.diff_source_hit_at(m.column, m.row) {
                self.drag_diff_source(pane, row, side);
            }
            return;
        }
        if matches!(m.kind, MouseEventKind::Up(MouseButton::Left)) && self.diff_note_drag.is_some()
        {
            if let Some((pane, row, side)) = self.diff_source_hit_at(m.column, m.row) {
                self.drag_diff_source(pane, row, side);
            }
            self.finish_diff_source_drag();
            return;
        }
        // ── pane text selection: drag to select, release auto-copies (OSC 52) ──
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                // Native document links are exact rendered rectangles and only
                // activate through an explicit Ctrl/Cmd click. Claim that
                // gesture before resize or terminal forwarding can reinterpret
                // it; ordinary clicks remain text selection.
                if m.modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER)
                {
                    let preview_link = self
                        .active_frame
                        .preview_link_at(m.column, m.row)
                        .map(|(pane, target)| (pane, target.to_string()));
                    if let Some((pane, target)) = preview_link {
                        self.activate_preview_link(pane, target);
                        return;
                    }
                }
                // A sidebar-edge drag (docs/29) claims the press first, but its
                // target is exactly the sidebar's rendered `│` rule. Pane borders
                // and content remain available for selection and child mouse input.
                if self.begin_sidebar_resize(m.column, m.row) {
                    return;
                }
                // Then the horizontal rule between two stacked docks. Checked
                // after the edge seam so a corner press still resizes the
                // sidebar, and before pane resize because this target lives
                // inside the sidebar, where no pane divider can be.
                if self.begin_dock_resize(m.column, m.row) {
                    return;
                }
                // Pane resize (docs/27) takes priority over selection: a divider
                // sits on borders/gaps, outside any content rect, so grabbing one
                // never conflicts. RESIZE-2 = drag the divider directly;
                // RESIZE-5 = `Ctrl`+drag inside a pane grabs the nearest divider.
                if self.begin_resize(m.column, m.row) {
                    return;
                }
                // Saved DIFF note cards own their full visible rectangle. Open
                // the exact clicked note in the existing inline editor before
                // source selection or terminal mouse forwarding can claim it.
                if let Some((pane, note_id)) = self.diff_note_hit_at(m.column, m.row) {
                    self.edit_diff_note(pane, &note_id);
                    return;
                }
                // Native DIFF rows own their source cells. Select the exact
                // stack identity and old/new side before any terminal mouse
                // forwarding or generic text selection can claim the click.
                if let Some((pane, row, side)) = self.diff_source_hit_at(m.column, m.row) {
                    self.press_diff_source(pane, row, side);
                    return;
                }
                if m.modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER)
                {
                    // A link under the cursor claims the press, but only
                    // provisionally: `Ctrl`+drag is the RESIZE-5 divider grab, so
                    // which gesture this was is decided by whether it moves (see
                    // the Drag and Up arms below).
                    if let Some(h) = self.link_at_screen(m.column, m.row) {
                        self.link_press = Some(LinkPress {
                            target: h.target,
                            at: (m.column, m.row),
                            beside: m.modifiers.contains(KeyModifiers::SHIFT),
                        });
                        return;
                    }
                    if self.begin_resize_nearest(m.column, m.row) {
                        return;
                    }
                }
                // A pane app that tracks the mouse (a TUI agent like Claude
                // Code) gets the click itself — that's how clicking a collapsed
                // tool result expands it, exactly like in a plain terminal. The
                // click still focuses the pane first. `Shift` bypasses
                // forwarding for luvus's own text selection (the standard
                // terminal convention).
                if !m.modifiers.contains(KeyModifiers::SHIFT) && self.begin_mouse_forward(&m, 0) {
                    return;
                }
                // A second left press on (or within one cell of) the first,
                // inside the double-click window, copies and highlights the
                // path / URL / word under the cursor. This point is reached only
                // when the press was *not* forwarded to a mouse-tracking app (its
                // reporting is off, or `Shift` bypassed it), so it never steals a
                // click a pane app wanted.
                let now = Instant::now();
                // Only a press inside a pane's content arms (and matches) the
                // detector, and both presses must land in the *same* pane: a title
                // or border click must never combine with a nearby body click into
                // a double-click, which would copy and swallow the pane's focus.
                let content_pane = self.pane_content_at(m.column, m.row).map(|(id, _)| id);
                let is_double = self.last_left_click.take().is_some_and(|(pane, at, when)| {
                    content_pane == Some(pane)
                        && now.duration_since(when) <= DOUBLE_CLICK
                        && m.column.abs_diff(at.0) <= 1
                        && m.row.abs_diff(at.1) <= 1
                });
                if is_double {
                    if self.copy_token_at(m.column, m.row) {
                        // Its release keeps the highlight instead of re-copying.
                        self.dbl_click_release = true;
                        return;
                    }
                } else if let Some(pane) = content_pane {
                    self.last_left_click = Some((pane, (m.column, m.row), now));
                }
                // Begin a selection only inside a pane's content; otherwise drop
                // any old one. Falls through to normal click handling (focus/etc).
                self.selection = self
                    .pane_content_at(m.column, m.row)
                    .map(|(pane, content)| {
                        let retained = self
                            .retained_selection_point(pane, content, m.column, m.row)
                            .map(|point| RetainedSelection {
                                anchor: point,
                                cursor: point,
                            });
                        Selection {
                            pane,
                            content,
                            anchor: (m.column, m.row),
                            cursor: (m.column, m.row),
                            retained,
                            scrolled: false,
                            dragging: true,
                        }
                    });
            }
            MouseEventKind::Down(MouseButton::Middle) => {
                // Middle click has no luvus meaning — forward it to a
                // mouse-tracking app (button 1), otherwise ignore it.
                self.begin_mouse_forward(&m, 1);
                return;
            }
            MouseEventKind::Drag(button @ MouseButton::Left)
            | MouseEventKind::Drag(button @ MouseButton::Middle)
            | MouseEventKind::Drag(button @ MouseButton::Right) => {
                // A forwarded gesture's drags were routed by the capture at
                // the top of `handle_mouse`; only unowned drags reach here.
                if button != MouseButton::Left {
                    return;
                }
                // A `Ctrl`+press that began on a link turns into a divider grab
                // the moment it moves; a link only opens on a release that never
                // left its cell.
                if let Some(p) = self.link_press.take() {
                    if (m.column, m.row) == p.at {
                        self.link_press = Some(p);
                        return;
                    }
                    if self.begin_resize_nearest(p.at.0, p.at.1) {
                        self.update_resize(m.column, m.row);
                    }
                    return;
                }
                if self.sidebar_resize.is_some() {
                    self.update_sidebar_resize(m.column, m.row);
                    return;
                }
                if self.dock_resize.is_some() {
                    self.update_dock_resize(m.column, m.row);
                    return;
                }
                if self.resize_drag.is_some() {
                    self.update_resize(m.column, m.row);
                    return;
                }
                // Dragging after a double-click turns it back into an ordinary
                // selection, so its release copies what was dragged.
                self.dbl_click_release = false;
                self.update_mouse_selection_cursor(m.column, m.row);
                return;
            }
            MouseEventKind::Up(button @ MouseButton::Left)
            | MouseEventKind::Up(button @ MouseButton::Middle)
            | MouseEventKind::Up(button @ MouseButton::Right) => {
                // A forwarded gesture's release was routed by the capture at
                // the top of `handle_mouse`; only unowned releases reach here.
                // Middle and right releases have no host-selection semantics.
                // In particular, a right drag that began outside every pane
                // must not extend and copy an older left-button selection.
                if button != MouseButton::Left {
                    return;
                }
                // A double-click already copied and scheduled its highlight
                // expiry on press. Its release only closes the gesture.
                if self.dbl_click_release {
                    self.dbl_click_release = false;
                    return;
                }
                if let Some(p) = self.link_press.take() {
                    if (m.column, m.row) == p.at {
                        if p.beside {
                            self.activate_link_in(p.target, crate::app::files::OpenTarget::Pane);
                        } else {
                            self.activate_link(p.target);
                        }
                    }
                    return;
                }
                if self.sidebar_resize.is_some() {
                    self.end_sidebar_resize();
                    return;
                }
                if self.dock_resize.is_some() {
                    self.end_dock_resize();
                    return;
                }
                if self.resize_drag.is_some() {
                    self.end_resize();
                    return;
                }
                self.update_mouse_selection_cursor(m.column, m.row);
                if let Some(selection) = self.selection.as_mut() {
                    selection.dragging = false;
                }
                // A real drag queues its text for copying; a plain click clears
                // the (1-cell) selection. The highlight lingers briefly, while
                // the success toast waits for native clipboard confirmation.
                match self.selection_text() {
                    Some(text) => {
                        self.pending_clipboard = Some(text);
                        self.schedule_copy_highlight_clear();
                    }
                    None => self.clear_selection(),
                }
                return;
            }
            MouseEventKind::Moved => {
                // Links light up only while `Ctrl` is held, which is both the
                // gesture's own affordance and what keeps this off the hot path:
                // ordinary mouse motion never scans a grid and never takes the
                // engine lock (the PTY reader holds that during output bursts).
                if m.modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER)
                {
                    // Guarded on the cell *this* resolved for, not on `hover`:
                    // pointing at a link and only then pressing `Ctrl` is the
                    // natural gesture, and it never moves the mouse.
                    if self.link_scan_at != Some((m.column, m.row)) {
                        self.link_scan_at = Some((m.column, m.row));
                        self.hover_link = self.link_at_screen(m.column, m.row);
                    }
                } else if self.link_scan_at.is_some() {
                    self.link_scan_at = None;
                    self.hover_link = None;
                }
                // Hover motion goes only to an any-motion (1003) app under the
                // cursor. Deliberately *not* counted as user input for
                // detection: hover isn't typing, and marking it would mask the
                // agent's working state while the cursor rests on the pane.
                if self.mouse_grab.is_none() {
                    if let Some((id, content)) = self.pane_content_at(m.column, m.row) {
                        if let Some(pane) = self.panes.get(&id) {
                            if let Some(seq) = hover_motion_seq(&m, content, pane.mouse_mode()) {
                                pane.send(&seq);
                            }
                        }
                    }
                }
                if self.config.layout.focus_follows_mouse
                    && self.mode == Mode::Normal
                    && !self
                        .commander
                        .as_ref()
                        .is_some_and(|commander| commander.focused)
                    && !self.views.get(&self.layout().focus).is_some_and(|view| {
                        let search = match view {
                            ViewKind::File(view) => &view.search,
                            ViewKind::Preview(view) => &view.search,
                            ViewKind::Diff(view) => &view.search,
                        };
                        // A DIFF note owns text input the same way a search box
                        // does: a focus change would send the next characters —
                        // and the Enter that saves the note — to another pane.
                        search.as_ref().is_some_and(|search| search.editing)
                            || matches!(view, ViewKind::Diff(view) if view.note_draft.is_some())
                    })
                    && self.pane_search.is_none()
                    && self.copy_mode.is_none()
                    && !self
                        .diff_agent_picker
                        .as_ref()
                        .is_some_and(|picker| picker.view == self.layout().focus)
                    && self.selection.is_none()
                    && self.mouse_grab.is_none()
                    && self.suppressed_mouse_buttons == 0
                    && self.resize_drag.is_none()
                    && self.sidebar_resize.is_none()
                    && self.dock_resize.is_none()
                    && self.diff_note_drag.is_none()
                    && self.link_press.is_none()
                {
                    if let Some((id, _)) = self.pane_content_at(m.column, m.row) {
                        if id != self.layout().focus {
                            self.focus_pane_global(id);
                        }
                    }
                }
                return;
            }
            _ => {}
        }
        let scroll: i32 = match m.kind {
            MouseEventKind::ScrollUp => -3,
            MouseEventKind::ScrollDown => 3,
            _ => 0,
        };
        let hscroll: i32 = match m.kind {
            MouseEventKind::ScrollLeft => -3,
            MouseEventKind::ScrollRight => 3,
            _ => 0,
        };
        if scroll == 0 && hscroll == 0 && !matches!(m.kind, MouseEventKind::Down(MouseButton::Left))
        {
            return; // motion / release: hover updated, nothing else to do
        }
        let (c, r) = (m.column, m.row);
        let hit = |rect: Rect| c >= rect.x && c < rect.right() && r >= rect.y && r < rect.bottom();

        if scroll != 0 || hscroll != 0 {
            // Wheel over a sidebar list scrolls it one item per notch (the next
            // render clamps the offset to the list length).
            let step = |off: usize| {
                if scroll < 0 {
                    off.saturating_sub(1)
                } else {
                    off + 1
                }
            };
            if scroll != 0 && hit(self.active_frame.workspaces_area) {
                self.workspaces_scroll = step(self.workspaces_scroll);
                return;
            }
            if scroll != 0 && hit(self.active_frame.agents_area) {
                self.agents_scroll = step(self.agents_scroll);
                return;
            }
            if scroll != 0 && hit(self.active_frame.files_area) {
                if self.files_mode == crate::diff::FilesMode::Diff {
                    self.diff_scroll_by(if scroll < 0 { -1 } else { 1 });
                } else {
                    self.file_tree.scroll = step(self.file_tree.scroll);
                }
                return;
            }
            // Wheel over a git tab scrolls its active view (docs/17).
            if scroll != 0 && self.active_is_git() && hit(self.active_frame.pane_area) {
                self.git_scroll(scroll);
                return;
            }
            // Wheel over the orchestration board scrolls its list (docs/22).
            if scroll != 0 && self.active_is_orch() && hit(self.active_frame.orch_area) {
                self.orch_scroll_by(scroll);
                return;
            }
            // Wheel over Mission Control scrolls its agent list (docs/54).
            if scroll != 0 && self.active_is_mission() && hit(self.active_frame.mission_area) {
                let n = self.mission_rows.len();
                self.mission_cursor = match scroll {
                    s if s < 0 => self.mission_cursor.saturating_sub(1),
                    _ if n > 0 => (self.mission_cursor + 1).min(n - 1),
                    _ => self.mission_cursor,
                };
                return;
            }
            // Wheel over a file view (docs/38) scrolls its content.
            if let Some((id, rect)) = self
                .active_frame
                .pane_content_rects
                .iter()
                .find(|(id, rect)| self.views.contains_key(id) && hit(*rect))
                .map(|(id, rect)| (*id, *rect))
            {
                let viewport = rect.height.saturating_sub(2) as usize;
                match self.views.get_mut(&id) {
                    Some(crate::app::ViewKind::File(v)) => {
                        let text_w = view_text_w(v, rect.width);
                        v.scroll_by(scroll, viewport, text_w);
                    }
                    Some(crate::app::ViewKind::Diff(v)) => {
                        let is_split = v.effective_split(rect.width);
                        if hscroll != 0 && !v.effective_wrap(rect.width) {
                            if hscroll < 0 {
                                v.horizontal = v.horizontal.saturating_sub(8);
                            } else {
                                v.horizontal = v.horizontal.saturating_add(8);
                            }
                            let marker_style = self.config.layout.diff_marker_style;
                            v.ensure_horizontal_visible(rect.width, marker_style, is_split);
                        } else {
                            // Scrolling down stops once the last row is in
                            // view. Heights count wrapped rows and note cards,
                            // so a long wrapped diff still reaches its end and
                            // a short one stays put. An open note editor adds
                            // rows these heights do not include.
                            let marker_style = self.config.layout.diff_marker_style;
                            let max_scroll = if scroll < 0 {
                                0
                            } else if v.note_draft.is_some() {
                                usize::MAX
                            } else {
                                let notes =
                                    crate::ui::stack_note_index(v, &self.diff.notes, rect.width);
                                let max = if is_split {
                                    crate::ui::split_max_scroll
                                } else {
                                    crate::ui::stack_max_scroll
                                };
                                max(v, &notes, viewport, rect.width, marker_style)
                            };
                            if is_split {
                                let current = v.split_row_for_stack(v.scroll);
                                let split = if scroll < 0 {
                                    current.saturating_sub(3)
                                } else {
                                    current
                                        .saturating_add(3)
                                        .min(max_scroll.max(current))
                                        .min(v.split_rows.len().saturating_sub(1))
                                };
                                if let Some(stack) = v.stack_row_for_split(split) {
                                    v.scroll = stack;
                                    v.selected = stack;
                                }
                            } else if scroll < 0 {
                                v.scroll = v.scroll.saturating_sub(3);
                                v.selected = v.scroll;
                            } else {
                                v.scroll = v
                                    .scroll
                                    .saturating_add(3)
                                    .min(max_scroll.max(v.scroll))
                                    .min(v.stack_rows.len().saturating_sub(1));
                                v.selected = v.scroll;
                            }
                        }
                    }
                    Some(crate::app::ViewKind::Preview(v)) => {
                        let key = crate::files::preview::LayoutKey {
                            width: rect.width.max(1),
                            ascii: false,
                        };
                        v.scroll_by(scroll, viewport, key);
                    }
                    None => {}
                }
                return;
            }
            // Otherwise the wheel scrolls the pane under the cursor.
            // Skip when only horizontal scroll is active — there is no
            // meaningful terminal horizontal-wheel protocol to forward.
            if scroll != 0 {
                if let Some(id) = self.active_frame.pane_at(m.column, m.row) {
                    let up = scroll < 0;
                    // Pane-local, 1-based coordinates for a forwarded mouse event.
                    let content = self.active_frame.pane_content(id);
                    // Set after the pane borrow ends: `Some(v)` writes `scroll_pane = v`.
                    let mut set_scroll: Option<Option<PaneId>> = None;
                    // Forwarding the wheel makes the app repaint; that output is the
                    // user scrolling, not the agent working (docs/07).
                    let mut scrolled_the_app = false;
                    let extending_selection = self.selection.is_some_and(|selection| {
                        selection.pane == id && selection.dragging && selection.retained.is_some()
                    });
                    let mut scrolled_selection = false;
                    if let Some(pane) = self.panes.get(&id) {
                        let mm = pane.mouse_mode();
                        if extending_selection && !pane.alt_screen() {
                            // The selection gesture owns primary-screen scrolling,
                            // even when the child reports mouse input. Its endpoints
                            // are retained-history rows, so the original anchor stays
                            // attached to the same text while the cursor extends.
                            pane.scroll(-scroll);
                            set_scroll = Some((pane.scroll_state().0 > 0).then_some(id));
                            scrolled_selection = true;
                        } else if mm.report {
                            // The app tracks the mouse (e.g. a TUI agent like Claude
                            // Code on the alternate screen) — forward the wheel so it
                            // scrolls its own transcript, exactly like a real terminal.
                            let base = content.unwrap_or(Rect::new(0, 0, 1, 1));
                            let col = m.column.saturating_sub(base.x) + 1;
                            let row = m.row.saturating_sub(base.y) + 1;
                            // Preserve the terminal protocol's one-event/one-report
                            // boundary. In particular, Windows ConPTY may coalesce
                            // rapid writes; sending duplicates here can make a TUI
                            // receive several concatenated SGR reports as one input
                            // record and reject the entire wheel action.
                            pane.send(&mouse_wheel_seq(up, col, row, mm.sgr));
                            scrolled_the_app = true;
                        } else if !pane.alt_screen() {
                            // Primary screen with real history: scroll luvus's
                            // scrollback viewport (`scroll` is -3 up / +3 down, and a
                            // positive delta scrolls up into history — so negate it).
                            pane.scroll(-scroll);
                            // Engage keyboard scroll mode while scrolled up (so the
                            // number/j/k keys work); disengage once back at live.
                            set_scroll = Some((pane.scroll_state().0 > 0).then_some(id));
                        } else if mm.alternate_scroll {
                            // The application explicitly requested alternate
                            // scrolling, so translate wheel movement into its
                            // cursor-key scroll input. Without that mode there is
                            // no host history on an alternate screen to move.
                            let seq: &[u8] = if up { b"\x1b[A" } else { b"\x1b[B" };
                            for _ in 0..scroll.abs() {
                                pane.send(seq);
                            }
                            scrolled_the_app = true;
                        }
                    }
                    if scrolled_the_app {
                        self.mark_input_for(id);
                    }
                    if let Some(v) = set_scroll {
                        self.scroll_pane = v;
                    }
                    if scrolled_selection {
                        if let Some(selection) = self.selection.as_mut() {
                            selection.scrolled = true;
                        }
                        self.update_mouse_selection_cursor(m.column, m.row);
                    }
                }
            } // scroll != 0
            return;
        }

        // The sidebar gear opens Settings.
        if self.active_frame.named_session_button_rect.is_some_and(hit) {
            self.open_named_session_menu();
            return;
        }
        if self.active_frame.settings_icon_rect.is_some_and(hit) {
            self.open_settings();
            return;
        }
        // The version number opens the changelog modal.
        if self.active_frame.version_rect.is_some_and(hit) {
            self.open_changelog();
            return;
        }
        // The `«`/`»` chevrons show/hide their sidebar — same as ⌃Space b (left)
        // / ⌃Space B (right).
        if self.active_frame.sidebar_toggle_rect.is_some_and(hit) {
            self.toggle_side(crate::app::Side::Left);
            return;
        }
        if self.active_frame.right_sidebar_toggle_rect.is_some_and(hit) {
            self.toggle_side(crate::app::Side::Right);
            return;
        }
        // Left click: close/add buttons first, then tabs → agents → ws → panes.
        if let Some(i) = self.active_frame.tab_close_at(m.column, m.row) {
            self.close_tab(i);
            return;
        }
        // The focused pane's ✕ button closes the active pane.
        if self.active_frame.pane_close_rect.is_some_and(hit) {
            self.close_pane(self.layout().focus);
            return;
        }
        // Its ⤢ button toggles zoom — the touch equivalent of `Ctrl+Space z`, so
        // a split can be expanded to fullscreen on a phone (docs/18).
        if self.active_frame.pane_zoom_rect.is_some_and(hit) {
            self.zoomed = !self.zoomed;
            return;
        }
        // Tab-bar scroll arrows: step to the previous / next tab.
        if self.active_frame.tab_prev_rect.is_some_and(hit) {
            let a = self.ws().active_tab;
            if a > 0 {
                self.switch_tab(a - 1);
            }
            return;
        }
        if self.active_frame.tab_next_rect.is_some_and(hit) {
            let a = self.ws().active_tab;
            if a + 1 < self.ws().tabs.len() {
                self.switch_tab(a + 1);
            }
            return;
        }
        if let Some(rect) = self.active_frame.new_ws_rect {
            if hit(rect) {
                self.open_folder_picker(); // "+" → choose a folder to open as a workspace
                return;
            }
        }
        if self.active_frame.workspace_clear_rect.is_some_and(hit) {
            if self.active_frame.workspace_clear_is_search {
                self.workspace_search.clear_committed();
                self.workspace_search_miss = false;
            } else {
                self.workspace_query.clear_committed();
            }
            self.sidebar_focus = Some(SidebarListFocus::Workspaces);
            self.files_focused = false;
            let rows = self.filtered_workspace_rows();
            self.align_workspace_cursor(&rows);
            return;
        }
        if self.active_frame.agent_clear_rect.is_some_and(hit) {
            if self.active_frame.agent_clear_is_search {
                self.agent_search.clear_committed();
                self.agent_search_miss = false;
            } else {
                self.agent_query.clear_committed();
            }
            self.sidebar_focus = Some(SidebarListFocus::Agents);
            self.files_focused = false;
            let rows = self.filtered_agent_targets();
            self.align_agent_cursor(&rows);
            return;
        }
        if let Some(i) = self.active_frame.tab_at(m.column, m.row) {
            if i >= self.ws().tabs.len() {
                self.new_tab(); // the "+" button
            } else {
                self.switch_tab(i);
            }
            return;
        }
        // The AGENTS All/Active filter toggle.
        if let Some((val, _)) = self
            .active_frame
            .agents_filter_rects
            .iter()
            .find(|(_, rect)| hit(*rect))
        {
            let val = *val;
            self.set_agents_filter(val);
            return;
        }
        // The "blocked in other workspaces" line jumps to a pane this scope hid,
        // rather than widening the list or cycling to a local blocked row.
        if let Some((id, _)) = self
            .active_frame
            .agents_elsewhere_rect
            .filter(|(_, rect)| hit(*rect))
        {
            self.sidebar_focus = None;
            self.focus_pane_global(id);
            return;
        }
        if let Some(id) = self.active_frame.agent_at(m.column, m.row) {
            self.sidebar_focus = None;
            self.focus_pane_global(id);
            return;
        }
        if let Some(id) = self
            .active_frame
            .automation_at(m.column, m.row)
            .map(str::to_string)
        {
            self.sidebar_focus = None;
            self.open_automation_detail(&id);
            return;
        }
        // Clicking a resumable session row reopens it into a pane.
        if let Some(i) = self.active_frame.session_at(m.column, m.row) {
            if !self.resumable.get(i).is_some_and(|session| {
                self.active_frame.session_hit_ids.get(&i) == Some(&session.session_id)
            }) {
                return;
            }
            self.sidebar_focus = None;
            self.resume_session(i);
            return;
        }
        if let Some(mode) = self.active_frame.files_mode_at(m.column, m.row) {
            self.set_files_mode(mode);
            return;
        }
        if self.active_frame.file_search_clear_rect.is_some_and(hit) {
            self.file_search.clear_committed();
            self.file_search_miss = false;
            self.file_located = None;
            self.files_focused = true;
            return;
        }
        if self.active_frame.file_filter_clear_rect.is_some_and(hit) {
            self.clear_retained_file_filter();
            self.files_focused = true;
            return;
        }
        if self.active_frame.diff_clear_rect.is_some_and(hit) {
            if self.active_frame.diff_clear_is_search {
                self.diff.list_search.clear_committed();
                self.diff.list_search_miss = false;
            } else {
                self.diff.list_query.clear_committed();
                self.diff.rebuild_rows();
            }
            self.files_focused = true;
            return;
        }
        if let Some(row) = self.active_frame.diff_row_at(m.column, m.row) {
            if !self.diff_hit_is_current(row) {
                return;
            }
            let target = if m.modifiers.contains(KeyModifiers::SHIFT) {
                crate::app::files::OpenTarget::Pane
            } else {
                crate::app::files::OpenTarget::Preview
            };
            self.files_focused = false;
            self.diff_row_activate(row, target);
            return;
        }
        // Clicking a FILES row expands/collapses a folder or opens a file (docs/38).
        // A plain click follows the `File click behavior` setting — reuse one
        // preview (the default) or open a whole tab; Shift is the permanent
        // read-only pane beside the focus, and never configurable.
        if let Some(i) = self.active_frame.file_row_at(m.column, m.row) {
            if !self.file_hit_is_current(i) {
                return;
            }
            let target = if m.modifiers.contains(KeyModifiers::SHIFT) {
                crate::app::files::OpenTarget::Pane
            } else {
                self.file_click_target()
            };
            self.file_row_activate(i, target);
            return;
        }
        // Clicking a module dock row with an action invokes it (docs/29, DOCK-4).
        if let Some((dock_id, row_i)) = self
            .active_frame
            .module_dock_at(m.column, m.row)
            .map(|(dock, row_i)| (dock.to_string(), row_i))
        {
            if let Some(row) = self
                .module_docks
                .get(&dock_id)
                .and_then(|d| d.rows.get(row_i))
                .cloned()
            {
                if let Some(action) = row.action {
                    let owner = self.module_owning_dock(&dock_id);
                    // Tell the action *which* row was clicked, so one action can
                    // serve a whole list (docs/13 §3.10).
                    let extra = vec![
                        ("LUVUS_MODULE_DOCK_ID".to_string(), dock_id.clone()),
                        ("LUVUS_MODULE_ROW_INDEX".to_string(), row_i.to_string()),
                        ("LUVUS_MODULE_ROW_TEXT".to_string(), row.text.clone()),
                        (
                            "LUVUS_MODULE_ROW_VALUE".to_string(),
                            row.value.unwrap_or(row.text),
                        ),
                    ];
                    let _ = self.module_invoke_dock_action(&action, owner.as_deref(), extra);
                }
            }
            return;
        }
        if let Some(i) = self.active_frame.workspace_at(m.column, m.row) {
            if !self
                .workspaces
                .get(i)
                .is_some_and(|ws| self.active_frame.workspace_hit_ids.get(&i) == Some(&ws.id))
            {
                return;
            }
            let tab = self.workspaces[i].active_tab;
            // A workspace without tabs has no pane to focus. Selecting it would
            // leave the active layout empty, so the click does nothing and
            // keyboard focus stays where it was.
            let Some(pane) = self.workspaces[i].tabs.get(tab).map(|tab| tab.layout.focus) else {
                return;
            };
            self.sidebar_focus = None;
            self.focus_location(i, tab, pane);
            return;
        }
        // Clicking a view-selector tab in the git tab switches section (docs/17).
        if self.active_is_git() {
            if let Some((s, _)) = self
                .active_frame
                .git_section_rects
                .iter()
                .find(|(_, rect)| hit(*rect))
            {
                let s = *s;
                self.git_click_section(s);
                return;
            }
            // The Status view's contributors "show more / show less" row toggles
            // the list between the meaningful-only default and every author.
            if self
                .active_git()
                .and_then(|g| g.contributors_more_rect)
                .is_some_and(hit)
            {
                self.git_toggle_contributors();
                return;
            }
            // Clicking a file row in the Status section opens its diff.
            if let Some((path, staged)) = self.git_status_file_at(m.column, m.row) {
                self.git_open_status_diff_with(Some((path, staged)));
                return;
            }
            // Clicking a list row opens its detail in-tab (docs/17) — commit `git
            // show`, PR panel, or issue detail. `esc` goes back to the list.
            if let Some(idx) = self.git_list_row_at(m.column, m.row) {
                self.git_click_row(idx);
                return;
            }
        }
        // ORCH controls use renderer-owned stable geometry. A double click is
        // the mouse equivalent of Enter and jumps to the task's worker pane.
        if self.active_is_orch() {
            let target = self
                .active_frame
                .orch_hits
                .iter()
                .find(|(_, rect)| hit(*rect))
                .map(|(target, _)| target.clone());
            if let Some(OrchHit::Task(id)) = target {
                let now = Instant::now();
                let double = self.orch_last_click.take().is_some_and(|(previous, when)| {
                    previous == id && now.duration_since(when) <= DOUBLE_CLICK
                });
                if double {
                    self.orch_jump_to_task(&id);
                } else {
                    self.orch_select_task(&id);
                    self.orch_last_click = Some((id, now));
                }
            } else if let Some(OrchHit::Automation(id)) = target {
                let now = Instant::now();
                let double = self.orch_last_click.take().is_some_and(|(previous, when)| {
                    previous == id && now.duration_since(when) <= DOUBLE_CLICK
                });
                if self.orch_select_automation(&id) {
                    if double {
                        self.open_automation_detail(&id);
                    } else {
                        self.orch_last_click = Some((id, now));
                    }
                }
            } else if let Some(target) = target {
                self.orch_last_click = None;
                self.orch_activate_hit(target);
            }
            return;
        }
        // Mission Control mouse controls use geometry published by its renderer,
        // so responsive rows select the same stable item shown on screen.
        if self.active_is_mission() {
            // A click dismisses an open overlay (detail / answer) rather than
            // acting behind it.
            if self.mission_detail.take().is_some() || self.mission_answer.take().is_some() {
                return;
            }
            if self.active_frame.mission_refresh_rect.is_some_and(hit) {
                self.request_mission_usage_refresh();
                return;
            }
            if let Some((scope, _)) = self
                .active_frame
                .mission_scope_rects
                .iter()
                .find(|(_, rect)| hit(*rect))
            {
                self.set_mission_scope(*scope);
                return;
            }
            if let Some((id, _)) = self
                .active_frame
                .mission_automation_rects
                .iter()
                .find(|(_, rect)| hit(*rect))
            {
                let id = id.clone();
                self.open_automation_detail(&id);
                return;
            }
            let row = self
                .active_frame
                .mission_row_rects
                .iter()
                .find(|(_, rect)| hit(*rect))
                .map(|(index, _)| *index);
            if let Some(index) = row.filter(|index| *index < self.mission_rows.len()) {
                self.mission_cursor = index;
            }
            return;
        }
        if let Some(id) = self.active_frame.pane_at(m.column, m.row) {
            self.focus_pane_global(id);
        }
    }

    /// Scroll the focused pane's scrollback for a fixed prefix key (PageUp/Down
    /// a page at a time, Home/End to the top / live bottom).
    fn scroll_focused_pane(&mut self, code: KeyCode) {
        self.search_flash = None; // scrolling dismisses the search-jump marker
        let focus = self.layout().focus;
        // A "page" is the visible content height minus one row of overlap.
        let page = self
            .active_frame
            .pane_content(focus)
            .map(|r| r.height.saturating_sub(1).max(1) as i32)
            .unwrap_or(10);
        if let Some(p) = self.focused() {
            match code {
                KeyCode::PageUp => p.scroll(page),
                KeyCode::PageDown => p.scroll(-page),
                KeyCode::Home => p.scroll_to_top(),
                KeyCode::End => p.scroll_to_bottom(),
                _ => {}
            }
        }
    }

    /// The focused pane's content height minus one row — a "page" for scrolling.
    fn focused_page(&self) -> i32 {
        let focus = self.layout().focus;
        self.active_frame
            .pane_content(focus)
            .map(|r| r.height.saturating_sub(1).max(1) as i32)
            .unwrap_or(10)
    }

    /// Enter keyboard scroll mode on the focused pane, scrolling up `lines` to
    /// start. Returns false (no-op) for an alt-screen pane — its history isn't in
    /// luvus's scrollback, so the app owns scrolling there.
    fn enter_scroll_mode(&mut self, lines: i32) -> bool {
        let id = self.layout().focus;
        match self.panes.get(&id) {
            Some(p) if !p.alt_screen() => {
                p.scroll(lines);
                self.scroll_pane = Some(id);
                true
            }
            _ => false,
        }
    }

    /// Handle one key while in keyboard scroll mode; always consumes it. Plain
    /// keys navigate the focused pane's scrollback and never reach the agent:
    /// `j`/`k`/arrows = lines, `f`/`b`/Space/PageUp/Down = pages, `g`/`G` =
    /// top/live, `1`–`9` = jump (1 oldest … 9 newest), `/` = pane-local search,
    /// and `0`/`G`/`q`/`Esc`/typing = back to live. See [`App::scroll_pane`].
    /// Keyboard resize mode (docs/27, RESIZE-3): arrows / `hjkl` resize the
    /// focused pane, `=`/`0` equalize, anything else (`Esc`/`Enter`/`q`/…) exits.
    fn handle_resize_mode_key(&mut self, key: KeyEvent) -> bool {
        use ratatui::crossterm::event::KeyModifiers;
        const STEP: i16 = 3;
        let big = key.modifiers.contains(KeyModifiers::SHIFT)
            || matches!(key.code, KeyCode::Char('H' | 'J' | 'K' | 'L'));
        let step = if big { STEP * 2 } else { STEP };
        let dir = match key.code {
            KeyCode::Left | KeyCode::Char('h' | 'H') => Some(Dir::Left),
            KeyCode::Down | KeyCode::Char('j' | 'J') => Some(Dir::Down),
            KeyCode::Up | KeyCode::Char('k' | 'K') => Some(Dir::Up),
            KeyCode::Right | KeyCode::Char('l' | 'L') => Some(Dir::Right),
            _ => None,
        };
        if let Some(dir) = dir {
            let area = self.active_frame.pane_area;
            self.layout_mut().resize_focused(area, dir, step);
            return true;
        }
        if matches!(key.code, KeyCode::Char('=' | '+' | '0')) {
            self.layout_mut().equalize();
            return true;
        }
        // Esc / Enter / q / the prefix / any other key leaves resize mode.
        self.mode = Mode::Normal;
        true
    }

    fn pane_search_owner_is_active(&self) -> bool {
        self.pane_search
            .as_ref()
            .is_none_or(|search| match search.owner {
                super::search::PaneSearchOwner::Scroll => self.scroll_pane == Some(search.pane),
                super::search::PaneSearchOwner::Copy => {
                    self.copy_mode.is_some_and(|copy| copy.pane == search.pane)
                }
            })
    }

    fn cancel_orphaned_pane_search(&mut self) {
        if !self.pane_search_owner_is_active() {
            self.cancel_pane_search();
        }
    }

    fn begin_pane_search(&mut self, pane: PaneId, owner: super::search::PaneSearchOwner) {
        let saved_scroll = self
            .panes
            .get(&pane)
            .map(|pane| pane.scroll_state().0)
            .unwrap_or(0);
        self.search_flash = None;
        self.pane_search = Some(super::search::PaneSearch {
            pane,
            owner,
            local: crate::search::local::LocalSearch::editing(),
            saved_scroll,
        });
    }

    fn refresh_pane_search_matches(&mut self) {
        let Some((pane_id, query, case_sensitive)) = self
            .pane_search
            .as_ref()
            .map(|search| (search.pane, search.query.clone(), search.case_sensitive))
        else {
            return;
        };
        let mut matches = Vec::new();
        let mut truncated = false;
        if let (Some(pane), Some(matcher)) = (
            self.panes.get(&pane_id),
            crate::search::local::LiteralMatcher::new(&query, case_sensitive),
        ) {
            pane.try_for_each_retained_row(&mut |row, _history, _row_count, line| {
                if truncated {
                    return std::ops::ControlFlow::Break(());
                }
                let remaining = crate::search::local::LOCAL_MATCH_CAP.saturating_sub(matches.len());
                if remaining == 0 {
                    truncated = matcher.has_match(line);
                    return if truncated {
                        std::ops::ControlFlow::Break(())
                    } else {
                        std::ops::ControlFlow::Continue(())
                    };
                }
                let (row_matches, row_truncated) = matcher.spans(line, remaining);
                matches.extend(row_matches.into_iter().map(|search_match| {
                    super::search::PaneSearchMatch {
                        row,
                        col: search_match.column,
                        width: search_match.width,
                    }
                }));
                truncated = row_truncated;
                if truncated {
                    std::ops::ControlFlow::Break(())
                } else {
                    std::ops::ControlFlow::Continue(())
                }
            });
        }
        let origin = match self.pane_search.as_ref().map(|search| search.owner) {
            Some(super::search::PaneSearchOwner::Copy) => self
                .copy_mode
                .filter(|copy| copy.pane == pane_id)
                .map(|copy| copy.cursor)
                .unwrap_or((0, 0)),
            _ => (
                self.panes
                    .get(&pane_id)
                    .map(|pane| {
                        let (scroll, history) = pane.scroll_state();
                        history.saturating_sub(scroll)
                    })
                    .unwrap_or(0),
                0,
            ),
        };
        let current = crate::search::local::first_at_or_after(&matches, origin, |search_match| {
            (search_match.row, search_match.col)
        });
        if let Some(search) = self.pane_search.as_mut() {
            search.replace_matches(matches, current, truncated);
        }
    }

    fn commit_pane_search(&mut self) {
        let Some(query) = self.pane_search.as_ref().map(|search| search.query.clone()) else {
            return;
        };
        if query.is_empty() {
            self.pane_search = None;
            return;
        }
        if let Some(search) = self.pane_search.as_mut() {
            search.commit();
        }
        self.refresh_pane_search_matches();
        self.reveal_current_pane_search_match();
    }

    fn toggle_pane_search_case(&mut self) {
        let committed = self
            .pane_search
            .as_mut()
            .is_some_and(|search| search.toggle_case());
        if committed {
            self.refresh_pane_search_matches();
            self.reveal_current_pane_search_match();
        }
    }

    fn reveal_current_pane_search_match(&mut self) {
        let target = self.pane_search.as_ref().and_then(|search| {
            search.matches.get(search.current).map(|search_match| {
                (
                    search.pane,
                    search.owner,
                    search_match.row,
                    search_match.col,
                )
            })
        });
        if let Some((pane_id, owner, row, col)) = target {
            if owner == super::search::PaneSearchOwner::Copy {
                if let Some(copy) = self.copy_mode.as_mut().filter(|copy| copy.pane == pane_id) {
                    copy.cursor = (row, col);
                    copy.pending_count = 0;
                    self.reveal_copy_cursor();
                }
            } else if let Some(pane) = self.panes.get(&pane_id) {
                let history = pane.scroll_state().1;
                pane.scroll_to(history.saturating_sub(row));
            }
        }
        self.search_flash = None;
    }

    fn step_pane_search(&mut self, forward: bool) {
        let Some(search) = self.pane_search.as_mut() else {
            return;
        };
        if search.step(forward) {
            self.reveal_current_pane_search_match();
        }
    }

    pub(super) fn cancel_pane_search(&mut self) {
        if let Some(search) = self.pane_search.take() {
            if search.owner == super::search::PaneSearchOwner::Scroll {
                if let Some(pane) = self.panes.get(&search.pane) {
                    pane.scroll_to(search.saved_scroll);
                }
            }
        }
        self.search_flash = None;
    }

    fn handle_pane_search_key(&mut self, key: KeyEvent) -> bool {
        let Some((editing, owner)) = self
            .pane_search
            .as_ref()
            .map(|search| (search.editing, search.owner))
        else {
            return false;
        };
        match key.code {
            KeyCode::Esc => self.cancel_pane_search(),
            KeyCode::Enter if editing => self.commit_pane_search(),
            KeyCode::Enter | KeyCode::Char('y')
                if !editing && owner == super::search::PaneSearchOwner::Copy =>
            {
                self.pane_search = None;
                self.finish_copy_mode();
            }
            KeyCode::Char('q') if !editing && owner == super::search::PaneSearchOwner::Copy => {
                self.pane_search = None;
                self.cancel_copy_mode();
            }
            KeyCode::Char('i') if super::keys::is_ctrl_chord(key.modifiers) => {
                // A held toggle must not flap between the two case modes.
                if !super::is_key_repeat(&key) {
                    self.toggle_pane_search_case();
                }
            }
            KeyCode::Char('u') if super::keys::is_ctrl_chord(key.modifiers) => {
                if let Some(search) = self.pane_search.as_mut() {
                    search.clear();
                }
                self.search_flash = None;
            }
            KeyCode::Backspace if editing => {
                if let Some(search) = self.pane_search.as_mut() {
                    search.backspace();
                }
            }
            KeyCode::Char('n') if !editing => self.step_pane_search(true),
            KeyCode::Char('N') if !editing => self.step_pane_search(false),
            KeyCode::Char(ch) if editing && !super::keys::is_ctrl_chord(key.modifiers) => {
                if let Some(search) = self.pane_search.as_mut() {
                    search.push(ch);
                }
            }
            _ => {}
        }
        true
    }

    fn handle_scroll_mode_key(&mut self, key: KeyEvent) -> bool {
        let Some(id) = self.scroll_pane else {
            return false;
        };
        if self.pane_search.is_some() {
            return self.handle_pane_search_key(key);
        }
        let page = self.focused_page();
        if key.code == KeyCode::Char('/') {
            self.begin_pane_search(id, super::search::PaneSearchOwner::Scroll);
            return true;
        }
        let mut exit = false;
        let mut forward = false;
        if let Some(pane) = self.panes.get(&id) {
            match key.code {
                KeyCode::Char('k') | KeyCode::Up => pane.scroll(1),
                KeyCode::Char('j') | KeyCode::Down => pane.scroll(-1),
                KeyCode::Char('b') | KeyCode::PageUp => pane.scroll(page),
                KeyCode::Char('f') | KeyCode::Char(' ') | KeyCode::PageDown => pane.scroll(-page),
                KeyCode::Char('g') | KeyCode::Home => pane.scroll_to_top(),
                KeyCode::Char('G') | KeyCode::End => {
                    pane.scroll_to_bottom();
                    exit = true;
                }
                KeyCode::Char(d @ '0'..='9') => {
                    let digit = d as i32 - '0' as i32;
                    let (cur, len) = pane.scroll_state();
                    // 1 = oldest (top of history) … 9 = newest; 0 = live bottom.
                    let target = if digit == 0 {
                        0
                    } else {
                        len as i32 * (10 - digit) / 9
                    };
                    pane.scroll(target - cur as i32);
                    if digit == 0 {
                        exit = true;
                    }
                }
                KeyCode::Char('q') | KeyCode::Esc | KeyCode::Enter => {
                    pane.scroll_to_bottom();
                    exit = true;
                }
                _ => {
                    // Any other key leaves scroll mode (snap to live) and is
                    // forwarded, so typing to the agent resumes with no lost key.
                    // The pane owns its later Repeat/Release like any Press.
                    pane.scroll_to_bottom();
                    exit = true;
                    forward = true;
                }
            }
        } else {
            exit = true; // the pane vanished
        }
        if exit {
            self.cancel_pane_search();
            self.scroll_pane = None;
        }
        if forward {
            self.forward_key_to_pane_preserving_scroll(id, key);
        }
        true
    }

    /// Begin keyboard copy mode at the visible viewport's top-left cell. The
    /// selection uses absolute history rows, so scrolling cannot invalidate it.
    pub(super) fn begin_copy_mode(&mut self) -> bool {
        let id = self.layout().focus;
        let Some(pane) = self.panes.get(&id) else {
            return false;
        };
        let (offset, history) = pane.scroll_state();
        self.clear_selection();
        self.cancel_pane_search();
        self.scroll_pane = None;
        self.copy_mode = Some(CopyMode {
            pane: id,
            anchor: (history.saturating_sub(offset), 0),
            cursor: (history.saturating_sub(offset), 0),
            saved_scroll: offset,
            pending_count: 0,
        });
        true
    }

    /// Leave copy mode without copying, returning to the exact viewport where
    /// it began. This is intentionally different from regular scroll mode,
    /// whose cancel action returns to live output.
    fn cancel_copy_mode(&mut self) {
        if let Some(copy) = self.copy_mode.take() {
            if let Some(pane) = self.panes.get(&copy.pane) {
                pane.scroll_to(copy.saved_scroll);
            }
        }
    }

    /// Keep a copy cursor on screen. The engine's offset is measured from the
    /// live bottom while copy coordinates are measured from retained-history
    /// top, hence `history - row` for the target offset.
    fn reveal_copy_cursor(&mut self) {
        let Some(copy) = self.copy_mode else {
            return;
        };
        let Some(pane) = self.panes.get(&copy.pane) else {
            self.copy_mode = None;
            return;
        };
        let (offset, history) = pane.scroll_state();
        let height = self
            .active_frame
            .pane_content(copy.pane)
            .map(|rect| rect.height.max(1) as usize)
            .unwrap_or(1);
        let top = history.saturating_sub(offset);
        let bottom = top.saturating_add(height.saturating_sub(1));
        let target_top = if copy.cursor.0 < top {
            copy.cursor.0
        } else if copy.cursor.0 > bottom {
            copy.cursor.0.saturating_add(1).saturating_sub(height)
        } else {
            return;
        };
        pane.scroll_to(history.saturating_sub(target_top));
    }

    /// Copy the keyboard selection by the same clipboard queue as drag-to-copy.
    pub(super) fn finish_copy_mode(&mut self) {
        let Some(copy) = self.copy_mode.take() else {
            return;
        };
        let text = self
            .panes
            .get(&copy.pane)
            .and_then(|pane| pane.retained_selection_text(copy.ordered()))
            .and_then(finish_selected_text);
        if let Some(text) = text {
            self.pending_clipboard = Some(text);
        }
        // A selection copy returns to a live terminal, so the next key is
        // immediately visible where the child expects it.
        if let Some(pane) = self.panes.get(&copy.pane) {
            pane.scroll_to_bottom();
        }
    }

    /// Copy-mode navigation starts from the configured prefix command, then hjkl/arrows, word jumps,
    /// page keys, Home/End, and g/G move the visual selection; y copies it.
    ///
    /// Motions take vim's count prefix (`12j`), `e` jumps to a word end, and
    /// `Ctrl+D`/`Ctrl+U` move by half a page. Anything unrecognised is swallowed
    /// rather than forwarded, so a stray key can never reach the selected program.
    fn handle_copy_mode_key(&mut self, key: KeyEvent) -> bool {
        if self.pane_search.is_some() {
            return self.handle_pane_search_key(key);
        }
        let Some(mut copy) = self.copy_mode else {
            return false;
        };
        if key.code == KeyCode::Char('/') {
            self.begin_pane_search(copy.pane, super::search::PaneSearchOwner::Copy);
            return true;
        }
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
            self.cancel_copy_mode();
            return true;
        }
        if matches!(key.code, KeyCode::Char('y') | KeyCode::Enter) {
            self.finish_copy_mode();
            return true;
        }
        if matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V')) {
            copy.anchor = copy.cursor;
            copy.pending_count = 0;
            self.copy_mode = Some(copy);
            return true;
        }
        let Some(pane) = self.panes.get(&copy.pane) else {
            self.cancel_copy_mode();
            return true;
        };
        let row_count = pane.retained_row_count();
        if row_count == 0 {
            self.cancel_copy_mode();
            return true;
        }
        // Vim's count prefix, after the pane checks above: a digit must not keep
        // copy mode alive on a pane that has gone away. `0` joins a count already
        // being typed; on its own it keeps its older meaning of "first column",
        // so no existing key changes.
        if let KeyCode::Char(typed @ '0'..='9') = key.code {
            let digit = typed as usize - '0' as usize;
            if digit != 0 || copy.pending_count > 0 {
                copy.push_count_digit(digit);
                self.copy_mode = Some(copy);
                return true;
            }
        }
        let last_row = row_count.saturating_sub(1);
        let page = self.focused_page() as usize;
        let half_page = page.div_ceil(2).max(1);
        let count = copy.count();
        let rows = |per: usize| count.saturating_mul(per);
        // A count turns `g`/`G` into vim's absolute line jump. The rows a user
        // counts are 1-based, so `5G` is index 4. Read the raw count beside
        // `count` above, never through `copy`, so both derive from one snapshot.
        let explicit = copy.pending_count;
        let counted_row = |n: usize| n.saturating_sub(1).min(last_row);
        let ctrl = super::keys::is_ctrl_chord(key.modifiers);
        match key.code {
            // The only chords copy mode reads. Guarded so bare `d`/`u` stay unbound
            // instead of silently becoming half-page motions.
            KeyCode::Char('d') if ctrl => {
                copy.cursor.0 = copy.cursor.0.saturating_add(rows(half_page)).min(last_row)
            }
            KeyCode::Char('u') if ctrl => {
                copy.cursor.0 = copy.cursor.0.saturating_sub(rows(half_page))
            }
            KeyCode::Left | KeyCode::Char('h') => {
                copy.cursor.1 = copy.cursor.1.saturating_sub(count)
            }
            KeyCode::Right | KeyCode::Char('l') => {
                let last = pane
                    .retained_row_layout(copy.cursor.0)
                    .map_or(0, |layout| layout.last_column());
                copy.cursor.1 = copy.cursor.1.saturating_add(count).min(last);
            }
            KeyCode::Up | KeyCode::Char('k') => copy.cursor.0 = copy.cursor.0.saturating_sub(count),
            KeyCode::Down | KeyCode::Char('j') => {
                copy.cursor.0 = copy.cursor.0.saturating_add(count).min(last_row)
            }
            KeyCode::PageUp | KeyCode::Char('b') => {
                copy.cursor.0 = copy.cursor.0.saturating_sub(rows(page))
            }
            KeyCode::PageDown | KeyCode::Char(' ') | KeyCode::Char('f') => {
                copy.cursor.0 = copy.cursor.0.saturating_add(rows(page)).min(last_row)
            }
            KeyCode::Home | KeyCode::Char('g') => copy.cursor.0 = counted_row(explicit),
            KeyCode::End | KeyCode::Char('G') => {
                copy.cursor.0 = if explicit > 0 {
                    counted_row(explicit)
                } else {
                    last_row
                }
            }
            KeyCode::Char('0') => copy.cursor.1 = 0,
            KeyCode::Char('$') => {
                copy.cursor.1 = pane
                    .retained_row_layout(copy.cursor.0)
                    .map_or(0, |layout| layout.last_column())
            }
            KeyCode::Char('w') => {
                copy.cursor = repeat_motion(count, copy.cursor, |at| {
                    copy_word_forward(row_count, |row| pane.retained_row_layout(row), at)
                })
            }
            KeyCode::Char('e') => {
                copy.cursor = repeat_motion(count, copy.cursor, |at| {
                    copy_word_end(row_count, |row| pane.retained_row_layout(row), at)
                })
            }
            KeyCode::Char('B') => {
                copy.cursor = repeat_motion(count, copy.cursor, |at| {
                    copy_word_back(|row| pane.retained_row_layout(row), at)
                })
            }
            _ => {
                // An unrecognised key aborts the pending count the way vim does, so
                // a mistyped chord cannot silently multiply the next motion.
                copy.pending_count = 0;
                self.copy_mode = Some(copy);
                return true;
            }
        }
        copy.pending_count = 0;
        copy.cursor.1 = copy.cursor.1.min(
            pane.retained_row_layout(copy.cursor.0)
                .map_or(0, |layout| layout.last_column()),
        );
        self.copy_mode = Some(copy);
        self.reveal_copy_cursor();
        true
    }

    /// The pane whose **content** rect covers terminal cell `(x, y)`.
    /// Try to forward a button press at the event's position into a
    /// mouse-tracking pane app. On success: focuses the pane, snaps its
    /// viewport live, records the grab — the pressed button with its modifier
    /// bits, plus the app's drag/SGR flags — so the rest of the gesture is
    /// **lock-free** (one engine lock per gesture, at press), and sends the
    /// press. Returns whether the press was forwarded.
    fn begin_mouse_forward(
        &mut self,
        m: &ratatui::crossterm::event::MouseEvent,
        base_btn: u16,
    ) -> bool {
        let Some((id, _)) = self.pane_content_at(m.column, m.row) else {
            return false;
        };
        let Some(pane) = self.panes.get(&id) else {
            return false;
        };
        let mm = pane.mouse_mode();
        if !mm.report {
            return false;
        }
        pane.scroll_to_bottom(); // the app's coordinates are the live screen's
        self.focus_pane_global(id);
        let g = crate::app::MouseGrab {
            pane: id,
            button: match m.kind {
                ratatui::crossterm::event::MouseEventKind::Down(button) => button,
                _ => return false,
            },
            btn: base_btn + mouse_mod_bits(m.modifiers),
            drag: mm.drag,
            sgr: mm.sgr,
            last: (1, 1),
        };
        self.mouse_grab = Some(g);
        self.send_grabbed_mouse(g, MouseSeq::Press, m.column, m.row);
        true
    }

    /// Send one event of a forwarded gesture using the grab's cached flags —
    /// no engine lock. Coordinates are translated to pane-local 1-based cells,
    /// clamped into the pane's content so a drag that wanders outside still
    /// reports sane positions. Counts as user input for detection, like the
    /// forwarded wheel.
    fn send_grabbed_mouse(&mut self, g: crate::app::MouseGrab, kind: MouseSeq, x: u16, y: u16) {
        let content = self.active_frame.pane_content(g.pane);
        let Some((cell, bytes)) = grab_event_seq(&g, kind, x, y, content) else {
            return;
        };
        if let Some(pane) = self.panes.get(&g.pane) {
            pane.send(&bytes);
        }
        self.mark_input_for(g.pane);
        // Remember where the child last saw this gesture, for a release that
        // arrives after the pane has left the screen.
        if let Some(active) = self.mouse_grab.as_mut() {
            if active.pane == g.pane && active.button == g.button {
                active.last = cell;
            }
        }
    }

    /// `pub(super)` so the resize hit-test in `app` can share this exact rule:
    /// a cell inside a pane's content belongs to the pane, never to a divider.
    pub(super) fn pane_content_at(&self, x: u16, y: u16) -> Option<(PaneId, Rect)> {
        self.active_frame.pane_content_at(x, y)
    }

    /// Map one visible terminal cell into the pane's retained-history space.
    /// Native file and diff views intentionally stay in screen coordinates.
    fn retained_selection_point(
        &self,
        pane: PaneId,
        content: Rect,
        x: u16,
        y: u16,
    ) -> Option<(usize, usize)> {
        if self.views.contains_key(&pane) {
            return None;
        }
        let pane = self.panes.get(&pane)?;
        let (visible_top, row_count) = pane.retained_viewport()?;
        if row_count == 0 {
            return None;
        }
        let row = visible_top
            .saturating_add(y.saturating_sub(content.y) as usize)
            .min(row_count.saturating_sub(1));
        let col = x
            .saturating_sub(content.x)
            .min(content.width.saturating_sub(1)) as usize;
        Some((row, col))
    }

    /// Move the visible cursor endpoint and, for terminal panes, resolve that
    /// cell against the viewport *now*. The retained anchor is never rewritten.
    fn update_mouse_selection_cursor(&mut self, x: u16, y: u16) {
        let Some(selection) = self.selection else {
            return;
        };
        let content = selection.content;
        let screen = (
            x.clamp(content.x, content.right().saturating_sub(1)),
            y.clamp(content.y, content.bottom().saturating_sub(1)),
        );
        let retained = selection.retained.and_then(|_| {
            self.retained_selection_point(selection.pane, content, screen.0, screen.1)
        });
        if let Some(selection) = self.selection.as_mut() {
            selection.cursor = screen;
            if let (Some(cursor), Some(retained)) = (retained, selection.retained.as_mut()) {
                retained.cursor = cursor;
            }
        }
    }

    /// Extract the current selection's text from the pane's grid (linear, with
    /// trailing blanks trimmed). `None` for a click without a drag or empty text.
    pub(crate) fn selection_text(&self) -> Option<String> {
        let sel = self.selection?;
        if !sel.has_range() {
            return None;
        }
        // A file-view leaf (docs/38) has no VT grid — pull the selected text from
        // its rendered lines instead, so drag-to-copy works just like a pane.
        if let Some(crate::app::ViewKind::File(v)) = self.views.get(&sel.pane) {
            return crate::files::selection_text(v, sel.content, sel.ordered());
        }
        if let Some(crate::app::ViewKind::Preview(view)) = self.views.get(&sel.pane) {
            return super::preview::selection_text(
                view,
                sel.content,
                sel.ordered(),
                self.active_frame.compact,
            );
        }
        if let Some(selection) = sel.retained {
            let range = selection.ordered();
            return self
                .panes
                .get(&sel.pane)?
                .retained_selection_text(range)
                .and_then(finish_selected_text);
        }
        let ((sx, sy), (ex, ey)) = sel.ordered();
        let (cx, cy) = (sel.content.x, sel.content.y);
        self.panes
            .get(&sel.pane)?
            .visible_selection_text((
                (
                    (sy as usize).saturating_sub(cy as usize),
                    (sx as usize).saturating_sub(cx as usize),
                ),
                (
                    (ey as usize).saturating_sub(cy as usize),
                    (ex as usize).saturating_sub(cx as usize),
                ),
            ))
            .and_then(finish_selected_text)
    }

    /// Copy the path, URL, or word under screen cell (`col`, `row`) to the
    /// clipboard and highlight it — the double-click gesture. A path or URL is
    /// copied as its full raw token (`src/main.rs:42:7` verbatim, a soft-wrapped
    /// path rejoined); anything else falls back to the whitespace-delimited word,
    /// and a whitespace or empty cell copies nothing. Returns whether it copied.
    ///
    /// Uses the pure [`crate::links::link_at`], not [`Self::link_at_screen`]:
    /// copying doesn't need the file to exist, so a `pwd` directory or a
    /// not-yet-created path still copies.
    fn copy_token_at(&mut self, col: u16, row: u16) -> bool {
        let Some((pane, content)) = self.pane_content_at(col, row) else {
            return false;
        };
        let rows = match self.views.get(&pane) {
            Some(crate::app::ViewKind::File(view)) => {
                let Some(rows) = crate::files::token_rows(view, content, self.active_frame.compact)
                else {
                    return false;
                };
                align_plain_rows(rows)
            }
            Some(crate::app::ViewKind::Preview(view)) => {
                let Some(rows) =
                    super::preview::token_rows(view, content, self.active_frame.compact)
                else {
                    return false;
                };
                align_plain_rows(rows)
            }
            // DIFF owns its source-cell clicks for review and note selection.
            // Do not route it through generic word copying.
            Some(crate::app::ViewKind::Diff(_)) => return false,
            None => {
                let Some(p) = self.panes.get(&pane) else {
                    return false;
                };
                let Ok(engine) = p.engine.lock() else {
                    return false;
                };
                // Cell-aligned rows: a wide glyph before the token would otherwise
                // shift `gcol` off the intended character (and its highlight).
                engine.visible_rows_aligned()
            }
        };
        let (gcol, grow) = (col - content.x, row - content.y);
        let (text, spans) = match copy_link_at_grid(&rows, gcol, grow) {
            Some(pair) => pair,
            None => match word_at_grid(&rows, gcol, grow) {
                Some(pair) => pair,
                None => return false,
            },
        };
        if text.is_empty() {
            return false;
        }
        // Highlight exactly the copied cells: from the first covered cell to the
        // last, which for a rejoined soft-wrapped path runs through the full rows
        // between them (the same reading-order rule `Selection` copies with). The
        // highlight is transient (screen coordinates, cleared after copy or the
        // next click), so it carries no retained-history span.
        if let (Some(first), Some(last)) = (spans.first(), spans.last()) {
            self.selection = Some(Selection {
                pane,
                content,
                anchor: (content.x + first.1, content.y + first.0),
                cursor: (content.x + last.2.saturating_sub(1), content.y + last.0),
                retained: None,
                scrolled: false,
                dragging: false,
            });
        }
        self.pending_clipboard = Some(text);
        self.schedule_copy_highlight_clear();
        true
    }

    /// Show a transient toast (e.g. "Copied") bottom-center for ~1.4s.
    /// Open the "what's running here?" overlay for `id`, snapshotting the pane's
    /// process tree from the OS. Shelling out to `ps` is why this happens on the
    /// click and not per frame.
    pub fn open_cmd_inspect(&mut self, id: PaneId) {
        let Some(pane) = self.panes.get(&id) else {
            return;
        };
        let cwd = pane.cwd.clone();
        let pid = pane.child_pid.load(std::sync::atomic::Ordering::SeqCst);
        let names_only = pane
            .resume()
            .lock()
            .map_or(true, |resume| resume.hide_process_arguments());
        let procs = if pid != 0 {
            ensure_process_tree_root(
                pid,
                &pane.command,
                crate::platform::inspect_process_tree(pid, names_only),
            )
        } else {
            Vec::new()
        };
        self.cmd_inspect = Some(CmdInspect {
            pane: id,
            cwd,
            procs,
            scroll: 0,
        });
    }

    /// Re-read the process tree for the open overlay (`r`), so a long-running
    /// command's progress is visible without reopening.
    pub fn refresh_cmd_inspect(&mut self) {
        if let Some(c) = self.cmd_inspect.as_ref() {
            let id = c.pane;
            let scroll = c.scroll;
            self.open_cmd_inspect(id);
            if let Some(c) = self.cmd_inspect.as_mut() {
                c.scroll = scroll;
            }
        }
    }

    pub fn close_cmd_inspect(&mut self) {
        self.cmd_inspect = None;
    }

    /// The link under screen cell (`col`, `row`), **resolved**, if the cursor is
    /// over a pane and what it found is real.
    ///
    /// Takes the pane's VT engine lock, so it runs only on a deliberate gesture
    /// (`Ctrl` held, or a `Ctrl`+press) and never on plain mouse motion.
    pub fn link_at_screen(&self, col: u16, row: u16) -> Option<HoverLink> {
        let (pane, content) = self.pane_content_at(col, row)?;
        let rows = {
            let engine = self.panes.get(&pane)?.engine.lock().ok()?;
            // Cell-aligned rows so a wide glyph before the link doesn't shift the
            // column the underline lands on (or which cells Ctrl-click opens).
            engine.visible_rows_aligned()
        };
        let grid_col = col - content.x;
        let grid_row = row - content.y;

        // OSC 8 carries an authoritative target which can differ from the label
        // Claude and other terminal programs render. Preserve it rather than
        // reclassifying a visible filename as a website. An unsupported or
        // malformed target is deliberately inert and never falls back to the
        // label, since that would undo the safety boundary.
        if let Some(hyperlink) = rows.hyperlink_at(grid_row, grid_col) {
            let uri = hyperlink.uri();
            let visible = crate::links::link_at(rows.rows(), grid_col, grid_row);
            let line = visible.as_ref().and_then(|link| match &link.hit {
                crate::links::Hit::Path { line, .. } => *line,
                crate::links::Hit::Url(_) => None,
            });
            let (hit, target) = if let Some(path) = crate::links::file_uri_path(uri) {
                if !path.is_file() {
                    return None;
                }
                (
                    crate::links::Hit::Path {
                        raw: uri.to_string(),
                        text: path.to_string_lossy().into_owned(),
                        line,
                    },
                    LinkTarget::File { path, line },
                )
            } else if crate::platform::is_openable_url(uri) {
                (
                    crate::links::Hit::Url(uri.to_string()),
                    LinkTarget::Url(uri.to_string()),
                )
            } else {
                return None;
            };
            let link = crate::links::Link {
                hit,
                spans: hyperlink.spans().to_vec(),
            };
            return Some(HoverLink { pane, link, target });
        }

        let link = crate::links::link_at(rows.rows(), grid_col, grid_row)?;
        let target = match &link.hit {
            crate::links::Hit::Url(u) => {
                crate::platform::is_openable_url(u).then(|| LinkTarget::Url(u.clone()))?
            }
            // A file on disk wins over a domain, which is what settles the genuine
            // ambiguity: `main.rs` and `README.md` are also valid domains (`.rs`
            // is Serbia, `.md` Moldova), so in a repo they open as files and
            // elsewhere they simply stay inert.
            crate::links::Hit::Path { raw, text, line } => {
                match self.resolve_pane_path(pane, text) {
                    Some(path) => LinkTarget::File { path, line: *line },
                    None => {
                        let url = crate::links::domain_url(crate::links::as_domain(raw)?);
                        crate::platform::is_openable_url(&url).then_some(LinkTarget::Url(url))?
                    }
                }
            }
        };
        Some(HoverLink { pane, link, target })
    }

    /// Resolve a path written in pane `id`'s grid against that pane's working
    /// directory, accepting it only if it names a real **file**.
    ///
    /// The existence check is what makes paths trustworthy to click: prose that
    /// merely looks path-shaped never lights up, and a directory never opens
    /// (`src` stays inert while `src/main.rs` does not).
    fn resolve_pane_path(&self, id: PaneId, text: &str) -> Option<PathBuf> {
        let p = match text.strip_prefix("~/") {
            Some(rest) => crate::platform::home_dir()?.join(rest),
            None => PathBuf::from(text),
        };
        let p = if p.is_absolute() {
            p
        } else {
            self.panes.get(&id)?.cwd.join(p)
        };
        p.is_file().then_some(p)
    }

    /// Act on a resolved link (docs/58): a URL goes to the client's browser, a
    /// file opens in luvus itself — where `File click behavior` says (docs/38),
    /// exactly as a click on its FILES row would. That is a reused preview
    /// pane beside the focus by default, so a path an agent printed lands
    /// next to the conversation rather than in a tab that hides it.
    pub fn activate_link(&mut self, target: LinkTarget) {
        let place = self.file_click_target();
        self.activate_link_in(target, place);
    }

    /// [`activate_link`](Self::activate_link) with the placement the gesture
    /// asked for: `Ctrl`+`Shift`+click is the tree's `Shift`+click, a
    /// permanent pane beside the focus. A URL has no placement and goes to the
    /// browser regardless.
    pub fn activate_link_in(&mut self, target: LinkTarget, place: crate::app::files::OpenTarget) {
        match target {
            LinkTarget::Url(url) => self.open_url(url),
            LinkTarget::File { path, line } => self.open_file_link(path, line, place),
        }
    }

    /// Queue `url` to open in the *client's* browser (docs/58) and confirm with a
    /// toast, so a click that lands on a stale cell is visibly a no-op rather
    /// than a silent one.
    ///
    /// Re-checks the scheme here as well as at the spawn: this is reachable from
    /// the context menu and the socket, not only from the click path.
    pub fn open_url(&mut self, url: String) {
        if !crate::platform::is_openable_url(&url) {
            return;
        }
        self.show_toast(crate::ui::truncate(&url, 60));
        self.pending_open_url = Some(url);
    }

    pub fn show_toast(&mut self, text: impl Into<String>) {
        self.toast = Some((text.into(), Instant::now() + COPY_HIGHLIGHT_DURATION));
    }

    fn schedule_copy_highlight_clear(&mut self) {
        self.selection_clear_at = Some(Instant::now() + COPY_HIGHLIGHT_DURATION);
    }

    fn clear_selection(&mut self) {
        self.selection = None;
        self.selection_clear_at = None;
    }

    /// Clear an expired copied-selection highlight; returns true when it changed
    /// so the loop repaints once to remove it, since idle frames aren't rendered.
    pub fn tick_copy_highlight(&mut self, now: Instant) -> bool {
        if self.selection_clear_at.is_some_and(|at| now >= at) {
            self.clear_selection();
            true
        } else {
            false
        }
    }

    /// Clear an expired toast; returns true when it changed (so the loop redraws
    /// once to remove it, since idle frames aren't rendered).
    pub fn tick_toast(&mut self, now: Instant) -> bool {
        if self.toast.as_ref().is_some_and(|(_, exp)| now >= *exp) {
            self.toast = None;
            true
        } else {
            false
        }
    }

    /// Clear an expired search-jump flash (docs/63); returns true when it changed
    /// so the loop repaints once to remove the highlight.
    pub fn tick_search_flash(&mut self, now: Instant) -> bool {
        if self.search_flash.as_ref().is_some_and(|f| now >= f.until) {
            self.search_flash = None;
            true
        } else {
            false
        }
    }

    /// Deliver `text` to the focused pane exactly as a paste from the outer
    /// terminal does, and report which pane took it (`None` when the focused
    /// leaf is a native view or has no pane at all).
    ///
    /// `send_paste` re-wraps the text in the bracketed-paste markers crossterm
    /// stripped, so a child that distinguishes paste from typing (an agent CLI
    /// attaching a dropped file, vim not auto-indenting) still sees a paste.
    /// The pane also snaps to live and the input is marked as the user's, so
    /// detection doesn't read the echo as agent work.
    ///
    /// This is the one place that does it: `Insert Path` (docs/38) goes through
    /// here rather than writing at the pane, so bracketed paste, scroll
    /// position, and activity tracking cannot drift between the two.
    pub(crate) fn paste_into_focused_pane(&mut self, text: &str) -> Option<PaneId> {
        let id = self.layout().focus;
        let target = self.panes.get(&id).map(|p| {
            p.scroll_to_bottom(); // pasting is input → snap to live
            p.send_paste(text);
            id
        });
        self.mark_user_input(); // so the echo isn't misread as agent work
        target
    }

    /// Whether the current input owner is the normal focused terminal pane.
    /// Dedicated image paste is intentionally stricter than text paste because
    /// a Luvus modal has no meaningful image value to accept.
    fn focused_pane_accepts_image_paste(&self) -> bool {
        self.mode == Mode::Normal
            && self.bar.overflow.is_none()
            && self.cmd_inspect.is_none()
            && !self.help_open
            && !self.changelog_open
            && self.module_setting_edit.is_none()
            && self.named_session_menu.is_none()
            && self.settings.is_none()
            && self.search.is_none()
            && self.picker.is_none()
            && self.worktree_prompt.is_none()
            && self.worktree_open.is_none()
            && self.tab_rename.is_none()
            && self.tab_menu.is_none()
            && self.ws_menu.is_none()
            && self.pane_menu.is_none()
            && self.agent_menu.is_none()
            && self.file_prompt.is_none()
            && self.file_delete.is_none()
            && self.worktree_delete.is_none()
            && self.file_menu.is_none()
            && self.diff_menu.is_none()
            && self.orch_menu.is_none()
            && self.dock_menu.is_none()
            && !self.switcher
            && self.pane_rename.is_none()
            && self.ws_rename.is_none()
            && self.orch_form.is_none()
            && self.orch_start.is_none()
            && self.orch_detail.is_none()
            && self.scroll_pane.is_none()
            && self.copy_mode.is_none()
            && self.sidebar_focus.is_none()
            && !self.files_focused
            && !self.active_is_git()
            && !self.active_is_orch()
            && !self.active_is_mission()
            && self.focused().is_some()
    }

    /// Record that the user just typed into the focused pane, so detection can
    /// tell typing (whose echo is PTY output) apart from the agent generating
    /// (docs/07). Only the focused pane receives typed input.
    fn mark_user_input(&mut self) {
        // Typing into the pane dismisses the search-jump marker (docs/63): you
        // have moved on, so the highlight should not linger.
        self.search_flash = None;
        self.note_git_status_activity();
        let id = self.layout().focus;
        self.mark_input_for(id);
    }

    /// Same, for a specific pane — the wheel targets the pane under the cursor,
    /// which is not necessarily the focused one.
    fn mark_input_for(&mut self, id: PaneId) {
        if let Some(s) = self.status.get_mut(&id) {
            s.last_input = Instant::now();
        }
    }

    /// Preview visible panes and the Commander strip without changing focus.
    /// Zoom and compact views keep their existing one-step pane behavior.
    fn start_pane_navigation(&mut self, dir: Dir, commander_was_focused: bool) -> bool {
        let commander_visible =
            self.commander.is_some() && self.active_frame.commander_area.is_some();
        if self.zoomed
            || self.active_frame.compact
            || (self.layout().len() < 2 && !commander_visible)
        {
            return false;
        }
        let origin = self.layout().focus;
        let navigation = PaneNavigation {
            workspace: self.active_ws,
            tab: self.ws().active_tab,
            origin,
            origin_commander_focused: commander_was_focused,
            candidate: if commander_was_focused {
                PaneNavigationTarget::Commander
            } else {
                PaneNavigationTarget::Pane(origin)
            },
            pane_before_commander: origin,
        };
        self.pane_navigation = Some(self.step_pane_navigation(navigation, dir));
        self.mode = Mode::PaneNavigate;
        true
    }

    fn step_pane_navigation(&self, mut navigation: PaneNavigation, dir: Dir) -> PaneNavigation {
        navigation.candidate = match navigation.candidate {
            PaneNavigationTarget::Pane(pane) => {
                if let Some(next) = self
                    .layout()
                    .neighbor(self.active_frame.pane_area, pane, dir)
                {
                    PaneNavigationTarget::Pane(next)
                } else if dir == Dir::Down
                    && self.commander.is_some()
                    && self.active_frame.commander_area.is_some()
                {
                    navigation.pane_before_commander = pane;
                    PaneNavigationTarget::Commander
                } else {
                    PaneNavigationTarget::Pane(pane)
                }
            }
            PaneNavigationTarget::Commander if dir == Dir::Up => {
                PaneNavigationTarget::Pane(navigation.pane_before_commander)
            }
            PaneNavigationTarget::Commander => PaneNavigationTarget::Commander,
        };
        navigation
    }

    fn pane_navigation_is_current(&self, navigation: PaneNavigation) -> bool {
        self.active_ws == navigation.workspace
            && self
                .workspaces
                .get(navigation.workspace)
                .filter(|workspace| workspace.active_tab == navigation.tab)
                .and_then(|workspace| workspace.tabs.get(navigation.tab))
                .is_some_and(|tab| {
                    tab.layout.focus == navigation.origin
                        && tab.layout.contains(navigation.pane_before_commander)
                        && match navigation.candidate {
                            PaneNavigationTarget::Pane(pane) => tab.layout.contains(pane),
                            PaneNavigationTarget::Commander => {
                                self.commander.is_some()
                                    && self.active_frame.commander_area.is_some()
                            }
                        }
                })
    }

    fn handle_pane_navigation_key(&mut self, key: KeyEvent) -> bool {
        let Some(navigation) = self
            .pane_navigation
            .filter(|state| self.pane_navigation_is_current(*state))
        else {
            self.pane_navigation = None;
            self.mode = Mode::Normal;
            return true;
        };
        let direction = match key.code {
            KeyCode::Left => Some(Dir::Left),
            KeyCode::Down => Some(Dir::Down),
            KeyCode::Up => Some(Dir::Up),
            KeyCode::Right => Some(Dir::Right),
            KeyCode::Enter => {
                self.pane_navigation = None;
                self.mode = Mode::Normal;
                match navigation.candidate {
                    PaneNavigationTarget::Pane(pane) => {
                        if pane != navigation.origin {
                            self.focus_pane_global(pane);
                        }
                    }
                    PaneNavigationTarget::Commander => {
                        if let Some(commander) = self.commander.as_mut() {
                            commander.focused = true;
                        }
                    }
                }
                return true;
            }
            KeyCode::Esc => {
                self.pane_navigation = None;
                self.mode = Mode::Normal;
                if navigation.origin_commander_focused {
                    if let Some(commander) = self.commander.as_mut() {
                        commander.focused = true;
                    }
                }
                return true;
            }
            _ => None,
        };
        if let Some(direction) = direction {
            self.pane_navigation = Some(self.step_pane_navigation(navigation, direction));
        }
        true // No navigation key reaches a pane before Enter commits focus.
    }

    /// Returns whether this key changed the **luvus UI** (so the server should
    /// render). Plain input forwarded to a pane returns `false`: the pane's echo
    /// arrives as a separate `PtyData` event and renders then, so we don't burn a
    /// full render on the keystroke itself.
    fn forward_key_to_pane(&mut self, id: PaneId, key: KeyEvent) -> bool {
        self.forward_key_to_pane_with_scroll(id, key, true)
    }

    fn forward_key_to_pane_preserving_scroll(&mut self, id: PaneId, key: KeyEvent) -> bool {
        self.forward_key_to_pane_with_scroll(id, key, false)
    }

    fn forward_key_to_pane_with_scroll(
        &mut self,
        id: PaneId,
        key: KeyEvent,
        scroll_to_bottom: bool,
    ) -> bool {
        // A replayed UI Repeat can fall through a same-receiver handler. It is
        // never fresh pane input: its Press was consumed by Luvus.
        if self.replaying_ui_repeat {
            return false;
        }
        let newline = self.config.shift_enter_bytes().to_vec();
        let Some(pane) = self.panes.get(&id) else {
            return false;
        };
        let modes = pane.key_encoding_modes();
        let Some(bytes) =
            encode_key_with_modes(&key, &newline, modes.application_cursor, modes.protocol)
        else {
            return false;
        };
        if scroll_to_bottom {
            pane.scroll_to_bottom();
        }
        pane.send(&bytes);

        // Every forwarded Press owns its later Repeat/Release phases, even when
        // the pane did not negotiate event reporting. Legacy panes still need
        // held-key repeats; their unencodable Release only clears this route.
        if key.kind == KeyEventKind::Press {
            self.forwarded_key_presses.insert(
                key_identity(self.input_client_id, key),
                ForwardedKeyPress {
                    pane: id,
                    press: key,
                },
            );
        }
        true
    }

    fn release_forwarded_key_press(&mut self, held: ForwardedKeyPress) {
        self.forward_key_to_pane_preserving_scroll(
            held.pane,
            forwarded_key_phase(held.press, KeyEventKind::Release),
        );
    }

    /// Returns whether this key changed the **luvus UI** (so the server should
    /// render). Plain input forwarded to a pane returns `false`: the pane's echo
    /// arrives as a separate `PtyData` event and renders then, so we don't burn a
    /// full render on the keystroke itself.
    ///
    /// Kitty event types arrive as Press, Repeat, and Release. Every phase of
    /// one physical key stays with the owner its Press selected: a pane, or the
    /// Luvus receiver that consumed it. Legacy hosts send auto-repeat as Press,
    /// so they keep their historical behavior.
    fn handle_key(&mut self, key: KeyEvent) -> bool {
        let identity = key_identity(self.input_client_id, key);
        match key.kind {
            KeyEventKind::Release => {
                self.ui_repeat_leases.remove(&identity);
                if let Some(held) = self.forwarded_key_presses.remove(&identity) {
                    // The received Release carries the host's current
                    // modifiers; forward it verbatim to the original pane.
                    self.forward_key_to_pane_preserving_scroll(held.pane, key);
                }
                return false;
            }
            KeyEventKind::Repeat => return self.handle_key_repeat(identity, key),
            KeyEventKind::Press => {
                // A missing host Release must not leave the old pane believing
                // this semantic key is still held when a later Press replaces it.
                if let Some(held) = self.forwarded_key_presses.remove(&identity) {
                    self.release_forwarded_key_press(held);
                }
                self.ui_repeat_leases.remove(&identity);
            }
        }

        let initial = self.ui_repeat_context();
        let changed = self.dispatch_key_press(key);
        let transitioned = self.ui_repeat_context() != initial;
        if transitioned {
            // A transition invalidates every held UI key, so an older lease
            // cannot resume in a later instance of the same receiver kind.
            // Releases still pair: only the repeat disposition changes.
            self.suppress_ui_repeats();
        }
        if !self.forwarded_key_presses.contains_key(&identity) {
            // Fail open for continuous input: a Press that left its receiver
            // unchanged repeats there. A transition never carries a held key
            // into the surface it revealed.
            let lease = if transitioned {
                UiRepeatLease::Suppress
            } else {
                UiRepeatLease::Reprocess {
                    context: initial,
                    press: key,
                }
            };
            self.ui_repeat_leases.insert(identity, lease);
        }
        changed
    }

    fn handle_key_repeat(&mut self, identity: (Option<u64>, KeyCode, bool), key: KeyEvent) -> bool {
        if let Some(held) = self.forwarded_key_presses.get(&identity).copied() {
            // A held pane key remains pane-owned, but a newly opened modal,
            // copy mode, or scroll mode takes precedence until Release
            // completes the original pairing.
            if self.focused_pane_accepts_image_paste()
                && self.forward_key_to_pane_preserving_scroll(held.pane, key)
            {
                self.mark_input_for(held.pane);
            }
            return false;
        }
        let Some(UiRepeatLease::Reprocess { context, press }) =
            self.ui_repeat_leases.get(&identity).copied()
        else {
            // Unowned repeats (Press before attach, or after a transition)
            // never act.
            return false;
        };
        if self.ui_repeat_context() != context || replay_is_ui_action(press, context) {
            self.ui_repeat_leases
                .insert(identity, UiRepeatLease::Suppress);
            return false;
        }
        // Replay the original Press semantics so later modifier changes cannot
        // turn a held key into another shortcut. The Repeat kind lets
        // same-receiver actions stay Press-only.
        let repeat = forwarded_key_phase(press, KeyEventKind::Repeat);
        self.replaying_ui_repeat = true;
        let changed = self.dispatch_key_press(repeat);
        self.replaying_ui_repeat = false;
        if self.ui_repeat_context() != context {
            self.suppress_ui_repeats();
        }
        changed
    }

    fn suppress_ui_repeats(&mut self) {
        for lease in self.ui_repeat_leases.values_mut() {
            *lease = UiRepeatLease::Suppress;
        }
    }

    /// The receiver the next key reaches, mirroring `dispatch_key_press`
    /// precedence. Cheap: reads a handful of fields and never allocates.
    fn ui_repeat_context(&self) -> UiRepeatContext {
        use UiRepeatContext as C;
        if self.mode == Mode::PaneNavigate {
            return C::PaneNavigate;
        }
        if self.commander_accepts_input()
            && self
                .commander
                .as_ref()
                .is_some_and(|commander| commander.focused)
        {
            return C::Commander;
        }
        // An open bar overflow swallows the next key to close itself.
        if self.bar.overflow.is_some() {
            return C::BarOverflow;
        }
        if self.cmd_inspect.is_some() {
            return C::CommandInspect;
        }
        if self.help_open {
            return C::Help;
        }
        if self.changelog_open {
            return C::Changelog;
        }
        if self.module_setting_edit.is_some() {
            return C::ModuleSetting;
        }
        if self.session_delete_confirm.is_some() {
            return C::Confirm;
        }
        if let Some(menu) = self.named_session_menu.as_ref() {
            if self.session_menu.is_some() {
                return C::SessionMenu;
            }
            if menu.prompt.is_some() {
                return C::NamedSessionPrompt;
            }
            return C::NamedSessions;
        }
        if let Some(settings) = self.settings.as_ref() {
            return C::Settings {
                capturing: settings.capturing,
            };
        }
        if let Some(search) = self.search.as_ref() {
            return C::Search {
                instance: search.instance,
                file_menu: self.file_menu.is_some(),
            };
        }
        if let Some(picker) = self.picker.as_ref() {
            return if picker.creating.is_some() || picker.going_to.is_some() {
                C::PickerText
            } else {
                C::PickerList
            };
        }
        if self.worktree_prompt.is_some() {
            return C::WorktreePrompt;
        }
        if self.worktree_open.is_some() {
            return C::WorktreeList;
        }
        if self.tab_rename.is_some() {
            return C::TabRename;
        }
        if self.tab_menu.is_some() {
            return C::TabMenu;
        }
        if self.ws_menu.is_some() {
            return C::WorkspaceMenu;
        }
        if self.pane_menu.is_some() {
            return C::PaneMenu;
        }
        if self.agent_menu.is_some() {
            return C::AgentMenu;
        }
        if self.file_prompt.is_some() {
            return C::FilePrompt;
        }
        if self.file_delete.is_some() || self.worktree_delete.is_some() {
            return C::Confirm;
        }
        if self.file_menu.is_some() {
            return C::FileMenu;
        }
        if self.diff_menu.is_some() {
            return C::DiffMenu;
        }
        if self.orch_menu.is_some() || self.dock_menu.is_some() {
            return C::Confirm;
        }
        if self.switcher {
            return C::Switcher;
        }
        if self.pane_rename.is_some() {
            return C::PaneRename;
        }
        if self.ws_rename.is_some() {
            return C::WorkspaceRename;
        }
        if let Some(form) = self.orch_form.as_ref() {
            return C::OrchForm(form.field);
        }
        if let Some(start) = self.orch_start.as_ref() {
            return C::OrchStart(start.step);
        }
        if self.orch_detail.is_some() {
            return C::OrchDetail;
        }
        if self.workspaces.is_empty() {
            return C::Empty;
        }
        let focus = self.layout().focus;
        let searching = self.pane_search.is_some();
        // Scroll and copy mode belong to one pane. After an API focus change,
        // the next key clears them, so a held key must not replay into it.
        if let Some(pane) = self.scroll_pane {
            return if pane == focus {
                C::Scroll { pane, searching }
            } else {
                C::Pane(focus)
            };
        }
        if let Some(copy) = self.copy_mode {
            return if copy.pane == focus {
                C::Copy {
                    pane: copy.pane,
                    searching,
                }
            } else {
                C::Pane(focus)
            };
        }
        if self.mode == Mode::Resize {
            return C::Resize(focus);
        }
        if self.files_focused
            && self.files_mode == crate::diff::FilesMode::Files
            && self.file_tree.filter.is_some()
        {
            return C::FilesFilter;
        }
        if let Some(focus) = self.sidebar_focus {
            return C::Sidebar(focus);
        }
        if self.files_focused {
            return C::Files(self.files_mode);
        }
        if self.mode == Mode::Normal && self.active_is_git() {
            return match self.active_git() {
                Some(git) if git.filtering => C::GitFilter(focus),
                Some(git)
                    if git.open_pr.is_some()
                        || git.open_commit.is_some()
                        || git.open_issue.is_some() =>
                {
                    C::GitDetail(focus)
                }
                _ => C::Git(focus),
            };
        }
        if self.mode == Mode::Normal && self.active_is_orch() {
            return C::Orch(focus, self.orch_view);
        }
        if self.mode == Mode::Normal && self.active_is_mission() {
            if self.mission_answer.is_some() {
                return C::MissionAnswer(focus);
            }
            if self.mission_detail.is_some() {
                return C::MissionDetail(focus);
            }
            return C::Mission(focus);
        }
        if self.mode == Mode::Prefix {
            return C::Prefix;
        }
        match self.views.get(&focus) {
            Some(ViewKind::File(view)) => {
                if view.search.as_ref().is_some_and(|search| search.editing) {
                    C::FileSearch(focus)
                } else {
                    C::FileView(focus)
                }
            }
            Some(ViewKind::Diff(_))
                if self
                    .diff_agent_picker
                    .as_ref()
                    .is_some_and(|picker| picker.view == focus) =>
            {
                C::DiffAgentPicker(focus)
            }
            Some(ViewKind::Diff(view)) => {
                if view.note_draft.is_some() {
                    C::DiffNoteDraft(focus)
                } else if view.search.as_ref().is_some_and(|search| search.editing) {
                    C::DiffText(focus)
                } else if view.note_selecting {
                    C::DiffNoteSelect(focus)
                } else {
                    C::DiffView(focus)
                }
            }
            Some(ViewKind::Preview(view)) => {
                if view.search.as_ref().is_some_and(|search| search.editing) {
                    C::PreviewSearch(focus)
                } else {
                    C::Preview(focus)
                }
            }
            None => C::Pane(focus),
        }
    }

    fn dispatch_key_press(&mut self, key: KeyEvent) -> bool {
        if self.mode == Mode::PaneNavigate {
            return self.handle_pane_navigation_key(key);
        }
        if self.commander_accepts_input()
            && self
                .commander
                .as_ref()
                .is_some_and(|commander| commander.focused)
        {
            return self.commander_key(key);
        }
        if self.bar.overflow.take().is_some() {
            return true;
        }
        // Scroll mode belongs to one pane, not to the whole tab. A focus change
        // must never let the next key snap and type into the previously scrolled
        // pane. Pointer focus clears this eagerly below; this guard also covers
        // focus changes made by tabs, workspaces, the switcher, or API actions.
        if self
            .scroll_pane
            .is_some_and(|scrolling| scrolling != self.layout().focus)
        {
            let search_owned_input = self.pane_search.is_some();
            self.cancel_pane_search();
            self.scroll_pane = None;
            if search_owned_input {
                return true;
            }
        }
        // Copy mode belongs to its pane just like scroll mode. A focus change
        // cancels it rather than risking keys or a clipboard operation targeting
        // a different pane.
        if self
            .copy_mode
            .is_some_and(|copy| copy.pane != self.layout().focus)
        {
            self.cancel_pane_search();
            self.cancel_copy_mode();
        }
        self.cancel_orphaned_pane_search();
        // The running-command overlay: scroll it, refresh it, or dismiss.
        if self.cmd_inspect.is_some() {
            match key.code {
                KeyCode::Down | KeyCode::Char('j') => {
                    if let Some(c) = self.cmd_inspect.as_mut() {
                        c.scroll += 1;
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    if let Some(c) = self.cmd_inspect.as_mut() {
                        c.scroll = c.scroll.saturating_sub(1);
                    }
                }
                KeyCode::Char('r') => {
                    // One process-tree inspection per press.
                    if !super::is_key_repeat(&key) {
                        self.refresh_cmd_inspect();
                    }
                }
                _ => self.close_cmd_inspect(),
            }
            return true;
        }
        // The help cheat-sheet is a complete, scrollable shortcut reference.
        // Unknown keys still dismiss it and are swallowed, preserving the old
        // safety property that closing help cannot act on the focused pane.
        if self.help_open {
            let max = self.active_frame.help_scroll_max;
            match key.code {
                KeyCode::Down | KeyCode::Char('j') => {
                    self.help_scroll = self.help_scroll.saturating_add(1)
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.help_scroll = self.help_scroll.min(max).saturating_sub(1)
                }
                KeyCode::PageDown | KeyCode::Char(' ') => {
                    self.help_scroll = self.help_scroll.saturating_add(10)
                }
                KeyCode::PageUp => self.help_scroll = self.help_scroll.min(max).saturating_sub(10),
                KeyCode::Home => self.help_scroll = 0,
                KeyCode::End => self.help_scroll = max,
                _ => self.help_open = false,
            }
            return true;
        }
        // The changelog modal captures keys: scroll with the arrows / j/k / page
        // keys, dismiss with esc / q / Enter.
        if self.changelog_open {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => self.changelog_open = false,
                KeyCode::Down | KeyCode::Char('j') => {
                    self.changelog_scroll = self.changelog_scroll.saturating_add(1)
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.changelog_scroll = self.changelog_scroll.saturating_sub(1)
                }
                KeyCode::PageDown | KeyCode::Char(' ') => {
                    self.changelog_scroll = self.changelog_scroll.saturating_add(10)
                }
                KeyCode::PageUp => self.changelog_scroll = self.changelog_scroll.saturating_sub(10),
                KeyCode::Home | KeyCode::Char('g') => self.changelog_scroll = 0,
                _ => {}
            }
            return true;
        }
        // A module-setting prompt sits *inside* the Settings modal, so it must
        // take keys first (docs/13 §3.6).
        if self.module_setting_edit.is_some() {
            self.handle_module_setting_key(key);
            return true;
        }
        if self.session_delete_confirm.is_some() {
            self.session_delete_key(key);
            return true;
        }
        if self.named_session_menu.is_some() {
            // Context menu Esc should close the menu before the session popup.
            if self.session_menu.is_some() && key.code == KeyCode::Esc {
                self.close_session_menu();
                return true;
            }
            if self.session_menu.is_some() {
                self.handle_session_menu_key(key);
                return true;
            }
            self.named_session_key(key);
            return true;
        }
        // The Settings modal captures all input while open.
        if self.settings.is_some() {
            self.handle_settings_key(key);
            return true;
        }
        // The global-search overlay (docs/63) captures all input while open.
        if self.search.is_some() {
            self.search_key(key);
            return true;
        }
        // The folder picker captures all input while open.
        if self.picker.is_some() {
            self.handle_picker_key(key);
            return true;
        }
        // The new-worktree branch prompt captures all input while open.
        if self.worktree_prompt.is_some() {
            self.handle_worktree_prompt_key(key);
            return true;
        }
        // The open-worktree list modal captures all input while open.
        if self.worktree_open.is_some() {
            self.handle_worktree_open_key(key);
            return true;
        }
        // The tab-rename modal (docs/28) captures all input while open.
        if self.tab_rename.is_some() {
            self.handle_tab_rename_key(key);
            return true;
        }
        // The tab context menu captures input while open.
        if self.tab_menu.is_some() {
            self.handle_tab_menu_key(key);
            return true;
        }
        // The workspace context menu / rename modal capture all input while open.
        if self.ws_menu.is_some() {
            self.handle_ws_menu_key(key);
            return true;
        }
        // The pane context menu (docs/28) captures all input while open.
        if self.pane_menu.is_some() {
            self.handle_pane_menu_key(key);
            return true;
        }
        // The AGENTS-list context menu (docs/28) captures all input while open.
        if self.agent_menu.is_some() {
            self.handle_agent_menu_key(key);
            return true;
        }
        // FILES-dock menu / prompt / delete-confirm capture input while open (docs/38).
        if self.file_prompt.is_some() {
            self.file_prompt_key(key);
            return true;
        }
        if self.file_delete.is_some() {
            self.file_delete_key(key);
            return true;
        }
        if self.worktree_delete.is_some() {
            self.worktree_delete_key(key);
            return true;
        }
        if self.file_menu.is_some() {
            self.handle_file_menu_key(key);
            return true;
        }
        if self.diff_menu.is_some() {
            self.handle_diff_menu_key(key);
            return true;
        }
        if self.orch_menu.is_some() {
            if key.code == KeyCode::Esc {
                self.close_orch_menu();
            }
            return true;
        }
        if self.dock_menu.is_some() {
            if key.code == KeyCode::Esc {
                self.close_dock_menu();
            }
            return true;
        }
        // The touch switcher overlay (docs/18) owns input while open.
        if self.switcher {
            self.switcher_key(key);
            return true;
        }
        if self.pane_rename.is_some() {
            self.handle_pane_rename_key(key);
            return true;
        }
        if self.ws_rename.is_some() {
            self.handle_ws_rename_key(key);
            return true;
        }
        // The board's new-task form captures all input while open (ORCH-7).
        if self.orch_form.is_some() {
            self.handle_orch_form_key(key);
            return true;
        }
        // Likewise the board's start-worker picker and task detail overlay.
        if self.orch_start.is_some() {
            self.handle_orch_start_key(key);
            return true;
        }
        if self.orch_detail.is_some() {
            self.handle_orch_detail_key(key);
            return true;
        }
        // Keyboard scroll mode owns every key until it's left (`q`/`Esc`/typing);
        // no `Ctrl+Space` prefix involved — the Mac-friendly path.
        if self.scroll_pane.is_some() {
            return self.handle_scroll_mode_key(key);
        }
        // Keyboard copy mode is deliberately ahead of prefix handling and all
        // pane input: its navigation must never reach the selected program.
        if self.copy_mode.is_some() {
            return self.handle_copy_mode_key(key);
        }
        // Keyboard resize mode (docs/27, RESIZE-3) likewise owns every key until
        // it's left (arrows/`hjkl` resize; `Esc`/`Enter`/`q` exit).
        if self.mode == Mode::Resize {
            return self.handle_resize_mode_key(key);
        }
        // Editing a FILES query has the same precedence as other text inputs.
        if self.files_focused
            && self.files_mode == crate::diff::FilesMode::Files
            && (self
                .file_tree
                .filter
                .as_ref()
                .is_some_and(|filter| filter.editing)
                || self.file_search.editing())
            && !self.prefix.matches(&key)
        {
            return self.handle_file_tree_key(key);
        }
        if self.files_focused
            && self.files_mode == crate::diff::FilesMode::Diff
            && (self.diff.list_query.editing() || self.diff.list_search.editing())
            && !self.prefix.matches(&key)
        {
            return self.handle_diff_list_key(key);
        }
        // Editing a dock query owns ordinary characters before direct
        // shortcuts, matching the FILES filter. The prefix still wins.
        if let Some(focus) = self.sidebar_focus {
            let editing = match focus {
                SidebarListFocus::Workspaces => {
                    self.workspace_query.editing() || self.workspace_search.editing()
                }
                SidebarListFocus::Agents => {
                    self.agent_query.editing() || self.agent_search.editing()
                }
            };
            if editing && !self.prefix.matches(&key) {
                match focus {
                    SidebarListFocus::Workspaces => self.handle_workspaces_key(key),
                    SidebarListFocus::Agents => self.handle_agents_key(key),
                };
                return true;
            }
        }
        // Explicit direct shortcuts are the only normal-mode keys Luvus takes
        // before pane/dashboard dispatch. The configured prefix retains
        // precedence, and an empty direct map makes this a cheap no-op.
        if self.mode == Mode::Normal && !self.prefix.matches(&key) {
            if let Some(command) = keys::direct_command(&self.direct_keymap, &key) {
                // Direct shortcuts run global commands without changing the
                // pane receiver, so a held chord must not repeat them.
                if key.kind == KeyEventKind::Press {
                    self.run_cmd(command);
                }
                return true;
            }
        }
        // WORKSPACES/AGENTS dock focus is explicit and separate from pane focus.
        if let Some(focus) = self.sidebar_focus {
            if self.prefix.matches(&key) {
                self.workspace_query.commit();
                self.agent_query.commit();
                self.workspace_search.commit();
                self.agent_search.commit();
                self.sidebar_focus = None;
                self.mode = Mode::Prefix;
            } else {
                match focus {
                    SidebarListFocus::Workspaces => self.handle_workspaces_key(key),
                    SidebarListFocus::Agents => self.handle_agents_key(key),
                };
            }
            return true;
        }
        // FILES/DIFF dock focus is explicit and separate from terminal-pane
        // focus. The prefix remains available for global commands; ordinary
        // keys never leak into the pane until Esc/q returns control to it.
        if self.files_focused {
            if self.prefix.matches(&key) {
                self.file_search.commit();
                self.diff.list_query.commit();
                self.diff.list_search.commit();
                self.files_focused = false;
                self.mode = Mode::Prefix;
            } else {
                match self.files_mode {
                    crate::diff::FilesMode::Files => self.handle_file_tree_key(key),
                    crate::diff::FilesMode::Diff => self.handle_diff_list_key(key),
                };
            }
            return true;
        }
        // A focused dashboard tab (git / orch / mission) captures normal-mode keys
        // (its own j/k/⏎/…); the `Ctrl+Space` prefix still works for global ops.
        if self.mode == Mode::Normal
            && (self.active_is_git() || self.active_is_orch() || self.active_is_mission())
        {
            if self.prefix.matches(&key) {
                self.mode = Mode::Prefix;
            } else if self.active_is_orch() {
                self.handle_orch_key(key);
            } else if self.active_is_mission() {
                self.handle_mission_key(key);
            } else {
                self.handle_git_key(key);
            }
            return true;
        }
        match self.mode {
            Mode::Prefix => {
                let commander_was_focused = self
                    .commander
                    .as_ref()
                    .is_some_and(|commander| commander.focused);
                if let Some(commander) = self.commander.as_mut() {
                    commander.focused = false;
                }
                self.mode = Mode::Normal;
                // Pressing the prefix twice sends that exact key to the pane.
                // Use the normal PTY encoder so F-keys and modifiers retain the
                // same cross-platform escape sequence as ordinary input.
                if self.prefix.matches(&key) {
                    // The pane owns this Press, so its Release pairs even
                    // though the key left prefix mode. Preserve the viewport.
                    let prefix = self.prefix.key_event();
                    if self.focused().is_some() {
                        self.forward_key_to_pane_preserving_scroll(self.layout().focus, prefix);
                    }
                    return true; // left prefix mode → the status bar updates
                }
                // Fixed convenience keys (not rebindable): unshifted `1`–`9`
                // jump to a tab, and `?` opens the shortcut cheat-sheet. Shifted
                // digits continue to the configurable command map below, where
                // their normalized number-row symbols select workspaces.
                if let KeyCode::Char(c) = key.code {
                    if c.is_ascii_digit()
                        && c != '0'
                        && !key.modifiers.contains(KeyModifiers::SHIFT)
                    {
                        self.switch_tab(c as usize - '1' as usize);
                        return true;
                    }
                    if c == '?' {
                        self.help_open = true;
                        self.help_scroll = 0;
                        return true;
                    }
                }
                // Fixed physical scrollback keys: PageUp/PageDown move by a page;
                // Home/End jump to the top / live bottom. Printable keys resolve
                // through the configurable command map below.
                let scroll_code = match key.code {
                    c @ (KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End) => {
                        Some(c)
                    }
                    _ => None,
                };
                if let Some(code) = scroll_code {
                    self.scroll_focused_pane(code);
                    return true;
                }
                // Everything else resolves through the keybinding registry
                // (defaults + user overrides; see `app/keys.rs`). `key_string`
                // ignores held Ctrl/Alt and normalizes shifted digits, so both
                // two-step and held-chord input resolve to the configured key.
                if let Some(cmd) = keys::key_string(&key).and_then(|s| self.keymap.get(&s).copied())
                {
                    if cmd == Cmd::OpenCommander && commander_was_focused {
                        self.close_commander();
                    } else {
                        let direction = match (key.code, cmd) {
                            (KeyCode::Left, Cmd::FocusLeft) => Some(Dir::Left),
                            (KeyCode::Down, Cmd::FocusDown) => Some(Dir::Down),
                            (KeyCode::Up, Cmd::FocusUp) => Some(Dir::Up),
                            (KeyCode::Right, Cmd::FocusRight) => Some(Dir::Right),
                            _ => None,
                        };
                        if !direction.is_some_and(|dir| {
                            self.start_pane_navigation(dir, commander_was_focused)
                        }) {
                            self.run_cmd(cmd);
                        }
                    }
                }
                true // a prefix command (and leaving prefix mode) changes the UI
            }
            Mode::Normal => {
                if self.prefix.matches(&key) {
                    self.mode = Mode::Prefix;
                    return true; // entered prefix mode → the status bar updates
                }
                // A focused file view (docs/38 FILE-3) consumes keys itself
                // (scroll / wrap / close) — they never reach a PTY.
                let focus = self.layout().focus;
                match self.views.get(&focus) {
                    Some(crate::app::ViewKind::File(_)) => return self.handle_file_key(focus, key),
                    Some(crate::app::ViewKind::Diff(_)) => return self.handle_diff_key(focus, key),
                    Some(crate::app::ViewKind::Preview(_)) => {
                        return self.handle_preview_key(focus, key)
                    }
                    None => {}
                }
                // `Shift+↑` / `Shift+PageUp` enter keyboard scroll mode (no prefix,
                // works on a stock Mac keyboard). From there plain keys navigate.
                let shift = key.modifiers.contains(KeyModifiers::SHIFT);
                if shift && matches!(key.code, KeyCode::Up | KeyCode::PageUp) {
                    let by = if key.code == KeyCode::Up {
                        3
                    } else {
                        self.focused_page()
                    };
                    if self.enter_scroll_mode(by) {
                        return true;
                    }
                }
                // Plain page keys are convenient host-scroll shortcuts for a
                // normal transcript. Leave them untouched for full-screen TUIs,
                // mouse-reporting apps, and primary-screen pagers such as
                // `less -X`, which advertise application cursor mode.
                if key.modifiers.is_empty()
                    && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
                    && self.focused().is_some_and(|pane| pane.host_page_keys())
                {
                    self.scroll_focused_pane(key.code);
                    return true;
                }
                // Cursor keys follow the pane's DECCKM state: a `less` that
                // turned application cursor mode on only recognizes SS3 codes.
                // Typing snaps the view back to the live bottom, so you always
                // see what you type (like every terminal).
                if self.forward_key_to_pane(self.layout().focus, key) {
                    self.mark_user_input(); // detection: this is typing, not work
                }
                false // plain input → the pane; its echo (PtyData) renders it
            }
            // Intercepted above (before this match); handled here too for safety.
            Mode::PaneNavigate => self.handle_pane_navigation_key(key),
            Mode::Resize => self.handle_resize_mode_key(key),
        }
    }
}

pub(super) fn log_worker_failed(worker: crate::logging::Worker, error_code: &'static str) {
    let Some(error_code) = crate::logging::SafeId::new(error_code) else {
        return;
    };
    crate::logging::event(
        crate::logging::EventKind::WorkerFailed,
        &[
            crate::logging::Field::Worker(worker),
            crate::logging::Field::ErrorCode(error_code),
        ],
    );
}

/// Encode one mouse-wheel notch as the bytes a mouse-tracking app expects.
/// `up` selects the wheel-up/down button; `col`/`row` are 1-based, pane-local.
/// The phase of a forwarded button event.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum MouseSeq {
    Press,
    Drag,
    Release,
}

fn mouse_button_bit(button: ratatui::crossterm::event::MouseButton) -> u8 {
    use ratatui::crossterm::event::MouseButton;
    match button {
        MouseButton::Left => 1,
        MouseButton::Right => 2,
        MouseButton::Middle => 4,
    }
}

/// The xterm modifier bits ORed into a mouse button code: Shift +4, Alt +8,
/// Ctrl +16.
fn mouse_mod_bits(mods: ratatui::crossterm::event::KeyModifiers) -> u16 {
    use ratatui::crossterm::event::KeyModifiers;
    let mut bits = 0;
    if mods.contains(KeyModifiers::SHIFT) {
        bits += 4;
    }
    if mods.contains(KeyModifiers::ALT) {
        bits += 8;
    }
    if mods.contains(KeyModifiers::CONTROL) {
        bits += 16;
    }
    bits
}

/// Encode a mouse button event (`btn`: 0 left · 1 middle · 2 right, plus any
/// [`mouse_mod_bits`]) at 1-based `col`/`row` as the terminal escape a
/// mouse-tracking app expects. SGR (1006): `ESC [< code;col;row M` for
/// press/drag (`m` for release), with +32 on the code while moving. Legacy
/// X10: `ESC [M` + three offset bytes, release encoded as button 3 (modifier
/// bits kept).
/// Encode one event of a forwarded gesture, returning the pane-local cell it
/// was reported at. Coordinates are clamped into the pane's content, so a drag
/// that wanders outside still reports a sane position.
///
/// A pane with no content rectangle is not on screen, for example after a tab
/// switch or a compact-layout pane change mid-gesture. Presses and drags are
/// then dropped, but a release is still sent at the last cell the child saw:
/// dropping it would leave the child believing the button is held forever.
fn grab_event_seq(
    g: &crate::app::MouseGrab,
    kind: MouseSeq,
    x: u16,
    y: u16,
    content: Option<Rect>,
) -> Option<((u16, u16), Vec<u8>)> {
    let cell = match content {
        Some(content) => {
            let cx = x.clamp(content.x, content.right().saturating_sub(1));
            let cy = y.clamp(content.y, content.bottom().saturating_sub(1));
            (cx - content.x + 1, cy - content.y + 1)
        }
        None if matches!(kind, MouseSeq::Release) => g.last,
        None => return None,
    };
    Some((cell, mouse_button_seq(g.btn, kind, cell.0, cell.1, g.sgr)))
}

fn mouse_button_seq(btn: u16, kind: MouseSeq, col: u16, row: u16, sgr: bool) -> Vec<u8> {
    let motion = if kind == MouseSeq::Drag { 32 } else { 0 };
    if sgr {
        let end = if kind == MouseSeq::Release { 'm' } else { 'M' };
        format!("\x1b[<{};{col};{row}{end}", btn + motion).into_bytes()
    } else {
        let code = if kind == MouseSeq::Release {
            3 | (btn & !3)
        } else {
            btn + motion
        };
        let enc = |v: u16| (32 + v.min(223)) as u8;
        vec![0x1b, b'[', b'M', enc(code), enc(col), enc(row)]
    }
}

/// Encode an any-motion (DECSET 1003) hover report for a pane. The caller owns
/// hit-testing and delivery; keeping the encoding pure pins the exact bytes in
/// a unit test while the dirty-result path remains independent of forwarding.
fn hover_motion_seq(
    m: &ratatui::crossterm::event::MouseEvent,
    content: Rect,
    mode: crate::terminal::pty::MouseModes,
) -> Option<Vec<u8>> {
    if !mode.motion {
        return None;
    }
    let col = m.column.saturating_sub(content.x) + 1;
    let row = m.row.saturating_sub(content.y) + 1;
    Some(mouse_button_seq(
        3 + mouse_mod_bits(m.modifiers),
        MouseSeq::Drag,
        col,
        row,
        mode.sgr,
    ))
}

fn mouse_wheel_seq(up: bool, col: u16, row: u16, sgr: bool) -> Vec<u8> {
    let btn: u16 = if up { 64 } else { 65 };
    if sgr {
        // SGR (1006): ESC [ < btn ; col ; row M  (M = press; wheel has no release).
        format!("\x1b[<{btn};{col};{row}M").into_bytes()
    } else {
        // Legacy X10: ESC [ M then (32+btn) (32+col) (32+row), each byte capped.
        let enc = |v: u16| (32 + v.min(223)) as u8;
        vec![0x1b, b'[', b'M', enc(btn), enc(col), enc(row)]
    }
}

/// Plain Enter and Esc activate, submit, confirm, cancel, or close in every
/// Luvus receiver; none is continuous input. Shift/Alt+Enter is continuous only
/// in the multiline editors that insert a newline for it. Elsewhere a modified
/// Enter still reaches the receiver's activation branch, so it never replays.
fn replay_is_ui_action(press: KeyEvent, context: UiRepeatContext) -> bool {
    if press.code == KeyCode::Esc {
        return true;
    }
    if press.code != KeyCode::Enter {
        return false;
    }
    let inserts_newline = press
        .modifiers
        .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT)
        && matches!(
            context,
            UiRepeatContext::Commander
                | UiRepeatContext::DiffNoteDraft(_)
                | UiRepeatContext::OrchForm(OrchFormField::Prompt)
        );
    !inserts_newline
}

fn forwarded_key_phase(press: KeyEvent, kind: KeyEventKind) -> KeyEvent {
    KeyEvent::new_with_kind_and_state(press.code, press.modifiers, kind, press.state)
}

fn key_identity(source: Option<u64>, key: KeyEvent) -> (Option<u64>, KeyCode, bool) {
    (source, key.code, key.state.contains(KeyEventState::KEYPAD))
}

/// Encode a crossterm key event into the bytes a terminal program expects.
/// `newline` is the configured Shift/Alt+Enter sequence (`config::shift_enter`),
/// forwarded verbatim for "new line, don't submit" so it can be tuned per setup.
/// `app_cursor` mirrors the pane's DECCKM state: cursor keys go out as SS3
/// (`ESC O <letter>`) when the app enabled application cursor mode, exactly as a
/// real terminal would send them — some apps (`less`) only recognize the SS3
/// form once they've turned the mode on. Unnegotiated Alt+character stays
/// ESC+char; after Kitty disambiguate it is CSI-u so `Alt+/` is not two keys.
#[cfg(test)]
fn encode_key(
    key: &KeyEvent,
    newline: &[u8],
    app_cursor: bool,
    disambiguate: bool,
) -> Option<Vec<u8>> {
    let protocol = if disambiguate {
        KeyboardProtocol::Kitty {
            flags: KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES,
        }
    } else {
        KeyboardProtocol::Legacy
    };
    encode_key_with_modes(key, newline, app_cursor, protocol)
}

pub(super) fn encode_key_with_modes(
    key: &KeyEvent,
    newline: &[u8],
    app_cursor: bool,
    protocol: KeyboardProtocol,
) -> Option<Vec<u8>> {
    // AltGr arrives as Ctrl+Alt on Windows (`keys::is_ctrl_chord`) and types a
    // character — it is neither a Ctrl chord nor an `ESC`-prefixed Alt key.
    let ctrl = super::keys::is_ctrl_chord(key.modifiers);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    // Kitty's report-all mode implies disambiguation, even when the child did
    // not also set the dedicated disambiguation bit.
    let disambiguate = protocol.disambiguates_escape_codes();
    let report_events = protocol.reports_event_types();
    let report_all = protocol.reports_all_keys();
    // True exactly when `is_ctrl_chord` refused a Ctrl+Alt press as AltGr. Only
    // the `Char` arm may act on it: every other key keeps both modifiers, so
    // `Ctrl+Alt+Enter` is still a modified Enter and sends the newline sequence.
    let altgr = alt && !ctrl && key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    if key.kind == KeyEventKind::Release
        && (!report_events
            || !kitty_key_supports_event_types(
                key,
                disambiguate,
                report_all,
                ctrl,
                alt,
                altgr,
                cfg!(windows),
            ))
    {
        return None;
    }

    let bytes: Vec<u8> = match key.code {
        KeyCode::Char(c) => {
            if report_all
                && !altgr
                && modified_char_has_canonical_identity(c, key.modifiers, cfg!(windows))
            {
                let codepoint = if ctrl && matches!(c, '/' | '7') {
                    '/'
                } else if c.is_alphabetic() {
                    single_lowercase_codepoint(c)
                } else {
                    c
                };
                return Some(csi_u_char(
                    codepoint,
                    key.modifiers,
                    key.kind,
                    report_events,
                ));
            } else if ctrl {
                if disambiguate
                    && modified_char_has_canonical_identity(c, key.modifiers, cfg!(windows))
                {
                    // Once the nested application opts into Kitty keyboard
                    // disambiguation, every Ctrl+character chord with a known
                    // canonical identity uses CSI-u. This preserves the key
                    // identity instead of mixing negotiated CSI-u with legacy
                    // control bytes.
                    let codepoint = match c {
                        // Crossterm represents a legacy 0x1f input byte as
                        // Ctrl+7. The originating terminal could not
                        // distinguish it from Ctrl+/, so prefer the user-facing
                        // slash binding for the nested CSI-u client.
                        '/' | '7' => '/',
                        // Kitty reports the unshifted codepoint and carries
                        // Shift in the modifier parameter. Normalize Unicode
                        // letters too when their lowercase form is one scalar.
                        character if shift && character.is_alphabetic() => {
                            single_lowercase_codepoint(character)
                        }
                        _ => c,
                    };
                    return Some(csi_u_char(
                        codepoint,
                        key.modifiers,
                        key.kind,
                        report_events,
                    ));
                }
                let b = legacy_control_byte(c)?;
                if alt {
                    vec![0x1b, b]
                } else {
                    vec![b]
                }
            } else if disambiguate
                && !altgr
                && (alt
                    || key
                        .modifiers
                        .intersects(KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META))
                && modified_char_has_canonical_identity(c, key.modifiers, cfg!(windows))
            {
                // Kitty disambiguate reports alt/super+key as CSI-u instead of
                // ESC+char or a Super-stripped character.
                let codepoint = if shift && c.is_alphabetic() {
                    single_lowercase_codepoint(c)
                } else {
                    c
                };
                return Some(csi_u_char(
                    codepoint,
                    key.modifiers,
                    key.kind,
                    report_events,
                ));
            } else {
                let mut s = c.to_string().into_bytes();
                if alt && !altgr {
                    let mut v = vec![0x1b];
                    v.append(&mut s);
                    v
                } else {
                    s
                }
            }
        }
        // Preserve modified Enter identities after the child negotiates Kitty
        // disambiguation. Some agents assign Ctrl+Enter, Shift+Enter and
        // Alt+Enter distinct actions, so collapsing them to legacy input would
        // lose an identity the protocol explicitly preserves.
        KeyCode::Enter if disambiguate && (ctrl || shift || alt) => {
            csi_u_code(13, key.modifiers, key.kind, report_events)
        }
        KeyCode::Enter if report_all => csi_u_code(13, key.modifiers, key.kind, report_events),
        // Legacy input cannot reliably distinguish modified Enter variants.
        // Keep the configurable compatibility sequence for agents that use
        // either Shift+Enter or Alt+Enter as their newline chord.
        KeyCode::Enter if shift || alt => newline.to_vec(),
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Tab => {
            if report_all {
                csi_u_code(9, key.modifiers, key.kind, report_events)
            } else {
                vec![b'\t']
            }
        }
        KeyCode::BackTab => {
            if report_all {
                let mut modifiers = key.modifiers;
                modifiers.insert(KeyModifiers::SHIFT);
                csi_u_code(9, modifiers, key.kind, report_events)
            } else {
                vec![0x1b, b'[', b'Z']
            }
        }
        KeyCode::Backspace => {
            if report_all {
                csi_u_code(127, key.modifiers, key.kind, report_events)
            } else if alt {
                vec![0x1b, 0x7f]
            } else {
                vec![0x7f]
            }
        }
        KeyCode::Esc => {
            if disambiguate || report_events && key.kind != KeyEventKind::Press {
                csi_u_code(27, key.modifiers, key.kind, report_events)
            } else if alt {
                vec![0x1b, 0x1b]
            } else {
                vec![0x1b]
            }
        }
        // Keep navigation modifiers intact. Crossterm reports these directly
        // from Windows console records, while terminals on Unix report them via
        // xterm/Kitty escape sequences. Dropping the modifiers here turned
        // Alt+arrow and Ctrl+arrow into plain arrows in nested prompt editors.
        KeyCode::Left => cursor_key(b'D', key.modifiers, app_cursor, key.kind, report_events),
        KeyCode::Right => cursor_key(b'C', key.modifiers, app_cursor, key.kind, report_events),
        KeyCode::Up => cursor_key(b'A', key.modifiers, app_cursor, key.kind, report_events),
        KeyCode::Down => cursor_key(b'B', key.modifiers, app_cursor, key.kind, report_events),
        KeyCode::Home => cursor_key(b'H', key.modifiers, app_cursor, key.kind, report_events),
        KeyCode::End => cursor_key(b'F', key.modifiers, app_cursor, key.kind, report_events),
        KeyCode::Delete => csi_tilde_key(3, key.modifiers, key.kind, report_events),
        KeyCode::Insert => csi_tilde_key(2, key.modifiers, key.kind, report_events),
        KeyCode::PageUp => csi_tilde_key(5, key.modifiers, key.kind, report_events),
        KeyCode::PageDown => csi_tilde_key(6, key.modifiers, key.kind, report_events),
        KeyCode::F(n) => {
            if let Some(event) = kitty_event_type(key.kind, report_events) {
                if let Some(final_byte) = b"PQRS".get(usize::from(n.saturating_sub(1))) {
                    return Some(
                        format!(
                            "\x1b[1;{}:{event}{}",
                            key_modifier_param(key.modifiers),
                            *final_byte as char
                        )
                        .into_bytes(),
                    );
                }
            }
            let code = match n {
                1..=4 => n + 10, // 11..14
                5 => 15,
                6 => 17,
                7 => 18,
                8 => 19,
                9 => 20,
                10 => 21,
                11 => 23,
                12 => 24,
                13 => 25,
                14 => 26,
                15 => 28,
                16 => 29,
                17 => 31,
                18 => 32,
                19 => 33,
                20 => 34,
                _ => return None,
            };
            csi_tilde_key(code, key.modifiers, key.kind, report_events)
        }
        _ => return None,
    };
    Some(bytes)
}

/// A native Windows key event can contain only the shifted punctuation and its
/// Shift modifier, not the unshifted key identity Kitty requires. Keep those
/// combinations on the pre-existing legacy path until the Windows input layer
/// can preserve the virtual-key or scan-code identity alongside the event.
/// Space keeps its canonical identity even with Shift held.
fn modified_char_has_canonical_identity(
    character: char,
    modifiers: KeyModifiers,
    windows: bool,
) -> bool {
    !windows
        || !modifiers.contains(KeyModifiers::SHIFT)
        || character.is_alphabetic()
        || character == ' '
}

/// Lowercase a key identity only when Unicode maps it to exactly one scalar.
fn single_lowercase_codepoint(character: char) -> char {
    let mut lowercase = character.to_lowercase();
    let first = lowercase.next().unwrap_or(character);
    if lowercase.next().is_none() {
        first
    } else {
        character
    }
}

fn legacy_control_byte(character: char) -> Option<u8> {
    Some(match character.to_ascii_lowercase() {
        'a'..='z' => (character.to_ascii_uppercase() as u8) & 0x1f,
        ' ' | '@' => 0,
        '[' => 0x1b,
        '\\' => 0x1c,
        ']' => 0x1d,
        '^' => 0x1e,
        // Ctrl+/ is the user-facing chord for the US control byte. Legacy
        // terminal input arrives through crossterm as Ctrl+7, while enhanced
        // keyboard protocols preserve `/`.
        '_' | '/' | '7' => 0x1f,
        _ => return None,
    })
}

fn csi(final_byte: u8) -> Vec<u8> {
    vec![0x1b, b'[', final_byte]
}

fn csi_u_char(
    character: char,
    modifiers: KeyModifiers,
    kind: KeyEventKind,
    report_events: bool,
) -> Vec<u8> {
    csi_u_code(u32::from(character), modifiers, kind, report_events)
}

fn csi_u_code(
    codepoint: u32,
    modifiers: KeyModifiers,
    kind: KeyEventKind,
    report_events: bool,
) -> Vec<u8> {
    let modifier = key_modifier_param(modifiers);
    match kitty_event_type(kind, report_events) {
        Some(event) => format!("\x1b[{codepoint};{modifier}:{event}u").into_bytes(),
        None if modifier == 1 => format!("\x1b[{codepoint}u").into_bytes(),
        None => format!("\x1b[{codepoint};{modifier}u").into_bytes(),
    }
}

fn kitty_event_type(kind: KeyEventKind, report_events: bool) -> Option<u8> {
    if !report_events || kind == KeyEventKind::Press {
        return None;
    }
    Some(if kind == KeyEventKind::Repeat { 2 } else { 3 })
}

fn kitty_key_supports_event_types(
    key: &KeyEvent,
    disambiguate: bool,
    report_all: bool,
    ctrl: bool,
    alt: bool,
    altgr: bool,
    windows: bool,
) -> bool {
    match key.code {
        KeyCode::Char(character) => {
            !altgr
                && modified_char_has_canonical_identity(character, key.modifiers, windows)
                && (report_all
                    || ctrl && disambiguate
                    || disambiguate
                        && (alt
                            || key.modifiers.intersects(
                                KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META,
                            )))
        }
        KeyCode::Enter => {
            report_all
                || disambiguate && (ctrl || key.modifiers.contains(KeyModifiers::SHIFT) || alt)
        }
        KeyCode::Tab | KeyCode::BackTab | KeyCode::Backspace => report_all,
        KeyCode::Esc => true,
        KeyCode::Left
        | KeyCode::Right
        | KeyCode::Up
        | KeyCode::Down
        | KeyCode::Home
        | KeyCode::End
        | KeyCode::Delete
        | KeyCode::Insert
        | KeyCode::PageUp
        | KeyCode::PageDown
        | KeyCode::F(1..=20) => true,
        _ => false,
    }
}

/// Encode a cursor key (arrows / Home / End). In application cursor mode
/// (DECCKM, `ESC[?1h`) an unmodified key is SS3 (`ESC O <letter>`) — the exact
/// bytes a real terminal sends after the app turned the mode on. Modified keys
/// keep the CSI `1;<mod>` form, since SS3 carries no modifier parameter.
fn cursor_key(
    final_byte: u8,
    modifiers: KeyModifiers,
    app_cursor: bool,
    kind: KeyEventKind,
    report_events: bool,
) -> Vec<u8> {
    if let Some(event) = kitty_event_type(kind, report_events) {
        format!(
            "\x1b[1;{}:{event}{}",
            key_modifier_param(modifiers),
            final_byte as char
        )
        .into_bytes()
    } else if app_cursor && key_modifier_param(modifiers) == 1 {
        vec![0x1b, b'O', final_byte]
    } else {
        csi_key(final_byte, modifiers)
    }
}

/// Xterm's modifier parameter: 1 + Shift + 2*Alt + 4*Ctrl + 8*Super +
/// 16*Hyper + 32*Meta. The extended bits match the Kitty keyboard protocol
/// values parsed by crossterm, so Command/Super survives when a terminal reports
/// it instead of translating the shortcut itself.
fn key_modifier_param(modifiers: KeyModifiers) -> u8 {
    1 + u8::from(modifiers.contains(KeyModifiers::SHIFT))
        + 2 * u8::from(modifiers.contains(KeyModifiers::ALT))
        + 4 * u8::from(modifiers.contains(KeyModifiers::CONTROL))
        + 8 * u8::from(modifiers.contains(KeyModifiers::SUPER))
        + 16 * u8::from(modifiers.contains(KeyModifiers::HYPER))
        + 32 * u8::from(modifiers.contains(KeyModifiers::META))
}

fn csi_key(final_byte: u8, modifiers: KeyModifiers) -> Vec<u8> {
    let modifier = key_modifier_param(modifiers);
    if modifier == 1 {
        csi(final_byte)
    } else {
        format!("\x1b[1;{modifier}{}", final_byte as char).into_bytes()
    }
}

fn csi_tilde_key(
    code: u8,
    modifiers: KeyModifiers,
    kind: KeyEventKind,
    report_events: bool,
) -> Vec<u8> {
    let modifier = key_modifier_param(modifiers);
    if let Some(event) = kitty_event_type(kind, report_events) {
        format!("\x1b[{code};{modifier}:{event}~").into_bytes()
    } else if modifier == 1 {
        format!("\x1b[{code}~").into_bytes()
    } else {
        format!("\x1b[{code};{modifier}~").into_bytes()
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod link_click_tests;
