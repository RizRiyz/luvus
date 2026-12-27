//! Query the real terminal's foreground, background, and ANSI palette.
//!
//! Probing is deliberately outside `ui::theme`: this module owns terminal I/O,
//! while the theme module only turns a palette into UI colors. A probe can read
//! keyboard bytes interleaved with OSC replies, so those bytes are decoded and
//! returned to the caller instead of being injected back through `TIOCSTI`
//! (which modern Linux kernels commonly reject).

use ratatui::crossterm::event::Event;
#[cfg(any(unix, test))]
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::{Deserialize, Serialize};

#[cfg(unix)]
mod input;
#[cfg(unix)]
pub(crate) use input::run_input_loop;

/// Colors reported by the terminal that is displaying a luvus client.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalColors {
    pub fg: [u8; 3],
    pub bg: [u8; 3],
    pub palette: [[u8; 3]; 16],
    /// Bit `n` is set only when the host actually reported ANSI color `n`.
    /// Missing slots stay unset so a probe cannot invent a hardcoded palette.
    #[serde(default = "reported_palette_mask")]
    pub palette_mask: u16,
}

fn reported_palette_mask() -> u16 {
    u16::MAX
}

/// A completed probe plus any input that arrived while replies were read.
#[derive(Default)]
pub struct ProbeResult {
    pub colors: Option<TerminalColors>,
    pub pending: Vec<Event>,
    /// Colors already parsed before the probe returned, including a partial
    /// foreground or background that a later reply can complete.
    #[cfg(any(unix, test))]
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) partial: ColorAccumulator,
}

/// ANSI palette slots forwarded to pane queries. The 256-color cube is not
/// part of the host's designed palette and is left to the child terminal.
#[cfg(any(unix, test))]
const PALETTE_QUERIES: core::ops::Range<u8> = 0..16;

/// The single query inventory used for emission, raw splitting, and late replies.
/// Prefixes end at the OSC parameter separator, independent of color encoding.
#[cfg(any(unix, test))]
fn requested_reply_prefixes() -> &'static [String] {
    static PREFIXES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    PREFIXES.get_or_init(|| {
        [10, 11]
            .into_iter()
            .map(|command| format!("\x1b]{command};"))
            .chain(PALETTE_QUERIES.map(|index| format!("\x1b]4;{index};")))
            .collect()
    })
}
/// Unsupported terminals must not add a visible pause to attachment.
#[cfg(unix)]
const PROBE_TIMEOUT_MS: u64 = 50;

/// Query the terminal. The caller must already have enabled raw mode.
#[cfg(unix)]
pub fn probe() -> ProbeResult {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    // A nested luvus PTY does not answer palette queries. More importantly,
    // skipping here makes the common development path instantaneous.
    if std::env::var_os("LUVUS_ENV").as_deref() == Some(std::ffi::OsStr::new("1")) {
        return ProbeResult::default();
    }

    let stdin_fd = std::io::stdin().as_raw_fd();
    // Never consume input that was already waiting before the query began.
    if fd_readable(stdin_fd, 0) {
        return ProbeResult::default();
    }

    let mut stdout = std::io::stdout();
    if write!(stdout, "{}", color_query_sequence()).is_err() || stdout.flush().is_err() {
        return ProbeResult::default();
    }

    let deadline = Instant::now() + Duration::from_millis(PROBE_TIMEOUT_MS);
    let mut bytes = Vec::with_capacity(1024);
    while bytes.len() < 4096 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let wait_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        if !fd_readable(stdin_fd, wait_ms) {
            break;
        }
        let mut chunk = [0u8; 256];
        match std::io::stdin().read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                bytes.extend_from_slice(&chunk[..n]);
                if complete_color_responses(&bytes) >= requested_reply_prefixes().len() {
                    break;
                }
            }
        }
    }

    let (responses, input) = split_responses_and_input(&bytes);
    let partial = accumulate_osc_responses(&responses);
    ProbeResult {
        colors: partial.complete(),
        pending: decode_pending_input(&input),
        partial,
    }
}

#[cfg(unix)]
fn fd_readable(fd: std::os::fd::RawFd, timeout_ms: i32) -> bool {
    use std::time::{Duration, Instant};

    let mut poll_fd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let deadline =
        (timeout_ms >= 0).then(|| Instant::now() + Duration::from_millis(timeout_ms as u64));
    let mut remaining = timeout_ms;
    loop {
        // SAFETY: `poll_fd` contains only the borrowed descriptor supplied by
        // the caller. The timeout is bounded by the probe's existing deadline.
        let result = unsafe { libc::poll(&mut poll_fd, 1, remaining) };
        if result > 0 {
            return poll_fd.revents & libc::POLLIN != 0;
        }
        if result == 0 {
            return false;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return false;
        }
        let Some(deadline) = deadline else {
            continue;
        };
        let remaining_duration = deadline.saturating_duration_since(Instant::now());
        if remaining_duration.is_zero() {
            return false;
        }
        remaining = remaining_duration.as_millis().clamp(1, i32::MAX as u128) as i32;
        poll_fd.revents = 0;
    }
}

#[cfg(not(unix))]
pub fn probe() -> ProbeResult {
    ProbeResult::default()
}

