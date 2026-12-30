//! Native change notifications for the active repository (docs/88).
//!
//! FILES and DIFF read the Git status only after something in the repository
//! changed. macOS uses FSEvents, Windows `ReadDirectoryChangesW`, and Linux
//! inotify. Other systems, and any watch that cannot start or later fails,
//! keep the timed scans. A watch only learns that a path changed: it never
//! reads file contents, and event paths are never run or opened.

// Systems without a backend only use `RepoWatch::start`, which returns
// `None`. The shared pieces stay compiled so their tests run everywhere.
#![cfg_attr(
    not(any(target_os = "linux", target_os = "macos", windows)),
    allow(dead_code)
)]

use std::collections::{BTreeSet, HashSet};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(test)]
mod tests;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as backend;
#[cfg(target_os = "macos")]
use macos as backend;
#[cfg(windows)]
use windows as backend;
#[cfg(windows)]
use windows::folder_identity;

/// The most output one `git ls-files` listing may return. Past it the list
/// is dropped, which only means fewer events are skipped.
const IGNORED_LIST_CAP: usize = 4 * 1024 * 1024;
/// The most new folders one event batch asks Git about. Past it the rest
/// count as visible, which only costs scans.
const NEW_FOLDER_CHECKS: usize = 1024;

/// What the app knows about a watch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatchStatus {
    /// Setup is still running on the watch thread.
    Starting,
    /// Changes are being reported.
    Active,
    /// The watch could not start or stopped working. Use timed scans.
    Failed,
    /// Ignore rules changed, events were lost, or a watched folder went
    /// away, so the watch must be started again.
    Stale,
}

impl WatchStatus {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Active,
            2 => Self::Failed,
            3 => Self::Stale,
            _ => Self::Starting,
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            Self::Starting => 0,
            Self::Active => 1,
            Self::Failed => 2,
            Self::Stale => 3,
        }
    }
}

/// What a watch skips: folders Git ignores, except tracked files inside
/// them. Paths are relative to the worktree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Skips {
    /// Folders Git ignores, such as `target/`. Starts from Git's list and
    /// grows as ignored folders appear.
    folders: HashSet<PathBuf>,
    /// Tracked files that ignore rules match, as after `git add -f`, and
    /// every folder above them. Git still reports these, so they are never
    /// skipped.
    tracked: HashSet<PathBuf>,
}

impl Skips {
    /// Whether events at this worktree-relative path are skipped.
    fn skips(&self, relative: &Path) -> bool {
        !self.tracked.contains(relative) && self.under_folder(relative)
    }

    /// Whether a worktree-relative path is an ignored folder or inside one.
    fn under_folder(&self, relative: &Path) -> bool {
        !self.folders.is_empty()
            && relative
                .ancestors()
                .take_while(|dir| !dir.as_os_str().is_empty())
                .any(|dir| self.folders.contains(dir))
    }

    /// The outermost ignored folder that holds this path, if any.
    fn outermost_folder(&self, relative: &Path) -> Option<PathBuf> {
        relative
            .ancestors()
            .take_while(|dir| !dir.as_os_str().is_empty())
            .filter(|dir| self.folders.contains(*dir))
            .last()
            .map(Path::to_path_buf)
    }
}

/// State shared between the app and the watch thread.
pub(crate) struct Shared {
    status: AtomicU8,
    changed: AtomicBool,
    notify: Box<dyn Fn() + Send + Sync>,
    skips: Mutex<Skips>,
    /// Files outside the watched folders that change what Git ignores, with
    /// their modification times when the watch started (`None` when one did
    /// not exist). The app compares these stamps.
    outside: Mutex<Vec<(PathBuf, Option<SystemTime>)>>,
    /// The worktree's top-level folder and what identified it when the
    /// watch started. Watches follow a folder, not its path, so a checkout
    /// moved away and replaced at the same path has another identity.
    top: Mutex<Option<(PathBuf, (u64, u64))>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Shared {
    fn new(notify: Box<dyn Fn() + Send + Sync>) -> Self {
        Self {
            status: AtomicU8::new(WatchStatus::Starting.as_u8()),
            changed: AtomicBool::new(false),
            notify,
            skips: Mutex::new(Skips::default()),
            outside: Mutex::new(Vec::new()),
            top: Mutex::new(None),
        }
    }

    fn status(&self) -> WatchStatus {
        WatchStatus::from_u8(self.status.load(Ordering::Acquire))
    }

    fn set_status(&self, status: WatchStatus) {
        self.status.store(status.as_u8(), Ordering::Release);
    }

    /// Record a relevant change. The app is woken once, then not again until
    /// it takes the change, so a burst of events costs one wake-up.
    fn signal(&self) {
        if !self.changed.swap(true, Ordering::AcqRel) {
            (self.notify)();
        }
    }

    fn take_change(&self) -> bool {
        self.changed.swap(false, Ordering::AcqRel)
    }

    fn skips(&self) -> MutexGuard<'_, Skips> {
        lock(&self.skips)
    }

