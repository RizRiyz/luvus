//! Thin-client remote-session shell.
//!
//! The selected Luvus server renders the product UI; the client shell owns the
//! owner-local profile form, endpoint rows appended to Workspaces, direct
//! native-protocol SSH endpoints, and generation-fenced surface switching via
//! [`shell::FederatedShell`], [`dock::FederatedDock`], and
//! [`host_display::HostDisplay`].

use std::collections::HashMap;
use std::io::BufReader;
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender as Sender};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::Result;
use ratatui::crossterm::event::Event;

use crate::ipc::protocol::{self, ClientMessage, ServerMessage};
use crate::ipc::transport::Conn;
use crate::machine::catalog::{LoadedCatalog, MachineProfile};
use crate::machine::link::{self, InputQueueFull, LinkTask};

mod dock;
mod graphics;
pub(super) mod host_display;
mod shell;

#[cfg(all(test, unix))]
mod graphics_tests;
#[cfg(all(test, unix))]
mod restore_tests;
#[cfg(all(test, unix))]
mod test_support;
#[cfg(test)]
mod tests;

use dock::FederatedDock;
use host_display::{
    ClientExit, HandshakeOutcome, HandshakeProbes, HandshakeRequest, HostCapabilities, HostDisplay,
};
use shell::{
    Endpoint, FederatedShell, SendError, ShellCommand, ShellConfig, ShellEnv, ShellEvent,
    ShellTransport,
};

enum LiveEvent {
    Shell(ShellEvent),
    LinkStarted {
        machine_id: String,
        session: String,
        generation: u64,
        result: std::result::Result<LinkTask, String>,
    },
}

struct LiveTransport {
    local_writer: Arc<Mutex<Conn>>,
    links: HashMap<(String, String), LinkTask>,
    staged: HashMap<(String, String, u64), LinkTask>,
}

impl LiveTransport {
    fn new(local_writer: Arc<Mutex<Conn>>) -> Self {
        Self {
            local_writer,
            links: HashMap::new(),
            staged: HashMap::new(),
        }
    }

    fn stage_link(&mut self, machine_id: String, session: String, generation: u64, task: LinkTask) {
        if let Some(replaced) = self.staged.insert((machine_id, session, generation), task) {
            replaced.control.close();
        }
    }

    fn remote_control(
        &self,
        machine_id: &str,
        session: &str,
    ) -> Option<crate::machine::link::LinkControl> {
        self.links
            .get(&(machine_id.to_string(), session.to_string()))
            .map(|task| task.control.clone())
    }
}

impl Drop for LiveTransport {
    fn drop(&mut self) {
        for task in self.links.values() {
            task.control.close();
        }
        for task in self.staged.values() {
            task.control.close();
        }
    }
}

impl ShellTransport for LiveTransport {
    fn send_local(&mut self, message: &ClientMessage) -> std::result::Result<(), SendError> {
        send_local_conn(&self.local_writer, message).map_err(SendError::LocalFatal)
    }

    fn send_remote(
        &mut self,
        machine_id: &str,
        session: &str,
        message: &ClientMessage,
    ) -> std::result::Result<(), SendError> {
        let Some(task) = self
            .links
            .get(&(machine_id.to_string(), session.to_string()))
        else {
            return Err(SendError::RemoteClosed(
                "remote session connection is unavailable".into(),
            ));
        };
        task.control.send(message).map_err(|error| {
            if error.is::<InputQueueFull>() {
                SendError::QueueFull
            } else {
                SendError::RemoteClosed(error.to_string())
            }
        })
    }

    fn activate_link(&mut self, machine_id: &str, session: &str, generation: u64) {
        let key = (machine_id.to_string(), session.to_string());
        if let Some(task) =
            self.staged
                .remove(&(machine_id.to_string(), session.to_string(), generation))
        {
            if let Some(previous) = self.links.insert(key, task) {
                previous.control.close();
            }
        }
    }

    fn discard_link(&mut self, machine_id: &str, session: &str, generation: u64) {
        if let Some(task) =
            self.staged
                .remove(&(machine_id.to_string(), session.to_string(), generation))
        {
            task.control.close();
        }
    }

    fn close_remote(&mut self, machine_id: &str, session: &str) {
        if let Some(task) = self
            .links
            .remove(&(machine_id.to_string(), session.to_string()))
        {
            task.control.close();
        }
    }

    fn is_remote_connected(&self, machine_id: &str, session: &str) -> bool {
        self.links
            .contains_key(&(machine_id.to_string(), session.to_string()))
    }
}

