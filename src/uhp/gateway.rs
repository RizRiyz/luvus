use std::collections::HashMap;
use std::io::{self, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};

use super::{identity, pairing::Pairing, AccessMode};

const INITIAL_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const CANCELLATION_POLL: Duration = Duration::from_millis(250);
const ACCEPT_ERROR_DELAY: Duration = Duration::from_millis(10);
const ACCEPT_WAKE_ATTEMPTS: usize = 3;
const MAX_CONNECTIONS: usize = 16;
const MAX_REQUESTS_PER_MINUTE: u32 = 120;
const MAX_TERMINAL_ACTIONS_PER_MINUTE: u32 = 3_600;

pub(super) struct Gateway {
    address: SocketAddr,
    shared: Arc<Shared>,
    accept_thread: Option<JoinHandle<()>>,
}

struct Shared {
    socket_path: PathBuf,
    client_token: String,
    launcher_secret: OnceLock<String>,
    authority_expires_unix: Option<u64>,
    upstream_token: Mutex<String>,
    pairing: Mutex<Pairing>,
    mode: AccessMode,
    machine_access: bool,
    cancelled: Arc<AtomicBool>,
    active: AtomicUsize,
    next_connection_id: AtomicUsize,
    connections: Mutex<HashMap<usize, TcpStream>>,
    rate: Mutex<RateWindow>,
}

struct ConnectionPermit<'a> {
    shared: &'a Shared,
    id: usize,
}

impl Drop for ConnectionPermit<'_> {
    fn drop(&mut self) {
        self.shared.active.fetch_sub(1, Ordering::AcqRel);
        self.shared
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.id);
    }
}

struct RateWindow {
    started: Instant,
    requests: u32,
}

impl RateWindow {
    fn allow(&mut self, now: Instant, limit: u32) -> bool {
        if now.duration_since(self.started) >= Duration::from_secs(60) {
            self.started = now;
            self.requests = 0;
        }
        if self.requests >= limit {
            return false;
        }
        self.requests += 1;
        true
    }
}

impl Gateway {
    #[cfg(test)]
    pub(super) fn start(
        socket_path: PathBuf,
        client_token: String,
        authority_expires_unix: Option<u64>,
        upstream_token: String,
        pairing: Pairing,
        mode: AccessMode,
    ) -> Result<Self> {
        Self::start_with_machines(
            socket_path,
            client_token,
            authority_expires_unix,
            upstream_token,
            pairing,
            mode,
            false,
        )
    }

