//! The orchestration **board** tab (docs/22, ORCH-7): a ratatui dashboard for the
//! task ledger + path leases, rendered from `App.orch`. It follows the git-tab
//! pattern (`Tab::is_git`) — a placeholder-leaf tab with no real panes — so every
//! `layout()` path is untouched. **Interactive**: a task cursor (`j/k`, click) with
//! action keys — `s` start · `d` done · `m` merge · `⏎` jump · `x` release — so the
//! whole flow is drivable from the UI, not only the `luvus task …` CLI.

use super::*;
use crate::orch::{TaskCompletionSource, TaskStatus, TaskWorkerMode, WorkspaceWorkerBinding};
use crate::shell_syntax::ShellSyntax;

#[derive(Debug)]
pub struct TaskStartResult {
    pub pane: PaneId,
    pub cwd: std::path::PathBuf,
    pub mode: TaskWorkerMode,
    pub workspace_id: String,
    pub tab_id: String,
    pub worktree: Option<String>,
    pub branch: Option<String>,
}

struct PreparedTaskStart {
    result: TaskStartResult,
    rollback: TaskStartRollback,
}

enum TaskStartRollback {
    Reused,
    Tab,
    Workspace {
        workspace_id: String,
    },
    Worktree {
        workspace_id: String,
        repo: std::path::PathBuf,
        path: std::path::PathBuf,
        branch: String,
        worktree_created: bool,
        branch_created: bool,
    },
}

struct TaskStartSelection {
    workspace_id: String,
    tab_id: String,
    pane: Option<PaneId>,
    zoomed: bool,
}

enum TaskAgentLaunch {
    Manual { agent: String, briefing: String },
    Automation(AutomationWorkerLaunch),
}

pub enum TaskRetryResult {
    Task(crate::orch::Task),
    AutomationRun(crate::automation::AutomationRun),
}

impl App {
    /// Retry a terminal task without rewriting its previous work. Manual tasks
    /// are atomically returned to the queue. Automation-owned tasks create a
    /// new immutable run from the original run's captured contract.
    pub fn retry_task(&mut self, id: &str) -> Result<TaskRetryResult, (String, String)> {
        let task = self
            .orch
            .validate_retry(id)
            .map_err(|reject| (reject.code.to_string(), reject.message))?
            .clone();
        if let Some(provenance) = task.automation {
            if self.workspaces.is_empty() {
                return Err(("no_session".into(), "no active session".into()));
            }
            let now = crate::automation::unix_now();
            let run = self
                .automation
                .request_retry(&provenance.run_id, now)
                .map_err(|reject| (reject.code.to_string(), reject.message))?;
            self.persist_automation();
            self.emit_event(
                "automation.run_queued",
                serde_json::json!({
                    "automation_id": run.automation_id,
                    "run_id": run.id,
                    "scheduled_at": run.scheduled_at,
                    "retry_of": run.retry_of,
                }),
            );
            self.start_automation_run(&run.id, now);
            let run = self.automation.run(&run.id).cloned().unwrap_or(run);
            self.invalidate_task_gate(id);
            return Ok(TaskRetryResult::AutomationRun(run));
        }

        let mut candidate = self.orch.clone();
        let task = candidate
            .retry_task(id)
            .map_err(|reject| (reject.code.to_string(), reject.message))?;
        candidate
            .try_save()
            .map_err(|error| ("persist_failed".to_string(), error.to_string()))?;
        self.orch = candidate;
        self.invalidate_task_gate(id);
        self.emit_event(
            "task.retried",
            serde_json::json!({"id": task.id, "attempt": task.attempt}),
        );
        Ok(TaskRetryResult::Task(task))
    }

