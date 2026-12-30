use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream as AsyncTcpStream;
use tokio::time::timeout;

const DESCRIPTOR_TIMEOUT: Duration = Duration::from_secs(8);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_LINE_BYTES: usize = 2 * 1024 * 1024;
/// How often the supervisor checks that the `uhp access` helper is running.
const HELPER_POLL: Duration = Duration::from_secs(2);
const MAX_RECOVERY_BACKOFF: Duration = Duration::from_secs(30);
/// How often blocking work checks whether it is still wanted.
const STOP_POLL: Duration = Duration::from_millis(100);
/// How long a helper may take to revoke its token before it is killed.
const HELPER_STOP_GRACE: Duration = Duration::from_secs(2);
/// What the Luvus server answers to a token it does not know, as it does to
/// this bridge's delegated token once the server has restarted.
const TOKEN_LOST: &str = "invalid or expired auth token";
const RECONNECTING: &str = "Luvus server restarted; reconnecting";

#[derive(Clone, Debug, Deserialize)]
pub(super) struct Authority {
    pub mode: String,
    pub scopes: Vec<String>,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub expires_on_close: Option<bool>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub(super) struct BrowserSession {
    pub name: String,
    pub default: bool,
    pub running: bool,
}

#[derive(Debug)]
pub(super) struct UhpError {
    pub code: String,
    pub message: String,
}

impl UhpError {
    fn unavailable(message: impl Into<String>) -> Self {
        Self {
            code: "unavailable".to_string(),
            message: message.into(),
        }
    }

