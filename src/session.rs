//! Named server-session selection and lifecycle.
//!
//! A session is one independent Luvus server namespace. Selection happens once
//! at process startup, before normal CLI routing, so sockets, persistence, PTYs,
//! and child processes all agree on the same owner without background polling.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;

#[cfg(unix)]
mod launch;

pub const SESSION_ENV_VAR: &str = "LUVUS_SESSION";
pub const DEFAULT_SESSION_NAME: &str = "default";

const MAX_SESSION_NAME_LEN: usize = 64;
const CONTROL_TIMEOUT: Duration = Duration::from_secs(1);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(50);
const START_TIMEOUT: Duration = Duration::from_secs(5);

static EXPLICIT_SESSION_REQUESTED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SessionInfo {
    pub name: String,
    pub default: bool,
    pub running: bool,
    pub socket_path: String,
    pub session_dir: String,
    pub endpoint: SessionEndpoint,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SessionEndpoint {
    pub transport: &'static str,
    pub address: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ClientSessionAction {
    Start,
    Reuse,
    Restart,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SessionServerIdentity {
    version: String,
    client_protocol: Option<u32>,
}

/// Resolve `session attach` and leading global `--session` flags before normal
/// routing. A subcommand may also own a `--session` flag, such as
/// `pane report --session <native-agent-id>`, so parsing stops at its command.
/// The returned argv no longer contains only the global selector.
pub fn configure_from_args(args: &[String]) -> Result<Vec<String>, String> {
    if args.get(1).map(String::as_str) == Some("session")
        && args.get(2).map(String::as_str) == Some("attach")
    {
        if matches!(
            args.get(3).map(String::as_str),
            Some("help" | "--help" | "-h")
        ) {
            return Ok(args.to_vec());
        }
        let Some(name) = args.get(3) else {
            return Err("usage: luvus session attach <name>".to_string());
        };
        if args.len() != 4 {
            return Err("usage: luvus session attach <name>".to_string());
        }
        apply_explicit_name(name)?;
        return Ok(vec![args[0].clone()]);
    }

    let mut cleaned = Vec::with_capacity(args.len());
    if let Some(program) = args.first() {
        cleaned.push(program.clone());
    }
    let mut requested: Option<String> = None;
    let mut index = 1;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            cleaned.extend_from_slice(&args[index..]);
            break;
        }
        if arg == "--session" {
            let Some(name) = args.get(index + 1) else {
                return Err("missing value for --session".to_string());
            };
            if requested.replace(name.clone()).is_some() {
                return Err("--session may be passed only once".to_string());
            }
            index += 2;
            continue;
        }
        if let Some(name) = arg.strip_prefix("--session=") {
            if requested.replace(name.to_string()).is_some() {
                return Err("--session may be passed only once".to_string());
            }
            index += 1;
            continue;
        }
        // Global options belong before the command. Do not scan the remaining
        // argv or a report's native session id would select a server namespace.
        cleaned.extend_from_slice(&args[index..]);
        break;
    }

    if let Some(name) = requested {
        apply_explicit_name(&name)?;
        return Ok(cleaned);
    }

    EXPLICIT_SESSION_REQUESTED.store(false, Ordering::Relaxed);
    let inherited_socket = std::env::var_os("LUVUS_SOCKET_PATH").is_some_and(|v| !v.is_empty());
    if !inherited_socket {
        if let Some(name) =
            std::env::var_os(SESSION_ENV_VAR).and_then(|value| value.into_string().ok())
        {
            match normalize_name(&name)? {
                Some(name) => std::env::set_var(SESSION_ENV_VAR, name),
                None => std::env::remove_var(SESSION_ENV_VAR),
            }
        }
    }
    Ok(cleaned)
}

fn apply_explicit_name(name: &str) -> Result<(), String> {
    let normalized = normalize_name(name)?;
    let target_socket = api_socket_path_for(normalized.as_deref());
    let inherited_socket = std::env::var_os("LUVUS_SOCKET_PATH").map(PathBuf::from);
    if inherited_socket.as_deref() != Some(target_socket.as_path()) {
        // Pane ids are scoped to one server lifetime and may collide across
        // named sessions. An explicit cross-session command must not inherit
        // the caller pane's otherwise-valid numeric id.
        std::env::remove_var("LUVUS_PANE_ID");
    }
    match normalized {
        Some(name) => {
            std::env::set_var(SESSION_ENV_VAR, name);
        }
        None => {
            std::env::remove_var(SESSION_ENV_VAR);
        }
    }
    EXPLICIT_SESSION_REQUESTED.store(true, Ordering::Relaxed);
    Ok(())
}

pub fn explicit_session_requested() -> bool {
    EXPLICIT_SESSION_REQUESTED.load(Ordering::Relaxed)
}

pub fn active_name() -> Option<String> {
    std::env::var_os(SESSION_ENV_VAR)
        .and_then(|value| value.into_string().ok())
        .filter(|name| name != DEFAULT_SESSION_NAME)
        .filter(|name| validate_name(name).is_ok())
}

pub fn display_name() -> String {
    active_name().unwrap_or_else(|| DEFAULT_SESSION_NAME.to_string())
}

pub fn parse_target_name(name: &str) -> Result<Option<String>, String> {
    normalize_name(name)
}

fn normalize_name(name: &str) -> Result<Option<String>, String> {
    if name == DEFAULT_SESSION_NAME {
        return Ok(None);
    }
    validate_name(name)?;
    Ok(Some(name.to_string()))
}

pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("session name cannot be empty".to_string());
    }
    if name.len() > MAX_SESSION_NAME_LEN {
        return Err(format!(
            "session name cannot be longer than {MAX_SESSION_NAME_LEN} bytes"
        ));
    }
    if matches!(name, "." | "..") {
        return Err("session name cannot be `.` or `..`".to_string());
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(
            "session name may contain only ASCII letters, digits, `.`, `_`, and `-`".to_string(),
        );
    }
    Ok(())
}