    /// Act on one event path.
    fn handle(&self, spec: &Spec, path: &Path) {
        let relevance = classify(spec, &self.skips(), path);
        match relevance {
            Relevance::Ignore => {}
            Relevance::Change => self.signal(),
            Relevance::IgnoreRules => self.go_stale(),
        }
    }

    /// The watch stopped working. Report it once, so the app rescans
    /// anything the watch already saw and timed scans take over.
    fn fail(&self) {
        self.set_status(WatchStatus::Failed);
        self.signal();
    }

    /// The watch no longer matches the repository: changes were lost, ignore
    /// rules changed, or a watched folder went away. The app scans, then
    /// starts a fresh watch.
    fn go_stale(&self) {
        self.set_status(WatchStatus::Stale);
        self.signal();
    }

    /// Bring the skip list up to date before a batch of events is handled.
    /// Ask Git about the folders that appeared in it (`appeared`). When the
    /// batch added a skipped folder or touched the index, also ask which
    /// tracked files sit in skipped folders. Returns skipped folders that
    /// now hold tracked files, which a backend that watches folder by
    /// folder must add.
    fn prepare_batch(
        &self,
        spec: &Spec,
        appeared: &[PathBuf],
        index_changed: bool,
    ) -> Vec<PathBuf> {
        let added = self.note_new_folders(spec, appeared);
        let has_folders = !self.skips().folders.is_empty();
        if has_folders && (added || index_changed) {
            self.refresh_tracked(spec)
        } else {
            Vec::new()
        }
    }

    /// Ask Git which of these newly created folders it ignores, in one call,
    /// and skip those from now on. Returns whether any was added.
    fn note_new_folders(&self, spec: &Spec, folders: &[PathBuf]) -> bool {
        let candidates: BTreeSet<String> = {
            let skips = self.skips();
            folders
                .iter()
                .filter(|dir| !spec.git_dirs.iter().any(|git_dir| dir.starts_with(git_dir)))
                .filter_map(|dir| dir.strip_prefix(&spec.top).ok())
                .filter(|relative| !relative.as_os_str().is_empty())
                .filter(|relative| !skips.under_folder(relative))
                .filter_map(git_relative)
                .take(NEW_FOLDER_CHECKS)
                .collect()
        };
        let found = git_check_ignore(&spec.git_cwd, &candidates);
        if found.is_empty() {
            return false;
        }
        let mut skips = self.skips();
        for relative in found {
            skips
                .folders
                .insert(join_git_path(Path::new(""), &relative));
        }
        true
    }

    /// List the tracked files that ignore rules match, so they stop being
    /// skipped. This catches `git add -f`, and a checkout that created a
    /// folder before its index entry. Returns skipped folders that hold a
    /// newly listed file.
    fn refresh_tracked(&self, spec: &Spec) -> Vec<PathBuf> {
        let tracked = tracked_ignored(&spec.git_cwd);
        let mut skips = self.skips();
        let reopened: BTreeSet<PathBuf> = match tracked {
            Some(tracked) => {
                let reopened = tracked
                    .iter()
                    .filter(|path| !skips.tracked.contains(*path))
                    .filter_map(|path| skips.outermost_folder(path))
                    .collect();
                skips.tracked = tracked;
                reopened
            }
            // Git cannot say which tracked files sit in skipped folders, so
            // skip nothing. That only costs scans.
            None => std::mem::take(&mut skips.folders).into_iter().collect(),
        };
        drop(skips);
        reopened
            .into_iter()
            .map(|relative| spec.top.join(relative))
            .collect()
    }

