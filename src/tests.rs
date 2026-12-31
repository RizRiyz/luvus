use super::*;
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use std::path::PathBuf;

#[test]
fn local_fullscreen_clear_repaints_unchanged_cells() {
    let mut terminal = Terminal::new(TestBackend::new(20, 4)).unwrap();
    let draw = |frame: &mut ratatui::Frame| {
        frame.render_widget(ratatui::widgets::Paragraph::new("unchanged"), frame.area());
    };
    terminal.draw(draw).unwrap();
    let expected = terminal.backend().buffer().clone();
    clear_local_fullscreen(&mut terminal).unwrap();
    assert_ne!(terminal.backend().buffer(), &expected);
    terminal.draw(draw).unwrap();
    assert_eq!(terminal.backend().buffer(), &expected);
}

#[test]
fn host_keyboard_protocol_requests_only_crossterm_lossless_flags() {
    let flags = host_keyboard_enhancement_flags();
    assert!(flags.contains(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES));
    assert!(flags.contains(KeyboardEnhancementFlags::REPORT_EVENT_TYPES));
    assert!(!flags.contains(KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS));
    assert!(!flags.contains(KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES));
}

#[test]
fn stale_server_version_fails_before_binary_attach() {
    let error = report_server_version("0.13.4".to_string()).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("running server is v0.13.4"));
    assert!(message.contains("luvus server restart"));
}

#[test]
fn matching_server_version_allows_binary_attach() {
    report_server_version(env!("CARGO_PKG_VERSION").to_string()).unwrap();
}
#[test]
fn nested_interactive_launch_requires_opt_in() {
    let _env = crate::persist::test_env("nested-launch");
    std::env::set_var("LUVUS_ENV", "1");

    let error = ensure_interactive_launch_allowed().unwrap_err();
    assert!(error.to_string().contains("allow_nested"));

    crate::config::save(&crate::config::Config {
        allow_nested: true,
        ..Default::default()
    });
    assert!(ensure_interactive_launch_allowed().is_ok());
}

#[test]
fn restart_all_targets_only_running_sessions_and_puts_selected_last() {
    let info = |name: &str, running: bool| session::SessionInfo {
        name: name.to_string(),
        default: name == session::DEFAULT_SESSION_NAME,
        running,
        socket_path: String::new(),
        session_dir: String::new(),
        endpoint: session::SessionEndpoint {
            transport: "test",
            address: String::new(),
        },
    };
    let targets = restart_all_targets(
        "alpha",
        vec![
            info(session::DEFAULT_SESSION_NAME, true),
            info("alpha", true),
            info("stopped", false),
            info("beta", true),
        ],
    );
    assert_eq!(
        targets
            .iter()
            .map(|target| target.name.as_str())
            .collect::<Vec<_>>(),
        [session::DEFAULT_SESSION_NAME, "beta", "alpha"]
    );
}

#[test]
fn send_server_stop_reports_absent_when_no_sockets() {
    let _env = crate::persist::test_env("stop-absent");
    crate::persist::ensure_session_dir();
    assert!(!send_server_stop().expect("absent server is not an error"));
}

#[test]
fn local_image_paste_uses_a_staged_path_and_falls_back_to_the_key() {
    let key = ratatui::crossterm::event::KeyEvent::new(
        ratatui::crossterm::event::KeyCode::Char('v'),
        ratatui::crossterm::event::KeyModifiers::CONTROL,
    );
    let path = std::path::PathBuf::from("clipboard-images/example.png");
    assert!(matches!(
        app_event_with_image(Event::Key(key), || Some(path.clone())),
        Some(AppEvent::PasteImage(staged)) if staged == path
    ));
    assert!(matches!(
        app_event_with_image(Event::Key(key), || None),
        Some(AppEvent::Key(fallback)) if fallback == key
    ));
}

#[test]
fn send_server_stop_fails_closed_when_a_listener_never_replies() {
    let _env = crate::persist::test_env("stop-mute-accept");
    crate::persist::ensure_session_dir();
    let _listener =
        crate::ipc::transport::bind(&crate::persist::socket_path()).expect("mute API listener");
    let started = Instant::now();
    let result =
        send_server_stop_with_timeouts(Duration::from_millis(40), Duration::from_millis(120));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "mute accept must not hang server stop"
    );
    assert!(
        result.is_err(),
        "fail closed without a stoppable foreign pid: {result:?}"
    );
}

#[test]
fn ensure_server_ready_fails_closed_when_control_ping_never_replies() {
    let _env = crate::persist::test_env("ready-mute-accept");
    crate::persist::ensure_session_dir();
    let client = crate::persist::client_socket_path();
    let api = crate::persist::socket_path();
    let _client_listener = crate::ipc::transport::bind(&client).expect("mute client listener");
    let _api_listener = crate::ipc::transport::bind(&api).expect("mute API listener");
    let started = Instant::now();
    let result = ensure_server_ready_with_timeouts(
        &client,
        Duration::from_millis(40),
        Duration::from_millis(120),
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "mute ping must not hang attach"
    );
    assert!(
        result.is_err(),
        "fail closed rather than attach to a mute loop: {result:?}"
    );
}

#[cfg(unix)]
#[test]
fn startup_wait_rejects_bound_endpoints_without_an_app_response() {
    let _env = crate::persist::test_env("startup-mute-accept");
    crate::persist::ensure_session_dir();
    let client = crate::persist::client_socket_path();
    let api = crate::persist::socket_path();
    let _client_listener = crate::ipc::transport::bind(&client).unwrap();
    let _api_listener = crate::ipc::transport::bind(&api).unwrap();
    let started = Instant::now();
    let result = wait_for_socket_with_timeout(&client, Duration::from_millis(120));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("did not become ready"));
    assert!(
        server_running(&client),
        "readiness timeout must not stop the server"
    );
}

#[test]
fn control_probe_retries_with_a_longer_deadline_before_recovery() {
    let ordinary = Duration::from_millis(25);
    let recovery = Duration::from_millis(150);
    let mut attempts = Vec::new();
    let result = retry_control_probe(ordinary, recovery, |timeout| {
        attempts.push(timeout);
        if attempts.len() == 1 {
            Err(anyhow!("transient timeout"))
        } else {
            Ok("0.13.1".to_string())
        }
    });

    assert_eq!(result.expect("recovery probe succeeds"), "0.13.1");
    assert_eq!(attempts, vec![ordinary, recovery]);
}

#[test]
fn remote_start_if_missing_rejects_non_missing_endpoint_errors() {
    assert!(remote_endpoint_is_missing(&io::Error::from(
        io::ErrorKind::NotFound
    )));
    for kind in [
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::TimedOut,
        io::ErrorKind::ConnectionRefused,
    ] {
        assert!(
            !remote_endpoint_is_missing(&io::Error::from(kind)),
            "{kind:?} must not authorize starting a server"
        );
    }
}

#[test]
fn remote_start_if_missing_replaces_only_a_dead_servers_socket() {
    let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
    assert!(remote_endpoint_is_stale(&refused, None));
    assert!(
        !remote_endpoint_is_stale(&refused, Some(4242)),
        "a live server that refuses a connection is busy, not gone"
    );
    for kind in [io::ErrorKind::PermissionDenied, io::ErrorKind::TimedOut] {
        assert!(!remote_endpoint_is_stale(&io::Error::from(kind), None));
    }
}

#[test]
fn only_exact_json_session_list_uses_discovery_route() {
    let strings = |items: &[&str]| {
        items
            .iter()
            .map(|item| item.to_string())
            .collect::<Vec<_>>()
    };
    assert!(is_backend_discovery_request(&strings(&[
        "luvus", "session", "list", "--json"
    ])));
    assert!(!is_backend_discovery_request(&strings(&[
        "luvus", "session", "list"
    ])));
    assert!(!is_backend_discovery_request(&strings(&[
        "luvus", "session", "list", "--json", "extra"
    ])));
    assert!(is_backend_discovery_request(&strings(&[
        "luvus", "uhp", "schema"
    ])));
}