    pub(super) fn start_with_machines(
        socket_path: PathBuf,
        client_token: String,
        authority_expires_unix: Option<u64>,
        upstream_token: String,
        pairing: Pairing,
        mode: AccessMode,
        machine_access: bool,
    ) -> Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .context("cannot bind the private UHP access gateway")?;
        let address = listener.local_addr()?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Shared {
            socket_path,
            client_token,
            launcher_secret: OnceLock::new(),
            authority_expires_unix,
            upstream_token: Mutex::new(upstream_token),
            pairing: Mutex::new(pairing),
            mode,
            machine_access,
            cancelled: cancelled.clone(),
            active: AtomicUsize::new(0),
            next_connection_id: AtomicUsize::new(0),
            connections: Mutex::new(HashMap::new()),
            rate: Mutex::new(RateWindow {
                started: Instant::now(),
                requests: 0,
            }),
        });
        let accept_shared = shared.clone();
        let accept_thread = thread::Builder::new()
            .name("luvus-uhp-access".into())
            .stack_size(256 * 1024)
            .spawn(move || accept_loop(listener, accept_shared))
            .context("cannot start the private UHP access gateway")?;
        Ok(Self {
            address,
            shared,
            accept_thread: Some(accept_thread),
        })
    }

    pub(super) fn address(&self) -> SocketAddr {
        self.address
    }

    pub(super) fn machine_access(&self) -> bool {
        self.shared.machine_access
    }

    /// Answer the identity challenges of the launcher that shares `secret`.
    pub(super) fn identify_with(&self, secret: String) {
        let _ = self.shared.launcher_secret.set(secret);
    }

    pub(super) fn replace_upstream_token(&self, token: String) {
        *self
            .shared
            .upstream_token
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = token;
    }

    pub(super) fn cancel(&self) {
        if !self.shared.cancelled.swap(true, Ordering::AcqRel) {
            // Wake the blocking accept loop without polling during active UHP
            // access. The loop owns and drains all request workers.
            for _ in 0..ACCEPT_WAKE_ATTEMPTS {
                if TcpStream::connect(self.address).is_ok() {
                    break;
                }
            }
        }
    }

    pub(super) fn finish_stop(&mut self) {
        if let Some(thread) = self.accept_thread.take() {
            let _ = thread.join();
        }
    }

    pub(super) fn stop(&mut self) {
        self.cancel();
        self.finish_stop();
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(listener: TcpListener, shared: Arc<Shared>) {
    let mut workers = Vec::new();
    while !shared.cancelled.load(Ordering::Acquire) {
        let Ok((stream, peer)) = listener.accept() else {
            if !shared.cancelled.load(Ordering::Acquire) {
                thread::sleep(ACCEPT_ERROR_DELAY);
            }
            continue;
        };
        if shared.cancelled.load(Ordering::Acquire) {
            break;
        }
        #[allow(
            deprecated,
            reason = "AtomicUsize::try_update requires Rust 1.95; keep the Rust 1.88 MSRV"
        )]
        if !peer.ip().is_loopback()
            || shared
                .active
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                    (active < MAX_CONNECTIONS).then_some(active + 1)
                })
                .is_err()
        {
            let _ = write_gateway_error(stream, Value::Null, "unavailable");
            continue;
        }
        let connection_id = shared.next_connection_id.fetch_add(1, Ordering::Relaxed);
        let shutdown_stream = match stream.try_clone() {
            Ok(stream) => stream,
            Err(_) => {
                shared.active.fetch_sub(1, Ordering::AcqRel);
                let _ = write_gateway_error(stream, Value::Null, "unavailable");
                continue;
            }
        };
        shared
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(connection_id, shutdown_stream);
        let connection_shared = shared.clone();
        let fallback = stream.try_clone().ok();
        match thread::Builder::new()
            .name("luvus-uhp-access-request".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let _permit = ConnectionPermit {
                    shared: &connection_shared,
                    id: connection_id,
                };
                if handle_connection(stream, &connection_shared).is_err()
                    && !connection_shared.cancelled.load(Ordering::Acquire)
                {
                    if let Some(stream) = fallback {
                        let _ = write_gateway_error(stream, Value::Null, "invalid_request");
                    }
                    // Intentionally omit request data, credentials, addresses,
                    // and response contents from the UHP-access log.
                    crate::logging::event(crate::logging::EventKind::UhpRequestRejected, &[]);
                }
            }) {
            Ok(worker) => workers.push(worker),
            Err(_) => {
                shared.active.fetch_sub(1, Ordering::AcqRel);
                shared
                    .connections
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&connection_id);
            }
        }
        reap_finished(&mut workers);
    }
    shutdown_connections(&shared);
    for worker in workers {
        let _ = worker.join();
    }
}

fn reap_finished(workers: &mut Vec<JoinHandle<()>>) {
    let mut index = 0;
    while index < workers.len() {
        if workers[index].is_finished() {
            let worker = workers.swap_remove(index);
            let _ = worker.join();
        } else {
            index += 1;
        }
    }
}

fn shutdown_connections(shared: &Shared) {
    let connections = shared
        .connections
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for stream in connections.values() {
        let _ = stream.shutdown(Shutdown::Both);
    }
}

/// Read one frame, which must arrive in full within [`INITIAL_FRAME_TIMEOUT`].
fn read_frame(reader: &mut BufReader<TcpStream>) -> Result<Value> {
    let mut reader = Deadline {
        reader,
        deadline: Instant::now() + INITIAL_FRAME_TIMEOUT,
    };
    let frame =
        crate::ipc::api::read_request_frame(&mut reader).context("invalid UHP-access frame")?;
    serde_json::from_str(&frame).context("invalid UHP-access JSON")
}

/// Reads through `reader` until `deadline`, however slowly the peer sends. A
/// read timeout alone restarts with every byte, so one byte every few seconds
/// could hold a connection slot for as long as the sender liked.
struct Deadline<'a> {
    reader: &'a mut BufReader<TcpStream>,
    deadline: Instant,
}

impl Deadline<'_> {
    fn arm(&self) -> io::Result<()> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "UHP-access frame took too long",
            ));
        }
        self.reader.get_ref().set_read_timeout(Some(remaining))
    }
}

