use super::*;

#[test]
fn selection_uses_linear_reading_order_between_lines() {
    // Content rect at (x=2, y=1), 10 wide × 5 tall.
    let content = Rect::new(2, 1, 10, 5);
    let sel = Selection {
        pane: PaneId(1),
        content,
        anchor: (4, 1),
        cursor: (6, 3),
        retained: None,
        scrolled: false,
        dragging: false,
    };
    // First row: from the anchor column to the right edge.
    assert!(sel.contains(4, 1));
    // Last column (right() == 12), but not before the anchor.
    assert!(sel.contains(11, 1));
    assert!(!sel.contains(3, 1));
    // Middle row: selection resumes at the pane's left edge.
    assert!(sel.contains(2, 2) && sel.contains(11, 2));
    // Last row: up to the cursor column.
    assert!(sel.contains(6, 3));
    assert!(!sel.contains(7, 3));
    // Outside the row range / pane.
    assert!(!sel.contains(5, 0) && !sel.contains(5, 4) && !sel.contains(99, 2));
    // Dragging up-left selects the same range (anchor/cursor order-independent).
    let rev = Selection {
        anchor: (6, 3),
        cursor: (4, 1),
        ..sel
    };
    assert!(rev.contains(11, 1) && rev.contains(2, 2) && rev.contains(6, 3) && !rev.contains(7, 3));

    let retained = RetainedSelection {
        anchor: (10, 2),
        cursor: (12, 4),
    };
    assert!(retained.contains(10, 2, 10));
    assert!(retained.contains(11, 0, 10));
    assert!(retained.contains(12, 4, 10));
    assert!(!retained.contains(12, 5, 10));
}

// Keyboard scroll mode: Shift+↑ enters, plain keys navigate the scrollback
// (numbers jump, j/k lines), and `q`/`0` return to live + exit — no prefix.
#[test]
fn scroll_mode_navigates_and_exits() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    // Give the focused pane real scrollback history.
    if let Some(p) = app.panes.get(&id) {
        if let Ok(mut e) = p.engine.lock() {
            for i in 0..200 {
                e.advance(format!("line {i}\r\n").as_bytes());
            }
        }
    }
    let off = |app: &App| app.panes.get(&id).unwrap().scroll_state().0;
    let plain = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    let send = |app: &mut App, k: KeyEvent| {
        app.handle_event(AppEvent::Key(k));
    };

    assert!(app.scroll_pane.is_none());
    // Shift+↑ enters scroll mode and scrolls up — no Ctrl+Space needed.
    send(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
    assert_eq!(app.scroll_pane, Some(id), "Shift+Up enters scroll mode");
    assert!(off(&app) > 0, "and scrolls up into history");

    // `1` jumps to the oldest, `9` near the newest.
    send(&mut app, plain('1'));
    let top = off(&app);
    assert!(top > 3, "1 jumps to the top of history: {top}");
    send(&mut app, plain('9'));
    assert!(off(&app) < top, "9 is nearer the live bottom");

    // `k`/`j` move one line.
    let before = off(&app);
    send(&mut app, plain('k'));
    assert_eq!(off(&app), before + 1, "k scrolls up a line");
    send(&mut app, plain('j'));
    assert_eq!(off(&app), before, "j scrolls down a line");

    // `q` returns to live and leaves the mode.
    send(&mut app, plain('q'));
    assert!(app.scroll_pane.is_none(), "q exits scroll mode");
    assert_eq!(off(&app), 0, "and snaps back to live");

    // `0` also returns to live and exits.
    send(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
    assert_eq!(app.scroll_pane, Some(id));
    send(&mut app, plain('0'));
    assert!(app.scroll_pane.is_none(), "0 returns to live and exits");
    assert_eq!(off(&app), 0);
}

#[test]
fn keyboard_copy_mode_yanks_history_and_cancel_restores_its_viewport() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(80, 24, tx).unwrap();
    let id = app.layout().focus;
    // The live shell reader keeps its original engine, away from this fixture.
    let (response_tx, _response_rx) = std::sync::mpsc::channel();
    app.panes.get_mut(&id).unwrap().engine = std::sync::Arc::new(std::sync::Mutex::new(
        crate::terminal::vt::alacritty::AlacrittyEngine::new(
            80,
            24,
            response_tx,
            crate::config::SCROLLBACK_BYTES_DEFAULT,
        ),
    ));
    if let Some(pane) = app.panes.get(&id) {
        if let Ok(mut engine) = pane.engine.lock() {
            for i in 0..80 {
                engine.advance(format!("line {i}\r\n").as_bytes());
            }
        }
    }
    let send = |app: &mut App, code, modifiers| {
        app.handle_event(AppEvent::Key(KeyEvent::new(code, modifiers)));
    };
    let offset = |app: &App| app.panes.get(&id).unwrap().scroll_state().0;

    send(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
    send(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    assert!(
        app.copy_mode.is_some(),
        "the default prefix then y enters keyboard copy mode"
    );
    send(&mut app, KeyCode::Char('g'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('v'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('l'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    assert_eq!(app.pending_clipboard.as_deref(), Some("li"));
    assert!(app.copy_mode.is_none(), "y exits copy mode");
    assert_eq!(offset(&app), 0, "copy returns to live output");

    app.panes.get(&id).unwrap().scroll(8);
    let saved = offset(&app);
    send(&mut app, KeyCode::Char(' '), KeyModifiers::CONTROL);
    send(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('q'), KeyModifiers::NONE);
    assert!(app.copy_mode.is_none(), "q cancels copy mode");
    assert_eq!(offset(&app), saved, "cancel restores the prior viewport");
}

#[test]
fn keyboard_copy_mode_navigates_and_yanks_wide_cells() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(40, 8, tx).unwrap();
    let pane = app.layout().focus;
    app.panes
        .get(&pane)
        .expect("pane")
        .engine
        .lock()
        .expect("engine")
        .advance("\x1b[H\x1b[2J你好，hello.".as_bytes());
    let mut target_row = None;
    app.panes
        .get(&pane)
        .expect("pane")
        .for_each_retained_row(&mut |row, _, _, text| {
            if text == "你好，hello." {
                target_row = Some(row);
            }
        });
    let row = target_row.expect("fixture row");
    app.copy_mode = Some(CopyMode {
        pane,
        anchor: (row, 0),
        cursor: (row, 0),
        saved_scroll: 0,
        pending_count: 0,
    });

    for _ in 0..3 {
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char('l'),
            KeyModifiers::NONE,
        )));
    }
    assert_eq!(app.copy_mode.expect("copy mode").cursor, (row, 3));
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char('y'),
        KeyModifiers::NONE,
    )));

    assert_eq!(app.pending_clipboard.as_deref(), Some("你好"));
}

