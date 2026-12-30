//! OS-specific bits, isolated here so core modules stay portable (docs/03 §7).

use std::path::{Path, PathBuf};

/// Physical directory identity, used to reject a replacement checkout at an
/// already-confirmed worktree path. Neither a path nor a Git branch alone is
/// stable across removal and recreation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct DirectoryIdentity {
    volume: u64,
    file: u64,
}

pub fn directory_identity(path: &Path) -> Option<DirectoryIdentity> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_dir() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(DirectoryIdentity {
            volume: metadata.dev(),
            file: metadata.ino(),
        })
    }
    #[cfg(windows)]
    {
        windows::directory_identity(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

/// Create an empty file that is readable only by the current user, and prove
/// that privacy before the caller writes any secret bytes. `None` means the
/// platform cannot prove the file is owner-only.
pub(crate) fn create_private_file(path: &Path) -> Option<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create_new(true).mode(0o600);
        #[cfg(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        {
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let file = options.open(path).ok()?;
        let metadata = file.metadata().ok();
        let mode = metadata
            .as_ref()
            .map(|metadata| metadata.permissions().mode() & 0o777);
        let owner_only = metadata.as_ref().is_some_and(|metadata| {
            metadata.file_type().is_file()
                && metadata.uid() == unsafe { libc::geteuid() }
                && mode.is_some_and(|mode| mode & 0o077 == 0)
        });
        // `mode(0o600)` is still filtered by umask. `umask 0277` leaves
        // `0400`, which is owner-only but not writable. Normalize that back
        // to `0600`. Any group or other bit is a failed privacy proof.
        if !owner_only {
            drop(file);
            let _ = std::fs::remove_file(path);
            return None;
        }
        // A folder's inheritable macOS ACL entry is copied onto every new
        // file and grants access the mode bits do not show. Strip it before
        // any secret byte is written, or give up.
        #[cfg(target_os = "macos")]
        if acl::has_entries(&file) != Some(false) && !acl::clear(&file) {
            drop(file);
            let _ = std::fs::remove_file(path);
            return None;
        }
        if mode != Some(0o600) {
            if file
                .set_permissions(std::fs::Permissions::from_mode(0o600))
                .is_err()
            {
                drop(file);
                let _ = std::fs::remove_file(path);
                return None;
            }
            let normalized = file
                .metadata()
                .ok()
                .map(|metadata| metadata.permissions().mode() & 0o777);
            if normalized != Some(0o600) {
                drop(file);
                let _ = std::fs::remove_file(path);
                return None;
            }
        }
        Some(file)
    }
    #[cfg(windows)]
    {
        windows::create_owner_file(path).ok()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// Privacy of the already-open file, from that descriptor. Callers must not
/// reopen the path: a replacement between open and check would be a different
/// object.
pub(crate) fn opened_file_is_user_private(file: &std::fs::File) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let Ok(metadata) = file.metadata() else {
            return false;
        };
        let mode = metadata.permissions().mode() & 0o777;
        let private = metadata.file_type().is_file()
            && mode & 0o077 == 0
            && metadata.uid() == unsafe { libc::geteuid() };
        // Mode bits do not show a macOS ACL entry that grants someone else
        // access, so a file carrying any entry is not proven private.
        #[cfg(target_os = "macos")]
        let private = private && acl::has_entries(file) == Some(false);
        private
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        windows::handle_is_owner_private(file.as_raw_handle())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        false
    }
}

/// Extended ACLs on macOS. They grant access independently of the mode bits,
/// and `libc` does not bind them, so the few calls needed are declared here.
#[cfg(target_os = "macos")]
mod acl {
    use std::ffi::c_void;
    use std::os::fd::AsRawFd;

    type Acl = *mut c_void;
    const ACL_FIRST_ENTRY: libc::c_int = 0;

    extern "C" {
        fn acl_get_fd(fd: libc::c_int) -> Acl;
        fn acl_set_fd(fd: libc::c_int, acl: Acl) -> libc::c_int;
        fn acl_init(count: libc::c_int) -> Acl;
        fn acl_get_entry(acl: Acl, entry_id: libc::c_int, entry: *mut *mut c_void) -> libc::c_int;
        fn acl_free(object: *mut c_void) -> libc::c_int;
    }

    /// `Some(false)` when the file carries no ACL entry; `None` when that
    /// cannot be read, which callers treat as not private.
    pub(super) fn has_entries(file: &std::fs::File) -> Option<bool> {
        // SAFETY: the descriptor is open for the call; a non-null result is
        // an ACL this function owns and frees below.
        let acl = unsafe { acl_get_fd(file.as_raw_fd()) };
        if acl.is_null() {
            let missing = std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT);
            return missing.then_some(false);
        }
        let mut entry = std::ptr::null_mut();
        // SAFETY: `acl` is valid until freed; `entry` borrows from it only here.
        let found = unsafe { acl_get_entry(acl, ACL_FIRST_ENTRY, &mut entry) } == 0;
        // SAFETY: `acl` came from `acl_get_fd` and is freed exactly once.
        unsafe { acl_free(acl) };
        Some(found)
    }

    /// Replace the file's ACL with an empty one, then prove it is gone.
    pub(super) fn clear(file: &std::fs::File) -> bool {
        // SAFETY: a non-null result is an ACL this function owns.
        let empty = unsafe { acl_init(0) };
        if empty.is_null() {
            return false;
        }
        // SAFETY: the descriptor is open and `empty` is a valid ACL.
        let set = unsafe { acl_set_fd(file.as_raw_fd(), empty) } == 0;
        // SAFETY: `empty` came from `acl_init` and is freed exactly once.
        unsafe { acl_free(empty) };
        set && has_entries(file) == Some(false)
    }
}

/// Atomically move a completed same-directory temporary file over `destination`.
/// Windows needs replace-existing semantics that `std::fs::rename` does not
/// provide consistently; Unix rename already has the required behavior.
pub fn atomic_replace_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        windows::atomic_replace_file(source, destination)
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(source, destination)
    }
}

#[cfg(windows)]
mod windows;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(unix)]
mod unix_clipboard;

/// Whether the physical Option modifier is currently held by the local user.
///
/// Some macOS terminal emulators consume Option while translating Backspace,
/// leaving Crossterm with an indistinguishable plain Backspace event. Querying
/// the combined session flags at that narrow boundary lets the client restore
/// Option without changing terminal configuration or globally intercepting
/// keyboard input. Other platforms already report Alt through their terminal
/// or console event and deliberately return false here.
#[cfg(target_os = "macos")]
pub fn option_modifier_pressed() -> bool {
    macos::option_modifier_pressed()
}

#[cfg(not(target_os = "macos"))]
pub fn option_modifier_pressed() -> bool {
    false
}

/// Read and normalize a local clipboard image after an explicit paste gesture.
/// Clipboard ownership stays with the display client, including remote attach.
#[cfg(windows)]
pub fn clipboard_image() -> Option<Vec<u8>> {
    windows::clipboard_image()
}

#[cfg(unix)]
pub fn clipboard_image() -> Option<Vec<u8>> {
    unix_clipboard::clipboard_image()
}

#[cfg(not(any(unix, windows)))]
pub fn clipboard_image() -> Option<Vec<u8>> {
    None
}

/// Pixel size of one terminal cell on the local display, when the host reports it.
///
/// Unix uses `TIOCGWINSZ` `ws_xpixel`/`ws_ypixel`. Windows uses the current
/// console font. Many hosts leave these fields at zero; callers must fall back.
#[cfg(unix)]
pub fn terminal_cell_pixels() -> Option<(u16, u16)> {
    unix_terminal_cell_pixels()
}

#[cfg(windows)]
pub fn terminal_cell_pixels() -> Option<(u16, u16)> {
    windows::terminal_cell_pixels()
}

#[cfg(not(any(unix, windows)))]
pub fn terminal_cell_pixels() -> Option<(u16, u16)> {
    None
}

#[cfg(unix)]
fn unix_terminal_cell_pixels() -> Option<(u16, u16)> {
    for fd in [libc::STDOUT_FILENO, libc::STDERR_FILENO, libc::STDIN_FILENO] {
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } != 0 {
            continue;
        }
        if size.ws_col == 0 || size.ws_row == 0 || size.ws_xpixel == 0 || size.ws_ypixel == 0 {
            continue;
        }
        let width = size.ws_xpixel / size.ws_col;
        let height = size.ws_ypixel / size.ws_row;
        if width == 0 || height == 0 {
            continue;
        }
        return Some((width, height));
    }
    None
}

/// Do two paths name the same folder? (docs/43 WIN-6.)
///
/// Node lookup used to compare `PathBuf`s with `==`, so any difference in
/// *spelling* read as "not open" and luvus added a duplicate node instead of
/// focusing the existing one. Windows has many spellings for one path — case
/// (`C:\Proj` vs `c:\proj`, which the filesystem treats as equal), the `\\?\`
/// verbatim prefix that `canonicalize` returns, `/` accepted in place of `\`,
/// and trailing separators — and every one of them defeated `==`.
///
/// Deliberately **lexical only, no IO**: this runs on user actions that can
/// repeat, and a `canonicalize` per candidate would put syscalls on that path
/// for no gain (the client always sends `std::env::current_dir()`, which is
/// already resolved). Consequence: two *different* spellings that only a
/// symlink resolve would unify (`/tmp` vs `/private/tmp` on macOS) still
/// compare unequal. That is the intended trade.
pub fn same_path(a: &Path, b: &Path) -> bool {
    path_key(a) == path_key(b)
}

/// True when `child` is `parent` or a folder inside it (docs/43 WIN-6 spelling).
pub fn is_subpath(child: &Path, parent: &Path) -> bool {
    let child = path_key(child);
    let parent = path_key(parent);
    child == parent
        || child.starts_with(&format!("{parent}\\"))
        || child.starts_with(&format!("{parent}/"))
}

/// The comparison key for [`same_path`] — normalized spelling, never displayed.
/// The node keeps the user's original spelling for its label and pane cwd.
fn path_key(p: &Path) -> String {
    let s = p.to_string_lossy();
    // `\\?\C:\proj` and `C:\proj` are the same folder.
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    #[cfg(windows)]
    // Windows accepts `/` as a separator and is case-insensitive.
    let s = s.replace('/', "\\").to_lowercase();
    // Drop trailing separators so `proj\` == `proj`, but never eat a bare root
    // (`/` or `C:\`), which would make every root compare equal to the empty path.
    let sep: &[char] = &['/', '\\'];
    let trimmed = s.trim_end_matches(sep);
    if trimmed.is_empty() || trimmed.ends_with(':') {
        return s.to_string();
    }
    trimmed.to_string()
}

