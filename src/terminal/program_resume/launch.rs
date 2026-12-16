//! Restore plans, owner-private staging and foreground job markers.
use super::posix::{argv_lines, posix_launcher, posix_script_launch};
use super::powershell::powershell_command;
use super::*;

pub(crate) enum ResumeLaunchMode {
    Direct(Vec<String>),
    /// Foreground job inside the user's interactive shell. Arguments stay a
    /// literal argv; they are never rebuilt as shell syntax.
    Shell(Vec<String>),
}

pub(crate) struct ResumeLaunch {
    pub cwd: PathBuf,
    pub mode: ResumeLaunchMode,
}

/// A supported interactive shell runs the foreground job itself after its
/// normal startup files. Arguments stay in a private argv file; nothing is
/// typed into the PTY before the shell is ready.
pub(crate) struct ForegroundResume {
    pub argv: Vec<String>,
    pub extra_env: Vec<(String, String)>,
    pub cleanup: Vec<PathBuf>,
    pub live_path: PathBuf,
}

/// A stored hint launches only for the same ordinary user. `cwd` in the
/// report is optional. An explicit directory that is missing fails closed;
/// an omitted one uses the observed owner directory, then the pane directory.
pub(crate) fn launch_plan(record: &PrivateResume, pane_cwd: &Path) -> Option<ResumeLaunch> {
    let command = ResumeCommand::from_private(record.clone())?;
    if !user_marker_matches(&command.user) {
        return None;
    }
    let cwd = match command.reported_cwd.as_deref() {
        // An explicit directory wins for both direct and foreground launches.
        // A missing explicit directory fails closed rather than running the
        // command in the owner or pane directory.
        Some(reported) if reported.is_dir() => reported.to_path_buf(),
        Some(_) => return None,
        None => command
            .owner_cwd
            .clone()
            .filter(|path| path.is_dir())
            .or_else(|| pane_cwd.is_dir().then(|| pane_cwd.to_path_buf()))?,
    };
    let mode = if command.direct {
        ResumeLaunchMode::Direct(command.argv)
    } else {
        ResumeLaunchMode::Shell(command.argv)
    };
    Some(ResumeLaunch { cwd, mode })
}

/// Prepare a foreground resume for a supported interactive shell. Unsupported
/// shells and any failure to create an owner-only argv file return `None`,
/// which launches an ordinary shell and never types the secret arguments.
pub(crate) fn foreground_resume(
    shell: &str,
    argv: &[String],
    cwd: &Path,
    native: Option<(&str, &Path)>,
) -> Option<ForegroundResume> {
    if argv.is_empty() {
        return None;
    }
    let dir = crate::persist::session_dir();
    crate::persist::ensure_private_dir(&dir);
    prepare_foreground(&dir, shell, argv, cwd, native)
}

#[cfg(test)]
pub(super) fn foreground_resume_in(
    dir: &Path,
    shell: &str,
    argv: &[String],
    cwd: &Path,
) -> Option<ForegroundResume> {
    prepare_foreground(dir, shell, argv, cwd, None)
}

pub(super) fn prepare_foreground(
    dir: &Path,
    shell: &str,
    argv: &[String],
    cwd: &Path,
    native: Option<(&str, &Path)>,
) -> Option<ForegroundResume> {
    let kind = shell_kind(shell)?;
    let staged = match kind {
        ShellKind::PowerShell => argv_bytes(argv),
        _ => argv_lines(argv)?,
    };
    let argv_path = private_nonce_path(dir, "argv")?;
    let live_path = private_nonce_path(dir, "live")?;
    let mut cleanup = vec![argv_path.clone(), live_path.clone()];
    if !write_secret(&argv_path, &staged) || !write_secret(&live_path, b"") {
        remove_resume_paths(&cleanup);
        return None;
    }
    let prepared = match kind {
        ShellKind::PowerShell => Some(ForegroundResume {
            argv: vec![
                shell.to_string(),
                "-NoExit".to_string(),
                "-Command".to_string(),
                powershell_command(&argv_path, &live_path, cwd, native),
            ],
            extra_env: Vec::new(),
            cleanup: cleanup.clone(),
            live_path,
        }),
        ShellKind::Fish | ShellKind::Bash | ShellKind::Zsh | ShellKind::Env => {
            let Some(script_path) = private_nonce_path(dir, "sh") else {
                remove_resume_paths(&cleanup);
                return None;
            };
            cleanup.push(script_path.clone());
            let script = posix_launcher(
                &argv_path,
                &script_path,
                &live_path,
                cwd,
                argv.len(),
                native,
            );
            write_secret(&script_path, script.as_bytes())
                .then(|| {
                    posix_script_launch(dir, shell, kind, &script_path, &live_path, &mut cleanup)
                })
                .flatten()
        }
    };
    if prepared.is_none() {
        remove_resume_paths(&cleanup);
    }
    prepared
}

