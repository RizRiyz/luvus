//! Agents JSON API handlers.

use super::runtime::log_agent_authority;
use super::*;
use super::{params::*, projection::*};

impl App {
    pub(super) fn api_agent_list(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        {
            let focus = self.layout().focus;
            let mut arr = Vec::new();
            for (wi, ws) in self.workspaces.iter().enumerate() {
                // Node-level context, identical for every pane in the node.
                // `project` deliberately repeats `workspace_name` so a consumer
                // can use one field name across `agent.list` *and*
                // `pane.agent_status_changed` without the label flip-flopping
                // between the node's label and its folder basename (docs/24).
                let branch = ws.branch.clone();
                let repo = ws
                    .worktree
                    .as_ref()
                    .map(|m| m.common_dir.to_string_lossy().to_string());
                // Resolved when the membership was built (docs/18 WT) — this
                // runs on the app loop, so it must stay a field read.
                let is_worktree = ws.worktree.as_ref().is_some_and(|m| m.linked);
                for (ti, tab) in ws.tabs.iter().enumerate() {
                    for id in tab.layout.leaves() {
                        let Some(s) = self.status.get(&id) else {
                            continue;
                        };
                        // Only real agent sessions, not the shells behind tabs.
                        if !self.is_status_reporter_pane(id) {
                            continue;
                        }
                        let cwd = self
                            .panes
                            .get(&id)
                            .map(|p| p.cwd.to_string_lossy().to_string())
                            .unwrap_or_default();
                        let terminal_id = self
                            .panes
                            .get(&id)
                            .and_then(|pane| pane.terminal_runtime())
                            .map(|runtime| runtime.terminal_id.clone());
                        // The agent's own session id, when luvus knows it
                        // exactly: reported by the integration hook, or set
                        // because luvus launched it (resume/fork). `null`
                        // means unbound — nothing is guessed here, so this
                        // doubles as "is this pane's session actually known?"
                        let session = s.agent_session.as_ref().map(|a| a.session_id.clone());
                        arr.push(json!({
                            "pane": id.0.to_string(), "agent": s.agent,
                            "display_agent":self.status_reporter_label(id),
                            "is_agent":self.is_agent_pane(id),
                            "terminal_id": terminal_id,
                            "name": self.agent_name_for(id),
                            // Display text only; target panes by id or alias.
                            "agent_session_title": self.agent_session_title(id),
                            "status": state_str(s.state),
                            "authority":s.identity_source,
                            "state_source":s.state_source,
                            "session": session,
                            "workspace": wi.to_string(), "workspace_name": ws.name,
                            // The one selector that survives reordering:
                            // `workspace` is a positional index that shifts
                            // when an earlier workspace closes, and
                            // `workspace_name` is user-editable.
                            "workspace_id": ws.id,
                            "project": ws.name, "cwd": cwd,
                            "branch": branch, "repo": repo, "worktree": is_worktree,
                            "tab": (ti + 1).to_string(), "focused": id == focus,
                        }));
                    }
                }
            }
            Ok(json!({"type":"agent_list","agents":arr}))
        }
    }

    // Give a pane's agent a live alias (or clear it) so `agent.send` /
    // `agent.keys` / `agent.read` can address it by name. Ephemeral.
    pub(super) fn api_agent_name(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        {
            let pane = self.resolve_pane(p)?.ok_or_else(not_found)?;
            if p.get("clear").and_then(|v| v.as_bool()).unwrap_or(false) {
                self.set_agent_name(pane, None);
                return Ok(
                    json!({"type":"agent_name","pane": pane.0.to_string(), "name": Value::Null}),
                );
            }
            let name = p.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if !valid_agent_name(name) {
                return Err((
                    "invalid_request".to_string(),
                    "name must match [a-z][a-z0-9_-]{0,31}".to_string(),
                ));
            }
            self.set_agent_name(pane, Some(name));
            Ok(json!({"type":"agent_name","pane": pane.0.to_string(), "name": name}))
        }
    }

