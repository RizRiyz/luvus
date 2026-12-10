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

mod automation;
mod automation_persistence;
mod backend;
mod board;
#[cfg(test)]
mod commander_tests;
mod config_persistence;
mod cwd;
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

/// Where "Move Pane" sends the pane: an existing tab (by index), a fresh one, or
/// beside (`Axis::Col`) or below (`Axis::Row`) another pane in the workspace.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MoveTarget {
    Tab(usize),
    NewTab,
    NextTo { pane: PaneId, axis: Axis },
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
    /// The anchor pane is missing, in another workspace, or not in a pane tab.
    TargetPaneNotFound,
    /// A pane cannot be placed next to itself.
    SamePane,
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
#[derive(Clone)]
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
        let presentation_changed = self
            .program_status
            .as_ref()
            .map_or(!store.is_empty(), |previous| {
                !store.same_presentation(previous)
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
    Git(String),
}

impl WorktreeRemoveError {
    pub(crate) fn into_dispatch(self) -> (String, String) {
        match self {
            Self::InUse(blockers) => ("worktree_in_use".into(), blockers.message()),
            Self::Git(message) => ("git_error".into(), message),
        }
    }
}

impl std::fmt::Display for WorktreeRemoveError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InUse(blockers) => formatter.write_str(&blockers.message()),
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
    /// Panes whose OSC 7577 batch could not be observed because the filesystem
    /// worker was full or the PTY root was not ready yet. Retried from worker
    /// completion and `PtyReady`, never from a timer.
    program_resume_retry: HashSet<PaneId>,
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
            program_resume_retry: HashSet::new(),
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
        let discarded_pane_screens =
            !config.session.persist_pane_screen && snap.discard_pane_screens();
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
                    // PowerShell can start directly on the resume command.
                    // POSIX and unrecognised shells start normally and receive
                    // it through the PTY after interactive profile setup.
                    // Re-apply the launch flags captured at save time (docs/62),
                    // unless Settings → General turns that off.
                    // A scheduled worker never resumes, even from a snapshot
                    // that still names a session for it.
                    let agent_session = ps.agent_session.as_ref().filter(|_| !ps.automation_worker);
                    // An accepted OSC 7577 hint replaces guessed agent or shell
                    // resume. A hint that cannot be launched fails closed.
                    let program_record = ps
                        .program_resume
                        .as_ref()
                        .filter(|_| config.session.program_resume && !ps.automation_worker);
                    let program_launch = program_record.and_then(|record| {
                        crate::terminal::program_resume::launch_plan(record, &ps.cwd)
                    });
                    let resume = if program_record.is_some() {
                        None
                    } else {
                        agent_session.and_then(|(agent, sid)| {
                            crate::agent::resume_for(
                                agent,
                                sid,
                                ps.agent_launch.as_deref(),
                                config.resume_launch_flags,
                            )
                        })
                    };
                    let resume_argv = resume.as_deref().and_then(|r| {
                        crate::platform::shell_run_then_interactive(&shell, r.trim())
                    });
                    let mut program_shell_input = None;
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
                            let mut keep_program_hint = false;
                            let pane = if let Some(launch) = &program_launch {
                                keep_program_hint = true;
                                if let Some(name) = crate::logging::SafeId::new(&launch.program) {
                                    crate::logging::event(
                                        crate::logging::EventKind::ProgramResume,
                                        &[
                                            crate::logging::Field::PaneId(u64::from(id.0)),
                                            crate::logging::Field::Program(name),
                                        ],
                                    );
                                }
                                match &launch.mode {
                                    crate::terminal::program_resume::ResumeLaunchMode::Direct(
                                        argv,
                                    ) => {
                                        let mut pane = Pane::spawn_program_deferred(
                                            id,
                                            80,
                                            24,
                                            launch.cwd.clone(),
                                            app_tx.clone(),
                                            ps.screen.as_deref(),
                                            argv,
                                            Some(&shell),
                                            history_budget_bytes,
                                            pane_appearance,
                                        )
                                        .ok();
                                        if let Some(pane) = pane.as_mut() {
                                            pane.command.clone_from(&launch.program);
                                        } else {
                                            pane = Some(Pane::spawn_restored(
                                                id,
                                                80,
                                                24,
                                                launch.cwd.clone(),
                                                &[],
                                                app_tx.clone(),
                                                ps.screen.as_deref(),
                                                &shell,
                                                history_budget_bytes,
                                                pane_appearance,
                                            ));
                                        }
                                        pane
                                    }
                                    crate::terminal::program_resume::ResumeLaunchMode::Shell(
                                        argv,
                                    ) => {
                                        match crate::terminal::program_resume::foreground_resume(
                                            &shell, argv,
                                        ) {
                                            Some(prepared) => match prepared.launch {
                                                crate::terminal::program_resume::ForegroundLaunch::Argv(argv) => {
                                                    let cleanup = prepared.cleanup;
                                                    match Pane::spawn_shell_with_deferred(
                                                        id,
                                                        80,
                                                        24,
                                                        launch.cwd.clone(),
                                                        &[],
                                                        app_tx.clone(),
                                                        ps.screen.as_deref(),
                                                        &shell,
                                                        &argv,
                                                        history_budget_bytes,
                                                        pane_appearance,
                                                    ) {
                                                        Ok(pane) => {
                                                            if let Ok(mut resume) = pane.resume().lock() {
                                                                resume.track_cleanup(cleanup);
                                                            }
                                                            Some(pane)
                                                        }
                                                        Err(_) => {
                                                            for path in cleanup {
                                                                let _ = std::fs::remove_file(path);
                                                            }
                                                            Some(Pane::spawn_restored(
                                                                id,
                                                                80,
                                                                24,
                                                                launch.cwd.clone(),
                                                                &[],
                                                                app_tx.clone(),
                                                                ps.screen.as_deref(),
                                                                &shell,
                                                                history_budget_bytes,
                                                                pane_appearance,
                                                            ))
                                                        }
                                                    }
                                                }
                                                crate::terminal::program_resume::ForegroundLaunch::AfterStartup(line) => {
                                                    program_shell_input = Some(line);
                                                    Some(Pane::spawn_restored_with_cleanup(
                                                        id,
                                                        80,
                                                        24,
                                                        launch.cwd.clone(),
                                                        &[],
                                                        app_tx.clone(),
                                                        ps.screen.as_deref(),
                                                        &shell,
                                                        history_budget_bytes,
                                                        pane_appearance,
                                                        prepared.cleanup,
                                                    ))
                                                }
                                            },
                                            None => Some(Pane::spawn_restored(
                                                id,
                                                80,
                                                24,
                                                launch.cwd.clone(),
                                                &[],
                                                app_tx.clone(),
                                                ps.screen.as_deref(),
                                                &shell,
                                                history_budget_bytes,
                                                pane_appearance,
                                            )),
                                        }
                                    }
                                }
                            } else {
                                match &resume_argv {
                                    Some(argv) => Pane::spawn_shell_with_deferred(
                                        id,
                                        80,
                                        24,
                                        cwd.clone(),
                                        fallback_cwds,
                                        app_tx.clone(),
                                        ps.screen.as_deref(),
                                        &shell,
                                        argv,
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
                                        ps.screen.as_deref(),
                                        &shell,
                                        history_budget_bytes,
                                        pane_appearance,
                                    )),
                                }
                            };
                            let Some(pane) = pane else {
                                continue;
                            };
                            if keep_program_hint {
                                if let Some(record) = program_launch.as_ref().and(program_record) {
                                    if let Ok(mut resume) = pane.resume().lock() {
                                        resume.install_private(record.clone());
                                    }
                                }
                            }
                            (pane, None)
                        }
                    };
                    let direct_resume = resume_argv.is_some() && module_rec.is_none();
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
                        if !direct_resume {
                            if let Some(r) = &resume {
                                pane.send(r.as_bytes());
                            }
                        }
                    }
                    if let Some(input) = program_shell_input.as_deref() {
                        pane.send(input.as_bytes());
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
            program_resume_retry: HashSet::new(),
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
            session_dirty: discarded_pane_screens,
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
            persist_session_now: discarded_pane_screens,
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
                    } else if recognized && status.state == State::Blocked {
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
        let mut changed = Vec::new();
        for (id, pane) in &self.panes {
            if !pane.take_data_pending() {
                continue;
            }
            changed.push(*id);
            if let Some(store) = pane.take_pending_program_status() {
                if let Some(status) = self.status.get_mut(id) {
                    status.sync_program_status(store, &self.manifests);
                    self.detection_dirty.insert(*id);
                }
            }
        }
        for id in &changed {
            self.collect_program_resume(*id);
            self.request_program_status_cleanup_scan(*id);
        }
        !changed.is_empty()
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
        let mut changed = Vec::new();
        let mut status_events = Vec::new();
        for (id, pane) in &self.panes {
            // Clear the wake flag before taking metadata. A reader that races
            // after this boundary will send a fresh wake rather than park a
            // final report behind an already-consumed notification.
            if !pane.take_data_pending() {
                continue;
            }
            if let Some(store) = pane.take_pending_program_status() {
                status_events.push((*id, store));
            }
            changed.push(*id);
            if layout.is_some_and(|layout| layout.contains(*id)) {
                visible = true;
            } else {
                background = true;
                title_changed |= self.hidden_title_changed(*id);
            }
        }
        for (id, store) in status_events {
            // Hidden-pane sidebar rows only need a repaint when the summary
            // they draw changed; a repeated progress report does not.
            title_changed |= self.sync_program_status(id, store);
        }
        // A reader can append more bytes while its wake flag is already set.
        // Publish at the re-arm boundary so backend observers receive that
        // final revision even when no later command produces another wake.
        for id in changed {
            self.collect_program_resume(id);
            self.request_program_status_cleanup_scan(id);
            self.backend_output_changed(id);
        }
        (visible, background, title_changed)
    }

    pub(crate) fn hidden_title_changed(&self, id: PaneId) -> bool {
        let changed = self.agent_session_title_changed(id);
        self.config.layout.agent_title && changed
    }

    /// Report whether an agent's OSC title generation moved, and announce
    /// `agent.title_changed` only when the displayed title actually changed.
    /// Agents such as Claude Code animate a spinner in front of their title
    /// many times a second; the displayed title drops that icon, so those
    /// frames must not flood subscribers with identical events.
    pub(crate) fn agent_session_title_changed(&self, id: PaneId) -> bool {
        let Some(pane) = self.panes.get(&id) else {
            return false;
        };
        if !self.is_agent_pane(id) || !pane.take_title_change() {
            return false;
        }
        let title = self.agent_session_title(id);
        if pane.note_published_title(&title) {
            crate::ipc::api::publish_event(
                &self.events,
                "agent.title_changed",
                json!({"pane": id.0.to_string(), "title": title}),
            );
        }
        true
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
            .and_then(|title| {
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
            })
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
        self.closed_workspace_paths
            .retain(|closed| !crate::platform::same_path(closed, &path));
        if self.closed_workspace_paths.len() >= MAX_CLOSED_WORKSPACE_PATHS {
            self.closed_workspace_paths.remove(0);
        }
        self.closed_workspace_paths.push(path);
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
        while let Some(index) = self
            .workspaces
            .iter()
            .position(|workspace| ownership.contains(&workspace.cwd))
        {
            self.close_workspace(index);
        }
        let panes = self
            .panes
            .iter()
            .filter(|(_, terminal)| ownership.contains(&terminal.cwd))
            .map(|(pane, _)| *pane)
            .collect::<Vec<_>>();
        for pane in panes {
            if self.panes.contains_key(&pane) {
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
                    if let Some(index) = self.workspaces.iter().position(|ws| ws.id == workspace_id)
                    {
                        self.close_workspace(index);
                    }
                    let _ = start.send(());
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
                    if let Some(index) = self.workspaces.iter().position(|ws| ws.id == workspace_id)
                    {
                        self.close_workspace(index);
                    }
                    let _ = start.send(());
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

    /// The tabs this pane could move into: every other real pane tab in the
    /// workspace (not the current one, not a dashboard), then a fresh tab. Empty
    /// when there's nowhere useful to move (one pane in one tab).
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
        targets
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

    /// Move `pane` into another tab in its current workspace, keeping its process
    /// alive. Validation happens before the source layout is touched, so a stale
    /// socket request cannot detach a pane. Existing-tab indices refer to the
    /// pre-move tab order. If the source empties it is removed; focus follows the
    /// pane, matching the TUI context-menu behavior.
    pub fn move_pane_to_tab(
        &mut self,
        pane: PaneId,
        target: MoveTarget,
    ) -> Result<PaneMoveResult, PaneMoveError> {
        let (wsi, src) = self
            .workspaces
            .iter()
            .enumerate()
            .find_map(|(wi, ws)| {
                ws.tabs
                    .iter()
                    .position(|tab| tab.layout.leaves().contains(&pane))
                    .map(|ti| (wi, ti))
            })
            .ok_or(PaneMoveError::PaneNotFound)?;

        if !self.workspaces[wsi].tabs[src].is_renameable() {
            return Err(PaneMoveError::SourceNotPaneTab);
        }
        // Tab of the anchor pane for `NextTo`, resolved before anything changes.
        let mut anchor_tab = 0;
        match target {
            MoveTarget::Tab(ti) => {
                let tabs = &self.workspaces[wsi].tabs;
                if ti >= tabs.len() {
                    return Err(PaneMoveError::TargetOutOfRange);
                }
                if ti == src {
                    return Err(PaneMoveError::SameTab);
                }
                if !tabs[ti].is_renameable() {
                    return Err(PaneMoveError::TargetNotPaneTab);
                }
            }
            MoveTarget::NewTab => {
                let source_is_lone_tab = self.workspaces[wsi].tabs.len() == 1
                    && self.workspaces[wsi].tabs[src].layout.len() == 1;
                if source_is_lone_tab {
                    return Err(PaneMoveError::NoChange);
                }
            }
            MoveTarget::NextTo { pane: anchor, .. } => {
                if anchor == pane {
                    return Err(PaneMoveError::SamePane);
                }
                anchor_tab = self.workspaces[wsi]
                    .tabs
                    .iter()
                    .position(|tab| tab.is_renameable() && tab.layout.contains(anchor))
                    .ok_or(PaneMoveError::TargetPaneNotFound)?;
            }
        }

        // Detach only after every fallible check has passed. The pane remains in
        // `App.panes`; only its layout-tree parent changes.
        let emptied = self.workspaces[wsi].tabs[src].layout.remove(pane);
        let final_tab = match target {
            MoveTarget::Tab(mut ti) => {
                if emptied {
                    self.workspaces[wsi].tabs.remove(src);
                    if src < ti {
                        ti -= 1;
                    }
                }
                self.workspaces[wsi].tabs[ti]
                    .layout
                    .split_focused(Axis::Col, pane);
                ti
            }
            MoveTarget::NewTab => {
                if emptied {
                    self.workspaces[wsi].tabs.remove(src);
                }
                self.workspaces[wsi]
                    .tabs
                    .push(Tab::panes(TileLayout::new(pane)));
                self.workspaces[wsi].tabs.len() - 1
            }
            MoveTarget::NextTo { pane: anchor, axis } => {
                // The anchor stays in its tab, so only a different source tab can
                // have emptied; removing it shifts later tabs down by one.
                let mut ti = anchor_tab;
                if emptied {
                    self.workspaces[wsi].tabs.remove(src);
                    if src < ti {
                        ti -= 1;
                    }
                }
                let layout = &mut self.workspaces[wsi].tabs[ti].layout;
                layout.focus = anchor;
                layout.split_focused(axis, pane);
                ti
            }
        };

        self.active_ws = wsi;
        self.workspaces[wsi].active_tab = final_tab;
        self.workspaces[wsi].tabs[final_tab].layout.focus = pane;
        self.zoomed = false;
        self.cancel_pane_search();
        self.scroll_pane = None;
        self.session_dirty = true;
        self.emit_event(
            "pane.moved",
            serde_json::json!({
                "pane": pane.0.to_string(),
                "workspace": wsi.to_string(),
                "tab": (final_tab + 1).to_string(),
            }),
        );
        Ok(PaneMoveResult {
            workspace: wsi,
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
                .map(|(tg, _)| *tg)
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
                        menu.move_targets.get(index).map(|(target, _)| *target)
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
                            .map(|(target, _)| *target)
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
        for (id, cmds) in &next {
            // A successful Unix scan includes at least the pane's shell. Empty
            // means the process table could not see this root, so it is not
            // evidence that an agent exited.
            if cmds.is_empty() {
                continue;
            }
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
        let pane_count = self.agent_title_panes.len();
        self.agent_title_panes
            .retain(|_, title| title.owner.as_deref() != Some(owner));
        let session_count = agent_session_title_count(&self.agent_title_sessions);
        self.agent_title_sessions.retain(|_, sessions| {
            sessions.retain(|_, title| title.owner.as_deref() != Some(owner));
            !sessions.is_empty()
        });
        let changed = pane_count != self.agent_title_panes.len()
            || session_count != agent_session_title_count(&self.agent_title_sessions);
        if changed {
            crate::ipc::api::publish_event(&self.events, "agent.title_changed", json!({}));
        }
        changed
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
    fn has_live_resume_owners(&self) -> bool {
        self.config.session.program_resume
            && self.panes.values().any(|pane| {
                pane.resume()
                    .lock()
                    .ok()
                    .is_some_and(|resume| !resume.live_owners().is_empty())
            })
    }

    fn resume_owners(&self) -> Vec<(PaneId, u32, u32, String)> {
        if !self.config.session.program_resume {
            return Vec::new();
        }
        self.panes
            .iter()
            .flat_map(|(id, pane)| {
                let root = pane.child_pid.load(std::sync::atomic::Ordering::SeqCst);
                let owners = pane
                    .resume()
                    .lock()
                    .ok()
                    .map(|resume| resume.live_owners())
                    .unwrap_or_default();
                owners
                    .into_iter()
                    .map(move |(pid, start)| (*id, root, pid, start))
            })
            .collect()
    }

    fn note_program_resume_owner(&mut self, id: PaneId, pid: u32, alive: bool, now: Instant) {
        let Some(pane) = self.panes.get(&id) else {
            return;
        };
        let changed = pane
            .resume()
            .lock()
            .ok()
            .is_some_and(|mut resume| resume.note_owner(pid, alive, now));
        if changed {
            self.session_dirty = true;
        }
    }

    fn tick_program_resume(&mut self, now: Instant) -> bool {
        let mut changed = false;
        for pane in self.panes.values() {
            if let Ok(mut resume) = pane.resume().lock() {
                changed |= resume.tick(now);
            }
        }
        if changed {
            self.session_dirty = true;
        }
        changed
    }

    fn collect_program_resume(&mut self, id: PaneId) {
        let Some(pane) = self.panes.get(&id) else {
            return;
        };
        let root = pane.child_pid.load(std::sync::atomic::Ordering::SeqCst);
        let root_start = pane
            .terminal_runtime()
            .and_then(|runtime| runtime.start_marker);
        let Ok(mut resume) = pane.resume().lock() else {
            return;
        };
        if !self.config.session.program_resume {
            resume.clear_reports();
            self.program_resume_retry.remove(&id);
            return;
        }
        let epoch = resume.epoch();
        let pending = resume.take_pending();
        drop(resume);
        if pending.is_empty() {
            self.program_resume_retry.remove(&id);
            return;
        }
        let Some(root_start) = root_start else {
            self.defer_program_resume(id, pending);
            return;
        };
        if root == 0 {
            self.defer_program_resume(id, pending);
            return;
        }
        let queued = pending.clone();
        let tx = self.app_tx.clone();
        let submitted = self.io_jobs.submit(tx, move || {
            let observed = crate::terminal::program_resume::observe_batch(
                root,
                Some(root_start.as_str()),
                &queued,
            );
            let resolved: Vec<_> = queued.into_iter().zip(observed).collect();
            Box::new(move |app: &mut App| {
                app.apply_program_resume(id, epoch, root, root_start, resolved)
            })
        });
        if submitted.is_err() {
            self.defer_program_resume(id, pending);
        } else {
            self.program_resume_retry.remove(&id);
        }
    }

    fn defer_program_resume(
        &mut self,
        id: PaneId,
        pending: Vec<crate::terminal::program_resume::Report>,
    ) {
        if let Some(pane) = self.panes.get(&id) {
            if let Ok(mut resume) = pane.resume().lock() {
                resume.restore_pending(pending);
            }
        }
        self.program_resume_retry.insert(id);
    }

    fn retry_program_resume(&mut self) {
        let ids: Vec<PaneId> = self.program_resume_retry.drain().collect();
        for id in ids {
            self.collect_program_resume(id);
        }
    }

    fn apply_program_resume(
        &mut self,
        id: PaneId,
        epoch: u64,
        root: u32,
        root_start: String,
        reports: Vec<(
            crate::terminal::program_resume::Report,
            Option<(crate::terminal::program_resume::ProcessIdentity, u16)>,
        )>,
    ) -> bool {
        if !self.config.session.program_resume {
            return false;
        }
        let Some(pane) = self.panes.get(&id) else {
            return false;
        };
        if pane.child_pid.load(std::sync::atomic::Ordering::SeqCst) != root {
            return false;
        }
        let current_start = pane
            .terminal_runtime()
            .and_then(|runtime| runtime.start_marker);
        if current_start.as_deref() != Some(root_start.as_str()) {
            return false;
        }
        let Ok(mut resume) = pane.resume().lock() else {
            return false;
        };
        if resume.epoch() != epoch {
            return false;
        }
        let mut changed = false;
        let mut program = None;
        for (report, observed) in reports {
            let (process, depth) = match observed {
                Some((process, depth)) => (Some(process), Some(depth)),
                None => (None, None),
            };
            if resume.apply_observed(report, process, depth) {
                changed = true;
                program = resume
                    .command()
                    .map(|command| command.program_name().to_string());
            }
        }
        drop(resume);
        if changed {
            self.session_dirty = true;
            if let Some(program) = program.as_deref() {
                if let Some(name) = crate::logging::SafeId::new(program) {
                    crate::logging::event(
                        crate::logging::EventKind::ProgramResume,
                        &[
                            crate::logging::Field::PaneId(u64::from(id.0)),
                            crate::logging::Field::Program(name),
                        ],
                    );
                }
            }
        }
        changed
    }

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
        self.finalizing_pty_exit = Some(id);
        self.close_pane(id);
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
        self.automation_worker_panes.remove(&id);
        self.program_resume_retry.remove(&id);
        if let Some(pane) = self.panes.get(&id) {
            if let Ok(mut resume) = pane.resume().lock() {
                for path in resume.take_cleanup() {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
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

    fn close_pane(&mut self, id: PaneId) {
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
        self.drop_leaf_runtime(id);
        self.release_leaf_ownership(id);
        self.session_dirty = true;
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
        let workspace_index = self.active_ws;
        let mut removed = false;
        if self.active_ws < self.workspaces.len() {
            let closed_workspace_id = self.workspaces[self.active_ws].id.clone();
            let closed_root = self.workspaces[self.active_ws].cwd.clone();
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
            self.workspaces.remove(self.active_ws);
            self.remember_closed_workspace_path(closed_root);
            removed = true;
        }
        if removed {
            self.repair_active_workspace_after_removal(workspace_index);
            self.emit_event(
                "workspace.closed",
                serde_json::json!({"workspace": workspace_index.to_string()}),
            );
            crate::logging::event(
                crate::logging::EventKind::WorkspaceClose,
                &[crate::logging::Field::WorkspaceIndex(
                    workspace_index as u64,
                )],
            );
        }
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
        if index >= self.workspaces.len() {
            return;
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
        let ids: Vec<PaneId> = self.workspaces[index]
            .tabs
            .iter()
            .flat_map(|t| t.layout.leaves())
            .collect();
        for id in ids {
            self.drop_leaf_runtime(id);
            self.release_leaf_ownership(id);
        }
        self.clear_workspace_transients(&closed_workspace_id);
        self.workspaces.remove(index);
        self.session_dirty = true;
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
        let workspace_index = self.active_ws;
        let ids: Vec<PaneId> = {
            let ws = &self.workspaces[self.active_ws];
            if index >= ws.tabs.len() {
                return;
            }
            ws.tabs[index].layout.leaves()
        };
        for id in ids {
            self.drop_leaf_runtime(id);
            self.release_leaf_ownership(id);
        }
        let ws = &mut self.workspaces[self.active_ws];
        ws.tabs.remove(index);
        if ws.tabs.is_empty() {
            self.close_active_ws();
        } else if ws.active_tab >= ws.tabs.len() {
            ws.active_tab = ws.tabs.len() - 1;
        } else if ws.active_tab > index {
            ws.active_tab -= 1;
        }
        self.session_dirty = true;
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
mod tests {
    use super::*;
    use std::sync::mpsc;

    use crate::persist::TEST_ENV_LOCK as ENV_GUARD;

    fn host_report(bg: [u8; 3]) -> crate::terminal::theme_probe::TerminalColors {
        crate::terminal::theme_probe::TerminalColors {
            fg: [0xee, 0xee, 0xee],
            bg,
            palette: [[0; 3]; 16],
            palette_mask: 1,
        }
    }

    #[test]
    fn clearing_host_colors_drops_the_probed_pane_background() {
        let _env = crate::persist::test_env("theme-clear-probe");
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.downsample = false;
        app.apply_theme("terminal");
        let dark = host_report([0x11, 0x22, 0x33]);
        assert!(app.apply_terminal_colors(&dark));
        assert!(app.probed_appearance.is_some());
        app.clear_host_terminal_colors();
        assert!(app.host_terminal_colors.is_none());
        assert!(
            app.probed_appearance.is_none(),
            "clearing host colors must drop the probed background too"
        );
        assert_ne!(app.pane_appearance.background, dark.bg);
        assert_eq!(
            app.pane_appearance.background,
            crate::terminal::appearance::DEFAULT_BG
        );
        assert!(app.pane_appearance.host.is_none());
        assert_eq!(app.config.theme, "terminal");
    }

    #[test]
    fn clearing_host_colors_restores_a_registered_manual_theme() {
        let _env = crate::persist::test_env("theme-clear-registered");
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.downsample = false;
        app.apply_theme("noir");
        let dark = host_report([0x11, 0x22, 0x33]);
        assert!(app.apply_terminal_colors(&dark));
        app.clear_host_terminal_colors();
        let noir = app.theme_registry.theme("noir").unwrap();
        assert_eq!(app.config.theme, "noir");
        assert_eq!(app.theme, noir);
        assert!(app.probed_appearance.is_none());
        assert_ne!(app.pane_appearance.background, dark.bg);
        assert!(app.pane_appearance.host.is_none());
    }

    #[test]
    fn clearing_host_colors_uses_the_default_when_the_saved_theme_is_gone() {
        let _env = crate::persist::test_env("theme-clear-missing");
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.downsample = false;
        app.apply_theme("noir");
        let dark = host_report([0x11, 0x22, 0x33]);
        assert!(app.apply_terminal_colors(&dark));
        app.config.theme = "missing-theme".into();
        app.clear_host_terminal_colors();
        let fallback = app.theme_registry.theme_or_default("missing-theme");
        assert_eq!(app.config.theme, "missing-theme");
        assert_eq!(app.theme, fallback);
        assert!(app.probed_appearance.is_none());
        assert_eq!(
            app.pane_appearance,
            child_appearance(&app.theme_registry, "missing-theme", &fallback, None)
        );
        assert_ne!(app.pane_appearance.background, dark.bg);
    }

    #[test]
    fn worktree_create_pending_is_carried_in_the_error_message() {
        assert!(is_worktree_create_pending(&(
            "git_error".into(),
            WORKTREE_CREATE_PENDING.into()
        )));
        assert!(!is_worktree_create_pending(&(
            WORKTREE_CREATE_PENDING.into(),
            "ordinary error".into()
        )));
    }

    #[cfg(unix)]
    fn api_call_with_workers(
        app: &mut App,
        events: &mpsc::Receiver<AppEvent>,
        method: &str,
        params: serde_json::Value,
    ) -> serde_json::Value {
        let (reply, response) = mpsc::channel();
        app.handle_event(AppEvent::Api(ApiRequest {
            id: "test".into(),
            method: method.into(),
            params,
            reply,
        }));
        loop {
            if let Ok(response) = response.try_recv() {
                return serde_json::from_str(&response).unwrap();
            }
            let event = events
                .recv_timeout(std::time::Duration::from_secs(3))
                .expect("API worker completion");
            app.handle_event(event);
        }
    }

    /// Exercise guards for a restore/spawn failure that leaves no layout. Normal
    /// user close paths immediately create a neutral home terminal instead.
    fn force_empty_session(app: &mut App) {
        let panes: Vec<PaneId> = app
            .workspaces
            .iter()
            .flat_map(|workspace| workspace.tabs.iter())
            .flat_map(|tab| tab.layout.leaves())
            .collect();
        for pane in panes {
            app.drop_leaf_runtime(pane);
        }
        app.workspaces.clear();
        app.active_ws = 0;
    }

    fn api_call(app: &mut App, method: &str, params: serde_json::Value) -> serde_json::Value {
        let (reply, _rx) = mpsc::channel();
        serde_json::from_str(&app.handle_api(&ApiRequest {
            id: "test".into(),
            method: method.into(),
            params,
            reply,
        }))
        .unwrap()
    }

    /// The new-pane cwd resolver hands back the chain of directories that still
    /// exist, in preference order, and never a directory it has already found
    /// missing. Regression for `spawn_cwd`'s old `unwrap_or(root)`, which
    /// returned the workspace root even after it failed the existence check.
    #[test]
    fn spawn_cwds_skips_missing_dirs_and_anchors_on_home() {
        let _env = crate::persist::test_env("spawn-cwds");
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();

        let home = crate::platform::home_dir().expect("the test host has a home directory");
        let missing = std::env::temp_dir().join(format!("luvus-missing-{}", std::process::id()));

        // Both the workspace root and the focused pane's live cwd point at a
        // directory that no longer exists.
        app.workspaces[app.active_ws].cwd = missing.clone();
        let focus = app.layout().focus;
        app.panes
            .get_mut(&focus)
            .expect("the first pane exists")
            .cwd = missing.clone();

        let chain = app.spawn_cwds();
        assert!(
            !chain.contains(&missing),
            "a deleted directory is never handed back: {chain:?}"
        );
        assert!(
            chain.iter().all(|dir| dir.is_dir()),
            "every candidate in the chain still exists: {chain:?}"
        );
        assert_eq!(
            chain.last(),
            Some(&home),
            "the chain anchors on $HOME when nothing nearer survives: {chain:?}"
        );

        // With the opt-out set, an existing workspace root leads the chain and
        // the focused pane's cwd is not consulted.
        let root = std::env::temp_dir();
        app.config.layout.new_pane_to_workspace_root = true;
        app.workspaces[app.active_ws].cwd = root.clone();
        let chain = app.spawn_cwds();
        assert_eq!(
            chain.first(),
            Some(&root),
            "root-first when the opt-out is on: {chain:?}"
        );
    }

    /// A worktree groups directly under the node it branched from, wherever that
    /// parent sits in the list — not at the worktree's raw creation position.
    #[test]
    fn worktrees_group_under_their_parent() {
        use std::path::Path;
        let sudos = Path::new("/repo/sudos/.git");
        let agave = Path::new("/repo/agave/.git");
        // Creation order: sudos (main), agave (main), a non-git node, then a
        // worktree of sudos added last — which is where the bug put it at the end.
        let nodes = vec![
            (Some(sudos), false), // 0 sudos main
            (Some(agave), false), // 1 agave main
            (None, false),        // 2 videoscript (not a repo)
            (Some(sudos), true),  // 3 test — a linked worktree of sudos
        ];
        // The worktree (3) nests right under sudos (0), not after videoscript.
        assert_eq!(
            group_worktrees(&nodes),
            vec![(0, false), (3, true), (1, false), (2, false)]
        );
    }

    /// Several worktrees of one repo stack under it, and a worktree whose main
    /// checkout is not open still shows (as its own root, second pass).
    #[test]
    fn multiple_worktrees_and_an_orphan() {
        use std::path::Path;
        let a = Path::new("/r/a/.git");
        let b = Path::new("/r/b/.git");
        let nodes = vec![
            (Some(b), true),  // 0 orphan worktree of b (main b not open)
            (Some(a), false), // 1 main a
            (Some(a), true),  // 2 worktree a1
            (Some(a), true),  // 3 worktree a2
        ];
        assert_eq!(
            group_worktrees(&nodes),
            vec![(1, false), (2, true), (3, true), (0, false)]
        );
    }

    /// A plain workspace (not a linked worktree) never offers "Delete worktree" —
    /// only worktree nodes can be deleted; a workspace can only be closed.
    #[test]
    fn delete_worktree_absent_for_a_plain_workspace() {
        let _env = crate::persist::test_env("wt-del-menu");
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        // `App::new` uses the test process's cwd. Test runs may themselves be
        // launched from a linked Git worktree, so explicitly construct the plain
        // workspace this test is about instead of depending on the checkout.
        app.workspaces[0].worktree = None;
        let items = app.ws_menu_items(0);
        assert!(
            !items.contains(&WsMenuItem::DeleteWorktree),
            "a non-worktree node has no Delete worktree action"
        );
        assert!(items.contains(&WsMenuItem::Close), "but it can be closed");
    }

    /// The worktree-delete confirm cancels on any non-confirm key, and confirming
    /// on a non-worktree node is a guarded no-op (never deletes a plain workspace).
    #[test]
    fn worktree_delete_confirm_cancels_and_guards() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let _env = crate::persist::test_env("wt-del-confirm");
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        // See `delete_worktree_absent_for_a_plain_workspace`: never let this
        // guard-path test act on the worktree that happens to run the suite.
        app.workspaces[0].worktree = None;

        // A non-confirm key dismisses the modal.
        app.worktree_delete = Some(app.workspaces[0].id.clone());
        app.worktree_delete_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert!(app.worktree_delete.is_none(), "n cancels");

        // Confirming on the default node (a main checkout, not a linked worktree)
        // removes nothing — the guard refuses to delete a plain workspace.
        let before = app.workspaces.len();
        app.worktree_delete = Some(app.workspaces[0].id.clone());
        app.worktree_delete_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(app.worktree_delete.is_none());
        assert_eq!(
            app.workspaces.len(),
            before,
            "a plain workspace is never deleted"
        );
    }

    #[test]
    fn worktree_delete_runs_off_loop_and_keeps_the_branch() {
        let _env = crate::persist::test_env("wt-delete-background");
        let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-background");
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(wt.clone()));
        let id = app.ws().id.clone();
        assert!(app
            .ws()
            .worktree
            .as_ref()
            .is_some_and(|membership| membership.linked));

        app.worktree_delete = Some(id.clone());
        app.confirm_worktree_delete();
        assert!(app.worktree_deletes_inflight.contains_key(&id));
        assert!(app.workspaces.iter().any(|workspace| workspace.id == id));
        let progress_key = App::delete_progress_key(&id).canonical();
        assert!(app.bar.widgets.contains_key(&progress_key));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.worktree_deletes_inflight.contains_key(&id) {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("background deletion completes");
            app.handle_event(event);
        }
        assert!(!wt.exists(), "linked checkout was removed");
        assert!(repo.exists(), "main checkout was preserved");
        assert!(crate::git::local::branch_exists(&repo, "feature"));
        assert!(!app.workspaces.iter().any(|workspace| workspace.id == id));
        assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 1);
        assert!(!app.bar.widgets.contains_key(&progress_key));
        assert_eq!(app.bar.notifications.len(), 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn worktree_delete_rejects_a_main_checkout_even_with_stale_sidebar_metadata() {
        let _env = crate::persist::test_env("wt-delete-main-guard");
        let (base, repo, _wt) = repo_with_sibling_worktree("wt-delete-main-guard");
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(repo.clone()));
        let id = app.ws().id.clone();
        app.workspaces[app.active_ws]
            .worktree
            .as_mut()
            .unwrap()
            .linked = true;

        app.worktree_delete = Some(id.clone());
        app.confirm_worktree_delete();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.worktree_deletes_inflight.contains_key(&id) {
            app.handle_event(
                rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .expect("background validation completes"),
            );
        }
        assert!(repo.exists());
        assert!(app.workspaces.iter().any(|workspace| workspace.id == id));
        assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn worktree_delete_full_queue_leaves_workspace_and_checkout_intact() {
        let _env = crate::persist::test_env("wt-delete-queue-full");
        let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-queue-full");
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(wt.clone()));
        let id = app.ws().id.clone();
        loop {
            if app
                .io_jobs
                .submit(app.app_tx.clone(), || Box::new(|_| false))
                .is_err()
            {
                break;
            }
        }

        app.worktree_delete = Some(id.clone());
        app.confirm_worktree_delete();
        assert!(!app.worktree_deletes_inflight.contains_key(&id));
        assert!(app.workspaces.iter().any(|workspace| workspace.id == id));
        assert!(wt.exists());
        assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 2);
        assert!(!app
            .bar
            .widgets
            .contains_key(&App::delete_progress_key(&id).canonical()));
        assert_eq!(app.bar.notifications.len(), 1);
        app.drain_io_jobs();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn worktree_delete_second_admission_rejection_keeps_checkout_open() {
        let _env = crate::persist::test_env("wt-delete-second-queue-full");
        let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-second-queue-full");
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(wt.clone()));
        let id = app.ws().id.clone();
        let identity = app
            .ws()
            .worktree
            .as_ref()
            .unwrap()
            .directory_identity
            .unwrap();

        // Model the interval after validation but before admitting the actual
        // removal job. Completed-but-unapplied jobs retain all eight permits.
        app.worktree_deletes_inflight.insert(
            id.clone(),
            PendingWorktreeDelete::capture(wt.clone(), identity).unwrap(),
        );
        loop {
            if app
                .io_jobs
                .submit(app.app_tx.clone(), || Box::new(|_| false))
                .is_err()
            {
                break;
            }
        }
        app.show_worktree_delete_progress(&id, &wt);
        app.continue_worktree_delete(
            id.clone(),
            repo.clone(),
            wt.clone(),
            identity,
            Ok(Some("feature".into())),
        );
        assert!(!app.worktree_deletes_inflight.contains_key(&id));
        assert!(app.workspaces.iter().any(|workspace| workspace.id == id));
        assert!(wt.exists());
        assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 2);
        assert!(!app
            .bar
            .widgets
            .contains_key(&App::delete_progress_key(&id).canonical()));
        assert_eq!(app.bar.notifications.len(), 1);
        app.drain_io_jobs();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn worktree_delete_pending_path_cannot_be_reopened() {
        let _env = crate::persist::test_env("wt-delete-reopen");
        let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-reopen");
        let nested = wt.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(wt.clone()));
        let id = app.ws().id.clone();
        let identity = app
            .ws()
            .worktree
            .as_ref()
            .unwrap()
            .directory_identity
            .unwrap();

        // The background job remains in flight after its original workspace
        // closes. The same checkout and its alias are blocked; other paths work.
        app.worktree_deletes_inflight.insert(
            id.clone(),
            PendingWorktreeDelete::capture(wt.clone(), identity).unwrap(),
        );
        let index = app.workspaces.iter().position(|ws| ws.id == id).unwrap();
        app.close_workspace(index);
        let count = app.workspaces.len();
        assert!(!app.create_workspace_at(wt.clone()));
        assert_eq!(app.workspaces.len(), count);
        assert!(!app.create_workspace_at(nested.clone()));
        assert_eq!(app.workspaces.len(), count);
        assert!(app.create_workspace_at(repo.clone()));
        assert_eq!(app.workspaces.len(), count + 1);
        #[cfg(unix)]
        {
            let alias = base.join("alias");
            std::os::unix::fs::symlink(&wt, &alias).unwrap();
            assert!(!app.create_workspace_at(alias.clone()));
            assert!(!app.create_workspace_at(alias.join("nested")));
            assert_eq!(app.workspaces.len(), count + 1);
        }

        app.worktree_deletes_inflight.remove(&id);
        assert!(app.create_workspace_at(wt.clone()));
        assert!(repo.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn worktree_delete_pending_blocks_agent_resume_before_pane_spawn() {
        let _env = crate::persist::test_env("wt-delete-resume");
        let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-resume");
        let nested = wt.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(wt.clone()));
        let id = app.ws().id.clone();
        let identity = app
            .ws()
            .worktree
            .as_ref()
            .unwrap()
            .directory_identity
            .unwrap();
        app.worktree_deletes_inflight.insert(
            id.clone(),
            PendingWorktreeDelete::capture(wt.clone(), identity).unwrap(),
        );
        let index = app.workspaces.iter().position(|ws| ws.id == id).unwrap();
        app.close_workspace(index);
        app.resumable = vec![
            crate::agent::SessionInfo {
                agent: "claude".into(),
                session_id: "pending-delete".into(),
                cwd: wt.clone(),
                updated: std::time::SystemTime::now(),
            },
            crate::agent::SessionInfo {
                agent: "claude".into(),
                session_id: "nested-delete".into(),
                cwd: nested,
                updated: std::time::SystemTime::now(),
            },
            crate::agent::SessionInfo {
                agent: "claude".into(),
                session_id: "unrelated".into(),
                cwd: repo.clone(),
                updated: std::time::SystemTime::now(),
            },
        ];
        let before_panes = app.panes.len();
        let before_workspaces = app.workspaces.len();

        app.resume_session(0);
        app.resume_session(1);
        assert_eq!(app.panes.len(), before_panes);
        assert_eq!(app.workspaces.len(), before_workspaces);
        assert_eq!(app.resumable.len(), 3, "resume remains available");
        app.resume_session(2);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.panes.len() == before_panes {
            app.handle_event(
                rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .expect("unrelated session path validation completes"),
            );
        }
        assert_eq!(app.panes.len(), before_panes + 1);
        assert_eq!(app.workspaces.len(), before_workspaces + 1);
        assert_eq!(app.resumable.len(), 2);
        assert!(wt.exists());
        app.worktree_deletes_inflight.remove(&id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn worktree_delete_pending_rejects_backend_create_in_nested_path() {
        let _env = crate::persist::test_env("wt-delete-backend-create");
        let (base, _repo, wt) = repo_with_sibling_worktree("wt-delete-backend-create");
        let nested = wt.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(wt.clone()));
        let id = app.ws().id.clone();
        let identity = app
            .ws()
            .worktree
            .as_ref()
            .unwrap()
            .directory_identity
            .unwrap();
        app.worktree_deletes_inflight.insert(
            id,
            PendingWorktreeDelete::capture(wt.clone(), identity).unwrap(),
        );
        let before_panes = app.panes.len();
        let before_workspaces = app.workspaces.len();
        let (reply, response) = mpsc::channel();
        app.start_backend_create(ApiRequest {
            id: "nested-create".into(),
            method: "terminal.backend.create".into(),
            params: serde_json::json!({
                "cwd": nested,
                "placement": {"kind": "workspace"},
                "focus": false,
            }),
            reply,
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let answer = loop {
            if let Ok(answer) = response.try_recv() {
                break answer;
            }
            app.handle_event(
                rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .expect("backend create replies"),
            );
        };
        let answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(answer["error"]["code"], "create_failed", "{answer}");
        assert_eq!(app.panes.len(), before_panes);
        assert_eq!(app.workspaces.len(), before_workspaces);
        assert!(wt.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn worktree_delete_pending_rejects_backend_sibling_in_checkout() {
        let _env = crate::persist::test_env("wt-delete-backend-sibling");
        let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-backend-sibling");
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(wt.clone()));
        let pane_id = app.layout().focus;
        let runtime = app.panes[&pane_id].terminal_runtime().unwrap();
        let workspace_id = app.ws().id.clone();
        let identity = app
            .ws()
            .worktree
            .as_ref()
            .unwrap()
            .directory_identity
            .unwrap();
        app.worktree_deletes_inflight.insert(
            workspace_id,
            PendingWorktreeDelete::capture(wt.clone(), identity).unwrap(),
        );
        let before_panes = app.panes.len();
        let (reply, response) = mpsc::channel();
        app.start_backend_create(ApiRequest {
            id: "sibling-create".into(),
            method: "terminal.backend.create".into(),
            params: serde_json::json!({
                "cwd": repo,
                "placement": {"kind": "sibling", "of_terminal": {
                    "server_generation": app.backend_server_generation,
                    "terminal_id": runtime.terminal_id,
                    "pane_id": pane_id.0.to_string(),
                }},
                "focus": false,
            }),
            reply,
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let answer = loop {
            if let Ok(answer) = response.try_recv() {
                break answer;
            }
            app.handle_event(
                rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .expect("backend create replies"),
            );
        };
        let answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(answer["error"]["code"], "create_failed", "{answer}");
        assert_eq!(answer["error"]["dispatch"], "not_started", "{answer}");
        assert_eq!(app.panes.len(), before_panes);
        assert!(wt.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn backend_create_discarded_after_spawn_reports_started() {
        let _env = crate::persist::test_env("wt-delete-backend-started");
        let (base, _repo, wt) = repo_with_sibling_worktree("wt-delete-backend-started");
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(wt.clone()));
        let workspace_id = app.ws().id.clone();
        let identity = app
            .ws()
            .worktree
            .as_ref()
            .unwrap()
            .directory_identity
            .unwrap();
        let pane_id = PaneId::alloc();
        let shell = crate::platform::resolve_shell(&app.config.shell);
        let pane = Pane::spawn(
            pane_id,
            80,
            24,
            wt.clone(),
            app.app_tx.clone(),
            None,
            &shell,
            app.config.scrollback_bytes(),
            app.pane_appearance,
        )
        .unwrap();
        app.worktree_deletes_inflight.insert(
            workspace_id,
            PendingWorktreeDelete::capture(wt.clone(), identity).unwrap(),
        );
        let before_panes = app.panes.len();
        let (reply, response) = mpsc::channel();
        app.finish_backend_create(
            "discarded-create".into(),
            reply,
            pane_id,
            wt.clone(),
            None,
            None,
            crate::terminal::backend::CreateCommit {
                placement: crate::terminal::backend::CreatePlacement::Workspace,
                focus: false,
                label: None,
                restore: true,
                restore_explicit: false,
            },
            Ok(pane),
        );
        let answer: serde_json::Value = serde_json::from_str(
            &response
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(answer["error"]["dispatch"], "started", "{answer}");
        assert_eq!(app.panes.len(), before_panes);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn unresolved_worktree_delete_allows_unrelated_workspace_resume_and_backend() {
        let _env = crate::persist::test_env("wt-delete-unresolved");
        let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-unresolved");
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(wt.clone()));
        let id = app.ws().id.clone();
        let identity = app
            .ws()
            .worktree
            .as_ref()
            .unwrap()
            .directory_identity
            .unwrap();
        app.worktree_deletes_inflight.insert(
            id.clone(),
            PendingWorktreeDelete::unresolved(wt.clone(), identity),
        );
        let before = app.panes.len();
        assert!(!app.create_workspace_at(wt.clone()));
        assert!(app.create_workspace_at(repo.clone()));
        // The active-workspace resume preference must not put independent work
        // into the workspace that is about to be closed by deletion.
        app.active_ws = app
            .workspaces
            .iter()
            .position(|workspace| workspace.id == id)
            .unwrap();
        app.config.layout.resume_in_new_workspace = false;
        app.resumable.push(crate::agent::SessionInfo {
            agent: "claude".into(),
            session_id: "unrelated-resume".into(),
            cwd: repo.clone(),
            updated: std::time::SystemTime::now(),
        });
        app.resume_session(app.resumable.len() - 1);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.panes.len() < before + 2 {
            app.handle_event(
                rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .expect("unrelated resume completes"),
            );
        }
        assert_ne!(app.ws().id, id);
        let answer = api_call_with_workers(
            &mut app,
            &rx,
            "terminal.backend.create",
            serde_json::json!({"cwd":repo,"placement":{"kind":"workspace"},"focus":false}),
        );
        assert_eq!(answer["result"]["state"], "succeeded", "{answer}");
        assert_eq!(app.panes.len(), before + 3);
        assert!(app.worktree_deletes_inflight[&id].resolved_path.is_none());
        assert!(wt.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn workspace_open_uses_checked_symlink_target_during_delete() {
        let _env = crate::persist::test_env("wt-delete-symlink-target");
        let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-symlink-target");
        let alias = base.join("alias");
        std::os::unix::fs::symlink(&repo, &alias).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(wt.clone()));
        let workspace_id = app.ws().id.clone();
        let identity = app
            .ws()
            .worktree
            .as_ref()
            .unwrap()
            .directory_identity
            .unwrap();
        app.worktree_deletes_inflight.insert(
            workspace_id,
            PendingWorktreeDelete::capture(wt.clone(), identity).unwrap(),
        );
        app.remember_closed_workspace_path(alias.clone());
        app.remember_closed_workspace_path(std::fs::canonicalize(&repo).unwrap());
        assert!(app.create_workspace_at(alias.clone()));
        assert!(!app.automatic_workspace_open_is_suppressed(&alias));
        assert!(!app.automatic_workspace_open_is_suppressed(&std::fs::canonicalize(&repo).unwrap()));
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&wt, &alias).unwrap();
        let opened = std::fs::canonicalize(&repo).unwrap();
        assert_eq!(app.ws().cwd, opened);
        assert_eq!(app.panes[&app.layout().focus].cwd, opened);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn resume_uses_resolved_destination_when_alias_changes_before_completion() {
        let _env = crate::persist::test_env("wt-delete-resume-alias");
        let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-resume-alias");
        let alias = base.join("alias");
        std::os::unix::fs::symlink(&repo, &alias).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(wt.clone()));
        let id = app.ws().id.clone();
        let identity = app
            .ws()
            .worktree
            .as_ref()
            .unwrap()
            .directory_identity
            .unwrap();
        app.worktree_deletes_inflight.insert(
            id,
            PendingWorktreeDelete::capture(wt.clone(), identity).unwrap(),
        );
        app.resumable = vec![crate::agent::SessionInfo {
            agent: "claude".into(),
            session_id: "checked-alias".into(),
            cwd: alias.clone(),
            updated: std::time::SystemTime::now(),
        }];
        app.resume_session(0);
        let deadline = Instant::now() + Duration::from_secs(10);
        let completion = loop {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if matches!(event, AppEvent::IoCompleted(_)) {
                break event;
            }
            app.handle_event(event);
        };
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&wt, &alias).unwrap();
        app.handle_event(completion);
        assert_eq!(
            app.panes[&app.layout().focus].cwd,
            std::fs::canonicalize(&repo).unwrap()
        );
        assert!(app.resumable.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn worktree_delete_rechecks_new_nested_workspace_after_resolution() {
        let _env = crate::persist::test_env("wt-delete-late-open");
        for sibling in [false, true] {
            let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-late-open");
            let alias = base.join("alias");
            let nested = wt.join("nested");
            std::fs::create_dir(&nested).unwrap();
            std::os::unix::fs::symlink(&wt, &alias).unwrap();
            let (tx, rx) = mpsc::channel();
            let mut app = App::new(80, 24, tx).unwrap();
            assert!(app.create_workspace_at(alias));
            let id = app.ws().id.clone();
            app.worktree_delete = Some(id.clone());
            app.confirm_worktree_delete();
            let deadline = Instant::now() + Duration::from_secs(10);
            let completion = loop {
                let event = rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
                if matches!(event, AppEvent::IoCompleted(_)) {
                    break event;
                }
                app.handle_event(event);
            };
            assert!(app.worktree_deletes_inflight[&id].resolved_path.is_none());
            if sibling {
                assert!(app.create_workspace_at(repo.clone()));
                let pane = app.layout().focus;
                let runtime = app.panes[&pane].terminal_runtime().unwrap();
                let generation = app.backend_server_generation.clone();
                let answer = api_call_with_workers(
                    &mut app,
                    &rx,
                    "terminal.backend.create",
                    serde_json::json!({"cwd":nested,"focus":false,"placement":{
                        "kind":"sibling","of_terminal":{
                            "server_generation":generation,"terminal_id":runtime.terminal_id,
                            "pane_id":pane.0.to_string()
                        }
                    }}),
                );
                assert_eq!(answer["result"]["state"], "succeeded", "{answer}");
            } else {
                assert!(app.create_workspace_at(nested));
            }
            app.handle_event(completion);
            assert!(!app.worktree_deletes_inflight.contains_key(&id));
            assert!(app.workspaces.iter().any(|workspace| workspace.id == id));
            assert!(wt.exists());
            assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 2);
            let _ = std::fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn worktree_delete_rejects_another_open_workspace_at_the_target() {
        let _env = crate::persist::test_env("wt-delete-duplicate-open");
        let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-duplicate-open");
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(wt.clone()));
        let original = app.ws().id.clone();
        #[cfg(unix)]
        let duplicate_path = {
            let alias = base.join("alias");
            std::os::unix::fs::symlink(&wt, &alias).unwrap();
            alias
        };
        #[cfg(not(unix))]
        let duplicate_path = wt.clone();
        assert!(app.create_workspace_at(duplicate_path));
        let duplicate = app.ws().id.clone();

        app.worktree_delete = Some(original.clone());
        app.confirm_worktree_delete();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.worktree_deletes_inflight.contains_key(&original) {
            app.handle_event(
                rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .expect("duplicate workspace validation completes"),
            );
        }
        assert!(!app.worktree_deletes_inflight.contains_key(&original));
        assert!(app.workspaces.iter().any(|ws| ws.id == original));
        assert!(app.workspaces.iter().any(|ws| ws.id == duplicate));
        assert!(wt.exists());
        assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn worktree_delete_rejects_an_existing_nested_workspace() {
        let _env = crate::persist::test_env("wt-delete-nested-open");
        let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-nested-open");
        let nested = wt.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(wt.clone()));
        let target_id = app.ws().id.clone();
        assert!(app.create_workspace_at(nested));
        let nested_id = app.ws().id.clone();

        app.worktree_delete = Some(target_id.clone());
        app.confirm_worktree_delete();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.worktree_deletes_inflight.contains_key(&target_id) {
            app.handle_event(
                rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .expect("nested workspace validation completes"),
            );
        }
        assert!(!app.worktree_deletes_inflight.contains_key(&target_id));
        assert!(app.workspaces.iter().any(|ws| ws.id == target_id));
        assert!(app.workspaces.iter().any(|ws| ws.id == nested_id));
        assert!(wt.exists());
        assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn worktree_delete_rejects_an_existing_symlinked_nested_workspace() {
        let _env = crate::persist::test_env("wt-delete-nested-alias");
        let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-nested-alias");
        let nested = wt.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let alias = base.join("alias");
        std::os::unix::fs::symlink(&wt, &alias).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(wt.clone()));
        let target_id = app.ws().id.clone();
        assert!(app.create_workspace_at(alias.join("nested")));
        let nested_id = app.ws().id.clone();

        app.worktree_delete = Some(target_id.clone());
        app.confirm_worktree_delete();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.worktree_deletes_inflight.contains_key(&target_id) {
            app.handle_event(
                rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .expect("nested alias validation completes"),
            );
        }
        assert!(app.workspaces.iter().any(|ws| ws.id == target_id));
        assert!(app.workspaces.iter().any(|ws| ws.id == nested_id));
        assert!(wt.exists());
        assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn worktree_delete_rechecks_stale_symlink_workspace_identity() {
        let _env = crate::persist::test_env("wt-delete-stale-alias");
        let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-stale-alias");
        let alias = base.join("alias");
        std::os::unix::fs::symlink(&wt, &alias).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(alias.clone()));
        let alias_id = app.ws().id.clone();
        let old_identity = app.ws().worktree.as_ref().unwrap().directory_identity;

        let original = base.join("original");
        let moved = std::process::Command::new("git")
            .args(["worktree", "move"])
            .arg(&wt)
            .arg(&original)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            moved.status.success(),
            "{}",
            String::from_utf8_lossy(&moved.stderr)
        );
        let added = std::process::Command::new("git")
            .args(["worktree", "add", "-q", "-b", "replacement"])
            .arg(&wt)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            added.status.success(),
            "{}",
            String::from_utf8_lossy(&added.stderr)
        );
        assert_ne!(old_identity, crate::platform::directory_identity(&alias));

        assert!(app.create_workspace_at(wt.clone()));
        let target_id = app.ws().id.clone();
        app.worktree_delete = Some(target_id.clone());
        app.confirm_worktree_delete();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.worktree_deletes_inflight.contains_key(&target_id) {
            app.handle_event(
                rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .expect("alias validation completes"),
            );
        }
        assert!(wt.exists(), "replacement checkout must remain");
        assert!(app.workspaces.iter().any(|ws| ws.id == alias_id));
        assert!(app.workspaces.iter().any(|ws| ws.id == target_id));
        assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 3);
        crate::git::local::worktree_remove_force(&repo, &wt).unwrap();
        crate::git::local::worktree_remove_force(&repo, &original).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn worktree_delete_progress_keys_do_not_collide_for_similar_names() {
        let _env = crate::persist::test_env("wt-delete-progress-keys");
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.show_worktree_delete_progress("workspace_a", Path::new("/repo/feat_k"));
        app.show_worktree_delete_progress("workspace_b", Path::new("/repo/feat-k"));
        assert!(app
            .bar
            .widgets
            .contains_key(&App::delete_progress_key("workspace_a").canonical()));
        assert!(app
            .bar
            .widgets
            .contains_key(&App::delete_progress_key("workspace_b").canonical()));
    }

    #[test]
    fn worktree_delete_rejects_replacement_at_the_confirmed_path() {
        let _env = crate::persist::test_env("wt-delete-replacement");
        let (base, repo, wt) = repo_with_sibling_worktree("wt-delete-replacement");
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let membership = worktree_membership(&wt).unwrap();
        let identity = membership.directory_identity.unwrap();
        let id = crate::ids::public_id("workspace");
        app.workspaces.push(Workspace {
            id: id.clone(),
            name: "confirmed".into(),
            cwd: wt.clone(),
            branch: Some("feature".into()),
            git_ahead_behind: None,
            worktree: Some(membership),
            tabs: vec![],
            active_tab: 0,
            pinned: false,
        });

        // Move the original checkout so its directory identity remains live,
        // then put a different linked checkout at the confirmed path.
        let original = base.join("original");
        let moved = std::process::Command::new("git")
            .args(["worktree", "move"])
            .arg(&wt)
            .arg(&original)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            moved.status.success(),
            "{}",
            String::from_utf8_lossy(&moved.stderr)
        );
        let added = std::process::Command::new("git")
            .args(["worktree", "add", "-q", "-b", "replacement"])
            .arg(&wt)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            added.status.success(),
            "{}",
            String::from_utf8_lossy(&added.stderr)
        );
        assert_ne!(crate::platform::directory_identity(&wt), Some(identity));

        app.worktree_delete = Some(id.clone());
        app.confirm_worktree_delete();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.worktree_deletes_inflight.contains_key(&id) {
            app.handle_event(
                rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .expect("replacement validation completes"),
            );
        }
        assert!(wt.exists(), "the replacement must not be deleted");
        assert!(app.workspaces.iter().any(|workspace| workspace.id == id));

        // A replacement after the first Git scan is also stopped by the
        // worker's identity check before it invokes the removal command.
        app.worktree_deletes_inflight.insert(
            id.clone(),
            PendingWorktreeDelete::capture(wt.clone(), identity).unwrap(),
        );
        app.continue_worktree_delete(
            id.clone(),
            repo.clone(),
            wt.clone(),
            identity,
            Ok(Some("feature".into())),
        );
        while app.worktree_deletes_inflight.contains_key(&id) {
            app.handle_event(
                rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .expect("removal guard completes"),
            );
        }
        assert!(wt.exists(), "the replacement must survive the second guard");
        assert_eq!(crate::git::local::worktrees(&repo).unwrap().len(), 3);
        crate::git::local::worktree_remove_force(&repo, &wt).unwrap();
        crate::git::local::worktree_remove_force(&repo, &original).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    fn key(c: char, m: KeyModifiers) -> AppEvent {
        AppEvent::Key(KeyEvent::new(KeyCode::Char(c), m))
    }

    #[test]
    fn prefix_chord_variants() {
        let _env = crate::persist::test_env("prefix-chord-variants");
        // Ctrl+Space arrives in different forms across terminals/OSes; each must
        // enter prefix mode and the next key (here `v`) must then split.
        let chords = [
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL), // modern Unix
            KeyEvent::new(KeyCode::Char('@'), KeyModifiers::CONTROL), // Ctrl+@ == NUL
            KeyEvent::new(KeyCode::Null, KeyModifiers::NONE),         // bare NUL byte
        ];
        for chord in chords {
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut app = App::new(80, 24, tx).unwrap();
            app.handle_event(AppEvent::Key(chord));
            assert_eq!(
                app.mode,
                Mode::Prefix,
                "chord {:?} should arm the prefix",
                chord.code
            );
            app.handle_event(key('v', KeyModifiers::NONE));
            assert_eq!(
                app.layout().len(),
                2,
                "prefix+v should split after {:?}",
                chord.code
            );
        }
    }

    #[test]
    fn plain_keystroke_does_not_mark_the_ui_dirty() {
        // Typing into a pane must NOT trigger a luvus redraw — the character goes to
        // the shell, whose echo arrives as a separate PtyData event that repaints.
        // Rendering on the keystroke too would double the frame rate while typing.
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();

        assert!(
            !app.handle_event(key('x', KeyModifiers::NONE)),
            "a plain keystroke forwarded to the pane must not be dirty"
        );
        // The pane's echo of that character is what actually changes the screen.
        let id = app.layout().focus;
        assert!(
            app.handle_event(AppEvent::PtyData(id)),
            "pane output must mark the frame dirty"
        );
        // The prefix chord DOES change the UI (status bar shows PREFIX).
        assert!(
            app.handle_event(key(' ', KeyModifiers::CONTROL)),
            "entering prefix mode must repaint"
        );
    }

    #[test]
    fn osc7501_rearm_drains_trailing_reports_on_local_and_server_paths() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-trailing-report");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=working\x07");
        app.panes[&pane].mark_data_pending_for_test();
        app.handle_event(AppEvent::PtyData(pane));
        // New output while the already-consumed PtyData wake remains armed.
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=blocked:msg=QXBwcm92ZT8=\x07");
        assert!(app.rearm_pty_notify());
        let store = app.status[&pane].program_status.as_ref().unwrap();
        assert_eq!(
            store.effective().unwrap().message.as_deref(),
            Some("Approve?")
        );
        engine.lock().unwrap().advance(b"\x1b]7501;state=clear\x07");
        app.panes[&pane].mark_data_pending_for_test();
        assert!(app.rearm_pty_notify_by_visibility().2);
        assert!(app.status[&pane].program_status.is_none());
    }

    #[test]
    fn osc7501_identity_and_messages_are_independent_of_state_reports() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-identity");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        app.proc_commands.insert(pane, vec!["claude".into()]);
        engine
            .lock()
            .unwrap()
            .advance(b"unrelated screen\r\n\x1b]7501;state=blocked:app=codex:msg=QXBwcm92ZT8=\x07");
        app.handle_event(AppEvent::PtyData(pane));
        let now = Instant::now();
        app.detect_tick(now);
        assert_eq!(app.status[&pane].agent, "claude");
        assert_eq!(app.status[&pane].identity_source, "process_tree");
        assert_eq!(app.status[&pane].state_source, "program_status");
        assert_eq!(app.status[&pane].state, State::Blocked);
        assert_eq!(app.status[&pane].blocked_hint.as_deref(), Some("Approve?"));
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=blocked:msg=4oCuQUJD\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now + Duration::from_millis(100));
        assert_eq!(app.status[&pane].blocked_hint.as_deref(), Some("ABC"));
        assert_eq!(
            app.agent_explanation(pane)["program_status"][0]["message"],
            "\u{202e}ABC"
        );
        // A changed message while still blocked must refresh without scraping.
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=blocked\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now + Duration::from_millis(200));
        assert_eq!(app.status[&pane].blocked_hint, None);
        app.proc_commands.insert(pane, vec!["codex".into()]);
        app.status.get_mut(&pane).unwrap().force_detect = true;
        app.detect_tick(now + Duration::from_millis(400));
        assert_eq!(app.status[&pane].agent, "codex");
        engine.lock().unwrap().advance(b"\x1b]7501;state=idle\x07");
        app.handle_event(AppEvent::PtyData(pane));
        let quiet = now + Duration::from_millis(600);
        app.detect_tick(quiet);
        assert_eq!(app.status[&pane].state, State::Blocked);
        app.detect_tick(quiet + QUIET_DWELL + Duration::from_millis(100));
        assert_eq!(app.status[&pane].state, State::Idle);
    }

    #[test]
    fn osc7501_confirmed_agent_exit_prunes_engine_and_app_metadata() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-confirmed-exit");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let root = app.panes[&pane]
            .child_pid
            .load(std::sync::atomic::Ordering::SeqCst);
        let shell = app.panes[&pane].command.clone();
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=done:id=result\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(Instant::now()); // result was actually visible/read
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=blocked:id=live\x07");
        app.handle_event(AppEvent::PtyData(pane));
        let status = app.status.get_mut(&pane).unwrap();
        status.agent = "claude".into();
        status.identity_source = "process_tree";
        status.program_status_agent = Some("claude".into());
        app.apply_proc_scan(Some(HashMap::from([(root, vec![shell.clone()])])));
        assert_eq!(
            app.status[&pane]
                .program_status
                .as_ref()
                .unwrap()
                .records()
                .count(),
            2
        );
        // Ordinary detection between confirmations changes the displayed name
        // to the shell but must not forget producer identity or completion reads.
        let now = Instant::now();
        app.detect_tick(now);
        app.apply_proc_scan(Some(HashMap::from([(root, vec![shell])])));
        assert_eq!(
            app.status[&pane]
                .program_status
                .as_ref()
                .unwrap()
                .records()
                .count(),
            1
        );
        assert!(!app.status[&pane]
            .program_status
            .as_ref()
            .unwrap()
            .has_unread_done());
        let other = app
            .split_pane(pane, crate::layout::Axis::Col, true)
            .unwrap();
        assert_eq!(app.layout().focus, other);
        app.detect_tick(now + Duration::from_millis(200));
        app.detect_tick(now + QUIET_DWELL + Duration::from_millis(300));
        assert_eq!(app.status[&pane].state, State::Idle);
        // A later terminal snapshot must not resurrect the exited agent state.
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=idle:id=next\x07");
        app.handle_event(AppEvent::PtyData(pane));
        assert!(app.status[&pane]
            .program_status
            .as_ref()
            .unwrap()
            .records()
            .all(|record| record.id != "live"));
    }

    #[test]
    fn osc7501_plain_shell_return_clears_reports_left_by_an_exited_program() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-shell-return");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let root = app.panes[&pane]
            .child_pid
            .load(std::sync::atomic::Ordering::SeqCst);
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=done:id=build\x07\x1b]7501;state=blocked:app=terraform\x07\x1b]7501;state=idle:id=quiet\x07");
        app.handle_event(AppEvent::PtyData(pane));
        let ids = |app: &App| {
            let mut ids = app.status[&pane]
                .program_status
                .as_ref()
                .map(|store| store.records().map(|r| r.id.clone()).collect::<Vec<_>>())
                .unwrap_or_default();
            ids.sort();
            ids
        };
        let shell_only = || Some(HashMap::from([(root, vec!["-zsh".to_string()])]));
        // A running foreground job, or a non-shell pane root, is a live producer.
        app.apply_proc_scan(Some(HashMap::from([(
            root,
            vec!["-zsh".to_string(), "terraform apply".to_string()],
        )])));
        app.apply_proc_scan(Some(HashMap::from([(root, vec!["terraform".to_string()])])));
        app.apply_proc_scan(Some(HashMap::from([(root, vec!["terraform".to_string()])])));
        assert_eq!(ids(&app), ["", "build", "quiet"]);
        // The first shell-only scan is an observation, not proof.
        app.apply_proc_scan(shell_only());
        assert_eq!(ids(&app), ["", "build", "quiet"]);
        assert!(app.proc_scan_requested);
        // A report made after that observation belongs to whatever runs next.
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=working:id=next\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.proc_scan_requested = false;
        app.apply_proc_scan(shell_only());
        assert_eq!(ids(&app), ["build", "next"]);
        // That report's output was absorbed by the pending demand. The scan
        // that kept it is its first shell-only observation, so it must arm
        // the next scan itself, which then removes the orphaned report.
        assert!(app.proc_scan_requested);
        app.apply_proc_scan(shell_only());
        assert_eq!(ids(&app), ["build"]);
        // With only retained results left, scanning stops.
        app.proc_scan_requested = false;
        app.apply_proc_scan(shell_only());
        assert!(!app.proc_scan_requested);
    }

    #[test]
    fn osc7501_detached_output_requests_the_scan_that_clears_stale_reports() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-detached-scan");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let root = app.panes[&pane]
            .child_pid
            .load(std::sync::atomic::Ordering::SeqCst);
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        app.runtime_clients_attached = false;
        app.proc_scan_requested = false;

        // Ordinary output from a pane without reports adds no detached scan.
        engine.lock().unwrap().advance(b"plain output\r\n");
        app.handle_event(AppEvent::PtyData(pane));
        assert!(!app.proc_scan_requested);

        // An interrupted reporter never clears; the prompt that follows its
        // exit must still demand a scan while no client is attached.
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=blocked:app=deployer\x07");
        app.handle_event(AppEvent::PtyData(pane));
        assert!(app.proc_scan_requested);

        // That scan can still see the reporter, which then exits and the shell
        // prints its prompt while the PtyData wake is armed. Those bytes send
        // no new PtyData, so both re-arm boundaries must request the scan.
        let reporter_alive = || {
            Some(HashMap::from([(
                root,
                vec!["-zsh".to_string(), "deployer".to_string()],
            )]))
        };
        app.apply_proc_scan(reporter_alive());
        app.proc_scan_requested = false;
        engine.lock().unwrap().advance(b"$ ");
        app.panes[&pane].mark_data_pending_for_test();
        app.rearm_pty_notify_by_visibility();
        assert!(app.proc_scan_requested);
        app.proc_scan_requested = false;
        engine.lock().unwrap().advance(b"$ ");
        app.panes[&pane].mark_data_pending_for_test();
        assert!(app.rearm_pty_notify());
        assert!(app.proc_scan_requested);
        // A re-arm with no new output requests nothing.
        app.proc_scan_requested = false;
        assert!(!app.rearm_pty_notify());
        assert!(!app.proc_scan_requested);

        // The last client can detach in the same pass as this output, before
        // the tick refreshes the attachment flag; the demand must not depend
        // on that flag.
        app.proc_scan_requested = false;
        app.runtime_clients_attached = true;
        engine.lock().unwrap().advance(b"$ ");
        app.handle_event(AppEvent::PtyData(pane));
        assert!(app.proc_scan_requested);
        app.runtime_clients_attached = false;

        // A status-only wake demands the scan too.
        app.proc_scan_requested = false;
        app.handle_event(AppEvent::ProgramStatusChanged(pane));
        assert!(app.proc_scan_requested);

        // A new demand gets the bounded retry for a failed snapshot...
        app.proc_scan_requested = false;
        app.proc_scan_failure_retries = 0;
        app.handle_event(AppEvent::PtyData(pane));
        assert_eq!(
            app.proc_scan_failure_retries,
            dispatch::PROC_SCAN_FAILURE_RETRIES
        );
        app.proc_scan_requested = false;
        app.proc_scan_demand_inflight = true;
        app.apply_proc_scan(None);
        assert!(app.proc_scan_requested, "failed snapshot retries once");
        app.proc_scan_requested = false;
        app.proc_scan_demand_inflight = true;
        app.apply_proc_scan(None);
        assert!(!app.proc_scan_requested, "the retry budget is bounded");
        // ...but output during an in-flight scan does not refill its budget.
        app.proc_scan_inflight = true;
        app.handle_event(AppEvent::PtyData(pane));
        assert!(app.proc_scan_requested);
        assert_eq!(app.proc_scan_failure_retries, 0);
        app.proc_scan_inflight = false;

        let shell_only = || Some(HashMap::from([(root, vec!["-zsh".to_string()])]));
        app.apply_proc_scan(shell_only());
        app.apply_proc_scan(shell_only());
        assert!(app.status[&pane]
            .program_status
            .as_ref()
            .is_none_or(|store| store.is_empty()));

        // Once the stale reports are gone, detached output stops scanning.
        app.proc_scan_requested = false;
        engine.lock().unwrap().advance(b"$ ");
        app.handle_event(AppEvent::PtyData(pane));
        assert!(!app.proc_scan_requested);
    }

    #[test]
    fn osc7501_integration_authority_wins_until_released() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-authority-precedence");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        app.dispatch("agent.report", &json!({"pane":pane.0.to_string(),"source":"test/hook","agent":"pi","status":"blocked","message":"Hook message"})).unwrap();
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=blocked:msg=T1NDIG1lc3NhZ2U=\x07");
        app.handle_event(AppEvent::PtyData(pane));
        let now = Instant::now();
        app.detect_tick(now);
        assert_eq!(app.status[&pane].state_source, "integration_report");
        assert_eq!(
            app.status[&pane].blocked_hint.as_deref(),
            Some("Hook message")
        );
        app.dispatch(
            "agent.release",
            &json!({"pane":pane.0.to_string(),"source":"test/hook"}),
        )
        .unwrap();
        app.detect_tick(now + Duration::from_millis(200));
        assert_eq!(app.status[&pane].state_source, "program_status");
        assert_eq!(
            app.status[&pane].blocked_hint.as_deref(),
            Some("OSC message")
        );
    }

    #[test]
    fn osc7501_done_uses_the_existing_focus_read_behavior() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-done-read");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let other = app
            .split_pane(pane, crate::layout::Axis::Col, true)
            .unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=done:app=pi\x07");
        app.handle_event(AppEvent::PtyData(pane));
        let now = Instant::now();
        app.detect_tick(now);
        assert_eq!(app.status[&pane].state, State::Idle);
        assert_eq!(app.status[&pane].candidate, State::Done);
        app.detect_tick(now + Duration::from_millis(2400));
        assert_eq!(app.status[&pane].state, State::Idle);
        app.detect_tick(now + QUIET_DWELL + Duration::from_millis(100));
        assert_eq!(app.status[&pane].state, State::Done);
        // Focus wakes detection even after all ordinary dwell/activity is over,
        // but publication still waits the same quiet dwell as heuristic state.
        app.layout_mut().focus = pane;
        let read = now + Duration::from_secs(10);
        assert!(app.needs_fast_runtime_tick(read));
        app.detect_tick(read);
        assert_eq!(app.status[&pane].state, State::Done);
        assert_eq!(app.status[&pane].candidate, State::Idle);
        app.detect_tick(read + Duration::from_millis(2400));
        assert_eq!(app.status[&pane].state, State::Done);
        app.detect_tick(read + QUIET_DWELL + Duration::from_millis(100));
        assert_eq!(app.status[&pane].state, State::Idle);
        assert_eq!(
            app.agent_explanation(pane)["program_status"][0]["state"],
            "done"
        );
        app.layout_mut().focus = other;
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=idle:id=worker\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now + Duration::from_secs(14));
        assert_eq!(app.status[&pane].state, State::Idle);
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=working:app=pi\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now + Duration::from_millis(14200));
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=done:app=pi\x07");
        app.handle_event(AppEvent::PtyData(pane));
        let next = now + Duration::from_secs(15);
        app.detect_tick(next);
        assert_eq!(app.status[&pane].state, State::Working);
        app.detect_tick(next + QUIET_DWELL + Duration::from_millis(100));
        assert_eq!(app.status[&pane].state, State::Done);
        app.layout_mut().focus = pane;
        let read = now + Duration::from_secs(18);
        app.detect_tick(read);
        assert_eq!(app.status[&pane].state, State::Done);
        app.detect_tick(read + QUIET_DWELL + Duration::from_millis(100));
        assert_eq!(app.status[&pane].state, State::Idle);
        // Completion arriving while already focused is read immediately too.
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=done:app=pi\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now + Duration::from_secs(22));
        assert_eq!(app.status[&pane].state, State::Idle);
    }

    #[test]
    fn osc7501_quiet_dwell_cancels_when_active_state_returns() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-quiet-dwell");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        app.split_pane(pane, crate::layout::Axis::Col, true)
            .unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        let start = Instant::now();
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=working\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(start);
        assert_eq!(app.status[&pane].state, State::Working);
        engine.lock().unwrap().advance(b"\x1b]7501;state=done\x07");
        app.handle_event(AppEvent::PtyData(pane));
        let quiet = start + Duration::from_millis(200);
        app.detect_tick(quiet);
        assert_eq!(app.status[&pane].state, State::Working);
        assert_eq!(app.status[&pane].candidate, State::Done);
        assert!(app.next_runtime_deadline(quiet, false).is_some());
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=working\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(quiet + Duration::from_millis(500));
        app.detect_tick(quiet + QUIET_DWELL + Duration::from_millis(100));
        assert_eq!(app.status[&pane].state, State::Working);
        engine.lock().unwrap().advance(b"\x1b]7501;state=done\x07");
        app.handle_event(AppEvent::PtyData(pane));
        let next = quiet + QUIET_DWELL + Duration::from_millis(300);
        app.detect_tick(next);
        app.detect_tick(next + QUIET_DWELL + Duration::from_millis(100));
        assert_eq!(app.status[&pane].state, State::Done);
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=blocked\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(next + QUIET_DWELL + Duration::from_millis(300));
        assert_eq!(app.status[&pane].state, State::Blocked);
    }

    #[test]
    fn osc7501_skips_state_rules_until_authority_is_cleared() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-skip-heuristics");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        app.proc_commands.insert(pane, vec!["pi".into()]);
        engine
            .lock()
            .unwrap()
            .advance(b"do you want to proceed\r\n\x1b]7501;state=working:app=codex\x07");
        app.handle_event(AppEvent::PtyData(pane));
        let before = detect::state_rule_evaluations_for_test();
        let now = Instant::now();
        app.detect_tick(now);
        assert_eq!(detect::state_rule_evaluations_for_test(), before);
        assert_eq!(app.status[&pane].agent, "pi");
        assert_eq!(app.status[&pane].state, State::Working);
        assert_eq!(app.status[&pane].state_source, "program_status");
        assert!(app.status[&pane].detected_bottom.is_empty());
        assert!(app.agent_prompt_is_ready(pane, false));
        assert!(!app.agent_prompt_is_ready(pane, true));
        assert_eq!(detect::state_rule_evaluations_for_test(), before);
        // Protocol-blocked evidence closes admission before PtyData/detect.
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=blocked\x07");
        assert!(!app.agent_prompt_is_ready(pane, false));
        assert_eq!(detect::state_rule_evaluations_for_test(), before);
        // Composer geometry remains required independently of idle/working.
        app.status.get_mut(&pane).unwrap().agent = "codex".into();
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=working\x07\x1b[2J\x1b[Htranscript");
        assert!(!app.agent_prompt_is_ready(pane, false));
        engine
            .lock()
            .unwrap()
            .advance("\x1b[2J\x1b[2;1H› ".as_bytes());
        assert!(app.agent_prompt_is_ready(pane, true));
        assert_eq!(detect::state_rule_evaluations_for_test(), before);
        // Without a successful process scan, retain bounded text identity
        // fallback without evaluating screen-state rules.
        app.proc_commands.remove(&pane);
        engine.lock().unwrap().advance(b"\x1b]2;Pi\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now + Duration::from_millis(200));
        assert_eq!(app.status[&pane].agent, "pi");
        assert_eq!(app.status[&pane].identity_source, "osc_title");
        assert_eq!(detect::state_rule_evaluations_for_test(), before);
        // Clearing authority forces a fresh bounded screen read and fallback.
        app.proc_commands.insert(pane, vec!["pi".into()]);
        engine.lock().unwrap().advance(
            b"\x1b]2;\x07\x1b[2J\x1b[23;1Hdo you want to proceed\r\n\x1b]7501;state=clear\x07",
        );
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now + Duration::from_millis(400));
        assert!(detect::state_rule_evaluations_for_test() > before);
        assert_eq!(app.status[&pane].state_source, "manifest_rule");
        assert_eq!(app.status[&pane].state, State::Blocked);
    }

    #[test]
    fn osc7501_metadata_wake_survives_input_rearming() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-independent-wake");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let (input, _rx) = std::sync::mpsc::channel();
        let sender = crate::terminal::pty::InputSender::from(input);
        let (notify, received) = std::sync::mpsc::channel();
        sender.set_notice(pane, notify);
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            sender,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=working\x07");
        app.panes[&pane].mark_data_pending_for_test();
        app.handle_event(AppEvent::PtyData(pane));
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=blocked\x07");
        app.panes[&pane].rearm_pty_notify(); // input/wait used to strand report
        assert!(!app.panes[&pane].has_data_pending());
        for event in received.try_iter() {
            app.handle_event(event);
        }
        assert_eq!(
            app.status[&pane]
                .program_status
                .as_ref()
                .unwrap()
                .effective_projection()
                .unwrap()
                .0,
            State::Blocked
        );
        engine.lock().unwrap().advance(b"\x1b]7501;state=clear\x07");
        app.handle_event(received.recv_timeout(Duration::from_secs(1)).unwrap());
        assert!(app.status[&pane].program_status.is_none());
    }

    #[test]
    fn osc7501_reported_result_is_not_live_agent_admission() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-live-admission");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=done:app=claude\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.proc_commands.insert(pane, vec!["zsh".into()]);
        app.detect_tick(Instant::now());
        assert!(!app.is_agent_pane(pane));
        assert!(app.is_status_reporter_pane(pane));
        // A report cannot borrow a built-in agent's name without process proof.
        assert_eq!(app.status_reporter_label(pane), Some("program"));
        assert_eq!(
            app.agent_explanation(pane)["program_status"][0]["app"],
            "claude"
        );
        assert_eq!(
            app.agent_explanation(pane)["program_status"][0]["state"],
            "done"
        );
        assert!(app
            .resolve_agent_target(&json!({"target":"claude"}))
            .is_err());
        // A result has no authority to reject launch or acquire native capabilities.
        assert!(app.status[&pane]
            .program_status
            .as_ref()
            .unwrap()
            .has_current_reports());
        let (reply, received) = std::sync::mpsc::channel();
        app.start_agent_launch(
            "test".into(),
            json!({"pane":pane.0.to_string(),"name":"new-agent","kind":"pi","timeout_s":1}),
            reply,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        assert!(app.agent_starts.contains_key(&pane));
        assert!(received.try_recv().is_err());
        let store = app.status[&pane].program_status.as_ref().unwrap();
        assert!(!store.has_current_reports());
        assert_eq!(store.records().count(), 1, "launch preserves old results");
    }

    #[test]
    fn osc7501_old_producer_binding_survives_new_agent_detection() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-producer-drift");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let root = app.panes[&pane]
            .child_pid
            .load(std::sync::atomic::Ordering::SeqCst);
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        app.proc_commands.insert(pane, vec!["claude".into()]);
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=blocked:id=old\x07");
        app.handle_event(AppEvent::PtyData(pane));
        let now = Instant::now();
        app.detect_tick(now);
        assert_eq!(
            app.status[&pane].program_status_agent.as_deref(),
            Some("claude")
        );
        app.apply_proc_scan(Some(HashMap::from([(root, vec!["codex".into()])])));
        app.detect_tick(now + Duration::from_millis(200));
        assert_eq!(app.status[&pane].agent, "codex");
        assert_eq!(
            app.status[&pane].program_status_agent.as_deref(),
            Some("claude")
        );
        app.apply_proc_scan(Some(HashMap::from([(root, vec!["codex".into()])])));
        assert!(app.status[&pane].program_status.is_none());
        assert!(engine.lock().unwrap().program_status_state().is_none());
    }

    #[test]
    fn osc7501_metadata_only_hint_updates_request_presentation() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-metadata-redraw");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=blocked:msg=Zmlyc3Q=\x07");
        app.handle_event(AppEvent::PtyData(pane));
        let now = Instant::now();
        app.detect_tick(now);
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=blocked:msg=c2Vjb25k\x07");
        app.handle_event(AppEvent::PtyData(pane));
        assert!(
            app.detect_tick(now + Duration::from_millis(200)),
            "message-only metadata needs redraw"
        );
        assert_eq!(app.status[&pane].blocked_hint.as_deref(), Some("second"));
    }

    #[test]
    fn osc7501_idle_is_not_a_completion_but_error_is_readable() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-result-sound");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        app.split_pane(pane, crate::layout::Axis::Col, true)
            .unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        app.config.notifications.sound_on_done = true;
        let now = Instant::now();
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=working\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now);
        engine.lock().unwrap().advance(b"\x1b]7501;state=idle\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now + Duration::from_millis(200));
        app.detect_tick(now + QUIET_DWELL + Duration::from_millis(300));
        assert_eq!(app.status[&pane].state, State::Idle);
        assert!(app.pending_sound.is_none());
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=working\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now + Duration::from_secs(4));
        engine.lock().unwrap().advance(b"\x1b]7501;state=error\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now + Duration::from_secs(5));
        app.detect_tick(now + Duration::from_secs(5) + QUIET_DWELL + Duration::from_millis(100));
        assert_eq!(app.status[&pane].state, State::Done);
        assert!(app.pending_sound.is_some());
        app.layout_mut().focus = pane;
        app.detect_tick(now + Duration::from_secs(8));
        app.detect_tick(now + Duration::from_secs(8) + QUIET_DWELL + Duration::from_millis(100));
        assert_eq!(app.status[&pane].state, State::Idle);
        assert_eq!(
            app.agent_explanation(pane)["program_status"][0]["state"],
            "error"
        );
    }

    #[test]
    fn osc7501_exit_boundary_preserves_replacement_reports() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-replacement-reports");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let root = app.panes[&pane]
            .child_pid
            .load(std::sync::atomic::Ordering::SeqCst);
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        app.proc_commands.insert(pane, vec!["claude".into()]);
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=blocked:id=old\x07");
        app.handle_event(AppEvent::PtyData(pane));
        let now = Instant::now();
        app.detect_tick(now);
        app.apply_proc_scan(Some(HashMap::from([(root, vec!["codex".into()])])));
        app.detect_tick(now + Duration::from_millis(200));
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=blocked:id=new\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.apply_proc_scan(Some(HashMap::from([(root, vec!["codex".into()])])));
        let store = app.status[&pane].program_status.as_ref().unwrap();
        assert_eq!(store.records().count(), 1);
        assert_eq!(store.records().next().unwrap().id, "new");
        app.detect_tick(now + Duration::from_millis(400));
        assert_eq!(app.status[&pane].state_source, "program_status");
        assert_eq!(
            app.status[&pane].program_status_agent.as_deref(),
            Some("codex")
        );
    }

    #[test]
    fn osc7501_focused_explicit_result_still_plays_done_sound() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-focused-sound");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        app.config.notifications.sound_on_done = true;
        let mut now = Instant::now();
        for result in ["done", "error"] {
            engine
                .lock()
                .unwrap()
                .advance(b"\x1b]7501;state=working\x07");
            app.handle_event(AppEvent::PtyData(pane));
            app.detect_tick(now);
            engine
                .lock()
                .unwrap()
                .advance(format!("\x1b]7501;state={result}\x07").as_bytes());
            app.handle_event(AppEvent::PtyData(pane));
            app.detect_tick(now + Duration::from_millis(200));
            app.detect_tick(now + QUIET_DWELL + Duration::from_millis(300));
            assert_eq!(app.status[&pane].state, State::Idle);
            assert!(
                app.pending_sound.take().is_some(),
                "focused {result} is explicit completion"
            );
            now += Duration::from_secs(4);
        }
    }

    #[test]
    fn osc7501_old_result_does_not_chime_for_a_later_idle_job() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-old-result-sound");
        for (detect_old_result, detect_working) in [(true, true), (false, true), (false, false)] {
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut app = App::new(80, 24, tx).unwrap();
            let pane = app.layout().focus;
            let (tx, _rx) = std::sync::mpsc::channel();
            let engine = create_engine(
                VtEngineKind::Alacritty,
                80,
                24,
                tx,
                4 * 1024 * 1024,
                PaneAppearance::default(),
            );
            app.panes
                .get_mut(&pane)
                .unwrap()
                .replace_engine_for_test(engine.clone());
            app.config.notifications.sound_on_done = true;
            let now = Instant::now();
            engine
                .lock()
                .unwrap()
                .advance(b"\x1b]7501;state=done:id=old\x07");
            app.handle_event(AppEvent::PtyData(pane));
            if detect_old_result {
                app.detect_tick(now);
                assert_eq!(app.status[&pane].state, State::Idle);
                assert!(app.pending_sound.is_none());
                assert!(app.status[&pane].program_status_completed_through > 0);
            }
            // Also cover coalescing: a new stretch can start before detection
            // has ever seen the previous result. No OSC 133 clears it for us.
            engine
                .lock()
                .unwrap()
                .advance(b"\x1b]7501;state=working:id=job\x07");
            app.handle_event(AppEvent::PtyData(pane));
            if detect_working {
                app.detect_tick(now + Duration::from_millis(200));
                assert_eq!(app.status[&pane].state, State::Working);
            }
            engine
                .lock()
                .unwrap()
                .advance(b"\x1b]7501;state=idle:id=job\x07");
            app.handle_event(AppEvent::PtyData(pane));
            app.detect_tick(now + Duration::from_millis(400));
            app.detect_tick(now + QUIET_DWELL + Duration::from_millis(500));
            assert_eq!(app.status[&pane].state, State::Idle);
            assert!(
                app.pending_sound.is_none(),
                "old result must not complete a later idle job (detected={detect_old_result}/{detect_working})"
            );
            // A real result in the next stretch still chimes exactly once.
            engine
                .lock()
                .unwrap()
                .advance(b"\x1b]7501;state=working:id=job\x07");
            app.handle_event(AppEvent::PtyData(pane));
            app.detect_tick(now + Duration::from_secs(4));
            engine
                .lock()
                .unwrap()
                .advance(b"\x1b]7501;state=done:id=job\x07");
            app.handle_event(AppEvent::PtyData(pane));
            app.detect_tick(now + Duration::from_millis(4200));
            app.detect_tick(
                now + Duration::from_secs(4) + QUIET_DWELL + Duration::from_millis(300),
            );
            assert!(app.pending_sound.take().is_some());
            app.detect_tick(now + Duration::from_secs(8));
            assert!(app.pending_sound.is_none());
        }
    }

    #[test]
    fn osc7501_detached_results_remain_unread_until_viewed() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-detached-result");
        for result in ["done", "error"] {
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut app = App::new(80, 24, tx).unwrap();
            let pane = app.layout().focus;
            let (tx, _rx) = std::sync::mpsc::channel();
            let engine = create_engine(
                VtEngineKind::Alacritty,
                80,
                24,
                tx,
                1024 * 1024,
                PaneAppearance::default(),
            );
            app.panes
                .get_mut(&pane)
                .unwrap()
                .replace_engine_for_test(engine.clone());
            engine
                .lock()
                .unwrap()
                .advance(format!("\x1b]7501;state={result}\x07").as_bytes());
            app.handle_event(AppEvent::PtyData(pane));
            let now = Instant::now();
            app.detect_tick_with(now, false);
            app.detect_tick_with(now + QUIET_DWELL + Duration::from_millis(200), false);
            assert!(app.status[&pane]
                .program_status
                .as_ref()
                .unwrap()
                .has_unread_done());
            assert_eq!(app.status[&pane].state, State::Done);
            assert!(!app.needs_fast_runtime_tick(now + Duration::from_secs(3)));
            app.detect_tick_with(now + Duration::from_secs(4), true);
            assert!(!app.status[&pane]
                .program_status
                .as_ref()
                .unwrap()
                .has_unread_done());
            app.detect_tick_with(
                now + Duration::from_secs(4) + QUIET_DWELL + Duration::from_millis(200),
                true,
            );
            assert_eq!(app.status[&pane].state, State::Idle);
        }
    }

    #[test]
    fn osc7501_exited_results_do_not_override_replacement_agent() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-replacement-state");
        for producer in [None, Some("claude")] {
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut app = App::new(80, 24, tx).unwrap();
            let pane = app.layout().focus;
            let root = app.panes[&pane]
                .child_pid
                .load(std::sync::atomic::Ordering::SeqCst);
            let (tx, _rx) = std::sync::mpsc::channel();
            let engine = create_engine(
                VtEngineKind::Alacritty,
                80,
                24,
                tx,
                1024 * 1024,
                PaneAppearance::default(),
            );
            app.panes
                .get_mut(&pane)
                .unwrap()
                .replace_engine_for_test(engine.clone());
            if let Some(producer) = producer {
                app.proc_commands.insert(pane, vec![producer.into()]);
            }
            engine
                .lock()
                .unwrap()
                .advance(b"\x1b]7501;state=done:id=old\x07");
            app.handle_event(AppEvent::PtyData(pane));
            let now = Instant::now();
            app.detect_tick_with(now, false);
            let shell = app.panes[&pane].command.clone();
            app.apply_proc_scan(Some(HashMap::from([(root, vec![shell.clone()])])));
            app.apply_proc_scan(Some(HashMap::from([(root, vec![shell])])));
            engine
                .lock()
                .unwrap()
                .advance(b"\x1b[2J\x1b[HWorking (esc to interrupt)");
            app.handle_event(AppEvent::PtyData(pane));
            app.apply_proc_scan(Some(HashMap::from([(root, vec!["codex".into()])])));
            app.detect_tick(now + Duration::from_millis(200));
            assert_eq!(app.status[&pane].agent, "codex");
            assert_eq!(app.status[&pane].state, State::Working);
            assert_ne!(app.status[&pane].state_source, "program_status");
            assert!(app.status[&pane]
                .program_status
                .as_ref()
                .unwrap()
                .has_unread_done());
            assert_eq!(
                app.agent_explanation(pane)["program_status"][0]["state"],
                "done"
            );
            engine.lock().unwrap().advance(
                b"\x1b[2J\x1b[HTrust this folder?\r\nTrust and continue\r\nenter continue",
            );
            app.handle_event(AppEvent::PtyData(pane));
            app.detect_tick(now + Duration::from_millis(400));
            assert_eq!(app.status[&pane].state, State::Blocked);
            // New protocol reports must restore authority, not remain suppressed.
            engine
                .lock()
                .unwrap()
                .advance(b"\x1b]7501;state=working:id=new\x07");
            app.handle_event(AppEvent::PtyData(pane));
            app.detect_tick(now + Duration::from_millis(600));
            assert_eq!(app.status[&pane].state_source, "program_status");
            assert_eq!(app.status[&pane].state, State::Working);
        }
    }

    #[test]
    fn osc7501_exited_results_do_not_bypass_replacement_prompt_checks() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-replacement-prompt");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let root = app.panes[&pane]
            .child_pid
            .load(std::sync::atomic::Ordering::SeqCst);
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=done:id=old\x07");
        app.handle_event(AppEvent::PtyData(pane));
        let now = Instant::now();
        app.detect_tick_with(now, false);
        let shell = app.panes[&pane].command.clone();
        app.apply_proc_scan(Some(HashMap::from([(root, vec![shell.clone()])])));
        app.apply_proc_scan(Some(HashMap::from([(root, vec![shell])])));
        app.apply_proc_scan(Some(HashMap::from([(root, vec!["pi".into()])])));
        app.detect_tick(now + Duration::from_millis(200));
        assert_eq!(app.status[&pane].agent, "pi");
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b[2J\x1b[22HAllow this command?\r\nenter to select, esc to cancel");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now + Duration::from_millis(400));
        assert_eq!(app.status[&pane].state, State::Blocked);
        assert!(engine.lock().unwrap().program_status_state().is_some());
        assert!(!app.agent_prompt_is_ready(pane, false));
        // A fresh blocked report keeps refusing input under restored authority.
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=blocked:id=new\x07");
        app.handle_event(AppEvent::PtyData(pane));
        app.detect_tick(now + Duration::from_millis(400));
        assert!(!app.agent_prompt_is_ready(pane, false));
    }

    #[test]
    fn osc7501_integration_hidden_results_are_not_acknowledged() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};
        let _env = crate::persist::test_env("osc7501-hidden-result");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_engine_for_test(engine.clone());
        app.dispatch("agent.report", &json!({"pane":pane.0.to_string(),"source":"test/hook","agent":"pi","status":"working"})).unwrap();
        engine.lock().unwrap().advance(b"\x1b]7501;state=error\x07");
        app.handle_event(AppEvent::PtyData(pane));
        let now = Instant::now();
        app.detect_tick(now);
        assert!(app.status[&pane]
            .program_status
            .as_ref()
            .unwrap()
            .has_unread_done());
        app.split_pane(pane, crate::layout::Axis::Col, true)
            .unwrap();
        app.dispatch(
            "agent.release",
            &json!({"pane":pane.0.to_string(),"source":"test/hook"}),
        )
        .unwrap();
        app.detect_tick(now + Duration::from_millis(200));
        app.detect_tick(now + QUIET_DWELL + Duration::from_millis(300));
        assert_eq!(app.status[&pane].state, State::Done);
    }

    #[test]
    fn pane_osc52_store_queues_pending_clipboard() {
        let _env = crate::persist::test_env("pane-osc52-clipboard");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let id = app.layout().focus;
        if let Ok(mut engine) = app.panes.get(&id).unwrap().engine.lock() {
            engine.advance(b"\x1b]52;c;aGVsbG8tb3NjNTI=\x07");
        }
        assert!(app.handle_event(AppEvent::PtyData(id)));
        assert_eq!(app.pending_clipboard.as_deref(), Some("hello-osc52"));
    }

    #[test]
    fn paste_fills_an_open_text_input_modal_not_the_pane() {
        // Regression: pasting (e.g. an nsec) into a Settings string field leaked
        // to the focused pane instead of the field. A paste while a text-input
        // modal is open must fill that modal.
        let _env = crate::persist::test_env("paste-modal");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.module_setting_edit = Some(crate::app::ModuleSettingEdit {
            module_id: "example.buzz".into(),
            key: "nsec".into(),
            title: "Private key".into(),
            buffer: String::new(),
            secret: true,
        });
        // A paste carrying a newline (multi-line clipboard) — the field is
        // single-line, so control chars are dropped.
        app.handle_event(AppEvent::Paste("nsec1abcdef\n".into()));
        assert_eq!(
            app.module_setting_edit.as_ref().map(|e| e.buffer.as_str()),
            Some("nsec1abcdef"),
            "the paste filled the setting field, newline stripped"
        );
    }

    #[test]
    fn session_roundtrip() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        // prefix + v → split into two panes.
        app.handle_event(key(' ', KeyModifiers::CONTROL));
        app.handle_event(key('v', KeyModifiers::NONE));
        assert_eq!(app.layout().len(), 2);
        app.rename_workspace(0, "Luvus website").unwrap();
        app.set_workspace_pinned(0, true).unwrap();

        let json = serde_json::to_string(&persist::snapshot(&app)).unwrap();
        let snap: SessionSnapshot = serde_json::from_str(&json).unwrap();

        let (tx2, _rx2) = mpsc::channel();
        let restored = App::from_snapshot(snap, tx2).expect("restore");
        assert_eq!(restored.workspaces.len(), 1);
        assert_eq!(restored.layout().len(), 2);
        assert_eq!(restored.workspaces[0].name, "Luvus website");
        assert!(restored.workspaces[0].pinned);
    }

    #[test]
    fn backend_restore_policy_omits_external_panes_and_preserves_live_labels() {
        let _env = crate::persist::test_env("backend-restore-policy");
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let restorable = app.layout().focus;
        app.backend_labels
            .insert(restorable, "interactive-shell".into());

        let (reply, response) = std::sync::mpsc::channel();
        app.start_backend_create(ApiRequest {
            id: "external-supervisor".into(),
            method: "terminal.backend.create".into(),
            params: json!({
                "cwd": std::env::current_dir().unwrap(),
                "label": "hand-supervisor",
                "placement": {"kind": "workspace"},
                "focus": false,
                "restore": false,
            }),
            reply,
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let response = loop {
            if let Ok(response) = response.try_recv() {
                break response;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "terminal creation timed out");
            app.handle_event(
                rx.recv_timeout(remaining)
                    .expect("terminal creation publishes an app event"),
            );
        };
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["result"]["restore"], false);
        let external = PaneId(
            response["result"]["pane_id"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap(),
        );
        assert!(app.backend_non_restorable.contains(&external));
        let (inventory_reply, _inventory_response) = std::sync::mpsc::channel();
        let inventory: Value = serde_json::from_str(&app.handle_terminal_backend(&ApiRequest {
            id: "inventory".into(),
            method: "terminal.backend.inventory".into(),
            params: json!({}),
            reply: inventory_reply,
        }))
        .unwrap();
        let pane_id = external.0.to_string();
        let terminal = inventory["result"]["terminals"]
            .as_array()
            .unwrap()
            .iter()
            .find(|terminal| terminal["pane_id"].as_str() == Some(pane_id.as_str()))
            .expect("external terminal is inventoried");
        assert_eq!(terminal["label"], "hand-supervisor");
        assert_eq!(terminal["restore"], false);

        let status = app.status.get_mut(&external).unwrap();
        status.agent = "claude".into();
        status.agent_session = Some(AgentSession {
            agent: "claude".into(),
            session_id: "external-session".into(),
        });

        let snapshot = persist::snapshot(&app);
        let saved = snapshot.workspaces[0]
            .tabs
            .iter()
            .flat_map(|tab| &tab.panes)
            .map(|(id, pane)| (*id, pane))
            .collect::<Vec<_>>();
        assert_eq!(saved.len(), 1, "external pane is absent from the snapshot");
        assert_eq!(saved[0].0, restorable.0);
        assert_eq!(
            saved[0].1.backend_label.as_deref(),
            Some("interactive-shell")
        );
        let json = serde_json::to_string(&snapshot).unwrap();
        assert!(!json.contains("hand-supervisor"));
        assert!(!json.contains("external-session"));

        let (restored_tx, _restored_rx) = std::sync::mpsc::channel();
        let restored = App::from_snapshot(snapshot, restored_tx).expect("surviving pane restores");
        assert_eq!(restored.layout().len(), 1);
        let restored_pane = restored.layout().focus;
        assert_eq!(
            restored
                .backend_labels
                .get(&restored_pane)
                .map(String::as_str),
            Some("interactive-shell")
        );
        assert!(restored.backend_non_restorable.is_empty());
    }

    #[test]
    fn snapshot_keeps_the_active_tab_when_an_earlier_external_tab_is_omitted() {
        let _env = crate::persist::test_env("backend-restore-active-tab");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let external = app.layout().focus;
        app.backend_non_restorable.insert(external);

        app.new_tab();
        let expected_tab = app.ws().tabs[1].id.clone();
        app.new_tab();
        app.workspaces[0].active_tab = 1;

        let snapshot = persist::snapshot(&app);
        assert_eq!(snapshot.workspaces[0].tabs.len(), 2);
        assert_eq!(snapshot.workspaces[0].active_tab, 0);
        assert_eq!(snapshot.workspaces[0].tabs[0].id, expected_tab);

        let (restored_tx, _restored_rx) = std::sync::mpsc::channel();
        let restored = App::from_snapshot(snapshot, restored_tx).expect("remaining tabs restore");
        assert_eq!(
            restored.ws().tabs[restored.ws().active_tab].id,
            expected_tab
        );
    }

    #[test]
    fn pane_screen_opt_out_ignores_and_schedules_scrubbing_of_existing_content() {
        let _env = crate::persist::test_env("pane-screen-restore-opt-out");
        let (tx, _rx) = std::sync::mpsc::channel();
        let app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        app.panes
            .get(&pane)
            .unwrap()
            .engine
            .lock()
            .unwrap()
            .advance(b"\x1b[2J\x1b[HLUVUS-RESTORE-PRIVATE-MARKER");
        let snapshot = persist::snapshot(&app);
        assert!(snapshot.workspaces.iter().any(|workspace| workspace
            .tabs
            .iter()
            .flat_map(|tab| &tab.panes)
            .any(|(_, pane)| pane
                .screen
                .as_deref()
                .is_some_and(|screen| screen.contains("LUVUS-RESTORE-PRIVATE-MARKER")))));
        drop(app);

        let mut config = crate::config::Config::default();
        config.session.persist_pane_screen = false;
        crate::config::save(&config);

        let (restored_tx, _restored_rx) = std::sync::mpsc::channel();
        let restored = App::from_snapshot(snapshot, restored_tx).expect("layout restores");
        let pane = restored.layout().focus;
        assert!(
            !restored
                .panes
                .get(&pane)
                .unwrap()
                .engine
                .lock()
                .unwrap()
                .detection_text(24)
                .contains("LUVUS-RESTORE-PRIVATE-MARKER"),
            "saved terminal content must not be replayed after opt-out"
        );
        assert!(restored.session_dirty);
        assert!(
            restored.persist_session_now,
            "the old on-disk snapshot is scheduled for immediate scrubbing"
        );
    }

    #[test]
    fn program_resume_results_are_fenced_across_disable_and_pty_identity() {
        let _env = crate::persist::test_env("resume-fence");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let id = app.layout().focus;
        let (root, start, epoch) = {
            let pane = app.panes.get(&id).unwrap();
            let root = pane.child_pid.load(std::sync::atomic::Ordering::SeqCst);
            assert_ne!(root, 0);
            let start = pane
                .terminal_runtime()
                .and_then(|runtime| runtime.start_marker)
                .expect("pty start marker");
            let epoch = pane.resume().lock().unwrap().epoch();
            (root, start, epoch)
        };
        let cwd = std::env::temp_dir();
        let report = crate::terminal::program_resume::Report {
            pid: root,
            time: 1_795_543_200,
            action: Some(crate::terminal::program_resume::ReportAction::Command {
                argv: vec!["nvim".into()],
                cwd: Some(cwd.display().to_string()),
            }),
        };
        let observed = Some((
            crate::terminal::program_resume::ProcessIdentity {
                start: "start".into(),
                user: "user".into(),
                cwd: Some(cwd),
                direct: true,
            },
            0,
        ));
        app.panes
            .get(&id)
            .unwrap()
            .resume()
            .lock()
            .unwrap()
            .clear_reports();
        assert!(!app.apply_program_resume(
            id,
            epoch,
            root,
            start.clone(),
            vec![(report.clone(), observed.clone())],
        ));
        let epoch = app.panes[&id].resume().lock().unwrap().epoch();
        assert!(!app.apply_program_resume(
            id,
            epoch,
            root.wrapping_add(1),
            start.clone(),
            vec![(report.clone(), observed.clone())],
        ));
        assert!(!app.apply_program_resume(
            id,
            epoch,
            root,
            "replaced-pty".into(),
            vec![(report.clone(), observed.clone())],
        ));
        app.config.session.program_resume = false;
        assert!(!app.apply_program_resume(
            id,
            epoch,
            root,
            start.clone(),
            vec![(report.clone(), observed.clone())],
        ));
        app.config.session.program_resume = true;
        assert!(app.apply_program_resume(id, epoch, root, start, vec![(report, observed)],));
        assert_eq!(
            app.panes[&id]
                .resume()
                .lock()
                .unwrap()
                .command()
                .unwrap()
                .program_name(),
            "nvim"
        );
    }

    #[test]
    fn agents_filter_config_controls_fresh_and_restored_apps() {
        let _env = crate::persist::test_env("agents-filter-construction");
        let (tx, _rx) = std::sync::mpsc::channel();
        let app = App::new(80, 24, tx).unwrap();
        assert!(
            !app.agents_active_only,
            "missing preference defaults to All"
        );
        assert!(
            !app.agents_this_workspace,
            "missing scope defaults to All workspaces"
        );
        let snapshot = serde_json::to_string(&persist::snapshot(&app)).unwrap();

        let (tx2, _rx2) = std::sync::mpsc::channel();
        let restored = App::from_snapshot(serde_json::from_str(&snapshot).unwrap(), tx2).unwrap();
        assert!(
            !restored.agents_active_only,
            "snapshot restoration also defaults to All"
        );
        assert!(
            !restored.agents_this_workspace,
            "snapshot restoration also defaults to All workspaces"
        );

        let mut config = crate::config::load();
        config.agents_active_only = true;
        config.agents_this_workspace = true;
        crate::config::save(&config);

        let (tx3, _rx3) = std::sync::mpsc::channel();
        let fresh = App::new(80, 24, tx3).unwrap();
        assert!(fresh.agents_active_only, "fresh construction reads Active");
        assert!(
            fresh.agents_this_workspace,
            "fresh construction reads This workspace"
        );

        let (tx4, _rx4) = std::sync::mpsc::channel();
        let restored = App::from_snapshot(serde_json::from_str(&snapshot).unwrap(), tx4).unwrap();
        assert!(
            restored.agents_active_only,
            "snapshot restoration reads config instead of snapshot state"
        );
        assert!(
            restored.agents_this_workspace,
            "snapshot restoration reads scope from config"
        );
    }

    #[test]
    fn stale_named_app_change_does_not_restore_an_old_theme() {
        let _env = crate::persist::test_env("named-app-config-merge");
        let initial = crate::config::Config {
            theme: "gruvbox-light".into(),
            ..crate::config::Config::default()
        };
        crate::config::save(&initial);

        let (alpha_tx, _alpha_rx) = mpsc::channel();
        let (beta_tx, _beta_rx) = mpsc::channel();
        let mut alpha = App::new(80, 24, alpha_tx).unwrap();
        let mut beta = App::new(80, 24, beta_tx).unwrap();
        assert_eq!(alpha.config.theme, "gruvbox-light");
        assert_eq!(beta.config.theme, "gruvbox-light");

        alpha.apply_theme("quattro-rally");
        assert!(beta.set_agents_filter(true));
        alpha.flush_config_for_test(&_alpha_rx);
        beta.flush_config_for_test(&_beta_rx);

        let merged = crate::config::load();
        assert_eq!(merged.theme, "quattro-rally");
        assert!(merged.agents_active_only);

        let (restarted_tx, _restarted_rx) = mpsc::channel();
        let restarted = App::new(80, 24, restarted_tx).unwrap();
        assert_eq!(restarted.config.theme, "quattro-rally");
    }

    // A saved pane whose cwd no longer exists (deleted project dir) must not
    // cost the user the whole session: the pane falls back to the workspace
    // dir / home and everything else restores intact.
    #[test]
    fn restore_survives_a_deleted_pane_cwd() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.handle_event(key(' ', KeyModifiers::CONTROL));
        app.handle_event(key('v', KeyModifiers::NONE));
        assert_eq!(app.layout().len(), 2);

        let mut snap = persist::snapshot(&app);
        // Simulate one pane's project dir vanishing between save and restore.
        snap.workspaces[0].tabs[0].panes[0].1.cwd =
            std::path::PathBuf::from("/nonexistent/deleted-project-xyz");

        let (tx2, _rx2) = mpsc::channel();
        let restored = App::from_snapshot(snap, tx2).expect("session survives a missing pane cwd");
        assert_eq!(restored.workspaces.len(), 1, "workspace kept");
        assert_eq!(
            restored.layout().len(),
            2,
            "both panes restored (one fell back)"
        );
        // Every restored pane spawned somewhere real.
        assert_eq!(restored.panes.len(), 2);
    }

    #[test]
    fn splits_both_directions() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let area = Rect::new(0, 0, 80, 24);

        // `v` → side-by-side (vertical divider): same y, different x.
        app.handle_event(key(' ', KeyModifiers::CONTROL));
        app.handle_event(key('v', KeyModifiers::NONE));
        let r = app.layout().panes(area);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].rect.y, r[1].rect.y);
        assert_ne!(r[0].rect.x, r[1].rect.x);

        // `s` → stacked (horizontal divider): a pair sharing x but different y.
        app.handle_event(key(' ', KeyModifiers::CONTROL));
        app.handle_event(key('s', KeyModifiers::NONE));
        let r = app.layout().panes(area);
        assert_eq!(r.len(), 3);
        let stacked = r.iter().any(|a| {
            r.iter()
                .any(|b| a.rect.x == b.rect.x && a.rect.y != b.rect.y)
        });
        assert!(stacked, "horizontal-divider split not produced by `s`");
    }

    #[test]
    fn border_only_when_split() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        // Isolate `$LUVUS_HOME` so this renders the *default* layout. Without it
        // the test read the developer's real `~/.luvus` config, so a user who had
        // (say) a right sidebar mounted saw its chrome counted as pane borders —
        // failing alone but passing in a full run, purely because some earlier
        // test's `test_env` had already redirected the global env var.
        let _env = crate::persist::test_env("border-split");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        // Borders use ratatui's native box-drawing glyphs, so count cells
        // carrying one of them in the pane area (right of the sidebar).
        let border_cells = |app: &mut App| -> usize {
            let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
            term.draw(|f| crate::ui::render(f, app)).unwrap();
            let buf = term.backend().buffer().clone();
            let px = app.last_pane_area.x;
            buf.content()
                .iter()
                .enumerate()
                .filter(|(i, c)| {
                    let x = (*i as u16) % 100;
                    x >= px && matches!(c.symbol(), "│" | "─" | "┌" | "┐" | "└" | "┘")
                })
                .count()
        };
        // A lone pane: no border.
        assert_eq!(
            border_cells(&mut app),
            0,
            "single pane should have no border"
        );
        // After a split: the panes are framed.
        app.handle_event(key(' ', KeyModifiers::CONTROL));
        app.handle_event(key('v', KeyModifiers::NONE));
        assert!(border_cells(&mut app) > 0, "split panes should be bordered");
    }

    #[test]
    fn click_focuses_pane() {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.handle_event(key(' ', KeyModifiers::CONTROL));
        app.handle_event(key('v', KeyModifiers::NONE)); // split → 2 panes
        let leaves = app.layout().leaves();
        let (a, b) = (leaves[0], leaves[1]);
        assert_eq!(app.layout().focus, b); // new pane focused after split

        // Simulate the render having recorded pane hitboxes.
        app.pane_rects = vec![(a, Rect::new(0, 0, 10, 10)), (b, Rect::new(10, 0, 10, 10))];
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 3,
            row: 3,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.layout().focus, a); // click in pane a focuses it
    }

    #[test]
    fn text_modal_swallowing_a_click_does_not_close_bar_overflow() {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let _env = crate::persist::test_env("modal-before-bar");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.worktree_prompt = Some(String::new());
        app.bar.overflow = Some(crate::bar::OverflowPopup {
            region: crate::bar::BarRegion::BottomRight,
            keys: vec![crate::bar::CORE_RUNTIME.to_string()],
            rect: Rect::new(60, 20, 10, 3),
        });
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 1,
            row: 1,
            modifiers: KeyModifiers::NONE,
        }));

        assert!(app.worktree_prompt.is_some());
        assert!(
            app.bar.overflow.is_some(),
            "the modal owns the click before hidden bar hit targets"
        );
    }

    #[test]
    fn close_tab_removes_it_and_its_panes() {
        let _env = crate::persist::test_env("close-tab");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.handle_event(key(' ', KeyModifiers::CONTROL));
        app.handle_event(key('c', KeyModifiers::NONE)); // new tab (+ its pane)
        assert_eq!(app.ws().tabs.len(), 2);
        let before = app.panes.len();

        app.handle_event(key(' ', KeyModifiers::CONTROL));
        app.handle_event(key('X', KeyModifiers::NONE)); // close the tab's only pane → tab drops
        assert_eq!(app.ws().tabs.len(), 1);
        assert!(app.panes.len() < before);
    }

    #[test]
    fn picker_w_creates_a_worktree_only_on_a_repo() {
        let mk = |path: &str, is_repo: bool| crate::app::FolderPicker {
            path: std::path::PathBuf::from(path),
            entries: Vec::new(),
            cursor: 0,
            creating: None,
            going_to: None,
            go_to_cycle: None,
            go_to_generation: 0,
            go_to_scanning: None,
            error: None,
            is_repo,
            show_hidden: false,
        };

        // On a git repo: `w` closes the picker and opens the branch prompt,
        // targeting the browsed folder.
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.picker = Some(mk("/tmp/some-repo", true));
        app.handle_picker_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
        assert!(app.picker.is_none(), "picker closes");
        assert!(app.worktree_prompt.is_some(), "branch prompt opens");
        assert_eq!(
            app.worktree_repo,
            Some(std::path::PathBuf::from("/tmp/some-repo"))
        );

        // On a plain folder: `w` is inert.
        let (tx2, _rx2) = std::sync::mpsc::channel();
        let mut app2 = App::new(80, 24, tx2).unwrap();
        app2.picker = Some(mk("/tmp/plain", false));
        app2.handle_picker_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
        assert!(app2.picker.is_some(), "non-repo: picker stays open");
        assert!(app2.worktree_prompt.is_none(), "non-repo: no prompt");
    }

    #[test]
    fn worktree_prompt_surfaces_errors_instead_of_silently_failing() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        // A non-repo target → create_worktree fails at the is_repo check.
        app.worktree_repo = Some(std::path::PathBuf::from("/definitely/not/a/repo"));
        app.worktree_prompt = Some("feature".to_string());

        app.handle_worktree_prompt_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            app.worktree_error.is_some(),
            "the failure is shown, not swallowed"
        );
        assert!(
            app.worktree_prompt.is_some(),
            "prompt stays open so you can retry"
        );
        assert!(
            app.worktree_repo.is_some(),
            "target repo is retained for the retry"
        );

        // Editing the branch clears the stale error.
        app.handle_worktree_prompt_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(app.worktree_error.is_none(), "editing clears the error");

        // Esc tears the whole prompt down.
        app.handle_worktree_prompt_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.worktree_prompt.is_none() && app.worktree_repo.is_none());
    }

    /// Build a repo with one commit and a **sibling-path** worktree — the layout
    /// the old "Open Worktree" folder picker (which only browsed
    /// `~/.luvus/worktrees/`) never showed. Returns `(base, repo, worktree)`.
    fn repo_with_sibling_worktree(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("luvus-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q", "-b", "main"]);
        git(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "x",
        ]);
        let wt = base.join("wt-feature");
        git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            wt.to_str().unwrap(),
        ]);
        (base, repo, wt)
    }

    #[test]
    fn api_worktree_remove_protects_live_agent_task_and_lease() {
        let _env = crate::persist::test_env("worktree-remove-in-use");
        let (base, _repo, worktree) = repo_with_sibling_worktree("worktree-remove-in-use");
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(worktree.clone()));
        let workspace_id = app.ws().id.clone();
        let pane = app.layout().focus;
        let alternate_spelling = worktree.join("..").join("wt-feature");

        let status = app.status.get_mut(&pane).unwrap();
        status.agent = "codex".into();
        status.state = State::Working;

        let added = api_call(
            &mut app,
            "task.add",
            json!({"title":"active worktree task", "workspace_id":workspace_id}),
        );
        assert_eq!(added["result"]["task"]["id"], "t1", "{added}");
        let claimed = api_call(
            &mut app,
            "task.claim",
            json!({"id":"t1", "pane":pane.0.to_string()}),
        );
        assert_eq!(claimed["result"]["task"]["status"], "claimed", "{claimed}");
        app.orch.bind_worktree(
            "t1",
            Some(worktree.to_string_lossy().into_owned()),
            Some("feature".into()),
        );
        app.orch
            .set_status("t1", crate::orch::TaskStatus::Running)
            .unwrap();
        let lease = api_call(
            &mut app,
            "lease.acquire",
            json!({"task":"t1", "paths":["src/**"], "pane":pane.0.to_string()}),
        );
        assert_eq!(lease["result"]["lease"]["id"], "l1", "{lease}");

        let refused = api_call(
            &mut app,
            "worktree.remove",
            json!({"path":alternate_spelling}),
        );
        assert_eq!(refused["error"]["code"], "worktree_in_use", "{refused}");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains(&format!("{}:codex:working", pane.0)));
        assert!(message.contains("t1:running"));
        assert!(message.contains(&format!("l1:pane={}:task=t1", pane.0)));
        assert!(
            worktree.exists(),
            "refusal happens before filesystem deletion"
        );
        assert!(app
            .workspaces
            .iter()
            .any(|workspace| workspace.id == workspace_id));
        assert_eq!(app.orch.task("t1").unwrap().assignee, Some(pane.0));
        assert_eq!(
            app.orch.task("t1").unwrap().status,
            crate::orch::TaskStatus::Running
        );
        assert_eq!(app.orch.leases.len(), 1);

        let unknown_field = api_call(
            &mut app,
            "worktree.remove",
            json!({"path":worktree, "recursive":true}),
        );
        assert_eq!(unknown_field["error"]["code"], "invalid_request");
        let empty_path = api_call(&mut app, "worktree.remove", json!({"path":""}));
        assert_eq!(empty_path["error"]["code"], "invalid_request");

        let invalid_force = api_call(
            &mut app,
            "worktree.remove",
            json!({"path":worktree, "force":"yes"}),
        );
        assert_eq!(invalid_force["error"]["code"], "invalid_request");
        assert!(worktree.exists());

        let forced = api_call(
            &mut app,
            "worktree.remove",
            json!({"path":worktree.join("..").join("wt-feature"), "force":true}),
        );
        assert_eq!(forced["result"]["type"], "ok", "{forced}");
        assert!(!worktree.exists());
        assert!(!app
            .workspaces
            .iter()
            .any(|workspace| workspace.id == workspace_id));
        assert!(app.orch.leases.is_empty());

        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn forced_worktree_remove_closes_cross_workspace_pane_in_deleted_cwd() {
        let _env = crate::persist::test_env("worktree-remove-cross-workspace");
        let (base, _repo, worktree) = repo_with_sibling_worktree("worktree-remove-cross-workspace");
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let workspace_id = app.ws().id.clone();
        let stable_pane = app.layout().focus;
        let cross_workspace_pane = app
            .split_pane(stable_pane, Axis::Col, true)
            .expect("split pane");
        let nested_cwd = worktree.join("nested");
        std::fs::create_dir_all(&nested_cwd).unwrap();
        app.panes.get_mut(&cross_workspace_pane).unwrap().cwd = nested_cwd;

        assert!(app.create_workspace_at(worktree.clone()));
        let removed_workspace_id = app.ws().id.clone();
        let status = app.status.get_mut(&cross_workspace_pane).unwrap();
        status.agent = "codex".into();
        status.state = State::Working;

        let added = api_call(
            &mut app,
            "task.add",
            json!({"title":"cross workspace worker", "workspace_id":workspace_id}),
        );
        assert_eq!(added["result"]["task"]["id"], "t1", "{added}");
        let claimed = api_call(
            &mut app,
            "task.claim",
            json!({"id":"t1", "pane":cross_workspace_pane.0.to_string()}),
        );
        assert_eq!(claimed["result"]["task"]["status"], "claimed", "{claimed}");
        app.orch
            .set_status("t1", crate::orch::TaskStatus::Running)
            .unwrap();
        let lease = api_call(
            &mut app,
            "lease.acquire",
            json!({
                "task":"t1",
                "paths":["src/**"],
                "pane":cross_workspace_pane.0.to_string()
            }),
        );
        assert_eq!(lease["result"]["lease"]["id"], "l1", "{lease}");

        let forced = api_call(
            &mut app,
            "worktree.remove",
            json!({"path":worktree.join("..").join("wt-feature"), "force":true}),
        );
        assert_eq!(forced["result"]["type"], "ok", "{forced}");
        assert!(!worktree.exists());
        assert!(app.panes.contains_key(&stable_pane));
        assert!(!app.panes.contains_key(&cross_workspace_pane));
        assert!(!app
            .workspaces
            .iter()
            .any(|workspace| workspace.id == removed_workspace_id));
        assert_eq!(app.orch.task("t1").unwrap().assignee, None);
        assert!(app.orch.leases.is_empty());

        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn forced_worktree_remove_preserves_pane_through_outbound_symlink() {
        let _env = crate::persist::test_env("worktree-remove-outbound-symlink");
        let (base, _repo, worktree) =
            repo_with_sibling_worktree("worktree-remove-outbound-symlink");
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let link = worktree.join("outside-link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let stable = app.layout().focus;
        let outside_pane = app.split_pane(stable, Axis::Col, true).unwrap();
        app.panes.get_mut(&outside_pane).unwrap().cwd = link;
        let status = app.status.get_mut(&outside_pane).unwrap();
        status.agent = "codex".into();
        status.state = State::Working;

        assert!(app.worktree_remove_blockers(&worktree).is_empty());
        let forced = api_call(
            &mut app,
            "worktree.remove",
            json!({"path":worktree, "force":true}),
        );
        assert_eq!(forced["result"]["type"], "ok", "{forced}");
        assert!(!worktree.exists());
        assert!(outside.exists());
        assert!(app.panes.contains_key(&outside_pane));

        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn forced_worktree_remove_closes_nested_symlink_owners() {
        let _env = crate::persist::test_env("worktree-remove-nested-symlink");
        let (base, _repo, worktree) = repo_with_sibling_worktree("worktree-remove-nested-symlink");
        let nested = worktree.join("nested");
        std::fs::create_dir_all(nested.join("child")).unwrap();
        let alias = base.join("nested-alias");
        std::os::unix::fs::symlink(&nested, &alias).unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let stable = app.layout().focus;
        let cross_workspace_pane = app.split_pane(stable, Axis::Col, true).unwrap();
        app.panes.get_mut(&cross_workspace_pane).unwrap().cwd = alias.join("child");
        assert!(app.create_workspace_at(worktree.clone()));
        let removed_workspace = app.ws().id.clone();
        let removed_pane = app.layout().focus;
        app.workspaces[app.active_ws].cwd = alias.clone();
        app.panes.get_mut(&removed_pane).unwrap().cwd = alias;

        let forced = api_call(
            &mut app,
            "worktree.remove",
            json!({"path":worktree, "force":true}),
        );
        assert_eq!(forced["result"]["type"], "ok", "{forced}");
        assert!(!worktree.exists());
        assert!(app.panes.contains_key(&stable));
        assert!(!app.panes.contains_key(&cross_workspace_pane));
        assert!(!app.panes.contains_key(&removed_pane));
        assert!(!app
            .workspaces
            .iter()
            .any(|workspace| workspace.id == removed_workspace));

        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn worktree_remove_completion_reconciles_changed_ownership() {
        let _env = crate::persist::test_env("worktree-remove-reconcile-ownership");
        let (base, repo, worktree) =
            repo_with_sibling_worktree("worktree-remove-reconcile-ownership");
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let stable_pane = app.layout().focus;

        assert!(app.create_workspace_at(worktree.clone()));
        let moved_workspace = app.ws().id.clone();
        let moved_pane = app.layout().focus;
        let ownership = app.capture_worktree_remove_ownership(&worktree);

        app.workspaces[app.active_ws].cwd = outside.clone();
        app.panes.get_mut(&moved_pane).unwrap().cwd = outside;
        app.active_ws = 0;
        let entered_pane = app
            .split_pane(stable_pane, Axis::Col, true)
            .expect("split pane");
        app.panes.get_mut(&entered_pane).unwrap().cwd = worktree.join("nested");
        assert!(app.create_workspace_at(worktree.clone()));
        let entered_workspace = app.ws().id.clone();

        crate::git::local::worktree_remove_force(&repo, &worktree).unwrap();
        app.finish_explicit_worktree_remove(ownership);

        assert!(app
            .workspaces
            .iter()
            .any(|workspace| workspace.id == moved_workspace));
        assert!(app.panes.contains_key(&moved_pane));
        assert!(!app
            .workspaces
            .iter()
            .any(|workspace| workspace.id == entered_workspace));
        assert!(!app.panes.contains_key(&entered_pane));
        assert!(app.panes.contains_key(&stable_pane));

        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn api_worktree_create_uses_configured_module_provider() {
        use std::os::unix::fs::PermissionsExt;

        let _env = crate::persist::test_env("module-provider-api-create");
        let (base, repo, _sibling) = repo_with_sibling_worktree("module-provider-api-create");
        let path = base.join("wt-topic");
        let module = base.join("module");
        std::fs::create_dir_all(&module).unwrap();
        let fake = module.join("create-worktree");
        std::fs::write(
            &fake,
            r#"#!/bin/sh
if env | grep -q '^LUVUS_WORKTREE_'; then
  printf '%s\n' 'legacy worktree request environment was set' >&2
  exit 3
fi
request="$LUVUS_MODULE_STATE_DIR/request.json"
cat > "$request"
repo=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["repository"])' "$request")
branch=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["branch"])' "$request")
branch_exists=$(python3 -c 'import json,sys; print(str(json.load(open(sys.argv[1]))["branch_exists"]).lower())' "$request")
if [ "$branch" = hook-error ]; then
  printf '%s\n' 'provider needs interactive approval' >&2
  exit 2
fi
if [ "$branch_exists" = false ]; then create='-b'; fi
safe=$(printf '%s' "$branch" | tr '/ ' '--')
target="$(dirname "$repo")/wt-$safe"
git -C "$repo" worktree add -q $create "$branch" "$target"
if [ "$branch" = post-create-error ]; then
  printf '%s\n' 'uncommitted provider work' > "$target/uncommitted.txt"
  printf '%s\n' 'provider failed after creating the worktree' >&2
  exit 2
fi
if [ "$branch" = invalid-json ]; then
  printf '%s\n' 'uncommitted provider work' > "$target/uncommitted.txt"
  printf '%s\n' 'provider log on stdout'
  exit 0
fi
printf '%s\n' "{\"path\":\"$target\"}"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            module.join("luvus-module.toml"),
            r#"id = "example.worktree"
name = "Worktree provider"
version = "0.1.0"
min_luvus_version = "0.14.0"
[worktree_provider]
command = ["./create-worktree"]
remove_command = ["./remove-worktree"]
identity_bound_remove = true
"#,
        )
        .unwrap();
        let remove = module.join("remove-worktree");
        std::fs::write(
            &remove,
            r#"#!/bin/sh
if env | grep -q '^LUVUS_WORKTREE_'; then
  printf '%s\n' 'legacy worktree request environment was set' >&2
  exit 3
fi
request="$LUVUS_MODULE_STATE_DIR/remove-request.json"
cat > "$request"
repo=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["repository"])' "$request")
path=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["path"])' "$request")
branch=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["branch"])' "$request")
force=$(python3 -c 'import json,sys; print(str(json.load(open(sys.argv[1]))["force"]).lower())' "$request")
expected=$(python3 -c 'import json,sys; print("yes" if json.load(open(sys.argv[1])).get("expected_identity") else "no")' "$request")
if [ "$expected" = yes ]; then
  # Move first, then verify the moved directory before removing it. A changed
  # path may be moved temporarily, but it must never be the deletion target.
  quarantine="${path}.removing.$$"
  git -C "$repo" worktree move "$path" "$quarantine" || exit 4
  if ! python3 -c 'import json,os,sys; e=json.load(open(sys.argv[1]))["expected_identity"]; s=os.stat(sys.argv[2]); sys.exit(0 if (s.st_dev == e["volume"] and s.st_ino == e["file"]) else 4)' "$request" "$quarantine"; then
    git -C "$repo" worktree move "$quarantine" "$path"
    exit 4
  fi
  path="$quarantine"
fi
if [ "$branch" = stdout-remove ]; then
  git -C "$repo" worktree remove "$path"
  printf noise
  exit 0
fi
if [ "$branch" = stdout-no-remove ]; then printf noise; exit 0; fi
if [ "$branch" = no-remove ]; then exit 0; fi
if [ "$force" = true ]; then force_arg='--force'; fi
git -C "$repo" worktree remove $force_arg "$path"
if [ "$branch" = post-remove-error ]; then
  printf '%s\n' 'provider failed after removing the worktree' >&2
  exit 2
fi
"#,
        )
        .unwrap();
        std::fs::set_permissions(&remove, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (tx, events) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.module_link_with(&module, true, None).unwrap();
        let info = api_call(
            &mut app,
            "module.info",
            serde_json::json!({"id":"example.worktree"}),
        );
        assert_eq!(info["result"]["worktree_provider"], true);
        assert_eq!(info["result"]["worktree_remove_provider"], true);
        app.workspaces[0].cwd = repo.clone();
        app.config.worktree = crate::config::WorktreeConfig {
            provider: "example.worktree".into(),
        };
        let (reply, response) = mpsc::channel();
        app.handle_event(AppEvent::Api(ApiRequest {
            id: "create".into(),
            method: "worktree.create".into(),
            params: serde_json::json!({"branch":"topic"}),
            reply,
        }));
        assert!(response.try_recv().is_err(), "provider request is parked");
        let ping = api_call(&mut app, "ping", serde_json::json!({}));
        assert_eq!(ping["result"]["type"], "pong");
        let response = loop {
            if let Ok(response) = response.try_recv() {
                break serde_json::from_str::<serde_json::Value>(&response).unwrap();
            }
            app.handle_event(
                events
                    .recv_timeout(std::time::Duration::from_secs(3))
                    .expect("provider completion"),
            );
        };
        assert_eq!(
            response["result"]["path"],
            path.display().to_string(),
            "{response}"
        );
        assert!(crate::platform::same_path(&app.ws().cwd, &path));
        let request: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(
                crate::module::paths::state_dir("example.worktree").join("request.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(request["version"], 1);
        assert_eq!(request["operation"], "create");
        assert_eq!(request["repository"], repo.display().to_string());
        assert_eq!(request["branch"], "topic");
        assert_eq!(request["branch_exists"], false);

        app.orch
            .add_task("module worker".into(), vec![], vec![], None)
            .unwrap();
        let workspace_id = app.ws().id.clone();
        let started = api_call_with_workers(
            &mut app,
            &events,
            "task.start",
            serde_json::json!({
                "id":"t1",
                "mode":"worktree",
                "workspace_id":workspace_id
            }),
        );
        assert_eq!(started["result"]["branch"], "luvus/t1");
        assert_eq!(started["result"]["mode"], "worktree");
        assert!(started["result"]["pane"].as_str().is_some());
        let task_path = std::path::PathBuf::from(started["result"]["worktree"].as_str().unwrap());
        assert!(crate::platform::same_path(&app.ws().cwd, &task_path));

        let topic_workspace = app
            .workspaces
            .iter()
            .find(|workspace| crate::platform::same_path(&workspace.cwd, &path))
            .unwrap()
            .id
            .clone();
        let alternate_topic = path.join("..").join("wt-topic");
        assert!(path.exists(), "topic worktree still exists before removal");
        let listed = crate::git::local::worktrees(&repo).unwrap();
        let canonical_topic = std::fs::canonicalize(&path).unwrap();
        assert!(
            listed.iter().any(|worktree| {
                !worktree.is_main
                    && std::fs::canonicalize(&worktree.path)
                        .map(|candidate| crate::platform::same_path(&candidate, &canonical_topic))
                        .unwrap_or(false)
            }),
            "topic worktree is registered: {listed:?}"
        );
        let removed = api_call_with_workers(
            &mut app,
            &events,
            "worktree.remove",
            serde_json::json!({"path":alternate_topic}),
        );
        assert_eq!(removed["result"]["type"], "ok", "{removed}");
        assert!(!path.exists());
        assert!(!app
            .workspaces
            .iter()
            .any(|workspace| workspace.id == topic_workspace));
        let remove_request: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(
                crate::module::paths::state_dir("example.worktree").join("remove-request.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(remove_request["version"], 1);
        assert_eq!(remove_request["operation"], "remove");
        assert_eq!(
            std::fs::canonicalize(remove_request["repository"].as_str().unwrap()).unwrap(),
            std::fs::canonicalize(&repo).unwrap(),
        );
        assert_eq!(
            std::path::Path::new(remove_request["path"].as_str().unwrap()),
            std::path::Path::new(&alternate_topic),
        );
        assert_eq!(remove_request["branch"], "topic");
        assert_eq!(remove_request["force"], false);

        let add_worktree = |branch: &str| {
            let target = base.join(format!("wt-{branch}"));
            let output = std::process::Command::new("git")
                .args(["worktree", "add", "-q", "-b", branch])
                .arg(&target)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(output.status.success());
            target
        };
        let stdout_removed = add_worktree("stdout-remove");
        let stdout_workspace = app.workspaces[0].id.clone();
        app.workspaces[0].cwd = stdout_removed.clone();
        let removed_with_stdout = api_call_with_workers(
            &mut app,
            &events,
            "worktree.remove",
            serde_json::json!({"path":stdout_removed}),
        );
        assert_eq!(removed_with_stdout["result"]["type"], "ok");
        assert!(!stdout_removed.exists());
        assert!(!app
            .workspaces
            .iter()
            .any(|workspace| workspace.id == stdout_workspace));
        crate::git::local::branch_delete_force(&repo, "stdout-remove").unwrap();
        app.active_ws = app
            .workspaces
            .iter()
            .position(|workspace| crate::platform::same_path(&workspace.cwd, &task_path))
            .unwrap();

        let failed_after_remove = add_worktree("post-remove-error");
        let post_remove_result = api_call_with_workers(
            &mut app,
            &events,
            "worktree.remove",
            serde_json::json!({"path":failed_after_remove}),
        );
        assert_eq!(post_remove_result["result"]["type"], "ok");
        assert!(!failed_after_remove.exists());
        crate::git::local::branch_delete_force(&repo, "post-remove-error").unwrap();

        for (branch, expected) in [
            ("stdout-no-remove", "must not write to stdout"),
            ("no-remove", "left the directory in place"),
        ] {
            let target = add_worktree(branch);
            let failed_remove = api_call_with_workers(
                &mut app,
                &events,
                "worktree.remove",
                serde_json::json!({"path":target}),
            );
            assert!(
                failed_remove["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(expected),
                "{failed_remove}"
            );
            assert!(target.exists());
            crate::git::local::worktree_remove_force(&repo, &target).unwrap();
            crate::git::local::branch_delete_force(&repo, branch).unwrap();
        }

        let revision_remove = add_worktree("revision-remove");
        let expected_revision = crate::ipc::api::current_sequence(&app.events);
        let (reply, revision_remove_response) = mpsc::channel();
        app.handle_event(AppEvent::Api(ApiRequest {
            id: "revision-remove".into(),
            method: "worktree.remove".into(),
            params: serde_json::json!({
                "path":revision_remove,
                "if_revision":expected_revision
            }),
            reply,
        }));
        assert!(revision_remove_response.try_recv().is_err());
        app.emit_event("test.remove-revision", serde_json::json!({}));
        let revision_removed = loop {
            if let Ok(response) = revision_remove_response.try_recv() {
                break serde_json::from_str::<serde_json::Value>(&response).unwrap();
            }
            app.handle_event(
                events
                    .recv_timeout(std::time::Duration::from_secs(3))
                    .expect("revisioned remove provider completion"),
            );
        };
        assert_eq!(
            revision_removed["result"]["type"], "ok",
            "{revision_removed}"
        );
        assert!(!revision_remove.exists());
        crate::git::local::branch_delete_force(&repo, "revision-remove").unwrap();

        let managed_parent = crate::persist::config_dir().join("worktrees").join("repo");
        std::fs::create_dir_all(&managed_parent).unwrap();
        let ui_target = managed_parent.join("ui-delete");
        let added = std::process::Command::new("git")
            .args(["worktree", "add", "-q", "-b", "ui-delete"])
            .arg(&ui_target)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            added.status.success(),
            "{}",
            String::from_utf8_lossy(&added.stderr)
        );
        assert!(app.create_workspace_at(ui_target.clone()));
        let ui_id = app.ws().id.clone();
        let ui_identity = app
            .ws()
            .worktree
            .as_ref()
            .unwrap()
            .directory_identity
            .unwrap();
        app.worktree_delete = Some(ui_id.clone());
        app.confirm_worktree_delete();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.worktree_deletes_inflight.contains_key(&ui_id) {
            app.handle_event(
                events
                    .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .expect("UI module removal completes"),
            );
        }
        assert!(!ui_target.exists());
        assert!(
            !managed_parent.exists(),
            "empty managed parent was cleaned up"
        );
        assert!(!app.workspaces.iter().any(|workspace| workspace.id == ui_id));
        let ui_request: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(
                crate::module::paths::state_dir("example.worktree").join("remove-request.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(ui_request["branch"], "ui-delete");
        assert_eq!(ui_request["force"], true);
        assert_eq!(ui_request["expected_identity"], json!(ui_identity));
        crate::git::local::branch_delete_force(&repo, "ui-delete").unwrap();

        app.modules
            .find_mut("example.worktree")
            .unwrap()
            .manifest
            .worktree_provider
            .as_mut()
            .unwrap()
            .identity_bound_remove = false;
        let legacy_ui = add_worktree("legacy-ui-remove");
        assert!(app.create_workspace_at(legacy_ui.clone()));
        let legacy_id = app.ws().id.clone();
        app.worktree_delete = Some(legacy_id.clone());
        app.confirm_worktree_delete();
        while app.worktree_deletes_inflight.contains_key(&legacy_id) {
            app.handle_event(
                events
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("built-in removal completes"),
            );
        }
        assert!(!legacy_ui.exists());
        let last_request: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(
                crate::module::paths::state_dir("example.worktree").join("remove-request.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(last_request["branch"], "ui-delete");
        crate::git::local::branch_delete_force(&repo, "legacy-ui-remove").unwrap();

        let fallback = add_worktree("fallback-remove");
        app.modules
            .find_mut("example.worktree")
            .unwrap()
            .manifest
            .worktree_provider
            .as_mut()
            .unwrap()
            .remove_command = None;
        let fallback_result = api_call(
            &mut app,
            "worktree.remove",
            serde_json::json!({"path":fallback}),
        );
        assert_eq!(fallback_result["result"]["type"], "ok");
        assert!(!fallback.exists());
        crate::git::local::branch_delete_force(&repo, "fallback-remove").unwrap();

        app.modules.find_mut("example.worktree").unwrap().enabled = false;
        let disabled = api_call(
            &mut app,
            "worktree.create",
            serde_json::json!({"branch":"disabled-topic"}),
        );
        assert!(
            disabled["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not enabled"),
            "{disabled}"
        );
        app.modules.find_mut("example.worktree").unwrap().enabled = true;

        let failed = api_call_with_workers(
            &mut app,
            &events,
            "worktree.create",
            serde_json::json!({"branch":"hook-error"}),
        );
        assert_eq!(
            failed["error"]["message"],
            "provider needs interactive approval"
        );

        for branch in ["post-create-error", "invalid-json"] {
            let failed = api_call_with_workers(
                &mut app,
                &events,
                "worktree.create",
                serde_json::json!({"branch":branch}),
            );
            let message = failed["error"]["message"].as_str().unwrap();
            assert!(
                message.contains("ownership could not be proven"),
                "{failed}"
            );
            let orphan = base.join(format!("wt-{branch}"));
            assert!(orphan.exists());
            assert_eq!(
                std::fs::read_to_string(orphan.join("uncommitted.txt")).unwrap(),
                "uncommitted provider work\n"
            );
            assert!(crate::git::local::branch_exists(&repo, branch));
            crate::git::local::worktree_remove_force(&repo, &orphan).unwrap();
            crate::git::local::branch_delete_force(&repo, branch).unwrap();
        }

        let expected_revision = crate::ipc::api::current_sequence(&app.events);
        let (reply, revision_response) = mpsc::channel();
        app.handle_event(AppEvent::Api(ApiRequest {
            id: "revision".into(),
            method: "worktree.create".into(),
            params: serde_json::json!({
                "branch":"revision-topic",
                "if_revision":expected_revision
            }),
            reply,
        }));
        assert!(revision_response.try_recv().is_err());
        app.emit_event("test.revision", serde_json::json!({}));
        let conflict = loop {
            if let Ok(response) = revision_response.try_recv() {
                break serde_json::from_str::<serde_json::Value>(&response).unwrap();
            }
            app.handle_event(
                events
                    .recv_timeout(std::time::Duration::from_secs(3))
                    .expect("revisioned provider completion"),
            );
        };
        assert_eq!(conflict["error"]["code"], "revision_conflict");
        assert!(!base.join("wt-revision-topic").exists());
        assert!(!crate::git::local::branch_exists(&repo, "revision-topic"));

        app.config.worktree.provider = "missing.provider".into();
        let rejected = api_call(
            &mut app,
            "worktree.create",
            serde_json::json!({"branch":"another-topic"}),
        );
        assert!(rejected["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not installed"));
        let _ = std::fs::remove_dir_all(base);
    }

    /// Open the worktree list and apply its scan inline — the bounded worker's
    /// job, done synchronously so a test can assert on the rows at once without
    /// scheduling duplicate filesystem work.
    fn open_worktree_list_now(app: &mut App, repo: &std::path::Path) {
        let generation = app.begin_worktree_list();
        let cwds: Vec<PathBuf> = app.workspaces.iter().map(|w| w.cwd.clone()).collect();
        app.apply_worktree_list(generation, openable_worktrees(repo, &cwds));
    }

    #[test]
    fn open_worktree_list_scans_off_loop_on_the_bounded_executor() {
        let _env = crate::persist::test_env("worktree-open-event");
        let (base, repo, _wt) = repo_with_sibling_worktree("wtevent");

        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.open_worktree_list(&repo);
        let list = app.worktree_open.as_ref().expect("modal opens at once");
        assert!(list.loading, "rows arrive later; the modal shows loading");
        assert!(list.entries.is_empty());

        // ⏎ while loading is a no-op: there's nothing to pick yet, and the
        // modal must not close under the user.
        app.handle_worktree_open_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.worktree_open.is_some());

        // The bounded worker's completion comes back through the app event
        // channel (other events may be interleaved; wait for ours) and fills
        // the rows on the single-writer loop.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let ev = rx
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("worktree scan result arrives");
            let ours = matches!(&ev, AppEvent::IoCompleted(_));
            app.handle_event(ev);
            if ours {
                break;
            }
        }
        let list = app.worktree_open.as_ref().expect("modal stays open");
        assert!(!list.loading);
        assert_eq!(list.entries.len(), 2, "main + sibling worktree both list");
        assert!(list.entries[0].is_main);
        assert_eq!(list.entries[1].branch.as_deref(), Some("feature"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn open_worktree_list_reports_a_full_filesystem_queue() {
        let _env = crate::persist::test_env("worktree-open-queue-full");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();

        // Completed-but-unapplied jobs retain their permits, so this reaches
        // the executor's real admission bound without timing assumptions.
        loop {
            if app
                .io_jobs
                .submit(app.app_tx.clone(), || Box::new(|_| false))
                .is_err()
            {
                break;
            }
        }

        app.open_worktree_list(std::path::Path::new("/not/read/when-full"));
        let list = app.worktree_open.as_ref().expect("modal remains visible");
        assert!(!list.loading, "rejected work must not load forever");
        assert_eq!(list.error.as_deref(), Some("filesystem work queue is full"));
        app.drain_io_jobs();
    }

    #[test]
    fn stale_worktree_list_result_is_dropped() {
        let _env = crate::persist::test_env("worktree-open-stale");
        let (base, repo, _wt) = repo_with_sibling_worktree("wtstale");

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();

        // Closed before the scan landed: the result must not reopen the modal.
        let first = app.begin_worktree_list();
        app.handle_worktree_open_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.worktree_open.is_none());
        assert!(!app.apply_worktree_list(first, openable_worktrees(&repo, &[])));
        assert!(app.worktree_open.is_none(), "a closed modal stays closed");

        // Reopened before the first scan landed: the old result is ignored and
        // the modal keeps waiting for its own.
        let stale = app.begin_worktree_list();
        let second = app.begin_worktree_list();
        assert_ne!(first, second);
        assert_ne!(stale, second);
        assert!(!app.apply_worktree_list(stale, openable_worktrees(&repo, &[])));
        assert!(app.worktree_open.as_ref().unwrap().loading, "still waiting");
        assert!(app.apply_worktree_list(second, openable_worktrees(&repo, &[])));
        let list = app.worktree_open.as_ref().unwrap();
        assert!(!list.loading);
        assert_eq!(list.entries.len(), 2);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn worktree_list_shows_the_git_error_in_the_modal() {
        use ratatui::{backend::TestBackend, Terminal};
        let _env = crate::persist::test_env("worktree-open-error");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let generation = app.begin_worktree_list();
        app.apply_worktree_list(generation, Err("fatal: not a git repository".into()));
        let list = app
            .worktree_open
            .as_ref()
            .expect("modal stays open with the error");
        assert!(!list.loading);
        assert_eq!(list.error.as_deref(), Some("fatal: not a git repository"));

        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let screen: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            screen.contains("not a git repository"),
            "error renders in the modal"
        );

        // ⏎ on an empty (errored) list just closes it.
        app.handle_worktree_open_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.worktree_open.is_none());
    }

    #[test]
    fn worktree_list_resolves_the_open_badge_on_the_worker() {
        // The badge is matched against the workspace roots snapshotted at
        // request time, on the worker — nothing in `apply_worktree_list`
        // stats a path. A symlinked spelling of the root still matches.
        let _env = crate::persist::test_env("worktree-open-badge");
        let (base, repo, wt) = repo_with_sibling_worktree("wtbadge");
        let feature = |entries: &[WorktreeOpenEntry]| {
            entries
                .iter()
                .find(|e| e.branch.as_deref() == Some("feature"))
                .map(|e| e.open)
                .expect("sibling worktree listed")
        };
        assert!(!feature(&openable_worktrees(&repo, &[]).unwrap()));
        assert!(feature(
            &openable_worktrees(&repo, std::slice::from_ref(&wt)).unwrap()
        ));
        #[cfg(unix)]
        {
            let link = base.join("wt-link");
            std::os::unix::fs::symlink(&wt, &link).unwrap();
            assert!(feature(&openable_worktrees(&repo, &[link]).unwrap()));
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn worktree_list_renders_control_characters_in_paths_visibly() {
        use ratatui::{backend::TestBackend, Terminal};
        // `git worktree list -z` keeps a newline inside a path; the cell
        // writer would drop it, gluing the halves together. It renders as
        // its escape instead, so the row shows what the path really is.
        let _env = crate::persist::test_env("worktree-open-ctrl");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.worktree_open = Some(WorktreeOpenList {
            generation: 1,
            loading: false,
            error: None,
            entries: vec![WorktreeOpenEntry {
                path: PathBuf::from("/repo/odd\nname"),
                branch: Some("odd".into()),
                head: "bbbb2222".into(),
                is_main: false,
                open: false,
            }],
            cursor: 0,
        });
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let screen: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            screen.contains("/repo/odd\\nname"),
            "newline shows as its escape"
        );
        assert!(
            !screen.contains("/repo/oddname"),
            "halves are not glued together"
        );
    }

    #[test]
    fn worktree_list_renders_its_loading_row() {
        use ratatui::{backend::TestBackend, Terminal};
        let _env = crate::persist::test_env("worktree-open-loading");
        let (base, repo, _wt) = repo_with_sibling_worktree("wtloading");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.open_worktree_list(&repo);

        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let screen: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains(app.catalog.menu_open_worktree));
        assert!(screen.contains(app.catalog.worktree_loading));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn open_worktree_lists_every_checkout_and_opens_one() {
        let _env = crate::persist::test_env("worktree-open-list");
        let (base, repo, wt) = repo_with_sibling_worktree("wtopen");

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        open_worktree_list_now(&mut app, &repo);
        let list = app.worktree_open.as_ref().expect("modal opens");
        assert_eq!(list.entries.len(), 2, "main + sibling worktree both list");
        assert!(list.entries[0].is_main);
        assert_eq!(list.entries[1].branch.as_deref(), Some("feature"));
        assert!(!list.entries[1].open);

        // ⏎ on the sibling worktree opens it as a workspace.
        let before = app.workspaces.len();
        app.worktree_open.as_mut().unwrap().cursor = 1;
        app.handle_worktree_open_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.worktree_open.is_none(), "modal closes");
        assert_eq!(app.workspaces.len(), before + 1);
        assert_eq!(
            std::fs::canonicalize(&app.workspaces.last().unwrap().cwd).unwrap(),
            std::fs::canonicalize(&wt).unwrap()
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn open_worktree_modal_click_opens_the_row_under_the_pointer() {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use ratatui::{backend::TestBackend, Terminal};

        let _env = crate::persist::test_env("worktree-open-click");
        let (base, repo, wt) = repo_with_sibling_worktree("wtclick");

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        open_worktree_list_now(&mut app, &repo);

        // Render once so the modal records its clickable rects.
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let row1 = app
            .worktree_open_rects
            .iter()
            .find_map(|(hit, rect)| matches!(*hit, PickerHit::Row(1)).then_some(*rect))
            .expect("the sibling worktree row is clickable");

        // The keyboard cursor still sits on row 0, so a click that opened the
        // *highlighted* row instead of the clicked one would fail here.
        let before = app.workspaces.len();
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: row1.x + 2,
            row: row1.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(app.worktree_open.is_none(), "modal closes");
        assert_eq!(app.workspaces.len(), before + 1);
        assert_eq!(
            std::fs::canonicalize(&app.workspaces.last().unwrap().cwd).unwrap(),
            std::fs::canonicalize(&wt).unwrap()
        );

        // The dimmed backdrop cancels, like the folder picker's.
        open_worktree_list_now(&mut app, &repo);
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let after = app.workspaces.len();
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(app.worktree_open.is_none(), "backdrop click cancels");
        assert_eq!(app.workspaces.len(), after, "cancelling opens nothing");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// The new-worktree prompt cancels on a backdrop click like the
    /// open-worktree list does, so the two worktree modals share one gesture. A
    /// click on the modal body (off the footer buttons) is inert: it must not
    /// close the prompt or lose what was typed.
    #[test]
    fn new_worktree_prompt_backdrop_click_cancels_but_body_click_is_inert() {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use ratatui::{backend::TestBackend, Terminal};

        let _env = crate::persist::test_env("worktree-prompt-click");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.worktree_prompt = Some("feature".into());
        app.worktree_repo = Some(std::path::PathBuf::from("/definitely/not/a/repo"));

        // Render once so the prompt records its modal rect.
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let modal = app
            .worktree_prompt_rect
            .expect("prompt records its modal rect");
        let click = |column, row| {
            AppEvent::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };

        // The title row of the modal body: neither a footer button nor backdrop.
        app.handle_event(click(modal.x + 2, modal.y + 1));
        assert_eq!(
            app.worktree_prompt.as_deref(),
            Some("feature"),
            "a click on the modal body keeps the prompt and its text"
        );

        // The dimmed backdrop cancels, like the open-worktree list's.
        assert!(
            modal.x > 0 && modal.y > 0,
            "the modal is centered, so (0,0) is backdrop"
        );
        app.handle_event(click(0, 0));
        assert!(app.worktree_prompt.is_none(), "backdrop click cancels");
        assert!(
            app.worktree_repo.is_none(),
            "cancel clears the pending repo"
        );
        assert!(app.worktree_error.is_none());
    }

    #[test]
    fn open_worktree_modal_hovering_a_row_repaints_it() {
        use ratatui::crossterm::event::{MouseEvent, MouseEventKind};
        use ratatui::{backend::TestBackend, Terminal};

        let _env = crate::persist::test_env("worktree-open-hover");
        let (base, repo, _wt) = repo_with_sibling_worktree("wthover");

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        open_worktree_list_now(&mut app, &repo);

        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let row_rect = |app: &App, i: usize| {
            app.worktree_open_rects
                .iter()
                .find_map(|(hit, rect)| {
                    matches!(*hit, PickerHit::Row(n) if n == i).then_some(*rect)
                })
                .expect("row is recorded")
        };
        let (row0, row1) = (row_rect(&app, 0), row_rect(&app, 1));

        // Moving onto a row is a changed frame: without it the highlight would
        // never repaint, which is what "hover does nothing" looked like.
        let moved = |column, row| {
            AppEvent::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        assert!(
            app.handle_event(moved(row1.x + 2, row1.y)),
            "moving onto a row redraws"
        );
        assert!(
            !app.handle_event(moved(row1.x + 5, row1.y)),
            "moving within one row does not"
        );
        assert!(
            app.handle_event(moved(row0.x + 2, row0.y)),
            "crossing to another row redraws"
        );

        // And the hovered row is actually painted: the pointer sits on row 0,
        // the keyboard cursor too, so hovering row 1 must light a *second* row.
        app.handle_event(moved(row1.x + 2, row1.y));
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let buf = term.backend().buffer().clone();
        let bg_of = |rect: Rect| buf[(rect.x + 2, rect.y)].bg;
        assert_ne!(
            bg_of(row1),
            bg_of(row0),
            "the hovered row is filled differently from the cursor row"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn open_worktree_enter_focuses_an_already_open_checkout() {
        let _env = crate::persist::test_env("worktree-open-focus");
        let (base, repo, wt) = repo_with_sibling_worktree("wtfocus");

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        // The worktree is already open as workspace 0; the repo is workspace 1
        // (and focused, so the ⏎ below must actually switch focus).
        app.workspaces[0].cwd = wt.clone();
        assert!(app.create_workspace_at(repo.clone()));
        assert_eq!(app.active_ws, 1);

        open_worktree_list_now(&mut app, &repo);
        let list = app.worktree_open.as_ref().expect("modal opens");
        let idx = list
            .entries
            .iter()
            .position(|e| e.branch.as_deref() == Some("feature"))
            .unwrap();
        assert!(list.entries[idx].open, "already-open checkout is badged");

        let before = app.workspaces.len();
        app.worktree_open.as_mut().unwrap().cursor = idx;
        app.handle_worktree_open_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.workspaces.len(), before, "no duplicate workspace");
        assert_eq!(app.active_ws, 0, "the existing workspace is focused");

        // Esc just closes the modal.
        open_worktree_list_now(&mut app, &repo);
        app.handle_worktree_open_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.worktree_open.is_none());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn open_worktree_modal_renders_branches_and_badges() {
        use ratatui::{backend::TestBackend, Terminal};

        let _env = crate::persist::test_env("worktree-open-render");
        let (base, repo, wt) = repo_with_sibling_worktree("wtrender");

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.workspaces[0].cwd = wt; // the sibling worktree is already open
        open_worktree_list_now(&mut app, &repo);

        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let screen: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("Open Worktree"), "modal title renders");
        assert!(screen.contains("feature"), "the sibling worktree row lists");
        assert!(screen.contains("● open"), "already-open badge renders");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn open_worktree_modal_truncates_wide_glyph_paths_by_columns() {
        use ratatui::{backend::TestBackend, Terminal};

        let _env = crate::persist::test_env("worktree-open-cjk");
        let (base, repo, _wt) = repo_with_sibling_worktree("wtcjk");
        // A worktree whose path is mostly double-width glyphs: 40 CJK chars are
        // 80 columns, far past the row's path budget, so the path must be
        // truncated by *columns* — char-count truncation overflows the row and
        // clips the trailing "open" badge.
        let cjk = base.join(format!("树{}", "宽".repeat(40)));
        let out = std::process::Command::new("git")
            .args(["worktree", "add", "-q", "-b", "wide", cjk.to_str().unwrap()])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git worktree add failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.workspaces[0].cwd = cjk; // the wide-path worktree is already open
        open_worktree_list_now(&mut app, &repo);

        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let screen: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains("wide"), "the wide-path worktree row lists");
        assert!(
            screen.contains("● open"),
            "badge survives a wide-glyph path (column-aware truncation)"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn open_worktree_modal_keeps_path_and_badge_under_a_long_branch_name() {
        use ratatui::{backend::TestBackend, Terminal};

        let _env = crate::persist::test_env("worktree-open-long-branch");
        let (base, repo, _wt) = repo_with_sibling_worktree("wtlong");
        // A 70-column branch name is wider than the whole row budget. The label
        // must be truncated to share the row with the path's tail and the
        // "open" badge — an untruncated label pushes both off the row.
        let branch = format!("topic/{}", "x".repeat(64));
        let long = base.join("wt-long");
        let out = std::process::Command::new("git")
            .args([
                "worktree",
                "add",
                "-q",
                "-b",
                &branch,
                long.to_str().unwrap(),
            ])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git worktree add failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.workspaces[0].cwd = long; // the long-branch worktree is already open
        open_worktree_list_now(&mut app, &repo);

        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let screen: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            screen.contains("topic/xxx"),
            "the branch label still leads the row"
        );
        assert!(
            screen.contains("wt-long"),
            "the path's tail survives a long branch name"
        );
        assert!(
            screen.contains("● open"),
            "the badge survives a long branch name"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn selection_uses_linear_reading_order_between_lines() {
        // Content rect at (x=2, y=1), 10 wide × 5 tall.
        let content = Rect::new(2, 1, 10, 5);
        let sel = Selection {
            pane: PaneId(1),
            content,
            anchor: (4, 1),
            cursor: (6, 3),
            retained: None,
            scrolled: false,
            dragging: false,
        };
        // First row: from the anchor column to the right edge.
        assert!(sel.contains(4, 1));
        // Last column (right() == 12), but not before the anchor.
        assert!(sel.contains(11, 1));
        assert!(!sel.contains(3, 1));
        // Middle row: selection resumes at the pane's left edge.
        assert!(sel.contains(2, 2) && sel.contains(11, 2));
        // Last row: up to the cursor column.
        assert!(sel.contains(6, 3));
        assert!(!sel.contains(7, 3));
        // Outside the row range / pane.
        assert!(!sel.contains(5, 0) && !sel.contains(5, 4) && !sel.contains(99, 2));
        // Dragging up-left selects the same range (anchor/cursor order-independent).
        let rev = Selection {
            anchor: (6, 3),
            cursor: (4, 1),
            ..sel
        };
        assert!(
            rev.contains(11, 1) && rev.contains(2, 2) && rev.contains(6, 3) && !rev.contains(7, 3)
        );

        let retained = RetainedSelection {
            anchor: (10, 2),
            cursor: (12, 4),
        };
        assert!(retained.contains(10, 2, 10));
        assert!(retained.contains(11, 0, 10));
        assert!(retained.contains(12, 4, 10));
        assert!(!retained.contains(12, 5, 10));
    }

    #[test]
    fn toast_shows_then_expires() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.toast.is_none());
        app.show_toast("Copied");
        assert!(app.toast.is_some());
        // Not expired yet → no change.
        assert!(!app.tick_toast(Instant::now()));
        assert!(app.toast.is_some());
        // Past the expiry → cleared, returns true so the loop redraws once.
        assert!(app.tick_toast(Instant::now() + Duration::from_secs(5)));
        assert!(app.toast.is_none());
    }

    /// The reported bug (docs/43 §3.3): open projectA then projectB, close
    /// projectA, then close projectB — and **projectA came back** while the app
    /// refused to close. `all_workspaces_closed` reset to a fresh node at
    /// `std::env::current_dir()`, which in the server is the folder it was
    /// launched from, i.e. projectA.
    ///
    /// The server and attached client now remain usable with a neutral terminal
    /// at `$HOME`, while the replacement snapshot is persisted immediately.
    #[test]
    fn closing_the_last_workspace_opens_a_home_terminal_without_resurrecting_one() {
        let _env = crate::persist::test_env("server-outlives");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.server_mode = true;

        // A second node, so this mirrors the report (close one, then the other)
        // rather than the single-node case.
        let dir = std::env::temp_dir().join("luvus-lastnode-4b1c9f");
        std::fs::create_dir_all(&dir).expect("temp dir");
        assert!(app.create_workspace_at(dir.clone()));
        assert_eq!(app.workspaces.len(), 2);

        // Close them both, ending with the last one.
        app.close_workspace(0);
        assert_eq!(app.workspaces.len(), 1, "the other node stays open");
        app.close_workspace(0);

        let home = crate::platform::home_dir().expect("the test host has a home directory");
        assert_eq!(app.workspaces.len(), 1, "a neutral workspace remains");
        assert!(
            crate::platform::same_path(&app.workspaces[0].cwd, &home),
            "the replacement is rooted at home, not a project or server launch folder"
        );
        assert_eq!(app.layout().len(), 1, "the user gets one real terminal");
        assert!(
            app.panes.contains_key(&app.layout().focus),
            "the replacement layout owns a live pane"
        );
        assert!(
            !app.should_quit,
            "the attached client remains connected; `server stop` ends the server"
        );
        assert!(
            app.persist_session_now,
            "the replacement snapshot is persisted without waiting for the debounce"
        );

        // The server keeps ticking while clients remain attached to the home terminal.
        for _ in 0..3 {
            app.detect_tick(Instant::now());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// With no node open, the UHP must answer with an error rather than
    /// indexing an empty `workspaces` and taking the server down. `handle_api`
    /// already guards this centrally; the session can now *stay* empty rather
    /// than being a brief pre-quit window, so this pins that guard in place.
    #[test]
    fn node_scoped_api_reports_no_session_instead_of_panicking() {
        let _env = crate::persist::test_env("api-no-node");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.server_mode = true;
        force_empty_session(&mut app);
        assert!(app.workspaces.is_empty());

        let call = |app: &mut App, method: &str, params: serde_json::Value| {
            let (reply, _r) = std::sync::mpsc::channel();
            let resp = app.handle_api(&crate::ipc::api::ApiRequest {
                id: "1".into(),
                method: method.into(),
                params,
                reply,
            });
            serde_json::from_str::<serde_json::Value>(&resp).unwrap()
        };

        for method in [
            "workspace.rename",
            "workspace.pin",
            "tab.list",
            "tab.move",
            "tab.swap",
            "tab.close",
            "tab.rename",
            "pane.move",
        ] {
            let res = call(&mut app, method, serde_json::json!({}));
            assert_eq!(
                res.pointer("/error/code").and_then(|v| v.as_str()),
                Some("no_session"),
                "{method} must report the empty session, not panic: {res}"
            );
        }

        // ...but the methods that *open* a node have to get through, or an empty
        // server is a brick only `server stop` can clear. This is the recovery
        // path a client takes when it attaches after a session ended, and the
        // blanket guard used to swallow it.
        let res = call(&mut app, "workspace.list", serde_json::json!({}));
        assert!(
            res.get("error").is_none(),
            "listing nodes with none open is not an error: {res}"
        );

        let res = call(&mut app, "tab.new", serde_json::json!({}));
        assert!(
            res.get("error").is_none(),
            "a tab command from an empty session creates a neutral workspace: {res}"
        );
        assert_eq!(app.workspaces.len(), 1);
        assert_eq!(app.ws().tabs.len(), 1);
        force_empty_session(&mut app);

        let res = call(&mut app, "pane.split", serde_json::json!({}));
        assert!(
            res.get("error").is_none(),
            "a split command from an empty session creates its anchor first: {res}"
        );
        assert_eq!(app.layout().len(), 2);
        force_empty_session(&mut app);

        let dir = std::env::temp_dir().join("luvus-recover-4b1c9f");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let res = call(
            &mut app,
            "workspace.open",
            serde_json::json!({ "path": dir.display().to_string() }),
        );
        assert!(
            res.get("error").is_none(),
            "an empty server must still be able to open a folder: {res}"
        );
        assert_eq!(app.workspaces.len(), 1, "the session is back");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A restore or replacement-shell failure may leave no workspace. Rendering
    /// stays safe and does not substitute a landing screen for the terminal.
    #[test]
    fn an_empty_session_still_renders() {
        let _env = crate::persist::test_env("render-no-node");
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.server_mode = true;
        force_empty_session(&mut app);
        assert!(app.workspaces.is_empty());
        app.pane_rects.push((PaneId(999), Rect::new(1, 1, 2, 2)));

        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let text: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            !text.contains("No workspace open") && !text.contains("Open Workspace"),
            "an empty session does not replace Luvus with a landing card"
        );
        assert!(app.pane_rects.is_empty(), "stale terminal hits are cleared");
        assert!(app.new_ws_rect.is_none(), "no synthetic action is rendered");
    }

    #[test]
    fn closing_last_pane_opens_a_home_terminal_and_accepts_new_tab() {
        let _env = crate::persist::test_env("close-last-pane");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let id = app.layout().focus;
        app.handle_event(AppEvent::PtyExit(id)); // the only pane's shell exits
        assert!(
            !app.should_quit,
            "closing the last pane keeps the client open"
        );
        assert_eq!(app.workspaces.len(), 1);
        assert_ne!(app.layout().focus, id, "the dead pane is replaced");
        assert!(app.panes.contains_key(&app.layout().focus));
        app.handle_event(key(' ', KeyModifiers::CONTROL));
        app.handle_event(key('c', KeyModifiers::NONE));
        assert_eq!(
            app.ws().tabs.len(),
            2,
            "new tab works immediately in the neutral workspace"
        );
        // A stale exit from the old PTY remains harmless after re-entry.
        app.handle_event(AppEvent::PtyExit(id));
    }

    #[test]
    fn closing_an_auto_opened_workspace_keeps_restored_focus_renderable() {
        let _env = crate::persist::test_env("close-auto-opened-workspace");
        let root = std::env::temp_dir().join(format!(
            "luvus-close-auto-opened-workspace-{}",
            std::process::id()
        ));
        let retained = root.join("retained");
        let automatic = root.join("automatic");
        std::fs::create_dir_all(&retained).unwrap();
        std::fs::create_dir_all(&automatic).unwrap();

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(retained.clone()));
        let selected_id = app.ws().id.clone();
        let snapshot = crate::persist::snapshot(&app);
        drop(app);

        let (tx2, _rx2) = std::sync::mpsc::channel();
        let mut app = App::from_snapshot(snapshot, tx2).expect("workspaces restore");
        assert_eq!(app.ws().id, selected_id);

        let open = |app: &mut App, focus: bool| {
            let (reply, _rx) = mpsc::channel();
            let response = app.handle_api(&ApiRequest {
                id: "1".into(),
                method: "workspace.open".into(),
                params: json!({
                    "path": automatic.display().to_string(),
                    "focus": focus,
                }),
                reply,
            });
            let response: Value = serde_json::from_str(&response).unwrap();
            assert!(response.get("error").is_none(), "open failed: {response}");
        };

        open(&mut app, false);
        assert_eq!(
            app.ws().id,
            selected_id,
            "automatic creation preserves the restored selection"
        );
        let automatic_pane = app
            .workspaces
            .iter()
            .find(|workspace| crate::platform::same_path(&workspace.cwd, &automatic))
            .map(|workspace| workspace.tabs[workspace.active_tab].layout.focus)
            .expect("automatic workspace exists");

        // A background shell can exit before the next detection tick. Closing it
        // must leave the restored selection valid for the immediate render.
        app.handle_event(AppEvent::PtyExit(automatic_pane));
        assert_eq!(app.ws().id, selected_id);
        assert!(app.panes.contains_key(&app.layout().focus));

        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();

        // The explicitly focused form follows the same close path and must also
        // fall back to a surviving workspace without waiting for repair.
        open(&mut app, true);
        let focused = app.layout().focus;
        app.handle_event(AppEvent::PtyExit(focused));
        assert!(app.active_ws < app.workspaces.len());
        assert!(app.ws().active_tab < app.ws().tabs.len());
        assert!(app.panes.contains_key(&app.layout().focus));
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();

        drop(app);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn workspace_terminal_cwd_follows_the_focused_pane() {
        let _env = crate::persist::test_env("workspace-focused-pane-cwd");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let root = app.layout().focus;
        app.split(Axis::Col);
        let second = app.layout().focus;
        let root_cwd = app.ws().cwd.join("root-pane");
        let second_cwd = app.ws().cwd.join("focused-pane");
        app.rename_workspace(0, "My project").unwrap();
        app.panes.get_mut(&root).unwrap().cwd = root_cwd.clone();
        app.panes.get_mut(&second).unwrap().cwd = second_cwd;

        app.layout_mut().focus = second;
        assert_eq!(
            app.workspace_terminal_cwd(0),
            app.panes.get(&second).map(|pane| pane.cwd.as_path()),
            "the sidebar follows the terminal the user can type in"
        );
        assert_eq!(
            app.workspaces[0].name, "My project",
            "live pane paths never overwrite a custom workspace label"
        );

        app.layout_mut().focus = root;
        assert_eq!(
            app.workspace_terminal_cwd(0),
            Some(root_cwd.as_path()),
            "moving focus changes the displayed terminal path"
        );
    }

    #[test]
    fn agents_list_is_global() {
        let _env = crate::persist::test_env("agents-global");
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.handle_event(key(' ', KeyModifiers::CONTROL));
        app.handle_event(key('c', KeyModifiers::NONE)); // 2nd tab + its pane
        let ids: Vec<PaneId> = app.panes.keys().copied().collect();
        app.status.get_mut(&ids[0]).unwrap().agent = "claude".into();
        app.status.get_mut(&ids[1]).unwrap().agent = "codex".into();

        let mut term = Terminal::new(TestBackend::new(110, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let text: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        // Both agents show even though only one tab is active.
        assert!(text.contains("claude"), "claude agent missing");
        assert!(
            text.contains("codex"),
            "second-tab agent missing from global list"
        );
    }

    #[test]
    fn tabbar_scrolls_when_full() {
        let _env = crate::persist::test_env("tabbar-full");
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        // This test covers the desktop tab strip. Automatic mobile presentation
        // intentionally replaces it at this width.
        app.config.layout.mobile_width = 0;
        // Add enough tabs to overflow a narrow tab bar.
        for _ in 0..4 {
            app.handle_event(key(' ', KeyModifiers::CONTROL));
            app.handle_event(key('c', KeyModifiers::NONE));
        }
        let mut term = Terminal::new(TestBackend::new(50, 16)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let text: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        // Overflowing tabs render scroll arrows, and the active tab stays visible.
        assert!(
            text.contains('‹') || text.contains('›'),
            "scroll arrows missing when tabs overflow"
        );
        assert!(
            text.contains('5'),
            "active tab (5) not visible after scroll"
        );
    }

    #[test]
    fn agent_session_persists_and_resumes() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let focus = app.layout().focus;

        let (reply, _r) = mpsc::channel();
        app.handle_api(&ApiRequest {
            id: "1".into(),
            method: "pane.report_session".into(),
            params: json!({"pane": focus.0.to_string(), "agent": "claude", "session_id": "abc-123"}),
            reply,
        });
        assert!(app.status.get(&focus).unwrap().agent_session.is_some());

        let json = serde_json::to_string(&persist::snapshot(&app)).unwrap();
        let snap: SessionSnapshot = serde_json::from_str(&json).unwrap();
        let (tx2, _rx2) = mpsc::channel();
        let restored = App::from_snapshot(snap, tx2).expect("restore");
        let rid = restored.layout().focus;
        let sess = restored
            .status
            .get(&rid)
            .unwrap()
            .agent_session
            .as_ref()
            .unwrap();
        assert_eq!(sess.agent, "claude");
        assert_eq!(sess.session_id, "abc-123");
    }

    #[test]
    fn reported_session_usage_is_validated_ordered_and_scan_safe() {
        let _env = crate::persist::test_env("reported-session-usage");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let valid = json!({
            "pane": pane.0.to_string(),
            "agent": "opencode",
            "session_id": "ses_live",
            "usage": {
                "model": "anthropic/claude-sonnet-4",
                "tokens_in": 1200,
                "tokens_out": 340,
                "cache_read": 800,
                "cache_write": 40,
                "cost": 0.42,
                "updated_at": 1000
            }
        });
        let response = api_call(&mut app, "pane.report_session", valid);
        assert_eq!(response["result"]["type"], "ok");

        let key = crate::mission::UsageKey::new("opencode", "ses_live");
        let usage = app.agent_usage.get(&key).unwrap();
        assert_eq!(
            (usage.tokens_in, usage.tokens_out, usage.cache),
            (1200, 340, 840)
        );
        assert_eq!(usage.cost, Some(0.42));
        assert_eq!(app.reported_usage[&key].pane, pane);

        let mut stale = json!({
            "pane": pane.0.to_string(), "agent": "opencode", "session_id": "ses_live",
            "usage": {
                "model": "wrong", "tokens_in": 1, "tokens_out": 1,
                "cache_read": 0, "cache_write": 0, "cost": 1.0, "updated_at": 999
            }
        });
        let response = api_call(&mut app, "pane.report_session", stale.clone());
        assert_eq!(response["error"]["code"], "stale_report");
        assert_eq!(app.agent_usage[&key].tokens_in, 1200);

        stale["usage"]["tokens_in"] = json!(1.5);
        stale["usage"]["updated_at"] = json!(1001);
        let response = api_call(&mut app, "pane.report_session", stale);
        assert_eq!(response["error"]["code"], "invalid_request");
        assert_eq!(app.agent_usage[&key].tokens_in, 1200);

        app.handle_event(crate::event::AppEvent::UsageScanned {
            request: crate::mission::MissionUsageRequest {
                id: 0,
                scope: crate::mission::MissionScope::All,
                workspace: 0,
                workspace_id: None,
            },
            scanned: vec![key.clone()],
            usage: std::collections::HashMap::new(),
            mtimes: std::collections::HashMap::new(),
            report_owned: vec![key.clone()],
        });
        assert_eq!(app.agent_usage[&key].tokens_in, 1200);

        let response = api_call(
            &mut app,
            "pane.report_session",
            json!({"pane":pane.0.to_string(),"agent":"opencode","session_id":"ses_next"}),
        );
        assert_eq!(response["result"]["type"], "ok");
        assert!(!app.agent_usage.contains_key(&key));
        assert!(!app.reported_usage.contains_key(&key));
    }

    #[test]
    fn late_native_scan_cannot_reclassify_removed_reported_usage() {
        let _env = crate::persist::test_env("reported-session-late-scan");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let old = crate::mission::UsageKey::new("opencode", "ses_old");
        let response = api_call(
            &mut app,
            "pane.report_session",
            json!({
                "pane": pane.0.to_string(),
                "agent": "opencode",
                "session_id": "ses_old",
                "usage": {
                    "model": "openai/gpt-5",
                    "tokens_in": 100,
                    "tokens_out": 20,
                    "cache_read": 5,
                    "cache_write": 1,
                    "cost": 0.01,
                    "updated_at": 100
                }
            }),
        );
        assert_eq!(response["result"]["type"], "ok");
        let stale = app.agent_usage[&old].clone();

        let response = api_call(
            &mut app,
            "pane.report_session",
            json!({
                "pane": pane.0.to_string(),
                "agent": "opencode",
                "session_id": "ses_new"
            }),
        );
        assert_eq!(response["result"]["type"], "ok");
        assert!(!app.reported_usage.contains_key(&old));

        app.handle_event(crate::event::AppEvent::UsageScanned {
            request: crate::mission::MissionUsageRequest {
                id: 0,
                scope: crate::mission::MissionScope::All,
                workspace: 0,
                workspace_id: None,
            },
            scanned: vec![old.clone()],
            usage: [(old.clone(), stale)].into(),
            mtimes: [(old.clone(), std::time::SystemTime::UNIX_EPOCH)].into(),
            report_owned: vec![old.clone()],
        });
        assert!(!app.agent_usage.contains_key(&old));
        assert!(!app.usage_mtimes.contains_key(&old));
    }

    #[test]
    fn reported_session_rejects_unknown_fields_agents_and_unsafe_ids_without_mutation() {
        let _env = crate::persist::test_env("reported-session-invalid");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        for params in [
            json!({"pane":pane.0.to_string(),"agent":"claude","session_id":"ok","extra":true}),
            json!({"pane":pane.0.to_string(),"agent":"manifest-only","session_id":"ok"}),
            json!({"pane":pane.0.to_string(),"agent":"claude","session_id":"unsafe id"}),
            json!({"pane":pane.0.to_string(),"agent":"claude","session_id":""}),
        ] {
            let response = api_call(&mut app, "pane.report_session", params);
            assert!(
                response.get("error").is_some(),
                "unexpected response: {response}"
            );
            assert!(app.status[&pane].agent_session.is_none());
        }
    }

    #[test]
    fn reported_session_release_is_idempotent_identity_fenced_and_persistent() {
        let _env = crate::persist::test_env("reported-session-release");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let report = |session: &str| {
            json!({
                "pane": pane.0.to_string(),
                "agent": "opencode",
                "session_id": session,
                "usage": {
                    "model": "openai/gpt-5",
                    "tokens_in": 10,
                    "tokens_out": 5,
                    "cache_read": 2,
                    "cache_write": 1,
                    "cost": 0.01,
                    "updated_at": 100
                }
            })
        };
        let release = |agent: &str, session: &str| {
            json!({
                "pane": pane.0.to_string(),
                "agent": agent,
                "session_id": session,
            })
        };

        assert_eq!(
            api_call(&mut app, "pane.report_session", report("ses_a"))["result"]["type"],
            "ok"
        );
        let stale = api_call(
            &mut app,
            "pane.release_session",
            release("opencode", "ses_old"),
        );
        assert_eq!(stale["error"]["code"], "ownership_conflict");
        assert_eq!(
            app.status[&pane].agent_session.as_ref().unwrap().session_id,
            "ses_a"
        );

        assert_eq!(
            api_call(&mut app, "pane.report_session", report("ses_b"))["result"]["type"],
            "ok"
        );
        let delayed = api_call(
            &mut app,
            "pane.release_session",
            release("opencode", "ses_a"),
        );
        assert_eq!(delayed["error"]["code"], "ownership_conflict");
        assert_eq!(
            app.status[&pane].agent_session.as_ref().unwrap().session_id,
            "ses_b"
        );

        let released = api_call(
            &mut app,
            "pane.release_session",
            release("opencode2", "ses_b"),
        );
        assert_eq!(released["result"]["released"], true);
        assert!(app.status[&pane].agent_session.is_none());
        assert!(!app
            .reported_usage
            .contains_key(&crate::mission::UsageKey::new("opencode", "ses_b")));

        let repeated = api_call(
            &mut app,
            "pane.release_session",
            release("opencode", "ses_b"),
        );
        assert_eq!(repeated["result"]["released"], false);

        let snapshot = persist::snapshot(&app);
        let (restored_tx, _restored_rx) = std::sync::mpsc::channel();
        let restored = App::from_snapshot(snapshot, restored_tx).unwrap();
        assert!(restored.status[&restored.layout().focus]
            .agent_session
            .is_none());
    }

    #[test]
    fn reported_session_has_one_owner_and_closing_that_pane_prunes_its_usage() {
        let _env = crate::persist::test_env("reported-session-owner");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.run_cmd(crate::app::keys::Cmd::SplitRight);
        let panes = app.layout().leaves();
        assert_eq!(panes.len(), 2);
        let owner = panes[0];
        let other = panes[1];
        let payload = |pane: PaneId| {
            json!({
                "pane": pane.0.to_string(),
                "agent": "opencode",
                "session_id": "ses_owned",
                "usage": {
                    "model": "openai/gpt-5",
                    "tokens_in": 10,
                    "tokens_out": 5,
                    "cache_read": 2,
                    "cache_write": 1,
                    "cost": 0.01,
                    "updated_at": 100
                }
            })
        };

        assert_eq!(
            api_call(&mut app, "pane.report_session", payload(owner))["result"]["type"],
            "ok"
        );
        let key = crate::mission::UsageKey::new("opencode", "ses_owned");
        let rejected = api_call(&mut app, "pane.report_session", payload(other));
        assert_eq!(rejected["error"]["code"], "conflict");
        assert_eq!(app.reported_usage[&key].pane, owner);
        assert!(app.status[&other].agent_session.is_none());

        app.close_pane(owner);
        assert!(!app.reported_usage.contains_key(&key));
        assert!(!app.agent_usage.contains_key(&key));
    }

    #[test]
    fn reported_usage_uses_the_same_pricing_override_as_native_usage() {
        let _env = crate::persist::test_env("reported-session-pricing");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.config
            .mission_pricing
            .insert("custom-model".to_string(), [2.0, 8.0, 1.0]);
        let pane = app.layout().focus;
        let response = api_call(
            &mut app,
            "pane.report_session",
            json!({
                "pane": pane.0.to_string(),
                "agent": "opencode",
                "session_id": "ses_priced",
                "usage": {
                    "model": "provider/custom-model-v1",
                    "tokens_in": 1_000_000,
                    "tokens_out": 1_000_000,
                    "cache_read": 1_000_000,
                    "cache_write": 0,
                    "cost": 999.0,
                    "updated_at": 100
                }
            }),
        );
        assert_eq!(response["result"]["type"], "ok");
        let key = crate::mission::UsageKey::new("opencode", "ses_priced");
        assert_eq!(app.agent_usage[&key].cost, Some(11.0));
    }

    #[test]
    fn exited_agent_becomes_shell_and_is_not_resumed() {
        let _env = crate::persist::test_env("agent-exit-shell");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let id = app.layout().focus;
        let root = app
            .panes
            .get(&id)
            .unwrap()
            .child_pid
            .load(std::sync::atomic::Ordering::SeqCst);
        assert_ne!(root, 0, "the fresh pane has a spawned child");
        let shell = app.panes.get(&id).unwrap().command.clone();
        {
            let st = app.status.get_mut(&id).unwrap();
            st.agent = "claude".into();
            st.agent_session = Some(AgentSession {
                agent: "claude".into(),
                session_id: "finished-session".into(),
            });
        }
        let scan = |commands: &[&str]| {
            Some(HashMap::from([(
                root,
                commands.iter().map(|s| s.to_string()).collect(),
            )]))
        };

        // One shell-only observation is not enough: an agent may be starting or
        // re-execing. Seeing it again resets the exit candidate, even when a
        // different recognised agent appears earlier in the same process tree.
        let first_absence_at = Instant::now();
        app.last_proc_at = first_absence_at;
        assert!(
            !app.apply_proc_scan(scan(&[&shell])),
            "the first missing scan only updates the process cache"
        );
        assert!(app.status.get(&id).unwrap().agent_session.is_some());
        assert_eq!(app.status.get(&id).unwrap().agent_absent_scans, 1);
        assert!(
            app.proc_scan_requested,
            "the first confirmed absence queues exactly one follow-up scan"
        );
        for status in app.status.values_mut() {
            status.force_detect = false;
            status.candidate = status.state;
            status.last_activity = first_absence_at - Duration::from_secs(60);
        }
        app.last_detection_audit_at = first_absence_at;
        let follow_up = app
            .next_runtime_deadline(first_absence_at, false)
            .expect("the follow-up scan must wake a detached server");
        assert!(follow_up > first_absence_at);
        assert!(follow_up <= first_absence_at + Duration::from_secs(2));
        app.proc_scan_requested = false;
        assert!(
            !app.apply_proc_scan(scan(&[&shell, "codex", "claude"])),
            "seeing the bound agent again does not change visible lifecycle state"
        );
        assert!(app.status.get(&id).unwrap().agent_session.is_some());
        assert_eq!(app.status.get(&id).unwrap().agent_absent_scans, 0);

        // Two confirmed scans back at the shell clear the resume binding and
        // dirty persistence. A detach may now leave this pane alive as a shell;
        // a later server restart must not relaunch the exited agent.
        app.session_dirty = false;
        assert!(
            !app.handle_event(AppEvent::ProcScanned(crate::event::ProcScan::commands(
                scan(&[&shell])
            )))
        );
        assert!(app.status.get(&id).unwrap().agent_session.is_some());
        assert!(
            app.proc_scan_requested,
            "the first absence re-arms confirmation"
        );
        app.proc_scan_requested = false;
        assert!(
            app.handle_event(AppEvent::ProcScanned(crate::event::ProcScan::commands(
                scan(&[&shell])
            ))),
            "the confirmed exit dirties the sidebar through the event path"
        );
        let st = app.status.get(&id).unwrap();
        assert!(st.agent_session.is_none());
        assert_eq!(st.agent, shell);
        assert!(app.session_dirty);

        let pane = persist::snapshot(&app)
            .workspaces
            .into_iter()
            .flat_map(|ws| ws.tabs)
            .flat_map(|tab| tab.panes)
            .find(|(raw, _)| *raw == id.0)
            .map(|(_, pane)| pane)
            .unwrap();
        assert_eq!(
            pane.agent_session, None,
            "the exited agent is not resumable"
        );
    }

    /// A pane's live name (`pane name`) survives a restart: it is re-attached to
    /// the pane's freshly allocated id on restore, so the sidebar/title keep it.
    #[test]
    fn pane_name_survives_a_restart() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let focus = app.layout().focus;
        app.set_agent_name(focus, Some("backend"));
        assert_eq!(app.agent_name_for(focus), Some("backend"));

        let json = serde_json::to_string(&persist::snapshot(&app)).unwrap();
        let snap: SessionSnapshot = serde_json::from_str(&json).unwrap();
        let (tx2, _rx2) = std::sync::mpsc::channel();
        let restored = App::from_snapshot(snap, tx2).expect("restore");

        // The pane came back under a new id, but its name followed it.
        let rid = restored.layout().focus;
        assert_eq!(restored.agent_name_for(rid), Some("backend"));
    }

    #[test]
    fn ws_menu_pins_and_unpins_and_floats_to_top() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        // A fresh node is unpinned, so the menu offers "Pin".
        assert!(app.ws_menu_items(0).contains(&WsMenuItem::Pin));
        assert!(!app.ws_menu_items(0).contains(&WsMenuItem::Unpin));

        // Pin it via the right-click action.
        app.open_ws_menu(0, 0, 0);
        app.ws_menu_action(WsMenuItem::Pin);
        assert!(app.workspaces[0].pinned, "pinned after Pin");
        // Now the menu offers "Unpin" instead.
        assert!(app.ws_menu_items(0).contains(&WsMenuItem::Unpin));
        // A pinned node sorts to the front of the display order.
        assert_eq!(
            app.workspace_display_order().first().map(|&(i, _)| i),
            Some(0)
        );

        // Unpin restores it.
        app.open_ws_menu(0, 0, 0);
        app.ws_menu_action(WsMenuItem::Unpin);
        assert!(!app.workspaces[0].pinned, "unpinned after Unpin");

        // A linked worktree remains nested under its parent. Pinning the child
        // floats that complete group instead of recording a no-op pin.
        let pane = app.layout().focus;
        let common_dir = PathBuf::from("/tmp/luvus-group/.git");
        app.workspaces.push(Workspace {
            id: crate::ids::public_id("workspace"),
            name: "parent".into(),
            cwd: PathBuf::from("/tmp/luvus-group"),
            branch: None,
            git_ahead_behind: None,
            worktree: Some(crate::git::WorktreeMembership {
                common_dir: common_dir.clone(),
                directory_identity: None,
                linked: false,
            }),
            tabs: vec![Tab::panes(TileLayout::new(pane))],
            active_tab: 0,
            pinned: false,
        });
        app.workspaces.push(Workspace {
            id: crate::ids::public_id("workspace"),
            name: "child".into(),
            cwd: PathBuf::from("/tmp/luvus-group-child"),
            branch: None,
            git_ahead_behind: None,
            worktree: Some(crate::git::WorktreeMembership {
                common_dir,
                directory_identity: None,
                linked: true,
            }),
            tabs: vec![Tab::panes(TileLayout::new(pane))],
            active_tab: 0,
            pinned: false,
        });
        app.set_workspace_pinned(2, true).unwrap();
        assert_eq!(
            app.workspace_display_order(),
            vec![(1, false), (2, true), (0, false)]
        );
    }

    #[test]
    fn sidebar_path_toggles_persist_independently() {
        let _env = crate::persist::test_env("sidebar-path-toggles");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;

        assert!(app.config.layout.workspace_paths);
        assert!(app.config.layout.agent_paths);
        assert!(app.ws_menu_items(0).contains(&WsMenuItem::TogglePath));
        assert!(app
            .agent_menu_items(AgentTarget::Live(pane))
            .contains(&AgentMenuItem::TogglePath));

        app.open_ws_menu(0, 0, 0);
        app.ws_menu_action(WsMenuItem::TogglePath);
        app.flush_config_for_test(&_rx);
        let stored = crate::config::load();
        assert!(!stored.layout.workspace_paths);
        assert!(stored.layout.agent_paths);

        app.open_agent_menu(AgentTarget::Live(pane), 0, 0);
        app.agent_menu_action(AgentMenuItem::TogglePath);
        app.flush_config_for_test(&_rx);
        let stored = crate::config::load();
        assert!(!stored.layout.workspace_paths);
        assert!(!stored.layout.agent_paths);

        drop(app);
        let (tx, _rx) = std::sync::mpsc::channel();
        let restarted = App::new(80, 24, tx).unwrap();
        assert!(!restarted.config.layout.workspace_paths);
        assert!(!restarted.config.layout.agent_paths);
    }

    #[test]
    fn ws_menu_quick_actions_holds_the_copy_rows_and_queues_their_values() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.workspaces[0].branch = Some("feature/demo".into());

        // The top level keeps one compact parent row; the contents moved down.
        let items = app.ws_menu_items(0);
        assert_eq!(
            items.iter().position(|i| *i == WsMenuItem::QuickActions),
            items
                .iter()
                .position(|i| *i == WsMenuItem::TogglePath)
                .map(|i| i + 1),
            "Quick Actions follows the path toggle"
        );
        assert!(
            !items.contains(&WsMenuItem::CopyPath),
            "path row moved down"
        );
        assert!(
            !items.contains(&WsMenuItem::CopyBranch),
            "branch row moved down"
        );
        assert_eq!(
            app.ws_quick_actions(0),
            vec![WsMenuItem::CopyPath, WsMenuItem::CopyBranch],
            "Copy Path then Copy Branch"
        );

        app.open_ws_menu(0, 0, 0);
        app.workspaces[0].cwd = PathBuf::from("/tmp/luvus-copy-path-target");
        app.ws_menu_action(WsMenuItem::CopyPath);
        assert_eq!(
            app.pending_clipboard.as_deref(),
            Some("/tmp/luvus-copy-path-target")
        );

        app.open_ws_menu(0, 0, 0);
        app.ws_menu_action(WsMenuItem::CopyBranch);
        assert_eq!(app.pending_clipboard.as_deref(), Some("feature/demo"));
    }

    #[test]
    fn ws_quick_actions_drop_copy_branch_without_a_branch() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();

        // A node without a branch drops the row, so the action stays inert.
        app.workspaces[0].branch = None;
        assert_eq!(app.ws_quick_actions(0), vec![WsMenuItem::CopyPath]);
        app.open_ws_menu(0, 0, 0);
        app.ws_menu_action(WsMenuItem::CopyBranch);
        assert_eq!(app.pending_clipboard, None);
    }

    #[test]
    fn ws_quick_actions_submenu_hover_click_and_keyboard() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.workspaces[0].branch = Some("feature/demo".into());
        app.workspaces[0].cwd = PathBuf::from("/tmp/luvus-quick-actions");
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();

        // Hovering the parent row opens the submenu on the next render.
        app.open_ws_menu(0, 6, 6);
        app.hover = None;
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let parent = app
            .ws_menu
            .as_ref()
            .unwrap()
            .items
            .iter()
            .find(|(it, _)| *it == WsMenuItem::QuickActions)
            .map(|(_, rect)| *rect)
            .expect("Quick Actions row is present");
        app.hover = Some((parent.x + 1, parent.y));
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(
            app.ws_menu.as_ref().unwrap().quick_open,
            "submenu opened on hover"
        );
        let quick_rects = app.ws_menu.as_ref().unwrap().quick_rects.clone();
        assert_eq!(
            quick_rects.iter().map(|(it, _)| *it).collect::<Vec<_>>(),
            vec![WsMenuItem::CopyPath, WsMenuItem::CopyBranch],
            "submenu lists both copy rows"
        );

        // Clicking a submenu row runs it and closes the menu.
        let (_, copy_path) = quick_rects
            .iter()
            .find(|(it, _)| *it == WsMenuItem::CopyPath)
            .expect("Copy Path offered");
        app.ws_menu_click(copy_path.x + 1, copy_path.y);
        assert!(app.ws_menu.is_none(), "menu closed after a copy");
        assert_eq!(
            app.pending_clipboard.as_deref(),
            Some("/tmp/luvus-quick-actions")
        );

        // The keyboard reaches the same rows: select the parent with `j`, open
        // it with Enter, then move down and run Copy Branch.
        app.open_ws_menu(0, 6, 6);
        app.pending_clipboard = None;
        app.hover = Some((parent.x, parent.y - 1));
        while app.ws_menu.as_ref().and_then(|menu| menu.selected)
            != Some(
                app.ws_menu_items(0)
                    .iter()
                    .position(|it| *it == WsMenuItem::QuickActions)
                    .unwrap(),
            )
        {
            app.handle_ws_menu_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        }
        app.handle_ws_menu_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(
            app.ws_menu.as_ref().unwrap().quick_open,
            "Enter opened the submenu"
        );
        assert_eq!(
            app.ws_menu.as_ref().unwrap().quick_selected,
            Some(0),
            "the first row is selected"
        );
        app.handle_ws_menu_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(app.ws_menu.as_ref().unwrap().quick_selected, Some(1));
        app.handle_ws_menu_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.ws_menu.is_none(), "menu closed after a copy");
        assert_eq!(app.pending_clipboard.as_deref(), Some("feature/demo"));

        // Esc closes the submenu first and keeps the menu open.
        app.open_ws_menu(0, 6, 6);
        app.ws_menu.as_mut().unwrap().quick_open = true;
        app.handle_ws_menu_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let menu = app.ws_menu.as_ref().expect("menu stays open");
        assert!(!menu.quick_open, "Esc closed only the submenu");
        app.handle_ws_menu_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.ws_menu.is_none(), "the second Esc closes the menu");
    }

    #[test]
    fn open_workspace_menu_reuses_snapshotted_repo_capability() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        // A deliberately missing path would fail a fresh `git rev-parse`. The
        // open menu must still use its captured result instead of launching Git
        // again during rendering.
        app.workspaces[0].cwd = std::path::PathBuf::from("luvus-missing-menu-repo");
        app.ws_menu = Some(WsMenu {
            workspace_id: app.workspaces[0].id.clone(),
            is_repo: true,
            anchor: (0, 0),
            items: Vec::new(),
            selected: None,
            module_actions: Vec::new(),
            quick_open: false,
            quick_rects: Vec::new(),
            quick_selected: None,
        });

        assert!(app.ws_menu_items(0).contains(&WsMenuItem::OpenGit));
        assert!(app.ws_menu_items(0).contains(&WsMenuItem::NewWorktree));
    }

    #[test]
    fn workspace_menu_follows_target_identity_after_an_index_shift() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let target_id = crate::ids::public_id("workspace");
        app.workspaces.push(Workspace {
            id: target_id.clone(),
            name: "target".into(),
            cwd: app.workspaces[0].cwd.clone(),
            branch: None,
            git_ahead_behind: None,
            worktree: None,
            tabs: vec![Tab::panes(TileLayout::new(PaneId::alloc()))],
            active_tab: 0,
            pinned: false,
        });

        app.open_ws_menu(1, 0, 0);
        app.close_workspace(0);
        assert_eq!(app.ws_menu_target_index(), Some(0));

        app.ws_menu_action(WsMenuItem::Rename);
        let rename = app
            .ws_rename
            .as_ref()
            .expect("rename targets surviving node");
        assert_eq!(rename.workspace_id, target_id);
    }

    #[test]
    fn workspace_rename_keeps_target_identity_while_modal_is_open() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let target_id = crate::ids::public_id("workspace");
        app.workspaces.push(Workspace {
            id: target_id.clone(),
            name: "target".into(),
            cwd: app.workspaces[0].cwd.clone(),
            branch: None,
            git_ahead_behind: None,
            worktree: None,
            tabs: vec![Tab::panes(TileLayout::new(PaneId::alloc()))],
            active_tab: 0,
            pinned: false,
        });

        app.open_ws_rename(1);
        app.close_workspace(0);
        app.ws_rename.as_mut().unwrap().buffer = "renamed".into();
        app.handle_ws_rename_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(app.workspaces[0].id, target_id);
        assert_eq!(app.workspaces[0].name, "renamed");
    }

    #[test]
    fn workspace_rename_arrows_move_the_caret_instead_of_typing_at_the_end() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.workspaces[0].name = "Recall issue".into();
        app.open_ws_rename(0);
        let press =
            |app: &mut App, code| app.handle_ws_rename_key(KeyEvent::new(code, KeyModifiers::NONE));

        for _ in 0.."issue".len() {
            press(&mut app, KeyCode::Left);
        }
        for c in "bot ".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Home);
        press(&mut app, KeyCode::Delete);
        press(&mut app, KeyCode::Char('r'));
        press(&mut app, KeyCode::End);
        press(&mut app, KeyCode::Char('s'));
        let rename = app.ws_rename.as_ref().expect("rename modal stays open");
        assert_eq!(rename.buffer, "recall bot issues");
        assert!(
            app.ws_menu.is_none() && app.sidebar_focus.is_none(),
            "no navigation"
        );

        press(&mut app, KeyCode::Enter);
        assert_eq!(app.workspaces[0].name, "recall bot issues");
    }

    #[test]
    fn deferred_workspace_actions_abort_after_target_closes() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let survivor_id = crate::ids::public_id("workspace");
        app.workspaces.push(Workspace {
            id: survivor_id.clone(),
            name: "survivor".into(),
            cwd: app.workspaces[0].cwd.clone(),
            branch: None,
            git_ahead_behind: None,
            worktree: None,
            tabs: vec![Tab::panes(TileLayout::new(PaneId::alloc()))],
            active_tab: 0,
            pinned: false,
        });

        let removed_id = app.workspaces[0].id.clone();
        app.open_ws_rename(0);
        app.worktree_delete = Some(removed_id);
        app.close_workspace(0);

        assert_eq!(app.workspaces.len(), 1);
        assert_eq!(app.workspaces[0].id, survivor_id);
        assert_eq!(app.workspaces[0].name, "survivor");
        assert!(app.ws_rename.is_none());
        assert!(app.worktree_delete.is_none());
    }

    #[test]
    fn workspace_menu_dismisses_when_its_target_was_closed() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.open_ws_menu(0, 0, 0);
        app.close_workspace(0);

        assert_eq!(app.ws_menu_target_index(), None);
        app.ws_menu_action(WsMenuItem::Rename);
        assert!(app.ws_menu.is_none());
        assert!(app.ws_rename.is_none());
    }

    #[test]
    fn agent_menu_pins_and_unpins_a_live_agent() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let id = app.layout().focus;
        // A live agent's menu offers Pin (below Rename/Close); a session cannot pin.
        assert!(app
            .agent_menu_items(AgentTarget::Live(id))
            .contains(&AgentMenuItem::Pin));
        assert!(!app
            .agent_menu_items(AgentTarget::Session(0))
            .contains(&AgentMenuItem::Pin));

        app.open_agent_menu(AgentTarget::Live(id), 0, 0);
        app.agent_menu_action(AgentMenuItem::Pin);
        assert!(app.pinned_agents.contains(&id), "pinned");
        // Now the menu offers Unpin.
        assert!(app
            .agent_menu_items(AgentTarget::Live(id))
            .contains(&AgentMenuItem::Unpin));

        app.open_agent_menu(AgentTarget::Live(id), 0, 0);
        app.agent_menu_action(AgentMenuItem::Unpin);
        assert!(!app.pinned_agents.contains(&id), "unpinned");
    }

    /// The flags an agent pane was launched with (docs/62) are pulled from the
    /// captured process argv into the snapshot, and survive a JSON round-trip. An
    /// older snapshot with no such field loads as `None` (serde default), so the
    /// change is backward compatible.
    #[test]
    fn agent_launch_flags_are_captured_in_the_snapshot() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let focus = app.layout().focus;
        // Stand in for the detection scan: a claude pane started with flags.
        //
        // The session is set **explicitly**. The options are keyed off the agent in
        // `agent_session`, and without one that resolves by scanning `~/.claude`,
        // which makes the test pass or fail on whether the machine running it
        // happens to have Claude sessions on disk.
        let st = app.status.get_mut(&focus).unwrap();
        st.agent = "claude".into();
        st.agent_session = Some(AgentSession {
            agent: "claude".into(),
            session_id: "s-flags".into(),
        });
        app.proc_commands.insert(
            focus,
            vec!["claude --model opus --permission-mode bypassPermissions".into()],
        );

        let launch_of = |snap: &SessionSnapshot| -> Option<Vec<String>> {
            snap.workspaces
                .iter()
                .flat_map(|w| &w.tabs)
                .flat_map(|t| &t.panes)
                .find(|(id, _)| *id == focus.0)
                .and_then(|(_, ps)| ps.agent_launch.clone())
        };

        let snap = persist::snapshot(&app);
        assert_eq!(
            launch_of(&snap),
            Some(vec![
                "--model".into(),
                "opus".into(),
                "--permission-mode".into(),
                "bypassPermissions".into(),
            ])
        );

        // Survives serialization.
        let json = serde_json::to_string(&snap).unwrap();
        let back: SessionSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(launch_of(&back).unwrap().len(), 4);

        // A PaneSnap written before this field existed still loads (serde default
        // -> None), so old sessions are unaffected.
        let old: persist::PaneSnap =
            serde_json::from_str(r#"{"cwd":"/tmp/x","command":"sh"}"#).unwrap();
        assert_eq!(old.agent_launch, None);
        assert_eq!(old.backend_label, None);
    }

    #[test]
    fn failed_process_scan_keeps_cache_but_releases_stale_detection_evidence() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        app.proc_commands.insert(pane, vec!["zsh".into()]);
        app.runtime_clients_attached = true;
        app.status.get_mut(&pane).unwrap().force_detect = false;
        assert_eq!(app.running_for_detection(pane), &["zsh"]);

        assert!(!app.apply_proc_scan(None));
        assert_eq!(app.proc_commands.get(&pane).unwrap(), &["zsh"]);
        assert!(app.running_for_detection(pane).is_empty());
        assert!(app.status.get(&pane).unwrap().force_detect);

        assert!(!app.apply_proc_scan(Some(HashMap::new())));
        app.proc_commands.insert(pane, vec!["zsh".into()]);
        assert_eq!(app.running_for_detection(pane), &["zsh"]);
    }

    /// A Devin pane restores from the exact binding Luvus persisted (it has no
    /// session discovery), and the restore never replays the `-- <briefing>`
    /// the pane was launched with: only the options before the separator come
    /// back.
    #[test]
    fn devin_restores_its_exact_binding_without_replaying_the_briefing() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let focus = app.layout().focus;
        let st = app.status.get_mut(&focus).unwrap();
        st.agent = "devin".into();
        st.agent_session = Some(AgentSession {
            agent: "devin".into(),
            session_id: "quiet-meadow".into(),
        });
        app.proc_commands.insert(
            focus,
            vec!["devin --permission-mode auto -- fix the login bug".into()],
        );

        let snap = persist::snapshot(&app);
        let ps = snap
            .workspaces
            .iter()
            .flat_map(|w| &w.tabs)
            .flat_map(|t| &t.panes)
            .find(|(id, _)| *id == focus.0)
            .map(|(_, ps)| ps)
            .unwrap();
        assert_eq!(
            ps.agent_session,
            Some(("devin".to_string(), "quiet-meadow".to_string()))
        );
        assert_eq!(
            ps.agent_launch.as_deref(),
            Some(
                &[
                    "--permission-mode".to_string(),
                    "auto".into(),
                    "--".into(),
                    "fix".into(),
                    "the".into(),
                    "login".into(),
                    "bug".into(),
                ][..]
            )
        );

        let (agent, sid) = ps.agent_session.clone().unwrap();
        assert_eq!(
            crate::agent::resume_for(&agent, &sid, ps.agent_launch.as_deref(), true).as_deref(),
            Some("devin --resume 'quiet-meadow' '--permission-mode' 'auto'\r")
        );
        assert_eq!(
            crate::agent::resume_for(&agent, &sid, ps.agent_launch.as_deref(), false).as_deref(),
            Some("devin --resume 'quiet-meadow'\r")
        );
    }

    /// The captured CLI options are **per pane**, not one global set (docs/62).
    ///
    /// `proc_commands` is keyed by `PaneId` and filled from each pane's own
    /// `child_pid`, so two agents launched differently must each get their own
    /// options back. A regression here would replay one pane's `--sandbox
    /// danger-full-access` into a neighbour that never asked for it.
    #[test]
    fn launch_options_are_captured_per_pane_not_shared() {
        let _env = crate::persist::test_env("per-pane-flags");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let a = app.layout().focus;
        app.split(Axis::Col);
        let b = app.layout().focus;
        assert_ne!(a, b, "two distinct panes");

        // Each pane runs its own agent, with its own hook-reported session, so the
        // options are stored against the agent that will actually be resumed.
        let st = app.status.get_mut(&a).unwrap();
        st.agent = "claude".into();
        st.agent_session = Some(AgentSession {
            agent: "claude".into(),
            session_id: "s-a".into(),
        });
        app.proc_commands
            .insert(a, vec!["claude --model opus".into()]);
        let st = app.status.get_mut(&b).unwrap();
        st.agent = "codex".into();
        st.agent_session = Some(AgentSession {
            agent: "codex".into(),
            session_id: "s-b".into(),
        });
        app.proc_commands
            .insert(b, vec!["codex --sandbox danger-full-access".into()]);

        let snap = persist::snapshot(&app);
        let launch = |id: PaneId| -> Option<Vec<String>> {
            snap.workspaces
                .iter()
                .flat_map(|w| &w.tabs)
                .flat_map(|t| &t.panes)
                .find(|(pid, _)| *pid == id.0)
                .and_then(|(_, ps)| ps.agent_launch.clone())
        };
        assert_eq!(launch(a), Some(vec!["--model".into(), "opus".into()]));
        assert_eq!(
            launch(b),
            Some(vec!["--sandbox".into(), "danger-full-access".into()])
        );

        // With the feature switched **on**, each pane's resume command carries
        // only its own agent's options. The switch turns the feature on; it never
        // pools options across agents, so codex can never be handed claude's
        // `--model opus`.
        let cmd = |id: PaneId| -> String {
            let ps = snap
                .workspaces
                .iter()
                .flat_map(|w| &w.tabs)
                .flat_map(|t| &t.panes)
                .find(|(pid, _)| *pid == id.0)
                .map(|(_, ps)| ps)
                .unwrap();
            let (agent, sid) = ps.agent_session.clone().unwrap();
            crate::agent::resume_for(&agent, &sid, ps.agent_launch.as_deref(), true).unwrap()
        };
        let (ca, cb) = (cmd(a), cmd(b));
        assert!(ca.contains("'--model' 'opus'"), "{ca}");
        assert!(!ca.contains("sandbox"), "claude has none of codex's: {ca}");
        assert!(cb.contains("'--sandbox' 'danger-full-access'"), "{cb}");
        assert!(
            !cb.contains("model") && !cb.contains("opus"),
            "codex must never run claude's model: {cb}"
        );
    }

    /// The captured options must belong to the agent being **resumed**, not to
    /// whatever detection currently sees in the pane (docs/62).
    ///
    /// The two can disagree: a hook reports a session precisely, while detection
    /// reads the screen. Keying the options off the detected name handed one
    /// agent's CLI options to another agent's resume command, e.g.
    /// `codex resume <id> --model opus` from a neighbouring claude.
    #[test]
    fn launch_options_never_cross_between_agents() {
        let _env = crate::persist::test_env("no-bleed");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let id = app.layout().focus;
        // Detection says claude; the hook reported a *codex* session.
        let st = app.status.get_mut(&id).unwrap();
        st.agent = "claude".into();
        st.agent_session = Some(AgentSession {
            agent: "codex".into(),
            session_id: "sess-1".into(),
        });
        app.proc_commands
            .insert(id, vec!["claude --model opus".into()]);

        let snap = persist::snapshot(&app);
        let ps = snap
            .workspaces
            .iter()
            .flat_map(|w| &w.tabs)
            .flat_map(|t| &t.panes)
            .find(|(p, _)| *p == id.0)
            .map(|(_, ps)| ps)
            .expect("the pane is in the snapshot");

        assert_eq!(
            ps.agent_session,
            Some(("codex".into(), "sess-1".into())),
            "codex is what gets resumed"
        );
        assert_eq!(
            ps.agent_launch, None,
            "claude's options must not ride along with codex's resume"
        );

        // And the command that would actually run carries no stray options.
        let (a, sid) = ps.agent_session.clone().unwrap();
        let cmd = crate::agent::resume_for(&a, &sid, ps.agent_launch.as_deref(), true).unwrap();
        assert!(!cmd.contains("opus"), "{cmd}");
        assert_eq!(cmd, crate::agent::resume_command(&a, &sid).unwrap());
    }

    /// Two agent panes in one folder must not both restore the *same* session.
    ///
    /// With no hook-reported id, `persist::snapshot` falls back to
    /// `agent::latest_session(agent, cwd)` — "the newest session for this agent
    /// in this folder". That key is identical for every pane sharing a cwd, and
    /// tabs are not part of it at all, so both panes recorded the same session
    /// id and restored into the same conversation: the reported "a session from
    /// another pane/tab was resumed here". It also corrupts the transcript, as
    /// two agents then append to one file. A pane with no session of its own has
    /// to come back as a plain shell instead.
    #[test]
    fn two_panes_in_one_folder_do_not_resume_the_same_session() {
        let _env = crate::persist::test_env("dup-session");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.run_cmd(crate::app::keys::Cmd::SplitRight);
        let ids = app.layout().leaves();
        assert_eq!(ids.len(), 2, "two panes in one tab");

        // Both panes share a cwd (a split inherits it), which is the whole key.
        let cwd = app.panes.get(&ids[0]).unwrap().cwd.clone();
        assert_eq!(app.panes.get(&ids[1]).unwrap().cwd, cwd, "same folder");

        // A Claude store holding exactly one session for that folder.
        let store = std::env::temp_dir().join(format!("luvus-dupsess-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&store);
        // The real encoder, so a test can never drift from what luvus looks up.
        let proj = crate::agent::claude_project_dir(&store, &cwd);
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("only-session.jsonl"), "{}").unwrap();
        std::env::set_var("CLAUDE_CONFIG_DIR", &store);

        // Neither pane has a hook-reported session, so both fall back to the guess.
        for id in &ids {
            let st = app.status.get_mut(id).unwrap();
            st.agent = "claude".into();
            st.agent_session = None;
        }

        let snap = crate::persist::snapshot(&app);
        let sessions: Vec<Option<String>> = snap.workspaces[0].tabs[0]
            .panes
            .iter()
            .map(|(_, ps)| ps.agent_session.as_ref().map(|(_, sid)| sid.clone()))
            .collect();
        std::env::remove_var("CLAUDE_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&store);

        let claimed: Vec<&String> = sessions.iter().flatten().collect();
        assert!(
            claimed.len() <= 1,
            "one session must not be claimed by two panes, got {sessions:?}"
        );
    }

    /// A hook-reported session belongs to its pane and must never be taken by
    /// another pane's cwd guess — even when the guesser is resolved first.
    /// Precise ids are claimed in a pass of their own before any guessing.
    #[test]
    fn a_hook_reported_session_outranks_another_panes_guess() {
        let _env = crate::persist::test_env("dup-session-hook");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.run_cmd(crate::app::keys::Cmd::SplitRight);
        let mut ids = app.layout().leaves();
        ids.sort_by_key(|p| p.0);
        let (older, newer) = (ids[0], ids[1]);

        let cwd = app.panes.get(&older).unwrap().cwd.clone();
        let store = std::env::temp_dir().join(format!("luvus-hooksess-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&store);
        // The real encoder, so a test can never drift from what luvus looks up.
        let proj = crate::agent::claude_project_dir(&store, &cwd);
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("owned.jsonl"), "{}").unwrap();
        std::env::set_var("CLAUDE_CONFIG_DIR", &store);

        // The *newer* pane owns the session (the hook said so); the older pane
        // has none and would otherwise guess that very id first.
        for id in [older, newer] {
            app.status.get_mut(&id).unwrap().agent = "claude".into();
        }
        app.status.get_mut(&older).unwrap().agent_session = None;
        app.status.get_mut(&newer).unwrap().agent_session = Some(AgentSession {
            agent: "claude".into(),
            session_id: "owned".into(),
        });

        let snap = crate::persist::snapshot(&app);
        let by_pane: std::collections::HashMap<u32, Option<String>> = snap.workspaces[0].tabs[0]
            .panes
            .iter()
            .map(|(raw, ps)| (*raw, ps.agent_session.as_ref().map(|(_, s)| s.clone())))
            .collect();
        std::env::remove_var("CLAUDE_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&store);

        assert_eq!(
            by_pane.get(&newer.0),
            Some(&Some("owned".to_string())),
            "the pane the hook named keeps its own session"
        );
        assert_eq!(
            by_pane.get(&older.0),
            Some(&None),
            "the other pane must not steal it, and restores as a plain shell"
        );
    }

    /// Forking then restarting must restore *two different* conversations.
    ///
    /// A fork shares its parent's folder and gets a brand new session id from the
    /// agent, so the fork's session immediately becomes the newest in that
    /// folder. With sessions resolved by "newest in this folder", the parent
    /// would be handed its own child's conversation and the fork would get
    /// nothing. Forking pins the parent to the session it was forked from, which
    /// leaves the fork free to claim the newer one.
    #[test]
    fn forking_then_restoring_keeps_parent_and_fork_on_their_own_sessions() {
        let _env = crate::persist::test_env("fork-session-split");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let parent = app.layout().focus;
        let cwd = app.panes.get(&parent).unwrap().cwd.clone();

        // A Claude store holding the parent's session.
        let store = std::env::temp_dir().join(format!("luvus-forksess-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&store);
        // The real encoder, so a test can never drift from what luvus looks up.
        let proj = crate::agent::claude_project_dir(&store, &cwd);
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("parent-sess.jsonl"), "{}").unwrap();
        std::env::set_var("CLAUDE_CONFIG_DIR", &store);

        // The parent runs claude with no hook-reported id (the common case).
        {
            let st = app.status.get_mut(&parent).unwrap();
            st.agent = "claude".into();
            st.agent_session = None;
        }
        assert!(app.fork_pane(parent), "claude forks");
        let fork = app.layout().focus;
        assert_ne!(fork, parent);

        // Forking pinned the parent to the session it forked from.
        assert_eq!(
            app.status
                .get(&parent)
                .unwrap()
                .agent_session
                .as_ref()
                .map(|a| a.session_id.as_str()),
            Some("parent-sess"),
            "the parent keeps the conversation it was forked from"
        );

        // The agent now writes the fork's own (newer) session into the folder.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(proj.join("fork-sess.jsonl"), "{}").unwrap();
        app.status.get_mut(&fork).unwrap().agent = "claude".into();

        let snap = crate::persist::snapshot(&app);
        let by_pane: std::collections::HashMap<u32, Option<String>> = snap.workspaces[0].tabs[0]
            .panes
            .iter()
            .map(|(raw, ps)| (*raw, ps.agent_session.as_ref().map(|(_, s)| s.clone())))
            .collect();
        std::env::remove_var("CLAUDE_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&store);

        assert_eq!(
            by_pane.get(&parent.0),
            Some(&Some("parent-sess".to_string())),
            "parent restores its own conversation, not the fork's"
        );
        assert_eq!(
            by_pane.get(&fork.0),
            Some(&Some("fork-sess".to_string())),
            "the fork restores the session it created"
        );
    }

    /// Reproduces: fork, restart, and the fork comes back as a bare shell.
    ///
    /// The parent is live, so its transcript keeps being appended to and is the
    /// *newest* file in the folder. The fork therefore guesses the parent's
    /// session, which the parent already claimed, and is left with nothing. The
    /// guess must fall through to the newest session **not already spoken for**.
    #[test]
    fn a_fork_resumes_even_when_the_parent_transcript_is_newer() {
        let _env = crate::persist::test_env("fork-newer-parent");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let parent = app.layout().focus;
        let cwd = app.panes.get(&parent).unwrap().cwd.clone();

        let store = std::env::temp_dir().join(format!("luvus-forknewer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&store);
        // The real encoder, so a test can never drift from what luvus looks up.
        let proj = crate::agent::claude_project_dir(&store, &cwd);
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("parent-sess.jsonl"), "{}").unwrap();
        std::env::set_var("CLAUDE_CONFIG_DIR", &store);

        {
            let st = app.status.get_mut(&parent).unwrap();
            st.agent = "claude".into();
            st.agent_session = None;
        }
        assert!(app.fork_pane(parent), "claude forks");
        let fork = app.layout().focus;
        app.status.get_mut(&fork).unwrap().agent = "claude".into();

        // The fork writes its session, then the *parent* keeps working — so the
        // parent's transcript ends up with the newer mtime.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(proj.join("fork-sess.jsonl"), "{}").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(proj.join("parent-sess.jsonl"), "{}{}").unwrap();

        let snap = crate::persist::snapshot(&app);
        let by_pane: std::collections::HashMap<u32, Option<String>> = snap.workspaces[0].tabs[0]
            .panes
            .iter()
            .map(|(raw, ps)| (*raw, ps.agent_session.as_ref().map(|(_, s)| s.clone())))
            .collect();
        std::env::remove_var("CLAUDE_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&store);

        assert_eq!(
            by_pane.get(&parent.0),
            Some(&Some("parent-sess".to_string()))
        );
        assert_eq!(
            by_pane.get(&fork.0),
            Some(&Some("fork-sess".to_string())),
            "the fork must still resume its own session, not fall back to a shell"
        );
    }

    /// Disk discovery cannot prove which of multiple sessions belongs to which
    /// unbound pane, even if their pane and session creation orders happen to
    /// match. It must preserve safety by leaving both panes unbound.
    #[test]
    fn ambiguous_unbound_sessions_do_not_guess_by_pane_age() {
        let _env = crate::persist::test_env("session-pairing");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let older = app.layout().focus;
        let cwd = app.panes.get(&older).unwrap().cwd.clone();

        let store = std::env::temp_dir().join(format!("luvus-pairing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&store);
        // The real encoder, so a test can never drift from what luvus looks up.
        let proj = crate::agent::claude_project_dir(&store, &cwd);
        std::fs::create_dir_all(&proj).unwrap();
        // The older pane's session was written first.
        std::fs::write(proj.join("old-sess.jsonl"), "{}").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(proj.join("new-sess.jsonl"), "{}").unwrap();
        std::env::set_var("CLAUDE_CONFIG_DIR", &store);

        app.run_cmd(crate::app::keys::Cmd::SplitRight);
        let mut ids = app.layout().leaves();
        ids.sort_by_key(|p| p.0);
        let newer = *ids.last().unwrap();
        for id in [older, newer] {
            let st = app.status.get_mut(&id).unwrap();
            st.agent = "claude".into();
            st.agent_session = None;
        }

        let snap = crate::persist::snapshot(&app);
        let by_pane: std::collections::HashMap<u32, Option<String>> = snap.workspaces[0].tabs[0]
            .panes
            .iter()
            .map(|(raw, ps)| (*raw, ps.agent_session.as_ref().map(|(_, s)| s.clone())))
            .collect();
        std::env::remove_var("CLAUDE_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&store);

        assert_eq!(by_pane.get(&newer.0), Some(&None));
        assert_eq!(by_pane.get(&older.0), Some(&None));
    }

    /// Regression: tabs do not establish a native agent-session boundary. A user
    /// can create the second tab first and then start its agent before starting
    /// one in the first tab, so global pane ids cannot be used to pair the two
    /// session files. Restarting must not move either conversation across tabs.
    #[test]
    fn ambiguous_sessions_across_tabs_are_not_reassigned() {
        let _env = crate::persist::test_env("cross-tab-session-pairing");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let first_tab_pane = app.layout().focus;
        let cwd = app.panes.get(&first_tab_pane).unwrap().cwd.clone();

        app.run_cmd(crate::app::keys::Cmd::NewTab);
        let second_tab_pane = app.layout().focus;
        assert_ne!(first_tab_pane, second_tab_pane);
        assert_eq!(app.ws().tabs.len(), 2, "two tabs are present");
        assert_eq!(app.panes.get(&second_tab_pane).unwrap().cwd, cwd);

        let store =
            std::env::temp_dir().join(format!("luvus-cross-tab-pairing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&store);
        // The real encoder, so a test can never drift from what luvus looks up.
        let proj = crate::agent::claude_project_dir(&store, &cwd);
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("first-session.jsonl"), "{}").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(proj.join("second-session.jsonl"), "{}").unwrap();
        std::env::set_var("CLAUDE_CONFIG_DIR", &store);

        for id in [first_tab_pane, second_tab_pane] {
            let status = app.status.get_mut(&id).unwrap();
            status.agent = "claude".into();
            status.agent_session = None;
        }

        let snap = crate::persist::snapshot(&app);
        let by_pane: std::collections::HashMap<u32, Option<String>> = snap.workspaces[0]
            .tabs
            .iter()
            .flat_map(|tab| &tab.panes)
            .map(|(raw, ps)| (*raw, ps.agent_session.as_ref().map(|(_, sid)| sid.clone())))
            .collect();
        std::env::remove_var("CLAUDE_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&store);

        assert_eq!(by_pane.get(&first_tab_pane.0), Some(&None));
        assert_eq!(by_pane.get(&second_tab_pane.0), Some(&None));
    }

    #[test]
    fn detect_tick_keeps_session_brand_when_screen_lacks_name() {
        // Regression: a pane with a resolved agent_session (from the integration
        // hook / disk discovery) must keep its brand — e.g. "claude" — even when
        // the on-screen banner doesn't contain the word "claude" that moment, so
        // classify() falls back to the bare shell name. Otherwise the reported
        // agent identity shown to UI/API consumers flaps to "zsh".
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let focus = app.layout().focus;

        let (reply, _r) = mpsc::channel();
        app.handle_api(&ApiRequest {
            id: "1".into(),
            method: "pane.report_session".into(),
            params: json!({"pane": focus.0.to_string(), "agent": "claude", "session_id": "abc-123"}),
            reply,
        });
        // A fresh shell pane's grid holds no "claude" banner, so the detect tick's
        // classify() falls back to the shell command — the exact trigger.
        app.detect_tick(Instant::now());
        assert_eq!(app.status.get(&focus).unwrap().agent, "claude");
    }

    #[test]
    fn detect_tick_dirties_when_an_idle_non_resumable_agent_appears() {
        let _env = crate::persist::test_env("idle-agent-sidebar-dirty");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let focus = app.layout().focus;
        assert!(
            !crate::agent::is_resumable("aider"),
            "the regression needs an agent whose identity is visible but not persisted"
        );

        app.proc_commands.insert(focus, vec!["aider".into()]);
        let now = Instant::now();
        app.last_detect_at = now - Duration::from_secs(1);
        app.last_proc_at = now;
        app.last_sessions_at = now;
        app.session_dirty = false;

        assert!(
            app.detect_tick(now),
            "an idle identity change adds a sidebar row and must request a frame"
        );
        assert_eq!(app.status.get(&focus).unwrap().agent, "aider");
        assert!(
            !app.session_dirty,
            "a non-resumable identity repaint does not create persistence work"
        );
    }

    #[test]
    fn unchanged_panes_reuse_cached_detection_text() {
        let _env = crate::persist::test_env("detect-generation-cache");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let first = Instant::now();

        // Give the pane a deterministic engine. Its real shell reader keeps its
        // old engine, so stray output between ticks cannot race the extraction
        // counts; only the explicit advance below changes the generation.
        use std::sync::{Arc, Mutex};
        let (response_tx, _response_rx) = std::sync::mpsc::channel();
        app.panes.get_mut(&pane).unwrap().engine = Arc::new(Mutex::new(
            crate::terminal::vt::alacritty::AlacrittyEngine::new(
                80,
                24,
                response_tx,
                crate::config::SCROLLBACK_BYTES_DEFAULT,
            ),
        ));

        app.detect_tick(first);
        let extracted = app.detection_extractions;
        assert!(extracted > 0, "the first tick inspects every pane");

        app.detect_tick(first + Duration::from_millis(200));
        assert_eq!(
            app.detection_extractions, extracted,
            "an unchanged pane does not rebuild title or bottom text"
        );
        assert!(app.detection_skips > 0);

        if let Some(pane) = app.panes.get(&pane) {
            pane.engine.lock().unwrap().advance(b"new output\r\n");
        }
        app.detect_tick(first + Duration::from_millis(400));
        assert_eq!(app.detection_extractions, extracted + 1);
    }

    #[test]
    fn mouse_drag_resizes_pane_and_content_press_still_selects() {
        let _env = crate::persist::test_env("pane-resize-mouse");
        use crate::event::AppEvent;
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.run_cmd(crate::app::keys::Cmd::SplitRight); // two side-by-side panes
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        let area = app.last_pane_area;
        let divs = app.layout().dividers(area);
        assert_eq!(divs.len(), 1, "one vertical divider");
        let line = divs[0].line;
        let leaves = app.layout().leaves();
        let left = leaves[0];
        let width = |app: &App, id| {
            app.layout()
                .panes(area)
                .into_iter()
                .find(|p| p.id == id)
                .unwrap()
                .rect
                .width
        };
        let before = width(&app, left);

        let mouse = |kind, col, row| MouseEvent {
            kind,
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        };
        // Grab the divider and drag it 20 cells left.
        assert!(app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            line,
            area.y + 2,
        ))));
        assert!(app.resize_drag.is_some(), "grabbed the divider");
        let target = line.saturating_sub(20);
        assert!(app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            target,
            area.y + 2,
        ))));
        assert!(app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Up(MouseButton::Left),
            target,
            area.y + 2,
        ))));
        assert!(app.resize_drag.is_none(), "released the drag");
        assert!(
            width(&app, left) < before,
            "left pane narrowed: {before} -> {}",
            width(&app, left)
        );

        // A press deep inside a pane's content still starts a selection (no
        // regression): re-render so content rects reflect the new geometry.
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let right = *app.layout().leaves().last().unwrap();
        let content = app
            .pane_content_rects
            .iter()
            .find(|(id, _)| *id == right)
            .map(|(_, r)| *r)
            .expect("right pane content rect");
        assert!(app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            content.x + 3,
            content.y + 3,
        ))));
        assert!(app.resize_drag.is_none(), "content press is not a resize");
        assert!(app.selection.is_some(), "content press starts a selection");
        assert!(app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            content.x + 7,
            content.y + 3,
        ))));
    }

    #[test]
    fn clicking_another_pane_keeps_the_scrolled_pane_at_its_position() {
        let _env = crate::persist::test_env("scroll-focus-keeps-position");
        use crate::event::AppEvent;
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{
            KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use ratatui::Terminal;
        use std::sync::{Arc, Mutex};

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.run_cmd(crate::app::keys::Cmd::SplitRight);
        let leaves = app.layout().leaves();
        let (left, right) = (leaves[0], leaves[1]);

        // Give the left pane deterministic history. Its real shell reader keeps
        // its old engine, so it cannot race this viewport assertion.
        let (response_tx, _response_rx) = std::sync::mpsc::channel();
        app.panes.get_mut(&left).unwrap().engine = Arc::new(Mutex::new(
            crate::terminal::vt::alacritty::AlacrittyEngine::new(
                60,
                38,
                response_tx,
                crate::config::SCROLLBACK_BYTES_DEFAULT,
            ),
        ));
        if let Some(pane) = app.panes.get(&left) {
            let mut engine = pane.engine.lock().unwrap();
            for i in 0..200 {
                engine.advance(format!("history {i}\r\n").as_bytes());
            }
        }

        app.layout_mut().focus = left;
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let rect = |app: &App, id| {
            app.pane_content_rects
                .iter()
                .find(|(pane, _)| *pane == id)
                .map(|(_, rect)| *rect)
                .unwrap()
        };
        let left_rect = rect(&app, left);
        let right_rect = rect(&app, right);
        let mouse = |kind, rect: Rect| {
            AppEvent::Mouse(MouseEvent {
                kind,
                column: rect.x + 2,
                row: rect.y + 2,
                modifiers: KeyModifiers::NONE,
            })
        };

        assert!(app.handle_event(mouse(MouseEventKind::ScrollUp, left_rect)));
        let stopped_at = app.panes.get(&left).unwrap().scroll_state().0;
        assert!(stopped_at > 0, "the left pane is stopped in its history");
        assert_eq!(app.scroll_pane, Some(left));

        assert!(app.handle_event(mouse(MouseEventKind::Down(MouseButton::Left), right_rect,)));
        assert_eq!(
            app.layout().focus,
            right,
            "the click focuses the right pane"
        );
        assert!(
            app.scroll_pane.is_none(),
            "the old pane no longer owns keyboard scroll mode"
        );
        assert_eq!(
            app.panes.get(&left).unwrap().scroll_state().0,
            stopped_at,
            "focus leaves the left viewport exactly where the user stopped"
        );

        assert!(!app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        ))));
        assert_eq!(app.layout().focus, right);
        assert_eq!(
            app.panes.get(&left).unwrap().scroll_state().0,
            stopped_at,
            "typing in the right pane cannot snap the left pane to live"
        );
    }

    #[test]
    fn dragging_the_left_sidebar_edge_resizes_and_persists() {
        let _env = crate::persist::test_env("sidebar-edge-drag");
        use crate::event::AppEvent;
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        let seam = app
            .left_seam
            .expect("left sidebar is shown, so it has a seam");
        let before = app.sidebars.left.width;

        let mouse = |kind, col, row| MouseEvent {
            kind,
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        };
        // Grab the seam and drag it 6 columns to the right (wider).
        assert!(app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            seam.x,
            seam.y + 3,
        ))));
        assert_eq!(
            app.sidebar_resize,
            Some(Side::Left),
            "grabbed the left sidebar edge"
        );
        assert!(app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            seam.x + 6,
            seam.y + 3,
        ))));
        assert!(app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Up(MouseButton::Left),
            seam.x + 6,
            seam.y + 3,
        ))));
        assert!(app.sidebar_resize.is_none(), "released the drag");
        assert_eq!(
            app.sidebars.left.width,
            before + 6,
            "the left sidebar widened by the drag distance"
        );
        // Released width is persisted for the next launch.
        app.flush_config_for_test(&_rx);
        assert_eq!(
            crate::config::load().sidebars.unwrap().left.width,
            before + 6,
            "the new width was written to config"
        );
    }

    #[test]
    fn sidebar_drag_clamps_and_never_crushes_the_content() {
        let _env = crate::persist::test_env("sidebar-edge-clamp");
        use crate::event::AppEvent;
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let seam = app.left_seam.unwrap();

        let mouse = |kind, col, row| MouseEvent {
            kind,
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            seam.x,
            seam.y + 3,
        )));
        // Drag far past the right edge: width caps at MAX, never eats the content.
        app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            119,
            seam.y + 3,
        )));
        assert!(
            app.sidebars.left.width <= SIDEBAR_WIDTH_MAX,
            "width never exceeds the max ({} > {SIDEBAR_WIDTH_MAX})",
            app.sidebars.left.width
        );
        assert!(
            120 - app.sidebars.left.width >= 24,
            "the content keeps at least 24 columns"
        );
        // Drag hard left: width floors at MIN rather than collapsing to nothing.
        app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            0,
            seam.y + 3,
        )));
        assert_eq!(
            app.sidebars.left.width, SIDEBAR_WIDTH_MIN,
            "a leftward drag floors at the minimum, not zero (closing is the chevron's job)"
        );
    }

    #[test]
    fn a_pane_click_does_not_start_a_sidebar_resize() {
        let _env = crate::persist::test_env("sidebar-edge-nopane");
        use crate::event::AppEvent;
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let pane = app.last_pane_area;

        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: pane.x + 5,
            row: pane.y + 5,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(
            app.sidebar_resize.is_none(),
            "a click inside a pane never grabs the sidebar edge"
        );
    }

    #[test]
    fn pane_content_edge_starts_selection_instead_of_sidebar_resize() {
        let _env = crate::persist::test_env("sidebar-edge-selection");
        use crate::event::AppEvent;
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let pane = app.layout().focus;
        // The live shell reader keeps its original engine, away from this fixture.
        let (response_tx, _response_rx) = std::sync::mpsc::channel();
        app.panes.get_mut(&pane).unwrap().engine = std::sync::Arc::new(std::sync::Mutex::new(
            crate::terminal::vt::alacritty::AlacrittyEngine::new(
                120,
                40,
                response_tx,
                crate::config::SCROLLBACK_BYTES_DEFAULT,
            ),
        ));
        app.panes
            .get(&pane)
            .expect("focused pane exists")
            .engine
            .lock()
            .expect("terminal engine lock")
            .advance(b"\x1b[H\x1b[2Jedge");
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let seam = app.left_seam.expect("visible left sidebar has a seam");
        let content = app
            .pane_content_rects
            .iter()
            .find(|(id, _)| *id == pane)
            .map(|(_, rect)| *rect)
            .expect("focused pane has a content rect");
        assert!(
            content.x > seam.x,
            "the first content column is on the pane side of the rule"
        );

        let mouse = |kind, column| {
            AppEvent::Mouse(MouseEvent {
                kind,
                column,
                row: content.y,
                modifiers: KeyModifiers::NONE,
            })
        };
        app.handle_event(mouse(MouseEventKind::Down(MouseButton::Left), content.x));

        assert!(
            app.sidebar_resize.is_none(),
            "pane content must not begin a sidebar resize"
        );
        assert!(
            app.selection.is_some(),
            "the first content column begins text selection"
        );
        app.handle_event(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            content.x + 3,
        ));
        app.handle_event(mouse(MouseEventKind::Up(MouseButton::Left), content.x + 3));
        assert_eq!(app.pending_clipboard.as_deref(), Some("edge"));
    }

    #[test]
    fn only_the_rendered_sidebar_rules_resize_and_highlight() {
        let _env = crate::persist::test_env("sidebar-exact-resize-rule");
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.move_dock(&DockKind::Agents, Side::Right);
        app.sidebars.right.visible = true;
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        let pane = app.layout().focus;
        let content = app
            .pane_content_rects
            .iter()
            .find(|(id, _)| *id == pane)
            .map(|(_, rect)| *rect)
            .expect("focused pane has a content rect");
        let row = content.y + 1;
        let left = app.left_seam.expect("left rule is rendered");
        let right = app.right_seam.expect("right rule is rendered");
        let cases = [
            (Side::Left, left.x, left.x + 1, content.x),
            (
                Side::Right,
                right.x,
                right.x.saturating_sub(1),
                content.right().saturating_sub(1),
            ),
        ];

        for (side, rule, pane_border, content_edge) in cases {
            app.update_hover_sidebar(rule, row);
            assert_eq!(app.hover_sidebar, Some(side), "{side:?} rule highlights");
            assert!(
                app.begin_sidebar_resize(rule, row),
                "{side:?} rule begins resizing"
            );
            assert_eq!(app.sidebar_resize, Some(side));
            app.end_sidebar_resize();

            for column in [pane_border, content_edge] {
                app.update_hover_sidebar(column, row);
                assert_eq!(
                    app.hover_sidebar, None,
                    "{side:?} pane column {column} does not highlight the sidebar rule"
                );
                assert!(
                    !app.begin_sidebar_resize(column, row),
                    "{side:?} pane column {column} does not begin sidebar resizing"
                );
            }
        }
    }

    #[test]
    fn mouse_tracking_owns_drags_but_right_click_opens_the_pane_menu() {
        // A pane app that requested mouse tracking (a TUI agent) receives
        // clicks and drags — e.g. clicking a collapsed tool result expands it —
        // instead of luvus starting a text selection. Shift restores luvus
        // selection. A right-click always opens the Luvus pane menu: most
        // agents do nothing with it, so forwarding it would hide the menu.
        let _env = crate::persist::test_env("mouse-forward");
        use crate::event::AppEvent;
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let id = app.layout().focus;
        let (input_tx, input_rx) = std::sync::mpsc::channel();
        app.panes
            .get_mut(&id)
            .unwrap()
            .replace_input_sender_for_test(input_tx);
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let content = app
            .pane_content_rects
            .iter()
            .find(|(pid, _)| *pid == id)
            .map(|(_, r)| *r)
            .expect("pane content rect");

        // The app turns on button-event + SGR mouse tracking.
        app.panes
            .get(&id)
            .unwrap()
            .engine
            .lock()
            .unwrap()
            .advance(b"\x1b[?1002h\x1b[?1006h");

        let mouse = |kind, col, row, mods| MouseEvent {
            kind,
            column: col,
            row,
            modifiers: mods,
        };
        // Press inside the content: forwarded (grab held), no selection begun.
        app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            content.x + 4,
            content.y + 2,
            KeyModifiers::NONE,
        )));
        let g = app.mouse_grab.expect("press grabbed for the app");
        assert_eq!(g.pane, id);
        assert_eq!(g.button, MouseButton::Left);
        assert_eq!(g.btn, 0);
        assert!(g.drag, "1002: drag tracking cached at press");
        assert!(g.sgr, "1006: SGR encoding cached at press");
        assert!(app.selection.is_none(), "no selection while forwarding");

        // A second button cannot replace or release the active left grab. The
        // child must still receive the matching left release below.
        app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Down(MouseButton::Right),
            content.x + 5,
            content.y + 2,
            KeyModifiers::NONE,
        )));
        app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Up(MouseButton::Right),
            content.x + 5,
            content.y + 2,
            KeyModifiers::NONE,
        )));
        let g = app.mouse_grab.expect("secondary button preserves the grab");
        assert_eq!(g.button, MouseButton::Left);
        assert!(app.pane_menu.is_none());

        // Drag + release route to the app and close out the grab.
        app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Drag(MouseButton::Left),
            content.x + 6,
            content.y + 2,
            KeyModifiers::NONE,
        )));
        assert!(app.selection.is_none());
        app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Up(MouseButton::Left),
            content.x + 6,
            content.y + 2,
            KeyModifiers::NONE,
        )));
        assert!(app.mouse_grab.is_none(), "release ends the grab");

        let recv_bytes = || match input_rx.try_recv().unwrap() {
            crate::terminal::pty::InputAction::Bytes(bytes) => bytes,
            crate::terminal::pty::InputAction::Submit { .. } => {
                panic!("mouse input must use raw bytes")
            }
        };
        assert_eq!(recv_bytes(), b"\x1b[<0;5;3M");
        assert_eq!(recv_bytes(), b"\x1b[<32;7;3M");
        assert_eq!(recv_bytes(), b"\x1b[<0;7;3m");

        // A plain right-click inside the mouse-aware app opens the Luvus pane
        // menu and never reaches the app (#464).
        app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Down(MouseButton::Right),
            content.x + 4,
            content.y + 2,
            KeyModifiers::NONE,
        )));
        assert!(app.pane_menu.is_some(), "right-click opens the pane menu");
        assert!(app.mouse_grab.is_none(), "no gesture is forwarded");
        app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Up(MouseButton::Right),
            content.x + 4,
            content.y + 2,
            KeyModifiers::NONE,
        )));
        assert!(input_rx.try_recv().is_err(), "the app receives nothing");
        app.pane_menu = None;

        // Shift+click bypasses forwarding: luvus's own selection begins.
        app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            content.x + 4,
            content.y + 2,
            KeyModifiers::SHIFT,
        )));
        assert!(app.mouse_grab.is_none());
        assert!(app.selection.is_some(), "shift+drag still selects text");

        // With tracking off, a plain click selects as before.
        app.selection = None;
        app.panes
            .get(&id)
            .unwrap()
            .engine
            .lock()
            .unwrap()
            .advance(b"\x1b[?1002l");
        app.handle_event(AppEvent::Mouse(mouse(
            MouseEventKind::Down(MouseButton::Left),
            content.x + 4,
            content.y + 2,
            KeyModifiers::NONE,
        )));
        assert!(app.mouse_grab.is_none());
        assert!(app.selection.is_some(), "no tracking → selection as before");
    }

    /// Tapping a split pane's ⤢ button zooms it to fullscreen, and tapping again
    /// restores the split — the touch-reachable equivalent of `Ctrl+Space z`
    /// (docs/18), so a phone with no keyboard can still expand a pane.
    #[test]
    fn tapping_the_zoom_button_toggles_fullscreen() {
        let _env = crate::persist::test_env("pane-zoom-tap");
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.run_cmd(crate::app::keys::Cmd::SplitRight); // two side-by-side panes
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert_eq!(app.layout().len(), 2);
        assert!(!app.zoomed);

        // The focused pane shows a zoom button (the split panes are wide enough).
        let z = app.pane_zoom_rect.expect("focused pane has a ⤢ button");
        let tap = |app: &mut App, r: Rect| {
            app.handle_event(crate::event::AppEvent::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: r.x + 1,
                row: r.y,
                modifiers: KeyModifiers::NONE,
            }));
        };
        tap(&mut app, z);
        assert!(app.zoomed, "tapping ⤢ zoomed the pane");

        // Zoomed: only one pane renders, and its button now restores the split.
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let z2 = app
            .pane_zoom_rect
            .expect("the zoomed pane keeps its button");
        tap(&mut app, z2);
        assert!(!app.zoomed, "tapping again restored the split");
    }

    /// The divider grab band must not reach into a pane's content.
    ///
    /// `RESIZE_GRAB_TOL` is ±2 cells so the seam is comfortable to hit, but the
    /// gap between panes is a single column — so the band used to overlap ~2
    /// columns of each neighbour's terminal content. Because `begin_resize` runs
    /// *before* selection and mouse-forwarding, a click a couple of cells from
    /// the seam started a divider drag instead of reaching the pane: it stole
    /// text selections and clicks meant for the agent underneath.
    #[test]
    fn resize_grab_zone_does_not_reach_into_pane_content() {
        let _env = crate::persist::test_env("resize-grab-content");
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.run_cmd(crate::app::keys::Cmd::SplitRight); // two side-by-side panes
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert_eq!(app.layout().len(), 2);

        // Every cell that belongs to a pane's content must be the pane's, even
        // the columns hugging the seam that the ±2 tolerance used to swallow.
        let rects: Vec<Rect> = app.pane_content_rects.iter().map(|(_, r)| *r).collect();
        assert_eq!(rects.len(), 2, "two content rects after the split");
        for rc in &rects {
            let mid = rc.y + rc.height / 2;
            for x in [rc.x, rc.right().saturating_sub(1)] {
                assert!(
                    !app.begin_resize(x, mid),
                    "clicking pane content at ({x},{mid}) must not grab a divider"
                );
                assert!(app.resize_drag.is_none());
                app.end_resize();
            }
        }

        // The seam itself is still grabbable: the gap/border column between the
        // two content rects belongs to no pane.
        let left = rects.iter().min_by_key(|r| r.x).unwrap();
        let right = rects.iter().max_by_key(|r| r.x).unwrap();
        let seam = (left.right() + right.x) / 2;
        let mid = left.y + left.height / 2;
        assert!(
            app.begin_resize(seam, mid),
            "the seam at ({seam},{mid}) still grabs the divider"
        );
        assert!(app.resize_drag.is_some(), "a drag started from the seam");
        app.end_resize();
    }

    #[test]
    fn resize_yields_to_pane_close_button() {
        let _env = crate::persist::test_env("resize-close-x");
        use crate::event::AppEvent;
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.run_cmd(crate::app::keys::Cmd::SplitDown); // two stacked panes; focus = bottom
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert_eq!(app.layout().len(), 2);

        // The focused (bottom) pane's close ✕ sits on the top border — which is
        // the horizontal divider. Clicking it must close the pane, not resize.
        let x = app
            .pane_close_rect
            .expect("focused pane has a close button");
        let down = AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x.x + 1,
            row: x.y,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_event(down);
        assert!(app.resize_drag.is_none(), "✕ click did not grab a divider");
        assert_eq!(app.layout().len(), 1, "✕ click closed the pane");
    }

    /// On a stacked split the horizontal divider lands on the lower pane's top
    /// border — the very row that holds its title, ⤢ zoom, and ✕ close. A resize
    /// grab must yield to all of that chrome (not just ✕), or those controls are
    /// unclickable; the non-chrome part of the seam must still grab the divider.
    #[test]
    fn resize_yields_to_pane_title_and_zoom_but_still_grabs_the_seam() {
        let _env = crate::persist::test_env("resize-title-zoom");
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.run_cmd(crate::app::keys::Cmd::SplitDown); // two stacked panes; focus = bottom
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert_eq!(app.layout().len(), 2);

        // The focused (bottom) pane's chrome all sits on its top border = the
        // divider row. Every piece must yield to the click, not grab a resize.
        let zoom = app
            .pane_zoom_rect
            .expect("focused pane has a ⤢ zoom button");
        let (_, title) = *app
            .pane_title_rects
            .iter()
            .max_by_key(|(_, rc)| rc.y) // the lower pane's title
            .expect("the lower pane has a title strip");
        for (name, rc) in [("zoom", zoom), ("title", title)] {
            assert!(
                !app.begin_resize(rc.x + 1, rc.y),
                "clicking the {name} must not grab the divider"
            );
            assert!(app.resize_drag.is_none(), "{name}: no resize started");
            app.end_resize();
        }

        // The bare middle of the same border row (between the title and the
        // buttons) is not chrome, so it still grabs the divider to resize.
        let divider_row = zoom.y;
        let bare = 60u16; // mid-width: past the title, before the right-edge buttons
        assert!(
            !app.on_pane_chrome(bare, divider_row),
            "the chosen seam cell is genuinely not chrome"
        );
        assert!(
            app.begin_resize(bare, divider_row),
            "the non-chrome seam at ({bare},{divider_row}) still grabs the divider"
        );
        assert!(app.resize_drag.is_some(), "a drag started from the seam");
        app.end_resize();
    }

    /// End-to-end through the real mouse pipeline (`handle_event`), the user's
    /// exact report: on a stacked split, clicking the bottom pane's title focuses
    /// it, clicking its ⤢ zoom toggles zoom, and clicking its content focuses it.
    /// None of them get eaten by a divider resize.
    #[test]
    fn stacked_bottom_pane_title_zoom_and_body_are_all_clickable() {
        let _env = crate::persist::test_env("stacked-clickable");
        use crate::event::AppEvent;
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let top = app.layout().focus;
        app.run_cmd(crate::app::keys::Cmd::SplitDown); // bottom pane, now focused
        let bottom = app.layout().focus;
        assert_ne!(top, bottom);
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let render = |app: &mut App, term: &mut Terminal<TestBackend>| {
            term.draw(|f| crate::ui::render(f, app)).unwrap();
        };
        let click = |app: &mut App, x: u16, y: u16| {
            app.handle_event(AppEvent::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            }));
        };
        render(&mut app, &mut term);

        // 1. The ⤢ zoom button on the bottom pane's top border toggles zoom.
        let zoom = app.pane_zoom_rect.expect("bottom pane has a ⤢ button");
        click(&mut app, zoom.x + 1, zoom.y);
        assert!(app.zoomed, "clicking ⤢ zoomed the split");
        assert!(app.resize_drag.is_none(), "⤢ did not start a resize");
        app.zoomed = false;
        render(&mut app, &mut term);

        // 2. The title strip focuses its pane without opening an overlay.
        let (_, title) = *app
            .pane_title_rects
            .iter()
            .max_by_key(|(_, rc)| rc.y)
            .expect("bottom pane has a title strip");
        app.layout_mut().focus = top;
        click(&mut app, title.x + 1, title.y);
        assert_eq!(app.layout().focus, bottom, "title click focused its pane");
        assert!(app.cmd_inspect.is_none(), "title click opened no overlay");
        assert!(app.resize_drag.is_none(), "title did not start a resize");
        render(&mut app, &mut term);

        // 3. Focus the top pane, then a click in the bottom pane's *body* focuses
        //    it back — the pane is clickable, not blocked by the divider band.
        app.layout_mut().focus = top;
        let body = app
            .pane_content_rects
            .iter()
            .find(|(id, _)| *id == bottom)
            .map(|(_, r)| *r)
            .expect("bottom pane has a content rect");
        // A cell near the top of the body, inside the ±2 divider band — the case
        // most likely to be wrongly swallowed.
        click(&mut app, body.x + 2, body.y);
        assert_eq!(
            app.layout().focus,
            bottom,
            "a click in the bottom pane body focused it"
        );
        assert!(
            app.resize_drag.is_none(),
            "body click did not start a resize"
        );
    }

    /// A node that can't be opened must say so. `create_workspace_at` used to
    /// swallow a failed shell spawn: it returned normally, `active_ws` still
    /// pointed at the previously focused node, and the user was left looking at
    /// the *wrong folder* with no error anywhere.
    ///
    /// An unresolvable shell is the failure that actually reaches this branch,
    /// and it is the plausible Windows one: `resolve_shell` tries `pwsh.exe`,
    /// then `powershell.exe`, then `%COMSPEC%`, and a bad `config.shell` or
    /// `LUVUS_SHELL` defeats all three. (A *missing directory*, by contrast,
    /// still spawns — the child only fails once it execs — so it is deliberately
    /// not what this asserts on.)
    #[test]
    fn failing_to_open_a_node_is_reported_not_swallowed() {
        let _env = crate::persist::test_env("ws-open-failure");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).expect("spawn pane");
        let before = app.workspaces.len();
        let active_before = app.active_ws;

        app.config.shell = "luvus-not-a-real-shell-4b1c9f".to_string();
        assert!(
            !app.create_workspace_at(std::env::temp_dir()),
            "opening a node whose shell cannot start must report failure"
        );
        assert_eq!(app.workspaces.len(), before, "no half-built node is added");
        assert_eq!(app.active_ws, active_before, "focus must not move");
        // The UHP must not answer with the *previously* active node, which
        // read as success to `luvus` itself and to any scripting agent.
        let (reply, _r) = std::sync::mpsc::channel();
        let resp = app.handle_api(&crate::ipc::api::ApiRequest {
            id: "1".into(),
            method: "workspace.open".into(),
            params: serde_json::json!({ "path": std::env::temp_dir().display().to_string() }),
            reply,
        });
        let res: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(
            res.pointer("/error/code").and_then(|v| v.as_str()),
            Some("spawn_failed"),
            "a failed open is an API error, not a fake success: {res}"
        );

        assert!(
            app.toast
                .as_ref()
                .is_some_and(|(t, _)| t.contains("couldn't open")),
            "the user is told, rather than silently shown the previous folder"
        );
    }

    /// docs/43 WIN-6: `workspace.open` matched nodes with raw `PathBuf` equality,
    /// so a different *spelling* of an open folder added a duplicate node instead
    /// of focusing it.
    ///
    /// The spelling used here is the `\\?\` verbatim prefix, because it is the
    /// one that discriminates on *every* platform: `Path`'s own `==` already
    /// normalizes trailing separators, and case-folding is Windows-only (both
    /// are covered directly in `platform`'s tests). Without `same_path` this
    /// test sees two nodes.
    #[test]
    fn opening_an_already_open_node_focuses_it_instead_of_duplicating() {
        let _env = crate::persist::test_env("ws-open-dedupe");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).expect("spawn pane");

        let dir = std::env::temp_dir().join("luvus-dedupe-4b1c9f");
        std::fs::create_dir_all(&dir).expect("temp dir");
        assert!(app.create_workspace_at(dir.clone()), "first open succeeds");
        let count = app.workspaces.len();
        let opened = app.active_ws;

        // The same folder as `canonicalize` would hand it back on Windows.
        let spelled = format!(r"\\?\{}", dir.display());
        let (reply, _r) = std::sync::mpsc::channel();
        let resp = app.handle_api(&crate::ipc::api::ApiRequest {
            id: "1".into(),
            method: "workspace.open".into(),
            params: serde_json::json!({ "path": spelled }),
            reply,
        });
        let res: serde_json::Value = serde_json::from_str(&resp).unwrap();

        assert!(
            res.get("error").is_none(),
            "re-opening an open node is not an error: {res}"
        );
        assert_eq!(
            app.workspaces.len(),
            count,
            "the existing node is focused, not duplicated"
        );
        assert_eq!(app.active_ws, opened, "focus lands on the existing node");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Selecting a workspace without tabs used to make the next frame index an
    /// empty tab list and panic. Clicks, cycling and the API now skip it.
    #[test]
    fn workspace_without_tabs_cannot_be_selected() {
        let _env = crate::persist::test_env("workspace-without-tabs");
        use crate::event::AppEvent;
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        assert!(app.create_workspace_at(std::env::temp_dir()));
        app.workspaces.push(Workspace {
            id: crate::ids::public_id("workspace"),
            name: "empty".into(),
            cwd: std::env::current_dir().unwrap().join("src"),
            branch: None,
            git_ahead_behind: None,
            pinned: false,
            worktree: None,
            tabs: vec![],
            active_tab: 0,
        });
        let empty = app.workspaces.len() - 1;
        app.active_ws = 0;

        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let row = app
            .ws_rects
            .iter()
            .find(|(index, _)| *index == empty)
            .map(|(_, rect)| *rect)
            .expect("the empty workspace row is visible");
        app.sidebar_focus = Some(SidebarListFocus::Workspaces);
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: row.x + 1,
            row: row.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.active_ws, 0, "clicking the empty row keeps focus");
        assert_eq!(
            app.sidebar_focus,
            Some(SidebarListFocus::Workspaces),
            "the ignored click leaves keyboard focus in the sidebar"
        );
        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();

        app.active_ws = 1;
        app.cycle_workspace(1);
        assert_eq!(app.active_ws, 0, "next workspace skips the empty one");
        app.cycle_workspace(-1);
        assert_eq!(app.active_ws, 1, "previous workspace skips the empty one");

        let id = app.workspaces[empty].id.clone();
        let err = app
            .dispatch("workspace.focus", &serde_json::json!({"workspace_id": id}))
            .unwrap_err();
        assert_eq!(
            err.0, "invalid_request",
            "workspace.focus reports the empty one"
        );
        assert_eq!(app.active_ws, 1, "workspace.focus leaves focus unchanged");

        let cwd = app.workspaces[empty].cwd.clone();
        let err = app
            .dispatch("workspace.open", &serde_json::json!({"path": cwd}))
            .unwrap_err();
        assert_eq!(
            err.0, "invalid_request",
            "workspace.open reports the empty one"
        );
        assert_eq!(app.active_ws, 1, "workspace.open leaves focus unchanged");
        // The automatic attach-open does not focus, so it still succeeds.
        let reply = app
            .dispatch(
                "workspace.open",
                &serde_json::json!({"path": cwd, "focus": false}),
            )
            .unwrap();
        assert_eq!(reply["workspace"], "1");
        assert_eq!(
            app.workspaces.iter().filter(|ws| ws.cwd == cwd).count(),
            1,
            "no duplicate workspace"
        );
        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
    }

    /// The reported bug: a relocated WORKSPACES dock's rows opened files instead
    /// of switching workspace. Root cause — the FILES dock's hit geometry
    /// (`file_tree_rects`/`files_area`) was the one dock geometry *not* zeroed at
    /// the top of a frame, so when the FILES dock isn't drawn its stale row rects
    /// linger and, since a left click tests `file_tree_rects` before `ws_rects`,
    /// swallow clicks meant for a WORKSPACES row sitting in the same cells.
    #[test]
    fn stale_files_rects_do_not_swallow_workspace_clicks() {
        let _env = crate::persist::test_env("ws-dock-stale-files");
        use crate::event::AppEvent;
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::layout::Rect;
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        // A second workspace so there is another row to switch to.
        app.create_workspace_at(std::env::temp_dir());
        assert!(
            app.workspaces.len() >= 2,
            "two workspaces to switch between"
        );

        // Simulate stale FILES geometry left from a frame where the dock *was*
        // drawn (the FILES dock is not in the default sidebars, so it won't draw
        // now). Cover the whole screen so it would otherwise eat every click.
        app.file_tree_rects = vec![(0, Rect::new(0, 0, 120, 40))];
        app.files_area = Rect::new(0, 0, 120, 40);

        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        // The fix zeroes the FILES geometry because the dock wasn't drawn.
        assert!(
            app.file_tree_rects.is_empty(),
            "stale FILES row rects were cleared"
        );
        assert_eq!(app.files_area, Rect::ZERO, "stale FILES area was cleared");

        // So clicking a WORKSPACES row now switches to it instead of opening a file.
        assert!(
            !app.ws_rects.is_empty(),
            "the WORKSPACES dock drew its rows"
        );
        let (target, rect) = app
            .ws_rects
            .iter()
            .find(|(i, _)| *i != app.active_ws)
            .map(|(i, r)| (*i, *r))
            .expect("a different workspace row to click");
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 1,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(
            app.active_ws, target,
            "the workspace-row click switched workspace (did not open a file)"
        );
    }

    #[test]
    fn clicking_workspace_branch_text_focuses_workspace_without_opening_git() {
        let _env = crate::persist::test_env("workspace-branch-display-only");
        use crate::event::AppEvent;
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.workspaces[0].name = "target".into();
        app.workspaces[0].branch = Some("feat/branch".into());
        assert!(app.create_workspace_at(std::env::current_dir().unwrap().join("src")));
        assert_ne!(app.active_ws, 0, "the second workspace starts focused");

        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let row = app
            .ws_rects
            .iter()
            .find(|(index, _)| *index == 0)
            .map(|(_, rect)| *rect)
            .expect("the target workspace row is visible");
        let branch_column = row.x + 6 + crate::ui::display_width("target") as u16;

        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: branch_column,
            row: row.y,
            modifiers: KeyModifiers::NONE,
        }));

        assert_eq!(app.active_ws, 0, "the row focuses the target workspace");
        assert_eq!(app.workspaces[0].tabs.len(), 1, "no Git tab was created");
        assert!(
            !app.workspaces[0].tabs[0].is_git(),
            "the existing terminal tab stays active"
        );
    }

    /// Stability guard for the whole dock system (docs/29): whatever a dock — a
    /// built-in *or* a user module dock — leaves in the app's click geometry, one
    /// frame where that dock isn't drawn (its sidebar hidden) must zero it, so no
    /// stale rect can fire under a widened pane area or a relocated dock. This is
    /// Weights are only trusted when they still describe the mounted docks.
    /// A dock added or removed since, or a zero that would collapse one to
    /// nothing, falls back to an even split rather than to a broken sidebar.
    #[test]
    fn stale_or_degenerate_dock_weights_fall_back_to_an_even_split() {
        let mut side = SideState {
            visible: true,
            width: 30,
            docks: vec![DockKind::Workspaces, DockKind::Agents],
            weights: vec![3, 1],
        };
        assert_eq!(side.dock_weights(), vec![3, 1], "a matching set is used");

        side.docks.push(DockKind::Files);
        assert_eq!(
            side.dock_weights(),
            vec![1, 1, 1],
            "a dock was mounted since; the stale pair is discarded"
        );

        side.weights = vec![1, 0, 1];
        assert_eq!(
            side.dock_weights(),
            vec![1, 1, 1],
            "a zero would collapse a dock to nothing"
        );
    }

    /// Removing a dock drops the weight at the same index; a config round-trip
    /// keeps that identity mapping instead of truncating positionally.
    #[test]
    fn removing_a_dock_keeps_sibling_weights_and_round_trips() {
        let mut side = SideState {
            visible: true,
            width: 30,
            docks: vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files],
            weights: vec![5, 3, 2],
        };
        side.remove_dock(&DockKind::Agents);
        assert_eq!(
            side.docks,
            vec![DockKind::Workspaces, DockKind::Files],
            "the middle dock is gone"
        );
        assert_eq!(side.weights, vec![5, 2], "its neighbours keep their shares");

        let loaded = SideState::from_config(&side.to_config());
        assert_eq!(loaded.docks, side.docks);
        assert_eq!(loaded.weights, side.weights);
    }

    /// A persisted weight list of the wrong length is discarded, not truncated
    /// onto whichever docks happen to remain.
    #[test]
    fn from_config_discards_a_weight_list_of_the_wrong_length() {
        let cfg = crate::config::SideConfig {
            visible: true,
            width: 30,
            docks: vec!["workspaces".into(), "agents".into()],
            dock_weights: vec![5, 3, 2],
        };
        let side = SideState::from_config(&cfg);
        assert!(
            side.weights.is_empty(),
            "stale weights are not kept: {:?}",
            side.weights
        );
        assert_eq!(
            side.dock_weights(),
            vec![1, 1],
            "the even-split fallback applies"
        );
    }

    /// A newly mounted dock on a weighted side gets the rounded average of the
    /// existing shares, not a leftover sliver.
    #[test]
    fn mounting_a_dock_appends_the_rounded_average_weight() {
        let mut side = SideState {
            visible: true,
            width: 30,
            docks: vec![DockKind::Workspaces, DockKind::Agents],
            weights: vec![5, 3],
        };
        side.push_dock(DockKind::Files);
        assert_eq!(
            side.docks,
            vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files]
        );
        assert_eq!(
            side.weights,
            vec![5, 3, 4],
            "the new dock gets round((5+3)/2) = 4"
        );
    }

    /// Moving a dock to the other side keeps the source weights aligned with
    /// the docks that stayed, and the destination receives the dock without
    /// inheriting a positional leftover.
    #[test]
    fn move_dock_keeps_remaining_weights_aligned_on_both_sides() {
        let _env = crate::persist::test_env("dock-move-weights");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files];
        app.sidebars.left.weights = vec![5, 3, 2];
        app.sidebars.right.docks = Vec::new();
        app.sidebars.right.weights = Vec::new();

        assert!(app.move_dock(&DockKind::Agents, Side::Right));
        assert_eq!(
            app.sidebars.left.docks,
            vec![DockKind::Workspaces, DockKind::Files]
        );
        assert_eq!(
            app.sidebars.left.weights,
            vec![5, 2],
            "source keeps the weights of the docks that stayed"
        );
        assert_eq!(app.sidebars.right.docks, vec![DockKind::Agents]);
        assert!(
            app.sidebars.right.weights.is_empty(),
            "empty destination stays on the even-split fallback: {:?}",
            app.sidebars.right.weights
        );
        assert_eq!(app.sidebars.right.dock_weights(), vec![1]);
    }

    /// Moving a dock onto the side it already occupies is the documented
    /// no-op: its position in the stack and its share must both survive.
    #[test]
    fn move_dock_onto_its_own_side_keeps_order_and_weights() {
        let _env = crate::persist::test_env("dock-move-same-side");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files];
        app.sidebars.left.weights = vec![5, 3, 2];

        assert!(app.move_dock(&DockKind::Agents, Side::Left));
        assert_eq!(
            app.sidebars.left.docks,
            vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files],
            "the dock stays where it was, not at the bottom"
        );
        assert_eq!(
            app.sidebars.left.weights,
            vec![5, 3, 2],
            "its share is untouched"
        );
    }

    /// Dragging a divider moves the boundary between the two docks it separates
    /// and leaves the rest of the sidebar alone. Neither side can be squeezed
    /// past `MIN_DOCK_HEIGHT`, so a dock can always be grabbed back.
    #[test]
    fn dragging_a_dock_divider_trades_rows_between_its_pair_only() {
        let _env = crate::persist::test_env("dock-divider-drag");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 40, tx).unwrap();

        app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents];
        app.sidebars.left.weights = Vec::new();
        // Stand in for a frame: a 30-row sidebar whose chrome and blank row sit
        // above the dock body. The pair owns 27 rows (chrome plus the divider
        // itself take the rest); the rule sits at row 15.
        app.left_seam = Some(Rect::new(29, 0, 1, 30));
        app.dock_dividers = vec![(Side::Left, 0, 15)];

        app.dock_resize = Some((Side::Left, 0));
        app.update_dock_resize(10, 22);
        let weights = app.sidebars.left.weights.clone();
        assert_eq!(weights.len(), 2);
        assert!(
            weights[0] > weights[1],
            "dragging down grows the upper dock: {weights:?}"
        );
        assert_eq!(
            weights[0] + weights[1],
            30 - crate::ui::SIDEBAR_CHROME_ROWS - 1,
            "the pair's combined rows are conserved"
        );

        // Far past the top: the upper dock stops at the floor instead of vanishing.
        app.update_dock_resize(10, 0);
        assert_eq!(
            app.sidebars.left.weights[0], MIN_DOCK_HEIGHT,
            "the upper dock keeps its floor"
        );
        // ...and the other one never falls under it either.
        assert!(
            app.sidebars.left.weights[1] >= MIN_DOCK_HEIGHT,
            "the lower dock keeps its floor too: {:?}",
            app.sidebars.left.weights
        );
    }

    /// A pair with fewer rows than two floors cannot be split without pushing
    /// one dock under the minimum, so the drag must decline rather than
    /// produce a dock the user can no longer grab.
    #[test]
    fn a_pair_too_small_for_two_floors_refuses_the_drag() {
        let _env = crate::persist::test_env("dock-divider-too-small");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 40, tx).unwrap();

        app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents];
        app.sidebars.left.weights = Vec::new();
        // Five rows for two docks: 2 * MIN_DOCK_HEIGHT would need six.
        app.left_seam = Some(Rect::new(29, 0, 1, 5));
        app.dock_dividers = vec![(Side::Left, 0, 2)];

        app.dock_resize = Some((Side::Left, 0));
        app.update_dock_resize(10, 4);
        assert!(
            app.sidebars.left.weights.is_empty(),
            "no split was written: {:?}",
            app.sidebars.left.weights
        );
    }

    /// Dragging a rendered divider by exactly one row must move that published
    /// rule by one row, not jump, and must conserve the pair's combined height.
    /// Fails while `dock_heights` measures from the seam origin (chrome rows
    /// inflate the first dock) and passes once it starts at the dock body.
    #[test]
    fn dragging_a_rendered_dock_divider_by_one_row_moves_it_exactly_one_row() {
        let _env = crate::persist::test_env("dock-divider-one-row");
        use ratatui::{backend::TestBackend, Terminal};

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 40, tx).unwrap();
        app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents];
        app.sidebars.left.visible = true;
        app.sidebars.left.weights = Vec::new();

        let mut term = Terminal::new(TestBackend::new(80, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        let dy = app
            .dock_dividers
            .iter()
            .find(|(side, _, _)| *side == Side::Left)
            .map(|(_, _, y)| *y)
            .expect("two stacked docks publish a left divider");
        let col = app
            .left_seam
            .expect("left sidebar is shown")
            .x
            .saturating_sub(1);
        let sum_before: u16 = app.dock_heights(Side::Left).iter().sum();
        assert!(
            sum_before > 0,
            "rendered docks have a measurable pair: {:?}",
            app.dock_heights(Side::Left)
        );

        assert!(
            app.begin_dock_resize(col, dy),
            "the published divider is a hit target"
        );
        app.update_dock_resize(col, dy + 1);
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let down = app
            .dock_dividers
            .iter()
            .find(|(side, _, _)| *side == Side::Left)
            .map(|(_, _, y)| *y)
            .expect("divider still published after a one-row drag down");
        assert_eq!(down, dy + 1, "the rule moved down by exactly one row");
        assert_eq!(
            app.dock_heights(Side::Left).iter().sum::<u16>(),
            sum_before,
            "the pair's combined rows are conserved after dragging down"
        );

        app.sidebars.left.weights = Vec::new();
        app.end_dock_resize();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let reset = app
            .dock_dividers
            .iter()
            .find(|(side, _, _)| *side == Side::Left)
            .map(|(_, _, y)| *y)
            .expect("even split republishes a divider");
        assert_eq!(reset, dy, "clearing weights restores the original split");

        assert!(app.begin_dock_resize(col, dy));
        app.update_dock_resize(col, dy - 1);
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let up = app
            .dock_dividers
            .iter()
            .find(|(side, _, _)| *side == Side::Left)
            .map(|(_, _, y)| *y)
            .expect("divider still published after a one-row drag up");
        assert_eq!(up, dy - 1, "the rule moved up by exactly one row");
        assert_eq!(
            app.dock_heights(Side::Left).iter().sum::<u16>(),
            sum_before,
            "the pair's combined rows are conserved after dragging up"
        );
    }

    /// Three stacked docks: dragging one divider must not resize the dock that
    /// is not in the pair, the divider must follow the cursor by one row, and
    /// a second render must not drift. Covers both dividers.
    #[test]
    fn dragging_one_of_three_dock_dividers_leaves_the_untouched_dock_still() {
        let _env = crate::persist::test_env("dock-divider-three");
        use ratatui::{backend::TestBackend, Terminal};

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 40, tx).unwrap();
        app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files];
        app.sidebars.left.visible = true;
        app.sidebars.left.weights = Vec::new();

        let mut term = Terminal::new(TestBackend::new(80, 40)).unwrap();
        let col = {
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
            app.left_seam
                .expect("left sidebar is shown")
                .x
                .saturating_sub(1)
        };

        for index in 0..2 {
            app.sidebars.left.weights = Vec::new();
            app.end_dock_resize();
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

            let before = app.dock_heights(Side::Left);
            assert_eq!(before.len(), 3, "three docks after even split: {before:?}");
            let dy = app
                .dock_dividers
                .iter()
                .find(|(side, i, _)| *side == Side::Left && *i == index)
                .map(|(_, _, y)| *y)
                .unwrap_or_else(|| panic!("divider {index} is published"));
            let untouched = if index == 0 { 2 } else { 0 };

            assert!(
                app.begin_dock_resize(col, dy),
                "divider {index} is a hit target"
            );
            app.update_dock_resize(col, dy + 1);
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

            let after = app.dock_heights(Side::Left);
            assert_eq!(
                after[untouched], before[untouched],
                "divider {index}: dock {untouched} is not in the pair: before={before:?} after={after:?}"
            );
            assert_eq!(
                after[index].saturating_add(after[index + 1]),
                before[index].saturating_add(before[index + 1]),
                "divider {index}: the pair's rows are conserved: before={before:?} after={after:?}"
            );
            let moved = app
                .dock_dividers
                .iter()
                .find(|(side, i, _)| *side == Side::Left && *i == index)
                .map(|(_, _, y)| *y)
                .unwrap_or_else(|| panic!("divider {index} still published after the drag"));
            assert_eq!(
                moved,
                dy + 1,
                "divider {index} followed the cursor by exactly one row"
            );

            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
            let again = app.dock_heights(Side::Left);
            assert_eq!(
                again, after,
                "divider {index}: a second render must not drift: {after:?} -> {again:?}"
            );
            let still = app
                .dock_dividers
                .iter()
                .find(|(side, i, _)| *side == Side::Left && *i == index)
                .map(|(_, _, y)| *y)
                .unwrap_or_else(|| panic!("divider {index} still published after a second render"));
            assert_eq!(
                still, moved,
                "divider {index} must not walk on a second render"
            );
        }
    }

    /// the invariant the WORKSPACES-vs-FILES bug violated; it now covers every
    /// dock geometry field at once, so a future dock can't reintroduce it.
    #[test]
    fn hidden_sidebar_zeroes_all_dock_geometry_including_module_docks() {
        let _env = crate::persist::test_env("dock-geometry-reset");
        use ratatui::backend::TestBackend;
        use ratatui::layout::Rect;
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();

        // Seed every dock's hit geometry with stale rects, as if each had drawn.
        let junk = Rect::new(0, 0, 40, 40);
        app.workspaces_area = junk;
        app.agents_area = junk;
        app.files_area = junk;
        app.file_tree_rects = vec![(0, junk)];
        app.agents_filter_rects = vec![(true, junk)];
        app.agents_elsewhere_rect = Some((app.layout().focus, junk));
        app.module_dock_rects = vec![("example.buzz".into(), 0, junk)]; // a user module dock

        // Hide both sidebars so no dock draws this frame — the worst stale case.
        app.sidebars.left.visible = false;
        app.sidebars.right.visible = false;

        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        assert_eq!(app.workspaces_area, Rect::ZERO, "WORKSPACES area cleared");
        assert_eq!(app.agents_area, Rect::ZERO, "AGENTS area cleared");
        assert_eq!(app.files_area, Rect::ZERO, "FILES area cleared");
        assert!(app.file_tree_rects.is_empty(), "FILES row rects cleared");
        assert!(app.agents_filter_rects.is_empty(), "AGENTS filter cleared");
        assert!(
            app.agents_elsewhere_rect.is_none(),
            "AGENTS overflow line cleared"
        );
        assert!(
            app.module_dock_rects.is_empty(),
            "user module dock rects cleared — a stale module dock can't fire"
        );
    }

    #[test]
    fn transpose_menu_preserves_focus_and_ignores_closed_target() {
        let _env = crate::persist::test_env("transpose-menu");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let pane = app.layout().focus;
        app.open_pane_menu(pane, 1, 1);
        assert!(!app.pane_menu_items().contains(&PaneMenuItem::Transpose));
        app.split(Axis::Col);
        let focus = app.layout().focus;
        app.open_pane_menu(pane, 1, 1);
        assert!(app.pane_menu_items().contains(&PaneMenuItem::Transpose));
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let rect = app
            .pane_menu
            .as_ref()
            .unwrap()
            .items
            .iter()
            .find(|(item, _)| *item == PaneMenuItem::Transpose)
            .unwrap()
            .1;
        app.pane_menu_click(rect.x, rect.y);
        assert!(app.pane_menu.is_none());
        assert_eq!(app.layout().focus, focus);
        let crate::layout::LayoutTree::Split { axis, .. } = app.layout().to_tree() else {
            panic!("split");
        };
        assert_eq!(axis, 1);
        app.open_pane_menu(pane, 1, 1);
        app.close_pane(pane);
        app.pane_menu_action(PaneMenuItem::Transpose);
        assert_eq!(app.layout().focus, focus);
    }

    #[test]
    fn pane_menu_splits_closes_and_skips_dashboards() {
        let _env = crate::persist::test_env("pane-menu");
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();

        // Right-click opens the menu; a render fills its clickable item rects.
        let pane = app.layout().focus;
        app.open_pane_menu(pane, 6, 6);
        assert!(app.pane_menu.is_some(), "menu opened");
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        // Clicking "Split vertical" adds a pane and closes the menu.
        let (item, rect) = app.pane_menu.as_ref().unwrap().items[0];
        assert_eq!(item, PaneMenuItem::SplitVertical);
        let before = app.layout().len();
        app.pane_menu_click(rect.x + 1, rect.y);
        assert!(app.pane_menu.is_none(), "menu closed after a click");
        assert_eq!(
            app.layout().len(),
            before + 1,
            "split vertical added a pane"
        );

        // Split horizontal and close, via the action path.
        app.open_pane_menu(app.layout().focus, 6, 6);
        app.pane_menu_action(PaneMenuItem::SplitHorizontal);
        assert_eq!(
            app.layout().len(),
            before + 2,
            "split horizontal added a pane"
        );
        app.open_pane_menu(app.layout().focus, 6, 6);
        app.pane_menu_action(PaneMenuItem::Close);
        assert_eq!(app.layout().len(), before + 1, "close removed a pane");

        // A dashboard tab has no panes to act on — the menu never opens there.
        app.run_cmd(crate::app::keys::Cmd::OpenBoard);
        app.open_pane_menu(app.layout().focus, 6, 6);
        assert!(app.pane_menu.is_none(), "no pane menu on the orch board");
    }

    /// A module dock row shows the menu **it declared** (docs/52), and that menu
    /// is a snapshot: a `ui.dock.push` while it is open — which pollers do on a
    /// timer — cannot make a click run a different row's action.
    #[test]
    fn dock_row_menu_is_declared_per_row_and_survives_a_repaint() {
        let _env = crate::persist::test_env("dock-menu");
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();

        let row = |text: &str, value: &str, menu: Vec<DockRowMenuItem>| DockRow {
            text: text.into(),
            dot: None,
            tone: None,
            spans: Vec::new(),
            action: Some("select".into()),
            value: Some(value.into()),
            menu,
        };
        let item = |title: &str, action: &str, destructive: bool| DockRowMenuItem {
            title: title.into(),
            action: action.into(),
            value: None,
            destructive,
        };
        let board_menu = || {
            vec![
                item("Flash this board", "flash", false),
                item("", "", false), // divider
                item("Erase flash", "erase", true),
            ]
        };

        app.push_module_dock(
            "devices",
            Some("DEVICES".into()),
            Side::Left,
            vec![
                row("esp32s3", "/dev/ttyA", board_menu()),
                row("build", "build", Vec::new()), // a command row: no menu
            ],
        );

        // Rows in one dock differ: a device offers actions, a command offers
        // none. luvus cannot invent items for a row it does not understand, so
        // an undeclared menu opens nothing rather than an empty popup.
        app.open_dock_menu("devices", 1, 6, 6);
        assert!(app.dock_menu.is_none(), "row without a menu opens nothing");

        app.open_dock_menu("devices", 0, 6, 6);
        {
            let menu = app.dock_menu.as_ref().expect("declared menu opens");
            assert_eq!(menu.items.len(), 3);
            assert_eq!(menu.row_value.as_deref(), Some("/dev/ttyA"));
        }

        // A render fills the clickable rects.
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert_eq!(app.dock_menu.as_ref().unwrap().rects.len(), 3);

        // ── the property that matters (docs/52 §5) ──────────────────────────
        // A poller replaces the whole row list underneath the open menu.
        app.push_module_dock(
            "devices",
            None,
            Side::Left,
            vec![row("esp32c6", "/dev/ttyZ", board_menu())],
        );
        {
            let menu = app.dock_menu.as_ref().expect("a repaint doesn't close it");
            assert_eq!(menu.row_text, "esp32s3", "still the row that was clicked");
            assert_eq!(menu.row_value.as_deref(), Some("/dev/ttyA"));
            assert_eq!(menu.items[2].title, "Erase flash");
        }

        // A divider is inert: clicking it keeps the menu open.
        let d = app.dock_menu.as_ref().unwrap().rects[1];
        app.dock_menu_click(d.x + 1, d.y);
        assert!(
            app.dock_menu.is_some(),
            "a divider click keeps the menu open"
        );

        // Clicking a real item runs *that* item and closes the menu. No module
        // is installed in this test, so the invocation surfaces as a toast
        // naming the action it tried — which is the snapshotted `erase`, not
        // whatever the repainted row at index 0 would have given.
        let r = app.dock_menu.as_ref().unwrap().rects[2];
        app.dock_menu_click(r.x + 1, r.y);
        assert!(app.dock_menu.is_none(), "menu closed after an item click");
        let toast = app
            .toast
            .as_ref()
            .map(|(t, _)| t.clone())
            .unwrap_or_default();
        assert!(
            toast.contains("erase"),
            "ran the snapshotted action; toast was {toast:?}"
        );

        // Clicking outside dismisses without running anything.
        app.open_dock_menu("devices", 0, 6, 6);
        assert!(app.dock_menu.is_some());
        app.dock_menu_click(119, 39);
        assert!(app.dock_menu.is_none(), "a click outside dismisses");
    }

    /// A real right-click on a rendered module dock row reaches the dock menu
    /// (docs/52) — and a row with no declared menu does **not** fall through to
    /// the pane menu sitting underneath the sidebar.
    #[test]
    fn right_click_on_a_module_dock_row_opens_its_menu() {
        let _env = crate::persist::test_env("dock-menu-rclick");
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.push_module_dock(
            "devices",
            Some("DEVICES".into()),
            Side::Left,
            vec![
                DockRow {
                    text: "esp32s3".into(),
                    dot: Some("done".into()),
                    tone: None,
                    spans: Vec::new(),
                    action: Some("select".into()),
                    value: Some("/dev/ttyA".into()),
                    menu: vec![DockRowMenuItem {
                        title: "Flash this board".into(),
                        action: "flash".into(),
                        value: None,
                        destructive: false,
                    }],
                },
                DockRow {
                    text: "build".into(),
                    dot: None,
                    tone: None,
                    spans: Vec::new(),
                    action: Some("build".into()),
                    value: None,
                    menu: Vec::new(),
                },
            ],
        );

        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        let rect_for = |app: &App, i: usize| {
            app.module_dock_rects
                .iter()
                .find(|(d, r, _)| d == "devices" && *r == i)
                .map(|(_, _, rect)| *rect)
                .expect("dock row drew")
        };
        let rclick = |app: &mut App, rect: Rect| {
            app.handle_event(AppEvent::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Right),
                column: rect.x + 1,
                row: rect.y,
                modifiers: KeyModifiers::NONE,
            }));
        };

        let r0 = rect_for(&app, 0);
        rclick(&mut app, r0);
        let menu = app.dock_menu.as_ref().expect("right-click opened the menu");
        assert_eq!(menu.items[0].title, "Flash this board");
        assert_eq!(menu.row_value.as_deref(), Some("/dev/ttyA"));
        app.dock_menu = None;

        // The command row declares no menu: nothing opens, and crucially the
        // click does not leak through to the pane menu.
        let r1 = rect_for(&app, 1);
        rclick(&mut app, r1);
        assert!(app.dock_menu.is_none(), "no menu for an undeclared row");
        assert!(app.pane_menu.is_none(), "and no pane menu underneath it");
    }

    /// Moving a pane to another tab re-parents its id between layout trees — the
    /// process/PTY survives (never through `close_pane`) — and if the source tab
    /// empties it collapses, with focus following the pane.
    #[test]
    fn move_pane_to_tab_reparents_and_keeps_the_process() {
        let _env = crate::persist::test_env("pane-move");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();

        // Tab 0 holds pane `p`. A new tab 1 holds its own pane.
        let p = app.layout().focus;
        app.run_cmd(crate::app::keys::Cmd::NewTab);
        assert_eq!(app.ws().active_tab, 1, "new tab is active");
        let tab1_pane = app.layout().focus;
        assert_ne!(p, tab1_pane);
        app.workspaces[0].active_tab = 0; // back to the pane we'll move

        // The submenu offers tab #1 as a target.
        let targets = app.pane_move_targets(p);
        assert!(
            targets.iter().any(|(t, _)| *t == MoveTarget::Tab(1)),
            "tab 1 is a move target"
        );

        // Move `p` into tab 1. Tab 0 (now empty) is removed, so the target becomes
        // the only tab, holding both panes; the process is untouched.
        app.move_pane_to_tab(p, MoveTarget::Tab(1))
            .expect("valid destination tab");
        assert!(
            app.panes.contains_key(&p),
            "the pane's process survived the move"
        );
        assert_eq!(app.ws().tabs.len(), 1, "the emptied source tab collapsed");
        let leaves = app.ws().tabs[0].layout.leaves();
        assert!(
            leaves.contains(&p) && leaves.contains(&tab1_pane),
            "both panes now live in the target tab"
        );
        assert_eq!(app.ws().active_tab, 0, "focus followed the pane's new tab");
        assert_eq!(app.layout().focus, p, "the moved pane is focused");
    }

    /// End-to-end: right-click a pane, hover "Move to tab" so the submenu opens
    /// and fills its tab rects, then click a tab row to move the pane there.
    #[test]
    fn move_to_tab_submenu_opens_on_hover_and_moves_on_click() {
        let _env = crate::persist::test_env("pane-move-menu");
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let p = app.layout().focus;
        app.run_cmd(crate::app::keys::Cmd::NewTab); // tab 1
        app.workspaces[0].active_tab = 0;

        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        app.open_pane_menu(p, 6, 6);
        app.hover = None;
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        // Hover the "Move to tab" row → next render opens the submenu.
        let mrect = app
            .pane_menu
            .as_ref()
            .unwrap()
            .items
            .iter()
            .find(|(it, _)| *it == PaneMenuItem::MoveToTab)
            .map(|(_, r)| *r)
            .expect("Move to tab row is present");
        app.hover = Some((mrect.x + 1, mrect.y));
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(app.pane_menu.as_ref().unwrap().move_open, "submenu opened");
        let tab_rects = app.pane_menu.as_ref().unwrap().tab_rects.clone();
        assert!(!tab_rects.is_empty(), "submenu listed tabs");

        // Click the tab #1 row → the pane moves and the menu closes.
        let (_, r) = tab_rects
            .iter()
            .find(|(tg, _)| *tg == MoveTarget::Tab(1))
            .expect("tab 1 offered");
        app.pane_menu_click(r.x + 1, r.y);
        assert!(app.pane_menu.is_none(), "menu closed after moving");
        assert!(app.panes.contains_key(&p), "pane survived");
        assert!(
            app.ws().tabs.iter().any(|t| t.layout.leaves().contains(&p)),
            "pane landed in a tab"
        );
    }

    #[test]
    fn pane_move_validates_before_detaching_and_excludes_dashboards() {
        let _env = crate::persist::test_env("pane-move-validation");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let pane = app.layout().focus;
        let original = app.layout().leaves();

        assert_eq!(
            app.move_pane_to_tab(pane, MoveTarget::Tab(0)),
            Err(PaneMoveError::SameTab)
        );
        assert_eq!(
            app.move_pane_to_tab(pane, MoveTarget::Tab(99)),
            Err(PaneMoveError::TargetOutOfRange)
        );
        assert_eq!(
            app.move_pane_to_tab(pane, MoveTarget::NewTab),
            Err(PaneMoveError::NoChange)
        );
        assert_eq!(app.layout().leaves(), original, "failed moves are atomic");

        app.open_mission_control(0);
        app.workspaces[0].active_tab = 0;
        assert!(
            !app.pane_move_targets(pane)
                .iter()
                .any(|(target, _)| *target == MoveTarget::Tab(1)),
            "dashboard tabs are not offered as pane destinations"
        );
        assert_eq!(
            app.move_pane_to_tab(pane, MoveTarget::Tab(1)),
            Err(PaneMoveError::TargetNotPaneTab)
        );
        assert_eq!(
            app.layout().leaves(),
            original,
            "pane remains in its source tab"
        );
    }

    #[test]
    fn tab_move_preserves_the_active_tab_identity() {
        let _env = crate::persist::test_env("tab-move");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.workspaces[0].tabs[0].name = Some("a".into());
        app.run_cmd(crate::app::keys::Cmd::NewTab);
        app.workspaces[0].tabs[1].name = Some("b".into());
        app.run_cmd(crate::app::keys::Cmd::NewTab);
        app.workspaces[0].tabs[2].name = Some("c".into());
        assert_eq!(app.ws().active_tab, 2);

        // Move A from first to last. C stays active and shifts from slot 3 to 2.
        assert_eq!(app.move_tab(0, 2), Ok(1));
        let names = app
            .ws()
            .tabs
            .iter()
            .map(|tab| tab.name.clone().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names, ["b", "c", "a"]);
        assert_eq!(
            app.ws().tabs[app.ws().active_tab].name.as_deref(),
            Some("c")
        );

        // Move the active C to the first slot; focus follows that same tab.
        assert_eq!(app.move_tab(1, 0), Ok(0));
        let names = app
            .ws()
            .tabs
            .iter()
            .map(|tab| tab.name.clone().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names, ["c", "b", "a"]);
        assert_eq!(app.ws().active_tab, 0);
        assert!(app.session_dirty);

        let before = names;
        assert_eq!(app.move_tab(0, 0), Err(TabMoveError::SamePosition));
        assert_eq!(app.move_tab(0, 9), Err(TabMoveError::PositionOutOfRange));
        let after = app
            .ws()
            .tabs
            .iter()
            .map(|tab| tab.name.clone().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(after, before, "failed tab moves leave the order untouched");
    }

    #[test]
    fn tab_move_is_correct_for_every_source_destination_and_active_position() {
        let _env = crate::persist::test_env("tab-move-exhaustive");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let original = ["a", "b", "c", "d"];

        for active in 0..original.len() {
            for from in 0..original.len() {
                for to in 0..original.len() {
                    if from == to {
                        continue;
                    }
                    app.workspaces[0].tabs = original
                        .iter()
                        .map(|name| {
                            let mut tab = Tab::panes(TileLayout::new(PaneId::alloc()));
                            tab.name = Some((*name).to_string());
                            tab
                        })
                        .collect();
                    app.workspaces[0].active_tab = active;

                    let active_name = original[active];
                    let mut expected = original.to_vec();
                    let moved = expected.remove(from);
                    expected.insert(to, moved);

                    let new_active = app.move_tab(from, to).expect("valid permutation");
                    let actual = app
                        .ws()
                        .tabs
                        .iter()
                        .map(|tab| tab.name.as_deref().unwrap())
                        .collect::<Vec<_>>();
                    assert_eq!(actual, expected, "active={active}, from={from}, to={to}");
                    assert_eq!(
                        app.ws().tabs[new_active].name.as_deref(),
                        Some(active_name),
                        "active tab identity changed: active={active}, from={from}, to={to}"
                    );
                }
            }
        }
    }

    #[test]
    fn tab_context_menu_reorders_swaps_and_renames_its_exact_target() {
        let _env = crate::persist::test_env("tab-context-menu");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.workspaces[0].tabs = ["a", "b", "c"]
            .into_iter()
            .map(|name| {
                let mut tab = Tab::panes(TileLayout::new(PaneId::alloc()));
                tab.name = Some(name.to_string());
                tab
            })
            .collect();
        app.workspaces[0].active_tab = 2;

        app.open_tab_menu(1, 10, 2);
        assert_eq!(
            app.tab_menu_items(),
            [
                TabMenuItem::Rename,
                TabMenuItem::MoveLeft,
                TabMenuItem::MoveRight,
                TabMenuItem::SwapWith,
            ]
        );
        app.tab_menu_action(TabMenuItem::MoveLeft);
        let names = app
            .ws()
            .tabs
            .iter()
            .map(|tab| tab.name.as_deref().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names, ["b", "a", "c"]);
        assert_eq!(app.ws().active_tab, 2, "active C stays active");

        // The open menu follows B by identity even if an API reorder occurs
        // before its action is clicked.
        app.open_tab_menu(0, 10, 2);
        app.move_tab(0, 2).unwrap();
        app.tab_menu_action(TabMenuItem::MoveLeft);
        let names = app
            .ws()
            .tabs
            .iter()
            .map(|tab| tab.name.as_deref().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names, ["a", "b", "c"]);

        // Swap With resolves both snapshots after an intervening reorder,
        // then swaps those exact tabs rather than their old numeric positions.
        app.open_tab_menu(0, 10, 2);
        let target = app
            .tab_menu
            .as_ref()
            .unwrap()
            .swap_targets
            .iter()
            .find(|(_, label)| label == "c")
            .unwrap()
            .0
            .clone();
        app.tab_menu.as_mut().unwrap().swap_rects = vec![(target, Rect::new(20, 4, 8, 1))];
        app.move_tab(0, 1).unwrap();
        app.tab_menu_click(21, 4);
        let names = app
            .ws()
            .tabs
            .iter()
            .map(|tab| tab.name.as_deref().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names, ["b", "c", "a"]);
        assert_eq!(app.ws().active_tab, 1, "active C follows its new position");

        app.open_tab_menu(1, 10, 2);
        app.tab_menu_action(TabMenuItem::Rename);
        let rename_target = app.tab_rename.as_ref().unwrap().target.clone();
        assert_eq!(app.resolve_tab_menu_target(&rename_target), Some((0, 1)));

        app.tab_menu = None;
        app.open_tab_menu(3, 10, 2); // the tab bar's `+` pseudo-index
        assert!(app.tab_menu.is_none());
    }

    #[test]
    fn keyboard_resize_mode_enters_resizes_and_exits() {
        let _env = crate::persist::test_env("pane-resize-keys");
        use crate::event::AppEvent;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.last_pane_area = Rect::new(0, 0, 120, 40);
        app.run_cmd(crate::app::keys::Cmd::SplitRight);
        let key = |code, m| AppEvent::Key(KeyEvent::new(code, m));

        // Ctrl+Space then `r` enters resize mode.
        app.handle_event(key(KeyCode::Char(' '), KeyModifiers::CONTROL));
        app.handle_event(key(KeyCode::Char('r'), KeyModifiers::NONE));
        assert_eq!(app.mode, Mode::Resize);

        let area = app.last_pane_area;
        let focus = app.layout().focus; // the new (right) pane
        let width = |app: &App| {
            app.layout()
                .panes(area)
                .into_iter()
                .find(|p| p.id == focus)
                .unwrap()
                .rect
                .width
        };
        let before = width(&app);
        // Left arrow grows the focused right pane (moves the divider left).
        app.handle_event(key(KeyCode::Left, KeyModifiers::NONE));
        assert!(width(&app) > before, "arrow resized the focused pane");

        // Esc leaves resize mode.
        app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn prefix_arrow_previews_panes_until_enter_or_escape() {
        let _env = crate::persist::test_env("pane-navigation-keys");
        use crate::event::AppEvent;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.last_pane_area = Rect::new(0, 0, 120, 40);
        let left = app.layout().focus;
        app.run_cmd(crate::app::keys::Cmd::SplitRight);
        let right = app.layout().focus;
        app.focus_pane_global(left);
        let (input_tx, input_rx) = std::sync::mpsc::channel();
        app.panes
            .get_mut(&left)
            .unwrap()
            .replace_input_sender_for_test(input_tx);
        let key = |code| AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE));

        app.handle_event(AppEvent::Key(app.prefix.key_event()));
        app.handle_event(key(KeyCode::Right));
        assert_eq!(app.mode, Mode::PaneNavigate);
        assert!(
            matches!(app.pane_navigation.unwrap().candidate, PaneNavigationTarget::Pane(id) if id == right)
        );
        assert_eq!(
            app.layout().focus,
            left,
            "preview did not change real focus"
        );

        app.handle_event(key(KeyCode::Left));
        assert!(
            matches!(app.pane_navigation.unwrap().candidate, PaneNavigationTarget::Pane(id) if id == left)
        );
        app.handle_event(key(KeyCode::Right));
        app.handle_event(key(KeyCode::Char('x')));
        assert!(
            matches!(app.pane_navigation.unwrap().candidate, PaneNavigationTarget::Pane(id) if id == right)
        );
        assert_eq!(app.layout().focus, left);
        assert!(
            input_rx.try_recv().is_err(),
            "navigation did not type into the original pane"
        );
        app.handle_event(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.pane_navigation.is_none());
        assert_eq!(app.layout().focus, right);

        app.handle_event(AppEvent::Key(app.prefix.key_event()));
        app.handle_event(key(KeyCode::Left));
        assert!(
            matches!(app.pane_navigation.unwrap().candidate, PaneNavigationTarget::Pane(id) if id == left)
        );
        app.handle_event(key(KeyCode::Esc));
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.pane_navigation.is_none());
        assert_eq!(app.layout().focus, right, "Esc kept the original focus");
    }

    #[test]
    fn pane_navigation_stays_in_current_tab_and_hjkl_remains_one_step() {
        let _env = crate::persist::test_env("pane-navigation-scope");
        use crate::event::AppEvent;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.last_pane_area = Rect::new(0, 0, 120, 40);
        let left = app.layout().focus;
        let key = |code| AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE));
        app.handle_event(AppEvent::Key(app.prefix.key_event()));
        app.handle_event(key(KeyCode::Right));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.layout().focus, left);
        app.run_cmd(crate::app::keys::Cmd::SplitRight);
        let right = app.layout().focus;
        app.focus_pane_global(left);

        app.handle_event(AppEvent::Key(app.prefix.key_event()));
        app.handle_event(key(KeyCode::Char('l')));
        assert_eq!(app.layout().focus, right);
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.pane_navigation.is_none());

        app.focus_pane_global(left);
        app.zoomed = true;
        app.handle_event(AppEvent::Key(app.prefix.key_event()));
        app.handle_event(key(KeyCode::Right));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.layout().focus, right);
        app.zoomed = false;

        app.handle_event(AppEvent::Key(app.prefix.key_event()));
        app.handle_event(key(KeyCode::Left));
        assert!(
            matches!(app.pane_navigation.unwrap().candidate, PaneNavigationTarget::Pane(id) if id == left)
        );
        app.new_tab();
        let new_tab_focus = app.layout().focus;
        app.handle_event(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.pane_navigation.is_none());
        assert_eq!(app.layout().focus, new_tab_focus);
    }

    #[test]
    fn pane_navigation_includes_commander_and_restores_origin_on_escape() {
        let _env = crate::persist::test_env("pane-navigation-commander");
        use crate::event::AppEvent;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        let pane = app.layout().focus;
        app.last_pane_area = Rect::new(0, 0, 100, 23);
        app.commander_area = Some(Rect::new(0, 23, 100, 5));
        app.open_commander();
        app.commander.as_mut().unwrap().focused = false;
        let key = |code| AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE));

        app.handle_event(AppEvent::Key(app.prefix.key_event()));
        app.handle_event(key(KeyCode::Down));
        assert_eq!(app.mode, Mode::PaneNavigate);
        assert_eq!(
            app.pane_navigation.unwrap().candidate,
            PaneNavigationTarget::Commander
        );
        assert_eq!(app.layout().focus, pane);
        assert!(!app.commander.as_ref().unwrap().focused);
        app.handle_event(key(KeyCode::Up));
        assert_eq!(
            app.pane_navigation.unwrap().candidate,
            PaneNavigationTarget::Pane(pane)
        );
        app.handle_event(key(KeyCode::Down));
        app.handle_event(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.commander.as_ref().unwrap().focused);
        assert_eq!(app.layout().focus, pane);

        app.handle_event(AppEvent::Key(app.prefix.key_event()));
        app.handle_event(key(KeyCode::Up));
        assert_eq!(
            app.pane_navigation.unwrap().candidate,
            PaneNavigationTarget::Pane(pane)
        );
        assert!(!app.commander.as_ref().unwrap().focused);
        app.handle_event(key(KeyCode::Esc));
        assert!(app.commander.as_ref().unwrap().focused);
        assert_eq!(app.layout().focus, pane);

        app.handle_event(AppEvent::Key(app.prefix.key_event()));
        app.handle_event(key(KeyCode::Up));
        app.handle_event(key(KeyCode::Enter));
        assert!(!app.commander.as_ref().unwrap().focused);
        assert_eq!(app.layout().focus, pane);
    }

    #[test]
    fn pane_navigation_passes_the_first_mouse_event_to_its_target() {
        let _env = crate::persist::test_env("pane-navigation-mouse");
        use crate::event::AppEvent;
        use ratatui::crossterm::event::{
            KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        app.last_pane_area = Rect::new(0, 0, 100, 23);
        app.commander_area = Some(Rect::new(0, 23, 100, 5));
        app.workspaces_area = Rect::new(0, 0, 10, 10);
        app.open_commander();
        app.commander.as_mut().unwrap().focused = false;
        let enter_preview = |app: &mut App| {
            app.handle_event(AppEvent::Key(app.prefix.key_event()));
            app.handle_event(AppEvent::Key(KeyEvent::new(
                KeyCode::Down,
                KeyModifiers::NONE,
            )));
            assert_eq!(app.mode, Mode::PaneNavigate);
        };
        let mouse = |kind, column, row| {
            AppEvent::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };

        enter_preview(&mut app);
        app.handle_event(mouse(MouseEventKind::Down(MouseButton::Left), 50, 25));
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.commander.as_ref().unwrap().focused);

        app.commander.as_mut().unwrap().focused = false;
        enter_preview(&mut app);
        app.handle_event(mouse(MouseEventKind::ScrollDown, 1, 1));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.workspaces_scroll, 1);
    }

    #[test]
    fn tab_rename_sets_name_persists_and_excludes_dashboards() {
        let _env = crate::persist::test_env("tab-rename");
        use crate::event::AppEvent;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let ch = |c| AppEvent::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        let code = |c| AppEvent::Key(KeyEvent::new(c, KeyModifiers::NONE));

        // Rename tab 0 → "build".
        app.open_tab_rename(0);
        assert!(app.tab_rename.is_some(), "rename modal opened");
        for c in "build".chars() {
            app.handle_event(ch(c));
        }
        app.handle_event(code(KeyCode::Enter));
        assert!(app.tab_rename.is_none(), "modal closed on Enter");
        assert_eq!(app.ws().tabs[0].name.as_deref(), Some("build"));

        // Persists across snapshot → restore.
        let json = serde_json::to_string(&persist::snapshot(&app)).unwrap();
        let snap: SessionSnapshot = serde_json::from_str(&json).unwrap();
        let (tx2, _rx2) = std::sync::mpsc::channel();
        let restored = App::from_snapshot(snap, tx2).unwrap();
        assert_eq!(restored.ws().tabs[0].name.as_deref(), Some("build"));

        // Clearing the name (empty on Enter) reverts to the number.
        app.open_tab_rename(0);
        for _ in 0.."build".len() {
            app.handle_event(code(KeyCode::Backspace));
        }
        app.handle_event(code(KeyCode::Enter));
        assert_eq!(app.ws().tabs[0].name, None, "empty name clears the label");

        // The orchestration board (a dashboard tab) cannot be renamed.
        app.run_cmd(crate::app::keys::Cmd::OpenBoard);
        let board_idx = app.ws().active_tab;
        assert!(app.ws().tabs[board_idx].is_orch());
        app.open_tab_rename(board_idx);
        assert!(app.tab_rename.is_none(), "dashboard tab is not renameable");
    }

    #[test]
    fn orchestration_flow_over_the_api() {
        // End-to-end wiring of ORCH-1/2 through the JSON control API (docs/22 M0):
        // add → dep-gated claim → path leases (overlap denied) → done releases the
        // lease + unlocks the dependent. `test_env` gives a fresh empty LUVUS_HOME so
        // orch.json writes to a temp dir and App::new loads a clean ledger.
        let _env = crate::persist::test_env("orch");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let a = app.layout().focus;
        // A second real pane for the lease-conflict case.
        app.handle_event(key(' ', KeyModifiers::CONTROL));
        app.handle_event(key('v', KeyModifiers::NONE));
        let b = *app.layout().leaves().iter().find(|id| **id != a).unwrap();

        fn call(app: &mut App, method: &str, params: Value) -> Value {
            let (reply, _r) = mpsc::channel();
            let resp = app.handle_api(&ApiRequest {
                id: "1".into(),
                method: method.into(),
                params,
                reply,
            });
            serde_json::from_str(&resp).unwrap()
        }

        let r = call(
            &mut app,
            "lease.acquire",
            json!({"paths":["src/**"],"pane":a.0.to_string()}),
        );
        assert_eq!(r["error"]["code"], "invalid_request");

        // Two tasks; t2 depends on t1.
        let r = call(
            &mut app,
            "task.add",
            json!({
                "title":"auth",
                "prompt":"Review the API.\nInclude rollback coverage.",
                "paths":["src/auth/**"]
            }),
        );
        assert_eq!(r["result"]["task"]["id"], "t1");
        assert_eq!(
            r["result"]["task"]["prompt"],
            "Review the API.\nInclude rollback coverage."
        );
        call(&mut app, "task.add", json!({"title":"api","deps":["t1"]}));
        let r = call(
            &mut app,
            "task.update",
            json!({"id":"t2", "prompt":"Implement the API client."}),
        );
        assert_eq!(r["result"]["task"]["prompt"], "Implement the API client.");

        // t2 can't be claimed while its dependency is unfinished.
        let r = call(
            &mut app,
            "task.claim",
            json!({"id":"t2","pane": a.0.to_string()}),
        );
        assert_eq!(r["error"]["code"], "deps_unmet");

        // Claim t1, lease its paths for pane A.
        let r = call(
            &mut app,
            "task.claim",
            json!({"id":"t1","pane": a.0.to_string()}),
        );
        assert_eq!(r["result"]["task"]["status"], "claimed");
        let r = call(
            &mut app,
            "task.update",
            json!({"id":"t1", "prompt":"too late"}),
        );
        assert_eq!(r["error"]["code"], "task_active");
        assert_eq!(
            app.orch.task("t1").unwrap().prompt.as_deref(),
            Some("Review the API.\nInclude rollback coverage.")
        );
        let r = call(
            &mut app,
            "lease.acquire",
            json!({"task":"t1","paths":["src/auth/**"],"pane": a.0.to_string()}),
        );
        assert_eq!(r["result"]["lease"]["id"], "l1");

        // Pane B asking for an overlapping path is denied with the holder.
        let r = call(
            &mut app,
            "lease.acquire",
            json!({"task":"t2","paths":["src/auth/token.rs"],"pane": b.0.to_string()}),
        );
        assert_eq!(r["error"]["code"], "lease_conflict");

        // Finishing t1 releases its lease and unlocks t2.
        let r = call(&mut app, "task.done", json!({"id":"t1"}));
        assert_eq!(r["result"]["task"]["status"], "done");
        let r = call(
            &mut app,
            "task.claim",
            json!({"id":"t2","pane": b.0.to_string()}),
        );
        assert_eq!(r["result"]["task"]["status"], "claimed");
        // The formerly-conflicting path is now free for pane B.
        let r = call(
            &mut app,
            "lease.acquire",
            json!({"task":"t2","paths":["src/auth/token.rs"],"pane": b.0.to_string()}),
        );
        assert!(
            r.get("result").is_some(),
            "lease should be granted after release: {r}"
        );
    }

    #[test]
    fn orchestration_routes_tasks_and_leases_by_project() {
        let _env = crate::persist::test_env("orch-project-scope");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let workspace_a = app.ws().id.clone();
        let other_root = crate::persist::config_dir().join("other-project");
        std::fs::create_dir_all(&other_root).unwrap();
        assert!(app.create_workspace_at(other_root));
        let workspace_b = app.ws().id.clone();
        let pane_b = app.layout().focus;

        fn call(app: &mut App, method: &str, params: Value) -> Value {
            let (reply, _rx) = mpsc::channel();
            let response = app.handle_api(&ApiRequest {
                id: "1".into(),
                method: method.into(),
                params,
                reply,
            });
            serde_json::from_str(&response).unwrap()
        }

        let ambiguous = call(&mut app, "task.add", json!({"title":"ambiguous"}));
        assert_eq!(ambiguous["error"]["code"], "workspace_required");

        let task_a = call(
            &mut app,
            "task.add",
            json!({"title":"A", "paths":["src/**"], "workspace_id":workspace_a}),
        );
        let task_b = call(
            &mut app,
            "task.add",
            json!({"title":"B", "paths":["src/**"], "workspace_id":workspace_b}),
        );
        assert_eq!(
            task_a["result"]["task"]["project"]["workspace_id"],
            workspace_a
        );
        assert_eq!(
            task_b["result"]["task"]["project"]["workspace_id"],
            workspace_b
        );

        let ambiguous_next = call(&mut app, "task.next", json!({}));
        assert_eq!(ambiguous_next["error"]["code"], "workspace_required");

        let wrong_project = call(
            &mut app,
            "task.start",
            json!({"id":"t1", "mode":"workspace", "workspace_id":workspace_b}),
        );
        assert_eq!(wrong_project["error"]["code"], "workspace_mismatch");

        // `task.next` must validate its focused-pane fallback against the
        // selected workspace before claiming the next task.
        app.active_ws = 0;
        let mismatched_next = call(&mut app, "task.next", json!({"workspace_id":workspace_b}));
        assert_eq!(mismatched_next["error"]["code"], "workspace_mismatch");
        assert_eq!(
            app.orch.task("t2").unwrap().status,
            crate::orch::TaskStatus::Queued
        );

        let next_b = call(
            &mut app,
            "task.next",
            json!({"workspace_id":workspace_b, "pane":pane_b.0.to_string()}),
        );
        assert_eq!(next_b["result"]["task"]["id"], "t2");

        app.orch
            .add_task("legacy".into(), vec![], vec![], None)
            .unwrap();
        app.active_ws = 0;
        let rejected_legacy = call(&mut app, "task.next", json!({"workspace_id":workspace_b}));
        assert_eq!(rejected_legacy["error"]["code"], "workspace_mismatch");
        let legacy = app.orch.task("t3").unwrap();
        assert_eq!(legacy.status, crate::orch::TaskStatus::Queued);
        assert!(legacy.project.is_none());
        let persisted = serde_json::to_value(&app.orch).unwrap();
        assert!(persisted["tasks"][2]["project"].is_null());

        let lease_b = call(
            &mut app,
            "lease.acquire",
            json!({"task":"t2", "paths":["src/**"], "pane":pane_b.0.to_string()}),
        );
        assert!(lease_b.get("result").is_some(), "{lease_b}");

        let start_a = call(
            &mut app,
            "task.start",
            json!({"id":"t1", "mode":"workspace"}),
        );
        assert_eq!(start_a["result"]["workspace_id"], workspace_a);
        assert_eq!(start_a["result"]["task"]["status"], "running");
        assert_eq!(app.orch.leases.len(), 2);
        assert!(app.orch.leases.iter().any(|lease| lease.pane == pane_b.0));
        assert!(app.orch.leases.iter().any(|lease| lease.pane != pane_b.0));
    }

    #[test]
    fn orchestration_uses_the_focused_repository_beside_a_non_repo_workspace() {
        let _env = crate::persist::test_env("orch-focused-repository");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.workspaces[0].cwd = crate::persist::config_dir().join("launch-home");
        app.workspaces[0].worktree = None;
        assert!(app.ws().worktree.is_none());

        let repo = crate::persist::config_dir().join("solo");
        let repo_id = crate::ids::public_id("workspace");
        app.workspaces.push(Workspace {
            id: repo_id.clone(),
            name: "solo".into(),
            cwd: repo.clone(),
            branch: Some("main".into()),
            git_ahead_behind: None,
            worktree: Some(crate::git::WorktreeMembership {
                common_dir: repo.join(".git"),
                directory_identity: None,
                linked: false,
            }),
            tabs: vec![],
            active_tab: 0,
            pinned: false,
        });
        app.active_ws = 1;

        let call = |app: &mut App, method: &str, params: Value| {
            let (reply, _rx) = mpsc::channel();
            let response = app.handle_api(&ApiRequest {
                id: "1".into(),
                method: method.into(),
                params,
                reply,
            });
            serde_json::from_str::<Value>(&response).unwrap()
        };
        let added = call(&mut app, "task.add", json!({"title":"repository work"}));
        assert_eq!(added["result"]["task"]["project"]["workspace_id"], repo_id);

        app.active_ws = 0;
        let ambiguous = call(&mut app, "task.add", json!({"title":"ambiguous"}));
        assert_eq!(ambiguous["error"]["code"], "workspace_required");

        let other_repo = crate::persist::config_dir().join("other-project");
        app.workspaces.push(Workspace {
            id: crate::ids::public_id("workspace"),
            name: "other-project".into(),
            cwd: other_repo.clone(),
            branch: None,
            git_ahead_behind: None,
            worktree: None,
            tabs: vec![],
            active_tab: 0,
            pinned: false,
        });
        app.active_ws = 1;
        let multiple_non_git = call(&mut app, "task.add", json!({"title":"non-Git ambiguity"}));
        assert_eq!(multiple_non_git["error"]["code"], "workspace_required");

        app.workspaces[2].branch = Some("main".into());
        app.workspaces[2].worktree = Some(crate::git::WorktreeMembership {
            common_dir: other_repo.join(".git"),
            directory_identity: None,
            linked: false,
        });
        let two_repositories = call(&mut app, "task.add", json!({"title":"still ambiguous"}));
        assert_eq!(two_repositories["error"]["code"], "workspace_required");
    }

    #[test]
    fn task_update_rejects_all_fields_after_merge_starts() {
        let _env = crate::persist::test_env("orch-update-complete");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch
            .add_task("work".into(), vec![], vec![], None)
            .unwrap();

        let call = |app: &mut App, params: Value| {
            let (reply, _r) = mpsc::channel();
            let resp = app.handle_api(&ApiRequest {
                id: "1".into(),
                method: "task.update".into(),
                params,
                reply,
            });
            serde_json::from_str::<Value>(&resp).unwrap()
        };

        app.orch
            .set_status("t1", crate::orch::TaskStatus::Merging)
            .unwrap();
        let response = call(&mut app, json!({"id":"t1", "output":"late output"}));
        assert_eq!(response["error"]["code"], "task_complete");

        app.orch
            .set_status("t1", crate::orch::TaskStatus::Merged)
            .unwrap();
        let response = call(&mut app, json!({"id":"t1", "note":"late note"}));
        assert_eq!(response["error"]["code"], "task_complete");
        assert!(app.orch.task("t1").unwrap().outputs.is_empty());
        assert!(app.orch.task("t1").unwrap().notes.is_empty());

        let response = call(&mut app, json!({"id":"t1", "status":"merged"}));
        assert_eq!(response["error"]["code"], "protected_status");
    }

    #[test]
    fn workspace_open_focuses_existing_or_creates_new() {
        // `luvus` attaching from a new folder → `workspace.open` adds it; from a
        // folder that's already a workspace → it just focuses it (no duplicate).
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let initial = app.ws().cwd.clone();
        let n = app.workspaces.len();

        let open = |app: &mut App, path: &std::path::Path| {
            let (reply, _r) = mpsc::channel();
            app.handle_api(&ApiRequest {
                id: "1".into(),
                method: "workspace.open".into(),
                params: json!({ "path": path.display().to_string() }),
                reply,
            });
        };

        // Re-opening the initial folder just focuses it — no new workspace.
        open(&mut app, &initial);
        assert_eq!(app.workspaces.len(), n, "existing folder isn't duplicated");

        // Opening a different folder adds + focuses it.
        let other = std::env::temp_dir();
        open(&mut app, &other);
        assert_eq!(
            app.workspaces.len(),
            n + 1,
            "new folder becomes a workspace"
        );
        assert_eq!(app.ws().cwd, other, "the new workspace is focused");
    }

    #[test]
    fn attach_open_does_not_steal_focus_from_the_active_workspace() {
        // The automatic attach-open (`focus: false`) must add the launch folder if
        // new, but never yank you off the workspace a restored session left you on.
        // This is the "reopen snaps back to the first workspace" bug.
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let first = app.ws().cwd.clone();
        // A second workspace, now the active one (like being on a non-first node).
        let other = std::env::temp_dir();
        let open = |app: &mut App, path: &std::path::Path, focus: bool| {
            let (reply, _r) = mpsc::channel();
            app.handle_api(&ApiRequest {
                id: "1".into(),
                method: "workspace.open".into(),
                params: json!({ "path": path.display().to_string(), "focus": focus }),
                reply,
            });
        };
        open(&mut app, &other, true);
        let active = app.active_ws;
        assert!(active > 0, "on a non-first workspace");

        // Attach-open of the launch (first) folder must NOT switch away from it.
        open(&mut app, &first, false);
        assert_eq!(
            app.active_ws, active,
            "focus:false kept the active workspace on reopen"
        );

        // Adding a previously unknown folder must preserve the same selection.
        // The already-open assertion above used to pass while this case still
        // activated the appended workspace unconditionally.
        let background = std::env::temp_dir().join(format!(
            "luvus-attach-open-background-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&background).unwrap();
        let selected_id = app.ws().id.clone();
        let before = app.workspaces.len();
        app.zoomed = true;
        open(&mut app, &background, false);
        assert_eq!(app.workspaces.len(), before + 1, "new folder is added");
        assert_eq!(
            app.ws().id,
            selected_id,
            "focus:false preserves selection when it creates a workspace"
        );
        assert!(
            app.zoomed,
            "focus:false preserves the selected workspace's zoom state"
        );
        assert!(app
            .workspaces
            .iter()
            .any(|workspace| crate::platform::same_path(&workspace.cwd, &background)));

        // Explicit open keeps the existing focus behavior for the same folder.
        open(&mut app, &background, true);
        assert!(crate::platform::same_path(&app.ws().cwd, &background));

        // An explicit open (focus:true) still focuses the folder.
        open(&mut app, &first, true);
        assert_eq!(app.ws().cwd, first, "explicit open still focuses");
        drop(app);
        let _ = std::fs::remove_dir_all(background);
    }

    #[test]
    fn attach_open_does_not_restore_an_explicitly_closed_workspace() {
        let _env = crate::persist::test_env("closed-launch-workspace");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let launch_cwd = app.ws().cwd.clone();
        let other = std::env::temp_dir().join(format!(
            "luvus-closed-launch-workspace-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&other).unwrap();
        assert!(app.create_workspace_at(other.clone()));

        app.close_workspace(0);
        assert_eq!(app.workspaces.len(), 1);
        assert!(app.automatic_workspace_open_is_suppressed(&launch_cwd));
        assert!(
            app.persist_session_now,
            "an explicit removal is persisted without a debounce race"
        );

        let snapshot = crate::persist::snapshot(&app);
        drop(app);
        let (tx2, _rx2) = std::sync::mpsc::channel();
        let mut restored = App::from_snapshot(snapshot, tx2).expect("remaining workspace restores");

        let open = |app: &mut App, focus: bool| {
            let (reply, _r) = mpsc::channel();
            app.handle_api(&ApiRequest {
                id: "1".into(),
                method: "workspace.open".into(),
                params: json!({
                    "path": launch_cwd.display().to_string(),
                    "focus": focus,
                }),
                reply,
            });
        };

        open(&mut restored, false);
        assert_eq!(
            restored.workspaces.len(),
            1,
            "automatic attach does not resurrect the removed launch folder"
        );
        assert!(restored
            .workspaces
            .iter()
            .all(|workspace| !crate::platform::same_path(&workspace.cwd, &launch_cwd)));

        open(&mut restored, true);
        assert_eq!(restored.workspaces.len(), 2);
        assert!(crate::platform::same_path(&restored.ws().cwd, &launch_cwd));
        assert!(
            !restored.automatic_workspace_open_is_suppressed(&launch_cwd),
            "an explicit reopen clears the remembered removal"
        );

        drop(restored);
        let _ = std::fs::remove_dir_all(other);
    }

    #[test]
    fn module_agent_title_owners_cannot_overwrite_or_clear_each_other() {
        let _env = crate::persist::test_env("module-agent-title-owners");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        set_owned_agent_session_title(
            &mut app.agent_title_sessions,
            "pi".into(),
            "shared".into(),
            Some("Alpha".into()),
            Some("module.alpha"),
        )
        .unwrap();
        assert!(set_owned_agent_session_title(
            &mut app.agent_title_sessions,
            "pi".into(),
            "shared".into(),
            Some("Beta".into()),
            Some("module.beta"),
        )
        .is_err());
        set_owned_agent_session_title(
            &mut app.agent_title_sessions,
            "pi".into(),
            "beta-only".into(),
            Some("Beta".into()),
            Some("module.beta"),
        )
        .unwrap();
        assert!(app.clear_agent_row_titles_for_owner("module.alpha"));
        assert!(app.agent_row_title_for_session("pi", "shared").is_none());
        assert_eq!(
            app.agent_row_title_for_session("pi", "beta-only"),
            Some("Beta")
        );
    }

    #[test]
    fn module_agent_titles_apply_to_live_and_resumable_without_using_alias() {
        let _env = crate::persist::test_env("module-agent-titles");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        {
            let status = app.status.get_mut(&pane).unwrap();
            status.agent = "pi".into();
            status.agent_session = Some(AgentSession {
                agent: "pi".into(),
                session_id: "live-1".into(),
            });
        }
        app.agent_names.insert("chezmoi".into(), pane);
        assert!(app.set_agent_row_title_for_session(
            "pi".into(),
            "live-1".into(),
            Some("Live module title".into()),
        ));
        assert!(app.set_agent_row_title_for_session(
            "pi".into(),
            "old-1".into(),
            Some("History title".into()),
        ));
        assert_eq!(app.pane_title(pane).as_deref(), Some("Live module title"));
        assert_eq!(app.agent_name_for(pane), Some("chezmoi"));
        assert_eq!(
            app.agent_row_title_for_session("pi", "old-1"),
            Some("History title")
        );
        assert!(app.set_agent_row_title_for_session("pi".into(), "live-1".into(), None));
        assert!(app.pane_title(pane).is_none());
    }

    #[test]
    fn resume_session_opens_pane() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let before_panes = app.panes.len();
        let before_ws = app.workspaces.len();

        app.resumable = vec![crate::agent::SessionInfo {
            agent: "claude".into(),
            session_id: "abc".into(),
            cwd: std::env::temp_dir().join("luvus-resume-test"),
            updated: std::time::SystemTime::now(),
        }];
        app.resume_session(0);

        assert_eq!(app.panes.len(), before_panes + 1, "a pane was spawned");
        assert_eq!(
            app.workspaces.len(),
            before_ws + 1,
            "a new workspace for the cwd"
        );
        let s = app.status.get(&app.layout().focus).unwrap();
        assert_eq!(s.agent, "claude");
        assert_eq!(s.agent_session.as_ref().unwrap().session_id, "abc");
        assert!(app.resumable.is_empty(), "session dropped from the list");
    }

    #[test]
    fn resume_session_from_empty_creates_its_workspace() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.config.layout.resume_in_new_workspace = false;
        force_empty_session(&mut app);
        assert!(app.workspaces.is_empty());

        app.resumable = vec![crate::agent::SessionInfo {
            agent: "claude".into(),
            session_id: "empty-session-resume".into(),
            cwd: std::env::current_dir().expect("repository directory"),
            updated: std::time::SystemTime::now(),
        }];
        app.resume_session(0);

        assert_eq!(app.workspaces.len(), 1);
        assert_eq!(app.ws().tabs.len(), 1);
        assert!(app.resumable.is_empty());
    }

    #[test]
    fn fork_down_stacks_the_fork_below_and_the_menu_offers_both_directions() {
        let _env = crate::persist::test_env("fork-pane-down");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let src = app.layout().focus;
        {
            let st = app.status.get_mut(&src).unwrap();
            st.agent = "claude".into();
            st.agent_session = Some(AgentSession {
                agent: "claude".into(),
                session_id: "sess-down".into(),
            });
        }
        app.open_pane_menu(src, 1, 1);
        let items = app.pane_menu_items();
        assert!(
            items.contains(&PaneMenuItem::ForkPane),
            "Fork Right is offered"
        );
        assert!(
            items.contains(&PaneMenuItem::ForkPaneDown),
            "Fork Down is offered"
        );
        app.pane_menu_action(PaneMenuItem::ForkPaneDown);

        let fork = app.layout().focus;
        assert_ne!(fork, src, "the fork is focused");
        let area = Rect::new(0, 0, 120, 40);
        let rs = app.layout().pane_rect(area, src).unwrap();
        let rf = app.layout().pane_rect(area, fork).unwrap();
        assert_eq!(
            (rf.x, rf.width),
            (rs.x, rs.width),
            "the fork shares the column"
        );
        assert!(rf.y > rs.y, "the fork sits below its source");

        // The shortcut forks the focused pane downward too.
        app.layout_mut().focus = src;
        app.run_cmd(crate::app::keys::Cmd::ForkSessionDown);
        assert_eq!(app.layout().len(), 3, "Ctrl+Space F forks again");

        // A plain shell offers neither fork row.
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut plain = App::new(80, 24, tx).unwrap();
        let pane = plain.layout().focus;
        plain.open_pane_menu(pane, 1, 1);
        let items = plain.pane_menu_items();
        assert!(!items.contains(&PaneMenuItem::ForkPane));
        assert!(!items.contains(&PaneMenuItem::ForkPaneDown));
    }

    #[test]
    fn move_menu_offers_beside_and_below_every_other_pane_in_the_workspace() {
        let _env = crate::persist::test_env("pane-move-next-to-menu");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let a = app.layout().focus;
        app.split(Axis::Col);
        let b = app.layout().focus;
        app.run_cmd(crate::app::keys::Cmd::NewTab);
        let c = app.layout().focus;
        app.workspaces[0].active_tab = 0;

        let targets = app.pane_move_targets(a);
        let label = |target: MoveTarget| {
            targets
                .iter()
                .find(|(t, _)| *t == target)
                .map(|(_, label)| label.clone())
        };
        let below_b = label(MoveTarget::NextTo {
            pane: b,
            axis: Axis::Row,
        })
        .expect("below b");
        assert!(below_b.starts_with("Below "), "{below_b}");
        assert!(below_b.contains(&b.0.to_string()), "{below_b}");
        assert!(label(MoveTarget::NextTo {
            pane: b,
            axis: Axis::Col
        })
        .is_some());
        let beside_c = label(MoveTarget::NextTo {
            pane: c,
            axis: Axis::Col,
        })
        .expect("beside c");
        assert!(
            beside_c.ends_with(" · #2"),
            "another tab's pane names its tab: {beside_c}"
        );
        assert!(
            label(MoveTarget::NextTo {
                pane: a,
                axis: Axis::Col
            })
            .is_none(),
            "a pane is never offered next to itself"
        );
        let first_pane_row = targets
            .iter()
            .position(|(t, _)| matches!(t, MoveTarget::NextTo { .. }))
            .unwrap();
        assert_eq!(
            targets[first_pane_row].0,
            MoveTarget::NextTo {
                pane: b,
                axis: Axis::Col
            },
            "panes in the current tab come first"
        );
    }

    #[test]
    fn move_next_to_a_pane_in_another_tab_collapses_the_emptied_source_tab() {
        let _env = crate::persist::test_env("pane-move-next-to-tab");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let a = app.layout().focus;
        app.run_cmd(crate::app::keys::Cmd::NewTab);
        let b = app.layout().focus;
        app.run_cmd(crate::app::keys::Cmd::NewTab);
        let c = app.layout().focus;

        // `a` is alone in tab 0; moving it below `c` removes tab 0, so `c`'s tab
        // shifts from index 2 to 1.
        let moved = app
            .move_pane_to_tab(
                a,
                MoveTarget::NextTo {
                    pane: c,
                    axis: Axis::Row,
                },
            )
            .unwrap();
        assert_eq!(moved.tab, 1);
        assert_eq!(app.ws().tabs.len(), 2);
        assert_eq!(app.ws().active_tab, 1);
        assert!(app.ws().tabs[0].layout.contains(b));
        assert!(app.ws().tabs[1].layout.contains(a) && app.ws().tabs[1].layout.contains(c));
        assert_eq!(app.layout().focus, a);
        let area = Rect::new(0, 0, 120, 40);
        assert!(
            app.layout().pane_rect(area, a).unwrap().y > app.layout().pane_rect(area, c).unwrap().y
        );
        assert!(app.panes.contains_key(&a), "the moved pane keeps its PTY");

        assert_eq!(
            app.move_pane_to_tab(
                a,
                MoveTarget::NextTo {
                    pane: a,
                    axis: Axis::Col
                }
            ),
            Err(PaneMoveError::SamePane)
        );
        let before = app.ws().tabs[1].layout.leaves();
        app.create_workspace_at(std::env::temp_dir());
        let other = app.layout().focus;
        assert_eq!(
            app.move_pane_to_tab(
                a,
                MoveTarget::NextTo {
                    pane: other,
                    axis: Axis::Col
                }
            ),
            Err(PaneMoveError::TargetPaneNotFound),
            "a pane only moves within its own workspace"
        );
        assert_eq!(
            app.workspaces[0].tabs[1].layout.leaves(),
            before,
            "failure is atomic"
        );
    }

    #[test]
    fn fork_pane_splits_a_fork_capable_agent() {
        let _env = crate::persist::test_env("fork-pane");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let src = app.layout().focus;
        let before = app.layout().len();

        // A plain pane can't fork: no agent, no session.
        assert!(!app.fork_pane(src), "non-agent pane does not fork");
        assert_eq!(app.layout().len(), before);

        // Mark it as a live Claude pane with a known session id (as the hook
        // would), then fork: a new pane splits in beside it, source untouched.
        {
            let st = app.status.get_mut(&src).unwrap();
            st.agent = "claude".into();
            st.agent_session = Some(AgentSession {
                agent: "claude".into(),
                session_id: "sess-abc".into(),
            });
        }
        assert!(app.fork_pane(src), "fork-capable agent forks");
        assert_eq!(app.layout().len(), before + 1, "a fork pane was spawned");
        // Both the source and the new fork pane are present in the same tab.
        let leaves = app.layout().leaves();
        assert!(leaves.contains(&src), "source pane survives the fork");
        assert_eq!(leaves.len(), before + 1);
        // The focused (new) pane is tagged as the same agent.
        let new = app.layout().focus;
        assert_ne!(new, src);
        assert_eq!(app.status.get(&new).unwrap().agent, "claude");
    }

    #[test]
    fn fork_pane_splits_a_grok_session() {
        let _env = crate::persist::test_env("fork-pane-grok");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let src = app.layout().focus;
        {
            let st = app.status.get_mut(&src).unwrap();
            st.agent = "grok".into();
            st.agent_session = Some(AgentSession {
                agent: "grok".into(),
                session_id: "sess-grok".into(),
            });
        }
        assert!(app.fork_pane(src), "grok sessions fork natively");
        let new = app.layout().focus;
        assert_ne!(new, src);
        assert_eq!(app.status.get(&new).unwrap().agent, "grok");
        assert_eq!(
            app.status
                .get(&src)
                .unwrap()
                .agent_session
                .as_ref()
                .unwrap()
                .session_id,
            "sess-grok"
        );
    }

    #[test]
    fn fork_from_mission_control_uses_the_agents_real_tab() {
        let _env = crate::persist::test_env("fork-pane-mission");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let source = app.layout().focus;
        {
            let status = app.status.get_mut(&source).unwrap();
            status.agent = "claude".into();
            status.agent_session = Some(AgentSession {
                agent: "claude".into(),
                session_id: "sess-mission-fork".into(),
            });
        }

        app.open_mission_control(0);
        assert!(app.active_is_mission());
        assert!(app.fork_pane(source), "Mission Control can fork its row");
        assert!(
            !app.active_is_mission(),
            "focus follows the fork's real tab"
        );
        let leaves = app.layout().leaves();
        assert_eq!(leaves.len(), 2);
        assert!(leaves.contains(&source));
        assert_ne!(app.layout().focus, source, "the fork is focused");
    }

    #[test]
    fn codex_pane_menu_offers_and_runs_native_fork() {
        let _env = crate::persist::test_env("fork-codex-pane-menu");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let src = app.layout().focus;
        let before = app.layout().len();
        {
            let st = app.status.get_mut(&src).unwrap();
            st.agent = "codex".into();
            st.agent_session = Some(AgentSession {
                agent: "codex".into(),
                session_id: "019c1234-abcd-7890-abcd-ef0123456789".into(),
            });
        }

        app.open_pane_menu(src, 1, 1);
        assert!(
            app.pane_menu_items().contains(&PaneMenuItem::ForkPane),
            "right-click menu exposes fork for Codex"
        );
        app.pane_menu_action(PaneMenuItem::ForkPane);

        assert_eq!(app.layout().len(), before + 1, "Codex fork opens a pane");
        let fork = app.layout().focus;
        assert_ne!(fork, src);
        assert_eq!(app.status.get(&fork).unwrap().agent, "codex");
    }

    #[test]
    fn codex_pane_menu_hides_fork_without_an_exact_session() {
        let _env = crate::persist::test_env("fork-codex-menu-unbound");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        app.status.get_mut(&pane).unwrap().agent = "codex".into();

        app.open_pane_menu(pane, 1, 1);

        assert!(
            !app.pane_menu_items().contains(&PaneMenuItem::ForkPane),
            "Codex needs the exact session bound to this pane before Fork is offered"
        );
    }

    #[test]
    fn sidebar_lists_scroll() {
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{MouseEvent, MouseEventKind};
        use ratatui::Terminal;

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        for _ in 0..9 {
            app.new_workspace(); // 10 workspaces — more than fit in a short sidebar
        }
        app.active_ws = 0;
        app.last_active_ws_shown = 0;

        let mut term = Terminal::new(TestBackend::new(80, 18)).unwrap();
        let mut draw = |app: &mut App| {
            term.draw(|f| crate::ui::render(f, app))
                .map(|_| ())
                .unwrap()
        };
        draw(&mut app);
        assert!(
            app.workspaces_area.height > 0,
            "the workspaces list was measured"
        );
        assert_eq!(app.workspaces_scroll, 0);

        let na = app.workspaces_area;
        let wheel = |app: &mut App, kind| {
            app.handle_event(AppEvent::Mouse(MouseEvent {
                kind,
                column: na.x + 2,
                row: na.y + 1,
                modifiers: KeyModifiers::NONE,
            }))
        };
        // Wheel down over the WORKSPACES list → it scrolls.
        assert!(wheel(&mut app, MouseEventKind::ScrollDown));
        assert!(wheel(&mut app, MouseEventKind::ScrollDown));
        draw(&mut app);
        assert_eq!(
            app.workspaces_scroll, 2,
            "wheel scrolled the workspaces list down"
        );
        // Wheel up past the top → clamps at 0.
        for _ in 0..5 {
            wheel(&mut app, MouseEventKind::ScrollUp);
        }
        draw(&mut app);
        assert_eq!(app.workspaces_scroll, 0, "scroll clamps at the top");
        // Selecting an off-screen workspace auto-reveals it.
        app.active_ws = 9;
        draw(&mut app);
        assert!(
            app.workspaces_scroll > 0,
            "the active workspace was scrolled into view"
        );
    }

    #[test]
    fn agent_menu_resumes_and_dismisses_a_session() {
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;

        let _env = crate::persist::test_env("agent-menu-resume-dismiss");

        let sess = |id: &str, p: &str| crate::agent::SessionInfo {
            agent: "claude".into(),
            session_id: id.into(),
            cwd: PathBuf::from(p),
            updated: std::time::SystemTime::now(),
        };
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.resumable = vec![sess("s0", "/p/a"), sess("s1", "/p/b")];
        app.agents_active_only = false; // show the resumable history

        let mut term = Terminal::new(TestBackend::new(80, 20)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        // Right-click the second session row → its normal actions plus the
        // workspace-scope toggle.
        let row = app.session_rects.iter().find(|(i, _)| *i == 1).unwrap().1;
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Right),
            column: row.x + 1,
            row: row.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(
            app.agent_menu.is_some(),
            "right-click opened the agent menu"
        );
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let items = &app.agent_menu.as_ref().unwrap().items;
        assert_eq!(
            items.len(),
            5,
            "session menu has Resume + Close + path + divider + workspace scope"
        );
        assert_eq!(items[0].0, AgentMenuItem::Resume);
        assert_eq!(items[2].0, AgentMenuItem::TogglePath);
        assert_eq!(items[3].0, AgentMenuItem::Divider);
        assert_eq!(items[4].0, AgentMenuItem::ToggleWorkspaceScope);
        let rendered = |term: &Terminal<TestBackend>| {
            term.backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };
        assert!(rendered(&term).contains("Show Workspace Only"));

        // The scope row describes the action that will be taken. Clicking it
        // persists the choice; reopening any AGENTS row offers the inverse.
        let scope = items[4].1;
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: scope.x + 1,
            row: scope.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(app.agents_this_workspace);
        app.flush_config_for_test(&_rx);
        assert!(crate::config::load().agents_this_workspace);
        app.open_agent_menu(AgentTarget::Session(1), row.x + 1, row.y);
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(rendered(&term).contains("Show All Workspaces"));
        app.agent_menu_action(AgentMenuItem::ToggleWorkspaceScope);
        assert!(!app.agents_this_workspace);

        // Reopen the row menu and click Close: the session leaves the list and
        // stays dismissed.
        app.open_agent_menu(AgentTarget::Session(1), row.x + 1, row.y);
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let close = app.agent_menu.as_ref().unwrap().items[1].1;
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: close.x + 1,
            row: close.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(app.agent_menu.is_none(), "menu closed after a click");
        assert!(
            app.resumable.iter().all(|s| s.session_id != "s1"),
            "session removed from the list"
        );
        assert!(
            app.dismissed_sessions.contains("s1"),
            "stays dismissed across rescans"
        );
    }

    #[test]
    fn settings_modal_interactions() {
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;

        // Isolate config I/O to a temp dir so this is deterministic.
        let _env = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("luvus-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::env::set_var("LUVUS_HOME", &tmp);

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();

        assert!(app.settings.is_none());
        app.open_settings();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert_eq!(app.settings_tab_rects.len(), 7, "seven tabs");
        assert!(
            !app.settings_ctl_rects.is_empty(),
            "the opening tab lists controls"
        );
        // Settings opens on General (the first tab); step to Theme for the
        // live-preview assertions below.
        assert_eq!(
            app.settings.as_ref().unwrap().tab,
            crate::app::SettingsTab::General
        );
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Tab,
            KeyModifiers::NONE,
        )));
        assert_eq!(
            app.settings.as_ref().unwrap().tab,
            crate::app::SettingsTab::Theme
        );
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let text: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("Settings") && text.contains("Theme") && text.contains("Agents"));

        // Moving the selection down live-applies the next theme.
        assert_eq!(app.config.theme, "quattro-rally");
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Down,
            KeyModifiers::NONE,
        )));
        assert_eq!(app.config.theme, crate::ui::theme::THEMES[1]); // next after noir

        let click = |app: &mut App, x, y| {
            app.handle_event(AppEvent::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            }));
        };
        // Click the Layout tab, then toggle "Pane titles". Its index is derived
        // from `layout_rows()` rather than hardcoded, so inserting a row above it
        // (e.g. Scrollback) can't silently point this test at the wrong control.
        let layout = app
            .settings_tab_rects
            .iter()
            .find(|(t, _)| *t == SettingsTab::Layout)
            .unwrap()
            .1;
        click(&mut app, layout.x + 1, layout.y);
        assert_eq!(app.settings.as_ref().unwrap().tab, SettingsTab::Layout);
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let before = app.config.layout.show_titles;
        let titles_idx = app
            .layout_rows()
            .iter()
            .position(|r| matches!(r, LayoutRow::PaneTitles))
            .expect("the Layout tab has a Pane titles row");
        let row = app
            .settings_ctl_rects
            .iter()
            .find(|(i, _)| *i == titles_idx)
            .unwrap()
            .1;
        click(&mut app, row.x + 2, row.y);
        assert_ne!(
            app.config.layout.show_titles, before,
            "click toggles pane titles"
        );

        // Esc closes.
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE,
        )));
        assert!(app.settings.is_none());

        std::env::remove_var("LUVUS_HOME");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ui_renders_in_the_selected_language() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let text = |term: &Terminal<TestBackend>| -> String {
            term.backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect()
        };

        // English baseline shows the English sidebar header.
        app.catalog = crate::i18n::by_code("en");
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(text(&term).contains("WORKSPACES"), "EN header");

        // A Latin language swaps the header text (ESPACIOS = WORKSPACES, contiguous).
        app.catalog = crate::i18n::by_code("es");
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let es = text(&term);
        assert!(es.contains("ESPACIOS"), "translated header appears");
        assert!(!es.contains("WORKSPACES"), "English header replaced");

        // CJK renders too (`工` = first char of the zh header). A wide char's
        // trailing cell is a space, so we check the lead glyph, not the pair.
        app.catalog = crate::i18n::by_code("zh");
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(text(&term).contains('工'), "CJK header renders");
    }

    #[test]
    fn modals_render_in_the_selected_language() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.catalog = crate::i18n::by_code("es");
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let text = |term: &Terminal<TestBackend>| -> String {
            term.backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect()
        };

        // The menu button (sidebar) is translated.
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(text(&term).contains("Menú"), "menu button translated");

        // The folder picker ("open new workspace" modal) is translated.
        app.open_folder_picker();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(
            text(&term).contains("Abrir esta carpeta"),
            "picker rows translated"
        );
        assert!(
            text(&term).contains("Abrir espacio"),
            "picker title translated"
        );
        app.close_folder_picker();

        // The cheat sheet grows with the command registry. Verify the translated
        // close label on whichever scroll page contains it, not just page one.
        app.help_open = true;
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let mut translated = text(&term).contains("Cerrar panel");
        for scroll in 1..=app.help_scroll_max {
            if translated {
                break;
            }
            app.help_scroll = scroll;
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
            translated = text(&term).contains("Cerrar panel");
        }
        assert!(translated, "cheat-sheet command labels translated");
    }

    #[test]
    fn settings_modal_widens_to_fit_wide_language_tabs() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        // Japanese tab labels (CJK, width-2) are wider than the old 74-col cap.
        app.catalog = crate::i18n::by_code("ja");
        app.open_settings();
        // A terminal with room: the modal must grow so all 7 tabs render (the
        // Language tab was previously clipped off the right edge).
        let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let modal = app.settings_modal_rect.expect("settings modal is rendered");
        assert_eq!(modal.height, 28, "the taller modal uses the available room");
        assert!(modal.width <= 120 && modal.right() <= 120);
        assert_eq!(
            app.settings_tab_rects.len(),
            7,
            "all 7 tabs render (none clipped)"
        );
        assert!(
            app.settings_tab_rects
                .iter()
                .any(|(t, _)| *t == SettingsTab::Language),
            "the Language tab is present"
        );

        // Small terminals still clamp the enlarged modal to the viewport.
        let mut narrow = Terminal::new(TestBackend::new(32, 12)).unwrap();
        narrow.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let modal = app.settings_modal_rect.expect("narrow settings modal");
        assert!(modal.width <= 32 && modal.height <= 12);
        assert!(modal.right() <= 32 && modal.bottom() <= 12);
    }

    #[test]
    fn settings_language_tab_swaps_catalog_and_persists() {
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;

        let _env = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("luvus-lang-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::env::set_var("LUVUS_HOME", &tmp);

        let (tx, _rx) = std::sync::mpsc::channel();
        // Wide enough that all 8 tabs render (Language is the last one).
        let mut app = App::new(120, 24, tx).unwrap();
        let mut term = Terminal::new(TestBackend::new(120, 24)).unwrap();
        app.open_settings();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert_eq!(app.config.language, "en");

        // Click the Language tab.
        let lang = app
            .settings_tab_rects
            .iter()
            .find(|(t, _)| *t == SettingsTab::Language)
            .unwrap()
            .1;
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: lang.x + 1,
            row: lang.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.settings.as_ref().unwrap().tab, SettingsTab::Language);
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        // Moving the selection picks the next language — applied live + persisted.
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Down,
            KeyModifiers::NONE,
        )));
        assert_ne!(
            app.config.language, "en",
            "a non-default language is selected"
        );
        assert_eq!(
            app.catalog.workspaces,
            crate::i18n::by_code(&app.config.language).workspaces,
            "catalog swapped live"
        );
        app.flush_config_for_test(&_rx);
        assert_eq!(
            crate::config::load().language,
            app.config.language,
            "persisted to config.json"
        );

        std::env::remove_var("LUVUS_HOME");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn arrow_keys_focus_panes_and_rebinding_works() {
        let _env = crate::persist::test_env("arrow-keys");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.last_pane_area = Rect::new(0, 0, 80, 24);

        // Split right (Ctrl+Space v) → focus moves to the new right pane.
        app.handle_event(key(' ', KeyModifiers::CONTROL));
        app.handle_event(key('v', KeyModifiers::NONE));
        let right = app.layout().focus;
        // Prefix + ← previews the left pane; Enter commits focus.
        app.handle_event(key(' ', KeyModifiers::CONTROL));
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Left,
            KeyModifiers::NONE,
        )));
        assert_eq!(app.mode, Mode::PaneNavigate);
        assert_eq!(app.layout().focus, right, "preview preserves real focus");
        let PaneNavigationTarget::Pane(left) = app.pane_navigation.unwrap().candidate else {
            panic!("left arrow previews a pane");
        };
        assert_ne!(left, right);
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_ne!(
            app.layout().focus,
            right,
            "Enter focused the previewed left pane"
        );

        // Rebind "New tab" from `c` to `t` through Settings → Keys.
        app.open_settings();
        app.handle_event(key('4', KeyModifiers::NONE)); // Keys tab (Theme/Layout/Notify/Keys)
        assert_eq!(app.settings.as_ref().unwrap().tab, SettingsTab::Keys);
        let idx = Cmd::ALL.iter().position(|c| *c == Cmd::NewTab).unwrap();
        if let Some(ui) = app.settings.as_mut() {
            ui.cursor = idx + crate::app::KEYS_HEADER_ROWS;
        }
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        ))); // capture
        assert!(app.settings.as_ref().unwrap().capturing);
        app.handle_event(key('t', KeyModifiers::NONE)); // bind to `t`
        assert!(!app.settings.as_ref().unwrap().capturing);
        assert_eq!(app.key_for(Cmd::NewTab), "t");
        app.close_settings();

        // `t` now makes a tab; the old `c` no longer does.
        let tabs = app.ws().tabs.len();
        app.handle_event(key(' ', KeyModifiers::CONTROL));
        app.handle_event(key('t', KeyModifiers::NONE));
        assert_eq!(app.ws().tabs.len(), tabs + 1, "rebound key works");
        app.handle_event(key(' ', KeyModifiers::CONTROL));
        app.handle_event(key('c', KeyModifiers::NONE));
        assert_eq!(app.ws().tabs.len(), tabs + 1, "old default freed");
    }

    #[test]
    fn settings_slider_arrows_step_both_ways() {
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;

        let _env = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("luvus-slider-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::env::set_var("LUVUS_HOME", &tmp);

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        app.open_settings(); // General
        for _ in 0..2 {
            app.handle_event(AppEvent::Key(KeyEvent::new(
                KeyCode::Tab,
                KeyModifiers::NONE,
            ))); // General → Theme → Layout
        }
        assert_eq!(
            app.settings.as_ref().unwrap().tab,
            crate::app::SettingsTab::Layout
        );
        let sidebar_width_row = app
            .layout_rows()
            .iter()
            .position(|row| matches!(row, crate::app::settings::LayoutRow::SidebarWidth))
            .expect("the Layout tab has a Left sidebar width row");
        app.settings.as_mut().unwrap().cursor = sidebar_width_row;
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let left = app
            .settings_arrow_rects
            .iter()
            .find(|(row, d, _)| *row == sidebar_width_row && *d < 0)
            .unwrap()
            .2;
        let right = app
            .settings_arrow_rects
            .iter()
            .find(|(row, d, _)| *row == sidebar_width_row && *d > 0)
            .unwrap()
            .2;
        let click = |app: &mut App, r: Rect| {
            app.handle_event(AppEvent::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: r.x,
                row: r.y,
                modifiers: KeyModifiers::NONE,
            }));
        };
        let start = app.sidebars.left.width;
        click(&mut app, left);
        assert!(
            app.sidebars.left.width < start,
            "left arrow decreases width"
        );
        let low = app.sidebars.left.width;
        click(&mut app, right);
        assert!(app.sidebars.left.width > low, "right arrow increases width");

        std::env::remove_var("LUVUS_HOME");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // The pane context menu keeps the running-command overlay available. The
    // command comes from the OS, not the screen, because an agent's own UI can
    // elide characters before they ever reach luvus.
    #[test]
    fn pane_menu_shows_the_real_running_command() {
        use ratatui::{backend::TestBackend, Terminal};
        let _env = crate::persist::test_env("cmd-inspect");
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();

        // Split first so this continues to exercise the same live child process
        // setup as the pane-title regression tests.
        app.split(Axis::Col);
        let id = app.layout().focus;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!remaining.is_zero(), "the split pane never became ready");
            match rx.recv_timeout(remaining) {
                Ok(AppEvent::PtyReady { id: ready, .. }) if ready == id => break,
                Ok(AppEvent::PtyExit(exited)) if exited == id => {
                    panic!("the split pane exited before becoming ready")
                }
                Ok(_) => {}
                Err(error) => panic!("the split pane never became ready: {error}"),
            }
        }
        // The right-click menu action remains the explicit path to inspection.
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(app.cmd_inspect.is_none());
        app.open_pane_menu(id, 1, 1);
        assert!(
            app.pane_menu_items().contains(&PaneMenuItem::RunningCmd),
            "the pane menu offers running-command inspection"
        );
        app.pane_menu_action(PaneMenuItem::RunningCmd);
        let c = app.cmd_inspect.as_ref().expect("the overlay opened");
        assert_eq!(c.pane, id);
        // The pane's own shell is the root of the tree, with its real argv.
        assert!(
            c.procs.first().is_some_and(|p| p.depth == 0),
            "the pane's shell is the root: {:?}",
            c.procs
        );
        // It renders, and any key dismisses it.
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        app.handle_event(key('q', KeyModifiers::NONE));
        assert!(app.cmd_inspect.is_none(), "any key closes the overlay");
    }

    #[test]
    fn working_agent_shows_filled_status() {
        use ratatui::{backend::TestBackend, Terminal};
        // Isolate `$LUVUS_HOME`: with the developer's real config a different
        // dock layout can push the AGENTS rows out of view, so the status is
        // never drawn and this fails depending on test order.
        let _env = crate::persist::test_env("spinner");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        // Make the default pane a working "claude" agent so it lists as active.
        let pid = *app.panes.keys().next().unwrap();
        let mut ps = PaneStatus::new("claude".into());
        ps.state = crate::ui::theme::State::Working;
        app.status.insert(pid, ps);

        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let rows = (0..buf.area.height)
            .map(|r| {
                (0..buf.area.width)
                    .map(|c| buf.cell((c, r)).map(|cell| cell.symbol()).unwrap_or(" "))
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(
            rows.iter()
                .any(|row| row.contains("● working") && row.contains("claude")),
            "a working agent shows a static filled status marker"
        );
    }

    // An agent that finishes a working stretch (Working → Idle) queues the
    // selected completion cue, whether or not its pane is focused.
    #[test]
    fn agent_finish_plays_sound() {
        let _env = crate::persist::test_env("chime");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        // The chime is optional: both sounds ship disabled.
        assert!(
            !app.config.notifications.sound_on_done && !app.config.notifications.sound_on_blocked,
            "sounds are off by default"
        );
        app.config.notifications.sound_on_done = true;

        let pid = *app.panes.keys().next().unwrap();
        let now = std::time::Instant::now() + std::time::Duration::from_millis(200);
        let mut ps = PaneStatus::new("claude".into());
        ps.state = crate::ui::theme::State::Working; // currently working
        ps.candidate = crate::ui::theme::State::Idle; // wants idle…
        ps.candidate_since = now - std::time::Duration::from_secs(5); // …and has held long enough
        ps.last_activity = now - std::time::Duration::from_secs(5); // quiet → classifies Idle
        ps.agent_session = Some(AgentSession {
            agent: "claude".into(),
            session_id: "s".into(),
        });
        app.status.insert(pid, ps);

        assert!(app.pending_sound.is_none());
        app.detect_tick(now);
        assert_eq!(
            app.pending_sound.map(|signal| signal.cue),
            Some(crate::sound::SoundCue::Done),
            "an agent finishing its working stretch plays the chime"
        );
    }

    // docs/07 regression: scrolling a pane back into history must never report
    // the agent as working. Scrollback preserves the spinner / "esc to interrupt"
    // frames of earlier turns, so reading the *scrolled* viewport made an idle
    // agent flip to Working the moment the user scrolled up to read something.
    #[test]
    fn scrolling_back_does_not_read_as_working() {
        use crate::ui::theme::State;
        let _env = crate::persist::test_env("scroll-state");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let id = app.layout().focus;

        // An earlier turn printed a spinner + interrupt hint; it has long since
        // scrolled off, and the live screen is a quiet prompt.
        if let Some(p) = app.panes.get(&id) {
            if let Ok(mut e) = p.engine.lock() {
                e.advance("⠹ Thinking… (esc to interrupt)\r\n".as_bytes());
                for i in 0..60 {
                    e.advance(format!("output line {i}\r\n").as_bytes());
                }
                e.advance(b"$ \r\n");
            }
        }
        {
            let s = app.status.get_mut(&id).unwrap();
            s.agent = "claude".into();
            s.state = State::Idle;
            s.last_activity = std::time::Instant::now() - Duration::from_secs(5);
        }
        let t0 = std::time::Instant::now();
        app.detect_tick(t0);
        assert_eq!(
            app.status.get(&id).unwrap().state,
            State::Idle,
            "a quiet agent starts idle"
        );

        // Scroll up until that old marker is genuinely back on screen.
        if let Some(p) = app.panes.get(&id) {
            p.scroll(60);
        }
        app.detection_dirty.insert(id);
        let visible = app
            .panes
            .get(&id)
            .and_then(|p| p.engine.lock().ok().map(|e| e.visible_rows().join("\n")))
            .unwrap_or_default();
        assert!(
            visible.contains("esc to interrupt"),
            "precondition: the stale marker is visible in the scrolled viewport"
        );

        // It is on screen, but it is history — the agent is still idle.
        app.detect_tick(t0 + Duration::from_millis(200));
        assert_eq!(
            app.status.get(&id).unwrap().state,
            State::Idle,
            "scrolling into history must not report the agent as working"
        );
    }

    // docs/07 regression: switching tabs / clicking into an agent pane makes the
    // agent repaint, and that repaint rarely contains the agent's own name. The
    // pane's identity has to stay sticky, or it gets re-classified as a plain
    // shell and the repaint's output reads as "working".
    #[test]
    fn repaint_without_the_agent_name_stays_idle() {
        use crate::ui::theme::State;
        let _env = crate::persist::test_env("repaint-identity");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let id = app.layout().focus;

        // The pane is a known agent (as a hook or disk discovery would bind it)…
        {
            let s = app.status.get_mut(&id).unwrap();
            s.agent = "claude".into();
            s.state = State::Idle;
        }
        // …and it repaints a prompt box that never says "claude" and has no
        // working marker — exactly what a tab switch produces.
        if let Some(p) = app.panes.get(&id) {
            if let Ok(mut e) = p.engine.lock() {
                let mut buf = vec![b'\n'; 20];
                buf.extend_from_slice(b"> \r\n  ? for shortcuts\r\n");
                e.advance(&buf);
            }
        }
        let now = std::time::Instant::now();
        app.status.get_mut(&id).unwrap().last_activity = now; // the repaint is output

        app.detect_tick(now);
        assert_eq!(
            app.status.get(&id).unwrap().state,
            State::Idle,
            "a repaint must not read as the agent working"
        );
        assert_eq!(
            app.status.get(&id).unwrap().agent,
            "claude",
            "and the pane keeps its identity"
        );
    }

    // docs/07: the same recent output reads Idle while the user is typing (echo)
    // but Working when the agent is generating (no recent input).
    #[test]
    fn typing_is_not_mistaken_for_agent_working() {
        use crate::ui::theme::State;
        let _env = crate::persist::test_env("typing");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let id = app.layout().focus;
        let now = std::time::Instant::now() + std::time::Duration::from_millis(200);

        // There is recent output on the pane either way (fresh last_activity).
        app.status.get_mut(&id).unwrap().state = State::Idle;
        app.status.get_mut(&id).unwrap().last_activity = now;

        // The user just typed: the recent output is keystroke echo → stays Idle.
        app.status.get_mut(&id).unwrap().last_input = now;
        app.detection_dirty.insert(id);
        app.detect_tick(now);
        assert_eq!(
            app.status.get(&id).unwrap().state,
            State::Idle,
            "typing echo must not read as agent working"
        );

        // No recent input: the same fresh output is the agent generating → Working.
        let later = now + std::time::Duration::from_millis(150);
        app.status.get_mut(&id).unwrap().last_activity = later;
        app.status.get_mut(&id).unwrap().last_input = now - std::time::Duration::from_secs(5);
        app.detection_dirty.insert(id);
        app.detect_tick(later);
        assert_eq!(
            app.status.get(&id).unwrap().state,
            State::Working,
            "output without recent typing is the agent working"
        );
    }

    // docs/07: switching to a tab whose panes resize repaints the agent; that
    // burst must not flip an idle pane to a lingering "working". Detection is
    // frozen for `RESIZE_GRACE` after a resize, then resumes normally.
    #[test]
    fn resize_grace_expiry_wakes_and_reclassifies_once() {
        use crate::ui::theme::State;
        let _env = crate::persist::test_env("resize-grace");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let id = app.layout().focus;
        let t0 = std::time::Instant::now() + std::time::Duration::from_millis(200);

        // Recent output, no recent typing → the pane *wants* Working, but it was
        // just resized (switched into this tab), so it's inside the grace window.
        {
            let s = app.status.get_mut(&id).unwrap();
            s.state = State::Idle;
            s.last_activity = t0;
            s.last_input = t0 - std::time::Duration::from_secs(5);
            s.last_resize = Some(t0);
        }
        app.detection_dirty.insert(id);
        app.detect_tick(t0);
        assert_eq!(
            app.status.get(&id).unwrap().state,
            State::Idle,
            "a repaint right after a resize must not flip the pane to working"
        );

        let considered = app.detection_panes_considered;

        // Past the grace window the same reading commits normally.
        let t1 = t0 + RESIZE_GRACE + std::time::Duration::from_millis(150);
        {
            let s = app.status.get_mut(&id).unwrap();
            s.last_activity = t1;
            s.last_input = t1 - std::time::Duration::from_secs(5);
        }
        assert_eq!(
            app.next_runtime_deadline(t1, false),
            Some(t1),
            "expired resize grace is a due event even without a TUI"
        );
        app.detect_tick(t1);
        assert_eq!(
            app.status.get(&id).unwrap().state,
            State::Working,
            "once the grid settles, a genuinely active pane reads working again"
        );
        assert_eq!(app.status.get(&id).unwrap().last_resize, None);
        assert_eq!(app.detection_panes_considered, considered + 1);
    }

    // docs/29: config with no `sidebars` migrates to today's default layout.
    #[test]
    fn sidebars_migrate_from_legacy_width() {
        let cfg = crate::config::Config {
            sidebars: None,
            sidebar_width: 30,
            ..Default::default()
        };
        let s = cfg.sidebars();
        assert!(s.left.visible);
        assert_eq!(s.left.width, 30, "migration carries the legacy width");
        assert_eq!(s.left.docks, vec!["workspaces", "agents"]);
        assert!(!s.right.visible);
        assert!(s.right.docks.is_empty());
    }

    // docs/29 DOCK-3/4: move a built-in dock across sides, then push + retire a
    // module dock — the layout and cache track it.
    #[test]
    fn docks_move_and_module_dock_lifecycle() {
        let _env = crate::persist::test_env("docks");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        assert_eq!(
            app.sidebars.left.docks,
            vec![DockKind::Workspaces, DockKind::Agents]
        );
        assert!(app.sidebars.right.docks.is_empty());

        // Move Agents to the right sidebar (as the settings tab does).
        app.move_dock(&DockKind::Agents, Side::Right);
        assert_eq!(app.sidebars.left.docks, vec![DockKind::Workspaces]);
        assert_eq!(app.sidebars.right.docks, vec![DockKind::Agents]);
        assert!(
            app.config.sidebars.is_some(),
            "the move persisted to config"
        );

        // A module pushes a dock: it caches + auto-mounts on the requested side.
        let k = DockKind::Module("mod:status".into());
        app.push_module_dock(
            "mod:status",
            Some("Status".into()),
            Side::Right,
            vec![DockRow {
                text: "build ok".into(),
                dot: Some("done".into()),
                tone: None,
                spans: Vec::new(),
                action: None,
                value: None,
                menu: Vec::new(),
            }],
        );
        assert_eq!(app.sidebars.side_of(&k), Some(Side::Right));
        assert_eq!(app.dock_label(&k), "Status");

        // Retiring the module removes its dock + cache.
        app.remove_module_docks(&["mod:status".into()]);
        assert_eq!(app.sidebars.side_of(&k), None);
        assert!(!app.module_docks.contains_key("mod:status"));
    }

    // docs/29: a sidebar holds at most MAX_DOCKS_PER_SIDE docks. A move onto a
    // full side is rejected (the dock keeps its spot), and an over-full config is
    // truncated to "off" on load.
    #[test]
    fn sidebar_dock_cap_is_enforced() {
        let _env = crate::persist::test_env("dock-cap");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();

        // Fill the left side to the cap: workspaces, agents, files.
        assert!(app.move_dock(&DockKind::Files, Side::Left));
        assert_eq!(app.sidebars.left.docks.len(), MAX_DOCKS_PER_SIDE);

        // A module dock now can't auto-mount onto the full left side — it stays off.
        let m = DockKind::Module("mod:x".into());
        app.push_module_dock("mod:x", None, Side::Left, Vec::new());
        assert_eq!(app.sidebars.side_of(&m), None, "no room → dock stays off");

        // Put it on the right, then try to move it onto the full left: rejected,
        // and it keeps its right-hand spot.
        assert!(app.move_dock(&m, Side::Right));
        assert!(
            !app.move_dock(&m, Side::Left),
            "moving onto a full side is rejected"
        );
        assert_eq!(
            app.sidebars.side_of(&m),
            Some(Side::Right),
            "the rejected dock keeps its original side"
        );
        assert_eq!(app.sidebars.left.docks.len(), MAX_DOCKS_PER_SIDE);

        // A config with more than the cap on one side truncates the overflow off.
        let cfg = crate::config::SidebarsConfig {
            left: crate::config::SideConfig {
                visible: true,
                width: 26,
                docks: vec![
                    "workspaces".into(),
                    "agents".into(),
                    "files".into(),
                    "mod:y".into(),
                ],
                dock_weights: Vec::new(),
            },
            right: crate::config::SideConfig {
                visible: false,
                width: 26,
                docks: Vec::new(),
                dock_weights: Vec::new(),
            },
            files_side: None,
        };
        let sidebars = Sidebars::from_config(&cfg);
        assert_eq!(
            sidebars.left.docks.len(),
            MAX_DOCKS_PER_SIDE,
            "load truncates the over-cap side"
        );
        assert!(
            !sidebars.left.has(&DockKind::Module("mod:y".into())),
            "the overflow dock is dropped to off"
        );
    }

    // Regression the cap could introduce: cycling (Enter) a dock whose next side is
    // full must skip to the next state, not get stuck. Left dock + full Right → Off.
    #[test]
    fn dock_cycle_skips_a_full_side() {
        use crate::app::settings::{LayoutRow, SettingsTab, SettingsUi};
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let _env = crate::persist::test_env("dock-cycle");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();

        // Left = [workspaces]; Right = [agents, files, mod:a] (full).
        app.move_dock(&DockKind::Agents, Side::Right);
        app.move_dock(&DockKind::Files, Side::Right);
        app.push_module_dock("mod:a", None, Side::Right, Vec::new());
        assert_eq!(app.sidebars.right.docks.len(), MAX_DOCKS_PER_SIDE);
        assert_eq!(app.sidebars.left.docks, vec![DockKind::Workspaces]);

        // Put the cursor on the Workspaces dock row and press Enter (cycle).
        let idx = app
            .layout_rows()
            .iter()
            .position(|r| matches!(r, LayoutRow::Dock(k) if *k == DockKind::Workspaces))
            .unwrap();
        app.settings = Some(SettingsUi {
            tab: SettingsTab::Layout,
            cursor: idx,
            prefix_candidate: None,
            list_scroll: 0,
            capturing: false,
        });
        app.handle_settings_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        // Right was full, so the cycle skipped it and went straight to off — the
        // dock is not stuck on the left.
        assert_eq!(
            app.sidebars.side_of(&DockKind::Workspaces),
            None,
            "a Left dock cycles to off when the Right side is full"
        );
    }

    // docs/29 DOCK-2: with a dock on the right sidebar, it draws on the right and
    // the panes still keep at least 24 columns.
    #[test]
    fn right_sidebar_draws_and_guards_panes() {
        use ratatui::{backend::TestBackend, Terminal};
        let _env = crate::persist::test_env("rsb");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.move_dock(&DockKind::Agents, Side::Right);
        app.sidebars.right.visible = true;

        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        assert!(
            app.agents_area.x > 60,
            "agents dock drawn on the right half"
        );
        assert!(
            app.last_pane_area.width >= 24,
            "panes keep at least 24 columns"
        );
    }

    // docs/54 MC-1: Mission Control opens as a dashboard tab, lists the node's
    // live agents, renders them, and Enter jumps back to the agent's pane.
    #[test]
    /// Every dashboard must survive a hostile terminal. Mission Control lays its
    /// rows out in fixed-width columns, which is exactly the shape that panics on
    /// a subtract-overflow when the pane is narrower than the columns assume — so
    /// render each dashboard, and a file view, from tiny up to wide.
    fn dashboards_render_at_extreme_sizes() {
        use ratatui::{backend::TestBackend, Terminal};
        let _env = crate::persist::test_env("dash-sizes");
        for (w, h) in [
            (20u16, 6u16),
            (24, 8),
            (40, 10),
            (60, 5),
            (80, 24),
            (200, 60),
        ] {
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut app = App::new(w.max(20), h.max(5), tx).unwrap();
            let focus = app.layout().focus;
            if let Some(st) = app.status.get_mut(&focus) {
                st.agent = "claude".into();
            }

            app.open_mission_control(0);
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

            app.open_orch_board();
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

            // …and with a sidebar hidden, which changes every width downstream.
            app.sidebars.left.visible = false;
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
            app.sidebars.right.visible = false;
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        }
    }

    #[test]
    fn mission_control_lists_agents_and_jumps() {
        use crate::mission::MissionRow;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use ratatui::{backend::TestBackend, Terminal};
        let _env = crate::persist::test_env("mission");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let agent_pane = app.layout().focus;
        let agent_tab = app.ws().active_tab;
        app.status.get_mut(&agent_pane).unwrap().agent = "claude".into();

        // Open Mission Control for the node (the right-click menu action).
        app.open_mission_control(0);
        assert!(app.active_is_mission(), "the mission tab is focused");
        assert_ne!(
            app.ws().active_tab,
            agent_tab,
            "it opened as a new dashboard tab"
        );

        // It lists the live agent.
        let rows = app.build_mission_rows();
        assert_eq!(rows.len(), 1, "one agent row");
        assert_eq!(rows[0].agent, "claude");
        assert_eq!(rows[0].row, MissionRow::Live(agent_pane));

        // It renders with the title and the agent visible.
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let text: String = (0..buf.area.height)
            .flat_map(|r| {
                (0..buf.area.width)
                    .map(move |c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
            })
            .collect();
        assert!(
            text.contains("Mission Control"),
            "the dashboard title shows"
        );
        assert!(text.contains("BETA"), "the dashboard beta badge shows");
        assert!(text.contains("claude"), "the agent row shows");

        // ⏎ jumps back to the agent's pane (leaving the dashboard).
        app.handle_mission_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!app.active_is_mission(), "jumped off the dashboard");
        assert_eq!(app.ws().active_tab, agent_tab, "landed on the agent's tab");
        assert_eq!(app.layout().focus, agent_pane, "focused the agent's pane");
    }

    #[test]
    fn mission_usage_refresh_is_demand_driven() {
        use ratatui::crossterm::event::{
            KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use ratatui::{backend::TestBackend, Terminal};

        let _env = crate::persist::test_env("mission-demand-refresh");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let normal_tab = app.ws().active_tab;
        app.open_mission_control(0);
        let mission_tab = app.ws().active_tab;
        assert!(
            app.mission_usage_requested.is_some(),
            "opening requests one refresh"
        );

        app.sync_mission_usage_visibility();
        app.mission_usage_requested = None; // simulate the worker consuming it
        app.sync_mission_usage_visibility();
        assert!(
            app.mission_usage_requested.is_none(),
            "remaining on Mission Control does not poll"
        );

        app.handle_mission_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
        assert!(
            app.mission_usage_requested.is_some(),
            "r requests a refresh"
        );

        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let refresh = app
            .mission_refresh_rect
            .expect("wide dashboard exposes refresh button");
        app.mission_usage_requested = None;
        app.handle_event(crate::event::AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: refresh.x,
            row: refresh.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(
            app.mission_usage_requested.is_some(),
            "click requests a refresh"
        );

        app.mission_usage_requested = None;
        app.focus_tab(normal_tab).unwrap();
        app.sync_mission_usage_visibility();
        app.focus_tab(mission_tab).unwrap();
        app.sync_mission_usage_visibility();
        assert!(
            app.mission_usage_requested.is_some(),
            "returning to Mission Control requests one fresh snapshot"
        );
    }

    #[test]
    fn scoped_mission_usage_refresh_preserves_other_workspace_cache_entries() {
        let _env = crate::persist::test_env("mission-scoped-cache");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let first = crate::mission::UsageKey::new("codex", "first");
        let second = crate::mission::UsageKey::new("claude", "second");
        let first_cwd = app.workspaces[0].cwd.clone();
        let second_cwd = crate::persist::config_dir().join("second-workspace");
        app.workspaces.push(Workspace {
            id: crate::ids::public_id("workspace"),
            name: "second".into(),
            cwd: second_cwd.clone(),
            branch: None,
            git_ahead_behind: None,
            worktree: None,
            tabs: vec![Tab::panes(TileLayout::new(PaneId::alloc()))],
            active_tab: 0,
            pinned: false,
        });
        app.resumable.extend([
            crate::agent::SessionInfo {
                agent: first.agent.clone(),
                session_id: first.session_id.clone(),
                cwd: first_cwd,
                updated: std::time::SystemTime::now(),
            },
            crate::agent::SessionInfo {
                agent: second.agent.clone(),
                session_id: second.session_id.clone(),
                cwd: second_cwd,
                updated: std::time::SystemTime::now(),
            },
        ]);
        let original = std::time::SystemTime::UNIX_EPOCH;
        let refreshed = original + std::time::Duration::from_secs(1);
        app.agent_usage.insert(
            first.clone(),
            crate::mission::AgentUsage {
                tokens_in: 1,
                ..Default::default()
            },
        );
        app.agent_usage.insert(
            second.clone(),
            crate::mission::AgentUsage {
                tokens_in: 2,
                ..Default::default()
            },
        );
        app.usage_mtimes.insert(first.clone(), original);
        app.usage_mtimes.insert(second.clone(), original);

        app.handle_event(crate::event::AppEvent::UsageScanned {
            request: crate::mission::MissionUsageRequest {
                id: 0,
                scope: crate::mission::MissionScope::Workspace,
                workspace: 0,
                workspace_id: None,
            },
            scanned: vec![first.clone()],
            usage: [(
                first.clone(),
                crate::mission::AgentUsage {
                    tokens_in: 3,
                    ..Default::default()
                },
            )]
            .into(),
            mtimes: [(first.clone(), refreshed)].into(),
            report_owned: Vec::new(),
        });
        assert_eq!(app.agent_usage[&first].tokens_in, 3);
        assert_eq!(app.agent_usage[&second].tokens_in, 2);
        assert_eq!(app.usage_mtimes[&second], original);
        let rows = app.build_mission_rows_for(crate::mission::MissionScope::All, 0);
        assert_eq!(rows.len(), 2);
        assert!(rows
            .iter()
            .any(|row| row.usage.as_ref().is_some_and(|usage| usage.tokens_in == 2)));

        app.handle_event(crate::event::AppEvent::UsageScanned {
            request: crate::mission::MissionUsageRequest {
                id: 0,
                scope: crate::mission::MissionScope::All,
                workspace: 0,
                workspace_id: None,
            },
            scanned: vec![first.clone()],
            usage: [(first.clone(), app.agent_usage[&first].clone())].into(),
            mtimes: [(first.clone(), refreshed)].into(),
            report_owned: Vec::new(),
        });
        assert!(app.agent_usage.contains_key(&first));
        assert!(!app.agent_usage.contains_key(&second));
        assert!(!app.usage_mtimes.contains_key(&second));
    }

    #[test]
    fn all_workspace_mission_scope_ignores_a_stale_anchor() {
        let _env = crate::persist::test_env("mission-all-stale-anchor");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let pane = app.layout().focus;
        app.status.get_mut(&pane).unwrap().agent = "codex".into();

        assert_eq!(
            app.build_mission_rows_for(crate::mission::MissionScope::All, usize::MAX)
                .len(),
            1
        );
        app.request_mission_usage_refresh_for(crate::mission::MissionScope::All, usize::MAX);
        assert_eq!(
            app.mission_usage_requested,
            Some(crate::mission::MissionUsageRequest {
                id: 1,
                scope: crate::mission::MissionScope::All,
                workspace: usize::MAX,
                workspace_id: None,
            })
        );
    }

    #[test]
    fn mission_usage_refreshes_when_switching_between_workspace_dashboards() {
        let _env = crate::persist::test_env("mission-workspace-refresh");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let second = PaneId::alloc();
        app.workspaces.push(Workspace {
            id: crate::ids::public_id("workspace"),
            name: "beta".into(),
            cwd: PathBuf::from("/tmp/luvus-mission-beta"),
            branch: None,
            git_ahead_behind: None,
            worktree: None,
            tabs: vec![Tab::panes(TileLayout::new(second))],
            active_tab: 0,
            pinned: false,
        });

        app.open_mission_control(0);
        app.open_mission_control(1);
        app.sync_mission_usage_visibility();
        app.mission_usage_requested = None;

        app.active_ws = 0;
        app.sync_mission_usage_visibility();

        assert!(
            app.mission_usage_requested.is_some(),
            "switching directly to another workspace dashboard requests fresh usage"
        );
    }

    #[test]
    fn mission_control_scope_tabs_include_every_workspace_without_row_clicks() {
        use crate::mission::{MissionRow, MissionScope};
        use ratatui::crossterm::event::{
            KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use ratatui::{backend::TestBackend, Terminal};

        let _env = crate::persist::test_env("mission-scope");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let first = app.layout().focus;
        app.workspaces[0].name = "alpha".into();
        app.status.get_mut(&first).unwrap().agent = "claude".into();

        let second = PaneId::alloc();
        let mut second_status = PaneStatus::new("codex".into());
        second_status.agent_session = Some(AgentSession {
            agent: "codex".into(),
            session_id: "beta-session".into(),
        });
        app.status.insert(second, second_status);
        app.workspaces.push(Workspace {
            id: crate::ids::public_id("workspace"),
            name: "beta".into(),
            cwd: PathBuf::from("/tmp/luvus-mission-beta"),
            branch: None,
            git_ahead_behind: None,
            worktree: None,
            tabs: vec![Tab::panes(TileLayout::new(second))],
            active_tab: 0,
            pinned: false,
        });

        app.open_mission_control(0);
        assert_eq!(app.mission_scope, MissionScope::Workspace);
        assert_eq!(app.build_mission_rows().len(), 1, "current workspace only");

        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let all = app
            .mission_scope_rects
            .iter()
            .find(|(scope, _)| *scope == MissionScope::All)
            .expect("all-workspaces scope tab is rendered")
            .1;
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: all.x + 1,
            row: all.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.mission_scope, MissionScope::All);
        let rows = app.build_mission_rows();
        assert_eq!(rows.len(), 2, "both workspaces contribute agents");
        assert!(rows.iter().any(|row| {
            row.row == MissionRow::Live(second) && row.location.starts_with("beta · t1")
        }));

        app.handle_mission_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(
            app.mission_scope,
            MissionScope::Workspace,
            "Tab provides a keyboard equivalent"
        );
    }

    // docs/54 MC-2/MC-4: live rows carry cached usage (tokens/cost/context), and
    // the node's resumable on-disk sessions appear as their own rows.
    #[test]
    fn mission_control_shows_usage_and_resumables() {
        use crate::mission::{AgentUsage, MissionRow};
        let _env = crate::persist::test_env("mission-usage");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let pane = app.layout().focus;
        let node_cwd = app.ws().cwd.clone();
        {
            let s = app.status.get_mut(&pane).unwrap();
            s.agent = "claude".into();
            s.agent_session = Some(AgentSession {
                agent: "claude".into(),
                session_id: "live-1".into(),
            });
        }
        // Seed the usage cache (what the async scan produces), keyed by agent and
        // session id.
        app.agent_usage.insert(
            crate::mission::UsageKey::new("claude", "live-1"),
            AgentUsage {
                model: "claude-opus-4-8".into(),
                tokens_in: 4000,
                tokens_out: 1200,
                cache: 300,
                context: Some(0.9),
                cost: Some(0.12),
            },
        );
        // A resumable session in the same node, with historical usage.
        app.resumable = vec![crate::agent::SessionInfo {
            agent: "claude".into(),
            session_id: "resume-1".into(),
            cwd: node_cwd,
            updated: std::time::SystemTime::now(),
        }];
        app.agent_usage.insert(
            crate::mission::UsageKey::new("claude", "resume-1"),
            AgentUsage {
                model: "claude-sonnet-4".into(),
                tokens_in: 1000,
                tokens_out: 200,
                cache: 0,
                context: Some(0.3),
                cost: Some(0.02),
            },
        );
        app.open_mission_control(0);
        let rows = app.build_mission_rows();

        let live = rows
            .iter()
            .find(|r| matches!(r.row, MissionRow::Live(_)))
            .expect("a live row");
        assert_eq!(
            live.usage.as_ref().and_then(|u| u.cost),
            Some(0.12),
            "the live row carries its cached cost"
        );
        let res = rows
            .iter()
            .find(|r| matches!(r.row, MissionRow::Session(_)))
            .expect("a resumable row");
        assert!(res.resumable, "flagged resumable");
        assert_eq!(res.agent, "claude");
        assert_eq!(
            res.usage.as_ref().and_then(|u| u.cost),
            Some(0.02),
            "the resumable row carries its historical cost"
        );

        // Render the dashboard and confirm the full command deck draws: agent
        // sessions, selected agent, status summary, and model-spend telemetry.
        {
            use ratatui::{backend::TestBackend, Terminal};
            let mut term = Terminal::new(TestBackend::new(140, 30)).unwrap();
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
            let buf = term.backend().buffer();
            let text: String = (0..buf.area.height)
                .flat_map(|r| {
                    (0..buf.area.width)
                        .map(move |c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
                })
                .collect();
            assert!(text.contains("AGENT SESSIONS"), "the agent panel draws");
            assert!(text.contains("LOCATION"), "the table location header draws");
            assert!(text.contains("TOKENS"), "the table usage header draws");
            assert!(
                text.contains("SELECTED AGENT"),
                "the selected-agent panel draws"
            );
            assert!(
                text.contains("COST BY MODEL"),
                "the model-spend panel draws"
            );
            assert!(text.contains("AGENT STATUS"), "the state panel draws");
            assert!(text.contains('█'), "a telemetry bar draws");
        }

        let wide_second_row = app
            .mission_row_rects
            .iter()
            .find_map(|(index, rect)| (*index == 1).then_some(*rect))
            .expect("wide dashboard exposes the second session row");
        app.handle_event(crate::event::AppEvent::Mouse(
            ratatui::crossterm::event::MouseEvent {
                kind: ratatui::crossterm::event::MouseEventKind::Down(
                    ratatui::crossterm::event::MouseButton::Left,
                ),
                column: wide_second_row.x.saturating_add(1),
                row: wide_second_row.y,
                modifiers: KeyModifiers::NONE,
            },
        ));
        assert_eq!(app.mission_cursor, 1, "wide row click selects the session");
        app.mission_cursor = 0;

        // A narrow terminal falls back to a full-width, single-column agent list.
        {
            use ratatui::{backend::TestBackend, Terminal};
            let mut term = Terminal::new(TestBackend::new(60, 18)).unwrap();
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
            let buf = term.backend().buffer();
            let text: String = (0..buf.area.height)
                .flat_map(|r| {
                    (0..buf.area.width)
                        .map(move |c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
                })
                .collect();
            assert!(text.contains("AGENT SESSIONS"), "compact agent panel draws");
        }

        // A plain click selects the exact rendered row without activating it.
        // Enter remains the explicit open/resume action.
        let active_tab = app.ws().active_tab;
        app.mission_cursor = 0;
        let second_row = app
            .mission_row_rects
            .iter()
            .find_map(|(index, rect)| (*index == 1).then_some(*rect))
            .expect("second visible session row has a hit target");
        app.handle_event(crate::event::AppEvent::Mouse(
            ratatui::crossterm::event::MouseEvent {
                kind: ratatui::crossterm::event::MouseEventKind::Down(
                    ratatui::crossterm::event::MouseButton::Left,
                ),
                column: second_row.x.saturating_add(1),
                row: second_row.y,
                modifiers: KeyModifiers::NONE,
            },
        ));
        assert!(app.active_is_mission(), "click stays in Mission Control");
        assert_eq!(
            app.ws().active_tab,
            active_tab,
            "click does not open a pane"
        );
        assert_eq!(app.mission_cursor, 1, "click selects the rendered row");

        // The detail overlay opens on `o` and closes on esc. (`render` publishes
        // `mission_rows`, so it's set now.)
        app.handle_mission_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE));
        assert!(app.mission_detail.is_some(), "detail overlay opened");
        app.handle_mission_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.mission_detail.is_none(), "detail overlay closed");
    }

    // docs/54: a blocked agent shows what it's waiting on, and the inline answer
    // input captures typing (including keys that are otherwise row shortcuts).
    #[test]
    fn mission_control_blocked_hint_and_answer_input() {
        use crate::ui::theme::State;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let _env = crate::persist::test_env("mission-answer");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let pane = app.layout().focus;
        {
            let s = app.status.get_mut(&pane).unwrap();
            s.agent = "claude".into();
            s.state = State::Blocked;
            s.blocked_hint = Some("Do you want to proceed? (y/n)".into());
        }
        app.open_mission_control(0);
        app.mission_rows = app.build_mission_rows();
        assert_eq!(
            app.mission_rows[0].blocked_hint.as_deref(),
            Some("Do you want to proceed? (y/n)"),
            "the row carries the blocking prompt"
        );

        // Render the tab with both overlays open + a budget set (exercises the
        // blocked-hint row, the detail modal, the answer input, and the header).
        {
            use ratatui::{backend::TestBackend, Terminal};
            app.config.mission_budget = Some(1.0);
            app.mission_detail = Some(0);
            app.mission_answer = Some("hi".into());
            let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
            app.mission_detail = None;
            app.mission_answer = None;
        }

        let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
        // `a` opens the inline answer input.
        app.mission_cursor = 0;
        app.handle_mission_key(key(KeyCode::Char('a')));
        assert_eq!(
            app.mission_answer.as_deref(),
            Some(""),
            "answer input opened"
        );
        // While answering, ordinary shortcut keys are typed, not acted on: `q`
        // types a q rather than closing the tab.
        app.handle_mission_key(key(KeyCode::Char('q')));
        app.handle_mission_key(key(KeyCode::Char('!')));
        assert_eq!(app.mission_answer.as_deref(), Some("q!"));
        assert!(app.active_is_mission(), "still on the mission tab");
        // Enter sends it and closes the input.
        app.handle_mission_key(key(KeyCode::Enter));
        assert!(app.mission_answer.is_none(), "answer sent, input closed");

        // `x` closes the selected live agent's pane.
        app.mission_rows = app.build_mission_rows();
        app.handle_mission_key(key(KeyCode::Char('x')));
        assert!(!app.panes.contains_key(&pane), "x closed the agent's pane");
    }

    // The Shell picker is Windows-only (control row 5 doesn't exist elsewhere).
    #[cfg(windows)]
    #[test]
    fn settings_shell_choice_cycles_and_persists() {
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;

        let _env = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("luvus-shell-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::env::set_var("LUVUS_HOME", &tmp);

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        app.open_settings();
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char('2'),
            KeyModifiers::NONE,
        ))); // Layout
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        assert_eq!(app.config.shell, "default");
        // The Shell row (control index 5) cycles forward on click.
        let row = app
            .settings_ctl_rects
            .iter()
            .find(|(i, _)| *i == 5)
            .unwrap()
            .1;
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: row.x + 2,
            row: row.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert_ne!(
            app.config.shell, "default",
            "clicking the Shell row cycles it"
        );
        // …and the choice is persisted.
        assert_eq!(crate::config::load().shell, app.config.shell);

        std::env::remove_var("LUVUS_HOME");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn blocked_transition_plays_sound_when_enabled() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let id = app.layout().focus;
        // Drive the pane's screen to a permission prompt so detection sees
        // Blocked. Newlines push it to the bottom rows that detection scans.
        if let Some(p) = app.panes.get(&id) {
            if let Ok(mut e) = p.engine.lock() {
                let mut buf = vec![b'\n'; 30];
                buf.extend_from_slice(b"Do you want to proceed? (y/n) ");
                e.advance(&buf);
            }
        }
        // The chime only rings for agent panes.
        app.status.get_mut(&id).unwrap().agent_session = Some(AgentSession {
            agent: "claude".into(),
            session_id: "s".into(),
        });

        // Successive ticks must each clear the detection cadence gate (~100ms),
        // so drive them with explicitly advancing instants.
        let t0 = std::time::Instant::now();

        // Off by default: the same transition stays silent.
        app.status.get_mut(&id).unwrap().state = State::Idle;
        app.detect_tick(t0);
        assert!(
            app.pending_sound.is_none(),
            "sound on blocked is off by default"
        );

        // Enabled → a transition to Blocked rings once…
        app.config.notifications.sound_on_blocked = true;
        app.status.get_mut(&id).unwrap().state = State::Idle; // re-run the transition
        app.detect_tick(t0 + Duration::from_millis(200));
        assert_eq!(
            app.pending_sound.map(|signal| signal.cue),
            Some(crate::sound::SoundCue::Blocked),
            "blocked transition rings when enabled"
        );

        // …and is disarmed: a flap back into Blocked doesn't ring again until
        // the user looks at the pane (focus re-arms; this pane is focused, so
        // simulate the unfocused case by moving focus away).
        app.pending_sound = None;
        let bogus = PaneId::alloc();
        app.layout_mut().focus = bogus; // unfocused → no auto re-arm
        app.status.get_mut(&id).unwrap().state = State::Idle;
        app.detect_tick(t0 + Duration::from_millis(400));
        assert!(
            app.pending_sound.is_none(),
            "an ignored prompt doesn't ring twice"
        );
    }

    #[test]
    fn claude_prompt_methods_reject_theme_picker_but_accept_live_composer() {
        let _env = crate::persist::test_env("claude-prompt-readiness");
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(40, 40, tx).unwrap();
        let id = app.layout().focus;
        app.status.get_mut(&id).unwrap().agent = "claude".into();
        {
            let mut engine = app.panes.get(&id).unwrap().engine.lock().unwrap();
            engine.advance(b"\x1b[2J\x1b[HChoose the text style that looks best\x1b[7;1H\xe2\x9d\xaf 2. Dark mode\x1b[7;4H");
        }
        {
            let status = app.status.get_mut(&id).unwrap();
            status.prompt_evidence = crate::detect::PromptEvidence::Ready;
            status.last_resize = Some(Instant::now());
            status.force_detect = true;
        }
        app.detection_dirty.insert(id);
        app.detect_tick(Instant::now());
        assert_eq!(
            app.status.get(&id).unwrap().prompt_evidence,
            crate::detect::PromptEvidence::Unknown,
        );
        assert!(!app.agent_prompt_is_ready(id, false));

        let target = id.0.to_string();
        let sent = api_call(
            &mut app,
            "agent.send",
            json!({"target":target,"text":"hello"}),
        );
        assert_eq!(sent["error"]["code"], "agent_not_ready");

        let (reply, response) = mpsc::channel();
        app.start_agent_prompt(
            "test".into(),
            json!({"target":target,"text":"hello"}),
            reply,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let prompted: serde_json::Value = serde_json::from_str(&response.recv().unwrap()).unwrap();
        assert_eq!(prompted["error"]["code"], "agent_not_ready");

        let rail = "─".repeat(40);
        // A completed old composer followed by an unrelated interaction has
        // the same rail geometry as divider text inside a live prompt. Without
        // lifecycle evidence, that ambiguous screen must remain closed.
        {
            let mut engine = app.panes.get(&id).unwrap().engine.lock().unwrap();
            engine.advance(
                format!("\x1b[2J\x1b[1;1H{rail}\x1b[2;1H❯ old prompt\x1b[3;1H{rail}\x1b[32;1HUnrelated interaction\x1b[34;1H{rail}\x1b[32;8H")
                    .as_bytes(),
            );
        }
        assert!(!app.agent_prompt_is_ready(id, false));

        // A real multiline composer may contain a full-width divider directly
        // after the prompt. The Stop hook identifies it as the current input
        // region without relying on visible-text heuristics.
        {
            let mut engine = app.panes.get(&id).unwrap().engine.lock().unwrap();
            engine.advance(
                format!("\x1b[2J\x1b[1;1H{rail}\x1b[2;1H❯\u{a0} input\x1b[3;1H{rail}\x1b[5;1Hmore input\x1b[36;1H{rail}\x1b[24;3H")
                    .as_bytes(),
            );
        }
        assert!(!app.agent_prompt_is_ready(id, false));
        let reported = api_call(
            &mut app,
            "pane.report_event",
            json!({"pane":target,"agent":"claude","kind":"Notification","notification_type":"idle_prompt"}),
        );
        assert_eq!(reported["result"]["type"], "ok");
        assert!(
            !app.agent_prompt_is_ready(id, false),
            "idle notification alone does not establish composer readiness"
        );
        let reported = api_call(
            &mut app,
            "pane.report_event",
            json!({"pane":target,"agent":"claude","kind":"Stop"}),
        );
        assert_eq!(reported["result"]["type"], "ok");
        assert!(app.agent_prompt_is_ready(id, false));
        assert!(app.agent_prompt_is_ready(id, true));
        for notification_type in ["idle_prompt", "auth_success", "", "future_notification"] {
            let sequence = crate::ipc::api::current_sequence(&app.events);
            let reported = api_call(
                &mut app,
                "pane.report_event",
                json!({"pane":target,"agent":"claude","kind":"Notification","notification_type":notification_type}),
            );
            assert_eq!(reported["result"]["type"], "ok");
            let events = crate::ipc::api::replayed_events_after(&app.events, sequence);
            let hook = events
                .iter()
                .find(|event| event["event"] == "agent.hook")
                .unwrap();
            assert_eq!(hook["data"]["notification_type"], notification_type);
            assert!(app.agent_prompt_is_ready(id, false), "{notification_type}");
            assert!(app.agent_prompt_is_ready(id, true), "{notification_type}");
        }
        let (input_tx, input_rx) = mpsc::channel();
        app.panes
            .get_mut(&id)
            .unwrap()
            .replace_input_sender_for_test(input_tx);
        let sent = api_call(
            &mut app,
            "agent.send",
            json!({"target":target,"text":"hello","strict":true}),
        );
        assert_eq!(sent["result"]["pane"], id.0.to_string());
        assert!(matches!(
            input_rx.try_recv().unwrap(),
            crate::terminal::pty::InputAction::Submit { .. }
        ));
        let (reply, response) = mpsc::channel();
        app.start_agent_prompt(
            "strict-ready".into(),
            json!({"target":target,"text":"hello again","strict":true}),
            reply,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let prompted: serde_json::Value = serde_json::from_str(&response.recv().unwrap()).unwrap();
        assert_eq!(prompted["result"]["submitted"], true);
        assert!(matches!(
            input_rx.try_recv().unwrap(),
            crate::terminal::pty::InputAction::Submit { .. }
        ));

        let reported = api_call(
            &mut app,
            "pane.report_event",
            json!({"pane":target,"agent":"claude","kind":"UserPromptSubmit"}),
        );
        assert_eq!(reported["result"]["type"], "ok");
        assert!(
            !app.agent_prompt_is_ready(id, false),
            "prompt submission clears ambiguous composer readiness"
        );
        for notification_type in [
            "permission_prompt",
            "elicitation_dialog",
            "elicitation_url_dialog",
        ] {
            api_call(
                &mut app,
                "pane.report_event",
                json!({"pane":target,"agent":"claude","kind":"Stop"}),
            );
            assert!(app.agent_prompt_is_ready(id, true));
            api_call(
                &mut app,
                "pane.report_event",
                json!({"pane":target,"agent":"claude","kind":"Notification","notification_type":notification_type}),
            );
            assert!(!app.agent_prompt_is_ready(id, false), "{notification_type}");
            assert!(!app.agent_prompt_is_ready(id, true), "{notification_type}");
        }
    }

    #[test]
    fn opencode_prompt_methods_wait_for_live_composer() {
        let _env = crate::persist::test_env("opencode-prompt-readiness");
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(40, 20, tx).unwrap();
        let id = app.layout().focus;
        app.status.get_mut(&id).unwrap().agent = "opencode".into();
        let (input_tx, input_rx) = mpsc::channel();
        app.panes
            .get_mut(&id)
            .unwrap()
            .replace_input_sender_for_test(input_tx);
        let target = id.0.to_string();

        assert!(!app.agent_prompt_is_ready(id, false));
        let sent = api_call(
            &mut app,
            "agent.send",
            json!({"target":target,"text":"too early"}),
        );
        assert_eq!(sent["error"]["code"], "agent_not_ready");
        let (reply, response) = mpsc::channel();
        app.start_agent_prompt(
            "before-composer".into(),
            json!({"target":target,"text":"too early"}),
            reply,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let prompted: serde_json::Value = serde_json::from_str(&response.recv().unwrap()).unwrap();
        assert_eq!(prompted["error"]["code"], "agent_not_ready");
        assert!(input_rx.try_recv().is_err(), "startup must queue no input");

        {
            let mut engine = app.panes.get(&id).unwrap().engine.lock().unwrap();
            for row in 10..=13 {
                engine.advance(format!("\x1b[{row};5H┃").as_bytes());
            }
            engine.advance(b"\x1b[11;8H");
        }
        assert!(!app.agent_prompt_is_ready(id, false));
        let (reply, response) = mpsc::channel();
        app.start_agent_prompt(
            "partial-composer".into(),
            json!({"target":target,"text":"still too early"}),
            reply,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let prompted: serde_json::Value = serde_json::from_str(&response.recv().unwrap()).unwrap();
        assert_eq!(prompted["error"]["code"], "agent_not_ready");
        assert!(
            input_rx.try_recv().is_err(),
            "partial box must queue no input"
        );

        {
            let mut engine = app.panes.get(&id).unwrap().engine.lock().unwrap();
            engine.advance(format!("\x1b[14;5H╹{}\x1b[11;8H", "▀".repeat(35)).as_bytes());
        }
        assert!(app.agent_prompt_is_ready(id, false));
        assert!(app.agent_prompt_is_ready(id, true));
        let (reply, response) = mpsc::channel();
        app.start_agent_prompt(
            "after-composer".into(),
            json!({"target":target,"text":"hello"}),
            reply,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let prompted: serde_json::Value = serde_json::from_str(&response.recv().unwrap()).unwrap();
        assert_eq!(prompted["result"]["submitted"], true);
        assert!(matches!(
            input_rx.try_recv().unwrap(),
            crate::terminal::pty::InputAction::Submit { .. }
        ));
    }

    // A bursty/streaming agent has long pauses *within* one turn. The debounce
    // (QUIET_DWELL) must hold the status at Working through those pauses and
    // only commit Done — and chime — on sustained quiet, once per real finish.
    #[test]
    fn done_chime_debounced_and_rings_per_finish() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.config.notifications.sound_on_done = true;
        let id = app.layout().focus;
        // The chime only rings for agent panes.
        app.status.get_mut(&id).unwrap().agent_session = Some(AgentSession {
            agent: "claude".into(),
            session_id: "s".into(),
        });
        // Treat the pane as unfocused so it can reach the Done state.
        let bogus = PaneId::alloc();
        app.layout_mut().focus = bogus;

        let t0 = std::time::Instant::now();
        // Drive the state through the *real* detection path. An agent is Working
        // only while a marker is on screen — raw output does not imply work (see
        // `repaint_without_the_agent_name_stays_idle`) — so paint and clear a
        // spinner rather than just poking `last_activity`.
        // Newlines scroll the previous marker away and land the new text in the
        // bottom rows, which is the region detection actually scans.
        let paint = |app: &mut App, text: &str| {
            {
                if let Some(p) = app.panes.get(&id) {
                    if let Ok(mut e) = p.engine.lock() {
                        let mut buf = vec![b'\n'; 30];
                        buf.extend_from_slice(text.as_bytes());
                        e.advance(&buf);
                    }
                }
            }
            // Production output reaches detection through `PtyData`, which marks
            // the pane dirty. This direct VT mutation must model the same event.
            app.detection_dirty.insert(id);
        };
        let go_working = |app: &mut App, base: std::time::Instant| {
            paint(app, "⠋ Thinking… (esc to interrupt)\r\n");
            app.status.get_mut(&id).unwrap().last_activity = base;
        };
        // Marker gone + stale output → the pane reads raw-Idle.
        let go_quiet = |app: &mut App, base: std::time::Instant| {
            paint(app, "> \r\n");
            app.status.get_mut(&id).unwrap().last_activity =
                base - ACTIVITY_WINDOW - Duration::from_millis(50);
        };
        let state = |app: &App| app.status.get(&id).unwrap().state;

        // Prime: the pane was Working.
        {
            let s = app.status.get_mut(&id).unwrap();
            s.state = State::Working;
            s.prev_working = true;
        }

        // (1) A pause shorter than the dwell must NOT flip to Done — the whole
        // point: status stays steady through a streaming gap, and no bell.
        go_quiet(&mut app, t0);
        app.detect_tick(t0); // candidate=Done, but not yet committed
        app.detect_tick(t0 + Duration::from_millis(500));
        assert_eq!(state(&app), State::Working, "a short pause stays Working");
        assert!(app.pending_sound.is_none(), "a short pause does not chime");

        // (2) Sustained quiet past the dwell → Done, chiming.
        app.detect_tick(t0 + QUIET_DWELL + Duration::from_millis(100));
        assert_eq!(state(&app), State::Done, "sustained quiet commits Done");
        assert_eq!(
            app.pending_sound.map(|signal| signal.cue),
            Some(crate::sound::SoundCue::Done),
            "a genuine completion chimes"
        );

        // (3) Work again, then complete again → a second genuine finish chimes
        // too (the chime is per finish; the debounce is what stops mid-turn
        // pauses from ringing).
        app.pending_sound = None;
        let t1 = t0 + QUIET_DWELL + Duration::from_millis(300);
        go_working(&mut app, t1); // spinner back on screen → Working
        app.detect_tick(t1); // commits Working instantly
        assert_eq!(
            state(&app),
            State::Working,
            "activity returns to Working at once"
        );
        go_quiet(&mut app, t1);
        app.detect_tick(t1 + QUIET_DWELL + Duration::from_millis(100)); // arm candidate=Done
        app.detect_tick(t1 + 2 * QUIET_DWELL + Duration::from_millis(200)); // commit Done
        assert_eq!(
            state(&app),
            State::Done,
            "second completion still reaches Done"
        );
        assert_eq!(
            app.pending_sound.map(|signal| signal.cue),
            Some(crate::sound::SoundCue::Done),
            "each real finish chimes"
        );
    }

    // Keyboard scroll mode: Shift+↑ enters, plain keys navigate the scrollback
    // (numbers jump, j/k lines), and `q`/`0` return to live + exit — no prefix.
    #[test]
    fn scroll_mode_navigates_and_exits() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let id = app.layout().focus;
        // Give the focused pane real scrollback history.
        if let Some(p) = app.panes.get(&id) {
            if let Ok(mut e) = p.engine.lock() {
                for i in 0..200 {
                    e.advance(format!("line {i}\r\n").as_bytes());
                }
            }
        }
        let off = |app: &App| app.panes.get(&id).unwrap().scroll_state().0;
        let plain = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        let send = |app: &mut App, k: KeyEvent| {
            app.handle_event(AppEvent::Key(k));
        };

        assert!(app.scroll_pane.is_none());
        // Shift+↑ enters scroll mode and scrolls up — no Ctrl+Space needed.
        send(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
        assert_eq!(app.scroll_pane, Some(id), "Shift+Up enters scroll mode");
        assert!(off(&app) > 0, "and scrolls up into history");

        // `1` jumps to the oldest, `9` near the newest.
        send(&mut app, plain('1'));
        let top = off(&app);
        assert!(top > 3, "1 jumps to the top of history: {top}");
        send(&mut app, plain('9'));
        assert!(off(&app) < top, "9 is nearer the live bottom");

        // `k`/`j` move one line.
        let before = off(&app);
        send(&mut app, plain('k'));
        assert_eq!(off(&app), before + 1, "k scrolls up a line");
        send(&mut app, plain('j'));
        assert_eq!(off(&app), before, "j scrolls down a line");

        // `q` returns to live and leaves the mode.
        send(&mut app, plain('q'));
        assert!(app.scroll_pane.is_none(), "q exits scroll mode");
        assert_eq!(off(&app), 0, "and snaps back to live");

        // `0` also returns to live and exits.
        send(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
        assert_eq!(app.scroll_pane, Some(id));
        send(&mut app, plain('0'));
        assert!(app.scroll_pane.is_none(), "0 returns to live and exits");
        assert_eq!(off(&app), 0);
    }

    #[test]
    fn keyboard_copy_mode_yanks_history_and_cancel_restores_its_viewport() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let id = app.layout().focus;
        // The live shell reader keeps its original engine, away from this fixture.
        let (response_tx, _response_rx) = std::sync::mpsc::channel();
        app.panes.get_mut(&id).unwrap().engine = std::sync::Arc::new(std::sync::Mutex::new(
            crate::terminal::vt::alacritty::AlacrittyEngine::new(
                80,
                24,
                response_tx,
                crate::config::SCROLLBACK_BYTES_DEFAULT,
            ),
        ));
        if let Some(pane) = app.panes.get(&id) {
            if let Ok(mut engine) = pane.engine.lock() {
                for i in 0..80 {
                    engine.advance(format!("line {i}\r\n").as_bytes());
                }
            }
        }
        let send = |app: &mut App, code, modifiers| {
            app.handle_event(AppEvent::Key(KeyEvent::new(code, modifiers)));
        };
        let offset = |app: &App| app.panes.get(&id).unwrap().scroll_state().0;

        send(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
        send(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        assert!(
            app.copy_mode.is_some(),
            "the default prefix then y enters keyboard copy mode"
        );
        send(&mut app, KeyCode::Char('g'), KeyModifiers::NONE);
        send(&mut app, KeyCode::Char('v'), KeyModifiers::NONE);
        send(&mut app, KeyCode::Char('l'), KeyModifiers::NONE);
        send(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        assert_eq!(app.pending_clipboard.as_deref(), Some("li"));
        assert!(app.copy_mode.is_none(), "y exits copy mode");
        assert_eq!(offset(&app), 0, "copy returns to live output");

        app.panes.get(&id).unwrap().scroll(8);
        let saved = offset(&app);
        send(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
        send(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        send(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
        send(&mut app, KeyCode::Char('q'), KeyModifiers::NONE);
        assert!(app.copy_mode.is_none(), "q cancels copy mode");
        assert_eq!(offset(&app), saved, "cancel restores the prior viewport");
    }

    #[test]
    fn keyboard_copy_mode_navigates_and_yanks_wide_cells() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(40, 8, tx).unwrap();
        let pane = app.layout().focus;
        app.panes
            .get(&pane)
            .expect("pane")
            .engine
            .lock()
            .expect("engine")
            .advance("\x1b[H\x1b[2J你好，hello.".as_bytes());
        let mut target_row = None;
        app.panes
            .get(&pane)
            .expect("pane")
            .for_each_retained_row(&mut |row, _, _, text| {
                if text == "你好，hello." {
                    target_row = Some(row);
                }
            });
        let row = target_row.expect("fixture row");
        app.copy_mode = Some(CopyMode {
            pane,
            anchor: (row, 0),
            cursor: (row, 0),
            saved_scroll: 0,
            pending_count: 0,
        });

        for _ in 0..3 {
            app.handle_event(AppEvent::Key(KeyEvent::new(
                KeyCode::Char('l'),
                KeyModifiers::NONE,
            )));
        }
        assert_eq!(app.copy_mode.expect("copy mode").cursor, (row, 3));
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char('y'),
            KeyModifiers::NONE,
        )));

        assert_eq!(app.pending_clipboard.as_deref(), Some("你好"));
    }

    #[test]
    fn keyboard_copy_word_navigation_uses_visual_columns() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(40, 8, tx).unwrap();
        let pane = app.layout().focus;
        app.panes
            .get(&pane)
            .expect("pane")
            .engine
            .lock()
            .expect("engine")
            .advance("\x1b[H\x1b[2J你好 world".as_bytes());
        let mut target_row = None;
        app.panes
            .get(&pane)
            .expect("pane")
            .for_each_retained_row(&mut |row, _, _, text| {
                if text == "你好 world" {
                    target_row = Some(row);
                }
            });
        let row = target_row.expect("fixture row");
        app.copy_mode = Some(CopyMode {
            pane,
            anchor: (row, 0),
            cursor: (row, 0),
            saved_scroll: 0,
            pending_count: 0,
        });

        let send = |app: &mut App, character| {
            app.handle_event(AppEvent::Key(KeyEvent::new(
                KeyCode::Char(character),
                KeyModifiers::NONE,
            )));
        };
        send(&mut app, 'w');
        assert_eq!(app.copy_mode.expect("copy mode").cursor, (row, 5));
        send(&mut app, 'B');
        assert_eq!(app.copy_mode.expect("copy mode").cursor, (row, 0));
        send(&mut app, '$');
        assert_eq!(app.copy_mode.expect("copy mode").cursor, (row, 9));
    }

    /// Copy mode's reference block in Settings -> Keys and its key handler have
    /// to stay in step, and nothing else notices when they drift apart. The
    /// parity test only counts rows against descriptions, so dropping a row
    /// together with its eight translations keeps it quiet, and the clipping
    /// test walks whatever rows happen to exist. That pairing is how copy mode
    /// shipped without a `g / G` row while scroll mode carried one all along.
    ///
    /// Each case names a motion family, the key that leads it, and the change
    /// that proves the handler still answers. Aliases stay out on purpose: `f`,
    /// `Home`, `End`, the page keys, and the ctrl variants all work without
    /// rows of their own, because the panel is a curated subset whose key
    /// column has a width budget to respect.
    #[test]
    fn every_copy_mode_motion_family_has_a_reference_row_and_a_live_handler() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        #[derive(Clone, Copy)]
        enum Proves {
            Row,
            Column,
            Count,
            Anchor,
            Exit,
        }

        let cases = [
            ("hjkl", KeyCode::Char('j'), KeyModifiers::NONE, Proves::Row),
            (
                "w / e / B",
                KeyCode::Char('w'),
                KeyModifiers::NONE,
                Proves::Column,
            ),
            (
                "Space / b",
                KeyCode::Char(' '),
                KeyModifiers::NONE,
                Proves::Row,
            ),
            (
                "^D / ^U",
                KeyCode::Char('d'),
                KeyModifiers::CONTROL,
                Proves::Row,
            ),
            ("g / G", KeyCode::Char('G'), KeyModifiers::NONE, Proves::Row),
            (
                "1\u{2013}9",
                KeyCode::Char('3'),
                KeyModifiers::NONE,
                Proves::Count,
            ),
            ("v", KeyCode::Char('v'), KeyModifiers::NONE, Proves::Anchor),
            ("y", KeyCode::Enter, KeyModifiers::NONE, Proves::Exit),
            ("q", KeyCode::Esc, KeyModifiers::NONE, Proves::Exit),
        ];

        let rows = crate::i18n::settings::KEY_REFERENCE_KEYS[2];
        let _env = crate::persist::test_env("copy-mode-families");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(40, 8, tx).unwrap();
        let pane = app.layout().focus;
        if let Some(p) = app.panes.get(&pane) {
            if let Ok(mut engine) = p.engine.lock() {
                for i in 0..30 {
                    engine.advance(format!("row {i} alpha beta gamma\r\n").as_bytes());
                }
            }
        }
        let mid = app.panes.get(&pane).expect("pane").retained_row_count() / 2;

        for (label, code, mods, proves) in cases {
            assert!(
                rows.iter().any(|row| row.contains(label)),
                "copy mode's reference block lost its {label} row"
            );

            // `v` only shows its work when the anchor sits away from the cursor.
            let anchor = if matches!(proves, Proves::Anchor) {
                (mid.saturating_sub(2), 0)
            } else {
                (mid, 4)
            };
            let start = CopyMode {
                pane,
                anchor,
                cursor: (mid, 4),
                saved_scroll: 0,
                pending_count: 0,
            };
            app.copy_mode = Some(start);
            app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(code, mods)));

            if matches!(proves, Proves::Exit) {
                assert!(
                    app.copy_mode.is_none(),
                    "{label} no longer leaves copy mode"
                );
                continue;
            }
            let Some(now) = app.copy_mode else {
                panic!("{label} left copy mode instead of moving");
            };
            let answered = match proves {
                Proves::Row => now.cursor.0 != start.cursor.0,
                Proves::Column => now.cursor.1 != start.cursor.1,
                Proves::Count => now.pending_count != 0,
                Proves::Anchor => now.anchor == now.cursor,
                Proves::Exit => unreachable!("handled above"),
            };
            assert!(answered, "{label} no longer answers in copy mode");
        }
    }

    #[test]
    fn copy_mode_word_end_stops_on_the_last_cell_of_each_word() {
        let _env = crate::persist::test_env("copy-mode-word-end");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(40, 8, tx).unwrap();
        let pane = app.layout().focus;
        app.panes
            .get(&pane)
            .expect("pane")
            .engine
            .lock()
            .expect("engine")
            .advance("\x1b[H\x1b[2J你好 world again\r\na bb ccc".as_bytes());
        let mut target_row = None;
        let mut narrow_row = None;
        app.panes
            .get(&pane)
            .expect("pane")
            .for_each_retained_row(&mut |row, _, _, text| {
                if text == "你好 world again" {
                    target_row = Some(row);
                }
                if text == "a bb ccc" {
                    narrow_row = Some(row);
                }
            });
        let row = target_row.expect("fixture row");
        let narrow = narrow_row.expect("single-cell fixture row");
        let start = CopyMode {
            pane,
            anchor: (row, 0),
            cursor: (row, 0),
            saved_scroll: 0,
            pending_count: 0,
        };
        app.copy_mode = Some(start);

        let send = |app: &mut App, character| {
            app.handle_event(AppEvent::Key(KeyEvent::new(
                KeyCode::Char(character),
                KeyModifiers::NONE,
            )));
        };

        // Cell columns, not scalar counts: 你好 ends at column 3, `world` at 9.
        send(&mut app, 'e');
        assert_eq!(app.copy_mode.expect("copy mode").cursor, (row, 3));
        send(&mut app, 'e');
        assert_eq!(app.copy_mode.expect("copy mode").cursor, (row, 9));

        // A count repeats the motion and is consumed by it.
        app.copy_mode = Some(start);
        send(&mut app, '2');
        let counted = app.copy_mode.expect("copy mode");
        assert_eq!(counted.pending_count, 2, "a digit is held for the motion");
        assert_eq!(counted.cursor, (row, 0), "a count alone never moves");
        send(&mut app, 'e');
        let moved = app.copy_mode.expect("copy mode");
        assert_eq!(moved.cursor, (row, 9), "2e lands where e e does");
        assert_eq!(moved.pending_count, 0, "the motion consumed the count");

        // A count is exactly repetition: `12e` must land where twelve presses do,
        // including where the motion saturates. No magic column here, because the
        // saturation point belongs to the fixture, not to the contract.
        app.copy_mode = Some(start);
        for _ in 0..12 {
            send(&mut app, 'e');
        }
        let stepwise = app.copy_mode.expect("copy mode").cursor;
        assert_ne!(stepwise, (row, 3), "twelve presses outrun a single step");

        app.copy_mode = Some(start);
        send(&mut app, '1');
        send(&mut app, '2');
        assert_eq!(
            app.copy_mode.expect("copy mode").pending_count,
            12,
            "digits stack into one count instead of replacing it"
        );
        send(&mut app, 'e');
        assert_eq!(
            app.copy_mode.expect("copy mode").cursor,
            stepwise,
            "12e lands where twelve e presses land"
        );

        // A one-cell word leaves the cursor already sitting on its own word end,
        // so `e` has nowhere to stop inside it and moves to the next word's end.
        // Vim does the same: on `a bb ccc` from column 0, `e` lands on 3 and then
        // 7, never on 0. Staying put would make `e` a dead key on short words.
        app.copy_mode = Some(CopyMode {
            pane,
            anchor: (narrow, 0),
            cursor: (narrow, 0),
            saved_scroll: 0,
            pending_count: 0,
        });
        send(&mut app, 'e');
        assert_eq!(
            app.copy_mode.expect("copy mode").cursor,
            (narrow, 3),
            "e off a one-cell word ends the next word, like vim"
        );
        send(&mut app, 'e');
        assert_eq!(
            app.copy_mode.expect("copy mode").cursor,
            (narrow, 7),
            "the following e keeps advancing by whole words"
        );
    }

    #[test]
    fn copy_mode_counts_rows_and_moves_by_half_pages() {
        let _env = crate::persist::test_env("copy-mode-counts");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(40, 8, tx).unwrap();
        let pane = app.layout().focus;
        {
            let held = app.panes.get(&pane).expect("pane");
            let mut engine = held.engine.lock().expect("engine");
            engine.advance(b"\x1b[H\x1b[2J");
            for line in 0..40 {
                engine.advance(format!("line-{line:03}\r\n").as_bytes());
            }
        }
        let last_row = app
            .panes
            .get(&pane)
            .expect("pane")
            .retained_row_count()
            .saturating_sub(1);
        assert!(
            last_row > 20,
            "the fixture has real history to move through"
        );
        app.copy_mode = Some(CopyMode {
            pane,
            anchor: (0, 0),
            cursor: (0, 0),
            saved_scroll: 0,
            pending_count: 0,
        });

        let send = |app: &mut App, code, mods| {
            app.handle_event(AppEvent::Key(KeyEvent::new(code, mods)));
        };
        let row = |app: &App| app.copy_mode.expect("copy mode").cursor.0;

        send(&mut app, KeyCode::Char('1'), KeyModifiers::NONE);
        send(&mut app, KeyCode::Char('2'), KeyModifiers::NONE);
        send(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
        assert_eq!(row(&app), 12, "12j moves twelve rows, not one");

        // Derive half a page from the rendered pane, not from `focused_page`'s
        // unrendered fallback: otherwise this test pins an unrelated default
        // instead of the contract, and passes even if the page math is wrong.
        let mut term =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 8)).expect("terminal");
        term.draw(|f| crate::ui::render(f, &mut app))
            .expect("render");
        let content = app
            .pane_content_rects
            .iter()
            .find(|(id, _)| *id == pane)
            .map(|(_, rect)| *rect)
            .expect("pane content rect");
        // A page is the content height minus one row of overlap; half rounds up.
        let page = content.height as usize - 1;
        let half = page.div_ceil(2).max(1);
        assert!(
            half < page,
            "the fixture must distinguish a half page from a whole one"
        );

        send(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert_eq!(row(&app), 12 - half, "Ctrl+U is half a page up");
        send(&mut app, KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert_eq!(row(&app), 12, "Ctrl+D is half a page down");

        send(&mut app, KeyCode::Char('d'), KeyModifiers::NONE);
        assert_eq!(row(&app), 12, "a bare d stays unbound");

        // An unrecognised key must clear a pending count, or the next motion
        // silently inherits it.
        send(&mut app, KeyCode::Char('5'), KeyModifiers::NONE);
        send(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        send(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
        assert_eq!(row(&app), 13, "a swallowed key drops the count it followed");

        send(&mut app, KeyCode::Char('5'), KeyModifiers::NONE);
        send(&mut app, KeyCode::Char('G'), KeyModifiers::NONE);
        assert_eq!(row(&app), 4, "5G is vim's absolute line jump");

        // `0` keeps its own meaning while no count is being typed. Asserted on a
        // row that holds text: the newest retained row is the blank line the
        // cursor sits on, where every column motion is already clamped to zero.
        send(&mut app, KeyCode::Char('$'), KeyModifiers::NONE);
        assert!(app.copy_mode.expect("copy mode").cursor.1 > 0);
        send(&mut app, KeyCode::Char('0'), KeyModifiers::NONE);
        let copy = app.copy_mode.expect("copy mode");
        assert_eq!(copy.cursor, (4, 0), "0 is still the first column");
        assert_eq!(copy.pending_count, 0, "and never starts a count");

        send(&mut app, KeyCode::Char('G'), KeyModifiers::NONE);
        assert_eq!(row(&app), last_row, "a bare G is still the newest row");
    }

    #[test]
    fn keyboard_copy_preserves_selected_transcript_indentation() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(40, 8, tx).unwrap();
        let pane = app.layout().focus;
        app.panes
            .get(&pane)
            .expect("pane")
            .engine
            .lock()
            .expect("engine")
            .advance(b"\x1b[H\x1b[2J Hello\r\n world");
        app.copy_mode = Some(CopyMode {
            pane,
            anchor: (1, 0),
            cursor: (2, 5),
            saved_scroll: 0,
            pending_count: 0,
        });

        app.finish_copy_mode();

        assert_eq!(app.pending_clipboard.as_deref(), Some(" Hello\n world"));
    }

    #[test]
    fn shift_v_never_enters_copy_mode() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(40, 8, tx).unwrap();
        let pane = app.layout().focus;
        app.panes
            .get(&pane)
            .expect("pane")
            .engine
            .lock()
            .expect("engine")
            .advance(b"terminal input");

        assert!(
            !app.handle_event(AppEvent::Key(KeyEvent::new(
                KeyCode::Char('V'),
                KeyModifiers::SHIFT,
            ))),
            "forwarded terminal input waits for child output to repaint"
        );
        assert!(
            app.copy_mode.is_none(),
            "uppercase V never enters copy mode"
        );
    }

    #[test]
    fn prefix_y_starts_copy_mode() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(40, 8, tx).unwrap();
        let pane = app.layout().focus;
        app.status.get_mut(&pane).expect("pane status").agent = "codex".into();
        app.panes
            .get(&pane)
            .expect("pane")
            .engine
            .lock()
            .expect("engine")
            .advance(b"build finished successfully");

        assert!(app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char(' '),
            KeyModifiers::CONTROL,
        ))));
        assert!(
            app.handle_event(AppEvent::Key(KeyEvent::new(
                KeyCode::Char('y'),
                KeyModifiers::NONE,
            ))),
            "the default prefix then y starts copy mode over a Codex transcript"
        );
        assert!(app.copy_mode.is_some());
    }
}

#[cfg(test)]
mod dock_fn_check {
    use super::*;
    #[test]
    fn off_unmounts_and_stays_in_registry() {
        let _env = crate::persist::test_env("offscroll");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(96, 30, tx).unwrap();
        assert_eq!(app.sidebars.side_of(&DockKind::Agents), Some(Side::Left));
        app.unmount_dock(&DockKind::Agents); // the [Off] action
        assert_eq!(
            app.sidebars.side_of(&DockKind::Agents),
            None,
            "Off unmounts"
        );
        assert!(
            app.available_docks().contains(&DockKind::Agents),
            "still in the registry to re-place"
        );
    }
    #[test]
    fn layout_tab_scrolls_to_cursor() {
        use ratatui::{backend::TestBackend, Terminal};
        let _env = crate::persist::test_env("scroll");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(96, 30, tx).unwrap();
        app.open_settings();
        let n = app.settings_rows(crate::app::SettingsTab::Layout);
        if let Some(u) = app.settings.as_mut() {
            u.tab = crate::app::SettingsTab::Layout;
            u.cursor = n - 1; // last row
        }
        let mut term = Terminal::new(TestBackend::new(96, 16)).unwrap(); // short → must scroll
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(
            app.settings_ctl_rects.iter().any(|(i, _)| *i == n - 1),
            "last Layout row visible after scrolling to it"
        );
    }
}