/// Keep a spawned console program from flashing a window on Windows.
///
/// `luvus server` runs detached (`main::spawn_server` uses `DETACHED_PROCESS`),
/// so it has no console of its own. Windows then hands every console child it
/// spawns a fresh `conhost.exe` **with a visible window** — and the git poller
/// alone spawns one every ~2 s per workspace, which strobed black windows over
/// the desktop ~45 times a minute. `CREATE_NO_WINDOW` (0x0800_0000) gives the
/// child a console without a window; inherited/piped stdio handles are
/// unaffected, so captured output still arrives.
///
/// Only for spawns luvus captures or discards (`.output()`, `.status()`,
/// null stdio). **Never** put this on the PTY/pane child or an agent the user
/// interacts with — those need their real console.
pub fn no_window(cmd: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Spawn a non-interactive Windows child suspended so it can enter a Job Object
/// before any module code or descendant process runs.
pub fn suspend_for_child_tree(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// Own a spawned process tree so dropping the guard terminates descendants.
///
/// Windows uses a kill-on-close Job Object. Linux, macOS, and FreeBSD retain
/// PID-reuse-safe identities for descendants while their parent relationship is
/// visible, so later session or process-group changes cannot escape cleanup.
pub struct ChildTreeGuard {
    #[cfg(windows)]
    handle: Option<windows_sys::Win32::Foundation::HANDLE>,
    #[cfg(unix)]
    root_pid: u32,
    #[cfg(unix)]
    root_marker: Option<String>,
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
    descendants: std::collections::HashMap<u32, String>,
    #[cfg(unix)]
    terminated: bool,
}

impl ChildTreeGuard {
    pub fn attach(child: &mut std::process::Child) -> std::io::Result<Self> {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::System::JobObjects::*;
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let mut guard = Self {
                handle: Some(handle),
            };
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if unsafe {
                SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    &limits as *const _ as *const _,
                    std::mem::size_of_val(&limits) as u32,
                )
            } == 0
                || unsafe { AssignProcessToJobObject(handle, child.as_raw_handle()) } == 0
            {
                let error = std::io::Error::last_os_error();
                guard.terminate();
                return Err(error);
            }
            if let Err(error) = resume_suspended_process(child.id()) {
                guard.terminate();
                return Err(error);
            }
            Ok(guard)
        }
        #[cfg(unix)]
        {
            let root_pid = child.id();
            let mut guard = Self {
                root_pid,
                root_marker: process_start_marker(root_pid),
                #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
                descendants: std::collections::HashMap::new(),
                terminated: false,
            };
            guard.refresh_descendants();
            Ok(guard)
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = child;
            Ok(Self {})
        }
    }

    /// Remember live Unix descendants while their parent relationship is still
    /// observable. A child that later creates a new session can then still be
    /// terminated without relying on the original process group.
    pub fn refresh_descendants(&mut self) {
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
        if !self.terminated && self.root_is_current() {
            let discovered: Vec<_> = unix_descendant_pids(self.root_pid)
                .into_iter()
                .filter_map(|pid| process_start_marker(pid).map(|marker| (pid, marker)))
                .collect();
            // The root can exit while its tree is being scanned. Do not retain
            // anything observed through a PID that changed owners mid-scan.
            if self.root_is_current() {
                for (pid, marker) in discovered {
                    self.descendants.entry(pid).or_insert(marker);
                }
            }
        }
    }

    pub fn terminate(&mut self) {
        #[cfg(windows)]
        if let Some(handle) = self.handle.take() {
            unsafe { windows_sys::Win32::Foundation::CloseHandle(handle) };
        }
        #[cfg(unix)]
        self.terminate_unix(false);
    }

    /// Terminate a Unix tree while its exited root is still owned and
    /// unreaped by `child`.
    ///
    /// That ownership keeps the root PID, and therefore its process-group ID,
    /// from being reused even on systems that stop exposing a zombie's start
    /// marker. The caller must reap `child` after this returns.
    #[cfg(unix)]
    pub fn terminate_unreaped_root(&mut self, child: &std::process::Child) -> std::io::Result<()> {
        if child.id() != self.root_pid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "child does not own this process tree",
            ));
        }
        if !child_exited_unreaped(child)? {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "child has not exited",
            ));
        }
        self.terminate_unix(true);
        Ok(())
    }

    #[cfg(unix)]
    fn terminate_unix(&mut self, root_identity_is_owned: bool) {
        if self.terminated {
            return;
        }
        if self.root_is_current() {
            self.refresh_descendants();
        }
        let root_is_current = root_identity_is_owned || self.root_is_current();
        self.terminated = true;

        // The direct child is created as its own process group. Kill that
        // group first, then any PID-reuse-safe descendants observed before
        // they escaped it with setsid(2) or setpgid(2). The group ID is the
        // root PID, so do not signal it without either a matching marker or an
        // unreaped Child that still owns that PID.
        if root_is_current {
            unsafe {
                let _ = libc::kill(-(self.root_pid as libc::pid_t), libc::SIGKILL);
            }
        }
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
        for (&pid, marker) in &self.descendants {
            if process_start_marker(pid).as_deref() == Some(marker.as_str()) {
                unsafe {
                    let _ = libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
            }
        }
    }

    #[cfg(unix)]
    fn root_is_current(&self) -> bool {
        self.root_marker
            .as_deref()
            .is_some_and(|marker| process_start_marker(self.root_pid).as_deref() == Some(marker))
    }
}

/// Open-file budget the server asks for. Each pane holds about four
/// descriptors (PTY master handles and a pipe pair), so the 256 soft limit
/// macOS gives launchd-started processes runs out near 60 panes, and then PTY
/// spawns, FILES directory reads and git scans all fail together. Bounded
/// instead of the hard limit because pane shells inherit it, and some programs
/// close every possible descriptor before they exec.
#[cfg(unix)]
const OPEN_FILES_TARGET: libc::rlim_t = 10_240;

/// The soft limit to request, or `None` when the current one is already enough.
/// Never lowers a limit the user raised themselves.
#[cfg(unix)]
fn open_files_soft_target(soft: libc::rlim_t, hard: libc::rlim_t) -> Option<libc::rlim_t> {
    let target = OPEN_FILES_TARGET.min(hard);
    (target > soft).then_some(target)
}

/// Raise this process's soft open-file limit toward [`OPEN_FILES_TARGET`].
/// Best effort: an error leaves the inherited limit in place, and callers may
/// ignore it.
#[cfg(unix)]
pub fn raise_open_file_limit() -> std::io::Result<()> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let Some(target) = open_files_soft_target(limit.rlim_cur, limit.rlim_max) else {
        return Ok(());
    };
    limit.rlim_cur = target;
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn raise_open_file_limit() -> std::io::Result<()> {
    Ok(())
}

/// Report whether a Unix child has exited without reaping it.
///
/// Keeping an exited process waitable preserves its PID identity until its
/// process group has been terminated. The caller must still call `wait`.
#[cfg(unix)]
pub fn child_exited_unreaped(child: &std::process::Child) -> std::io::Result<bool> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            child.id() as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { info.si_pid() } != 0)
}

#[cfg(target_os = "linux")]
fn unix_descendant_pids(root: u32) -> Vec<u32> {
    collect_descendant_pids(root, |pid| {
        let mut found = Vec::new();
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            return found;
        };
        for task in tasks.flatten() {
            let path = task.path().join("children");
            let Ok(children) = std::fs::read_to_string(path) else {
                continue;
            };
            found.extend(
                children
                    .split_whitespace()
                    .filter_map(|pid| pid.parse::<u32>().ok()),
            );
        }
        found
    })
}

#[cfg(target_os = "freebsd")]
fn unix_descendant_pids(root: u32) -> Vec<u32> {
    use std::collections::HashMap;

    let Some(processes) = freebsd_processes() else {
        return vec![root];
    };
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, ppid) in processes {
        children.entry(ppid).or_default().push(pid);
    }
    collect_descendant_pids(root, |pid| children.get(&pid).cloned().unwrap_or_default())
}

#[cfg(target_os = "macos")]
fn unix_descendant_pids(root: u32) -> Vec<u32> {
    collect_descendant_pids(root, macos_child_pids)
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
fn collect_descendant_pids(root: u32, mut children_for: impl FnMut(u32) -> Vec<u32>) -> Vec<u32> {
    use std::collections::HashSet;

    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let mut stack = vec![root];
    while let Some(pid) = stack.pop() {
        if !seen.insert(pid) {
            continue;
        }
        found.push(pid);
        stack.extend(children_for(pid));
    }
    found
}

/// Command lines of `pid`'s ancestors, nearest first, excluding `pid` itself.
/// Empty when this platform cannot read the process table.
#[cfg(unix)]
pub fn ancestor_commands(pid: u32) -> Vec<String> {
    use std::collections::{HashMap, HashSet};
    let Some((commands, children)) = ps_table() else {
        return Vec::new();
    };
    let parents: HashMap<u32, u32> = children
        .iter()
        .flat_map(|(parent, kids)| kids.iter().map(move |kid| (*kid, *parent)))
        .collect();
    let mut ancestors = Vec::new();
    let mut seen = HashSet::new();
    let mut current = pid;
    while let Some(&parent) = parents.get(&current) {
        if !seen.insert(parent) || ancestors.len() >= 64 {
            break;
        }
        if let Some(command) = commands.get(&parent) {
            ancestors.push(command.clone());
        }
        current = parent;
    }
    ancestors
}

#[cfg(not(unix))]
pub fn ancestor_commands(_pid: u32) -> Vec<String> {
    Vec::new()
}

/// Ordinary-user marker for `pid`. `None` when the process is missing,
/// elevated, or its real and effective identities differ.
pub fn process_user_marker(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        for line in status.lines() {
            let Some(rest) = line.strip_prefix("Uid:") else {
                continue;
            };
            let mut ids = rest.split_whitespace();
            let real = ids.next()?.parse::<u32>().ok()?;
            let effective = ids.next()?.parse::<u32>().ok()?;
            if real != effective || effective == 0 {
                return None;
            }
            return Some(format!("unix:{effective}"));
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        use std::mem::{size_of, zeroed};
        unsafe {
            let mut info: libc::proc_bsdinfo = zeroed();
            let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
            let read = libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                &mut info as *mut _ as *mut libc::c_void,
                size,
            );
            if read < size || info.pbi_uid == 0 || info.pbi_uid != info.pbi_ruid {
                return None;
            }
            Some(format!("unix:{}", info.pbi_uid))
        }
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    {
        let _ = pid;
        None
    }
    #[cfg(windows)]
    {
        windows::process_resume_user(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        None
    }
}

/// Marker for this process when it is an ordinary, unelevated user.
#[cfg(windows)]
pub fn current_resume_user() -> Option<String> {
    windows::current_resume_user()
}

/// One parent map for the whole process table. Callers that walk several
/// ancestors must reuse this snapshot instead of reading the table per hop.
pub fn process_parents() -> Option<std::collections::HashMap<u32, u32>> {
    #[cfg(unix)]
    {
        let (_, children) = names_only_table()?;
        Some(parent_map(&children))
    }
    #[cfg(windows)]
    {
        windows::process_parents()
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

/// Whether process `pid` runs inside the process tree rooted at `root`, the
/// root included. `None` when this platform cannot inspect process trees.
pub fn process_is_within(root: u32, pid: u32) -> Option<bool> {
    if pid == root {
        return Some(true);
    }
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
    {
        Some(unix_descendant_pids(root).contains(&pid))
    }
    #[cfg(windows)]
    {
        Some(process_tree(root).iter().any(|info| info.pid == pid))
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        windows
    )))]
    {
        None
    }
}

#[cfg(target_os = "macos")]
fn macos_child_pids(pid: u32) -> Vec<u32> {
    let required = unsafe { libc::proc_listchildpids(pid as libc::pid_t, std::ptr::null_mut(), 0) };
    if required <= 0 {
        return Vec::new();
    }

    // The child count may grow between sizing and reading. Retry whenever the
    // buffer fills so cleanup never silently drops the tail of the process
    // list. The kernel's process limit bounds the resulting allocation.
    let mut capacity = required as usize;
    loop {
        let mut children = vec![0 as libc::pid_t; capacity];
        let child_count = unsafe {
            libc::proc_listchildpids(
                pid as libc::pid_t,
                children.as_mut_ptr().cast(),
                std::mem::size_of_val(children.as_slice()) as libc::c_int,
            )
        };
        if child_count <= 0 {
            return Vec::new();
        }
        let count = child_count as usize;
        if count < children.len() {
            children.truncate(count);
            return children
                .into_iter()
                .filter_map(|pid| u32::try_from(pid).ok())
                .collect();
        }
        capacity = capacity.saturating_mul(2);
        if capacity == children.len() {
            return Vec::new();
        }
    }
}

impl Drop for ChildTreeGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[cfg(windows)]
fn resume_suspended_process(pid: u32) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    let mut entry = THREADENTRY32 {
        dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut found = None;
    let mut more = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == pid {
            found = Some(entry.th32ThreadID);
            break;
        }
        more = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    unsafe { CloseHandle(snapshot) };
    let thread_id = found.ok_or_else(std::io::Error::last_os_error)?;
    let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, thread_id) };
    if thread.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let resumed = unsafe { ResumeThread(thread) };
    unsafe { CloseHandle(thread) };
    if resumed == u32::MAX {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// The user's home directory, cross-platform (`$HOME`, else `%USERPROFILE%`).
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Resolve a configured shell `choice` to a concrete command to spawn.
///
/// `LUVUS_SHELL` always wins (the explicit escape hatch — set it in your shell
/// profile). Otherwise the choice (from Settings → Pane Layout → Shell):
/// `""`/`"default"` picks the platform default; `"powershell"` and `"cmd"` are
/// Windows shells; anything else is treated as a literal command. The platform
/// default is the login `SHELL` on Unix and **PowerShell** on Windows
/// (`pwsh.exe`, then `powershell.exe`), since `COMSPEC` is always `cmd.exe`
/// regardless of the shell you launched from and so can't reveal PowerShell.
pub fn resolve_shell(choice: &str) -> String {
    if let Some(s) = std::env::var_os("LUVUS_SHELL") {
        if !s.is_empty() {
            return s.to_string_lossy().into_owned();
        }
    }
    match choice {
        "" | "default" => platform_default_shell(),
        "powershell" => find_on_path("pwsh.exe")
            .or_else(|| find_on_path("pwsh"))
            .or_else(|| find_on_path("powershell.exe"))
            .unwrap_or_else(platform_default_shell),
        "cmd" => std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string()),
        other => other.to_string(),
    }
}

