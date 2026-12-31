use super::*;

#[test]
fn secondary_viewport_preserves_active_bar_geometry_and_popup() {
    let _env = crate::persist::test_env("bar-projection");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    let hit = crate::bar::BarHit {
        key: crate::bar::BarWidgetKey::new("module", "status"),
        segment: 0,
        rect: Rect::new(90, 29, 4, 1),
        action: "open".into(),
        value: Some("active".into()),
    };
    app.bar.hits = vec![hit.clone()];
    app.bar.overflow = Some(crate::bar::OverflowPopup {
        region: crate::bar::BarRegion::BottomRight,
        keys: vec!["module:hidden".into()],
        rect: Rect::new(70, 20, 24, 6),
    });
    let expected_popup = app.bar.overflow.as_ref().unwrap().rect;

    let area = Rect::new(0, 0, 60, 20);
    let mut buffer = Buffer::empty(area);
    let mut target = RenderTarget::new(&mut buffer, area);
    render_projection(&mut target, &mut app);

    assert_eq!(app.bar.hits, vec![hit]);
    assert_eq!(app.bar.overflow.as_ref().unwrap().rect, expected_popup);
}

#[test]
fn mobile_projection_does_not_leak_profile_or_mobile_hits() {
    let _env = crate::persist::test_env("mobile-projection");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.config.layout.mobile_width = 80;
    app.open_switcher();

    let desktop_area = Rect::new(0, 0, 120, 40);
    let mut desktop_buffer = Buffer::empty(desktop_area);
    let mut desktop = RenderTarget::new(&mut desktop_buffer, desktop_area);
    render_into(&mut desktop, &mut app);
    assert!(!app.compact);
    assert!(app.switcher_close_rect.is_none());
    let desktop_content = app.pane_content_rects.clone();
    let focus = app.layout().focus;
    let pty_size = app.panes[&focus].size();

    let phone_area = Rect::new(0, 0, 79, 35);
    let mut phone_buffer = Buffer::empty(phone_area);
    let mut phone = RenderTarget::new(&mut phone_buffer, phone_area);
    render_projection(&mut phone, &mut app);

    assert!(
        !app.compact,
        "passive phone projection cannot replace desktop profile"
    );
    assert!(app.switcher_close_rect.is_none());
    assert_eq!(app.pane_content_rects, desktop_content);
    assert_eq!(app.panes[&focus].size(), pty_size);
}
