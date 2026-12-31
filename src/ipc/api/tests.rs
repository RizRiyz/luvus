use super::*;

#[derive(Default)]
struct FlushProbe {
    bytes: Vec<u8>,
    flushes: usize,
}

impl Write for FlushProbe {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushes += 1;
        Ok(())
    }
}

#[test]
fn delegated_auth_tokens_are_bounded_printable_ascii() {
    assert!(valid_auth_token("luv_tok_example"));
    assert!(valid_auth_token(&"a".repeat(MAX_AUTH_TOKEN_BYTES)));
    assert!(!valid_auth_token(""));
    assert!(!valid_auth_token("luv_tok_é"));
    assert!(!valid_auth_token("luv_tok_\n"));
    assert!(!valid_auth_token(&"a".repeat(MAX_AUTH_TOKEN_BYTES + 1)));
}

#[test]
fn responses_are_lf_framed_and_flushed_before_disconnect() {
    let mut writer = FlushProbe::default();
    write_response(&mut writer, "test", r#"{"id":"test","result":{}}"#).unwrap();

    assert_eq!(writer.bytes, b"{\"id\":\"test\",\"result\":{}}\n");
    assert_eq!(writer.flushes, 1);
}

#[test]
fn oversized_response_emits_the_bounded_fallback() {
    let mut writer = FlushProbe::default();
    let oversized = "x".repeat(crate::terminal::backend::MAX_FRAME_BYTES);
    write_response(&mut writer, "request-1", &oversized).unwrap();

    let emitted: Value = serde_json::from_slice(&writer.bytes).unwrap();
    assert_eq!(emitted["id"], "request-1");
    assert_eq!(emitted["error"]["code"], "internal");
    assert_eq!(writer.flushes, 1);
    assert!(writer.bytes.len() < crate::terminal::backend::MAX_FRAME_BYTES);
}

#[test]
fn request_log_preserves_missing_and_valid_id_state() {
    begin_request_log(None, "pane.list");
    let missing = REQUEST_LOG.with(|slot| slot.borrow_mut().take()).unwrap();
    assert!(missing.id.is_none());
    assert_eq!(
        missing.method.as_ref().map(crate::logging::SafeId::as_str),
        Some("pane.list")
    );

    begin_request_log(Some("request-1"), "pane.list");
    let valid = REQUEST_LOG.with(|slot| slot.borrow_mut().take()).unwrap();
    assert_eq!(
        valid.id.as_ref().map(crate::logging::SafeId::as_str),
        Some("request-1")
    );
}

#[test]
fn subscription_events_are_lf_framed_and_flushed_immediately() {
    let mut writer = FlushProbe::default();
    write_event_frame(&mut writer, r#"{"event":"terminal.closed"}"#).unwrap();

    assert_eq!(writer.bytes, b"{\"event\":\"terminal.closed\"}\n");
    assert_eq!(writer.flushes, 1);
}

#[test]
fn bounded_frame_requires_lf_and_stops_after_one_request() {
    let mut two = std::io::Cursor::new(b"{\"id\":\"1\"}\nsecond\n".to_vec());
    assert_eq!(read_frame(&mut two).unwrap(), b"{\"id\":\"1\"}\n");
    assert_eq!(two.position(), 11, "the second frame remains unread");

    let mut missing = std::io::Cursor::new(b"{}".to_vec());
    assert_eq!(read_frame(&mut missing), Err(FrameError::MissingLf));

    let mut oversized =
        std::io::Cursor::new(vec![b'x'; crate::terminal::backend::MAX_FRAME_BYTES + 1]);
    assert_eq!(read_frame(&mut oversized), Err(FrameError::TooLarge));
}

#[test]
fn deadline_response_reader_does_not_wait_for_a_silent_peer() {
    let path = std::env::temp_dir().join(format!(
        "luvus-response-deadline-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_file(&path);
    let listener = transport::bind(&path).expect("bind test control socket");
    let worker = std::thread::spawn(move || {
        let _connection = transport::incoming(&listener)
            .next()
            .expect("accept test connection");
        std::thread::sleep(std::time::Duration::from_millis(250));
    });

    let mut client = transport::connect(&path).expect("connect test control socket");
    writeln!(client, "request").unwrap();
    let started = std::time::Instant::now();
    let error =
        read_response_frame_with_deadline(&mut client, std::time::Duration::from_millis(100))
            .expect_err("silent peer must time out");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "deadline reader blocked too long"
    );
    worker.join().unwrap();
    let _ = std::fs::remove_file(path);
}

#[test]
fn deadline_response_reader_returns_a_written_frame() {
    let path = std::env::temp_dir().join(format!(
        "luvus-response-written-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_file(&path);
    let listener = transport::bind(&path).expect("bind test control socket");
    let worker = std::thread::spawn(move || {
        let mut connection = transport::incoming(&listener)
            .next()
            .expect("accept test connection");
        let mut request = String::new();
        BufReader::new(connection.clone())
            .read_line(&mut request)
            .expect("read request");
        writeln!(connection, r#"{{"id":"1","result":"pong"}}"#).unwrap();
    });

    let mut client = transport::connect(&path).expect("connect test control socket");
    writeln!(client, "request").unwrap();
    let line = read_response_frame_with_deadline(&mut client, std::time::Duration::from_secs(2))
        .expect("written frame must arrive");
    assert!(line.contains("pong"), "{line}");
    worker.join().unwrap();
    let _ = std::fs::remove_file(path);
}

#[test]
fn deadline_response_reader_times_out_before_accept() {
    let path = std::env::temp_dir().join(format!(
        "luvus-response-before-accept-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_file(&path);
    let _listener = transport::bind(&path).expect("bind test control socket");
    let mut client =
        transport::connect(&path).expect("Windows can finish CreateFile before accept");
    let started = std::time::Instant::now();
    let error =
        read_response_frame_with_deadline(&mut client, std::time::Duration::from_millis(200))
            .expect_err("unread pipe must time out");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "deadline reader blocked too long before accept"
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn bounded_stream_frame_distinguishes_clean_eof_from_invalid_frames() {
    let mut stream = std::io::Cursor::new(b"event\n".to_vec());
    assert_eq!(
        read_stream_frame(&mut stream).unwrap(),
        Some("event".into())
    );
    assert_eq!(read_stream_frame(&mut stream).unwrap(), None);

    let mut missing = std::io::Cursor::new(b"event".to_vec());
    assert_eq!(
        read_stream_frame(&mut missing).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
}

#[test]
fn duplicate_keys_are_rejected_at_every_object_depth() {
    assert!(reject_duplicate_keys(br#"{"id":"1","id":"2"}"#).is_err());
    assert!(reject_duplicate_keys(br#"{"params":{"x":1,"x":2}}"#).is_err());
    assert!(reject_duplicate_keys(br#"{"id":"1","params":{"x":2}}"#).is_ok());
}

struct FrameWriteBarrier {
    captured: Sender<()>,
    resume: mpsc::Receiver<()>,
}

static FRAME_WRITE_BARRIERS: std::sync::LazyLock<
    Mutex<std::collections::HashMap<String, FrameWriteBarrier>>,
> = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// Apply a terminal-specific, one-shot barrier after capture in tests only.
pub(super) fn pause_initial_frame_write(frame: &str) {
    let value: Value = serde_json::from_str(frame).unwrap();
    if value["event"] != "terminal.frame" {
        return;
    }
    let barrier = FRAME_WRITE_BARRIERS
        .lock()
        .unwrap()
        .remove(value["data"]["terminal_id"].as_str().unwrap());
    if let Some(barrier) = barrier {
        barrier.captured.send(()).unwrap();
        barrier
            .resume
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
    }
}

/// Force the quiet-final-update schedule through the real IPC forwarder.
fn assert_final_update_during_initial_write(control: bool) {
    let _env = crate::persist::test_env("observe-write-race");
    let root = crate::persist::ensure_config_dir();
    let path = root.join("race.sock");
    let lock = transport::acquire_server_startup_lock(&root).unwrap();
    let listener = bind_server(&path, &lock).unwrap();
    let (events, event_rx) = mpsc::channel();
    let bus = new_bus();
    start_server(listener, events, bus.clone());
    drop(lock);
    let mut target = observe_target();
    target.terminal_id = format!("initial-write-race-{control}");
    let terminal_id = target.terminal_id.clone();
    let engine = Arc::clone(&target.engine);
    let revision = Arc::clone(&target.content_revision);
    let (captured_tx, captured_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    FRAME_WRITE_BARRIERS.lock().unwrap().insert(
        terminal_id.clone(),
        FrameWriteBarrier {
            captured: captured_tx,
            resume: resume_rx,
        },
    );
    let client_terminal = terminal_id.clone();
    let client = thread::spawn(move || {
        let mut stream = transport::connect(&path).unwrap();
        stream
            .set_timeouts(std::time::Duration::from_secs(5))
            .unwrap();
        writeln!(
            stream,
            "{}",
            json!({"id":"race","method":if control {
                "terminal.backend.control"
            } else { "terminal.backend.observe" },"params":{
                "server_generation":"generation","terminal_id":client_terminal,"pane_id":"7",
                "mode":"visible","lines":4,"ansi":true
            }})
        )
        .unwrap();
        let mut reader = BufReader::new(stream);
        let mut frames = Vec::new();
        loop {
            let frame: Value =
                serde_json::from_str(&read_response_frame(&mut reader).unwrap()).unwrap();
            if frame["event"] == "terminal.closed" {
                break;
            }
            if frame["event"] == "terminal.frame" {
                frames.push(frame);
            }
        }
        frames
    });
    let AppEvent::BackendObserve { reply, .. } = event_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap()
    else {
        panic!("stream must resolve its target");
    };
    reply.send(Ok(target)).unwrap();
    captured_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    {
        let mut engine = engine.lock().unwrap();
        engine.advance(b"\r\nfinal-quiet-marker");
        revision.fetch_add(1, Ordering::AcqRel);
    }
    publish_event(
        &bus,
        "terminal.output_ready",
        json!({"terminal_id":terminal_id,"content_revision":4}),
    );
    // Both events fit the bounded queue. Close gives a deterministic end
    // marker even on the buggy baseline; no timeout is the red proof.
    publish_event(&bus, "terminal.closed", json!({"terminal_id":terminal_id}));
    resume_tx.send(()).unwrap();
    let frames = client.join().unwrap();
    assert_eq!(
        frames
            .iter()
            .map(|f| f["data"]["content_revision"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![3, 4],
        "the final quiet revision must follow the emitted initial frame"
    );
    assert!(frames[1]["data"]["text"]
        .as_str()
        .unwrap()
        .contains("final-quiet-marker"));
}

#[test]
/// Pin observe delivery when output advances before the first write finishes.
fn observe_does_not_skip_output_during_initial_frame_write() {
    assert_final_update_during_initial_write(false);
}

#[test]
/// Pin the same initial-write invariant on the shared control forwarder.
fn control_does_not_skip_output_during_initial_frame_write() {
    assert_final_update_during_initial_write(true);
}

fn observe_target() -> crate::terminal::backend::ObserveTarget {
    use crate::terminal::vt::VtEngine;

    let (tx, _rx) = mpsc::channel();
    let mut engine = crate::terminal::vt::alacritty::AlacrittyEngine::new(40, 4, tx, 64 * 1024);
    engine.advance(b"hello\r\nworld");
    crate::terminal::backend::ObserveTarget {
        server_generation: "generation".into(),
        terminal_id: "terminal".into(),
        pane_id: "7".into(),
        engine: Arc::new(Mutex::new(engine)),
        content_revision: Arc::new(AtomicU64::new(3)),
        mode: crate::terminal::backend::CaptureMode::Visible,
        lines: 4,
        ansi: true,
        cursor: false,
    }
}

#[test]
/// Keep serialized identity, captured revision and payload bounds coupled.
fn terminal_stream_frame_is_bounded_and_identified() {
    let target = observe_target();
    let frame = terminal_stream_frame(&target, 12).unwrap();
    assert_eq!(frame.content_revision, 3);
    let frame: Value = serde_json::from_str(&frame.serialized).unwrap();
    assert_eq!(frame["event"], "terminal.frame");
    assert_eq!(frame["sequence"], 12);
    assert_eq!(frame["data"]["terminal_id"], "terminal");
    assert_eq!(frame["data"]["content_revision"], 3);
    assert!(frame["data"]["text"].as_str().unwrap().contains("hello"));
    assert!(frame["data"].get("cursor").is_none());
    assert!(
        frame["data"]["bytes"].as_u64().unwrap()
            <= crate::terminal::backend::MAX_OBSERVE_BYTES as u64
    );
}

#[test]
fn terminal_stream_cursor_is_explicitly_negotiated() {
    let mut target = observe_target();
    target.cursor = true;
    let frame = terminal_stream_frame(&target, 12).unwrap();
    let frame: Value = serde_json::from_str(&frame.serialized).unwrap();
    assert!(frame["data"].get("cursor").is_some());
    assert_eq!(frame["data"]["cursor"]["padding_cells"], 0);
}

#[test]
fn terminal_stream_filter_requires_the_exact_terminal() {
    let matching = json!({"event":"terminal.output_ready","sequence":9,
        "data":{"terminal_id":"terminal"}})
    .to_string();
    let other = json!({"event":"terminal.output_ready","sequence":10,
        "data":{"terminal_id":"other"}})
    .to_string();
    assert_eq!(
        stream_event_for_target(&matching, "terminal"),
        Some(("terminal.output_ready".into(), 9))
    );
    assert_eq!(stream_event_for_target(&other, "terminal"), None);
}

#[test]
fn terminal_control_lease_is_exclusive_and_released() {
    let first = TerminalControlLease::acquire("lease-test-terminal").unwrap();
    assert!(TerminalControlLease::acquire("lease-test-terminal").is_none());
    assert!(TerminalControlLease::acquire("lease-test-other").is_some());
    drop(first);
    assert!(TerminalControlLease::acquire("lease-test-terminal").is_some());
}

#[test]
fn set_viewport_is_a_stream_action_answered_by_the_app_loop() {
    let _env = crate::persist::test_env("terminal-control-viewport");
    let target = observe_target();
    let mut uploads = crate::terminal::upload::UploadState::new();

    let (event_tx, event_rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        let AppEvent::BackendViewport { params, reply } = event_rx.recv().unwrap() else {
            panic!("set_viewport must not reuse a one-request terminal method");
        };
        assert_eq!(params["server_generation"], "generation");
        assert_eq!(params["terminal_id"], "terminal");
        assert_eq!(params["pane_id"], "7");
        assert_eq!(params["cols"], 40);
        assert_eq!(params["rows"], 18);
        reply
            .send(Ok(json!({"type":"terminal_backend_action",
                "state":"succeeded","dispatch":"executed"})))
            .unwrap();
    });
    let response = control_action_response(
        br#"{"id":"size-1","action":"set_viewport","params":{"cols":40,"rows":18}}"#,
        &target,
        &event_tx,
        &mut uploads,
    );
    worker.join().unwrap();
    let value: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(value["id"], "size-1");
    assert_eq!(value["result"]["type"], "terminal_backend_action");
    assert_eq!(value["result"]["dispatch"], "executed");

    let (refused_tx, refused_rx) = mpsc::channel();
    let refusing = thread::spawn(move || {
        let AppEvent::BackendViewport { reply, .. } = refused_rx.recv().unwrap() else {
            panic!("set_viewport must reach the app loop");
        };
        reply
            .send(Err(crate::terminal::backend::BackendError::mutation(
                "unavailable",
                "a native client owns terminal geometry",
                crate::terminal::backend::DispatchEvidence::Rejected,
            )))
            .unwrap();
    });
    let refused = control_action_response(
        br#"{"id":"size-2","action":"set_viewport","params":{"cols":40,"rows":18}}"#,
        &target,
        &refused_tx,
        &mut uploads,
    );
    refusing.join().unwrap();
    let refused: Value = serde_json::from_str(&refused).unwrap();
    assert_eq!(refused["id"], "size-2");
    assert_eq!(refused["error"]["code"], "unavailable");
    assert_eq!(refused["error"]["dispatch"], "rejected");

    let (strict_tx, strict_rx) = mpsc::channel();
    for frame in [
        br#"{"id":"size-3","action":"set_viewport","params":{"cols":1,"rows":18}}"#.as_slice(),
        br#"{"id":"size-3","action":"set_viewport","params":{"cols":40}}"#.as_slice(),
        br#"{"id":"size-3","action":"set_viewport","params":{"cols":"40","rows":18}}"#.as_slice(),
        br#"{"id":"size-3","action":"set_viewport","params":{"cols":40,"rows":18,"pane_id":"9"}}"#
            .as_slice(),
    ] {
        let rejected = control_action_response(frame, &target, &strict_tx, &mut uploads);
        let rejected: Value = serde_json::from_str(&rejected).unwrap();
        assert_eq!(rejected["error"]["code"], "invalid_params");
    }
    assert!(
        strict_rx.try_recv().is_err(),
        "malformed viewports never reach the app loop"
    );
}

#[test]
fn terminal_control_frames_reuse_strict_uhp_actions() {
    let _env = crate::persist::test_env("terminal-control-actions");
    let target = observe_target();
    let mut uploads = crate::terminal::upload::UploadState::new();
    let (event_tx, event_rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        let AppEvent::Api(request) = event_rx.recv().unwrap() else {
            panic!("control frame must use the normal API handoff");
        };
        assert_eq!(request.id, "action-1");
        assert_eq!(request.method, "terminal.backend.type_literal");
        assert_eq!(request.params["terminal_id"], "terminal");
        assert_eq!(request.params["pane_id"], "7");
        assert_eq!(request.params["text"], "safe text");
        request
            .reply
            .send(json!({"id":"action-1","result":{"type":"ok"}}).to_string())
            .unwrap();
    });
    let response = control_action_response(
        br#"{"id":"action-1","action":"type_literal","params":{"text":"safe text"}}"#,
        &target,
        &event_tx,
        &mut uploads,
    );
    worker.join().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&response).unwrap()["result"]["type"],
        "ok"
    );

    let (paste_tx, paste_rx) = mpsc::channel();
    let paste_worker = thread::spawn(move || {
        let AppEvent::Api(request) = paste_rx.recv().unwrap() else {
            panic!("paste frame must use the normal API handoff");
        };
        assert_eq!(request.id, "paste-1");
        assert_eq!(request.method, "terminal.backend.paste_text");
        assert_eq!(request.params["text"], "first\nsecond");
        request
            .reply
            .send(json!({"id":"paste-1","result":{"type":"ok"}}).to_string())
            .unwrap();
    });
    let paste_response = control_action_response(
        br#"{"id":"paste-1","action":"paste_text","params":{"text":"first\nsecond"}}"#,
        &target,
        &paste_tx,
        &mut uploads,
    );
    paste_worker.join().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&paste_response).unwrap()["result"]["type"],
        "ok"
    );

    let png = crate::clipboard_image::encode_rgba_png(1, 1, |_, _| [1, 2, 3, 255]).unwrap();
    let encoded = crate::base64_encode(&png);
    let (image_tx, image_rx) = mpsc::channel();
    let image_worker = thread::spawn(move || {
        let AppEvent::Api(request) = image_rx.recv().unwrap() else {
            panic!("image frame must use the normal API handoff");
        };
        assert_eq!(request.id, "image-1");
        assert_eq!(request.method, "terminal.backend.paste_text");
        let path = std::path::Path::new(request.params["text"].as_str().unwrap());
        assert!(path.exists());
        assert_eq!(std::fs::read(path).unwrap(), png);
        request
            .reply
            .send(json!({"id":"image-1","result":{"type":"ok"}}).to_string())
            .unwrap();
    });
    let image_response = control_action_response(
        format!(
            r#"{{"id":"image-1","action":"paste_image","params":{{"png_base64":"{encoded}"}}}}"#
        )
        .as_bytes(),
        &target,
        &image_tx,
        &mut uploads,
    );
    image_worker.join().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&image_response).unwrap()["result"]["type"],
        "ok"
    );

    let start = control_action_response(
        br#"{"id":"upload-1","action":"upload_start","params":{"name":"notes.txt","size":5}}"#,
        &target,
        &event_tx,
        &mut uploads,
    );
    let upload_id = serde_json::from_str::<Value>(&start).unwrap()["result"]["upload_id"]
        .as_str()
        .unwrap()
        .to_string();
    let chunk = control_action_response(
        format!(
            r#"{{"id":"upload-2","action":"upload_chunk","params":{{"upload_id":"{upload_id}","offset":0,"data_base64":"aGVsbG8="}}}}"#
        )
        .as_bytes(),
        &target,
        &event_tx,
        &mut uploads,
    );
    assert_eq!(
        serde_json::from_str::<Value>(&chunk).unwrap()["result"]["received"],
        5
    );
    let (upload_tx, upload_rx) = mpsc::channel();
    let upload_worker = thread::spawn(move || {
        let AppEvent::Api(request) = upload_rx.recv().unwrap() else {
            panic!("completed upload must use bracketed-paste handoff");
        };
        assert_eq!(request.method, "terminal.backend.paste_text");
        let path = std::path::Path::new(request.params["text"].as_str().unwrap());
        assert_eq!(std::fs::read(path).unwrap(), b"hello");
        request
            .reply
            .send(json!({"id":"upload-3","result":{"type":"ok"}}).to_string())
            .unwrap();
    });
    let finish = control_action_response(
        format!(
            r#"{{"id":"upload-3","action":"upload_finish","params":{{"upload_id":"{upload_id}"}}}}"#
        )
        .as_bytes(),
        &target,
        &upload_tx,
        &mut uploads,
    );
    upload_worker.join().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&finish).unwrap()["result"]["type"],
        "ok"
    );

    let rejected = control_action_response(
        br#"{"id":"bad","action":"type_literal","params":{"text":"x","extra":true}}"#,
        &target,
        &event_tx,
        &mut uploads,
    );
    assert_eq!(
        serde_json::from_str::<Value>(&rejected).unwrap()["error"]["code"],
        "invalid_params"
    );
}

#[test]
fn control_action_errors_preserve_owner_local_codes_and_dispatch_evidence() {
    let target = observe_target();
    let mut uploads = crate::terminal::upload::UploadState::new();
    let (event_tx, event_rx) = mpsc::channel();
    let oversized = "x".repeat(crate::terminal::backend::MAX_INPUT_BYTES + 1);

    for action in ["type_literal", "paste_text", "submit_text"] {
        let frame = json!({
            "id": format!("oversized-{action}"),
            "action": action,
            "params": {"text": oversized},
        })
        .to_string();
        let response: Value = serde_json::from_str(&control_action_response(
            frame.as_bytes(),
            &target,
            &event_tx,
            &mut uploads,
        ))
        .unwrap();
        assert_eq!(response["id"], format!("oversized-{action}"));
        assert_eq!(response["error"]["code"], "input_too_large", "{action}");
        assert_eq!(response["error"]["dispatch"], "rejected", "{action}");
    }

    for (id, params) in [
        ("bad-key", json!({"key": "raw-bytes"})),
        ("missing-key", json!({})),
    ] {
        let frame = json!({
            "id": id,
            "action": "send_key",
            "params": params,
        })
        .to_string();
        let response: Value = serde_json::from_str(&control_action_response(
            frame.as_bytes(),
            &target,
            &event_tx,
            &mut uploads,
        ))
        .unwrap();
        assert_eq!(response["id"], id);
        assert_eq!(response["error"]["code"], "invalid_params", "{id}");
        assert_eq!(response["error"]["dispatch"], "rejected", "{id}");
    }

    for (id, size) in [
        ("upload-zero", 0_usize),
        (
            "upload-oversized",
            crate::terminal::upload::MAX_UPLOAD_BYTES + 1,
        ),
    ] {
        let frame = json!({
            "id": id,
            "action": "upload_start",
            "params": {"name": "notes.txt", "size": size},
        })
        .to_string();
        let response: Value = serde_json::from_str(&control_action_response(
            frame.as_bytes(),
            &target,
            &event_tx,
            &mut uploads,
        ))
        .unwrap();
        assert_eq!(response["id"], id);
        assert_eq!(response["error"]["code"], "upload_failed", "{id}");
        assert!(
            response["error"].get("dispatch").is_none(),
            "upload_start is not a PTY mutation: {response}"
        );
    }

    assert!(
        event_rx.try_recv().is_err(),
        "rejected control frames must not reach the app loop"
    );
}

#[test]
/// Preserve initial/change frames, exact filtering, deduplication and exit.
fn observe_stream_sends_initial_and_change_driven_frames() {
    let _env = crate::persist::test_env("terminal-observe-stream");
    let root = crate::persist::ensure_config_dir();
    let path = root.join("observe.sock");
    let lock = transport::acquire_server_startup_lock(&root).unwrap();
    let listener = bind_server(&path, &lock).unwrap();
    let (events, event_rx) = mpsc::channel();
    let bus = new_bus();
    start_server(listener, events, bus.clone());
    drop(lock);

    let client_path = path.clone();
    let (initial_tx, initial_rx) = mpsc::channel();
    let (updated_tx, updated_rx) = mpsc::channel();
    let client = thread::spawn(move || {
        let mut stream = transport::connect(&client_path).unwrap();
        stream
            .set_timeouts(std::time::Duration::from_secs(2))
            .unwrap();
        writeln!(
            stream,
            "{}",
            json!({"id":"observe-1","method":"terminal.backend.observe","params":{
                "server_generation":"generation","terminal_id":"terminal","pane_id":"7",
                "mode":"visible","lines":4,"ansi":true
            }})
        )
        .unwrap();
        let mut reader = BufReader::new(stream);
        let mut lines = Vec::new();
        for index in 0..4 {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            lines.push(serde_json::from_str::<Value>(&line).unwrap());
            if index == 1 {
                initial_tx.send(()).unwrap();
            }
            if index == 2 {
                updated_tx.send(()).unwrap();
            }
        }
        lines
    });

    let AppEvent::BackendObserve { reply, .. } = event_rx.recv().unwrap() else {
        panic!("observe must resolve its target on the app loop");
    };
    let target = observe_target();
    let engine = Arc::clone(&target.engine);
    let revision = Arc::clone(&target.content_revision);
    reply.send(Ok(target)).unwrap();
    initial_rx.recv().unwrap();
    publish_event(
        &bus,
        "terminal.output_ready",
        json!({"terminal_id":"other-terminal","content_revision":99}),
    );
    engine.lock().unwrap().advance(b"\r\nupdated");
    revision.fetch_add(1, Ordering::AcqRel);
    publish_event(
        &bus,
        "terminal.output_ready",
        json!({"terminal_id":"terminal","pane":"7","content_revision":4}),
    );

    updated_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    publish_event(
        &bus,
        "terminal.output_ready",
        json!({"terminal_id":"terminal","content_revision":4}),
    );
    publish_event(&bus, "terminal.exited", json!({"terminal_id":"terminal"}));

    let lines = client.join().unwrap();
    assert_eq!(lines[0]["result"]["type"], "terminal_backend_stream");
    assert_eq!(lines[0]["result"]["queue_capacity"], 2);
    assert_eq!(lines[1]["event"], "terminal.frame");
    assert_eq!(lines[1]["data"]["content_revision"], 3);
    assert_eq!(lines[2]["event"], "terminal.frame");
    assert_eq!(lines[2]["data"]["content_revision"], 4);
    assert_eq!(
        lines[3]["event"], "terminal.exited",
        "duplicate revisions must not emit another frame"
    );
    assert!(lines[2]["data"]["text"]
        .as_str()
        .unwrap()
        .contains("updated"));
}

#[test]
fn theme_reload_scans_on_the_connection_worker_before_app_handoff() {
    let _env = crate::persist::test_env("theme-reload-api");
    let root = crate::persist::ensure_config_dir();
    let path = root.join("theme-api.sock");
    let lock = transport::acquire_server_startup_lock(&root).unwrap();
    let listener = bind_server(&path, &lock).unwrap();
    let (events, rx) = mpsc::channel();
    start_server(listener, events, new_bus());
    drop(lock);

    let mut stream = transport::connect(&path).unwrap();
    writeln!(
        stream,
        "{}",
        json!({"id":"theme-1","method":"theme.reload","params":{}})
    )
    .unwrap();
    let event = rx.recv().unwrap();
    let AppEvent::ThemeReloaded {
        id,
        registry,
        reply,
    } = event
    else {
        panic!("theme.reload must hand off a parsed registry");
    };
    assert_eq!(id, "theme-1");
    assert!(!registry.entries().is_empty());
    reply
        .send(json!({"id": id, "result": {"type":"ok"}}).to_string())
        .unwrap();
    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response).unwrap();
    assert!(response.contains("\"type\":\"ok\""), "{response}");
}

#[test]
fn reload_handlers_reject_parameters_before_app_handoff() {
    let _env = crate::persist::test_env("reload-params");
    let root = crate::persist::ensure_config_dir();
    let path = root.join("reload.sock");
    let lock = transport::acquire_server_startup_lock(&root).unwrap();
    let listener = bind_server(&path, &lock).unwrap();
    let (events, rx) = mpsc::channel();
    start_server(listener, events, new_bus());
    drop(lock);

    for (id, method) in [
        ("config-invalid", "server.reload_config"),
        ("manifests-invalid", "server.reload_agent_manifests"),
        ("manifest-alias-invalid", "manifest.reload"),
    ] {
        let mut stream = transport::connect(&path).unwrap();
        writeln!(
            stream,
            "{}",
            json!({"id":id,"method":method,"params":{"unexpected":true}})
        )
        .unwrap();
        let mut response = String::new();
        BufReader::new(stream).read_line(&mut response).unwrap();
        assert!(
            response.contains("\"code\":\"invalid_request\""),
            "{response}"
        );
    }

    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
}

#[test]
fn timeout_s_parses_without_panicking() {
    // Absent -> no deadline.
    assert!(parse_timeout_s(&json!({})).unwrap().is_none());
    // Valid -> Some(duration).
    let d = parse_timeout_s(&json!({ "timeout_s": 1.5 }))
        .unwrap()
        .unwrap();
    assert_eq!(d, std::time::Duration::from_millis(1500));
    // Zero is a valid immediate deadline.
    assert!(parse_timeout_s(&json!({ "timeout_s": 0 }))
        .unwrap()
        .is_some());
    // Negative, overflowing, and non-numeric values all reject instead of
    // panicking or silently widening the wait.
    for bad in [
        json!({ "timeout_s": -1.0 }),
        json!({ "timeout_s": 1e300 }),
        json!({ "timeout_s": "5" }),
    ] {
        assert!(parse_timeout_s(&bad).is_err(), "{bad} must be rejected");
    }
}

#[test]
fn event_wait_is_one_shot_filtered_and_event_driven() {
    let _env = crate::persist::test_env("event-wait-api");
    let root = crate::persist::ensure_config_dir();
    let path = root.join("event-wait.sock");
    let lock = transport::acquire_server_startup_lock(&root).unwrap();
    let listener = bind_server(&path, &lock).unwrap();
    let (events, _rx) = mpsc::channel();
    let bus = new_bus();
    start_server(listener, events, bus.clone());
    drop(lock);

    let client_path = path.clone();
    let client = thread::spawn(move || {
        let mut stream = transport::connect(&client_path).unwrap();
        writeln!(
            stream,
            "{}",
            json!({"id":"wait-1","method":"events.wait",
            "params":{"event":"pane.test","where":{"pane":"7"},"timeout_s":1}})
        )
        .unwrap();
        let mut response = String::new();
        BufReader::new(stream).read_line(&mut response).unwrap();
        serde_json::from_str::<Value>(&response).unwrap()
    });
    for _ in 0..100 {
        if bus.0.lock().unwrap().subscribers.len() == 1 {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(2));
    }
    publish_event(&bus, "pane.test", json!({"pane":"other"}));
    publish_event(&bus, "pane.test", json!({"pane":"7"}));
    let response = client.join().unwrap();
    assert_eq!(response["result"]["matched"], true);
    assert_eq!(response["result"]["event"]["data"]["pane"], "7");
    assert!(bus.0.lock().unwrap().subscribers.is_empty());
}

#[test]
fn event_wait_requires_resync_when_its_bounded_queue_overflows() {
    let _env = crate::persist::test_env("ew-of");
    let root = crate::persist::ensure_config_dir();
    let path = root.join("w.sock");
    let lock = transport::acquire_server_startup_lock(&root).unwrap();
    let listener = bind_server(&path, &lock).unwrap();
    let (events, _rx) = mpsc::channel();
    let bus = new_bus();
    start_server(listener, events, bus.clone());
    drop(lock);

    let client_path = path.clone();
    let client = thread::spawn(move || {
        let mut stream = transport::connect(&client_path).unwrap();
        writeln!(
            stream,
            "{}",
            json!({"id":"wait-overflow","method":"events.wait",
            "params":{"event":"never.matches","timeout_s":2}})
        )
        .unwrap();
        let mut response = String::new();
        BufReader::new(stream).read_line(&mut response).unwrap();
        serde_json::from_str::<Value>(&response).unwrap()
    });
    for _ in 0..100 {
        if bus.0.lock().unwrap().subscribers.len() == 1 {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(2));
    }
    for index in 0..=EVENT_QUEUE_CAPACITY {
        publish_event(&bus, "pane.test", json!({"index":index}));
    }
    let response = client.join().unwrap();
    assert_eq!(response["error"]["code"], "resync_required");
    assert!(response["error"]["sequence"].as_u64().unwrap() > 0);
    assert!(bus.0.lock().unwrap().subscribers.is_empty());
}

#[test]
fn agent_wait_parks_on_the_app_loop_with_validated_state_and_timeout() {
    let _env = crate::persist::test_env("agent-wait-api");
    let root = crate::persist::ensure_config_dir();
    let path = root.join("agent-wait.sock");
    let lock = transport::acquire_server_startup_lock(&root).unwrap();
    let listener = bind_server(&path, &lock).unwrap();
    let (events, rx) = mpsc::channel();
    start_server(listener, events, new_bus());
    drop(lock);

    let client_path = path.clone();
    let client = thread::spawn(move || {
        let mut stream = transport::connect(&client_path).unwrap();
        writeln!(
            stream,
            "{}",
            json!({"id":"agent-wait-1","method":"agent.wait","params":{"pane":"7","statuses":["working","blocked"],"timeout_s":1.5}})
        )
        .unwrap();
        let mut response = String::new();
        BufReader::new(stream).read_line(&mut response).unwrap();
        response
    });
    let AppEvent::AgentWait {
        id,
        pane,
        states,
        timeout,
        reply,
        ..
    } = rx.recv().unwrap()
    else {
        panic!("agent.wait must park on the app loop");
    };
    assert_eq!(id, "agent-wait-1");
    assert_eq!(pane, "7");
    assert_eq!(states, vec!["working", "blocked"]);
    assert_eq!(timeout, Some(std::time::Duration::from_millis(1500)));
    reply
        .send(json!({"id":id,"result":{"type":"agent_wait","matched":true}}).to_string())
        .unwrap();
    assert!(client.join().unwrap().contains("\"matched\":true"));
}

#[test]
fn agent_wait_status_sets_are_nonempty_unique_and_known() {
    for state in ["idle", "working", "blocked", "done"] {
        assert_eq!(
            parse_agent_wait_states(&json!({"status":state})).unwrap(),
            vec![state]
        );
    }
    assert_eq!(
        parse_agent_wait_states(&json!({"statuses":["working","done"]})).unwrap(),
        vec!["working", "done"]
    );
    for invalid in [
        json!({}),
        json!({"statuses":[]}),
        json!({"statuses":["done","done"]}),
        json!({"statuses":["done",7]}),
        json!({"statuses":["unknown"]}),
        json!({"status":"done","statuses":["done"]}),
    ] {
        assert!(parse_agent_wait_states(&invalid).is_err(), "{invalid}");
    }
}

#[test]
fn invalid_agent_wait_requests_do_not_reach_the_app_loop() {
    // Keep the macOS Unix-domain socket below sockaddr_un::sun_path.
    let _env = crate::persist::test_env("aw-invalid");
    let root = crate::persist::ensure_config_dir();
    let path = root.join("wait.sock");
    let lock = transport::acquire_server_startup_lock(&root).unwrap();
    let listener = bind_server(&path, &lock).unwrap();
    let (events, rx) = mpsc::channel();
    start_server(listener, events, new_bus());
    drop(lock);

    let invalid = [
        json!({"pane":"7"}),
        json!({"pane":"7","status":"unknown"}),
        json!({"pane":"7","statuses":[]}),
        json!({"pane":"7","statuses":["done","done"]}),
        json!({"pane":"7","statuses":["done",7]}),
        json!({"pane":"7","status":"done","statuses":["done"]}),
        json!({"status":"done"}),
        json!({"pane":7,"status":"done"}),
        json!({"pane":"7","status":"done","timeout_s":3600.1}),
        json!({"pane":"7","status":"done","extra":true}),
    ];
    for (index, params) in invalid.into_iter().enumerate() {
        let mut client = transport::connect(&path).unwrap();
        writeln!(
            client,
            "{}",
            json!({"id":format!("invalid-{index}"),"method":"agent.wait","params":params})
        )
        .unwrap();
        let mut response = String::new();
        BufReader::new(client).read_line(&mut response).unwrap();
        let value: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(value["error"]["code"], "invalid_request", "{params}");
        assert!(
            matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "{params}"
        );
    }
}

#[test]
fn parked_wait_marks_cancellation_when_client_disconnects() {
    let _env = crate::persist::test_env("wait-disc");
    let root = crate::persist::ensure_config_dir();
    let path = root.join("w.sock");
    let lock = transport::acquire_server_startup_lock(&root).unwrap();
    let listener = bind_server(&path, &lock).unwrap();
    let (events, rx) = mpsc::channel();
    start_server(listener, events, new_bus());
    drop(lock);

    let mut client = transport::connect(&path).unwrap();
    writeln!(
        client,
        "{}",
        json!({"id":"disconnect","method":"agent.wait","params":{"pane":"7","status":"blocked"}})
    )
    .unwrap();
    drop(client);

    let AppEvent::AgentWait {
        cancelled, reply, ..
    } = rx.recv().unwrap()
    else {
        panic!("agent.wait must park on the app loop");
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !cancelled.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
        thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(cancelled.load(Ordering::Acquire));
    drop(reply);
}

#[test]
fn versioned_envelopes_reject_invalid_ids_and_normalize_null_params() {
    let _env = crate::persist::test_env("versioned-env");
    let root = crate::persist::ensure_config_dir();
    let path = root.join("v.sock");
    let lock = transport::acquire_server_startup_lock(&root).unwrap();
    let listener = bind_server(&path, &lock).unwrap();
    let (events, rx) = mpsc::channel();
    start_server(listener, events, new_bus());
    drop(lock);

    let mut invalid = transport::connect(&path).unwrap();
    writeln!(
        invalid,
        "{}",
        json!({"id":7,"method":"uhp.capabilities","params":{}})
    )
    .unwrap();
    let mut response = String::new();
    BufReader::new(invalid).read_line(&mut response).unwrap();
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["id"], "0");
    assert_eq!(response["error"]["code"], "invalid_request");
    assert!(
        rx.try_recv().is_err(),
        "invalid request reached the app loop"
    );

    let mut invalid = transport::connect(&path).unwrap();
    writeln!(
        invalid,
        "{}",
        json!({"id":"unicode-é","method":"workspace.list","params":{}})
    )
    .unwrap();
    let mut response = String::new();
    BufReader::new(invalid).read_line(&mut response).unwrap();
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["id"], "0");
    assert_eq!(response["error"]["code"], "invalid_request");
    assert!(
        rx.try_recv().is_err(),
        "unsafe request ID reached the app loop"
    );

    let client_path = path.clone();
    let client = thread::spawn(move || {
        let mut stream = transport::connect(&client_path).unwrap();
        writeln!(
            stream,
            "{}",
            json!({"id":"null-params","method":"uhp.capabilities","params":null})
        )
        .unwrap();
        let mut response = String::new();
        BufReader::new(stream).read_line(&mut response).unwrap();
        response
    });
    let AppEvent::Api(request) = rx.recv().unwrap() else {
        panic!("valid runtime request must reach the app loop");
    };
    assert_eq!(request.params, json!({}));
    request
        .reply
        .send(json!({"id":request.id,"result":{"type":"ok"}}).to_string())
        .unwrap();
    assert!(client.join().unwrap().contains("\"type\":\"ok\""));
}

#[test]
fn event_bus_sequences_filters_and_bounds_slow_consumers() {
    let bus = new_bus();
    let all = subscribe(&bus, EventFilter::All).unwrap();
    let terminal = subscribe(&bus, EventFilter::TerminalBackend).unwrap();
    assert_eq!(all.sequence, 0);

    assert_eq!(publish_event(&bus, "pane.created", json!({})), 1);
    assert_eq!(publish_event(&bus, "terminal.created", json!({})), 2);
    let first: Value = serde_json::from_str(&all.receiver.recv().unwrap()).unwrap();
    let second: Value = serde_json::from_str(&all.receiver.recv().unwrap()).unwrap();
    assert_eq!(first["sequence"], 1);
    assert_eq!(second["sequence"], 2);
    let filtered: Value = serde_json::from_str(&terminal.receiver.recv().unwrap()).unwrap();
    assert_eq!(filtered["event"], "terminal.created");

    let slow = subscribe(&bus, EventFilter::All).unwrap();
    for index in 0..=EVENT_QUEUE_CAPACITY {
        publish_event(&bus, "test.event", json!({"index":index}));
    }
    assert_eq!(slow.receiver.iter().count(), EVENT_QUEUE_CAPACITY);
    assert!(!slow.active.load(Ordering::Acquire));
    assert!(slow.overflow_sequence.load(Ordering::Acquire) > 0);
    let resync: Value = serde_json::from_str(&resync_event(
        EventFilter::TerminalBackend,
        slow.overflow_sequence.load(Ordering::Acquire),
    ))
    .unwrap();
    assert_eq!(resync["event"], "terminal.resync_required");
    assert_eq!(resync["data"]["reason"], "subscriber_overflow");
}

#[test]
fn event_bus_bounds_total_subscribers() {
    let bus = new_bus();
    let subscribers: Vec<_> = (0..MAX_EVENT_SUBSCRIBERS)
        .map(|_| subscribe(&bus, EventFilter::All).unwrap())
        .collect();
    assert_eq!(subscribers.len(), MAX_EVENT_SUBSCRIBERS);
    assert!(subscribe(&bus, EventFilter::All).is_none());
}

#[test]
fn event_replay_resumes_after_a_sequence_without_cloning_frames() {
    let bus = new_bus();
    let first = publish_event(&bus, "pane.changed", json!({"pane":"1"}));
    publish_event(&bus, "terminal.changed", json!({"terminal_id":"t1"}));
    let resumed = subscribe_from(&bus, EventFilter::All, Some(first)).unwrap();
    assert!(!resumed.resync_required);
    assert_eq!(resumed.replay.len(), 1);
    let event: Value = serde_json::from_str(&resumed.replay[0]).unwrap();
    assert_eq!(event["event"], "terminal.changed");

    let terminal = subscribe_from(&bus, EventFilter::TerminalBackend, Some(0)).unwrap();
    assert_eq!(terminal.replay.len(), 1);
    assert!(Arc::ptr_eq(&resumed.replay[0], &terminal.replay[0]));
}

#[test]
fn event_replay_requires_resync_after_the_bounded_window() {
    let bus = new_bus();
    for index in 0..=EVENT_REPLAY_CAPACITY {
        publish_event(&bus, "pane.changed", json!({"index":index}));
    }
    let resumed = subscribe_from(&bus, EventFilter::All, Some(0)).unwrap();
    assert!(resumed.resync_required);
    assert!(resumed.replay.is_empty());
}

#[test]
fn delegated_tokens_enforce_scope_and_can_be_revoked() {
    let created: Value = serde_json::from_str(
        &handle_auth_method(
            "create",
            "uhp.token.create",
            &json!({"scopes":["read"],"ttl_s":60}),
            None,
        )
        .unwrap(),
    )
    .unwrap();
    let secret = created["result"]["token"].as_str().unwrap();
    let token_id = created["result"]["id"].as_str().unwrap();
    assert!(authorize_request("workspace.get", Some(secret)).is_ok());
    assert!(authorize_request("automation.preview", Some(secret)).is_ok());
    assert_eq!(
        authorize_request("automation.create", Some(secret)),
        Err("auth token scope denied")
    );
    assert_eq!(
        authorize_request("workspace.close", Some(secret)),
        Err("auth token scope denied")
    );
    // Module secrets need the extensions scope; the listing hides them.
    assert!(authorize_request("module.settings.list", Some(secret)).is_ok());
    assert_eq!(
        authorize_request("module.settings.get", Some(secret)),
        Err("auth token scope denied")
    );
    handle_auth_method("revoke", "uhp.token.revoke", &json!({"id":token_id}), None).unwrap();
    assert_eq!(
        authorize_request("workspace.get", Some(secret)),
        Err("invalid or expired auth token")
    );

    let admin: Value = serde_json::from_str(
        &handle_auth_method(
            "admin",
            "uhp.token.create",
            &json!({"scopes":["admin"],"ttl_s":60}),
            None,
        )
        .unwrap(),
    )
    .unwrap();
    let admin_secret = admin["result"]["token"].as_str().unwrap();
    let caller = authorize_request("uhp.token.create", Some(admin_secret))
        .unwrap()
        .unwrap();
    let escalated: Value = serde_json::from_str(
        &handle_auth_method(
            "escalate",
            "uhp.token.create",
            &json!({"scopes":["all"],"ttl_s":60}),
            Some(&caller),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(escalated["error"]["code"], "forbidden");
    let delegated: Value = serde_json::from_str(
        &handle_auth_method(
            "delegate",
            "uhp.token.create",
            &json!({"scopes":["admin"],"ttl_s":60}),
            Some(&caller),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(delegated["result"]["scopes"], json!(["admin"]));
}