#[cfg(windows)]
fn platform_default_shell() -> String {
    find_on_path("pwsh.exe")
        .or_else(|| find_on_path("powershell.exe"))
        .unwrap_or_else(|| std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string()))
}

#[cfg(not(windows))]
fn platform_default_shell() -> String {
    std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string())
}

/// Argv that runs `cmd` inside `shell` and then keeps that shell open.
///
/// POSIX shells deliberately return `None`: callers spawn the user's normal
/// interactive shell and queue `cmd` through its PTY, after `.zshrc`, `.bashrc`,
/// fish configuration, NVM, mise, and similar environment setup has run.
/// PowerShell loads its profile for `-NoExit -Command`, so it can still start
/// directly without exposing a prompt first.
pub fn shell_run_then_interactive(shell: &str, cmd: &str) -> Option<Vec<String>> {
    if shell.contains('\'') {
        return None; // a quote in the shell path would break the exec quoting
    }
    let base = std::path::Path::new(shell)
        .file_name()?
        .to_str()?
        .to_ascii_lowercase();
    match base.strip_suffix(".exe").unwrap_or(&base) {
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" => None,
        "pwsh" | "powershell" => Some(vec![
            shell.to_string(),
            "-NoExit".to_string(),
            "-Command".to_string(),
            cmd.to_string(),
        ]),
        // cmd.exe can't take the single-quoted id literally — let the caller
        // fall back to typing the command.
        _ => None,
    }
}

/// Resolve an executable name to its full path by scanning `PATH`.
fn find_on_path(exe: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(exe))
        .find(|full| full.is_file())
        .map(|full| full.to_string_lossy().into_owned())
}

/// Is a terminal editor `exe` on `PATH`? (On Windows, also try `exe.exe`.)
fn editor_on_path(exe: &str) -> bool {
    find_on_path(exe).is_some() || (cfg!(windows) && find_on_path(&format!("{exe}.exe")).is_some())
}

/// Terminal editors luvus can offer to open a file with (docs/38): the ones
/// actually installed on `PATH`, in preference order, plus `$EDITOR` when set
/// and not already covered. Each entry is `(run command, display label)` — the
/// command is spawned as a real pane, the label is what Settings/the menu shows.
///
/// Computed once at startup and cached on `App` (a handful of `PATH` stats), so
/// it never runs on the render path. A dead option can only appear if an editor
/// is uninstalled mid-session, and the open path degrades gracefully then.
pub fn editor_choices() -> Vec<(String, String)> {
    // (probe name, run command, label). `emacs -nw` forces the terminal UI.
    const KNOWN: &[(&str, &str, &str)] = &[
        ("vim", "vim", "vim"),
        ("nvim", "nvim", "nvim"),
        ("nano", "nano", "nano"),
        ("vi", "vi", "vi"),
        ("hx", "hx", "helix"),
        ("micro", "micro", "micro"),
        ("emacs", "emacs -nw", "emacs"),
    ];
    let mut out: Vec<(String, String)> = Vec::new();
    for (exe, cmd, label) in KNOWN {
        if editor_on_path(exe) {
            out.push(((*cmd).to_string(), (*label).to_string()));
        }
    }
    // $EDITOR, honored verbatim (so `EDITOR="emacs -nw"` works) unless its base
    // name is already listed above.
    if let Ok(ed) = std::env::var("EDITOR") {
        let ed = ed.trim();
        let first = ed.split_whitespace().next().unwrap_or("");
        let base = std::path::Path::new(first)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(first);
        let already = !base.is_empty()
            && (KNOWN.iter().any(|(exe, _, _)| *exe == base)
                || out
                    .iter()
                    .any(|(c, _)| c.split_whitespace().next() == Some(base)));
        if !ed.is_empty() && !already {
            out.push((ed.to_string(), format!("$EDITOR ({base})")));
        }
    }
    out
}

/// Shell choices offered in Settings, as `(keyword, display label)`. The choice
/// is **Windows-only** — elsewhere panes always use the login `$SHELL`, so there
/// is nothing to pick. The keyword is stored in config and passed to
/// [`resolve_shell`].
#[cfg(windows)]
pub fn shell_choices() -> &'static [(&'static str, &'static str)] {
    &[
        ("default", "Default"),
        ("powershell", "PowerShell"),
        ("cmd", "Command Prompt"),
    ]
}

/// Display label for a stored shell keyword (falls back to the keyword itself).
#[cfg(windows)]
pub fn shell_label(choice: &str) -> &str {
    shell_choices()
        .iter()
        .find(|(k, _)| *k == choice)
        .map(|(_, label)| *label)
        .unwrap_or(choice)
}

/// The current working directory of a process, or `None` if unavailable.
/// Used to make a workspace follow where the user actually works.
#[cfg(target_os = "macos")]
pub fn process_cwd(pid: u32) -> Option<PathBuf> {
    use std::mem;
    unsafe {
        let mut info: libc::proc_vnodepathinfo = mem::zeroed();
        let size = mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        let n = libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            &mut info as *mut _ as *mut libc::c_void,
            size,
        );
        if n < size {
            return None;
        }
        // `vip_path` is MAXPATHLEN (1024) bytes of a null-terminated path.
        let raw = std::slice::from_raw_parts(
            info.pvi_cdir.vip_path.as_ptr() as *const u8,
            mem::size_of_val(&info.pvi_cdir.vip_path),
        );
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        if end == 0 {
            return None;
        }
        Some(PathBuf::from(
            String::from_utf8_lossy(&raw[..end]).into_owned(),
        ))
    }
}

#[cfg(target_os = "linux")]
pub fn process_cwd(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(windows)]
pub fn process_cwd(pid: u32) -> Option<PathBuf> {
    windows::process_cwd(pid)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub fn process_cwd(_pid: u32) -> Option<PathBuf> {
    None
}

/// Flush a file or directory to disk. Some network and shared filesystems do
/// not support this at all. The data is written there as well as it can be,
/// so only a real failure is an error.
pub(crate) fn sync_file(file: &std::fs::File) -> std::io::Result<()> {
    let result = file.sync_all();
    // macOS uses F_FULLFSYNC, which fewer filesystems support than fsync, and
    // they refuse it with different errors. fsync reports a real failure too.
    #[cfg(target_vendor = "apple")]
    let result = result.or_else(|_| {
        use std::os::fd::AsRawFd;
        if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    });
    match result {
        Err(error) if sync_is_unsupported(&error) => Ok(()),
        result => result,
    }
}

fn sync_is_unsupported(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error().is_some_and(|code| {
            code == libc::EINVAL
                || code == libc::ENOTSUP
                || code == libc::EOPNOTSUPP
                || code == libc::ENOSYS
                || code == libc::ENOTTY
        })
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

/// PID-reuse-safe process lifetime marker captured for the public terminal
/// backend. The value is opaque on the wire and compared only on its native OS.
#[cfg(target_os = "linux")]
pub fn process_start_marker(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name is parenthesized and may itself contain spaces or `)`;
    // the final `)` is followed by field 3 (state). Field 22 (starttime) is the
    // 20th token in that suffix, indexed from zero as 19.
    let tail = stat.rsplit_once(") ")?.1;
    tail.split_whitespace().nth(19).map(str::to_string)
}

#[cfg(target_os = "linux")]
fn process_parent(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let tail = stat.rsplit_once(") ")?.1;
    tail.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(target_os = "macos")]
fn macos_bsdinfo(pid: u32) -> Option<libc::proc_bsdinfo> {
    use std::mem::{size_of, zeroed};
    unsafe {
        let mut info: libc::proc_bsdinfo = zeroed();
        let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let read = libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut _ as *mut libc::c_void,
            size,
        );
        (read >= size).then_some(info)
    }
}

#[cfg(target_os = "macos")]
pub fn process_start_marker(pid: u32) -> Option<String> {
    let info = macos_bsdinfo(pid)?;
    Some(format!(
        "{}.{:06}",
        info.pbi_start_tvsec, info.pbi_start_tvusec
    ))
}

#[cfg(target_os = "macos")]
fn process_parent(pid: u32) -> Option<u32> {
    macos_bsdinfo(pid).map(|info| info.pbi_ppid)
}

/// Parents of `pids` and of every process above them, without listing the
/// whole system or starting `ps`. A process that cannot be read is left out,
/// as it is from [`process_parents`].
pub(crate) fn process_ancestry(pids: &[u32]) -> Option<ProcessParents> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let mut parents = ProcessParents::new();
        for &start in pids {
            let mut pid = start;
            for _ in 0..=64 {
                if pid <= 1 || parents.contains_key(&pid) {
                    break;
                }
                let Some(parent) = process_parent(pid) else {
                    break;
                };
                parents.insert(pid, parent);
                pid = parent;
            }
        }
        Some(parents)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pids;
        process_parents()
    }
}