    pub(crate) fn invalidate_task_gate(&mut self, id: &str) {
        if let Some(active) = self.task_gates_inflight.get(id) {
            active
                .cancelled
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }

    pub(crate) fn release_task_to_queue(
        &mut self,
        id: &str,
    ) -> Result<crate::orch::Task, crate::orch::Reject> {
        let task = self.orch.release_task(id)?;
        self.invalidate_task_gate(id);
        Ok(task)
    }

    pub(crate) fn delete_task_and_gate(
        &mut self,
        id: &str,
    ) -> Result<crate::orch::Task, crate::orch::Reject> {
        let task = self.orch.delete_task(id)?;
        self.invalidate_task_gate(id);
        Ok(task)
    }

    /// Open (or focus, if already open) the orchestration board in the active
    /// workspace. There's one board per workspace; the ledger behind it is global.
    pub fn open_orch_board(&mut self) {
        let ws = &self.workspaces[self.active_ws];
        if let Some(i) = ws.tabs.iter().position(Tab::is_orch) {
            self.workspaces[self.active_ws].active_tab = i;
            return;
        }
        let placeholder = PaneId::alloc(); // never inserted into `panes`
        let ws = &mut self.workspaces[self.active_ws];
        ws.tabs.push(Tab {
            id: crate::ids::public_id("tab"),
            layout: TileLayout::new(placeholder),
            git: None,
            orch: true,
            mission: false,
            name: None,
        });
        ws.active_tab = ws.tabs.len() - 1;
        self.zoomed = false;
        self.orch_scroll = 0;
        self.session_dirty = true;
    }

    /// Cached project identity for one workspace. No Git command or filesystem
    /// probe runs here: workspace creation already resolved worktree membership.
    pub(crate) fn task_project_at(&self, workspace: usize) -> Option<crate::orch::TaskProject> {
        let workspace = self.workspaces.get(workspace)?;
        let root = workspace
            .worktree
            .as_ref()
            .map(|membership| membership.common_dir.as_path())
            .unwrap_or(workspace.cwd.as_path());
        Some(crate::orch::TaskProject {
            workspace_id: workspace.id.clone(),
            root: root.display().to_string(),
        })
    }

    /// Pick a workspace for a request with no explicit workspace or pane.
    /// Multiple non-Git projects remain ambiguous. A sole Git project may be
    /// selected only while one of its workspaces is focused; this ignores an
    /// incidental launch-directory workspace without guessing across repos.
    pub(crate) fn implicit_task_workspace_index(&self) -> Result<Option<usize>, ()> {
        let Some(active) = self.workspaces.get(self.active_ws) else {
            return Ok(None);
        };

        let mut project_roots: Vec<&std::path::Path> = Vec::new();
        for workspace in &self.workspaces {
            let root = workspace
                .worktree
                .as_ref()
                .map(|membership| membership.common_dir.as_path())
                .unwrap_or(workspace.cwd.as_path());
            if !project_roots
                .iter()
                .any(|known| crate::platform::same_path(known, root))
            {
                project_roots.push(root);
            }
        }
        if project_roots.len() <= 1 {
            return Ok(Some(self.active_ws));
        }

        let Some(active_repo) = active.worktree.as_ref() else {
            return Err(());
        };
        let mut repository_roots: Vec<&std::path::Path> = Vec::new();
        for workspace in &self.workspaces {
            let Some(membership) = workspace.worktree.as_ref() else {
                continue;
            };
            let root = membership.common_dir.as_path();
            if !repository_roots
                .iter()
                .any(|known| crate::platform::same_path(known, root))
            {
                repository_roots.push(root);
            }
        }
        (project_roots.len() == 2
            && repository_roots.len() == 1
            && crate::platform::same_path(repository_roots[0], active_repo.common_dir.as_path()))
        .then_some(self.active_ws)
        .ok_or(())
        .map(Some)
    }

    /// Resolve the workspace that owns a task and bind projectless legacy tasks
    /// only when the choice is explicit or the session contains one project.
    fn resolve_task_workspace(
        &mut self,
        task_id: &str,
        requested_workspace: Option<&str>,
    ) -> Result<String, (String, String)> {
        let existing = self
            .orch
            .task(task_id)
            .ok_or_else(|| ("not_found".to_string(), format!("no such task: {task_id}")))?
            .project
            .clone();

        let requested = requested_workspace
            .map(|id| {
                self.workspaces
                    .iter()
                    .position(|workspace| workspace.id == id)
                    .ok_or_else(|| {
                        (
                            "workspace_not_found".to_string(),
                            format!("workspace id {id} not found"),
                        )
                    })
            })
            .transpose()?;

        let target = if let Some(existing) = existing.as_ref() {
            if let Some(requested) = requested {
                let project = self.task_project_at(requested).ok_or_else(|| {
                    (
                        "workspace_not_found".to_string(),
                        "task workspace is unavailable".to_string(),
                    )
                })?;
                if !crate::platform::same_path(
                    std::path::Path::new(&existing.root),
                    std::path::Path::new(&project.root),
                ) {
                    return Err((
                        "workspace_mismatch".to_string(),
                        format!("{task_id} belongs to another project"),
                    ));
                }
                requested
            } else {
                self.workspaces
                    .iter()
                    .position(|workspace| workspace.id == existing.workspace_id)
                    .or_else(|| {
                        self.workspaces.iter().enumerate().find_map(|(index, _)| {
                            self.task_project_at(index).and_then(|candidate| {
                                crate::platform::same_path(
                                    std::path::Path::new(&candidate.root),
                                    std::path::Path::new(&existing.root),
                                )
                                .then_some(index)
                            })
                        })
                    })
                    .ok_or_else(|| {
                        (
                            "workspace_unavailable".to_string(),
                            format!("the project workspace for {task_id} is not open"),
                        )
                    })?
            }
        } else if let Some(requested) = requested {
            requested
        } else {
            match self.implicit_task_workspace_index() {
                Ok(None) => {
                    return Err((
                        "workspace_not_found".to_string(),
                        "no workspace is available for this task".to_string(),
                    ));
                }
                Ok(Some(workspace)) => workspace,
                Err(()) => {
                    return Err((
                        "workspace_required".to_string(),
                        format!(
                            "{task_id} predates project ownership; pass --workspace-id to choose its project"
                        ),
                    ));
                }
            }
        };

        if existing.is_none() {
            let project = self.task_project_at(target).ok_or_else(|| {
                (
                    "workspace_not_found".to_string(),
                    "task workspace is unavailable".to_string(),
                )
            })?;
            self.orch
                .bind_project(task_id, project)
                .map_err(|reject| (reject.code.to_string(), reject.message))?;
        }
        Ok(self.workspaces[target].id.clone())
    }

    /// ORCH-3: spawn a task worker in the requested mode, then claim it, bind its
    /// declared paths, mark it Running, and optionally launch an agent with the
    /// task briefing. Worktree mode preserves the isolated branch/workspace
    /// behavior; workspace mode creates a durable task tab in an existing shared
    /// checkout. Explicit (`task start`), never automatic.
    pub fn task_start(
        &mut self,
        id: &str,
        branch: Option<String>,
        agent: Option<String>,
        mode: TaskWorkerMode,
        workspace_id: Option<String>,
    ) -> Result<TaskStartResult, (String, String)> {
        self.task_start_impl(id, branch, agent, mode, workspace_id, None)
    }

    /// Start a manual task while optionally preserving the operator's current
    /// workspace, tab, pane focus, and zoom state.
    pub fn task_start_with_focus(
        &mut self,
        id: &str,
        branch: Option<String>,
        agent: Option<String>,
        mode: TaskWorkerMode,
        workspace_id: Option<String>,
        focus: bool,
    ) -> Result<TaskStartResult, (String, String)> {
        let previous = (!focus).then(|| self.task_start_selection()).flatten();
        let result = self.task_start_impl(id, branch, agent, mode, workspace_id, None);
        if !focus {
            self.restore_task_start_selection(&previous);
        }
        result
    }

    /// Start a scheduled worker with the adapter's reviewed headless command.
    /// This stays separate from interactive ORCH starts so automation policy
    /// never changes the behavior of an explicit `task start`.
    pub(crate) fn task_start_automation(
        &mut self,
        id: &str,
        agent: String,
        mode: TaskWorkerMode,
        workspace_id: String,
        access: crate::automation::AutomationAccess,
    ) -> Result<TaskStartResult, (String, String)> {
        self.task_start_impl(
            id,
            None,
            Some(agent),
            mode,
            Some(workspace_id),
            Some(access),
        )
    }

    /// Start a task through the production PTY submitter.
    fn task_start_impl(
        &mut self,
        id: &str,
        branch: Option<String>,
        agent: Option<String>,
        mode: TaskWorkerMode,
        workspace_id: Option<String>,
        automation_access: Option<crate::automation::AutomationAccess>,
    ) -> Result<TaskStartResult, (String, String)> {
        self.task_start_impl_with_submit(
            id,
            branch,
            agent,
            mode,
            workspace_id,
            automation_access,
            submit_agent_launch,
        )
    }

    /// Prepare and commit one task start, using an injectable final submitter so
    /// failure rollback can be exercised without racing a real PTY.
    #[allow(clippy::too_many_arguments)]
    fn task_start_impl_with_submit(
        &mut self,
        id: &str,
        branch: Option<String>,
        agent: Option<String>,
        mode: TaskWorkerMode,
        workspace_id: Option<String>,
        automation_access: Option<crate::automation::AutomationAccess>,
        submit: impl FnOnce(&crate::terminal::pty::Pane, &str) -> Result<(), String>,
    ) -> Result<TaskStartResult, (String, String)> {
        let workspace_id = self.resolve_task_workspace(id, workspace_id.as_deref())?;
        let task = self
            .orch
            .task(id)
            .cloned()
            .ok_or_else(|| ("not_found".to_string(), format!("no such task: {id}")))?;
        if task.assignee.is_some() {
            return Err((
                "already_claimed".to_string(),
                format!("{id} is already started/claimed"),
            ));
        }
        if matches!(
            task.status,
            crate::orch::TaskStatus::Done
                | crate::orch::TaskStatus::Merging
                | crate::orch::TaskStatus::Merged
        ) {
            return Err((
                "task_complete".to_string(),
                format!("{id} is already {}", task.status.as_str()),
            ));
        }
        if !self.orch.ready(id) {
            return Err((
                "deps_unmet".to_string(),
                format!("{id} has dependencies that aren't done yet"),
            ));
        }
        // Refuse conflicting work before creating or reopening a worktree. A
        // failed start must not leave behind a pane, branch, or partial claim.
        if !task.paths.is_empty() {
            self.orch
                .ensure_task_paths_available(id, &task.paths)
                .map_err(|r| (r.code.to_string(), r.message))?;
        }
        if mode == TaskWorkerMode::Workspace && branch.is_some() {
            return Err((
                "invalid_mode_option".to_string(),
                "--branch is available only in worktree mode".to_string(),
            ));
        }
        if let Some(existing) = task.worker_mode {
            if existing != mode {
                return Err((
                    "worker_mode_mismatch".to_string(),
                    format!("{id} is already bound to {} mode", existing.as_str()),
                ));
            }
        }

        // Validate the launch data before creating a tab, worktree, pane,
        // claim, or lease. This also protects task text restored from an older
        // ledger that predates current input validation.
        let launch = agent
            .as_deref()
            .map(|command| match automation_access {
                Some(access) => automation_agent_launch_line(command, &task, access)
                    .map(TaskAgentLaunch::Automation),
                None => manual_agent_launch(command, &task, mode),
            })
            .transpose()
            .map_err(|message| ("invalid_prompt".to_string(), message))?;

        let previous = self.task_start_selection();
        let prepared = match match mode {
            TaskWorkerMode::Worktree => {
                self.start_task_worktree(&task, branch, Some(&workspace_id))
            }
            TaskWorkerMode::Workspace => self.start_task_workspace(&task, Some(&workspace_id)),
        } {
            Ok(prepared) => prepared,
            Err(error) => {
                self.restore_task_start_selection(&previous);
                return Err(error);
            }
        };
        let result = &prepared.result;
        let pane = result.pane;

        // A manual task stages its briefing outside the PTY, then sends only a
        // short private-runner command through the new pane's shell. Queue that
        // command and Enter as one admitted action before claiming the task.
        if let Some(launch) = launch.as_ref() {
            let failure = match self.panes.get(&pane) {
                Some(worker) => match launch {
                    TaskAgentLaunch::Manual { agent, briefing } => {
                        match crate::orch::worker::stage(pane, &task.id, agent, briefing) {
                            Ok(()) => {
                                let line = manual_agent_runner_line(&worker.command);
                                let failure = submit(worker, &line).err();
                                if failure.is_some() {
                                    crate::orch::worker::discard(pane);
                                }
                                failure.map(|message| ("send_failed".to_string(), message))
                            }
                            Err(error) => Some(("send_failed".to_string(), error.to_string())),
                        }
                    }
                    TaskAgentLaunch::Automation(launch) => {
                        submit(worker, &launch.line(&worker.command))
                            .err()
                            .map(|message| ("send_failed".to_string(), message))
                    }
                },
                None => Some((
                    "spawn_failed".to_string(),
                    "task worker pane was not created".to_string(),
                )),
            };
            if let Some((code, message)) = failure {
                return Err(
                    self.fail_prepared_task_start(id, prepared, &previous, false, code, message)
                );
            }
        }

        // Claim + lease + record the binding for the worker.
        // A started worker is *running* — claimed is reserved for the CLI's
        // claim-without-start, so the board never shows live work as waiting.
        if let Err(reject) = self.orch.claim(id, pane.0) {
            return Err(self.fail_prepared_task_start(
                id,
                prepared,
                &previous,
                false,
                reject.code.to_string(),
                reject.message,
            ));
        }
        if !task.paths.is_empty() {
            if let Err(reject) = self.orch.bind_task_paths(id, pane.0, &task.paths) {
                return Err(self.fail_prepared_task_start(
                    id,
                    prepared,
                    &previous,
                    true,
                    reject.code.to_string(),
                    reject.message,
                ));
            }
        }
        if let Err(reject) = self.orch.set_status(id, crate::orch::TaskStatus::Running) {
            return Err(self.fail_prepared_task_start(
                id,
                prepared,
                &previous,
                true,
                reject.code.to_string(),
                reject.message,
            ));
        }
        let result = prepared.result;
        match mode {
            TaskWorkerMode::Worktree => {
                self.orch
                    .bind_worktree(id, result.worktree.clone(), result.branch.clone())
            }
            TaskWorkerMode::Workspace => self.orch.bind_workspace(
                id,
                WorkspaceWorkerBinding {
                    workspace_id: result.workspace_id.clone(),
                    tab_id: result.tab_id.clone(),
                    root: result.cwd.display().to_string(),
                },
            ),
        }
        // A scheduled run is headless. Its native session must not come back
        // as an interactive conversation when the server restarts.
        match launch {
            Some(TaskAgentLaunch::Automation(_)) => {
                self.forget_automation_worker(pane);
                self.automation_worker_panes.insert(pane);
            }
            // A manual worker may reuse a pane an earlier scheduled run left.
            Some(TaskAgentLaunch::Manual { .. }) => {
                self.reuse_automation_worker(pane);
            }
            // Nothing was started, so the pane still shows that run.
            None => {}
        }
        self.orch.save();
        self.emit_event(
            "task.started",
            serde_json::json!({
                "id": id,
                "pane": pane.0.to_string(),
                "mode": mode.as_str(),
                "workspace_id": result.workspace_id,
                "tab_id": result.tab_id,
                "cwd": result.cwd.display().to_string(),
                "worktree": result.worktree,
                "branch": result.branch,
            }),
        );
        Ok(result)
    }

    /// Prepare a worktree worker and record exactly what a failed submit owns.
    fn start_task_worktree(
        &mut self,
        task: &crate::orch::Task,
        branch: Option<String>,
        requested_workspace: Option<&str>,
    ) -> Result<PreparedTaskStart, (String, String)> {
        if let Some(id) = requested_workspace {
            self.active_ws = self
                .workspaces
                .iter()
                .position(|workspace| workspace.id == id)
                .ok_or_else(|| {
                    (
                        "workspace_not_found".to_string(),
                        format!("workspace id {id} not found"),
                    )
                })?;
        }
        let branch = task_branch_name(task, branch);
        let ready = self
            .ready_created_worktree()
            .is_some_and(|ready| ready.matches(&self.ws().cwd, &branch));
        let persisted = task
            .worktree
            .as_ref()
            .map(std::path::PathBuf::from)
            .filter(|path| path.exists());
        let existing = if ready {
            None
        } else if let Some(path) = persisted {
            if requested_workspace.is_some() {
                let worktrees = crate::git::local::worktrees(&self.ws().cwd)
                    .map_err(|error| ("git_error".to_string(), error))?;
                let belongs_to_requested_workspace = worktrees.iter().any(|worktree| {
                    !worktree.is_main
                        && worktree.branch.as_deref() == Some(branch.as_str())
                        && crate::platform::same_path(&worktree.path, &path)
                });
                if !belongs_to_requested_workspace {
                    return Err((
                        "workspace_mismatch".to_string(),
                        format!(
                            "{} is not the {branch} worktree of workspace {}",
                            path.display(),
                            self.ws().id
                        ),
                    ));
                }
            }
            Some(path)
        } else {
            crate::git::local::worktrees(&self.ws().cwd)
                .ok()
                .and_then(|worktrees| {
                    worktrees
                        .into_iter()
                        .find(|worktree| {
                            !worktree.is_main
                                && worktree.branch.as_deref() == Some(branch.as_str())
                                && worktree.path.exists()
                        })
                        .map(|worktree| worktree.path)
                })
        };
        let (path, rollback) = if let Some(path) = existing {
            let live = self
                .panes
                .iter()
                .find(|(_, pane)| crate::platform::same_path(&pane.cwd, &path))
                .map(|(&pane, _)| pane);
            let rollback = match live {
                Some(pane) => {
                    self.focus_pane_global(pane);
                    TaskStartRollback::Reused
                }
                None if !self.create_workspace_at(path.clone()) => {
                    return Err((
                        "spawn_failed".to_string(),
                        "the worker pane didn't start".to_string(),
                    ));
                }
                None => TaskStartRollback::Workspace {
                    workspace_id: self.ws().id.clone(),
                },
            };
            (path, rollback)
        } else {
            let repo = self.ws().cwd.clone();
            if !crate::git::local::is_repo(&repo) {
                return Err((
                    "not_a_repo".to_string(),
                    "task start needs a git repo in worktree mode — use --mode workspace for the current checkout".to_string(),
                ));
            }
            let branch_created = self
                .ready_created_worktree()
                .filter(|ready| ready.matches(&repo, &branch))
                .map(|ready| ready.branch_created)
                .unwrap_or_else(|| !crate::git::local::branch_exists(&repo, &branch));
            let worktree_created = self
                .ready_created_worktree()
                .filter(|ready| ready.matches(&repo, &branch))
                .is_none_or(|ready| ready.worktree_created);
            let path = self
                .create_worktree(&repo, &branch)
                .map_err(|error| ("git_error".to_string(), error))?;
            if !crate::platform::same_path(&self.ws().cwd, &path) {
                let mut cleanup = crate::git::local::worktree_remove_force(&repo, &path);
                if cleanup.is_ok() && branch_created {
                    cleanup = crate::git::local::branch_delete_force(&repo, &branch);
                }
                let detail = cleanup
                    .err()
                    .map(|error| format!("; cleanup failed: {error}"))
                    .unwrap_or_default();
                return Err((
                    "spawn_failed".to_string(),
                    format!("worktree created but the worker pane didn't start{detail}"),
                ));
            }
            let workspace_id = self.ws().id.clone();
            (
                path.clone(),
                TaskStartRollback::Worktree {
                    workspace_id,
                    repo,
                    path,
                    branch: branch.clone(),
                    worktree_created,
                    branch_created,
                },
            )
        };
        let pane = self.layout().focus;
        let workspace_id = self.ws().id.clone();
        let tab_id = self.ws().tabs[self.ws().active_tab].id.clone();
        Ok(PreparedTaskStart {
            result: TaskStartResult {
                pane,
                cwd: path.clone(),
                mode: TaskWorkerMode::Worktree,
                workspace_id,
                tab_id,
                worktree: Some(path.display().to_string()),
                branch: Some(branch),
            },
            rollback,
        })
    }

    /// Prepare a shared-workspace worker without claiming the task yet.
    fn start_task_workspace(
        &mut self,
        task: &crate::orch::Task,
        requested_workspace: Option<&str>,
    ) -> Result<PreparedTaskStart, (String, String)> {
        if let Some(binding) = task.workspace_worker.as_ref() {
            let binding_matches_request = requested_workspace
                .map(|requested| requested == binding.workspace_id)
                .unwrap_or(true);
            if binding_matches_request {
                if let Some((workspace, tab)) =
                    self.workspaces.iter().enumerate().find_map(|(wi, ws)| {
                        (ws.id == binding.workspace_id).then(|| {
                            ws.tabs
                                .iter()
                                .position(|tab| tab.id == binding.tab_id)
                                .map(|ti| (wi, ti))
                        })?
                    })
                {
                    let pane = self.workspaces[workspace].tabs[tab]
                        .layout
                        .leaves()
                        .into_iter()
                        .find(|pane| self.panes.contains_key(pane));
                    if let Some(pane) = pane {
                        self.focus_pane_global(pane);
                        return Ok(PreparedTaskStart {
                            result: TaskStartResult {
                                pane,
                                cwd: self.workspaces[workspace].cwd.clone(),
                                mode: TaskWorkerMode::Workspace,
                                workspace_id: self.workspaces[workspace].id.clone(),
                                tab_id: self.workspaces[workspace].tabs[tab].id.clone(),
                                worktree: None,
                                branch: None,
                            },
                            rollback: TaskStartRollback::Reused,
                        });
                    }
                }
            }
        }

        let mut opened_workspace_id = None;
        let target = if let Some(id) = requested_workspace {
            self.workspaces
                .iter()
                .position(|workspace| workspace.id == id)
                .ok_or_else(|| {
                    (
                        "workspace_not_found".to_string(),
                        format!("workspace id {id} not found"),
                    )
                })?
        } else if let Some(binding) = task.workspace_worker.as_ref() {
            let existing = self
                .workspaces
                .iter()
                .position(|workspace| workspace.id == binding.workspace_id)
                .or_else(|| {
                    let root = std::path::PathBuf::from(&binding.root);
                    self.workspaces
                        .iter()
                        .position(|workspace| crate::platform::same_path(&workspace.cwd, &root))
                });
            if let Some(existing) = existing {
                existing
            } else {
                let root = std::path::PathBuf::from(&binding.root);
                if !root.is_dir() || !self.create_workspace_at(root.clone()) {
                    return Err((
                        "workspace_unavailable".to_string(),
                        format!("workspace directory is unavailable: {}", root.display()),
                    ));
                }
                let target = self
                    .workspaces
                    .iter()
                    .position(|workspace| crate::platform::same_path(&workspace.cwd, &root))
                    .ok_or_else(|| {
                        (
                            "workspace_not_found".to_string(),
                            "the worker workspace could not be reopened".to_string(),
                        )
                    })?;
                opened_workspace_id = Some(self.workspaces[target].id.clone());
                target
            }
        } else {
            self.active_ws
        };
        let root = self
            .workspaces
            .get(target)
            .map(|workspace| workspace.cwd.clone())
            .ok_or_else(|| {
                (
                    "workspace_not_found".to_string(),
                    "no workspace is available for this worker".to_string(),
                )
            })?;
        if !root.is_dir() {
            return Err((
                "workspace_unavailable".to_string(),
                format!("workspace directory is unavailable: {}", root.display()),
            ));
        }
        let pane = match self.spawn_into(root.clone()) {
            Some(pane) => pane,
            None => {
                if let Some(workspace_id) = opened_workspace_id.as_deref() {
                    if let Some(index) = self
                        .workspaces
                        .iter()
                        .position(|workspace| workspace.id == workspace_id)
                    {
                        self.close_workspace_after_rehome(index);
                    }
                }
                return Err((
                    "spawn_failed".to_string(),
                    "the workspace worker pane didn't start".to_string(),
                ));
            }
        };
        let mut tab = Tab::panes(TileLayout::new(pane));
        tab.name = Some(task_tab_name(task));
        let tab_id = tab.id.clone();
        self.active_ws = target;
        let workspace = &mut self.workspaces[target];
        workspace.tabs.push(tab);
        workspace.active_tab = workspace.tabs.len() - 1;
        let workspace_id = workspace.id.clone();
        self.session_dirty = true;
        let rollback = opened_workspace_id
            .map(|workspace_id| TaskStartRollback::Workspace { workspace_id })
            .unwrap_or(TaskStartRollback::Tab);
        Ok(PreparedTaskStart {
            result: TaskStartResult {
                pane,
                cwd: root,
                mode: TaskWorkerMode::Workspace,
                workspace_id,
                tab_id,
                worktree: None,
                branch: None,
            },
            rollback,
        })
    }

    /// Snapshot the stable selection that a failed worker preparation must restore.
    fn task_start_selection(&self) -> Option<TaskStartSelection> {
        let workspace = self.workspaces.get(self.active_ws)?;
        let tab = workspace.tabs.get(workspace.active_tab)?;
        let focus = tab.layout.focus;
        Some(TaskStartSelection {
            workspace_id: workspace.id.clone(),
            tab_id: tab.id.clone(),
            pane: self.panes.contains_key(&focus).then_some(focus),
            zoomed: self.zoomed,
        })
    }

    /// Restore selection by stable IDs after task preparation changes topology.
    fn restore_task_start_selection(&mut self, selection: &Option<TaskStartSelection>) {
        let Some(selection) = selection else {
            return;
        };
        let Some(workspace) = self
            .workspaces
            .iter()
            .position(|workspace| workspace.id == selection.workspace_id)
        else {
            return;
        };
        self.active_ws = workspace;
        if let Some(tab) = self.workspaces[workspace]
            .tabs
            .iter()
            .position(|tab| tab.id == selection.tab_id)
        {
            self.workspaces[workspace].active_tab = tab;
            if let Some(pane) = selection.pane.filter(|pane| {
                self.panes.contains_key(pane)
                    && self.workspaces[workspace].tabs[tab].layout.contains(*pane)
            }) {
                self.workspaces[workspace].tabs[tab].layout.focus = pane;
            }
            self.zoomed = selection.zoomed;
        }
    }

    /// Remove only resources created for an uncommitted task start, then return
    /// the caller to its original workspace and tab.
    fn rollback_task_start(
        &mut self,
        rollback: TaskStartRollback,
        pane: PaneId,
        selection: &Option<TaskStartSelection>,
    ) -> Result<(), String> {
        let mut cleanup_error = None;
        match rollback {
            TaskStartRollback::Reused => {}
            TaskStartRollback::Tab => self.close_pane(pane),
            TaskStartRollback::Workspace { workspace_id } => {
                if let Some(index) = self
                    .workspaces
                    .iter()
                    .position(|workspace| workspace.id == workspace_id)
                {
                    self.close_workspace_after_rehome(index);
                }
            }
            TaskStartRollback::Worktree {
                workspace_id,
                repo,
                path,
                branch,
                worktree_created,
                branch_created,
            } => {
                if let Some(index) = self
                    .workspaces
                    .iter()
                    .position(|workspace| workspace.id == workspace_id)
                {
                    self.close_workspace_after_rehome(index);
                }
                if worktree_created {
                    match crate::git::local::worktree_remove_force(&repo, &path) {
                        Ok(()) if branch_created => {
                            if let Err(error) =
                                crate::git::local::branch_delete_force(&repo, &branch)
                            {
                                cleanup_error = Some(error);
                            }
                        }
                        Ok(()) => {}
                        Err(error) => cleanup_error = Some(error),
                    }
                }
            }
        }
        self.restore_task_start_selection(selection);
        cleanup_error.map_or(Ok(()), Err)
    }

    /// Undo both ORCH ownership and resources after a prepared start fails.
    fn fail_prepared_task_start(
        &mut self,
        task_id: &str,
        prepared: PreparedTaskStart,
        selection: &Option<TaskStartSelection>,
        claimed: bool,
        code: String,
        message: String,
    ) -> (String, String) {
        let pane = prepared.result.pane;
        crate::orch::worker::discard(pane);
        let mut cleanup_errors = Vec::new();
        if claimed {
            if let Err(error) = self.orch.release_task(task_id) {
                cleanup_errors.push(error.message);
            }
            self.orch.release_task_leases(task_id);
            self.orch.save();
        }
        if let Err(error) = self.rollback_task_start(prepared.rollback, pane, selection) {
            cleanup_errors.push(error);
        }
        if cleanup_errors.is_empty() {
            (code, message)
        } else {
            (
                code,
                format!(
                    "{message}; task-start cleanup failed: {}",
                    cleanup_errors.join("; ")
                ),
            )
        }
    }

    /// Reconcile the ledger's pane bindings with the live panes. Called at
    /// startup: pane ids are reallocated every run, so `orch.json`'s saved
    /// assignees are stale — and can even *collide* with unrelated new panes.
    /// A durable worktree or workspace worker is rebound to its restored pane
    /// (or detached while retaining its task binding); a pure claim without a
    /// durable binding loses its dead claimer and returns to the queue.
    pub fn orch_reconcile(&mut self) {
        use crate::orch::{TaskStatus, TaskWorkerMode};
        let pane_cwds: Vec<(u32, std::path::PathBuf)> = self
            .panes
            .iter()
            .map(|(id, p)| (id.0, p.cwd.clone()))
            .collect();
        let workspace_tabs: Vec<(String, String, u32)> = self
            .workspaces
            .iter()
            .flat_map(|workspace| {
                workspace.tabs.iter().filter_map(|tab| {
                    tab.layout
                        .leaves()
                        .into_iter()
                        .find(|pane| self.panes.contains_key(pane))
                        .map(|pane| (workspace.id.clone(), tab.id.clone(), pane.0))
                })
            })
            .collect();
        let mut changed = false;
        let mut requeued: Vec<String> = Vec::new();
        for t in &mut self.orch.tasks {
            let active = matches!(t.status, TaskStatus::Claimed | TaskStatus::Running);
            if t.assignee.is_none() && !active {
                continue;
            }
            match t
                .worker_mode
                .or_else(|| t.worktree.as_ref().map(|_| TaskWorkerMode::Worktree))
            {
                Some(TaskWorkerMode::Worktree) => {
                    let Some(wt) = t.worktree.as_deref().map(std::path::PathBuf::from) else {
                        t.assignee = None;
                        if active {
                            t.status = TaskStatus::Queued;
                            requeued.push(t.id.clone());
                        }
                        changed = true;
                        continue;
                    };
                    let live = pane_cwds.iter().find(|(_, c)| *c == wt).map(|(id, _)| *id);
                    if t.assignee != live {
                        t.assignee = live;
                        changed = true;
                    }
                }
                Some(TaskWorkerMode::Workspace) => {
                    let live = t.workspace_worker.as_ref().and_then(|binding| {
                        workspace_tabs
                            .iter()
                            .find(|(workspace, tab, _)| {
                                workspace == &binding.workspace_id && tab == &binding.tab_id
                            })
                            .map(|(_, _, pane)| *pane)
                    });
                    if t.assignee != live {
                        t.assignee = live;
                        changed = true;
                    }
                }
                None => {
                    if t.assignee.is_some() || active {
                        t.assignee = None;
                        if active {
                            t.status = TaskStatus::Queued;
                            requeued.push(t.id.clone());
                        }
                        changed = true;
                    }
                }
            }
        }
        changed |= self.orch.reconcile_leases();
        // Older releases could leave a running durable worker without its
        // declared lease. Rebuild missing leases for live workers. If two old
        // tasks already overlap, keep the existing holder and visibly block the
        // unprotected task instead of silently claiming both are safe.
        let live_workers: Vec<(String, u32, Vec<String>)> = self
            .orch
            .tasks
            .iter()
            .filter(|task| {
                (task.worker_mode.is_some() || task.worktree.is_some())
                    && matches!(
                        task.status,
                        TaskStatus::Running
                            | TaskStatus::Blocked
                            | TaskStatus::Review
                            | TaskStatus::Failed
                    )
            })
            .filter_map(|task| {
                task.assignee
                    .filter(|_| !task.paths.is_empty())
                    .map(|pane| (task.id.clone(), pane, task.paths.clone()))
            })
            .collect();
        for (id, pane, paths) in live_workers {
            match self.orch.bind_task_paths(&id, pane, &paths) {
                Ok(lease_changed) => changed |= lease_changed,
                Err(reject) => {
                    let message = format!("path lease recovery failed: {}", reject.message);
                    let already_reported =
                        self.orch.task(&id).and_then(|task| task.outputs.last()) == Some(&message);
                    if !already_reported {
                        let _ = self.orch.add_output(&id, message);
                        changed = true;
                    }
                    if self
                        .orch
                        .task(&id)
                        .is_some_and(|task| task.status == TaskStatus::Running)
                    {
                        let _ = self.orch.set_status(&id, TaskStatus::Blocked);
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.orch.save();
        }
        for id in requeued {
            self.emit_event("task.released", serde_json::json!({ "id": id }));
            self.sync_automation_task(&id);
        }
    }

    /// A pane died/closed: detach any task bound to it so the board stays
    /// truthful. Durable worktree/workspace workers stay Running and can be
    /// reopened; a pure claim goes back to the queue.
    pub fn orch_unbind_pane(&mut self, pane: u32) {
        use crate::orch::TaskStatus;
        let mut requeued: Vec<String> = Vec::new();
        let mut interrupted: Vec<String> = Vec::new();
        let mut changed = false;
        for t in &mut self.orch.tasks {
            if t.assignee != Some(pane) {
                continue;
            }
            t.assignee = None;
            if t.automation.is_some()
                && matches!(
                    t.status,
                    TaskStatus::Claimed
                        | TaskStatus::Running
                        | TaskStatus::Blocked
                        | TaskStatus::Review
                )
            {
                interrupted.push(t.id.clone());
            } else if t.worker_mode.is_none()
                && t.worktree.is_none()
                && matches!(t.status, TaskStatus::Claimed | TaskStatus::Running)
            {
                t.status = TaskStatus::Queued;
                requeued.push(t.id.clone());
            }
            changed = true;
        }
        let interrupted = self.mark_automation_tasks_interrupted(
            &interrupted,
            "automation worker pane closed before task completion",
        );
        if changed && interrupted.is_empty() {
            self.orch.save();
        }
        for id in requeued {
            self.emit_event("task.released", serde_json::json!({ "id": id }));
            self.sync_automation_task(&id);
        }
        for id in interrupted {
            self.sync_automation_task(&id);
        }
    }

    /// Begin ORCH-6 integration without running Git on the app loop. The durable
    /// `merging` transition reserves the shared integration branch, while the
    /// result returns through `AppEvent::TaskMergeFinished` for one-writer apply.
    pub fn start_task_merge(
        &mut self,
        id: &str,
        reply: Option<(String, std::sync::mpsc::Sender<String>)>,
    ) -> Result<(), (String, String)> {
        let task = self
            .orch
            .task(id)
            .cloned()
            .ok_or_else(|| ("not_found".to_string(), format!("no such task: {id}")))?;
        if task.worker_mode == Some(TaskWorkerMode::Workspace) {
            return Err((
                "merge_unavailable".to_string(),
                format!("{id} runs in a shared workspace and has no task branch to merge"),
            ));
        }
        let branch = task.branch.clone().ok_or_else(|| {
            (
                "no_branch".to_string(),
                format!("{id} has no branch — start a worker first with `task start`"),
            )
        })?;
        // Operate on the task's own worktree repo (any worktree resolves the
        // repository). The active workspace is only a legacy fallback for an
        // old task record that has a branch but no persisted worktree.
        let repo = task
            .worktree
            .as_ref()
            .map(std::path::PathBuf::from)
            .or_else(|| self.workspaces.get(self.active_ws).map(|ws| ws.cwd.clone()))
            .ok_or_else(|| {
                (
                    "not_a_repo".to_string(),
                    "the task's repository is no longer available".to_string(),
                )
            })?;
        let previous = self
            .orch
            .begin_merge(id)
            .map_err(|reject| (reject.code.to_string(), reject.message))?;
        let integ_branch = "luvus/integration";
        self.orch.save();
        self.emit_event(
            "task.merge_started",
            serde_json::json!({ "id": id, "branch": branch, "into": integ_branch }),
        );
        let job = TaskMergeJob {
            task: id.to_string(),
            branch: branch.clone(),
            previous,
            repo,
            integration_root: crate::persist::config_dir().join("worktrees"),
            integration_branch: integ_branch.to_string(),
            reply,
            app_tx: self.app_tx.clone(),
        };
        if let Err(message) = spawn_task_merge(job) {
            let _ = self.orch.finish_merge(id, previous);
            self.orch.save();
            self.emit_event(
                "task.merge_failed",
                serde_json::json!({ "id": id, "branch": branch, "message": message }),
            );
            return Err(("merge_unavailable".to_string(), message));
        }
        Ok(())
    }

    /// Apply the result of one background integration job. The task must still
    /// own the `merging` reservation, so stale completions cannot retarget state.
    #[allow(clippy::too_many_arguments)]
    pub fn task_merge_finished(
        &mut self,
        id: String,
        branch: String,
        previous: TaskStatus,
        integration_branch: String,
        result: Result<crate::git::local::MergeOutcome, String>,
        reply: Option<(String, std::sync::mpsc::Sender<String>)>,
    ) {
        use crate::git::local::MergeOutcome;
        use serde_json::json;

        let response = match result {
            Ok(MergeOutcome::Merged { commit }) => {
                match self.orch.finish_merge(&id, TaskStatus::Merged) {
                    Ok(_) => {
                        let ready = self.orch.newly_ready(&id);
                        let short = commit.get(..12).unwrap_or(&commit);
                        let _ = self.orch.add_note(
                            &id,
                            format!("merged {branch} into {integration_branch} at {short}"),
                        );
                        self.orch.save();
                        self.emit_event(
                            "task.merged",
                            json!({ "id": id, "branch": branch, "into": integration_branch,
                                "commit": commit }),
                        );
                        for ready_id in ready {
                            self.emit_event("task.ready", json!({ "id": ready_id }));
                        }
                        Ok(json!({
                            "type": "merge",
                            "outcome": "merged",
                            "task": id,
                            "branch": branch,
                            "into": integration_branch,
                            "commit": commit,
                        }))
                    }
                    Err(reject) => Err((reject.code.to_string(), reject.message)),
                }
            }
            Ok(MergeOutcome::Conflict(files)) => {
                match self.orch.finish_merge(&id, TaskStatus::Blocked) {
                    Ok(_) => {
                        let _ = self
                            .orch
                            .add_output(&id, format!("merge conflict: {}", files.join(", ")));
                        self.orch.save();
                        self.emit_event(
                            "task.merge_conflict",
                            json!({ "id": id, "branch": branch, "files": files.clone() }),
                        );
                        Ok(json!({
                            "type": "merge",
                            "outcome": "conflict",
                            "task": id,
                            "branch": branch,
                            "files": files,
                        }))
                    }
                    Err(reject) => Err((reject.code.to_string(), reject.message)),
                }
            }
            Err(message) => {
                let restored = if previous == TaskStatus::Blocked {
                    TaskStatus::Blocked
                } else {
                    TaskStatus::Done
                };
                match self.orch.finish_merge(&id, restored) {
                    Ok(_) => {
                        let _ = self
                            .orch
                            .add_output(&id, format!("merge failed: {message}"));
                        self.orch.save();
                        self.emit_event(
                            "task.merge_failed",
                            json!({ "id": id, "branch": branch, "message": message }),
                        );
                        Err(("merge_error".to_string(), message))
                    }
                    Err(reject) => Err((reject.code.to_string(), reject.message)),
                }
            }
        };

        if let Some((request_id, sender)) = reply {
            let revision = crate::ipc::api::current_sequence(&self.events);
            let envelope = match response {
                Ok(mut value) => {
                    if let Some(object) = value.as_object_mut() {
                        object.insert("revision".to_string(), json!(revision));
                    }
                    json!({ "id": request_id, "result": value })
                }
                Err((code, message)) => {
                    json!({ "id": request_id, "error": { "code": code, "message": message } })
                }
            };
            let _ = sender.send(envelope.to_string());
        } else {
            match response {
                Ok(value) => {
                    let outcome = value
                        .get("outcome")
                        .and_then(|value| value.as_str())
                        .unwrap_or("done");
                    self.show_toast(format!("{id}: merge {outcome}"));
                }
                Err((_, message)) => self.show_toast(message),
            }
        }
    }

    /// ORCH-5: complete a task. If it declares a `gate` command, run it **async**
    /// (in the task's worktree) — the loop stays responsive and the gate's result
    /// (`AppEvent::TaskGateFinished`) decides Done vs Review. Returns whether a gate
    /// was launched (so the caller can report "gate running" vs "done").
    pub fn complete_task(&mut self, id: &str) -> Result<bool, (String, String)> {
        let task = self
            .orch
            .task(id)
            .cloned()
            .ok_or_else(|| ("not_found".to_string(), format!("no such task: {id}")))?;
        if let Some(active) = self.task_gates_inflight.get(id) {
            let message = if active.cancelled.load(std::sync::atomic::Ordering::Acquire) {
                format!("quality gate is stopping for {id}")
            } else {
                format!("quality gate is already running for {id}")
            };
            return Err(("gate_running".to_string(), message));
        }
        if matches!(
            task.status,
            crate::orch::TaskStatus::Merging | crate::orch::TaskStatus::Merged
        ) {
            return Err((
                "task_complete".to_string(),
                format!("{id} is already {}", task.status.as_str()),
            ));
        }
        // ORCH-5 compaction gate: a context-saturated worker must compact (or hand
        // off to a fresh agent) before its work is accepted, so a confused agent
        // doesn't finalize sloppy output.
        if let Some(ctx) = task.context {
            if ctx > crate::orch::COMPACTION_THRESHOLD {
                return Err((
                    "needs_compaction".to_string(),
                    format!(
                        "model context window at {:.0}% — compact in the agent if supported, hand off, or correct a mistaken report with `luvus task heartbeat {id} --context-used <0..1>` before finishing",
                        ctx * 100.0,
                    ),
                ));
            }
        }
        let Some(gate) = task.gate.clone().filter(|g| !g.trim().is_empty()) else {
            self.finalize_task_done(id, TaskCompletionSource::Command); // no gate → done immediately
            return Ok(false);
        };
        // Run the gate where the work is: the task's worktree, else its worker
        // pane's cwd, else the active workspace.
        let cwd = task
            .worktree
            .as_ref()
            .map(std::path::PathBuf::from)
            .or_else(|| {
                task.workspace_worker
                    .as_ref()
                    .map(|binding| std::path::PathBuf::from(&binding.root))
            })
            .or_else(|| {
                task.assignee
                    .and_then(|p| self.panes.get(&PaneId(p)).map(|pane| pane.cwd.clone()))
            })
            .unwrap_or_else(|| self.ws().cwd.clone());
        let _ = self.orch.set_status(id, crate::orch::TaskStatus::Running);
        self.orch.save();
        self.emit_event(
            "task.gate_running",
            serde_json::json!({ "id": id, "gate": gate }),
        );
        self.task_gate_generation = self.task_gate_generation.wrapping_add(1);
        let run = TaskGateRun {
            generation: self.task_gate_generation,
            attempt: task.attempt,
        };
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.task_gates_inflight.insert(
            id.to_string(),
            ActiveTaskGate {
                run,
                cancelled: cancelled.clone(),
            },
        );
        spawn_gate(
            id.to_string(),
            run,
            cancelled,
            cwd,
            gate,
            self.app_tx.clone(),
        );
        Ok(true)
    }

    /// Apply a finished gate (ORCH-5): exit 0 → Done (+ dependents announced);
    /// non-zero → held at `Review` with the tail of the output captured.
    pub(crate) fn task_gate_finished(
        &mut self,
        id: &str,
        run: TaskGateRun,
        code: Option<i32>,
        out: String,
    ) {
        if self.task_gates_inflight.get(id).map(|active| active.run) != Some(run) {
            return;
        }
        let Some(active) = self.task_gates_inflight.remove(id) else {
            return;
        };
        if active.cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let is_current = self.orch.task(id).is_some_and(|task| {
            task.attempt == run.attempt
                && matches!(
                    task.status,
                    crate::orch::TaskStatus::Running | crate::orch::TaskStatus::Blocked
                )
        });
        if !is_current {
            return;
        }
        if code == Some(0) {
            self.finalize_task_done(id, TaskCompletionSource::Gate);
            self.emit_event("task.gate_passed", serde_json::json!({ "id": id }));
        } else {
            let _ = self.orch.set_status(id, crate::orch::TaskStatus::Review);
            let tail = tail_lines(&out, 20);
            let code_s = code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "?".to_string());
            let _ = self
                .orch
                .add_output(id, format!("gate failed (exit {code_s}):\n{tail}"));
            self.orch.save();
            self.emit_event(
                "task.gate_failed",
                serde_json::json!({ "id": id, "code": code }),
            );
            self.sync_automation_task(id);
        }
    }

    /// Mark a task Done, release its leases, and announce any dependents that just
    /// became ready (ORCH-4). Shared by the no-gate path and a passing gate.
    fn finalize_task_done(&mut self, id: &str, source: TaskCompletionSource) {
        let source = if self
            .orch
            .task(id)
            .is_some_and(|task| task.automation.is_some())
        {
            TaskCompletionSource::Automation
        } else {
            source
        };
        let _ = self.orch.set_completion_source(id, source);
        let _ = self.orch.set_status(id, crate::orch::TaskStatus::Done);
        self.orch.release_task_leases(id);
        let ready = self.orch.newly_ready(id);
        self.orch.save();
        let tj = self
            .orch
            .task(id)
            .map(super::dispatch::task_json)
            .unwrap_or(serde_json::Value::Null);
        self.emit_event("task.done", tj);
        for rid in ready {
            self.emit_event("task.ready", serde_json::json!({ "id": rid }));
        }
        self.sync_automation_task(id);
    }

    pub fn active_is_orch(&self) -> bool {
        self.workspaces
            .get(self.active_ws)
            .and_then(|w| w.tabs.get(w.active_tab))
            .is_some_and(Tab::is_orch)
    }

    /// Close the focused board tab (mirrors `close_git_tab`).
    pub fn close_orch_board(&mut self) {
        let at = self.ws().active_tab;
        if self.ws().tabs.get(at).is_some_and(Tab::is_orch) {
            let ws = &mut self.workspaces[self.active_ws];
            ws.tabs.remove(at);
            if ws.tabs.is_empty() {
                self.close_active_ws();
            } else if ws.active_tab >= ws.tabs.len() {
                ws.active_tab = ws.tabs.len() - 1;
            }
            self.session_dirty = true;
        }
    }

    /// Key handling while the board is focused. `j/k` move the task cursor; the
    /// action keys drive the selected task without touching the CLI:
    /// `s` start a worker · `d` done (runs its gate) · `m` merge · `⏎` jump to its
    /// pane · `x` release · `g/G` ends · `q` close.
    pub fn handle_orch_key(&mut self, key: KeyEvent) {
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            self.orch_view = match self.orch_view {
                crate::app::OrchView::Tasks => crate::app::OrchView::Automations,
                crate::app::OrchView::Automations => crate::app::OrchView::Tasks,
            };
            self.orch_scroll = 0;
            return;
        }
        // Toggle, run, delete, start, done, retry, merge, and release act
        // on the selected row while the board stays open: once per press.
        if super::is_key_repeat(&key)
            && matches!(
                key.code,
                KeyCode::Delete | KeyCode::Char('e' | 'r' | 'D' | 's' | 'd' | 'm' | 'x')
            )
        {
            return;
        }
        if self.orch_view == crate::app::OrchView::Automations {
            let last = self.automation.automations.len().saturating_sub(1);
            match key.code {
                KeyCode::Char('j') | KeyCode::Down => {
                    self.orch_automation_cursor = (self.orch_automation_cursor + 1).min(last)
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    self.orch_automation_cursor = self.orch_automation_cursor.saturating_sub(1)
                }
                KeyCode::Char('g') | KeyCode::Home => self.orch_automation_cursor = 0,
                KeyCode::Char('G') | KeyCode::End => self.orch_automation_cursor = last,
                KeyCode::Char('a') | KeyCode::Char('n') => self.open_orch_form(),
                KeyCode::Char('e') => self.orch_automation_toggle(),
                KeyCode::Char('r') => self.orch_automation_run(),
                KeyCode::Char('o') | KeyCode::Enter => self.orch_automation_detail(),
                KeyCode::Char('D') | KeyCode::Delete => self.orch_automation_delete(),
                KeyCode::Char('q') => self.close_orch_board(),
                _ => {}
            }
            return;
        }
        let last = self.orch.tasks.len().saturating_sub(1);
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                self.orch_cursor = (self.orch_cursor + 1).min(last)
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.orch_cursor = self.orch_cursor.saturating_sub(1)
            }
            KeyCode::Char('g') | KeyCode::Home => self.orch_cursor = 0,
            KeyCode::Char('G') | KeyCode::End => self.orch_cursor = last,
            KeyCode::Char('a') | KeyCode::Char('n') => self.open_orch_form(),
            KeyCode::Char('s') => self.orch_action_start(),
            KeyCode::Char('d') => self.orch_action_done(),
            KeyCode::Char('r') => self.orch_action_retry(),
            KeyCode::Char('m') => self.orch_action_merge(),
            KeyCode::Char('x') => self.orch_action_release(),
            KeyCode::Char('o') => self.orch_action_detail(),
            KeyCode::Char('D') | KeyCode::Delete => self.orch_action_delete(),
            KeyCode::Enter => self.orch_action_jump(),
            KeyCode::Char('q') => self.close_orch_board(),
            _ => {}
        }
    }

