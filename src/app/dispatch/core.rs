//! Core JSON API handlers.

use super::params::*;
use super::*;

impl App {
    pub(super) fn api_ping(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        Ok(json!({
            "type":"pong",
            "version": env!("CARGO_PKG_VERSION"),
            "protocol":1,
            "client_protocol":crate::ipc::protocol::PROTOCOL_VERSION,
            "session": crate::session::display_name()
        }))
    }

    pub(super) fn api_uhp_capabilities(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        {
            reject_api_fields(p, &[])?;
            let mut capabilities =
                crate::api::capabilities(crate::ipc::api::current_sequence(&self.events));
            if let Some(object) = capabilities.as_object_mut() {
                object.insert("session".into(), json!(crate::session::display_name()));
                object.insert(
                    "server_generation".into(),
                    json!(self.backend_server_generation),
                );
            }
            Ok(capabilities)
        }
    }

    pub(super) fn api_config_get(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        {
            reject_api_fields(p, &[])?;
            Ok(json!({"type":"config", "config":self.config}))
        }
    }

    pub(super) fn api_config_patch(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        {
            reject_api_fields(p, &["patch"])?;
            let patch = p.get("patch").ok_or_else(|| {
                (
                    "invalid_request".to_string(),
                    "config.patch needs a patch object".to_string(),
                )
            })?;
            let next = patched_config(&self.config, patch)?;
            self.apply_socket_config(next, Some(patch))?;
            Ok(json!({"type":"config", "config":self.config}))
        }
    }

    pub(super) fn api_server_reload_config(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        {
            reject_api_fields(p, &[])?;
            let next = crate::config::load();
            self.apply_socket_config(next, None)?;
            Ok(json!({"type":"config_reloaded", "config":self.config}))
        }
    }

    pub(super) fn api_server_agent_manifests(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        {
            reject_api_fields(p, &[])?;
            Ok(json!({
                "type":"agent_manifests",
                "rules":self.manifests.rule_count(),
                "agents":self.manifests.agent_names(),
            }))
        }
    }

    pub(super) fn api_server_reload_agent_manifests(
        &mut self,
        method: &str,
        p: &Value,
    ) -> DispatchResult {
        let _ = (method, p);
        {
            reject_api_fields(p, &[])?;
            let manifests = crate::detect::Manifests::load(&crate::persist::ensure_manifests_dir());
            self.apply_socket_manifests(manifests);
            let rules = self.manifests.rule_count();
            Ok(json!({"type":"agent_manifests_reloaded","rules":rules}))
        }
    }

    /// Owner-local wakeup used after a machine catalog commit. This method is
    /// intentionally absent from public capability discovery and UHP routing:
    /// the catalog stays client-owned and the server only relays a revision.
    pub(super) fn api_machine_catalog_changed(
        &mut self,
        method: &str,
        p: &Value,
    ) -> DispatchResult {
        let _ = method;
        reject_api_fields(p, &["revision"])?;
        let revision = p
            .get("revision")
            .and_then(Value::as_u64)
            .filter(|revision| *revision > 0)
            .ok_or_else(|| {
                (
                    "invalid_request".to_string(),
                    "revision must be a positive integer".to_string(),
                )
            })?;
        self.pending_machine_catalog_revision = Some(
            self.pending_machine_catalog_revision
                .map_or(revision, |pending| pending.max(revision)),
        );
        Ok(json!({"type":"ok"}))
    }

    pub(super) fn api_session_snapshot(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = (method, p);
        {
            reject_api_fields(p, &[])?;
            Ok(self.runtime_snapshot())
        }
    }

    pub(super) fn api_server_stop(&mut self, method: &str, p: &Value) -> DispatchResult {
        let _ = method;
        // `restart: true` comes from a caller that starts the replacement
        // itself, so attached terminals wait for it instead of exiting.
        let restart = match p.get("restart") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(restart)) => *restart,
            Some(_) => {
                return Err((
                    "invalid_request".to_string(),
                    "restart must be a boolean".to_string(),
                ))
            }
        };
        self.should_quit = true;
        self.restart_requested = restart;
        Ok(json!({"type":"ok"}))
    }
}