struct LiveEnv<'a> {
    display: &'a HostDisplay<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
}

impl ShellEnv for LiveEnv<'_> {
    fn viewport_size(&self) -> Result<(u16, u16)> {
        self.display.size()
    }

    fn load_catalog(&mut self) -> Result<LoadedCatalog> {
        crate::machine::catalog::load()
    }
}

fn send_local_conn(writer: &Arc<Mutex<Conn>>, message: &ClientMessage) -> Result<()> {
    let mut writer = writer.lock().unwrap_or_else(|error| error.into_inner());
    protocol::write_message(&mut *writer, message)?;
    Ok(())
}

pub(super) fn run(reader: Conn, writer: Conn, profiles: Vec<MachineProfile>) -> Result<()> {
    let _logging = crate::logging::init(crate::logging::Role::Client);
    let mut display = HostDisplay::init_stdio();
    let result = run_inner(reader, writer, profiles, &mut display);
    display.restore_stdio();
    host_display::finish_client_exit(result?, &crate::session::display_name())
}

struct LocalNegotiation {
    events_tx: Sender<LiveEvent>,
    events_rx: mpsc::Receiver<LiveEvent>,
    outcome: HandshakeOutcome<()>,
}

/// Performs the local attach handshake through `CellPixels`, starting the
/// background local reader immediately after `Ready` so Windows named pipes
/// cannot deadlock on `EndpointIdentity`.
fn negotiate_local<FC, FG, FS, FR>(
    reader: Conn,
    writer: &mut Conn,
    (cols, rows): (u16, u16),
    generation: u64,
    capabilities: &HostCapabilities,
    probes: HandshakeProbes<FC, FG, FS, FR>,
) -> Result<LocalNegotiation>
where
    FC: FnOnce() -> crate::terminal::theme_probe::ProbeResult,
    FG: FnOnce() -> (Option<bool>, Vec<Event>),
    FS: FnOnce() -> (Option<(u16, u16)>, Vec<Event>),
    FR: FnOnce() -> bool,
{
    let (events_tx, events_rx) = mpsc::sync_channel(8);
    let tx_for_reader = events_tx.clone();
    let outcome = host_display::negotiate_session(
        BufReader::new(reader),
        writer,
        HandshakeRequest {
            cols,
            rows,
            input_started: false,
        },
        capabilities,
        move |reader| start_local_reader(reader, tx_for_reader, generation),
        probes,
    )?;
    Ok(LocalNegotiation {
        events_tx,
        events_rx,
        outcome,
    })
}

fn run_inner(
    reader: Conn,
    mut writer: Conn,
    profiles: Vec<MachineProfile>,
    display: &mut HostDisplay<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
) -> Result<ClientExit> {
    let host_shares_local_fs = host_display::host_terminal_shares_local_filesystem();
    let capabilities = HostCapabilities::default();
    let (cols, rows) = display.size()?;
    let local_generation = 0u64;
    let LocalNegotiation {
        events_tx,
        events_rx,
        outcome,
    } = negotiate_local(
        reader,
        &mut writer,
        (cols, rows),
        local_generation,
        &capabilities,
        HandshakeProbes::host(),
    )?;

    let mut shell = FederatedShell::new(
        profiles,
        ShellConfig {
            truecolor: display.truecolor(),
            host_shares_local_fs,
            local_generation,
            capabilities: capabilities.clone(),
            dock: FederatedDock::localized(),
        },
        Instant::now(),
    );
    for message in shell.initial_local_messages() {
        protocol::write_message(&mut writer, &message)?;
    }

    let local_writer = Arc::new(Mutex::new(writer));
    let mut transport = LiveTransport::new(Arc::clone(&local_writer));

    display.enable_input_modes(crate::window_title(), true);
    #[cfg(windows)]
    start_input_reader(outcome.pending, events_tx.clone(), capabilities.clone())?;
    #[cfg(not(windows))]
    start_input_reader(
        outcome.pending,
        outcome.partial,
        events_tx.clone(),
        capabilities.clone(),
    )?;

    let mut exit = ClientExit::Done;
    loop {
        let now = Instant::now();
        let commands = {
            let mut env = LiveEnv { display };
            shell.tick(now, &mut transport, &mut env)?
        };
        if let Some(done) = execute_commands(
            commands,
            &mut shell,
            display,
            &mut transport,
            &events_tx,
            now,
        )? {
            exit = done;
            break;
        }

        let timeout = shell
            .next_deadline()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let event = match timeout {
            Some(timeout) => match events_rx.recv_timeout(timeout) {
                Ok(event) => Some(event),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            },
            None => match events_rx.recv() {
                Ok(event) => Some(event),
                Err(_) => break,
            },
        };
        let Some(event) = event else {
            continue;
        };
        let shell_event = match event {
            LiveEvent::Shell(event) => event,
            LiveEvent::LinkStarted {
                machine_id,
                session,
                generation,
                result,
            } => {
                let status = match result {
                    Ok(task) => {
                        transport.stage_link(machine_id.clone(), session.clone(), generation, task);
                        Ok(())
                    }
                    Err(error) => Err(error),
                };
                ShellEvent::Started {
                    machine_id,
                    session,
                    generation,
                    result: status,
                }
            }
        };
        let now = Instant::now();
        let commands = {
            let mut env = LiveEnv { display };
            shell.handle(shell_event, now, &mut transport, &mut env)?
        };
        if let Some(done) = execute_commands(
            commands,
            &mut shell,
            display,
            &mut transport,
            &events_tx,
            now,
        )? {
            exit = done;
            break;
        }
    }

    Ok(exit)
}

