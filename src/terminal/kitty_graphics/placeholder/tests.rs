use super::*;
use crate::terminal::kitty_graphics::{base64_encode, encode_host_frame};
use crate::terminal::kitty_graphics::{HostGraphicsCache, ScreenPlacement, SourceKey};
use crate::terminal::vt::alacritty::AlacrittyEngine;
use crate::terminal::vt::VtEngine;
use std::collections::{HashMap, HashSet};

const PLACEHOLDER: char = '\u{10EEEE}';

fn engine(cols: u16, rows: u16) -> AlacrittyEngine {
    engine_with_graphics(
        cols,
        rows,
        crate::terminal::kitty_graphics::GraphicsRuntime::for_tests(),
    )
}

fn engine_with_graphics(
    cols: u16,
    rows: u16,
    graphics: crate::terminal::kitty_graphics::GraphicsRuntime,
) -> AlacrittyEngine {
    graphics.runtime_cells.set(10, 20);
    let (tx, _rx) = std::sync::mpsc::channel();
    AlacrittyEngine::with_graphics(
        cols,
        rows,
        tx,
        64 * 1024,
        crate::terminal::appearance::PaneAppearance::default(),
        graphics,
    )
}

/// `a=T,U=1`, the way Claude Code stores an image and its virtual placement.
fn store(id: u32, size: (u32, u32), extra: &str) -> Vec<u8> {
    let pixels = vec![9; (size.0 * size.1 * 4) as usize];
    let mut command = format!(
        "\x1b_Ga=T,U=1,q=2,f=32,s={},v={},i={id},{extra};",
        size.0, size.1
    )
    .into_bytes();
    base64_encode(&pixels, &mut command);
    command.extend_from_slice(b"\x1b\\");
    command
}

fn rgb(id: u32) -> String {
    format!(
        "\x1b[38;2;{};{};{}m",
        id >> 16 & 255,
        id >> 8 & 255,
        id & 255
    )
}

fn marked(marks: &[usize]) -> String {
    std::iter::once(PLACEHOLDER)
        .chain(marks.iter().map(|index| MARKS[*index]))
        .collect()
}

/// Print a whole image with its top-left cell at a 1-based screen position.
fn print(id: u32, at: (u32, u32), size: (usize, usize)) -> String {
    let mut out = rgb(id);
    for row in 0..size.1 {
        out.push_str(&format!("\x1b[{};{}H", at.1 + row as u32, at.0));
        for column in 0..size.0 {
            out.push_str(&marked(&[row, column]));
        }
    }
    out.push_str("\x1b[39m");
    out
}

/// Position, size, and source rectangle of every image piece. A source size of
/// zero is the full axis.
type Piece = ((i32, i32), (u32, u32), (u32, u32, u32, u32));

fn pieces(engine: &AlacrittyEngine) -> Vec<Piece> {
    engine
        .kitty_visible_placements(10, 20)
        .iter()
        .map(|p| {
            (
                (p.viewport_col, p.viewport_row),
                (p.grid_cols, p.grid_rows),
                (p.source_x, p.source_y, p.source_width, p.source_height),
            )
        })
        .collect()
}

const FULL: (u32, u32, u32, u32) = (0, 0, 0, 0);
const CLAUDE_ID: u32 = 8_684_350;

/// A 12×4-cell image at column 3, row 2 of a 40×10 pane.
fn claude_image() -> AlacrittyEngine {
    let mut engine = engine(40, 10);
    engine.advance(b"text\r\n");
    engine.advance(&store(CLAUDE_ID, (120, 80), "c=12,r=4,p=1"));
    engine.advance(print(CLAUDE_ID, (3, 2), (12, 4)).as_bytes());
    engine
}

