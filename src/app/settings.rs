//! The Settings modal — transient UI state plus open/close, key & click
//! handling, and the per-tab apply logic that mutates `App.config`, applies the
//! change live, and persists it. See docs/15.

use super::*;
use crate::config;
use crate::ui::theme;

/// The Keys tab leads with two special selectable rows before the command list
/// (docs/64): the prefix chord, then the preset chooser.
pub const KEYS_PREFIX_ROW: usize = 0;
pub const KEYS_PRESET_ROW: usize = 1;
pub const KEYS_HEADER_ROWS: usize = 2;
/// Auto-switch, dark theme, and light theme sit above the theme list.
pub const THEME_FOLLOW_ROWS: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SettingsTab {
    General,
    Theme,
    Layout,
    Keys,
    Modules,
    Integrations,
    Language,
}

impl SettingsTab {
    pub const ALL: [SettingsTab; 7] = [
        SettingsTab::General,
        SettingsTab::Theme,
        SettingsTab::Layout,
        SettingsTab::Keys,
        SettingsTab::Modules,
        SettingsTab::Integrations,
        SettingsTab::Language,
    ];

    /// The tab label in the active UI language (docs/21).
    pub fn label(self, cat: &crate::i18n::Catalog) -> &'static str {
        match self {
            SettingsTab::General => cat.tab_general,
            SettingsTab::Theme => cat.tab_theme,
            SettingsTab::Layout => cat.tab_layout,
            SettingsTab::Keys => cat.tab_keys,
            SettingsTab::Modules => cat.tab_modules,
            SettingsTab::Integrations => cat.tab_agents,
            SettingsTab::Language => cat.tab_language,
        }
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }

    fn from_index(i: usize) -> SettingsTab {
        Self::ALL[i % Self::ALL.len()]
    }
}

/// Transient state of the open Settings modal.
pub struct SettingsUi {
    pub tab: SettingsTab,
    pub cursor: usize,
    /// Candidate prefix captured once and waiting for the same chord again.
    /// Nothing is persisted until confirmation succeeds.
    pub prefix_candidate: Option<String>,
    /// First visual row shown in the scrolling tabs (General and Layout).
    /// Persisting this while the modal is open prevents a visible button click
    /// from re-anchoring the list around its newly selected row.
    pub list_scroll: usize,
    /// In the Keys tab: capturing the next key press to rebind `cursor`'s command.
    pub capturing: bool,
}

/// A selectable row in the Layout tab (docs/15 + docs/29). The pane-layout and
/// DIFF rows come first, then a `── Docks ──` divider with sidebar and dock
/// controls. `Dock` rows carry `[Left] [Right]` place buttons.
#[derive(Clone)]
pub enum LayoutRow {
    SidebarWidth,
    ColGap,
    RowGap,
    Scrollback,
    MobileWidth,
    PaneTitles,
    PaneTitlePath,
    ResumeWs,
    DiffLayout,
    DiffWrap,
    DiffContext,
    DiffLineNumbers,
    DiffMarkers,
    DiffColors,
    DiffProvider,
    DiffLiveRefresh,
    #[cfg(windows)]
    Shell,
    LeftVisible,
    RightVisible,
    RightWidth,
    Dock(DockKind),
    Bar(String),
}

/// A selectable row in the General tab: the app-wide preferences that are not
/// about looks or layout. The two file controls come first — which viewer, then
/// what a click does with it — then a `── Notifications ──` section (same
/// blank-gap + divider treatment as the Layout tab's Docks section).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GeneralRow {
    FileOpen,
    /// What a plain click on a FILES row does: preview, or a whole tab.
    FileClick,
    FilesShowHidden,
    ShiftEnter,
    CommanderWorking,
    CheckUpdates,
    /// Replay each agent's own CLI options on resume (docs/62).
    ResumeFlags,
    /// Open a new tab/split at the workspace root instead of inheriting the
    /// focused pane's cwd.
    NewPaneToWorkspaceRoot,
    FocusFollowsMouse,
    /// Draw direct Kitty graphics placements. Off until the user opts in.
    KittyGraphics,
    /// Show each agent's live session title in the AGENTS sidebar.
    AgentTitle,
    SoundStyle,
    SoundDone,
    SoundBlocked,
    TestDoneSound,
    TestBlockedSound,
}

/// A selectable row in the Modules tab (docs/13 §3.6): a module, or one of the
/// settings it declares (indented beneath it while the module is enabled).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ModuleRow {
    Module(usize),
    Setting(usize, usize),
}

/// Cap a module setting's typed value, so a pathological paste can't bloat the
/// module's `settings.json`.
const MODULE_SETTING_MAX: usize = 512;

impl App {
    /// The General tab's ordered selectable rows.
    pub fn general_rows(&self) -> Vec<GeneralRow> {
        vec![
            GeneralRow::FileOpen,
            GeneralRow::FileClick,
            GeneralRow::FilesShowHidden,
            GeneralRow::ShiftEnter,
            GeneralRow::CommanderWorking,
            GeneralRow::CheckUpdates,
            GeneralRow::ResumeFlags,
            GeneralRow::NewPaneToWorkspaceRoot,
            GeneralRow::FocusFollowsMouse,
            GeneralRow::KittyGraphics,
            GeneralRow::AgentTitle,
            GeneralRow::SoundStyle,
            GeneralRow::SoundDone,
            GeneralRow::SoundBlocked,
            GeneralRow::TestDoneSound,
            GeneralRow::TestBlockedSound,
        ]
    }

    /// Index of the first notification row (where the `── Notify ──` divider
    /// goes), mirroring `dock_section_start` in the Layout tab.
    ///
    /// The `── Notifications ──` divider sits above `AgentTitle`.
    pub fn general_section_start(&self) -> usize {
        self.general_rows()
            .iter()
            .position(|row| *row == GeneralRow::AgentTitle)
            .unwrap_or(0)
    }

    /// The Layout tab's ordered selectable rows (docs/29). The first index of the
    /// dock section (used to draw the `── Docks ──` divider) is `dock_section_start`.
    pub fn layout_rows(&self) -> Vec<LayoutRow> {
        let mut v = vec![
            LayoutRow::ColGap,
            LayoutRow::RowGap,
            LayoutRow::Scrollback,
            LayoutRow::MobileWidth,
            LayoutRow::PaneTitles,
            LayoutRow::PaneTitlePath,
            LayoutRow::ResumeWs,
        ];
        #[cfg(windows)]
        v.push(LayoutRow::Shell);
        v.push(LayoutRow::DiffLayout);
        v.push(LayoutRow::DiffWrap);
        v.push(LayoutRow::DiffContext);
        v.push(LayoutRow::DiffLineNumbers);
        v.push(LayoutRow::DiffMarkers);
        v.push(LayoutRow::DiffColors);
        v.push(LayoutRow::DiffProvider);
        v.push(LayoutRow::DiffLiveRefresh);
        v.push(LayoutRow::LeftVisible);
        v.push(LayoutRow::RightVisible);
        v.push(LayoutRow::SidebarWidth);
        v.push(LayoutRow::RightWidth);
        for k in self.available_docks() {
            v.push(LayoutRow::Dock(k));
        }
        for key in self.bar_setting_keys() {
            v.push(LayoutRow::Bar(key));
        }
        v
    }

