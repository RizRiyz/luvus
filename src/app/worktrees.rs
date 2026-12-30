use super::*;

pub const WORKTREE_CREATE_PENDING: &str = "__worktree_create_pending__";

pub const WORKTREE_REMOVE_PENDING: &str = "__worktree_remove_pending__";

#[derive(Debug)]
pub(crate) enum WorktreeRemoveError {
    InUse(WorktreeRemoveBlockers),
    PersistFailed,
    Git(String),
}

impl WorktreeRemoveError {
    pub(crate) fn into_dispatch(self) -> (String, String) {
        match self {
            Self::InUse(blockers) => ("worktree_in_use".into(), blockers.message()),
            Self::PersistFailed => ("persist_failed".into(), self.to_string()),
            Self::Git(message) => ("git_error".into(), message),
        }
    }
}

impl std::fmt::Display for WorktreeRemoveError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InUse(blockers) => formatter.write_str(&blockers.message()),
            Self::PersistFailed => {
                formatter.write_str("could not save session before removing worktree")
            }
            Self::Git(message) => formatter.write_str(message),
        }
    }
}

impl From<String> for WorktreeRemoveError {
    fn from(message: String) -> Self {
        Self::Git(message)
    }
}

#[derive(Debug)]
pub(crate) struct WorktreeRemoveBlockers {
    panes: Vec<String>,
    tasks: Vec<String>,
    leases: Vec<String>,
}

pub(super) struct WorktreeRemoveOwnership {
    path: PathBuf,
    aliases: std::collections::BTreeSet<PathBuf>,
    outside: std::collections::BTreeSet<PathBuf>,
}

impl WorktreeRemoveOwnership {
    fn contains(&self, candidate: &Path) -> bool {
        if let Ok(resolved) = std::fs::canonicalize(candidate) {
            return crate::platform::is_subpath(&resolved, &self.path);
        }
        // The deleted checkout may have held a symlink to an outside directory.
        // Preserve its pre-delete classification when that link no longer resolves.
        if self.outside.contains(candidate) {
            return false;
        }
        self.aliases
            .iter()
            .any(|target| crate::platform::is_subpath(candidate, target))
    }
}

impl WorktreeRemoveBlockers {
    pub(super) fn is_empty(&self) -> bool {
        self.panes.is_empty() && self.tasks.is_empty() && self.leases.is_empty()
    }

    fn message(&self) -> String {
        let mut details = Vec::new();
        if !self.panes.is_empty() {
            details.push(format!("panes [{}]", self.panes.join(", ")));
        }
        if !self.tasks.is_empty() {
            details.push(format!("tasks [{}]", self.tasks.join(", ")));
        }
        if !self.leases.is_empty() {
            details.push(format!("leases [{}]", self.leases.join(", ")));
        }
        format!(
            "worktree is in use by {}; finish or release that work first, or retry with force only to stop its panes and remove it",
            details.join("; ")
        )
    }
}