#[test]
fn marks_match_the_protocol_and_take_no_cell() {
    assert!(MARKS.is_sorted());
    assert_eq!(mark_value('\u{305}'), Some(0));
    assert_eq!(mark_value('\u{30d}'), Some(1));
    assert_eq!(mark_value('\u{30e}'), Some(2));
    assert_eq!(mark_value('\u{1d244}'), Some(296));
    assert_eq!(mark_value('\u{301}'), None);
    for mark in MARKS {
        let mut engine = engine(4, 2);
        engine.advance(format!("{PLACEHOLDER}{mark}").as_bytes());
        assert_eq!(engine.cursor().x, 1, "{mark:?}");
    }
}

#[test]
fn a_whole_image_is_one_placement_and_its_cells_read_as_spaces() {
    let engine = claude_image();
    assert_eq!(pieces(&engine), [((2, 1), (12, 4), FULL)]);
    assert!(engine.has_kitty_graphics());

    assert_eq!(engine.screen_rows()[1].trim(), "");
    let mut symbols = String::new();
    engine.for_each_cell(&mut |_, _, symbol, _| symbols.push_str(symbol));
    assert_eq!(symbols.trim_end(), "text");
    assert!(symbols.is_ascii());
    let copied = engine.retained_selection_text(((0, 0), (3, 39))).unwrap();
    assert_eq!(copied.trim_end(), "text");
}

#[test]
fn storing_a_virtual_placement_draws_nothing_and_keeps_the_cursor() {
    let mut engine = engine(20, 5);
    engine.advance(b"ab");
    engine.advance(&store(5, (20, 20), "c=2,r=1"));
    assert_eq!((engine.cursor().x, engine.cursor().y), (2, 0));
    assert_eq!(pieces(&engine), []);
}

#[test]
fn an_image_scrolls_with_its_rows() {
    let mut engine = claude_image();
    engine.advance(b"\x1b[10;1H\n\n\n");
    // Two of its four rows left the screen. The rest shows the lower half.
    assert_eq!(pieces(&engine), [((2, 0), (12, 2), (0, 40, 0, 40))]);
    engine.scroll(3);
    assert_eq!(pieces(&engine), [((2, 1), (12, 4), FULL)]);
    engine.scroll_to_bottom();
    engine.advance(b"\n\n");
    assert_eq!(pieces(&engine), []);
}

#[test]
fn an_image_deep_in_packed_history_is_still_there() {
    let mut engine = claude_image();
    engine.set_history_budget(4 * 1024 * 1024);
    engine.advance(b"\x1b[10;1H");
    engine.advance("line\r\n".repeat(300).as_bytes());
    engine.finish_output_batch();
    assert!(engine.history_metrics().packed_rows.unwrap() > 0);
    assert_eq!(pieces(&engine), []);
    engine.scroll_to_top();
    assert_eq!(pieces(&engine), [((2, 1), (12, 4), FULL)]);
}

/// `cargo test --release placeholder_scan_benchmark -- --ignored --nocapture`
#[test]
#[ignore = "manual performance measurement"]
fn placeholder_scan_benchmark() {
    let time = |label: &str, engine: &AlacrittyEngine| {
        let start = std::time::Instant::now();
        for _ in 0..2_000 {
            std::hint::black_box(engine.kitty_visible_placements(10, 20));
        }
        println!("{label}: {:?} per frame", start.elapsed() / 2_000);
    };
    let text = "some ordinary text ".repeat(1_000);
    let mut engine = engine(200, 60);
    engine.advance(text.as_bytes());
    time("200x60, no image", &engine);
    engine.advance(&store(1, (300, 160), "c=30,r=8"));
    time("200x60, image stored but not shown", &engine);
    engine.advance(print(1, (5, 5), (30, 8)).as_bytes());
    time("200x60, one 30x8 image", &engine);

    let row = (0..100)
        .map(|column| marked(&[0, column]))
        .collect::<String>();
    let bytes = (rgb(1) + &row).repeat(1_000);
    let start = std::time::Instant::now();
    engine.advance(bytes.as_bytes());
    println!("100,000 placeholder cells parsed in {:?}", start.elapsed());
}