    /// Whether a file outside the repository that changes what Git ignores
    /// was created, edited or removed since the watch started.
    fn outside_changed(&self) -> bool {
        lock(&self.outside)
            .iter()
            .any(|(path, stamp)| modified(path) != *stamp)
    }

    /// Whether the worktree's folder was moved away and replaced, or is
    /// gone. One file-status read.
    fn top_replaced(&self) -> bool {
        let top = lock(&self.top);
        let Some((path, identity)) = top.as_ref() else {
            return false;
        };
        folder_identity(path) != Some(*identity)
    }

    /// The watch is armed. Ignore rules read before that may have changed
    /// unseen in between, so list them again: if they differ, the watch
    /// goes stale. Otherwise it becomes active, unless an event already
    /// made it stale. Either way the app rescans once, catching anything
    /// that changed while the watch was starting.
    fn activate(&self, git_cwd: &Path, listed: &Skips) {
        if list_skips(git_cwd) != *listed {
            return self.go_stale();
        }
        let _ = self.status.compare_exchange(
            WatchStatus::Starting.as_u8(),
            WatchStatus::Active.as_u8(),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        self.signal();
    }
}

/// What one watch covers, resolved on the watch thread.
#[derive(Debug, Default)]
pub(crate) struct Spec {
    /// The worktree's top-level folder, resolved.
    top: PathBuf,
    /// Where Git commands run: the top-level folder as Git spelled it.
    git_cwd: PathBuf,
    /// Folders watched recursively: the worktree, plus Git folders outside it.
    roots: Vec<PathBuf>,
    /// The worktree's own Git folder and the shared one. Often the same.
    git_dirs: Vec<PathBuf>,
}

impl Spec {
    /// Whether this event path is the worktree's index, which `git add`,
    /// commits and checkouts rewrite.
    fn touches_index(&self, path: &Path) -> bool {
        file_name(path) == Some("index")
            && self
                .git_dirs
                .first()
                .is_some_and(|git_dir| path.parent() == Some(git_dir.as_path()))
    }
}

/// What an event at a path means for the Git status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Relevance {
    /// Git status cannot change: object storage, logs, locks, ignored folders.
    Ignore,
    /// Git status may have changed.
    Change,
    /// An ignore file or the repository's config changed, so the skip list
    /// is out of date.
    IgnoreRules,
}

/// Classify one event path. Anything this cannot place counts as a change,
/// so a doubt costs one extra scan rather than a missed update.
pub(crate) fn classify(spec: &Spec, skips: &Skips, path: &Path) -> Relevance {
    for git_dir in &spec.git_dirs {
        let Ok(rest) = path.strip_prefix(git_dir) else {
            continue;
        };
        let mut parts = rest.components().map(|part| match part {
            Component::Normal(name) => name.to_str(),
            _ => None,
        });
        let (first, second, third) = (parts.next(), parts.next(), parts.next());
        if matches!(
            first,
            Some(Some(
                "objects" | "logs" | "lfs" | "hooks" | "fsmonitor--daemon" | "rr-cache"
            ))
        ) {
            return Relevance::Ignore;
        }
        if first == Some(Some("info")) && second == Some(Some("exclude")) && third.is_none() {
            return Relevance::IgnoreRules;
        }
        // The repository's config can name another global ignore file.
        if matches!(first, Some(Some("config" | "config.worktree"))) && second.is_none() {
            return Relevance::IgnoreRules;
        }
        if file_name(path).is_some_and(|name| name.ends_with(".lock")) {
            return Relevance::Ignore;
        }
        return Relevance::Change;
    }
    // Inside an ignored folder Git sees only tracked files, not even an
    // ignore file, so check this first.
    if let Ok(relative) = path.strip_prefix(&spec.top) {
        if skips.skips(relative) {
            return Relevance::Ignore;
        }
    }
    if file_name(path) == Some(".gitignore") {
        return Relevance::IgnoreRules;
    }
    Relevance::Change
}

