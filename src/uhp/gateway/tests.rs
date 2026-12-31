use super::*;
use interprocess::local_socket::traits::Listener as _;
use std::io::{BufReader, Write};

#[test]
fn a_frame_sent_one_byte_at_a_time_still_meets_its_deadline() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let sender = thread::spawn(move || {
        let mut stream = TcpStream::connect(address).unwrap();
        // Each byte arrives well inside any per-read timeout.
        for byte in b"{\"type\":\"pair\"".iter().cycle().take(80) {
            if stream.write_all(&[*byte]).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
    });
    let (stream, _) = listener.accept().unwrap();
    let mut reader = BufReader::new(stream);
    let started = Instant::now();
    let mut deadline = Deadline {
        reader: &mut reader,
        deadline: started + Duration::from_millis(300),
    };

    let result = crate::ipc::api::read_request_frame(&mut deadline);

    assert!(result.is_err());
    // Long before the sender stops after two seconds.
    assert!(started.elapsed() < Duration::from_millis(900));
    drop(reader);
    sender.join().unwrap();
}

#[test]
fn access_allowlist_separates_observation_from_control() {
    assert!(allowed_method(AccessMode::ReadOnly, "uhp.capabilities"));
    assert!(allowed_method(AccessMode::ReadOnly, "session.snapshot"));
    assert!(allowed_method(AccessMode::ReadOnly, "events.subscribe"));
    assert!(!allowed_method(AccessMode::ReadOnly, "workspace.focus"));
    assert!(allowed_method(AccessMode::ReadOnly, "module.settings.list"));
    for mode in [AccessMode::ReadOnly, AccessMode::Control] {
        assert!(
            !allowed_method(mode, "module.settings.get"),
            "secret module settings never leave through access"
        );
    }
    assert!(allowed_method(AccessMode::Control, "workspace.focus"));
    assert!(allowed_method(AccessMode::Control, "tab.focus"));
    assert!(allowed_method(AccessMode::Control, "pane.focus"));
    assert!(!allowed_method(AccessMode::ReadOnly, "pane.rename"));
    assert!(allowed_method(AccessMode::Control, "pane.rename"));
    assert!(allowed_method(AccessMode::Control, "agent.prompt"));
    assert!(allowed_method(AccessMode::Control, "agent.keys"));
    assert!(!allowed_method(AccessMode::ReadOnly, "agent.keys"));
    assert!(!allowed_method(AccessMode::ReadOnly, "automation.create"));
    assert!(!allowed_method(AccessMode::ReadOnly, "automation.rebind"));
    assert!(allowed_method(AccessMode::ReadOnly, "automation.health"));
    for method in [
        "automation.create",
        "automation.update",
        "automation.enable",
        "automation.disable",
        "automation.rebind",
        "automation.delete",
        "automation.run",
        "task.retry",
    ] {
        assert!(allowed_method(AccessMode::Control, method), "{method}");
    }
    assert!(allowed_method(
        AccessMode::ReadOnly,
        "terminal.backend.observe"
    ));
    assert!(!allowed_method(
        AccessMode::ReadOnly,
        "terminal.backend.control"
    ));
    assert!(allowed_method(
        AccessMode::Control,
        "terminal.backend.control"
    ));
    assert!(!allowed_method(AccessMode::Control, "pane.send_input"));
    assert!(!allowed_method(AccessMode::Control, "pane.run"));
    assert!(!allowed_method(AccessMode::Control, "pane.close"));
    for method in ["agent.name", "Pane.rename", "pane.rename.", "pane.rename "] {
        assert!(!allowed_method(AccessMode::Control, method), "{method}");
    }
    assert!(!allowed_method(AccessMode::Control, "agent.start"));
    assert!(!allowed_method(AccessMode::Control, "agent.fork"));
    assert!(!allowed_method(AccessMode::Control, "uhp.token.list"));
    assert!(!allowed_method(
        AccessMode::Control,
        "terminal.backend.type_literal"
    ));
}

