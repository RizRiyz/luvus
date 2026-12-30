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
mod tests {
    use super::*;

    #[test]
    fn defaults_and_aliases_resolve() {
        let m = build_keymap(&HashMap::new());
        assert_eq!(m.get("←"), Some(&Cmd::FocusLeft));
        assert_eq!(m.get("h"), Some(&Cmd::FocusLeft)); // vim alias
        assert_eq!(m.get("⇥"), Some(&Cmd::NextTab));
        assert_eq!(m.get("N"), Some(&Cmd::NewWorkspace));
        // `,` renames the tab (tmux-compatible); Settings moved to `=`.
        assert_eq!(m.get(","), Some(&Cmd::RenameTab));
        assert_eq!(m.get("="), Some(&Cmd::OpenSettings));
        assert_eq!(m.get("Enter"), Some(&Cmd::OpenCommander));
        assert_eq!(Cmd::OpenCommander.id(), "open_commander");
        assert_eq!(m.get("t"), Some(&Cmd::OpenSessions));
        assert_eq!(m.get("y"), Some(&Cmd::CopyMode));
        assert_eq!(m.get(";"), Some(&Cmd::NextPane));
        assert_eq!(m.get("["), Some(&Cmd::FocusBack));
        assert_eq!(m.get("]"), Some(&Cmd::FocusForward));
        assert_eq!(m.get("."), Some(&Cmd::NextAttention));
        assert_eq!(m.get("'"), Some(&Cmd::NextWorkingAgent));
        assert_eq!(m.get(">"), Some(&Cmd::NextDoneAgent));
        assert_eq!(m.get("`"), Some(&Cmd::PaneMenu));
        assert_eq!(m.get("M"), Some(&Cmd::Switcher));
        assert_eq!(m.get("w"), Some(&Cmd::FocusWorkspaces));
        assert_eq!(m.get("u"), Some(&Cmd::NextWorkspace));
        assert_eq!(m.get("U"), Some(&Cmd::PrevWorkspace));
        assert_eq!(m.get("a"), Some(&Cmd::ToggleAgents));
        assert_eq!(m.get("A"), Some(&Cmd::ToggleAgentScope));
        assert_eq!(m.get("+"), Some(&Cmd::SplitAuto));
        assert_eq!(m.get("T"), Some(&Cmd::TransposePane));
        // Every command is reachable by at least one default binding.
        for &c in Cmd::ALL {
            assert!(m.values().any(|v| *v == c), "{c:?} default binding");
        }
    }

    #[test]
    fn workspace_jump_ids_are_stable_and_rebindable() {
        let mut overrides = HashMap::new();
        let defaults = ["!", "@", "#", "$", "%", "^", "&", "*", "("];
        for (position, default) in (1..=9).zip(defaults) {
            let command = Cmd::JumpWorkspace(position);
            assert_eq!(command.id(), format!("jump_workspace_{position}"));
            assert_eq!(command.default_keys(), vec![default]);
        }

        overrides.insert("jump_workspace_4".into(), "u".into());
        assert_eq!(
            build_keymap(&overrides).get("u"),
            Some(&Cmd::JumpWorkspace(4))
        );
        assert!(!build_keymap(&overrides).contains_key("$"));

        overrides.insert("jump_workspace_4".into(), String::new());
        assert!(!build_keymap(&overrides)
            .values()
            .any(|command| *command == Cmd::JumpWorkspace(4)));
    }

    #[test]
    fn workspace_jump_defaults_use_chord_labels_only_for_display() {
        let _env = crate::persist::test_env("workspace-jump-display-labels");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();

        for position in 1..=9 {
            assert_eq!(
                app.key_for(Cmd::JumpWorkspace(position)),
                format!("Shift+{position}")
            );
        }

        app.config
            .keybindings
            .insert("jump_workspace_1".into(), "u".into());
        app.config
            .keybindings
            .insert("jump_workspace_2".into(), String::new());
        assert_eq!(app.key_for(Cmd::JumpWorkspace(1)), "u");
        assert_eq!(app.key_for(Cmd::JumpWorkspace(2)), "");
    }

    #[test]
    fn workspace_jump_uses_sidebar_order_and_preserves_target_focus() {
        let _env = crate::persist::test_env("jump-workspace-display-order");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.workspaces[0].worktree = None;
        let focus = app.layout().focus;
        for position in 2..=3 {
            app.workspaces.push(Workspace {
                id: crate::ids::public_id("workspace"),
                name: format!("workspace-{position}"),
                cwd: std::path::PathBuf::from(format!("/tmp/workspace-{position}")),
                branch: None,
                git_ahead_behind: None,
                worktree: None,
                tabs: vec![Tab::panes(TileLayout::new(focus))],
                active_tab: 0,
                pinned: position == 3,
            });
        }
        app.workspaces[2]
            .tabs
            .push(Tab::panes(TileLayout::new(focus)));
        app.workspaces[2].active_tab = 1;

        assert_eq!(
            app.workspace_display_order(),
            vec![(2, false), (0, false), (1, false)]
        );
        app.run_cmd(Cmd::JumpWorkspace(1));
        assert_eq!(app.active_ws, 2, "position resolves through sidebar order");
        assert_eq!(app.ws().active_tab, 1, "target active tab is preserved");
        assert_eq!(
            app.layout().focus,
            focus,
            "target focused pane is preserved"
        );

        app.run_cmd(Cmd::JumpWorkspace(9));
        assert_eq!(app.active_ws, 2, "an unavailable position is a no-op");
        app.run_cmd(Cmd::JumpWorkspace(0));
        assert_eq!(app.active_ws, 2, "position zero is a no-op");
        app.run_cmd(Cmd::JumpWorkspace(10));
        assert_eq!(app.active_ws, 2, "an unsupported position is a no-op");
    }

    #[test]
    fn open_sessions_command_opens_the_named_session_menu() {
        let _env = crate::persist::test_env("open-sessions-key");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.server_mode = true;

        app.run_cmd(Cmd::OpenSessions);

        assert!(app.named_session_menu.is_some());
    }

    #[test]
    fn legacy_switcher_override_does_not_mask_mission() {
        let mut config = crate::config::Config {
            version: 1,
            ..Default::default()
        };
        config.keybindings.insert("switcher".into(), "m".into());

        let config = crate::config::normalize_config(config);
        let map = build_keymap(&config.keybindings);
        assert_eq!(map.get("m"), Some(&Cmd::OpenMission));
        assert_eq!(map.get("M"), Some(&Cmd::Switcher));
    }

    #[test]
    fn legacy_m_and_uppercase_m_collisions_keep_both_entrypoints_usable() {
        for occupied in ["m", "M"] {
            let mut config = crate::config::Config {
                version: 1,
                ..Default::default()
            };
            config
                .keybindings
                .insert("open_git".into(), occupied.into());

            let config = crate::config::normalize_config(config);
            let map = build_keymap(&config.keybindings);
            assert_eq!(map.get("m"), Some(&Cmd::OpenMission));
            assert_eq!(map.get("M"), Some(&Cmd::Switcher));
        }
    }

    #[test]
    fn rebind_moves_the_key() {
        let mut o = HashMap::new();
        o.insert(Cmd::NewTab.id().to_string(), "t".to_string());
        let m = build_keymap(&o);
        assert_eq!(m.get("t"), Some(&Cmd::NewTab));
        assert_ne!(m.get("c"), Some(&Cmd::NewTab)); // old default freed
    }

    #[test]
    fn copy_mode_binding_is_editable_like_every_other_prefix_command() {
        let _env = crate::persist::test_env("copy-mode-rebind");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();

        assert_eq!(app.key_for(Cmd::CopyMode), "y");
        app.rebind(Cmd::CopyMode, "t".into());
        assert_eq!(app.key_for(Cmd::CopyMode), "t");
        assert_eq!(app.keymap.get("t"), Some(&Cmd::CopyMode));

        app.reset_binding(Cmd::CopyMode);
        assert_eq!(app.key_for(Cmd::CopyMode), "y");
        assert_eq!(app.keymap.get("y"), Some(&Cmd::CopyMode));
    }

    #[test]
    fn rebinding_a_command_replaces_only_its_own_keys() {
        // Overriding FocusLeft to `g` drops its default set (← and h) and binds g.
        let mut o = HashMap::new();
        o.insert(Cmd::FocusLeft.id().to_string(), "g".to_string());
        let m = build_keymap(&o);
        assert_eq!(m.get("g"), Some(&Cmd::FocusLeft));
        assert_eq!(m.get("←"), None, "old primary freed");
        assert_eq!(m.get("h"), None, "old alias freed too");
        // Other commands' aliases are untouched.
        assert_eq!(m.get("j"), Some(&Cmd::FocusDown));
    }

