//! One persistent native Luvus client connection for one remote session.
//!
//! The SSH child only bridges bytes. Session selection is expressed by the
//! ordinary `--session` argument and stdin/stdout carry the same binary client
//! protocol as a local thin client. There is no machine-specific wire format.

use std::io::BufReader;
use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};

use crate::ipc::protocol::{self, ClientMessage, ServerMessage};

use super::catalog::MachineProfile;

const INPUT_BYTE_BUDGET: usize = 64 * 1024 * 1024;
const INPUT_QUEUE: usize = 64;
/// Room that input cannot take. The client can hold input and send it later,
/// but a session that misses a switch, repaint, or health message looks lost.
/// One switch sends up to nine of these at once.
const CONTROL_QUEUE: usize = 64;
const CONTROL_BYTE_BUDGET: usize = 1024 * 1024;
const VERIFY_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy)]
enum BridgeMode {
    ExistingOnly,
    StartIfMissing,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EndpointProof {
    pub session: String,
    pub boot_id: u64,
    pub workspace_count: usize,
}

#[derive(Clone)]
pub(crate) struct LinkControl {
    writer: SyncSender<Option<Vec<u8>>>,
    child: Arc<Mutex<Child>>,
    closed: Arc<AtomicBool>,
    queued: Arc<Mutex<Queued>>,
    input_queue: usize,
    control_queue: usize,
}

/// What SSH has not taken yet.
#[derive(Default)]
struct Queued {
    messages: usize,
    bytes: usize,
}

impl Queued {
    fn taken(queued: &Mutex<Self>, bytes: usize) {
        let mut queued = queued.lock().unwrap_or_else(|error| error.into_inner());
        queued.messages -= 1;
        queued.bytes -= bytes;
    }
}

/// Input, and dock clicks that must stay in order with it.
fn is_input(message: &ClientMessage) -> bool {
    matches!(
        message,
        ClientMessage::Key(_)
            | ClientMessage::Mouse(_)
            | ClientMessage::Paste(_)
            | ClientMessage::ClipboardImage(_)
            | ClientMessage::ShellWorkspaceFocus { .. }
            | ClientMessage::ShellWorkspaceMenu { .. }
            | ClientMessage::OpenWorkspacePicker
    )
}

/// SSH has not taken the queued messages yet. The link may still be healthy.
#[derive(Debug)]
pub(crate) struct InputQueueFull;

impl std::fmt::Display for InputQueueFull {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("remote input queue is full")
    }
}

impl std::error::Error for InputQueueFull {}

pub(crate) enum LinkEvent {
    Message {
        machine_id: String,
        session: String,
        generation: u64,
        message: ServerMessage,
    },
    Disconnected {
        machine_id: String,
        session: String,
        generation: u64,
        reason: String,
    },
}

pub(crate) struct LinkTask {
    pub control: LinkControl,
    pub reader: JoinHandle<()>,
}

/// The SSH side of a link in tests: it takes a message only when asked.
#[cfg(test)]
pub(crate) struct Unread {
    receive: mpsc::Receiver<Option<Vec<u8>>>,
    queued: Arc<Mutex<Queued>>,
}

#[cfg(test)]
impl Unread {
    pub(crate) fn try_recv(&self) -> Result<Option<Vec<u8>>, mpsc::TryRecvError> {
        let message = self.receive.try_recv()?;
        if let Some(bytes) = &message {
            Queued::taken(&self.queued, bytes.len());
        }
        Ok(message)
    }
}

#[cfg(test)]
impl LinkControl {
    /// A link with room for this much input, and this many messages beyond it
    /// that are not input.
    pub(crate) fn unread(input_queue: usize, control_queue: usize) -> (Self, Unread) {
        #[cfg(not(windows))]
        let child = Command::new("true").spawn().unwrap();
        #[cfg(windows)]
        let child = Command::new("cmd").args(["/C", "exit"]).spawn().unwrap();
        let (writer, receive) = mpsc::sync_channel(input_queue + control_queue);
        let queued = Arc::<Mutex<Queued>>::default();
        let control = Self {
            writer,
            child: Arc::new(Mutex::new(child)),
            closed: Arc::new(AtomicBool::new(false)),
            queued: Arc::clone(&queued),
            input_queue,
            control_queue,
        };
        (control, Unread { receive, queued })
    }
}

