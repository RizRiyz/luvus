use super::*;
use crate::event::AppEvent;
use ratatui::crossterm::event::KeyEventKind;

fn phase(code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) -> AppEvent {
    AppEvent::Key(KeyEvent::new_with_kind(code, modifiers, kind))
}

fn terminal_theme_has_rgb(theme: &Theme) -> bool {
    [
        theme.crust,
        theme.mantle,
        theme.base,
        theme.surface0,
        theme.surface1,
        theme.overlay0,
        theme.overlay1,
        theme.subtext0,
        theme.subtext1,
        theme.text,
        theme.accent,
        theme.sel_bg,
        theme.border,
        theme.border_focus,
        theme.green,
        theme.mint,
        theme.amber,
        theme.coral,
    ]
    .into_iter()
    .any(|color| matches!(color, ratatui::style::Color::Rgb(_, _, _)))
}

fn host_colors(bg: [u8; 3]) -> crate::terminal::theme_probe::TerminalColors {
    crate::terminal::theme_probe::TerminalColors {
        fg: [0xee, 0xee, 0xee],
        bg,
        palette: [[0; 3]; 16],
        palette_mask: 1,
    }
}

#[test]
fn host_colors_follow_panes_without_replacing_a_manual_theme() {
    let _env = crate::persist::test_env("theme-follow-manual");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.apply_theme("noir");
    let dark = host_colors([0x11, 0x11, 0x11]);
    assert!(app.apply_terminal_colors(&dark));
    assert_eq!(app.config.theme, "noir");
    assert_eq!(app.pane_appearance.background, dark.bg);
    assert_eq!(app.pane_appearance.host.unwrap().palette_mask, 1);

    app.config.theme_follow.auto_switch = true;
    app.config.theme_follow.dark = "noir".into();
    app.config.theme_follow.light = "missing-theme".into();
    let light = host_colors([0xf8, 0xf8, 0xf8]);
    assert!(app.apply_terminal_colors(&light));
    assert_eq!(
        app.config.theme, "noir",
        "an unknown follow target stays put"
    );

    app.config.theme_follow.light = "catppuccin-latte".into();
    assert!(app.apply_terminal_colors(&light));
    assert_eq!(app.effective_theme_id(), "catppuccin-latte");
    assert_eq!(app.config.theme, "noir", "following is runtime-only");
    assert_eq!(app.pane_appearance.background, light.bg);
    app.save_sidebars();
    app.flush_config_for_test(&rx);
    assert_eq!(
        crate::config::load().theme,
        "noir",
        "automatic following must not replace the saved manual theme"
    );
}

#[test]
fn an_empty_follow_target_does_not_freeze_terminal_derivation() {
    let _env = crate::persist::test_env("theme-follow-empty-target");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.downsample = false;
    app.apply_theme("terminal");
    app.config.theme_follow.auto_switch = true;
    app.config.theme_follow.dark.clear();
    let dark = host_colors([0x11, 0x11, 0x11]);
    assert!(app.apply_terminal_colors(&dark));
    assert_eq!(app.config.theme, "terminal");
    assert_eq!(app.theme, Theme::terminal_native());
    assert!(!terminal_theme_has_rgb(&app.theme));
    assert_eq!(app.pane_appearance.background, dark.bg);
}

