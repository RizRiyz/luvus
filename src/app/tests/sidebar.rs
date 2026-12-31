use super::*;

#[test]
fn dragging_the_left_sidebar_edge_resizes_and_persists() {
    let _env = crate::persist::test_env("sidebar-edge-drag");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    let seam = app
        .active_frame
        .left_seam
        .expect("left sidebar is shown, so it has a seam");
    let before = app.sidebars.left.width;

    let mouse = |kind, col, row| MouseEvent {
        kind,
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    };
    // Grab the seam and drag it 6 columns to the right (wider).
    assert!(app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        seam.x,
        seam.y + 3,
    ))));
    assert_eq!(
        app.sidebar_resize,
        Some(Side::Left),
        "grabbed the left sidebar edge"
    );
    assert!(app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        seam.x + 6,
        seam.y + 3,
    ))));
    assert!(app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Up(MouseButton::Left),
        seam.x + 6,
        seam.y + 3,
    ))));
    assert!(app.sidebar_resize.is_none(), "released the drag");
    assert_eq!(
        app.sidebars.left.width,
        before + 6,
        "the left sidebar widened by the drag distance"
    );
    // Released width is persisted for the next launch.
    app.flush_config_for_test(&_rx);
    assert_eq!(
        crate::config::load().sidebars.unwrap().left.width,
        before + 6,
        "the new width was written to config"
    );
}

#[test]
fn sidebar_drag_clamps_and_never_crushes_the_content() {
    let _env = crate::persist::test_env("sidebar-edge-clamp");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let seam = app.active_frame.left_seam.unwrap();

    let mouse = |kind, col, row| MouseEvent {
        kind,
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        seam.x,
        seam.y + 3,
    )));
    // Drag far past the right edge: width caps at MAX, never eats the content.
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        119,
        seam.y + 3,
    )));
    assert!(
        app.sidebars.left.width <= SIDEBAR_WIDTH_MAX,
        "width never exceeds the max ({} > {SIDEBAR_WIDTH_MAX})",
        app.sidebars.left.width
    );
    assert!(
        120 - app.sidebars.left.width >= 24,
        "the content keeps at least 24 columns"
    );
    // Drag hard left: width floors at MIN rather than collapsing to nothing.
    app.handle_event(AppEvent::Mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        0,
        seam.y + 3,
    )));
    assert_eq!(
        app.sidebars.left.width, SIDEBAR_WIDTH_MIN,
        "a leftward drag floors at the minimum, not zero (closing is the chevron's job)"
    );
}

#[test]
fn a_pane_click_does_not_start_a_sidebar_resize() {
    let _env = crate::persist::test_env("sidebar-edge-nopane");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let pane = app.active_frame.pane_area;

    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: pane.x + 5,
        row: pane.y + 5,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(
        app.sidebar_resize.is_none(),
        "a click inside a pane never grabs the sidebar edge"
    );
}

#[test]
fn pane_content_edge_starts_selection_instead_of_sidebar_resize() {
    let _env = crate::persist::test_env("sidebar-edge-selection");
    use crate::event::AppEvent;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    let pane = app.layout().focus;
    // The live shell reader keeps its original engine, away from this fixture.
    let (response_tx, _response_rx) = std::sync::mpsc::channel();
    app.panes.get_mut(&pane).unwrap().engine = std::sync::Arc::new(std::sync::Mutex::new(
        crate::terminal::vt::alacritty::AlacrittyEngine::new(
            120,
            40,
            response_tx,
            crate::config::SCROLLBACK_BYTES_DEFAULT,
        ),
    ));
    app.panes
        .get(&pane)
        .expect("focused pane exists")
        .engine
        .lock()
        .expect("terminal engine lock")
        .advance(b"\x1b[H\x1b[2Jedge");
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let seam = app
        .active_frame
        .left_seam
        .expect("visible left sidebar has a seam");
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("focused pane has a content rect");
    assert!(
        content.x > seam.x,
        "the first content column is on the pane side of the rule"
    );

    let mouse = |kind, column| {
        AppEvent::Mouse(MouseEvent {
            kind,
            column,
            row: content.y,
            modifiers: KeyModifiers::NONE,
        })
    };
    app.handle_event(mouse(MouseEventKind::Down(MouseButton::Left), content.x));

    assert!(
        app.sidebar_resize.is_none(),
        "pane content must not begin a sidebar resize"
    );
    assert!(
        app.selection.is_some(),
        "the first content column begins text selection"
    );
    app.handle_event(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        content.x + 3,
    ));
    app.handle_event(mouse(MouseEventKind::Up(MouseButton::Left), content.x + 3));
    assert_eq!(app.pending_clipboard.as_deref(), Some("edge"));
}