    // ── in-TUI new-task form (ORCH-7) ──────────────────────────────────────

    /// Open the new-task form (board `a`/`n`).
    pub fn open_orch_form(&mut self) {
        let kind = match self.orch_view {
            crate::app::OrchView::Tasks => crate::app::OrchFormKind::Task,
            crate::app::OrchView::Automations => crate::app::OrchFormKind::Automation,
        };
        self.open_orch_form_kind(kind);
    }

    pub(crate) fn open_orch_form_kind(&mut self, kind: crate::app::OrchFormKind) {
        let mut form = crate::app::OrchForm::for_kind(kind);
        form.mode = self.orch_flow_mode;
        form.active_agents = self.active_agent_automation_choices();
        self.orch_form = Some(form);
    }

    pub(crate) fn close_orch_form(&mut self) {
        let commander_kind = self
            .orch_form
            .as_ref()
            .and_then(|form| form.commander_origin.then_some(form.kind));
        self.orch_form = None;
        if let Some(kind) = commander_kind {
            if let Some(commander) = self.commander.as_mut() {
                commander.focused = true;
                commander.receipt = Some(format!(
                    "{} form canceled",
                    if kind == crate::app::OrchFormKind::Task {
                        "Task"
                    } else {
                        "Automation"
                    }
                ));
            }
        }
    }

