//! inotify backend. Linux watches one folder at a time, so this adds a watch
//! for every folder Git can see and skips the ones it ignores. A repository
//! too large for the per-user watch limit falls back to timed scans.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{classify, Relevance, Shared, Spec, WatchStatus};

/// Most folders one watch may cover. Past this, timed scans are cheaper.
const MAX_WATCHES: usize = 16_384;
/// How often a folder walk checks whether the watch was dropped.
const STOP_CHECK_EVERY: usize = 256;
const WATCH_MASK: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MODIFY
    | libc::IN_CLOSE_WRITE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_ATTRIB
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF
    | libc::IN_ONLYDIR;

/// Dropping this closes the pipe's write end, which wakes the watch thread.
pub(super) struct Stop {
    _write: OwnedFd,
}

pub(super) fn spawn(root: PathBuf, shared: Arc<Shared>) -> Option<Stop> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: `fds` has room for both pipe ends.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return None;
    }
    // SAFETY: `pipe2` returned two new descriptors that nothing else owns.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    std::thread::Builder::new()
        .name("luvus-repo-watch".to_string())
        .spawn(move || {
            if let Some(status) = run(&root, &shared, &read) {
                shared.set_status(status);
            }
        })
        .ok()?;
    Some(Stop { _write: write })
}

/// How a step ended when it did not simply finish.
enum Halt {
    /// The app dropped the watch.
    Stopped,
    /// The watch cannot keep up; timed scans take over.
    Failed,
}