#[test]
fn only_the_rendered_sidebar_rules_resize_and_highlight() {
    let _env = crate::persist::test_env("sidebar-exact-resize-rule");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.move_dock(&DockKind::Agents, Side::Right);
    app.sidebars.right.visible = true;
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    let pane = app.layout().focus;
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("focused pane has a content rect");
    let row = content.y + 1;
    let left = app.active_frame.left_seam.expect("left rule is rendered");
    let right = app.active_frame.right_seam.expect("right rule is rendered");
    let cases = [
        (Side::Left, left.x, left.x + 1, content.x),
        (
            Side::Right,
            right.x,
            right.x.saturating_sub(1),
            content.right().saturating_sub(1),
        ),
    ];

    for (side, rule, pane_border, content_edge) in cases {
        app.update_hover_sidebar(rule, row);
        assert_eq!(app.hover_sidebar, Some(side), "{side:?} rule highlights");
        assert!(
            app.begin_sidebar_resize(rule, row),
            "{side:?} rule begins resizing"
        );
        assert_eq!(app.sidebar_resize, Some(side));
        app.end_sidebar_resize();

        for column in [pane_border, content_edge] {
            app.update_hover_sidebar(column, row);
            assert_eq!(
                app.hover_sidebar, None,
                "{side:?} pane column {column} does not highlight the sidebar rule"
            );
            assert!(
                !app.begin_sidebar_resize(column, row),
                "{side:?} pane column {column} does not begin sidebar resizing"
            );
        }
    }
}

/// Stability guard for the whole dock system (docs/29): whatever a dock — a
/// built-in *or* a user module dock — leaves in the app's click geometry, one
/// frame where that dock isn't drawn (its sidebar hidden) must zero it, so no
/// stale rect can fire under a widened pane area or a relocated dock. This is
/// Weights are only trusted when they still describe the mounted docks.
/// A dock added or removed since, or a zero that would collapse one to
/// nothing, falls back to an even split rather than to a broken sidebar.
#[test]
fn stale_or_degenerate_dock_weights_fall_back_to_an_even_split() {
    let mut side = SideState {
        visible: true,
        width: 30,
        docks: vec![DockKind::Workspaces, DockKind::Agents],
        weights: vec![3, 1],
    };
    assert_eq!(side.dock_weights(), vec![3, 1], "a matching set is used");

    side.docks.push(DockKind::Files);
    assert_eq!(
        side.dock_weights(),
        vec![1, 1, 1],
        "a dock was mounted since; the stale pair is discarded"
    );

    side.weights = vec![1, 0, 1];
    assert_eq!(
        side.dock_weights(),
        vec![1, 1, 1],
        "a zero would collapse a dock to nothing"
    );
}

/// Removing a dock drops the weight at the same index; a config round-trip
/// keeps that identity mapping instead of truncating positionally.
#[test]
fn removing_a_dock_keeps_sibling_weights_and_round_trips() {
    let mut side = SideState {
        visible: true,
        width: 30,
        docks: vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files],
        weights: vec![5, 3, 2],
    };
    side.remove_dock(&DockKind::Agents);
    assert_eq!(
        side.docks,
        vec![DockKind::Workspaces, DockKind::Files],
        "the middle dock is gone"
    );
    assert_eq!(side.weights, vec![5, 2], "its neighbours keep their shares");

    let loaded = SideState::from_config(&side.to_config());
    assert_eq!(loaded.docks, side.docks);
    assert_eq!(loaded.weights, side.weights);
}

/// A persisted weight list of the wrong length is discarded, not truncated
/// onto whichever docks happen to remain.
#[test]
fn from_config_discards_a_weight_list_of_the_wrong_length() {
    let cfg = crate::config::SideConfig {
        visible: true,
        width: 30,
        docks: vec!["workspaces".into(), "agents".into()],
        dock_weights: vec![5, 3, 2],
    };
    let side = SideState::from_config(&cfg);
    assert!(
        side.weights.is_empty(),
        "stale weights are not kept: {:?}",
        side.weights
    );
    assert_eq!(
        side.dock_weights(),
        vec![1, 1],
        "the even-split fallback applies"
    );
}

/// A newly mounted dock on a weighted side gets the rounded average of the
/// existing shares, not a leftover sliver.
#[test]
fn mounting_a_dock_appends_the_rounded_average_weight() {
    let mut side = SideState {
        visible: true,
        width: 30,
        docks: vec![DockKind::Workspaces, DockKind::Agents],
        weights: vec![5, 3],
    };
    side.push_dock(DockKind::Files);
    assert_eq!(
        side.docks,
        vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files]
    );
    assert_eq!(
        side.weights,
        vec![5, 3, 4],
        "the new dock gets round((5+3)/2) = 4"
    );
}

