//! `ReadDirectoryChangesW` backend. One request covers each watched folder
//! and everything below it.

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_NOTIFY_ENUM_DIR, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, GetFileInformationByHandle, ReadDirectoryChangesW, BY_HANDLE_FILE_INFORMATION,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, INFINITE,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use super::{classify, Relevance, Shared, Spec, WatchStatus};

/// `FILE_NOTIFY_INFORMATION` actions for an entry that appeared.
const FILE_ACTION_ADDED: u32 = 1;
const FILE_ACTION_RENAMED_NEW_NAME: u32 = 5;

/// 64 KiB, the largest buffer a network share accepts.
const BUFFER_WORDS: usize = 16 * 1024;
const NOTIFY_FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
    | FILE_NOTIFY_CHANGE_DIR_NAME
    | FILE_NOTIFY_CHANGE_ATTRIBUTES
    | FILE_NOTIFY_CHANGE_SIZE
    | FILE_NOTIFY_CHANGE_LAST_WRITE
    | FILE_NOTIFY_CHANGE_CREATION;

/// An owned kernel handle, closed on drop.
struct Handle(HANDLE);

// SAFETY: a kernel handle may be used from any thread.
unsafe impl Send for Handle {}
// SAFETY: as above; the operations used here are thread-safe.
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is valid and owned by this value.
        unsafe { CloseHandle(self.0) };
    }
}

fn new_event() -> Option<Handle> {
    // SAFETY: an unnamed, manual-reset event that starts clear.
    let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    (!event.is_null()).then_some(Handle(event))
}

/// Dropping this sets the stop event. The watch thread then cancels its
/// requests and exits. Both sides share the event, so it stays open until
/// neither needs it.
pub(super) struct Stop {
    event: Arc<Handle>,
}

impl Drop for Stop {
    fn drop(&mut self) {
        // SAFETY: the event is still open: this value holds a reference.
        unsafe { SetEvent(self.event.0) };
    }
}

pub(super) fn spawn(root: PathBuf, shared: Arc<Shared>) -> Option<Stop> {
    let event = Arc::new(new_event()?);
    let stop = Arc::clone(&event);
    std::thread::Builder::new()
        .name("luvus-repo-watch".to_string())
        .spawn(move || {
            if let Some(status) = run(&root, &shared, &stop) {
                shared.set_status(status);
            }
        })
        .ok()?;
    Some(Stop { event })
}

/// Watch until stopped. Returns the status to report when the loop ends on
/// its own, or `None` when the app stopped it.
fn run(root: &Path, shared: &Shared, stop: &Handle) -> Option<WatchStatus> {
    let Ok((spec, listed)) = super::resolve_spec(root, shared) else {
        return Some(WatchStatus::Failed);
    };
    let mut folders = Vec::with_capacity(spec.roots.len());
    for dir in &spec.roots {
        let Some(mut folder) = Folder::open(dir) else {
            return Some(WatchStatus::Failed);
        };
        if !folder.request() {
            return Some(WatchStatus::Failed);
        }
        folders.push(folder);
    }
    shared.activate(&spec.git_cwd, &listed);
    let mut waits: Vec<HANDLE> = Vec::with_capacity(folders.len() + 1);
    loop {
        waits.clear();
        waits.push(stop.0);
        waits.extend(folders.iter().map(|folder| folder.event.0));
        // SAFETY: every handle in `waits` is open for the whole call.
        let result =
            unsafe { WaitForMultipleObjects(waits.len() as u32, waits.as_ptr(), 0, INFINITE) };
        let index = result.wrapping_sub(WAIT_OBJECT_0) as usize;
        if index == 0 {
            return None;
        }
        // Anything outside the folder range, such as `WAIT_FAILED`, ends here.
        let Some(folder) = index.checked_sub(1).and_then(|at| folders.get_mut(at)) else {
            return Some(WatchStatus::Failed);
        };
        let Some(bytes) = folder.finish() else {
            return Some(WatchStatus::Failed);
        };
        if bytes == 0 {
            // The buffer overflowed and changes were lost, possibly to an
            // ignore file.
            shared.go_stale();
        } else {
            let mut events = Vec::new();
            each_record(
                &folder.root,
                folder.bytes(bytes as usize),
                |action, path| {
                    events.push((action, path));
                },
            );
            handle_batch(&spec, shared, &events);
        }
        if !folder.request() {
            return Some(WatchStatus::Failed);
        }
    }
}

/// One watched folder with its request state. The OVERLAPPED block and the
/// buffer are boxed, so they keep their address while a request is pending.
struct Folder {
    root: PathBuf,
    handle: Handle,
    event: Handle,
    overlapped: Box<OVERLAPPED>,
    buffer: Box<[u32; BUFFER_WORDS]>,
    pending: bool,
}

