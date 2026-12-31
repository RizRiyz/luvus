#[test]
fn clipboard_receipt_waits_for_busy_input_writer() {
    use super::{ClientMessage, InputRoute};
    use std::io::Write;
    use std::sync::{Arc, Mutex};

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

    let route = InputRoute::default();
    let capture = Capture::default();
    route.replace(Some(Box::new(capture.clone())));
    let generation = route.generation();
    let writer = route.writer.lock().unwrap().active.take().unwrap();
    route.send_if_generation(
        generation,
        ClientMessage::ClipboardSucceeded { receipt: 42 },
    );
    assert!(capture.0.lock().unwrap().is_empty());
    route.finish_write(generation, writer);
    let bytes = capture.0.lock().unwrap().clone();
    assert!(matches!(
        crate::ipc::protocol::read_message(&mut std::io::Cursor::new(bytes)).unwrap(),
        ClientMessage::ClipboardSucceeded { receipt: 42 }
    ));
}

#[test]
fn clipboard_completion_wakes_idle_and_partial_frame_reads() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;
    use std::time::Duration;

    for prefix in [0, 2, 5] {
        let (source, mut server) = UnixStream::pair().unwrap();
        let (completion, wake) = crate::clipboard::Completion::channel().unwrap();
        let mut frame = Vec::new();
        crate::ipc::protocol::write_message(
            &mut frame,
            &super::ServerMessage::Notify("server message".into()),
        )
        .unwrap();
        server.write_all(&frame[..prefix]).unwrap();
        let (notified, received) = mpsc::channel();
        let retained = completion.clone();
        let reader_thread = std::thread::spawn(move || {
            let mut reader = super::CompletionReader {
                source: Box::new(source),
                wake,
                completion,
                notify: move |message: &str| {
                    notified.send(message.to_owned()).unwrap();
                },
            };
            let message =
                crate::ipc::protocol::read_message::<_, super::ServerMessage>(&mut reader).unwrap();
            assert!(
                matches!(message, super::ServerMessage::Notify(text) if text == "server message")
            );
            assert_eq!(reader.read(&mut []).unwrap(), 0);
        });
        retained.publish("clipboard failed");
        let notification = received.recv_timeout(Duration::from_secs(3));
        // Always unblock the reader even when the wakeup assertion fails.
        server.write_all(&frame[prefix..]).unwrap();
        reader_thread.join().unwrap();
        assert_eq!(notification.unwrap(), "clipboard failed");
        retained.publish("stale attachment");
        assert_eq!(retained.take(), None);
    }
}

use super::{
    copy_and_flush, is_handshake_io_error, read_handshake_message, read_welcome_message,
    write_handshake_message,
};
use crate::ipc::protocol::{ClientMessage, PROTOCOL_VERSION};
use std::cell::RefCell;
use std::io::{Cursor, Read, Write};
use std::os::unix::net::UnixStream;
use std::rc::Rc;
use std::thread;

#[test]
fn empty_remote_stream_is_classified_as_a_handshake_failure() {
    let error = match read_handshake_message(&mut Cursor::new(Vec::<u8>::new())) {
        Err(error) => error,
        Ok(_) => panic!("an empty stream must not complete the handshake"),
    };
    assert!(is_handshake_io_error(&error));
    assert_eq!(
        error.to_string(),
        "connection failed before the Luvus handshake: failed to fill whole buffer"
    );
}

#[test]
fn welcome_reader_accepts_frozen_and_v0141_wire_positions() {
    #[derive(serde::Serialize)]
    enum FrozenServerMessage {
        Welcome { version: u32, error: Option<String> },
    }
    #[derive(serde::Serialize)]
    enum V0141ServerMessage {
        ShellSidebars,
        Welcome { version: u32, error: Option<String> },
    }

    let mut frozen = Vec::new();
    crate::ipc::protocol::write_message(
        &mut frozen,
        &FrozenServerMessage::Welcome {
            version: 5,
            error: Some("protocol version mismatch".into()),
        },
    )
    .unwrap();
    assert_eq!(
        read_welcome_message(&mut &frozen[..]).unwrap(),
        (5, Some("protocol version mismatch".into()))
    );

    let mut v0141 = Vec::new();
    crate::ipc::protocol::write_message(
        &mut v0141,
        &V0141ServerMessage::Welcome {
            version: 17,
            error: Some("protocol version mismatch".into()),
        },
    )
    .unwrap();
    assert_eq!(
        read_welcome_message(&mut &v0141[..]).unwrap(),
        (17, Some("protocol version mismatch".into()))
    );

    let _ = V0141ServerMessage::ShellSidebars;
}

