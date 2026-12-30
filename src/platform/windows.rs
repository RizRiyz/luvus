//! Windows process identity and bounded process-tree inspection.
//!
//! Keep native calls here so the rest of Luvus can use the same platform
//! contract as macOS/Linux without carrying Windows handles through app state.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
};
use windows_sys::Win32::System::Console::{
    GetCurrentConsoleFontEx, GetStdHandle, CONSOLE_FONT_INFOEX, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken, PEB,
    PROCESS_BASIC_INFORMATION, PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_VM_READ, RTL_USER_PROCESS_PARAMETERS,
};

mod clipboard;

pub(super) fn directory_identity(path: &Path) -> Option<super::DirectoryIdentity> {
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: the path is NUL-terminated, and the owned handle is closed below.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is valid and `info` is writable for this call.
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) } != 0;
    // SAFETY: `handle` is owned by this function and is no longer needed.
    unsafe { CloseHandle(handle) };
    if !ok || info.dwVolumeSerialNumber == 0 {
        return None;
    }
    let file = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if file == 0 {
        return None;
    }
    Some(super::DirectoryIdentity {
        volume: u64::from(info.dwVolumeSerialNumber),
        file,
    })
}

pub(super) fn copy_clipboard_text(text: &str) -> std::io::Result<()> {
    clipboard::copy_text(text)
}

pub(super) fn clipboard_image() -> Option<Vec<u8>> {
    clipboard::clipboard_image()
}

pub(super) fn terminal_cell_pixels() -> Option<(u16, u16)> {
    unsafe {
        let handle = GetStdHandle(STD_OUTPUT_HANDLE);
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut info: CONSOLE_FONT_INFOEX = std::mem::zeroed();
        info.cbSize = size_of::<CONSOLE_FONT_INFOEX>() as u32;
        if GetCurrentConsoleFontEx(handle, 0, &mut info) == 0 {
            return None;
        }
        let width = info.dwFontSize.X;
        let height = info.dwFontSize.Y;
        if width <= 0 || height <= 0 {
            return None;
        }
        Some((width as u16, height as u16))
    }
}

const MAX_PROCESS_ENTRIES: usize = 16_384;
const MAX_DESCENDANTS_PER_ROOT: usize = 64;
const MAX_COMMAND_LINE_BYTES: usize = 64 * 1024;

pub(super) fn atomic_replace_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    fn wide(path: &Path) -> std::io::Result<Vec<u16>> {
        let mut value: Vec<u16> = path.as_os_str().encode_wide().collect();
        if value.contains(&0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path contains a null character",
            ));
        }
        value.push(0);
        Ok(value)
    }

    let source = wide(source)?;
    let destination = wide(destination)?;
    // SAFETY: both pointers reference live, null-terminated UTF-16 buffers for
    // the duration of the call. The files share a directory, so replacement
    // stays on one volume and MOVEFILE_WRITE_THROUGH waits for completion.
    let moved = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn new(handle: HANDLE) -> Option<Self> {
        (!handle.is_null() && handle != INVALID_HANDLE_VALUE).then_some(Self(handle))
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: `OwnedHandle` is constructed only from a successful Win32
        // handle-returning call and owns that handle exactly once.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn open_process(pid: u32) -> Option<OwnedHandle> {
    // SAFETY: the access mask is read-only and `pid` is passed by value.
    OwnedHandle::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })
}

fn read_process_memory<T>(process: HANDLE, address: *const c_void) -> Option<T> {
    let mut value = std::mem::MaybeUninit::<T>::uninit();
    let mut bytes_read = 0;
    // SAFETY: `address` is supplied by the target process and is only read via
    // the OS API; `value` is writable storage of the exact requested size.
    let success = unsafe {
        ReadProcessMemory(
            process,
            address,
            value.as_mut_ptr().cast(),
            size_of::<T>(),
            &mut bytes_read,
        )
    } != 0;
    (success && bytes_read == size_of::<T>()).then(|| unsafe { value.assume_init() })
}