#[cfg(unix)]
const GRAPHICS_QUERY: &[u8] = b"\x1b_Gi=1917,a=q,t=d,f=24,s=1,v=1;AAAA\x1b\\";
#[cfg(unix)]
const CELL_SIZE_QUERY: &[u8] = b"\x1b[16t";

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostReport {
    Graphics(bool),
}

#[cfg(unix)]
type HostReportHandler = Box<dyn Fn(HostReport) + Send>;

#[cfg(unix)]
fn host_report_slot() -> &'static std::sync::Mutex<Option<HostReportHandler>> {
    static SLOT: std::sync::OnceLock<std::sync::Mutex<Option<HostReportHandler>>> =
        std::sync::OnceLock::new();
    SLOT.get_or_init(|| std::sync::Mutex::new(None))
}

#[cfg(unix)]
pub(crate) fn set_host_report_handler(handler: impl Fn(HostReport) + Send + 'static) {
    *host_report_slot()
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(Box::new(handler));
}

#[cfg(unix)]
fn notify_host_report(report: HostReport) {
    let handler = host_report_slot()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    if let Some(handler) = handler {
        handler(report);
        *host_report_slot()
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(handler);
    }
}

/// The one-pixel query is `i=1917`. Other Kitty replies are still swallowed so
/// they cannot become keys, but only this id changes host support.
#[cfg(any(unix, test))]
pub(crate) fn parse_probe_graphics(data: &[u8]) -> Option<bool> {
    let marker = b"\x1b_Gi=1917;";
    let start = data
        .windows(marker.len())
        .position(|window| window == marker)?;
    let body = &data[start + marker.len()..];
    let end = body
        .iter()
        .position(|byte| *byte == 0x07)
        .or_else(|| body.windows(2).position(|window| window == b"\x1b\\"))?;
    let body = &body[..end];
    if body.starts_with(b"OK") {
        Some(true)
    } else if body.is_empty() {
        None
    } else {
        Some(false)
    }
}

/// `CSI 6 ; height ; width t`. Zero and implausible sizes are not a cell size.
#[cfg(any(unix, test))]
pub(crate) fn parse_cell_size_report(data: &[u8]) -> Option<(u16, u16)> {
    let marker = b"\x1b[6;";
    let start = data
        .windows(marker.len())
        .position(|window| window == marker)?;
    let body = &data[start + marker.len()..];
    let end = body.iter().position(|byte| *byte == b't')?;
    let text = std::str::from_utf8(&body[..end]).ok()?;
    let mut parts = text.split(';');
    let height: u16 = parts.next()?.parse().ok()?;
    let width: u16 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || width == 0 || height == 0 || width > 1024 || height > 1024 {
        return None;
    }
    Some((width, height))
}

#[cfg(unix)]
pub(crate) fn note_graphics_reply(bytes: &[u8]) {
    if let Some(supported) = parse_probe_graphics(bytes) {
        notify_host_report(HostReport::Graphics(supported));
    }
}

/// A Graphics or cell-size answer is recognised in keyboard input only for this
/// long after the question was written. Outside that window `ESC _ G` and
/// `ESC [ 6 ;` are ordinary keys, so typing can never be taken for an answer.
#[cfg(unix)]
const HOST_REPLY_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(unix)]
static GRAPHICS_ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `[graphics, cell size]` answer deadlines. The probe writes from the
/// handshake or render thread while the input thread reads, so production
/// shares one slot per process. Tests run filters in parallel threads.
#[cfg(unix)]
type ReplyWindows = std::sync::Mutex<[Option<std::time::Instant>; 2]>;

#[cfg(all(unix, not(test)))]
fn with_reply_windows<R>(visit: impl FnOnce(&ReplyWindows) -> R) -> R {
    static WINDOWS: ReplyWindows = std::sync::Mutex::new([None, None]);
    visit(&WINDOWS)
}

#[cfg(all(unix, test))]
fn with_reply_windows<R>(visit: impl FnOnce(&ReplyWindows) -> R) -> R {
    thread_local! {
        static WINDOWS: ReplyWindows = const { std::sync::Mutex::new([None, None]) };
    }
    WINDOWS.with(visit)
}

/// Accept a late answer of this kind until the window closes. `false` closes it.
#[cfg(unix)]
pub(crate) fn set_host_reply_window(graphics: bool, open: bool) {
    with_reply_windows(|windows| {
        windows.lock().unwrap_or_else(|error| error.into_inner())[usize::from(!graphics)] =
            open.then(|| std::time::Instant::now() + HOST_REPLY_WINDOW);
    });
}

/// Whether keyboard input may currently contain this kind of answer.
#[cfg(unix)]
pub(crate) fn host_reply_expected(graphics: bool) -> bool {
    with_reply_windows(|windows| {
        windows.lock().unwrap_or_else(|error| error.into_inner())[usize::from(!graphics)]
            .is_some_and(|until| std::time::Instant::now() < until)
    })
}

/// Terminals known to lack Kitty graphics are never asked. macOS Terminal
/// prints the unknown query as text. Windows Terminal, which also hosts WSL
/// shells and sets no `TERM_PROGRAM`, does not draw Kitty images.
#[cfg(unix)]
fn host_lacks_kitty_graphics(read_env: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    match read_env("TERM_PROGRAM") {
        Some(program) => program == "Apple_Terminal",
        None => read_env("WT_SESSION").is_some(),
    }
}