    fn bar_setting_keys(&self) -> Vec<String> {
        // Settings rows describe declarations, not their placement. Keeping
        // this order stable prevents a Top/Bottom click from moving the row
        // under the pointer while the user is arranging widgets.
        self.bar.declarations.keys().cloned().collect()
    }

    pub fn bar_section_start(&self) -> usize {
        self.layout_rows()
            .iter()
            .position(|row| matches!(row, LayoutRow::Bar(_)))
            .unwrap_or(usize::MAX)
    }

    pub fn diff_section_start(&self) -> usize {
        self.layout_rows()
            .iter()
            .position(|row| matches!(row, LayoutRow::DiffLayout))
            .unwrap_or(usize::MAX)
    }

    /// Index of the first dock-section row (where the `── Docks ──` divider goes).
    pub fn dock_section_start(&self) -> usize {
        // Keep in step with `layout_rows`: the pane-layout and DIFF rows before
        // the sidebar controls and dock-placement rows.
        self.layout_rows()
            .iter()
            .position(|row| matches!(row, LayoutRow::LeftVisible))
            .unwrap_or(usize::MAX)
    }

    /// Open Settings on the **first** tab (General). Switching to Theme still
    /// preselects the active palette, via `settings_set_tab`.
    pub fn open_settings(&mut self) {
        self.settings = Some(SettingsUi {
            tab: SettingsTab::General,
            cursor: 0,
            prefix_candidate: None,
            list_scroll: 0,
            capturing: false,
        });
    }

    pub fn close_settings(&mut self) {
        self.settings = None;
        self.module_setting_edit = None;
        // Settings dims the server frame, so the dock's cached background must
        // be refreshed from a complete undimmed frame when it closes.
        self.force_redraw = true;
    }

    /// Open the changelog modal (click the status-line version number), scrolled to
    /// the top so the newest release is shown first.
    pub fn open_changelog(&mut self) {
        self.changelog_open = true;
        self.changelog_scroll = 0;
        self.changelog_rows = None; // rebuilt on the next draw
                                    // Ask again while the window is open. Opening the changelog *is* the
                                    // question "am I current?", and the periodic check may not have come
                                    // round since the release landed.
        if self.config.check_updates {
            crate::update::check_now(self.app_tx.clone());
        }
    }

    /// Number of selectable control rows in `tab` (for cursor clamping + render).
    pub fn settings_rows(&self, tab: SettingsTab) -> usize {
        match tab {
            SettingsTab::General => self.general_rows().len(),
            SettingsTab::Theme => self.theme_registry.entries().len() + THEME_FOLLOW_ROWS,
            SettingsTab::Layout => self.layout_rows().len(),
            // Rebindable commands first, then the read-only reference rows — the
            // cursor steps through both so the whole reference is keyboard-reachable.
            SettingsTab::Keys => {
                KEYS_HEADER_ROWS + crate::app::Cmd::ALL.len() + crate::app::key_reference_rows()
            }
            SettingsTab::Modules => self.module_rows().len(),
            SettingsTab::Integrations => crate::integration::agent_count(),
            SettingsTab::Language => crate::i18n::LANGS.len(),
        }
    }

    pub fn handle_settings_key(&mut self, key: KeyEvent) {
        let Some((tab, cursor, capturing, prefix_candidate)) = self
            .settings
            .as_ref()
            .map(|ui| (ui.tab, ui.cursor, ui.capturing, ui.prefix_candidate.clone()))
        else {
            return;
        };
        // Keys tab: while capturing, the next key press *is* the new binding
        // (Esc cancels). This must intercept before the normal handling so keys
        // like Tab / digits can themselves be bound.
        if capturing {
            // Capture waits for a fresh Press. A held candidate must not
            // confirm itself as the prefix or rebind a command.
            if super::is_key_repeat(&key) {
                return;
            }
            if cursor == KEYS_PREFIX_ROW {
                if key.code == KeyCode::Esc {
                    if let Some(ui) = self.settings.as_mut() {
                        ui.capturing = false;
                        ui.prefix_candidate = None;
                    }
                    return;
                }
                let Some(spec) = Self::prefix_spec_from_key(&key) else {
                    self.show_toast(self.catalog.settings.keys_invalid_prefix);
                    return;
                };
                if prefix_candidate.as_deref() == Some(spec.as_str()) {
                    self.set_prefix(&spec);
                    if let Some(ui) = self.settings.as_mut() {
                        ui.capturing = false;
                        ui.prefix_candidate = None;
                    }
                } else {
                    let label = keys::PrefixSpec::parse(&spec)
                        .map(|prefix| prefix.label())
                        .unwrap_or(spec.clone());
                    if let Some(ui) = self.settings.as_mut() {
                        ui.prefix_candidate = Some(spec);
                    }
                    self.show_toast(
                        self.catalog
                            .settings
                            .keys_confirm_prefix
                            .replace("{key}", &label),
                    );
                }
                return;
            }
            if key.code != KeyCode::Esc {
                if let (Some(cmd), Some(s)) = (Self::keys_cmd_at(cursor), keys::key_string(&key)) {
                    self.rebind(cmd, s);
                }
            }
            if let Some(ui) = self.settings.as_mut() {
                ui.capturing = false;
                ui.prefix_candidate = None;
            }
            return;
        }
        // A held key moves the cursor, radio selection, or numeric sliders.
        // Toggles, activations, resets, tab switches, and cycles run once.
        if super::is_key_repeat(&key) {
            let continuous = match key.code {
                KeyCode::Up | KeyCode::Down => true,
                KeyCode::Left | KeyCode::Right => match tab {
                    SettingsTab::Theme => cursor >= THEME_FOLLOW_ROWS,
                    SettingsTab::Language => true,
                    SettingsTab::Layout => matches!(
                        self.layout_rows().get(cursor),
                        Some(
                            LayoutRow::SidebarWidth
                                | LayoutRow::RightWidth
                                | LayoutRow::Scrollback
                                | LayoutRow::MobileWidth
                                | LayoutRow::DiffContext
                        )
                    ),
                    _ => false,
                },
                _ => false,
            };
            if !continuous {
                return;
            }
        }
        match key.code {
            KeyCode::Esc => self.close_settings(),
            KeyCode::Tab => self.settings_set_tab(SettingsTab::from_index(tab.index() + 1)),
            KeyCode::BackTab => self.settings_set_tab(SettingsTab::from_index(
                tab.index() + SettingsTab::ALL.len() - 1,
            )),
            KeyCode::Up => self.settings_move(-1),
            KeyCode::Down => self.settings_move(1),
            KeyCode::Left => self.settings_adjust(cursor, -1),
            KeyCode::Right => self.settings_adjust(cursor, 1),
            KeyCode::Enter if tab == SettingsTab::Theme => self.settings_enter_theme(cursor),
            KeyCode::Enter | KeyCode::Char(' ') => self.settings_activate(cursor),
            // In the Keys tab, Backspace/Delete resets a binding to its default:
            // the prefix row back to Ctrl+Space, a command row to its default key
            // (a no-op on the preset / reference rows, which have nothing to reset).
            KeyCode::Backspace | KeyCode::Delete if tab == SettingsTab::Keys => {
                if cursor == KEYS_PREFIX_ROW {
                    self.set_prefix("ctrl+space");
                } else if let Some(cmd) = Self::keys_cmd_at(cursor) {
                    self.reset_binding(cmd);
                }
            }
            KeyCode::Char(c) if ('1'..='7').contains(&c) => {
                self.settings_set_tab(SettingsTab::from_index(c as usize - '1' as usize));
            }
            _ => {}
        }
    }

