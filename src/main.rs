//! luvus — mission control for your AI coding agents.
//! A client/server terminal workspace with live agent detection.
//! See docs/12-execution-plan.md.

mod agent;
mod api;
mod app;
mod automation;
mod bar;
mod changelog;
mod cli;
mod clipboard;
mod clipboard_image;
mod commander;
mod config;
mod detect;
mod diff;
mod event;
mod files;
mod git;
mod i18n;
mod ids;
mod integration;
mod ipc;
mod layout;
mod links;
mod logging;
mod machine;
mod mission;
mod module;
mod orch;
mod persist;
mod platform;
mod search;
mod session;
mod shell_syntax;
mod skill;
mod sound;
mod terminal;
mod theme;
mod uhp;
mod ui;
mod update;
mod web;
mod worktree;

use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use ratatui::crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ratatui::DefaultTerminal;

use crate::app::App;
use crate::event::AppEvent;

const SERVER_CONTROL_TIMEOUT: Duration = Duration::from_secs(1);
/// A second, longer control-plane probe prevents a transiently busy app loop
/// from being classified as dead after one ordinary request deadline.
const SERVER_RECOVERY_TIMEOUT: Duration = Duration::from_secs(4);

fn main() -> Result<()> {
    // A pane's resume token must not leak into a nested Luvus server or the
    // panes that server starts. Each PTY installs its own token explicitly.
    std::env::remove_var("OSC7577_TOKEN");
    // Run the whole process at 1ms timer resolution so the event loop's timed
    // waits aren't quantized to Windows' ~15.6ms default (the cause of laggy
    // typing in panes there). No-op on Unix; restored when `main` returns.
    let _timer = platform::high_res_timer();
    let raw_args: Vec<String> = std::env::args().collect();
    let args = session::configure_from_args(&raw_args).map_err(anyhow::Error::msg)?;
    match args.get(1).map(String::as_str) {
        // Standard CLI conveniences (don't start the server).
        Some("--version") | Some("-V") => {
            println!("luvus {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--help") | Some("-h") => {
            let help = [args[0].clone(), "help".to_string()];
            std::process::exit(cli::run(&help)?);
        }
        Some(_) if cli::is_help_request(&args) => std::process::exit(cli::run(&args)?),
        _ => {}
    }

    // Protocol discovery is a deliberately narrow, read-only startup route.
    // Keep it ahead of every migration and setup hook so an adapter can list
    // endpoints without changing the selected Luvus home in any way.
    if is_backend_discovery_request(&args) {
        std::process::exit(cli::run(&args)?);
    }
    if args.get(1).map(String::as_str) == Some("remote-client-info")
        && args.get(2).map(String::as_str) == Some("--json")
        && args.len() == 3
    {
        return remote_client_info(&args);
    }
    // Private foreground routes used only by ORCH worker panes. Keep them
    // ahead of migrations and TUI/server routing: it must run exactly one
    // adapter process, settle its ORCH task, and exit.
    if args.get(1).map(String::as_str) == Some("__task-worker") {
        std::process::exit(orch::worker::run(&args)?);
    }
    if args.get(1).map(String::as_str) == Some("__automation-worker") {
        std::process::exit(automation::run_worker(&args)?);
    }
    // A short-lived Unix launcher owns startup cleanup, then exits so a ready
    // server is no longer a descendant of the client that started it.
    #[cfg(unix)]
    if args.get(1).map(String::as_str) == Some("__server-launch-helper") {
        if args.len() != 2 {
            return Err(anyhow!("invalid internal server launch invocation"));
        }
        return session::run_server_launch_helper().map_err(Into::into);
    }
    // A server restart initiated inside one of its panes cannot synchronously
    // survive that server closing the pane's PTY. `restart_session_via_helper`
    // launches this private route in a detached process group first.
    if args.get(1).map(String::as_str) == Some("__restart-session-helper") {
        if args.len() != 2 {
            return Err(anyhow!("invalid internal session restart invocation"));
        }
        let selected = session::active_name();
        session::restart_session(selected.as_deref()).map_err(anyhow::Error::msg)?;
        return Ok(());
    }

    // One-time local cleanup of the old default-on skill installation. This
    // never downloads or installs a skill; it only removes legacy managed
    // global pointers and exact known auto-installed files.
    let _ = skill::migrate_legacy_installation();
    match args.get(1).map(String::as_str) {
        Some("server") => return server_cmd(&args),
        Some("web") => std::process::exit(web::run_cli(&args[2..])?),
        Some("client") => {
            ensure_interactive_launch_allowed()?;
            return ipc::client::run(&persist::client_socket_path());
        }
        // Remote attach (docs/18 RA): the bridge runs on the remote host (via
        // ssh); `--remote <host>` launches it from the local side.
        Some("remote-client-bridge") => return remote_client_bridge(&args[2..]),
        Some("--remote") => {
            ensure_interactive_launch_allowed()?;
            return remote_attach(&args);
        }
        // `attach <id>` (docs/18 WA-2): focus + zoom the pane, then open the TUI
        // straight into that fullscreen terminal.
        Some("attach") => {
            ensure_interactive_launch_allowed()?;
            return attach_cmd(&args);
        }
        Some("integration") => {
            std::process::exit(integration::run(&args, i18n::cli::Context::configured())?)
        }
        Some("machine") => {
            if args.get(2).map(String::as_str) == Some("open") {
                ensure_interactive_launch_allowed()?;
            }
            std::process::exit(machine::run_cli(
                &args[2.min(args.len())..],
                i18n::cli::Context::configured(),
            )?);
        }
        Some("--local") => {
            ensure_interactive_launch_allowed()?;
            return run_local();
        }
        Some(_) if cli::is_cli(&args) => {
            let code = cli::run(&args)?;
            std::process::exit(code);
        }
        _ => {}
    }
    // Default: attach to the session server, spawning it if needed.
    ensure_interactive_launch_allowed()?;
    autodetect_and_attach()
}

fn ensure_interactive_launch_allowed() -> Result<()> {
    let inside_luvus = std::env::var_os("LUVUS_ENV").as_deref() == Some(std::ffi::OsStr::new("1"));
    if inside_luvus && !config::load().allow_nested {
        return Err(anyhow!(
            "cannot open luvus inside a luvus pane; set `allow_nested` to `true` in config.json to allow nested clients"
        ));
    }
    Ok(())
}

fn is_backend_discovery_request(args: &[String]) -> bool {
    matches!(
        args,
        [_, session, list, json]
            if session == "session" && list == "list" && json == "--json"
    ) || matches!(args, [_, uhp, schema] if uhp == "uhp" && schema == "schema")
}

/// After `ratatui::init()` (which restores raw mode + alt-screen on panic), also
/// disable mouse capture and bracketed paste on panic — otherwise a crash leaves
/// the terminal in mouse-tracking mode, spewing `…;…M` sequences into the shell.
pub(crate) fn install_tui_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(
            std::io::stdout(),
            DisableMouseCapture,
            DisableBracketedPaste,
            PopKeyboardEnhancementFlags
        );
        prev(info);
    }));
}

