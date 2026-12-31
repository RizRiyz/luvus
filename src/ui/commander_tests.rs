use super::*;

#[test]
fn commander_editor_keeps_suffix_visible_after_mid_draft_caret() {
    let theme = Theme::quattro_rally();
    for (draft, cursor, width, expected) in [
        ("abcdef", 2, 4, ["› abcd", "  ef"]),
        ("ab\ncd", 1, 4, ["› ab", "  cd"]),
    ] {
        let (lines, caret_row, caret_column) =
            commander_editor_lines(draft, cursor, None, width, 2, &theme);
        let visible = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert_eq!(visible, expected, "draft: {draft:?}");
        assert_eq!((caret_row, caret_column), (0, cursor));
    }
}

#[test]
fn composer_gets_own_bottom_strip_and_is_private_to_active_view() {
    let _env = crate::persist::test_env("commander-projection");
    let (tx, _) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    let pane = app.layout().focus;
    let area = Rect::new(0, 0, 100, 30);
    let mut initial = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut initial, area), &mut app);
    let size = app.panes[&pane].size();
    let content = app.pane_content_rects.clone();

    app.open_commander();
    let commander = app.commander.as_mut().unwrap();
    commander.draft = "private prompt".into();
    commander.cursor = commander.draft.len();
    let mut active = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut active, area), &mut app);
    let row = app.last_pane_area.bottom() + 1;
    let active_line: String = (0..area.width).map(|x| active[(x, row)].symbol()).collect();
    assert!(active_line.contains("private prompt"));
    assert!(app.panes[&pane].size().1 < size.1);
    assert!(app.pane_content_rects[0].1.bottom() <= app.last_pane_area.bottom());
    assert_ne!(app.pane_content_rects, content);
    let strip = app.commander_area.expect("interactive strip hitbox");
    assert_eq!(strip.height, 5);
    assert!(app.last_cursor.is_some_and(|(_, y)| y >= strip.y));

    app.commander.as_mut().unwrap().focused = false;
    let mut unfocused = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut unfocused, area), &mut app);
    assert!(app.last_cursor.is_none_or(|(_, y)| y < strip.y));

    let mut passive = Buffer::empty(area);
    render_projection(&mut RenderTarget::new(&mut passive, area), &mut app);
    let passive_line: String = (0..area.width)
        .map(|x| passive[(x, row)].symbol())
        .collect();
    assert!(!passive_line.contains("private prompt"));
    assert!(app.commander.is_some());

    app.commander.as_mut().unwrap().focused = true;
    app.help_open = true;
    let mut help = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut help, area), &mut app);
    let help_line: String = (0..area.width).map(|x| help[(x, row)].symbol()).collect();
    assert!(!help_line.contains("private prompt"));
    assert!(app.last_cursor.is_none());
}

#[test]
fn commander_shared_seam_drag_resizes_without_covering_the_terminal() {
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

    let _env = crate::persist::test_env("commander-drag-height");
    let (tx, _) = std::sync::mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    app.open_commander();
    let area = Rect::new(0, 0, 100, 30);
    let mut initial = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut initial, area), &mut app);
    let strip = app.commander_area.unwrap();
    let pane_height = app.last_pane_area.height;
    let mouse = |kind, row| {
        crate::event::AppEvent::Mouse(MouseEvent {
            kind,
            column: strip.x + 2,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };
    app.handle_event(mouse(MouseEventKind::Down(MouseButton::Left), strip.y - 1));
    assert!(app.commander_resize);
    app.handle_event(mouse(MouseEventKind::Drag(MouseButton::Left), strip.y - 3));
    let mut grown = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut grown, area), &mut app);
    assert_eq!(app.commander_area.unwrap().height, strip.height + 3);
    assert_eq!(app.last_pane_area.height, pane_height - 3);
    app.handle_event(mouse(MouseEventKind::Drag(MouseButton::Left), 0));
    let mut clamped = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut clamped, area), &mut app);
    assert!(app.last_pane_area.height >= crate::layout::MIN_PANE);
    app.handle_event(mouse(MouseEventKind::Up(MouseButton::Left), 0));
    assert!(!app.commander_resize);

    let grown_strip = app.commander_area.unwrap();
    app.handle_event(mouse(
        MouseEventKind::Down(MouseButton::Left),
        grown_strip.y,
    ));
    assert!(app.commander_resize, "Commander border is also draggable");
    app.handle_event(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        grown_strip.bottom() - 1,
    ));
    let mut shrunk = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut shrunk, area), &mut app);
    assert_eq!(
        app.commander_area.unwrap().height,
        crate::app::COMMANDER_DEFAULT_HEIGHT,
        "dragging cannot shrink the composer below its default height"
    );
    app.handle_event(mouse(MouseEventKind::Up(MouseButton::Left), 0));

    let bottom = app.commander_area.unwrap().bottom();
    app.handle_event(mouse(MouseEventKind::Down(MouseButton::Left), bottom - 1));
    assert!(
        !app.commander_resize,
        "only the shared seam starts a resize"
    );
    let resized_height = app.commander_area.unwrap().height;
    app.open_commander();
    app.open_commander();
    let mut reopened = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut reopened, area), &mut app);
    assert_eq!(app.commander_area.unwrap().height, resized_height);
}