#[derive(Clone, Copy)]
pub(super) enum ShellKind {
    Bash,
    Zsh,
    Fish,
    Env,
    PowerShell,
}

fn shell_kind(shell: &str) -> Option<ShellKind> {
    let base = Path::new(shell).file_name()?.to_str()?.to_ascii_lowercase();
    let base = base.strip_suffix(".exe").unwrap_or(&base);
    match base {
        "bash" => Some(ShellKind::Bash),
        "zsh" => Some(ShellKind::Zsh),
        "fish" => Some(ShellKind::Fish),
        "sh" | "dash" | "ksh" => Some(ShellKind::Env),
        "pwsh" | "powershell" => Some(ShellKind::PowerShell),
        _ => None,
    }
}

/// Delete resume staging files left behind when a shell crashed before it
/// opened them, and a snapshot that a crash left half written. Names are the
/// nonce files Luvus creates, nothing else.
pub(crate) fn remove_staged_resume_files(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_resume_staging_name(name) && !crate::persist::is_snapshot_temp_name(name) {
            continue;
        }
        remove_resume_path(&entry.path());
    }
}

fn remove_resume_path(path: &Path) {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return;
    };
    if metadata.file_type().is_dir() {
        let _ = std::fs::remove_dir_all(path);
    } else {
        let _ = std::fs::remove_file(path);
    }
}

pub(crate) fn remove_resume_paths(paths: &[PathBuf]) {
    for path in paths {
        remove_resume_path(path);
    }
}

pub(super) fn is_resume_staging_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("resume-") else {
        return false;
    };
    let Some((body, ext)) = rest.rsplit_once('.') else {
        return false;
    };
    matches!(ext, "argv" | "sh" | "ps1" | "rc" | "env" | "zdot" | "live")
        && body.len() == 32
        && body
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn argv_bytes(argv: &[String]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for arg in argv {
        bytes.extend(arg.as_bytes());
        bytes.push(0);
    }
    bytes
}

pub(super) fn private_nonce_path(dir: &Path, extension: &str) -> Option<PathBuf> {
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).ok()?;
    Some(dir.join(format!("resume-{}.{extension}", hex_bytes(&nonce))))
}

pub(super) fn hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

/// Create an empty owner-only file, prove that privacy, and only then write.
/// The file lives only until its shell starts, so it is never synced to disk.
pub(super) fn write_secret(path: &Path, bytes: &[u8]) -> bool {
    use std::io::Write;
    let Some(mut file) = crate::platform::create_private_file(path) else {
        return false;
    };
    if file.write_all(bytes).is_err() {
        let _ = std::fs::remove_file(path);
        return false;
    }
    true
}

const MARKER_READ_LIMIT: u64 = 64;

/// Outcome of one bounded read of a foreground launcher marker.
pub(crate) enum ForegroundMarker {
    /// The launcher removed the marker. The job has ended.
    Missing,
    /// The file could not be proven to be a small regular marker. Do not
    /// treat this as the job exiting.
    Unknown,
    /// The shell is still in startup and has not recorded a launcher pid.
    Startup,
    Pid(u32),
}

/// Read a launcher marker without following links or accepting an oversized
/// or foreign file. A failed read is [`ForegroundMarker::Unknown`], not proof
/// that the job exited.
pub(crate) fn read_foreground_marker(path: &Path) -> ForegroundMarker {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ForegroundMarker::Missing
        }
        Err(_) => return ForegroundMarker::Unknown,
    };
    if !file
        .metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() <= MARKER_READ_LIMIT)
        || !crate::platform::opened_file_is_user_private(&file)
    {
        return ForegroundMarker::Unknown;
    }
    let mut bytes = Vec::new();
    match file.take(MARKER_READ_LIMIT + 1).read_to_end(&mut bytes) {
        Ok(n) if n <= MARKER_READ_LIMIT as usize => marker_text(&bytes),
        _ => ForegroundMarker::Unknown,
    }
}

fn marker_text(bytes: &[u8]) -> ForegroundMarker {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return ForegroundMarker::Unknown;
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return ForegroundMarker::Startup;
    }
    match trimmed.parse::<u32>() {
        Ok(pid) if pid != 0 => ForegroundMarker::Pid(pid),
        _ => ForegroundMarker::Unknown,
    }
}