#[test]
fn printing_over_an_image_hides_only_those_cells() {
    let mut engine = claude_image();
    engine.advance(b"\x1b[3;7Hhi");
    assert_eq!(
        pieces(&engine),
        [
            ((2, 1), (12, 1), (0, 0, 0, 20)),
            ((2, 2), (4, 1), (0, 20, 40, 20)),
            ((8, 2), (6, 1), (60, 20, 60, 20)),
            ((2, 3), (12, 2), (0, 40, 0, 40)),
        ]
    );
    let ids = engine
        .kitty_visible_placements(10, 20)
        .iter()
        .map(|p| p.placement_id)
        .collect::<HashSet<_>>();
    assert_eq!(ids.len(), 4);
    assert!(ids.iter().all(|id| *id > u64::from(u32::MAX)));

    engine.advance(b"\x1b[2J");
    assert_eq!(pieces(&engine), []);
}

#[test]
fn omitted_marks_continue_from_the_cell_to_the_left() {
    let mut engine = engine(20, 5);
    engine.advance(&store(42, (60, 40), "c=6,r=2"));
    // Only the first cell of each row says where it is. 256-color id.
    let bare = PLACEHOLDER.to_string().repeat(5);
    let rows = format!(
        "\x1b[38;5;42m{}{bare}\r\n{}{bare}\x1b[39m",
        marked(&[0]),
        marked(&[1])
    );
    engine.advance(rows.as_bytes());
    assert_eq!(pieces(&engine), [((0, 0), (6, 2), FULL)]);

    // A gap ends the run: bare cells after it start at the top left again.
    engine.advance(format!("\x1b[4;1H\x1b[38;5;42m{PLACEHOLDER}\x1b[1C{PLACEHOLDER}").as_bytes());
    assert_eq!(
        pieces(&engine)[1..],
        [
            ((0, 3), (1, 1), (0, 0, 10, 20)),
            ((2, 3), (1, 1), (0, 0, 10, 20)),
        ]
    );
}

#[test]
fn a_third_mark_extends_the_image_id_past_24_bits() {
    let mut engine = engine(20, 5);
    let id = 2 << 24 | 42;
    engine.advance(&store(id, (20, 20), "c=2,r=1"));
    engine.advance(format!("\x1b[38;5;42m{}{}", marked(&[0, 0, 2]), marked(&[0, 1])).as_bytes());
    let shown = engine.kitty_visible_placements(10, 20);
    assert_eq!(shown.len(), 1);
    assert_eq!((shown[0].image_id, shown[0].grid_cols), (id, 2));
}

#[test]
fn underline_color_picks_one_of_several_virtual_placements() {
    let mut engine = engine(20, 6);
    engine.advance(&store(7, (40, 40), "c=4,r=2,p=1"));
    engine.advance(b"\x1b_Ga=p,U=1,q=2,i=7,p=2,c=2,r=1\x1b\\");
    let cell = marked(&[0, 0]);
    engine.advance(format!("{}{cell}\r\n\x1b[58;5;2m{cell}", rgb(7)).as_bytes());
    engine.advance(format!("\r\n\x1b[58;5;9m{cell}").as_bytes());
    assert_eq!(
        pieces(&engine),
        [
            ((0, 0), (1, 1), (0, 0, 10, 20)),
            ((0, 1), (1, 1), (0, 0, 20, 0)),
        ],
        "an unknown placement id shows nothing"
    );
}