    fn active_agent_automation_choices(&self) -> Vec<crate::app::OrchActiveAgent> {
        let mut choices = Vec::new();
        for workspace in &self.workspaces {
            for pane in workspace.tabs.iter().flat_map(|tab| tab.layout.leaves()) {
                let Some(status) = self.status.get(&pane).filter(|_| self.is_agent_pane(pane))
                else {
                    continue;
                };
                let Some(runtime) = self
                    .panes
                    .get(&pane)
                    .and_then(|pane| pane.terminal_runtime())
                else {
                    continue;
                };
                let name = self
                    .agent_name_for(pane)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("p{}", pane.0));
                choices.push(crate::app::OrchActiveAgent {
                    pane,
                    terminal_id: runtime.terminal_id,
                    agent: status.agent.clone(),
                    workspace_id: workspace.id.clone(),
                    label: format!("{name} · {} · {}", status.agent, workspace.name),
                });
            }
        }
        choices
    }

    /// Key handling while the new-task form is open.
    pub fn handle_orch_form_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Enter
            && key
                .modifiers
                .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT)
            && self
                .orch_form
                .as_ref()
                .is_some_and(|form| form.field == crate::app::OrchFormField::Prompt)
        {
            if let Some(form) = self.orch_form.as_mut() {
                form.push_char('\n');
            }
            return;
        }
        // Esc/Enter act on the whole form, so handle them before borrowing it.
        match key.code {
            KeyCode::Esc => {
                self.close_orch_form();
                return;
            }
            KeyCode::Enter => {
                self.submit_orch_form();
                return;
            }
            _ => {}
        }
        let Some(form) = self.orch_form.as_mut() else {
            return;
        };
        // Choice fields cycle once per press; text fields keep repeating.
        let choice_field = matches!(
            form.field,
            crate::app::OrchFormField::Target
                | crate::app::OrchFormField::ActiveAgent
                | crate::app::OrchFormField::Start
                | crate::app::OrchFormField::Agent
                | crate::app::OrchFormField::RunIn
                | crate::app::OrchFormField::Access
        );
        if super::is_key_repeat(&key)
            && (matches!(key.code, KeyCode::Tab | KeyCode::BackTab)
                || (choice_field
                    && matches!(
                        key.code,
                        KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                    )))
        {
            return;
        }
        match key.code {
            KeyCode::Tab | KeyCode::BackTab => form.toggle_kind(),
            KeyCode::Down => form.cycle_field(false),
            KeyCode::Up => form.cycle_field(true),
            KeyCode::Backspace => form.backspace(),
            KeyCode::Left
                if matches!(
                    form.field,
                    crate::app::OrchFormField::Target
                        | crate::app::OrchFormField::ActiveAgent
                        | crate::app::OrchFormField::Start
                        | crate::app::OrchFormField::Agent
                        | crate::app::OrchFormField::RunIn
                        | crate::app::OrchFormField::Access
                ) =>
            {
                form.cycle_choice(true)
            }
            KeyCode::Right | KeyCode::Char(' ')
                if matches!(
                    form.field,
                    crate::app::OrchFormField::Target
                        | crate::app::OrchFormField::ActiveAgent
                        | crate::app::OrchFormField::Start
                        | crate::app::OrchFormField::Agent
                        | crate::app::OrchFormField::RunIn
                        | crate::app::OrchFormField::Access
                ) =>
            {
                form.cycle_choice(false)
            }
            KeyCode::Char(c) => form.push_char(c),
            _ => {}
        }
    }

    /// Create the task from the form (title required; paths/deps whitespace-split).
    /// On error the form stays open showing why.
    pub(crate) fn submit_orch_form(&mut self) {
        let (
            kind,
            title,
            prompt,
            agent,
            automation_target,
            active_agent,
            mode,
            access,
            start,
            schedule,
            timezone,
            paths,
            deps,
            gate,
            workspace_id,
            commander_origin,
        ) = {
            let Some(f) = self.orch_form.as_ref() else {
                return;
            };
            (
                f.kind,
                f.title.trim().to_string(),
                f.prompt.trim().to_string(),
                f.agent.trim().to_string(),
                f.automation_target,
                f.active_agents.get(f.active_agent).cloned(),
                f.mode,
                f.access,
                f.start,
                f.schedule.trim().to_string(),
                f.timezone.clone(),
                f.paths
                    .split_whitespace()
                    .map(String::from)
                    .collect::<Vec<_>>(),
                f.deps
                    .split_whitespace()
                    .map(String::from)
                    .collect::<Vec<_>>(),
                {
                    let g = f.gate.trim();
                    (!g.is_empty()).then(|| g.to_string())
                },
                f.workspace_id.clone(),
                f.commander_origin,
            )
        };
        let result = match kind {
            crate::app::OrchFormKind::Task => self.submit_immediate_orch_task(
                title,
                prompt,
                agent,
                mode,
                start == crate::app::OrchFormStart::Now,
                paths,
                deps,
                gate,
                workspace_id.clone(),
            ),
            crate::app::OrchFormKind::Automation => self.submit_scheduled_orch_task(
                title,
                prompt,
                agent,
                automation_target,
                active_agent,
                mode,
                access,
                start,
                schedule,
                timezone,
                paths,
                gate,
                workspace_id,
            ),
        };
        match result {
            Ok(()) if commander_origin => {
                let id = match kind {
                    crate::app::OrchFormKind::Task => self
                        .orch
                        .tasks
                        .get(self.orch_cursor)
                        .map(|task| task.id.as_str()),
                    crate::app::OrchFormKind::Automation => self
                        .automation
                        .automations
                        .get(self.orch_automation_cursor)
                        .map(|item| item.id.as_str()),
                };
                if let Some(commander) = self.commander.as_mut() {
                    commander.focused = true;
                    commander.receipt = id.map(|id| {
                        format!(
                            "{} {id} created",
                            if kind == crate::app::OrchFormKind::Task {
                                "Task"
                            } else {
                                "Automation"
                            }
                        )
                    });
                }
            }
            Err(message) => {
                if let Some(form) = self.orch_form.as_mut() {
                    form.error = Some(message);
                }
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_immediate_orch_task(
        &mut self,
        title: String,
        prompt: String,
        agent: String,
        mode: TaskWorkerMode,
        start_now: bool,
        paths: Vec<String>,
        deps: Vec<String>,
        gate: Option<String>,
        workspace_id: Option<String>,
    ) -> Result<(), String> {
        let descriptor = if start_now {
            Some(
                crate::agent::registry::find(&agent)
                    .filter(|descriptor| crate::agent::registry::supports_local_task(descriptor))
                    .ok_or_else(|| format!("unsupported agent: {agent}"))?,
            )
        } else {
            None
        };
        if start_now && prompt.is_empty() {
            return Err("Prompt is required when Start is Now".into());
        }
        let workspace = self.orch_form_workspace_index(workspace_id.as_deref())?;
        let project = self
            .task_project_at(workspace)
            .ok_or_else(|| "No workspace is available for this task".to_string())?;
        let before = self.orch.clone();
        let task = self
            .orch
            .add_task_with_prompt_in_project(
                title,
                (!prompt.is_empty()).then_some(prompt),
                paths,
                deps,
                gate,
                Some(project),
            )
            .map_err(|error| error.message)?;
        if let Err(error) = self.orch.try_save() {
            self.orch = before;
            return Err(format!("could not save task: {error}"));
        }
        let id = task.id.clone();
        self.emit_event("task.added", super::dispatch::task_json(&task));
        self.orch_form = None;
        self.orch_view = crate::app::OrchView::Tasks;
        self.orch_cursor = self.orch.tasks.len().saturating_sub(1);
        if let Some(descriptor) = descriptor {
            self.start_task_from_ui(id, Some(descriptor.id.to_string()), mode, None, false);
        } else {
            self.show_toast(format!("added {id}"));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_scheduled_orch_task(
        &mut self,
        title: String,
        prompt: String,
        agent: String,
        automation_target: crate::app::OrchAutomationTarget,
        active_agent: Option<crate::app::OrchActiveAgent>,
        mode: TaskWorkerMode,
        access: crate::automation::AutomationAccess,
        start: crate::app::OrchFormStart,
        schedule: String,
        timezone: String,
        paths: Vec<String>,
        gate: Option<String>,
        bound_workspace_id: Option<String>,
    ) -> Result<(), String> {
        if prompt.is_empty() {
            return Err("Prompt is required for a scheduled agent".into());
        }
        let now = crate::automation::unix_now();
        let trigger = parse_orch_schedule(start, &schedule, &timezone, now)?;
        let (target, agent_id, workspace_id, task_paths, task_gate) = match automation_target {
            crate::app::OrchAutomationTarget::NewWorker => {
                let descriptor = crate::agent::registry::find(&agent)
                    .ok_or_else(|| format!("unsupported agent: {agent}"))?;
                if !descriptor
                    .automation
                    .is_some_and(|operations| operations.supports(access))
                {
                    return Err(format!(
                        "{} does not support {} scheduled access",
                        descriptor.id,
                        access.label().to_ascii_lowercase()
                    ));
                }
                let workspace_index =
                    self.orch_form_workspace_index(bound_workspace_id.as_deref())?;
                let workspace_id = self
                    .workspaces
                    .get(workspace_index)
                    .map(|workspace| workspace.id.clone())
                    .ok_or_else(|| "an active workspace is required".to_string())?;
                (
                    crate::automation::AutomationTarget::NewWorker,
                    descriptor.id.to_string(),
                    workspace_id,
                    paths,
                    gate,
                )
            }
            crate::app::OrchAutomationTarget::ActiveAgent => {
                let target = active_agent
                    .ok_or_else(|| "No live agent is available for this automation".to_string())?;
                if bound_workspace_id
                    .as_deref()
                    .is_some_and(|id| id != target.workspace_id)
                {
                    return Err("Selected agent is outside the bound workspace".into());
                }
                (
                    crate::automation::AutomationTarget::ActiveAgent {
                        pane_id: target.pane.0,
                        terminal_id: target.terminal_id,
                        if_busy: crate::automation::ActiveAgentBusyPolicy::Wait,
                        durable: None,
                    },
                    target.agent,
                    target.workspace_id,
                    Vec::new(),
                    None,
                )
            }
        };
        let mut input = crate::automation::CreateAutomation {
            name: title.clone(),
            enabled: true,
            trigger,
            target,
            task: crate::automation::TaskTemplate {
                title,
                prompt,
                agent_id,
                workspace_id,
                mode,
                access,
                paths: task_paths,
                gate: task_gate,
            },
            policy: crate::automation::AutomationPolicy::default(),
        };
        if matches!(
            input.target,
            crate::automation::AutomationTarget::ActiveAgent { .. }
        ) {
            self.prepare_active_agent_target(&mut input.target, &mut input.task)
                .map_err(|(_, message)| message)?;
        } else {
            // Reuse ORCH validation before changing automation state.
            let mut probe = crate::orch::OrchState::default();
            probe
                .add_task(
                    input.task.title.clone(),
                    input.task.paths.clone(),
                    Vec::new(),
                    input.task.gate.clone(),
                )
                .map_err(|error| error.message)?;
        }
        let item = self
            .automation
            .create(input, None, now)
            .map_err(|error| error.message)?;
        self.persist_automation();
        if item.target.is_durable_active_agent() {
            self.initialize_durable_active_target_state(&item);
        }
        self.emit_event(
            "automation.created",
            crate::automation::definition_event(&item),
        );
        self.orch_form = None;
        self.orch_view = crate::app::OrchView::Automations;
        self.orch_automation_cursor = self.automation.automations.len().saturating_sub(1);
        self.show_toast(format!("scheduled {}", item.id));
        Ok(())
    }

    fn orch_form_workspace_index(&self, id: Option<&str>) -> Result<usize, String> {
        match id {
            Some(id) => self
                .workspaces
                .iter()
                .position(|workspace| workspace.id == id)
                .ok_or_else(|| "Selected workspace is no longer available".to_string()),
            None => self
                .workspaces
                .get(self.active_ws)
                .map(|_| self.active_ws)
                .ok_or_else(|| "No active workspace is available".to_string()),
        }
    }

    /// The task under the board cursor, if any.
    fn orch_selected_id(&self) -> Option<String> {
        self.orch.tasks.get(self.orch_cursor).map(|t| t.id.clone())
    }

    /// Select a task by its stable id. Mouse rows and menus use this rather than
    /// retaining a mutable list index across frames.
    pub fn orch_select_task(&mut self, id: &str) -> bool {
        let Some(index) = self.orch.tasks.iter().position(|task| task.id == id) else {
            return false;
        };
        self.orch_cursor = index;
        true
    }

    pub fn orch_jump_to_task(&mut self, id: &str) {
        if self.orch_select_task(id) {
            self.orch_action_jump();
        }
    }

    /// Activate one rendered ORCH control. Task-row double-click timing remains
    /// in the input layer; everything else routes through the existing board
    /// actions here.
    pub fn orch_activate_hit(&mut self, hit: crate::app::OrchHit) {
        match hit {
            crate::app::OrchHit::View(view) => {
                self.orch_view = view;
                self.orch_scroll = 0;
            }
            crate::app::OrchHit::Automation(id) => {
                self.orch_select_automation(&id);
            }
            crate::app::OrchHit::Worker(id) => {
                if self.orch_select_task(&id) {
                    self.orch_action_jump();
                }
            }
            crate::app::OrchHit::NewTask => self.open_orch_form(),
            crate::app::OrchHit::FormKind(kind) => {
                if let Some(form) = self.orch_form.as_mut() {
                    form.set_kind(kind);
                }
            }
            crate::app::OrchHit::FormField(field) => {
                if let Some(form) = self.orch_form.as_mut() {
                    if form.fields().contains(&field) {
                        form.field = field;
                        if matches!(
                            field,
                            crate::app::OrchFormField::Target
                                | crate::app::OrchFormField::ActiveAgent
                                | crate::app::OrchFormField::Start
                                | crate::app::OrchFormField::Agent
                                | crate::app::OrchFormField::RunIn
                                | crate::app::OrchFormField::Access
                        ) {
                            form.cycle_choice(false);
                        }
                    }
                }
            }
            crate::app::OrchHit::FormCreate => self.submit_orch_form(),
            crate::app::OrchHit::FormCancel => self.close_orch_form(),
            crate::app::OrchHit::FormModal => {}
            crate::app::OrchHit::StartChoice(cursor) => {
                if let Some(start) = self.orch_start.as_mut() {
                    start.cursor = cursor.min(agent_choices().len().saturating_sub(1));
                    start.step = crate::app::OrchStartStep::Agent;
                }
            }
            crate::app::OrchHit::StartMode(mode) => {
                if let Some(start) = self.orch_start.as_mut() {
                    start.mode = mode;
                    start.step = crate::app::OrchStartStep::Agent;
                }
            }
            crate::app::OrchHit::FlowMode(mode) => self.orch_flow_mode = mode,
            crate::app::OrchHit::StartCommit => {
                self.handle_orch_start_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            }
            crate::app::OrchHit::StartCancel => self.orch_start = None,
            crate::app::OrchHit::DetailClose => self.orch_detail = None,
            crate::app::OrchHit::DetailModal => {}
            crate::app::OrchHit::DetailOpenTarget => self.open_automation_detail_target(),
            crate::app::OrchHit::Task(_) => {}
        }
    }

    fn selected_automation_id(&self) -> Option<String> {
        self.automation
            .automations
            .get(self.orch_automation_cursor)
            .map(|automation| automation.id.clone())
    }

    pub(crate) fn orch_select_automation(&mut self, id: &str) -> bool {
        let Some(index) = self
            .automation
            .automations
            .iter()
            .position(|automation| automation.id == id)
        else {
            return false;
        };
        self.orch_automation_cursor = index;
        true
    }

    fn orch_automation_toggle(&mut self) {
        let Some(id) = self.selected_automation_id() else {
            return;
        };
        let enabled = !self
            .automation
            .automation(&id)
            .is_some_and(|item| item.enabled);
        let now = crate::automation::unix_now();
        if enabled {
            let Some(automation) = self.automation.automation(&id).cloned() else {
                return;
            };
            if matches!(
                automation.target,
                crate::automation::AutomationTarget::ActiveAgent { .. }
            ) {
                if let Err((_, message)) =
                    self.validate_active_agent_target(&automation.target, &automation.task)
                {
                    self.show_toast(message);
                    return;
                }
            }
        }
        match self.automation.set_enabled(&id, enabled, now) {
            Ok(item) => {
                self.persist_automation();
                self.emit_event(
                    if enabled {
                        "automation.enabled"
                    } else {
                        "automation.disabled"
                    },
                    crate::automation::definition_event(&item),
                );
                self.show_toast(format!(
                    "{id}: {}",
                    if enabled { "scheduled" } else { "paused" }
                ));
            }
            Err(error) => self.show_toast(error.message),
        }
    }

    /// Toggle one definition selected through a stable context-menu identity.
    pub(super) fn orch_toggle_automation(&mut self, id: &str) {
        if self.orch_select_automation(id) {
            self.orch_automation_toggle();
        }
    }

    fn orch_automation_run(&mut self) {
        let Some(id) = self.selected_automation_id() else {
            return;
        };
        let now = crate::automation::unix_now();
        match self.automation.request_run(&id, None, now) {
            Ok(run) => {
                self.persist_automation();
                let run_id = run.id.clone();
                self.emit_event(
                    "automation.run_queued",
                    serde_json::json!({"automation_id": id, "run_id": run_id, "scheduled_at": now}),
                );
                self.start_pending_automation_runs(now);
            }
            Err(error) => self.show_toast(error.message),
        }
    }

    /// Queue one definition selected through a stable context-menu identity.
    pub(super) fn orch_run_automation(&mut self, id: &str) {
        if self.orch_select_automation(id) {
            self.orch_automation_run();
        }
    }

    fn orch_automation_detail(&mut self) {
        if let Some(id) = self.selected_automation_id() {
            self.open_automation_detail(&id);
        }
    }

    pub(crate) fn open_automation_detail(&mut self, id: &str) {
        let Some(automation) = self.automation.automation(id) else {
            return;
        };
        self.orch_automation_preview = crate::automation::AutomationState::preview(
            &automation.trigger,
            crate::automation::unix_now(),
            5,
        )
        .unwrap_or_default();
        self.orch_detail = Some(id.to_string());
        self.orch_detail_scroll = 0;
    }

    fn orch_automation_delete(&mut self) {
        let Some(id) = self.selected_automation_id() else {
            return;
        };
        match self.automation.delete(&id) {
            Ok(item) => {
                self.persist_automation();
                self.orch_automation_cursor = self
                    .orch_automation_cursor
                    .min(self.automation.automations.len().saturating_sub(1));
                self.emit_event("automation.deleted", serde_json::json!({"id": item.id}));
                self.show_toast(format!("{id} deleted"));
            }
            Err(error) => self.show_toast(error.message),
        }
    }

    /// Delete one definition selected through a stable context-menu identity.
    pub(super) fn orch_delete_automation(&mut self, id: &str) {
        if self.orch_select_automation(id) {
            self.orch_automation_delete();
        }
    }

    pub(crate) fn close_orch_menu(&mut self) {
        self.orch_menu = None;
        self.active_frame.clear_orch_menu();
    }

    pub fn open_orch_menu(&mut self, id: &str, col: u16, row: u16) {
        if self.orch_select_task(id) {
            self.active_frame.clear_orch_menu();
            self.orch_menu = Some(crate::app::OrchMenu {
                task: id.to_string(),
                anchor: (col, row),
            });
        }
    }

    pub fn orch_menu_items(&self, id: &str) -> Vec<crate::app::OrchMenuItem> {
        use crate::app::OrchMenuItem as Item;
        use crate::orch::TaskStatus;

        let Some(task) = self.orch.task(id) else {
            return Vec::new();
        };
        let mut items = Vec::new();
        if task.assignee.is_some() {
            items.push(Item::Jump);
        } else if !matches!(
            task.status,
            TaskStatus::Done | TaskStatus::Merging | TaskStatus::Merged
        ) {
            items.push(Item::Start);
        }
        items.push(Item::Details);
        match task.status {
            TaskStatus::Queued => {}
            TaskStatus::Claimed | TaskStatus::Running | TaskStatus::Review | TaskStatus::Failed => {
                items.extend([Item::Done, Item::Release]);
            }
            TaskStatus::Blocked => {
                if task.worker_mode != Some(TaskWorkerMode::Workspace) {
                    items.push(Item::Merge);
                }
                items.push(Item::Release);
            }
            TaskStatus::Done if task.worker_mode != Some(TaskWorkerMode::Workspace) => {
                items.push(Item::Merge)
            }
            TaskStatus::Done => {}
            TaskStatus::Merging | TaskStatus::Merged => {}
        }
        if matches!(
            task.status,
            TaskStatus::Done | TaskStatus::Failed | TaskStatus::Review | TaskStatus::Blocked
        ) {
            items.push(Item::Retry);
        }
        items.extend([Item::Divider, Item::CopyId]);
        if task.worktree.is_some() {
            items.push(Item::CopyWorktree);
        }
        if !matches!(
            task.status,
            TaskStatus::Claimed | TaskStatus::Running | TaskStatus::Merging
        ) {
            items.extend([Item::Divider, Item::Delete]);
        }
        items
    }

    pub fn orch_menu_click(&mut self, col: u16, row: u16) {
        if self.orch_menu.is_none() {
            return;
        }
        let item = self
            .active_frame
            .orch_menu_items
            .iter()
            .find(|(item, rect)| {
                !matches!(item, crate::app::OrchMenuItem::Divider)
                    && col >= rect.x
                    && col < rect.right()
                    && row >= rect.y
                    && row < rect.bottom()
            })
            .map(|(item, _)| *item);
        match item {
            Some(item) => self.orch_menu_action(item),
            None => self.close_orch_menu(),
        }
    }

    pub fn orch_menu_action(&mut self, item: crate::app::OrchMenuItem) {
        use crate::app::OrchMenuItem as Item;

        let Some(id) = self.orch_menu.as_ref().map(|menu| menu.task.clone()) else {
            return;
        };
        self.close_orch_menu();
        if !self.orch_select_task(&id) {
            return;
        }
        match item {
            Item::Start => self.orch_action_start(),
            Item::Jump => self.orch_action_jump(),
            Item::Details => self.orch_action_detail(),
            Item::Done => self.orch_action_done(),
            Item::Retry => self.orch_action_retry(),
            Item::Merge => self.orch_action_merge(),
            Item::Release => self.orch_action_release(),
            Item::CopyId => {
                self.pending_clipboard = Some(id);
            }
            Item::CopyWorktree => {
                if let Some(path) = self.orch.task(&id).and_then(|task| task.worktree.clone()) {
                    self.pending_clipboard = Some(path);
                }
            }
            Item::Delete => self.orch_action_delete(),
            Item::Divider => {}
        }
    }

    /// Board `s`: open the **start-worker picker** for the selected task, after
    /// pre-flight checks so the picker never opens for an unstartable task.
    fn orch_action_start(&mut self) {
        let Some(id) = self.orch_selected_id() else {
            return;
        };
        let Some(task) = self.orch.task(&id) else {
            return;
        };
        if task.assignee.is_some() {
            self.show_toast(format!("{id} already has a worker — ⏎ jumps to it"));
            return;
        }
        if !self.orch.ready(&id) {
            self.show_toast(format!("{id}: dependencies aren't done yet"));
            return;
        }
        let existing_mode = task.worker_mode;
        let workspace_id = self.ws().id.as_str();
        let shared_workers = self
            .orch
            .tasks
            .iter()
            .filter(|task| {
                task.workspace_worker
                    .as_ref()
                    .is_some_and(|binding| binding.workspace_id == workspace_id)
                    && matches!(
                        task.status,
                        TaskStatus::Claimed
                            | TaskStatus::Running
                            | TaskStatus::Blocked
                            | TaskStatus::Review
                            | TaskStatus::Failed
                    )
            })
            .count();
        self.orch_start = Some(crate::app::OrchStart {
            task: id,
            cursor: self.orch_last_agent.min(agent_choices().len() - 1),
            step: if existing_mode.is_some() {
                crate::app::OrchStartStep::Agent
            } else {
                crate::app::OrchStartStep::Mode
            },
            mode: existing_mode.unwrap_or(TaskWorkerMode::Worktree),
            shared_workers,
        });
    }

    /// Key handling while the start-worker picker is open: `j/k` choose the
    /// agent, `⏎` starts the worker with it, `esc` cancels.
    pub fn handle_orch_start_key(&mut self, key: KeyEvent) {
        if self
            .orch_start
            .as_ref()
            .is_some_and(|start| start.step == crate::app::OrchStartStep::Mode)
        {
            // Two modes: each press flips once; a held key must not oscillate.
            if super::is_key_repeat(&key) {
                return;
            }
            match key.code {
                KeyCode::Esc => self.orch_start = None,
                KeyCode::Char('j')
                | KeyCode::Char('k')
                | KeyCode::Down
                | KeyCode::Up
                | KeyCode::Tab
                | KeyCode::BackTab => {
                    if let Some(start) = self.orch_start.as_mut() {
                        start.mode = match start.mode {
                            TaskWorkerMode::Worktree => TaskWorkerMode::Workspace,
                            TaskWorkerMode::Workspace => TaskWorkerMode::Worktree,
                        };
                    }
                }
                KeyCode::Enter => {
                    if let Some(start) = self.orch_start.as_mut() {
                        start.step = crate::app::OrchStartStep::Agent;
                    }
                }
                _ => {}
            }
            return;
        }
        let n = agent_choices().len();
        match key.code {
            KeyCode::Esc => self.orch_start = None,
            KeyCode::Backspace => {
                if let Some(start) = self.orch_start.as_mut() {
                    start.step = crate::app::OrchStartStep::Mode;
                }
            }
            KeyCode::Char('j') | KeyCode::Down | KeyCode::Tab => {
                if let Some(s) = self.orch_start.as_mut() {
                    s.cursor = (s.cursor + 1) % n;
                }
            }
            KeyCode::Char('k') | KeyCode::Up | KeyCode::BackTab => {
                if let Some(s) = self.orch_start.as_mut() {
                    s.cursor = (s.cursor + n - 1) % n;
                }
            }
            KeyCode::Enter => {
                if let Some(s) = self.orch_start.take() {
                    self.orch_last_agent = s.cursor;
                    let agent = agent_choices()[s.cursor].1.map(str::to_string);
                    self.start_worker_from_board(&s.task, agent, s.mode);
                }
            }
            _ => {}
        }
    }

    fn start_task_from_ui(
        &mut self,
        id: String,
        agent: Option<String>,
        mode: TaskWorkerMode,
        workspace_id: Option<String>,
        stay_on_board: bool,
    ) {
        let previous = stay_on_board.then(|| self.task_start_selection()).flatten();
        match self.task_start(&id, None, agent.clone(), mode, workspace_id.clone()) {
            Ok(_) => {
                if stay_on_board {
                    self.restore_task_start_selection(&previous);
                }
                let suffix = if stay_on_board {
                    " — ⏎ to jump in"
                } else {
                    ""
                };
                self.show_toast(format!("{id}: worker started{suffix}"));
            }
            Err(error) if is_worktree_create_pending(&error) => {
                self.show_toast(format!("{id}: creating worktree…"));
                let scheduled = self.schedule_pending_worktree(move |app, result| {
                    match result {
                        Ok(()) => {
                            app.start_task_from_ui(id, agent, mode, workspace_id, stay_on_board);
                            app.discard_ready_worktree();
                        }
                        Err(message) => app.show_toast(message),
                    }
                    true
                });
                if let Err(message) = scheduled {
                    self.show_toast(message);
                }
            }
            Err((_, message)) => self.show_toast(message),
        }
    }

    /// Start a worker from the board and **stay on the board**: the worker
    /// spawns in the background, a toast confirms it, and `⏎` jumps into it
    /// when wanted — starting five workers is five keypresses, not five
    /// context switches.
    fn start_worker_from_board(&mut self, id: &str, agent: Option<String>, mode: TaskWorkerMode) {
        let prev_ws = self.active_ws;
        let legacy_projectless = self
            .orch
            .task(id)
            .is_some_and(|task| task.project.is_none());
        let workspace_id = if legacy_projectless {
            Some(self.workspaces[prev_ws].id.clone())
        } else if mode == TaskWorkerMode::Workspace {
            match self
                .orch
                .task(id)
                .and_then(|task| task.workspace_worker.as_ref())
                .map(|binding| binding.workspace_id.clone())
            {
                Some(id) if self.workspaces.iter().any(|workspace| workspace.id == id) => Some(id),
                Some(_) => None,
                None => Some(self.workspaces[prev_ws].id.clone()),
            }
        } else {
            None
        };
        self.start_task_from_ui(id.to_string(), agent, mode, workspace_id, true);
    }

    /// Board `o`: open the detail overlay for the selected task (branch,
    /// worktree, gate output, notes — the things you need when a gate fails).
    fn orch_action_detail(&mut self) {
        if let Some(id) = self.orch_selected_id() {
            self.orch_detail = Some(id);
            self.orch_detail_scroll = 0;
        }
    }

    /// Key handling while a task or automation detail overlay is open.
    pub fn handle_orch_detail_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('o') => self.orch_detail = None,
            KeyCode::Enter => self.open_automation_detail_target(),
            KeyCode::Char('j') | KeyCode::Down => self.orch_detail_scroll += 1,
            KeyCode::Char('k') | KeyCode::Up => {
                self.orch_detail_scroll = self.orch_detail_scroll.saturating_sub(1)
            }
            _ => {}
        }
    }

    fn open_automation_detail_target(&mut self) {
        let Some(id) = self.orch_detail.clone() else {
            return;
        };
        if let Some(pane) = self.automation_live_pane(&id) {
            self.orch_detail = None;
            self.focus_pane_global(pane);
            return;
        }
        let Some(index) = self
            .automation
            .automations
            .iter()
            .position(|automation| automation.id == id)
        else {
            return;
        };
        self.orch_detail = None;
        self.open_orch_board();
        self.orch_view = crate::app::OrchView::Automations;
        self.orch_automation_cursor = index;
    }

    /// Board `D`: delete the selected task (the ledger refuses if it's active).
    fn orch_action_delete(&mut self) {
        let Some(id) = self.orch_selected_id() else {
            return;
        };
        match self.delete_task_and_gate(&id) {
            Ok(_) => {
                self.orch.save();
                self.emit_event("task.deleted", serde_json::json!({ "id": id }));
                self.orch_cursor = self
                    .orch_cursor
                    .min(self.orch.tasks.len().saturating_sub(1));
                self.show_toast(format!("{id} deleted"));
            }
            Err(r) => self.show_toast(r.message),
        }
    }

    fn orch_action_done(&mut self) {
        let Some(id) = self.orch_selected_id() else {
            return;
        };
        match self.complete_task(&id) {
            Ok(true) => self.show_toast(format!("{id}: gate running…")),
            Ok(false) => self.show_toast(format!("{id} done")),
            Err((_, msg)) => self.show_toast(msg),
        }
    }

    fn orch_action_retry(&mut self) {
        let Some(id) = self.orch_selected_id() else {
            return;
        };
        match self.retry_task(&id) {
            Ok(TaskRetryResult::Task(task)) => {
                self.show_toast(format!("{id}: attempt {} queued", task.attempt));
                self.orch_action_start();
            }
            Ok(TaskRetryResult::AutomationRun(run)) => {
                self.show_toast(format!("{id}: retry queued as {}", run.id));
            }
            Err((_, message)) => self.show_toast(message),
        }
    }

    fn orch_action_merge(&mut self) {
        let Some(id) = self.orch_selected_id() else {
            return;
        };
        match self.start_task_merge(&id, None) {
            Ok(()) => self.show_toast(format!("{id}: merging…")),
            Err((_, msg)) => self.show_toast(msg),
        }
    }

    fn orch_action_release(&mut self) {
        let Some(id) = self.orch_selected_id() else {
            return;
        };
        match self.release_task_to_queue(&id) {
            Ok(_) => {
                self.orch.release_task_leases(&id);
                self.orch.save();
                self.emit_event("task.released", serde_json::json!({ "id": id }));
                self.sync_automation_task(&id);
                self.show_toast(format!("{id} released"));
            }
            Err(r) => self.show_toast(r.message),
        }
    }

    /// Jump to the selected task's worker pane (if it has one).
    fn orch_action_jump(&mut self) {
        let task = self.orch.tasks.get(self.orch_cursor);
        let pane = task.and_then(|t| t.assignee).map(PaneId);
        let durable = task.and_then(|task| task.worker_mode);
        match pane {
            Some(id) if self.panes.contains_key(&id) => self.focus_pane_global(id),
            _ if durable == Some(TaskWorkerMode::Worktree) => {
                self.show_toast("no worker pane — press s to reopen its worktree")
            }
            _ if durable == Some(TaskWorkerMode::Workspace) => {
                self.show_toast("no worker pane — press s to reopen its workspace tab")
            }
            _ => self.show_toast("no worker pane for this task"),
        }
    }

    /// Scroll the active board list (mouse wheel); moves its cursor so the
    /// selection follows in both the task and automation views.
    pub fn orch_scroll_by(&mut self, delta: i32) {
        let (cursor, last) = if self.orch_view == crate::app::OrchView::Automations {
            (
                &mut self.orch_automation_cursor,
                self.automation.automations.len().saturating_sub(1),
            )
        } else {
            (
                &mut self.orch_cursor,
                self.orch.tasks.len().saturating_sub(1),
            )
        };
        *cursor = if delta < 0 {
            cursor.saturating_sub((-delta) as usize)
        } else {
            (*cursor + delta as usize).min(last)
        };
    }
}

fn task_branch_name(task: &crate::orch::Task, requested: Option<String>) -> String {
    requested
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| task.branch.clone())
        .unwrap_or_else(|| {
            if task.attempt > 1 {
                format!("luvus/{}-retry-{}", task.id, task.attempt)
            } else {
                format!("luvus/{}", task.id)
            }
        })
}

/// Agents offered by the board's start-worker picker: (label, canonical id).
/// `None` = plain shell, no agent. The built-in registry owns the executable
/// and any task-prompt arguments, so adding an agent cannot leave this picker
/// stale.
pub fn agent_choices() -> &'static [(&'static str, Option<&'static str>)] {
    static CHOICES: std::sync::OnceLock<Vec<(&'static str, Option<&'static str>)>> =
        std::sync::OnceLock::new();
    CHOICES.get_or_init(|| {
        crate::agent::registry::local_task_descriptors()
            .map(|descriptor| (descriptor.id, Some(descriptor.id)))
            .chain(std::iter::once(("shell", None)))
            .collect()
    })
}