impl io::Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.arm()?;
        self.reader.read(buf)
    }
}

impl io::BufRead for Deadline<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.arm()?;
        self.reader.fill_buf()
    }

    fn consume(&mut self, amount: usize) {
        self.reader.consume(amount);
    }
}

fn handle_connection(mut stream: TcpStream, shared: &Shared) -> Result<()> {
    stream.set_read_timeout(Some(INITIAL_FRAME_TIMEOUT))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut value = read_frame(&mut reader)?;
    if let (Some(secret), Some(nonce)) =
        (shared.launcher_secret.get(), identity::challenged(&value))
    {
        writeln!(stream, "{}", identity::answer(secret, nonce))?;
        stream.flush()?;
        value = read_frame(&mut reader)?;
    }
    // `read_frame` shortened the timeout toward its deadline.
    stream.set_read_timeout(Some(INITIAL_FRAME_TIMEOUT))?;
    if shared.cancelled.load(Ordering::Acquire) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "UHP access stopped").into());
    }

    if value.get("type").and_then(Value::as_str) == Some("pair") {
        return handle_pairing(stream, shared, &value);
    }

    let id = value.get("id").cloned().unwrap_or(Value::Null);
    let Some(auth) = value.get("auth").and_then(Value::as_str) else {
        write_gateway_error(stream, id, "forbidden")?;
        return Ok(());
    };
    if authority_expired(shared)
        || !constant_time_eq(shared.client_token.as_bytes(), auth.as_bytes())
    {
        write_gateway_error(stream, id, "forbidden")?;
        return Ok(());
    }
    // Only the paired client's requests count, so junk from another local
    // process cannot use up the client's budget.
    if !shared
        .rate
        .lock()
        .map_err(|_| anyhow!("gateway rate limiter unavailable"))?
        .allow(Instant::now(), MAX_REQUESTS_PER_MINUTE)
    {
        write_gateway_error(stream, id, "rate_limited")?;
        return Ok(());
    }
    let Some(method) = value
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        write_gateway_error(stream, id, "invalid_request")?;
        return Ok(());
    };
    if !allowed_method_with_machines(shared.mode, &method, shared.machine_access) {
        write_gateway_error(stream, id, "forbidden")?;
        return Ok(());
    }
    if shared.cancelled.load(Ordering::Acquire) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "UHP access stopped").into());
    }

    if method.starts_with("machine.") {
        let params = value.get("params").cloned().unwrap_or_else(|| json!({}));
        let response = match crate::machine::api::dispatch(&method, &params) {
            Ok(result) => json!({"id":id,"result":result}),
            Err(error) => {
                let conflict = error
                    .to_string()
                    .starts_with("machine catalog revision conflict:");
                json!({"id":id,"error":{
                    "code":if conflict {"revision_conflict"} else {"invalid_request"},
                    "message":if conflict {"Machine catalog revision conflict; refresh and retry."}
                        else {"Machine operation failed; inspect the owner-local machine catalog or CLI status."}
                }})
            }
        };
        writeln!(stream, "{}", serde_json::to_string(&response)?)?;
        stream.flush()?;
        return Ok(());
    }

    let mut local = match crate::ipc::transport::connect(&shared.socket_path) {
        Ok(local) => local,
        Err(_) => {
            write_gateway_error(stream, id, "unavailable")?;
            return Ok(());
        }
    };
    if shared.cancelled.load(Ordering::Acquire) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "UHP access stopped").into());
    }
    let mut forwarded = value;
    let upstream_token = shared
        .upstream_token
        .lock()
        .map_err(|_| anyhow!("gateway authorization unavailable"))?
        .clone();
    forwarded
        .as_object_mut()
        .ok_or_else(|| anyhow!("invalid UHP-access request"))?
        .insert("auth".into(), Value::String(upstream_token));
    writeln!(local, "{}", serde_json::to_string(&forwarded)?)?;
    local.flush()?;

    if matches!(
        method.as_str(),
        "terminal.backend.observe" | "terminal.backend.control"
    ) {
        stream_terminal(
            local,
            stream,
            reader,
            &id,
            shared,
            method == "terminal.backend.control",
        )
    } else if matches!(
        method.as_str(),
        "events.subscribe" | "terminal.backend.events.subscribe"
    ) {
        stream_events(local, stream, &id, shared)
    } else {
        let mut local_reader = LocalFrameReader::new(local)?;
        let response = match read_local_frame(&mut local_reader, RESPONSE_TIMEOUT, shared) {
            Ok(Some(response)) => response,
            Err(_) => {
                write_gateway_error(stream, id, "unavailable")?;
                return Ok(());
            }
            Ok(None) => {
                write_gateway_error(stream, id, "unavailable")?;
                return Ok(());
            }
        };
        let response = if method == "uhp.capabilities" {
            match project_access_capabilities_with_machines(
                &response,
                &id,
                shared.mode,
                shared.machine_access,
            ) {
                Ok(response) => response,
                Err(_) => {
                    write_gateway_error(stream, id, "unavailable")?;
                    return Ok(());
                }
            }
        } else {
            validate_response_id(&response, &id)?;
            response
        };
        writeln!(stream, "{response}")?;
        stream.flush()?;
        Ok(())
    }
}