#[test]
fn commander_multiline_caret_and_text_share_the_visible_editor_rows() {
    let _env = crate::persist::test_env("commander-multiline-render");
    let (tx, _) = std::sync::mpsc::channel();
    let mut app = App::new(50, 20, tx).unwrap();
    app.open_commander();
    let commander = app.commander.as_mut().unwrap();
    commander.draft = "@p1 first line\nsecond line".into();
    commander.cursor = commander.draft.len();
    let area = Rect::new(0, 0, 50, 20);
    let mut buffer = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut buffer, area), &mut app);
    let strip = app.commander_area.unwrap();
    let first: String = (0..area.width)
        .map(|x| buffer[(x, strip.y + 1)].symbol())
        .collect();
    let second: String = (0..area.width)
        .map(|x| buffer[(x, strip.y + 2)].symbol())
        .collect();
    assert!(first.contains("first line"));
    assert!(second.contains("second line"));
    assert_eq!(app.last_cursor.unwrap().1, strip.y + 2);

    let commander = app.commander.as_mut().unwrap();
    commander.draft = format!("@p1 {}", "x".repeat(120));
    commander.cursor = commander.draft.len();
    let mut wrapped = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut wrapped, area), &mut app);
    let final_row: String = (0..area.width)
        .map(|x| wrapped[(x, strip.y + 2)].symbol())
        .collect();
    assert!(final_row.contains("xxx"));
    assert_eq!(app.last_cursor.unwrap().1, strip.y + 2);
}

#[test]
fn commander_slash_picker_previews_actions_and_filters_prefixes() {
    let _env = crate::persist::test_env("commander-slash-picker-render");
    let (tx, _) = std::sync::mpsc::channel();
    let mut app = App::new(100, 32, tx).unwrap();
    app.open_commander();
    let area = Rect::new(0, 0, 100, 32);
    let commander = app.commander.as_mut().unwrap();
    commander.draft = "/".into();
    commander.cursor = 1;
    let mut buffer = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut buffer, area), &mut app);
    let strip = app.commander_area.unwrap();
    let (bounds, _) = crate::commander::slash_popup_layout(
        strip,
        app.last_pane_area.y,
        crate::commander::SLASH_ACTIONS.len(),
    )
    .unwrap();
    assert_eq!(bounds.x, strip.x);
    assert_eq!(bounds.width, strip.width);
    assert_eq!(buffer[(bounds.x, bounds.y)].symbol(), "┌");
    assert_eq!(buffer[(bounds.right() - 1, bounds.y)].symbol(), "┐");
    let popup: String = (app.last_pane_area.y..strip.y)
        .flat_map(|y| (0..area.width).map(move |x| (x, y)))
        .map(|position| buffer[position].symbol())
        .collect();
    for action in ["/focus", "/split", "/automation", "/files"] {
        assert!(popup.contains(action), "missing {action} from slash picker");
    }
    assert!(popup.contains("Focus an exact location"));

    let commander = app.commander.as_mut().unwrap();
    commander.draft = "/au".into();
    commander.cursor = 3;
    let mut filtered = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut filtered, area), &mut app);
    let popup: String = (app.last_pane_area.y..strip.y)
        .flat_map(|y| (0..area.width).map(move |x| (x, y)))
        .map(|position| filtered[position].symbol())
        .collect();
    assert!(popup.contains("/automation"));
    assert!(!popup.contains("/focus"));

    app.commander.as_mut().unwrap().focused = false;
    let mut unfocused = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut unfocused, area), &mut app);
    let popup: String = (app.last_pane_area.y..strip.y)
        .flat_map(|y| (0..area.width).map(move |x| (x, y)))
        .map(|position| unfocused[position].symbol())
        .collect();
    assert!(!popup.contains("/automation"));
}

