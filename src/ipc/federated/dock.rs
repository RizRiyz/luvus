//! Client-owned federated Workspaces dock, machine selector, machine creation
//! form, machine context/delete popup, text editing, hit-testing, and painting.
//!
//! `FederatedDock` owns purely client-UI state and returns typed [`DockAction`]s
//! for [`super::shell::FederatedShell`] to execute against transports, links,
//! and background workers.

use std::collections::{HashMap, HashSet};
use std::io;
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::backend::Backend;
use ratatui::buffer::Cell;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};

use crate::ipc::protocol::{
    self, ClientMessage, FrameData, FrameDiff, MachineFormTheme, ShellDockBlock, ShellDockRect,
    ShellResize, ShellSidebars, ShellWorkspace,
};

use super::host_display::{self, HostDisplay};
use super::shell::{
    machine_can_disconnect, same_selection, Endpoint, MachineRuntime, MachineState, SessionRuntime,
};

pub(super) const WARNING_VISIBLE: Duration = Duration::from_secs(8);
const WARNING_ROWS: usize = 3;

/// Column of a machine or Local heading's chevron inside the Workspaces dock.
/// Workspace rows start their state dot at column 2, so headings outdent by
/// one cell to separate machines from the workspaces listed under them.
pub(super) const ENDPOINT_HEADING_INDENT: u16 = 1;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum KeyOwner {
    Client,
    Server(Endpoint),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum OwnedKeyPhase {
    EvaluatePress,
    ClientRepeat,
    Consume,
    Server(Endpoint),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum DockHit {
    RemoteWorkspace(Endpoint, u16),
    AddWorkspace,
    LocalWorkspace(u16),
    Machine(String),
    Endpoint(Endpoint),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum MachineDockRow {
    LocalHeading,
    RemoteWorkspace(Endpoint, ShellWorkspace),
    LocalWorkspace(ShellWorkspace),
    Machine(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MachineFormHit {
    OpenWorkspaceTab,
    RemoteMachineTab,
    Field(usize),
    ApproveInstall,
    DeclineInstall,
    Saved(usize),
    Submit,
    Cancel,
    Modal,
}

#[derive(Default)]
pub(super) struct MachineForm {
    pub(super) fields: [String; 3],
    pub(super) cursor: usize,
    pub(super) edit_cursors: [usize; 3],
    pub(super) submitting: bool,
    pub(super) error: Option<String>,
    pub(super) install_prompt: Option<String>,
    pub(super) selected_saved: Option<String>,
}

pub(super) enum MachinePopup {
    Menu {
        machine_id: String,
        label: String,
        anchor: (u16, u16),
        rect: Option<Rect>,
        remove_rect: Option<Rect>,
        selected: usize,
    },
    Confirm {
        machine_id: String,
        label: String,
        rect: Option<Rect>,
        confirm_rect: Option<Rect>,
        cancel_rect: Option<Rect>,
        removing: bool,
        error: Option<String>,
    },
}

pub(super) enum DockAction {
    SendAction {
        endpoint: Endpoint,
        message: ClientMessage,
    },
    ClickRemoteWorkspace {
        endpoint: Endpoint,
        workspace_id: String,
    },
    ClickLocalWorkspace {
        workspace_id: String,
    },
    RequestUserSwitch(Endpoint),
    SelectEndpoint(Endpoint),
    CloseOverlay,
    CancelMachineForm,
    SwitchToWorkspaceTab,
    ClickLocalSession(MouseEvent),
    QueueWorkspaceMenu {
        endpoint: Endpoint,
        workspace_id: String,
        col: u16,
        row: u16,
    },
    DisconnectMachine(String),
    EnableMachine {
        machine_id: String,
        approved: bool,
    },
    CreateMachine {
        label: String,
        destination: String,
        session: Option<String>,
        approved: bool,
    },
    RemoveMachine(String),
    OpenPendingEndpoint(Endpoint),
    RefreshCatalog,
    SyncSidebarState,
    BroadcastWorkspaceWidth,
}

#[derive(Default)]
pub(super) struct DockInputOutcome {
    pub(super) consumed: bool,
    pub(super) actions: Vec<DockAction>,
}

pub(super) struct FederatedDock {
    pub(super) local_session: String,
    pub(super) scroll: usize,
    /// Rows the workspace list had when last painted.
    pub(super) list_height: u16,
    pub(super) rect: Option<ShellDockRect>,
    pub(super) workspace_width: Option<u16>,
    pub(super) sidebars: Option<ShellSidebars>,
    /// At most one client-owned sidebar revision waits for an endpoint echo.
    pub(super) sidebar_sync: Option<(Endpoint, u64)>,
    install_label: &'static str,
    install_action_label: &'static str,
    saved_labels: (&'static str, &'static str, &'static str),
    pub(super) width_drag: Option<ShellResize>,
    pub(super) selector_rect: Option<Rect>,
    pub(super) selector_open: bool,
    pub(super) selector_cursor: usize,
    pub(super) warning: Option<String>,
    /// The next screen change follows from the warning, so it must not clear it.
    pub(super) keep_warning: bool,
    /// The warning last painted in the dock, and until when. `None`: over.
    pub(super) warning_shown: Option<(String, Option<Instant>)>,
    pub(super) heading: &'static str,
    pub(super) close_label: &'static str,
    pub(super) clear_label: &'static str,
    pub(super) no_matches_label: &'static str,
    pub(super) workspace_label: &'static str,
    pub(super) remote_machine_label: &'static str,
    pub(super) machine_name_label: &'static str,
    pub(super) ssh_destination_label: &'static str,
    pub(super) session_name_label: &'static str,
    pub(super) create_label: &'static str,
    pub(super) cancel_label: &'static str,
    pub(super) delete_label: &'static str,
    pub(super) working_label: &'static str,
    pub(super) form_theme: MachineFormTheme,
    pub(super) base: Cell,
    pub(super) owner_style: Option<ShellDockRect>,
    pub(super) owner_base: Option<Cell>,
    pub(super) owner_session_slot: Option<Rect>,
    pub(super) owner_session_button: Option<Rect>,
    pub(super) owner_session_hovered: bool,
    pub(super) local_workspaces: Vec<ShellWorkspace>,
    pub(super) local_collapsed: bool,
    pub(super) collapsed_machines: HashSet<String>,
    pub(super) hits: Vec<(DockHit, Rect)>,
    pub(super) hover: Option<DockHit>,
    pub(super) navigation: Option<usize>,
    /// Stable row identity so a text filter cannot activate whatever moved
    /// into the old slot.
    pub(super) selected_hit: Option<DockHit>,
    pub(super) selected_workspace_id: Option<String>,
    pub(super) workspace_query: crate::search::DockTextQuery,
    pub(super) workspace_search: crate::search::DockTextQuery,
    pub(super) search_origin: Option<DockHit>,
    pub(super) search_origin_id: Option<String>,
    pub(super) activation_blocked: bool,
    pub(super) search_miss: bool,
    pub(super) clear_rect: Option<Rect>,
    pub(super) clear_is_search: bool,
    pub(super) navigation_reveal: bool,
    pub(super) focus_seen: bool,
    workspace_buffer: ratatui::buffer::Buffer,
    pub(super) pending_rect: Option<Option<ShellDockRect>>,
    pub(super) revealed_workspace: Option<(Endpoint, String, bool)>,
    pub(super) machine_form: Option<MachineForm>,
    pub(super) machine_draft: Option<MachineForm>,
    pub(super) saved_ids: Vec<String>,
    pub(super) machine_form_rect: Option<Rect>,
    pub(super) machine_form_hits: Vec<(MachineFormHit, Rect)>,
    pub(super) machine_form_backdrop_pending: bool,
    pub(super) machine_popup: Option<MachinePopup>,
    /// Physical keys stay with the side that consumed their Press even when a
    /// selector opens or closes before the matching Repeat/Release arrives.
    pub(super) key_owners: HashMap<(KeyCode, bool), KeyOwner>,
    pub(super) dirty: bool,
}

impl Default for FederatedDock {
    fn default() -> Self {
        Self {
            local_session: crate::session::display_name(),
            scroll: 0,
            list_height: 0,
            rect: None,
            workspace_width: None,
            sidebars: None,
            sidebar_sync: None,
            install_label: crate::i18n::cli::machine_install_label(
                crate::i18n::cli::Context::configured().language(),
            ),
            install_action_label: crate::i18n::cli::machine_install_action_label(
                crate::i18n::cli::Context::configured().language(),
            ),
            saved_labels: crate::i18n::cli::machine_saved_labels(
                crate::i18n::cli::Context::configured().language(),
            ),
            width_drag: None,
            selector_rect: None,
            selector_open: false,
            selector_cursor: 0,
            warning: None,
            keep_warning: false,
            warning_shown: None,
            heading: crate::i18n::EN.machines,
            close_label: crate::i18n::EN.act_close,
            clear_label: crate::i18n::EN.dock_clear,
            no_matches_label: crate::i18n::EN.dock_no_matches,
            workspace_label: crate::i18n::EN.open_workspace,
            remote_machine_label: crate::i18n::EN.remote_machine,
            machine_name_label: crate::i18n::EN.machine_name,
            ssh_destination_label: crate::i18n::EN.ssh_destination,
            session_name_label: crate::i18n::EN.session_name,
            create_label: crate::i18n::EN.act_create,
            cancel_label: crate::i18n::EN.act_cancel,
            delete_label: crate::i18n::EN.act_delete,
            working_label: crate::i18n::EN.mc_working,
            form_theme: MachineFormTheme {
                surface: protocol::pack(Color::Reset),
                border: protocol::pack(Color::DarkGray),
                text: protocol::pack(Color::Reset),
                subtext0: protocol::pack(Color::DarkGray),
                subtext1: protocol::pack(Color::Gray),
                accent: protocol::pack(Color::Yellow),
                accent_text: protocol::pack(Color::Black),
                divider: protocol::pack(Color::DarkGray),
                rule: protocol::pack(Color::DarkGray),
                error: protocol::pack(Color::LightRed),
            },
            base: Cell::default(),
            owner_style: None,
            owner_base: None,
            owner_session_slot: None,
            owner_session_button: None,
            owner_session_hovered: false,
            local_workspaces: Vec::new(),
            local_collapsed: false,
            collapsed_machines: HashSet::new(),
            hits: Vec::new(),
            hover: None,
            navigation: None,
            selected_hit: None,
            selected_workspace_id: None,
            workspace_query: crate::search::DockTextQuery::default(),
            workspace_search: crate::search::DockTextQuery::default(),
            search_origin: None,
            search_origin_id: None,
            activation_blocked: false,
            search_miss: false,
            clear_rect: None,
            clear_is_search: false,
            navigation_reveal: false,
            focus_seen: false,
            workspace_buffer: ratatui::buffer::Buffer::empty(Rect::default()),
            pending_rect: None,
            revealed_workspace: None,
            machine_form: None,
            machine_draft: None,
            saved_ids: Vec::new(),
            machine_form_rect: None,
            machine_form_hits: Vec::new(),
            machine_form_backdrop_pending: false,
            machine_popup: None,
            key_owners: HashMap::new(),
            dirty: true,
        }
    }
}

impl FederatedDock {
    pub(super) fn localized() -> Self {
        let labels = crate::i18n::by_code(&crate::config::load().language);
        Self {
            heading: labels.workspaces,
            close_label: labels.act_close,
            clear_label: labels.dock_clear,
            no_matches_label: labels.dock_no_matches,
            workspace_label: labels.open_workspace,
            remote_machine_label: labels.remote_machine,
            machine_name_label: labels.machine_name,
            ssh_destination_label: labels.ssh_destination,
            session_name_label: labels.session_name,
            create_label: labels.act_create,
            cancel_label: labels.act_cancel,
            delete_label: labels.act_delete,
            working_label: labels.mc_working,
            ..Self::default()
        }
    }

    pub(super) fn overlay_open(&self) -> bool {
        self.selector_open || self.machine_form.is_some() || self.machine_popup.is_some()
    }

    pub(super) fn close_switch_overlays(&mut self) {
        self.selector_open = false;
        self.selector_rect = None;
        self.machine_form = None;
        self.machine_form_rect = None;
        self.machine_form_hits.clear();
        self.machine_form_backdrop_pending = false;
        self.dirty = true;
    }

    pub(super) fn close_overlays(&mut self) {
        self.close_switch_overlays();
        self.machine_popup = None;
    }

    pub(super) fn open_selector(
        &mut self,
        active: &Endpoint,
        machines: &HashMap<String, MachineRuntime>,
    ) {
        let endpoints = selector_endpoints(machines);
        self.selector_cursor = endpoints
            .iter()
            .position(|endpoint| same_selection(endpoint, active))
            .unwrap_or(0);
        self.selector_open = true;
        self.machine_form = None;
        self.machine_form_rect = None;
        self.machine_form_hits.clear();
        self.machine_form_backdrop_pending = false;
        self.machine_popup = None;
        self.dirty = true;
    }

    pub(super) fn open_machine_create(&mut self, theme: MachineFormTheme, modal: ShellDockBlock) {
        self.selector_open = false;
        self.machine_popup = None;
        self.machine_form = Some(self.machine_draft.take().unwrap_or_default());
        self.form_theme = theme;
        self.machine_form_rect = Some(Rect::new(modal.x, modal.y, modal.width, modal.height));
        self.machine_form_backdrop_pending = false;
        self.warning = None;
        self.dirty = true;
    }

    pub(super) fn set_machine_form_error(&mut self, message: &str) {
        if let Some(form) = self.machine_form.as_mut() {
            form.submitting = false;
            form.error = Some(message.to_string());
            self.dirty = true;
        }
    }

    pub(super) fn warn(&mut self, warning: &str) {
        self.warning = Some(warning.to_string());
        self.keep_warning = true;
        self.dirty = true;
    }

    pub(super) fn warn_input_refused(&mut self) {
        self.warning_shown = None;
        self.warn("session is not keeping up; input was dropped");
    }

    pub(super) fn warn_typing_dropped(&mut self) {
        let dropped = "unsent typing was dropped";
        let warning = match self.warning.take() {
            Some(reason) => format!("{reason}; {dropped}"),
            None => dropped.to_string(),
        };
        self.warn(&warning);
    }

    pub(super) fn warning_deadline(&self) -> Option<Instant> {
        self.warning_shown.as_ref().and_then(|(_, until)| *until)
    }

    pub(super) fn warning_due(&mut self, now: Instant) -> bool {
        let Some(warning) = &self.warning else {
            self.warning_shown = None;
            return false;
        };
        if self.warning_shown.as_ref().map(|(shown, _)| shown) != Some(warning) {
            self.warning_shown = Some((warning.clone(), Some(now + WARNING_VISIBLE)));
        }
        self.warning_deadline().is_some_and(|until| until > now)
    }

    pub(super) fn expire_warning(&mut self, now: Instant) {
        if self.warning_deadline().is_some_and(|until| until <= now) {
            if let Some((_, until)) = &mut self.warning_shown {
                *until = None;
            }
            self.dirty = true;
        }
    }

    pub(super) fn owned_key_phase(
        &mut self,
        message: &ClientMessage,
        active: &Endpoint,
    ) -> OwnedKeyPhase {
        let ClientMessage::Key(key) = message else {
            return OwnedKeyPhase::EvaluatePress;
        };
        let identity = federated_key_identity(*key);
        match key.kind {
            KeyEventKind::Press => OwnedKeyPhase::EvaluatePress,
            KeyEventKind::Repeat => match self.key_owners.get(&identity) {
                Some(KeyOwner::Client) if self.client_repeat_allowed(*key) => {
                    OwnedKeyPhase::ClientRepeat
                }
                Some(KeyOwner::Client) => OwnedKeyPhase::Consume,
                Some(KeyOwner::Server(endpoint)) => OwnedKeyPhase::Server(endpoint.clone()),
                None => OwnedKeyPhase::Server(active.clone()),
            },
            KeyEventKind::Release => match self.key_owners.remove(&identity) {
                Some(KeyOwner::Client) => OwnedKeyPhase::Consume,
                Some(KeyOwner::Server(endpoint)) => OwnedKeyPhase::Server(endpoint),
                None => OwnedKeyPhase::Server(active.clone()),
            },
        }
    }

    pub(super) fn record_press_owner(&mut self, key: KeyEvent, consumed: bool, active: &Endpoint) {
        if key.kind == KeyEventKind::Press {
            self.key_owners.insert(
                federated_key_identity(key),
                if consumed {
                    KeyOwner::Client
                } else {
                    KeyOwner::Server(active.clone())
                },
            );
        }
    }

    fn client_repeat_allowed(&self, key: KeyEvent) -> bool {
        let navigation_open = self.selector_open
            || self.navigation.is_some()
            || matches!(self.machine_popup, Some(MachinePopup::Menu { .. }));
        if !navigation_open {
            return false;
        }
        if matches!(
            key.code,
            KeyCode::Up
                | KeyCode::Down
                | KeyCode::PageUp
                | KeyCode::PageDown
                | KeyCode::Home
                | KeyCode::End
                | KeyCode::Char('j' | 'k' | 'g' | 'G')
        ) {
            return true;
        }
        let editing = self.workspace_search.editing() || self.workspace_query.editing();
        editing
            && (key.code == KeyCode::Backspace
                || crate::app::dock_filter::query_text_char(&key).is_some())
    }

    pub(super) fn apply_pending_shell_rect(&mut self) {
        let Some(reported) = self.pending_rect.take() else {
            return;
        };
        let rect = active_shell_rect(reported);
        if let Some(rect) = rect.filter(|_| self.owner_style.is_none()) {
            self.form_theme = rect.chrome;
        }
        self.rect = rect;
        if let Some(rect) = rect {
            if self.machine_form.is_some() && rect.workspace_modal {
                self.machine_form_rect = rect
                    .overlay
                    .map(|overlay| Rect::new(overlay.x, overlay.y, overlay.width, overlay.height));
            }
            if rect.workspace_focused && !rect.workspace_modal && !self.focus_seen {
                self.navigation = Some(0);
                self.navigation_reveal = true;
            }
            self.focus_seen = rect.workspace_focused && !rect.workspace_modal;
        }
        self.dirty = true;
    }

    pub(super) fn cache_projection(
        &mut self,
        frame: &FrameData,
        truecolor: bool,
        owner_local: bool,
    ) {
        if owner_local
            && [self.owner_style, self.rect]
                .into_iter()
                .flatten()
                .any(|rect| rect.overlay_dims_background)
        {
            return;
        }
        let (x, y) = self.rect.map_or((0, 0), |rect| (rect.x, rect.y));
        if self.rect.is_some_and(|rect| !rect.can_sample_background()) {
            return;
        }
        let index = usize::from(y)
            .saturating_mul(usize::from(frame.width))
            .saturating_add(usize::from(x));
        if let Some(cell) = frame.cells.get(index) {
            self.base =
                host_display::make_cell(&cell.symbol, cell.fg, cell.bg, cell.mods, truecolor);
            if owner_local {
                self.owner_base = Some(self.base.clone());
            }
        }
    }

    /// Theme changes usually arrive as a diff, not a full frame. Sample the
    /// dock background from that diff so Workspaces does not repaint the
    /// previous theme.
    pub(super) fn resample_base_from_diff(&mut self, diff: &FrameDiff, truecolor: bool) -> bool {
        let Some(rect) = self.rect else {
            return false;
        };
        if rect.overlay_dims_background {
            return false;
        }
        let width = u32::from(diff.width);
        if width == 0 || rect.width == 0 || rect.height == 0 {
            return false;
        }
        let mut sampled = None;
        for run in &diff.runs {
            for (offset, symbol) in run.symbols.iter().enumerate() {
                if symbol != " " {
                    continue;
                }
                let index = run.start.saturating_add(offset as u32);
                let x = (index % width) as u16;
                let y = (index / width) as u16;
                if x < rect.x
                    || y < rect.y
                    || x >= rect.x.saturating_add(rect.width)
                    || y >= rect.y.saturating_add(rect.height)
                {
                    continue;
                }
                if rect
                    .overlay
                    .is_some_and(|overlay| shell_block_contains(overlay, x, y))
                {
                    continue;
                }
                sampled = Some(host_display::make_cell(
                    symbol, run.fg, run.bg, run.mods, truecolor,
                ));
                break;
            }
            if sampled.is_some() {
                break;
            }
        }
        let Some(sampled) = sampled else {
            return false;
        };
        if self.base == sampled && self.owner_base.as_ref() == Some(&sampled) {
            return false;
        }
        self.base = sampled.clone();
        self.owner_base = Some(sampled);
        self.dirty = true;
        true
    }

    pub(super) fn diff_touches_chrome(&self, diff: &FrameDiff) -> bool {
        self.rect.is_some_and(|rect| {
            frame_diff_intersects_rect(diff, Rect::new(rect.x, rect.y, rect.width, rect.height))
        }) || self
            .owner_session_slot
            .is_some_and(|rect| frame_diff_intersects_rect(diff, rect))
            || self
                .owner_session_button
                .is_some_and(|rect| frame_diff_intersects_rect(diff, rect))
    }

    pub(super) fn has_newer_sidebar_revision(&self, acknowledged: u64) -> bool {
        self.sidebars
            .as_ref()
            .is_some_and(|current| current.revision > acknowledged)
    }

    pub(super) fn update_client_sidebar_drag(&mut self, column: u16) -> bool {
        let Some(drag) = self.width_drag else {
            return false;
        };
        let width = resized_workspace_width(drag, column);
        let Some(state) = self.sidebars.as_mut() else {
            return false;
        };
        let side = if drag.left {
            &mut state.layout.left
        } else {
            &mut state.layout.right
        };
        if side.width == width {
            return false;
        }
        side.width = width;
        state.revision = state.revision.saturating_add(1);
        true
    }

    pub(super) fn owner_session_projection(&self) -> Option<(Rect, Rect, String)> {
        self.owner_session_button?;
        let slot = self
            .rect
            .and_then(|rect| rect.session_slot)
            .map(|slot| Rect::new(slot.x, slot.y, slot.width, slot.height))
            .or(self.owner_session_slot)?;
        if slot.width == 0 || slot.height == 0 {
            return None;
        }
        let name = crate::ui::truncate(&self.local_session, slot.width.saturating_sub(2) as usize);
        let label = format!(" {name} ");
        let width = (crate::ui::display_width(&label) as u16).min(slot.width);
        let button = Rect::new(slot.x, slot.y, width, 1.min(slot.height));
        Some((slot, button, label))
    }

    pub(super) fn visible_rows(
        &self,
        machines: &HashMap<String, MachineRuntime>,
        active: &Endpoint,
    ) -> Vec<MachineDockRow> {
        let rows = machine_dock_rows(machines, active, &self.local_workspaces)
            .into_iter()
            .filter(|row| match row {
                MachineDockRow::LocalWorkspace(_) => !self.local_collapsed,
                MachineDockRow::RemoteWorkspace(Endpoint::Remote { machine_id, .. }, _) => {
                    !self.collapsed_machines.contains(machine_id)
                }
                _ => true,
            })
            .collect::<Vec<_>>();
        if !self.workspace_query.active() {
            return rows;
        }
        filter_shell_workspace_rows(rows, &self.workspace_query.fuzzy())
    }

    /// Purely evaluates client-UI input (sidebar drag, popup, form, selector,
    /// owner session button, keyboard list navigation, search/filter, and dock
    /// pointer hits) and returns whether the input was consumed plus any
    /// high-level [`DockAction`]s for [`super::shell::FederatedShell`].
    pub(super) fn handle_input(
        &mut self,
        message: &ClientMessage,
        active: &Endpoint,
        machines: &HashMap<String, MachineRuntime>,
    ) -> DockInputOutcome {
        let mut out = DockInputOutcome::default();
        if matches!(
            message,
            ClientMessage::TerminalColors(_) | ClientMessage::HostGraphics { .. }
        ) {
            return out;
        }

        // Active sidebar drag (scoped mode)
        if self.sidebars.is_some() && !self.overlay_open() {
            if let ClientMessage::Mouse(mouse) = message {
                if self.width_drag.is_some()
                    && matches!(
                        mouse.kind,
                        MouseEventKind::Drag(MouseButton::Left)
                            | MouseEventKind::Up(MouseButton::Left)
                    )
                {
                    if matches!(active, Endpoint::Remote { .. }) {
                        if self.update_client_sidebar_drag(mouse.column) {
                            out.actions.push(DockAction::SyncSidebarState);
                        }
                        if mouse.kind == MouseEventKind::Up(MouseButton::Left) {
                            self.width_drag = None;
                        }
                        out.consumed = true;
                        return out;
                    }
                    if mouse.kind == MouseEventKind::Up(MouseButton::Left) {
                        self.width_drag = None;
                    }
                    return out;
                }
            }
        }

        // Active sidebar drag (legacy unscoped width mode)
        if !machines.is_empty() && self.sidebars.is_none() && !self.overlay_open() {
            if let ClientMessage::Mouse(mouse) = message {
                if let Some(drag) = self.width_drag {
                    if matches!(
                        mouse.kind,
                        MouseEventKind::Drag(MouseButton::Left)
                            | MouseEventKind::Up(MouseButton::Left)
                    ) {
                        let width = resized_workspace_width(drag, mouse.column);
                        if self.workspace_width != Some(width) {
                            self.workspace_width = Some(width);
                            out.actions.push(DockAction::BroadcastWorkspaceWidth);
                        }
                        if mouse.kind == MouseEventKind::Up(MouseButton::Left) {
                            self.width_drag = None;
                        }
                        out.consumed = true;
                        return out;
                    }
                }
            }
        }

        // Starting a sidebar resize drag
        if !self.overlay_open() && (self.sidebars.is_some() || !machines.is_empty()) {
            if let (ClientMessage::Mouse(mouse), Some(rect)) = (message, self.rect) {
                if mouse.kind == MouseEventKind::Down(MouseButton::Left) && !rect.workspace_modal {
                    if let Some(seam) = rect.resize.filter(|seam| {
                        mouse.column == seam.column
                            && mouse.row >= seam.top
                            && mouse.row < seam.bottom
                    }) {
                        if rect
                            .overlay
                            .is_some_and(|overlay| overlay.contains(mouse.column, mouse.row))
                        {
                            out.consumed = true;
                            return out;
                        }
                        self.width_drag = Some(seam);
                        out.consumed =
                            self.sidebars.is_none() || matches!(active, Endpoint::Remote { .. });
                        return out;
                    }
                }
            }
        }

        if self.machine_popup.is_some() {
            return self.handle_machine_popup_input(message, machines);
        }

        if self.machine_form.is_some() {
            return self.handle_machine_form_input(message, machines);
        }

        if self.selector_open {
            return self.handle_selector_input(message, machines);
        }

        // Owner-local session switcher button when viewing a remote endpoint
        if let ClientMessage::Mouse(mouse) = message {
            let over_local_session = self
                .owner_session_projection()
                .is_some_and(|(_, rect, _)| rect.contains((mouse.column, mouse.row).into()));
            if mouse.kind == MouseEventKind::Moved
                && self.owner_session_hovered != over_local_session
            {
                self.owner_session_hovered = over_local_session;
                self.dirty = true;
            }
            if over_local_session
                && mouse.kind == MouseEventKind::Down(MouseButton::Left)
                && !matches!(active, Endpoint::Local)
            {
                out.actions.push(DockAction::ClickLocalSession(*mouse));
                out.consumed = true;
                return out;
            }
        }

        if machines.is_empty() {
            return out;
        }

        // A native popup owns keyboard and paste even while a dock query or
        // selection is retained underneath it.
        if self.rect.is_some_and(|rect| rect.workspace_modal)
            && matches!(message, ClientMessage::Key(_) | ClientMessage::Paste(_))
        {
            return out;
        }

        if self.navigation.is_some() && self.focus_seen {
            if let ClientMessage::Paste(text) = message {
                if self.workspace_search.editing() {
                    self.workspace_search.append(text);
                    let rows = self.visible_rows(machines, active);
                    self.locate_shell_search(&rows, true, true);
                    self.dirty = true;
                } else if self.workspace_query.editing() {
                    self.workspace_query.append(text);
                    let rows = self.visible_rows(machines, active);
                    self.remember_selection(&rows);
                    self.dirty = true;
                }
                out.consumed = true;
                return out;
            }
        }

        if let (Some(_index), ClientMessage::Key(key), Some(rect)) =
            (self.navigation, message, self.rect)
        {
            return self.handle_navigation_key(key, rect, active, machines);
        }

        // Translate native menu anchor 'a' on the selected workspace row.
        if let ClientMessage::Key(key) = message {
            if key.code == KeyCode::Char('a') && key.modifiers.is_empty() && self.rect.is_some() {
                for (hit, area) in &self.hits {
                    if let Some((endpoint, workspace_id)) = self.workspace_hit_target(hit, machines)
                    {
                        let workspaces = match &endpoint {
                            Endpoint::Local => Some(&self.local_workspaces),
                            Endpoint::Remote {
                                machine_id,
                                session,
                            } => machines
                                .get(machine_id)
                                .and_then(|machine| machine.endpoint(session))
                                .map(|runtime| &runtime.workspaces),
                        };
                        if same_selection(&endpoint, active)
                            && workspaces.is_some_and(|rows| {
                                rows.iter().any(|ws| ws.id == workspace_id && ws.selected)
                            })
                        {
                            out.actions.push(DockAction::SendAction {
                                endpoint: active.clone(),
                                message: ClientMessage::ShellWorkspaceMenu {
                                    workspace_id,
                                    col: area.x + 2,
                                    row: area.y,
                                },
                            });
                            out.consumed = true;
                            return out;
                        }
                    }
                }
            }
        }

        let ClientMessage::Mouse(mouse) = message else {
            return out;
        };
        self.handle_dock_mouse(*mouse, active, machines)
    }

    fn handle_machine_popup_input(
        &mut self,
        message: &ClientMessage,
        machines: &HashMap<String, MachineRuntime>,
    ) -> DockInputOutcome {
        let mut out = DockInputOutcome {
            consumed: true,
            actions: Vec::new(),
        };
        if let Some(MachinePopup::Menu {
            machine_id,
            rect,
            selected,
            ..
        }) = self.machine_popup.as_mut()
        {
            let mut activate_connection = false;
            match message {
                ClientMessage::Key(key) => {
                    if move_machine_popup_selection(selected, &key.code) {
                        self.dirty = true;
                    } else if key.code == KeyCode::Enter && *selected == 0 {
                        activate_connection = true;
                    }
                }
                ClientMessage::Mouse(mouse)
                    if mouse.kind == MouseEventKind::Down(MouseButton::Left) =>
                {
                    activate_connection = rect.is_some_and(|rect| {
                        rect.contains((mouse.column, mouse.row).into()) && mouse.row == rect.y + 1
                    });
                }
                _ => {}
            }
            if activate_connection {
                let id = machine_id.clone();
                out.actions.push(DockAction::CloseOverlay);
                if let Some(machine) = machines.get(&id) {
                    if machine_can_disconnect(&machine.runtime.state) {
                        out.actions.push(DockAction::DisconnectMachine(id));
                    } else {
                        out.actions.push(DockAction::EnableMachine {
                            machine_id: id,
                            approved: false,
                        });
                    }
                }
                self.dirty = true;
                return out;
            }
        }
        match message {
            ClientMessage::Key(key) => match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('n')
                    if !self.machine_popup_removing() =>
                {
                    out.actions.push(DockAction::CloseOverlay);
                }
                KeyCode::Enter => {
                    self.advance_machine_popup(&mut out.actions);
                }
                KeyCode::Char('y')
                    if matches!(self.machine_popup, Some(MachinePopup::Confirm { .. })) =>
                {
                    self.advance_machine_popup(&mut out.actions);
                }
                _ => {}
            },
            ClientMessage::Mouse(mouse)
                if mouse.kind == MouseEventKind::Down(MouseButton::Left) =>
            {
                let point = (mouse.column, mouse.row).into();
                let (inside, action, cancel, can_close) = match self.machine_popup.as_ref() {
                    Some(MachinePopup::Menu {
                        rect, remove_rect, ..
                    }) => (
                        rect.is_some_and(|rect| rect.contains(point)),
                        remove_rect.is_some_and(|rect| rect.contains(point)),
                        false,
                        true,
                    ),
                    Some(MachinePopup::Confirm {
                        rect,
                        confirm_rect,
                        cancel_rect,
                        removing,
                        ..
                    }) => (
                        rect.is_some_and(|rect| rect.contains(point)),
                        !removing && confirm_rect.is_some_and(|rect| rect.contains(point)),
                        !removing && cancel_rect.is_some_and(|rect| rect.contains(point)),
                        !removing,
                    ),
                    None => (false, false, false, false),
                };
                if action {
                    self.advance_machine_popup(&mut out.actions);
                } else if can_close && (cancel || !inside) {
                    out.actions.push(DockAction::CloseOverlay);
                }
            }
            ClientMessage::Resize { .. } => {
                self.dirty = true;
                out.consumed = false;
            }
            _ => {}
        }
        out
    }

    fn handle_machine_form_input(
        &mut self,
        message: &ClientMessage,
        machines: &HashMap<String, MachineRuntime>,
    ) -> DockInputOutcome {
        let mut out = DockInputOutcome {
            consumed: true,
            actions: Vec::new(),
        };
        if self.machine_form_awaiting_approval() {
            match message {
                ClientMessage::Key(key) => match install_prompt_choice(&key.code) {
                    Some(true) => {
                        self.clear_install_prompt();
                        self.activate_machine_form(machines, true, &mut out.actions);
                    }
                    Some(false) => self.clear_install_prompt(),
                    None => {}
                },
                ClientMessage::Mouse(mouse)
                    if mouse.kind == MouseEventKind::Down(MouseButton::Left) =>
                {
                    let hit = self
                        .machine_form_hits
                        .iter()
                        .find(|(_, rect)| rect.contains((mouse.column, mouse.row).into()))
                        .map(|(hit, _)| *hit);
                    match hit {
                        Some(MachineFormHit::ApproveInstall) => {
                            self.clear_install_prompt();
                            self.activate_machine_form(machines, true, &mut out.actions);
                        }
                        Some(MachineFormHit::DeclineInstall) | None => self.clear_install_prompt(),
                        _ => {}
                    }
                }
                ClientMessage::Resize { .. } => {
                    self.machine_form_rect = None;
                    self.machine_form_backdrop_pending = true;
                    self.dirty = true;
                }
                _ => {}
            }
            return out;
        }

        match message {
            ClientMessage::Key(key) => match key.code {
                KeyCode::Esc if !self.machine_form_submitting() => {
                    out.actions.push(DockAction::CancelMachineForm);
                }
                KeyCode::Tab | KeyCode::BackTab if !self.machine_form_submitting() => {
                    out.actions.push(DockAction::SwitchToWorkspaceTab);
                }
                KeyCode::Down if !self.machine_form_submitting() => {
                    self.move_machine_form_cursor(1);
                }
                KeyCode::Up if !self.machine_form_submitting() => {
                    self.move_machine_form_cursor(-1);
                }
                KeyCode::Enter if !self.machine_form_submitting() => {
                    self.activate_machine_form(machines, false, &mut out.actions);
                }
                KeyCode::Left if !self.machine_form_submitting() => {
                    self.move_machine_form_edit_cursor(-1, key.modifiers);
                }
                KeyCode::Right if !self.machine_form_submitting() => {
                    self.move_machine_form_edit_cursor(1, key.modifiers);
                }
                KeyCode::Home if !self.machine_form_submitting() => {
                    self.move_machine_form_edit_cursor_to_edge(false);
                }
                KeyCode::End if !self.machine_form_submitting() => {
                    self.move_machine_form_edit_cursor_to_edge(true);
                }
                KeyCode::Backspace if !self.machine_form_submitting() => {
                    self.delete_machine_form_text(false, key.modifiers);
                }
                KeyCode::Delete if !self.machine_form_submitting() => {
                    self.delete_machine_form_text(true, key.modifiers);
                }
                KeyCode::Char(character)
                    if !self.machine_form_submitting()
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.append_machine_form_text(&character.to_string());
                }
                _ => {}
            },
            ClientMessage::Paste(text) if !self.machine_form_submitting() => {
                self.append_machine_form_text(text);
            }
            ClientMessage::Mouse(mouse)
                if mouse.kind == MouseEventKind::Down(MouseButton::Left) =>
            {
                let hit = self
                    .machine_form_hits
                    .iter()
                    .find(|(_, rect)| rect.contains((mouse.column, mouse.row).into()))
                    .map(|(hit, _)| *hit);
                match hit {
                    Some(MachineFormHit::OpenWorkspaceTab) if !self.machine_form_submitting() => {
                        out.actions.push(DockAction::SwitchToWorkspaceTab);
                    }
                    Some(MachineFormHit::RemoteMachineTab | MachineFormHit::Modal) => {}
                    Some(MachineFormHit::Field(field)) if !self.machine_form_submitting() => {
                        if let Some(form) = self.machine_form.as_mut() {
                            form.cursor = field.min(form.fields.len() - 1);
                            form.selected_saved = None;
                            self.dirty = true;
                        }
                    }
                    Some(MachineFormHit::Submit) if !self.machine_form_submitting() => {
                        self.activate_machine_form(machines, false, &mut out.actions);
                    }
                    Some(MachineFormHit::Saved(index)) if !self.machine_form_submitting() => {
                        if let Some(id) = self.saved_ids.get(index).cloned() {
                            if let Some(form) = self.machine_form.as_mut() {
                                form.cursor = form.fields.len() + index;
                                form.selected_saved = Some(id.clone());
                                form.error = None;
                            }
                            self.dirty = true;
                            if machines
                                .get(&id)
                                .is_some_and(|machine| machine.profile.enabled)
                            {
                                self.activate_machine_form(machines, false, &mut out.actions);
                            }
                        }
                    }
                    Some(MachineFormHit::Cancel) if !self.machine_form_submitting() => {
                        out.actions.push(DockAction::CancelMachineForm);
                    }
                    Some(_) => {}
                    None if !self.machine_form_submitting() => {
                        out.actions.push(DockAction::CancelMachineForm);
                    }
                    None => {}
                }
            }
            ClientMessage::Resize { .. } => {
                self.machine_form_rect = None;
                self.machine_form_backdrop_pending = true;
                self.dirty = false;
                out.consumed = false;
            }
            _ => {}
        }
        out
    }

    fn handle_selector_input(
        &mut self,
        message: &ClientMessage,
        machines: &HashMap<String, MachineRuntime>,
    ) -> DockInputOutcome {
        let mut out = DockInputOutcome {
            consumed: true,
            actions: Vec::new(),
        };
        match message {
            ClientMessage::Key(key) => {
                let endpoints = selector_endpoints(machines);
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => {
                        out.actions.push(DockAction::CloseOverlay);
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.selector_cursor = self.selector_cursor.saturating_sub(1);
                        self.dirty = true;
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if !endpoints.is_empty() {
                            self.selector_cursor =
                                (self.selector_cursor + 1).min(endpoints.len() - 1);
                        }
                        self.dirty = true;
                    }
                    KeyCode::Home => {
                        self.selector_cursor = 0;
                        self.dirty = true;
                    }
                    KeyCode::End => {
                        self.selector_cursor = endpoints.len().saturating_sub(1);
                        self.dirty = true;
                    }
                    KeyCode::Char('r') => {
                        out.actions.push(DockAction::RefreshCatalog);
                        self.dirty = true;
                    }
                    KeyCode::Enter => {
                        if let Some(endpoint) = endpoints.get(self.selector_cursor) {
                            out.actions
                                .push(DockAction::SelectEndpoint(endpoint.clone()));
                        } else {
                            out.actions.push(DockAction::CloseOverlay);
                        }
                    }
                    _ => {}
                }
            }
            ClientMessage::Mouse(mouse)
                if mouse.kind == MouseEventKind::Down(MouseButton::Left) =>
            {
                let hit = self.hits.iter().find_map(|(hit, rect)| {
                    rect.contains((mouse.column, mouse.row).into())
                        .then(|| match hit {
                            DockHit::Endpoint(endpoint) | DockHit::RemoteWorkspace(endpoint, _) => {
                                Some(endpoint.clone())
                            }
                            DockHit::AddWorkspace
                            | DockHit::LocalWorkspace(_)
                            | DockHit::Machine(_) => None,
                        })
                        .flatten()
                });
                if let Some(endpoint) = hit {
                    out.actions.push(DockAction::SelectEndpoint(endpoint));
                } else if !self
                    .selector_rect
                    .is_some_and(|rect| rect.contains((mouse.column, mouse.row).into()))
                {
                    out.actions.push(DockAction::CloseOverlay);
                }
            }
            ClientMessage::Resize { .. } => {
                self.dirty = true;
                out.consumed = false;
            }
            _ => {}
        }
        out
    }

    fn handle_navigation_key(
        &mut self,
        key: &KeyEvent,
        rect: ShellDockRect,
        active: &Endpoint,
        machines: &HashMap<String, MachineRuntime>,
    ) -> DockInputOutcome {
        let mut out = DockInputOutcome {
            consumed: true,
            actions: Vec::new(),
        };
        if self.workspace_search.editing() && dock_query_consumes(key) {
            match crate::app::dock_filter::edit_query(&mut self.workspace_search, key) {
                crate::app::dock_filter::QueryEdit::Updated => {
                    let rows = self.visible_rows(machines, active);
                    self.locate_shell_search(&rows, true, true);
                }
                crate::app::dock_filter::QueryEdit::Canceled => {
                    let rows = self.visible_rows(machines, active);
                    self.restore_canceled_shell_search(&rows);
                }
                crate::app::dock_filter::QueryEdit::Committed
                | crate::app::dock_filter::QueryEdit::Ignored => {}
            }
            self.dirty = true;
            return out;
        }
        if self.workspace_query.editing() && dock_query_consumes(key) {
            if !matches!(
                crate::app::dock_filter::edit_query(&mut self.workspace_query, key),
                crate::app::dock_filter::QueryEdit::Ignored
            ) {
                let rows = self.visible_rows(machines, active);
                self.remember_selection(&rows);
                self.dirty = true;
            }
            return out;
        }
        if key.kind != KeyEventKind::Repeat && crate::app::dock_filter::is_list_search_key(key) {
            self.search_origin = self.selected_hit.clone();
            self.search_origin_id = self.selected_workspace_id.clone();
            self.search_miss = false;
            self.workspace_search.begin();
            self.dirty = true;
            return out;
        }
        if key.kind != KeyEventKind::Repeat && crate::app::dock_filter::is_list_filter_key(key) {
            self.workspace_query.begin();
            self.dirty = true;
            return out;
        }
        if key.code == KeyCode::Esc && self.workspace_search.active() {
            self.workspace_search.clear_committed();
            self.search_miss = false;
            self.dirty = true;
            return out;
        }
        if key.code == KeyCode::Esc && self.workspace_query.active() {
            self.workspace_query.clear_committed();
            let rows = self.visible_rows(machines, active);
            self.remember_selection(&rows);
            self.dirty = true;
            return out;
        }
        if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            let rows = self.visible_rows(machines, active);
            self.remember_selection(&rows);
            let index = self.navigation.unwrap_or(0);
            let end = rows.len().saturating_sub(1);
            let next = match key.code {
                KeyCode::Up | KeyCode::Char('k') => Some(index.saturating_sub(1)),
                KeyCode::Down | KeyCode::Char('j') => Some((index + 1).min(end)),
                KeyCode::Home | KeyCode::Char('g') => Some(0),
                KeyCode::End | KeyCode::Char('G') => Some(end),
                KeyCode::PageUp => {
                    Some(index.saturating_sub(usize::from(rect.height.saturating_sub(1)).max(1)))
                }
                KeyCode::PageDown => Some(
                    index
                        .saturating_add(usize::from(rect.height.saturating_sub(1)).max(1))
                        .min(end),
                ),
                _ => None,
            };
            if self.workspace_search.active() {
                if let Some(forward) = crate::app::dock_filter::search_step_key(key) {
                    self.locate_shell_search(&rows, forward, false);
                    self.navigation_reveal = true;
                    self.dirty = true;
                    return out;
                }
            }
            if let Some(next) = next {
                self.navigation = Some(next);
                self.selected_hit = rows.get(next).map(dock_row_hit);
                self.selected_workspace_id = rows.get(next).and_then(shell_row_identity);
                self.activation_blocked = false;
                self.navigation_reveal = true;
                self.dirty = true;
                return out;
            }
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                self.navigation = None;
                self.dirty = true;
                out.consumed = false;
                return out;
            }
            if matches!(
                key.code,
                KeyCode::Enter | KeyCode::Char('a') | KeyCode::Left | KeyCode::Right
            ) {
                if self.activation_blocked
                    && matches!(key.code, KeyCode::Enter | KeyCode::Char('a'))
                {
                    return out;
                }
                let Some(target) = rows.get(index.min(end)).map(dock_row_hit) else {
                    return out;
                };
                if matches!(key.code, KeyCode::Enter | KeyCode::Char('a'))
                    && self.selected_hit.as_ref().is_some_and(|hit| hit != &target)
                {
                    return out;
                }
                if matches!(key.code, KeyCode::Left | KeyCode::Right) {
                    let collapsed = key.code == KeyCode::Left;
                    match &target {
                        DockHit::Endpoint(Endpoint::Local) => self.local_collapsed = collapsed,
                        DockHit::Machine(id) => {
                            if collapsed {
                                self.collapsed_machines.insert(id.clone());
                            } else {
                                self.collapsed_machines.remove(id);
                            }
                        }
                        _ => return out,
                    }
                    self.dirty = true;
                    return out;
                }
                let Some(area) = self
                    .hits
                    .iter()
                    .find(|(hit, _)| hit == &target)
                    .map(|(_, area)| *area)
                else {
                    return out;
                };
                let button = if key.code == KeyCode::Char('a') {
                    MouseButton::Right
                } else {
                    MouseButton::Left
                };
                let col = area.x + 5;
                let row = area.y;
                if key.code == KeyCode::Enter {
                    self.navigation = None;
                    out.actions.push(DockAction::SendAction {
                        endpoint: active.clone(),
                        message: ClientMessage::Key(KeyEvent::new(
                            KeyCode::Esc,
                            KeyModifiers::NONE,
                        )),
                    });
                }
                let synthetic = MouseEvent {
                    kind: MouseEventKind::Down(button),
                    column: col,
                    row,
                    modifiers: KeyModifiers::NONE,
                };
                let click_out = self.handle_dock_mouse(synthetic, active, machines);
                out.consumed = click_out.consumed;
                out.actions.extend(click_out.actions);
                return out;
            }
            return out;
        }
        // Let the configured prefix and direct chords reach native input.
        self.workspace_search.commit();
        self.workspace_query.commit();
        self.navigation = None;
        self.focus_seen = false;
        out.consumed = false;
        out
    }

    fn handle_dock_mouse(
        &mut self,
        mouse: MouseEvent,
        active: &Endpoint,
        machines: &HashMap<String, MachineRuntime>,
    ) -> DockInputOutcome {
        let mut out = DockInputOutcome::default();
        let Some(rect) = self.rect else {
            return out;
        };
        if rect.workspace_modal {
            return out;
        }
        let point = (mouse.column, mouse.row).into();
        let dock_area = Rect::new(rect.x, rect.y, rect.width, rect.height);
        if rect
            .overlay
            .is_some_and(|overlay| overlay.contains(mouse.column, mouse.row))
        {
            if matches!(mouse.kind, MouseEventKind::Moved) && self.hover.take().is_some() {
                self.dirty = true;
            }
            return out;
        }
        if matches!(mouse.kind, MouseEventKind::Moved) {
            let hover = self
                .hits
                .iter()
                .find(|(_, rect)| rect.contains(point))
                .map(|(hit, _)| hit.clone());
            if self.hover != hover {
                self.hover = hover;
                self.dirty = true;
            }
        }
        if !dock_area.contains(point) {
            return out;
        }
        if matches!(
            mouse.kind,
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        ) {
            let rows = self.visible_rows(machines, active);
            let max = dock_max_scroll(&rows, self.list_height, rect.show_paths);
            self.scroll = if mouse.kind == MouseEventKind::ScrollUp {
                self.scroll.saturating_sub(3)
            } else {
                self.scroll.saturating_add(3).min(max)
            };
            self.dirty = true;
            out.consumed = true;
            return out;
        }
        if mouse.kind == MouseEventKind::Down(MouseButton::Left)
            && self.clear_rect.is_some_and(|rect| rect.contains(point))
        {
            if self.clear_is_search {
                self.workspace_search.clear_committed();
                self.search_miss = false;
                self.dirty = true;
                out.consumed = true;
                return out;
            }
            self.workspace_query.clear_committed();
            let rows = self.visible_rows(machines, active);
            self.remember_selection(&rows);
            self.dirty = true;
            out.consumed = true;
            return out;
        }
        let hit = self
            .hits
            .iter()
            .find(|(_, hit)| hit.contains(point))
            .cloned();
        if mouse.kind == MouseEventKind::Down(MouseButton::Left)
            && self.claim_pointer_navigation(hit.as_ref().map(|(target, _)| target))
        {
            out.actions.push(DockAction::SendAction {
                endpoint: active.clone(),
                message: ClientMessage::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            });
        }
        if mouse.kind == MouseEventKind::Down(MouseButton::Right) {
            let target = hit
                .as_ref()
                .and_then(|(hit, _)| self.workspace_hit_target(hit, machines));
            if let Some((endpoint, workspace_id)) = target {
                let online = match &endpoint {
                    Endpoint::Local => true,
                    Endpoint::Remote {
                        machine_id,
                        session,
                    } => machines
                        .get(machine_id)
                        .and_then(|machine| machine.endpoint(session))
                        .is_some_and(|runtime| matches!(runtime.state, MachineState::Online)),
                };
                if online {
                    if endpoint == *active {
                        out.actions.push(DockAction::SendAction {
                            endpoint,
                            message: ClientMessage::ShellWorkspaceMenu {
                                workspace_id,
                                col: mouse.column,
                                row: mouse.row,
                            },
                        });
                    } else {
                        out.actions.push(DockAction::QueueWorkspaceMenu {
                            endpoint,
                            workspace_id,
                            col: mouse.column,
                            row: mouse.row,
                        });
                    }
                }
                out.consumed = true;
                return out;
            }
            let machine_id = hit.as_ref().and_then(|(hit, _)| match hit {
                DockHit::AddWorkspace | DockHit::LocalWorkspace(_) => None,
                DockHit::Machine(machine_id)
                | DockHit::RemoteWorkspace(Endpoint::Remote { machine_id, .. }, _)
                | DockHit::Endpoint(Endpoint::Remote { machine_id, .. }) => {
                    Some(machine_id.clone())
                }
                DockHit::Endpoint(Endpoint::Local)
                | DockHit::RemoteWorkspace(Endpoint::Local, _) => None,
            });
            if let Some(machine_id) = machine_id {
                if let Some(machine) = machines.get(&machine_id) {
                    self.machine_popup = Some(MachinePopup::Menu {
                        machine_id,
                        label: machine.profile.label.clone(),
                        anchor: (mouse.column, mouse.row),
                        rect: None,
                        remove_rect: None,
                        selected: 0,
                    });
                    self.dirty = true;
                    out.consumed = true;
                    return out;
                }
            }
        } else if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            if in_heading_gutter(rect.x, mouse.column) {
                match hit.as_ref().map(|(hit, _)| hit) {
                    Some(DockHit::Endpoint(Endpoint::Local)) => {
                        self.local_collapsed = !self.local_collapsed;
                        self.dirty = true;
                        out.consumed = true;
                        return out;
                    }
                    Some(DockHit::Machine(id)) => {
                        if !self.collapsed_machines.remove(id) {
                            self.collapsed_machines.insert(id.clone());
                        }
                        self.dirty = true;
                        out.consumed = true;
                        return out;
                    }
                    _ => {}
                }
            }
            if hit
                .as_ref()
                .is_some_and(|(hit, _)| matches!(hit, DockHit::AddWorkspace))
            {
                out.actions.push(DockAction::SendAction {
                    endpoint: active.clone(),
                    message: ClientMessage::OpenWorkspacePicker,
                });
                out.consumed = true;
                return out;
            }
            if let Some((DockHit::RemoteWorkspace(endpoint, index), _)) = hit.as_ref() {
                let online = match endpoint {
                    Endpoint::Remote {
                        machine_id,
                        session,
                    } => machines
                        .get(machine_id)
                        .and_then(|machine| machine.endpoint(session))
                        .is_some_and(|runtime| matches!(runtime.state, MachineState::Online)),
                    Endpoint::Local => false,
                };
                if online {
                    if let Some((_, workspace_id)) = self.workspace_hit_target(
                        &DockHit::RemoteWorkspace(endpoint.clone(), *index),
                        machines,
                    ) {
                        out.actions.push(DockAction::ClickRemoteWorkspace {
                            endpoint: endpoint.clone(),
                            workspace_id,
                        });
                    }
                }
                out.consumed = true;
                return out;
            }
            if let Some((DockHit::LocalWorkspace(index), _)) = hit.as_ref() {
                if let Some((_, workspace_id)) =
                    self.workspace_hit_target(&DockHit::LocalWorkspace(*index), machines)
                {
                    out.actions
                        .push(DockAction::ClickLocalWorkspace { workspace_id });
                }
                out.consumed = true;
                return out;
            }
            let endpoint = hit.and_then(|(hit, _)| match hit {
                DockHit::AddWorkspace | DockHit::LocalWorkspace(_) => None,
                DockHit::Machine(machine_id) => {
                    machines.get(&machine_id).map(|machine| Endpoint::Remote {
                        machine_id,
                        session: machine.session(),
                    })
                }
                DockHit::Endpoint(endpoint) | DockHit::RemoteWorkspace(endpoint, _) => {
                    Some(endpoint)
                }
            });
            if let Some(endpoint) = endpoint {
                if !same_selection(&endpoint, active) {
                    out.actions.push(DockAction::RequestUserSwitch(endpoint));
                }
                out.consumed = true;
                return out;
            }
        }
        out
    }

    pub(super) fn workspace_hit_target(
        &self,
        hit: &DockHit,
        machines: &HashMap<String, MachineRuntime>,
    ) -> Option<(Endpoint, String)> {
        match hit {
            DockHit::LocalWorkspace(index) => self
                .local_workspaces
                .iter()
                .find(|workspace| workspace.index == *index)
                .map(|workspace| (Endpoint::Local, workspace.id.clone())),
            DockHit::RemoteWorkspace(
                endpoint @ Endpoint::Remote {
                    machine_id,
                    session,
                },
                index,
            ) => machines
                .get(machine_id)?
                .endpoint(session)?
                .workspaces
                .iter()
                .find(|workspace| workspace.index == *index)
                .map(|workspace| (endpoint.clone(), workspace.id.clone())),
            _ => None,
        }
    }

    fn advance_machine_popup(&mut self, actions: &mut Vec<DockAction>) {
        match self.machine_popup.take() {
            Some(MachinePopup::Menu {
                machine_id, label, ..
            }) => {
                self.machine_popup = Some(MachinePopup::Confirm {
                    machine_id,
                    label,
                    rect: None,
                    confirm_rect: None,
                    cancel_rect: None,
                    removing: false,
                    error: None,
                });
                self.dirty = true;
            }
            Some(MachinePopup::Confirm {
                machine_id,
                label,
                rect,
                confirm_rect,
                cancel_rect,
                removing,
                error,
            }) => {
                if removing {
                    self.machine_popup = Some(MachinePopup::Confirm {
                        machine_id,
                        label,
                        rect,
                        confirm_rect,
                        cancel_rect,
                        removing,
                        error,
                    });
                    return;
                }
                let worker_id = machine_id.clone();
                self.machine_popup = Some(MachinePopup::Confirm {
                    machine_id,
                    label,
                    rect,
                    confirm_rect,
                    cancel_rect,
                    removing: true,
                    error: None,
                });
                self.dirty = true;
                actions.push(DockAction::RemoveMachine(worker_id));
            }
            None => {}
        }
    }

    fn machine_popup_removing(&self) -> bool {
        matches!(
            self.machine_popup,
            Some(MachinePopup::Confirm { removing: true, .. })
        )
    }

    fn machine_form_submitting(&self) -> bool {
        self.machine_form
            .as_ref()
            .is_some_and(|form| form.submitting)
    }

    fn machine_form_awaiting_approval(&self) -> bool {
        self.machine_form
            .as_ref()
            .is_some_and(|form| form.install_prompt.is_some())
    }

    fn clear_install_prompt(&mut self) {
        if let Some(form) = self.machine_form.as_mut() {
            form.install_prompt = None;
            form.submitting = false;
            form.error = None;
        }
        self.dirty = true;
    }

    pub(super) fn move_machine_form_cursor(&mut self, delta: i32) {
        if let Some(form) = self.machine_form.as_mut() {
            let max = form
                .fields
                .len()
                .saturating_add(self.saved_ids.len())
                .saturating_sub(1) as i32;
            form.cursor = (form.cursor as i32 + delta).clamp(0, max) as usize;
            form.selected_saved = form
                .cursor
                .checked_sub(form.fields.len())
                .and_then(|index| self.saved_ids.get(index).cloned());
            form.error = None;
            self.dirty = true;
        }
    }

    pub(super) fn move_machine_form_edit_cursor(&mut self, delta: i32, modifiers: KeyModifiers) {
        let Some(form) = self.machine_form.as_mut() else {
            return;
        };
        let Some((field, cursor)) = active_machine_form_field(form) else {
            return;
        };
        let next = if machine_form_line_modifier(modifiers) {
            if delta < 0 {
                0
            } else {
                field.chars().count()
            }
        } else if machine_form_word_modifier(modifiers) {
            if delta < 0 {
                previous_word_boundary(field, cursor)
            } else {
                next_word_boundary(field, cursor)
            }
        } else {
            (cursor as i32 + delta).clamp(0, field.chars().count() as i32) as usize
        };
        form.edit_cursors[form.cursor] = next;
        form.error = None;
        self.dirty = true;
    }

    pub(super) fn move_machine_form_edit_cursor_to_edge(&mut self, end: bool) {
        let Some(form) = self.machine_form.as_mut() else {
            return;
        };
        let Some((field, _)) = active_machine_form_field(form) else {
            return;
        };
        form.edit_cursors[form.cursor] = if end { field.chars().count() } else { 0 };
        form.error = None;
        self.dirty = true;
    }

    pub(super) fn delete_machine_form_text(&mut self, forward: bool, modifiers: KeyModifiers) {
        let Some(form) = self.machine_form.as_mut() else {
            return;
        };
        let field_index = form.cursor;
        let Some(field) = form.fields.get_mut(field_index) else {
            return;
        };
        let cursor = form.edit_cursors[field_index].min(field.chars().count());
        let char_count = field.chars().count();
        let (start, end) = if machine_form_line_modifier(modifiers) {
            if forward {
                (cursor, char_count)
            } else {
                (0, cursor)
            }
        } else if machine_form_word_modifier(modifiers) {
            if forward {
                (cursor, next_word_boundary(field, cursor))
            } else {
                (previous_word_boundary(field, cursor), cursor)
            }
        } else if forward {
            (cursor, cursor.saturating_add(1).min(char_count))
        } else {
            (cursor.saturating_sub(1), cursor)
        };
        if start < end {
            let byte_start = char_byte_index(field, start);
            let byte_end = char_byte_index(field, end);
            field.replace_range(byte_start..byte_end, "");
            form.edit_cursors[field_index] = start;
        }
        form.error = None;
        self.dirty = true;
    }

    pub(super) fn append_machine_form_text(&mut self, text: &str) {
        const LIMITS: [usize; 3] = [64, 255, 64];
        let Some(form) = self.machine_form.as_mut() else {
            return;
        };
        let field_index = form.cursor;
        let Some(field) = form.fields.get_mut(field_index) else {
            return;
        };
        let cursor = form.edit_cursors[field_index].min(field.chars().count());
        let available = LIMITS[field_index].saturating_sub(field.chars().count());
        let inserted = text
            .chars()
            .filter(|character| !character.is_control())
            .take(available)
            .collect::<String>();
        if !inserted.is_empty() {
            let inserted_chars = inserted.chars().count();
            let byte_index = char_byte_index(field, cursor);
            field.insert_str(byte_index, &inserted);
            form.edit_cursors[field_index] = cursor + inserted_chars;
        }
        form.error = None;
        self.dirty = true;
    }

    pub(super) fn activate_machine_form(
        &mut self,
        machines: &HashMap<String, MachineRuntime>,
        approved: bool,
        actions: &mut Vec<DockAction>,
    ) {
        let Some(id) = self
            .machine_form
            .as_ref()
            .and_then(|form| form.selected_saved.clone())
        else {
            self.submit_machine_form(approved, actions);
            return;
        };
        let Some(machine) = machines.get(&id) else {
            self.set_machine_form_error("This saved machine was removed.");
            return;
        };
        if machine.profile.enabled && matches!(machine.runtime.state, MachineState::Online) {
            actions.push(DockAction::OpenPendingEndpoint(Endpoint::Remote {
                machine_id: id,
                session: machine.session(),
            }));
        } else {
            actions.push(DockAction::EnableMachine {
                machine_id: id,
                approved,
            });
        }
        if let Some(form) = self.machine_form.as_mut() {
            form.submitting = true;
            form.error = None;
        }
        self.dirty = true;
    }

    fn submit_machine_form(&mut self, approved: bool, actions: &mut Vec<DockAction>) {
        let Some(form) = self.machine_form.as_mut() else {
            return;
        };
        let label = form.fields[0].trim().to_string();
        let destination = form.fields[1].trim().to_string();
        let session =
            (!form.fields[2].trim().is_empty()).then(|| form.fields[2].trim().to_string());
        if label.is_empty() || destination.is_empty() {
            form.error = Some("Machine name and SSH host are required.".to_string());
            self.dirty = true;
            return;
        }
        form.submitting = true;
        form.install_prompt = None;
        form.error = None;
        self.dirty = true;
        actions.push(DockAction::CreateMachine {
            label,
            destination,
            session,
            approved,
        });
    }

    pub(super) fn locate_shell_search(
        &mut self,
        rows: &[MachineDockRow],
        forward: bool,
        inclusive: bool,
    ) {
        if !self.workspace_search.active() {
            self.search_miss = false;
            return;
        }
        let query = self.workspace_search.fuzzy();
        let cursor = self.navigation.unwrap_or(0);
        let found =
            crate::search::locate_match(
                rows.len(),
                cursor,
                forward,
                inclusive,
                |index| match &rows[index] {
                    MachineDockRow::LocalWorkspace(workspace)
                    | MachineDockRow::RemoteWorkspace(_, workspace) => {
                        shell_workspace_matches(&query, workspace)
                    }
                    _ => false,
                },
            );
        if let Some(index) = found {
            self.navigation = Some(index);
            self.selected_hit = Some(dock_row_hit(&rows[index]));
            self.selected_workspace_id = shell_row_identity(&rows[index]);
            self.activation_blocked = false;
            self.navigation_reveal = true;
            self.search_miss = false;
        } else {
            self.search_miss = true;
        }
    }

    pub(super) fn restore_canceled_shell_search(&mut self, rows: &[MachineDockRow]) {
        self.selected_hit = self.search_origin.clone();
        self.selected_workspace_id = self.search_origin_id.clone();
        self.search_miss = false;
        self.remember_selection(rows);
        if !self.activation_blocked {
            self.navigation_reveal = true;
        }
    }

    pub(super) fn remember_selection(&mut self, rows: &[MachineDockRow]) {
        if rows.is_empty() {
            self.navigation = Some(0);
            self.selected_hit = None;
            return;
        }
        if let Some(hit) = self.selected_hit.clone() {
            if let Some(index) = rows.iter().position(|row| {
                self.selected_workspace_id.as_ref().map_or_else(
                    || dock_row_hit(row) == hit,
                    |id| shell_row_identity(row).as_ref() == Some(id),
                )
            }) {
                self.navigation = Some(index);
                self.selected_hit = Some(dock_row_hit(&rows[index]));
                self.selected_workspace_id = shell_row_identity(&rows[index]);
                self.activation_blocked = false;
                return;
            }
            self.selected_hit = None;
            self.activation_blocked = true;
            self.navigation = Some(self.navigation.unwrap_or(0).min(rows.len() - 1));
            return;
        }
        if let Some(id) = self.selected_workspace_id.clone() {
            if let Some(index) = rows
                .iter()
                .position(|row| shell_row_identity(row).as_ref() == Some(&id))
            {
                self.navigation = Some(index);
                self.selected_hit = Some(dock_row_hit(&rows[index]));
                self.activation_blocked = false;
                return;
            }
            self.activation_blocked = true;
            self.navigation = Some(self.navigation.unwrap_or(0).min(rows.len() - 1));
            return;
        }
        let index = self.navigation.unwrap_or(0).min(rows.len() - 1);
        self.navigation = Some(index);
    }

    pub(super) fn claim_pointer_navigation(&mut self, hover: Option<&DockHit>) -> bool {
        let next_hover = hover.cloned();
        let changed = self.hover != next_hover;
        let release_server_focus = self.navigation.take().is_some();
        if changed {
            self.hover = next_hover;
        }
        if changed || release_server_focus {
            self.dirty = true;
        }
        release_server_focus
    }

    pub(super) fn reveal_workspace(
        &mut self,
        rows: &[MachineDockRow],
        active: &Endpoint,
        height: u16,
        paths: bool,
    ) {
        if let Some(index) = self.navigation {
            if !self.navigation_reveal {
                return;
            }
            self.navigation_reveal = false;
            let index = index.min(rows.len().saturating_sub(1));
            self.navigation = Some(index);
            self.scroll = self.scroll.min(index);
            while self.scroll < index
                && rows[self.scroll..=index]
                    .iter()
                    .map(|row| usize::from(dock_row_height(row, paths)))
                    .sum::<usize>()
                    > usize::from(height)
            {
                self.scroll += 1;
            }
            return;
        }
        let target = |selected: bool| {
            rows.iter().enumerate().find_map(|(index, row)| {
                let (endpoint, ws) = match row {
                    MachineDockRow::LocalWorkspace(ws) => (Endpoint::Local, ws),
                    MachineDockRow::RemoteWorkspace(endpoint, ws) => (endpoint.clone(), ws),
                    _ => return None,
                };
                (same_selection(&endpoint, active)
                    && if selected { ws.selected } else { ws.active })
                .then(|| (index, (endpoint, ws.id.clone(), selected)))
            })
        };
        let Some((index, identity)) = target(true).or_else(|| target(false)) else {
            return;
        };
        if self.revealed_workspace.as_ref() == Some(&identity) {
            return;
        }
        self.revealed_workspace = Some(identity);
        if index < self.scroll {
            self.scroll = index;
        }
        while self.scroll < index
            && rows[self.scroll..=index]
                .iter()
                .map(|row| usize::from(dock_row_height(row, paths)))
                .sum::<usize>()
                > usize::from(height)
        {
            self.scroll += 1;
        }
    }

    pub(super) fn paint<B>(
        &mut self,
        display: &mut HostDisplay<B>,
        machines: &HashMap<String, MachineRuntime>,
        active: &Endpoint,
        now: Instant,
    ) -> Result<()>
    where
        B: Backend<Error = io::Error> + io::Write,
    {
        if self.overlay_open() {
            display.hide_placements()?;
        }
        self.paint_dock_content(display, machines, active, now)?;
        self.paint_owner_session_button(display, active)
    }

    fn paint_dock_content<B>(
        &mut self,
        display: &mut HostDisplay<B>,
        machines: &HashMap<String, MachineRuntime>,
        active: &Endpoint,
        now: Instant,
    ) -> Result<()>
    where
        B: Backend<Error = io::Error> + io::Write,
    {
        let machine_form_open = self.machine_form.is_some();
        if !machine_form_open && self.selector_open {
            return self.paint_selector(display, machines, active);
        }
        if !machine_form_open && self.machine_popup.is_some() {
            return self.paint_machine_popup(display, machines);
        }
        let warning_due = self.warning_due(now);
        if machines.is_empty() {
            self.hits.clear();
            self.dirty = false;
            return if machine_form_open {
                self.paint_machine_form(display, machines)
            } else {
                Ok(())
            };
        }
        let Some(rect) = self.rect else {
            self.dirty = false;
            return if machine_form_open {
                self.paint_machine_form(display, machines)
            } else {
                Ok(())
            };
        };
        let style = self.owner_style.unwrap_or(rect);
        let paint_base = self.owner_base.as_ref().unwrap_or(&self.base).clone();
        let content_width = rect.width.saturating_sub(1);
        let geometry = Rect::new(rect.x, rect.y, content_width, rect.height);
        let mut cells = Vec::with_capacity(usize::from(content_width) * usize::from(rect.height));
        for y in rect.y..rect.y.saturating_add(rect.height) {
            for x in rect.x..rect.x.saturating_add(content_width) {
                let mut cell = paint_base.clone();
                cell.set_symbol(" ");
                cells.push((x, y, cell));
            }
        }
        self.hits.clear();
        write_endpoint_text(
            &mut cells,
            geometry,
            0,
            2,
            self.heading,
            StyleSpec {
                fg: protocol::unpack(style.secondary_fg),
                bg: None,
                bold: true,
            },
        );
        if rect.width >= 8 {
            let add = Rect::new(rect.x + rect.width.saturating_sub(4), rect.y, 3, 1);
            write_endpoint_text(
                &mut cells,
                geometry,
                0,
                rect.width.saturating_sub(4),
                " + ",
                StyleSpec {
                    fg: protocol::unpack(style.active_fg),
                    bg: Some(protocol::unpack(style.active_bg)),
                    bold: true,
                },
            );
            self.hits.push((DockHit::AddWorkspace, add));
        }
        let search_line = self.workspace_search.editing()
            || (self.workspace_search.active() && !self.workspace_query.editing());
        let filter_line =
            !search_line && (self.workspace_query.editing() || self.workspace_query.active());
        let show_query = rect.height > crate::ui::DOCK_HEADER_ROWS && (search_line || filter_line);
        self.clear_rect = None;
        self.clear_is_search = search_line;
        if show_query {
            let status = if search_line && self.search_miss {
                format!(" {}", self.no_matches_label)
            } else {
                String::new()
            };
            let label = if search_line {
                crate::search::query_label("/", self.workspace_search.text(), &status)
            } else {
                crate::search::query_label("\\", self.workspace_query.text(), "")
            };
            write_endpoint_text(
                &mut cells,
                geometry,
                crate::ui::DOCK_HEADER_ROWS,
                2,
                &label,
                StyleSpec {
                    fg: protocol::unpack(style.active_fg),
                    bg: None,
                    bold: false,
                },
            );
            let clear_width = (crate::ui::display_width(self.clear_label) as u16).saturating_add(2);
            if rect.width >= clear_width.saturating_add(4) {
                let clear = Rect::new(
                    rect.x + rect.width.saturating_sub(clear_width.saturating_add(2)),
                    rect.y + crate::ui::DOCK_HEADER_ROWS,
                    clear_width,
                    1,
                );
                write_endpoint_text(
                    &mut cells,
                    geometry,
                    crate::ui::DOCK_HEADER_ROWS,
                    rect.width.saturating_sub(clear_width.saturating_add(2)),
                    self.clear_label,
                    StyleSpec {
                        fg: protocol::unpack(style.active_fg),
                        bg: Some(protocol::unpack(style.active_bg)),
                        bold: false,
                    },
                );
                self.clear_rect = Some(clear);
            }
        }
        let used = crate::ui::DOCK_HEADER_ROWS + u16::from(show_query);
        let warning = match &self.warning {
            Some(warning) if warning_due && rect.height >= used + 2 * WARNING_ROWS as u16 => {
                warning_lines(warning, content_width.saturating_sub(3))
            }
            _ => Vec::new(),
        };
        let list_bottom = rect.height - warning.len() as u16;
        for (row, line) in (list_bottom..).zip(&warning) {
            write_endpoint_text(
                &mut cells,
                geometry,
                row,
                2,
                line,
                StyleSpec {
                    fg: protocol::unpack(style.chrome.error),
                    bg: None,
                    bold: false,
                },
            );
        }
        let list_height = list_bottom.saturating_sub(used);
        self.list_height = list_height;
        let rows = self.visible_rows(machines, active);
        if self.navigation.is_some() {
            self.remember_selection(&rows);
        }
        self.reveal_workspace(&rows, active, list_height, rect.show_paths);
        self.scroll = self
            .scroll
            .min(dock_max_scroll(&rows, list_height, rect.show_paths));
        let mut next_row = crate::ui::DOCK_HEADER_ROWS + u16::from(show_query);
        let total_rows = rows.len();
        let mut visible_rows = 0;
        for (row_index, projected) in rows.into_iter().enumerate().skip(self.scroll) {
            let stride = dock_row_height(&projected, rect.show_paths);
            let row = next_row;
            if row + stride > list_bottom {
                break;
            }
            next_row += stride;
            visible_rows += 1;
            let workspace = match &projected {
                MachineDockRow::LocalWorkspace(ws) => {
                    Some((Endpoint::Local, ws, DockHit::LocalWorkspace(ws.index), true))
                }
                MachineDockRow::RemoteWorkspace(endpoint, ws) => {
                    let online = match endpoint {
                        Endpoint::Remote {
                            machine_id,
                            session,
                        } => machines
                            .get(machine_id)
                            .and_then(|machine| machine.endpoint(session))
                            .is_some_and(|runtime| matches!(runtime.state, MachineState::Online)),
                        Endpoint::Local => false,
                    };
                    Some((
                        endpoint.clone(),
                        ws,
                        DockHit::RemoteWorkspace(endpoint.clone(), ws.index),
                        online,
                    ))
                }
                _ => None,
            };
            if let Some((endpoint, ws, hit, online)) = workspace {
                let area = Rect::new(rect.x, rect.y + row, rect.width, stride);
                self.workspace_buffer.resize(area);
                for cell in &mut self.workspace_buffer.content {
                    *cell = paint_base.clone();
                    cell.set_symbol(" ");
                }
                let selected_endpoint = same_selection(&endpoint, active) && online;
                crate::ui::workspace_row::draw(
                    &mut self.workspace_buffer,
                    area,
                    crate::ui::workspace_row::WorkspaceRow {
                        name: &ws.name,
                        branch: ws.branch.as_deref(),
                        path: &ws.cwd,
                        dot: &ws.dot,
                        dot_color: protocol::unpack(if online {
                            ws.dot_color
                        } else {
                            style.secondary_fg
                        }),
                        nested: ws.nested,
                        active: selected_endpoint && ws.active,
                        selected: self
                            .navigation
                            .map_or(selected_endpoint && ws.selected, |index| index == row_index),
                        hovered: self.hover.as_ref() == Some(&hit),
                    },
                    crate::ui::workspace_row::Palette {
                        accent: protocol::unpack(style.active_fg),
                        normal: protocol::unpack(if online {
                            style.normal_fg
                        } else {
                            style.secondary_fg
                        }),
                        muted: protocol::unpack(style.secondary_fg),
                        path: protocol::unpack(style.active_secondary_fg),
                        branch: protocol::unpack(style.branch_fg),
                        active_bg: protocol::unpack(style.active_bg),
                        selected_bg: protocol::unpack(style.chrome.rule),
                    },
                );
                for y in area.y..area.bottom() {
                    for x in area.x..area.right().saturating_sub(1) {
                        let index = usize::from(y - rect.y) * usize::from(content_width)
                            + usize::from(x - rect.x);
                        cells[index].2.clone_from(&self.workspace_buffer[(x, y)]);
                    }
                }
                self.hits
                    .push((hit, Rect::new(area.x, area.y, content_width, stride)));
                continue;
            }
            let (hit, label, secondary_text, symbol, tone, selected, bold) = match projected {
                MachineDockRow::LocalHeading => (
                    DockHit::Endpoint(Endpoint::Local),
                    "Local".to_string(),
                    None,
                    if self.local_collapsed { "▸" } else { "▾" },
                    protocol::unpack(style.normal_fg),
                    false,
                    true,
                ),
                MachineDockRow::RemoteWorkspace(_, _) | MachineDockRow::LocalWorkspace(_) => {
                    unreachable!("workspace rows use the shared native renderer")
                }
                MachineDockRow::Machine(machine_id) => {
                    let machine = &machines[&machine_id];
                    let machine_active = matches!(active, Endpoint::Remote { machine_id: active_id, .. } if active_id == &machine_id);
                    let selected = machine_header_active(
                        machine_active,
                        self.collapsed_machines.contains(&machine_id),
                    );
                    (
                        DockHit::Machine(machine_id.clone()),
                        machine.profile.label.clone(),
                        Some(machine.profile.destination.clone()),
                        if self.collapsed_machines.contains(&machine_id) {
                            "▸"
                        } else {
                            "▾"
                        },
                        protocol::unpack(if selected {
                            style.active_fg
                        } else {
                            style.normal_fg
                        }),
                        selected,
                        selected,
                    )
                }
            };
            let hovered = self.hover.as_ref() == Some(&hit)
                || (!self.activation_blocked && self.navigation == Some(row_index));
            if selected || hovered {
                let bg = protocol::unpack(if selected {
                    style.active_bg
                } else {
                    style.chrome.surface
                });
                for (_, y, cell) in cells
                    .iter_mut()
                    .filter(|(_, y, _)| *y >= rect.y + row && *y < rect.y + row + stride)
                {
                    let _ = y;
                    cell.set_bg(bg);
                }
            }
            write_endpoint_text(
                &mut cells,
                geometry,
                row,
                ENDPOINT_HEADING_INDENT,
                symbol,
                StyleSpec {
                    fg: tone,
                    bg: selected.then(|| protocol::unpack(style.active_bg)),
                    bold: false,
                },
            );
            let primary = StyleSpec {
                fg: protocol::unpack(if selected {
                    style.active_fg
                } else {
                    style.normal_fg
                }),
                bg: selected.then(|| protocol::unpack(style.active_bg)),
                bold,
            };
            write_endpoint_text(
                &mut cells,
                geometry,
                row,
                ENDPOINT_HEADING_INDENT + 2,
                &label,
                primary,
            );
            if rect.show_paths {
                let secondary_style = StyleSpec {
                    fg: protocol::unpack(if selected {
                        style.active_secondary_fg
                    } else {
                        style.secondary_fg
                    }),
                    bg: selected.then(|| protocol::unpack(style.active_bg)),
                    bold: false,
                };
                if let Some(value) = secondary_text.as_deref() {
                    write_endpoint_text(
                        &mut cells,
                        geometry,
                        row + 1,
                        ENDPOINT_HEADING_INDENT + 2,
                        value,
                        secondary_style,
                    );
                }
            }
            self.hits
                .push((hit, Rect::new(rect.x, rect.y + row, content_width, stride)));
        }

        if rect.width >= 3 && list_height > 0 {
            let track = Rect::new(rect.x + rect.width - 2, rect.y + 1, 1, list_height);
            self.workspace_buffer.resize(track);
            for cell in &mut self.workspace_buffer.content {
                *cell = paint_base.clone();
                cell.set_symbol(" ");
            }
            crate::ui::workspace_row::scrollbar(
                &mut self.workspace_buffer,
                track,
                total_rows,
                visible_rows,
                self.scroll,
                protocol::unpack(style.normal_fg),
                protocol::unpack(style.chrome.rule),
            );
            for y in track.y..track.bottom() {
                let index = usize::from(y - rect.y) * usize::from(content_width)
                    + usize::from(track.x - rect.x);
                cells[index]
                    .2
                    .clone_from(&self.workspace_buffer[(track.x, y)]);
            }
        }
        if let Some(overlay) = rect.overlay {
            if rect.overlay_dims_background {
                let dim_fg = protocol::unpack(style.chrome.divider);
                let dim_bg = protocol::unpack(style.chrome.accent_text);
                for (_, _, cell) in &mut cells {
                    cell.set_fg(dim_fg);
                    cell.set_bg(dim_bg);
                }
            }
            cells.retain(|(x, y, _)| !overlay.contains(*x, *y));
        }
        let cursor = display.last_cursor();
        let cursor_visible = display.cursor_visible();
        display.paint_cells(&cells, cursor, cursor_visible, false)?;
        if machine_form_open {
            self.paint_machine_form(display, machines)
        } else {
            self.dirty = false;
            Ok(())
        }
    }

    fn paint_owner_session_button<B>(
        &self,
        display: &mut HostDisplay<B>,
        active: &Endpoint,
    ) -> Result<()>
    where
        B: Backend<Error = io::Error> + io::Write,
    {
        if matches!(active, Endpoint::Local) {
            return Ok(());
        }
        let Some((slot, button, label)) = self.owner_session_projection() else {
            return Ok(());
        };
        let (width, height) = display.size()?;
        if slot.width == 0
            || slot.height == 0
            || slot.right() > width
            || slot.bottom() > height
            || !slot.contains((button.x, button.y).into())
            || button.right() > slot.right()
            || button.bottom() > slot.bottom()
        {
            return Ok(());
        }
        let Some(style) = self.owner_style else {
            return Ok(());
        };
        let owner_background = self.owner_base.as_ref().unwrap_or(&self.base).bg;
        let mut cells = Vec::with_capacity(usize::from(slot.width) * usize::from(slot.height));
        for y in slot.y..slot.bottom() {
            for x in slot.x..slot.right() {
                let mut cell = self.owner_base.as_ref().unwrap_or(&self.base).clone();
                cell.set_symbol(" ");
                cell.set_fg(protocol::unpack(style.chrome.text));
                cell.modifier = Modifier::empty();
                cells.push((x, y, cell));
            }
        }
        write_endpoint_text(
            &mut cells,
            button,
            0,
            0,
            &label,
            StyleSpec {
                fg: protocol::unpack(if self.owner_session_hovered {
                    style.chrome.accent_text
                } else {
                    style.chrome.text
                }),
                bg: Some(if self.owner_session_hovered {
                    protocol::unpack(style.chrome.accent)
                } else {
                    owner_background
                }),
                bold: true,
            },
        );
        let cursor = display.last_cursor();
        let cursor_visible = display.cursor_visible();
        display.paint_cells(&cells, cursor, cursor_visible, false)
    }

    fn paint_machine_popup<B>(
        &mut self,
        display: &mut HostDisplay<B>,
        machines: &HashMap<String, MachineRuntime>,
    ) -> Result<()>
    where
        B: Backend<Error = io::Error> + io::Write,
    {
        let (term_width, term_height) = display.size()?;
        let theme = self.form_theme;
        let surface = protocol::unpack(theme.surface);
        let border = protocol::unpack(theme.border);
        let text = protocol::unpack(theme.text);
        let subtext = protocol::unpack(theme.subtext1);
        let accent = protocol::unpack(theme.accent);
        let error_color = protocol::unpack(theme.error);

        let (rect, menu) = match self.machine_popup.as_ref() {
            Some(MachinePopup::Menu { anchor, .. }) => {
                let width = display_columns(self.delete_label).saturating_add(4).max(14);
                let x = anchor.0.min(term_width.saturating_sub(width));
                let y = anchor.1.min(term_height.saturating_sub(4));
                (
                    Rect::new(x, y, width.min(term_width), 4.min(term_height)),
                    true,
                )
            }
            Some(MachinePopup::Confirm { label, .. }) => {
                let prompt = format!("{} {}?", self.delete_label, label);
                let width = display_columns(&prompt)
                    .saturating_add(4)
                    .clamp(30, 60)
                    .min(term_width);
                let height = 6.min(term_height);
                (
                    Rect::new(
                        term_width.saturating_sub(width) / 2,
                        term_height.saturating_sub(height) / 2,
                        width,
                        height,
                    ),
                    false,
                )
            }
            None => return Ok(()),
        };
        let mut cells = Vec::with_capacity(usize::from(rect.width) * usize::from(rect.height));
        for y in rect.y..rect.bottom() {
            for x in rect.x..rect.right() {
                let mut cell = self.base.clone();
                cell.set_symbol(" ");
                cell.set_fg(text);
                cell.set_bg(surface);
                cell.modifier = Modifier::empty();
                cells.push((x, y, cell));
            }
        }
        draw_popup_border(&mut cells, rect, border);

        if menu {
            let (connection_label, selected) = match self.machine_popup.as_ref() {
                Some(MachinePopup::Menu {
                    machine_id,
                    selected,
                    ..
                }) => (
                    if machines
                        .get(machine_id)
                        .is_some_and(|machine| machine_can_disconnect(&machine.runtime.state))
                    {
                        "Disconnect"
                    } else {
                        "Connect"
                    },
                    *selected,
                ),
                _ => unreachable!(),
            };
            write_endpoint_text(
                &mut cells,
                rect,
                1,
                2,
                connection_label,
                StyleSpec {
                    fg: if selected == 0 { accent } else { text },
                    bg: None,
                    bold: selected == 0,
                },
            );
            write_endpoint_text(
                &mut cells,
                rect,
                2,
                2,
                self.delete_label,
                StyleSpec {
                    fg: error_color,
                    bg: None,
                    bold: selected == 1,
                },
            );
            if let Some(MachinePopup::Menu {
                rect: popup_rect,
                remove_rect,
                ..
            }) = self.machine_popup.as_mut()
            {
                *popup_rect = Some(rect);
                *remove_rect = Some(Rect::new(
                    rect.x + 1,
                    rect.y + 2,
                    rect.width.saturating_sub(2),
                    1,
                ));
            }
        } else {
            let (label, removing, message) = match self.machine_popup.as_ref() {
                Some(MachinePopup::Confirm {
                    label,
                    removing,
                    error,
                    ..
                }) => (label.clone(), *removing, error.clone()),
                _ => unreachable!(),
            };
            let prompt = format!("{} {}?", self.delete_label, label);
            write_endpoint_text(
                &mut cells,
                rect,
                1,
                2,
                &prompt,
                StyleSpec {
                    fg: text,
                    bg: None,
                    bold: true,
                },
            );
            for column in 1..rect.width.saturating_sub(1) {
                set_form_symbol(
                    &mut cells,
                    rect,
                    column,
                    3,
                    "─",
                    protocol::unpack(theme.rule),
                    false,
                );
            }
            let has_error = message.is_some();
            let footer = if removing {
                self.working_label.to_string()
            } else if let Some(message) = message {
                truncate_form_tail(&message, usize::from(rect.width.saturating_sub(4)))
            } else {
                format!("⏎ {} · esc {}", self.delete_label, self.cancel_label)
            };
            write_endpoint_text(
                &mut cells,
                rect,
                4,
                2,
                &footer,
                StyleSpec {
                    fg: if has_error {
                        error_color
                    } else if removing {
                        accent
                    } else {
                        subtext
                    },
                    bg: None,
                    bold: removing,
                },
            );
            if let Some(MachinePopup::Confirm {
                rect: popup_rect,
                confirm_rect,
                cancel_rect,
                ..
            }) = self.machine_popup.as_mut()
            {
                *popup_rect = Some(rect);
                *confirm_rect = (!removing).then_some(Rect::new(
                    rect.x + 1,
                    rect.y + 4,
                    display_columns(self.delete_label).saturating_add(3),
                    1,
                ));
                *cancel_rect = (!removing).then_some(Rect::new(
                    rect.x + display_columns(self.delete_label).saturating_add(7),
                    rect.y + 4,
                    display_columns(self.cancel_label).saturating_add(4),
                    1,
                ));
            }
        }
        let cursor = display.last_cursor();
        display.paint_cells(&cells, cursor, false, false)?;
        self.dirty = false;
        Ok(())
    }

    fn paint_machine_form<B>(
        &mut self,
        display: &mut HostDisplay<B>,
        machines: &HashMap<String, MachineRuntime>,
    ) -> Result<()>
    where
        B: Backend<Error = io::Error> + io::Write,
    {
        let (term_width, term_height) = display.size()?;
        let mobile = term_width <= crate::app::MOBILE_WIDTH;
        let area = Rect::new(0, 0, term_width, term_height);
        let rect = self
            .machine_form_rect
            .filter(|rect| {
                rect.width >= 2
                    && rect.height >= 2
                    && rect.right() <= area.right()
                    && rect.bottom() <= area.bottom()
            })
            .unwrap_or_else(|| crate::ui::workspace_picker_modal_rect(area, mobile));
        self.machine_form_rect = Some(rect);
        self.machine_form_hits.clear();
        let theme = self.form_theme;
        let surface = protocol::unpack(theme.surface);
        let border = protocol::unpack(theme.border);
        let text = protocol::unpack(theme.text);
        let subtext0 = protocol::unpack(theme.subtext0);
        let subtext1 = protocol::unpack(theme.subtext1);
        let accent = protocol::unpack(theme.accent);
        let accent_text = protocol::unpack(theme.accent_text);
        let divider = protocol::unpack(theme.divider);
        let rule = protocol::unpack(theme.rule);
        let error = protocol::unpack(theme.error);
        let mut cells = Vec::with_capacity(usize::from(rect.width) * usize::from(rect.height));
        for y in rect.y..rect.bottom() {
            for x in rect.x..rect.right() {
                let mut cell = self.base.clone();
                cell.set_symbol(" ");
                cell.set_fg(text);
                cell.set_bg(surface);
                cell.modifier = Modifier::empty();
                cells.push((x, y, cell));
            }
        }
        draw_popup_border(&mut cells, rect, border);

        let workspace = format!(" {} ", self.workspace_label);
        let remote = format!(" {} ", self.remote_machine_label);
        write_endpoint_text(
            &mut cells,
            rect,
            1,
            1,
            &workspace,
            StyleSpec {
                fg: subtext0,
                bg: None,
                bold: false,
            },
        );
        let remote_x = 2u16.saturating_add(display_columns(&workspace));
        write_endpoint_text(
            &mut cells,
            rect,
            1,
            remote_x,
            &remote,
            StyleSpec {
                fg: accent_text,
                bg: Some(accent),
                bold: true,
            },
        );
        self.machine_form_hits.push((
            MachineFormHit::OpenWorkspaceTab,
            Rect::new(rect.x + 1, rect.y + 1, display_columns(&workspace), 1),
        ));
        self.machine_form_hits.push((
            MachineFormHit::RemoteMachineTab,
            Rect::new(rect.x + remote_x, rect.y + 1, display_columns(&remote), 1),
        ));
        if rect.height > 3 {
            for column in 1..rect.width.saturating_sub(1) {
                set_form_symbol(&mut cells, rect, column, 3, "─", rule, false);
            }
        }

        let mut saved: Vec<_> = machines.values().collect();
        saved.sort_unstable_by(|a, b| {
            a.profile
                .label
                .cmp(&b.profile.label)
                .then_with(|| a.profile.id.cmp(&b.profile.id))
        });
        self.saved_ids = if rect.height >= 19 {
            saved
                .iter()
                .map(|machine| machine.profile.id.clone())
                .collect()
        } else {
            Vec::new()
        };
        if let Some(form) = self.machine_form.as_mut() {
            if let Some(id) = &form.selected_saved {
                if let Some(index) = self.saved_ids.iter().position(|saved| saved == id) {
                    form.cursor = form.fields.len() + index;
                } else {
                    form.cursor = form.fields.len().saturating_sub(1);
                    form.selected_saved = None;
                }
            }
        }
        let Some(form) = self.machine_form.as_ref() else {
            return Ok(());
        };
        let labels = [
            format!("{}:", self.machine_name_label),
            format!("{}:", self.ssh_destination_label),
            format!("{}:", self.session_name_label),
        ];
        let mut input_cursor = None;
        let label_width = labels
            .iter()
            .map(|label| display_columns(label))
            .max()
            .unwrap_or(0);
        for (field, (label, value)) in labels.iter().zip(form.fields.iter()).enumerate() {
            let row = 4 + field as u16 * 2;
            let label_x = machine_form_label_x(label, label_width);
            write_endpoint_text(
                &mut cells,
                rect,
                row,
                label_x,
                label,
                StyleSpec {
                    fg: subtext0,
                    bg: None,
                    bold: false,
                },
            );
            let value_x = 4u16.saturating_add(label_width);
            let value_width = rect.width.saturating_sub(value_x + 2);
            let active = field == form.cursor;
            let (shown, caret_offset) = if active {
                machine_form_value_window(
                    value,
                    form.edit_cursors[field],
                    usize::from(value_width.saturating_sub(1)),
                )
            } else {
                let shown = truncate_form_tail(value, usize::from(value_width.saturating_sub(1)));
                let width = display_columns(&shown);
                (shown, width)
            };
            write_endpoint_text(
                &mut cells,
                rect,
                row,
                value_x,
                &shown,
                StyleSpec {
                    fg: if active { accent } else { text },
                    bg: None,
                    bold: active,
                },
            );
            if active && !form.submitting {
                let caret_x = value_x
                    .saturating_add(caret_offset)
                    .min(rect.width.saturating_sub(2));
                input_cursor = Some((rect.x + caret_x, rect.y + row));
            }
            self.machine_form_hits.push((
                MachineFormHit::Field(field),
                Rect::new(rect.x + 1, rect.y + row, rect.width.saturating_sub(2), 1),
            ));
        }

        if let Some(reason) = form.install_prompt.as_deref() {
            let message = truncate_form_tail(reason, usize::from(rect.width.saturating_sub(5)));
            write_endpoint_text(
                &mut cells,
                rect,
                10,
                2,
                &message,
                StyleSpec {
                    fg: error,
                    bg: None,
                    bold: false,
                },
            );
            let question = format!("{}?", self.install_label);
            let question = truncate_form_tail(&question, usize::from(rect.width.saturating_sub(5)));
            write_endpoint_text(
                &mut cells,
                rect,
                11,
                2,
                &question,
                StyleSpec {
                    fg: accent,
                    bg: None,
                    bold: true,
                },
            );
        }
        let footer_row = rect.height.saturating_sub(2);
        let divider_row = footer_row.saturating_sub(1);
        if form.install_prompt.is_none() && !self.saved_ids.is_empty() {
            write_endpoint_text(
                &mut cells,
                rect,
                10,
                2,
                self.saved_labels.0,
                StyleSpec {
                    fg: subtext0,
                    bg: None,
                    bold: true,
                },
            );
            let capacity = usize::from(divider_row.saturating_sub(12) / 2);
            let selected = form
                .selected_saved
                .as_ref()
                .and_then(|id| self.saved_ids.iter().position(|saved| saved == id));
            let start =
                selected.map_or(0, |index| index.saturating_add(1).saturating_sub(capacity));
            for (index, machine) in saved.iter().enumerate().skip(start).take(capacity) {
                let y = 12 + ((index - start) * 2) as u16;
                let selected = form.selected_saved.as_deref() == Some(machine.profile.id.as_str());
                let status = machine.runtime.status();
                let status_x = rect.width.saturating_sub(display_columns(status) + 2);
                let label = truncate_form_tail(
                    &machine.profile.label,
                    usize::from(status_x.saturating_sub(4)),
                );
                let style = StyleSpec {
                    fg: if selected { accent } else { text },
                    bg: None,
                    bold: selected,
                };
                write_endpoint_text(&mut cells, rect, y, 2, &label, style);
                write_endpoint_text(
                    &mut cells,
                    rect,
                    y,
                    status_x,
                    status,
                    StyleSpec {
                        fg: subtext0,
                        bg: None,
                        bold: false,
                    },
                );
                let host = truncate_form_tail(
                    &machine.profile.destination,
                    usize::from(rect.width.saturating_sub(6)),
                );
                write_endpoint_text(
                    &mut cells,
                    rect,
                    y + 1,
                    4,
                    &host,
                    StyleSpec {
                        fg: subtext0,
                        bg: None,
                        bold: false,
                    },
                );
                self.machine_form_hits.push((
                    MachineFormHit::Saved(index),
                    Rect::new(rect.x + 1, rect.y + y, rect.width.saturating_sub(2), 2),
                ));
            }
        }
        if divider_row > 3 {
            for column in 1..rect.width.saturating_sub(1) {
                set_form_symbol(&mut cells, rect, column, divider_row, "─", rule, false);
            }
        }
        if form.install_prompt.is_some() {
            let mut x = 1u16;
            let approve = format!("y {}", self.install_action_label);
            write_endpoint_text(
                &mut cells,
                rect,
                footer_row,
                x,
                &approve,
                StyleSpec {
                    fg: accent,
                    bg: None,
                    bold: true,
                },
            );
            self.machine_form_hits.push((
                MachineFormHit::ApproveInstall,
                Rect::new(
                    rect.x + x,
                    rect.y + footer_row,
                    display_columns(&approve),
                    1,
                ),
            ));
            x = x.saturating_add(display_columns(&approve));
            let separator = " · ";
            write_endpoint_text(
                &mut cells,
                rect,
                footer_row,
                x,
                separator,
                StyleSpec {
                    fg: divider,
                    bg: None,
                    bold: false,
                },
            );
            x = x.saturating_add(display_columns(separator));
            let decline = format!("n/↵/esc {}", self.cancel_label);
            write_endpoint_text(
                &mut cells,
                rect,
                footer_row,
                x,
                &decline,
                StyleSpec {
                    fg: subtext1,
                    bg: None,
                    bold: false,
                },
            );
            self.machine_form_hits.push((
                MachineFormHit::DeclineInstall,
                Rect::new(
                    rect.x + x,
                    rect.y + footer_row,
                    display_columns(&decline),
                    1,
                ),
            ));
        } else if form.submitting {
            write_endpoint_text(
                &mut cells,
                rect,
                footer_row,
                1,
                self.working_label,
                StyleSpec {
                    fg: accent,
                    bg: None,
                    bold: true,
                },
            );
        } else if let Some(message) = form.error.as_deref() {
            let message = truncate_form_tail(message, usize::from(rect.width.saturating_sub(3)));
            write_endpoint_text(
                &mut cells,
                rect,
                footer_row,
                1,
                &message,
                StyleSpec {
                    fg: error,
                    bg: None,
                    bold: false,
                },
            );
        } else {
            let mut x = 1u16;
            let submit_key = "⏎";
            write_endpoint_text(
                &mut cells,
                rect,
                footer_row,
                x,
                submit_key,
                StyleSpec {
                    fg: accent,
                    bg: None,
                    bold: true,
                },
            );
            x = x.saturating_add(display_columns(submit_key));
            let action = form
                .selected_saved
                .as_ref()
                .and_then(|id| machines.get(id))
                .map_or(self.create_label, |machine| {
                    if machine.profile.enabled {
                        self.saved_labels.1
                    } else {
                        self.saved_labels.2
                    }
                });
            let submit_label = format!(" {}", action);
            write_endpoint_text(
                &mut cells,
                rect,
                footer_row,
                x,
                &submit_label,
                StyleSpec {
                    fg: subtext1,
                    bg: None,
                    bold: false,
                },
            );
            let submit_width =
                display_columns(submit_key).saturating_add(display_columns(&submit_label));
            self.machine_form_hits.push((
                MachineFormHit::Submit,
                Rect::new(rect.x + 1, rect.y + footer_row, submit_width, 1),
            ));
            x = x.saturating_add(display_columns(&submit_label));
            let separator = " · ";
            write_endpoint_text(
                &mut cells,
                rect,
                footer_row,
                x,
                separator,
                StyleSpec {
                    fg: divider,
                    bg: None,
                    bold: false,
                },
            );
            x = x.saturating_add(display_columns(separator));
            let cancel_key = "esc";
            write_endpoint_text(
                &mut cells,
                rect,
                footer_row,
                x,
                cancel_key,
                StyleSpec {
                    fg: accent,
                    bg: None,
                    bold: true,
                },
            );
            let cancel_x = x;
            x = x.saturating_add(display_columns(cancel_key));
            let cancel_label = format!(" {}", self.cancel_label);
            write_endpoint_text(
                &mut cells,
                rect,
                footer_row,
                x,
                &cancel_label,
                StyleSpec {
                    fg: subtext1,
                    bg: None,
                    bold: false,
                },
            );
            self.machine_form_hits.push((
                MachineFormHit::Cancel,
                Rect::new(
                    rect.x + cancel_x,
                    rect.y + footer_row,
                    display_columns(cancel_key).saturating_add(display_columns(&cancel_label)),
                    1,
                ),
            ));
        }
        self.machine_form_hits.push((MachineFormHit::Modal, rect));
        let cursor = input_cursor.or_else(|| display.last_cursor());
        display.paint_cells(&cells, cursor, input_cursor.is_some(), false)?;
        self.dirty = false;
        Ok(())
    }

    fn paint_selector<B>(
        &mut self,
        display: &mut HostDisplay<B>,
        machines: &HashMap<String, MachineRuntime>,
        active: &Endpoint,
    ) -> Result<()>
    where
        B: Backend<Error = io::Error> + io::Write,
    {
        let (term_width, term_height) = display.size()?;
        let mobile = term_width <= crate::app::MOBILE_WIDTH;
        let endpoints = selector_endpoints(machines);
        self.selector_cursor = self.selector_cursor.min(endpoints.len().saturating_sub(1));
        let row_height = if mobile { 2 } else { 1 };
        let content_height = (endpoints.len() as u16)
            .saturating_mul(row_height)
            .saturating_add(3);
        let width = if mobile {
            term_width
        } else {
            term_width.clamp(20, 52)
        };
        let height = term_height.min(content_height.max(5));
        let rect = if mobile {
            Rect::new(0, 0, width, height)
        } else {
            Rect::new(
                term_width.saturating_sub(width) / 2,
                term_height.saturating_sub(height) / 2,
                width,
                height,
            )
        };
        self.selector_rect = Some(rect);
        self.hits.clear();
        let mut cells = Vec::with_capacity(usize::from(rect.width) * usize::from(rect.height));
        for y in rect.y..rect.bottom() {
            for x in rect.x..rect.right() {
                let mut cell = self.base.clone();
                cell.set_symbol(" ");
                cells.push((x, y, cell));
            }
        }
        let selector_status = if self.warning.is_some() {
            "attention".to_string()
        } else {
            format!("esc {}", self.close_label)
        };
        write_row(
            &mut cells,
            rect,
            0,
            &self.heading.to_uppercase(),
            &selector_status,
            &self.base,
            Color::Reset,
        );
        let visible_endpoints = usize::from(rect.height.saturating_sub(2) / row_height).max(1);
        let first_endpoint = self
            .selector_cursor
            .saturating_add(1)
            .saturating_sub(visible_endpoints);
        for (visible_index, (index, endpoint)) in endpoints
            .iter()
            .enumerate()
            .skip(first_endpoint)
            .take(visible_endpoints)
            .enumerate()
        {
            let row = 2 + visible_index as u16 * row_height;
            let (label, status, tone) = match endpoint {
                Endpoint::Local => (
                    "Local".to_string(),
                    "online",
                    if matches!(active, Endpoint::Local) {
                        Color::LightGreen
                    } else {
                        Color::Reset
                    },
                ),
                Endpoint::Remote {
                    machine_id,
                    session,
                } => {
                    let machine = &machines[machine_id];
                    let runtime = machine.endpoint(session);
                    let state = runtime
                        .map(|runtime| &runtime.state)
                        .unwrap_or(&MachineState::Disabled);
                    let tone = match state {
                        MachineState::Online => Color::LightGreen,
                        MachineState::Connecting { .. } | MachineState::Reconnecting { .. } => {
                            Color::Yellow
                        }
                        MachineState::Attention(_) => Color::LightRed,
                        MachineState::Disabled => Color::DarkGray,
                    };
                    (
                        if mobile {
                            machine.profile.label.clone()
                        } else {
                            format!("{} / {session}", machine.profile.label)
                        },
                        runtime.map_or("disabled", SessionRuntime::status),
                        tone,
                    )
                }
            };
            let selected = index == self.selector_cursor;
            let active_mark = if same_selection(endpoint, active) {
                "●"
            } else {
                "○"
            };
            write_row(
                &mut cells,
                rect,
                row,
                &format!("{active_mark} {label}"),
                status,
                &self.base,
                tone,
            );
            if selected {
                for (_, y, cell) in cells.iter_mut().filter(|(_, y, _)| *y == rect.y + row) {
                    let _ = y;
                    cell.modifier.insert(Modifier::REVERSED);
                }
            }
            if mobile && row + 1 < rect.height {
                let detail = match endpoint {
                    Endpoint::Local => self.local_session.clone(),
                    Endpoint::Remote { session, .. } => session.clone(),
                };
                write_row(
                    &mut cells,
                    rect,
                    row + 1,
                    &format!("  {detail}"),
                    "",
                    &self.base,
                    Color::Reset,
                );
                if selected {
                    for (_, _, cell) in cells.iter_mut().filter(|(_, y, _)| *y == rect.y + row + 1)
                    {
                        cell.modifier.insert(Modifier::REVERSED);
                    }
                }
            }
            self.hits.push((
                DockHit::Endpoint(endpoint.clone()),
                Rect::new(rect.x, rect.y + row, rect.width, row_height),
            ));
        }
        let cursor = display.last_cursor();
        display.paint_cells(&cells, cursor, false, false)?;
        self.dirty = false;
        Ok(())
    }
}