fn file_name(path: &Path) -> Option<&str> {
    path.file_name().and_then(|name| name.to_str())
}

/// A worktree-relative path in Git's `/` spelling, if it is UTF-8.
fn git_relative(relative: &Path) -> Option<String> {
    let parts: Option<Vec<&str>> = relative
        .components()
        .map(|part| match part {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect();
    Some(parts?.join("/"))
}

/// Ask Git what to watch for the repository whose top-level folder is
/// `root`, and fill `shared` with what to skip. Also returns the skip list
/// as listed, to compare once the watch is armed.
fn resolve_spec(root: &Path, shared: &Shared) -> Result<(Spec, Skips), String> {
    let args: Vec<OsString> = [
        "rev-parse",
        "--show-toplevel",
        "--absolute-git-dir",
        "--git-common-dir",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    let out = super::git::run_git_bytes(root, &args, 64 * 1024)?;
    let out = String::from_utf8(out).map_err(|_| "Git paths are not UTF-8".to_string())?;
    let mut lines = out.lines();
    let (Some(top), Some(git_dir), Some(common)) = (lines.next(), lines.next(), lines.next())
    else {
        return Err("unexpected rev-parse output".to_string());
    };
    let git_cwd = PathBuf::from(top);
    let top = real_path(&git_cwd);
    let git_dir = real_path(Path::new(git_dir));
    let common = real_path(&top.join(common));
    let mut git_dirs = vec![git_dir];
    if !git_dirs.contains(&common) {
        git_dirs.push(common);
    }
    let mut roots = vec![top.clone()];
    for dir in &git_dirs {
        if !dir.starts_with(&top) && !roots.iter().any(|root| dir.starts_with(root)) {
            roots.push(dir.clone());
        }
    }
    *lock(&shared.top) = folder_identity(&top).map(|identity| (top.clone(), identity));
    // Stamp the files outside the repository before listing, so an edit
    // made in between still counts as a change.
    *lock(&shared.outside) = outside_files(&git_cwd)
        .into_iter()
        .map(|path| {
            let stamp = modified(&path);
            (path, stamp)
        })
        .collect();
    let listed = list_skips(&git_cwd);
    *shared.skips() = listed.clone();
    let spec = Spec {
        top,
        git_cwd,
        roots,
        git_dirs,
    };
    Ok((spec, listed))
}

/// What to skip, from Git: the folders it ignores and the tracked files
/// inside them. Any failure skips nothing, which only costs scans.
fn list_skips(git_cwd: &Path) -> Skips {
    let folders = ignored_folders(git_cwd);
    if folders.is_empty() {
        return Skips::default();
    }
    let Some(tracked) = tracked_ignored(git_cwd) else {
        return Skips::default();
    };
    Skips { folders, tracked }
}

/// Folders Git ignores, such as `target/` or `node_modules/`, relative to
/// the worktree. Git stops at each ignored folder, so this lists folders,
/// not every file inside them. Git also lists a folder whose files all
/// happen to be ignored, such as `logs/` under `*.log`, though a new file
/// there would show. So `git check-ignore` confirms each folder.
fn ignored_folders(git_cwd: &Path) -> HashSet<PathBuf> {
    let args: Vec<OsString> = [
        "ls-files",
        "--others",
        "--ignored",
        "--exclude-standard",
        "--directory",
        "--full-name",
        "-z",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    let Ok(out) = super::git::run_git_bytes(git_cwd, &args, IGNORED_LIST_CAP) else {
        return HashSet::new();
    };
    let listed: BTreeSet<String> = out
        .split(|byte| *byte == 0)
        .filter_map(|record| record.strip_suffix(b"/"))
        .filter_map(|record| std::str::from_utf8(record).ok())
        .map(str::to_string)
        .collect();
    git_check_ignore(git_cwd, &listed)
        .iter()
        .map(|record| join_git_path(Path::new(""), record))
        .collect()
}

/// Tracked files that ignore rules match, with every folder above them,
/// relative to the worktree. `None` when Git cannot say.
fn tracked_ignored(git_cwd: &Path) -> Option<HashSet<PathBuf>> {
    let args: Vec<OsString> = [
        "ls-files",
        "--cached",
        "--ignored",
        "--exclude-standard",
        "--full-name",
        "-z",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    let out = super::git::run_git_bytes(git_cwd, &args, IGNORED_LIST_CAP).ok()?;
    let mut tracked = HashSet::new();
    for record in out
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
    {
        let path = join_git_path(Path::new(""), std::str::from_utf8(record).ok()?);
        for dir in path
            .ancestors()
            .take_while(|dir| !dir.as_os_str().is_empty())
        {
            if !tracked.insert(dir.to_path_buf()) {
                // Its folders are already listed.
                break;
            }
        }
    }
    Some(tracked)
}

/// Files outside the repository that can change what Git ignores: the
/// global ignore file (`core.excludesFile`, or its default under the XDG
/// config folder) and the global Git config files that may name it.
fn outside_files(git_cwd: &Path) -> Vec<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| home.as_ref().map(|home| home.join(".config")));
    let mut files = Vec::new();
    let args: Vec<OsString> = ["config", "--path", "core.excludesFile"]
        .iter()
        .map(OsString::from)
        .collect();
    let configured = super::git::run_git_bytes(git_cwd, &args, 64 * 1024)
        .ok()
        .map(|out| String::from_utf8_lossy(&out).trim().to_string())
        .filter(|configured| !configured.is_empty());
    match configured {
        Some(configured) => files.push(git_cwd.join(configured)),
        None => files.extend(config.as_ref().map(|dir| dir.join("git").join("ignore"))),
    }
    // The global config files may not exist yet, so Git does not list them.
    match std::env::var_os("GIT_CONFIG_GLOBAL") {
        Some(global) => files.push(PathBuf::from(global)),
        None => files.extend(home.as_ref().map(|home| home.join(".gitconfig"))),
    }
    files.extend(config.map(|dir| dir.join("git").join("config")));
    for file in config_files(git_cwd, home.as_deref()) {
        if !files.contains(&file) {
            files.push(file);
        }
    }
    files
}

/// Every config file Git reads for this repository, including those it
/// loads through `include.path` and `includeIf`, plus the files those
/// entries name, which may be empty or not exist yet.
fn config_files(git_cwd: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let args: Vec<OsString> = ["config", "--list", "--show-origin", "-z"]
        .iter()
        .map(OsString::from)
        .collect();
    let Ok(out) = super::git::run_git_bytes(git_cwd, &args, 1024 * 1024) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = Vec::new();
    // Each entry is its origin, then its key and value split by a newline.
    let mut records = out.split(|byte| *byte == 0);
    while let (Some(origin), Some(entry)) = (records.next(), records.next()) {
        let Some(origin) = std::str::from_utf8(origin)
            .ok()
            .and_then(|origin| origin.strip_prefix("file:"))
        else {
            continue;
        };
        // The repository's own config is named relative to `git_cwd`.
        let origin = git_cwd.join(origin);
        let entry = String::from_utf8_lossy(entry);
        let (key, value) = entry.split_once('\n').unwrap_or((&entry, ""));
        let key = key.to_ascii_lowercase();
        if key == "include.path" || (key.starts_with("includeif.") && key.ends_with(".path")) {
            let target = match value.strip_prefix("~/") {
                Some(rest) => home.map(|home| home.join(rest)),
                None => origin.parent().map(|dir| dir.join(value)),
            };
            files.extend(target.filter(|target| !files.contains(target)));
        }
        if !files.contains(&origin) {
            files.push(origin);
        }
    }
    files
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
}

/// What tells one folder from another at the same path: its device and
/// inode number.
#[cfg(unix)]
fn folder_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(any(unix, windows)))]
fn folder_identity(_path: &Path) -> Option<(u64, u64)> {
    None
}

/// The `/`-separated paths, relative to `git_cwd`, that Git ignores. One
/// `git check-ignore` call answers the whole batch. Any failure answers
/// "none", which only costs scans.
fn git_check_ignore(git_cwd: &Path, relative: &BTreeSet<String>) -> Vec<String> {
    if relative.is_empty() {
        return Vec::new();
    }
    let mut command = Command::new("git");
    command
        .args([
            "--no-pager",
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "check-ignore",
            "--stdin",
            "-z",
        ])
        .current_dir(git_cwd)
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::platform::no_window(&mut command);
    let Ok(mut child) = command.spawn() else {
        return Vec::new();
    };
    let mut input = Vec::new();
    for path in relative {
        input.extend_from_slice(path.as_bytes());
        input.push(0);
    }
    // Write on another thread so a full output pipe can never block the
    // input side, then read every answer here.
    let writer = child.stdin.take().map(|mut stdin| {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        })
    });
    let mut out = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        let cap = relative.iter().map(|path| path.len() + 1).sum::<usize>() as u64;
        let _ = stdout.take(cap).read_to_end(&mut out);
    }
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    let _ = child.wait();
    out.split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
        .filter_map(|record| std::str::from_utf8(record).ok())
        .filter(|record| relative.contains(*record))
        .map(str::to_string)
        .collect()
}