/// Add endpoint authority without replacing the owner's supported-method catalog.
/// The effective set is compiled, advertised upstream, and permitted by this gateway.
#[cfg(test)]
fn project_access_capabilities(response: &str, id: &Value, mode: AccessMode) -> Result<String> {
    project_access_capabilities_with_machines(response, id, mode, false)
}

fn project_access_capabilities_with_machines(
    response: &str,
    id: &Value,
    mode: AccessMode,
    machine_access: bool,
) -> Result<String> {
    validate_response_id(response, id)?;
    let mut value: Value = serde_json::from_str(response)?;
    if let Some(error) = value.get("error") {
        if value.get("result").is_none()
            && error.get("code").is_some_and(Value::is_string)
            && error.get("message").is_some_and(Value::is_string)
        {
            return Ok(response.to_owned());
        }
        return Err(anyhow!("invalid owner capabilities error"));
    }
    let result = value
        .get_mut("result")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| anyhow!("missing owner capabilities result"))?;
    if result.get("type").and_then(Value::as_str) != Some("uhp_capabilities") {
        return Err(anyhow!("invalid owner capabilities type"));
    }
    let methods = result
        .get("methods")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("missing owner method catalog"))?;
    let advertised: Option<std::collections::HashSet<_>> = methods
        .iter()
        .map(|method| method.as_str().filter(|method| !method.is_empty()))
        .collect();
    let advertised = advertised.ok_or_else(|| anyhow!("invalid owner method catalog"))?;
    let mut allowed: Vec<_> = crate::api::capabilities::METHODS
        .iter()
        .copied()
        .filter(|method| advertised.contains(method) && allowed_method(mode, method))
        .collect();
    if machine_access {
        if mode == AccessMode::Control {
            if let Some(scopes) = result
                .get_mut("authorization")
                .and_then(|auth| auth.get_mut("scopes"))
            {
                if let Some(scopes) = scopes.as_array_mut() {
                    if !scopes.iter().any(|scope| scope == "machine") {
                        scopes.push(json!("machine"));
                    }
                }
            }
        }
        let mut machine_methods = crate::machine::api::READ_METHODS.to_vec();
        if mode == AccessMode::Control {
            machine_methods.extend(crate::machine::api::CONTROL_METHODS);
        }
        allowed.extend(machine_methods.iter().copied());
        let methods = result
            .get_mut("methods")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| anyhow!("missing owner method catalog"))?;
        methods.extend(machine_methods.iter().map(|method| json!(method)));
        if let Some(contracts) = result
            .get_mut("method_contracts")
            .and_then(Value::as_array_mut)
        {
            contracts.extend(machine_methods.iter().map(|method| {
                let read = crate::machine::api::READ_METHODS.contains(method);
                json!({"method":method,"access":if read {"read"} else {"write"},
                    "scope":if read {"read"} else {"machine"},"idempotent":read})
            }));
        }
    }
    if allowed.is_empty() {
        return Err(anyhow!("empty effective method catalog"));
    }
    result.insert("access".into(), json!({
        "mode":match mode { AccessMode::ReadOnly => "read_only", AccessMode::Control => "control" },
        "allowed_methods":allowed,
        "limits":{"connections":MAX_CONNECTIONS,"requests_per_minute":MAX_REQUESTS_PER_MINUTE},
    }));
    let response = serde_json::to_string(&value)?;
    if response.len().saturating_add(1) > crate::terminal::backend::MAX_FRAME_BYTES {
        return Err(anyhow!("projected capabilities exceed frame limit"));
    }
    Ok(response)
}