pub(super) fn federated_key_identity(key: KeyEvent) -> (KeyCode, bool) {
    (key.code, key.state.contains(KeyEventState::KEYPAD))
}

pub(super) fn shell_block_contains(block: ShellDockBlock, x: u16, y: u16) -> bool {
    block.contains(x, y)
}

pub(super) fn frame_diff_intersects_rect(diff: &FrameDiff, rect: Rect) -> bool {
    let width = u32::from(diff.width);
    if width == 0 || rect.is_empty() {
        return false;
    }
    diff.runs.iter().any(|run| {
        let run_start = run.start;
        let run_end = run_start.saturating_add(run.symbols.len() as u32);
        let first_row = u32::from(rect.y).max(run_start / width);
        let last_row = u32::from(rect.bottom()).min(run_end.saturating_add(width - 1) / width);
        (first_row..last_row).any(|row| {
            let rect_start = row.saturating_mul(width).saturating_add(u32::from(rect.x));
            let rect_end = rect_start.saturating_add(u32::from(rect.width));
            run_start < rect_end && run_end > rect_start
        })
    })
}

pub(super) fn active_shell_rect(reported: Option<ShellDockRect>) -> Option<ShellDockRect> {
    reported
}

pub(super) fn shell_rect_matches_sidebar_state(rect: ShellDockRect, state: &ShellSidebars) -> bool {
    let Some(resize) = rect.resize else {
        return false;
    };
    let side = if resize.left {
        &state.layout.left
    } else {
        &state.layout.right
    };
    side.docks.iter().any(|dock| dock == "workspaces") && side.width == rect.width
}

