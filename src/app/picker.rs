//! The folder picker — a modal to open (or create) a folder as a new **static
//! workspace** (workspace). The "+" button opens it: browse the filesystem, pick an
//! existing folder, or make a new one (which opens immediately). When the browsed
//! folder is a git repo it offers a second action row, **"Open with new
//! worktree"** (`w` also triggers it). The front door for workspaces and worktrees.

use std::path::{Path, PathBuf};

use super::*;

/// One entry in the browsed directory — a subfolder (navigable) or a file
/// (shown so you can see the folder has content, but not selectable).
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
}

/// State of the open folder picker (workspace chooser).
pub struct FolderPicker {
    /// The directory currently being browsed.
    pub path: PathBuf,
    /// Folders + files in `path`, dirs first then files (dotfiles unless
    /// [`FolderPicker::show_hidden`]).
    pub entries: Vec<Entry>,
    /// Cursor into the row list (see [`Row`] / [`FolderPicker::row`]).
    pub cursor: usize,
    /// When making a new folder, the name being typed.
    pub creating: Option<String>,
    /// macOS-style "Go to" input. Enter navigates to this path but deliberately
    /// does not open it as a workspace; the OpenFolder row remains confirmation.
    pub going_to: Option<String>,
    /// Tab-completion cycle for [`FolderPicker::going_to`]. Cleared on edit/paste.
    pub(crate) go_to_cycle: Option<GoToCycle>,
    /// Generation the Go to field currently accepts completion scans for. Every
    /// edit and every directory change bumps it, so a scan still in flight is
    /// discarded on arrival instead of completing against text or a folder it
    /// was never listed for.
    pub(crate) go_to_generation: u64,
    /// Generation of the completion scan currently queued on the filesystem
    /// worker, if any. Keeps Tab to one bounded job, and carrying the generation
    /// means a late scan releases only its own slot, never a newer scan's.
    pub(crate) go_to_scanning: Option<u64>,
    /// Last filesystem error (e.g. permission denied), shown in the modal.
    pub error: Option<String>,
    /// Whether the browsed folder is a git repo — adds the "Open with new
    /// worktree" row (and the `w` accelerator). Recomputed when the path changes.
    pub is_repo: bool,
    /// Whether dotfile entries are listed (`.` toggles).
    pub show_hidden: bool,
}

/// A selectable row in the picker. The action rows lead; the directory entries
/// follow. The "open with worktree" row only exists when the folder is a repo.
#[derive(Debug)]
pub enum Row {
    /// Open the browsed folder as a workspace.
    OpenFolder,
    /// Create a git worktree of the browsed repo (then open it).
    OpenWorktree,
    /// Jump to the user's home directory without opening it.
    Home,
    /// `..` — go to the parent directory.
    Up,
    /// `entries[idx]`.
    Entry(usize),
}

/// Mouse targets rendered by the picker. Modal is last in hit-test order so
/// rows and the footer hints remain interactive while inert modal space simply
/// keeps the picker open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerHit {
    OpenWorkspaceTab,
    RemoteMachineTab,
    Row(usize),
    /// A footer key hint; a click behaves exactly like pressing that key.
    Hint(KeyCode),
    Modal,
}

/// Tab-completion cycle while the Go to field is active.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GoToCycle {
    /// Display parent, including the trailing `/` or `\` when the user typed one.
    parent: String,
    matches: Vec<String>,
    /// `None` while showing the shared prefix; `Some` once cycling names.
    index: Option<usize>,
}

impl FolderPicker {
    /// Number of action rows before the directory entries: "open" + (optional)
    /// "open with worktree" + "home" + "..".
    fn leading(&self) -> usize {
        if self.is_repo {
            4
        } else {
            3
        }
    }

    /// Total selectable rows.
    pub fn row_count(&self) -> usize {
        self.leading() + self.entries.len()
    }

    /// Classify the row at index `i`.
    pub fn row(&self, i: usize) -> Row {
        match (i, self.is_repo) {
            (0, _) => Row::OpenFolder,
            (1, true) => Row::OpenWorktree,
            (1, false) | (2, true) => Row::Home,
            (2, false) | (3, true) => Row::Up,
            _ => Row::Entry(i - self.leading()),
        }
    }
}

