use super::*;
use std::sync::mpsc::channel;

use crate::terminal::appearance::ColorScheme;
use crate::terminal::keyboard::{KeyboardProtocol, KittyKeyboardFlags};
use crate::terminal::pty::KeyEncodingModes;

fn open_engine(
    cols: u16,
    rows: u16,
    tx: std::sync::mpsc::Sender<crate::terminal::pty::InputAction>,
    budget: usize,
) -> AlacrittyEngine {
    crate::terminal::kitty_graphics::set_kitty_pipeline(true);
    AlacrittyEngine::new(cols, rows, tx, budget)
}

fn feed_lines(e: &mut AlacrittyEngine, n: usize) {
    for i in 0..n {
        e.advance(format!("line{i}\r\n").as_bytes());
    }
}

fn budget_for_rows(cols: usize, rows: usize) -> usize {
    estimated_row_bytes(cols).saturating_mul(rows)
}

#[test]
fn history_metrics_cache_tracks_storage_changes_and_live_scroll() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
    feed_lines(&mut engine, 800);
    let dense = engine.history_metrics();
    assert_eq!(engine.history_metrics_cache.get(), Some(dense));
    let output_generation = engine.output_generation();
    engine.finish_output_batch();
    assert!(engine.history_metrics_cache.get().is_none());
    assert_eq!(engine.output_generation(), output_generation);
    let packed = engine.history_metrics();
    assert!(packed.packed_rows > dense.packed_rows);
    engine.scroll(10);
    let scrolled = engine.history_metrics();
    assert_eq!(scrolled.offset, 10);
    assert_eq!(scrolled.estimated_grid_bytes, packed.estimated_grid_bytes);
    assert_eq!(engine.history_metrics_cache.get(), Some(packed));
    engine.advance(b"\x1b[?1049hhello");
    assert!(engine.history_metrics_cache.get().is_none());
    assert_eq!(engine.history_metrics().retained_rows, 0);
    engine.advance(b"\x1b[?1049l");
    assert_eq!(engine.history_metrics().retained_rows, packed.retained_rows);
    engine.resize(40, 12);
    assert!(engine.history_metrics_cache.get().is_none());
    engine.history_metrics();
    engine.set_history_budget(budget_for_rows(40, 30));
    assert!(engine.history_metrics_cache.get().is_none());
    let small = engine.history_metrics();
    assert!(small.retained_rows <= 30);
    // Compare against a forced fresh computation, not another cache hit.
    engine.history_metrics_cache.set(None);
    assert_eq!(engine.history_metrics(), small);
}

/// Opt-in measurement of the synchronous pane-search scan before deciding
/// whether it needs a worker. No server or production session is involved.
#[test]
#[ignore]
fn pane_search_scan_benchmark() {
    use std::{hint::black_box, time::Instant};

    let max_rows = history_rows_for_budget(crate::config::SCROLLBACK_BYTES_MAX, 80);
    for rows in [1_000, 3_413, 10_000, 50_000, max_rows] {
        let (tx, _rx) = channel();
        let mut engine = open_engine(80, 24, tx, budget_for_rows(80, rows));
        let padding = "x".repeat(64);
        for row in 0..rows + 24 {
            engine.advance(format!("line{row:05} {padding}\r\n").as_bytes());
        }
        engine.finish_output_batch();
        let long_query = "q".repeat(crate::search::local::LOCAL_QUERY_BYTES);
        for needle in ["absent-token", "line", long_query.as_str()] {
            let matcher = crate::search::local::LiteralMatcher::new(needle, true).unwrap();
            let mut samples = Vec::new();
            for trial in 0..6 {
                let start = Instant::now();
                let mut hits = 0;
                let mut truncated = false;
                engine.try_for_each_retained_row(&mut |_row, line| {
                    let remaining = crate::search::local::LOCAL_MATCH_CAP.saturating_sub(hits);
                    if remaining == 0 {
                        truncated = matcher.has_match(line);
                    } else {
                        let (found, more) = matcher.spans(line, remaining);
                        hits += found.len();
                        truncated = more;
                    }
                    if truncated {
                        std::ops::ControlFlow::Break(())
                    } else {
                        std::ops::ControlFlow::Continue(())
                    }
                });
                black_box((hits, truncated));
                if trial > 0 {
                    samples.push(start.elapsed().as_secs_f64() * 1_000.0);
                }
            }
            samples.sort_by(f64::total_cmp);
            eprintln!(
                "pane_search_scan rows={rows} query_bytes={} retained={} median_ms={:.3} max_ms={:.3}",
                needle.len(), engine.retained_row_count(), samples[samples.len() / 2], samples[samples.len() - 1],
            );
        }
    }
}

/// Opt-in inspection benchmark. No child processes or production sessions.
#[test]
#[ignore]
fn history_inspection_benchmark() {
    use std::{hint::black_box, time::Instant};
    for count in [1, 20, 50] {
        let mut engines = Vec::new();
        for _ in 0..count {
            let (tx, _rx) = channel();
            let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 10_000));
            feed_lines(&mut engine, 10_024);
            engine.finish_output_batch();
            engines.push(engine);
        }
        for trial in 1..=3 {
            for engine in &engines {
                black_box(engine.history_metrics());
            }
            let start = Instant::now();
            for _ in 0..100 {
                for engine in &engines {
                    black_box(engine.history_metrics());
                }
            }
            eprintln!(
                "history_inspection panes={count} rows=10000 trial={trial} us_per_fleet={:.3}",
                start.elapsed().as_secs_f64() * 1_000_000.0 / 100.0
            );
        }
    }
}

/// Measure the lock-held maintenance boundary separately from ingestion.
/// Opt-in only: no timers, production instrumentation, or child processes.
#[test]
#[ignore]
fn history_maintenance_benchmark() {
    use std::{hint::black_box, io::Write, time::Instant};
    for styled in [false, true] {
        let mut corpus = Vec::new();
        for row in 0..10_024usize {
            for column in 0..80usize {
                let value = row.wrapping_mul(7919).wrapping_add(column * 104729);
                if styled {
                    write!(
                        &mut corpus,
                        "\x1b[38;2;{};{};{}m",
                        value % 256,
                        (value >> 8) % 256,
                        (value >> 16) % 256
                    )
                    .unwrap();
                }
                corpus.push(b'!' + (value % 94) as u8);
            }
            corpus.extend_from_slice(b"\r\n");
        }
        for trial in 1..=3 {
            let (tx, _rx) = channel();
            let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 10_000));
            engine.advance(&corpus);
            let start = Instant::now();
            let mut steps = Vec::new();
            loop {
                let step = Instant::now();
                let more = engine.finish_output_batch_step();
                steps.push(step.elapsed().as_secs_f64() * 1000.0);
                if !more {
                    break;
                }
            }
            let elapsed = start.elapsed();
            steps.sort_by(f64::total_cmp);
            let metrics = black_box(engine.history_metrics());
            eprintln!("history_maintenance styled={styled} trial={trial} rows={} packed_rows={} milliseconds={:.3} turns={} step_p95_ms={:.3} step_p99_ms={:.3} step_max_ms={:.3}", metrics.retained_rows, metrics.packed_rows.unwrap_or(0), elapsed.as_secs_f64() * 1000.0, steps.len(), steps[(steps.len()-1)*95/100], steps[(steps.len()-1)*99/100], steps.last().unwrap());
        }
    }
}

#[test]
fn incremental_history_maintenance_is_lossless_and_restarts_after_mutation() {
    fn rows(engine: &AlacrittyEngine) -> Vec<String> {
        let mut rows = Vec::new();
        engine.for_each_retained_row(&mut |_, text| rows.push(text.to_owned()));
        rows
    }
    let (tx, _rx) = channel();
    let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 10_000));
    for i in 0..1024 {
        engine.advance(format!("row {i} cafe\u{301} 界\r\n").as_bytes());
    }
    let before = rows(&engine);
    assert!(
        engine.finish_output_batch_step(),
        "large backlog takes multiple turns"
    );
    let packed = engine.history_metrics().packed_rows.unwrap();
    assert!(packed > 0 && packed <= 512);
    assert_eq!(before, rows(&engine));
    engine.advance(b"new output\r\n");
    engine.resize(90, 24);
    let after_mutation = rows(&engine);
    let mut turns = 0;
    while engine.finish_output_batch_step() {
        turns += 1;
        assert!(turns < 200, "quiet backlog must finish without new output");
    }
    assert!(turns > 0);
    assert!(!engine.history_maintenance_pending());
    assert_eq!(after_mutation, rows(&engine));
    let metrics = engine.history_metrics();
    assert_eq!(
        metrics.packed_rows.unwrap(),
        metrics.retained_rows.saturating_sub(128)
    );
    assert!(
        !engine.finish_output_batch_step(),
        "no idle maintenance work"
    );
    engine.advance(b"\x1b]2;title only\x07");
    assert!(
        !engine.finish_output_batch_step(),
        "packed frontier avoids a full quiet-history scan"
    );
    let blocks = engine.history_metrics().packed_blocks;
    engine.advance(b"one more line\r\n");
    assert!(!engine.finish_output_batch_step());
    assert_eq!(
        engine.history_metrics().packed_blocks,
        blocks,
        "trickle output retains the minimum batch size"
    );
}

#[test]
fn title_changes_force_full_damage_until_matching_acknowledgement() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(24, 4, tx, budget_for_rows(24, 20));
    assert!(engine.acknowledge_damage(engine.output_generation()));
    engine.advance(b"\x1b[22;0t\x1b]2;review\x07");
    let changed = engine.damage_snapshot();
    assert_eq!(changed.kind, DamageKind::Full);
    engine.advance(b"ordinary output");
    assert!(!engine.acknowledge_damage(changed.generation));
    assert_eq!(engine.damage_snapshot().kind, DamageKind::Full);
    assert!(engine.acknowledge_damage(engine.output_generation()));
    engine.advance(b"\x1b]2;review\x07!");
    assert_eq!(engine.damage_snapshot().kind, DamageKind::Partial);
    engine.advance(b"\x1b[23;0t");
    assert_eq!(engine.damage_snapshot().kind, DamageKind::Full);
    assert!(engine.title().is_none());
}

#[test]
fn snapshot_replays_live_unicode_cells_independent_of_scroll() {
    for cols in [8, 24] {
        let (tx, _rx) = channel();
        let mut source = open_engine(cols, 4, tx, budget_for_rows(cols as usize, 40));
        feed_lines(&mut source, 15);
        source.advance("\x1b[2J\x1b[H界Aé e\u{301}\r\n♥\u{fe0f}X\r\n👩\u{200d}💻Z\r\n\x1b[1;3;4;8;9;38;2;2;3;4;48;5;12m界B\x1b[0m".as_bytes());
        let snapshot = source.snapshot_ansi();
        source.scroll(8);
        let offset = source.term.grid().display_offset();
        let cursor = source.term.grid().cursor.point;
        assert!(offset > 0);
        assert_eq!(source.snapshot_ansi(), snapshot);
        assert_eq!(source.term.grid().display_offset(), offset);
        assert_eq!(source.term.grid().cursor.point, cursor);
        assert!(!snapshot.contains("line"), "history must not be serialized");

        let (tx, _rx) = channel();
        let mut replay = open_engine(cols, 4, tx, budget_for_rows(cols as usize, 40));
        replay.advance(snapshot.as_bytes());
        for line in 0..4 {
            for col in 0..cols {
                let point = Point::new(Line(line), Column(col as usize));
                let expected = &source.term.grid()[point];
                let actual = &replay.term.grid()[point];
                assert_eq!(actual.c, expected.c, "{cols}: {point:?}");
                assert_eq!(actual.zerowidth(), expected.zerowidth());
                assert_eq!(map_color(actual.fg), map_color(expected.fg));
                assert_eq!(map_color(actual.bg), map_color(expected.bg));
                assert_eq!(map_flags(actual.flags), map_flags(expected.flags));
            }
        }
    }
}

#[test]
fn snapshot_preserves_right_edge_and_blank_rows_after_resize() {
    let (tx, _rx) = channel();
    let mut source = open_engine(8, 4, tx, budget_for_rows(8, 20));
    source.advance("123456界\r\n\r\nlast".as_bytes());
    source.resize(12, 4);
    let snapshot = source.snapshot_ansi();
    let (tx, _rx) = channel();
    let mut replay = open_engine(12, 4, tx, budget_for_rows(12, 20));
    replay.advance(snapshot.as_bytes());
    assert_eq!(replay.snapshot_ansi(), snapshot);
    // ED2 retains the initial blank cursor row; replay adds no scrolling.
    assert_eq!(replay.term.grid().history_size(), 1);
}

#[test]
fn visible_rows_retain_osc8_targets_and_spans() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(24, 2, tx, budget_for_rows(24, 20));
    engine.advance(
        b"before \x1b]8;id=claude;file:///repo/src/main.rs\x1b\\main.rs\x1b]8;;\x1b\\ after",
    );

    let rows = engine.visible_rows_aligned();
    let hyperlink = rows.hyperlink_at(0, 8).expect("OSC 8 target retained");
    assert_eq!(hyperlink.uri(), "file:///repo/src/main.rs");
    assert_eq!(hyperlink.spans(), &[(0, 7, 14)]);
    assert!(rows.hyperlink_at(0, 6).is_none());
    assert!(rows.hyperlink_at(0, 14).is_none());

    let mut linked = Vec::new();
    engine.for_each_linked_cell(&mut |row, col, symbol, _, uri| {
        if let Some(uri) = uri {
            linked.push((row, col, symbol.to_string(), uri.to_string()));
        }
    });
    assert_eq!(linked.len(), 7);
    assert_eq!(
        linked[0],
        (0, 7, "m".into(), "file:///repo/src/main.rs".into())
    );
}

