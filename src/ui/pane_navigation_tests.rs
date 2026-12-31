use super::*;

#[test]
fn preview_highlights_candidate_without_moving_focus_or_cursor() {
    let _env = crate::persist::test_env("pane-navigation-render");
    let (tx, _) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    app.sidebars.left.visible = false;
    app.sidebars.right.visible = false;
    let left = app.layout().focus;
    app.run_cmd(crate::app::Cmd::SplitRight);
    let right = app.layout().focus;
    app.focus_location(0, 0, left);
    let area = Rect::new(0, 0, 100, 30);
    let mut initial = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut initial, area), &mut app);

    app.handle_event(crate::event::AppEvent::Key(app.prefix.key_event()));
    app.handle_event(crate::event::AppEvent::Key(
        ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Right,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ),
    ));
    let mut preview = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut preview, area), &mut app);
    let rect = |id| {
        app.pane_rects
            .iter()
            .find(|(pane, _)| *pane == id)
            .unwrap()
            .1
    };
    let left_rect = rect(left);
    let right_rect = rect(right);
    assert_ne!(
        preview[(left_rect.x, left_rect.y)].fg,
        preview[(right_rect.x, right_rect.y)].fg,
        "the candidate border is distinct from the still-active pane"
    );
    assert_eq!(app.layout().focus, left);
    assert_eq!(app.last_cursor, None);
}

#[test]
fn commander_preview_highlights_strip_without_focusing_input() {
    let _env = crate::persist::test_env("commander-navigation-render");
    let (tx, _) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    app.sidebars.left.visible = false;
    app.sidebars.right.visible = false;
    app.open_commander();
    app.commander.as_mut().unwrap().focused = false;
    let area = Rect::new(0, 0, 100, 30);
    let mut initial = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut initial, area), &mut app);
    let strip = app.commander_area.unwrap();

    app.handle_event(crate::event::AppEvent::Key(app.prefix.key_event()));
    app.handle_event(crate::event::AppEvent::Key(
        ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Down,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ),
    ));
    let mut preview = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut preview, area), &mut app);
    assert_eq!(
        app.pane_navigation.unwrap().candidate,
        PaneNavigationTarget::Commander
    );
    assert_ne!(
        initial[(strip.x, strip.y + 1)].fg,
        preview[(strip.x, strip.y + 1)].fg,
        "the strip border highlights before Commander receives focus"
    );
    assert!(!app.commander.as_ref().unwrap().focused);
    assert_eq!(app.last_cursor, None);
}