/// Ask about Kitty graphics after the input reader owns stdin. The answer
/// arrives as input and is reported through [`set_host_report_handler`].
/// Returns `false` when nothing was written because this process already
/// asked, runs nested inside Luvus, or cannot draw graphics.
pub(crate) fn request_kitty_graphics(out: &mut impl std::io::Write) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        if GRAPHICS_ASKED.swap(true, std::sync::atomic::Ordering::AcqRel)
            || std::env::var_os("LUVUS_ENV").is_some()
            || host_lacks_kitty_graphics(|name| std::env::var_os(name))
        {
            return Ok(false);
        }
        set_host_reply_window(true, true);
        out.write_all(GRAPHICS_QUERY)?;
        out.flush()?;
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        let _ = out;
        Ok(false)
    }
}

/// Ask this display whether it draws Kitty graphics. `None` means there was no
/// answer. Pending events are ordinary input that arrived beside the reply.
pub fn probe_kitty_graphics() -> (Option<bool>, Vec<Event>) {
    #[cfg(unix)]
    {
        GRAPHICS_ASKED.store(true, std::sync::atomic::Ordering::Release);
        if host_lacks_kitty_graphics(|name| std::env::var_os(name)) {
            return (None, Vec::new());
        }
        let Some(bytes) =
            read_host_query(GRAPHICS_QUERY, |data| parse_probe_graphics(data).is_some())
        else {
            return (None, Vec::new());
        };
        let answer = parse_probe_graphics(&bytes);
        let input = strip_completed_host_response(&bytes, true);
        // A slow terminal may answer after the bounded wait. Strip a completed
        // answer before closing the window, so an immediate reply cannot become
        // typing when the persistent filter sees it later.
        set_host_reply_window(true, answer.is_none());
        (answer, decode_pending_input(&input))
    }
    #[cfg(not(unix))]
    {
        (None, Vec::new())
    }
}

/// Measure cell pixels. Call this only when graphics are available and ioctl
/// reported no size. This does not guess a size.
pub fn probe_host_cell_size() -> (Option<(u16, u16)>, Vec<Event>) {
    #[cfg(unix)]
    {
        let Some(bytes) = read_host_query(CELL_SIZE_QUERY, |data| {
            parse_cell_size_report(data).is_some()
        }) else {
            return (None, Vec::new());
        };
        let size = parse_cell_size_report(&bytes);
        let input = strip_completed_host_response(&bytes, false);
        set_host_reply_window(false, size.is_none());
        (size, decode_pending_input(&input))
    }
    #[cfg(not(unix))]
    {
        (None, Vec::new())
    }
}

#[cfg(any(unix, test))]
fn strip_completed_host_response(data: &[u8], graphics: bool) -> Vec<u8> {
    let marker = if graphics {
        b"\x1b_Gi=1917;".as_slice()
    } else {
        b"\x1b[6;".as_slice()
    };
    let Some(start) = data
        .windows(marker.len())
        .position(|window| window == marker)
    else {
        return data.to_vec();
    };
    let body_start = start + marker.len();
    let body = &data[body_start..];
    let body_len = if graphics {
        // The reply ends at its first terminator. A later BEL is typing.
        let bel = body
            .iter()
            .position(|byte| *byte == 0x07)
            .map(|index| index + 1);
        let st = body
            .windows(2)
            .position(|window| window == b"\x1b\\")
            .map(|index| index + 2);
        match (bel, st) {
            (Some(bel), Some(st)) => Some(bel.min(st)),
            (bel, st) => bel.or(st),
        }
    } else {
        body.iter().position(|byte| *byte == b't').map(|i| i + 1)
    };
    let Some(body_len) = body_len else {
        return data.to_vec();
    };
    let response_end = body_start + body_len;
    let mut input = Vec::with_capacity(data.len().saturating_sub(response_end));
    input.extend_from_slice(&data[..start]);
    input.extend_from_slice(&data[response_end..]);
    input
}

#[cfg(unix)]
fn read_host_query(query: &[u8], settled: impl Fn(&[u8]) -> bool) -> Option<Vec<u8>> {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    if std::env::var_os("LUVUS_ENV").is_some() {
        return None;
    }
    let stdin_fd = std::io::stdin().as_raw_fd();
    if fd_readable(stdin_fd, 0) {
        return None;
    }
    let mut stdout = std::io::stdout();
    if stdout.write_all(query).is_err() || stdout.flush().is_err() {
        return None;
    }
    let deadline = Instant::now() + Duration::from_millis(PROBE_TIMEOUT_MS);
    let mut bytes = Vec::new();
    while bytes.len() < 4096 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let wait_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        if !fd_readable(stdin_fd, wait_ms) {
            break;
        }
        let mut chunk = [0u8; 256];
        match std::io::stdin().read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                bytes.extend_from_slice(&chunk[..read]);
                if settled(&bytes) {
                    break;
                }
            }
        }
    }
    Some(bytes)
}

#[cfg(any(unix, test))]
fn is_color_response_start(data: &[u8]) -> bool {
    requested_reply_prefixes()
        .iter()
        .any(|prefix| data.starts_with(prefix.as_bytes()))
}

#[cfg(any(unix, test))]
fn osc_end(data: &[u8]) -> Option<usize> {
    let mut i = 2;
    while i < data.len() {
        if data[i] == 0x07 {
            return Some(i + 1);
        }
        if data[i] == 0x1b && data.get(i + 1) == Some(&b'\\') {
            return Some(i + 2);
        }
        i += 1;
    }
    None
}

