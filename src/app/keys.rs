//! Keybindings — the prefix-mode command registry. After the configured prefix, a key
//! triggers a [`Cmd`]. Defaults are listed here; users can rebind any command to
//! a different key in Settings → Keys (persisted to `config.keybindings`). A few
//! fixed aliases (vim `hjkl`, `Tab`/`⇧Tab`, `q`) are always available too.

use std::collections::HashMap;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::*;

/// Legacy terminals using the US number row report Shift+1 through Shift+9 as
/// these symbols. Keep this transport representation separate from the label
/// shown to users, which is `Shift+N` for the matching workspace default.
const SHIFTED_DIGIT_KEYS: [&str; 9] = ["!", "@", "#", "$", "%", "^", "&", "*", "("];

/// Enhanced keyboard protocols may preserve an unshifted US-ASCII key plus a
/// Shift modifier where legacy input reports the resulting symbol directly.
/// Normalize both representations before looking up a prefix command.
fn shifted_ascii_symbol(character: char) -> Option<char> {
    Some(match character {
        '`' => '~',
        '1' => '!',
        '2' => '@',
        '3' => '#',
        '4' => '$',
        '5' => '%',
        '6' => '^',
        '7' => '&',
        '8' => '*',
        '9' => '(',
        '0' => ')',
        '-' => '_',
        '=' => '+',
        '[' => '{',
        ']' => '}',
        '\\' => '|',
        ';' => ':',
        '\'' => '"',
        ',' => '<',
        '.' => '>',
        '/' => '?',
        _ => return None,
    })
}

fn workspace_jump_index(position: u8) -> usize {
    position.saturating_sub(1).min(8) as usize
}

/// Is this a real `Ctrl` chord, or is it AltGr typing a character?
///
/// The Windows console reports AltGr as `CONTROL | ALT` — the layout driver
/// presses left-Ctrl together with right-Alt — so anything that only asks
/// `modifiers.contains(CONTROL)` swallows every AltGr character. On the Spanish
/// layout that is `\ @ # [ ] { } | ~ €`: typing a Windows path into a pane sent
/// `0x1c` instead of `\`, and `[` sent a bare `ESC`.
///
/// Only Windows needs the distinction: X11/macOS terminals deliver an AltGr
/// character with no modifiers at all, and there `Ctrl+Alt+<key>` really is a
/// chord the user meant, so it must keep working.
pub fn is_ctrl_chord(mods: KeyModifiers) -> bool {
    mods.contains(KeyModifiers::CONTROL) && !(cfg!(windows) && mods.contains(KeyModifiers::ALT))
}

const SHORTCUT_MODIFIERS: KeyModifiers = KeyModifiers::CONTROL
    .union(KeyModifiers::ALT)
    .union(KeyModifiers::SHIFT);

/// Ctrl+Space has several equivalent terminal encodings. Prefix and direct
/// shortcuts must share this compatibility boundary.
fn matches_ctrl_space_event(key: &KeyEvent) -> bool {
    let modifiers = key.modifiers & SHORTCUT_MODIFIERS;
    match key.code {
        KeyCode::Null => key.modifiers.is_empty() || key.modifiers == KeyModifiers::CONTROL,
        KeyCode::Char(' ') => modifiers == KeyModifiers::CONTROL,
        // Some terminals retain the physical Shift used to type `@`; both
        // Ctrl+@ forms represent NUL/Ctrl+Space.
        KeyCode::Char('@') => {
            modifiers == KeyModifiers::CONTROL
                || modifiers == (KeyModifiers::CONTROL | KeyModifiers::SHIFT)
        }
        _ => false,
    }
}

/// A prefix-mode command — the thing a key triggers after `Ctrl+Space`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cmd {
    FocusLeft,
    FocusDown,
    FocusUp,
    FocusRight,
    NextPane,
    FocusBack,
    FocusForward,
    NextAttention,
    NextWorkingAgent,
    NextDoneAgent,
    PaneMenu,
    SplitRight,
    SplitDown,
    SplitAuto,
    TransposePane,
    ForkSession,
    ForkSessionDown,
    ClosePane,
    ZoomPane,
    ResizeMode,
    CopyMode,
    NewTab,
    NextTab,
    PrevTab,
    RenameTab,
    NewWorkspace,
    CloseWorkspace,
    NextWorkspace,
    PrevWorkspace,
    JumpWorkspace(u8),
    NewWorktree,
    OpenGit,
    OpenDiff,
    OpenMission,
    OpenCommander,
    OpenBoard,
    OpenSettings,
    OpenSessions,
    ToggleSidebar,
    ToggleRightSidebar,
    FocusWorkspaces,
    /// Focus the AGENTS list. The historical enum/config id remains stable so
    /// existing user keymaps keep working after the command's UX is refined.
    ToggleAgents,
    ToggleAgentScope,
    /// Focus the FILES tree. The historical enum/config id remains stable so
    /// existing user keymaps keep working after the command's UX is refined.
    ToggleFiles,
    Switcher,
    GlobalSearch,
    Detach,
}