    // Fork a live agent's native session into a sibling pane. Target
    // resolution matches agent.send/get: alias, pane id, or unique kind.
    pub(super) fn api_agent_fork(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        {
            let pane = self.resolve_agent_target(p)?;
            let focus = match p.get("focus") {
                None => true,
                Some(Value::Bool(v)) => *v,
                Some(_) => {
                    return Err((
                        "invalid_request".to_string(),
                        "focus must be a boolean".to_string(),
                    ))
                }
            };
            let name = match p.get("name") {
                None => None,
                Some(Value::String(v)) if valid_agent_name(v) => Some(v.as_str()),
                Some(_) => {
                    return Err((
                        "invalid_request".to_string(),
                        "name must match [a-z][a-z0-9_-]{0,31}".to_string(),
                    ))
                }
            };
            let axis = match p.get("direction") {
                None | Some(Value::Null) => Axis::Col,
                Some(Value::String(dir)) if dir == "right" => Axis::Col,
                Some(Value::String(dir)) if dir == "down" || dir == "stack" => Axis::Row,
                Some(_) => {
                    return Err((
                        "invalid_request".to_string(),
                        "direction must be right or down".to_string(),
                    ))
                }
            };
            let forked = self
                .fork_agent_pane(pane, axis, focus)
                .map_err(agent_fork_error)?;
            if let Some(alias) = name {
                self.set_agent_name(forked.pane, Some(alias));
            }
            Ok(json!({
                "type": "agent_fork",
                "from": forked.from.0.to_string(),
                "pane": forked.pane.0.to_string(),
                "agent": forked.agent,
                "name": name,
                "workspace": forked.workspace.to_string(),
                "tab": (forked.tab + 1).to_string(),
                "focused": focus,
            }))
        }
    }

    // Submit a prompt to a target agent: paste the text (bracketed when the
    // child asked for it), then send Enter once the paste has landed.
    pub(super) fn api_agent_send(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        {
            reject_api_fields(p, &["target", "text", "strict", "terminal_id"])?;
            let id = self.resolve_agent_target(p)?;
            if !self.is_agent_pane(id) {
                return Err((
                    "agent_not_ready".to_string(),
                    "target pane is not a running agent".to_string(),
                ));
            }
            let text = p.get("text").and_then(|v| v.as_str()).unwrap_or("");
            if text.is_empty() {
                return Err((
                    "invalid_request".to_string(),
                    "agent send text must not be empty".to_string(),
                ));
            }
            let strict = match p.get("strict") {
                None | Some(Value::Bool(false)) => false,
                Some(Value::Bool(true)) => true,
                Some(_) => {
                    return Err((
                        "invalid_request".to_string(),
                        "strict must be a boolean".to_string(),
                    ));
                }
            };
            let pane = self.panes.get(&id).ok_or_else(|| {
                (
                    "send_failed".to_string(),
                    "target pane closed before input was queued".to_string(),
                )
            })?;
            check_agent_terminal_id(p, pane)?;
            if !self.agent_prompt_is_ready(id, strict) {
                return Err(super::agent_workflow::agent_prompt_not_ready_error());
            }
            pane.try_submit_text_with_settle(text, AGENT_MESSAGE_SETTLE)
                .map_err(|message| ("send_failed".to_string(), message))?;
            let (agent, status) = self
                .status
                .get(&id)
                .map(|s| (s.agent.clone(), state_str(s.state).to_string()))
                .unwrap_or_default();
            Ok(json!({"type":"agent_send","pane": id.0.to_string(),
                      "agent": agent, "status": status, "name": self.agent_name_for(id)}))
        }
    }

