use super::*;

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
    assert_eq!(app.active_frame.settings_tab_rects.len(), 7, "seven tabs");
    assert!(
        !app.active_frame.settings_ctl_rects.is_empty(),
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
        .active_frame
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
        .active_frame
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
    for scroll in 1..=app.active_frame.help_scroll_max {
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
    let modal = app
        .active_frame
        .settings_modal_rect
        .expect("settings modal is rendered");
    assert_eq!(modal.height, 28, "the taller modal uses the available room");
    assert!(modal.width <= 120 && modal.right() <= 120);
    assert_eq!(
        app.active_frame.settings_tab_rects.len(),
        7,
        "all 7 tabs render (none clipped)"
    );
    assert!(
        app.active_frame
            .settings_tab_rects
            .iter()
            .any(|(t, _)| *t == SettingsTab::Language),
        "the Language tab is present"
    );

    // Small terminals still clamp the enlarged modal to the viewport.
    let mut narrow = Terminal::new(TestBackend::new(32, 12)).unwrap();
    narrow.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let modal = app
        .active_frame
        .settings_modal_rect
        .expect("narrow settings modal");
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
        .active_frame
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
    app.active_frame.pane_area = Rect::new(0, 0, 80, 24);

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
        .active_frame
        .settings_arrow_rects
        .iter()
        .find(|(row, d, _)| *row == sidebar_width_row && *d < 0)
        .unwrap()
        .2;
    let right = app
        .active_frame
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
        .active_frame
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