impl LinkControl {
    pub fn send(&self, message: &ClientMessage) -> Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(anyhow!("remote session connection is closed"));
        }
        let mut bytes = Vec::new();
        protocol::write_message(&mut bytes, message)?;
        let length = bytes.len();
        let (messages, budget) = if is_input(message) {
            (self.input_queue, INPUT_BYTE_BUDGET)
        } else {
            (
                self.input_queue + self.control_queue,
                INPUT_BYTE_BUDGET + CONTROL_BYTE_BUDGET,
            )
        };
        if length > budget {
            return Err(anyhow!("remote input exceeds queue limit"));
        }
        {
            let mut queued = self
                .queued
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if queued.messages >= messages || queued.bytes + length > budget {
                return Err(InputQueueFull.into());
            }
            queued.messages += 1;
            queued.bytes += length;
        }
        self.writer.try_send(Some(bytes)).map_err(|error| {
            Queued::taken(&self.queued, length);
            match error {
                mpsc::TrySendError::Full(_) => InputQueueFull.into(),
                mpsc::TrySendError::Disconnected(_) => {
                    anyhow!("remote input queue unavailable")
                }
            }
        })
    }

    pub fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.writer.try_send(None);
        let mut child = self.child.lock().unwrap_or_else(|error| error.into_inner());
        if child.try_wait().ok().flatten().is_none() {
            let _ = child.kill();
        }
    }
}

pub(crate) fn start(
    profile: &MachineProfile,
    session: &str,
    generation: u64,
    _cols: u16,
    _rows: u16,
    notify: impl FnMut(LinkEvent) -> bool + Send + 'static,
) -> Result<LinkTask> {
    profile.validate()?;
    crate::session::validate_name(session).map_err(anyhow::Error::msg)?;
    let binary = profile
        .remote_binary
        .as_deref()
        .ok_or_else(|| anyhow!("machine `{}` has no verified remote binary", profile.id))?;
    start_with_mode(
        profile,
        binary,
        session,
        generation,
        BridgeMode::ExistingOnly,
        notify,
    )
}