#[test]
fn concurrent_sound_cache_publication_never_exposes_partial_wav() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join(format!("sound-cache-test-{}-{nonce}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = Arc::new(dir.join("cue.wav"));
    let wav = Arc::new(crate::sound::synth_wav(crate::sound::SoundSignal {
        cue: crate::sound::SoundCue::Blocked,
        style: crate::sound::SoundStyle::Retro,
    }));
    let writers_done = Arc::new(AtomicBool::new(false));

    let reader_path = Arc::clone(&path);
    let reader_wav = Arc::clone(&wav);
    let reader_done = Arc::clone(&writers_done);
    let reader = std::thread::spawn(move || {
        while !reader_done.load(Ordering::Acquire) {
            if let Ok(bytes) = std::fs::read(reader_path.as_ref()) {
                assert_eq!(bytes, *reader_wav, "published WAV is always complete");
            }
            std::thread::yield_now();
        }
    });

    let writers: Vec<_> = (0..8)
        .map(|_| {
            let path = Arc::clone(&path);
            let wav = Arc::clone(&wav);
            std::thread::spawn(move || assert!(publish_sound_cache(&path, &wav)))
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }
    writers_done.store(true, Ordering::Release);
    reader.join().unwrap();

    assert_eq!(std::fs::read(path.as_ref()).unwrap(), *wav);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    std::fs::remove_file(path.as_ref()).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn sound_cache_uses_a_private_application_directory() {
    let dir = sound_cache_dir().expect("private sound cache");
    assert_eq!(dir.parent(), Some(std::env::temp_dir().as_path()));
    assert_ne!(dir, std::env::temp_dir());

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let metadata = std::fs::symlink_metadata(&dir).expect("sound cache metadata");
        assert!(metadata.file_type().is_dir());
        assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
        assert_eq!(metadata.permissions().mode() & 0o077, 0);
    }
}

#[test]
fn sound_cache_rejects_a_non_directory_path() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join(format!("sound-cache-file-{}-{nonce}", std::process::id()));
    std::fs::write(&path, b"not a directory").unwrap();
    assert!(!ensure_private_sound_cache_dir(&path));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn named_session_is_visible_in_the_terminal_title() {
    let _env = crate::persist::test_env("named-session-title");
    std::env::set_var(crate::session::SESSION_ENV_VAR, "docs");
    assert_eq!(window_title(), "luvus · docs");
}

#[test]
fn remote_bridge_preserves_the_selected_named_session() {
    let _env = crate::persist::test_env("named-session-remote");
    let raw = [
        "luvus",
        "--session",
        "api",
        "--remote",
        "devbox",
        "-p",
        "2222",
    ]
    .map(String::from);
    let args = crate::session::configure_from_args(&raw).unwrap();
    let command = remote_ssh_command(&args).unwrap();
    let actual: Vec<String> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        actual,
        [
            "-T",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-p",
            "2222",
            "devbox",
            "luvus",
            "--session",
            "api",
            "remote-client-bridge",
        ]
    );
}

#[test]
fn remote_bridge_fallback_checks_standard_user_installations() {
    let _env = crate::persist::test_env("named-session-remote-fallback");
    let raw = [
        "luvus",
        "--session",
        "api",
        "--remote",
        "devbox",
        "-p",
        "2222",
    ]
    .map(String::from);
    let args = crate::session::configure_from_args(&raw).unwrap();
    let command = remote_fallback_ssh_command(&args).unwrap();
    let actual: Vec<String> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        &actual[..7],
        [
            "-T",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-p",
            "2222",
        ]
    );
    assert_eq!(actual[7], "devbox");
    let line = &actual[8];
    assert!(line.starts_with("sh -c "), "{line}");
    assert!(line.contains("\"$HOME/.local/bin/luvus\""));
    assert!(line.contains("\"$HOME/.cargo/bin/luvus\""));
    assert!(line.contains("\"$HOME/.nix-profile/bin/luvus\""));
    assert!(line.contains("/usr/local/bin/luvus"));
    assert!(line.contains("/opt/homebrew/bin/luvus"));
    assert!(line.contains("/home/linuxbrew/.linuxbrew/bin/luvus"));
    assert!(line.contains("exit 127"));
    assert!(
        line.ends_with("' '--session' 'api' 'remote-client-bridge'"),
        "{line}"
    );
}

/// The fallback reaches the remote login shell as one command line. It must
/// exec the installed binary with the bridge arguments under a POSIX login
/// shell and under Nushell, which rejects POSIX loops.
#[cfg(unix)]
#[test]
fn remote_bridge_fallback_runs_under_posix_and_nushell_login_shells() {
    let _env = crate::persist::test_env("remote-fallback-shells");
    let home = crate::persist::config_dir().join("home");
    let bin = home.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake = bin.join("luvus");
    std::fs::write(&fake, "#!/bin/sh\nprintf '%s|' \"$@\"\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    // `...` is a valid session name that Nushell would expand if bare.
    let line = machine::command::posix_script(
        REMOTE_FALLBACK_SCRIPT,
        &["--session", "...", "remote-client-bridge"],
    )
    .unwrap();
    for shell in ["sh", "nu"] {
        let mut command = Command::new(shell);
        if shell == "nu" {
            command.arg("--no-config-file");
        }
        let output = match command.arg("-c").arg(&line).env("HOME", &home).output() {
            Ok(output) => output,
            // Nushell is optional on CI hosts; POSIX `sh` is not.
            Err(error) if shell == "nu" && error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => panic!("{shell}: {error}"),
        };
        assert!(
            output.status.success(),
            "{shell}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "--session|...|remote-client-bridge|",
            "{shell}"
        );
    }
}

/// Manual benchmark of the server render hot path (full UI render + in-place
/// `diff_buffer`) — the per-frame cost during typing. Run with:
///   cargo test --release --features dev-tools bench_render_hotpath -- --nocapture
#[cfg(feature = "dev-tools")]
#[test]
fn bench_render_hotpath() {
    use crate::ipc::protocol::{diff_buffer, frame_from_buffer};
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let (w, h) = (120u16, 40u16);
    let mut app = App::new(w, h, tx).unwrap();
    let focus = app.layout().focus;
    // Fill the focused pane with a screenful of text.
    if let Some(p) = app.panes.get(&focus) {
        if let Ok(mut e) = p.engine.lock() {
            for _ in 0..h {
                e.advance(b"the quick brown fox jumps over the lazy dog 0123 abcdefghijklmnop\r\n");
            }
        }
    }
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| ui::render(f, &mut app)).unwrap();
    let mut last = frame_from_buffer(
        term.backend().buffer(),
        None,
        false,
        crate::ipc::protocol::HostCursorStyle::default(),
    );

    let bench = |label: &str,
                 app: &mut App,
                 term: &mut Terminal<TestBackend>,
                 last: &mut crate::ipc::protocol::FrameData,
                 feed: &[u8]| {
        let n = 2000u32;
        let t0 = std::time::Instant::now();
        let mut total_changed = 0usize;
        for _ in 0..n {
            if let Some(p) = app.panes.get(&focus) {
                if let Ok(mut e) = p.engine.lock() {
                    e.advance(feed);
                }
            }
            term.draw(|f| ui::render(f, app)).unwrap();
            let runs = diff_buffer(last, term.backend().buffer());
            total_changed += runs.iter().map(|r| r.symbols.len()).sum::<usize>();
        }
        let dt = t0.elapsed();
        println!(
            "{label:>10} @ {w}x{h}: {:>10?}/frame  (~{} changed cells/frame)",
            dt / n,
            total_changed as u32 / n,
        );
    };
    println!();
    bench("typing", &mut app, &mut term, &mut last, b"x");
    bench(
        "scrolling",
        &mut app,
        &mut term,
        &mut last,
        b"the quick brown fox jumps over the lazy dog 0123 abcdefghij\r\n",
    );

    // Luvus Bar feature cost: ten bounded widgets exercise both regions,
    // compact selection, and overflow without adding IO to the draw path.
    for index in 0..10 {
        let region = if index % 2 == 0 {
            crate::bar::BarRegion::TopRight
        } else {
            crate::bar::BarRegion::BottomRight
        };
        let widget = crate::bar::BarWidget::new(
            crate::bar::BarWidgetKey::new("bench", format!("job-{index}")),
            region,
            vec![crate::bar::BarSegment::text(
                format!("job {index} ready"),
                crate::bar::BarTone::Success,
            )],
            vec![crate::bar::BarSegment::text(
                format!("j{index}"),
                crate::bar::BarTone::Success,
            )],
            index as u8,
        )
        .unwrap();
        app.bar.push_widget(widget).unwrap();
    }
    bench("10 widgets", &mut app, &mut term, &mut last, b"x");

    // Exercise the update path separately so render cost and update cost
    // remain distinguishable in manual performance runs.
    let updates = 2_000u32;
    let started = std::time::Instant::now();
    for index in 0..updates {
        let widget = crate::bar::BarWidget::new(
            crate::bar::BarWidgetKey::new("bench", "live"),
            crate::bar::BarRegion::BottomRight,
            vec![crate::bar::BarSegment::text(
                format!("build {}", index % 100),
                crate::bar::BarTone::Accent,
            )],
            Vec::new(),
            50,
        )
        .unwrap();
        app.bar.push_widget(widget).unwrap();
        term.draw(|frame| ui::render(frame, &mut app)).unwrap();
    }
    println!(
        "bar update @ {w}x{h}: {:>10?}/update+frame",
        started.elapsed() / updates
    );

    // Breakdown of one frame (where the ~126µs goes).
    let n = 5000u32;
    // (a) the pane grid-walk alone (alacritty display_iter → RenderCell).
    let t = std::time::Instant::now();
    for _ in 0..n {
        if let Some(p) = app.panes.get(&focus) {
            if let Ok(e) = p.engine.lock() {
                e.for_each_cell(&mut |_, _, _, _| {});
            }
        }
    }
    let grid_walk = t.elapsed() / n;
    // (b) ratatui Terminal::draw with an EMPTY render (its reset+diff+flush overhead).
    let t = std::time::Instant::now();
    for _ in 0..n {
        term.draw(|_f| {}).unwrap();
    }
    let ratatui_overhead = t.elapsed() / n;
    // (c) the full draw (overhead + the real ui::render).
    let t = std::time::Instant::now();
    for _ in 0..n {
        term.draw(|f| ui::render(f, &mut app)).unwrap();
    }
    let full_draw = t.elapsed() / n;
    // (d) diff_buffer alone.
    let t = std::time::Instant::now();
    for _ in 0..n {
        let _ = diff_buffer(&mut last, term.backend().buffer());
    }
    let diff = t.elapsed() / n;
    // (e) the actual server frame now: render straight into an owned buffer +
    // diff, with NO ratatui Terminal in the loop.
    let area = ratatui::layout::Rect::new(0, 0, w, h);
    let mut owned = ratatui::buffer::Buffer::empty(area);
    let t = std::time::Instant::now();
    for _ in 0..n {
        owned.reset();
        {
            let mut tg = crate::ui::RenderTarget::new(&mut owned, area);
            ui::render_into(&mut tg, &mut app);
        }
        let _ = diff_buffer(&mut last, &owned);
    }
    let server_frame = t.elapsed() / n;
    println!("  breakdown:");
    println!("    pane grid-walk:    {grid_walk:>10?}");
    println!("    ratatui overhead:  {ratatui_overhead:>10?}  (reset+diff+flush — now dropped)");
    println!(
        "    OLD full frame:    {:>10?}  (terminal.draw + diff_buffer)",
        full_draw + diff
    );
    println!("    NEW server frame:  {server_frame:>10?}  (render_into owned buf + diff_buffer)");
    // (f) the CLIENT's per-frame cost: re-blit the whole frame via terminal.draw.
    let frame = frame_from_buffer(
        &owned,
        None,
        false,
        crate::ipc::protocol::HostCursorStyle::default(),
    );
    let mut cterm = Terminal::new(TestBackend::new(w, h)).unwrap();
    let t = std::time::Instant::now();
    for _ in 0..n {
        cterm
            .draw(|f| {
                let b = f.buffer_mut();
                for (i, cell) in frame.cells.iter().enumerate() {
                    let (x, y) = ((i as u16) % w, (i as u16) / w);
                    let tgt = &mut b[(x, y)];
                    tgt.set_symbol(if cell.symbol.is_empty() {
                        " "
                    } else {
                        &cell.symbol
                    });
                    tgt.set_fg(crate::ipc::protocol::unpack(cell.fg));
                    tgt.set_bg(crate::ipc::protocol::unpack(cell.bg));
                    tgt.modifier = crate::ipc::protocol::unpack_mods(cell.mods);
                }
            })
            .unwrap();
    }
    let client_blit = t.elapsed() / n;
    println!("    CLIENT old re-blit:{client_blit:>10?}  (terminal.draw full frame — REMOVED; client now writes only changed cells)");
    println!();
}

