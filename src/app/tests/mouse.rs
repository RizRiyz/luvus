use super::*;

#[test]
fn click_focuses_pane() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.handle_event(key(' ', KeyModifiers::CONTROL));
    app.handle_event(key('v', KeyModifiers::NONE)); // split → 2 panes
    let leaves = app.layout().leaves();
    let (a, b) = (leaves[0], leaves[1]);
    assert_eq!(app.layout().focus, b); // new pane focused after split

    // Simulate the render having recorded pane hitboxes.
    app.active_frame.pane_rects = vec![(a, Rect::new(0, 0, 10, 10)), (b, Rect::new(10, 0, 10, 10))];
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 3,
        row: 3,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(app.layout().focus, a); // click in pane a focuses it
}

#[test]
fn text_modal_swallowing_a_click_does_not_close_bar_overflow() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

    let _env = crate::persist::test_env("modal-before-bar");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    app.worktree_prompt = Some(String::new());
    app.bar.overflow = Some(crate::bar::OverflowPopup {
        region: crate::bar::BarRegion::BottomRight,
        keys: vec![crate::bar::CORE_RUNTIME.to_string()],
        rect: Rect::new(60, 20, 10, 3),
    });
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    }));

    assert!(app.worktree_prompt.is_some());
    assert!(
        app.bar.overflow.is_some(),
        "the modal owns the click before hidden bar hit targets"
    );
}

#[test]
fn mouse_drag_resizes_pane_and_content_press_still_selects() {
    let _env = crate::persist::test_env("pane-resize-mouse");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.run_cmd(crate::app::keys::Cmd::SplitRight); // two side-by-side panes
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    let area = app.active_frame.pane_area;
    let divs = app.layout().dividers(area);
    assert_eq!(divs.len(), 1, "one vertical divider");
    let line = divs[0].line;
    let leaves = app.layout().leaves();
    let left = leaves[0];
    let width = |app: &App, id| {
        app.layout()
            .panes(area)
            .into_iter()
            .find(|p| p.id == id)
            .unwrap()
            .rect
            .width
    };
    let before = width(&app, left);

    let mouse = |kind, col, row| MouseEvent {
        kind,
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    };
    // Grab the divider and drag it 20 cells left.
    assert!(app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        line,
        area.y + 2,
    ))));
    assert!(app.resize_drag.is_some(), "grabbed the divider");
    let target = line.saturating_sub(20);
    assert!(app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        target,
        area.y + 2,
    ))));
    assert!(app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Up(MouseButton::Left),
        target,
        area.y + 2,
    ))));
    assert!(app.resize_drag.is_none(), "released the drag");
    assert!(
        width(&app, left) < before,
        "left pane narrowed: {before} -> {}",
        width(&app, left)
    );

    // A press deep inside a pane's content still starts a selection (no
    // regression): re-render so content rects reflect the new geometry.
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let right = *app.layout().leaves().last().unwrap();
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == right)
        .map(|(_, r)| *r)
        .expect("right pane content rect");
    assert!(app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        content.x + 3,
        content.y + 3,
    ))));
    assert!(app.resize_drag.is_none(), "content press is not a resize");
    assert!(app.selection.is_some(), "content press starts a selection");
    assert!(app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        content.x + 7,
        content.y + 3,
    ))));
}

#[test]
fn clicking_another_pane_keeps_the_scrolled_pane_at_its_position() {
    let _env = crate::persist::test_env("scroll-focus-keeps-position");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::Terminal;
    use std::sync::{Arc, Mutex};

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.run_cmd(crate::app::keys::Cmd::SplitRight);
    let leaves = app.layout().leaves();
    let (left, right) = (leaves[0], leaves[1]);

    // Give the left pane deterministic history. Its real shell reader keeps
    // its old engine, so it cannot race this viewport assertion.
    let (response_tx, _response_rx) = std::sync::mpsc::channel();
    app.panes.get_mut(&left).unwrap().engine = Arc::new(Mutex::new(
        crate::terminal::vt::alacritty::AlacrittyEngine::new(
            60,
            38,
            response_tx,
            crate::config::SCROLLBACK_BYTES_DEFAULT,
        ),
    ));
    if let Some(pane) = app.panes.get(&left) {
        let mut engine = pane.engine.lock().unwrap();
        for i in 0..200 {
            engine.advance(format!("history {i}\r\n").as_bytes());
        }
    }

    app.layout_mut().focus = left;
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let rect = |app: &App, id| {
        app.active_frame
            .pane_content_rects
            .iter()
            .find(|(pane, _)| *pane == id)
            .map(|(_, rect)| *rect)
            .unwrap()
    };
    let left_rect = rect(&app, left);
    let right_rect = rect(&app, right);
    let mouse = |kind, rect: Rect| {
        AppEvent::Mouse(MouseEvent {
            kind,
            column: rect.x + 2,
            row: rect.y + 2,
            modifiers: KeyModifiers::NONE,
        })
    };

    assert!(app.handle_event(mouse(MouseEventKind::ScrollUp, left_rect)));
    let stopped_at = app.panes.get(&left).unwrap().scroll_state().0;
    assert!(stopped_at > 0, "the left pane is stopped in its history");
    assert_eq!(app.scroll_pane, Some(left));

    assert!(app.handle_event(mouse(MouseEventKind::Down(MouseButton::Left), right_rect,)));
    assert_eq!(
        app.layout().focus,
        right,
        "the click focuses the right pane"
    );
    assert!(
        app.scroll_pane.is_none(),
        "the old pane no longer owns keyboard scroll mode"
    );
    assert_eq!(
        app.panes.get(&left).unwrap().scroll_state().0,
        stopped_at,
        "focus leaves the left viewport exactly where the user stopped"
    );

    assert!(!app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
    ))));
    assert_eq!(app.layout().focus, right);
    assert_eq!(
        app.panes.get(&left).unwrap().scroll_state().0,
        stopped_at,
        "typing in the right pane cannot snap the left pane to live"
    );
}

