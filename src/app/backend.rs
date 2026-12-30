//! Application adapter for UHP's `terminal.backend.*` method namespace.

use super::*;
use crate::terminal::backend::{
    self, BackendError, CaptureMode, DispatchEvidence, TerminalRuntime,
};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

type BackendResult = Result<Value, BackendError>;

pub(crate) struct BackendRevisionWait {
    request_id: String,
    after_revision: u64,
    needle: Option<String>,
    reply: Sender<String>,
    deadline: Instant,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProcessState {
    Alive,
    Gone,
    Unknown,
}

impl App {
    pub(super) fn register_backend_terminal(&mut self, pane_id: PaneId) {
        let Some(runtime) = self
            .panes
            .get(&pane_id)
            .and_then(crate::terminal::pty::Pane::terminal_runtime)
        else {
            return;
        };
        if self.backend_terminal_index.get(&runtime.terminal_id) == Some(&pane_id) {
            return;
        }
        self.backend_published_revisions.remove(&pane_id);
        self.backend_terminal_index
            .insert(runtime.terminal_id, pane_id);
        self.emit_backend_terminal_event(pane_id, "terminal.created", json!({}));
    }

    pub(super) fn emit_backend_lifecycle_from_pane_event(&mut self, name: &str, data: &Value) {
        let Some(pane_id) = data
            .get("pane")
            .and_then(Value::as_str)
            .and_then(|pane| pane.parse::<u32>().ok())
            .map(PaneId)
        else {
            return;
        };
        let terminal_event = match name {
            "pane.created" => {
                // Deferred panes normally have no runtime yet.
                // They register after their worker reports `PtyReady`.
                self.register_backend_terminal(pane_id);
                return;
            }
            "pane.moved" => "terminal.moved",
            _ => return,
        };
        self.emit_backend_terminal_event(pane_id, terminal_event, json!({}));
    }

    pub(super) fn emit_backend_terminal_event(&self, pane_id: PaneId, event: &str, extra: Value) {
        let Some(pane) = self.panes.get(&pane_id) else {
            return;
        };
        let Some(runtime) = pane.terminal_runtime() else {
            return;
        };
        let location = self.pane_location(pane_id);
        crate::ipc::api::publish_event(
            &self.events,
            event,
            json!({
                "server_generation":self.backend_server_generation,
                "terminal_id":runtime.terminal_id,
                "pane_id":pane_id.0.to_string(),
                "content_revision":pane.content_revision(),
                "workspace":location.map(|location| location.0 + 1),
                "tab":location.map(|location| location.1 + 1),
                "detail":extra,
            }),
        );
    }

    pub(super) fn backend_output_changed(&mut self, pane_id: PaneId) {
        self.check_backend_revision_waits(pane_id);
        let Some(revision) = self.panes.get(&pane_id).map(Pane::content_revision) else {
            return;
        };
        if self.backend_published_revisions.get(&pane_id) == Some(&revision) {
            return;
        }
        self.backend_published_revisions.insert(pane_id, revision);
        self.emit_backend_terminal_event(pane_id, "terminal.output_ready", json!({}));
    }

    pub(super) fn is_terminal_backend_method(method: &str) -> bool {
        method.starts_with("terminal.backend.")
    }

    pub(super) fn handle_terminal_backend(&mut self, req: &ApiRequest) -> String {
        let input = matches!(
            req.method.as_str(),
            "terminal.backend.type_literal"
                | "terminal.backend.paste_text"
                | "terminal.backend.submit_text"
                | "terminal.backend.send_key"
        );
        let target = input
            .then(|| self.resolve_backend_runtime(&req.params, true).ok())
            .flatten();
        let result = self.dispatch_terminal_backend(&req.method, &req.params);
        if input {
            // Input written to a pane can change files, like typing.
            self.note_pane_input(&result, target);
        }

        match result {
            Ok(result) => json!({"id":req.id,"result":result}).to_string(),
            Err(error) => error.envelope(&req.id),
        }
    }

    fn dispatch_terminal_backend(&mut self, method: &str, params: &Value) -> BackendResult {
        match method {
            "terminal.backend.inventory" => self.backend_inventory(params),
            "terminal.backend.snapshot" => self.backend_snapshot(params),
            "terminal.backend.validate" => self.backend_validate(params),
            "terminal.backend.processes" => self.backend_processes(params),
            "terminal.backend.capture" => Err(BackendError::read(
                "internal",
                "capture must be dispatched through its bounded worker",
            )),
            "terminal.backend.type_literal" => self.backend_type_literal(params),
            "terminal.backend.paste_text" => self.backend_paste_text(params),
            "terminal.backend.submit_text" => self.backend_submit_text(params),
            "terminal.backend.send_key" => self.backend_send_key(params),
            "terminal.backend.set_title" => self.backend_set_title(params),
            "terminal.backend.notify" => self.backend_notify(params),
            "terminal.backend.create" => Err(BackendError::mutation(
                "internal",
                "create must be dispatched through its spawn worker",
                DispatchEvidence::NotStarted,
            )),
            "terminal.backend.close" => self.backend_close(params),
            "terminal.backend.wait_change" | "terminal.backend.wait_output" => {
                Err(BackendError::read(
                    "internal",
                    "wait must be dispatched through the event-driven waiter",
                ))
            }
            _ => Err(BackendError::read(
                "invalid_request",
                "unknown terminal backend method",
            )),
        }
    }

    fn backend_inventory(&self, params: &Value) -> BackendResult {
        backend::reject_unknown_fields(params, &[])?;
        let mut located = Vec::new();
        for (workspace_index, workspace) in self.workspaces.iter().enumerate() {
            for (tab_index, tab) in workspace.tabs.iter().enumerate() {
                if tab.is_git() || tab.is_orch() || tab.is_mission() {
                    continue;
                }
                for pane_id in tab.layout.leaves() {
                    let Some(pane) = self.panes.get(&pane_id) else {
                        continue;
                    };
                    let Some(runtime) = pane.terminal_runtime() else {
                        continue;
                    };
                    located.push((workspace_index, tab_index, pane_id, runtime));
                }
            }
        }
        located.sort_by_key(|(workspace, tab, pane, _)| (*workspace, *tab, pane.0));

        let mut terminals = Vec::new();
        let mut estimated_bytes = 128usize;
        let mut truncated = located.len() > backend::MAX_INVENTORY_TERMINALS;
        for (workspace_index, tab_index, pane_id, runtime) in
            located.into_iter().take(backend::MAX_INVENTORY_TERMINALS)
        {
            let workspace = &self.workspaces[workspace_index];
            let tab = &workspace.tabs[tab_index];
            let pane = &self.panes[&pane_id];
            let terminal = json!({
                "terminal_id":runtime.terminal_id,
                "pane_id":pane_id.0.to_string(),
                "workspace":{
                    "index":workspace_index + 1,
                    "name":bounded_text(&workspace.name, 256),
                    "root":bounded_text(&workspace.cwd.display().to_string(), backend::MAX_CWD_BYTES),
                },
                "tab":{
                    "index":tab_index + 1,
                    "name":tab.name.as_deref().map(|name| bounded_text(name, 256)),
                },
                "cwd":bounded_text(&pane.cwd.display().to_string(), backend::MAX_CWD_BYTES),
                "root_process":{
                    "pid":runtime.pid,
                    "start_marker":runtime.start_marker,
                },
                "content_revision":pane.content_revision(),
                "terminal_title":pane.engine.lock().ok().and_then(|engine| engine.title()).map(|title| bounded_text(&title, backend::MAX_TITLE_BYTES)),
                "label":self.backend_labels.get(&pane_id).map(|label| bounded_text(label, backend::MAX_TITLE_BYTES)),
                "restore":!self.backend_non_restorable.contains(&pane_id),
            });
            let entry_bytes = serde_json::to_vec(&terminal)
                .map_err(|_| BackendError::read("internal", "inventory serialization failed"))?
                .len();
            if estimated_bytes
                .saturating_add(entry_bytes)
                .saturating_add(256)
                >= backend::MAX_FRAME_BYTES
            {
                truncated = true;
                break;
            }
            estimated_bytes = estimated_bytes.saturating_add(entry_bytes + 1);
            terminals.push(terminal);
        }
        Ok(json!({
            "type":"terminal_backend_inventory",
            "server_generation":self.backend_server_generation,
            "terminals":terminals,
            "truncated":truncated,
        }))
    }

    fn backend_snapshot(&self, params: &Value) -> BackendResult {
        backend::reject_unknown_fields(params, &[])?;
        let inventory = self.backend_inventory(&json!({}))?;
        Ok(json!({
            "type":"terminal_backend_snapshot",
            "server_generation":self.backend_server_generation,
            "event_sequence":crate::ipc::api::current_sequence(&self.events),
            "terminals":inventory["terminals"],
            "truncated":inventory["truncated"],
        }))
    }

    fn backend_validate(&self, params: &Value) -> BackendResult {
        backend::reject_unknown_fields(
            params,
            &[
                "server_generation",
                "terminal_id",
                "pane_id",
                "expected_root",
            ],
        )?;
        self.validate_server(params, false)?;
        let terminal_id = locator_string(params, "terminal_id", false)?;
        let requested_route = locator_pane(params, false)?;
        let Some(current_route) = self.backend_terminal_index.get(terminal_id).copied() else {
            return Ok(validation_json("gone"));
        };
        if current_route != requested_route {
            return Err(
                BackendError::read("stale_route", "terminal moved to another pane route")
                    .with_metadata(json!({"pane_id":current_route.0.to_string()})),
            );
        }
        let Some(runtime) = self
            .panes
            .get(&current_route)
            .and_then(crate::terminal::pty::Pane::terminal_runtime)
        else {
            return Ok(validation_json("gone"));
        };
        if runtime.terminal_id != terminal_id {
            return Ok(validation_json("gone"));
        }
        validate_expected_root(params, &runtime, false)?;
        Ok(validation_json(match process_state(&runtime) {
            ProcessState::Alive => "alive",
            ProcessState::Gone => "gone",
            ProcessState::Unknown => "unknown",
        }))
    }

    fn backend_processes(&mut self, params: &Value) -> BackendResult {
        backend::reject_unknown_fields(
            params,
            &[
                "server_generation",
                "terminal_id",
                "pane_id",
                "expected_root",
            ],
        )?;
        let pane_id = self.resolve_backend_runtime(params, false)?;
        self.request_proc_scan_if_stale(pane_id);
        let process = self.pane_processes(pane_id);
        Ok(json!({
            "type":"terminal_backend_processes",
            "server_generation":self.backend_server_generation,
            "terminal_id":process["terminal_id"],
            "pane_id":pane_id.0.to_string(),
            "root_process":process["root_process"],
            "scan":process["scan"],
            "executables":process["executables"],
            "arguments_exposed":false,
        }))
    }

    fn backend_type_literal(&self, params: &Value) -> BackendResult {
        reject_mutation_fields(
            params,
            &[
                "server_generation",
                "terminal_id",
                "pane_id",
                "expected_root",
                "text",
            ],
        )?;
        let pane_id = self.resolve_backend_runtime(params, true)?;
        let text = required_bounded_string(params, "text", backend::MAX_INPUT_BYTES, true)?;
        self.panes[&pane_id]
            .try_send(text.as_bytes())
            .map_err(|message| mutation_error("send_failed", message))?;
        Ok(queued_action_json())
    }

    fn backend_paste_text(&self, params: &Value) -> BackendResult {
        reject_mutation_fields(
            params,
            &[
                "server_generation",
                "terminal_id",
                "pane_id",
                "expected_root",
                "text",
            ],
        )?;
        let pane_id = self.resolve_backend_runtime(params, true)?;
        let text = required_bounded_string(params, "text", backend::MAX_INPUT_BYTES, true)?;
        self.panes[&pane_id]
            .try_send_paste(text)
            .map_err(|message| mutation_error("send_failed", message))?;
        Ok(queued_action_json())
    }

    fn backend_submit_text(&self, params: &Value) -> BackendResult {
        reject_mutation_fields(
            params,
            &[
                "server_generation",
                "terminal_id",
                "pane_id",
                "expected_root",
                "text",
            ],
        )?;
        let pane_id = self.resolve_backend_runtime(params, true)?;
        let text = required_bounded_string(params, "text", backend::MAX_INPUT_BYTES, true)?;
        self.panes[&pane_id]
            .try_submit_text(text)
            .map_err(|message| mutation_error("send_failed", message))?;
        Ok(queued_action_json())
    }

    fn backend_send_key(&self, params: &Value) -> BackendResult {
        reject_mutation_fields(
            params,
            &[
                "server_generation",
                "terminal_id",
                "pane_id",
                "expected_root",
                "key",
            ],
        )?;
        let pane_id = self.resolve_backend_runtime(params, true)?;
        let key = required_bounded_string(params, "key", 32, true)?;
        let pane = &self.panes[&pane_id];
        let modes = pane.key_encoding_modes();
        let bytes = backend_key_bytes(
            key,
            modes.application_cursor,
            modes.protocol,
            self.config.shift_enter_bytes(),
        )
        .ok_or_else(|| {
            BackendError::mutation(
                "invalid_params",
                "unsupported logical key",
                DispatchEvidence::Rejected,
            )
        })?;
        pane.try_send(&bytes)
            .map_err(|message| mutation_error("send_failed", message))?;
        Ok(queued_action_json())
    }