#[test]
fn commander_slash_picker_scrolls_the_selected_row_into_a_short_viewport() {
    let _env = crate::persist::test_env("commander-slash-picker-scroll-render");
    let (tx, _) = std::sync::mpsc::channel();
    let mut app = App::new(80, 20, tx).unwrap();
    app.open_commander();
    let theme = app.theme.clone();
    let commander = app.commander.as_mut().unwrap();
    commander.draft = "/".into();
    commander.cursor = 1;
    commander.slash_selection = Some(8);
    let area = Rect::new(0, 0, 80, 20);
    let strip = Rect::new(2, 15, 76, 4);
    let (popup, visible) = crate::commander::slash_popup_layout(strip, 10, 9).unwrap();
    assert_eq!(visible, 2);
    let mut buffer = Buffer::empty(area);
    draw_commander_slash_preview(
        &mut RenderTarget::new(&mut buffer, area),
        strip,
        10,
        commander,
        &crate::i18n::EN,
        &theme,
    );
    let shown: String = (popup.y..popup.bottom())
        .flat_map(|y| (popup.x..popup.right()).map(move |x| (x, y)))
        .map(|position| buffer[position].symbol())
        .collect();
    assert!(shown.contains("/files"));
    assert!(shown.contains("/diff"));
    assert!(!shown.contains("/focus"));
    assert!(shown.contains("↑"));
    assert!(shown.contains("9/9"));
}

#[test]
fn commander_clipboard_images_render_as_markers_without_changing_delivery_text() {
    let _env = crate::persist::test_env("commander-image-marker");
    let (tx, _) = std::sync::mpsc::channel();
    let mut app = App::new(100, 24, tx).unwrap();
    app.open_commander();
    let png =
        crate::clipboard_image::encode_rgba_png(1, 1, |_, _| [1, 2, 3, 255]).expect("valid png");
    let first = crate::clipboard_image::stage_png(&png).expect("first image");
    let second = crate::clipboard_image::stage_png(&png).expect("second image");
    assert!(app.handle_event(crate::event::AppEvent::PasteImage(first.clone())));
    assert!(app.commander_paste(" then "));
    assert!(app.handle_event(crate::event::AppEvent::PasteImage(second.clone())));
    let commander = app.commander.as_ref().unwrap();
    assert!(commander
        .draft
        .contains(&first.to_string_lossy().to_string()));
    assert!(commander
        .draft
        .contains(&second.to_string_lossy().to_string()));
    let (shown, cursor, _) = commander_display_draft(
        &commander.draft,
        commander.cursor,
        None,
        &commander.staged_images,
    );
    assert!(shown.contains("[Image #1] then [Image #2]"));
    assert!(!shown.contains("luvus-image-"));
    assert_eq!(cursor, shown.len());

    let area = Rect::new(0, 0, 100, 24);
    let mut buffer = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut buffer, area), &mut app);
    let strip = app.commander_area.unwrap();
    let editor: String = (strip.y + 1..strip.bottom() - 1)
        .flat_map(|y| (0..area.width).map(move |x| (x, y)))
        .map(|position| buffer[position].symbol())
        .collect();
    assert!(editor.contains("[Image #1] then [Image #2]"));
    assert!(!editor.contains("luvus-image-"));
    assert!(app
        .last_cursor
        .is_some_and(|(_, y)| y > strip.y && y < strip.bottom()));
}

#[test]
fn commander_image_marker_maps_selection_to_the_visible_token() {
    let path = PathBuf::from("/private/clipboard-images/luvus-image-test.png");
    let path_text = path.to_string_lossy();
    let draft = format!("before {path_text} after");
    let start = draft.find(path_text.as_ref()).unwrap();
    let end = start + path_text.len();
    let (shown, cursor, selection) =
        commander_display_draft(&draft, end, Some(start + 1..end - 1), &[path]);
    assert_eq!(shown, "before [Image #1] after");
    assert_eq!(cursor, "before [Image #1]".len());
    assert_eq!(selection.unwrap(), "before ".len()..cursor);
}

#[test]
fn commander_read_preview_uses_extra_rows_without_covering_the_editor_or_footer() {
    let _env = crate::persist::test_env("commander-read-preview");
    let (tx, _) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.open_commander();
    app.commander_height = 12;
    let commander = app.commander.as_mut().unwrap();
    commander.draft = "/read @p1".into();
    commander.cursor = commander.draft.len();
    commander.read_output = Some(vec!["first output".into(), "latest output".into()]);
    commander.receipt = Some("p1 · 2 lines · PgUp/PgDn".into());

    let area = Rect::new(0, 0, 80, 24);
    let mut buffer = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut buffer, area), &mut app);
    let strip = app.commander_area.unwrap();
    let row = |y| -> String { (0..area.width).map(|x| buffer[(x, y)].symbol()).collect() };
    assert!(row(strip.y + 1).contains("/read @p1"));
    assert!(row(strip.y + 2).contains("first output"));
    assert!(row(strip.y + 3).contains("latest output"));
    assert!(row(strip.bottom() - 2).contains("PgUp/PgDn"));
}
