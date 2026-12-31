//! Deep state machine for the federated thin-client shell.
//!
//! `FederatedShell` owns endpoint runtimes, active/candidate surface selection,
//! modal restoration fences, held input ordering, health/reconnect timers, and
//! [`FederatedDock`] UI state. It runs deterministically behind explicit
//! [`ShellTransport`] and [`ShellEnv`] adapters with an injected `now: Instant`
//! clock and returns [`ShellCommand`]s for display painting, host effects, link
//! startup, and background profile mutations.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;

use crate::ipc::protocol::{
    ClientMessage, FrameData, FrameDiff, ServerMessage, ShellDockLayout, ShellDockRect,
    SurfaceInterest, PROTOCOL_VERSION,
};
use crate::machine::catalog::{LoadedCatalog, MachineProfile};
use crate::machine::link::LinkEvent;

use super::dock::{
    candidate_shell_rect, shell_rect_matches_sidebar_state, DockAction, FederatedDock,
    MachinePopup, OwnedKeyPhase,
};
use super::host_display::{ClientExit, HostCapabilities, HostEffect};

pub(super) const LINK_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const LINK_HEALTH_IDLE: Duration = Duration::from_secs(5);
pub(super) const LINK_HEALTH_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const SURFACE_PREPARE_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const RECONNECT_MAX: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Endpoint {
    Local,
    Remote { machine_id: String, session: String },
}

pub(super) fn same_selection(left: &Endpoint, right: &Endpoint) -> bool {
    match (left, right) {
        (Endpoint::Local, Endpoint::Local) => true,
        (
            Endpoint::Remote {
                machine_id: left_machine,
                session: left_session,
            },
            Endpoint::Remote {
                machine_id: right_machine,
                session: right_session,
            },
        ) => left_machine == right_machine && left_session == right_session,
        _ => false,
    }
}

pub(super) fn allow_host_file_links(
    endpoint: &Endpoint,
    host_terminal_shares_local_filesystem: bool,
) -> bool {
    host_terminal_shares_local_filesystem && matches!(endpoint, Endpoint::Local)
}

pub(super) fn owner_local_session_switch(endpoint: &Endpoint, name: String) -> Option<ClientExit> {
    matches!(endpoint, Endpoint::Local).then_some(ClientExit::SwitchSession(name))
}

#[derive(Clone, Debug)]
pub(super) enum MachineState {
    Disabled,
    Connecting { deadline: Instant },
    Online,
    Reconnecting { at: Instant },
    Attention(String),
}

pub(super) fn machine_can_disconnect(state: &MachineState) -> bool {
    matches!(
        state,
        MachineState::Online | MachineState::Connecting { .. } | MachineState::Reconnecting { .. }
    )
}

pub(super) struct MachineRuntime {
    pub(super) profile: MachineProfile,
    pub(super) selected_session: String,
    pub(super) runtime: SessionRuntime,
}

pub(super) struct SessionRuntime {
    pub(super) workspaces: Vec<crate::ipc::protocol::ShellWorkspace>,
    pub(super) state: MachineState,
    pub(super) generation: u64,
    pub(super) backoff: Duration,
    pub(super) handshake_failures: u8,
    pub(super) last_evidence: Instant,
    pub(super) health_probe: Option<(u64, Instant)>,
    pub(super) welcomed: bool,
    pub(super) ready: bool,
    pub(super) boot_id: Option<u64>,
}

impl MachineRuntime {
    pub(super) fn session(&self) -> String {
        self.selected_session.clone()
    }

    pub(super) fn endpoint(&self, session: &str) -> Option<&SessionRuntime> {
        (self.selected_session == session).then_some(&self.runtime)
    }

    pub(super) fn endpoint_mut(&mut self, session: &str) -> Option<&mut SessionRuntime> {
        (self.selected_session == session).then_some(&mut self.runtime)
    }
}

impl SessionRuntime {
    pub(super) fn status(&self) -> &str {
        match &self.state {
            MachineState::Disabled => "disabled",
            MachineState::Connecting { .. } => "connecting",
            MachineState::Online => "online",
            MachineState::Reconnecting { .. } => "reconnecting",
            MachineState::Attention(_) => "attention",
        }
    }

    pub(super) fn attention_reason(&self) -> Option<&str> {
        match &self.state {
            MachineState::Attention(reason) => Some(reason),
            _ => None,
        }
    }
}

pub(super) fn new_session_runtime(enabled: bool, generation: u64, now: Instant) -> SessionRuntime {
    SessionRuntime {
        workspaces: Vec::new(),
        state: if enabled {
            MachineState::Reconnecting { at: now }
        } else {
            MachineState::Disabled
        },
        generation,
        backoff: Duration::from_secs(1),
        handshake_failures: 0,
        last_evidence: now,
        health_probe: None,
        welcomed: false,
        ready: false,
        boot_id: None,
    }
}

pub(super) fn new_machine_runtime(profile: MachineProfile, now: Instant) -> MachineRuntime {
    let selected_session = profile.session_names().remove(0);
    let runtime = new_session_runtime(profile.enabled, 0, now);
    MachineRuntime {
        profile,
        selected_session,
        runtime,
    }
}

pub(super) struct SurfaceCandidate {
    pub(super) ticket: u64,
    pub(super) endpoint: Endpoint,
    pub(super) welcomed: bool,
    pub(super) ready: bool,
    pub(super) shell_dock: Option<Option<ShellDockRect>>,
    pub(super) boot_id: Option<u64>,
    pub(super) deadline: Instant,
}

#[derive(Default)]
enum RestorePhase {
    #[default]
    Idle,
    Preparing(u64),
    /// Input was reclaimed, but queued ordinary frames remain untrusted.
    Failed,
}

#[derive(Debug)]
pub(super) enum SendError {
    QueueFull,
    RemoteClosed(String),
    LocalFatal(anyhow::Error),
}

#[derive(Debug)]
pub(super) enum SurfaceSendError {
    Remote {
        endpoint: Endpoint,
        queue_full: bool,
    },
    LocalFatal(anyhow::Error),
}

impl SurfaceSendError {
    fn is_queue_full(&self) -> bool {
        matches!(
            self,
            Self::Remote {
                queue_full: true,
                ..
            }
        )
    }
}

pub(super) trait ShellTransport {
    fn send_local(&mut self, message: &ClientMessage) -> std::result::Result<(), SendError>;
    fn send_remote(
        &mut self,
        machine_id: &str,
        session: &str,
        message: &ClientMessage,
    ) -> std::result::Result<(), SendError>;
    fn activate_link(&mut self, machine_id: &str, session: &str, generation: u64);
    fn discard_link(&mut self, machine_id: &str, session: &str, generation: u64);
    fn close_remote(&mut self, machine_id: &str, session: &str);
    fn is_remote_connected(&self, machine_id: &str, session: &str) -> bool;
}

pub(super) trait ShellEnv {
    fn viewport_size(&self) -> Result<(u16, u16)>;
    fn load_catalog(&mut self) -> Result<LoadedCatalog>;
}

pub(super) enum ShellEvent {
    Started {
        machine_id: String,
        session: String,
        generation: u64,
        result: std::result::Result<(), String>,
    },
    Input(ClientMessage),
    Local(u64, ServerMessage),
    LocalClosed(u64),
    Link(LinkEvent),
    MachineCreated(std::result::Result<crate::machine::ProfileSetupOutcome, String>),
    MachineRemoved {
        machine_id: String,
        result: std::result::Result<(), String>,
    },
}

pub(super) enum ShellCommand {
    PaintFrame {
        frame: Box<FrameData>,
        allow_local_file_links: bool,
        hide_placements_after: bool,
    },
    PaintDiff {
        diff: Box<FrameDiff>,
        hide_placements_after: bool,
    },
    PaintDock,
    Effect(HostEffect),
    ClipboardTracked {
        text: String,
        endpoint: Endpoint,
        receipt: u64,
    },
    ProbeHostGraphics {
        endpoint: Endpoint,
    },
    RequestKittyGraphics,
    StartLink {
        profile: MachineProfile,
        session: String,
        generation: u64,
        cols: u16,
        rows: u16,
    },
    CreateMachine {
        label: String,
        destination: String,
        session: Option<String>,
        approved: bool,
    },
    EnableMachine {
        machine_id: String,
        approved: bool,
    },
    RemoveMachine {
        machine_id: String,
    },
    Exit(ClientExit),
}

/// Input the active surface could not take yet, kept in order.
#[derive(Default)]
pub(super) struct HeldInput {
    endpoint: Option<Endpoint>,
    pub(super) messages: VecDeque<ClientMessage>,
    bytes: usize,
    pub(super) retry_at: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum InputRoute {
    Send,
    Held,
    Refused,
}

impl HeldInput {
    pub(super) const MAX_MESSAGES: usize = 1024;
    const MAX_BYTES: usize = 16 * 1024 * 1024;
    pub(super) const RETRY: Duration = Duration::from_millis(25);

    pub(super) fn route(
        &mut self,
        destination: &Endpoint,
        message: &ClientMessage,
        active: &Endpoint,
        candidate: Option<&SurfaceCandidate>,
    ) -> InputRoute {
        let restoring = candidate.is_some_and(|pending| pending.endpoint == *active);
        let waits = if restoring {
            Self::is_typing(message)
        } else {
            self.waits_for(active)
        };
        if destination != active || !waits {
            return InputRoute::Send;
        }
        self.keep(message, active)
    }

    pub(super) fn is_typing(message: &ClientMessage) -> bool {
        matches!(
            message,
            ClientMessage::Key(_) | ClientMessage::Paste(_) | ClientMessage::ClipboardImage(_)
        )
    }

    pub(super) fn waits_for(&self, active: &Endpoint) -> bool {
        !self.messages.is_empty() && self.endpoint.as_ref() == Some(active)
    }

    fn send_after_typing(
        &mut self,
        endpoint: &Endpoint,
        message: &ClientMessage,
        active: &Endpoint,
        send: impl FnOnce() -> std::result::Result<(), SurfaceSendError>,
    ) -> std::result::Result<InputRoute, SurfaceSendError> {
        if endpoint != active {
            return send().map(|()| InputRoute::Send);
        }
        if self.waits_for(active) {
            return Ok(self.keep(message, active));
        }
        match send() {
            Err(error) if error.is_queue_full() => Ok(self.keep(message, active)),
            sent => sent.map(|()| InputRoute::Send),
        }
    }

    pub(super) fn keep(&mut self, message: &ClientMessage, active: &Endpoint) -> InputRoute {
        if self.endpoint.as_ref() != Some(active) {
            *self = Self::default();
        }
        let is_hover = |message: &ClientMessage| {
            matches!(
                message,
                ClientMessage::Mouse(mouse) if mouse.kind == MouseEventKind::Moved
            )
        };
        if is_hover(message) && self.messages.back().is_some_and(is_hover) {
            self.messages.pop_back();
        }
        let bytes = Self::size(message);
        if self.messages.len() >= Self::MAX_MESSAGES
            || self.bytes.saturating_add(bytes) > Self::MAX_BYTES
        {
            return InputRoute::Refused;
        }
        self.bytes += bytes;
        self.endpoint = Some(active.clone());
        self.messages.push_back(message.clone());
        InputRoute::Held
    }

    fn size(message: &ClientMessage) -> usize {
        match message {
            ClientMessage::Paste(text) => text.len(),
            ClientMessage::ClipboardImage(png) => png.len(),
            _ => 0,
        }
    }