#[test]
fn closed_remote_input_is_classified_as_a_handshake_failure() {
    struct ClosedWriter;
    impl Write for ClosedWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "remote command exited",
            ))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let error = write_handshake_message(
        &mut ClosedWriter,
        &ClientMessage::Hello {
            version: PROTOCOL_VERSION,
            cols: 80,
            rows: 24,
        },
    )
    .unwrap_err();
    assert!(is_handshake_io_error(&error));
    assert_eq!(
        error.to_string(),
        "connection failed before the Luvus handshake: remote command exited"
    );
}

#[test]
fn rgb_color_depth_is_consistent_for_full_and_diff_frames() {
    use super::{diff_cells, frame_cells};
    use crate::ipc::protocol::{self, pack, CellData, DiffRun, FrameData, FrameDiff};
    use ratatui::style::Color;

    let (fg, bg) = (Color::Rgb(17, 34, 51), Color::Rgb(68, 85, 102));
    let frame = FrameData {
        width: 1,
        height: 1,
        cells: vec![CellData {
            symbol: "x".into(),
            fg: pack(fg),
            bg: pack(bg),
            mods: 0,
        }],
        hyperlinks: Vec::new(),
        cursor: None,
        cursor_visible: false,
        cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    let diff = FrameDiff {
        width: 1,
        height: 1,
        runs: vec![DiffRun {
            start: 0,
            fg: pack(fg),
            bg: pack(bg),
            mods: 0,
            symbols: vec!["x".into()],
        }],
        cursor: None,
        cursor_visible: false,
        cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    for truecolor in [true, false] {
        let full = frame_cells(&frame, truecolor);
        let changed = diff_cells(&diff, truecolor);
        let expected = if truecolor {
            (fg, bg)
        } else {
            (protocol::to_256(fg), protocol::to_256(bg))
        };
        assert_eq!((full[0].2.fg, full[0].2.bg), expected);
        assert_eq!((changed[0].2.fg, changed[0].2.bg), expected);
    }
}

/// The blit skips wide-char continuation cells (empty symbol) instead of
/// drawing a space into the glyph's right half — the emoji-glitch fix. The
/// real char after the emoji stays at its column.
#[test]
fn blit_skips_wide_char_continuation() {
    use crate::ipc::protocol::{pack, CellData, FrameData};
    use ratatui::style::Color;
    let c = |symbol: &str| CellData {
        symbol: symbol.to_string(),
        fg: pack(Color::Reset),
        bg: pack(Color::Reset),
        mods: 0,
    };
    // Row: [🔴][continuation ""][A][B]
    let frame = FrameData {
        width: 4,
        height: 1,
        cells: vec![c("\u{1F534}"), c(""), c("A"), c("B")],
        hyperlinks: Vec::new(),
        cursor: None,
        cursor_visible: false,
        cursor_style: crate::ipc::protocol::HostCursorStyle::default(),
        graphics: Vec::new(),
    };
    let cells = super::frame_cells(&frame, true);
    let syms: Vec<(u16, String)> = cells
        .iter()
        .map(|(x, _, cell)| (*x, cell.symbol().to_string()))
        .collect();
    // The continuation cell (x=1) is absent; the emoji, A, B keep their x.
    assert!(
        !syms.iter().any(|(x, _)| *x == 1),
        "continuation cell skipped"
    );
    assert!(syms.contains(&(0, "\u{1F534}".to_string())), "emoji at x=0");
    assert!(syms.contains(&(2, "A".to_string())), "A stays at x=2");
    assert!(syms.contains(&(3, "B".to_string())), "B stays at x=3");
}

#[test]
fn streaming_copy_handles_bidirectional_bridge_traffic() {
    // `client_side` simulates the local server socket the bridge connects to;
    // `server_side` is the (fake) server on the other end.
    let (client_side, mut server_side) = UnixStream::pair().unwrap();
    let srv = thread::spawn(move || {
        let mut got = [0u8; 5];
        server_side.read_exact(&mut got).unwrap(); // the forwarded input
        server_side.write_all(b"world").unwrap(); // the reply
        got // drop server_side after → client read EOFs, relay returns
    });

    let mut reader = client_side.try_clone().unwrap();
    let mut output: Vec<u8> = Vec::new();
    let input = thread::spawn(move || {
        copy_and_flush(&mut Cursor::new(b"hello".to_vec()), &mut { client_side }).unwrap();
    });
    copy_and_flush(&mut reader, &mut output).unwrap();
    input.join().unwrap();

    assert_eq!(&srv.join().unwrap(), b"hello", "input forwarded to server");
    assert_eq!(output, b"world", "server reply forwarded to output");
}

#[test]
fn streaming_copy_flushes_each_chunk_and_retries_interrupts() {
    #[derive(Default)]
    struct WriterState {
        pending: Vec<u8>,
        visible: Vec<u8>,
        flushes: usize,
    }

    struct BufferedWriter(Rc<RefCell<WriterState>>);

    impl Write for BufferedWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().pending.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            let mut state = self.0.borrow_mut();
            let pending = std::mem::take(&mut state.pending);
            state.visible.extend_from_slice(&pending);
            state.flushes += 1;
            Ok(())
        }
    }

    struct ControlledReader {
        step: u8,
        writer: Rc<RefCell<WriterState>>,
    }

    impl Read for ControlledReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let chunk = match self.step {
                0 => b"interactive ".as_slice(),
                1 => {
                    let state = self.writer.borrow();
                    assert_eq!(state.visible, b"interactive ");
                    assert_eq!(state.flushes, 1, "first chunk flushed before next read");
                    self.step += 1;
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                2 => b"frame".as_slice(),
                3 => {
                    let state = self.writer.borrow();
                    assert_eq!(state.visible, b"interactive frame");
                    assert_eq!(state.flushes, 2, "second chunk flushed before EOF");
                    self.step += 1;
                    return Ok(0);
                }
                _ => return Ok(0),
            };
            buf[..chunk.len()].copy_from_slice(chunk);
            self.step += 1;
            Ok(chunk.len())
        }
    }

    let state = Rc::new(RefCell::new(WriterState::default()));
    let mut reader = ControlledReader {
        step: 0,
        writer: Rc::clone(&state),
    };
    let mut writer = BufferedWriter(Rc::clone(&state));
    let copied = copy_and_flush(&mut reader, &mut writer).unwrap();

    assert_eq!(copied, 17);
    let state = state.borrow();
    assert_eq!(state.visible, b"interactive frame");
    assert!(state.pending.is_empty());
    assert_eq!(state.flushes, 3, "two chunk flushes plus the EOF flush");
}