/// Join a `/`-separated Git path one part at a time. On Windows `top` is a
/// `\\?\` path, where `/` is not a separator.
fn join_git_path(top: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .filter(|part| !part.is_empty())
        .fold(top.to_path_buf(), |path, part| path.join(part))
}

fn real_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// A native watch on one repository. Dropping it stops the watch.
pub(crate) struct RepoWatch {
    root: PathBuf,
    shared: Arc<Shared>,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    _stop: Option<backend::Stop>,
}

impl RepoWatch {
    /// Start watching the repository whose top-level folder is `root`. Setup
    /// runs on the watch's own thread; `status` reports when it is active.
    /// `notify` runs on that thread after a relevant change. Returns `None`
    /// where this system has no native watcher or no thread could start.
    pub(crate) fn start(
        root: PathBuf,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Option<RepoWatch> {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            let shared = Arc::new(Shared::new(Box::new(notify)));
            let stop = backend::spawn(root.clone(), Arc::clone(&shared))?;
            Some(RepoWatch {
                root,
                shared,
                _stop: Some(stop),
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = (root, notify);
            None
        }
    }

    /// The repository's top-level folder, as the app asked for it.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn status(&self) -> WatchStatus {
        self.shared.status()
    }

    /// Whether a relevant change arrived since the last call.
    pub(crate) fn take_change(&self) -> bool {
        self.shared.take_change()
    }

    /// Whether events for any of these `/`-separated, worktree-relative
    /// paths are skipped. A changed file there means the skip list is out of
    /// date.
    pub(crate) fn skips_any<'a>(&self, relative: impl IntoIterator<Item = &'a str>) -> bool {
        let skips = self.shared.skips();
        relative
            .into_iter()
            .any(|path| skips.skips(&join_git_path(Path::new(""), path)))
    }

    /// Check, on pane activity, what the watch cannot see: the files outside
    /// the repository that change what Git ignores (one file-time read
    /// each), and whether the checkout was moved away and replaced (one
    /// file-status read). When either changed, the watch goes stale and this
    /// returns `true`, so the caller scans and a fresh watch starts.
    pub(crate) fn out_of_date(&self) -> bool {
        if self.shared.status() != WatchStatus::Active
            || !(self.shared.outside_changed() || self.shared.top_replaced())
        {
            return false;
        }
        self.shared.set_status(WatchStatus::Stale);
        true
    }

    /// A watch with no thread, for app tests.
    #[cfg(test)]
    pub(crate) fn for_test(root: PathBuf, status: WatchStatus, changed: bool) -> RepoWatch {
        let shared = Arc::new(Shared::new(Box::new(|| {})));
        shared.set_status(status);
        shared.changed.store(changed, Ordering::Release);
        RepoWatch {
            root,
            shared,
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            _stop: None,
        }
    }

    /// Mark a worktree-relative folder as ignored, for app tests.
    #[cfg(test)]
    pub(crate) fn skip_for_test(&self, relative: &str) {
        self.shared
            .skips()
            .folders
            .insert(join_git_path(Path::new(""), relative));
    }
}