/// Canonical built-in agents that ORCH can launch with a task briefing. The
/// creation form uses this projection directly so it cannot drift into a free
/// text list or include the shell-only picker entry.
pub fn task_agent_choices() -> &'static [&'static str] {
    static CHOICES: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    CHOICES.get_or_init(|| {
        crate::agent::registry::local_task_descriptors()
            .map(|descriptor| descriptor.id)
            .collect()
    })
}

/// Built-in agents with at least one reviewed unattended launch profile.
pub fn automation_agent_choices() -> &'static [&'static str] {
    static CHOICES: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    CHOICES.get_or_init(|| {
        crate::agent::registry::descriptors()
            .iter()
            .filter(|descriptor| descriptor.automation.is_some())
            .map(|descriptor| descriptor.id)
            .collect()
    })
}

/// Built-in automation agents that support one exact access profile.
pub fn automation_agent_choices_for(
    access: crate::automation::AutomationAccess,
) -> &'static [&'static str] {
    static READ_ONLY: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    static WORKSPACE: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    static FULL_ACCESS: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    let choices = match access {
        crate::automation::AutomationAccess::ReadOnly => &READ_ONLY,
        crate::automation::AutomationAccess::Workspace => &WORKSPACE,
        crate::automation::AutomationAccess::FullAccess => &FULL_ACCESS,
    };
    choices.get_or_init(|| {
        crate::agent::registry::descriptors()
            .iter()
            .filter(|descriptor| {
                descriptor
                    .automation
                    .is_some_and(|operations| operations.supports(access))
            })
            .map(|descriptor| descriptor.id)
            .collect()
    })
}

