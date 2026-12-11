//! User configuration at `~/.luvus/config.json` — theme, layout, notifications.
//! Loaded on startup and saved whenever Settings changes something. Every field
//! has a serde default, so old/new configs round-trip and a missing or corrupt
//! file just yields defaults.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::app::{SIDEBAR_WIDTH_DEFAULT, SIDEBAR_WIDTH_MAX, SIDEBAR_WIDTH_MIN};

const CONFIG_VERSION: u32 = 2;

/// Commander admission for an agent that is working but has a ready prompt.
/// This never changes the agent's own permission or approval policy.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommanderWorkingPolicy {
    Ask,
    #[default]
    AutoSend,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Config {
    #[serde(default)]
    pub version: u32,
    #[serde(default = "default_theme")]
    pub theme: String,
    /// Opt-in switch between two chosen themes when the host appearance
    /// changes. Disabled by default, so a probe never replaces a manual theme.
    #[serde(default)]
    pub theme_follow: ThemeFollowConfig,
    /// UI language code (docs/21) — `"en"` (default) or any `i18n::LANGS` code.
    #[serde(default = "default_lang")]
    pub language: String,
    /// Shell keyword for new panes (`default` / `powershell` / `cmd` / literal).
    #[serde(default = "default_shell_choice")]
    pub shell: String,
    /// Legacy single-sidebar width. Kept for back-compat + as the migration
    /// source for `sidebars`, and mirrored from `sidebars.left.width` on save so
    /// an older binary still finds a sensible width (docs/29).
    #[serde(default = "default_sidebar_width")]
    pub sidebar_width: u16,
    /// Per-side sidebar layout (docs/29). `None` in a pre-DOCK config → migrated
    /// from `sidebar_width` into the default `[workspaces, agents]` left layout.
    #[serde(default)]
    pub sidebars: Option<SidebarsConfig>,
    #[serde(default)]
    pub layout: LayoutConfig,
    #[serde(default)]
    pub notifications: NotifyConfig,
    /// Session persistence policy. Pane screens remain enabled by default for
    /// backward-compatible instant restore; users can retain layout and agent
    /// resume metadata without writing terminal content to disk.
    #[serde(default)]
    pub session: SessionConfig,
    /// Allow launching an interactive Luvus client from a Luvus pane.
    /// Disabled by default because nested clients compete for terminal input.
    #[serde(default)]
    pub allow_nested: bool,
    /// Draw direct Kitty graphics in terminal panes. Off until the user opts
    /// in. The host is still probed; images stay hidden and child graphics
    /// queries are not acknowledged while this is false.
    #[serde(default)]
    pub kitty_graphics: bool,
    /// Check `luvus.dev/latest.json` in the background for a newer release and
    /// show an indicator by the version number. A single periodic `curl`/`wget`
    /// GET; on by default, toggled in Settings → General. Notify-only — luvus
    /// never self-updates (installed via cargo/brew/etc).
    #[serde(default = "yes")]
    pub check_updates: bool,
    /// Replay the CLI options an agent pane was launched with when resuming it
    /// after a restart (docs/62): a pane started as
    /// `claude --permission-mode … --model …` comes back with those options
    /// instead of a bare `claude --resume <id>`.
    ///
    /// One switch for the feature. The *options* are already per agent — each
    /// pane replays only what its own agent was launched with — so this is just
    /// whether that happens at all.
    ///
    /// **Off by default**: a remembered option outlives the session it was set
    /// for, and some of them widen what the agent may do without asking
    /// (`--permission-mode bypassPermissions`), so switching it on is deliberate.
    #[serde(default)]
    pub resume_launch_flags: bool,
    #[serde(default)]
    pub commander_working_policy: CommanderWorkingPolicy,
    /// Show only live agents in the AGENTS dock. Missing values retain the
    /// historical All default so resumable sessions never appear lost after an
    /// upgrade. The visible All / Active control updates this preference.
    #[serde(default)]
    pub agents_active_only: bool,
    /// Scope the AGENTS dock to the active workspace. This is a second axis,
    /// independent of All / Active: that one selects lifecycle, this one selects
    /// which project's rows are visible. Missing values keep the All-workspaces
    /// default, so an upgrade never hides rows the user was already seeing. The
    /// visible scope chip updates this preference.
    #[serde(default)]
    pub agents_this_workspace: bool,
    /// Custom keybindings: command id → key string (overrides the defaults).
    /// An empty value means the command is explicitly unbound.
    #[serde(default)]
    pub keybindings: std::collections::HashMap<String, String>,
    /// Opt-in shortcuts handled without the command prefix: command id →
    /// structured chord such as `alt+right`. Empty by default so normal shell
    /// and nested-TUI input is never intercepted unless the user requests it.
    #[serde(default)]
    pub direct_keybindings: std::collections::HashMap<String, String>,
    /// The safe prefix that opens command mode (docs/64): an F1-F12 key or a
    /// Ctrl/Alt character chord such as `ctrl+space`, `ctrl+b`, or `alt+\\`.
    /// Plain text keys are rejected so normal terminal typing is never swallowed.
    #[serde(default = "default_prefix")]
    pub prefix: String,
    /// Mission Control cost overrides (docs/54, MC-5): model-id substring →
    /// `[input, output, cache]` USD per **million** tokens, taking precedence over
    /// the built-in price table. Empty by default (use the bundled estimates).
    #[serde(default)]
    pub mission_pricing: std::collections::HashMap<String, [f64; 3]>,
    /// Mission Control cost budget in USD (docs/54): when a workspace's total
    /// session cost passes it, the header cost turns red. `None` = no budget.
    #[serde(default)]
    pub mission_budget: Option<f64>,
    /// Module dock ids the user has explicitly turned **off** in Settings → Layout
    /// (docs/29). A module re-pushes its dock on startup and on events (e.g. the
    /// esp-idf example on `workspace.created`), and auto-mount cannot otherwise
    /// tell "user turned it off" from "never placed yet" — both are "not on any
    /// side" — so it would resurrect the dock on its default side on the next push
    /// or restart. This set keeps an off dock off; re-placing it clears the flag.
    #[serde(default)]
    pub docks_off: Vec<String>,
    /// Worktree creation backend. The built-in Git provider remains the default;
    /// third-party tools integrate through a selected module provider.
    #[serde(default)]
    pub worktree: WorktreeConfig,
    /// Luvus Bar placement groups. Dynamic content is never persisted here;
    /// only presentation preferences survive a restart.
    #[serde(default)]
    pub bars: BarConfig,
}