/// Read a process's full command line from its PEB.
///
/// Windows' ToolHelp snapshot exposes only the executable name. The command
/// line is needed for runtimes such as `node ...\\pi-coding-agent\\...`, where
/// the agent identity lives in a script argument rather than the executable.
/// This is best-effort: protected, exited, or differently-bitness processes
/// fall back to their executable name at the snapshot caller.
fn process_command_line(pid: u32) -> Option<String> {
    let process = OwnedHandle::new(unsafe {
        OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid)
    })?;
    let mut basic_info = PROCESS_BASIC_INFORMATION::default();
    let mut return_length = 0_u32;
    // SAFETY: `basic_info` is writable storage of the documented result size.
    let status = unsafe {
        NtQueryInformationProcess(
            process.0,
            ProcessBasicInformation,
            (&mut basic_info as *mut PROCESS_BASIC_INFORMATION).cast(),
            size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            &mut return_length,
        )
    };
    if status < 0 || basic_info.PebBaseAddress.is_null() {
        return None;
    }
    let peb = read_process_memory::<PEB>(process.0, basic_info.PebBaseAddress.cast())?;
    if peb.ProcessParameters.is_null() {
        return None;
    }
    let parameters = read_process_memory::<RTL_USER_PROCESS_PARAMETERS>(
        process.0,
        peb.ProcessParameters.cast(),
    )?;
    let command_line = parameters.CommandLine;
    let length = usize::from(command_line.Length);
    if length == 0 || length % size_of::<u16>() != 0 || length > MAX_COMMAND_LINE_BYTES {
        return None;
    }
    if command_line.Buffer.is_null() {
        return None;
    }
    let mut buffer = vec![0_u16; length / size_of::<u16>()];
    let mut bytes_read = 0;
    // SAFETY: the target buffer and length come from the target's live process
    // parameters; the destination is allocated for exactly `length` bytes.
    let success = unsafe {
        ReadProcessMemory(
            process.0,
            command_line.Buffer.cast(),
            buffer.as_mut_ptr().cast(),
            length,
            &mut bytes_read,
        )
    } != 0;
    if !success || bytes_read != length {
        return None;
    }
    String::from_utf16(&buffer).ok()
}

fn token_user(process: HANDLE) -> Option<Vec<usize>> {
    let mut token = std::ptr::null_mut();
    // SAFETY: `token` points to writable storage and the requested access is
    // read-only. The returned token handle is owned below.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let token = OwnedHandle::new(token)?;
    let mut needed = 0_u32;
    // The first call intentionally supplies no buffer to obtain its exact size.
    unsafe {
        GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut needed);
    }
    if needed < size_of::<TOKEN_USER>() as u32 || needed > 64 * 1024 {
        return None;
    }
    // TOKEN_USER contains a pointer and must be read from suitably aligned
    // storage. A byte vector is not guaranteed to provide that alignment.
    let words = (needed as usize).div_ceil(size_of::<usize>());
    let mut buffer = vec![0_usize; words];
    // SAFETY: the buffer is exactly the size requested by Windows and remains
    // alive for every later `TOKEN_USER`/SID access.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    } == 0
    {
        return None;
    }
    Some(buffer)
}

/// Confirm that `pid` belongs to the same Windows account as this process.
/// Used by named-pipe clients before trusting a discovered server endpoint.
pub(super) fn process_belongs_to_current_user(pid: u32) -> bool {
    let Some(process) = open_process(pid) else {
        return false;
    };
    // SAFETY: `GetCurrentProcess` returns a valid pseudo-handle for this process.
    let Some(current) = token_user(unsafe { GetCurrentProcess() }) else {
        return false;
    };
    let Some(peer) = token_user(process.0) else {
        return false;
    };
    // SAFETY: both buffers were populated as TOKEN_USER and remain alive.
    let current = unsafe { &*current.as_ptr().cast::<TOKEN_USER>() };
    let peer = unsafe { &*peer.as_ptr().cast::<TOKEN_USER>() };
    // SAFETY: both SID pointers are owned by the live token-information buffers.
    unsafe { EqualSid(current.User.Sid, peer.User.Sid) != 0 }
}

