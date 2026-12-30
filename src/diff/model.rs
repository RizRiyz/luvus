use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::ids::PaneId;

type StackRowIndices = HashMap<(DiffSide, u32), usize>;
type SplitRowIndices = Vec<(Option<usize>, Option<usize>)>;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilesMode {
    #[default]
    Files,
    Diff,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLayoutPreference {
    #[default]
    Auto,
    Split,
    Stack,
}

impl DiffLayoutPreference {
    pub fn cycle(self) -> Self {
        match self {
            Self::Auto => Self::Split,
            Self::Split => Self::Stack,
            Self::Stack => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Split => "split",
            Self::Stack => "stack",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffMarkerStyle {
    #[default]
    Symbols,
    Bars,
    Both,
}

impl DiffMarkerStyle {
    pub fn cycle(self) -> Self {
        match self {
            Self::Symbols => Self::Bars,
            Self::Bars => Self::Both,
            Self::Both => Self::Symbols,
        }
    }

    pub fn reverse(self) -> Self {
        match self {
            Self::Symbols => Self::Both,
            Self::Bars => Self::Symbols,
            Self::Both => Self::Bars,
        }
    }

    pub fn shows_symbols(self) -> bool {
        matches!(self, Self::Symbols | Self::Both)
    }

    pub fn shows_bars(self) -> bool {
        matches!(self, Self::Bars | Self::Both)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffColorMode {
    #[default]
    Theme,
    Standard,
}

impl DiffColorMode {
    pub fn cycle(self) -> Self {
        match self {
            Self::Theme => Self::Standard,
            Self::Standard => Self::Theme,
        }
    }
}

/// Only reviewed structured adapters are accepted, never arbitrary difftool shell commands.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffProvider {
    Difftastic,
    #[default]
    #[serde(other)]
    Git,
}

impl DiffProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Git => "git",
            Self::Difftastic => "difftastic",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffFilter {
    #[default]
    All,
    Unviewed,
    ModifiedSinceReview,
    HasNotes,
}

impl DiffFilter {
    pub fn label(self, catalog: &crate::i18n::Catalog) -> &'static str {
        let index = match self {
            Self::All => 0,
            Self::Unviewed => 1,
            Self::ModifiedSinceReview => 2,
            Self::HasNotes => 3,
        };
        catalog.diff_filter_labels[index]
    }

    pub fn cycle(self) -> Self {
        match self {
            Self::All => Self::Unviewed,
            Self::Unviewed => Self::ModifiedSinceReview,
            Self::ModifiedSinceReview => Self::HasNotes,
            Self::HasNotes => Self::All,
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum DiffLayer {
    Staged,
    Worktree,
    Untracked,
    Conflict,
    Commit { oid: String },
    Range { base_oid: String, head_oid: String },
}

impl DiffLayer {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::Worktree => "worktree",
            Self::Untracked => "untracked",
            Self::Conflict => "conflict",
            Self::Commit { .. } => "commit",
            Self::Range { .. } => "range",
        }
    }
}

/// A repository-relative path with a lossless wire/persistence representation.
///
/// `display` is never sent back to Git. `raw_hex` is reconstructed into the
/// platform path so tabs, newlines, rename arrows, and non-UTF-8 Unix bytes do
/// not become a different file after a JSON round trip.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct RepoPath {
    pub display: String,
    pub raw_hex: String,
}

impl RepoPath {
    pub fn from_path(path: &Path) -> Result<Self, String> {
        if path.is_absolute()
            || path.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return Err("change path must be repository-relative".to_string());
        }
        let raw = os_bytes(path.as_os_str());
        Ok(Self {
            display: path.to_string_lossy().into_owned(),
            raw_hex: hex_encode(&raw),
        })
    }

    pub fn to_path_buf(&self) -> Result<PathBuf, String> {
        let raw = hex_decode(&self.raw_hex)?;
        let path = PathBuf::from(os_string(raw)?);
        if path.as_os_str().is_empty()
            || path.is_absolute()
            || path.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return Err("stored change path is not repository-relative".to_string());
        }
        Ok(path)
    }
}

#[cfg(unix)]
fn os_bytes(value: &OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    value.as_bytes().to_vec()
}

#[cfg(not(unix))]
fn os_bytes(value: &OsStr) -> Vec<u8> {
    value.to_string_lossy().as_bytes().to_vec()
}

#[cfg(unix)]
fn os_string(value: Vec<u8>) -> Result<OsString, String> {
    use std::os::unix::ffi::OsStringExt;
    Ok(OsString::from_vec(value))
}

#[cfg(not(unix))]
fn os_string(value: Vec<u8>) -> Result<OsString, String> {
    String::from_utf8(value)
        .map(OsString::from)
        .map_err(|_| "stored path is not valid UTF-8 on this platform".to_string())
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(value: &str) -> Result<Vec<u8>, String> {
    if !value.len().is_multiple_of(2) {
        return Err("invalid path encoding".to_string());
    }
    let mut out = Vec::with_capacity(value.len() / 2);
    let bytes = value.as_bytes();
    for pair in bytes.as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0]).ok_or_else(|| "invalid path encoding".to_string())?;
        let lo = hex_nibble(pair[1]).ok_or_else(|| "invalid path encoding".to_string())?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct DiffKey {
    pub repo_id: String,
    pub worktree_id: String,
    pub layer: DiffLayer,
    pub old_path: Option<RepoPath>,
    pub new_path: Option<RepoPath>,
}

impl DiffKey {
    pub fn display_path(&self) -> &str {
        self.new_path
            .as_ref()
            .or(self.old_path.as_ref())
            .map(|p| p.display.as_str())
            .unwrap_or("")
    }

    pub fn git_path(&self) -> Result<PathBuf, String> {
        self.new_path
            .as_ref()
            .or(self.old_path.as_ref())
            .ok_or_else(|| "change has no path".to_string())?
            .to_path_buf()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffFileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    TypeChanged,
    Untracked,
    Conflict,
}

impl DiffFileStatus {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Added => "A",
            Self::Modified => "M",
            Self::Deleted => "D",
            Self::Renamed => "R",
            Self::Copied => "C",
            Self::TypeChanged => "T",
            Self::Untracked => "U",
            Self::Conflict => "!",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiffFile {
    pub key: DiffKey,
    pub status: DiffFileStatus,
    pub additions: Option<u32>,
    pub deletions: Option<u32>,
    pub binary: bool,
    #[serde(default)]
    pub unresolved_notes: usize,
    #[serde(default)]
    pub viewed_fingerprint: Option<String>,
    pub fingerprint: String,
}

impl DiffFile {
    pub fn viewed(&self) -> bool {
        self.viewed_fingerprint.as_deref() == Some(self.fingerprint.as_str())
    }

    pub fn modified_since_review(&self) -> bool {
        self.viewed_fingerprint
            .as_ref()
            .is_some_and(|seen| seen != &self.fingerprint)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiffSnapshot {
    pub generation: u64,
    pub fingerprint: String,
    pub repo_id: String,
    pub worktree_id: String,
    /// Workspace folder that requested this scan. It can be a subdirectory of
    /// `repo_root`, and prevents one workspace from rendering another's rows.
    pub visible_root: PathBuf,
    pub repo_root: PathBuf,
    pub branch: String,
    pub files: Vec<DiffFile>,
    pub omitted_files: usize,
}

#[derive(Clone, Debug)]
pub enum DiffListRow {
    Group(DiffLayer),
    File(usize),
}

#[derive(Debug)]
pub struct ProgressSaveWorker {
    pub key: DiffKey,
    pub fingerprint: Option<String>,
    pub handle: std::thread::JoinHandle<Result<(), String>>,
}

#[derive(Debug)]
pub struct DiffState {
    pub snapshot: Option<DiffSnapshot>,
    pub error: Option<String>,
    pub cursor: usize,
    pub scroll: usize,
    pub filter: DiffFilter,
    /// `\` path filter. Runtime only; it is not serialized or exposed on the API.
    pub list_query: crate::search::DockTextQuery,
    /// `/` path search within the rows that survive `filter` and `list_query`.
    pub list_search: crate::search::DockTextQuery,
    pub search_origin: Option<DiffKey>,
    /// Set when the selected file disappeared. Enter/a must not use the new occupant.
    pub activation_blocked: bool,
    pub list_search_miss: bool,
    pub selected_key: Option<DiffKey>,
    pub rows: Vec<DiffListRow>,
    pub status_generation: u64,
    pub status_inflight: bool,
    /// Workspace folder owned by the newest scheduled status scan.
    pub status_root: Option<PathBuf>,
    pub loaded_review: Option<String>,
    pub review_load_generation: u64,
    pub notes: Vec<crate::diff::notes::ReviewNote>,
    pub progress: crate::diff::notes::ReviewProgress,
    /// One save in flight; later toggles coalesce per key and drain in order.
    pub progress_save_inflight: bool,
    pub pending_progress: VecDeque<(DiffKey, Option<String>)>,
    /// Retained for the shutdown barrier, even if its completion is undispatched.
    pub progress_save_worker: Option<ProgressSaveWorker>,
    /// Local intent since the current review load began, including removals.
    pub progress_load_edits: Option<HashMap<DiffKey, Option<String>>>,
    pub selected_notes: std::collections::HashSet<String>,
    pub viewport: usize,
    pub scroll_detached: bool,
    cache: DiffCache,
}

impl Default for DiffState {
    fn default() -> Self {
        Self {
            snapshot: None,
            error: None,
            cursor: 0,
            scroll: 0,
            filter: DiffFilter::All,
            list_query: crate::search::DockTextQuery::default(),
            list_search: crate::search::DockTextQuery::default(),
            search_origin: None,
            activation_blocked: false,
            list_search_miss: false,
            selected_key: None,
            rows: Vec::new(),
            status_generation: 0,
            status_inflight: false,
            status_root: None,
            loaded_review: None,
            review_load_generation: 0,
            notes: Vec::new(),
            progress: crate::diff::notes::ReviewProgress::default(),
            progress_save_inflight: false,
            pending_progress: VecDeque::new(),
            progress_save_worker: None,
            progress_load_edits: None,
            selected_notes: std::collections::HashSet::new(),
            viewport: 0,
            scroll_detached: false,
            cache: DiffCache::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DiffSendScope {
    CurrentNote,
    SelectedNotes,
    #[default]
    CurrentFile,
    EntireReview,
}

impl DiffSendScope {
    pub fn cycle(self) -> Self {
        match self {
            Self::CurrentNote => Self::SelectedNotes,
            Self::SelectedNotes => Self::CurrentFile,
            Self::CurrentFile => Self::EntireReview,
            Self::EntireReview => Self::CurrentNote,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::CurrentNote => "current note",
            Self::SelectedNotes => "selected notes",
            Self::CurrentFile => "open notes in file",
            Self::EntireReview => "all open notes",
        }
    }
}

#[derive(Clone, Debug)]
pub struct DiffAgentChoice {
    pub pane: PaneId,
    pub label: String,
}

#[derive(Clone, Debug)]
pub struct DiffAgentPicker {
    pub view: PaneId,
    pub choices: Vec<DiffAgentChoice>,
    pub cursor: usize,
    pub scope: DiffSendScope,
}

pub(crate) fn diff_path_matches(file: &DiffFile, query: &crate::search::FuzzyQuery) -> bool {
    if query.is_empty() {
        return true;
    }
    let mut fields = Vec::new();
    if let Some(path) = &file.key.new_path {
        fields.push(crate::search::PreparedText::new(&path.display));
    }
    if let Some(path) = &file.key.old_path {
        let same = file
            .key
            .new_path
            .as_ref()
            .is_some_and(|new_path| new_path.display == path.display);
        if !same {
            fields.push(crate::search::PreparedText::new(&path.display));
        }
    }
    if fields.is_empty() {
        fields.push(crate::search::PreparedText::new(file.key.display_path()));
    }
    crate::search::prepared_hit(query, &fields)
}

impl DiffState {
    pub fn rebuild_rows(&mut self) {
        let old_cursor = self.cursor;
        let old_selected = self.selected_key.clone().or_else(|| {
            if self.activation_blocked {
                return None;
            }
            let index = match self.rows.get(self.cursor)? {
                DiffListRow::File(index) => *index,
                DiffListRow::Group(_) => return None,
            };
            self.snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.files.get(index))
                .map(|file| file.key.clone())
        });
        self.rows.clear();
        let Some(snapshot) = &self.snapshot else {
            self.cursor = 0;
            self.scroll = 0;
            self.scroll_detached = false;
            return;
        };
        let query = self.list_query.fuzzy();
        for layer in [
            DiffLayer::Staged,
            DiffLayer::Worktree,
            DiffLayer::Untracked,
            DiffLayer::Conflict,
        ] {
            let mut group = Vec::new();
            for (index, file) in snapshot.files.iter().enumerate() {
                if file.key.layer != layer {
                    continue;
                }
                let state_visible = match self.filter {
                    DiffFilter::All => true,
                    DiffFilter::Unviewed => !file.viewed(),
                    DiffFilter::ModifiedSinceReview => file.modified_since_review(),
                    DiffFilter::HasNotes => file.unresolved_notes > 0,
                };
                if state_visible && diff_path_matches(file, &query) {
                    group.push(index);
                }
            }
            if !group.is_empty() {
                self.rows.push(DiffListRow::Group(layer));
                self.rows.extend(group.into_iter().map(DiffListRow::File));
            }
        }
        let restored = old_selected.as_ref().and_then(|selected| {
            self.rows.iter().position(|row| {
                let DiffListRow::File(index) = row else {
                    return false;
                };
                snapshot
                    .files
                    .get(*index)
                    .is_some_and(|file| &file.key == selected)
            })
        });
        if let Some(position) = restored {
            self.cursor = position;
            self.activation_blocked = false;
        } else if old_selected.is_some() {
            // The file left the projection. Keep the numeric cursor for display
            // but do not remember the row that now occupies it. An empty list has
            // no such row, so the next file to arrive is an ordinary first row.
            self.selected_key = None;
            self.activation_blocked = !self.rows.is_empty();
            self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
        } else {
            self.activation_blocked &= !self.rows.is_empty();
            self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
            if matches!(self.rows.get(self.cursor), Some(DiffListRow::Group(_))) {
                self.move_cursor(1);
            }
        }
        if self.cursor != old_cursor || old_selected.is_some() && restored.is_none() {
            self.scroll_detached = false;
        }
        if !self.activation_blocked {
            self.selected_key = self.selected_file().map(|file| file.key.clone());
        }
        self.ensure_cursor_visible();
    }

    pub fn move_cursor(&mut self, delta: isize) {
        if self.rows.is_empty() {
            self.cursor = 0;
            return;
        }
        let mut cursor = self.cursor as isize;
        for _ in 0..self.rows.len() {
            cursor = (cursor + delta).clamp(0, self.rows.len().saturating_sub(1) as isize);
            if matches!(self.rows.get(cursor as usize), Some(DiffListRow::File(_))) {
                self.cursor = cursor as usize;
                return;
            }
            if cursor == 0 || cursor == self.rows.len().saturating_sub(1) as isize {
                break;
            }
        }
    }

    pub fn clamped_scroll(&self, cap: usize) -> usize {
        let max_scroll = self.rows.len().saturating_sub(cap);
        let mut scroll = self.scroll.min(max_scroll);
        if cap == 0 || self.scroll_detached {
            return scroll;
        }
        if self.cursor < scroll {
            scroll = self.cursor;
        } else if self.cursor >= scroll.saturating_add(cap) {
            scroll = self.cursor.saturating_sub(cap.saturating_sub(1));
        }
        scroll
    }

    pub fn ensure_cursor_visible(&mut self) {
        if self.viewport == 0 {
            return;
        }
        self.scroll = self.clamped_scroll(self.viewport);
    }

    pub fn selected_file(&self) -> Option<&DiffFile> {
        let snapshot = self.snapshot.as_ref()?;
        let DiffListRow::File(index) = self.rows.get(self.cursor)? else {
            return None;
        };
        snapshot.files.get(*index)
    }

    pub fn cache_get(
        &mut self,
        key: &DiffKey,
        context: u16,
        fingerprint: &str,
    ) -> Option<Arc<FileDiff>> {
        self.cache.get(key, context, fingerprint)
    }

    pub fn cache_insert(&mut self, context: u16, fingerprint: String, diff: Arc<FileDiff>) {
        self.cache.insert(context, fingerprint, diff);
    }
}

#[derive(Debug, Default)]
struct DiffCache {
    entries: HashMap<(DiffKey, u16, String), (Arc<FileDiff>, usize)>,
    order: VecDeque<(DiffKey, u16, String)>,
    bytes: usize,
}

impl DiffCache {
    fn get(&mut self, key: &DiffKey, context: u16, fingerprint: &str) -> Option<Arc<FileDiff>> {
        let cache_key = (key.clone(), context, fingerprint.to_string());
        let value = Arc::clone(&self.entries.get(&cache_key)?.0);
        self.order.retain(|existing| existing != &cache_key);
        self.order.push_back(cache_key);
        Some(value)
    }

    fn insert(&mut self, context: u16, fingerprint: String, diff: Arc<FileDiff>) {
        let key = (diff.key.clone(), context, fingerprint);
        let size = estimate_diff_bytes(&diff);
        if size > crate::diff::DIFF_CACHE_BYTE_CAP {
            return;
        }
        if let Some((_, old_size)) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(old_size);
        }
        self.order.retain(|existing| existing != &key);
        self.bytes = self.bytes.saturating_add(size);
        self.entries.insert(key.clone(), (diff, size));
        self.order.push_back(key);
        while self.bytes > crate::diff::DIFF_CACHE_BYTE_CAP {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some((_, removed)) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(removed);
            }
        }
    }
}

fn estimate_diff_bytes(diff: &FileDiff) -> usize {
    let text = diff
        .hunks
        .iter()
        .map(|hunk| {
            hunk.header.len() + hunk.lines.iter().map(|line| line.text.len()).sum::<usize>()
        })
        .sum::<usize>();
    text.saturating_add(diff.hunks.len() * std::mem::size_of::<DiffHunk>())
        .saturating_add(
            diff.hunks
                .iter()
                .map(|hunk| hunk.lines.len())
                .sum::<usize>()
                * std::mem::size_of::<DiffLine>(),
        )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Context,
    Addition,
    Deletion,
    Header,
    NoNewline,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: Arc<str>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub id: String,
    pub old_start: u32,
    pub new_start: u32,
    pub header: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileDiff {
    pub key: DiffKey,
    pub status: DiffFileStatus,
    pub additions: u32,
    pub deletions: u32,
    pub binary: bool,
    pub truncated: bool,
    pub omitted_lines: usize,
    pub hunks: Vec<DiffHunk>,
    /// Presentation is separate from the canonical Git patch and its counts.
    #[serde(skip)]
    pub presentation: Option<super::provider::Presentation>,
}

impl FileDiff {
    pub fn source_lines(&self) -> impl Iterator<Item = &DiffLine> {
        self.hunks
            .iter()
            .flat_map(|h| &h.lines)
            .chain(self.presentation.iter().flat_map(|p| p.source_lines()))
    }
}

#[derive(Clone, Debug)]
pub struct LoadedDiff {
    pub diff: Arc<FileDiff>,
    pub stack_rows: Vec<DiffLine>,
    pub split_rows: Vec<crate::diff::rows::SplitRow>,
    pub stack_indices: StackRowIndices,
    pub split_indices: SplitRowIndices,
    pub reconciled_notes: Vec<crate::diff::ReviewNote>,
}

impl LoadedDiff {
    pub fn prepare(diff: Arc<FileDiff>, reconciled_notes: Vec<crate::diff::ReviewNote>) -> Self {
        let (stack_rows, split_rows) = if let Some(presentation) =
            diff.presentation.as_ref().filter(|p| p.fallback.is_none())
        {
            (presentation.stack_rows(), presentation.split_rows())
        } else {
            (
                crate::diff::rows::stack_rows(&diff),
                crate::diff::rows::split_rows(&diff),
            )
        };
        let (stack_indices, split_indices) = build_row_indices(&stack_rows, &split_rows);
        Self {
            diff,
            stack_rows,
            split_rows,
            stack_indices,
            split_indices,
            reconciled_notes,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DiffLoad {
    Loading,
    Ready(Arc<FileDiff>),
    Conflict(String),
    Error(String),
}

#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum DiffSide {
    Old,
    #[default]
    New,
}

#[derive(Clone, Debug)]
pub struct DiffView {
    pub root: PathBuf,
    pub key: DiffKey,
    pub load: DiffLoad,
    pub stack_rows: Vec<DiffLine>,
    pub split_rows: Vec<crate::diff::rows::SplitRow>,
    pub stack_indices: StackRowIndices,
    pub split_indices: SplitRowIndices,
    pub request_token: u64,
    pub preference: DiffLayoutPreference,
    pub scroll: usize,
    pub selected: usize,
    pub selected_side: DiffSide,
    pub horizontal: usize,
    pub wrap: bool,
    pub context_lines: u16,
    pub show_line_numbers: bool,
    pub search: Option<crate::search::local::LocalSearch<crate::search::local::RowMatch>>,
    /// `n` arms source selection before the inline composer opens.
    pub note_selecting: bool,
    pub note_draft: Option<String>,
    pub note_edit_id: Option<String>,
    pub range_anchor: Option<(DiffSide, u32)>,
    pub dirty: bool,
}

impl DiffView {
    pub fn new(
        root: PathBuf,
        key: DiffKey,
        preference: DiffLayoutPreference,
        context_lines: u16,
        show_line_numbers: bool,
        wrap: bool,
    ) -> Self {
        Self {
            root,
            key,
            load: DiffLoad::Loading,
            stack_rows: Vec::new(),
            split_rows: Vec::new(),
            stack_indices: HashMap::new(),
            split_indices: Vec::new(),
            request_token: 0,
            preference,
            scroll: 0,
            selected: 0,
            selected_side: DiffSide::New,
            horizontal: 0,
            wrap,
            context_lines,
            show_line_numbers,
            search: None,
            note_selecting: false,
            note_draft: None,
            note_edit_id: None,
            range_anchor: None,
            dirty: false,
        }
    }

    pub fn search_begin(&mut self) {
        self.search = Some(crate::search::local::LocalSearch::editing());
    }

    pub fn search_push(&mut self, ch: char) {
        if let Some(search) = self.search.as_mut() {
            search.push(ch);
        }
    }

    pub fn search_backspace(&mut self) {
        if let Some(search) = self.search.as_mut() {
            search.backspace();
        }
    }

    pub fn search_clear(&mut self) {
        if let Some(search) = self.search.as_mut() {
            search.clear();
        }
    }

    pub fn search_commit(&mut self) {
        let Some(query) = self.search.as_ref().map(|search| search.query.clone()) else {
            return;
        };
        if query.is_empty() {
            self.search = None;
            return;
        }
        if let Some(search) = self.search.as_mut() {
            search.commit();
        }
        self.rebuild_search(query);
        self.activate_search_match();
    }

    pub fn search_toggle_case(&mut self) {
        let rebuild = self
            .search
            .as_mut()
            .is_some_and(|search| search.toggle_case());
        if rebuild {
            if let Some(query) = self.search.as_ref().map(|search| search.query.clone()) {
                self.rebuild_search(query);
                self.activate_search_match();
            }
        }
    }

    pub fn search_step(&mut self, forward: bool) {
        if self
            .search
            .as_mut()
            .is_some_and(|search| search.step(forward))
        {
            self.activate_search_match();
        }
    }

    /// Rebuild committed matches after an asynchronous diff reload replaces
    /// the row storage. Editing searches have no match coordinates to refresh.
    pub fn search_refresh(&mut self) {
        let query = self.search.as_ref().and_then(|search| {
            (!search.editing && !search.query.is_empty()).then(|| search.query.clone())
        });
        if let Some(query) = query {
            self.rebuild_search(query);
            self.activate_search_match();
        }
    }

    fn rebuild_search(&mut self, query: String) {
        let case_sensitive = self
            .search
            .as_ref()
            .is_some_and(|search| search.case_sensitive);
        let mut matches = Vec::new();
        let mut truncated = false;
        if let Some(matcher) = crate::search::local::LiteralMatcher::new(&query, case_sensitive) {
            for (row, line) in self.stack_rows.iter().enumerate() {
                let remaining = crate::search::local::LOCAL_MATCH_CAP.saturating_sub(matches.len());
                if remaining == 0 {
                    if matcher.has_match(&line.text) {
                        truncated = true;
                        break;
                    }
                    continue;
                }
                let (row_matches, row_truncated) = matcher.spans(&line.text, remaining);
                matches.extend(
                    row_matches
                        .into_iter()
                        .map(|search_match| crate::search::local::RowMatch::at(row, search_match)),
                );
                if row_truncated {
                    truncated = true;
                    break;
                }
            }
        }
        let current =
            crate::search::local::first_at_or_after(&matches, (self.selected, 0), |search_match| {
                (search_match.row, search_match.column)
            });
        if let Some(search) = self.search.as_mut() {
            search.query = query;
            search.editing = false;
            search.replace_matches(matches, current, truncated);
        }
    }

    fn activate_search_match(&mut self) {
        if let Some(row) = self
            .search
            .as_ref()
            .and_then(|search| search.matches.get(search.current))
            .map(|search_match| search_match.row)
        {
            self.selected = row;
        }
    }

    pub fn ensure_horizontal_visible(
        &mut self,
        pane_width: u16,
        marker_style: DiffMarkerStyle,
        split: bool,
    ) {
        if split || self.effective_wrap(pane_width) {
            self.horizontal = 0;
            return;
        }
        let Some(line) = self.stack_rows.get(self.selected) else {
            return;
        };
        let text_len = line.text.chars().count();
        let bar_w = if marker_style.shows_bars() { 1 } else { 0 };
        let symbol_w = if marker_style.shows_symbols() { 2 } else { 0 };
        let numbers_w = if self.show_line_numbers { 12 } else { 0 };
        let gutter_w = bar_w + symbol_w + numbers_w;
        let text_w = pane_width.saturating_sub(gutter_w as u16) as usize;
        if text_w == 0 {
            return;
        }
        if text_len <= text_w {
            self.horizontal = 0;
        } else if self.horizontal.saturating_add(text_w) > text_len
            || self.horizontal > text_len.saturating_sub(text_w)
        {
            self.horizontal = text_len.saturating_sub(text_w);
        }
    }

    pub fn effective_split(&self, pane_width: u16) -> bool {
        matches!(
            self.preference,
            DiffLayoutPreference::Split | DiffLayoutPreference::Auto
        ) && pane_width >= 96
    }

    /// Whether source text wraps in the current viewport.
    ///
    /// Split and Auto are responsive layouts. Their two-column form wraps each
    /// side independently, and their narrow Stack fallback must keep wrapping
    /// too. Only an explicitly selected Stack layout may opt into horizontal
    /// scrolling by disabling the Wrap preference.
    pub fn effective_wrap(&self, pane_width: u16) -> bool {
        self.wrap
            || self.effective_split(pane_width)
            || !matches!(self.preference, DiffLayoutPreference::Stack)
    }

    #[cfg(test)]
    pub fn rebuild_row_indices(&mut self) {
        (self.stack_indices, self.split_indices) =
            build_row_indices(&self.stack_rows, &self.split_rows);
    }

    pub fn split_row_for_stack(&self, stack: usize) -> usize {
        self.split_indices
            .iter()
            .position(|(old, new)| *old == Some(stack) || *new == Some(stack))
            .unwrap_or(0)
    }

    pub fn stack_row_for_split(&self, split: usize) -> Option<usize> {
        let (old, new) = *self.split_indices.get(split)?;
        match self.selected_side {
            DiffSide::Old => old.or(new),
            DiffSide::New => new.or(old),
        }
    }
}

fn build_row_indices(
    stack_rows: &[DiffLine],
    split_rows: &[crate::diff::rows::SplitRow],
) -> (StackRowIndices, SplitRowIndices) {
    let mut stack_indices = HashMap::new();
    let mut headers = Vec::new();
    for (index, line) in stack_rows.iter().enumerate() {
        if line.kind == DiffLineKind::Header {
            headers.push(index);
        }
        if let Some(number) = line.old_line {
            stack_indices.insert((DiffSide::Old, number), index);
        }
        if let Some(number) = line.new_line {
            stack_indices.insert((DiffSide::New, number), index);
        }
    }

    let mut header = 0;
    // No-newline markers have no source number. Their occurrence order is
    // stable across both projections, so preserve that order independently
    // of source-numbered rows.
    let mut no_newline = stack_rows
        .iter()
        .enumerate()
        .filter_map(|(index, line)| (line.kind == DiffLineKind::NoNewline).then_some(index));
    let split_indices = split_rows
        .iter()
        .map(|row| {
            if row
                .old
                .as_ref()
                .or(row.new.as_ref())
                .is_some_and(|line| line.kind == DiffLineKind::Header)
            {
                let index = headers.get(header).copied();
                header += 1;
                return (index, index);
            }
            if row
                .old
                .as_ref()
                .or(row.new.as_ref())
                .is_some_and(|line| line.kind == DiffLineKind::NoNewline)
            {
                let index = no_newline.next();
                return (index, index);
            }
            let old = row
                .old
                .as_ref()
                .and_then(|line| line.old_line)
                .and_then(|number| stack_indices.get(&(DiffSide::Old, number)))
                .copied();
            let new = row
                .new
                .as_ref()
                .and_then(|line| line.new_line)
                .and_then(|number| stack_indices.get(&(DiffSide::New, number)))
                .copied();
            (old, new)
        })
        .collect();
    (stack_indices, split_indices)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_key() -> DiffKey {
        DiffKey {
            repo_id: "repo".into(),
            worktree_id: "tree".into(),
            layer: DiffLayer::Worktree,
            old_path: Some(RepoPath::from_path(Path::new("src/lib.rs")).unwrap()),
            new_path: Some(RepoPath::from_path(Path::new("src/lib.rs")).unwrap()),
        }
    }

    #[test]
    fn repo_path_round_trips_and_rejects_escape() {
        let path = Path::new("src/a b.rs");
        let encoded = RepoPath::from_path(path).unwrap();
        assert_eq!(encoded.to_path_buf().unwrap(), path);
        assert!(RepoPath::from_path(Path::new("../secret")).is_err());
        assert!(RepoPath::from_path(Path::new("/tmp/secret")).is_err());
    }

    #[test]
    fn parsed_cache_never_reuses_a_stale_file_fingerprint() {
        let key = test_key();
        let diff = FileDiff {
            presentation: None,
            key: key.clone(),
            status: DiffFileStatus::Modified,
            additions: 0,
            deletions: 0,
            binary: false,
            truncated: false,
            omitted_lines: 0,
            hunks: Vec::new(),
        };
        let diff = Arc::new(diff);
        let mut state = DiffState::default();
        state.cache_insert(3, "before".into(), Arc::clone(&diff));
        let cached = state.cache_get(&key, 3, "before").unwrap();
        assert!(Arc::ptr_eq(&cached, &diff));
        assert!(state.cache_get(&key, 3, "after").is_none());
        assert!(state.cache_get(&key, 4, "before").is_none());
    }

    #[test]
    fn prepared_diff_shares_text_and_builds_navigation_indices() {
        let line = DiffLine {
            kind: DiffLineKind::Addition,
            old_line: None,
            new_line: Some(7),
            text: "shared source text".into(),
        };
        let diff = Arc::new(FileDiff {
            presentation: None,
            key: test_key(),
            status: DiffFileStatus::Modified,
            additions: 1,
            deletions: 0,
            binary: false,
            truncated: false,
            omitted_lines: 0,
            hunks: vec![DiffHunk {
                id: "h1".into(),
                old_start: 7,
                new_start: 7,
                header: "@@ -7,0 +7 @@".into(),
                lines: vec![line],
            }],
        });

        let loaded = LoadedDiff::prepare(Arc::clone(&diff), Vec::new());

        assert!(Arc::ptr_eq(&loaded.diff, &diff));
        assert!(Arc::ptr_eq(
            &loaded.diff.hunks[0].lines[0].text,
            &loaded.stack_rows[1].text,
        ));
        assert!(Arc::ptr_eq(
            &loaded.stack_rows[1].text,
            &loaded.split_rows[1].new.as_ref().unwrap().text,
        ));
        assert_eq!(
            serde_json::to_value(&loaded.diff.hunks[0].lines[0]).unwrap()["text"],
            "shared source text"
        );
        assert_eq!(loaded.stack_indices[&(DiffSide::New, 7)], 1);
        assert_eq!(loaded.split_indices[1], (None, Some(1)));
    }

    #[test]
    fn horizontal_visibility_clamps_without_hiding_the_selected_line() {
        let mut view = DiffView::new(
            PathBuf::from("/repo"),
            test_key(),
            DiffLayoutPreference::Stack,
            3,
            false,
            false,
        );
        view.stack_rows.push(DiffLine {
            kind: DiffLineKind::Context,
            old_line: Some(1),
            new_line: Some(1),
            text: "abcdefghijklmnopqrstuvwxyz".into(),
        });
        view.horizontal = usize::MAX;
        view.ensure_horizontal_visible(10, DiffMarkerStyle::Symbols, false);
        assert_eq!(view.horizontal, 18);
        assert!(view.horizontal < view.stack_rows[0].text.chars().count());

        view.stack_rows[0].text = "short".into();
        view.ensure_horizontal_visible(10, DiffMarkerStyle::Symbols, false);
        assert_eq!(view.horizontal, 0);
    }

    #[test]
    fn split_rows_map_to_stack_rows_on_the_selected_side() {
        let mut view = DiffView::new(
            PathBuf::from("/repo"),
            test_key(),
            DiffLayoutPreference::Split,
            3,
            false,
            false,
        );
        view.stack_rows = vec![
            DiffLine {
                kind: DiffLineKind::Header,
                old_line: None,
                new_line: None,
                text: "@@ -1,2 +1 @@".into(),
            },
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
        ];
        view.split_rows = vec![
            crate::diff::rows::SplitRow {
                old: Some(view.stack_rows[0].clone()),
                new: Some(view.stack_rows[0].clone()),
            },
            crate::diff::rows::SplitRow {
                old: Some(view.stack_rows[1].clone()),
                new: Some(view.stack_rows[3].clone()),
            },
            crate::diff::rows::SplitRow {
                old: Some(view.stack_rows[2].clone()),
                new: None,
            },
        ];
        view.rebuild_row_indices();

        view.selected_side = DiffSide::New;
        assert_eq!(view.stack_row_for_split(1), Some(3));
        view.selected_side = DiffSide::Old;
        assert_eq!(view.stack_row_for_split(1), Some(1));
        assert_eq!(view.stack_row_for_split(2), Some(2));
        assert_eq!(view.split_row_for_stack(3), 1);
    }

    #[test]
    fn no_newline_markers_keep_their_split_and_stack_positions() {
        let mut view = DiffView::new(
            PathBuf::from("/repo"),
            test_key(),
            DiffLayoutPreference::Split,
            3,
            false,
            false,
        );
        view.stack_rows = vec![
            DiffLine {
                kind: DiffLineKind::Header,
                old_line: None,
                new_line: None,
                text: "@@ -1 +1 @@".into(),
            },
            DiffLine {
                kind: DiffLineKind::Deletion,
                old_line: Some(1),
                new_line: None,
                text: "old".into(),
            },
            DiffLine {
                kind: DiffLineKind::NoNewline,
                old_line: None,
                new_line: None,
                text: "\\ No newline at end of file".into(),
            },
            DiffLine {
                kind: DiffLineKind::Header,
                old_line: None,
                new_line: None,
                text: "@@ -8 +8 @@".into(),
            },
            DiffLine {
                kind: DiffLineKind::Addition,
                old_line: None,
                new_line: Some(8),
                text: "new".into(),
            },
            DiffLine {
                kind: DiffLineKind::NoNewline,
                old_line: None,
                new_line: None,
                text: "\\ No newline at end of file".into(),
            },
        ];
        view.split_rows = vec![
            crate::diff::rows::SplitRow {
                old: Some(view.stack_rows[0].clone()),
                new: Some(view.stack_rows[0].clone()),
            },
            crate::diff::rows::SplitRow {
                old: Some(view.stack_rows[1].clone()),
                new: None,
            },
            crate::diff::rows::SplitRow {
                old: Some(view.stack_rows[2].clone()),
                new: None,
            },
            crate::diff::rows::SplitRow {
                old: Some(view.stack_rows[3].clone()),
                new: Some(view.stack_rows[3].clone()),
            },
            crate::diff::rows::SplitRow {
                old: None,
                new: Some(view.stack_rows[4].clone()),
            },
            crate::diff::rows::SplitRow {
                old: None,
                new: Some(view.stack_rows[5].clone()),
            },
        ];
        view.rebuild_row_indices();

        assert_eq!(view.split_indices[2], (Some(2), Some(2)));
        assert_eq!(view.split_indices[5], (Some(5), Some(5)));
        assert_eq!(view.split_row_for_stack(2), 2);
        assert_eq!(view.split_row_for_stack(5), 5);
        for side in [DiffSide::Old, DiffSide::New] {
            view.selected_side = side;
            assert_eq!(view.stack_row_for_split(2), Some(2));
            assert_eq!(view.stack_row_for_split(5), Some(5));
        }
    }

    #[test]
    fn wrapping_does_not_force_a_wide_split_view_into_stack() {
        let mut view = DiffView::new(
            PathBuf::from("/repo"),
            test_key(),
            DiffLayoutPreference::Split,
            3,
            true,
            true,
        );

        assert!(view.effective_split(96));
        assert!(!view.effective_split(95));
        view.horizontal = 12;
        view.ensure_horizontal_visible(120, DiffMarkerStyle::Symbols, true);
        assert_eq!(view.horizontal, 0);
        view.preference = DiffLayoutPreference::Stack;
        assert!(!view.effective_split(120));
    }

    #[test]
    fn responsive_layouts_keep_wrapping_when_the_viewport_falls_back_to_stack() {
        let mut view = DiffView::new(
            PathBuf::from("/repo"),
            test_key(),
            DiffLayoutPreference::Split,
            3,
            true,
            false,
        );

        assert!(view.effective_wrap(120));
        assert!(view.effective_wrap(80));
        view.horizontal = 12;
        view.ensure_horizontal_visible(80, DiffMarkerStyle::Symbols, false);
        assert_eq!(view.horizontal, 0);

        view.preference = DiffLayoutPreference::Auto;
        assert!(view.effective_wrap(80));
        view.preference = DiffLayoutPreference::Stack;
        assert!(!view.effective_wrap(80));
        view.wrap = true;
        assert!(view.effective_wrap(80));
    }

    #[test]
    fn search_refresh_rebuilds_committed_rows_without_committing_editor_input() {
        let mut view = DiffView::new(
            PathBuf::from("/repo"),
            test_key(),
            DiffLayoutPreference::Stack,
            3,
            false,
            false,
        );
        view.stack_rows = vec![DiffLine {
            kind: DiffLineKind::Context,
            old_line: Some(1),
            new_line: Some(1),
            text: "Needle".into(),
        }];
        view.search_begin();
        for ch in "needle".chars() {
            view.search_push(ch);
        }
        view.search_refresh();
        assert!(view.search.as_ref().unwrap().editing);
        assert!(view.search.as_ref().unwrap().matches.is_empty());

        view.search_commit();
        assert_eq!(view.search.as_ref().unwrap().matches.len(), 1);
        view.stack_rows = vec![DiffLine {
            kind: DiffLineKind::Context,
            old_line: Some(2),
            new_line: Some(2),
            text: "needle needle".into(),
        }];
        view.search_refresh();
        assert_eq!(view.search.as_ref().unwrap().matches.len(), 2);
        assert!(!view.search.as_ref().unwrap().editing);
    }

    #[test]
    fn row_rebuild_preserves_detached_scroll_until_selection_moves() {
        let key = test_key();
        let second_path = RepoPath::from_path(Path::new("src/second.rs")).unwrap();
        let second_key = DiffKey {
            new_path: Some(second_path.clone()),
            old_path: Some(second_path),
            ..key.clone()
        };
        let mut state = DiffState {
            viewport: 1,
            snapshot: Some(DiffSnapshot {
                generation: 1,
                fingerprint: "snapshot".into(),
                repo_id: "repo".into(),
                worktree_id: "tree".into(),
                visible_root: PathBuf::from("/repo"),
                repo_root: PathBuf::from("/repo"),
                branch: "main".into(),
                files: vec![
                    DiffFile {
                        key: key.clone(),
                        status: DiffFileStatus::Modified,
                        additions: Some(1),
                        deletions: Some(0),
                        binary: false,
                        unresolved_notes: 0,
                        viewed_fingerprint: None,
                        fingerprint: "one".into(),
                    },
                    DiffFile {
                        key: second_key,
                        status: DiffFileStatus::Modified,
                        additions: Some(1),
                        deletions: Some(0),
                        binary: false,
                        unresolved_notes: 0,
                        viewed_fingerprint: None,
                        fingerprint: "two".into(),
                    },
                ],
                omitted_files: 0,
            }),
            ..DiffState::default()
        };
        state.rebuild_rows();
        state.selected_key = Some(key);
        state.cursor = 1;
        state.scroll = 2;
        state.scroll_detached = true;

        state.rebuild_rows();
        assert_eq!(state.cursor, 1);
        assert_eq!(state.scroll, 2, "manual viewport remains detached");

        state.filter = DiffFilter::HasNotes;
        state.rebuild_rows();
        assert_eq!(state.scroll, 0, "shrinking rows clamps the viewport");
        assert!(!state.scroll_detached, "invalid selection reattaches");
    }

    #[cfg(unix)]
    #[test]
    fn repo_path_preserves_non_utf8_bytes() {
        use std::os::unix::ffi::OsStringExt;
        let path = PathBuf::from(OsString::from_vec(vec![b'a', 0xff, b'b']));
        let encoded = RepoPath::from_path(&path).unwrap();
        assert_eq!(encoded.to_path_buf().unwrap(), path);
    }
}