#[cfg(target_os = "freebsd")]
pub fn process_start_marker(pid: u32) -> Option<String> {
    use std::mem::{size_of, zeroed};

    unsafe {
        let mib = [
            libc::CTL_KERN,
            libc::KERN_PROC,
            libc::KERN_PROC_PID,
            libc::c_int::try_from(pid).ok()?,
        ];
        let mut info: libc::kinfo_proc = zeroed();
        let expected = size_of::<libc::kinfo_proc>();
        let mut len = expected;
        if libc::sysctl(
            mib.as_ptr(),
            mib.len() as libc::c_uint,
            (&mut info as *mut libc::kinfo_proc).cast(),
            &mut len,
            std::ptr::null(),
            0,
        ) != 0
            || len != expected
            || info.ki_structsize != expected as libc::c_int
            || info.ki_pid != pid as libc::pid_t
        {
            return None;
        }
        Some(format!(
            "{}.{:06}",
            info.ki_start.tv_sec, info.ki_start.tv_usec
        ))
    }
}

#[cfg(windows)]
pub fn process_start_marker(pid: u32) -> Option<String> {
    windows::process_start_marker(pid)
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "freebsd",
    windows
)))]
pub fn process_start_marker(_pid: u32) -> Option<String> {
    None
}

/// When `pid` started, on the clock [`process_clock`] reads.
///
/// Derived from [`process_start_marker`], so `None` covers an exited process
/// and a platform without start times.
pub(crate) fn process_started_at(pid: u32) -> Option<std::time::Duration> {
    process_start_time(&process_start_marker(pid)?)
}

/// `starttime` counts clock ticks since boot, including time spent suspended.
#[cfg(target_os = "linux")]
fn process_start_time(marker: &str) -> Option<std::time::Duration> {
    let ticks: u64 = marker.parse().ok()?;
    let per_second = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) })
        .ok()
        .filter(|rate| *rate > 0)?;
    let nanos = (ticks % per_second) * 1_000_000_000 / per_second;
    Some(std::time::Duration::new(
        ticks / per_second,
        u32::try_from(nanos).ok()?,
    ))
}

/// Seconds and microseconds since the Unix epoch.
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
fn process_start_time(marker: &str) -> Option<std::time::Duration> {
    let (seconds, micros) = marker.split_once('.')?;
    let micros: u32 = micros.parse().ok().filter(|micros| *micros < 1_000_000)?;
    Some(std::time::Duration::new(
        seconds.parse().ok()?,
        micros * 1_000,
    ))
}

/// A FILETIME: 100 ns intervals since 1601.
#[cfg(windows)]
fn process_start_time(marker: &str) -> Option<std::time::Duration> {
    const TICKS_PER_SECOND: u64 = 10_000_000;
    const UNIX_EPOCH_TICKS: u64 = 11_644_473_600 * TICKS_PER_SECOND;
    let ticks = marker
        .strip_prefix("windows:")?
        .parse::<u64>()
        .ok()?
        .checked_sub(UNIX_EPOCH_TICKS)?;
    Some(std::time::Duration::new(
        ticks / TICKS_PER_SECOND,
        u32::try_from(ticks % TICKS_PER_SECOND * 100).ok()?,
    ))
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "freebsd",
    windows
)))]
fn process_start_time(_marker: &str) -> Option<std::time::Duration> {
    None
}

/// Now, on the clock the OS stamps process starts with. Linux uses boot time,
/// which a wall clock change does not move.
#[cfg(target_os = "linux")]
pub(crate) fn process_clock() -> Option<std::time::Duration> {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid writable timespec for the duration of the call.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut now) } != 0 {
        return None;
    }
    Some(std::time::Duration::new(
        u64::try_from(now.tv_sec).ok()?,
        u32::try_from(now.tv_nsec).ok()?,
    ))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn process_clock() -> Option<std::time::Duration> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
}

#[cfg(target_os = "freebsd")]
fn freebsd_processes() -> Option<Vec<(u32, u32)>> {
    use std::mem::size_of;

    let mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL];
    for _ in 0..3 {
        let mut bytes = 0;
        if unsafe {
            libc::sysctl(
                mib.as_ptr(),
                mib.len() as libc::c_uint,
                std::ptr::null_mut(),
                &mut bytes,
                std::ptr::null(),
                0,
            )
        } != 0
            || bytes == 0
        {
            return None;
        }
        let item_size = size_of::<libc::kinfo_proc>();
        let capacity = bytes.div_ceil(item_size).saturating_add(16);
        let mut entries = Vec::<libc::kinfo_proc>::with_capacity(capacity);
        let mut filled = capacity.saturating_mul(item_size);
        let result = unsafe {
            libc::sysctl(
                mib.as_ptr(),
                mib.len() as libc::c_uint,
                entries.as_mut_ptr().cast(),
                &mut filled,
                std::ptr::null(),
                0,
            )
        };
        if result != 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOMEM) {
                continue;
            }
            return None;
        }
        if filled % item_size != 0 {
            return None;
        }
        unsafe { entries.set_len(filled / item_size) };
        return Some(
            entries
                .into_iter()
                .filter(|entry| {
                    entry.ki_structsize == item_size as libc::c_int
                        && entry.ki_pid > 0
                        && entry.ki_ppid >= 0
                })
                .map(|entry| (entry.ki_pid as u32, entry.ki_ppid as u32))
                .collect(),
        );
    }
    None
}

#[cfg(windows)]
pub fn process_belongs_to_current_user(pid: u32) -> bool {
    windows::process_belongs_to_current_user(pid)
}

#[cfg(target_os = "macos")]
fn process_executable(pid: u32) -> Option<PathBuf> {
    let mut buffer = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `buffer` is writable for the size passed to `proc_pidpath`, and
    // the returned byte count is checked before constructing the path.
    let len = unsafe {
        libc::proc_pidpath(
            pid as libc::c_int,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
        )
    };
    if len <= 0 {
        return None;
    }
    buffer.truncate(len as usize);
    Some(PathBuf::from(String::from_utf8_lossy(&buffer).into_owned()))
}

/// True when `pid` is another Luvus process owned by this account.
/// `server stop` uses this before force-killing an unresponsive server.
pub fn is_stoppable_luvus_pid(pid: u32) -> bool {
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    #[cfg(windows)]
    {
        if !process_belongs_to_current_user(pid) {
            return false;
        }
        windows::process_executable(pid).is_some_and(|executable| {
            let name = executable.rsplit(['\\', '/']).next().unwrap_or(&executable);
            name.eq_ignore_ascii_case("luvus.exe")
        })
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .is_ok_and(|comm| comm.trim() == "luvus")
    }
    #[cfg(target_os = "macos")]
    {
        process_executable(pid).is_some_and(|executable| {
            executable
                .file_name()
                .is_some_and(|name| name == std::ffi::OsStr::new("luvus"))
        })
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    {
        let Some(info) = process_tree(pid).into_iter().next() else {
            return false;
        };
        let name = info
            .command
            .split_whitespace()
            .next()
            .unwrap_or(&info.command);
        let base = name.rsplit('/').next().unwrap_or(name);
        base == "luvus"
    }
    #[cfg(not(any(windows, unix)))]
    {
        false
    }
}

/// End `pid` and its children. Used only after [`is_stoppable_luvus_pid`].
pub fn force_terminate(pid: u32) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let status = no_window(
            std::process::Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null()),
        )
        .status()?;
        if status.success() || !is_stoppable_luvus_pid(pid) {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "taskkill exited with {status}"
            )))
        }
    }
    #[cfg(unix)]
    {
        let pid_t = pid as libc::pid_t;
        let mut tree = process_tree(pid);
        if tree.is_empty() {
            tree.push(ProcInfo {
                pid,
                depth: 0,
                command: String::new(),
            });
        }
        let pgid = unsafe { libc::getpgid(pid_t) };
        if pgid == pid_t {
            let _ = unsafe { libc::kill(-pid_t, libc::SIGKILL) };
        }
        let mut root_error = None;
        for proc in tree.iter().rev() {
            let result = unsafe { libc::kill(proc.pid as libc::pid_t, libc::SIGKILL) };
            if result != 0 && proc.pid == pid {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    root_error = Some(error);
                }
            }
        }
        match root_error {
            Some(error) if is_stoppable_luvus_pid(pid) => Err(error),
            _ => Ok(()),
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = pid;
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}

/// One process running under a pane, for the "what is actually running?" overlay.
#[derive(Clone, Debug, PartialEq)]
pub struct ProcInfo {
    pub pid: u32,
    /// Nesting under the pane's own shell (0 = the shell itself).
    pub depth: u16,
    /// The full command line, exactly as the OS has it — never truncated.
    pub command: String,
}

/// The process table: `pid → command`, and `ppid → children` for walking it.
///
/// Gated with its only consumer, `ps_table` — process discovery shells out to
/// `ps`, so on Windows neither exists and an ungated alias was dead code there
/// (the one warning the Windows cross-check emitted).
#[cfg(unix)]
type PsTable = (
    std::collections::HashMap<u32, String>,
    std::collections::HashMap<u32, Vec<u32>>,
);

/// The whole process table: `pid → command` plus `ppid → children`.
/// `None` when the platform cannot tell, which callers must distinguish from an
/// empty table: "I cannot tell" is not "nothing is running".
///
/// On **Linux (including WSL)** this reads `/proc` directly rather than shelling
/// out to `ps`. `/proc` is ground truth the `ps` binary merely formats, and the
/// direct read fixes the setups where the `ps` path silently returns nothing —
/// a **busybox `ps`** on a musl/Alpine WSL distro (no `ppid` column, so
/// `-Ao ppid=` yields garbage), a minimal image with no procps, or a stripped
/// `PATH` in the detached server. Every one of those demoted agent detection to
/// title/screen-text only, which made agents that don't print their own name
/// (opencode) vanish from the sidebar. It also skips a subprocess spawn on a
/// periodic path. macOS/BSD have no comparable `/proc`, so they use `ps`.
#[cfg(unix)]
fn ps_table() -> Option<PsTable> {
    #[cfg(target_os = "linux")]
    if let Some(t) = proc_fs_table(false) {
        return Some(t);
    }
    ps_command_table("pid=,ppid=,args=")
}