/// PID-reuse-safe process lifetime marker, expressed as the opaque Windows
/// creation timestamp in 100-nanosecond ticks.
pub(super) fn process_start_marker(pid: u32) -> Option<String> {
    let process = open_process(pid)?;
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: all output pointers name initialized writable FILETIME values and
    // the process handle was opened for query-only access.
    if unsafe { GetProcessTimes(process.0, &mut created, &mut exited, &mut kernel, &mut user) } == 0
    {
        return None;
    }
    let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    Some(format!("windows:{ticks}"))
}

#[derive(Clone, Debug)]
struct ProcessEntry {
    pid: u32,
    parent: u32,
    executable: String,
}

#[derive(Debug)]
struct ProcessSnapshot {
    names: HashMap<u32, String>,
    children: HashMap<u32, Vec<u32>>,
    command_lines: HashMap<u32, String>,
}

type ProcessTrees = HashMap<u32, Vec<(u32, u16)>>;
type ProcessCommands = HashMap<u32, Vec<String>>;
type PaneProcessSnapshot = (ProcessTrees, Option<ProcessCommands>);

impl ProcessSnapshot {
    fn capture() -> Option<Self> {
        // SAFETY: ToolHelp owns the returned snapshot handle; the guard closes it.
        let snapshot =
            OwnedHandle::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })?;
        let mut raw = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut entries = Vec::new();
        // SAFETY: `raw` has the required size and remains writable for the loop.
        let mut available = unsafe { Process32FirstW(snapshot.0, &mut raw) } != 0;
        while available && entries.len() < MAX_PROCESS_ENTRIES {
            let end = raw
                .szExeFile
                .iter()
                .position(|character| *character == 0)
                .unwrap_or(raw.szExeFile.len());
            let executable = String::from_utf16_lossy(&raw.szExeFile[..end]);
            if raw.th32ProcessID != 0 && !executable.is_empty() {
                entries.push(ProcessEntry {
                    pid: raw.th32ProcessID,
                    parent: raw.th32ParentProcessID,
                    executable,
                });
            }
            // SAFETY: same initialized ToolHelp snapshot and writable entry.
            available = unsafe { Process32NextW(snapshot.0, &mut raw) } != 0;
        }
        if entries.is_empty() {
            return None;
        }
        Some(Self::from_entries(entries))
    }

    fn from_entries(entries: Vec<ProcessEntry>) -> Self {
        let mut names = HashMap::with_capacity(entries.len());
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for entry in entries {
            names.insert(entry.pid, entry.executable);
            children.entry(entry.parent).or_default().push(entry.pid);
        }
        for child_ids in children.values_mut() {
            child_ids.sort_unstable();
        }
        Self {
            names,
            children,
            command_lines: HashMap::new(),
        }
    }

    fn descendants(&self, root: u32) -> Vec<(u32, u16)> {
        let mut output = Vec::new();
        let mut pending = vec![(root, 0_u16)];
        let mut visited = HashSet::new();
        while let Some((pid, depth)) = pending.pop() {
            if !visited.insert(pid) || output.len() >= MAX_DESCENDANTS_PER_ROOT {
                continue;
            }
            if self.names.contains_key(&pid) {
                output.push((pid, depth));
            }
            if let Some(children) = self.children.get(&pid) {
                pending.extend(
                    children
                        .iter()
                        .rev()
                        .copied()
                        .map(|child| (child, depth.saturating_add(1))),
                );
            }
        }
        output
    }

    fn command(&mut self, pid: u32) -> String {
        if let Some(command) = self.command_lines.get(&pid) {
            return command.clone();
        }
        let fallback = self.names.get(&pid).cloned().unwrap_or_default();
        let command = process_command_line(pid).unwrap_or(fallback);
        self.command_lines.insert(pid, command.clone());
        command
    }

    fn executable(&self, pid: u32) -> Option<String> {
        self.names.get(&pid).cloned()
    }

    fn parents(&self) -> HashMap<u32, u32> {
        let mut parents = HashMap::new();
        for (parent, children) in &self.children {
            for child in children {
                parents.insert(*child, *parent);
            }
        }
        parents
    }
}