#[test]
fn terminal_control_frames_are_strict_and_bounded() {
    assert!(valid_terminal_control_frame(
        r#"{"id":"input-1","action":"submit_text","params":{"text":"echo ok"}}"#
    ));
    assert!(valid_terminal_control_frame(
        r#"{"id":"paste-1","action":"paste_text","params":{"text":"first\nsecond"}}"#
    ));
    assert!(valid_terminal_control_frame(
        r#"{"id":"image-1","action":"paste_image","params":{"png_base64":"aGVsbA=="}}"#
    ));
    assert!(valid_terminal_control_frame(
        r#"{"id":"upload-1","action":"upload_start","params":{"name":"notes.txt","size":5}}"#
    ));
    assert!(valid_terminal_control_frame(
        r#"{"id":"upload-2","action":"upload_chunk","params":{"upload_id":"11111111111111111111111111111111","offset":0,"data_base64":"aGVsbG8="}}"#
    ));
    assert!(valid_terminal_control_frame(
        r#"{"id":"upload-3","action":"upload_finish","params":{"upload_id":"11111111111111111111111111111111"}}"#
    ));
    assert!(valid_terminal_control_frame(
        r#"{"id":"key-1","action":"send_key","params":{"key":"ctrl-c"}}"#
    ));
    assert!(valid_terminal_control_frame(
        r#"{"id":"key-2","action":"send_key","params":{"key":"ctrl-k"}}"#
    ));
    assert!(valid_terminal_control_frame(
        r#"{"id":"key-3","action":"send_key","params":{"key":"alt-d"}}"#
    ));
    for key in [
        "ctrl-a",
        "ctrl-z",
        "shift-enter",
        "ctrl-shift-left",
        "ctrl-space",
    ] {
        assert!(valid_terminal_control_frame(
            &serde_json::json!({"id":"key","action":"send_key","params":{"key":key}}).to_string()
        ));
    }
    assert!(valid_terminal_control_frame(
        r#"{"id":"key-4","action":"send_key","params":{"key":"ctrl-r"}}"#
    ));
    assert!(valid_terminal_control_frame(
        r#"{"id":"size-1","action":"set_viewport","params":{"cols":40,"rows":18}}"#
    ));
    assert!(!valid_terminal_control_frame(
        r#"{"id":"size-2","action":"set_viewport","params":{"cols":1,"rows":18}}"#
    ));
    assert!(!valid_terminal_control_frame(
        r#"{"id":"size-3","action":"set_viewport","params":{"cols":40,"rows":18,"pane_id":"7"}}"#
    ));
    assert!(!valid_terminal_control_frame(
        r#"{"id":"size-4","action":"set_viewport","params":{"cols":"40","rows":18}}"#
    ));
    assert!(!valid_terminal_control_frame(
        r#"{"id":"run-1","action":"pane.run","params":{"text":"id"}}"#
    ));
    assert!(!valid_terminal_control_frame(
        r#"{"id":"key-1","action":"send_key","params":{"key":"raw-bytes"}}"#
    ));
    assert!(!valid_terminal_control_frame(
        r#"{"id":"input-1","action":"submit_text","params":{"text":"ok","extra":true}}"#
    ));
}

#[test]
fn request_window_is_bounded_and_resets() {
    let start = Instant::now();
    let mut window = RateWindow {
        started: start,
        requests: 0,
    };
    for _ in 0..MAX_REQUESTS_PER_MINUTE {
        assert!(window.allow(start, MAX_REQUESTS_PER_MINUTE));
    }
    assert!(!window.allow(start, MAX_REQUESTS_PER_MINUTE));
    assert!(window.allow(start + Duration::from_secs(60), MAX_REQUESTS_PER_MINUTE));
}