fn unquote_go_to(input: &str) -> &str {
    let entered = input.trim();
    entered
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
        .or_else(|| {
            entered
                .strip_prefix('\'')
                .and_then(|text| text.strip_suffix('\''))
        })
        .unwrap_or(entered)
        .trim()
}

fn resolve_go_to_path(
    entered: &str,
    current: Option<&Path>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if entered == "~" {
        home.map(Path::to_path_buf)
    } else if let Some(rest) = entered
        .strip_prefix("~/")
        .or_else(|| entered.strip_prefix("~\\"))
    {
        home.map(|home| home.join(rest))
    } else {
        let path = PathBuf::from(entered);
        Some(if path.is_absolute() {
            path
        } else {
            current.map(|c| c.join(&path)).unwrap_or(path)
        })
    }
}

fn chars_match_ignore_case(a: char, b: char) -> bool {
    a.to_lowercase().eq(b.to_lowercase())
}

fn names_equal_ignore_case(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

fn name_has_prefix_ignore_case(name: &str, prefix: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    let mut chars = name.chars();
    for pc in prefix.chars() {
        match chars.next() {
            Some(nc) if chars_match_ignore_case(nc, pc) => {}
            _ => return false,
        }
    }
    true
}

fn common_name_prefix(names: &[String]) -> String {
    let Some(first) = names.first() else {
        return String::new();
    };
    let mut prefix: Vec<char> = first.chars().collect();
    for name in &names[1..] {
        let mut shared = Vec::new();
        for (a, b) in prefix.iter().copied().zip(name.chars()) {
            if chars_match_ignore_case(a, b) {
                shared.push(a);
            } else {
                break;
            }
        }
        prefix = shared;
        if prefix.is_empty() {
            break;
        }
    }
    prefix.into_iter().collect()
}

/// Separators the Go to field splits on. `\` counts only where the OS agrees:
/// on Unix it is an ordinary character in a directory name, so a folder literally
/// called `lit\folder` stays one component — which is how [`resolve_go_to_path`]
/// and Enter already treat it.
const PATH_SEPS: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };

fn is_path_sep(c: char) -> bool {
    PATH_SEPS.contains(&c)
}

/// Length of a leading `~/` or `~\` home stem. Enter accepts both spellings on
/// every platform, so both are a component boundary here even where `\` is not
/// a separator.
fn home_stem_len(text: &str) -> usize {
    // Both spellings are ASCII, so this is always a character boundary.
    usize::from(text.starts_with("~/") || text.starts_with("~\\")) * 2
}

/// Delete the last path component, including a trailing separator.
/// `foo/bar/` and `foo/bar` both become `foo/`.
fn delete_last_path_word(buf: &mut String) {
    let mut chars: Vec<char> = buf.chars().collect();
    // Stop at a `~/` or `~\` stem while something still follows it, so deleting
    // a name does not silently turn a home path into a relative one. Once only
    // the stem is left it deletes like any other component (`~/` clears).
    let floor = match home_stem_len(buf) {
        stem if stem > 0 && chars.len() > stem => stem,
        _ => 0,
    };
    while chars.len() > floor && chars.last().copied().is_some_and(is_path_sep) {
        chars.pop();
    }
    while chars.len() > floor && chars.last().copied().is_some_and(|c| !is_path_sep(c)) {
        chars.pop();
    }
    *buf = chars.into_iter().collect();
}

fn is_word_delete_key(key: KeyEvent) -> bool {
    match key.code {
        KeyCode::Backspace
            if key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) =>
        {
            true
        }
        KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => true,
        _ => false,
    }
}

fn split_go_to_stem(entered: &str) -> (String, String, char) {
    // A leading `~/` (or `~\`, which Enter also accepts) is a stem, not a name:
    // skip it so the tilde is never treated as something to complete, and so the
    // remainder still resolves through `$HOME` on every platform.
    let home = home_stem_len(entered);
    match entered[home..].rfind(PATH_SEPS) {
        Some(offset) => {
            let i = home + offset;
            let sep = entered[i..].chars().next().unwrap_or('/');
            (
                entered[..=i].to_string(),
                entered[i + sep.len_utf8()..].to_string(),
                sep,
            )
        }
        None => (
            entered[..home].to_string(),
            entered[home..].to_string(),
            '/',
        ),
    }
}