impl App {
    /// One coherent, sequence-fenced model for orchestrators. Unlike the
    /// presentation-oriented list methods this spans every workspace and tab,
    /// includes non-terminal views explicitly, and never reads terminal text.
    pub(crate) fn runtime_snapshot(&self) -> Value {
        // Invert once per snapshot rather than scanning every alias per pane.
        // Backend titles intentionally do not override operator-assigned names.
        let agent_names: HashMap<_, _> = self
            .agent_names
            .iter()
            .map(|(name, pane)| (*pane, name))
            .collect();
        let mut workspaces = Vec::with_capacity(self.workspaces.len());
        for (workspace_index, workspace) in self.workspaces.iter().enumerate() {
            let mut tabs = Vec::with_capacity(workspace.tabs.len());
            for (tab_index, tab) in workspace.tabs.iter().enumerate() {
                let kind = if tab.is_git() {
                    "git"
                } else if tab.is_orch() {
                    "orchestration"
                } else if tab.is_mission() {
                    "mission_control"
                } else {
                    "panes"
                };
                let panes: Vec<Value> = tab
                    .layout
                    .leaves()
                    .into_iter()
                    .map(|pane_id| {
                        if let Some(pane) = self.panes.get(&pane_id) {
                            let runtime = pane.terminal_runtime();
                            let status = self.status.get(&pane_id);
                            let agent_session_title = self.agent_session_title(pane_id);
                            json!({
                                "pane_id":pane_id.0.to_string(),
                                "kind":"terminal",
                                "focused":workspace_index == self.active_ws
                                    && tab_index == workspace.active_tab
                                    && tab.layout.focus == pane_id,
                                "cwd":pane.cwd.display().to_string(),
                                "terminal_id":runtime.as_ref().map(|runtime| runtime.terminal_id.clone()),
                                "root_process":runtime.as_ref().map(|runtime| json!({
                                    "pid":runtime.pid,
                                    "start_marker":runtime.start_marker,
                                })),
                                "content_revision":pane.content_revision(),
                                "agent_name":agent_names.get(&pane_id).copied(),
                                "agent":status.map(|status| status.agent.clone()),
                                "is_agent":self.is_agent_pane(pane_id),
                                "agent_status":status.map(|status| state_str(status.state)),
                                "agent_session_title":agent_session_title,
                                "agent_authority":status.map(|status| status.identity_source),
                                "agent_session":status.and_then(|status| status.agent_session.as_ref().map(|session| session.session_id.clone())),
                            })
                        } else {
                            json!({
                                "pane_id":pane_id.0.to_string(),
                                "kind":"view",
                                "focused":workspace_index == self.active_ws
                                    && tab_index == workspace.active_tab
                                    && tab.layout.focus == pane_id,
                            })
                        }
                    })
                    .collect();
                tabs.push(json!({
                    "index":tab_index + 1,
                    "name":tab.name,
                    "kind":kind,
                    "active":tab_index == workspace.active_tab,
                    "panes":panes,
                }));
            }
            workspaces.push(json!({
                "index":workspace_index + 1,
                "name":workspace.name,
                "cwd":workspace.cwd.display().to_string(),
                "branch":workspace.branch,
                "pinned":workspace.pinned,
                "active":workspace_index == self.active_ws,
                "tabs":tabs,
            }));
        }
        json!({
            "type":"session_snapshot",
            "protocol":{
                "name":crate::api::PROTOCOL_NAME,
                "major":crate::api::PROTOCOL_MAJOR,
                "minor":crate::api::PROTOCOL_MINOR,
            },
            "session":crate::session::display_name(),
            "server_generation":self.backend_server_generation,
            "event_sequence":crate::ipc::api::current_sequence(&self.events),
            "workspaces":workspaces,
        })
    }