#[test]
fn an_image_keeps_its_shape_centered_in_a_box_of_another_shape() {
    // 10×2 cells are 100×40 pixels. A square image fills four middle columns.
    assert_eq!(fit((10, 2), (64, 64), (10, 20)), ((3, 7), (0, 2)));
    // 2×10 cells are 20×200 pixels. A square image fills one middle row.
    assert_eq!(fit((2, 10), (64, 64), (10, 20)), ((0, 2), (5, 6)));
    // Less than half a cell short: fill the box instead of leaving a gap.
    assert_eq!(fit((30, 8), (640, 360), (8, 17)), ((0, 30), (0, 8)));
    assert_eq!(fit((1, 1), (4096, 1), (10, 20)), ((0, 1), (0, 1)));
    assert_eq!(fit((3, 2), (10, 10), (0, 0)), ((0, 3), (0, 2)));

    let mut engine = engine(20, 5);
    engine.advance(&store(6, (64, 64), "c=10,r=2"));
    engine.advance(print(6, (1, 1), (10, 2)).as_bytes());
    assert_eq!(pieces(&engine), [((3, 0), (4, 2), FULL)]);
}

#[test]
fn deletes_follow_the_virtual_placement_rules() {
    let shown = |command: &str| {
        let mut engine = claude_image();
        engine.advance(command.as_bytes());
        pieces(&engine).len()
    };
    // Position-based deletes never touch a placement without a position.
    for keep in ["d=a", "d=A", "d=c", "d=C", "d=p,p=1", "d=i,i=9"] {
        assert_eq!(shown(&format!("\x1b_Ga=d,{keep},q=2\x1b\\")), 1, "{keep}");
    }
    assert_eq!(
        shown(&format!("\x1b_Ga=d,d=i,i={CLAUDE_ID},p=2\x1b\\")),
        1,
        "another placement id"
    );
    for remove in ["d=i", "d=I"] {
        let command = format!("\x1b_Ga=d,{remove},i={CLAUDE_ID},q=2\x1b\\");
        assert_eq!(shown(&command), 0, "{remove}");
    }
}

#[test]
fn deleting_direct_placements_keeps_an_image_a_placeholder_still_shows() {
    let mut engine = claude_image();
    engine.advance(format!("\x1b[9;1H\x1b_Ga=p,q=2,i={CLAUDE_ID},c=2,r=1\x1b\\").as_bytes());
    assert_eq!(pieces(&engine).len(), 2);
    engine.advance(b"\x1b_Ga=d,d=A,q=2\x1b\\");
    assert_eq!(pieces(&engine), [((2, 1), (12, 4), FULL)]);
}

#[test]
fn replacing_an_image_drops_its_old_virtual_placement() {
    let mut engine = claude_image();
    engine.advance(&store(CLAUDE_ID, (60, 40), "c=6,r=2,p=1"));
    // The old cells now describe a smaller image. Only its cells are drawn.
    assert_eq!(pieces(&engine), [((2, 1), (6, 2), FULL)]);
}

#[test]
fn a_placement_id_names_one_placement_of_either_kind() {
    let areas = |engine: &AlacrittyEngine| -> Vec<_> {
        let shown = pieces(engine).into_iter();
        shown.map(|(at, size, _)| (at, size)).collect()
    };
    let mut engine = claude_image();
    let direct = format!("\x1b[9;1H\x1b_Ga=p,q=2,i={CLAUDE_ID},p=1,c=2,r=1\x1b\\");
    engine.advance(direct.as_bytes());
    assert_eq!(areas(&engine), [((0, 8), (2, 1))]);
    let placeholder = format!("\x1b_Ga=p,U=1,q=2,i={CLAUDE_ID},p=1,c=12,r=4\x1b\\");
    engine.advance(placeholder.as_bytes());
    assert_eq!(areas(&engine), [((2, 1), (12, 4))]);
}

#[test]
fn the_alternate_screen_hides_and_restores_an_image() {
    let mut engine = claude_image();
    engine.advance(b"\x1b[?1049h");
    assert_eq!(pieces(&engine), []);
    engine.advance(b"\x1b[?1049l");
    assert_eq!(pieces(&engine), [((2, 1), (12, 4), FULL)]);
}