fn start_child(
    profile: &MachineProfile,
    session: &str,
    generation: u64,
    mut child: Child,
    mut notify: impl FnMut(LinkEvent) -> bool + Send + 'static,
) -> Result<LinkTask> {
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("remote session SSH stdout was not captured"));
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("remote session SSH stdin was not captured"));
    let (stdout, stdin) = match (stdout, stdin) {
        (Ok(stdout), Ok(stdin)) => (stdout, stdin),
        (stdout, stdin) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(stdout
                .err()
                .or_else(|| stdin.err())
                .expect("one SSH pipe was not captured"));
        }
    };
    let (send, receive) = mpsc::sync_channel::<Option<Vec<u8>>>(INPUT_QUEUE + CONTROL_QUEUE);
    let control = LinkControl {
        writer: send,
        child: Arc::new(Mutex::new(child)),
        closed: Arc::new(AtomicBool::new(false)),
        queued: Arc::default(),
        input_queue: INPUT_QUEUE,
        control_queue: CONTROL_QUEUE,
    };
    let writer_control = control.clone();
    let input_writer = thread::Builder::new()
        .name("machine-input".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            let mut stdin = stdin;
            while !writer_control.closed.load(Ordering::Acquire) {
                match receive.recv() {
                    Ok(Some(bytes)) => {
                        let written = stdin.write_all(&bytes).and_then(|()| stdin.flush());
                        Queued::taken(&writer_control.queued, bytes.len());
                        if written.is_err() {
                            break;
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
            writer_control.close();
        });
    let input_writer = match input_writer {
        Ok(handle) => handle,
        Err(error) => {
            control.close();
            let _ = control.child.lock().unwrap().wait();
            return Err(error.into());
        }
    };

    let machine_id = profile.id.clone();
    let session = session.to_string();
    let reader_session = session.clone();
    let cleanup = control.clone();
    let reader = thread::Builder::new()
        .name("machine-session".to_string())
        .stack_size(256 * 1024)
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            let welcome = protocol::read_welcome_message(&mut reader)
                .map(|(version, error)| ServerMessage::Welcome { version, error });
            match welcome {
                Ok(message) => {
                    if !notify(LinkEvent::Message {
                        machine_id: machine_id.clone(),
                        session: reader_session.clone(),
                        generation,
                        message,
                    }) {
                        cleanup.close();
                        let _ = input_writer.join();
                        let _ = cleanup
                            .child
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .wait();
                        return;
                    }
                }
                Err(error) => {
                    let _ = notify(LinkEvent::Disconnected {
                        machine_id,
                        session: reader_session,
                        generation,
                        reason: if error.kind() == std::io::ErrorKind::UnexpectedEof {
                            "SSH connection closed".to_string()
                        } else {
                            "remote session protocol failed".to_string()
                        },
                    });
                    cleanup.close();
                    let _ = input_writer.join();
                    let _ = cleanup
                        .child
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .wait();
                    return;
                }
            }
            loop {
                match protocol::read_message::<_, ServerMessage>(&mut reader) {
                    Ok(message) => {
                        if !notify(LinkEvent::Message {
                            machine_id: machine_id.clone(),
                            session: reader_session.clone(),
                            generation,
                            message,
                        }) {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = notify(LinkEvent::Disconnected {
                            machine_id,
                            session: reader_session,
                            generation,
                            reason: if error.kind() == std::io::ErrorKind::UnexpectedEof {
                                "SSH connection closed".to_string()
                            } else {
                                "remote session protocol failed".to_string()
                            },
                        });
                        break;
                    }
                }
            }
            cleanup.close();
            let _ = input_writer.join();
            let _ = cleanup
                .child
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .wait();
        });
    let reader = match reader {
        Ok(handle) => handle,
        Err(error) => {
            control.close();
            let _ = control.child.lock().unwrap().wait();
            return Err(error.into());
        }
    };
    Ok(LinkTask { control, reader })
}

fn command(
    profile: &MachineProfile,
    binary: &str,
    session: &str,
    mode: BridgeMode,
) -> Result<Command> {
    let mut command = super::ssh_command(&profile.destination, true);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::platform::no_window(&mut command);
    let bridge_mode = match mode {
        BridgeMode::ExistingOnly => "--existing-only",
        BridgeMode::StartIfMissing => "--start-if-missing",
    };
    super::command::append(
        &mut command,
        binary,
        &["--session", session, "remote-client-bridge", bridge_mode],
    )?;
    Ok(command)
}

/// Prove that the selected remote server can complete the same native client
/// negotiation used by the persistent machine supervisor. This foreground
/// check may start a missing server, but the bridge mode explicitly forbids
/// recycling an existing one.
pub(crate) fn verify_endpoint(profile: &MachineProfile, session: &str) -> Result<EndpointProof> {
    verify_endpoint_with_mode(profile, session, BridgeMode::StartIfMissing)
}

pub(crate) fn verify_existing_endpoint(
    profile: &MachineProfile,
    session: &str,
) -> Result<EndpointProof> {
    verify_endpoint_with_mode(profile, session, BridgeMode::ExistingOnly)
}

fn verify_endpoint_with_mode(
    profile: &MachineProfile,
    session: &str,
    mode: BridgeMode,
) -> Result<EndpointProof> {
    profile.validate()?;
    crate::session::validate_name(session).map_err(anyhow::Error::msg)?;
    let binary = profile
        .remote_binary
        .as_deref()
        .ok_or_else(|| anyhow!("machine `{}` has no verified remote binary", profile.id))?;
    let (send, receive) = mpsc::sync_channel(16);
    let task = start_with_mode(profile, binary, session, 0, mode, move |event| {
        send.try_send(event).is_ok()
    })?;
    let result = (|| {
        task.control.send(&ClientMessage::Hello {
            version: protocol::PROTOCOL_VERSION,
            cols: 80,
            rows: 24,
        })?;
        let deadline = Instant::now() + VERIFY_TIMEOUT;
        let mut welcomed = false;
        let mut ready = false;
        let mut boot_id = None;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(anyhow!("remote Luvus endpoint verification timed out"));
            }
            let event = receive
                .recv_timeout(remaining)
                .map_err(|_| anyhow!("remote Luvus endpoint verification timed out"))?;
            match event {
                LinkEvent::Message { message, .. } => match message {
                    ServerMessage::Welcome { version, error } => {
                        if let Some(error) = error {
                            return Err(anyhow!("remote Luvus rejected the client: {error}"));
                        }
                        if version != protocol::PROTOCOL_VERSION {
                            return Err(anyhow!(
                                "remote display protocol {version} does not match local {}",
                                protocol::PROTOCOL_VERSION
                            ));
                        }
                        welcomed = true;
                    }
                    ServerMessage::Ready { probe_terminal, .. } if welcomed => {
                        if probe_terminal {
                            task.control.send(&ClientMessage::TerminalColors(None))?;
                        }
                        task.control.send(&ClientMessage::CellPixels {
                            cell_width_px: 0,
                            cell_height_px: 0,
                        })?;
                        task.control.send(&ClientMessage::ShellDockLayout(
                            protocol::ShellDockLayout {
                                owns_workspaces: true,
                                owns_session_chrome: true,
                                rows: 1,
                                leading: true,
                                ..protocol::ShellDockLayout::default()
                            },
                        ))?;
                        task.control.send(&ClientMessage::SurfaceInterest(
                            protocol::SurfaceInterest::Suspended,
                        ))?;
                        ready = true;
                    }
                    ServerMessage::EndpointIdentity {
                        boot_id: remote_boot_id,
                        session: remote_session,
                    } if ready => {
                        if remote_session != session {
                            return Err(anyhow!(
                                "remote endpoint selected session `{remote_session}` instead of `{session}`"
                            ));
                        }
                        boot_id = Some(remote_boot_id);
                    }
                    ServerMessage::ShellWorkspaces(workspaces) if ready && boot_id.is_some() => {
                        return Ok(EndpointProof {
                            session: session.to_string(),
                            boot_id: boot_id.expect("guarded above"),
                            workspace_count: workspaces.len(),
                        });
                    }
                    _ => {}
                },
                LinkEvent::Disconnected { reason, .. } => {
                    return Err(anyhow!("remote Luvus endpoint closed: {reason}"));
                }
            }
        }
    })();
    task.control.close();
    let _ = task.reader.join();
    result
}

