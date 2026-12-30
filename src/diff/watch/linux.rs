//! inotify backend. Linux watches one folder at a time, so this adds a watch
//! for every folder Git can see and skips the ones it ignores. A repository
//! too large for the per-user watch limit falls back to timed scans.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{classify, Relevance, Shared, Spec, WatchStatus};

/// Most folders one watch may cover. Past this, timed scans are cheaper.
const MAX_WATCHES: usize = 16_384;
/// How often the first walk checks whether the watch was dropped.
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
            let status = run(&root, &shared, &read);
            if let Some(status) = status {
                shared.set_status(status);
            }
        })
        .ok()?;
    Some(Stop { _write: write })
}

/// Watch until stopped. Returns the status to report when the loop ends on
/// its own, or `None` when the app stopped it.
fn run(root: &Path, shared: &Shared, stop: &OwnedFd) -> Option<WatchStatus> {
    let Ok(spec) = super::resolve_spec(root) else {
        return Some(WatchStatus::Failed);
    };
    let Some(mut watcher) = Inotify::new(spec) else {
        return Some(WatchStatus::Failed);
    };
    let roots = watcher.spec.roots.clone();
    for dir in &roots {
        match watcher.add_tree(dir, Some(stop)) {
            Walk::Done => {}
            Walk::Stopped => return None,
            Walk::Full => return Some(WatchStatus::Failed),
        }
    }
    shared.activate();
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
        if polls[0].revents & libc::POLLIN != 0 && !watcher.read_events(&mut buffer.0, shared) {
            return Some(WatchStatus::Failed);
        }
    }
}

#[repr(C, align(8))]
struct EventBuffer([u8; 64 * 1024]);

enum Walk {
    Done,
    Stopped,
    Full,
}

struct Inotify {
    fd: OwnedFd,
    spec: Spec,
    folders: HashMap<i32, PathBuf>,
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
        })
    }

    /// Watch `dir` and every folder below it that Git does not ignore.
    fn add_tree(&mut self, dir: &Path, stop: Option<&OwnedFd>) -> Walk {
        let mut pending = vec![dir.to_path_buf()];
        let mut walked = 0usize;
        while let Some(dir) = pending.pop() {
            walked += 1;
            if walked.is_multiple_of(STOP_CHECK_EVERY) && stop.is_some_and(stopped) {
                return Walk::Stopped;
            }
            if classify(&self.spec, &dir) == Relevance::Ignore {
                continue;
            }
            match self.add_watch(&dir) {
                Ok(()) => {}
                Err(Full) => return Walk::Full,
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                // `file_type` does not follow links, so a link to a folder
                // outside the repository is never walked.
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    pending.push(entry.path());
                }
            }
        }
        Walk::Done
    }

    fn add_watch(&mut self, dir: &Path) -> Result<(), Full> {
        if self.folders.len() >= MAX_WATCHES {
            return Err(Full);
        }
        let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
            return Ok(());
        };
        // SAFETY: `path` is NUL-terminated and outlives the call.
        let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), path.as_ptr(), WATCH_MASK) };
        if wd < 0 {
            return match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ENOSPC) | Some(libc::ENOMEM) => Err(Full),
                // A folder that vanished or cannot be read is skipped.
                _ => Ok(()),
            };
        }
        // The same folder seen again (after a move) keeps its watch number.
        self.folders.insert(wd, dir.to_path_buf());
        Ok(())
    }

    /// Read and act on every queued event. Returns `false` if the watch
    /// cannot keep up and timed scans must take over.
    fn read_events(&mut self, buffer: &mut [u8], shared: &Shared) -> bool {
        loop {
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
                    std::io::ErrorKind::WouldBlock => true,
                    std::io::ErrorKind::Interrupted => continue,
                    _ => false,
                };
            }
            if read == 0 {
                return true;
            }
            if !self.handle_events(&buffer[..read as usize], shared) {
                return false;
            }
        }
    }

    fn handle_events(&mut self, bytes: &[u8], shared: &Shared) -> bool {
        let header = std::mem::size_of::<libc::inotify_event>();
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
            if event.mask & libc::IN_Q_OVERFLOW != 0 {
                // Events were lost, and new folders may be unwatched.
                shared.set_status(WatchStatus::Stale);
                shared.signal();
                continue;
            }
            if event.mask & libc::IN_IGNORED != 0 {
                self.folders.remove(&event.wd);
                continue;
            }
            let Some(dir) = self.folders.get(&event.wd) else {
                continue;
            };
            let name = &bytes[name_start..name_end];
            let name = &name[..name
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(name.len())];
            let path = if name.is_empty() {
                dir.clone()
            } else {
                dir.join(OsStr::from_bytes(name))
            };
            if event.mask & libc::IN_ISDIR != 0
                && event.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0
                && matches!(self.add_tree(&path, None), Walk::Full)
            {
                return false;
            }
            shared.handle(&self.spec, &path);
        }
        true
    }
}

struct Full;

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
