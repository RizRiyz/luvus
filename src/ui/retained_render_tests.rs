use super::*;
use std::collections::HashMap;
use std::sync::mpsc;

use crate::terminal::appearance::PaneAppearance;
use crate::terminal::vt::{create_engine, VtEngineKind};

#[test]
fn drag_occludes_only_highlighted_cells_in_each_projection() {
    let _env = crate::persist::test_env("selection-graphics-occlusion");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(150, 100, tx).unwrap();
    app.dispatch("pane.split", &serde_json::json!({"direction":"right"}))
        .unwrap();
    let selected = app.layout().focus;
    let (response, _rx) = mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        100,
        100,
        response,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    engine.lock().unwrap().advance("\x1b[76;6H界".as_bytes());
    app.panes.get_mut(&selected).unwrap().engine = engine;

    let render = |app: &mut App, width| {
        let area = Rect::new(0, 0, width, 100);
        let mut buf = Buffer::empty(area);
        let mut target = RenderTarget::new(&mut buf, area);
        let projection = render_projection(&mut target, app);
        (target.graphics_occlusion(), projection.pane_content)
    };
    let rects = render(&mut app, 150).1;
    let content = rects.iter().find(|(id, _)| *id == selected).unwrap().1;
    let at = (content.x + 2, content.y + 2);
    let mut selection = crate::app::Selection {
        pane: selected,
        content,
        anchor: at,
        cursor: at,
        retained: Some(crate::app::RetainedSelection {
            anchor: (2, 2),
            cursor: (2, 2),
        }),
        scrolled: false,
        dragging: true,
    };
    app.selection = Some(selection);
    assert!(
        !render(&mut app, 150).0.touches(content),
        "a click keeps images visible"
    );

    // Drag backwards over more rows than the occlusion region budget.
    selection.anchor = (content.x + 5, content.y + 75);
    selection.retained.as_mut().unwrap().anchor = (75, 5);
    app.selection = Some(selection);
    for width in [150, 100] {
        let (covered, panes) = render(&mut app, width);
        for (id, rect) in panes {
            if id != selected {
                assert!(!covered.touches(rect));
                continue;
            }
            if width == 100 {
                assert_ne!(rect.x, content.x);
            }
            assert!(rect.height > 76);
            for row in 0..rect.height {
                for col in 0..rect.width {
                    let expected = match row {
                        2 => col >= 2,
                        3..75 => true,
                        // The last glyph occupies columns 5 and 6.
                        75 => col <= 6,
                        _ => false,
                    };
                    assert_eq!(
                        covered.touches(Rect::new(rect.x + col, rect.y + row, 1, 1)),
                        expected,
                        "{width} columns, row {row}, col {col}"
                    );
                }
            }
        }
    }
}

#[test]
fn copy_mode_occludes_only_its_highlight() {
    let _env = crate::persist::test_env("copy-mode-graphics-occlusion");
    let (tx, _rx) = mpsc::channel();
    let mut app = App::new(100, 30, tx).unwrap();
    app.dispatch("pane.split", &serde_json::json!({"direction":"right"}))
        .unwrap();
    let selected = app.layout().focus;
    let (response, _rx) = mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        40,
        20,
        response,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    app.panes.get_mut(&selected).unwrap().engine = engine;
    let area = Rect::new(0, 0, 100, 30);
    let render = |app: &mut App| {
        let mut buf = Buffer::empty(area);
        let mut target = RenderTarget::new(&mut buf, area);
        let projection = render_projection(&mut target, app);
        (target.graphics_occlusion(), projection.pane_content)
    };
    let panes = render(&mut app).1;
    let content = panes.iter().find(|(id, _)| *id == selected).unwrap().1;
    app.copy_mode = Some(crate::app::CopyMode {
        pane: selected,
        anchor: (1, 0),
        cursor: (1, 4),
        saved_scroll: 0,
        pending_count: 0,
    });
    let (covered, panes) = render(&mut app);
    let cell = |col, row| Rect::new(content.x + col, content.y + row, 1, 1);
    assert!(
        covered.touches(cell(0, 1)),
        "the highlight hides what it covers"
    );
    assert!(covered.touches(cell(4, 1)), "the copy cursor stays visible");
    assert!(!covered.touches(cell(6, 1)));
    assert!(
        !covered.touches(cell(0, 3)),
        "rows outside the highlight keep images"
    );
    for (id, rect) in panes {
        if id != selected {
            assert!(!covered.touches(rect), "other panes keep their images");
        }
    }
}