/// `comm` and `ppid` from `/proc/<pid>/stat`. `comm` may contain spaces and
/// parentheses, so the fixed fields start after the last `)`.
#[cfg(target_os = "linux")]
fn proc_stat_identity(stat: &str) -> Option<(String, u32)> {
    let (head, tail) = stat.rsplit_once(')')?;
    let comm = head.split_once('(')?.1;
    if comm.is_empty() {
        return None;
    }
    let mut fields = tail.split_whitespace();
    let _state = fields.next()?;
    let ppid = fields.next()?.parse().ok()?;
    Some((comm.to_string(), ppid))
}

/// Walk `/proc` into the process table. `None` only if `/proc` itself can't
/// be listed (not mounted), so callers fall back to `ps`. `names_only` reads
/// the `stat` comm and never `cmdline`, so private argv stays unread.
#[cfg(target_os = "linux")]
fn proc_fs_table(names_only: bool) -> Option<PsTable> {
    use std::collections::HashMap;
    let mut cmd: HashMap<u32, String> = HashMap::new();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some((comm, ppid)) = proc_stat_identity(&stat) else {
            continue;
        };
        // argv from `cmdline` (NUL-separated), space-joined to match `ps args`.
        // An empty cmdline (kernel thread / zombie) falls back to the bracketed
        // comm — never an agent, but keeps the tree complete. Names-only
        // inspection stops at `comm` and does not open `cmdline`.
        let command = if names_only {
            comm
        } else {
            match std::fs::read(format!("/proc/{pid}/cmdline")) {
                Ok(bytes) if bytes.iter().any(|&b| b != 0) => bytes
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(String::from_utf8_lossy)
                    .collect::<Vec<_>>()
                    .join(" "),
                _ => format!("[{comm}]"),
            }
        };
        if command.is_empty() {
            continue;
        }
        cmd.insert(pid, command);
        children.entry(ppid).or_default().push(pid);
    }
    // `/proc` always lists at least this process on Linux; an empty map means
    // the read_dir yielded nothing usable, so let `ps` have a try.
    (!cmd.is_empty()).then_some((cmd, children))
}

#[cfg(all(unix, target_os = "linux"))]
fn names_only_table() -> Option<PsTable> {
    proc_fs_table(true).or_else(|| ps_command_table("pid=,ppid=,comm="))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn names_only_table() -> Option<PsTable> {
    ps_command_table("pid=,ppid=,comm=")
}

/// The process table from one `ps` invocation — the portable fallback and the
/// path macOS/BSD always take. See [`ps_table`] for why Linux prefers `/proc`.
#[cfg(unix)]
fn parse_ps_command_line(line: &str) -> Option<(u32, u32, &str)> {
    let line = line.trim_start();
    let pid_end = line.find(char::is_whitespace)?;
    let (pid, rest) = line.split_at(pid_end);
    let rest = rest.trim_start();
    let ppid_end = rest.find(char::is_whitespace)?;
    let (ppid, command) = rest.split_at(ppid_end);
    let command = command.trim_start();
    if command.is_empty() {
        return None;
    }
    Some((pid.parse().ok()?, ppid.parse().ok()?, command))
}

#[cfg(unix)]
fn ps_command_table(columns: &str) -> Option<PsTable> {
    use std::collections::HashMap;
    let out = match std::process::Command::new("ps")
        .args(["-Ao", columns])
        .output()
    {
        Ok(o) if o.status.success() => o.stdout,
        _ => return None,
    };
    let text = String::from_utf8_lossy(&out);
    let mut cmd: HashMap<u32, String> = HashMap::new();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for line in text.lines() {
        let Some((pid, ppid, command)) = parse_ps_command_line(line) else {
            continue;
        };
        cmd.insert(pid, command.to_string());
        children.entry(ppid).or_default().push(pid);
    }
    Some((cmd, children))
}

#[cfg(unix)]
fn parent_map(children: &std::collections::HashMap<u32, Vec<u32>>) -> ProcessParents {
    children
        .iter()
        .flat_map(|(&parent, kids)| kids.iter().map(move |&pid| (pid, parent)))
        .collect()
}

pub(crate) type ProcessParents = std::collections::HashMap<u32, u32>;
type ProcessTrees = std::collections::HashMap<u32, Vec<(u32, u16)>>;
type ProcessCommands = std::collections::HashMap<u32, Vec<String>>;

/// Capture one bounded platform process table and project every requested pane
/// root into descendant pid trees and, when requested, command lines. Keeping
/// both projections behind this boundary lets periodic CWD and agent scans
/// share the expensive OS snapshot without coupling their app-level cadence.
#[cfg(unix)]
fn pane_process_snapshot(
    roots: &[u32],
    include_trees: bool,
    include_commands: bool,
    parents: Option<&mut ProcessParents>,
) -> (ProcessTrees, Option<ProcessCommands>) {
    use std::collections::{HashMap, HashSet};
    let Some((commands_by_pid, children)) = ps_table() else {
        return (HashMap::new(), None);
    };
    if let Some(out) = parents {
        *out = parent_map(&children);
    }
    let trees: ProcessTrees = if include_trees {
        roots
            .iter()
            .copied()
            .map(|root| {
                let mut nodes = Vec::new();
                let mut seen = HashSet::new();
                let mut stack = vec![(root, 0_u16)];
                while let Some((pid, depth)) = stack.pop() {
                    if !seen.insert(pid) || nodes.len() >= 64 {
                        continue;
                    }
                    nodes.push((pid, depth));
                    if let Some(kids) = children.get(&pid) {
                        for &child in kids.iter().rev() {
                            stack.push((child, depth.saturating_add(1)));
                        }
                    }
                }
                (root, nodes)
            })
            .collect()
    } else {
        HashMap::new()
    };
    let commands = include_commands.then(|| {
        roots
            .iter()
            .copied()
            .map(|root| {
                // Preserve the command projection's established traversal
                // order independently of the depth-first CWD projection.
                let mut found = Vec::new();
                let mut seen = HashSet::new();
                let mut stack = vec![root];
                while let Some(pid) = stack.pop() {
                    if !seen.insert(pid) || found.len() >= 64 {
                        continue;
                    }
                    if let Some(command) = commands_by_pid.get(&pid) {
                        found.push(command.clone());
                    }
                    if let Some(kids) = children.get(&pid) {
                        stack.extend(kids.iter().copied());
                    }
                }
                (root, found)
            })
            .collect()
    });
    (trees, commands)
}

#[cfg(windows)]
fn pane_process_snapshot(
    roots: &[u32],
    include_trees: bool,
    include_commands: bool,
    parents: Option<&mut ProcessParents>,
) -> (ProcessTrees, Option<ProcessCommands>) {
    windows::pane_process_snapshot(roots, include_trees, include_commands, parents)
        .unwrap_or_else(|| (ProcessTrees::new(), None))
}

#[cfg(not(any(unix, windows)))]
fn pane_process_snapshot(
    _roots: &[u32],
    _include_trees: bool,
    _include_commands: bool,
    _parents: Option<&mut ProcessParents>,
) -> (ProcessTrees, Option<ProcessCommands>) {
    (ProcessTrees::new(), None)
}

/// Process identities running under each of `roots` (the root's own included),
/// from one platform snapshot. This batched form lets agent detection cover
/// every pane without one process-table operation per pane. `None` means the
/// platform cannot tell.
pub fn descendant_commands(
    roots: &[u32],
    parents: Option<&mut ProcessParents>,
) -> Option<ProcessCommands> {
    pane_process_snapshot(roots, false, true, parents).1
}

/// Every process running under `root` (inclusive), depth-first, newest branch
/// last. This is the honest answer to "what command is this agent running?":
/// an agent's own UI usually *elides* long commands (`Bash(cargo test …)`), and
/// those characters never reach luvus, so the screen simply cannot be expanded.
/// The OS still knows the real argv, and luvus owns the pane's child pid.
///
/// **Call on demand only** (opening the overlay), never per frame: it captures
/// one bounded platform process snapshot and walks the result. Empty on
/// unsupported platforms, and on any failure — the caller degrades to showing
/// just the pane's own command.
pub fn process_tree(root: u32) -> Vec<ProcInfo> {
    inspect_process_tree(root, false)
}

/// Private restored panes request only executable names from the OS. This
/// also covers descendants which quote, split or otherwise transform argv.
#[cfg(unix)]
pub fn inspect_process_tree(root: u32, names_only: bool) -> Vec<ProcInfo> {
    let table = if names_only {
        names_only_table()
    } else {
        ps_table()
    };
    let Some((cmd, children)) = table else {
        return Vec::new();
    };
    let mut out = Vec::new();
    // Iterative DFS so a pathological tree can't blow the stack; the visited set
    // makes a cyclic/reparented table (pid reuse) terminate.
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![(root, 0u16)];
    while let Some((pid, depth)) = stack.pop() {
        if !seen.insert(pid) || out.len() >= 64 {
            continue;
        }
        if let Some(c) = cmd.get(&pid) {
            out.push(ProcInfo {
                pid,
                depth,
                command: c.clone(),
            });
        }
        if let Some(kids) = children.get(&pid) {
            for &k in kids.iter().rev() {
                stack.push((k, depth.saturating_add(1)));
            }
        }
    }
    out
}

#[cfg(windows)]
pub fn inspect_process_tree(root: u32, names_only: bool) -> Vec<ProcInfo> {
    windows::inspect_process_tree(root, names_only)
}

#[cfg(not(any(unix, windows)))]
pub fn inspect_process_tree(_root: u32, _names_only: bool) -> Vec<ProcInfo> {
    Vec::new()
}

/// One pane's live cwd evidence from a shared process snapshot.
///
/// The PTY child owns the pane cwd. A descendant git cwd is a candidate
/// override (Pi and similar `chdir` in a child) and must be held stable by
/// the app before it can replace the pane's reported live cwd.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneCwdEvidence {
    pub pid: u32,
    pub owner_cwd: Option<PathBuf>,
    pub owner_git_root: Option<PathBuf>,
    pub descendant_git_cwd: Option<PathBuf>,
    pub descendant_git_root: Option<PathBuf>,
    /// Whether the descendant works in the owner's repository, possibly in
    /// another worktree of it. A checkout of anything else can be a helper's
    /// temporary folder.
    pub descendant_same_repo: bool,
}

/// Resolve CWD evidence and, optionally, process identities from one platform
/// snapshot. The optional command projection is used only when the independent
/// agent-detection deadline coincides with this CWD scan.
#[cfg(test)]
pub fn scan_pane_runtime(
    roots: &[u32],
    include_commands: bool,
) -> (Vec<PaneCwdEvidence>, Option<ProcessCommands>) {
    scan_pane_runtime_scoped(roots, include_commands.then_some(roots), None)
}