pub fn session_dir_for(name: Option<&str>) -> PathBuf {
    match name {
        Some(name) => crate::persist::config_dir().join("sessions").join(name),
        None => crate::persist::config_dir(),
    }
}

pub fn active_dir() -> PathBuf {
    session_dir_for(active_name().as_deref())
}

pub fn api_socket_path_for(name: Option<&str>) -> PathBuf {
    socket_path_for(name, "luvus.sock", "api")
}

pub fn client_socket_path_for(name: Option<&str>) -> PathBuf {
    socket_path_for(name, "luvus-client.sock", "client")
}

fn socket_path_for(name: Option<&str>, file_name: &str, role: &str) -> PathBuf {
    let logical = session_dir_for(name).join(file_name);
    socket_alias_path(logical, "luvus", role)
}

#[cfg(unix)]
fn socket_alias_path(logical: PathBuf, namespace: &str, role: &str) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;

    // macOS allows only 103 bytes plus the terminating NUL in `sun_path`.
    // Keep ordinary paths readable and backward-compatible, but make long
    // application homes usable through a stable owner-scoped alias.
    if logical.as_os_str().as_bytes().len() >= 100 {
        let mut hash = 0xcbf29ce484222325u64;
        for byte in logical.as_os_str().as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        let uid = unsafe { libc::geteuid() };
        #[cfg(target_os = "macos")]
        let temporary_root = "/private/tmp";
        #[cfg(not(target_os = "macos"))]
        let temporary_root = "/tmp";
        return PathBuf::from(format!(
            "{temporary_root}/{namespace}-{uid}/{hash:016x}-{role}.sock"
        ));
    }
    logical
}

#[cfg(not(unix))]
fn socket_alias_path(logical: PathBuf, _namespace: &str, _role: &str) -> PathBuf {
    logical
}