#[test]
fn partial_damage_carries_sparse_osc8_spans() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(40, 2, tx, budget_for_rows(40, 20));
    let initial = engine.damage_snapshot();
    assert!(engine.acknowledge_damage(initial.generation));
    engine.recycle_damage_snapshot(initial);

    engine.advance(
        b"\x1b]8;id=claude;file:///repo/server/task.mjs\x1b\\server/task.mjs\x1b]8;;\x1b\\",
    );
    let damage = engine.damage_snapshot();
    assert_eq!(damage.kind, DamageKind::Partial);
    assert_eq!(damage.rows.len(), 1);
    assert_eq!(damage.rows[0].hyperlinks.len(), 1);
    assert_eq!(damage.rows[0].hyperlinks[0].start, 0);
    assert_eq!(damage.rows[0].hyperlinks[0].end, 15);
    assert_eq!(
        damage.rows[0].hyperlinks[0].uri,
        "file:///repo/server/task.mjs"
    );
}

/// `screen_rows` reads the live frame; `visible_rows` follows the user.
#[test]
fn screen_rows_ignore_the_scrollback_viewport() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(24, 3, tx, budget_for_rows(24, 40));
    engine.advance(b"old prompt\r\n");
    for i in 0..10 {
        engine.advance(format!("line {i}\r\n").as_bytes());
    }
    engine.advance(b"live prompt");

    engine.scroll(10);
    assert!(
        engine.scroll_offset() > 0,
        "precondition: the viewport is scrolled into history"
    );
    assert!(
        engine.visible_rows().join("\n").contains("old prompt"),
        "precondition: the user is looking at the old frame"
    );
    let screen = engine.screen_rows().join("\n");
    assert!(screen.contains("live prompt"), "{screen}");
    assert!(!screen.contains("old prompt"), "{screen}");
}

#[test]
fn damage_snapshot_is_owned_bounded_and_generation_safe() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(8, 3, tx, budget_for_rows(8, 20));

    let initial = engine.damage_snapshot();
    assert_eq!(initial.kind, DamageKind::Full);
    assert!(initial.rows.is_empty());
    assert!(engine.acknowledge_damage(initial.generation));
    engine.recycle_damage_snapshot(initial);

    engine.advance("A界e\u{301}".as_bytes());
    let first = engine.damage_snapshot();
    assert_eq!(first.kind, DamageKind::Partial);
    assert_eq!(first.rows.len(), 1);
    assert_eq!(first.rows[0].row, 0);
    assert!(first.rows[0].cells.len() <= 8);
    assert!(first.rows[0]
        .cells
        .iter()
        .any(|cell| cell.character == '界' && cell.zero_width.is_empty()));
    assert!(first.rows[0]
        .cells
        .iter()
        .any(|cell| cell.character == 'e' && cell.zero_width.as_ref() == ['\u{301}']));

    // Output arriving after capture invalidates the acknowledgement. The
    // newer byte and the old damage must both survive in the next snapshot.
    engine.advance(b"Z");
    assert!(!engine.acknowledge_damage(first.generation));
    let first_generation = first.generation;
    engine.recycle_damage_snapshot(first);
    let second = engine.damage_snapshot();
    assert!(second.generation > first_generation);
    assert!(second.rows.iter().any(|row| row.row == 0));
    assert!(engine.acknowledge_damage(second.generation));
    engine.recycle_damage_snapshot(second);
    let cursor_only = engine.damage_snapshot();
    assert!(cursor_only.rows.len() <= 1, "only cursor damage remains");
    engine.recycle_damage_snapshot(cursor_only);
}

#[test]
fn partial_damage_reuses_row_and_cell_storage() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 20));

    let initial = engine.damage_snapshot();
    assert!(engine.acknowledge_damage(initial.generation));
    engine.recycle_damage_snapshot(initial);

    engine.advance(b"first");
    let first = engine.damage_snapshot();
    assert_eq!(first.kind, DamageKind::Partial);
    assert_eq!(first.rows.len(), 1);
    let row_ptr = first.rows.as_ptr();
    let cell_ptr = first.rows[0].cells.as_ptr();
    let row_capacity = first.rows.capacity();
    let cell_capacity = first.rows[0].cells.capacity();
    assert!(engine.acknowledge_damage(first.generation));
    engine.recycle_damage_snapshot(first);

    engine.advance(b"\rsecond");
    let second = engine.damage_snapshot();
    assert_eq!(second.kind, DamageKind::Partial);
    assert_eq!(second.rows.as_ptr(), row_ptr);
    assert_eq!(second.rows.capacity(), row_capacity);
    assert_eq!(second.rows[0].cells.as_ptr(), cell_ptr);
    assert_eq!(second.rows[0].cells.capacity(), cell_capacity);
    assert!(engine.acknowledge_damage(second.generation));
    engine.recycle_damage_snapshot(second);
}

#[test]
fn structural_terminal_changes_force_full_damage() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(8, 3, tx, budget_for_rows(8, 20));

    let initial = engine.damage_snapshot();
    assert!(engine.acknowledge_damage(initial.generation));
    engine.recycle_damage_snapshot(initial);

    engine.advance(b"\x1b[31;1mX");
    let styled = engine.damage_snapshot();
    assert_eq!(styled.kind, DamageKind::Partial);
    let cell = styled.rows[0]
        .cells
        .iter()
        .find(|cell| cell.character == 'X')
        .expect("styled cell captured");
    assert_eq!(cell.style.fg, Color::Indexed(1));
    assert!(cell.style.mods.contains(Modifier::BOLD));
    assert!(engine.acknowledge_damage(styled.generation));
    engine.recycle_damage_snapshot(styled);

    engine.resize(10, 4);
    let resized = engine.damage_snapshot();
    assert_eq!(resized.kind, DamageKind::Full);
    assert!(resized.rows.is_empty());
    assert!(engine.acknowledge_damage(resized.generation));
    engine.recycle_damage_snapshot(resized);

    engine.advance(b"\x1b[?1049h");
    let alternate_screen = engine.damage_snapshot();
    assert_eq!(alternate_screen.kind, DamageKind::Full);
    assert!(engine.acknowledge_damage(alternate_screen.generation));
    engine.recycle_damage_snapshot(alternate_screen);
}

// docs/07: agent detection must read the **live** screen, never the
// scrolled-back viewport. Scrollback preserves the spinner/interrupt frames
// an agent printed earlier, so a user scrolling up would otherwise drag a
// stale "working" marker into the detection window and the pane would read
// as Working while the agent sits idle.
// Regression: `display_iter` yields *negative* lines once scrolled into
// history, so skipping `r < 0` progressively blanked the pane — at the top of
// history it drew nothing at all, and a selection there copied nothing.
// Scrollback is the dominant per-pane memory cost, so it is user-set
// (Settings → Layout). Lowering the limit must *drop* the excess history
// immediately, not just apply to new panes.
#[test]
fn scrollback_limit_is_honored_and_shrinks_live() {
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 5, tx, budget_for_rows(20, 100));
    feed_lines(&mut e, 400);
    assert_eq!(
        e.history_len(),
        100,
        "history is capped at the configured limit"
    );

    // Lowering it reclaims immediately…
    e.set_history_budget(budget_for_rows(20, 20));
    assert_eq!(e.history_len(), 20, "excess history is dropped on the spot");
    let compacted = e.history_metrics();
    assert_eq!(
        compacted.cache_bytes,
        Some(0),
        "budget shrink releases cached rows"
    );
    assert!(
        !compacted.exact_bytes,
        "dynamic cell allocations remain estimated"
    );
    assert!(compacted.estimated_grid_bytes > 0);
    // …and the viewport can't be left scrolled past the new end.
    e.scroll_to_top();
    assert!(e.scroll_offset() <= 20);

    // Raising it takes effect as new output accumulates.
    e.set_history_budget(budget_for_rows(20, 200));
    feed_lines(&mut e, 400);
    assert_eq!(e.history_len(), 200, "the raised limit is used");
}

#[test]
fn cold_history_compacts_losslessly_and_survives_reflow() {
    let (tx, _rx) = channel();
    // Size the budget for the wider post-reflow grid so width-dependent
    // history accounting does not intentionally evict the oldest rows.
    let mut e = open_engine(40, 5, tx, budget_for_rows(80, 500));
    e.advance(b"\x1b[38;2;12;200;155mCOLOR\x1b[0m cafe\xcc\x81 \x1b]8;;https://luvus.dev\x1b\\LINK\x1b]8;;\x1b\\\r\n");
    assert!(e.detection_text(100).contains("cafe\u{301}"));
    feed_lines(&mut e, 300);
    e.finish_output_batch();

    let before = e.history_metrics();
    assert!(before.compacted_rows.unwrap_or(0) > 0);
    assert!(before.allocated_cells.unwrap_or(0) > 0);
    assert!(before.packed_blocks.unwrap_or(0) > 0);
    assert!(before.packed_rows.unwrap_or(0) >= 64);
    assert!(before.packed_bytes.unwrap_or(usize::MAX) < before.estimated_grid_bytes);
    assert!(
        before.allocation_count.unwrap_or(usize::MAX) <= before.retained_rows + 16,
        "bounded reusable row buffers may retain one allocation per row plus block metadata"
    );

    e.scroll_to_top();
    let mut rendered = Vec::new();
    e.for_each_cell(&mut |_row, _column, symbol, style| {
        if symbol != " " {
            rendered.push((symbol.to_string(), style.fg));
        }
    });
    assert!(rendered.iter().any(|(symbol, _)| symbol == "e\u{301}"));
    assert!(rendered
        .iter()
        .any(|(symbol, color)| { symbol == "C" && *color == Color::Rgb(12, 200, 155) }));
    assert!(e.visible_rows().join("\n").contains("LINK"));
    let retained = e
        .retained_row_text(0)
        .expect("oldest feature row remains readable");
    assert!(retained.contains("cafe\u{301}"));

    // Exercise width reflow without changing the viewport height. Growing
    // the viewport intentionally consumes the oldest history rows in
    // Alacritty, which is a separate terminal semantic from reflow.
    e.resize(80, 5);
    e.finish_output_batch(); // reflow packing is deferred to maintenance
    e.scroll_to_top();
    let after = e.history_metrics();
    assert!(after.compacted_rows.unwrap_or(0) > 0);
    assert!(after.packed_blocks.unwrap_or(0) > 0);
    let mut retained = String::new();
    e.for_each_retained_row(&mut |_row, text| {
        retained.push_str(text);
        retained.push('\n');
    });
    assert!(retained.contains("COLOR"));
    assert!(retained.contains("LINK"));
}

#[test]
fn dense_history_width_reflow_preserves_oldest_feature_row() {
    let (tx, _rx) = channel();
    let mut e = open_engine(40, 5, tx, budget_for_rows(40, 500));
    e.advance(b"OLDEST FEATURE\r\n");
    // Stay below the cold-packing threshold so this remains the dense
    // representation control for the packed-history test above.
    feed_lines(&mut e, 150);
    e.resize(80, 5);

    let mut retained = String::new();
    e.for_each_retained_row(&mut |_row, text| {
        retained.push_str(text);
        retained.push('\n');
    });
    assert!(retained.contains("OLDEST FEATURE"));
}

#[test]
fn selection_and_capture_cross_packed_and_hot_history() {
    let (tx, _rx) = channel();
    let mut e = open_engine(40, 5, tx, budget_for_rows(40, 1_000));
    e.advance(b"PACKED START\r\n");
    feed_lines(&mut e, 300);
    e.advance(b"HOT END\r\n");
    e.finish_output_batch();
    assert!(e.history_metrics().packed_rows.unwrap_or(0) > 0);

    let mut start = None;
    let mut end = None;
    e.for_each_retained_row(&mut |row, text| {
        if text == "PACKED START" {
            start = Some(row);
        }
        if text == "HOT END" {
            end = Some(row);
        }
    });
    let (start, end) = (start.expect("packed row"), end.expect("hot row"));
    let selected = e
        .retained_selection_text(((start, 0), (end, 6)))
        .expect("cross-boundary selection");
    assert!(selected.starts_with("PACKED START\nline0"));
    assert!(selected.ends_with("HOT END"));

    let capture = e.backend_capture(CaptureMode::RecentUnwrapped, 400, false, 64 * 1024);
    assert!(capture.text.contains("PACKED START"));
    assert!(capture.text.contains("HOT END"));
}

#[test]
fn shrinking_history_releases_packed_blocks() {
    let (tx, _rx) = channel();
    let mut e = open_engine(40, 5, tx, budget_for_rows(40, 1_000));
    feed_lines(&mut e, 300);
    e.finish_output_batch();
    assert!(e.history_metrics().packed_blocks.unwrap_or(0) > 0);

    e.set_history_budget(budget_for_rows(40, 20));
    let metrics = e.history_metrics();
    assert_eq!(e.history_len(), 20);
    assert_eq!(metrics.packed_blocks, Some(0));
    assert_eq!(metrics.packed_rows, Some(0));
}

#[test]
fn output_generation_advances_only_with_parser_input() {
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 5, tx, budget_for_rows(20, 20));
    assert_eq!(e.output_generation(), 0);
    e.advance(b"hello");
    assert_eq!(e.output_generation(), 1);
    e.resize(40, 10);
    assert_eq!(
        e.output_generation(),
        1,
        "resize uses the explicit force path"
    );
    e.advance(b" world");
    assert_eq!(e.output_generation(), 2);
}

