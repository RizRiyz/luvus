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
#[cfg(test)]
use worktrees::openable_worktrees;
use worktrees::{checkout_idx_in, group_worktrees, worktree_membership, worktree_membership_probe};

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
mod agent_menu;
mod agent_sessions;
mod close;
mod display;
mod focus;
mod host_colors;
mod pane_menu;
mod pane_output;
mod panes;
mod resize;
mod session_actions;
mod sidebar;
mod switcher;
mod tab_menu;
mod tabs;
mod workspace_menu;
mod workspaces;
mod worktrees;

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

    // ── accessors ───────────────────────────────────────────────────────────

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
}

fn same_leaves(original: &[PaneId], live: &[PaneId]) -> bool {
    let original: HashSet<_> = original.iter().collect();
    original.len() == live.len() && live.iter().all(|id| original.contains(id))
}

fn ws_name(cwd: &std::path::Path) -> String {
    cwd.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace")
        .to_string()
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