/// Separate only the OSC replies luvus requested. Other bytes remain input.
#[cfg(any(unix, test))]
fn split_responses_and_input(data: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut responses = Vec::with_capacity(data.len());
    let mut input = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let rest = &data[i..];
        if is_color_response_start(rest) {
            if let Some(len) = osc_end(rest) {
                responses.extend_from_slice(&rest[..len]);
                i += len;
                continue;
            }
            // Hand the prefix to the persistent input filter, so a reply split
            // across the probe deadline is still recognized with its late tail.
            input.extend_from_slice(rest);
            break;
        }
        input.push(data[i]);
        i += 1;
    }
    (responses, input)
}

#[cfg(any(unix, test))]
fn complete_color_responses(data: &[u8]) -> usize {
    let mut count = 0;
    let mut i = 0;
    while i < data.len() {
        if is_color_response_start(&data[i..]) {
            if let Some(len) = osc_end(&data[i..]) {
                count += 1;
                i += len;
                continue;
            }
        }
        i += 1;
    }
    count
}

/// OSC 10/11/4 query written by the initial probe and by focus re-queries.
///
/// DEC 2031 (`CSI ?2031h` / `CSI ?996n`) is intentionally absent. Crossterm
/// 0.29 treats `CSI ? ... n` as an unfinished sequence and keeps those bytes
/// in its parser buffer, so a color-scheme report would swallow later input.
#[cfg(any(unix, test))]
pub(crate) fn color_query_sequence() -> String {
    let mut query = String::new();
    for prefix in requested_reply_prefixes() {
        query.push_str(prefix);
        query.push('?');
        query.push('\u{7}');
    }
    query
}

/// Streaming host-color assembly. Unreported palette slots stay zero and
/// unset in `palette_mask` instead of being replaced by a default VGA table.
#[cfg(any(unix, test))]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ColorAccumulator {
    fg: Option<[u8; 3]>,
    bg: Option<[u8; 3]>,
    palette: [[u8; 3]; 16],
    mask: u16,
}

#[cfg(any(unix, test))]
impl ColorAccumulator {
    pub(crate) fn push_sequence(&mut self, sequence: &[u8]) {
        let text = String::from_utf8_lossy(sequence);
        let Some(body) = text.strip_prefix("\u{1b}]") else {
            return;
        };
        let body = body.split(['\u{7}', '\u{1b}']).next().unwrap_or(body);
        if let Some(value) = body.strip_prefix("10;") {
            if let Some(rgb) = parse_rgb_value(value) {
                self.fg = Some(rgb);
            }
        } else if let Some(value) = body.strip_prefix("11;") {
            if let Some(rgb) = parse_rgb_value(value) {
                self.bg = Some(rgb);
            }
        } else if let Some(rest) = body.strip_prefix("4;") {
            let Some((index, color)) = rest.split_once(';') else {
                return;
            };
            let Ok(index) = index.parse::<usize>() else {
                return;
            };
            if index < self.palette.len() {
                if let Some(rgb) = parse_rgb_value(color) {
                    self.palette[index] = rgb;
                    self.mask |= 1 << index;
                }
            }
        }
    }

    pub(crate) fn complete(&self) -> Option<TerminalColors> {
        Some(TerminalColors {
            fg: self.fg?,
            bg: self.bg?,
            palette: self.palette,
            palette_mask: self.mask,
        })
    }
}

#[cfg(any(unix, test))]
fn accumulate_osc_responses(data: &[u8]) -> ColorAccumulator {
    let mut colors = ColorAccumulator::default();
    let mut i = 0;
    while i < data.len() {
        if is_color_response_start(&data[i..]) {
            if let Some(len) = osc_end(&data[i..]) {
                colors.push_sequence(&data[i..i + len]);
                i += len;
                continue;
            }
        }
        i += 1;
    }
    colors
}

#[cfg(all(test, unix))]
#[test]
fn terminals_without_kitty_graphics_are_never_asked() {
    let lacks = |vars: &[(&str, &str)]| {
        host_lacks_kitty_graphics(|name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| std::ffi::OsString::from(value))
        })
    };
    assert!(lacks(&[("TERM_PROGRAM", "Apple_Terminal")]));
    assert!(lacks(&[("WT_SESSION", "0b8c")]), "Windows Terminal and WSL");
    assert!(!lacks(&[("TERM_PROGRAM", "ghostty")]));
    assert!(!lacks(&[
        ("TERM_PROGRAM", "WezTerm"),
        ("WT_SESSION", "0b8c")
    ]));
    assert!(!lacks(&[]), "unknown terminals may still answer");
}

#[cfg(test)]
fn parse_osc_responses(data: &[u8]) -> Option<TerminalColors> {
    accumulate_osc_responses(data).complete()
}

#[cfg(any(unix, test))]
pub(crate) fn parse_rgb_value(value: &str) -> Option<[u8; 3]> {
    // An alpha component, as in `rgba:rr/gg/bb/aa`, does not change the color.
    let (value, components) = match value.strip_prefix("rgba:") {
        Some(value) => (value, 4),
        None => (value.strip_prefix("rgb:")?, 3),
    };
    let value = value.split(['\x07', '\\']).next()?;
    if value.split('/').count() != components {
        return None;
    }
    let mut parts = value.split('/');
    let mut component = || parse_component(parts.next()?);
    let rgb = [component()?, component()?, component()?];
    if components == 4 {
        component()?;
    }
    Some(rgb)
}

