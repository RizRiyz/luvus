use super::*;

impl App {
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

    pub(super) fn install_host_colors(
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
    pub(super) fn apply_host_ui(
        &mut self,
        colors: &crate::terminal::theme_probe::TerminalColors,
    ) -> bool {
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

    pub(super) fn install_configured_theme(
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
}