/// Moving a dock to the other side keeps the source weights aligned with
/// the docks that stayed, and the destination receives the dock without
/// inheriting a positional leftover.
#[test]
fn move_dock_keeps_remaining_weights_aligned_on_both_sides() {
    let _env = crate::persist::test_env("dock-move-weights");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files];
    app.sidebars.left.weights = vec![5, 3, 2];
    app.sidebars.right.docks = Vec::new();
    app.sidebars.right.weights = Vec::new();

    assert!(app.move_dock(&DockKind::Agents, Side::Right));
    assert_eq!(
        app.sidebars.left.docks,
        vec![DockKind::Workspaces, DockKind::Files]
    );
    assert_eq!(
        app.sidebars.left.weights,
        vec![5, 2],
        "source keeps the weights of the docks that stayed"
    );
    assert_eq!(app.sidebars.right.docks, vec![DockKind::Agents]);
    assert!(
        app.sidebars.right.weights.is_empty(),
        "empty destination stays on the even-split fallback: {:?}",
        app.sidebars.right.weights
    );
    assert_eq!(app.sidebars.right.dock_weights(), vec![1]);
}

/// Moving a dock onto the side it already occupies is the documented
/// no-op: its position in the stack and its share must both survive.
#[test]
fn move_dock_onto_its_own_side_keeps_order_and_weights() {
    let _env = crate::persist::test_env("dock-move-same-side");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files];
    app.sidebars.left.weights = vec![5, 3, 2];

    assert!(app.move_dock(&DockKind::Agents, Side::Left));
    assert_eq!(
        app.sidebars.left.docks,
        vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files],
        "the dock stays where it was, not at the bottom"
    );
    assert_eq!(
        app.sidebars.left.weights,
        vec![5, 3, 2],
        "its share is untouched"
    );
}

/// Dragging a divider moves the boundary between the two docks it separates
/// and leaves the rest of the sidebar alone. Neither side can be squeezed
/// past `MIN_DOCK_HEIGHT`, so a dock can always be grabbed back.
#[test]
fn dragging_a_dock_divider_trades_rows_between_its_pair_only() {
    let _env = crate::persist::test_env("dock-divider-drag");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 40, tx).unwrap();

    app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents];
    app.sidebars.left.weights = Vec::new();
    // Stand in for a frame: a 30-row sidebar whose chrome and blank row sit
    // above the dock body. The pair owns 27 rows (chrome plus the divider
    // itself take the rest); the rule sits at row 15.
    app.active_frame.left_seam = Some(Rect::new(29, 0, 1, 30));
    app.active_frame.dock_dividers = vec![(Side::Left, 0, 15)];

    app.dock_resize = Some((Side::Left, 0));
    app.update_dock_resize(10, 22);
    let weights = app.sidebars.left.weights.clone();
    assert_eq!(weights.len(), 2);
    assert!(
        weights[0] > weights[1],
        "dragging down grows the upper dock: {weights:?}"
    );
    assert_eq!(
        weights[0] + weights[1],
        30 - crate::ui::SIDEBAR_CHROME_ROWS - 1,
        "the pair's combined rows are conserved"
    );

    // Far past the top: the upper dock stops at the floor instead of vanishing.
    app.update_dock_resize(10, 0);
    assert_eq!(
        app.sidebars.left.weights[0], MIN_DOCK_HEIGHT,
        "the upper dock keeps its floor"
    );
    // ...and the other one never falls under it either.
    assert!(
        app.sidebars.left.weights[1] >= MIN_DOCK_HEIGHT,
        "the lower dock keeps its floor too: {:?}",
        app.sidebars.left.weights
    );
}

/// A pair with fewer rows than two floors cannot be split without pushing
/// one dock under the minimum, so the drag must decline rather than
/// produce a dock the user can no longer grab.
#[test]
fn a_pair_too_small_for_two_floors_refuses_the_drag() {
    let _env = crate::persist::test_env("dock-divider-too-small");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 40, tx).unwrap();

    app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents];
    app.sidebars.left.weights = Vec::new();
    // Five rows for two docks: 2 * MIN_DOCK_HEIGHT would need six.
    app.active_frame.left_seam = Some(Rect::new(29, 0, 1, 5));
    app.active_frame.dock_dividers = vec![(Side::Left, 0, 2)];

    app.dock_resize = Some((Side::Left, 0));
    app.update_dock_resize(10, 4);
    assert!(
        app.sidebars.left.weights.is_empty(),
        "no split was written: {:?}",
        app.sidebars.left.weights
    );
}