/// Tapping a split pane's ⤢ button zooms it to fullscreen, and tapping again
/// restores the split — the touch-reachable equivalent of `Ctrl+Space z`
/// (docs/18), so a phone with no keyboard can still expand a pane.
#[test]
fn tapping_the_zoom_button_toggles_fullscreen() {
    let _env = crate::persist::test_env("pane-zoom-tap");
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.run_cmd(crate::app::keys::Cmd::SplitRight); // two side-by-side panes
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert_eq!(app.layout().len(), 2);
    assert!(!app.zoomed);

    // The focused pane shows a zoom button (the split panes are wide enough).
    let z = app
        .active_frame
        .pane_zoom_rect
        .expect("focused pane has a ⤢ button");
    let tap = |app: &mut App, r: Rect| {
        app.handle_event(crate::event::AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x + 1,
            row: r.y,
            modifiers: KeyModifiers::NONE,
        }));
    };
    tap(&mut app, z);
    assert!(app.zoomed, "tapping ⤢ zoomed the pane");

    // Zoomed: only one pane renders, and its button now restores the split.
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let z2 = app
        .active_frame
        .pane_zoom_rect
        .expect("the zoomed pane keeps its button");
    tap(&mut app, z2);
    assert!(!app.zoomed, "tapping again restored the split");
}

/// The divider grab band must not reach into a pane's content.
///
/// `RESIZE_GRAB_TOL` is ±2 cells so the seam is comfortable to hit, but the
/// gap between panes is a single column — so the band used to overlap ~2
/// columns of each neighbour's terminal content. Because `begin_resize` runs
/// *before* selection and mouse-forwarding, a click a couple of cells from
/// the seam started a divider drag instead of reaching the pane: it stole
/// text selections and clicks meant for the agent underneath.
#[test]
fn resize_grab_zone_does_not_reach_into_pane_content() {
    let _env = crate::persist::test_env("resize-grab-content");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.run_cmd(crate::app::keys::Cmd::SplitRight); // two side-by-side panes
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert_eq!(app.layout().len(), 2);

    // Every cell that belongs to a pane's content must be the pane's, even
    // the columns hugging the seam that the ±2 tolerance used to swallow.
    let rects: Vec<Rect> = app
        .active_frame
        .pane_content_rects
        .iter()
        .map(|(_, r)| *r)
        .collect();
    assert_eq!(rects.len(), 2, "two content rects after the split");
    for rc in &rects {
        let mid = rc.y + rc.height / 2;
        for x in [rc.x, rc.right().saturating_sub(1)] {
            assert!(
                !app.begin_resize(x, mid),
                "clicking pane content at ({x},{mid}) must not grab a divider"
            );
            assert!(app.resize_drag.is_none());
            app.end_resize();
        }
    }

    // The seam itself is still grabbable: the gap/border column between the
    // two content rects belongs to no pane.
    let left = rects.iter().min_by_key(|r| r.x).unwrap();
    let right = rects.iter().max_by_key(|r| r.x).unwrap();
    let seam = (left.right() + right.x) / 2;
    let mid = left.y + left.height / 2;
    assert!(
        app.begin_resize(seam, mid),
        "the seam at ({seam},{mid}) still grabs the divider"
    );
    assert!(app.resize_drag.is_some(), "a drag started from the seam");
    app.end_resize();
}

#[test]
fn resize_yields_to_pane_close_button() {
    let _env = crate::persist::test_env("resize-close-x");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.run_cmd(crate::app::keys::Cmd::SplitDown); // two stacked panes; focus = bottom
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert_eq!(app.layout().len(), 2);

    // The focused (bottom) pane's close ✕ sits on the top border — which is
    // the horizontal divider. Clicking it must close the pane, not resize.
    let x = app
        .active_frame
        .pane_close_rect
        .expect("focused pane has a close button");
    let down = AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: x.x + 1,
        row: x.y,
        modifiers: KeyModifiers::NONE,
    });
    app.handle_event(down);
    assert!(app.resize_drag.is_none(), "✕ click did not grab a divider");
    assert_eq!(app.layout().len(), 1, "✕ click closed the pane");
}