    fn deliver(
        &mut self,
        active: &Endpoint,
        candidate: Option<&SurfaceCandidate>,
        now: Instant,
        mut send: impl FnMut(&ClientMessage) -> std::result::Result<(), SurfaceSendError>,
    ) -> std::result::Result<bool, SurfaceSendError> {
        if self.retry_at.is_some_and(|at| at > now) {
            return Ok(false);
        }
        self.retry_at = None;
        if candidate.is_some_and(|pending| pending.endpoint == *active) {
            return Ok(false);
        }
        if self.endpoint.as_ref() == Some(active) {
            while let Some(message) = self.messages.front() {
                match send(message) {
                    Ok(()) => {
                        self.bytes -= Self::size(message);
                        self.messages.pop_front();
                    }
                    Err(error) if error.is_queue_full() => {
                        self.retry_at = Some(now + Self::RETRY);
                        return Ok(false);
                    }
                    Err(error) => {
                        *self = Self::default();
                        return Err(error);
                    }
                }
            }
        }
        let dropped = self.messages.iter().any(Self::is_typing);
        *self = Self::default();
        Ok(dropped)
    }
}

pub(super) struct ShellConfig {
    pub(super) truecolor: bool,
    pub(super) host_shares_local_fs: bool,
    pub(super) local_generation: u64,
    pub(super) capabilities: HostCapabilities,
    pub(super) dock: FederatedDock,
}

pub(super) struct FederatedShell {
    pub(super) machines: HashMap<String, MachineRuntime>,
    pub(super) active: Endpoint,
    pub(super) candidate: Option<SurfaceCandidate>,
    pub(super) pending_endpoint: Option<Endpoint>,
    pub(super) dock: FederatedDock,
    pub(super) held_input: HeldInput,
    pub(super) capabilities: HostCapabilities,
    restore_phase: RestorePhase,
    restore_viewport: Option<(u16, u16)>,
    pub(super) restore_at: Option<Instant>,
    pending_local_session_click: Option<MouseEvent>,
    pending_workspace_menu: Option<(Endpoint, String, u16, u16)>,
    pub(super) refresh_catalog: bool,
    pub(super) catalog_revision: u64,
    dock_rows: u16,
    initial_local_frame_painted: bool,
    local_generation: u64,
    truecolor: bool,
    host_shares_local_fs: bool,
    next_id: u64,
}

impl FederatedShell {
    pub(super) fn new(profiles: Vec<MachineProfile>, config: ShellConfig, now: Instant) -> Self {
        let machines = profiles
            .into_iter()
            .map(|profile| (profile.id.clone(), new_machine_runtime(profile, now)))
            .collect::<HashMap<_, _>>();
        let active = Endpoint::Local;
        let dock_rows = projected_dock_row_count(&machines, &active, 0);
        Self {
            machines,
            active,
            candidate: None,
            pending_endpoint: None,
            dock: config.dock,
            held_input: HeldInput::default(),
            capabilities: config.capabilities,
            restore_phase: RestorePhase::Idle,
            restore_viewport: None,
            restore_at: None,
            pending_local_session_click: None,
            pending_workspace_menu: None,
            refresh_catalog: false,
            catalog_revision: 0,
            dock_rows,
            initial_local_frame_painted: false,
            local_generation: config.local_generation,
            truecolor: config.truecolor,
            host_shares_local_fs: config.host_shares_local_fs,
            next_id: 1,
        }
    }

    pub(super) fn initial_local_messages(&self) -> [ClientMessage; 2] {
        [
            ClientMessage::ShellDockLayout(dock_layout(&self.active, &self.machines, 0)),
            ClientMessage::SurfaceInterest(SurfaceInterest::Active),
        ]
    }

    #[cfg(all(test, unix))]
    pub(super) fn sync_dock_rows_snapshot(&mut self) {
        self.dock_rows = projected_dock_row_count(&self.machines, &Endpoint::Local, 0);
    }

    pub(super) fn restore_blocked(&self) -> bool {
        matches!(self.restore_phase, RestorePhase::Failed)
    }

    fn restore_ticket_is(&self, ticket: u64) -> bool {
        matches!(self.restore_phase, RestorePhase::Preparing(current) if current == ticket)
    }

    fn restore_owns_candidate(&self) -> bool {
        self.candidate.as_ref().is_some_and(|pending| {
            pending.endpoint == self.active && self.restore_ticket_is(pending.ticket)
        })
    }

    fn restore_handles_resize(&self) -> bool {
        (self.restore_blocked()
            && self
                .candidate
                .as_ref()
                .is_none_or(|pending| pending.endpoint == self.active))
            || self.restore_owns_candidate()
    }

    fn restore_can_start(&self) -> bool {
        self.candidate
            .as_ref()
            .is_none_or(|pending| self.restore_ticket_is(pending.ticket))
    }

    fn note_restore_viewport(&mut self, size: (u16, u16)) -> bool {
        let changed = self.restore_viewport != Some(size);
        self.restore_viewport = Some(size);
        changed
    }

    fn begin_restore(&mut self, ticket: u64, size: (u16, u16)) {
        self.restore_phase = RestorePhase::Preparing(ticket);
        self.restore_viewport = Some(size);
    }

    fn complete_restore(&mut self) {
        self.restore_phase = RestorePhase::Idle;
    }