impl Cmd {
    /// Every command, grouped for the Settings → Keys list.
    pub const ALL: &'static [Cmd] = &[
        Cmd::FocusLeft,
        Cmd::FocusDown,
        Cmd::FocusUp,
        Cmd::FocusRight,
        Cmd::NextPane,
        Cmd::FocusBack,
        Cmd::FocusForward,
        Cmd::NextAttention,
        Cmd::NextWorkingAgent,
        Cmd::NextDoneAgent,
        Cmd::PaneMenu,
        Cmd::SplitRight,
        Cmd::SplitDown,
        Cmd::SplitAuto,
        Cmd::TransposePane,
        Cmd::ForkSession,
        Cmd::ForkSessionDown,
        Cmd::ClosePane,
        Cmd::ZoomPane,
        Cmd::ResizeMode,
        Cmd::CopyMode,
        Cmd::NewTab,
        Cmd::NextTab,
        Cmd::PrevTab,
        Cmd::RenameTab,
        Cmd::NewWorkspace,
        Cmd::CloseWorkspace,
        Cmd::NextWorkspace,
        Cmd::PrevWorkspace,
        Cmd::JumpWorkspace(1),
        Cmd::JumpWorkspace(2),
        Cmd::JumpWorkspace(3),
        Cmd::JumpWorkspace(4),
        Cmd::JumpWorkspace(5),
        Cmd::JumpWorkspace(6),
        Cmd::JumpWorkspace(7),
        Cmd::JumpWorkspace(8),
        Cmd::JumpWorkspace(9),
        Cmd::NewWorktree,
        Cmd::OpenGit,
        Cmd::OpenDiff,
        Cmd::OpenMission,
        Cmd::OpenCommander,
        Cmd::OpenBoard,
        Cmd::OpenSettings,
        Cmd::OpenSessions,
        Cmd::ToggleSidebar,
        Cmd::ToggleRightSidebar,
        Cmd::FocusWorkspaces,
        Cmd::ToggleAgents,
        Cmd::ToggleAgentScope,
        Cmd::ToggleFiles,
        Cmd::Switcher,
        Cmd::GlobalSearch,
        Cmd::Detach,
    ];

    /// Stable id used as the config key (must never change once shipped).
    pub fn id(self) -> &'static str {
        match self {
            Cmd::FocusLeft => "focus_left",
            Cmd::FocusDown => "focus_down",
            Cmd::FocusUp => "focus_up",
            Cmd::FocusRight => "focus_right",
            Cmd::NextPane => "next_pane",
            Cmd::FocusBack => "focus_back",
            Cmd::FocusForward => "focus_forward",
            Cmd::NextAttention => "next_attention",
            Cmd::NextWorkingAgent => "next_working_agent",
            Cmd::NextDoneAgent => "next_done_agent",
            Cmd::PaneMenu => "pane_menu",
            Cmd::SplitRight => "split_right",
            Cmd::SplitDown => "split_down",
            Cmd::SplitAuto => "split_auto",
            Cmd::TransposePane => "transpose_pane",
            Cmd::ForkSession => "fork_session",
            Cmd::ForkSessionDown => "fork_session_down",
            Cmd::ClosePane => "close_pane",
            Cmd::ZoomPane => "zoom_pane",
            Cmd::ResizeMode => "resize_mode",
            Cmd::CopyMode => "copy_mode",
            Cmd::NewTab => "new_tab",
            Cmd::NextTab => "next_tab",
            Cmd::PrevTab => "prev_tab",
            Cmd::RenameTab => "rename_tab",
            Cmd::NewWorkspace => "new_node",
            Cmd::CloseWorkspace => "close_node",
            Cmd::NextWorkspace => "next_node",
            Cmd::PrevWorkspace => "prev_node",
            Cmd::JumpWorkspace(position) => [
                "jump_workspace_1",
                "jump_workspace_2",
                "jump_workspace_3",
                "jump_workspace_4",
                "jump_workspace_5",
                "jump_workspace_6",
                "jump_workspace_7",
                "jump_workspace_8",
                "jump_workspace_9",
            ][workspace_jump_index(position)],
            Cmd::NewWorktree => "new_worktree",
            Cmd::OpenGit => "open_git",
            Cmd::OpenDiff => "open_diff",
            Cmd::OpenMission => "open_mission",
            Cmd::OpenCommander => "open_commander",
            Cmd::OpenBoard => "open_board",
            Cmd::OpenSettings => "open_settings",
            Cmd::OpenSessions => "open_sessions",
            Cmd::ToggleSidebar => "toggle_sidebar",
            Cmd::ToggleRightSidebar => "toggle_right_sidebar",
            Cmd::FocusWorkspaces => "focus_workspaces",
            Cmd::ToggleAgents => "toggle_agents",
            Cmd::ToggleAgentScope => "toggle_agent_scope",
            Cmd::ToggleFiles => "toggle_files",
            Cmd::Switcher => "switcher",
            Cmd::GlobalSearch => "search",
            Cmd::Detach => "detach",
        }
    }

    /// Human label shown in the Keys list / cheat-sheet, in the active language
    /// (docs/21). `id()` stays the stable English key; only this display label
    /// is localized.
    pub fn label(self, cat: &crate::i18n::Catalog) -> &'static str {
        match self {
            Cmd::FocusLeft => cat.cmd_focus_left,
            Cmd::FocusDown => cat.cmd_focus_down,
            Cmd::FocusUp => cat.cmd_focus_up,
            Cmd::FocusRight => cat.cmd_focus_right,
            Cmd::NextPane => cat.cmd_next_pane,
            Cmd::FocusBack => cat.cmd_focus_back,
            Cmd::FocusForward => cat.cmd_focus_forward,
            Cmd::NextAttention => cat.cmd_next_attention,
            Cmd::NextWorkingAgent => cat.cmd_next_working_agent,
            Cmd::NextDoneAgent => cat.cmd_next_done_agent,
            Cmd::PaneMenu => cat.cmd_pane_menu,
            Cmd::SplitRight => cat.cmd_split_right,
            Cmd::SplitDown => cat.cmd_split_down,
            Cmd::SplitAuto => cat.cmd_split_auto,
            Cmd::TransposePane => cat.menu_transpose,
            Cmd::ForkSession => cat.cmd_fork_session,
            Cmd::ForkSessionDown => cat.cmd_fork_session_down,
            Cmd::ClosePane => cat.cmd_close_pane,
            Cmd::ZoomPane => cat.cmd_zoom_pane,
            Cmd::ResizeMode => cat.cmd_resize_mode,
            Cmd::CopyMode => cat.settings.keys_copy_terminal_text,
            Cmd::NewTab => cat.cmd_new_tab,
            Cmd::NextTab => cat.cmd_next_tab,
            Cmd::PrevTab => cat.cmd_prev_tab,
            Cmd::RenameTab => cat.cmd_rename_tab,
            Cmd::NewWorkspace => cat.cmd_new_workspace,
            Cmd::CloseWorkspace => cat.cmd_close_workspace,
            Cmd::NextWorkspace => cat.cmd_next_workspace,
            Cmd::PrevWorkspace => cat.cmd_prev_workspace,
            Cmd::JumpWorkspace(position) => cat.cmd_jump_workspace[workspace_jump_index(position)],
            Cmd::NewWorktree => cat.cmd_new_worktree,
            Cmd::OpenGit => cat.cmd_open_git,
            Cmd::OpenDiff => cat.cmd_open_diff,
            Cmd::OpenMission => cat.mc_open,
            Cmd::OpenCommander => cat.commander_open,
            Cmd::OpenBoard => cat.cmd_open_board,
            Cmd::OpenSettings => cat.cmd_open_settings,
            Cmd::OpenSessions => cat.cmd_open_sessions,
            Cmd::ToggleSidebar => cat.cmd_toggle_sidebar,
            Cmd::ToggleRightSidebar => cat.cmd_toggle_right_sidebar,
            Cmd::FocusWorkspaces => cat.cmd_focus_workspaces,
            Cmd::ToggleAgents => cat.cmd_toggle_agents,
            Cmd::ToggleAgentScope => cat.cmd_toggle_agent_scope,
            Cmd::ToggleFiles => cat.cmd_toggle_files,
            Cmd::Switcher => cat.cmd_switcher,
            Cmd::GlobalSearch => cat.cmd_search,
            Cmd::Detach => cat.cmd_detach,
        }
    }

    /// Localized group heading for the Settings → Keys list. `Cmd::ALL` is
    /// ordered so each group is contiguous.
    pub fn section(self, cat: &crate::i18n::Catalog) -> &'static str {
        match self {
            Cmd::FocusLeft
            | Cmd::FocusDown
            | Cmd::FocusUp
            | Cmd::FocusRight
            | Cmd::NextPane
            | Cmd::FocusBack
            | Cmd::FocusForward
            | Cmd::NextAttention
            | Cmd::NextWorkingAgent
            | Cmd::NextDoneAgent
            | Cmd::PaneMenu
            | Cmd::SplitRight
            | Cmd::SplitDown
            | Cmd::SplitAuto
            | Cmd::TransposePane
            | Cmd::ForkSession
            | Cmd::ForkSessionDown
            | Cmd::ClosePane
            | Cmd::ZoomPane
            | Cmd::ResizeMode
            | Cmd::CopyMode => cat.settings.keys_sections[0],
            Cmd::NewTab | Cmd::NextTab | Cmd::PrevTab | Cmd::RenameTab => {
                cat.settings.keys_sections[1]
            }
            Cmd::NewWorkspace
            | Cmd::CloseWorkspace
            | Cmd::NextWorkspace
            | Cmd::PrevWorkspace
            | Cmd::JumpWorkspace(_)
            | Cmd::NewWorktree => cat.settings.keys_sections[2],
            Cmd::OpenGit
            | Cmd::OpenDiff
            | Cmd::OpenMission
            | Cmd::OpenCommander
            | Cmd::OpenBoard
            | Cmd::OpenSettings
            | Cmd::ToggleSidebar
            | Cmd::ToggleRightSidebar
            | Cmd::FocusWorkspaces
            | Cmd::ToggleAgents
            | Cmd::ToggleAgentScope
            | Cmd::ToggleFiles
            | Cmd::GlobalSearch => cat.settings.keys_sections[3],
            Cmd::OpenSessions | Cmd::Switcher | Cmd::Detach => cat.settings.keys_sections[4],
        }
    }

    /// Default key (a [`key_string`] value).
    pub fn default_key(self) -> &'static str {
        match self {
            Cmd::FocusLeft => "←",
            Cmd::FocusDown => "↓",
            Cmd::FocusUp => "↑",
            Cmd::FocusRight => "→",
            Cmd::NextPane => ";",
            Cmd::FocusBack => "[",
            Cmd::FocusForward => "]",
            // Right-hand cluster on the period key: `.` is Blocked, `'` is
            // Working and needs no Shift, and `>` is Shift+. for Done.
            Cmd::NextAttention => ".",
            Cmd::NextWorkingAgent => "'",
            Cmd::NextDoneAgent => ">",
            // The pane menu is the unshifted key above Tab.
            Cmd::PaneMenu => "`",
            Cmd::SplitRight => "v",
            Cmd::SplitDown => "s",
            Cmd::SplitAuto => "+",
            Cmd::TransposePane => "T",
            Cmd::ForkSession => "f",
            Cmd::ForkSessionDown => "F",
            Cmd::ClosePane => "x",
            Cmd::ZoomPane => "z",
            Cmd::ResizeMode => "r",
            Cmd::CopyMode => "y",
            Cmd::NewTab => "c",
            Cmd::NextTab => "n",
            Cmd::PrevTab => "p",
            // `,` renames the tab on both luvus and tmux (tmux's rename-window).
            Cmd::RenameTab => ",",
            Cmd::NewWorkspace => "N",
            Cmd::CloseWorkspace => "D",
            Cmd::NextWorkspace => "u",
            Cmd::PrevWorkspace => "U",
            Cmd::JumpWorkspace(position) => SHIFTED_DIGIT_KEYS[workspace_jump_index(position)],
            Cmd::NewWorktree => "G",
            Cmd::OpenGit => "g",
            Cmd::OpenDiff => "i",
            Cmd::OpenMission => "m",
            Cmd::OpenCommander => "Enter",
            Cmd::OpenBoard => "o",
            // `=` opens Settings (`,` now renames the tab, matching tmux). The
            // Menu button is always available too, so this is just the shortcut.
            Cmd::OpenSettings => "=",
            Cmd::OpenSessions => "t",
            Cmd::ToggleSidebar => "b",
            Cmd::ToggleRightSidebar => "B",
            Cmd::FocusWorkspaces => "w",
            Cmd::ToggleAgents => "a",
            Cmd::ToggleAgentScope => "A",
            Cmd::ToggleFiles => "e",
            Cmd::Switcher => "M",
            Cmd::GlobalSearch => "/",
            Cmd::Detach => "d",
        }
    }

    /// Every default key for this command: the primary [`default_key`] plus any
    /// fixed aliases (vim `hjkl`, `Tab`/`⇧Tab`, `q`, `X`, `-`). Declaring the
    /// aliases here (docs/64) is what removes the hidden hardcoded alias block
    /// from `build_keymap` — every binding now flows through this list or a user
    /// override, so nothing is bound behind the user's back.
    pub fn default_keys(self) -> Vec<&'static str> {
        let mut keys = match self.default_key() {
            "" => Vec::new(),
            key => vec![key],
        };
        let aliases: &[&str] = match self {
            Cmd::FocusLeft => &["h"],
            Cmd::FocusDown => &["j"],
            Cmd::FocusUp => &["k"],
            Cmd::FocusRight => &["l"],
            Cmd::Detach => &["q"],
            Cmd::ClosePane => &["X"],
            Cmd::SplitDown => &["-"],
            Cmd::NextTab => &["⇥"],
            Cmd::PrevTab => &["⇧⇥"],
            _ => &[],
        };
        keys.extend_from_slice(aliases);
        keys
    }
}