/// Dragging a rendered divider by exactly one row must move that published
/// rule by one row, not jump, and must conserve the pair's combined height.
/// Fails while `dock_heights` measures from the seam origin (chrome rows
/// inflate the first dock) and passes once it starts at the dock body.
#[test]
fn dragging_a_rendered_dock_divider_by_one_row_moves_it_exactly_one_row() {
    let _env = crate::persist::test_env("dock-divider-one-row");
    use ratatui::{backend::TestBackend, Terminal};

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 40, tx).unwrap();
    app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents];
    app.sidebars.left.visible = true;
    app.sidebars.left.weights = Vec::new();

    let mut term = Terminal::new(TestBackend::new(80, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    let dy = app
        .active_frame
        .dock_dividers
        .iter()
        .find(|(side, _, _)| *side == Side::Left)
        .map(|(_, _, y)| *y)
        .expect("two stacked docks publish a left divider");
    let col = app
        .active_frame
        .left_seam
        .expect("left sidebar is shown")
        .x
        .saturating_sub(1);
    let sum_before: u16 = app.dock_heights(Side::Left).iter().sum();
    assert!(
        sum_before > 0,
        "rendered docks have a measurable pair: {:?}",
        app.dock_heights(Side::Left)
    );

    assert!(
        app.begin_dock_resize(col, dy),
        "the published divider is a hit target"
    );
    app.update_dock_resize(col, dy + 1);
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let down = app
        .active_frame
        .dock_dividers
        .iter()
        .find(|(side, _, _)| *side == Side::Left)
        .map(|(_, _, y)| *y)
        .expect("divider still published after a one-row drag down");
    assert_eq!(down, dy + 1, "the rule moved down by exactly one row");
    assert_eq!(
        app.dock_heights(Side::Left).iter().sum::<u16>(),
        sum_before,
        "the pair's combined rows are conserved after dragging down"
    );

    app.sidebars.left.weights = Vec::new();
    app.end_dock_resize();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let reset = app
        .active_frame
        .dock_dividers
        .iter()
        .find(|(side, _, _)| *side == Side::Left)
        .map(|(_, _, y)| *y)
        .expect("even split republishes a divider");
    assert_eq!(reset, dy, "clearing weights restores the original split");

    assert!(app.begin_dock_resize(col, dy));
    app.update_dock_resize(col, dy - 1);
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let up = app
        .active_frame
        .dock_dividers
        .iter()
        .find(|(side, _, _)| *side == Side::Left)
        .map(|(_, _, y)| *y)
        .expect("divider still published after a one-row drag up");
    assert_eq!(up, dy - 1, "the rule moved up by exactly one row");
    assert_eq!(
        app.dock_heights(Side::Left).iter().sum::<u16>(),
        sum_before,
        "the pair's combined rows are conserved after dragging up"
    );
}

/// Three stacked docks: dragging one divider must not resize the dock that
/// is not in the pair, the divider must follow the cursor by one row, and
/// a second render must not drift. Covers both dividers.
#[test]
fn dragging_one_of_three_dock_dividers_leaves_the_untouched_dock_still() {
    let _env = crate::persist::test_env("dock-divider-three");
    use ratatui::{backend::TestBackend, Terminal};

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 40, tx).unwrap();
    app.sidebars.left.docks = vec![DockKind::Workspaces, DockKind::Agents, DockKind::Files];
    app.sidebars.left.visible = true;
    app.sidebars.left.weights = Vec::new();

    let mut term = Terminal::new(TestBackend::new(80, 40)).unwrap();
    let col = {
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        app.active_frame
            .left_seam
            .expect("left sidebar is shown")
            .x
            .saturating_sub(1)
    };

    for index in 0..2 {
        app.sidebars.left.weights = Vec::new();
        app.end_dock_resize();
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        let before = app.dock_heights(Side::Left);
        assert_eq!(before.len(), 3, "three docks after even split: {before:?}");
        let dy = app
            .active_frame
            .dock_dividers
            .iter()
            .find(|(side, i, _)| *side == Side::Left && *i == index)
            .map(|(_, _, y)| *y)
            .unwrap_or_else(|| panic!("divider {index} is published"));
        let untouched = if index == 0 { 2 } else { 0 };

        assert!(
            app.begin_dock_resize(col, dy),
            "divider {index} is a hit target"
        );
        app.update_dock_resize(col, dy + 1);
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

        let after = app.dock_heights(Side::Left);
        assert_eq!(
            after[untouched], before[untouched],
            "divider {index}: dock {untouched} is not in the pair: before={before:?} after={after:?}"
        );
        assert_eq!(
            after[index].saturating_add(after[index + 1]),
            before[index].saturating_add(before[index + 1]),
            "divider {index}: the pair's rows are conserved: before={before:?} after={after:?}"
        );
        let moved = app
            .active_frame
            .dock_dividers
            .iter()
            .find(|(side, i, _)| *side == Side::Left && *i == index)
            .map(|(_, _, y)| *y)
            .unwrap_or_else(|| panic!("divider {index} still published after the drag"));
        assert_eq!(
            moved,
            dy + 1,
            "divider {index} followed the cursor by exactly one row"
        );

        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
        let again = app.dock_heights(Side::Left);
        assert_eq!(
            again, after,
            "divider {index}: a second render must not drift: {after:?} -> {again:?}"
        );
        let still = app
            .active_frame
            .dock_dividers
            .iter()
            .find(|(side, i, _)| *side == Side::Left && *i == index)
            .map(|(_, _, y)| *y)
            .unwrap_or_else(|| panic!("divider {index} still published after a second render"));
        assert_eq!(
            still, moved,
            "divider {index} must not walk on a second render"
        );
    }
}

