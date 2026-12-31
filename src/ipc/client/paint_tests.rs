use super::{host_terminal_shares_local_filesystem_with, paint, write_osc8};
use crate::ipc::protocol::{self, FrameData, FrameDiff};
use ratatui::backend::{Backend, TestBackend};
use ratatui::layout::Position;
use ratatui::Terminal;

fn cell(s: &str) -> protocol::CellData {
    protocol::CellData {
        symbol: s.into(),
        fg: 0,
        bg: 0,
        mods: 0,
    }
}

#[test]
fn osc8_writer_preserves_valid_mjs_file_targets_and_closes_invalid_ones() {
    let mut output = Vec::new();
    write_osc8(
        &mut output,
        Some("file:///repo/server/scripts/reconcile.mjs"),
        true,
    )
    .unwrap();
    assert_eq!(
        output,
        b"\x1b]8;;file:///repo/server/scripts/reconcile.mjs\x1b\\"
    );

    output.clear();
    write_osc8(&mut output, Some("command://run\x07bad"), true).unwrap();
    assert_eq!(output, b"\x1b]8;;\x1b\\");
}

#[test]
fn remote_host_suppresses_server_file_targets_but_keeps_web_links() {
    let mut output = Vec::new();
    write_osc8(
        &mut output,
        Some("file:///repo/server/scripts/reconcile.mjs"),
        false,
    )
    .unwrap();
    assert_eq!(output, b"\x1b]8;;\x1b\\");

    output.clear();
    write_osc8(&mut output, Some("https://luvus.dev/docs"), false).unwrap();
    assert_eq!(output, b"\x1b]8;;https://luvus.dev/docs\x1b\\");
}

#[test]
fn file_link_locality_requires_direct_terminal_evidence() {
    assert!(
        !host_terminal_shares_local_filesystem_with(|_| None),
        "missing evidence must fail closed"
    );
    assert!(host_terminal_shares_local_filesystem_with(|key| {
        (key == "TERM_PROGRAM").then(|| std::ffi::OsString::from("ghostty"))
    }));
    assert!(!host_terminal_shares_local_filesystem_with(|key| {
        match key {
            "TERM_PROGRAM" => Some(std::ffi::OsString::from("ghostty")),
            "SSH_TTY" => Some(std::ffi::OsString::from("/dev/pts/4")),
            _ => None,
        }
    }));
    assert!(!host_terminal_shares_local_filesystem_with(|key| {
        match key {
            "TERM_PROGRAM" => Some(std::ffi::OsString::from("ghostty")),
            "TMUX" => Some(std::ffi::OsString::from("/private/tmux/default,1,0")),
            _ => None,
        }
    }));
    // Windows Terminal would take the Ctrl+click for itself, even when
    // another variable on its own would count as local terminal evidence.
    assert!(!host_terminal_shares_local_filesystem_with(|key| {
        match key {
            "TERM_PROGRAM" => Some(std::ffi::OsString::from("vscode")),
            "WT_SESSION" => Some(std::ffi::OsString::from("8f0c-uuid")),
            _ => None,
        }
    }));
}