pub(super) fn is_worktree_create_pending(error: &(String, String)) -> bool {
    error.1 == WORKTREE_CREATE_PENDING
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct PendingWorktreeDelete {
    path: PathBuf,
    pub(super) identity: crate::platform::DirectoryIdentity,
    // None while the worker resolves the target. New opens keep working;
    // deletion must recheck their resolved destinations before removal starts.
    pub(super) resolved_path: Option<PathBuf>,
}

impl PendingWorktreeDelete {
    pub(super) fn unresolved(path: PathBuf, identity: crate::platform::DirectoryIdentity) -> Self {
        Self {
            path,
            identity,
            resolved_path: None,
        }
    }

    pub(super) fn capture(
        path: PathBuf,
        identity: crate::platform::DirectoryIdentity,
    ) -> Option<Self> {
        let resolved_path = std::fs::canonicalize(&path).ok()?;
        Some(Self {
            path,
            identity,
            resolved_path: Some(resolved_path),
        })
    }

    pub(super) fn contains(&self, path: &Path, resolved_path: Option<&Path>) -> bool {
        crate::platform::is_subpath(path, &self.path)
            || self.resolved_path.as_deref().is_some_and(|target| {
                crate::platform::is_subpath(path, target)
                    || resolved_path
                        .is_some_and(|resolved| crate::platform::is_subpath(resolved, target))
            })
    }
}

impl App {
    pub(super) fn worktree_delete_pending_for(
        &self,
        cwd: &Path,
        resolved_path: Option<&Path>,
    ) -> bool {
        self.worktree_deletes_inflight
            .values()
            .any(|pending| pending.contains(cwd, resolved_path))
    }

    /// Create a git worktree for `branch` off `repo` and open it as a workspace
    /// (docs/18 WT). Laid out **nested by repo** —
    /// `~/.luvus/worktrees/<repo>/<branch>` — so checkouts don't clutter the repo
    /// and stay readable, with a numeric suffix if that path is taken (two repos
    /// of the same name, or `feat/x` vs `feat-x` both slugging to `feat-x`).
    /// Returns the new worktree path.
    pub fn create_worktree(
        &mut self,
        repo: &std::path::Path,
        branch: &str,
    ) -> Result<PathBuf, String> {
        let branch = branch.trim();
        if branch.is_empty() {
            return Err("a branch name is required".into());
        }
        if !crate::git::local::is_repo(repo) {
            return Err("not a git repository".into());
        }
        let ready_matches = matches!(
            self.ready_worktree_provider.as_ref(),
            Some(crate::worktree::ProviderResult::Created(ready))
                if ready.matches(repo, branch)
        );
        if ready_matches {
            let Some(crate::worktree::ProviderResult::Created(ready)) =
                self.ready_worktree_provider.take()
            else {
                unreachable!("matched created worktree result");
            };
            if self.create_workspace_at(ready.path.clone()) {
                return Ok(ready.path);
            }
            if !ready.worktree_created {
                return Err("provider returned a worktree whose workspace did not open".into());
            }
            let mut cleanup = crate::git::local::worktree_remove_force(repo, &ready.path);
            if cleanup.is_ok() && ready.branch_created {
                cleanup = crate::git::local::branch_delete_force(repo, branch);
            }
            let detail = cleanup
                .err()
                .map(|error| format!("; cleanup failed: {error}"))
                .unwrap_or_default();
            return Err(format!(
                "worktree created but its workspace did not open{detail}"
            ));
        }
        if self.ready_worktree_provider.is_some() {
            self.discard_ready_worktree();
            return Err("worktree target changed while the provider was running".into());
        }
        if let Some(job) = crate::worktree::module_job(
            &self.config.worktree,
            &self.modules,
            &self.module_tokens,
            crate::module::context::build(self, "worktree.provider"),
            repo,
            branch,
        )? {
            if self.worktree_provider_inflight || self.pending_worktree_provider.is_some() {
                return Err("a worktree creation is already pending".into());
            }
            self.pending_worktree_provider = Some(job);
            return Err(WORKTREE_CREATE_PENDING.into());
        }
        // Nest under the **main** worktree's name, so every checkout of one repo
        // groups under a single folder even when you branch off another worktree.
        let base = worktrees_dir_for(repo);
        let _ = std::fs::create_dir_all(&base);
        // `git worktree add` requires the target not to exist, so pick the first
        // free `<branch>` / `<branch>-2` / `<branch>-3` … under the repo folder.
        let slug = branch.replace(['/', ' '], "-");
        let mut path = base.join(&slug);
        let mut n = 2;
        while path.exists() {
            path = base.join(format!("{slug}-{n}"));
            n += 1;
        }
        let path = crate::worktree::create_git(repo, &path, branch)?;
        self.create_workspace_at(path.clone());
        Ok(path)
    }

    pub(crate) fn remove_worktree_explicit(
        &mut self,
        repo: &std::path::Path,
        path: &std::path::Path,
        force: bool,
    ) -> Result<(), WorktreeRemoveError> {
        let ready_matches = matches!(
            self.ready_worktree_provider.as_ref(),
            Some(crate::worktree::ProviderResult::Removed(ready))
                if crate::platform::same_path(ready, path)
        );
        if ready_matches {
            self.ready_worktree_provider.take();
            return Ok(());
        }
        let ownership = self.capture_worktree_remove_ownership(path);
        if !force {
            // Compare against the filesystem identity accepted by Git rather
            // than the caller's spelling. Otherwise `../wt` or a symlink to an
            // open worktree could bypass the in-use guard while the later Git
            // removal resolves the same checkout.
            let blockers = self.worktree_remove_blockers(&ownership.path);
            if !blockers.is_empty() {
                return Err(WorktreeRemoveError::InUse(blockers));
            }
        }
        if self.ready_worktree_provider.is_some() {
            self.discard_ready_worktree();
            return Err(WorktreeRemoveError::Git(
                "worktree target changed while the provider was running".into(),
            ));
        }
        let branch = linked_worktree_branch(repo, path)?;
        let mut ids: HashSet<_> = self
            .workspaces
            .iter()
            .filter(|ws| ownership.contains(&ws.cwd))
            .flat_map(|ws| &ws.tabs)
            .flat_map(|tab| tab.layout.leaves())
            .collect();
        ids.extend(
            self.panes
                .iter()
                .filter(|(_, pane)| ownership.contains(&pane.cwd))
                .map(|(&id, _)| id),
        );
        if !ids.is_empty() {
            let identity = crate::platform::directory_identity(path)
                .ok_or("worktree identity unavailable".to_string())?;
            if !self.close_or_save(
                ids.into_iter().collect(),
                CloseAction::RemoveWorktree(path.to_path_buf(), identity),
            ) {
                return Err(WorktreeRemoveError::PersistFailed);
            }
        }
        if let Some(job) = crate::worktree::module_remove_job(
            &self.config.worktree,
            &self.modules,
            &self.module_tokens,
            crate::module::context::build(self, "worktree.provider.remove"),
            crate::worktree::RemoveRequest {
                repo: repo.to_path_buf(),
                path: path.to_path_buf(),
                branch,
                force,
                expected_identity: None,
            },
        )? {
            if self.worktree_provider_inflight || self.pending_worktree_provider.is_some() {
                return Err("a worktree provider operation is already pending"
                    .to_string()
                    .into());
            }
            self.pending_worktree_provider = Some(job);
            return Err(WORKTREE_REMOVE_PENDING.to_string().into());
        }
        if force {
            crate::git::local::worktree_remove_force(repo, path)?;
            if path.exists() {
                let _ = std::fs::remove_dir_all(path);
            }
        } else {
            crate::git::local::worktree_remove(repo, path)?;
        }
        cleanup_empty_worktree_parent(path);
        self.finish_explicit_worktree_remove(ownership);
        Ok(())
    }

    /// Collect the live ownership that makes normal removal unsafe.
    pub(super) fn worktree_remove_blockers(
        &self,
        path: &std::path::Path,
    ) -> WorktreeRemoveBlockers {
        use std::collections::BTreeSet;

        let same_target = |candidate: &std::path::Path| {
            crate::platform::same_path(candidate, path)
                || std::fs::canonicalize(candidate)
                    .map(|candidate| crate::platform::same_path(&candidate, path))
                    .unwrap_or(false)
        };
        let target_panes = self.worktree_target_panes(path);
        let panes = target_panes
            .iter()
            .filter_map(|pane| {
                let pane = PaneId(*pane);
                let status = self.status.get(&pane)?;
                (self.is_agent_pane(pane)
                    && matches!(status.state, State::Working | State::Blocked))
                .then(|| {
                    format!(
                        "{}:{}:{}",
                        pane.0,
                        status.agent,
                        crate::app::dispatch::state_str(status.state)
                    )
                })
            })
            .collect::<Vec<_>>();

        let target_tasks = self
            .orch
            .tasks
            .iter()
            .filter(|task| {
                task.worktree
                    .as_deref()
                    .is_some_and(|worktree| same_target(std::path::Path::new(worktree)))
                    && !matches!(
                        task.status,
                        crate::orch::TaskStatus::Done | crate::orch::TaskStatus::Merged
                    )
            })
            .map(|task| task.id.clone())
            .collect::<BTreeSet<_>>();
        let tasks = self
            .orch
            .tasks
            .iter()
            .filter(|task| target_tasks.contains(&task.id))
            .map(|task| format!("{}:{}", task.id, task.status.as_str()))
            .collect::<Vec<_>>();

        let leases = self
            .orch
            .leases
            .iter()
            .filter(|lease| {
                target_panes.contains(&lease.pane) || target_tasks.contains(&lease.task)
            })
            .map(|lease| format!("{}:pane={}:task={}", lease.id, lease.pane, lease.task))
            .collect::<Vec<_>>();

        WorktreeRemoveBlockers {
            panes,
            tasks,
            leases,
        }
    }

    /// Resolve every live pane whose filesystem context will disappear with a
    /// worktree, including panes anchored in a different workspace.
    pub(super) fn worktree_target_panes(
        &self,
        path: &std::path::Path,
    ) -> std::collections::BTreeSet<u32> {
        let same_target = |candidate: &std::path::Path| {
            crate::platform::same_path(candidate, path)
                || std::fs::canonicalize(candidate)
                    .map(|candidate| crate::platform::same_path(&candidate, path))
                    .unwrap_or(false)
        };
        let inside_target = |candidate: &std::path::Path| {
            std::fs::canonicalize(candidate)
                .map(|candidate| crate::platform::is_subpath(&candidate, path))
                .unwrap_or_else(|_| crate::platform::is_subpath(candidate, path))
        };
        let mut target_panes = std::collections::BTreeSet::new();
        for workspace in &self.workspaces {
            if same_target(&workspace.cwd) {
                for pane in workspace.tabs.iter().flat_map(|tab| tab.layout.leaves()) {
                    if self.panes.contains_key(&pane) {
                        target_panes.insert(pane.0);
                    }
                }
            }
        }
        for (&pane, terminal) in &self.panes {
            if inside_target(&terminal.cwd) {
                target_panes.insert(pane.0);
            }
        }
        target_panes
    }

    /// Resolve the target and snapshot all server-owned state before Git or a
    /// provider makes filesystem identity checks impossible.
    pub(super) fn capture_worktree_remove_ownership(
        &self,
        path: &std::path::Path,
    ) -> WorktreeRemoveOwnership {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let mut aliases = std::collections::BTreeSet::from([path.to_path_buf(), canonical.clone()]);
        let mut outside = std::collections::BTreeSet::new();
        for cwd in self
            .workspaces
            .iter()
            .map(|workspace| &workspace.cwd)
            .chain(self.panes.values().map(|pane| &pane.cwd))
        {
            if let Ok(resolved) = std::fs::canonicalize(cwd) {
                if crate::platform::is_subpath(&resolved, &canonical) {
                    // Nested symlink aliases stop resolving after deletion.
                    aliases.insert(cwd.clone());
                } else {
                    outside.insert(cwd.clone());
                }
            }
        }
        WorktreeRemoveOwnership {
            path: canonical,
            aliases,
            outside,
        }
    }

    /// Reconcile application ownership after Git or a provider has removed the
    /// checkout. Panes may be anchored elsewhere while their cwd is inside it.
    pub(super) fn finish_explicit_worktree_remove(&mut self, ownership: WorktreeRemoveOwnership) {
        let targets: Vec<_> = self
            .workspaces
            .iter()
            .filter(|ws| ownership.contains(&ws.cwd))
            .map(|ws| ws.id.clone())
            .collect();
        for id in targets {
            self.close_workspace_when_saved(id, true, None);
        }
        let panes = self
            .panes
            .iter()
            .filter(|(_, terminal)| ownership.contains(&terminal.cwd))
            .map(|(pane, _)| *pane)
            .collect::<Vec<_>>();
        for pane in panes {
            if !self.resume_retirement_waiting(pane) && self.panes.contains_key(&pane) {
                self.close_pane(pane);
            }
        }
    }

    pub(super) fn schedule_pending_worktree_remove(
        &mut self,
        finish: impl FnOnce(&mut App, Result<(), String>) -> bool + Send + 'static,
    ) -> Result<(), String> {
        self.schedule_pending_worktree_provider(crate::worktree::ProviderKind::Remove, finish)
    }

    pub(super) fn schedule_pending_worktree_remove_after(
        &mut self,
        start: std::sync::mpsc::Receiver<()>,
        path: PathBuf,
        identity: crate::platform::DirectoryIdentity,
        finish: impl FnOnce(&mut App, Result<(), String>) -> bool + Send + 'static,
    ) -> Result<(), String> {
        self.schedule_pending_worktree_provider_after(
            crate::worktree::ProviderKind::Remove,
            Some((start, path, identity)),
            finish,
        )
    }

    pub(super) fn ready_created_worktree(&self) -> Option<&crate::worktree::CreatedWorktree> {
        match self.ready_worktree_provider.as_ref() {
            Some(crate::worktree::ProviderResult::Created(ready)) => Some(ready),
            _ => None,
        }
    }

    pub(super) fn discard_ready_worktree(&mut self) {
        let Some(ready) = self.ready_worktree_provider.take() else {
            return;
        };
        let crate::worktree::ProviderResult::Created(ready) = ready else {
            return;
        };
        if !ready.worktree_created {
            return;
        }
        let mut cleanup = crate::git::local::worktree_remove_force(&ready.repo, &ready.path);
        if cleanup.is_ok() && ready.branch_created {
            cleanup = crate::git::local::branch_delete_force(&ready.repo, &ready.branch);
        }
        if let Err(error) = cleanup {
            self.show_toast(format!("worktree cleanup failed: {error}"));
        }
    }

    pub(super) fn schedule_pending_worktree(
        &mut self,
        finish: impl FnOnce(&mut App, Result<(), String>) -> bool + Send + 'static,
    ) -> Result<(), String> {
        self.schedule_pending_worktree_provider(crate::worktree::ProviderKind::Create, finish)
    }

    pub(super) fn schedule_pending_worktree_provider(
        &mut self,
        expected: crate::worktree::ProviderKind,
        finish: impl FnOnce(&mut App, Result<(), String>) -> bool + Send + 'static,
    ) -> Result<(), String> {
        self.schedule_pending_worktree_provider_after(expected, None, finish)
    }

    pub(super) fn schedule_pending_worktree_provider_after(
        &mut self,
        expected: crate::worktree::ProviderKind,
        start: Option<(
            std::sync::mpsc::Receiver<()>,
            PathBuf,
            crate::platform::DirectoryIdentity,
        )>,
        finish: impl FnOnce(&mut App, Result<(), String>) -> bool + Send + 'static,
    ) -> Result<(), String> {
        let job = self
            .pending_worktree_provider
            .take()
            .ok_or_else(|| "worktree provider did not prepare a job".to_string())?;
        let kind = job.kind();
        if kind != expected {
            return Err("worktree provider prepared the wrong operation".into());
        }
        self.worktree_provider_inflight = true;
        self.io_jobs
            .submit_parallel(self.app_tx.clone(), move |cancelled| {
                let result = match start {
                    Some((start, path, identity)) => start
                        .recv()
                        .map_err(|_| {
                            "worktree deletion was cancelled before it started".to_string()
                        })
                        .and_then(|_| ensure_worktree_identity(&path, identity))
                        .and_then(|_| job.run(&cancelled)),
                    None => job.run(&cancelled),
                };
                if let Ok(crate::worktree::ProviderResult::Removed(path)) = &result {
                    cleanup_empty_worktree_parent(path);
                }
                Box::new(move |app| {
                    app.worktree_provider_inflight = false;
                    let result = result.and_then(|ready| {
                        let matches = matches!(
                            (&ready, kind),
                            (
                                crate::worktree::ProviderResult::Created(_),
                                crate::worktree::ProviderKind::Create
                            ) | (
                                crate::worktree::ProviderResult::Removed(_),
                                crate::worktree::ProviderKind::Remove
                            )
                        );
                        if !matches {
                            return Err(
                                "worktree provider returned the wrong operation result".into()
                            );
                        }
                        app.ready_worktree_provider = Some(ready);
                        Ok(())
                    });
                    let changed = finish(app, result);
                    // Success closed the held panes; failure keeps them, and
                    // their hints may be saved again as after a Git failure.
                    app.release_resume_removal_hold();
                    app.start_pending_automation_runs(crate::automation::unix_now());
                    changed
                })
            })
            .inspect_err(|_| {
                self.worktree_provider_inflight = false;
            })
            .map_err(str::to_string)
    }

    /// Open the new-worktree branch prompt (`Ctrl+Space G`) for the active workspace,
    /// if it's a git repo (worktrees only make sense inside one).
    pub fn open_worktree_prompt(&mut self) {
        let cwd = self.ws().cwd.clone();
        if crate::git::local::is_repo(&cwd) {
            self.worktree_repo = Some(cwd);
            self.worktree_prompt = Some(String::new());
        }
    }

    /// Keys for the worktree-delete confirm modal: `y`/⏎ deletes, anything else
    /// cancels (mirrors `file_delete_key`).
    pub fn worktree_delete_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                self.confirm_worktree_delete()
            }
            _ => self.worktree_delete = None,
        }
    }

    pub(super) fn other_worktree_paths(&self, workspace_id: &str) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for workspace in &self.workspaces {
            if workspace.id == workspace_id {
                continue;
            }
            paths.push(workspace.cwd.clone());
            for tab in &workspace.tabs {
                for id in tab.layout.leaves() {
                    if let Some(pane) = self.panes.get(&id) {
                        paths.push(pane.cwd.clone());
                    }
                }
            }
        }
        paths
    }

    /// Admit worktree deletion to bounded background IO. Git discovery and
    /// removal can both block for a long time and must not run on the app loop.
    pub(super) fn confirm_worktree_delete(&mut self) {
        let Some(workspace_id) = self.worktree_delete.take() else {
            return;
        };
        let Some(index) = self
            .workspaces
            .iter()
            .position(|workspace| workspace.id == workspace_id)
        else {
            return;
        };
        // Extract owned paths under an immutable borrow, then act (mutable).
        let target = self.workspaces.get(index).and_then(|ws| {
            ws.worktree.as_ref().filter(|m| m.linked).map(|m| {
                // Run git from the repo's main working tree (the common dir's
                // parent), so it never refuses "from inside the worktree".
                let repo = m
                    .common_dir
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| ws.cwd.clone());
                (ws.cwd.clone(), repo, m.directory_identity)
            })
        });
        let Some((path, repo, identity)) = target else {
            self.show_toast("not a worktree");
            return;
        };
        let Some(identity) = identity else {
            self.show_toast("delete failed: could not verify worktree identity");
            return;
        };
        let other_paths = self.other_worktree_paths(&workspace_id);
        if self.worktree_deletes_inflight.contains_key(&workspace_id) {
            self.show_toast("worktree deletion is already pending");
            return;
        }
        self.worktree_deletes_inflight.insert(
            workspace_id.clone(),
            PendingWorktreeDelete::unresolved(path.clone(), identity),
        );
        let id = workspace_id.clone();
        let progress_path = path.clone();
        let result = self.io_jobs.submit_parallel(self.app_tx.clone(), move |_| {
            let checked = PendingWorktreeDelete::capture(path.clone(), identity)
                .ok_or_else(|| "could not resolve worktree path".to_string())
                .and_then(|pending| {
                    ensure_worktree_identity(&path, identity)?;
                    if other_paths.iter().any(|other| {
                        let resolved = std::fs::canonicalize(other).ok();
                        pending.contains(other, resolved.as_deref())
                    }) {
                        Err("close other workspaces for this worktree before deleting".into())
                    } else {
                        Ok(pending)
                    }
                })
                .and_then(|pending| {
                    linked_worktree_branch(&repo, &path).map(|branch| (pending, branch))
                })
                .and_then(|(pending, branch)| {
                    ensure_worktree_identity(&path, identity)?;
                    Ok((pending, branch))
                });
            Box::new(move |app| {
                let checked = checked.map(|(pending, branch)| {
                    if app.worktree_deletes_inflight.contains_key(&id) {
                        app.worktree_deletes_inflight.insert(id.clone(), pending);
                    }
                    branch
                });
                app.continue_worktree_delete(id, repo, path, identity, checked);
                true
            })
        });
        if let Err(error) = result {
            self.finish_worktree_delete(&workspace_id, &progress_path, Err(error.to_string()));
        } else {
            self.show_worktree_delete_progress(&workspace_id, &progress_path);
        }
    }

    pub(super) fn continue_worktree_delete(
        &mut self,
        workspace_id: String,
        repo: PathBuf,
        path: PathBuf,
        identity: crate::platform::DirectoryIdentity,
        checked: Result<Option<String>, String>,
    ) {
        let branch = match checked {
            Ok(branch) => branch,
            Err(error) => {
                self.finish_worktree_delete(&workspace_id, &path, Err(error));
                return;
            }
        };
        let still_target = self.workspaces.iter().any(|ws| {
            ws.id == workspace_id
                && crate::platform::same_path(&ws.cwd, &path)
                && ws.worktree.as_ref().is_some_and(|membership| {
                    membership.linked && membership.directory_identity == Some(identity)
                })
        });
        if !still_target {
            self.finish_worktree_delete(
                &workspace_id,
                &path,
                Err("worktree workspace changed".into()),
            );
            return;
        }
        let Some(pending) = self
            .worktree_deletes_inflight
            .get(&workspace_id)
            .filter(|pending| pending.resolved_path.is_some())
        else {
            self.finish_worktree_delete(
                &workspace_id,
                &path,
                Err("worktree path validation is incomplete".into()),
            );
            return;
        };
        // Opens admitted while the target was being resolved retain canonical
        // paths. Recheck the live set, including panes placed in other workspaces,
        // so an alias discovered late cancels deletion rather than losing files.
        if self
            .other_worktree_paths(&workspace_id)
            .iter()
            .any(|other| pending.contains(other, None))
            || self.workspaces.iter().any(|workspace| {
                workspace.id != workspace_id
                    && workspace
                        .worktree
                        .as_ref()
                        .and_then(|membership| membership.directory_identity)
                        == Some(identity)
            })
        {
            self.finish_worktree_delete(
                &workspace_id,
                &path,
                Err("close other workspaces for this worktree before deleting".into()),
            );
            return;
        }
        let provider = crate::worktree::module_remove_job(
            &self.config.worktree,
            &self.modules,
            &self.module_tokens,
            crate::module::context::build(self, "worktree.provider.remove"),
            crate::worktree::RemoveRequest {
                repo: repo.clone(),
                path: path.clone(),
                branch,
                force: true,
                expected_identity: Some(identity),
            },
        );
        match provider {
            Ok(Some(job)) => {
                if self.worktree_provider_inflight || self.pending_worktree_provider.is_some() {
                    self.finish_worktree_delete(
                        &workspace_id,
                        &path,
                        Err("a worktree provider operation is already pending".into()),
                    );
                    return;
                }
                self.pending_worktree_provider = Some(job);
                let id = workspace_id.clone();
                let rejected_path = path.clone();
                let (start, ready) = std::sync::mpsc::channel();
                let scheduled = self.schedule_pending_worktree_remove_after(
                    ready,
                    path.clone(),
                    identity,
                    move |app, result| {
                        let result = result.and_then(|()| {
                            app.remove_worktree_explicit(&repo, &path, true)
                                .map_err(|error| error.to_string())
                        });
                        app.finish_worktree_delete(&id, &path, result);
                        true
                    },
                );
                if let Err(error) = scheduled {
                    self.finish_worktree_delete(
                        &workspace_id,
                        &rejected_path,
                        Err(error.to_string()),
                    );
                } else {
                    self.close_workspace_when_saved(workspace_id, true, Some(start));
                }
            }
            Ok(None) => {
                let id = workspace_id.clone();
                let completion_path = path.clone();
                let rejected_path = path.clone();
                let (start, ready) = std::sync::mpsc::channel();
                let scheduled = self.io_jobs.submit_parallel(self.app_tx.clone(), move |_| {
                    let result = ready
                        .recv()
                        .map_err(|_| {
                            "worktree deletion was cancelled before it started".to_string()
                        })
                        .and_then(|_| ensure_worktree_identity(&path, identity))
                        .and_then(|_| linked_worktree_branch(&repo, &path))
                        .and_then(|_| ensure_worktree_identity(&path, identity))
                        .and_then(|_| {
                            crate::git::local::worktree_remove_force(&repo, &path)?;
                            if path.exists() {
                                ensure_worktree_identity(&path, identity)?;
                                std::fs::remove_dir_all(&path)
                                    .map_err(|error| error.to_string())?;
                            }
                            cleanup_empty_worktree_parent(&path);
                            Ok(())
                        });
                    Box::new(move |app| {
                        app.finish_worktree_delete(&id, &completion_path, result);
                        true
                    })
                });
                if let Err(error) = scheduled {
                    self.finish_worktree_delete(
                        &workspace_id,
                        &rejected_path,
                        Err(error.to_string()),
                    );
                } else {
                    self.close_workspace_when_saved(workspace_id, true, Some(start));
                }
            }
            Err(error) => {
                self.finish_worktree_delete(&workspace_id, &path, Err(error));
            }
        }
    }

    pub(super) fn delete_progress_key(workspace_id: &str) -> crate::bar::BarWidgetKey {
        crate::bar::BarWidgetKey::new("core", format!("worktree-delete-{workspace_id}"))
    }

    pub(super) fn show_worktree_delete_progress(&mut self, workspace_id: &str, path: &Path) {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("worktree");
        let label = name.chars().take(24).collect::<String>();
        if let Ok(widget) = crate::bar::BarWidget::new(
            Self::delete_progress_key(workspace_id),
            crate::bar::BarRegion::BottomRight,
            vec![crate::bar::BarSegment::text(
                format!("deleting {label}"),
                crate::bar::BarTone::Warning,
            )],
            vec![crate::bar::BarSegment::text(
                "deleting",
                crate::bar::BarTone::Warning,
            )],
            95,
        ) {
            let _ = self.bar.push_widget(widget);
        }
        self.show_toast("deleting worktree…");
    }

    pub(super) fn finish_worktree_delete(
        &mut self,
        workspace_id: &str,
        path: &Path,
        result: Result<(), String>,
    ) {
        use crate::bar::NotificationLevel::{Error, Success};

        self.worktree_deletes_inflight.remove(workspace_id);
        self.bar
            .remove_widget(&Self::delete_progress_key(workspace_id).canonical());
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("worktree");
        let (toast, notification, level, ttl_ms) = match result {
            Ok(()) => (
                "worktree deleted".to_string(),
                format!("{name}: files deleted"),
                Success,
                20_000,
            ),
            Err(error) => (
                format!("delete failed: {error}"),
                format!("{name}: deletion failed: {error}"),
                Error,
                60_000,
            ),
        };
        self.show_toast(toast);
        let _ = self.bar.push_notification(
            crate::bar::NotificationPush {
                owner: None,
                text: backend::bounded_text(&notification, crate::bar::MAX_TEXT_BYTES),
                level,
                ttl_ms,
                action: None,
                value: None,
                dedupe_key: None,
            },
            Instant::now(),
        );
    }

    /// Key handling while the new-worktree prompt is open.
    pub fn handle_worktree_prompt_key(&mut self, key: KeyEvent) {
        if self.worktree_provider_inflight
            && self.worktree_error.as_deref() == Some("creating worktree…")
            && key.code != KeyCode::Esc
        {
            return;
        }
        match key.code {
            KeyCode::Esc => {
                self.worktree_prompt = None;
                self.worktree_repo = None;
                self.worktree_error = None;
            }
            KeyCode::Enter => {
                let branch = self.worktree_prompt.clone().unwrap_or_default();
                if let Some(repo) = self.worktree_repo.clone() {
                    match self.create_worktree(&repo, &branch) {
                        Ok(_) => {
                            // Success: close the prompt; the new workspace is focused.
                            self.worktree_prompt = None;
                            self.worktree_repo = None;
                            self.worktree_error = None;
                        }
                        Err(e) if e == WORKTREE_CREATE_PENDING => {
                            self.worktree_error = Some("creating worktree…".into());
                            let expected_repo = repo.clone();
                            let expected_branch = branch.clone();
                            let scheduled = self.schedule_pending_worktree(move |app, result| {
                                let still_pending =
                                    app.worktree_repo.as_ref().is_some_and(|current| {
                                        crate::platform::same_path(current, &expected_repo)
                                    }) && app.worktree_prompt.as_deref()
                                        == Some(expected_branch.as_str());
                                if !still_pending {
                                    app.discard_ready_worktree();
                                    return true;
                                }
                                match result {
                                    Ok(()) => match app.create_worktree(&repo, &branch) {
                                        Ok(_) => {
                                            app.worktree_prompt = None;
                                            app.worktree_repo = None;
                                            app.worktree_error = None;
                                        }
                                        Err(error) => {
                                            app.discard_ready_worktree();
                                            app.worktree_error = Some(error);
                                        }
                                    },
                                    Err(error) => app.worktree_error = Some(error),
                                }
                                true
                            });
                            if let Err(error) = scheduled {
                                self.worktree_error = Some(error);
                            }
                        }
                        // Failure (branch already checked out, dirty tree, empty
                        // name…): keep the prompt open and show why, so it's never
                        // a silent no-op.
                        Err(e) => self.worktree_error = Some(e),
                    }
                } else {
                    self.worktree_prompt = None;
                }
            }
            KeyCode::Backspace => {
                if let Some(b) = self.worktree_prompt.as_mut() {
                    b.pop();
                }
                self.worktree_error = None;
            }
            KeyCode::Char(c) => {
                if let Some(b) = self.worktree_prompt.as_mut() {
                    b.push(c);
                }
                self.worktree_error = None;
            }
            _ => {}
        }
    }

    /// The workspace menu's "Open Worktree": list every checkout of the repo at
    /// `cwd` (`git worktree list`) in a picker modal. The modal opens at once in
    /// its loading state; the scan runs on the bounded filesystem executor and
    /// lands through [`AppEvent::IoCompleted`] → [`App::apply_worktree_list`].
    /// It must not run on the loop: git stats every checkout to flag prunable
    /// ones, and a sibling checkout can sit on a stale network mount, which
    /// would freeze every attached client for as long as that stat hangs. The
    /// bound also prevents repeated close/reopen gestures from accumulating one
    /// blocked OS thread and git process per attempt.
    pub fn open_worktree_list(&mut self, cwd: &std::path::Path) {
        let generation = self.begin_worktree_list();
        let cwd = cwd.to_path_buf();
        // Snapshot the open workspace roots: the "already open" badge needs a
        // canonicalize per checkout, which is exactly the kind of stat the
        // worker exists to keep off the loop. A workspace opened mid-scan is
        // only missed on the badge — ⏎ re-resolves against live workspaces.
        let open_cwds: Vec<PathBuf> = self.workspaces.iter().map(|w| w.cwd.clone()).collect();
        let accepted = self.io_jobs.submit(self.app_tx.clone(), move || {
            let result = openable_worktrees(&cwd, &open_cwds);
            Box::new(move |app| app.apply_worktree_list(generation, result))
        });
        if let Err(error) = accepted {
            self.apply_worktree_list(generation, Err(error.to_string()));
        }
    }

    /// Establish one loading generation separately from worker admission so
    /// focused tests can apply a deterministic scan without scheduling a
    /// duplicate filesystem job.
    pub(super) fn begin_worktree_list(&mut self) -> u64 {
        self.worktree_open_generation = self.worktree_open_generation.wrapping_add(1);
        let generation = self.worktree_open_generation;
        self.worktree_open = Some(WorktreeOpenList {
            generation,
            loading: true,
            error: None,
            entries: Vec::new(),
            cursor: 0,
        });
        generation
    }

    /// Close the open-worktree list. Bumps the generation so a scan still in
    /// flight for it is discarded on arrival rather than reopening the modal.
    pub fn close_worktree_list(&mut self) {
        self.worktree_open_generation = self.worktree_open_generation.wrapping_add(1);
        self.worktree_open = None;
    }

    /// Fill the open-worktree list with the scan started by
    /// [`App::open_worktree_list`]. A result whose `generation` isn't the one
    /// the current modal waits on (closed, or reopened since) is dropped. An
    /// empty listing closes the modal with a toast, as there's nothing to pick;
    /// a git failure shows in the modal so the user sees what went wrong. The
    /// entries arrive fully resolved; nothing here touches the filesystem.
    pub fn apply_worktree_list(
        &mut self,
        generation: u64,
        result: Result<Vec<WorktreeOpenEntry>, String>,
    ) -> bool {
        if self
            .worktree_open
            .as_ref()
            .is_none_or(|list| list.generation != generation)
        {
            return false;
        }
        let entries = match result {
            Ok(entries) => entries,
            Err(e) => {
                if let Some(list) = self.worktree_open.as_mut() {
                    list.loading = false;
                    list.error = Some(e);
                }
                return true;
            }
        };
        if entries.is_empty() {
            self.close_worktree_list();
            self.show_toast(self.catalog.no_worktrees_found);
            return true;
        }
        if let Some(list) = self.worktree_open.as_mut() {
            list.loading = false;
            list.entries = entries;
            list.cursor = 0;
        }
        true
    }

    /// Keys for the open-worktree list modal: ↑/↓ (or k/j) move, ⏎ opens the
    /// highlighted checkout — focusing the existing workspace when it's already
    /// open, a worktree is one place — esc closes.
    pub fn handle_worktree_open_key(&mut self, key: KeyEvent) {
        let Some(list) = self.worktree_open.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.close_worktree_list(),
            KeyCode::Up | KeyCode::Char('k') => list.cursor = list.cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                list.cursor = (list.cursor + 1).min(list.entries.len().saturating_sub(1));
            }
            // Nothing to pick yet; the rows are still being listed.
            KeyCode::Enter if list.loading => {}
            KeyCode::Enter => {
                let path = list.entries.get(list.cursor).map(|e| e.path.clone());
                self.close_worktree_list();
                if let Some(path) = path {
                    if let Some(idx) = self.workspace_idx_for_path(&path) {
                        self.active_ws = idx;
                    } else {
                        self.create_workspace_at(path);
                    }
                }
            }
            _ => {}
        }
    }

    /// A click on open-worktree list row `i`: highlight it, then open it by the
    /// same path ⏎ takes, so the mouse and the keyboard can't diverge. An index
    /// from a stale frame is ignored rather than opening the wrong checkout.
    pub fn worktree_open_click(&mut self, i: usize) {
        let Some(list) = self.worktree_open.as_mut() else {
            return;
        };
        if i >= list.entries.len() {
            return;
        }
        list.cursor = i;
        self.handle_worktree_open_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    }
}