    /// Route a click while the modal is open (close / switch tab / hit a control).
    pub fn handle_settings_click(&mut self, c: u16, r: u16) {
        let hit = |rect: Rect| c >= rect.x && c < rect.right() && r >= rect.y && r < rect.bottom();
        if self.settings_close_rect.is_some_and(hit) {
            self.close_settings();
            return;
        }
        // A click outside the modal dismisses it.
        if self.settings_modal_rect.is_some_and(|m| !hit(m)) {
            self.close_settings();
            return;
        }
        if let Some((tab, _)) = self
            .settings_tab_rects
            .iter()
            .find(|(_, rect)| hit(*rect))
            .copied()
        {
            self.settings_set_tab(tab);
            return;
        }
        // Installed themes expose a separate right-aligned remove action. Handle
        // it before the row body so removal never previews/selects the target.
        if self
            .settings
            .as_ref()
            .is_some_and(|ui| ui.tab == SettingsTab::Theme)
        {
            if let Some(id) = self
                .settings_theme_remove_rects
                .iter()
                .find(|(_, rect)| hit(*rect))
                .map(|(id, _)| id.clone())
            {
                self.request_theme_uninstall(&id);
                return;
            }
        }
        // A click on a slider arrow steps that control in its direction.
        if let Some((i, delta, _)) = self
            .settings_arrow_rects
            .iter()
            .find(|(_, _, rect)| hit(*rect))
            .copied()
        {
            if let Some(ui) = self.settings.as_mut() {
                ui.cursor = i;
            }
            self.settings_adjust(i, delta);
            return;
        }
        // A click on a control row selects it, and activates it unless it's a
        // slider (those only change via their ‹ › arrows).
        if let Some((i, _)) = self
            .settings_ctl_rects
            .iter()
            .find(|(_, rect)| hit(*rect))
            .map(|(i, rect)| (*i, *rect))
        {
            let tab = self.settings.as_ref().map(|u| u.tab);
            if let Some(ui) = self.settings.as_mut() {
                ui.cursor = i;
            }
            // Slider/button rows only change via their arrows/buttons, so a click
            // on the row body just selects it: the Layout width sliders and dock
            // `[Left] [Right]` place rows.
            let is_slider = match tab {
                Some(SettingsTab::Layout) => matches!(
                    self.layout_rows().get(i),
                    Some(LayoutRow::SidebarWidth)
                        | Some(LayoutRow::RightWidth)
                        | Some(LayoutRow::MobileWidth)
                        | Some(LayoutRow::Scrollback)
                        | Some(LayoutRow::DiffContext)
                        | Some(LayoutRow::Dock(_))
                        | Some(LayoutRow::Bar(_))
                ),
                // The General-tab choosers only move via their `‹ ›` arrows: a
                // click on the row body selects it. Missing one here is silent —
                // the click falls through to `settings_activate`, which steps the
                // value and persists it, so selecting a row would change it.
                Some(SettingsTab::General) => matches!(
                    self.general_rows().get(i),
                    Some(GeneralRow::FileOpen)
                        | Some(GeneralRow::FileClick)
                        | Some(GeneralRow::ShiftEnter)
                        | Some(GeneralRow::CommanderWorking)
                        | Some(GeneralRow::SoundStyle)
                ),
                // Dark/light names move only from their arrows. The follow
                // switch on row 0 still toggles from a row click.
                Some(SettingsTab::Theme) => (1..THEME_FOLLOW_ROWS).contains(&i),
                // Number/enum module settings likewise only move via `‹ ›`.
                Some(SettingsTab::Modules) => self.module_row_is_slider(i),
                _ => false,
            };
            if !is_slider {
                self.settings_activate(i);
            }
        }
    }

    fn settings_set_tab(&mut self, tab: SettingsTab) {
        let cursor = match tab {
            SettingsTab::Theme => {
                self.theme_registry
                    .index_of(&self.config.theme)
                    .unwrap_or(0)
                    + THEME_FOLLOW_ROWS
            }
            SettingsTab::Language => lang_cursor(&self.config.language),
            _ => 0,
        };
        if let Some(ui) = self.settings.as_mut() {
            ui.tab = tab;
            ui.cursor = cursor;
            ui.prefix_candidate = None;
            ui.list_scroll = 0;
            ui.capturing = false;
        }
    }

    /// Mouse-wheel scroll in the open modal: nudge the selection a few rows so a
    /// long list (the Keys reference, the theme list) scrolls without holding the
    /// arrows. `dir` is -1 (up) or +1 (down).
    pub fn settings_scroll(&mut self, dir: i32) {
        self.settings_move(dir * 3);
    }

    fn settings_move(&mut self, delta: i32) {
        let Some(&SettingsUi { tab, cursor, .. }) = self.settings.as_ref() else {
            return;
        };
        let rows = self.settings_rows(tab);
        if rows == 0 {
            return;
        }
        let new = (cursor as i32 + delta).clamp(0, rows as i32 - 1) as usize;
        if let Some(ui) = self.settings.as_mut() {
            ui.cursor = new;
        }
        // Theme / Language preview live as the selection moves.
        if tab == SettingsTab::Theme {
            if let Some(index) = new.checked_sub(THEME_FOLLOW_ROWS) {
                if let Some(id) = self
                    .theme_registry
                    .entries()
                    .get(index)
                    .map(|entry| entry.id.clone())
                {
                    self.apply_theme(&id);
                }
            }
        } else if tab == SettingsTab::Language {
            self.apply_language(crate::i18n::LANGS[new]);
        }
    }

    fn settings_adjust(&mut self, cursor: usize, delta: i32) {
        let Some(tab) = self.settings.as_ref().map(|u| u.tab) else {
            return;
        };
        match tab {
            // radio tabs: ‹ › move the selection like up/down
            SettingsTab::Theme if cursor < THEME_FOLLOW_ROWS => {
                self.adjust_theme_follow(cursor, delta)
            }
            SettingsTab::Theme => self.settings_move(delta),
            SettingsTab::Language => self.settings_move(delta),
            SettingsTab::Layout => self.adjust_layout(cursor, delta),
            SettingsTab::General => self.adjust_general(cursor, delta),
            // Only the preset row responds to ‹ › (it cycles presets); rebinding a
            // command is Enter (capture), and the prefix row captures a chord.
            SettingsTab::Keys if cursor == KEYS_PRESET_ROW => self.cycle_preset(delta),
            SettingsTab::Keys => {}
            SettingsTab::Integrations => self.settings_activate(cursor),
            SettingsTab::Modules => self.toggle_module(cursor, Some(delta)),
        }
    }