/// Candidate names carried back to the app loop for cycling. Stepping through
/// more than this is not useful, and the list must stay bounded because a
/// pathological directory would otherwise hand the loop an unbounded `Vec`.
const MAX_GO_TO_MATCHES: usize = 512;

/// One bounded directory listing: the names kept for cycling, plus the prefix
/// shared by *every* match. The prefix is folded over all of them, including any
/// dropped past [`MAX_GO_TO_MATCHES`], so a truncated listing can still only
/// complete text the whole set agrees on.
struct GoToMatches {
    names: Vec<String>,
    common: String,
}

fn list_go_to_dirs(dir: &Path, typed_name: &str, show_hidden: bool) -> GoToMatches {
    let include_hidden = show_hidden || typed_name.starts_with('.');
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return GoToMatches {
            names: Vec::new(),
            common: String::new(),
        };
    };
    let mut names: Vec<String> = Vec::new();
    let mut extra: Option<String> = None;
    for entry in read_dir.filter_map(Result::ok) {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name == "." || name == ".." {
            continue;
        }
        if !include_hidden && name.starts_with('.') {
            continue;
        }
        if !name_has_prefix_ignore_case(&name, typed_name) {
            continue;
        }
        // Cheap name filters run first so only real candidates cost a `stat`.
        // `DirEntry::file_type` describes the link itself, which would hide a
        // symlinked directory that Enter happily navigates into; resolve the
        // joined path instead so Tab and Enter agree on what is a folder.
        if !dir.join(&name).is_dir() {
            continue;
        }
        if names.len() < MAX_GO_TO_MATCHES {
            names.push(name);
            continue;
        }
        // Past the cap the name is no longer offered, but it still constrains
        // what the shared prefix may claim.
        extra = Some(match extra {
            Some(prefix) => common_name_prefix(&[prefix, name]),
            None => name,
        });
    }
    names.sort_by(|a, b| {
        a.to_lowercase()
            .cmp(&b.to_lowercase())
            .then_with(|| a.cmp(b))
    });
    let mut common = common_name_prefix(&names);
    if let Some(extra) = extra {
        common = common_name_prefix(&[common, extra]);
    }
    GoToMatches { names, common }
}

fn cycle_go_to(cycle: &GoToCycle, reverse: bool) -> Option<(String, GoToCycle)> {
    if cycle.matches.is_empty() {
        return None;
    }
    let n = cycle.matches.len();
    let index = match cycle.index {
        None if reverse => n - 1,
        None => 0,
        Some(i) if reverse => (i + n - 1) % n,
        Some(i) => (i + 1) % n,
    };
    Some((
        format!("{}{}", cycle.parent, cycle.matches[index]),
        GoToCycle {
            parent: cycle.parent.clone(),
            matches: cycle.matches.clone(),
            index: Some(index),
        },
    ))
}

/// Immutable inputs for one Go to completion scan. Owned by the job so the
/// filesystem work borrows nothing from `App`.
pub(crate) struct GoToScan {
    input: String,
    current: PathBuf,
    home: Option<PathBuf>,
    show_hidden: bool,
    reverse: bool,
}

impl GoToScan {
    /// Runs on the filesystem worker: one `read_dir` of one directory, bounded by
    /// [`MAX_GO_TO_MATCHES`]. Touches nothing owned by the app loop.
    pub(crate) fn run(&self) -> Option<(String, Option<GoToCycle>)> {
        scan_go_to(
            &self.input,
            &self.current,
            self.home.as_deref(),
            self.show_hidden,
            self.reverse,
        )
    }
}