#[test]
fn followed_theme_reports_match_the_installed_theme() {
    let _env = crate::persist::test_env("theme-follow-reported-id");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.downsample = false;
    app.apply_theme("noir");
    app.config.theme_follow.auto_switch = true;
    app.config.theme_follow.dark = "noir".into();
    app.config.theme_follow.light = "catppuccin-latte".into();
    let light = host_colors([0xf8, 0xf8, 0xf8]);
    assert!(app.apply_terminal_colors(&light));
    assert_eq!(app.config.theme, "noir");
    assert_eq!(app.effective_theme_id(), "catppuccin-latte");
    assert_eq!(
        app.theme,
        app.theme_registry.theme("catppuccin-latte").unwrap()
    );

    app.apply_theme("noir");
    assert_eq!(app.config.theme, "noir");
    assert_eq!(app.effective_theme_id(), "noir");
    assert_eq!(app.theme, app.theme_registry.theme("noir").unwrap());
    assert!(
        app.theme_registry.list_json(app.effective_theme_id())["themes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|theme| theme["id"] == "noir" && theme["active"] == true)
    );

    assert!(app.apply_terminal_colors(&light));
    assert_eq!(app.effective_theme_id(), "catppuccin-latte");
    app.config.theme_follow.auto_switch = false;
    assert!(app.apply_terminal_colors(&light));
    assert_eq!(
        app.config.theme, "noir",
        "following stays out of the saved theme"
    );
    assert_eq!(app.effective_theme_id(), "noir");
    assert_eq!(app.theme, app.theme_registry.theme("noir").unwrap());
}

#[test]
fn theme_reload_recomputes_follow_without_replacing_the_manual_theme() {
    let _env = crate::persist::test_env("theme-reload-follow");
    let source = crate::persist::ensure_config_dir().join("reload-follow.toml");
    let body = |accent: &str| {
        format!(
            r##"schema = 1
id = "reload-follow"
display_name = "Reload Follow"
description = ""
author = ""
version = "1.0.0"
requires_luvus = ">=0.11.0"
appearance = "dark"
extends = "noir"

[colors]
accent = "{accent}"
"##
        )
    };
    std::fs::write(&source, body("#112233")).unwrap();
    crate::theme::install::install(source.to_str().unwrap(), true).unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.downsample = false;
    app.apply_theme("noir");
    app.config.theme_follow.auto_switch = true;
    app.config.theme_follow.dark = "reload-follow".into();
    app.config.theme_follow.light = "catppuccin-latte".into();
    let dark = host_colors([0x11, 0x11, 0x11]);
    assert!(app.apply_terminal_colors(&dark));
    assert_eq!(app.effective_theme_id(), "reload-follow");
    assert_eq!(app.config.theme, "noir");
    assert!(
        !app.apply_terminal_colors(&dark),
        "identical host colors do not refresh"
    );

    let installed = app
        .theme_registry
        .get("reload-follow")
        .and_then(|entry| match &entry.source {
            crate::theme::registry::ThemeSource::Local { path, .. } => Some(path.clone()),
            _ => None,
        })
        .expect("the installed theme path");
    std::fs::write(&installed, body("#445566")).unwrap();
    assert!(app.replace_theme_registry(crate::theme::ThemeRegistry::load()));
    assert_eq!(app.config.theme, "noir", "reload keeps the manual theme");
    assert_eq!(app.effective_theme_id(), "reload-follow");
    assert_eq!(
        app.theme.accent,
        ratatui::style::Color::Rgb(0x44, 0x55, 0x66),
        "reload applies the new registry immediately"
    );
    assert!(
        !app.apply_terminal_colors(&dark),
        "the recomputed theme does not refresh again for the same colors"
    );

    let followed = app.theme.clone();
    app.config.theme_follow.light = "missing-theme".into();
    let light = host_colors([0xf8, 0xf8, 0xf8]);
    app.apply_terminal_colors(&light);
    assert_eq!(
        app.effective_theme_id(),
        "reload-follow",
        "a normal host update keeps the current target when the new name is missing"
    );
    assert_eq!(app.theme, followed);
    assert_eq!(app.config.theme, "noir");
    app.config.theme_follow.light = "catppuccin-latte".into();
    assert!(app.apply_terminal_colors(&dark));
    assert_eq!(app.effective_theme_id(), "reload-follow");

    app.config.theme_follow.auto_switch = false;
    assert!(app.apply_terminal_colors(&dark));
    assert_eq!(app.config.theme, "noir");
    assert_eq!(app.effective_theme_id(), "noir");
    assert_eq!(app.theme, app.theme_registry.theme("noir").unwrap());

    app.config.theme_follow.auto_switch = true;
    app.config.theme_follow.light = "missing-theme".into();
    let light = host_colors([0xf8, 0xf8, 0xf8]);
    app.apply_terminal_colors(&light);
    assert_eq!(app.config.theme, "noir");
    assert_ne!(app.effective_theme_id(), "missing-theme");
    assert_eq!(app.theme, app.theme_registry.theme("noir").unwrap());
}

#[test]
fn theme_reload_falls_back_when_the_effective_file_was_removed() {
    let _env = crate::persist::test_env("theme-reload-deleted-file");
    let source = crate::persist::ensure_config_dir().join("reload-follow.toml");
    let body = |accent: &str| {
        format!(
            r##"schema = 1
id = "reload-follow"
display_name = "Reload Follow"
description = ""
author = ""
version = "1.0.0"
requires_luvus = ">=0.11.0"
appearance = "dark"
extends = "noir"

[colors]
accent = "{accent}"
"##
        )
    };
    std::fs::write(&source, body("#112233")).unwrap();
    let installed = crate::theme::install::install(source.to_str().unwrap(), true).unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.downsample = false;
    app.apply_theme("noir");
    app.config.theme_follow.auto_switch = true;
    app.config.theme_follow.dark = "reload-follow".into();
    app.config.theme_follow.light = "catppuccin-latte".into();
    let dark = host_colors([0x11, 0x11, 0x11]);
    assert!(app.apply_terminal_colors(&dark));
    assert_eq!(app.effective_theme_id(), "reload-follow");
    assert_eq!(
        app.theme.accent,
        ratatui::style::Color::Rgb(0x11, 0x22, 0x33)
    );

    std::fs::remove_file(&installed.path).unwrap();
    app.apply_terminal_colors(&dark);
    assert_eq!(
        app.effective_theme_id(),
        "reload-follow",
        "a host update before reload still uses the cached registry"
    );
    assert!(app.replace_theme_registry(crate::theme::ThemeRegistry::load()));
    assert_eq!(app.config.theme, "noir", "the saved manual id stays");
    assert_eq!(app.config.theme_follow.dark, "reload-follow");
    assert_eq!(app.effective_theme_id(), "noir");
    assert_eq!(app.theme, app.theme_registry.theme("noir").unwrap());

    std::fs::write(&installed.path, body("#112233")).unwrap();
    assert!(app.replace_theme_registry(crate::theme::ThemeRegistry::load()));
    assert_eq!(app.config.theme, "noir");
    assert_eq!(app.effective_theme_id(), "reload-follow");
    assert_eq!(
        app.theme.accent,
        ratatui::style::Color::Rgb(0x11, 0x22, 0x33),
        "restoring the file and reloading follows it again"
    );

    let manual = crate::persist::ensure_config_dir().join("reload-manual.toml");
    let manual_body = |accent: &str| {
        format!(
            r##"schema = 1
id = "reload-manual"
display_name = "Reload Manual"
description = ""
author = ""
version = "1.0.0"
requires_luvus = ">=0.11.0"
appearance = "dark"
extends = "noir"

[colors]
accent = "{accent}"
"##
        )
    };
    std::fs::write(&manual, manual_body("#778899")).unwrap();
    let installed_manual = crate::theme::install::install(manual.to_str().unwrap(), true).unwrap();
    app.replace_theme_registry(crate::theme::ThemeRegistry::load());
    app.config.theme_follow.auto_switch = false;
    app.apply_theme("reload-manual");
    assert!(
        !app.apply_terminal_colors(&dark),
        "identical cached host colors do not refresh the manual theme"
    );
    assert_eq!(app.pane_appearance.background, dark.bg);
    assert_eq!(app.effective_theme_id(), "reload-manual");
    assert_eq!(
        app.theme.accent,
        ratatui::style::Color::Rgb(0x77, 0x88, 0x99)
    );

    std::fs::remove_file(&installed_manual.path).unwrap();
    assert!(!app.replace_theme_registry(crate::theme::ThemeRegistry::load()));
    assert_eq!(
        app.config.theme, "reload-manual",
        "deleting the manual file does not erase its saved id"
    );
    assert!(!app.config.theme_follow.auto_switch);
    assert_eq!(app.effective_theme_id(), "reload-manual");
    assert_eq!(app.theme, Theme::quattro_rally());

    std::fs::write(&installed_manual.path, manual_body("#778899")).unwrap();
    assert!(app.replace_theme_registry(crate::theme::ThemeRegistry::load()));
    assert_eq!(app.config.theme, "reload-manual");
    assert_eq!(app.effective_theme_id(), "reload-manual");
    assert_eq!(
        app.theme.accent,
        ratatui::style::Color::Rgb(0x77, 0x88, 0x99),
        "restoring the manual file and reloading brings its colors back"
    );
}

#[test]
fn held_theme_arrows_do_not_repeat_follow_controls() {
    let _env = crate::persist::test_env("theme-follow-repeat");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_settings();
    app.settings_set_tab(SettingsTab::Theme);
    if let Some(ui) = app.settings.as_mut() {
        ui.cursor = 0;
    }
    app.handle_event(phase(
        KeyCode::Right,
        KeyModifiers::NONE,
        KeyEventKind::Press,
    ));
    assert!(app.config.theme_follow.auto_switch);
    app.handle_event(phase(
        KeyCode::Right,
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    assert!(
        app.config.theme_follow.auto_switch,
        "holding the arrow must not toggle following again"
    );
}

#[test]
fn terminal_reselection_and_host_refresh_rederive_without_changing_manual_themes() {
    let _env = crate::persist::test_env("terminal-reselection-derived");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.downsample = false;
    assert!(!app.config.theme_follow.auto_switch);
    app.apply_theme("terminal");
    assert_eq!(app.theme, Theme::terminal_native());
    let dark = host_colors([26, 26, 46]);
    app.apply_terminal_colors(&dark);
    assert_eq!(app.theme, Theme::terminal_native());
    assert!(!terminal_theme_has_rgb(&app.theme));
    assert_eq!(app.pane_appearance.background, dark.bg);
    app.apply_theme("noir");
    let manual = app.theme.clone();
    let light = host_colors([248; 3]);
    app.apply_terminal_colors(&light);
    assert_eq!(app.theme, manual);
    app.apply_theme("terminal");
    assert_eq!(app.theme, Theme::terminal_native());
    assert!(!terminal_theme_has_rgb(&app.theme));
    assert_eq!(app.pane_appearance.background, light.bg);
    app.apply_terminal_colors(&dark);
    assert_eq!(
        app.theme,
        Theme::terminal_native(),
        "a later probe does not bake RGB into the Terminal UI"
    );
    assert_eq!(app.pane_appearance.background, dark.bg);
    assert!(
        !app.apply_terminal_colors(&dark),
        "identical replies do not refresh"
    );
    assert_eq!(
        app.pane_appearance.host.unwrap().palette_mask,
        dark.palette_mask
    );
}

#[test]
fn a_held_prefix_candidate_never_confirms_itself() {
    let _env = crate::persist::test_env("settings-prefix-repeat");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let original = app.config.prefix.clone();
    app.open_settings();
    if let Some(ui) = app.settings.as_mut() {
        ui.tab = SettingsTab::Keys;
        ui.cursor = KEYS_PREFIX_ROW;
        ui.capturing = true;
    }

    app.handle_event(phase(
        KeyCode::F(12),
        KeyModifiers::NONE,
        KeyEventKind::Press,
    ));
    assert_eq!(
        app.settings.as_ref().unwrap().prefix_candidate.as_deref(),
        Some("f12"),
        "the first Press only proposes the candidate"
    );
    app.handle_event(phase(
        KeyCode::F(12),
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    assert_eq!(app.config.prefix, original, "a held key cannot confirm it");
    assert!(app.settings.as_ref().unwrap().capturing);
}

#[test]
fn a_held_arrow_flips_a_layout_gap_once() {
    let _env = crate::persist::test_env("settings-gap-repeat");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_settings();
    let row = app
        .layout_rows()
        .iter()
        .position(|row| matches!(row, LayoutRow::ColGap))
        .expect("column gap row");
    if let Some(ui) = app.settings.as_mut() {
        ui.tab = SettingsTab::Layout;
        ui.cursor = row;
    }
    let before = app.config.layout.col_gap;

    app.handle_event(phase(
        KeyCode::Right,
        KeyModifiers::NONE,
        KeyEventKind::Press,
    ));
    let flipped = app.config.layout.col_gap;
    assert_ne!(flipped, before, "the Press toggles the gap");
    // One Repeat is enough: an XOR toggle flipped twice would hide the bug.
    app.handle_event(phase(
        KeyCode::Right,
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    assert_eq!(
        app.config.layout.col_gap, flipped,
        "a Repeat never flips it back"
    );
}

#[test]
fn prefix_capture_accepts_safe_non_ctrl_keys_and_exact_modifiers() {
    assert_eq!(
        App::prefix_spec_from_key(&KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE)),
        Some("f12".to_string())
    );
    assert_eq!(
        App::prefix_spec_from_key(&KeyEvent::new(
            KeyCode::Char('\\'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        )),
        Some("ctrl+alt+\\".to_string())
    );
    assert_eq!(
        App::prefix_spec_from_key(&KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE,)),
        None
    );
    assert_eq!(
        App::prefix_spec_from_key(&KeyEvent::new(
            KeyCode::Char('@'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )),
        Some("ctrl+space".to_string())
    );
    assert_eq!(
        App::prefix_spec_from_key(&KeyEvent::new(KeyCode::F(12), KeyModifiers::SUPER,)),
        None
    );
}

#[test]
fn prefix_capture_requires_the_same_chord_twice_before_persisting() {
    let _env = crate::persist::test_env("prefix-capture-confirm");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.open_settings();
    app.settings_set_tab(SettingsTab::Keys);
    app.settings_activate(KEYS_PREFIX_ROW);

    let f12 = KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE);
    app.handle_settings_key(f12);
    assert_eq!(app.config.prefix, "ctrl+space");
    assert!(app.settings.as_ref().is_some_and(|ui| ui.capturing));
    assert_eq!(
        app.settings
            .as_ref()
            .and_then(|ui| ui.prefix_candidate.as_deref()),
        Some("f12")
    );

    app.handle_settings_key(f12);
    assert_eq!(app.config.prefix, "f12");
    assert_eq!(app.prefix, keys::PrefixSpec::parse("f12").unwrap());
    assert!(app.settings.as_ref().is_some_and(|ui| !ui.capturing));
}

#[test]
fn sidebar_widths_are_grouped_in_the_docks_section() {
    let _env = crate::persist::test_env("sidebar-width-settings-order");
    let (tx, _rx) = std::sync::mpsc::channel();
    let app = crate::app::App::new(80, 24, tx).unwrap();
    let rows = app.layout_rows();
    let dock_start = app.dock_section_start();
    let left_visible = rows
        .iter()
        .position(|row| matches!(row, LayoutRow::LeftVisible))
        .unwrap();
    let right_visible = rows
        .iter()
        .position(|row| matches!(row, LayoutRow::RightVisible))
        .unwrap();
    let left_width = rows
        .iter()
        .position(|row| matches!(row, LayoutRow::SidebarWidth))
        .unwrap();
    let right_width = rows
        .iter()
        .position(|row| matches!(row, LayoutRow::RightWidth))
        .unwrap();

    assert_eq!(
        dock_start, left_visible,
        "Docks starts with sidebar controls"
    );
    assert_eq!(right_visible, left_visible + 1);
    assert_eq!(left_width, right_visible + 1);
    assert_eq!(right_width, left_width + 1);
}

#[test]
fn mobile_width_setting_can_disable_and_restore_automatic_layout() {
    let _env = crate::persist::test_env("mobile-width-settings");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let row = app
        .layout_rows()
        .iter()
        .position(|row| matches!(row, LayoutRow::MobileWidth))
        .expect("the mobile width row is present");

    app.config.layout.mobile_width = 24;
    app.adjust_layout(row, -1);
    assert_eq!(app.config.layout.mobile_width, 0);
    app.adjust_layout(row, 1);
    assert_eq!(app.config.layout.mobile_width, 24);
}

#[test]
fn bar_settings_rows_stay_stable_when_placement_changes() {
    let _env = crate::persist::test_env("bar-settings-stable");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let declaration = crate::bar::BarDeclaration {
        key: crate::bar::BarWidgetKey::new("example", "ci"),
        title: "CI status".into(),
        region: crate::bar::BarRegion::TopRight,
        priority: 50,
    };
    app.bar
        .declarations
        .insert(declaration.key.canonical(), declaration);
    let expected = app.bar_setting_keys();

    for region in [
        Some(crate::bar::BarRegion::TopRight),
        Some(crate::bar::BarRegion::BottomRight),
        None,
    ] {
        app.config.bars.place("example:ci", region);
        assert_eq!(app.bar_setting_keys(), expected);
    }
}

#[test]
fn dock_settings_rows_stay_stable_when_placement_changes() {
    let _env = crate::persist::test_env("dock-settings-stable");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let alpha = DockKind::Module("example:alpha".into());
    let beta = DockKind::Module("example:beta".into());
    assert!(app.move_dock(&alpha, Side::Right));
    assert!(app.move_dock(&beta, Side::Right));
    let expected = app.available_docks();

    assert!(app.move_dock(&alpha, Side::Left));
    assert_eq!(app.available_docks(), expected);
    app.unmount_dock(&alpha);
    assert_eq!(app.available_docks(), expected);
}

#[test]
fn clicking_a_visible_placement_button_keeps_the_layout_viewport() {
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("settings-placement-scroll");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(100, 24, tx).unwrap();
    let declaration = crate::bar::BarDeclaration {
        key: crate::bar::BarWidgetKey::new("example", "status"),
        title: "Example status".into(),
        region: crate::bar::BarRegion::BottomRight,
        priority: 50,
    };
    app.bar
        .declarations
        .insert(declaration.key.canonical(), declaration);
    app.open_settings();
    let last = app.layout_rows().len().saturating_sub(1);
    if let Some(settings) = app.settings.as_mut() {
        settings.tab = SettingsTab::Layout;
        settings.cursor = last;
    }

    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let before = app.settings.as_ref().unwrap().list_scroll;
    assert!(before > 0, "the regression requires a scrolled Layout list");

    let rows = app.layout_rows();
    let (_, _, button) = app
        .settings_arrow_rects
        .iter()
        .find(|(index, delta, _)| {
            *delta == 2
                && *index != last
                && matches!(
                    rows.get(*index),
                    Some(LayoutRow::Dock(_) | LayoutRow::Bar(_))
                )
        })
        .copied()
        .expect("a visible placement button above the selected row");
    app.handle_settings_click(button.x, button.y);
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();

    assert_eq!(
        app.settings.as_ref().unwrap().list_scroll,
        before,
        "clicking a visible placement button must not re-anchor the modal"
    );
}

#[test]
fn diff_marker_setting_cycles_live_and_persists() {
    let _env = crate::persist::test_env("diff-marker-style");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.open_settings();
    if let Some(settings) = app.settings.as_mut() {
        settings.tab = SettingsTab::Layout;
    }
    let row = app
        .layout_rows()
        .iter()
        .position(|row| matches!(row, LayoutRow::DiffMarkers))
        .expect("the DIFF marker row is present");

    assert_eq!(
        app.config.layout.diff_marker_style,
        crate::diff::DiffMarkerStyle::Symbols
    );
    app.settings_adjust(row, 1);
    assert_eq!(
        app.config.layout.diff_marker_style,
        crate::diff::DiffMarkerStyle::Bars
    );
    app.flush_config_for_test(&_rx);
    assert_eq!(
        crate::config::load().layout.diff_marker_style,
        crate::diff::DiffMarkerStyle::Bars,
        "the selection survives restart"
    );
    app.settings_adjust(row, 1);
    assert_eq!(
        app.config.layout.diff_marker_style,
        crate::diff::DiffMarkerStyle::Both
    );
    app.settings_adjust(row, -1);
    assert_eq!(
        app.config.layout.diff_marker_style,
        crate::diff::DiffMarkerStyle::Bars,
        "reverse navigation follows the same ordering"
    );
}

#[test]
fn diff_provider_setting_cycles_and_persists() {
    use crate::diff::model::DiffProvider;
    let _env = crate::persist::test_env("diff-provider");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(120, 32, tx).unwrap();
    app.open_settings();
    app.settings.as_mut().unwrap().tab = SettingsTab::Layout;
    let row = app
        .layout_rows()
        .iter()
        .position(|r| matches!(r, LayoutRow::DiffProvider))
        .unwrap();
    assert_eq!(app.config.layout.diff_provider, DiffProvider::Git);
    app.settings_adjust(row, 1);
    app.flush_config_for_test(&rx);
    assert_eq!(
        crate::config::load().layout.diff_provider,
        DiffProvider::Difftastic
    );
    app.settings_adjust(row, -1);
    assert_eq!(app.config.layout.diff_provider, DiffProvider::Git);
    let unknown: DiffProvider = serde_json::from_str("\"future-provider\"").unwrap();
    assert_eq!(unknown, DiffProvider::Git);
}

#[test]
fn diff_color_setting_cycles_live_and_persists() {
    let _env = crate::persist::test_env("diff-color-mode");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.open_settings();
    if let Some(settings) = app.settings.as_mut() {
        settings.tab = SettingsTab::Layout;
    }
    let row = app
        .layout_rows()
        .iter()
        .position(|row| matches!(row, LayoutRow::DiffColors))
        .expect("the DIFF color row is present");

    assert_eq!(
        app.config.layout.diff_color_mode,
        crate::diff::DiffColorMode::Theme
    );
    app.settings_adjust(row, 1);
    assert_eq!(
        app.config.layout.diff_color_mode,
        crate::diff::DiffColorMode::Standard
    );
    app.flush_config_for_test(&_rx);
    assert_eq!(
        crate::config::load().layout.diff_color_mode,
        crate::diff::DiffColorMode::Standard,
        "the color choice survives restart"
    );
    app.settings_adjust(row, -1);
    assert_eq!(
        app.config.layout.diff_color_mode,
        crate::diff::DiffColorMode::Theme
    );
}

/// The docs/62 switch: whether resume replays each agent's own CLI options,
/// or falls back to the plain resume command luvus used before the feature.
///
/// **Off by default** — a remembered option outlives the session it was set
/// for, and some of them widen what the agent may do, so it is opt-in.
#[test]
fn kitty_graphics_toggle_persists_and_defaults_off() {
    let _env = crate::persist::test_env("kitty-graphics-toggle");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    assert!(!app.config.kitty_graphics);
    app.open_settings();
    if let Some(ui) = app.settings.as_mut() {
        ui.tab = SettingsTab::General;
    }
    let row = app
        .general_rows()
        .iter()
        .position(|r| *r == GeneralRow::KittyGraphics)
        .expect("the row is on the General tab");
    assert!(row < app.general_section_start());
    app.adjust_general(row, 1);
    assert!(app.config.kitty_graphics);
    app.flush_config_for_test(&_rx);
    assert!(crate::config::load().kitty_graphics);
    app.adjust_general(row, 1);
    assert!(!app.config.kitty_graphics);
}

#[test]
fn resume_flags_toggle_persists() {
    let _env = crate::persist::test_env("resume-flags");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    assert!(!app.config.resume_launch_flags, "off by default: opt-in");

    app.open_settings();
    if let Some(ui) = app.settings.as_mut() {
        ui.tab = SettingsTab::General;
    }
    let row = app
        .general_rows()
        .iter()
        .position(|r| *r == GeneralRow::ResumeFlags)
        .expect("the row is on the General tab");
    // It sits with the general options, above the Notify divider.
    assert!(row < app.general_section_start());

    app.adjust_general(row, 1);
    assert!(app.config.resume_launch_flags, "the toggle flipped");
    app.flush_config_for_test(&_rx);
    assert!(
        crate::config::load().resume_launch_flags,
        "and it was saved"
    );

    app.adjust_general(row, 1);
    assert!(!app.config.resume_launch_flags, "toggles back");

    // A config written before this field existed loads as off: an existing
    // user is never opted in behind their back.
    let old: crate::config::Config = serde_json::from_str("{}").unwrap();
    assert!(!old.resume_launch_flags);
}

/// The "Open new pane/tab at workspace root" toggle is opt-in: off by
/// default (a new tab/split inherits the focused pane's cwd), and flipping
/// it in Settings → General persists.
#[test]
fn new_pane_to_workspace_root_toggle_persists() {
    let _env = crate::persist::test_env("new-pane-workspace-root");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    assert!(
        !app.config.layout.new_pane_to_workspace_root,
        "off by default: a new tab/split inherits the focused pane's cwd"
    );

    app.open_settings();
    if let Some(ui) = app.settings.as_mut() {
        ui.tab = SettingsTab::General;
    }
    let row = app
        .general_rows()
        .iter()
        .position(|r| *r == GeneralRow::NewPaneToWorkspaceRoot)
        .expect("the row is on the General tab");
    // It sits with the general options, above the Notify divider.
    assert!(row < app.general_section_start());

    app.adjust_general(row, 1);
    assert!(
        app.config.layout.new_pane_to_workspace_root,
        "the toggle flipped"
    );
    app.flush_config_for_test(&_rx);
    assert!(
        crate::config::load().layout.new_pane_to_workspace_root,
        "and it was saved"
    );

    app.adjust_general(row, 1);
    assert!(
        !app.config.layout.new_pane_to_workspace_root,
        "toggles back"
    );

    // A config written before this field existed loads as off: the inherit
    // behavior stays the default for an existing user.
    let old: crate::config::Config = serde_json::from_str("{}").unwrap();
    assert!(!old.layout.new_pane_to_workspace_root);
}

#[test]
fn focus_follows_mouse_toggle_persists() {
    let _env = crate::persist::test_env("focus-follows-mouse");
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    assert!(!app.config.layout.focus_follows_mouse);
    let old: crate::config::Config = serde_json::from_str(r#"{"layout":{}}"#).unwrap();
    assert!(!old.layout.focus_follows_mouse);

    let row = app
        .general_rows()
        .iter()
        .position(|r| *r == GeneralRow::FocusFollowsMouse)
        .unwrap();
    assert!(row < app.general_section_start());
    app.adjust_general(row, 1);
    assert!(app.config.layout.focus_follows_mouse);
    app.flush_config_for_test(&rx);
    assert!(crate::config::load().layout.focus_follows_mouse);
    app.adjust_general(row, 1);
    assert!(!app.config.layout.focus_follows_mouse);
}

// The General tab is the two file choosers plus the Notifications section:
// the selected sound style, two persisted event toggles, and separate test
// rows for the completion and attention cues.
#[test]
fn general_tab_toggles_sounds_and_tests_the_chime() {
    let _env = crate::persist::test_env("general-tab");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.open_settings();
    if let Some(ui) = app.settings.as_mut() {
        ui.tab = SettingsTab::General;
    }
    assert_eq!(app.settings_rows(SettingsTab::General), 16);
    let rows = app.general_rows();
    assert_eq!(rows[0], GeneralRow::FileOpen, "file-open leads the tab");
    assert_eq!(
        rows[1],
        GeneralRow::FileClick,
        "click behavior sits next to the viewer it qualifies"
    );
    let working = rows
        .iter()
        .position(|r| *r == GeneralRow::CommanderWorking)
        .unwrap();
    assert_eq!(
        app.config.commander_working_policy,
        crate::config::CommanderWorkingPolicy::AutoSend
    );
    app.settings_adjust(working, 1);
    assert_eq!(
        app.config.commander_working_policy,
        crate::config::CommanderWorkingPolicy::Ask
    );

    let style = rows
        .iter()
        .position(|r| *r == GeneralRow::SoundStyle)
        .unwrap();
    let done = rows
        .iter()
        .position(|r| *r == GeneralRow::SoundDone)
        .unwrap();
    let blocked = rows
        .iter()
        .position(|r| *r == GeneralRow::SoundBlocked)
        .unwrap();
    let test_done = rows
        .iter()
        .position(|r| *r == GeneralRow::TestDoneSound)
        .unwrap();
    let test_blocked = rows
        .iter()
        .position(|r| *r == GeneralRow::TestBlockedSound)
        .unwrap();

    assert_eq!(app.sound_style_label(), "Retro");
    app.settings_adjust(style, 1);
    assert_eq!(app.sound_style_label(), "Soft");
    app.settings_activate(done);
    assert!(app.config.notifications.sound_on_done, "toggles done");
    app.settings_activate(blocked);
    assert!(app.config.notifications.sound_on_blocked, "toggles blocked");

    assert!(app.pending_sound.is_none());
    // Arrows must NOT ring cues (only Enter/click does).
    app.settings_adjust(test_done, 1);
    assert!(
        app.pending_sound.is_none(),
        "‹ › on a Test row does not ring"
    );
    app.settings_activate(test_done);
    assert_eq!(
        app.pending_sound,
        Some(crate::sound::SoundSignal {
            cue: crate::sound::SoundCue::Done,
            style: crate::sound::SoundStyle::Soft,
        })
    );
    app.settings_activate(test_blocked);
    assert_eq!(
        app.pending_sound.map(|signal| signal.cue),
        Some(crate::sound::SoundCue::Blocked),
        "blocked test replaces a pending done cue"
    );
    app.settings_activate(test_done);
    assert_eq!(
        app.pending_sound.map(|signal| signal.cue),
        Some(crate::sound::SoundCue::Blocked),
        "a done cue cannot hide a pending blocked cue"
    );
}

/// The General tab renders the two file choosers, then a `Notify` section
/// divider, then the sound rows — the Docks-section treatment (docs/15).
#[test]
fn general_tab_renders_the_file_choosers_then_a_notify_section() {
    use ratatui::{backend::TestBackend, Terminal};
    let _env = crate::persist::test_env("general-render");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(120, 40, tx).unwrap();
    app.editors = vec![("vim".into(), "vim".into())];
    app.open_settings();
    if let Some(ui) = app.settings.as_mut() {
        ui.tab = SettingsTab::General;
    }
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let buf = term.backend().buffer();
    let text: Vec<String> = (0..buf.area.height)
        .map(|r| {
            (0..buf.area.width)
                .map(|c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
                .collect::<String>()
        })
        .collect();
    let all = text.join("\n");
    assert!(all.contains("General"), "the General tab is in the strip");
    assert!(all.contains("Open files with"), "file-open row drawn");
    assert!(all.contains("read-only"), "its current value drawn");
    assert!(
        all.contains("File click behavior"),
        "the click-behavior row drawn beside it"
    );
    assert!(all.contains("Preview"), "its default value drawn");
    assert!(
        all.contains("Remember CLI option"),
        "the resume switch drawn"
    );
    assert!(all.contains("Notify"), "the notifications section divider");

    // Order: file-open row, the resume switch, then the divider and sounds.
    let row_of = |needle: &str| text.iter().position(|l| l.contains(needle));
    let (fo, res, div, snd) = (
        row_of("Open files with"),
        row_of("Remember CLI option"),
        row_of("Notify"),
        row_of("Test blocked sound"),
    );
    assert!(
        fo < res && res < div && div < snd,
        "file-open → resume switch → divider → sounds"
    );
    // A blank line separates the options from the section header.
    let (res, div) = (res.unwrap(), div.unwrap());
    assert!(div >= res + 2, "a blank gap sits above the section divider");
}

#[test]
fn settings_chrome_and_values_follow_the_active_catalog() {
    use ratatui::{backend::TestBackend, Terminal};

    fn screen(app: &mut crate::app::App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(160, 40)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, app))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    let _env = crate::persist::test_env("settings-complete-i18n");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(160, 40, tx).unwrap();
    app.catalog = crate::i18n::by_code("es");
    app.open_settings();

    app.settings_set_tab(SettingsTab::Keys);
    let keys = screen(&mut app);
    assert!(keys.contains("Pulsa el prefijo"));
    assert!(keys.contains("Modo de comandos"));
    assert!(keys.contains("Preajuste"));
    assert!(!keys.contains("Press the prefix"));

    if let Some(ui) = app.settings.as_mut() {
        ui.cursor = KEYS_HEADER_ROWS + crate::app::Cmd::ALL.len();
    }
    let reference = screen(&mut app);
    assert!(reference.contains("Siempre activos"));
    assert!(reference.contains("enfocar paneles"));
    assert!(!reference.contains("Always on"));

    if let Some(ui) = app.settings.as_mut() {
        ui.cursor =
            KEYS_HEADER_ROWS + crate::app::Cmd::ALL.len() + crate::app::key_reference_rows() - 1;
    }
    let mouse_reference = screen(&mut app);
    assert!(mouse_reference.contains("Ratón"));
    assert!(mouse_reference.contains("clic derecho"));
    assert!(mouse_reference.contains("tocar panel"));
    assert!(!mouse_reference.contains("right-click"));

    if let Some(ui) = app.settings.as_mut() {
        ui.cursor = KEYS_PREFIX_ROW;
        ui.capturing = true;
    }
    app.handle_settings_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    assert!(app
        .toast
        .as_ref()
        .is_some_and(|(message, _)| message == "Usa F1-F12 o un atajo Ctrl/Alt"));

    app.settings_set_tab(SettingsTab::General);
    let general = screen(&mut app);
    assert!(general.contains("solo lectura"));
    assert!(general.contains("predeterminado"));

    app.settings_set_tab(SettingsTab::Layout);
    let diff_layout = app
        .layout_rows()
        .iter()
        .position(|row| matches!(row, LayoutRow::DiffLayout))
        .unwrap();
    if let Some(ui) = app.settings.as_mut() {
        ui.cursor = diff_layout;
    }
    let layout = screen(&mut app);
    assert!(layout.contains("automático"));

    app.settings_set_tab(SettingsTab::Modules);
    let modules = screen(&mut app);
    assert!(modules.contains("No hay módulos instalados"));
}

#[test]
fn every_language_renders_every_settings_tab() {
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("settings-all-languages");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(160, 40, tx).unwrap();
    app.open_settings();
    let mut terminal = Terminal::new(TestBackend::new(160, 40)).unwrap();

    for &code in crate::i18n::LANGS {
        app.catalog = crate::i18n::by_code(code);
        for tab in SettingsTab::ALL {
            app.settings_set_tab(tab);
            let last = app.settings_rows(tab).saturating_sub(1);
            if let Some(ui) = app.settings.as_mut() {
                ui.cursor = last;
            }
            terminal
                .draw(|frame| crate::ui::render(frame, &mut app))
                .unwrap_or_else(|error| panic!("{code} {tab:?} failed to render: {error}"));
        }
    }
}

/// Notifications is no longer its own tab: General leads the tab strip and
/// the sound settings live inside it.
#[test]
fn general_replaces_the_notifications_tab() {
    assert_eq!(
        SettingsTab::ALL[0],
        SettingsTab::General,
        "General is first"
    );
    assert_eq!(SettingsTab::ALL[1], SettingsTab::Theme, "before Theme");
    assert_eq!(SettingsTab::ALL.len(), 7, "still seven tabs");
}

/// The General tab's "Open files with" slider cycles read-only → each detected
/// editor → back, and steps backward with wraparound.
#[test]
fn general_file_open_cycles_through_editors() {
    let _env = crate::persist::test_env("file-open-cycle");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.editors = vec![("vim".into(), "vim".into()), ("nano".into(), "nano".into())];
    app.open_settings();
    if let Some(ui) = app.settings.as_mut() {
        ui.tab = SettingsTab::General;
    }
    let idx = app
        .general_rows()
        .iter()
        .position(|r| *r == GeneralRow::FileOpen)
        .expect("the General tab has a file-open row");

    assert_eq!(app.config.layout.file_open, "readonly", "starts read-only");
    app.settings_adjust(idx, 1);
    assert_eq!(app.config.layout.file_open, "vim");
    app.settings_adjust(idx, 1);
    assert_eq!(app.config.layout.file_open, "nano");
    app.settings_adjust(idx, 1);
    assert_eq!(
        app.config.layout.file_open, "readonly",
        "wraps back to read-only"
    );
    app.settings_adjust(idx, -1);
    assert_eq!(
        app.config.layout.file_open, "nano",
        "steps backward with wrap"
    );
}

/// The General tab's "File click behavior" slider is a two-way toggle that
/// persists, and it is independent of "Open files with": cycling one must
/// never move the other.
#[test]
fn general_file_click_cycles_between_preview_and_tab() {
    let _env = crate::persist::test_env("file-click-cycle");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.editors = vec![("vim".into(), "vim".into())];
    app.open_settings();
    if let Some(ui) = app.settings.as_mut() {
        ui.tab = SettingsTab::General;
    }
    let click = app
        .general_rows()
        .iter()
        .position(|r| *r == GeneralRow::FileClick)
        .expect("the General tab has a click-behavior row");
    let open = app
        .general_rows()
        .iter()
        .position(|r| *r == GeneralRow::FileOpen)
        .expect("the General tab has a file-open row");

    assert_eq!(
        app.config.layout.file_click,
        config::FILE_CLICK_PREVIEW,
        "preview is the default"
    );
    assert_eq!(app.file_click_label(), "Preview");
    app.settings_adjust(click, 1);
    assert_eq!(app.config.layout.file_click, config::FILE_CLICK_TAB);
    assert_eq!(app.file_click_label(), "Open in tab");
    app.flush_config_for_test(&_rx);
    assert_eq!(
        crate::config::load().layout.file_click,
        config::FILE_CLICK_TAB,
        "and the choice was saved"
    );
    assert_eq!(
        app.config.layout.file_open, "readonly",
        "the viewer choice did not move with it"
    );
    // Two values, so a step in either direction wraps straight back.
    app.settings_adjust(click, -1);
    assert_eq!(app.config.layout.file_click, config::FILE_CLICK_PREVIEW);

    // And the reverse: stepping the viewer leaves the click behavior alone.
    app.settings_adjust(open, 1);
    assert_eq!(app.config.layout.file_open, "vim");
    assert_eq!(app.config.layout.file_click, config::FILE_CLICK_PREVIEW);
}

/// A click on a `‹ ›` slider's row *body* selects it and nothing more —
/// only the arrows step the value. Both General-tab file choosers are
/// sliders, and a row missing from `handle_settings_click`'s slider list
/// fails silently: the click falls through to `settings_activate`, which
/// cycles the setting and writes it to disk. So a user reaching to select
/// the row would change their setting instead.
#[test]
fn clicking_a_file_chooser_row_body_selects_it_without_changing_it() {
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("settings-slider-body-click");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(100, 30, tx).unwrap();
    app.editors = vec![("vim".into(), "vim".into())];
    app.open_settings();
    if let Some(ui) = app.settings.as_mut() {
        ui.tab = SettingsTab::General;
        // Park the cursor elsewhere so "the cursor moved" is a real signal.
        ui.cursor = 0;
    }
    let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    for row in [GeneralRow::FileClick, GeneralRow::FileOpen] {
        let i = app
            .general_rows()
            .iter()
            .position(|r| *r == row)
            .unwrap_or_else(|| panic!("{row:?} is on the General tab"));
        let rect = app
            .settings_ctl_rects
            .iter()
            .find(|(index, _)| *index == i)
            .map(|(_, rect)| *rect)
            .unwrap_or_else(|| panic!("{row:?} has a control rect"));
        let before = (
            app.config.layout.file_click.clone(),
            app.config.layout.file_open.clone(),
        );

        // The row body: two cells in from the left, far from the right-aligned
        // `‹ ›` arrows.
        app.handle_settings_click(rect.x + 2, rect.y);

        assert_eq!(
            app.settings.as_ref().unwrap().cursor,
            i,
            "{row:?} body click moves the cursor to it"
        );
        assert_eq!(
            (
                app.config.layout.file_click.clone(),
                app.config.layout.file_open.clone()
            ),
            before,
            "{row:?} body click must not step any chooser"
        );
        assert_eq!(
            crate::config::load().layout.file_click,
            before.0,
            "{row:?} body click must not persist a change either"
        );
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    }

    // The arrows still work: `›` on the click-behavior row steps it.
    let i = app
        .general_rows()
        .iter()
        .position(|r| *r == GeneralRow::FileClick)
        .expect("the click-behavior row");
    let (_, _, arrow) = app
        .settings_arrow_rects
        .iter()
        .find(|(index, delta, _)| *index == i && *delta == 1)
        .copied()
        .expect("the click-behavior row has a `›` arrow");
    app.handle_settings_click(arrow.x, arrow.y);
    assert_eq!(
        app.config.layout.file_click,
        config::FILE_CLICK_TAB,
        "the arrow is what steps the value"
    );
}

/// The scrollback slider is drawn with `‹ ›` arrows like the width sliders,
/// so a click on its row body must only select it. It was missing from the
/// Layout slider list, so the click stepped the budget and persisted it.
#[test]
fn clicking_the_scrollback_row_body_selects_without_changing_it() {
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("settings-scrollback-body-click");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(100, 30, tx).unwrap();
    app.open_settings();
    if let Some(ui) = app.settings.as_mut() {
        ui.tab = SettingsTab::Layout;
        ui.cursor = 0;
    }
    let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    let i = app
        .layout_rows()
        .iter()
        .position(|row| matches!(row, LayoutRow::Scrollback))
        .expect("the Layout tab has a scrollback row");
    let rect = app
        .settings_ctl_rects
        .iter()
        .find(|(index, _)| *index == i)
        .map(|(_, rect)| *rect)
        .expect("the scrollback row has a control rect");
    let before = app.config.layout.scrollback_bytes;

    app.handle_settings_click(rect.x + 2, rect.y);

    assert_eq!(app.settings.as_ref().unwrap().cursor, i);
    assert_eq!(app.config.layout.scrollback_bytes, before);
    assert_eq!(crate::config::load().layout.scrollback_bytes, before);
}

/// The modified-Enter and Commander sliders follow the same rule as the
/// file choosers: a click on the row body selects them, only the arrows
/// step the value. Both were missing from the slider list.
#[test]
fn clicking_legacy_slider_row_bodies_selects_without_changing_them() {
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("settings-slider-body-click-legacy");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(100, 30, tx).unwrap();
    app.open_settings();
    if let Some(ui) = app.settings.as_mut() {
        ui.tab = SettingsTab::General;
        ui.cursor = 0;
    }
    let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    for row in [GeneralRow::ShiftEnter, GeneralRow::CommanderWorking] {
        let i = app
            .general_rows()
            .iter()
            .position(|r| *r == row)
            .unwrap_or_else(|| panic!("{row:?} is on the General tab"));
        let rect = app
            .settings_ctl_rects
            .iter()
            .find(|(index, _)| *index == i)
            .map(|(_, rect)| *rect)
            .unwrap_or_else(|| panic!("{row:?} has a control rect"));
        let before = (
            app.config.layout.shift_enter.clone(),
            app.config.commander_working_policy,
        );

        app.handle_settings_click(rect.x + 2, rect.y);

        assert_eq!(
            app.settings.as_ref().unwrap().cursor,
            i,
            "{row:?} body click moves the cursor to it"
        );
        assert_eq!(
            (
                app.config.layout.shift_enter.clone(),
                app.config.commander_working_policy
            ),
            before,
            "{row:?} body click does not step the value"
        );
        let loaded = crate::config::load();
        assert_eq!(
            loaded.layout.shift_enter, before.0,
            "{row:?} body click does not persist a change"
        );
        assert_eq!(
            loaded.commander_working_policy, before.1,
            "{row:?} body click does not persist a change"
        );
    }
}

#[test]
fn clicking_a_theme_follow_label_selects_it_without_changing_it() {
    use ratatui::{backend::TestBackend, Terminal};

    let _env = crate::persist::test_env("theme-follow-row-click");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(100, 30, tx).unwrap();
    app.open_settings();
    app.settings_set_tab(SettingsTab::Theme);
    if let Some(ui) = app.settings.as_mut() {
        ui.cursor = THEME_FOLLOW_ROWS;
    }
    let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    for row in [1usize, 2] {
        let rect = app
            .settings_ctl_rects
            .iter()
            .find(|(index, _)| *index == row)
            .map(|(_, rect)| *rect)
            .expect("theme follow row");
        let before = (
            app.config.theme_follow.auto_switch,
            app.config.theme_follow.dark.clone(),
            app.config.theme_follow.light.clone(),
        );
        app.handle_settings_click(rect.x + 2, rect.y);
        assert_eq!(app.settings.as_ref().unwrap().cursor, row);
        assert_eq!(
            (
                app.config.theme_follow.auto_switch,
                app.config.theme_follow.dark.clone(),
                app.config.theme_follow.light.clone(),
            ),
            before,
            "the label and row body only select the follow row"
        );
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    }

    let (_, _, arrow) = app
        .settings_arrow_rects
        .iter()
        .find(|(index, delta, _)| *index == 1 && *delta == 1)
        .copied()
        .expect("the dark theme row has a right arrow");
    let dark_before = app.config.theme_follow.dark.clone();
    app.handle_settings_click(arrow.x, arrow.y);
    assert_ne!(app.config.theme_follow.dark, dark_before);
    assert_eq!(app.settings.as_ref().unwrap().cursor, 1);

    if let Some(ui) = app.settings.as_mut() {
        ui.cursor = 2;
    }
    let light_before = app.config.theme_follow.light.clone();
    app.handle_event(phase(
        KeyCode::Right,
        KeyModifiers::NONE,
        KeyEventKind::Press,
    ));
    assert_ne!(
        app.config.theme_follow.light, light_before,
        "the keyboard still cycles a selected follow row"
    );

    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let toggle = app
        .settings_ctl_rects
        .iter()
        .find(|(index, _)| *index == 0)
        .map(|(_, rect)| *rect)
        .expect("the follow switch row");
    let enabled = app.config.theme_follow.auto_switch;
    app.handle_settings_click(toggle.x + 2, toggle.y);
    assert_eq!(app.config.theme_follow.auto_switch, !enabled);
    assert_eq!(app.settings.as_ref().unwrap().cursor, 0);
}

/// The General tab's modified-Enter fallback chooser cycles through the
/// known legacy sequences and drives the bytes `encode_key` forwards when
/// no Kitty keyboard mode is active.
#[test]
fn general_shift_enter_cycles_and_drives_the_bytes() {
    let _env = crate::persist::test_env("shift-enter-cycle");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.open_settings();
    if let Some(ui) = app.settings.as_mut() {
        ui.tab = SettingsTab::General;
    }
    let idx = app
        .general_rows()
        .iter()
        .position(|r| *r == GeneralRow::ShiftEnter)
        .expect("the General tab has a Shift+Enter row");

    assert_eq!(app.config.layout.shift_enter, "esc-cr", "starts at ESC CR");
    assert_eq!(app.config.shift_enter_bytes(), b"\x1b\r");
    app.settings_adjust(idx, 1);
    assert_eq!(app.config.layout.shift_enter, "lf", "steps to LF");
    assert_eq!(app.config.shift_enter_bytes(), b"\n");
    // Backward from the first entry wraps to the last.
    app.settings_adjust(idx, -1);
    app.settings_adjust(idx, -1);
    let last = config::SHIFT_ENTER_CHOICES.last().unwrap().0;
    assert_eq!(app.config.layout.shift_enter, last, "wraps to the last");
}

#[test]
fn missing_configured_theme_falls_back_without_erasing_the_id() {
    let _env = crate::persist::test_env("missing-custom-theme");
    crate::persist::ensure_config_dir();
    let mut config = crate::config::load();
    config.theme = "temporarily-missing".to_string();
    crate::config::save(&config);
    let (tx, _rx) = std::sync::mpsc::channel();
    let app = crate::app::App::new(80, 24, tx).unwrap();
    assert_eq!(app.config.theme, "temporarily-missing");
    assert_eq!(
        app.theme,
        crate::ui::theme::Theme::quattro_rally(),
        "rendering uses the safe default until the file returns"
    );
}

#[test]
fn off_loop_registry_reload_swaps_the_dynamic_theme_list() {
    let _env = crate::persist::test_env("theme-reload-event");
    crate::persist::ensure_config_dir();
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    assert!(app.theme_registry.get("reloaded-theme").is_none());

    let source = crate::persist::config_dir().join("reloaded-theme.toml");
    crate::theme::install::init(&source, "reloaded-theme", Some("noir")).unwrap();
    crate::theme::install::install(source.to_str().unwrap(), true).unwrap();
    let (reply, response) = std::sync::mpsc::channel();
    app.handle_event(crate::event::AppEvent::ThemeReloaded {
        id: "reload-1".to_string(),
        registry: crate::theme::ThemeRegistry::load(),
        reply,
    });
    assert!(app.theme_registry.get("reloaded-theme").is_some());
    assert!(response.recv().unwrap().contains("themes_reloaded"));
}

#[test]
fn installed_theme_remove_action_is_scoped_guarded_and_off_loop() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::time::Duration;

    let _env = crate::persist::test_env("installed-theme-remove-settings");
    let source = crate::persist::ensure_config_dir().join("custom-remove.toml");
    crate::theme::install::init(&source, "custom-remove", None).unwrap();
    let installed = crate::theme::install::install(source.to_str().unwrap(), true).unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.apply_theme("terminal");
    app.open_settings();
    app.settings_set_tab(SettingsTab::Theme);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();

    assert_eq!(
        app.settings_theme_remove_rects
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
        vec!["custom-remove"],
        "only installed files expose removal; bundled and virtual themes do not"
    );
    let screen: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(screen.contains("installed") && screen.contains("remove"));

    app.apply_theme("custom-remove");
    app.settings_set_tab(SettingsTab::Theme);
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let remove = app
        .settings_theme_remove_rects
        .iter()
        .find(|(id, _)| id == "custom-remove")
        .unwrap()
        .1;
    app.handle_settings_click(remove.x, remove.y);
    assert_eq!(
        app.config.theme,
        theme::THEMES[0],
        "removing the active file switches to the bundled default first"
    );
    assert!(installed.path.exists(), "filesystem removal stays off-loop");
    assert!(
        app.settings_theme_remove_rects
            .iter()
            .all(|(id, _)| id != "custom-remove"),
        "the action is retired before the worker completes"
    );
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    assert!(
        app.settings_theme_remove_rects
            .iter()
            .all(|(id, _)| id != "custom-remove"),
        "a repaint cannot recreate an action while removal is pending"
    );

    let event = loop {
        match rx.recv_timeout(Duration::from_secs(2)).unwrap() {
            event @ crate::event::AppEvent::ThemeUninstalled { .. } => break event,
            other => {
                app.handle_event(other);
            }
        }
    };
    app.handle_event(event);
    assert!(!installed.path.exists());
    assert!(app.theme_registry.get("custom-remove").is_none());
    assert!(app
        .settings_theme_remove_rects
        .iter()
        .all(|(id, _)| id != "custom-remove"));
    assert!(app
        .toast
        .as_ref()
        .is_some_and(|(message, _)| message == "Removed theme custom-remove"));
}

#[test]
fn failed_theme_removal_restores_the_previous_selection() {
    let _env = crate::persist::test_env("failed-theme-remove-settings");
    let source = crate::persist::ensure_config_dir().join("custom-restore.toml");
    crate::theme::install::init(&source, "custom-restore", None).unwrap();
    crate::theme::install::install(source.to_str().unwrap(), true).unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.apply_theme("custom-restore");
    let previous = app.config.theme.clone();
    app.apply_theme(theme::THEMES[0]);
    app.pending_theme_uninstalls.insert(
        "custom-restore".into(),
        Some((previous, app.theme_selection_revision)),
    );
    app.finish_theme_uninstall(
        "custom-restore".into(),
        Err("still required by child-theme".into()),
    );

    assert_eq!(app.config.theme, "custom-restore");
    assert!(app
        .toast
        .as_ref()
        .is_some_and(|(message, _)| message.contains("still required by child-theme")));
}

#[test]
fn enter_routes_an_installed_theme_through_removal() {
    let _env = crate::persist::test_env("installed-theme-enter-remove");
    let source = crate::persist::ensure_config_dir().join("custom-enter.toml");
    crate::theme::install::init(&source, "custom-enter", None).unwrap();
    crate::theme::install::install(source.to_str().unwrap(), true).unwrap();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.apply_theme("custom-enter");
    app.flush_config_for_test(&rx);
    assert_eq!(crate::config::load().theme, "custom-enter");
    app.open_settings();
    app.settings_set_tab(SettingsTab::Theme);
    let index = app.theme_registry.index_of("custom-enter").unwrap() + THEME_FOLLOW_ROWS;
    app.settings_activate(index);
    assert!(!app.theme_uninstall_pending("custom-enter"));
    app.settings_enter_theme(index);

    assert_eq!(app.config.theme, theme::THEMES[0]);
    assert!(app.theme_uninstall_pending("custom-enter"));
    assert_eq!(app.deferred_theme_uninstalls, vec!["custom-enter"]);
    let event = loop {
        match rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap() {
            event @ crate::event::AppEvent::ThemeUninstalled { .. } => break event,
            other => {
                app.handle_event(other);
            }
        }
    };
    app.handle_event(event);
    assert!(app.theme_registry.get("custom-enter").is_none());
}

#[test]
fn theme_removal_save_failure_keeps_the_file_and_restores_selection() {
    let _env = crate::persist::test_env("theme-remove-save-failure");
    let source = crate::persist::ensure_config_dir().join("custom-save-failure.toml");
    crate::theme::install::init(&source, "custom-save-failure", None).unwrap();
    let installed = crate::theme::install::install(source.to_str().unwrap(), true).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.apply_theme("custom-save-failure");
    app.flush_config_for_test(&rx);
    app.request_theme_uninstall("custom-save-failure");
    app.flush_theme_uninstalls(false);
    assert!(installed.path.exists());
    assert!(!app.theme_uninstall_pending("custom-save-failure"));
    assert!(app.deferred_theme_uninstalls.is_empty());
    assert_eq!(app.config.theme, "custom-save-failure");
    app.flush_config_for_test(&rx);
}

#[test]
fn theme_removal_cancels_when_reselected_before_save_completes() {
    let _env = crate::persist::test_env("theme-remove-reselected");
    let source = crate::persist::ensure_config_dir().join("custom-reselected.toml");
    crate::theme::install::init(&source, "custom-reselected", None).unwrap();
    let installed = crate::theme::install::install(source.to_str().unwrap(), true).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.apply_theme("custom-reselected");
    app.flush_config_for_test(&rx);
    app.request_theme_uninstall("custom-reselected");
    app.apply_theme("custom-reselected");
    app.flush_config_for_test(&rx);
    assert!(installed.path.exists());
    assert!(!app.theme_uninstall_pending("custom-reselected"));
    assert_eq!(app.config.theme, "custom-reselected");
}

#[test]
fn failed_theme_removal_preserves_a_newer_selection() {
    let _env = crate::persist::test_env("failed-theme-remove-newer-selection");
    let source = crate::persist::ensure_config_dir().join("custom-pending.toml");
    crate::theme::install::init(&source, "custom-pending", None).unwrap();
    crate::theme::install::install(source.to_str().unwrap(), true).unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    app.apply_theme("custom-pending");
    let previous = app.config.theme.clone();
    app.apply_theme(theme::THEMES[0]);
    let fallback_revision = app.theme_selection_revision;
    app.pending_theme_uninstalls
        .insert("custom-pending".into(), Some((previous, fallback_revision)));
    app.apply_theme("noir");

    app.finish_theme_uninstall(
        "custom-pending".into(),
        Err("still required by child-theme".into()),
    );

    assert_eq!(app.config.theme, "noir");
    assert!(!app.theme_uninstall_pending("custom-pending"));
}

#[test]
fn installed_theme_is_selectable_and_applies_live() {
    let _env = crate::persist::test_env("installed-theme-settings");
    let source = crate::persist::ensure_config_dir().join("custom-live.toml");
    crate::theme::install::init(&source, "custom-live", None).unwrap();
    crate::theme::install::install(source.to_str().unwrap(), true).unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let index = app
        .theme_registry
        .index_of("custom-live")
        .expect("installed theme appears in the dynamic registry");
    assert!(
        index < app.theme_registry.entries().len() - 1,
        "custom themes appear before the virtual terminal theme"
    );
    let expected = app.theme_registry.theme("custom-live").unwrap();
    app.apply_theme("custom-live");
    assert_eq!(app.config.theme, "custom-live");
    assert_eq!(app.theme, expected);
}
