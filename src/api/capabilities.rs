use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Scope {
    Read,
    Workspace,
    Agent,
    Terminal,
    Orchestration,
    Extensions,
    Admin,
}

impl Scope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Workspace => "workspace",
            Self::Agent => "agent",
            Self::Terminal => "terminal",
            Self::Orchestration => "orchestration",
            Self::Extensions => "extensions",
            Self::Admin => "admin",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccessPolicy {
    /// Only the owner-local IPC / stdio proxy may invoke this method.
    OwnerOnly,
    /// Permitted by read-only and control UHP access gateways.
    ReadOnly,
    /// Permitted only by control UHP access gateways.
    Control,
}

impl AccessPolicy {
    pub const fn allows(self, control: bool) -> bool {
        match self {
            Self::OwnerOnly => false,
            Self::ReadOnly => true,
            Self::Control => control,
        }
    }
}

/// Declarative contract for one canonical UHP method across discovery,
/// authorization, envelope validation, gateway access, and dispatch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MethodSpec {
    pub name: &'static str,
    pub read_only: bool,
    pub scope: Scope,
    pub idempotent: bool,
    pub versioned_envelope: bool,
    pub gateway_access: AccessPolicy,
    pub allows_without_workspace: bool,
    pub reveals_secrets: bool,
}

impl MethodSpec {
    const fn read(name: &'static str, scope: Scope) -> Self {
        Self {
            name,
            read_only: true,
            scope,
            idempotent: true,
            versioned_envelope: false,
            gateway_access: AccessPolicy::ReadOnly,
            allows_without_workspace: false,
            reveals_secrets: false,
        }
    }

    const fn write(name: &'static str, scope: Scope) -> Self {
        Self {
            name,
            read_only: false,
            scope,
            idempotent: false,
            versioned_envelope: false,
            gateway_access: AccessPolicy::OwnerOnly,
            allows_without_workspace: false,
            reveals_secrets: false,
        }
    }

    const fn versioned(mut self) -> Self {
        self.versioned_envelope = true;
        self
    }

    const fn without_workspace(mut self) -> Self {
        self.allows_without_workspace = true;
        self
    }

    const fn gateway_control(mut self) -> Self {
        self.gateway_access = AccessPolicy::Control;
        self
    }

    const fn gateway_owner_only(mut self) -> Self {
        self.gateway_access = AccessPolicy::OwnerOnly;
        self
    }

    /// Marks a read-only method whose answer can include a secret. A token's
    /// `read` scope does not cover it, and UHP access gateways never expose it.
    const fn reveals_secrets(mut self) -> Self {
        self.reveals_secrets = true;
        self.gateway_access = AccessPolicy::OwnerOnly;
        self
    }

    const fn idempotent(mut self) -> Self {
        self.idempotent = true;
        self
    }

    const fn stream(mut self) -> Self {
        self.idempotent = false;
        self
    }

    pub fn contract_json(&self) -> Value {
        contract_json(
            self.name,
            self.read_only,
            self.scope.as_str(),
            self.idempotent,
        )
    }
}

/// Shared JSON shape for `method_contracts` entries across session, host, and
/// machine capability projections.
pub fn contract_json(method: &str, read_only: bool, scope: &str, idempotent: bool) -> Value {
    json!({
        "method": method,
        "access": if read_only { "read" } else { "write" },
        "scope": scope,
        "idempotent": idempotent,
    })
}