impl Folder {
    fn open(root: &Path) -> Option<Folder> {
        let wide: Vec<u16> = root
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is NUL-terminated; the other arguments are plain
        // values. Backup semantics are required to open a folder.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return None;
        }
        let handle = Handle(handle);
        let event = new_event()?;
        let mut overlapped: Box<OVERLAPPED> = Box::default();
        overlapped.hEvent = event.0;
        Some(Folder {
            root: root.to_path_buf(),
            handle,
            event,
            overlapped,
            buffer: Box::new([0; BUFFER_WORDS]),
            pending: false,
        })
    }

    /// Ask for the next batch of changes.
    fn request(&mut self) -> bool {
        // SAFETY: the event is open.
        unsafe { ResetEvent(self.event.0) };
        // Only written if the call completes at once; the real count comes
        // from `GetOverlappedResult`.
        let mut immediate = 0u32;
        // SAFETY: the buffer and OVERLAPPED block are boxed and stay alive
        // until the request completes: `Drop` cancels and waits for it.
        let ok = unsafe {
            ReadDirectoryChangesW(
                self.handle.0,
                self.buffer.as_mut_ptr().cast(),
                (BUFFER_WORDS * std::mem::size_of::<u32>()) as u32,
                1,
                NOTIFY_FILTER,
                &mut immediate,
                &mut *self.overlapped,
                None,
            )
        };
        self.pending = ok != 0;
        self.pending
    }

    /// Collect a completed request: the byte count, or `None` if it failed.
    /// Zero means changes were lost, so the caller rescans.
    fn finish(&mut self) -> Option<u32> {
        let mut bytes = 0u32;
        // SAFETY: the request signalled its event, so it is complete.
        let ok = unsafe { GetOverlappedResult(self.handle.0, &*self.overlapped, &mut bytes, 0) };
        self.pending = false;
        if ok != 0 {
            return Some(bytes);
        }
        // SAFETY: plain call, right after the failure it describes.
        (unsafe { GetLastError() } == ERROR_NOTIFY_ENUM_DIR).then_some(0)
    }

    /// The first `len` bytes of the buffer.
    fn bytes(&self, len: usize) -> &[u8] {
        let len = len.min(BUFFER_WORDS * std::mem::size_of::<u32>());
        // SAFETY: the buffer is plain initialized memory of at least `len`
        // bytes, and `u8` has no alignment requirement.
        unsafe { std::slice::from_raw_parts(self.buffer.as_ptr().cast(), len) }
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        if self.pending {
            let mut bytes = 0u32;
            // SAFETY: cancel the request, then wait until the kernel is done
            // with the buffer and OVERLAPPED block before they are freed.
            unsafe {
                CancelIoEx(self.handle.0, &*self.overlapped);
                GetOverlappedResult(self.handle.0, &*self.overlapped, &mut bytes, 1);
            }
        }
    }
}

/// Ask Git about folders that appeared in this batch, then act on every
/// path. Only added entries that are not already skipped are checked for
/// being a folder, so build output inside `target/` costs nothing here.
fn handle_batch(spec: &Spec, shared: &Shared, events: &[(u32, PathBuf)]) {
    let new_folders: Vec<PathBuf> = events
        .iter()
        .filter(|(action, _)| matches!(*action, FILE_ACTION_ADDED | FILE_ACTION_RENAMED_NEW_NAME))
        .filter(|(_, path)| classify(spec, &shared.skips(), path) != Relevance::Ignore)
        .filter(|(_, path)| std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()))
        .map(|(_, path)| path.clone())
        .collect();
    let index_changed = events.iter().any(|(_, path)| spec.touches_index(path));
    // Every folder below a root is already watched, so no folder needs
    // adding here.
    let _ = shared.prepare_batch(spec, &new_folders, index_changed);
    for (_, path) in events {
        shared.handle(spec, path);
    }
}

/// Call `f` with the action and full path of each
/// `FILE_NOTIFY_INFORMATION` record.
fn each_record(root: &Path, bytes: &[u8], mut f: impl FnMut(u32, PathBuf)) {
    let word = |at: usize| -> Option<usize> {
        let raw: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
        Some(u32::from_ne_bytes(raw) as usize)
    };
    let mut offset = 0usize;
    loop {
        let (Some(next), Some(action), Some(name_len)) =
            (word(offset), word(offset + 4), word(offset + 8))
        else {
            return;
        };
        let start = offset + 12;
        let Some(name) = bytes.get(start..start.saturating_add(name_len)) else {
            return;
        };
        let units: Vec<u16> = name
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_ne_bytes(*pair))
            .collect();
        f(action as u32, root.join(OsString::from_wide(&units)));
        if next == 0 {
            return;
        }
        offset = offset.saturating_add(next);
    }
}

/// What tells one folder from another at the same path: its volume and file
/// index. A watched checkout can be renamed while its handle stays open,
/// and that handle then reports nothing for a new folder at the old path.
pub(super) fn folder_identity(path: &Path) -> Option<(u64, u64)> {
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is NUL-terminated; the other arguments are plain
    // values. Backup semantics are required to open a folder.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return None;
    }
    let handle = Handle(handle);
    // SAFETY: a plain struct of integers, filled in by the call below.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open and `info` is valid for writing.
    if unsafe { GetFileInformationByHandle(handle.0, &mut info) } == 0 {
        return None;
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Some((u64::from(info.dwVolumeSerialNumber), index))
}