#[test]
fn retained_selection_preserves_unicode_scripts_and_clusters() {
    let samples = [
        "你好，世界",
        "こんにちは",
        "안녕하세요",
        "مرحبا",
        "שלום",
        "नमस्ते",
        "สวัสดี",
        "cafe\u{301}",
        "🖥️ coding",
        "👩‍💻 pair",
    ];

    for sample in samples {
        let (tx, _rx) = channel();
        let mut engine = open_engine(80, 3, tx, budget_for_rows(80, 20));
        engine.advance(format!("\x1b[H\x1b[2J{sample}").as_bytes());
        let row = (0..engine.retained_row_count())
            .find(|row| engine.retained_row_text(*row).as_deref() == Some(sample))
            .expect("sample retained row");
        let layout = engine
            .retained_row_layout(row)
            .expect("retained row layout");
        let selected = engine
            .retained_selection_text(((row, 0), (row, layout.last_column())))
            .expect("selected row");
        assert_eq!(selected, sample, "Unicode selection changed {sample:?}");
    }
}

#[test]
fn retained_selection_uses_visual_columns_for_mixed_cjk_text() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(40, 4, tx, budget_for_rows(40, 20));
    engine.advance("\x1b[H\x1b[2J你好，hello.\r\nمرحبا world".as_bytes());
    let first = (0..engine.retained_row_count())
        .find(|row| engine.retained_row_text(*row).as_deref() == Some("你好，hello."))
        .expect("first retained row");
    let second = (0..engine.retained_row_count())
        .find(|row| engine.retained_row_text(*row).as_deref() == Some("مرحبا world"))
        .expect("second retained row");

    assert_eq!(
        engine
            .retained_selection_text(((first, 0), (first, 3)))
            .as_deref(),
        Some("你好")
    );
    assert_eq!(
        engine
            .retained_selection_text(((first, 1), (first, 2)))
            .as_deref(),
        Some("你好"),
        "starting on a wide spacer still includes its complete glyph"
    );
    let second_layout = engine
        .retained_row_layout(second)
        .expect("second row layout");
    assert_eq!(
        engine
            .retained_selection_text(((first, 0), (second, second_layout.last_column())))
            .as_deref(),
        Some("你好，hello.\nمرحبا world")
    );
}

#[test]
fn retained_selection_uses_linear_cells_across_hard_lines() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(40, 5, tx, budget_for_rows(40, 20));
    engine.advance(b"\x1b[H\x1b[2J - first\r\n - second\r\n - third");
    let mut rows = Vec::new();
    engine.for_each_retained_row(&mut |row, text| {
        if text.starts_with(" - ") {
            rows.push(row);
        }
    });
    assert_eq!(rows.len(), 3);

    assert_eq!(
        engine
            .retained_selection_text(((rows[0], 1), (rows[2], 7)))
            .as_deref(),
        Some("- first\n - second\n - third"),
        "only the first row starts at the anchor column"
    );
}

#[test]
fn retained_selection_preserves_selected_indentation() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(40, 6, tx, budget_for_rows(40, 20));
    engine.advance(
        b"\x1b[H\x1b[2J    first\r\n    second\r\n      nested\r\nprefix chosen\r\nstarts-left",
    );
    let mut rows = Vec::new();
    engine.for_each_retained_row(&mut |row, text| {
        if !text.is_empty() {
            rows.push((row, text.to_string()));
        }
    });

    let first = rows
        .iter()
        .find(|(_, text)| text == "    first")
        .map(|(row, _)| *row)
        .expect("indented prose row");
    assert_eq!(
        engine
            .retained_selection_text(((first, 4), (first + 2, 11)))
            .as_deref(),
        Some("first\n    second\n      nested"),
        "selected indentation on continuation rows remains content"
    );

    let chosen = rows
        .iter()
        .find(|(_, text)| text == "prefix chosen")
        .map(|(row, _)| *row)
        .expect("mid-line selection row");
    assert_eq!(
        engine
            .retained_selection_text(((chosen, 7), (chosen + 1, 10)))
            .as_deref(),
        Some("chosen\nstarts-left"),
        "text before the anchor disables margin cleanup on following rows"
    );
}

#[test]
fn retained_selection_preserves_wide_whitespace_cells() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(40, 4, tx, budget_for_rows(40, 20));
    engine.advance("\x1b[H\x1b[2J　first\r\n　second".as_bytes());
    let mut rows = Vec::new();
    engine.for_each_retained_row(&mut |row, text| {
        if text.ends_with("first") || text.ends_with("second") {
            rows.push(row);
        }
    });
    assert_eq!(rows.len(), 2);

    assert_eq!(
        engine
            .retained_selection_text(((rows[0], 2), (rows[1], 7)))
            .as_deref(),
        Some("first\n　second")
    );
}

#[test]
fn retained_selection_joins_soft_wraps_and_keeps_hard_breaks() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(5, 4, tx, budget_for_rows(5, 20));
    engine.advance(b"abcdefghij\r\nnext");

    let mut rows = Vec::new();
    engine.for_each_retained_row(&mut |row, text| {
        if !text.is_empty() {
            rows.push((row, text.to_string()));
        }
    });
    let first = rows
        .iter()
        .find(|(_, text)| text == "abcde")
        .map(|(row, _)| *row)
        .expect("first soft-wrapped row");
    let last = rows
        .iter()
        .find(|(_, text)| text == "next")
        .map(|(row, _)| *row)
        .expect("hard-line row");

    assert_eq!(
        engine
            .retained_selection_text(((first, 0), (last, 3)))
            .as_deref(),
        Some("abcdefghij\nnext")
    );
}

#[test]
fn scrolled_back_still_renders_and_copies_history() {
    let (tx, _rx) = channel();
    let mut e = open_engine(40, 6, tx, budget_for_rows(40, 2_000));
    e.advance(b"OLDEST\r\n");
    feed_lines(&mut e, 40);

    let cells = |e: &AlacrittyEngine| {
        let mut n = 0usize;
        e.for_each_cell(&mut |_r, _c, sym, _cell| {
            if sym != " " {
                n += 1
            }
        });
        n
    };
    assert!(cells(&e) > 0, "live screen draws");

    e.scroll_to_top();
    assert!(e.scroll_offset() > 0, "we are in history");
    assert!(
        cells(&e) > 0,
        "the top of history must still draw — this rendered blank before"
    );
    let visible = e.visible_rows().join("\n");
    assert!(
        visible.contains("OLDEST"),
        "history text is selectable/copyable: {visible:?}"
    );
}

#[test]
fn retained_row_visitor_stops_when_requested() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(40, 6, tx, budget_for_rows(40, 2_000));
    feed_lines(&mut engine, 40);
    let mut visited = 0usize;

    engine.try_for_each_retained_row(&mut |_index, _line| {
        visited += 1;
        if visited == 3 {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    });

    assert_eq!(visited, 3);
}

#[test]
fn rows_text_dumps_full_history_oldest_first() {
    let (tx, _rx) = channel();
    let mut e = open_engine(40, 6, tx, budget_for_rows(40, 2_000));
    feed_lines(&mut e, 40); // line0..line39; only ~6 fit the live screen
    let mut rows = Vec::new();
    e.for_each_retained_row(&mut |_index, line| rows.push(line.to_string()));
    assert_eq!(e.retained_row_count(), rows.len());
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(e.retained_row_text(index).as_ref(), Some(row));
    }
    assert_eq!(e.retained_row_text(rows.len()), None);
    let i0 = rows
        .iter()
        .position(|r| r.contains("line0"))
        .expect("oldest history line present");
    let i39 = rows
        .iter()
        .position(|r| r.contains("line39"))
        .expect("newest live line present");
    assert!(i0 < i39, "oldest first: {i0} < {i39}");
    assert_eq!(e.scroll_offset(), 0, "reading rows_text is read-only");
}

#[test]
fn scroll_to_lands_and_clamps() {
    let (tx, _rx) = channel();
    let mut e = open_engine(40, 6, tx, budget_for_rows(40, 2_000));
    feed_lines(&mut e, 40);
    let hist = e.history_len();
    assert!(hist > 0, "there is history to land in");
    e.scroll_to(hist);
    assert_eq!(e.scroll_offset(), hist, "landed at the requested offset");
    e.scroll_to(hist + 100);
    assert_eq!(e.scroll_offset(), hist, "clamped to the history length");
    e.scroll_to(0);
    assert_eq!(e.scroll_offset(), 0, "offset 0 returns to the live bottom");
}

#[test]
fn for_each_cell_emits_the_whole_grapheme_cluster() {
    let (tx, _rx) = channel();
    let mut e = open_engine(40, 3, tx, budget_for_rows(40, 200));
    // 🖥️ = U+1F5A5 (desktop computer) + U+FE0F (VS16). Alacritty stores the
    // VS16 as a `zerowidth` attachment on the base cell; emitting only the
    // base char rendered a bare monochrome glyph or a tofu box.
    e.advance("🖥️A".as_bytes());

    let mut syms: Vec<(u16, String)> = Vec::new();
    e.for_each_cell(&mut |_r, c, sym, _cell| {
        if sym != " " {
            syms.push((c, sym.to_string()));
        }
    });

    let emoji = syms.iter().find(|(c, _)| *c == 0).map(|(_, s)| s.as_str());
    assert_eq!(
        emoji,
        Some("🖥\u{fe0f}"),
        "the base char and its VS16 must arrive together as one symbol"
    );
    assert!(
        syms.iter().any(|(_, s)| s == "A"),
        "the following glyph still renders: {syms:?}"
    );
}

#[test]
fn detection_text_ignores_scrollback_offset() {
    let (tx, _rx) = channel();
    let mut e = open_engine(40, 5, tx, budget_for_rows(40, 2_000));
    // An old turn that was working, now scrolled far above the live screen.
    e.advance(b"\xE2\xA0\xB9 Thinking... (esc to interrupt)\r\n");
    feed_lines(&mut e, 40);
    // The live bottom is quiet.
    e.advance(b"$ \r\n");

    let live = e.detection_text(14);
    assert!(
        !live.contains("esc to interrupt"),
        "live screen has no stale marker: {live:?}"
    );

    // Walk the whole history: at *every* offset the detection window must
    // still describe the live screen, so no scroll position can fabricate a
    // working marker.
    e.scroll_to_top();
    let top = e.scroll_offset();
    assert!(top > 0, "there is history to scroll through");
    e.scroll_to_bottom();
    for _ in 0..top {
        e.scroll(1);
        let at = e.detection_text(14);
        assert_eq!(
            at,
            live,
            "detection text changed at scroll offset {}",
            e.scroll_offset()
        );
        assert!(
            !at.contains("esc to interrupt"),
            "scrolling resurrected an old working marker at offset {}",
            e.scroll_offset()
        );
    }
}

#[test]
fn non_empty_detection_reaches_prompts_above_blank_footer_rows() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(60, 8, tx, budget_for_rows(60, 2_000));
    engine.advance(b"Hermes needs your approval\r\nEnter to confirm");

    assert!(
        engine.detection_text(2).trim().is_empty(),
        "the ordinary two-row window is the blank terminal footer"
    );
    assert_eq!(
        engine.detection_text_non_empty(2),
        "Hermes needs your approval\nEnter to confirm"
    );
}

#[test]
fn scrollback_offset_moves_clamps_and_resets() {
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 5, tx, budget_for_rows(20, 2_000)); // 5 visible rows
    feed_lines(&mut e, 50); // 50 lines → ~45 in scrollback

    assert_eq!(e.scroll_offset(), 0, "starts live at the bottom");

    e.scroll(10);
    assert_eq!(e.scroll_offset(), 10, "scrolls up 10 lines into history");
    assert!(!e.cursor().visible, "cursor hidden while scrolled back");

    e.scroll_to_top();
    let top = e.scroll_offset();
    assert!(top > 10, "top of history is well above the live bottom");
    e.scroll(1000);
    assert_eq!(
        e.scroll_offset(),
        top,
        "cannot scroll past the top of history"
    );

    e.scroll(-1000);
    assert_eq!(e.scroll_offset(), 0, "cannot scroll below the live bottom");
    e.scroll(5);
    e.scroll_to_bottom();
    assert_eq!(e.scroll_offset(), 0, "snaps back to live");
    assert!(e.cursor().visible, "cursor returns once live");
}

#[test]
fn alt_screen_retains_bounded_capture_history_without_host_scrolling() {
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 5, tx, budget_for_rows(20, 20));
    e.advance(b"\x1b[?1049h"); // enter the alternate screen
    assert!(e.alt_screen());
    for i in 0..20 {
        e.advance(format!("alternate {i}\r\n").as_bytes());
    }
    assert!(
        e.history_len() > 0,
        "scrolled-off alternate rows are retained"
    );
    let capture = e.backend_capture(CaptureMode::RecentUnwrapped, 20, false, 4096);
    assert!(
        capture.text.contains("alternate 1"),
        "capture reaches rows no longer visible: {:?}",
        capture.text
    );
    e.scroll(5);
    assert_eq!(
        e.scroll_offset(),
        0,
        "the host viewport still never scrolls an alternate-screen app"
    );

    e.advance(b"\x1b[?1049l");
    assert!(!e.alt_screen());
    assert_eq!(
        e.history_len(),
        0,
        "alternate history is reclaimed instead of leaking into the primary screen"
    );
}