    fn backend_set_title(&mut self, params: &Value) -> BackendResult {
        reject_mutation_fields(
            params,
            &[
                "server_generation",
                "terminal_id",
                "pane_id",
                "expected_root",
                "title",
            ],
        )?;
        let pane_id = self.resolve_backend_runtime(params, true)?;
        let title = required_display_string(params, "title", backend::MAX_TITLE_BYTES)?;
        if title.is_empty() {
            self.backend_labels.remove(&pane_id);
        } else {
            self.backend_labels.insert(pane_id, title.to_string());
        }
        self.session_dirty = true;
        self.emit_backend_terminal_event(
            pane_id,
            "terminal.metadata_changed",
            json!({"label":title}),
        );
        Ok(executed_action_json())
    }

    fn backend_notify(&mut self, params: &Value) -> BackendResult {
        reject_mutation_fields(
            params,
            &[
                "server_generation",
                "terminal_id",
                "pane_id",
                "expected_root",
                "title",
                "body",
            ],
        )?;
        let pane_id = self.resolve_backend_runtime(params, true)?;
        let title =
            required_display_string(params, "title", backend::MAX_NOTIFICATION_TITLE_BYTES)?;
        let body = required_display_string(params, "body", backend::MAX_NOTIFICATION_BODY_BYTES)?;
        let terminal_id = self.panes[&pane_id]
            .terminal_runtime()
            .map(|runtime| runtime.terminal_id)
            .ok_or_else(|| mutation_error("terminal_not_ready", "terminal is not ready"))?;
        let text = if body.is_empty() {
            title.to_string()
        } else if title.is_empty() {
            body.to_string()
        } else {
            format!("{title}: {body}")
        };
        let owner = format!("terminal-backend-{terminal_id}");
        self.bar
            .allow_push(&owner, Instant::now())
            .map_err(|_| mutation_error("send_failed", "notification rate limit exceeded"))?;
        let notification = crate::bar::NotificationPush {
            owner: Some(owner),
            text: bounded_text(&text, crate::bar::MAX_TEXT_BYTES),
            level: crate::bar::NotificationLevel::Info,
            ttl_ms: 4_000,
            action: None,
            value: None,
            dedupe_key: Some(terminal_id),
        };
        self.bar
            .push_notification(notification, Instant::now())
            .map_err(|_| mutation_error("send_failed", "notification was rejected"))?;
        Ok(executed_action_json())
    }

    fn backend_close(&mut self, params: &Value) -> BackendResult {
        reject_mutation_fields(
            params,
            &[
                "server_generation",
                "terminal_id",
                "pane_id",
                "expected_root",
            ],
        )?;
        let pane_id = self.resolve_backend_runtime(params, true)?;
        self.close_pane(pane_id);
        if self.panes.contains_key(&pane_id) {
            return Err(mutation_error(
                "close_failed",
                "could not durably forget the resumed program",
            ));
        }
        Ok(executed_action_json())
    }

    fn validate_server(&self, params: &Value, mutation: bool) -> Result<(), BackendError> {
        let generation = locator_string(params, "server_generation", mutation)?;
        if generation != self.backend_server_generation {
            return Err(if mutation {
                BackendError::mutation(
                    "stale_server",
                    "server generation does not match",
                    DispatchEvidence::Rejected,
                )
            } else {
                BackendError::read("stale_server", "server generation does not match")
            });
        }
        Ok(())
    }

    fn resolve_backend_runtime(
        &self,
        params: &Value,
        mutation: bool,
    ) -> Result<PaneId, BackendError> {
        self.validate_server(params, mutation)?;
        let terminal_id = locator_string(params, "terminal_id", mutation)?;
        let requested_route = locator_pane(params, mutation)?;
        let current_route = self
            .backend_terminal_index
            .get(terminal_id)
            .copied()
            .ok_or_else(|| {
                identity_error(
                    "stale_terminal",
                    "terminal identity no longer exists",
                    mutation,
                )
            })?;
        if current_route != requested_route {
            return Err(identity_error(
                "stale_route",
                "terminal identity no longer matches the pane route",
                mutation,
            ));
        }
        let runtime = self
            .panes
            .get(&current_route)
            .and_then(crate::terminal::pty::Pane::terminal_runtime)
            .ok_or_else(|| {
                identity_error("terminal_not_ready", "terminal is not ready", mutation)
            })?;
        if runtime.terminal_id != terminal_id {
            return Err(identity_error(
                "stale_terminal",
                "terminal identity no longer exists",
                mutation,
            ));
        }
        validate_expected_root(params, &runtime, mutation)?;
        match process_state(&runtime) {
            ProcessState::Alive => Ok(current_route),
            ProcessState::Gone => Err(identity_error(
                "terminal_gone",
                "terminal root process no longer exists",
                mutation,
            )),
            ProcessState::Unknown => Err(identity_error(
                "process_mismatch",
                "terminal process lifetime cannot be verified",
                mutation,
            )),
        }
    }

    pub(super) fn workspace_delete_pending(&self, workspace_index: usize) -> bool {
        let workspace = &self.workspaces[workspace_index];
        self.worktree_deletes_inflight.values().any(|pending| {
            pending.contains(&workspace.cwd, None)
                || workspace
                    .worktree
                    .as_ref()
                    .and_then(|membership| membership.directory_identity)
                    == Some(pending.identity)
        })
    }

    pub(super) fn backend_create_preflight(
        &self,
        cwd: &Path,
        placement: &backend::CreatePlacement,
    ) -> Result<(), BackendError> {
        let deleting = || {
            BackendError::mutation(
                "create_failed",
                "worktree deletion is still pending",
                DispatchEvidence::NotStarted,
            )
        };
        if self.worktree_delete_pending_for(cwd, Some(cwd)) {
            return Err(deleting());
        }
        if let backend::CreatePlacement::Sibling(locator) = placement {
            let params = json!({
                "server_generation":locator.server_generation,
                "terminal_id":locator.terminal_id,
                "pane_id":locator.pane_id,
            });
            let target = self
                .resolve_backend_runtime(&params, true)
                .map_err(|error| {
                    BackendError::mutation(error.code, error.message, DispatchEvidence::NotStarted)
                })?;
            let (workspace_index, _) = self.pane_location(target).ok_or_else(|| {
                BackendError::mutation(
                    "stale_route",
                    "sibling terminal no longer has a pane location",
                    DispatchEvidence::NotStarted,
                )
            })?;
            if self.workspace_delete_pending(workspace_index) {
                return Err(deleting());
            }
        }
        Ok(())
    }

    pub(super) fn start_backend_create(&mut self, req: ApiRequest) {
        let parsed = (|| -> Result<_, BackendError> {
            reject_mutation_fields(
                &req.params,
                &["cwd", "command", "label", "placement", "focus", "restore"],
            )?;
            let cwd = required_bounded_string(&req.params, "cwd", backend::MAX_CWD_BYTES, true)?;
            if cwd.contains('\0') || !std::path::Path::new(cwd).is_absolute() {
                return Err(BackendError::mutation(
                    "invalid_params",
                    "cwd must be an absolute path without NUL bytes",
                    DispatchEvidence::NotStarted,
                ));
            }
            let focus = req
                .params
                .get("focus")
                .and_then(Value::as_bool)
                .ok_or_else(|| {
                    BackendError::mutation(
                        "invalid_params",
                        "focus must be a boolean",
                        DispatchEvidence::NotStarted,
                    )
                })?;
            let restore_explicit = req.params.get("restore").is_some();
            let restore = match req.params.get("restore") {
                None => true,
                Some(Value::Bool(restore)) => *restore,
                _ => {
                    return Err(BackendError::mutation(
                        "invalid_params",
                        "restore must be a boolean",
                        DispatchEvidence::NotStarted,
                    ))
                }
            };
            let label = match req.params.get("label") {
                None | Some(Value::Null) => None,
                Some(Value::String(label))
                    if label.len() <= backend::MAX_TITLE_BYTES
                        && !label.chars().any(char::is_control) =>
                {
                    (!label.is_empty()).then(|| label.clone())
                }
                _ => {
                    return Err(BackendError::mutation(
                        "invalid_params",
                        "label is invalid or exceeds the v1 limit",
                        DispatchEvidence::NotStarted,
                    ))
                }
            };
            let command = match req.params.get("command") {
                None | Some(Value::Null) => None,
                Some(Value::Array(arguments))
                    if !arguments.is_empty() && arguments.len() <= backend::MAX_COMMAND_ARGS =>
                {
                    let mut total = 0usize;
                    let mut parsed = Vec::with_capacity(arguments.len());
                    for argument in arguments {
                        let argument = argument.as_str().ok_or_else(|| {
                            BackendError::mutation(
                                "invalid_params",
                                "command arguments must be strings",
                                DispatchEvidence::NotStarted,
                            )
                        })?;
                        if argument.len() > backend::MAX_COMMAND_ARG_BYTES
                            || argument.contains('\0')
                        {
                            return Err(BackendError::mutation(
                                "invalid_params",
                                "command argument is invalid or exceeds the v1 limit",
                                DispatchEvidence::NotStarted,
                            ));
                        }
                        total = total.saturating_add(argument.len());
                        parsed.push(argument.to_string());
                    }
                    if total > backend::MAX_COMMAND_BYTES {
                        return Err(BackendError::mutation(
                            "invalid_params",
                            "command exceeds the v1 byte limit",
                            DispatchEvidence::NotStarted,
                        ));
                    }
                    Some(parsed)
                }
                _ => {
                    return Err(BackendError::mutation(
                        "invalid_params",
                        "command must be a non-empty bounded string array",
                        DispatchEvidence::NotStarted,
                    ))
                }
            };
            let placement = req
                .params
                .get("placement")
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    BackendError::mutation(
                        "invalid_params",
                        "placement is required",
                        DispatchEvidence::NotStarted,
                    )
                })?;
            let placement_kind = placement.get("kind").and_then(Value::as_str);
            let placement = match placement_kind {
                Some("workspace") => {
                    if placement.keys().any(|key| key != "kind") {
                        return Err(BackendError::mutation(
                            "invalid_params",
                            "workspace placement contains an unknown field",
                            DispatchEvidence::NotStarted,
                        ));
                    }
                    backend::CreatePlacement::Workspace
                }
                Some("sibling") => {
                    if placement
                        .keys()
                        .any(|key| !matches!(key.as_str(), "kind" | "of_terminal"))
                    {
                        return Err(BackendError::mutation(
                            "invalid_params",
                            "sibling placement contains an unknown field",
                            DispatchEvidence::NotStarted,
                        ));
                    }
                    let of_terminal = placement.get("of_terminal").ok_or_else(|| {
                        BackendError::mutation(
                            "invalid_params",
                            "sibling placement requires of_terminal",
                            DispatchEvidence::NotStarted,
                        )
                    })?;
                    reject_mutation_fields(
                        of_terminal,
                        &[
                            "server_generation",
                            "terminal_id",
                            "pane_id",
                            "expected_root",
                        ],
                    )?;
                    self.resolve_backend_runtime(of_terminal, true)?;
                    backend::CreatePlacement::Sibling(backend::RuntimeLocator {
                        server_generation: locator_string(of_terminal, "server_generation", true)?
                            .to_string(),
                        terminal_id: locator_string(of_terminal, "terminal_id", true)?.to_string(),
                        pane_id: locator_pane(of_terminal, true)?.0.to_string(),
                    })
                }
                _ => {
                    return Err(BackendError::mutation(
                        "unsupported_capability",
                        "unsupported create placement",
                        DispatchEvidence::NotStarted,
                    ))
                }
            };
            Ok((
                PathBuf::from(cwd),
                command,
                backend::CreateCommit {
                    placement,
                    focus,
                    label,
                    restore,
                    restore_explicit,
                },
            ))
        })();