    fn coded(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for UhpError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for UhpError {}

pub(super) struct UhpAccess {
    inner: Mutex<Inner>,
    switching: tokio::sync::Mutex<()>,
    /// Wakes [`Self::supervise`] when the server rejects this bridge's token.
    lost: tokio::sync::Notify,
}

/// Ends blocking work once the future waiting for it is dropped. Without it,
/// stopping the bridge would wait until a stalled server times out.
#[derive(Default)]
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Where the helper listens, and what to exchange with it.
#[derive(Clone)]
struct Helper {
    port: u16,
    /// Proves that the listener is the helper. See [`crate::uhp::identity`].
    secret: String,
    token: String,
}

struct Inner {
    child: Child,
    helper: Helper,
    authority: Authority,
    allowed: HashSet<String>,
    session: String,
    control: bool,
}

#[derive(Deserialize)]
struct Descriptor {
    #[serde(rename = "type")]
    kind: String,
    protocol: Protocol,
    endpoint: Endpoint,
    pairing: Pairing,
    authority: Authority,
}

#[derive(Deserialize)]
struct Protocol {
    name: String,
    major: u64,
}

#[derive(Deserialize)]
struct Endpoint {
    transport: String,
    host: String,
    port: u16,
    framing: String,
}

#[derive(Deserialize)]
struct Pairing {
    #[serde(rename = "type")]
    kind: String,
    code: String,
}

impl UhpAccess {
    pub fn start(session: String, control: bool) -> Result<Self, UhpError> {
        Ok(Self {
            inner: Mutex::new(start_child(session, control, &AtomicBool::new(false))?),
            switching: tokio::sync::Mutex::new(()),
            lost: tokio::sync::Notify::new(),
        })
    }

    /// Keep this bridge's UHP authority working across Luvus server restarts.
    /// A restarted server forgets the delegated token, and a helper that exits
    /// takes its endpoint along; either way a new `uhp access` helper replaces
    /// the old one, retried with backoff while the server is down. Browser
    /// tickets live in the bridge, so paired browsers stay paired and their
    /// tabs reconnect on their own.
    pub async fn supervise(self: Arc<Self>) {
        self.supervise_with(start_child).await;
    }

    async fn supervise_with(
        &self,
        start: impl Fn(String, bool, &AtomicBool) -> Result<Inner, UhpError> + Copy + Send + 'static,
    ) {
        loop {
            tokio::select! {
                () = self.lost.notified() => {}
                () = tokio::time::sleep(HELPER_POLL) => {
                    if self.helper_running() {
                        continue;
                    }
                }
            }
            let mut backoff = Duration::from_secs(1);
            while let Err(error) = self.recover(start).await {
                eprintln!(
                    "Luvus Web: cannot restore UHP access yet ({error}); retrying in {}s.",
                    backoff.as_secs()
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_RECOVERY_BACKOFF);
            }
        }
    }

    fn helper_running(&self) -> bool {
        let mut inner = self.inner.lock().expect("web UHP state poisoned");
        matches!(inner.child.try_wait(), Ok(None))
    }

    /// Replace the helper if it has exited or the server no longer knows its
    /// token. Any other failure passes on its own, such as a helper with all
    /// its connections in use: replacing that one would close every open tab's
    /// streams. A report can also come from a request that used a helper
    /// already replaced.
    async fn recover(
        &self,
        start: impl FnOnce(String, bool, &AtomicBool) -> Result<Inner, UhpError> + Send + 'static,
    ) -> Result<(), UhpError> {
        let _switch = self.switching.lock().await;
        let (session, control, helper, running) = {
            let mut inner = self.inner.lock().expect("web UHP state poisoned");
            let running = matches!(inner.child.try_wait(), Ok(None));
            (
                inner.session.clone(),
                inner.control,
                inner.helper.clone(),
                running,
            )
        };
        let stop = StopOnDrop::default();
        let stopped = Arc::clone(&stop.0);
        let next = tokio::task::spawn_blocking(move || {
            let usable = running
                && !sync_request(
                    &helper,
                    "native-web-health",
                    "uhp.capabilities",
                    json!({}),
                    &stopped,
                )
                .is_err_and(|error| is_token_lost(&error.code, &error.message));
            if usable || stopped.load(Ordering::Relaxed) {
                return Ok(None);
            }
            start(session, control, &stopped).map(Some)
        })
        .await
        .map_err(|error| UhpError::unavailable(error.to_string()))??;
        if let Some(next) = next {
            self.replace_helper(next);
            eprintln!("Luvus Web: UHP access restored.");
        }
        Ok(())
    }

    /// Whether the server rejected this bridge's token, waking the supervisor
    /// if so. The browser must then hear `unavailable` and retry: `forbidden`
    /// would make it stop and ask to pair again.
    fn token_lost(&self, code: &str, message: &str) -> bool {
        let lost = is_token_lost(code, message);
        if lost {
            self.lost.notify_one();
        }
        lost
    }

    /// The error of a stream acknowledgement, as the browser should see it.
    pub fn browser_error(&self, error: Option<&Value>) -> Option<Value> {
        let error = error?;
        let field = |name| error.get(name).and_then(Value::as_str).unwrap_or("");
        if self.token_lost(field("code"), field("message")) {
            return Some(json!({"code": "unavailable", "message": RECONNECTING}));
        }
        Some(error.clone())
    }

    pub fn authority(&self) -> Authority {
        self.inner
            .lock()
            .expect("web UHP state poisoned")
            .authority
            .clone()
    }

    pub fn method_allowed(&self, method: &str) -> bool {
        self.inner
            .lock()
            .expect("web UHP state poisoned")
            .allowed
            .contains(method)
    }

    pub async fn request(&self, method: &str, params: Value, id: &str) -> Result<Value, UhpError> {
        let mut stream = self.send(method, params, id).await?;
        stream
            .shutdown()
            .await
            .map_err(|error| UhpError::unavailable(error.to_string()))?;
        let mut reader = tokio::io::BufReader::new(stream);
        let line = timeout(RESPONSE_TIMEOUT, read_line(&mut reader, MAX_LINE_BYTES))
            .await
            .map_err(|_| UhpError::unavailable("upstream response timed out"))?
            .map_err(|error| UhpError::unavailable(error.to_string()))?;
        response_result(&line, id).map_err(|error| {
            if self.token_lost(&error.code, &error.message) {
                UhpError::unavailable(RECONNECTING)
            } else {
                error
            }
        })
    }

    pub async fn open_stream(
        &self,
        method: &str,
        params: Value,
        id: &str,
    ) -> Result<AsyncTcpStream, UhpError> {
        self.send(method, params, id).await
    }

    /// Send one request to the helper, once it has proven that it is the
    /// helper. A dead helper's port can already belong to someone else.
    async fn send(
        &self,
        method: &str,
        params: Value,
        id: &str,
    ) -> Result<AsyncTcpStream, UhpError> {
        let helper = self.helper();
        let mut stream = timeout(CONNECT_TIMEOUT, connect(&helper))
            .await
            .map_err(|_| UhpError::unavailable("upstream connection timed out"))?
            .inspect_err(|_| {
                if !self.helper_running() {
                    self.lost.notify_one();
                }
            })?;
        let frame = json!({"id": id, "method": method, "params": params, "auth": helper.token});
        stream
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .map_err(|error| UhpError::unavailable(error.to_string()))?;
        Ok(stream)
    }

    pub async fn sessions(&self) -> Result<Vec<BrowserSession>, UhpError> {
        tokio::task::spawn_blocking(|| {
            crate::session::list_sessions()
                .map(|sessions| {
                    sessions
                        .into_iter()
                        .map(|session| BrowserSession {
                            name: session.name,
                            default: session.default,
                            running: session.running,
                        })
                        .collect()
                })
                .map_err(|error| UhpError::unavailable(error.to_string()))
        })
        .await
        .map_err(|error| UhpError::unavailable(error.to_string()))?
    }

    pub async fn switch_session(
        self: &Arc<Self>,
        name: String,
    ) -> Result<BrowserSession, UhpError> {
        let _switch = self.switching.lock().await;
        crate::session::validate_name(&name)
            .map_err(|message| UhpError::coded("invalid_params", message))?;
        let mut target = self
            .sessions()
            .await?
            .into_iter()
            .find(|session| session.name == name)
            .ok_or_else(|| UhpError::coded("not_found", "Unknown Luvus session"))?;
        let control = self.inner.lock().expect("web UHP state poisoned").control;
        if !target.running {
            if !control {
                return Err(UhpError::coded(
                    "forbidden",
                    "Starting a stopped session requires web control",
                ));
            }
            let start_name = crate::session::parse_target_name(&name)
                .map_err(|message| UhpError::coded("invalid_params", message))?;
            target = tokio::task::spawn_blocking(move || {
                crate::session::start_session(start_name.as_deref())
                    .map(|session| BrowserSession {
                        name: session.name,
                        default: session.default,
                        running: session.running,
                    })
                    .map_err(UhpError::unavailable)
            })
            .await
            .map_err(|error| UhpError::unavailable(error.to_string()))??;
        }

        let current = self
            .inner
            .lock()
            .expect("web UHP state poisoned")
            .session
            .clone();
        if current == name {
            return Ok(target);
        }
        let next_name = name.clone();
        let stop = StopOnDrop::default();
        let stopped = Arc::clone(&stop.0);
        let next = tokio::task::spawn_blocking(move || start_child(next_name, control, &stopped))
            .await
            .map_err(|error| UhpError::unavailable(error.to_string()))??;
        self.replace_helper(next);
        Ok(target)
    }

    /// Stopping the old helper can take a moment, so it happens off the
    /// bridge's only async thread and without holding the lock.
    fn replace_helper(&self, next: Inner) {
        let old = std::mem::replace(
            &mut *self.inner.lock().expect("web UHP state poisoned"),
            next,
        );
        tokio::task::spawn_blocking(move || drop(old));
    }

    fn helper(&self) -> Helper {
        self.inner
            .lock()
            .expect("web UHP state poisoned")
            .helper
            .clone()
    }
}

impl Drop for Inner {
    /// Stop the helper however it is let go, including one the supervisor
    /// started while the bridge was shutting down.
    fn drop(&mut self) {
        terminate(&mut self.child);
    }
}

fn start_child(session: String, control: bool, stop: &AtomicBool) -> Result<Inner, UhpError> {
    // Resolved once: after an update replaces the binary, Linux reports the
    // running one as `<path> (deleted)`, which cannot be started again.
    static EXECUTABLE: OnceLock<PathBuf> = OnceLock::new();
    let executable = match EXECUTABLE.get() {
        Some(path) => path,
        None => {
            let path = std::env::current_exe()
                .map_err(|error| UhpError::unavailable(format!("cannot locate luvus: {error}")))?;
            EXECUTABLE.get_or_init(|| path)
        }
    };
    let secret = random_id()?;
    let mut command = Command::new(executable);
    command
        .args(["--session", &session, "uhp", "access"])
        .args(control.then_some("--control"))
        .arg("--no-expiry")
        .env_remove("LUVUS_SOCKET_PATH")
        .env_remove("LUVUS_SESSION")
        .env(crate::uhp::LAUNCHER_STDIN_ENV, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    crate::platform::no_window(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| UhpError::unavailable(format!("cannot start UHP access: {error}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| UhpError::unavailable("UHP access stdout unavailable"))?;
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout).take(64 * 1024 + 1);
        let mut line = String::new();
        let result = reader
            .read_line(&mut line)
            .map(|_| line)
            .map_err(|error| error.to_string());
        let _ = sender.send(result);
    });
    // A helper that exits before reading this reports it through its stdout.
    if let Some(stdin) = child.stdin.as_mut() {
        let _ = stdin.write_all(format!("{secret}\n").as_bytes());
    }
    let deadline = Instant::now() + DESCRIPTOR_TIMEOUT;
    let answer = loop {
        match receiver.recv_timeout(STOP_POLL) {
            Err(mpsc::RecvTimeoutError::Timeout) if keep_waiting(deadline, stop) => {}
            answer => break answer,
        }
    };
    let line = match answer {
        Ok(Ok(line)) if line.len() <= 64 * 1024 => line,
        Ok(Ok(_)) => {
            terminate(&mut child);
            return Err(UhpError::unavailable("UHP descriptor exceeded limit"));
        }
        Ok(Err(error)) => {
            terminate(&mut child);
            return Err(UhpError::unavailable(error));
        }
        Err(_) => {
            terminate(&mut child);
            return Err(UhpError::unavailable("UHP access startup timed out"));
        }
    };
    let mut helper = Helper {
        port: 0,
        secret,
        token: String::new(),
    };
    let setup = (|| {
        let descriptor: Descriptor = serde_json::from_str(line.trim_end())
            .map_err(|_| UhpError::unavailable("invalid UHP access descriptor"))?;
        validate_descriptor(&descriptor)?;
        helper.port = descriptor.endpoint.port;
        helper.token = pair(&helper, &descriptor.pairing.code, stop)?;
        let capabilities = sync_request(
            &helper,
            "native-web-capabilities",
            "uhp.capabilities",
            json!({}),
            stop,
        )?;
        let allowed = capabilities
            .pointer("/access/allowed_methods")
            .and_then(Value::as_array)
            .ok_or_else(|| UhpError::unavailable("UHP capabilities omitted allowed methods"))?
            .iter()
            .map(|method| {
                method.as_str().map(str::to_string).ok_or_else(|| {
                    UhpError::unavailable("UHP capabilities contained an invalid method")
                })
            })
            .collect::<Result<HashSet<_>, _>>()?;
        Ok::<_, UhpError>((descriptor, allowed))
    })();
    match setup {
        Ok((descriptor, allowed)) => Ok(Inner {
            child,
            helper,
            authority: descriptor.authority,
            allowed,
            session,
            control,
        }),
        Err(error) => {
            terminate(&mut child);
            Err(error)
        }
    }
}

fn validate_descriptor(descriptor: &Descriptor) -> Result<(), UhpError> {
    if descriptor.kind != "luvus_uhp_access"
        || descriptor.protocol.name != "luvus-uhp"
        || descriptor.protocol.major != 1
        || descriptor.endpoint.transport != "tcp"
        || descriptor.endpoint.host != "127.0.0.1"
        || descriptor.endpoint.framing != "ndjson"
        || descriptor.pairing.kind != "one_use_code"
        || descriptor.pairing.code.is_empty()
        || !matches!(descriptor.authority.mode.as_str(), "read_only" | "control")
    {
        return Err(UhpError::unavailable("invalid UHP access descriptor"));
    }
    Ok(())
}

fn pair(helper: &Helper, code: &str, stop: &AtomicBool) -> Result<String, UhpError> {
    let mut stream = connect_sync(helper, stop)?;
    writeln!(stream, "{}", json!({"type": "pair", "code": code}))
        .map_err(|error| UhpError::unavailable(error.to_string()))?;
    let _ = stream.shutdown(Shutdown::Write);
    let line = read_sync_line(&mut stream, stop)?;
    let frame: Value = serde_json::from_str(&line)
        .map_err(|_| UhpError::unavailable("invalid UHP pairing response"))?;
    frame
        .get("token")
        .and_then(Value::as_str)
        .filter(|token| {
            frame.get("type").and_then(Value::as_str) == Some("paired") && !token.is_empty()
        })
        .map(str::to_string)
        .ok_or_else(|| UhpError::unavailable("UHP pairing failed"))
}

fn sync_request(
    helper: &Helper,
    id: &str,
    method: &str,
    params: Value,
    stop: &AtomicBool,
) -> Result<Value, UhpError> {
    let mut stream = connect_sync(helper, stop)?;
    writeln!(
        stream,
        "{}",
        json!({"id": id, "method": method, "params": params, "auth": helper.token})
    )
    .map_err(|error| UhpError::unavailable(error.to_string()))?;
    let _ = stream.shutdown(Shutdown::Write);
    response_result(&read_sync_line(&mut stream, stop)?, id)
}

fn random_id() -> Result<String, UhpError> {
    crate::terminal::backend::random_id().map_err(UhpError::unavailable)
}

/// Whether `line` is the helper's own answer to `nonce`.
fn check_identity(helper: &Helper, nonce: &str, line: &str) -> Result<(), UhpError> {
    let expected = crate::uhp::identity::answer(&helper.secret, nonce);
    if serde_json::from_str::<Value>(line).is_ok_and(|answer| answer == expected) {
        return Ok(());
    }
    Err(UhpError::unavailable("UHP access helper did not answer"))
}

/// Connect to the helper, and to nobody else that listens on its port.
async fn connect(helper: &Helper) -> Result<AsyncTcpStream, UhpError> {
    let nonce = random_id()?;
    let exchange = async {
        let mut stream = AsyncTcpStream::connect(("127.0.0.1", helper.port)).await?;
        let challenge = crate::uhp::identity::challenge(&nonce);
        stream
            .write_all(format!("{challenge}\n").as_bytes())
            .await?;
        // The helper sends nothing more until it is asked, so the reader holds
        // no bytes that would be lost with it.
        let mut reader = tokio::io::BufReader::new(stream);
        let line = read_line(&mut reader, MAX_LINE_BYTES).await?;
        std::io::Result::Ok((reader.into_inner(), line))
    };
    let (stream, line) = exchange
        .await
        .map_err(|error| UhpError::unavailable(error.to_string()))?;
    check_identity(helper, &nonce, &line)?;
    Ok(stream)
}

/// [`connect`] for blocking callers.
fn connect_sync(helper: &Helper, stop: &AtomicBool) -> Result<TcpStream, UhpError> {
    let address = (std::net::Ipv4Addr::LOCALHOST, helper.port).into();
    let mut stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)
        .map_err(|error| UhpError::unavailable(error.to_string()))?;
    stream
        .set_read_timeout(Some(STOP_POLL))
        .map_err(|error| UhpError::unavailable(error.to_string()))?;
    stream
        .set_write_timeout(Some(CONNECT_TIMEOUT))
        .map_err(|error| UhpError::unavailable(error.to_string()))?;
    let nonce = random_id()?;
    writeln!(stream, "{}", crate::uhp::identity::challenge(&nonce))
        .map_err(|error| UhpError::unavailable(error.to_string()))?;
    let line = read_sync_line(&mut stream, stop)?;
    check_identity(helper, &nonce, &line)?;
    Ok(stream)
}

fn read_sync_line(stream: &mut TcpStream, stop: &AtomicBool) -> Result<String, UhpError> {
    use std::io::ErrorKind::{TimedOut, WouldBlock};

    let deadline = Instant::now() + RESPONSE_TIMEOUT;
    let mut line = Vec::new();
    let mut reader = BufReader::new(stream).take(MAX_LINE_BYTES as u64 + 1);
    // Each read gives up after `STOP_POLL` and keeps what already arrived.
    while let Err(error) = reader.read_until(b'\n', &mut line) {
        let waiting = matches!(error.kind(), TimedOut | WouldBlock);
        if !waiting || !keep_waiting(deadline, stop) {
            return Err(UhpError::unavailable(error.to_string()));
        }
    }
    if line.len() > MAX_LINE_BYTES || !line.ends_with(b"\n") {
        return Err(UhpError::unavailable("invalid bounded UHP response"));
    }
    String::from_utf8(line).map_err(|_| UhpError::unavailable("invalid UHP response"))
}

fn keep_waiting(deadline: Instant, stop: &AtomicBool) -> bool {
    Instant::now() < deadline && !stop.load(Ordering::Relaxed)
}

fn response_result(line: &str, id: &str) -> Result<Value, UhpError> {
    let frame: Value =
        serde_json::from_str(line).map_err(|_| UhpError::unavailable("invalid UHP response"))?;
    if frame.get("id").and_then(Value::as_str) != Some(id) {
        return Err(UhpError::unavailable("UHP response id mismatch"));
    }
    if let Some(error) = frame.get("error") {
        return Err(UhpError {
            code: error
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("unavailable")
                .to_string(),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("UHP request failed")
                .chars()
                .take(512)
                .collect(),
        });
    }
    Ok(frame.get("result").cloned().unwrap_or(Value::Null))
}

pub(super) async fn read_line(
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
    maximum: usize,
) -> std::io::Result<String> {
    use tokio::io::AsyncBufReadExt;

    let mut bytes = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            break;
        }
        let consumed = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |position| position + 1);
        if bytes.len().saturating_add(consumed) > maximum {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "UHP frame exceeded limit",
            ));
        }
        bytes.extend_from_slice(&available[..consumed]);
        reader.consume(consumed);
        if bytes.last() == Some(&b'\n') {
            break;
        }
    }
    if bytes.last() != Some(&b'\n') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "UHP stream closed before newline",
        ));
    }
    String::from_utf8(bytes).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "UHP frame was not UTF-8")
    })
}

fn is_token_lost(code: &str, message: &str) -> bool {
    code == "forbidden" && message == TOKEN_LOST
}

/// Stop a helper, letting it revoke its delegated token first: the server
/// keeps a limited number of them, each for up to 24 hours. Closing its stdin
/// asks it to stop, on every platform and also when this bridge crashes.
fn terminate(child: &mut Child) {
    drop(child.stdin.take());
    let deadline = Instant::now() + HELPER_STOP_GRACE;
    while Instant::now() < deadline && matches!(child.try_wait(), Ok(None)) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub(super) fn is_streaming(method: &str) -> bool {
    matches!(
        method,
        "events.subscribe"
            | "terminal.backend.events.subscribe"
            | "terminal.backend.observe"
            | "terminal.backend.control"
    )
}

#[cfg(test)]
pub(super) mod tests;