/// Whether one built-in automation agent has a reviewed launch profile for the
/// requested access level. The creation form uses this for presentation only;
/// submission repeats the same descriptor-owned validation before mutation.
pub fn automation_agent_supports(agent: &str, access: crate::automation::AutomationAccess) -> bool {
    crate::agent::registry::find(agent)
        .and_then(|descriptor| descriptor.automation)
        .is_some_and(|operations| operations.supports(access))
}

fn task_tab_name(task: &crate::orch::Task) -> String {
    let value = format!("{} · {}", task.id, task.title.trim());
    value.chars().take(crate::app::TAB_NAME_MAX).collect()
}

/// Queue the launch text and its Enter as one ordered PTY action.
fn submit_agent_launch(pane: &crate::terminal::pty::Pane, line: &str) -> Result<(), String> {
    pane.try_submit_text(line)
}

/// The structured briefing a worker agent starts with: what the task is, its
/// boundaries, its gate, and the contract for reporting back over the socket.
pub(crate) fn task_briefing(task: &crate::orch::Task, mode: TaskWorkerMode) -> String {
    let id = &task.id;
    let location = match mode {
        TaskWorkerMode::Worktree => "This directory is your isolated git worktree.",
        TaskWorkerMode::Workspace => {
            "This is a shared workspace checkout. Preserve unrelated changes and do not assume file isolation."
        }
    };
    let mut b = format!(
        "You are the worker for luvus task {id}: {}. {location} Use the Luvus executable named by `LUVUS_BIN_PATH` for task commands. The `luvus` command in this pane is also pinned to that same binary and server.",
        task.title
    );
    if let Some(prompt) = task
        .prompt
        .as_deref()
        .filter(|prompt| !prompt.trim().is_empty())
    {
        b.push('\n');
        b.push_str(prompt.trim());
    }
    if !task.paths.is_empty() {
        b.push_str(&format!(
            " Only touch these paths: {}.",
            task.paths.join(" ")
        ));
    }
    if let Some(g) = task.gate.as_deref().filter(|g| !g.trim().is_empty()) {
        b.push_str(&format!(" The quality gate is `{g}` — it must pass."));
    }
    if let Some(note) = task.notes.last().filter(|note| !note.trim().is_empty()) {
        b.push_str("\n\nNote from earlier work:\n");
        b.push_str(note.trim());
    }
    match mode {
        TaskWorkerMode::Worktree => b.push_str(&format!(
            " When finished: commit all changes here, then run `luvus task done {id}`."
        )),
        TaskWorkerMode::Workspace => b.push_str(&format!(
            " When finished, leave the shared checkout intact and run `luvus task done {id}`."
        )),
    }
    b.push_str(&format!(
        " Report work progress only with `luvus task update {id} --note <text>`. If you \
         can estimate model context-window consumption, report it with `luvus task \
         heartbeat {id} --context-used <0..1>`, where 0.6 means 60% of the model \
         context window is consumed, not 60% task progress. Omit the heartbeat when \
         context-window usage is unknown."
    ));
    b
}