#[test]
fn keyboard_copy_word_navigation_uses_visual_columns() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(40, 8, tx).unwrap();
    let pane = app.layout().focus;
    app.panes
        .get(&pane)
        .expect("pane")
        .engine
        .lock()
        .expect("engine")
        .advance("\x1b[H\x1b[2J你好 world".as_bytes());
    let mut target_row = None;
    app.panes
        .get(&pane)
        .expect("pane")
        .for_each_retained_row(&mut |row, _, _, text| {
            if text == "你好 world" {
                target_row = Some(row);
            }
        });
    let row = target_row.expect("fixture row");
    app.copy_mode = Some(CopyMode {
        pane,
        anchor: (row, 0),
        cursor: (row, 0),
        saved_scroll: 0,
        pending_count: 0,
    });

    let send = |app: &mut App, character| {
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char(character),
            KeyModifiers::NONE,
        )));
    };
    send(&mut app, 'w');
    assert_eq!(app.copy_mode.expect("copy mode").cursor, (row, 5));
    send(&mut app, 'B');
    assert_eq!(app.copy_mode.expect("copy mode").cursor, (row, 0));
    send(&mut app, '$');
    assert_eq!(app.copy_mode.expect("copy mode").cursor, (row, 9));
}

/// Copy mode's reference block in Settings -> Keys and its key handler have
/// to stay in step, and nothing else notices when they drift apart. The
/// parity test only counts rows against descriptions, so dropping a row
/// together with its eight translations keeps it quiet, and the clipping
/// test walks whatever rows happen to exist. That pairing is how copy mode
/// shipped without a `g / G` row while scroll mode carried one all along.
///
/// Each case names a motion family, the key that leads it, and the change
/// that proves the handler still answers. Aliases stay out on purpose: `f`,
/// `Home`, `End`, the page keys, and the ctrl variants all work without
/// rows of their own, because the panel is a curated subset whose key
/// column has a width budget to respect.
#[test]
fn every_copy_mode_motion_family_has_a_reference_row_and_a_live_handler() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[derive(Clone, Copy)]
    enum Proves {
        Row,
        Column,
        Count,
        Anchor,
        Exit,
    }

    let cases = [
        ("hjkl", KeyCode::Char('j'), KeyModifiers::NONE, Proves::Row),
        (
            "w / e / B",
            KeyCode::Char('w'),
            KeyModifiers::NONE,
            Proves::Column,
        ),
        (
            "Space / b",
            KeyCode::Char(' '),
            KeyModifiers::NONE,
            Proves::Row,
        ),
        (
            "^D / ^U",
            KeyCode::Char('d'),
            KeyModifiers::CONTROL,
            Proves::Row,
        ),
        ("g / G", KeyCode::Char('G'), KeyModifiers::NONE, Proves::Row),
        (
            "1\u{2013}9",
            KeyCode::Char('3'),
            KeyModifiers::NONE,
            Proves::Count,
        ),
        ("v", KeyCode::Char('v'), KeyModifiers::NONE, Proves::Anchor),
        ("y", KeyCode::Enter, KeyModifiers::NONE, Proves::Exit),
        ("q", KeyCode::Esc, KeyModifiers::NONE, Proves::Exit),
    ];

    let rows = crate::i18n::settings::KEY_REFERENCE_KEYS[2];
    let _env = crate::persist::test_env("copy-mode-families");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(40, 8, tx).unwrap();
    let pane = app.layout().focus;
    if let Some(p) = app.panes.get(&pane) {
        if let Ok(mut engine) = p.engine.lock() {
            for i in 0..30 {
                engine.advance(format!("row {i} alpha beta gamma\r\n").as_bytes());
            }
        }
    }
    let mid = app.panes.get(&pane).expect("pane").retained_row_count() / 2;

    for (label, code, mods, proves) in cases {
        assert!(
            rows.iter().any(|row| row.contains(label)),
            "copy mode's reference block lost its {label} row"
        );

        // `v` only shows its work when the anchor sits away from the cursor.
        let anchor = if matches!(proves, Proves::Anchor) {
            (mid.saturating_sub(2), 0)
        } else {
            (mid, 4)
        };
        let start = CopyMode {
            pane,
            anchor,
            cursor: (mid, 4),
            saved_scroll: 0,
            pending_count: 0,
        };
        app.copy_mode = Some(start);
        app.handle_event(crate::event::AppEvent::Key(KeyEvent::new(code, mods)));

        if matches!(proves, Proves::Exit) {
            assert!(
                app.copy_mode.is_none(),
                "{label} no longer leaves copy mode"
            );
            continue;
        }
        let Some(now) = app.copy_mode else {
            panic!("{label} left copy mode instead of moving");
        };
        let answered = match proves {
            Proves::Row => now.cursor.0 != start.cursor.0,
            Proves::Column => now.cursor.1 != start.cursor.1,
            Proves::Count => now.pending_count != 0,
            Proves::Anchor => now.anchor == now.cursor,
            Proves::Exit => unreachable!("handled above"),
        };
        assert!(answered, "{label} no longer answers in copy mode");
    }
}