fn handle_pairing(mut stream: TcpStream, shared: &Shared, value: &Value) -> Result<()> {
    let valid_shape = value.as_object().is_some_and(|object| {
        object
            .keys()
            .all(|key| matches!(key.as_str(), "type" | "code"))
    });
    let candidate = value.get("code").and_then(Value::as_str).unwrap_or("");
    let accepted = !shared.cancelled.load(Ordering::Acquire)
        && !authority_expired(shared)
        && valid_shape
        && shared
            .pairing
            .lock()
            .map_err(|_| anyhow!("pairing unavailable"))?
            .consume(candidate);
    if !accepted {
        write_gateway_error(stream, Value::Null, "forbidden")?;
        return Ok(());
    }
    let mut response = json!({
        "type":"paired",
        "token":shared.client_token,
        "scopes":super::access_scopes(shared.mode, shared.machine_access),
    });
    if let Some(expires_at) = shared.authority_expires_unix {
        response["expires_at"] = json!(expires_at);
    } else {
        response["expires_on_close"] = json!(true);
    }
    writeln!(stream, "{response}")?;
    stream.flush()?;
    Ok(())
}

fn allowed_method(mode: AccessMode, method: &str) -> bool {
    allowed_method_with_machines(mode, method, false)
}

fn allowed_method_with_machines(mode: AccessMode, method: &str, machines: bool) -> bool {
    if machines && crate::machine::api::allowed(method, mode == AccessMode::Control) {
        return true;
    }
    let safe_read = crate::api::capabilities::is_read_only(method)
        && !method.starts_with("uhp.token.")
        && !crate::api::capabilities::reveals_secrets(method);
    safe_read
        || (mode == AccessMode::Control
            && matches!(
                method,
                "workspace.focus"
                    | "tab.focus"
                    | "pane.focus"
                    | "pane.rename"
                    | "agent.prompt"
                    | "agent.keys"
                    | "automation.create"
                    | "automation.update"
                    | "automation.enable"
                    | "automation.disable"
                    | "automation.rebind"
                    | "automation.delete"
                    | "automation.run"
                    | "task.retry"
                    | "terminal.backend.control"
            ))
}