    /// Send an atomic key batch to an agent, optionally fenced to read coordinates.
    /// Validate every key before comparing the fence or admitting input.
    pub(super) fn api_agent_keys(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        {
            reject_api_fields(p, &["target", "keys", "if_content_revision", "terminal_id"])?;
            let id = self.resolve_agent_target(p)?;
            if !self.is_agent_pane(id) {
                return Err((
                    "agent_not_ready".to_string(),
                    "target pane is not a running agent".to_string(),
                ));
            }
            let keys = p.get("keys").and_then(|v| v.as_array()).ok_or_else(|| {
                (
                    "invalid_request".to_string(),
                    "agent keys must be a non-empty array".to_string(),
                )
            })?;
            if keys.is_empty() {
                return Err((
                    "invalid_request".to_string(),
                    "agent keys must be a non-empty array".to_string(),
                ));
            }
            let mut bytes = Vec::new();
            for key in keys {
                let key = key.as_str().ok_or_else(|| {
                    (
                        "invalid_request".to_string(),
                        "every agent key must be a string".to_string(),
                    )
                })?;
                bytes.extend(key_to_bytes(key).ok_or_else(|| {
                    ("invalid_request".to_string(), format!("unknown key: {key}"))
                })?);
            }
            let fence = match (p.get("if_content_revision"), p.get("terminal_id")) {
                (None, None) => None,
                (Some(revision), Some(terminal_id)) => {
                    let revision = revision.as_u64().ok_or_else(|| {
                        (
                            "invalid_request".to_string(),
                            "if_content_revision must be a non-negative integer".to_string(),
                        )
                    })?;
                    let terminal_id = terminal_id
                        .as_str()
                        .filter(|id| crate::terminal::backend::valid_id(id))
                        .ok_or_else(|| {
                            (
                                "invalid_request".to_string(),
                                "terminal_id must be 32 lowercase hexadecimal characters"
                                    .to_string(),
                            )
                        })?;
                    Some((revision, terminal_id))
                }
                _ => {
                    return Err((
                        "invalid_request".to_string(),
                        "if_content_revision and terminal_id must be supplied together".to_string(),
                    ));
                }
            };
            let pane = self.panes.get(&id).ok_or_else(not_found)?;
            if let Some((expected_revision, expected_terminal)) = fence {
                // The PTY reader advances content_revision under this same lock.
                // Keep it through queue admission, but never through child I/O.
                let engine = pane.engine.lock().map_err(|_| {
                    (
                        "content_revision_conflict".to_string(),
                        format!(
                            "expected terminal_id={expected_terminal} content_revision={expected_revision}; actual unavailable (terminal engine lock failed)"
                        ),
                    )
                })?;
                let actual_revision = pane.content_revision();
                let actual_terminal = pane.terminal_runtime().map(|runtime| runtime.terminal_id);
                if actual_revision != expected_revision
                    || actual_terminal.as_deref() != Some(expected_terminal)
                {
                    return Err((
                        "content_revision_conflict".to_string(),
                        format!(
                            "expected terminal_id={expected_terminal} content_revision={expected_revision}; actual terminal_id={} content_revision={actual_revision}",
                            actual_terminal.as_deref().unwrap_or("null")
                        ),
                    ));
                }
                let sent = pane.try_send(&bytes);
                drop(engine);
                sent.map_err(|message| ("send_failed".to_string(), message))?;
            } else {
                pane.try_send(&bytes)
                    .map_err(|message| ("send_failed".to_string(), message))?;
            }
            Ok(json!({"type":"ok","pane": id.0.to_string()}))
        }
    }

    /// Read an agent's text and terminal coordinates under one engine lock.
    pub(super) fn api_agent_read(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        {
            let id = self.resolve_agent_target(p)?;
            let lines = p.get("lines").and_then(|v| v.as_u64()).unwrap_or(200) as u16;
            // `visible` = the current screen; anything else = recent output
            // (soft wraps joined), the default and best for transcripts.
            //
            // `screen_rows`, never `visible_rows`: the caller is inspecting what
            // the agent is showing now, and fences `agent.keys` on the revision
            // returned beside it. A viewport-relative read hands back an old
            // composer or dialog whenever the pane is scrolled back, while the
            // revision keeps advancing on live output — so every fenced key
            // would be admitted against a frame that is not on the screen (#395).
            let source = p.get("source").and_then(|v| v.as_str()).unwrap_or("recent");
            let (text, content_revision, terminal_id) = self
                .panes
                .get(&id)
                .and_then(|pane| {
                    pane.engine.lock().ok().map(|e| {
                        let text = if source == "visible" {
                            e.screen_rows().join("\n")
                        } else {
                            e.detection_text(lines)
                        };
                        // Capture coordinates with the text, as terminal capture does.
                        (
                            text,
                            Some(pane.content_revision()),
                            pane.terminal_runtime().map(|runtime| runtime.terminal_id),
                        )
                    })
                })
                .unwrap_or_default();
            Ok(
                json!({"type":"agent_read","pane": id.0.to_string(), "text": text,
                "content_revision": content_revision, "terminal_id": terminal_id}),
            )
        }
    }

