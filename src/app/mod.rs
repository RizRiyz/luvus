//! Application state: workspaces → tabs → a BSP tree of panes, plus per-pane
//! agent detection. Panes are stored flat and referenced by id from the tree
//! (docs/04). Prefix-key driven.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{mpsc::Sender, Arc};
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use serde_json::{json, Value};

use crate::detect;
use crate::event::AppEvent;
use crate::event::PtyExitStatus;
use crate::ids::PaneId;
use crate::ipc::api::{self, ApiRequest, EventBus};
use crate::layout::{Axis, Dir, TileLayout};
use crate::module::context::Target;
use crate::persist::{self, SessionSnapshot};
use crate::terminal::pty::Pane;

use crate::ui::theme::{State, Theme};
use program_resume::{CloseAction, ResumeJob, ResumeSave};

mod automation;
mod automation_persistence;
mod backend;
mod board;
#[cfg(test)]
mod commander_tests;
mod config_persistence;
mod cwd;
mod program_resume;
pub use board::{
    agent_choices, automation_agent_choices, automation_agent_choices_for,
    automation_agent_supports, task_agent_choices, TaskRetryResult,
};
pub(crate) mod diff;
mod dispatch;
pub(crate) mod dock_filter;
mod file_jobs;
pub(crate) mod files;
mod git;
mod input;
pub(crate) mod io_jobs;
mod keys;
pub(crate) use keys::is_ctrl_chord;
pub(crate) mod line_edit;
mod mission;
mod modules;
mod persistence;
mod picker;
mod preview;
mod search;
pub(crate) mod session_menu;
mod settings;
pub(crate) use settings::THEME_FOLLOW_ROWS;
mod switcher;

#[cfg(test)]
pub(crate) use search::PaneSearchOwner;
pub use search::{GlobalSearch, SearchFlash};
pub(crate) use search::{PaneSearch, PaneSearchMatch};

#[cfg(test)]
pub(crate) use keys::build_direct_keymap;
pub use keys::{key_reference_rows, presets, Cmd, PrefixSpec};
pub use modules::ModuleMenuAction;
pub use picker::{FolderPicker, PickerHit, Row};
pub use settings::{
    GeneralRow, LayoutRow, ModuleRow, SettingsTab, SettingsUi, KEYS_HEADER_ROWS, KEYS_PREFIX_ROW,
    KEYS_PRESET_ROW,
};

/// How recently a pane must have produced PTY output to read as *raw* Working.
const ACTIVITY_WINDOW: Duration = Duration::from_millis(700);

/// Shared paste-to-Enter settling policy for direct and DIFF agent messages.
const AGENT_MESSAGE_SETTLE: Duration = Duration::from_millis(45);

/// Anti-jitter dwell: how long a pane must stay *quiet* before its published
/// status is allowed to fall back to Idle/Done. Agents stream in bursts — a
/// single turn has natural gaps (thinking, tool calls, API latency) far longer
/// than `ACTIVITY_WINDOW` — so without this the status flaps Working↔Idle↔Done
/// many times per turn. Transitions *into* an active state (Working/Blocked)
/// are not delayed, so the sidebar still reacts instantly; only the fall back to
/// quiet is debounced. See `detect_tick` and docs/07.
const QUIET_DWELL: Duration = Duration::from_millis(2500);

/// After a pane's PTY is resized, its grid is transiently unreliable — it reflows
/// old rows into view and the agent then repaints its whole screen, which can
/// surface a stale spinner/hint line in the detection region for a tick or two.
/// Detection is frozen this long after a resize so switching to a tab (whose panes
/// have a different geometry) can't flip an idle agent to a lingering "working".
/// Kept short so a genuinely working agent still lights up promptly after a resize.
const RESIZE_GRACE: Duration = Duration::from_millis(450);

/// Sidebar width in columns. `sidebar_width` is adjustable at runtime and in the
/// Settings → Layout tab; these bound it. Colors come from the `Theme`, also
/// selectable in Settings → Theme (see docs/15).
pub const SIDEBAR_WIDTH_DEFAULT: u16 = 26;
pub const SIDEBAR_WIDTH_MIN: u16 = 18;
pub const SIDEBAR_WIDTH_MAX: u16 = 44;

/// The most docks a single sidebar may hold (docs/29). A side that is full rejects
/// further placements — the dock stays where it was and the user rearranges in
/// Settings → Layout. Overflow in a loaded config is truncated to "off". (If this
/// changes, the `sidebar_full` toast copy in `i18n` stays number-free on purpose.)
pub const MAX_DOCKS_PER_SIDE: usize = 3;

/// A relocatable sidebar section (docs/29). Built-ins are `Workspaces` and
/// `Agents`; `Module` is reserved for extension-contributed docks (DOCK-4).
/// Deliberately distinct from a *pane* (a terminal tile).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum DockKind {
    Workspaces,
    Agents,
    /// The native file tree of the active node (docs/38).
    Files,
    Module(String),
}

/// A built-in sidebar list that currently owns normal-mode keyboard input.
/// Pane focus stays unchanged so Esc/q can return directly to the terminal.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SidebarListFocus {
    Workspaces,
    Agents,
}

/// One row in the AGENTS dock's keyboard projection, in rendered order.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum AgentDockTarget {
    Live(PaneId),
    Automation(String),
    Session(usize),
    Elsewhere(PaneId),
}

impl DockKind {
    /// Stable id used in `config.json` and the UHP.
    pub fn id(&self) -> &str {
        match self {
            DockKind::Workspaces => "workspaces",
            DockKind::Agents => "agents",
            DockKind::Files => "files",
            DockKind::Module(id) => id,
        }
    }

    /// Parse a config/API id back into a built-in dock. Module ids resolve to
    /// `Module(id)`; the caller validates against installed modules.
    pub fn from_id(id: &str) -> DockKind {
        match id {
            "workspaces" => DockKind::Workspaces,
            "agents" => DockKind::Agents,
            "files" => DockKind::Files,
            other => DockKind::Module(other.to_string()),
        }
    }
}

/// A non-PTY leaf renderer (docs/38 FILE-3). The tile tree holds the leaf id;
/// this holds what to draw there. Deliberately an enum so the diff viewer
/// (docs/30) can add its own variant later without another seam.
pub enum ViewKind {
    File(crate::files::FileView),
    Diff(Box<crate::diff::DiffView>),
    Preview(crate::files::preview::DocumentView),
}

/// Which sidebar a dock lives in (docs/29).
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Left,
    Right,
}

/// One row a module pushes into its dock (docs/29, DOCK-4). `dot` is an optional
/// state name (`working`/`blocked`/`done`/`idle`) rendered as a coloured dot;
/// `action` is a module action id invoked when the row is clicked.
#[derive(Clone)]
pub struct DockRow {
    pub text: String,
    pub dot: Option<String>,
    /// Optional Luvus Bar tone name (`normal`/`muted`/`accent`/`success`/
    /// `warning`/`error`) for the row text. Absent keeps the default row
    /// colour, so every pre-existing module renders exactly as before.
    pub tone: Option<String>,
    /// Optional per-segment text with its own tone. When non-empty it is drawn
    /// instead of `text`, left to right, each span in its tone (or the row's
    /// `tone`, or the default row colour). `text` stays the plain fallback and
    /// what a click hands to the action as `LUVUS_MODULE_ROW_TEXT`.
    pub spans: Vec<DockSpan>,
    /// Action id to invoke when this row is clicked.
    pub action: Option<String>,
    /// Opaque per-row payload handed to that action as `LUVUS_MODULE_ROW_VALUE`
    /// — what turns a list of branches into a list of *buttons* (docs/13 §3.10).
    pub value: Option<String>,
    /// Extra actions offered when this row is **right-clicked** (docs/52).
    ///
    /// Empty — the default, and what every pre-existing module pushes — means the
    /// row has no context menu, exactly as before. luvus cannot infer a menu for
    /// a row it does not understand (unlike a FILES row, which is a path), so the
    /// module declares one per row: a device row can offer "flash this board"
    /// while a command row in the same dock offers nothing.
    pub menu: Vec<DockRowMenuItem>,
}

/// One coloured segment of a dock row's text (see [`DockRow::spans`]).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DockSpan {
    pub text: String,
    pub tone: Option<String>,
}

/// One entry in a dock row's right-click menu (docs/52). `destructive` only
/// tints the label — luvus does not confirm on the module's behalf.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DockRowMenuItem {
    pub title: String,
    /// Action id to invoke. Empty means a non-interactive divider.
    pub action: String,
    /// Payload for *this item*, overriding the row's `value` when present.
    ///
    /// The row's `value` says which thing the row is (a port, a branch); an
    /// item's says which variant of the action to run. Without it every entry
    /// in a menu would need its own action id — the same row-explosion the
    /// row-level `value` exists to prevent, one level down.
    pub value: Option<String>,
    pub destructive: bool,
}

impl DockRowMenuItem {
    pub fn is_divider(&self) -> bool {
        self.action.is_empty()
    }
}

/// A right-click context menu on a module dock row (docs/52).
///
/// Everything needed to run a click is **snapshotted here when the menu opens**,
/// never re-read from `module_docks` afterwards. Module dock rows are the most
/// volatile thing luvus renders — any `ui.dock.push` replaces the whole list, and
/// pollers do that on a timer — so indexing back into the live rows at click time
/// could run a *different* row's action. With `erase flash` on one of them, that
/// is a destructive mistake, not a cosmetic one.
pub struct DockMenu {
    pub dock_id: String,
    pub row_index: usize,
    /// Top-left corner of the popup (the click point, clamped to fit on screen).
    pub anchor: (u16, u16),
    /// The row's menu, snapshotted at open time.
    pub items: Vec<DockRowMenuItem>,
    /// The row's identity at open time, replayed into the action's env.
    pub row_text: String,
    pub row_value: Option<String>,
    /// Module that owns the dock, resolved at open time.
    pub owner: Option<String>,
    /// One clickable rect per item, filled in by the renderer.
    pub rects: Vec<Rect>,
}

/// A module-contributed dock's cached content (title + rows). luvus owns the
/// rendering; the module only pushes data via `ui.dock.push`.
#[derive(Clone)]
pub struct ModuleDock {
    pub title: String,
    pub rows: Vec<DockRow>,
}

/// One volatile AGENTS-row title and its authenticated publishing module.
/// `None` is reserved for direct local control-API calls.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct AgentRowTitle {
    pub(crate) owner: Option<String>,
    pub(crate) text: String,
}

#[derive(Default)]
struct AgentTitleChanges {
    panes: HashSet<PaneId>,
    sessions: HashMap<String, HashSet<String>>,
}

impl AgentTitleChanges {
    fn session(&mut self, agent: &str, session_id: &str) {
        self.sessions
            .entry(agent.to_owned())
            .or_default()
            .insert(session_id.to_owned());
    }
}

pub(crate) const MAX_AGENT_ROW_TITLE_BYTES: usize = 256;
pub(crate) const MAX_AGENT_ROW_TITLES: usize = 256;
pub(crate) const MAX_AGENT_ROW_TITLE_AGENT_BYTES: usize = 64;

/// Whether `key` is an enhanced-host auto-repeat. A same-receiver action
/// (toggle, mutation, external side effect) returns early on a repeat so a held
/// key runs it once. Legacy hosts send auto-repeat as Press, so this is only
/// true when the host reports Kitty event types.
pub(crate) fn is_key_repeat(key: &KeyEvent) -> bool {
    key.kind == KeyEventKind::Repeat
}

pub(crate) fn agent_session_title_count(
    titles: &HashMap<String, HashMap<String, AgentRowTitle>>,
) -> usize {
    titles.values().map(HashMap::len).sum()
}

pub(crate) fn set_owned_agent_row_title(
    titles: &mut HashMap<PaneId, AgentRowTitle>,
    pane: PaneId,
    text: Option<String>,
    owner: Option<&str>,
) -> Result<bool, String> {
    if let Some(existing) = titles.get(&pane) {
        if existing.owner.as_deref() != owner {
            return Err("agent row title belongs to another publisher".into());
        }
    }
    match text {
        Some(text) => {
            let title = AgentRowTitle {
                owner: owner.map(String::from),
                text,
            };
            if titles.get(&pane) == Some(&title) {
                Ok(false)
            } else {
                titles.insert(pane, title);
                Ok(true)
            }
        }
        None => Ok(titles.remove(&pane).is_some()),
    }
}

pub(crate) fn set_owned_agent_session_title(
    titles: &mut HashMap<String, HashMap<String, AgentRowTitle>>,
    agent: String,
    session_id: String,
    text: Option<String>,
    owner: Option<&str>,
) -> Result<bool, String> {
    let existing = titles
        .get(&agent)
        .and_then(|sessions| sessions.get(&session_id));
    if let Some(existing) = existing {
        if existing.owner.as_deref() != owner {
            return Err("agent row title belongs to another publisher".into());
        }
    }
    match text {
        Some(text) => {
            let title = AgentRowTitle {
                owner: owner.map(String::from),
                text,
            };
            if existing == Some(&title) {
                return Ok(false);
            }
            titles.entry(agent).or_default().insert(session_id, title);
            Ok(true)
        }
        None => {
            let Some(sessions) = titles.get_mut(&agent) else {
                return Ok(false);
            };
            let changed = sessions.remove(&session_id).is_some();
            if sessions.is_empty() {
                titles.remove(&agent);
            }
            Ok(changed)
        }
    }
}

/// One sidebar's live state: shown/hidden, width, and its ordered docks.
#[derive(Clone)]
pub struct SideState {
    pub visible: bool,
    pub width: u16,
    pub docks: Vec<DockKind>,
    /// Relative height share per mounted dock, parallel to `docks`. Empty means
    /// an equal split. Topology changes go through [`SideState::push_dock`] /
    /// [`SideState::remove_dock`], which keep this vector aligned by dock
    /// identity — or clear it when it was already unusable — so a stale list
    /// cannot be reassigned positionally. See [`SideState::dock_weights`].
    pub weights: Vec<u16>,
}

impl SideState {
    /// Load a sidebar. Dock ids beyond [`MAX_DOCKS_PER_SIDE`] are dropped.
    /// Weights are kept only when they already match the mounted docks
    /// one-for-one and every share is positive; any other list (wrong length
    /// after the cap truncation, or a zero) is discarded so it cannot be
    /// reassigned to different docks.
    fn from_config(c: &crate::config::SideConfig) -> SideState {
        let mut docks: Vec<DockKind> = c.docks.iter().map(|s| DockKind::from_id(s)).collect();
        // Enforce the per-side cap on load: a hand-edited or pre-cap config with
        // more than `MAX_DOCKS_PER_SIDE` here keeps the first few; the overflow
        // falls to "off" (unmounted, still in the registry to re-place).
        docks.truncate(MAX_DOCKS_PER_SIDE);
        let weights =
            if c.dock_weights.len() == docks.len() && c.dock_weights.iter().all(|w| *w > 0) {
                c.dock_weights.clone()
            } else {
                Vec::new()
            };
        SideState {
            visible: c.visible,
            width: c.width.clamp(SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX),
            docks,
            weights,
        }
    }
    fn to_config(&self) -> crate::config::SideConfig {
        crate::config::SideConfig {
            visible: self.visible,
            width: self.width,
            docks: self.docks.iter().map(|d| d.id().to_string()).collect(),
            dock_weights: self.weights.clone(),
        }
    }
    /// Height shares for the mounted docks, always exactly `docks.len()` long.
    ///
    /// Anything unusable — never set, gone stale because a dock was mounted or
    /// removed since, or containing a zero that would collapse a dock to
    /// nothing — falls back to an equal split rather than to a broken layout.
    pub fn dock_weights(&self) -> Vec<u16> {
        if self.weights.len() == self.docks.len() && self.weights.iter().all(|w| *w > 0) {
            self.weights.clone()
        } else {
            vec![1; self.docks.len()]
        }
    }
    /// True if this sidebar should occupy screen space (shown and non-empty).
    pub fn shown(&self) -> bool {
        self.visible && !self.docks.is_empty()
    }
    /// True if `kind` is mounted in this sidebar.
    pub fn has(&self, kind: &DockKind) -> bool {
        self.docks.contains(kind)
    }

    /// Remove every occurrence of `kind`, dropping the weight at the same
    /// index when the two vectors still line up. A stale or mismatched weight
    /// list is cleared instead of being left for a later positional truncate.
    pub fn remove_dock(&mut self, kind: &DockKind) {
        if self.weights.len() == self.docks.len() {
            let mut i = 0;
            while i < self.docks.len() {
                if self.docks[i] == *kind {
                    self.docks.remove(i);
                    self.weights.remove(i);
                } else {
                    i += 1;
                }
            }
        } else {
            self.docks.retain(|d| d != kind);
            self.weights.clear();
        }
    }

    /// Append `kind`. When the existing weights already describe the mounted
    /// docks, the new dock gets the rounded average of those shares (minimum 1)
    /// so it opens at a fair size instead of a sliver. Empty or unusable
    /// weights stay empty so [`SideState::dock_weights`] falls back to an even
    /// split.
    pub fn push_dock(&mut self, kind: DockKind) {
        let append_weight = !self.weights.is_empty()
            && self.weights.len() == self.docks.len()
            && self.weights.iter().all(|w| *w > 0);
        if append_weight {
            let sum: u32 = self.weights.iter().map(|w| u32::from(*w)).sum();
            let n = self.weights.len() as u32;
            let avg = sum.saturating_add(n / 2).checked_div(n).unwrap_or(1).max(1) as u16;
            self.weights.push(avg);
        } else {
            self.weights.clear();
        }
        self.docks.push(kind);
    }
}

/// The left + right sidebars and their docks (docs/29).
#[derive(Clone)]
pub struct Sidebars {
    pub left: SideState,
    pub right: SideState,
    /// Last explicit FILES placement. Unlike the mounted dock vectors, this
    /// survives turning FILES off so the toggle can restore the user's side.
    pub files_side: Side,
}

impl Sidebars {
    pub fn get(&self, side: Side) -> &SideState {
        match side {
            Side::Left => &self.left,
            Side::Right => &self.right,
        }
    }
    pub fn get_mut(&mut self, side: Side) -> &mut SideState {
        match side {
            Side::Left => &mut self.left,
            Side::Right => &mut self.right,
        }
    }
    pub(crate) fn from_config(cfg: &crate::config::SidebarsConfig) -> Sidebars {
        let left = SideState::from_config(&cfg.left);
        let right = SideState::from_config(&cfg.right);
        let files_side = if left.has(&DockKind::Files) {
            Side::Left
        } else if right.has(&DockKind::Files) {
            Side::Right
        } else {
            cfg.files_side.unwrap_or(Side::Left)
        };
        Sidebars {
            left,
            right,
            files_side,
        }
    }
    pub(crate) fn to_config(&self) -> crate::config::SidebarsConfig {
        crate::config::SidebarsConfig {
            left: self.left.to_config(),
            right: self.right.to_config(),
            files_side: Some(self.files_side),
        }
    }
    /// Whether `side` has a free dock slot (below `MAX_DOCKS_PER_SIDE`, docs/29).
    pub fn has_room(&self, side: Side) -> bool {
        self.get(side).docks.len() < MAX_DOCKS_PER_SIDE
    }
    /// Which side, if any, currently holds `kind`.
    pub fn side_of(&self, kind: &DockKind) -> Option<Side> {
        if self.left.has(kind) {
            Some(Side::Left)
        } else if self.right.has(kind) {
            Some(Side::Right)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Normal,
    Prefix,
    /// Preview directional pane selection until Enter commits or Esc cancels.
    PaneNavigate,
    /// Keyboard pane-resize mode (docs/27, RESIZE-3): arrows/`hjkl` resize the
    /// focused pane; `Esc`/`Enter`/`q` leave. Entered via `Ctrl+Space r`.
    Resize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneNavigationTarget {
    Pane(PaneId),
    Commander,
}

#[derive(Clone, Copy, Debug)]
pub struct PaneNavigation {
    pub workspace: usize,
    pub tab: usize,
    pub origin: PaneId,
    pub origin_commander_focused: bool,
    pub candidate: PaneNavigationTarget,
    pub pane_before_commander: PaneId,
}

pub struct Tab {
    /// Stable public identity. Positions remain the human-facing CLI locator;
    /// API integrations use this value across moves, swaps, and restarts.
    pub id: String,
    pub layout: TileLayout,
    /// When `Some`, this is a **git tab** (docs/17): render the git dashboard
    /// instead of panes. The `layout` holds a placeholder leaf (no real pane is
    /// spawned), so all existing `layout()` code keeps working unchanged.
    pub git: Option<Box<crate::git::GitView>>,
    /// When `true`, this is the **orchestration board** (docs/22, ORCH-7): render
    /// the task/lease dashboard from `App.orch` instead of panes. Same placeholder
    /// -leaf trick as a git tab; mutually exclusive with `git`.
    pub orch: bool,
    /// When `true`, this is the **Mission Control** dashboard (docs/54): the
    /// workspace or all-workspaces agent overview. Same placeholder-leaf trick
    /// as git/orch; mutually exclusive with both.
    pub mission: bool,
    /// User-chosen tab name (docs/28). `None` → the tab bar shows its number.
    /// Git/orch/mission tabs keep their fixed label and are never named.
    pub name: Option<String>,
}

impl Tab {
    /// A normal pane tab.
    fn panes(layout: TileLayout) -> Tab {
        Tab {
            id: crate::ids::public_id("tab"),
            layout,
            git: None,
            orch: false,
            mission: false,
            name: None,
        }
    }

    pub fn is_git(&self) -> bool {
        self.git.is_some()
    }

    pub fn is_orch(&self) -> bool {
        self.orch
    }

    pub fn is_mission(&self) -> bool {
        self.mission
    }

    /// Pane tabs can be renamed; the git/orch/mission dashboards keep their label.
    pub fn is_renameable(&self) -> bool {
        !self.is_git() && !self.is_orch() && !self.is_mission()
    }
}

/// The "what's running here?" overlay for one pane (click its title bar).
///
/// An agent's own UI elides long commands (`Bash(cargo test …)`) and those
/// characters never reach luvus, so the *screen* can't be expanded. The OS still
/// knows the real argv, and luvus owns the pane's child pid — so this reads the
/// process tree instead, and shows the command in full.
pub struct CmdInspect {
    pub pane: PaneId,
    pub cwd: PathBuf,
    /// Snapshot taken when the overlay opened (and on `r`), never per frame.
    pub procs: Vec<crate::platform::ProcInfo>,
    pub scroll: usize,
}

/// The tab-rename modal (docs/28): the tab being renamed + its editable buffer,
/// pre-filled with the current name. Opened from a pane tab's context menu.
pub struct TabRename {
    pub target: TabMenuTarget,
    pub buffer: String,
    /// Caret as a char index into `buffer` (see [`line_edit`]).
    pub cursor: usize,
}

/// One row of the open-worktree modal (docs/18 WT): a checkout of the repo, as
/// reported by `git worktree list` — so every worktree shows, no matter which
/// tool created it or where it lives on disk.
#[derive(Clone, Debug, PartialEq)]
pub struct WorktreeOpenEntry {
    pub path: PathBuf,
    /// `None` for a detached checkout (the short head labels it instead).
    pub branch: Option<String>,
    pub head: String,
    pub is_main: bool,
    /// Already open as a workspace — resolved on the worker against the
    /// workspaces snapshotted when the modal opened, for the row badge. The
    /// confirm re-resolves by path against live workspaces.
    pub open: bool,
}

/// The open-worktree list modal: `Some` ⇒ open. ⏎ opens (or focuses) the
/// highlighted checkout, esc closes.
///
/// It opens `loading` and fills in when [`App::apply_worktree_list`] receives
/// the off-loop scan (the named-session menu's shape): `generation` is the
/// request this modal is waiting on, so a result for an earlier, since-closed
/// or reopened modal is dropped instead of resurrecting it.
pub struct WorktreeOpenList {
    pub generation: u64,
    pub loading: bool,
    /// The git error when the scan failed; shown in place of the rows.
    pub error: Option<String>,
    pub entries: Vec<WorktreeOpenEntry>,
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
    pub items: Vec<(TabMenuItem, Rect)>,
    pub module_actions: Vec<ModuleMenuAction>,
    pub can_rename: bool,
    pub can_move_left: bool,
    pub can_move_right: bool,
    /// Every other tab, snapshotted for the Swap With submenu.
    pub swap_targets: Vec<(TabMenuTarget, String)>,
    pub swap_open: bool,
    pub swap_rects: Vec<(TabMenuTarget, Rect)>,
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

/// A right-click context menu on a WORKSPACES row: rename / worktree / close the
/// node. Opened by right-clicking a workspace in the sidebar.
pub struct WsMenu {
    /// Stable target identity. Workspace indices shift when another workspace
    /// is closed through the API while this menu is open.
    pub workspace_id: String,
    /// Whether the target was a Git repository when the menu opened. Repository
    /// detection launches `git`, so snapshot it once instead of doing process
    /// I/O on every frame while the popup is visible.
    pub is_repo: bool,
    /// Top-left corner of the popup (the click point, clamped to fit on screen).
    pub anchor: (u16, u16),
    /// Each visible item + its clickable rect, filled in by the renderer.
    pub items: Vec<(WsMenuItem, Rect)>,
    /// Keyboard-selected rendered item. Mouse-opened menus start without one.
    pub selected: Option<usize>,
    /// Module actions offered here, snapshotted when the menu opened (docs/13
    /// §3.8) so a registry change mid-menu can't shift what a click runs.
    pub module_actions: Vec<ModuleMenuAction>,
    /// Whether the Quick Actions submenu is open. Hovering its parent row, or
    /// pressing the key that opens it, sets this.
    pub quick_open: bool,
    /// The Quick Actions rows + their clickable rects, filled in by the renderer.
    pub quick_rects: Vec<(WsMenuItem, Rect)>,
    /// Keyboard cursor inside the Quick Actions submenu, while it is open.
    pub quick_selected: Option<usize>,
}

/// An action offered by the workspace context menu. Worktree / git actions only
/// appear for nodes inside a git repo. `Divider` is a non-interactive separator.
/// `Module(i)` is the `i`-th module action declaring `contexts = ["workspace"]`
/// (docs/13 §3.8), resolved against the live registry when clicked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WsMenuItem {
    Pin,
    Unpin,
    /// Toggle the persisted cwd line for every WORKSPACES row.
    TogglePath,
    /// Parent row of the Quick Actions submenu, which holds the copy rows so the
    /// top level stays compact.
    QuickActions,
    /// Copy the right-clicked node's cwd to the client clipboard.
    CopyPath,
    /// Copy the right-clicked node's git branch. Only offered when it has one.
    CopyBranch,
    Close,
    Rename,
    /// Delete a **linked worktree** and its files (git worktree remove + folder).
    /// Only offered for worktree nodes, never a main checkout / plain workspace.
    DeleteWorktree,
    NewWorktree,
    OpenWorktree,
    Divider,
    OpenGit,
    OpenOrch,
    /// Open the Mission Control dashboard for this node (docs/54).
    OpenMission,
    Module(usize),
}

/// At or below this many columns the UI uses the automatic mobile presentation
/// (docs/100). The threshold is inclusive and configurable per installation.
pub const MOBILE_WIDTH: u16 = 64;

/// A destination in the touch **switcher** overlay (docs/18): jump to a pane,
/// switch nodes, or make a new one. Big tap targets for a phone.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SwitcherTarget {
    Pane(PaneId),
    /// A tab, addressed by its workspace + tab index (docs/65 — the window list).
    Tab {
        ws: usize,
        tab: usize,
    },
    Workspace(usize),
    NewWorkspace,
    NewTab,
    Settings,
    MissionControl,
    Version,
    Machines,
    Sessions,
    Exit,
}

/// One rendered row of the switcher — a section header or a tappable item.
pub enum SwitcherRow {
    Header(String),
    Agent {
        target: SwitcherTarget,
        state: State,
        title: String,
        location: String,
    },
    /// A tab row (docs/65): a jump to a specific tab in a workspace.
    Tab {
        target: SwitcherTarget,
        name: String,
        location: String,
        active: bool,
    },
    Node {
        target: SwitcherTarget,
        name: String,
        branch: Option<String>,
        active: bool,
    },
    Action {
        target: SwitcherTarget,
        label: String,
        detail: String,
    },
}

/// Which sections the switcher shows (docs/65). `All` lists everything; the
/// others narrow to one category so `w` (window list) and `s` (session tree) can
/// open the switcher pre-scoped.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SwitcherScope {
    All,
    Agents,
    Tabs,
    Workspaces,
}

impl SwitcherScope {
    /// The chip order (also the `Tab`-to-cycle order).
    pub const ALL: [SwitcherScope; 4] = [
        SwitcherScope::All,
        SwitcherScope::Agents,
        SwitcherScope::Tabs,
        SwitcherScope::Workspaces,
    ];

    /// True if this scope shows `section` (one of Agents/Tabs/Workspaces).
    pub fn shows(self, section: SwitcherScope) -> bool {
        self == SwitcherScope::All || self == section
    }

    /// The next scope in the chip order (wraps), for `Tab`.
    pub fn next(self) -> SwitcherScope {
        let i = Self::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }

    /// Localized chip label.
    pub fn label(self, cat: &crate::i18n::Catalog) -> &'static str {
        match self {
            SwitcherScope::All => cat.switch_scope_all,
            SwitcherScope::Agents => cat.agents,
            SwitcherScope::Tabs => cat.switch_scope_tabs,
            SwitcherScope::Workspaces => cat.workspaces,
        }
    }
}

/// A right-click context menu on a FILES-dock row (docs/38 FILE-6): file/folder
/// CRUD. Snapshots the target path when opened so a tree change mid-menu can't
/// retarget it.
pub struct FileMenu {
    pub path: PathBuf,
    pub is_dir: bool,
    pub anchor: (u16, u16),
    pub items: Vec<(FileMenuItem, Rect)>,
    /// Keyboard-selected item. Mouse-opened menus start with no selection;
    /// Files-tree keyboard actions select the first actionable row.
    pub selected: Option<usize>,
    /// Editors offered for this file (snapshot of `App.editors` when the menu
    /// opened), so `OpenWith(i)` resolves stably even if the cache changes. Empty
    /// for a folder (open actions are file-only).
    pub editors: Vec<(String, String)>,
}

/// A right-click menu for one exact DIFF list entry. The key is snapshotted so
/// an asynchronous status refresh cannot retarget the user's action.
pub struct DiffMenu {
    pub key: crate::diff::DiffKey,
    pub anchor: (u16, u16),
    pub items: Vec<(DiffMenuItem, Rect)>,
    /// Keyboard-selected item. Mouse-opened menus begin without a selection.
    pub selected: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DiffMenuItem {
    OpenPreview,
    OpenPane,
    OpenTab,
    CopyPath,
}

impl DiffMenu {
    pub const ITEMS: [DiffMenuItem; 4] = [
        DiffMenuItem::OpenPreview,
        DiffMenuItem::OpenPane,
        DiffMenuItem::OpenTab,
        DiffMenuItem::CopyPath,
    ];
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FileMenuItem {
    /// Open in the native read-only viewer, in its own tab (files only).
    OpenReadonly,
    /// Open with editor `editors[i]` (files only).
    OpenWith(usize),
    /// Explicit derived previews; normal open behavior remains unchanged.
    OpenMarkdownPreview,
    OpenMermaidPreview,
    NewFile,
    NewFolder,
    Rename,
    CopyPath,
    /// Type the path into the focused pane's prompt, without submitting it
    /// (docs/38 FILE-6). Offered for folders too, exactly like `CopyPath`.
    InsertPath,
    /// Open this folder as a workspace (folders only), or focus it if already open.
    OpenAsNewWorkspace,
    Divider,
    Delete,
}

impl FileMenu {
    /// This menu's rows, in order. A file leads with the open actions (read-only
    /// + one per detected editor) and a divider; a folder skips straight to CRUD.
    pub fn build_items(&self) -> Vec<FileMenuItem> {
        let mut v = Vec::new();
        if !self.is_dir {
            v.push(FileMenuItem::OpenReadonly);
            v.extend((0..self.editors.len()).map(FileMenuItem::OpenWith));
            match crate::files::preview::PreviewKind::for_path(&self.path) {
                Some(crate::files::preview::PreviewKind::Markdown) => {
                    v.push(FileMenuItem::OpenMarkdownPreview)
                }
                Some(crate::files::preview::PreviewKind::Mermaid) => {
                    v.push(FileMenuItem::OpenMermaidPreview)
                }
                None => {}
            }
            v.push(FileMenuItem::Divider);
        }
        v.extend([
            FileMenuItem::NewFile,
            FileMenuItem::NewFolder,
            FileMenuItem::Rename,
            FileMenuItem::CopyPath,
            FileMenuItem::InsertPath,
        ]);
        if self.is_dir {
            v.push(FileMenuItem::OpenAsNewWorkspace);
        }
        v.extend([FileMenuItem::Divider, FileMenuItem::Delete]);
        v
    }
}

/// A text-input modal for creating/renaming a file-tree entry (docs/38 FILE-6).
pub struct FilePrompt {
    pub kind: FilePromptKind,
    /// The directory the new entry lands in (New*) or the rename's parent.
    pub dir: PathBuf,
    /// The path being renamed (Rename only).
    pub target: Option<PathBuf>,
    pub buffer: String,
    /// A failed create/rename shows its reason here and keeps the prompt open.
    pub error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FilePromptKind {
    NewFile,
    NewFolder,
    Rename,
}

/// What a terminal-editor pane is editing (docs/38): the file, and the editor
/// run-command it was launched with. The command is part of the record because
/// `Open With` can aim a *second*, different editor at a file that is already
/// open in one — re-opening the same editor focuses the running tab, a
/// different one is an explicit override and still launches.
pub struct EditorFile {
    pub path: PathBuf,
    /// A run-command such as `"vim"` or `"emacs -nw"`, exactly as it appears in
    /// `App::editors`.
    pub command: String,
}

/// Cap a file-tree name entry (same spirit as [`TAB_NAME_MAX`]).
pub(crate) const FILE_NAME_MAX: usize = 120;

/// A right-click context menu **inside a pane**: split or close it. Opened by
/// right-clicking anywhere in a pane's area.
pub struct PaneMenu {
    /// The right-clicked pane the actions target.
    pub pane: PaneId,
    /// Click point, or the pane center when `center_on_anchor` is set.
    pub anchor: (u16, u16),
    /// Keyboard opens center the popup on `anchor`. A pointer menu uses it as
    /// the top-left, clamped with the rest of the popup.
    pub center_on_anchor: bool,
    /// Each visible item + its clickable rect, filled in by the renderer.
    pub items: Vec<(PaneMenuItem, Rect)>,
    /// Keyboard-selected rendered item. Mouse-opened menus start without one.
    pub selected: Option<usize>,
    /// Keyboard-selected row in the move-to-tab submenu.
    pub move_selected: Option<usize>,
    /// Module actions offered here, snapshotted when the menu opened (docs/13 §3.8).
    pub module_actions: Vec<ModuleMenuAction>,
    /// "Move to tab" destinations (target + label), snapshotted at open. The
    /// submenu lists these when the "Move to tab" row is hovered.
    pub move_targets: Vec<(MoveTarget, String)>,
    /// Whether the move-to-tab submenu is showing (sticky: set while hovering the
    /// "Move to tab" row or the submenu itself, so the border gap doesn't flicker
    /// it off). Driven by the renderer from `App.hover`.
    pub move_open: bool,
    /// Submenu row rects (target + rect), filled by the renderer for hit-testing.
    pub tab_rects: Vec<(MoveTarget, Rect)>,
    /// What was under the right-click, if anything (docs/58). Snapshotted with the
    /// rest of the menu because the pane keeps printing while it is open, so
    /// re-reading the grid on click could open a different target than the one the
    /// row was drawn for.
    pub link: Option<LinkTarget>,
    /// Whether this pane runs a fork-capable agent, snapshotted at open. Gates
    /// whether the "Fork to new pane" row is shown (docs/23).
    pub can_fork: bool,
    /// Whether the pane has a sibling split that can be transposed.
    pub can_transpose: bool,
    /// Exact tracked file + derived-preview kind snapshotted at menu open.
    /// Already-rendered previews and untracked shell/editor panes leave this empty.
    pub document_preview: Option<(PathBuf, crate::files::preview::PreviewKind)>,
}

/// Where "Move Pane" sends the pane: an existing tab of its workspace (by index),
/// a fresh one there, beside (`Axis::Col`) or below (`Axis::Row`) another pane in
/// any workspace, or a tab of the workspace with this stable ID (`None` = a fresh
/// tab). The ID keeps an open menu correct while workspaces are reordered.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum MoveTarget {
    Tab(usize),
    NewTab,
    NextTo { pane: PaneId, axis: Axis },
    Workspace { id: String, tab: Option<usize> },
}

/// Why an existing pane could not be re-parented to another tab. Indices in
/// [`MoveTarget`] are internal (zero-based); the CLI/API translates its public
/// one-based tab numbers before calling the mutation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PaneMoveError {
    PaneNotFound,
    SourceNotPaneTab,
    TargetOutOfRange,
    SameTab,
    TargetNotPaneTab,
    NoChange,
    /// The anchor pane is missing or not in a pane tab.
    TargetPaneNotFound,
    /// A pane cannot be placed next to itself.
    SamePane,
    WorkspaceNotFound,
    /// The destination's worktree is being deleted.
    WorkspaceDeleting,
}

/// The pane's new location after a successful move (internal zero-based indices).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PaneMoveResult {
    pub workspace: usize,
    pub tab: usize,
}

/// Why a tab could not be moved to a new position.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TabMoveError {
    PositionOutOfRange,
    SamePosition,
    AlreadyFirst,
    AlreadyLast,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TabMoveDirection {
    Left,
    Right,
}

/// Why an explicit tab focus request could not be applied.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TabFocusError {
    PositionOutOfRange,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TabRenameError {
    PositionOutOfRange,
    Dashboard,
    NameTooLong,
}

/// Why an active agent session could not be forked into a sibling pane.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AgentForkError {
    PaneNotFound,
    SourceNotPaneTab,
    UnsupportedAgent,
    SessionUnknown,
    SpawnFailed,
}

/// The live pane and location created by an agent-session fork.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AgentForkResult {
    pub from: PaneId,
    pub pane: PaneId,
    pub agent: String,
    pub workspace: usize,
    pub tab: usize,
}

/// An action offered by the pane context menu. `SplitVertical` puts the new pane
/// side by side (a vertical divider, like `v`); `SplitHorizontal` stacks it (a
/// horizontal divider, like `s`). `Divider` is a non-interactive separator.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PaneMenuItem {
    SplitVertical,
    SplitHorizontal,
    Transpose,
    /// "Open Link" — open the URL that was under the right-click (docs/58). Only
    /// offered when there actually was one, so the row is never a dead end.
    OpenLink,
    /// "Open File" — open the file path that was under the right-click, in luvus
    /// rather than the OS (docs/58). Offered only for a path that exists.
    OpenFile,
    /// "Fork Right" / "Fork Down": branch this pane's agent session into a new
    /// pane to the right or below, preserving the original's context (docs/23).
    /// Shown only for fork-capable agents.
    ForkPane,
    ForkPaneDown,
    /// "What's running here?" — the OS process tree for this pane (docs/07).
    RunningCmd,
    /// Parent row ("Move Pane"): opens a submenu of tabs to move this pane into
    /// and other panes to place it beside or below.
    MoveToTab,
    /// "Rename" this pane (sets its live name, shown on the title strip).
    RenamePane,
    OpenMarkdownPreview,
    OpenMermaidPreview,
    Divider,
    Close,
    /// The `i`-th module action declaring `contexts = ["pane"]` (docs/13 §3.8).
    Module(usize),
}

impl PaneMenuItem {
    /// The built-in rows, in render order. Module actions are appended after a
    /// divider by [`App::pane_menu_items`].
    pub const ALL: &'static [PaneMenuItem] = &[
        PaneMenuItem::SplitVertical,
        PaneMenuItem::SplitHorizontal,
        PaneMenuItem::Transpose,
        PaneMenuItem::ForkPane,
        PaneMenuItem::ForkPaneDown,
        PaneMenuItem::OpenLink,
        PaneMenuItem::OpenFile,
        PaneMenuItem::RunningCmd,
        PaneMenuItem::RenamePane,
        PaneMenuItem::OpenMarkdownPreview,
        PaneMenuItem::OpenMermaidPreview,
        PaneMenuItem::MoveToTab,
        PaneMenuItem::Divider,
        PaneMenuItem::Close,
    ];
}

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
    pub items: Vec<(AgentMenuItem, Rect)>,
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

/// Right-click context menu on a named-session row (sessions switcher).
pub struct SessionMenu {
    pub name: String,
    pub anchor: (u16, u16),
    pub actions: Vec<SessionMenuItem>,
    pub items: Vec<(SessionMenuItem, Rect)>,
    /// Keyboard-selected rendered item. Mouse-opened menus start without one.
    pub selected: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SessionMenuItem {
    Start,
    Stop,
    Delete,
}

/// The workspace-rename modal: like [`TabRename`] but for a node's **label** (the
/// folder on disk is never touched). Pre-filled with the current name.
pub struct WsRename {
    /// Stable target identity. Workspace indices can shift while the modal is
    /// open if another workspace closes through the API.
    pub workspace_id: String,
    pub buffer: String,
    /// Caret as a char index into `buffer` (see [`line_edit`]).
    pub cursor: usize,
}

/// Cap a custom workspace name (same reasoning as [`TAB_NAME_MAX`]). Shared
/// with the CLI so local validation and the socket mutation agree.
pub(crate) const WS_NAME_MAX: usize = 40;
const MAX_CLOSED_WORKSPACE_PATHS: usize = 128;

pub(crate) fn remember_closed_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    paths.retain(|closed| !crate::platform::same_path(closed, &path));
    if paths.len() >= MAX_CLOSED_WORKSPACE_PATHS {
        paths.remove(0);
    }
    paths.push(path);
}
const FOCUS_HISTORY_LIMIT: usize = 64;

/// Why workspace metadata could not be changed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WorkspaceUpdateError {
    NotFound,
    EmptyName,
    NameTooLong,
}

/// The pane-rename modal: sets a pane's live name (the same alias `pane name` /
/// `agent name` set), which addresses the agent and shows on the pane's title.
/// Pre-filled with the current name. The grammar is enforced as you type.
pub struct PaneRename {
    pub pane: PaneId,
    pub buffer: String,
    /// Caret as a char index into `buffer` (see [`line_edit`]).
    pub cursor: usize,
}

/// Cap a live pane name at the addressable-name length (`[a-z][a-z0-9_-]{0,31}`).
const PANE_NAME_MAX: usize = 32;

/// The in-TUI **new-task form** (ORCH-7): create an orchestration task without the
/// CLI. Fields are plain text; `paths`/`deps` are whitespace-split on submit.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum OrchFormStart {
    #[default]
    Manual,
    Now,
    Once,
    Hourly,
    Daily,
    Weekly,
}

impl OrchFormStart {
    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "Manual",
            Self::Now => "Now",
            Self::Once => "Once later",
            Self::Hourly => "Hourly",
            Self::Daily => "Daily",
            Self::Weekly => "Weekly",
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum OrchFormKind {
    #[default]
    Task,
    Automation,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum OrchAutomationTarget {
    #[default]
    NewWorker,
    ActiveAgent,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct OrchActiveAgent {
    pub pane: PaneId,
    pub terminal_id: String,
    pub agent: String,
    pub workspace_id: String,
    pub label: String,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum OrchFormField {
    #[default]
    Title,
    Paths,
    Deps,
    Gate,
    Prompt,
    Target,
    ActiveAgent,
    Agent,
    RunIn,
    Access,
    Start,
    Schedule,
}

const TASK_MANUAL_FIELDS: &[OrchFormField] = &[
    OrchFormField::Title,
    OrchFormField::Paths,
    OrchFormField::Deps,
    OrchFormField::Gate,
    OrchFormField::Start,
    OrchFormField::Prompt,
];
const TASK_NOW_FIELDS: &[OrchFormField] = &[
    OrchFormField::Title,
    OrchFormField::Paths,
    OrchFormField::Deps,
    OrchFormField::Gate,
    OrchFormField::Start,
    OrchFormField::Agent,
    OrchFormField::Prompt,
];
const AUTOMATION_FIELDS: &[OrchFormField] = &[
    OrchFormField::Title,
    OrchFormField::Target,
    OrchFormField::Paths,
    OrchFormField::Gate,
    OrchFormField::Agent,
    OrchFormField::RunIn,
    OrchFormField::Access,
    OrchFormField::Start,
    OrchFormField::Schedule,
    OrchFormField::Prompt,
];
const ACTIVE_AGENT_AUTOMATION_FIELDS: &[OrchFormField] = &[
    OrchFormField::Title,
    OrchFormField::Target,
    OrchFormField::ActiveAgent,
    OrchFormField::Start,
    OrchFormField::Schedule,
    OrchFormField::Prompt,
];

struct OrchFormDraft {
    title: String,
    prompt: String,
    agent: String,
    automation_target: OrchAutomationTarget,
    active_agent: usize,
    mode: crate::orch::TaskWorkerMode,
    access: crate::automation::AutomationAccess,
    start: OrchFormStart,
    schedule: String,
    schedule_prefilled: bool,
    timezone: String,
    paths: String,
    deps: String,
    gate: String,
    field: OrchFormField,
}

impl OrchFormDraft {
    fn for_kind(kind: OrchFormKind, mode: crate::orch::TaskWorkerMode) -> Self {
        let start = match kind {
            OrchFormKind::Task => OrchFormStart::Manual,
            OrchFormKind::Automation => OrchFormStart::Once,
        };
        let timezone = match kind {
            OrchFormKind::Task => String::new(),
            OrchFormKind::Automation => crate::automation::system_timezone_name(),
        };
        Self {
            title: String::new(),
            prompt: String::new(),
            agent: if kind == OrchFormKind::Automation {
                default_automation_agent()
            } else {
                String::new()
            },
            automation_target: OrchAutomationTarget::NewWorker,
            active_agent: 0,
            mode,
            access: crate::automation::AutomationAccess::default(),
            start,
            schedule: if kind == OrchFormKind::Automation {
                default_schedule(start, &timezone)
            } else {
                String::new()
            },
            schedule_prefilled: kind == OrchFormKind::Automation,
            timezone,
            paths: String::new(),
            deps: String::new(),
            gate: String::new(),
            field: OrchFormField::Title,
        }
    }
}

#[derive(Default)]
pub struct OrchForm {
    pub kind: OrchFormKind,
    /// A Commander form is bound to this stable workspace, even if the active
    /// workspace changes before submission. Board forms use the active one.
    pub(crate) workspace_id: Option<String>,
    pub(crate) commander_origin: bool,
    pub(crate) commander_target_label: Option<String>,
    pub title: String,
    pub prompt: String,
    pub agent: String,
    pub automation_target: OrchAutomationTarget,
    pub active_agent: usize,
    pub active_agents: Vec<OrchActiveAgent>,
    pub mode: crate::orch::TaskWorkerMode,
    pub access: crate::automation::AutomationAccess,
    pub start: OrchFormStart,
    pub schedule: String,
    /// A generated schedule remains visible but is replaced by the user's
    /// first edit instead of forcing them to erase it character by character.
    pub schedule_prefilled: bool,
    pub timezone: String,
    pub paths: String,
    pub deps: String,
    pub gate: String,
    pub field: OrchFormField,
    pub error: Option<String>,
    task_draft: Option<OrchFormDraft>,
    automation_draft: Option<OrchFormDraft>,
}

impl OrchForm {
    pub fn for_kind(kind: OrchFormKind) -> Self {
        let mut form = Self {
            kind,
            ..Self::default()
        };
        form.restore_draft(OrchFormDraft::for_kind(kind, form.mode));
        form
    }

    fn take_draft(&mut self) -> OrchFormDraft {
        OrchFormDraft {
            title: std::mem::take(&mut self.title),
            prompt: std::mem::take(&mut self.prompt),
            agent: std::mem::take(&mut self.agent),
            automation_target: self.automation_target,
            active_agent: self.active_agent,
            mode: self.mode,
            access: self.access,
            start: self.start,
            schedule: std::mem::take(&mut self.schedule),
            schedule_prefilled: self.schedule_prefilled,
            timezone: std::mem::take(&mut self.timezone),
            paths: std::mem::take(&mut self.paths),
            deps: std::mem::take(&mut self.deps),
            gate: std::mem::take(&mut self.gate),
            field: self.field,
        }
    }

    fn restore_draft(&mut self, draft: OrchFormDraft) {
        self.title = draft.title;
        self.prompt = draft.prompt;
        self.agent = draft.agent;
        self.automation_target = draft.automation_target;
        self.active_agent = draft.active_agent;
        self.mode = draft.mode;
        self.access = draft.access;
        self.start = draft.start;
        self.schedule = draft.schedule;
        self.schedule_prefilled = draft.schedule_prefilled;
        self.timezone = draft.timezone;
        self.paths = draft.paths;
        self.deps = draft.deps;
        self.gate = draft.gate;
        self.field = draft.field;
    }

    pub fn fields(&self) -> &'static [OrchFormField] {
        match (self.kind, self.start) {
            (OrchFormKind::Task, OrchFormStart::Now) => TASK_NOW_FIELDS,
            (OrchFormKind::Task, _) => TASK_MANUAL_FIELDS,
            (OrchFormKind::Automation, _)
                if self.automation_target == OrchAutomationTarget::ActiveAgent =>
            {
                ACTIVE_AGENT_AUTOMATION_FIELDS
            }
            (OrchFormKind::Automation, _) => AUTOMATION_FIELDS,
        }
    }

    pub fn set_kind(&mut self, kind: OrchFormKind) {
        if self.kind == kind {
            return;
        }
        let outgoing = self.take_draft();
        match self.kind {
            OrchFormKind::Task => self.task_draft = Some(outgoing),
            OrchFormKind::Automation => self.automation_draft = Some(outgoing),
        }
        let incoming = match kind {
            OrchFormKind::Task => self.task_draft.take(),
            OrchFormKind::Automation => self.automation_draft.take(),
        }
        .unwrap_or_else(|| OrchFormDraft::for_kind(kind, self.mode));
        self.kind = kind;
        self.restore_draft(incoming);
        self.error = None;
    }

    pub fn toggle_kind(&mut self) {
        let kind = match self.kind {
            OrchFormKind::Task => OrchFormKind::Automation,
            OrchFormKind::Automation => OrchFormKind::Task,
        };
        self.set_kind(kind);
    }

    pub fn cycle_field(&mut self, backwards: bool) {
        let fields = self.fields();
        let index = fields
            .iter()
            .position(|field| *field == self.field)
            .unwrap_or(0);
        self.field = fields[(index + if backwards { fields.len() - 1 } else { 1 }) % fields.len()];
    }

    pub fn cycle_choice(&mut self, backwards: bool) {
        match self.field {
            OrchFormField::Target => {
                self.automation_target = match self.automation_target {
                    OrchAutomationTarget::NewWorker => OrchAutomationTarget::ActiveAgent,
                    OrchAutomationTarget::ActiveAgent => OrchAutomationTarget::NewWorker,
                };
                if !self.fields().contains(&self.field) {
                    self.field = OrchFormField::Target;
                }
            }
            OrchFormField::ActiveAgent => {
                if !self.active_agents.is_empty() {
                    self.active_agent = (self.active_agent
                        + if backwards {
                            self.active_agents.len() - 1
                        } else {
                            1
                        })
                        % self.active_agents.len();
                }
            }
            OrchFormField::Start => {
                let choices: &[OrchFormStart] = match self.kind {
                    OrchFormKind::Task => &[OrchFormStart::Manual, OrchFormStart::Now],
                    OrchFormKind::Automation => &[
                        OrchFormStart::Once,
                        OrchFormStart::Hourly,
                        OrchFormStart::Daily,
                        OrchFormStart::Weekly,
                    ],
                };
                let index = choices
                    .iter()
                    .position(|choice| *choice == self.start)
                    .unwrap_or(0);
                self.start = choices
                    [(index + if backwards { choices.len() - 1 } else { 1 }) % choices.len()];
                if self.start == OrchFormStart::Now && self.agent.is_empty() {
                    self.agent = default_task_agent();
                }
                if self.kind == OrchFormKind::Automation {
                    self.schedule = default_schedule(self.start, &self.timezone);
                    self.schedule_prefilled = true;
                }
            }
            OrchFormField::Agent => {
                let choices = if self.kind == OrchFormKind::Automation {
                    crate::app::automation_agent_choices()
                } else {
                    crate::app::task_agent_choices()
                };
                if choices.is_empty() {
                    return;
                }
                let index = choices
                    .iter()
                    .position(|choice| choice.eq_ignore_ascii_case(&self.agent))
                    .unwrap_or(0);
                self.agent = choices
                    [(index + if backwards { choices.len() - 1 } else { 1 }) % choices.len()]
                .to_string();
            }
            OrchFormField::RunIn => {
                self.mode = match self.mode {
                    crate::orch::TaskWorkerMode::Worktree => crate::orch::TaskWorkerMode::Workspace,
                    crate::orch::TaskWorkerMode::Workspace => crate::orch::TaskWorkerMode::Worktree,
                };
            }
            OrchFormField::Access => {
                let choices = [
                    crate::automation::AutomationAccess::ReadOnly,
                    crate::automation::AutomationAccess::Workspace,
                    crate::automation::AutomationAccess::FullAccess,
                ];
                let index = choices
                    .iter()
                    .position(|choice| *choice == self.access)
                    .unwrap_or(0);
                self.access = choices
                    [(index + if backwards { choices.len() - 1 } else { 1 }) % choices.len()];
            }
            _ => {}
        }
    }

    /// The currently-edited field's text.
    pub fn active_mut(&mut self) -> Option<&mut String> {
        match self.field {
            OrchFormField::Title => Some(&mut self.title),
            OrchFormField::Paths => Some(&mut self.paths),
            OrchFormField::Deps => Some(&mut self.deps),
            OrchFormField::Gate => Some(&mut self.gate),
            OrchFormField::Prompt => Some(&mut self.prompt),
            OrchFormField::Target
            | OrchFormField::ActiveAgent
            | OrchFormField::Agent
            | OrchFormField::RunIn
            | OrchFormField::Access => None,
            OrchFormField::Schedule => Some(&mut self.schedule),
            OrchFormField::Start => None,
        }
    }

    pub fn push_char(&mut self, value: char) {
        if self.field == OrchFormField::Schedule && self.schedule_prefilled {
            self.schedule.clear();
            self.schedule_prefilled = false;
        }
        let limit = match self.field {
            OrchFormField::Title => Some(crate::orch::MAX_TASK_TITLE_BYTES),
            OrchFormField::Prompt => Some(crate::orch::MAX_TASK_PROMPT_BYTES),
            _ => None,
        };
        if let Some(field) = self.active_mut() {
            if limit.is_none_or(|limit| field.len() + value.len_utf8() <= limit) {
                field.push(value);
            }
        }
    }

    pub fn backspace(&mut self) {
        if self.field == OrchFormField::Schedule && self.schedule_prefilled {
            self.schedule.clear();
            self.schedule_prefilled = false;
            return;
        }
        if let Some(field) = self.active_mut() {
            field.pop();
        }
    }

    pub fn value(&self, field: OrchFormField) -> &str {
        match field {
            OrchFormField::Title => &self.title,
            OrchFormField::Paths => &self.paths,
            OrchFormField::Deps => &self.deps,
            OrchFormField::Gate => &self.gate,
            OrchFormField::Prompt => &self.prompt,
            OrchFormField::Target => match self.automation_target {
                OrchAutomationTarget::NewWorker => "new_worker",
                OrchAutomationTarget::ActiveAgent => "active_agent",
            },
            OrchFormField::ActiveAgent => self
                .active_agents
                .get(self.active_agent)
                .map(|agent| agent.label.as_str())
                .unwrap_or("no active agents"),
            OrchFormField::Agent => &self.agent,
            OrchFormField::RunIn => self.mode.as_str(),
            OrchFormField::Access => self.access.as_str(),
            OrchFormField::Start => self.start.label(),
            OrchFormField::Schedule => &self.schedule,
        }
    }
}

fn default_task_agent() -> String {
    crate::app::task_agent_choices()
        .first()
        .copied()
        .unwrap_or_default()
        .to_string()
}

fn default_automation_agent() -> String {
    crate::app::automation_agent_choices_for(crate::automation::AutomationAccess::Workspace)
        .first()
        .copied()
        .or_else(|| crate::app::automation_agent_choices().first().copied())
        .unwrap_or_default()
        .to_string()
}

fn default_schedule(start: OrchFormStart, timezone: &str) -> String {
    match start {
        OrchFormStart::Once => crate::automation::format_local_instant(
            crate::automation::unix_now().saturating_add(3_600),
            timezone,
        )
        .unwrap_or_default(),
        OrchFormStart::Hourly => "00".to_string(),
        OrchFormStart::Daily => "09:00".to_string(),
        OrchFormStart::Weekly => "mon 09:00".to_string(),
        OrchFormStart::Manual | OrchFormStart::Now => String::new(),
    }
}

/// A forwarded mouse press held by a mouse-tracking pane app (see
/// `App.mouse_grab`): the pressed button (with modifier bits already encoded)
/// plus the app's drag/SGR flags captured at press time.
#[derive(Clone, Copy)]
pub struct MouseGrab {
    pub pane: PaneId,
    /// Physical button that opened this gesture. A second button must not move
    /// or release it, or the child can be left with a permanently held button.
    pub button: ratatui::crossterm::event::MouseButton,
    pub btn: u16,
    pub drag: bool,
    pub sgr: bool,
    /// Pane-local cell of the last event forwarded for this gesture. The
    /// release is sent here if the pane is no longer on screen, so the child
    /// still learns that the button came up.
    pub last: (u16, u16),
}

/// The board's **start-worker picker**: choose which agent to launch in the
/// selected execution mode (or a plain shell). Opened by `s` on the board.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OrchStartStep {
    Mode,
    Agent,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum OrchView {
    #[default]
    Tasks,
    Automations,
}

pub struct OrchStart {
    /// The task a worker is being started for.
    pub task: String,
    /// Selected row in [`crate::app::board::agent_choices`].
    pub cursor: usize,
    pub step: OrchStartStep,
    pub mode: crate::orch::TaskWorkerMode,
    pub shared_workers: usize,
}

/// A clickable control rendered by the orchestration board or one of its
/// overlays. Geometry is attachment-local and rebuilt from visible rows each
/// frame, so hit testing never derives a task index from stale screen math.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum OrchHit {
    View(OrchView),
    Task(String),
    Automation(String),
    Worker(String),
    NewTask,
    FormKind(OrchFormKind),
    FormField(OrchFormField),
    FormCreate,
    FormCancel,
    /// The new-task form surface. Kept behind the form's actionable hit
    /// targets so clicks inside the modal are consumed without dismissing it.
    FormModal,
    StartChoice(usize),
    StartMode(crate::orch::TaskWorkerMode),
    FlowMode(crate::orch::TaskWorkerMode),
    StartCommit,
    StartCancel,
    DetailClose,
    /// The inert task/automation detail surface. Its backdrop closes the
    /// overlay without allowing the click to reach the board behind it.
    DetailModal,
    DetailOpenTarget,
}

/// ORCH shows the selected task beside the fleet at this viewport size.
pub(crate) const ORCH_INLINE_DETAIL_MIN_WIDTH: u16 = 104;
pub(crate) const ORCH_INLINE_DETAIL_MIN_HEIGHT: u16 = 12;

/// A right-click menu for one exact orchestration task. The stable task id is
/// snapshotted when the menu opens, so list or cursor changes cannot retarget an
/// action before the user clicks it.
pub struct OrchMenu {
    pub task: String,
    pub anchor: (u16, u16),
    pub items: Vec<(OrchMenuItem, Rect)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OrchMenuItem {
    Start,
    Jump,
    Details,
    Done,
    Retry,
    Merge,
    Release,
    CopyId,
    CopyWorktree,
    Divider,
    Delete,
}

pub struct Workspace {
    /// Stable public identity across display reordering and restarts.
    pub id: String,
    pub name: String,
    pub cwd: PathBuf,
    /// Current git branch of `cwd`, if it's inside a repo (for the WORKSPACES list).
    pub branch: Option<String>,
    /// Ahead/behind upstream, set when this workspace's git tab fetches status (docs/17).
    pub git_ahead_behind: Option<(u32, u32)>,
    /// Worktree grouping (docs/18 WT): present for any workspace inside a git repo;
    /// workspaces sharing a `common_dir` are checkouts of one repo and group together.
    pub worktree: Option<crate::git::WorktreeMembership>,
    pub tabs: Vec<Tab>,
    pub active_tab: usize,
    /// Pinned to the top of the WORKSPACES list (right-click → Pin). Persisted.
    pub pinned: bool,
}

/// A native agent session reported by an integration hook (M6), used to resume
/// the agent after a restart (e.g. `claude --resume <id>`).
#[derive(Clone, PartialEq, Eq)]
pub struct AgentSession {
    pub agent: String,
    pub session_id: String,
}

/// Explicit agent lifecycle authority supplied by an integration. It is
/// intentionally ephemeral and bounded by a lease: a crashed adapter cannot
/// leave a pane permanently stuck in a fabricated state.
#[derive(Clone)]
pub struct AgentReport {
    pub source: String,
    pub agent: String,
    pub state: State,
    pub message: Option<String>,
    pub sequence: u64,
    pub expires_at: Instant,
}

/// Per-pane detection state (the runtime side of agent awareness).
pub struct PaneStatus {
    pub state: State,
    pub agent: String,
    pub last_activity: Instant,
    /// When the user last sent input (keystrokes/paste) to this pane. Lets
    /// detection tell a user typing (whose echo is also output) apart from the
    /// agent generating (docs/07). Defaults old so unfocused/new panes aren't
    /// gated.
    pub last_input: Instant,
    pub seen: bool,
    pub agent_session: Option<AgentSession>,
    /// Consecutive successful process scans that saw this pane's shell/process
    /// tree but not the agent bound in `agent_session`. Two confirmations mean
    /// the agent really returned to the shell, rather than briefly disappearing
    /// during startup/re-exec; see `apply_proc_scan`.
    agent_absent_scans: u8,
    prev_working: bool,
    done: bool,
    /// Whether a blocked/done bell may fire. Set false after one fires; re-armed
    /// only when the pane is focused (seen). Stops a bursty/streaming agent —
    /// which flaps Working↔Idle↔Done — from ringing the bell on every pause.
    notify_armed: bool,
    /// The state the raw classifier currently *wants*, awaiting the debounce
    /// dwell before it becomes the published `state`. Together with
    /// `candidate_since` this is the hysteresis gate (see `QUIET_DWELL`).
    candidate: State,
    candidate_since: Instant,
    /// When this pane's PTY was last resized. A resize (e.g. switching to a tab
    /// whose panes have a different geometry) makes the agent repaint its whole
    /// screen; during that reflow-then-repaint the grid is transiently unreliable,
    /// so detection is frozen for `RESIZE_GRACE` afterward — otherwise a reflowed
    /// old spinner line flips an idle agent to "working" for the ~2.5s the Idle
    /// dwell then takes to clear. `None` until the pane is first resized (docs/07).
    pub last_resize: Option<Instant>,
    /// Last terminal-output generation whose title and bottom rows were read.
    last_detect_generation: Option<u64>,
    /// Cached terminal inputs for classification. Unchanged panes reuse these
    /// while still evaluating activity and quiet-dwell deadlines.
    detected_title: Option<Arc<str>>,
    detected_bottom: Arc<str>,
    /// The live input-box probe taken with `detected_bottom`, for agents that
    /// have one. Reused with it so an unchanged frame classifies the same way.
    detected_composer_ready: Option<bool>,
    /// Process identity, resize, manifest, and session changes force one fresh
    /// terminal inspection even when no new PTY bytes arrived.
    pub(crate) force_detect: bool,
    /// For a Blocked agent, the on-screen line it is waiting on (its bottom-text
    /// snippet), so Mission Control can show *why* it's blocked and offer a
    /// one-key answer. Captured **once** when the pane enters Blocked (not every
    /// tick), cleared when it leaves; `None` when the pane isn't blocked.
    pub blocked_hint: Option<String>,
    /// Raw, non-debounced prompt-surface evidence. Prompt APIs consult this
    /// separately from the presentation state's quiet-dwell hysteresis.
    prompt_evidence: detect::PromptEvidence,
    /// Claude's Stop hook confirms that an otherwise ambiguous rail layout is
    /// the current input composer. Prompt submission and notifications clear it.
    claude_prompt_semantic_ready: bool,
    /// A server-owned launch whose CLI needs a proven composer before prompt
    /// input. Existing panes retain the legacy permissive fallback when the
    /// detector has neither ready nor blocked evidence.
    prompt_evidence_required: bool,
    /// Explainable evidence from the last heuristic classification.
    pub identity_source: &'static str,
    pub state_source: &'static str,
    pub rule_priority: Option<i32>,
    pub rule_region: Option<&'static str>,
    /// Optional authoritative state lease from an agent integration.
    pub agent_report: Option<AgentReport>,
    /// Terminal-native OSC 7501 records reported by the foreground program.
    pub program_status: Option<crate::terminal::program_status::ProgramStatusStore>,
    /// Process-proven producer identity for existing lifecycle scans. Separate
    /// from the current display identity so the first absent scan cannot erase
    /// the evidence needed by the second confirmation.
    program_status_agent: Option<String>,
    program_status_exit_boundary: Option<u64>,
    program_status_completed_through: u64,
    program_status_presentation_changed: bool,
    program_status_authority: bool,
}

impl PaneStatus {
    /// Returns whether the summarized presentation changed.
    fn sync_program_status(
        &mut self,
        mut store: crate::terminal::program_status::ProgramStatusStore,
        manifests: &crate::detect::Manifests,
    ) -> bool {
        if let Some(previous) = self.program_status.as_ref() {
            store.preserve_done_reads(previous);
        }
        let presentation_changed =
            self.program_status
                .as_ref()
                .map_or(!store.is_empty(), |previous| {
                    !store.same_presentation(previous)
                        || store.has_current_reports() != previous.has_current_reports()
                });
        self.program_status_presentation_changed |= presentation_changed;
        self.program_status = (!store.is_empty()).then_some(store);
        if self.program_status.is_none() {
            self.program_status_agent = None;
            self.program_status_exit_boundary = None;
        } else if self.program_status_agent.is_none()
            && self.identity_source == "process_tree"
            && manifests.is_agent(&self.agent)
        {
            self.program_status_agent = Some(self.agent.clone());
        }
        // Detection owns published identity/state and transition side effects.
        self.force_detect = true;
        presentation_changed
    }

    fn new(agent: String) -> Self {
        PaneStatus {
            state: State::Idle,
            agent,
            last_activity: Instant::now(),
            // Old by default so a freshly spawned pane's first output isn't gated
            // as "the user is typing".
            last_input: Instant::now()
                .checked_sub(Duration::from_secs(3600))
                .unwrap_or_else(Instant::now),
            seen: true,
            agent_session: None,
            agent_absent_scans: 0,
            prev_working: false,
            done: false,
            notify_armed: true,
            candidate: State::Idle,
            candidate_since: Instant::now(),
            last_resize: None,
            last_detect_generation: None,
            detected_title: None,
            detected_bottom: Arc::from(""),
            detected_composer_ready: None,
            force_detect: true,
            blocked_hint: None,
            prompt_evidence: detect::PromptEvidence::Unknown,
            claude_prompt_semantic_ready: false,
            prompt_evidence_required: false,
            identity_source: "command_fallback",
            state_source: "no_positive_state_evidence",
            rule_priority: None,
            rule_region: None,
            agent_report: None,
            program_status: None,
            program_status_agent: None,
            program_status_exit_boundary: None,
            program_status_completed_through: 0,
            program_status_presentation_changed: false,
            program_status_authority: false,
        }
    }
}

/// What a `Ctrl`+click will actually do (docs/58) — resolved, so a target only
/// exists if it is real: a URL that passed the scheme whitelist, or a path that
/// was found on disk relative to the pane's working directory.
#[derive(Debug, Clone, PartialEq)]
pub enum LinkTarget {
    /// Hand to the client's browser.
    Url(String),
    /// Open in luvus itself (docs/38), jumping to `line` when the reference
    /// carried one. Where it lands is `File click behavior` — the same choice
    /// a click on the file's FILES row makes — and only the tab placement can
    /// reach a configured editor.
    File { path: PathBuf, line: Option<u32> },
}

/// The link currently under the mouse, whose grid it belongs to, and what it
/// resolved to (docs/58).
///
/// `link.spans` are **grid** coordinates, the same space
/// `VtEngine::for_each_cell` reports, so the renderer tests a cell directly with
/// no arithmetic per frame.
#[derive(Debug, Clone, PartialEq)]
pub struct HoverLink {
    pub pane: PaneId,
    pub link: crate::links::Link,
    pub target: LinkTarget,
}

/// One validated OSC 8 span projected into a client's screen coordinates.
/// Kept sparse so ordinary terminal cells and frames pay no per-cell metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenderedHyperlink {
    pub pane: PaneId,
    pub y: u16,
    pub start: u16,
    pub end: u16,
    pub uri: String,
}

/// A `Ctrl`+press that landed on a link, held until its release.
///
/// The same gesture dragged is the RESIZE-5 divider grab, so the two are told
/// apart by movement: leave the press cell and the resize takes over, release on
/// it and the link opens.
#[derive(Debug, Clone)]
pub struct LinkPress {
    pub target: LinkTarget,
    /// Screen cell of the press.
    pub at: (u16, u16),
    /// `Shift` was down at the press: a file opens as a permanent pane beside
    /// the focus, the way `Shift`+click does on a FILES row, instead of where
    /// `File click behavior` would put it. Read at the press, not the release,
    /// because the press is the gesture the user made.
    pub beside: bool,
}

/// A drag text-selection inside a pane. Screen coordinates keep native file
/// views aligned with their renderer. Terminal panes additionally store stable
/// retained-history coordinates, so scrolling the viewport cannot move either
/// endpoint onto different text.
#[derive(Clone, Copy)]
pub struct Selection {
    pub pane: PaneId,
    pub content: Rect,
    pub anchor: (u16, u16),
    pub cursor: (u16, u16),
    pub retained: Option<RetainedSelection>,
    /// The active gesture deliberately moved the retained endpoint by wheel.
    /// Incoming PTY output may also remap retained coordinates, but must never
    /// turn a stationary click into a copied range.
    pub scrolled: bool,
    pub dragging: bool,
}

/// Mouse-selection endpoints in the same absolute retained-row coordinate
/// space used by keyboard copy mode (oldest retained row is zero).
#[derive(Clone, Copy)]
pub struct RetainedSelection {
    pub anchor: (usize, usize),
    pub cursor: (usize, usize),
}

impl RetainedSelection {
    pub(crate) fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    pub(crate) fn contains(&self, row: usize, col: usize, width: usize) -> bool {
        let ((sr, sc), (er, ec)) = self.ordered();
        if row < sr || row > er {
            return false;
        }
        let left = if row == sr { sc } else { 0 };
        let right = if row == er {
            ec
        } else {
            width.saturating_sub(1)
        };
        col >= left && col <= right
    }
}

/// An in-progress pane-divider resize drag (docs/27, RESIZE-2): the split node
/// being dragged, addressed by its path in the layout tree.
pub struct ResizeDrag {
    pub path: Vec<bool>,
    pub axis: Axis,
}

/// Cells of slack around a divider that still count as grabbing it. The gap
/// between panes puts the two visible border lines ~2 cells apart, so a ±2 zone
/// makes the seam comfortably grabbable without stealing clicks from content.
const RESIZE_GRAB_TOL: u16 = 2;

/// Rows a dock keeps no matter how far its divider is dragged: enough for the
/// header plus one line of content, so a dock can be made small but never
/// squeezed into nothing the user then cannot grab back.
pub(crate) const MIN_DOCK_HEIGHT: u16 = 3;
pub(crate) const COMMANDER_MIN_HEIGHT: u16 = 3;
pub(crate) const COMMANDER_DEFAULT_HEIGHT: u16 = 5;

impl Selection {
    /// (start, end) terminal cells in reading order (top-left → bottom-right).
    pub(crate) fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        let key = |p: (u16, u16)| (p.1, p.0);
        if key(self.anchor) <= key(self.cursor) {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    /// Whether terminal cell `(x, y)` is inside the selection (and the pane's
    /// content area) — drives the render highlight.
    pub fn contains(&self, x: u16, y: u16) -> bool {
        let c = self.content;
        if x < c.x || x >= c.right() || y < c.y || y >= c.bottom() {
            return false;
        }
        let ((sx, sy), (ex, ey)) = self.ordered();
        if y < sy || y > ey {
            return false;
        }
        // A terminal selection is linear: after the first selected row, every
        // following row starts at the pane's left edge until the final endpoint.
        let left = if y == sy { sx } else { c.x };
        let right = if y == ey {
            ex
        } else {
            c.right().saturating_sub(1)
        };
        x >= left && x <= right
    }

    /// True only when the drag actually moved (so a plain click isn't a copy).
    pub(crate) fn has_range(&self) -> bool {
        self.anchor != self.cursor
            || (self.scrolled
                && self
                    .retained
                    .is_some_and(|selection| selection.anchor != selection.cursor))
    }
}

/// Ceiling for copy mode's typed count. Row and column motions are O(1), but a
/// word motion walks the grid a step at a time, so an accidental `9999999w`
/// would hold the engine lock the PTY reader needs. Four digits covers a jump
/// across a full scrollback and keeps the worst case bounded.
pub const COPY_COUNT_MAX: usize = 9_999;

/// Keyboard-driven selection in a terminal pane. Rows are absolute indices in
/// retained-row coordinates (oldest retained row is zero), so the selection remains
/// stable while its viewport scrolls.
#[derive(Clone, Copy)]
pub struct CopyMode {
    pub pane: PaneId,
    pub anchor: (usize, usize),
    pub cursor: (usize, usize),
    /// The viewport to restore when the user cancels instead of copying.
    pub saved_scroll: usize,
    /// Digits typed since the last motion — vim's count prefix, so `12j` moves
    /// twelve rows. Zero means "no count typed", which every motion reads as 1.
    pub pending_count: usize,
}

impl CopyMode {
    pub(crate) fn ordered(&self) -> ((usize, usize), (usize, usize)) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    /// How many times the next motion repeats. A typed count of zero means the
    /// user typed none, and every motion still has to move once.
    pub(crate) fn count(&self) -> usize {
        self.pending_count.max(1)
    }

    /// Append a typed digit, saturating at [`COPY_COUNT_MAX`] so a leaned-on
    /// key cannot turn one motion into unbounded scanning work.
    pub(crate) fn push_count_digit(&mut self, digit: usize) {
        self.pending_count = self
            .pending_count
            .saturating_mul(10)
            .saturating_add(digit)
            .min(COPY_COUNT_MAX);
    }

    pub(crate) fn contains(&self, row: usize, col: usize) -> bool {
        let ((sr, sc), (er, ec)) = self.ordered();
        if row < sr || row > er {
            return false;
        }
        let left = if row == sr { sc } else { 0 };
        let right = if row == er { ec } else { usize::MAX };
        col >= left && col <= right
    }
}

/// Which popup a menu scroll offset belongs to. A submenu scrolls independently
/// of the menu that opened it, so the two have separate ids.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PopupId {
    Ws,
    WsQuick,
    Tab,
    TabSwap,
    Pane,
    PaneMove,
    Agent,
    Diff,
    File,
    Dock,
    Orch,
    Session,
}

/// Scroll state for context menus taller than the space they are drawn in.
///
/// `render_popup` used to stop laying rows out once it ran out of height, and a
/// row with no rect is unclickable rather than merely unpainted — so the actions
/// a menu puts last went silently missing in a short or compact session. The
/// rows scroll now instead.
///
/// Most context menus are mouse-driven; keyboard-enabled menus also use this
/// state to keep their selected row visible.
#[derive(Default)]
pub struct MenuScroll {
    /// Rows scrolled off the top, per popup.
    offsets: std::collections::HashMap<PopupId, usize>,
    /// Where each popup was drawn this frame and how far it can scroll. A wheel
    /// event hit-tests against these, so it moves the popup under the cursor
    /// rather than whichever menu happens to be open.
    frames: Vec<(PopupId, Rect, usize)>,
}

impl MenuScroll {
    /// Start a frame. Last frame's geometry is stale, and a popup that is no
    /// longer drawn forgets its offset — so reopening a menu starts at the top
    /// rather than wherever the last one was left.
    pub fn begin_frame(&mut self) {
        let drawn = std::mem::take(&mut self.frames);
        self.offsets
            .retain(|id, _| drawn.iter().any(|(drawn_id, _, _)| drawn_id == id));
    }

    /// Record where a popup was drawn and how far it can scroll, returning the
    /// offset to draw it at. Clamped, so a menu that grew shorter — or a window
    /// that grew taller — cannot leave it scrolled past its last row.
    pub fn record(&mut self, id: PopupId, popup: Rect, max: usize) -> usize {
        let offset = self.offsets.get(&id).copied().unwrap_or(0).min(max);
        self.offsets.insert(id, offset);
        self.frames.push((id, popup, max));
        offset
    }

    #[cfg(test)]
    pub(crate) fn popup_rect(&self, id: PopupId) -> Option<Rect> {
        self.frames
            .iter()
            .rev()
            .find_map(|&(drawn, rect, _)| (drawn == id).then_some(rect))
    }

    /// Adjust one popup so `selected` remains inside its visible row window.
    pub fn reveal(&mut self, id: PopupId, selected: usize, window: usize, max: usize) {
        if window == 0 {
            return;
        }
        let current = self.offsets.get(&id).copied().unwrap_or(0).min(max);
        let next = if selected < current {
            selected
        } else if selected >= current.saturating_add(window) {
            selected.saturating_add(1).saturating_sub(window)
        } else {
            current
        };
        self.offsets.insert(id, next.min(max));
    }

    /// Scroll the popup under `(column, row)`, if there is one. Returns whether
    /// a popup took the event, so the wheel goes on doing what it did before
    /// everywhere else.
    pub fn wheel(&mut self, column: u16, row: u16, delta: i32) -> bool {
        // Last drawn wins, the way the paint does: a submenu is anchored beside
        // its parent but clamped back on screen at the right edge, where it
        // lands on top of it. Searching forward would hand the wheel to the
        // parent the submenu is covering.
        let Some((id, _, max)) = self.frames.iter().rev().copied().find(|(_, rect, _)| {
            column >= rect.x && column < rect.right() && row >= rect.y && row < rect.bottom()
        }) else {
            return false;
        };
        // A menu that fits still owns the wheel: scrolling the pane behind an
        // open popup is not what the gesture means.
        if max > 0 {
            let now = self.offsets.get(&id).copied().unwrap_or(0) as i32;
            let next = (now + delta).clamp(0, max as i32) as usize;
            self.offsets.insert(id, next);
        }
        true
    }

    /// A press that is not on an open popup: whatever menu it opens (or
    /// dismisses) starts at the top next time. Menus have no other identity to
    /// key an offset on — the same popup id is reused for every file you
    /// right-click — and a press outside is what opens and closes them, so it is
    /// the honest moment to forget where the last one was scrolled to.
    pub fn press(&mut self, column: u16, row: u16) {
        let on_popup = self.frames.iter().any(|(_, rect, _)| {
            column >= rect.x && column < rect.right() && row >= rect.y && row < rect.bottom()
        });
        if !on_popup {
            self.offsets.clear();
        }
    }

    /// The offset a popup is drawn at. Tests read this; the renderer gets it
    /// back from [`MenuScroll::record`].
    #[cfg(test)]
    pub fn offset_of(&self, id: PopupId) -> usize {
        self.offsets.get(&id).copied().unwrap_or(0)
    }
}

pub const WORKTREE_CREATE_PENDING: &str = "__worktree_create_pending__";
pub const WORKTREE_REMOVE_PENDING: &str = "__worktree_remove_pending__";

#[derive(Debug)]
pub(crate) enum WorktreeRemoveError {
    InUse(WorktreeRemoveBlockers),
    PersistFailed,
    Git(String),
}

impl WorktreeRemoveError {
    pub(crate) fn into_dispatch(self) -> (String, String) {
        match self {
            Self::InUse(blockers) => ("worktree_in_use".into(), blockers.message()),
            Self::PersistFailed => ("persist_failed".into(), self.to_string()),
            Self::Git(message) => ("git_error".into(), message),
        }
    }
}

impl std::fmt::Display for WorktreeRemoveError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InUse(blockers) => formatter.write_str(&blockers.message()),
            Self::PersistFailed => {
                formatter.write_str("could not save session before removing worktree")
            }
            Self::Git(message) => formatter.write_str(message),
        }
    }
}

impl From<String> for WorktreeRemoveError {
    fn from(message: String) -> Self {
        Self::Git(message)
    }
}

#[derive(Debug)]
pub(crate) struct WorktreeRemoveBlockers {
    panes: Vec<String>,
    tasks: Vec<String>,
    leases: Vec<String>,
}

struct WorktreeRemoveOwnership {
    path: PathBuf,
    aliases: std::collections::BTreeSet<PathBuf>,
    outside: std::collections::BTreeSet<PathBuf>,
}

impl WorktreeRemoveOwnership {
    fn contains(&self, candidate: &Path) -> bool {
        if let Ok(resolved) = std::fs::canonicalize(candidate) {
            return crate::platform::is_subpath(&resolved, &self.path);
        }
        // The deleted checkout may have held a symlink to an outside directory.
        // Preserve its pre-delete classification when that link no longer resolves.
        if self.outside.contains(candidate) {
            return false;
        }
        self.aliases
            .iter()
            .any(|target| crate::platform::is_subpath(candidate, target))
    }
}

impl WorktreeRemoveBlockers {
    fn is_empty(&self) -> bool {
        self.panes.is_empty() && self.tasks.is_empty() && self.leases.is_empty()
    }

    fn message(&self) -> String {
        let mut details = Vec::new();
        if !self.panes.is_empty() {
            details.push(format!("panes [{}]", self.panes.join(", ")));
        }
        if !self.tasks.is_empty() {
            details.push(format!("tasks [{}]", self.tasks.join(", ")));
        }
        if !self.leases.is_empty() {
            details.push(format!("leases [{}]", self.leases.join(", ")));
        }
        format!(
            "worktree is in use by {}; finish or release that work first, or retry with force only to stop its panes and remove it",
            details.join("; ")
        )
    }
}

fn is_worktree_create_pending(error: &(String, String)) -> bool {
    error.1 == WORKTREE_CREATE_PENDING
}

#[derive(Clone, PartialEq, Eq)]
struct PendingWorktreeDelete {
    path: PathBuf,
    identity: crate::platform::DirectoryIdentity,
    // None while the worker resolves the target. New opens keep working;
    // deletion must recheck their resolved destinations before removal starts.
    resolved_path: Option<PathBuf>,
}

impl PendingWorktreeDelete {
    fn unresolved(path: PathBuf, identity: crate::platform::DirectoryIdentity) -> Self {
        Self {
            path,
            identity,
            resolved_path: None,
        }
    }

    fn capture(path: PathBuf, identity: crate::platform::DirectoryIdentity) -> Option<Self> {
        let resolved_path = std::fs::canonicalize(&path).ok()?;
        Some(Self {
            path,
            identity,
            resolved_path: Some(resolved_path),
        })
    }

    fn contains(&self, path: &Path, resolved_path: Option<&Path>) -> bool {
        crate::platform::is_subpath(path, &self.path)
            || self.resolved_path.as_deref().is_some_and(|target| {
                crate::platform::is_subpath(path, target)
                    || resolved_path
                        .is_some_and(|resolved| crate::platform::is_subpath(resolved, target))
            })
    }
}

const PTY_EXIT_GRACE: Duration = Duration::from_secs(2);

struct PendingPtyExit {
    io_closed: bool,
    status: Option<PtyExitStatus>,
    deadline: Instant,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TaskGateRun {
    generation: u64,
    attempt: u32,
}

struct ActiveTaskGate {
    run: TaskGateRun,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}
/// A Press forwarded to a pane. Later Repeat/Release phases return to this
/// pane even after focus moves; client teardown releases it synthetically.
#[derive(Clone, Copy, Debug)]
struct ForwardedKeyPress {
    pane: PaneId,
    press: KeyEvent,
}

/// How a UI-consumed Press treats its later Repeat phases. A Press that left
/// its input receiver unchanged may be replayed while that receiver remains;
/// a Press that transitioned the UI never repeats until its key is released.
#[derive(Clone, Copy, Debug)]
enum UiRepeatLease {
    Reprocess {
        context: UiRepeatContext,
        press: KeyEvent,
    },
    Suppress,
}

/// The component that would receive the next key. Opening, closing, or
/// switching a receiver changes this value, so a held key cannot continue into
/// whatever surface its Press revealed. Same-receiver actions stay Press-only
/// through explicit guards in their handlers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UiRepeatContext {
    PaneNavigate,
    Commander,
    BarOverflow,
    CommandInspect,
    Help,
    Changelog,
    ModuleSetting,
    Confirm,
    NamedSessions,
    NamedSessionPrompt,
    SessionMenu,
    Settings { capturing: bool },
    Search { instance: u64, file_menu: bool },
    PickerList,
    PickerText,
    WorktreePrompt,
    WorktreeList,
    TabRename,
    TabMenu,
    WorkspaceMenu,
    PaneMenu,
    AgentMenu,
    FilePrompt,
    FileMenu,
    DiffMenu,
    Switcher,
    PaneRename,
    WorkspaceRename,
    OrchForm(OrchFormField),
    OrchStart(OrchStartStep),
    OrchDetail,
    Scroll { pane: PaneId, searching: bool },
    Copy { pane: PaneId, searching: bool },
    Resize(PaneId),
    FilesFilter,
    Sidebar(SidebarListFocus),
    Files(crate::diff::FilesMode),
    // Dashboard tabs carry their tab's layout leaf: another workspace's tab of
    // the same kind is a different receiver, even without a key transition.
    GitFilter(PaneId),
    GitDetail(PaneId),
    Git(PaneId),
    Orch(PaneId, OrchView),
    MissionAnswer(PaneId),
    MissionDetail(PaneId),
    Mission(PaneId),
    Prefix,
    FileView(PaneId),
    FileSearch(PaneId),
    DiffView(PaneId),
    DiffNoteSelect(PaneId),
    DiffNoteDraft(PaneId),
    DiffText(PaneId),
    DiffAgentPicker(PaneId),
    Preview(PaneId),
    PreviewSearch(PaneId),
    Pane(PaneId),
    Empty,
}

#[derive(Clone, Copy)]
struct RenderDisplay {
    graphics_ready: bool,
    cell_width_px: u16,
    cell_height_px: u16,
}

pub struct App {
    pub panes: HashMap<PaneId, Pane>,
    /// A short, event-driven rendezvous between PTY EOF and process reaping.
    pending_pty_exits: HashMap<PaneId, PendingPtyExit>,
    /// Set only while closing a naturally exited pane, for lifecycle metadata.
    finalizing_pty_exit: Option<PaneId>,
    /// One random value for this server lifetime. Harness runtimes from an old
    /// server fail closed even if a process-local pane route is later reused.
    pub(crate) backend_server_generation: String,
    /// O(1) stable terminal identity → mutable pane route lookup. Pending
    /// deferred panes are absent until `PtyReady` reaches the app loop.
    pub(crate) backend_terminal_index: HashMap<String, PaneId>,
    /// Harness-assigned display labels are separate from addressable agent
    /// aliases and from child-controlled OSC titles.
    pub(crate) backend_labels: HashMap<PaneId, String>,
    /// UHP-created terminals whose lifecycle belongs to an external manager.
    /// They remain ordinary live panes, but are omitted from restart snapshots.
    pub(crate) backend_non_restorable: HashSet<PaneId>,
    /// Panes started as scheduled automation workers. They restore as plain
    /// shells: the headless run's native session is never saved for resume.
    pub(crate) automation_worker_panes: HashSet<PaneId>,
    /// Scheduled worker panes seen without an agent after their run ended. The
    /// next agent there was started by the user and ends the worker mark.
    /// Holds the session that run had reported.
    automation_worker_ended: HashMap<PaneId, Option<AgentSession>>,
    /// Sessions of the worker panes when the running process scan started.
    automation_scan_sessions: HashMap<PaneId, Option<AgentSession>>,
    /// The session each scheduled run last reported while it was running.
    automation_run_sessions: HashMap<PaneId, AgentSession>,
    /// Former worker panes whose agent the user started, with the run's
    /// session. Only a session that agent reports itself is saved for them.
    pub(crate) automation_reused_panes: HashMap<PaneId, Option<AgentSession>>,
    /// Start of the oldest process below a pane root, from the scan being
    /// applied. See [`crate::event::ProcScan::child_started`].
    proc_child_started: HashMap<u32, Option<Duration>>,
    resume_watches: HashSet<PaneId>,
    resume_jobs: HashMap<PaneId, ResumeJob>,
    resume_saves: Vec<ResumeSave>,
    /// Panes whose restart hints a saved worktree removal retired while the
    /// removal still waits on its provider. Saves leave them out until the
    /// removal finishes, so a closed program cannot return in the meantime.
    resume_removal_hold: HashSet<PaneId>,
    /// POSIX native-agent text to type only if a deferred OSC program fails
    /// to spawn. A successful program launch drops it without sending.
    pending_native_resume: HashMap<PaneId, String>,
    /// Last terminal content revision announced to backend observers. PTY
    /// readers coalesce wakeups, so the re-arm boundary may need to publish a
    /// newer trailing revision without duplicating the first wake's event.
    pub(crate) backend_published_revisions: HashMap<PaneId, u64>,
    /// Bounded, event-driven protocol waits keyed by pane. These observe the
    /// PTY's monotonic content revision and never poll from a socket worker.
    pub(crate) backend_revision_waits:
        HashMap<PaneId, Vec<crate::app::backend::BackendRevisionWait>>,
    pub(crate) last_backend_wait_scan: Instant,
    pub status: HashMap<PaneId, PaneStatus>,
    /// Live agent aliases: a human name → the pane whose agent it points at, set
    /// via `agent.name` so `agent.send` / `agent.keys` / `agent.read` can address
    /// an agent by name instead of a pane id. Ephemeral (pane ids are reallocated
    /// each run), so it is never persisted and is pruned when a pane closes.
    pub agent_names: HashMap<String, PaneId>,
    /// Agent-detection rule set: built-ins plus user `~/.luvus/manifests/*.toml`
    /// (docs/07). Loaded once at startup.
    pub manifests: crate::detect::Manifests,
    /// Terminal editors found on `PATH` (+ `$EDITOR`), for "open file with"
    /// (docs/38). `(run command, label)`. Probed once at startup, off the render
    /// path — see `platform::editor_choices`.
    pub editors: Vec<(String, String)>,
    pub workspaces: Vec<Workspace>,
    pub active_ws: usize,
    /// Bounded per-session roots the user explicitly removed. The launch-CWD
    /// attach path consults this before automatically creating a workspace.
    pub(crate) closed_workspace_paths: Vec<PathBuf>,
    pub theme: Theme,
    /// Appearance reported to programs running inside panes.
    pane_appearance: crate::terminal::appearance::PaneAppearance,
    /// Last foreground-client palette used to resolve the virtual Terminal theme.
    probed_appearance: Option<crate::terminal::appearance::PaneAppearance>,
    /// Host colors from the foreground display. Pane queries follow these;
    /// UI derivation uses a copy; unreported colors remain absent for panes.
    pub(crate) host_terminal_colors: Option<crate::terminal::theme_probe::TerminalColors>,
    /// Runtime-only theme selected by `theme_follow`. `config.theme` remains
    /// the saved manual preference.
    followed_theme: Option<String>,
    /// Built-in, installed, and virtual themes in Settings display order.
    /// Loaded from the shared home-level `themes/` directory; rendering reads
    /// this in-memory snapshot and never touches the filesystem.
    pub theme_registry: crate::theme::ThemeRegistry,
    /// Active UI-language catalog (docs/21), resolved from `config.language`.
    pub catalog: &'static crate::i18n::Catalog,
    /// Persisted user configuration (theme, layout, notifications, keys).
    pub config: crate::config::Config,
    /// This server's last local config snapshot. Persistence diffs against this
    /// snapshot so another named server's newer, unrelated fields survive.
    config_baseline: crate::config::Config,
    config_persistence: config_persistence::ConfigPersistence,
    io_jobs: io_jobs::IoJobs,
    worktree_deletes_inflight: HashMap<String, PendingWorktreeDelete>,
    worktree_provider_inflight: bool,
    pending_worktree_provider: Option<crate::worktree::ProviderJob>,
    ready_worktree_provider: Option<crate::worktree::ProviderResult>,
    automation_persistence: automation_persistence::AutomationPersistence,
    file_metadata_inflight: bool,
    file_metadata_cursor: usize,
    file_mutation_inflight: bool,
    pub(crate) session_save_inflight: bool,
    /// Active `key → Cmd` map for prefix mode (defaults + config overrides).
    pub keymap: std::collections::HashMap<String, Cmd>,
    /// Explicit normal-mode shortcuts. Empty by default so pane input remains
    /// authoritative unless the user opts a chord into Luvus handling.
    pub direct_keymap: keys::DirectKeymap,
    /// Presses forwarded to a pane, keyed by client, semantic key, and keypad
    /// state. Modifiers are excluded so releasing Ctrl first cannot orphan a
    /// held key. Local monolithic input uses `None` as the client.
    forwarded_key_presses: HashMap<(Option<u64>, KeyCode, bool), ForwardedKeyPress>,
    /// UI-consumed presses and their repeat disposition, client-scoped.
    ui_repeat_leases: HashMap<(Option<u64>, KeyCode, bool), UiRepeatLease>,
    /// Transient source for one server-routed input event. Never persisted or
    /// exposed on the wire; reset immediately after dispatch.
    input_client_id: Option<u64>,
    /// Set only while a UI Repeat is replayed. A replay reaches the same
    /// receiver as its Press and must never become fresh pane input.
    replaying_ui_repeat: bool,
    /// Process-local pane jump history. Ordinary focus changes append to the
    /// back stack and clear the forward stack, matching browser/Vim jump-list
    /// branch semantics. Entries are bounded and are not persisted.
    focus_history_back: Vec<PaneId>,
    focus_history_forward: Vec<PaneId>,
    /// The parsed prefix chord (docs/64), from `config.prefix`. Default Ctrl+Space.
    pub prefix: keys::PrefixSpec,
    /// The open Settings modal, if any (`Some` ⇒ modal captures input).
    pub settings: Option<SettingsUi>,
    /// Ephemeral foreground-client composer; never persisted or projected to
    /// passive clients. A foreground handoff discards it before input routing.
    pub(crate) commander: Option<crate::commander::Commander>,
    /// Hitbox of the visible Commander strip on the interactive client.
    pub(crate) commander_area: Option<Rect>,
    /// Foreground-only strip height and active top-border drag; not persisted.
    pub(crate) commander_height: u16,
    pub(crate) commander_resize: bool,
    /// The open folder picker (workspace chooser), if any (captures input).
    pub picker: Option<FolderPicker>,
    /// Clickable targets in the open folder picker. Specific controls precede
    /// the modal body in hit-test order.
    pub picker_rects: Vec<(PickerHit, Rect)>,
    /// Whether the keyboard-shortcut cheat-sheet overlay is open (`prefix + ?`).
    pub help_open: bool,
    /// Vertical offset shared by the command and fixed-shortcut columns.
    pub help_scroll: u16,
    /// Largest valid help offset for the most recently rendered viewport.
    pub help_scroll_max: u16,
    /// Whether the changelog modal is open (click the status-line version number).
    /// Shows every shipped release's notes; captures input while open.
    pub changelog_open: bool,
    /// Scroll offset (in lines) into the changelog modal body.
    pub changelog_scroll: u16,
    /// Set by the background update check (docs) to the newer version string
    /// (e.g. `"0.9.3"`) when a release is available; shown as a dot by the
    /// version number and a banner in the changelog modal. `None` = up to date.
    pub update_available: Option<String>,
    /// The "what is actually running in this pane?" overlay (docs/07): a
    /// snapshot of the pane's process tree, taken once when it opens. Click a
    /// pane's title to open it. `None` = closed.
    pub cmd_inspect: Option<CmdInspect>,
    /// Clickable pane-title strips, set by the renderer each frame.
    pub pane_title_rects: Vec<(PaneId, Rect)>,
    /// New-worktree branch-name prompt (docs/18 WT): `Some(buf)` ⇒ the modal is
    /// open, holding the branch being typed.
    pub worktree_prompt: Option<String>,
    /// The new-worktree prompt's modal body, set by the renderer each frame so
    /// a click on the dimmed backdrop around it cancels the prompt (the same
    /// gesture as the open-worktree list), while a click on the body is inert.
    pub worktree_prompt_rect: Option<Rect>,
    /// The open-worktree list modal (docs/18 WT): every checkout of the repo
    /// from `git worktree list`, openable or focusable. `None` when closed.
    pub worktree_open: Option<WorktreeOpenList>,
    /// Bumped on every open and close of the open-worktree list, so a scan
    /// result carrying an older value is stale and ignored.
    worktree_open_generation: u64,
    /// Bumped by every Go to edit, directory change, and picker close, so a
    /// completion scan carrying an older value is stale and ignored.
    picker_go_to_generation: u64,
    /// A Go to listing is still draining on [`IoJobs`], including superseded
    /// ones whose result will be discarded. Tab must not admit another until
    /// this clears, or obsolete scans fill the shared eight-job budget.
    picker_go_to_inflight: bool,
    /// Tab was pressed while a superseded listing was still draining. `Some`
    /// keeps the last Tab/BackTab direction so the deferred scan does not
    /// always cycle forward. When that listing lands, start one scan for the
    /// field as it is then.
    picker_go_to_rescan: Option<bool>,
    /// Clickable targets in the open-worktree list, set by the renderer each
    /// frame. Rows precede the modal body in hit-test order, so a click lands on
    /// the row under it and only a click on neither is "outside".
    pub worktree_open_rects: Vec<(PickerHit, Rect)>,
    /// Active tab-rename modal (docs/28); `None` when closed.
    pub tab_rename: Option<TabRename>,
    /// Active tab context menu; `None` when closed.
    pub tab_menu: Option<TabMenu>,
    /// The workspace right-click context menu, and the workspace-rename modal.
    pub ws_menu: Option<WsMenu>,
    /// Armed worktree-delete confirmation: the stable workspace identity of the
    /// worktree to delete once confirmed (`y`/⏎). Destructive — removes the
    /// folder + git worktree — so it goes through the confirm modal like the file
    /// delete. Resolve the current index only when confirmation is committed.
    pub worktree_delete: Option<String>,
    /// Active pane context menu (right-click inside a pane); `None` when closed.
    pub pane_menu: Option<PaneMenu>,
    /// Active AGENTS-list context menu (right-click a row); `None` when closed.
    pub agent_menu: Option<AgentMenu>,
    /// Context menu on a named-session row.
    pub session_menu: Option<SessionMenu>,
    /// A stopped named session awaiting explicit delete confirmation.
    pub session_delete_confirm: Option<String>,
    /// Live agents pinned to the top of the AGENTS list (right-click → Pin).
    /// Per-session: pane ids are reallocated each run, so this is not persisted;
    /// pruned when a pane closes.
    pub pinned_agents: std::collections::HashSet<PaneId>,
    pub ws_rename: Option<WsRename>,
    /// The pane-rename modal (`Some` ⇒ open, captures input).
    pub pane_rename: Option<PaneRename>,
    /// Clickable ⏎-commit / esc-cancel footer buttons of whichever text-input
    /// modal is open (worktree prompt / tab rename / workspace rename), set each
    /// render so the mouse layer can hit-test them.
    pub modal_commit_rect: Option<Rect>,
    pub modal_cancel_rect: Option<Rect>,
    /// The repo the pending worktree is created in — the active workspace's folder
    /// (`Ctrl+Space G`) or the folder browsed in the picker (`w`).
    pub worktree_repo: Option<PathBuf>,
    /// The last worktree-create error (e.g. branch already checked out), shown in
    /// the prompt so a failed create isn't silent. Cleared when the user edits.
    pub worktree_error: Option<String>,
    pub mode: Mode,
    pub pane_navigation: Option<PaneNavigation>,
    /// Left + right sidebars, their widths, and their docks (docs/29). Resolved
    /// from `config.sidebars()` at startup; runtime edits persist via `save_sidebars`.
    pub sidebars: Sidebars,
    /// Legacy bounded-row hint carried by the version-8 machine client
    /// capability. The complete Workspaces dock is client-owned whenever
    /// `client_machine_capable` is true.
    pub client_shell_dock_rows: u16,
    /// Legacy version-8 placement hint retained for wire compatibility.
    pub client_shell_dock_leading: bool,
    /// Legacy version-8 indentation hint retained for wire compatibility.
    pub client_shell_dock_indent_workspaces: bool,
    /// Whether the active display can own remote-machine profile UI. Unlike
    /// the endpoint row count, this remains true for an empty catalog so the
    /// first machine can be added through the workspace picker.
    pub client_machine_capable: bool,
    pub client_shell_owns_workspaces: bool,
    /// Remote endpoint frames leave this client-owned top-row slot blank and
    /// inert. The owner-local client composes the named-session control there.
    pub client_shell_owns_session_chrome: bool,
    pub client_sidebar_input: bool,
    pub client_files_visible: bool,
    /// Exact complete Workspaces dock owned by the machine-aware thin client.
    pub client_shell_dock_rect: Option<Rect>,
    /// Module-contributed dock content, keyed by dock id (docs/29, DOCK-4).
    /// Populated by `ui.dock.push`; rendered by the sidebar.
    pub module_docks: std::collections::HashMap<String, ModuleDock>,
    /// Clickable rows of module docks this frame: (dock id, row index, rect).
    pub module_dock_rects: Vec<(String, usize, Rect)>,
    /// Server-owned Luvus Bar registry, notifications, and active-attachment
    /// hit geometry. Rendering representations remain viewport-local.
    pub bar: crate::bar::BarState,
    pub zoomed: bool,
    pub should_quit: bool,
    /// True when this `App` is owned by the background server. A server session
    /// outlives its windows. Closing the last project replaces it with a neutral
    /// terminal rooted at `$HOME`; only `server stop` ends the server.
    pub server_mode: bool,
    /// Structure changed since the last save; the loop persists when set.
    pub session_dirty: bool,
    pub events: EventBus,
    /// Multi-agent orchestration ledger + path leases (docs/22, ORCH-1/2). Kept
    /// in its own file (`orch.json`), independent of the session snapshot.
    pub orch: crate::orch::OrchState,
    /// The exact asynchronous quality-gate run and cancellation handle owned by
    /// each task. Process-local by design: gate workers do not survive restart.
    task_gates_inflight: HashMap<String, ActiveTaskGate>,
    /// Monotonic identity for gate runs within this server process. A late
    /// result must match this value before it may mutate its task.
    task_gate_generation: u64,
    /// Durable agent automation definitions and bounded run history. The app
    /// event loop remains their only mutable owner.
    pub automation: crate::automation::AutomationState,
    /// Scroll offset of the active orchestration board list (docs/22, ORCH-7).
    pub orch_scroll: usize,
    /// Active ORCH dashboard projection: concrete tasks or future definitions.
    pub orch_view: OrchView,
    /// Informational lifecycle selected in the empty-board Flow panel.
    pub orch_flow_mode: crate::orch::TaskWorkerMode,
    /// Selected task row on the board (for keyboard/mouse actions).
    pub orch_cursor: usize,
    pub orch_automation_cursor: usize,
    /// The in-TUI new-task form, when open (ORCH-7).
    pub orch_form: Option<OrchForm>,
    /// The board's "start worker with…" agent picker, when open.
    pub orch_start: Option<OrchStart>,
    /// Task or automation whose detail overlay is open, plus its scroll.
    pub orch_detail: Option<String>,
    pub orch_detail_scroll: usize,
    /// Next automation occurrences captured when its detail is opened. Keeping
    /// this bounded preview out of rendering avoids calendar work per frame.
    pub orch_automation_preview: Vec<u64>,
    /// Last agent chosen in the start picker — the next picker opens on it.
    pub orch_last_agent: usize,
    /// The board's content rect, for mouse-wheel hit-testing.
    pub orch_area: Rect,
    /// Visible board and overlay controls, rebuilt by the active client's
    /// renderer. The list is bounded by viewport height.
    pub orch_hits: Vec<(OrchHit, Rect)>,
    /// Task context menu opened from a visible board row.
    pub orch_menu: Option<OrchMenu>,
    /// The first task click in the board's double-click gesture.
    pub orch_last_click: Option<(String, Instant)>,
    /// Mission Control (docs/54): scroll + selected row of the active mission tab,
    /// its content rect (mouse-wheel hit-testing), the rows currently displayed
    /// (so keyboard activation maps back to a pane or session), and the async
    /// token/cost cache.
    pub mission_scroll: usize,
    pub mission_cursor: usize,
    /// Current workspace only, or every open workspace.
    pub mission_scope: crate::mission::MissionScope,
    /// Click targets for the two scope tabs and visible agent rows.
    pub mission_scope_rects: Vec<(crate::mission::MissionScope, Rect)>,
    /// Read-only automation rows in Mission Control, keyed by stable definition ID.
    pub mission_automation_rects: Vec<(String, Rect)>,
    pub mission_row_rects: Vec<(usize, Rect)>,
    /// Click target for the explicit Mission Control usage refresh action.
    pub mission_refresh_rect: Option<Rect>,
    pub mission_area: Rect,
    pub mission_rows: Vec<crate::mission::MissionRowView>,
    /// Row index whose Mission Control detail overlay is open (`o`), if any (MC-5).
    pub mission_detail: Option<usize>,
    /// The inline "answer the agent" input (docs/54): `Some(text)` while typing a
    /// reply to the selected blocked agent; `⏎` sends it to that pane, `esc` cancels.
    pub mission_answer: Option<String>,
    /// Fleet burn rate in USD/hour (docs/54), from the change in total cost between
    /// usage scans; `None` until two scans have landed.
    pub mission_burn: Option<f64>,
    /// Previous comparable cost sample, for the burn-rate delta.
    pub mission_last_cost: Option<crate::mission::MissionBurnSample>,
    /// Best-effort usage (tokens/context/cost) keyed by **agent + session id**, so
    /// a live pane and its resumable on-disk session share one entry without
    /// colliding with another agent's local session namespace. Refreshed
    /// off-loop and blitted by the mission render — never computed on the render
    /// path (docs/54 MC-2/MC-4).
    pub agent_usage:
        std::collections::HashMap<crate::mission::UsageKey, crate::mission::AgentUsage>,
    /// Native sessions that have completed at least one usage read attempt.
    mission_usage_attempted: HashSet<crate::mission::UsageKey>,
    /// Entries whose exact session and counters came from a live integration.
    /// Kept separately from native mtimes so a background native-store refresh
    /// cannot erase or overwrite the stronger pane-local authority.
    pub(crate) reported_usage:
        std::collections::HashMap<crate::mission::UsageKey, crate::mission::ReportedUsage>,
    /// Each scanned transcript's mtime, so the next usage scan re-reads a session
    /// only when its file actually changed (docs/54) — an idle session costs one
    /// `stat`, not a full read+parse.
    pub usage_mtimes: std::collections::HashMap<crate::mission::UsageKey, std::time::SystemTime>,
    /// Cursor position from the last render (for headless frame streaming).
    pub last_cursor: Option<(u16, u16)>,
    /// Foreground client asked to detach (prefix+q). Distinct from quit.
    pub detach_requested: bool,
    /// The foreground client selected another named session in the global
    /// finder. The server consumes this once and sends a logical handoff only
    /// to that client.
    pub pending_session_switch: Option<String>,
    /// One-shot request for the attached thin client to open its owner-local
    /// machine selector. The server never receives the machine catalog.
    pub pending_machine_selector: bool,
    /// One-shot request for the attached machine-aware client to open the
    /// owner-local profile form selected from the workspace picker.
    pub pending_machine_create: bool,
    /// Highest owner-local machine catalog revision waiting to be announced to
    /// attached machine-aware clients. External mutations wake the app through
    /// the selected session's owner-only control socket; no polling is needed.
    pub pending_machine_catalog_revision: Option<u64>,
    /// On-demand named-session menu. Its filesystem/process discovery runs only
    /// while opening or activating this surface, never on an idle timer.
    pub named_session_menu: Option<session_menu::NamedSessionMenu>,
    /// Last validated projection retained between selector opens. Refresh stays
    /// user-triggered, but warm opens do not wait for filesystem/socket probes.
    pub(crate) named_session_cache: Vec<session_menu::NamedSessionRow>,
    /// Lifecycle work already running off-loop, keyed by validated session name.
    pub(crate) pending_named_session_actions: HashMap<String, session_menu::NamedSessionAction>,
    /// Complete top-row interval reserved for the named-session control.
    pub named_session_slot_rect: Option<Rect>,
    pub named_session_button_rect: Option<Rect>,
    pub named_session_menu_rect: Option<Rect>,
    pub named_session_close_rect: Option<Rect>,
    pub named_session_row_rects: Vec<(usize, Rect)>,
    named_session_generation: u64,
    /// Persist structural state immediately after the last project workspace is
    /// replaced by the neutral home terminal. This prevents a crash inside the
    /// normal debounce window from restoring the project the user closed.
    pub persist_session_now: bool,
    /// Force the next frame to be a **full** repaint (not a diff), so a terminal
    /// whose screen was damaged outside luvus's knowledge — a window move/resize,
    /// regaining focus, another program's output — repaints cleanly. The render
    /// loop consumes and clears it. Set on any resize and on focus-regained.
    pub force_redraw: bool,
    /// Notification messages queued by detection; the loop flushes them to the
    /// terminal (bell + desktop) and clears.
    pub pending_notify: Vec<String>,
    /// Coalesced notification cue waiting for the client. A blocked cue takes
    /// priority over a completion cue when both arrive before the next flush.
    pub pending_sound: Option<crate::sound::SoundSignal>,
    /// Active mouse text selection in a pane (drag to select). Cleared on a new
    /// click; on release its text is queued to `pending_clipboard`.
    pub selection: Option<Selection>,
    /// When set, a copied mouse selection stays highlighted until this instant.
    selection_clear_at: Option<Instant>,
    /// Keyboard copy selection. This deliberately owns navigation keys so they
    /// cannot reach the child while text is being selected.
    pub copy_mode: Option<CopyMode>,
    /// A mouse button forwarded into a mouse-tracking pane app: set on press so
    /// the matching drag/release reach the same app even if the cursor leaves
    /// the pane mid-drag. Caches the app's drag/SGR flags from press time so
    /// drags and releases touch no engine lock (the PTY reader holds that mutex
    /// during output bursts).
    pub mouse_grab: Option<MouseGrab>,
    /// Buttons whose presses were captured by a forwarded mouse gesture. Their
    /// drags and matching releases remain swallowed after that gesture or pane
    /// disappears, or unmatched events can mutate a Luvus selection.
    suppressed_mouse_buttons: u8,
    /// Text to copy to the client's system clipboard (via OSC 52) — set when a
    /// selection finishes, drained + broadcast by the loop.
    pub pending_clipboard: Option<String>,
    /// A URL to open in the client's browser (docs/58) — set by a Ctrl+click on a
    /// link in a pane, drained + broadcast by the loop like `pending_clipboard`.
    pub pending_open_url: Option<String>,
    /// The cell `hover_link` was resolved for, so holding `Ctrl` while resting on a
    /// cell does not rescan. Cleared when `Ctrl` is released, so pointing at a
    /// link *first* and pressing `Ctrl` after still lights it up.
    pub link_scan_at: Option<(u16, u16)>,
    /// The link under the mouse, recomputed only when the hovered cell changes so
    /// nothing scans the grid per frame. Rendered underlined by `ui/panes.rs`.
    pub hover_link: Option<HoverLink>,
    /// A `Ctrl`+press that landed on a link. Held until release, because the same
    /// gesture dragged is the RESIZE-5 divider grab: moving off the cell hands
    /// the press over to the resize, releasing on it opens the link.
    pub link_press: Option<LinkPress>,
    /// The last left press (pane + screen cell + when), for detecting a
    /// double-click. A second left press within the double-click window, in the
    /// same pane's content and on the same cell (±1), copies the path / URL / word
    /// under the cursor. Armed only for a press inside pane content, so a
    /// title/border click never turns a following body click into a double-click.
    pub last_left_click: Option<(PaneId, (u16, u16), Instant)>,
    /// Set between a double-click's press (which already copied) and its release,
    /// so the release keeps the highlighted token instead of re-copying it.
    pub dbl_click_release: bool,
    /// A transient toast (text, expiry) shown bottom-center — e.g. "Copied".
    pub toast: Option<(String, Instant)>,
    /// Downsample RGB → 256-color (for the local path on non-truecolor terms).
    pub downsample: bool,
    /// Throttle for refreshing pane working directories.
    last_cwd_at: Instant,
    /// One cwd scan at a time, same guard as the process scan.
    cwd_scan_inflight: bool,
    /// Consecutive descendant-git cwd hits per pane. Rehome waits until the
    /// same git root appears twice so a short-lived helper cannot steal the tab.
    cwd_git_hits: HashMap<PaneId, (PathBuf, u8)>,
    /// Resumable agent sessions discovered on disk (for the AGENTS sidebar).
    pub resumable: Vec<crate::agent::SessionInfo>,
    /// Module-provided AGENTS sidebar titles for live panes. OSC still wins.
    pub(crate) agent_title_panes: HashMap<PaneId, AgentRowTitle>,
    /// Module-provided titles for native sessions (live idle fallback and All/history).
    /// The nested shape permits borrowed, allocation-free lookups while rendering.
    pub(crate) agent_title_sessions: HashMap<String, HashMap<String, AgentRowTitle>>,
    /// A resumable-session disk scan is running on a worker thread; don't start
    /// another until its `SessionsScanned` result arrives.
    sessions_scan_inflight: bool,
    /// Command lines running in each pane, refreshed off-loop (docs/07). The
    /// authoritative answer to "which agent is this?", since an agent is a
    /// process, not a word on screen. Empty for a pane we could not scan.
    pub(crate) proc_commands: HashMap<PaneId, Vec<String>>,
    /// A failed scan leaves the cache intact for lifecycle recovery, but its
    /// commands are no longer fresh enough to override live screen identity.
    pub(crate) proc_scan_unavailable: bool,
    /// Last server-tick client presence; failed scans only wake visible clients
    /// for screen reclassification, never a detached idle server.
    runtime_clients_attached: bool,
    /// One process scan at a time, same guard as the session scan.
    proc_scan_inflight: bool,
    /// A one-shot process scan explicitly requested by an API or by the first
    /// confirmed absence of a bound agent. Unlike PTY dirtiness, this demand
    /// survives detach and is consumed only by a successful scan.
    proc_scan_requested: bool,
    /// Whether the in-flight worker consumed an explicit one-shot demand.
    proc_scan_demand_inflight: bool,
    /// Panes whose explicit process request must be represented by the next
    /// successful snapshot. Keeping the identities avoids treating an older
    /// in-flight snapshot as satisfying a request for a newly created pane.
    proc_scan_requested_panes: HashSet<PaneId>,
    /// Requested panes assigned to the current process snapshot. Requests that
    /// arrive while it runs join this set and are retried when absent.
    proc_scan_demand_panes_inflight: HashSet<PaneId>,
    /// Remaining retries after a demanded worker cannot read the process table
    /// or its snapshot predates a requested pane. Bounded so a persistent
    /// platform failure cannot become an idle heartbeat.
    proc_scan_failure_retries: u8,
    /// Session ids the user removed from the sidebar list (hidden, not deleted).
    pub dismissed_sessions: HashSet<String>,
    /// Throttle for rescanning the agents' on-disk session stores.
    last_sessions_at: Instant,
    last_proc_at: Instant,
    /// CWD/git follow-up is scheduled from PTY activity, not a 1s heartbeat.
    runtime_cwd_dirty: bool,
    /// Ordinary output dirties its tab only. The boolean above remains the
    /// full-invalidation path for attach, restore, and topology changes.
    runtime_cwd_dirty_panes: HashSet<PaneId>,
    /// Attached PTY activity dirties process identity without creating a heartbeat.
    runtime_proc_dirty: bool,
    /// Resumable-session disk scans run on attach/demand, not a 4s walk.
    runtime_sessions_dirty: bool,
    /// Mission Control usage is demand-driven: opening/focusing the dashboard,
    /// changing its scope, or choosing refresh queues one off-loop scan. No
    /// usage reader runs merely because a hidden Mission Control tab exists.
    mission_usage_requested: Option<crate::mission::MissionUsageRequest>,
    mission_usage_queued: std::collections::VecDeque<crate::mission::MissionUsageRequest>,
    mission_usage_inflight: Option<crate::mission::MissionUsageRequest>,
    mission_usage_next_id: u64,
    mission_usage_completed_id: u64,
    mission_usage_completed_at: Option<u64>,
    /// Workspace whose Mission Control tab was visible on the previous sync.
    /// `None` also records transitions away from Mission Control.
    mission_active_workspace: Option<usize>,
    /// Throttle for per-pane agent classification — it locks each pane's VT engine
    /// and scans its grid, so it runs at ~100ms, not at the render frame rate.
    last_detect_at: Instant,
    /// Panes whose PTY generation or identity inputs changed since their last
    /// classification pass. The detector consumes this bounded set instead of
    /// walking every quiet pane on each 100 ms cadence.
    detection_dirty: HashSet<PaneId>,
    /// A bounded fleet audit repairs any missed invalidation without making the
    /// audit the normal scheduling path.
    last_detection_audit_at: Instant,
    /// Runtime evidence for the generation gate, exposed additively by
    /// `pane.list` for diagnostics and performance comparisons.
    detection_extractions: u64,
    detection_skips: u64,
    detection_panes_considered: u64,
    detection_full_fleet_audits: u64,
    detection_audit_recoveries: u64,
    /// Pending server-side `wait.output` requests keyed by pane (docs/81).
    /// Satisfied by the pane's next output event, expired by the loop tick.
    output_waits: HashMap<PaneId, Vec<crate::app::dispatch::OutputWait>>,
    /// Event-driven semantic waits keyed by pane. Unlike the old CLI-side
    /// subscribe/poll composition, registration and the initial state check are
    /// atomic on the app loop, so a transition cannot fall through the gap.
    agent_waits: HashMap<PaneId, Vec<crate::app::dispatch::AgentWait>>,
    /// Atomic launch/readiness workflows keyed by their new or selected pane.
    agent_starts: HashMap<PaneId, crate::app::dispatch::AgentStart>,
    /// Submitted prompts waiting for post-submission state/output evidence.
    agent_prompts: HashMap<PaneId, Vec<crate::app::dispatch::AgentPrompt>>,
    /// Throttle for re-scanning parked waiters — the scan locks each waiting
    /// pane's VT engine and rebuilds its recent text, so it runs at ~100ms,
    /// not at the render frame rate. Deadline expiry still runs every tick.
    last_output_wait_scan: Instant,
    /// Scroll offsets + scrollable regions for the two sidebar lists, so long
    /// WORKSPACES / AGENTS lists can be wheeled through.
    pub workspaces_scroll: usize,
    pub agents_scroll: usize,
    pub workspaces_area: Rect,
    pub agents_area: Rect,
    /// Explicit keyboard ownership for WORKSPACES or AGENTS.
    pub sidebar_focus: Option<SidebarListFocus>,
    /// Display-order cursors for the two built-in sidebar lists. Indexes point
    /// into the current filtered projection, never into a raw creation index.
    pub workspace_cursor: usize,
    pub agent_cursor: usize,
    /// Runtime-only text queries. They are not persisted and do not cross docks.
    pub(crate) workspace_query: crate::search::DockTextQuery,
    pub(crate) agent_query: crate::search::DockTextQuery,
    /// `/` search. It never changes the filtered projection.
    pub(crate) workspace_search: crate::search::DockTextQuery,
    pub(crate) agent_search: crate::search::DockTextQuery,
    pub(crate) file_search: crate::search::DockTextQuery,
    workspace_search_origin: Option<String>,
    agent_search_origin: Option<dock_filter::AgentSelect>,
    file_search_origin: Option<std::path::PathBuf>,
    /// Path selected by FILES search. Enter/a ignore a row that slid into the slot.
    file_located: Option<std::path::PathBuf>,
    pub(crate) workspace_search_miss: bool,
    pub(crate) agent_search_miss: bool,
    pub(crate) file_search_miss: bool,
    workspace_selected_id: Option<String>,
    agent_selected: Option<dock_filter::AgentSelect>,
    workspace_row_cache: dock_filter::RowCache<(usize, bool)>,
    agent_row_cache: dock_filter::RowCache<AgentDockTarget>,
    pub(crate) workspace_hit_ids: HashMap<usize, String>,
    pub(crate) session_hit_ids: HashMap<usize, String>,
    pub workspace_clear_rect: Option<Rect>,
    pub workspace_clear_is_search: bool,
    pub agent_clear_rect: Option<Rect>,
    pub agent_clear_is_search: bool,
    pub file_search_clear_rect: Option<Rect>,
    pub file_filter_clear_rect: Option<Rect>,
    pub file_clear_is_search: bool,
    pub diff_clear_rect: Option<Rect>,
    pub diff_clear_is_search: bool,
    /// The FILES dock (docs/38): the tree model, its scroll region, and the
    /// clickable rect per visible row (`(row index, rect)`), re-set each frame.
    pub file_tree: crate::files::FileTree,
    /// The FILES/DIFF dock owns normal-mode keys while this is set. Pane focus
    /// stays unchanged so actions and returning with Esc target the same pane.
    pub files_focused: bool,
    /// `files.tree` callers waiting for the off-loop root directory read.
    /// The targeted root prevents a workspace switch from redirecting a reply.
    pending_file_tree_api: Vec<(PathBuf, crate::ipc::api::ApiRequest)>,
    pub files_area: Rect,
    pub file_tree_rects: Vec<(usize, Rect)>,
    pub(crate) file_hit_paths: HashMap<usize, PathBuf>,
    /// FILES/DIFF header controls and DIFF list rows (docs/88).
    pub files_mode: crate::diff::FilesMode,
    pub files_mode_rects: Vec<(crate::diff::FilesMode, Rect)>,
    pub diff_row_rects: Vec<(usize, Rect)>,
    pub(crate) diff_hit_keys: HashMap<usize, crate::diff::DiffKey>,
    /// Visible source rows inside native DIFF panes. A click selects the exact
    /// stack-row identity and old/new side before note actions run.
    pub diff_source_rects: Vec<(PaneId, usize, crate::diff::DiffSide, Rect)>,
    /// Visible saved-note cards inside native DIFF panes. A left click opens
    /// that exact note in the inline editor.
    pub diff_note_rects: Vec<(PaneId, String, Rect)>,
    /// Clickable links rendered by native document previews. Rebuilt per frame.
    pub preview_link_rects: Vec<(PaneId, String, Rect)>,
    /// Pane currently owning a mouse drag that selects an annotation range.
    pub diff_note_drag: Option<PaneId>,
    pub diff: crate::diff::DiffState,
    pub diff_agent_picker: Option<crate::diff::DiffAgentPicker>,
    pub diff_menu: Option<DiffMenu>,
    /// API requests waiting for the shared off-loop FILES/DIFF status scan.
    /// Each retains the workspace root it targeted so a later workspace switch
    /// cannot redirect a parked mutation or read into a different repository.
    pending_diff_api: Vec<(PathBuf, crate::ipc::api::ApiRequest)>,
    /// Working-tree git status per path, for tinting the FILES dock (docs/38).
    /// Refreshed off-loop; empty when the tree root isn't a repo.
    pub file_git_status: HashMap<PathBuf, crate::git::local::FileStatus>,
    git_status_inflight: bool,
    last_git_status_at: Instant,
    /// When the FILES tree last re-read its on-screen directories, to catch files
    /// created or deleted outside luvus (docs/38). Gated so a huge repo isn't
    /// re-scanned every tick.
    last_file_scan_at: Instant,
    /// FILES-dock right-click menu + its modals (docs/38 FILE-6).
    pub file_menu: Option<FileMenu>,
    /// Module-dock row right-click menu (docs/52).
    pub dock_menu: Option<DockMenu>,
    pub file_prompt: Option<FilePrompt>,
    /// The path a delete-confirm modal is asking about.
    pub file_delete: Option<PathBuf>,
    /// Compact (touch) mode is active — recomputed each frame from the width
    /// (docs/18). Drives the single-pane layout and the `≡` switcher button.
    pub compact: bool,
    /// The touch **switcher** overlay is open (docs/18).
    pub switcher: bool,
    /// Keyboard cursor into the switcher's tappable rows.
    pub switcher_cursor: usize,
    /// Scroll offset (in item rows) so the switcher works with more
    /// agents/nodes than fit on a phone screen.
    pub switcher_scroll: usize,
    /// Type-to-filter query for the switcher palette (docs/65). Empty = no filter.
    pub switcher_query: String,
    /// Which section(s) the switcher lists (docs/65).
    pub switcher_scope: SwitcherScope,
    /// Each switcher row's target + clickable rect, set by the renderer.
    pub switcher_rects: Vec<(SwitcherTarget, Rect)>,
    /// The scope chips' rects (docs/65), set by the renderer for click-to-switch.
    pub switcher_scope_rects: Vec<(SwitcherScope, Rect)>,
    /// The mobile MENU button's rect, for tap hit-testing.
    pub switcher_button_rect: Option<Rect>,
    /// Previous/next pane halves of the mobile header's second row. They are
    /// present only when the active tab contains more than one pane.
    pub mobile_pane_prev_rect: Option<Rect>,
    pub mobile_pane_next_rect: Option<Rect>,
    /// The mobile navigator's explicit CLOSE button. Desktop switcher palettes
    /// do not set this geometry.
    pub switcher_close_rect: Option<Rect>,
    /// The global scrollback-search overlay (docs/63). `Some` => it owns input.
    pub search: Option<GlobalSearch>,
    /// Inline retained-output search bound to the exact PTY in scroll mode.
    pub(crate) pane_search: Option<PaneSearch>,
    /// A brief highlight of the line a search jump landed on (docs/63).
    pub search_flash: Option<SearchFlash>,
    /// Native **view panes** (docs/38 FILE-3): a leaf id maps to a non-PTY
    /// renderer here instead of a `Pane` in `panes`. Invariant: a leaf is in
    /// `panes` **xor** `views`.
    pub views: HashMap<PaneId, ViewKind>,
    /// Panes running a terminal **editor** on a file (docs/38): the pane is a
    /// real PTY (so it is in `panes`, not `views`), but the tab bar labels it
    /// with the file exactly like a read-only view tab. Deliberately not
    /// persisted — after a restart the pane is no longer that editor, so the
    /// label must not survive it. Untracked in `drop_leaf_runtime`.
    pub editor_files: HashMap<PaneId, EditorFile>,
    /// Most recently opened files, newest first, scoped by workspace folder.
    /// This is a small in-memory finder convenience and is never persisted.
    pub recent_files: VecDeque<(PathBuf, PathBuf)>,
    /// Reused single-click **preview** panes. Each workspace may own one so
    /// browsing FILES or DIFF never focuses and replaces another workspace's
    /// preview.
    pub preview_views: HashSet<PaneId>,
    /// AGENTS list filter: `true` shows only live (active) agents; `false`
    /// (the default) also shows the resumable session history.
    pub agents_active_only: bool,
    /// AGENTS scope: `true` shows only the active workspace's agents and
    /// resumable sessions; `false` (the default) shows every workspace. This is
    /// independent of `agents_active_only` — lifecycle and scope are separate
    /// axes. The chip is hidden while only one workspace is open, but the saved
    /// choice still scopes resumable history by that workspace's cwd.
    pub agents_this_workspace: bool,
    /// Last active workspace shown, to auto-reveal it on a programmatic change.
    pub last_active_ws_shown: usize,
    /// Last mouse position, for hover affordances (the session delete ✕).
    pub hover: Option<(u16, u16)>,
    /// Scroll offsets for context-menu popups that do not fit (see
    /// [`MenuScroll`]), and the geometry a wheel event hit-tests against.
    pub menu_scroll: MenuScroll,
    app_tx: Sender<AppEvent>,
    pub last_pane_area: Rect,
    /// Pixel size of one cell on the interactive display client. `0` means the
    /// host did not report it; auto-split then uses the documented 2:1 fallback.
    pub cell_width_px: u16,
    pub cell_height_px: u16,
    /// Shared with pane engines. True only while Kitty graphics are enabled
    /// and the foreground display has answered OK with a real cell size.
    pub(crate) host_draw: Arc<std::sync::atomic::AtomicBool>,
    /// `config.kitty_graphics`. Off skips the graphics parser entirely.
    kitty_pipeline: Arc<crate::terminal::kitty_graphics::KittyPipeline>,
    /// The foreground display can draw, independent of `config.kitty_graphics`.
    host_graphics_ready: bool,
    /// The client whose frame is being drawn. Passive clients do not replace
    /// the foreground answer or the shared cell size.
    render_display: Option<RenderDisplay>,
    /// Current foreground cell pair, shared before a worker starts its PTY.
    pub(crate) runtime_cells: Arc<crate::terminal::kitty_graphics::RuntimeCells>,
    // Hit-test geometry from the last render, for mouse clicks.
    pub pane_rects: Vec<(PaneId, Rect)>,
    /// Each pane's **content** rect (inside the border/title) — maps a mouse
    /// position to a grid cell for text selection.
    pub pane_content_rects: Vec<(PaneId, Rect)>,
    /// Sparse OSC 8 spans from the last interactive render. Secondary clients
    /// receive their own projection without replacing this geometry.
    pub(crate) rendered_hyperlinks: Vec<RenderedHyperlink>,
    /// When `Some`, keyboard **scroll mode** is active on this pane: plain keys
    /// scroll its scrollback (see `handle_scroll_mode_key`) instead of reaching
    /// the agent. Entered by wheel-up or `Shift+↑`; `/` starts an inline search
    /// bound to this PTY; left by `q`/typing. A Mac-friendly path that needs no
    /// `Ctrl+Space` prefix.
    pub scroll_pane: Option<PaneId>,
    /// Active pane-divider resize drag (docs/27, RESIZE-2); `None` when idle.
    pub resize_drag: Option<ResizeDrag>,
    /// Divider under the cursor, for the hover highlight (RESIZE-4).
    pub hover_divider: Option<crate::layout::Divider>,
    /// Active sidebar-edge resize drag (docs/29) — which side is being dragged;
    /// `None` when idle. Width updates live during the drag and is persisted once
    /// on release, so no `config.json` write lands on the per-event path.
    pub sidebar_resize: Option<Side>,
    /// Sidebar whose edge seam is under the cursor, for the hover highlight.
    pub hover_sidebar: Option<Side>,
    /// The draggable edge seam (`│` column) of each shown sidebar, set every frame
    /// in `render`; `None` when that sidebar is hidden. Hit-tested by
    /// `sidebar_seam_at`.
    pub left_seam: Option<Rect>,
    pub right_seam: Option<Rect>,
    /// The horizontal rule between two stacked docks: `(side, index, row)`,
    /// where `index` is the divider's position in that sidebar (the boundary
    /// between dock `index` and `index + 1`). Rebuilt every frame like the
    /// seams above, so a hidden sidebar leaves nothing here and its drag can
    /// never fire.
    pub dock_dividers: Vec<(Side, usize, u16)>,
    /// The dock divider currently being dragged, as `(side, index)`.
    pub dock_resize: Option<(Side, usize)>,
    /// The full content area (frame minus the status bar), stored so an in-flight
    /// sidebar drag can turn a cursor column into a width off the correct edge.
    pub last_main_area: Rect,
    pub tab_rects: Vec<(usize, Rect)>,
    pub tab_close_rects: Vec<(usize, Rect)>,
    pub ws_rects: Vec<(usize, Rect)>,
    /// Clickable view-selector tabs in the active git tab (Commits/Flow/…).
    pub git_section_rects: Vec<(crate::git::Section, Rect)>,
    /// The All/Active filter toggle in the AGENTS header (`bool` = active_only).
    pub agents_filter_rects: Vec<(bool, Rect)>,
    /// The "blocked in other workspaces" overflow line, paired with the first
    /// hidden blocked pane so clicking jumps to an agent the view actually hid.
    pub agents_elsewhere_rect: Option<(PaneId, Rect)>,
    pub agent_rects: Vec<(PaneId, Rect)>,
    /// Armed automation placeholders in the AGENTS dock. Their stable IDs open
    /// details on left click and an automation-safe AGENTS menu on right click
    /// when no pane exists to receive the live-agent menu.
    pub automation_rects: Vec<(String, Rect)>,
    /// Resumable-session rows in the sidebar (index into `resumable`).
    pub session_rects: Vec<(usize, Rect)>,
    /// The ✕ delete buttons on hovered resumable rows (index into `resumable`).
    pub new_ws_rect: Option<Rect>,
    /// Tab-bar scroll arrows (when tabs overflow), for mouse hit-testing.
    pub tab_prev_rect: Option<Rect>,
    pub tab_next_rect: Option<Rect>,
    /// The focused pane's ✕ close button, for mouse hit-testing.
    pub pane_close_rect: Option<Rect>,
    /// The focused pane's ⤢ zoom/restore button (docs/18): a touch-reachable
    /// equivalent of `Ctrl+Space z`, so a split can be expanded to fullscreen on
    /// a phone where there is no keyboard. Only shown when the pane is wide
    /// enough to hold it beside the ✕.
    pub pane_zoom_rect: Option<Rect>,
    /// The left sidebar's collapse/reopen toggle button, for mouse hit-testing.
    pub sidebar_toggle_rect: Option<Rect>,
    /// The right sidebar's collapse/reopen toggle button (docs/29).
    pub right_sidebar_toggle_rect: Option<Rect>,
    /// The bottom-right status-line version, clickable to open the changelog modal.
    pub version_rect: Option<Rect>,
    /// Bounds of the changelog popup. Used to distinguish harmless clicks in
    /// its content from clicks on the dimmed backdrop that dismiss it.
    pub changelog_modal_rect: Option<Rect>,
    /// The changelog modal's close button, for mouse hit-testing.
    pub changelog_close_rect: Option<Rect>,
    /// The changelog modal's "check for updates" button. `None` when the modal is
    /// shut, and also when the title row is too narrow to hold it.
    pub changelog_check_rect: Option<Rect>,
    /// Clickable links on the changelog modal's **visible** rows: commit and PR
    /// refs from the notes, plus the "read it all on luvus.dev" row at the end.
    /// Rebuilt each frame from the rows actually on screen, so scrolling a link
    /// out of view takes its click target with it.
    pub changelog_link_rects: Vec<(Rect, String)>,
    /// Copyable installer/update command rows at the top of the changelog modal.
    /// Each hit stores the exact untruncated command written to the clipboard.
    pub changelog_copy_rects: Vec<(Rect, String)>,
    /// Cached display rows for the changelog modal, keyed by `(body width, theme
    /// name)`. Flattening the notes into wrapped, styled rows allocates, and the
    /// modal redraws every frame — so it is built once per open and reused until
    /// the modal is resized or the theme changes under it.
    pub changelog_rows: Option<(u16, String, Vec<crate::ui::changelog::Row>)>,
    // Settings modal hit-test geometry (populated by render when the modal is open).
    pub settings_icon_rect: Option<Rect>,
    pub settings_close_rect: Option<Rect>,
    pub settings_modal_rect: Option<Rect>,
    pub settings_tab_rects: Vec<(SettingsTab, Rect)>,
    pub settings_ctl_rects: Vec<(usize, Rect)>,
    /// Right-aligned remove actions for installed theme rows. Store the stable
    /// theme ID rather than its registry index so a reload cannot retarget a click.
    pub settings_theme_remove_rects: Vec<(String, Rect)>,
    /// Installed themes with an off-loop uninstall worker in flight. An optional
    /// `(previous theme, selection revision)` restores an automatically replaced
    /// active theme only when the user has not selected another theme meanwhile.
    pub(crate) pending_theme_uninstalls: HashMap<String, Option<(String, u64)>>,
    /// Pending removals waiting for configuration persistence, not worker completion.
    pub(crate) deferred_theme_uninstalls: Vec<String>,
    pub(crate) theme_selection_revision: u64,
    /// Slider arrows in the modal: (control index, ±1 direction, rect).
    pub settings_arrow_rects: Vec<(usize, i32, Rect)>,
    /// Installed modules (docs/13) and the ring buffer of their command logs.
    pub modules: crate::module::ModuleRegistry,
    /// Per-server credentials injected only into processes Luvus starts for each
    /// module. Public API owner fields are accepted only with the matching token.
    pub(crate) module_tokens: HashMap<String, String>,
    pub module_logs: Vec<crate::module::ModuleCommandLog>,
    /// Live module panes by pane id, untracked automatically on close (MOD-2).
    pub module_panes: HashMap<PaneId, crate::module::ModulePaneRecord>,
    /// Modules whose `[[startup]]` hooks have already run this process, so a
    /// re-entrant call (link, enable, socket-ready) can't run them twice.
    pub module_startup_done: std::collections::HashSet<String>,
    /// The module-settings row being edited in Settings → Modules, if any.
    pub module_setting_edit: Option<ModuleSettingEdit>,
}

/// The inline text prompt for a `type = "string"` module setting (docs/13 §3.6).
/// Number/bool/enum settings are stepped with the `‹ ›` arrows instead.
pub struct ModuleSettingEdit {
    pub module_id: String,
    pub key: String,
    pub title: String,
    pub buffer: String,
    pub secret: bool,
}

/// One publisher credential per registered module, valid for this server's
/// lifetime. Every registered module gets one regardless of its enabled state,
/// so toggling a module cannot strand a still-running module process with a
/// stale token. Authorization is enforced per request against `is_runnable()`.
fn module_tokens_for(
    modules: &crate::module::ModuleRegistry,
) -> Result<HashMap<String, String>, String> {
    modules
        .modules
        .iter()
        .map(|module| crate::terminal::backend::random_id().map(|token| (module.id.clone(), token)))
        .collect()
}

fn child_appearance(
    registry: &crate::theme::ThemeRegistry,
    theme_id: &str,
    theme: &Theme,
    probed: Option<crate::terminal::appearance::PaneAppearance>,
) -> crate::terminal::appearance::PaneAppearance {
    let declared = registry
        .get(theme_id)
        .map(|entry| entry.appearance)
        .unwrap_or(crate::theme::format::Appearance::Dark);
    crate::terminal::appearance::PaneAppearance::resolve(theme.mantle, declared, probed)
}

/// Result of publishing a title from one program-status and OSC 0/2 snapshot.
pub(crate) struct ConsistentTitleSync {
    pub presentation_changed: bool,
    /// The title subscribers and the sidebar actually show changed. A spinner
    /// frame that strips to the same text does not set this.
    pub displayed_title_changed: bool,
}

fn displayed_agent_title(title: String) -> Option<String> {
    let title = title
        .chars()
        .take(160)
        .map(|character| {
            if character.is_whitespace() || character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    let title = title.trim();
    (!title.is_empty()).then(|| title.to_string())
}

impl App {
    pub fn new(cols: u16, rows: u16, app_tx: Sender<AppEvent>) -> Result<App> {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        let name = ws_name(&cwd);

        let config = crate::config::load();
        let host_draw = Arc::new(std::sync::atomic::AtomicBool::new(false));
        crate::terminal::kitty_graphics::install_host_draw(host_draw.clone());
        let kitty_pipeline = Arc::new(crate::terminal::kitty_graphics::KittyPipeline::new(
            config.kitty_graphics,
        ));
        crate::terminal::kitty_graphics::install_kitty_pipeline(kitty_pipeline.clone());
        let runtime_cells = Arc::new(crate::terminal::kitty_graphics::RuntimeCells::default());
        crate::terminal::kitty_graphics::install_runtime_source(runtime_cells.clone());
        crate::terminal::program_resume::set_enabled(config.session.program_resume);
        let config_baseline = config.clone();
        let files_show_hidden = config.layout.files_show_hidden;
        let agents_active_only = config.agents_active_only;
        let agents_this_workspace = config.agents_this_workspace;
        crate::layout::set_gaps(config.layout.col_gap, config.layout.row_gap);
        let theme_registry = crate::theme::ThemeRegistry::load();
        let theme = theme_registry.theme_or_default(&config.theme);
        let pane_appearance = child_appearance(&theme_registry, &config.theme, &theme, None);
        let catalog = crate::i18n::by_code(&config.language);
        crate::terminal::kitty_graphics::set_hidden_image_marker(catalog.image_hidden);
        let sidebars = Sidebars::from_config(&config.sidebars());
        let shell = crate::platform::resolve_shell(&config.shell);
        let keymap = keys::build_keymap(&config.keybindings);
        let direct_keymap = keys::build_direct_keymap(&config.direct_keybindings);
        let prefix = keys::PrefixSpec::parse(&config.prefix).unwrap_or_default();
        let modules = crate::module::registry::load();
        let module_tokens = module_tokens_for(&modules).map_err(anyhow::Error::msg)?;
        let mut bar = crate::bar::BarState::default();
        bar.sync_modules(&modules);

        let id = PaneId::alloc();
        let pane = Pane::spawn(
            id,
            cols,
            rows,
            cwd.clone(),
            app_tx.clone(),
            None,
            &shell,
            config.scrollback_bytes(),
            pane_appearance,
        )?;
        let command = pane.command.clone();
        let mut panes = HashMap::new();
        panes.insert(id, pane);
        let backend_server_generation =
            crate::terminal::backend::random_id().map_err(anyhow::Error::msg)?;
        let backend_terminal_index = panes
            .iter()
            .filter_map(|(pane_id, pane)| {
                pane.terminal_runtime()
                    .map(|runtime| (runtime.terminal_id, *pane_id))
            })
            .collect();
        let mut status = HashMap::new();
        status.insert(id, PaneStatus::new(command));

        let mut app = App {
            pending_pty_exits: HashMap::new(),
            finalizing_pty_exit: None,
            panes,
            backend_server_generation,
            backend_terminal_index,
            backend_labels: HashMap::new(),
            backend_non_restorable: HashSet::new(),
            automation_worker_panes: HashSet::new(),
            automation_worker_ended: HashMap::new(),
            automation_scan_sessions: HashMap::new(),
            automation_run_sessions: HashMap::new(),
            automation_reused_panes: HashMap::new(),
            proc_child_started: HashMap::new(),
            resume_watches: HashSet::new(),
            resume_jobs: HashMap::new(),
            resume_saves: Vec::new(),
            resume_removal_hold: HashSet::new(),
            pending_native_resume: HashMap::new(),
            backend_published_revisions: HashMap::new(),
            backend_revision_waits: HashMap::new(),
            last_backend_wait_scan: Instant::now(),
            status,
            manifests: crate::detect::Manifests::load(&crate::persist::ensure_manifests_dir()),
            editors: crate::platform::editor_choices(),
            workspaces: vec![Workspace {
                id: crate::ids::public_id("workspace"),
                name,
                worktree: worktree_membership(&cwd),
                cwd,
                branch: None,
                git_ahead_behind: None,
                pinned: false,
                tabs: vec![Tab::panes(TileLayout::new(id))],
                active_tab: 0,
            }],
            active_ws: 0,
            closed_workspace_paths: Vec::new(),
            theme,
            pane_appearance,
            probed_appearance: None,
            host_terminal_colors: None,
            followed_theme: None,
            theme_registry,
            catalog,
            config,
            config_baseline,
            config_persistence: config_persistence::ConfigPersistence::default(),
            io_jobs: io_jobs::IoJobs::default(),
            worktree_deletes_inflight: HashMap::new(),
            worktree_provider_inflight: false,
            pending_worktree_provider: None,
            ready_worktree_provider: None,
            automation_persistence: automation_persistence::AutomationPersistence::default(),
            file_metadata_inflight: false,
            file_metadata_cursor: 0,
            file_mutation_inflight: false,
            session_save_inflight: false,
            keymap,
            direct_keymap,
            forwarded_key_presses: HashMap::new(),
            ui_repeat_leases: HashMap::new(),
            input_client_id: None,
            replaying_ui_repeat: false,
            focus_history_back: Vec::new(),
            focus_history_forward: Vec::new(),
            prefix,
            agent_names: HashMap::new(),
            settings: None,
            commander: None,
            commander_area: None,
            commander_height: COMMANDER_DEFAULT_HEIGHT,
            commander_resize: false,
            picker: None,
            picker_rects: Vec::new(),
            help_open: false,
            help_scroll: 0,
            help_scroll_max: 0,
            changelog_open: false,
            changelog_scroll: 0,
            update_available: None,
            cmd_inspect: None,
            pane_title_rects: Vec::new(),
            worktree_prompt: None,
            worktree_prompt_rect: None,
            worktree_open: None,
            worktree_open_generation: 0,
            picker_go_to_generation: 0,
            picker_go_to_inflight: false,
            picker_go_to_rescan: None,
            worktree_open_rects: Vec::new(),
            tab_rename: None,
            tab_menu: None,
            ws_menu: None,
            worktree_delete: None,
            pane_menu: None,
            agent_menu: None,
            session_menu: None,
            session_delete_confirm: None,
            pinned_agents: std::collections::HashSet::new(),
            ws_rename: None,
            pane_rename: None,
            modal_commit_rect: None,
            modal_cancel_rect: None,
            worktree_repo: None,
            worktree_error: None,
            mode: Mode::Normal,
            pane_navigation: None,
            sidebars,
            client_shell_dock_rows: 0,
            client_shell_dock_leading: false,
            client_shell_dock_indent_workspaces: false,
            client_machine_capable: false,
            client_shell_owns_workspaces: false,
            client_shell_owns_session_chrome: false,
            client_sidebar_input: false,
            client_files_visible: false,
            client_shell_dock_rect: None,
            module_docks: std::collections::HashMap::new(),
            module_dock_rects: Vec::new(),
            bar,
            zoomed: false,
            should_quit: false,
            server_mode: false,
            session_dirty: true,
            events: api::new_bus(),
            orch: crate::orch::OrchState::load(),
            task_gates_inflight: HashMap::new(),
            task_gate_generation: 0,
            automation: crate::automation::AutomationState::load(),
            orch_scroll: 0,
            orch_view: OrchView::Tasks,
            orch_flow_mode: crate::orch::TaskWorkerMode::Worktree,
            orch_cursor: 0,
            orch_automation_cursor: 0,
            orch_form: None,
            orch_start: None,
            orch_detail: None,
            orch_detail_scroll: 0,
            orch_automation_preview: Vec::new(),
            orch_last_agent: 0,
            orch_area: Rect::ZERO,
            orch_hits: Vec::new(),
            orch_menu: None,
            orch_last_click: None,
            mission_scroll: 0,
            mission_cursor: 0,
            mission_scope: crate::mission::MissionScope::Workspace,
            mission_scope_rects: Vec::new(),
            mission_automation_rects: Vec::new(),
            mission_row_rects: Vec::new(),
            mission_refresh_rect: None,
            mission_area: Rect::ZERO,
            mission_rows: Vec::new(),
            mission_detail: None,
            mission_answer: None,
            mission_burn: None,
            mission_last_cost: None,
            agent_usage: std::collections::HashMap::new(),
            mission_usage_attempted: HashSet::new(),
            reported_usage: std::collections::HashMap::new(),
            usage_mtimes: std::collections::HashMap::new(),
            last_cursor: None,
            detach_requested: false,
            pending_session_switch: None,
            pending_machine_selector: false,
            pending_machine_create: false,
            pending_machine_catalog_revision: None,
            named_session_menu: None,
            named_session_cache: Vec::new(),
            pending_named_session_actions: HashMap::new(),
            named_session_slot_rect: None,
            named_session_button_rect: None,
            named_session_menu_rect: None,
            named_session_close_rect: None,
            named_session_row_rects: Vec::new(),
            named_session_generation: 0,
            persist_session_now: false,
            force_redraw: false,
            pending_notify: Vec::new(),
            pending_sound: None,
            selection: None,
            selection_clear_at: None,
            copy_mode: None,
            mouse_grab: None,
            suppressed_mouse_buttons: 0,
            pending_clipboard: None,
            pending_open_url: None,
            link_scan_at: None,
            hover_link: None,
            link_press: None,
            last_left_click: None,
            dbl_click_release: false,
            toast: None,
            downsample: false,
            last_cwd_at: Instant::now(),
            cwd_scan_inflight: false,
            cwd_git_hits: HashMap::new(),
            resumable: Vec::new(),
            agent_title_panes: HashMap::new(),
            agent_title_sessions: HashMap::new(),
            sessions_scan_inflight: false,
            proc_commands: HashMap::new(),
            proc_scan_unavailable: false,
            runtime_clients_attached: false,
            proc_scan_inflight: false,
            proc_scan_requested: false,
            proc_scan_demand_inflight: false,
            proc_scan_requested_panes: HashSet::new(),
            proc_scan_demand_panes_inflight: HashSet::new(),
            proc_scan_failure_retries: 0,
            dismissed_sessions: HashSet::new(),
            last_sessions_at: Instant::now(),
            mission_usage_requested: None,
            mission_usage_queued: std::collections::VecDeque::new(),
            mission_usage_inflight: None,
            mission_usage_next_id: 1,
            mission_usage_completed_id: 0,
            mission_usage_completed_at: None,
            mission_active_workspace: None,
            last_proc_at: Instant::now(),
            runtime_cwd_dirty: false,
            runtime_cwd_dirty_panes: HashSet::new(),
            runtime_proc_dirty: false,
            runtime_sessions_dirty: false,
            last_detect_at: Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now),
            detection_dirty: HashSet::new(),
            last_detection_audit_at: Instant::now()
                .checked_sub(Duration::from_secs(2))
                .unwrap_or_else(Instant::now),
            detection_extractions: 0,
            detection_skips: 0,
            detection_panes_considered: 0,
            detection_full_fleet_audits: 0,
            detection_audit_recoveries: 0,
            output_waits: HashMap::new(),
            agent_waits: HashMap::new(),
            agent_starts: HashMap::new(),
            agent_prompts: HashMap::new(),
            last_output_wait_scan: Instant::now(),
            workspaces_scroll: 0,
            agents_scroll: 0,
            agents_active_only,
            agents_this_workspace,
            workspaces_area: Rect::ZERO,
            agents_area: Rect::ZERO,
            sidebar_focus: None,
            workspace_cursor: 0,
            agent_cursor: 0,
            workspace_query: crate::search::DockTextQuery::default(),
            agent_query: crate::search::DockTextQuery::default(),
            workspace_search: crate::search::DockTextQuery::default(),
            agent_search: crate::search::DockTextQuery::default(),
            file_search: crate::search::DockTextQuery::default(),
            workspace_search_origin: None,
            agent_search_origin: None,
            file_search_origin: None,
            file_located: None,
            workspace_search_miss: false,
            agent_search_miss: false,
            file_search_miss: false,
            workspace_selected_id: None,
            agent_selected: None,
            workspace_row_cache: dock_filter::RowCache::default(),
            agent_row_cache: dock_filter::RowCache::default(),
            workspace_hit_ids: HashMap::new(),
            session_hit_ids: HashMap::new(),
            workspace_clear_rect: None,
            workspace_clear_is_search: false,
            agent_clear_rect: None,
            agent_clear_is_search: false,
            file_search_clear_rect: None,
            file_filter_clear_rect: None,
            file_clear_is_search: false,
            diff_clear_rect: None,
            diff_clear_is_search: false,
            // Rooted at nothing; the first detect tick re-roots it to the active
            // node (set_root is a no-op when already correct).
            file_tree: {
                // Start from the persisted show-hidden choice (docs/38). Read
                // from a hoisted local, since `config` is moved into its own
                // field above before this initializer runs.
                let mut t = crate::files::FileTree::new(std::path::PathBuf::new());
                t.show_hidden = files_show_hidden;
                t
            },
            files_focused: false,
            pending_file_tree_api: Vec::new(),
            files_area: Rect::ZERO,
            file_tree_rects: Vec::new(),
            file_hit_paths: HashMap::new(),
            files_mode: crate::diff::FilesMode::Files,
            files_mode_rects: Vec::new(),
            diff_row_rects: Vec::new(),
            diff_hit_keys: HashMap::new(),
            diff_source_rects: Vec::new(),
            diff_note_rects: Vec::new(),
            preview_link_rects: Vec::new(),
            diff_note_drag: None,
            diff: crate::diff::DiffState::default(),
            diff_agent_picker: None,
            diff_menu: None,
            pending_diff_api: Vec::new(),
            runtime_cells,
            views: HashMap::new(),
            editor_files: HashMap::new(),
            recent_files: VecDeque::new(),
            preview_views: HashSet::new(),
            file_git_status: HashMap::new(),
            git_status_inflight: false,
            last_git_status_at: Instant::now()
                .checked_sub(Duration::from_secs(10))
                .unwrap_or_else(Instant::now),
            last_file_scan_at: Instant::now()
                .checked_sub(Duration::from_secs(10))
                .unwrap_or_else(Instant::now),
            file_menu: None,
            dock_menu: None,
            file_prompt: None,
            file_delete: None,
            compact: false,
            switcher: false,
            search: None,
            pane_search: None,
            search_flash: None,
            switcher_cursor: 0,
            switcher_scroll: 0,
            switcher_query: String::new(),
            switcher_scope: SwitcherScope::All,
            switcher_rects: Vec::new(),
            switcher_scope_rects: Vec::new(),
            switcher_button_rect: None,
            mobile_pane_prev_rect: None,
            mobile_pane_next_rect: None,
            switcher_close_rect: None,
            last_active_ws_shown: 0,
            hover: None,
            menu_scroll: MenuScroll::default(),
            app_tx,
            last_pane_area: Rect::ZERO,
            cell_width_px: 0,
            cell_height_px: 0,
            host_draw,
            kitty_pipeline,
            host_graphics_ready: false,
            render_display: None,
            pane_rects: Vec::new(),
            pane_content_rects: Vec::new(),
            rendered_hyperlinks: Vec::new(),
            scroll_pane: None,
            resize_drag: None,
            hover_divider: None,
            sidebar_resize: None,
            hover_sidebar: None,
            left_seam: None,
            right_seam: None,
            dock_dividers: Vec::new(),
            dock_resize: None,
            last_main_area: Rect::ZERO,
            tab_rects: Vec::new(),
            ws_rects: Vec::new(),
            git_section_rects: Vec::new(),
            agents_filter_rects: Vec::new(),
            agents_elsewhere_rect: None,
            agent_rects: Vec::new(),
            automation_rects: Vec::new(),
            session_rects: Vec::new(),
            tab_close_rects: Vec::new(),
            new_ws_rect: None,
            tab_prev_rect: None,
            tab_next_rect: None,
            pane_close_rect: None,
            pane_zoom_rect: None,
            sidebar_toggle_rect: None,
            right_sidebar_toggle_rect: None,
            version_rect: None,
            changelog_modal_rect: None,
            changelog_close_rect: None,
            changelog_check_rect: None,
            changelog_link_rects: Vec::new(),
            changelog_copy_rects: Vec::new(),
            changelog_rows: None,
            settings_icon_rect: None,
            settings_close_rect: None,
            settings_modal_rect: None,
            settings_tab_rects: Vec::new(),
            settings_ctl_rects: Vec::new(),
            settings_theme_remove_rects: Vec::new(),
            pending_theme_uninstalls: HashMap::new(),
            deferred_theme_uninstalls: Vec::new(),
            theme_selection_revision: 0,
            settings_arrow_rects: Vec::new(),
            modules,
            module_tokens,
            module_logs: Vec::new(),
            module_panes: HashMap::new(),
            module_startup_done: std::collections::HashSet::new(),
            module_setting_edit: None,
        };
        // A fresh start still loads `orch.json` — its pane bindings belong to a
        // previous server run, so rebind/clear them (same as `from_snapshot`).
        app.orch_reconcile();
        app.refresh_core_bar_widgets();
        app.mark_runtime_scans_dirty();
        Ok(app)
    }

    /// Restore the saved session, or start fresh if there is none / it fails.
    pub fn restore_or_new(cols: u16, rows: u16, app_tx: Sender<AppEvent>) -> Result<App> {
        if let Some(snap) = persist::load() {
            if let Some(mut app) = App::from_snapshot(snap, app_tx.clone()) {
                // Kick off the async fetch for any restored git tabs.
                app.refetch_git_tabs();
                app.mark_runtime_scans_dirty();
                return Ok(app);
            }
        }
        App::new(cols, rows, app_tx)
    }

    fn from_snapshot(mut snap: SessionSnapshot, app_tx: Sender<AppEvent>) -> Option<App> {
        let config = crate::config::load();
        let host_draw = Arc::new(std::sync::atomic::AtomicBool::new(false));
        crate::terminal::kitty_graphics::install_host_draw(host_draw.clone());
        let kitty_pipeline = Arc::new(crate::terminal::kitty_graphics::KittyPipeline::new(
            config.kitty_graphics,
        ));
        crate::terminal::kitty_graphics::install_kitty_pipeline(kitty_pipeline.clone());
        let runtime_cells = Arc::new(crate::terminal::kitty_graphics::RuntimeCells::default());
        crate::terminal::kitty_graphics::install_runtime_source(runtime_cells.clone());
        crate::terminal::program_resume::set_enabled(config.session.program_resume);
        // Opting out must also reject content written by an older run. Mark the
        // restored app for an immediate save so the on-disk snapshot is scrubbed
        // while layout and native agent resume metadata remain intact.
        let mut scrub_snapshot = !config.session.persist_pane_screen && snap.discard_pane_screens();
        let config_baseline = config.clone();
        let files_show_hidden = config.layout.files_show_hidden;
        let agents_active_only = config.agents_active_only;
        let agents_this_workspace = config.agents_this_workspace;
        let theme_registry = crate::theme::ThemeRegistry::load();
        let theme = theme_registry.theme_or_default(&config.theme);
        let pane_appearance = child_appearance(&theme_registry, &config.theme, &theme, None);
        let keymap = keys::build_keymap(&config.keybindings);
        let direct_keymap = keys::build_direct_keymap(&config.direct_keybindings);
        let prefix = keys::PrefixSpec::parse(&config.prefix).unwrap_or_default();
        let shell = crate::platform::resolve_shell(&config.shell);
        let history_budget_bytes = config.scrollback_bytes();
        let modules = crate::module::registry::load();
        let module_tokens = module_tokens_for(&modules).ok()?;
        let mut panes = HashMap::new();
        let mut status = HashMap::new();
        let mut module_panes: HashMap<PaneId, crate::module::ModulePaneRecord> = HashMap::new();
        let mut views: HashMap<PaneId, ViewKind> = HashMap::new();
        let mut restored_names: Vec<(String, PaneId)> = Vec::new();
        let mut restored_backend_labels: Vec<(PaneId, String)> = Vec::new();
        let mut automation_worker_panes = HashSet::new();
        let mut pending_native_resume = HashMap::new();
        let mut resume_watches = HashSet::new();
        let mut workspaces = Vec::new();
        for ws in snap.workspaces {
            let mut tabs = Vec::new();
            for tab in ws.tabs {
                // A git tab (docs/17): re-create the dashboard (no real panes) if
                // the folder is still a repo; it's re-fetched after the app is
                // built. If the folder is no longer a repo, the tab is dropped.
                if tab.git {
                    if crate::git::local::is_repo(&ws.cwd) {
                        let view = crate::git::GitView::new(ws.cwd.clone());
                        let placeholder = PaneId::alloc();
                        tabs.push(Tab {
                            id: tab.id.clone(),
                            layout: TileLayout::new(placeholder),
                            git: Some(Box::new(view)),
                            orch: false,
                            mission: false,
                            name: None,
                        });
                    }
                    continue;
                }
                // An orchestration board (docs/22): re-create the placeholder tab;
                // its data lives in this session's `orch.json` ledger, loaded already.
                if tab.orch {
                    let placeholder = PaneId::alloc();
                    tabs.push(Tab {
                        id: tab.id.clone(),
                        layout: TileLayout::new(placeholder),
                        git: None,
                        orch: true,
                        mission: false,
                        name: None,
                    });
                    continue;
                }
                // A Mission Control dashboard (docs/54): re-create the placeholder
                // tab; its agent/usage data is re-derived, nothing was stored.
                if tab.mission {
                    let placeholder = PaneId::alloc();
                    tabs.push(Tab {
                        id: tab.id.clone(),
                        layout: TileLayout::new(placeholder),
                        git: None,
                        orch: false,
                        mission: true,
                        name: None,
                    });
                    continue;
                }
                let mut remap = HashMap::new();
                for (raw, ps) in &tab.panes {
                    let id = PaneId::alloc();
                    // Re-attach the pane's live name to its new id (docs: names are
                    // pane-keyed and pane ids are reallocated each run).
                    if let Some(nm) = &ps.name {
                        restored_names.push((nm.clone(), id));
                    }
                    // A file-view leaf (docs/38 FILE-3): rebuild the view and
                    // re-read the file off-loop; no PTY is spawned.
                    if let Some(path) = &ps.file {
                        let mut view = crate::files::FileView::new(path.clone());
                        // The read spawned below is this view's first, so it
                        // carries token 1 and the view waits for exactly that.
                        // (0 stays "nothing scheduled", which matches nothing.)
                        view.read_token = 1;
                        views.insert(id, ViewKind::File(view));
                        let tx = app_tx.clone();
                        let p = path.clone();
                        std::thread::spawn(move || {
                            let load = crate::files::read_file(&p);
                            let _ = tx.send(crate::event::AppEvent::FileRead {
                                id,
                                path: p,
                                token: 1,
                                load,
                            });
                        });
                        remap.insert(*raw, id);
                        continue;
                    }
                    // Explicit document previews restore as native views and
                    // re-parse from current source on one transient worker.
                    if let Some(preview) = &ps.preview {
                        let mut view = crate::files::preview::DocumentView::new(
                            preview.path.clone(),
                            preview.kind,
                        );
                        view.read_token = 1;
                        view.scroll = preview.scroll;
                        views.insert(id, ViewKind::Preview(view));
                        let tx = app_tx.clone();
                        let path = preview.path.clone();
                        let kind = preview.kind;
                        std::thread::spawn(move || {
                            let load = crate::files::preview::read(&path, kind);
                            let _ = tx.send(crate::event::AppEvent::PreviewRead {
                                id,
                                path,
                                kind,
                                token: 1,
                                load,
                            });
                        });
                        remap.insert(*raw, id);
                        continue;
                    }
                    // A DIFF leaf restores only its specification and display
                    // state. Current patch content is fetched again off-loop.
                    if let Some(spec) = &ps.diff {
                        let context_lines = spec.context_lines.min(crate::diff::MAX_CONTEXT_LINES);
                        let mut view = crate::diff::DiffView::new(
                            spec.root.clone(),
                            spec.key.clone(),
                            spec.preference,
                            context_lines,
                            spec.show_line_numbers,
                            spec.wrap,
                        );
                        view.request_token = 1;
                        view.scroll = spec.scroll;
                        view.selected = spec.selected;
                        view.selected_side = spec.selected_side;
                        view.horizontal = spec.horizontal;
                        views.insert(id, ViewKind::Diff(Box::new(view)));
                        let tx = app_tx.clone();
                        let root = spec.root.clone();
                        let file = crate::diff::DiffFile {
                            key: spec.key.clone(),
                            status: spec.status,
                            additions: None,
                            deletions: None,
                            binary: false,
                            unresolved_notes: 0,
                            viewed_fingerprint: None,
                            fingerprint: String::new(),
                        };
                        let context = context_lines;
                        let provider = config.layout.diff_provider;
                        std::thread::spawn(move || {
                            let result = crate::diff::provider::load(
                                &root, &file, context, provider,
                            )
                            .map(|diff| {
                                let diff = std::sync::Arc::new(diff);
                                crate::diff::LoadedDiff::prepare(diff, Vec::new())
                            });
                            let _ = tx.send(crate::event::AppEvent::DiffLoaded {
                                id,
                                token: 1,
                                result,
                            });
                        });
                        remap.insert(*raw, id);
                        continue;
                    }
                    // Resume the native agent session captured at save time (a
                    // precise hook report, or one discovered from the agent's
                    // on-disk store keyed by cwd — see `persist::snapshot`).
                    // PowerShell and supported POSIX shells start the
                    // resumed command after their own startup files. Nothing
                    // is typed into the PTY before the shell is ready.
                    // Re-apply the launch flags captured at save time (docs/62),
                    // unless Settings → General turns that off.
                    // A scheduled worker never resumes, even from a snapshot
                    // that still names a session for it.
                    let agent_session = ps.agent_session.as_ref().filter(|_| !ps.automation_worker);
                    // A usable OSC 7577 launch replaces guessed agent or shell
                    // resume. A hint that cannot be launched leaves the native
                    // agent session in place.
                    let program_record = ps
                        .program_resume
                        .as_ref()
                        .filter(|_| config.session.program_resume && !ps.automation_worker);
                    let program_launch = program_record.and_then(|record| {
                        crate::terminal::program_resume::launch_plan(record, &ps.cwd)
                    });
                    // Keep the native session available even when an OSC plan
                    // exists. It is the fallback if that program fails to spawn,
                    // and it stays unused when the program starts.
                    let resume = agent_session.and_then(|(agent, sid)| {
                        crate::agent::resume_for(
                            agent,
                            sid,
                            ps.agent_launch.as_deref(),
                            config.resume_launch_flags,
                            &shell,
                        )
                    });
                    let resume_argv = resume.as_deref().and_then(|r| {
                        crate::platform::shell_run_then_interactive(&shell, r.trim())
                    });
                    let mut program_started = false;
                    // A module pane re-runs its entrypoint if the module is still
                    // installed + runnable; otherwise it falls back to a shell.
                    let restored = ps.module.as_ref().and_then(|(mid, ep)| {
                        restore_module_pane(
                            (&modules, &module_tokens),
                            mid,
                            ep,
                            id,
                            &app_tx,
                            history_budget_bytes,
                            pane_appearance,
                        )
                    });
                    let (pane, module_rec) = match restored {
                        Some((p, rec)) => (p, Some(rec)),
                        None => {
                            // Resolve a usable cwd before handing the shell to
                            // the deferred worker. Session loading must not wait
                            // for macOS/Linux/Windows PTY allocation, which can
                            // occasionally stall inside the OS. The saved screen
                            // is still replayed synchronously for the first frame.
                            let home = crate::platform::home_dir().unwrap_or_default();
                            let mut cwd_candidates = Vec::new();
                            for candidate in [&ps.cwd, &ws.cwd, &home] {
                                if candidate.is_dir() && !cwd_candidates.contains(candidate) {
                                    cwd_candidates.push(candidate.clone());
                                }
                            }
                            let Some((cwd, fallback_cwds)) = cwd_candidates.split_first() else {
                                continue;
                            };

                            let spawn_native_or_shell = |screen: Option<&str>| match &resume_argv {
                                Some(argv) => Pane::spawn_shell_with_deferred(
                                    id,
                                    80,
                                    24,
                                    cwd.clone(),
                                    fallback_cwds,
                                    app_tx.clone(),
                                    screen,
                                    &shell,
                                    argv,
                                    &[],
                                    Vec::new(),
                                    None,
                                    None,
                                    history_budget_bytes,
                                    pane_appearance,
                                )
                                .ok(),
                                None => Some(Pane::spawn_restored(
                                    id,
                                    80,
                                    24,
                                    cwd.clone(),
                                    fallback_cwds,
                                    app_tx.clone(),
                                    screen,
                                    &shell,
                                    history_budget_bytes,
                                    pane_appearance,
                                )),
                            };
                            let program = program_launch.as_ref().and_then(|launch| {
                                use crate::terminal::program_resume::{
                                    foreground_resume, ResumeLaunchMode,
                                };
                                let pane = match &launch.mode {
                                    ResumeLaunchMode::Direct(argv) => Pane::spawn_program_deferred(
                                        id,
                                        80,
                                        24,
                                        launch.cwd.clone(),
                                        &cwd_candidates,
                                        app_tx.clone(),
                                        ps.screen.as_deref(),
                                        argv,
                                        Some(&shell),
                                        resume_argv.as_deref(),
                                        history_budget_bytes,
                                        pane_appearance,
                                    )
                                    .ok()?,
                                    ResumeLaunchMode::Shell(argv) => {
                                        let prepared = foreground_resume(
                                            &shell,
                                            argv,
                                            &launch.cwd,
                                            resume.as_deref().map(|text| (text, cwd.as_path())),
                                        )?;
                                        let pane = Pane::spawn_shell_with_deferred(
                                            id,
                                            80,
                                            24,
                                            launch.cwd.clone(),
                                            &[],
                                            app_tx.clone(),
                                            ps.screen.as_deref(),
                                            &shell,
                                            &prepared.argv,
                                            &prepared.extra_env,
                                            prepared.cleanup,
                                            Some(&cwd_candidates),
                                            resume_argv.as_deref(),
                                            history_budget_bytes,
                                            pane_appearance,
                                        )
                                        .ok()?;
                                        pane.resume()
                                            .lock()
                                            .ok()?
                                            .track_foreground_marker(prepared.live_path);
                                        pane
                                    }
                                };
                                pane.resume()
                                    .lock()
                                    .ok()?
                                    .install_private(program_record?.clone());
                                Some(pane)
                            });
                            program_started = program.is_some();
                            if program_started {
                                resume_watches.insert(id);
                            }
                            let Some(pane) =
                                program.or_else(|| spawn_native_or_shell(ps.screen.as_deref()))
                            else {
                                continue;
                            };
                            (pane, None)
                        }
                    };

                    if let Some(rec) = module_rec {
                        module_panes.insert(id, rec);
                    }
                    let cmd = pane.command.clone();
                    let mut st = PaneStatus::new(cmd);
                    if let Some((agent, sid)) = agent_session {
                        st.agent = agent.clone();
                        st.agent_session = Some(AgentSession {
                            agent: agent.clone(),
                            session_id: sid.clone(),
                        });
                        if resume_argv.is_none() && !module_panes.contains_key(&id) {
                            if let Some(text) = resume {
                                if program_started {
                                    pending_native_resume.insert(id, text);
                                } else {
                                    pane.send(text.as_bytes());
                                }
                            }
                        }
                    }
                    if ps.program_resume.is_some() {
                        // Even a disabled or unusable hint may still be on disk.
                        scrub_snapshot |= !program_started;
                        if let Ok(mut resume) = pane.resume().lock() {
                            resume.may_be_saved = true;
                        }
                    }
                    panes.insert(id, pane);
                    status.insert(id, st);
                    if ps.automation_worker {
                        automation_worker_panes.insert(id);
                    }
                    if let Some(label) = &ps.backend_label {
                        if !label.is_empty()
                            && label.len() <= crate::terminal::backend::MAX_TITLE_BYTES
                            && !label.chars().any(char::is_control)
                        {
                            restored_backend_labels.push((id, label.clone()));
                        }
                    }
                    remap.insert(*raw, id);
                }
                // A tree that references panes that failed to restore (or is
                // corrupt) drops only THIS tab — its surviving panes are
                // cleaned up and every other tab/workspace is kept, instead of
                // discarding the user's entire session.
                match TileLayout::from_tree(&tab.tree, &remap, tab.focus) {
                    Some(layout) => {
                        let mut t = Tab::panes(layout);
                        t.id = tab.id.clone();
                        t.name = tab.name.clone();
                        tabs.push(t);
                    }
                    None => {
                        for id in remap.values() {
                            panes.remove(id);
                            status.remove(id);
                            module_panes.remove(id);
                        }
                    }
                }
            }
            if tabs.is_empty() {
                continue;
            }
            let active_tab = ws.active_tab.min(tabs.len() - 1);
            workspaces.push(Workspace {
                id: ws.id,
                name: ws.name,
                worktree: worktree_membership(&ws.cwd),
                cwd: ws.cwd,
                branch: None,
                git_ahead_behind: None,
                pinned: ws.pinned,
                tabs,
                active_tab,
            });
        }
        if workspaces.is_empty() {
            return None;
        }
        let active_ws = snap.active_ws.min(workspaces.len() - 1);
        let closed_workspace_paths = snap
            .closed_workspace_paths
            .into_iter()
            .take(MAX_CLOSED_WORKSPACE_PATHS)
            .collect();
        let backend_server_generation = crate::terminal::backend::random_id().ok()?;
        let backend_terminal_index = panes
            .iter()
            .filter_map(|(pane_id, pane)| {
                pane.terminal_runtime()
                    .map(|runtime| (runtime.terminal_id, *pane_id))
            })
            .collect();

        crate::layout::set_gaps(config.layout.col_gap, config.layout.row_gap);
        let catalog = crate::i18n::by_code(&config.language);
        crate::terminal::kitty_graphics::set_hidden_image_marker(catalog.image_hidden);
        let sidebars = Sidebars::from_config(&config.sidebars());
        let mut bar = crate::bar::BarState::default();
        bar.sync_modules(&modules);
        // Restore live pane names, minus any whose pane failed to come back.
        let agent_names: HashMap<String, PaneId> = restored_names
            .into_iter()
            .filter(|(_, id)| panes.contains_key(id))
            .collect();
        let backend_labels = restored_backend_labels
            .into_iter()
            .filter(|(id, _)| panes.contains_key(id))
            .collect();

        let mut app = App {
            pending_pty_exits: HashMap::new(),
            finalizing_pty_exit: None,
            panes,
            backend_server_generation,
            backend_terminal_index,
            backend_labels,
            backend_non_restorable: HashSet::new(),
            automation_worker_panes,
            automation_worker_ended: HashMap::new(),
            automation_scan_sessions: HashMap::new(),
            automation_run_sessions: HashMap::new(),
            automation_reused_panes: HashMap::new(),
            proc_child_started: HashMap::new(),
            resume_watches,
            resume_jobs: HashMap::new(),
            resume_saves: Vec::new(),
            resume_removal_hold: HashSet::new(),
            pending_native_resume,
            backend_published_revisions: HashMap::new(),
            backend_revision_waits: HashMap::new(),
            last_backend_wait_scan: Instant::now(),
            status,
            manifests: crate::detect::Manifests::load(&crate::persist::ensure_manifests_dir()),
            editors: crate::platform::editor_choices(),
            workspaces,
            active_ws,
            closed_workspace_paths,
            theme,
            pane_appearance,
            probed_appearance: None,
            host_terminal_colors: None,
            followed_theme: None,
            theme_registry,
            catalog,
            config,
            config_baseline,
            config_persistence: config_persistence::ConfigPersistence::default(),
            io_jobs: io_jobs::IoJobs::default(),
            worktree_deletes_inflight: HashMap::new(),
            worktree_provider_inflight: false,
            pending_worktree_provider: None,
            ready_worktree_provider: None,
            automation_persistence: automation_persistence::AutomationPersistence::default(),
            file_metadata_inflight: false,
            file_metadata_cursor: 0,
            file_mutation_inflight: false,
            session_save_inflight: false,
            keymap,
            direct_keymap,
            forwarded_key_presses: HashMap::new(),
            ui_repeat_leases: HashMap::new(),
            input_client_id: None,
            replaying_ui_repeat: false,
            focus_history_back: Vec::new(),
            focus_history_forward: Vec::new(),
            prefix,
            agent_names,
            settings: None,
            commander: None,
            commander_area: None,
            commander_height: COMMANDER_DEFAULT_HEIGHT,
            commander_resize: false,
            picker: None,
            picker_rects: Vec::new(),
            help_open: false,
            help_scroll: 0,
            help_scroll_max: 0,
            changelog_open: false,
            changelog_scroll: 0,
            update_available: None,
            cmd_inspect: None,
            pane_title_rects: Vec::new(),
            worktree_prompt: None,
            worktree_prompt_rect: None,
            worktree_open: None,
            worktree_open_generation: 0,
            picker_go_to_generation: 0,
            picker_go_to_inflight: false,
            picker_go_to_rescan: None,
            worktree_open_rects: Vec::new(),
            tab_rename: None,
            tab_menu: None,
            ws_menu: None,
            worktree_delete: None,
            pane_menu: None,
            agent_menu: None,
            session_menu: None,
            session_delete_confirm: None,
            pinned_agents: std::collections::HashSet::new(),
            ws_rename: None,
            pane_rename: None,
            modal_commit_rect: None,
            modal_cancel_rect: None,
            worktree_repo: None,
            worktree_error: None,
            mode: Mode::Normal,
            pane_navigation: None,
            sidebars,
            client_shell_dock_rows: 0,
            client_shell_dock_leading: false,
            client_shell_dock_indent_workspaces: false,
            client_machine_capable: false,
            client_shell_owns_workspaces: false,
            client_shell_owns_session_chrome: false,
            client_sidebar_input: false,
            client_files_visible: false,
            client_shell_dock_rect: None,
            module_docks: std::collections::HashMap::new(),
            module_dock_rects: Vec::new(),
            bar,
            zoomed: false,
            should_quit: false,
            server_mode: false,
            session_dirty: scrub_snapshot,
            events: api::new_bus(),
            orch: crate::orch::OrchState::load(),
            task_gates_inflight: HashMap::new(),
            task_gate_generation: 0,
            automation: crate::automation::AutomationState::load(),
            orch_scroll: 0,
            orch_view: OrchView::Tasks,
            orch_flow_mode: crate::orch::TaskWorkerMode::Worktree,
            orch_cursor: 0,
            orch_automation_cursor: 0,
            orch_form: None,
            orch_start: None,
            orch_detail: None,
            orch_detail_scroll: 0,
            orch_automation_preview: Vec::new(),
            orch_last_agent: 0,
            orch_area: Rect::ZERO,
            orch_hits: Vec::new(),
            orch_menu: None,
            orch_last_click: None,
            mission_scroll: 0,
            mission_cursor: 0,
            mission_scope: crate::mission::MissionScope::Workspace,
            mission_scope_rects: Vec::new(),
            mission_automation_rects: Vec::new(),
            mission_row_rects: Vec::new(),
            mission_refresh_rect: None,
            mission_area: Rect::ZERO,
            mission_rows: Vec::new(),
            mission_detail: None,
            mission_answer: None,
            mission_burn: None,
            mission_last_cost: None,
            agent_usage: std::collections::HashMap::new(),
            mission_usage_attempted: HashSet::new(),
            reported_usage: std::collections::HashMap::new(),
            usage_mtimes: std::collections::HashMap::new(),
            last_cursor: None,
            detach_requested: false,
            pending_session_switch: None,
            pending_machine_selector: false,
            pending_machine_create: false,
            pending_machine_catalog_revision: None,
            named_session_menu: None,
            named_session_cache: Vec::new(),
            pending_named_session_actions: HashMap::new(),
            named_session_slot_rect: None,
            named_session_button_rect: None,
            named_session_menu_rect: None,
            named_session_close_rect: None,
            named_session_row_rects: Vec::new(),
            named_session_generation: 0,
            persist_session_now: scrub_snapshot,
            force_redraw: false,
            pending_notify: Vec::new(),
            pending_sound: None,
            selection: None,
            selection_clear_at: None,
            copy_mode: None,
            mouse_grab: None,
            suppressed_mouse_buttons: 0,
            pending_clipboard: None,
            pending_open_url: None,
            link_scan_at: None,
            hover_link: None,
            link_press: None,
            last_left_click: None,
            dbl_click_release: false,
            toast: None,
            downsample: false,
            last_cwd_at: Instant::now(),
            cwd_scan_inflight: false,
            cwd_git_hits: HashMap::new(),
            resumable: Vec::new(),
            agent_title_panes: HashMap::new(),
            agent_title_sessions: HashMap::new(),
            sessions_scan_inflight: false,
            proc_commands: HashMap::new(),
            proc_scan_unavailable: false,
            runtime_clients_attached: false,
            proc_scan_inflight: false,
            proc_scan_requested: false,
            proc_scan_demand_inflight: false,
            proc_scan_requested_panes: HashSet::new(),
            proc_scan_demand_panes_inflight: HashSet::new(),
            proc_scan_failure_retries: 0,
            dismissed_sessions: HashSet::new(),
            last_sessions_at: Instant::now(),
            mission_usage_requested: None,
            mission_usage_queued: std::collections::VecDeque::new(),
            mission_usage_inflight: None,
            mission_usage_next_id: 1,
            mission_usage_completed_id: 0,
            mission_usage_completed_at: None,
            mission_active_workspace: None,
            last_proc_at: Instant::now(),
            runtime_cwd_dirty: false,
            runtime_cwd_dirty_panes: HashSet::new(),
            runtime_proc_dirty: false,
            runtime_sessions_dirty: false,
            last_detect_at: Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now),
            detection_dirty: HashSet::new(),
            last_detection_audit_at: Instant::now()
                .checked_sub(Duration::from_secs(2))
                .unwrap_or_else(Instant::now),
            detection_extractions: 0,
            detection_skips: 0,
            detection_panes_considered: 0,
            detection_full_fleet_audits: 0,
            detection_audit_recoveries: 0,
            output_waits: HashMap::new(),
            agent_waits: HashMap::new(),
            agent_starts: HashMap::new(),
            agent_prompts: HashMap::new(),
            last_output_wait_scan: Instant::now(),
            workspaces_scroll: 0,
            agents_scroll: 0,
            agents_active_only,
            agents_this_workspace,
            workspaces_area: Rect::ZERO,
            agents_area: Rect::ZERO,
            sidebar_focus: None,
            workspace_cursor: 0,
            agent_cursor: 0,
            workspace_query: crate::search::DockTextQuery::default(),
            agent_query: crate::search::DockTextQuery::default(),
            workspace_search: crate::search::DockTextQuery::default(),
            agent_search: crate::search::DockTextQuery::default(),
            file_search: crate::search::DockTextQuery::default(),
            workspace_search_origin: None,
            agent_search_origin: None,
            file_search_origin: None,
            file_located: None,
            workspace_search_miss: false,
            agent_search_miss: false,
            file_search_miss: false,
            workspace_selected_id: None,
            agent_selected: None,
            workspace_row_cache: dock_filter::RowCache::default(),
            agent_row_cache: dock_filter::RowCache::default(),
            workspace_hit_ids: HashMap::new(),
            session_hit_ids: HashMap::new(),
            workspace_clear_rect: None,
            workspace_clear_is_search: false,
            agent_clear_rect: None,
            agent_clear_is_search: false,
            file_search_clear_rect: None,
            file_filter_clear_rect: None,
            file_clear_is_search: false,
            diff_clear_rect: None,
            diff_clear_is_search: false,
            // Rooted at nothing; the first detect tick re-roots it to the active
            // node (set_root is a no-op when already correct).
            file_tree: {
                // Start from the persisted show-hidden choice (docs/38). Read
                // from a hoisted local, since `config` is moved into its own
                // field above before this initializer runs.
                let mut t = crate::files::FileTree::new(std::path::PathBuf::new());
                t.show_hidden = files_show_hidden;
                t
            },
            files_focused: false,
            pending_file_tree_api: Vec::new(),
            files_area: Rect::ZERO,
            file_tree_rects: Vec::new(),
            file_hit_paths: HashMap::new(),
            files_mode: crate::diff::FilesMode::Files,
            files_mode_rects: Vec::new(),
            diff_row_rects: Vec::new(),
            diff_hit_keys: HashMap::new(),
            diff_source_rects: Vec::new(),
            diff_note_rects: Vec::new(),
            preview_link_rects: Vec::new(),
            diff_note_drag: None,
            diff: crate::diff::DiffState::default(),
            diff_agent_picker: None,
            diff_menu: None,
            pending_diff_api: Vec::new(),
            runtime_cells,
            views,
            editor_files: HashMap::new(),
            recent_files: VecDeque::new(),
            preview_views: HashSet::new(),
            file_git_status: HashMap::new(),
            git_status_inflight: false,
            last_git_status_at: Instant::now()
                .checked_sub(Duration::from_secs(10))
                .unwrap_or_else(Instant::now),
            last_file_scan_at: Instant::now()
                .checked_sub(Duration::from_secs(10))
                .unwrap_or_else(Instant::now),
            file_menu: None,
            dock_menu: None,
            file_prompt: None,
            file_delete: None,
            compact: false,
            switcher: false,
            search: None,
            pane_search: None,
            search_flash: None,
            switcher_cursor: 0,
            switcher_scroll: 0,
            switcher_query: String::new(),
            switcher_scope: SwitcherScope::All,
            switcher_rects: Vec::new(),
            switcher_scope_rects: Vec::new(),
            switcher_button_rect: None,
            mobile_pane_prev_rect: None,
            mobile_pane_next_rect: None,
            switcher_close_rect: None,
            last_active_ws_shown: 0,
            hover: None,
            menu_scroll: MenuScroll::default(),
            app_tx,
            last_pane_area: Rect::ZERO,
            cell_width_px: 0,
            cell_height_px: 0,
            host_draw,
            kitty_pipeline,
            host_graphics_ready: false,
            render_display: None,
            pane_rects: Vec::new(),
            pane_content_rects: Vec::new(),
            rendered_hyperlinks: Vec::new(),
            scroll_pane: None,
            resize_drag: None,
            hover_divider: None,
            sidebar_resize: None,
            hover_sidebar: None,
            left_seam: None,
            right_seam: None,
            dock_dividers: Vec::new(),
            dock_resize: None,
            last_main_area: Rect::ZERO,
            tab_rects: Vec::new(),
            ws_rects: Vec::new(),
            git_section_rects: Vec::new(),
            agents_filter_rects: Vec::new(),
            agents_elsewhere_rect: None,
            agent_rects: Vec::new(),
            automation_rects: Vec::new(),
            session_rects: Vec::new(),
            tab_close_rects: Vec::new(),
            new_ws_rect: None,
            tab_prev_rect: None,
            tab_next_rect: None,
            pane_close_rect: None,
            pane_zoom_rect: None,
            sidebar_toggle_rect: None,
            right_sidebar_toggle_rect: None,
            version_rect: None,
            changelog_modal_rect: None,
            changelog_close_rect: None,
            changelog_check_rect: None,
            changelog_link_rects: Vec::new(),
            changelog_copy_rects: Vec::new(),
            changelog_rows: None,
            settings_icon_rect: None,
            settings_close_rect: None,
            settings_modal_rect: None,
            settings_tab_rects: Vec::new(),
            settings_ctl_rects: Vec::new(),
            settings_theme_remove_rects: Vec::new(),
            pending_theme_uninstalls: HashMap::new(),
            deferred_theme_uninstalls: Vec::new(),
            theme_selection_revision: 0,
            settings_arrow_rects: Vec::new(),
            modules,
            module_tokens,
            module_logs: Vec::new(),
            module_panes,
            module_startup_done: std::collections::HashSet::new(),
            module_setting_edit: None,
        };
        // Pane ids are reallocated every run, so the ledger's pane bindings from
        // the previous server are stale — rebind them to the restored panes (by
        // worktree cwd) or clear them, so the board never lies (docs/22).
        app.orch_reconcile();
        app.refresh_core_bar_widgets();
        Some(app)
    }

    /// Configure color output for the local terminal (downsample if no truecolor).
    pub fn set_color_mode(&mut self, truecolor: bool) {
        if !truecolor {
            self.downsample = true;
            self.theme = self.theme.to_256();
        }
    }

    /// OSC palette probes block attach on terminals that never answer. Ask only
    /// when the UI theme is Terminal or automatic light/dark switching is on.
    pub(crate) fn wants_host_color_probe(&self) -> bool {
        self.config.theme == "terminal" || self.config.theme_follow.auto_switch
    }

    /// Apply colors reported by the terminal displaying the foreground client.
    ///
    /// The Terminal UI theme stays on Reset and ANSI indexes so the host palette
    /// can redraw it. A manual theme is left alone unless `theme_follow.auto_switch`
    /// selects a known theme. Pane queries retain the probed host colors.
    pub fn apply_terminal_colors(
        &mut self,
        colors: &crate::terminal::theme_probe::TerminalColors,
    ) -> bool {
        let host_changed = self.install_host_colors(colors);
        let ui_changed = self.apply_host_ui(colors);
        host_changed || ui_changed
    }

    fn install_host_colors(
        &mut self,
        colors: &crate::terminal::theme_probe::TerminalColors,
    ) -> bool {
        if self.host_terminal_colors.as_ref() == Some(colors) {
            return false;
        }
        let appearance = crate::terminal::appearance::PaneAppearance::from_terminal_colors(colors);
        self.host_terminal_colors = Some(colors.clone());
        self.probed_appearance = Some(appearance);
        self.pane_appearance = appearance;
        for pane in self.panes.values() {
            if let Ok(mut engine) = pane.engine.lock() {
                engine.set_appearance(appearance);
            }
        }
        true
    }

    /// Choose the UI theme for a host appearance without persisting over the
    /// user's manual selection.
    fn apply_host_ui(&mut self, colors: &crate::terminal::theme_probe::TerminalColors) -> bool {
        if self.config.theme_follow.auto_switch {
            let name = match crate::terminal::appearance::ColorScheme::from_terminal_colors(colors)
            {
                crate::terminal::appearance::ColorScheme::Dark => {
                    self.config.theme_follow.dark.as_str()
                }
                crate::terminal::appearance::ColorScheme::Light => {
                    self.config.theme_follow.light.as_str()
                }
            };
            let name = name.to_string();
            if let Some(theme) = self.theme_registry.theme(&name) {
                let changed = self.followed_theme.as_deref() != Some(name.as_str());
                self.followed_theme = Some(name.clone());
                return self.set_effective_theme(&name, theme) || changed;
            }
        } else {
            self.followed_theme = None;
            return self.install_configured_theme(colors);
        }
        if self.config.theme == "terminal" {
            return self.set_effective_theme("terminal", Theme::terminal_native());
        }
        false
    }

    fn install_configured_theme(
        &mut self,
        _colors: &crate::terminal::theme_probe::TerminalColors,
    ) -> bool {
        let theme_id = self.config.theme.clone();
        if theme_id == "terminal" {
            return self.set_effective_theme("terminal", Theme::terminal_native());
        }
        let Some(theme) = self.theme_registry.theme(&theme_id) else {
            return false;
        };
        self.set_effective_theme(&theme_id, theme)
    }

    /// Drop host-derived pane colors for a display that explicitly has none.
    ///
    /// Child-set foreground and background stay in the terminal engine. The
    /// saved theme is restored without writing an automatic follow choice.
    pub(crate) fn clear_host_terminal_colors(&mut self) -> bool {
        let had_colors = self.host_terminal_colors.take().is_some();
        let had_probe = self.probed_appearance.take().is_some();
        self.followed_theme = None;
        let theme_id = self.config.theme.clone();
        let restored = if theme_id == "terminal" {
            self.set_effective_theme("terminal", Theme::terminal_native())
        } else if let Some(theme) = self.theme_registry.theme(&theme_id) {
            self.set_effective_theme(&theme_id, theme)
        } else {
            let theme = self.theme_registry.theme_or_default(&theme_id);
            self.set_effective_theme(&theme_id, theme)
        };
        had_colors || had_probe || restored
    }

    pub(crate) fn effective_theme_id(&self) -> &str {
        self.followed_theme
            .as_deref()
            .unwrap_or(self.config.theme.as_str())
    }

    /// Install one resolved UI theme. Host pane colors, once known, stay on
    /// the host palette instead of being replaced by this theme's RGB.
    pub(crate) fn set_effective_theme(&mut self, theme_id: &str, mut theme: Theme) -> bool {
        if self
            .followed_theme
            .as_deref()
            .is_some_and(|followed| followed != theme_id)
        {
            self.followed_theme = None;
        }
        if theme_id == "terminal" {
            // Indexed and Reset colors follow the host palette immediately.
            // A probed RGB snapshot would stay on screen until the next redraw.
            theme = Theme::terminal_native();
        }
        if self.host_terminal_colors.is_none() {
            let appearance = child_appearance(
                &self.theme_registry,
                theme_id,
                &theme,
                self.probed_appearance,
            );
            self.pane_appearance = appearance;
            for pane in self.panes.values() {
                if let Ok(mut engine) = pane.engine.lock() {
                    engine.set_appearance(appearance);
                }
            }
        }
        if self.downsample {
            theme = theme.to_256();
        }
        if self.theme == theme {
            return false;
        }
        self.theme = theme;
        true
    }

    /// Set a sidebar's width, clamped to the supported range, and persist.
    pub fn set_side_width(&mut self, side: Side, cols: u16) {
        self.sidebars.get_mut(side).width = cols.clamp(SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX);
        self.save_sidebars();
    }

    /// Show/hide a sidebar (runtime-only; not persisted, so a session always
    /// starts from the configured layout). The `»`/`«` chevrons use this per side.
    pub fn toggle_side(&mut self, side: Side) {
        let s = self.sidebars.get_mut(side);
        s.visible = !s.visible;
    }

    /// Show/hide **both** sidebars at once (`Ctrl+Space b`): if either is showing,
    /// collapse both for a full-width view; otherwise bring both back. Runtime-only
    /// like [`toggle_side`](Self::toggle_side).
    pub fn toggle_all_sides(&mut self) {
        let target = !(self.sidebars.left.visible || self.sidebars.right.visible);
        self.sidebars.left.visible = target;
        self.sidebars.right.visible = target;
    }

    /// Write the current sidebar layout into `config` and persist it, mirroring
    /// the legacy `sidebar_width` from the left for safe downgrade (docs/29).
    pub fn save_sidebars(&mut self) {
        // Machine-aware input operates on the originating client's layout.
        // The IPC owner captures it after dispatch; never persist it remotely.
        if self.client_sidebar_input {
            return;
        }
        self.config.sidebars = Some(self.sidebars.to_config());
        self.config.sidebar_width = self.sidebars.left.width;
        self.persist_config();
    }

    /// Apply the AGENTS All / Active projection without performing I/O. This is
    /// shared by direct UI changes and whole-config reloads so every control
    /// keeps the runtime filter and its scroll position consistent.
    pub(crate) fn apply_agents_filter(&mut self, active_only: bool) -> bool {
        if self.agents_active_only == active_only {
            return false;
        }
        self.agents_active_only = active_only;
        self.agents_scroll = 0;
        let rows = self.filtered_agent_targets();
        self.align_agent_cursor(&rows);
        if self.agent_selected.is_none() {
            self.remember_agent_selection(&rows);
        }
        true
    }

    /// Persist a direct All / Active selection. This is an infrequent user
    /// interaction, never a render-, detection-, or refresh-path write.
    pub(crate) fn set_agents_filter(&mut self, active_only: bool) -> bool {
        let runtime_changed = self.apply_agents_filter(active_only);
        let config_changed = self.config.agents_active_only != active_only;
        if config_changed {
            self.config.agents_active_only = active_only;
            self.persist_config();
        }
        runtime_changed || config_changed
    }

    /// Whether the AGENTS dock is scoped to the active workspace. Rendering may
    /// hide the chip when only one workspace is open, but the persisted choice
    /// still applies to resumable history: lifecycle and scope preferences do
    /// not silently change as workspaces open or close.
    pub fn agents_scope_active(&self) -> bool {
        self.agents_this_workspace
    }

    /// Apply the AGENTS scope projection without performing I/O. Mirrors
    /// `apply_agents_filter` so config reloads and direct clicks agree.
    pub(crate) fn apply_agents_scope(&mut self, this_workspace: bool) -> bool {
        if self.agents_this_workspace == this_workspace {
            return false;
        }
        self.agents_this_workspace = this_workspace;
        self.agents_scroll = 0;
        let rows = self.filtered_agent_targets();
        self.align_agent_cursor(&rows);
        if self.agent_selected.is_none() {
            self.remember_agent_selection(&rows);
        }
        true
    }

    /// Persist a direct scope selection. Same infrequent-write contract as
    /// `set_agents_filter`.
    pub(crate) fn set_agents_scope(&mut self, this_workspace: bool) -> bool {
        let runtime_changed = self.apply_agents_scope(this_workspace);
        let config_changed = self.config.agents_this_workspace != this_workspace;
        if config_changed {
            self.config.agents_this_workspace = this_workspace;
            self.persist_config();
        }
        runtime_changed || config_changed
    }

    /// Mount and reveal a built-in dock so an explicit focus command is always
    /// useful, including after the user has hidden or unmounted that dock.
    fn reveal_builtin_dock(&mut self, kind: DockKind) -> bool {
        if self.sidebars.side_of(&kind).is_none() {
            let target = if self.sidebars.has_room(Side::Left) {
                Side::Left
            } else {
                Side::Right
            };
            if !self.move_dock(&kind, target) {
                return false;
            }
        }
        let Some(side) = self.sidebars.side_of(&kind) else {
            return false;
        };
        self.sidebars.get_mut(side).visible = true;
        true
    }

    /// Give normal-mode keyboard input to the WORKSPACES list without moving
    /// terminal-pane focus. Esc/q returns input to the same pane.
    pub fn focus_workspaces_dock(&mut self) {
        if !self.reveal_builtin_dock(DockKind::Workspaces) {
            return;
        }
        self.files_focused = false;
        self.sidebar_focus = Some(SidebarListFocus::Workspaces);
        let rows = self.filtered_workspace_rows();
        self.workspace_cursor = rows
            .iter()
            .position(|(index, _)| *index == self.active_ws)
            .unwrap_or(0);
        self.remember_workspace_selection(&rows);
    }

    /// Give normal-mode keyboard input to the AGENTS list. The cursor starts at
    /// the currently focused live agent when that row is visible.
    pub fn focus_agents_dock(&mut self) {
        if !self.reveal_builtin_dock(DockKind::Agents) {
            return;
        }
        self.files_focused = false;
        self.sidebar_focus = Some(SidebarListFocus::Agents);
        let current = self
            .workspaces
            .get(self.active_ws)
            .and_then(|workspace| workspace.tabs.get(workspace.active_tab))
            .map(|tab| tab.layout.focus);
        let rows = self.filtered_agent_targets();
        self.agent_cursor = current
            .and_then(|pane| {
                rows.iter()
                    .position(|target| *target == AgentDockTarget::Live(pane))
            })
            .unwrap_or_else(|| self.agent_cursor.min(rows.len().saturating_sub(1)));
        self.remember_agent_selection(&rows);
    }

    /// Build the AGENTS rows in the same order as the renderer. This runs only
    /// for explicit keyboard input, not on the app loop or detection path.
    pub fn agent_dock_targets(&self) -> Vec<AgentDockTarget> {
        self.agent_rows(true)
    }

    /// `include_program_reporters` adds the program-status rows the dock paints.
    /// The text filter uses that wider set so the keyboard projection and the
    /// pixels stay the same list. Elsewhere is always retained: workspace scope
    /// does not hide blocked agents in other workspaces.
    fn agent_rows(&self, include_program_reporters: bool) -> Vec<AgentDockTarget> {
        let scoped = self.agents_scope_active();
        let mut live = Vec::new();
        let mut blocked_elsewhere = Vec::new();
        for (workspace_index, workspace) in self.workspaces.iter().enumerate() {
            let visible = !scoped || workspace_index == self.active_ws;
            for tab in &workspace.tabs {
                for pane in tab.layout.leaves() {
                    let Some(status) = self.status.get(&pane) else {
                        continue;
                    };
                    let recognized =
                        self.manifests.is_agent(&status.agent) || status.agent_session.is_some();
                    let program = include_program_reporters && self.is_status_reporter_pane(pane);
                    if visible && (recognized || program) {
                        live.push(pane);
                    } else if (recognized || program) && status.state == State::Blocked {
                        blocked_elsewhere.push(pane);
                    }
                }
            }
        }
        if !self.pinned_agents.is_empty() {
            live.sort_by_key(|pane| !self.pinned_agents.contains(pane));
        }

        let mut rows: Vec<AgentDockTarget> = live.into_iter().map(AgentDockTarget::Live).collect();
        let mut scheduled: Vec<(u64, String)> = self
            .automation
            .automations
            .iter()
            .filter_map(|automation| {
                if !automation.enabled {
                    return None;
                }
                let (workspace_index, _) = self
                    .workspaces
                    .iter()
                    .enumerate()
                    .find(|(_, workspace)| workspace.id == automation.task.workspace_id)?;
                if scoped && workspace_index != self.active_ws {
                    return None;
                }
                let live_run = self
                    .automation
                    .runs
                    .iter()
                    .rev()
                    .find(|run| run.automation_id == automation.id && run.status.is_live());
                let pane_backed = live_run
                    .and_then(|run| run.task_id.as_deref())
                    .and_then(|task| self.orch.task(task))
                    .and_then(|task| task.assignee)
                    .is_some_and(|pane| self.panes.contains_key(&PaneId(pane)));
                if pane_backed
                    || live_run.is_some_and(|run| {
                        matches!(
                            run.status,
                            crate::automation::RunStatus::Running
                                | crate::automation::RunStatus::Review
                        )
                    })
                {
                    return None;
                }
                let deadline = live_run
                    .map(|run| run.scheduled_at)
                    .or(automation.next_run_at)?;
                Some((deadline, automation.id.clone()))
            })
            .collect();
        scheduled.sort_by_key(|item| item.0);
        rows.extend(
            scheduled
                .into_iter()
                .map(|(_, id)| AgentDockTarget::Automation(id)),
        );

        if !self.agents_active_only {
            let session_owner = |cwd: &std::path::Path| {
                self.workspaces
                    .iter()
                    .enumerate()
                    .filter(|(_, workspace)| crate::platform::is_subpath(cwd, &workspace.cwd))
                    .max_by_key(|(_, workspace)| workspace.cwd.as_os_str().len())
                    .map(|(workspace_index, _)| workspace_index)
            };
            rows.extend(
                self.resumable
                    .iter()
                    .enumerate()
                    .filter(|(_, session)| {
                        !scoped || session_owner(&session.cwd) == Some(self.active_ws)
                    })
                    .map(|(index, _)| AgentDockTarget::Session(index)),
            );
        }
        if scoped {
            if let Some(pane) = blocked_elsewhere.first().copied() {
                rows.push(AgentDockTarget::Elsewhere(pane));
            }
        }
        rows
    }

    fn move_sidebar_cursor(cursor: &mut usize, len: usize, delta: isize) {
        if len == 0 {
            *cursor = 0;
            return;
        }
        *cursor = cursor
            .saturating_add_signed(delta)
            .min(len.saturating_sub(1));
    }

    /// Keyboard navigation for WORKSPACES. `/` searches the current projection
    /// without hiding rows. `\` hides non-matching rows. Esc cancels an edit,
    /// then clears search, then clears the filter, then leaves. `q` leaves
    /// immediately. While editing, `/`, `\`, `n`, and letters are query text.
    pub fn handle_workspaces_key(&mut self, key: KeyEvent) -> bool {
        if self.workspace_search.editing() {
            if self.prefix_while_editing(&key) {
                return true;
            }
            match dock_filter::edit_query(&mut self.workspace_search, &key) {
                dock_filter::QueryEdit::Updated => self.locate_workspace_search(true, true),
                dock_filter::QueryEdit::Canceled => {
                    self.workspace_selected_id = self.workspace_search_origin.clone();
                    let rows = self.filtered_workspace_rows();
                    self.align_workspace_cursor(&rows);
                    self.workspace_search_miss = false;
                }
                dock_filter::QueryEdit::Committed | dock_filter::QueryEdit::Ignored => {}
            }
            return true;
        }
        if self.workspace_query.editing() {
            if self.prefix_while_editing(&key) {
                return true;
            }
            match dock_filter::edit_query(&mut self.workspace_query, &key) {
                dock_filter::QueryEdit::Updated
                | dock_filter::QueryEdit::Canceled
                | dock_filter::QueryEdit::Committed => {
                    let rows = self.filtered_workspace_rows();
                    self.align_workspace_cursor(&rows);
                }
                dock_filter::QueryEdit::Ignored => {}
            }
            return true;
        }
        if dock_filter::action_repeat(&key, &['a'])
            || (is_key_repeat(&key)
                && (dock_filter::is_list_search_key(&key) || dock_filter::is_list_filter_key(&key)))
        {
            return true;
        }
        let order = self.filtered_workspace_rows();
        self.align_workspace_cursor(&order);
        if dock_filter::is_list_search_key(&key) {
            self.workspace_search_origin = self.workspace_selected_id.clone();
            self.workspace_search_miss = false;
            self.workspace_search.begin();
            return true;
        }
        if dock_filter::is_list_filter_key(&key) {
            self.workspace_query.begin();
            return true;
        }
        if self.workspace_search.active() {
            if let Some(forward) = dock_filter::search_step_key(&key) {
                self.locate_workspace_search(forward, false);
                return true;
            }
        }
        let page = (usize::from(self.workspaces_area.height) / 2).max(1) as isize;
        match key.code {
            KeyCode::Esc => {
                if self.workspace_search.active() {
                    self.workspace_search.clear_committed();
                    self.workspace_search_miss = false;
                } else if self.workspace_query.active() {
                    self.workspace_query.clear_committed();
                    let rows = self.filtered_workspace_rows();
                    self.align_workspace_cursor(&rows);
                } else {
                    self.sidebar_focus = None;
                }
            }
            KeyCode::Char('q') => self.sidebar_focus = None,
            KeyCode::Up | KeyCode::Char('k') => {
                Self::move_sidebar_cursor(&mut self.workspace_cursor, order.len(), -1);
                self.remember_workspace_selection(&order);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                Self::move_sidebar_cursor(&mut self.workspace_cursor, order.len(), 1);
                self.remember_workspace_selection(&order);
            }
            KeyCode::PageUp => {
                Self::move_sidebar_cursor(&mut self.workspace_cursor, order.len(), -page);
                self.remember_workspace_selection(&order);
            }
            KeyCode::PageDown => {
                Self::move_sidebar_cursor(&mut self.workspace_cursor, order.len(), page);
                self.remember_workspace_selection(&order);
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.workspace_cursor = 0;
                self.remember_workspace_selection(&order);
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.workspace_cursor = order.len().saturating_sub(1);
                self.remember_workspace_selection(&order);
            }
            KeyCode::Enter => {
                if let Some(&(workspace, _)) = order.get(self.workspace_cursor) {
                    if self.workspace_row_selected(workspace) {
                        if let Some(workspace) = self.workspaces.get(workspace) {
                            let tab = workspace.active_tab;
                            let pane = workspace.tabs[tab].layout.focus;
                            let index = order[self.workspace_cursor].0;
                            self.focus_location(index, tab, pane);
                            self.sidebar_focus = None;
                        }
                    }
                }
            }
            KeyCode::Char('a') => {
                if let Some(&(workspace, _)) = order.get(self.workspace_cursor) {
                    if !self.workspace_row_selected(workspace) {
                        return true;
                    }
                    let anchor = self
                        .ws_rects
                        .iter()
                        .find(|(index, _)| *index == workspace)
                        .map(|(_, rect)| (rect.x.saturating_add(2), rect.y))
                        .unwrap_or((
                            self.workspaces_area.x.saturating_add(2),
                            self.workspaces_area.y,
                        ));
                    self.open_ws_menu(workspace, anchor.0, anchor.1);
                    if let Some(menu) = self.ws_menu.as_mut() {
                        menu.selected = Some(0);
                    }
                }
            }
            _ => {}
        }
        true
    }

    /// Keyboard navigation for AGENTS. `/` searches the rows that remain after
    /// scope, All/Active, and `\`. `\` hides non-matching rows. Lowercase `f`
    /// changes All/Active and `s` changes workspace scope. Search cannot select
    /// the blocked-elsewhere attention row.
    pub fn handle_agents_key(&mut self, key: KeyEvent) -> bool {
        if self.agent_search.editing() {
            if self.prefix_while_editing(&key) {
                return true;
            }
            match dock_filter::edit_query(&mut self.agent_search, &key) {
                dock_filter::QueryEdit::Updated => self.locate_agent_search(true, true),
                dock_filter::QueryEdit::Canceled => {
                    self.agent_selected = self.agent_search_origin.clone();
                    let rows = self.filtered_agent_targets();
                    self.align_agent_cursor(&rows);
                    self.agent_search_miss = false;
                }
                dock_filter::QueryEdit::Committed | dock_filter::QueryEdit::Ignored => {}
            }
            return true;
        }
        if self.agent_query.editing() {
            if self.prefix_while_editing(&key) {
                return true;
            }
            match dock_filter::edit_query(&mut self.agent_query, &key) {
                dock_filter::QueryEdit::Updated
                | dock_filter::QueryEdit::Canceled
                | dock_filter::QueryEdit::Committed => {
                    let rows = self.filtered_agent_targets();
                    self.align_agent_cursor(&rows);
                }
                dock_filter::QueryEdit::Ignored => {}
            }
            return true;
        }
        if dock_filter::action_repeat(&key, &['a', 'f', 's'])
            || (is_key_repeat(&key)
                && (dock_filter::is_list_search_key(&key) || dock_filter::is_list_filter_key(&key)))
        {
            return true;
        }
        let rows = self.filtered_agent_targets();
        self.align_agent_cursor(&rows);
        if dock_filter::is_list_search_key(&key) {
            self.agent_search_origin = self.agent_selected.clone();
            self.agent_search_miss = false;
            self.agent_search.begin();
            return true;
        }
        if dock_filter::is_list_filter_key(&key) {
            self.agent_query.begin();
            return true;
        }
        match dock_filter::command_letter(&key) {
            Some('f') => {
                self.set_agents_filter(!self.agents_active_only);
                let rows = self.filtered_agent_targets();
                self.align_agent_cursor(&rows);
                return true;
            }
            Some('s') => {
                self.set_agents_scope(!self.agents_this_workspace);
                let rows = self.filtered_agent_targets();
                self.align_agent_cursor(&rows);
                return true;
            }
            _ => {}
        }
        if self.agent_search.active() {
            if let Some(forward) = dock_filter::search_step_key(&key) {
                self.locate_agent_search(forward, false);
                return true;
            }
        }
        let page = (usize::from(self.agents_area.height) / 2).max(1) as isize;
        match key.code {
            KeyCode::Esc => {
                if self.agent_search.active() {
                    self.agent_search.clear_committed();
                    self.agent_search_miss = false;
                } else if self.agent_query.active() {
                    self.agent_query.clear_committed();
                    let rows = self.filtered_agent_targets();
                    self.align_agent_cursor(&rows);
                } else {
                    self.sidebar_focus = None;
                }
            }
            KeyCode::Char('q') => self.sidebar_focus = None,
            KeyCode::Up | KeyCode::Char('k') => {
                Self::move_sidebar_cursor(&mut self.agent_cursor, rows.len(), -1);
                self.remember_agent_selection(&rows);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                Self::move_sidebar_cursor(&mut self.agent_cursor, rows.len(), 1);
                self.remember_agent_selection(&rows);
            }
            KeyCode::PageUp => {
                Self::move_sidebar_cursor(&mut self.agent_cursor, rows.len(), -page);
                self.remember_agent_selection(&rows);
            }
            KeyCode::PageDown => {
                Self::move_sidebar_cursor(&mut self.agent_cursor, rows.len(), page);
                self.remember_agent_selection(&rows);
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.agent_cursor = 0;
                self.remember_agent_selection(&rows);
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.agent_cursor = rows.len().saturating_sub(1);
                self.remember_agent_selection(&rows);
            }
            KeyCode::Enter => {
                if let Some(target) = rows.get(self.agent_cursor).cloned() {
                    if self.agent_row_selected(&target) {
                        self.sidebar_focus = None;
                        self.activate_agent_dock_target(target);
                    }
                }
            }
            KeyCode::Char('a') => {
                if let Some(target) = rows.get(self.agent_cursor).cloned() {
                    if self.agent_row_selected(&target) {
                        self.open_agent_dock_action(target);
                    }
                }
            }
            _ => {}
        }
        true
    }

    /// The configured prefix still leaves a dock, including while a query is
    /// being edited. The in-progress query is kept.
    fn prefix_while_editing(&mut self, key: &KeyEvent) -> bool {
        if !self.prefix.matches(key) {
            return false;
        }
        self.workspace_query.commit();
        self.agent_query.commit();
        self.workspace_search.commit();
        self.agent_search.commit();
        self.sidebar_focus = None;
        self.mode = Mode::Prefix;
        true
    }

    fn activate_agent_dock_target(&mut self, target: AgentDockTarget) {
        match target {
            AgentDockTarget::Live(pane) | AgentDockTarget::Elsewhere(pane) => {
                self.focus_pane_global(pane)
            }
            AgentDockTarget::Automation(id) => self.open_automation_detail(&id),
            AgentDockTarget::Session(index) => self.resume_session(index),
        }
    }

    fn open_agent_dock_action(&mut self, target: AgentDockTarget) {
        match target {
            AgentDockTarget::Live(pane) => {
                let anchor = self
                    .agent_rects
                    .iter()
                    .find(|(id, _)| *id == pane)
                    .map(|(_, rect)| (rect.x.saturating_add(2), rect.y))
                    .unwrap_or((self.agents_area.x.saturating_add(2), self.agents_area.y));
                self.open_agent_menu(AgentTarget::Live(pane), anchor.0, anchor.1);
                if let Some(menu) = self.agent_menu.as_mut() {
                    menu.selected = Some(0);
                }
            }
            AgentDockTarget::Session(index) => {
                let anchor = self
                    .session_rects
                    .iter()
                    .find(|(session, _)| *session == index)
                    .map(|(_, rect)| (rect.x.saturating_add(2), rect.y))
                    .unwrap_or((self.agents_area.x.saturating_add(2), self.agents_area.y));
                self.open_agent_menu(AgentTarget::Session(index), anchor.0, anchor.1);
                if let Some(menu) = self.agent_menu.as_mut() {
                    menu.selected = Some(0);
                }
            }
            AgentDockTarget::Automation(id) => self.open_automation_detail(&id),
            AgentDockTarget::Elsewhere(pane) => self.focus_pane_global(pane),
        }
    }

    /// Every mounted dock in display order: left sidebar top→bottom, then right.
    pub fn docks_flat(&self) -> Vec<DockKind> {
        let mut v = self.sidebars.left.docks.clone();
        v.extend(self.sidebars.right.docks.clone());
        v
    }

    /// Move a dock to `target` (removed from its current side, appended to the
    /// target's end) and persist. A no-op if it is already the only place.
    ///
    /// Returns `false` without changing anything when `target` is already full
    /// (`MAX_DOCKS_PER_SIDE`, docs/29): the dock keeps its current spot and a toast
    /// asks the user to free a slot, rather than silently dropping it or overflowing
    /// the side. Placing a dock onto the side it already occupies is never "full".
    pub fn move_dock(&mut self, kind: &DockKind, target: Side) -> bool {
        let dst = self.sidebars.get(target);
        // Already there: honour the no-op. Removing and re-appending would
        // push the dock to the bottom of its stack and, now that weights
        // follow dock identity, swap its share for the average of the rest.
        if dst.has(kind) {
            return true;
        }
        if dst.docks.len() >= MAX_DOCKS_PER_SIDE {
            let msg = self.catalog.sidebar_full;
            self.show_toast(msg);
            return false;
        }
        for side in [Side::Left, Side::Right] {
            self.sidebars.get_mut(side).remove_dock(kind);
        }
        self.sidebars.get_mut(target).push_dock(kind.clone());
        if kind == &DockKind::Files {
            self.sidebars.files_side = target;
        }
        // Placing a module dock on a side is the user opting it back in, so clear
        // any explicit "off" flag (the inverse of `unmount_dock`).
        if let DockKind::Module(id) = kind {
            self.config.docks_off.retain(|d| d != id);
        }
        self.save_sidebars();
        true
    }

    /// The "off" state (docs/29): remove a dock from both sidebars so it shows
    /// nowhere, without dropping any module content cache (it stays in the
    /// registry and can be re-placed). Persists.
    pub fn unmount_dock(&mut self, kind: &DockKind) {
        if matches!(
            (self.sidebar_focus, kind),
            (Some(SidebarListFocus::Workspaces), DockKind::Workspaces)
                | (Some(SidebarListFocus::Agents), DockKind::Agents)
        ) {
            self.sidebar_focus = None;
        }
        for side in [Side::Left, Side::Right] {
            self.sidebars.get_mut(side).remove_dock(kind);
        }
        // Remember an explicit "off" for a module dock so its own `ui.dock.push`
        // (startup / `workspace.created` / a refresh) can't resurrect it on the
        // next push or restart — without this, "off" is indistinguishable from
        // "never placed" and `push_module_dock` re-mounts it on its default side.
        if let DockKind::Module(id) = kind {
            if !self.config.docks_off.iter().any(|d| d == id) {
                self.config.docks_off.push(id.clone());
            }
        }
        self.save_sidebars();
    }

    /// Human label for a dock (localized for built-ins; the module dock's title
    /// for modules).
    pub fn dock_label(&self, kind: &DockKind) -> String {
        match kind {
            DockKind::Workspaces => self.catalog.workspaces.to_string(),
            DockKind::Agents => self.catalog.agents.to_string(),
            DockKind::Files => self.catalog.files.to_string(),
            DockKind::Module(id) => self.module_dock_title(id),
        }
    }

    /// A module dock's title: its pushed/cached title, else the title declared in
    /// an installed module's manifest, else the id (docs/29, DOCK-4).
    pub fn module_dock_title(&self, id: &str) -> String {
        if let Some(d) = self.module_docks.get(id) {
            return d.title.clone();
        }
        for m in &self.modules.modules {
            if let Some(d) = m.manifest.docks.iter().find(|d| d.id == id) {
                return d.title.clone();
            }
        }
        id.to_string()
    }

    /// The **dock registry** (docs/29): every dock the settings can place —
    /// built-ins plus every dock declared by an installed, runnable module, then
    /// live/configured fallback docks sorted by id. The fallback order is
    /// deliberately independent from sidebar placement: moving a dock appends it
    /// on that side, but must not move its Settings row under the pointer.
    /// Deduplicated, built-ins first. Its current side is `sidebars.side_of(kind)`
    /// (`None` = not placed yet).
    pub fn available_docks(&self) -> Vec<DockKind> {
        let mut v = vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files];
        for m in self.modules.modules.iter().filter(|m| m.is_runnable()) {
            for d in &m.manifest.docks {
                let k = DockKind::Module(d.id.clone());
                if !v.contains(&k) {
                    v.push(k);
                }
            }
        }

        // A live API dock can exist without a currently-runnable declaration,
        // and an explicitly-off stale dock exists only in `docks_off`. Keep all
        // of them placeable, but sort this fallback set instead of deriving its
        // order from left/right sidebar vectors that placement mutates.
        let mut fallback: Vec<DockKind> = self
            .module_docks
            .keys()
            .chain(self.config.docks_off.iter())
            .map(|id| DockKind::Module(id.clone()))
            .chain(self.docks_flat())
            .collect();
        fallback.sort_by(|a, b| a.id().cmp(b.id()));
        fallback.dedup();
        for k in fallback {
            if !v.contains(&k) {
                v.push(k);
            }
        }
        v
    }

    /// Cache a module dock's content (`ui.dock.push`) and, the first time, mount
    /// it into `placement` so it appears without the user wiring it up (docs/29,
    /// DOCK-4). Subsequent pushes only refresh the rows/title.
    pub fn push_module_dock(
        &mut self,
        id: &str,
        title: Option<String>,
        placement: Side,
        rows: Vec<DockRow>,
    ) {
        let entry = self
            .module_docks
            .entry(id.to_string())
            .or_insert_with(|| ModuleDock {
                title: id.to_string(),
                rows: Vec::new(),
            });
        if let Some(tt) = title {
            entry.title = tt;
        }
        entry.rows = rows;
        let kind = DockKind::Module(id.to_string());
        // Auto-mount to the module's default side only if the user has not turned
        // it off, it is not already placed, and the side has a free slot;
        // otherwise the dock stays "off" (cached, placeable from Settings). The
        // `docks_off` check is what stops a re-push (startup / `workspace.created`
        // / refresh) from resurrecting a dock the user turned off (docs/29). We
        // check room here rather than letting `move_dock` reject it, so a module
        // pushing on startup never flashes the "sidebar full" toast at the user.
        let off = self.config.docks_off.iter().any(|d| d == id);
        if !off && self.sidebars.side_of(&kind).is_none() && self.sidebars.has_room(placement) {
            self.move_dock(&kind, placement);
        }
    }

    /// Remove module docks (by id) from both sidebars and drop their cache — on
    /// module disable / unlink / uninstall (docs/29, DOCK-4).
    pub fn remove_module_docks(&mut self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        for id in ids {
            let kind = DockKind::Module(id.clone());
            for side in [Side::Left, Side::Right] {
                self.sidebars.get_mut(side).remove_dock(&kind);
            }
            self.module_docks.remove(id);
        }
        self.save_sidebars();
    }

    // ── accessors ───────────────────────────────────────────────────────────

    /// Re-arm every pane's PTY wake-coalescing flag (see `Pane.data_pending`),
    /// letting the readers announce fresh output again. Returns whether any
    /// flag was set — output arrived since the last re-arm, so the caller may
    /// owe one more render for the tail of a burst. Non-short-circuiting `|`:
    /// every flag must be consumed.
    pub fn rearm_pty_notify(&mut self) -> bool {
        let mut output = Vec::new();
        let mut resume_ids = Vec::new();
        for (id, pane) in &self.panes {
            let data = pane.take_data_pending();
            let resume = pane.take_resume_pending();
            if !data && !resume {
                continue;
            }
            if data {
                output.push(*id);
                if let Some(store) = pane.take_pending_program_status() {
                    if let Some(status) = self.status.get_mut(id) {
                        status.sync_program_status(store, &self.manifests);
                        self.detection_dirty.insert(*id);
                    }
                }
            }
            if resume {
                resume_ids.push(*id);
            }
        }
        for id in output.iter().chain(resume_ids.iter()) {
            self.collect_program_resume(*id);
        }
        for id in &output {
            self.request_program_status_cleanup_scan(*id);
        }
        !output.is_empty()
    }

    /// Detached servers scan processes only on demand. An interrupted OSC 7501
    /// reporter never sends its clear, so output from a pane that still holds
    /// current reports (including the shell prompt after the reporter exits)
    /// demands the throttled scan that removes them. Called at every output
    /// boundary: the `PtyData` wake, a status-only wake, and the re-arm that
    /// consumes bytes arriving while a wake was still armed. The demand does
    /// not depend on attachment: a client can detach in the same pass, and an
    /// attached server already scans after output at the same interval.
    pub(crate) fn request_program_status_cleanup_scan(&mut self, id: PaneId) {
        if self.proc_scan_requested
            || !self
                .status
                .get(&id)
                .and_then(|status| status.program_status.as_ref())
                .is_some_and(|store| store.has_current_reports())
        {
            return;
        }
        self.proc_scan_requested = true;
        // Give a new demand the bounded retry for a failed snapshot, but do
        // not refill the budget of a scan that is already in flight.
        if !self.proc_scan_inflight {
            self.proc_scan_failure_retries = dispatch::PROC_SCAN_FAILURE_RETRIES;
        }
    }

    /// Re-arm PTY notifications while distinguishing output visible in the
    /// active tab from output owned by another tab or workspace. The server
    /// uses this to keep focused rendering responsive without repeatedly
    /// diffing an unchanged UI for background-only bursts.
    pub fn rearm_pty_notify_by_visibility(&mut self) -> (bool, bool, bool) {
        let layout = self.workspaces.get(self.active_ws).and_then(|workspace| {
            workspace
                .tabs
                .get(workspace.active_tab)
                .map(|tab| &tab.layout)
        });
        let mut visible = false;
        let mut background = false;
        let mut title_changed = false;
        let mut pending = Vec::new();
        let mut resumed = Vec::new();
        for (&id, pane) in &self.panes {
            // Clear the wake flags before taking metadata. A reader that races
            // after this boundary will send a fresh wake rather than park a
            // final report behind an already-consumed notification.
            let data = pane.take_data_pending();
            let resume = pane.take_resume_pending();
            if data {
                let hidden = !layout.is_some_and(|layout| layout.contains(id));
                visible |= !hidden;
                background |= hidden;
                pending.push((id, hidden));
            }
            if data || resume {
                resumed.push(id);
            }
        }
        for &(id, hidden) in &pending {
            let sync = self.sync_consistent_program_title(id);
            title_changed |= sync.presentation_changed
                || (hidden && self.config.layout.agent_title && sync.displayed_title_changed);
        }
        // A reader can append more bytes while its wake flag is already set.
        // Publish at the re-arm boundary so backend observers receive that
        // final revision even when no later command produces another wake.
        for id in resumed {
            self.collect_program_resume(id);
        }
        for (id, _) in pending {
            self.request_program_status_cleanup_scan(id);
            // Include any trailing revision coalesced behind the original wake.
            self.backend_output_changed(id);
        }
        (visible, background, title_changed)
    }

    /// Apply a pending OSC 7501 store and publish the title resolved from the
    /// OSC 0/2 text captured in the same snapshot.
    pub(crate) fn sync_consistent_program_title(&mut self, id: PaneId) -> ConsistentTitleSync {
        self.sync_program_title(id, false)
    }

    /// Identity, authority or acknowledgement can change the selected title
    /// without any new terminal output. Resolve it even on a quiet generation.
    pub(crate) fn publish_agent_session_title_if_changed(&mut self, id: PaneId) -> bool {
        self.sync_program_title(id, true).displayed_title_changed
    }

    fn sync_program_title(&mut self, id: PaneId, force: bool) -> ConsistentTitleSync {
        let snapshot = self
            .panes
            .get(&id)
            .map(|pane| pane.take_title_snapshot(self.is_agent_pane(id), force))
            .unwrap_or_default();
        let presentation_changed = snapshot
            .pending_status
            .is_some_and(|store| self.apply_program_status(id, store));
        let displayed_title_changed = (force
            || presentation_changed
            || snapshot.title_generation_changed)
            && self
                .publish_agent_session_title_with_terminal(id, snapshot.terminal_title.as_deref());
        ConsistentTitleSync {
            presentation_changed,
            displayed_title_changed,
        }
    }

    fn publish_agent_session_title_with_terminal(
        &self,
        id: PaneId,
        terminal_title: Option<&str>,
    ) -> bool {
        let Some(pane) = self.panes.get(&id) else {
            return false;
        };
        if !self.is_agent_pane(id) {
            pane.note_published_title(&None);
            return false;
        }
        let title = self
            .pane_title_with_terminal(id, terminal_title)
            .and_then(displayed_agent_title);
        if pane.note_published_title(&title) {
            crate::ipc::api::publish_event(
                &self.events,
                "agent.title_changed",
                json!({"pane": id.0.to_string(), "title": title}),
            );
            return true;
        }
        false
    }

    /// The live agent session title every public projection shares: the
    /// session snapshot, `agent.list`, `agent.get`, and `agent.title_changed`.
    /// A single line of at most 160 characters with leading status icons
    /// removed, or `None` when the pane is not an agent or has no title.
    /// Reading it never consumes a pending title change or publishes an event.
    pub(crate) fn agent_session_title(&self, id: PaneId) -> Option<String> {
        self.is_agent_pane(id)
            .then(|| self.pane_title(id))
            .flatten()
            .and_then(displayed_agent_title)
    }

    /// Whether any PTY reader is currently coalescing an output notification.
    pub fn has_pending_pty_output(&self) -> bool {
        self.panes.values().any(|pane| pane.has_data_pending())
    }

    pub(crate) fn has_history_maintenance(&self) -> bool {
        self.panes
            .values()
            .any(|pane| pane.has_history_maintenance())
    }

    /// Whether a pane is rendered in the active tab.
    pub fn pane_is_visible(&self, id: PaneId) -> bool {
        self.workspaces
            .get(self.active_ws)
            .and_then(|workspace| workspace.tabs.get(workspace.active_tab))
            .is_some_and(|tab| tab.layout.contains(id))
    }

    pub fn ws(&self) -> &Workspace {
        &self.workspaces[self.active_ws]
    }

    /// Exact cwd of the pane currently selected in a workspace. The workspace's
    /// project root remains `Workspace::cwd`; this display value follows `cd`
    /// and pane focus so the sidebar describes the terminal the user can type in.
    pub fn workspace_terminal_cwd(&self, index: usize) -> Option<&std::path::Path> {
        let workspace = self.workspaces.get(index)?;
        workspace
            .tabs
            .get(workspace.active_tab)
            .map(|tab| tab.layout.focus)
            .and_then(|pane| self.panes.get(&pane))
            .map(|pane| pane.cwd.as_path())
            .or(Some(workspace.cwd.as_path()))
    }

    pub fn layout(&self) -> &TileLayout {
        let ws = self.ws();
        &ws.tabs[ws.active_tab].layout
    }

    fn layout_mut(&mut self) -> &mut TileLayout {
        let ws = &mut self.workspaces[self.active_ws];
        let at = ws.active_tab;
        &mut ws.tabs[at].layout
    }

    pub fn focused(&self) -> Option<&Pane> {
        self.panes.get(&self.layout().focus)
    }

    fn focused_cwd(&self) -> PathBuf {
        self.focused()
            .map(|p| p.cwd.clone())
            .unwrap_or_else(|| self.ws().cwd.clone())
    }

    /// The ordered chain of directories a newly opened tab or split may start
    /// in: the first that still exists is where it lands, and the rest are
    /// fallbacks the deferred worker retries if that directory vanishes before
    /// it forks. By default the chain is the focused pane's live cwd, then the
    /// workspace root, then `$HOME`, so a new pane starts where the user is
    /// working; with `layout.new_pane_to_workspace_root` set it starts at the
    /// workspace root instead. Only existing directories are kept (de-duplicated,
    /// order preserved), so a deleted workspace root is never handed back as a
    /// dead cwd; `$HOME` anchors the chain when nothing nearer survives, matching
    /// the synchronous spawn path's own fallback. Shared by `new_tab` and `split`
    /// so the two stay aligned.
    fn spawn_cwds(&self) -> Vec<PathBuf> {
        self.spawn_cwds_for(self.active_ws, self.layout().focus, None)
    }

    /// Resolve the spawn directory chain for a specific pane and its workspace.
    /// Socket callers may target an inactive pane, so this cannot rely on the
    /// active workspace or tab.
    fn spawn_cwds_for(&self, workspace: usize, pane: PaneId, cwd: Option<PathBuf>) -> Vec<PathBuf> {
        let home = crate::platform::home_dir().unwrap_or_default();
        let root = self.workspaces[workspace].cwd.clone();
        let ordered = if let Some(cwd) = cwd {
            vec![cwd, root, home.clone()]
        } else if self.config.layout.new_pane_to_workspace_root {
            vec![root, home.clone()]
        } else {
            let pane_cwd = self
                .panes
                .get(&pane)
                .map(|pane| pane.cwd.clone())
                .unwrap_or_else(|| root.clone());
            vec![pane_cwd, root, home.clone()]
        };
        let mut chain: Vec<PathBuf> = Vec::new();
        for candidate in ordered {
            if candidate.is_dir() && !chain.contains(&candidate) {
                chain.push(candidate);
            }
        }
        if chain.is_empty() {
            chain.push(home);
        }
        chain
    }

    // ── mutations ─────────────────────────────────────────────────────────────

    fn spawn_into(&mut self, cwd: PathBuf) -> Option<PaneId> {
        let id = PaneId::alloc();
        let shell = crate::platform::resolve_shell(&self.config.shell);
        let history_budget_bytes = self.config.scrollback_bytes();
        match Pane::spawn(
            id,
            80,
            24,
            cwd,
            self.app_tx.clone(),
            None,
            &shell,
            history_budget_bytes,
            self.pane_appearance,
        ) {
            Ok(pane) => {
                let cmd = pane.command.clone();
                self.panes.insert(id, pane);
                self.status.insert(id, PaneStatus::new(cmd));
                self.zoomed = false;
                self.session_dirty = true;
                self.emit_event(
                    "pane.created",
                    serde_json::json!({"pane": id.0.to_string()}),
                );
                crate::logging::event(
                    crate::logging::EventKind::PaneOpen,
                    &[
                        crate::logging::Field::PaneId(u64::from(id.0)),
                        crate::logging::Field::SpawnKind(crate::logging::SpawnKind::Shell),
                    ],
                );
                Some(id)
            }
            Err(_) => {
                crate::logging::event(
                    crate::logging::EventKind::PtySpawnFailed,
                    &[
                        crate::logging::Field::PaneId(u64::from(id.0)),
                        crate::logging::Field::SpawnKind(crate::logging::SpawnKind::Shell),
                        crate::logging::Field::ErrorCode(
                            crate::logging::SafeId::new("pty").expect("static id is valid"),
                        ),
                    ],
                );
                None
            }
        }
    }

    /// `spawn_into`, but with the shell forked off-loop (docs/82): the pane
    /// exists immediately so `pane split` answers before paying the fork.
    /// Used only where synchronous failure reporting is not required — the
    /// sync `spawn_into` keeps `workspace.open`'s "shell failed to start"
    /// contract.
    fn spawn_into_deferred(&mut self, cwd: PathBuf, fallback_cwds: &[PathBuf]) -> Option<PaneId> {
        let id = PaneId::alloc();
        let shell = crate::platform::resolve_shell(&self.config.shell);
        let history_budget_bytes = self.config.scrollback_bytes();
        let pane = Pane::spawn_deferred(
            id,
            80,
            24,
            cwd,
            fallback_cwds,
            self.app_tx.clone(),
            &shell,
            history_budget_bytes,
            self.pane_appearance,
        );
        let cmd = pane.command.clone();
        self.panes.insert(id, pane);
        self.status.insert(id, PaneStatus::new(cmd));
        self.zoomed = false;
        self.session_dirty = true;
        self.emit_event(
            "pane.created",
            serde_json::json!({"pane": id.0.to_string()}),
        );
        Some(id)
    }

    /// `spawn_into`, but queues an agent resume/fork command. POSIX and custom
    /// shells receive it through a normal interactive PTY so profile-managed
    /// executables are available; PowerShell can launch it directly.
    fn spawn_resume_pane(&mut self, cwd: PathBuf, resume: &str) -> Option<PaneId> {
        let id = PaneId::alloc();
        let shell = crate::platform::resolve_shell(&self.config.shell);
        let history_budget_bytes = self.config.scrollback_bytes();
        let argv = crate::platform::shell_run_then_interactive(&shell, resume.trim());
        let spawned = match &argv {
            Some(a) => Pane::spawn_shell_with(
                id,
                80,
                24,
                cwd,
                self.app_tx.clone(),
                None,
                &shell,
                a,
                history_budget_bytes,
                self.pane_appearance,
            ),
            None => Pane::spawn(
                id,
                80,
                24,
                cwd,
                self.app_tx.clone(),
                None,
                &shell,
                history_budget_bytes,
                self.pane_appearance,
            ),
        };
        match spawned {
            Ok(pane) => {
                if argv.is_none() {
                    pane.send(resume.as_bytes());
                }
                let cmd = pane.command.clone();
                self.panes.insert(id, pane);
                self.status.insert(id, PaneStatus::new(cmd));
                self.zoomed = false;
                self.session_dirty = true;
                self.emit_event(
                    "pane.created",
                    serde_json::json!({"pane": id.0.to_string()}),
                );
                crate::logging::event(
                    crate::logging::EventKind::PaneOpen,
                    &[
                        crate::logging::Field::PaneId(u64::from(id.0)),
                        crate::logging::Field::SpawnKind(crate::logging::SpawnKind::Resume),
                    ],
                );
                Some(id)
            }
            Err(_) => {
                crate::logging::event(
                    crate::logging::EventKind::PtySpawnFailed,
                    &[
                        crate::logging::Field::PaneId(u64::from(id.0)),
                        crate::logging::Field::SpawnKind(crate::logging::SpawnKind::Resume),
                        crate::logging::Field::ErrorCode(
                            crate::logging::SafeId::new("pty").expect("static id is valid"),
                        ),
                    ],
                );
                None
            }
        }
    }

    /// Split the focused pane and follow the newly attached sibling.
    fn split(&mut self, axis: Axis) {
        let pane = self.layout().focus;
        let _ = self.split_pane(pane, axis, true);
    }

    /// Split the focused pane along its longer side.
    fn split_auto(&mut self) {
        let pane = self.layout().focus;
        let axis = self.auto_split_axis_for(pane);
        let _ = self.split_pane(pane, axis, true);
    }

    /// Has an interactive client painted a usable pane area yet? Automatic splits
    /// only trust reported cell geometry once one has; before that the square
    /// logical area keeps the historical left/right default.
    fn has_painted_area(&self) -> bool {
        self.last_pane_area.width > 1 && self.last_pane_area.height > 1
    }

    /// Geometry used when choosing an automatic split. Prefer the last rendered
    /// pane area so a live client decides; fall back to the square logical area
    /// used by headless topology queries.
    fn split_area(&self) -> Rect {
        if self.has_painted_area() {
            self.last_pane_area
        } else {
            crate::api::topology::logical_area()
        }
    }

    pub(crate) fn set_client_cell_pixels(&mut self, width: u16, height: u16) {
        self.cell_width_px = width;
        self.cell_height_px = height;
        // In-flight workers and running engines share this current pair. No
        // engine lock or passive rendering projection participates in updates.
        self.runtime_cells.set(width, height);
    }

    /// Use one client's display for its frame only. Child graphics queries and
    /// the cell size shared with workers stay on the foreground display.
    pub(crate) fn set_render_display(&mut self, ready: bool, width: u16, height: u16) {
        self.render_display = Some(RenderDisplay {
            graphics_ready: ready,
            cell_width_px: width,
            cell_height_px: height,
        });
    }

    pub(crate) fn clear_render_display(&mut self) {
        self.render_display = None;
    }

    pub(crate) fn shown_graphics_ready(&self) -> bool {
        self.render_display
            .map(|display| display.graphics_ready)
            .unwrap_or(self.host_graphics_ready)
    }

    pub(crate) fn shown_cell_pixels(&self) -> (u16, u16) {
        self.render_display
            .map(|display| (display.cell_width_px, display.cell_height_px))
            .unwrap_or((self.cell_width_px, self.cell_height_px))
    }

    pub(crate) fn set_host_graphics_ready(&mut self, ready: bool) {
        self.host_graphics_ready = ready;
        self.refresh_host_draw();
    }

    pub(crate) fn refresh_host_draw(&self) {
        self.kitty_pipeline.set(self.config.kitty_graphics);
        self.host_draw.store(
            self.host_graphics_ready && self.config.kitty_graphics,
            std::sync::atomic::Ordering::Release,
        );
    }

    fn painted_cell_aspect(&self) -> f32 {
        if self.cell_width_px > 0 && self.cell_height_px > 0 {
            f32::from(self.cell_height_px) / f32::from(self.cell_width_px)
        } else {
            crate::layout::CELL_ASPECT_HEIGHT_OVER_WIDTH
        }
    }

    /// Axis that cuts the longer physical side of `pane` in its current tab.
    /// Painted clients use reported cell pixels when available, else the
    /// documented 2:1 fallback. The square logical area used before any client
    /// has painted keeps the historical left/right split.
    fn auto_split_axis_for(&self, pane: PaneId) -> Axis {
        let painted = self.has_painted_area();
        let area = self.split_area();
        let rect = self
            .pane_location(pane)
            .and_then(|(workspace, tab)| {
                self.workspaces[workspace].tabs[tab]
                    .layout
                    .pane_rect(area, pane)
            })
            .unwrap_or(area);
        if painted {
            crate::layout::auto_split_axis_with_cell_aspect(
                rect.width,
                rect.height,
                self.painted_cell_aspect(),
            )
        } else {
            crate::layout::auto_split_axis(rect.width, rect.height)
        }
    }

    /// Attach a newly allocated leaf beside the focused pane, choosing the split
    /// axis from that pane's current aspect ratio.
    fn split_focused_auto(&mut self, new_id: PaneId) {
        let focus = self.layout().focus;
        let axis = self.auto_split_axis_for(focus);
        self.layout_mut().split_focused(axis, new_id);
    }

    /// Spawn and attach a sibling beside `target`, preserving inactive view state
    /// when the caller requests a background operation.
    fn spawn_and_attach_new_pane(
        &mut self,
        workspace: usize,
        tab: usize,
        target: PaneId,
        axis: Axis,
        focus: bool,
        spawn: impl FnOnce(&mut Self) -> Option<PaneId>,
    ) -> Option<PaneId> {
        let previous_zoom = self.zoomed;
        let caller_focus = self.layout().focus;
        let previous_target_focus = self.workspaces[workspace].tabs[tab].layout.focus;
        let new_id = spawn(self)?;
        {
            let layout = &mut self.workspaces[workspace].tabs[tab].layout;
            layout.focus = target;
            layout.split_focused(axis, new_id);
            if !focus {
                layout.focus = previous_target_focus;
            }
        }
        if focus {
            if caller_focus != new_id {
                Self::push_focus_history(&mut self.focus_history_back, caller_focus);
                self.focus_history_forward.clear();
            }
            self.active_ws = workspace;
            self.workspaces[workspace].active_tab = tab;
            self.cancel_pane_search();
            self.scroll_pane = None;
            self.zoomed = false;
        } else {
            self.zoomed = previous_zoom;
        }
        Some(new_id)
    }

    /// Split beside a pane in the workspace and tab that actually own it.
    /// With focus disabled, the current view and the target tab's prior focus are
    /// preserved even when the target belongs to another workspace.
    pub(crate) fn split_pane(&mut self, pane: PaneId, axis: Axis, focus: bool) -> Option<PaneId> {
        self.split_pane_in(pane, axis, focus, None)
    }

    /// Split with an optional starting directory that overrides layout defaults.
    pub(crate) fn split_pane_in(
        &mut self,
        pane: PaneId,
        axis: Axis,
        focus: bool,
        cwd: Option<PathBuf>,
    ) -> Option<PaneId> {
        let (wsi, ti) = self.pane_location(pane)?;
        // Resolve the candidate chain up front (explicit cwd or target pane → target workspace
        // root → $HOME, existing only) and hand the primary plus its fallbacks to
        // the deferred worker. If the primary vanishes before the fork, the
        // worker retries the fallbacks instead of spawning in a dead directory.
        let cwds = self.spawn_cwds_for(wsi, pane, cwd);
        let (cwd, fallback_cwds) = cwds.split_first()?;
        self.spawn_and_attach_new_pane(wsi, ti, pane, axis, focus, |app| {
            app.spawn_into_deferred(cwd.clone(), fallback_cwds)
        })
    }

    /// Transpose only the target pane's parent split without changing focus,
    /// zoom, terminal lifetime, or any other tab.
    pub(crate) fn transpose_pane(&mut self, pane: PaneId) -> Option<bool> {
        let (workspace, tab) = self.pane_location(pane)?;
        let target = &mut self.workspaces[workspace].tabs[tab];
        if !target.is_renameable() {
            return None;
        }
        let changed = target.layout.transpose_pane(pane);
        if changed {
            self.session_dirty = true;
            self.emit_event(
                "pane.transposed",
                serde_json::json!({"pane":pane.0.to_string()}),
            );
        }
        Some(changed)
    }

    /// Fork `pane`'s agent session into a new sibling on its right, preserving
    /// the parent conversation. The source is resolved globally so Mission
    /// Control and socket callers can fork an inactive pane safely. With
    /// `focus=false`, the current UI focus and zoom state are preserved.
    pub fn fork_agent_pane(
        &mut self,
        pane: PaneId,
        axis: Axis,
        focus: bool,
    ) -> Result<AgentForkResult, AgentForkError> {
        if !self.panes.contains_key(&pane) {
            return Err(AgentForkError::PaneNotFound);
        }
        let (wsi, ti) = self
            .workspaces
            .iter()
            .enumerate()
            .find_map(|(wi, ws)| {
                ws.tabs
                    .iter()
                    .position(|tab| tab.layout.leaves().contains(&pane))
                    .map(|tab| (wi, tab))
            })
            .ok_or(AgentForkError::SourceNotPaneTab)?;
        if !self.workspaces[wsi].tabs[ti].is_renameable() {
            return Err(AgentForkError::SourceNotPaneTab);
        }

        let st = self
            .status
            .get(&pane)
            .ok_or(AgentForkError::UnsupportedAgent)?;
        let agent = st.agent.clone();
        if !crate::agent::can_fork(&agent) {
            return Err(AgentForkError::UnsupportedAgent);
        }
        let cwd = self
            .panes
            .get(&pane)
            .map(|p| p.cwd.clone())
            .ok_or(AgentForkError::PaneNotFound)?;
        let sid = crate::agent::fork_session_id(
            &agent,
            st.agent_session.as_ref().map(|s| s.session_id.as_str()),
            &cwd,
        )
        .ok_or(AgentForkError::SessionUnknown)?;
        let fork =
            crate::agent::fork_command(&agent, &sid).ok_or(AgentForkError::UnsupportedAgent)?;

        let new_id = self
            .spawn_and_attach_new_pane(wsi, ti, pane, axis, focus, |app| {
                app.spawn_resume_pane(cwd, &fork)
            })
            .ok_or(AgentForkError::SpawnFailed)?;
        // Label the new pane as the same agent right away (detection will confirm
        // it, and pick up the fork's fresh session id, on the next tick).
        if let Some(nst) = self.status.get_mut(&new_id) {
            nst.agent = agent.clone();
        }
        // Pin the *source* pane to the session we just forked from. The fork is
        // about to create another session in the same folder, and disk discovery
        // deliberately refuses ambiguous ownership at save time. Recording this
        // exact binding keeps the parent resumable until the fork reports its own
        // session. A hook report still wins because we only fill an empty binding.
        if let Some(st) = self.status.get_mut(&pane) {
            if st.agent_session.is_none() {
                st.agent_session = Some(AgentSession {
                    agent: agent.clone(),
                    session_id: sid.clone(),
                });
            }
        }
        self.session_dirty = true;
        self.show_toast(format!("forked {agent} session"));
        self.emit_event(
            "pane.forked",
            serde_json::json!({
                "from": pane.0.to_string(),
                "to": new_id.0.to_string(),
                "agent": agent,
                "workspace": wsi.to_string(),
                "tab": (ti + 1).to_string(),
            }),
        );
        Ok(AgentForkResult {
            from: pane,
            pane: new_id,
            agent,
            workspace: wsi,
            tab: ti,
        })
    }

    /// TUI compatibility wrapper: the existing pane/mission actions fork and
    /// follow the new sibling, while unsupported panes remain a quiet no-op.
    pub fn fork_pane(&mut self, pane: PaneId) -> bool {
        self.fork_pane_toward(pane, Axis::Col)
    }

    /// Fork beside (`Axis::Col`) or below (`Axis::Row`) the source pane and
    /// follow the new sibling, as the pane menu and fork shortcuts do.
    pub fn fork_pane_toward(&mut self, pane: PaneId, axis: Axis) -> bool {
        self.fork_agent_pane(pane, axis, true).is_ok()
    }

    fn new_tab(&mut self) {
        // A new tab starts where the user is: the first existing directory in the
        // candidate chain (focused pane's cwd → workspace root → $HOME), the same
        // way `split` and `new_workspace` do, or the workspace root when
        // `layout.new_pane_to_workspace_root` is set. The synchronous spawn path
        // falls back to $HOME internally, so the chain's head is enough here. The
        // workspace root itself stays fixed, so the static-workspace model holds.
        let Some(cwd) = self.spawn_cwds().into_iter().next() else {
            return;
        };
        if let Some(id) = self.spawn_into(cwd) {
            let ws = &mut self.workspaces[self.active_ws];
            ws.tabs.push(Tab::panes(TileLayout::new(id)));
            ws.active_tab = ws.tabs.len() - 1;
            let tab = self.ws().active_tab + 1;
            crate::logging::event(
                crate::logging::EventKind::TabOpen,
                &[
                    crate::logging::Field::WorkspaceIndex(self.active_ws as u64),
                    crate::logging::Field::TabIndex((tab - 1) as u64),
                ],
            );
            self.emit_event("tab.created", serde_json::json!({"tab": tab.to_string()}));
        }
    }

    fn new_workspace(&mut self) {
        // No path chosen (CLI / fallback): use the current directory.
        let cwd = self.focused_cwd();
        self.create_workspace_at(cwd);
    }

    /// Change only a workspace's display label. The folder on disk remains
    /// untouched. The same validation is shared by the TUI and UHP.
    pub fn rename_workspace(
        &mut self,
        index: usize,
        raw_name: &str,
    ) -> Result<(), WorkspaceUpdateError> {
        let name = raw_name.trim();
        if name.is_empty() {
            return Err(WorkspaceUpdateError::EmptyName);
        }
        if name.chars().count() > WS_NAME_MAX {
            return Err(WorkspaceUpdateError::NameTooLong);
        }
        let workspace = self
            .workspaces
            .get_mut(index)
            .ok_or(WorkspaceUpdateError::NotFound)?;
        if workspace.name != name {
            workspace.name = name.to_string();
            self.session_dirty = true;
        }
        Ok(())
    }

    /// Pin or unpin a workspace in the sidebar. Indices stay in storage order;
    /// only [`Self::workspace_display_order`] changes.
    pub fn set_workspace_pinned(
        &mut self,
        index: usize,
        pinned: bool,
    ) -> Result<(), WorkspaceUpdateError> {
        let workspace = self
            .workspaces
            .get_mut(index)
            .ok_or(WorkspaceUpdateError::NotFound)?;
        if workspace.pinned != pinned {
            workspace.pinned = pinned;
            self.session_dirty = true;
        }
        Ok(())
    }

    /// Open `cwd` as a new **static** workspace (a workspace) and focus it. The folder
    /// is fixed — its name/cwd won't change as the pane's process `cd`s around.
    ///
    /// Returns whether the node was opened. Opening fails when the shell can't
    /// spawn there (a folder that vanished, no permission, a bad `config.shell`).
    /// That used to be swallowed: the caller carried on, `active_ws` still
    /// pointed at whatever was focused before, and the user saw the *previous*
    /// folder with no error anywhere — indistinguishable from luvus ignoring
    /// them. A toast is raised here so every caller reports it the same way.
    pub fn create_workspace_at(&mut self, cwd: PathBuf) -> bool {
        self.create_workspace_at_with_focus(cwd, true)
    }

    fn worktree_delete_pending_for(&self, cwd: &Path, resolved_path: Option<&Path>) -> bool {
        self.worktree_deletes_inflight
            .values()
            .any(|pending| pending.contains(cwd, resolved_path))
    }

    /// Open a static workspace while optionally preserving the current selection.
    ///
    /// Automatic attach-open uses `focus = false`: the new workspace must exist in
    /// the sidebar, but attaching another client must not move every client away
    /// from the workspace the server already had selected. Remember the selection
    /// by stable ID so this stays correct if workspace ordering changes later.
    fn create_workspace_at_with_focus(&mut self, cwd: PathBuf, focus: bool) -> bool {
        if self.worktree_delete_pending_for(&cwd, None) {
            self.show_toast("worktree deletion is still pending");
            return false;
        }
        // Workspace.open has a synchronous spawn result. When deletion is in
        // flight, reuse its ordinary membership discovery and canonicalization
        // before spawning; do not add another Git lookup on the app loop.
        let pending_probe = (!self.worktree_deletes_inflight.is_empty())
            .then(|| worktree_membership_probe(&cwd, true));
        let resolved = pending_probe
            .as_ref()
            .and_then(|(_, resolved)| resolved.as_deref());
        if pending_probe.is_some() && resolved.is_none() {
            self.show_toast("could not verify workspace path during worktree deletion");
            return false;
        }
        if self.worktree_delete_pending_for(&cwd, resolved) {
            self.show_toast("worktree deletion is still pending");
            return false;
        }
        // A symlink may be retargeted after validation. Spawn and retain the
        // resolved destination while deletion is pending, so the checked path
        // cannot silently turn into the checkout being removed.
        let opened_cwd = resolved.unwrap_or(&cwd).to_path_buf();
        let previous_selection = if focus {
            None
        } else {
            self.workspaces
                .get(self.active_ws)
                .map(|ws| (ws.id.clone(), self.zoomed))
        };
        let name = ws_name(&opened_cwd);
        let branch = git_branch(&opened_cwd);
        let Some(id) = self.spawn_into(opened_cwd.clone()) else {
            self.show_toast(format!("couldn't open {} — shell failed to start", name));
            return false;
        };
        self.forget_closed_workspace_path(&cwd);
        self.forget_closed_workspace_path(&opened_cwd);
        self.workspaces.push(Workspace {
            id: crate::ids::public_id("workspace"),
            name,
            worktree: pending_probe
                .map(|(membership, _)| membership)
                .unwrap_or_else(|| worktree_membership(&cwd)),
            cwd: opened_cwd,
            branch,
            git_ahead_behind: None,
            pinned: false,
            tabs: vec![Tab::panes(TileLayout::new(id))],
            active_tab: 0,
        });
        self.active_ws = self.workspaces.len() - 1;
        self.session_dirty = true;
        let ws = self.active_ws;
        self.emit_event(
            "workspace.created",
            serde_json::json!({"workspace": ws.to_string()}),
        );
        crate::logging::event(
            crate::logging::EventKind::WorkspaceOpen,
            &[crate::logging::Field::WorkspaceIndex(ws as u64)],
        );
        if let Some((previous_active_id, previous_zoomed)) = previous_selection {
            if let Some(previous_active) = self
                .workspaces
                .iter()
                .position(|workspace| workspace.id == previous_active_id)
            {
                self.active_ws = previous_active;
                self.zoomed = previous_zoomed;
            }
        }
        true
    }

    fn automatic_workspace_open_is_suppressed(&self, path: &std::path::Path) -> bool {
        self.closed_workspace_paths
            .iter()
            .any(|closed| crate::platform::same_path(closed, path))
    }

    fn remember_closed_workspace_path(&mut self, path: PathBuf) {
        remember_closed_path(&mut self.closed_workspace_paths, path);
        self.session_dirty = true;
        self.persist_session_now = true;
    }

    fn forget_closed_workspace_path(&mut self, path: &std::path::Path) {
        let before = self.closed_workspace_paths.len();
        self.closed_workspace_paths
            .retain(|closed| !crate::platform::same_path(closed, path));
        if self.closed_workspace_paths.len() != before {
            self.session_dirty = true;
        }
    }

    /// Restore the workspace hierarchy when an exceptional empty state reaches
    /// an action that needs a terminal. Normal close paths create this neutral
    /// home terminal immediately; this guard also covers restore/spawn failures.
    pub(crate) fn ensure_workspace_for_terminal(&mut self) -> bool {
        if !self.workspaces.is_empty() {
            return true;
        }
        let Some(home) = crate::platform::home_dir().filter(|path| path.is_dir()) else {
            self.show_toast(self.catalog.home_unavailable);
            return false;
        };
        self.create_workspace_at(home)
    }

    /// The order the WORKSPACES sidebar draws nodes in: each linked worktree is
    /// grouped **right under the node it branched from** (its main checkout, by
    /// shared git common dir) instead of at its raw creation position, so a
    /// worktree and its parent stay visually correlated. Returns `(index,
    /// is_member)` where `index` is the position in `self.workspaces` (kept for
    /// hit-testing) and `is_member` marks a nested worktree row.
    pub fn workspace_display_order(&self) -> Vec<(usize, bool)> {
        let order = {
            let nodes: Vec<(Option<&std::path::Path>, bool)> = self
                .workspaces
                .iter()
                .map(|w| {
                    (
                        w.worktree.as_ref().map(|m| m.common_dir.as_path()),
                        w.worktree.as_ref().is_some_and(|m| m.linked),
                    )
                })
                .collect();
            group_worktrees(&nodes)
        };
        // Pinned nodes (with their worktree group) float to the top. A pin on
        // either the parent or a linked child pins the complete group, while a
        // stable sort preserves internal group order and the unpinned order.
        let mut group_pinned = vec![false; self.workspaces.len()];
        let mut leader = 0usize;
        for &(idx, is_child) in &order {
            if !is_child {
                leader = idx;
            }
            if self.workspaces.get(idx).is_some_and(|w| w.pinned) {
                group_pinned[leader] = true;
            }
        }
        leader = 0;
        let mut keyed: Vec<(bool, usize, bool)> = order
            .into_iter()
            .map(|(idx, is_child)| {
                if !is_child {
                    leader = idx;
                }
                let pinned = group_pinned.get(leader).copied().unwrap_or(false);
                (!pinned, idx, is_child) // !pinned => pinned groups sort first
            })
            .collect();
        keyed.sort_by_key(|&(k, _, _)| k);
        keyed
            .into_iter()
            .map(|(_, idx, is_child)| (idx, is_child))
            .collect()
    }

    /// A workspace's 0-based position in the sidebar after pin/group ordering.
    pub fn workspace_display_position(&self, index: usize) -> Option<usize> {
        self.workspace_display_order()
            .iter()
            .position(|&(workspace, _)| workspace == index)
    }

    /// Create a git worktree for `branch` off `repo` and open it as a workspace
    /// (docs/18 WT). Laid out **nested by repo** —
    /// `~/.luvus/worktrees/<repo>/<branch>` — so checkouts don't clutter the repo
    /// and stay readable, with a numeric suffix if that path is taken (two repos
    /// of the same name, or `feat/x` vs `feat-x` both slugging to `feat-x`).
    /// Returns the new worktree path.
    pub fn create_worktree(
        &mut self,
        repo: &std::path::Path,
        branch: &str,
    ) -> Result<PathBuf, String> {
        let branch = branch.trim();
        if branch.is_empty() {
            return Err("a branch name is required".into());
        }
        if !crate::git::local::is_repo(repo) {
            return Err("not a git repository".into());
        }
        let ready_matches = matches!(
            self.ready_worktree_provider.as_ref(),
            Some(crate::worktree::ProviderResult::Created(ready))
                if ready.matches(repo, branch)
        );
        if ready_matches {
            let Some(crate::worktree::ProviderResult::Created(ready)) =
                self.ready_worktree_provider.take()
            else {
                unreachable!("matched created worktree result");
            };
            if self.create_workspace_at(ready.path.clone()) {
                return Ok(ready.path);
            }
            if !ready.worktree_created {
                return Err("provider returned a worktree whose workspace did not open".into());
            }
            let mut cleanup = crate::git::local::worktree_remove_force(repo, &ready.path);
            if cleanup.is_ok() && ready.branch_created {
                cleanup = crate::git::local::branch_delete_force(repo, branch);
            }
            let detail = cleanup
                .err()
                .map(|error| format!("; cleanup failed: {error}"))
                .unwrap_or_default();
            return Err(format!(
                "worktree created but its workspace did not open{detail}"
            ));
        }
        if self.ready_worktree_provider.is_some() {
            self.discard_ready_worktree();
            return Err("worktree target changed while the provider was running".into());
        }
        if let Some(job) = crate::worktree::module_job(
            &self.config.worktree,
            &self.modules,
            &self.module_tokens,
            crate::module::context::build(self, "worktree.provider"),
            repo,
            branch,
        )? {
            if self.worktree_provider_inflight || self.pending_worktree_provider.is_some() {
                return Err("a worktree creation is already pending".into());
            }
            self.pending_worktree_provider = Some(job);
            return Err(WORKTREE_CREATE_PENDING.into());
        }
        // Nest under the **main** worktree's name, so every checkout of one repo
        // groups under a single folder even when you branch off another worktree.
        let base = worktrees_dir_for(repo);
        let _ = std::fs::create_dir_all(&base);
        // `git worktree add` requires the target not to exist, so pick the first
        // free `<branch>` / `<branch>-2` / `<branch>-3` … under the repo folder.
        let slug = branch.replace(['/', ' '], "-");
        let mut path = base.join(&slug);
        let mut n = 2;
        while path.exists() {
            path = base.join(format!("{slug}-{n}"));
            n += 1;
        }
        let path = crate::worktree::create_git(repo, &path, branch)?;
        self.create_workspace_at(path.clone());
        Ok(path)
    }

    pub(crate) fn remove_worktree_explicit(
        &mut self,
        repo: &std::path::Path,
        path: &std::path::Path,
        force: bool,
    ) -> Result<(), WorktreeRemoveError> {
        let ready_matches = matches!(
            self.ready_worktree_provider.as_ref(),
            Some(crate::worktree::ProviderResult::Removed(ready))
                if crate::platform::same_path(ready, path)
        );
        if ready_matches {
            self.ready_worktree_provider.take();
            return Ok(());
        }
        let ownership = self.capture_worktree_remove_ownership(path);
        if !force {
            // Compare against the filesystem identity accepted by Git rather
            // than the caller's spelling. Otherwise `../wt` or a symlink to an
            // open worktree could bypass the in-use guard while the later Git
            // removal resolves the same checkout.
            let blockers = self.worktree_remove_blockers(&ownership.path);
            if !blockers.is_empty() {
                return Err(WorktreeRemoveError::InUse(blockers));
            }
        }
        if self.ready_worktree_provider.is_some() {
            self.discard_ready_worktree();
            return Err(WorktreeRemoveError::Git(
                "worktree target changed while the provider was running".into(),
            ));
        }
        let branch = linked_worktree_branch(repo, path)?;
        let mut ids: HashSet<_> = self
            .workspaces
            .iter()
            .filter(|ws| ownership.contains(&ws.cwd))
            .flat_map(|ws| &ws.tabs)
            .flat_map(|tab| tab.layout.leaves())
            .collect();
        ids.extend(
            self.panes
                .iter()
                .filter(|(_, pane)| ownership.contains(&pane.cwd))
                .map(|(&id, _)| id),
        );
        if !ids.is_empty() {
            let identity = crate::platform::directory_identity(path)
                .ok_or("worktree identity unavailable".to_string())?;
            if !self.close_or_save(
                ids.into_iter().collect(),
                CloseAction::RemoveWorktree(path.to_path_buf(), identity),
            ) {
                return Err(WorktreeRemoveError::PersistFailed);
            }
        }
        if let Some(job) = crate::worktree::module_remove_job(
            &self.config.worktree,
            &self.modules,
            &self.module_tokens,
            crate::module::context::build(self, "worktree.provider.remove"),
            crate::worktree::RemoveRequest {
                repo: repo.to_path_buf(),
                path: path.to_path_buf(),
                branch,
                force,
                expected_identity: None,
            },
        )? {
            if self.worktree_provider_inflight || self.pending_worktree_provider.is_some() {
                return Err("a worktree provider operation is already pending"
                    .to_string()
                    .into());
            }
            self.pending_worktree_provider = Some(job);
            return Err(WORKTREE_REMOVE_PENDING.to_string().into());
        }
        if force {
            crate::git::local::worktree_remove_force(repo, path)?;
            if path.exists() {
                let _ = std::fs::remove_dir_all(path);
            }
        } else {
            crate::git::local::worktree_remove(repo, path)?;
        }
        cleanup_empty_worktree_parent(path);
        self.finish_explicit_worktree_remove(ownership);
        Ok(())
    }

    /// Collect the live ownership that makes normal removal unsafe.
    fn worktree_remove_blockers(&self, path: &std::path::Path) -> WorktreeRemoveBlockers {
        use std::collections::BTreeSet;

        let same_target = |candidate: &std::path::Path| {
            crate::platform::same_path(candidate, path)
                || std::fs::canonicalize(candidate)
                    .map(|candidate| crate::platform::same_path(&candidate, path))
                    .unwrap_or(false)
        };
        let target_panes = self.worktree_target_panes(path);
        let panes = target_panes
            .iter()
            .filter_map(|pane| {
                let pane = PaneId(*pane);
                let status = self.status.get(&pane)?;
                (self.is_agent_pane(pane)
                    && matches!(status.state, State::Working | State::Blocked))
                .then(|| {
                    format!(
                        "{}:{}:{}",
                        pane.0,
                        status.agent,
                        crate::app::dispatch::state_str(status.state)
                    )
                })
            })
            .collect::<Vec<_>>();

        let target_tasks = self
            .orch
            .tasks
            .iter()
            .filter(|task| {
                task.worktree
                    .as_deref()
                    .is_some_and(|worktree| same_target(std::path::Path::new(worktree)))
                    && !matches!(
                        task.status,
                        crate::orch::TaskStatus::Done | crate::orch::TaskStatus::Merged
                    )
            })
            .map(|task| task.id.clone())
            .collect::<BTreeSet<_>>();
        let tasks = self
            .orch
            .tasks
            .iter()
            .filter(|task| target_tasks.contains(&task.id))
            .map(|task| format!("{}:{}", task.id, task.status.as_str()))
            .collect::<Vec<_>>();

        let leases = self
            .orch
            .leases
            .iter()
            .filter(|lease| {
                target_panes.contains(&lease.pane) || target_tasks.contains(&lease.task)
            })
            .map(|lease| format!("{}:pane={}:task={}", lease.id, lease.pane, lease.task))
            .collect::<Vec<_>>();

        WorktreeRemoveBlockers {
            panes,
            tasks,
            leases,
        }
    }

    /// Resolve every live pane whose filesystem context will disappear with a
    /// worktree, including panes anchored in a different workspace.
    fn worktree_target_panes(&self, path: &std::path::Path) -> std::collections::BTreeSet<u32> {
        let same_target = |candidate: &std::path::Path| {
            crate::platform::same_path(candidate, path)
                || std::fs::canonicalize(candidate)
                    .map(|candidate| crate::platform::same_path(&candidate, path))
                    .unwrap_or(false)
        };
        let inside_target = |candidate: &std::path::Path| {
            std::fs::canonicalize(candidate)
                .map(|candidate| crate::platform::is_subpath(&candidate, path))
                .unwrap_or_else(|_| crate::platform::is_subpath(candidate, path))
        };
        let mut target_panes = std::collections::BTreeSet::new();
        for workspace in &self.workspaces {
            if same_target(&workspace.cwd) {
                for pane in workspace.tabs.iter().flat_map(|tab| tab.layout.leaves()) {
                    if self.panes.contains_key(&pane) {
                        target_panes.insert(pane.0);
                    }
                }
            }
        }
        for (&pane, terminal) in &self.panes {
            if inside_target(&terminal.cwd) {
                target_panes.insert(pane.0);
            }
        }
        target_panes
    }

    /// Resolve the target and snapshot all server-owned state before Git or a
    /// provider makes filesystem identity checks impossible.
    fn capture_worktree_remove_ownership(&self, path: &std::path::Path) -> WorktreeRemoveOwnership {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let mut aliases = std::collections::BTreeSet::from([path.to_path_buf(), canonical.clone()]);
        let mut outside = std::collections::BTreeSet::new();
        for cwd in self
            .workspaces
            .iter()
            .map(|workspace| &workspace.cwd)
            .chain(self.panes.values().map(|pane| &pane.cwd))
        {
            if let Ok(resolved) = std::fs::canonicalize(cwd) {
                if crate::platform::is_subpath(&resolved, &canonical) {
                    // Nested symlink aliases stop resolving after deletion.
                    aliases.insert(cwd.clone());
                } else {
                    outside.insert(cwd.clone());
                }
            }
        }
        WorktreeRemoveOwnership {
            path: canonical,
            aliases,
            outside,
        }
    }

    /// Reconcile application ownership after Git or a provider has removed the
    /// checkout. Panes may be anchored elsewhere while their cwd is inside it.
    fn finish_explicit_worktree_remove(&mut self, ownership: WorktreeRemoveOwnership) {
        let targets: Vec<_> = self
            .workspaces
            .iter()
            .filter(|ws| ownership.contains(&ws.cwd))
            .map(|ws| ws.id.clone())
            .collect();
        for id in targets {
            self.close_workspace_when_saved(id, true, None);
        }
        let panes = self
            .panes
            .iter()
            .filter(|(_, terminal)| ownership.contains(&terminal.cwd))
            .map(|(pane, _)| *pane)
            .collect::<Vec<_>>();
        for pane in panes {
            if !self.resume_retirement_waiting(pane) && self.panes.contains_key(&pane) {
                self.close_pane(pane);
            }
        }
    }

    fn schedule_pending_worktree_remove(
        &mut self,
        finish: impl FnOnce(&mut App, Result<(), String>) -> bool + Send + 'static,
    ) -> Result<(), String> {
        self.schedule_pending_worktree_provider(crate::worktree::ProviderKind::Remove, finish)
    }

    fn schedule_pending_worktree_remove_after(
        &mut self,
        start: std::sync::mpsc::Receiver<()>,
        path: PathBuf,
        identity: crate::platform::DirectoryIdentity,
        finish: impl FnOnce(&mut App, Result<(), String>) -> bool + Send + 'static,
    ) -> Result<(), String> {
        self.schedule_pending_worktree_provider_after(
            crate::worktree::ProviderKind::Remove,
            Some((start, path, identity)),
            finish,
        )
    }

    fn ready_created_worktree(&self) -> Option<&crate::worktree::CreatedWorktree> {
        match self.ready_worktree_provider.as_ref() {
            Some(crate::worktree::ProviderResult::Created(ready)) => Some(ready),
            _ => None,
        }
    }

    fn discard_ready_worktree(&mut self) {
        let Some(ready) = self.ready_worktree_provider.take() else {
            return;
        };
        let crate::worktree::ProviderResult::Created(ready) = ready else {
            return;
        };
        if !ready.worktree_created {
            return;
        }
        let mut cleanup = crate::git::local::worktree_remove_force(&ready.repo, &ready.path);
        if cleanup.is_ok() && ready.branch_created {
            cleanup = crate::git::local::branch_delete_force(&ready.repo, &ready.branch);
        }
        if let Err(error) = cleanup {
            self.show_toast(format!("worktree cleanup failed: {error}"));
        }
    }

    fn schedule_pending_worktree(
        &mut self,
        finish: impl FnOnce(&mut App, Result<(), String>) -> bool + Send + 'static,
    ) -> Result<(), String> {
        self.schedule_pending_worktree_provider(crate::worktree::ProviderKind::Create, finish)
    }

    fn schedule_pending_worktree_provider(
        &mut self,
        expected: crate::worktree::ProviderKind,
        finish: impl FnOnce(&mut App, Result<(), String>) -> bool + Send + 'static,
    ) -> Result<(), String> {
        self.schedule_pending_worktree_provider_after(expected, None, finish)
    }

    fn schedule_pending_worktree_provider_after(
        &mut self,
        expected: crate::worktree::ProviderKind,
        start: Option<(
            std::sync::mpsc::Receiver<()>,
            PathBuf,
            crate::platform::DirectoryIdentity,
        )>,
        finish: impl FnOnce(&mut App, Result<(), String>) -> bool + Send + 'static,
    ) -> Result<(), String> {
        let job = self
            .pending_worktree_provider
            .take()
            .ok_or_else(|| "worktree provider did not prepare a job".to_string())?;
        let kind = job.kind();
        if kind != expected {
            return Err("worktree provider prepared the wrong operation".into());
        }
        self.worktree_provider_inflight = true;
        self.io_jobs
            .submit_parallel(self.app_tx.clone(), move |cancelled| {
                let result = match start {
                    Some((start, path, identity)) => start
                        .recv()
                        .map_err(|_| {
                            "worktree deletion was cancelled before it started".to_string()
                        })
                        .and_then(|_| ensure_worktree_identity(&path, identity))
                        .and_then(|_| job.run(&cancelled)),
                    None => job.run(&cancelled),
                };
                if let Ok(crate::worktree::ProviderResult::Removed(path)) = &result {
                    cleanup_empty_worktree_parent(path);
                }
                Box::new(move |app| {
                    app.worktree_provider_inflight = false;
                    let result = result.and_then(|ready| {
                        let matches = matches!(
                            (&ready, kind),
                            (
                                crate::worktree::ProviderResult::Created(_),
                                crate::worktree::ProviderKind::Create
                            ) | (
                                crate::worktree::ProviderResult::Removed(_),
                                crate::worktree::ProviderKind::Remove
                            )
                        );
                        if !matches {
                            return Err(
                                "worktree provider returned the wrong operation result".into()
                            );
                        }
                        app.ready_worktree_provider = Some(ready);
                        Ok(())
                    });
                    let changed = finish(app, result);
                    // Success closed the held panes; failure keeps them, and
                    // their hints may be saved again as after a Git failure.
                    app.release_resume_removal_hold();
                    app.start_pending_automation_runs(crate::automation::unix_now());
                    changed
                })
            })
            .inspect_err(|_| {
                self.worktree_provider_inflight = false;
            })
            .map_err(str::to_string)
    }

    /// Open the new-worktree branch prompt (`Ctrl+Space G`) for the active workspace,
    /// if it's a git repo (worktrees only make sense inside one).
    pub fn open_worktree_prompt(&mut self) {
        let cwd = self.ws().cwd.clone();
        if crate::git::local::is_repo(&cwd) {
            self.worktree_repo = Some(cwd);
            self.worktree_prompt = Some(String::new());
        }
    }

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

    fn tab_menu_target(&self, workspace: usize, index: usize) -> Option<TabMenuTarget> {
        let tab = self.workspaces.get(workspace)?.tabs.get(index)?;
        Some(TabMenuTarget {
            workspace,
            leaves: tab.layout.leaves(),
        })
    }

    fn resolve_tab_menu_target(&self, target: &TabMenuTarget) -> Option<(usize, usize)> {
        let ws = self.workspaces.get(target.workspace)?;
        let index = ws
            .tabs
            .iter()
            .position(|tab| tab.layout.leaves() == target.leaves)?;
        Some((target.workspace, index))
    }

    fn tab_menu_label(tab: &Tab, index: usize) -> String {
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
        self.tab_menu = Some(TabMenu {
            target,
            anchor: (col, row),
            items: Vec::new(),
            module_actions: self.module_menu_actions("tab"),
            can_rename,
            can_move_left,
            can_move_right,
            swap_targets,
            swap_open: false,
            swap_rects: Vec::new(),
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
        let in_rect = |r: &Rect| col >= r.x && col < r.right() && row >= r.y && row < r.bottom();
        let swap_hit = self.tab_menu.as_ref().and_then(|menu| {
            menu.swap_rects
                .iter()
                .find(|(_, rect)| in_rect(rect))
                .map(|(target, _)| (menu.target.clone(), target.clone()))
        });
        if let Some((source, target)) = swap_hit {
            self.tab_menu = None;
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

        let hit = self.tab_menu.as_ref().and_then(|menu| {
            menu.items
                .iter()
                .find(|(_, rect)| in_rect(rect))
                .map(|(item, _)| *item)
        });
        match hit {
            Some(TabMenuItem::SwapWith) => {
                if let Some(menu) = self.tab_menu.as_mut() {
                    menu.swap_open = true;
                }
            }
            Some(TabMenuItem::Divider) => {}
            Some(item) => self.tab_menu_action(item),
            None => self.tab_menu = None,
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
        self.tab_menu = None;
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
            self.tab_menu = None;
        }
    }

    // ── workspace context menu (right-click a WORKSPACES row) ──

    /// Open the workspace context menu for row `index`, anchored at the cursor.
    pub fn open_ws_menu(&mut self, index: usize, col: u16, row: u16) {
        if index < self.workspaces.len() {
            let is_repo = crate::git::local::is_repo(&self.workspaces[index].cwd);
            self.ws_menu = Some(WsMenu {
                workspace_id: self.workspaces[index].id.clone(),
                is_repo,
                anchor: (col, row),
                items: Vec::new(),
                selected: None,
                module_actions: self.module_menu_actions("workspace"),
                quick_open: false,
                quick_rects: Vec::new(),
                quick_selected: None,
            });
        }
    }

    /// The items shown for workspace `index`, in render order: node actions
    /// (close / rename / worktrees) above a divider, then the open-tab actions
    /// (git / orch). The copy rows live one level down, under `QuickActions`, so
    /// the top level stays short. Worktree + git actions only appear for nodes in
    /// a git repo.
    pub fn ws_menu_items(&self, index: usize) -> Vec<WsMenuItem> {
        let ws = self.workspaces.get(index);
        let is_repo = self
            .ws_menu
            .as_ref()
            .filter(|menu| {
                ws.is_some_and(|workspace| workspace.id.as_str() == menu.workspace_id.as_str())
            })
            .map(|menu| menu.is_repo)
            // Keep this helper useful to callers that inspect rows before
            // opening a menu. The renderer always takes the cached branch.
            .unwrap_or_else(|| ws.is_some_and(|w| crate::git::local::is_repo(&w.cwd)));
        // A linked worktree (a `git worktree add` checkout) can be deleted; a main
        // checkout or plain workspace cannot — only closed.
        let is_worktree = ws
            .and_then(|w| w.worktree.as_ref())
            .is_some_and(|m| m.linked);
        let pin = if ws.is_some_and(|w| w.pinned) {
            WsMenuItem::Unpin
        } else {
            WsMenuItem::Pin
        };
        let mut items = vec![
            WsMenuItem::Close,
            WsMenuItem::Rename,
            pin,
            WsMenuItem::TogglePath,
            WsMenuItem::QuickActions,
        ];
        if is_worktree {
            items.push(WsMenuItem::DeleteWorktree);
        }
        if is_repo {
            items.push(WsMenuItem::NewWorktree);
            items.push(WsMenuItem::OpenWorktree);
        }
        items.push(WsMenuItem::Divider);
        if is_repo {
            items.push(WsMenuItem::OpenGit);
        }
        items.push(WsMenuItem::OpenOrch);
        items.push(WsMenuItem::OpenMission);
        // Module actions declaring `contexts = ["workspace"]`, below a divider.
        let extras = self.ws_menu.as_ref().map_or(0, |m| m.module_actions.len());
        if extras > 0 {
            items.push(WsMenuItem::Divider);
            items.extend((0..extras).map(WsMenuItem::Module));
        }
        items
    }

    /// The rows inside the Quick Actions submenu for workspace `index`, in render
    /// order. Copy Branch only appears when the node has a value to copy, so the
    /// submenu never offers a dead click.
    pub fn ws_quick_actions(&self, index: usize) -> Vec<WsMenuItem> {
        let mut items = vec![WsMenuItem::CopyPath];
        // No subprocess: `branch` is already refreshed from `.git/HEAD`, and a
        // detached HEAD stores a short SHA, so any value is worth copying.
        if self
            .workspaces
            .get(index)
            .and_then(|w| w.branch.as_deref())
            .is_some_and(|branch| !branch.is_empty())
        {
            items.push(WsMenuItem::CopyBranch);
        }
        items
    }

    /// Resolve the open menu's stable target after any API-driven workspace
    /// mutation. A missing target means the menu is stale and must be dismissed.
    pub fn ws_menu_target_index(&self) -> Option<usize> {
        let target = &self.ws_menu.as_ref()?.workspace_id;
        self.workspaces
            .iter()
            .position(|workspace| workspace.id == *target)
    }

    /// The pane context-menu items: the built-ins, then any module actions
    /// declaring `contexts = ["pane"]` below a divider. "Move to tab" is dropped
    /// when there's nowhere to move to.
    pub fn pane_menu_items(&self) -> Vec<PaneMenuItem> {
        let has_move = self
            .pane_menu
            .as_ref()
            .is_some_and(|m| !m.move_targets.is_empty());
        let can_fork = self.pane_menu.as_ref().is_some_and(|m| m.can_fork);
        let can_transpose = self.pane_menu.as_ref().is_some_and(|m| m.can_transpose);
        let document_preview = self
            .pane_menu
            .as_ref()
            .and_then(|menu| menu.document_preview.as_ref().map(|(_, kind)| *kind));
        let (has_url, has_file) = match self.pane_menu.as_ref().and_then(|m| m.link.as_ref()) {
            Some(LinkTarget::Url(_)) => (true, false),
            Some(LinkTarget::File { .. }) => (false, true),
            None => (false, false),
        };
        let mut items: Vec<PaneMenuItem> = PaneMenuItem::ALL
            .iter()
            .copied()
            .filter(|it| has_move || *it != PaneMenuItem::MoveToTab)
            .filter(|it| {
                can_fork || !matches!(it, PaneMenuItem::ForkPane | PaneMenuItem::ForkPaneDown)
            })
            .filter(|it| can_transpose || *it != PaneMenuItem::Transpose)
            .filter(|it| has_url || *it != PaneMenuItem::OpenLink)
            .filter(|it| has_file || *it != PaneMenuItem::OpenFile)
            .filter(|it| {
                *it != PaneMenuItem::OpenMarkdownPreview
                    || document_preview == Some(crate::files::preview::PreviewKind::Markdown)
            })
            .filter(|it| {
                *it != PaneMenuItem::OpenMermaidPreview
                    || document_preview == Some(crate::files::preview::PreviewKind::Mermaid)
            })
            .collect();
        let extras = self
            .pane_menu
            .as_ref()
            .map_or(0, |m| m.module_actions.len());
        if extras > 0 {
            items.push(PaneMenuItem::Divider);
            items.extend((0..extras).map(PaneMenuItem::Module));
        }
        items
    }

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

    /// A click inside the open context menu: run the hit row, else dismiss. The
    /// Quick Actions submenu is tested first because it overlaps the parent.
    pub fn ws_menu_click(&mut self, col: u16, row: u16) {
        let in_rect = |r: &Rect| col >= r.x && col < r.right() && row >= r.y && row < r.bottom();
        let quick_hit = self.ws_menu.as_ref().and_then(|m| {
            m.quick_rects
                .iter()
                .find(|(_, r)| in_rect(r))
                .map(|(it, _)| *it)
        });
        if let Some(it) = quick_hit {
            self.ws_menu_action(it);
            return;
        }
        let hit = self
            .ws_menu
            .as_ref()
            .and_then(|m| m.items.iter().find(|(_, r)| in_rect(r)).map(|(it, _)| *it));
        match hit {
            Some(WsMenuItem::QuickActions) => {
                if let Some(menu) = self.ws_menu.as_mut() {
                    menu.quick_open = true;
                }
            }
            Some(WsMenuItem::Divider) => {} // non-interactive; keep the menu open
            Some(it) => self.ws_menu_action(it),
            None => self.ws_menu = None, // click outside dismisses
        }
    }

    /// Run a context-menu action for the menu's target, then close the menu.
    pub fn ws_menu_action(&mut self, item: WsMenuItem) {
        let Some((workspace_id, actions)) = self
            .ws_menu
            .as_ref()
            .map(|m| (m.workspace_id.clone(), m.module_actions.clone()))
        else {
            return;
        };
        self.ws_menu = None;
        let Some(index) = self
            .workspaces
            .iter()
            .position(|workspace| workspace.id == workspace_id)
        else {
            return;
        };
        let cwd = self.workspaces.get(index).map(|w| w.cwd.clone());
        let branch = self.workspaces.get(index).and_then(|w| w.branch.clone());
        match item {
            // A parent row only opens its submenu, which the click and key paths
            // handle; nothing to run here.
            WsMenuItem::QuickActions | WsMenuItem::Divider => {}
            // Pin/Unpin the right-clicked node: float it to the top of the list
            // (docs), persisted across restarts.
            WsMenuItem::Pin | WsMenuItem::Unpin => {
                let _ = self.set_workspace_pinned(index, item == WsMenuItem::Pin);
            }
            WsMenuItem::TogglePath => {
                self.config.layout.workspace_paths = !self.config.layout.workspace_paths;
                // A machine-aware client owns one combined Local/Machines
                // Workspaces shell. Its per-client state is captured by the
                // server after input dispatch and broadcast to every endpoint;
                // do not leak that display preference into one server's
                // persistent configuration.
                if !self.client_sidebar_input {
                    self.persist_config();
                }
            }
            // The right-clicked node, which needn't be the focused one.
            WsMenuItem::Module(i) => {
                if let Some(a) = actions.get(i).cloned() {
                    self.run_module_menu_action("workspace", a, Target::workspace(index));
                }
            }
            WsMenuItem::CopyPath => {
                if let Some(cwd) = cwd {
                    self.pending_clipboard = Some(cwd.to_string_lossy().into_owned());
                }
            }
            WsMenuItem::CopyBranch => {
                if let Some(branch) = branch.filter(|branch| !branch.is_empty()) {
                    self.pending_clipboard = Some(branch);
                }
            }
            WsMenuItem::Rename => self.open_ws_rename(index),
            WsMenuItem::Close => self.close_workspace(index),
            // Destructive: arm the confirm modal rather than delete immediately.
            WsMenuItem::DeleteWorktree => self.worktree_delete = Some(workspace_id),
            WsMenuItem::NewWorktree => {
                if let Some(cwd) = cwd.filter(|p| crate::git::local::is_repo(p)) {
                    self.worktree_repo = Some(cwd);
                    self.worktree_prompt = Some(String::new());
                    self.worktree_error = None;
                }
            }
            // No repo check here: it would run git on the loop, and the worker
            // reports "not a git repository" in the modal anyway.
            WsMenuItem::OpenWorktree => {
                if let Some(cwd) = cwd {
                    self.open_worktree_list(&cwd);
                }
            }
            // Both switch to the node first, then open (or focus) its dashboard.
            WsMenuItem::OpenGit => self.open_git_tab(index), // no-op for non-repos
            WsMenuItem::OpenOrch => {
                if index < self.workspaces.len() {
                    self.active_ws = index;
                    self.open_orch_board();
                }
            }
            WsMenuItem::OpenMission => self.open_mission_control(index),
        }
    }

    /// Keys for the worktree-delete confirm modal: `y`/⏎ deletes, anything else
    /// cancels (mirrors `file_delete_key`).
    pub fn worktree_delete_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                self.confirm_worktree_delete()
            }
            _ => self.worktree_delete = None,
        }
    }

    fn other_worktree_paths(&self, workspace_id: &str) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for workspace in &self.workspaces {
            if workspace.id == workspace_id {
                continue;
            }
            paths.push(workspace.cwd.clone());
            for tab in &workspace.tabs {
                for id in tab.layout.leaves() {
                    if let Some(pane) = self.panes.get(&id) {
                        paths.push(pane.cwd.clone());
                    }
                }
            }
        }
        paths
    }

    /// Admit worktree deletion to bounded background IO. Git discovery and
    /// removal can both block for a long time and must not run on the app loop.
    fn confirm_worktree_delete(&mut self) {
        let Some(workspace_id) = self.worktree_delete.take() else {
            return;
        };
        let Some(index) = self
            .workspaces
            .iter()
            .position(|workspace| workspace.id == workspace_id)
        else {
            return;
        };
        // Extract owned paths under an immutable borrow, then act (mutable).
        let target = self.workspaces.get(index).and_then(|ws| {
            ws.worktree.as_ref().filter(|m| m.linked).map(|m| {
                // Run git from the repo's main working tree (the common dir's
                // parent), so it never refuses "from inside the worktree".
                let repo = m
                    .common_dir
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| ws.cwd.clone());
                (ws.cwd.clone(), repo, m.directory_identity)
            })
        });
        let Some((path, repo, identity)) = target else {
            self.show_toast("not a worktree");
            return;
        };
        let Some(identity) = identity else {
            self.show_toast("delete failed: could not verify worktree identity");
            return;
        };
        let other_paths = self.other_worktree_paths(&workspace_id);
        if self.worktree_deletes_inflight.contains_key(&workspace_id) {
            self.show_toast("worktree deletion is already pending");
            return;
        }
        self.worktree_deletes_inflight.insert(
            workspace_id.clone(),
            PendingWorktreeDelete::unresolved(path.clone(), identity),
        );
        let id = workspace_id.clone();
        let progress_path = path.clone();
        let result = self.io_jobs.submit_parallel(self.app_tx.clone(), move |_| {
            let checked = PendingWorktreeDelete::capture(path.clone(), identity)
                .ok_or_else(|| "could not resolve worktree path".to_string())
                .and_then(|pending| {
                    ensure_worktree_identity(&path, identity)?;
                    if other_paths.iter().any(|other| {
                        let resolved = std::fs::canonicalize(other).ok();
                        pending.contains(other, resolved.as_deref())
                    }) {
                        Err("close other workspaces for this worktree before deleting".into())
                    } else {
                        Ok(pending)
                    }
                })
                .and_then(|pending| {
                    linked_worktree_branch(&repo, &path).map(|branch| (pending, branch))
                })
                .and_then(|(pending, branch)| {
                    ensure_worktree_identity(&path, identity)?;
                    Ok((pending, branch))
                });
            Box::new(move |app| {
                let checked = checked.map(|(pending, branch)| {
                    if app.worktree_deletes_inflight.contains_key(&id) {
                        app.worktree_deletes_inflight.insert(id.clone(), pending);
                    }
                    branch
                });
                app.continue_worktree_delete(id, repo, path, identity, checked);
                true
            })
        });
        if let Err(error) = result {
            self.finish_worktree_delete(&workspace_id, &progress_path, Err(error.to_string()));
        } else {
            self.show_worktree_delete_progress(&workspace_id, &progress_path);
        }
    }

    fn continue_worktree_delete(
        &mut self,
        workspace_id: String,
        repo: PathBuf,
        path: PathBuf,
        identity: crate::platform::DirectoryIdentity,
        checked: Result<Option<String>, String>,
    ) {
        let branch = match checked {
            Ok(branch) => branch,
            Err(error) => {
                self.finish_worktree_delete(&workspace_id, &path, Err(error));
                return;
            }
        };
        let still_target = self.workspaces.iter().any(|ws| {
            ws.id == workspace_id
                && crate::platform::same_path(&ws.cwd, &path)
                && ws.worktree.as_ref().is_some_and(|membership| {
                    membership.linked && membership.directory_identity == Some(identity)
                })
        });
        if !still_target {
            self.finish_worktree_delete(
                &workspace_id,
                &path,
                Err("worktree workspace changed".into()),
            );
            return;
        }
        let Some(pending) = self
            .worktree_deletes_inflight
            .get(&workspace_id)
            .filter(|pending| pending.resolved_path.is_some())
        else {
            self.finish_worktree_delete(
                &workspace_id,
                &path,
                Err("worktree path validation is incomplete".into()),
            );
            return;
        };
        // Opens admitted while the target was being resolved retain canonical
        // paths. Recheck the live set, including panes placed in other workspaces,
        // so an alias discovered late cancels deletion rather than losing files.
        if self
            .other_worktree_paths(&workspace_id)
            .iter()
            .any(|other| pending.contains(other, None))
            || self.workspaces.iter().any(|workspace| {
                workspace.id != workspace_id
                    && workspace
                        .worktree
                        .as_ref()
                        .and_then(|membership| membership.directory_identity)
                        == Some(identity)
            })
        {
            self.finish_worktree_delete(
                &workspace_id,
                &path,
                Err("close other workspaces for this worktree before deleting".into()),
            );
            return;
        }
        let provider = crate::worktree::module_remove_job(
            &self.config.worktree,
            &self.modules,
            &self.module_tokens,
            crate::module::context::build(self, "worktree.provider.remove"),
            crate::worktree::RemoveRequest {
                repo: repo.clone(),
                path: path.clone(),
                branch,
                force: true,
                expected_identity: Some(identity),
            },
        );
        match provider {
            Ok(Some(job)) => {
                if self.worktree_provider_inflight || self.pending_worktree_provider.is_some() {
                    self.finish_worktree_delete(
                        &workspace_id,
                        &path,
                        Err("a worktree provider operation is already pending".into()),
                    );
                    return;
                }
                self.pending_worktree_provider = Some(job);
                let id = workspace_id.clone();
                let rejected_path = path.clone();
                let (start, ready) = std::sync::mpsc::channel();
                let scheduled = self.schedule_pending_worktree_remove_after(
                    ready,
                    path.clone(),
                    identity,
                    move |app, result| {
                        let result = result.and_then(|()| {
                            app.remove_worktree_explicit(&repo, &path, true)
                                .map_err(|error| error.to_string())
                        });
                        app.finish_worktree_delete(&id, &path, result);
                        true
                    },
                );
                if let Err(error) = scheduled {
                    self.finish_worktree_delete(
                        &workspace_id,
                        &rejected_path,
                        Err(error.to_string()),
                    );
                } else {
                    self.close_workspace_when_saved(workspace_id, true, Some(start));
                }
            }
            Ok(None) => {
                let id = workspace_id.clone();
                let completion_path = path.clone();
                let rejected_path = path.clone();
                let (start, ready) = std::sync::mpsc::channel();
                let scheduled = self.io_jobs.submit_parallel(self.app_tx.clone(), move |_| {
                    let result = ready
                        .recv()
                        .map_err(|_| {
                            "worktree deletion was cancelled before it started".to_string()
                        })
                        .and_then(|_| ensure_worktree_identity(&path, identity))
                        .and_then(|_| linked_worktree_branch(&repo, &path))
                        .and_then(|_| ensure_worktree_identity(&path, identity))
                        .and_then(|_| {
                            crate::git::local::worktree_remove_force(&repo, &path)?;
                            if path.exists() {
                                ensure_worktree_identity(&path, identity)?;
                                std::fs::remove_dir_all(&path)
                                    .map_err(|error| error.to_string())?;
                            }
                            cleanup_empty_worktree_parent(&path);
                            Ok(())
                        });
                    Box::new(move |app| {
                        app.finish_worktree_delete(&id, &completion_path, result);
                        true
                    })
                });
                if let Err(error) = scheduled {
                    self.finish_worktree_delete(
                        &workspace_id,
                        &rejected_path,
                        Err(error.to_string()),
                    );
                } else {
                    self.close_workspace_when_saved(workspace_id, true, Some(start));
                }
            }
            Err(error) => {
                self.finish_worktree_delete(&workspace_id, &path, Err(error));
            }
        }
    }

    fn delete_progress_key(workspace_id: &str) -> crate::bar::BarWidgetKey {
        crate::bar::BarWidgetKey::new("core", format!("worktree-delete-{workspace_id}"))
    }

    fn show_worktree_delete_progress(&mut self, workspace_id: &str, path: &Path) {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("worktree");
        let label = name.chars().take(24).collect::<String>();
        if let Ok(widget) = crate::bar::BarWidget::new(
            Self::delete_progress_key(workspace_id),
            crate::bar::BarRegion::BottomRight,
            vec![crate::bar::BarSegment::text(
                format!("deleting {label}"),
                crate::bar::BarTone::Warning,
            )],
            vec![crate::bar::BarSegment::text(
                "deleting",
                crate::bar::BarTone::Warning,
            )],
            95,
        ) {
            let _ = self.bar.push_widget(widget);
        }
        self.show_toast("deleting worktree…");
    }

    fn finish_worktree_delete(
        &mut self,
        workspace_id: &str,
        path: &Path,
        result: Result<(), String>,
    ) {
        use crate::bar::NotificationLevel::{Error, Success};

        self.worktree_deletes_inflight.remove(workspace_id);
        self.bar
            .remove_widget(&Self::delete_progress_key(workspace_id).canonical());
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("worktree");
        let (toast, notification, level, ttl_ms) = match result {
            Ok(()) => (
                "worktree deleted".to_string(),
                format!("{name}: files deleted"),
                Success,
                20_000,
            ),
            Err(error) => (
                format!("delete failed: {error}"),
                format!("{name}: deletion failed: {error}"),
                Error,
                60_000,
            ),
        };
        self.show_toast(toast);
        let _ = self.bar.push_notification(
            crate::bar::NotificationPush {
                owner: None,
                text: backend::bounded_text(&notification, crate::bar::MAX_TEXT_BYTES),
                level,
                ttl_ms,
                action: None,
                value: None,
                dedupe_key: None,
            },
            Instant::now(),
        );
    }

    /// Open the rename modal for workspace `index`, pre-filled with its label.
    pub fn open_ws_rename(&mut self, index: usize) {
        if let Some(w) = self.workspaces.get(index) {
            self.ws_rename = Some(WsRename {
                workspace_id: w.id.clone(),
                buffer: w.name.clone(),
                cursor: w.name.chars().count(),
            });
        }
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

    /// Open the pane-rename modal for `pane`, pre-filled with its current name.
    pub fn open_pane_rename(&mut self, pane: PaneId) {
        let buffer = self
            .agent_names
            .iter()
            .find_map(|(name, target)| (*target == pane).then_some(name.as_str()))
            .unwrap_or("")
            .to_string();
        let cursor = buffer.chars().count();
        self.pane_rename = Some(PaneRename {
            pane,
            buffer,
            cursor,
        });
    }

    /// Key handling while the pane-rename modal is open. `Enter` applies the name
    /// (empty clears it), `Esc` cancels. Typing is restricted to the addressable
    /// grammar, so the buffer is always a valid name.
    pub fn handle_pane_rename_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.pane_rename = None,
            KeyCode::Enter => {
                if let Some(r) = self.pane_rename.take() {
                    let name = r.buffer.trim();
                    self.set_agent_name(r.pane, (!name.is_empty()).then_some(name));
                }
            }
            _ => {
                if let Some(r) = self.pane_rename.as_mut() {
                    let key = match key.code {
                        KeyCode::Char(c) => {
                            KeyEvent::new(KeyCode::Char(c.to_ascii_lowercase()), key.modifiers)
                        }
                        _ => key,
                    };
                    // Every edit must keep the name addressable: a letter first,
                    // then letters, digits, `_`, or `-`. Deleting a leading letter
                    // that would expose a digit is refused like a bad keystroke.
                    let addressable = |name: &str| {
                        let mut chars = name.chars();
                        chars.next().is_none_or(|c| c.is_ascii_lowercase())
                            && chars.all(|c| {
                                c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-'
                            })
                    };
                    line_edit::edit_line(
                        &mut r.buffer,
                        &mut r.cursor,
                        key,
                        PANE_NAME_MAX,
                        addressable,
                    );
                }
            }
        }
    }

    /// Key handling while the workspace-rename modal is open (mirrors tab rename).
    /// `Enter` commits a non-empty name (the on-disk folder is never renamed);
    /// `Esc` cancels.
    pub fn handle_ws_rename_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.ws_rename = None,
            KeyCode::Enter => {
                if let Some(r) = self.ws_rename.take() {
                    if let Some(index) = self
                        .workspaces
                        .iter()
                        .position(|workspace| workspace.id == r.workspace_id)
                    {
                        let _ = self.rename_workspace(index, &r.buffer);
                    }
                }
            }
            _ => {
                if let Some(r) = self.ws_rename.as_mut() {
                    line_edit::edit_line(&mut r.buffer, &mut r.cursor, key, WS_NAME_MAX, |_| true);
                }
            }
        }
    }

    /// Keyboard navigation for the workspace context menu. Dividers are skipped;
    /// mouse-opened menus acquire a selection on the first navigation key.
    pub fn handle_ws_menu_key(&mut self, key: KeyEvent) {
        // A stationary pointer over a different row must not undo keyboard
        // navigation when the popup is drawn again.
        self.hover = None;
        let Some(index) = self.ws_menu_target_index() else {
            self.ws_menu = None;
            return;
        };
        let items = self.ws_menu_items(index);
        let quick = self.ws_quick_actions(index);
        // While the submenu is open it owns the navigation keys, so a keyboard
        // user can reach the copy rows the mouse opens by hovering.
        if self.ws_menu.as_ref().is_some_and(|menu| menu.quick_open) && !quick.is_empty() {
            match key.code {
                KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => {
                    if let Some(menu) = self.ws_menu.as_mut() {
                        menu.quick_open = false;
                        menu.quick_selected = None;
                    }
                    return;
                }
                KeyCode::Down | KeyCode::Char('j') | KeyCode::Up | KeyCode::Char('k') => {
                    let current = self.ws_menu.as_ref().and_then(|menu| menu.quick_selected);
                    let next = if matches!(key.code, KeyCode::Up | KeyCode::Char('k')) {
                        current
                            .map(|position| position.checked_sub(1).unwrap_or(quick.len() - 1))
                            .unwrap_or(quick.len() - 1)
                    } else {
                        current.map_or(0, |position| (position + 1) % quick.len())
                    };
                    if let Some(menu) = self.ws_menu.as_mut() {
                        menu.quick_selected = Some(next);
                    }
                    return;
                }
                KeyCode::Enter => {
                    if let Some(item) = self
                        .ws_menu
                        .as_ref()
                        .and_then(|menu| menu.quick_selected)
                        .and_then(|position| quick.get(position))
                        .copied()
                    {
                        self.ws_menu_action(item);
                    }
                    return;
                }
                // Already open, so the "open the submenu" keys must not fall
                // through and reset the cursor to the first row.
                KeyCode::Right | KeyCode::Char('l') => return,
                _ => {}
            }
        }
        let selectable: Vec<usize> = items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| (*item != WsMenuItem::Divider).then_some(index))
            .collect();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.ws_menu = None,
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Up | KeyCode::Char('k') => {
                if selectable.is_empty() {
                    return;
                }
                let current = self
                    .ws_menu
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
                if let Some(menu) = self.ws_menu.as_mut() {
                    menu.selected = Some(selectable[next]);
                }
            }
            KeyCode::Enter => {
                let selected = self.ws_menu.as_ref().and_then(|menu| menu.selected);
                match selected.and_then(|index| items.get(index)).copied() {
                    Some(WsMenuItem::QuickActions) if !quick.is_empty() => {
                        if let Some(menu) = self.ws_menu.as_mut() {
                            menu.quick_open = true;
                            menu.quick_selected = Some(0);
                        }
                    }
                    Some(item) => self.ws_menu_action(item),
                    None => {}
                }
            }
            // Right / `l` only opens the submenu; other rows ignore it, so a
            // stray `l` can never run an action.
            KeyCode::Right | KeyCode::Char('l') => {
                let on_parent = self
                    .ws_menu
                    .as_ref()
                    .and_then(|menu| menu.selected)
                    .and_then(|index| items.get(index))
                    .is_some_and(|item| *item == WsMenuItem::QuickActions);
                if on_parent && !quick.is_empty() {
                    if let Some(menu) = self.ws_menu.as_mut() {
                        menu.quick_open = true;
                        menu.quick_selected = Some(0);
                    }
                }
            }
            _ => {}
        }
    }

    /// Open the pane context menu (split / close) for `pane`, anchored at the
    /// click. No-op on a dashboard tab (no real panes to act on).
    pub fn open_pane_menu(&mut self, pane: PaneId, col: u16, row: u16) {
        if self.active_is_git() || self.active_is_orch() || self.active_is_mission() {
            return;
        }
        let move_targets = self.pane_move_targets(pane);
        let can_fork = self.can_fork_pane(pane);
        let can_transpose = self
            .pane_location(pane)
            .and_then(|(workspace, tab)| self.workspaces.get(workspace)?.tabs.get(tab))
            .is_some_and(|tab| tab.layout.len() > 1);
        let link = self.link_at_screen(col, row).map(|h| h.target);
        let document_preview = match self.views.get(&pane) {
            Some(ViewKind::File(view)) => crate::files::preview::PreviewKind::for_path(&view.path)
                .map(|kind| (view.path.clone(), kind)),
            Some(ViewKind::Preview(_) | ViewKind::Diff(_)) => None,
            None => self.editor_files.get(&pane).and_then(|editor| {
                crate::files::preview::PreviewKind::for_path(&editor.path)
                    .map(|kind| (editor.path.clone(), kind))
            }),
        };
        self.pane_menu = Some(PaneMenu {
            pane,
            anchor: (col, row),
            center_on_anchor: false,
            items: Vec::new(),
            selected: None,
            move_selected: None,
            module_actions: self.module_menu_actions("pane"),
            move_targets,
            move_open: false,
            tab_rects: Vec::new(),
            can_fork,
            can_transpose,
            link,
            document_preview,
        });
    }

    /// Whether `pane` has both a native fork implementation and a safe source
    /// session. Codex deliberately has no cwd-based fallback: several rollouts
    /// commonly share a directory, so showing Fork without its exact binding
    /// would offer an action that must fail or fork the wrong conversation.
    fn can_fork_pane(&self, pane: PaneId) -> bool {
        let Some(st) = self.status.get(&pane) else {
            return false;
        };
        if !crate::agent::can_fork(&st.agent) {
            return false;
        }
        let Some(cwd) = self.panes.get(&pane).map(|pane| &pane.cwd) else {
            return false;
        };
        crate::agent::fork_session_id(
            &st.agent,
            st.agent_session
                .as_ref()
                .map(|session| session.session_id.as_str()),
            cwd,
        )
        .is_some()
    }

    /// Where this pane could move: every other real pane tab in the workspace
    /// (not the current one, not a dashboard), a fresh tab, beside or below the
    /// workspace's other panes, then a fresh tab in each other workspace. Empty
    /// when there's nowhere useful to move (one pane in one tab and workspace).
    fn pane_move_targets(&self, source: PaneId) -> Vec<(MoveTarget, String)> {
        let wsi = self.active_ws;
        let cur = self.workspaces[wsi].active_tab;
        let mut targets = Vec::new();
        for (ti, tab) in self.workspaces[wsi].tabs.iter().enumerate() {
            if ti == cur || !tab.is_renameable() {
                continue;
            }
            // A named tab shows its name; an unnamed one its number (as in the tab
            // bar), which needs no translation.
            let label = tab.name.clone().unwrap_or_else(|| format!("#{}", ti + 1));
            targets.push((MoveTarget::Tab(ti), label));
        }
        // Offer "new tab" only when it would actually separate panes or there are
        // other tabs — i.e. don't offer a pointless move for a lone pane.
        let other_tabs = !targets.is_empty();
        let many_panes = self.workspaces[wsi]
            .tabs
            .get(cur)
            .is_some_and(|t| t.layout.len() > 1);
        if other_tabs || many_panes {
            targets.push((MoveTarget::NewTab, self.catalog.menu_new_tab.to_string()));
        }
        // Then beside / below every other pane in this workspace: panes in the
        // current tab first (rearranging), then those in other pane tabs, which
        // carry their tab label so equal names stay distinguishable.
        let tabs = &self.workspaces[wsi].tabs;
        let order = std::iter::once(cur).chain((0..tabs.len()).filter(|ti| *ti != cur));
        for ti in order {
            let Some(tab) = tabs.get(ti).filter(|tab| tab.is_renameable()) else {
                continue;
            };
            for anchor in tab.layout.leaves() {
                if anchor == source {
                    continue;
                }
                let mut label = self.pane_move_label(anchor);
                if ti != cur {
                    let tab_label = tab.name.clone().unwrap_or_else(|| format!("#{}", ti + 1));
                    label = format!("{label} · {tab_label}");
                }
                for (axis, template) in [
                    (Axis::Col, self.catalog.menu_move_right_of),
                    (Axis::Row, self.catalog.menu_move_below),
                ] {
                    targets.push((
                        MoveTarget::NextTo { pane: anchor, axis },
                        template.replace("{pane}", &label),
                    ));
                }
            }
        }
        // Other workspaces come last, in sidebar order, so the rows above keep
        // their places as projects open and close.
        for (index, _) in self.workspace_display_order() {
            if index == wsi || self.workspace_delete_pending(index) {
                continue;
            }
            targets.push((
                MoveTarget::Workspace {
                    id: self.workspaces[index].id.clone(),
                    tab: None,
                },
                self.catalog
                    .menu_move_new_tab_in
                    .replace("{workspace}", &self.workspace_move_label(index)),
            ));
        }
        targets
    }

    /// A workspace's name in the move menu, with its parent folder when another
    /// open workspace has the same name.
    fn workspace_move_label(&self, index: usize) -> String {
        let workspace = &self.workspaces[index];
        let shared = self
            .workspaces
            .iter()
            .filter(|other| other.name == workspace.name)
            .count()
            > 1;
        match workspace.cwd.parent().and_then(|parent| parent.file_name()) {
            Some(parent) if shared => {
                format!("{} ({})", workspace.name, parent.to_string_lossy())
            }
            _ => workspace.name.clone(),
        }
    }

    /// A short name for a pane in the move menu: its alias, else its agent,
    /// else its numeric ID (the same ID `luvus pane` commands accept).
    fn pane_move_label(&self, pane: PaneId) -> String {
        let id = pane.0.to_string();
        let name = self.agent_name_for(pane).map(str::to_string).or_else(|| {
            self.is_agent_pane(pane)
                .then(|| self.status.get(&pane).map(|st| st.agent.clone()))
                .flatten()
                .filter(|agent| !agent.is_empty())
        });
        match name {
            Some(name) => format!("{name} ({id})"),
            None => self.catalog.menu_pane_id.replace("{id}", &id),
        }
    }

    /// Move `pane` to another tab, next to another pane, or into another
    /// workspace, keeping its process alive. Validation happens before any layout
    /// is touched, so a stale socket request cannot detach a pane. Existing-tab
    /// indices refer to the pre-move tab order. A source tab left empty is
    /// removed, and so is a source workspace left without tabs. Focus follows the
    /// pane, matching the TUI context-menu behavior.
    pub fn move_pane_to_tab(
        &mut self,
        pane: PaneId,
        target: MoveTarget,
    ) -> Result<PaneMoveResult, PaneMoveError> {
        let (src_ws, src) = self
            .pane_location(pane)
            .ok_or(PaneMoveError::PaneNotFound)?;
        if !self.workspaces[src_ws].tabs[src].is_renameable() {
            return Err(PaneMoveError::SourceNotPaneTab);
        }
        // Destination workspace, its tab (`None` = a new one), and the pane to
        // split there (`None` = that tab's focused pane).
        let (dst_ws, tab, beside) = match target {
            MoveTarget::Tab(ti) => (src_ws, Some(ti), None),
            MoveTarget::NewTab => (src_ws, None, None),
            MoveTarget::Workspace { id, tab } => {
                let index = self
                    .workspaces
                    .iter()
                    .position(|workspace| workspace.id == id)
                    .ok_or(PaneMoveError::WorkspaceNotFound)?;
                (index, tab, None)
            }
            MoveTarget::NextTo { pane: anchor, axis } => {
                if anchor == pane {
                    return Err(PaneMoveError::SamePane);
                }
                let (index, ti) = self
                    .pane_location(anchor)
                    .filter(|&(wi, ti)| self.workspaces[wi].tabs[ti].is_renameable())
                    .ok_or(PaneMoveError::TargetPaneNotFound)?;
                (index, Some(ti), Some((anchor, axis)))
            }
        };
        let same_ws = dst_ws == src_ws;
        if !same_ws && self.workspace_delete_pending(dst_ws) {
            return Err(PaneMoveError::WorkspaceDeleting);
        }
        match tab {
            Some(ti) => {
                let destination = self.workspaces[dst_ws]
                    .tabs
                    .get(ti)
                    .ok_or(PaneMoveError::TargetOutOfRange)?;
                if beside.is_none() && same_ws && ti == src {
                    return Err(PaneMoveError::SameTab);
                }
                if !destination.is_renameable() {
                    return Err(PaneMoveError::TargetNotPaneTab);
                }
            }
            None => {
                let source = &self.workspaces[src_ws];
                if same_ws && source.tabs.len() == 1 && source.tabs[src].layout.len() == 1 {
                    return Err(PaneMoveError::NoChange);
                }
            }
        }

        // Detach only after every fallible check has passed. The pane remains in
        // `App.panes`; only its layout-tree parent changes.
        let previous_focus = self.layout().focus;
        let source_id = self.workspaces[src_ws].id.clone();
        let source = &mut self.workspaces[src_ws];
        let emptied_tab = source.tabs[src].layout.remove(pane).then(|| {
            let emptied = source.tabs.remove(src);
            // Keep the source workspace on the tab it was showing.
            if source.active_tab > src || source.active_tab == source.tabs.len() {
                source.active_tab = source.active_tab.saturating_sub(1);
            }
            emptied
        });
        let destination = &mut self.workspaces[dst_ws];
        let final_tab = match tab {
            Some(ti) => {
                // Removing an earlier tab of this workspace shifts later ones down.
                let shifted = same_ws && emptied_tab.is_some() && src < ti;
                let ti = ti - usize::from(shifted);
                let layout = &mut destination.tabs[ti].layout;
                let axis = beside.map_or(Axis::Col, |(anchor, axis)| {
                    layout.focus = anchor;
                    axis
                });
                layout.split_focused(axis, pane);
                ti
            }
            None => {
                // A pane that was alone in its tab brings that tab along, so its
                // name and public ID survive.
                let tab = emptied_tab.unwrap_or_else(|| Tab::panes(TileLayout::new(pane)));
                destination.tabs.push(tab);
                destination.tabs.len() - 1
            }
        };
        destination.active_tab = final_tab;
        let destination_id = destination.id.clone();
        self.active_ws = dst_ws;
        if previous_focus != pane {
            Self::push_focus_history(&mut self.focus_history_back, previous_focus);
            self.focus_history_forward.clear();
        }
        self.zoomed = false;
        self.cancel_pane_search();
        self.scroll_pane = None;
        self.session_dirty = true;
        if self.workspaces[src_ws].tabs.is_empty() {
            // Emptied by a move, not closed by the user, so opening its folder
            // later may create it again. This also shifts `active_ws` if needed.
            self.remove_empty_workspace(src_ws, false);
        }
        if !same_ws {
            self.retarget_moved_agent(pane, &source_id, &destination_id);
        }
        let workspace = self.active_ws;
        self.emit_event(
            "pane.moved",
            serde_json::json!({
                "pane": pane.0.to_string(),
                "workspace": workspace.to_string(),
                "tab": (final_tab + 1).to_string(),
            }),
        );
        Ok(PaneMoveResult {
            workspace,
            tab: final_tab,
        })
    }

    /// Move a tab within the active workspace. `from` and `to` are zero-based
    /// final positions. The active tab follows the same tab object rather than
    /// staying on the old numeric slot.
    pub fn move_tab(&mut self, from: usize, to: usize) -> Result<usize, TabMoveError> {
        self.move_tab_in_workspace(self.active_ws, from, to)
    }

    /// Swap two tab positions in the active workspace. The active tab follows
    /// the same tab object when either swapped position contains it.
    pub fn swap_tabs(&mut self, first: usize, second: usize) -> Result<usize, TabMoveError> {
        self.swap_tabs_in_workspace(self.active_ws, first, second)
    }

    /// Move one tab by one adjacent position. `from = None` targets the active
    /// tab, which powers `luvus tab move left|right`; an explicit zero-based
    /// source powers `--tab N` and the right-click menu.
    pub fn move_tab_direction(
        &mut self,
        from: Option<usize>,
        direction: TabMoveDirection,
    ) -> Result<(usize, usize, usize), TabMoveError> {
        let from = from.unwrap_or(self.ws().active_tab);
        let to = self.adjacent_tab_position(self.active_ws, from, direction)?;
        let active = self.move_tab_in_workspace(self.active_ws, from, to)?;
        Ok((from, to, active))
    }

    fn move_tab_direction_in_workspace(
        &mut self,
        workspace: usize,
        from: usize,
        direction: TabMoveDirection,
    ) -> Result<usize, TabMoveError> {
        let to = self.adjacent_tab_position(workspace, from, direction)?;
        self.move_tab_in_workspace(workspace, from, to)
    }

    fn adjacent_tab_position(
        &self,
        workspace: usize,
        from: usize,
        direction: TabMoveDirection,
    ) -> Result<usize, TabMoveError> {
        let len = self
            .workspaces
            .get(workspace)
            .map(|ws| ws.tabs.len())
            .ok_or(TabMoveError::PositionOutOfRange)?;
        if from >= len {
            return Err(TabMoveError::PositionOutOfRange);
        }
        match direction {
            TabMoveDirection::Left => from.checked_sub(1).ok_or(TabMoveError::AlreadyFirst),
            TabMoveDirection::Right if from + 1 < len => Ok(from + 1),
            TabMoveDirection::Right => Err(TabMoveError::AlreadyLast),
        }
    }

    fn move_tab_in_workspace(
        &mut self,
        workspace: usize,
        from: usize,
        to: usize,
    ) -> Result<usize, TabMoveError> {
        let Some(ws) = self.workspaces.get(workspace) else {
            return Err(TabMoveError::PositionOutOfRange);
        };
        let len = ws.tabs.len();
        if from >= len || to >= len {
            return Err(TabMoveError::PositionOutOfRange);
        }
        if from == to {
            return Err(TabMoveError::SamePosition);
        }

        let active = ws.active_tab;
        let new_active = {
            let ws = &mut self.workspaces[workspace];
            let tab = ws.tabs.remove(from);
            ws.tabs.insert(to, tab);
            ws.active_tab = if active == from {
                to
            } else if from < active && active <= to {
                active - 1
            } else if to <= active && active < from {
                active + 1
            } else {
                active
            };
            ws.active_tab
        };
        self.session_dirty = true;
        self.emit_event(
            "tab.moved",
            serde_json::json!({
                "workspace": workspace.to_string(),
                "from": (from + 1).to_string(),
                "to": (to + 1).to_string(),
                "active": (new_active + 1).to_string(),
            }),
        );
        Ok(new_active)
    }

    fn swap_tabs_in_workspace(
        &mut self,
        workspace: usize,
        first: usize,
        second: usize,
    ) -> Result<usize, TabMoveError> {
        let Some(ws) = self.workspaces.get(workspace) else {
            return Err(TabMoveError::PositionOutOfRange);
        };
        if first >= ws.tabs.len() || second >= ws.tabs.len() {
            return Err(TabMoveError::PositionOutOfRange);
        }
        if first == second {
            return Err(TabMoveError::SamePosition);
        }

        let new_active = {
            let ws = &mut self.workspaces[workspace];
            ws.tabs.swap(first, second);
            ws.active_tab = if ws.active_tab == first {
                second
            } else if ws.active_tab == second {
                first
            } else {
                ws.active_tab
            };
            ws.active_tab
        };
        self.session_dirty = true;
        self.emit_event(
            "tab.moved",
            serde_json::json!({
                "workspace": workspace.to_string(),
                "from": (first + 1).to_string(),
                "to": (second + 1).to_string(),
                "active": (new_active + 1).to_string(),
                "mode": "swap",
            }),
        );
        Ok(new_active)
    }

    /// A click inside the open pane menu: a submenu tab (move the pane), the
    /// "Move to tab" row (open the submenu), another item (run it), else dismiss.
    pub fn pane_menu_click(&mut self, col: u16, row: u16) {
        let in_rect = |r: &Rect| col >= r.x && col < r.right() && row >= r.y && row < r.bottom();
        // A submenu tab row → move the pane there.
        let tab_hit = self.pane_menu.as_ref().and_then(|m| {
            m.tab_rects
                .iter()
                .find(|(_, r)| in_rect(r))
                .map(|(tg, _)| tg.clone())
        });
        if let Some(tg) = tab_hit {
            if let Some(pane) = self.pane_menu.as_ref().map(|m| m.pane) {
                self.pane_menu = None;
                let _ = self.move_pane_to_tab(pane, tg);
            }
            return;
        }
        let hit = self
            .pane_menu
            .as_ref()
            .and_then(|m| m.items.iter().find(|(_, r)| in_rect(r)).map(|(it, _)| *it));
        match hit {
            // Open the submenu; the tabs list appears to the side.
            Some(PaneMenuItem::MoveToTab) => {
                if let Some(m) = self.pane_menu.as_mut() {
                    m.move_open = true;
                }
            }
            Some(PaneMenuItem::Divider) => {} // non-interactive; keep the menu open
            Some(it) => self.pane_menu_action(it),
            None => self.pane_menu = None, // click outside dismisses
        }
    }

    /// Run a pane context-menu action on its target pane, then close the menu.
    pub fn pane_menu_action(&mut self, item: PaneMenuItem) {
        let Some((pane, actions, link, document_preview)) = self.pane_menu.as_ref().map(|m| {
            (
                m.pane,
                m.module_actions.clone(),
                m.link.clone(),
                m.document_preview.clone(),
            )
        }) else {
            return;
        };
        self.pane_menu = None;
        // Transpose resolves the stable menu target globally and preserves focus,
        // including after a background request has moved or closed that pane.
        if item == PaneMenuItem::Transpose {
            self.transpose_pane(pane);
            return;
        }
        // Act on the right-clicked pane, not whatever was focused before.
        self.layout_mut().focus = pane;
        match item {
            PaneMenuItem::Divider => {}
            PaneMenuItem::Module(i) => {
                if let Some(a) = actions.get(i).cloned() {
                    let mut target = Target::pane(pane);
                    target.selection = self.selection_text();
                    self.run_module_menu_action("pane", a, target);
                }
            }
            PaneMenuItem::SplitVertical => self.split(Axis::Col), // side by side
            PaneMenuItem::SplitHorizontal => self.split(Axis::Row), // stacked
            PaneMenuItem::Transpose => {} // handled above without changing focus
            PaneMenuItem::ForkPane => {
                self.fork_pane_toward(pane, Axis::Col);
            }
            PaneMenuItem::ForkPaneDown => {
                self.fork_pane_toward(pane, Axis::Row);
            }
            PaneMenuItem::OpenLink | PaneMenuItem::OpenFile => {
                if let Some(t) = link {
                    self.activate_link(t);
                }
            }
            PaneMenuItem::RunningCmd => self.open_cmd_inspect(pane),
            PaneMenuItem::RenamePane => self.open_pane_rename(pane),
            PaneMenuItem::OpenMarkdownPreview | PaneMenuItem::OpenMermaidPreview => {
                if let Some((path, kind)) = document_preview {
                    self.open_document_preview_pane(path, kind);
                }
            }
            // Handled in `pane_menu_click` (opens a submenu, keeps the menu open);
            // reachable here only via a direct call — treat as a no-op.
            PaneMenuItem::MoveToTab => {}
            PaneMenuItem::Close => self.close_pane(pane),
        }
    }

    /// Open the focused pane's context menu from the keyboard.
    ///
    /// The popup is centered on that pane when its screen rect is known, and
    /// the first action starts selected so it can be run without a pointer.
    pub fn open_focused_pane_menu(&mut self) {
        let pane = self.layout().focus;
        let anchor = self
            .pane_rects
            .iter()
            .find(|(id, _)| *id == pane)
            .map(|(_, rect)| {
                (
                    rect.x.saturating_add(rect.width / 2),
                    rect.y.saturating_add(rect.height / 2),
                )
            })
            .unwrap_or((1, 1));
        self.open_pane_menu(pane, anchor.0, anchor.1);
        if self.pane_menu.is_some() {
            // The anchor is the pane center, not a cell the user pointed at.
            // Drop the link lookup so a URL drawn there cannot become Open Link.
            if let Some(menu) = self.pane_menu.as_mut() {
                menu.link = None;
                menu.center_on_anchor = true;
            }
            let first = self
                .pane_menu_items()
                .iter()
                .position(|item| *item != PaneMenuItem::Divider);
            if let Some(menu) = self.pane_menu.as_mut() {
                menu.selected = first;
            }
        }
    }

    /// The Move to Tab row was drawn and then scrolled out of the popup.
    fn move_to_tab_row_is_undrawn(&self) -> bool {
        self.pane_menu.as_ref().is_some_and(|menu| {
            menu.items
                .iter()
                .any(|(item, rect)| *item == PaneMenuItem::MoveToTab && rect.height == 0)
        })
    }

    /// Keyboard navigation for the pane menu, matching the AGENTS and FILES menus.
    pub fn handle_pane_menu_key(&mut self, key: KeyEvent) {
        if self.pane_menu.is_none() {
            return;
        }
        if self.pane_menu.as_ref().is_some_and(|menu| menu.move_open) {
            // Keys are applied before the next draw, so this rect can still be
            // the previous frame's empty row. A keyboard selection on Move to
            // Tab keeps the submenu; the following frame reveals that parent.
            // Only a pointer-owned menu drops destinations that are not drawn.
            let keyboard_selection = self
                .pane_menu
                .as_ref()
                .is_some_and(|menu| menu.selected.is_some());
            if self.move_to_tab_row_is_undrawn() && !keyboard_selection {
                if let Some(menu) = self.pane_menu.as_mut() {
                    menu.move_open = false;
                    menu.move_selected = None;
                }
            } else {
                self.handle_pane_move_menu_key(key);
                return;
            }
        }
        let items = self.pane_menu_items();
        let selectable: Vec<usize> = items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| (*item != PaneMenuItem::Divider).then_some(index))
            .collect();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.pane_menu = None,
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Up | KeyCode::Char('k') => {
                if selectable.is_empty() {
                    return;
                }
                let current = self
                    .pane_menu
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
                if let Some(menu) = self.pane_menu.as_mut() {
                    menu.selected = Some(selectable[next]);
                }
            }
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Enter => {
                let item = self.pane_menu.as_ref().and_then(|menu| {
                    if let Some(index) = menu.selected {
                        items.get(index).copied()
                    } else if key.code == KeyCode::Enter {
                        let (col, row) = self.hover?;
                        menu.items
                            .iter()
                            .find(|(item, rect)| {
                                *item != PaneMenuItem::Divider
                                    && col >= rect.x
                                    && col < rect.right()
                                    && row >= rect.y
                                    && row < rect.bottom()
                            })
                            .map(|(item, _)| *item)
                    } else {
                        None
                    }
                });
                if item == Some(PaneMenuItem::MoveToTab) {
                    if let Some(menu) = self.pane_menu.as_mut() {
                        menu.move_open = true;
                        menu.move_selected = Some(0);
                    }
                } else if key.code == KeyCode::Enter {
                    if let Some(item) = item {
                        self.pane_menu_action(item);
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_pane_move_menu_key(&mut self, key: KeyEvent) {
        let len = self
            .pane_menu
            .as_ref()
            .map(|menu| menu.move_targets.len())
            .unwrap_or(0);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.pane_menu = None,
            KeyCode::Left | KeyCode::Char('h') => {
                // Select the parent row. A mouse-opened menu has no selection,
                // and the pointer may still be over Move to Tab; without a
                // selection the next frame treats that hover as a request to
                // open the destinations again.
                let parent = self
                    .pane_menu_items()
                    .iter()
                    .position(|item| *item == PaneMenuItem::MoveToTab);
                if let Some(menu) = self.pane_menu.as_mut() {
                    menu.move_open = false;
                    menu.move_selected = None;
                    menu.selected = parent;
                }
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                let current = self.pane_menu.as_ref().and_then(|menu| menu.move_selected);
                let next = if matches!(key.code, KeyCode::Up | KeyCode::Char('k')) {
                    current
                        .map(|index| index.checked_sub(1).unwrap_or(len - 1))
                        .unwrap_or(len - 1)
                } else {
                    current.map_or(0, |index| (index + 1) % len)
                };
                if let Some(menu) = self.pane_menu.as_mut() {
                    menu.move_selected = Some(next);
                }
            }
            KeyCode::Enter => {
                let choice = self.pane_menu.as_ref().and_then(|menu| {
                    if let Some(index) = menu.move_selected {
                        menu.move_targets
                            .get(index)
                            .map(|(target, _)| target.clone())
                    } else {
                        let (col, row) = self.hover?;
                        menu.tab_rects
                            .iter()
                            .find(|(_, rect)| {
                                col >= rect.x
                                    && col < rect.right()
                                    && row >= rect.y
                                    && row < rect.bottom()
                            })
                            .map(|(target, _)| target.clone())
                    }
                });
                if let Some(target) = choice {
                    let pane = self.pane_menu.as_ref().map(|menu| menu.pane);
                    self.pane_menu = None;
                    if let Some(pane) = pane {
                        let _ = self.move_pane_to_tab(pane, target);
                    }
                }
            }
            _ => {}
        }
    }

    /// Open the AGENTS-list context menu for `target`, anchored at the click.
    pub fn open_agent_menu(&mut self, target: AgentTarget, col: u16, row: u16) {
        // Only a live agent has a pane for an action to act on.
        let module_actions = match &target {
            AgentTarget::Live(_) => self.module_menu_actions("agent"),
            AgentTarget::Session(_) | AgentTarget::Automation(_) => Vec::new(),
        };
        self.agent_menu = Some(AgentMenu {
            target,
            anchor: (col, row),
            items: Vec::new(),
            selected: None,
            module_actions,
        });
    }

    /// A click inside the open AGENTS menu: run the hit item, else dismiss.
    pub fn agent_menu_click(&mut self, col: u16, row: u16) {
        let hit = self.agent_menu.as_ref().and_then(|m| {
            m.items
                .iter()
                .find(|(_, r)| col >= r.x && col < r.right() && row >= r.y && row < r.bottom())
                .map(|(it, _)| *it)
        });
        match hit {
            Some(AgentMenuItem::Divider) => {} // non-interactive; keep the menu open
            Some(it) => self.agent_menu_action(it),
            None => self.agent_menu = None, // click outside dismisses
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
        self.agent_menu = None;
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
            KeyCode::Esc | KeyCode::Char('q') => self.agent_menu = None,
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

    pub fn open_session_menu(
        &mut self,
        name: String,
        col: u16,
        row: u16,
        running: bool,
        current: bool,
    ) {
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
            items: Vec::new(),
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
            self.session_menu = None;
        }
    }

    pub fn session_menu_click(&mut self, col: u16, row: u16) {
        let hit = self.session_menu.as_ref().and_then(|m| {
            m.items
                .iter()
                .find(|(_, r)| col >= r.x && col < r.right() && row >= r.y && row < r.bottom())
                .map(|(it, _)| *it)
        });
        match hit {
            Some(it) => self.session_menu_action(it),
            None => self.session_menu = None,
        }
    }

    pub fn session_menu_action(&mut self, item: SessionMenuItem) {
        let Some(menu) = self.session_menu.take() else {
            return;
        };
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
            KeyCode::Esc | KeyCode::Char('q') => self.session_menu = None,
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

    fn stop_named_session(&mut self, name: String) {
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

    fn confirm_named_session_delete(&mut self) {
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
    fn begin_named_session_action(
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

    /// Key handling while the new-worktree prompt is open.
    pub fn handle_worktree_prompt_key(&mut self, key: KeyEvent) {
        if self.worktree_provider_inflight
            && self.worktree_error.as_deref() == Some("creating worktree…")
            && key.code != KeyCode::Esc
        {
            return;
        }
        match key.code {
            KeyCode::Esc => {
                self.worktree_prompt = None;
                self.worktree_repo = None;
                self.worktree_error = None;
            }
            KeyCode::Enter => {
                let branch = self.worktree_prompt.clone().unwrap_or_default();
                if let Some(repo) = self.worktree_repo.clone() {
                    match self.create_worktree(&repo, &branch) {
                        Ok(_) => {
                            // Success: close the prompt; the new workspace is focused.
                            self.worktree_prompt = None;
                            self.worktree_repo = None;
                            self.worktree_error = None;
                        }
                        Err(e) if e == WORKTREE_CREATE_PENDING => {
                            self.worktree_error = Some("creating worktree…".into());
                            let expected_repo = repo.clone();
                            let expected_branch = branch.clone();
                            let scheduled = self.schedule_pending_worktree(move |app, result| {
                                let still_pending =
                                    app.worktree_repo.as_ref().is_some_and(|current| {
                                        crate::platform::same_path(current, &expected_repo)
                                    }) && app.worktree_prompt.as_deref()
                                        == Some(expected_branch.as_str());
                                if !still_pending {
                                    app.discard_ready_worktree();
                                    return true;
                                }
                                match result {
                                    Ok(()) => match app.create_worktree(&repo, &branch) {
                                        Ok(_) => {
                                            app.worktree_prompt = None;
                                            app.worktree_repo = None;
                                            app.worktree_error = None;
                                        }
                                        Err(error) => {
                                            app.discard_ready_worktree();
                                            app.worktree_error = Some(error);
                                        }
                                    },
                                    Err(error) => app.worktree_error = Some(error),
                                }
                                true
                            });
                            if let Err(error) = scheduled {
                                self.worktree_error = Some(error);
                            }
                        }
                        // Failure (branch already checked out, dirty tree, empty
                        // name…): keep the prompt open and show why, so it's never
                        // a silent no-op.
                        Err(e) => self.worktree_error = Some(e),
                    }
                } else {
                    self.worktree_prompt = None;
                }
            }
            KeyCode::Backspace => {
                if let Some(b) = self.worktree_prompt.as_mut() {
                    b.pop();
                }
                self.worktree_error = None;
            }
            KeyCode::Char(c) => {
                if let Some(b) = self.worktree_prompt.as_mut() {
                    b.push(c);
                }
                self.worktree_error = None;
            }
            _ => {}
        }
    }

    /// The workspace menu's "Open Worktree": list every checkout of the repo at
    /// `cwd` (`git worktree list`) in a picker modal. The modal opens at once in
    /// its loading state; the scan runs on the bounded filesystem executor and
    /// lands through [`AppEvent::IoCompleted`] → [`App::apply_worktree_list`].
    /// It must not run on the loop: git stats every checkout to flag prunable
    /// ones, and a sibling checkout can sit on a stale network mount, which
    /// would freeze every attached client for as long as that stat hangs. The
    /// bound also prevents repeated close/reopen gestures from accumulating one
    /// blocked OS thread and git process per attempt.
    pub fn open_worktree_list(&mut self, cwd: &std::path::Path) {
        let generation = self.begin_worktree_list();
        let cwd = cwd.to_path_buf();
        // Snapshot the open workspace roots: the "already open" badge needs a
        // canonicalize per checkout, which is exactly the kind of stat the
        // worker exists to keep off the loop. A workspace opened mid-scan is
        // only missed on the badge — ⏎ re-resolves against live workspaces.
        let open_cwds: Vec<PathBuf> = self.workspaces.iter().map(|w| w.cwd.clone()).collect();
        let accepted = self.io_jobs.submit(self.app_tx.clone(), move || {
            let result = openable_worktrees(&cwd, &open_cwds);
            Box::new(move |app| app.apply_worktree_list(generation, result))
        });
        if let Err(error) = accepted {
            self.apply_worktree_list(generation, Err(error.to_string()));
        }
    }

    /// Establish one loading generation separately from worker admission so
    /// focused tests can apply a deterministic scan without scheduling a
    /// duplicate filesystem job.
    fn begin_worktree_list(&mut self) -> u64 {
        self.worktree_open_generation = self.worktree_open_generation.wrapping_add(1);
        let generation = self.worktree_open_generation;
        self.worktree_open = Some(WorktreeOpenList {
            generation,
            loading: true,
            error: None,
            entries: Vec::new(),
            cursor: 0,
        });
        generation
    }

    /// Close the open-worktree list. Bumps the generation so a scan still in
    /// flight for it is discarded on arrival rather than reopening the modal.
    pub fn close_worktree_list(&mut self) {
        self.worktree_open_generation = self.worktree_open_generation.wrapping_add(1);
        self.worktree_open = None;
    }

    /// Fill the open-worktree list with the scan started by
    /// [`App::open_worktree_list`]. A result whose `generation` isn't the one
    /// the current modal waits on (closed, or reopened since) is dropped. An
    /// empty listing closes the modal with a toast, as there's nothing to pick;
    /// a git failure shows in the modal so the user sees what went wrong. The
    /// entries arrive fully resolved; nothing here touches the filesystem.
    pub fn apply_worktree_list(
        &mut self,
        generation: u64,
        result: Result<Vec<WorktreeOpenEntry>, String>,
    ) -> bool {
        if self
            .worktree_open
            .as_ref()
            .is_none_or(|list| list.generation != generation)
        {
            return false;
        }
        let entries = match result {
            Ok(entries) => entries,
            Err(e) => {
                if let Some(list) = self.worktree_open.as_mut() {
                    list.loading = false;
                    list.error = Some(e);
                }
                return true;
            }
        };
        if entries.is_empty() {
            self.close_worktree_list();
            self.show_toast(self.catalog.no_worktrees_found);
            return true;
        }
        if let Some(list) = self.worktree_open.as_mut() {
            list.loading = false;
            list.entries = entries;
            list.cursor = 0;
        }
        true
    }

    /// The workspace already showing `path`, if any (see [`checkout_idx_in`]).
    /// Stats `path` and every workspace root, so it's for the user's own pick
    /// on ⏎ — the listing resolves its badges on the worker instead.
    fn workspace_idx_for_path(&self, path: &std::path::Path) -> Option<usize> {
        checkout_idx_in(path, self.workspaces.iter().map(|w| w.cwd.as_path()))
    }

    /// Keys for the open-worktree list modal: ↑/↓ (or k/j) move, ⏎ opens the
    /// highlighted checkout — focusing the existing workspace when it's already
    /// open, a worktree is one place — esc closes.
    pub fn handle_worktree_open_key(&mut self, key: KeyEvent) {
        let Some(list) = self.worktree_open.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.close_worktree_list(),
            KeyCode::Up | KeyCode::Char('k') => list.cursor = list.cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                list.cursor = (list.cursor + 1).min(list.entries.len().saturating_sub(1));
            }
            // Nothing to pick yet; the rows are still being listed.
            KeyCode::Enter if list.loading => {}
            KeyCode::Enter => {
                let path = list.entries.get(list.cursor).map(|e| e.path.clone());
                self.close_worktree_list();
                if let Some(path) = path {
                    if let Some(idx) = self.workspace_idx_for_path(&path) {
                        self.active_ws = idx;
                    } else {
                        self.create_workspace_at(path);
                    }
                }
            }
            _ => {}
        }
    }

    /// A click on open-worktree list row `i`: highlight it, then open it by the
    /// same path ⏎ takes, so the mouse and the keyboard can't diverge. An index
    /// from a stale frame is ignored rather than opening the wrong checkout.
    pub fn worktree_open_click(&mut self, i: usize) {
        let Some(list) = self.worktree_open.as_mut() else {
            return;
        };
        if i >= list.entries.len() {
            return;
        }
        list.cursor = i;
        self.handle_worktree_open_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    }

    /// Focus an exact zero-based tab position in the active workspace.
    pub fn focus_tab(&mut self, index: usize) -> Result<(), TabFocusError> {
        self.focus_tab_in_workspace(self.active_ws, index)
    }

    /// Rename an exact zero-based tab in the active workspace. Empty text clears
    /// the custom label; dashboards retain their fixed product labels.
    pub fn rename_tab(&mut self, index: usize, name: &str) -> Result<(), TabRenameError> {
        self.rename_tab_in_workspace(self.active_ws, index, name)
    }

    fn rename_tab_in_workspace(
        &mut self,
        workspace: usize,
        index: usize,
        name: &str,
    ) -> Result<(), TabRenameError> {
        let name = name.trim();
        if name.chars().count() > TAB_NAME_MAX {
            return Err(TabRenameError::NameTooLong);
        }
        let tab = self
            .workspaces
            .get_mut(workspace)
            .and_then(|ws| ws.tabs.get_mut(index))
            .ok_or(TabRenameError::PositionOutOfRange)?;
        if !tab.is_renameable() {
            return Err(TabRenameError::Dashboard);
        }
        tab.name = (!name.is_empty()).then(|| name.to_string());
        self.session_dirty = true;
        Ok(())
    }

    fn focus_tab_in_workspace(
        &mut self,
        workspace: usize,
        index: usize,
    ) -> Result<(), TabFocusError> {
        if self
            .workspaces
            .get(workspace)
            .is_none_or(|ws| index >= ws.tabs.len())
        {
            return Err(TabFocusError::PositionOutOfRange);
        }
        let pane = self.workspaces[workspace].tabs[index].layout.focus;
        self.focus_location(workspace, index, pane);
        Ok(())
    }

    fn switch_tab(&mut self, i: usize) {
        let _ = self.focus_tab(i);
    }

    fn cycle_tab(&mut self, delta: isize) {
        let workspace = self.active_ws;
        let ws = &self.workspaces[workspace];
        let n = ws.tabs.len() as isize;
        if n > 0 {
            let tab = (((ws.active_tab as isize + delta) % n + n) % n) as usize;
            let pane = ws.tabs[tab].layout.focus;
            self.focus_location(workspace, tab, pane);
        }
    }

    /// Rescan the agents' on-disk session stores for sessions you can reopen,
    /// dropping any whose project already has that agent running live, and any
    /// the user has dismissed from the list.
    /// Synchronous rescan — used by on-demand API calls (`agent.sessions`) and
    /// tests. The periodic path in `detect_tick` runs the same scan on a worker
    /// thread instead and applies it via [`Self::apply_scanned_sessions`].
    fn refresh_resumable(&mut self) {
        let found = crate::agent::recent_sessions(12);
        self.apply_scanned_sessions(found);
    }

    /// Fold a finished process scan into `proc_commands`, re-keyed from child
    /// pids to panes. Returns whether the scan directly changed visible agent
    /// lifecycle state. Process-cache churn alone stays clean because the next
    /// detection tick decides whether it changes an identity or status. A
    /// `None` result means the scan could not run at all, so the previous mapping
    /// is *kept* rather than cleared — dropping it would silently demote every
    /// agent back to text-only detection.
    pub(crate) fn apply_proc_scan(&mut self, found: Option<HashMap<u32, Vec<String>>>) -> bool {
        self.proc_scan_inflight = false;
        let demand_inflight = std::mem::take(&mut self.proc_scan_demand_inflight);
        let demanded_panes = std::mem::take(&mut self.proc_scan_demand_panes_inflight);
        let Some(by_pid) = found else {
            self.proc_scan_unavailable = true;
            if self.runtime_clients_attached {
                for status in self.status.values_mut() {
                    status.force_detect = true;
                }
            }
            if demand_inflight && self.proc_scan_failure_retries > 0 {
                self.proc_scan_failure_retries -= 1;
                self.proc_scan_requested = true;
                self.proc_scan_requested_panes.extend(
                    demanded_panes
                        .into_iter()
                        .filter(|id| self.panes.contains_key(id)),
                );
            } else {
                self.proc_scan_failure_retries = 0;
                let affected = self
                    .automation
                    .automations
                    .iter()
                    .filter_map(|automation| match automation.target {
                        crate::automation::AutomationTarget::ActiveAgent {
                            pane_id,
                            durable: Some(_),
                            ..
                        } if demanded_panes.contains(&PaneId(pane_id)) => {
                            Some(automation.id.clone())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                let changed = !affected.is_empty();
                for id in affected {
                    self.automation.ready_active_targets.remove(&id);
                    self.automation
                        .active_target_states
                        .insert(id, crate::automation::ActiveTargetState::NeedsRebind);
                }
                return changed;
            }
            return false;
        };
        let was_unavailable = std::mem::replace(&mut self.proc_scan_unavailable, false);
        let mut next: HashMap<PaneId, Vec<String>> = HashMap::new();
        for (id, pane) in self.panes.iter() {
            let pid = pane.child_pid.load(std::sync::atomic::Ordering::SeqCst);
            if let Some(cmds) = (pid != 0).then(|| by_pid.get(&pid)).flatten() {
                next.insert(*id, cmds.clone());
            }
        }
        let missing_demanded_panes: Vec<PaneId> = demanded_panes
            .into_iter()
            .filter(|id| self.panes.contains_key(id) && !next.contains_key(id))
            .collect();
        if !missing_demanded_panes.is_empty() && self.proc_scan_failure_retries > 0 {
            self.proc_scan_failure_retries -= 1;
            self.proc_scan_requested = true;
            self.proc_scan_requested_panes
                .extend(missing_demanded_panes);
        } else if demand_inflight {
            self.proc_scan_failure_retries = 0;
        }
        let mut lifecycle_changed = false;
        let child_started = std::mem::take(&mut self.proc_child_started);
        for (id, cmds) in &next {
            // A successful Unix scan includes at least the pane's shell. Empty
            // means the process table could not see this root, so it is not
            // evidence that an agent exited.
            if cmds.is_empty() {
                continue;
            }
            self.drop_reports_older_than_agent(*id, cmds, &child_started);
            lifecycle_changed |= self.note_automation_worker_processes(*id, cmds);
            let base = self
                .panes
                .get(id)
                .map(|p| p.command.clone())
                .unwrap_or_default();
            let Some(st) = self.status.get_mut(id) else {
                continue;
            };
            let bound_agent = st
                .agent_session
                .as_ref()
                .map(|s| s.agent.as_str())
                .or(st.program_status_agent.as_deref());
            let Some(bound_agent) = bound_agent else {
                st.agent_absent_scans = 0;
                // Any program can report from a plain shell, and a Ctrl+C or
                // crash never sends the clear. Once two scans see only the
                // shell root, reports before the first one lost their producer.
                // Also mark result-only producers as left behind, so their
                // retained results cannot own a replacement agent's state.
                let returned_to_shell = cmds.len() == 1
                    && detect::is_shell_command(&cmds[0])
                    && st
                        .program_status
                        .as_ref()
                        .is_some_and(|store| store.has_current_reports());
                if !returned_to_shell {
                    st.program_status_exit_boundary = None;
                    continue;
                }
                let Some(pane) = self.panes.get(id) else {
                    continue;
                };
                let Some(boundary) = st.program_status_exit_boundary.take() else {
                    st.program_status_exit_boundary = Some(pane.program_status_revision());
                    self.proc_scan_requested = true;
                    self.proc_scan_failure_retries = dispatch::PROC_SCAN_FAILURE_RETRIES;
                    continue;
                };
                pane.program_status_process_exited_through(boundary);
                if let Some(store) = pane.take_pending_program_status() {
                    st.sync_program_status(store, &self.manifests);
                }
                // Reports made during the observation window survive this
                // boundary, and their output may already have been consumed
                // by the pending demand. This shell-only scan is their first
                // observation, so arm one more throttled scan for them.
                if st
                    .program_status
                    .as_ref()
                    .is_some_and(|store| store.has_current_reports())
                {
                    st.program_status_exit_boundary = Some(pane.program_status_revision());
                    self.proc_scan_requested = true;
                    self.proc_scan_failure_retries = dispatch::PROC_SCAN_FAILURE_RETRIES;
                }
                self.detection_dirty.insert(*id);
                continue;
            };
            if self.manifests.process_has_agent(cmds, bound_agent) {
                st.agent_absent_scans = 0;
                st.program_status_exit_boundary = None;
                continue;
            }
            if st.program_status_exit_boundary.is_none() {
                st.program_status_exit_boundary = self
                    .panes
                    .get(id)
                    .map(|pane| pane.program_status_revision());
            }

            st.agent_absent_scans = st.agent_absent_scans.saturating_add(1);
            if st.agent_absent_scans < 2 {
                self.proc_scan_requested = true;
                self.proc_scan_failure_retries = dispatch::PROC_SCAN_FAILURE_RETRIES;
                continue;
            }

            // The agent process has been absent from two real process-table
            // snapshots. Treat that as an intentional/complete return to the
            // shell: keeping the session here would make persistence relaunch
            // it after a detach + later restart. If another recognised agent is
            // already running, publish that identity while its own session hook
            // catches up; otherwise this is now a plain shell pane.
            st.agent_session = None;
            st.program_status_agent = None;
            st.agent_absent_scans = 0;
            st.agent = self.manifests.agent_in_processes(cmds).unwrap_or(base);
            if let Some(pane) = self.panes.get(id) {
                if !self.manifests.is_agent(&st.agent) && st.agent_report.is_none() {
                    pane.note_published_title(&None);
                }
                pane.program_status_process_exited_through(
                    st.program_status_exit_boundary.take().unwrap_or(0),
                );
                if let Some(store) = pane.take_pending_program_status() {
                    st.sync_program_status(store, &self.manifests);
                }
            }
            st.force_detect = true;
            self.detection_dirty.insert(*id);
            lifecycle_changed = true;
        }
        let processes_changed = self.proc_commands != next;
        self.proc_commands = next;
        if processes_changed || was_unavailable {
            for status in self.status.values_mut() {
                status.force_detect = true;
            }
        }
        if lifecycle_changed {
            self.session_dirty = true;
        }
        lifecycle_changed
    }

    /// An agent started from a shell cannot own a report that was already there
    /// before it, and neither can anything else still running in the pane when
    /// every process is newer than the report. The program that sent it exited
    /// without clearing it, so it must not decide the agent's state.
    fn drop_reports_older_than_agent(
        &mut self,
        id: PaneId,
        cmds: &[String],
        child_started: &HashMap<u32, Option<Duration>>,
    ) {
        let (Some(pane), Some(st)) = (self.panes.get(&id), self.status.get_mut(&id)) else {
            return;
        };
        if !st
            .program_status
            .as_ref()
            .is_some_and(|store| store.has_current_reports())
            || !detect::is_shell_command(&cmds[0])
            || self.manifests.agent_in_processes(cmds).is_none()
        {
            return;
        }
        let root = pane.child_pid.load(std::sync::atomic::Ordering::SeqCst);
        if root == 0 {
            return;
        }
        let started = match child_started.get(&root) {
            Some(Some(started)) => *started,
            Some(None) => return,
            None => {
                // This scan began before the report was known. Ask for one
                // that also reads start times.
                self.proc_scan_requested = true;
                self.proc_scan_failure_retries = dispatch::PROC_SCAN_FAILURE_RETRIES;
                return;
            }
        };
        let Some(boundary) = pane.program_status_revision_before(started) else {
            return;
        };
        pane.program_status_process_exited_through(boundary);
        if let Some(store) = pane.take_pending_program_status() {
            st.sync_program_status(store, &self.manifests);
        }
        self.detection_dirty.insert(id);
    }

    /// Fold a finished session scan into the sidebar list. Returns whether the
    /// visible list changed (→ repaint). Also prunes `dismissed_sessions` to
    /// ids the scan still sees, so the set can't grow for the life of the
    /// server (a dismissal only means anything while its session is on disk).
    pub(crate) fn apply_scanned_sessions(&mut self, found: Vec<crate::agent::SessionInfo>) -> bool {
        self.sessions_scan_inflight = false;
        let on_disk: HashSet<&str> = found.iter().map(|s| s.session_id.as_str()).collect();
        self.dismissed_sessions
            .retain(|id| on_disk.contains(id.as_str()));
        let open: HashSet<(String, PathBuf)> = self
            .status
            .iter()
            .filter(|(_, s)| crate::agent::is_resumable(&s.agent))
            .filter_map(|(id, s)| self.panes.get(id).map(|p| (s.agent.clone(), p.cwd.clone())))
            .collect();
        let dismissed = &self.dismissed_sessions;
        let fresh: Vec<crate::agent::SessionInfo> = found
            .into_iter()
            .filter(|s| {
                !dismissed.contains(&s.session_id)
                    && !open.contains(&(s.agent.clone(), s.cwd.clone()))
            })
            .collect();
        let changed = fresh.len() != self.resumable.len()
            || fresh
                .iter()
                .zip(&self.resumable)
                .any(|(a, b)| a.session_id != b.session_id);
        self.resumable = fresh;
        changed
    }

    #[cfg(test)]
    pub(crate) fn set_agent_row_title_for_session(
        &mut self,
        agent: String,
        session_id: String,
        title: Option<String>,
    ) -> bool {
        set_owned_agent_session_title(
            &mut self.agent_title_sessions,
            agent,
            session_id,
            title,
            None,
        )
        .expect("the test helper writes only unowned title keys")
    }

    pub(crate) fn clear_agent_row_titles_for_owner(&mut self, owner: &str) -> bool {
        let mut changes = AgentTitleChanges::default();
        self.agent_title_panes.retain(|&id, title| {
            let remove = title.owner.as_deref() == Some(owner);
            if remove {
                changes.panes.insert(id);
            }
            !remove
        });
        self.agent_title_sessions.retain(|agent, sessions| {
            sessions.retain(|session_id, title| {
                let remove = title.owner.as_deref() == Some(owner);
                if remove {
                    changes.session(agent, session_id);
                }
                !remove
            });
            !sessions.is_empty()
        });
        self.publish_agent_row_title_changes(changes)
    }

    /// Module events ask clients to refresh the snapshot. Only update caches
    /// for affected panes, or an unrelated edit can swallow a pending OSC event.
    fn publish_agent_row_title_changes(&self, mut changes: AgentTitleChanges) -> bool {
        if changes.panes.is_empty() && changes.sessions.is_empty() {
            return false;
        }
        if !changes.sessions.is_empty() {
            for (&id, status) in &self.status {
                let Some(session) = &status.agent_session else {
                    continue;
                };
                if crate::agent::canonical_builtin(&session.agent)
                    .and_then(|agent| changes.sessions.get(agent))
                    .is_some_and(|ids| ids.contains(&session.session_id))
                {
                    changes.panes.insert(id);
                }
            }
        }
        for id in changes.panes {
            if let Some(pane) = self.panes.get(&id) {
                pane.note_published_title(&self.agent_session_title(id));
            }
        }
        crate::ipc::api::publish_event(&self.events, "agent.title_changed", json!({}));
        true
    }

    pub(crate) fn agent_row_title_for_session(
        &self,
        agent: &str,
        session_id: &str,
    ) -> Option<&str> {
        let agent = crate::agent::canonical_builtin(agent)?;
        self.agent_title_sessions
            .get(agent)?
            .get(session_id)
            .map(|title| title.text.as_str())
            .filter(|title| !title.is_empty())
    }

    /// Remove a resumable session from the sidebar list. Hides it for the rest of
    /// the run (so the periodic rescan doesn't bring it back) — it does NOT touch
    /// the agent's stored session on disk.
    pub fn dismiss_session(&mut self, idx: usize) {
        if idx >= self.resumable.len() {
            return;
        }
        let s = self.resumable.remove(idx);
        self.dismissed_sessions.insert(s.session_id);
    }

    /// Reopen a resumable session (from the AGENTS sidebar): spawn a pane in the
    /// session's directory — reusing its workspace if one exists, else a new workspace —
    /// and run the agent's resume command.
    pub fn resume_session(&mut self, idx: usize) {
        let Some(s) = self.resumable.get(idx).cloned() else {
            return;
        };
        if self.worktree_delete_pending_for(&s.cwd, None) {
            self.show_toast("worktree deletion is still pending");
            return;
        }
        if !self.worktree_deletes_inflight.is_empty() {
            let pending = self.worktree_deletes_inflight.clone();
            let cwd = s.cwd.clone();
            let result = self.io_jobs.submit_parallel(self.app_tx.clone(), move |_| {
                let (membership, resolved) = worktree_membership_probe(&cwd, true);
                Box::new(move |app| {
                    let Some(current) = app.resumable.iter().position(|candidate| {
                        candidate.agent == s.agent
                            && candidate.session_id == s.session_id
                            && crate::platform::same_path(&candidate.cwd, &s.cwd)
                    }) else {
                        return false;
                    };
                    // A deletion may have completed or another one started
                    // while the path was resolved. Check the new set afresh.
                    if app.worktree_deletes_inflight != pending {
                        app.resume_session(current);
                    } else if resolved.is_none() {
                        app.show_toast("could not verify session path during worktree deletion");
                    } else if app.worktree_delete_pending_for(&cwd, resolved.as_deref()) {
                        app.show_toast("worktree deletion is still pending");
                    } else {
                        app.resume_session_checked(s, Some((membership, resolved.unwrap())));
                    }
                    true
                })
            });
            if let Err(error) = result {
                self.show_toast(format!("could not check session path: {error}"));
            }
            return;
        }
        self.resume_session_checked(s, None);
    }

    fn resume_session_checked(
        &mut self,
        s: crate::agent::SessionInfo,
        checked_path: Option<(Option<crate::git::WorktreeMembership>, PathBuf)>,
    ) {
        let Some(resume) = crate::agent::resume_command(&s.agent, &s.session_id) else {
            return;
        };
        let cwd = checked_path
            .as_ref()
            .map(|(_, cwd)| cwd)
            .unwrap_or(&s.cwd)
            .clone();
        let Some(id) = self.spawn_resume_pane(cwd.clone(), &resume) else {
            return;
        };
        let tab = Tab::panes(TileLayout::new(id));
        // Per the Layout setting, reuse the session's own workspace (or the workspace at
        // its cwd); otherwise open it as a tab in the currently active workspace.
        let target = if self.config.layout.resume_in_new_workspace {
            self.workspaces.iter().position(|w| {
                crate::platform::same_path(&w.cwd, &s.cwd)
                    || crate::platform::same_path(&w.cwd, &cwd)
            })
        } else {
            (!self.workspaces.is_empty()).then_some(self.active_ws)
        }
        .filter(|&index| !self.workspace_delete_pending(index));
        if let Some(wi) = target {
            self.active_ws = wi;
            let ws = &mut self.workspaces[wi];
            ws.tabs.push(tab);
            ws.active_tab = ws.tabs.len() - 1;
        } else {
            let branch = git_branch(&cwd);
            self.workspaces.push(Workspace {
                id: crate::ids::public_id("workspace"),
                name: ws_name(&cwd),
                cwd: cwd.clone(),
                branch,
                git_ahead_behind: None,
                pinned: false,
                worktree: checked_path
                    .map(|(membership, _)| membership)
                    .unwrap_or_else(|| worktree_membership(&cwd)),
                tabs: vec![tab],
                active_tab: 0,
            });
            self.active_ws = self.workspaces.len() - 1;
        }
        if let Some(st) = self.status.get_mut(&id) {
            st.agent = s.agent.clone();
            st.agent_session = Some(AgentSession {
                agent: s.agent.clone(),
                session_id: s.session_id.clone(),
            });
        }
        self.mode = Mode::Normal;
        self.resumable.retain(|r| r.session_id != s.session_id);
    }

    /// Focus a pane anywhere (used when clicking an agent in the global list).
    /// The node a pane lives in, or `None` if the pane is already gone. Used to
    /// label a pane with its node (name / branch) in the API and events.
    pub fn workspace_of_pane(&self, id: PaneId) -> Option<&Workspace> {
        self.workspaces
            .iter()
            .find(|ws| ws.tabs.iter().any(|t| t.layout.leaves().contains(&id)))
    }

    /// The reusable preview owned by the active workspace, if it is still a
    /// live native view. Preview identity is workspace-scoped: focusing a
    /// preview must never change the active workspace as a side effect.
    fn active_preview_view(&self) -> Option<PaneId> {
        let workspace = self.ws();
        self.preview_views.iter().copied().find(|id| {
            self.views.contains_key(id) && workspace.tabs.iter().any(|tab| tab.layout.contains(*id))
        })
    }

    fn push_focus_history(history: &mut Vec<PaneId>, id: PaneId) {
        if history.last() == Some(&id) {
            return;
        }
        if history.len() == FOCUS_HISTORY_LIMIT {
            history.remove(0);
        }
        history.push(id);
    }

    fn set_focus_location(&mut self, workspace: usize, tab: usize, id: PaneId) {
        self.active_ws = workspace;
        self.workspaces[workspace].active_tab = tab;
        self.workspaces[workspace].tabs[tab].layout.focus = id;
        self.cancel_pane_search();
        self.scroll_pane = None;
        self.mode = Mode::Normal;
    }

    pub(crate) fn focus_location(&mut self, workspace: usize, tab: usize, id: PaneId) {
        let current = self.layout().focus;
        let location_changed = self.active_ws != workspace
            || self.workspaces[workspace].active_tab != tab
            || current != id;
        if location_changed {
            Self::push_focus_history(&mut self.focus_history_back, current);
            self.focus_history_forward.clear();
            self.set_focus_location(workspace, tab, id);
        } else {
            self.mode = Mode::Normal;
        }
    }

    fn focus_pane_global(&mut self, id: PaneId) {
        let mut found = None;
        for (wi, ws) in self.workspaces.iter().enumerate() {
            for (ti, tab) in ws.tabs.iter().enumerate() {
                if tab.layout.leaves().contains(&id) {
                    found = Some((wi, ti));
                }
            }
        }
        if let Some((wi, ti)) = found {
            self.focus_location(wi, ti, id);
        }
    }

    /// Move backward through pane focus history. Dead panes are discarded
    /// lazily, so closing a tab or workspace cannot strand navigation.
    fn focus_history_back(&mut self) {
        let current = self.layout().focus;
        while let Some(target) = self.focus_history_back.pop() {
            if target == current {
                continue;
            }
            if let Some((workspace, tab)) = self.pane_location(target) {
                Self::push_focus_history(&mut self.focus_history_forward, current);
                self.set_focus_location(workspace, tab, target);
                return;
            }
        }
    }

    /// Move forward after one or more history-back jumps. Any ordinary focus
    /// change clears this stack and begins a new history branch.
    fn focus_history_forward(&mut self) {
        let current = self.layout().focus;
        while let Some(target) = self.focus_history_forward.pop() {
            if target == current {
                continue;
            }
            if let Some((workspace, tab)) = self.pane_location(target) {
                Self::push_focus_history(&mut self.focus_history_back, current);
                self.set_focus_location(workspace, tab, target);
                return;
            }
        }
    }

    fn cycle_workspace(&mut self, delta: isize) {
        let n = self.workspaces.len() as isize;
        let mut workspace = self.active_ws as isize;
        // Skip workspaces without tabs: they have no pane to focus.
        for _ in 0..n {
            workspace = ((workspace + delta) % n + n) % n;
            let ws = &self.workspaces[workspace as usize];
            if let Some(tab) = ws.tabs.get(ws.active_tab) {
                let pane = tab.layout.focus;
                self.focus_pane_global(pane);
                return;
            }
        }
    }

    fn focus_dir(&mut self, dir: Dir) {
        let area = self.last_pane_area;
        let current = self.layout().focus;
        self.layout_mut().focus_dir(area, dir);
        let next = self.layout().focus;
        self.layout_mut().focus = current;
        self.focus_pane_global(next);
    }

    /// Cycle focus within the current tab's leaf order, wrapping at both ends.
    /// Used by tmux-style `o` and the mobile header's previous/next halves.
    fn cycle_pane(&mut self, delta: isize) {
        let leaves = self.layout().leaves();
        if leaves.len() < 2 {
            return;
        }
        let focus = self.layout().focus;
        let idx = leaves.iter().position(|&id| id == focus).unwrap_or(0);
        let len = leaves.len() as isize;
        let next = leaves[((idx as isize + delta) % len + len) as usize % leaves.len()];
        self.focus_pane_global(next);
    }

    fn focus_next_pane(&mut self) {
        self.cycle_pane(1);
    }

    // ── pane resize (docs/27) ───────────────────────────────────────────────

    /// Start a divider drag if `(c, r)` grabs one (RESIZE-2). Returns whether a
    /// drag began, so the mouse handler can skip selection/focus.
    /// The focused pane's close button sits on the top-right **border** cell,
    /// which for a stacked pane lands exactly on the horizontal divider. Resize
    /// must yield there, or the divider grab zone swallows every click on the ✕
    /// and the pane can't be closed by mouse.
    /// True if `(c, r)` lands on pane **border chrome**: a title strip, the ⤢/⤡
    /// zoom toggle, or the ✕ close button. These live on the top border row,
    /// exactly where a resize grab band would otherwise claim the press, so every
    /// resize path excludes them. A title click can then focus its pane without
    /// unexpectedly starting a resize. On a stacked split this matters most,
    /// since the divider line is the lower pane's top border.
    fn on_pane_chrome(&self, c: u16, r: u16) -> bool {
        fn hit(rc: Rect, c: u16, r: u16) -> bool {
            c >= rc.x && c < rc.right() && r >= rc.y && r < rc.bottom()
        }
        self.pane_close_rect.is_some_and(|rc| hit(rc, c, r))
            || self.pane_zoom_rect.is_some_and(|rc| hit(rc, c, r))
            || self.pane_title_rects.iter().any(|(_, rc)| hit(*rc, c, r))
    }

    pub fn begin_resize(&mut self, c: u16, r: u16) -> bool {
        // Pane border chrome (title, ⤢ zoom, ✕ close) always wins the click, even
        // though it sits on the seam a resize would otherwise grab. This keeps
        // title focus and the two buttons reliable on stacked splits.
        if self.active_is_git() || self.active_is_orch() || self.on_pane_chrome(c, r) {
            return false;
        }
        // A cell inside a pane's *content* belongs to the pane, never to the
        // divider. `RESIZE_GRAB_TOL` makes the grab band ±2 cells wide so the
        // seam is comfortable to hit, but the gap between panes is only one
        // column — so without this the band reaches ~2 columns into each
        // neighbour and swallows clicks meant for the terminal (and starts a
        // resize the user never asked for, since `begin_resize` runs before
        // selection and mouse-forwarding). Content-exclusion also clips the band
        // back to the seam itself (borders + gap), so the tolerance only ever
        // helps you *hit* the seam, never bleeds a resize into a pane; `Ctrl`+drag
        // (`begin_resize_nearest`) stays the deliberate grab-from-anywhere path.
        if self.pane_content_at(c, r).is_some() {
            return false;
        }
        let area = self.last_pane_area;
        match self.layout().divider_at(area, c, r, RESIZE_GRAB_TOL) {
            Some(d) => {
                self.resize_drag = Some(ResizeDrag {
                    path: d.path,
                    axis: d.axis,
                });
                true
            }
            None => false,
        }
    }

    /// Start a drag of the divider nearest `(c, r)` — the `Ctrl`+drag path
    /// (RESIZE-5). Skips a pane that tracks the mouse itself (a TUI agent).
    pub fn begin_resize_nearest(&mut self, c: u16, r: u16) -> bool {
        if self.active_is_git() || self.active_is_orch() || self.on_pane_chrome(c, r) {
            return false;
        }
        let over_mouse_app = self
            .pane_rects
            .iter()
            .find(|(_, rect)| c >= rect.x && c < rect.right() && r >= rect.y && r < rect.bottom())
            .and_then(|(id, _)| self.panes.get(id))
            .is_some_and(|p| p.mouse_mode().report);
        if over_mouse_app {
            return false;
        }
        let area = self.last_pane_area;
        match self.layout().nearest_divider(area, c, r) {
            Some(d) => {
                self.resize_drag = Some(ResizeDrag {
                    path: d.path,
                    axis: d.axis,
                });
                true
            }
            None => false,
        }
    }

    /// Drive the active resize from the cursor position (RESIZE-2).
    pub fn update_resize(&mut self, c: u16, r: u16) {
        let Some(drag) = self.resize_drag.as_ref() else {
            return;
        };
        let path = drag.path.clone();
        let axis = drag.axis;
        let area = self.last_pane_area;
        if let Some(rect) = self.layout().node_rect(area, &path) {
            let ratio = match axis {
                Axis::Col => c.saturating_sub(rect.x) as f32 / rect.width.max(1) as f32,
                Axis::Row => r.saturating_sub(rect.y) as f32 / rect.height.max(1) as f32,
            };
            self.layout_mut().set_ratio(area, &path, ratio);
        }
    }

    /// End an active resize drag (RESIZE-2).
    pub fn end_resize(&mut self) {
        self.resize_drag = None;
    }

    /// Recompute the divider under the cursor for the hover highlight (RESIZE-4).
    pub fn update_hover_divider(&mut self, c: u16, r: u16) {
        self.hover_divider =
            // Mirror `begin_resize`'s content-rect rule, or the divider would
            // highlight over cells that no longer grab it.
            if self.active_is_git()
                || self.active_is_orch()
                || self.on_pane_chrome(c, r)
                || self.pane_content_at(c, r).is_some()
            {
                None
            } else {
                let area = self.last_pane_area;
                self.layout().divider_at(area, c, r, RESIZE_GRAB_TOL)
            };
    }

    /// The sidebar whose draggable edge seam is at `(c, r)`, if any (docs/29).
    /// Only the rendered `│` rule grabs. Pane borders and content remain owned by
    /// the pane, while the sidebar body remains owned by its docks. Keeping one
    /// exact visual target makes the hover affordance match the drag behavior on
    /// both sides and prevents an invisible grab band from stealing edge input.
    fn sidebar_seam_at(&self, c: u16, r: u16) -> Option<Side> {
        // The seam spans the full frame visually, but only the pane lane is a
        // resize target. The tab and status rows own their cells; in particular,
        // an overflowing tab strip places its left navigation arrow directly on
        // the left seam column.
        if r < self.last_pane_area.y || r >= self.last_pane_area.bottom() {
            return None;
        }
        for (seam, side) in [(self.left_seam, Side::Left), (self.right_seam, Side::Right)] {
            let Some(seam) = seam else { continue };
            if r < seam.y || r >= seam.bottom() {
                continue;
            }
            if c == seam.x {
                return Some(side);
            }
        }
        None
    }

    /// Start dragging a sidebar's edge to resize it (docs/29). Returns whether a
    /// drag began, so the mouse handler can claim the press before selection.
    /// The dock divider under `(c, r)`, if any.
    ///
    /// Exact row, deliberately: unlike a pane divider — which sits in a gap
    /// between borders and can afford [`RESIZE_GRAB_TOL`] slack — this rule has
    /// dock rows immediately above and below it, and any tolerance at all would
    /// swallow clicks meant for a file or an agent. The target is still a
    /// full-width row, so it stays easy to hit.
    pub fn dock_divider_at(&self, c: u16, r: u16) -> Option<(Side, usize)> {
        self.dock_dividers
            .iter()
            .find(|(side, _, dy)| {
                let within = match side {
                    Side::Left => self.left_seam.is_some_and(|s| c <= s.x),
                    Side::Right => self.right_seam.is_some_and(|s| c >= s.x),
                };
                within && r == *dy
            })
            .map(|(side, index, _)| (*side, *index))
    }

    pub fn begin_dock_resize(&mut self, c: u16, r: u16) -> bool {
        match self.dock_divider_at(c, r) {
            Some(target) => {
                self.dock_resize = Some(target);
                true
            }
            None => false,
        }
    }

    /// Drive the active dock resize from the cursor row: the dragged divider
    /// moves to `r`, and the two docks it separates absorb the change. Every
    /// other dock on that side keeps its height.
    ///
    /// Like the sidebar-width drag this updates live but does **not** persist;
    /// `save_sidebars` runs once on release, keeping the disk write off the
    /// drag path.
    pub fn update_dock_resize(&mut self, _c: u16, r: u16) {
        let Some((side, index)) = self.dock_resize else {
            return;
        };
        // Rebuild the current pixel heights from the rendered dividers, so the
        // drag works from what the user can see rather than from weights that
        // may have been normalised differently.
        let dividers: Vec<u16> = self
            .dock_dividers
            .iter()
            .filter(|(s, _, _)| *s == side)
            .map(|(_, _, dy)| *dy)
            .collect();
        let state = self.sidebars.get(side);
        let n = state.docks.len();
        if n < 2 || index >= dividers.len() {
            return;
        }
        let mut heights = self.dock_heights(side);
        if heights.len() != n {
            return;
        }
        // The pair either side of this divider trade rows; the total they own
        // is fixed, so nothing below shifts.
        let pair = heights[index].saturating_add(heights[index + 1]);
        // Below twice the floor there is no split that keeps both docks at it,
        // and clamping only the first would push the second under. Refuse the
        // drag instead of breaking the invariant.
        if pair < MIN_DOCK_HEIGHT.saturating_mul(2) {
            return;
        }
        let top = dividers[index];
        let start = top.saturating_sub(heights[index]);
        let want = r.saturating_sub(start);
        let max = pair.saturating_sub(MIN_DOCK_HEIGHT);
        let first = want.clamp(MIN_DOCK_HEIGHT, max.max(MIN_DOCK_HEIGHT));
        heights[index] = first;
        heights[index + 1] = pair.saturating_sub(first);
        self.sidebars.get_mut(side).weights = heights;
    }

    /// The rendered height of each dock on `side`, derived from the dividers.
    fn dock_heights(&self, side: Side) -> Vec<u16> {
        let dividers: Vec<u16> = self
            .dock_dividers
            .iter()
            .filter(|(s, _, _)| *s == side)
            .map(|(_, _, dy)| *dy)
            .collect();
        let n = self.sidebars.get(side).docks.len();
        let seam = match side {
            Side::Left => self.left_seam,
            Side::Right => self.right_seam,
        };
        let Some(seam) = seam else {
            return Vec::new();
        };
        let mut heights = Vec::with_capacity(n);
        let mut y = seam.y.saturating_add(crate::ui::SIDEBAR_CHROME_ROWS);
        for i in 0..n {
            let end = dividers.get(i).copied().unwrap_or(seam.bottom());
            heights.push(end.saturating_sub(y));
            y = end.saturating_add(1);
        }
        heights
    }

    pub fn end_dock_resize(&mut self) {
        if self.dock_resize.take().is_some() {
            self.save_sidebars();
        }
    }

    pub fn begin_sidebar_resize(&mut self, c: u16, r: u16) -> bool {
        match self.sidebar_seam_at(c, r) {
            Some(side) => {
                self.sidebar_resize = Some(side);
                true
            }
            None => false,
        }
    }

    /// Drive the active sidebar resize from the cursor column. Updates the width
    /// live but does **not** persist: `save_sidebars` (a disk write) runs once on
    /// release, keeping the drag off the config-write path (the perf memory).
    pub fn update_sidebar_resize(&mut self, c: u16, _r: u16) {
        let Some(side) = self.sidebar_resize else {
            return;
        };
        let main = self.last_main_area;
        // The other sidebar's current rendered width, derived from its seam, so
        // the drag can never push the panes below the 24-column content floor.
        let other = match side {
            Side::Left => self
                .right_seam
                .map_or(0, |s| main.right().saturating_sub(s.x)),
            Side::Right => self
                .left_seam
                .map_or(0, |s| s.x.saturating_sub(main.x).saturating_add(1)),
        };
        // The left seam sits on the sidebar's *last* column (width-1), so its width
        // is the cursor column plus one; the right seam is the sidebar's *first*
        // column, so its width counts back from the right edge.
        let want = match side {
            Side::Left => c.saturating_sub(main.x).saturating_add(1),
            Side::Right => main.right().saturating_sub(c),
        };
        // Clamp to the supported range and to whatever still leaves 24 columns of
        // content; `.max(MIN)` guarantees a valid clamp range on a tiny terminal.
        let cap = main
            .width
            .saturating_sub(24 + other)
            .clamp(SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX);
        self.sidebars.get_mut(side).width = want.clamp(SIDEBAR_WIDTH_MIN, cap);
    }

    /// Finish a sidebar resize and persist the new width once (docs/29).
    pub fn end_sidebar_resize(&mut self) {
        if self.sidebar_resize.take().is_some() {
            self.save_sidebars();
        }
    }

    /// Recompute which sidebar edge (if any) the cursor is over, for the hover
    /// highlight (mirrors `update_hover_divider`).
    pub fn update_hover_sidebar(&mut self, c: u16, r: u16) {
        self.hover_sidebar = self.sidebar_seam_at(c, r);
    }

    /// Enter keyboard resize mode (RESIZE-3) — a no-op with nothing to resize.
    fn enter_resize_mode(&mut self) {
        if self.active_is_git() || self.active_is_orch() || self.layout().len() < 2 {
            return;
        }
        self.mode = Mode::Resize;
        let msg = self.catalog.mode_resize_hint;
        self.show_toast(msg);
    }

    /// Wait briefly for both OS child status and drained PTY output, regardless
    /// of which notification arrives first. The existing runtime deadline wakes
    /// a quiet server if either source fails to report.
    fn note_pty_exit(
        &mut self,
        id: PaneId,
        io_closed: bool,
        status: Option<PtyExitStatus>,
    ) -> bool {
        if !self.panes.contains_key(&id) {
            return false;
        }
        let pending = self
            .pending_pty_exits
            .entry(id)
            .or_insert_with(|| PendingPtyExit {
                io_closed: false,
                status: None,
                deadline: Instant::now() + PTY_EXIT_GRACE,
            });
        pending.io_closed |= io_closed;
        if let Some(status) = status {
            pending.status = Some(status);
        }
        if pending.io_closed && pending.status.is_some() {
            self.finish_pty_exit(id);
            return true;
        }
        false
    }

    fn finish_pty_exit(&mut self, id: PaneId) {
        let status = self
            .pending_pty_exits
            .get(&id)
            .and_then(|pending| pending.status.as_ref())
            .cloned()
            .unwrap_or_default();
        let class = if status.signal.is_some() {
            crate::logging::ExitClass::Signaled
        } else if status.exit_code.is_some() {
            crate::logging::ExitClass::Exited
        } else {
            crate::logging::ExitClass::Unknown
        };
        crate::logging::event(
            crate::logging::EventKind::PtyExit,
            &[
                crate::logging::Field::PaneId(u64::from(id.0)),
                crate::logging::Field::ExitClass(class),
            ],
        );
        self.emit_backend_terminal_event(
            id,
            "terminal.exited",
            json!({"exit_code":status.exit_code,"signal":status.signal}),
        );
        if let Some(pane) = self.panes.get(&id) {
            pane.program_status_process_exited();
        }
        // Natural exit is irreversible. Keep the exit cause even if the writer is busy.
        self.finalizing_pty_exit = Some(id);
        self.commit_close_pane(id);
        self.finalizing_pty_exit = None;
    }

    fn tick_pty_exits(&mut self, now: Instant) -> bool {
        let due = self
            .pending_pty_exits
            .iter()
            .filter_map(|(&id, pending)| (now >= pending.deadline).then_some(id))
            .collect::<Vec<_>>();
        for id in &due {
            self.finish_pty_exit(*id);
        }
        !due.is_empty()
    }

    /// Tear down the per-leaf runtime state shared by every close path.
    fn drop_leaf_runtime(&mut self, id: PaneId) {
        let detail = if self.finalizing_pty_exit == Some(id) {
            let status = self
                .pending_pty_exits
                .get(&id)
                .and_then(|pending| pending.status.as_ref())
                .cloned()
                .unwrap_or_default();
            json!({"reason":"exited","exit_code":status.exit_code,"signal":status.signal})
        } else if let Some(status) = self
            .pending_pty_exits
            .get(&id)
            .and_then(|pending| pending.status.as_ref())
        {
            json!({"reason":"closed","exit_code":status.exit_code,"signal":status.signal})
        } else {
            json!({"reason":"closed"})
        };
        self.emit_backend_terminal_event(id, "terminal.closed", detail);
        self.pending_pty_exits.remove(&id);
        self.runtime_cwd_dirty_panes.remove(&id);
        self.backend_terminal_index.retain(|_, pane| *pane != id);
        self.backend_labels.remove(&id);
        self.backend_non_restorable.remove(&id);
        self.forget_automation_worker(id);
        self.resume_jobs.remove(&id);
        self.resume_watches.remove(&id);
        self.pending_native_resume.remove(&id);
        self.backend_published_revisions.remove(&id);
        self.agent_title_panes.remove(&id);
        self.cancel_backend_revision_waits(id);
        let reported = self
            .reported_usage
            .iter()
            .filter_map(|(key, owner)| (owner.pane == id).then_some(key.clone()))
            .collect::<Vec<_>>();
        for key in reported {
            self.reported_usage.remove(&key);
            self.agent_usage.remove(&key);
            self.usage_mtimes.remove(&key);
        }
        self.forwarded_key_presses.retain(|_, held| held.pane != id);
        self.panes.remove(&id);
        self.status.remove(&id);
        self.views.remove(&id);
        // Parked `wait.output` calls can never see new output on a dead pane, and
        // every close path (close_pane, close_tab, close_workspace) funnels
        // through here — so cancellation cannot be forgotten by a new path.
        self.cancel_output_waits(id);
        self.cancel_agent_waits(id);
        self.editor_files.remove(&id); // untrack an editor pane's file (docs/38)
        self.module_panes.remove(&id); // untrack a module pane (MOD-2)
        self.preview_views.remove(&id); // forget a closed reusable preview pane
        if self.scroll_pane == Some(id) {
            self.scroll_pane = None; // don't leave scroll mode pointing at a dead pane
        }
        if self
            .pane_search
            .as_ref()
            .is_some_and(|search| search.pane == id)
        {
            self.pane_search = None;
        }
        if self.copy_mode.is_some_and(|copy| copy.pane == id) {
            self.copy_mode = None; // the pane is gone; there is no viewport to restore
        }
        if self
            .diff_agent_picker
            .as_ref()
            .is_some_and(|picker| picker.view == id)
        {
            self.diff_agent_picker = None; // the picker cannot outlive its DIFF view
        }
        crate::logging::event(
            crate::logging::EventKind::PaneClose,
            &[crate::logging::Field::PaneId(u64::from(id.0))],
        );
    }

    /// Release the application-level ownership attached to a pane that is
    /// being closed. Tab and workspace closes remove several leaves at once,
    /// so this must remain separate from layout mutation.
    fn release_leaf_ownership(&mut self, id: PaneId) {
        // Drop any live alias for the dead pane so a name never resolves to a
        // reallocated pane id (agent_names is ephemeral by design).
        self.agent_names.retain(|_, pane| *pane != id);
        // Drop an agent pin for the dead pane (per-session, id-keyed).
        self.pinned_agents.remove(&id);
        // Auto-release any orchestration leases the dead pane held (ORCH-2), so a
        // crashed/closed worker can't hold file paths forever.
        let released = self.orch.release_pane_leases(id.0);
        if !released.is_empty() {
            self.orch.save();
            self.emit_event(
                "lease.released",
                serde_json::json!({ "pane": id.0.to_string(), "leases": released }),
            );
        }
        // Durable worktree/workspace bindings remain available to reopen, but
        // the task must stop pointing at a pane that no longer exists.
        self.orch_unbind_pane(id.0);
    }

    fn pane_holds_resume_hint(&self, id: PaneId) -> bool {
        self.panes.get(&id).is_some_and(|pane| {
            pane.resume()
                .lock()
                .ok()
                .is_some_and(|resume| resume.command().is_some())
        })
    }

    fn commit_close_pane(&mut self, id: PaneId) {
        self.focus_history_back.retain(|pane| *pane != id);
        self.focus_history_forward.retain(|pane| *pane != id);
        crate::orch::worker::discard(id);
        let owner = self.pane_location(id);
        let durable = self
            .automation
            .automations
            .iter()
            .filter_map(|automation| match automation.target {
                crate::automation::AutomationTarget::ActiveAgent {
                    pane_id,
                    durable: Some(_),
                    ..
                } if pane_id == id.0 => Some(automation.id.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        for automation_id in durable {
            self.automation.ready_active_targets.remove(&automation_id);
            self.automation.active_target_states.insert(
                automation_id.clone(),
                crate::automation::ActiveTargetState::NeedsRebind,
            );
            if let Some(automation) = self.automation.automation(&automation_id).cloned() {
                self.emit_event(
                    "automation.rebound",
                    crate::automation::definition_target_event(
                        &automation,
                        crate::automation::ActiveTargetState::NeedsRebind,
                    ),
                );
            }
        }
        self.expire_active_agent_targets(
            Some(id),
            "active-agent automation target pane closed",
            crate::automation::unix_now(),
        );
        let resume_scrub = self.pane_holds_resume_hint(id);
        self.drop_leaf_runtime(id);
        self.release_leaf_ownership(id);
        self.session_dirty = true;
        if resume_scrub {
            self.persist_session_now = true;
        }
        if let Some((workspace, tab)) = owner {
            let tab_is_empty = self.workspaces[workspace].tabs[tab].layout.remove(id);
            if tab_is_empty {
                self.close_empty_tab(workspace, tab);
            }
        }
        self.emit_event("pane.closed", serde_json::json!({"pane": id.0.to_string()}));
    }

    /// Remove an empty tab by location without changing a surviving caller's view.
    fn close_empty_tab(&mut self, workspace_index: usize, tab_index: usize) {
        let caller_focus = self.layout().focus;
        let owner_focus = self.workspaces[workspace_index].tabs
            [self.workspaces[workspace_index].active_tab]
            .layout
            .focus;

        self.active_ws = workspace_index;
        self.workspaces[workspace_index].active_tab = tab_index;
        self.close_active_tab();

        if let Some((workspace, tab)) = self.pane_location(owner_focus) {
            self.workspaces[workspace].active_tab = tab;
        }
        if let Some((workspace, tab)) = self.pane_location(caller_focus) {
            self.active_ws = workspace;
            self.workspaces[workspace].active_tab = tab;
        }
    }

    fn close_active_tab(&mut self) {
        let workspace_index = self.active_ws;
        let ws = &mut self.workspaces[self.active_ws];
        let tab_index = ws.active_tab;
        let mut removed = false;
        if ws.active_tab < ws.tabs.len() {
            ws.tabs.remove(ws.active_tab);
            removed = true;
        }
        if removed {
            crate::logging::event(
                crate::logging::EventKind::TabClose,
                &[
                    crate::logging::Field::WorkspaceIndex(workspace_index as u64),
                    crate::logging::Field::TabIndex(tab_index as u64),
                ],
            );
        }
        if ws.tabs.is_empty() {
            self.close_active_ws();
        } else if ws.active_tab >= ws.tabs.len() {
            ws.active_tab = ws.tabs.len() - 1;
        }
    }

    fn close_active_ws(&mut self) {
        if self.active_ws < self.workspaces.len() {
            self.remove_empty_workspace(self.active_ws, true);
        }
    }

    /// Drop a workspace whose last tab is gone. `suppress_reopen` records that
    /// the user closed it, so launching from its folder does not reopen it.
    fn remove_empty_workspace(&mut self, index: usize, suppress_reopen: bool) {
        let closed_workspace_id = self.workspaces[index].id.clone();
        let closed_root = self.workspaces[index].cwd.clone();
        if self.workspaces.len() > 1 {
            self.fail_pending_files_api_for_root(
                &closed_root,
                "workspace closed while FILES was loading",
            );
            self.fail_pending_diff_api_for_root(
                &closed_root,
                "workspace closed while DIFF was refreshing",
            );
        }
        self.clear_workspace_transients(&closed_workspace_id);
        self.workspaces.remove(index);
        if suppress_reopen {
            self.remember_closed_workspace_path(closed_root);
        }
        self.repair_active_workspace_after_removal(index);
        self.emit_event(
            "workspace.closed",
            serde_json::json!({"workspace": index.to_string()}),
        );
        crate::logging::event(
            crate::logging::EventKind::WorkspaceClose,
            &[crate::logging::Field::WorkspaceIndex(index as u64)],
        );
    }

    /// Keep the client usable after its final project closes by immediately
    /// creating a neutral terminal at `$HOME`. It uses the ordinary workspace,
    /// tab, pane, and PTY paths, so there is no separate Home UI or terminal mode.
    fn all_workspaces_closed(&mut self) {
        self.session_dirty = true;
        self.persist_session_now = true;
        self.fail_pending_files_api("no active workspace while FILES was loading");
        self.fail_pending_diff_api("no active workspace while DIFF was refreshing");
        self.ensure_workspace_for_terminal();
    }

    /// Close a workspace and all of its panes.
    fn close_workspace(&mut self, index: usize) {
        self.close_workspace_with_suppression(index, true);
    }

    /// CWD rehoming may empty a workspace as an implementation detail. That is
    /// not a user removal, so launching from its root later may open it again.
    fn close_workspace_after_rehome(&mut self, index: usize) {
        self.close_workspace_with_suppression(index, false);
    }

    fn close_workspace_with_suppression(&mut self, index: usize, suppress_reopen: bool) {
        let Some(ws) = self.workspaces.get(index) else {
            return;
        };
        self.close_workspace_when_saved(ws.id.clone(), suppress_reopen, None);
    }

    fn close_workspace_when_saved(
        &mut self,
        id: String,
        suppress_reopen: bool,
        start: Option<Sender<()>>,
    ) {
        let Some(ws) = self.workspaces.iter().find(|ws| ws.id == id) else {
            return;
        };
        let panes = ws.tabs.iter().flat_map(|tab| tab.layout.leaves()).collect();
        self.close_or_save(
            panes,
            CloseAction::Workspace {
                id,
                suppress_reopen,
                start,
            },
        );
    }

    fn commit_close_workspace(
        &mut self,
        workspace_id: &str,
        suppress_reopen: bool,
        ids: &[PaneId],
    ) {
        let Some(index) = self
            .workspaces
            .iter()
            .position(|workspace| workspace.id == workspace_id)
        else {
            return self.close_original_panes(ids);
        };
        let leaves: Vec<_> = self.workspaces[index]
            .tabs
            .iter()
            .flat_map(|tab| tab.layout.leaves())
            .collect();
        if !same_leaves(ids, &leaves) {
            return self.close_original_panes(ids);
        }
        let closed_workspace_id = self.workspaces[index].id.clone();
        let closed_root = self.workspaces[index].cwd.clone();
        if self.workspaces.len() > 1 {
            self.fail_pending_files_api_for_root(
                &closed_root,
                "workspace closed while FILES was loading",
            );
            self.fail_pending_diff_api_for_root(
                &closed_root,
                "workspace closed while DIFF was refreshing",
            );
        }
        let resume_scrub = ids.iter().any(|id| self.pane_holds_resume_hint(*id));
        for id in ids {
            self.drop_leaf_runtime(*id);
            self.release_leaf_ownership(*id);
        }
        self.clear_workspace_transients(&closed_workspace_id);
        self.workspaces.remove(index);
        self.session_dirty = true;
        if resume_scrub {
            self.persist_session_now = true;
        }
        if suppress_reopen {
            self.remember_closed_workspace_path(closed_root);
        }
        self.repair_active_workspace_after_removal(index);
        self.emit_event(
            "workspace.closed",
            serde_json::json!({"workspace": index.to_string()}),
        );
        crate::logging::event(
            crate::logging::EventKind::WorkspaceClose,
            &[crate::logging::Field::WorkspaceIndex(index as u64)],
        );
    }

    /// Restore a valid active selection before workspace-removal observers run.
    /// Module hooks build their context synchronously during `emit_event`, so
    /// publishing the shortened list with the old index can panic immediately.
    fn repair_active_workspace_after_removal(&mut self, removed_index: usize) {
        if self.workspaces.is_empty() {
            self.all_workspaces_closed();
        } else if self.active_ws > removed_index {
            self.active_ws -= 1;
        } else if self.active_ws >= self.workspaces.len() {
            self.active_ws = self.workspaces.len() - 1;
        }
    }

    /// Dismiss deferred UI actions whose stable target is being removed.
    fn clear_workspace_transients(&mut self, workspace_id: &str) {
        if self
            .ws_rename
            .as_ref()
            .is_some_and(|rename| rename.workspace_id == workspace_id)
        {
            self.ws_rename = None;
        }
        if self.worktree_delete.as_deref() == Some(workspace_id) {
            self.worktree_delete = None;
        }
    }

    /// Close a tab and all its panes (the "X" button / prefix+X).
    fn close_tab(&mut self, index: usize) {
        let ws = &self.workspaces[self.active_ws];
        let Some(tab) = ws.tabs.get(index) else {
            return;
        };
        self.close_or_save(
            tab.layout.leaves(),
            CloseAction::Tab(ws.id.clone(), tab.id.clone()),
        );
    }

    // A split or move can change the topology while the snapshot is being
    // written. Never remove a new leaf or lose a moved original one.
    fn close_original_panes(&mut self, ids: &[PaneId]) {
        for &id in ids {
            if self.pane_location(id).is_some() {
                self.commit_close_pane(id);
            }
        }
    }

    fn commit_close_tab(&mut self, workspace_id: &str, tab_id: &str, ids: &[PaneId]) {
        let Some(workspace_index) = self.workspaces.iter().position(|ws| ws.id == workspace_id)
        else {
            return self.close_original_panes(ids);
        };
        let Some(index) = self.workspaces[workspace_index]
            .tabs
            .iter()
            .position(|tab| tab.id == tab_id)
        else {
            return self.close_original_panes(ids);
        };
        if !same_leaves(
            ids,
            &self.workspaces[workspace_index].tabs[index].layout.leaves(),
        ) {
            return self.close_original_panes(ids);
        }
        let resume_scrub = ids.iter().any(|id| self.pane_holds_resume_hint(*id));
        for id in ids {
            self.drop_leaf_runtime(*id);
            self.release_leaf_ownership(*id);
        }
        let ws = &mut self.workspaces[workspace_index];
        ws.tabs.remove(index);
        if ws.tabs.is_empty() {
            self.commit_close_workspace(&self.workspaces[workspace_index].id.clone(), true, &[]);
        } else if ws.active_tab >= ws.tabs.len() {
            ws.active_tab = ws.tabs.len() - 1;
        } else if ws.active_tab > index {
            ws.active_tab -= 1;
        }
        self.session_dirty = true;
        if resume_scrub {
            self.persist_session_now = true;
        }
        self.emit_event(
            "tab.closed",
            serde_json::json!({"tab": (index + 1).to_string()}),
        );
        crate::logging::event(
            crate::logging::EventKind::TabClose,
            &[
                crate::logging::Field::WorkspaceIndex(workspace_index as u64),
                crate::logging::Field::TabIndex(index as u64),
            ],
        );
    }
}

fn same_leaves(original: &[PaneId], live: &[PaneId]) -> bool {
    let original: HashSet<_> = original.iter().collect();
    original.len() == live.len() && live.iter().all(|id| original.contains(id))
}

/// Reject a checkout that replaced the directory shown when deletion was armed.
fn ensure_worktree_identity(
    path: &std::path::Path,
    expected: crate::platform::DirectoryIdentity,
) -> Result<(), String> {
    if crate::platform::directory_identity(path) == Some(expected) {
        Ok(())
    } else {
        Err("worktree changed since deletion was confirmed".into())
    }
}

fn cleanup_empty_worktree_parent(path: &std::path::Path) {
    if let Some(parent) = path.parent() {
        if parent.starts_with(crate::persist::config_dir().join("worktrees")) {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

/// Resolve an exact, non-main linked worktree before a destructive operation.
/// This shells out to Git and must only be called off-loop from UI actions.
fn linked_worktree_branch(
    repo: &std::path::Path,
    path: &std::path::Path,
) -> Result<Option<String>, String> {
    let worktrees = crate::git::local::worktrees(repo)?;
    let canonical_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    worktrees
        .iter()
        .find(|worktree| {
            !worktree.is_main
                && std::fs::canonicalize(&worktree.path)
                    .map(|candidate| crate::platform::same_path(&candidate, &canonical_path))
                    .unwrap_or(false)
        })
        .map(|worktree| worktree.branch.clone())
        .ok_or_else(|| "worktree removal target is not a linked worktree".into())
}

fn ws_name(cwd: &std::path::Path) -> String {
    cwd.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace")
        .to_string()
}

/// Group linked worktrees under their main checkout for the WORKSPACES list.
/// `nodes[i]` is `(git common dir, is-linked-worktree)`. Returns `(index,
/// is_member)` in draw order: a root (main checkout / non-repo node) followed
/// immediately by every linked worktree that shares its common dir. Two passes
/// so a worktree nests under its main checkout when open (pass 0 seeds groups at
/// roots only), and pass 1 still emits an orphan worktree whose checkout is not.
fn group_worktrees(nodes: &[(Option<&std::path::Path>, bool)]) -> Vec<(usize, bool)> {
    let n = nodes.len();
    let mut out = Vec::with_capacity(n);
    let mut placed = vec![false; n];
    for pass in 0..2 {
        for i in 0..n {
            if placed[i] || (pass == 0 && nodes[i].1) {
                continue;
            }
            placed[i] = true;
            out.push((i, false));
            if let Some(dir) = nodes[i].0 {
                for (j, node) in nodes.iter().enumerate() {
                    if j != i && !placed[j] && node.1 && node.0 == Some(dir) {
                        placed[j] = true;
                        out.push((j, true));
                    }
                }
            }
        }
    }
    out
}

/// The checkouts of the repo at `cwd` a user can open as a workspace: every
/// entry of `git worktree list` except bare ones (no working files) and
/// prunable leftovers whose folder is already gone, each flagged `open` when
/// one of `open_cwds` (the workspace roots) is the same checkout. Runs git,
/// a stat and a canonicalize per entry, so callers on the app loop hand it to
/// a worker thread.
fn openable_worktrees(
    cwd: &std::path::Path,
    open_cwds: &[PathBuf],
) -> Result<Vec<WorktreeOpenEntry>, String> {
    let wts = crate::git::local::worktrees(cwd)?;
    Ok(wts
        .into_iter()
        .filter(|w| !w.bare && w.path.is_dir())
        .map(|w| WorktreeOpenEntry {
            open: checkout_idx_in(&w.path, open_cwds.iter().map(PathBuf::as_path)).is_some(),
            path: w.path,
            branch: w.branch,
            head: w.head,
            is_main: w.is_main,
        })
        .collect())
}

/// The position in `cwds` of the folder that is the same checkout as `path`,
/// if any. Both sides are canonicalized so a symlinked cwd (macOS `/tmp`)
/// still matches, and the final comparison is [`crate::platform::same_path`]
/// so spelling variance (Windows case, separators, the `\\?\` prefix) can't
/// read as "not open" when canonicalization falls back to the raw path
/// (docs/43 WIN-6). Stats every path it's given: keep it off the app loop
/// unless the paths are the user's own pick.
fn checkout_idx_in<'a>(
    path: &std::path::Path,
    cwds: impl IntoIterator<Item = &'a std::path::Path>,
) -> Option<usize> {
    let canon = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let target = canon(path);
    cwds.into_iter()
        .position(|cwd| crate::platform::same_path(&canon(cwd), &target))
}

/// `~/.luvus/worktrees/<repo>/` — the folder that holds all of `repo`'s luvus
/// worktrees. Nested under the **main** worktree's name so every checkout of one
/// repo groups under a single folder (same rule `create_worktree` uses).
fn worktrees_dir_for(repo: &std::path::Path) -> PathBuf {
    let repo_name = crate::git::local::worktrees(repo)
        .ok()
        .and_then(|wts| {
            wts.into_iter()
                .find(|w| w.is_main)
                .map(|w| ws_name(&w.path))
        })
        .unwrap_or_else(|| ws_name(repo));
    persist::config_dir().join("worktrees").join(repo_name)
}

/// Worktree grouping for a workspace at `cwd` (docs/18 WT): its git common dir, if
/// `cwd` is inside a repo. Workspaces that share one group together in the sidebar.
pub(crate) fn worktree_membership(cwd: &std::path::Path) -> Option<crate::git::WorktreeMembership> {
    worktree_membership_probe(cwd, false).0
}

fn worktree_membership_probe(
    cwd: &Path,
    resolve_without_git: bool,
) -> (Option<crate::git::WorktreeMembership>, Option<PathBuf>) {
    let common_dir = crate::git::local::common_dir(cwd);
    let resolved = (common_dir.is_some() || resolve_without_git)
        .then(|| std::fs::canonicalize(cwd).ok())
        .flatten();
    let membership = common_dir.map(|common_dir| {
        // A *linked* worktree's common dir lives in the repo's main working tree,
        // so it is never inside this checkout's own folder. `common_dir` is
        // already canonical; canonicalize `cwd` too or a symlinked path (macOS
        // `/tmp` → `/private/tmp`) reads as linked when it is the main tree.
        let real = resolved.as_deref().unwrap_or(cwd);
        let linked = !common_dir.starts_with(real);
        crate::git::WorktreeMembership {
            common_dir,
            directory_identity: crate::platform::directory_identity(real),
            linked,
        }
    });
    (membership, resolved)
}

/// Re-spawn a saved module pane if its module is still installed + runnable;
/// returns the pane + its tracking record, or `None` to fall back to a shell.
fn restore_module_pane(
    module_runtime: (&crate::module::ModuleRegistry, &HashMap<String, String>),
    mid: &str,
    ep: &str,
    id: PaneId,
    app_tx: &Sender<AppEvent>,
    history_budget_bytes: usize,
    appearance: crate::terminal::appearance::PaneAppearance,
) -> Option<(Pane, crate::module::ModulePaneRecord)> {
    let (modules, module_tokens) = module_runtime;
    let m = modules.find(mid).filter(|m| m.is_runnable())?;
    let argv = m
        .manifest
        .panes
        .iter()
        .find(|p| p.id == ep)
        .map(|p| p.command.clone())?;
    let ctx = serde_json::json!({ "invocation_source": "restore" });
    let env = crate::module::runtime::env(
        m,
        // A snapshot may name the module by its install shorthand, which
        // `find` accepts but the token map (keyed by manifest id) does not.
        module_tokens.get(m.id.as_str())?,
        &ctx,
        vec![("LUVUS_MODULE_ENTRYPOINT_ID".to_string(), ep.to_string())],
    );
    let pane = Pane::spawn_command(
        id,
        80,
        24,
        m.root.clone(),
        app_tx.clone(),
        &argv,
        &env,
        history_budget_bytes,
        appearance,
    )
    .ok()?;
    Some((
        pane,
        crate::module::ModulePaneRecord {
            module_id: m.id.clone(),
            entrypoint: ep.to_string(),
        },
    ))
}

/// The current git branch for `cwd`, if it's inside a repo. Reads `.git/HEAD`
/// directly (no subprocess) — walks up to find the repo, follows a `.git` file
/// for worktrees, and returns a short SHA when detached.
pub(crate) fn git_branch(cwd: &std::path::Path) -> Option<String> {
    let mut dir = Some(cwd);
    while let Some(d) = dir {
        let dot_git = d.join(".git");
        let head = if dot_git.is_dir() {
            dot_git.join("HEAD")
        } else if dot_git.is_file() {
            // Worktree/submodule: ".git" file points at the real gitdir.
            let txt = std::fs::read_to_string(&dot_git).ok()?;
            let rel = txt.strip_prefix("gitdir:")?.trim();
            let gitdir = d.join(rel);
            gitdir.join("HEAD")
        } else {
            dir = d.parent();
            continue;
        };
        let content = std::fs::read_to_string(head).ok()?;
        let content = content.trim();
        return Some(match content.strip_prefix("ref: refs/heads/") {
            Some(branch) => branch.to_string(),
            None => content.chars().take(7).collect(), // detached HEAD → short SHA
        });
    }
    None
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod dock_fn_check;