#[test]
fn copy_mode_word_end_stops_on_the_last_cell_of_each_word() {
    let _env = crate::persist::test_env("copy-mode-word-end");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(40, 8, tx).unwrap();
    let pane = app.layout().focus;
    app.panes
        .get(&pane)
        .expect("pane")
        .engine
        .lock()
        .expect("engine")
        .advance("\x1b[H\x1b[2J你好 world again\r\na bb ccc".as_bytes());
    let mut target_row = None;
    let mut narrow_row = None;
    app.panes
        .get(&pane)
        .expect("pane")
        .for_each_retained_row(&mut |row, _, _, text| {
            if text == "你好 world again" {
                target_row = Some(row);
            }
            if text == "a bb ccc" {
                narrow_row = Some(row);
            }
        });
    let row = target_row.expect("fixture row");
    let narrow = narrow_row.expect("single-cell fixture row");
    let start = CopyMode {
        pane,
        anchor: (row, 0),
        cursor: (row, 0),
        saved_scroll: 0,
        pending_count: 0,
    };
    app.copy_mode = Some(start);

    let send = |app: &mut App, character| {
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char(character),
            KeyModifiers::NONE,
        )));
    };

    // Cell columns, not scalar counts: 你好 ends at column 3, `world` at 9.
    send(&mut app, 'e');
    assert_eq!(app.copy_mode.expect("copy mode").cursor, (row, 3));
    send(&mut app, 'e');
    assert_eq!(app.copy_mode.expect("copy mode").cursor, (row, 9));

    // A count repeats the motion and is consumed by it.
    app.copy_mode = Some(start);
    send(&mut app, '2');
    let counted = app.copy_mode.expect("copy mode");
    assert_eq!(counted.pending_count, 2, "a digit is held for the motion");
    assert_eq!(counted.cursor, (row, 0), "a count alone never moves");
    send(&mut app, 'e');
    let moved = app.copy_mode.expect("copy mode");
    assert_eq!(moved.cursor, (row, 9), "2e lands where e e does");
    assert_eq!(moved.pending_count, 0, "the motion consumed the count");

    // A count is exactly repetition: `12e` must land where twelve presses do,
    // including where the motion saturates. No magic column here, because the
    // saturation point belongs to the fixture, not to the contract.
    app.copy_mode = Some(start);
    for _ in 0..12 {
        send(&mut app, 'e');
    }
    let stepwise = app.copy_mode.expect("copy mode").cursor;
    assert_ne!(stepwise, (row, 3), "twelve presses outrun a single step");

    app.copy_mode = Some(start);
    send(&mut app, '1');
    send(&mut app, '2');
    assert_eq!(
        app.copy_mode.expect("copy mode").pending_count,
        12,
        "digits stack into one count instead of replacing it"
    );
    send(&mut app, 'e');
    assert_eq!(
        app.copy_mode.expect("copy mode").cursor,
        stepwise,
        "12e lands where twelve e presses land"
    );

    // A one-cell word leaves the cursor already sitting on its own word end,
    // so `e` has nowhere to stop inside it and moves to the next word's end.
    // Vim does the same: on `a bb ccc` from column 0, `e` lands on 3 and then
    // 7, never on 0. Staying put would make `e` a dead key on short words.
    app.copy_mode = Some(CopyMode {
        pane,
        anchor: (narrow, 0),
        cursor: (narrow, 0),
        saved_scroll: 0,
        pending_count: 0,
    });
    send(&mut app, 'e');
    assert_eq!(
        app.copy_mode.expect("copy mode").cursor,
        (narrow, 3),
        "e off a one-cell word ends the next word, like vim"
    );
    send(&mut app, 'e');
    assert_eq!(
        app.copy_mode.expect("copy mode").cursor,
        (narrow, 7),
        "the following e keeps advancing by whole words"
    );
}