/// Host light/dark theme names used only while `auto_switch` is true.
/// Empty or unknown names fail closed and leave the manual theme in place.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct ThemeFollowConfig {
    #[serde(default)]
    pub auto_switch: bool,
    #[serde(default)]
    pub dark: String,
    #[serde(default)]
    pub light: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SessionConfig {
    /// Persist each pane's visible terminal screen in `session.json` so it can
    /// be replayed immediately while the restored PTY starts.
    #[serde(default = "yes")]
    pub persist_pane_screen: bool,
    /// Honor OSC 7577 program-resume reports. Existing configs stay enabled.
    /// Turning this off keeps today's shell and native-agent restore.
    #[serde(default = "yes")]
    pub program_resume: bool,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            persist_pane_screen: true,
            program_resume: true,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct WorktreeConfig {
    /// `git` (default) or the canonical id of an enabled module whose manifest
    /// declares `[worktree_provider]`.
    #[serde(default = "default_worktree_provider")]
    pub provider: String,
}

fn default_worktree_provider() -> String {
    "git".to_string()
}

impl Default for WorktreeConfig {
    fn default() -> Self {
        Self {
            provider: default_worktree_provider(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct BarConfig {
    #[serde(default)]
    pub top_right: Vec<String>,
    #[serde(default = "default_bottom_bars")]
    pub bottom_right: Vec<String>,
    #[serde(default)]
    pub off: Vec<String>,
}

fn default_bottom_bars() -> Vec<String> {
    vec![crate::bar::CORE_RUNTIME.to_string()]
}

impl Default for BarConfig {
    fn default() -> Self {
        Self {
            top_right: Vec::new(),
            bottom_right: default_bottom_bars(),
            off: Vec::new(),
        }
    }
}

impl BarConfig {
    pub fn order(&self, region: crate::bar::BarRegion) -> &[String] {
        match region {
            crate::bar::BarRegion::TopRight => &self.top_right,
            crate::bar::BarRegion::BottomRight => &self.bottom_right,
        }
    }

    pub fn region_for(
        &self,
        key: &str,
        fallback: crate::bar::BarRegion,
    ) -> Option<crate::bar::BarRegion> {
        if self.off.iter().any(|candidate| candidate == key) {
            None
        } else if self.top_right.iter().any(|candidate| candidate == key) {
            Some(crate::bar::BarRegion::TopRight)
        } else if self.bottom_right.iter().any(|candidate| candidate == key) {
            Some(crate::bar::BarRegion::BottomRight)
        } else {
            Some(fallback)
        }
    }

    /// Whether `key` already has exactly this persisted placement.
    ///
    /// This deliberately differs from [`Self::region_for`]: an undeclared
    /// preference can currently resolve to the requested fallback, but the
    /// first explicit move still needs to be saved so a later module-default
    /// change does not move the user's bar.
    pub fn is_explicitly_placed(&self, key: &str, region: Option<crate::bar::BarRegion>) -> bool {
        let top = self
            .top_right
            .iter()
            .filter(|candidate| candidate.as_str() == key)
            .count();
        let bottom = self
            .bottom_right
            .iter()
            .filter(|candidate| candidate.as_str() == key)
            .count();
        let off = self
            .off
            .iter()
            .filter(|candidate| candidate.as_str() == key)
            .count();
        match region {
            Some(crate::bar::BarRegion::TopRight) => top == 1 && bottom == 0 && off == 0,
            Some(crate::bar::BarRegion::BottomRight) => top == 0 && bottom == 1 && off == 0,
            None => top == 0 && bottom == 0 && off == 1,
        }
    }

    pub fn place(&mut self, key: &str, region: Option<crate::bar::BarRegion>) {
        self.top_right.retain(|candidate| candidate != key);
        self.bottom_right.retain(|candidate| candidate != key);
        self.off.retain(|candidate| candidate != key);
        match region {
            Some(crate::bar::BarRegion::TopRight) => self.top_right.push(key.to_string()),
            Some(crate::bar::BarRegion::BottomRight) => self.bottom_right.push(key.to_string()),
            None => self.off.push(key.to_string()),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct LayoutConfig {
    #[serde(default = "one")]
    pub col_gap: u16,
    #[serde(default)]
    pub row_gap: u16,
    #[serde(default = "yes")]
    pub show_titles: bool,
    /// Show a pane's live cwd after its explicit name or `p<ID>` fallback in the
    /// title. This applies equally to lone-pane headers and split-pane borders.
    #[serde(default)]
    pub pane_title_path: bool,
    /// In the AGENTS sidebar, show each agent's session title in place of the
    /// `wsname · =<id>` meta line (live) or the project folder (resumable).
    /// OSC title wins when the agent set one; otherwise a module-provided title
    /// from `ui.agent_title.push`. Off by default. Luvus pane aliases are never
    /// used as a title.
    #[serde(default)]
    pub agent_title: bool,
    /// Show the cwd line beneath each WORKSPACES entry. On by default to retain
    /// the established two-row presentation; the row context menu persists the
    /// compact one-row preference when this is disabled.
    #[serde(default = "yes")]
    pub workspace_paths: bool,
    /// Show the workspace/path detail line beneath each AGENTS entry. On by
    /// default; the row context menu can hide it for a denser one-row list.
    #[serde(default = "yes")]
    pub agent_paths: bool,
    /// Resume a session into its own workspace (else a new tab in the current one).
    #[serde(default = "yes", alias = "resume_in_new_node")]
    pub resume_in_new_workspace: bool,
    /// Open a new tab/split at the workspace root instead of inheriting the
    /// focused pane's live cwd. Off by default: a new tab/split starts where the
    /// user is working; turn this on to always reset to the workspace root.
    #[serde(default)]
    pub new_pane_to_workspace_root: bool,
    /// Focus a pane when the mouse moves over it.
    #[serde(default)]
    pub focus_follows_mouse: bool,
    /// Default action when a file is opened from the FILES tree (docs/38):
    /// `"readonly"` (the native viewer) or an editor run-command such as `"vim"`
    /// / `"emacs -nw"`. Consulted whenever a file opens in a *tab* — see
    /// `file_click` for whether a plain click does that; Shift+click always
    /// reads it read-only, and the right-click menu picks per file.
    #[serde(default = "default_file_open")]
    pub file_open: String,
    /// What a plain left click on a FILES row does (docs/38): `"preview"` (the
    /// default) reuses one native read-only preview pane in the active
    /// workspace, VS Code style; `"tab"` opens a whole tab through
    /// `layout.file_open`, which is what a click did before this setting
    /// existed and the only mode that may launch an editor PTY. Deliberately
    /// separate from `file_open`: that setting answers *which viewer*, this one
    /// answers *where a click puts it*. Stored as a string rather than an enum
    /// so a value written by a newer Luvus cannot fail the whole config's
    /// deserialization — an unrecognized value reads back as the default.
    #[serde(default = "default_file_click")]
    pub file_click: String,
    /// Retained scrollback budget per pane. This is the user-facing memory dial:
    /// 10 MiB by default, regardless of how many panes are open. The Alacritty
    /// adapter derives a conservative row limit from it until the Ghostty engine
    /// can enforce a native byte budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scrollback_bytes: Option<usize>,
    /// Pre-v0.10.3 line-count setting. Read for migration but never write again.
    #[serde(default = "default_scrollback", skip_serializing)]
    pub scrollback: usize,
    /// Show dotfiles in the FILES tree (docs/38). On by default (dev projects
    /// lean on `.env`/`.gitignore`/`.github` and hiding them surprised people);
    /// toggled in Settings → General, and `.git` is always hidden regardless.
    /// `default = "yes"` so an older config without the field also gets it on.
    /// Persisted so the choice sticks across restarts.
    #[serde(default = "yes")]
    pub files_show_hidden: bool,
    /// Native DIFF review display defaults (docs/88).
    #[serde(default)]
    pub diff_layout: crate::diff::DiffLayoutPreference,
    #[serde(default)]
    pub diff_wrap: bool,
    #[serde(default = "default_diff_context_lines")]
    pub diff_context_lines: u16,
    #[serde(default = "yes")]
    pub diff_show_line_numbers: bool,
    #[serde(default)]
    pub diff_marker_style: crate::diff::DiffMarkerStyle,
    /// Whether changed rows use semantic colors from the active theme or the
    /// familiar fixed red/green review palette.
    #[serde(default)]
    pub diff_color_mode: crate::diff::DiffColorMode,
    /// Optional structured presentation; canonical patches and notes stay Git-backed.
    #[serde(default)]
    pub diff_provider: crate::diff::model::DiffProvider,
    #[serde(default = "yes")]
    pub diff_live_refresh: bool,
    /// Terminal width (columns) at or below which the automatic mobile layout
    /// kicks in (docs/100). This is resolved independently for each attached
    /// client's viewport. `0` disables mobile presentation entirely.
    #[serde(default = "default_mobile_width", alias = "compact_width")]
    pub mobile_width: u16,
    /// What luvus forwards to a pane for modified Enter when the child has not
    /// negotiated the Kitty keyboard protocol. A keyword from
    /// [`SHIFT_ENTER_CHOICES`]; default `esc-cr` (`ESC CR`, the sequence Claude
    /// Code's `/terminal-setup` installs). Kitty modes preserve the real
    /// modifiers instead, so Shift+Enter and Alt+Enter remain distinct. Exposed
    /// because agents/terminals disagree on which legacy byte sequence they
    /// treat as a newline — notably some Windows agents want a bare `LF` where
    /// macOS wants `ESC CR`. Set once, applied to every pane's key encoding.
    #[serde(default = "default_shift_enter")]
    pub shift_enter: String,
}

fn default_mobile_width() -> u16 {
    crate::app::MOBILE_WIDTH
}

fn default_diff_context_lines() -> u16 {
    3
}

fn default_shift_enter() -> String {
    SHIFT_ENTER_CHOICES[0].0.to_string()
}

/// Ordered choices for the legacy modified-Enter fallback: `(keyword, label,
/// bytes)`. The keyword is the stable `config.layout.shift_enter` value; the
/// label is shown in the Settings chooser; the bytes are what `encode_key`
/// forwards when no Kitty keyboard mode is active. `ESC CR` leads because it is
/// what agent CLIs expect out of the box (Claude Code's `/terminal-setup`). The
/// others cover agents/terminals that bind a plain `LF` or the CSI-u Shift+Enter
/// form instead.
pub const SHIFT_ENTER_CHOICES: &[(&str, &str, &[u8])] = &[
    ("esc-cr", "ESC CR (default)", b"\x1b\r"),
    ("lf", "LF (newline)", b"\n"),
    ("esc-lf", "ESC LF", b"\x1b\n"),
    ("csi-u", "CSI-u (\\e[13;2u)", b"\x1b[13;2u"),
];

/// Left + right sidebar layout (docs/29). Serialized under `sidebars`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SidebarsConfig {
    #[serde(default = "SideConfig::left_default")]
    pub left: SideConfig,
    #[serde(default = "SideConfig::right_default")]
    pub right: SideConfig,
    /// Last explicit FILES placement, retained while the dock is off so the
    /// show/hide shortcut restores it to the same side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_side: Option<crate::app::Side>,
}

/// One sidebar's persisted state: shown/hidden, width, and its ordered dock ids.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SideConfig {
    #[serde(default = "yes")]
    pub visible: bool,
    #[serde(default = "default_sidebar_width")]
    pub width: u16,
    #[serde(default)]
    pub docks: Vec<String>,
    /// Relative height share of each dock on this side, parallel to `docks`.
    /// Empty — the default, and what every config written before dock resizing
    /// existed contains — means an equal split, so an older config keeps the
    /// layout it already had.
    #[serde(default)]
    pub dock_weights: Vec<u16>,
}

impl SideConfig {
    /// The default left sidebar: shown, holding workspaces then agents.
    pub fn left_default() -> SideConfig {
        SideConfig {
            visible: true,
            width: SIDEBAR_WIDTH_DEFAULT,
            docks: vec!["workspaces".into(), "agents".into()],
            dock_weights: Vec::new(),
        }
    }
    /// The default right sidebar: off and empty.
    pub fn right_default() -> SideConfig {
        SideConfig {
            visible: false,
            width: SIDEBAR_WIDTH_DEFAULT,
            docks: Vec::new(),
            dock_weights: Vec::new(),
        }
    }
}

impl SidebarsConfig {
    /// Today's layout: left holds workspaces + agents, right is off.
    pub fn default_layout() -> SidebarsConfig {
        SidebarsConfig {
            left: SideConfig::left_default(),
            right: SideConfig::right_default(),
            files_side: None,
        }
    }
    /// Migrate a pre-DOCK config: the default layout at the stored width.
    pub fn migrate(width: u16) -> SidebarsConfig {
        let mut s = Self::default_layout();
        s.left.width = width;
        s
    }
}

/// Sound alerts. Both events default to **off**, while the existing Retro
/// completion cue remains the default style for backward compatibility.
#[derive(Serialize, Deserialize, Clone)]
pub struct NotifyConfig {
    /// The synthesized cue family used by both notification events.
    #[serde(default = "default_sound_style")]
    pub sound_style: String,
    /// Play the selected completion cue when an agent finishes a working stretch.
    #[serde(default)]
    pub sound_on_done: bool,
    /// Play the selected attention cue when an agent blocks on a prompt.
    #[serde(default)]
    pub sound_on_blocked: bool,
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self {
            sound_style: default_sound_style(),
            sound_on_done: false,
            sound_on_blocked: false,
        }
    }
}

fn default_sound_style() -> String {
    crate::sound::STYLE_RETRO.to_string()
}

fn default_theme() -> String {
    "quattro-rally".to_string()
}
fn default_lang() -> String {
    "en".to_string()
}
fn default_shell_choice() -> String {
    "default".to_string()
}
/// The file-viewer sentinel for "open read-only in the native viewer".
pub const FILE_OPEN_READONLY: &str = "readonly";
fn default_file_open() -> String {
    FILE_OPEN_READONLY.to_string()
}
/// `layout.file_click`: reuse one preview pane for a plain click.
pub const FILE_CLICK_PREVIEW: &str = "preview";
/// `layout.file_click`: a plain click opens a whole tab, honoring `file_open`.
pub const FILE_CLICK_TAB: &str = "tab";
fn default_file_click() -> String {
    FILE_CLICK_PREVIEW.to_string()
}
fn default_sidebar_width() -> u16 {
    SIDEBAR_WIDTH_DEFAULT
}
fn one() -> u16 {
    1
}
fn yes() -> bool {
    true
}
fn default_prefix() -> String {
    "ctrl+space".to_string()
}
fn default_scrollback() -> usize {
    SCROLLBACK_DEFAULT
}

impl Default for Config {
    fn default() -> Self {
        Config {
            version: CONFIG_VERSION,
            theme: default_theme(),
            theme_follow: ThemeFollowConfig::default(),
            language: default_lang(),
            shell: default_shell_choice(),
            sidebar_width: default_sidebar_width(),
            sidebars: None,
            layout: LayoutConfig::default(),
            notifications: NotifyConfig::default(),
            session: SessionConfig::default(),
            allow_nested: false,
            kitty_graphics: false,
            check_updates: true,
            resume_launch_flags: false,
            commander_working_policy: CommanderWorkingPolicy::AutoSend,
            agents_active_only: false,
            agents_this_workspace: false,
            keybindings: std::collections::HashMap::new(),
            direct_keybindings: std::collections::HashMap::new(),
            prefix: default_prefix(),
            mission_pricing: std::collections::HashMap::new(),
            mission_budget: None,
            docks_off: Vec::new(),
            worktree: WorktreeConfig::default(),
            bars: BarConfig::default(),
        }
    }
}

impl Default for LayoutConfig {
    fn default() -> Self {
        LayoutConfig {
            col_gap: 1,
            row_gap: 0,
            show_titles: true,
            pane_title_path: false,
            agent_title: false,
            workspace_paths: true,
            agent_paths: true,
            resume_in_new_workspace: true,
            new_pane_to_workspace_root: false,
            focus_follows_mouse: false,
            file_open: default_file_open(),
            file_click: default_file_click(),
            scrollback_bytes: Some(SCROLLBACK_BYTES_DEFAULT),
            scrollback: default_scrollback(),
            files_show_hidden: true,
            diff_layout: crate::diff::DiffLayoutPreference::Auto,
            diff_wrap: false,
            diff_context_lines: default_diff_context_lines(),
            diff_show_line_numbers: true,
            diff_marker_style: crate::diff::DiffMarkerStyle::Symbols,
            diff_color_mode: crate::diff::DiffColorMode::Theme,
            diff_live_refresh: true,
            diff_provider: crate::diff::model::DiffProvider::Git,
            mobile_width: default_mobile_width(),
            shift_enter: default_shift_enter(),
        }
    }
}

/// Legacy line-count defaults retained only to migrate existing config files.
pub const SCROLLBACK_DEFAULT: usize = 2_000;
pub const SCROLLBACK_MIN: usize = 200;
pub const SCROLLBACK_MAX: usize = 20_000;
/// One MiB in bytes. Kept explicit so Settings and config diagnostics use the
/// same unit without a dependency.
pub const MIB: usize = 1024 * 1024;
/// Default per-pane retained-history budget.
pub const SCROLLBACK_BYTES_DEFAULT: usize = 10 * MIB;
pub const SCROLLBACK_BYTES_MIN: usize = MIB;
pub const SCROLLBACK_BYTES_MAX: usize = 256 * MIB;
/// Settings changes history memory one MiB at a time.
pub const SCROLLBACK_BYTES_STEP: usize = MIB;

impl Config {
    /// Per-pane history memory budget, clamped to a safe range. Existing
    /// line-count config is converted once on load; the fallback here keeps
    /// direct deserialization and old plugins safe as well.
    pub fn scrollback_bytes(&self) -> usize {
        self.layout
            .scrollback_bytes
            .unwrap_or_else(|| legacy_scrollback_bytes(self.layout.scrollback))
            .clamp(SCROLLBACK_BYTES_MIN, SCROLLBACK_BYTES_MAX)
    }

    /// Bytes forwarded to a pane for Shift/Alt+Enter (see `shift_enter`). Falls
    /// back to the default (`ESC CR`) if the stored keyword is unrecognized.
    pub fn shift_enter_bytes(&self) -> &'static [u8] {
        SHIFT_ENTER_CHOICES
            .iter()
            .find(|(k, _, _)| *k == self.layout.shift_enter)
            .map(|(_, _, b)| *b)
            .unwrap_or(SHIFT_ENTER_CHOICES[0].2)
    }

    /// Git context lines used by native DIFF reads. Hand-edited configuration
    /// is bounded here as well as on load so no caller can construct an
    /// unbounded `git diff --unified` argument.
    pub fn diff_context_lines(&self) -> u16 {
        self.layout
            .diff_context_lines
            .min(crate::diff::MAX_CONTEXT_LINES)
    }

    /// Clamp the persisted sidebar width into the supported range.
    pub fn sidebar_width(&self) -> u16 {
        self.sidebar_width
            .clamp(SIDEBAR_WIDTH_MIN, SIDEBAR_WIDTH_MAX)
    }

    /// Resolved sidebar layout: the stored `sidebars`, or a migration from the
    /// legacy `sidebar_width` reproducing today's default layout (docs/29).
    pub fn sidebars(&self) -> SidebarsConfig {
        self.sidebars
            .clone()
            .unwrap_or_else(|| SidebarsConfig::migrate(self.sidebar_width()))
    }
}

fn config_path() -> PathBuf {
    crate::persist::config_dir().join("config.json")
}

/// Load the config, or defaults if missing / unparsable.
pub fn load() -> Config {
    fs::read_to_string(config_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .map(normalize_config)
        .unwrap_or_default()
}

/// Apply versioned config migrations and clamp persisted values. The legacy
/// scrollback line count becomes a byte budget using the previous measured
/// 5,000 lines at 120 columns ≈ 10 MiB relationship.
pub(crate) fn normalize_config(mut cfg: Config) -> Config {
    // v2 assigns the former Switcher key (`m`) to Mission Control and moves
    // Switcher to `M`. Old overrides that claim either new default would win
    // over the defaults and leave an entry point unavailable. Keep only an
    // override that already agrees with the v2 owner; conflicting commands
    // return to their own defaults and can be rebound explicitly afterward.
    if cfg.version < 2 {
        cfg.keybindings.retain(|command, key| match key.as_str() {
            "m" => command == "open_mission",
            "M" => command == "switcher",
            _ => true,
        });
    }
    if cfg.layout.scrollback_bytes.is_none() {
        cfg.layout.scrollback_bytes = Some(legacy_scrollback_bytes(cfg.layout.scrollback));
    }
    cfg.layout.diff_context_lines = cfg
        .layout
        .diff_context_lines
        .min(crate::diff::MAX_CONTEXT_LINES);
    cfg.version = cfg.version.max(CONFIG_VERSION);
    cfg
}

fn legacy_scrollback_bytes(lines: usize) -> usize {
    if lines == SCROLLBACK_DEFAULT {
        return SCROLLBACK_BYTES_DEFAULT;
    }
    lines
        .clamp(SCROLLBACK_MIN, SCROLLBACK_MAX)
        .saturating_mul(SCROLLBACK_BYTES_DEFAULT)
        .saturating_div(5_000)
        .clamp(SCROLLBACK_BYTES_MIN, SCROLLBACK_BYTES_MAX)
}

static CONFIG_WRITE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Save a complete config atomically (best effort).
///
/// Runtime app code should use [`save_changes`] instead. A complete write is
/// appropriate for isolated initialization and tests, but a long-running named
/// server may hold an older copy of fields changed by another server.
#[cfg(test)]
pub fn save(cfg: &Config) {
    let path = config_path();
    let _ = with_config_lock(&path, || write_config_atomic(cfg, &path));
}

/// Persist only fields changed between one server's last local config and its
/// current config. The newest shared config is reloaded under a cross-process
/// lock before applying the deep patch, so a named server cannot overwrite an
/// unrelated setting with an older in-memory value.
///
/// Returns `true` after either a successful write or a no-op. Callers retain
/// their old baseline on `false`, allowing the next change to retry everything
/// that has not reached disk yet.
#[cfg(test)]
pub fn save_changes(base: &Config, desired: &Config) -> bool {
    save_changes_with_patch(base, desired, None)
}

/// Persist local changes and also apply an explicit user/API patch. The
/// explicit patch matters when a stale server is asked to select the value it
/// already has in memory: there may be no local delta, but the shared file must
/// still record the user's choice.
pub fn save_changes_with_patch(base: &Config, desired: &Config, explicit: Option<&Value>) -> bool {
    SaveRequest::new(base.clone(), desired.clone(), explicit.cloned()).write()
}

/// Owned save inputs with a pinned path; workers never resolve session globals.
pub(crate) struct SaveRequest {
    base: Config,
    desired: Config,
    explicit: Option<Value>,
    path: PathBuf,
}

impl SaveRequest {
    pub(crate) fn new(base: Config, desired: Config, explicit: Option<Value>) -> Self {
        Self {
            base,
            desired,
            explicit,
            path: config_path(),
        }
    }

    pub(crate) fn write(self) -> bool {
        save_changes_at(
            &self.path,
            &self.base,
            &self.desired,
            self.explicit.as_ref(),
        )
    }
}

fn save_changes_at(
    path: &std::path::Path,
    base: &Config,
    desired: &Config,
    explicit: Option<&Value>,
) -> bool {
    let Ok(base) = serde_json::to_value(base) else {
        return false;
    };
    let Ok(desired) = serde_json::to_value(desired) else {
        return false;
    };
    let delta = value_delta(&base, &desired);
    if delta.is_none() && explicit.is_none() {
        return true;
    }

    with_config_lock(path, || {
        let latest: Config = fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .map(normalize_config)
            .unwrap_or_default();
        let mut latest = serde_json::to_value(latest).map_err(io::Error::other)?;
        if let Some(delta) = &delta {
            apply_delta(&mut latest, delta);
        }
        if let Some(explicit) = explicit {
            apply_delta(&mut latest, explicit);
        }
        let merged: Config = serde_json::from_value(latest).map_err(io::Error::other)?;
        write_config_atomic(&normalize_config(merged), path)
    })
    .is_ok()
}

fn with_config_lock<T>(
    path: &std::path::Path,
    operation: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("missing configuration directory"))?;
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if Some(dir) != crate::platform::home_dir().as_deref() {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    if !dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "configuration directory is unavailable",
        ));
    }
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(dir.join("config.lock"))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        match lock.try_lock_exclusive() {
            Ok(()) => break,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }
    operation()
}

fn write_config_atomic(cfg: &Config, path: &std::path::Path) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(cfg).map_err(io::Error::other)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config.json");
    let (temporary, mut file): (PathBuf, File) = (0..16)
        .find_map(|_| {
            let sequence = CONFIG_WRITE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let temporary = path.with_file_name(format!(
                ".{file_name}.luvus-{}-{sequence}.tmp",
                std::process::id()
            ));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
            {
                Ok(file) => Some(Ok((temporary, file))),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => None,
                Err(error) => Some(Err(error)),
            }
        })
        .transpose()?
        .ok_or_else(|| io::Error::new(io::ErrorKind::AlreadyExists, "temporary config files"))?;

    let result = (|| {
        file.write_all(&json)?;
        file.flush()?;
        drop(file);
        crate::platform::atomic_replace_file(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Produce a JSON Merge Patch style delta, recursing into maps so independent
/// nested settings such as two Layout fields do not replace each other.
fn value_delta(base: &Value, desired: &Value) -> Option<Value> {
    match (base, desired) {
        (Value::Object(base), Value::Object(desired)) => {
            let mut delta = Map::new();
            for key in base.keys() {
                if !desired.contains_key(key) {
                    delta.insert(key.clone(), Value::Null);
                }
            }
            for (key, desired) in desired {
                match base.get(key).and_then(|base| value_delta(base, desired)) {
                    Some(value) => {
                        delta.insert(key.clone(), value);
                    }
                    None if !base.contains_key(key) => {
                        delta.insert(key.clone(), desired.clone());
                    }
                    None => {}
                }
            }
            (!delta.is_empty()).then_some(Value::Object(delta))
        }
        _ if base == desired => None,
        _ => Some(desired.clone()),
    }
}

fn apply_delta(target: &mut Value, delta: &Value) {
    let Value::Object(delta) = delta else {
        *target = delta.clone();
        return;
    };
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    let target = target.as_object_mut().expect("object assigned above");
    for (key, value) in delta {
        if value.is_null() {
            target.remove(key);
        } else if let Some(current) = target.get_mut(key) {
            apply_delta(current, value);
        } else {
            target.insert(key.clone(), value.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_roundtrip() {
        let c = Config::default();
        assert!(!c.allow_nested);
        assert!(!c.kitty_graphics);
        assert_eq!(c.commander_working_policy, CommanderWorkingPolicy::AutoSend);
        assert_eq!(c.theme, "quattro-rally");
        assert!(c.layout.show_titles);
        assert!(c.layout.workspace_paths);
        assert!(c.layout.agent_paths);
        assert!(c.session.persist_pane_screen);
        assert_eq!(c.layout.col_gap, 1);
        assert_eq!(c.layout.mobile_width, crate::app::MOBILE_WIDTH);
        // Empty object → all defaults (forward/back compat).
        let from_empty: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(from_empty.theme, "quattro-rally");
        assert!(!from_empty.allow_nested);
        assert!(!from_empty.kitty_graphics);
        assert_eq!(
            from_empty.commander_working_policy,
            CommanderWorkingPolicy::AutoSend
        );
        let ask: Config = serde_json::from_str(r#"{"commander_working_policy":"ask"}"#).unwrap();
        assert_eq!(ask.commander_working_policy, CommanderWorkingPolicy::Ask);
        assert_eq!(from_empty.sidebar_width, SIDEBAR_WIDTH_DEFAULT);
        assert!(from_empty.layout.workspace_paths);
        assert!(from_empty.layout.agent_paths);
        assert!(
            from_empty.session.persist_pane_screen,
            "existing configs retain instant pane-screen restore"
        );
        assert!(
            from_empty.session.program_resume,
            "existing configs keep program resume enabled"
        );
        assert!(
            from_empty.direct_keybindings.is_empty(),
            "existing configs do not gain input-stealing direct shortcuts"
        );
        assert!(
            !from_empty.agents_active_only,
            "old configs retain the All agents default"
        );
        assert!(
            !from_empty.agents_this_workspace,
            "old configs retain the All-workspaces agents scope"
        );
        assert_eq!(
            from_empty.bars.bottom_right,
            vec![crate::bar::CORE_RUNTIME.to_string()],
            "old configs gain the default runtime bar"
        );
        assert!(from_empty.bars.top_right.is_empty());
        assert_eq!(from_empty.worktree, WorktreeConfig::default());
        let module_provider: Config =
            serde_json::from_str(r#"{"worktree":{"provider":"example.provider"}}"#).unwrap();
        assert_eq!(module_provider.worktree.provider, "example.provider");
        let forward: Config = serde_json::from_str(
            r#"{"worktree":{"provider":"future-provider","future_option":true}}"#,
        )
        .unwrap();
        assert_eq!(forward.worktree.provider, "future-provider");
        let private: Config =
            serde_json::from_str(r#"{"session":{"persist_pane_screen":false}}"#).unwrap();
        assert!(!private.session.persist_pane_screen);
        let private_json = serde_json::to_string(&private).unwrap();
        assert!(
            !serde_json::from_str::<Config>(&private_json)
                .unwrap()
                .session
                .persist_pane_screen
        );
        // Round-trip preserves values.
        // Scrollback defaults to a per-pane 10 MiB budget. The legacy line
        // field remains only so old config can migrate safely.
        assert_eq!(c.scrollback_bytes(), SCROLLBACK_BYTES_DEFAULT);
        let mut wild = Config::default();
        wild.layout.scrollback_bytes = Some(usize::MAX);
        assert_eq!(
            wild.scrollback_bytes(),
            SCROLLBACK_BYTES_MAX,
            "absurd values clamp down"
        );
        wild.layout.scrollback_bytes = Some(1);
        assert_eq!(
            wild.scrollback_bytes(),
            SCROLLBACK_BYTES_MIN,
            "tiny values clamp up"
        );
        // An old config written before this field still loads, at the new default.
        let old: Config = serde_json::from_str(r#"{"layout":{"col_gap":1}}"#).unwrap();
        assert_eq!(old.scrollback_bytes(), SCROLLBACK_BYTES_DEFAULT);
        // Likewise a config written before `file_click`: an existing user gets
        // the new preview default without their `file_open` choice moving.
        assert_eq!(old.layout.file_click, FILE_CLICK_PREVIEW);
        assert_eq!(c.layout.file_click, FILE_CLICK_PREVIEW);
        let mut direct = Config::default();
        direct
            .direct_keybindings
            .insert("next_tab".into(), "alt+right".into());
        let direct_json = serde_json::to_string(&direct).unwrap();
        let direct_roundtrip: Config = serde_json::from_str(&direct_json).unwrap();
        assert_eq!(
            direct_roundtrip.direct_keybindings.get("next_tab"),
            Some(&"alt+right".to_string())
        );
        let picked: Config = serde_json::from_str(r#"{"layout":{"file_click":"tab"}}"#).unwrap();
        assert_eq!(picked.layout.file_click, FILE_CLICK_TAB);
        let old_custom: Config = serde_json::from_str(r#"{"layout":{"scrollback":5000}}"#).unwrap();
        assert_eq!(old_custom.scrollback_bytes(), SCROLLBACK_BYTES_DEFAULT);
        let legacy_mobile: Config =
            serde_json::from_str(r#"{"layout":{"compact_width":80}}"#).unwrap();
        assert_eq!(legacy_mobile.layout.mobile_width, 80);
        let migrated = serde_json::to_string(&legacy_mobile).unwrap();
        assert!(migrated.contains("\"mobile_width\":80"));
        assert!(!migrated.contains("compact_width"));

        // Sounds are optional and must default to off.
        assert!(!c.notifications.sound_on_done);
        assert!(!c.notifications.sound_on_blocked);
        assert_eq!(c.notifications.sound_style, crate::sound::STYLE_RETRO);
        let c2 = Config {
            theme: "mono".into(),
            notifications: NotifyConfig {
                sound_on_done: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let json = serde_json::to_string(&c2).unwrap();
        let back: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(back.theme, "mono");
        assert!(back.notifications.sound_on_done);
        assert!(!back.notifications.sound_on_blocked);
        assert_eq!(back.notifications.sound_style, crate::sound::STYLE_RETRO);
        // Nested clients are opt-in and survive serialization.
        let mut nested = c2.clone();
        nested.allow_nested = true;
        let nested_json = serde_json::to_string(&nested).unwrap();
        assert!(
            serde_json::from_str::<Config>(&nested_json)
                .unwrap()
                .allow_nested
        );

        // Configs written before sound styles existed retain the original cue.
        let old: Config = serde_json::from_str(
            r#"{"notifications":{"sound_on_done":true,"sound_on_blocked":true}}"#,
        )
        .unwrap();
        assert_eq!(old.notifications.sound_style, crate::sound::STYLE_RETRO);
    }

    #[test]
    fn agents_scope_preference_persists_both_choices() {
        let _env = crate::persist::test_env("config-agents-scope");
        let mut config = Config::default();
        assert!(!config.agents_this_workspace);

        config.agents_this_workspace = true;
        save(&config);
        assert!(load().agents_this_workspace);

        config.agents_this_workspace = false;
        save(&config);
        assert!(!load().agents_this_workspace);
    }

    #[test]
    fn agents_filter_preference_persists_both_choices() {
        let _env = crate::persist::test_env("config-agents-filter");
        let mut config = Config::default();
        assert!(!config.agents_active_only);

        config.agents_active_only = true;
        save(&config);
        assert!(load().agents_active_only);

        config.agents_active_only = false;
        save(&config);
        assert!(!load().agents_active_only);
    }

    #[test]
    fn stale_named_server_changes_preserve_newer_shared_fields() {
        let _env = crate::persist::test_env("config-named-server-merge");
        let mut initial = Config {
            theme: "gruvbox-light".into(),
            ..Config::default()
        };
        initial.keybindings.insert("close_pane".into(), "x".into());
        save(&initial);

        // Alpha and Beta model two named servers that loaded the same shared
        // config before either one changed it.
        let alpha_base = load();
        let beta_base = load();

        let mut alpha = alpha_base.clone();
        alpha.theme = "quattro-rally".into();
        assert!(save_changes(&alpha_base, &alpha));

        // Beta still remembers the old light theme. Its unrelated change must
        // not write that stale theme back to disk.
        let mut beta = beta_base.clone();
        beta.check_updates = false;
        beta.keybindings.remove("close_pane");
        assert!(save_changes(&beta_base, &beta));

        let merged = load();
        assert_eq!(merged.theme, "quattro-rally");
        assert!(!merged.check_updates);
        assert!(!merged.keybindings.contains_key("close_pane"));

        // Deep patches also preserve independent fields in one nested section.
        let alpha_base = alpha;
        let beta_base = beta;
        let mut alpha = alpha_base.clone();
        alpha.layout.show_titles = false;
        assert!(save_changes(&alpha_base, &alpha));
        let mut beta = beta_base.clone();
        beta.layout.files_show_hidden = true;
        assert!(save_changes(&beta_base, &beta));

        let merged = load();
        assert!(!merged.layout.show_titles);
        assert!(merged.layout.files_show_hidden);
        assert_eq!(merged.theme, "quattro-rally");

        // An explicit selection still wins when it matches this stale server's
        // local value and therefore would not appear in the computed delta.
        assert!(save_changes_with_patch(
            &beta,
            &beta,
            Some(&serde_json::json!({"theme":"gruvbox-light"})),
        ));
        assert_eq!(load().theme, "gruvbox-light");
    }

    #[test]
    fn v2_migrates_the_old_switcher_default_without_overriding_new_choices() {
        let mut old = Config {
            version: 1,
            ..Default::default()
        };
        old.keybindings.insert("switcher".into(), "m".into());
        let migrated = normalize_config(old);
        assert_eq!(migrated.version, 2);
        assert!(!migrated.keybindings.contains_key("switcher"));

        let mut conflicting = Config {
            version: 1,
            ..Default::default()
        };
        conflicting
            .keybindings
            .insert("open_git".into(), "m".into());
        conflicting
            .keybindings
            .insert("open_board".into(), "M".into());
        conflicting
            .keybindings
            .insert("toggle_files".into(), "u".into());
        let migrated = normalize_config(conflicting);
        assert!(!migrated.keybindings.contains_key("open_git"));
        assert!(!migrated.keybindings.contains_key("open_board"));
        assert_eq!(
            migrated.keybindings.get("toggle_files").map(String::as_str),
            Some("u")
        );

        let mut current = Config::default();
        current.keybindings.insert("switcher".into(), "m".into());
        let current = normalize_config(current);
        assert_eq!(
            current.keybindings.get("switcher").map(String::as_str),
            Some("m")
        );
    }

    #[test]
    fn explicit_bar_placement_is_distinct_from_a_default_fallback() {
        let mut bars = BarConfig {
            top_right: Vec::new(),
            bottom_right: Vec::new(),
            off: Vec::new(),
        };
        let key = "you.ci:status";

        assert_eq!(
            bars.region_for(key, crate::bar::BarRegion::TopRight),
            Some(crate::bar::BarRegion::TopRight)
        );
        assert!(
            !bars.is_explicitly_placed(key, Some(crate::bar::BarRegion::TopRight)),
            "an effective default is not yet a persisted user preference"
        );

        bars.place(key, Some(crate::bar::BarRegion::TopRight));
        assert!(bars.is_explicitly_placed(key, Some(crate::bar::BarRegion::TopRight)));

        // A malformed duplicate is not treated as idempotent: the next place
        // operation should be allowed to normalize it back to one entry.
        bars.top_right.push(key.to_string());
        assert!(!bars.is_explicitly_placed(key, Some(crate::bar::BarRegion::TopRight)));
    }
}