/// Validate and stage the data for one manual launch before creating resources.
fn manual_agent_launch(
    agent: &str,
    task: &crate::orch::Task,
    mode: TaskWorkerMode,
) -> Result<TaskAgentLaunch, String> {
    let briefing = task_briefing(task, mode);
    if crate::orch::contains_multiline_control(&briefing) {
        return Err("task briefing must not contain terminal control characters".to_string());
    }
    let agent = agent.trim();
    if agent.is_empty() {
        return Err("agent command cannot be empty".to_string());
    }
    if crate::orch::contains_terminal_control(agent) {
        return Err("agent command must not contain terminal control characters".to_string());
    }
    crate::orch::worker::validate_agent_command(agent)?;
    Ok(TaskAgentLaunch::Manual {
        agent: agent.to_string(),
        briefing,
    })
}

/// The shell receives only a bounded private-runner command. The runner reloads
/// the claimed task and passes its full briefing directly to the agent process.
fn manual_agent_runner_line(shell: &str) -> String {
    let shell = ShellSyntax::of(shell);
    let program = match shell {
        ShellSyntax::PowerShell => "\"$env:LUVUS_BIN_PATH\"",
        ShellSyntax::Cmd => "\"%LUVUS_BIN_PATH%\"",
        ShellSyntax::Posix => "\"$LUVUS_BIN_PATH\"",
        ShellSyntax::Nushell => "$env.LUVUS_BIN_PATH",
    };
    format!("{} __task-worker", shell.invoke(program))
}