/// Watch until stopped. Returns the status to report when the loop ends on
/// its own, or `None` when the app stopped it or the status is already set.
fn run(root: &Path, shared: &Shared, stop: &OwnedFd) -> Option<WatchStatus> {
    let Ok((spec, listed)) = super::resolve_spec(root, shared) else {
        return Some(WatchStatus::Failed);
    };
    let Some(mut watcher) = Inotify::new(spec) else {
        return Some(WatchStatus::Failed);
    };
    let roots = watcher.spec.roots.clone();
    for dir in &roots {
        match watcher.add_tree(dir, shared, stop) {
            Ok(()) => {}
            Err(Halt::Stopped) => return None,
            Err(Halt::Failed) => return Some(WatchStatus::Failed),
        }
        let Some(wd) = watcher.wd_of(dir) else {
            if dir.is_dir() {
                // It exists but cannot be watched: timed scans take over.
                return Some(WatchStatus::Failed);
            }
            // The checkout moved during setup. Whatever is at its path
            // now needs a fresh watch.
            shared.go_stale();
            return None;
        };
        watcher.root_watches.insert(wd);
    }
    shared.activate(&watcher.spec.git_cwd, &listed);
    let mut buffer = EventBuffer([0; 64 * 1024]);
    loop {
        let mut polls = [
            libc::pollfd {
                fd: watcher.fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stop.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `polls` holds two valid descriptors.
        let ready = unsafe { libc::poll(polls.as_mut_ptr(), 2, -1) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Some(WatchStatus::Failed);
        }
        if polls[1].revents != 0 {
            return None;
        }
        if polls[0].revents & libc::POLLIN != 0 {
            match watcher.read_events(&mut buffer.0, shared, stop) {
                Ok(()) => {}
                Err(Halt::Stopped) => return None,
                Err(Halt::Failed) => return Some(WatchStatus::Failed),
            }
        }
    }
}

#[repr(C, align(8))]
struct EventBuffer([u8; 64 * 1024]);

/// One decoded inotify event.
struct Event {
    wd: i32,
    mask: u32,
    path: Option<PathBuf>,
}

struct Inotify {
    fd: OwnedFd,
    spec: Spec,
    folders: HashMap<i32, PathBuf>,
    /// Watches on the watched roots themselves. Losing one means the
    /// checkout moved or was deleted, so the watch must start again.
    root_watches: HashSet<i32>,
}

impl Inotify {
    fn new(spec: Spec) -> Option<Self> {
        // SAFETY: plain syscall; a negative result is an error.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        Some(Self {
            // SAFETY: `fd` is a new descriptor that nothing else owns.
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
            spec,
            folders: HashMap::new(),
            root_watches: HashSet::new(),
        })
    }

    fn wd_of(&self, dir: &Path) -> Option<i32> {
        self.folders
            .iter()
            .find(|(_, path)| path.as_path() == dir)
            .map(|(wd, _)| *wd)
    }

    /// Watch `dir` and every folder below it that Git does not ignore.
    fn add_tree(&mut self, dir: &Path, shared: &Shared, stop: &OwnedFd) -> Result<(), Halt> {
        let mut pending = vec![dir.to_path_buf()];
        let mut walked = 0usize;
        while let Some(dir) = pending.pop() {
            walked += 1;
            if walked.is_multiple_of(STOP_CHECK_EVERY) && stopped(stop) {
                return Err(Halt::Stopped);
            }
            if classify(&self.spec, &shared.skips(), &dir) == Relevance::Ignore {
                continue;
            }
            self.add_watch(&dir)?;
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(error) if gone(&error) => continue,
                // Its folders could not be listed, so they would go unseen.
                Err(_) => return Err(Halt::Failed),
            };
            for entry in entries.flatten() {
                // `file_type` does not follow links, so a link to a folder
                // outside the repository is never walked.
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    pending.push(entry.path());
                }
            }
        }
        Ok(())
    }

    fn add_watch(&mut self, dir: &Path) -> Result<(), Halt> {
        if self.folders.len() >= MAX_WATCHES {
            return Err(Halt::Failed);
        }
        let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
            return Ok(());
        };
        // SAFETY: `path` is NUL-terminated and outlives the call.
        let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), path.as_ptr(), WATCH_MASK) };
        if wd < 0 {
            let error = std::io::Error::last_os_error();
            return if gone(&error) {
                // It vanished since it was listed.
                Ok(())
            } else {
                // Out of watches or memory, or a folder that exists but cannot
                // be watched, such as one without read permission. Changes
                // inside it would go unseen, so timed scans take over.
                Err(Halt::Failed)
            };
        }
        // The same folder seen again (after a move) keeps its watch number.
        self.folders.insert(wd, dir.to_path_buf());
        Ok(())
    }

    /// Stop watching a folder that moved away, and every folder below it.
    /// Their watches would report later changes under the old path, even
    /// when the folder moved into an ignored place. A move to a visible
    /// place adds it again under its new path.
    fn remove_tree(&mut self, dir: &Path) {
        let gone: Vec<i32> = self
            .folders
            .iter()
            .filter(|(_, path)| path.starts_with(dir))
            .map(|(wd, _)| *wd)
            .collect();
        for wd in gone {
            // SAFETY: plain syscall on this watch's own descriptor.
            unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), wd) };
            self.folders.remove(&wd);
        }
    }

    /// Read and act on every queued event, one buffer at a time, checking
    /// between buffers whether the app dropped the watch.
    fn read_events(
        &mut self,
        buffer: &mut [u8],
        shared: &Shared,
        stop: &OwnedFd,
    ) -> Result<(), Halt> {
        loop {
            if stopped(stop) {
                return Err(Halt::Stopped);
            }
            // SAFETY: `buffer` is valid for its full length.
            let read = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                )
            };
            if read < 0 {
                return match std::io::Error::last_os_error().kind() {
                    std::io::ErrorKind::WouldBlock => Ok(()),
                    std::io::ErrorKind::Interrupted => continue,
                    _ => Err(Halt::Failed),
                };
            }
            if read == 0 {
                return Ok(());
            }
            let events = self.decode(&buffer[..read as usize]);
            self.handle_events(events, shared, stop)?;
        }
    }

    /// Decode one buffer into events with full paths.
    fn decode(&self, bytes: &[u8]) -> Vec<Event> {
        let header = std::mem::size_of::<libc::inotify_event>();
        let mut events = Vec::new();
        let mut offset = 0;
        while offset + header <= bytes.len() {
            // SAFETY: the bounds check above covers one header; it may not
            // be aligned within the slice, so read it unaligned.
            let event: libc::inotify_event =
                unsafe { std::ptr::read_unaligned(bytes[offset..].as_ptr().cast()) };
            let name_start = offset + header;
            let name_end = name_start.saturating_add(event.len as usize);
            if name_end > bytes.len() {
                break;
            }
            offset = name_end;
            let name = &bytes[name_start..name_end];
            let name = &name[..name
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(name.len())];
            let path = self.folders.get(&event.wd).map(|dir| {
                if name.is_empty() {
                    dir.clone()
                } else {
                    dir.join(OsStr::from_bytes(name))
                }
            });
            events.push(Event {
                wd: event.wd,
                mask: event.mask,
                path,
            });
        }
        events
    }

    fn handle_events(
        &mut self,
        events: Vec<Event>,
        shared: &Shared,
        stop: &OwnedFd,
    ) -> Result<(), Halt> {
        let appeared = libc::IN_CREATE | libc::IN_MOVED_TO;
        let new_folders: Vec<PathBuf> = events
            .iter()
            .filter(|event| event.mask & libc::IN_ISDIR != 0 && event.mask & appeared != 0)
            .filter_map(|event| event.path.clone())
            .collect();
        let index_changed = events.iter().any(|event| {
            event
                .path
                .as_ref()
                .is_some_and(|path| self.spec.touches_index(path))
        });
        // Drop the watches of folders that moved away before adding any, so
        // two folders that swap places in one batch both stay watched.
        for event in &events {
            if event.mask & libc::IN_ISDIR != 0 && event.mask & libc::IN_MOVED_FROM != 0 {
                if let Some(path) = &event.path {
                    self.remove_tree(path);
                }
            }
        }
        // Ask Git about new folders first, so a first `target/` is skipped
        // before any watch is added inside it.
        let reopened = shared.prepare_batch(&self.spec, &new_folders, index_changed);
        for dir in reopened {
            // A skipped folder now holds tracked files: watch their folders.
            self.add_tree(&dir, shared, stop)?;
        }
        for event in events {
            if event.mask & libc::IN_Q_OVERFLOW != 0 {
                // Events were lost, and new folders may be unwatched.
                shared.go_stale();
                continue;
            }
            let lost_root = self.root_watches.contains(&event.wd)
                && event.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_IGNORED) != 0;
            if event.mask & libc::IN_IGNORED != 0 {
                self.folders.remove(&event.wd);
            }
            if lost_root {
                // The checkout moved or was deleted. Whatever is at its path
                // now needs a fresh watch.
                self.root_watches.remove(&event.wd);
                shared.go_stale();
                continue;
            }
            if event.mask & libc::IN_IGNORED != 0 {
                continue;
            }
            let Some(path) = event.path else {
                continue;
            };
            if event.mask & libc::IN_ISDIR != 0 && event.mask & appeared != 0 {
                self.add_tree(&path, shared, stop)?;
            }
            shared.handle(&self.spec, &path);
        }
        Ok(())
    }
}

/// Whether a failed call means the folder is no longer there.
fn gone(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOENT) | Some(libc::ENOTDIR)
    )
}

/// Whether the app dropped the watch: its pipe end was closed.
fn stopped(stop: &OwnedFd) -> bool {
    let mut poll = libc::pollfd {
        fd: stop.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid descriptor, no wait.
    let ready = unsafe { libc::poll(&mut poll, 1, 0) };
    ready > 0
}