pub fn session_info(name: Option<&str>) -> SessionInfo {
    let socket_path = api_socket_path_for(name);
    let client_socket_path = client_socket_path_for(name);
    SessionInfo {
        name: name.unwrap_or(DEFAULT_SESSION_NAME).to_string(),
        default: name.is_none(),
        running: is_running_at(&socket_path) || is_running_at(&client_socket_path),
        socket_path: socket_path.display().to_string(),
        session_dir: session_dir_for(name).display().to_string(),
        endpoint: SessionEndpoint {
            #[cfg(unix)]
            transport: "unix_socket",
            #[cfg(windows)]
            transport: "windows_named_pipe",
            address: crate::ipc::transport::discovery_address(&socket_path),
        },
    }
}

/// List known namespaces without starting a server or retaining a watcher.
pub fn list_sessions() -> std::io::Result<Vec<SessionInfo>> {
    let mut sessions = vec![session_info(None)];
    let sessions_dir = crate::persist::config_dir().join("sessions");
    let entries = match std::fs::read_dir(sessions_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(sessions),
        Err(err) => return Err(err),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name != DEFAULT_SESSION_NAME && validate_name(&name).is_ok() {
            names.push(name);
        }
    }
    names.sort_unstable();
    sessions.extend(names.iter().map(|name| session_info(Some(name))));
    Ok(sessions)
}

/// Start one named server through the shared lifecycle API, then wait until its
/// binary client transport is ready for an interactive handoff. This remains a
/// bounded, caller-driven operation and must run off the app loop.
pub fn start_client_session(name: &str) -> Result<SessionInfo, String> {
    let selected = normalize_name(name)?;
    let selected = selected.as_deref();
    let info = session_info(selected);
    let running_identity = info
        .running
        .then(|| {
            server_identity_for(selected, CONTROL_TIMEOUT).map_err(|error| {
                format!("session {name} is running but its version could not be checked: {error}")
            })
        })
        .transpose()?;
    match client_session_action(
        info.running,
        running_identity.as_ref(),
        env!("CARGO_PKG_VERSION"),
        crate::ipc::protocol::PROTOCOL_VERSION,
    ) {
        ClientSessionAction::Start => {
            start_session(selected)?;
        }
        ClientSessionAction::Reuse => {}
        ClientSessionAction::Restart => {
            restart_session(selected)?;
        }
    }
    let client = client_socket_path_for(selected);
    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline {
        if is_running_at(&client) {
            let running = server_identity_for(selected, CONTROL_TIMEOUT).map_err(|error| {
                format!("session {name} started but its version could not be checked: {error}")
            })?;
            if running.version != env!("CARGO_PKG_VERSION")
                || running.client_protocol != Some(crate::ipc::protocol::PROTOCOL_VERSION)
            {
                return Err(format!(
                    "session {name} is running luvus v{} with client protocol {}, but this client is v{} with protocol {}",
                    running.version,
                    running.client_protocol.map_or_else(|| "unknown".to_string(), |value| value.to_string()),
                    env!("CARGO_PKG_VERSION"),
                    crate::ipc::protocol::PROTOCOL_VERSION,
                ));
            }
            return Ok(session_info(selected));
        }
        std::thread::sleep(STOP_POLL_INTERVAL);
    }
    Err(format!(
        "session {name} started but its client transport was unavailable after {}ms",
        START_TIMEOUT.as_millis(),
    ))
}

fn client_session_action(
    running: bool,
    running_identity: Option<&SessionServerIdentity>,
    binary_version: &str,
    client_protocol: u32,
) -> ClientSessionAction {
    if !running {
        ClientSessionAction::Start
    } else if running_identity.is_some_and(|identity| {
        identity.version == binary_version && identity.client_protocol == Some(client_protocol)
    }) {
        ClientSessionAction::Reuse
    } else {
        ClientSessionAction::Restart
    }
}