/// The filesystem half of completion: resolve the typed stem, list the one
/// directory it names, and decide what the field should show. Pure with respect
/// to `App`, so it is safe to run off the loop.
fn scan_go_to(
    input: &str,
    current: &Path,
    home: Option<&Path>,
    show_hidden: bool,
    reverse: bool,
) -> Option<(String, Option<GoToCycle>)> {
    let entered = unquote_go_to(input);
    if entered == "~" {
        return Some(("~/".to_string(), None));
    }

    let (parent, name, sep) = if entered.is_empty() {
        (String::new(), String::new(), '/')
    } else {
        split_go_to_stem(entered)
    };
    let list_dir = if parent.is_empty() {
        current.to_path_buf()
    } else {
        resolve_go_to_path(&parent, Some(current), home)?
    };
    if !list_dir.is_dir() {
        return None;
    }

    let GoToMatches { names, common } = list_go_to_dirs(&list_dir, &name, show_hidden);
    match names.len() {
        0 => None,
        1 => Some((format!("{}{}{sep}", parent, names[0]), None)),
        _ => {
            // Arm the cycle at the name the field is about to show, when that
            // text is itself one of the matches, so the next Tab steps past it
            // instead of redrawing it (`foo` alongside `foobar`). Otherwise the
            // shared prefix is not a directory of its own and cycling starts
            // from the top.
            let at = names
                .iter()
                .position(|m| names_equal_ignore_case(m, &common));
            let next_cycle = GoToCycle {
                parent: parent.clone(),
                matches: names,
                index: at,
            };
            if !names_equal_ignore_case(&name, &common) {
                Some((format!("{parent}{common}"), Some(next_cycle)))
            } else {
                let (text, next) = cycle_go_to(&next_cycle, reverse)?;
                Some((text, Some(next)))
            }
        }
    }
}

/// Whole-completion composition, kept for focused tests. Production splits the
/// two halves: cycling steps on the app loop, scanning runs on the worker.
#[cfg(test)]
fn complete_go_to(
    input: &str,
    current: &Path,
    home: Option<&Path>,
    show_hidden: bool,
    cycle: Option<&GoToCycle>,
    reverse: bool,
) -> Option<(String, Option<GoToCycle>)> {
    match cycle {
        Some(cycle) => {
            let (text, next) = cycle_go_to(cycle, reverse)?;
            Some((text, Some(next)))
        }
        None => scan_go_to(input, current, home, show_hidden, reverse),
    }
}

impl App {
    /// Open the folder picker, starting in the active workspace's folder (or `$HOME`).
    pub fn open_folder_picker(&mut self) {
        let start = self
            .workspaces
            .get(self.active_ws)
            .map(|w| w.cwd.clone())
            .filter(|p| p.is_dir())
            .or_else(crate::platform::home_dir)
            .unwrap_or_else(|| PathBuf::from("/"));
        self.open_folder_picker_at(start);
    }

    /// Open the folder picker starting at `start` (falls back to `$HOME` if it's
    /// not a directory).
    pub fn open_folder_picker_at(&mut self, start: PathBuf) {
        let start = start
            .is_dir()
            .then_some(start)
            .or_else(crate::platform::home_dir)
            .unwrap_or_else(|| PathBuf::from("/"));
        self.picker = Some(FolderPicker {
            path: start,
            entries: Vec::new(),
            cursor: 0,
            creating: None,
            going_to: None,
            go_to_cycle: None,
            go_to_generation: 0,
            go_to_scanning: None,
            error: None,
            is_repo: false,
            show_hidden: false,
        });
        self.picker_refresh();
    }

    pub fn close_folder_picker(&mut self) {
        // Retire the generation so a scan in flight cannot apply to a picker the
        // user reopens later. The abandoned listing still occupies IoJobs until
        // it lands; do not clear inflight here.
        self.picker_go_to_generation = self.picker_go_to_generation.wrapping_add(1);
        self.picker_go_to_rescan = None;
        self.picker = None;
    }

    /// Hand the remote tab to the owner-local thin client. The selected server
    /// deliberately receives no profile fields or SSH destination. Keep the
    /// picker alive underneath the client-owned tab so both tabs share one
    /// modal backdrop, rectangle, resize lifecycle, and filesystem position.
    pub fn picker_open_remote_machine(&mut self) {
        if self.client_machine_capable {
            self.pending_machine_create = true;
        }
    }