#[test]
fn copy_mode_counts_rows_and_moves_by_half_pages() {
    let _env = crate::persist::test_env("copy-mode-counts");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(40, 8, tx).unwrap();
    let pane = app.layout().focus;
    {
        let held = app.panes.get(&pane).expect("pane");
        let mut engine = held.engine.lock().expect("engine");
        engine.advance(b"\x1b[H\x1b[2J");
        for line in 0..40 {
            engine.advance(format!("line-{line:03}\r\n").as_bytes());
        }
    }
    let last_row = app
        .panes
        .get(&pane)
        .expect("pane")
        .retained_row_count()
        .saturating_sub(1);
    assert!(
        last_row > 20,
        "the fixture has real history to move through"
    );
    app.copy_mode = Some(CopyMode {
        pane,
        anchor: (0, 0),
        cursor: (0, 0),
        saved_scroll: 0,
        pending_count: 0,
    });

    let send = |app: &mut App, code, mods| {
        app.handle_event(AppEvent::Key(KeyEvent::new(code, mods)));
    };
    let row = |app: &App| app.copy_mode.expect("copy mode").cursor.0;

    send(&mut app, KeyCode::Char('1'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('2'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
    assert_eq!(row(&app), 12, "12j moves twelve rows, not one");

    // Derive half a page from the rendered pane, not from `focused_page`'s
    // unrendered fallback: otherwise this test pins an unrelated default
    // instead of the contract, and passes even if the page math is wrong.
    let mut term =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 8)).expect("terminal");
    term.draw(|f| crate::ui::render(f, &mut app))
        .expect("render");
    let content = app
        .active_frame
        .pane_content_rects
        .iter()
        .find(|(id, _)| *id == pane)
        .map(|(_, rect)| *rect)
        .expect("pane content rect");
    // A page is the content height minus one row of overlap; half rounds up.
    let page = content.height as usize - 1;
    let half = page.div_ceil(2).max(1);
    assert!(
        half < page,
        "the fixture must distinguish a half page from a whole one"
    );

    send(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    assert_eq!(row(&app), 12 - half, "Ctrl+U is half a page up");
    send(&mut app, KeyCode::Char('d'), KeyModifiers::CONTROL);
    assert_eq!(row(&app), 12, "Ctrl+D is half a page down");

    send(&mut app, KeyCode::Char('d'), KeyModifiers::NONE);
    assert_eq!(row(&app), 12, "a bare d stays unbound");

    // An unrecognised key must clear a pending count, or the next motion
    // silently inherits it.
    send(&mut app, KeyCode::Char('5'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
    assert_eq!(row(&app), 13, "a swallowed key drops the count it followed");

    send(&mut app, KeyCode::Char('5'), KeyModifiers::NONE);
    send(&mut app, KeyCode::Char('G'), KeyModifiers::NONE);
    assert_eq!(row(&app), 4, "5G is vim's absolute line jump");

    // `0` keeps its own meaning while no count is being typed. Asserted on a
    // row that holds text: the newest retained row is the blank line the
    // cursor sits on, where every column motion is already clamped to zero.
    send(&mut app, KeyCode::Char('$'), KeyModifiers::NONE);
    assert!(app.copy_mode.expect("copy mode").cursor.1 > 0);
    send(&mut app, KeyCode::Char('0'), KeyModifiers::NONE);
    let copy = app.copy_mode.expect("copy mode");
    assert_eq!(copy.cursor, (4, 0), "0 is still the first column");
    assert_eq!(copy.pending_count, 0, "and never starts a count");

    send(&mut app, KeyCode::Char('G'), KeyModifiers::NONE);
    assert_eq!(row(&app), last_row, "a bare G is still the newest row");
}

#[test]
fn keyboard_copy_preserves_selected_transcript_indentation() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(40, 8, tx).unwrap();
    let pane = app.layout().focus;
    app.panes
        .get(&pane)
        .expect("pane")
        .engine
        .lock()
        .expect("engine")
        .advance(b"\x1b[H\x1b[2J Hello\r\n world");
    app.copy_mode = Some(CopyMode {
        pane,
        anchor: (1, 0),
        cursor: (2, 5),
        saved_scroll: 0,
        pending_count: 0,
    });

    app.finish_copy_mode();

    assert_eq!(app.pending_clipboard.as_deref(), Some(" Hello\n world"));
}

#[test]
fn shift_v_never_enters_copy_mode() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(40, 8, tx).unwrap();
    let pane = app.layout().focus;
    app.panes
        .get(&pane)
        .expect("pane")
        .engine
        .lock()
        .expect("engine")
        .advance(b"terminal input");

    assert!(
        !app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char('V'),
            KeyModifiers::SHIFT,
        ))),
        "forwarded terminal input waits for child output to repaint"
    );
    assert!(
        app.copy_mode.is_none(),
        "uppercase V never enters copy mode"
    );
}

#[test]
fn prefix_y_starts_copy_mode() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = App::new(40, 8, tx).unwrap();
    let pane = app.layout().focus;
    app.status.get_mut(&pane).expect("pane status").agent = "codex".into();
    app.panes
        .get(&pane)
        .expect("pane")
        .engine
        .lock()
        .expect("engine")
        .advance(b"build finished successfully");

    assert!(app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Char(' '),
        KeyModifiers::CONTROL,
    ))));
    assert!(
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char('y'),
            KeyModifiers::NONE,
        ))),
        "the default prefix then y starts copy mode over a Codex transcript"
    );
    assert!(app.copy_mode.is_some());
}