/// Read the selected session's version over the stable newline-delimited JSON
/// control endpoint. This check happens before a client enters the binary
/// protocol, whose schema is intentionally versioned and may be incompatible.
fn server_identity_for(
    name: Option<&str>,
    timeout: Duration,
) -> Result<SessionServerIdentity, String> {
    let mut stream = crate::ipc::transport::connect_timeout(&api_socket_path_for(name), timeout)
        .map_err(|error| error.to_string())?;
    writeln!(
        stream,
        "{}",
        serde_json::json!({"id":"session:version","method":"ping","params":{}})
    )
    .map_err(|error| error.to_string())?;
    stream.flush().map_err(|error| error.to_string())?;
    let frame = crate::ipc::api::read_response_frame_with_deadline(&mut stream, timeout)
        .map_err(|error| error.to_string())?;
    let response: serde_json::Value =
        serde_json::from_str(&frame).map_err(|error| error.to_string())?;
    if response.get("id").and_then(serde_json::Value::as_str) != Some("session:version") {
        return Err("server control response id does not match request".to_string());
    }
    let result = response
        .get("result")
        .ok_or_else(|| "server returned an invalid ping response".to_string())?;
    let version = result
        .get("version")
        .and_then(serde_json::Value::as_str)
        .map(String::from)
        .ok_or_else(|| "server returned an invalid ping response".to_string())?;
    let client_protocol = result
        .get("client_protocol")
        .map(|value| {
            value
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .ok_or_else(|| "server returned an invalid client protocol".to_string())
        })
        .transpose()?;
    Ok(SessionServerIdentity {
        version,
        client_protocol,
    })
}

pub fn stop_session(name: Option<&str>) -> Result<SessionInfo, String> {
    stop_session_with(name, false)
}

/// `restart` tells attached terminals a replacement server follows, so they
/// reconnect instead of exiting.
fn stop_session_with(name: Option<&str>, restart: bool) -> Result<SessionInfo, String> {
    let api = api_socket_path_for(name);
    let client = client_socket_path_for(name);
    let mut stream = crate::ipc::transport::connect(&api).map_err(|err| {
        format!(
            "session {} is not running or cannot be reached at {}: {err}",
            name.unwrap_or(DEFAULT_SESSION_NAME),
            api.display()
        )
    })?;
    writeln!(
        stream,
        "{}",
        serde_json::json!({
            "id": "cli:session:stop",
            "method": "server.stop",
            "params": if restart { serde_json::json!({"restart": true}) } else { serde_json::json!({}) },
        })
    )
    .map_err(|err| err.to_string())?;
    stream.flush().map_err(|err| err.to_string())?;
    // Do not wait for an acknowledgement here. A listener that accepts but no
    // longer services requests must not block this lifecycle command forever.
    // Releasing the connection and probing both endpoints below gives the
    // entire stop operation one bounded timeout.
    drop(stream);

    let deadline = Instant::now() + STOP_TIMEOUT;
    while Instant::now() < deadline {
        if !is_running_at(&api) && !is_running_at(&client) {
            return Ok(session_info(name));
        }
        std::thread::sleep(STOP_POLL_INTERVAL);
    }
    Err(format!(
        "session {} did not stop within {}ms",
        name.unwrap_or(DEFAULT_SESSION_NAME),
        STOP_TIMEOUT.as_millis()
    ))
}