struct TerminalForwarder {
    active: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TerminalForwarder {
    fn spawn(
        mut local_reader: LocalFrameReader,
        remote: Arc<Mutex<TcpStream>>,
        cancelled: Arc<AtomicBool>,
        expires_at: Option<u64>,
    ) -> Result<Self> {
        let active = Arc::new(AtomicBool::new(true));
        let forward_active = Arc::clone(&active);
        let thread = thread::Builder::new()
            .name("luvus-uhp-access-terminal".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                while forward_active.load(Ordering::Acquire)
                    && !cancelled.load(Ordering::Acquire)
                    && !expires_at.is_some_and(unix_expired)
                {
                    match local_reader.read_frame(CANCELLATION_POLL) {
                        Ok(Some(frame)) => {
                            let Ok(mut remote) = remote.lock() else {
                                break;
                            };
                            if writeln!(&mut *remote, "{frame}")
                                .and_then(|_| remote.flush())
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(error) if error.kind() == io::ErrorKind::TimedOut => {}
                        Err(_) => break,
                    }
                }
                forward_active.store(false, Ordering::Release);
            })
            .context("cannot start terminal output relay")?;
        Ok(Self {
            active,
            thread: Some(thread),
        })
    }

    fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    fn stop(&mut self) {
        self.active.store(false, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for TerminalForwarder {
    fn drop(&mut self) {
        self.stop();
    }
}

fn stream_terminal(
    mut local: crate::ipc::transport::Conn,
    mut remote: TcpStream,
    remote_reader: BufReader<TcpStream>,
    expected_id: &Value,
    shared: &Shared,
    control: bool,
) -> Result<()> {
    let mut local_reader = LocalFrameReader::new(local.clone())?;
    let first =
        read_local_frame(&mut local_reader, RESPONSE_TIMEOUT, shared)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "terminal stream closed before acknowledgement",
            )
        })?;
    validate_response_id(&first, expected_id)?;
    writeln!(remote, "{first}")?;
    remote.flush()?;
    let remote = Arc::new(Mutex::new(remote));

    let mut forwarder = TerminalForwarder::spawn(
        local_reader,
        Arc::clone(&remote),
        Arc::clone(&shared.cancelled),
        shared.authority_expires_unix,
    )?;

    let mut input = RemoteFrameReader::new(remote_reader)?;
    let mut terminal_rate = RateWindow {
        started: Instant::now(),
        requests: 0,
    };
    while forwarder.is_active()
        && !shared.cancelled.load(Ordering::Acquire)
        && !authority_expired(shared)
    {
        match input.read_frame(Duration::from_millis(250)) {
            Ok(Some(frame)) if control && valid_terminal_control_frame(&frame) => {
                if !terminal_rate.allow(Instant::now(), MAX_TERMINAL_ACTIONS_PER_MINUTE) {
                    let id = serde_json::from_str::<Value>(&frame)?["id"].clone();
                    let response = json!({"id":id,"error":{
                        "code":"rate_limited",
                        "message":"private gateway terminal input limit reached"
                    }});
                    let mut remote = remote
                        .lock()
                        .map_err(|_| anyhow!("terminal output unavailable"))?;
                    writeln!(&mut *remote, "{response}")?;
                    remote.flush()?;
                    continue;
                }
                writeln!(local, "{frame}")?;
                local.flush()?;
            }
            Ok(Some(_)) => break,
            Ok(None) => break,
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {}
            Err(error) => return Err(error.into()),
        }
    }
    forwarder.stop();
    Ok(())
}

fn unix_expired(expires_at: u64) -> bool {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(true, |now| now.as_secs() >= expires_at)
}

fn authority_expired(shared: &Shared) -> bool {
    shared.authority_expires_unix.is_some_and(unix_expired)
}

fn valid_terminal_control_frame(frame: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(frame) else {
        return false;
    };
    let Some(object) = value.as_object() else {
        return false;
    };
    if !object
        .keys()
        .all(|key| matches!(key.as_str(), "id" | "action" | "params"))
    {
        return false;
    }
    let valid_id = value.get("id").and_then(Value::as_str).is_some_and(|id| {
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
    });
    let Some(params) = value.get("params").and_then(Value::as_object) else {
        return false;
    };
    valid_id
        && match value.get("action").and_then(Value::as_str) {
            Some("type_literal" | "paste_text" | "submit_text") => {
                params.len() == 1
                    && params
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| {
                            !text.is_empty()
                                && text.len() <= crate::terminal::backend::MAX_INPUT_BYTES
                        })
            }
            Some("paste_image") => {
                params.len() == 1
                    && params
                        .get("png_base64")
                        .and_then(Value::as_str)
                        .is_some_and(|encoded| {
                            !encoded.is_empty()
                                && encoded.len() <= crate::clipboard_image::MAX_WEB_PNG_BASE64_BYTES
                                && encoded.len().is_multiple_of(4)
                        })
            }
            Some("upload_start") => {
                params.len() == 2
                    && params
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| {
                            !name.is_empty()
                                && name.len() <= 255
                                && !name.chars().any(char::is_control)
                        })
                    && params
                        .get("size")
                        .and_then(Value::as_u64)
                        .is_some_and(|size| {
                            size > 0 && size <= crate::terminal::upload::MAX_UPLOAD_BYTES as u64
                        })
            }
            Some("upload_chunk") => {
                params.len() == 3
                    && params
                        .get("upload_id")
                        .and_then(Value::as_str)
                        .is_some_and(crate::terminal::backend::valid_id)
                    && params
                        .get("offset")
                        .and_then(Value::as_u64)
                        .is_some_and(|offset| {
                            offset <= crate::terminal::upload::MAX_UPLOAD_BYTES as u64
                        })
                    && params
                        .get("data_base64")
                        .and_then(Value::as_str)
                        .is_some_and(|encoded| {
                            !encoded.is_empty()
                                && encoded.len() <= crate::terminal::upload::MAX_CHUNK_BASE64_BYTES
                                && encoded.len().is_multiple_of(4)
                        })
            }
            Some("upload_finish" | "upload_cancel") => {
                params.len() == 1
                    && params
                        .get("upload_id")
                        .and_then(Value::as_str)
                        .is_some_and(crate::terminal::backend::valid_id)
            }
            Some("set_viewport") => {
                params.len() == 2
                    && crate::terminal::backend::viewport_dimension(
                        params.get("cols"),
                        crate::terminal::backend::MAX_VIEWPORT_COLS,
                    )
                    .is_some()
                    && crate::terminal::backend::viewport_dimension(
                        params.get("rows"),
                        crate::terminal::backend::MAX_VIEWPORT_ROWS,
                    )
                    .is_some()
            }
            Some("send_key") => {
                params.len() == 1
                    && params
                        .get("key")
                        .and_then(Value::as_str)
                        .is_some_and(|key| crate::terminal::backend::control_key(key).is_some())
            }
            _ => false,
        }
}