/// Canonical session methods and compatibility aliases accepted by the live server.
/// Single source of truth for capabilities, authorization, envelope framing,
/// gateway access policy, and workspace-less dispatch.
pub const SESSION_SPECS: &[MethodSpec] = &[
    MethodSpec::read("uhp.capabilities", Scope::Read)
        .versioned()
        .without_workspace(),
    MethodSpec::read("uhp.stats", Scope::Read).versioned(),
    MethodSpec::write("uhp.token.create", Scope::Admin).versioned(),
    MethodSpec::read("uhp.token.list", Scope::Admin)
        .versioned()
        .gateway_owner_only(),
    MethodSpec::write("uhp.token.revoke", Scope::Admin).versioned(),
    MethodSpec::read("ping", Scope::Read).without_workspace(),
    MethodSpec::write("server.stop", Scope::Admin).without_workspace(),
    MethodSpec::write("server.reload_config", Scope::Admin)
        .versioned()
        .without_workspace(),
    MethodSpec::read("server.agent_manifests", Scope::Admin)
        .versioned()
        .without_workspace(),
    MethodSpec::write("server.reload_agent_manifests", Scope::Admin)
        .versioned()
        .without_workspace(),
    MethodSpec::read("config.get", Scope::Admin)
        .versioned()
        .without_workspace(),
    MethodSpec::write("config.patch", Scope::Admin)
        .versioned()
        .without_workspace(),
    MethodSpec::read("session.snapshot", Scope::Read)
        .versioned()
        .without_workspace(),
    MethodSpec::read("events.subscribe", Scope::Read)
        .versioned()
        .stream(),
    MethodSpec::read("events.wait", Scope::Read).versioned(),
    MethodSpec::read("wait.output", Scope::Read),
    MethodSpec::read("workspace.list", Scope::Workspace).without_workspace(),
    MethodSpec::read("workspace.get", Scope::Workspace).versioned(),
    MethodSpec::write("workspace.new", Scope::Workspace),
    MethodSpec::write("workspace.open", Scope::Workspace).without_workspace(),
    MethodSpec::write("workspace.focus", Scope::Workspace).gateway_control(),
    MethodSpec::write("workspace.rename", Scope::Workspace),
    MethodSpec::write("workspace.pin", Scope::Workspace),
    MethodSpec::write("workspace.move", Scope::Workspace).versioned(),
    MethodSpec::write("workspace.move_block", Scope::Workspace).versioned(),
    MethodSpec::write("workspace.report_metadata", Scope::Workspace).versioned(),
    MethodSpec::write("workspace.close", Scope::Workspace),
    MethodSpec::read("node.list", Scope::Workspace).without_workspace(),
    MethodSpec::write("node.new", Scope::Workspace),
    MethodSpec::write("node.open", Scope::Workspace).without_workspace(),
    MethodSpec::write("node.focus", Scope::Workspace),
    MethodSpec::write("node.rename", Scope::Workspace),
    MethodSpec::write("node.pin", Scope::Workspace),
    MethodSpec::write("node.close", Scope::Workspace),
    MethodSpec::read("tab.list", Scope::Workspace),
    MethodSpec::read("tab.get", Scope::Workspace).versioned(),
    MethodSpec::write("tab.new", Scope::Workspace).without_workspace(),
    MethodSpec::write("tab.focus", Scope::Workspace).gateway_control(),
    MethodSpec::write("tab.move", Scope::Workspace),
    MethodSpec::write("tab.swap", Scope::Workspace),
    MethodSpec::write("tab.rename", Scope::Workspace),
    MethodSpec::write("tab.close", Scope::Workspace),
    MethodSpec::read("pane.list", Scope::Workspace),
    MethodSpec::read("pane.get", Scope::Workspace).versioned(),
    MethodSpec::read("pane.current", Scope::Workspace).versioned(),
    MethodSpec::read("pane.layout", Scope::Workspace).versioned(),
    MethodSpec::read("pane.neighbor", Scope::Workspace).versioned(),
    MethodSpec::read("pane.edges", Scope::Workspace).versioned(),
    MethodSpec::write("pane.split", Scope::Workspace).without_workspace(),
    MethodSpec::write("pane.move", Scope::Workspace),
    MethodSpec::write("pane.swap", Scope::Workspace).versioned(),
    MethodSpec::write("pane.transpose", Scope::Workspace),
    MethodSpec::write("pane.focus", Scope::Workspace).gateway_control(),
    MethodSpec::write("pane.focus_direction", Scope::Workspace).versioned(),
    MethodSpec::write("pane.resize", Scope::Workspace).versioned(),
    MethodSpec::write("pane.zoom", Scope::Workspace).versioned(),
    MethodSpec::write("pane.rename", Scope::Workspace)
        .versioned()
        .gateway_control(),
    MethodSpec::write("pane.run", Scope::Workspace),
    MethodSpec::write("pane.send_input", Scope::Workspace),
    MethodSpec::read("pane.read", Scope::Workspace),
    MethodSpec::read("pane.status", Scope::Workspace),
    MethodSpec::read("pane.processes", Scope::Workspace).versioned(),
    MethodSpec::write("pane.report_session", Scope::Agent),
    MethodSpec::write("pane.release_session", Scope::Workspace),
    MethodSpec::write("pane.report_event", Scope::Agent),
    MethodSpec::write("pane.close", Scope::Workspace),
    MethodSpec::write("attach.pane", Scope::Admin),
    MethodSpec::read("layout.export", Scope::Workspace).versioned(),
    MethodSpec::write("layout.apply", Scope::Workspace).versioned(),
    MethodSpec::write("layout.set_split_ratio", Scope::Workspace).versioned(),
    MethodSpec::read("agent.list", Scope::Agent),
    MethodSpec::read("agent.get", Scope::Agent),
    MethodSpec::read("agent.explain", Scope::Agent).versioned(),
    MethodSpec::write("agent.report", Scope::Agent).versioned(),
    MethodSpec::write("agent.release", Scope::Agent).versioned(),
    MethodSpec::write("agent.start", Scope::Agent).versioned(),
    MethodSpec::write("agent.prompt", Scope::Agent)
        .versioned()
        .gateway_control(),
    MethodSpec::read("agent.wait", Scope::Agent).versioned(),
    MethodSpec::write("agent.name", Scope::Agent),
    MethodSpec::write("agent.fork", Scope::Agent),
    MethodSpec::write("agent.send", Scope::Agent),
    MethodSpec::write("agent.keys", Scope::Agent).gateway_control(),
    MethodSpec::read("agent.read", Scope::Agent),
    MethodSpec::read("agent.sessions", Scope::Agent),
    MethodSpec::write("agent.resume", Scope::Agent),
    MethodSpec::read("search", Scope::Workspace),
    MethodSpec::read("search.capabilities", Scope::Workspace).without_workspace(),
    MethodSpec::read("search.query", Scope::Workspace),
    MethodSpec::write("search.activate", Scope::Workspace),
    MethodSpec::read("files.tree", Scope::Workspace),
    MethodSpec::write("files.open", Scope::Workspace),
    MethodSpec::write("files.reveal", Scope::Workspace),
    MethodSpec::write("files.refresh", Scope::Workspace),
    MethodSpec::read("git.status", Scope::Workspace),
    MethodSpec::read("git.branches", Scope::Workspace),
    MethodSpec::read("git.log", Scope::Workspace),
    MethodSpec::write("git.open", Scope::Workspace),
    MethodSpec::read("mission.snapshot", Scope::Workspace),
    MethodSpec::read("mission.refresh", Scope::Workspace),
    MethodSpec::write("mission.open", Scope::Workspace),
    MethodSpec::write("diff.refresh", Scope::Workspace),
    MethodSpec::read("diff.list", Scope::Workspace),
    MethodSpec::write("diff.open", Scope::Workspace),
    MethodSpec::read("diff.get", Scope::Workspace),
    MethodSpec::write("diff.navigate", Scope::Workspace),
    MethodSpec::write("diff.note.add", Scope::Workspace),
    MethodSpec::write("diff.note.apply", Scope::Workspace),
    MethodSpec::read("diff.note.list", Scope::Workspace),
    MethodSpec::write("diff.note.edit", Scope::Workspace),
    MethodSpec::write("diff.note.resolve", Scope::Workspace),
    MethodSpec::write("diff.note.reopen", Scope::Workspace),
    MethodSpec::write("diff.note.remove", Scope::Workspace),
    MethodSpec::write("diff.note.send", Scope::Workspace),
    MethodSpec::read("worktree.list", Scope::Workspace),
    MethodSpec::write("worktree.create", Scope::Workspace),
    MethodSpec::write("worktree.open", Scope::Workspace).without_workspace(),
    MethodSpec::write("worktree.remove", Scope::Workspace),
    MethodSpec::write("task.add", Scope::Orchestration),
    MethodSpec::read("task.list", Scope::Orchestration),
    MethodSpec::read("task.get", Scope::Orchestration),
    MethodSpec::write("task.claim", Scope::Orchestration),
    MethodSpec::read("task.next", Scope::Orchestration),
    MethodSpec::write("task.start", Scope::Orchestration),
    MethodSpec::write("task.heartbeat", Scope::Orchestration),
    MethodSpec::write("task.update", Scope::Orchestration),
    MethodSpec::write("task.done", Scope::Orchestration),
    MethodSpec::write("task.retry", Scope::Orchestration).gateway_control(),
    MethodSpec::write("task.merge", Scope::Orchestration),
    MethodSpec::write("task.release", Scope::Orchestration),
    MethodSpec::write("task.delete", Scope::Orchestration),
    MethodSpec::write("automation.create", Scope::Orchestration)
        .without_workspace()
        .gateway_control(),
    MethodSpec::read("automation.list", Scope::Orchestration).without_workspace(),
    MethodSpec::read("automation.get", Scope::Orchestration).without_workspace(),
    MethodSpec::write("automation.update", Scope::Orchestration)
        .without_workspace()
        .gateway_control(),
    MethodSpec::write("automation.enable", Scope::Orchestration)
        .without_workspace()
        .gateway_control(),
    MethodSpec::write("automation.disable", Scope::Orchestration)
        .without_workspace()
        .gateway_control(),
    MethodSpec::write("automation.rebind", Scope::Orchestration)
        .gateway_control()
        .idempotent(),
    MethodSpec::write("automation.delete", Scope::Orchestration)
        .without_workspace()
        .gateway_control(),
    MethodSpec::write("automation.run", Scope::Orchestration)
        .without_workspace()
        .gateway_control(),
    MethodSpec::read("automation.history", Scope::Orchestration).without_workspace(),
    MethodSpec::read("automation.preview", Scope::Orchestration).without_workspace(),
    MethodSpec::read("automation.health", Scope::Orchestration).without_workspace(),
    MethodSpec::write("lease.acquire", Scope::Orchestration),
    MethodSpec::read("lease.list", Scope::Orchestration),
    MethodSpec::write("lease.release", Scope::Orchestration),
    MethodSpec::read("module.list", Scope::Extensions),
    MethodSpec::read("module.info", Scope::Extensions),
    MethodSpec::write("module.link", Scope::Extensions),
    MethodSpec::write("module.update", Scope::Extensions),
    MethodSpec::write("module.unlink", Scope::Extensions),
    MethodSpec::write("module.uninstall", Scope::Extensions),
    MethodSpec::write("module.enable", Scope::Extensions),
    MethodSpec::write("module.disable", Scope::Extensions),
    MethodSpec::read("module.action.list", Scope::Extensions),
    MethodSpec::write("module.action.invoke", Scope::Extensions),
    MethodSpec::write("module.pane.open", Scope::Extensions),
    MethodSpec::write("module.pane.focus", Scope::Extensions),
    MethodSpec::write("module.pane.close", Scope::Extensions),
    MethodSpec::read("module.config_dir", Scope::Extensions),
    MethodSpec::read("module.settings.list", Scope::Extensions),
    MethodSpec::read("module.settings.get", Scope::Extensions).reveals_secrets(),
    MethodSpec::write("module.settings.set", Scope::Extensions),
    MethodSpec::read("module.log.list", Scope::Extensions),
    MethodSpec::read("theme.list", Scope::Admin).without_workspace(),
    MethodSpec::read("theme.path", Scope::Admin).without_workspace(),
    MethodSpec::write("theme.use", Scope::Admin).without_workspace(),
    MethodSpec::write("theme.reload", Scope::Admin),
    MethodSpec::write("manifest.reload", Scope::Admin),
    MethodSpec::write("ui.sidebar", Scope::Admin),
    MethodSpec::write("ui.agent_title.push", Scope::Admin).without_workspace(),
    MethodSpec::write("ui.agent_title.clear", Scope::Admin).without_workspace(),
    MethodSpec::write("ui.dock.push", Scope::Admin),
    MethodSpec::read("ui.dock.list", Scope::Admin),
    MethodSpec::write("ui.dock.move", Scope::Admin),
    MethodSpec::write("ui.bar.push", Scope::Admin).without_workspace(),
    MethodSpec::read("ui.bar.list", Scope::Admin).without_workspace(),
    MethodSpec::write("ui.bar.move", Scope::Admin).without_workspace(),
    MethodSpec::write("ui.bar.remove", Scope::Admin).without_workspace(),
    MethodSpec::write("ui.notification.push", Scope::Admin).without_workspace(),
    MethodSpec::write("ui.notification.clear", Scope::Admin).without_workspace(),
    MethodSpec::write("ui.toast", Scope::Admin),
    MethodSpec::read("terminal.backend.inventory", Scope::Terminal).versioned(),
    MethodSpec::read("terminal.backend.snapshot", Scope::Terminal).versioned(),
    MethodSpec::read("terminal.backend.validate", Scope::Terminal).versioned(),
    MethodSpec::read("terminal.backend.processes", Scope::Terminal).versioned(),
    MethodSpec::read("terminal.backend.capture", Scope::Terminal).versioned(),
    MethodSpec::read("terminal.backend.observe", Scope::Terminal)
        .versioned()
        .stream(),
    MethodSpec::write("terminal.backend.control", Scope::Terminal)
        .versioned()
        .gateway_control(),
    MethodSpec::write("terminal.backend.type_literal", Scope::Terminal).versioned(),
    MethodSpec::write("terminal.backend.paste_text", Scope::Terminal).versioned(),
    MethodSpec::write("terminal.backend.submit_text", Scope::Terminal).versioned(),
    MethodSpec::write("terminal.backend.send_key", Scope::Terminal).versioned(),
    MethodSpec::write("terminal.backend.set_title", Scope::Terminal).versioned(),
    MethodSpec::write("terminal.backend.notify", Scope::Terminal).versioned(),
    MethodSpec::write("terminal.backend.create", Scope::Terminal).versioned(),
    MethodSpec::write("terminal.backend.close", Scope::Terminal).versioned(),
    MethodSpec::read("terminal.backend.wait_change", Scope::Terminal).versioned(),
    MethodSpec::read("terminal.backend.wait_output", Scope::Terminal).versioned(),
    MethodSpec::read("terminal.backend.events.subscribe", Scope::Terminal)
        .versioned()
        .stream(),
];