pub(super) fn candidate_shell_rect(
    endpoint: &Endpoint,
    reported: Option<Option<ShellDockRect>>,
    current: Option<ShellDockRect>,
    owner: Option<ShellDockRect>,
) -> Option<ShellDockRect> {
    if let Some(reported) = reported {
        return reported;
    }
    if matches!(endpoint, Endpoint::Local) {
        owner.or(current)
    } else {
        current.or(owner)
    }
}

pub(super) fn dock_query_consumes(key: &KeyEvent) -> bool {
    crate::app::dock_filter::query_text_char(key).is_some()
        || matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Backspace)
        || (crate::app::dock_filter::is_query_clear(key)
            && !crate::app::PrefixSpec::parse(&crate::config::load().prefix)
                .unwrap_or_default()
                .matches(key))
}

pub(super) fn move_machine_popup_selection(selected: &mut usize, code: &KeyCode) -> bool {
    if matches!(
        code,
        KeyCode::Up
            | KeyCode::Down
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Char('j')
            | KeyCode::Char('k')
    ) {
        *selected = 1 - *selected;
        true
    } else {
        false
    }
}

pub(super) fn install_prompt_choice(code: &KeyCode) -> Option<bool> {
    match code {
        KeyCode::Char('y' | 'Y') => Some(true),
        KeyCode::Char('n' | 'N') | KeyCode::Enter | KeyCode::Esc => Some(false),
        _ => None,
    }
}