/// Reject a checkout that replaced the directory shown when deletion was armed.
pub(super) fn ensure_worktree_identity(
    path: &std::path::Path,
    expected: crate::platform::DirectoryIdentity,
) -> Result<(), String> {
    if crate::platform::directory_identity(path) == Some(expected) {
        Ok(())
    } else {
        Err("worktree changed since deletion was confirmed".into())
    }
}

pub(super) fn cleanup_empty_worktree_parent(path: &std::path::Path) {
    if let Some(parent) = path.parent() {
        if parent.starts_with(crate::persist::config_dir().join("worktrees")) {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

/// Resolve an exact, non-main linked worktree before a destructive operation.
/// This shells out to Git and must only be called off-loop from UI actions.
pub(super) fn linked_worktree_branch(
    repo: &std::path::Path,
    path: &std::path::Path,
) -> Result<Option<String>, String> {
    // `repo` is the main entry of the worktree list, possibly a bare repository.
    let worktrees = crate::git::local::repo_worktrees(repo)?;
    let canonical_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    worktrees
        .iter()
        .find(|worktree| {
            !worktree.is_main
                && std::fs::canonicalize(&worktree.path)
                    .map(|candidate| crate::platform::same_path(&candidate, &canonical_path))
                    .unwrap_or(false)
        })
        .map(|worktree| worktree.branch.clone())
        .ok_or_else(|| "worktree removal target is not a linked worktree".into())
}

/// Group linked worktrees under their main checkout for the WORKSPACES list.
/// `nodes[i]` is `(git common dir, is-linked-worktree)`. Returns `(index,
/// is_member)` in draw order: a root (main checkout / non-repo node) followed
/// immediately by every linked worktree that shares its common dir. Two passes
/// so a worktree nests under its main checkout when open (pass 0 seeds groups at
/// roots only), and pass 1 still emits an orphan worktree whose checkout is not.
pub(super) fn group_worktrees(nodes: &[(Option<&std::path::Path>, bool)]) -> Vec<(usize, bool)> {
    let n = nodes.len();
    let mut out = Vec::with_capacity(n);
    let mut placed = vec![false; n];
    for pass in 0..2 {
        for i in 0..n {
            if placed[i] || (pass == 0 && nodes[i].1) {
                continue;
            }
            placed[i] = true;
            out.push((i, false));
            if let Some(dir) = nodes[i].0 {
                for (j, node) in nodes.iter().enumerate() {
                    if j != i && !placed[j] && node.1 && node.0 == Some(dir) {
                        placed[j] = true;
                        out.push((j, true));
                    }
                }
            }
        }
    }
    out
}

/// The checkouts of the repo at `cwd` a user can open as a workspace: every
/// entry of `git worktree list` except bare ones (no working files) and
/// prunable leftovers whose folder is already gone, each flagged `open` when
/// one of `open_cwds` (the workspace roots) is the same checkout. Runs git,
/// a stat and a canonicalize per entry, so callers on the app loop hand it to
/// a worker thread.
pub(super) fn openable_worktrees(
    cwd: &std::path::Path,
    open_cwds: &[PathBuf],
) -> Result<Vec<WorktreeOpenEntry>, String> {
    let wts = crate::git::local::worktrees(cwd)?;
    Ok(wts
        .into_iter()
        .filter(|w| !w.bare && w.path.is_dir())
        .map(|w| WorktreeOpenEntry {
            open: checkout_idx_in(&w.path, open_cwds.iter().map(PathBuf::as_path)).is_some(),
            path: w.path,
            branch: w.branch,
            head: w.head,
            is_main: w.is_main,
        })
        .collect())
}

/// The position in `cwds` of the folder that is the same checkout as `path`,
/// if any. Both sides are canonicalized so a symlinked cwd (macOS `/tmp`)
/// still matches, and the final comparison is [`crate::platform::same_path`]
/// so spelling variance (Windows case, separators, the `\\?\` prefix) can't
/// read as "not open" when canonicalization falls back to the raw path
/// (docs/43 WIN-6). Stats every path it's given: keep it off the app loop
/// unless the paths are the user's own pick.
pub(super) fn checkout_idx_in<'a>(
    path: &std::path::Path,
    cwds: impl IntoIterator<Item = &'a std::path::Path>,
) -> Option<usize> {
    let canon = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let target = canon(path);
    cwds.into_iter()
        .position(|cwd| crate::platform::same_path(&canon(cwd), &target))
}

/// `~/.luvus/worktrees/<repo>/` — the folder that holds all of `repo`'s luvus
/// worktrees. Nested under the **main** worktree's name so every checkout of one
/// repo groups under a single folder (same rule `create_worktree` uses).
pub(super) fn worktrees_dir_for(repo: &std::path::Path) -> PathBuf {
    let repo_name = crate::git::local::worktrees(repo)
        .ok()
        .and_then(|wts| {
            wts.into_iter()
                .find(|w| w.is_main)
                .map(|w| ws_name(&w.path))
        })
        .unwrap_or_else(|| ws_name(repo));
    persist::config_dir().join("worktrees").join(repo_name)
}

/// Worktree grouping for a workspace at `cwd` (docs/18 WT): its git common dir, if
/// `cwd` is inside a repo. Workspaces that share one group together in the sidebar.
pub(crate) fn worktree_membership(cwd: &std::path::Path) -> Option<crate::git::WorktreeMembership> {
    worktree_membership_probe(cwd, false).0
}

pub(super) fn worktree_membership_probe(
    cwd: &Path,
    resolve_without_git: bool,
) -> (Option<crate::git::WorktreeMembership>, Option<PathBuf>) {
    let common_dir = crate::git::local::common_dir(cwd);
    let resolved = (common_dir.is_some() || resolve_without_git)
        .then(|| std::fs::canonicalize(cwd).ok())
        .flatten();
    let membership = common_dir.map(|common_dir| {
        // A *linked* worktree's common dir lives in the repo's main working tree,
        // so it is never inside this checkout's own folder. `common_dir` is
        // already canonical; canonicalize `cwd` too or a symlinked path (macOS
        // `/tmp` → `/private/tmp`) reads as linked when it is the main tree.
        let real = resolved.as_deref().unwrap_or(cwd);
        let linked = !common_dir.starts_with(real);
        crate::git::WorktreeMembership {
            common_dir,
            directory_identity: crate::platform::directory_identity(real),
            linked,
        }
    });
    (membership, resolved)
}