#[test]
fn packed_alternate_history_is_reclaimed_on_exit() {
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 5, tx, budget_for_rows(20, 500));
    e.advance(b"\x1b[?1049h");
    feed_lines(&mut e, 300);
    e.finish_output_batch();
    assert!(e.history_metrics().packed_blocks.unwrap_or(0) > 0);

    e.advance(b"\x1b[?1049l");
    e.finish_output_batch();
    let metrics = e.history_metrics();
    assert_eq!(metrics.packed_blocks, Some(0));
    assert_eq!(metrics.packed_rows, Some(0));
}

#[test]
fn alternate_history_displaces_primary_rows_only_as_it_grows() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(20, 5, tx, budget_for_rows(20, 20));
    feed_lines(&mut engine, 30);
    let primary_before = engine.history_len();
    assert_eq!(primary_before, 20);

    engine.advance(b"\x1b[?1049h");
    for i in 0..8 {
        engine.advance(format!("alternate {i}\r\n").as_bytes());
    }
    let alternate_rows = engine.history_len();
    assert!(alternate_rows > 0);
    engine.advance(b"\x1b[?1049l");

    let primary_after = engine.history_len();
    assert_eq!(
        primary_after + alternate_rows,
        primary_before,
        "alternate rows consume the shared budget one for one"
    );
    assert!(
        primary_after > primary_before / 2,
        "entering alternate mode alone does not discard half the primary transcript"
    );
}

#[test]
fn alternate_scroll_mode_is_reported() {
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 5, tx, budget_for_rows(20, 2_000));
    // Alacritty follows the terminal default: alternate scrolling starts
    // enabled, and an application can explicitly turn it off.
    assert!(e.alternate_scroll());
    e.advance(b"\x1b[?1007l");
    assert!(!e.alternate_scroll());
    e.advance(b"\x1b[?1007h");
    assert!(e.alternate_scroll());
}

#[test]
fn nested_keyboard_modes_are_tracked_across_config_updates() {
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 5, tx, budget_for_rows(20, 2_000));
    assert_eq!(e.keyboard_protocol(), KeyboardProtocol::Legacy);

    e.advance(b"\x1b[=31u");
    let all_flags = KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES
        | KittyKeyboardFlags::REPORT_EVENT_TYPES
        | KittyKeyboardFlags::REPORT_ALTERNATE_KEYS
        | KittyKeyboardFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
        | KittyKeyboardFlags::REPORT_ASSOCIATED_TEXT;
    let expected_protocol = KeyboardProtocol::Kitty { flags: all_flags };
    assert_eq!(e.keyboard_protocol(), expected_protocol);
    assert_eq!(
        KeyEncodingModes::from_engine(&e).protocol,
        expected_protocol,
        "pane key mode projection must retain every Kitty flag"
    );

    e.advance(b"\x1b[>1u");
    assert_eq!(
        e.keyboard_protocol(),
        KeyboardProtocol::Kitty {
            flags: KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES,
        }
    );

    e.advance(b"\x1b[=8u");
    assert_eq!(
        e.keyboard_protocol(),
        KeyboardProtocol::Kitty {
            flags: KittyKeyboardFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES,
        }
    );

    e.set_history_budget(budget_for_rows(20, 1_000));
    assert_eq!(
        e.keyboard_protocol(),
        KeyboardProtocol::Kitty {
            flags: KittyKeyboardFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES,
        },
        "changing scrollback settings must not disable the child keyboard protocol"
    );

    e.advance(b"\x1b[<u");
    assert_eq!(e.keyboard_protocol(), KeyboardProtocol::Legacy);
}

#[test]
fn mouse_tracking_modes_are_detected() {
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 5, tx, budget_for_rows(20, 2_000));
    assert!(!e.mouse_report(), "no tracking by default");
    assert!(!e.sgr_mouse());
    // A TUI agent enabling normal + SGR mouse reporting (DECSET 1000, 1006).
    e.advance(b"\x1b[?1000h\x1b[?1006h");
    assert!(e.mouse_report(), "wheel should be forwarded to the app");
    assert!(e.sgr_mouse(), "reports use the SGR encoding");
    assert!(!e.mouse_drag(), "click-only tracking: no drag reports");
    // Button-event tracking (1002) adds press-and-move reporting.
    e.advance(b"\x1b[?1002h");
    assert!(e.mouse_drag(), "drag tracking requested");
    assert!(!e.mouse_motion(), "1002 is not any-motion hover tracking");
    // Any-motion tracking (1003) adds hover reporting too.
    e.advance(b"\x1b[?1003h");
    assert!(e.mouse_motion());
    // Disabling it hands the wheel back to luvus's scrollback.
    e.advance(b"\x1b[?1003l\x1b[?1002l\x1b[?1000l");
    assert!(!e.mouse_report());
    assert!(!e.mouse_drag());
    assert!(!e.mouse_motion());
}

#[test]
fn pi_fullscreen_mouse_modes_are_detected() {
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 5, tx, budget_for_rows(20, 2_000));

    // Pi fullscreen enters the alternate screen, disables autowrap, and
    // enables normal, button-motion, focus, and SGR mouse reporting.
    e.advance(b"\x1b[?1049h\x1b[?7l\x1b[?1000h\x1b[?1002h\x1b[?1004h\x1b[?1006h");

    assert!(e.alt_screen());
    assert!(e.mouse_report());
    assert!(e.sgr_mouse());
}

#[test]
fn codex_composer_region_finds_the_real_default_background_layout() {
    let (tx, _rx) = channel();
    let mut e = open_engine(40, 8, tx, budget_for_rows(40, 2_000));
    // Codex leaves one blank padding row above and below its `›` prompt.
    e.advance("\x1b[2;1H› Write tests".as_bytes());

    assert_eq!(
        e.codex_composer_region(),
        Some(CodexComposerRegion { top: 0, bottom: 2 })
    );

    // A prompt-looking transcript line without the padding geometry must
    // not be restyled as the active composer.
    e.advance(b"\x1b[1;1Htranscript\x1b[2;1H");
    assert_eq!(e.codex_composer_region(), None);
}

/// Rows 17 to 23 of an 80x24 Codex 0.174.0 screen on Windows, where
/// ConPTY keeps the background-colour query from reaching Luvus.
fn codex_region_for_rows(top: &str, bottom: &str) -> Option<CodexComposerRegion> {
    let (tx, _rx) = channel();
    let mut e = open_engine(80, 24, tx, budget_for_rows(80, 2_000));
    e.advance(
        format!(
            "\x1b[18;1H\x1b[2m• \x1b[0mOriented.\
                 \x1b[20;1H\x1b[38;5;244m{top}\x1b[0m\
                 \x1b[21;1H\x1b[1m›\x1b[0m \x1b[2mAsk Codex to do anything\x1b[0m\
                 \x1b[22;1H\x1b[38;5;244m{bottom}\x1b[0m\
                 \x1b[23;1H  mock-model low · D:\\work · Mock session\
                 \x1b[24;1H  ← for agents · ? for shortcuts\
                 \x1b[21;3H"
        )
        .as_bytes(),
    );
    e.codex_composer_region()
}

#[test]
fn codex_composer_region_accepts_a_box_drawn_with_rails_or_blank_rows() {
    let rail = "─".repeat(80);
    let region = Some(CodexComposerRegion {
        top: 19,
        bottom: 21,
    });

    assert_eq!(codex_region_for_rows(&rail, &rail), region);
    assert_eq!(codex_region_for_rows("", ""), region);
}

#[test]
fn codex_composer_region_rejects_an_unproven_rail() {
    let rail = "─".repeat(80);
    let short = "─".repeat(77);
    let titled = format!("─ Worked for 1m {}", "─".repeat(64));

    for (top, bottom) in [
        (rail.as_str(), ""),
        ("", rail.as_str()),
        (short.as_str(), rail.as_str()),
        (rail.as_str(), short.as_str()),
        (titled.as_str(), rail.as_str()),
        (rail.as_str(), titled.as_str()),
    ] {
        assert_eq!(
            codex_region_for_rows(top, bottom),
            None,
            "{top:?} {bottom:?}"
        );
    }
}

#[test]
fn codex_composer_region_rejects_a_cursor_below_its_ruled_box() {
    let (tx, _rx) = channel();
    let mut e = open_engine(40, 10, tx, budget_for_rows(40, 2_000));
    let rail = "─".repeat(40);
    e.advance(
        format!("{rail}\r\n› old prompt\r\n{rail}\r\nAllow this command?\r\n{rail}\x1b[4;3H")
            .as_bytes(),
    );

    assert_eq!(e.codex_composer_region(), None);
}

#[test]
fn claude_composer_requires_live_input_between_solid_rails() {
    let (tx, _rx) = channel();
    let mut e = open_engine(40, 10, tx, budget_for_rows(40, 2_000));
    let rail = "─".repeat(40);

    // Claude Code 2.1.283 hides the terminal cursor while drawing its own.
    e.advance(
        format!("\x1b[?25l\x1b[6;1H{rail}\x1b[7;1H❯\u{a0} \x1b[8;1H{rail}\x1b[7;3H").as_bytes(),
    );
    assert_eq!(e.claude_composer_evidence(), ClaudeComposerEvidence::Ready);

    e.advance("\x1b[2J\x1b[HChoose the text style that looks best\x1b[7;1H❯ 2. Dark mode\x1b[8;1H╌╌╌╌╌╌╌╌╌╌\x1b[7;4H".as_bytes());
    assert_eq!(
        e.claude_composer_evidence(),
        ClaudeComposerEvidence::Absent,
        "theme selection is not input"
    );

    e.advance(format!("\x1b[2J\x1b[H{rail}\x1b[2;1H❯ old prompt\x1b[3;1H{rail}\x1b[7;1HTrust this folder?\x1b[7;2H").as_bytes());
    assert_eq!(
        e.claude_composer_evidence(),
        ClaudeComposerEvidence::Absent,
        "old transcript is not input"
    );
}

#[test]
fn claude_composer_marks_a_typed_divider_as_ambiguous() {
    let (tx, _rx) = channel();
    let mut e = open_engine(40, 10, tx, budget_for_rows(40, 2_000));
    let rail = "─".repeat(40);
    e.advance(format!("\x1b[1;1H{rail}\x1b[2;1H❯ input\x1b[4;1H{rail}\x1b[5;3Hmore input\x1b[8;1H{rail}\x1b[5;13H").as_bytes());
    assert_eq!(
        e.claude_composer_evidence(),
        ClaudeComposerEvidence::Ambiguous
    );

    // The divider may begin immediately after the prompt and still belong
    // to a valid multiline input. VT geometry cannot distinguish it from
    // the stale compact-composer case below.
    e.advance(
        format!("\x1b[2J\x1b[1;1H{rail}\x1b[2;1H❯ input\x1b[3;1H{rail}\x1b[5;3Hmore input\x1b[8;1H{rail}\x1b[5;13H")
            .as_bytes(),
    );
    assert_eq!(
        e.claude_composer_evidence(),
        ClaudeComposerEvidence::Ambiguous
    );

    // Divider text alone must not establish a composer.
    e.advance(b"\x1b[2;1H  input\x1b[5;13H");
    assert_eq!(e.claude_composer_evidence(), ClaudeComposerEvidence::Absent);
}

#[test]
fn claude_composer_accepts_tall_multiline_input() {
    let (tx, _rx) = channel();
    let mut e = open_engine(40, 40, tx, budget_for_rows(40, 2_000));
    let rail = "─".repeat(40);
    e.advance(format!("\x1b[1;1H{rail}\x1b[2;1H❯ input\x1b[38;1H{rail}").as_bytes());
    for cursor_row in [2, 18, 19, 35] {
        e.advance(format!("\x1b[{cursor_row};3H").as_bytes());
        assert_eq!(
            e.claude_composer_evidence(),
            ClaudeComposerEvidence::Ready,
            "cursor row {cursor_row}"
        );
    }
    e.advance(b"\x1b[39;1Hother screen");
    assert_eq!(
        e.claude_composer_evidence(),
        ClaudeComposerEvidence::Absent,
        "cursor below composer"
    );
}

#[test]
fn claude_composer_rejects_disconnected_stale_prompt_and_rail() {
    let (tx, _rx) = channel();
    let mut e = open_engine(40, 40, tx, budget_for_rows(40, 2_000));
    let rail = "─".repeat(40);

    // Rows 1-3 are a completed old composer. The cursor and later rail
    // belong to another interaction and must not revive that stale prompt.
    e.advance(
        format!(
            "\x1b[1;1H{rail}\x1b[2;1H❯ old prompt\x1b[3;1H{rail}\x1b[32;1HUnrelated interaction\x1b[34;1H{rail}\x1b[32;8H"
        )
        .as_bytes(),
    );

    assert_eq!(
        e.claude_composer_evidence(),
        ClaudeComposerEvidence::Ambiguous
    );
}