fn active_machine_form_field(form: &MachineForm) -> Option<(&str, usize)> {
    let field = form.fields.get(form.cursor)?;
    let cursor = form
        .edit_cursors
        .get(form.cursor)
        .copied()
        .unwrap_or_default()
        .min(field.chars().count());
    Some((field, cursor))
}

fn char_byte_index(text: &str, char_index: usize) -> usize {
    text.char_indices()
        .nth(char_index)
        .map_or(text.len(), |(index, _)| index)
}

fn previous_word_boundary(text: &str, cursor: usize) -> usize {
    let chars = text.chars().collect::<Vec<_>>();
    let mut index = cursor.min(chars.len());
    while index > 0 && chars[index - 1].is_whitespace() {
        index -= 1;
    }
    while index > 0 && !chars[index - 1].is_whitespace() {
        index -= 1;
    }
    index
}

fn next_word_boundary(text: &str, cursor: usize) -> usize {
    let chars = text.chars().collect::<Vec<_>>();
    let mut index = cursor.min(chars.len());
    while index < chars.len() && chars[index].is_whitespace() {
        index += 1;
    }
    while index < chars.len() && !chars[index].is_whitespace() {
        index += 1;
    }
    index
}

fn machine_form_line_modifier(modifiers: KeyModifiers) -> bool {
    modifiers.intersects(KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META)
}