        let (cwd, command, commit) = match parsed {
            Ok(parsed) => parsed,
            Err(error) => {
                let _ = req.reply.send(error.envelope(&req.id));
                return;
            }
        };
        let pane_id = PaneId::alloc();
        let shell = crate::platform::resolve_shell(&self.config.shell);
        let history_budget = self.config.scrollback_bytes();
        let appearance = self.pane_appearance;
        let host_draw = self.host_draw.clone();
        let kitty_pipeline = self.kitty_pipeline.clone();
        let runtime_cells = self.runtime_cells.clone();
        let app_tx = self.app_tx.clone();
        let event_tx = self.app_tx.clone();
        let pending_deletes = self
            .worktree_deletes_inflight
            .values()
            .cloned()
            .collect::<Vec<_>>();
        std::thread::spawn(move || {
            crate::terminal::kitty_graphics::install_host_draw(host_draw);
            crate::terminal::kitty_graphics::install_kitty_pipeline(kitty_pipeline);
            crate::terminal::kitty_graphics::install_runtime_source(runtime_cells);
            let canonical = std::fs::canonicalize(&cwd)
                .map_err(|_| "cwd does not exist or cannot be resolved".to_string())
                .and_then(|resolved| {
                    if !resolved.is_dir() {
                        Err("cwd is not a directory".to_string())
                    } else if pending_deletes
                        .iter()
                        .any(|pending| pending.contains(&cwd, Some(&resolved)))
                    {
                        Err("worktree deletion is still pending".to_string())
                    } else {
                        Ok(resolved)
                    }
                });
            let (resolved_cwd, branch, worktree, result) = match canonical {
                Ok(resolved_cwd) => {
                    let branch = git_branch(&resolved_cwd);
                    let worktree = worktree_membership(&resolved_cwd);
                    let (preflight_tx, preflight_rx) = std::sync::mpsc::channel();
                    let preflight = event_tx
                        .send(AppEvent::BackendCreatePreflight {
                            cwd: resolved_cwd.clone(),
                            placement: commit.placement.clone(),
                            reply: preflight_tx,
                        })
                        .map_err(|_| "application event loop is unavailable".to_string())
                        .and_then(|_| {
                            preflight_rx
                                .recv_timeout(Duration::from_secs(10))
                                .map_err(|_| "backend create preflight timed out".to_string())?
                                .map_err(|error| error.message)
                        });
                    let result = preflight.and_then(|()| {
                        match command.as_ref() {
                            Some(command) => crate::terminal::pty::Pane::spawn_command(
                                pane_id,
                                80,
                                24,
                                resolved_cwd.clone(),
                                app_tx,
                                command,
                                &[],
                                history_budget,
                                appearance,
                            ),
                            None => crate::terminal::pty::Pane::spawn(
                                pane_id,
                                80,
                                24,
                                resolved_cwd.clone(),
                                app_tx,
                                None,
                                &shell,
                                history_budget,
                                appearance,
                            ),
                        }
                        .map_err(|_| "PTY or root process failed to start".to_string())
                    });
                    (resolved_cwd, branch, worktree, result)
                }
                Err(error) => (cwd, None, None, Err(error)),
            };
            let _ = event_tx.send(AppEvent::BackendCreateReady {
                id: req.id,
                reply: req.reply,
                pane_id,
                cwd: resolved_cwd,
                branch,
                worktree,
                commit,
                result,
            });
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish_backend_create(
        &mut self,
        request_id: String,
        reply: std::sync::mpsc::Sender<String>,
        pane_id: PaneId,
        cwd: PathBuf,
        branch: Option<String>,
        worktree: Option<crate::git::WorktreeMembership>,
        commit: backend::CreateCommit,
        result: Result<crate::terminal::pty::Pane, String>,
    ) {
        let fail = |error: BackendError| {
            let _ = reply.send(error.envelope(&request_id));
        };
        // A deletion may begin between preflight and spawn. A successfully
        // spawned but discarded pane must never claim it was not started.
        if let Err(error) = self.backend_create_preflight(&cwd, &commit.placement) {
            fail(BackendError::mutation(
                error.code,
                error.message,
                if result.is_ok() {
                    DispatchEvidence::Started
                } else {
                    DispatchEvidence::NotStarted
                },
            ));
            return;
        }
        let pane = match result {
            Ok(pane) => pane,
            Err(_) => {
                fail(BackendError::mutation(
                    "create_failed",
                    "terminal failed to start",
                    DispatchEvidence::NotStarted,
                ));
                return;
            }
        };
        let Some(runtime) = pane.terminal_runtime() else {
            fail(BackendError::mutation(
                "create_failed",
                "terminal did not publish a complete runtime",
                DispatchEvidence::NotStarted,
            ));
            return;
        };
        if pane.child_exited() || process_state(&runtime) != ProcessState::Alive {
            fail(BackendError::mutation(
                "create_failed",
                "terminal exited before creation completed",
                DispatchEvidence::NotStarted,
            ));
            return;
        }

        let mut created_workspace = None;
        let location = match &commit.placement {
            backend::CreatePlacement::Workspace => {
                let workspace_index = self
                    .workspaces
                    .iter()
                    .position(|workspace| crate::platform::same_path(&workspace.cwd, &cwd))
                    .unwrap_or_else(|| {
                        self.workspaces.push(Workspace {
                            id: crate::ids::public_id("workspace"),
                            name: ws_name(&cwd),
                            cwd: cwd.clone(),
                            branch,
                            git_ahead_behind: None,
                            worktree,
                            tabs: Vec::new(),
                            active_tab: 0,
                            pinned: false,
                        });
                        let index = self.workspaces.len() - 1;
                        created_workspace = Some(index);
                        index
                    });
                let workspace = &mut self.workspaces[workspace_index];
                workspace.tabs.push(Tab::panes(TileLayout::new(pane_id)));
                let tab_index = workspace.tabs.len() - 1;
                if self.workspaces.len() == 1 {
                    self.active_ws = 0;
                }
                if commit.focus {
                    self.active_ws = workspace_index;
                    self.workspaces[workspace_index].active_tab = tab_index;
                }
                (workspace_index, tab_index)
            }
            backend::CreatePlacement::Sibling(locator) => {
                let params = json!({
                    "server_generation":locator.server_generation,
                    "terminal_id":locator.terminal_id,
                    "pane_id":locator.pane_id,
                });
                let target = match self.resolve_backend_runtime(&params, true) {
                    Ok(target) => target,
                    Err(error) => {
                        fail(error);
                        return;
                    }
                };
                let Some((workspace_index, tab_index)) = self.pane_location(target) else {
                    fail(BackendError::mutation(
                        "stale_route",
                        "sibling terminal no longer has a pane location",
                        DispatchEvidence::Rejected,
                    ));
                    return;
                };
                if self.workspace_delete_pending(workspace_index) {
                    fail(BackendError::mutation(
                        "create_failed",
                        "worktree deletion is still pending",
                        DispatchEvidence::Started,
                    ));
                    return;
                }
                let layout = &mut self.workspaces[workspace_index].tabs[tab_index].layout;
                let previous_focus = layout.focus;
                layout.focus = target;
                layout.split_focused(Axis::Col, pane_id);
                if commit.focus {
                    self.active_ws = workspace_index;
                    self.workspaces[workspace_index].active_tab = tab_index;
                } else {
                    layout.focus = previous_focus;
                }
                (workspace_index, tab_index)
            }
        };

        let command = pane.command.clone();
        self.panes.insert(pane_id, pane);
        self.status.insert(pane_id, PaneStatus::new(command));
        let restore = commit.restore;
        let restore_explicit = commit.restore_explicit;
        if let Some(label) = commit.label {
            self.backend_labels.insert(pane_id, label);
        }
        if !restore {
            self.backend_non_restorable.insert(pane_id);
        }
        self.session_dirty = true;
        if let Some(workspace) = created_workspace {
            self.emit_event(
                "workspace.created",
                json!({"workspace":workspace.to_string()}),
            );
        }
        self.emit_event(
            "pane.created",
            json!({"pane":pane_id.0.to_string(),"terminal_id":runtime.terminal_id}),
        );
        self.backend_terminal_index
            .insert(runtime.terminal_id.clone(), pane_id);
        let placement_kind = match commit.placement {
            backend::CreatePlacement::Workspace => "workspace",
            backend::CreatePlacement::Sibling(_) => "sibling",
        };
        let mut result = json!({
            "type":"terminal_backend_created",
            "state":"succeeded",
            "dispatch":"executed",
            "server_generation":self.backend_server_generation,
            "terminal_id":runtime.terminal_id,
            "pane_id":pane_id.0.to_string(),
            "placement":{
                "kind":placement_kind,
                "workspace":location.0 + 1,
                "tab":location.1 + 1,
            },
            "cwd":cwd.display().to_string(),
            "root_process":{
                "pid":runtime.pid,
                "start_marker":runtime.start_marker,
            }
        });
        if restore_explicit {
            result["restore"] = json!(restore);
        }
        let response = json!({"id":request_id,"result":result}).to_string();
        let _ = reply.send(response);
    }

    pub(crate) fn pane_location(&self, pane_id: PaneId) -> Option<(usize, usize)> {
        self.workspaces
            .iter()
            .enumerate()
            .find_map(|(workspace_index, workspace)| {
                workspace
                    .tabs
                    .iter()
                    .position(|tab| tab.layout.contains(pane_id))
                    .map(|tab_index| (workspace_index, tab_index))
            })
    }

    pub(super) fn start_backend_capture(&mut self, req: ApiRequest) {
        let parsed = (|| -> Result<_, BackendError> {
            backend::reject_unknown_fields(
                &req.params,
                &[
                    "server_generation",
                    "terminal_id",
                    "pane_id",
                    "expected_root",
                    "mode",
                    "lines",
                    "ansi",
                ],
            )?;
            let pane_id = self.resolve_backend_runtime(&req.params, false)?;
            let mode = req
                .params
                .get("mode")
                .and_then(Value::as_str)
                .and_then(CaptureMode::parse)
                .ok_or_else(|| BackendError::read("invalid_params", "unsupported capture mode"))?;
            let lines = req
                .params
                .get("lines")
                .and_then(Value::as_u64)
                .filter(|lines| *lines > 0 && *lines <= backend::MAX_CAPTURE_LINES as u64)
                .ok_or_else(|| {
                    BackendError::read("invalid_params", "capture lines are outside the v1 limit")
                })? as usize;
            let ansi = req
                .params
                .get("ansi")
                .and_then(Value::as_bool)
                .ok_or_else(|| BackendError::read("invalid_params", "ansi must be a boolean"))?;
            if ansi && mode == CaptureMode::Detection {
                return Err(BackendError::read(
                    "invalid_params",
                    "detection capture does not support ANSI",
                ));
            }
            let pane = &self.panes[&pane_id];
            let engine = pane.engine.clone();
            let revision = pane.content_revision_handle();
            Ok((engine, revision, mode, lines, ansi))
        })();

        let (engine, revision, mode, lines, ansi) = match parsed {
            Ok(parsed) => parsed,
            Err(error) => {
                let _ = req.reply.send(error.envelope(&req.id));
                return;
            }
        };
        std::thread::spawn(move || {
            let result = engine
                .lock()
                .map(|engine| {
                    let capture =
                        engine.backend_capture(mode, lines, ansi, backend::MAX_CAPTURE_BYTES);
                    let revision = revision.load(std::sync::atomic::Ordering::Acquire);
                    (capture, revision)
                })
                .map_err(|_| BackendError::read("internal", "terminal capture lock failed"));
            let response = match result {
                Ok((capture, content_revision)) => {
                    let bytes = capture.text.len();
                    json!({"id":req.id,"result":{
                        "type":"terminal_backend_capture",
                        "mode":mode.as_str(),
                        "ansi":ansi,
                        "text":capture.text,
                        "lines":capture.lines,
                        "bytes":bytes,
                        "truncated":capture.truncated,
                        "content_revision":content_revision,
                    }})
                    .to_string()
                }
                Err(error) => error.envelope(&req.id),
            };
            let _ = req.reply.send(response);
        });
    }

    /// Validate a live ANSI stream once on the app loop, then return only the
    /// terminal's cloneable engine/revision handles. No observer registry or
    /// per-frame work lives in `App`; an absent stream is literally free.
    pub(super) fn prepare_backend_observe(
        &self,
        params: &Value,
    ) -> Result<backend::ObserveTarget, BackendError> {
        backend::reject_unknown_fields(
            params,
            &[
                "server_generation",
                "terminal_id",
                "pane_id",
                "expected_root",
                "mode",
                "lines",
                "ansi",
                "cursor",
            ],
        )?;
        let pane_id = self.resolve_backend_runtime(params, false)?;
        let mode = match params.get("mode") {
            None => CaptureMode::Visible,
            Some(Value::String(mode)) => CaptureMode::parse(mode).ok_or_else(|| {
                BackendError::read("invalid_params", "mode must be visible or recent_unwrapped")
            })?,
            Some(_) => {
                return Err(BackendError::read(
                    "invalid_params",
                    "mode must be a string",
                ))
            }
        };
        if mode == CaptureMode::Detection {
            return Err(BackendError::read(
                "invalid_params",
                "live streams support visible or recent_unwrapped capture",
            ));
        }
        let lines = match params.get("lines") {
            None => 80,
            Some(value) => value
                .as_u64()
                .ok_or_else(|| BackendError::read("invalid_params", "lines must be an integer"))?,
        };
        if lines == 0 || lines > backend::MAX_OBSERVE_LINES as u64 {
            return Err(BackendError::read(
                "invalid_params",
                format!("lines must be between 1 and {}", backend::MAX_OBSERVE_LINES),
            ));
        }
        let ansi = match params.get("ansi") {
            None => true,
            Some(Value::Bool(value)) => *value,
            Some(_) => {
                return Err(BackendError::read(
                    "invalid_params",
                    "ansi must be a boolean",
                ))
            }
        };
        let cursor = match params.get("cursor") {
            None => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => {
                return Err(BackendError::read(
                    "invalid_params",
                    "cursor must be a boolean",
                ))
            }
        };
        let pane = self
            .panes
            .get(&pane_id)
            .ok_or_else(|| BackendError::read("terminal_gone", "terminal no longer has a pane"))?;
        let runtime = pane.terminal_runtime().ok_or_else(|| {
            BackendError::read("terminal_not_ready", "terminal is still starting")
        })?;
        Ok(backend::ObserveTarget {
            server_generation: self.backend_server_generation.clone(),
            terminal_id: runtime.terminal_id,
            pane_id: pane_id.0.to_string(),
            engine: Arc::clone(&pane.engine),
            content_revision: pane.content_revision_handle(),
            mode,
            lines: lines as usize,
            ansi,
            cursor,
        })
    }

    /// Size one terminal for an API control stream.
    ///
    /// Native render clients keep geometry authority: while one is drawing,
    /// the interactive render sizes every visible pane, so the request is
    /// refused and nothing changes. Without one there is no render to size the
    /// PTY at all, and the stream's viewport stands until a native client
    /// attaches and lays the pane out again.
    pub(crate) fn backend_set_viewport(
        &mut self,
        params: &Value,
        native_geometry: bool,
    ) -> BackendResult {
        reject_mutation_fields(
            params,
            &[
                "server_generation",
                "terminal_id",
                "pane_id",
                "cols",
                "rows",
            ],
        )?;
        let (Some(cols), Some(rows)) = (
            backend::viewport_dimension(params.get("cols"), backend::MAX_VIEWPORT_COLS),
            backend::viewport_dimension(params.get("rows"), backend::MAX_VIEWPORT_ROWS),
        ) else {
            return Err(BackendError::mutation(
                "invalid_params",
                "cols and rows must be integers within the advertised viewport limits",
                DispatchEvidence::NotStarted,
            ));
        };
        let pane_id = self.resolve_backend_runtime(params, true)?;
        if native_geometry {
            return Err(mutation_error(
                "unavailable",
                "a native client owns terminal geometry",
            ));
        }
        let resized = self
            .panes
            .get_mut(&pane_id)
            .is_some_and(|pane| pane.resize(cols, rows));
        if resized {
            // Same bookkeeping as a resize from the interactive render: the
            // child repaints, so detection pauses and stale matches are dropped.
            if let Some(search) = self
                .pane_search
                .as_mut()
                .filter(|search| search.pane == pane_id)
            {
                search.invalidate_matches();
            }
            if let Some(status) = self.status.get_mut(&pane_id) {
                status.last_resize = Some(Instant::now());
                status.force_detect = true;
            }
            // A reflow changes the captured text even when the child stays
            // quiet; publish it so the stream sends a frame at the new size.
            if let Some(pane) = self.panes.get(&pane_id) {
                pane.note_reflow();
            }
            self.backend_output_changed(pane_id);
        }
        Ok(executed_action_json())
    }

    pub(super) fn start_backend_wait(&mut self, req: ApiRequest) {
        let parsed = (|| -> Result<_, BackendError> {
            let output_wait = req.method == "terminal.backend.wait_output";
            let allowed = if output_wait {
                &[
                    "server_generation",
                    "terminal_id",
                    "pane_id",
                    "expected_root",
                    "after_revision",
                    "match",
                    "timeout_ms",
                ][..]
            } else {
                &[
                    "server_generation",
                    "terminal_id",
                    "pane_id",
                    "expected_root",
                    "after_revision",
                    "timeout_ms",
                ][..]
            };
            backend::reject_unknown_fields(&req.params, allowed)?;
            let pane_id = self.resolve_backend_runtime(&req.params, false)?;
            let after_revision = req
                .params
                .get("after_revision")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    BackendError::read("invalid_params", "after_revision must be an integer")
                })?;
            let timeout_ms = req
                .params
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .filter(|timeout| *timeout > 0 && *timeout <= 300_000)
                .ok_or_else(|| {
                    BackendError::read("invalid_params", "timeout_ms must be between 1 and 300000")
                })?;
            let needle = if output_wait {
                let needle = required_bounded_string(&req.params, "match", 4096, false)?;
                if needle.is_empty() {
                    return Err(BackendError::read(
                        "invalid_params",
                        "match must not be empty",
                    ));
                }
                Some(needle.to_string())
            } else {
                None
            };
            Ok((pane_id, after_revision, timeout_ms, needle))
        })();

        let (pane_id, after_revision, timeout_ms, needle) = match parsed {
            Ok(parsed) => parsed,
            Err(error) => {
                let _ = req.reply.send(error.envelope(&req.id));
                return;
            }
        };
        if self.backend_wait_count() >= 1024
            || self
                .backend_revision_waits
                .get(&pane_id)
                .is_some_and(|waits| waits.len() >= 64)
        {
            let _ = req.reply.send(
                BackendError::read("unavailable", "terminal wait capacity is full")
                    .envelope(&req.id),
            );
            return;
        }
        let revision = self.panes[&pane_id].content_revision();
        if revision > after_revision && self.backend_wait_matches(pane_id, needle.as_deref()) {
            let _ = req
                .reply
                .send(backend_wait_response(&req.id, revision, needle.is_some()));
            return;
        }
        self.backend_revision_waits
            .entry(pane_id)
            .or_default()
            .push(BackendRevisionWait {
                request_id: req.id,
                after_revision,
                needle,
                reply: req.reply,
                deadline: Instant::now() + Duration::from_millis(timeout_ms),
            });
        if let Some(pane) = self.panes.get(&pane_id) {
            pane.rearm_pty_notify();
        }
    }