/// Start one server namespace without changing the caller's selected session.
/// The child receives an explicit selector and no inherited socket override,
/// so a managed pane cannot accidentally route it to another running server.
pub fn start_session(name: Option<&str>) -> Result<SessionInfo, String> {
    if let Some(name) = name {
        validate_name(name)?;
    }
    let info = session_info(name);
    if info.running {
        #[cfg(unix)]
        server_identity_for(name, START_TIMEOUT).map_err(|error| {
            format!(
                "session {} is present but not ready: {error}; no restart was attempted",
                name.unwrap_or(DEFAULT_SESSION_NAME)
            )
        })?;
        return Ok(info);
    }
    #[cfg(unix)]
    let mut child = launch::PendingServer::spawn(server_start_command(name)?)
        .map_err(|error| error.to_string())?;
    #[cfg(windows)]
    let mut child = server_start_command(name)?
        .spawn()
        .map_err(|error| error.to_string())?;

    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline {
        let info = session_info(name);
        // Binding sockets precedes App initialization and the server PID file.
        // A bound listener alone cannot prove app-loop readiness. Keep the
        // caller's wait bounded without treating slow restoration as failure
        // of the server itself.
        #[cfg(unix)]
        let ready = info.running
            && server_identity_for(
                name,
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(100)),
            )
            .is_ok();
        #[cfg(windows)]
        let ready = info.running;
        if ready {
            #[cfg(unix)]
            child.accept().map_err(|error| error.to_string())?;
            return Ok(info);
        }
        match child.try_wait() {
            // A startup-lock loser exits successfully while the winner may
            // still be initializing. Wait for the winner's readiness proof.
            #[cfg(unix)]
            Ok(Some(status)) if status.success() => {}
            Ok(Some(status)) => {
                return Err(format!(
                    "session {} server exited before startup with {status}",
                    name.unwrap_or(DEFAULT_SESSION_NAME)
                ));
            }
            Ok(None) => {}
            Err(error) => {
                #[cfg(unix)]
                let _ = child.cancel();
                #[cfg(windows)]
                let _ = terminate_and_wait(&mut child);
                return Err(format!(
                    "could not inspect session {} startup: {error}",
                    name.unwrap_or(DEFAULT_SESSION_NAME)
                ));
            }
        }
        std::thread::sleep(STOP_POLL_INTERVAL);
    }
    #[cfg(unix)]
    {
        let info = session_info(name);
        if info.running {
            child.accept().map_err(|error| error.to_string())?;
            return Err(format!(
                "session {} did not become ready within {}ms; server was left running, retry when ready",
                name.unwrap_or(DEFAULT_SESSION_NAME),
                START_TIMEOUT.as_millis(),
            ));
        }
    }
    #[cfg(unix)]
    let cleanup = child.cancel().map_err(|error| error.to_string());
    #[cfg(windows)]
    let cleanup = terminate_and_wait(&mut child);
    let mut message = format!(
        "session {} did not start within {}ms",
        name.unwrap_or(DEFAULT_SESSION_NAME),
        START_TIMEOUT.as_millis()
    );
    if let Err(error) = cleanup {
        message.push_str(&format!("; could not reap timed-out server: {error}"));
    }
    Err(message)
}

/// Preserve automatic startup's detached lifetime independently of the caller's
/// readiness deadline. Slow startup may continue after an attach times out.
#[cfg(unix)]
pub(crate) fn spawn_session_server(name: Option<&str>) -> Result<(), String> {
    let child = launch::PendingServer::spawn(server_start_command(name)?)
        .map_err(|error| error.to_string())?;
    child.accept().map_err(|error| error.to_string())
}

fn server_start_command(name: Option<&str>) -> Result<Command, String> {
    if let Some(name) = name {
        validate_name(name)?;
    }
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut command = Command::new(executable);
    #[cfg(unix)]
    let role = launch::SERVER_ROLE;
    #[cfg(windows)]
    let role = "server";
    command
        .arg("--session")
        .arg(name.unwrap_or(DEFAULT_SESSION_NAME))
        .arg(role)
        .env_remove("LUVUS_SOCKET_PATH")
        .env_remove(SESSION_ENV_VAR)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detach_server_command(&mut command);
    Ok(command)
}

pub fn restart_session(name: Option<&str>) -> Result<SessionInfo, String> {
    if session_info(name).running {
        stop_session_with(name, true)?;
    }
    start_session(name)
}