fn machine_form_word_modifier(modifiers: KeyModifiers) -> bool {
    modifiers.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL)
}

pub(super) fn selector_endpoints(machines: &HashMap<String, MachineRuntime>) -> Vec<Endpoint> {
    let mut rows = machines.values().collect::<Vec<_>>();
    rows.sort_unstable_by(|left, right| left.profile.label.cmp(&right.profile.label));
    let mut endpoints = vec![Endpoint::Local];
    for machine in rows {
        endpoints.push(Endpoint::Remote {
            machine_id: machine.profile.id.clone(),
            session: machine.session(),
        });
    }
    endpoints
}

pub(super) fn machine_dock_rows(
    machines: &HashMap<String, MachineRuntime>,
    _active: &Endpoint,
    local_workspaces: &[ShellWorkspace],
) -> Vec<MachineDockRow> {
    let mut machines = machines.values().collect::<Vec<_>>();
    machines.sort_unstable_by(|left, right| {
        left.profile
            .label
            .cmp(&right.profile.label)
            .then_with(|| left.profile.id.cmp(&right.profile.id))
    });
    let mut rows = vec![MachineDockRow::LocalHeading];
    rows.extend(
        local_workspaces
            .iter()
            .cloned()
            .map(MachineDockRow::LocalWorkspace),
    );
    for machine in machines {
        rows.push(MachineDockRow::Machine(machine.profile.id.clone()));
        let endpoint = Endpoint::Remote {
            machine_id: machine.profile.id.clone(),
            session: machine.session(),
        };
        rows.extend(
            machine
                .runtime
                .workspaces
                .iter()
                .cloned()
                .map(|workspace| MachineDockRow::RemoteWorkspace(endpoint.clone(), workspace)),
        );
    }
    rows
}