#[test]
fn pty_visible_cursor_is_restored_after_spinner_like_diff() {
    let mut term = Terminal::new(TestBackend::new(8, 8)).unwrap();
    let mut cells = vec![cell(" "); 64];
    let f0 = FrameData {
        width: 8,
        height: 8,
        cells: cells.clone(),
        hyperlinks: Vec::new(),
        cursor: Some((1, 4)),
        cursor_visible: true,
        cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    let mut last = None;
    paint(
        &mut term,
        &super::frame_cells(&f0, true),
        f0.cursor,
        f0.cursor_visible,
        true,
        &mut last,
    )
    .unwrap();

    // Crossterm's draw walks the hardware cursor onto each cell. TestBackend
    // does not, so park it on the bottom-right spinner cell the same way.
    term.backend_mut()
        .set_cursor_position(Position::new(7, 7))
        .unwrap();

    cells[63] = cell("*");
    let f1 = FrameData {
        width: 8,
        height: 8,
        cells,
        hyperlinks: Vec::new(),
        cursor: Some((1, 4)),
        cursor_visible: true,
        cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    let diff = FrameDiff {
        width: 8,
        height: 8,
        runs: protocol::diff_runs(&f0, &f1),
        cursor: Some((1, 4)),
        cursor_visible: true,
        cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    paint(
        &mut term,
        &super::diff_cells(&diff, true),
        diff.cursor,
        diff.cursor_visible,
        false,
        &mut last,
    )
    .unwrap();

    assert_eq!(
        term.backend_mut().get_cursor_position().unwrap(),
        Position::new(1, 4)
    );
    assert!(term.backend().cursor_visible());
}

#[test]
fn hidden_pty_cursor_does_not_show_a_luvus_caret() {
    let mut term = Terminal::new(TestBackend::new(8, 8)).unwrap();
    let mut cells = vec![cell(" "); 64];
    let f0 = FrameData {
        width: 8,
        height: 8,
        cells: cells.clone(),
        hyperlinks: Vec::new(),
        cursor: Some((1, 4)),
        cursor_visible: true,
        cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    let mut last = None;
    paint(
        &mut term,
        &super::frame_cells(&f0, true),
        f0.cursor,
        f0.cursor_visible,
        true,
        &mut last,
    )
    .unwrap();
    assert!(term.backend().cursor_visible());

    term.backend_mut()
        .set_cursor_position(Position::new(7, 7))
        .unwrap();

    cells[63] = cell("*");
    let f1 = FrameData {
        width: 8,
        height: 8,
        cells,
        hyperlinks: Vec::new(),
        cursor: Some((1, 4)),
        cursor_visible: false,
        cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    let diff = FrameDiff {
        width: 8,
        height: 8,
        runs: protocol::diff_runs(&f0, &f1),
        cursor: Some((1, 4)),
        cursor_visible: false,
        cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    paint(
        &mut term,
        &super::diff_cells(&diff, true),
        diff.cursor,
        diff.cursor_visible,
        false,
        &mut last,
    )
    .unwrap();

    assert_eq!(
        term.backend_mut().get_cursor_position().unwrap(),
        Position::new(1, 4)
    );
    assert!(!term.backend().cursor_visible());
}

#[test]
fn out_of_bounds_cursor_hides_caret() {
    let mut term = Terminal::new(TestBackend::new(8, 8)).unwrap();
    let mut last = None;
    let cells = vec![cell(" "); 64];
    let f0 = FrameData {
        width: 8,
        height: 8,
        cells,
        hyperlinks: Vec::new(),
        cursor: Some((1, 4)),
        cursor_visible: true,
        cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    paint(
        &mut term,
        &super::frame_cells(&f0, true),
        f0.cursor,
        f0.cursor_visible,
        true,
        &mut last,
    )
    .unwrap();

    paint(&mut term, &[], Some((99, 99)), false, false, &mut last).unwrap();

    assert_eq!(
        term.backend_mut().get_cursor_position().unwrap(),
        Position::new(1, 4)
    );
    assert!(!term.backend().cursor_visible());
}

#[test]
fn hidden_in_view_pty_parks_without_showing() {
    let mut term = Terminal::new(TestBackend::new(8, 8)).unwrap();
    let mut last = None;
    let cells = vec![cell(" "); 64];
    let f0 = FrameData {
        width: 8,
        height: 8,
        cells,
        hyperlinks: Vec::new(),
        cursor: Some((3, 5)),
        cursor_visible: false,
        cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    paint(
        &mut term,
        &super::frame_cells(&f0, true),
        f0.cursor,
        f0.cursor_visible,
        true,
        &mut last,
    )
    .unwrap();

    assert_eq!(
        term.backend_mut().get_cursor_position().unwrap(),
        Position::new(3, 5)
    );
    assert!(!term.backend().cursor_visible());
}

#[test]
fn tab_row_caret_stays_put_on_a_tall_screen() {
    assert_eq!(super::ime_position(Some((3, 0)), 80, 24), Some((3, 0)));
    assert_eq!(super::ime_position(Some((3, 1)), 80, 24), Some((3, 1)));
}

#[test]
fn grok_prompt_caret_stays_put() {
    assert_eq!(super::ime_position(Some((4, 20)), 80, 24), Some((4, 20)));
}