/// Total reference rows (not counting the section headings) — the authoritative
/// count for the Keys-tab cursor, which steps through commands then these.
pub fn key_reference_rows() -> usize {
    crate::i18n::settings::KEY_REFERENCE_KEYS
        .iter()
        .map(|rows| rows.len())
        .sum()
}

/// Canonical string for a command key after the prefix has been consumed.
/// Used both to match presses and to display/store bindings.
pub fn key_string(key: &KeyEvent) -> Option<String> {
    Some(match key.code {
        KeyCode::Char(character) if key.modifiers.contains(KeyModifiers::SHIFT) => {
            shifted_ascii_symbol(character)
                .unwrap_or(character)
                .to_string()
        }
        KeyCode::Char(c) => c.to_string(),
        KeyCode::Left => "←".into(),
        KeyCode::Right => "→".into(),
        KeyCode::Up => "↑".into(),
        KeyCode::Down => "↓".into(),
        KeyCode::Tab => "⇥".into(),
        KeyCode::BackTab => "⇧⇥".into(),
        KeyCode::Enter => "Enter".into(),
        _ => return None,
    })
}

/// The prefix chord that opens command mode (docs/64). Safe single-key
/// prefixes are F1-F12. Character/Space prefixes must carry Ctrl or Alt so a
/// plain typed key can never disappear into command mode. Shift is supported
/// on function keys, where terminals can preserve it reliably.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrefixSpec {
    modifiers: KeyModifiers,
    code: KeyCode,
}