    fn backend_wait_count(&self) -> usize {
        self.backend_revision_waits.values().map(Vec::len).sum()
    }

    fn backend_wait_matches(&self, pane_id: PaneId, needle: Option<&str>) -> bool {
        needle.is_none_or(|needle| self.pane_recent_text(pane_id).contains(needle))
    }

    pub(super) fn check_backend_revision_waits(&mut self, pane_id: PaneId) {
        if !self.backend_revision_waits.contains_key(&pane_id) {
            return;
        }
        let Some(pane) = self.panes.get(&pane_id) else {
            return;
        };
        let revision = pane.content_revision();
        let needs_text = self.backend_revision_waits[&pane_id]
            .iter()
            .any(|wait| wait.needle.is_some() && revision > wait.after_revision);
        let recent = needs_text.then(|| self.pane_recent_text(pane_id));
        let waits = self.backend_revision_waits.get_mut(&pane_id).unwrap();
        waits.retain(|wait| {
            let matched = revision > wait.after_revision
                && wait
                    .needle
                    .as_ref()
                    .is_none_or(|needle| recent.as_ref().is_some_and(|text| text.contains(needle)));
            if matched {
                let _ = wait.reply.send(backend_wait_response(
                    &wait.request_id,
                    revision,
                    wait.needle.is_some(),
                ));
            }
            !matched
        });
        if waits.is_empty() {
            self.backend_revision_waits.remove(&pane_id);
        } else if let Some(pane) = self.panes.get(&pane_id) {
            pane.rearm_pty_notify();
        }
    }

    pub(crate) fn tick_backend_revision_waits(&mut self, now: Instant) {
        if self.backend_revision_waits.is_empty() {
            return;
        }
        if now.duration_since(self.last_backend_wait_scan) >= Duration::from_millis(100) {
            self.last_backend_wait_scan = now;
            let panes: Vec<_> = self.backend_revision_waits.keys().copied().collect();
            for pane in panes {
                self.check_backend_revision_waits(pane);
            }
        }
        for waits in self.backend_revision_waits.values_mut() {
            waits.retain(|wait| {
                if now >= wait.deadline {
                    let _ = wait.reply.send(
                        json!({"id":wait.request_id,"error":{
                            "code":"timeout","message":"terminal wait timed out"
                        }})
                        .to_string(),
                    );
                    false
                } else {
                    true
                }
            });
        }
        self.backend_revision_waits
            .retain(|_, waits| !waits.is_empty());
    }

    pub(crate) fn next_backend_revision_deadline(&self) -> Option<Instant> {
        self.backend_revision_waits
            .values()
            .flatten()
            .map(|wait| wait.deadline)
            .min()
    }

    pub(super) fn cancel_backend_revision_waits(&mut self, pane_id: PaneId) {
        if let Some(waits) = self.backend_revision_waits.remove(&pane_id) {
            for wait in waits {
                let _ = wait.reply.send(
                    BackendError::read("terminal_gone", "terminal closed while waiting")
                        .envelope(&wait.request_id),
                );
            }
        }
    }
}

fn backend_wait_response(request_id: &str, revision: u64, matched_output: bool) -> String {
    json!({"id":request_id,"result":{
        "type":if matched_output { "terminal_backend_output" } else { "terminal_backend_change" },
        "content_revision":revision,
    }})
    .to_string()
}

fn validation_json(state: &str) -> Value {
    json!({"type":"terminal_backend_validation","state":state})
}

fn queued_action_json() -> Value {
    json!({"type":"terminal_backend_action","state":"succeeded","dispatch":"queued"})
}

fn executed_action_json() -> Value {
    json!({"type":"terminal_backend_action","state":"succeeded","dispatch":"executed"})
}

fn reject_mutation_fields(params: &Value, allowed: &[&str]) -> Result<(), BackendError> {
    backend::reject_unknown_fields(params, allowed).map_err(|error| {
        BackendError::mutation(error.code, error.message, DispatchEvidence::NotStarted)
    })
}

fn mutation_error(code: &'static str, message: impl Into<String>) -> BackendError {
    BackendError::mutation(code, message, DispatchEvidence::Rejected)
}

fn identity_error(code: &'static str, message: &'static str, mutation: bool) -> BackendError {
    if mutation {
        mutation_error(code, message)
    } else {
        BackendError::read(code, message)
    }
}

fn locator_string<'a>(
    params: &'a Value,
    field: &'static str,
    mutation: bool,
) -> Result<&'a str, BackendError> {
    let value = params.get(field).and_then(Value::as_str).ok_or_else(|| {
        identity_error("invalid_params", "runtime identity is incomplete", mutation)
    })?;
    if !backend::valid_id(value) {
        return Err(identity_error(
            "invalid_params",
            "runtime identity has an invalid shape",
            mutation,
        ));
    }
    Ok(value)
}

fn locator_pane(params: &Value, mutation: bool) -> Result<PaneId, BackendError> {
    let value = params
        .get("pane_id")
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| identity_error("invalid_params", "pane_id is invalid", mutation))?;
    Ok(PaneId(value))
}

fn validate_expected_root(
    params: &Value,
    runtime: &TerminalRuntime,
    mutation: bool,
) -> Result<(), BackendError> {
    let Some(expected) = params.get("expected_root") else {
        return Ok(());
    };
    let object = expected.as_object().ok_or_else(|| {
        identity_error(
            "invalid_params",
            "expected_root must be an object",
            mutation,
        )
    })?;
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "pid" | "start_marker"))
    {
        return Err(identity_error(
            "invalid_params",
            "expected_root contains an unknown field",
            mutation,
        ));
    }
    let pid = object
        .get("pid")
        .and_then(Value::as_u64)
        .filter(|pid| *pid > 0 && *pid <= u32::MAX as u64)
        .ok_or_else(|| {
            identity_error("invalid_params", "expected root PID is invalid", mutation)
        })?;
    if pid as u32 != runtime.pid {
        return Err(identity_error(
            "process_mismatch",
            "expected root process does not match",
            mutation,
        ));
    }
    if let Some(expected_marker) = object
        .get("start_marker")
        .filter(|marker| !marker.is_null())
    {
        let expected_marker = expected_marker.as_str().ok_or_else(|| {
            identity_error(
                "invalid_params",
                "expected start marker is invalid",
                mutation,
            )
        })?;
        if expected_marker.len() > 256 || expected_marker.chars().any(char::is_control) {
            return Err(identity_error(
                "invalid_params",
                "expected start marker is invalid",
                mutation,
            ));
        }
        if runtime.start_marker.as_deref() != Some(expected_marker) {
            return Err(identity_error(
                "process_mismatch",
                "expected root process does not match",
                mutation,
            ));
        }
    }
    Ok(())
}

fn process_state(runtime: &TerminalRuntime) -> ProcessState {
    match (
        runtime.start_marker.as_deref(),
        crate::platform::process_start_marker(runtime.pid),
    ) {
        (Some(expected), Some(current)) if expected == current => ProcessState::Alive,
        (Some(_), Some(_)) | (Some(_), None) => ProcessState::Gone,
        (None, _) => ProcessState::Unknown,
    }
}

fn required_bounded_string<'a>(
    params: &'a Value,
    field: &'static str,
    max_bytes: usize,
    mutation: bool,
) -> Result<&'a str, BackendError> {
    let value = params.get(field).and_then(Value::as_str).ok_or_else(|| {
        identity_error("invalid_params", "required text field is missing", mutation)
    })?;
    if value.len() > max_bytes {
        return Err(identity_error(
            if field == "text" {
                "input_too_large"
            } else {
                "invalid_params"
            },
            "text field exceeds the protocol limit",
            mutation,
        ));
    }
    Ok(value)
}