/// One OS snapshot, with independent CWD and command-projection demands.
pub fn scan_pane_runtime_scoped(
    cwd_roots: &[u32],
    command_roots: Option<&[u32]>,
    parents: Option<&mut ProcessParents>,
) -> (Vec<PaneCwdEvidence>, Option<ProcessCommands>) {
    let mut roots = cwd_roots.to_vec();
    if let Some(commands) = command_roots {
        roots.extend_from_slice(commands);
        roots.sort_unstable();
        roots.dedup();
    }
    let mut cache = std::collections::HashMap::new();
    let (trees, commands) = pane_process_snapshot(&roots, true, command_roots.is_some(), parents);
    let evidence = cwd_roots
        .iter()
        .map(|&root| {
            let nodes = trees.get(&root).map(Vec::as_slice).unwrap_or(&[]);
            evidence_from_tree(root, nodes, &mut cache)
        })
        .collect();
    (evidence, commands)
}

/// Resolve every pane root from **one** process-table snapshot. Git-root
/// probes are cached per directory for this scan. Call off the app loop.
#[cfg(test)]
pub fn scan_pane_cwds(roots: &[u32]) -> Vec<PaneCwdEvidence> {
    scan_pane_runtime(roots, false).0
}

fn evidence_from_tree(
    root: u32,
    nodes: &[(u32, u16)],
    cache: &mut std::collections::HashMap<String, Option<PathBuf>>,
) -> PaneCwdEvidence {
    let mut owner_cwd = None;
    let mut best_git: Option<(u16, PathBuf, PathBuf)> = None;
    for &(pid, depth) in nodes {
        let Some(cwd) = process_cwd(pid).filter(|cwd| !is_system_cwd(cwd)) else {
            continue;
        };
        if depth == 0 {
            owner_cwd = Some(cwd.clone());
        }
        if let Some(git_root) = cached_git_root(&cwd, cache) {
            if best_git
                .as_ref()
                .is_none_or(|(best_depth, _, _)| depth >= *best_depth)
            {
                best_git = Some((depth, cwd, git_root));
            }
        }
    }
    if owner_cwd.is_none() {
        owner_cwd = process_cwd(root).filter(|cwd| !is_system_cwd(cwd));
    }
    let owner_git_root = owner_cwd
        .as_ref()
        .and_then(|cwd| cached_git_root(cwd, cache));
    let (descendant_git_cwd, descendant_git_root) = match best_git {
        Some((_, cwd, git_root)) => (Some(cwd), Some(git_root)),
        None => (None, None),
    };
    let descendant_same_repo = match (&owner_git_root, &descendant_git_root) {
        (Some(owner), Some(descendant)) => same_repository(owner, descendant),
        _ => false,
    };
    PaneCwdEvidence {
        pid: root,
        owner_cwd,
        owner_git_root,
        descendant_git_cwd,
        descendant_git_root,
        descendant_same_repo,
    }
}

fn cached_git_root(
    cwd: &Path,
    cache: &mut std::collections::HashMap<String, Option<PathBuf>>,
) -> Option<PathBuf> {
    let key = path_key(cwd);
    if let Some(hit) = cache.get(&key) {
        return hit.clone();
    }
    let root = git_root(cwd);
    cache.insert(key, root.clone());
    root
}

fn is_system_cwd(cwd: &Path) -> bool {
    let key = path_key(cwd);
    key == "c:\\windows"
        || key.starts_with("c:\\windows\\")
        || key.starts_with("c:\\program files")
        || key.starts_with("c:\\programdata")
}

/// Nearest `.git` dir or worktree `.git` file in `cwd` or any ancestor.
/// Filesystem probe only — no `git` subprocess — so a home folder like
/// `C:\Users\Administrator` cannot block the UI thread on `git rev-parse`.
pub fn git_root(cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(|dir| dir.to_path_buf())
}

/// Whether two checkout roots (see [`git_root`]) belong to one repository:
/// the same checkout, or worktrees that share a Git folder. Reads at most two
/// small files per root and never starts Git.
pub fn same_repository(a: &Path, b: &Path) -> bool {
    // Both Git folders are canonical, so they compare exactly. `same_path`
    // would treat two names that are not UTF-8 as one.
    a == b
        || shared_git_dir(a)
            .zip(shared_git_dir(b))
            .is_some_and(|(a, b)| a == b)
}

/// The Git folder that every worktree of the checkout at `root` shares.
fn shared_git_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        // A linked worktree has a file here: `gitdir: <folder>`.
        root.join(read_git_path(&dot_git, b"gitdir: ")?)
    };
    let shared = match read_git_path(&git_dir.join("commondir"), b"") {
        Some(common) => git_dir.join(common),
        None => git_dir,
    };
    std::fs::canonicalize(shared).ok()
}

/// The path in one of Git's one-line files, after `prefix`. Only a small
/// regular file is read. The check is on the opened file, and the open never
/// waits: a named pipe there would otherwise block the folder scan for good.
fn read_git_path(file: &Path, prefix: &[u8]) -> Option<PathBuf> {
    use std::io::Read;
    const MAX: u64 = 16 * 1024;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.open(file).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut line = Vec::new();
    file.take(MAX + 1).read_to_end(&mut line).ok()?;
    if line.len() as u64 > MAX {
        return None;
    }
    git_path(line.strip_prefix(prefix)?)
}

/// Git ends the line with a newline and treats every other byte as part of
/// the path, spaces included. On Unix a path need not be UTF-8.
fn git_path(line: &[u8]) -> Option<PathBuf> {
    let end = line
        .iter()
        .rposition(|byte| !matches!(byte, b'\n' | b'\r'))?;
    let line = &line[..=end];
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(std::ffi::OsStr::from_bytes(line).into())
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(line).ok().map(PathBuf::from)
    }
}

/// Raise the OS timer resolution so the event loop's timed waits (`recv_timeout`,
/// `thread::sleep`) actually run at their intended cadence. Windows' default
/// scheduler tick is ~15.6 ms, which quantizes those waits and makes the render
/// loop laggy + jittery (typing in a pane feels delayed); this drops it to 1 ms
/// while the guard is held. A no-op on Unix (already sub-millisecond). Hold the
/// returned guard for the whole process lifetime.
#[must_use]
pub fn high_res_timer() -> TimerGuard {
    #[cfg(windows)]
    // SAFETY: `timeBeginPeriod` only sets a global timer-resolution hint.
    unsafe {
        timeBeginPeriod(1);
    }
    TimerGuard
}

pub struct TimerGuard;

impl Drop for TimerGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        // SAFETY: pairs 1:1 with the `timeBeginPeriod(1)` in `high_res_timer`.
        unsafe {
            timeEndPeriod(1);
        }
    }
}

#[cfg(windows)]
#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(u_period: u32) -> u32;
    fn timeEndPeriod(u_period: u32) -> u32;
}

/// Is `url` safe to hand to the OS URL handler (docs/58)?
///
/// **Only `http` and `https`.** The text comes from whatever is running in a
/// pane, so a click ends at the system handler for whatever scheme it names, and
/// the interesting schemes there are all the dangerous ones. This is a
/// whitelist, not a blacklist, so a scheme nobody thought of is refused rather
/// than allowed.
///
/// Also rejects anything with a control character or whitespace: a URL is one
/// argv entry, and a newline in it has no legitimate reason to be there.
pub fn is_openable_url(url: &str) -> bool {
    let rest = match url.split_once("://") {
        Some(("http", rest)) | Some(("https", rest)) => rest,
        _ => return false,
    };
    !rest.is_empty()
        && !rest.starts_with('/')
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// Hand `url` to the OS URL handler: `open` (macOS), `xdg-open` and friends
/// (Linux), `rundll32` (Windows).
///
/// Passed as a **separate argv entry**, never interpolated into a shell command,
/// so a URL containing shell metacharacters is inert. Callers must have cleared
/// it through [`is_openable_url`] first. Started with [`spawn_reaped`], so a
/// browser cold-start cannot stall the event loop and the opener leaves no
/// zombie behind in a long-running client.
pub fn open_url(url: &str) {
    use std::process::{Command, Stdio};
    if !is_openable_url(url) {
        return;
    }
    let openers: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("open", &[])]
    } else if cfg!(target_os = "windows") {
        // `rundll32 url.dll,FileProtocolHandler` avoids `cmd /C start`, whose
        // first quoted argument is swallowed as a window title and which would
        // put the URL through the shell.
        &[("rundll32", &["url.dll,FileProtocolHandler"])]
    } else {
        &[("xdg-open", &[]), ("gio", &["open"]), ("wslview", &[])]
    };
    for (cmd, args) in openers {
        if spawn_reaped(no_window(
            Command::new(cmd)
                .args(*args)
                .arg(url)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        ))
        .is_some()
        {
            return;
        }
    }
}

/// Start a fire-and-forget helper and collect its exit status off the caller
/// thread. Helpers share the event-driven PTY child reaper, so a long-running
/// opener neither adds a waiting thread nor prevents later links from opening.
/// Prepare and register with the reaper before spawning the child. Returns
/// `None` if reaper setup, registration, or command startup fails.
pub fn spawn_reaped(command: &mut std::process::Command) -> Option<u32> {
    crate::terminal::pty::spawn_helper_reaped(command)
}