fn filter_shell_workspace_rows(
    rows: Vec<MachineDockRow>,
    query: &crate::search::FuzzyQuery,
) -> Vec<MachineDockRow> {
    let mut out = Vec::with_capacity(rows.len());
    let mut index = 0;
    while index < rows.len() {
        if !matches!(
            rows[index],
            MachineDockRow::LocalWorkspace(_) | MachineDockRow::RemoteWorkspace(_, _)
        ) {
            out.push(rows[index].clone());
            index += 1;
            continue;
        }
        let start = index;
        let remote = match &rows[index] {
            MachineDockRow::RemoteWorkspace(endpoint, _) => Some(endpoint.clone()),
            _ => None,
        };
        index += 1;
        while index < rows.len() && same_workspace_run(&rows[index], remote.as_ref()) {
            index += 1;
        }
        let group = &rows[start..index];
        let order: Vec<(usize, bool)> = group
            .iter()
            .enumerate()
            .map(|(offset, row)| (offset, shell_row_nested(row)))
            .collect();
        for (offset, _) in crate::search::project_workspace_order(&order, |offset| {
            shell_row_workspace(&group[offset])
                .is_some_and(|workspace| shell_workspace_matches(query, workspace))
        }) {
            out.push(group[offset].clone());
        }
    }
    out
}