/// the invariant the WORKSPACES-vs-FILES bug violated; it now covers every
/// dock geometry field at once, so a future dock can't reintroduce it.
#[test]
fn hidden_sidebar_zeroes_all_dock_geometry_including_module_docks() {
    let _env = crate::persist::test_env("dock-geometry-reset");
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    // Seed every dock's hit geometry with stale rects, as if each had drawn.
    let junk = Rect::new(0, 0, 40, 40);
    app.active_frame.workspaces_area = junk;
    app.active_frame.agents_area = junk;
    app.active_frame.files_area = junk;
    app.active_frame.file_tree_rects = vec![(0, junk)];
    app.active_frame.agents_filter_rects = vec![(true, junk)];
    app.active_frame.agents_elsewhere_rect = Some((app.layout().focus, junk));
    app.active_frame.module_dock_rects = vec![("example.buzz".into(), 0, junk)]; // a user module dock

    // Hide both sidebars so no dock draws this frame — the worst stale case.
    app.sidebars.left.visible = false;
    app.sidebars.right.visible = false;

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    assert_eq!(
        app.active_frame.workspaces_area,
        Rect::ZERO,
        "WORKSPACES area cleared"
    );
    assert_eq!(
        app.active_frame.agents_area,
        Rect::ZERO,
        "AGENTS area cleared"
    );
    assert_eq!(
        app.active_frame.files_area,
        Rect::ZERO,
        "FILES area cleared"
    );
    assert!(
        app.active_frame.file_tree_rects.is_empty(),
        "FILES row rects cleared"
    );
    assert!(
        app.active_frame.agents_filter_rects.is_empty(),
        "AGENTS filter cleared"
    );
    assert!(
        app.active_frame.agents_elsewhere_rect.is_none(),
        "AGENTS overflow line cleared"
    );
    assert!(
        app.active_frame.module_dock_rects.is_empty(),
        "user module dock rects cleared — a stale module dock can't fire"
    );
}

/// A module dock row shows the menu **it declared** (docs/52), and that menu
/// is a snapshot: a `ui.dock.push` while it is open — which pollers do on a
/// timer — cannot make a click run a different row's action.
#[test]
fn dock_row_menu_is_declared_per_row_and_survives_a_repaint() {
    let _env = crate::persist::test_env("dock-menu");
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    let row = |text: &str, value: &str, menu: Vec<DockRowMenuItem>| DockRow {
        text: text.into(),
        dot: None,
        tone: None,
        spans: Vec::new(),
        action: Some("select".into()),
        value: Some(value.into()),
        menu,
    };
    let item = |title: &str, action: &str, destructive: bool| DockRowMenuItem {
        title: title.into(),
        action: action.into(),
        value: None,
        destructive,
    };
    let board_menu = || {
        vec![
            item("Flash this board", "flash", false),
            item("", "", false), // divider
            item("Erase flash", "erase", true),
        ]
    };

    app.push_module_dock(
        "devices",
        Some("DEVICES".into()),
        Side::Left,
        vec![
            row("esp32s3", "/dev/ttyA", board_menu()),
            row("build", "build", Vec::new()), // a command row: no menu
        ],
    );

    // Rows in one dock differ: a device offers actions, a command offers
    // none. luvus cannot invent items for a row it does not understand, so
    // an undeclared menu opens nothing rather than an empty popup.
    app.open_dock_menu("devices", 1, 6, 6);
    assert!(app.dock_menu.is_none(), "row without a menu opens nothing");

    app.open_dock_menu("devices", 0, 6, 6);
    {
        let menu = app.dock_menu.as_ref().expect("declared menu opens");
        assert_eq!(menu.items.len(), 3);
        assert_eq!(menu.row_value.as_deref(), Some("/dev/ttyA"));
    }

    // A render fills the clickable rects.
    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert_eq!(app.active_frame.dock_menu_rects.len(), 3);

    // ── the property that matters (docs/52 §5) ──────────────────────────
    // A poller replaces the whole row list underneath the open menu.
    app.push_module_dock(
        "devices",
        None,
        Side::Left,
        vec![row("esp32c6", "/dev/ttyZ", board_menu())],
    );
    {
        let menu = app.dock_menu.as_ref().expect("a repaint doesn't close it");
        assert_eq!(menu.row_text, "esp32s3", "still the row that was clicked");
        assert_eq!(menu.row_value.as_deref(), Some("/dev/ttyA"));
        assert_eq!(menu.items[2].title, "Erase flash");
    }

    // A divider is inert: clicking it keeps the menu open.
    let d = app.active_frame.dock_menu_rects[1];
    app.dock_menu_click(d.x + 1, d.y);
    assert!(
        app.dock_menu.is_some(),
        "a divider click keeps the menu open"
    );

    // Clicking a real item runs *that* item and closes the menu. No module
    // is installed in this test, so the invocation surfaces as a toast
    // naming the action it tried — which is the snapshotted `erase`, not
    // whatever the repainted row at index 0 would have given.
    let r = app.active_frame.dock_menu_rects[2];
    app.dock_menu_click(r.x + 1, r.y);
    assert!(app.dock_menu.is_none(), "menu closed after an item click");
    let toast = app
        .toast
        .as_ref()
        .map(|(t, _)| t.clone())
        .unwrap_or_default();
    assert!(
        toast.contains("erase"),
        "ran the snapshotted action; toast was {toast:?}"
    );

    // Clicking outside dismisses without running anything.
    app.open_dock_menu("devices", 0, 6, 6);
    assert!(app.dock_menu.is_some());
    app.dock_menu_click(119, 39);
    assert!(app.dock_menu.is_none(), "a click outside dismisses");
}

