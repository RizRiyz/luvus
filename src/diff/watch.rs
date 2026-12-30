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

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;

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

/// What the app knows about a watch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatchStatus {
    /// Setup is still running on the watch thread.
    Starting,
    /// Changes are being reported.
    Active,
    /// The watch could not start or stopped working. Use timed scans.
    Failed,
    /// Ignore rules changed, so the watch must be started again.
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
}

impl Shared {
    fn new(notify: Box<dyn Fn() + Send + Sync>) -> Self {
        Self {
            status: AtomicU8::new(WatchStatus::Starting.as_u8()),
            changed: AtomicBool::new(false),
            notify,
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

    /// Act on one event path.
    fn handle(&self, spec: &Spec, path: &Path) {
        match classify(spec, path) {
            Relevance::Ignore => {}
            Relevance::Change => self.signal(),
            Relevance::IgnoreRules => {
                self.set_status(WatchStatus::Stale);
                self.signal();
            }
        }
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
    /// The worktree's top-level folder.
    top: PathBuf,
    /// Folders watched recursively: the worktree, plus Git folders outside it.
    roots: Vec<PathBuf>,
    /// The worktree's own Git folder and the shared one. Often the same.
    git_dirs: Vec<PathBuf>,
    /// Folders Git ignores, as absolute paths.
    ignored: HashSet<PathBuf>,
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

/// Classify one event path. Anything this cannot place counts as a change,
/// so a doubt costs one extra scan rather than a missed update.
pub(crate) fn classify(spec: &Spec, path: &Path) -> Relevance {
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
    if !spec.ignored.is_empty()
        && path
            .ancestors()
            .take_while(|dir| *dir != spec.top.as_path())
            .any(|dir| spec.ignored.contains(dir))
    {
        return Relevance::Ignore;
    }
    if file_name(path) == Some(".gitignore") {
        return Relevance::IgnoreRules;
    }
    Relevance::Change
}

fn file_name(path: &Path) -> Option<&str> {
    path.file_name().and_then(|name| name.to_str())
}

/// Ask Git what to watch for the repository at `root`.
fn resolve_spec(root: &Path) -> Result<Spec, String> {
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
    let top = real_path(Path::new(top));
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
    let ignored = ignored_folders(&top);
    Ok(Spec {
        top,
        roots,
        git_dirs,
        ignored,
    })
}

/// Folders Git ignores, such as `target/` or `node_modules/`. Git stops at
/// each ignored folder, so this lists folders, not every file inside them.
fn ignored_folders(top: &Path) -> HashSet<PathBuf> {
    let args: Vec<OsString> = [
        "ls-files",
        "--others",
        "--ignored",
        "--exclude-standard",
        "--directory",
        "-z",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    let Ok(out) = super::git::run_git_bytes(top, &args, IGNORED_LIST_CAP) else {
        return HashSet::new();
    };
    out.split(|byte| *byte == 0)
        .filter_map(|record| record.strip_suffix(b"/"))
        .filter_map(|record| std::str::from_utf8(record).ok())
        .map(|record| join_git_path(top, record))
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
}