    fn settings_activate(&mut self, cursor: usize) {
        let Some(tab) = self.settings.as_ref().map(|u| u.tab) else {
            return;
        };
        if let Some(ui) = self.settings.as_mut() {
            ui.capturing = false;
            ui.prefix_candidate = None;
        }
        match tab {
            SettingsTab::Theme if cursor < THEME_FOLLOW_ROWS => self.adjust_theme_follow(cursor, 1),
            SettingsTab::Theme => {
                let index = cursor
                    .saturating_sub(THEME_FOLLOW_ROWS)
                    .min(self.theme_registry.entries().len().saturating_sub(1));
                if let Some(id) = self
                    .theme_registry
                    .entries()
                    .get(index)
                    .map(|entry| entry.id.clone())
                {
                    self.apply_theme(&id);
                }
            }
            SettingsTab::Language => {
                self.apply_language(crate::i18n::LANGS[cursor.min(crate::i18n::LANGS.len() - 1)])
            }
            SettingsTab::Layout => self.activate_layout(cursor),
            // Enter/click: Test rows ring their cue, everything else steps.
            SettingsTab::General => match self.general_rows().get(cursor).copied() {
                Some(GeneralRow::TestDoneSound) => self.test_sound(crate::sound::SoundCue::Done),
                Some(GeneralRow::TestBlockedSound) => {
                    self.test_sound(crate::sound::SoundCue::Blocked)
                }
                _ => self.adjust_general(cursor, 1),
            },
            // Enter on a rebindable Keys row starts capturing the next key as its
            // binding; on a reference row there's nothing to capture.
            SettingsTab::Keys => match cursor {
                // The preset row applies the next preset on Enter/click.
                KEYS_PRESET_ROW => self.cycle_preset(1),
                // The prefix row and every command row capture the next key.
                KEYS_PREFIX_ROW => {
                    if let Some(ui) = self.settings.as_mut() {
                        ui.capturing = true;
                        ui.prefix_candidate = None;
                    }
                }
                _ => {
                    if Self::keys_cmd_at(cursor).is_some() {
                        if let Some(ui) = self.settings.as_mut() {
                            ui.capturing = true;
                            ui.prefix_candidate = None;
                        }
                    }
                }
            },
            SettingsTab::Integrations => self.install_integration(cursor),
            SettingsTab::Modules => self.toggle_module(cursor, None),
        }
    }

    /// The command at row `cursor` in the Keys tab, or `None` when the cursor is
    /// on a read-only reference row (which lives past the command list).
    fn keys_cmd_at(cursor: usize) -> Option<crate::app::Cmd> {
        cursor
            .checked_sub(KEYS_HEADER_ROWS)
            .and_then(|i| crate::app::Cmd::ALL.get(i).copied())
    }