fn execute_commands(
    commands: Vec<ShellCommand>,
    shell: &mut FederatedShell,
    display: &mut HostDisplay<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
    transport: &mut LiveTransport,
    events_tx: &Sender<LiveEvent>,
    now: Instant,
) -> Result<Option<ClientExit>> {
    for command in commands {
        match command {
            ShellCommand::PaintFrame {
                frame,
                allow_local_file_links,
                hide_placements_after,
            } => {
                display.paint_frame(&frame, allow_local_file_links, true, hide_placements_after)?;
            }
            ShellCommand::PaintDiff {
                diff,
                hide_placements_after,
            } => {
                display.paint_diff(&diff, hide_placements_after)?;
            }
            ShellCommand::PaintDock => {
                shell
                    .dock
                    .paint(display, &shell.machines, &shell.active, now)?;
            }
            ShellCommand::Effect(effect) => {
                host_display::apply_host_effect(&effect, crate::clipboard::local_completion());
            }
            ShellCommand::ClipboardTracked {
                text,
                endpoint,
                receipt,
            } => {
                let completion = crate::clipboard::local_completion();
                match endpoint {
                    Endpoint::Local => {
                        let writer = Arc::clone(&transport.local_writer);
                        host_display::apply_tracked_clipboard(&text, completion, move || {
                            let _ = send_local_conn(
                                &writer,
                                &ClientMessage::ClipboardSucceeded { receipt },
                            );
                        });
                    }
                    Endpoint::Remote {
                        machine_id,
                        session,
                    } => {
                        let control = transport.remote_control(&machine_id, &session);
                        host_display::apply_tracked_clipboard(&text, completion, move || {
                            if let Some(control) = control {
                                let _ =
                                    control.send(&ClientMessage::ClipboardSucceeded { receipt });
                            }
                        });
                    }
                }
            }
            ShellCommand::ProbeHostGraphics { endpoint } => {
                if let Some(message) = host_display::probe_host_graphics_reply(&shell.capabilities)
                {
                    match endpoint {
                        Endpoint::Local => {
                            let _ = transport.send_local(&message);
                        }
                        Endpoint::Remote {
                            machine_id,
                            session,
                        } => {
                            let _ = transport.send_remote(&machine_id, &session, &message);
                        }
                    }
                }
            }
            ShellCommand::RequestKittyGraphics => {
                let _ =
                    crate::terminal::theme_probe::request_kitty_graphics(&mut std::io::stdout());
            }
            ShellCommand::StartLink {
                profile,
                session,
                generation,
                cols,
                rows,
            } => {
                let events = events_tx.clone();
                let machine_id = profile.id.clone();
                if let Err(error) = std::thread::Builder::new()
                    .name("machine-connect".into())
                    .stack_size(256 * 1024)
                    .spawn(move || {
                        let messages = events.clone();
                        let result =
                            link::start(&profile, &session, generation, cols, rows, move |event| {
                                messages
                                    .send(LiveEvent::Shell(ShellEvent::Link(event)))
                                    .is_ok()
                            })
                            .map_err(|error| error.to_string());
                        if let Err(error) = events.send(LiveEvent::LinkStarted {
                            machine_id: profile.id,
                            session,
                            generation,
                            result,
                        }) {
                            if let LiveEvent::LinkStarted {
                                result: Ok(task), ..
                            } = error.0
                            {
                                task.control.close();
                            }
                        }
                    })
                {
                    if let Some(runtime) = shell
                        .machines
                        .get_mut(&machine_id)
                        .map(|machine| &mut machine.runtime)
                    {
                        runtime.state = shell::MachineState::Attention(error.to_string());
                    }
                }
            }
            ShellCommand::CreateMachine {
                label,
                destination,
                session,
                approved,
            } => {
                let events = events_tx.clone();
                std::thread::Builder::new()
                    .name("machine-create".to_string())
                    .stack_size(512 * 1024)
                    .spawn(move || {
                        let result =
                            crate::machine::add_profile(label, destination, session, approved)
                                .map_err(|error| error.to_string());
                        let _ = events.send(LiveEvent::Shell(ShellEvent::MachineCreated(result)));
                    })?;
            }
            ShellCommand::EnableMachine {
                machine_id,
                approved,
            } => {
                let events = events_tx.clone();
                std::thread::Builder::new()
                    .name("machine-enable".into())
                    .stack_size(512 * 1024)
                    .spawn(move || {
                        let result = crate::machine::enable_profile(&machine_id, approved)
                            .map_err(|error| error.to_string());
                        let _ = events.send(LiveEvent::Shell(ShellEvent::MachineCreated(result)));
                    })?;
            }
            ShellCommand::RemoveMachine { machine_id } => {
                let events = events_tx.clone();
                std::thread::Builder::new()
                    .name("machine-remove".to_string())
                    .stack_size(256 * 1024)
                    .spawn(move || {
                        let result = crate::machine::remove_profile(&machine_id)
                            .map_err(|error| error.to_string());
                        let _ = events.send(LiveEvent::Shell(ShellEvent::MachineRemoved {
                            machine_id,
                            result,
                        }));
                    })?;
            }
            ShellCommand::Exit(exit) => return Ok(Some(exit)),
        }
    }
    Ok(None)
}

