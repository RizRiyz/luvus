use super::*;

const STAND_IN: &str = "LUVUS_TEST_UHP_HELPER";
const SECRET: &str = "0123456789abcdef0123456789abcdef";

/// Not a check: the process that stands in for a running `uhp access` helper.
/// It exits with 7 once its stdin closes, or ignores that for a minute.
#[test]
fn stand_in_helper() {
    match std::env::var(STAND_IN).as_deref() {
        Ok("obedient") => {
            let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
            std::process::exit(7);
        }
        Ok(_) => std::thread::sleep(Duration::from_secs(60)),
        Err(_) => {}
    }
}

fn helper(port: u16, token: &str) -> Helper {
    Helper {
        port,
        secret: SECRET.to_string(),
        token: token.to_string(),
    }
}

/// The start of every connection, as a real helper answers it.
pub(in crate::web) async fn prove_identity(stream: &mut tokio::io::BufReader<AsyncTcpStream>) {
    let line = read_line(stream, MAX_LINE_BYTES).await.unwrap();
    let proof = proof_for(&line);
    let written = stream.get_mut().write_all(proof.as_bytes()).await;
    written.unwrap();
}

fn proof_for(challenge: &str) -> String {
    let challenge: Value = serde_json::from_str(challenge).unwrap();
    let nonce = challenge["nonce"].as_str().unwrap();
    format!("{}\n", crate::uhp::identity::answer(SECRET, nonce))
}

fn spawn_stand_in(behavior: &str) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "web::uhp::tests::stand_in_helper"])
        .env(STAND_IN, behavior)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}

impl Inner {
    fn stand_in(port: u16, token: &str, allowed: &[&str]) -> Self {
        Self {
            child: spawn_stand_in("obedient"),
            helper: helper(port, token),
            authority: Authority {
                mode: "read_only".to_string(),
                scopes: vec!["read".to_string()],
                expires_at: None,
                expires_on_close: Some(true),
            },
            allowed: allowed.iter().map(ToString::to_string).collect(),
            session: "default".to_string(),
            control: false,
        }
    }
}

impl UhpAccess {
    /// Access through a `uhp access` gateway already listening on `port`.
    pub(in crate::web) fn connected_to(port: u16, allowed: &[&str]) -> Self {
        Self {
            inner: Mutex::new(Inner::stand_in(port, "old", allowed)),
            switching: tokio::sync::Mutex::new(()),
            lost: tokio::sync::Notify::new(),
        }
    }
}

/// After a server restart the bridge's token is unknown upstream. That
/// one answer starts a new helper and reaches the browser as retryable.
#[test]
fn only_a_lost_token_counts_as_a_server_restart() {
    let line =
        r#"{"id":"a","error":{"code":"forbidden","message":"invalid or expired auth token"}}"#;
    let error = response_result(line, "a").unwrap_err();
    assert!(is_token_lost(&error.code, &error.message));
    assert!(!is_token_lost("forbidden", "auth token scope denied"));
    assert!(!is_token_lost("unavailable", TOKEN_LOST));
}

/// The old helper keeps running here, so only the rejected token can wake the
/// supervisor. The browser hears `unavailable` until the new helper answers.
#[tokio::test]
async fn a_rejected_token_brings_a_new_helper() {
    const METHOD: &str = "uhp.capabilities";
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = tokio::io::BufReader::new(stream);
            prove_identity(&mut stream).await;
            let line = read_line(&mut stream, MAX_LINE_BYTES).await.unwrap();
            let asked: Value = serde_json::from_str(&line).unwrap();
            let answer = if asked["auth"] == "new" {
                json!({"id": asked["id"], "result": "restored"})
            } else {
                let error = json!({"code": "forbidden", "message": TOKEN_LOST});
                json!({"id": asked["id"], "error": error})
            };
            stream
                .get_mut()
                .write_all(format!("{answer}\n").as_bytes())
                .await
                .unwrap();
        }
    });
    let access = Arc::new(UhpAccess::connected_to(port, &[METHOD]));
    let supervised = Arc::clone(&access);
    tokio::spawn(async move {
        supervised
            .supervise_with(move |_, _, _| Ok(Inner::stand_in(port, "new", &[METHOD])))
            .await;
    });

    let first = access.request(METHOD, json!({}), "first").await;
    assert_eq!(first.unwrap_err().code, "unavailable");
    let restored = timeout(Duration::from_secs(20), async {
        loop {
            match access.request(METHOD, json!({}), "again").await {
                Ok(result) => break result,
                Err(error) => assert_eq!(error.code, "unavailable"),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the supervisor never replaced the helper");
    assert_eq!(restored, "restored");
}

/// A helper revokes its token when asked to stop, so it gets the time to.
#[test]
fn a_helper_is_asked_to_stop_before_it_is_killed() {
    let mut obedient = spawn_stand_in("obedient");
    terminate(&mut obedient);
    assert_eq!(obedient.wait().unwrap().code(), Some(7));

    let mut deaf = spawn_stand_in("deaf");
    let asked = Instant::now();
    terminate(&mut deaf);
    assert!(asked.elapsed() >= HELPER_STOP_GRACE);
    assert!(!deaf.wait().unwrap().success());
}

/// The bridge's runtime waits for blocking work when it stops, and the health
/// check would otherwise wait for an answer that never comes.
#[test]
fn stopping_the_bridge_does_not_wait_for_a_stalled_server() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _stalled = runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let access = Arc::new(UhpAccess::connected_to(port, &[]));
        access.lost.notify_one();
        tokio::spawn(access.supervise());
        listener.accept().await.unwrap().0.into_std().unwrap()
    });
    let stopped = Instant::now();
    drop(runtime);
    assert!(stopped.elapsed() < RESPONSE_TIMEOUT / 2);
}

