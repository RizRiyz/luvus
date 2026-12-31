use super::*;
use ratatui::backend::TestBackend;

#[test]
fn input_waits_for_busy_receipt_writer_and_wakes_on_route_change() {
    use std::sync::mpsc;
    use std::time::Duration;

    struct HeldWriter {
        bytes: Arc<Mutex<Vec<u8>>>,
        entered: Option<mpsc::Sender<()>>,
        release: mpsc::Receiver<()>,
    }
    impl Write for HeldWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if let Some(entered) = self.entered.take() {
                entered.send(()).unwrap();
                self.release.recv_timeout(Duration::from_secs(2)).unwrap();
            }
            self.bytes.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    for change in ["finish", "replace", "close"] {
        let route = InputRoute::default();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        route.replace(Some(Box::new(HeldWriter {
            bytes: bytes.clone(),
            entered: Some(entered_tx),
            release: release_rx,
        })));
        let generation = route.generation();
        let receipt_route = route.clone();
        let receipt = thread::spawn(move || {
            receipt_route
                .send_if_generation(generation, ClientMessage::ClipboardSucceeded { receipt: 7 })
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let input_route = route.clone();
        let (done_tx, done_rx) = mpsc::channel();
        let input = thread::spawn(move || {
            done_tx
                .send(input_route.send(Event::Paste("typed".into())))
                .unwrap()
        });
        let returned_early = done_rx.recv_timeout(Duration::from_millis(30)).ok();
        if change == "replace" {
            route.replace(None);
        }
        if change == "close" {
            route.close();
        }
        release_tx.send(()).unwrap();
        receipt.join().unwrap();
        input.join().unwrap();
        assert!(
            returned_early.is_none(),
            "input returned while the writer was held: {change}"
        );
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            change != "close"
        );
        let captured = bytes.lock().unwrap().clone();
        let mut cursor = std::io::Cursor::new(captured);
        assert!(matches!(
            protocol::read_message(&mut cursor).unwrap(),
            ClientMessage::ClipboardSucceeded { receipt: 7 }
        ));
        if change == "finish" {
            assert!(
                matches!(protocol::read_message(&mut cursor).unwrap(), ClientMessage::Paste(text) if text == "typed")
            );
        }
        assert_eq!(cursor.position(), cursor.get_ref().len() as u64);
    }
}

#[test]
fn color_flush_sends_the_queued_clipboard_receipt_without_another_key() {
    use std::sync::mpsc;
    use std::time::Duration;

    struct HeldWriter {
        bytes: Arc<Mutex<Vec<u8>>>,
        entered: Option<mpsc::Sender<()>>,
        release: mpsc::Receiver<()>,
    }
    impl Write for HeldWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if let Some(entered) = self.entered.take() {
                entered.send(()).unwrap();
                self.release.recv_timeout(Duration::from_secs(2)).unwrap();
            }
            self.bytes.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let route = InputRoute::default();
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    route.replace(Some(Box::new(HeldWriter {
        bytes: bytes.clone(),
        entered: Some(entered_tx),
        release: release_rx,
    })));
    let generation = route.generation();
    let publishing = route.clone();
    let publish = thread::spawn(move || {
        publishing.publish_terminal_colors(
            1,
            Some(crate::terminal::theme_probe::TerminalColors {
                fg: [1, 1, 1],
                bg: [2, 2, 2],
                palette: [[0; 3]; 16],
                palette_mask: 0,
            }),
        )
    });
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    route.send_if_generation(generation, ClientMessage::ClipboardSucceeded { receipt: 9 });
    release_tx.send(()).unwrap();
    assert!(publish.join().unwrap());
    let captured = bytes.lock().unwrap().clone();
    let mut cursor = std::io::Cursor::new(captured);
    assert!(matches!(
        protocol::read_message(&mut cursor).unwrap(),
        ClientMessage::TerminalColors(Some(colors)) if colors.bg == [2, 2, 2]
    ));
    assert!(
        matches!(
            protocol::read_message(&mut cursor).unwrap(),
            ClientMessage::ClipboardSucceeded { receipt: 9 }
        ),
        "a clipboard receipt queued during the color write must leave with that writer"
    );
    assert_eq!(cursor.position(), cursor.get_ref().len() as u64);
}

#[test]
fn blocked_input_write_does_not_block_switch_or_close_or_restore_retired_writer() {
    use std::sync::mpsc;
    use std::time::Duration;

    struct BlockedWriter {
        entered: Option<mpsc::Sender<()>>,
        release: mpsc::Receiver<()>,
        fail: bool,
    }
    impl Write for BlockedWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if let Some(entered) = self.entered.take() {
                entered.send(()).unwrap();
                self.release.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            if self.fail {
                Err(std::io::ErrorKind::BrokenPipe.into())
            } else {
                Ok(bytes.len())
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    for close in [false, true] {
        for fail in [false, true] {
            let route = InputRoute::default();
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            route.replace(Some(Box::new(BlockedWriter {
                entered: Some(entered_tx),
                release: release_rx,
                fail,
            })));
            let sender = route.clone();
            let sending = thread::spawn(move || sender.send(Event::Paste("old".into())));
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let capture = Capture::default();
            let replacement = capture.clone();
            let changing = route.clone();
            let (done_tx, done_rx) = mpsc::channel();
            let replacing = thread::spawn(move || {
                if close {
                    changing.close();
                } else {
                    changing.replace(Some(Box::new(replacement)));
                }
                done_tx.send(()).unwrap();
            });
            let completed = done_rx.recv_timeout(Duration::from_secs(2)).is_ok();
            // Always release and join the workers, including on regression.
            release_tx.send(()).unwrap();
            sending.join().unwrap();
            replacing.join().unwrap();
            assert!(completed, "route change waited for the blocked write");
            assert_eq!(route.send(Event::Paste("new".into())), !close);
            let bytes = capture.0.lock().unwrap().clone();
            if close {
                assert!(bytes.is_empty());
                assert!(route.writer.lock().unwrap().active.is_none());
            } else {
                let mut bytes = std::io::Cursor::new(bytes);
                assert!(matches!(protocol::read_message(&mut bytes).unwrap(),
                    ClientMessage::Paste(text) if text == "new"));
                assert_eq!(bytes.position(), bytes.get_ref().len() as u64);
            }
        }
    }
}

#[test]
fn session_input_route_moves_complete_events_and_survives_old_disconnect() {
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    struct Disconnected;
    impl Write for Disconnected {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    use ratatui::crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};
    let route = InputRoute::default();
    route.replace(Some(Box::new(Disconnected)));
    assert!(route.send(Event::Paste("old".into())));
    assert!(route.send(Event::Paste("during handoff".into())));
    for _ in 0..10 {
        let capture = Capture::default();
        route.replace(Some(Box::new(capture.clone())));
        let mouse = MouseEvent {
            kind: MouseEventKind::Moved,
            column: 7,
            row: 2,
            modifiers: KeyModifiers::NONE,
        };
        assert!(route.send(Event::Mouse(mouse)));
        assert!(route.send(Event::Paste("new\n雪".into())));
        route.replace(None);
        assert!(route.send(Event::Paste("gap".into())));
        let bytes = capture.0.lock().unwrap().clone();
        let mut bytes = std::io::Cursor::new(bytes);
        assert!(matches!(protocol::read_message(&mut bytes).unwrap(),
            ClientMessage::Mouse(received) if received == mouse));
        assert!(matches!(protocol::read_message(&mut bytes).unwrap(),
            ClientMessage::Paste(text) if text == "new\n雪"));
        assert_eq!(bytes.position(), bytes.get_ref().len() as u64);
    }
    route.close();
    assert!(!route.send(Event::Paste("after detach".into())));
}

#[test]
fn paste_event_preserves_windows_paths_quotes_and_unicode() {
    let command = r#".\.venv\Scripts\python.exe .\youtube_folder_uploader.py --folder "E:\Vídeos\Pendientes €""#;
    let message = event_message(Event::Paste(command.to_string()));
    assert!(matches!(
        message,
        Some(ClientMessage::Paste(text)) if text == command
    ));
}

#[test]
fn image_paste_chord_uses_binary_data_and_falls_back_to_the_key() {
    let key = ratatui::crossterm::event::KeyEvent::new(
        ratatui::crossterm::event::KeyCode::Char('v'),
        ratatui::crossterm::event::KeyModifiers::CONTROL,
    );
    assert!(matches!(
        event_message_with_image(Event::Key(key), || Some(vec![1, 2, 3])),
        Some(ClientMessage::ClipboardImage(bytes)) if bytes == [1, 2, 3]
    ));
    assert!(matches!(
        event_message_with_image(Event::Key(key), || None),
        Some(ClientMessage::Key(fallback)) if fallback == key
    ));
}

#[test]
fn session_handoff_replaces_only_the_session_selector() {
    let raw = vec![
        "luvus".to_string(),
        "--session".to_string(),
        "old".to_string(),
        "--remote".to_string(),
        "host".to_string(),
        "-p".to_string(),
        "2222".to_string(),
    ];
    assert_eq!(
        switched_args(&raw, "new"),
        ["--session", "new", "--remote", "host", "-p", "2222"]
    );
}

#[test]
fn session_handoff_preserves_subcommand_session_flags() {
    let raw = vec![
        "luvus".to_string(),
        "--session".to_string(),
        "old".to_string(),
        "pane".to_string(),
        "report".to_string(),
        "--session".to_string(),
        "native-rollout".to_string(),
    ];
    assert_eq!(
        switched_args(&raw, "new"),
        [
            "--session",
            "new",
            "pane",
            "report",
            "--session",
            "native-rollout"
        ]
    );
}

#[test]
fn incremental_diff_reconstructs_the_screen() {
    let cell = |s: &str| protocol::CellData {
        symbol: s.into(),
        fg: 0,
        bg: 0,
        mods: 0,
    };
    let f0 = FrameData {
        width: 3,
        height: 1,
        cells: vec![cell("a"), cell("b"), cell("c")],
        hyperlinks: Vec::new(),
        cursor: None,
        cursor_visible: false,
        cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    let f1 = FrameData {
        width: 3,
        height: 1,
        cells: vec![cell("a"), cell("X"), cell("c")],
        hyperlinks: Vec::new(),
        cursor: Some((1, 0)),
        cursor_visible: true,
        cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };

    let mut term = Terminal::new(TestBackend::new(3, 1)).unwrap();
    let mut last_cursor = None;
    // Paint a full frame, then apply a diff that changes only one cell.
    paint(
        &mut term,
        &frame_cells(&f0, true),
        f0.cursor,
        f0.cursor_visible,
        true,
        &mut last_cursor,
    )
    .unwrap();
    let diff = FrameDiff {
        width: 3,
        height: 1,
        runs: protocol::diff_runs(&f0, &f1),
        cursor: f1.cursor,
        cursor_visible: f1.cursor_visible,
        cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    paint(
        &mut term,
        &diff_cells(&diff, true),
        diff.cursor,
        diff.cursor_visible,
        false,
        &mut last_cursor,
    )
    .unwrap();

    // The terminal now shows f1 — the client stays correct without ever
    // re-blitting the whole frame.
    let got = protocol::frame_from_buffer(
        term.backend().buffer(),
        None,
        false,
        protocol::HostCursorStyle::default(),
    );
    assert_eq!(got.cells, f1.cells);
}
