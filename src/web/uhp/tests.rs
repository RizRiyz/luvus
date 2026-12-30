use super::*;

const STAND_IN: &str = "LUVUS_TEST_UHP_HELPER";

/// Not a check: the process that stands in for a running `uhp access` helper.
#[test]
fn stand_in_helper() {
    if std::env::var_os(STAND_IN).is_some() {
        std::thread::sleep(Duration::from_secs(60));
    }
}

impl Inner {
    fn stand_in(port: u16, token: &str, allowed: &[&str]) -> Self {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "web::uhp::tests::stand_in_helper"])
            .env(STAND_IN, "1")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        Self {
            child,
            port,
            token: token.to_string(),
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
            .supervise_with(move |_, _| Ok(Inner::stand_in(port, "new", &[METHOD])))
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
#[cfg(unix)]
#[test]
fn a_helper_is_asked_to_stop_before_it_is_killed() {
    use std::os::unix::process::ExitStatusExt;

    let stop = |on_term: &str| {
        let mut child = Command::new("sh")
            .args([
                "-c",
                &format!("trap '{on_term}' TERM; echo; while :; do sleep 0.05; done"),
            ])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // The trap is set once the shell has printed its line.
        BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut String::new())
            .unwrap();
        terminate(&mut child);
        child.wait().unwrap()
    };
    assert_eq!(stop("exit 7").code(), Some(7));
    assert_eq!(stop("").signal(), Some(libc::SIGKILL));
}