/// Host-profile methods handled in-process by `luvus uhp proxy`.
pub const HOST_SPECS: &[MethodSpec] = &[
    MethodSpec::read("host.capabilities", Scope::Read).gateway_owner_only(),
    MethodSpec::read("host.info", Scope::Read).gateway_owner_only(),
    MethodSpec::read("host.doctor", Scope::Read).gateway_owner_only(),
    MethodSpec::read("host.update.check", Scope::Read).gateway_owner_only(),
    MethodSpec::write("host.update.install", Scope::Admin).gateway_owner_only(),
    MethodSpec::read("session.list", Scope::Read).gateway_owner_only(),
    MethodSpec::read("session.status", Scope::Read).gateway_owner_only(),
    MethodSpec::write("session.start", Scope::Admin).gateway_owner_only(),
    MethodSpec::write("session.stop", Scope::Admin).gateway_owner_only(),
    MethodSpec::write("session.restart", Scope::Admin).gateway_owner_only(),
    MethodSpec::write("session.delete", Scope::Admin).gateway_owner_only(),
    MethodSpec::read("skill.status", Scope::Read).gateway_owner_only(),
    MethodSpec::write("skill.enable", Scope::Admin).gateway_owner_only(),
    MethodSpec::write("skill.disable", Scope::Admin).gateway_owner_only(),
    MethodSpec::read("integration.status", Scope::Read).gateway_owner_only(),
    MethodSpec::write("integration.install", Scope::Admin).gateway_owner_only(),
    MethodSpec::write("integration.uninstall", Scope::Admin).gateway_owner_only(),
];