/// Ask the host terminal to report modified keys unambiguously and preserve
/// functional-key press/repeat/release phases (Kitty flags 1 and 2).
///
/// Legacy encoding sends a bare `CR` for Enter *and* Shift+Enter, so Luvus
/// could not tell them apart. Flag 1 keeps them distinct. Flag 2 lets nested
/// applications that ask Luvus for `REPORT_EVENT_TYPES` receive real repeat and
/// release events, and lets Luvus stop independent UI actions from repeating
/// while a key is held. Text-producing keys and legacy Enter/Tab/Backspace stay
/// ordinary bytes unless a nested application also asks for report-all.
///
/// Flags 4/8/16 are not requested: Crossterm 0.29 does not expose complete
/// alternate-key or associated-text payloads, and report-all would stop plain
/// text arriving as `Char`. Pushed only when the terminal advertises support,
/// so nothing is emitted into a terminal that would print it as garbage, and
/// popped on teardown (including the panic hook).
pub(crate) fn push_key_protocol() {
    use ratatui::crossterm::terminal::supports_keyboard_enhancement;
    if matches!(supports_keyboard_enhancement(), Ok(true)) {
        let _ = execute!(
            std::io::stdout(),
            PushKeyboardEnhancementFlags(host_keyboard_enhancement_flags())
        );
    }
}

fn host_keyboard_enhancement_flags() -> KeyboardEnhancementFlags {
    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
}

/// Raise a desktop notification for terminals that show one (iTerm2, etc.).
///
/// Deliberately emits **no terminal bell** (`BEL`, 0x07): the bell beeped and —
/// with macOS Terminal's "visual bell" — flashed the whole screen on every agent
/// transition, which made the UX far worse than the alert was worth. We send
/// only `OSC 9`, terminated with `ST` (`ESC \`) rather than `BEL`, so not a
/// single `BEL` byte reaches the terminal and nothing can flash.
pub(crate) fn emit_notification(msg: &str) {
    use std::io::Write;
    let safe: String = msg.chars().filter(|c| !c.is_control()).take(120).collect();
    let mut out = std::io::stdout().lock();
    let _ = write!(out, "\x1b]9;{safe}\x1b\\");
    let _ = out.flush();
}

/// Copy `text` to the system clipboard (pane mouse-selection → release).
///
/// Two paths, because each covers the other's gaps:
/// 1. The **native OS clipboard tool** (`pbcopy` / `wl-copy` / `xclip` / `clip`).
///    The client always runs on the user's machine — even with `--remote` — so
///    this lands in the *local* clipboard and works no matter the terminal.
/// 2. **OSC 52** — a terminal escape; covers terminals that bridge it and setups
///    where no clipboard tool is installed. Harmless if unsupported.
pub(crate) fn emit_clipboard(text: &str) {
    clipboard::copy_native(text);
    emit_clipboard_escape(text);
}

pub(crate) fn emit_clipboard_to(text: &str, completion: std::sync::Arc<clipboard::Completion>) {
    clipboard::copy_native_to(text, completion);
    emit_clipboard_escape(text);
}

pub(crate) fn emit_clipboard_tracked_to(
    text: &str,
    completion: std::sync::Arc<clipboard::Completion>,
    on_success: impl FnOnce() + Send + 'static,
) {
    clipboard::copy_native_with_confirmation(text, completion, on_success);
    emit_clipboard_escape(text);
}

fn emit_clipboard_escape(text: &str) {
    use std::io::Write;
    let b64 = base64_encode(text.as_bytes());
    let mut out = std::io::stdout().lock();
    let _ = write!(out, "\x1b]52;c;{b64}\x1b\\");
    let _ = out.flush();
}

/// Play a synthesized notification cue. Playback stays client-side so remote
/// sessions ring where the user is sitting, not on the server host.
pub(crate) fn emit_sound(signal: sound::SoundSignal) {
    std::thread::spawn(move || {
        if let Some(path) = ensure_sound(signal) {
            play_sound_file(&path);
        }
    });
}

/// Synthesize a cue once per machine and reuse its small WAV file thereafter.
fn ensure_sound(signal: sound::SoundSignal) -> Option<std::path::PathBuf> {
    let path = sound_cache_dir()?.join(format!(
        "luvus-sound-v1-{}-{}.wav",
        signal.style.key(),
        match signal.cue {
            sound::SoundCue::Done => "done",
            sound::SoundCue::Blocked => "blocked",
        }
    ));
    let wav = sound::synth_wav(signal);
    if publish_sound_cache(&path, &wav) {
        Some(path)
    } else {
        None
    }
}

/// Return the shared, application-owned directory for synthesized cues.
///
/// The user-specific name lets attached clients reuse the cache without
/// trusting a predictable file placed directly in a system-wide temp folder.
fn sound_cache_dir() -> Option<std::path::PathBuf> {
    #[cfg(unix)]
    let name = format!("luvus-sound-cache-{}", unsafe { libc::geteuid() });
    #[cfg(not(unix))]
    let name = "luvus-sound-cache".to_string();

    let path = std::env::temp_dir().join(name);
    ensure_private_sound_cache_dir(&path).then_some(path)
}

/// Create the cache directory privately and reject hostile pre-existing paths.
fn ensure_private_sound_cache_dir(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

        let created = std::fs::DirBuilder::new().mode(0o700).create(path);
        if created.is_err_and(|error| error.kind() != std::io::ErrorKind::AlreadyExists) {
            return false;
        }
        let Ok(mut metadata) = std::fs::symlink_metadata(path) else {
            return false;
        };
        if !metadata.file_type().is_dir() || metadata.uid() != unsafe { libc::geteuid() } {
            return false;
        }
        if metadata.permissions().mode() & 0o077 != 0 {
            if std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).is_err() {
                return false;
            }
            let Ok(updated) = std::fs::symlink_metadata(path) else {
                return false;
            };
            metadata = updated;
        }
        metadata.file_type().is_dir()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.permissions().mode() & 0o077 == 0
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        let created = std::fs::create_dir(path);
        if created.is_err_and(|error| error.kind() != std::io::ErrorKind::AlreadyExists) {
            return false;
        }
        let Ok(metadata) = std::fs::symlink_metadata(path) else {
            return false;
        };
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_type().is_dir()
            && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    }

    #[cfg(not(any(unix, windows)))]
    {
        let created = std::fs::create_dir(path);
        if created.is_err_and(|error| error.kind() != std::io::ErrorKind::AlreadyExists) {
            return false;
        }
        std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
    }
}

/// Publish a complete WAV atomically. Every process writes a unique staging
/// file, then renames it into place. Concurrent clients can replace one complete
/// copy with another on Unix; on Windows the loser validates and reuses the
/// winner. A partial file is never exposed at the playback path.
fn publish_sound_cache(path: &Path, wav: &[u8]) -> bool {
    if std::fs::read(path).is_ok_and(|cached| cached == wav) {
        return true;
    }

    static STAGING_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = STAGING_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let staging = path.with_file_name(format!(".{name}.{}.{}.tmp", std::process::id(), id));

    let wrote = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)?;
        file.write_all(wav)
    })();
    if wrote.is_err() {
        let _ = std::fs::remove_file(&staging);
        return false;
    }

    if std::fs::rename(&staging, path).is_ok() {
        return true;
    }

    // Windows does not replace an existing destination. Another client may
    // have won the race, so accept only the exact bytes we intended to publish.
    let published = std::fs::read(path).is_ok_and(|cached| cached == wav);
    let _ = std::fs::remove_file(&staging);
    published
}