fn same_workspace_run(row: &MachineDockRow, remote: Option<&Endpoint>) -> bool {
    match (row, remote) {
        (MachineDockRow::LocalWorkspace(_), None) => true,
        (MachineDockRow::RemoteWorkspace(endpoint, _), Some(expected)) => endpoint == expected,
        _ => false,
    }
}

fn shell_row_workspace(row: &MachineDockRow) -> Option<&ShellWorkspace> {
    match row {
        MachineDockRow::LocalWorkspace(workspace)
        | MachineDockRow::RemoteWorkspace(_, workspace) => Some(workspace),
        _ => None,
    }
}

fn shell_row_nested(row: &MachineDockRow) -> bool {
    shell_row_workspace(row).is_some_and(|workspace| workspace.nested)
}

pub(super) fn shell_workspace_matches(
    query: &crate::search::FuzzyQuery,
    workspace: &ShellWorkspace,
) -> bool {
    crate::search::prepared_workspace_hit(
        query,
        &workspace.name,
        &workspace.cwd,
        workspace.branch.as_deref(),
    )
}

fn shell_row_identity(row: &MachineDockRow) -> Option<String> {
    match row {
        MachineDockRow::LocalWorkspace(ws) => Some(format!("local:{}", ws.id)),
        MachineDockRow::RemoteWorkspace(endpoint, ws) => Some(format!("{endpoint:?}:{}", ws.id)),
        _ => None,
    }
}

