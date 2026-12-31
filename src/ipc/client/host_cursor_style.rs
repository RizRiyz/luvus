fn cursor_style_bytes(style: crate::ipc::protocol::HostCursorStyle) -> Vec<u8> {
    let mut out = Vec::new();
    let mut session = super::AppliedHostCursor::default();
    super::apply_host_cursor(&mut out, style, &mut session).unwrap();
    out
}

#[test]
fn blinking_bar_uses_decscusr_and_osc12() {
    let bytes = cursor_style_bytes(crate::ipc::protocol::HostCursorStyle {
        shape: 2,
        blinking: true,
        color: Some(0x00ff_ffff),
        explicit: true,
    });
    assert_eq!(bytes, b"\x1b[5 q\x1b]12;#ffffff\x1b\\");
}

#[test]
fn unset_style_is_decscusr_0_and_explicit_block_is_decscusr_2() {
    let unset = cursor_style_bytes(crate::ipc::protocol::HostCursorStyle::default());
    assert_eq!(unset, b"\x1b[0 q");
    let steady = cursor_style_bytes(crate::ipc::protocol::HostCursorStyle {
        explicit: true,
        ..crate::ipc::protocol::HostCursorStyle::default()
    });
    assert_eq!(steady, b"\x1b[2 q");
}

#[test]
fn exit_restores_shape_only_after_a_change_and_color_only_after_osc12() {
    let mut session = super::AppliedHostCursor::default();
    let mut out = Vec::new();
    super::restore_applied_host_cursor(&mut out, &session).unwrap();
    assert!(out.is_empty());

    super::apply_host_cursor(
        &mut out,
        crate::ipc::protocol::HostCursorStyle::default(),
        &mut session,
    )
    .unwrap();
    out.clear();
    super::restore_applied_host_cursor(&mut out, &session).unwrap();
    assert!(out.is_empty());

    let mut session = super::AppliedHostCursor::default();
    super::apply_host_cursor(
        &mut Vec::new(),
        crate::ipc::protocol::HostCursorStyle {
            shape: 2,
            blinking: true,
            color: None,
            explicit: true,
        },
        &mut session,
    )
    .unwrap();
    super::restore_applied_host_cursor(&mut out, &session).unwrap();
    assert_eq!(out, b"\x1b[0 q");

    out.clear();
    let mut session = super::AppliedHostCursor::default();
    super::apply_host_cursor(
        &mut Vec::new(),
        crate::ipc::protocol::HostCursorStyle {
            color: Some(0x00ff_ffff),
            ..crate::ipc::protocol::HostCursorStyle::default()
        },
        &mut session,
    )
    .unwrap();
    super::restore_applied_host_cursor(&mut out, &session).unwrap();
    assert_eq!(out, b"\x1b]112\x1b\\");
}

#[test]
fn cursor_style_follows_the_final_cup_and_precedes_show() {
    use std::io::{self, Write};

    use ratatui::backend::Backend;
    use ratatui::buffer::Cell;
    use ratatui::layout::{Position, Rect, Size};
    use ratatui::{Terminal, TerminalOptions, Viewport};

    struct OrderBackend {
        bytes: Vec<u8>,
        width: u16,
        height: u16,
        cursor: Position,
        visible: bool,
    }

    impl Write for OrderBackend {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.bytes.extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Backend for OrderBackend {
        type Error = io::Error;

        fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
        where
            I: Iterator<Item = (u16, u16, &'a Cell)>,
        {
            for (x, y, cell) in content {
                write!(self, "\x1b[{};{}H{}", y + 1, x + 1, cell.symbol())?;
                self.cursor = Position::new(x, y);
            }
            Ok(())
        }

        fn hide_cursor(&mut self) -> io::Result<()> {
            self.bytes.extend_from_slice(b"\x1b[?25l");
            self.visible = false;
            Ok(())
        }

        fn show_cursor(&mut self) -> io::Result<()> {
            self.bytes.extend_from_slice(b"\x1b[?25h");
            self.visible = true;
            Ok(())
        }

        fn get_cursor_position(&mut self) -> io::Result<Position> {
            Ok(self.cursor)
        }

        fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
            let position = position.into();
            self.cursor = position;
            write!(self, "\x1b[{};{}H", position.y + 1, position.x + 1)
        }

        fn clear(&mut self) -> io::Result<()> {
            self.bytes.extend_from_slice(b"\x1b[2J");
            Ok(())
        }

        fn clear_region(&mut self, _: ratatui::backend::ClearType) -> io::Result<()> {
            Ok(())
        }

        fn size(&self) -> io::Result<Size> {
            Ok(Size {
                width: self.width,
                height: self.height,
            })
        }

        fn window_size(&mut self) -> io::Result<ratatui::backend::WindowSize> {
            Ok(ratatui::backend::WindowSize {
                columns_rows: Size {
                    width: self.width,
                    height: self.height,
                },
                pixels: Size {
                    width: 0,
                    height: 0,
                },
            })
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let style = crate::ipc::protocol::HostCursorStyle {
        shape: 2,
        blinking: true,
        color: Some(0x00ff_ffff),
        explicit: true,
    };
    let mut cell = Cell::default();
    cell.set_symbol("Z");
    let cells = [(1, 0, cell)];
    let backend = OrderBackend {
        bytes: Vec::new(),
        width: 8,
        height: 4,
        cursor: Position::ORIGIN,
        visible: true,
    };
    let mut terminal = Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: Viewport::Fixed(Rect::new(0, 0, 8, 4)),
        },
    )
    .unwrap();
    let mut last_cursor = None;
    let mut last_style = super::AppliedHostCursor::default();
    super::paint_host_frame(
        &mut terminal,
        &cells,
        Some((3, 1)),
        false,
        false,
        &mut last_cursor,
        style,
        &mut last_style,
        |backend| {
            backend.set_cursor_position(Position::new(0, 0))?;
            Ok(())
        },
    )
    .unwrap();
    let hidden = terminal.backend_mut().bytes.clone();
    let hidden = String::from_utf8(hidden).unwrap();
    assert!(hidden.contains("\u{1b}[2;4H"), "{hidden:?}");
    assert!(!hidden.contains("\u{1b}[5 q"), "{hidden:?}");
    assert!(!hidden.contains("\u{1b}[?25h"), "{hidden:?}");
    assert!(last_style.last.is_none());
    assert!(!last_style.shape_changed);
    assert!(!last_style.color_changed);

    terminal.backend_mut().bytes.clear();
    super::paint_host_frame(
        &mut terminal,
        &cells,
        Some((3, 1)),
        true,
        false,
        &mut last_cursor,
        style,
        &mut last_style,
        |backend| {
            backend.set_cursor_position(Position::new(0, 0))?;
            Ok(())
        },
    )
    .unwrap();
    let shown = String::from_utf8(terminal.backend_mut().bytes.clone()).unwrap();
    let cup = shown.rfind("\u{1b}[2;4H").expect(&shown);
    let style_at = shown
        .find("\u{1b}[5 q\u{1b}]12;#ffffff\u{1b}\\")
        .expect(&shown);
    let show_at = shown.find("\u{1b}[?25h").expect(&shown);
    assert!(cup < style_at, "{shown:?}");
    assert!(style_at < show_at, "{shown:?}");
    assert!(!shown[..cup].contains("\u{1b}[5 q"), "{shown:?}");
}