pub fn session_spec(method: &str) -> Option<&'static MethodSpec> {
    SESSION_SPECS.iter().find(|spec| spec.name == method)
}

pub fn host_spec(method: &str) -> Option<&'static MethodSpec> {
    HOST_SPECS.iter().find(|spec| spec.name == method)
}

pub fn spec(method: &str) -> Option<&'static MethodSpec> {
    session_spec(method).or_else(|| host_spec(method))
}

pub fn session_methods() -> impl ExactSizeIterator<Item = &'static str> {
    SESSION_SPECS.iter().map(|spec| spec.name)
}

pub fn host_methods() -> impl ExactSizeIterator<Item = &'static str> {
    HOST_SPECS.iter().map(|spec| spec.name)
}

/// Read-only methods whose answer can include a secret. A token's `read` scope
/// does not cover them, so a read-only bridge or delegated harness cannot use
/// them; they need their own scope. `module.settings.get` returns the exact
/// value of a setting its module marks secret, while `module.settings.list`
/// reports only whether such a setting is set.
pub fn reveals_secrets(method: &str) -> bool {
    spec(method).is_some_and(|spec| spec.reveals_secrets)
}

pub fn is_read_only(method: &str) -> bool {
    spec(method).is_some_and(|spec| spec.read_only)
}