/// A real right-click on a rendered module dock row reaches the dock menu
/// (docs/52) — and a row with no declared menu does **not** fall through to
/// the pane menu sitting underneath the sidebar.
#[test]
fn right_click_on_a_module_dock_row_opens_its_menu() {
    let _env = crate::persist::test_env("dock-menu-rclick");
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.push_module_dock(
        "devices",
        Some("DEVICES".into()),
        Side::Left,
        vec![
            DockRow {
                text: "esp32s3".into(),
                dot: Some("done".into()),
                tone: None,
                spans: Vec::new(),
                action: Some("select".into()),
                value: Some("/dev/ttyA".into()),
                menu: vec![DockRowMenuItem {
                    title: "Flash this board".into(),
                    action: "flash".into(),
                    value: None,
                    destructive: false,
                }],
            },
            DockRow {
                text: "build".into(),
                dot: None,
                tone: None,
                spans: Vec::new(),
                action: Some("build".into()),
                value: None,
                menu: Vec::new(),
            },
        ],
    );

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    let rect_for = |app: &App, i: usize| {
        app.active_frame
            .module_dock_rects
            .iter()
            .find(|(d, r, _)| d == "devices" && *r == i)
            .map(|(_, _, rect)| *rect)
            .expect("dock row drew")
    };
    let rclick = |app: &mut App, rect: Rect| {
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Right),
            column: rect.x + 1,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        }));
    };

    let r0 = rect_for(&app, 0);
    rclick(&mut app, r0);
    let menu = app.dock_menu.as_ref().expect("right-click opened the menu");
    assert_eq!(menu.items[0].title, "Flash this board");
    assert_eq!(menu.row_value.as_deref(), Some("/dev/ttyA"));
    app.dock_menu = None;

    // The command row declares no menu: nothing opens, and crucially the
    // click does not leak through to the pane menu.
    let r1 = rect_for(&app, 1);
    rclick(&mut app, r1);
    assert!(app.dock_menu.is_none(), "no menu for an undeclared row");
    assert!(app.pane_menu.is_none(), "and no pane menu underneath it");
}

