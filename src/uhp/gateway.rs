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
mod tests;