fn stream_events(
    local: crate::ipc::transport::Conn,
    mut remote: TcpStream,
    expected_id: &Value,
    shared: &Shared,
) -> Result<()> {
    let mut reader = LocalFrameReader::new(local)?;
    let first = read_local_frame(&mut reader, RESPONSE_TIMEOUT, shared)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "event stream closed before acknowledgement",
        )
    })?;
    validate_response_id(&first, expected_id)?;
    writeln!(remote, "{first}")?;
    remote.flush()?;
    remote.set_read_timeout(Some(Duration::from_millis(1)))?;
    while !shared.cancelled.load(Ordering::Acquire) && !authority_expired(shared) {
        if remote_closed(&remote) {
            break;
        }
        match reader.read_frame(Duration::from_millis(250)) {
            Ok(Some(event)) => {
                writeln!(remote, "{event}")?;
                remote.flush()?;
            }
            Ok(None) => break,
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

struct RemoteFrameReader {
    connection: BufReader<TcpStream>,
    buffered: Vec<u8>,
}

impl RemoteFrameReader {
    fn new(connection: BufReader<TcpStream>) -> io::Result<Self> {
        connection
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(50)))?;
        Ok(Self {
            connection,
            buffered: Vec::new(),
        })
    }

    fn read_frame(&mut self, timeout: Duration) -> io::Result<Option<String>> {
        let deadline = Instant::now() + timeout;
        let mut chunk = [0_u8; 4096];
        loop {
            if let Some(position) = self.buffered.iter().position(|byte| *byte == b'\n') {
                if position.saturating_add(1) > crate::terminal::backend::MAX_FRAME_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "remote terminal frame is too large",
                    ));
                }
                let remaining = self.buffered.split_off(position + 1);
                let mut frame = std::mem::replace(&mut self.buffered, remaining);
                frame.pop();
                return String::from_utf8(frame).map(Some).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "remote frame is not UTF-8")
                });
            }
            if self.buffered.len() >= crate::terminal::backend::MAX_FRAME_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "remote terminal frame is too large",
                ));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "remote terminal frame timed out",
                ));
            }
            match self.connection.read(&mut chunk) {
                Ok(0) => {
                    return if self.buffered.is_empty() {
                        Ok(None)
                    } else {
                        Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "remote terminal frame is missing LF",
                        ))
                    };
                }
                Ok(read) => self.buffered.extend_from_slice(&chunk[..read]),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) => {}
                Err(error) => return Err(error),
            }
        }
    }
}

struct LocalFrameReader {
    connection: crate::ipc::transport::Conn,
    buffered: Vec<u8>,
    #[cfg(not(windows))]
    timeout_mode: crate::ipc::transport::TimeoutMode,
}

impl LocalFrameReader {
    fn new(connection: crate::ipc::transport::Conn) -> io::Result<Self> {
        #[cfg(not(windows))]
        let timeout_mode = connection.set_recv_timeout(Duration::from_millis(50))?;
        Ok(Self {
            connection,
            buffered: Vec::new(),
            #[cfg(not(windows))]
            timeout_mode,
        })
    }