#[test]
fn retargeting_dock_menu_before_repaint_does_not_execute_stale_hitbox() {
    use crate::app::{DockRow, DockRowMenuItem};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.push_module_dock(
        "devices",
        Some("DEVICES".into()),
        Side::Left,
        vec![
            DockRow {
                text: "board-a".into(),
                dot: None,
                tone: None,
                spans: Vec::new(),
                action: None,
                value: Some("/dev/ttyA".into()),
                menu: vec![
                    DockRowMenuItem {
                        title: "Flash".into(),
                        action: "flash".into(),
                        value: None,
                        destructive: false,
                    },
                    DockRowMenuItem {
                        title: "---".into(),
                        action: String::new(),
                        value: None,
                        destructive: false,
                    },
                    DockRowMenuItem {
                        title: "Erase".into(),
                        action: "erase".into(),
                        value: None,
                        destructive: true,
                    },
                ],
            },
            DockRow {
                text: "board-b".into(),
                dot: None,
                tone: None,
                spans: Vec::new(),
                action: None,
                value: Some("/dev/ttyB".into()),
                menu: vec![DockRowMenuItem {
                    title: "Inspect".into(),
                    action: "inspect".into(),
                    value: None,
                    destructive: false,
                }],
            },
        ],
    );

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    app.open_dock_menu("devices", 0, 6, 6);
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    assert_eq!(app.active_frame.dock_menu_rects.len(), 3);
    let erase_rect = app.active_frame.dock_menu_rects[2];

    // Retarget to row 1 (which has only 1 item) without repainting, then click row 0's 3rd rect.
    app.open_dock_menu("devices", 1, 6, 8);
    assert!(app.active_frame.dock_menu_rects.is_empty());
    app.dock_menu_click(erase_rect.x, erase_rect.y);
    assert!(app.dock_menu.is_none());
}

#[test]
fn sidebar_lists_scroll() {
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{MouseEvent, MouseEventKind};
    use ratatui::Terminal;

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    for _ in 0..9 {
        app.new_workspace(); // 10 workspaces — more than fit in a short sidebar
    }
    app.active_ws = 0;
    app.last_active_ws_shown = 0;

    let mut term = Terminal::new(TestBackend::new(80, 18)).unwrap();
    let mut draw = |app: &mut App| {
        term.draw(|f| crate::ui::render(f, app))
            .map(|_| ())
            .unwrap()
    };
    draw(&mut app);
    assert!(
        app.active_frame.workspaces_area.height > 0,
        "the workspaces list was measured"
    );
    assert_eq!(app.workspaces_scroll, 0);

    let na = app.active_frame.workspaces_area;
    let wheel = |app: &mut App, kind| {
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind,
            column: na.x + 2,
            row: na.y + 1,
            modifiers: KeyModifiers::NONE,
        }))
    };
    // Wheel down over the WORKSPACES list → it scrolls.
    assert!(wheel(&mut app, MouseEventKind::ScrollDown));
    assert!(wheel(&mut app, MouseEventKind::ScrollDown));
    draw(&mut app);
    assert_eq!(
        app.workspaces_scroll, 2,
        "wheel scrolled the workspaces list down"
    );
    // Wheel up past the top → clamps at 0.
    for _ in 0..5 {
        wheel(&mut app, MouseEventKind::ScrollUp);
    }
    draw(&mut app);
    assert_eq!(app.workspaces_scroll, 0, "scroll clamps at the top");
    // Selecting an off-screen workspace auto-reveals it.
    app.active_ws = 9;
    draw(&mut app);
    assert!(
        app.workspaces_scroll > 0,
        "the active workspace was scrolled into view"
    );
}

// docs/29: config with no `sidebars` migrates to today's default layout.
#[test]
fn sidebars_migrate_from_legacy_width() {
    let cfg = crate::config::Config {
        sidebars: None,
        sidebar_width: 30,
        ..Default::default()
    };
    let s = cfg.sidebars();
    assert!(s.left.visible);
    assert_eq!(s.left.width, 30, "migration carries the legacy width");
    assert_eq!(s.left.docks, vec!["workspaces", "agents"]);
    assert!(!s.right.visible);
    assert!(s.right.docks.is_empty());
}

// docs/29 DOCK-3/4: move a built-in dock across sides, then push + retire a
// module dock — the layout and cache track it.
#[test]
fn docks_move_and_module_dock_lifecycle() {
    let _env = crate::persist::test_env("docks");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    assert_eq!(
        app.sidebars.left.docks,
        vec![DockKind::Workspaces, DockKind::Agents]
    );
    assert!(app.sidebars.right.docks.is_empty());

    // Move Agents to the right sidebar (as the settings tab does).
    app.move_dock(&DockKind::Agents, Side::Right);
    assert_eq!(app.sidebars.left.docks, vec![DockKind::Workspaces]);
    assert_eq!(app.sidebars.right.docks, vec![DockKind::Agents]);
    assert!(
        app.config.sidebars.is_some(),
        "the move persisted to config"
    );

    // A module pushes a dock: it caches + auto-mounts on the requested side.
    let k = DockKind::Module("mod:status".into());
    app.push_module_dock(
        "mod:status",
        Some("Status".into()),
        Side::Right,
        vec![DockRow {
            text: "build ok".into(),
            dot: Some("done".into()),
            tone: None,
            spans: Vec::new(),
            action: None,
            value: None,
            menu: Vec::new(),
        }],
    );
    assert_eq!(app.sidebars.side_of(&k), Some(Side::Right));
    assert_eq!(app.dock_label(&k), "Status");

    // Retiring the module removes its dock + cache.
    app.remove_module_docks(&["mod:status".into()]);
    assert_eq!(app.sidebars.side_of(&k), None);
    assert!(!app.module_docks.contains_key("mod:status"));
}