impl Default for PrefixSpec {
    fn default() -> Self {
        Self {
            modifiers: KeyModifiers::CONTROL,
            code: KeyCode::Char(' '),
        }
    }
}

impl PrefixSpec {
    /// Parse canonical specs such as `ctrl+space`, `alt+\`, `shift+f12`, or
    /// plain `f12`. Bare text remains invalid because it would swallow typing.
    pub fn parse(s: &str) -> Option<Self> {
        let mut modifiers = KeyModifiers::NONE;
        let mut code = None;
        for raw in s.split('+') {
            let part = raw.trim().to_ascii_lowercase();
            match part.as_str() {
                "" => {}
                "ctrl" | "control" => modifiers.insert(KeyModifiers::CONTROL),
                // `meta` was historically treated as an Alt alias in config.
                "alt" | "option" | "opt" | "meta" => modifiers.insert(KeyModifiers::ALT),
                "shift" => modifiers.insert(KeyModifiers::SHIFT),
                "space" | "spc" if code.is_none() => code = Some(KeyCode::Char(' ')),
                "plus" if code.is_none() => code = Some(KeyCode::Char('+')),
                other if code.is_none() => {
                    if let Some(number) = other
                        .strip_prefix('f')
                        .and_then(|value| value.parse::<u8>().ok())
                        .filter(|number| (1..=12).contains(number))
                    {
                        code = Some(KeyCode::F(number));
                    } else if other.chars().count() == 1 && other.is_ascii() {
                        code = Some(KeyCode::Char(other.chars().next()?));
                    } else {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        let code = code?;
        let is_function = matches!(code, KeyCode::F(1..=12));
        let carries_non_text_modifier =
            modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if !is_function && (!carries_non_text_modifier || modifiers.contains(KeyModifiers::SHIFT)) {
            return None;
        }
        Some(Self { modifiers, code })
    }

    /// Canonical persisted representation.
    pub fn spec(&self) -> String {
        let mut parts = Vec::new();
        if self.modifiers.contains(KeyModifiers::CONTROL) {
            parts.push("ctrl".to_string());
        }
        if self.modifiers.contains(KeyModifiers::ALT) {
            parts.push("alt".to_string());
        }
        if self.modifiers.contains(KeyModifiers::SHIFT) {
            parts.push("shift".to_string());
        }
        parts.push(match self.code {
            KeyCode::Char(' ') => "space".to_string(),
            KeyCode::Char('+') => "plus".to_string(),
            KeyCode::Char(character) => character.to_ascii_lowercase().to_string(),
            KeyCode::F(number) => format!("f{number}"),
            _ => unreachable!("PrefixSpec only stores supported keys"),
        });
        parts.join("+")
    }

    /// The normalized event used when a double prefix forwards the literal key
    /// through the same PTY encoder as ordinary input.
    pub fn key_event(&self) -> KeyEvent {
        KeyEvent::new(self.code, self.modifiers)
    }

    /// Match the exact configured chord. Ctrl+Space keeps its NUL/Ctrl+@ legacy
    /// compatibility because those encodings cannot carry complete modifiers.
    pub fn matches(&self, key: &KeyEvent) -> bool {
        if key
            .modifiers
            .intersects(KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META)
        {
            return false;
        }
        if self.code == KeyCode::Char(' ') && self.modifiers == KeyModifiers::CONTROL {
            return matches_ctrl_space_event(key);
        }
        if key.modifiers & SHORTCUT_MODIFIERS != self.modifiers {
            return false;
        }
        match (self.code, key.code) {
            (KeyCode::Char(expected), KeyCode::Char(actual)) => {
                expected.eq_ignore_ascii_case(&actual)
            }
            (expected, actual) => expected == actual,
        }
    }

    /// Human label used by Settings and the status line.
    pub fn label(&self) -> String {
        let mut parts = Vec::new();
        if self.modifiers.contains(KeyModifiers::CONTROL) {
            parts.push("Ctrl".to_string());
        }
        if self.modifiers.contains(KeyModifiers::ALT) {
            parts.push("Alt".to_string());
        }
        if self.modifiers.contains(KeyModifiers::SHIFT) {
            parts.push("Shift".to_string());
        }
        parts.push(match self.code {
            KeyCode::Char(' ') => "Space".to_string(),
            KeyCode::Char(character) => character.to_ascii_uppercase().to_string(),
            KeyCode::F(number) => format!("F{number}"),
            _ => unreachable!("PrefixSpec only stores supported keys"),
        });
        parts.join("+")
    }
}

/// An opt-in shortcut handled directly in normal mode, without first entering
/// prefix mode. The configuration stores semantic keys (`alt+right`), never
/// terminal byte sequences, because the client has already decoded those bytes
/// into a [`KeyEvent`] before application dispatch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectKeySpec {
    modifiers: KeyModifiers,
    code: KeyCode,
}

impl DirectKeySpec {
    pub fn parse(spec: &str) -> Option<Self> {
        let mut modifiers = KeyModifiers::NONE;
        let mut code = None;
        for raw in spec.split('+') {
            let part = raw.trim().to_ascii_lowercase();
            match part.as_str() {
                "" => {}
                "ctrl" | "control" => modifiers.insert(KeyModifiers::CONTROL),
                "alt" | "option" | "opt" => modifiers.insert(KeyModifiers::ALT),
                "shift" => modifiers.insert(KeyModifiers::SHIFT),
                "left" if code.is_none() => code = Some(KeyCode::Left),
                "right" if code.is_none() => code = Some(KeyCode::Right),
                "up" if code.is_none() => code = Some(KeyCode::Up),
                "down" if code.is_none() => code = Some(KeyCode::Down),
                "home" if code.is_none() => code = Some(KeyCode::Home),
                "end" if code.is_none() => code = Some(KeyCode::End),
                "pageup" | "page-up" if code.is_none() => code = Some(KeyCode::PageUp),
                "pagedown" | "page-down" if code.is_none() => code = Some(KeyCode::PageDown),
                "tab" if code.is_none() => code = Some(KeyCode::Tab),
                "enter" | "return" if code.is_none() => code = Some(KeyCode::Enter),
                "esc" | "escape" if code.is_none() => code = Some(KeyCode::Esc),
                "delete" | "del" if code.is_none() => code = Some(KeyCode::Delete),
                "insert" | "ins" if code.is_none() => code = Some(KeyCode::Insert),
                "space" | "spc" if code.is_none() => code = Some(KeyCode::Char(' ')),
                "plus" if code.is_none() => code = Some(KeyCode::Char('+')),
                other if code.is_none() => {
                    if let Some(number) = other
                        .strip_prefix('f')
                        .and_then(|value| value.parse::<u8>().ok())
                        .filter(|number| (1..=12).contains(number))
                    {
                        code = Some(KeyCode::F(number));
                    } else if other.chars().count() == 1 && other.is_ascii() {
                        code = Some(KeyCode::Char(other.chars().next()?));
                    } else {
                        return None;
                    }
                }
                _ => return None,
            }
        }

        let code = code?;
        if modifiers.is_empty() {
            return None;
        }
        if matches!(code, KeyCode::Char(_))
            && !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return None;
        }
        Some(Self { modifiers, code })
    }

    /// Whether prefix dispatch consumes any event accepted by this direct chord.
    pub fn is_reserved_by(&self, prefix: &PrefixSpec) -> bool {
        prefix.matches(&KeyEvent::new(self.code, self.modifiers))
            || self.matches(&prefix.key_event())
    }

    /// Canonical, user-facing label for the parsed semantic chord.
    pub fn label(&self) -> String {
        let mut parts = Vec::new();
        if self.modifiers.contains(KeyModifiers::CONTROL) {
            parts.push("Ctrl".to_string());
        }
        if self.modifiers.contains(KeyModifiers::ALT) {
            parts.push("Alt".to_string());
        }
        if self.modifiers.contains(KeyModifiers::SHIFT) {
            parts.push("Shift".to_string());
        }
        parts.push(match self.code {
            KeyCode::Left => "Left".to_string(),
            KeyCode::Right => "Right".to_string(),
            KeyCode::Up => "Up".to_string(),
            KeyCode::Down => "Down".to_string(),
            KeyCode::Home => "Home".to_string(),
            KeyCode::End => "End".to_string(),
            KeyCode::PageUp => "PageUp".to_string(),
            KeyCode::PageDown => "PageDown".to_string(),
            KeyCode::Tab => "Tab".to_string(),
            KeyCode::Enter => "Enter".to_string(),
            KeyCode::Esc => "Esc".to_string(),
            KeyCode::Delete => "Delete".to_string(),
            KeyCode::Insert => "Insert".to_string(),
            KeyCode::Char(' ') => "Space".to_string(),
            KeyCode::Char(character) => character.to_ascii_uppercase().to_string(),
            KeyCode::F(number) => format!("F{number}"),
            _ => unreachable!("DirectKeySpec only stores supported keys"),
        });
        parts.join("+")
    }

    fn matches(&self, key: &KeyEvent) -> bool {
        if key
            .modifiers
            .intersects(KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META)
        {
            return false;
        }
        if self.code == KeyCode::Char(' ') && self.modifiers == KeyModifiers::CONTROL {
            return matches_ctrl_space_event(key);
        }
        if key.modifiers & SHORTCUT_MODIFIERS != self.modifiers {
            return false;
        }
        // A Windows AltGr character is reported as Ctrl+Alt. Never turn typed
        // characters into direct commands merely because their layout needs
        // AltGr; navigation keys with the same modifiers remain bindable.
        if cfg!(windows)
            && matches!(key.code, KeyCode::Char(_))
            && key
                .modifiers
                .contains(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        match (self.code, key.code) {
            (KeyCode::Char(expected), KeyCode::Char(actual)) => {
                expected.eq_ignore_ascii_case(&actual)
            }
            (KeyCode::Tab, KeyCode::BackTab) => self.modifiers.contains(KeyModifiers::SHIFT),
            (expected, actual) => expected == actual,
        }
    }
}

pub type DirectKeymap = Vec<(DirectKeySpec, Cmd)>;

/// Build only explicitly configured direct shortcuts. Unlike prefix bindings,
/// this has no defaults: normal pane input remains untouched after upgrades.
pub fn build_direct_keymap(overrides: &HashMap<String, String>) -> DirectKeymap {
    let mut bindings: DirectKeymap = Vec::new();
    for &cmd in Cmd::ALL {
        let Some(spec) = overrides
            .get(cmd.id())
            .filter(|spec| !spec.is_empty())
            .and_then(|spec| DirectKeySpec::parse(spec))
        else {
            continue;
        };
        if let Some(index) = bindings.iter().position(|(existing, _)| *existing == spec) {
            bindings.remove(index);
        }
        bindings.push((spec, cmd));
    }
    bindings
}

pub fn direct_command(bindings: &DirectKeymap, key: &KeyEvent) -> Option<Cmd> {
    bindings
        .iter()
        .find_map(|(spec, command)| spec.matches(key).then_some(*command))
}

pub fn validate_direct_keybindings(overrides: &HashMap<String, String>) -> Result<(), String> {
    for &cmd in Cmd::ALL {
        if let Some(spec) = overrides.get(cmd.id()).filter(|spec| !spec.is_empty()) {
            if DirectKeySpec::parse(spec).is_none() {
                return Err(format!(
                    "direct binding {} must be a modified semantic key such as alt+right",
                    cmd.id()
                ));
            }
        }
    }
    Ok(())
}

/// Build the active `key → Cmd` map from the (id → key) config overrides on top
/// of every command's [`Cmd::default_keys`] (docs/64). There is no separate
/// hardcoded alias block: aliases are just extra default keys, so a user who
/// rebinds a command replaces its whole default set, and one who leaves it alone
/// gets the vim/Tab aliases exactly as before.
pub fn build_keymap(overrides: &HashMap<String, String>) -> HashMap<String, Cmd> {
    let mut m = HashMap::new();
    // 1) Explicit overrides first — they always win over any default.
    for &cmd in Cmd::ALL {
        if let Some(k) = overrides.get(cmd.id()) {
            if !k.is_empty() {
                m.insert(k.clone(), cmd);
            }
            // An empty override means "explicitly unbound": it claims nothing and
            // (via the `contains_key` check below) suppresses this command's
            // defaults too.
        }
    }
    // 2) Defaults fill any slot an override hasn't claimed, but only for commands
    //    the user hasn't rebound or unbound.
    for &cmd in Cmd::ALL {
        if overrides.contains_key(cmd.id()) {
            continue;
        }
        for k in cmd.default_keys() {
            m.entry(k.to_string()).or_insert(cmd);
        }
    }
    m
}

/// A named keybinding preset (docs/64): a prefix chord plus a set of command
/// overrides. Applying one is a batch of the same edits Settings → Keys makes by
/// hand, so a user can still tweak individual keys afterward.
pub struct Preset {
    /// Stable id used by config / the Settings chooser (`"default"`, `"tmux"`).
    pub id: &'static str,
    /// Human label for the Settings chooser.
    pub label: &'static str,
    /// The prefix spec this preset sets (`"ctrl+space"`, `"ctrl+b"`).
    pub prefix: &'static str,
    /// Command overrides (`cmd_id → key`). Anything absent keeps its default key.
    pub binds: &'static [(&'static str, &'static str)],
}

impl Preset {
    pub fn localized_label(&self, cat: &crate::i18n::Catalog) -> &'static str {
        match self.id {
            "default" => cat.settings.preset_default,
            "function" => cat.settings.preset_function,
            "tmux" => cat.settings.preset_tmux,
            _ => self.label,
        }
    }
}

/// The built-in presets. `default` restores luvus's own keys; `tmux` matches the
/// muscle memory of a tmux user (`Ctrl+b` prefix, `%`/`"` splits) - most other
/// tmux keys (`c`/`n`/`p`/`x`/`z`/`d`) already agree with luvus's defaults.
pub fn presets() -> &'static [Preset] {
    &[
        Preset {
            id: "default",
            label: "luvus (default)",
            prefix: "ctrl+space",
            binds: &[],
        },
        Preset {
            id: "function",
            label: "no-Ctrl (F12)",
            prefix: "f12",
            binds: &[],
        },
        Preset {
            id: "tmux",
            label: "tmux",
            prefix: "ctrl+b",
            binds: &[
                // tmux splits: `%` = left/right, `"` = top/bottom.
                ("split_right", "%"),
                ("split_down", "\""),
                // `o` cycles to the next pane (rename is `,` by default already).
                ("next_pane", "o"),
                // `(` / `)` step to the previous / next session (luvus workspace).
                ("prev_node", "("),
                ("next_node", ")"),
                // tmux reserves `w` for its choose-tree equivalent below.
                ("focus_workspaces", ""),
                // These workspace defaults use the same legacy terminal symbols
                // as tmux's split and previous-session keys. Mark them honestly
                // unbound instead of displaying shortcuts that cannot run.
                ("jump_workspace_5", ""),
                ("jump_workspace_9", ""),
                // `w` opens the jump palette (tmux's choose-window / -tree); the
                // scope chips inside narrow it to tabs, workspaces, or agents.
                ("switcher", "w"),
            ],
        },
    ]
}

impl App {
    /// The key currently bound to `cmd` (override or default), for display.
    pub fn key_for(&self, cmd: Cmd) -> String {
        let key = self
            .config
            .keybindings
            .get(cmd.id())
            .cloned()
            .unwrap_or_else(|| cmd.default_key().to_string());
        if let Cmd::JumpWorkspace(position) = cmd {
            if key == SHIFTED_DIGIT_KEYS[workspace_jump_index(position)] {
                return format!("Shift+{}", workspace_jump_index(position) + 1);
            }
        }
        key
    }