/// Executable image name reported by ToolHelp, without command-line arguments.
/// Process identity checks must use this rather than `process_tree`: the latter
/// deliberately returns the full argv for the command inspector.
pub(super) fn process_executable(pid: u32) -> Option<String> {
    ProcessSnapshot::capture()?.executable(pid)
}

pub(super) fn process_parents() -> Option<HashMap<u32, u32>> {
    Some(ProcessSnapshot::capture()?.parents())
}

/// Create `path` with a fresh protected DACL for the current user. The returned
/// handle has already been checked; the caller writes secret bytes afterwards.
pub(super) fn create_owner_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
    use windows_sys::Win32::Foundation::{LocalFree, HLOCAL};
    use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_WRITE,
    };

    fn wide(path: &Path) -> std::io::Result<Vec<u16>> {
        let mut value: Vec<u16> = path.as_os_str().encode_wide().collect();
        if value.contains(&0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path contains a null character",
            ));
        }
        value.push(0);
        Ok(value)
    }

    let Some(sddl) = current_user_dacl_sddl() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "current user SID is unavailable",
        ));
    };
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `sddl` is a null-terminated SDDL string. On success Windows
    // allocates `descriptor`, which is freed before this function returns.
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    };
    if converted == 0 || descriptor.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let wide_path = wide(path)?;
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    // SAFETY: `path` and `security` stay alive for the call. CREATE_NEW fails
    // if the name already exists, so this never opens a planted file.
    let handle = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            FILE_GENERIC_WRITE,
            0,
            &security,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    // SAFETY: `descriptor` came from the successful conversion above.
    unsafe {
        LocalFree(descriptor as HLOCAL);
    }
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `CreateFileW` transferred ownership of a fresh file handle.
    let file = unsafe { std::fs::File::from_raw_handle(handle as RawHandle) };
    if !handle_is_owner_private(file.as_raw_handle()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "resume file ACL is not limited to the current user",
        ));
    }
    Ok(file)
}

fn current_user_dacl_sddl() -> Option<Vec<u16>> {
    use windows_sys::Win32::Foundation::{LocalFree, HLOCAL};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    // SAFETY: pseudo-handle is valid for this process and is not closed.
    let buffer = token_user(unsafe { GetCurrentProcess() })?;
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let mut rendered = std::ptr::null_mut();
    // SAFETY: the SID lives in `buffer` for this call. The returned string is freed below.
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut rendered) } == 0 || rendered.is_null() {
        return None;
    }
    let mut len = 0_usize;
    while len < 184 && unsafe { *rendered.add(len) } != 0 {
        len += 1;
    }
    let sid = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(rendered, len) });
    unsafe {
        LocalFree(rendered.cast::<std::ffi::c_void>() as HLOCAL);
    }
    let text = owner_only_sddl(&sid)?;
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    Some(wide)
}

fn owner_only_sddl(sid: &str) -> Option<String> {
    if sid.len() < 4
        || sid.len() > 184
        || !sid.starts_with("S-1-")
        || !sid
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return None;
    }
    Some(format!("O:{sid}D:P(A;;FA;;;{sid})"))
}