/// Focused docs/100 check: compare forced desktop/mobile frames at the same
/// viewport and measure the full-screen navigator separately. It intentionally
/// performs no IO and creates no background task.
#[cfg(feature = "dev-tools")]
#[test]
fn bench_mobile_render_hotpath() {
    use ratatui::{backend::TestBackend, Terminal};

    let render = |label: &str, app: &mut App| {
        let mut terminal = Terminal::new(TestBackend::new(64, 35)).unwrap();
        terminal.draw(|frame| ui::render(frame, app)).unwrap();
        let frames = 5_000u32;
        let started = Instant::now();
        for _ in 0..frames {
            terminal.draw(|frame| ui::render(frame, app)).unwrap();
        }
        let elapsed = started.elapsed();
        println!("{label:>18}: {:>10?}/frame", elapsed / frames);
        elapsed / frames
    };

    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut desktop = App::new(64, 35, tx.clone()).unwrap();
    desktop.config.layout.mobile_width = 0;
    let desktop_frame = render("desktop 64x35", &mut desktop);

    let mut mobile = App::new(64, 35, tx).unwrap();
    let mobile_frame = render("mobile closed", &mut mobile);
    mobile.open_switcher();
    let navigator_frame = render("mobile navigator", &mut mobile);

    println!(
        "mobile/desktop: {:.3}x, navigator/desktop: {:.3}x",
        mobile_frame.as_secs_f64() / desktop_frame.as_secs_f64(),
        navigator_frame.as_secs_f64() / desktop_frame.as_secs_f64(),
    );
}

#[test]
fn base64_matches_known_vectors() {
    // RFC 4648 test vectors — the OSC 52 clipboard payload must encode right.
    assert_eq!(base64_encode(b""), "");
    assert_eq!(base64_encode(b"f"), "Zg==");
    assert_eq!(base64_encode(b"fo"), "Zm8=");
    assert_eq!(base64_encode(b"foo"), "Zm9v");
    assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    assert_eq!(base64_encode("héllo".as_bytes()), "aMOpbGxv");
}

/// Render one frame of the full UI to an off-screen buffer and assert the
/// chrome is present. Exercises App::new (real PTY spawn), the VtEngine, and
/// every draw path — catches panics and layout regressions without a tty.
#[test]
fn renders_chrome() {
    // Default config keeps the runtime-status bar (`tab n/m`); a user's
    // `bars.off` must not make this integration test depend on $LUVUS_HOME.
    let _env = crate::persist::test_env("renders-chrome");
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(80, 24, tx).expect("spawn pane");
    // Give the shell a moment to emit its prompt into the grid.
    thread::sleep(Duration::from_millis(150));

    let backend = TestBackend::new(110, 32);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| ui::render(f, &mut app)).unwrap();

    let buf = terminal.backend().buffer();
    let mut text = String::new();
    for cell in buf.content() {
        text.push_str(cell.symbol());
    }

    assert!(
        text.contains(&crate::session::display_name()),
        "active session name missing"
    );
    assert!(text.contains("WORKSPACES"), "workspaces header missing");
    assert!(text.contains("AGENTS"), "agents header missing");
    assert!(text.contains("tab"), "tab status missing");
    assert!(text.contains("NORMAL"), "status mode missing");
}

/// Naming a pane (via `pane name` / `agent name`) uses the same visible title
/// identity in a lone-pane header as it does on a split-pane border.
#[test]
fn naming_a_pane_renames_its_title() {
    let _env = crate::persist::test_env("named-lone-pane-title");
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(80, 24, tx).expect("spawn pane");
    thread::sleep(Duration::from_millis(120));
    let pane = app.layout().focus;
    app.agent_names.insert("apisvc".into(), pane);
    app.config.layout.show_titles = true;
    app.config.layout.pane_title_path = false;

    let mut terminal = Terminal::new(TestBackend::new(110, 32)).unwrap();
    terminal.draw(|f| ui::render(f, &mut app)).unwrap();
    let text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        text.contains("apisvc"),
        "a named lone pane's title should show its name"
    );
}

/// The shared path setting applies to the same named title in lone and split
/// layouts; off (default) leaves only the pane identity.
#[test]
fn pane_title_path_setting_appends_the_path() {
    let _env = crate::persist::test_env("pane-title-path");
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(80, 24, tx).expect("spawn pane");
    thread::sleep(Duration::from_millis(120));
    let pane = app.layout().focus;
    app.panes.get_mut(&pane).unwrap().cwd = PathBuf::from("shared-title-cwd-probe");
    app.agent_names.insert("svcx".into(), pane);
    app.config.layout.show_titles = true;

    let render = |app: &mut App| -> String {
        let mut term = Terminal::new(TestBackend::new(110, 32)).unwrap();
        term.draw(|f| ui::render(f, app)).unwrap();
        term.backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    };

    // Keep the rendering assertion independent of config written by other
    // tests. The default itself belongs to Config's unit contract.
    app.config.layout.pane_title_path = false;
    let off = render(&mut app);
    assert!(off.contains("svcx"), "named pane shows its name");
    assert!(
        !off.contains("svcx · shared-title-cwd-probe"),
        "default title is the name alone, without the path"
    );

    // Setting on: the path follows the name in the lone-pane header.
    app.config.layout.pane_title_path = true;
    let on = render(&mut app);
    assert!(
        on.contains("svcx · shared-title-cwd-probe"),
        "with pane_title_path on, the title appends the path after the name"
    );

    // Splitting changes only the title's container, not its resolved text.
    app.dispatch("pane.split", &serde_json::Value::Object(Default::default()))
        .unwrap();
    let split = render(&mut app);
    assert!(
        split.contains("svcx · shared-title-cwd-probe"),
        "split panes use the same title resolver"
    );
}