#[test]
fn opencode_composer_requires_live_cursor_and_complete_box() {
    let (tx, _rx) = channel();
    let mut e = open_engine(40, 20, tx, budget_for_rows(40, 2_000));
    e.advance(b"\x1b[?1049h\x1b[2J\x1b[11;8H");
    assert!(!e.opencode_composer_ready(), "startup is blank");

    for row in 10..=13 {
        e.advance(format!("\x1b[{row};5H┃").as_bytes());
    }
    e.advance(b"\x1b[11;8H");
    assert!(!e.opencode_composer_ready(), "box is incomplete");

    e.advance(format!("\x1b[14;5H╹{}\x1b[11;8H", "▀".repeat(35)).as_bytes());
    assert!(e.opencode_composer_ready(), "empty live composer");

    e.advance(b"\x1b[11;8Hprefilled prompt\x1b[11;23H");
    assert!(e.opencode_composer_ready(), "prefilled live composer");

    e.advance(b"\x1b[?25l");
    assert!(!e.opencode_composer_ready(), "hidden cursor during redraw");
    e.advance(b"\x1b[?25h");

    e.advance(b"\x1b[2;2H");
    assert!(!e.opencode_composer_ready(), "old box is not live");
}

#[test]
fn opencode_composer_rejects_a_short_border() {
    let (tx, _rx) = channel();
    let mut e = open_engine(40, 20, tx, budget_for_rows(40, 2_000));
    e.advance("\x1b[10;5H┃\x1b[11;5H┃\x1b[12;5H┃\x1b[13;5H┃\x1b[14;5H╹▀▀\x1b[11;8H".as_bytes());
    assert!(!e.opencode_composer_ready());
}

#[test]
fn opencode_composer_accepts_a_centered_box_in_a_wide_pty() {
    let (tx, _rx) = channel();
    let mut e = open_engine(120, 32, tx, budget_for_rows(120, 2_000));
    // Captured from OpenCode 2.0.3 at 120 columns. The prompt is centered,
    // not anchored to the first few columns of the terminal.
    for row in 18..=21 {
        e.advance(format!("\x1b[{row};23H┃").as_bytes());
    }
    e.advance(format!("\x1b[22;23H╹{}\x1b[19;26H", "▀".repeat(80)).as_bytes());
    assert!(e.opencode_composer_ready());

    e.advance(b"\x1b[19;111H");
    assert!(!e.opencode_composer_ready(), "cursor beyond the lower edge");
}

#[test]
fn opencode_composer_rejects_an_unproven_blank_edge() {
    let (tx, _rx) = channel();
    let mut e = open_engine(80, 24, tx, budget_for_rows(80, 2_000));
    for row in 12..=15 {
        e.advance(format!("\x1b[{row};12H┃").as_bytes());
    }
    e.advance(b"\x1b[13;15H");
    assert!(!e.opencode_composer_ready(), "undrawn edge is not proof");

    e.advance(b"\x1b[16;13Hpartial edge\x1b[13;15H");
    assert!(!e.opencode_composer_ready());
}

#[test]
fn backend_capture_is_bounded_and_never_replays_unsafe_controls() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(30, 4, tx, budget_for_rows(30, 200));
    engine.advance(b"\x1b[31mred\x1b[0m\r\n\x1b]52;c;SECRET\x1b\\safe\r\n");

    let ansi = engine.backend_capture(CaptureMode::Visible, 4, true, 512);
    assert!(ansi.text.contains("\x1b["), "safe SGR styling is retained");
    assert!(!ansi.text.contains("\x1b]"), "OSC is never replayed");
    assert!(
        !ansi.text.contains("SECRET"),
        "OSC payload is not terminal text"
    );
    assert!(ansi.text.contains("safe"));

    let bounded = engine.backend_capture(CaptureMode::Visible, 4, false, 5);
    assert!(bounded.text.len() <= 5);
    assert!(bounded.truncated);
    assert!(std::str::from_utf8(bounded.text.as_bytes()).is_ok());
}

#[test]
fn recent_capture_joins_soft_wrapped_rows() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(5, 3, tx, budget_for_rows(5, 200));
    engine.advance(b"abcdefghij\r\nnext\r\n");
    let capture = engine.backend_capture(CaptureMode::RecentUnwrapped, 3, false, 512);
    assert!(capture.text.contains("abcdefghij"), "{:?}", capture.text);
    assert!(capture.text.contains("next"), "{:?}", capture.text);
    assert!(capture.lines <= 3);
}

#[test]
fn backend_capture_cursor_tracks_normalized_visible_and_unwrapped_text() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(5, 3, tx, budget_for_rows(5, 200));
    engine.advance(b"abcdefghij\r\nxy");

    let visible = engine.backend_capture(CaptureMode::Visible, 3, false, 512);
    assert_eq!(visible.cursor_padding_cells, 0);
    let visible_offset = visible.cursor_offset.expect("visible cursor");
    let mut marked: Vec<char> = visible.text.chars().collect();
    marked.insert(visible_offset, '|');
    assert!(marked.into_iter().collect::<String>().contains("xy|"));

    let recent = engine.backend_capture(CaptureMode::RecentUnwrapped, 3, false, 512);
    assert_eq!(recent.cursor_padding_cells, 0);
    let recent_offset = recent.cursor_offset.expect("unwrapped cursor");
    let mut marked: Vec<char> = recent.text.chars().collect();
    marked.insert(recent_offset, '|');
    assert!(
        marked
            .into_iter()
            .collect::<String>()
            .contains("abcdefghij\nxy|"),
        "{}",
        recent.text
    );

    let (tx, _rx) = channel();
    let mut wide = open_engine(5, 3, tx, budget_for_rows(5, 200));
    wide.advance("界".as_bytes());
    let capture = wide.backend_capture(CaptureMode::Visible, 3, false, 512);
    assert_eq!(capture.cursor_padding_cells, 0);
    assert_eq!(capture.cursor_offset, Some(1));
}

#[test]
fn recent_capture_drops_cleared_rows_below_the_live_cursor() {
    let (tx, _rx) = channel();
    let mut engine = open_engine(20, 8, tx, budget_for_rows(20, 200));
    engine.advance(b"old output\r\nmore output");
    engine.advance(b"\x1b[2J\x1b[H$ ");

    let capture = engine.backend_capture(CaptureMode::RecentUnwrapped, 80, false, 4096);
    assert!(capture.text.ends_with("\n$"), "{}", capture.text);
    assert!(!capture.text.ends_with('\n'));
    assert_eq!(capture.cursor_offset, Some(capture.text.chars().count()));
    assert_eq!(capture.cursor_padding_cells, 1);
}

#[test]
fn kitty_png_validation_keeps_rejected_images_and_cursor_out_of_grid() {
    fn command(data: &[u8]) -> Vec<u8> {
        const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = b"\x1b_Ga=T,f=100,s=1,v=1,i=37;".to_vec();
        for bytes in data.chunks(3) {
            let n = (u32::from(bytes[0]) << 16)
                | (u32::from(*bytes.get(1).unwrap_or(&0)) << 8)
                | u32::from(*bytes.get(2).unwrap_or(&0));
            out.extend([
                B64[(n >> 18) as usize],
                B64[((n >> 12) & 63) as usize],
                if bytes.len() > 1 {
                    B64[((n >> 6) & 63) as usize]
                } else {
                    b'='
                },
                if bytes.len() > 2 {
                    B64[(n & 63) as usize]
                } else {
                    b'='
                },
            ]);
        }
        out.extend_from_slice(b"\x1b\\");
        out
    }
    let (tx, rx) = channel();
    let mut e = open_engine(20, 10, tx, 64 * 1024);
    e.set_runtime_cell_pixels(1, 1);
    let mut bad = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    bad.extend(u32::MAX.to_be_bytes());
    bad.extend(u32::MAX.to_be_bytes());
    e.advance(&command(&bad));
    assert_eq!((e.cursor().x, e.cursor().y), (0, 0));
    assert!(e.kitty_visible_placements(1, 1).is_empty());
    assert!(
        matches!(rx.try_recv().unwrap(),InputAction::Bytes(bytes) if String::from_utf8_lossy(&bytes).contains("i=37;EINVAL"))
    );
    let png = crate::clipboard_image::encode_rgba_png(3, 2, |_, _| [1, 2, 3, 255]).unwrap();
    e.advance(&command(&png));
    assert_eq!((e.cursor().x, e.cursor().y), (3, 2));
    let visible = e.kitty_visible_placements(1, 1);
    assert_eq!(visible.len(), 1);
    assert_eq!((visible[0].grid_cols, visible[0].grid_rows), (3, 2));
}

#[test]
fn kitty_tall_placement_scrolls_its_entire_height_before_text() {
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 5, tx, 64 * 1024);
    e.advance(&kitty_command("c=1,r=10"));
    e.advance(b"after");
    let p = e.kitty_visible_placements(10, 10);
    assert_eq!(p.len(), 1);
    let text_row = e.cursor().y as i32;
    assert!(
        p[0].viewport_row + p[0].grid_rows as i32 <= text_row,
        "image at {} must end before text at {text_row}",
        p[0].viewport_row
    );
}

#[test]
fn kitty_scroll_region_and_c1_preserve_cursor_policy() {
    for origin in [false, true] {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 6, tx, 64 * 1024);
        e.advance(b"[2;5r");
        if origin {
            e.advance(b"[?6h");
        } else {
            e.advance(b"[2;1H");
        }
        e.advance(&kitty_command("c=1,r=10"));
        assert_eq!((e.cursor().x, e.cursor().y), (1, 4));
        let before = e.cursor();
        e.advance(&kitty_command("c=1,r=10,C=1"));
        assert_eq!((e.cursor().x, e.cursor().y), (before.x, before.y));
    }
}

#[test]
fn kitty_apc_introducer_survives_every_split_after_text_and_csi() {
    let upload = kitty_command("c=1,r=1,C=1");
    let query = b"\x1b_Ga=q,i=9;AAAA\x1b\\";
    for command in [upload.as_slice(), query.as_slice()] {
        for split in 0..=command.len() {
            let (tx, rx) = channel();
            let mut e = open_engine(20, 5, tx, 64 * 1024);
            e.host_draw = Arc::new(std::sync::atomic::AtomicBool::new(true));
            e.advance(b"a\x1b[3;");
            let mut first = b"4H".to_vec();
            first.extend_from_slice(&command[..split]);
            e.advance(&first);
            let mut second = command[split..].to_vec();
            second.push(b'Z');
            e.advance(&second);
            assert_eq!((e.cursor().x, e.cursor().y), (4, 2), "split {split}");
            assert!(e.screen_rows()[2].starts_with("   Z"));
            if command == upload.as_slice() {
                let p = e.kitty_visible_placements(10, 10);
                assert_eq!(p.len(), 1, "split {split}");
                assert_eq!((p[0].viewport_col, p[0].viewport_row), (3, 2));
            } else {
                let crate::terminal::pty::InputAction::Bytes(reply) = rx.try_recv().unwrap() else {
                    panic!("query reply at split {split}");
                };
                assert_eq!(reply, b"\x1b_Gi=9;OK\x1b\\");
            }
        }
    }
}

#[test]
fn kitty_setting_toggle_preserves_sync_until_esu() {
    for initially_enabled in [false, true] {
        for split in 0..=ESU.len() {
            let (tx, _rx) = channel();
            let mut e = open_engine(20, 5, tx, 64 * 1024);
            e.kitty_pipeline.set(initially_enabled);
            e.advance(BSU);
            e.advance(b"A\x1b[3;");
            e.kitty_pipeline.set(!initially_enabled);
            e.advance(b"4HB");
            assert!(!e.screen_rows().join("").contains(['A', 'B']));
            e.advance(&ESU[..split]);
            if split < ESU.len() {
                assert!(!e.screen_rows().join("").contains(['A', 'B']));
            }
            let mut rest = ESU[split..].to_vec();
            rest.push(b'C');
            e.advance(&rest);
            assert!(e.output_deadline().is_none());
            assert!(e.screen_rows()[0].starts_with('A'));
            assert!(e.screen_rows()[2].starts_with("   BC"));
            assert_eq!((e.cursor().x, e.cursor().y), (5, 2));
        }
    }
}

#[test]
fn kitty_setting_toggle_preserves_partial_sync_markers_and_discards_held_commands() {
    for initially_enabled in [false, true] {
        for split in 1..BSU.len() {
            let (tx, _rx) = channel();
            let mut e = open_engine(20, 5, tx, 64 * 1024);
            e.kitty_pipeline.set(initially_enabled);
            e.advance(&BSU[..split]);
            e.kitty_pipeline.set(!initially_enabled);
            e.advance(&BSU[split..]);
            e.advance(b"A");
            assert!(!e.screen_rows()[0].contains('A'));
            e.advance(ESU);
            assert!(e.screen_rows()[0].starts_with('A'));
            assert!(e.output_deadline().is_none());
        }
        for split in 1..ESU.len() {
            let (tx, _rx) = channel();
            let mut e = open_engine(20, 5, tx, 64 * 1024);
            e.kitty_pipeline.set(initially_enabled);
            e.advance(BSU);
            e.advance(b"A");
            e.advance(&kitty_command("c=1,r=1"));
            e.advance(b"B");
            e.advance(&ESU[..split]);
            assert!(!e.screen_rows()[0].contains('A'));
            e.kitty_pipeline.set(!initially_enabled);
            let mut rest = ESU[split..].to_vec();
            rest.push(b'C');
            e.advance(&rest);
            assert!(e.screen_rows()[0].starts_with("ABC"));
            assert!(!e.has_kitty_graphics());
            assert!(e.output_deadline().is_none());
        }
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 5, tx, 64 * 1024);
        e.kitty_pipeline.set(initially_enabled);
        e.advance(BSU);
        e.advance(b"A");
        e.advance(&kitty_command("c=1,r=1"));
        e.advance(b"B");
        let deadline = e.output_deadline().unwrap();
        e.kitty_pipeline.set(!initially_enabled);
        assert!(e.expire_output(deadline));
        assert!(e.screen_rows()[0].starts_with("AB"));
        assert!(!e.has_kitty_graphics());
    }
}