    #[test]
    fn prefix_parse_accepts_safe_function_keys_and_modified_characters() {
        assert_eq!(PrefixSpec::parse("ctrl+space"), Some(PrefixSpec::default()));
        assert_eq!(PrefixSpec::parse("control+b").unwrap().spec(), "ctrl+b");
        assert_eq!(PrefixSpec::parse("f12").unwrap().label(), "F12");
        assert_eq!(PrefixSpec::parse("shift+f12").unwrap().label(), "Shift+F12");
        assert_eq!(PrefixSpec::parse("option+\\").unwrap().spec(), "alt+\\");
        assert_eq!(PrefixSpec::parse("ctrl+plus").unwrap().label(), "Ctrl++");
        // Bare text and Shift-only text are rejected so they cannot swallow typing.
        assert_eq!(PrefixSpec::parse("b"), None);
        assert_eq!(PrefixSpec::parse("space"), None);
        assert_eq!(PrefixSpec::parse("shift+b"), None);
        assert_eq!(PrefixSpec::parse("f13"), None);
        assert_eq!(PrefixSpec::parse("nonsense"), None);
    }

    #[test]
    fn prefix_matches_the_exact_configured_chord() {
        let ctrl = KeyModifiers::CONTROL;
        // Ctrl+Space accepts all three terminal encodings.
        let sp = PrefixSpec::default();
        assert!(sp.matches(&KeyEvent::new(KeyCode::Char(' '), ctrl)));
        assert!(sp.matches(&KeyEvent::new(KeyCode::Char('@'), ctrl)));
        assert!(sp.matches(&KeyEvent::new(KeyCode::Null, KeyModifiers::NONE)));
        assert!(!sp.matches(&KeyEvent::new(KeyCode::Char(' '), ctrl | KeyModifiers::ALT)));
        assert!(!sp.matches(&KeyEvent::new(KeyCode::Char('b'), ctrl)));

        let cb = PrefixSpec::parse("ctrl+b").unwrap();
        assert!(cb.matches(&KeyEvent::new(KeyCode::Char('b'), ctrl)));
        assert!(!cb.matches(&KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE)));
        assert!(!cb.matches(&KeyEvent::new(
            KeyCode::Char('b'),
            ctrl | KeyModifiers::SHIFT
        )));

        assert_eq!(PrefixSpec::parse("ctrl+shift+b"), None);