/// An unnamed pane remains identifiable, while disabling pane titles also
/// reclaims the lone header row for terminal content.
#[test]
fn unnamed_lone_pane_title_uses_id_and_honors_visibility() {
    let _env = crate::persist::test_env("unnamed-lone-pane-title");
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(80, 24, tx).expect("spawn pane");
    thread::sleep(Duration::from_millis(120));
    let pane = app.layout().focus;
    let fallback = format!("p{}", pane.0);
    app.config.layout.pane_title_path = false;

    let render = |app: &mut App| -> String {
        let mut term = Terminal::new(TestBackend::new(110, 32)).unwrap();
        term.draw(|f| ui::render(f, app)).unwrap();
        term.backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    };

    app.config.layout.show_titles = true;
    let shown = render(&mut app);
    let shown_height = app
        .pane_content_rects
        .iter()
        .find_map(|(id, rect)| (*id == pane).then_some(rect.height))
        .expect("focused pane content geometry");
    assert!(
        shown.contains(&fallback),
        "unnamed pane shows its stable ID"
    );

    app.config.layout.show_titles = false;
    let hidden = render(&mut app);
    let hidden_height = app
        .pane_content_rects
        .iter()
        .find_map(|(id, rect)| (*id == pane).then_some(rect.height))
        .expect("focused pane content geometry");
    assert!(!hidden.contains(&fallback), "hidden title is not rendered");
    assert_eq!(
        hidden_height,
        shown_height + 1,
        "hiding a lone title returns its row to terminal content"
    );
}

/// Clicking the bottom-right version number opens the changelog modal, which shows
/// the embedded release notes; esc closes it.
#[test]
fn clicking_version_opens_the_changelog() {
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    let _env = crate::persist::test_env("changelog-click");
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(80, 24, tx).expect("spawn pane");
    thread::sleep(Duration::from_millis(100));

    let (w, h) = (110u16, 34u16);
    let render = |app: &mut App| -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| ui::render(f, app)).unwrap();
        term.backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    };

    // The version number is a click target in the bottom status line.
    render(&mut app);
    let vr = app.version_rect.expect("version number is clickable");
    assert_eq!(vr.y, h - 1, "version belongs to the bottom status line");
    assert_eq!(vr.right() + 1, w, "version keeps one right padding cell");
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: vr.x + 1,
        row: vr.y,
        modifiers: KeyModifiers::NONE,
    }));
    assert!(
        app.changelog_open,
        "clicking the version opened the changelog"
    );

    let text = render(&mut app);
    assert!(text.contains("Changelog"), "modal title shows");
    // The newest release's version header is always the first note rendered,
    // whatever sections it has (a patch release may carry only "Fixed").
    let newest = crate::changelog::CHANGELOG[0].0;
    assert!(
        text.contains(newest),
        "release notes render (newest header {newest})"
    );

    // esc closes it.
    app.handle_event(AppEvent::Key(KeyEvent::new(
        KeyCode::Esc,
        KeyModifiers::NONE,
    )));
    assert!(!app.changelog_open, "esc closed the changelog");
}

/// The bottom-left status button shows/hides the sidebar; hiding it also
/// clears the sidebar's stale click geometry so the old Menu spot can't fire.
#[test]
fn sidebar_toggle_button_shows_and_hides() {
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    // Isolate config so a concurrent config-writing test can't change the
    // sidebar layout under us via the shared `LUVUS_HOME` env var.
    let _env = crate::persist::test_env("toggle");
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(80, 24, tx).expect("spawn pane");
    thread::sleep(Duration::from_millis(100));

    let (w, h) = (110u16, 32u16);
    let render = |app: &mut App| -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| ui::render(f, app)).unwrap();
        let buf = term.backend().buffer().clone();
        buf.content().iter().map(|c| c.symbol()).collect()
    };
    let click = |app: &mut App, c: u16, r: u16| {
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: c,
            row: r,
            modifiers: KeyModifiers::NONE,
        }));
    };

    // Starts visible: header shows, and the `«` chevron (top-left of the
    // sidebar, on the tab-bar row) is the collapse toggle.
    let text = render(&mut app);
    assert!(text.contains("WORKSPACES"), "sidebar should start visible");
    assert!(text.contains('«'), "brand collapse chevron shows");
    let btn = app.sidebar_toggle_rect.expect("toggle placed");
    assert_eq!(
        btn.y, 0,
        "toggle sits on the top row, aligned with the tab bar"
    );
    assert!(btn.x < 4, "toggle near the top-left");
    assert!(app.settings_icon_rect.is_some(), "menu present while shown");

    // Click the chevron → sidebar hides and its stale click geometry clears.
    click(&mut app, btn.x, btn.y);
    assert!(!app.sidebars.left.visible, "click hides the sidebar");
    let text = render(&mut app);
    assert!(!text.contains("WORKSPACES"), "sidebar hidden after toggle");
    assert!(
        text.contains('»'),
        "reopen expand chevron shows when hidden"
    );
    assert!(app.settings_icon_rect.is_none(), "stale menu rect cleared");
    assert!(
        app.agents_filter_rects.is_empty(),
        "stale filter rects cleared"
    );

    // A reopen `»` now sits at the tab-bar's top-left corner.
    let btn = app
        .sidebar_toggle_rect
        .expect("reopen toggle placed while hidden");
    assert_eq!(
        (btn.x, btn.y),
        (0, 0),
        "reopen toggle at the top-left corner"
    );
    click(&mut app, btn.x, btn.y);
    assert!(app.sidebars.left.visible, "click shows the sidebar again");
    assert!(render(&mut app).contains("WORKSPACES"), "sidebar restored");
}

/// The ⏎-commit / esc-cancel footer of the text-input modals is clickable,
/// driving the same commit/cancel path as the keyboard.
#[test]
fn modal_footer_buttons_are_clickable() {
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::layout::Rect;
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(80, 24, tx).expect("spawn pane");
    thread::sleep(Duration::from_millis(100));

    let render = |app: &mut App| {
        let mut t = Terminal::new(TestBackend::new(100, 32)).unwrap();
        t.draw(|f| ui::render(f, app)).unwrap();
    };
    let click = |app: &mut App, r: Rect| {
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x + 1,
            row: r.y,
            modifiers: KeyModifiers::NONE,
        }));
    };
    let typ = |app: &mut App, s: &str| {
        for c in s.chars() {
            app.handle_event(AppEvent::Key(KeyEvent::new(
                KeyCode::Char(c),
                KeyModifiers::NONE,
            )));
        }
    };
    let clear = |app: &mut App, n: usize| {
        for _ in 0..n {
            app.handle_event(AppEvent::Key(KeyEvent::new(
                KeyCode::Backspace,
                KeyModifiers::NONE,
            )));
        }
    };

    // Rename: type, then click the ⏎ commit button → label changes.
    app.open_ws_rename(0);
    render(&mut app);
    let n = app.workspaces[0].name.chars().count();
    clear(&mut app, n);
    typ(&mut app, "clicked");
    render(&mut app);
    let commit = app.modal_commit_rect.expect("commit button placed");
    click(&mut app, commit);
    assert!(app.ws_rename.is_none(), "clicking ⏎ commits + closes");
    assert_eq!(
        app.workspaces[0].name, "clicked",
        "commit applied via click"
    );

    // Rename again, then click esc cancel → the edit is discarded.
    app.open_ws_rename(0);
    render(&mut app);
    typ(&mut app, "XXX");
    render(&mut app);
    let cancel = app.modal_cancel_rect.expect("cancel button placed");
    click(&mut app, cancel);
    assert!(app.ws_rename.is_none(), "clicking esc cancels + closes");
    assert_eq!(
        app.workspaces[0].name, "clicked",
        "cancel discards the edit"
    );

    // The worktree prompt's cancel button also closes it (no worktree made).
    app.worktree_prompt = Some("feature".into());
    render(&mut app);
    let cancel = app.modal_cancel_rect.expect("worktree cancel placed");
    click(&mut app, cancel);
    assert!(
        app.worktree_prompt.is_none(),
        "worktree prompt cancels via click"
    );
}