/// Owner and DACL of this open handle, compared with the current token.
/// `GetSecurityInfo` does not reopen the path.
pub(super) fn handle_is_owner_private(handle: HANDLE) -> bool {
    use windows_sys::Win32::Foundation::{LocalFree, HLOCAL};
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{
        AclSizeInformation, GetAce, GetAclInformation, GetLengthSid, GetSecurityDescriptorControl,
        IsValidSid, ACCESS_ALLOWED_ACE, ACE_HEADER, ACL_SIZE_INFORMATION,
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        SE_DACL_PROTECTED,
    };

    const MAX_ACES: u32 = 8;
    const MAX_ACL_BYTES: u32 = 4096;
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return false;
    }
    let Some(current) = token_user(unsafe { GetCurrentProcess() }) else {
        return false;
    };
    let current_sid = unsafe { (*current.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    if current_sid.is_null() || unsafe { IsValidSid(current_sid) } == 0 {
        return false;
    }
    let mut owner: PSID = std::ptr::null_mut();
    let mut dacl = std::ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `handle` is a live file handle. On success `descriptor` owns the
    // owner and DACL pointers and is freed before return.
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 || descriptor.is_null() || owner.is_null() || dacl.is_null() {
        if !descriptor.is_null() {
            unsafe { LocalFree(descriptor as HLOCAL) };
        }
        return false;
    }
    let mut control = 0_u16;
    let mut revision = 0_u32;
    let described =
        unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) };
    let owner_matches = unsafe { EqualSid(owner, current_sid) } != 0;
    let protected = control & SE_DACL_PROTECTED != 0;
    let mut info = ACL_SIZE_INFORMATION::default();
    let sized = unsafe {
        GetAclInformation(
            dacl,
            (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    };
    let mut only_current_user = false;
    if described != 0
        && owner_matches
        && protected
        && sized != 0
        && info.AceCount == 1
        && info.AceCount <= MAX_ACES
        && info.AclBytesInUse <= MAX_ACL_BYTES
    {
        let mut ace = std::ptr::null_mut();
        if unsafe { GetAce(dacl, 0, &mut ace) } != 0 && !ace.is_null() {
            let header = unsafe { &*ace.cast::<ACE_HEADER>() };
            let sid_offset = std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart);
            if header.AceType == ACCESS_ALLOWED_ACE_TYPE
                && header.AceFlags == 0
                && usize::from(header.AceSize) >= sid_offset + 8
                && u32::from(header.AceSize) <= MAX_ACL_BYTES
            {
                let sid = unsafe { ace.cast::<u8>().add(sid_offset).cast() };
                if unsafe { IsValidSid(sid) } != 0 {
                    let sid_len = unsafe { GetLengthSid(sid) } as usize;
                    if sid_len > 0
                        && sid_offset + sid_len <= usize::from(header.AceSize)
                        && unsafe { EqualSid(sid, current_sid) } != 0
                    {
                        only_current_user = true;
                    }
                }
            }
        }
    }
    unsafe { LocalFree(descriptor as HLOCAL) };
    only_current_user
}