/// Restart one server from a detached helper process. The caller may live in a
/// pane owned by that server, so the helper must survive the server closing the
/// caller's PTY before the replacement server is started.
pub fn restart_session_via_helper(name: Option<&str>) -> Result<SessionInfo, String> {
    if let Some(name) = name {
        validate_name(name)?;
    }
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut command = Command::new(executable);
    command
        .arg("--session")
        .arg(name.unwrap_or(DEFAULT_SESSION_NAME))
        .arg("__restart-session-helper")
        .env_remove("LUVUS_SOCKET_PATH")
        .env_remove(SESSION_ENV_VAR)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    detach_server_command(&mut command);
    let output = command
        .spawn()
        .map_err(|error| format!("could not start detached restart helper: {error}"))?
        .wait_with_output()
        .map_err(|error| format!("could not wait for detached restart helper: {error}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.trim();
        return Err(if detail.is_empty() {
            format!("detached restart helper exited with {}", output.status)
        } else {
            detail.to_string()
        });
    }
    let info = session_info(name);
    if info.running {
        Ok(info)
    } else {
        Err(format!(
            "detached restart helper exited before session {} became ready",
            name.unwrap_or(DEFAULT_SESSION_NAME)
        ))
    }
}

fn terminate_and_wait(child: &mut std::process::Child) -> Result<(), String> {
    let kill = child.kill();
    match child.wait() {
        Ok(_) => Ok(()),
        Err(wait_error) => match kill {
            Ok(()) => Err(wait_error.to_string()),
            Err(kill_error) => Err(format!(
                "kill failed: {kill_error}; wait failed: {wait_error}"
            )),
        },
    }
}

#[cfg(unix)]
fn detach_server_command(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
}

#[cfg(unix)]
pub(crate) fn run_server_launch_helper() -> std::io::Result<()> {
    launch::run_helper()
}

#[cfg(windows)]
fn detach_server_command(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    command.creation_flags(0x0000_0008 | 0x0000_0200);
}

pub fn delete_session(name: &str) -> Result<SessionInfo, String> {
    if name == DEFAULT_SESSION_NAME {
        return Err("deleting the default session is not supported".to_string());
    }
    validate_name(name)?;
    let info = session_info(Some(name));
    if info.running {
        return Err(format!(
            "session {name} is running; stop it before deleting"
        ));
    }
    let sessions_root = crate::persist::config_dir().join("sessions");
    let dir = session_dir_for(Some(name));
    if dir.parent() != Some(sessions_root.as_path()) {
        return Err("refusing to delete a path outside the sessions directory".to_string());
    }
    // Long Unix paths use short aliases in the native sticky temporary root. A
    // stopped session may leave stale socket files after a crash, so remove only
    // its deterministic aliases before deleting the validated session directory.
    #[cfg(unix)]
    for socket in [
        api_socket_path_for(Some(name)),
        client_socket_path_for(Some(name)),
    ] {
        if !socket.starts_with(&dir) {
            let _ = std::fs::remove_file(socket);
        }
    }
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => Ok(info),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(info),
        Err(err) => Err(err.to_string()),
    }
}

fn is_running_at(path: &Path) -> bool {
    crate::ipc::transport::connect(path).is_ok()
}