    /// Convert a captured event to one canonical safe prefix. Function keys can
    /// stand alone; character and Space prefixes require Ctrl or Alt. Super,
    /// Hyper, and Meta are rejected because desktop environments commonly keep
    /// them before the terminal can report them consistently.
    fn prefix_spec_from_key(key: &KeyEvent) -> Option<String> {
        if key
            .modifiers
            .intersects(KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META)
        {
            return None;
        }
        if key.code == KeyCode::Null {
            return Some("ctrl+space".to_string());
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let mut shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let base = match key.code {
            KeyCode::Char('@') if ctrl => {
                // Ctrl+Space may arrive as the physical Ctrl+Shift+2 (`@`). The
                // resulting terminal key is still NUL, so persist Ctrl+Space.
                shift = false;
                "space".to_string()
            }
            KeyCode::Char(' ') if ctrl => "space".to_string(),
            KeyCode::Char(' ') => "space".to_string(),
            KeyCode::Char('+') => "plus".to_string(),
            KeyCode::Char(character) if character.is_ascii() => {
                character.to_ascii_lowercase().to_string()
            }
            KeyCode::F(number @ 1..=12) => format!("f{number}"),
            _ => return None,
        };
        let mut parts = Vec::new();
        if ctrl {
            parts.push("ctrl");
        }
        if alt {
            parts.push("alt");
        }
        if shift {
            parts.push("shift");
        }
        parts.push(&base);
        let candidate = parts.join("+");
        keys::PrefixSpec::parse(&candidate).map(|prefix| prefix.spec())
    }

    /// The index of the preset that exactly matches the current config, or `None`
    /// when the user has customized beyond any preset ("Custom").
    pub fn current_preset(&self) -> Option<usize> {
        keys::presets().iter().position(|p| {
            p.prefix == self.config.prefix
                && self.config.keybindings.len() == p.binds.len()
                && p.binds
                    .iter()
                    .all(|(id, k)| self.config.keybindings.get(*id).map(|v| v == k) == Some(true))
        })
    }

    /// Cycle to the next/previous preset and apply it (the Preset row's `‹ ›`).
    fn cycle_preset(&mut self, delta: i32) {
        let ps = keys::presets();
        let n = ps.len() as i32;
        if n == 0 {
            return;
        }
        let cur = self.current_preset().unwrap_or(0) as i32;
        let next = (((cur + delta) % n) + n) % n;
        self.apply_preset(ps[next as usize].id);
    }

    /// The Modules tab's dynamic row model: one row per installed module,
    /// followed by an indented row per setting it declares while it is enabled.
    /// Disabled modules collapse, so the list stays short.
    pub fn module_rows(&self) -> Vec<ModuleRow> {
        let mut v = Vec::new();
        for (mi, m) in self.modules.modules.iter().enumerate() {
            v.push(ModuleRow::Module(mi));
            if m.enabled && m.warning.is_none() {
                v.extend((0..m.manifest.settings.len()).map(|si| ModuleRow::Setting(mi, si)));
            }
        }
        v
    }

    /// Whether Modules row `i` is a `‹ ›` stepper (number/enum), which a click on
    /// the row body should only select, not change.
    fn module_row_is_slider(&self, i: usize) -> bool {
        use crate::module::manifest::SettingKind;
        let Some(ModuleRow::Setting(mi, si)) = self.module_rows().get(i).copied() else {
            return false;
        };
        self.modules
            .modules
            .get(mi)
            .and_then(|m| m.manifest.settings.get(si))
            .is_some_and(|s| matches!(s.kind, SettingKind::Number | SettingKind::Enum))
    }

    /// Enable/disable the module at `cursor`, or step its setting. `delta` is
    /// the direction for a `‹ ›` press; `None` means "activate" (Enter/click),
    /// which toggles a bool and opens the prompt for a string.
    fn toggle_module(&mut self, cursor: usize, delta: Option<i32>) {
        match self.module_rows().get(cursor).copied() {
            Some(ModuleRow::Module(mi)) => {
                if let Some(m) = self.modules.modules.get(mi) {
                    let (id, on) = (m.id.clone(), !m.enabled);
                    let _ = self.module_set_enabled(&id, on);
                    // Collapsing a module can leave the cursor past the end.
                    self.clamp_settings_cursor();
                }
            }
            Some(ModuleRow::Setting(mi, si)) => self.adjust_module_setting(mi, si, delta),
            None => {}
        }
    }

    /// Apply a step (or an activation) to one declared module setting.
    fn adjust_module_setting(&mut self, mi: usize, si: usize, delta: Option<i32>) {
        use crate::module::manifest::SettingKind;
        let Some((id, spec)) = self.modules.modules.get(mi).and_then(|m| {
            m.manifest
                .settings
                .get(si)
                .map(|s| (m.id.clone(), s.clone()))
        }) else {
            return;
        };
        let current = crate::module::settings::get(
            &self.modules.find(&id).unwrap().manifest.clone(),
            &id,
            &spec.key,
        )
        .unwrap_or_else(|| spec.default_value());

        // A string setting has nothing to step — Enter (and either arrow) opens
        // the inline prompt instead.
        if spec.kind == SettingKind::String {
            self.module_setting_edit = Some(ModuleSettingEdit {
                module_id: id,
                key: spec.key.clone(),
                title: spec.title.clone(),
                // A secret starts empty rather than revealing the stored value.
                buffer: if spec.secret {
                    String::new()
                } else {
                    current.as_str().unwrap_or_default().to_string()
                },
                secret: spec.secret,
            });
            return;
        }
        // Enter on a bool flips it; on a number/enum it advances one step.
        let step = delta.unwrap_or(1) as i64;
        let next = crate::module::settings::stepped(&spec, &current, step);
        if let Err(e) = self.module_set_setting(&id, &spec.key, next) {
            self.show_toast(e);
        }
    }

    /// Key handling for the inline module-setting prompt (docs/13 §3.6).
    /// `Enter` saves, `Esc` cancels — the same contract as the rename modals.
    pub fn handle_module_setting_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.module_setting_edit = None,
            KeyCode::Enter => {
                if let Some(e) = self.module_setting_edit.take() {
                    let v = Value::String(e.buffer);
                    if let Err(err) = self.module_set_setting(&e.module_id, &e.key, v) {
                        self.show_toast(err);
                    }
                }
            }
            KeyCode::Backspace => {
                if let Some(e) = self.module_setting_edit.as_mut() {
                    e.buffer.pop();
                }
            }
            KeyCode::Char(c) => {
                if let Some(e) = self.module_setting_edit.as_mut() {
                    if e.buffer.chars().count() < MODULE_SETTING_MAX {
                        e.buffer.push(c);
                    }
                }
            }
            _ => {}
        }
    }

    /// Keep the settings cursor inside the current tab's row count (rows can
    /// shrink under it when a module collapses).
    fn clamp_settings_cursor(&mut self) {
        let Some(tab) = self.settings.as_ref().map(|u| u.tab) else {
            return;
        };
        let max = self.settings_rows(tab).saturating_sub(1);
        if let Some(ui) = self.settings.as_mut() {
            ui.cursor = ui.cursor.min(max);
        }
    }

    fn adjust_theme_follow(&mut self, cursor: usize, delta: i32) {
        match cursor {
            0 => {
                self.config.theme_follow.auto_switch = !self.config.theme_follow.auto_switch;
            }
            1 => self.cycle_theme_follow_name(true, delta),
            2 => self.cycle_theme_follow_name(false, delta),
            _ => return,
        }
        if cursor != 0 {
            // cycle_theme_follow_name already persisted and reapplied.
            return;
        }
        self.persist_config();
        self.reapply_host_theme();
    }

    fn cycle_theme_follow_name(&mut self, dark: bool, delta: i32) {
        let mut names = vec![String::new()];
        names.extend(
            self.theme_registry
                .entries()
                .iter()
                .map(|entry| entry.id.clone()),
        );
        let current = if dark {
            self.config.theme_follow.dark.as_str()
        } else {
            self.config.theme_follow.light.as_str()
        };
        let index = names.iter().position(|name| name == current).unwrap_or(0) as i32;
        let count = names.len() as i32;
        let next = ((index + delta).rem_euclid(count.max(1))) as usize;
        let chosen = names[next].clone();
        if dark {
            self.config.theme_follow.dark = chosen;
        } else {
            self.config.theme_follow.light = chosen;
        }
        self.persist_config();
        self.reapply_host_theme();
    }

    pub(crate) fn theme_follow_label(&self, dark: bool) -> String {
        let name = if dark {
            self.config.theme_follow.dark.as_str()
        } else {
            self.config.theme_follow.light.as_str()
        };
        if name.is_empty() {
            self.catalog.theme_follow_off.to_string()
        } else {
            name.to_string()
        }
    }

    fn reapply_host_theme(&mut self) {
        if let Some(colors) = self.host_terminal_colors.clone() {
            self.apply_terminal_colors(&colors);
        }
    }

    fn settings_enter_theme(&mut self, cursor: usize) {
        if cursor < THEME_FOLLOW_ROWS {
            self.adjust_theme_follow(cursor, 1);
            return;
        }
        let index = cursor
            .saturating_sub(THEME_FOLLOW_ROWS)
            .min(self.theme_registry.entries().len().saturating_sub(1));
        if let Some((id, removable)) = self.theme_registry.entries().get(index).map(|entry| {
            (
                entry.id.clone(),
                matches!(
                    entry.source,
                    crate::theme::registry::ThemeSource::Local { .. }
                ),
            )
        }) {
            if removable {
                self.request_theme_uninstall(&id);
            } else {
                self.apply_theme(&id);
            }
        }
    }

    // ── apply helpers (mutate config, apply live, persist) ───────────────────

    /// Remove one installed theme from Settings without blocking the app loop on
    /// directory scans or filesystem writes. If it is active, first move to the
    /// bundled default so the install layer's active-theme guard remains intact.
    fn request_theme_uninstall(&mut self, id: &str) {
        if self.pending_theme_uninstalls.contains_key(id) {
            return;
        }
        let removable = self.theme_registry.get(id).is_some_and(|entry| {
            matches!(
                &entry.source,
                crate::theme::registry::ThemeSource::Local { .. }
            )
        });
        if !removable {
            self.show_toast(self.catalog.settings.theme_bundled.replace("{id}", id));
            return;
        }

        let previous_theme = self.config.theme.clone();
        let restore = if theme::canonical(&previous_theme) == id {
            self.apply_theme(theme::THEMES[0]);
            Some((previous_theme, self.theme_selection_revision))
        } else {
            None
        };

        // Retire the rendered action immediately and record the in-flight worker
        // so subsequent repaints cannot recreate an actionable remove hitbox.
        self.settings_theme_remove_rects
            .retain(|(theme_id, _)| theme_id != id);
        self.pending_theme_uninstalls
            .insert(id.to_string(), restore);
        self.show_toast(self.catalog.settings.theme_removing.replace("{id}", id));
        self.deferred_theme_uninstalls.push(id.to_string());
        self.flush_theme_uninstalls(true);
    }

    /// Saving and removing use separate workers. Do not let removal observe the
    /// previous active theme on disk while the fallback save is still in flight.
    pub(super) fn flush_theme_uninstalls(&mut self, saved: bool) -> bool {
        if saved && self.config_save_pending() {
            return false;
        }
        let changed = !self.deferred_theme_uninstalls.is_empty();
        for id in std::mem::take(&mut self.deferred_theme_uninstalls) {
            if !saved {
                self.finish_theme_uninstall(
                    id,
                    Err("settings save failed; theme was not removed".into()),
                );
            } else if theme::canonical(&self.config.theme) == id {
                self.finish_theme_uninstall(
                    id,
                    Err("theme is active again; removal cancelled".into()),
                );
            } else {
                self.start_theme_uninstall(id);
            }
        }
        changed
    }

    fn start_theme_uninstall(&self, id: String) {
        let tx = self.app_tx.clone();
        std::thread::spawn(move || {
            let result = crate::theme::install::uninstall(&id)
                .map(|_| crate::theme::ThemeRegistry::load())
                .map_err(|error| format!("{error:#}"));
            let _ = tx.send(crate::event::AppEvent::ThemeUninstalled { id, result });
        });
    }

    /// Apply the completed worker result on the single-writer app loop.
    pub(crate) fn finish_theme_uninstall(
        &mut self,
        id: String,
        result: Result<crate::theme::ThemeRegistry, String>,
    ) {
        let restore = self.pending_theme_uninstalls.remove(&id).flatten();
        match result {
            Ok(registry) => {
                self.replace_theme_registry(registry);
                self.settings_theme_remove_rects
                    .retain(|(theme_id, _)| theme_id != &id);
                self.clamp_settings_cursor();
                self.show_toast(self.catalog.settings.theme_removed.replace("{id}", &id));
            }
            Err(error) => {
                if let Some((previous_theme, fallback_revision)) = restore {
                    if self.theme_selection_revision == fallback_revision {
                        self.apply_theme(&previous_theme);
                    }
                }
                self.show_toast(
                    self.catalog
                        .settings
                        .theme_remove_failed
                        .replace("{id}", &id)
                        .replace("{error}", &error),
                );
            }
        }
    }

    pub(crate) fn theme_uninstall_pending(&self, id: &str) -> bool {
        self.pending_theme_uninstalls.contains_key(id)
    }

    pub(crate) fn apply_theme(&mut self, name: &str) {
        let Some(selected) = self.theme_registry.theme(name) else {
            return;
        };
        self.config.theme = theme::canonical(name).to_string();
        self.theme_selection_revision = self.theme_selection_revision.wrapping_add(1);
        let theme_id = self.config.theme.clone();
        self.set_effective_theme(&theme_id, selected);
        self.changelog_rows = None;
        self.persist_config_patch(&serde_json::json!({"theme": theme_id}));
    }

    /// Swap the server's in-memory registry after an off-loop scan. A missing
    /// configured theme falls back visually without erasing its stored ID, so
    /// restoring the file and reloading brings the selection back. Host colors
    /// already known recompute the effective theme immediately; the saved
    /// manual theme is not replaced.
    pub(crate) fn replace_theme_registry(&mut self, registry: crate::theme::ThemeRegistry) -> bool {
        let selected_exists = registry.get(&self.config.theme).is_some();
        self.theme_registry = registry;
        if let Some(colors) = self.host_terminal_colors.clone() {
            self.reapply_reloaded_host_theme(&colors);
        } else if self.config.theme != "terminal" {
            self.install_reloaded_configured_theme();
        }
        self.clamp_settings_cursor();
        self.changelog_rows = None;
        selected_exists
    }

    /// Reload-only resolution. A normal host-color update still leaves a missing
    /// follow target untouched; losing that target from the registry must not.
    fn reapply_reloaded_host_theme(
        &mut self,
        colors: &crate::terminal::theme_probe::TerminalColors,
    ) {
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
            if self.theme_registry.theme(name).is_some() {
                self.apply_terminal_colors(colors);
                return;
            }
        }
        self.followed_theme = None;
        self.install_reloaded_configured_theme();
    }

    /// Install the saved theme from the registry just loaded, or the visual
    /// default when its file is gone. The stored theme ID is left unchanged.
    fn install_reloaded_configured_theme(&mut self) {
        let theme_id = self.config.theme.clone();
        let theme = if theme_id == "terminal" {
            Theme::terminal_native()
        } else {
            self.theme_registry.theme_or_default(&theme_id)
        };
        self.set_effective_theme(&theme_id, theme);
    }

    /// Swap the UI language live + persist (docs/21) — mirrors `apply_theme`.
    fn apply_language(&mut self, code: &str) {
        self.config.language = code.to_string();
        self.catalog = crate::i18n::by_code(code);
        crate::terminal::kitty_graphics::set_hidden_image_marker(self.catalog.image_hidden);
        self.persist_config_patch(&serde_json::json!({"language": code}));
    }

    /// Layout tab ‹ ›/click on a row's control (docs/29). Width sliders step by
    /// `delta`; toggles flip; a `Dock` row's `[Left]`/`[Right]` buttons (which map
    /// to `delta < 0` / `delta > 0`) place the dock on that side.
    fn adjust_layout(&mut self, cursor: usize, delta: i32) {
        let Some(row) = self.layout_rows().get(cursor).cloned() else {
            return;
        };
        match row {
            LayoutRow::SidebarWidth => {
                let w = (self.sidebars.left.width as i32 + 2 * delta)
                    .clamp(SIDEBAR_WIDTH_MIN as i32, SIDEBAR_WIDTH_MAX as i32)
                    as u16;
                self.set_side_width(Side::Left, w);
            }
            LayoutRow::RightWidth => {
                let w = (self.sidebars.right.width as i32 + 2 * delta)
                    .clamp(SIDEBAR_WIDTH_MIN as i32, SIDEBAR_WIDTH_MAX as i32)
                    as u16;
                self.set_side_width(Side::Right, w);
            }
            LayoutRow::ColGap => {
                self.config.layout.col_gap ^= 1;
                self.apply_gaps();
            }
            LayoutRow::RowGap => {
                self.config.layout.row_gap ^= 1;
                self.apply_gaps();
            }
            LayoutRow::Scrollback => {
                let step = config::SCROLLBACK_BYTES_STEP as i64;
                let next = (self.config.scrollback_bytes() as i64 + step * delta as i64).clamp(
                    config::SCROLLBACK_BYTES_MIN as i64,
                    config::SCROLLBACK_BYTES_MAX as i64,
                ) as usize;
                self.config.layout.scrollback_bytes = Some(next);
                self.apply_history_budget();
                self.persist_config();
            }
            LayoutRow::MobileWidth => {
                let current = self.config.layout.mobile_width;
                self.config.layout.mobile_width = match (current, delta.cmp(&0)) {
                    (0, std::cmp::Ordering::Greater) => 24,
                    (0, _) => 0,
                    (24, std::cmp::Ordering::Less) => 0,
                    _ => (current as i32 + 4 * delta).clamp(24, 200) as u16,
                };
                self.persist_config();
            }
            LayoutRow::PaneTitles => {
                self.config.layout.show_titles = !self.config.layout.show_titles;
                self.persist_config();
            }
            LayoutRow::PaneTitlePath => {
                self.config.layout.pane_title_path = !self.config.layout.pane_title_path;
                self.persist_config();
            }
            LayoutRow::ResumeWs => {
                self.config.layout.resume_in_new_workspace =
                    !self.config.layout.resume_in_new_workspace;
                self.persist_config();
            }
            LayoutRow::DiffLayout => {
                self.config.layout.diff_layout = if delta < 0 {
                    match self.config.layout.diff_layout {
                        crate::diff::DiffLayoutPreference::Auto => {
                            crate::diff::DiffLayoutPreference::Stack
                        }
                        crate::diff::DiffLayoutPreference::Split => {
                            crate::diff::DiffLayoutPreference::Auto
                        }
                        crate::diff::DiffLayoutPreference::Stack => {
                            crate::diff::DiffLayoutPreference::Split
                        }
                    }
                } else {
                    self.config.layout.diff_layout.cycle()
                };
                self.persist_config();
            }
            LayoutRow::DiffWrap => {
                self.config.layout.diff_wrap = !self.config.layout.diff_wrap;
                self.persist_config();
            }
            LayoutRow::DiffContext => {
                self.config.layout.diff_context_lines =
                    (self.config.layout.diff_context_lines as i32 + delta)
                        .clamp(0, i32::from(crate::diff::MAX_CONTEXT_LINES))
                        as u16;
                self.persist_config();
            }
            LayoutRow::DiffLineNumbers => {
                self.config.layout.diff_show_line_numbers =
                    !self.config.layout.diff_show_line_numbers;
                self.persist_config();
            }
            LayoutRow::DiffMarkers => {
                self.config.layout.diff_marker_style = if delta < 0 {
                    self.config.layout.diff_marker_style.reverse()
                } else {
                    self.config.layout.diff_marker_style.cycle()
                };
                self.persist_config();
            }
            LayoutRow::DiffColors => {
                self.config.layout.diff_color_mode = self.config.layout.diff_color_mode.cycle();
                self.persist_config();
            }
            LayoutRow::DiffProvider => {
                use crate::diff::model::DiffProvider;
                self.config.layout.diff_provider = match self.config.layout.diff_provider {
                    DiffProvider::Git => DiffProvider::Difftastic,
                    DiffProvider::Difftastic => DiffProvider::Git,
                };
                self.persist_config();
                let ids: Vec<_> = self
                    .views
                    .iter()
                    .filter_map(|(id, view)| matches!(view, ViewKind::Diff(_)).then_some(*id))
                    .collect();
                for id in ids {
                    self.schedule_diff_read(id);
                }
            }
            LayoutRow::DiffLiveRefresh => {
                self.config.layout.diff_live_refresh = !self.config.layout.diff_live_refresh;
                self.persist_config();
            }
            #[cfg(windows)]
            LayoutRow::Shell => self.cycle_shell(delta),
            LayoutRow::LeftVisible => {
                self.sidebars.left.visible = !self.sidebars.left.visible;
                self.save_sidebars();
            }
            LayoutRow::RightVisible => {
                self.sidebars.right.visible = !self.sidebars.right.visible;
                self.save_sidebars();
            }
            LayoutRow::Dock(kind) => {
                // Buttons encode the target as `delta`: -1 = Left, +1 = Right,
                // +2 = Off (unmount). `←`/`→` keys (∓1) place left/right.
                if delta <= -1 {
                    self.move_dock(&kind, Side::Left);
                } else if delta == 1 {
                    self.move_dock(&kind, Side::Right);
                } else {
                    self.unmount_dock(&kind);
                }
            }
            LayoutRow::Bar(key) => {
                let region = if delta < 0 {
                    Some(crate::bar::BarRegion::TopRight)
                } else if delta == 1 {
                    Some(crate::bar::BarRegion::BottomRight)
                } else {
                    None
                };
                self.config.bars.place(&key, region);
                self.bar.clear_geometry();
                self.persist_config();
                if let Some(next) = self
                    .layout_rows()
                    .iter()
                    .position(|row| matches!(row, LayoutRow::Bar(candidate) if candidate == &key))
                {
                    if let Some(settings) = self.settings.as_mut() {
                        settings.cursor = next;
                    }
                }
            }
        }
    }

    /// Enter/click on a Layout row: bump a slider, flip a toggle, or (for a dock)
    /// cycle Left → Right → Off → Left.
    fn activate_layout(&mut self, cursor: usize) {
        match self.layout_rows().get(cursor).cloned() {
            // Cycle Left → Right → Off → Left, but **skip a full side** so the
            // cycle always makes progress (never stuck because the next side is at
            // the cap). Skipping is silent here — the explicit `[Left]/[Right]`
            // buttons still toast when you place directly onto a full side.
            Some(LayoutRow::Dock(kind)) => match self.sidebars.side_of(&kind) {
                Some(Side::Left) => {
                    if self.sidebars.has_room(Side::Right) {
                        self.move_dock(&kind, Side::Right);
                    } else {
                        self.unmount_dock(&kind);
                    }
                }
                Some(Side::Right) => self.unmount_dock(&kind),
                None => {
                    if self.sidebars.has_room(Side::Left) {
                        self.move_dock(&kind, Side::Left);
                    } else if self.sidebars.has_room(Side::Right) {
                        self.move_dock(&kind, Side::Right);
                    }
                    // Both full: the dock can't be placed, so cycling leaves it off.
                }
            },
            Some(LayoutRow::Bar(key)) => {
                let fallback = self
                    .bar
                    .declaration(&key)
                    .map(|declaration| declaration.region)
                    .unwrap_or(crate::bar::BarRegion::BottomRight);
                let next = match self.config.bars.region_for(&key, fallback) {
                    Some(crate::bar::BarRegion::TopRight) => {
                        Some(crate::bar::BarRegion::BottomRight)
                    }
                    Some(crate::bar::BarRegion::BottomRight) => None,
                    None => Some(crate::bar::BarRegion::TopRight),
                };
                self.config.bars.place(&key, next);
                self.bar.clear_geometry();
                self.persist_config();
                if let Some(cursor) = self
                    .layout_rows()
                    .iter()
                    .position(|row| matches!(row, LayoutRow::Bar(candidate) if candidate == &key))
                {
                    if let Some(settings) = self.settings.as_mut() {
                        settings.cursor = cursor;
                    }
                }
            }
            _ => self.adjust_layout(cursor, 1),
        }
    }

    /// Cycle the default file-open action (docs/38): read-only → each detected
    /// editor → back. The order matches the `‹ ›` slider in Settings → Layout.
    fn cycle_file_open(&mut self, delta: i32) {
        let mut opts: Vec<String> = vec![config::FILE_OPEN_READONLY.to_string()];
        opts.extend(self.editors.iter().map(|(cmd, _)| cmd.clone()));
        let n = opts.len() as i32;
        if n == 0 {
            return;
        }
        let cur = opts
            .iter()
            .position(|o| *o == self.config.layout.file_open)
            .unwrap_or(0) as i32;
        let next = (((cur + delta) % n + n) % n) as usize;
        self.config.layout.file_open = opts[next].clone();
        self.persist_config();
    }

    /// Cycle what a plain FILES click does (docs/38): preview ⇄ open in tab.
    /// Deliberately independent of `cycle_file_open`: this picks *where* a file
    /// lands, that one picks *which viewer* opens it, and only "open in tab"
    /// ever consults the viewer choice.
    fn cycle_file_click(&mut self, delta: i32) {
        let opts = [config::FILE_CLICK_PREVIEW, config::FILE_CLICK_TAB];
        let n = opts.len() as i32;
        let cur = opts
            .iter()
            .position(|o| *o == self.config.layout.file_click)
            .unwrap_or(0) as i32;
        let next = (((cur + delta) % n + n) % n) as usize;
        self.config.layout.file_click = opts[next].to_string();
        self.persist_config();
    }

    /// The current click-behavior choice as a display string. An unrecognized
    /// stored value reads as the default, exactly as `file_click_target` treats it.
    pub fn file_click_label(&self) -> String {
        if self.config.layout.file_click.trim() == config::FILE_CLICK_TAB {
            self.catalog.settings.click_tab.to_string()
        } else {
            self.catalog.settings.click_preview.to_string()
        }
    }

    /// Cycle the Shift/Alt+Enter sequence through [`config::SHIFT_ENTER_CHOICES`].
    fn cycle_shift_enter(&mut self, delta: i32) {
        let opts = config::SHIFT_ENTER_CHOICES;
        let n = opts.len() as i32;
        let cur = opts
            .iter()
            .position(|(k, _, _)| *k == self.config.layout.shift_enter)
            .unwrap_or(0) as i32;
        let next = (((cur + delta) % n + n) % n) as usize;
        self.config.layout.shift_enter = opts[next].0.to_string();
        self.persist_config();
    }

    /// The current Shift+Enter choice's display label (the raw keyword if unknown).
    pub fn shift_enter_label(&self) -> String {
        config::SHIFT_ENTER_CHOICES
            .iter()
            .find(|(k, _, _)| *k == self.config.layout.shift_enter)
            .map(|(key, label, _)| match *key {
                "esc-cr" => format!("ESC CR ({})", self.catalog.settings.shift_default),
                "lf" => format!("LF ({})", self.catalog.settings.shift_newline),
                _ => label.to_string(),
            })
            .unwrap_or_else(|| self.config.layout.shift_enter.clone())
    }

    /// The current file-open choice as a display string: `read-only`, an editor's
    /// label, or the raw command if a configured editor is no longer installed.
    pub fn file_open_label(&self) -> String {
        let choice = &self.config.layout.file_open;
        if choice == config::FILE_OPEN_READONLY {
            return self.catalog.settings.read_only.to_string();
        }
        self.editors
            .iter()
            .find(|(cmd, _)| cmd == choice)
            .map(|(_, label)| label.clone())
            .unwrap_or_else(|| choice.clone())
    }

    /// Cycle the configured shell (applies to newly opened panes). Windows-only.
    #[cfg(windows)]
    fn cycle_shell(&mut self, delta: i32) {
        let choices = crate::platform::shell_choices();
        let n = choices.len() as i32;
        let cur = choices
            .iter()
            .position(|(k, _)| *k == self.config.shell)
            .unwrap_or(0) as i32;
        let next = (((cur + delta) % n + n) % n) as usize;
        self.config.shell = choices[next].0.to_string();
        self.persist_config();
    }

    fn apply_gaps(&mut self) {
        crate::layout::set_gaps(self.config.layout.col_gap, self.config.layout.row_gap);
        self.persist_config();
    }

    /// Push the retained-history budget to every live pane. Alacritty's
    /// `Grid::update_history` drops excess rows when its conservative capacity
    /// falls, so lowering this frees memory now rather than only for new panes.
    fn apply_history_budget(&mut self) {
        let bytes = self.config.scrollback_bytes();
        for pane in self.panes.values() {
            pane.set_history_budget(bytes);
        }
    }

    /// General tab ‹ ›/Enter/click on a row: step the file-open choice, flip a
    /// sound toggle, or ring the test chime.
    fn adjust_general(&mut self, cursor: usize, delta: i32) {
        match self.general_rows().get(cursor).copied() {
            Some(GeneralRow::FileOpen) => self.cycle_file_open(delta),
            Some(GeneralRow::FileClick) => self.cycle_file_click(delta),
            // Flips config *and* the live tree (docs/38), so it applies at once.
            Some(GeneralRow::FilesShowHidden) => self.toggle_files_hidden(),
            Some(GeneralRow::ShiftEnter) => self.cycle_shift_enter(delta),
            Some(GeneralRow::CommanderWorking) => {
                self.config.commander_working_policy = match self.config.commander_working_policy {
                    crate::config::CommanderWorkingPolicy::Ask => {
                        crate::config::CommanderWorkingPolicy::AutoSend
                    }
                    crate::config::CommanderWorkingPolicy::AutoSend => {
                        crate::config::CommanderWorkingPolicy::Ask
                    }
                };
                self.persist_config();
            }
            Some(GeneralRow::CheckUpdates) => {
                self.config.check_updates = !self.config.check_updates;
                self.persist_config();
            }
            Some(GeneralRow::ResumeFlags) => {
                self.config.resume_launch_flags = !self.config.resume_launch_flags;
                self.persist_config();
            }
            Some(GeneralRow::NewPaneToWorkspaceRoot) => {
                self.config.layout.new_pane_to_workspace_root =
                    !self.config.layout.new_pane_to_workspace_root;
                self.persist_config();
            }
            Some(GeneralRow::FocusFollowsMouse) => {
                self.config.layout.focus_follows_mouse = !self.config.layout.focus_follows_mouse;
                self.persist_config();
            }
            Some(GeneralRow::KittyGraphics) => {
                self.config.kitty_graphics = !self.config.kitty_graphics;
                self.refresh_host_draw();
                self.persist_config();
            }
            Some(GeneralRow::AgentTitle) => {
                self.config.layout.agent_title = !self.config.layout.agent_title;
                self.persist_config();
            }
            Some(GeneralRow::SoundStyle) => self.cycle_sound_style(delta),
            Some(GeneralRow::SoundDone) => {
                self.config.notifications.sound_on_done = !self.config.notifications.sound_on_done;
                self.persist_config();
            }
            Some(GeneralRow::SoundBlocked) => {
                self.config.notifications.sound_on_blocked =
                    !self.config.notifications.sound_on_blocked;
                self.persist_config();
            }
            // Test rows fire on Enter/click only (see `settings_activate`) —
            // arrows must not ring them, or holding ‹ › would spam cues.
            Some(GeneralRow::TestDoneSound | GeneralRow::TestBlockedSound) => {}
            None => {}
        }
    }

    fn cycle_sound_style(&mut self, delta: i32) {
        let current = crate::sound::SoundStyle::from_config(&self.config.notifications.sound_style);
        let index = crate::sound::STYLES
            .iter()
            .position(|style| *style == current)
            .unwrap_or(0) as i32;
        let count = crate::sound::STYLES.len() as i32;
        let next = ((index + delta) % count + count) % count;
        self.config.notifications.sound_style = crate::sound::STYLES[next as usize].key().into();
        self.persist_config();
    }

    pub fn sound_style_label(&self) -> &'static str {
        crate::sound::SoundStyle::from_config(&self.config.notifications.sound_style).label()
    }

    /// Play one cue so the user can hear the selected style before enabling it.
    /// Manual tests bypass both event toggles.
    fn test_sound(&mut self, cue: crate::sound::SoundCue) {
        self.queue_sound(cue);
    }

    /// Queue one sound without allowing a completion cue to hide a more urgent
    /// blocked cue that arrived in the same event-loop interval.
    pub(crate) fn queue_sound(&mut self, cue: crate::sound::SoundCue) {
        if self.pending_sound.is_some_and(|signal| {
            signal.cue == crate::sound::SoundCue::Blocked && cue == crate::sound::SoundCue::Done
        }) {
            return;
        }
        self.pending_sound = Some(crate::sound::SoundSignal {
            cue,
            style: crate::sound::SoundStyle::from_config(&self.config.notifications.sound_style),
        });
    }

    /// Toggle an agent's integration hook: install if absent, uninstall if present.
    /// Uninstall removes only luvus's hook — never the agent itself.
    fn install_integration(&mut self, cursor: usize) {
        if let Some(agent) = crate::integration::agent_at(cursor) {
            if crate::integration::is_installed(agent) {
                let _ = crate::integration::uninstall(agent);
            } else {
                let _ = crate::integration::install(agent);
            }
        }
    }
}

fn lang_cursor(code: &str) -> usize {
    crate::i18n::LANGS
        .iter()
        .position(|c| *c == code)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