#[test]
fn kitty_setting_toggle_discards_partial_apc_and_transfer_but_preserves_text() {
    let command = kitty_command("c=1,r=1,C=1");
    for initially_enabled in [false, true] {
        for split in 1..command.len() {
            let (tx, _rx) = channel();
            let mut e = open_engine(20, 5, tx, 64 * 1024);
            e.kitty_pipeline.set(initially_enabled);
            e.advance(&command[..split]);
            e.kitty_pipeline.set(!initially_enabled);
            e.advance(&command[split..]);
            e.advance(b"X");
            assert!(e.screen_rows()[0].starts_with('X'), "split {split}");
            assert!(!e.has_kitty_graphics(), "split {split}");
        }
        for split in 1.."日".len() {
            let (tx, _rx) = channel();
            let mut e = open_engine(20, 5, tx, 64 * 1024);
            e.kitty_pipeline.set(initially_enabled);
            // Force the graphics slow path when enabled, including UTF8 carry.
            let mut first = b"\x1b_Ga=d,q=2;\x1b\\".to_vec();
            first.extend_from_slice(&"日".as_bytes()[..split]);
            e.advance(&first);
            e.kitty_pipeline.set(!initially_enabled);
            e.advance(&"日".as_bytes()[split..]);
            e.advance(b"X");
            assert!(e.screen_rows()[0].starts_with("日X"));
        }
    }
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 5, tx, 64 * 1024);
    e.advance(b"\x1b_Ga=T,f=24,s=2,v=1,i=5,c=1,r=1,C=1,q=2,m=1;AAAA\x1b\\");
    let generation = e.kitty_pipeline.generation();
    e.kitty_pipeline.set(true);
    assert_eq!(e.kitty_pipeline.generation(), generation);
    e.kitty_pipeline.set(false);
    e.kitty_pipeline.set(true);
    e.advance(b"\x1b_Gm=0;AAAA\x1b\\");
    assert!(!e.has_kitty_graphics());
    e.advance(&command);
    assert!(e.has_kitty_graphics());
}

#[test]
fn kitty_nested_bsu_keeps_graphics_and_cursor_order_across_reads() {
    for split in 0..=BSU.len() {
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 5, tx, 64 * 1024);
        e.advance(BSU);
        e.advance(&BSU[..split]);
        let mut rest = BSU[split..].to_vec();
        rest.extend_from_slice(b"\x1b[3;4H");
        e.advance(&rest);
        e.advance(&kitty_command("c=1,r=1,C=1"));
        e.advance(&ESU[..split]);
        let mut tail = ESU[split..].to_vec();
        tail.push(b'Z');
        e.advance(&tail);
        let p = e.kitty_visible_placements(10, 10);
        assert_eq!(
            (p[0].viewport_col, p[0].viewport_row),
            (3, 2),
            "split {split}"
        );
        assert_eq!((e.cursor().x, e.cursor().y), (4, 2));
        assert!(e.output_deadline().is_none());
    }
}

#[test]
fn kitty_crop_and_sync_query_use_effective_state() {
    let (tx, rx) = channel();
    let mut e = open_engine(20, 8, tx, 64 * 1024);
    e.set_runtime_cell_pixels(10, 10);
    e.advance(BSU);
    e.advance(b"\x1b_Ga=q,i=3;AAAA\x1b\\");
    assert!(rx.try_recv().is_ok(), "query replies before ESU/timeout");
    assert!(e.output_deadline().is_some());
    e.advance(ESU);
    // 4000 raw bytes encode to 5336 bytes (two trailing pads).
    // Build valid payload without depending on a public base64 API.
    let header = b"\x1b_Ga=T,f=32,s=100,v=10,i=5,x=90,w=10,q=2;";
    let mut cmd = header.to_vec();
    cmd.extend(std::iter::repeat_n(b'A', 5334));
    cmd.extend_from_slice(b"==\x1b\\");
    e.advance(&cmd);
    let p = e.kitty_visible_placements(10, 10);
    assert_eq!((p[0].grid_cols, p[0].grid_rows), (1, 1));
    assert_eq!((e.cursor().x, e.cursor().y), (1, 1));
}

#[test]
fn kitty_visible_delete_preserves_scrollback_and_retransmit_unplaces() {
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 5, tx, 64 * 1024);
    e.advance(&kitty_command("c=1,r=1,C=1"));
    e.advance(b"\n\n\n\n\n");
    e.advance(b"\x1b_Ga=p,i=4,c=1,r=1,C=1,q=2;\x1b\\");
    e.advance(b"\x1b_Ga=d,d=A,q=2;\x1b\\");
    let p = e.kitty_visible_placements(10, 10);
    assert_eq!(p.len(), 1);
    assert!(p[0].viewport_row < 0);
    assert_eq!(e.graphics.retained_images().len(), 1);
    e.advance(&kitty_command("c=1,r=1,C=1"));
    let p = e.kitty_visible_placements(10, 10);
    assert_eq!(
        p.len(),
        1,
        "a=T replaces placements, then creates one new placement"
    );
    assert!(p[0].viewport_row >= 0);
}

#[test]
fn kitty_worker_observes_geometry_before_accept_and_each_output_batch() {
    for old in [(0, 0), (20, 20)] {
        let cells = crate::terminal::kitty_graphics::current_runtime_cells();
        let (tx, _rx) = channel();
        let mut e = open_engine(20, 8, tx, 64 * 1024);
        e.set_runtime_cell_pixels(old.0, old.1);
        // Simulate the worker waiting after creating an engine but before
        // the app accepts it. It already shares the foreground source.
        crate::terminal::kitty_graphics::install_runtime_cells((10, 10));
        let mut payload = Vec::new();
        // 20x10 RGBA = 800 bytes, represented by 1068 base64 bytes.
        payload.extend(std::iter::repeat_n(b'A', 1067));
        payload.push(b'=');
        let mut cmd = b"\x1b_Ga=T,f=32,s=20,v=10,i=5,q=2;".to_vec();
        cmd.extend(payload);
        cmd.extend_from_slice(b"\x1b\\");
        e.advance(&cmd);
        assert_eq!((e.cursor().x, e.cursor().y), (2, 1));
        crate::terminal::kitty_graphics::install_runtime_cells((5, 5));
        e.advance(&cmd);
        assert_eq!((e.cursor().x, e.cursor().y), (6, 3));
        crate::terminal::kitty_graphics::install_runtime_cells(cells);
    }
}

#[test]
fn kitty_reflow_resolves_dependent_temporary_anchors() {
    let (tx, _rx) = channel();
    let mut e = open_engine(24, 8, tx, 64 * 1024);
    e.advance(b"abcdefghijklmnopqrst");
    e.advance(&kitty_command("c=1,r=1,C=1"));
    e.advance(b"uvwx");
    e.resize(8, 8);
    let placed = e.kitty_visible_placements(10, 10);
    assert_eq!(placed.len(), 1);
    assert_eq!((placed[0].viewport_col, placed[0].viewport_row), (4, 0));
    assert!(e.visible_rows()[0].starts_with("qrstuvwx"));
}

#[test]
fn kitty_wide_reflow_tracks_actual_source_cell_boundary() {
    // Q wraps onto the next source row, exercising the buffered-suffix
    // path as well as the newly allocated row path.
    for tail in ["", "Q"] {
        let (tx, _rx) = channel();
        let mut e = open_engine(12, 8, tx, 64 * 1024);
        e.advance(b"abcdefg");
        e.advance(&kitty_command("c=1,r=1,C=1"));
        e.advance(format!("界xyz{tail}").as_bytes());
        e.resize(8, 8);
        let placed = e.kitty_visible_placements(10, 10);
        assert_eq!(placed[0].viewport_col, 0, "tail {tail}");
        assert!(e.visible_rows().iter().any(|row| row.starts_with("界xyz")));
        e.resize(12, 8);
        let placed = e.kitty_visible_placements(10, 10);
        assert_eq!(placed[0].viewport_col, 7, "tail {tail}");
    }
}

#[test]
fn kitty_grow_wide_boundary_keeps_unmoved_anchor_column() {
    let (tx, _rx) = channel();
    let mut e = open_engine(8, 8, tx, 64 * 1024);
    e.advance(b"abcdefghX");
    e.advance(&kitty_command("c=1,r=1,C=1"));
    e.advance("界yz".as_bytes());
    e.resize(10, 8);
    let placed = e.kitty_visible_placements(10, 10);
    assert_eq!(placed.len(), 1);
    assert_eq!(placed[0].viewport_col, 0);
}

#[test]
fn kitty_unfinished_sync_uses_vte_deadline_without_more_output() {
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 5, tx, 64 * 1024);
    assert!(e.output_deadline().is_none());
    e.advance(b"\x1b[?2026h\x1b[3;4Hprompt");
    assert!(!e.screen_rows().join("").contains("prompt"));
    let deadline = e.output_deadline().expect("VTE sync timeout is armed");
    assert!(!e.expire_output(deadline - std::time::Duration::from_millis(1)));
    assert!(e.expire_output(deadline));
    assert!(e.screen_rows().join("").contains("prompt"));
    assert!(e.output_deadline().is_none());
    assert!(!e.expire_output(deadline));
}

fn kitty_command(extra: &str) -> Vec<u8> {
    format!("\x1b_Ga=T,f=32,s=1,v=1,i=4,q=2,{extra};AAAAAA==\x1b\\").into_bytes()
}

#[test]
fn kitty_sync_hold_bounds_payload_and_zero_payload_commands() {
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 5, tx, 64 * 1024);
    e.advance(b"\x1b[?2026h\x1b[3;4H");
    for _ in 0..20_000 {
        e.advance(b"\x1b_Ga=d,q=2;\x1b\\");
        assert!(e.sync_held_bytes <= SYNC_HOLD_LIMIT);
    }
    e.advance(&kitty_command("c=1,r=1,C=1"));
    // The bounded hold must have committed in arrival order even without ESU.
    assert!(e.sync_hold.is_none());
    let placements = e.kitty_visible_placements(10, 10);
    assert_eq!(
        (placements[0].viewport_col, placements[0].viewport_row),
        (3, 2)
    );
}

#[test]
fn kitty_sync_hold_counts_payload_metadata_and_preserves_order() {
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 5, tx, 64 * 1024);
    e.advance(b"\x1b[?2026h\x1b[3;4H");
    let mut command = b"\x1b_Ga=T,f=32,s=1,v=1,i=4,q=2,C=1;".to_vec();
    command.extend(std::iter::repeat_n(b'A', SYNC_HOLD_LIMIT * 2));
    command.extend_from_slice(b"\x1b\\");
    e.advance(&command);
    assert!(
        e.sync_hold.is_none(),
        "oversized decoded payload flushes before append"
    );
    e.advance(b"X");
    assert_eq!((e.cursor().x, e.cursor().y), (4, 2));
    e.advance(b"\x1b[?2026h");
    let mut metadata = b"\x1b_Ga=d,q=2,Z=".to_vec();
    metadata.extend(std::iter::repeat_n(b'1', SYNC_HOLD_LIMIT));
    metadata.extend_from_slice(b";\x1b\\");
    e.advance(&metadata);
    assert!(e.sync_hold.is_none(), "metadata is not free");
    assert_eq!(e.sync_held_bytes, 0);
}

#[test]
fn kitty_gc_never_commits_a_scan_across_scroll() {
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 5, tx, 8 * 1024 * 1024);
    e.advance(&vec![b'\n'; 400]);
    // Put an anchor just past the first bounded scan step in retained history.
    let anchor_line = e.term.grid().topmost_line().0 + 130;
    let mut placements = e.graphics.drain(&kitty_command("c=1,r=400,C=1"));
    for event in placements.drain(..) {
        if let crate::terminal::kitty_graphics::StreamEvent::Command(command) = event {
            for action in e.graphics.apply(command) {
                if let crate::terminal::kitty_graphics::GraphicsAction::Place(placement) = action {
                    let anchor = e.graphics.alloc_anchor(0);
                    e.term.grid_mut()[Line(anchor_line)].set_graphics_anchor(anchor);
                    e.graphics.record(anchor, 0, placement);
                }
            }
        }
    }
    e.collect_graphics_garbage();
    e.advance(&[b'\n'; 10]);
    for _ in 0..10 {
        e.collect_graphics_garbage();
    }
    assert!(
        e.graphics.has_placements(),
        "moving rows invalidates the old scan"
    );
}

/// Pi alt-screen `doRender`: 2026 + row writes + CUP to fake caret + hide.
#[test]
fn pi_sync_frame_cursor_follows_final_cup_not_row_tail() {
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 4, tx, budget_for_rows(20, 20));
    // Row 0 full of x (last cell col 19). Row 1: "> " + reverse space + pad.
    // Then CUP to row 1 col 2 (1-based 2;3) and hide — Pi marker after prompt.
    e.advance(
        b"\x1b[?2026h\
\x1b[1;1H\x1b[2Kxxxxxxxxxxxxxxxxxxxx\
\x1b[2;1H\x1b[2K> \x1b[7m \x1b[27m               \
\x1b[2;3H\x1b[?25l\
\x1b[?2026l",
    );
    let cur = e.cursor();
    assert_eq!((cur.x, cur.y), (2, 1), "cursor after complete 2026 frame");
    assert!(!cur.visible, "Pi default hide");

    let mut reversed = Vec::new();
    e.for_each_cell(&mut |row, col, _, cell| {
        if cell.mods.contains(Modifier::REVERSED) {
            reversed.push((row, col));
        }
    });
    assert_eq!(
        reversed,
        vec![(1, 2)],
        "ESC[7m space at caret, not row tail"
    );
}

