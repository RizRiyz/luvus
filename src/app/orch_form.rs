use super::*;

/// The in-TUI **new-task form** (ORCH-7): create an orchestration task without the
/// CLI. Fields are plain text; `paths`/`deps` are whitespace-split on submit.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum OrchFormStart {
    #[default]
    Manual,
    Now,
    Once,
    Hourly,
    Daily,
    Weekly,
}

impl OrchFormStart {
    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "Manual",
            Self::Now => "Now",
            Self::Once => "Once later",
            Self::Hourly => "Hourly",
            Self::Daily => "Daily",
            Self::Weekly => "Weekly",
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum OrchFormKind {
    #[default]
    Task,
    Automation,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum OrchAutomationTarget {
    #[default]
    NewWorker,
    ActiveAgent,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct OrchActiveAgent {
    pub pane: PaneId,
    pub terminal_id: String,
    pub agent: String,
    pub workspace_id: String,
    pub label: String,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum OrchFormField {
    #[default]
    Title,
    Paths,
    Deps,
    Gate,
    Prompt,
    Target,
    ActiveAgent,
    Agent,
    RunIn,
    Access,
    Start,
    Schedule,
}

pub(super) const TASK_MANUAL_FIELDS: &[OrchFormField] = &[
    OrchFormField::Title,
    OrchFormField::Paths,
    OrchFormField::Deps,
    OrchFormField::Gate,
    OrchFormField::Start,
    OrchFormField::Prompt,
];

pub(super) const TASK_NOW_FIELDS: &[OrchFormField] = &[
    OrchFormField::Title,
    OrchFormField::Paths,
    OrchFormField::Deps,
    OrchFormField::Gate,
    OrchFormField::Start,
    OrchFormField::Agent,
    OrchFormField::Prompt,
];

pub(super) const AUTOMATION_FIELDS: &[OrchFormField] = &[
    OrchFormField::Title,
    OrchFormField::Target,
    OrchFormField::Paths,
    OrchFormField::Gate,
    OrchFormField::Agent,
    OrchFormField::RunIn,
    OrchFormField::Access,
    OrchFormField::Start,
    OrchFormField::Schedule,
    OrchFormField::Prompt,
];

pub(super) const ACTIVE_AGENT_AUTOMATION_FIELDS: &[OrchFormField] = &[
    OrchFormField::Title,
    OrchFormField::Target,
    OrchFormField::ActiveAgent,
    OrchFormField::Start,
    OrchFormField::Schedule,
    OrchFormField::Prompt,
];

pub(super) struct OrchFormDraft {
    title: String,
    prompt: String,
    agent: String,
    automation_target: OrchAutomationTarget,
    active_agent: usize,
    mode: crate::orch::TaskWorkerMode,
    access: crate::automation::AutomationAccess,
    start: OrchFormStart,
    schedule: String,
    schedule_prefilled: bool,
    timezone: String,
    paths: String,
    deps: String,
    gate: String,
    field: OrchFormField,
}

impl OrchFormDraft {
    fn for_kind(kind: OrchFormKind, mode: crate::orch::TaskWorkerMode) -> Self {
        let start = match kind {
            OrchFormKind::Task => OrchFormStart::Manual,
            OrchFormKind::Automation => OrchFormStart::Once,
        };
        let timezone = match kind {
            OrchFormKind::Task => String::new(),
            OrchFormKind::Automation => crate::automation::system_timezone_name(),
        };
        Self {
            title: String::new(),
            prompt: String::new(),
            agent: if kind == OrchFormKind::Automation {
                default_automation_agent()
            } else {
                String::new()
            },
            automation_target: OrchAutomationTarget::NewWorker,
            active_agent: 0,
            mode,
            access: crate::automation::AutomationAccess::default(),
            start,
            schedule: if kind == OrchFormKind::Automation {
                default_schedule(start, &timezone)
            } else {
                String::new()
            },
            schedule_prefilled: kind == OrchFormKind::Automation,
            timezone,
            paths: String::new(),
            deps: String::new(),
            gate: String::new(),
            field: OrchFormField::Title,
        }
    }
}

#[derive(Default)]
pub struct OrchForm {
    pub kind: OrchFormKind,
    /// A Commander form is bound to this stable workspace, even if the active
    /// workspace changes before submission. Board forms use the active one.
    pub(crate) workspace_id: Option<String>,
    pub(crate) commander_origin: bool,
    pub(crate) commander_target_label: Option<String>,
    pub title: String,
    pub prompt: String,
    pub agent: String,
    pub automation_target: OrchAutomationTarget,
    pub active_agent: usize,
    pub active_agents: Vec<OrchActiveAgent>,
    pub mode: crate::orch::TaskWorkerMode,
    pub access: crate::automation::AutomationAccess,
    pub start: OrchFormStart,
    pub schedule: String,
    /// A generated schedule remains visible but is replaced by the user's
    /// first edit instead of forcing them to erase it character by character.
    pub schedule_prefilled: bool,
    pub timezone: String,
    pub paths: String,
    pub deps: String,
    pub gate: String,
    pub field: OrchFormField,
    pub error: Option<String>,
    pub(super) task_draft: Option<OrchFormDraft>,
    pub(super) automation_draft: Option<OrchFormDraft>,
}

impl OrchForm {
    pub fn for_kind(kind: OrchFormKind) -> Self {
        let mut form = Self {
            kind,
            ..Self::default()
        };
        form.restore_draft(OrchFormDraft::for_kind(kind, form.mode));
        form
    }

    fn take_draft(&mut self) -> OrchFormDraft {
        OrchFormDraft {
            title: std::mem::take(&mut self.title),
            prompt: std::mem::take(&mut self.prompt),
            agent: std::mem::take(&mut self.agent),
            automation_target: self.automation_target,
            active_agent: self.active_agent,
            mode: self.mode,
            access: self.access,
            start: self.start,
            schedule: std::mem::take(&mut self.schedule),
            schedule_prefilled: self.schedule_prefilled,
            timezone: std::mem::take(&mut self.timezone),
            paths: std::mem::take(&mut self.paths),
            deps: std::mem::take(&mut self.deps),
            gate: std::mem::take(&mut self.gate),
            field: self.field,
        }
    }

    fn restore_draft(&mut self, draft: OrchFormDraft) {
        self.title = draft.title;
        self.prompt = draft.prompt;
        self.agent = draft.agent;
        self.automation_target = draft.automation_target;
        self.active_agent = draft.active_agent;
        self.mode = draft.mode;
        self.access = draft.access;
        self.start = draft.start;
        self.schedule = draft.schedule;
        self.schedule_prefilled = draft.schedule_prefilled;
        self.timezone = draft.timezone;
        self.paths = draft.paths;
        self.deps = draft.deps;
        self.gate = draft.gate;
        self.field = draft.field;
    }

    pub fn fields(&self) -> &'static [OrchFormField] {
        match (self.kind, self.start) {
            (OrchFormKind::Task, OrchFormStart::Now) => TASK_NOW_FIELDS,
            (OrchFormKind::Task, _) => TASK_MANUAL_FIELDS,
            (OrchFormKind::Automation, _)
                if self.automation_target == OrchAutomationTarget::ActiveAgent =>
            {
                ACTIVE_AGENT_AUTOMATION_FIELDS
            }
            (OrchFormKind::Automation, _) => AUTOMATION_FIELDS,
        }
    }

    pub fn set_kind(&mut self, kind: OrchFormKind) {
        if self.kind == kind {
            return;
        }
        let outgoing = self.take_draft();
        match self.kind {
            OrchFormKind::Task => self.task_draft = Some(outgoing),
            OrchFormKind::Automation => self.automation_draft = Some(outgoing),
        }
        let incoming = match kind {
            OrchFormKind::Task => self.task_draft.take(),
            OrchFormKind::Automation => self.automation_draft.take(),
        }
        .unwrap_or_else(|| OrchFormDraft::for_kind(kind, self.mode));
        self.kind = kind;
        self.restore_draft(incoming);
        self.error = None;
    }

    pub fn toggle_kind(&mut self) {
        let kind = match self.kind {
            OrchFormKind::Task => OrchFormKind::Automation,
            OrchFormKind::Automation => OrchFormKind::Task,
        };
        self.set_kind(kind);
    }

    pub fn cycle_field(&mut self, backwards: bool) {
        let fields = self.fields();
        let index = fields
            .iter()
            .position(|field| *field == self.field)
            .unwrap_or(0);
        self.field = fields[(index + if backwards { fields.len() - 1 } else { 1 }) % fields.len()];
    }

    pub fn cycle_choice(&mut self, backwards: bool) {
        match self.field {
            OrchFormField::Target => {
                self.automation_target = match self.automation_target {
                    OrchAutomationTarget::NewWorker => OrchAutomationTarget::ActiveAgent,
                    OrchAutomationTarget::ActiveAgent => OrchAutomationTarget::NewWorker,
                };
                if !self.fields().contains(&self.field) {
                    self.field = OrchFormField::Target;
                }
            }
            OrchFormField::ActiveAgent => {
                if !self.active_agents.is_empty() {
                    self.active_agent = (self.active_agent
                        + if backwards {
                            self.active_agents.len() - 1
                        } else {
                            1
                        })
                        % self.active_agents.len();
                }
            }
            OrchFormField::Start => {
                let choices: &[OrchFormStart] = match self.kind {
                    OrchFormKind::Task => &[OrchFormStart::Manual, OrchFormStart::Now],
                    OrchFormKind::Automation => &[
                        OrchFormStart::Once,
                        OrchFormStart::Hourly,
                        OrchFormStart::Daily,
                        OrchFormStart::Weekly,
                    ],
                };
                let index = choices
                    .iter()
                    .position(|choice| *choice == self.start)
                    .unwrap_or(0);
                self.start = choices
                    [(index + if backwards { choices.len() - 1 } else { 1 }) % choices.len()];
                if self.start == OrchFormStart::Now && self.agent.is_empty() {
                    self.agent = default_task_agent();
                }
                if self.kind == OrchFormKind::Automation {
                    self.schedule = default_schedule(self.start, &self.timezone);
                    self.schedule_prefilled = true;
                }
            }
            OrchFormField::Agent => {
                let choices = if self.kind == OrchFormKind::Automation {
                    crate::app::automation_agent_choices()
                } else {
                    crate::app::task_agent_choices()
                };
                if choices.is_empty() {
                    return;
                }
                let index = choices
                    .iter()
                    .position(|choice| choice.eq_ignore_ascii_case(&self.agent))
                    .unwrap_or(0);
                self.agent = choices
                    [(index + if backwards { choices.len() - 1 } else { 1 }) % choices.len()]
                .to_string();
            }
            OrchFormField::RunIn => {
                self.mode = match self.mode {
                    crate::orch::TaskWorkerMode::Worktree => crate::orch::TaskWorkerMode::Workspace,
                    crate::orch::TaskWorkerMode::Workspace => crate::orch::TaskWorkerMode::Worktree,
                };
            }
            OrchFormField::Access => {
                let choices = [
                    crate::automation::AutomationAccess::ReadOnly,
                    crate::automation::AutomationAccess::Workspace,
                    crate::automation::AutomationAccess::FullAccess,
                ];
                let index = choices
                    .iter()
                    .position(|choice| *choice == self.access)
                    .unwrap_or(0);
                self.access = choices
                    [(index + if backwards { choices.len() - 1 } else { 1 }) % choices.len()];
            }
            _ => {}
        }
    }

    /// The currently-edited field's text.
    pub fn active_mut(&mut self) -> Option<&mut String> {
        match self.field {
            OrchFormField::Title => Some(&mut self.title),
            OrchFormField::Paths => Some(&mut self.paths),
            OrchFormField::Deps => Some(&mut self.deps),
            OrchFormField::Gate => Some(&mut self.gate),
            OrchFormField::Prompt => Some(&mut self.prompt),
            OrchFormField::Target
            | OrchFormField::ActiveAgent
            | OrchFormField::Agent
            | OrchFormField::RunIn
            | OrchFormField::Access => None,
            OrchFormField::Schedule => Some(&mut self.schedule),
            OrchFormField::Start => None,
        }
    }

    pub fn push_char(&mut self, value: char) {
        if self.field == OrchFormField::Schedule && self.schedule_prefilled {
            self.schedule.clear();
            self.schedule_prefilled = false;
        }
        let limit = match self.field {
            OrchFormField::Title => Some(crate::orch::MAX_TASK_TITLE_BYTES),
            OrchFormField::Prompt => Some(crate::orch::MAX_TASK_PROMPT_BYTES),
            _ => None,
        };
        if let Some(field) = self.active_mut() {
            if limit.is_none_or(|limit| field.len() + value.len_utf8() <= limit) {
                field.push(value);
            }
        }
    }

    pub fn backspace(&mut self) {
        if self.field == OrchFormField::Schedule && self.schedule_prefilled {
            self.schedule.clear();
            self.schedule_prefilled = false;
            return;
        }
        if let Some(field) = self.active_mut() {
            field.pop();
        }
    }

    pub fn value(&self, field: OrchFormField) -> &str {
        match field {
            OrchFormField::Title => &self.title,
            OrchFormField::Paths => &self.paths,
            OrchFormField::Deps => &self.deps,
            OrchFormField::Gate => &self.gate,
            OrchFormField::Prompt => &self.prompt,
            OrchFormField::Target => match self.automation_target {
                OrchAutomationTarget::NewWorker => "new_worker",
                OrchAutomationTarget::ActiveAgent => "active_agent",
            },
            OrchFormField::ActiveAgent => self
                .active_agents
                .get(self.active_agent)
                .map(|agent| agent.label.as_str())
                .unwrap_or("no active agents"),
            OrchFormField::Agent => &self.agent,
            OrchFormField::RunIn => self.mode.as_str(),
            OrchFormField::Access => self.access.as_str(),
            OrchFormField::Start => self.start.label(),
            OrchFormField::Schedule => &self.schedule,
        }
    }
}

pub(super) fn default_task_agent() -> String {
    crate::app::task_agent_choices()
        .first()
        .copied()
        .unwrap_or_default()
        .to_string()
}

pub(super) fn default_automation_agent() -> String {
    crate::app::automation_agent_choices_for(crate::automation::AutomationAccess::Workspace)
        .first()
        .copied()
        .or_else(|| crate::app::automation_agent_choices().first().copied())
        .unwrap_or_default()
        .to_string()
}

pub(super) fn default_schedule(start: OrchFormStart, timezone: &str) -> String {
    match start {
        OrchFormStart::Once => crate::automation::format_local_instant(
            crate::automation::unix_now().saturating_add(3_600),
            timezone,
        )
        .unwrap_or_default(),
        OrchFormStart::Hourly => "00".to_string(),
        OrchFormStart::Daily => "09:00".to_string(),
        OrchFormStart::Weekly => "mon 09:00".to_string(),
        OrchFormStart::Manual | OrchFormStart::Now => String::new(),
    }
}

/// The board's **start-worker picker**: choose which agent to launch in the
/// selected execution mode (or a plain shell). Opened by `s` on the board.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OrchStartStep {
    Mode,
    Agent,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum OrchView {
    #[default]
    Tasks,
    Automations,
}

pub struct OrchStart {
    /// The task a worker is being started for.
    pub task: String,
    /// Selected row in [`crate::app::board::agent_choices`].
    pub cursor: usize,
    pub step: OrchStartStep,
    pub mode: crate::orch::TaskWorkerMode,
    pub shared_workers: usize,
}

/// A clickable control rendered by the orchestration board or one of its
/// overlays. Geometry is attachment-local and rebuilt from visible rows each
/// frame, so hit testing never derives a task index from stale screen math.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum OrchHit {
    View(OrchView),
    Task(String),
    Automation(String),
    Worker(String),
    NewTask,
    FormKind(OrchFormKind),
    FormField(OrchFormField),
    FormCreate,
    FormCancel,
    /// The new-task form surface. Kept behind the form's actionable hit
    /// targets so clicks inside the modal are consumed without dismissing it.
    FormModal,
    StartChoice(usize),
    StartMode(crate::orch::TaskWorkerMode),
    FlowMode(crate::orch::TaskWorkerMode),
    StartCommit,
    StartCancel,
    DetailClose,
    /// The inert task/automation detail surface. Its backdrop closes the
    /// overlay without allowing the click to reach the board behind it.
    DetailModal,
    DetailOpenTarget,
}

/// ORCH shows the selected task beside the fleet at this viewport size.
pub(crate) const ORCH_INLINE_DETAIL_MIN_WIDTH: u16 = 104;

pub(crate) const ORCH_INLINE_DETAIL_MIN_HEIGHT: u16 = 12;

/// A right-click menu for one exact orchestration task. The stable task id is
/// snapshotted when the menu opens, so list or cursor changes cannot retarget an
/// action before the user clicks it.
pub struct OrchMenu {
    pub task: String,
    pub anchor: (u16, u16),
    pub items: Vec<(OrchMenuItem, Rect)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OrchMenuItem {
    Start,
    Jump,
    Details,
    Done,
    Retry,
    Merge,
    Release,
    CopyId,
    CopyWorktree,
    Divider,
    Delete,
}