    fn read_frame(&mut self, timeout: Duration) -> io::Result<Option<String>> {
        let deadline = Instant::now() + timeout;
        let mut chunk = [0_u8; 4096];
        loop {
            if let Some(position) = self.buffered.iter().position(|byte| *byte == b'\n') {
                if position.saturating_add(1) > crate::terminal::backend::MAX_FRAME_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "local event frame is too large",
                    ));
                }
                let remaining = self.buffered.split_off(position + 1);
                let mut frame = std::mem::replace(&mut self.buffered, remaining);
                frame.pop();
                return String::from_utf8(frame).map(Some).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "local event frame is not UTF-8")
                });
            }
            if self.buffered.len() >= crate::terminal::backend::MAX_FRAME_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "local event frame is too large",
                ));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "local event frame timed out",
                ));
            }
            #[cfg(windows)]
            match self.connection.recv_has_data() {
                Ok(false) => {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Ok(true) => {}
                Err(error) => return Err(error),
            }
            match self.connection.read(&mut chunk) {
                Ok(0) => {
                    #[cfg(not(windows))]
                    if self.timeout_mode == crate::ipc::transport::TimeoutMode::Nonblocking
                        && crate::ipc::transport::nonblocking_zero_is_pending()
                    {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    if self.buffered.is_empty() {
                        return Ok(None);
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "local event frame is missing LF",
                    ));
                }
                Ok(read) => self.buffered.extend_from_slice(&chunk[..read]),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    #[cfg(not(windows))]
                    if self.timeout_mode == crate::ipc::transport::TimeoutMode::Nonblocking {
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                Err(error) => {
                    #[cfg(not(windows))]
                    if self.timeout_mode == crate::ipc::transport::TimeoutMode::Nonblocking
                        && crate::ipc::transport::nonblocking_read_pending(&error)
                    {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    return Err(error);
                }
            }
        }
    }
}

fn read_local_frame(
    reader: &mut LocalFrameReader,
    timeout: Duration,
    shared: &Shared,
) -> io::Result<Option<String>> {
    let deadline = Instant::now() + timeout;
    loop {
        if shared.cancelled.load(Ordering::Acquire) || authority_expired(shared) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "UHP access stopped",
            ));
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "local UHP response timed out",
            ));
        };
        match reader.read_frame(remaining.min(CANCELLATION_POLL)) {
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {}
            result => return result,
        }
    }
}

fn remote_closed(remote: &TcpStream) -> bool {
    let mut byte = [0_u8; 1];
    match remote.peek(&mut byte) {
        Ok(_) => true,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) =>
        {
            false
        }
        Err(_) => true,
    }
}

fn validate_response_id(response: &str, expected: &Value) -> Result<()> {
    let value: Value = serde_json::from_str(response).context("invalid local UHP response")?;
    if value.get("id") != Some(expected) {
        return Err(anyhow!("local UHP response id mismatch"));
    }
    Ok(())
}

fn write_gateway_error(mut stream: TcpStream, id: Value, code: &'static str) -> io::Result<()> {
    let message = match code {
        "rate_limited" => "private gateway request limit reached",
        "unavailable" => "private gateway unavailable",
        "invalid_request" => "invalid private gateway request",
        _ => "private gateway authorization failed",
    };
    writeln!(
        stream,
        "{}",
        json!({"id":id,"error":{"code":code,"message":message}})
    )?;
    stream.flush()
}

fn constant_time_eq(expected: &[u8], candidate: &[u8]) -> bool {
    let mut difference = expected.len() ^ candidate.len();
    for index in 0..expected.len().max(candidate.len()) {
        difference |= usize::from(
            expected.get(index).copied().unwrap_or(0) ^ candidate.get(index).copied().unwrap_or(0),
        );
    }
    difference == 0
}

#[cfg(test)]
mod tests {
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
                &serde_json::json!({"id":"key","action":"send_key","params":{"key":key}})
                    .to_string()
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
                let forwarded: Value = serde_json::from_str(
                    &crate::ipc::api::read_response_frame(&mut local).unwrap(),
                )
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
            let request =
                json!({"id":"rename","method":"pane.rename","params":params,"auth":"client"});
            thread::scope(|scope| {
                let address = gateway.address();
                let client = scope.spawn(move || exchange(address, &request));
                let mut local = BufReader::new(listener.accept().unwrap());
                let forwarded: Value = serde_json::from_str(
                    &crate::ipc::api::read_response_frame(&mut local).unwrap(),
                )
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
        let result =
            thread::scope(|scope| {
                let address = gateway.address();
                let client = scope.spawn(move || exchange(address,
                &json!({"id":"caps","method":"uhp.capabilities","params":{},"auth":"client"})));
                let mut local = BufReader::new(listener.accept().unwrap());
                let request: Value = serde_json::from_str(
                    &crate::ipc::api::read_response_frame(&mut local).unwrap(),
                )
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
        let error =
            json!({"id":"caps","error":{"code":"forbidden","message":"fixture","future":true}});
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
}