/// Right-clicking a WORKSPACES row opens a context menu; picking Rename edits
/// the label (not the folder), and picking Close removes the workspace.
#[test]
fn workspace_context_menu_rename_and_close() {
    use crate::app::WsMenuItem;
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(80, 24, tx).expect("spawn pane");
    thread::sleep(Duration::from_millis(100));
    // A second workspace so closing one doesn't quit the app.
    app.create_workspace_at(std::env::temp_dir());

    let render = |app: &mut App| {
        let mut term = Terminal::new(TestBackend::new(110, 32)).unwrap();
        term.draw(|f| ui::render(f, app)).unwrap();
    };
    let mouse = |app: &mut App, btn, c: u16, r: u16| {
        app.handle_event(AppEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(btn),
            column: c,
            row: r,
            modifiers: KeyModifiers::NONE,
        }));
    };
    let key = |app: &mut App, code| {
        app.handle_event(AppEvent::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    };
    let ws_row = |app: &App| {
        app.ws_rects
            .iter()
            .find(|(i, _)| *i == 0)
            .map(|(_, r)| *r)
            .expect("workspace row rect")
    };
    let item_rect = |app: &App, want: WsMenuItem| {
        app.ws_menu
            .as_ref()
            .expect("menu open")
            .items
            .iter()
            .find(|(it, _)| *it == want)
            .map(|(_, r)| *r)
            .expect("menu item")
    };

    // Right-click the first workspace → its context menu opens.
    app.workspaces[0].branch = Some("feature/demo".into());
    render(&mut app);
    let row = ws_row(&app);
    mouse(&mut app, MouseButton::Right, row.x + 1, row.y);
    assert!(app.ws_menu.is_some(), "right-click opens the menu");
    render(&mut app); // populates item rects

    // The copy rows live one level down. Hovering the Quick Actions row opens
    // its submenu, which lists Copy Path then Copy Branch.
    let parent = item_rect(&app, WsMenuItem::QuickActions);
    app.hover = Some((parent.x + 1, parent.y));
    render(&mut app);
    let quick: Vec<WsMenuItem> = app
        .ws_menu
        .as_ref()
        .expect("menu open")
        .quick_rects
        .iter()
        .map(|(item, _)| *item)
        .collect();
    assert_eq!(
        quick,
        vec![WsMenuItem::CopyPath, WsMenuItem::CopyBranch],
        "Quick Actions lists Copy Path then Copy Branch"
    );
    app.hover = None;

    // Pick Rename → the modal opens pre-filled with the current label.
    let rn = item_rect(&app, WsMenuItem::Rename);
    mouse(&mut app, MouseButton::Left, rn.x + 1, rn.y);
    assert!(app.ws_menu.is_none(), "menu closes after a pick");
    let name0 = app.workspaces[0].name.clone();
    let cwd0 = app.workspaces[0].cwd.clone();
    assert_eq!(
        app.ws_rename.as_ref().expect("rename modal").buffer,
        name0,
        "prefilled with the name"
    );
    for _ in 0..name0.chars().count() {
        key(&mut app, KeyCode::Backspace);
    }
    for ch in "renamed".chars() {
        key(&mut app, KeyCode::Char(ch));
    }
    key(&mut app, KeyCode::Enter);
    assert!(app.ws_rename.is_none(), "Enter commits + closes");
    assert_eq!(app.workspaces[0].name, "renamed", "label updated");
    assert_eq!(app.workspaces[0].cwd, cwd0, "folder path untouched");

    // Right-click again → Close removes the workspace (without quitting).
    let n = app.workspaces.len();
    render(&mut app);
    let row = ws_row(&app);
    mouse(&mut app, MouseButton::Right, row.x + 1, row.y);
    render(&mut app);
    let cl = item_rect(&app, WsMenuItem::Close);
    mouse(&mut app, MouseButton::Left, cl.x + 1, cl.y);
    assert_eq!(app.workspaces.len(), n - 1, "Close removes the workspace");
    assert!(!app.should_quit, "a workspace remains");
}

/// An absurdly small terminal renders the "enlarge" notice instead of
/// degraded chrome — and no size, however tiny, panics a draw path.
#[test]
fn tiny_terminal_shows_guard_not_garbage() {
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(80, 24, tx).expect("spawn pane");
    app.automation_rects
        .push(("stale".into(), ratatui::layout::Rect::new(1, 1, 5, 2)));

    for (w, h) in [(1, 1), (5, 2), (23, 5), (20, 4)] {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| ui::render(f, &mut app)).unwrap(); // must not panic
        assert!(
            app.automation_rects.is_empty(),
            "tiny frames must clear stale automation hit geometry"
        );
    }

    // At a small-but-writable size the guard message is visible.
    let backend = TestBackend::new(20, 4);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| ui::render(f, &mut app)).unwrap();
    let text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        text.contains("enlarge"),
        "tiny-terminal guard message missing: {text:?}"
    );
}

/// Remote from a phone SSH app (docs/18): the client renders luvus over the
/// ssh PTY at whatever the phone terminal reports. Validate the viewport range
/// a phone presents — portrait/narrow and landscape — renders without panic or
/// garbage, dropping the sidebar when the content would fall below its minimum.
#[test]
fn renders_across_phone_viewports() {
    use ratatui::{backend::TestBackend, Terminal};
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(80, 24, tx).expect("spawn pane");

    let full_row = |term: &Terminal<TestBackend>, r: u16| -> String {
        let buf = term.backend().buffer();
        (0..buf.area.width)
            .map(|c| buf.cell((c, r)).map(|x| x.symbol()).unwrap_or(" "))
            .collect()
    };

    // Common phone SSH sizes: landscape ~90x24, portrait ~40x60, cramped ~34x50.
    for (w, h) in [(90u16, 24u16), (40, 60), (34, 50), (50, 40)] {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| ui::render(f, &mut app)).unwrap(); // must never panic
                                                         // Not the too-small guard at these sizes: real chrome renders.
        let all: String = (0..h).map(|r| full_row(&term, r)).collect();
        assert!(
            !all.contains("enlarge terminal"),
            "{w}x{h} is usable, not the guard"
        );
    }

    // A genuinely tiny phone-keyboard-open viewport shows the guard, not garbage.
    // Seed AGENTS overflow geometry first: the early return must not leave an
    // invisible jump target clickable over the friendly message.
    let junk = ratatui::layout::Rect::new(0, 0, 20, 4);
    app.agents_elsewhere_rect = Some((app.layout().focus, junk));
    let mut term = Terminal::new(TestBackend::new(20, 4)).unwrap();
    term.draw(|f| ui::render(f, &mut app)).unwrap();
    let all: String = (0..4).map(|r| full_row(&term, r)).collect();
    assert!(
        all.contains("enlarge terminal"),
        "a tiny viewport gets the friendly guard"
    );
    assert!(app.agents_elsewhere_rect.is_none());
}

/// The orchestration board tab (docs/22, ORCH-7) renders its header, a task
/// row, and the leases section into the off-screen buffer without panicking.
#[test]
fn renders_orch_board() {
    // Isolate $LUVUS_HOME: orch mutations call `orch.save()`, so without this
    // parallel orch tests race on a shared `orch.json`.
    let _env = crate::persist::test_env("renders-orch-board");
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(80, 24, tx).expect("spawn pane");
    app.orch
        .add_task(
            "Wire the auth module".into(),
            vec!["src/auth/**".into()],
            vec![],
            None,
        )
        .unwrap();
    app.orch.claim("t1", 1).unwrap();
    app.orch
        .acquire_lease(1, "t1".into(), vec!["src/auth/**".into()])
        .unwrap();
    app.open_orch_board();
    assert!(app.active_is_orch(), "board tab is active");

    let backend = TestBackend::new(110, 32);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| ui::render(f, &mut app)).unwrap();

    let buf = terminal.backend().buffer();
    let mut text = String::new();
    for cell in buf.content() {
        text.push_str(cell.symbol());
    }
    assert!(text.contains("ORCHESTRATION"), "board header missing");
    assert!(text.contains("STATUS"), "task table header missing");
    assert!(text.contains("▌"), "selected task marker missing");
    assert!(text.contains("Wire the auth module"), "task title missing");
    assert!(text.contains("claimed"), "task status missing");
    assert!(text.contains("LEASES"), "leases section missing");
    assert!(text.contains("◇ orch"), "board tab label missing");
}

/// The board's UX layer renders: a Running worker row without duplicating
/// live agent state, the start-worker picker, and the task detail overlay.
#[test]
fn renders_board_worker_binding_picker_and_detail() {
    let _env = crate::persist::test_env("renders-board-live");
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(80, 24, tx).expect("spawn pane");
    let pane = *app.panes.keys().next().unwrap();
    app.orch
        .add_task(
            "Auth worker".into(),
            vec!["src/auth/**".into()],
            vec![],
            None,
        )
        .unwrap();
    app.orch.claim("t1", pane.0).unwrap();
    app.orch
        .set_status("t1", crate::orch::TaskStatus::Running)
        .unwrap();
    app.orch
        .bind_worktree("t1", Some("/tmp/wt".into()), Some("luvus/t1".into()));
    // Live agent state belongs to the agent surfaces, not the task's Pane
    // column. Seed it here to prove the board does not duplicate it.
    if let Some(st) = app.status.get_mut(&pane) {
        st.agent = "claude".into();
        st.state = crate::ui::theme::State::Working;
    }
    app.open_orch_board();

    let render_lines = |app: &mut App| {
        let mut terminal = Terminal::new(TestBackend::new(110, 32)).unwrap();
        terminal.draw(|f| ui::render(f, app)).unwrap();
        let buf = terminal.backend().buffer().clone();
        buf.content()
            .chunks(110)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
    };

    let lines = render_lines(&mut app);
    let worker_row = lines
        .iter()
        .find(|line| line.contains("luvus/t1"))
        .expect("worker branch shown");
    assert!(
        worker_row.contains("running"),
        "started worker shows running"
    );
    assert!(
        !worker_row.contains("working"),
        "live agent state stays out of Pane"
    );
    assert!(
        !worker_row.contains("claude"),
        "agent name stays out of Pane"
    );

    // The start-worker picker draws over the board.
    app.orch_start = Some(crate::app::OrchStart {
        task: "t1".into(),
        cursor: 0,
        step: crate::app::OrchStartStep::Agent,
        mode: crate::orch::TaskWorkerMode::Worktree,
        shared_workers: 0,
    });
    let text = render_lines(&mut app).join("\n");
    assert!(text.contains("claude"), "picker lists agents");
    app.orch_start = None;

    // The detail overlay shows the task's binding.
    app.orch_detail = Some("t1".into());
    let text = render_lines(&mut app).join("\n");
    assert!(text.contains("/tmp/wt"), "detail shows the worktree");
}