    // One agent's live info, resolved by name / pane id / kind — what to
    // check before deciding how to answer a blocked agent.
    pub(super) fn api_agent_get(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        {
            let id = self.resolve_agent_target(p)?;
            let s = self.status.get(&id);
            let cwd = self
                .panes
                .get(&id)
                .map(|pn| pn.cwd.display().to_string())
                .unwrap_or_default();
            let (agent, status, authority, state_source) = s
                .map(|s| {
                    (
                        s.agent.clone(),
                        state_str(s.state).to_string(),
                        s.identity_source,
                        s.state_source,
                    )
                })
                .unwrap_or_default();
            let session = s.and_then(|s| s.agent_session.as_ref().map(|a| a.session_id.clone()));
            Ok(json!({"type":"agent","pane": id.0.to_string(),
                      "name": self.agent_name_for(id), "agent": agent,
                      "agent_session_title": self.agent_session_title(id),
                      "status": status, "authority":authority,
                      "state_source":state_source, "session": session, "cwd": cwd}))
        }
    }

    pub(super) fn api_agent_explain(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        {
            reject_api_fields(p, &["target", "pane"])?;
            if p.get("target").is_some() == p.get("pane").is_some() {
                return Err((
                    "invalid_request".to_string(),
                    "agent.explain needs exactly one of target or pane".to_string(),
                ));
            }
            if let Some(target) = p.get("target") {
                let valid = target
                    .as_str()
                    .is_some_and(|target| !target.is_empty() && target.chars().count() <= 128);
                if !valid {
                    return Err((
                        "invalid_request".to_string(),
                        "target must be a non-empty string of at most 128 characters".to_string(),
                    ));
                }
            }
            let id = if p.get("target").is_some() {
                self.resolve_agent_pane(p).ok_or_else(agent_not_found)?
            } else {
                self.resolve_pane(p)?.ok_or_else(not_found)?
            };
            Ok(self.agent_explanation(id))
        }
    }