fn unelevated_sid(pid: Option<u32>) -> Option<String> {
    use windows_sys::Win32::Security::{
        GetLengthSid, GetTokenInformation, TokenElevation, TOKEN_ELEVATION,
    };
    // `GetCurrentProcess` is a borrowed pseudo-handle. It is numerically
    // `INVALID_HANDLE_VALUE`, so `OwnedHandle` rejects it, and closing it is
    // undefined. Keep the owned process only for a real pid.
    let owned = match pid {
        Some(pid) => Some(open_process(pid)?),
        None => None,
    };
    let process = match &owned {
        Some(process) => process.0,
        // SAFETY: the pseudo-handle stays valid for this process and is not closed.
        None => unsafe { GetCurrentProcess() },
    };
    let mut token = std::ptr::null_mut();
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let token = OwnedHandle::new(token)?;
    let mut elevation = TOKEN_ELEVATION::default();
    let mut needed = 0_u32;
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut needed,
        )
    } == 0
        || elevation.TokenIsElevated != 0
    {
        return None;
    }
    let buffer = token_user(process)?;
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let length = unsafe { GetLengthSid(user.User.Sid) };
    if length == 0 || length > 256 {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(user.User.Sid.cast::<u8>(), length as usize) };
    Some(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub(super) fn current_resume_user() -> Option<String> {
    unelevated_sid(None)
}

pub(super) fn process_resume_user(pid: u32) -> Option<String> {
    unelevated_sid(Some(pid))
}

pub(super) fn pane_process_snapshot(
    roots: &[u32],
    include_trees: bool,
    include_commands: bool,
    parents: Option<&mut HashMap<u32, u32>>,
) -> Option<PaneProcessSnapshot> {
    let mut snapshot = ProcessSnapshot::capture()?;
    if let Some(out) = parents {
        *out = snapshot.parents();
    }
    let mut trees = HashMap::new();
    let mut commands = include_commands.then(HashMap::new);
    for &root in roots {
        let nodes = snapshot.descendants(root);
        if let Some(commands) = commands.as_mut() {
            commands.insert(
                root,
                nodes
                    .iter()
                    .map(|(pid, _)| snapshot.command(*pid))
                    .collect(),
            );
        }
        if include_trees {
            trees.insert(root, nodes);
        }
    }
    Some((trees, commands))
}

#[cfg(target_arch = "x86_64")]
#[repr(C)]
struct UnicodeString {
    length: u16,
    _maximum_length: u16,
    buffer: *mut u16,
}

/// Another process's current directory via its PEB. Used so a workspace can
/// follow a pane whose agent `chdir`'d in a child (Pi on Windows).
/// DosPath at 0x38 is verified on Windows x86_64; other archs use the fallback.
#[cfg(target_arch = "x86_64")]
pub(super) fn process_cwd(pid: u32) -> Option<std::path::PathBuf> {
    let process = OwnedHandle::new(unsafe {
        OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid)
    })?;
    let mut basic_info = PROCESS_BASIC_INFORMATION::default();
    let mut return_length = 0_u32;
    // SAFETY: `basic_info` is writable storage of the documented result size.
    let status = unsafe {
        NtQueryInformationProcess(
            process.0,
            ProcessBasicInformation,
            (&mut basic_info as *mut PROCESS_BASIC_INFORMATION).cast(),
            size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            &mut return_length,
        )
    };
    if status < 0 || basic_info.PebBaseAddress.is_null() {
        return None;
    }
    let peb = read_process_memory::<PEB>(process.0, basic_info.PebBaseAddress.cast())?;
    if peb.ProcessParameters.is_null() {
        return None;
    }
    // windows-sys omits CURDIR; DosPath sits at 0x38 in the x64 parameter block.
    const RTL_CURRENT_DIRECTORY: usize = 0x38;
    let dos = read_process_memory::<UnicodeString>(
        process.0,
        (peb.ProcessParameters as usize + RTL_CURRENT_DIRECTORY) as *const c_void,
    )?;
    let length = usize::from(dos.length);
    if length < 2 || length % size_of::<u16>() != 0 || length > 4096 * size_of::<u16>() {
        return None;
    }
    if dos.buffer.is_null() {
        return None;
    }
    let mut buffer = vec![0_u16; length / size_of::<u16>()];
    let mut bytes_read = 0;
    // SAFETY: DosPath comes from the target's live process parameters.
    let success = unsafe {
        ReadProcessMemory(
            process.0,
            dos.buffer.cast(),
            buffer.as_mut_ptr().cast(),
            length,
            &mut bytes_read,
        )
    } != 0;
    if !success || bytes_read != length {
        return None;
    }
    let path = String::from_utf16_lossy(&buffer);
    let path = trim_windows_cwd(&path);
    (!path.is_empty()).then(|| std::path::PathBuf::from(path))
}

/// Strip trailing NUL and separators without turning `C:\` into drive-relative `C:`.
fn trim_windows_cwd(path: &str) -> &str {
    let path = path.trim_end_matches('\0');
    let trimmed = path.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() || trimmed.ends_with(':') {
        path
    } else {
        trimmed
    }
}

#[cfg(not(target_arch = "x86_64"))]
pub(super) fn process_cwd(_pid: u32) -> Option<std::path::PathBuf> {
    None
}

