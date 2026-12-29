use super::*;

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