#[test]
fn a_resize_keeps_the_image() {
    let mut engine = claude_image();
    engine.resize(60, 12);
    assert_eq!(pieces(&engine).len(), 1);
    engine.resize(20, 12);
    let shown = pieces(&engine);
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert_eq!(shown[0].1, (12, 4));
}

#[test]
fn an_image_survives_every_split_and_synchronized_output() {
    let mut bytes = b"\x1b[?2026h".to_vec();
    bytes.extend_from_slice(&store(3, (20, 20), "c=2,r=1"));
    bytes.extend_from_slice(print(3, (2, 1), (2, 1)).as_bytes());
    bytes.extend_from_slice(b"Z\x1b[?2026l");
    for split in 1..bytes.len() {
        let mut engine = engine(10, 3);
        engine.advance(&bytes[..split]);
        engine.advance(&bytes[split..]);
        assert_eq!(pieces(&engine), [((1, 0), (2, 1), FULL)], "split {split}");
        assert_eq!(engine.screen_rows()[0].trim_end(), "   Z", "split {split}");
    }
}

#[test]
fn cells_stay_blank_while_graphics_are_off() {
    let mut engine = engine_with_graphics(
        10,
        4,
        crate::terminal::kitty_graphics::GraphicsRuntime::new(false),
    );
    engine.advance(&store(1, (100, 100), "c=2,r=2"));
    engine.advance(b"\r\n");
    engine.advance(print(1, (2, 2), (2, 2)).as_bytes());
    assert_eq!(engine.screen_rows()[1].trim(), "");
    assert!(!engine.has_kitty_graphics());
}

#[test]
fn a_screen_of_unrelated_cells_stays_bounded() {
    let mut engine = engine(200, 100);
    engine.advance(&store(1, (100, 100), "c=100,r=100"));
    let mut bytes = rgb(1);
    for cell in 0..20_000usize {
        bytes.push_str(&marked(&[cell * 7 % 100, cell * 13 % 100]));
    }
    engine.advance(bytes.as_bytes());
    assert!(engine.kitty_visible_placements(10, 20).len() <= MAX_BLOCKS);
}

#[test]
fn the_host_uploads_once_and_redraws_only_what_moved() {
    let mut engine = claude_image();
    let mut cache = HostGraphicsCache::default();
    let mut frame = |engine: &AlacrittyEngine| {
        let screens = engine
            .kitty_visible_placements(10, 20)
            .into_iter()
            .map(|visible| ScreenPlacement {
                pane_id: 1,
                area_x: 0,
                area_y: 0,
                area_width: 40,
                area_height: 10,
                cell_width_px: 10,
                cell_height_px: 20,
                visible,
            })
            .collect::<Vec<_>>();
        let live = HashSet::from([1]);
        let retained = engine
            .retained_kitty_images()
            .into_iter()
            .map(|(image_id, print)| {
                (
                    SourceKey {
                        pane_id: 1,
                        image_id,
                    },
                    print,
                )
            })
            .collect::<HashMap<_, _>>();
        let bytes = encode_host_frame(&mut cache, &screens, &live, &live, &retained);
        String::from_utf8(bytes).unwrap()
    };

    let first = frame(&engine);
    assert_eq!(first.matches("a=t,").count(), 1);
    assert!(first.contains("\x1b[2;3H\x1b_Ga=p,"), "{first}");
    assert!(first.contains("c=12,r=4"), "{first}");
    assert!(!first.contains("U=1") && !first.contains(PLACEHOLDER));
    assert_eq!(frame(&engine), "");

    engine.advance(b"\x1b[10;1H\n");
    let moved = frame(&engine);
    assert!(!moved.contains("a=t,"), "{moved}");
    assert!(moved.contains("\x1b[1;3H\x1b_Ga=p,"), "{moved}");

    engine.advance(b"\x1b[2J");
    let erased = frame(&engine);
    assert!(erased.contains("a=d,d=i,"), "{erased}");
    assert!(!erased.contains("a=p,"), "{erased}");
}