#[cfg(test)]
pub(crate) fn clear_explicit_for_test() {
    EXPLICIT_SESSION_REQUESTED.store(false, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| part.to_string()).collect()
    }

    #[test]
    fn timed_out_server_child_is_terminated_and_reaped() {
        let mut command = if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/C", "ping -n 30 127.0.0.1 >NUL"]);
            command
        } else {
            let mut command = Command::new("sh");
            command.args(["-c", "sleep 30"]);
            command
        };
        let mut child = crate::platform::no_window(&mut command).spawn().unwrap();
        terminate_and_wait(&mut child).unwrap();
        assert!(child.try_wait().unwrap().is_some());
    }

    #[test]
    fn client_session_restarts_only_a_running_stale_target() {
        assert_eq!(
            client_session_action(false, None, "0.14.2", 18),
            ClientSessionAction::Start
        );
        let current = SessionServerIdentity {
            version: "0.14.2".into(),
            client_protocol: Some(18),
        };
        assert_eq!(
            client_session_action(true, Some(&current), "0.14.2", 18),
            ClientSessionAction::Reuse
        );
        let old_version = SessionServerIdentity {
            version: "0.13.4".into(),
            client_protocol: None,
        };
        assert_eq!(
            client_session_action(true, Some(&old_version), "0.14.2", 18),
            ClientSessionAction::Restart
        );
        let old_protocol = SessionServerIdentity {
            version: "0.14.2".into(),
            client_protocol: Some(17),
        };
        assert_eq!(
            client_session_action(true, Some(&old_protocol), "0.14.2", 18),
            ClientSessionAction::Restart
        );
        let unknown_protocol = SessionServerIdentity {
            version: "0.14.2".into(),
            client_protocol: None,
        };
        assert_eq!(
            client_session_action(true, Some(&unknown_protocol), "0.14.2", 18),
            ClientSessionAction::Restart
        );
    }

    #[test]
    fn validates_safe_session_names() {
        for name in ["api", "work-2", "release_3", "v0.10.4"] {
            assert!(validate_name(name).is_ok(), "{name}");
        }
        for name in ["", ".", "..", "a/b", "space name", "ümlaut"] {
            assert!(validate_name(name).is_err(), "{name}");
        }
        assert!(validate_name(&"a".repeat(65)).is_err());
    }

    #[test]
    fn explicit_selector_is_stripped_and_overrides_inherited_socket() {
        let _env = crate::persist::test_env("session-explicit");
        std::env::set_var("LUVUS_SOCKET_PATH", "/tmp/other.sock");
        let cleaned =
            configure_from_args(&argv(&["luvus", "--session", "alpha", "pane", "list"])).unwrap();
        assert_eq!(cleaned, argv(&["luvus", "pane", "list"]));
        assert_eq!(active_name().as_deref(), Some("alpha"));
        assert!(explicit_session_requested());
        assert_eq!(
            crate::persist::cli_socket_path(),
            api_socket_path_for(Some("alpha"))
        );
    }

    #[test]
    fn explicit_cross_session_selector_discards_inherited_pane_context() {
        let _env = crate::persist::test_env("session-cross-pane-context");
        std::env::set_var(SESSION_ENV_VAR, "source");
        std::env::set_var("LUVUS_SOCKET_PATH", api_socket_path_for(Some("source")));
        std::env::set_var("LUVUS_PANE_ID", "7");

        let cleaned =
            configure_from_args(&argv(&["luvus", "--session", "target", "task", "add", "x"]))
                .unwrap();
        let inherited_pane = std::env::var_os("LUVUS_PANE_ID");
        std::env::remove_var("LUVUS_PANE_ID");

        assert_eq!(cleaned, argv(&["luvus", "task", "add", "x"]));
        assert!(inherited_pane.is_none());
    }

    #[test]
    fn explicit_same_session_selector_keeps_inherited_pane_context() {
        let _env = crate::persist::test_env("session-same-pane-context");
        std::env::set_var(SESSION_ENV_VAR, "target");
        std::env::set_var("LUVUS_SOCKET_PATH", api_socket_path_for(Some("target")));
        std::env::set_var("LUVUS_PANE_ID", "7");

        configure_from_args(&argv(&["luvus", "--session", "target", "task", "add", "x"])).unwrap();
        let inherited_pane = std::env::var("LUVUS_PANE_ID");
        std::env::remove_var("LUVUS_PANE_ID");

        assert_eq!(inherited_pane.as_deref(), Ok("7"));
    }

    #[test]
    fn subcommand_session_flag_is_not_a_server_selector() {
        let _env = crate::persist::test_env("session-subcommand-flag");
        let raw = argv(&[
            "luvus",
            "pane",
            "report",
            "--agent",
            "codex",
            "--session",
            "019ffe06-aacc-7131-a377-e66bb39c211b",
        ]);
        let cleaned = configure_from_args(&raw).unwrap();
        assert_eq!(cleaned, raw, "the report owns its native session id");
        assert_eq!(active_name(), None);
        assert!(!explicit_session_requested());
    }

    #[test]
    fn inherited_socket_wins_without_an_explicit_selector() {
        let _env = crate::persist::test_env("session-inherited");
        std::env::set_var(SESSION_ENV_VAR, "alpha");
        std::env::set_var("LUVUS_SOCKET_PATH", "/tmp/inherited.sock");
        let cleaned = configure_from_args(&argv(&["luvus", "pane", "list"])).unwrap();
        assert_eq!(cleaned, argv(&["luvus", "pane", "list"]));
        assert!(!explicit_session_requested());
        assert_eq!(
            crate::persist::cli_socket_path(),
            PathBuf::from("/tmp/inherited.sock")
        );
    }

    #[test]
    fn attach_reuses_the_normal_tui_path() {
        let _env = crate::persist::test_env("session-attach");
        let cleaned = configure_from_args(&argv(&["luvus", "session", "attach", "docs"])).unwrap();
        assert_eq!(cleaned, argv(&["luvus"]));
        assert_eq!(active_name().as_deref(), Some("docs"));
        assert!(explicit_session_requested());
    }

    #[test]
    fn default_paths_are_unchanged_and_named_paths_are_nested() {
        let _env = crate::persist::test_env("session-paths");
        #[cfg(unix)]
        std::env::set_var(
            "LUVUS_HOME",
            format!("/tmp/luvus-session-paths-{}", std::process::id()),
        );
        let root = crate::persist::config_dir();
        assert_eq!(session_dir_for(None), root);
        assert_eq!(session_dir_for(Some("api")), root.join("sessions/api"));
        assert_eq!(api_socket_path_for(None), root.join("luvus.sock"));
        assert_eq!(
            client_socket_path_for(Some("api")),
            root.join("sessions/api/luvus-client.sock")
        );
    }

    #[cfg(unix)]
    #[test]
    fn long_unix_socket_paths_get_stable_distinct_short_aliases() {
        let _env = crate::persist::test_env("session-long-socket-paths");
        let long_root = crate::persist::config_dir().join("x".repeat(120));
        std::env::set_var("LUVUS_HOME", &long_root);

        let alpha_api = api_socket_path_for(Some("alpha"));
        let alpha_client = client_socket_path_for(Some("alpha"));
        let beta_api = api_socket_path_for(Some("beta"));
        #[cfg(target_os = "macos")]
        assert!(alpha_api.starts_with("/private/tmp"));
        #[cfg(not(target_os = "macos"))]
        assert!(alpha_api.starts_with("/tmp"));
        assert!(alpha_api.as_os_str().len() < 100);
        assert_ne!(alpha_api, alpha_client);
        assert_ne!(alpha_api, beta_api);
        assert_eq!(alpha_api, api_socket_path_for(Some("alpha")));
    }

    #[test]
    fn duplicate_selectors_are_rejected() {
        let _env = crate::persist::test_env("session-duplicate");
        let err = configure_from_args(&argv(&[
            "luvus",
            "--session",
            "one",
            "--session=two",
            "pane",
            "list",
        ]))
        .unwrap_err();
        assert!(err.contains("only once"));
    }

    #[test]
    fn environment_selector_is_used_only_without_an_inherited_socket() {
        let _env = crate::persist::test_env("session-environment");
        std::env::set_var(SESSION_ENV_VAR, "docs");
        let cleaned = configure_from_args(&argv(&["luvus", "ping"])).unwrap();
        assert_eq!(cleaned, argv(&["luvus", "ping"]));
        assert_eq!(active_name().as_deref(), Some("docs"));
        assert_eq!(
            crate::persist::cli_socket_path(),
            api_socket_path_for(Some("docs"))
        );
    }

    #[test]
    fn default_selector_uses_the_root_session() {
        let _env = crate::persist::test_env("session-default-selector");
        let cleaned =
            configure_from_args(&argv(&["luvus", "--session=default", "server", "status"]))
                .unwrap();
        assert_eq!(cleaned, argv(&["luvus", "server", "status"]));
        assert_eq!(active_name(), None);
        assert_eq!(active_dir(), crate::persist::config_dir());
        assert!(explicit_session_requested());
    }

    #[test]
    fn invalid_environment_selector_is_rejected_before_routing() {
        let _env = crate::persist::test_env("session-invalid-environment");
        std::env::set_var(SESSION_ENV_VAR, "../other");
        let err = configure_from_args(&argv(&["luvus", "ping"])).unwrap_err();
        assert!(err.contains("ASCII letters"));
    }

    #[test]
    fn deletion_guards_reject_default_and_unsafe_names() {
        let _env = crate::persist::test_env("session-delete-guards");
        assert!(delete_session(DEFAULT_SESSION_NAME).is_err());
        assert!(delete_session("../outside").is_err());
    }
}