    pub(in crate::app) fn apply_socket_config(
        &mut self,
        next: crate::config::Config,
        persist_patch: Option<&Value>,
    ) -> Result<(), (String, String)> {
        let prefix = keys::PrefixSpec::parse(&next.prefix).ok_or_else(|| {
            (
                "invalid_request".to_string(),
                "config prefix must be F1-F12 or a valid Ctrl/Alt chord".to_string(),
            )
        })?;
        keys::validate_direct_keybindings(&next.direct_keybindings)
            .map_err(|message| ("invalid_request".to_string(), message))?;
        let provider_changed = next.worktree != self.config.worktree;
        crate::worktree::validate_config(&next.worktree, provider_changed.then_some(&self.modules))
            .map_err(|message| ("invalid_request".to_string(), message))?;
        if self.theme_registry.get(&next.theme).is_none() && next.theme != "terminal" {
            return Err((
                "invalid_request".to_string(),
                format!("theme `{}` is not installed", next.theme),
            ));
        }
        for (field, name) in [
            ("theme_follow.dark", next.theme_follow.dark.as_str()),
            ("theme_follow.light", next.theme_follow.light.as_str()),
        ] {
            if next.theme_follow.auto_switch
                && !name.is_empty()
                && self.theme_registry.get(name).is_none()
            {
                return Err((
                    "invalid_request".to_string(),
                    format!("{field} `{name}` is not installed"),
                ));
            }
        }
        let theme = self.theme_registry.theme_or_default(&next.theme);
        let sidebars = Sidebars::from_config(&next.sidebars());
        let keymap = keys::build_keymap(&next.keybindings);
        let direct_keymap = keys::build_direct_keymap(&next.direct_keybindings);
        let history_budget = next.scrollback_bytes();
        self.set_effective_theme(&next.theme, theme);
        self.catalog = crate::i18n::by_code(&next.language);
        crate::terminal::kitty_graphics::set_hidden_image_marker(self.catalog.image_hidden);
        self.prefix = prefix;
        self.keymap = keymap;
        self.direct_keymap = direct_keymap;
        self.sidebars = sidebars;
        self.file_tree.show_hidden = next.layout.files_show_hidden;
        self.file_tree.scroll = 0;
        self.apply_agents_filter(next.agents_active_only);
        self.apply_agents_scope(next.agents_this_workspace);
        crate::layout::set_gaps(next.layout.col_gap, next.layout.row_gap);
        for pane in self.panes.values() {
            pane.set_history_budget(history_budget);
        }
        let resume_turning_off = !next.session.program_resume;
        let resume_was_enabled = self.config.session.program_resume;
        let resume_had_hints = self.panes.values().any(|pane| {
            pane.resume()
                .lock()
                .ok()
                .is_some_and(|resume| resume.command().is_some())
        });
        crate::terminal::program_resume::set_enabled(next.session.program_resume);
        if resume_turning_off {
            let mut cleanup = Vec::new();
            self.resume_watches.clear();
            for pane in self.panes.values() {
                if let Ok(mut resume) = pane.resume().lock() {
                    cleanup.extend(resume.clear_reports());
                }
            }
            crate::terminal::program_resume::remove_resume_paths(&cleanup);
            if resume_was_enabled || resume_had_hints {
                self.session_dirty = true;
                self.persist_session_now = true;
            }
        }
        self.config = next;
        self.refresh_host_draw();
        if let Some(colors) = self.host_terminal_colors.clone() {
            self.apply_terminal_colors(&colors);
        }
        self.changelog_rows = None;
        if let Some(patch) = persist_patch {
            self.persist_config_patch(patch);
        } else {
            self.reset_config_baseline();
        }
        self.emit_event("config.changed", json!({}));
        Ok(())
    }

    pub(in crate::app) fn apply_socket_manifests(&mut self, manifests: crate::detect::Manifests) {
        self.manifests = manifests;
        for status in self.status.values_mut() {
            status.force_detect = true;
        }
        self.emit_event(
            "server.agent_manifests_reloaded",
            json!({"rules":self.manifests.rule_count()}),
        );
    }
}

#[cfg(test)]
mod machine_catalog_notification_tests {
    use super::*;

    #[test]
    fn catalog_revision_wakeup_coalesces_to_the_newest_commit() {
        let _env = crate::persist::test_env("machine-catalog-wakeup");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();

        app.dispatch("__machine.catalog_changed", &json!({"revision": 8}))
            .unwrap();
        app.dispatch("__machine.catalog_changed", &json!({"revision": 7}))
            .unwrap();
        app.dispatch("__machine.catalog_changed", &json!({"revision": 11}))
            .unwrap();

        assert_eq!(app.pending_machine_catalog_revision, Some(11));
    }

    #[test]
    fn catalog_revision_wakeup_rejects_invalid_payloads() {
        let _env = crate::persist::test_env("machine-catalog-wakeup-invalid");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();

        assert!(app
            .dispatch("__machine.catalog_changed", &json!({"revision": 0}))
            .is_err());
        assert!(app
            .dispatch(
                "__machine.catalog_changed",
                &json!({"revision": 1, "host": "private.example"})
            )
            .is_err());
        assert_eq!(app.pending_machine_catalog_revision, None);
    }
}
