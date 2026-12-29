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

    pub fn open_orch_menu(&mut self, id: &str, col: u16, row: u16) {
        if self.orch_select_task(id) {
            self.orch_menu = Some(crate::app::OrchMenu {
                task: id.to_string(),
                anchor: (col, row),
                items: Vec::new(),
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
        let item = self.orch_menu.as_ref().and_then(|menu| {
            menu.items
                .iter()
                .find(|(item, rect)| {
                    !matches!(item, crate::app::OrchMenuItem::Divider)
                        && col >= rect.x
                        && col < rect.right()
                        && row >= rect.y
                        && row < rect.bottom()
                })
                .map(|(item, _)| *item)
        });
        match item {
            Some(item) => self.orch_menu_action(item),
            None => self.orch_menu = None,
        }
    }

    pub fn orch_menu_action(&mut self, item: crate::app::OrchMenuItem) {
        use crate::app::OrchMenuItem as Item;

        let Some(id) = self.orch_menu.as_ref().map(|menu| menu.task.clone()) else {
            return;
        };
        self.orch_menu = None;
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
mod tests {
    use super::*;
    use crate::event::AppEvent;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn board_opens_focuses_and_closes() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let tabs_before = app.ws().tabs.len();

        app.open_orch_board();
        assert!(app.active_is_orch(), "board tab is active after open");
        assert_eq!(app.ws().tabs.len(), tabs_before + 1);

        // Re-opening focuses the existing board rather than adding another.
        app.open_orch_board();
        assert_eq!(app.ws().tabs.len(), tabs_before + 1);

        // `q` closes it.
        app.handle_event(AppEvent::Key(KeyEvent::new(
            KeyCode::Char('q'),
            KeyModifiers::NONE,
        )));
        assert!(!app.active_is_orch(), "board closed with q");
        assert_eq!(app.ws().tabs.len(), tabs_before);
    }

    #[test]
    fn wheel_scroll_moves_the_cursor_clamped() {
        let _env = crate::persist::test_env("boardscroll");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        for _ in 0..3 {
            app.orch.add_task("t".into(), vec![], vec![], None).unwrap();
        }
        app.open_orch_board();
        app.orch_scroll_by(-5);
        assert_eq!(app.orch_cursor, 0); // clamped at the top
        app.orch_scroll_by(2);
        assert_eq!(app.orch_cursor, 2);
        app.orch_scroll_by(5);
        assert_eq!(app.orch_cursor, 2); // clamped at the last task (index 2 of 3)

        let workspace_id = app.workspaces[0].id.clone();
        for index in 0..3 {
            app.automation
                .create(
                    crate::automation::CreateAutomation {
                        name: format!("automation {index}"),
                        enabled: true,
                        trigger: crate::automation::Trigger::Once {
                            at_utc: 4_000_000_000 + index,
                        },
                        target: crate::automation::AutomationTarget::NewWorker,
                        task: crate::automation::TaskTemplate {
                            title: "review".into(),
                            prompt: "Review changes".into(),
                            agent_id: "codex".into(),
                            workspace_id: workspace_id.clone(),
                            mode: crate::orch::TaskWorkerMode::Workspace,
                            access: crate::automation::AutomationAccess::Workspace,
                            paths: Vec::new(),
                            gate: None,
                        },
                        policy: crate::automation::AutomationPolicy::default(),
                    },
                    None,
                    10,
                )
                .unwrap();
        }
        app.orch_view = crate::app::OrchView::Automations;
        app.orch_scroll_by(2);
        assert_eq!(app.orch_automation_cursor, 2);
        assert_eq!(app.orch_cursor, 2, "task selection stays independent");
        app.orch_scroll_by(-5);
        assert_eq!(app.orch_automation_cursor, 0);
    }

    #[test]
    fn task_start_spawns_a_worktree_worker() {
        // ORCH-3: `task start` creates a worktree + pane, claims the task for it,
        // binds the branch, and leases the task's paths. Needs a real repo (with a
        // commit, since `git worktree add` requires one). `test_env` isolates
        // LUVUS_HOME so the worktree lands in a temp dir.
        let _env = crate::persist::test_env("orch3");
        let base = std::env::temp_dir().join(format!("luvus-orch3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
        };
        git(&["init", "-q", "-b", "main"]);
        git(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ]);

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.create_workspace_at(repo.clone()); // the repo becomes the active workspace
        let project = app.task_project_at(app.active_ws).unwrap();
        app.orch
            .add_task_with_prompt_in_project(
                "auth".into(),
                None,
                vec!["src/auth/**".into()],
                vec![],
                None,
                Some(project),
            )
            .unwrap();

        let started = app
            .task_start("t1", None, None, TaskWorkerMode::Worktree, None)
            .expect("worker starts");
        let pane = started.pane;
        let path = started.cwd;

        // The worker's worktree is now the active workspace, under our managed dir.
        assert_eq!(app.ws().cwd, path);
        assert!(path.starts_with(crate::persist::config_dir().join("worktrees")));
        // The task is running in the worker pane and bound to its branch/worktree.
        let t = app.orch.task("t1").unwrap();
        assert_eq!(t.status, crate::orch::TaskStatus::Running);
        assert_eq!(t.assignee, Some(pane.0));
        assert_eq!(t.branch.as_deref(), Some("luvus/t1"));
        assert!(t.worktree.is_some());
        // Its declared paths were auto-leased for the worker.
        assert!(app
            .orch
            .leases
            .iter()
            .any(|l| l.pane == pane.0 && l.task == "t1"));

        // Starting again is rejected — it's already claimed.
        assert_eq!(
            app.task_start("t1", None, None, TaskWorkerMode::Worktree, None)
                .unwrap_err()
                .0,
            "already_claimed"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn task_start_without_focus_preserves_the_view_while_opening_a_worktree() {
        let _env = crate::persist::test_env("orch-start-no-focus");
        let base = crate::persist::config_dir().join("no-focus-repo");
        std::fs::create_dir_all(&base).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&base)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?} failed");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ]);

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(base));
        let original_workspace = app.ws().id.clone();
        let original_tab = app.ws().tabs[app.ws().active_tab].id.clone();
        let original_pane = app.layout().focus;
        app.zoomed = true;
        app.orch
            .add_task("background".into(), vec![], vec![], None)
            .unwrap();

        let started = app
            .task_start_with_focus(
                "t1",
                None,
                None,
                TaskWorkerMode::Worktree,
                Some(original_workspace.clone()),
                false,
            )
            .unwrap();

        assert_ne!(started.workspace_id, original_workspace);
        assert_eq!(app.ws().id, original_workspace);
        assert_eq!(app.ws().tabs[app.ws().active_tab].id, original_tab);
        assert_eq!(app.layout().focus, original_pane);
        assert!(app.zoomed);
        assert!(app
            .workspaces
            .iter()
            .any(|workspace| workspace.id == started.workspace_id));
        assert_eq!(app.orch.task("t1").unwrap().assignee, Some(started.pane.0));
    }

    #[test]
    fn task_start_rejects_a_lease_conflict_before_spawning() {
        let _env = crate::persist::test_env("orch-start-conflict");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        app.orch
            .add_task("owner".into(), vec!["src/**".into()], vec![], None)
            .unwrap();
        app.orch
            .add_task(
                "conflict".into(),
                vec!["src/auth/token.rs".into()],
                vec![],
                None,
            )
            .unwrap();
        app.orch
            .acquire_lease(pane.0, "t1".into(), vec!["src/**".into()])
            .unwrap();
        let panes_before = app.panes.len();
        let workspaces_before = app.workspaces.len();

        let err = app
            .task_start("t2", None, None, TaskWorkerMode::Worktree, None)
            .unwrap_err();

        assert_eq!(err.0, "lease_conflict");
        assert_eq!(app.panes.len(), panes_before, "no worker pane was spawned");
        assert_eq!(
            app.workspaces.len(),
            workspaces_before,
            "no worktree workspace was created"
        );
        let task = app.orch.task("t2").unwrap();
        assert_eq!(task.status, crate::orch::TaskStatus::Queued);
        assert_eq!(task.assignee, None);
    }

    #[test]
    fn failed_agent_submit_rolls_back_new_worktree_and_selection() {
        let _env = crate::persist::test_env("orch-start-submit-rollback");
        let base = crate::persist::config_dir().join("submit-rollback-repo");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&base)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {:?} failed", args);
        };
        git(&["init", "-q", "-b", "main"]);
        git(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ]);

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(base.clone()));
        let original_workspace = app.ws().id.clone();
        let original_tab = app.ws().tabs[app.ws().active_tab].id.clone();
        let original_pane = app.layout().focus;
        let workspace_count = app.workspaces.len();
        let pane_count = app.panes.len();
        let project = app.task_project_at(app.active_ws).unwrap();
        app.orch
            .add_task_with_prompt_in_project(
                "rollback".into(),
                None,
                vec![],
                vec![],
                None,
                Some(project),
            )
            .unwrap();

        let error = app
            .task_start_impl_with_submit(
                "t1",
                None,
                Some("codex".into()),
                TaskWorkerMode::Worktree,
                None,
                None,
                |_pane, _line| Err("injected submit failure".into()),
            )
            .unwrap_err();

        assert_eq!(error.0, "send_failed");
        assert_eq!(error.1, "injected submit failure");
        assert_eq!(app.workspaces.len(), workspace_count);
        assert_eq!(app.panes.len(), pane_count);
        assert_eq!(app.ws().id, original_workspace);
        assert_eq!(app.ws().tabs[app.ws().active_tab].id, original_tab);
        assert_eq!(app.layout().focus, original_pane);
        assert!(!crate::git::local::branch_exists(&base, "luvus/t1"));
        assert!(crate::git::local::worktrees(&base)
            .unwrap()
            .iter()
            .all(|worktree| worktree.branch.as_deref() != Some("luvus/t1")));
        let task = app.orch.task("t1").unwrap();
        assert_eq!(task.status, TaskStatus::Queued);
        assert_eq!(task.assignee, None);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn failed_agent_submit_does_not_close_a_reused_worker() {
        let _env = crate::persist::test_env("orch-start-reused-rollback");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        let workspace_id = app.ws().id.clone();
        let tab_id = app.ws().tabs[app.ws().active_tab].id.clone();
        let root = app.ws().cwd.display().to_string();
        app.orch
            .add_task("reuse".into(), vec![], vec![], None)
            .unwrap();
        app.orch.bind_workspace(
            "t1",
            WorkspaceWorkerBinding {
                workspace_id,
                tab_id,
                root,
            },
        );

        let error = app
            .task_start_impl_with_submit(
                "t1",
                None,
                Some("codex".into()),
                TaskWorkerMode::Workspace,
                None,
                None,
                |_pane, _line| Err("injected submit failure".into()),
            )
            .unwrap_err();

        assert_eq!(error.0, "send_failed");
        assert!(app.panes.contains_key(&pane));
        assert_eq!(app.layout().focus, pane);
        assert_eq!(app.orch.task("t1").unwrap().status, TaskStatus::Queued);
    }

    #[test]
    fn post_submit_failure_releases_claim_and_prepared_resources() {
        let _env = crate::persist::test_env("orch-start-finalize-rollback");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let original_pane = app.layout().focus;
        let original_tabs = app.ws().tabs.len();
        app.orch
            .add_task("finalize rollback".into(), vec![], vec![], None)
            .unwrap();
        let task = app.orch.task("t1").unwrap().clone();
        let selection = app.task_start_selection();
        let prepared = app.start_task_workspace(&task, None).unwrap();
        let worker = prepared.result.pane;
        crate::orch::worker::stage(worker, "t1", "codex", "briefing").unwrap();
        app.orch.claim("t1", worker.0).unwrap();
        app.orch.set_status("t1", TaskStatus::Running).unwrap();

        let error = app.fail_prepared_task_start(
            "t1",
            prepared,
            &selection,
            true,
            "injected_finalize_failure".into(),
            "injected finalize failure".into(),
        );

        assert_eq!(error.0, "injected_finalize_failure");
        assert_eq!(error.1, "injected finalize failure");
        assert_eq!(app.ws().tabs.len(), original_tabs);
        assert_eq!(app.layout().focus, original_pane);
        assert!(!app.panes.contains_key(&worker));
        assert!(!crate::orch::worker::staged_for_test(worker));
        let task = app.orch.task("t1").unwrap();
        assert_eq!(task.status, TaskStatus::Queued);
        assert_eq!(task.assignee, None);
    }

    #[test]
    fn task_start_workspace_creates_a_task_tab_without_a_worktree() {
        let _env = crate::persist::test_env("orch-workspace-worker");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let shared_root = crate::persist::config_dir().join("non-git-project");
        std::fs::create_dir_all(&shared_root).unwrap();
        assert!(app.create_workspace_at(shared_root));
        assert!(!crate::git::local::is_repo(&app.ws().cwd));
        let workspace_id = app.ws().id.clone();
        let root = app.ws().cwd.clone();
        let workspaces_before = app.workspaces.len();
        let tabs_before = app.ws().tabs.len();
        app.orch
            .add_task("shared checkout".into(), vec![], vec![], None)
            .unwrap();

        let started = app
            .task_start(
                "t1",
                None,
                None,
                TaskWorkerMode::Workspace,
                Some(workspace_id.clone()),
            )
            .expect("workspace worker starts");

        assert_eq!(started.mode, TaskWorkerMode::Workspace);
        assert_eq!(started.workspace_id, workspace_id);
        assert_eq!(started.cwd, root);
        assert_eq!(started.worktree, None);
        assert_eq!(started.branch, None);
        assert_eq!(app.workspaces.len(), workspaces_before);
        assert_eq!(app.ws().tabs.len(), tabs_before + 1);
        assert_eq!(app.ws().tabs.last().unwrap().id, started.tab_id);
        assert!(app
            .ws()
            .tabs
            .last()
            .unwrap()
            .name
            .as_deref()
            .is_some_and(|name| name.starts_with("t1 ·")));

        let task = app.orch.task("t1").unwrap();
        assert_eq!(task.status, TaskStatus::Running);
        assert_eq!(task.worker_mode, Some(TaskWorkerMode::Workspace));
        assert_eq!(task.assignee, Some(started.pane.0));
        assert_eq!(task.worktree, None);
        assert_eq!(task.branch, None);
        let binding = task.workspace_worker.as_ref().unwrap();
        assert_eq!(binding.workspace_id, started.workspace_id);
        assert_eq!(binding.tab_id, started.tab_id);
        assert_eq!(binding.root, root.display().to_string());
        assert_eq!(
            app.start_task_merge("t1", None).unwrap_err().0,
            "merge_unavailable"
        );

        let old_tab = started.tab_id;
        let task_tab = app.ws().tabs.len() - 1;
        app.close_tab(task_tab);
        let detached = app.orch.task("t1").unwrap();
        assert_eq!(detached.status, TaskStatus::Running);
        assert_eq!(detached.assignee, None);

        let reopened = app
            .task_start(
                "t1",
                None,
                None,
                TaskWorkerMode::Workspace,
                Some(workspace_id),
            )
            .expect("detached workspace worker reopens");
        assert_ne!(reopened.tab_id, old_tab);
        assert_eq!(app.orch.task("t1").unwrap().assignee, Some(reopened.pane.0));
    }

    #[test]
    fn workspace_restart_rejects_an_explicit_different_project() {
        let _env = crate::persist::test_env("orch-workspace-retarget");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let first_root = crate::persist::config_dir().join("workspace-one");
        let second_root = crate::persist::config_dir().join("workspace-two");
        std::fs::create_dir_all(&first_root).unwrap();
        std::fs::create_dir_all(&second_root).unwrap();
        assert!(app.create_workspace_at(first_root));
        let first_workspace = app.ws().id.clone();
        assert!(app.create_workspace_at(second_root));
        let second_workspace = app.ws().id.clone();
        app.orch
            .add_task("move shared worker".into(), vec![], vec![], None)
            .unwrap();

        let first = app
            .task_start(
                "t1",
                None,
                None,
                TaskWorkerMode::Workspace,
                Some(first_workspace.clone()),
            )
            .unwrap();
        app.orch.release_task("t1").unwrap();

        let error = app
            .task_start(
                "t1",
                None,
                None,
                TaskWorkerMode::Workspace,
                Some(second_workspace.clone()),
            )
            .unwrap_err();

        assert_eq!(error.0, "workspace_mismatch");
        let binding = app
            .orch
            .task("t1")
            .unwrap()
            .workspace_worker
            .as_ref()
            .unwrap();
        assert_eq!(binding.workspace_id, first_workspace);
        assert_eq!(binding.tab_id, first.tab_id);
        assert_eq!(app.orch.task("t1").unwrap().assignee, None);
        assert!(app
            .workspaces
            .iter()
            .find(|workspace| workspace.id == first_workspace)
            .unwrap()
            .tabs
            .iter()
            .any(|tab| tab.id == first.tab_id));
    }

    #[test]
    fn reconcile_rebinds_workspace_workers_by_stable_tab_identity() {
        let _env = crate::persist::test_env("orch-workspace-reconcile");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let live = app.layout().focus;
        let workspace_id = app.ws().id.clone();
        let tab_id = app.ws().tabs[app.ws().active_tab].id.clone();
        let root = app.ws().cwd.display().to_string();
        app.orch
            .add_task("restored".into(), vec![], vec![], None)
            .unwrap();
        app.orch.claim("t1", 999).unwrap();
        app.orch.set_status("t1", TaskStatus::Running).unwrap();
        app.orch.bind_workspace(
            "t1",
            WorkspaceWorkerBinding {
                workspace_id,
                tab_id,
                root,
            },
        );

        app.orch_reconcile();

        let task = app.orch.task("t1").unwrap();
        assert_eq!(task.status, TaskStatus::Running);
        assert_eq!(task.assignee, Some(live.0));
    }

    #[test]
    fn start_picker_opens_moves_and_cancels() {
        let _env = crate::persist::test_env("orchpick");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch.add_task("x".into(), vec![], vec![], None).unwrap();
        app.open_orch_board();
        let k = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);

        // `s` opens the picker for the selected task.
        app.handle_orch_key(k('s'));
        let start = app.orch_start.as_ref().expect("picker opens");
        assert_eq!(start.task, "t1");

        assert_eq!(start.step, crate::app::OrchStartStep::Mode);
        assert_eq!(start.mode, TaskWorkerMode::Worktree);

        // The first step selects the worker location.
        app.handle_orch_start_key(k('j'));
        assert_eq!(
            app.orch_start.as_ref().unwrap().mode,
            TaskWorkerMode::Workspace
        );
        app.handle_orch_start_key(k('k'));
        assert_eq!(
            app.orch_start.as_ref().unwrap().mode,
            TaskWorkerMode::Worktree
        );
        app.handle_orch_start_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            app.orch_start.as_ref().unwrap().step,
            crate::app::OrchStartStep::Agent
        );

        // j/k now move the agent cursor; esc cancels without starting anything.
        app.handle_orch_start_key(k('j'));
        assert_eq!(app.orch_start.as_ref().unwrap().cursor, 1);
        app.handle_orch_start_key(k('k'));
        assert_eq!(app.orch_start.as_ref().unwrap().cursor, 0);
        app.handle_orch_start_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.orch_start.is_none());
        assert_eq!(
            app.orch.task("t1").unwrap().status,
            crate::orch::TaskStatus::Queued
        );

        // `s` on a task with unmet deps never opens the picker.
        app.orch
            .add_task("y".into(), vec![], vec!["t1".into()], None)
            .unwrap();
        app.handle_orch_key(k('j'));
        app.handle_orch_key(k('s'));
        assert!(app.orch_start.is_none(), "deps unmet — toast, no picker");
    }

    #[test]
    fn short_start_picker_scrolls_to_every_supported_agent() {
        let _env = crate::persist::test_env("orchpick-scroll");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 16, tx).unwrap();
        app.orch.add_task("x".into(), vec![], vec![], None).unwrap();
        app.open_orch_board();
        app.handle_orch_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        app.handle_orch_start_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let last = agent_choices().len() - 1;
        app.orch_start.as_mut().unwrap().cursor = last;

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 16)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();

        assert!(rendered.contains(&format!("{}/{}", last + 1, last + 1)));
        assert!(rendered.contains("shell only"));
        assert!(app.orch_hits.iter().any(
            |(hit, _)| matches!(hit, crate::app::OrchHit::StartChoice(index) if *index == last)
        ));
    }

    #[test]
    fn picker_start_stays_on_the_board() {
        // Full flow on a real repo: `s` → pick "shell" → ⏎ spawns the worker,
        // marks the task Running, and keeps the board focused.
        let _env = crate::persist::test_env("orchstay");
        let base = std::env::temp_dir().join(format!("luvus-orchstay-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
        };
        git(&["init", "-q", "-b", "main"]);
        git(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ]);

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.create_workspace_at(repo.clone());
        app.orch.add_task("x".into(), vec![], vec![], None).unwrap();
        app.open_orch_board();
        let k = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);

        app.handle_orch_key(k('s'));
        app.handle_orch_start_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        // Select the "shell" choice (last row) and confirm.
        let last = agent_choices().len() - 1;
        if let Some(s) = app.orch_start.as_mut() {
            s.cursor = last;
        }
        app.handle_orch_start_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        let t = app.orch.task("t1").unwrap();
        assert_eq!(t.status, crate::orch::TaskStatus::Running);
        assert!(t.assignee.is_some());
        assert!(app.active_is_orch(), "the board keeps focus after start");
        assert_eq!(app.orch_last_agent, last, "the picker remembers the choice");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn task_start_adopts_a_leftover_worktree_for_its_branch() {
        // The reported failure mode: the ledger was reset (fresh t1) but a
        // worktree from an earlier run still has `luvus/t1` checked out — git
        // refuses a second worktree for the branch, so starting kept failing
        // and the task sat at queued. Now the leftover worktree is adopted.
        let _env = crate::persist::test_env("orchadopt");
        let base = std::env::temp_dir().join(format!("luvus-orchadopt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
        };
        git(&["init", "-q", "-b", "main"]);
        git(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ]);
        // The leftover: a worktree with luvus/t1 checked out, unknown to the ledger.
        let leftover = base.join("leftover-wt");
        git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "luvus/t1",
            leftover.to_str().unwrap(),
        ]);

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.create_workspace_at(repo.clone());
        let project = app.task_project_at(app.active_ws).unwrap();
        app.orch
            .add_task_with_prompt_in_project(
                "auth".into(),
                None,
                vec![],
                vec![],
                None,
                Some(project),
            )
            .unwrap();

        let path = app
            .task_start("t1", None, None, TaskWorkerMode::Worktree, None)
            .expect("start adopts")
            .cwd;
        assert_eq!(
            path.canonicalize().unwrap(),
            leftover.canonicalize().unwrap(),
            "the existing worktree is reused, not duplicated"
        );
        let t = app.orch.task("t1").unwrap();
        assert_eq!(t.status, crate::orch::TaskStatus::Running);
        assert_eq!(t.branch.as_deref(), Some("luvus/t1"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn task_start_rejects_persisted_worktree_from_another_requested_workspace() {
        let _env = crate::persist::test_env("orch-worktree-workspace");
        let base = crate::persist::config_dir().join("worktree-workspace-fixture");
        let _ = std::fs::remove_dir_all(&base);
        let repo_a = base.join("repo-a");
        let repo_b = base.join("repo-b");
        for repo in [&repo_a, &repo_b] {
            std::fs::create_dir_all(repo).unwrap();
            let git = |args: &[&str]| {
                let output = std::process::Command::new("git")
                    .args(args)
                    .current_dir(repo)
                    .output()
                    .unwrap();
                assert!(output.status.success(), "git {:?} failed", args);
            };
            git(&["init", "-q", "-b", "main"]);
            git(&[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ]);
        }
        let worktree_a = base.join("repo-a-task");
        let output = std::process::Command::new("git")
            .args([
                "worktree",
                "add",
                "-q",
                "-b",
                "luvus/t1",
                worktree_a.to_str().unwrap(),
            ])
            .current_dir(&repo_a)
            .output()
            .unwrap();
        assert!(output.status.success());

        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(repo_a.clone()));
        assert!(app.create_workspace_at(repo_b.clone()));
        let workspace_b = app
            .workspaces
            .iter()
            .find(|workspace| crate::platform::same_path(&workspace.cwd, &repo_b))
            .unwrap()
            .id
            .clone();
        app.orch
            .add_task("cross-repo".into(), vec![], vec![], None)
            .unwrap();
        app.orch.bind_worktree(
            "t1",
            Some(worktree_a.display().to_string()),
            Some("luvus/t1".into()),
        );

        let error = app
            .task_start(
                "t1",
                None,
                None,
                TaskWorkerMode::Worktree,
                Some(workspace_b),
            )
            .unwrap_err();

        assert_eq!(error.0, "workspace_mismatch");
        assert_eq!(
            app.orch.task("t1").unwrap().status,
            crate::orch::TaskStatus::Queued
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn reconcile_rebinds_worktree_tasks_and_requeues_dead_claims() {
        let _env = crate::persist::test_env("orchrec");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let live = *app.panes.keys().next().unwrap();
        let live_cwd = app.panes[&live].cwd.display().to_string();

        // t1: worktree-backed, bound to a stale pane id → rebound to the live
        // pane actually running in that folder.
        app.orch.add_task("a".into(), vec![], vec![], None).unwrap();
        app.orch.claim("t1", 9999).unwrap();
        app.orch
            .set_status("t1", crate::orch::TaskStatus::Running)
            .unwrap();
        app.orch
            .bind_worktree("t1", Some(live_cwd), Some("luvus/t1".into()));
        app.orch
            .acquire_lease(9999, "t1".into(), vec!["src/a/**".into()])
            .unwrap();
        // t2: worktree-backed but its folder has no pane → detached, stays Running.
        app.orch.add_task("b".into(), vec![], vec![], None).unwrap();
        app.orch.claim("t2", 9998).unwrap();
        app.orch
            .set_status("t2", crate::orch::TaskStatus::Running)
            .unwrap();
        app.orch.bind_worktree(
            "t2",
            Some("/nonexistent/worktree".into()),
            Some("luvus/t2".into()),
        );
        app.orch
            .acquire_lease(9998, "t2".into(), vec!["src/b/**".into()])
            .unwrap();
        // t3: a pure claim (no worktree) by a dead pane → back to the queue.
        app.orch.add_task("c".into(), vec![], vec![], None).unwrap();
        app.orch.claim("t3", 9997).unwrap();
        app.orch
            .acquire_lease(9997, "t3".into(), vec!["src/c/**".into()])
            .unwrap();
        // A malformed persisted lease for a missing task is also discarded.
        app.orch.leases.push(crate::orch::Lease {
            id: "orphan".into(),
            pane: 9996,
            task: "missing".into(),
            paths: vec!["src/orphan/**".into()],
            acquired: 0,
        });

        app.orch_reconcile();

        let t1 = app.orch.task("t1").unwrap();
        assert_eq!(t1.assignee, Some(live.0), "rebound to the live pane");
        assert_eq!(t1.status, crate::orch::TaskStatus::Running);
        let t2 = app.orch.task("t2").unwrap();
        assert_eq!(t2.assignee, None, "detached — no pane in its worktree");
        assert_eq!(t2.status, crate::orch::TaskStatus::Running, "work persists");
        let t3 = app.orch.task("t3").unwrap();
        assert_eq!(t3.assignee, None);
        assert_eq!(t3.status, crate::orch::TaskStatus::Queued, "requeued");
        assert_eq!(app.orch.leases.len(), 1, "only the live task keeps a lease");
        assert_eq!(app.orch.leases[0].task, "t1");
        assert_eq!(
            app.orch.leases[0].pane, live.0,
            "the lease follows the task's restored pane id"
        );
    }

    #[test]
    fn reconcile_restores_a_missing_worker_lease() {
        let _env = crate::persist::test_env("orch-lease-restore");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let live = *app.panes.keys().next().unwrap();
        let live_cwd = app.panes[&live].cwd.display().to_string();
        app.orch
            .add_task("work".into(), vec!["src/**".into()], vec![], None)
            .unwrap();
        app.orch.claim("t1", 9999).unwrap();
        app.orch
            .set_status("t1", crate::orch::TaskStatus::Running)
            .unwrap();
        app.orch
            .bind_worktree("t1", Some(live_cwd), Some("luvus/t1".into()));

        app.orch_reconcile();

        assert_eq!(app.orch.leases.len(), 1);
        assert_eq!(app.orch.leases[0].task, "t1");
        assert_eq!(app.orch.leases[0].pane, live.0);
        assert_eq!(app.orch.leases[0].paths, vec!["src/**"]);
    }

    #[test]
    fn reconcile_blocks_an_unprotected_legacy_overlap() {
        let _env = crate::persist::test_env("orch-lease-overlap");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let live = *app.panes.keys().next().unwrap();
        let live_cwd = app.panes[&live].cwd.display().to_string();
        for (title, path, stale_pane) in
            [("owner", "src/**", 9999), ("overlap", "src/lib.rs", 9998)]
        {
            let task = app
                .orch
                .add_task(title.into(), vec![path.into()], vec![], None)
                .unwrap();
            app.orch.claim(&task.id, stale_pane).unwrap();
            app.orch
                .set_status(&task.id, crate::orch::TaskStatus::Running)
                .unwrap();
            app.orch.bind_worktree(
                &task.id,
                Some(live_cwd.clone()),
                Some(format!("luvus/{}", task.id)),
            );
        }
        app.orch
            .acquire_lease(9999, "t1".into(), vec!["src/**".into()])
            .unwrap();

        app.orch_reconcile();

        assert_eq!(
            app.orch.leases.len(),
            1,
            "the first holder remains exclusive"
        );
        let blocked = app.orch.task("t2").unwrap();
        assert_eq!(blocked.status, crate::orch::TaskStatus::Blocked);
        assert!(blocked
            .outputs
            .last()
            .is_some_and(|line| line.contains("path lease recovery failed")));

        app.orch_reconcile();
        assert_eq!(
            app.orch.task("t2").unwrap().outputs.len(),
            1,
            "repeated startup reconciliation does not duplicate the failure"
        );
    }

    #[test]
    fn closing_a_worker_pane_detaches_its_task() {
        let _env = crate::persist::test_env("orchclose");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = *app.panes.keys().next().unwrap();

        // A worktree-backed worker: closing its pane detaches but stays Running.
        app.orch.add_task("a".into(), vec![], vec![], None).unwrap();
        app.orch.claim("t1", pane.0).unwrap();
        app.orch
            .set_status("t1", crate::orch::TaskStatus::Running)
            .unwrap();
        app.orch
            .bind_worktree("t1", Some("/tmp/wt".into()), Some("luvus/t1".into()));
        // A pure claim by the same pane: closing requeues it.
        app.orch.add_task("b".into(), vec![], vec![], None).unwrap();
        app.orch.claim("t2", pane.0).unwrap();

        app.close_pane(pane);

        let t1 = app.orch.task("t1").unwrap();
        assert_eq!(t1.assignee, None);
        assert_eq!(t1.status, crate::orch::TaskStatus::Running);
        let t2 = app.orch.task("t2").unwrap();
        assert_eq!(t2.assignee, None);
        assert_eq!(t2.status, crate::orch::TaskStatus::Queued);
    }

    #[test]
    fn detail_overlay_opens_scrolls_and_closes() {
        let _env = crate::persist::test_env("orchdetail");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch.add_task("x".into(), vec![], vec![], None).unwrap();
        app.open_orch_board();
        let k = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);

        app.handle_orch_key(k('o'));
        assert_eq!(app.orch_detail.as_deref(), Some("t1"));
        app.handle_orch_detail_key(k('j'));
        assert_eq!(app.orch_detail_scroll, 1);
        app.handle_orch_detail_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.orch_detail.is_none());
    }

    #[test]
    fn board_delete_removes_selected_queued_task() {
        let _env = crate::persist::test_env("orchdel");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch.add_task("a".into(), vec![], vec![], None).unwrap();
        app.orch.add_task("b".into(), vec![], vec![], None).unwrap();
        app.open_orch_board();
        let k = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);

        app.handle_orch_key(k('j')); // select t2
        app.handle_orch_key(k('D'));
        assert!(app.orch.task("t2").is_none());
        assert_eq!(app.orch_cursor, 0, "cursor clamped after delete");
    }

    #[test]
    fn manual_agent_launch_keeps_the_briefing_out_of_the_shell_line() {
        let mut s = crate::orch::OrchState::default();
        let mut t = s
            .add_task(
                "fix the auth's bug".into(),
                vec!["src/auth/**".into()],
                vec![],
                Some("cargo test auth".into()),
            )
            .unwrap();
        t.prompt = Some("Review the contract.\nInclude rollback risks.".into());
        t.notes
            .push("First investigation line.\nSecond investigation line.".into());
        let briefing = task_briefing(&t, TaskWorkerMode::Worktree);
        assert!(briefing.contains("Review the contract.\nInclude rollback risks."));
        assert!(briefing.contains(
            "Note from earlier work:\nFirst investigation line.\nSecond investigation line."
        ));
        assert!(briefing.contains("fix the auth's bug"));
        assert!(briefing.contains("luvus task done t1"));
        assert!(briefing.contains("LUVUS_BIN_PATH"));
        assert!(briefing.contains("cargo test auth"));
        assert!(briefing.contains("--context-used <0..1>"));
        assert!(briefing.contains("not 60% task progress"));
        assert!(!briefing.contains("--context <0..1>"));

        let TaskAgentLaunch::Manual { agent, briefing } =
            manual_agent_launch("claude", &t, TaskWorkerMode::Worktree).unwrap()
        else {
            panic!("manual launch must use the private runner")
        };
        let line = manual_agent_runner_line("zsh");
        assert!(!line.contains('\n'), "the shell receives one short line");
        assert!(line.contains("__task-worker"));
        assert!(line.contains("LUVUS_BIN_PATH"));
        assert!(line.len() < 1024, "runner line remains below TTY limits");
        assert!(!line.contains("Review the contract"));
        assert_eq!(agent, "claude");
        assert!(briefing.contains("Review the contract.\nInclude rollback risks."));
    }

    #[test]
    fn task_agent_launch_queues_text_and_enter_as_one_submit() {
        let _env = crate::persist::test_env("orch-agent-submit");
        let (app_tx, _app_rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, app_tx).unwrap();
        let pane = app.layout().focus;
        let (input_tx, input_rx) = std::sync::mpsc::channel();
        app.panes
            .get_mut(&pane)
            .unwrap()
            .replace_input_sender_for_test(input_tx);

        let line = "claude 'review the contract'";
        submit_agent_launch(app.panes.get(&pane).unwrap(), line).unwrap();
        match input_rx.recv().unwrap() {
            crate::terminal::pty::InputAction::Submit { paste, settle } => {
                assert!(
                    paste
                        .windows(line.len())
                        .any(|window| window == line.as_bytes()),
                    "the complete launch line is kept in the atomic submit"
                );
                assert!(!settle.is_zero(), "Enter is settled after the command text");
            }
            crate::terminal::pty::InputAction::Bytes(_) => {
                panic!("task launch must not split command text and Enter")
            }
        }
        assert!(input_rx.try_recv().is_err(), "only one action is queued");
    }

    #[cfg(unix)]
    #[test]
    fn long_prompted_task_start_queues_only_a_short_deferred_shell_command() {
        let _env = crate::persist::test_env("orch-prompted-start");
        let (app_tx, _app_rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, app_tx).unwrap();
        let workspace_id = app.ws().id.clone();
        let prompt = format!("ORCH-LONG-PROMPT\n{}", "x".repeat(8 * 1024));
        app.orch
            .add_task_with_prompt("Prompt delivery".into(), Some(prompt), vec![], vec![], None)
            .unwrap();

        let submitted = std::cell::RefCell::new(String::new());
        // Exercise the real deferred PTY while recording the production launch
        // line. The test process cannot re-enter `main` as `__task-worker`, so a
        // short echo is substituted only for this shell-execution assertion.
        let started = app
            .task_start_impl_with_submit(
                "t1",
                None,
                Some("echo".into()),
                TaskWorkerMode::Workspace,
                Some(workspace_id),
                None,
                |pane, line| {
                    submitted.replace(line.to_string());
                    pane.try_submit_text("echo ORCH-RUNNER-WAS-SUBMITTED")
                },
            )
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let text = app
                .panes
                .get(&started.pane)
                .unwrap()
                .engine
                .lock()
                .unwrap()
                .detection_text(200);
            let unwrapped = text.replace('\n', "");
            if unwrapped.contains("ORCH-RUNNER-WAS-SUBMITTED") {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the prompted task command was not submitted to its shell; terminal text:\n{text}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let submitted = submitted.into_inner();
        assert!(submitted.contains("__task-worker"));
        assert!(submitted.len() < 1024, "{submitted}");
        assert!(!submitted.contains("ORCH-LONG-PROMPT"));
        assert!(!submitted.contains(&"x".repeat(4096)));
        assert_eq!(
            app.orch.task("t1").unwrap().status,
            crate::orch::TaskStatus::Running
        );
        app.close_pane(started.pane);
    }

    #[test]
    fn task_start_rejects_restored_terminal_controls_before_spawning() {
        let _env = crate::persist::test_env("orch-prompt-control");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch
            .add_task("safe title".into(), vec![], vec![], None)
            .unwrap();
        // Simulate a ledger written by an older version before task text was
        // validated on mutation. Launch still fails closed at the PTY boundary.
        app.orch.tasks[0].prompt = Some("review this\rwhoami".into());
        let panes_before = app.panes.len();

        let error = app
            .task_start(
                "t1",
                None,
                Some("codex".into()),
                TaskWorkerMode::Workspace,
                None,
            )
            .unwrap_err();

        assert_eq!(error.0, "invalid_prompt");
        assert_eq!(app.panes.len(), panes_before);
        assert_eq!(
            app.orch.task("t1").unwrap().status,
            crate::orch::TaskStatus::Queued
        );
    }

    #[test]
    fn agent_task_commands_follow_each_cli_prompt_contract() {
        let expected = [
            ("aider", "aider --message"),
            ("amp", "amp --execute"),
            ("antigravity", "agy -p"),
            ("arc-studio", "arc-studio"),
            ("claude", "claude"),
            ("command-code", "command-code"),
            ("codex", "codex"),
            ("copilot", "copilot --interactive"),
            ("cursor", "cursor-agent"),
            ("devin", "devin --"),
            ("droid", "droid"),
            ("fx", "fx ask --prompt-permissions"),
            ("gemini", "gemini --prompt-interactive"),
            ("grok", "grok"),
            ("hermes", "hermes --oneshot"),
            ("kimi", "kimi --prompt"),
            ("kilo", "kilo --prompt"),
            ("kiro", "kiro-cli"),
            ("letta", "letta -p"),
            ("muse", "muse"),
            ("omp", "omp"),
            ("opencode", "opencode --prompt"),
            ("pi", "pi"),
            ("qwen", "qwen --prompt-interactive"),
        ];
        assert_eq!(expected.len(), crate::agent::registry::descriptors().len());
        for (agent, command) in expected {
            let descriptor = crate::agent::registry::find(agent).unwrap();
            let actual = std::iter::once(descriptor.launch_command)
                .chain(descriptor.task_prompt_args.iter().copied())
                .collect::<Vec<_>>()
                .join(" ");
            assert_eq!(actual, command, "{agent}");
        }
    }

    #[test]
    fn automation_commands_use_reviewed_headless_access_profiles() {
        use crate::automation::AutomationAccess;

        assert_eq!(
            agent_automation_command("codex", AutomationAccess::ReadOnly).unwrap(),
            "codex exec --sandbox read-only -c approval_policy=never"
        );
        assert_eq!(
            agent_automation_command("fx", AutomationAccess::Workspace).unwrap(),
            "fx ask --auto"
        );
        assert_eq!(
            agent_automation_command("kilo", AutomationAccess::FullAccess).unwrap(),
            "kilo run --auto"
        );
        assert!(agent_automation_command("kilo", AutomationAccess::ReadOnly).is_err());
        assert!(agent_automation_command("kilo", AutomationAccess::Workspace).is_err());
        assert_eq!(
            agent_automation_command("opencode2", AutomationAccess::FullAccess).unwrap(),
            "opencode run --auto"
        );
        assert!(agent_automation_command("opencode2", AutomationAccess::ReadOnly).is_err());
        assert!(agent_automation_command("opencode2", AutomationAccess::Workspace).is_err());
        assert_eq!(
            agent_automation_command("devin", AutomationAccess::ReadOnly).unwrap(),
            "devin --respect-workspace-trust false --permission-mode auto -p"
        );
        assert_eq!(
            agent_automation_command("devin", AutomationAccess::FullAccess).unwrap(),
            "devin --respect-workspace-trust false --permission-mode dangerous -p"
        );
        assert!(agent_automation_command("devin", AutomationAccess::Workspace).is_err());
        assert!(agent_automation_command("aider", AutomationAccess::Workspace).is_err());
        assert!(agent_automation_command("antigravity", AutomationAccess::Workspace).is_err());

        let mut state = crate::orch::OrchState::default();
        let task = state
            .add_task("scheduled review".into(), Vec::new(), Vec::new(), None)
            .unwrap();
        state
            .set_prompt(&task.id, Some("review safely".into()))
            .unwrap();
        state
            .attach_automation(
                &task.id,
                "review safely".into(),
                crate::orch::AutomationProvenance {
                    automation_id: "automation_1".into(),
                    run_id: "run_1".into(),
                    scheduled_at: 10,
                },
            )
            .unwrap();
        let task = state.task(&task.id).unwrap();
        let launch =
            automation_agent_launch_line("codex", task, AutomationAccess::Workspace).unwrap();
        let line = launch.line("pwsh");
        assert!(line.contains("__automation-worker t1 automation_1 run_1"));
        assert!(!line.contains("LUVUS_BIN_PATH"));
        assert!(!line.contains("review safely"));
        assert!(!line.contains("luvus task done"));
        assert!(!line.contains("codex exec"));
    }

    fn worker_launch(executable: &str) -> AutomationWorkerLaunch {
        AutomationWorkerLaunch {
            executable: executable.into(),
            task_id: "t1".into(),
            automation_id: "automation_1".into(),
            run_id: "run_1".into(),
        }
    }

    #[test]
    fn worker_shell_classifies_configured_windows_shells() {
        for shell in [
            "pwsh",
            "pwsh.exe",
            "PWSH.EXE",
            "powershell",
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
            r"C:\Program Files\PowerShell\7\pwsh.exe",
        ] {
            assert_eq!(
                ShellSyntax::classify(shell),
                ShellSyntax::PowerShell,
                "{shell}"
            );
        }
        for shell in ["cmd", "cmd.exe", r"C:\Windows\System32\cmd.exe"] {
            assert_eq!(ShellSyntax::classify(shell), ShellSyntax::Cmd, "{shell}");
        }
        for shell in ["bash", "/bin/zsh", "fish", "nushell", ""] {
            assert_eq!(ShellSyntax::classify(shell), ShellSyntax::Posix, "{shell}");
        }
        if !cfg!(windows) {
            assert_eq!(ShellSyntax::of("pwsh"), ShellSyntax::Posix);
        }
    }

    #[test]
    fn worker_shell_recognises_nushell_on_every_platform() {
        for shell in [
            "nu",
            "/run/current-system/sw/bin/nu",
            "/nix/store/abc-nushell-0.108.0/bin/nu",
            r"C:\Program Files\nu\bin\nu.exe",
        ] {
            assert_eq!(
                ShellSyntax::classify(shell),
                ShellSyntax::Nushell,
                "{shell}"
            );
            assert_eq!(ShellSyntax::of(shell), ShellSyntax::Nushell, "{shell}");
        }
    }

    #[test]
    fn nushell_quotes_with_raw_strings_that_cannot_close_early() {
        assert_eq!(
            ShellSyntax::Nushell.quote("/opt/my luvus"),
            "r#'/opt/my luvus'#"
        );
        assert_eq!(ShellSyntax::Nushell.quote("it's $x"), "r#'it's $x'#");
        assert_eq!(ShellSyntax::Nushell.quote("a'#b'##c"), "r###'a'#b'##c'###");
        assert_eq!(ShellSyntax::Nushell.quote(""), "r#''#");
    }

    #[test]
    fn automation_worker_line_for_nushell_uses_run_external() {
        let launch = worker_launch("/opt/my luvus/it's/luvus");
        assert_eq!(
            launch.line_for(ShellSyntax::Nushell, true),
            "with-env { LUVUS_TASK_ID: t1 } { run-external r#'/opt/my luvus/it's/luvus'# __automation-worker t1 automation_1 run_1 }"
        );
        let mut odd = worker_launch("/bin/luvus");
        odd.task_id = "t 1".into();
        assert_eq!(
            odd.line_for(ShellSyntax::Nushell, true),
            "with-env { LUVUS_TASK_ID: r#'t 1'# } { run-external r#'/bin/luvus'# __automation-worker r#'t 1'# automation_1 run_1 }"
        );
    }

    #[test]
    fn automation_worker_line_uses_the_powershell_call_operator() {
        let launch = worker_launch(r"C:\Program Files\Luvus\luvus.exe");
        assert_eq!(
            launch.line_for(ShellSyntax::PowerShell, false),
            r"& 'C:\Program Files\Luvus\luvus.exe' __automation-worker t1 automation_1 run_1"
        );
        // A single-quoted PowerShell string expands nothing, and doubling is
        // its only escape, so `$`, backticks, and quotes stay literal.
        let launch = worker_launch(r"C:\Users\O'Neil $x `y\luvus.exe");
        assert_eq!(
            launch.line_for(ShellSyntax::PowerShell, false),
            r"& 'C:\Users\O''Neil $x `y\luvus.exe' __automation-worker t1 automation_1 run_1"
        );
        let mut odd = worker_launch(r"C:\luvus.exe");
        odd.run_id = "run 1;rm".into();
        odd.automation_id = "it\u{2019}s".into();
        assert_eq!(
            odd.line_for(ShellSyntax::PowerShell, false),
            "& 'C:\\luvus.exe' __automation-worker t1 'it\u{2019}\u{2019}s' 'run 1;rm'"
        );
    }

    #[test]
    fn automation_worker_line_for_cmd_quotes_without_call_operator() {
        let launch = worker_launch(r"C:\Program Files\Luvus\luvus.exe");
        assert_eq!(
            launch.line_for(ShellSyntax::Cmd, false),
            r#""C:\Program Files\Luvus\luvus.exe" __automation-worker t1 automation_1 run_1"#
        );
        let mut odd = worker_launch(r"C:\luvus.exe");
        odd.run_id = "run 1&x".into();
        assert_eq!(
            odd.line_for(ShellSyntax::Cmd, false),
            r#""C:\luvus.exe" __automation-worker t1 automation_1 "run 1&x""#
        );
    }

    #[test]
    fn automation_worker_line_for_posix_shells_single_quotes() {
        let launch = worker_launch("/opt/my luvus/it's/luvus");
        assert_eq!(
            launch.line_for(ShellSyntax::Posix, true),
            r"LUVUS_TASK_ID=t1 '/opt/my luvus/it'\''s/luvus' __automation-worker t1 automation_1 run_1"
        );
        // Git Bash on Windows keeps the prefix-free form used before.
        assert_eq!(
            worker_launch(r"C:\Program Files\Luvus\luvus.exe").line_for(ShellSyntax::Posix, false),
            r"'C:'\\'Program Files'\\'Luvus'\\'luvus.exe' __automation-worker t1 automation_1 run_1"
        );
        let mut odd = worker_launch("/bin/luvus");
        odd.task_id = "t 1".into();
        assert_eq!(
            odd.line_for(ShellSyntax::Posix, true),
            "LUVUS_TASK_ID='t 1' '/bin/luvus' __automation-worker 't 1' automation_1 run_1"
        );
    }

    #[test]
    fn manual_runner_line_matches_the_shell_family() {
        if cfg!(windows) {
            assert_eq!(
                manual_agent_runner_line("pwsh"),
                "& \"$env:LUVUS_BIN_PATH\" __task-worker"
            );
            assert_eq!(
                manual_agent_runner_line("powershell.exe"),
                "& \"$env:LUVUS_BIN_PATH\" __task-worker"
            );
            assert_eq!(
                manual_agent_runner_line("cmd.exe"),
                "\"%LUVUS_BIN_PATH%\" __task-worker"
            );
        }
        assert_eq!(
            manual_agent_runner_line("bash"),
            "\"$LUVUS_BIN_PATH\" __task-worker"
        );
        assert_eq!(
            manual_agent_runner_line("/run/current-system/sw/bin/nu"),
            "run-external $env.LUVUS_BIN_PATH __task-worker"
        );
    }

    #[test]
    fn start_picker_agents_follow_the_builtin_registry() {
        let choices = agent_choices();
        let agents = &choices[..choices.len() - 1];
        assert_eq!(
            agents.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            crate::agent::registry::local_task_descriptors()
                .map(|descriptor| descriptor.id)
                .collect::<Vec<_>>()
        );
        assert!(agents.iter().all(|(_, command)| command.is_some()));
        assert_eq!(choices.last(), Some(&("shell", None)));
        assert!(choices.contains(&("cursor", Some("cursor"))));
        assert!(choices.contains(&("kiro", Some("kiro"))));
        assert_eq!(
            task_agent_choices(),
            crate::agent::registry::local_task_descriptors()
                .map(|descriptor| descriptor.id)
                .collect::<Vec<_>>()
        );
        assert!(!task_agent_choices().contains(&"arc-studio"));
    }

    #[test]
    fn gate_command_runner_reports_exit_and_output() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        assert_eq!(run_gate_command(dir, "exit 0", &cancelled).0, Some(0));
        assert_eq!(run_gate_command(dir, "exit 7", &cancelled).0, Some(7));
        let (code, out) = run_gate_command(dir, "echo hello", &cancelled);
        assert_eq!(code, Some(0));
        assert!(out.contains("hello"));
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
    #[test]
    fn gate_command_runner_terminates_a_detached_session() {
        let executable =
            ShellSyntax::Posix.quote(&std::env::current_exe().unwrap().to_string_lossy());
        let command = format!(
            "LUVUS_GATE_DETACH_HELPER=1 {executable} --exact app::board::tests::gate_detached_child_helper & sleep 0.05; exit 0"
        );
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let started = std::time::Instant::now();
        for _ in 0..3 {
            let (code, out) = run_gate_command(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
                &command,
                &cancelled,
            );
            assert_eq!(code, Some(0));
            assert!(out.contains("detached-helper-ready"));
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "an escaped descendant kept the gate output pipe open"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
    #[test]
    fn gate_detached_child_helper() {
        use std::io::Write;

        if std::env::var_os("LUVUS_GATE_DETACH_HELPER").is_none() {
            return;
        }
        assert!(unsafe { libc::setsid() } >= 0);
        writeln!(std::io::stdout(), "detached-helper-ready").unwrap();
        std::io::stdout().flush().unwrap();
        std::thread::sleep(std::time::Duration::from_secs(30));
    }

    #[test]
    fn gate_command_cancellation_terminates_the_process_tree() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        let command = if cfg!(windows) {
            "ping -n 31 127.0.0.1 >NUL"
        } else {
            "sleep 30"
        };
        let started = std::time::Instant::now();
        let (code, out) = run_gate_command(dir, command, &cancelled);
        assert_eq!(code, None);
        assert!(out.contains("gate cancelled"));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "cancellation must not wait for the gate command"
        );
    }

    #[test]
    fn no_gate_completes_immediately() {
        let _env = crate::persist::test_env("gate0");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch.add_task("x".into(), vec![], vec![], None).unwrap();
        assert_eq!(app.complete_task("t1"), Ok(false));
        assert_eq!(
            app.orch.task("t1").unwrap().status,
            crate::orch::TaskStatus::Done
        );
    }

    #[test]
    fn gate_pass_marks_done_and_gate_fail_holds_at_review() {
        let _env = crate::persist::test_env("gate1");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let focus = app.layout().focus;

        // A gated task: `done` launches the gate async and holds at Running.
        app.orch
            .add_task("x".into(), vec![], vec![], Some("true".into()))
            .unwrap();
        app.orch.claim("t1", focus.0).unwrap();
        assert_eq!(app.complete_task("t1"), Ok(true));
        let passing_run = app.task_gates_inflight["t1"].run;
        assert_eq!(
            app.complete_task("t1"),
            Err((
                "gate_running".into(),
                "quality gate is already running for t1".into()
            ))
        );
        assert_eq!(
            app.orch.task("t1").unwrap().status,
            crate::orch::TaskStatus::Running
        );
        // A passing gate finalizes it to Done.
        app.task_gate_finished("t1", passing_run, Some(0), String::new());
        assert!(!app.task_gates_inflight.contains_key("t1"));
        assert_eq!(
            app.orch.task("t1").unwrap().status,
            crate::orch::TaskStatus::Done
        );

        // A failing gate holds the task at Review and records the output.
        app.orch
            .add_task("y".into(), vec![], vec![], Some("false".into()))
            .unwrap();
        assert_eq!(app.complete_task("t2"), Ok(true));
        let failing_run = app.task_gates_inflight["t2"].run;
        app.task_gate_finished("t2", failing_run, Some(1), "boom\n".into());
        let t2 = app.orch.task("t2").unwrap();
        assert_eq!(t2.status, crate::orch::TaskStatus::Review);
        assert!(t2.outputs.iter().any(|o| o.contains("gate failed")));
    }

    #[test]
    fn stale_gate_result_cannot_finish_a_retried_attempt() {
        let _env = crate::persist::test_env("gate-retry-fence");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch
            .add_task("retry".into(), vec![], vec![], Some("true".into()))
            .unwrap();

        assert_eq!(app.complete_task("t1"), Ok(true));
        let first_run = app.task_gates_inflight["t1"].run;
        app.orch
            .set_status("t1", crate::orch::TaskStatus::Review)
            .unwrap();
        let retry = app.retry_task("t1").unwrap();
        assert!(matches!(retry, TaskRetryResult::Task(_)));
        assert!(app.task_gates_inflight["t1"]
            .cancelled
            .load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(
            app.complete_task("t1"),
            Err((
                "gate_running".into(),
                "quality gate is stopping for t1".into()
            ))
        );

        app.task_gate_finished("t1", first_run, None, "gate cancelled".into());
        assert_eq!(
            app.orch.task("t1").unwrap().status,
            crate::orch::TaskStatus::Queued
        );

        assert_eq!(app.complete_task("t1"), Ok(true));
        let second_run = app.task_gates_inflight["t1"].run;
        assert_ne!(second_run, first_run);
        app.task_gate_finished("t1", first_run, Some(0), String::new());
        assert_eq!(
            app.task_gates_inflight.get("t1").map(|active| active.run),
            Some(second_run)
        );
        assert_eq!(
            app.orch.task("t1").unwrap().status,
            crate::orch::TaskStatus::Running
        );
        app.task_gate_finished("t1", second_run, Some(0), String::new());
        assert_eq!(
            app.orch.task("t1").unwrap().status,
            crate::orch::TaskStatus::Done
        );
    }

    /// Issue #429, cause 2: a second `task done` while the first gate is still
    /// running must not start another gate for the same task.
    #[test]
    fn a_second_done_while_a_gate_runs_is_refused() {
        let _env = crate::persist::test_env("gate-429-second-done");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch
            .add_task("gate race".into(), vec![], vec![], Some("true".into()))
            .unwrap();

        assert_eq!(app.complete_task("t1"), Ok(true));
        let first_run = app.task_gates_inflight["t1"].run;
        assert_eq!(
            app.complete_task("t1"),
            Err((
                "gate_running".into(),
                "quality gate is already running for t1".into()
            ))
        );
        assert_eq!(
            app.task_gates_inflight["t1"].run, first_run,
            "the refused call must not replace the running gate"
        );

        app.task_gate_finished("t1", first_run, Some(0), String::new());
        assert_eq!(
            app.orch.task("t1").unwrap().status,
            crate::orch::TaskStatus::Done
        );
        assert!(app.task_gates_inflight.is_empty());
    }

    /// Issue #429, cause 1: a gate result that lands after its task merged must
    /// leave the task merged. A failing result used to reopen it for review,
    /// and a passing one must not re-complete it either. Neither may add a
    /// "gate failed" note to a task that was integrated.
    #[test]
    fn a_gate_result_after_merge_leaves_the_task_merged() {
        for (code, outcome) in [(Some(1), "failing"), (Some(0), "passing")] {
            let _env = crate::persist::test_env("gate-429-after-merge");
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut app = App::new(80, 24, tx).unwrap();
            app.orch
                .add_task("gate race".into(), vec![], vec![], Some("true".into()))
                .unwrap();
            assert_eq!(app.complete_task("t1"), Ok(true));
            let run = app.task_gates_inflight["t1"].run;
            let outputs_before = app.orch.task("t1").unwrap().outputs.len();

            // The task is integrated while this gate is still in flight.
            app.orch
                .set_status("t1", crate::orch::TaskStatus::Merged)
                .unwrap();
            app.task_gate_finished("t1", run, code, "late gate output".into());

            let task = app.orch.task("t1").unwrap();
            assert_eq!(
                task.status,
                crate::orch::TaskStatus::Merged,
                "a late {outcome} gate changed a merged task"
            );
            assert_eq!(
                task.outputs.len(),
                outputs_before,
                "a late {outcome} gate annotated a merged task"
            );
            assert!(
                app.task_gates_inflight.is_empty(),
                "the finished gate must not stay registered"
            );
        }
    }

    #[test]
    fn releasing_a_task_invalidates_its_running_gate() {
        let _env = crate::persist::test_env("gate-release-fence");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch
            .add_task("release".into(), vec![], vec![], Some("true".into()))
            .unwrap();

        assert_eq!(app.complete_task("t1"), Ok(true));
        let released_run = app.task_gates_inflight["t1"].run;
        app.release_task_to_queue("t1").unwrap();
        assert!(app.task_gates_inflight["t1"]
            .cancelled
            .load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(
            app.complete_task("t1"),
            Err((
                "gate_running".into(),
                "quality gate is stopping for t1".into()
            ))
        );
        app.task_gate_finished("t1", released_run, None, "gate cancelled".into());
        assert_eq!(
            app.orch.task("t1").unwrap().status,
            crate::orch::TaskStatus::Queued
        );

        assert_eq!(app.complete_task("t1"), Ok(true));
        let current_run = app.task_gates_inflight["t1"].run;
        app.task_gate_finished("t1", released_run, Some(0), String::new());
        assert_eq!(
            app.task_gates_inflight.get("t1").map(|active| active.run),
            Some(current_run)
        );
        app.task_gate_finished("t1", current_run, Some(0), String::new());
        assert_eq!(
            app.orch.task("t1").unwrap().status,
            crate::orch::TaskStatus::Done
        );
    }

    #[test]
    fn deleting_a_blocked_task_cancels_its_running_gate() {
        let _env = crate::persist::test_env("gate-delete-fence");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch
            .add_task("delete".into(), vec![], vec![], Some("true".into()))
            .unwrap();

        assert_eq!(app.complete_task("t1"), Ok(true));
        let run = app.task_gates_inflight["t1"].run;
        app.orch
            .set_status("t1", crate::orch::TaskStatus::Blocked)
            .unwrap();

        app.orch_cursor = 0;
        app.orch_action_delete();

        assert!(app.orch.task("t1").is_none());
        assert!(app.task_gates_inflight["t1"]
            .cancelled
            .load(std::sync::atomic::Ordering::Acquire));
        app.task_gate_finished("t1", run, None, "gate cancelled".into());
        assert!(!app.task_gates_inflight.contains_key("t1"));
        assert!(app.orch.task("t1").is_none());
    }

    #[test]
    fn matching_gate_result_settles_a_temporarily_blocked_task() {
        let _env = crate::persist::test_env("gate-blocked-result");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch
            .add_task("blocked".into(), vec![], vec![], Some("false".into()))
            .unwrap();

        assert_eq!(app.complete_task("t1"), Ok(true));
        let run = app.task_gates_inflight["t1"].run;
        app.orch
            .set_status("t1", crate::orch::TaskStatus::Blocked)
            .unwrap();
        app.task_gate_finished("t1", run, Some(7), "failed while blocked".into());

        let task = app.orch.task("t1").unwrap();
        assert_eq!(task.status, crate::orch::TaskStatus::Review);
        assert!(task
            .outputs
            .iter()
            .any(|line| line.contains("failed while blocked")));
    }

    #[test]
    fn board_cursor_navigates_and_acts_on_the_selected_task() {
        let _env = crate::persist::test_env("boardui");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch.add_task("a".into(), vec![], vec![], None).unwrap(); // t1
        app.orch.add_task("b".into(), vec![], vec![], None).unwrap(); // t2
        app.open_orch_board();
        let k = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);

        // j/k move the selection cursor.
        assert_eq!(app.orch_cursor, 0);
        app.handle_orch_key(k('j'));
        assert_eq!(app.orch_cursor, 1);
        app.handle_orch_key(k('k'));
        assert_eq!(app.orch_cursor, 0);

        // `d` completes the selected (no-gate) task straight from the UI.
        app.handle_orch_key(k('d'));
        assert_eq!(
            app.orch.task("t1").unwrap().status,
            crate::orch::TaskStatus::Done
        );

        // Select t2, claim it, then `x` releases it — all without the CLI.
        app.handle_orch_key(k('j'));
        app.orch.claim("t2", 1).unwrap();
        app.handle_orch_key(k('x'));
        assert_eq!(app.orch.task("t2").unwrap().assignee, None);
    }

    #[test]
    fn new_task_form_creates_a_task_from_the_ui() {
        let _env = crate::persist::test_env("orchform");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.open_orch_board();
        let k = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);

        // `a` on the board opens the form.
        app.handle_orch_key(k('a'));
        assert!(app.orch_form.is_some());

        // Task is selected first with Title focused; Down advances to Paths.
        for c in "auth".chars() {
            app.handle_orch_form_key(k(c));
        }
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        for c in "src/auth/**".chars() {
            app.handle_orch_form_key(k(c));
        }
        for _ in 0..4 {
            app.handle_orch_form_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        assert_eq!(
            app.orch_form.as_ref().unwrap().field,
            crate::app::OrchFormField::Prompt
        );
        for c in "Implement token validation".chars() {
            app.handle_orch_form_key(k(c));
        }
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        for c in "Cover rollback behavior".chars() {
            app.handle_orch_form_key(k(c));
        }
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert!(
            app.orch_form.is_none(),
            "form closes after a successful submit"
        );
        let t = app.orch.task("t1").expect("task was created from the UI");
        assert_eq!(t.title, "auth");
        assert_eq!(t.paths, vec!["src/auth/**".to_string()]);
        assert_eq!(
            t.prompt.as_deref(),
            Some("Implement token validation\nCover rollback behavior")
        );
    }

    #[test]
    fn immediate_task_form_honors_its_selected_run_mode() {
        let _env = crate::persist::test_env("orchform-now-mode");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch_flow_mode = TaskWorkerMode::Worktree;
        app.orch_form = Some(crate::app::OrchForm {
            kind: crate::app::OrchFormKind::Task,
            title: "shared review".into(),
            prompt: "Review the active workspace.".into(),
            agent: task_agent_choices()[0].into(),
            mode: TaskWorkerMode::Workspace,
            start: crate::app::OrchFormStart::Now,
            ..crate::app::OrchForm::default()
        });

        app.submit_orch_form();

        assert!(app.orch_form.is_none(), "successful submission closes");
        let task = app.orch.task("t1").expect("form created a task");
        assert_eq!(task.worker_mode, Some(TaskWorkerMode::Workspace));
        assert!(
            task.workspace_worker.is_some(),
            "the form mode, not the board default, controls the launch"
        );
    }

    #[test]
    fn new_task_form_requires_a_title() {
        let _env = crate::persist::test_env("orchform2");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.open_orch_form();
        // Submitting an empty title keeps the form open with an error.
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.orch_form.as_ref().is_some_and(|f| f.error.is_some()));
        assert!(app.orch.tasks.is_empty());
    }

    #[test]
    fn creation_form_separates_task_and_automation_fields() {
        let _env = crate::persist::test_env("orch-form-kinds");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.open_orch_board();
        app.orch_flow_mode = TaskWorkerMode::Workspace;

        app.open_orch_form();
        let form = app.orch_form.as_ref().unwrap();
        assert_eq!(form.kind, crate::app::OrchFormKind::Task);
        assert!(form.fields().contains(&crate::app::OrchFormField::Deps));
        assert!(!form.fields().contains(&crate::app::OrchFormField::Schedule));

        app.orch_activate_hit(crate::app::OrchHit::FormKind(
            crate::app::OrchFormKind::Automation,
        ));
        let form = app.orch_form.as_ref().unwrap();
        assert_eq!(form.kind, crate::app::OrchFormKind::Automation);
        assert_eq!(form.start, crate::app::OrchFormStart::Once);
        assert!(jiff::tz::db().get(&form.timezone).is_ok());
        assert_eq!(
            form.agent,
            automation_agent_choices_for(crate::automation::AutomationAccess::Workspace)[0]
        );
        assert_eq!(form.mode, TaskWorkerMode::Workspace);
        assert!(crate::automation::parse_local_instant(&form.schedule, &form.timezone).is_ok());
        assert_eq!(form.field, crate::app::OrchFormField::Title);
        assert!(!form.fields().contains(&crate::app::OrchFormField::Deps));
        assert!(form.fields().contains(&crate::app::OrchFormField::RunIn));
        assert!(form.fields().contains(&crate::app::OrchFormField::Access));
        assert_eq!(form.access, crate::automation::AutomationAccess::Workspace);
        assert!(form.fields().contains(&crate::app::OrchFormField::Schedule));

        app.orch_form = None;
        app.orch_view = crate::app::OrchView::Automations;
        app.open_orch_form();
        assert_eq!(
            app.orch_form.as_ref().unwrap().kind,
            crate::app::OrchFormKind::Automation
        );
    }

    #[test]
    fn automation_form_selects_a_live_agent_and_preserves_both_drafts() {
        let _env = crate::persist::test_env("orch-form-active-agent");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = *app.panes.keys().next().unwrap();
        app.status.get_mut(&pane).unwrap().agent = "codex".into();
        app.orch_view = crate::app::OrchView::Automations;
        app.open_orch_form();

        let form = app.orch_form.as_ref().unwrap();
        assert_eq!(form.active_agents.len(), 1);
        assert_eq!(form.active_agents[0].pane, pane);
        assert_eq!(form.active_agents[0].agent, "codex");
        assert_eq!(form.active_agents[0].terminal_id.len(), 32);

        {
            let form = app.orch_form.as_mut().unwrap();
            form.title = "existing title".into();
            form.prompt = "continue here".into();
            form.field = crate::app::OrchFormField::Target;
        }
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        let form = app.orch_form.as_ref().unwrap();
        assert_eq!(
            form.automation_target,
            crate::app::OrchAutomationTarget::ActiveAgent
        );
        assert!(form
            .fields()
            .contains(&crate::app::OrchFormField::ActiveAgent));
        assert!(!form.fields().contains(&crate::app::OrchFormField::RunIn));
        assert!(!form.fields().contains(&crate::app::OrchFormField::Access));

        app.handle_orch_form_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        app.orch_form.as_mut().unwrap().title = "task title".into();
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let form = app.orch_form.as_ref().unwrap();
        assert_eq!(form.title, "existing title");
        assert_eq!(form.prompt, "continue here");
        assert_eq!(
            form.automation_target,
            crate::app::OrchAutomationTarget::ActiveAgent
        );
    }

    #[test]
    fn creation_form_uses_tab_for_type_and_arrows_for_fields() {
        let _env = crate::persist::test_env("orch-form-navigation");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.open_orch_form();

        assert_eq!(
            app.orch_form.as_ref().unwrap().field,
            crate::app::OrchFormField::Title
        );
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            app.orch_form.as_ref().unwrap().field,
            crate::app::OrchFormField::Paths
        );
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            app.orch_form.as_ref().unwrap().field,
            crate::app::OrchFormField::Deps
        );
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(
            app.orch_form.as_ref().unwrap().field,
            crate::app::OrchFormField::Paths
        );

        app.handle_orch_form_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let form = app.orch_form.as_ref().unwrap();
        assert_eq!(form.kind, crate::app::OrchFormKind::Automation);
        assert_eq!(form.field, crate::app::OrchFormField::Title);

        app.orch_form.as_mut().unwrap().field = crate::app::OrchFormField::Schedule;
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let form = app.orch_form.as_ref().unwrap();
        assert_eq!(form.kind, crate::app::OrchFormKind::Task);
        assert_eq!(form.field, crate::app::OrchFormField::Paths);

        app.orch_form.as_mut().unwrap().field = crate::app::OrchFormField::Start;
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(
            app.orch_form.as_ref().unwrap().start,
            crate::app::OrchFormStart::Now
        );

        {
            let form = app.orch_form.as_mut().unwrap();
            form.set_kind(crate::app::OrchFormKind::Automation);
            form.field = crate::app::OrchFormField::Start;
        }
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(
            app.orch_form.as_ref().unwrap().start,
            crate::app::OrchFormStart::Hourly
        );
        assert_eq!(app.orch_form.as_ref().unwrap().schedule, "00");
        app.orch_form.as_mut().unwrap().field = crate::app::OrchFormField::Schedule;
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Char('0'), KeyModifiers::NONE));
        assert_eq!(app.orch_form.as_ref().unwrap().schedule, "30");
        app.orch_form.as_mut().unwrap().field = crate::app::OrchFormField::Start;
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(
            app.orch_form.as_ref().unwrap().start,
            crate::app::OrchFormStart::Once
        );
        assert!(app.orch_form.as_ref().unwrap().schedule.contains(' '));

        app.orch_form.as_mut().unwrap().field = crate::app::OrchFormField::Agent;
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(
            app.orch_form.as_ref().unwrap().agent,
            task_agent_choices()[1]
        );
        app.orch_form.as_mut().unwrap().field = crate::app::OrchFormField::RunIn;
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(
            app.orch_form.as_ref().unwrap().mode,
            TaskWorkerMode::Workspace
        );

        {
            let form = app.orch_form.as_mut().unwrap();
            form.agent = "fx".into();
            form.field = crate::app::OrchFormField::Access;
        }
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        let form = app.orch_form.as_ref().unwrap();
        assert_eq!(form.access, crate::automation::AutomationAccess::ReadOnly);
        assert_eq!(form.agent, "fx");
        assert!(!automation_agent_supports(&form.agent, form.access));

        app.orch_activate_hit(crate::app::OrchHit::FormField(
            crate::app::OrchFormField::Access,
        ));
        assert_eq!(
            app.orch_form.as_ref().unwrap().access,
            crate::automation::AutomationAccess::Workspace
        );
    }

    #[test]
    fn automation_agent_picker_keeps_all_launch_capable_agents_visible() {
        use crate::automation::AutomationAccess;

        assert_eq!(automation_agent_choices().len(), 19);
        assert!(automation_agent_choices().contains(&"kilo"));
        assert!(automation_agent_choices().contains(&"devin"));
        assert!(automation_agent_choices().contains(&"pi"));
        assert!(!automation_agent_choices().contains(&"antigravity"));
        assert!(!automation_agent_choices().contains(&"amp"));

        let mut form = crate::app::OrchForm::for_kind(crate::app::OrchFormKind::Automation);
        form.access = AutomationAccess::ReadOnly;
        form.agent = "opencode".into();
        form.field = crate::app::OrchFormField::Agent;
        form.cycle_choice(false);

        assert_eq!(form.agent, "copilot");
        assert_eq!(form.access, AutomationAccess::ReadOnly);
        assert!(automation_agent_supports(&form.agent, form.access));
        assert!(automation_agent_supports(
            "opencode2",
            AutomationAccess::FullAccess
        ));
    }

    #[test]
    fn automation_form_rejects_an_incompatible_visible_agent() {
        let _env = crate::persist::test_env("orch-automation-access-mismatch");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        app.open_orch_board();
        app.orch_form = Some(crate::app::OrchForm {
            kind: crate::app::OrchFormKind::Automation,
            title: "OpenCode review".into(),
            prompt: "Review the workspace.".into(),
            agent: "opencode".into(),
            access: crate::automation::AutomationAccess::ReadOnly,
            start: crate::app::OrchFormStart::Daily,
            schedule: "08:00".into(),
            timezone: "Asia/Makassar".into(),
            mode: TaskWorkerMode::Workspace,
            ..crate::app::OrchForm::default()
        });

        app.submit_orch_form();

        let form = app
            .orch_form
            .as_ref()
            .expect("an invalid access choice keeps the form open");
        assert!(form
            .error
            .as_deref()
            .is_some_and(|error| error.contains("does not support read only")));
        assert!(app.automation.automations.is_empty());
        assert!(app.orch.tasks.is_empty());
    }

    #[test]
    fn task_and_automation_prompt_shift_enter_insert_a_newline_without_submitting() {
        let _env = crate::persist::test_env("orch-form-multiline-prompt");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch_form = Some(crate::app::OrchForm {
            kind: crate::app::OrchFormKind::Task,
            field: crate::app::OrchFormField::Prompt,
            prompt: "Review the changes".into(),
            ..crate::app::OrchForm::default()
        });

        app.handle_orch_form_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        for value in "and report risks".chars() {
            app.handle_orch_form_key(KeyEvent::new(KeyCode::Char(value), KeyModifiers::NONE));
        }

        let form = app
            .orch_form
            .as_ref()
            .expect("Shift+Enter keeps the task form open");
        assert_eq!(form.prompt, "Review the changes\nand report risks");
        assert!(app.automation.automations.is_empty());
        assert!(app.orch.tasks.is_empty());

        app.handle_orch_form_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(
            app.orch_form.as_ref().unwrap().prompt,
            "Review the changes\nand report risks\n",
            "Alt+Enter is the ESC-CR fallback used when a terminal cannot report Shift+Enter"
        );

        app.orch_form.as_mut().unwrap().kind = crate::app::OrchFormKind::Automation;
        app.handle_orch_form_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert!(app.orch_form.as_ref().unwrap().prompt.ends_with("\n\n"));
    }

    #[test]
    fn creation_form_preserves_independent_task_and_automation_drafts() {
        let mut form = crate::app::OrchForm::for_kind(crate::app::OrchFormKind::Automation);
        form.title = "scheduled review".into();
        form.prompt = "Review the release.".into();
        form.agent = "codex".into();
        form.mode = TaskWorkerMode::Workspace;
        form.access = crate::automation::AutomationAccess::ReadOnly;
        form.start = crate::app::OrchFormStart::Daily;
        form.schedule = "08:30".into();
        form.schedule_prefilled = false;
        form.timezone = "Asia/Makassar".into();
        form.paths = "src/**".into();
        form.gate = "cargo test".into();
        form.field = crate::app::OrchFormField::Agent;

        form.set_kind(crate::app::OrchFormKind::Task);
        form.title = "manual fix".into();
        form.paths = "tests/**".into();
        form.deps = "t1".into();
        form.start = crate::app::OrchFormStart::Now;
        form.agent = "claude".into();
        form.prompt = "Fix the regression.".into();
        form.field = crate::app::OrchFormField::Prompt;

        form.set_kind(crate::app::OrchFormKind::Automation);
        assert_eq!(form.title, "scheduled review");
        assert_eq!(form.prompt, "Review the release.");
        assert_eq!(form.agent, "codex");
        assert_eq!(form.mode, TaskWorkerMode::Workspace);
        assert_eq!(form.access, crate::automation::AutomationAccess::ReadOnly);
        assert_eq!(form.start, crate::app::OrchFormStart::Daily);
        assert_eq!(form.schedule, "08:30");
        assert!(!form.schedule_prefilled);
        assert_eq!(form.timezone, "Asia/Makassar");
        assert_eq!(form.paths, "src/**");
        assert_eq!(form.gate, "cargo test");
        assert_eq!(form.field, crate::app::OrchFormField::Agent);

        form.set_kind(crate::app::OrchFormKind::Task);
        assert_eq!(form.title, "manual fix");
        assert_eq!(form.paths, "tests/**");
        assert_eq!(form.deps, "t1");
        assert_eq!(form.start, crate::app::OrchFormStart::Now);
        assert_eq!(form.agent, "claude");
        assert_eq!(form.prompt, "Fix the regression.");
        assert_eq!(form.field, crate::app::OrchFormField::Prompt);
    }

    #[test]
    fn new_task_form_can_arm_a_timezone_safe_automation() {
        let _env = crate::persist::test_env("orch-automation-form");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        app.open_orch_board();
        app.orch_form = Some(crate::app::OrchForm {
            kind: crate::app::OrchFormKind::Automation,
            title: "Morning review".into(),
            prompt: "Review the workspace and report risks.".into(),
            agent: "CODEX".into(),
            start: crate::app::OrchFormStart::Daily,
            schedule: "08:00".into(),
            timezone: "Asia/Makassar".into(),
            mode: TaskWorkerMode::Workspace,
            ..crate::app::OrchForm::default()
        });

        app.handle_orch_form_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert!(app.orch_form.is_none());
        assert_eq!(app.orch_view, crate::app::OrchView::Automations);
        let automation = app.automation.automation("a1").unwrap();
        assert_eq!(automation.task.agent_id, "codex");
        assert_eq!(automation.task.mode, TaskWorkerMode::Workspace);
        assert_eq!(
            automation.task.access,
            crate::automation::AutomationAccess::Workspace
        );
        assert!(matches!(
            &automation.trigger,
            crate::automation::Trigger::Daily { timezone, .. }
                if timezone == "Asia/Makassar"
        ));
        assert!(
            app.orch.tasks.is_empty(),
            "future work is not a sleeping task"
        );
    }

    #[test]
    fn board_durable_target_waits_for_fresh_readiness_evidence() {
        let _env = crate::persist::test_env("orch-automation-durable-readiness");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        let pane = app.layout().focus;
        app.status.get_mut(&pane).unwrap().agent = "codex".into();
        app.status.get_mut(&pane).unwrap().agent_session = Some(AgentSession {
            agent: "codex".into(),
            session_id: "board-native-session".into(),
        });
        app.proc_scan_inflight = true;
        let terminal_id = app
            .panes
            .get(&pane)
            .and_then(|pane| pane.terminal_runtime())
            .unwrap()
            .terminal_id;
        let workspace_id = app.workspace_of_pane(pane).unwrap().id.clone();

        app.submit_scheduled_orch_task(
            "Continue review".into(),
            "Check the latest changes.".into(),
            "codex".into(),
            crate::app::OrchAutomationTarget::ActiveAgent,
            Some(crate::app::OrchActiveAgent {
                pane,
                terminal_id,
                agent: "codex".into(),
                workspace_id,
                label: "codex".into(),
            }),
            TaskWorkerMode::Workspace,
            crate::automation::AutomationAccess::Workspace,
            crate::app::OrchFormStart::Daily,
            "08:00".into(),
            "Asia/Makassar".into(),
            Vec::new(),
            None,
            None,
        )
        .unwrap();

        assert_eq!(
            app.automation.active_target_states.get("a1"),
            Some(&crate::automation::ActiveTargetState::Restoring)
        );
        assert!(!app.automation.ready_active_targets.contains("a1"));
        assert!(app.proc_scan_demand_panes_inflight.contains(&pane));
    }

    #[test]
    fn form_schedule_choices_parse_local_wall_clock_inputs() {
        let local_once = parse_orch_schedule(
            crate::app::OrchFormStart::Once,
            "2026-09-03 08:00",
            "Asia/Makassar",
            1,
        )
        .unwrap();
        let expected_once = crate::automation::parse_utc_instant("2026-09-03T00:00:00Z").unwrap();
        assert_eq!(
            local_once,
            crate::automation::Trigger::Once {
                at_utc: expected_once
            }
        );

        let now = crate::automation::parse_utc_instant("2026-09-03T00:12:30Z").unwrap();
        assert_eq!(
            parse_orch_schedule(
                crate::app::OrchFormStart::Hourly,
                "15",
                "Asia/Makassar",
                now,
            )
            .unwrap(),
            crate::automation::Trigger::Interval {
                every_seconds: 3_600,
                anchor_utc: now + 150,
            }
        );
        assert_eq!(
            parse_orch_schedule(
                crate::app::OrchFormStart::Daily,
                "08:30",
                "Asia/Makassar",
                now,
            )
            .unwrap(),
            crate::automation::Trigger::Daily {
                timezone: "Asia/Makassar".into(),
                second_of_day: 8 * 3_600 + 30 * 60,
            }
        );
        assert_eq!(
            parse_orch_schedule(
                crate::app::OrchFormStart::Weekly,
                "mon,fri 09:45",
                "Asia/Makassar",
                now,
            )
            .unwrap(),
            crate::automation::Trigger::Weekly {
                timezone: "Asia/Makassar".into(),
                weekdays: vec![1, 5],
                second_of_day: 9 * 3_600 + 45 * 60,
            }
        );
    }

    #[test]
    fn automation_form_shows_detected_timezone_beside_start() {
        let _env = crate::persist::test_env("orch-automation-form-render");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(100, 30, tx).unwrap();
        app.open_orch_board();
        app.orch_view = crate::app::OrchView::Automations;
        app.open_orch_form();
        {
            let form = app.orch_form.as_mut().unwrap();
            form.timezone = "Asia/Makassar".into();
            form.schedule = "2026-09-03 14:00".into();
        }

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();

        assert!(rendered.contains("Once later"));
        assert!(rendered.contains("Once later · Asia/Makassar"));
        assert!(rendered.contains("run in"));
        assert!(rendered.contains("worktree"));
        assert!(rendered.contains("2026-09-03 14:00"));
        assert!(rendered.contains(task_agent_choices()[0]));
        assert!(rendered.contains("switch type"));
        let schedule = app
            .orch_hits
            .iter()
            .find_map(|(hit, rect)| {
                matches!(
                    hit,
                    crate::app::OrchHit::FormField(crate::app::OrchFormField::Schedule)
                )
                .then_some(*rect)
            })
            .unwrap();
        let prompt = app
            .orch_hits
            .iter()
            .find_map(|(hit, rect)| {
                matches!(
                    hit,
                    crate::app::OrchHit::FormField(crate::app::OrchFormField::Prompt)
                )
                .then_some(*rect)
            })
            .unwrap();
        assert_eq!(prompt.height, 3);
        assert!(prompt.y > schedule.y);
    }

    #[test]
    fn automation_view_is_keyboard_and_mouse_addressable() {
        let _env = crate::persist::test_env("orch-automation-view");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(110, 28, tx).unwrap();
        let workspace_id = app.workspaces[0].id.clone();
        app.automation
            .create(
                crate::automation::CreateAutomation {
                    name: "Review".into(),
                    enabled: true,
                    trigger: crate::automation::Trigger::Daily {
                        timezone: "UTC".into(),
                        second_of_day: 0,
                    },
                    target: crate::automation::AutomationTarget::NewWorker,
                    task: crate::automation::TaskTemplate {
                        title: "Review".into(),
                        prompt: "Review changes".into(),
                        agent_id: "codex".into(),
                        workspace_id,
                        mode: TaskWorkerMode::Workspace,
                        access: crate::automation::AutomationAccess::Workspace,
                        paths: Vec::new(),
                        gate: None,
                    },
                    policy: crate::automation::AutomationPolicy::default(),
                },
                None,
                crate::automation::unix_now(),
            )
            .unwrap();
        app.open_orch_board();
        app.handle_orch_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.orch_view, crate::app::OrchView::Automations);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 28)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(rendered.contains("daily 00:00"));
        assert!(!rendered.contains("daily 00:00 UTC"));
        assert!(app
            .orch_hits
            .iter()
            .any(|(hit, _)| matches!(hit, crate::app::OrchHit::Automation(id) if id == "a1")));
        assert!(rendered.contains("AUTOMATIONS BETA"));
        app.handle_orch_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE));
        assert_eq!(app.orch_detail.as_deref(), Some("a1"));
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let detail: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(detail.contains("next 5"));
        assert!(detail.contains("Review changes"));
        app.handle_orch_detail_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let scheduled = app
            .automation_rects
            .iter()
            .find(|(id, _)| id == "a1")
            .unwrap()
            .1;
        app.handle_event(AppEvent::Mouse(ratatui::crossterm::event::MouseEvent {
            kind: ratatui::crossterm::event::MouseEventKind::Down(
                ratatui::crossterm::event::MouseButton::Left,
            ),
            column: scheduled.x + 1,
            row: scheduled.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.orch_detail.as_deref(), Some("a1"));
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        assert!(!app
            .orch_hits
            .iter()
            .any(|(hit, _)| matches!(hit, crate::app::OrchHit::DetailClose)));
        let modal = app
            .orch_hits
            .iter()
            .find_map(|(hit, rect)| {
                matches!(hit, crate::app::OrchHit::DetailModal).then_some(*rect)
            })
            .expect("automation detail surface is published");
        app.handle_event(AppEvent::Mouse(ratatui::crossterm::event::MouseEvent {
            kind: ratatui::crossterm::event::MouseEventKind::Down(
                ratatui::crossterm::event::MouseButton::Left,
            ),
            column: modal.x + 1,
            row: modal.y + 1,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.orch_detail.as_deref(), Some("a1"));
        app.handle_event(AppEvent::Mouse(ratatui::crossterm::event::MouseEvent {
            kind: ratatui::crossterm::event::MouseEventKind::Down(
                ratatui::crossterm::event::MouseButton::Left,
            ),
            column: modal.x.saturating_sub(1),
            row: modal.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(app.orch_detail.is_none());
        app.handle_orch_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        assert!(!app.automation.automation("a1").unwrap().enabled);
    }

    #[test]
    fn task_menu_is_state_aware_and_keeps_its_original_task() {
        let _env = crate::persist::test_env("orch-menu");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch
            .add_task("first".into(), vec![], vec![], None)
            .unwrap();
        app.orch
            .add_task("second".into(), vec![], vec![], None)
            .unwrap();

        let queued = app.orch_menu_items("t1");
        assert!(queued.contains(&crate::app::OrchMenuItem::Start));
        assert!(queued.contains(&crate::app::OrchMenuItem::Details));
        assert!(queued.contains(&crate::app::OrchMenuItem::Delete));
        assert!(!queued.contains(&crate::app::OrchMenuItem::Done));
        assert!(!queued.contains(&crate::app::OrchMenuItem::Retry));

        app.orch
            .set_status("t1", crate::orch::TaskStatus::Failed)
            .unwrap();
        let failed = app.orch_menu_items("t1");
        assert!(failed.contains(&crate::app::OrchMenuItem::Retry));

        app.open_orch_menu("t1", 4, 4);
        app.orch_cursor = 1;
        app.orch_menu_action(crate::app::OrchMenuItem::CopyId);
        assert_eq!(app.pending_clipboard.as_deref(), Some("t1"));
        assert_eq!(app.orch_cursor, 0, "the menu stayed bound to t1");
    }

    #[test]
    fn retry_attempts_receive_a_fresh_default_branch() {
        let mut state = crate::orch::OrchState::default();
        let first = state
            .add_task("branch".into(), vec![], vec![], None)
            .unwrap();
        assert_eq!(task_branch_name(&first, None), "luvus/t1");
        state
            .set_status("t1", crate::orch::TaskStatus::Failed)
            .unwrap();
        let retry = state.retry_task("t1").unwrap();
        assert_eq!(task_branch_name(&retry, None), "luvus/t1-retry-2");
        assert_eq!(
            task_branch_name(&retry, Some("feat/custom".into())),
            "feat/custom"
        );
    }

    #[test]
    fn retry_detaches_but_does_not_close_the_previous_worker_pane() {
        let _env = crate::persist::test_env("orch-retry-keeps-pane");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let pane = app.layout().focus;
        app.orch
            .add_task("retry".into(), vec![], vec![], None)
            .unwrap();
        app.orch.claim("t1", pane.0).unwrap();
        app.orch
            .set_status("t1", crate::orch::TaskStatus::Failed)
            .unwrap();

        let result = app.retry_task("t1").unwrap();
        assert!(matches!(result, TaskRetryResult::Task(_)));
        assert!(app.panes.contains_key(&pane));
        assert_eq!(app.orch.task("t1").unwrap().assignee, None);
    }

    #[test]
    fn integration_result_persists_a_terminal_state_and_exact_commit() {
        let _env = crate::persist::test_env("orch-merge-result");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch
            .add_task("merge me".into(), vec![], vec![], None)
            .unwrap();
        app.orch
            .add_task("dependent".into(), vec![], vec!["t1".into()], None)
            .unwrap();
        app.orch
            .bind_worktree("t1", Some("/repo/worktree".into()), Some("luvus/t1".into()));
        app.orch
            .set_status("t1", crate::orch::TaskStatus::Done)
            .unwrap();
        assert!(!app.orch.ready("t2"));
        app.orch.begin_merge("t1").unwrap();
        let commit = "a".repeat(40);

        app.task_merge_finished(
            "t1".into(),
            "luvus/t1".into(),
            crate::orch::TaskStatus::Done,
            "luvus/integration".into(),
            Ok(crate::git::local::MergeOutcome::Merged {
                commit: commit.clone(),
            }),
            None,
        );

        let task = app.orch.task("t1").unwrap();
        assert_eq!(task.status, crate::orch::TaskStatus::Merged);
        assert!(app.orch.ready("t2"));
        assert!(task
            .notes
            .last()
            .is_some_and(|note| note.contains(&commit[..12])));
        let menu = app.orch_menu_items("t1");
        assert!(!menu.contains(&crate::app::OrchMenuItem::Merge));
        assert!(!menu.contains(&crate::app::OrchMenuItem::Release));
        assert!(menu.contains(&crate::app::OrchMenuItem::Delete));
    }

    #[test]
    fn integration_conflict_blocks_and_reports_files_to_api() {
        let _env = crate::persist::test_env("orch-merge-conflict");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch
            .add_task("conflict".into(), vec![], vec![], None)
            .unwrap();
        app.orch
            .set_status("t1", crate::orch::TaskStatus::Done)
            .unwrap();
        app.orch.begin_merge("t1").unwrap();
        let (reply, response) = std::sync::mpsc::channel();

        app.task_merge_finished(
            "t1".into(),
            "luvus/t1".into(),
            crate::orch::TaskStatus::Done,
            "luvus/integration".into(),
            Ok(crate::git::local::MergeOutcome::Conflict(vec![
                "src/auth.rs".into(),
            ])),
            Some(("merge-1".into(), reply)),
        );

        assert_eq!(
            app.orch.task("t1").unwrap().status,
            crate::orch::TaskStatus::Blocked
        );
        assert!(app
            .orch
            .task("t1")
            .unwrap()
            .outputs
            .last()
            .is_some_and(|output| output.contains("src/auth.rs")));
        let response: serde_json::Value = serde_json::from_str(&response.recv().unwrap()).unwrap();
        assert_eq!(response["result"]["outcome"], "conflict");
        assert_eq!(response["result"]["files"][0], "src/auth.rs");
    }

    #[test]
    fn board_render_exposes_only_visible_stable_controls() {
        let _env = crate::persist::test_env("orch-hit-geometry");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(120, 32, tx).unwrap();
        app.orch
            .add_task("first".into(), vec![], vec![], None)
            .unwrap();
        app.open_orch_board();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 32)).unwrap();

        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        assert!(app
            .orch_hits
            .iter()
            .any(|(hit, _)| matches!(hit, crate::app::OrchHit::NewTask)));
        assert!(app
            .orch_hits
            .iter()
            .any(|(hit, _)| matches!(hit, crate::app::OrchHit::Task(id) if id == "t1")));

        app.open_orch_form();
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        assert!(app.orch_hits.iter().any(|(hit, _)| matches!(
            hit,
            crate::app::OrchHit::FormField(crate::app::OrchFormField::Title)
        )));
        assert!(app.orch_hits.iter().any(|(hit, _)| matches!(
            hit,
            crate::app::OrchHit::FormKind(crate::app::OrchFormKind::Task)
        )));
        assert!(app
            .orch_hits
            .iter()
            .any(|(hit, _)| matches!(hit, crate::app::OrchHit::FormCreate)));
        assert!(!app
            .orch_hits
            .iter()
            .any(|(hit, _)| matches!(hit, crate::app::OrchHit::Task(_))));
    }

    #[test]
    fn empty_wide_board_uses_the_detail_column_for_the_flow() {
        let _env = crate::persist::test_env("orch-empty-flow");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(180, 32, tx).unwrap();
        app.open_orch_board();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(180, 32)).unwrap();

        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();

        assert!(rendered.contains("FLOW"));
        assert!(rendered.contains("TASK QUEUE"));
        assert!(rendered.contains("AGENT A"), "{rendered}");
        assert!(rendered.contains("AGENT B"));
        assert!(rendered.contains("WORKTREE A"));
        assert!(rendered.contains("QUALITY GATE"));
        assert!(rendered.contains("pass"));
        assert!(rendered.contains("◆ MERGED"));

        assert!(app.orch_hits.iter().any(|(hit, _)| matches!(
            hit,
            crate::app::OrchHit::FlowMode(TaskWorkerMode::Workspace)
        )));
        app.orch_flow_mode = TaskWorkerMode::Workspace;
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        let workspace_flow: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(workspace_flow.contains("SHARED CHECKOUT"));
        assert!(workspace_flow.contains("AGENT A"));
        assert!(workspace_flow.contains("AGENT B"));
        assert!(workspace_flow.contains("TAB A"));
        assert!(workspace_flow.contains("TAB B"));
        assert!(workspace_flow.contains('┌'));
        assert!(workspace_flow.contains('┴'));
        assert!(workspace_flow.contains("QUALITY GATE"));
        assert!(workspace_flow.contains("◆ DONE"));
    }

    #[test]
    fn saturated_context_blocks_completion() {
        let _env = crate::persist::test_env("gate2");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        app.orch.add_task("x".into(), vec![], vec![], None).unwrap();
        // Over the compaction threshold → done is refused.
        app.orch.heartbeat("t1", 0.92).unwrap();
        let error = app.complete_task("t1").unwrap_err();
        assert_eq!(error.0, "needs_compaction");
        assert!(error.1.contains("model context window"));
        assert!(error.1.contains("--context-used"));
        assert_ne!(
            app.orch.task("t1").unwrap().status,
            crate::orch::TaskStatus::Done
        );
        // After compacting (context drops), it completes.
        app.orch.heartbeat("t1", 0.4).unwrap();
        assert_eq!(app.complete_task("t1"), Ok(false));
        assert_eq!(
            app.orch.task("t1").unwrap().status,
            crate::orch::TaskStatus::Done
        );
    }

    /// A temporary Codex store holding one rollout per session in `cwd`.
    /// Callers hold `persist::test_env`, which serializes environment edits.
    struct FakeCodexHome {
        dir: std::path::PathBuf,
        previous: Option<std::ffi::OsString>,
    }

    impl FakeCodexHome {
        fn new(tag: &str, cwd: &std::path::Path, sessions: &[&str]) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("luvus-worker-codex-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let day = dir.join("sessions/2026/10/08");
            std::fs::create_dir_all(&day).unwrap();
            for id in sessions {
                let meta = serde_json::json!({
                    "type": "session_meta",
                    "payload": {"id": id, "cwd": cwd, "source": "exec"},
                });
                std::fs::write(
                    day.join(format!("rollout-2026-10-08T10-00-00-{id}.jsonl")),
                    format!("{meta}\n"),
                )
                .unwrap();
            }
            let previous = std::env::var_os("CODEX_HOME");
            std::env::set_var("CODEX_HOME", &dir);
            Self { dir, previous }
        }
    }

    impl Drop for FakeCodexHome {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("CODEX_HOME", value),
                None => std::env::remove_var("CODEX_HOME"),
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Start a scheduled worker through the production task-start path, with
    /// the PTY submit stubbed out so no agent process is launched.
    fn start_scheduled_worker(app: &mut App, run_id: &str) -> TaskStartResult {
        let workspace_id = app.ws().id.clone();
        let task = app
            .orch
            .add_task("scheduled".into(), vec![], vec![], None)
            .unwrap();
        app.orch
            .attach_automation(
                &task.id,
                "summarize the readme".into(),
                crate::orch::AutomationProvenance {
                    automation_id: "a1".into(),
                    run_id: run_id.into(),
                    scheduled_at: 10,
                },
            )
            .unwrap();
        app.task_start_impl_with_submit(
            &task.id,
            None,
            Some("codex".into()),
            TaskWorkerMode::Workspace,
            Some(workspace_id),
            Some(crate::automation::AutomationAccess::ReadOnly),
            |_pane, _line| Ok(()),
        )
        .unwrap()
    }

    fn report_session(app: &mut App, pane: PaneId, agent: &str, session_id: &str) {
        let (reply, _r) = std::sync::mpsc::channel();
        app.handle_api(&crate::ipc::api::ApiRequest {
            id: "1".into(),
            method: "pane.report_session".into(),
            params: serde_json::json!({
                "pane": pane.0.to_string(),
                "agent": agent,
                "session_id": session_id,
            }),
            reply,
        });
        assert!(
            app.status[&pane].agent_session.is_some(),
            "the live report is accepted"
        );
    }

    /// The session a snapshot will resume in `pane`. A pane left out of the
    /// snapshot resumes nothing either.
    fn saved_session(
        snap: &crate::persist::SessionSnapshot,
        pane: PaneId,
    ) -> Option<(String, String)> {
        snap.workspaces
            .iter()
            .flat_map(|workspace| &workspace.tabs)
            .flat_map(|tab| &tab.panes)
            .find(|(raw, _)| *raw == pane.0)
            .and_then(|(_, saved)| saved.agent_session.clone())
    }

    #[test]
    fn a_scheduled_worker_does_not_save_its_reported_session_for_resume() {
        let _env = crate::persist::test_env("worker-reported-session");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let worker = start_scheduled_worker(&mut app, "r1").pane;

        report_session(&mut app, worker, "codex", "worker-session");

        let snap = crate::persist::snapshot(&app);
        assert_eq!(
            saved_session(&snap, worker),
            None,
            "a restart must not reopen the headless run as an interactive session"
        );
    }

    #[test]
    fn a_scheduled_worker_is_not_bound_to_its_discovered_session() {
        let _env = crate::persist::test_env("worker-discovered-session");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let worker = start_scheduled_worker(&mut app, "r1").pane;
        let cwd = app.panes[&worker].cwd.clone();
        let _codex = FakeCodexHome::new("discovered", &cwd, &["worker-exec"]);
        // Detection identified the finished worker from its screen text.
        app.status.get_mut(&worker).unwrap().agent = "codex".into();

        let snap = crate::persist::snapshot(&app);
        assert_eq!(
            saved_session(&snap, worker),
            None,
            "the only session in the worker's directory is still its own run"
        );
    }

    #[test]
    fn an_interactive_pane_does_not_inherit_a_workers_session() {
        let _env = crate::persist::test_env("worker-session-not-inherited");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let interactive = app.layout().focus;
        let worker = start_scheduled_worker(&mut app, "r1").pane;
        let cwd = app.panes[&worker].cwd.clone();
        assert_eq!(
            app.panes[&interactive].cwd, cwd,
            "workspace mode shares the directory"
        );
        let _codex = FakeCodexHome::new("not-inherited", &cwd, &["worker-exec"]);
        app.status.get_mut(&interactive).unwrap().agent = "codex".into();

        // Discovery: the worker's exec rollout is the directory's only session.
        app.status.get_mut(&worker).unwrap().agent = "codex".into();
        let snap = crate::persist::snapshot(&app);
        assert_eq!(saved_session(&snap, interactive), None);
        assert_eq!(saved_session(&snap, worker), None);

        // Report: the worker's own session stays out of discovery as well.
        report_session(&mut app, worker, "codex", "worker-exec");
        let snap = crate::persist::snapshot(&app);
        assert_eq!(saved_session(&snap, interactive), None);
        assert_eq!(saved_session(&snap, worker), None);
    }

    #[test]
    fn a_restored_scheduled_worker_stays_unbound_when_identified_again() {
        let _env = crate::persist::test_env("worker-restored-identity");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let started = start_scheduled_worker(&mut app, "r1");
        let cwd = app.panes[&started.pane].cwd.clone();
        let _codex = FakeCodexHome::new("restored", &cwd, &["worker-exec"]);

        let snap = crate::persist::snapshot(&app);
        assert_eq!(saved_session(&snap, started.pane), None);
        let (tx2, _rx2) = std::sync::mpsc::channel();
        let mut restored = App::from_snapshot(snap, tx2).expect("restore");

        // Pane ids are reallocated on restore; the worker keeps its tab id.
        let Some(worker) = restored
            .workspaces
            .iter()
            .flat_map(|workspace| &workspace.tabs)
            .find(|tab| tab.id == started.tab_id)
            .map(|tab| tab.layout.focus)
        else {
            // Leaving the finished worker out of restore also never resumes it.
            return;
        };
        // The restored screen still shows the run, so detection can name the
        // agent again in the next server lifetime.
        restored.status.get_mut(&worker).unwrap().agent = "codex".into();

        let snap = crate::persist::snapshot(&restored);
        assert_eq!(
            saved_session(&snap, worker),
            None,
            "the second restart must not resume the worker either"
        );
    }

    #[test]
    fn closing_a_scheduled_worker_forgets_it() {
        let _env = crate::persist::test_env("worker-mark-closed");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let worker = start_scheduled_worker(&mut app, "r1").pane;
        assert!(app.automation_worker_panes.contains(&worker));

        app.close_pane(worker);

        assert!(!app.automation_worker_panes.contains(&worker));
    }

    #[test]
    fn a_manual_task_worker_still_saves_its_reported_session() {
        let _env = crate::persist::test_env("manual-worker-session");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let workspace_id = app.ws().id.clone();
        app.orch
            .add_task("manual".into(), vec![], vec![], None)
            .unwrap();
        let worker = app
            .task_start_impl_with_submit(
                "t1",
                None,
                Some("codex".into()),
                TaskWorkerMode::Workspace,
                Some(workspace_id),
                None,
                |_pane, _line| Ok(()),
            )
            .unwrap()
            .pane;

        report_session(&mut app, worker, "codex", "manual-session");

        let snap = crate::persist::snapshot(&app);
        assert_eq!(
            saved_session(&snap, worker),
            Some(("codex".into(), "manual-session".into())),
            "interactive ORCH workers keep resuming as before"
        );
        crate::orch::worker::discard(worker);
    }

    #[test]
    fn a_worktree_scheduled_worker_is_marked_and_not_resumed() {
        let _env = crate::persist::test_env("worker-worktree-mode");
        let base = crate::persist::config_dir().join("worker-worktree-repo");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&base)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {:?} failed", args);
        };
        git(&["init", "-q", "-b", "main"]);
        git(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ]);
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        assert!(app.create_workspace_at(base.clone()));
        let workspace_id = app.ws().id.clone();
        let project = app.task_project_at(app.active_ws).unwrap();
        let task = app
            .orch
            .add_task_with_prompt_in_project(
                "scheduled".into(),
                None,
                vec![],
                vec![],
                None,
                Some(project),
            )
            .unwrap();
        app.orch
            .attach_automation(
                &task.id,
                "summarize the readme".into(),
                crate::orch::AutomationProvenance {
                    automation_id: "a1".into(),
                    run_id: "r1".into(),
                    scheduled_at: 10,
                },
            )
            .unwrap();
        let started = app
            .task_start_impl_with_submit(
                &task.id,
                None,
                Some("codex".into()),
                TaskWorkerMode::Worktree,
                Some(workspace_id),
                Some(crate::automation::AutomationAccess::ReadOnly),
                |_pane, _line| Ok(()),
            )
            .unwrap();
        assert!(app.automation_worker_panes.contains(&started.pane));

        report_session(&mut app, started.pane, "codex", "worktree-run");
        let snap = crate::persist::snapshot(&app);
        assert_eq!(saved_session(&snap, started.pane), None);

        app.close_pane(started.pane);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_failed_scheduled_start_leaves_no_worker_mark() {
        let _env = crate::persist::test_env("worker-failed-start");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let workspace_id = app.ws().id.clone();
        let task = app
            .orch
            .add_task("scheduled".into(), vec![], vec![], None)
            .unwrap();
        app.orch
            .attach_automation(
                &task.id,
                "summarize the readme".into(),
                crate::orch::AutomationProvenance {
                    automation_id: "a1".into(),
                    run_id: "r1".into(),
                    scheduled_at: 10,
                },
            )
            .unwrap();

        let error = app
            .task_start_impl_with_submit(
                &task.id,
                None,
                Some("codex".into()),
                TaskWorkerMode::Workspace,
                Some(workspace_id),
                Some(crate::automation::AutomationAccess::ReadOnly),
                |_pane, _line| Err("injected submit failure".into()),
            )
            .unwrap_err();

        assert_eq!(error.0, "send_failed");
        assert!(app.automation_worker_panes.is_empty());
    }

    #[test]
    fn the_worker_mark_is_saved_only_for_workers() {
        let _env = crate::persist::test_env("worker-mark-serialized");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let interactive = app.layout().focus;
        let worker = start_scheduled_worker(&mut app, "r1").pane;

        let snap = crate::persist::snapshot(&app);
        let saved = |pane: PaneId| {
            snap.workspaces
                .iter()
                .flat_map(|workspace| &workspace.tabs)
                .flat_map(|tab| &tab.panes)
                .find(|(raw, _)| *raw == pane.0)
                .map(|(_, saved)| serde_json::to_value(saved).unwrap())
                .unwrap()
        };
        assert_eq!(saved(worker)["automation_worker"], serde_json::json!(true));
        assert!(
            saved(interactive).get("automation_worker").is_none(),
            "ordinary panes keep the existing session.json shape"
        );

        // A snapshot written before the field existed still loads.
        let mut legacy = saved(worker);
        legacy.as_object_mut().unwrap().remove("automation_worker");
        let legacy: crate::persist::PaneSnap = serde_json::from_value(legacy).unwrap();
        assert!(!legacy.automation_worker);
    }

    #[test]
    fn a_worker_does_not_save_or_restore_a_program_resume_hint() {
        let _env = crate::persist::test_env("worker-program-resume");
        let mut config = crate::config::Config::default();
        config.session.program_resume = true;
        crate::config::save(&config);
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let interactive = app.layout().focus;
        let worker = start_scheduled_worker(&mut app, "r1").pane;
        let cwd = app.panes[&interactive].cwd.clone();
        let Some(user) = crate::terminal::program_resume::current_user_marker() else {
            // Root cannot prove the ordinary-user control that this hint would launch.
            return;
        };
        let program = std::env::current_exe().unwrap().display().to_string();
        let record = crate::terminal::program_resume::PrivateResume {
            argv: vec![program, "secret arg".into()],
            reported_cwd: Some(cwd.clone()),
            owner_cwd: Some(cwd),
            owner: 4,
            start: "start".into(),
            user,
            reported_at: 10,
            direct: true,
            depth: 0,
        };
        for id in [interactive, worker] {
            app.panes[&id]
                .resume()
                .lock()
                .unwrap()
                .install_private(record.clone());
        }
        let mut snap = crate::persist::snapshot(&app);
        let hint = |snap: &crate::persist::SessionSnapshot, pane: PaneId| {
            snap.workspaces
                .iter()
                .flat_map(|workspace| &workspace.tabs)
                .flat_map(|tab| &tab.panes)
                .find(|(raw, _)| *raw == pane.0)
                .and_then(|(_, saved)| saved.program_resume.clone())
        };
        assert!(hint(&snap, interactive).is_some());
        assert!(hint(&snap, worker).is_none());
        for pane in snap
            .workspaces
            .iter_mut()
            .flat_map(|workspace| &mut workspace.tabs)
            .flat_map(|tab| &mut tab.panes)
            .map(|(_, pane)| pane)
        {
            if pane.automation_worker {
                pane.program_resume = Some(record.clone());
            }
        }
        let (tx, _rx) = std::sync::mpsc::channel();
        let restored = App::from_snapshot(snap, tx).expect("worker layout restores");
        let restored_worker = *restored
            .automation_worker_panes
            .iter()
            .next()
            .expect("worker mark restored");
        assert!(
            restored.panes[&restored_worker]
                .resume()
                .lock()
                .unwrap()
                .command()
                .is_none(),
            "a scheduled worker must not resume an OSC 7577 hint"
        );
    }

    #[test]
    fn a_restored_worker_keeps_its_mark_across_restarts() {
        let _env = crate::persist::test_env("worker-mark-restored");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let started = start_scheduled_worker(&mut app, "r1");

        let mut current = app;
        for restart in 1..=2 {
            let snap = crate::persist::snapshot(&current);
            let (tx, _rx) = std::sync::mpsc::channel();
            current = App::from_snapshot(snap, tx).expect("restore");
            let worker = current
                .workspaces
                .iter()
                .flat_map(|workspace| &workspace.tabs)
                .find(|tab| tab.id == started.tab_id)
                .map(|tab| tab.layout.focus)
                .expect("the worker tab is restored");
            assert!(
                current.automation_worker_panes.contains(&worker),
                "restart {restart} keeps the worker mark"
            );
            assert_eq!(current.automation_worker_panes.len(), 1);
            assert!(current.status[&worker].agent_session.is_none());
        }
    }

    #[test]
    fn a_worker_snapshot_that_names_a_session_does_not_resume_it() {
        let _env = crate::persist::test_env("worker-mixed-snapshot");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let started = start_scheduled_worker(&mut app, "r1");

        // A hand-edited or mixed-version snapshot carries both.
        let mut snap = crate::persist::snapshot(&app);
        for (raw, saved) in snap
            .workspaces
            .iter_mut()
            .flat_map(|workspace| &mut workspace.tabs)
            .flat_map(|tab| &mut tab.panes)
        {
            if *raw == started.pane.0 {
                assert!(saved.automation_worker);
                saved.agent_session = Some(("codex".into(), "stale-run".into()));
            }
        }
        let (tx, _rx) = std::sync::mpsc::channel();
        let restored = App::from_snapshot(snap, tx).expect("restore");

        let worker = restored
            .workspaces
            .iter()
            .flat_map(|workspace| &workspace.tabs)
            .find(|tab| tab.id == started.tab_id)
            .map(|tab| tab.layout.focus)
            .expect("the worker tab is restored");
        assert!(restored.automation_worker_panes.contains(&worker));
        assert!(restored.status[&worker].agent_session.is_none());
        assert_ne!(restored.status[&worker].agent, "codex");
    }

    #[test]
    fn an_interactive_pane_keeps_its_own_session_beside_a_reported_worker() {
        let _env = crate::persist::test_env("worker-reported-beside-owner");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let interactive = app.layout().focus;
        let worker = start_scheduled_worker(&mut app, "r1").pane;
        let cwd = app.panes[&worker].cwd.clone();
        assert_eq!(app.panes[&interactive].cwd, cwd);
        let _codex = FakeCodexHome::new("beside-owner", &cwd, &["worker-run", "interactive-run"]);
        app.status.get_mut(&interactive).unwrap().agent = "codex".into();
        report_session(&mut app, worker, "codex", "worker-run");

        // Before the worker mark existed, the reported run bound the worker and
        // left the directory's other session to this pane. That must not change.
        let snap = crate::persist::snapshot(&app);
        assert_eq!(
            saved_session(&snap, interactive),
            Some(("codex".into(), "interactive-run".into()))
        );
        assert_eq!(saved_session(&snap, worker), None);
    }

    #[test]
    fn an_agent_in_a_reused_worker_pane_never_saves_the_scheduled_conversation() {
        let _env = crate::persist::test_env("worker-reused-session");
        // The user's agent reports its session after the next scan, before it,
        // or while a slow scan that saw only the shell is still on its way.
        for (reports_first, slow_scan) in [(false, false), (true, false), (true, true)] {
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut app = App::new(80, 24, tx).unwrap();
            let worker = start_scheduled_worker(&mut app, "r1").pane;
            let cwd = app.panes[&worker].cwd.clone();
            let _codex = FakeCodexHome::new("reused", &cwd, &["worker-run"]);
            let root = app.panes[&worker]
                .child_pid
                .load(std::sync::atomic::Ordering::SeqCst);
            let scan = |app: &mut App, commands: &[&str]| {
                let commands = commands.iter().map(|command| command.to_string()).collect();
                app.apply_proc_scan(Some(std::collections::HashMap::from([(root, commands)])));
            };
            scan(&mut app, &["zsh", "codex"]);
            report_session(&mut app, worker, "codex", "worker-run");
            for task in &mut app.orch.tasks {
                task.status = crate::orch::TaskStatus::Done;
            }
            // One scan sees the shell, the next already the user's agent.
            app.note_automation_scan_start();
            if !slow_scan {
                scan(&mut app, &["zsh"]);
            }
            if reports_first {
                report_session(&mut app, worker, "codex", "user-run");
            }
            if slow_scan {
                scan(&mut app, &["zsh"]);
            }
            scan(&mut app, &["zsh", "codex"]);
            assert!(!app.automation_worker_panes.contains(&worker));
            if !reports_first {
                // Neither the old report nor the run found on disk is its own.
                let snap = crate::persist::snapshot(&app);
                assert_eq!(saved_session(&snap, worker), None);
                report_session(&mut app, worker, "codex", "user-run");
            }
            let snap = crate::persist::snapshot(&app);
            assert_eq!(
                saved_session(&snap, worker),
                Some(("codex".into(), "user-run".into()))
            );
        }
    }

    #[test]
    fn a_run_that_reports_and_ends_during_one_scan_is_not_saved_for_the_next_agent() {
        let _env = crate::persist::test_env("worker-report-in-scan");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let worker = start_scheduled_worker(&mut app, "r1").pane;
        let root = app.panes[&worker]
            .child_pid
            .load(std::sync::atomic::Ordering::SeqCst);
        let scan = |app: &mut App, commands: &[&str]| {
            let commands = commands.iter().map(|command| command.to_string()).collect();
            app.apply_proc_scan(Some(std::collections::HashMap::from([(root, commands)])));
        };
        scan(&mut app, &["zsh", "codex"]);
        // The next scan starts before the run names its session, and sees only
        // the shell because the run ends in the meantime.
        app.note_automation_scan_start();
        report_session(&mut app, worker, "codex", "worker-run");
        for task in &mut app.orch.tasks {
            task.status = crate::orch::TaskStatus::Done;
        }
        scan(&mut app, &["zsh"]);
        // The user starts the same agent there.
        scan(&mut app, &["zsh", "codex"]);
        assert!(!app.automation_worker_panes.contains(&worker));
        let snap = crate::persist::snapshot(&app);
        assert_eq!(saved_session(&snap, worker), None);

        report_session(&mut app, worker, "codex", "user-run");
        let snap = crate::persist::snapshot(&app);
        assert_eq!(
            saved_session(&snap, worker),
            Some(("codex".into(), "user-run".into()))
        );
    }

    #[test]
    fn a_shell_only_restart_keeps_the_worker_mark() {
        let _env = crate::persist::test_env("worker-shell-only-restart");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let started = start_scheduled_worker(&mut app, "r1");
        report_session(&mut app, started.pane, "codex", "worker-run");
        let task = app.orch.tasks.last().unwrap().id.clone();
        app.release_task_to_queue(&task).unwrap();
        let again = app
            .task_start_impl_with_submit(
                &task,
                None,
                None,
                TaskWorkerMode::Workspace,
                Some(started.workspace_id.clone()),
                None,
                |_pane, _line| panic!("a shell-only start submits nothing"),
            )
            .unwrap();
        assert_eq!(again.pane, started.pane);
        assert!(app.automation_worker_panes.contains(&started.pane));
        let snap = crate::persist::snapshot(&app);
        assert_eq!(saved_session(&snap, started.pane), None);
    }

    #[test]
    fn an_agent_started_after_the_scheduled_run_ends_the_worker_mark() {
        let _env = crate::persist::test_env("worker-mark-ends");
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(80, 24, tx).unwrap();
        let worker = start_scheduled_worker(&mut app, "r1").pane;
        let shell = vec!["zsh".to_string()];
        let agent = vec!["zsh".to_string(), "codex".to_string()];

        // While the run owns the pane, its agent coming and going changes nothing.
        for commands in [&agent, &shell, &agent] {
            assert!(!app.note_automation_worker_processes(worker, commands));
        }
        for task in &mut app.orch.tasks {
            task.status = crate::orch::TaskStatus::Done;
        }
        // The scheduled agent may still be open after its run.
        assert!(!app.note_automation_worker_processes(worker, &agent));
        assert!(!app.note_automation_worker_processes(worker, &shell));
        assert!(app.automation_worker_panes.contains(&worker));
        // The next agent was started by the user, so it can be resumed.
        assert!(app.note_automation_worker_processes(worker, &agent));
        assert!(!app.automation_worker_panes.contains(&worker));
    }
}