#[cfg(any(unix, test))]
fn parse_component(value: &str) -> Option<u8> {
    let parsed = u16::from_str_radix(value, 16).ok()?;
    Some(match value.len() {
        1 => (parsed * 17) as u8,
        2 => parsed as u8,
        3 => (parsed >> 4) as u8,
        4 => (parsed >> 8) as u8,
        _ => return None,
    })
}

/// Compatibility defaults for the historical UI derivation test. Do not mark
/// these as reported host slots or expose them to child color queries.
#[cfg(test)]
pub(crate) fn default_ansi_palette(fg: [u8; 3], bg: [u8; 3]) -> [[u8; 3]; 16] {
    let luminance =
        |rgb: [u8; 3]| 0.2126 * rgb[0] as f32 + 0.7152 * rgb[1] as f32 + 0.0722 * rgb[2] as f32;
    if luminance(bg) < luminance(fg) {
        [
            bg,
            [204, 0, 0],
            [78, 154, 6],
            [196, 160, 0],
            [52, 101, 164],
            [117, 80, 123],
            [6, 152, 154],
            [211, 215, 207],
            [85, 87, 83],
            [239, 41, 41],
            [138, 226, 52],
            [252, 233, 79],
            [114, 159, 207],
            [173, 127, 168],
            [52, 226, 226],
            fg,
        ]
    } else {
        [
            [0, 0, 0],
            [170, 0, 0],
            [0, 110, 0],
            [170, 110, 0],
            [0, 0, 170],
            [110, 0, 110],
            [0, 110, 110],
            bg,
            [85, 85, 85],
            [255, 85, 85],
            [85, 255, 85],
            [255, 255, 85],
            [85, 85, 255],
            [255, 85, 255],
            [85, 255, 255],
            fg,
        ]
    }
}

/// Decode the legacy key sequences that can arrive before luvus enables mouse,
/// focus, bracketed-paste, and enhanced-keyboard reporting.
#[cfg(any(unix, test))]
fn decode_pending_input(data: &[u8]) -> Vec<Event> {
    let mut events = Vec::new();
    let mut i = 0;
    while i < data.len() {
        // A user Escape immediately before a reply is independent input, not
        // an Alt modifier applied to the reply's OSC introducer.
        if data[i] == 0x1b && is_color_response_start(&data[i + 1..]) {
            events.push(Event::Key(KeyCode::Esc.into()));
            i += 1;
            continue;
        }
        let (event, used) = decode_one(&data[i..]);
        if let Some(event) = event {
            events.push(Event::Key(event));
        }
        i += used.max(1);
    }
    events
}

#[cfg(any(unix, test))]
fn decode_one(data: &[u8]) -> (Option<KeyEvent>, usize) {
    let Some(&first) = data.first() else {
        return (None, 0);
    };
    match first {
        b'\x1b' => decode_escape(data),
        b'\r' => (Some(KeyCode::Enter.into()), 1),
        b'\t' => (Some(KeyCode::Tab.into()), 1),
        0x7f => (Some(KeyCode::Backspace.into()), 1),
        0 => (
            Some(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL)),
            1,
        ),
        1..=26 => (
            Some(KeyEvent::new(
                KeyCode::Char((first - 1 + b'a') as char),
                KeyModifiers::CONTROL,
            )),
            1,
        ),
        28..=31 => (
            Some(KeyEvent::new(
                KeyCode::Char((first - 28 + b'4') as char),
                KeyModifiers::CONTROL,
            )),
            1,
        ),
        _ => decode_char(data, KeyModifiers::NONE),
    }
}

#[cfg(any(unix, test))]
fn decode_char(data: &[u8], modifiers: KeyModifiers) -> (Option<KeyEvent>, usize) {
    for len in 1..=data.len().min(4) {
        if let Ok(value) = std::str::from_utf8(&data[..len]) {
            if let Some(ch) = value.chars().next() {
                let mut modifiers = modifiers;
                if ch.is_uppercase() {
                    modifiers |= KeyModifiers::SHIFT;
                }
                return (Some(KeyEvent::new(KeyCode::Char(ch), modifiers)), len);
            }
        }
    }
    (Some(KeyCode::Char('\u{fffd}').into()), 1)
}

#[cfg(any(unix, test))]
fn decode_escape(data: &[u8]) -> (Option<KeyEvent>, usize) {
    if data.len() == 1 {
        return (Some(KeyCode::Esc.into()), 1);
    }
    if data[1] == b'O' && data.len() >= 3 {
        let code = match data[2] {
            b'A' => KeyCode::Up,
            b'B' => KeyCode::Down,
            b'C' => KeyCode::Right,
            b'D' => KeyCode::Left,
            b'H' => KeyCode::Home,
            b'F' => KeyCode::End,
            b'P'..=b'S' => KeyCode::F(data[2] - b'P' + 1),
            _ => return (Some(KeyCode::Esc.into()), 1),
        };
        return (Some(code.into()), 3);
    }
    if data[1] == b'[' {
        if let Some(end) = data[2..].iter().position(|b| (0x40..=0x7e).contains(b)) {
            let used = end + 3;
            if let Some(event) = decode_csi(&data[2..used]) {
                return (Some(event), used);
            }
        }
        return (Some(KeyCode::Esc.into()), 1);
    }
    let (event, used) = decode_one(&data[1..]);
    let event = event.map(|mut event| {
        event.modifiers |= KeyModifiers::ALT;
        event
    });
    (event, used + 1)
}