pub(super) fn dock_row_height(row: &MachineDockRow, paths: bool) -> u16 {
    if paths
        && matches!(
            row,
            MachineDockRow::Machine(_)
                | MachineDockRow::LocalWorkspace(_)
                | MachineDockRow::RemoteWorkspace(_, _)
        )
    {
        2
    } else {
        1
    }
}

pub(super) fn dock_row_hit(row: &MachineDockRow) -> DockHit {
    match row {
        MachineDockRow::LocalHeading => DockHit::Endpoint(Endpoint::Local),
        MachineDockRow::Machine(id) => DockHit::Machine(id.clone()),
        MachineDockRow::LocalWorkspace(ws) => DockHit::LocalWorkspace(ws.index),
        MachineDockRow::RemoteWorkspace(endpoint, ws) => {
            DockHit::RemoteWorkspace(endpoint.clone(), ws.index)
        }
    }
}

pub(super) fn dock_max_scroll(rows: &[MachineDockRow], height: u16, paths: bool) -> usize {
    let mut used = 0;
    let mut start = rows.len();
    for row in rows.iter().rev() {
        let next = dock_row_height(row, paths);
        if used + next > height {
            break;
        }
        used += next;
        start -= 1;
    }
    start.min(rows.len().saturating_sub(1))
}

pub(super) fn machine_header_active(endpoint_active: bool, collapsed: bool) -> bool {
    endpoint_active && collapsed
}

pub(super) fn in_heading_gutter(rect_x: u16, column: u16) -> bool {
    column < rect_x.saturating_add(ENDPOINT_HEADING_INDENT + 2)
}

pub(super) fn resized_workspace_width(drag: ShellResize, column: u16) -> u16 {
    let width = if drag.left {
        column.saturating_sub(drag.origin).saturating_add(1)
    } else {
        drag.origin.saturating_sub(column)
    };
    width.clamp(
        crate::app::SIDEBAR_WIDTH_MIN,
        drag.maximum.max(crate::app::SIDEBAR_WIDTH_MIN),
    )
}

fn warning_lines(warning: &str, width: u16) -> Vec<String> {
    let mut lines = crate::ui::wrap_display_lines(warning, usize::from(width));
    if lines.len() > WARNING_ROWS {
        lines.truncate(WARNING_ROWS);
        lines[WARNING_ROWS - 1].push('…');
    }
    lines
}

fn draw_popup_border(cells: &mut [(u16, u16, Cell)], rect: Rect, color: Color) {
    if rect.width < 2 || rect.height < 2 {
        return;
    }
    for column in 0..rect.width {
        set_form_symbol(cells, rect, column, 0, "─", color, false);
        set_form_symbol(cells, rect, column, rect.height - 1, "─", color, false);
    }
    for row in 0..rect.height {
        set_form_symbol(cells, rect, 0, row, "│", color, false);
        set_form_symbol(cells, rect, rect.width - 1, row, "│", color, false);
    }
    set_form_symbol(cells, rect, 0, 0, "┌", color, false);
    set_form_symbol(cells, rect, rect.width - 1, 0, "┐", color, false);
    set_form_symbol(cells, rect, 0, rect.height - 1, "└", color, false);
    set_form_symbol(
        cells,
        rect,
        rect.width - 1,
        rect.height - 1,
        "┘",
        color,
        false,
    );
}

pub(super) fn machine_form_label_x(label: &str, label_width: u16) -> u16 {
    2u16.saturating_add(label_width.saturating_sub(display_columns(label)))
}

fn set_form_symbol(
    cells: &mut [(u16, u16, Cell)],
    rect: Rect,
    column: u16,
    row: u16,
    symbol: &str,
    color: Color,
    bold: bool,
) {
    let index = usize::from(row)
        .saturating_mul(usize::from(rect.width))
        .saturating_add(usize::from(column));
    if let Some((_, _, cell)) = cells.get_mut(index) {
        cell.set_symbol(symbol);
        cell.set_fg(color);
        if bold {
            cell.modifier.insert(Modifier::BOLD);
        }
    }
}

pub(super) fn display_columns(text: &str) -> u16 {
    u16::try_from(unicode_width::UnicodeWidthStr::width(text)).unwrap_or(u16::MAX)
}

pub(super) fn truncate_form_tail(text: &str, max: usize) -> String {
    if unicode_width::UnicodeWidthStr::width(text) <= max {
        return text.to_string();
    }
    let mut width = 0;
    let mut tail = Vec::new();
    for character in text.chars().rev() {
        let char_width = unicode_width::UnicodeWidthChar::width(character).unwrap_or(0);
        if width + char_width > max.saturating_sub(1) {
            break;
        }
        width += char_width;
        tail.push(character);
    }
    format!("…{}", tail.into_iter().rev().collect::<String>())
}

pub(super) fn machine_form_value_window(
    text: &str,
    cursor: usize,
    max_width: usize,
) -> (String, u16) {
    if max_width == 0 {
        return (String::new(), 0);
    }
    let chars = text.chars().collect::<Vec<_>>();
    let cursor = cursor.min(chars.len());
    let widths = chars
        .iter()
        .map(|character| unicode_width::UnicodeWidthChar::width(*character).unwrap_or(0))
        .collect::<Vec<_>>();
    let prefix_width = widths[..cursor].iter().sum::<usize>();
    let start = if prefix_width <= max_width {
        0
    } else {
        let mut start = cursor;
        let mut width = 0;
        while start > 0 && width + widths[start - 1] <= max_width {
            start -= 1;
            width += widths[start];
        }
        start
    };
    let caret_offset = widths[start..cursor].iter().sum::<usize>();
    let mut end = cursor;
    let mut visible_width = caret_offset;
    while end < chars.len() && visible_width + widths[end] <= max_width {
        visible_width += widths[end];
        end += 1;
    }
    (
        chars[start..end].iter().collect(),
        u16::try_from(caret_offset).unwrap_or(u16::MAX),
    )
}

#[derive(Clone, Copy)]
struct StyleSpec {
    fg: Color,
    bg: Option<Color>,
    bold: bool,
}

fn write_endpoint_text(
    cells: &mut [(u16, u16, Cell)],
    rect: Rect,
    row: u16,
    indent: u16,
    text: &str,
    style: StyleSpec,
) {
    if row >= rect.height || indent >= rect.width {
        return;
    }
    let mut column = indent;
    for ch in text.chars() {
        let width = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0) as u16;
        if width == 0 {
            continue;
        }
        if column.saturating_add(width) > rect.width {
            break;
        }
        let index = usize::from(row)
            .saturating_mul(usize::from(rect.width))
            .saturating_add(usize::from(column));
        let Some((_, _, cell)) = cells.get_mut(index) else {
            break;
        };
        cell.set_symbol(&ch.to_string());
        cell.set_fg(style.fg);
        if let Some(bg) = style.bg {
            cell.set_bg(bg);
        }
        if style.bold {
            cell.modifier.insert(Modifier::BOLD);
        }
        if width == 2 {
            if let Some((_, _, continuation)) = cells.get_mut(index + 1) {
                continuation.set_symbol("");
            }
        }
        column = column.saturating_add(width);
    }
}

fn write_row(
    cells: &mut [(u16, u16, Cell)],
    rect: Rect,
    row: u16,
    label: &str,
    status: &str,
    base: &Cell,
    tone: Color,
) {
    if row >= rect.height || rect.width < 2 {
        return;
    }
    let width = usize::from(rect.width.saturating_sub(2));
    let status_width = status.chars().count().min(width);
    let label_width = width.saturating_sub(status_width + usize::from(!status.is_empty()));
    let label = label.chars().take(label_width).collect::<String>();
    let mut text = label;
    if !status.is_empty() {
        let padding = width.saturating_sub(text.chars().count() + status_width);
        text.extend(std::iter::repeat_n(' ', padding));
        text.extend(status.chars().take(status_width));
    }
    for (offset, symbol) in text.chars().enumerate() {
        let x = rect.x + 1 + offset as u16;
        if x >= rect.x.saturating_add(rect.width) {
            break;
        }
        let index = usize::from(row)
            .saturating_mul(usize::from(rect.width))
            .saturating_add(usize::from(x - rect.x));
        if let Some((_, _, cell)) = cells.get_mut(index) {
            *cell = base.clone();
            cell.set_symbol(&symbol.to_string());
            if tone != Color::Reset {
                cell.set_fg(tone);
            }
            if row == 0 {
                cell.modifier.insert(Modifier::BOLD);
            }
        }
    }
}
