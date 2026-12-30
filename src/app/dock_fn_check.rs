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
        app.active_frame
            .settings_ctl_rects
            .iter()
            .any(|(i, _)| *i == n - 1),
        "last Layout row visible after scrolling to it"
    );
}
