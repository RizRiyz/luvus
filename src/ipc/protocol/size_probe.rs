use super::*;
use ratatui::style::Color;

fn cell(s: &str, fg: Color) -> CellData {
    CellData {
        symbol: s.into(),
        fg: pack(fg),
        bg: pack(Color::Reset),
        mods: 0,
    }
}
fn full_frame(w: u16, h: u16) -> FrameData {
    let mut cells = Vec::new();
    for _ in 0..(w as usize * h as usize) {
        cells.push(cell(" ", Color::Reset));
    }
    FrameData {
        width: w,
        height: h,
        cells,
        hyperlinks: Vec::new(),
        cursor: Some((0, 0)),
        cursor_visible: true,
        cursor_style: HostCursorStyle::default(),
    }
}
fn ser(m: &ServerMessage) -> usize {
    let mut b = Vec::new();
    write_message(&mut b, m).unwrap();
    b.len()
}

/// Run with `cargo test --features dev-tools measure_wire_sizes -- --nocapture`.
#[test]
fn measure_wire_sizes() {
    let f0 = full_frame(120, 32);
    let full = ser(&ServerMessage::Frame(f0.clone()));
    // simulate typing one char
    let mut f1 = f0.clone();
    f1.cells[100] = cell("a", Color::Rgb(200, 255, 26));
    f1.cursor = Some((1, 0));
    let d1 = ser(&ServerMessage::FrameDiff(FrameDiff {
        width: 120,
        height: 32,
        runs: diff_runs(&f0, &f1),
        cursor: f1.cursor,
        cursor_visible: f1.cursor_visible,
        cursor_style: HostCursorStyle::default(),
    }));
    // simulate a line of output: 40 chars, same color
    let mut f2 = f0.clone();
    for i in 0..40 {
        f2.cells[200 + i] = cell("x", Color::Rgb(200, 255, 26));
    }
    let d2 = ser(&ServerMessage::FrameDiff(FrameDiff {
        width: 120,
        height: 32,
        runs: diff_runs(&f0, &f2),
        cursor: Some((40, 1)),
        cursor_visible: true,
        cursor_style: HostCursorStyle::default(),
    }));
    // a full-screen redraw of same-colored text (worst streaming case)
    let mut f3 = f0.clone();
    for c in f3.cells.iter_mut() {
        *c = cell("#", Color::Rgb(200, 255, 26));
    }
    let d3 = ser(&ServerMessage::FrameDiff(FrameDiff {
        width: 120,
        height: 32,
        runs: diff_runs(&f0, &f3),
        cursor: Some((0, 0)),
        cursor_visible: true,
        cursor_style: HostCursorStyle::default(),
    }));
    println!("FULL frame (120x32)      : {full} bytes");
    println!(
        "DIFF, 1 char typed       : {d1} bytes  ({}x smaller)",
        full / d1.max(1)
    );
    println!(
        "DIFF, 40-char line       : {d2} bytes  ({}x smaller)",
        full / d2.max(1)
    );
    println!(
        "DIFF, full-screen redraw : {d3} bytes  ({}x smaller)",
        full / d3.max(1)
    );
}