    pub(super) fn api_agent_report(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        {
            reject_api_fields(
                p,
                &[
                    "pane",
                    "source",
                    "agent",
                    "status",
                    "message",
                    "session_id",
                    "sequence",
                    "ttl_s",
                ],
            )?;
            // `target` is not an accepted field here, so `pane` is the only
            // explicit target and a miss is terminal — the same rule
            // `agent.explain` applies, with no fallback to the focused pane.
            let id = self.resolve_pane(p)?.ok_or_else(not_found)?;
            let source = required_report_source(p)?;
            let agent = p.get("agent").and_then(Value::as_str).ok_or_else(|| {
                (
                    "invalid_request".to_string(),
                    "agent.report needs an agent".to_string(),
                )
            })?;
            if !valid_agent_name(agent) {
                return Err((
                    "invalid_request".to_string(),
                    "agent must match [a-z][a-z0-9_-]{0,31}".to_string(),
                ));
            }
            let state = p
                .get("status")
                .and_then(Value::as_str)
                .and_then(parse_agent_wait_state)
                .ok_or_else(|| {
                    (
                        "invalid_request".to_string(),
                        "status must be idle, working, blocked, or done".to_string(),
                    )
                })?;
            let message = optional_bounded_string(p, "message", MAX_AGENT_REPORT_MESSAGE_CHARS)?;
            let session_id = optional_bounded_string(p, "session_id", 512)?;
            let ttl_s = p.get("ttl_s").and_then(Value::as_u64).unwrap_or(3600);
            if !(1..=MAX_AGENT_REPORT_TTL_S).contains(&ttl_s) {
                return Err((
                    "invalid_request".to_string(),
                    "ttl_s must be between 1 and 86400".to_string(),
                ));
            }
            let now = Instant::now();
            let current = self
                .status
                .get(&id)
                .and_then(|status| status.agent_report.as_ref());
            if current.is_some_and(|report| report.source != source) {
                return Err((
                    "authority_conflict".to_string(),
                    "another integration owns this pane; release it first".to_string(),
                ));
            }
            let sequence = match p.get("sequence") {
                Some(Value::Number(number)) => number.as_u64().ok_or_else(|| {
                    (
                        "invalid_request".to_string(),
                        "sequence must be a non-negative integer".to_string(),
                    )
                })?,
                Some(_) => {
                    return Err((
                        "invalid_request".to_string(),
                        "sequence must be a non-negative integer".to_string(),
                    ))
                }
                None => current.map_or(1, |report| report.sequence.saturating_add(1)),
            };
            if current.is_some_and(|report| sequence <= report.sequence) {
                return Err((
                    "stale_report".to_string(),
                    "sequence must increase for this authority".to_string(),
                ));
            }
            let (changed, cwd, project, branch) = {
                let status = self.status.get_mut(&id).ok_or_else(not_found)?;
                let changed = status.state != state || status.agent != agent;
                status.agent = agent.to_string();
                status.state = state;
                // Reports can change admission without any new terminal bytes.
                status.prompt_evidence = if state == State::Blocked {
                    detect::PromptEvidence::Blocked
                } else {
                    detect::PromptEvidence::Unknown
                };
                status.force_detect = true;
                status.last_detect_generation = None;
                status.candidate = state;
                status.candidate_since = now;
                status.prev_working = state == State::Working;
                status.done = state == State::Done;
                status.identity_source = "integration_report";
                status.state_source = "integration_report";
                status.rule_priority = None;
                status.rule_region = None;
                status.blocked_hint = (state == State::Blocked).then(|| message.clone()).flatten();
                status.agent_report = Some(AgentReport {
                    source: source.clone(),
                    agent: agent.to_string(),
                    state,
                    message: message.clone(),
                    sequence,
                    expires_at: now + Duration::from_secs(ttl_s),
                });
                if let Some(session_id) = session_id.as_ref() {
                    status.agent_session = Some(AgentSession {
                        agent: agent.to_string(),
                        session_id: session_id.clone(),
                    });
                }
                let cwd = self
                    .panes
                    .get(&id)
                    .map(|pane| pane.cwd.display().to_string())
                    .unwrap_or_default();
                let (project, branch) = self
                    .workspace_of_pane(id)
                    .map(|workspace| (workspace.name.clone(), workspace.branch.clone()))
                    .unwrap_or_default();
                (changed, cwd, project, branch)
            };
            self.note_automation_run_session(id);
            self.emit_event(
                "agent.authority_reported",
                json!({"pane":id.0.to_string(), "source":source, "agent":agent, "status":state_str(state), "sequence":sequence, "ttl_s":ttl_s}),
            );
            log_agent_authority(id, agent, crate::logging::Outcome::Ok);
            self.reconcile_durable_active_targets(Some(id));
            if changed {
                self.emit_event(
                    "pane.agent_status_changed",
                    json!({"pane":id.0.to_string(), "status":state_str(state), "agent":agent, "cwd":cwd, "project":project, "branch":branch, "authority":"integration_report"}),
                );
                self.wake_active_agent_automations(id);
            }
            self.check_agent_waits(id);
            Ok(json!({
                "type":"agent_report", "pane":id.0.to_string(),
                "agent":agent, "status":state_str(state), "source":source,
                "sequence":sequence, "ttl_s":ttl_s,
            }))
        }
    }

    pub(super) fn api_agent_release(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        {
            reject_api_fields(p, &["pane", "source"])?;
            // `target` is not an accepted field here, so `pane` is the only
            // explicit target and a miss is terminal — the same rule
            // `agent.explain` applies, with no fallback to the focused pane.
            let id = self.resolve_pane(p)?.ok_or_else(not_found)?;
            let source = required_report_source(p)?;
            let status = self.status.get_mut(&id).ok_or_else(not_found)?;
            let Some(report) = status.agent_report.as_ref() else {
                return Err((
                    "not_found".to_string(),
                    "pane has no integration authority".to_string(),
                ));
            };
            if report.source != source {
                return Err((
                    "authority_conflict".to_string(),
                    "source does not own this pane".to_string(),
                ));
            }
            status.agent_report = None;
            status.force_detect = true;
            let agent = status.agent.clone();
            self.emit_event(
                "agent.authority_released",
                json!({"pane":id.0.to_string(), "source":source, "reason":"released"}),
            );
            log_agent_authority(id, &agent, crate::logging::Outcome::Ok);
            Ok(json!({"type":"agent_release", "pane":id.0.to_string()}))
        }
    }