#[cfg(test)]
mod tests {
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        target_os = "freebsd",
        windows
    ))]
    #[test]
    fn process_starts_and_the_process_clock_agree() {
        use std::time::Duration;
        #[cfg(not(windows))]
        let mut command = std::process::Command::new("sleep");
        #[cfg(windows)]
        let mut command = std::process::Command::new("ping");
        #[cfg(not(windows))]
        command.arg("30");
        #[cfg(windows)]
        command.args(["-n", "30", "127.0.0.1"]);
        command.stdout(std::process::Stdio::null());
        let before = super::process_clock().expect("process clock");
        let mut child = command.spawn().expect("child");
        let after = super::process_clock().expect("process clock");
        let started = super::process_started_at(child.id());
        let _ = child.kill();
        let _ = child.wait();
        let started = started.expect("start of a live process");
        // Linux rounds the start down to a clock tick.
        let tick = Duration::from_millis(20);
        assert!(started + tick >= before, "{started:?} before {before:?}");
        assert!(started <= after + tick, "{started:?} after {after:?}");
    }

    #[cfg(unix)]
    #[test]
    fn open_file_target_raises_a_low_soft_limit_within_the_hard_limit() {
        use super::{open_files_soft_target, OPEN_FILES_TARGET};
        let unlimited = libc::RLIM_INFINITY;
        assert_eq!(
            open_files_soft_target(256, unlimited),
            Some(OPEN_FILES_TARGET)
        );
        assert_eq!(open_files_soft_target(256, 1_024), Some(1_024));
        assert_eq!(open_files_soft_target(1_024, 1_024), None);
        assert_eq!(open_files_soft_target(OPEN_FILES_TARGET, unlimited), None);
        assert_eq!(open_files_soft_target(1_048_576, unlimited), None);
    }

    /// The raise is best effort: success must reach the bounded target, and a
    /// refused `setrlimit` must leave the inherited soft limit untouched.
    #[cfg(unix)]
    #[test]
    fn raise_open_file_limit_reaches_the_target_or_keeps_the_inherited_limit() {
        let current = || {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            assert_eq!(
                unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
                0
            );
            limit
        };
        let before = current();
        let result = super::raise_open_file_limit();
        let after = current();
        match result {
            Ok(()) => assert!(after.rlim_cur >= super::OPEN_FILES_TARGET.min(after.rlim_max)),
            Err(_) => assert_eq!(after.rlim_cur, before.rlim_cur),
        }
    }

    #[cfg(unix)]
    #[test]
    fn sync_accepts_a_target_that_cannot_sync_but_not_a_real_failure() {
        // The null device rejects sync, as some shared filesystems do.
        let null = std::fs::File::open("/dev/null").unwrap();
        assert!(null.sync_all().is_err());
        assert!(super::sync_file(&null).is_ok());
        for code in [libc::EIO, libc::ENOSPC, libc::EDQUOT, libc::EBADF] {
            let error = std::io::Error::from_raw_os_error(code);
            assert!(!super::sync_is_unsupported(&error), "{error}");
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn process_ancestry_matches_the_full_table() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let parents = super::process_ancestry(&[child.id(), u32::MAX]).unwrap();
        let _ = child.kill();
        let _ = child.wait();
        let own = std::process::id();
        assert_eq!(parents.get(&child.id()), Some(&own));
        assert_eq!(
            parents.get(&own),
            super::process_parents().unwrap().get(&own)
        );
        assert!(!parents.contains_key(&u32::MAX));
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[test]
    fn process_start_marker_is_stable_for_the_current_process() {
        let pid = std::process::id();
        let first = super::process_start_marker(pid).expect("supported platform marker");
        let second = super::process_start_marker(pid).expect("same live process marker");
        assert_eq!(first, second);
        assert!(!first.is_empty());
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "freebsd"))]
    #[test]
    fn child_tree_guard_rejects_a_stale_root_identity() {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        let mut command = Command::new("sh");
        command
            .args(["-c", "sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let mut child = command.spawn().expect("spawn isolated child");
        let pid = child.id();
        let mut guard = super::ChildTreeGuard::attach(&mut child).expect("attach guard");

        guard.root_marker = Some("stale-process-lifetime".into());
        guard.descendants.clear();
        guard.refresh_descendants();
        assert!(guard.descendants.is_empty(), "stale root was scanned");
        guard.terminate();
        assert!(
            child.try_wait().expect("query child").is_none(),
            "stale root identity was signalled"
        );

        unsafe {
            let _ = libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
        child.wait().expect("reap child");
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "freebsd"))]
    #[test]
    fn child_tree_guard_kills_the_group_before_reaping_an_exited_root() {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let mut command = Command::new("sh");
        command
            .args(["-c", "sleep 30 </dev/null >/dev/null 2>&1 & echo $!"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        let mut child = command.spawn().expect("spawn isolated process group");
        let mut guard = super::ChildTreeGuard::attach(&mut child).expect("attach guard");
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().expect("shell output"))
            .read_line(&mut line)
            .expect("read background pid");
        let background_pid: u32 = line.trim().parse().expect("background pid");
        let background_marker =
            super::process_start_marker(background_pid).expect("background process is live");

        // Model a child created after the final tree scan. The process group
        // still contains it, but PID-safe descendant tracking does not.
        guard.descendants.clear();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !super::child_exited_unreaped(&child).expect("inspect child")
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            super::child_exited_unreaped(&child).expect("root remains waitable"),
            "shell did not exit"
        );
        guard
            .terminate_unreaped_root(&child)
            .expect("owned unreaped root permits safe group cleanup");
        child.wait().expect("reap root after group cleanup");
        let deadline = Instant::now() + Duration::from_secs(2);
        let group_child_stopped = loop {
            if super::process_start_marker(background_pid).as_deref()
                != Some(background_marker.as_str())
            {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        if !group_child_stopped {
            unsafe {
                let _ = libc::kill(background_pid as libc::pid_t, libc::SIGKILL);
            }
        }
        assert!(
            group_child_stopped,
            "background group member survived cleanup"
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "freebsd"))]
    #[test]
    fn descendant_walk_does_not_truncate_after_sixty_four_processes() {
        let descendants = super::collect_descendant_pids(1, |pid| {
            if pid == 1 {
                (2..=71).collect()
            } else {
                Vec::new()
            }
        });
        assert_eq!(descendants.len(), 71);
        assert!((1..=71).all(|pid| descendants.contains(&pid)));
    }

    /// A fire-and-forget opener must not stay a zombie under a long-running
    /// client once it exits.
    #[cfg(unix)]
    #[test]
    fn spawned_helpers_are_reaped_after_they_exit() {
        let pid = super::spawn_reaped(&mut std::process::Command::new("true"))
            .expect("spawn a helper that exits at once");
        // A zombie still answers signal 0; a reaped process no longer exists.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "helper {pid} exited but was never reaped"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    /// The hidden-window flag must not break output capture: a command routed
    /// through [`no_window`] still runs and still reports its exit code. On
    /// Windows that is the whole contract (no window, same result); elsewhere
    /// the helper is a no-op and this pins that it stays one.
    #[test]
    fn no_window_keeps_the_command_working() {
        let mut cmd = if cfg!(windows) {
            let mut c = std::process::Command::new("cmd");
            c.args(["/C", "echo captured & exit /b 3"]);
            c
        } else {
            let mut c = std::process::Command::new("sh");
            c.args(["-c", "printf captured; exit 3"]);
            c
        };
        let output = super::no_window(&mut cmd).output().expect("spawns");
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "captured");
    }

    #[cfg(unix)]
    #[test]
    fn process_tree_finds_this_process_and_its_children() {
        // Our own pid must resolve, with its full command line intact.
        let me = std::process::id();
        let tree = super::process_tree(me);
        assert!(!tree.is_empty(), "the root process itself is listed");
        let root = &tree[0];
        assert_eq!(root.pid, me);
        assert_eq!(root.depth, 0);
        assert!(!root.command.is_empty(), "the command line is captured");

        // A child shows up nested under it, with its arguments unabridged —
        // the whole point of reading this from the OS instead of the screen.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let tree = super::process_tree(me);
        let found = tree
            .iter()
            .find(|p| p.pid == child.id())
            .expect("the child is in the tree");
        assert!(found.depth >= 1, "the child nests under us");
        assert!(
            found.command.contains("sleep") && found.command.contains("30"),
            "full argv, not truncated: {:?}",
            found.command
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    #[cfg(unix)]
    #[test]
    fn ps_command_line_handles_padded_numeric_columns() {
        assert_eq!(
            super::parse_ps_command_line(" 5555 91833 /bin/zsh"),
            Some((5555, 91833, "/bin/zsh"))
        );
        assert_eq!(
            super::parse_ps_command_line(" 6647  5555 opencode2 --model  gpt"),
            Some((6647, 5555, "opencode2 --model  gpt"))
        );
        assert_eq!(
            super::parse_ps_command_line("15818 91833 /bin/zsh"),
            Some((15818, 91833, "/bin/zsh"))
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn pane_runtime_scan_projects_cwd_and_commands_from_one_snapshot() {
        let pid = std::process::id();
        let (evidence, commands) = super::scan_pane_runtime(&[pid], true);
        assert_eq!(evidence.len(), 1);
        assert_eq!(evidence[0].pid, pid);
        assert!(
            evidence[0].owner_cwd.is_some(),
            "the current process cwd is visible"
        );
        let commands = commands.expect("the process table is supported");
        assert!(
            commands.get(&pid).is_some_and(|items| !items.is_empty()),
            "the same snapshot includes the root command"
        );

        let (cwd_only, commands) = super::scan_pane_runtime(&[pid], false);
        assert_eq!(cwd_only.len(), 1);
        assert!(commands.is_none(), "command projection is demand-driven");
        let (no_cwds, commands) = super::scan_pane_runtime_scoped(&[], Some(&[pid]), None);
        assert!(
            no_cwds.is_empty(),
            "unrequested CWDs do not receive Git probes"
        );
        assert!(
            commands.unwrap().contains_key(&pid),
            "independent process demand remains represented"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_stat_identity_keeps_spaced_comm_and_ppid() {
        let stat = "42 (my proc) S 7 1 1 0 -1";
        assert_eq!(
            super::proc_stat_identity(stat),
            Some(("my proc".to_string(), 7))
        );
        let nested = "9 (a) b) R 3";
        assert_eq!(
            super::proc_stat_identity(nested),
            Some(("a) b".to_string(), 3))
        );
    }

    #[cfg(unix)]
    #[test]
    fn names_only_inspection_lists_children_without_argv() {
        let mut child = std::process::Command::new("sleep")
            .arg("31")
            .spawn()
            .expect("spawn sleep");
        let names = super::inspect_process_tree(std::process::id(), true);
        let full = super::process_tree(std::process::id());
        let _ = child.kill();
        let _ = child.wait();
        let found = names
            .iter()
            .find(|process| process.pid == child.id())
            .expect("names-only tree includes the child");
        assert!(found.command.contains("sleep"), "comm is kept: {found:?}");
        assert!(
            !found.command.contains("31"),
            "names-only must not read argv: {found:?}"
        );
        let full = full
            .iter()
            .find(|process| process.pid == child.id())
            .expect("full tree includes the child");
        assert!(
            full.command.contains("31"),
            "the argv path still reads arguments: {full:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_stoppable_pid_rejects_self_and_missing() {
        assert!(!super::is_stoppable_luvus_pid(0));
        assert!(!super::is_stoppable_luvus_pid(std::process::id()));
    }

    #[cfg(unix)]
    #[test]
    fn unix_stoppable_pid_accepts_a_luvus_executable_with_arguments() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("stoppable-pid-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test executable directory");
        let executable = dir.join("luvus");
        let _ = std::fs::remove_file(&executable);
        // Copying a macOS platform binary such as /bin/sleep out of /bin is
        // SIGKILL'd by AMFI (exit 137), so the kill guard never sees a live
        // process. Compile a tiny unsigned helper named `luvus` instead.
        let mut compile = std::process::Command::new("cc")
            .arg("-o")
            .arg(&executable)
            .args(["-x", "c", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn cc for luvus-named helper");
        {
            use std::io::Write;
            let mut stdin = compile.stdin.take().expect("cc stdin");
            stdin
                .write_all(b"#include <unistd.h>\nint main(void) { for (;;) pause(); }\n")
                .expect("write helper source");
        }
        let output = compile.wait_with_output().expect("wait cc");
        assert!(
            output.status.success(),
            "cc failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut child = std::process::Command::new(&executable)
            .arg("30")
            .spawn()
            .expect("spawn luvus-named process");

        let mut stoppable = false;
        for _ in 0..50 {
            if super::is_stoppable_luvus_pid(child.id()) {
                stoppable = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(&executable);
        let _ = std::fs::remove_dir(&dir);
        assert!(
            stoppable,
            "a live luvus executable must pass the kill guard"
        );
    }

    #[cfg(unix)]
    #[test]
    fn force_terminate_kills_a_setsid_child() {
        use std::os::unix::process::CommandExt;
        let mut command = std::process::Command::new("sleep");
        command
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut child = command.spawn().expect("spawn sleep");
        super::force_terminate(child.id()).expect("kill setsid child");
        let status = child.wait().expect("reap sleep");
        assert!(!status.success());
    }

    #[test]
    fn run_then_interactive_covers_shell_families() {
        // POSIX shells must start normally and receive the command through their
        // PTY so profile-managed executables are available.
        assert!(super::shell_run_then_interactive("/bin/zsh", "claude --resume 'abc'").is_none());
        assert!(super::shell_run_then_interactive("/bin/bash", "x").is_none());
        assert!(super::shell_run_then_interactive("/usr/bin/fish", "x").is_none());
        // PowerShell: -NoExit -Command cmd.
        let ps = super::shell_run_then_interactive("pwsh.exe", "codex resume 'a'").unwrap();
        assert_eq!(ps[1], "-NoExit");
        assert_eq!(ps[3], "codex resume 'a'");
        // Unrecognised families (and quoted paths) fall back to typing.
        assert!(super::shell_run_then_interactive("cmd.exe", "x").is_none());
        assert!(super::shell_run_then_interactive("/opt/o'dd/zsh", "x").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn shell_override_is_honored() {
        // Use a real shell so any concurrent pane spawn still succeeds.
        std::env::set_var("LUVUS_SHELL", "/bin/sh");
        // The override wins over any choice (even an explicit one).
        assert_eq!(super::resolve_shell("default"), "/bin/sh");
        assert_eq!(super::resolve_shell("zsh"), "/bin/sh");
        std::env::remove_var("LUVUS_SHELL");
    }

    #[test]
    fn same_path_ignores_verbatim_prefix_and_trailing_separator() {
        use std::path::Path;
        // The `\\?\` prefix `canonicalize` returns names the same folder.
        assert!(super::same_path(
            Path::new(r"\\?\C:\proj"),
            Path::new(r"C:\proj")
        ));
        // A trailing separator is not a different folder.
        assert!(super::same_path(
            Path::new("/work/app/"),
            Path::new("/work/app")
        ));
        // ...but a bare root must not collapse to the empty path.
        assert!(!super::same_path(Path::new("/"), Path::new("")));
        // Genuinely different folders still differ.
        assert!(!super::same_path(
            Path::new("/work/app"),
            Path::new("/work/api")
        ));
        assert!(!super::same_path(
            Path::new("/work/app"),
            Path::new("/work/app2")
        ));
    }

    #[cfg(windows)]
    #[test]
    fn same_path_folds_case_and_separators_on_windows() {
        use std::path::Path;
        // Windows paths are case-insensitive; `PathBuf` comparison is not.
        assert!(super::same_path(
            Path::new(r"C:\Users\Riz\proj"),
            Path::new(r"c:\users\riz\proj")
        ));
        // Windows accepts `/` as a separator.
        assert!(super::same_path(
            Path::new("C:/proj"),
            Path::new(r"C:\proj")
        ));
        // A bare drive root keeps its separator rather than collapsing.
        assert!(super::same_path(Path::new(r"C:\"), Path::new(r"c:\")));
        assert!(!super::same_path(Path::new(r"C:\"), Path::new(r"D:\")));
    }

    #[cfg(unix)]
    #[test]
    fn same_path_stays_case_sensitive_on_unix() {
        use std::path::Path;
        // Unix filesystems can be case-sensitive, so folding case here would
        // wrongly merge two real, distinct folders.
        assert!(!super::same_path(
            Path::new("/work/App"),
            Path::new("/work/app")
        ));
    }

    /// The whitelist is the security boundary for docs/58: this text comes from
    /// whatever is running in a pane, and a click ends at the OS handler for
    /// whatever scheme it names. Anything but http/https must be refused.
    #[test]
    fn only_http_and_https_urls_are_openable() {
        for ok in [
            "https://luvus.dev",
            "http://localhost:3000/x?y=1#z",
            "https://user:pw@example.com/a(b)",
        ] {
            assert!(super::is_openable_url(ok), "{ok:?} should open");
        }
        for bad in [
            // Scheme handlers that run code or reach the filesystem.
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<script>x</script>",
            "vscode://file/etc/passwd",
            "smb://host/share",
            "ssh://host",
            // Not a URL at all.
            "luvus.dev",
            "https://",
            "https:///no-host",
            "",
            // Case tricks: the check is on the exact scheme, not a prefix match.
            "HTTPS://luvus.dev",
            "xhttps://luvus.dev",
            // Whitespace and control characters have no business in one argv entry.
            "https://a b.dev",
            "https://a\nb.dev",
            "https://a\u{7}b.dev",
        ] {
            assert!(!super::is_openable_url(bad), "{bad:?} must be refused");
        }
    }

    #[cfg(windows)]
    #[test]
    fn shell_choices_have_labels() {
        // Every offered choice resolves to a non-empty label and command.
        for (keyword, label) in super::shell_choices() {
            assert!(!label.is_empty());
            assert_eq!(super::shell_label(keyword), *label);
        }
        // An unknown keyword falls back to itself.
        assert_eq!(super::shell_label("nu"), "nu");
    }

    #[test]
    fn git_root_walks_every_ancestor() {
        let root = std::env::temp_dir().join(format!(
            "luvus-git-deep-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let mut nested = root.clone();
        for i in 0..12 {
            nested = nested.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&nested).expect("nested dirs");
        std::fs::create_dir_all(root.join(".git")).expect("git root");
        let found = super::git_root(&nested).expect("uncapped ancestor walk");
        assert!(
            super::same_path(&found, &root),
            "git_root={found:?} repo={root:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn git_root_recognizes_worktree_git_file() {
        let root = std::env::temp_dir().join(format!(
            "luvus-git-wt-file-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let gitdir = root.join("main.git");
        let worktree = root.join("linked");
        std::fs::create_dir_all(&gitdir).expect("gitdir");
        std::fs::create_dir_all(&worktree).expect("worktree");
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/feat\n").expect("HEAD");
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .expect("worktree git file");
        let found = super::git_root(&worktree).expect("worktree .git file");
        assert!(
            super::same_path(&found, &worktree),
            "git_root={found:?} worktree={worktree:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn same_repository_joins_worktrees_and_nothing_else() {
        let root = std::env::temp_dir().join(format!(
            "luvus-same-repo-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        // A checkout, a linked worktree of it, and a submodule inside it.
        write("main/.git/HEAD", "ref: refs/heads/main\n");
        write("main/.git/worktrees/linked/commondir", "../..\n");
        let linked = root.join("main/.git/worktrees/linked");
        write("linked/.git", &format!("gitdir: {}\n", linked.display()));
        write("main/.git/modules/sub/HEAD", "ref: refs/heads/main\n");
        write("main/sub/.git", "gitdir: ../.git/modules/sub\n");
        // An unrelated clone, and the `.git` -> `.bare` layout.
        write("clone/.git/HEAD", "ref: refs/heads/main\n");
        write("bare/.bare/worktrees/wt/commondir", "../..\n");
        write("bare/.git", "gitdir: ./.bare\n");
        write("bare/wt/.git", "gitdir: ../.bare/worktrees/wt\n");
        let same = |a: &str, b: &str| super::same_repository(&root.join(a), &root.join(b));

        assert!(same("main", "main"));
        assert!(same("main", "linked"));
        assert!(same("linked", "main"));
        assert!(same("bare", "bare/wt"));
        assert!(!same("main", "clone"));
        assert!(
            !same("main", "main/sub"),
            "a submodule is its own repository"
        );
        assert!(!same("main", "missing"));
        assert!(!same("missing", "gone"), "two unknown folders never match");

        #[cfg(unix)]
        {
            // Opening a named pipe waits for a writer that never comes.
            std::fs::create_dir_all(root.join("pipe")).unwrap();
            let made = std::process::Command::new("mkfifo")
                .arg(root.join("pipe/.git"))
                .status()
                .unwrap();
            assert!(made.success());
            assert!(!same("main", "pipe"));
        }
        // Only Linux file systems accept names that are not UTF-8.
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt;
            for (checkout, name) in [("one", b"repo-\xfe"), ("two", b"repo-\xff")] {
                let git_dir = root.join(std::ffi::OsStr::from_bytes(name));
                std::fs::create_dir_all(git_dir.join("worktrees/wt")).unwrap();
                std::fs::write(git_dir.join("worktrees/wt/commondir"), "../..\n").unwrap();
                for (folder, target) in [
                    (checkout.to_string(), git_dir.clone()),
                    (format!("{checkout}-linked"), git_dir.join("worktrees/wt")),
                ] {
                    std::fs::create_dir_all(root.join(&folder)).unwrap();
                    let line = [b"gitdir: ", target.as_os_str().as_bytes(), b"\n"].concat();
                    std::fs::write(root.join(&folder).join(".git"), line).unwrap();
                }
            }
            assert!(same("one", "one-linked"));
            assert!(same("two", "two-linked"));
            assert!(!same("one", "two"), "names that differ in one raw byte");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn git_path_keeps_every_byte_but_the_line_end() {
        assert_eq!(super::git_path(b"../..\n"), Some("../..".into()));
        assert_eq!(super::git_path(b"a b \r\n"), Some("a b ".into()));
        assert_eq!(super::git_path(b"\n"), None);
        assert_eq!(super::git_path(b""), None);
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let path = super::git_path(b"/repo-\xff/.git\n").expect("not UTF-8");
            assert_eq!(path.as_os_str().as_bytes(), b"/repo-\xff/.git");
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod acl_tests {
    use super::*;

    fn add_acl(path: &Path, rule: &str) {
        let status = std::process::Command::new("/bin/chmod")
            .args(["+a", rule])
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success(), "chmod +a {rule}");
    }

    #[test]
    fn private_files_shed_an_inherited_acl_and_refuse_one_added_later() {
        let dir = std::env::temp_dir().join(format!(
            "luvus-acl-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        add_acl(&dir, "everyone allow read,file_inherit");
        // The folder really passes its entry on to an ordinary new file.
        let plain = std::fs::File::create(dir.join("plain")).unwrap();
        assert_eq!(acl::has_entries(&plain), Some(true));
        assert!(!opened_file_is_user_private(&plain));

        let path = dir.join("secret");
        let file = create_private_file(&path).expect("inherited entry is stripped");
        assert_eq!(acl::has_entries(&file), Some(false));
        assert!(opened_file_is_user_private(&file));

        add_acl(&path, "everyone allow read");
        let reopened = std::fs::File::open(&path).unwrap();
        assert!(!opened_file_is_user_private(&reopened));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