/// On a stacked split the horizontal divider lands on the lower pane's top
/// border — the very row that holds its title, ⤢ zoom, and ✕ close. A resize
/// grab must yield to all of that chrome (not just ✕), or those controls are
/// unclickable; the non-chrome part of the seam must still grab the divider.
#[test]
fn resize_yields_to_pane_title_and_zoom_but_still_grabs_the_seam() {
    let _env = crate::persist::test_env("resize-title-zoom");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.run_cmd(crate::app::keys::Cmd::SplitDown); // two stacked panes; focus = bottom
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert_eq!(app.layout().len(), 2);

    // The focused (bottom) pane's chrome all sits on its top border = the
    // divider row. Every piece must yield to the click, not grab a resize.
    let zoom = app
        .active_frame
        .pane_zoom_rect
        .expect("focused pane has a ⤢ zoom button");
    let (_, title) = *app
        .active_frame
        .pane_title_rects
        .iter()
        .max_by_key(|(_, rc)| rc.y) // the lower pane's title
        .expect("the lower pane has a title strip");
    for (name, rc) in [("zoom", zoom), ("title", title)] {
        assert!(
            !app.begin_resize(rc.x + 1, rc.y),
            "clicking the {name} must not grab the divider"
        );
        assert!(app.resize_drag.is_none(), "{name}: no resize started");
        app.end_resize();
    }

    // The bare middle of the same border row (between the title and the
    // buttons) is not chrome, so it still grabs the divider to resize.
    let divider_row = zoom.y;
    let bare = 60u16; // mid-width: past the title, before the right-edge buttons
    assert!(
        !app.on_pane_chrome(bare, divider_row),
        "the chosen seam cell is genuinely not chrome"
    );
    assert!(
        app.begin_resize(bare, divider_row),
        "the non-chrome seam at ({bare},{divider_row}) still grabs the divider"
    );
    assert!(app.resize_drag.is_some(), "a drag started from the seam");
    app.end_resize();
}

/// End-to-end through the real mouse pipeline (`handle_event`), the user's
/// exact report: on a stacked split, clicking the bottom pane's title focuses
/// it, clicking its ⤢ zoom toggles zoom, and clicking its content focuses it.
/// None of them get eaten by a divider resize.
#[test]
fn stacked_bottom_pane_title_zoom_and_body_are_all_clickable() {
    let _env = crate::persist::test_env("stacked-clickable");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let top = app.layout().focus;
    app.run_cmd(crate::app::keys::Cmd::SplitDown); // bottom pane, now focused
    let bottom = app.layout().focus;
    assert_ne!(top, bottom);
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    let render = |app: &mut App, term: &mut Terminal<TestBackend>| {
        term.draw(|f| crate::ui::render(f, app)).unwrap();
    };
    let click = |app: &mut App, x: u16, y: u16| {
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }));
    };
    render(&mut app, &mut term);

    // 1. The ⤢ zoom button on the bottom pane's top border toggles zoom.
    let zoom = app
        .active_frame
        .pane_zoom_rect
        .expect("bottom pane has a ⤢ button");
    click(&mut app, zoom.x + 1, zoom.y);
    assert!(app.zoomed, "clicking ⤢ zoomed the split");
    assert!(app.resize_drag.is_none(), "⤢ did not start a resize");
    app.zoomed = false;
    render(&mut app, &mut term);

    // 2. The title strip focuses its pane without opening an overlay.
    let (_, title) = *app
        .active_frame
        .pane_title_rects
        .iter()
        .max_by_key(|(_, rc)| rc.y)
        .expect("bottom pane has a title strip");
    app.layout_mut().focus = top;
    click(&mut app, title.x + 1, title.y);
    assert_eq!(app.layout().focus, bottom, "title click focused its pane");
    assert!(app.cmd_inspect.is_none(), "title click opened no overlay");
    assert!(app.resize_drag.is_none(), "title did not start a resize");
    render(&mut app, &mut term);

    // 3. Focus the top pane, then a click in the bottom pane's *body* focuses
    //    it back — the pane is clickable, not blocked by the divider band.
    app.layout_mut().focus = top;
    let body = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == bottom)
        .map(|(_, r)| *r)
        .expect("bottom pane has a content rect");
    // A cell near the top of the body, inside the ±2 divider band — the case
    // most likely to be wrongly swallowed.
    click(&mut app, body.x + 2, body.y);
    assert_eq!(
        app.layout().focus,
        bottom,
        "a click in the bottom pane body focused it"
    );
    assert!(
        app.resize_drag.is_none(),
        "body click did not start a resize"
    );
}