        let shifted = PrefixSpec::parse("shift+f12").unwrap();
        assert!(shifted.matches(&KeyEvent::new(KeyCode::F(12), KeyModifiers::SHIFT)));
        assert!(!shifted.matches(&KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE)));

        let f12 = PrefixSpec::parse("f12").unwrap();
        assert!(f12.matches(&KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE)));
        assert!(!f12.matches(&KeyEvent::new(KeyCode::F(12), KeyModifiers::SHIFT)));
        assert_eq!(
            f12.key_event(),
            KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE)
        );
    }

    #[test]
    fn direct_bindings_parse_semantic_modified_keys_only() {
        let alt = KeyModifiers::ALT;
        let right = DirectKeySpec::parse("alt+right").unwrap();
        assert_eq!(right.label(), "Alt+Right");
        assert!(!right.is_reserved_by(&PrefixSpec::parse("ctrl+space").unwrap()));
        assert!(right.matches(&KeyEvent::new(KeyCode::Right, alt)));
        assert!(!right.matches(&KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)));
        assert!(!right.matches(&KeyEvent::new(KeyCode::Left, alt)));

        assert_eq!(
            DirectKeySpec::parse("shift+ctrl+pagedown").unwrap().label(),
            "Ctrl+Shift+PageDown"
        );
        assert!(DirectKeySpec::parse("ctrl+alt+left").is_some());
        assert!(DirectKeySpec::parse("shift+f12").is_some());
        assert!(DirectKeySpec::parse("alt+space").is_some());
        assert_eq!(DirectKeySpec::parse("right"), None);
        assert_eq!(DirectKeySpec::parse("shift+x"), None);
        assert_eq!(DirectKeySpec::parse("\x1b[1;3C"), None);

        let ctrl_space = DirectKeySpec::parse("ctrl+space").unwrap();
        assert!(ctrl_space.is_reserved_by(&PrefixSpec::parse("ctrl+space").unwrap()));
        assert!(ctrl_space.is_reserved_by(&PrefixSpec::parse("ctrl+@").unwrap()));
        assert!(DirectKeySpec::parse("ctrl+@")
            .unwrap()
            .is_reserved_by(&PrefixSpec::parse("ctrl+space").unwrap()));
        assert!(ctrl_space.matches(&KeyEvent::new(KeyCode::Null, KeyModifiers::NONE)));
        assert!(ctrl_space.matches(&KeyEvent::new(KeyCode::Null, KeyModifiers::CONTROL)));
        assert!(ctrl_space.matches(&KeyEvent::new(KeyCode::Char('@'), KeyModifiers::CONTROL)));
        assert!(ctrl_space.matches(&KeyEvent::new(
            KeyCode::Char('@'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        )));
        assert!(!ctrl_space.matches(&KeyEvent::new(KeyCode::Char('@'), KeyModifiers::SHIFT)));
        assert!(!ctrl_space.matches(&KeyEvent::new(
            KeyCode::Char(' '),
            KeyModifiers::CONTROL | KeyModifiers::SUPER
        )));
    }

    #[test]
    fn direct_bindings_are_opt_in_and_resolve_command_collisions() {
        assert!(build_direct_keymap(&HashMap::new()).is_empty());

        let mut configured = HashMap::new();
        configured.insert(Cmd::PrevTab.id().to_string(), "alt+left".to_string());
        configured.insert(Cmd::NextTab.id().to_string(), "alt+right".to_string());
        let bindings = build_direct_keymap(&configured);
        assert_eq!(
            direct_command(&bindings, &KeyEvent::new(KeyCode::Left, KeyModifiers::ALT)),
            Some(Cmd::PrevTab)
        );
        assert_eq!(
            direct_command(&bindings, &KeyEvent::new(KeyCode::Right, KeyModifiers::ALT)),
            Some(Cmd::NextTab)
        );

        configured.insert(Cmd::PrevTab.id().to_string(), "alt+right".to_string());
        let bindings = build_direct_keymap(&configured);
        assert_eq!(
            direct_command(&bindings, &KeyEvent::new(KeyCode::Right, KeyModifiers::ALT)),
            Some(Cmd::PrevTab),
            "the later command in the stable command list owns a duplicate chord"
        );
    }

    #[test]
    fn focus_navigation_commands_support_direct_bindings() {
        let mut configured = HashMap::new();
        configured.insert(Cmd::FocusBack.id().into(), "alt+[".into());
        configured.insert(Cmd::FocusForward.id().into(), "alt+]".into());
        configured.insert(Cmd::NextDoneAgent.id().into(), "alt+d".into());

        let bindings = build_direct_keymap(&configured);
        assert_eq!(
            direct_command(
                &bindings,
                &KeyEvent::new(KeyCode::Char('['), KeyModifiers::ALT)
            ),
            Some(Cmd::FocusBack)
        );
        assert_eq!(
            direct_command(
                &bindings,
                &KeyEvent::new(KeyCode::Char(']'), KeyModifiers::ALT)
            ),
            Some(Cmd::FocusForward)
        );
        assert_eq!(
            direct_command(
                &bindings,
                &KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT)
            ),
            Some(Cmd::NextDoneAgent)
        );
    }

    #[test]
    fn direct_alt_arrows_switch_tabs_without_changing_prefix_bindings() {
        let _env = crate::persist::test_env("direct-alt-tab-switch");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.run_cmd(Cmd::NewTab);
        app.run_cmd(Cmd::NewTab);
        assert_eq!(app.ws().active_tab, 2);

        app.config
            .direct_keybindings
            .insert(Cmd::PrevTab.id().into(), "alt+left".into());
        app.config
            .direct_keybindings
            .insert(Cmd::NextTab.id().into(), "alt+right".into());
        app.direct_keymap = build_direct_keymap(&app.config.direct_keybindings);

        assert!(app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Left,
            KeyModifiers::ALT,
        ))));
        assert_eq!(app.ws().active_tab, 1);
        assert!(app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Right,
            KeyModifiers::ALT,
        ))));
        assert_eq!(app.ws().active_tab, 2);

        app.direct_keymap.clear();
        assert!(!app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Left,
            KeyModifiers::ALT,
        ))));
        assert_eq!(
            app.ws().active_tab,
            2,
            "unbound Alt+Left returns to the pane"
        );
    }

    #[test]
    fn configured_prefix_takes_precedence_over_a_direct_collision() {
        let _env = crate::persist::test_env("direct-prefix-precedence");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.run_cmd(Cmd::NewTab);
        let active = app.ws().active_tab;
        app.config
            .direct_keybindings
            .insert(Cmd::PrevTab.id().into(), "ctrl+space".into());
        app.direct_keymap = build_direct_keymap(&app.config.direct_keybindings);

        assert!(app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char(' '),
            KeyModifiers::CONTROL,
        ))));
        assert_eq!(app.mode, Mode::Prefix);
        assert_eq!(app.ws().active_tab, active);
    }

    #[test]
    fn direct_shortcuts_remain_global_over_focused_surfaces() {
        let _env = crate::persist::test_env("direct-global-surfaces");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.run_cmd(Cmd::NewTab);
        app.config
            .direct_keybindings
            .insert(Cmd::PrevTab.id().into(), "alt+left".into());
        app.direct_keymap = build_direct_keymap(&app.config.direct_keybindings);

        app.files_focused = true;
        assert!(app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Left,
            KeyModifiers::ALT,
        ))));
        assert_eq!(
            app.ws().active_tab,
            0,
            "FILES does not consume the shortcut"
        );

        app.files_focused = false;
        app.open_mission_control(0);
        assert!(app.active_is_mission());
        assert!(app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Left,
            KeyModifiers::ALT,
        ))));
        assert!(
            !app.active_is_mission(),
            "dashboard input does not consume the shortcut"
        );
    }

    #[test]
    fn apply_tmux_preset_sets_prefix_and_split_keys() {
        let _env = crate::persist::test_env("tmux-preset");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.apply_preset("function"));
        assert_eq!(app.prefix, PrefixSpec::parse("f12").unwrap());
        assert_eq!(app.current_preset(), Some(1));

        assert!(app.apply_preset("tmux"));
        assert_eq!(app.prefix, PrefixSpec::parse("ctrl+b").unwrap());
        assert_eq!(app.keymap.get("%"), Some(&Cmd::SplitRight));
        assert_eq!(app.keymap.get("\""), Some(&Cmd::SplitDown));
        // tmux pane/window/session keys map onto luvus's commands.
        assert_eq!(app.keymap.get("o"), Some(&Cmd::NextPane));
        assert_eq!(app.keymap.get(","), Some(&Cmd::RenameTab));
        assert_eq!(app.keymap.get(")"), Some(&Cmd::NextWorkspace));
        assert_eq!(app.keymap.get("("), Some(&Cmd::PrevWorkspace));
        assert!(app.key_for(Cmd::FocusWorkspaces).is_empty());
        assert!(app.key_for(Cmd::JumpWorkspace(5)).is_empty());
        assert!(app.key_for(Cmd::JumpWorkspace(9)).is_empty());
        assert!(!app
            .keymap
            .values()
            .any(|command| matches!(command, Cmd::JumpWorkspace(5 | 9))));
        // The default split keys are gone under the preset.
        assert_ne!(app.keymap.get("v"), Some(&Cmd::SplitRight));
        // `default` restores luvus's own prefix and keys.
        assert!(app.apply_preset("default"));
        assert_eq!(app.prefix, PrefixSpec::default());
        assert_eq!(app.keymap.get("v"), Some(&Cmd::SplitRight));
        assert!(!app.apply_preset("bogus"));
    }

    #[test]
    fn set_prefix_accepts_function_keys_but_rejects_plain_text() {
        let _env = crate::persist::test_env("set-prefix");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.set_prefix("f12"));
        assert_eq!(app.prefix, PrefixSpec::parse("f12").unwrap());
        assert_eq!(app.config.prefix, "f12");
        // A plain text spec is refused and the previous prefix is kept.
        assert!(!app.set_prefix("x"));
        assert_eq!(app.prefix, PrefixSpec::parse("f12").unwrap());
    }

    #[test]
    fn prefix_question_opens_scrollable_help_and_other_keys_close() {
        use crate::event::AppEvent;
        use ratatui::crossterm::event::KeyModifiers;
        let prefix = || AppEvent::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        let ch = |c| AppEvent::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(!app.help_open);
        app.handle_event(prefix());
        app.handle_event(ch('?')); // Ctrl+Space ? opens the cheat-sheet
        assert!(app.help_open, "? opened the help overlay");
        app.handle_event(ch('j'));
        assert!(app.help_open, "navigation keeps the overlay open");
        assert_eq!(app.help_scroll, 1);
        app.active_frame.help_scroll_max = 40;
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::End,
            KeyModifiers::NONE,
        )));
        assert_eq!(app.help_scroll, 40);
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Up,
            KeyModifiers::NONE,
        )));
        assert_eq!(app.help_scroll, 39, "up moves away from the bottom");
        app.handle_event(ch('x')); // a non-navigation key dismisses it (and is swallowed)
        assert!(!app.help_open, "next key closed the overlay");
        // The swallowed key must not have acted (e.g. closed a pane).
        assert_eq!(app.panes.len(), 1);
    }

    #[test]
    fn command_works_as_both_two_step_and_held_chord() {
        let _env = crate::persist::test_env("two-step-chord");
        use crate::event::AppEvent;
        use ratatui::crossterm::event::KeyModifiers;
        let prefix = || AppEvent::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        let key = |c, m| AppEvent::Key(KeyEvent::new(KeyCode::Char(c), m));

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let tabs = app.ws().tabs.len();

        // Two-step: Ctrl+Space, release, then plain `c`.
        app.handle_event(prefix());
        app.handle_event(key('c', KeyModifiers::NONE));
        assert_eq!(app.ws().tabs.len(), tabs + 1, "two-step prefix opens a tab");

        // Held chord: Ctrl+Space then Ctrl+c (Ctrl never released).
        app.handle_event(prefix());
        app.handle_event(key('c', KeyModifiers::CONTROL));
        assert_eq!(app.ws().tabs.len(), tabs + 2, "held chord opens a tab too");

        // The same held-chord works for `v` (split): Ctrl+Space+Ctrl+v.
        let panes = app.layout().len();
        app.handle_event(prefix());
        app.handle_event(key('v', KeyModifiers::CONTROL));
        assert_eq!(
            app.layout().len(),
            panes + 1,
            "Ctrl+Space+v splits the pane"
        );
    }

    #[test]
    fn status_bar_shows_search_and_the_live_prefix() {
        use ratatui::{backend::TestBackend, Terminal};
        let _env = crate::persist::test_env("status-prefix-hint");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 24, tx).unwrap();

        let screen = |app: &mut App| -> String {
            let mut term = Terminal::new(TestBackend::new(120, 24)).unwrap();
            term.draw(|f| crate::ui::render(f, app)).unwrap();
            term.backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect::<Vec<_>>()
                .join("")
        };

        // Normal mode shows the live prefix chord (default Ctrl+Space).
        assert!(
            screen(&mut app).contains("Ctrl+Space"),
            "default prefix shown"
        );

        // Enter prefix mode: the hint bar includes the search key `/`.
        app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
            KeyCode::Char(' '),
            KeyModifiers::CONTROL,
        )));
        let bar = screen(&mut app);
        assert!(
            bar.contains('/'),
            "prefix hint bar shows the `/` search key"
        );

        // Back in normal mode, after switching to Ctrl+b the readout reflects it.
        app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE,
        )));
        assert!(app.set_prefix("ctrl+b"));
        assert!(
            screen(&mut app).contains("Ctrl+B"),
            "status bar reflects the custom prefix"
        );
    }

    #[test]
    fn a_custom_prefix_drives_command_mode() {
        let _env = crate::persist::test_env("custom-prefix");
        use crate::event::AppEvent;
        let key = |c, m| AppEvent::Key(KeyEvent::new(KeyCode::Char(c), m));

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        // Switch the prefix to Ctrl+b (the tmux chord).
        assert!(app.set_prefix("ctrl+b"));
        let tabs = app.ws().tabs.len();

        // Ctrl+b then `c` opens a tab through the configured prefix.
        app.handle_event(key('b', KeyModifiers::CONTROL));
        app.handle_event(key('c', KeyModifiers::NONE));
        assert_eq!(app.ws().tabs.len(), tabs + 1, "Ctrl+b prefix works");

        // The old Ctrl+Space is no longer the prefix: `c` after it does nothing.
        app.handle_event(key(' ', KeyModifiers::CONTROL));
        app.handle_event(key('c', KeyModifiers::NONE));
        assert_eq!(
            app.ws().tabs.len(),
            tabs + 1,
            "Ctrl+Space no longer opens command mode"
        );
    }

    #[test]
    fn function_key_prefix_drives_command_mode() {
        let _env = crate::persist::test_env("function-prefix");
        use crate::event::AppEvent;
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.set_prefix("f12"));
        let tabs = app.ws().tabs.len();

        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::F(12),
            KeyModifiers::NONE,
        )));
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::NONE,
        )));
        assert_eq!(app.ws().tabs.len(), tabs + 1, "F12 prefix opens a tab");
    }

    #[test]
    fn next_pane_cycles_and_rename_tab_opens_the_modal() {
        let _env = crate::persist::test_env("next-pane-rename");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();

        // One pane: cycling is a no-op.
        let only = app.layout().focus;
        app.run_cmd(Cmd::NextPane);
        assert_eq!(app.layout().focus, only, "single pane: no cycle");

        // Split into two, then `o` cycles focus between them and wraps.
        app.run_cmd(Cmd::SplitRight);
        let leaves = app.layout().leaves();
        assert_eq!(leaves.len(), 2);
        let start = app.layout().focus;
        app.run_cmd(Cmd::NextPane);
        let second = app.layout().focus;
        assert_ne!(second, start, "moved to the other pane");
        app.run_cmd(Cmd::NextPane);
        assert_eq!(app.layout().focus, start, "wrapped back");

        // RenameTab opens the tab-rename modal for the active tab.
        assert!(app.tab_rename.is_none());
        app.run_cmd(Cmd::RenameTab);
        assert!(app.tab_rename.is_some(), "rename tab opened the modal");
    }

    #[test]
    fn toggle_agent_scope_command_persists_both_choices() {
        let _env = crate::persist::test_env("toggle-agent-scope-command");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(!app.agents_this_workspace);

        app.agents_scroll = 7;
        app.run_cmd(Cmd::ToggleAgentScope);
        assert!(app.agents_this_workspace);
        assert_eq!(app.agents_scroll, 0);
        app.flush_config_for_test(&_rx);
        assert!(crate::config::load().agents_this_workspace);

        app.agents_scroll = 5;
        app.run_cmd(Cmd::ToggleAgentScope);
        assert!(!app.agents_this_workspace);
        assert_eq!(app.agents_scroll, 0);
        app.flush_config_for_test(&_rx);
        assert!(!crate::config::load().agents_this_workspace);
    }

    #[test]
    fn agents_command_focuses_the_dock_and_filter_key_persists() {
        let _env = crate::persist::test_env("focus-agents-command");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(!app.agents_active_only);

        app.agents_scroll = 7;
        app.run_cmd(Cmd::ToggleAgents);
        assert_eq!(app.sidebar_focus, Some(SidebarListFocus::Agents));
        assert!(!app.agents_active_only, "focus does not change the filter");

        app.handle_agents_key(KeyEvent::new(KeyCode::Char('F'), KeyModifiers::NONE));
        assert!(!app.agents_active_only, "Shift+F is not the state filter");
        app.handle_agents_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
        assert!(app.agents_active_only);
        assert_eq!(app.agents_scroll, 0);
        app.flush_config_for_test(&_rx);
        assert!(crate::config::load().agents_active_only);

        app.agents_scroll = 5;
        app.handle_agents_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
        assert!(!app.agents_active_only);
        assert_eq!(app.agents_scroll, 0);
        app.flush_config_for_test(&_rx);
        assert!(!crate::config::load().agents_active_only);
    }

    #[test]
    fn sidebar_text_filter_keeps_identity_and_swallows_editing_keys() {
        let _env = crate::persist::test_env("sidebar-text-filter");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        app.config
            .direct_keybindings
            .insert("j".into(), "next_pane".into());
        app.direct_keymap = build_direct_keymap(&app.config.direct_keybindings);
        let cwd = std::env::current_dir().unwrap();
        for name in ["one", "two", "three"] {
            app.workspaces.push(Workspace {
                id: crate::ids::public_id("workspace"),
                name: name.into(),
                cwd: cwd.clone(),
                branch: Some(format!("{name}-branch")),
                git_ahead_behind: None,
                worktree: None,
                tabs: vec![Tab::panes(TileLayout::new(app.layout().focus))],
                active_tab: 0,
                pinned: false,
            });
        }
        let focused = app.layout().focus;
        app.run_cmd(Cmd::FocusWorkspaces);
        app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
            KeyCode::Char('f'),
            KeyModifiers::NONE,
        )));
        assert!(
            !app.workspace_query.editing(),
            "f is not the workspace text filter"
        );
        app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
            KeyCode::Char('\\'),
            KeyModifiers::NONE,
        )));
        assert!(app.workspace_query.editing());
        assert!(!app.workspace_search.editing());
        app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
            KeyCode::Char('j'),
            KeyModifiers::NONE,
        )));
        assert_eq!(app.workspace_query.text(), "j");
        assert_eq!(
            app.layout().focus,
            focused,
            "editing does not leak to the pane"
        );
        app.handle_event(crate::event::AppEvent::Paste("t\u{0001}hree".into()));
        assert_eq!(app.workspace_query.text(), "jthree");
        app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
            KeyCode::Char('u'),
            KeyModifiers::CONTROL,
        )));
        assert_eq!(app.workspace_query.text(), "");
        app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
            KeyCode::Char('你'),
            KeyModifiers::NONE,
        )));
        app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
            KeyCode::Backspace,
            KeyModifiers::NONE,
        )));
        for ch in ['t', 'h', 'r', 'e', 'e'] {
            app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(!app.workspace_query.editing());
        assert_eq!(app.active_ws, 0, "committing the query does not switch");
        app.handle_workspaces_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        app.workspaces[0].name = "tent".into();
        app.handle_workspaces_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        app.handle_workspaces_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.workspaces[app.active_ws].name, "three");

        app.run_cmd(Cmd::ToggleAgents);
        let mut repeat = KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE);
        repeat.kind = ratatui::crossterm::event::KeyEventKind::Repeat;
        app.handle_agents_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
        assert!(app.agents_active_only);
        app.handle_agents_key(repeat);
        assert!(app.agents_active_only, "a repeated f does not toggle again");
        app.handle_agents_key(KeyEvent::new(KeyCode::Char('\\'), KeyModifiers::NONE));
        app.handle_event(crate::event::AppEvent::Paste("f/s".into()));
        assert_eq!(app.agent_query.text(), "f/s");
        assert!(!app.agent_search.editing());
        assert!(app.sidebar_focus.is_some());
        app.handle_agents_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(
            app.agent_query.text(),
            "",
            "editing Esc restores the checkpoint"
        );
        assert!(app.sidebar_focus.is_some());
    }

    #[test]
    fn slash_text_filter_does_not_capture_pty_scroll_or_prefix_search() {
        let _env = crate::persist::test_env("slash-filter-priority");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let (input_tx, input_rx) = std::sync::mpsc::channel();
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_input_sender_for_test(input_tx);
        let key = |code| crate::event::AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE));

        app.handle_event(key(KeyCode::Char('/')));
        let crate::terminal::pty::InputAction::Bytes(bytes) = input_rx.try_recv().unwrap() else {
            panic!("normal / must reach the pty");
        };
        assert_eq!(bytes, b"/");
        app.handle_event(key(KeyCode::Char('\\')));
        let crate::terminal::pty::InputAction::Bytes(bytes) = input_rx.try_recv().unwrap() else {
            panic!("normal \\ must reach the pty");
        };
        assert_eq!(bytes, b"\\");
        assert!(!app.workspace_query.editing());
        assert!(!app.workspace_search.editing());
        assert!(app.file_tree.filter.is_none());

        app.run_cmd(Cmd::FocusWorkspaces);
        let before_rows = app.filtered_workspace_rows().len();
        app.handle_event(key(KeyCode::Char('/')));
        assert!(app.workspace_search.editing());
        assert!(!app.workspace_query.editing());
        assert!(input_rx.try_recv().is_err());
        app.workspace_search.cancel_edit();
        app.handle_event(key(KeyCode::Char('\\')));
        assert!(app.workspace_query.editing());
        assert_eq!(app.filtered_workspace_rows().len(), before_rows);
        app.workspace_query.cancel_edit();
        app.sidebar_focus = None;

        app.run_cmd(Cmd::ToggleAgents);
        app.handle_event(key(KeyCode::Char('/')));
        assert!(app.agent_search.editing());
        assert!(!app.agents_active_only, "/ does not toggle All/Active");
        app.agent_search.cancel_edit();
        app.handle_event(key(KeyCode::Char('\\')));
        assert!(app.agent_query.editing());
        app.agent_query.cancel_edit();
        app.sidebar_focus = None;

        app.files_focused = true;
        app.handle_event(key(KeyCode::Char('/')));
        assert!(
            app.file_search.editing(),
            "FILES / searches and does not hide"
        );
        assert!(app.file_tree.filter.is_none());
        app.file_search.cancel_edit();
        app.handle_event(key(KeyCode::Char('\\')));
        assert!(app.file_tree.filter.is_some());
        app.file_tree.clear_filter();
        app.files_mode = crate::diff::FilesMode::Diff;
        let before = app.diff.filter;
        app.handle_event(key(KeyCode::Char('f')));
        assert_ne!(app.diff.filter, before, "DIFF f still cycles state");
        let cycled = app.diff.filter;
        app.handle_event(key(KeyCode::Char('/')));
        assert!(app.diff.list_search.editing());
        assert_eq!(app.diff.filter, cycled, "DIFF / does not cycle state");
        app.diff.list_search.cancel_edit();
        app.handle_event(key(KeyCode::Char('\\')));
        assert!(app.diff.list_query.editing());
        assert_eq!(app.diff.filter, cycled);
        app.diff.list_query.cancel_edit();
        assert!(app.file_tree.filter.is_none());
        app.files_focused = false;

        app.scroll_pane = Some(pane);
        app.handle_event(key(KeyCode::Char('/')));
        assert!(
            app.pane_search.is_some(),
            "scroll / stays pane history search"
        );
        assert!(app.search.is_none());
        app.handle_event(key(KeyCode::Char('\\')));
        assert!(
            app.pane_search.is_some(),
            "scroll \\ does not leave history search"
        );
        assert!(!app.workspace_query.editing());
        app.scroll_pane = None;
        app.pane_search = None;

        app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(
            KeyCode::Char(' '),
            KeyModifiers::CONTROL,
        )));
        app.handle_event(key(KeyCode::Char('/')));
        assert!(app.search.is_some(), "prefix / stays the global finder");
        assert!(!app.workspace_query.editing());
        assert!(!app.workspace_search.editing());
        assert!(app.file_tree.filter.is_none());
    }

    #[test]
    fn slash_searches_without_hiding_and_backslash_filters_inside_scope() {
        let _env = crate::persist::test_env("slash-search-vs-filter");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        app.workspaces[0].worktree = None;
        app.workspaces[0].name = "root".into();
        let pane = app.layout().focus;
        for name in ["beta-one", "beta-two", "gamma"] {
            app.workspaces.push(Workspace {
                id: crate::ids::public_id("workspace"),
                name: name.into(),
                cwd: std::path::PathBuf::from(format!("/{name}")),
                branch: None,
                git_ahead_behind: None,
                worktree: None,
                tabs: vec![Tab::panes(TileLayout::new(pane))],
                active_tab: 0,
                pinned: false,
            });
        }
        let total = app.filtered_workspace_rows().len();
        app.run_cmd(Cmd::FocusWorkspaces);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.handle_workspaces_key(key(KeyCode::Char('\\')));
        for ch in ['b', 'e', 't', 'a'] {
            app.handle_workspaces_key(key(KeyCode::Char(ch)));
        }
        app.handle_workspaces_key(key(KeyCode::Char('n')));
        assert_eq!(
            app.workspace_query.text(),
            "betan",
            "n is text while editing"
        );
        app.handle_workspaces_key(key(KeyCode::Backspace));
        app.handle_workspaces_key(key(KeyCode::Enter));
        let filtered = app.filtered_workspace_rows();
        assert!(filtered.len() < total);
        assert!(filtered
            .iter()
            .all(|(index, _)| app.workspaces[*index].name.contains("beta")));
        app.handle_workspaces_key(key(KeyCode::Esc));
        assert!(!app.workspace_query.active());
        assert_eq!(app.filtered_workspace_rows().len(), total);

        app.handle_workspaces_key(key(KeyCode::Char('/')));
        for ch in ['b', 'e', 't', 'a'] {
            app.handle_workspaces_key(key(KeyCode::Char(ch)));
        }
        app.handle_workspaces_key(key(KeyCode::Enter));
        assert_eq!(
            app.filtered_workspace_rows().len(),
            total,
            "search keeps every row"
        );
        let selected = app.workspace_selected_id.clone().unwrap();
        let selected_name = app
            .workspaces
            .iter()
            .find(|workspace| workspace.id == selected)
            .unwrap()
            .name
            .clone();
        assert!(selected_name.contains("beta"), "{selected_name}");
        app.handle_workspaces_key(key(KeyCode::Char('n')));
        let next = app.workspace_selected_id.clone().unwrap();
        assert_ne!(next, selected);
        app.handle_workspaces_key(key(KeyCode::Char('n')));
        assert_eq!(
            app.workspace_selected_id.as_deref(),
            Some(selected.as_str())
        );
        app.handle_workspaces_key(key(KeyCode::Char('N')));
        assert_eq!(app.workspace_selected_id.as_deref(), Some(next.as_str()));
        let stayed = app.workspace_selected_id.clone();
        app.handle_workspaces_key(key(KeyCode::Char('/')));
        for ch in ['z', 'z', 'z'] {
            app.handle_workspaces_key(key(KeyCode::Char(ch)));
        }
        assert!(app.workspace_search_miss);
        assert_eq!(
            app.workspace_selected_id, stayed,
            "a miss does not retarget"
        );
        app.handle_workspaces_key(key(KeyCode::Esc));
        assert_eq!(app.workspace_search.text(), "beta");

        app.workspace_query.begin();
        app.workspace_query.append("gamma");
        app.workspace_query.commit();
        let hidden = app.filtered_workspace_rows();
        assert!(hidden
            .iter()
            .all(|(index, _)| app.workspaces[*index].name.contains("gamma")));
        app.handle_workspaces_key(key(KeyCode::Char('n')));
        assert!(
            app.workspace_search_miss,
            "beta search cannot select hidden beta rows"
        );
        app.handle_workspaces_key(key(KeyCode::Home));
        let remove = app
            .workspaces
            .iter()
            .position(|workspace| {
                app.workspace_selected_id
                    .as_ref()
                    .is_some_and(|id| workspace.id == *id)
            })
            .unwrap();
        app.workspaces.remove(remove);
        app.handle_workspaces_key(key(KeyCode::Enter));
        assert_eq!(
            app.active_ws, 0,
            "search must not activate the row that slid in"
        );
    }

    #[test]
    fn workspace_focus_navigates_without_switching_until_enter() {
        let _env = crate::persist::test_env("focus-workspaces-command");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        // This checkout may itself be a linked worktree. The test is about
        // creation order, so clear that grouping before adding the next row.
        app.workspaces[0].worktree = None;
        app.workspaces.push(Workspace {
            id: crate::ids::public_id("workspace"),
            name: "second".into(),
            cwd: std::env::current_dir().unwrap(),
            branch: None,
            git_ahead_behind: None,
            worktree: None,
            tabs: vec![Tab::panes(TileLayout::new(pane))],
            active_tab: 0,
            pinned: false,
        });

        app.run_cmd(Cmd::FocusWorkspaces);
        assert_eq!(app.sidebar_focus, Some(SidebarListFocus::Workspaces));
        app.handle_workspaces_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(app.active_ws, 0, "moving the cursor does not switch early");
        app.handle_workspaces_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.active_ws, 1);
        assert_eq!(app.sidebar_focus, None);
    }

    #[test]
    fn sidebar_action_key_opens_keyboard_selected_context_menus() {
        let _env = crate::persist::test_env("sidebar-action-menus");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();

        app.run_cmd(Cmd::FocusWorkspaces);
        app.handle_workspaces_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert_eq!(app.ws_menu.as_ref().and_then(|menu| menu.selected), Some(0));
        app.handle_ws_menu_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(app.ws_menu.as_ref().and_then(|menu| menu.selected), Some(1));

        app.ws_menu = None;
        app.resumable.push(crate::agent::SessionInfo {
            agent: "claude".into(),
            session_id: "keyboard-menu".into(),
            cwd: std::env::current_dir().unwrap(),
            updated: std::time::SystemTime::now(),
        });
        app.run_cmd(Cmd::ToggleAgents);
        app.handle_agents_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert!(matches!(
            app.agent_menu.as_ref().map(|menu| menu.target.clone()),
            Some(AgentTarget::Session(0))
        ));
        assert_eq!(
            app.agent_menu.as_ref().and_then(|menu| menu.selected),
            Some(0)
        );
        app.handle_agent_menu_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        app.handle_agent_menu_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        app.handle_agent_menu_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(
            app.agent_menu.as_ref().and_then(|menu| menu.selected),
            Some(4),
            "keyboard navigation skips the divider"
        );
    }

    #[test]
    fn mission_command_opens_the_dashboard_in_the_active_workspace() {
        let _env = crate::persist::test_env("mission-prefix-command");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();

        assert!(!app.active_is_mission());
        app.run_cmd(Cmd::OpenMission);
        assert!(app.active_is_mission());
    }

    #[test]
    fn shifted_period_prefix_key_runs_next_done_agent() {
        let _env = crate::persist::test_env("next-done-agent-shifted-period");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.run_cmd(Cmd::SplitRight);
        let panes = app.layout().leaves();
        for pane in &panes {
            let mut status = PaneStatus::new("claude".to_string());
            status.state = crate::ui::theme::State::Done;
            app.status.insert(*pane, status);
        }
        let origin = app.layout().focus;

        assert_eq!(
            key_string(&KeyEvent::new(KeyCode::Char('.'), KeyModifiers::SHIFT)),
            Some(">".to_string())
        );
        assert_eq!(
            key_string(&KeyEvent::new(KeyCode::Char('.'), KeyModifiers::NONE)),
            Some(".".to_string())
        );
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char(' '),
            KeyModifiers::CONTROL,
        )));
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char('.'),
            KeyModifiers::SHIFT,
        )));

        assert_ne!(app.layout().focus, origin, "Shift+. runs NextDoneAgent");
    }

    #[test]
    fn default_prefix_keys_navigate_focus_history() {
        let _env = crate::persist::test_env("focus-history-prefix-keys");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let second = crate::ids::PaneId::alloc();
        let third = crate::ids::PaneId::alloc();
        app.workspaces[0]
            .tabs
            .push(Tab::panes(TileLayout::new(second)));
        app.workspaces[0]
            .tabs
            .push(Tab::panes(TileLayout::new(third)));
        app.focus_tab(1).unwrap();
        app.focus_tab(2).unwrap();

        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char(' '),
            KeyModifiers::CONTROL,
        )));
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char('['),
            KeyModifiers::NONE,
        )));
        assert_eq!(app.layout().focus, second);

        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char(' '),
            KeyModifiers::CONTROL,
        )));
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char(']'),
            KeyModifiers::NONE,
        )));
        assert_eq!(app.layout().focus, third);
    }

    #[test]
    fn focus_history_moves_back_and_forward_across_tabs() {
        let _env = crate::persist::test_env("focus-history-tabs");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let first = app.layout().focus;
        let second = crate::ids::PaneId::alloc();
        let third = crate::ids::PaneId::alloc();
        app.workspaces[0]
            .tabs
            .push(Tab::panes(TileLayout::new(second)));
        app.workspaces[0]
            .tabs
            .push(Tab::panes(TileLayout::new(third)));

        app.focus_tab(1).unwrap();
        app.focus_tab(2).unwrap();
        app.run_cmd(Cmd::FocusBack);
        assert_eq!(app.layout().focus, second);
        app.run_cmd(Cmd::FocusBack);
        assert_eq!(app.layout().focus, first);
        app.run_cmd(Cmd::FocusForward);
        assert_eq!(app.layout().focus, second);
        app.run_cmd(Cmd::FocusForward);
        assert_eq!(app.layout().focus, third);
    }

    #[test]
    fn ordinary_focus_after_history_back_clears_forward_branch() {
        let _env = crate::persist::test_env("focus-history-branch");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let first = app.layout().focus;
        let second = crate::ids::PaneId::alloc();
        let third = crate::ids::PaneId::alloc();
        app.workspaces[0]
            .tabs
            .push(Tab::panes(TileLayout::new(second)));
        app.workspaces[0]
            .tabs
            .push(Tab::panes(TileLayout::new(third)));

        app.focus_tab(1).unwrap();
        app.focus_tab(2).unwrap();
        app.run_cmd(Cmd::FocusBack);
        assert_eq!(app.layout().focus, second);
        app.focus_pane_global(first);
        app.run_cmd(Cmd::FocusForward);
        assert_eq!(
            app.layout().focus,
            first,
            "new navigation clears forward history"
        );
    }

    #[test]
    fn next_working_agent_cycles_only_running_agents() {
        let _env = crate::persist::test_env("next-working-agent");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.run_cmd(Cmd::SplitRight);
        app.run_cmd(Cmd::SplitDown);
        let ids = app.layout().leaves();
        assert_eq!(ids.len(), 3, "splits gave three panes");
        for (index, id) in ids.iter().enumerate() {
            let mut status = PaneStatus::new("claude".to_string());
            status.state = if index == 1 {
                crate::ui::theme::State::Done
            } else {
                crate::ui::theme::State::Working
            };
            app.status.insert(*id, status);
        }

        let origin = app.layout().focus;
        app.run_cmd(Cmd::NextWorkingAgent);
        let running = app.layout().focus;
        assert_ne!(running, origin);
        assert_ne!(running, ids[1], "done agents are not running panes");
        app.run_cmd(Cmd::FocusBack);
        assert_eq!(app.layout().focus, origin);

        for id in ids {
            app.status.get_mut(&id).unwrap().state = crate::ui::theme::State::Blocked;
        }
        let before = app.layout().focus;
        app.focus_next_working_agent();
        assert_eq!(app.layout().focus, before, "blocked agents are not running");
    }

    #[test]
    fn next_working_agent_includes_program_status_but_skips_plain_panes() {
        use crate::terminal::program_status::{parse_report, ProgramStatusStore};

        let _env = crate::persist::test_env("next-working-program-status");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let plain = app.layout().focus;
        app.run_cmd(Cmd::SplitRight);
        let reporter = app.layout().focus;
        for id in [plain, reporter] {
            let mut status = PaneStatus::new("sh".to_string());
            status.state = crate::ui::theme::State::Working;
            app.status.insert(id, status);
            assert!(!app.is_agent_pane(id));
        }
        let mut store = ProgramStatusStore::default();
        store.apply(parse_report(b"state=working:app=build").unwrap());
        app.status.get_mut(&reporter).unwrap().program_status = Some(store);
        assert!(app.is_status_reporter_pane(reporter));
        assert!(app.status[&plain].program_status.is_none());
        assert!(!app.is_status_reporter_pane(plain));
        app.focus_pane_global(plain);

        app.run_cmd(Cmd::NextWorkingAgent);
        assert_eq!(app.layout().focus, reporter, "working program is included");
        app.run_cmd(Cmd::NextWorkingAgent);
        assert_eq!(
            app.layout().focus,
            reporter,
            "plain pane is skipped on wrap"
        );
    }

    #[test]
    fn pane_menu_opens_from_the_prefix_and_runs_the_selected_action() {
        let _env = crate::persist::test_env("pane-menu-key");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let before = app.layout().leaves().len();
        app.run_cmd(Cmd::PaneMenu);
        assert!(app.pane_menu.is_some(), "the focused pane menu opens");
        assert_eq!(
            app.pane_menu.as_ref().and_then(|menu| menu.selected),
            Some(0)
        );
        app.handle_pane_menu_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            app.pane_menu.is_none(),
            "choosing an action closes the menu"
        );
        assert_eq!(
            app.layout().leaves().len(),
            before + 1,
            "the first row splits"
        );

        app.run_cmd(Cmd::PaneMenu);
        app.handle_pane_menu_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.pane_menu.is_none());
    }

    #[test]
    fn pointer_motion_releases_a_keyboard_selected_pane_menu() {
        let _env = crate::persist::test_env("pane-menu-pointer");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.run_cmd(Cmd::PaneMenu);
        assert!(app.pane_menu.as_ref().unwrap().selected.is_some());
        app.handle_event(crate::event::AppEvent::Mouse(
            ratatui::crossterm::event::MouseEvent {
                kind: ratatui::crossterm::event::MouseEventKind::Moved,
                column: 2,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
        ));
        let menu = app.pane_menu.as_ref().unwrap();
        assert!(menu.selected.is_none());
        assert!(menu.move_selected.is_none());
    }

    fn visible_pane_popup(app: &App) -> ratatui::layout::Rect {
        let rects: Vec<ratatui::layout::Rect> = app
            .active_frame
            .pane_menu_items
            .iter()
            .map(|(_, rect)| *rect)
            .filter(|rect| rect.height > 0)
            .collect();
        assert!(!rects.is_empty(), "the pane menu drew no rows");
        let top = rects[0];
        let bottom = *rects.last().unwrap();
        ratatui::layout::Rect::new(
            top.x.saturating_sub(1),
            top.y.saturating_sub(1),
            top.width.saturating_add(2),
            bottom.bottom().saturating_sub(top.y).saturating_add(2),
        )
    }

    fn rect_center(rect: ratatui::layout::Rect) -> (u16, u16) {
        (
            rect.x.saturating_add(rect.width / 2),
            rect.y.saturating_add(rect.height / 2),
        )
    }

    #[test]
    fn keyboard_pane_menu_is_centered_on_its_pane() {
        use ratatui::{backend::TestBackend, Terminal};

        let _env = crate::persist::test_env("pane-menu-center");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let pane = app.layout().focus;
        let pane_rect = app
            .active_frame
            .pane_rects
            .iter()
            .find(|(id, _)| *id == pane)
            .expect("focused pane geometry")
            .1;

        app.run_cmd(Cmd::PaneMenu);
        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let popup = visible_pane_popup(&app);
        assert_eq!(
            rect_center(popup),
            rect_center(pane_rect),
            "the keyboard menu is centered on the pane, not hung from its center"
        );
        assert!(popup.right() <= 120 && popup.bottom() <= 40);

        app.pane_menu = None;
        let click = (pane_rect.x.saturating_add(1), pane_rect.y.saturating_add(1));
        app.open_pane_menu(pane, click.0, click.1);
        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let popup = visible_pane_popup(&app);
        assert_eq!(
            (popup.x, popup.y),
            click,
            "a right-click menu still starts at the click"
        );

        app.pane_menu = None;
        app.active_frame.pane_rects = vec![(pane, ratatui::layout::Rect::new(0, 0, 6, 4))];
        app.open_focused_pane_menu();
        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let popup = visible_pane_popup(&app);
        assert_eq!((popup.x, popup.y), (0, 0));
        assert!(popup.right() <= 120 && popup.bottom() <= 40);
        assert_ne!(
            (popup.x, popup.y),
            (3, 2),
            "an edge menu is clamped as a whole, not by its top-left"
        );
    }

    fn open_scrollable_pane_menu(app: &mut App) -> crate::ids::PaneId {
        app.run_cmd(Cmd::SplitRight);
        let pane = app.layout().focus;
        app.open_pane_menu(pane, 2, 2);
        app.pane_menu.as_mut().unwrap().module_actions = (0..16)
            .map(|index| crate::app::ModuleMenuAction {
                module_id: format!("module-{index}"),
                action_id: format!("action-{index}"),
                title: format!("Action {index}"),
            })
            .collect();
        pane
    }

    fn move_to_tab_rect(app: &App) -> ratatui::layout::Rect {
        app.active_frame
            .pane_menu_items
            .iter()
            .find(|(item, _)| *item == crate::app::PaneMenuItem::MoveToTab)
            .expect("Move to Tab row")
            .1
    }

    fn scroll_move_to_tab_offscreen(
        app: &mut App,
        term: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
    ) {
        use ratatui::crossterm::event::MouseEventKind;

        for _ in 0..40 {
            term.draw(|frame| crate::ui::render(frame, app)).unwrap();
            if move_to_tab_rect(app).height == 0 {
                return;
            }
            let row = app
                .active_frame
                .pane_menu_items
                .iter()
                .find(|(_, rect)| rect.height > 0)
                .expect("a visible menu row")
                .1;
            app.handle_event(AppEvent::Mouse(ratatui::crossterm::event::MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: row.x.saturating_add(1),
                row: row.y,
                modifiers: KeyModifiers::NONE,
            }));
        }
        panic!("Move to Tab stayed on screen");
    }

    #[test]
    fn undrawn_move_to_tab_parent_does_not_move_on_enter() {
        use ratatui::{backend::TestBackend, Terminal};

        let _env = crate::persist::test_env("pane-menu-hidden-parent");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 16, tx).unwrap();
        let pane = open_scrollable_pane_menu(&mut app);
        let mut term = Terminal::new(TestBackend::new(80, 16)).unwrap();
        scroll_move_to_tab_offscreen(&mut app, &mut term);
        assert!(app.pane_menu.as_ref().unwrap().selected.is_none());
        assert_eq!(move_to_tab_rect(&app).height, 0);

        let menu = app.pane_menu.as_mut().unwrap();
        menu.move_open = true;
        menu.move_selected = Some(0);
        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let menu = app.pane_menu.as_ref().unwrap();
        assert!(
            !menu.move_open
                && menu.move_selected.is_none()
                && app.active_frame.pane_menu_tab_rects.is_empty(),
            "a hidden parent closes the submenu"
        );

        let menu = app.pane_menu.as_mut().unwrap();
        menu.move_open = true;
        menu.move_selected = Some(0);
        app.hover = None;
        let tabs = app.ws().tabs.len();
        let active = app.ws().active_tab;
        app.handle_pane_menu_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            app.ws().tabs.len(),
            tabs,
            "Enter does not use an undrawn tab"
        );
        assert_eq!(app.ws().active_tab, active);
        assert!(app.layout().leaves().contains(&pane));
        let menu = app.pane_menu.as_ref().unwrap();
        assert!(!menu.move_open);
        assert!(menu.move_selected.is_none());
    }

    #[test]
    fn keyboard_selection_reveals_move_to_tab_before_drawing_submenu() {
        use ratatui::{backend::TestBackend, Terminal};

        let _env = crate::persist::test_env("pane-menu-reveal-parent");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 16, tx).unwrap();
        open_scrollable_pane_menu(&mut app);
        let mut term = Terminal::new(TestBackend::new(80, 16)).unwrap();
        scroll_move_to_tab_offscreen(&mut app, &mut term);
        let parent = app
            .pane_menu_items()
            .iter()
            .position(|item| *item == crate::app::PaneMenuItem::MoveToTab)
            .unwrap();
        let menu = app.pane_menu.as_mut().unwrap();
        menu.selected = Some(parent);
        menu.move_open = true;
        menu.move_selected = Some(0);
        term.draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        assert!(
            move_to_tab_rect(&app).height > 0,
            "selection brings the parent back"
        );
        let menu = app.pane_menu.as_ref().unwrap();
        assert!(menu.move_open);
        assert_eq!(menu.move_selected, Some(0));
        assert!(
            app.active_frame
                .pane_menu_tab_rects
                .iter()
                .any(|(_, rect)| rect.height > 0),
            "the submenu is drawn only after its parent is visible"
        );
    }

    #[test]
    fn queued_down_keeps_the_hidden_move_submenu_while_its_parent_stays_selected() {
        use ratatui::{backend::TestBackend, Terminal};

        let _env = crate::persist::test_env("pane-menu-queued-submenu");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 16, tx).unwrap();
        app.run_cmd(Cmd::SplitRight);
        app.run_cmd(Cmd::NewTab);
        app.focus_tab(0).unwrap();
        app.open_pane_menu(app.layout().focus, 2, 2);
        app.pane_menu.as_mut().unwrap().module_actions = (0..16)
            .map(|index| crate::app::ModuleMenuAction {
                module_id: format!("module-{index}"),
                action_id: format!("action-{index}"),
                title: format!("Action {index}"),
            })
            .collect();
        assert!(
            app.pane_menu.as_ref().unwrap().move_targets.len() >= 2,
            "Down needs another submenu row to land on"
        );
        let mut term = Terminal::new(TestBackend::new(80, 16)).unwrap();
        scroll_move_to_tab_offscreen(&mut app, &mut term);
        let parent = app
            .pane_menu_items()
            .iter()
            .position(|item| *item == crate::app::PaneMenuItem::MoveToTab)
            .unwrap();
        let menu = app.pane_menu.as_mut().unwrap();
        menu.selected = Some(parent);
        menu.move_open = true;
        menu.move_selected = Some(0);
        assert_eq!(move_to_tab_rect(&app).height, 0);

        app.handle_pane_menu_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        let menu = app.pane_menu.as_ref().unwrap();
        assert_eq!(
            menu.selected,
            Some(parent),
            "Down stays out of the main menu"
        );
        assert!(menu.move_open);
        assert_eq!(menu.move_selected, Some(1), "Down moves inside the submenu");
    }

    #[test]
    fn pane_menu_same_row_motion_redraws_only_when_selection_is_cleared() {
        use ratatui::{backend::TestBackend, crossterm::event::MouseEventKind, Terminal};

        let _env = crate::persist::test_env("pane-menu-same-row");
        for submenu in [false, true] {
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut app = App::new(120, 40, tx).unwrap();
            app.run_cmd(Cmd::SplitRight);
            app.run_cmd(Cmd::PaneMenu);
            if submenu {
                let menu = app.pane_menu.as_mut().unwrap();
                menu.selected = None;
                menu.move_open = true;
                menu.move_selected = Some(0);
            }
            let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
            let rect = if submenu {
                app.active_frame.pane_menu_tab_rects[0].1
            } else {
                app.active_frame.pane_menu_items[1].1
            };
            assert!(rect.width > 2 && rect.height > 0);
            app.hover = Some((rect.x, rect.y));
            let motion = AppEvent::Mouse(ratatui::crossterm::event::MouseEvent {
                kind: MouseEventKind::Moved,
                column: rect.x + 1,
                row: rect.y,
                modifiers: KeyModifiers::NONE,
            });
            assert!(app.handle_event(motion), "clearing selection must redraw");
            let menu = app.pane_menu.as_ref().unwrap();
            assert!(menu.selected.is_none());
            assert!(menu.move_selected.is_none());
            term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
            assert!(
                !app.handle_event(AppEvent::Mouse(ratatui::crossterm::event::MouseEvent {
                    kind: MouseEventKind::Moved,
                    column: rect.x + 2,
                    row: rect.y,
                    modifiers: KeyModifiers::NONE,
                })),
                "unchanged hover and selection need no redraw"
            );
        }
    }

    #[test]
    fn pane_menu_enter_activates_hover_after_pointer_clears_selection() {
        use ratatui::{backend::TestBackend, crossterm::event::MouseEventKind, Terminal};

        let _env = crate::persist::test_env("pane-menu-hover-enter");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.run_cmd(Cmd::PaneMenu);
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let rect = app
            .active_frame
            .pane_menu_items
            .iter()
            .find(|(item, _)| *item == crate::app::PaneMenuItem::RenamePane)
            .unwrap()
            .1;
        app.handle_event(AppEvent::Mouse(ratatui::crossterm::event::MouseEvent {
            kind: MouseEventKind::Moved,
            column: rect.x + 1,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        assert!(app.pane_menu.as_ref().unwrap().selected.is_none());
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(app.pane_menu.is_none());
        assert!(
            app.pane_rename.is_some(),
            "Enter runs the hovered rename row"
        );
    }

    #[test]
    fn pane_menu_submenu_enter_activates_hover_after_pointer_clears_selection() {
        use ratatui::{backend::TestBackend, crossterm::event::MouseEventKind, Terminal};

        let _env = crate::persist::test_env("pane-menu-submenu-hover-enter");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 40, tx).unwrap();
        app.run_cmd(Cmd::SplitRight);
        let pane = app.layout().focus;
        app.run_cmd(Cmd::NewTab);
        app.focus_tab(0).unwrap();
        app.run_cmd(Cmd::PaneMenu);
        let parent = app
            .pane_menu_items()
            .iter()
            .position(|item| *item == crate::app::PaneMenuItem::MoveToTab)
            .unwrap();
        app.pane_menu.as_mut().unwrap().selected = Some(parent);
        app.handle_pane_menu_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let rect = app
            .active_frame
            .pane_menu_tab_rects
            .iter()
            .find(|(target, _)| *target == crate::app::MoveTarget::NewTab)
            .unwrap()
            .1;
        app.handle_event(AppEvent::Mouse(ratatui::crossterm::event::MouseEvent {
            kind: MouseEventKind::Moved,
            column: rect.x + 1,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let menu = app.pane_menu.as_ref().unwrap();
        assert!(menu.selected.is_none());
        assert!(menu.move_selected.is_none());
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(app.pane_menu.is_none());
        assert_eq!(app.ws().tabs.len(), 3, "Enter runs the hovered New Tab row");
        assert_eq!(app.layout().focus, pane);
        assert_eq!(app.ws().active_tab, 2);
    }

    #[test]
    fn leaving_move_to_tab_by_keyboard_keeps_the_parent_selected() {
        let _env = crate::persist::test_env("pane-menu-back-to-parent");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.run_cmd(Cmd::SplitRight);
        app.run_cmd(Cmd::PaneMenu);
        let parent = app
            .pane_menu_items()
            .iter()
            .position(|item| *item == crate::app::PaneMenuItem::MoveToTab)
            .expect("a split pane can move to a new tab");
        app.pane_menu.as_mut().unwrap().selected = None;
        app.pane_menu.as_mut().unwrap().move_open = true;
        app.pane_menu.as_mut().unwrap().move_selected = Some(0);
        app.handle_pane_menu_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        let menu = app.pane_menu.as_ref().unwrap();
        assert!(!menu.move_open);
        assert!(menu.move_selected.is_none());
        assert_eq!(menu.selected, Some(parent));
    }

    #[test]
    fn next_done_agent_cycles_and_records_focus_history() {
        let _env = crate::persist::test_env("next-done-agent");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();

        app.run_cmd(Cmd::SplitRight);
        let ids = app.layout().leaves();
        assert_eq!(ids.len(), 2, "split gave two panes");
        for &id in &ids {
            let mut status = PaneStatus::new("claude".to_string());
            status.state = crate::ui::theme::State::Done;
            app.status.insert(id, status);
        }

        let origin = app.layout().focus;
        app.run_cmd(Cmd::NextDoneAgent);
        let done = app.layout().focus;
        assert_ne!(done, origin, "jumped to the other done agent");

        app.run_cmd(Cmd::FocusBack);
        assert_eq!(app.layout().focus, origin, "returned through focus history");
        app.run_cmd(Cmd::FocusForward);
        assert_eq!(app.layout().focus, done, "advanced through focus history");
    }

    #[test]
    fn focus_history_skips_closed_panes() {
        let _env = crate::persist::test_env("focus-history-closed");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let first = app.layout().focus;
        app.run_cmd(Cmd::SplitRight);
        let second = app.layout().focus;
        app.focus_pane_global(first);
        app.close_pane(second);

        app.run_cmd(Cmd::FocusBack);
        assert_eq!(app.layout().focus, first);
    }

    #[test]
    fn focus_history_returns_across_tabs() {
        let _env = crate::persist::test_env("previous-focus-tabs");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let origin = app.layout().focus;
        let other = crate::ids::PaneId::alloc();
        app.workspaces[0]
            .tabs
            .push(Tab::panes(TileLayout::new(other)));

        app.focus_tab(1).unwrap();
        assert_eq!(app.layout().focus, other);
        app.run_cmd(Cmd::FocusBack);

        assert_eq!(app.ws().active_tab, 0);
        assert_eq!(app.layout().focus, origin);
    }

    #[test]
    fn next_done_agent_ignores_non_agents_and_other_states() {
        let _env = crate::persist::test_env("next-done-agent-none");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.run_cmd(Cmd::SplitRight);
        let before = app.layout().focus;
        let history_back = app.focus_history_back.clone();
        let history_forward = app.focus_history_forward.clone();

        app.focus_next_done_agent();

        assert_eq!(app.layout().focus, before);
        assert_eq!(app.focus_history_back, history_back);
        assert_eq!(app.focus_history_forward, history_forward);
    }

    #[test]
    fn next_attention_cycles_blocked_agents() {
        let _env = crate::persist::test_env("next-attention");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();

        // Two panes in the tab, both marked as blocked agents.
        app.run_cmd(Cmd::SplitRight);
        let ids = app.layout().leaves();
        assert_eq!(ids.len(), 2, "split gave two panes");
        for &id in &ids {
            let mut st = PaneStatus::new("claude".to_string());
            st.state = crate::ui::theme::State::Blocked;
            app.status.insert(id, st);
        }

        // From whichever pane is focused, cycling reaches the other, then wraps.
        let start = app.layout().focus;
        app.focus_next_attention();
        let second = app.layout().focus;
        assert_ne!(second, start, "moved to the other waiting agent");
        app.focus_next_attention();
        assert_eq!(app.layout().focus, start, "wrapped back to the first");
    }

    #[test]
    fn next_attention_no_blocked_keeps_focus() {
        let _env = crate::persist::test_env("next-attention-none");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.run_cmd(Cmd::SplitRight);
        let before = app.layout().focus;
        // No pane is in the Blocked state → focus must not move.
        app.focus_next_attention();
        assert_eq!(
            app.layout().focus,
            before,
            "no waiting agents: focus unchanged"
        );
    }
}