pub(super) fn inspect_process_tree(root: u32, names_only: bool) -> Vec<super::ProcInfo> {
    ProcessSnapshot::capture()
        .map(|mut snapshot| {
            snapshot
                .descendants(root)
                .into_iter()
                .map(|(pid, depth)| super::ProcInfo {
                    pid,
                    depth,
                    command: if names_only {
                        snapshot.executable(pid).unwrap_or_default()
                    } else {
                        snapshot.command(pid)
                    },
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descendant_walk_is_bounded_and_cycle_safe() {
        let mut entries = vec![ProcessEntry {
            pid: 1,
            parent: 65,
            executable: "root.exe".into(),
        }];
        entries.extend((2..=65).map(|pid| ProcessEntry {
            pid,
            parent: pid - 1,
            executable: format!("child-{pid}.exe"),
        }));
        let descendants = ProcessSnapshot::from_entries(entries).descendants(1);
        assert_eq!(descendants.len(), MAX_DESCENDANTS_PER_ROOT);
        assert_eq!(descendants[0], (1, 0));
    }

    #[test]
    fn current_process_is_not_force_stopped_as_a_foreign_server() {
        assert!(!super::super::is_stoppable_luvus_pid(0));
        assert!(!super::super::is_stoppable_luvus_pid(std::process::id()));
    }

    #[test]
    fn current_process_has_a_stable_identity_and_owner() {
        let pid = std::process::id();
        assert!(process_belongs_to_current_user(pid));
        let first = process_start_marker(pid).expect("Windows process creation time");
        assert_eq!(process_start_marker(pid).as_deref(), Some(first.as_str()));
        assert!(first.starts_with("windows:"));
    }

    #[test]
    fn owner_only_dacl_uses_the_user_sid_not_owner_rights() {
        let sid = "S-1-5-21-1-2-3-1001";
        let sddl = owner_only_sddl(sid).unwrap();
        assert_eq!(sddl, format!("O:{sid}D:P(A;;FA;;;{sid})"));
        assert!(!sddl.contains("OW"));
        assert!(owner_only_sddl("OW").is_none());
        assert!(owner_only_sddl("S-1-5;evil").is_none());
    }

    #[test]
    fn current_resume_user_accepts_the_process_pseudo_handle() {
        assert_eq!(
            current_resume_user(),
            process_resume_user(std::process::id()),
            "GetCurrentProcess must yield the same unelevated SID as the real pid"
        );
    }

    #[test]
    fn process_executable_does_not_include_command_line_arguments() {
        let executable = process_executable(std::process::id()).expect("ToolHelp executable");
        let expected = std::env::current_exe()
            .expect("current executable path")
            .file_name()
            .expect("current executable name")
            .to_string_lossy()
            .into_owned();
        assert!(executable.eq_ignore_ascii_case(&expected), "{executable:?}");
    }

    #[test]
    fn process_snapshot_contains_the_current_process() {
        let pid = std::process::id();
        let mut snapshot = ProcessSnapshot::capture().expect("Windows ToolHelp snapshot");
        let root = snapshot.descendants(pid);
        assert_eq!(root.first().map(|entry| entry.0), Some(pid));
        assert!(!snapshot.command(pid).is_empty());
    }

    #[test]
    fn process_command_line_includes_arguments() {
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "ping.exe -n 3 127.0.0.1 > nul"])
            .spawn()
            .expect("spawn cmd");
        let commands = pane_process_snapshot(&[child.id()], false, true, None)
            .expect("capture process tree")
            .1
            .expect("command projection");
        let command = commands
            .get(&child.id())
            .and_then(|commands| commands.first())
            .expect("root command line");
        assert!(command.to_ascii_lowercase().contains("/c"), "{command:?}");
        let _ = child.kill();
        let _ = child.wait();
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn process_cwd_matches_this_process() {
        let pid = std::process::id();
        let cwd = process_cwd(pid).expect("Windows process cwd");
        let expected = std::env::current_dir().expect("current_dir");
        assert!(
            crate::platform::same_path(&cwd, &expected),
            "process_cwd={cwd:?} current_dir={expected:?}"
        );
        let tree = crate::platform::scan_pane_cwds(&[pid])
            .into_iter()
            .next()
            .and_then(|evidence| evidence.owner_cwd.or(evidence.descendant_git_cwd))
            .expect("tree cwd");
        assert!(
            crate::platform::same_path(&tree, &expected),
            "scan_pane_cwds={tree:?} current_dir={expected:?}"
        );
    }

    #[test]
    fn trim_windows_cwd_keeps_drive_root() {
        assert_eq!(trim_windows_cwd(r"C:\"), r"C:\");
        assert_eq!(trim_windows_cwd("C:\\\0"), r"C:\");
        assert_eq!(trim_windows_cwd(r"C:\foo\"), r"C:\foo");
        assert_eq!(trim_windows_cwd(r"C:\foo"), r"C:\foo");
        let drive_root = std::path::PathBuf::from(trim_windows_cwd(r"C:\"));
        assert!(
            drive_root.has_root(),
            "C:\\ must stay an absolute root, got {drive_root:?}"
        );
        assert_ne!(
            drive_root.as_os_str(),
            std::ffi::OsStr::new("C:"),
            "must not collapse to a drive-relative path"
        );
    }

    #[test]
    fn process_tree_sees_child_cwd_change() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let spawn_dir = std::env::temp_dir().join(format!(
            "luvus-win-cwd-root-{}-{}",
            std::process::id(),
            stamp
        ));
        let target = std::env::temp_dir().join(format!(
            "luvus-win-cwd-desc-{}-{}",
            std::process::id(),
            stamp
        ));
        std::fs::create_dir_all(&spawn_dir).expect("root cwd");
        std::fs::create_dir_all(target.join(".git")).expect("descendant git cwd");
        // Root stays in `spawn_dir` (no git). Ping is a descendant started in
        // `target`, so owner_cwd cannot equal descendant_git_cwd.
        // CREATE_NO_WINDOW: detached Luvus must not flash a console.
        let ps = format!(
            "Start-Process -FilePath ping.exe -ArgumentList '-n','20','127.0.0.1' -WorkingDirectory '{}' -Wait -WindowStyle Hidden",
            target.display()
        );
        let mut child = crate::platform::no_window(
            std::process::Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-Command",
                    &ps,
                ])
                .current_dir(&spawn_dir)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null()),
        )
        .spawn()
        .expect("spawn powershell parent");
        // A cold PowerShell start on a busy runner can take more than 8 seconds.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut seen = None;
        let mut last_status = None;
        while std::time::Instant::now() < deadline {
            last_status = child.try_wait().ok().flatten();
            let scan = crate::platform::scan_pane_cwds(&[child.id()]);
            if let Some(evidence) = scan.first() {
                let owner_ok = evidence
                    .owner_cwd
                    .as_ref()
                    .is_some_and(|cwd| !crate::platform::same_path(cwd, &target));
                let desc_ok = evidence
                    .descendant_git_cwd
                    .as_ref()
                    .is_some_and(|cwd| crate::platform::same_path(cwd, &target));
                if owner_ok && desc_ok {
                    seen = Some(evidence.clone());
                }
            }
            if seen.is_some() {
                break;
            }
            if last_status.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&spawn_dir);
        let _ = std::fs::remove_dir_all(&target);
        let evidence = seen
            .unwrap_or_else(|| panic!("descendant git cwd not observed status={last_status:?}"));
        assert!(
            evidence
                .owner_cwd
                .as_ref()
                .is_some_and(|cwd| !crate::platform::same_path(cwd, &target)),
            "owner_cwd must stay outside the target repo, got {:?}",
            evidence.owner_cwd
        );
        assert!(
            evidence
                .descendant_git_cwd
                .as_ref()
                .is_some_and(|cwd| crate::platform::same_path(cwd, &target)),
            "descendant_git_cwd must be the target repo, got {:?}",
            evidence.descendant_git_cwd
        );
    }
}