/// Play a WAV with the platform's audio tool (blocking — called in a thread).
fn play_sound_file(path: &Path) {
    #[cfg(not(target_os = "windows"))]
    let run = |cmd: &str, args: &[&str]| -> bool {
        platform::no_window(
            Command::new(cmd)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )
        .status()
        .is_ok()
    };
    #[cfg(not(target_os = "windows"))]
    let owned = path.to_string_lossy().into_owned();
    #[cfg(not(target_os = "windows"))]
    let p = owned.as_str();
    #[cfg(target_os = "macos")]
    {
        let _ = run("afplay", &[p]);
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_FILENAME, SND_NODEFAULT};

        let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        // `PlaySoundW` is synchronous, but this function already runs on the
        // notification thread. Native playback avoids launching a PowerShell
        // process and therefore cannot flash a console window per sound.
        unsafe {
            let _ = PlaySoundW(
                path.as_ptr(),
                std::ptr::null_mut(),
                SND_FILENAME | SND_NODEFAULT,
            );
        }
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let _ = run("paplay", &[p])
            || run("aplay", &["-q", p])
            || run("ffplay", &["-nodisp", "-autoexit", "-loglevel", "quiet", p]);
    }
}

/// Pipe `text` into the first available OS clipboard command.
#[cfg(not(unix))]
fn system_clipboard_copy(text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let tools: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(target_os = "windows") {
        &[("clip", &[])]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    };
    for (cmd, args) in tools {
        let Ok(mut child) = platform::no_window(
            Command::new(cmd)
                .args(*args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )
        .spawn() else {
            continue; // tool not installed — try the next
        };
        if let Some(mut stdin) = child.stdin.take() {
            if stdin.write_all(text.as_bytes()).is_err() {
                let _ = child.kill();
                let _ = child.wait();
                continue;
            }
        }
        if child.wait().is_ok_and(|status| status.success()) {
            return Ok(());
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "no clipboard tool",
    ))
}

/// Minimal standard base64 (no padding-dependency crate needed).
fn base64_encode(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(A[((n >> 18) & 63) as usize] as char);
        out.push(A[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            A[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            A[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// The window title we ask the host terminal to show — exactly one "luvus".
///
/// macOS Terminal.app composes its title bar itself as
/// `cwd — <OSC title> — <process ▸ child> — size`, so an OSC title of "luvus"
/// reads "… — luvus — luvus ▸ zsh — …" (and *never* setting one is worse: the
/// title component falls back to the command line, repeating the process name
/// twice). Setting an **empty** OSC title (measured against a live
/// Terminal.app) collapses the component entirely → one clean process mention.
/// Every other terminal treats the OSC title as THE title, so they keep
/// "luvus".
pub(crate) fn window_title() -> String {
    if let Some(name) = session::active_name() {
        return format!("luvus · {name}");
    }
    match std::env::var("TERM_PROGRAM") {
        Ok(p) if p == "Apple_Terminal" => String::new(),
        _ => "luvus".to_string(),
    }
}

/// Run the app monolithically against the real terminal (dev/escape hatch).
fn run_local() -> Result<()> {
    let _logging = logging::init(logging::Role::Local);
    logging::event(
        logging::EventKind::ServerStart,
        &[logging::Field::Role(logging::Role::Local)],
    );
    let mut terminal = ratatui::init();
    install_tui_panic_hook();
    let result = run(&mut terminal);
    let _ = execute!(
        std::io::stdout(),
        PopKeyboardEnhancementFlags,
        DisableFocusChange,
        DisableMouseCapture,
        DisableBracketedPaste
    );
    ratatui::restore();
    if result? {
        print_detached_status(i18n::cli::Context::configured());
    }
    Ok(())
}

fn autodetect_and_attach() -> Result<()> {
    let sock = persist::client_socket_path();
    ensure_server_ready(&sock)?;
    // Always ask the server to open the launch folder. A *fresh* server may have
    // restored a saved session (`restore_or_new`), in which case it never saw
    // this cwd — so this cannot be skipped on the fresh path. Idempotent: if the
    // folder is already a workspace, the server just focuses it.
    open_cwd_workspace();
    ipc::client::run(&sock)
}

fn ensure_server_ready(sock: &Path) -> Result<()> {
    ensure_server_ready_with_timeouts(sock, SERVER_CONTROL_TIMEOUT, SERVER_RECOVERY_TIMEOUT)
}

fn ensure_server_ready_with_timeouts(
    sock: &Path,
    control_timeout: Duration,
    recovery_timeout: Duration,
) -> Result<()> {
    match ipc::transport::connect_timeout(sock, control_timeout) {
        Ok(_) => match retry_control_probe(control_timeout, recovery_timeout, |timeout| {
            server_version_with_timeout(timeout)
        }) {
            Ok(running) => report_server_version(running),
            // Accept threads stay alive after the app loop dies. Connect is not
            // liveness, but one ordinary timeout is not proof of death either.
            // Recycle only after the longer confirmation probe also fails.
            Err(_) => {
                recycle_unresponsive_server_with_timeouts(sock, control_timeout, recovery_timeout)
            }
        },
        Err(error) if error.kind() == io::ErrorKind::TimedOut => {
            // A saturated client listener is not proof that the app loop died.
            // The API ping distinguishes a responsive server that should be
            // left alone from the mute-listener failure this recovery targets.
            if server_version_with_timeout(recovery_timeout).is_ok() {
                return Err(anyhow!(
                    "luvus client endpoint is busy but the server remains responsive; retry attach"
                ));
            }
            recycle_unresponsive_server_with_timeouts(sock, control_timeout, recovery_timeout)
        }
        Err(_) => {
            spawn_server()?;
            wait_for_socket(sock)
        }
    }
}

fn recycle_unresponsive_server_with_timeouts(
    sock: &Path,
    control_timeout: Duration,
    recovery_timeout: Duration,
) -> Result<()> {
    send_server_stop_with_evidence(
        control_timeout,
        recovery_timeout,
        RecoveryEvidence::ConfirmedUnresponsive,
    )?;
    // The old process may still own API or client pipes after stop
    // returns. Spawning now makes the replacement see those endpoints and
    // exit, then the old process dies — no server left.
    wait_for_shutdown(sock)?;
    spawn_server()?;
    wait_for_socket(sock)
}

fn retry_control_probe<T>(
    control_timeout: Duration,
    recovery_timeout: Duration,
    mut probe: impl FnMut(Duration) -> Result<T>,
) -> Result<T> {
    probe(control_timeout).or_else(|_| probe(recovery_timeout))
}

fn report_server_version(running: String) -> Result<()> {
    let binary = env!("CARGO_PKG_VERSION");
    if running != binary {
        return Err(anyhow!(
            "luvus v{binary} installed, but the running server is v{running} — \
             run `luvus server restart` to load it (your session is saved and restored)."
        ));
    }
    Ok(())
}

/// Ask the running server to open the current directory as a workspace (add +
/// focus if new). Best-effort — a failure just means no auto-open.
fn open_cwd_workspace() {
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    let Ok(mut s) =
        ipc::transport::connect_timeout(&persist::socket_path(), SERVER_CONTROL_TIMEOUT)
    else {
        return;
    };
    // `focus: false` — add the launch folder if it isn't already a workspace, but
    // don't switch to it if it is: a restored session should reopen on the
    // workspace you were last using, not snap back to the launch directory.
    let req = serde_json::json!({
        "id": "1",
        "method": "workspace.open",
        "params": { "path": cwd.display().to_string(), "focus": false },
    });
    let _ = writeln!(s, "{req}");
    let _ = ipc::api::read_response_frame_with_deadline(&mut s, SERVER_CONTROL_TIMEOUT);
}

/// Remote bridge role (docs/18 RA-1), run *on the remote host* by ssh. Ensure a
/// server is up, then pump this process's stdin/stdout to/from the local socket
/// so the `luvus --remote` client on the other end of the ssh pipe drives it.
fn remote_client_bridge(args: &[String]) -> Result<()> {
    let sock = persist::client_socket_path();
    match args {
        [] => ensure_server_ready(&sock)?,
        [mode] if mode == "--existing-only" => ensure_server_existing(&sock)?,
        [mode] if mode == "--start-if-missing" => ensure_server_start_if_missing(&sock)?,
        _ => return Err(anyhow!("invalid remote client bridge mode")),
    }
    ipc::client::remote_bridge(&sock)
}

/// Validate an already-running selected server without starting, stopping, or
/// recycling it. Persistent saved-machine links use this path so a reconnect
/// never gains foreground repair authority.
fn ensure_server_existing(_sock: &Path) -> Result<()> {
    let _running = retry_control_probe(
        SERVER_CONTROL_TIMEOUT,
        SERVER_RECOVERY_TIMEOUT,
        server_version_with_timeout,
    )
    .context("selected remote Luvus session is not responding")?;
    Ok(())
}

/// Start an absent selected server, but never recycle an existing one. This is
/// reserved for an explicit foreground onboarding/enable operation.
fn ensure_server_start_if_missing(sock: &Path) -> Result<()> {
    if retry_control_probe(
        SERVER_CONTROL_TIMEOUT,
        SERVER_RECOVERY_TIMEOUT,
        server_version_with_timeout,
    )
    .is_ok()
    {
        return Ok(());
    }
    match ipc::transport::connect_timeout(sock, SERVER_RECOVERY_TIMEOUT) {
        Ok(_) => Err(anyhow!(
            "selected remote Luvus session is present but not responding; no restart was attempted"
        )),
        Err(error) if error.kind() == io::ErrorKind::TimedOut => Err(anyhow!(
            "selected remote Luvus session endpoint is busy; no restart was attempted"
        )),
        Err(error)
            if remote_endpoint_is_missing(&error)
                || remote_endpoint_is_stale(&error, persist::ServerPidFile::read()) =>
        {
            spawn_server()?;
            wait_for_socket(sock)?;
            let _running = retry_control_probe(
                SERVER_CONTROL_TIMEOUT,
                SERVER_RECOVERY_TIMEOUT,
                server_version_with_timeout,
            )
            .context("new remote Luvus session did not become responsive")?;
            Ok(())
        }
        Err(error) => Err(error).context(
            "selected remote Luvus session endpoint could not be accessed; no server was started",
        ),
    }
}

fn remote_endpoint_is_missing(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

/// A refused socket with no live recorded server is left over from a stopped,
/// crashed, or rebooted server. A live server keeps its PID file, so a busy
/// listener that refuses a connection is still never replaced; the new
/// server's startup lock reclaims only a socket nothing is listening on.
fn remote_endpoint_is_stale(error: &io::Error, live_server: Option<u32>) -> bool {
    error.kind() == io::ErrorKind::ConnectionRefused && live_server.is_none()
}

/// Read-only capability probe used before a saved machine is enabled. It does
/// not start a server, read a session, or mutate the remote installation.
fn remote_client_info(args: &[String]) -> Result<()> {
    let binary = args
        .first()
        .filter(|path| Path::new(path).is_absolute())
        .cloned()
        .unwrap_or_else(|| {
            std::env::current_exe()
                .unwrap_or_default()
                .display()
                .to_string()
        });
    println!(
        "{}",
        serde_json::json!({
            "protocol_version": ipc::protocol::PROTOCOL_VERSION,
            "machine_endpoint_version": machine::MACHINE_ENDPOINT_VERSION,
            "capabilities": [machine::MACHINE_ENDPOINT_CAPABILITY],
            "version": env!("CARGO_PKG_VERSION"),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "binary": binary,
        })
    );
    Ok(())
}

/// Attach through one previously validated profile. Unlike legacy `--remote`,
/// this path never searches a remote PATH and never accepts arbitrary SSH
/// options; OpenSSH configuration owns keys, ports, and jump hosts.
pub(crate) fn remote_attach_profile(
    destination: &str,
    binary: &str,
    session_name: Option<&str>,
) -> Result<()> {
    let mut command = machine::ssh_command(destination, true);
    let mut remote_args = Vec::new();
    if let Some(name) = session_name {
        session::validate_name(name).map_err(anyhow::Error::msg)?;
        remote_args.extend(["--session", name]);
    }
    remote_args.push("remote-client-bridge");
    machine::command::append(&mut command, binary, &remote_args)?;
    let (result, _) = remote_attach_attempt(command);
    result
}

/// `luvus attach <id>` (docs/18 WA-2): focus + zoom the pane (one round-trip via
/// `attach.pane`), then attach the client so it opens straight into that
/// fullscreen terminal. Composes with `--remote` for a remote fullscreen attach.
fn attach_cmd(args: &[String]) -> Result<()> {
    let sock = persist::client_socket_path();
    ensure_server_ready(&sock)?;
    if let Some(id) = args.get(2).filter(|s| s.parse::<u32>().is_ok()) {
        let _ = cli::request_attach(id); // best-effort; still attaches if it fails
    }
    ipc::client::run(&sock)
}

/// `luvus --remote <host> [ssh args]` (docs/18 RA-2): bridge a remote session's
/// socket through plain ssh and attach to it locally. No port-forwarding, no
/// `~/.ssh/config` edits — keepalive options are passed on argv only.
fn remote_attach(args: &[String]) -> Result<()> {
    let (result, status) = remote_attach_attempt(remote_ssh_command(args)?);
    if result
        .as_ref()
        .is_err_and(ipc::client::is_handshake_io_error)
        && status.as_ref().and_then(std::process::ExitStatus::code) == Some(127)
    {
        let (fallback_result, fallback_status) =
            remote_attach_attempt(remote_fallback_ssh_command(args)?);
        if fallback_result
            .as_ref()
            .is_err_and(ipc::client::is_handshake_io_error)
            && fallback_status
                .as_ref()
                .and_then(std::process::ExitStatus::code)
                == Some(127)
        {
            let context = i18n::cli::Context::configured();
            let host = args.get(2).map_or("", String::as_str);
            return Err(anyhow!(
                "{}\n{}",
                context.render(
                    "Luvus was not found on the remote host {host}.",
                    &[("host", host)]
                ),
                context.text(
                    "Install Luvus there or place it in PATH or a standard user installation directory."
                )
            ));
        }
        return fallback_result;
    }
    result
}

fn remote_attach_attempt(mut cmd: Command) -> (Result<()>, Option<std::process::ExitStatus>) {
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()); // stderr inherited so ssh can prompt for auth
    platform::no_window(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow!("failed to launch ssh: {e}"));
    let Ok(ref mut child) = child else {
        return (child.map(|_| ()), None);
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let status = child.wait().ok();
        return (Err(anyhow!("no ssh stdout")), status);
    };
    let Some(stdin) = child.stdin.take() else {
        let _ = child.kill();
        let status = child.wait().ok();
        return (Err(anyhow!("no ssh stdin")), status);
    };
    let result = ipc::client::attach(stdout, stdin);
    let status = wait_for_remote_child(child);
    (result, status)
}

fn wait_for_remote_child(child: &mut std::process::Child) -> Option<std::process::ExitStatus> {
    // EOF from the SSH stdout normally means the child is already exiting. Give
    // it a short bounded window to publish its real status before terminating a
    // bridge that failed or disconnected without cleaning itself up.
    for _ in 0..10 {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    child.wait().ok()
}

/// Build the remote bridge command separately so session propagation stays
/// testable without opening an SSH connection.
fn remote_ssh_command(args: &[String]) -> Result<Command> {
    let host = args
        .get(2)
        .ok_or_else(|| anyhow!("usage: luvus --remote <host> [ssh args]"))?;
    let mut cmd = Command::new("ssh");
    cmd.arg("-T")
        .arg("-o")
        .arg("ServerAliveInterval=15")
        .arg("-o")
        .arg("ServerAliveCountMax=3");
    // Any extra args (e.g. `-p 2222`, `-i key`) go to ssh, before the host.
    for extra in args.iter().skip(3) {
        cmd.arg(extra);
    }
    cmd.arg(host).arg("luvus");
    if let Some(name) = session::active_name() {
        cmd.arg("--session").arg(name);
    } else if session::explicit_session_requested() {
        cmd.arg("--session").arg(session::DEFAULT_SESSION_NAME);
    }
    cmd.arg("remote-client-bridge").stderr(Stdio::inherit());
    Ok(cmd)
}

/// Retry path for POSIX remote hosts whose non-interactive SSH PATH omits the
/// per-user directory selected by the official installer. The ordinary bare
/// command is always attempted first, preserving existing Windows SSH behavior.
fn remote_fallback_ssh_command(args: &[String]) -> Result<Command> {
    let host = args
        .get(2)
        .ok_or_else(|| anyhow!("usage: luvus --remote <host> [ssh args]"))?;
    let mut cmd = Command::new("ssh");
    cmd.arg("-T")
        .arg("-o")
        .arg("ServerAliveInterval=15")
        .arg("-o")
        .arg("ServerAliveCountMax=3");
    for extra in args.iter().skip(3) {
        cmd.arg(extra);
    }

    let mut bridge_args = Vec::new();
    let name;
    if let Some(active) = session::active_name() {
        name = active;
        bridge_args.extend(["--session", name.as_str()]);
    } else if session::explicit_session_requested() {
        bridge_args.extend(["--session", session::DEFAULT_SESSION_NAME]);
    }
    bridge_args.push("remote-client-bridge");
    // The remote login shell need not be POSIX, so the search runs under `sh`.
    let line = machine::command::posix_script(REMOTE_FALLBACK_SCRIPT, &bridge_args)?;
    cmd.arg(host).arg(line).stderr(Stdio::inherit());
    Ok(cmd)
}

/// Finds Luvus in the official installer's locations and execs it with this
/// script's arguments.
const REMOTE_FALLBACK_SCRIPT: &str = r#"for luvus_bin in "$HOME/.local/bin/luvus" "$HOME/.cargo/bin/luvus" "$HOME/.nix-profile/bin/luvus" /usr/local/bin/luvus /opt/homebrew/bin/luvus /home/linuxbrew/.linuxbrew/bin/luvus; do
  if [ -x "$luvus_bin" ]; then exec "$luvus_bin" "$@"; fi
done
printf '%s\n' 'luvus remote: executable not found in common install locations' >&2
exit 127"#;

fn server_running(sock: &Path) -> bool {
    ipc::transport::endpoint_exists(sock, Duration::from_millis(50))
}

#[cfg(unix)]
fn spawn_server() -> Result<()> {
    session::spawn_session_server(session::active_name().as_deref()).map_err(anyhow::Error::msg)
}

#[cfg(windows)]
fn spawn_server() -> Result<()> {
    use std::os::windows::process::CommandExt;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("server")
        .env_remove("LUVUS_SOCKET_PATH")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP — preserve Windows launch.
        .creation_flags(0x0000_0008 | 0x0000_0200);
    command.spawn()?;
    Ok(())
}

fn wait_for_socket(sock: &Path) -> Result<()> {
    wait_for_socket_with_timeout(sock, Duration::from_secs(5))
}

/// Bound startup readiness without stopping a server that may still restore.
fn wait_for_socket_with_timeout(sock: &Path, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if server_running(sock) {
            #[cfg(unix)]
            if server_version_with_timeout(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(100)),
            )
            .is_ok()
            {
                return Ok(());
            }
            #[cfg(windows)]
            return Ok(());
        }
        thread::sleep(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(50)),
        );
    }
    Err(anyhow!(
        "luvus server did not become ready in time; it may still be starting, retry when ready"
    ))
}

/// `luvus server <start|stop|restart|status>` — manage the background server.
/// Bare `luvus server` (no subcommand) is the internal headless role that
/// `spawn_server` launches via the detached launcher; users use subcommands.
fn server_cmd(args: &[String]) -> Result<()> {
    let Some(command) = args.get(2).map(String::as_str) else {
        return ipc::server::run(); // internal role: run the server in the foreground
    };
    let context = i18n::cli::Context::configured();
    let options = &args[3..];
    match (command, options) {
        ("start", []) => server_start(context),
        ("stop", []) => server_stop(context),
        ("restart", []) => server_restart(context),
        ("restart", [flag]) if flag == "--all" => server_restart_all(context),
        ("status", []) => server_status(context),
        ("update-manifest", []) => update_manifest(context),
        other => {
            eprintln!("{}: {}", context.text("unknown server command"), other.0);
            eprintln!(
                "{}",
                i18n::cli::help(
                    "usage: luvus server <start|stop|restart [--all]|status|update-manifest>",
                    context.language(),
                )
            );
            std::process::exit(2);
        }
    }
}

/// The published agent-detection manifest index (`luvus.dev/manifests/index.json`).
#[derive(serde::Deserialize)]
struct ManifestIndex {
    files: Vec<String>,
}

/// `luvus server update-manifest` — fetch the latest agent-detection manifests
/// and merge them in, so detection keeps up with agent-CLI UI changes without a
/// binary release. Files land in the **managed** manifest dir (never touching a
/// user's own manifests) and apply live if a server is running, else on next
/// start. The source is `https://luvus.dev/manifests` (override with
/// `$LUVUS_MANIFEST_URL`, e.g. a `file://` dir for testing).
fn update_manifest(context: i18n::cli::Context) -> Result<()> {
    let base = std::env::var("LUVUS_MANIFEST_URL")
        .unwrap_or_else(|_| "https://luvus.dev/manifests".to_string());
    let index_url = format!("{base}/index.json");
    let index_body = crate::module::discovery::http_get(&index_url)
        .map_err(|e| anyhow!("could not fetch the manifest index ({index_url}): {e}"))?;
    let index: ManifestIndex = serde_json::from_str(&index_body)
        .map_err(|e| anyhow!("bad manifest index at {index_url}: {e}"))?;

    let managed = persist::manifests_dir().join("managed");
    std::fs::create_dir_all(&managed)
        .map_err(|e| anyhow!("cannot create {}: {e}", managed.display()))?;

    let (mut written, mut skipped) = (0usize, 0usize);
    for name in &index.files {
        // Only plain `<agent>.toml` names — never a path that could escape the dir.
        let bad = !name.ends_with(".toml")
            || name.contains('/')
            || name.contains('\\')
            || name.contains("..");
        if bad {
            eprintln!(
                "{}: {name}",
                context.text("skipping suspicious manifest name")
            );
            skipped += 1;
            continue;
        }
        let body = match crate::module::discovery::http_get(&format!("{base}/{name}")) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("{} {name}: {e}", context.text("skipping"));
                skipped += 1;
                continue;
            }
        };
        // Reject a garbled download before it can land in the managed dir.
        if !crate::detect::manifest_parses(&body) {
            eprintln!(
                "{} {name}: {}",
                context.text("skipping"),
                context.text("not a valid detection manifest")
            );
            skipped += 1;
            continue;
        }
        std::fs::write(managed.join(name), body.as_bytes())
            .map_err(|e| anyhow!("cannot write {name}: {e}"))?;
        written += 1;
    }
    println!(
        "{} {written} {}{} -> {}",
        context.text("updated"),
        context.text("detection manifest(s)"),
        if skipped > 0 {
            format!(", {skipped} {}", context.text("skipped"))
        } else {
            String::new()
        },
        managed.display()
    );

    // Apply live if a server is up; otherwise the new rules load on next start.
    match crate::cli::send_request("manifest.reload", serde_json::json!({})) {
        Ok(v) => {
            let n = v
                .get("result")
                .and_then(|r| r.get("rules"))
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            println!(
                "{} ({n} {}) - {}",
                context.text("reloaded into the running server"),
                context.text("rules active"),
                context.text("no restart needed")
            );
        }
        Err(_) => println!(
            "{}",
            context.text("no server running - the update loads on next start")
        ),
    }
    Ok(())
}

/// Spawn the detached server if one isn't already up.
fn server_start(context: i18n::cli::Context) -> Result<()> {
    let sock = persist::client_socket_path();
    if server_running(&sock) {
        #[cfg(unix)]
        wait_for_socket(&sock)?;
        print_server_card(context, context.text("running"), None, &sock);
        return Ok(());
    }
    spawn_server()?;
    wait_for_socket(&sock)?;
    print_server_card(
        context,
        context.text("started"),
        Some(env!("CARGO_PKG_VERSION")),
        &sock,
    );
    Ok(())
}

fn server_stop(context: i18n::cli::Context) -> Result<()> {
    let sock = persist::client_socket_path();
    if send_server_stop()? {
        // The server acks before it actually exits, so wait for it to release the
        // socket — then `stop` returning means it's really down (and a following
        // `status` reports "not running", not a half-shutdown "running").
        wait_for_shutdown(&sock)?;
        print_server_card(context, context.text("server stopped"), None, &sock);
    } else {
        print_server_card(
            context,
            context.text("no luvus server running"),
            None,
            &sock,
        );
    }
    Ok(())
}

/// Stop (if running), wait for the socket to close, then start a fresh server —
/// the way to load a newly-installed binary without rebooting a live session.
fn server_restart(context: i18n::cli::Context) -> Result<()> {
    let sock = persist::client_socket_path();
    if send_server_stop()? {
        wait_for_shutdown(&sock)?;
    }
    spawn_server()?;
    wait_for_socket(&sock)?;
    print_server_card(
        context,
        context.text("restarted"),
        Some(env!("CARGO_PKG_VERSION")),
        &sock,
    );
    Ok(())
}

/// Restart every server that was running when the command began. Stopped
/// namespaces remain stopped. The selected session is deliberately last so a
/// command launched from one of its panes updates every sibling first.
fn server_restart_all(context: i18n::cli::Context) -> Result<()> {
    let current = session::display_name();
    let sessions = restart_all_targets(&current, session::list_sessions()?);
    if sessions.is_empty() {
        let sock = persist::client_socket_path();
        print_server_card(
            context,
            context.text("no luvus server running"),
            None,
            &sock,
        );
        return Ok(());
    }

    let mut errors = Vec::new();
    for info in sessions {
        let selected = (!info.default).then_some(info.name.as_str());
        let restarted = if info.name == current {
            session::restart_session_via_helper(selected)
        } else {
            session::restart_session(selected)
        };
        match restarted {
            Ok(restarted) => print_server_card_for(
                context,
                context.text("restarted"),
                Some(env!("CARGO_PKG_VERSION")),
                &session::client_socket_path_for(selected),
                &restarted.name,
            ),
            Err(error) => errors.push(format!("{}: {error}", info.name)),
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(anyhow!(errors.join("; ")))
    }
}

fn restart_all_targets(
    current: &str,
    mut sessions: Vec<session::SessionInfo>,
) -> Vec<session::SessionInfo> {
    sessions.retain(|info| info.running);
    sessions.sort_by_key(|info| info.name == current);
    sessions
}

/// Poll (bounded) until the server releases its socket, so `stop`/`restart`
/// return only once the old server is truly gone.
fn wait_for_shutdown(_sock: &Path) -> Result<()> {
    let api = persist::socket_path();
    let client = persist::client_socket_path();
    for _ in 0..50 {
        if !ipc::transport::endpoint_exists(&api, Duration::from_millis(100))
            && !ipc::transport::endpoint_exists(&client, Duration::from_millis(100))
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(anyhow!(
        "luvus server did not stop in time; refusing to start a second server"
    ))
}

/// Report whether a server is up and, if so, the version it's *running* — which
/// can differ from this binary when a new install hasn't been restarted yet.
fn server_status(context: i18n::cli::Context) -> Result<()> {
    let sock = persist::client_socket_path();
    if !server_running(&sock) {
        print_server_card(context, context.text("not running"), None, &sock);
        return Ok(());
    }
    match server_version() {
        Ok(running) => {
            print_server_card(context, context.text("running"), Some(&running), &sock);
            let binary = env!("CARGO_PKG_VERSION");
            if running != binary {
                println!(
                    "  {} v{binary} — {}",
                    context.text("note: this binary is"),
                    context.text("run `luvus server restart` to load it")
                );
            }
        }
        Err(error) => {
            return Err(anyhow!(
                "luvus {}: {error}",
                context.text("server is running but did not answer")
            ));
        }
    }
    Ok(())
}

fn print_server_card(
    context: i18n::cli::Context,
    state: &str,
    version: Option<&str>,
    socket: &Path,
) {
    let session = session::display_name();
    print_server_card_for(context, state, version, socket, &session);
}

fn print_server_card_for(
    context: i18n::cli::Context,
    state: &str,
    version: Option<&str>,
    socket: &Path,
    session: &str,
) {
    let socket = socket.display().to_string();
    let version = version.map(|value| format!("v{value}"));
    let mut rows = vec![
        (context.text("status"), state),
        (context.text("session"), session),
    ];
    if let Some(version) = version.as_deref() {
        rows.push((context.text("version"), version));
    }
    rows.push((context.text("socket"), socket.as_str()));
    cli::print_status_card("Luvus server", &rows);
}

fn print_detached_status(context: i18n::cli::Context) {
    let session = session::display_name();
    print_detached_status_for(context, &session);
}

fn print_detached_status_for(context: i18n::cli::Context, session: &str) {
    let runtime = format!("{} + {}", context.text("server"), context.text("panes"));
    let rows = [
        (context.text("status"), context.text("detached")),
        (context.text("session"), session),
        (runtime.as_str(), context.text("running")),
    ];
    cli::print_status_card("Luvus session", &rows);
}

/// Send `server.stop` to a running server; returns whether one was present.
fn send_server_stop() -> Result<bool> {
    send_server_stop_with_timeouts(SERVER_CONTROL_TIMEOUT, SERVER_RECOVERY_TIMEOUT)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum RecoveryEvidence {
    RequireConfirmation,
    ConfirmedUnresponsive,
}

fn send_server_stop_with_timeouts(
    control_timeout: Duration,
    recovery_timeout: Duration,
) -> Result<bool> {
    send_server_stop_with_evidence(
        control_timeout,
        recovery_timeout,
        RecoveryEvidence::RequireConfirmation,
    )
}

fn send_server_stop_with_evidence(
    control_timeout: Duration,
    recovery_timeout: Duration,
    evidence: RecoveryEvidence,
) -> Result<bool> {
    let client_socket = persist::client_socket_path();
    let api = persist::socket_path();
    let (conn, timed_out) = match ipc::transport::connect_timeout(&api, control_timeout) {
        Ok(conn) => (Some(conn), false),
        Err(error) => match ipc::transport::connect_timeout(&client_socket, control_timeout) {
            Ok(conn) => (Some(conn), error.kind() == io::ErrorKind::TimedOut),
            Err(client_error) if client_error.kind() == io::ErrorKind::TimedOut => (None, true),
            Err(_) if error.kind() == io::ErrorKind::TimedOut => (None, true),
            Err(_) => return Ok(false),
        },
    };
    let pid = conn
        .as_ref()
        .and_then(|conn| conn.server_pid().ok())
        .or_else(persist::ServerPidFile::read);
    drop(conn);

    if timed_out {
        if evidence == RecoveryEvidence::RequireConfirmation
            && server_control_request_with_timeout("ping", recovery_timeout).is_ok()
        {
            return Err(anyhow!(
                "luvus endpoint is busy but the server remains responsive; refusing to force-stop"
            ));
        }
        return force_stop_unresponsive(pid, &client_socket);
    }

    let response = match server_control_request_with_timeout("server.stop", control_timeout) {
        Ok(response) => response,
        Err(error) => {
            // A mute app loop still accepts on dedicated listener threads.
            // One short probe: if both endpoints are already gone, stop won.
            // Otherwise reclaim the stoppable process instead of hanging attach.
            if !ipc::transport::endpoint_exists(&api, Duration::from_millis(50))
                && !ipc::transport::endpoint_exists(&client_socket, Duration::from_millis(50))
            {
                return Ok(true);
            }
            // A reachable server may simply have missed the ordinary one-second
            // acknowledgement deadline under load. Confirm the control plane is
            // still mute with a longer ping before taking the destructive path.
            if evidence == RecoveryEvidence::RequireConfirmation
                && server_control_request_with_timeout("ping", recovery_timeout).is_ok()
            {
                return Err(anyhow!(
                    "luvus server did not acknowledge stop but remains responsive: {error}"
                ));
            }
            if !ipc::transport::endpoint_exists(&api, Duration::from_millis(50))
                && !ipc::transport::endpoint_exists(&client_socket, Duration::from_millis(50))
            {
                return Ok(true);
            }
            match force_stop_unresponsive(pid, &client_socket) {
                Ok(_) => return Ok(true),
                Err(recovery_error) => {
                    return Err(anyhow!(
                        "{error}; force-stop recovery failed: {recovery_error}"
                    ));
                }
            }
        }
    };
    let acknowledged = response
        .get("result")
        .and_then(|result| result.get("type"))
        .and_then(serde_json::Value::as_str)
        == Some("ok");
    if !acknowledged {
        return Err(anyhow!("luvus server returned an invalid stop response"));
    }
    Ok(true)
}

fn force_stop_unresponsive(pid: Option<u32>, sock: &Path) -> Result<bool> {
    let Some(pid) = pid else {
        return Err(anyhow!(
            "luvus server did not answer and no process id is available to force-stop"
        ));
    };
    if !platform::is_stoppable_luvus_pid(pid) {
        return Err(anyhow!(
            "luvus server did not answer and pid {pid} is not a stoppable Luvus process"
        ));
    }
    if let Err(error) = platform::force_terminate(pid) {
        if platform::is_stoppable_luvus_pid(pid) {
            return Err(anyhow!("failed to force-stop luvus pid {pid}: {error}"));
        }
    }
    wait_for_shutdown(sock)?;
    Ok(true)
}

/// Ask the running server its version via `ping`.
fn server_version() -> Result<String> {
    server_version_with_timeout(SERVER_CONTROL_TIMEOUT)
}

fn server_version_with_timeout(timeout: Duration) -> Result<String> {
    let response = server_control_request_with_timeout("ping", timeout)?;
    response
        .get("result")
        .and_then(|result| result.get("version"))
        .and_then(serde_json::Value::as_str)
        .map(String::from)
        .ok_or_else(|| anyhow!("luvus server returned an invalid ping response"))
}

/// Perform one lifecycle request with a bounded response wait. This keeps
/// `status`, `stop`, and `restart` responsive when a socket exists but the app
/// loop cannot answer, including through Windows named pipes.
fn server_control_request_with_timeout(
    method: &str,
    timeout: Duration,
) -> Result<serde_json::Value> {
    let mut stream = ipc::transport::connect_timeout(&persist::socket_path(), timeout)
        .map_err(|error| anyhow!("cannot connect to luvus server: {error}"))?;
    writeln!(stream, r#"{{"id":"1","method":"{method}","params":{{}}}}"#)?;
    let frame = ipc::api::read_response_frame_with_deadline(&mut stream, timeout)?;
    let response: serde_json::Value = serde_json::from_str(&frame)
        .map_err(|error| anyhow!("invalid server control response: {error}"))?;
    if response.get("id").and_then(serde_json::Value::as_str) != Some("1") {
        return Err(anyhow!("server control response id does not match request"));
    }
    if let Some(error) = response.get("error") {
        return Err(anyhow!("server rejected control request: {error}"));
    }
    Ok(response)
}

fn run(terminal: &mut DefaultTerminal) -> Result<bool> {
    let (tx, rx) = mpsc::channel::<AppEvent>();

    let size = terminal.size()?;
    // Rough initial PTY size; the first draw resizes it to the exact pane rect.
    let cols = size.width.saturating_sub(34).max(20);
    let rows = size.height.saturating_sub(4).max(4);

    // `--local` still exposes the control API, so it must obey the same
    // single-server ownership rules as the headless server.
    let state_dir = persist::ensure_server_session_dir()?;
    let startup_lock = ipc::transport::acquire_server_startup_lock(&state_dir)?;
    let sock = persist::socket_path();
    let client_sock = persist::client_socket_path();
    if ipc::transport::endpoint_exists(&sock, Duration::from_millis(50))
        || ipc::transport::endpoint_exists(&client_sock, Duration::from_millis(50))
    {
        return Err(anyhow!(
            "a Luvus server is already active for {}; use `luvus` to attach to it",
            state_dir.display()
        ));
    }

    let events = ipc::api::new_bus();
    let api_listener = ipc::api::bind_server(&sock, &startup_lock)?;

    // Advertise the socket before spawning panes so they inherit LUVUS_SOCKET_PATH.
    ipc::api::set_socket_path(sock.clone());
    // This process owns the session directory. Remove staging files from a
    // previous crash before restore can launch anything they name.
    crate::terminal::program_resume::remove_staged_resume_files(&state_dir);
    let mut app = match App::restore_or_new(cols, rows, tx.clone()) {
        Ok(app) => app,
        Err(err) => {
            drop(api_listener);
            let _ = remove_unbound_socket(&sock);
            return Err(err);
        }
    };
    app.events = events.clone();
    app.set_color_mode(ipc::protocol::truecolor_supported());
    // This process owns the terminal here, so measure cells once at startup the
    // way an attaching client reports them after its handshake. Without this a
    // local session that never resizes would split on the fallback aspect.
    let (cell_width_px, cell_height_px) = ipc::protocol::local_cell_pixels();
    app.set_client_cell_pixels(cell_width_px, cell_height_px);
    let probe = if app.wants_host_color_probe() {
        terminal::theme_probe::probe()
    } else {
        terminal::theme_probe::ProbeResult::default()
    };
    if let Some(colors) = probe.colors.as_ref() {
        app.apply_terminal_colors(colors);
    }
    // --local has no host placement encoder, so it never asks the terminal
    // about graphics and never advertises child drawing support.
    app.host_draw
        .store(false, std::sync::atomic::Ordering::Release);
    #[cfg(not(windows))]
    let partial = probe.partial;
    let pending = probe.pending;
    // Match the client path: query colors before enabling input protocols, so
    // any interleaved bytes are ordinary keys that can be replayed losslessly.
    let _ = execute!(
        std::io::stdout(),
        EnableBracketedPaste,
        EnableMouseCapture,
        EnableFocusChange,
        crossterm::terminal::SetTitle(window_title())
    );
    #[cfg(windows)]
    let _windows_input_mode = terminal::host_input::enable_input_mode();
    push_key_protocol();
    {
        let tx = tx.clone();
        #[cfg(windows)]
        thread::spawn(move || input_loop(tx, pending));
        #[cfg(not(windows))]
        thread::spawn(move || input_loop(tx, pending, partial));
    }
    ipc::api::start_server(api_listener, tx.clone(), events);
    drop(startup_lock);
    app.run_module_startup_hooks(); // docs/13 §3.7 — same point as the server role

    // Background "update available" check (off if the user disabled it).
    if app.config.check_updates {
        update::spawn_check(tx.clone());
    }

    terminal.draw(|f| ui::render(f, &mut app))?;
    let mut last_draw = Instant::now();
    let mut last_save = Instant::now();
    let mut immediate_save_attempted = false;
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(ev) => {
                app.handle_event(ev); // --local redraws every loop, so ignore the dirty bool
                flush_local_commander_clipboard(&mut app);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // Coalesce any queued events before drawing.
        while let Ok(ev) = rx.try_recv() {
            app.handle_event(ev);
            flush_local_commander_clipboard(&mut app);
        }
        // Parked `wait.output` deadlines lapse on the tick (docs/81).
        app.tick_output_waits(Instant::now());
        app.tick_agent_waits(Instant::now());
        app.tick_agent_workflows(Instant::now());
        app.tick_backend_revision_waits(Instant::now());
        if app.should_quit || app.detach_requested {
            break;
        }

        if !app.persist_session_now {
            immediate_save_attempted = false;
        }
        // Closing the final project bypasses the debounce once. Failed writes
        // retain both flags and retry at the normal cadence instead of hot-looping.
        let immediate_save_due = app.persist_session_now && !immediate_save_attempted;
        let debounced_save_due = app.session_dirty && last_save.elapsed() > Duration::from_secs(2);
        if !app.session_save_inflight && (immediate_save_due || debounced_save_due) {
            immediate_save_attempted = app.persist_session_now;
            app.schedule_session_save();
            last_save = Instant::now();
        }

        // Cap redraws at ~60fps.
        let since = last_draw.elapsed();
        if since < Duration::from_millis(16) {
            thread::sleep(Duration::from_millis(16) - since);
        }
        app.detect_tick(Instant::now());
        for msg in app.pending_notify.drain(..) {
            emit_notification(&msg);
        }
        if let Some(signal) = app.pending_sound.take() {
            emit_sound(signal);
        }
        if let Some(url) = app.pending_open_url.take() {
            crate::platform::open_url(&url);
        }
        if let Some(text) = app.pending_clipboard.take() {
            let notify = tx.clone();
            emit_clipboard_tracked_to(&text, clipboard::local_completion(), move || {
                let _ = notify.send(AppEvent::LocalClipboardSucceeded);
            });
        }
        if let Some(notification) = clipboard::take_notification() {
            emit_notification(notification);
        }
        app.tick_toast(Instant::now());
        app.tick_copy_highlight(Instant::now());
        app.tick_search_flash(Instant::now());
        app.tick_bar_notifications(Instant::now());
        // A forced redraw (resize / regained focus) wipes the terminal so the next
        // draw repaints every cell, healing damage ratatui's own diff can't see.
        if std::mem::take(&mut app.force_redraw) {
            clear_local_fullscreen(terminal)?;
        }
        // Don't touch the cursor here — ratatui shows + positions it once per
        // draw. A per-frame `Hide` flickered it on any activity.
        terminal.draw(|f| ui::render(f, &mut app))?;
        last_draw = Instant::now();
        // Re-arm PTY wake coalescing each frame (`--local` renders every loop
        // iteration, so the frame cadence is the re-arm cadence here).
        app.rearm_pty_notify();
    }

    let detached = app.detach_requested;
    let deadline = Instant::now() + Duration::from_secs(2);
    app.settle_shutdown_for_snapshot(&rx, deadline);
    app.finish_session_persistence_within(deadline.saturating_duration_since(Instant::now()));
    Ok(detached)
}

/// Invalidate the fullscreen display without a synchronous cursor query.
/// `Terminal::clear` queries the cursor, competing with the already-running
/// input thread for the reply. The next draw owns cursor positioning anyway.
fn clear_local_fullscreen<B: ratatui::backend::Backend>(
    terminal: &mut ratatui::Terminal<B>,
) -> std::result::Result<(), B::Error> {
    terminal.backend_mut().clear()?;
    // Reset both buffers while keeping the current-buffer index unchanged.
    // Otherwise an unchanged cell could be skipped after the physical clear.
    terminal.swap_buffers();
    terminal.swap_buffers();
    Ok(())
}

fn flush_local_commander_clipboard(app: &mut App) {
    if let Some(text) = app
        .commander
        .as_mut()
        .and_then(|commander| commander.pending_clipboard.take())
    {
        emit_clipboard(&text);
    }
}

/// Clean up a just-bound Unix socket before a local startup aborts. The caller
/// still owns the startup lock; Windows named pipes have no filesystem path.
fn remove_unbound_socket(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let _ = path;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }
}

fn input_loop(
    tx: Sender<AppEvent>,
    pending: Vec<Event>,
    #[cfg(not(windows))] partial: terminal::theme_probe::ColorAccumulator,
) {
    #[cfg(windows)]
    {
        crate::terminal::host_input::run_input_loop(pending, |event| send_input_event(&tx, event));
    }

    #[cfg(not(windows))]
    {
        terminal::theme_probe::run_input_loop(
            pending,
            partial,
            |event| send_input_event(&tx, event),
            |colors| tx.send(AppEvent::HostTerminalColors(colors)).is_ok(),
        );
    }
}

fn send_input_event(tx: &Sender<AppEvent>, event: Event) -> bool {
    app_event(event).is_none_or(|event| tx.send(event).is_ok())
}

fn app_event(event: Event) -> Option<AppEvent> {
    app_event_with_image(event, || {
        crate::platform::clipboard_image()
            .and_then(|png| crate::clipboard_image::stage_png(&png).ok())
    })
}

fn app_event_with_image(
    event: Event,
    image: impl FnOnce() -> Option<std::path::PathBuf>,
) -> Option<AppEvent> {
    match crate::terminal::host_key::normalize_platform_modifiers(event) {
        Event::Key(k) if crate::clipboard_image::is_image_paste_key(&k) => {
            image().map(AppEvent::PasteImage).or(Some(AppEvent::Key(k)))
        }
        Event::Key(k) => Some(AppEvent::Key(k)),
        Event::Mouse(m) => Some(AppEvent::Mouse(m)),
        Event::Resize(_, _) => Some(AppEvent::Resize),
        Event::Paste(s) => Some(AppEvent::Paste(s)),
        // Regained focus: treat like a resize to the current size, which forces
        // a full repaint and clears any stale cells from a move/expose.
        Event::FocusGained => crossterm::terminal::size().ok().map(|_| AppEvent::Resize),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