    pub(super) fn api_agent_wait(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        Err((
            "internal".to_string(),
            "agent.wait must be dispatched through the event-driven waiter".to_string(),
        ))
    }

    // Resumable sessions discovered on disk (the AGENTS sidebar list).
    pub(super) fn api_agent_sessions(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        {
            self.refresh_resumable();
            let arr: Vec<Value> = self
                .resumable
                .iter()
                .map(|s| {
                    json!({
                        "agent": s.agent,
                        "session_id": s.session_id,
                        "cwd": s.cwd.display().to_string(),
                    })
                })
                .collect();
            Ok(json!({"type":"session_list","sessions":arr}))
        }
    }

    pub(super) fn api_agent_resume(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        {
            self.refresh_resumable();
            let sid = p.get("session_id").and_then(|v| v.as_str()).unwrap_or("");
            let idx = self.resumable.iter().position(|s| s.session_id == sid);
            match idx {
                Some(i) => {
                    self.resume_session(i);
                    Ok(json!({"type":"ok"}))
                }
                None => Err((
                    "not_found".to_string(),
                    "no resumable session with that id".to_string(),
                )),
            }
        }
    }
}

impl App {
    /// Cached process identity for a pane. Callers that need a first or refreshed
    /// observation queue `request_proc_scan_if_stale`; this getter itself does no
    /// IO and returns executable names rather than full argv, which may contain
    /// credentials or prompts.
    pub(crate) fn pane_processes(&self, id: PaneId) -> Value {
        let runtime = self
            .panes
            .get(&id)
            .and_then(crate::terminal::pty::Pane::terminal_runtime);
        let observed = self.proc_commands.get(&id);
        let pane = self.panes.get(&id);
        let (private, program) = match pane.map(|pane| pane.resume().lock()) {
            Some(Ok(resume)) => (
                resume.hide_process_arguments(),
                resume
                    .command()
                    .map(|command| command.program_name().to_string()),
            ),
            Some(Err(_)) => (true, None),
            None => (false, None),
        };
        // The cache contains joined argv. Even its last path component
        // can be a secret, so only use structured names for private panes.
        let executables = if private {
            let mut names = Vec::new();
            for token in pane
                .map(|p| p.command.as_str())
                .into_iter()
                .chain(program.as_deref())
            {
                let name = crate::detect::binary_name(token);
                if !name.is_empty() && !names.iter().any(|item| item == name) {
                    names.push(name.to_owned());
                }
            }
            names
        } else {
            observed
                .map(|commands| process_executables(commands))
                .unwrap_or_default()
        };
        json!({
            "type":"pane_processes",
            "pane":id.0.to_string(),
            "terminal_id":runtime.as_ref().map(|runtime| runtime.terminal_id.clone()),
            "root_process":runtime.as_ref().map(|runtime| json!({
                "pid":runtime.pid,
                "start_marker":runtime.start_marker,
            })),
            "scan":if observed.is_some() { "observed" } else { "unavailable" },
            "executables":executables,
            "arguments_exposed":false,
        })
    }