/// Waiting in short steps must not lose the part of an answer that arrived.
#[test]
fn an_answer_that_arrives_in_pieces_is_read_whole() {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        let mut challenge = String::new();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        reader.read_line(&mut challenge).unwrap();
        stream.write_all(proof_for(&challenge).as_bytes()).unwrap();
        reader.read_line(&mut String::new()).unwrap();
        for piece in ["{\"id\":\"a\",", "\"result\":\"wh", "ole\"}\n"] {
            stream.write_all(piece.as_bytes()).unwrap();
            std::thread::sleep(STOP_POLL * 2);
        }
    });
    let wanted = AtomicBool::new(false);
    let answer = sync_request(&helper(port, "token"), "a", "ping", json!({}), &wanted);
    assert_eq!(answer.unwrap(), "whole");
    server.join().unwrap();
}

/// Once a helper is gone, any user of the machine can listen on its port. That
/// program must learn nothing, whatever it answers, and never be believed.
#[tokio::test]
async fn a_program_that_took_over_the_port_learns_nothing() {
    const METHOD: &str = "uhp.capabilities";
    let guesses = [
        json!({"type": "proof", "proof": "0".repeat(64)}).to_string(),
        json!({"id": "a", "result": "fake"}).to_string(),
        json!({"type": "paired", "token": "fake"}).to_string(),
        String::new(),
    ];
    for guess in guesses {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let impostor = tokio::spawn(async move {
            let mut heard = Vec::new();
            for _ in 0..4 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = tokio::io::BufReader::new(stream);
                heard.push(read_line(&mut stream, MAX_LINE_BYTES).await.unwrap());
                let answer = format!("{guess}\n");
                let _ = stream.get_mut().write_all(answer.as_bytes()).await;
                // Whatever else arrives before the bridge hangs up.
                heard.extend(read_line(&mut stream, MAX_LINE_BYTES).await);
            }
            heard
        });
        let access = UhpAccess::connected_to(port, &[METHOD]);
        let private = || json!({"text": "private"});

        let request = access.request(METHOD, private(), "a").await;
        assert_eq!(request.unwrap_err().code, "unavailable");
        let stream = access.open_stream(METHOD, private(), "a").await;
        assert_eq!(stream.unwrap_err().code, "unavailable");
        let blocking = tokio::task::spawn_blocking(move || {
            let helper = helper(port, "old");
            let wanted = AtomicBool::new(false);
            let asked = sync_request(&helper, "a", METHOD, private(), &wanted);
            (
                asked.is_err(),
                pair(&helper, "one-use-code", &wanted).is_err(),
            )
        });
        assert_eq!(blocking.await.unwrap(), (true, true));

        let heard = impostor.await.unwrap();
        assert_eq!(heard.len(), 4, "only the challenges: {heard:?}");
        for line in heard {
            let challenge: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(challenge["type"], "prove");
            assert_eq!(challenge.as_object().unwrap().len(), 2);
        }
    }
}

/// A helper refuses more connections than it can hold before it reads anything
/// from them. It still serves the others, so it must stay.
#[tokio::test]
async fn a_helper_with_no_free_connection_is_kept() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let refusal = json!({"id": null, "error": {"code": "unavailable"}});
            let _ = stream.write_all(format!("{refusal}\n").as_bytes()).await;
        }
    });
    let access = UhpAccess::connected_to(port, &[]);

    let refused = access.request("session.snapshot", json!({}), "a").await;
    assert_eq!(refused.unwrap_err().code, "unavailable");
    let reported = timeout(Duration::from_millis(50), access.lost.notified()).await;
    assert!(
        reported.is_err(),
        "a running helper is not reported as gone"
    );

    let replace = |_: String, _: bool, _: &AtomicBool| Ok(Inner::stand_in(1, "new", &[]));
    access.recover(replace).await.unwrap();
    assert_eq!(access.helper().token, "old");

    // Once it has exited, the first failed request reports it.
    drop(access.inner.lock().unwrap().child.stdin.take());
    while access.helper_running() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let refused = access.request("session.snapshot", json!({}), "a").await;
    assert_eq!(refused.unwrap_err().code, "unavailable");
    access.lost.notified().await;
    access.recover(replace).await.unwrap();
    assert_eq!(access.helper().token, "new");
}