#[test]
fn pi_sync_frame_without_closing_esu_does_not_apply_row_writes() {
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 4, tx, budget_for_rows(20, 20));
    e.advance(b"\x1b[2;3H\x1b[?25h");
    let before = e.cursor();
    e.advance(b"\x1b[?2026h\x1b[1;1H\x1b[2Kxxxxxxxxxxxxxxxxxxxx");
    let mid = e.cursor();
    assert_eq!(
        (mid.x, mid.y),
        (before.x, before.y),
        "open 2026 buffers; cursor stays at last committed CUP"
    );
}

#[test]
fn pi_cursor_marker_apc_is_not_a_grid_cell() {
    let (tx, _rx) = channel();
    let mut e = open_engine(20, 3, tx, budget_for_rows(20, 20));
    e.advance(b"> \x1b_pi:c\x07\x1b[7m \x1b[27mhi");
    let text = e.visible_rows().join("");
    assert!(
        !text.contains("pi:c"),
        "APC marker must not become cells: {text:?}"
    );
    let mut reversed = Vec::new();
    e.for_each_cell(&mut |row, col, _, cell| {
        if cell.mods.contains(Modifier::REVERSED) {
            reversed.push((row, col, cell.fg));
        }
    });
    assert_eq!(reversed.len(), 1, "one reverse caret: {reversed:?}");
    assert_eq!(reversed[0].0, 0);
    assert_eq!(reversed[0].1, 2);
}

fn appearance_open_engine(
    background: [u8; 3],
    scheme: ColorScheme,
) -> (AlacrittyEngine, std::sync::mpsc::Receiver<InputAction>) {
    let (tx, rx) = channel();
    let appearance = PaneAppearance {
        background,
        scheme,
        host: None,
    };
    let engine = AlacrittyEngine::with_appearance(40, 5, tx, budget_for_rows(40, 20), appearance);
    (engine, rx)
}

fn recv_bytes(rx: &std::sync::mpsc::Receiver<InputAction>) -> Vec<u8> {
    match rx.try_recv() {
        Ok(InputAction::Bytes(bytes)) => bytes,
        Ok(InputAction::Submit { .. }) => panic!("expected PTY reply, got submit"),
        Err(error) => panic!("expected PTY reply: {error}"),
    }
}

#[test]
fn osc11_query_replies_with_theme_background_for_bel_and_st() {
    let bg = [0x1e, 0x20, 0x30];
    let (mut engine, rx) = appearance_open_engine(bg, ColorScheme::Dark);
    engine.advance(b"\x1b]11;?\x07");
    let bel = recv_bytes(&rx);
    assert_eq!(bel, b"\x1b]11;rgb:1e1e/2020/3030\x07");
    assert_eq!(engine.visible_rows()[0].trim(), "");

    engine.advance(b"\x1b]11;?\x1b\\");
    let st = recv_bytes(&rx);
    assert_eq!(st, b"\x1b]11;rgb:1e1e/2020/3030\x1b\\");
    assert_eq!(engine.visible_rows()[0].trim(), "");
    assert!(rx.try_recv().is_err());
}

#[test]
fn osc11_set_color_does_not_reply_or_print_the_payload() {
    let (mut engine, rx) = appearance_open_engine([0x11, 0x22, 0x33], ColorScheme::Dark);
    engine.advance(b"\x1b]11;rgb:aa/bb/cc\x07hello");
    assert!(
        rx.try_recv().is_err(),
        "OSC 11 set must not emit a query reply"
    );
    assert_eq!(engine.visible_rows()[0].trim_end(), "hello");
}

#[test]
fn mode_2031_queries_and_notifications_follow_engine_appearance() {
    let (mut engine, rx) = appearance_open_engine([0x1e, 0x20, 0x30], ColorScheme::Dark);

    engine.advance(b"\x1b[?2031$p\x1b[?996n");
    assert_eq!(recv_bytes(&rx), b"\x1b[?2031;2$y");
    assert_eq!(recv_bytes(&rx), b"\x1b[?997;1n");

    engine.advance(b"\x1b[?2031h\x1b[?2031$p");
    assert_eq!(recv_bytes(&rx), b"\x1b[?2031;1$y");

    engine.set_appearance(PaneAppearance {
        background: [0xf2, 0xe5, 0xbc],
        scheme: ColorScheme::Light,
        host: None,
    });
    assert_eq!(recv_bytes(&rx), b"\x1b[?997;2n");
    engine.advance(b"\x1b[?996n");
    assert_eq!(recv_bytes(&rx), b"\x1b[?997;2n");

    engine.advance(b"\x1b[?2031l\x1b[?2031$p");
    assert_eq!(recv_bytes(&rx), b"\x1b[?2031;2$y");
    engine.set_appearance(PaneAppearance::default());
    assert!(rx.try_recv().is_err(), "disabled mode must not notify");

    engine.advance(b"\x1b[?2040$p");
    assert_eq!(recv_bytes(&rx), b"\x1b[?2040;0$y");
}

#[test]
fn host_palette_queries_follow_the_host_until_the_child_sets_a_color() {
    let mut palette = [[0; 3]; 16];
    palette[1] = [0xcc, 0x24, 0x1d];
    let host = crate::terminal::theme_probe::TerminalColors {
        fg: [0xeb, 0xdb, 0xb2],
        bg: [0x28, 0x28, 0x28],
        palette,
        palette_mask: 1 << 1,
    };
    let (mut engine, rx) = appearance_open_engine(host.bg, ColorScheme::Dark);
    engine.set_appearance(PaneAppearance::from_terminal_colors(&host));
    engine.advance(b"\x1b[?2031h");
    assert!(
        rx.try_recv().is_err(),
        "subscribing does not invent a change"
    );

    engine.advance(b"\x1b]10;?\x07");
    assert_eq!(recv_bytes(&rx), b"\x1b]10;rgb:ebeb/dbdb/b2b2\x07");
    engine.advance(b"\x1b]11;?\x07");
    assert_eq!(recv_bytes(&rx), b"\x1b]11;rgb:2828/2828/2828\x07");
    engine.advance(b"\x1b]4;1;?\x07");
    assert_eq!(recv_bytes(&rx), b"\x1b]4;1;rgb:cccc/2424/1d1d\x07");
    engine.advance(b"\x1b]4;2;?\x07");
    assert!(
        rx.try_recv().is_err(),
        "unreported palette slots stay unset"
    );

    engine.advance(b"\x1b]11;rgb:01/02/03\x07");
    let mut light = host.clone();
    light.bg = [0xfb, 0xf1, 0xc7];
    light.fg = [0x3c, 0x38, 0x36];
    engine.set_appearance(PaneAppearance::from_terminal_colors(&light));
    assert_eq!(recv_bytes(&rx), b"\x1b[?997;2n");
    engine.set_appearance(PaneAppearance::from_terminal_colors(&light));
    assert!(
        rx.try_recv().is_err(),
        "the same appearance is not notified twice"
    );

    engine.advance(b"\x1b]11;?\x07");
    assert_eq!(
        recv_bytes(&rx),
        b"\x1b]11;rgb:0101/0202/0303\x07",
        "a child background survives the host update"
    );
    engine.advance(b"\x1b]10;?\x07");
    assert_eq!(recv_bytes(&rx), b"\x1b]10;rgb:3c3c/3838/3636\x07");
    engine.advance(b"\x1b]111\x07\x1b]11;?\x07");
    assert_eq!(
        recv_bytes(&rx),
        b"\x1b]11;rgb:fbfb/f1f1/c7c7\x07",
        "reset restores host"
    );

    engine.advance(b"\x1b]11;?\x07\x1b]11;#010203\x07");
    assert_eq!(
        recv_bytes(&rx),
        b"\x1b]11;rgb:fbfb/f1f1/c7c7\x07",
        "a query must not see a setter later in the same chunk"
    );
    engine.advance(b"\x1b]11;?\x07");
    assert_eq!(
        recv_bytes(&rx),
        b"\x1b]11;rgb:0101/0202/0303\x07",
        "#010203 is a child color"
    );

    engine.advance(b"\x1b]4;1;rgb:ff/00/00;2;rgb:00/ff/00\x07");
    engine.advance(b"\x1b]4;1;?\x07");
    assert_eq!(
        recv_bytes(&rx),
        b"\x1b]4;1;rgb:ffff/0000/0000\x07",
        "grouped slot 1"
    );
    engine.advance(b"\x1b]4;2;?\x07");
    assert_eq!(recv_bytes(&rx), b"\x1b]4;2;rgb:0000/ffff/0000\x07");
    engine.advance(b"\x1b]104;1;2\x07\x1b]4;1;?\x07");
    assert_eq!(recv_bytes(&rx), b"\x1b]4;1;rgb:cccc/2424/1d1d\x07");
    engine.advance(b"\x1b]4;2;?\x07");
    assert!(
        rx.try_recv().is_err(),
        "a grouped reset restores both slots"
    );
}

#[test]
fn child_color_updates_follow_parser_order_and_keep_invalid_values() {
    let mut palette = [[0; 3]; 16];
    palette[1] = [0xcc, 0x24, 0x1d];
    let host = crate::terminal::theme_probe::TerminalColors {
        fg: [0xeb, 0xdb, 0xb2],
        bg: [0x28, 0x28, 0x28],
        palette,
        palette_mask: 1 << 1,
    };
    let (mut engine, rx) = appearance_open_engine(host.bg, ColorScheme::Dark);
    engine.set_appearance(PaneAppearance::from_terminal_colors(&host));

    assert_eq!(parse_hash_rgb("#000000"), Some([0, 0, 0]));
    assert_eq!(parse_hash_rgb("#fff"), Some([255, 255, 255]));
    assert_eq!(parse_hash_rgb("#ffff00000000"), Some([255, 0, 0]));
    assert_eq!(parse_hash_rgb("#aé"), None);
    assert_eq!(parse_hash_rgb("#0é000"), None);

    engine.advance(b"\x1b]11;rgb:01/02/03\x07");
    engine.advance(b"\x1b]11;not-a-color\x07");
    engine.advance(b"\x1b]11;#a\xC3\xA9\x07");
    engine.advance(b"\x1b]11;#0\xC3\xA9000\x07");
    engine.advance(b"\x1b]11;?\x07");
    assert_eq!(
        recv_bytes(&rx),
        b"\x1b]11;rgb:0101/0202/0303\x07",
        "an invalid background setter keeps the child color"
    );

    engine.advance(b"\x1b]4;1;rgb:ff/00/00\x07\x1b]4;1;invalid\x07");
    engine.advance(b"\x1b]4;1;?\x07");
    assert_eq!(
        recv_bytes(&rx),
        b"\x1b]4;1;rgb:ffff/0000/0000\x07",
        "an invalid palette setter keeps the child color"
    );

    engine.advance(b"\x1b]4;1;?;2;?\x07");
    assert_eq!(
        recv_bytes(&rx),
        b"\x1b]4;1;rgb:ffff/0000/0000\x07",
        "a grouped query must not clear the saved slot"
    );
    assert!(
        rx.try_recv().is_err(),
        "an unreported grouped query stays unset"
    );

    engine.advance(b"\x1b]4;1;?;2;#00ff00\x07");
    assert_eq!(recv_bytes(&rx), b"\x1b]4;1;rgb:ffff/0000/0000\x07");
    engine.advance(b"\x1b]4;2;?\x07");
    assert_eq!(recv_bytes(&rx), b"\x1b]4;2;rgb:0000/ffff/0000\x07");
    engine.advance(b"\x1b]4;1;?\x07");
    assert_eq!(recv_bytes(&rx), b"\x1b]4;1;rgb:ffff/0000/0000\x07");

    engine.advance(b"\x1b]4;2;rgb:00/00/ff\x07");
    engine.advance(b"\x1b]4;1;?;2;#000000;1;#00ff00\x07");
    assert_eq!(
        recv_bytes(&rx),
        b"\x1b]4;1;rgb:ffff/0000/0000\x07",
        "a query is answered before a later setter in the same OSC"
    );
    engine.advance(b"\x1b]4;1;?\x07");
    assert_eq!(recv_bytes(&rx), b"\x1b]4;1;rgb:0000/ffff/0000\x07");
    engine.advance(b"\x1b]4;2;?\x07");
    assert_eq!(recv_bytes(&rx), b"\x1b]4;2;rgb:0000/0000/0000\x07");

    engine.advance(b"\x1b]10;?;#ff0000\x07");
    assert_eq!(
        recv_bytes(&rx),
        b"\x1b]10;rgb:ebeb/dbdb/b2b2\x07",
        "OSC 10 query uses the foreground slot, not the next color"
    );
    engine.advance(b"\x1b]11;?\x07");
    assert_eq!(
        recv_bytes(&rx),
        b"\x1b]11;rgb:ffff/0000/0000\x07",
        "the following OSC 10 parameter advances to the background"
    );

    engine.advance(b"\x1b]4;1;rgb:ff/00/00\x07\x1b]4;2;rgb:00/ff/00\x07");
    engine.advance(b"\x1b]104;1\x07");
    engine.advance(b"\x1b]4;1;?\x07");
    assert_eq!(recv_bytes(&rx), b"\x1b]4;1;rgb:cccc/2424/1d1d\x07");
    engine.advance(b"\x1b]4;2;?\x07");
    assert_eq!(
        recv_bytes(&rx),
        b"\x1b]4;2;rgb:0000/ffff/0000\x07",
        "OSC 104 with an index resets only that slot"
    );
    engine.advance(b"\x1b]104\x07\x1b]4;2;?\x07");
    assert!(
        rx.try_recv().is_err(),
        "OSC 104 without indexes resets the palette"
    );
}