    pub(crate) fn agent_explanation(&self, id: PaneId) -> Value {
        let Some(status) = self.status.get(&id) else {
            return json!({"type":"agent_explanation", "pane":id.0.to_string(), "available":false});
        };
        let now = Instant::now();
        let report = status.agent_report.as_ref();
        let identity_confidence = match status.identity_source {
            "integration_report" | "process_tree" => "authoritative",
            "launch_command" | "osc_title" => "high",
            "screen_text" | "prior_identity" => "heuristic",
            _ => "none",
        };
        let state_confidence = match status.state_source {
            "integration_report" | "program_status" => "authoritative",
            "manifest_rule" => "high",
            "shell_activity" => "heuristic",
            _ => "none",
        };
        json!({
            "type":"agent_explanation",
            "pane":id.0.to_string(),
            "available":true,
            "agent":status.agent,
            "status":state_str(status.state),
            "identity":{"source":status.identity_source, "confidence":identity_confidence},
            "state_evidence":{
                "source":status.state_source,
                "confidence":state_confidence,
                "rule_priority":status.rule_priority,
                "rule_region":status.rule_region,
                "blocked_hint":status.blocked_hint,
            },
            "program_status":status.program_status.as_ref().map(|store| {
                store.records().map(|record| json!({
                    "id":record.id,
                    "state":match record.state {
                        crate::terminal::program_status::ProgramState::Idle => "idle",
                        crate::terminal::program_status::ProgramState::Working => "working",
                        crate::terminal::program_status::ProgramState::Blocked => "blocked",
                        crate::terminal::program_status::ProgramState::Done => "done",
                        crate::terminal::program_status::ProgramState::Error => "error",
                    },
                    "kind":record.kind,
                    "progress":record.progress,
                    "app":record.app,
                    "effective_app":store.inherited_app(record),
                    "title":record.title,
                    "message":record.message,
                })).collect::<Vec<_>>()
            }),
            "authority":report.map(|report| json!({
                "source":report.source,
                "sequence":report.sequence,
                "message":report.message,
                "expires_in_ms":report.expires_at.saturating_duration_since(now).as_millis().min(u64::MAX as u128) as u64,
            })),
            "session":status.agent_session.as_ref().map(|session| json!({
                "agent":session.agent,
                "id":session.session_id,
            })),
        })
    }

    /// The display label for `pane`: a terminal-backend title when present,
    /// otherwise the live alias set by `agent.name`.
    pub(crate) fn agent_name_for(&self, pane: PaneId) -> Option<&str> {
        self.backend_labels
            .get(&pane)
            .map(String::as_str)
            .or_else(|| {
                self.agent_names
                    .iter()
                    .find_map(|(name, p)| (*p == pane).then_some(name.as_str()))
            })
    }

    /// The pane's live session title, trimmed, if non-empty. An authoritative
    /// OSC 7501 program-status `title` wins over terminal OSC 0/2 (which may
    /// still hold the parent shell's prompt title), followed by a
    /// module-provided title (`ui.agent_title.push`). Luvus pane aliases
    /// (`=name`) are never used as a title. The AGENTS sidebar shows this in
    /// place of the meta line when the "show agent session title" setting is on
    /// (`config.layout.agent_title`).
    pub(crate) fn pane_title(&self, pane: PaneId) -> Option<String> {
        if let Some(title) = self.program_status_title(pane) {
            return Some(title);
        }
        let terminal = self
            .panes
            .get(&pane)
            .and_then(|p| p.engine.lock().ok().and_then(|e| e.title()));
        self.pane_title_after_status(pane, terminal.as_deref())
    }

    /// Same resolution as [`Self::pane_title`], using a terminal title already
    /// captured under the engine lock with the pending program-status store.
    pub(crate) fn pane_title_with_terminal(
        &self,
        pane: PaneId,
        terminal_title: Option<&str>,
    ) -> Option<String> {
        if let Some(title) = self.program_status_title(pane) {
            return Some(title);
        }
        self.pane_title_after_status(pane, terminal_title)
    }

    fn program_status_title(&self, pane: PaneId) -> Option<String> {
        self.program_status_has_authority(pane)
            .then(|| {
                self.status
                    .get(&pane)
                    .and_then(|s| s.program_status.as_ref())
                    .and_then(|store| store.effective_title())
            })
            .flatten()
            .map(|s| strip_title_icon(&crate::terminal::program_status::display_message(s)))
            .filter(|s| !s.is_empty())
    }