#[cfg(any(unix, test))]
fn decode_csi(sequence: &[u8]) -> Option<KeyEvent> {
    let (&final_byte, params) = sequence.split_last()?;
    let text = std::str::from_utf8(params).ok()?;
    let mut values = text.split(';').filter_map(|part| part.parse::<u16>().ok());
    let first = values.next();
    let modifiers = values
        .next()
        .map(xterm_modifiers)
        .unwrap_or(KeyModifiers::NONE);
    let code = match final_byte {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        b'Z' => return Some(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)),
        b'P'..=b'S' => KeyCode::F(final_byte - b'P' + 1),
        b'~' => match first? {
            1 | 7 => KeyCode::Home,
            2 => KeyCode::Insert,
            3 => KeyCode::Delete,
            4 | 8 => KeyCode::End,
            5 => KeyCode::PageUp,
            6 => KeyCode::PageDown,
            11..=15 => KeyCode::F((first? - 10) as u8),
            17..=21 => KeyCode::F((first? - 11) as u8),
            23..=24 => KeyCode::F((first? - 12) as u8),
            _ => return None,
        },
        _ => return None,
    };
    Some(KeyEvent::new(code, modifiers))
}

#[cfg(any(unix, test))]
fn xterm_modifiers(value: u16) -> KeyModifiers {
    let bits = value.saturating_sub(1);
    let mut modifiers = KeyModifiers::NONE;
    if bits & 1 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if bits & 2 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if bits & 4 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    modifiers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graphics_probe_and_cell_size_reports_are_explicit() {
        assert_eq!(parse_probe_graphics(b"\x1b_Gi=1917;OK\x1b\\"), Some(true));
        assert_eq!(
            parse_probe_graphics(b"\x1b_Gi=1917;ENOTSUPPORTED\x07"),
            Some(false)
        );
        assert_eq!(parse_probe_graphics(b"\x1b_Gi=1917;OK"), None);
        assert_eq!(parse_probe_graphics(b"\x1b_Gi=4;OK\x1b\\"), None);
        assert_eq!(parse_cell_size_report(b"\x1b[6;20;10t"), Some((10, 20)));
        assert_eq!(parse_cell_size_report(b"\x1b[6;0;10t"), None);
        assert_eq!(parse_cell_size_report(b"\x1b[6;20;10"), None);
        assert_eq!(
            strip_completed_host_response(b"\x1b_Gi=1917;OK\x1b\\x", true),
            b"x"
        );
        assert_eq!(
            strip_completed_host_response(b"a\x1b_Gi=1917;OK\x07b", true),
            b"ab"
        );
        assert_eq!(
            strip_completed_host_response(b"\x1b_Gi=1917;OK\x1b\\typed\x07", true),
            b"typed\x07",
            "typing and a later Ctrl+G stay input"
        );
        assert_eq!(
            strip_completed_host_response(b"\x1b[6;20;10t!", false),
            b"!"
        );
        assert!(decode_pending_input(&strip_completed_host_response(
            b"\x1b_Gi=1917;OK\x1b\\",
            true,
        ))
        .is_empty());
        assert!(
            decode_pending_input(&strip_completed_host_response(b"\x1b[6;20;10t", false,))
                .is_empty()
        );
    }

    #[test]
    fn color_query_covers_the_shared_inventory_without_dec_2031() {
        let query = color_query_sequence();
        assert!(query.contains("\u{1b}]10;?\u{7}"));
        assert!(query.contains("\u{1b}]11;?\u{7}"));
        for index in 0..16 {
            assert!(
                query.contains(&format!("\u{1b}]4;{index};?\u{7}")),
                "missing ANSI slot {index}"
            );
        }
        assert!(!query.contains("2031"));
        assert!(!query.contains("?996"));
    }

    /// Known-failing diagnostic for the deferred host DEC 2031 work. Kept out
    /// of ordinary tests: Crossterm 0.29 currently retains the report and the
    /// following key. Run explicitly with `--features dev-tools` when revisiting
    /// upstream support; this PR intentionally does not enable host DEC 2031.
    #[cfg(all(unix, feature = "dev-tools"))]
    #[test]
    #[ignore = "known red: Crossterm 0.29 retains CSI ?997; host DEC 2031 stays disabled"]
    fn realtime_scheme_report_queries_palette_without_focus_and_preserves_input() {
        use std::io::{Read, Write};
        use std::time::Duration;

        const CHILD: &str = "LUVUS_TEST_REALTIME_SCHEME_REPORT";
        if std::env::var_os(CHILD).is_some() {
            ratatui::crossterm::terminal::enable_raw_mode().unwrap();
            print!("INPUT_READY");
            std::io::stdout().flush().unwrap();
            let mut keys = Vec::new();
            run_input_loop(
                Vec::new(),
                ColorAccumulator::default(),
                |event| {
                    let done = event == Event::Key(KeyCode::Char('!').into());
                    keys.push(event);
                    !done
                },
                |_| true,
            );
            ratatui::crossterm::terminal::disable_raw_mode().unwrap();
            assert_eq!(keys, vec![Event::Key(KeyCode::Char('!').into())]);
            return;
        }

        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .unwrap();
        let mut command = portable_pty::CommandBuilder::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "terminal::theme_probe::tests::realtime_scheme_report_queries_palette_without_focus_and_preserves_input",
            "--nocapture",
        ]);
        for (name, _) in std::env::vars_os() {
            let name = name.to_string_lossy();
            if name.starts_with("LUVUS_") || name.starts_with("WEZTERM_") {
                command.env_remove(name.as_ref());
            }
        }
        command.env(CHILD, "1");
        let mut child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let mut writer = pair.master.take_writer().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut output = Vec::new();
            let mut chunk = [0; 1024];
            let mut sent = false;
            while let Ok(n) = reader.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                output.extend_from_slice(&chunk[..n]);
                if !sent && output.windows(11).any(|s| s == b"INPUT_READY") {
                    sent = true;
                    writer.write_all(b"\x1b[?997;").unwrap();
                    writer.flush().unwrap();
                    std::thread::sleep(Duration::from_millis(5));
                    writer.write_all(b"2n!").unwrap();
                    writer.flush().unwrap();
                }
            }
            let _ = tx.send(output);
        });
        let output = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(output) => output,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("fragmented CSI ?997;2n blocked the sole input reader and following key: {error}");
            }
        };
        assert!(
            child.wait().unwrap().success(),
            "{}",
            String::from_utf8_lossy(&output)
        );
        let queries = color_query_sequence();
        assert!(
            output
                .windows(queries.len())
                .any(|s| s == queries.as_bytes()),
            "the report must query the host palette without a focus event"
        );
    }

    #[cfg(unix)]
    #[test]
    fn crossterm_adjacent_palette_replies_do_not_become_keys() {
        use std::io::{Read, Write};
        use std::time::Duration;

        const CHILD: &str = "LUVUS_TEST_ADJACENT_PALETTE_REPLY";
        const BYTES: &[u8] = b"\x1b]4;12;rgb:0707/6666/7878\x1b\\\x1b]4;6;rgb:6868/9d9d/6a6a\x07";
        if std::env::var_os(CHILD).is_some() {
            ratatui::crossterm::terminal::enable_raw_mode().unwrap();
            print!("INPUT_READY");
            std::io::stdout().flush().unwrap();
            let mut keys = Vec::new();
            run_input_loop(
                Vec::new(),
                ColorAccumulator::default(),
                |event| {
                    let done = matches!(
                        event,
                        Event::Key(KeyEvent {
                            code: KeyCode::Char('!'),
                            ..
                        })
                    );
                    keys.push(event);
                    !done
                },
                |_| true,
            );
            ratatui::crossterm::terminal::disable_raw_mode().unwrap();
            let text: String = keys
                .iter()
                .filter_map(|event| match event {
                    Event::Key(key) => match key.code {
                        KeyCode::Char(ch) => Some(ch),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            assert!(!text.contains("rgb:"), "{text} {keys:?}");
            assert!(!text.contains("4;12"), "{text}");
            assert!(!text.contains("4;6"), "{text}");
            assert_eq!(keys, vec![Event::Key(KeyCode::Char('!').into())]);
            return;
        }

        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .unwrap();
        let mut command = portable_pty::CommandBuilder::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "terminal::theme_probe::tests::crossterm_adjacent_palette_replies_do_not_become_keys",
            "--nocapture",
        ]);
        command.env(CHILD, "1");
        command.env_remove("LUVUS_ENV");
        let mut child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let mut writer = pair.master.take_writer().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut output = Vec::new();
            let mut chunk = [0; 1024];
            let mut sent = false;
            while let Ok(n) = reader.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                output.extend_from_slice(&chunk[..n]);
                if !sent && output.windows(11).any(|window| window == b"INPUT_READY") {
                    sent = true;
                    writer.write_all(BYTES).unwrap();
                    writer.flush().unwrap();
                    // Separate writes fragment the reply without sleeping. A
                    // 2ms sleep is often longer than the 40ms prefix hold on a
                    // busy macOS runner, and that releases ESC as a real key.
                    // Timed gaps belong to the in-process filter tests.
                    std::thread::sleep(Duration::from_millis(20));
                    for byte in BYTES {
                        writer.write_all(&[*byte]).unwrap();
                        writer.flush().unwrap();
                    }
                    writer.write_all(b"!").unwrap();
                    writer.flush().unwrap();
                    output.clear();
                }
            }
            let _ = tx.send(output);
        });
        let output = match rx.recv_timeout(Duration::from_secs(8)) {
            Ok(output) => output,
            Err(error) => {
                let _ = child.kill();
                panic!("adjacent palette reply leaked or wedged input: {error}");
            }
        };
        let status = child.wait().unwrap();
        assert!(status.success(), "{}", String::from_utf8_lossy(&output));
    }

    #[cfg(unix)]
    #[test]
    fn late_color_replies_do_not_become_pane_input() {
        use std::io::{Read, Write};
        use std::time::Duration;

        const CHILD: &str = "LUVUS_TEST_LATE_COLOR_REPLY";
        if std::env::var_os(CHILD).is_some() {
            ratatui::crossterm::terminal::enable_raw_mode().unwrap();
            let probe = probe();
            assert!(probe.colors.is_none());
            print!("PROBE_DONE");
            std::io::stdout().flush().unwrap();
            let mut keys = Vec::new();
            let mut latest = None;
            run_input_loop(
                probe.pending,
                probe.partial,
                |event| {
                    let done = matches!(
                        event,
                        Event::Key(KeyEvent {
                            code: KeyCode::Char('!'),
                            ..
                        })
                    );
                    keys.push(event);
                    !done
                },
                |colors| {
                    latest = Some(colors);
                    true
                },
            );
            let colors = latest.expect("late OSC replies must reach the color path");
            assert_eq!(colors.fg, [0x3c, 0x38, 0x36]);
            assert_eq!(colors.bg, [0xfb, 0xf1, 0xc7]);
            assert_eq!(colors.palette[1], [0xcc, 0x24, 0x1d]);
            assert_eq!(colors.palette_mask & (1 << 1), 1 << 1);
            ratatui::crossterm::terminal::disable_raw_mode().unwrap();
            assert_eq!(keys, vec![Event::Key(KeyCode::Char('!').into())]);
            return;
        }

        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .unwrap();
        let mut command = portable_pty::CommandBuilder::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "terminal::theme_probe::tests::late_color_replies_do_not_become_pane_input",
            "--nocapture",
        ]);
        command.env(CHILD, "1");
        command.env_remove("LUVUS_ENV");
        command.env_remove("LUVUS_SOCKET_PATH");
        command.env_remove("LUVUS_SESSION");
        let mut child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let mut writer = pair.master.take_writer().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut output = Vec::new();
            let mut chunk = [0; 1024];
            while let Ok(n) = reader.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                output.extend_from_slice(&chunk[..n]);
                if output
                    .windows(b"PROBE_DONE".len())
                    .any(|s| s == b"PROBE_DONE")
                {
                    // Deliberately reply only after the 50ms probe has returned.
                    writer.write_all(b"\x1b]10;rgb:3c3c/3838/3636\x1b\\\x1b]11;rgb:fbfb/f1f1/c7c7\x07\x1b]4;1;rgb:cccc/2424/1d1d\x1b\\!").unwrap();
                    writer.flush().unwrap();
                    output.clear();
                }
            }
            let _ = tx.send(output);
        });
        let output = match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(output) => output,
            Err(error) => {
                let _ = child.kill();
                panic!("isolated terminal test timed out: {error}");
            }
        };
        let status = child.wait().unwrap();
        assert!(status.success(), "{}", String::from_utf8_lossy(&output));
    }

    #[test]
    fn parses_st_and_bel_color_replies() {
        let response = b"\x1b]10;rgb:e7e7/e7e7/eded\x1b\\\
                         \x1b]11;rgb:1e1e/2020/3030\x07\
                         \x1b]4;4;rgb:8a8a/adad/f4f4\x1b\\";
        let colors = parse_osc_responses(response).unwrap();
        assert_eq!(colors.fg, [0xe7, 0xe7, 0xed]);
        assert_eq!(colors.bg, [0x1e, 0x20, 0x30]);
        assert_eq!(colors.palette[4], [0x8a, 0xad, 0xf4]);
        assert_eq!(
            super::parse_rgb_value("rgba:1e1e/2020/3030/ffff"),
            Some([0x1e, 0x20, 0x30])
        );
        for bad in ["rgba:1e/20/30", "rgb:1e/20/30/ff", "rgba:1e/20/30/zz"] {
            assert_eq!(super::parse_rgb_value(bad), None, "{bad}");
        }
    }

    #[test]
    fn separates_interleaved_input_without_injection() {
        let data = b"a\x1b]10;rgb:ff/ff/ff\x07\x1b[A\x1b]11;rgb:00/00/00\x1b\\";
        let (responses, input) = split_responses_and_input(data);
        assert_eq!(input, b"a\x1b[A");
        assert_eq!(complete_color_responses(&responses), 2);
        let events = decode_pending_input(&input);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0],
            Event::Key(KeyEvent {
                code: KeyCode::Char('a'),
                ..
            })
        ));
        assert!(matches!(
            events[1],
            Event::Key(KeyEvent {
                code: KeyCode::Up,
                ..
            })
        ));
    }

    #[test]
    fn pending_input_preserves_utf8_control_alt_and_modifiers() {
        let events = decode_pending_input("界\x03\x1bx\x1b[1;5D".as_bytes());
        assert_eq!(events.len(), 4);
        assert!(matches!(
            events[0],
            Event::Key(KeyEvent {
                code: KeyCode::Char('界'),
                ..
            })
        ));
        assert!(
            matches!(events[1], Event::Key(KeyEvent { code: KeyCode::Char('c'), modifiers, .. }) if modifiers == KeyModifiers::CONTROL)
        );
        assert!(
            matches!(events[2], Event::Key(KeyEvent { code: KeyCode::Char('x'), modifiers, .. }) if modifiers == KeyModifiers::ALT)
        );
        assert!(
            matches!(events[3], Event::Key(KeyEvent { code: KeyCode::Left, modifiers, .. }) if modifiers == KeyModifiers::CONTROL)
        );
    }
}