pub fn required_scope(method: &str) -> &'static str {
    spec(method).map_or("admin", |spec| spec.scope.as_str())
}

pub fn is_versioned_envelope(method: &str) -> bool {
    spec(method).map_or_else(
        || method.starts_with("terminal.backend."),
        |spec| spec.versioned_envelope,
    )
}

pub fn allows_without_workspace(method: &str) -> bool {
    session_spec(method).is_some_and(|spec| spec.allows_without_workspace)
}

pub fn gateway_allows(method: &str, control: bool) -> bool {
    session_spec(method)
        .is_some_and(|spec| !spec.reveals_secrets && spec.gateway_access.allows(control))
}

#[cfg(test)]
pub fn is_idempotent(method: &str) -> bool {
    spec(method).is_some_and(|spec| spec.idempotent)
}

#[cfg(test)]
pub fn all_methods() -> impl Iterator<Item = &'static str> {
    session_methods()
        .chain(host_methods())
        .chain(crate::machine::api::READ_METHODS.iter().copied())
        .chain(crate::machine::api::CONTROL_METHODS.iter().copied())
}

pub fn capabilities(event_sequence: u64) -> Value {
    let methods: Vec<&'static str> = session_methods().collect();
    let method_contracts: Vec<Value> = SESSION_SPECS
        .iter()
        .map(MethodSpec::contract_json)
        .collect();
    json!({
        "type":"uhp_capabilities",
        "protocol":{
            "name":super::PROTOCOL_NAME,
            "major":super::PROTOCOL_MAJOR,
            "minor":super::PROTOCOL_MINOR,
        },
        "event_sequence":event_sequence,
        "methods":methods,
        "method_contracts":method_contracts,
        "limits":{
            "frame_bytes":crate::terminal::backend::MAX_FRAME_BYTES,
            "event_queue":crate::ipc::api::event_queue_capacity(),
            "event_subscribers":crate::ipc::api::max_event_subscribers(),
            "event_replay":crate::ipc::api::event_replay_capacity(),
            "event_replay_bytes":crate::ipc::api::event_replay_bytes(),
            "active_connections":crate::ipc::api::active_connections(),
            "connection_capacity":crate::ipc::api::max_active_connections(),
            "rejected_connections":crate::ipc::api::rejected_connections(),
            "terminal_streams":crate::ipc::api::active_terminal_streams(),
            "terminal_stream_capacity":crate::terminal::backend::MAX_OBSERVERS,
            "terminal_stream_queue":crate::terminal::backend::OBSERVER_QUEUE_CAPACITY,
            "terminal_stream_frame_bytes":crate::terminal::backend::MAX_OBSERVE_BYTES,
            "event_wait_timeout_s":super::topology::MAX_EVENT_WAIT_S,
            "layout_depth":super::topology::MAX_LAYOUT_DEPTH,
            "workspace_move_block":super::topology::MAX_WORKSPACE_MOVE_BLOCK,
            "task_title_bytes":crate::orch::MAX_TASK_TITLE_BYTES,
            "task_prompt_bytes":crate::orch::MAX_TASK_PROMPT_BYTES,
            "task_attempts":crate::orch::MAX_TASK_ATTEMPTS,
            "agent_row_titles":crate::app::MAX_AGENT_ROW_TITLES,
            "agent_row_title_bytes":crate::app::MAX_AGENT_ROW_TITLE_BYTES,
            "agent_row_title_agent_bytes":crate::app::MAX_AGENT_ROW_TITLE_AGENT_BYTES,
            "automations":crate::automation::MAX_AUTOMATIONS,
            "automation_runs":crate::automation::MAX_RUNS,
            "automation_prompt_bytes":crate::automation::MAX_PROMPT_BYTES,
            "automation_gate_bytes":crate::automation::MAX_GATE_BYTES,
            "automation_min_interval_s":crate::automation::MIN_INTERVAL_SECONDS,
        },
        "identity":{"workspace":"stable","tab":"stable","terminal":"pty_lifetime"},
        "events":{"resume":"after_sequence","loss":"resync_required"},
        "agent_authorities":["integration_report","program_status","process_tree","launch_command","osc_title","screen_text","prior_identity","command_fallback"],
        "agent_states":["idle","working","blocked","done"],
        "terminal":{
            "capabilities":crate::terminal::backend::advertised_capabilities(),
            "features":crate::terminal::backend::FEATURES,
            "limits":crate::terminal::backend::limits_json(),
        },
        "authorization":{"default":"local_owner","delegation":"scoped_ephemeral_token",
            "scopes":["read","workspace","agent","terminal","orchestration","extensions","admin","all"]},
        "concurrency":{"mutation_guard":"if_revision","agent_prompt_terminal_id":true},
        "atomic_methods":["agent.start","agent.prompt","automation.create","automation.rebind","automation.run","task.retry","workspace.move_block","layout.apply","diff.note.apply"],
        "idempotency_keys":{"methods":["automation.create","automation.run"],"max_bytes":128},
        "graphics":false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_has_no_duplicates_and_contains_required_surface() {
        let methods = all_methods().collect::<Vec<_>>();
        let unique: std::collections::BTreeSet<_> = methods.iter().copied().collect();
        assert_eq!(unique.len(), methods.len());
        for required in [
            "uhp.capabilities",
            "workspace.get",
            "pane.current",
            "layout.apply",
            "config.patch",
            "events.wait",
            "terminal.backend.observe",
            "terminal.backend.control",
            "automation.create",
            "automation.rebind",
            "automation.health",
        ] {
            assert!(unique.contains(required), "missing {required}");
        }
        let capabilities = capabilities(0);
        let contracts = capabilities["method_contracts"].as_array().unwrap();
        assert_eq!(contracts.len(), SESSION_SPECS.len());
        assert!(contracts.iter().all(|contract| {
            contract["access"].is_string()
                && contract["scope"].is_string()
                && contract["idempotent"].is_boolean()
        }));
        assert_eq!(
            capabilities["concurrency"]["agent_prompt_terminal_id"],
            true
        );
        assert_eq!(capabilities["limits"]["terminal_stream_capacity"], 8);
        assert_eq!(capabilities["limits"]["terminal_stream_queue"], 2);
        assert_eq!(
            capabilities["limits"]["task_title_bytes"],
            crate::orch::MAX_TASK_TITLE_BYTES
        );
        assert_eq!(
            capabilities["limits"]["task_prompt_bytes"],
            crate::orch::MAX_TASK_PROMPT_BYTES
        );
        assert_eq!(capabilities["limits"]["agent_row_titles"], 256);
        assert_eq!(capabilities["limits"]["agent_row_title_bytes"], 256);
        assert_eq!(capabilities["limits"]["agent_row_title_agent_bytes"], 64);
        assert_eq!(
            capabilities["terminal"]["features"],
            json!(["stream_cursor", "create_restore_policy", "modified_keys"])
        );
        let terminal_capabilities = capabilities["terminal"]["capabilities"]
            .as_array()
            .expect("terminal capabilities");
        for action in [
            "paste_image",
            "upload_start",
            "upload_chunk",
            "upload_finish",
            "upload_cancel",
            "set_viewport",
        ] {
            assert!(
                terminal_capabilities.iter().any(|value| value == action),
                "missing terminal action capability {action}"
            );
        }
        assert!(is_idempotent("pane.list"));
        assert!(!is_read_only("mission.open"));
        assert_eq!(required_scope("mission.open"), "workspace");
        assert_eq!(required_scope("session.snapshot"), "read");
        assert_eq!(required_scope("events.subscribe"), "read");
        assert_eq!(required_scope("pane.report_session"), "agent");
        assert_eq!(required_scope("pane.report_event"), "agent");
        assert_eq!(required_scope("pane.release_session"), "workspace");
        assert_eq!(required_scope("automation.create"), "orchestration");
        assert_eq!(required_scope("automation.rebind"), "orchestration");
        assert_eq!(required_scope("unknown.method"), "admin");
        assert!(!is_read_only("automation.create"));
        assert!(!is_read_only("automation.rebind"));
        assert!(is_idempotent("automation.rebind"));
        assert!(is_read_only("automation.preview"));
        for stream in [
            "events.subscribe",
            "terminal.backend.events.subscribe",
            "terminal.backend.observe",
        ] {
            assert!(is_read_only(stream));
            assert!(!is_idempotent(stream));
            assert!(is_versioned_envelope(stream));
        }
        assert_eq!(capabilities["protocol"]["name"], "luvus-uhp");
        assert!(capabilities.get("profiles").is_none());
    }

    #[test]
    fn registry_policy_invariants_hold_for_every_spec() {
        for spec in SESSION_SPECS {
            if spec.name.starts_with("terminal.backend.") {
                assert!(spec.versioned_envelope, "{} must be versioned", spec.name);
            }
            if spec.name.starts_with("uhp.token.") {
                assert_eq!(
                    spec.gateway_access,
                    AccessPolicy::OwnerOnly,
                    "{} must never be exposed by the gateway",
                    spec.name
                );
            }
            if spec.reveals_secrets {
                assert_eq!(
                    spec.gateway_access,
                    AccessPolicy::OwnerOnly,
                    "{} reveals secrets and must never be exposed by the gateway",
                    spec.name
                );
            }
            if spec.read_only && !spec.name.starts_with("uhp.token.") && !spec.reveals_secrets {
                assert_eq!(
                    spec.gateway_access,
                    AccessPolicy::ReadOnly,
                    "read-only session method {} should remain read-only accessible",
                    spec.name
                );
            }
        }
        for spec in HOST_SPECS {
            assert_eq!(spec.gateway_access, AccessPolicy::OwnerOnly);
            assert!(!gateway_allows(spec.name, true));
            assert!(!allows_without_workspace(spec.name));
        }
        assert!(is_versioned_envelope("terminal.backend.future"));
        assert!(!is_versioned_envelope("future.method"));
        assert!(!allows_without_workspace("workspace.new"));
        assert!(!allows_without_workspace("manifest.reload"));
        assert!(!allows_without_workspace("automation.rebind"));
        assert!(allows_without_workspace("automation.create"));
        assert!(allows_without_workspace("workspace.open"));
        assert!(gateway_allows("agent.keys", true));
        assert!(!gateway_allows("agent.keys", false));
        assert!(!gateway_allows("pane.send_input", true));
        assert!(!gateway_allows("uhp.token.list", true));
        assert!(!gateway_allows("uhp.token.list", false));
        assert!(reveals_secrets("module.settings.get"));
        assert!(!reveals_secrets("module.settings.list"));
        assert!(!gateway_allows("module.settings.get", false));
        assert!(!gateway_allows("module.settings.get", true));
        assert!(gateway_allows("module.settings.list", false));
        assert!(gateway_allows("module.settings.list", true));
    }
}
