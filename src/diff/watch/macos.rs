//! FSEvents backend. One stream covers each watched folder and everything
//! below it, and macOS itself groups bursts of changes.

use std::ffi::{c_char, c_void, CStr, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr;
use std::sync::mpsc;
use std::sync::Arc;

use super::{Shared, Spec, WatchStatus};

type CFIndex = isize;
type CFAllocatorRef = *const c_void;
type CFArrayRef = *const c_void;
type CFStringRef = *const c_void;
type FSEventStreamRef = *mut c_void;
type DispatchQueue = *mut c_void;

#[repr(C)]
struct CFArrayCallBacks {
    version: CFIndex,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
    equal: *const c_void,
}

#[repr(C)]
struct FSEventStreamContext {
    version: CFIndex,
    info: *mut c_void,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
}

type FSEventStreamCallback = extern "C" fn(
    stream: *const c_void,
    info: *mut c_void,
    count: usize,
    paths: *mut c_void,
    flags: *const u32,
    ids: *const u64,
);

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFTypeArrayCallBacks: CFArrayCallBacks;
    fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        num_bytes: CFIndex,
        encoding: u32,
        is_external_representation: u8,
    ) -> CFStringRef;
    fn CFArrayCreate(
        alloc: CFAllocatorRef,
        values: *const *const c_void,
        num_values: CFIndex,
        callbacks: *const CFArrayCallBacks,
    ) -> CFArrayRef;
    fn CFRelease(object: *const c_void);
}

#[link(name = "CoreServices", kind = "framework")]
extern "C" {
    fn FSEventStreamCreate(
        alloc: CFAllocatorRef,
        callback: FSEventStreamCallback,
        context: *const FSEventStreamContext,
        paths: CFArrayRef,
        since_when: u64,
        latency: f64,
        flags: u32,
    ) -> FSEventStreamRef;
    fn FSEventStreamSetDispatchQueue(stream: FSEventStreamRef, queue: DispatchQueue);
    fn FSEventStreamStart(stream: FSEventStreamRef) -> u8;
    fn FSEventStreamStop(stream: FSEventStreamRef);
    fn FSEventStreamInvalidate(stream: FSEventStreamRef);
    fn FSEventStreamRelease(stream: FSEventStreamRef);
}

// libdispatch is part of libSystem, which every macOS program links.
extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> DispatchQueue;
    fn dispatch_sync_f(
        queue: DispatchQueue,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
    fn dispatch_release(object: *mut c_void);
}

const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
/// `kFSEventStreamEventIdSinceNow`: report only changes from now on.
const SINCE_NOW: u64 = u64::MAX;
/// How long macOS may group changes before reporting them.
const LATENCY_SECONDS: f64 = 0.3;
const CREATE_FLAG_NO_DEFER: u32 = 0x02;
/// Report `RootChanged` when a watched folder, or a folder above it, is
/// moved or deleted.
const CREATE_FLAG_WATCH_ROOT: u32 = 0x04;
const CREATE_FLAG_FILE_EVENTS: u32 = 0x10;
/// Events were dropped or merged, or a watched folder moved: rescan.
const EVENT_FLAGS_RESCAN: u32 = 0x01 | 0x02 | 0x04 | 0x20;
/// `ItemCreated` or `ItemRenamed`: something appeared at this path.
const EVENT_FLAGS_APPEARED: u32 = 0x100 | 0x800;
/// `ItemIsDir`.
const EVENT_FLAG_IS_DIR: u32 = 0x0002_0000;

/// Dropping this wakes the watch thread, which then stops the stream.
pub(super) struct Stop {
    _sender: mpsc::Sender<()>,
}

pub(super) fn spawn(root: PathBuf, shared: Arc<Shared>) -> Option<Stop> {
    let (stop, stopped) = mpsc::channel::<()>();
    std::thread::Builder::new()
        .name("luvus-repo-watch".to_string())
        .spawn(move || {
            let (spec, listed) = match super::resolve_spec(&root, &shared) {
                Ok(resolved) => resolved,
                Err(_) => return shared.set_status(WatchStatus::Failed),
            };
            if matches!(stopped.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                return;
            }
            let git_cwd = spec.git_cwd.clone();
            let Some(stream) = Stream::start(spec, Arc::clone(&shared)) else {
                return shared.set_status(WatchStatus::Failed);
            };
            shared.activate(&git_cwd, &listed);
            // Block until the app drops the watch.
            let _ = stopped.recv();
            drop(stream);
        })
        .ok()?;
    Some(Stop { _sender: stop })
}

/// What the FSEvents callback reads. It lives until the stream is stopped
/// and its queue has finished every callback.
struct Context {
    spec: Spec,
    shared: Arc<Shared>,
}

struct Stream {
    stream: FSEventStreamRef,
    queue: DispatchQueue,
    context: *mut Context,
}