    /// Re-read the browsed path's entries (folders + files), dirs first.
    fn picker_refresh(&mut self) {
        // Any re-read means the browsed directory may have moved under an open Go
        // to field (row click, `..`, Home, hidden toggle). Completion candidates
        // describe the directory they were listed from, so retire them here — the
        // one choke point every navigation path already passes through.
        self.invalidate_go_to_completion();
        // Remember which entry the cursor highlights so filter changes (e.g.
        // `.` hiding dotfiles) re-anchor the selection by identity instead of
        // leaving it at a numeric index that may now point elsewhere.
        let selected = self.picker.as_ref().and_then(|p| match p.row(p.cursor) {
            Row::Entry(idx) => p.entries.get(idx).map(|e| e.name.clone()),
            _ => None,
        });
        if let Some(p) = self.picker.as_mut() {
            let mut entries: Vec<Entry> = std::fs::read_dir(&p.path)
                .map(|rd| {
                    rd.filter_map(Result::ok)
                        .filter_map(|e| {
                            let name = e.file_name().into_string().ok()?;
                            if !p.show_hidden && name.starts_with('.') {
                                return None;
                            }
                            let is_dir = e.file_type().map(|ty| ty.is_dir()).unwrap_or(false);
                            Some(Entry { name, is_dir })
                        })
                        .collect()
                })
                .unwrap_or_default();
            // Folders first, then files; each alphabetical (case-insensitive).
            entries.sort_by(|a, b| {
                b.is_dir
                    .cmp(&a.is_dir)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
            p.entries = entries;
            if let Some(name) = selected {
                match p.entries.iter().position(|e| e.name == name) {
                    Some(pos) => p.cursor = p.leading() + pos,
                    // Highlighted entry was filtered out: fall back to the
                    // last fixed action row instead of letting the stale
                    // index land on some other directory.
                    None => p.cursor = p.leading() - 1,
                }
            }
            p.is_repo = crate::git::local::is_repo(&p.path);
            p.cursor = p.cursor.min(p.row_count().saturating_sub(1));
        }
    }

    /// Show/hide dotfile entries (`.` or the footer hint).
    pub fn picker_toggle_hidden(&mut self) {
        if let Some(p) = self.picker.as_mut() {
            p.show_hidden = !p.show_hidden;
        }
        self.picker_refresh();
    }

    /// The "Open with new worktree" row (or `w`): create a git worktree of the
    /// browsed repo. Hands off to the branch prompt (targeting this folder), so
    /// the flow matches `Ctrl+Space G`.
    fn picker_make_worktree(&mut self) {
        let repo = self
            .picker
            .as_ref()
            .filter(|p| p.is_repo)
            .map(|p| p.path.clone());
        if let Some(repo) = repo {
            self.picker = None;
            self.worktree_repo = Some(repo);
            self.worktree_prompt = Some(String::new());
        }
    }

    /// Consume a paste without letting it reach the pane behind the picker.
    /// Text sub-modes receive text; otherwise a pasted path navigates directly.
    pub fn picker_paste(&mut self, raw: &str) {
        let text: String = raw.chars().filter(|c| !c.is_control()).collect();
        if text.is_empty() {
            return;
        }
        if let Some(picker) = self.picker.as_mut() {
            if let Some(buffer) = picker.creating.as_mut() {
                buffer.push_str(&text);
                picker.error = None;
                return;
            }
            if let Some(buffer) = picker.going_to.as_mut() {
                buffer.push_str(&text);
                picker.error = None;
                self.invalidate_go_to_completion();
                return;
            }
        }
        self.picker_go_to(text);
    }

    /// Key handling while the folder picker is open.
    pub fn handle_picker_key(&mut self, key: KeyEvent) {
        // New-folder name input sub-mode.
        if let Some(p) = self.picker.as_mut() {
            if let Some(buf) = p.creating.as_mut() {
                match key.code {
                    KeyCode::Esc => {
                        p.creating = None;
                        p.error = None;
                    }
                    KeyCode::Enter => {
                        let name = buf.clone();
                        self.picker_create_folder(name);
                    }
                    _ if is_word_delete_key(key) => delete_last_path_word(buf),
                    KeyCode::Backspace => {
                        buf.pop();
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        buf.push(c);
                    }
                    _ => {}
                }
                return;
            }
        }
        if self.picker.as_ref().is_some_and(|p| p.going_to.is_some()) {
            // Tab completion schedules a directory scan; one per press.
            if super::is_key_repeat(&key) && matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
                return;
            }
            match key.code {
                KeyCode::Esc => {
                    self.invalidate_go_to_completion();
                    if let Some(p) = self.picker.as_mut() {
                        p.going_to = None;
                        p.error = None;
                    }
                }
                KeyCode::Enter => {
                    let path = self
                        .picker
                        .as_ref()
                        .and_then(|p| p.going_to.clone())
                        .unwrap_or_default();
                    self.picker_go_to(path);
                }
                KeyCode::Tab | KeyCode::BackTab => {
                    let reverse = matches!(key.code, KeyCode::BackTab)
                        || key.modifiers.contains(KeyModifiers::SHIFT);
                    self.picker_complete_go_to(reverse);
                }
                _ if is_word_delete_key(key) => {
                    if let Some(p) = self.picker.as_mut() {
                        if let Some(buf) = p.going_to.as_mut() {
                            delete_last_path_word(buf);
                        }
                        p.error = None;
                    }
                    self.invalidate_go_to_completion();
                }
                KeyCode::Backspace => {
                    if let Some(p) = self.picker.as_mut() {
                        if let Some(buf) = p.going_to.as_mut() {
                            buf.pop();
                        }
                        p.error = None;
                    }
                    self.invalidate_go_to_completion();
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(p) = self.picker.as_mut() {
                        if let Some(buf) = p.going_to.as_mut() {
                            buf.push(c);
                        }
                        p.error = None;
                    }
                    self.invalidate_go_to_completion();
                }
                _ => {}
            }
            return;
        }
        // Browsing re-reads a directory on the app loop, and the hidden toggle
        // and Home refresh too. Only cursor movement repeats while held.
        if super::is_key_repeat(&key)
            && !matches!(
                key.code,
                KeyCode::Char('j' | 'k') | KeyCode::Down | KeyCode::Up
            )
        {
            return;
        }
        match key.code {
            KeyCode::Tab | KeyCode::BackTab if self.client_machine_capable => {
                self.picker_open_remote_machine()
            }
            KeyCode::Char('j') | KeyCode::Down => self.picker_move(1),
            KeyCode::Char('k') | KeyCode::Up => self.picker_move(-1),
            KeyCode::Left | KeyCode::Backspace | KeyCode::Char('h') => self.picker_up(),
            KeyCode::Right | KeyCode::Char('l') => self.picker_descend(),
            KeyCode::Enter => self.picker_activate(),
            KeyCode::Char('n') => {
                self.invalidate_go_to_completion();
                if let Some(p) = self.picker.as_mut() {
                    p.creating = Some(String::new());
                    p.going_to = None;
                    p.error = None;
                }
            }
            KeyCode::Char('g') => self.picker_start_go_to(),
            KeyCode::Char('.') => self.picker_toggle_hidden(),
            KeyCode::Home | KeyCode::Char('~') => self.picker_home(),
            KeyCode::Char('w') => self.picker_make_worktree(),
            KeyCode::Esc | KeyCode::Char('q') => self.close_folder_picker(),
            _ => {}
        }
    }

    fn picker_move(&mut self, delta: i32) {
        if let Some(p) = self.picker.as_mut() {
            let max = p.row_count().saturating_sub(1) as i32;
            p.cursor = (p.cursor as i32 + delta).clamp(0, max) as usize;
        }
    }

    /// Wheel-scroll the browse list by `delta` rows (cursor stays in view).
    pub fn picker_scroll(&mut self, delta: i32) {
        self.picker_move(delta);
    }

    /// Browse up to the parent directory.
    fn picker_up(&mut self) {
        if let Some(p) = self.picker.as_mut() {
            if let Some(parent) = p.path.parent() {
                p.path = parent.to_path_buf();
                p.cursor = 0;
            }
        }
        self.picker_refresh();
    }

    /// Browse the home directory without opening a workspace.
    fn picker_home(&mut self) {
        let Some(home) = crate::platform::home_dir().filter(|path| path.is_dir()) else {
            let error = self.catalog.home_unavailable.to_string();
            if let Some(p) = self.picker.as_mut() {
                p.error = Some(error);
            }
            return;
        };
        if let Some(p) = self.picker.as_mut() {
            p.path = home;
            p.cursor = 0;
            p.error = None;
        }
        self.picker_refresh();
    }

    /// Start the in-modal path navigator. It is intentionally separate from
    /// opening a workspace so Enter cannot accidentally confirm a folder.
    pub fn picker_start_go_to(&mut self) {
        self.invalidate_go_to_completion();
        if let Some(p) = self.picker.as_mut() {
            p.creating = None;
            p.going_to = Some(String::new());
            p.error = None;
        }
    }

    /// Tab-complete the Go to buffer. Failed completion leaves the field unchanged.
    ///
    /// Stepping an already-listed cycle is pure in-memory work and stays on the
    /// loop, so held Tab never queues filesystem jobs. The first Tab for a stem
    /// needs a directory listing, which goes to the bounded worker instead of
    /// stalling the loop on a large or network-backed folder.
    fn picker_complete_go_to(&mut self, reverse: bool) {
        let Some(picker) = self.picker.as_ref() else {
            return;
        };
        let Some(input) = picker.going_to.as_deref() else {
            return;
        };
        if let Some(cycle) = picker.go_to_cycle.as_ref() {
            let stepped = cycle_go_to(cycle, reverse);
            if let Some((text, next)) = stepped {
                if let Some(p) = self.picker.as_mut() {
                    p.going_to = Some(text);
                    p.go_to_cycle = Some(next);
                    p.error = None;
                }
            }
            return;
        }
        // One scan at a time for the *current* text.
        if picker.go_to_scanning.is_some() {
            return;
        }
        // A superseded listing still occupies the shared IoJobs budget until it
        // lands. Remember the Tab instead of admitting another job that would
        // sit behind the stalled read on the single worker anyway.
        if self.picker_go_to_inflight {
            self.picker_go_to_rescan = Some(reverse);
            return;
        }
        let scan = GoToScan {
            input: input.to_string(),
            current: picker.path.clone(),
            home: crate::platform::home_dir(),
            show_hidden: picker.show_hidden,
            reverse,
        };
        let generation = self.begin_go_to_completion();
        let accepted = self.io_jobs.submit(self.app_tx.clone(), move || {
            let result = scan.run();
            Box::new(move |app| app.apply_go_to_completion(generation, result))
        });
        if accepted.is_ok() {
            self.picker_go_to_inflight = true;
            self.picker_go_to_rescan = None;
        } else if let Some(p) = self.picker.as_mut() {
            // A completion that cannot even be queued stays a no-op, like one
            // that finds nothing. Just free the slot for the next Tab.
            p.go_to_scanning = None;
        }
    }

    /// Claim the next completion generation and mark the scan pending. Separate
    /// from worker admission so focused tests can apply a deterministic result
    /// without scheduling a duplicate filesystem job.
    fn begin_go_to_completion(&mut self) -> u64 {
        self.picker_go_to_generation = self.picker_go_to_generation.wrapping_add(1);
        let generation = self.picker_go_to_generation;
        if let Some(p) = self.picker.as_mut() {
            p.go_to_generation = generation;
            p.go_to_scanning = Some(generation);
        }
        generation
    }

    /// Retire whatever completion the Go to field currently accepts: drops an
    /// armed cycle and fences any scan still in flight. Every edit and every
    /// directory change routes through here.
    ///
    /// The UI slot is released so the field is not waiting on a doomed listing.
    /// The worker occupancy is not: a filesystem read cannot be cancelled, and
    /// the single IoJobs thread would run a replacement behind the stalled one
    /// anyway. A later Tab sets [`App::picker_go_to_rescan`] instead of admitting
    /// another job into the shared eight-job budget.
    fn invalidate_go_to_completion(&mut self) {
        self.picker_go_to_generation = self.picker_go_to_generation.wrapping_add(1);
        let generation = self.picker_go_to_generation;
        if let Some(p) = self.picker.as_mut() {
            p.go_to_generation = generation;
            p.go_to_cycle = None;
            p.go_to_scanning = None;
        }
    }

    /// Apply a completion scan started by [`App::picker_complete_go_to`]. A
    /// result whose `generation` is not the one the field still waits on — closed,
    /// reopened, edited, or navigated since — is dropped, because its candidates
    /// describe text or a folder that is no longer on screen. Nothing here
    /// touches the filesystem.
    pub(crate) fn apply_go_to_completion(
        &mut self,
        generation: u64,
        result: Option<(String, Option<GoToCycle>)>,
    ) -> bool {
        self.picker_go_to_inflight = false;
        let reverse = {
            let Some(p) = self.picker.as_mut() else {
                self.picker_go_to_rescan = None;
                return false;
            };
            // Only this scan's own UI slot is freed: a newer one may already be
            // waiting on a later generation.
            if p.go_to_scanning == Some(generation) {
                p.go_to_scanning = None;
            }
            if p.go_to_generation == generation && p.going_to.is_some() {
                self.picker_go_to_rescan = None;
                let Some((text, cycle)) = result else {
                    return false;
                };
                p.going_to = Some(text);
                p.go_to_cycle = cycle;
                p.error = None;
                return true;
            }
            if p.going_to.is_some() && p.go_to_cycle.is_none() && p.go_to_scanning.is_none() {
                self.picker_go_to_rescan
            } else {
                None
            }
        };
        self.picker_go_to_rescan = None;
        if let Some(reverse) = reverse {
            self.picker_complete_go_to(reverse);
        }
        false
    }

    /// Resolve an entered path and browse to it. Absolute paths, paths relative
    /// to the currently browsed folder, and `~` / `~/...` are supported. A file
    /// path browses its parent directory without opening a workspace.
    fn picker_go_to(&mut self, input: String) {
        let entered = unquote_go_to(&input);
        if entered.is_empty() {
            let error = self.catalog.enter_folder_path.to_string();
            if let Some(p) = self.picker.as_mut() {
                p.error = Some(error);
            }
            return;
        }

        let current = self.picker.as_ref().map(|p| p.path.clone());
        let home = crate::platform::home_dir();
        let target = resolve_go_to_path(entered, current.as_deref(), home.as_deref());

        let target = target.and_then(|path| {
            if path.is_dir() {
                Some(path)
            } else if path.is_file() {
                path.parent().map(PathBuf::from)
            } else {
                None
            }
        });
        let Some(target) = target else {
            let error = format!("{}: {entered}", self.catalog.folder_not_found);
            if let Some(p) = self.picker.as_mut() {
                p.error = Some(error);
            }
            return;
        };

        if let Some(p) = self.picker.as_mut() {
            p.path = target;
            p.cursor = 0;
            p.going_to = None;
            p.error = None;
        }
        // Retires the completion generation along with the re-listing.
        self.picker_refresh();
    }

    /// Browse into the highlighted subdirectory (only folder entries navigate).
    fn picker_descend(&mut self) {
        let target = self.picker.as_ref().and_then(|p| match p.row(p.cursor) {
            Row::Entry(idx) => p
                .entries
                .get(idx)
                .filter(|e| e.is_dir)
                .map(|e| p.path.join(&e.name)),
            _ => None,
        });
        if let Some(t) = target {
            if let Some(p) = self.picker.as_mut() {
                p.path = t;
                p.cursor = 0;
            }
            self.picker_refresh();
        }
    }

    /// `⏎` / click — contextual on the highlighted row.
    pub fn picker_activate(&mut self) {
        let Some(row) = self.picker.as_ref().map(|p| p.row(p.cursor)) else {
            return;
        };
        match row {
            // Open the current folder as a new static workspace.
            Row::OpenFolder => {
                if let Some(p) = self.picker.take() {
                    self.create_workspace_at(p.path);
                }
            }
            Row::OpenWorktree => self.picker_make_worktree(),
            Row::Home => self.picker_home(),
            Row::Up => self.picker_up(),
            Row::Entry(_) => self.picker_descend(),
        }
    }

    /// Click a picker row (sets the cursor, then acts on it).
    pub fn picker_click(&mut self, row: usize) {
        if let Some(p) = self.picker.as_mut() {
            if row < p.row_count() {
                p.cursor = row;
            }
        }
        self.picker_activate();
    }

    fn picker_create_folder(&mut self, name: String) {
        let name = name.trim().to_string();
        if name.is_empty() {
            return;
        }
        let Some(p) = self.picker.as_mut() else {
            return;
        };
        let new = p.path.join(&name);
        if let Err(e) = std::fs::create_dir(&new) {
            p.error = Some(e.to_string());
            return;
        }
        // Open the brand-new folder as a workspace straight away — making a folder from
        // the workspace picker means "use this as my workspace", so don't make the
        // user then hunt for "open this folder".
        self.picker = None;
        self.create_workspace_at(new);
    }
}

#[cfg(test)]
mod tests;