    /// Rebind `cmd` to `key`, persist, and rebuild the active keymap. If `key`
    /// was used by another command, that one is cleared (so it can be rebound).
    pub fn rebind(&mut self, cmd: Cmd, key: String) {
        // Steal the key only from other commands that *explicitly* bound it, so we
        // never leave two overrides fighting for one key. A command that merely
        // has it as a default yields on its own in `build_keymap` (or_insert).
        let others: Vec<String> = self
            .config
            .keybindings
            .iter()
            .filter(|(id, k)| id.as_str() != cmd.id() && !k.is_empty() && **k == key)
            .map(|(id, _)| id.clone())
            .collect();
        for id in others {
            self.config.keybindings.insert(id, String::new());
        }
        self.config.keybindings.insert(cmd.id().to_string(), key);
        self.keymap = build_keymap(&self.config.keybindings);
        self.persist_config();
    }

    /// Reset `cmd` to its default key (drop any override), persist, and rebuild.
    pub fn reset_binding(&mut self, cmd: Cmd) {
        self.config.keybindings.remove(cmd.id());
        self.keymap = build_keymap(&self.config.keybindings);
        self.persist_config();
    }

    /// Set the command-mode prefix from a safe spec such as `ctrl+b`, `alt+\`,
    /// or `f12` (docs/64). Plain text keys are rejected so normal typing cannot
    /// disappear into command mode. On success it applies live and persists.
    pub fn set_prefix(&mut self, spec: &str) -> bool {
        match PrefixSpec::parse(spec) {
            Some(p) => {
                self.config.prefix = p.spec();
                self.prefix = p;
                self.persist_config();
                true
            }
            None => false,
        }
    }