/// A real scratch server must negotiate a client-owned terminal palette and
/// return a frame. The byte-transparent bridge is covered separately by
/// `relay_pumps_both_directions`.
/// This remains Unix-only because the surrounding relay tests use
/// `UnixStream`. A filtered copy of the current test executable runs the
/// real server, so this works in a clean target directory without requiring
/// a separate `cargo build` first.
#[test]
fn real_server_accepts_a_terminal_palette() {
    use crate::ipc::protocol::{self, ClientMessage, ServerMessage, PROTOCOL_VERSION};
    use std::process::{Command, Stdio};

    let bin = std::env::current_exe().unwrap();
    let home = std::env::temp_dir().join(format!("luvus-remote-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let config = crate::config::Config {
        theme: "terminal".into(),
        shell: "/bin/sh".into(),
        ..Default::default()
    };
    std::fs::write(
        home.join("config.json"),
        serde_json::to_vec(&config).unwrap(),
    )
    .unwrap();

    // Keep startup diagnostics out of pipes, which can fill and block the
    // child. Only a bounded excerpt is read if startup fails.
    let diagnostics = std::fs::File::create(home.join("startup.log")).unwrap();
    // A real server on a scratch home.
    let server = Command::new(&bin)
        .args([
            "--exact",
            "ipc::client::tests::terminal_palette_server_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("LUVUS_TEST_PALETTE_SERVER", "1")
        .env("LUVUS_HOME", &home)
        // An agent pane inherits the live session's socket. The scratch
        // server and its cleanup must never escape this test home.
        .env_remove("LUVUS_SOCKET_PATH")
        .env_remove("LUVUS_SESSION")
        .env_remove("LUVUS_PANE_ID")
        .env_remove("LUVUS_TASK_ID")
        .stdin(Stdio::null())
        .stdout(diagnostics.try_clone().unwrap())
        .stderr(diagnostics)
        .spawn()
        .unwrap();
    struct ScratchServer {
        child: std::process::Child,
        home: std::path::PathBuf,
    }
    impl Drop for ScratchServer {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }
    let mut server = ScratchServer {
        child: server,
        home: home.clone(),
    };
    let sock = home.join("luvus-client.sock");
    for _ in 0..50 {
        if sock.exists() {
            break;
        }
        if server.child.try_wait().unwrap().is_some() {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(100));
    }
    if !sock.exists() {
        let mut diagnostics = String::new();
        std::io::Read::take(std::fs::File::open(home.join("startup.log")).unwrap(), 8192)
            .read_to_string(&mut diagnostics)
            .unwrap();
        panic!("server never created its client socket: {diagnostics}");
    }

    let conn = crate::ipc::transport::connect(&sock).unwrap();
    assert_eq!(
        conn.set_timeouts(std::time::Duration::from_secs(5))
            .unwrap(),
        crate::ipc::transport::TimeoutMode::Kernel,
        "Unix lifecycle tests require bounded blocking reads and writes"
    );
    let mut writer = conn.clone();
    let mut reader = std::io::BufReader::new(conn);

    // Drive the same handshake used by local and SSH-relayed clients.
    protocol::write_message(
        &mut writer,
        &ClientMessage::Hello {
            version: PROTOCOL_VERSION,
            cols: 80,
            rows: 24,
        },
    )
    .unwrap();
    writer.flush().unwrap();

    // Welcome is backward-decodable, then the server explicitly requests
    // the palette from the terminal displaying this remote client.
    match protocol::read_message::<_, ServerMessage>(&mut reader).unwrap() {
        ServerMessage::Welcome { version, error } => {
            assert_eq!(version, PROTOCOL_VERSION);
            assert!(error.is_none(), "handshake error: {error:?}");
        }
        other => panic!(
            "expected Welcome, got a different message: {:?}",
            std::mem::discriminant(&other)
        ),
    }
    match protocol::read_message::<_, ServerMessage>(&mut reader).unwrap() {
        ServerMessage::Ready {
            probe_terminal: true,
            ..
        } => {}
        _ => panic!("terminal theme should request the client palette"),
    }
    let colors = crate::terminal::theme_probe::TerminalColors {
        fg: [238, 238, 238],
        bg: [20, 20, 20],
        palette: crate::terminal::theme_probe::default_ansi_palette([238, 238, 238], [20, 20, 20]),
        palette_mask: u16::MAX,
    };
    protocol::write_message(&mut writer, &ClientMessage::TerminalColors(Some(colors))).unwrap();
    writer.flush().unwrap();

    let mut got_frame = false;
    for _ in 0..8 {
        match protocol::read_message::<_, ServerMessage>(&mut reader) {
            Ok(ServerMessage::Frame(fr)) => {
                assert!(fr.width > 0 && fr.height > 0, "frame has real dimensions");
                got_frame = true;
                break;
            }
            Ok(_) => continue,
            Err(_) => break,
        }
    }
    assert!(
        got_frame,
        "the server returned a real frame after palette negotiation"
    );

    // `server` kills only the child handle spawned above, even if an
    // assertion panics. It never addresses an inherited production socket.
}

#[test]
fn reconnect_handshake_uses_the_latest_cached_host_colors() {
    let cached = std::sync::Arc::new(std::sync::Mutex::new(super::HostColorCache::default()));
    let route = super::InputRoute {
        colors: std::sync::Arc::clone(&cached),
        ..super::InputRoute::default()
    };
    let latest = crate::terminal::theme_probe::TerminalColors {
        fg: [3, 3, 3],
        bg: [4, 4, 4],
        palette: [[0; 3]; 16],
        palette_mask: 1,
    };
    if let Ok(mut slot) = route.colors.lock() {
        slot.store(Some(latest.clone()));
    }
    assert_eq!(super::handshake_terminal_colors(&cached).1, Some(latest));
}

#[test]
fn handoff_keeps_the_latest_terminal_colors_until_the_writer_returns() {
    #[derive(Clone, Default)]
    struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let colors = |bg: u8| crate::terminal::theme_probe::TerminalColors {
        fg: [9, 9, 9],
        bg: [bg, bg, bg],
        palette: [[0; 3]; 16],
        palette_mask: 0,
    };
    let route = super::InputRoute::default();
    let first = Capture::default();
    route.replace(Some(Box::new(first.clone())));
    assert!(route.publish_terminal_colors(1, Some(colors(1))));
    route.replace(None);
    assert!(route.publish_terminal_colors(2, Some(colors(2))));
    assert!(route.publish_terminal_colors(3, Some(colors(3))));
    assert!(route.publish_terminal_colors(2, Some(colors(2))));
    let second = Capture::default();
    route.replace(Some(Box::new(second.clone())));
    let bytes = second.0.lock().unwrap().clone();
    let mut cursor = std::io::Cursor::new(bytes);
    match super::protocol::read_message::<_, ClientMessage>(&mut cursor).unwrap() {
        ClientMessage::TerminalColors(Some(reported)) => assert_eq!(reported.bg, [3, 3, 3]),
        _ => panic!("expected the newest host colors"),
    }
    assert_eq!(cursor.position(), cursor.get_ref().len() as u64);
}

/// Subprocess entry point for `real_server_accepts_a_terminal_palette`.
/// The ordinary test-suite invocation returns immediately; only the
/// explicitly marked child process enters the blocking server loop.
#[test]
fn terminal_palette_server_helper() {
    if std::env::var_os("LUVUS_TEST_PALETTE_SERVER").is_some() {
        crate::ipc::server::run().expect("scratch server failed");
    }
}