    fn cancel_restore(&mut self, same_endpoint: bool) {
        if same_endpoint || self.restore_blocked() {
            self.restore_phase = RestorePhase::Failed;
        } else {
            self.restore_phase = RestorePhase::Idle;
        }
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    pub(super) fn note_catalog_revision(&mut self, revision: u64) -> bool {
        if revision <= self.catalog_revision {
            return false;
        }
        self.catalog_revision = revision;
        self.refresh_catalog = true;
        true
    }

    pub(super) fn next_deadline(&self) -> Option<Instant> {
        let launch_capacity = self
            .machines
            .values()
            .map(|machine| &machine.runtime)
            .filter(|endpoint| matches!(endpoint.state, MachineState::Connecting { .. }))
            .count()
            < 2;
        self.machines
            .values()
            .map(|machine| &machine.runtime)
            .filter_map(|endpoint| match endpoint.state {
                MachineState::Connecting { deadline } => Some(deadline),
                MachineState::Reconnecting { at } if launch_capacity => Some(at),
                MachineState::Online => endpoint
                    .health_probe
                    .map(|(_, deadline)| deadline)
                    .or_else(|| endpoint.last_evidence.checked_add(LINK_HEALTH_IDLE)),
                _ => None,
            })
            .chain(self.candidate.as_ref().map(|candidate| candidate.deadline))
            .chain(self.held_input.retry_at)
            .chain(self.restore_at)
            .chain(self.dock.warning_deadline())
            .min()
    }

    /// Runs periodic timers, health probes, candidate expiration, and deferred
    /// client-owned work (catalog refresh, held input delivery, pending
    /// switches, dock layout sync, deferred workspace menu, restore retries,
    /// warning expiry, and dirty dock painting).
    pub(super) fn tick(
        &mut self,
        now: Instant,
        transport: &mut impl ShellTransport,
        env: &mut impl ShellEnv,
    ) -> Result<Vec<ShellCommand>> {
        let mut commands = Vec::new();
        if self.initial_local_frame_painted {
            let (cols, rows) = env.viewport_size()?;
            self.start_due_links(now, cols, rows, &mut commands);
        }

        let unhealthy = self.service_endpoint_health(now, transport);
        if unhealthy
            .iter()
            .any(|endpoint| same_selection(endpoint, &self.active))
        {
            self.prepare_local_failover(now, transport, env)?;
            self.dock.warn("active machine connection timed out");
        } else if self.candidate.as_ref().is_some_and(|candidate| {
            unhealthy
                .iter()
                .any(|endpoint| same_selection(endpoint, &candidate.endpoint))
        }) {
            self.candidate = None;
            self.pending_local_session_click = None;
            self.dock.warning = Some("machine connection timed out while switching".to_string());
            self.dock.dirty = true;
            self.restore_active_surface(now, transport, env)?;
        }

        self.expire_connecting(now, transport);

        let switching = self
            .candidate
            .as_ref()
            .is_some_and(|candidate| candidate.endpoint != self.active);
        let expired = match self.expire_candidate(now, transport) {
            Ok(expired) => expired,
            Err(error) => {
                self.recover_or_fail(error, now, transport, env)?;
                false
            }
        };
        if expired {
            self.pending_workspace_menu = None;
            self.pending_local_session_click = None;
            self.dock
                .set_machine_form_error("Remote session preparation timed out.");
            self.dock.warning = Some("surface preparation timed out".to_string());
            self.dock.dirty = true;
            if switching {
                self.restore_active_surface(now, transport, env)?;
            }
        }

        self.settle(now, transport, env, &mut commands)?;
        Ok(commands)
    }

    fn settle(
        &mut self,
        now: Instant,
        transport: &mut impl ShellTransport,
        env: &mut impl ShellEnv,
        commands: &mut Vec<ShellCommand>,
    ) -> Result<()> {
        if self.refresh_catalog {
            self.refresh_catalog = false;
            if let Err(error) = self.refresh_catalog(now, transport, env) {
                self.recover_or_fail(error, now, transport, env)?;
            }
        }

        let dropped_typing = {
            let active = self.active.clone();
            let candidate = self.candidate.as_ref();
            let result = self.held_input.deliver(&active, candidate, now, |message| {
                send_surface_raw(&active, message, transport)
            });
            match result {
                Ok(dropped) => dropped,
                Err(error) => {
                    self.recover_or_fail(error, now, transport, env)?;
                    false
                }
            }
        };
        if dropped_typing {
            self.dock.warn_typing_dropped();
        }

        if let Err(error) = self.try_open_pending_endpoint(now, transport, env) {
            self.recover_or_fail(error, now, transport, env)?;
        }

        self.sync_dock_rows(transport)?;

        if self.candidate.is_none() && self.pending_endpoint.is_none() {
            if let Some((endpoint, workspace_id, col, row)) = self.pending_workspace_menu.take() {
                if endpoint == self.active {
                    let message = ClientMessage::ShellWorkspaceMenu {
                        workspace_id,
                        col,
                        row,
                    };
                    if let Err(error) = self.send_dock_action(&endpoint, &message, transport) {
                        self.recover_or_fail(error, now, transport, env)?;
                    }
                }
            }
        }

        if let Err(error) = self.resume_active_surface(now, transport, env) {
            self.recover_or_fail(error, now, transport, env)?;
        }

        self.dock.expire_warning(now);
        if self.dock.dirty {
            if self.dock.overlay_open() {
                if let Ok(size) = env.viewport_size() {
                    self.note_restore_viewport(size);
                }
            }
            commands.push(ShellCommand::PaintDock);
        }
        Ok(())
    }

    /// Processes a single shell event and returns commands for the host
    /// driver to execute.
    pub(super) fn handle(
        &mut self,
        event: ShellEvent,
        now: Instant,
        transport: &mut impl ShellTransport,
        env: &mut impl ShellEnv,
    ) -> Result<Vec<ShellCommand>> {
        let mut commands = Vec::new();
        match event {
            ShellEvent::Started {
                machine_id,
                session,
                generation,
                result,
            } => {
                match result {
                    Ok(()) => {
                        let accepted = self
                            .machines
                            .get(&machine_id)
                            .and_then(|machine| machine.endpoint(&session))
                            .is_some_and(|runtime| {
                                runtime.generation == generation
                                    && matches!(runtime.state, MachineState::Connecting { .. })
                            });
                        if accepted {
                            transport.activate_link(&machine_id, &session, generation);
                            let (cols, rows) = env.viewport_size()?;
                            if let Err(error) = transport.send_remote(
                                &machine_id,
                                &session,
                                &ClientMessage::Hello {
                                    version: PROTOCOL_VERSION,
                                    cols,
                                    rows,
                                },
                            ) {
                                if let Some(runtime) = self
                                    .machines
                                    .get_mut(&machine_id)
                                    .and_then(|machine| machine.endpoint_mut(&session))
                                {
                                    runtime.state = MachineState::Attention(match error {
                                        SendError::QueueFull => "remote input queue is full".into(),
                                        SendError::RemoteClosed(reason) => reason,
                                        SendError::LocalFatal(err) => err.to_string(),
                                    });
                                }
                            }
                        } else {
                            transport.discard_link(&machine_id, &session, generation);
                        }
                    }
                    Err(error) => {
                        if let Some(runtime) = self
                            .machines
                            .get_mut(&machine_id)
                            .and_then(|machine| machine.endpoint_mut(&session))
                            .filter(|runtime| runtime.generation == generation)
                        {
                            runtime.state = MachineState::Attention(error);
                        }
                    }
                }
                self.dock.dirty = true;
            }
            ShellEvent::Input(message) => {
                self.handle_input_event(message, now, transport, env, &mut commands)?;
            }
            ShellEvent::LocalClosed(generation) => {
                if generation != self.local_generation {
                    return Ok(commands);
                }
                if self.active == Endpoint::Local {
                    commands.push(ShellCommand::Exit(ClientExit::ServerStopped));
                    return Ok(commands);
                }
                self.dock.warning = Some("local session is offline".into());
                self.dock.dirty = true;
            }
            ShellEvent::Local(generation, message) => {
                if generation != self.local_generation {
                    return Ok(commands);
                }
                let paints_initial_local_frame = matches!(
                    &message,
                    ServerMessage::Frame(_) | ServerMessage::PreparedFrame { .. }
                );
                if let Err(error) = self.handle_surface_message(
                    Endpoint::Local,
                    message,
                    now,
                    transport,
                    env,
                    &mut commands,
                ) {
                    self.recover_or_fail(error, now, transport, env)?;
                }
                self.initial_local_frame_painted |= paints_initial_local_frame;
            }
            ShellEvent::Link(event) => {
                if let Err(error) =
                    self.handle_link_event(event, now, transport, env, &mut commands)
                {
                    self.recover_or_fail(error, now, transport, env)?;
                }
            }
            ShellEvent::MachineCreated(result) => match result {
                Ok(crate::machine::ProfileSetupOutcome::Ready(profile)) => {
                    self.revive_enabled_machine(&profile.id, now, transport);
                    if let Some(form) = self.dock.machine_form.as_mut() {
                        form.submitting = true;
                        form.error = None;
                        form.install_prompt = None;
                    }
                    self.pending_endpoint = Some(Endpoint::Remote {
                        machine_id: profile.id,
                        session: profile
                            .preferred_session
                            .unwrap_or_else(|| crate::session::DEFAULT_SESSION_NAME.to_string()),
                    });
                    self.refresh_catalog = true;
                    self.dock.dirty = true;
                }
                Ok(crate::machine::ProfileSetupOutcome::ApprovalRequired(reason)) => {
                    if let Some(form) = self.dock.machine_form.as_mut() {
                        form.submitting = false;
                        form.error = None;
                        form.install_prompt = Some(reason);
                    } else {
                        self.dock.warning = Some(reason);
                    }
                    self.dock.dirty = true;
                }
                Err(error) => {
                    if let Some(form) = self.dock.machine_form.as_mut() {
                        form.submitting = false;
                        form.error = Some(error);
                        form.install_prompt = None;
                    } else {
                        self.dock.warning = Some(error);
                    }
                    self.dock.dirty = true;
                }
            },
            ShellEvent::MachineRemoved { machine_id, result } => match result {
                Ok(()) => {
                    if let Err(error) = self.close_selector(now, transport, env) {
                        self.recover_or_fail(error, now, transport, env)?;
                    }
                    self.pending_endpoint = self.pending_endpoint.take().filter(|endpoint| {
                        !matches!(endpoint, Endpoint::Remote { machine_id: pending_id, .. } if pending_id == &machine_id)
                    });
                    self.refresh_catalog = true;
                    self.dock.dirty = true;
                }
                Err(error) => {
                    if let Some(MachinePopup::Confirm {
                        machine_id: pending_id,
                        removing,
                        error: message,
                        ..
                    }) = self.dock.machine_popup.as_mut()
                    {
                        if pending_id == &machine_id {
                            *removing = false;
                            *message = Some(error);
                            self.dock.dirty = true;
                        }
                    }
                }
            },
        }
        Ok(commands)
    }

    fn handle_input_event(
        &mut self,
        message: ClientMessage,
        now: Instant,
        transport: &mut impl ShellTransport,
        env: &mut impl ShellEnv,
        commands: &mut Vec<ShellCommand>,
    ) -> Result<()> {
        if let ClientMessage::HostGraphics { supported } = message {
            self.capabilities.remember_graphics_supported(supported);
            self.deliver_host_graphics(supported, transport)?;
            return Ok(());
        }
        if let ClientMessage::TerminalColors(colors) = &message {
            self.capabilities.store_colors(colors.clone());
            if let Err(error) = self.send_surface(&self.active.clone(), &message, transport) {
                match error {
                    SurfaceSendError::LocalFatal(fatal) => return Err(fatal),
                    SurfaceSendError::Remote { .. } => {
                        self.dock.warning = Some("active machine connection lost".to_string());
                        self.dock.dirty = true;
                    }
                }
            }
            return Ok(());
        }

        let phase_route = self.dock.owned_key_phase(&message, &self.active);
        let phase_endpoint = match phase_route {
            OwnedKeyPhase::Consume => return Ok(()),
            OwnedKeyPhase::ClientRepeat => {
                if let Err(error) = self.process_dock_input(&message, now, transport, env, commands)
                {
                    self.recover_or_fail(error, now, transport, env)?;
                }
                return Ok(());
            }
            OwnedKeyPhase::EvaluatePress => None,
            OwnedKeyPhase::Server(endpoint) => Some(endpoint),
        };

        let consumed = if phase_endpoint.is_none() {
            match self.process_dock_input(&message, now, transport, env, commands) {
                Ok(consumed) => consumed,
                Err(error) => {
                    self.recover_or_fail(error, now, transport, env)?;
                    true
                }
            }
        } else {
            false
        };

        if let ClientMessage::Key(key) = &message {
            self.dock.record_press_owner(*key, consumed, &self.active);
        }
        if consumed {
            return Ok(());
        }
        if matches!(message, ClientMessage::Detach) {
            commands.push(ShellCommand::Exit(ClientExit::Detached));
            return Ok(());
        }

        let destination = phase_endpoint.unwrap_or_else(|| self.active.clone());
        let mut route = self.held_input.route(
            &destination,
            &message,
            &self.active,
            self.candidate.as_ref(),
        );
        let mut failed = None;
        if route == InputRoute::Send {
            failed = self.send_surface(&destination, &message, transport).err();
            if failed.is_some() && destination != self.active {
                return Ok(());
            }
            if failed.as_ref().is_some_and(SurfaceSendError::is_queue_full) {
                failed = None;
                route = self.held_input.keep(&message, &self.active);
            }
        }
        if route == InputRoute::Refused {
            self.dock.warn_input_refused();
        }
        if let Some(error) = failed {
            match error {
                SurfaceSendError::LocalFatal(fatal) => return Err(fatal),
                SurfaceSendError::Remote { .. } => {
                    self.dock.warn("active machine connection lost");
                    self.request_switch(Endpoint::Local, now, transport, env)
                        .map_err(|err| match err {
                            SurfaceSendError::LocalFatal(fatal) => fatal,
                            SurfaceSendError::Remote { .. } => {
                                anyhow!("local failover failed unexpectedly")
                            }
                        })?;
                }
            }
        }
        Ok(())
    }

    fn process_dock_input(
        &mut self,
        message: &ClientMessage,
        now: Instant,
        transport: &mut impl ShellTransport,
        env: &mut impl ShellEnv,
        commands: &mut Vec<ShellCommand>,
    ) -> std::result::Result<bool, SurfaceSendError> {
        if matches!(
            message,
            ClientMessage::TerminalColors(_) | ClientMessage::HostGraphics { .. }
        ) {
            return Ok(false);
        }

        // Restore-phase Resize interception belongs to the shell's surface
        // fence rather than the dock UI.
        if let ClientMessage::Resize {
            cols,
            rows,
            cell_width_px,
            cell_height_px,
        } = message
        {
            let size = (*cols, *rows);
            let changed = self.note_restore_viewport(size);
            if !self.dock.overlay_open() && self.restore_handles_resize() {
                if !self.forward_restore_pixels((*cell_width_px, *cell_height_px), transport)? {
                    return Ok(true);
                }
                if changed || self.restore_blocked() {
                    self.request_modal_restore(size, now, transport)?;
                }
                return Ok(true);
            }
        }

        let outcome = self
            .dock
            .handle_input(message, &self.active, &self.machines);
        for action in outcome.actions {
            self.execute_dock_action(action, now, transport, env, commands)?;
        }
        Ok(outcome.consumed)
    }

    fn execute_dock_action(
        &mut self,
        action: DockAction,
        now: Instant,
        transport: &mut impl ShellTransport,
        env: &mut impl ShellEnv,
        commands: &mut Vec<ShellCommand>,
    ) -> std::result::Result<(), SurfaceSendError> {
        match action {
            DockAction::SendAction { endpoint, message } => {
                self.send_dock_action(&endpoint, &message, transport)?;
            }
            DockAction::ClickRemoteWorkspace {
                endpoint,
                workspace_id,
            } => {
                let sent_now = self.send_dock_action(
                    &endpoint,
                    &ClientMessage::ShellWorkspaceFocus { workspace_id },
                    transport,
                )?;
                if !sent_now {
                    if self
                        .candidate
                        .as_ref()
                        .is_some_and(|pending| pending.endpoint != self.active)
                    {
                        self.cancel_preparation(transport)?;
                        self.restore_at = Some(now);
                    }
                    return Ok(());
                }
                self.request_user_switch(endpoint, now, transport, env)?;
            }
            DockAction::ClickLocalWorkspace { workspace_id } => {
                self.send_dock_action(
                    &Endpoint::Local,
                    &ClientMessage::ShellWorkspaceFocus { workspace_id },
                    transport,
                )?;
                if !matches!(self.active, Endpoint::Local) {
                    self.request_user_switch(Endpoint::Local, now, transport, env)?;
                }
            }
            DockAction::RequestUserSwitch(endpoint) => {
                self.request_user_switch(endpoint, now, transport, env)?;
            }
            DockAction::SelectEndpoint(endpoint) => {
                if !same_selection(&endpoint, &self.active)
                    && !self.request_user_switch(endpoint, now, transport, env)?
                {
                    return Ok(());
                }
                self.close_selector(now, transport, env)?;
            }
            DockAction::CloseOverlay => {
                self.close_selector(now, transport, env)?;
            }
            DockAction::CancelMachineForm => {
                let active = self.active.clone();
                self.send_dock_action(
                    &active,
                    &ClientMessage::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
                    transport,
                )?;
                self.dock.machine_draft = None;
                self.close_selector(now, transport, env)?;
            }
            DockAction::SwitchToWorkspaceTab => {
                let draft = self.dock.machine_form.take();
                self.close_selector(now, transport, env)?;
                self.dock.machine_draft = draft;
            }
            DockAction::ClickLocalSession(mouse) => {
                self.pending_local_session_click = Some(mouse);
                self.request_user_switch(Endpoint::Local, now, transport, env)?;
            }
            DockAction::QueueWorkspaceMenu {
                endpoint,
                workspace_id,
                col,
                row,
            } => {
                self.pending_workspace_menu = Some((endpoint.clone(), workspace_id, col, row));
                self.request_user_switch(endpoint, now, transport, env)?;
            }
            DockAction::DisconnectMachine(id) => {
                self.disconnect_machine(&id, now, transport, env)?;
            }
            DockAction::EnableMachine {
                machine_id,
                approved,
            } => {
                commands.push(ShellCommand::EnableMachine {
                    machine_id,
                    approved,
                });
            }
            DockAction::CreateMachine {
                label,
                destination,
                session,
                approved,
            } => {
                commands.push(ShellCommand::CreateMachine {
                    label,
                    destination,
                    session,
                    approved,
                });
            }
            DockAction::RemoveMachine(machine_id) => {
                commands.push(ShellCommand::RemoveMachine { machine_id });
            }
            DockAction::OpenPendingEndpoint(endpoint) => {
                self.pending_endpoint = Some(endpoint);
            }
            DockAction::RefreshCatalog => {
                self.refresh_catalog = true;
            }
            DockAction::SyncSidebarState => {
                self.send_latest_sidebar_state(transport);
            }
            DockAction::BroadcastWorkspaceWidth => {
                self.broadcast_workspace_width(transport)?;
            }
        }
        Ok(())
    }

    fn disconnect_machine(
        &mut self,
        id: &str,
        now: Instant,
        transport: &mut impl ShellTransport,
        env: &mut impl ShellEnv,
    ) -> std::result::Result<(), SurfaceSendError> {
        let next_gen = self.next_id();
        if let Some(machine) = self.machines.get_mut(id) {
            let session = machine.session();
            machine.runtime.generation = next_gen;
            machine.runtime.state = MachineState::Disabled;
            transport.close_remote(id, &session);
        }
        if self
            .pending_workspace_menu
            .as_ref()
            .is_some_and(|(endpoint, ..)| matches!(endpoint, Endpoint::Remote { machine_id, .. } if machine_id == id))
        {
            self.pending_workspace_menu = None;
        }
        if self.pending_endpoint.as_ref().is_some_and(
            |endpoint| matches!(endpoint, Endpoint::Remote { machine_id, .. } if machine_id == id),
        ) {
            self.pending_endpoint = None;
        }
        if self
            .candidate
            .as_ref()
            .is_some_and(|surface| matches!(&surface.endpoint, Endpoint::Remote { machine_id, .. } if machine_id == id))
        {
            self.candidate = None;
            self.restore_at = Some(now);
        }
        if matches!(&self.active, Endpoint::Remote { machine_id, .. } if machine_id == id) {
            self.prepare_local_failover(now, transport, env)
                .map_err(SurfaceSendError::LocalFatal)?;
        }
        Ok(())
    }

    fn handle_link_event(
        &mut self,
        event: LinkEvent,
        now: Instant,
        transport: &mut impl ShellTransport,
        env: &mut impl ShellEnv,
        commands: &mut Vec<ShellCommand>,
    ) -> std::result::Result<(), SurfaceSendError> {
        match event {
            LinkEvent::Message {
                machine_id,
                session,
                generation,
                message,
            } => {
                let is_current = self
                    .machines
                    .get(&machine_id)
                    .and_then(|machine| machine.endpoint(&session))
                    .is_some_and(|runtime| runtime.generation == generation);
                if !is_current {
                    return Ok(());
                }
                let next_gen = if matches!(message, ServerMessage::ServerShutdown { .. }) {
                    Some(self.next_id())
                } else {
                    None
                };
                if let Some(runtime) = self
                    .machines
                    .get_mut(&machine_id)
                    .and_then(|machine| machine.endpoint_mut(&session))
                {
                    runtime.last_evidence = now;
                    runtime.health_probe = None;
                    if let Some(new_gen) = next_gen {
                        transport.close_remote(&machine_id, &session);
                        runtime.generation = new_gen;
                        runtime.state = MachineState::Attention("session stopped".into());
                    }
                }
                let endpoint = Endpoint::Remote {
                    machine_id,
                    session,
                };
                self.handle_surface_message(endpoint, message, now, transport, env, commands)?;
            }
            LinkEvent::Disconnected {
                machine_id,
                session,
                generation,
                reason,
            } => {
                let is_current = self
                    .machines
                    .get(&machine_id)
                    .and_then(|machine| machine.endpoint(&session))
                    .is_some_and(|runtime| runtime.generation == generation);
                if !is_current {
                    return Ok(());
                }
                transport.close_remote(&machine_id, &session);
                let machine_enabled = self
                    .machines
                    .get(&machine_id)
                    .is_some_and(|machine| machine.profile.enabled);
                if let Some(runtime) = self
                    .machines
                    .get_mut(&machine_id)
                    .and_then(|machine| machine.endpoint_mut(&session))
                {
                    transition_disconnected_endpoint(
                        &machine_id,
                        &session,
                        runtime,
                        machine_enabled,
                        reason,
                        now,
                    );
                }
                let disconnected = Endpoint::Remote {
                    machine_id,
                    session,
                };
                if self
                    .candidate
                    .as_ref()
                    .is_some_and(|pending| same_selection(&pending.endpoint, &disconnected))
                {
                    self.candidate = None;
                    if !same_selection(&self.active, &disconnected) {
                        self.restore_at = Some(now);
                        self.dock.warning =
                            Some("machine connection lost while switching".to_string());
                        self.dock
                            .set_machine_form_error("Remote session connection lost.");
                    }
                }
                if same_selection(&self.active, &disconnected) {
                    if self
                        .candidate
                        .as_ref()
                        .is_none_or(|pending| pending.endpoint != Endpoint::Local)
                    {
                        self.dock.warn("active machine connection lost");
                    }
                    self.prepare_local_failover(now, transport, env)
                        .map_err(SurfaceSendError::LocalFatal)?;
                }
                self.dock.dirty = true;
            }
        }
        Ok(())
    }

    fn handle_surface_message(
        &mut self,
        endpoint: Endpoint,
        message: ServerMessage,
        now: Instant,
        transport: &mut impl ShellTransport,
        env: &mut impl ShellEnv,
        commands: &mut Vec<ShellCommand>,
    ) -> std::result::Result<(), SurfaceSendError> {
        let (message, prepared) = match message {
            ServerMessage::PreparedFrame { ticket, frame } => {
                if self.dock.overlay_open() && self.restore_ticket_is(ticket) {
                    return Ok(());
                }
                let size = env.viewport_size().map_err(SurfaceSendError::LocalFatal)?;
                let boot_id = self.endpoint_boot_id(&endpoint);
                if self.candidate.as_ref().is_some_and(|pending| {
                    pending.endpoint == endpoint
                        && endpoint == self.active
                        && pending.ticket == ticket
                        && pending.boot_id == boot_id
                        && self.restore_ticket_is(ticket)
                }) && (frame.width, frame.height) != size
                    && self.restore_viewport != Some(size)
                {
                    self.request_modal_restore(size, now, transport)?;
                    return Ok(());
                }
                if !self.candidate.as_ref().is_some_and(|candidate| {
                    candidate.endpoint == endpoint
                        && candidate.ticket == ticket
                        && candidate.boot_id == boot_id
                        && frame.width == size.0
                        && frame.height == size.1
                }) {
                    return Ok(());
                }
                (ServerMessage::Frame(frame), true)
            }
            message => (message, false),
        };

        match message {
            ServerMessage::Welcome { version, error } => {
                let is_candidate = self
                    .candidate
                    .as_ref()
                    .is_some_and(|candidate| candidate.endpoint == endpoint);
                let error = error.or_else(|| {
                    (version != PROTOCOL_VERSION).then(|| {
                        format!(
                            "remote display protocol {version} does not match local {PROTOCOL_VERSION}"
                        )
                    })
                });
                if let Some(error) = error {
                    if let Endpoint::Remote {
                        machine_id,
                        session,
                    } = &endpoint
                    {
                        if let Some(runtime) = self
                            .machines
                            .get_mut(machine_id)
                            .and_then(|machine| machine.endpoint_mut(session))
                        {
                            runtime.state = MachineState::Attention(error.clone());
                        }
                        if is_candidate {
                            self.candidate = None;
                            self.restore_at = Some(now);
                            self.dock.set_machine_form_error(&error);
                            self.dock.warning = Some(error);
                            self.dock.dirty = true;
                        }
                        return Ok(());
                    }
                    return Err(SurfaceSendError::LocalFatal(anyhow!(error)));
                }
                if let Some(candidate) = self
                    .candidate
                    .as_mut()
                    .filter(|candidate| candidate.endpoint == endpoint)
                {
                    candidate.welcomed = true;
                }
                if let Endpoint::Remote {
                    machine_id,
                    session,
                } = &endpoint
                {
                    if let Some(runtime) = self
                        .machines
                        .get_mut(machine_id)
                        .and_then(|machine| machine.endpoint_mut(session))
                    {
                        runtime.welcomed = true;
                    }
                }
            }
            ServerMessage::Ready {
                probe_terminal,
                probe_graphics,
            } => {
                if probe_graphics {
                    commands.push(ShellCommand::RequestKittyGraphics);
                }
                let is_candidate = self
                    .candidate
                    .as_ref()
                    .is_some_and(|candidate| candidate.endpoint == endpoint);
                if is_candidate {
                    if let Some(pending) = self.candidate.as_mut() {
                        pending.ready = true;
                    }
                }
                if let Endpoint::Remote {
                    machine_id,
                    session,
                } = &endpoint
                {
                    let layout =
                        dock_layout(&endpoint, &self.machines, self.dock.local_workspaces.len());
                    let result: std::result::Result<(), String> = (|| {
                        let runtime = self
                            .machines
                            .get_mut(machine_id)
                            .and_then(|machine| machine.endpoint_mut(session))
                            .ok_or_else(|| {
                                "remote session disappeared during negotiation".to_string()
                            })?;
                        runtime.ready = runtime.welcomed;
                        let interest = if is_candidate {
                            SurfaceInterest::Prepared
                        } else {
                            SurfaceInterest::Suspended
                        };
                        let send_msg =
                            |t: &mut dyn FnMut(
                                &ClientMessage,
                            )
                                -> std::result::Result<(), SendError>,
                             msg: &ClientMessage| {
                                t(msg).map_err(|err| match err {
                                    SendError::QueueFull => "remote input queue is full".into(),
                                    SendError::RemoteClosed(reason) => reason,
                                    SendError::LocalFatal(e) => e.to_string(),
                                })
                            };
                        let mut tx =
                            |msg: &ClientMessage| transport.send_remote(machine_id, session, msg);
                        if probe_terminal {
                            let colors = self.capabilities.colors();
                            for msg in remote_probe_preface(interest, colors) {
                                send_msg(&mut tx, &msg)?;
                            }
                        } else {
                            send_msg(&mut tx, &ClientMessage::SurfaceInterest(interest))?;
                        }
                        send_msg(
                            &mut tx,
                            &ClientMessage::HostGraphics {
                                supported: self.capabilities.graphics_supported(),
                            },
                        )?;
                        send_msg(&mut tx, &self.capabilities.cell_pixels_message())?;
                        send_msg(&mut tx, &ClientMessage::ShellDockLayout(layout))?;
                        if let Some(state) = &self.dock.sidebars {
                            send_msg(&mut tx, &ClientMessage::ShellSidebars(state.clone()))?;
                        }
                        if let Some(width) = self.dock.workspace_width {
                            send_msg(
                                &mut tx,
                                &ClientMessage::ShellDockLayout(ShellDockLayout {
                                    workspace_width: Some(width),
                                    ..layout
                                }),
                            )?;
                        }
                        Ok(())
                    })();
                    if let Err(error) = result {
                        if let Some(runtime) = self
                            .machines
                            .get_mut(machine_id)
                            .and_then(|machine| machine.endpoint_mut(session))
                        {
                            runtime.state = MachineState::Attention(error);
                        }
                        if is_candidate {
                            self.candidate = None;
                            self.restore_at = Some(now);
                            self.dock
                                .set_machine_form_error("Remote session negotiation failed.");
                            self.dock.warning =
                                Some("remote session negotiation failed".to_string());
                        }
                    }
                    self.dock.dirty = true;
                }
            }
            ServerMessage::EndpointIdentity {
                boot_id,
                session: reported_session,
            } => {
                if let Endpoint::Remote {
                    machine_id,
                    session,
                } = &endpoint
                {
                    let Some(runtime) = self
                        .machines
                        .get_mut(machine_id)
                        .and_then(|machine| machine.endpoint_mut(session))
                    else {
                        return Ok(());
                    };
                    if &reported_session != session {
                        transport.close_remote(machine_id, session);
                        runtime.state = MachineState::Attention(format!(
                            "remote endpoint selected session `{reported_session}` instead of `{session}`"
                        ));
                    } else {
                        runtime.boot_id = Some(boot_id);
                    }
                    self.dock.dirty = true;
                }
            }
            ServerMessage::ShellSidebars(mut state) => {
                let acknowledged_revision =
                    self.dock
                        .sidebar_sync
                        .as_ref()
                        .and_then(|(pending_endpoint, revision)| {
                            (same_selection(pending_endpoint, &endpoint)
                                && state.revision >= *revision)
                                .then_some(*revision)
                        });
                if acknowledged_revision.is_some() {
                    self.dock.sidebar_sync = None;
                }
                if !self.machines.is_empty() && endpoint == self.active {
                    let accept = match &self.dock.sidebars {
                        None => endpoint == Endpoint::Local,
                        Some(current) => state.revision > current.revision,
                    };
                    if accept {
                        if self.dock.sidebars.is_none() {
                            state.revision = state.revision.saturating_add(1);
                        }
                        self.dock.sidebars = Some(state);
                    }
                    if acknowledged_revision
                        .is_some_and(|revision| self.dock.has_newer_sidebar_revision(revision))
                    {
                        self.send_latest_sidebar_state(transport);
                    }
                }
            }
            ServerMessage::ShellDock(rect) => {
                if !self.machines.is_empty()
                    && endpoint == Endpoint::Local
                    && self.dock.workspace_width.is_none()
                {
                    if let Some(rect) = rect {
                        self.dock.workspace_width = Some(rect.width);
                        self.broadcast_workspace_width(transport)?;
                    }
                }
                if endpoint == Endpoint::Local {
                    self.dock.owner_session_slot = rect.and_then(|rect| {
                        rect.session_slot
                            .map(|slot| Rect::new(slot.x, slot.y, slot.width, slot.height))
                    });
                    self.dock.owner_session_button = rect.and_then(|rect| {
                        rect.session_button.map(|button| {
                            Rect::new(button.x, button.y, button.width, button.height)
                        })
                    });
                    self.dock.owner_style = rect;
                    if let Some(owner) = rect {
                        self.dock.form_theme = owner.chrome;
                    }
                }
                if endpoint == self.active {
                    let geometry_acknowledged =
                        self.dock
                            .sidebar_sync
                            .as_ref()
                            .is_some_and(|(pending_endpoint, _)| {
                                same_selection(pending_endpoint, &endpoint)
                                    && rect.is_some_and(|rect| {
                                        self.dock.sidebars.as_ref().is_some_and(|state| {
                                            shell_rect_matches_sidebar_state(rect, state)
                                        })
                                    })
                            });
                    if geometry_acknowledged {
                        self.dock.sidebar_sync = None;
                    }
                    self.dock.pending_rect = Some(rect);
                } else if let Some(candidate) = self
                    .candidate
                    .as_mut()
                    .filter(|candidate| candidate.endpoint == endpoint)
                {
                    candidate.shell_dock = Some(rect);
                }
            }
            ServerMessage::OpenMachineSelector if endpoint == self.active => {
                self.open_selector();
            }
            ServerMessage::OpenMachineCreate { theme, modal } if endpoint == self.active => {
                self.dock.open_machine_create(theme, modal);
            }
            ServerMessage::ShellWorkspaces(mut workspaces) if endpoint == Endpoint::Local => {
                workspaces.truncate(256);
                if self.dock.local_workspaces != workspaces {
                    self.dock.local_workspaces = workspaces;
                    if !matches!(self.active, Endpoint::Local) {
                        let layout = dock_layout(
                            &self.active,
                            &self.machines,
                            self.dock.local_workspaces.len(),
                        );
                        let _ = send_surface_raw(
                            &self.active,
                            &ClientMessage::ShellDockLayout(layout),
                            transport,
                        );
                    }
                    self.dock.dirty = true;
                }
            }
            ServerMessage::MachineCatalogChanged { revision } if endpoint == Endpoint::Local => {
                self.note_catalog_revision(revision);
            }
            ServerMessage::ShellWorkspaces(mut workspaces) => {
                if let Endpoint::Remote {
                    machine_id,
                    session,
                } = &endpoint
                {
                    if let Some(runtime) = self
                        .machines
                        .get_mut(machine_id)
                        .and_then(|machine| machine.endpoint_mut(session))
                    {
                        workspaces.truncate(256);
                        if runtime.workspaces != workspaces {
                            runtime.workspaces = workspaces;
                            self.dock.dirty = true;
                        }
                        if runtime.welcomed && runtime.ready && runtime.boot_id.is_some() {
                            runtime.state = MachineState::Online;
                            runtime.backoff = Duration::from_secs(1);
                            runtime.handshake_failures = 0;
                            runtime.last_evidence = now;
                            runtime.health_probe = None;
                            self.dock.dirty = true;
                        }
                    }
                }
            }
            ServerMessage::Frame(frame) => {
                let is_candidate = self.candidate.as_ref().is_some_and(|candidate| {
                    candidate.endpoint == endpoint
                        && candidate.welcomed
                        && candidate.ready
                        && prepared
                });
                let accept_ordinary = endpoint == self.active
                    && !self.restore_blocked()
                    && (!self.dock.overlay_open() || self.dock.machine_form_backdrop_pending)
                    && self
                        .candidate
                        .as_ref()
                        .is_none_or(|candidate| candidate.endpoint != endpoint);
                if accept_ordinary || is_candidate {
                    if endpoint == self.active {
                        self.dock.apply_pending_shell_rect();
                    }
                    if is_candidate {
                        let reported = self
                            .candidate
                            .as_ref()
                            .and_then(|candidate| candidate.shell_dock);
                        self.dock.rect = candidate_shell_rect(
                            &endpoint,
                            reported,
                            self.dock.rect,
                            self.dock.owner_style,
                        );
                    }
                    self.dock
                        .cache_projection(&frame, self.truecolor, endpoint == Endpoint::Local);
                    let allow_links = allow_host_file_links(&endpoint, self.host_shares_local_fs);
                    let hide_placements_after = if is_candidate {
                        self.dock.machine_popup.is_some()
                    } else {
                        self.dock.overlay_open()
                    };
                    commands.push(ShellCommand::PaintFrame {
                        frame: Box::new(frame),
                        allow_local_file_links: allow_links,
                        hide_placements_after,
                    });
                    self.dock.machine_form_backdrop_pending = false;
                    self.dock.dirty = true;
                    if is_candidate {
                        let committed_local = matches!(endpoint, Endpoint::Local);
                        if self.dock.machine_form.is_some() {
                            let _ = send_surface_raw(
                                &self.active,
                                &ClientMessage::Key(KeyEvent::new(
                                    KeyCode::Esc,
                                    KeyModifiers::NONE,
                                )),
                                transport,
                            );
                        }
                        self.commit_candidate(endpoint, transport)?;
                        self.complete_restore();
                        self.restore_at = None;
                        self.dock.sidebar_sync = None;
                        self.dock.pending_rect = None;
                        self.dock.close_switch_overlays();
                        if !std::mem::take(&mut self.dock.keep_warning) {
                            self.dock.warning = None;
                        }
                        if committed_local {
                            if let Some(click) = self.pending_local_session_click.take() {
                                self.send_local(&ClientMessage::Mouse(click), transport)?;
                            }
                        } else {
                            self.pending_local_session_click = None;
                        }
                    }
                }
            }
            ServerMessage::FrameDiff(diff)
                if endpoint == self.active
                    && !self.restore_blocked()
                    && (!self.dock.overlay_open() || self.dock.machine_form_backdrop_pending)
                    && self
                        .candidate
                        .as_ref()
                        .is_none_or(|candidate| candidate.endpoint != endpoint) =>
            {
                self.dock.apply_pending_shell_rect();
                if matches!(endpoint, Endpoint::Local)
                    && self.dock.resample_base_from_diff(&diff, self.truecolor)
                {
                    self.dock.dirty = true;
                }
                let dock_changed = self.dock.diff_touches_chrome(&diff);
                let hide_placements_after = self.dock.overlay_open();
                commands.push(ShellCommand::PaintDiff {
                    diff: Box::new(diff),
                    hide_placements_after,
                });
                self.dock.machine_form_backdrop_pending = false;
                if dock_changed {
                    self.dock.dirty = true;
                }
            }
            ServerMessage::ProbeHostGraphics => {
                commands.push(ShellCommand::ProbeHostGraphics { endpoint });
            }
            ServerMessage::Notify(message) if endpoint == self.active => {
                commands.push(ShellCommand::Effect(HostEffect::Notify(message)));
            }
            ServerMessage::Sound(signal) if endpoint == self.active => {
                commands.push(ShellCommand::Effect(HostEffect::Sound(signal)));
            }
            ServerMessage::Clipboard(text) if endpoint == self.active => {
                commands.push(ShellCommand::Effect(HostEffect::Clipboard(text)));
            }
            ServerMessage::ClipboardTracked { text, receipt } if endpoint == self.active => {
                commands.push(ShellCommand::ClipboardTracked {
                    text,
                    endpoint,
                    receipt,
                });
            }
            ServerMessage::OpenUrl(url) if endpoint == self.active => {
                commands.push(ShellCommand::Effect(HostEffect::OpenUrl(url)));
            }
            ServerMessage::SwitchSession { name } if endpoint == self.active => {
                if let Some(exit) = owner_local_session_switch(&endpoint, name) {
                    commands.push(ShellCommand::Exit(exit));
                }
            }
            ServerMessage::Detach if endpoint == self.active => {
                commands.push(ShellCommand::Exit(ClientExit::Detached));
            }
            ServerMessage::ServerShutdown { .. } if endpoint == self.active => match endpoint {
                Endpoint::Local => {
                    commands.push(ShellCommand::Exit(ClientExit::ServerStopped));
                }
                Endpoint::Remote { .. } => {
                    self.prepare_local_failover(now, transport, env)
                        .map_err(SurfaceSendError::LocalFatal)?;
                    self.dock.warn("remote session stopped");
                }
            },
            _ => {}
        }
        Ok(())
    }

    pub(super) fn open_selector(&mut self) {
        self.dock.open_selector(&self.active, &self.machines);
        self.refresh_catalog = true;
    }

    pub(super) fn close_selector(
        &mut self,
        now: Instant,
        transport: &mut impl ShellTransport,
        env: &mut impl ShellEnv,
    ) -> std::result::Result<(), SurfaceSendError> {
        self.dock.close_overlays();
        if self.restore_can_start() {
            self.restart_candidate_deadline(now);
            let size = match self.restore_viewport {
                Some(size) => size,
                None => env.viewport_size().map_err(SurfaceSendError::LocalFatal)?,
            };
            if let Err(error) = self.request_modal_restore(size, now, transport) {
                if matches!(self.active, Endpoint::Local) {
                    return Err(error);
                }
                self.dock.warn("active machine connection lost");
                self.request_switch(Endpoint::Local, now, transport, env)?;
            }
        }
        Ok(())
    }

    fn forward_restore_pixels(
        &mut self,
        (cell_width_px, cell_height_px): (u16, u16),
        transport: &mut impl ShellTransport,
    ) -> std::result::Result<bool, SurfaceSendError> {
        let active = self.active.clone();
        if self
            .send_surface(
                &active,
                &ClientMessage::CellPixels {
                    cell_width_px,
                    cell_height_px,
                },
                transport,
            )
            .is_err()
        {
            self.dock.warning = Some("surface restoration failed".into());
            self.cancel_preparation(transport)?;
            return Ok(false);
        }
        Ok(true)
    }

    pub(super) fn request_modal_restore(
        &mut self,
        (cols, rows): (u16, u16),
        now: Instant,
        transport: &mut impl ShellTransport,
    ) -> std::result::Result<(), SurfaceSendError> {
        if self
            .candidate
            .as_ref()
            .is_some_and(|pending| pending.endpoint != self.active)
        {
            return Ok(());
        }
        let boot_id = self.endpoint_boot_id(&self.active);
        let previous = self.candidate.take();
        let first = previous.is_none();
        let ticket = self.next_id();
        self.candidate = Some(SurfaceCandidate {
            ticket,
            endpoint: self.active.clone(),
            welcomed: true,
            ready: true,
            shell_dock: previous.as_ref().and_then(|p| p.shell_dock),
            boot_id: previous.as_ref().map_or(boot_id, |pending| pending.boot_id),
            deadline: previous.map_or_else(|| now + SURFACE_PREPARE_TIMEOUT, |p| p.deadline),
        });
        self.begin_restore(ticket, (cols, rows));
        let active = self.active.clone();
        let sent = self.send_surface(
            &active,
            &ClientMessage::PrepareSurface { ticket, cols, rows },
            transport,
        );
        if first && sent.as_ref().is_err_and(SurfaceSendError::is_queue_full) {
            self.candidate = None;
            self.cancel_restore(true);
            self.restore_at = Some(now + HeldInput::RETRY);
            return Ok(());
        }
        if sent.is_err() {
            self.dock.warning = Some("surface restoration failed".into());
            self.cancel_preparation(transport)?;
        }
        Ok(())
    }

    fn restart_candidate_deadline(&mut self, now: Instant) {
        if let Some(candidate) = self.candidate.as_mut() {
            candidate.deadline = now + SURFACE_PREPARE_TIMEOUT;
        }
    }

    fn expire_candidate(
        &mut self,
        now: Instant,
        transport: &mut impl ShellTransport,
    ) -> std::result::Result<bool, SurfaceSendError> {
        if self.dock.overlay_open() && self.restore_owns_candidate() {
            self.restart_candidate_deadline(now);
            return Ok(false);
        }
        if self
            .candidate
            .as_ref()
            .is_some_and(|candidate| candidate.deadline <= now)
        {
            self.cancel_preparation(transport)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn cancel_preparation(
        &mut self,
        transport: &mut impl ShellTransport,
    ) -> std::result::Result<(), SurfaceSendError> {
        let target = self
            .candidate
            .take()
            .map(|pending| pending.endpoint)
            .unwrap_or_else(|| self.active.clone());
        let same_endpoint = target == self.active;
        self.cancel_restore(same_endpoint);
        if same_endpoint {
            self.send_interest(&self.active.clone(), SurfaceInterest::Active, transport)?;
        } else {
            let _ = self.send_interest(&target, SurfaceInterest::Suspended, transport);
        }
        Ok(())
    }

    fn request_user_switch(
        &mut self,
        endpoint: Endpoint,
        now: Instant,
        transport: &mut impl ShellTransport,
        env: &mut impl ShellEnv,
    ) -> std::result::Result<bool, SurfaceSendError> {
        self.dock.keep_warning = false;
        if let Endpoint::Remote {
            machine_id,
            session,
        } = &endpoint
        {
            let Some(machine) = self.machines.get_mut(machine_id) else {
                return Err(SurfaceSendError::LocalFatal(anyhow!(
                    "unknown machine `{machine_id}`"
                )));
            };
            let label = machine.profile.label.clone();
            let Some(runtime) = machine.endpoint_mut(session) else {
                return Err(SurfaceSendError::LocalFatal(anyhow!(
                    "unknown remote session `{session}`"
                )));
            };
            if !matches!(runtime.state, MachineState::Online) {
                let detail = runtime
                    .attention_reason()
                    .map(str::to_string)
                    .unwrap_or_else(|| runtime.status().to_string());
                match runtime.state {
                    MachineState::Disabled => {
                        self.dock.warning = Some(format!("{label} is disabled"));
                        self.dock.dirty = true;
                        return Ok(false);
                    }
                    MachineState::Connecting { .. } => {}
                    MachineState::Reconnecting { .. } => {
                        runtime.state = MachineState::Reconnecting { at: now };
                    }
                    MachineState::Attention(_) => {
                        transport.close_remote(machine_id, session);
                        retry_link_now(runtime, now);
                    }
                    MachineState::Online => unreachable!(),
                }
                self.pending_endpoint = Some(endpoint);
                self.dock.warning = Some(
                    if matches!(runtime.state, MachineState::Connecting { .. }) {
                        format!("Connecting to {label} ({detail})")
                    } else {
                        format!("Reconnecting to {label} ({detail})")
                    },
                );
                self.dock.dirty = true;
                return Ok(false);
            }
        }
        self.dock.warning = None;
        self.end_active_restore(transport)?;
        self.request_switch(endpoint, now, transport, env)?;
        Ok(true)
    }

    fn end_active_restore(
        &mut self,
        transport: &mut impl ShellTransport,
    ) -> std::result::Result<bool, SurfaceSendError> {
        if self.restore_owns_candidate() {
            match self.send_interest(&self.active.clone(), SurfaceInterest::Active, transport) {
                Err(error) if error.is_queue_full() => return Ok(false),
                sent => sent?,
            }
            self.candidate = None;
            self.cancel_restore(true);
        }
        Ok(true)
    }

    fn request_switch(
        &mut self,
        endpoint: Endpoint,
        now: Instant,
        transport: &mut impl ShellTransport,
        env: &mut impl ShellEnv,
    ) -> std::result::Result<(), SurfaceSendError> {
        let size = env.viewport_size().map_err(SurfaceSendError::LocalFatal)?;
        self.request_switch_at_size(endpoint, size, now, transport)
    }

    fn request_switch_at_size(
        &mut self,
        endpoint: Endpoint,
        (cols, rows): (u16, u16),
        now: Instant,
        transport: &mut impl ShellTransport,
    ) -> std::result::Result<(), SurfaceSendError> {
        if let Some(previous) = self.candidate.take() {
            let _ = self.send_interest(&previous.endpoint, SurfaceInterest::Suspended, transport);
        }
        let colors = self.capabilities.colors();
        let graphics = self.capabilities.graphics_supported();
        let resize = self.capabilities.resize_message(cols, rows);
        match &endpoint {
            Endpoint::Local => {
                if let Some(state) = &self.dock.sidebars {
                    self.send_local(&ClientMessage::ShellSidebars(state.clone()), transport)?;
                }
                self.send_local(
                    &ClientMessage::ShellDockLayout(dock_layout(&endpoint, &self.machines, 0)),
                    transport,
                )?;
                for message in prepare_surface_messages(&colors, graphics) {
                    self.send_local(&message, transport)?;
                }
                self.send_local(&resize, transport)?;
                let ticket = self.next_id();
                self.candidate = Some(SurfaceCandidate {
                    ticket,
                    endpoint,
                    welcomed: true,
                    ready: true,
                    shell_dock: None,
                    boot_id: None,
                    deadline: now + SURFACE_PREPARE_TIMEOUT,
                });
            }
            Endpoint::Remote {
                machine_id,
                session,
            } => {
                let Some(runtime) = self
                    .machines
                    .get(machine_id)
                    .and_then(|machine| machine.endpoint(session))
                else {
                    return Err(SurfaceSendError::LocalFatal(anyhow!(
                        "unknown remote session `{session}`"
                    )));
                };
                if !matches!(runtime.state, MachineState::Online) {
                    return Ok(());
                }
                let boot_id = runtime.boot_id;
                if let Some(state) = self.dock.sidebars.clone() {
                    self.send_surface(&endpoint, &ClientMessage::ShellSidebars(state), transport)?;
                }
                let layout =
                    dock_layout(&endpoint, &self.machines, self.dock.local_workspaces.len());
                self.send_surface(
                    &endpoint,
                    &ClientMessage::ShellDockLayout(layout),
                    transport,
                )?;
                for message in prepare_surface_messages(&colors, graphics) {
                    self.send_surface(&endpoint, &message, transport)?;
                }
                self.send_surface(&endpoint, &resize, transport)?;
                let ticket = self.next_id();
                self.candidate = Some(SurfaceCandidate {
                    ticket,
                    endpoint,
                    welcomed: true,
                    ready: true,
                    shell_dock: None,
                    boot_id,
                    deadline: now + SURFACE_PREPARE_TIMEOUT,
                });
            }
        }
        if let Some(candidate) = self.candidate.as_ref() {
            let endpoint = candidate.endpoint.clone();
            let ticket = candidate.ticket;
            self.send_surface(
                &endpoint,
                &ClientMessage::PrepareSurface { ticket, cols, rows },
                transport,
            )?;
        }
        Ok(())
    }

    fn commit_candidate(
        &mut self,
        endpoint: Endpoint,
        transport: &mut impl ShellTransport,
    ) -> std::result::Result<(), SurfaceSendError> {
        let colors = self.capabilities.colors();
        let graphics = self.capabilities.graphics_supported();
        for message in activate_surface_messages(&colors, graphics) {
            self.send_surface(&endpoint, &message, transport)?;
        }
        if self.active != endpoint {
            let old = self.active.clone();
            let _ = self.send_interest(&old, SurfaceInterest::Suspended, transport);
        }
        self.active = endpoint;
        self.candidate = None;
        Ok(())
    }

    fn prepare_local_failover(
        &mut self,
        now: Instant,
        transport: &mut impl ShellTransport,
        env: &impl ShellEnv,
    ) -> Result<()> {
        let ticket = self.next_id();
        self.candidate = Some(SurfaceCandidate {
            ticket,
            endpoint: Endpoint::Local,
            welcomed: true,
            ready: true,
            shell_dock: None,
            boot_id: None,
            deadline: now + SURFACE_PREPARE_TIMEOUT,
        });
        self.send_local(
            &ClientMessage::SurfaceInterest(SurfaceInterest::Prepared),
            transport,
        )
        .map_err(|err| match err {
            SurfaceSendError::LocalFatal(fatal) => fatal,
            SurfaceSendError::Remote { .. } => unreachable!(),
        })?;
        if let Ok((cols, rows)) = env.viewport_size() {
            self.send_local(
                &ClientMessage::PrepareSurface { ticket, cols, rows },
                transport,
            )
            .map_err(|err| match err {
                SurfaceSendError::LocalFatal(fatal) => fatal,
                SurfaceSendError::Remote { .. } => unreachable!(),
            })?;
        }
        Ok(())
    }

    fn recover_or_fail(
        &mut self,
        error: SurfaceSendError,
        now: Instant,
        transport: &mut impl ShellTransport,
        env: &impl ShellEnv,
    ) -> Result<()> {
        let (failed, queue_full) = match error {
            SurfaceSendError::LocalFatal(fatal) => return Err(fatal),
            SurfaceSendError::Remote {
                endpoint,
                queue_full,
            } => (endpoint, queue_full),
        };
        if self
            .pending_endpoint
            .as_ref()
            .is_some_and(|pending| same_selection(pending, &failed))
        {
            self.pending_endpoint = None;
        }
        self.pending_workspace_menu = None;
        self.pending_local_session_click = None;
        self.dock.dirty = true;
        if same_selection(&failed, &self.active) {
            self.dock.warn(if queue_full {
                "active machine is not responding"
            } else {
                "active machine connection lost"
            });
            return self.prepare_local_failover(now, transport, env);
        }
        let (warning, form_error) = if queue_full {
            (
                "machine is not responding; switch stopped",
                "Remote session is not responding.",
            )
        } else {
            (
                "machine connection lost while switching",
                "Remote session connection lost.",
            )
        };
        self.dock.warning = Some(warning.to_string());
        self.dock.set_machine_form_error(form_error);
        if self
            .candidate
            .as_ref()
            .is_some_and(|pending| same_selection(&pending.endpoint, &failed))
        {
            self.candidate = None;
            let _ = self.send_interest(&failed, SurfaceInterest::Suspended, transport);
        }
        self.restore_active_surface(now, transport, env)
    }

    fn restore_active_surface(
        &mut self,
        now: Instant,
        transport: &mut impl ShellTransport,
        env: &impl ShellEnv,
    ) -> Result<()> {
        if self
            .candidate
            .as_ref()
            .is_some_and(|pending| pending.endpoint != self.active)
        {
            return Ok(());
        }
        self.dock.keep_warning = true;
        if self.candidate.is_some() || self.dock.overlay_open() {
            return Ok(());
        }
        let size = env.viewport_size()?;
        let restored = self.request_modal_restore(size, now, transport);
        if self.restore_at.is_some() {
            return match restored {
                Ok(()) => Ok(()),
                Err(SurfaceSendError::LocalFatal(fatal)) => Err(fatal),
                Err(SurfaceSendError::Remote { .. }) => Ok(()),
            };
        }
        if !matches!(self.active, Endpoint::Local)
            && (restored.is_err() || self.candidate.is_none())
        {
            return self.prepare_local_failover(now, transport, env);
        }
        match restored {
            Ok(()) => Ok(()),
            Err(SurfaceSendError::LocalFatal(fatal)) => Err(fatal),
            Err(SurfaceSendError::Remote { .. }) => Ok(()),
        }
    }

    fn resume_active_surface(
        &mut self,
        now: Instant,
        transport: &mut impl ShellTransport,
        env: &impl ShellEnv,
    ) -> std::result::Result<(), SurfaceSendError> {
        if self.restore_at.is_none_or(|at| at > now) {
            return Ok(());
        }
        self.restore_at = None;
        self.restore_active_surface(now, transport, env)
            .map_err(SurfaceSendError::LocalFatal)
    }

    fn refresh_catalog(
        &mut self,
        now: Instant,
        transport: &mut impl ShellTransport,
        env: &mut impl ShellEnv,
    ) -> std::result::Result<(), SurfaceSendError> {
        let loaded = match env.load_catalog() {
            Ok(loaded) => loaded,
            Err(error) => {
                self.dock.warning = Some(error.to_string());
                self.dock.dirty = true;
                return Ok(());
            }
        };
        self.catalog_revision = self.catalog_revision.max(loaded.catalog.revision);
        self.dock.warning = (!loaded.warnings.is_empty()).then(|| loaded.warnings.join("; "));
        let next = loaded
            .catalog
            .machines
            .into_iter()
            .map(|profile| (profile.id.clone(), profile))
            .collect::<HashMap<_, _>>();
        let replaced = self
            .machines
            .iter()
            .filter(|(id, runtime)| {
                next.get(*id)
                    .is_none_or(|profile| !runtime.profile.same_connection(profile))
            })
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();

        for id in &replaced {
            if self.candidate.as_ref().is_some_and(|candidate| {
                matches!(&candidate.endpoint, Endpoint::Remote { machine_id, .. } if machine_id == id)
            }) {
                self.candidate.take();
                self.restore_at = Some(now);
            }
            if let Some(runtime) = self.machines.remove(id) {
                transport.close_remote(id, &runtime.selected_session);
            }
        }

        let active_removed = matches!(&self.active, Endpoint::Remote { machine_id, .. } if replaced.contains(machine_id));
        for (id, profile) in next {
            self.machines
                .entry(id)
                .and_modify(|runtime| runtime.profile.label.clone_from(&profile.label))
                .or_insert_with(|| new_machine_runtime(profile, now));
        }
        if active_removed {
            self.request_switch(Endpoint::Local, now, transport, env)?;
        }
        self.sync_dock_rows(transport)
            .map_err(SurfaceSendError::LocalFatal)?;
        self.dock.dirty = true;
        Ok(())
    }

    fn try_open_pending_endpoint(
        &mut self,
        now: Instant,
        transport: &mut impl ShellTransport,
        env: &mut impl ShellEnv,
    ) -> std::result::Result<(), SurfaceSendError> {
        let Some(endpoint) = self.pending_endpoint.clone() else {
            return Ok(());
        };
        let Endpoint::Remote {
            machine_id,
            session,
        } = &endpoint
        else {
            self.pending_endpoint = None;
            return Ok(());
        };
        let Some(state) = self
            .machines
            .get(machine_id)
            .and_then(|machine| machine.endpoint(session))
            .map(|runtime| runtime.state.clone())
        else {
            return Ok(());
        };
        match state {
            MachineState::Online => {
                if !self.end_active_restore(transport)? {
                    self.held_input.retry_at = Some(now + HeldInput::RETRY);
                    return Ok(());
                }
                if self.held_input.waits_for(&self.active) {
                    self.held_input.retry_at.get_or_insert(now);
                    return Ok(());
                }
                self.request_switch(endpoint, now, transport, env)?;
                self.pending_endpoint = None;
                self.dock.dirty = true;
            }
            MachineState::Attention(error) => {
                if let Some(form) = self.dock.machine_form.as_mut() {
                    form.submitting = false;
                    form.error = Some(error.clone());
                }
                self.dock.warning = Some(error);
                self.dock.dirty = true;
            }
            MachineState::Disabled => {
                if let Some(form) = self.dock.machine_form.as_mut() {
                    form.submitting = false;
                    form.error = Some("The remote machine is disabled.".to_string());
                }
                self.pending_endpoint = None;
                self.dock.dirty = true;
            }
            MachineState::Connecting { .. } | MachineState::Reconnecting { .. } => {}
        }
        Ok(())
    }

    fn sync_dock_rows(&mut self, transport: &mut impl ShellTransport) -> Result<()> {
        let rows = projected_dock_row_count(&self.machines, &Endpoint::Local, 0);
        if rows == self.dock_rows {
            return Ok(());
        }
        self.dock_rows = rows;
        self.send_local(
            &ClientMessage::ShellDockLayout(dock_layout(&Endpoint::Local, &self.machines, 0)),
            transport,
        )
        .map_err(|err| match err {
            SurfaceSendError::LocalFatal(fatal) => fatal,
            SurfaceSendError::Remote { .. } => unreachable!(),
        })?;
        if !matches!(self.active, Endpoint::Local) {
            let layout = dock_layout(
                &self.active,
                &self.machines,
                self.dock.local_workspaces.len(),
            );
            let _ = send_surface_raw(
                &self.active,
                &ClientMessage::ShellDockLayout(layout),
                transport,
            );
        }
        self.dock.dirty = true;
        Ok(())
    }

    fn start_due_links(
        &mut self,
        now: Instant,
        cols: u16,
        rows: u16,
        commands: &mut Vec<ShellCommand>,
    ) {
        let mut starting = self
            .machines
            .values()
            .map(|machine| &machine.runtime)
            .filter(|endpoint| matches!(endpoint.state, MachineState::Connecting { .. }))
            .count();
        let mut due = Vec::new();
        for (id, machine) in &self.machines {
            if matches!(machine.runtime.state, MachineState::Reconnecting { at } if at <= now) {
                due.push(id.clone());
            }
        }
        due.sort_unstable();
        for id in due {
            if starting >= 2 {
                return;
            }
            starting += 1;
            let generation = self.next_id();
            if let Some(machine) = self.machines.get_mut(&id) {
                machine.runtime.generation = generation;
                machine.runtime.state = MachineState::Connecting {
                    deadline: now + LINK_HANDSHAKE_TIMEOUT,
                };
                commands.push(ShellCommand::StartLink {
                    profile: machine.profile.clone(),
                    session: machine.selected_session.clone(),
                    generation,
                    cols,
                    rows,
                });
            }
        }
    }

    fn expire_connecting(&mut self, now: Instant, transport: &mut impl ShellTransport) {
        let expired: Vec<String> = self
            .machines
            .iter()
            .filter(|(_, machine)| {
                matches!(machine.runtime.state, MachineState::Connecting { deadline } if deadline <= now)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            let next_gen = self.next_id();
            if let Some(machine) = self.machines.get_mut(&id) {
                let session = machine.selected_session.clone();
                let endpoint = &mut machine.runtime;
                endpoint.generation = next_gen;
                transport.close_remote(&id, &session);
                endpoint.handshake_failures = endpoint.handshake_failures.saturating_add(1);
                if endpoint.handshake_failures >= 3 {
                    endpoint.state = MachineState::Attention(
                        "connection timed out repeatedly; select the machine to retry".into(),
                    );
                    continue;
                }
                endpoint.state = MachineState::Reconnecting {
                    at: now
                        + reconnect_delay(
                            &format!("{}:{session}", machine.profile.id),
                            endpoint.generation,
                            endpoint.backoff,
                        ),
                };
                endpoint.backoff = (endpoint.backoff * 2).min(RECONNECT_MAX);
            }
        }
    }

    fn service_endpoint_health(
        &mut self,
        now: Instant,
        transport: &mut impl ShellTransport,
    ) -> Vec<Endpoint> {
        let mut unhealthy = Vec::new();
        let online_ids: Vec<String> = self
            .machines
            .iter()
            .filter(|(_, machine)| matches!(machine.runtime.state, MachineState::Online))
            .map(|(id, _)| id.clone())
            .collect();
        for id in online_ids {
            let (session, timed_out, needs_probe) = {
                let machine = &self.machines[&id];
                let runtime = &machine.runtime;
                (
                    machine.selected_session.clone(),
                    runtime
                        .health_probe
                        .is_some_and(|(_, deadline)| deadline <= now),
                    runtime.health_probe.is_none()
                        && now.saturating_duration_since(runtime.last_evidence) >= LINK_HEALTH_IDLE,
                )
            };
            let mut send_failed = timed_out;
            if !send_failed && needs_probe {
                let nonce = self.next_id();
                match transport.send_remote(&id, &session, &ClientMessage::HealthCheck { nonce }) {
                    Ok(()) => {
                        if let Some(machine) = self.machines.get_mut(&id) {
                            machine.runtime.health_probe = Some((nonce, now + LINK_HEALTH_TIMEOUT));
                        }
                    }
                    Err(_) => send_failed = true,
                }
            }
            if !send_failed {
                continue;
            }
            let next_gen = self.next_id();
            if let Some(machine) = self.machines.get_mut(&id) {
                let runtime = &mut machine.runtime;
                runtime.generation = next_gen;
                transport.close_remote(&id, &session);
                runtime.health_probe = None;
                runtime.state = MachineState::Reconnecting {
                    at: now
                        + reconnect_delay(
                            &format!("{id}:{session}"),
                            runtime.generation,
                            runtime.backoff,
                        ),
                };
                runtime.backoff = (runtime.backoff * 2).min(RECONNECT_MAX);
            }
            unhealthy.push(Endpoint::Remote {
                machine_id: id,
                session,
            });
        }
        unhealthy
    }

    fn revive_enabled_machine(
        &mut self,
        id: &str,
        now: Instant,
        transport: &mut impl ShellTransport,
    ) {
        if let Some(machine) = self.machines.get_mut(id) {
            if machine.profile.enabled
                && matches!(
                    machine.runtime.state,
                    MachineState::Attention(_) | MachineState::Disabled
                )
            {
                let session = machine.selected_session.clone();
                transport.close_remote(id, &session);
                retry_link_now(&mut machine.runtime, now);
            }
        }
    }

    fn send_latest_sidebar_state(&mut self, transport: &mut impl ShellTransport) {
        if !matches!(self.active, Endpoint::Remote { .. }) || self.dock.sidebar_sync.is_some() {
            return;
        }
        let Some(state) = self.dock.sidebars.clone() else {
            return;
        };
        if send_surface_raw(
            &self.active,
            &ClientMessage::ShellSidebars(state.clone()),
            transport,
        )
        .is_ok()
        {
            self.dock.sidebar_sync = Some((self.active.clone(), state.revision));
        }
    }

    fn broadcast_workspace_width(
        &self,
        transport: &mut impl ShellTransport,
    ) -> std::result::Result<(), SurfaceSendError> {
        let local_message = ClientMessage::ShellDockLayout(ShellDockLayout {
            workspace_width: self.dock.workspace_width,
            owns_workspaces: !self.machines.is_empty(),
            ..ShellDockLayout::default()
        });
        self.send_local(&local_message, transport)?;
        let remote_message = ClientMessage::ShellDockLayout(ShellDockLayout {
            workspace_width: self.dock.workspace_width,
            owns_workspaces: !self.machines.is_empty(),
            owns_session_chrome: true,
            ..ShellDockLayout::default()
        });
        for (id, machine) in &self.machines {
            if !matches!(machine.runtime.state, MachineState::Online) {
                continue;
            }
            if transport.is_remote_connected(id, &machine.selected_session) {
                let _ = transport.send_remote(id, &machine.selected_session, &remote_message);
            }
        }
        Ok(())
    }

    fn deliver_host_graphics(
        &self,
        supported: bool,
        transport: &mut impl ShellTransport,
    ) -> Result<()> {
        let message = ClientMessage::HostGraphics { supported };
        self.send_local(&message, transport)
            .map_err(|err| match err {
                SurfaceSendError::LocalFatal(fatal) => fatal,
                SurfaceSendError::Remote { .. } => unreachable!(),
            })?;
        for (machine_id, machine) in &self.machines {
            let session = machine.session();
            let runtime = &machine.runtime;
            if !matches!(runtime.state, MachineState::Online)
                || !transport.is_remote_connected(machine_id, &session)
                || runtime.generation == 0
            {
                continue;
            }
            let _ = transport.send_remote(machine_id, &session, &message);
        }
        Ok(())
    }

    fn send_dock_action(
        &mut self,
        endpoint: &Endpoint,
        message: &ClientMessage,
        transport: &mut impl ShellTransport,
    ) -> std::result::Result<bool, SurfaceSendError> {
        let active = self.active.clone();
        let route = self
            .held_input
            .send_after_typing(endpoint, message, &active, || {
                send_surface_raw(endpoint, message, transport)
            })?;
        if route == InputRoute::Refused {
            self.dock.warn_input_refused();
        }
        Ok(route == InputRoute::Send)
    }

    fn send_interest(
        &self,
        endpoint: &Endpoint,
        interest: SurfaceInterest,
        transport: &mut impl ShellTransport,
    ) -> std::result::Result<(), SurfaceSendError> {
        self.send_surface(
            endpoint,
            &ClientMessage::SurfaceInterest(interest),
            transport,
        )
    }

    fn send_surface(
        &self,
        endpoint: &Endpoint,
        message: &ClientMessage,
        transport: &mut impl ShellTransport,
    ) -> std::result::Result<(), SurfaceSendError> {
        send_surface_raw(endpoint, message, transport)
    }

    fn send_local(
        &self,
        message: &ClientMessage,
        transport: &mut impl ShellTransport,
    ) -> std::result::Result<(), SurfaceSendError> {
        transport.send_local(message).map_err(|err| match err {
            SendError::LocalFatal(fatal) => SurfaceSendError::LocalFatal(fatal),
            SendError::QueueFull => SurfaceSendError::LocalFatal(anyhow!("local input queue full")),
            SendError::RemoteClosed(reason) => SurfaceSendError::LocalFatal(anyhow!(reason)),
        })
    }

    fn endpoint_boot_id(&self, endpoint: &Endpoint) -> Option<u64> {
        match endpoint {
            Endpoint::Local => None,
            Endpoint::Remote {
                machine_id,
                session,
            } => self
                .machines
                .get(machine_id)
                .and_then(|machine| machine.endpoint(session))
                .and_then(|runtime| runtime.boot_id),
        }
    }
}

fn send_surface_raw(
    endpoint: &Endpoint,
    message: &ClientMessage,
    transport: &mut impl ShellTransport,
) -> std::result::Result<(), SurfaceSendError> {
    match endpoint {
        Endpoint::Local => transport.send_local(message).map_err(|err| match err {
            SendError::LocalFatal(fatal) => SurfaceSendError::LocalFatal(fatal),
            SendError::QueueFull => SurfaceSendError::LocalFatal(anyhow!("local input queue full")),
            SendError::RemoteClosed(reason) => SurfaceSendError::LocalFatal(anyhow!(reason)),
        }),
        Endpoint::Remote {
            machine_id,
            session,
        } => transport
            .send_remote(machine_id, session, message)
            .map_err(|err| match err {
                SendError::QueueFull => SurfaceSendError::Remote {
                    endpoint: endpoint.clone(),
                    queue_full: true,
                },
                SendError::RemoteClosed(_) => SurfaceSendError::Remote {
                    endpoint: endpoint.clone(),
                    queue_full: false,
                },
                SendError::LocalFatal(_) => SurfaceSendError::Remote {
                    endpoint: endpoint.clone(),
                    queue_full: false,
                },
            }),
    }
}

fn retry_link_now(runtime: &mut SessionRuntime, now: Instant) {
    runtime.state = MachineState::Reconnecting { at: now };
    runtime.backoff = Duration::from_secs(1);
    runtime.handshake_failures = 0;
}

pub(super) fn reconnect_delay(id: &str, generation: u64, base: Duration) -> Duration {
    let hash = id.bytes().fold(generation, |hash, byte| {
        hash.wrapping_mul(0x100000001b3)
            .wrapping_add(u64::from(byte))
    });
    let percent = 80 + hash % 41;
    Duration::from_millis((base.as_millis() as u64).saturating_mul(percent) / 100)
}

pub(super) fn transition_disconnected_endpoint(
    machine_id: &str,
    session: &str,
    endpoint: &mut SessionRuntime,
    machine_enabled: bool,
    reason: String,
    now: Instant,
) {
    let failed_during_handshake = matches!(endpoint.state, MachineState::Connecting { .. });
    if !machine_enabled {
        endpoint.state = MachineState::Disabled;
        return;
    }
    if reason != "SSH connection closed" {
        endpoint.state = MachineState::Attention(reason);
        return;
    }
    if failed_during_handshake {
        endpoint.handshake_failures = endpoint.handshake_failures.saturating_add(1);
        if endpoint.handshake_failures >= 3 {
            endpoint.state = MachineState::Attention(format!(
                "connection failed repeatedly; run `luvus machine status {machine_id}`"
            ));
            return;
        }
    }
    endpoint.state = MachineState::Reconnecting {
        at: now
            + reconnect_delay(
                &format!("{machine_id}:{session}"),
                endpoint.generation,
                endpoint.backoff,
            ),
    };
    endpoint.backoff = (endpoint.backoff * 2).min(RECONNECT_MAX);
}

fn dock_row_count(machine_count: usize) -> u16 {
    u16::try_from(machine_count).unwrap_or(12).min(12)
}

pub(super) fn projected_dock_row_count(
    machines: &HashMap<String, MachineRuntime>,
    endpoint: &Endpoint,
    local_workspace_count: usize,
) -> u16 {
    let rows = if matches!(endpoint, Endpoint::Local) {
        machines.len()
    } else {
        local_workspace_count
            .min(12usize.saturating_sub(machines.len()))
            .saturating_add(machines.len())
    };
    dock_row_count(rows)
}

pub(super) fn dock_layout(
    endpoint: &Endpoint,
    machines: &HashMap<String, MachineRuntime>,
    _local_workspace_count: usize,
) -> ShellDockLayout {
    ShellDockLayout {
        owns_workspaces: !machines.is_empty(),
        owns_session_chrome: matches!(endpoint, Endpoint::Remote { .. }),
        ..ShellDockLayout::default()
    }
}

pub(super) fn remote_probe_preface(
    interest: SurfaceInterest,
    colors: Option<crate::terminal::theme_probe::TerminalColors>,
) -> [ClientMessage; 2] {
    [
        ClientMessage::SurfaceInterest(interest),
        ClientMessage::TerminalColors(colors),
    ]
}

pub(super) fn prepare_surface_messages(
    colors: &Option<crate::terminal::theme_probe::TerminalColors>,
    graphics_supported: bool,
) -> [ClientMessage; 3] {
    [
        ClientMessage::SurfaceInterest(SurfaceInterest::Prepared),
        ClientMessage::TerminalColors(colors.clone()),
        ClientMessage::HostGraphics {
            supported: graphics_supported,
        },
    ]
}

pub(super) fn activate_surface_messages(
    colors: &Option<crate::terminal::theme_probe::TerminalColors>,
    graphics_supported: bool,
) -> [ClientMessage; 3] {
    [
        ClientMessage::TerminalColors(colors.clone()),
        ClientMessage::HostGraphics {
            supported: graphics_supported,
        },
        ClientMessage::SurfaceInterest(SurfaceInterest::Active),
    ]
}