fn required_display_string<'a>(
    params: &'a Value,
    field: &'static str,
    max_bytes: usize,
) -> Result<&'a str, BackendError> {
    let value = required_bounded_string(params, field, max_bytes, true)?;
    if value.chars().any(char::is_control) {
        return Err(BackendError::mutation(
            "invalid_params",
            "display text contains a control character",
            DispatchEvidence::NotStarted,
        ));
    }
    Ok(value)
}

pub(super) fn bounded_text(text: &str, max_bytes: usize) -> String {
    let mut end = text.len().min(max_bytes);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end]
        .chars()
        .filter(|character| !character.is_control())
        .collect()
}

fn backend_key_bytes(
    key: &str,
    application_cursor: bool,
    protocol: crate::terminal::keyboard::KeyboardProtocol,
    newline: &[u8],
) -> Option<Vec<u8>> {
    let event = backend::control_key(key)?;
    let mut bytes =
        super::input::encode_key_with_modes(&event, newline, application_cursor, protocol)?;
    // A logical stream key is a complete tap, not a held physical key. Apps
    // requesting Kitty event types must not be left with a pressed key forever.
    if protocol.reports_event_types() {
        let release = KeyEvent::new_with_kind(event.code, event.modifiers, KeyEventKind::Release);
        if let Some(released) =
            super::input::encode_key_with_modes(&release, newline, application_cursor, protocol)
        {
            bytes.extend(released);
        }
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_create_restore_policy_requires_a_boolean() {
        let _env = crate::persist::test_env("backend-create-restore-type");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let (reply, response) = std::sync::mpsc::channel();
        app.start_backend_create(ApiRequest {
            id: "create-restore-type".into(),
            method: "terminal.backend.create".into(),
            params: json!({
                "cwd": std::env::current_dir().unwrap(),
                "placement": {"kind": "workspace"},
                "focus": false,
                "restore": "false",
            }),
            reply,
        });

        let response: Value = serde_json::from_str(
            &response
                .recv_timeout(Duration::from_secs(2))
                .expect("invalid request replies synchronously"),
        )
        .unwrap();
        assert_eq!(response["error"]["code"], "invalid_params");
        assert_eq!(response["error"]["dispatch"], "not_started");
    }

    #[cfg(unix)]
    #[test]
    fn backend_worker_uses_current_geometry_and_kitty_setting_before_app_accept() {
        let _env = crate::persist::test_env("backend-current-geometry");
        for (old, enabled) in [((0, 0), true), ((20, 20), true), ((0, 0), false)] {
            let (tx, rx) = std::sync::mpsc::channel();
            let mut app = App::new(80, 24, tx).unwrap();
            app.config.kitty_graphics = enabled;
            app.refresh_host_draw();
            app.set_client_cell_pixels(old.0, old.1);
            let (reply, _response) = std::sync::mpsc::channel();
            let payload = format!("{}=", "A".repeat(1067));
            // A second upload is gated by input so the live worker can observe
            // a setting flip without ever being inserted into app.panes.
            let script = format!(
                "printf '\\033_Ga=T,f=32,s=20,v=10,i=5,q=2;{payload}\\033\\\\A'; read -r line; printf '\\033[H\\033_Ga=T,f=32,s=20,v=10,i=6,q=2;{payload}\\033\\\\B'; sleep 10"
            );
            app.start_backend_create(ApiRequest {
                id: "geometry-race".into(),
                method: "terminal.backend.create".into(),
                params: json!({"cwd":std::env::current_dir().unwrap(),
                    "placement":{"kind":"workspace"}, "focus":false,
                    "command":["/bin/sh", "-c", script]}),
                reply,
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let event = rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
                if matches!(event, AppEvent::BackendCreatePreflight { .. }) {
                    // Worker captured its source already and is blocked here.
                    app.set_client_cell_pixels(10, 10);
                    app.handle_event(event);
                    break;
                }
                app.handle_event(event);
            }
            let pane = loop {
                let event = rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
                if let AppEvent::BackendCreateReady { result, .. } = event {
                    break result.unwrap();
                }
            };
            // Do not accept Ready: the PTY is live while absent from app.panes.
            for (marker, graphics_enabled) in [('A', enabled), ('B', !enabled)] {
                loop {
                    let engine = pane.engine.lock().unwrap();
                    if engine.screen_rows().join("").contains(marker) {
                        let cursor = engine.cursor();
                        assert_eq!(
                            (cursor.x, cursor.y),
                            if graphics_enabled {
                                (3, 1)
                            } else {
                                // The hidden-image marker precedes the text.
                                (crate::i18n::EN.image_hidden.len() as u16 + 1, 0)
                            }
                        );
                        assert_eq!(
                            engine.retained_kitty_images().len(),
                            usize::from(marker == 'B' || enabled)
                        );
                        break;
                    }
                    drop(engine);
                    assert!(Instant::now() < deadline, "pre-accept PTY output timed out");
                    let _ = rx.recv_timeout(Duration::from_millis(10));
                }
                if marker == 'A' {
                    app.config.kitty_graphics = !enabled;
                    app.refresh_host_draw();
                    pane.send(b"\n");
                }
            }
            drop(pane);
        }
    }

    #[test]
    fn backend_create_defaults_to_restorable_without_changing_the_response_shape() {
        let _env = crate::persist::test_env("backend-create-restore-default");
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.host_draw
            .store(true, std::sync::atomic::Ordering::Release);
        app.set_client_cell_pixels(10, 20);
        let (reply, response) = std::sync::mpsc::channel();
        app.start_backend_create(ApiRequest {
            id: "create-restore-default".into(),
            method: "terminal.backend.create".into(),
            params: json!({
                "cwd": std::env::current_dir().unwrap(),
                "placement": {"kind": "workspace"},
                "focus": false,
            }),
            reply,
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        let response = loop {
            if let Ok(response) = response.try_recv() {
                break response;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "terminal creation timed out");
            app.handle_event(
                rx.recv_timeout(remaining)
                    .expect("terminal creation publishes an app event"),
            );
        };
        let response: Value = serde_json::from_str(&response).unwrap();
        assert!(
            response["result"].get("restore").is_none(),
            "legacy create requests keep the original strict response shape"
        );
        let pane = PaneId(
            response["result"]["pane_id"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap(),
        );
        assert!(!app.backend_non_restorable.contains(&pane));
        // The creation worker has its own thread-local defaults. Its engine
        // must use the app Arc, not a permanently-false worker-local flag.
        assert!(app.panes[&pane]
            .engine
            .lock()
            .unwrap()
            .host_graphics_ready());
        app.host_draw
            .store(false, std::sync::atomic::Ordering::Release);
        assert!(!app.panes[&pane]
            .engine
            .lock()
            .unwrap()
            .host_graphics_ready());
        let inventory = app.backend_inventory(&json!({})).unwrap();
        let pane_id = pane.0.to_string();
        let terminal = inventory["terminals"]
            .as_array()
            .unwrap()
            .iter()
            .find(|terminal| terminal["pane_id"].as_str() == Some(pane_id.as_str()))
            .expect("created terminal is inventoried");
        assert_eq!(terminal["restore"], true);
        app.close_pane(pane);
    }

    fn locator(app: &App, pane: PaneId) -> Value {
        let runtime = app.panes[&pane].terminal_runtime().unwrap();
        json!({
            "server_generation":app.backend_server_generation,
            "terminal_id":runtime.terminal_id,
            "pane_id":pane.0.to_string(),
        })
    }

    fn backend_events_after(app: &App, floor: u64, name: &str) -> Vec<Value> {
        crate::ipc::api::replayed_events_after(&app.events, floor)
            .into_iter()
            .filter(|event| event["event"] == name)
            .collect()
    }

    #[test]
    fn terminal_exit_reports_status_once_for_either_event_order() {
        for io_first in [true, false] {
            let _env = crate::persist::test_env(if io_first {
                "backend-exit-io-first"
            } else {
                "backend-exit-reaper-first"
            });
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut app = App::new(80, 24, tx).unwrap();
            let pane = app.layout().focus;
            let floor = crate::ipc::api::current_sequence(&app.events);
            let io = AppEvent::PtyIoClosed(pane);
            let reaped = AppEvent::PtyReaped(
                pane,
                crate::event::PtyExitStatus::from(portable_pty::ExitStatus::with_exit_code(3)),
            );
            if io_first {
                app.handle_event(io);
                assert!(app.panes.contains_key(&pane));
                app.handle_event(reaped);
            } else {
                app.handle_event(reaped);
                assert!(app.panes.contains_key(&pane));
                app.handle_event(io);
            }
            assert!(!app.panes.contains_key(&pane));
            assert_eq!(
                backend_events_after(&app, floor, "terminal.exited").len(),
                1
            );
            assert_eq!(
                backend_events_after(&app, floor, "terminal.exited")[0]["data"]["detail"],
                json!({"exit_code":3,"signal":null})
            );
            assert_eq!(
                backend_events_after(&app, floor, "terminal.closed")[0]["data"]["detail"],
                json!({"reason":"exited","exit_code":3,"signal":null})
            );
            app.handle_event(AppEvent::PtyIoClosed(pane));
            assert_eq!(
                backend_events_after(&app, floor, "terminal.exited").len(),
                1
            );
        }
    }

    #[test]
    fn terminal_exit_reports_signal_unknown_and_explicit_close() {
        let _env = crate::persist::test_env("backend-exit-reasons");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let floor = crate::ipc::api::current_sequence(&app.events);
        #[cfg(unix)]
        // SAFETY: SIGKILL is a valid signal; strsignal returns a NUL-terminated
        // description, copied before another call can reuse its buffer.
        let killed = unsafe { std::ffi::CStr::from_ptr(libc::strsignal(libc::SIGKILL)) }
            .to_str()
            .unwrap();
        #[cfg(windows)]
        let killed = "Killed";
        app.handle_event(AppEvent::PtyReaped(
            pane,
            portable_pty::ExitStatus::with_signal(killed).into(),
        ));
        app.handle_event(AppEvent::PtyIoClosed(pane));
        let exited = backend_events_after(&app, floor, "terminal.exited");
        let detail = &exited[0]["data"]["detail"];
        assert!(detail["exit_code"].is_null());
        #[cfg(unix)]
        assert_eq!(detail["signal"], "SIGKILL");
        #[cfg(windows)]
        assert_eq!(detail["signal"], "Killed");

        let mut app = App::new(80, 24, std::sync::mpsc::channel().0).unwrap();
        let pane = app.layout().focus;
        let floor = crate::ipc::api::current_sequence(&app.events);
        app.handle_event(AppEvent::PtyIoClosed(pane));
        assert!(app.tick_pty_exits(Instant::now() + PTY_EXIT_GRACE));
        assert_eq!(
            backend_events_after(&app, floor, "terminal.exited")[0]["data"]["detail"],
            json!({"exit_code":null,"signal":null})
        );

        let mut app = App::new(80, 24, std::sync::mpsc::channel().0).unwrap();
        let pane = app.layout().focus;
        let floor = crate::ipc::api::current_sequence(&app.events);
        app.close_pane(pane);
        assert!(backend_events_after(&app, floor, "terminal.exited").is_empty());
        assert_eq!(
            backend_events_after(&app, floor, "terminal.closed")[0]["data"]["detail"],
            json!({"reason":"closed"})
        );

        let mut app = App::new(80, 24, std::sync::mpsc::channel().0).unwrap();
        let pane = app.layout().focus;
        let floor = crate::ipc::api::current_sequence(&app.events);
        app.handle_event(AppEvent::PtyReaped(
            pane,
            portable_pty::ExitStatus::with_exit_code(7).into(),
        ));
        app.close_pane(pane);
        assert!(backend_events_after(&app, floor, "terminal.exited").is_empty());
        assert_eq!(
            backend_events_after(&app, floor, "terminal.closed")[0]["data"]["detail"],
            json!({"reason":"closed","exit_code":7,"signal":null})
        );
    }

    #[test]
    fn rearm_publishes_only_a_new_trailing_terminal_revision() {
        let _env = crate::persist::test_env("backend-output-tail");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let revision = app.panes[&pane].content_revision_handle();
        // The pane runs a real shell. Let its startup output (slow under
        // Windows ConPTY) finish first, so only this test moves the revision.
        let mut settled = revision.load(std::sync::atomic::Ordering::Acquire);
        let mut quiet_since = std::time::Instant::now();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while quiet_since.elapsed() < std::time::Duration::from_millis(300)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(20));
            let now = revision.load(std::sync::atomic::Ordering::Acquire);
            if now != settled {
                settled = now;
                quiet_since = std::time::Instant::now();
            }
        }
        assert!(
            quiet_since.elapsed() >= std::time::Duration::from_millis(300),
            "the shell's startup output did not settle within five seconds"
        );
        app.panes[&pane].take_data_pending();
        let base = revision.load(std::sync::atomic::Ordering::Acquire);

        revision.fetch_add(1, std::sync::atomic::Ordering::Release);
        app.panes[&pane].mark_data_pending_for_test();
        let floor = crate::ipc::api::current_sequence(&app.events);
        app.backend_output_changed(pane);
        assert_eq!(
            backend_events_after(&app, floor, "terminal.output_ready").len(),
            1
        );

        let floor = crate::ipc::api::current_sequence(&app.events);
        app.rearm_pty_notify_by_visibility();
        assert!(backend_events_after(&app, floor, "terminal.output_ready").is_empty());

        revision.fetch_add(1, std::sync::atomic::Ordering::Release);
        app.panes[&pane].mark_data_pending_for_test();
        let floor = crate::ipc::api::current_sequence(&app.events);
        app.rearm_pty_notify_by_visibility();
        let events = backend_events_after(&app, floor, "terminal.output_ready");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["data"]["content_revision"], base + 2);
    }

    #[test]
    fn module_titles_only_update_matching_session_caches() {
        let _env = crate::persist::test_env("backend-module-title-targets");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        app.status.get_mut(&pane).unwrap().agent_session = Some(crate::app::AgentSession {
            agent: "cursor-agent".into(),
            session_id: "live".into(),
        });
        let engine = app.panes[&pane].engine.clone();
        engine.lock().unwrap().advance(b"\x1b]2;Pending\x07");
        app.dispatch(
            "ui.agent_title.push",
            &json!({"titles": [
                {"agent": "cursor", "session_id": "other", "title": "History"}
            ]}),
        )
        .unwrap();
        assert!(
            app.handle_pty_data(pane).displayed_title_changed,
            "an unrelated module update must not consume the pending event"
        );

        engine.lock().unwrap().advance(b"\x1b]2;\x07");
        app.handle_pty_data(pane);
        app.dispatch(
            "ui.agent_title.push",
            &json!({"titles": [
                {"agent": "cursor", "session_id": "live", "title": "Live"}
            ]}),
        )
        .unwrap();
        assert_eq!(app.agent_session_title(pane).as_deref(), Some("Live"));
        assert!(!app.publish_agent_session_title_if_changed(pane));
        app.dispatch(
            "ui.agent_title.clear",
            &json!({"agent":"cursor", "session_id":"live"}),
        )
        .unwrap();
        assert!(!app.publish_agent_session_title_if_changed(pane));
    }

    #[test]
    fn module_title_edits_keep_the_published_title_cache() {
        use crate::app::AgentRowTitle;

        let _env = crate::persist::test_env("backend-module-title-cache");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        app.status.get_mut(&pane).unwrap().agent = "antigravity".into();
        let engine = app.panes[&pane].engine.clone();

        app.dispatch(
            "ui.agent_title.push",
            &serde_json::json!({"titles": [{"pane": pane.0, "title": "Alpha"}]}),
        )
        .unwrap();
        // The same text from OSC 7501 must not look like a new title, and
        // clearing that report leaves the module fallback in the cache.
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=idle:app=agy:title=QWxwaGE=\x07");
        app.handle_pty_data(pane);
        engine.lock().unwrap().advance(b"\x1b]7501;state=clear\x07");
        app.handle_pty_data(pane);

        let floor = crate::ipc::api::current_sequence(&app.events);
        app.dispatch(
            "ui.agent_title.push",
            &serde_json::json!({"titles": [{"pane": pane.0, "title": "Beta"}]}),
        )
        .unwrap();
        let pane_events = |app: &App, floor: u64| {
            crate::ipc::api::replayed_events_after(&app.events, floor)
                .into_iter()
                .filter(|event| {
                    event["event"] == "agent.title_changed" && event["data"].get("pane").is_some()
                })
                .collect::<Vec<_>>()
        };
        assert!(
            pane_events(&app, floor).is_empty(),
            "module edits keep the empty title payload"
        );

        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=idle:app=agy:title=QWxwaGE=\x07");
        app.handle_pty_data(pane);
        let events = pane_events(&app, floor);
        assert_eq!(
            events.len(),
            1,
            "returning to Alpha must not match a stale cache"
        );
        assert_eq!(events[0]["data"]["title"], "Alpha");

        app.agent_title_panes.insert(
            pane,
            AgentRowTitle {
                owner: Some("module.alpha".into()),
                text: "Beta".into(),
            },
        );
        app.panes[&pane].note_published_title(&Some("Beta".into()));
        assert!(app.clear_agent_row_titles_for_owner("module.alpha"));
        let floor = crate::ipc::api::current_sequence(&app.events);
        engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=idle:app=agy:title=QmV0YQ==\x07");
        app.handle_pty_data(pane);
        let events = pane_events(&app, floor);
        assert_eq!(
            events.len(),
            1,
            "owner cleanup must not leave the old title cached"
        );
        assert_eq!(events[0]["data"]["title"], "Beta");
    }

    #[test]
    fn agent_osc_title_change_publishes_one_structural_event() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};

        let _env = crate::persist::test_env("backend-agent-title-event");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        app.status.get_mut(&pane).unwrap().agent = "pi".into();
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes.get_mut(&pane).unwrap().engine = engine.clone();
        app.config.layout.agent_title = false;
        let floor = crate::ipc::api::current_sequence(&app.events);

        engine.lock().unwrap().advance(b"\x1b]2;Reviewing\x07");
        app.handle_pty_data(pane);
        let events = backend_events_after(&app, floor, "agent.title_changed");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["data"]["pane"], pane.0.to_string());
        assert_eq!(events[0]["data"]["title"], "Reviewing");

        app.handle_pty_data(pane);
        assert_eq!(
            backend_events_after(&app, floor, "agent.title_changed").len(),
            1
        );

        engine.lock().unwrap().advance(b"\x1b]2;Done\x07");
        app.handle_pty_data(pane);
        let events = backend_events_after(&app, floor, "agent.title_changed");
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["data"]["title"], "Done");
    }

    #[test]
    fn an_animated_title_icon_is_not_announced_as_a_title_change() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::vt::{create_engine, VtEngineKind};

        let _env = crate::persist::test_env("backend-agent-title-spinner");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        app.status.get_mut(&pane).unwrap().agent = "claude".into();
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        app.panes.get_mut(&pane).unwrap().engine = engine.clone();
        let floor = crate::ipc::api::current_sequence(&app.events);

        // A spinner redraws the terminal title many times a second.
        for frame in ["⠂", "⠐", "✳", "⠂", "⠐", "✳"] {
            engine
                .lock()
                .unwrap()
                .advance(format!("\x1b]2;{frame} Ship the release\x07").as_bytes());
            app.handle_pty_data(pane);
        }
        let events = backend_events_after(&app, floor, "agent.title_changed");
        assert_eq!(events.len(), 1, "one announcement for one displayed title");
        assert_eq!(events[0]["data"]["title"], "Ship the release");

        engine
            .lock()
            .unwrap()
            .advance("\x1b]2;⠂ Ship the next release\x07".as_bytes());
        app.handle_pty_data(pane);
        let events = backend_events_after(&app, floor, "agent.title_changed");
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["data"]["title"], "Ship the next release");
    }

    #[test]
    fn osc7501_title_updates_agent_session_title_and_publishes_events() {
        use crate::terminal::program_status::{parse_report, ProgramStatusStore};

        let _env = crate::persist::test_env("backend-osc7501-title");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        app.status.get_mut(&pane).unwrap().agent = "antigravity".into();
        let floor = crate::ipc::api::current_sequence(&app.events);

        let mut store = ProgramStatusStore::default();
        // "\u{202e}Fix detection" -> 4oCuRml4IGRldGVjdGlvbg==
        store.apply(parse_report(b"state=working:app=agy:title=4oCuRml4IGRldGVjdGlvbg==").unwrap());
        assert!(app.sync_program_status(pane, store.clone()));
        assert_eq!(
            app.agent_session_title(pane).as_deref(),
            Some("Fix detection")
        );
        let events = backend_events_after(&app, floor, "agent.title_changed");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["data"]["pane"], pane.0.to_string());
        assert_eq!(events[0]["data"]["title"], "Fix detection");

        // A state/progress update without a title change must not emit a duplicate event.
        store.apply(parse_report(b"state=working:id=sub:progress=40").unwrap());
        assert!(app.sync_program_status(pane, store.clone()));
        assert_eq!(
            backend_events_after(&app, floor, "agent.title_changed").len(),
            1
        );

        // Updating the title publishes the new title once.
        // "Ship fix" -> U2hpcCBmaXg=
        store.apply(parse_report(b"state=clear:id=sub").unwrap());
        store.apply(parse_report(b"state=idle:app=agy:title=U2hpcCBmaXg=").unwrap());
        assert!(app.sync_program_status(pane, store));
        let events = backend_events_after(&app, floor, "agent.title_changed");
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["data"]["title"], "Ship fix");
    }

    #[test]
    fn acknowledging_done_publishes_title_change_when_another_record_wins() {
        use crate::terminal::program_status::{parse_report, ProgramStatusStore};

        let _env = crate::persist::test_env("backend-osc7501-ack-title");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let first = app.layout().focus;
        app.run_cmd(crate::app::Cmd::SplitRight);
        let second = app.layout().focus;
        assert_ne!(first, second);
        app.status.get_mut(&first).unwrap().agent = "antigravity".into();
        app.proc_commands
            .insert(first, vec!["/Users/me/.local/bin/agy".into()]);
        let floor = crate::ipc::api::current_sequence(&app.events);

        // Older unread `done` child ("Child" -> Q2hpbGQ=) outranks newer `idle` root ("Root" -> Um9vdA==).
        let mut store = ProgramStatusStore::default();
        store.apply(parse_report(b"state=done:id=sub:app=agy:title=Q2hpbGQ=").unwrap());
        store.apply(parse_report(b"state=idle:app=agy:title=Um9vdA==").unwrap());
        assert!(app.sync_program_status(first, store));
        let now = Instant::now() + Duration::from_secs(1);
        app.detect_tick_with(now, true);
        assert_eq!(app.agent_session_title(first).as_deref(), Some("Child"));
        let events = backend_events_after(&app, floor, "agent.title_changed");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["data"]["title"], "Child");

        // Focusing the pane acknowledges the unread result so the newer idle root ("Root") wins.
        app.layout_mut().focus = first;
        app.detect_tick_with(now + Duration::from_secs(1), true);
        assert_eq!(app.agent_session_title(first).as_deref(), Some("Root"));
        let events = backend_events_after(&app, floor, "agent.title_changed");
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["data"]["title"], "Root");
    }

    #[test]
    fn losing_program_status_authority_publishes_fallback_osc2_title() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::program_status::{parse_report, ProgramStatusStore};
        use crate::terminal::vt::{create_engine, VtEngineKind};

        let _env = crate::persist::test_env("backend-osc7501-authority-title");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        app.status.get_mut(&pane).unwrap().agent = "antigravity".into();
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        engine.lock().unwrap().advance(b"\x1b]2;other\x07");
        app.panes.get_mut(&pane).unwrap().engine = engine;
        let floor = crate::ipc::api::current_sequence(&app.events);

        // Unread left-behind result ("needle7501" -> bmVlZGxlNzUwMQ==) plus a current idle record.
        let mut store = ProgramStatusStore::default();
        store.apply(parse_report(b"state=done:id=old:title=bmVlZGxlNzUwMQ==").unwrap());
        let boundary = store.revision();
        store.clear_transient_through(boundary);
        store.apply(parse_report(b"state=idle:id=cur").unwrap());
        assert!(app.sync_program_status(pane, store.clone()));
        assert_eq!(app.agent_session_title(pane).as_deref(), Some("needle7501"));
        let events = backend_events_after(&app, floor, "agent.title_changed");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["data"]["title"], "needle7501");

        // Clearing the last current record leaves the summary unchanged, but drops authority.
        store.apply(parse_report(b"state=clear:id=cur").unwrap());
        assert!(app.sync_program_status(pane, store));
        assert_eq!(app.agent_session_title(pane).as_deref(), Some("other"));
        let events = backend_events_after(&app, floor, "agent.title_changed");
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["data"]["title"], "other");
    }

    #[test]
    fn exiting_an_agent_resets_published_title_for_a_later_agent_with_the_same_title() {
        use crate::terminal::program_status::{parse_report, ProgramStatusStore};

        let _env = crate::persist::test_env("backend-osc7501-reset-title");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        app.status.get_mut(&pane).unwrap().agent = "antigravity".into();
        let floor = crate::ipc::api::current_sequence(&app.events);

        // First agent publishes "Build" (QnVpbGQ=).
        let mut store = ProgramStatusStore::default();
        store.apply(parse_report(b"state=working:app=agy:title=QnVpbGQ=").unwrap());
        assert!(app.sync_program_status(pane, store.clone()));
        assert_eq!(
            backend_events_after(&app, floor, "agent.title_changed").len(),
            1
        );

        // Agent exits back to shell: ownership ends and cached published title clears.
        app.status.get_mut(&pane).unwrap().agent = "zsh".into();
        app.status.get_mut(&pane).unwrap().program_status = None;
        assert!(!app.publish_agent_session_title_if_changed(pane));
        assert_eq!(
            backend_events_after(&app, floor, "agent.title_changed").len(),
            1
        );

        // A subsequent agent in the same pane using "Build" publishes again.
        app.status.get_mut(&pane).unwrap().agent = "antigravity".into();
        assert!(app.sync_program_status(pane, store));
        let events = backend_events_after(&app, floor, "agent.title_changed");
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["data"]["title"], "Build");
    }

    #[test]
    fn detection_publishes_an_existing_osc7501_title_without_a_new_generation() {
        let _env = crate::persist::test_env("detect-existing-osc7501");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        app.panes[&pane]
            .engine
            .lock()
            .unwrap()
            .advance(b"\x1b]7501;state=idle:app=agy:title=Qw==\x07");
        assert!(!app.handle_event(AppEvent::ProgramStatusChanged(pane)));
        let floor = crate::ipc::api::current_sequence(&app.events);
        app.proc_commands.insert(pane, vec!["agy".into()]);
        app.detect_tick_with(Instant::now() + Duration::from_secs(1), true);
        let events = backend_events_after(&app, floor, "agent.title_changed");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["data"]["title"], "C");
    }

    #[test]
    fn detection_prefers_pending_osc7501_when_an_agent_appears() {
        let _env = crate::persist::test_env("detect-pending-osc7501");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        app.config.layout.agent_title = true;
        app.proc_commands.insert(pane, vec!["agy".into()]);
        app.status.get_mut(&pane).unwrap().force_detect = true;
        let floor = crate::ipc::api::current_sequence(&app.events);

        // The reader committed both titles, but detection runs before the wake.
        app.panes[&pane]
            .engine
            .lock()
            .unwrap()
            .advance(b"\x1b]2;Shell\x07\x1b]7501;state=idle:app=agy:title=Qw==\x07");
        assert!(app.detect_tick_with(Instant::now() + Duration::from_secs(1), true));
        assert_eq!(app.status[&pane].agent, "antigravity");
        let events = backend_events_after(&app, floor, "agent.title_changed");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["data"]["title"], "C");
        assert!(!app.handle_event(AppEvent::ProgramStatusChanged(pane)));
        assert_eq!(
            backend_events_after(&app, floor, "agent.title_changed").len(),
            1
        );
    }

    #[test]
    fn process_authority_loss_under_custom_agent_report_publishes_fallback_title() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::program_status::{parse_report, ProgramStatusStore};
        use crate::terminal::vt::{create_engine, VtEngineKind};
        use crate::ui::theme::State;

        let _env = crate::persist::test_env("backend-osc7501-custom-report-authority");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        engine.lock().unwrap().advance(b"\x1b]2;B\x07");
        app.panes.get_mut(&pane).unwrap().engine = engine;

        let now = Instant::now() + Duration::from_secs(1);
        {
            let status = app.status.get_mut(&pane).unwrap();
            status.agent = "custom-agent".into();
            status.agent_report = Some(crate::app::AgentReport {
                source: "plugin".into(),
                agent: "custom-agent".into(),
                state: State::Working,
                message: None,
                sequence: 1,
                expires_at: now + Duration::from_secs(60),
            });
        }
        app.proc_commands.insert(pane, vec!["-zsh".into()]);
        let floor = crate::ipc::api::current_sequence(&app.events);

        // Left-behind OSC 7501 result ("A" -> QQ==) has authority while only a shell runs.
        let mut store = ProgramStatusStore::default();
        store.apply(parse_report(b"state=done:id=old:title=QQ==").unwrap());
        let boundary = store.revision();
        store.clear_transient_through(boundary);
        assert!(app.sync_program_status(pane, store));
        app.detect_tick_with(now, true);
        assert_eq!(app.agent_session_title(pane).as_deref(), Some("A"));
        let events = backend_events_after(&app, floor, "agent.title_changed");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["data"]["title"], "A");

        // A process scan discovers `codex`: the active custom report keeps `agent_changed`
        // false, yet program-status authority drops and OSC 2 title "B" takes over.
        app.proc_commands
            .insert(pane, vec!["/usr/local/bin/codex".into()]);
        app.status.get_mut(&pane).unwrap().force_detect = true;
        app.detect_tick_with(now + Duration::from_secs(1), true);
        assert_eq!(app.agent_session_title(pane).as_deref(), Some("B"));
        let events = backend_events_after(&app, floor, "agent.title_changed");
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["data"]["title"], "B");
    }

    #[test]
    fn resize_grace_still_publishes_program_status_title_fallback() {
        use crate::terminal::appearance::PaneAppearance;
        use crate::terminal::program_status::{parse_report, ProgramStatusStore};
        use crate::terminal::vt::{create_engine, VtEngineKind};

        let _env = crate::persist::test_env("backend-osc7501-resize-grace-title");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        app.status.get_mut(&pane).unwrap().agent = "antigravity".into();
        let (tx, _rx) = std::sync::mpsc::channel();
        let engine = create_engine(
            VtEngineKind::Alacritty,
            80,
            24,
            tx,
            4 * 1024 * 1024,
            PaneAppearance::default(),
        );
        engine.lock().unwrap().advance(b"\x1b]2;B\x07");
        app.panes.get_mut(&pane).unwrap().engine = engine;
        let floor = crate::ipc::api::current_sequence(&app.events);

        // Start with an authoritative OSC 7501 title "A".
        let mut store = ProgramStatusStore::default();
        store.apply(parse_report(b"state=done:id=old:title=QQ==").unwrap());
        let boundary = store.revision();
        store.clear_transient_through(boundary);
        store.apply(parse_report(b"state=idle:id=cur").unwrap());
        assert!(app.sync_program_status(pane, store.clone()));
        assert_eq!(app.agent_session_title(pane).as_deref(), Some("A"));

        // Clear the current record directly on PaneStatus (mimicking deferred runtime
        // sync) while the pane is within RESIZE_GRACE and has lost program authority.
        let now = Instant::now() + Duration::from_secs(1);
        store.apply(parse_report(b"state=clear:id=cur").unwrap());
        {
            let status = app.status.get_mut(&pane).unwrap();
            status.program_status = Some(store);
            status.program_status_presentation_changed = true;
            status.last_resize = Some(now);
            status.force_detect = true;
        }
        app.detect_tick_with(now, true);
        assert_eq!(app.agent_session_title(pane).as_deref(), Some("B"));
        let events = backend_events_after(&app, floor, "agent.title_changed");
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["data"]["title"], "B");
    }

    fn assert_capture_succeeds(app: &mut App, mut params: Value) {
        params["mode"] = json!("visible");
        params["lines"] = json!(24);
        params["ansi"] = json!(false);
        let (reply, response) = std::sync::mpsc::channel();
        app.start_backend_capture(ApiRequest {
            id: "capture-sync-pane".into(),
            method: "terminal.backend.capture".into(),
            params,
            reply,
        });
        let response: Value = serde_json::from_str(
            &response
                .recv_timeout(Duration::from_secs(2))
                .expect("capture worker replies"),
        )
        .unwrap();
        assert_eq!(response["result"]["type"], "terminal_backend_capture");
    }

    #[test]
    fn inventory_is_global_and_stable_across_a_pane_move() {
        let _env = crate::persist::test_env("backend-global-inventory");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let runtime = app.panes[&pane].terminal_runtime().unwrap();
        let before = app.backend_inventory(&json!({})).unwrap();
        assert_eq!(before["terminals"].as_array().unwrap().len(), 1);
        app.run_cmd(crate::app::keys::Cmd::NewTab);
        let new_pane = app.layout().focus;
        let original_locator = locator(&app, pane);
        let new_locator = locator(&app, new_pane);
        assert_eq!(
            app.backend_validate(&original_locator).unwrap()["state"],
            "alive"
        );
        assert_eq!(
            app.backend_validate(&new_locator).unwrap()["state"],
            "alive"
        );
        app.workspaces[0].active_tab = 0;
        app.move_pane_to_tab(pane, MoveTarget::Tab(1)).unwrap();
        let after = app.backend_inventory(&json!({})).unwrap();
        assert_eq!(after["terminals"][0]["terminal_id"], runtime.terminal_id);
        assert_eq!(after["terminals"][0]["tab"]["index"], 1);
        assert_eq!(
            app.backend_validate(&original_locator).unwrap()["state"],
            "alive"
        );
        assert_eq!(
            app.backend_validate(&new_locator).unwrap()["state"],
            "alive"
        );
    }

    #[test]
    fn synchronous_tab_terminal_supports_validate_capture_and_observe() {
        let _env = crate::persist::test_env("backend-sync-tab");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let startup = app.layout().focus;
        app.run_cmd(crate::app::keys::Cmd::NewTab);
        let pane = app.layout().focus;
        let target = locator(&app, pane);

        assert_eq!(app.backend_validate(&target).unwrap()["state"], "alive");
        assert_eq!(
            app.prepare_backend_observe(&target).unwrap().pane_id,
            pane.0.to_string()
        );
        assert_capture_succeeds(&mut app, target);
        assert_eq!(
            app.backend_validate(&locator(&app, startup)).unwrap()["state"],
            "alive",
            "the previously registered startup terminal stays addressable"
        );
    }

    #[test]
    fn workspace_open_and_resume_spawn_register_backend_terminals() {
        let _env = crate::persist::test_env("backend-sync-workspace-resume");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let workspace = crate::persist::config_dir().join("opened-workspace");
        std::fs::create_dir_all(&workspace).unwrap();

        app.dispatch(
            "workspace.open",
            &json!({"path":workspace.display().to_string()}),
        )
        .unwrap();
        let opened = app.layout().focus;
        assert_eq!(
            app.backend_validate(&locator(&app, opened)).unwrap()["state"],
            "alive"
        );

        let resumed = app
            .spawn_resume_pane(workspace, "")
            .expect("resume terminal spawns");
        assert_eq!(
            app.backend_validate(&locator(&app, resumed)).unwrap()["state"],
            "alive"
        );
    }

    #[test]
    fn lifecycle_registration_handles_deferred_and_synchronous_panes_once() {
        let _env = crate::persist::test_env("backend-lifecycle-registration");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let cwd = app.ws().cwd.clone();
        let valid_shell = crate::platform::resolve_shell(&app.config.shell);
        app.config.shell = "luvus-backend-test-shell-that-does-not-exist".into();
        let before = app.backend_terminal_index.clone();
        let floor = crate::ipc::api::current_sequence(&app.events);
        let deferred = app
            .spawn_into_deferred(cwd.clone(), &[])
            .expect("deferred pane is allocated before spawn");
        assert!(app.panes[&deferred].terminal_runtime().is_none());
        assert_eq!(app.backend_terminal_index, before);
        assert!(backend_events_after(&app, floor, "terminal.created").is_empty());

        let ready = Pane::spawn(
            deferred,
            80,
            24,
            cwd.clone(),
            app.app_tx.clone(),
            None,
            &valid_shell,
            app.config.scrollback_bytes(),
            app.pane_appearance,
        )
        .unwrap();
        app.panes.insert(deferred, ready);
        app.handle_event(AppEvent::PtyReady {
            id: deferred,
            cwd,
            launched_command: None,
            used_fallback: false,
        });
        assert_eq!(
            app.backend_terminal_index
                .get(&app.panes[&deferred].terminal_runtime().unwrap().terminal_id),
            Some(&deferred)
        );
        assert_eq!(
            backend_events_after(&app, floor, "terminal.created").len(),
            1
        );

        app.config.shell = valid_shell;
        let floor = crate::ipc::api::current_sequence(&app.events);
        let synchronous = app.spawn_into(app.ws().cwd.clone()).unwrap();
        assert_eq!(
            app.backend_terminal_index.get(
                &app.panes[&synchronous]
                    .terminal_runtime()
                    .unwrap()
                    .terminal_id
            ),
            Some(&synchronous),
            "the pane.created lifecycle is the synchronous registration choke point"
        );
        assert_eq!(
            backend_events_after(&app, floor, "terminal.created").len(),
            1
        );
    }

    #[test]
    fn missing_existing_and_closed_registration_paths_leave_consistent_state() {
        let _env = crate::persist::test_env("backend-registration-edges");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let missing = PaneId::alloc();
        let before = app.backend_terminal_index.clone();
        let floor = crate::ipc::api::current_sequence(&app.events);
        app.emit_backend_lifecycle_from_pane_event(
            "pane.created",
            &json!({"pane":missing.0.to_string()}),
        );
        assert_eq!(app.backend_terminal_index, before);
        assert!(backend_events_after(&app, floor, "terminal.created").is_empty());

        let existing = app.layout().focus;
        let existing_runtime = app.panes[&existing].terminal_runtime().unwrap();
        let before = app.backend_terminal_index.clone();
        let floor = crate::ipc::api::current_sequence(&app.events);
        app.emit_backend_lifecycle_from_pane_event(
            "pane.created",
            &json!({"pane":existing.0.to_string()}),
        );
        assert_eq!(app.backend_terminal_index, before);
        assert_eq!(
            app.backend_terminal_index
                .get(&existing_runtime.terminal_id),
            Some(&existing)
        );
        assert!(backend_events_after(&app, floor, "terminal.created").is_empty());

        app.run_cmd(crate::app::keys::Cmd::NewTab);
        let closing = app.layout().focus;
        let closing_runtime = app.panes[&closing].terminal_runtime().unwrap();
        assert_eq!(
            app.backend_terminal_index.get(&closing_runtime.terminal_id),
            Some(&closing)
        );
        let floor = crate::ipc::api::current_sequence(&app.events);
        app.close_pane(closing);
        assert!(!app.panes.contains_key(&closing));
        assert!(!app
            .backend_terminal_index
            .contains_key(&closing_runtime.terminal_id));
        assert_eq!(
            backend_events_after(&app, floor, "terminal.closed").len(),
            1
        );
    }

    #[test]
    fn stale_generation_and_route_fail_closed() {
        let _env = crate::persist::test_env("backend-stale-runtime");
        let (tx, _rx) = std::sync::mpsc::channel();
        let app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let runtime = app.panes[&pane].terminal_runtime().unwrap();
        let mut locator = json!({
            "server_generation":app.backend_server_generation,
            "terminal_id":runtime.terminal_id,
            "pane_id":pane.0.to_string(),
        });
        assert_eq!(app.backend_validate(&locator).unwrap()["state"], "alive");
        locator["expected_root"] = json!({"pid":runtime.pid,"start_marker":null});
        assert_eq!(app.backend_validate(&locator).unwrap()["state"], "alive");
        locator.as_object_mut().unwrap().remove("expected_root");
        locator["server_generation"] = json!(backend::random_id().unwrap());
        assert_eq!(
            app.backend_validate(&locator).unwrap_err().code,
            "stale_server"
        );
        locator["server_generation"] = json!(app.backend_server_generation);
        locator["pane_id"] = json!("4294967295");
        assert_eq!(
            app.backend_validate(&locator).unwrap_err().code,
            "stale_route"
        );
    }

    #[test]
    fn process_inspection_returns_cached_identity_and_refreshes_when_dirty() {
        let _env = crate::persist::test_env("backend-process-inspection");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let runtime = app.panes[&pane].terminal_runtime().unwrap();
        app.proc_commands.insert(
            pane,
            vec![
                "/bin/zsh -l".into(),
                "/opt/bin/codex --api-key hidden".into(),
            ],
        );
        app.runtime_proc_dirty = true;
        let result = app
            .backend_processes(&json!({
                "server_generation":app.backend_server_generation,
                "terminal_id":runtime.terminal_id,
                "pane_id":pane.0.to_string(),
            }))
            .unwrap();
        assert_eq!(result["type"], "terminal_backend_processes");
        assert_eq!(result["executables"], json!(["zsh", "codex"]));
        assert_eq!(result["arguments_exposed"], false);
        assert!(!result.to_string().contains("hidden"));
        assert!(
            app.proc_scan_inflight,
            "dirty backend process identity must trigger an off-loop refresh"
        );
    }

    #[test]
    fn private_restored_argv_is_not_projected_from_the_scan_cache() {
        let _env = crate::persist::test_env("backend-private-process-argv");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let runtime = app.panes[&pane].terminal_runtime().unwrap();
        let cwd = app.panes[&pane].cwd.clone();
        app.panes.get_mut(&pane).unwrap().command = "zsh".into();
        app.panes[&pane].resume().lock().unwrap().install_private(
            crate::terminal::program_resume::PrivateResume {
                argv: vec![
                    cwd.join("My Name/bin/python").display().to_string(),
                    "-c".into(),
                    "secret_marker=1;__import__('time').sleep(999)".into(),
                ],
                reported_cwd: Some(cwd.clone()),
                owner_cwd: Some(cwd),
                owner: 4,
                start: "old".into(),
                user: "user".into(),
                reported_at: 10,
                direct: true,
                depth: 0,
            },
        );
        app.proc_commands.insert(
            pane,
            vec![
                "python3 -c secret_marker=1;__import__('time').sleep(999)".into(),
                "/Users/My Name/bin/python -c other_secret".into(),
                "git".into(),
                "/usr/bin/tool --token=/private/SECRET".into(),
                r"tool.exe --config=C:\Users\me\VALUE".into(),
            ],
        );
        let api = app.pane_processes(pane);
        let backend = app
            .backend_processes(&json!({
                "server_generation":app.backend_server_generation,
                "terminal_id":runtime.terminal_id,
                "pane_id":pane.0.to_string(),
            }))
            .unwrap();
        assert_eq!(api["executables"], json!(["zsh", "python"]));
        assert_eq!(backend["executables"], api["executables"]);
        assert_eq!(api["arguments_exposed"], false);
        assert_eq!(backend["arguments_exposed"], false);
        let rendered = format!("{api}{backend}");
        assert!(!rendered.contains("secret_marker"));
        assert!(!rendered.contains("other_secret"));
        assert!(!rendered.contains("My Name"));
    }

    #[test]
    fn set_viewport_resizes_only_without_native_geometry() {
        let _env = crate::persist::test_env("backend-set-viewport");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let runtime = app.panes[&pane].terminal_runtime().unwrap();
        let params = json!({
            "server_generation":app.backend_server_generation,
            "terminal_id":runtime.terminal_id,
            "pane_id":pane.0.to_string(),
            "cols":40,
            "rows":18,
        });
        let native_size = app.panes[&pane].size();
        assert_ne!(native_size, (40, 18));

        let refused = app.backend_set_viewport(&params, true).err().unwrap();
        assert_eq!(refused.code, "unavailable");
        assert_eq!(refused.dispatch, Some(DispatchEvidence::Rejected));
        assert_eq!(
            app.panes[&pane].size(),
            native_size,
            "a native client keeps geometry authority"
        );

        let revision = app.panes[&pane].content_revision();
        let applied = app.backend_set_viewport(&params, false).unwrap();
        assert_eq!(applied["type"], "terminal_backend_action");
        assert_eq!(applied["dispatch"], "executed");
        assert_eq!(app.panes[&pane].size(), (40, 18));
        assert!(
            app.panes[&pane].content_revision() > revision,
            "a reflow publishes a new revision so quiet panes still send a frame"
        );
        assert_eq!(app.layout().focus, pane, "sizing never moves focus");

        for (cols, rows) in [
            (json!(1), json!(18)),
            (json!(40), json!(1)),
            (json!(backend::MAX_VIEWPORT_COLS + 1), json!(18)),
            (json!(40), json!(backend::MAX_VIEWPORT_ROWS + 1)),
            (json!("40"), json!(18)),
            (json!(40.5), json!(18)),
        ] {
            let mut invalid = params.clone();
            invalid["cols"] = cols;
            invalid["rows"] = rows;
            let error = app.backend_set_viewport(&invalid, false).err().unwrap();
            assert_eq!(error.code, "invalid_params");
            assert_eq!(error.dispatch, Some(DispatchEvidence::NotStarted));
        }
        let mut extra = params.clone();
        extra["text"] = json!("ls");
        assert_eq!(
            app.backend_set_viewport(&extra, false).err().unwrap().code,
            "invalid_params"
        );
        let mut stale = params;
        stale["terminal_id"] = json!(backend::random_id().unwrap());
        assert_eq!(
            app.backend_set_viewport(&stale, false).err().unwrap().code,
            "stale_terminal"
        );
        assert_eq!(app.panes[&pane].size(), (40, 18));
    }

    #[test]
    fn observe_target_is_identity_safe_bounded_and_focus_preserving() {
        let _env = crate::persist::test_env("backend-observe-target");
        let (tx, _rx) = std::sync::mpsc::channel();
        let app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let runtime = app.panes[&pane].terminal_runtime().unwrap();
        let locator = json!({
            "server_generation":app.backend_server_generation,
            "terminal_id":runtime.terminal_id,
            "pane_id":pane.0.to_string(),
        });
        let target = app.prepare_backend_observe(&locator).unwrap();
        assert_eq!(target.pane_id, pane.0.to_string());
        assert_eq!(target.lines, 80);
        assert!(target.ansi);
        assert!(!target.cursor);
        assert_eq!(app.layout().focus, pane);

        let mut with_cursor = locator.clone();
        with_cursor["cursor"] = json!(true);
        assert!(app.prepare_backend_observe(&with_cursor).unwrap().cursor);
        with_cursor["cursor"] = json!("yes");
        assert_eq!(
            app.prepare_backend_observe(&with_cursor)
                .err()
                .unwrap()
                .code,
            "invalid_params"
        );

        let mut oversized = locator.clone();
        oversized["lines"] = json!(backend::MAX_OBSERVE_LINES + 1);
        assert_eq!(
            app.prepare_backend_observe(&oversized).err().unwrap().code,
            "invalid_params"
        );
        for invalid in [json!("detection"), json!("unknown"), json!(false)] {
            let mut params = locator.clone();
            params["mode"] = invalid;
            assert_eq!(
                app.prepare_backend_observe(&params).err().unwrap().code,
                "invalid_params"
            );
        }
        let mut stale = locator;
        stale["terminal_id"] = json!(backend::random_id().unwrap());
        assert_eq!(
            app.prepare_backend_observe(&stale).err().unwrap().code,
            "stale_terminal"
        );
        assert_eq!(app.layout().focus, pane);
    }

    #[test]
    fn logical_keys_are_strict_and_mode_aware() {
        use crate::terminal::keyboard::{KeyboardProtocol, KittyKeyboardFlags};
        let legacy = |key: &str, app_cursor: bool| {
            backend_key_bytes(key, app_cursor, KeyboardProtocol::Legacy, b"\n")
        };
        assert_eq!(legacy("left", false).unwrap(), b"\x1b[D");
        assert_eq!(legacy("left", true).unwrap(), b"\x1bOD");
        assert_eq!(legacy("ctrl-k", false).unwrap(), b"\x0b");
        assert_eq!(legacy("alt-d", false).unwrap(), b"\x1bd");
        assert_eq!(legacy("ctrl-a", false).unwrap(), b"\x01");
        for letter in b'a'..=b'z' {
            let key = format!("ctrl-{}", char::from(letter));
            assert_eq!(legacy(&key, false).unwrap(), [letter - b'a' + 1]);
        }
        assert_eq!(legacy("ctrl-space", false).unwrap(), b"\x00");
        assert_eq!(legacy("ctrl-shift-space", false).unwrap(), b"\x00");
        assert_eq!(legacy("ctrl-left", true).unwrap(), b"\x1b[1;5D");
        assert_eq!(legacy("ctrl-shift-right", false).unwrap(), b"\x1b[1;6C");
        assert_eq!(legacy("shift-enter", false).unwrap(), b"\n");
        assert_eq!(legacy("shift-tab", false).unwrap(), b"\x1b[Z");
        assert!(legacy("raw-escape", false).is_none());
        let kitty = KeyboardProtocol::Kitty {
            flags: KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES,
        };
        for (key, bytes) in [
            ("ctrl-a", &b"\x1b[97;5u"[..]),
            ("ctrl-space", &b"\x1b[32;5u"[..]),
            ("ctrl-shift-space", &b"\x1b[32;6u"[..]),
            ("shift-enter", &b"\x1b[13;2u"[..]),
            ("ctrl-enter", &b"\x1b[13;5u"[..]),
            ("ctrl-shift-enter", &b"\x1b[13;6u"[..]),
        ] {
            assert_eq!(backend_key_bytes(key, false, kitty, b"\n").unwrap(), bytes);
        }
        let report_all = KeyboardProtocol::Kitty {
            flags: KittyKeyboardFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES,
        };
        assert_eq!(
            backend_key_bytes("ctrl-shift-space", false, report_all, b"\n").unwrap(),
            b"\x1b[32;6u"
        );
        let events = KeyboardProtocol::Kitty {
            flags: KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES
                | KittyKeyboardFlags::REPORT_EVENT_TYPES,
        };
        assert_eq!(
            backend_key_bytes("ctrl-enter", false, events, b"\n").unwrap(),
            b"\x1b[13;5u\x1b[13;5:3u"
        );
        assert_eq!(
            backend_key_bytes("ctrl-shift-a", false, events, b"\n").unwrap(),
            b"\x1b[97;6u\x1b[97;6:3u"
        );
        assert_eq!(
            backend_key_bytes("ctrl-shift-space", false, events, b"\n").unwrap(),
            b"\x1b[32;6u\x1b[32;6:3u"
        );
        assert_eq!(
            backend_key_bytes("ctrl-left", false, events, b"\n").unwrap(),
            b"\x1b[1;5D\x1b[1;5:3D"
        );
        assert_eq!(
            backend_key_bytes("backspace", false, events, b"\n").unwrap(),
            b"\x7f"
        );
    }

    #[test]
    fn mutation_parameter_rejection_includes_not_started_evidence() {
        let _env = crate::persist::test_env("backend-mutation-fields");
        let (tx, _rx) = std::sync::mpsc::channel();
        let app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let runtime = app.panes[&pane].terminal_runtime().unwrap();
        let error = app
            .backend_type_literal(&json!({
                "server_generation":app.backend_server_generation,
                "terminal_id":runtime.terminal_id,
                "pane_id":pane.0.to_string(),
                "text":"safe",
                "unknown":true,
            }))
            .unwrap_err();
        assert_eq!(error.code, "invalid_params");
        assert_eq!(error.dispatch, Some(DispatchEvidence::NotStarted));
    }
}