#[test]
fn an_image_the_terminal_cannot_draw_is_labeled_in_its_area() {
    let _env = crate::persist::test_env("undrawable-image-note");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(100, 30, app_tx).expect("app starts");
    app.config.kitty_graphics = true;
    app.set_client_cell_pixels(10, 20);
    app.set_host_graphics_ready(false);
    let area = Rect::new(0, 0, 100, 30);
    let note = app.catalog.image_unsupported;
    let rows = |app: &mut App| {
        let mut buf = Buffer::empty(area);
        let mut target = RenderTarget::new(&mut buf, area);
        render_projection(&mut target, app);
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
    };
    assert!(
        rows(&mut app).iter().all(|row| !row.contains(note)),
        "no image, no note"
    );
    // The pane's shell can print its banner at any time and move the text
    // off the image's row. Use a screen that shell does not write to.
    let (response, _response_rx) = mpsc::channel();
    let focus = app.layout().focus;
    let pane = app.panes.get_mut(&focus).expect("a pane");
    let (cols, lines) = pane.size();
    pane.engine = create_engine(
        VtEngineKind::Alacritty,
        cols,
        lines,
        response,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    pane.engine
        .lock()
        .unwrap()
        .advance(b"KEEP\x1b[1;11H\x1b_Ga=T,f=32,s=1,v=1,i=4,q=2,c=8,r=1,C=1;AAAAAA==\x1b\\");
    let labeled = rows(&mut app)
        .into_iter()
        .find(|row| row.contains("KEEP"))
        .expect("the text beside the image");
    assert!(labeled.contains(&note[..8]), "the image cells explain it");
    assert!(
        !labeled.contains(&note[8..]),
        "the note stays inside the image"
    );
    // The foreground can draw. A passive client that cannot still gets the note.
    app.set_host_graphics_ready(true);
    assert!(rows(&mut app).iter().all(|row| !row.contains(&note[..8])));
    app.set_render_display(false, 8, 16);
    assert!(rows(&mut app).iter().any(|row| row.contains(&note[..8])));
    app.clear_render_display();
    assert!(rows(&mut app).iter().all(|row| !row.contains(&note[..8])));
    app.set_host_graphics_ready(false);
    app.config.kitty_graphics = false;
    app.refresh_host_draw();
    assert!(rows(&mut app).iter().all(|row| !row.contains(&note[..8])));
}

#[test]
fn a_row_patch_never_erases_an_undrawable_image_note() {
    let _env = crate::persist::test_env("undrawable-image-note-patch");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(100, 30, app_tx).expect("app starts");
    app.config.kitty_graphics = true;
    app.set_client_cell_pixels(10, 20);
    app.set_host_graphics_ready(false);
    let focus = app.layout().focus;
    let engine = app.focused().expect("a pane").engine.clone();
    engine
        .lock()
        .unwrap()
        .advance(b"\x1b_Ga=T,f=32,s=1,v=1,i=4,q=2,c=8,r=1,C=1;AAAAAA==\x1b\\");
    let area = Rect::new(0, 0, 100, 30);
    let mut retained = Buffer::empty(area);
    render_into(&mut RenderTarget::new(&mut retained, area), &mut app);
    let content_rects = app.pane_content_rects.clone();
    let patch = |app: &App, retained: &mut Buffer| {
        let snapshot = {
            let mut engine = engine.lock().unwrap();
            let initial = engine.damage_snapshot();
            assert!(engine.acknowledge_damage(initial.generation));
            engine.recycle_damage_snapshot(initial);
            engine.advance(b"\x1b[1;20Hmore");
            engine.damage_snapshot()
        };
        assert_eq!(snapshot.kind, crate::terminal::vt::DamageKind::Partial);
        let snapshots = HashMap::from([(focus, snapshot)]);
        let mut hyperlinks = app.rendered_hyperlinks.clone();
        let patched = patch_terminal_damage(
            &mut RenderTarget::new(retained, area),
            app,
            &content_rects,
            &snapshots,
            &mut hyperlinks,
        );
        let snapshot = snapshots.into_values().next().unwrap();
        engine.lock().unwrap().recycle_damage_snapshot(snapshot);
        patched
    };
    assert!(
        patch(&app, &mut retained).is_err(),
        "the note's pane takes the full renderer"
    );
    app.set_host_graphics_ready(true);
    assert!(
        patch(&app, &mut retained).is_ok(),
        "a display that draws images keeps the cheap patch"
    );
}

#[test]
fn successful_terminal_resize_invalidates_committed_search_coordinates() {
    let _env = crate::persist::test_env("pane-search-resize-invalidation");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(100, 30, app_tx).expect("app starts");
    let focus = app.layout().focus;
    app.pane_search = Some(crate::app::PaneSearch {
        pane: focus,
        owner: crate::app::PaneSearchOwner::Scroll,
        local: crate::search::local::LocalSearch {
            query: "needle".into(),
            editing: false,
            case_sensitive: false,
            matches: vec![crate::app::PaneSearchMatch {
                row: 0,
                col: 12,
                width: 6,
            }],
            current: 0,
            truncated: false,
        },
        saved_scroll: 0,
    });
    let area = Rect::new(0, 0, 54, 16);
    let mut buffer = Buffer::empty(area);
    let mut target = RenderTarget::new(&mut buffer, area);

    render_into(&mut target, &mut app);

    let search = &app.pane_search.as_ref().expect("search retained").local;
    assert!(search.editing, "resize makes old row coordinates unsafe");
    assert_eq!(search.query, "needle");
    assert!(search.matches.is_empty());
}

#[test]
fn damaged_rows_match_a_forced_full_projection() {
    let _env = crate::persist::test_env("retained-render-equivalence");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(100, 30, app_tx).expect("app starts");
    let focus = app.layout().focus;
    let (response_tx, _response_rx) = mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        100,
        30,
        response_tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    app.panes.get_mut(&focus).expect("focused pane").engine = engine.clone();

    {
        let mut engine = engine.lock().expect("engine lock");
        engine.advance("hello 界\r\nsecond line".as_bytes());
    }
    let area = Rect::new(0, 0, 100, 30);
    let mut retained = Buffer::empty(area);
    let mut initial_target = RenderTarget::new(&mut retained, area);
    render_into(&mut initial_target, &mut app);
    let content_rects = app.pane_content_rects.clone();
    {
        let mut engine = engine.lock().expect("engine lock");
        let initial = engine.damage_snapshot();
        assert!(engine.acknowledge_damage(initial.generation));
        engine.recycle_damage_snapshot(initial);
        engine.advance(
            b"\r\x1b[2K\x1b]8;id=agent;file:///repo/server/task.mjs\x1b\\server/task.mjs\x1b]8;;\x1b\\",
        );
    }
    let snapshot = engine.lock().expect("engine lock").damage_snapshot();
    assert_eq!(snapshot.kind, crate::terminal::vt::DamageKind::Partial);
    let snapshots = HashMap::from([(focus, snapshot)]);
    let mut hyperlinks = app.rendered_hyperlinks.clone();

    let partial_cursor = {
        let mut target = RenderTarget::new(&mut retained, area);
        patch_terminal_damage(
            &mut target,
            &app,
            &content_rects,
            &snapshots,
            &mut hyperlinks,
        )
        .expect("partial projection eligible");
        (target.cursor(), target.cursor_visible())
    };

    let mut forced = Buffer::empty(area);
    let full_cursor = {
        let mut target = RenderTarget::new(&mut forced, area);
        render_into(&mut target, &mut app);
        (target.cursor(), target.cursor_visible())
    };
    assert_eq!(retained, forced);
    assert_eq!(hyperlinks, app.rendered_hyperlinks);
    assert_eq!(partial_cursor, full_cursor);
    let snapshot = snapshots.into_values().next().expect("damage snapshot");
    engine
        .lock()
        .expect("engine lock")
        .recycle_damage_snapshot(snapshot);
}

/// Projection-only evidence for docs/115. Ignored in the ordinary suite
/// because wall-clock ratios are machine dependent; run in release mode.
#[test]
#[ignore]
fn retained_projection_benchmark() {
    let _env = crate::persist::test_env("retained-render-benchmark");
    let (app_tx, _app_rx) = mpsc::channel();
    let mut app = App::new(160, 40, app_tx).expect("app starts");
    let focus = app.layout().focus;
    let (response_tx, _response_rx) = mpsc::channel();
    let engine = create_engine(
        VtEngineKind::Alacritty,
        160,
        40,
        response_tx,
        4 * 1024 * 1024,
        PaneAppearance::default(),
    );
    app.panes.get_mut(&focus).expect("focused pane").engine = engine.clone();
    let area = Rect::new(0, 0, 160, 40);
    let mut retained = Buffer::empty(area);
    let mut target = RenderTarget::new(&mut retained, area);
    render_into(&mut target, &mut app);
    let content_rects = app.pane_content_rects.clone();
    let initial = engine.lock().expect("engine lock").damage_snapshot();
    assert!(engine
        .lock()
        .expect("engine lock")
        .acknowledge_damage(initial.generation));
    engine
        .lock()
        .expect("engine lock")
        .recycle_damage_snapshot(initial);

    const ITERATIONS: usize = 2_000;
    let mut hyperlinks = app.rendered_hyperlinks.clone();
    let partial_started = std::time::Instant::now();
    for index in 0..ITERATIONS {
        engine
            .lock()
            .expect("engine lock")
            .advance(format!("\rrow {index:04}").as_bytes());
        let snapshot = engine.lock().expect("engine lock").damage_snapshot();
        let generation = snapshot.generation;
        let snapshots = HashMap::from([(focus, snapshot)]);
        let mut target = RenderTarget::new(&mut retained, area);
        patch_terminal_damage(
            &mut target,
            &app,
            &content_rects,
            &snapshots,
            &mut hyperlinks,
        )
        .unwrap();
        assert!(engine
            .lock()
            .expect("engine lock")
            .acknowledge_damage(generation));
        let snapshot = snapshots.into_values().next().expect("damage snapshot");
        engine
            .lock()
            .expect("engine lock")
            .recycle_damage_snapshot(snapshot);
        std::hint::black_box(target.cursor());
    }
    let partial = partial_started.elapsed();

    let mut forced = Buffer::empty(area);
    let full_started = std::time::Instant::now();
    for index in 0..ITERATIONS {
        engine
            .lock()
            .expect("engine lock")
            .advance(format!("\rfull {index:04}").as_bytes());
        forced.reset();
        let mut target = RenderTarget::new(&mut forced, area);
        render_into(&mut target, &mut app);
        std::hint::black_box(target.cursor());
    }
    let full = full_started.elapsed();
    eprintln!(
        "retained_projection iterations={ITERATIONS} partial_ns={} full_ns={} ratio={:.3}",
        partial.as_nanos(),
        full.as_nanos(),
        partial.as_secs_f64() / full.as_secs_f64()
    );
}