fn start_local_reader(
    mut reader: BufReader<Conn>,
    events: Sender<LiveEvent>,
    generation: u64,
) -> Result<()> {
    std::thread::Builder::new()
        .name("client-surface".to_string())
        .stack_size(256 * 1024)
        .spawn(move || {
            while let Ok(message) = protocol::read_message::<_, ServerMessage>(&mut reader) {
                if events
                    .send(LiveEvent::Shell(ShellEvent::Local(generation, message)))
                    .is_err()
                {
                    break;
                }
            }
            let _ = events.send(LiveEvent::Shell(ShellEvent::LocalClosed(generation)));
        })?;
    Ok(())
}

fn start_input_reader(
    pending: Vec<Event>,
    #[cfg(not(windows))] partial: crate::terminal::theme_probe::ColorAccumulator,
    events: Sender<LiveEvent>,
    capabilities: HostCapabilities,
) -> Result<()> {
    std::thread::Builder::new()
        .name("client-input".to_string())
        .stack_size(256 * 1024)
        .spawn(move || {
            #[cfg(not(windows))]
            {
                let reports = events.clone();
                let report_caps = capabilities.clone();
                crate::terminal::theme_probe::set_host_report_handler(move |report| {
                    let message = match report {
                        crate::terminal::theme_probe::HostReport::Graphics(supported) => {
                            report_caps.remember_graphics_supported(supported);
                            ClientMessage::HostGraphics { supported }
                        }
                    };
                    let _ = reports.send(LiveEvent::Shell(ShellEvent::Input(message)));
                });
            }
            let input_caps = capabilities.clone();
            let input_events = events.clone();
            let send = move |event| {
                input_caps.event_message(event).is_none_or(|message| {
                    input_events
                        .send(LiveEvent::Shell(ShellEvent::Input(message)))
                        .is_ok()
                })
            };
            #[cfg(windows)]
            {
                let _ = capabilities;
                crate::terminal::host_input::run_input_loop(pending, send);
            }
            #[cfg(not(windows))]
            {
                crate::terminal::theme_probe::run_input_loop(pending, partial, send, |colors| {
                    capabilities.store_colors(Some(colors.clone()));
                    events
                        .send(LiveEvent::Shell(ShellEvent::Input(
                            ClientMessage::TerminalColors(Some(colors)),
                        )))
                        .is_ok()
                });
            }
        })?;
    Ok(())
}