impl Stream {
    fn start(spec: Spec, shared: Arc<Shared>) -> Option<Stream> {
        let paths = path_array(&spec.roots)?;
        let context = Box::into_raw(Box::new(Context { spec, shared }));
        let stream_context = FSEventStreamContext {
            version: 0,
            info: context.cast(),
            retain: ptr::null(),
            release: ptr::null(),
            copy_description: ptr::null(),
        };
        // SAFETY: `paths` is a valid CFArray of CFStrings. FSEvents copies the
        // context struct; `info` stays valid until `Drop` frees it, after the
        // stream is invalidated and its queue drained.
        let stream = unsafe {
            FSEventStreamCreate(
                ptr::null(),
                on_events,
                &stream_context,
                paths,
                SINCE_NOW,
                LATENCY_SECONDS,
                CREATE_FLAG_FILE_EVENTS | CREATE_FLAG_NO_DEFER | CREATE_FLAG_WATCH_ROOT,
            )
        };
        // SAFETY: the stream retains the array if it needs it.
        unsafe { CFRelease(paths) };
        if stream.is_null() {
            // SAFETY: no stream exists, so nothing else holds the context.
            drop(unsafe { Box::from_raw(context) });
            return None;
        }
        // SAFETY: a NULL attribute creates a serial queue.
        let queue = unsafe { dispatch_queue_create(c"luvus.repo-watch".as_ptr(), ptr::null()) };
        if queue.is_null() {
            // SAFETY: the stream was never started, so no callback can run.
            unsafe { FSEventStreamRelease(stream) };
            drop(unsafe { Box::from_raw(context) });
            return None;
        }
        // SAFETY: `stream` and `queue` are valid; the stream is not started.
        unsafe { FSEventStreamSetDispatchQueue(stream, queue) };
        // SAFETY: as above.
        if unsafe { FSEventStreamStart(stream) } == 0 {
            // SAFETY: a stream that failed to start delivers no callbacks.
            unsafe {
                FSEventStreamInvalidate(stream);
                FSEventStreamRelease(stream);
                dispatch_release(queue);
                drop(Box::from_raw(context));
            }
            return None;
        }
        Some(Stream {
            stream,
            queue,
            context,
        })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: `stream` and `queue` came from `start`. After invalidation
        // no new callback is queued; the empty synchronous job waits for one
        // that is still running, so freeing the context afterwards is safe.
        unsafe {
            FSEventStreamStop(self.stream);
            FSEventStreamInvalidate(self.stream);
            dispatch_sync_f(self.queue, ptr::null_mut(), drain);
            FSEventStreamRelease(self.stream);
            dispatch_release(self.queue);
            drop(Box::from_raw(self.context));
        }
    }
}

extern "C" fn drain(_context: *mut c_void) {}

/// A CFArray of CFStrings for `paths`, or `None` if one cannot be made.
fn path_array(paths: &[PathBuf]) -> Option<CFArrayRef> {
    let mut strings: Vec<CFStringRef> = Vec::with_capacity(paths.len());
    for path in paths {
        let bytes = path.as_os_str().as_bytes();
        // SAFETY: `bytes` is valid for its length; CF copies it.
        let string = unsafe {
            CFStringCreateWithBytes(
                ptr::null(),
                bytes.as_ptr(),
                bytes.len() as CFIndex,
                CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        if string.is_null() {
            for created in strings {
                // SAFETY: each was created above and not yet released.
                unsafe { CFRelease(created) };
            }
            return None;
        }
        strings.push(string);
    }
    // SAFETY: `strings` holds valid CFStrings; the type callbacks retain them.
    let array = unsafe {
        CFArrayCreate(
            ptr::null(),
            strings.as_ptr(),
            strings.len() as CFIndex,
            &kCFTypeArrayCallBacks,
        )
    };
    for string in strings {
        // SAFETY: the array holds its own reference to each string.
        unsafe { CFRelease(string) };
    }
    (!array.is_null()).then_some(array)
}

/// Runs on the stream's serial queue. It must not panic: a panic cannot
/// cross this C boundary.
extern "C" fn on_events(
    _stream: *const c_void,
    info: *mut c_void,
    count: usize,
    paths: *mut c_void,
    flags: *const u32,
    _ids: *const u64,
) {
    if info.is_null() || paths.is_null() || flags.is_null() {
        return;
    }
    // SAFETY: `info` is the `Context` given to `FSEventStreamCreate`, alive
    // until `Stream::drop` has drained this queue.
    let context = unsafe { &*(info as *const Context) };
    let paths = paths as *const *const c_char;
    let mut events = Vec::with_capacity(count);
    let mut lost = false;
    for index in 0..count {
        // SAFETY: FSEvents passes `count` flags and, without the CF-types
        // flag, `count` NUL-terminated C strings.
        let (flag, path) = unsafe { (*flags.add(index), *paths.add(index)) };
        if flag & EVENT_FLAGS_RESCAN != 0 || path.is_null() {
            lost = true;
            continue;
        }
        // SAFETY: as above.
        let bytes = unsafe { CStr::from_ptr(path) }.to_bytes();
        events.push((flag, PathBuf::from(OsStr::from_bytes(bytes))));
    }
    if lost {
        // Changes were dropped or merged, possibly to an ignore file, or
        // the checkout itself moved.
        context.shared.go_stale();
    }
    let new_folders: Vec<PathBuf> = events
        .iter()
        .filter(|(flag, _)| flag & EVENT_FLAGS_APPEARED != 0 && flag & EVENT_FLAG_IS_DIR != 0)
        .map(|(_, path)| path.clone())
        .collect();
    let index_changed = events
        .iter()
        .any(|(_, path)| context.spec.touches_index(path));
    // Every folder below a root is already watched, so no folder needs
    // adding here.
    let _ = context
        .shared
        .prepare_batch(&context.spec, &new_folders, index_changed);
    for (_, path) in &events {
        context.shared.handle(&context.spec, path);
    }
}