// docs/29: a sidebar holds at most MAX_DOCKS_PER_SIDE docks. A move onto a
// full side is rejected (the dock keeps its spot), and an over-full config is
// truncated to "off" on load.
#[test]
fn sidebar_dock_cap_is_enforced() {
    let _env = crate::persist::test_env("dock-cap");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    // Fill the left side to the cap: workspaces, agents, files.
    assert!(app.move_dock(&DockKind::Files, Side::Left));
    assert_eq!(app.sidebars.left.docks.len(), MAX_DOCKS_PER_SIDE);

    // A module dock now can't auto-mount onto the full left side — it stays off.
    let m = DockKind::Module("mod:x".into());
    app.push_module_dock("mod:x", None, Side::Left, Vec::new());
    assert_eq!(app.sidebars.side_of(&m), None, "no room → dock stays off");

    // Put it on the right, then try to move it onto the full left: rejected,
    // and it keeps its right-hand spot.
    assert!(app.move_dock(&m, Side::Right));
    assert!(
        !app.move_dock(&m, Side::Left),
        "moving onto a full side is rejected"
    );
    assert_eq!(
        app.sidebars.side_of(&m),
        Some(Side::Right),
        "the rejected dock keeps its original side"
    );
    assert_eq!(app.sidebars.left.docks.len(), MAX_DOCKS_PER_SIDE);

    // A config with more than the cap on one side truncates the overflow off.
    let cfg = crate::config::SidebarsConfig {
        left: crate::config::SideConfig {
            visible: true,
            width: 26,
            docks: vec![
                "workspaces".into(),
                "agents".into(),
                "files".into(),
                "mod:y".into(),
            ],
            dock_weights: Vec::new(),
        },
        right: crate::config::SideConfig {
            visible: false,
            width: 26,
            docks: Vec::new(),
            dock_weights: Vec::new(),
        },
        files_side: None,
    };
    let sidebars = Sidebars::from_config(&cfg);
    assert_eq!(
        sidebars.left.docks.len(),
        MAX_DOCKS_PER_SIDE,
        "load truncates the over-cap side"
    );
    assert!(
        !sidebars.left.has(&DockKind::Module("mod:y".into())),
        "the overflow dock is dropped to off"
    );
}

// Regression the cap could introduce: cycling (Enter) a dock whose next side is
// full must skip to the next state, not get stuck. Left dock + full Right → Off.
#[test]
fn dock_cycle_skips_a_full_side() {
    use crate::app::settings::{LayoutRow, SettingsTab, SettingsUi};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let _env = crate::persist::test_env("dock-cycle");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();

    // Left = [workspaces]; Right = [agents, files, mod:a] (full).
    app.move_dock(&DockKind::Agents, Side::Right);
    app.move_dock(&DockKind::Files, Side::Right);
    app.push_module_dock("mod:a", None, Side::Right, Vec::new());
    assert_eq!(app.sidebars.right.docks.len(), MAX_DOCKS_PER_SIDE);
    assert_eq!(app.sidebars.left.docks, vec![DockKind::Workspaces]);

    // Put the cursor on the Workspaces dock row and press Enter (cycle).
    let idx = app
        .layout_rows()
        .iter()
        .position(|r| matches!(r, LayoutRow::Dock(k) if *k == DockKind::Workspaces))
        .unwrap();
    app.settings = Some(SettingsUi {
        tab: SettingsTab::Layout,
        cursor: idx,
        prefix_candidate: None,
        list_scroll: 0,
        capturing: false,
    });
    app.handle_settings_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    // Right was full, so the cycle skipped it and went straight to off — the
    // dock is not stuck on the left.
    assert_eq!(
        app.sidebars.side_of(&DockKind::Workspaces),
        None,
        "a Left dock cycles to off when the Right side is full"
    );
}

// docs/29 DOCK-2: with a dock on the right sidebar, it draws on the right and
// the panes still keep at least 24 columns.
#[test]
fn right_sidebar_draws_and_guards_panes() {
    use ratatui::{backend::TestBackend, Terminal};
    let _env = crate::persist::test_env("rsb");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(120, 40, tx).unwrap();
    app.move_dock(&DockKind::Agents, Side::Right);
    app.sidebars.right.visible = true;

    let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();

    assert!(
        app.active_frame.agents_area.x > 60,
        "agents dock drawn on the right half"
    );
    assert!(
        app.active_frame.pane_area.width >= 24,
        "panes keep at least 24 columns"
    );
}