#[test]
fn response_ids_must_match_exactly() {
    assert!(validate_response_id(r#"{"id":"one","result":{}}"#, &json!("one")).is_ok());
    assert!(validate_response_id(r#"{"id":"two","result":{}}"#, &json!("one")).is_err());
}

#[test]
fn stopping_gateway_drains_a_client_waiting_to_send_its_first_frame() {
    let pairing = Pairing::new(Duration::from_secs(60)).unwrap();
    let mut gateway = Gateway::start(
        PathBuf::from("target/test-state/uhp/no-server.sock"),
        "luv_tok_stop_test".to_string(),
        Some(4_000_000_000),
        "luv_upstream_stop_test".to_string(),
        pairing,
        AccessMode::ReadOnly,
    )
    .unwrap();
    let _waiting_client = TcpStream::connect(gateway.address()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while gateway.shared.active.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(gateway.shared.active.load(Ordering::Acquire), 1);

    let started = Instant::now();
    gateway.stop();

    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(gateway.shared.active.load(Ordering::Acquire), 0);
    assert!(gateway.accept_thread.is_none());
}

#[test]
fn gateway_pairs_once_and_denies_remote_mutation_before_local_ipc() {
    let pairing = Pairing::new(Duration::from_secs(60)).unwrap();
    let code = pairing.display_code().to_string();
    let token = "luv_tok_test_only".to_string();
    let mut gateway = Gateway::start(
        PathBuf::from("target/test-state/uhp/no-server.sock"),
        token.clone(),
        Some(4_000_000_000),
        token.clone(),
        pairing,
        AccessMode::ReadOnly,
    )
    .unwrap();

    let paired = exchange(gateway.address(), &json!({"type":"pair","code":code}));
    assert_eq!(paired["type"], "paired");
    assert_eq!(paired["token"], token);

    let replay = exchange(gateway.address(), &json!({"type":"pair","code":code}));
    assert_eq!(replay["error"]["code"], "forbidden");
    assert!(replay.get("token").is_none());

    let mutation = exchange(
        gateway.address(),
        &json!({"id":"1","method":"pane.send_input","params":{"pane":"1","text":"x"},"auth":token}),
    );
    assert_eq!(mutation["id"], "1");
    assert_eq!(mutation["error"]["code"], "forbidden");

    let rename = exchange(
        gateway.address(),
        &json!({"id":"rename","method":"pane.rename","params":{"pane":"1","name":"worker"},"auth":token}),
    );
    assert_eq!(rename["id"], "rename");
    assert_eq!(rename["error"]["code"], "forbidden");

    let omitted_auth = exchange(
        gateway.address(),
        &json!({"id":"2","method":"session.snapshot","params":{}}),
    );
    assert_eq!(omitted_auth["error"]["code"], "forbidden");
    gateway.stop();
}

/// Only a launcher that shares a secret gets an answer, and its request
/// follows on the connection that was proven.
#[test]
fn a_launcher_can_check_that_it_talks_to_its_own_gateway() {
    let ask = |secret: Option<&str>, nonce: &str| {
        let pairing = Pairing::new(Duration::from_secs(60)).unwrap();
        let code = pairing.display_code().to_string();
        let mut gateway = Gateway::start(
            PathBuf::from("target/test-state/uhp/no-server.sock"),
            "luv_tok_identity_test".to_string(),
            Some(4_000_000_000),
            "luv_upstream_identity_test".to_string(),
            pairing,
            AccessMode::ReadOnly,
        )
        .unwrap();
        if let Some(secret) = secret {
            gateway.identify_with(secret.to_string());
        }
        let mut stream = TcpStream::connect(gateway.address()).unwrap();
        writeln!(stream, "{}", identity::challenge(nonce)).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let proof = read_frame(&mut reader).unwrap();
        let _ = writeln!(stream, "{}", json!({"type":"pair","code":code}));
        let paired = read_frame(&mut reader).ok();
        gateway.stop();
        (proof, paired)
    };
    let secret = "0123456789abcdef0123456789abcdef";
    let nonce = "fedcba9876543210fedcba9876543210";

    let (proof, paired) = ask(Some(secret), nonce);
    assert_eq!(proof, identity::answer(secret, nonce));
    assert_eq!(paired.unwrap()["type"], "paired");

    for (secret, nonce) in [(None, nonce), (Some(secret), "short")] {
        let (refused, paired) = ask(secret, nonce);
        // An unanswered challenge is an ordinary frame without a token.
        assert_eq!(refused["error"]["code"], "forbidden");
        assert!(paired.is_none());
    }
}

#[test]
fn control_pairing_exposes_only_bounded_write_authority() {
    let pairing = Pairing::new(Duration::from_secs(60)).unwrap();
    let code = pairing.display_code().to_string();
    let token = "luv_tok_control_test".to_string();
    let mut gateway = Gateway::start(
        PathBuf::from("target/test-state/uhp/no-control-server.sock"),
        token.clone(),
        Some(4_000_000_000),
        token.clone(),
        pairing,
        AccessMode::Control,
    )
    .unwrap();

    let paired = exchange(gateway.address(), &json!({"type":"pair","code":code}));
    assert_eq!(
        paired["scopes"],
        json!(["read", "workspace", "agent", "terminal", "orchestration"])
    );

    // An allowlisted focus reaches the unavailable local endpoint. A raw
    // terminal write is denied before any local connection is attempted.
    let focus = exchange(
        gateway.address(),
        &json!({"id":"focus","method":"workspace.focus","params":{"workspace":0},"auth":token}),
    );
    assert_eq!(focus["error"]["code"], "unavailable");
    let rename = exchange(
        gateway.address(),
        &json!({"id":"rename","method":"pane.rename","params":{"pane":"1","name":"worker"},"auth":token}),
    );
    assert_eq!(rename["id"], "rename");
    assert_eq!(rename["error"]["code"], "unavailable");
    let terminal_write = exchange(
        gateway.address(),
        &json!({"id":"write","method":"pane.send_input","params":{"pane":"1","text":"x"},"auth":token}),
    );
    assert_eq!(terminal_write["error"]["code"], "forbidden");

    let one_shot_terminal_write = exchange(
        gateway.address(),
        &json!({"id":"write-2","method":"terminal.backend.type_literal","params":{
            "server_generation":"11111111111111111111111111111111",
            "terminal_id":"22222222222222222222222222222222",
            "pane_id":"1","text":"x"
        },"auth":token}),
    );
    assert_eq!(one_shot_terminal_write["error"]["code"], "forbidden");
    gateway.stop();
}

#[test]
fn terminal_control_stream_outlives_the_general_request_budget() {
    let _env = crate::persist::test_env("uhp-terminal-stream");
    let socket_path = crate::persist::ensure_config_dir().join("uhp-terminal.sock");
    let listener = crate::ipc::transport::bind(&socket_path).unwrap();
    let upstream_token = "luv_tok_upstream_test".to_string();
    let expected_upstream = upstream_token.clone();
    let local_server = thread::spawn(move || {
        let mut connection = BufReader::new(listener.accept().unwrap());
        let request = crate::ipc::api::read_response_frame(&mut connection).unwrap();
        let request: Value = serde_json::from_str(&request).unwrap();
        assert_eq!(request["method"], "terminal.backend.control");
        assert_eq!(request["auth"], expected_upstream);
        writeln!(
            connection.get_mut(),
            "{}",
            json!({"id":"terminal","result":{
                "type":"terminal_backend_stream","mode":"control"
            }})
        )
        .unwrap();
        writeln!(
            connection.get_mut(),
            "{}",
            json!({"event":"terminal.frame","sequence":1,"data":{
                "text":"ready","content_revision":1,"truncated":false
            }})
        )
        .unwrap();
        connection.get_mut().flush().unwrap();

        for index in 0..=MAX_REQUESTS_PER_MINUTE {
            let action = crate::ipc::api::read_response_frame(&mut connection).unwrap();
            let action: Value = serde_json::from_str(&action).unwrap();
            assert_eq!(action["action"], "submit_text");
            assert_eq!(action["params"]["text"], "x");
            writeln!(
                connection.get_mut(),
                "{}",
                json!({"id":format!("input-{index}"),"result":{
                    "type":"terminal_backend_action","state":"succeeded","dispatch":"queued"
                }})
            )
            .unwrap();
            connection.get_mut().flush().unwrap();
        }
    });

    let pairing = Pairing::new(Duration::from_secs(60)).unwrap();
    let code = pairing.display_code().to_string();
    let token = "luv_tok_stream_test".to_string();
    let mut gateway = Gateway::start(
        socket_path,
        token.clone(),
        None,
        upstream_token,
        pairing,
        AccessMode::Control,
    )
    .unwrap();
    let paired = exchange(gateway.address(), &json!({"type":"pair","code":code}));
    assert_eq!(paired["type"], "paired");
    assert_eq!(paired["expires_on_close"], true);
    assert!(paired.get("expires_at").is_none());

    let mut stream = TcpStream::connect(gateway.address()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    writeln!(
        stream,
        "{}",
        json!({
            "id":"terminal","method":"terminal.backend.control","params":{
                "server_generation":"11111111111111111111111111111111",
                "terminal_id":"22222222222222222222222222222222",
                "pane_id":"1","mode":"visible","lines":80,"ansi":false
            },"auth":token
        })
    )
    .unwrap();
    stream.flush().unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let response = crate::ipc::api::read_response_frame(&mut reader).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&response).unwrap()["result"]["type"],
        "terminal_backend_stream"
    );
    let frame = crate::ipc::api::read_response_frame(&mut reader).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&frame).unwrap()["data"]["text"],
        "ready"
    );
    for index in 0..=MAX_REQUESTS_PER_MINUTE {
        writeln!(
            stream,
            "{}",
            json!({"id":format!("input-{index}"),"action":"submit_text","params":{"text":"x"}})
        )
        .unwrap();
        stream.flush().unwrap();
        let action = crate::ipc::api::read_response_frame(&mut reader).unwrap();
        let action: Value = serde_json::from_str(&action).unwrap();
        assert_eq!(action["id"], format!("input-{index}"));
        assert_eq!(action["result"]["state"], "succeeded");
    }

    drop(stream);
    local_server.join().unwrap();
    gateway.stop();
}

#[test]
fn control_access_forwards_validated_agent_keys() {
    // Fail before starting an upstream accept if the RPC is still denied.
    assert!(allowed_method(AccessMode::Control, "agent.keys"));
    let _env = crate::persist::test_env("access-agent-keys");
    let path = crate::persist::ensure_config_dir().join("keys.sock");
    let listener = crate::ipc::transport::bind(&path).unwrap();
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    app.status.get_mut(&pane).unwrap().agent = "claude".into();
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_input_sender_for_test(input_tx);
    let token = "luv_tok_keys_test";
    let mut gateway = Gateway::start(
        path,
        token.into(),
        None,
        "upstream-keys-test".into(),
        Pairing::new(Duration::from_secs(60)).unwrap(),
        AccessMode::Control,
    )
    .unwrap();
    let relay = |app: &mut crate::app::App, params: Value| {
        let request = json!({"id":"keys","method":"agent.keys","params":params,"auth":token});
        thread::scope(|scope| {
            let address = gateway.address();
            let client = scope.spawn(move || exchange(address, &request));
            let mut local = BufReader::new(listener.accept().unwrap());
            let forwarded: Value =
                serde_json::from_str(&crate::ipc::api::read_response_frame(&mut local).unwrap())
                    .unwrap();
            assert_eq!(forwarded["auth"], "upstream-keys-test");
            let response = match app.dispatch("agent.keys", &forwarded["params"]) {
                Ok(result) => json!({"id":"keys","result":result}),
                Err((code, message)) => {
                    json!({"id":"keys","error":{"code":code,"message":message}})
                }
            };
            writeln!(local.get_mut(), "{response}").unwrap();
            local.get_mut().flush().unwrap();
            client.join().unwrap()
        })
    };
    for (keys, bytes) in [
        (json!(["ctrl+c"]), b"\x03".as_slice()),
        (json!(["esc"]), b"\x1b".as_slice()),
        (json!(["y", "🙂"]), "y🙂".as_bytes()),
        (
            json!(["up", "down", "left", "right"]),
            b"\x1b[A\x1b[B\x1b[D\x1b[C".as_slice(),
        ),
        (json!(["esc", "[", "Z"]), b"\x1b[Z".as_slice()),
        // Unlike the control stream's send_key, this RPC retains the
        // owner key grammar, including all ctrl+letter chords.
        (
            json!(["ctrl+z", "CTRL+X", "c-a"]),
            b"\x1a\x18\x01".as_slice(),
        ),
    ] {
        let response = relay(&mut app, json!({"target":pane.0.to_string(),"keys":keys}));
        assert_eq!(
            response["result"],
            json!({"type":"ok","pane":pane.0.to_string()})
        );
        let crate::terminal::pty::InputAction::Bytes(actual) = input_rx.recv().unwrap() else {
            panic!("keys must be one byte batch");
        };
        assert_eq!(actual, bytes);
        assert!(input_rx.try_recv().is_err());
    }
    for params in [
        json!({"target":pane.0.to_string(),"keys":[]}),
        json!({"target":pane.0.to_string(),"keys":"enter"}),
        json!({"target":pane.0.to_string(),"keys":["enter",7]}),
        json!({"target":pane.0.to_string(),"keys":["enter","invalid"]}),
        json!({"target":pane.0.to_string(),"keys":["enter"],"extra":true}),
        json!({"target":"missing-agent","keys":["enter"]}),
    ] {
        assert!(relay(&mut app, params).get("error").is_some());
        assert!(
            input_rx.try_recv().is_err(),
            "rejection must not queue a prefix"
        );
    }
    app.status.get_mut(&pane).unwrap().agent.clear();
    let params = json!({"target":pane.0.to_string(),"keys":["enter"]});
    assert_eq!(
        relay(&mut app, params.clone())["error"]["code"],
        "agent_not_ready"
    );
    assert!(input_rx.try_recv().is_err());
    app.status.get_mut(&pane).unwrap().agent = "claude".into();
    drop(input_rx);
    assert_eq!(relay(&mut app, params)["error"]["code"], "send_failed");
    gateway.stop();
}

#[test]
fn control_access_forwards_validated_pane_rename() {
    // Fail before starting an upstream accept if the RPC is still denied.
    assert!(allowed_method(AccessMode::Control, "pane.rename"));
    let _env = crate::persist::test_env("access-pane-rename");
    let path = crate::persist::ensure_config_dir().join("rename.sock");
    let listener = crate::ipc::transport::bind(&path).unwrap();
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let mut gateway = Gateway::start(
        path,
        "client".into(),
        None,
        "upstream-rename-test".into(),
        Pairing::new(Duration::from_secs(60)).unwrap(),
        AccessMode::Control,
    )
    .unwrap();
    let relay = |app: &mut crate::app::App, params: Value| {
        let request = json!({"id":"rename","method":"pane.rename","params":params,"auth":"client"});
        thread::scope(|scope| {
            let address = gateway.address();
            let client = scope.spawn(move || exchange(address, &request));
            let mut local = BufReader::new(listener.accept().unwrap());
            let forwarded: Value =
                serde_json::from_str(&crate::ipc::api::read_response_frame(&mut local).unwrap())
                    .unwrap();
            assert_eq!(forwarded["method"], "pane.rename");
            assert_eq!(forwarded["auth"], "upstream-rename-test");
            let response = match app.dispatch("pane.rename", &forwarded["params"]) {
                Ok(result) => json!({"id":"rename","result":result}),
                Err((code, message)) => {
                    json!({"id":"rename","error":{"code":code,"message":message}})
                }
            };
            writeln!(local.get_mut(), "{response}").unwrap();
            local.get_mut().flush().unwrap();
            client.join().unwrap()
        })
    };
    for (name, expected) in [
        ("worker", Some("worker")),
        ("  worker-2_a  ", Some("worker-2_a")),
        (
            "abcdefghijklmnopqrstuvwxyz0123_-",
            Some("abcdefghijklmnopqrstuvwxyz0123_-"),
        ),
        ("", None),
        ("  ", None),
    ] {
        let sequence = crate::ipc::api::current_sequence(&app.events);
        let result = relay(&mut app, json!({"pane":pane.0.to_string(),"name":name}));
        assert_eq!(
            result["result"],
            json!({
                "type":"pane_rename","pane":pane.0.to_string(),"name":expected
            })
        );
        assert_eq!(
            app.agent_names.get(expected.unwrap_or("")),
            expected.map(|_| &pane)
        );
        assert_eq!(app.agent_names.len(), usize::from(expected.is_some()));
        assert!(app.session_dirty);
        let events = crate::ipc::api::replayed_events_after(&app.events, sequence);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["event"], "pane.renamed");
        assert_eq!(
            events[0]["data"],
            json!({"pane":pane.0.to_string(),"name":expected})
        );
        assert_eq!(app.layout().focus, pane);
    }
    app.set_agent_name(pane, Some("original"));
    app.session_dirty = false;
    for (params, code) in [
        (json!({"pane":pane.0.to_string()}), "invalid_request"),
        (
            json!({"pane":pane.0.to_string(),"name":null}),
            "invalid_request",
        ),
        (
            json!({"pane":pane.0.to_string(),"name":7}),
            "invalid_request",
        ),
        (
            json!({"pane":pane.0.to_string(),"name":"Bad"}),
            "invalid_request",
        ),
        (
            json!({"pane":pane.0.to_string(),"name":"bad name"}),
            "invalid_request",
        ),
        (
            json!({"pane":pane.0.to_string(),"name":"a".repeat(33)}),
            "invalid_request",
        ),
        (
            json!({"pane":pane.0.to_string(),"name":"worker","extra":true}),
            "invalid_request",
        ),
        (json!({"pane":"4294967295","name":"worker"}), "not_found"),
    ] {
        let before = app.agent_names.clone();
        let sequence = crate::ipc::api::current_sequence(&app.events);
        let result = relay(&mut app, params.clone());
        assert_eq!(result["error"]["code"], code, "{params}: {result}");
        assert_eq!(app.agent_names, before);
        assert_eq!(crate::ipc::api::current_sequence(&app.events), sequence);
        assert!(!app.session_dirty);
        assert_eq!(app.layout().focus, pane);
    }

    // Reusing an alias transfers it, just as it does on the owner endpoint.
    let split = app.dispatch("pane.split", &json!({})).unwrap();
    let second = crate::ids::PaneId(split["pane"].as_str().unwrap().parse().unwrap());
    assert_ne!(second, pane);
    let first = relay(&mut app, json!({"pane":pane.0.to_string(),"name":"shared"}));
    assert_eq!(first["result"]["name"], "shared");
    assert_eq!(app.agent_name_for(pane), Some("shared"));
    assert_eq!(app.agent_name_for(second), None);
    let sequence = crate::ipc::api::current_sequence(&app.events);
    app.session_dirty = false;
    let transferred = relay(
        &mut app,
        json!({"pane":second.0.to_string(),"name":"shared"}),
    );
    assert_eq!(
        transferred["result"],
        json!({"type":"pane_rename","pane":second.0.to_string(),"name":"shared"})
    );
    assert_eq!(app.agent_name_for(pane), None);
    assert_eq!(app.agent_name_for(second), Some("shared"));
    assert_eq!(app.agent_names.len(), 1);
    assert!(app.session_dirty);
    let events = crate::ipc::api::replayed_events_after(&app.events, sequence);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event"], "pane.renamed");
    assert_eq!(
        events[0]["data"],
        json!({"pane":second.0.to_string(),"name":"shared"})
    );
    gateway.stop();
}

#[test]
fn access_keys_rejections_never_admit_input() {
    let _env = crate::persist::test_env("access-keys-denied");
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_input_sender_for_test(input_tx);
    for (mode, expiry, auth, methods) in [
        (AccessMode::ReadOnly, None, "client", vec!["agent.keys"]),
        (AccessMode::Control, None, "wrong", vec!["agent.keys"]),
        (AccessMode::Control, Some(1), "client", vec!["agent.keys"]),
        (
            AccessMode::Control,
            None,
            "client",
            vec![
                "agent.key",
                "Agent.keys",
                "agent.keys.",
                "agent.keys ",
                "agent.send",
                "agent.start",
                "agent.fork",
                "pane.send_input",
                "pane.run",
                "pane.close",
                "terminal.backend.type_literal",
                "terminal.backend.paste_text",
                "terminal.backend.submit_text",
                "terminal.backend.send_key",
                "uhp.token.list",
                "uhp.token.create",
                "uhp.token.revoke",
            ],
        ),
    ] {
        // No listener exists: forbidden, rather than unavailable, proves
        // the gateway rejects before connecting to an upstream writer.
        let mut gateway = Gateway::start(
            crate::persist::ensure_config_dir().join("no-upstream.sock"),
            "client".into(),
            expiry,
            "upstream".into(),
            Pairing::new(Duration::from_secs(60)).unwrap(),
            mode,
        )
        .unwrap();
        for method in methods {
            let response = exchange(
                gateway.address(),
                &json!({
                    "id":"denied","method":method,"params":{"target":pane.0.to_string(),"keys":["enter"]},"auth":auth
                }),
            );
            assert_eq!(response["error"]["code"], "forbidden", "{method}");
            assert!(input_rx.try_recv().is_err());
        }
        gateway.stop();
    }
}

/// Relay one injected owner reply while proving capabilities never enqueue input.
fn capabilities_reply(mode: AccessMode, response: impl ToString) -> Value {
    let response = response.to_string();
    let _env = crate::persist::test_env("access-capabilities");
    let path = crate::persist::ensure_config_dir().join("capabilities.sock");
    let listener = crate::ipc::transport::bind(&path).unwrap();
    let (tx, _rx) = std::sync::mpsc::channel();
    let mut app = crate::app::App::new(80, 24, tx).unwrap();
    let pane = app.layout().focus;
    let (input_tx, input_rx) = std::sync::mpsc::channel();
    app.panes
        .get_mut(&pane)
        .unwrap()
        .replace_input_sender_for_test(input_tx);
    let owner = app.dispatch("uhp.capabilities", &json!({})).unwrap();
    assert!(
        owner.get("access").is_none(),
        "owner endpoint must stay unprojected"
    );
    let mut gateway = Gateway::start(
        path,
        "client".into(),
        None,
        "upstream".into(),
        Pairing::new(Duration::from_secs(60)).unwrap(),
        mode,
    )
    .unwrap();
    let result = thread::scope(|scope| {
        let address = gateway.address();
        let client = scope.spawn(move || {
            exchange(
                address,
                &json!({"id":"caps","method":"uhp.capabilities","params":{},"auth":"client"}),
            )
        });
        let mut local = BufReader::new(listener.accept().unwrap());
        let request: Value =
            serde_json::from_str(&crate::ipc::api::read_response_frame(&mut local).unwrap())
                .unwrap();
        assert_eq!(request["auth"], "upstream");
        assert_eq!(
            app.dispatch(request["method"].as_str().unwrap(), &request["params"])
                .unwrap(),
            owner
        );
        writeln!(local.get_mut(), "{response}").unwrap();
        local.get_mut().flush().unwrap();
        client.join().unwrap()
    });
    gateway.stop();
    assert_eq!(gateway.shared.active.load(Ordering::Acquire), 0);
    assert!(gateway.shared.connections.lock().unwrap().is_empty());
    assert!(
        input_rx.try_recv().is_err(),
        "capabilities failure/success must leave input queue EMPTY"
    );
    assert_eq!(app.layout().focus, pane);
    assert!(app
        .dispatch("uhp.capabilities", &json!({}))
        .unwrap()
        .get("access")
        .is_none());
    result
}

/// Effective methods follow every compiled predicate entry without changing the owner catalog.
#[test]
fn access_capabilities_expose_only_effective_methods() {
    for mode in [AccessMode::ReadOnly, AccessMode::Control] {
        let mut owner = crate::api::capabilities::capabilities(0);
        owner["future_field"] = json!({"keep":true});
        owner["methods"]
            .as_array_mut()
            .unwrap()
            .push(json!("future.read"));
        let response = capabilities_reply(mode, json!({"id":"caps","result":owner}));
        let access = &response["result"]["access"];
        assert!(
            access.is_object(),
            "Access capabilities must expose effective permissions"
        );
        let expected: Vec<_> = crate::api::capabilities::METHODS
            .iter()
            .copied()
            .filter(|method| allowed_method(mode, method))
            .collect();
        assert_eq!(access["allowed_methods"], json!(expected));
        assert_eq!(
            access["mode"],
            if mode == AccessMode::Control {
                "control"
            } else {
                "read_only"
            }
        );
        assert_eq!(
            access["limits"],
            json!({"connections":16,"requests_per_minute":120})
        );
        assert_eq!(access.as_object().unwrap().len(), 3);
        assert_eq!(
            expected.contains(&"agent.keys"),
            mode == AccessMode::Control
        );
        assert_eq!(
            expected.contains(&"pane.rename"),
            mode == AccessMode::Control
        );
        assert_eq!(
            expected.contains(&"automation.create"),
            mode == AccessMode::Control
        );
        assert!(!expected.contains(&"terminal.backend.type_literal"));
        assert!(!expected.contains(&"uhp.token.list"));
        let mut unprojected = response["result"].clone();
        unprojected.as_object_mut().unwrap().remove("access");
        assert_eq!(unprojected, owner);
    }
    let response = capabilities_reply(
        AccessMode::Control,
        json!({"id":"caps","result":{
        "type":"uhp_capabilities","methods":["uhp.capabilities","future.read"]}}),
    );
    assert_eq!(
        response["result"]["access"]["allowed_methods"],
        json!(["uhp.capabilities"])
    );
}

#[test]
fn machine_access_is_explicit_and_capability_projected() {
    assert!(!allowed_method_with_machines(
        AccessMode::Control,
        "machine.add",
        false
    ));
    assert!(allowed_method_with_machines(
        AccessMode::ReadOnly,
        "machine.list",
        true
    ));
    assert!(!allowed_method_with_machines(
        AccessMode::ReadOnly,
        "machine.add",
        true
    ));
    assert!(allowed_method_with_machines(
        AccessMode::Control,
        "machine.add",
        true
    ));

    let owner = json!({"id":"caps","result":crate::api::capabilities::capabilities(0)});
    let projected = project_access_capabilities_with_machines(
        &owner.to_string(),
        &json!("caps"),
        AccessMode::Control,
        true,
    )
    .unwrap();
    let projected: Value = serde_json::from_str(&projected).unwrap();
    assert!(projected["result"]["authorization"]["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|scope| scope == "machine"));
    assert!(!owner["result"]["authorization"]["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|scope| scope == "machine"));
    assert!(projected["result"]["methods"]
        .as_array()
        .unwrap()
        .iter()
        .any(|method| method == "machine.list"));
    assert!(projected["result"]["access"]["allowed_methods"]
        .as_array()
        .unwrap()
        .iter()
        .any(|method| method == "machine.add"));
}

#[test]
fn machine_gateway_mutates_only_with_control_and_catalog_revision() {
    let _env = crate::persist::test_env("uhp-machine-gateway");
    let pairing = Pairing::new(Duration::from_secs(60)).unwrap();
    let code = pairing.display_code().to_string();
    let token = "luv_tok_machine_test".to_string();
    let mut gateway = Gateway::start_with_machines(
        PathBuf::from("target/test-state/uhp/no-machine-server.sock"),
        token.clone(),
        Some(4_000_000_000),
        "unused-upstream".to_string(),
        pairing,
        AccessMode::Control,
        true,
    )
    .unwrap();
    let paired = exchange(gateway.address(), &json!({"type":"pair","code":code}));
    assert!(paired["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|scope| scope == "machine"));

    let added = exchange(
        gateway.address(),
        &json!({"id":"add","method":"machine.add","params":{
            "id":"build","host":"dev@build","enabled":false,"if_revision":0
        },"auth":token}),
    );
    assert_eq!(added["result"]["revision"], 1);
    assert!(added["result"]["machine"].get("destination").is_none());
    assert!(added["result"]["machine"].get("remote_binary").is_none());

    let stale = exchange(
        gateway.address(),
        &json!({"id":"stale","method":"machine.disable","params":{
            "id":"build","if_revision":0
        },"auth":token}),
    );
    assert!(stale["error"]["message"]
        .as_str()
        .unwrap()
        .contains("revision conflict"));
    let private = exchange(
        gateway.address(),
        &json!({
            "id":"private","method":"machine.get",
            "params":{"id":"/private/secret-host"},"auth":token
        }),
    );
    assert_eq!(private["error"]["code"], "invalid_request");
    assert!(!private.to_string().contains("secret-host"));
    gateway.stop();
}

/// Malformed, mismatched and oversized owner replies fail closed with clean connections/input.
#[test]
fn access_capabilities_reject_invalid_owner_replies() {
    let mut cases = vec![
        json!({"id":"other","result":{"type":"uhp_capabilities","methods":["uhp.capabilities"]}}),
        json!({"id":"caps"}),
        json!({"id":"caps","result":null}),
        json!({"id":"caps","result":[]}),
        json!({"id":"caps","result":{"type":"ok"}}),
        json!({"id":"caps","result":{"type":"uhp_capabilities"}}),
        json!({"id":"caps","result":{"type":"uhp_capabilities","methods":"uhp.capabilities"}}),
        json!({"id":"caps","result":{"type":"uhp_capabilities","methods":["uhp.capabilities",7]}}),
        json!({"id":"caps","result":{"type":"uhp_capabilities","methods":[]}}),
        json!({"id":"caps","result":{"type":"uhp_capabilities","methods":[""]}}),
        json!({"id":"caps","result":{"type":"uhp_capabilities","methods":["future.read"]}}),
        json!({"id":"caps","error":{}}),
        json!({"id":"caps","error":{"code":"denied","message":"no"},"result":{}}),
    ];
    let mut large = json!({"id":"caps","result":{"type":"uhp_capabilities","methods":["uhp.capabilities"],"padding":""}});
    let padding = crate::terminal::backend::MAX_FRAME_BYTES - large.to_string().len() - 1;
    large["result"]["padding"] = json!("x".repeat(padding));
    assert_eq!(
        large.to_string().len() + 1,
        crate::terminal::backend::MAX_FRAME_BYTES
    );
    cases.push(large);
    let malformed = capabilities_reply(AccessMode::Control, "{");
    assert_eq!(malformed["id"], "caps");
    assert_eq!(malformed["error"]["code"], "unavailable");
    for response in cases {
        let result = capabilities_reply(AccessMode::Control, response);
        assert_eq!(result["id"], "caps");
        assert_eq!(result["error"]["code"], "unavailable");
        assert!(result.get("result").is_none());
    }
}

/// Projection accepts the exact newline-inclusive frame limit and rejects one extra byte.
#[test]
fn access_capabilities_respect_projected_frame_boundary() {
    let mut owner = json!({"id":"caps","result":{"type":"uhp_capabilities",
        "methods":["uhp.capabilities"],"padding":""}});
    let projected =
        project_access_capabilities(&owner.to_string(), &json!("caps"), AccessMode::Control)
            .unwrap();
    let padding = crate::terminal::backend::MAX_FRAME_BYTES - projected.len() - 1;
    owner["result"]["padding"] = json!("x".repeat(padding));
    let result = capabilities_reply(AccessMode::Control, owner.clone());
    assert_eq!(
        result.to_string().len() + 1,
        crate::terminal::backend::MAX_FRAME_BYTES
    );
    assert!(result["result"]["access"].is_object());
    owner["result"]["padding"] = json!("x".repeat(padding + 1));
    assert_eq!(
        capabilities_reply(AccessMode::Control, owner)["error"]["code"],
        "unavailable"
    );
}

/// Structured owner errors retain their original identity and payload.
#[test]
fn access_capabilities_preserve_owner_errors() {
    let error = json!({"id":"caps","error":{"code":"forbidden","message":"fixture","future":true}});
    assert_eq!(
        capabilities_reply(AccessMode::ReadOnly, error.clone()),
        error
    );
}

fn exchange(address: SocketAddr, request: &Value) -> Value {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    writeln!(stream, "{request}").unwrap();
    stream.flush().unwrap();
    let line = crate::ipc::api::read_response_frame(&mut BufReader::new(stream)).unwrap();
    serde_json::from_str(&line).unwrap()
}