    /// Apply a named keybinding preset (docs/64): set the prefix and replace the
    /// keybinding overrides with the preset's, then rebuild + persist. `"default"`
    /// clears every override back to luvus's built-in keys. Returns `false` for an
    /// unknown preset name.
    pub fn apply_preset(&mut self, name: &str) -> bool {
        let Some(preset) = presets().iter().find(|p| p.id == name) else {
            return false;
        };
        self.config.keybindings.clear();
        for (id, key) in preset.binds {
            self.config
                .keybindings
                .insert((*id).to_string(), (*key).to_string());
        }
        self.set_prefix(preset.prefix); // also saves config
        self.keymap = build_keymap(&self.config.keybindings);
        self.persist_config();
        true
    }

    /// Run a prefix command.
    pub fn run_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::FocusLeft => self.focus_dir(Dir::Left),
            Cmd::FocusDown => self.focus_dir(Dir::Down),
            Cmd::FocusUp => self.focus_dir(Dir::Up),
            Cmd::FocusRight => self.focus_dir(Dir::Right),
            Cmd::NextPane => self.focus_next_pane(),
            Cmd::FocusBack => self.focus_history_back(),
            Cmd::FocusForward => self.focus_history_forward(),
            Cmd::NextAttention => self.focus_next_attention(),
            Cmd::NextWorkingAgent => self.focus_next_working_agent(),
            Cmd::NextDoneAgent => self.focus_next_done_agent(),
            Cmd::PaneMenu => self.open_focused_pane_menu(),
            Cmd::SplitRight => self.split(Axis::Col),
            Cmd::SplitDown => self.split(Axis::Row),
            Cmd::SplitAuto => self.split_auto(),
            Cmd::TransposePane => {
                if let Some(pane) = self
                    .workspaces
                    .get(self.active_ws)
                    .and_then(|ws| ws.tabs.get(ws.active_tab))
                    .map(|tab| tab.layout.focus)
                {
                    self.transpose_pane(pane);
                }
            }
            // Fork the focused agent pane's session into a new pane (no-op if it
            // isn't a fork-capable agent).
            Cmd::ForkSession => {
                self.fork_pane(self.layout().focus);
            }
            Cmd::ForkSessionDown => {
                self.fork_pane_toward(self.layout().focus, Axis::Row);
            }
            Cmd::ClosePane => {
                // A git tab / orchestration board has no real pane — close the
                // dashboard tab instead.
                if self.active_is_git() {
                    self.close_git_tab();
                } else if self.active_is_orch() {
                    self.close_orch_board();
                } else if self.active_is_mission() {
                    self.close_mission_tab();
                } else {
                    self.close_pane(self.layout().focus);
                }
            }
            Cmd::ZoomPane => self.zoomed = !self.zoomed,
            Cmd::ResizeMode => self.enter_resize_mode(),
            Cmd::CopyMode => {
                self.begin_copy_mode();
            }
            Cmd::NewTab => self.new_tab(),
            Cmd::NextTab => self.cycle_tab(1),
            Cmd::PrevTab => self.cycle_tab(-1),
            Cmd::RenameTab => {
                let i = self.ws().active_tab;
                self.open_tab_rename(i);
            }
            Cmd::NewWorkspace => self.open_folder_picker(),
            Cmd::CloseWorkspace => {
                let i = self.active_ws;
                self.close_workspace(i);
            }
            Cmd::NextWorkspace => self.cycle_workspace(1),
            Cmd::PrevWorkspace => self.cycle_workspace(-1),
            Cmd::JumpWorkspace(position) => {
                let Some(index) = position.checked_sub(1).filter(|&index| index < 9) else {
                    return;
                };
                if let Some(&(workspace, _)) =
                    self.workspace_display_order().get(usize::from(index))
                {
                    let tab = self.workspaces[workspace].active_tab;
                    let pane = self.workspaces[workspace].tabs[tab].layout.focus;
                    self.focus_location(workspace, tab, pane);
                }
            }
            Cmd::NewWorktree => self.open_worktree_prompt(),
            Cmd::OpenGit => self.open_git_tab_active(),
            Cmd::OpenDiff => self.focus_diff_list(),
            Cmd::OpenMission => self.open_mission_control(self.active_ws),
            Cmd::OpenCommander => self.open_commander(),
            Cmd::OpenBoard => self.open_orch_board(),
            Cmd::OpenSettings => self.open_settings(),
            Cmd::OpenSessions => self.open_named_session_menu(),
            Cmd::ToggleSidebar => self.toggle_all_sides(),
            Cmd::ToggleRightSidebar => self.toggle_side(crate::app::Side::Right),
            Cmd::FocusWorkspaces => self.focus_workspaces_dock(),
            Cmd::ToggleAgents => self.focus_agents_dock(),
            Cmd::ToggleAgentScope => {
                self.set_agents_scope(!self.agents_this_workspace);
            }
            Cmd::ToggleFiles => self.focus_files_tree(),
            Cmd::Switcher => self.toggle_switcher(),
            Cmd::GlobalSearch => self.toggle_search(),
            Cmd::Detach => self.detach_requested = true,
        }
    }

    /// Jump focus to the next agent pane in `state`, cycling in the same
    /// workspace → tab → pane order as the AGENTS sidebar. Cross-workspace
    /// jumps flow through [`focus_pane_global`] so previous-focus navigation
    /// can return to the pane the user came from.
    fn focus_next_agent_in_state(
        &mut self,
        state: crate::ui::theme::State,
        empty_message: &'static str,
    ) {
        let mut matches = Vec::new();
        for ws in &self.workspaces {
            for tab in &ws.tabs {
                for id in tab.layout.leaves() {
                    if let Some(status) = self.status.get(&id) {
                        let is_agent = self.is_status_reporter_pane(id);
                        if is_agent && status.state == state {
                            matches.push(id);
                        }
                    }
                }
            }
        }
        if matches.is_empty() {
            self.show_toast(empty_message);
            return;
        }
        let focus = self.layout().focus;
        let next = match matches.iter().position(|&id| id == focus) {
            Some(index) => matches[(index + 1) % matches.len()],
            None => matches[0],
        };
        self.focus_pane_global(next);
    }

    /// Jump to the next Blocked agent that needs user attention.
    pub fn focus_next_attention(&mut self) {
        self.focus_next_agent_in_state(
            crate::ui::theme::State::Blocked,
            self.catalog.no_agents_waiting,
        );
    }

    /// Jump to the next agent that is currently working.
    pub fn focus_next_working_agent(&mut self) {
        self.focus_next_agent_in_state(
            crate::ui::theme::State::Working,
            self.catalog.no_agents_working,
        );
    }

    /// Jump to the next agent that finished while unfocused.
    pub fn focus_next_done_agent(&mut self) {
        self.focus_next_agent_in_state(crate::ui::theme::State::Done, self.catalog.no_agents_done);
    }
}

#[cfg(test)]
mod tests;