/// Regression: a pane whose grid holds a control char must not panic
/// ratatui's `cell_width`. `git status` aligns with TABs, which alacritty
/// stores as a literal `\t` cell — `set_symbol("\t")` tripped the assert.
#[test]
fn renders_pane_with_tab() {
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(80, 24, tx).expect("spawn pane");
    let id = app.layout().focus;
    // Inject git-status-like output containing a TAB into the pane grid.
    app.panes
        .get(&id)
        .unwrap()
        .engine
        .lock()
        .unwrap()
        .advance(b"\tmodified:\tsrc/main.rs\r\n");
    let backend = TestBackend::new(110, 32);
    let mut terminal = Terminal::new(backend).unwrap();
    // The bug was a panic here ("control character passed to cell_width").
    terminal.draw(|f| ui::render(f, &mut app)).unwrap();
}

/// A double-width emoji must mark the cell to its right as a wide-char
/// continuation (empty symbol), not leave a blank space — otherwise the
/// client blits that space into the glyph's second column, corrupting the
/// emoji and shifting the rest of the row (the reported bug). Tests the real
/// server render path (`render_into` a Buffer, which `frame_from_buffer`
/// serializes), not a TestBackend flush — ratatui's flush hides the
/// continuation cell, but luvus's wire protocol reads it.
#[test]
fn wide_emoji_marks_its_continuation_cell() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use std::sync::{Arc, Mutex};

    let _env = crate::persist::test_env("wide-emoji-frame");
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(80, 24, tx).expect("spawn pane");
    let id = app.layout().focus;
    // Detach this assertion from the live shell reader. It may write its
    // prompt between injection and rendering, which made the glyph vanish
    // nondeterministically even though the renderer was correct.
    let (response_tx, _response_rx) = mpsc::channel();
    app.panes.get_mut(&id).unwrap().engine = Arc::new(Mutex::new(
        crate::terminal::vt::alacritty::AlacrittyEngine::new(
            80,
            24,
            response_tx,
            crate::config::SCROLLBACK_BYTES_DEFAULT,
        ),
    ));
    app.panes
        .get(&id)
        .unwrap()
        .engine
        .lock()
        .unwrap()
        .advance("\x1b[H\x1b[2J\u{1F534}AB".as_bytes());
    let area = Rect::new(0, 0, 80, 24);
    let mut buf = Buffer::empty(area);
    {
        let mut target = ui::RenderTarget::new(&mut buf, area);
        ui::render_into(&mut target, &mut app);
    }
    let mut at = None;
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            if buf[(x, y)].symbol() == "\u{1F534}" {
                at = Some((x, y));
            }
        }
    }
    let (x, y) = at.expect("the emoji rendered somewhere");
    assert_eq!(
        buf[(x + 1, y)].symbol(),
        "",
        "the wide-char continuation cell must be empty, not a space"
    );
    assert_eq!(
        buf[(x + 2, y)].symbol(),
        "A",
        "the text after the emoji is not shifted"
    );
}

/// The Settings → Keys tab shows the how-to intro and the rebindable command
/// list at the top, and the cursor steps through the commands *and* the
/// read-only reference blocks, so holding Down eventually reveals every one
/// (the last is the Mouse block) on a short modal.
/// Every copy-mode reference row has to render its description in full. The
/// i18n arity check counts rows but cannot see the panel, and the panel's
/// description column is exactly what a longer translation runs out of: the
/// Indonesian count row was clipped mid-word at 63 characters while English
/// fit at 48. Wide cells leave an empty continuation cell, so the comparison
/// ignores whitespace rather than pretending CJK reads back cell-for-cell.
#[test]
fn copy_mode_reference_rows_are_not_clipped_in_any_language() {
    use ratatui::buffer::Buffer;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::layout::Rect;
    let flatten = |s: &str| -> String { s.chars().filter(|c| !c.is_whitespace()).collect() };
    for code in crate::i18n::LANGS {
        let _env = crate::persist::test_env(&format!("keys-clip-{code}"));
        let (tx, _rx) = mpsc::channel::<AppEvent>();
        let mut app = App::new(80, 24, tx).expect("spawn pane");
        app.catalog = crate::i18n::by_code(code);
        app.open_settings();
        app.handle_settings_key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));
        let render = |app: &mut App| -> String {
            let area = Rect::new(0, 0, 80, 24);
            let mut buf = Buffer::empty(area);
            {
                let mut target = ui::RenderTarget::new(&mut buf, area);
                ui::render_into(&mut target, app);
            }
            let mut out = String::new();
            for y in 0..area.height {
                for x in 0..area.width {
                    out.push_str(buf[(x, y)].symbol());
                }
                out.push('\n');
            }
            out
        };

        let rows = app.settings_rows(crate::app::SettingsTab::Keys);
        for _ in 0..rows {
            app.handle_settings_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        let heading = flatten(app.catalog.settings.key_reference_headings[2]);
        let mut view = render(&mut app);
        for _ in 0..rows {
            if flatten(&view).contains(&heading) {
                break;
            }
            app.handle_settings_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
            view = render(&mut app);
        }
        assert!(
            flatten(&view).contains(&heading),
            "{code} never scrolled the copy-mode block into view"
        );

        let keys = crate::i18n::settings::KEY_REFERENCE_KEYS[2];
        let descs = app.catalog.settings.key_reference_descriptions[2];
        let seen = flatten(&view);
        for (key, desc) in keys.iter().zip(descs.iter()) {
            assert!(
                seen.contains(&flatten(desc)),
                "{code} clips the {key} row at {} characters:\n{desc}\n{view}",
                desc.chars().count()
            );
        }
    }
}

#[test]
fn keys_tab_shows_help_and_scrolls_to_the_reference() {
    use ratatui::buffer::Buffer;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
    use ratatui::layout::Rect;
    let _env = crate::persist::test_env("keys-tab");

    let (tx, _rx) = mpsc::channel::<AppEvent>();
    // A short viewport so the tab must scroll to reveal the reference block.
    let mut app = App::new(80, 22, tx).expect("spawn pane");

    let screen = |app: &mut App| -> String {
        let area = Rect::new(0, 0, 80, 22);
        let mut buf = Buffer::empty(area);
        {
            let mut target = ui::RenderTarget::new(&mut buf, area);
            ui::render_into(&mut target, app);
        }
        let mut s = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        s
    };

    app.open_settings();
    // Switch to the Keys tab (General·Theme·Layout·Keys → the '4' digit).
    app.handle_settings_key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));

    let top = screen(&mut app);
    assert!(
        top.contains("Ctrl+Space") && top.contains("cheat-sheet"),
        "the how-to intro is visible at the top:\n{top}"
    );
    assert!(
        !top.contains("Always active"),
        "the always-on reference is below the fold before scrolling:\n{top}"
    );

    // Workspace defaults are terminal symbols internally, but the Keys UI
    // describes the physical chords users should press.
    for position in [1, 9] {
        let command = crate::app::Cmd::JumpWorkspace(position);
        let index = crate::app::Cmd::ALL
            .iter()
            .position(|candidate| *candidate == command)
            .unwrap();
        app.settings.as_mut().unwrap().cursor = crate::app::KEYS_HEADER_ROWS + index;
        let workspace_jump = screen(&mut app);
        assert!(
            workspace_jump.contains(&format!("Jump to workspace {position}"))
                && workspace_jump.contains(&format!("Shift+{position}")),
            "workspace jump shows its chord label:\n{workspace_jump}"
        );
    }
    app.settings.as_mut().unwrap().cursor = 0;

    // Midway: the cursor reaches the first reference block (the fixed keys).
    // Step past the two header rows (prefix / preset) and every command.
    for _ in 0..crate::app::KEYS_HEADER_ROWS + crate::app::Cmd::ALL.len() {
        app.handle_settings_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    let mid = screen(&mut app);
    assert!(
        mid.contains("Always active") && mid.contains("focus panes"),
        "the always-on reference is reachable by cursor:\n{mid}"
    );

    // All the way down: Down keeps stepping through every reference row until
    // the last block (Sidebar docks) is on screen — nothing is unreachable.
    for _ in 0..app.settings_rows(crate::app::SettingsTab::Keys) {
        app.handle_settings_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    let bottom = screen(&mut app);
    assert!(
        bottom.contains("Sidebar docks") && bottom.contains("enter / a"),
        "the last reference block (Sidebar docks) is reachable:\n{bottom}"
    );
    let mut mouse_view = bottom.clone();
    for _ in 0..app.settings_rows(crate::app::SettingsTab::Keys) {
        if mouse_view.contains("Mouse") && mouse_view.contains("right-click") {
            break;
        }
        app.handle_settings_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        mouse_view = screen(&mut app);
    }
    assert!(
        mouse_view.contains("Mouse") && mouse_view.contains("right-click"),
        "the Mouse reference stays reachable above Sidebar docks:\n{mouse_view}"
    );
    // Copy & paste is its own labeled section (just above Mouse), so a user
    // looking for it can reach it even when reference row counts change.
    let mut reference_view = bottom;
    for _ in 0..app.settings_rows(crate::app::SettingsTab::Keys) {
        if reference_view.contains("Copy & paste") {
            break;
        }
        app.handle_settings_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        reference_view = screen(&mut app);
    }
    assert!(
        reference_view.contains("Copy & paste"),
        "there is a Copy & paste reference block:\n{reference_view}"
    );

    // Copy mode's motions cannot be rebound, so the Keys tab is the only place
    // in the app that can teach them. A user who never reads the website has
    // to be able to find `e`, `^D`/`^U`, and the count prefix right here.
    let mut copy_view = reference_view;
    for _ in 0..app.settings_rows(crate::app::SettingsTab::Keys) {
        if copy_view.contains("w / e / B") {
            break;
        }
        app.handle_settings_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        copy_view = screen(&mut app);
    }
    assert!(
        copy_view.contains("w / e / B")
            && copy_view.contains("^D / ^U")
            && copy_view.contains("12j moves twelve rows"),
        "copy mode's fixed motions are discoverable in the Keys tab:\n{copy_view}"
    );

    // The mouse wheel scrolls the list (moves the selection) without the arrows.
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: 40,
        row: 12,
        modifiers: KeyModifiers::NONE,
    }));
    let after_up = app.settings.as_ref().map(|u| u.cursor).unwrap();
    app.handle_event(AppEvent::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 40,
        row: 12,
        modifiers: KeyModifiers::NONE,
    }));
    let after_down = app.settings.as_ref().map(|u| u.cursor).unwrap();
    assert!(
        after_down > after_up,
        "wheel down moves the selection further than wheel up ({after_up} -> {after_down})"
    );
}