#[test]
fn clearing_host_appearance_keeps_child_default_colors() {
    let (mut engine, rx) = appearance_open_engine([0x11, 0x11, 0x11], ColorScheme::Dark);
    engine.advance(b"\x1b]10;rgb:aa/bb/cc\x07\x1b]11;rgb:01/02/03\x07");
    engine.set_appearance(PaneAppearance {
        background: [0x1e, 0x20, 0x30],
        scheme: ColorScheme::Dark,
        host: None,
    });
    engine.advance(b"\x1b]10;?\x07");
    assert_eq!(recv_bytes(&rx), b"\x1b]10;rgb:aaaa/bbbb/cccc\x07");
    engine.advance(b"\x1b]11;?\x07");
    assert_eq!(recv_bytes(&rx), b"\x1b]11;rgb:0101/0202/0303\x07");
}

#[test]
fn osc7501_reports_are_coalesced_and_query_echoes_terminator() {
    let (tx, rx) = std::sync::mpsc::channel();
    let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
    engine.advance(
        b"\x1b]7501;state=working:app=build:progress=40\x07\x1b]7501;state=done:app=build\x1b\\",
    );
    let store = engine.take_pending_program_status().unwrap();
    let record = store.effective().unwrap();
    assert_eq!(
        record.state,
        crate::terminal::program_status::ProgramState::Done
    );
    assert_eq!(record.app.as_deref(), Some("build"));
    assert!(rx.try_recv().is_err());

    engine.advance(b"\x1b]7501;?\x07");
    assert_eq!(recv_bytes(&rx), b"\x1b]7501;?\x07");
}

#[test]
fn osc7501_prompt_and_invalid_control_clear_transient_state() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
    engine.advance(b"\x1b]7501;state=working\x07");
    assert!(engine.take_pending_program_status().is_some());
    engine.advance(b"\x1b]133;A\x07");
    assert!(engine
        .take_pending_program_status()
        .is_some_and(|store| store.is_empty()));

    engine.advance(b"\x1b]7501;state=wo\x01rking\x07");
    assert!(engine.take_pending_program_status().is_none());
}

#[test]
fn osc7501_snapshot_reduces_bursts_without_losing_clears() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
    for i in 0..256 {
        engine.advance(format!("\x1b]7501;state=working:id=worker/{i}\x07").as_bytes());
    }
    engine.advance(b"\x1b]7501;state=clear:id=worker\x07\x1b]7501;state=done:id=worker\x07");
    let store = engine.take_pending_program_status().unwrap();
    assert_eq!(store.records().count(), 1);
    assert_eq!(
        store.effective().unwrap().state,
        crate::terminal::program_status::ProgramState::Done
    );
    assert!(engine.take_pending_program_status().is_none());
    // Invalid replacements leave all existing metadata untouched.
    engine.advance(b"\x1b]7501;state=error:id=worker:msg=YQ=\x07");
    assert!(engine.take_pending_program_status().is_none());
    engine.advance(b"\x1b]7501;state=clear\x07");
    assert!(engine.take_pending_program_status().unwrap().is_empty());
}

#[test]
fn osc7501_non_utf8_ids_cannot_clear_root() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
    engine.advance(b"\x1b]7501;state=working\x07");
    engine.take_pending_program_status();
    engine.advance(b"\x1b]7501;state=clear:id=\xff\x07");
    assert!(engine.take_pending_program_status().is_none());
    let mut bytes = b"\x1b]7501;state=done:msg=".to_vec();
    bytes.extend(std::iter::repeat_n(0xff, 2733));
    bytes.push(7);
    engine.advance(&bytes);
    assert!(engine.take_pending_program_status().is_none());
    engine.advance(b"\x1b]7501;state=idle:id=child\x07");
    let store = engine.take_pending_program_status().unwrap();
    assert_eq!(store.records().count(), 2);
}

#[test]
fn osc7501_reset_prompt_alternate_and_exit_lifetimes() {
    use crate::terminal::program_status::ProgramState;
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
    engine.advance(b"\x1b]7501;state=done:id=result\x07\x1b]7501;state=blocked:id=work\x07");
    engine.take_pending_program_status();
    engine.advance(b"\x1b[?1049h\x1b[?1049l\x1b[!p");
    assert!(engine.take_pending_program_status().is_none());
    engine.program_status_process_exited();
    let store = engine.take_pending_program_status().unwrap();
    assert_eq!(store.records().count(), 1);
    assert_eq!(store.effective().unwrap().state, ProgramState::Done);
    engine.advance(b"\x1b]7501;state=working:id=work\x07\x1b]133;A;cl=m\x1b\\");
    assert_eq!(
        engine
            .take_pending_program_status()
            .unwrap()
            .records()
            .count(),
        1
    );
    engine.advance(b"\x1bc");
    assert!(engine.take_pending_program_status().unwrap().is_empty());
}

#[test]
fn osc7501_wire_limits_fragmentation_and_control_pairs() {
    use crate::terminal::program_status::ProgramState;
    let (tx, rx) = std::sync::mpsc::channel();
    let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
    engine.advance(b"\x1b]7501;state=done\x1b");
    assert!(engine.take_pending_program_status().is_none());
    engine.advance(b"\\");
    assert_eq!(
        engine
            .take_pending_program_status()
            .unwrap()
            .effective()
            .unwrap()
            .state,
        ProgramState::Done
    );
    engine.advance(b"\x1b]7501;state=blocked\x1b[31m");
    assert!(engine.take_pending_program_status().is_none());
    engine.advance(b"\x1b]7501;invalid=bad;pair:state=wo\x01rking:state=idle\x07");
    assert_eq!(
        engine
            .take_pending_program_status()
            .unwrap()
            .effective()
            .unwrap()
            .state,
        ProgramState::Idle
    );
    for (terminator, overhead) in [("\x07", 8), ("\x1b\\", 9)] {
        let body = format!("state=done:x={}", "a".repeat(4096 - overhead - 13));
        let sequence = format!("\x1b]7501;{body}{terminator}");
        assert_eq!(sequence.len(), 4096);
        engine.advance(sequence.as_bytes());
        assert!(engine.take_pending_program_status().is_some());
        let oversized = format!("\x1b]7501;{body}a{terminator}");
        engine.advance(oversized.as_bytes());
        assert!(engine.take_pending_program_status().is_none());
    }
    engine.advance(b"\x1b]7501;?\x1b\\\x1b[c");
    assert_eq!(recv_bytes(&rx), b"\x1b]7501;?\x1b\\");
    assert!(recv_bytes(&rx).starts_with(b"\x1b[?"));
}

#[test]
fn osc7501_command_start_discards_only_previous_command_results() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
    engine.advance(b"\x1b]7501;state=done:id=old\x07\x1b]133;A\x07\x1b]7501;state=error:id=fresh\x07\x1b]133;C\x07");
    let store = engine.take_pending_program_status().unwrap();
    assert_eq!(store.records().count(), 1);
    assert_eq!(store.records().next().unwrap().id, "fresh");
    engine.advance(b"\x1b]133;A\x07\x1b]133;C\x07");
    assert!(engine.take_pending_program_status().unwrap().is_empty());
}

#[test]
fn osc52_large_clipboard_is_not_limited_by_osc7501() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
    let text = "clipboard".repeat(1000);
    let sequence = format!("\x1b]52;c;{}\x07", crate::base64_encode(text.as_bytes()));
    engine.advance(sequence.as_bytes());
    assert_eq!(
        engine.take_pending_clipboard().as_deref(),
        Some(text.as_str())
    );
}

#[test]
fn osc52_store_forwards_clipboard_text() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut engine = open_engine(80, 24, tx, budget_for_rows(80, 1000));
    engine.advance(b"\x1b]52;c;aGVsbG8tb3NjNTI=\x07");
    assert_eq!(
        engine.take_pending_clipboard().as_deref(),
        Some("hello-osc52")
    );
    assert!(engine.take_pending_clipboard().is_none());
}

#[test]
fn decscusr_and_osc12_reach_the_host_cursor_without_moving_it() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut engine = open_engine(20, 5, tx, budget_for_rows(20, 20));
    engine.advance(b"hi");
    assert!(!engine.cursor().appearance.explicit);
    engine.advance(b"\x1b[5 q\x1b]12;#ffffff\x1b\\");
    let cursor = engine.cursor();
    assert_eq!(cursor.x, 2);
    assert!(cursor.visible);
    assert_eq!(cursor.appearance.shape, super::CursorShape::Beam);
    assert!(cursor.appearance.blinking);
    assert_eq!(cursor.appearance.color, Some(0x00ff_ffff));
    assert!(cursor.appearance.explicit);
}

#[test]
fn explicit_steady_block_is_distinct_from_an_unset_cursor() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut engine = open_engine(20, 5, tx, budget_for_rows(20, 20));
    let unset = engine.cursor();
    assert!(!unset.appearance.explicit);
    assert_eq!(unset.appearance.shape, super::CursorShape::Block);
    engine.advance(b"\x1b[2 q");
    let steady = engine.cursor();
    assert!(steady.appearance.explicit);
    assert_eq!(steady.appearance.shape, super::CursorShape::Block);
    assert!(!steady.appearance.blinking);
    engine.advance(b"\x1b[0 q");
    assert!(!engine.cursor().appearance.explicit);
}

#[test]
fn blinking_cursor_query_does_not_request_a_style() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut engine = open_engine(20, 5, tx, budget_for_rows(20, 20));
    engine.advance(b"hi");
    let before = engine.cursor();
    engine.advance(b"\x1b[?12$p");
    let after = engine.cursor();
    assert!(!after.appearance.explicit);
    assert_eq!(after.x, before.x);
}

#[test]
fn cursor_blink_modes_do_not_replace_the_terminals_own_cursor() {
    let (tx, rx) = std::sync::mpsc::channel();
    let mut engine = open_engine(20, 5, tx, budget_for_rows(20, 20));
    let reported = |engine: &mut super::AlacrittyEngine| {
        engine.advance(b"\x1b[?12$p");
        rx.try_iter()
            .filter_map(|action| match action {
                crate::terminal::pty::InputAction::Bytes(bytes) => Some(bytes),
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>()
    };
    // `tput cnorm` ends with this reset on many terminals.
    engine.advance(b"\x1b[?12l\x1b[?25h");
    assert!(!engine.cursor().appearance.explicit);
    assert_eq!(reported(&mut engine), b"\x1b[?12;2$y");
    engine.advance(b"\x1b[?12h");
    assert!(!engine.cursor().appearance.explicit);
    assert_eq!(reported(&mut engine), b"\x1b[?12;1$y");

    // A style the program did ask for still follows the blink mode.
    engine.advance(b"\x1b[6 q\x1b[?12h");
    let cursor = engine.cursor().appearance;
    assert!(cursor.explicit && cursor.blinking);
    assert_eq!(cursor.shape, super::CursorShape::Beam);
    engine.advance(b"\x1b[?12l");
    let cursor = engine.cursor().appearance;
    assert!(cursor.explicit && !cursor.blinking);
    engine.advance(b"\x1b[0 q");
    assert!(!engine.cursor().appearance.explicit);
}

#[test]
fn a_prompt_that_only_leaves_a_result_behind_reaches_the_app() {
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut engine = open_engine(20, 5, tx, budget_for_rows(20, 20));
    engine.advance(b"\x1b]7501;state=done\x07");
    let store = engine.take_pending_program_status().unwrap();
    assert!(store.has_current_reports());
    engine.advance(b"\x1b]133;A\x07");
    let store = engine
        .take_pending_program_status()
        .expect("losing authority is a change");
    assert!(!store.is_empty() && !store.has_current_reports());
    engine.advance(b"\x1b]133;A\x07");
    assert!(engine.take_pending_program_status().is_none());
}

#[test]
fn kitty_offsets_stay_inside_the_first_cell() {
    let (tx, _rx) = channel();
    let mut e = open_engine(24, 8, tx, 64 * 1024);
    e.advance(&kitty_command("c=1,r=1,C=1,X=500,Y=400"));
    let placed = e.kitty_visible_placements(10, 20);
    assert_eq!((placed[0].x_offset, placed[0].y_offset), (9, 19));
}

#[test]
fn many_image_rows_reflow_to_real_anchors() {
    use alacritty_terminal::grid::GRAPHICS_TEMP_ANCHOR;
    let (tx, _rx) = channel();
    let mut e = open_engine(24, 8, tx, 4 * 1024 * 1024);
    for row in 0..600 {
        e.advance(format!("{row:0>20}").as_bytes());
        e.advance(&kitty_command("c=1,r=1,C=1"));
        e.advance(b"wxyz\r\n");
    }
    for columns in [9, 24, 13] {
        e.resize(columns, 8);
        let mut anchors = 0;
        e.term.for_each_graphics_anchor(|anchor| {
            anchors += 1;
            assert!(anchor < GRAPHICS_TEMP_ANCHOR, "{columns} columns: {anchor}");
        });
        assert!(anchors >= 600, "{columns} columns kept {anchors} anchors");
    }
}