    fn pane_title_after_status(
        &self,
        pane: PaneId,
        terminal_title: Option<&str>,
    ) -> Option<String> {
        if let Some(title) = terminal_title
            .map(strip_title_icon)
            .filter(|title| !title.is_empty())
        {
            return Some(title);
        }
        if let Some(title) = self
            .agent_title_panes
            .get(&pane)
            .map(|title| strip_title_icon(&title.text))
            .filter(|title| !title.is_empty())
        {
            return Some(title);
        }
        let session = self.status.get(&pane)?.agent_session.as_ref()?;
        self.agent_row_title_for_session(&session.agent, &session.session_id)
            .map(strip_title_icon)
            .filter(|title| !title.is_empty())
    }

    /// Whether `pane` currently hosts a recognised agent (detection) or a bound
    /// agent session — the same test `agent.list` uses to decide what is an agent.
    pub(crate) fn is_agent_pane(&self, pane: PaneId) -> bool {
        self.status.get(&pane).is_some_and(|s| {
            self.manifests.is_agent(&s.agent)
                || s.agent_session.is_some()
                || s.agent_report.is_some()
        })
    }

    /// Read-only result visibility is separate from trusted live-agent identity.
    /// A retained done/error record must not reject agent.start in an idle shell.
    pub(crate) fn is_status_reporter_pane(&self, pane: PaneId) -> bool {
        self.is_agent_pane(pane)
            || self
                .status
                .get(&pane)
                .and_then(|s| s.program_status.as_ref())
                .is_some_and(|store| !store.is_empty())
    }

    pub(crate) fn status_reporter_label(&self, pane: PaneId) -> Option<&str> {
        let s = self.status.get(&pane)?;
        if self.is_agent_pane(pane) {
            return Some(&s.agent);
        }
        // Any output can claim `app=claude` or `app=cursor-agent`. Only
        // process or session evidence may put a known agent's name — id or
        // alias — on a row that offers inline answers.
        s.program_status
            .as_ref()?
            .effective_projection()
            .map(|(_, app, _)| {
                app.filter(|app| !self.manifests.identifies_agent(app))
                    .unwrap_or("program")
            })
    }

    /// Resolve an `agent.*` `target` param (a live alias or a numeric pane id) to a
    /// pane that still exists. Readiness (is it an agent?) is left to the caller so
    /// each method can return its own precise error.
    pub(in crate::app::dispatch) fn resolve_agent_pane(&self, p: &Value) -> Option<PaneId> {
        let t = p.get("target").and_then(|v| v.as_str())?;
        self.agent_names
            .get(t)
            .copied()
            .or_else(|| t.parse::<u32>().ok().map(PaneId))
            .filter(|id| self.panes.contains_key(id))
    }

    /// Resolve a target to a single pane: a live alias, a numeric pane id, or an
    /// agent **kind** (`claude`, `kimi`, …) when exactly one live agent is that
    /// kind. Two agents of the same kind are ambiguous, so the error names the
    /// candidates and asks for a pane id or a name.
    pub(crate) fn resolve_agent_target(&self, p: &Value) -> Result<PaneId, (String, String)> {
        let t = p.get("target").and_then(|v| v.as_str()).unwrap_or("");
        if t.is_empty() {
            return Err(agent_not_found());
        }
        // An alias or pane id wins outright.
        if let Some(id) = self.resolve_agent_pane(p) {
            return Ok(id);
        }
        // Otherwise treat the target as an agent kind and match live agents.
        let mut hits: Vec<PaneId> = Vec::new();
        for ws in self.workspaces.iter() {
            for tab in ws.tabs.iter() {
                for id in tab.layout.leaves() {
                    if self.status.get(&id).is_some_and(|s| s.agent == t) && self.is_agent_pane(id)
                    {
                        hits.push(id);
                    }
                }
            }
        }
        match hits.as_slice() {
            [] => Err(agent_not_found()),
            [one] => Ok(*one),
            many => {
                let list = many
                    .iter()
                    .map(|id| {
                        let cwd = self
                            .panes
                            .get(id)
                            .map(|pn| pn.cwd.display().to_string())
                            .unwrap_or_default();
                        format!("p{} ({cwd})", id.0)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                Err((
                    "ambiguous_target".to_string(),
                    format!("{t} matches several agents ({list}). Use a pane id or a name."),
                ))
            }
        }
    }
}