/// Validated data for a scheduled worker. The launch line is rendered only
/// once the worker pane exists, because its syntax depends on that pane's
/// shell.
#[derive(Debug)]
struct AutomationWorkerLaunch {
    executable: String,
    task_id: String,
    automation_id: String,
    run_id: String,
}

impl AutomationWorkerLaunch {
    fn line(&self, shell: &str) -> String {
        self.line_for(ShellSyntax::of(shell), !cfg!(windows))
    }

    fn line_for(&self, shell: ShellSyntax, task_id_prefix: bool) -> String {
        let command = format!(
            "{} __automation-worker {} {} {}",
            shell.invoke(&shell.quote(&self.executable)),
            shell.arg(&self.task_id),
            shell.arg(&self.automation_id),
            shell.arg(&self.run_id),
        );
        if task_id_prefix && shell == ShellSyntax::Posix {
            format!("LUVUS_TASK_ID={} {command}", shell.arg(&self.task_id))
        } else if task_id_prefix && shell == ShellSyntax::Nushell {
            // Nushell's `NAME=value` prefix rejects a quoted value, so a
            // task id that needs quoting goes through `with-env`.
            format!(
                "with-env {{ LUVUS_TASK_ID: {} }} {{ {command} }}",
                shell.arg(&self.task_id)
            )
        } else {
            command
        }
    }
}

fn automation_agent_launch_line(
    agent: &str,
    task: &crate::orch::Task,
    access: crate::automation::AutomationAccess,
) -> Result<AutomationWorkerLaunch, String> {
    let descriptor =
        crate::agent::registry::find(agent).ok_or_else(|| format!("unsupported agent: {agent}"))?;
    // Validate the adapter/access pair before anything is created. The private
    // runner resolves the same immutable descriptor again and launches it with
    // structured argv, avoiding a second layer of shell parsing.
    let _ = agent_automation_command(descriptor.id, access)?;
    let provenance = task
        .automation
        .as_ref()
        .ok_or_else(|| "scheduled task is missing automation provenance".to_string())?;
    // Shell startup files may reorder PATH after the PTY environment is set.
    // Invoke the owning server binary directly so debug, release, and named
    // sessions cannot accidentally route through a different Luvus install.
    let executable = std::env::current_exe()
        .map_err(|error| format!("could not resolve the Luvus automation runner: {error}"))?;
    Ok(AutomationWorkerLaunch {
        executable: executable.to_string_lossy().into_owned(),
        task_id: task.id.clone(),
        automation_id: provenance.automation_id.clone(),
        run_id: provenance.run_id.clone(),
    })
}

fn agent_automation_command(
    agent: &str,
    access: crate::automation::AutomationAccess,
) -> Result<String, String> {
    let descriptor =
        crate::agent::registry::find(agent).ok_or_else(|| format!("unsupported agent: {agent}"))?;
    let launch = descriptor
        .automation
        .and_then(|operations| operations.launch(access))
        .ok_or_else(|| {
            format!(
                "{} does not support {} scheduled access",
                descriptor.id,
                access.label().to_ascii_lowercase()
            )
        })?;
    Ok(std::iter::once(descriptor.launch_command)
        .chain(launch.args.iter().copied())
        .collect::<Vec<_>>()
        .join(" "))
}

struct TaskMergeJob {
    task: String,
    branch: String,
    previous: crate::orch::TaskStatus,
    repo: std::path::PathBuf,
    integration_root: std::path::PathBuf,
    integration_branch: String,
    reply: Option<(String, std::sync::mpsc::Sender<String>)>,
    app_tx: std::sync::mpsc::Sender<crate::event::AppEvent>,
}

/// Resolve repository metadata and run the merge gate away from the app owner.
/// `begin_merge` permits only one job, so two workers never mutate the shared
/// integration worktree concurrently.
fn spawn_task_merge(job: TaskMergeJob) -> Result<(), String> {
    std::thread::Builder::new()
        .name("luvus-task-merge".to_string())
        .spawn(move || {
            let result = (|| {
                if !crate::git::local::is_repo(&job.repo) {
                    return Err("the task's repository is no longer available".to_string());
                }
                let base = crate::git::local::default_branch(&job.repo);
                let repo_name = crate::git::local::worktrees(&job.repo)
                    .ok()
                    .and_then(|worktrees| {
                        worktrees
                            .into_iter()
                            .find(|worktree| worktree.is_main)
                            .map(|worktree| ws_name(&worktree.path))
                    })
                    .unwrap_or_else(|| ws_name(&job.repo));
                let integration_dir = job.integration_root.join(repo_name).join("__integration");
                crate::git::local::integrate_branch(
                    &job.repo,
                    &integration_dir,
                    &job.integration_branch,
                    &base,
                    &job.branch,
                )
            })();
            let _ = job.app_tx.send(crate::event::AppEvent::TaskMergeFinished {
                task: job.task,
                branch: job.branch,
                previous: job.previous,
                integration_branch: job.integration_branch,
                result,
                reply: job.reply,
            });
        })
        .map(|_| ())
        .map_err(|error| format!("cannot start merge worker: {error}"))
}

/// Run a task's `gate` shell command async and report the result back to the loop
/// via `AppEvent::TaskGateFinished` (ORCH-5). Fire-and-forget; the app stays
/// responsive while a `cargo test` / `npm test` gate runs.
fn spawn_gate(
    task: String,
    run: TaskGateRun,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    cwd: std::path::PathBuf,
    gate: String,
    app_tx: std::sync::mpsc::Sender<crate::event::AppEvent>,
) {
    std::thread::spawn(move || {
        let (code, out) = run_gate_command(&cwd, &gate, &cancelled);
        let _ = app_tx.send(crate::event::AppEvent::TaskGateFinished {
            task,
            generation: run.generation,
            attempt: run.attempt,
            code,
            out,
        });
    });
}

/// Run `gate` through the platform shell in `cwd`; returns its exit code and the
/// combined stdout+stderr.
fn run_gate_command(
    cwd: &std::path::Path,
    gate: &str,
    cancelled: &std::sync::atomic::AtomicBool,
) -> (Option<i32>, String) {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    const OUTPUT_CAP: usize = 64 * 1024;

    fn read_tail_capped<R: Read>(reader: &mut R) -> String {
        let mut kept = Vec::new();
        let mut chunk = [0_u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    let overflow = kept.len().saturating_add(read).saturating_sub(OUTPUT_CAP);
                    if overflow > 0 {
                        kept.drain(..overflow);
                    }
                    kept.extend_from_slice(&chunk[..read]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&kept).into_owned()
    }

    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(gate);
        c
    } else {
        let mut c = Command::new("sh");
        // Keep the shell alive briefly while its EXIT trap runs so the parent
        // can observe direct background children before Unix reparents them.
        // The gate remains in an environment value so its own positional
        // parameters retain the same meaning as a plain `sh -c` invocation.
        c.env("LUVUS_GATE_COMMAND", gate).args([
            "-c",
            "trap 'sleep 0.05' EXIT; eval \"unset LUVUS_GATE_COMMAND; $LUVUS_GATE_COMMAND\"",
        ]);
        c
    };
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::platform::no_window(&mut cmd);
    crate::platform::suspend_for_child_tree(&mut cmd);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => return (None, format!("failed to run gate: {error}")),
    };
    let mut tree_guard = match crate::platform::ChildTreeGuard::attach(&mut child) {
        Ok(guard) => guard,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return (None, format!("failed to contain gate process: {error}"));
        }
    };
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let stdout =
        std::thread::spawn(move || stdout.as_mut().map(read_tail_capped).unwrap_or_default());
    let stderr =
        std::thread::spawn(move || stderr.as_mut().map(read_tail_capped).unwrap_or_default());

    let (status, was_cancelled) = loop {
        tree_guard.refresh_descendants();
        if cancelled.load(Ordering::Acquire) {
            tree_guard.terminate();
            let _ = child.kill();
            break (child.wait(), true);
        }
        #[cfg(unix)]
        match crate::platform::child_exited_unreaped(&child) {
            Ok(true) => {
                // Keep the exited shell waitable until its original process
                // group is gone. Reaping first would allow the group ID to be
                // reused before cleanup can safely signal it.
                if let Err(error) = tree_guard.terminate_unreaped_root(&child) {
                    break (Err(error), false);
                }
                break (child.wait(), false);
            }
            Ok(false) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => break (Err(error), false),
        }
        #[cfg(not(unix))]
        match child.try_wait() {
            Ok(Some(status)) => break (Ok(status), false),
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => break (Err(error), false),
        }
    };

    // A shell may exit after leaving descendants behind. End the contained
    // group before joining the pipe readers so a background child cannot keep
    // this gate registered forever.
    tree_guard.terminate();
    let mut out = stdout.join().unwrap_or_default();
    out.push_str(&stderr.join().unwrap_or_default());
    if was_cancelled {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("gate cancelled");
        return (None, out);
    }
    match status {
        Ok(status) => (status.code(), out),
        Err(error) => {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&format!("failed to wait for gate: {error}"));
            (None, out)
        }
    }
}

/// The last `n` lines of `s` (for capturing a failed gate's tail in a note).
fn tail_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

fn parse_orch_schedule(
    start: crate::app::OrchFormStart,
    specification: &str,
    timezone: &str,
    now: u64,
) -> Result<crate::automation::Trigger, String> {
    use crate::automation::Trigger;
    match start {
        crate::app::OrchFormStart::Once => {
            crate::automation::parse_local_instant(specification, timezone)
                .map(|at_utc| Trigger::Once { at_utc })
                .map_err(|error| error.message)
        }
        crate::app::OrchFormStart::Hourly => {
            let minute = specification
                .parse::<u8>()
                .map_err(|_| "Hourly schedule must be a minute between 00 and 59".to_string())?;
            let anchor_utc = crate::automation::hourly_anchor(minute, timezone, now)
                .map_err(|error| error.message)?;
            Ok(Trigger::Interval {
                every_seconds: 3_600,
                anchor_utc,
            })
        }
        crate::app::OrchFormStart::Daily => Ok(Trigger::Daily {
            timezone: timezone.to_string(),
            second_of_day: crate::automation::parse_wall_time(specification)
                .map_err(|error| error.message)?,
        }),
        crate::app::OrchFormStart::Weekly => {
            let parts = specification.split_whitespace().collect::<Vec<_>>();
            let [days, time] = parts.as_slice() else {
                return Err("Weekly schedule must be `mon,fri HH:MM`".into());
            };
            Ok(Trigger::Weekly {
                timezone: timezone.to_string(),
                weekdays: days
                    .split(',')
                    .map(crate::automation::parse_weekday)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|error| error.message)?,
                second_of_day: crate::automation::parse_wall_time(time)
                    .map_err(|error| error.message)?,
            })
        }
        crate::app::OrchFormStart::Manual | crate::app::OrchFormStart::Now => {
            Err("Select an automation schedule".into())
        }
    }
}

#[cfg(test)]
mod tests;
