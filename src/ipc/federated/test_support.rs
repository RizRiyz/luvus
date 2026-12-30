//! Deterministic in-process test fixture for `FederatedShell`, `FederatedDock`,
//! and `HostDisplay` — no real Unix sockets, child processes, or wall-clock waits.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use ratatui::backend::{Backend, ClearType, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Rect, Size};
use ratatui::{Terminal, TerminalOptions, Viewport};

use crate::ipc::protocol::{self, ClientMessage, FrameData, ServerMessage};
use crate::machine::catalog::{LoadedCatalog, MachineProfile};
use crate::machine::link::LinkEvent;

use super::dock::FederatedDock;
use super::host_display::{ClientExit, HostCapabilities, HostDisplay};
use super::shell::{
    new_machine_runtime, Endpoint, FederatedShell, MachineState, SendError, ShellCommand,
    ShellConfig, ShellEnv, ShellEvent, ShellTransport,
};

#[derive(Default)]
pub(super) struct Output {
    pub(super) bytes: Vec<u8>,
    cursor: Position,
    pub(super) size: Option<Size>,
}

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Backend for Output {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, cells: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        for (x, y, c) in cells {
            write!(self, "\x1b[{};{}H{}", y + 1, x + 1, c.symbol())?;
        }
        Ok(())
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.write_all(b"<hide>")
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.write_all(b"<show>")
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        Ok(self.cursor)
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, p: P) -> io::Result<()> {
        self.cursor = p.into();
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        self.write_all(b"<clear>")
    }

    fn clear_region(&mut self, _: ClearType) -> io::Result<()> {
        Ok(())
    }

    fn size(&self) -> io::Result<Size> {
        Ok(self.size.unwrap_or(Size::new(80, 24)))
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        let size = self.size.unwrap_or(Size::new(80, 24));
        Ok(WindowSize {
            columns_rows: size,
            pixels: Size::new(size.width * 10, size.height * 10),
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn is_input_msg(message: &ClientMessage) -> bool {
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

#[derive(Default)]
pub(super) struct FakeRemoteQueue {
    pub(super) connected: bool,
    pub(super) input_cap: Option<usize>,
    pub(super) control_cap: Option<usize>,
    pub(super) queued: VecDeque<ClientMessage>,
    pub(super) closed_count: usize,
    pub(super) fail_next: VecDeque<Option<SendError>>,
}

impl FakeRemoteQueue {
    fn online(input_cap: Option<usize>, control_cap: Option<usize>) -> Self {
        Self {
            connected: true,
            input_cap,
            control_cap,
            queued: VecDeque::new(),
            closed_count: 0,
            fail_next: VecDeque::new(),
        }
    }

    fn send(&mut self, message: &ClientMessage) -> std::result::Result<(), SendError> {
        if let Some(Some(error)) = self.fail_next.pop_front() {
            return Err(error);
        }
        if !self.connected {
            return Err(SendError::RemoteClosed(
                "remote session connection is unavailable".into(),
            ));
        }
        if let Some(input_cap) = self.input_cap {
            let cap = if is_input_msg(message) {
                input_cap
            } else {
                input_cap.saturating_add(self.control_cap.unwrap_or(0))
            };
            if self.queued.len() >= cap {
                return Err(SendError::QueueFull);
            }
        }
        self.queued.push_back(message.clone());
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct FakeTransport {
    pub(super) local_out: VecDeque<ClientMessage>,
    pub(super) local_fail_next: VecDeque<Option<SendError>>,
    pub(super) local_closed: bool,
    pub(super) remotes: HashMap<(String, String), FakeRemoteQueue>,
    pub(super) activated_links: Vec<(String, String, u64)>,
    pub(super) discarded_links: Vec<(String, String, u64)>,
}

impl ShellTransport for FakeTransport {
    fn send_local(&mut self, message: &ClientMessage) -> std::result::Result<(), SendError> {
        if let Some(Some(error)) = self.local_fail_next.pop_front() {
            return Err(error);
        }
        if self.local_closed {
            return Err(SendError::LocalFatal(anyhow!("local socket closed")));
        }
        self.local_out.push_back(message.clone());
        Ok(())
    }

    fn send_remote(
        &mut self,
        machine_id: &str,
        session: &str,
        message: &ClientMessage,
    ) -> std::result::Result<(), SendError> {
        let Some(queue) = self
            .remotes
            .get_mut(&(machine_id.to_string(), session.to_string()))
        else {
            return Err(SendError::RemoteClosed(
                "remote session connection is unavailable".into(),
            ));
        };
        queue.send(message)
    }

    fn activate_link(&mut self, machine_id: &str, session: &str, generation: u64) {
        self.activated_links
            .push((machine_id.to_string(), session.to_string(), generation));
        self.remotes
            .entry((machine_id.to_string(), session.to_string()))
            .or_insert_with(|| FakeRemoteQueue::online(None, None))
            .connected = true;
    }

    fn discard_link(&mut self, machine_id: &str, session: &str, generation: u64) {
        self.discarded_links
            .push((machine_id.to_string(), session.to_string(), generation));
    }

    fn close_remote(&mut self, machine_id: &str, session: &str) {
        if let Some(queue) = self
            .remotes
            .get_mut(&(machine_id.to_string(), session.to_string()))
        {
            queue.connected = false;
            queue.closed_count += 1;
        }
    }

    fn is_remote_connected(&self, machine_id: &str, session: &str) -> bool {
        self.remotes
            .get(&(machine_id.to_string(), session.to_string()))
            .is_some_and(|queue| queue.connected)
    }
}

pub(super) struct FakeEnv {
    pub(super) viewport: (u16, u16),
    pub(super) profiles: Vec<MachineProfile>,
    pub(super) catalog: Option<std::result::Result<LoadedCatalog, String>>,
}

impl Default for FakeEnv {
    fn default() -> Self {
        Self {
            viewport: (80, 24),
            profiles: Vec::new(),
            catalog: None,
        }
    }
}

impl ShellEnv for FakeEnv {
    fn viewport_size(&self) -> Result<(u16, u16)> {
        Ok(self.viewport)
    }

    fn load_catalog(&mut self) -> Result<LoadedCatalog> {
        match &self.catalog {
            Some(Ok(loaded)) => Ok(LoadedCatalog {
                catalog: loaded.catalog.clone(),
                warnings: loaded.warnings.clone(),
            }),
            Some(Err(err)) => Err(anyhow!("{err}")),
            None => Ok(LoadedCatalog {
                catalog: crate::machine::catalog::Catalog {
                    machines: self.profiles.clone(),
                    ..crate::machine::catalog::Catalog::default()
                },
                warnings: Vec::new(),
            }),
        }
    }
}

pub(super) struct ShellFixture {
    pub(super) shell: FederatedShell,
    pub(super) display: HostDisplay<Output>,
    pub(super) transport: FakeTransport,
    pub(super) env: FakeEnv,
    pub(super) now: Instant,
    pub(super) commands: Vec<ShellCommand>,
}

impl ShellFixture {
    pub(super) fn new() -> Self {
        Self::with_profiles(Vec::new())
    }

    pub(super) fn with_profiles(profiles: Vec<MachineProfile>) -> Self {
        let now = Instant::now();
        let terminal = Terminal::with_options(
            Output::default(),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 80, 24)),
            },
        )
        .unwrap();
        let display = HostDisplay::with_terminal(terminal, true, false);
        let env = FakeEnv {
            profiles: profiles.clone(),
            ..FakeEnv::default()
        };
        let shell = FederatedShell::new(
            profiles,
            ShellConfig {
                truecolor: true,
                host_shares_local_fs: true,
                local_generation: 0,
                capabilities: HostCapabilities::default(),
                dock: FederatedDock::default(),
            },
            now,
        );
        Self {
            shell,
            display,
            transport: FakeTransport::default(),
            env,
            now,
            commands: Vec::new(),
        }
    }

    pub(super) fn set_viewport(&mut self, cols: u16, rows: u16) {
        self.env.viewport = (cols, rows);
        self.display.backend_mut().size = Some(Size::new(cols, rows));
    }

    pub(super) fn advance(&mut self, delta: Duration) {
        self.now += delta;
    }

    pub(super) fn handle(&mut self, event: ShellEvent) -> Result<()> {
        let commands = self
            .shell
            .handle(event, self.now, &mut self.transport, &mut self.env)?;
        self.apply_commands(commands)
    }

    pub(super) fn tick(&mut self) -> Result<()> {
        let commands = self
            .shell
            .tick(self.now, &mut self.transport, &mut self.env)?;
        self.apply_commands(commands)
    }

    fn apply_commands(&mut self, commands: Vec<ShellCommand>) -> Result<()> {
        for command in commands {
            match command {
                ShellCommand::PaintFrame {
                    frame,
                    allow_local_file_links,
                    hide_placements_after,
                } => {
                    self.display.paint_frame(
                        &frame,
                        allow_local_file_links,
                        true,
                        hide_placements_after,
                    )?;
                }
                ShellCommand::PaintDiff {
                    diff,
                    hide_placements_after,
                } => {
                    self.display.paint_diff(&diff, hide_placements_after)?;
                }
                ShellCommand::PaintDock => {
                    self.shell.dock.paint(
                        &mut self.display,
                        &self.shell.machines,
                        &self.shell.active,
                        self.now,
                    )?;
                }
                other => self.commands.push(other),
            }
        }
        Ok(())
    }

    pub(super) fn local(&mut self, message: ServerMessage) -> Result<()> {
        self.handle(ShellEvent::Local(0, message))
    }

    pub(super) fn remote(
        &mut self,
        machine_id: &str,
        session: &str,
        message: ServerMessage,
    ) -> Result<()> {
        let generation = self
            .shell
            .machines
            .get(machine_id)
            .and_then(|machine| machine.endpoint(session))
            .map(|runtime| runtime.generation)
            .unwrap_or(0);
        self.handle(ShellEvent::Link(LinkEvent::Message {
            machine_id: machine_id.to_string(),
            session: session.to_string(),
            generation,
            message,
        }))
    }

    pub(super) fn input(&mut self, message: ClientMessage) -> Result<()> {
        self.handle(ShellEvent::Input(message))
    }

    pub(super) fn disconnect(
        &mut self,
        machine_id: &str,
        session: &str,
        reason: &str,
    ) -> Result<()> {
        let generation = self
            .shell
            .machines
            .get(machine_id)
            .and_then(|machine| machine.endpoint(session))
            .map(|runtime| runtime.generation)
            .unwrap_or(0);
        self.handle(ShellEvent::Link(LinkEvent::Disconnected {
            machine_id: machine_id.to_string(),
            session: session.to_string(),
            generation,
            reason: reason.to_string(),
        }))
    }

    pub(super) fn add_online_machine(
        &mut self,
        id: &str,
        input_cap: Option<usize>,
        control_cap: Option<usize>,
    ) {
        let profile = MachineProfile::new(id.to_string(), id.to_string());
        let mut machine = new_machine_runtime(profile.clone(), self.now);
        machine.selected_session = "default".into();
        machine.runtime.state = MachineState::Online;
        machine.runtime.generation = 1;
        machine.runtime.welcomed = true;
        machine.runtime.ready = true;
        machine.runtime.boot_id = Some(1);
        self.shell.machines.insert(id.to_string(), machine);
        self.shell.sync_dock_rows_snapshot();
        self.env.profiles.retain(|existing| existing.id != id);
        self.env.profiles.push(profile);
        self.transport.remotes.insert(
            (id.to_string(), "default".to_string()),
            FakeRemoteQueue::online(input_cap, control_cap),
        );
    }

    pub(super) fn paint_dock(&mut self) -> Result<()> {
        self.shell.dock.paint(
            &mut self.display,
            &self.shell.machines,
            &self.shell.active,
            self.now,
        )
    }

    pub(super) fn take_local(&mut self) -> Option<ClientMessage> {
        self.transport.local_out.pop_front()
    }

    pub(super) fn take_remote(&mut self, machine_id: &str, session: &str) -> Option<ClientMessage> {
        self.transport
            .remotes
            .get_mut(&(machine_id.to_string(), session.to_string()))
            .and_then(|queue| queue.queued.pop_front())
    }

    pub(super) fn drain_remote(&mut self, machine_id: &str, session: &str) -> Vec<ClientMessage> {
        self.transport
            .remotes
            .get_mut(&(machine_id.to_string(), session.to_string()))
            .map(|queue| queue.queued.drain(..).collect())
            .unwrap_or_default()
    }

    pub(super) fn output_bytes(&self) -> &[u8] {
        &self.display.backend().bytes
    }

    pub(super) fn clear_output(&mut self) {
        self.display.backend_mut().bytes.clear();
    }

    pub(super) fn output_plain_text(&self) -> String {
        let mut text = String::new();
        let mut escape = false;
        for ch in String::from_utf8_lossy(&self.display.backend().bytes).chars() {
            match ch {
                '\x1b' => escape = true,
                _ if escape => escape = !ch.is_ascii_alphabetic(),
                _ => text.push(ch),
            }
        }
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    pub(super) fn exits(&self) -> Vec<&ClientExit> {
        self.commands
            .iter()
            .filter_map(|cmd| match cmd {
                ShellCommand::Exit(exit) => Some(exit),
                _ => None,
            })
            .collect()
    }

    pub(super) fn endpoint(&self) -> &Endpoint {
        &self.shell.active
    }
}

pub(super) fn empty_frame(cols: u16, rows: u16) -> FrameData {
    let mut f = protocol::frame_from_buffer(
        &ratatui::buffer::Buffer::empty(Rect::new(0, 0, cols, rows)),
        Some((3, 4)),
        true,
        protocol::HostCursorStyle::default(),
    );
    f.graphics = b"\x1b_Ga=t,i=10000;AAAA\x1b\\\x1b_Ga=p,i=10000,p=1;\x1b\\".to_vec();
    f
}
