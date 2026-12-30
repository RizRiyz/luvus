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

/// The most output `git ls-files` may return when listing ignored folders.
/// Past it the list is dropped, which only means fewer events are skipped.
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

/// State shared between the app and the watch thread.
pub(crate) struct Shared {
    status: AtomicU8,
    changed: AtomicBool,
    notify: Box<dyn Fn() + Send + Sync>,
    /// Folders Git ignores, relative to the worktree. Starts from Git's list
    /// and grows as ignored folders such as a first `target/` appear.
    ignored: Mutex<HashSet<PathBuf>>,
    /// The global ignore file and its modification time when the watch
    /// started (`None` when it did not exist). It usually lives outside the
    /// watched folders, so the app compares this stamp instead.
    excludes: Mutex<Option<(PathBuf, Option<SystemTime>)>>,
}

impl Shared {
    fn new(notify: Box<dyn Fn() + Send + Sync>) -> Self {
        Self {
            status: AtomicU8::new(WatchStatus::Starting.as_u8()),
            changed: AtomicBool::new(false),
            notify,
            ignored: Mutex::new(HashSet::new()),
            excludes: Mutex::new(None),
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

    fn ignored(&self) -> MutexGuard<'_, HashSet<PathBuf>> {
        self.ignored
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Act on one event path.
    fn handle(&self, spec: &Spec, path: &Path) {
        let relevance = classify(spec, &self.ignored(), path);
        match relevance {
            Relevance::Ignore => {}
            Relevance::Change => self.signal(),
            Relevance::IgnoreRules => self.go_stale(),
        }
    }

    /// The watch no longer matches the repository: changes were lost, ignore
    /// rules changed, or a watched folder went away. The app scans, then
    /// starts a fresh watch.
    fn go_stale(&self) {
        self.set_status(WatchStatus::Stale);
        self.signal();
    }

    /// Ask Git which of these newly created folders it ignores, in one call,
    /// and skip those from now on. Call it before handling the batch the
    /// folders came in, so the files written into them are skipped too.
    fn note_new_folders(&self, spec: &Spec, folders: &[PathBuf]) {
        let candidates: BTreeSet<String> = {
            let ignored = self.ignored();
            folders
                .iter()
                .filter(|dir| !spec.git_dirs.iter().any(|git_dir| dir.starts_with(git_dir)))
                .filter_map(|dir| dir.strip_prefix(&spec.top).ok())
                .filter(|relative| !relative.as_os_str().is_empty())
                .filter(|relative| !under_ignored(&ignored, relative))
                .filter_map(git_relative)
                .take(NEW_FOLDER_CHECKS)
                .collect()
        };
        if candidates.is_empty() {
            return;
        }
        let found = git_check_ignore(&spec.git_cwd, &candidates);
        if found.is_empty() {
            return;
        }
        let mut ignored = self.ignored();
        for relative in found {
            ignored.insert(join_git_path(Path::new(""), &relative));
        }
    }

    /// Whether the global ignore file changed since the watch started.
    fn excludes_changed(&self) -> bool {
        let excludes = self
            .excludes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some((path, stamp)) = excludes.as_ref() else {
            return false;
        };
        modified(path) != *stamp
    }

    /// The watch is ready. Report one change so the app rescans once and
    /// catches anything that changed while the watch was starting.
    fn activate(&self) {
        self.set_status(WatchStatus::Active);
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

/// What an event at a path means for the Git status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Relevance {
    /// Git status cannot change: object storage, logs, locks, ignored folders.
    Ignore,
    /// Git status may have changed.
    Change,
    /// An ignore file changed, so the ignored-folder list is out of date.
    IgnoreRules,
}

/// Classify one event path. `ignored` holds worktree-relative folders.
/// Anything this cannot place counts as a change, so a doubt costs one
/// extra scan rather than a missed update.
pub(crate) fn classify(spec: &Spec, ignored: &HashSet<PathBuf>, path: &Path) -> Relevance {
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
        if file_name(path).is_some_and(|name| name.ends_with(".lock")) {
            return Relevance::Ignore;
        }
        return Relevance::Change;
    }
    // Inside an ignored folder nothing is visible to Git, not even an
    // ignore file, so check this first.
    if let Ok(relative) = path.strip_prefix(&spec.top) {
        if under_ignored(ignored, relative) {
            return Relevance::Ignore;
        }
    }
    if file_name(path) == Some(".gitignore") {
        return Relevance::IgnoreRules;
    }
    Relevance::Change
}

/// Whether a worktree-relative path is an ignored folder or inside one.
fn under_ignored(ignored: &HashSet<PathBuf>, relative: &Path) -> bool {
    !ignored.is_empty()
        && relative
            .ancestors()
            .take_while(|dir| !dir.as_os_str().is_empty())
            .any(|dir| ignored.contains(dir))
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
/// `root`, and fill `shared` with what to skip.
fn resolve_spec(root: &Path, shared: &Shared) -> Result<Spec, String> {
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
    // Stamp the global ignore file before listing ignored folders, so an
    // edit made in between is still seen as a change.
    if let Some(path) = global_excludes_file(&git_cwd) {
        let stamp = modified(&path);
        *shared
            .excludes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((path, stamp));
    }
    *shared.ignored() = ignored_folders(&git_cwd);
    Ok(Spec {
        top,
        git_cwd,
        roots,
        git_dirs,
    })
}

/// Folders Git ignores, such as `target/` or `node_modules/`, relative to
/// the worktree. Git stops at each ignored folder, so this lists folders,
/// not every file inside them.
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
    out.split(|byte| *byte == 0)
        .filter_map(|record| record.strip_suffix(b"/"))
        .filter_map(|record| std::str::from_utf8(record).ok())
        .map(|record| join_git_path(Path::new(""), record))
        .collect()
}

/// The global ignore file Git reads: `core.excludesFile`, or its default
/// under the XDG config folder.
fn global_excludes_file(git_cwd: &Path) -> Option<PathBuf> {
    let args: Vec<OsString> = ["config", "--path", "core.excludesFile"]
        .iter()
        .map(OsString::from)
        .collect();
    if let Ok(out) = super::git::run_git_bytes(git_cwd, &args, 64 * 1024) {
        let configured = String::from_utf8_lossy(&out).trim().to_string();
        if !configured.is_empty() {
            return Some(git_cwd.join(configured));
        }
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|home| PathBuf::from(home).join(".config"))
        })?;
    Some(config.join("git").join("ignore"))
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
}

/// The `/`-separated paths, relative to `git_cwd`, that Git ignores. One
/// `git check-ignore` call answers the whole batch. Any failure answers
/// "none", which only costs scans.
fn git_check_ignore(git_cwd: &Path, relative: &BTreeSet<String>) -> Vec<String> {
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

    /// Whether events for this `/`-separated, worktree-relative path are
    /// skipped because the watch thinks Git ignores its folder. A changed
    /// file there, such as one force-added with `git add -f`, means the
    /// skip list is out of date.
    pub(crate) fn skips(&self, relative: &str) -> bool {
        under_ignored(
            &self.shared.ignored(),
            &join_git_path(Path::new(""), relative),
        )
    }

    /// Check the global ignore file, which is usually outside the watched
    /// folders: one file-time read. When it changed, the watch goes stale
    /// and this returns `true`, so the caller scans and a fresh watch
    /// starts with the new rules.
    pub(crate) fn global_ignore_changed(&self) -> bool {
        if self.shared.status() != WatchStatus::Active || !self.shared.excludes_changed() {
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
            .ignored()
            .insert(join_git_path(Path::new(""), relative));
    }
}