fn start_with_mode(
    profile: &MachineProfile,
    binary: &str,
    session: &str,
    generation: u64,
    mode: BridgeMode,
    notify: impl FnMut(LinkEvent) -> bool + Send + 'static,
) -> Result<LinkTask> {
    let child = command(profile, binary, session, mode)?
        .spawn()
        .context("failed to launch remote session SSH connection")?;
    start_child(profile, session, generation, child, notify)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persistent_endpoint_uses_native_remote_client_bridge() {
        let mut profile = MachineProfile::new("box".into(), "dev@box".into());
        profile.remote_binary = Some("/home/dev/.local/bin/luvus".into());
        let command = command(
            &profile,
            profile.remote_binary.as_deref().unwrap(),
            "review",
            BridgeMode::ExistingOnly,
        )
        .unwrap();
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            args.iter().filter(|arg| arg.as_str() == "dev@box").count(),
            1
        );
        assert!(args.windows(2).any(|pair| pair == ["--session", "review"]));
        assert!(args.ends_with(&[
            "remote-client-bridge".to_string(),
            "--existing-only".to_string()
        ]));
    }

    #[test]
    fn windows_binary_is_passed_as_one_argument() {
        let mut profile = MachineProfile::new("win".into(), "winbox".into());
        profile.remote_binary = Some(r"C:\Users\dev\AppData\Local\luvus\luvus.exe".into());
        let command = command(
            &profile,
            profile.remote_binary.as_deref().unwrap(),
            "default",
            BridgeMode::ExistingOnly,
        )
        .unwrap();
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            args.iter()
                .filter(|arg| arg.as_str() == r"C:\Users\dev\AppData\Local\luvus\luvus.exe")
                .count(),
            1
        );
        assert!(args.ends_with(&[
            "remote-client-bridge".to_string(),
            "--existing-only".to_string()
        ]));
    }

    #[test]
    fn two_quick_switches_fit_behind_a_full_input_queue() {
        // SSH has not taken anything yet.
        let (control, unread) = LinkControl::unread(INPUT_QUEUE, CONTROL_QUEUE);
        let typed = ClientMessage::Paste("x".into());
        for _ in 0..INPUT_QUEUE {
            control.send(&typed).unwrap();
        }
        let error = control.send(&typed).unwrap_err();
        assert!(error.is::<InputQueueFull>());
        for _ in 0..2 * 9 {
            control
                .send(&ClientMessage::HealthCheck { nonce: 1 })
                .unwrap();
        }
        // SSH being behind is told apart from a connection that is gone.
        let error =
            std::iter::repeat_with(|| control.send(&ClientMessage::HealthCheck { nonce: 1 }))
                .find_map(Result::err)
                .unwrap();
        assert!(error.is::<InputQueueFull>());
        // Input gets room again only once SSH takes some of it.
        unread.try_recv().unwrap();
        assert!(control.send(&typed).is_err());
        while unread.try_recv().is_ok() {}
        control.send(&typed).unwrap();
        drop(unread);
        let error = control
            .send(&ClientMessage::HealthCheck { nonce: 1 })
            .unwrap_err();
        assert!(!error.is::<InputQueueFull>());
        let _ = control.child.lock().unwrap().wait();
    }
}