/// End-to-end: start the socket server, run a mini app loop, and drive it
/// over the wire like an agent would.
#[test]
fn api_serves_requests() {
    use std::io::{BufRead, BufReader, Write};

    let (tx, rx) = mpsc::channel();
    let mut app = App::new(80, 24, tx.clone()).unwrap();
    let path = std::env::temp_dir().join(format!("luvus-test-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let startup_lock = ipc::transport::acquire_server_startup_lock(path.parent().unwrap()).unwrap();
    let listener = ipc::api::bind_server(&path, &startup_lock).unwrap();
    ipc::api::start_server(listener, tx, app.events.clone());
    drop(startup_lock);
    thread::spawn(move || {
        while let Ok(ev) = rx.recv() {
            if let crate::event::AppEvent::Api(req) = ev {
                let resp = app.handle_api(&req);
                let _ = req.reply.send(resp);
            }
        }
    });

    let send = |req: &str| -> String {
        let mut s = ipc::transport::connect(&path).unwrap();
        writeln!(s, "{req}").unwrap();
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).unwrap();
        line
    };

    assert!(send(r#"{"id":"1","method":"ping","params":{}}"#).contains("pong"));
    let list = send(r#"{"id":"2","method":"pane.list","params":{}}"#);
    assert!(list.contains("pane_list"), "got: {list}");
    let split = send(r#"{"id":"3","method":"pane.split","params":{}}"#);
    assert!(split.contains("\"pane\""), "got: {split}");
    let _ = std::fs::remove_file(&path);
}

/// Render a representative frame (a simulated agent session in the pane) and
/// dump it to `preview.html` so the UI can be viewed in a browser with real
/// colors. Run with `cargo test --features dev-tools generate_preview`.
#[cfg(feature = "dev-tools")]
#[test]
fn generate_preview() {
    use crate::ui::theme::State;
    use ratatui::style::Modifier;

    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let key = |c, m| AppEvent::Key(KeyEvent::new(KeyCode::Char(c), m));

    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(78, 30, tx).expect("spawn pane");

    // Split into two panes: Codex is the active working pane and Claude is
    // a second, independent agent. This is a mission-control scene.
    let left = app.layout().focus;
    app.handle_event(key(' ', KeyModifiers::CONTROL)); // prefix (Ctrl+Space)
    app.handle_event(key('v', KeyModifiers::NONE)); // split → side by side
    if let Some(p) = app.panes.get_mut(&left) {
        p.command = "codex".to_string();
    }

    // The blank row immediately above and below the Codex prompt matches
    // its live composer geometry, exercising Luvus's theme-aware composer
    // surface in both generated previews.
    let codex_payload = "\x1b[2J\x1b[H\r\n\
\x1b[1m  OpenAI Codex\x1b[0m  \x1b[38;5;245mv0.147.0\x1b[0m\r\n\
\x1b[38;5;245m  Codex · gpt-5.6-sol\x1b[0m\r\n\r\n\
\x1b[38;5;252m  Mapping workspace changes.\x1b[0m\r\n\r\n\
\x1b[38;5;114m  •\x1b[0m \x1b[38;5;252mExplored\x1b[0m  \x1b[38;5;111msrc/app\x1b[0m\r\n\
\x1b[38;5;114m  •\x1b[0m \x1b[38;5;252mEdited\x1b[0m  \x1b[38;5;111mpanes.rs\x1b[0m  \x1b[38;5;114m+22\x1b[0m\r\n\
\x1b[38;5;221m  •\x1b[0m \x1b[38;5;252mRan\x1b[0m  \x1b[38;5;114m529 passed\x1b[0m\r\n\r\n\
\x1b[38;5;245m  Ready to review.\x1b[0m\r\n\
\x1b[38;5;240m  ────────────────────────\x1b[0m\r\n\r\n\
\x1b[38;5;245m  ›\x1b[0m \x1b[38;5;252mSummarize commits\x1b[0m\r\n\x1b[A";
    if let Some(p) = app.panes.get(&left) {
        if let Ok(mut e) = p.engine.lock() {
            e.advance(codex_payload.as_bytes());
        }
    }

    // The second pane makes the sidebar's multi-agent view meaningful too.
    let right = app.layout().focus;
    if let Some(p) = app.panes.get_mut(&right) {
        p.command = "claude".to_string();
    }
    let prompt = "\x1b[2J\x1b[H\r\n\
\x1b[38;5;213m  ✻ Claude Code\x1b[0m  \x1b[38;5;245mopus-4.8\x1b[0m\r\n\r\n\
\x1b[38;5;252m  Reviewing release notes.\x1b[0m\r\n\r\n\
\x1b[38;5;114m  ●\x1b[0m \x1b[38;5;252mRead\x1b[0m  \x1b[38;5;111mv0.11.0.md\x1b[0m\r\n\
\x1b[38;5;221m  ●\x1b[0m \x1b[38;5;252mWorking\x1b[0m  \x1b[38;5;245mReady\x1b[0m\r\n\r\n\
\x1b[38;5;245m  >\x1b[0m \x1b[7m \x1b[0m";
    if let Some(p) = app.panes.get(&right) {
        if let Ok(mut e) = p.engine.lock() {
            e.advance(prompt.as_bytes());
        }
    }

    // Force representative states for the still image.
    if let Some(s) = app.status.get_mut(&left) {
        s.state = State::Working;
        s.agent = "codex".to_string();
    }
    if let Some(s) = app.status.get_mut(&right) {
        s.state = State::Working;
        s.agent = "claude".to_string();
    }
    assert!(
        app.panes
            .get(&left)
            .and_then(|p| p.engine.lock().ok())
            .and_then(|engine| engine.codex_composer_region())
            .is_some(),
        "the Codex fixture must retain the live composer geometry"
    );
    // Show the workspace with its git branch.
    app.workspaces[0].branch = Some("main".to_string());

    let backend = TestBackend::new(110, 34);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| ui::render(f, &mut app)).unwrap();
    let buf = terminal.backend().buffer();

    let (w, h) = (buf.area.width, buf.area.height);
    let mut body = String::new();
    for y in 0..h {
        for x in 0..w {
            let cell = &buf[(x, y)];
            let rev = cell.modifier.contains(Modifier::REVERSED);
            let mut fg = resolve(cell.fg, (0xcd, 0xd6, 0xf4));
            let mut bg = resolve(cell.bg, (0x1e, 0x1e, 0x2e));
            if rev {
                std::mem::swap(&mut fg, &mut bg);
            }
            if cell.modifier.contains(Modifier::DIM) {
                fg = dim(fg);
            }
            let mut style = format!(
                "color:#{:02x}{:02x}{:02x};background:#{:02x}{:02x}{:02x}",
                fg.0, fg.1, fg.2, bg.0, bg.1, bg.2
            );
            if cell.modifier.contains(Modifier::BOLD) {
                style.push_str(";font-weight:700");
            }
            if cell.modifier.contains(Modifier::ITALIC) {
                style.push_str(";font-style:italic");
            }
            let sym = match cell.symbol() {
                "" => " ",
                s => s,
            };
            let esc = sym
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            body.push_str(&format!("<span style=\"{style}\">{esc}</span>"));
        }
        body.push('\n');
    }

    let html = format!(
        "<!doctype html><meta charset=utf-8><title>luvus preview</title>\
<style>body{{background:#11111b;margin:0;padding:40px;display:flex;justify-content:center}}\
pre{{font:14px/1.3 'SF Mono',Menlo,Consolas,monospace;background:#1e1e2e;padding:0;\
border-radius:12px;overflow:hidden;box-shadow:0 16px 50px rgba(0,0,0,.6)}}\
span{{white-space:pre}}</style><pre>{body}</pre>"
    );
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/preview.html");
    std::fs::write(path, html).unwrap();
    eprintln!("wrote {path}");

    // ANSI truecolor version, viewable with `cat preview.ans`.
    let mut ans = String::new();
    for y in 0..h {
        for x in 0..w {
            let cell = &buf[(x, y)];
            let fg = resolve(cell.fg, (0xcd, 0xd6, 0xf4));
            let bg = resolve(cell.bg, (0x1e, 0x1e, 0x2e));
            ans.push_str(&format!(
                "\x1b[38;2;{};{};{};48;2;{};{};{}m",
                fg.0, fg.1, fg.2, bg.0, bg.1, bg.2
            ));
            if cell.modifier.contains(Modifier::BOLD) {
                ans.push_str("\x1b[1m");
            }
            ans.push_str(match cell.symbol() {
                "" => " ",
                s => s,
            });
            ans.push_str("\x1b[0m");
        }
        ans.push('\n');
    }
    let apath = concat!(env!("CARGO_MANIFEST_DIR"), "/preview.ans");
    std::fs::write(apath, ans).unwrap();
    eprintln!("wrote {apath}");
}

#[cfg(feature = "dev-tools")]
fn resolve(c: ratatui::style::Color, reset: (u8, u8, u8)) -> (u8, u8, u8) {
    use ratatui::style::Color::*;
    match c {
        Reset => reset,
        Rgb(r, g, b) => (r, g, b),
        Indexed(i) => xterm(i),
        Black => xterm(0),
        Red => xterm(1),
        Green => xterm(2),
        Yellow => xterm(3),
        Blue => xterm(4),
        Magenta => xterm(5),
        Cyan => xterm(6),
        Gray => xterm(7),
        DarkGray => xterm(8),
        LightRed => xterm(9),
        LightGreen => xterm(10),
        LightYellow => xterm(11),
        LightBlue => xterm(12),
        LightMagenta => xterm(13),
        LightCyan => xterm(14),
        White => xterm(15),
    }
}

#[cfg(feature = "dev-tools")]
fn dim(c: (u8, u8, u8)) -> (u8, u8, u8) {
    let f = |v: u8| (v as f32 * 0.6) as u8;
    (f(c.0), f(c.1), f(c.2))
}

#[cfg(feature = "dev-tools")]
fn xterm(i: u8) -> (u8, u8, u8) {
    // 0–15: catppuccin mocha ANSI; 16–231: 6×6×6 cube; 232–255: grayscale.
    const ANSI: [(u8, u8, u8); 16] = [
        (0x45, 0x47, 0x5a),
        (0xf3, 0x8b, 0xa8),
        (0xa6, 0xe3, 0xa1),
        (0xf9, 0xe2, 0xaf),
        (0x89, 0xb4, 0xfa),
        (0xf5, 0xc2, 0xe7),
        (0x94, 0xe2, 0xd5),
        (0xba, 0xc2, 0xde),
        (0x58, 0x5b, 0x70),
        (0xf3, 0x8b, 0xa8),
        (0xa6, 0xe3, 0xa1),
        (0xf9, 0xe2, 0xaf),
        (0x89, 0xb4, 0xfa),
        (0xf5, 0xc2, 0xe7),
        (0x94, 0xe2, 0xd5),
        (0xa6, 0xad, 0xc8),
    ];
    if i < 16 {
        ANSI[i as usize]
    } else if i < 232 {
        let i = i - 16;
        let c = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
        (c(i / 36), c((i / 6) % 6), c(i % 6))
    } else {
        let v = 8 + 10 * (i - 232);
        (v, v, v)
    }
}

/// Run with `cargo test --release --features dev-tools bench_file_viewer_render -- --nocapture`.
#[cfg(feature = "dev-tools")]
#[test]
fn bench_file_viewer_render() {
    use ratatui::{backend::TestBackend, Terminal};
    use std::time::Instant;
    let dir = std::env::temp_dir().join("luvus-perf-fv");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src/app")).unwrap();
    std::fs::create_dir_all(dir.join("src/ui")).unwrap();
    for i in 0..40 {
        std::fs::write(dir.join(format!("src/f{i}.rs")), b"x").unwrap();
    }
    for i in 0..20 {
        std::fs::write(dir.join(format!("src/app/a{i}.rs")), b"x").unwrap();
    }
    let big: String = (1..=400)
        .map(|i| format!("line {i} of a source file with some length to it\n"))
        .collect();
    let file = dir.join("code.rs");
    std::fs::write(&file, big).unwrap();

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(160, 50, tx).unwrap();
    app.workspaces[app.active_ws].cwd = dir.clone();
    app.sidebars.left.docks.push(crate::app::DockKind::Files);
    app.ensure_file_tree();
    app.file_tree
        .apply_dir(dir.clone(), crate::files::read_dir_entries(&dir));
    app.file_tree.toggle(&dir.join("src"));
    app.file_tree.apply_dir(
        dir.join("src"),
        crate::files::read_dir_entries(&dir.join("src")),
    );
    app.file_tree.toggle(&dir.join("src/app"));
    app.file_tree.apply_dir(
        dir.join("src/app"),
        crate::files::read_dir_entries(&dir.join("src/app")),
    );
    app.open_file_view(file.clone(), crate::app::files::OpenTarget::Pane);
    let vid = app.layout().focus;
    if let Some(crate::app::ViewKind::File(v)) = app.views.get_mut(&vid) {
        v.apply(crate::files::read_file(&file));
    }

    let rows = app.file_tree.visible_rows().len();
    let mut term = Terminal::new(TestBackend::new(160, 50)).unwrap();
    // warmup
    for _ in 0..20 {
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    }
    let n = 2000;
    let t = Instant::now();
    for _ in 0..n {
        term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    }
    let per = t.elapsed().as_nanos() as f64 / n as f64 / 1000.0;
    println!(
        "FVBENCH: {:.1}µs/frame  (files dock {} rows + 400-line view)",
        per, rows
    );

    // isolate visible_rows() cost
    let t = Instant::now();
    for _ in 0..n {
        let _ = app.file_tree.visible_rows();
    }
    let vr = t.elapsed().as_nanos() as f64 / n as f64 / 1000.0;
    println!(
        "FVBENCH: visible_rows() alone: {:.2}µs ({} rows, allocs a Vec+clones/call)",
        vr, rows
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// End-to-end through the real render path: an edited file shows git change
/// markers in the viewer's gutter (docs/38 + docs/30).
#[test]
fn file_viewer_shows_git_change_markers() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    let _env = crate::persist::test_env("file-diff-markers");

    let dir = std::env::temp_dir().join(format!("luvus-fvdiff-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sh = |args: &[&str]| {
        let _ = std::process::Command::new("git")
            .args(args)
            .current_dir(&dir)
            .output();
    };
    sh(&["init", "-q"]);
    sh(&["config", "user.email", "t@t"]);
    sh(&["config", "user.name", "t"]);
    let file = dir.join("code.rs");
    std::fs::write(&file, "alpha\nbravo\ncharlie\n").unwrap();
    sh(&["add", "code.rs"]);
    sh(&["commit", "-qm", "base"]);
    std::fs::write(&file, "alpha\nBRAVO\ncharlie\ndelta\n").unwrap();

    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut app = App::new(100, 20, tx).unwrap();
    app.open_file_view(file.clone(), crate::app::files::OpenTarget::Pane);
    let vid = app.layout().focus;
    if let Some(crate::app::ViewKind::File(v)) = app.views.get_mut(&vid) {
        v.apply(crate::files::read_file(&file));
        v.changes = crate::git::local::file_changes(&file);
        assert!(!v.changes.is_empty(), "the edit produced change spans");
    }

    let mut term = Terminal::new(TestBackend::new(100, 20)).unwrap();
    term.draw(|f| crate::ui::render(f, &mut app)).unwrap();
    let b = term.backend().buffer();
    // Find the marker column: the cell just left of the text on each row.
    let mut marks = 0usize;
    for y in 0..b.area.height {
        for x in 0..b.area.width {
            if b[(x, y)].symbol() == "▎" {
                marks += 1;
            }
        }
    }
    assert!(marks > 0, "changed lines are marked in the gutter");

    // A clean file in the same repo shows no markers.
    let clean = dir.join("clean.rs");
    std::fs::write(&clean, "untouched\n").unwrap();
    sh(&["add", "clean.rs"]);
    sh(&["commit", "-qm", "clean"]);
    assert!(
        crate::git::local::file_changes(&clean).is_empty(),
        "a clean file has no markers"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
