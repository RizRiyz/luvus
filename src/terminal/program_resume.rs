//! Program Resume Protocol, OSC 7577 draft 0.5.
//!
//! A program may report a command that should replace an empty shell after a
//! server crash or machine reboot. The report is a hint: validation, process
//! identity, and launch all fail closed. This is deliberately separate from
//! OSC 7501 program status. The token and command arguments may contain
//! secrets, so debug output exposes only the program name.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

const CLOCK_SKEW: u64 = 60;
const SEQUENCE_LIMIT: usize = 8192;
const OPEN: &[u8] = b"\x1b]7577;";
const MAX_ARGS: usize = 64;
#[cfg(test)]
const TOKEN_MIN: usize = 22;
const TOKEN_MAX: usize = 64;
const KNOWN_NEEDS: &[&str] = &["pid", "time", "mac", "argv", "cwd", "clear", "need"];

/// How long an accepted record survives after its reporting process exits.
pub(crate) const EXIT_GRACE: Duration = Duration::from_secs(2);

/// A fresh per-PTY token. Debug output is redacted; only the child environment
/// receives the raw value.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ResumeToken([u8; TOKEN_MAX], u8);

impl ResumeToken {
    pub(crate) fn generate() -> Self {
        let mut raw = [0_u8; TOKEN_MAX];
        getrandom::fill(&mut raw).expect("operating-system randomness is available");
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
        for byte in &mut raw {
            *byte = alphabet[usize::from(*byte) % alphabet.len()];
        }
        Self(raw, TOKEN_MAX as u8)
    }

    #[cfg(test)]
    fn from_known(value: &str) -> Self {
        assert!(is_token(value));
        let mut bytes = [0_u8; TOKEN_MAX];
        bytes[..value.len()].copy_from_slice(value.as_bytes());
        Self(bytes, value.len() as u8)
    }

    pub(crate) fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0[..usize::from(self.1)]).unwrap_or("")
    }
}

impl fmt::Debug for ResumeToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ResumeToken([redacted])")
    }
}

/// One accepted resume command. Arguments stay private outside launch.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ResumeCommand {
    argv: Vec<String>,
    reported_cwd: Option<PathBuf>,
    owner_cwd: Option<PathBuf>,
    owner: u32,
    start: String,
    user: String,
    reported_at: u64,
    direct: bool,
    depth: u16,
}

impl ResumeCommand {
    pub(crate) fn program_name(&self) -> &str {
        self.argv
            .first()
            .map(|item| {
                Path::new(item)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(item.as_str())
            })
            .unwrap_or("program")
    }

    #[cfg(test)]
    pub(crate) fn argv(&self) -> &[String] {
        &self.argv
    }

    #[cfg(test)]
    pub(crate) fn reported_cwd(&self) -> Option<&Path> {
        self.reported_cwd.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn owner_cwd(&self) -> Option<&Path> {
        self.owner_cwd.as_deref()
    }

    /// Shell text used only when the resumed program is a foreground job inside
    /// an already-started interactive shell. Direct ownership launches argv.
    pub(crate) fn shell_source(&self) -> String {
        self.argv
            .iter()
            .map(|item| {
                if item.is_empty() {
                    "''".to_string()
                } else if item.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric()
                        || matches!(byte, b'-' | b'_' | b'.' | b'/' | b'=' | b',' | b'@')
                }) {
                    item.clone()
                } else {
                    format!("'{}'", item.replace('\'', "'\\''"))
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub(crate) fn to_private(&self) -> PrivateResume {
        PrivateResume {
            argv: self.argv.clone(),
            reported_cwd: self.reported_cwd.clone(),
            owner_cwd: self.owner_cwd.clone(),
            owner: self.owner,
            start: self.start.clone(),
            user: self.user.clone(),
            reported_at: self.reported_at,
            direct: self.direct,
            depth: self.depth,
        }
    }

    fn from_private(value: PrivateResume) -> Option<Self> {
        if !command_name(value.argv.first()?)
            || value
                .reported_cwd
                .as_deref()
                .is_some_and(|path| !path.is_absolute())
            || value
                .owner_cwd
                .as_deref()
                .is_some_and(|path| !path.is_absolute())
            || value.start.is_empty()
            || value.user.is_empty()
            || value.owner == 0
        {
            return None;
        }
        Some(Self {
            argv: value.argv,
            reported_cwd: value.reported_cwd,
            owner_cwd: value.owner_cwd,
            owner: value.owner,
            start: value.start,
            user: value.user,
            reported_at: value.reported_at,
            direct: value.direct,
            depth: value.depth,
        })
    }
}

impl fmt::Debug for ResumeCommand {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResumeCommand")
            .field("program", &self.program_name())
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}

/// Owner-only snapshot form. Never project it into session APIs or frames.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PrivateResume {
    pub argv: Vec<String>,
    #[serde(default)]
    pub reported_cwd: Option<PathBuf>,
    #[serde(default)]
    pub owner_cwd: Option<PathBuf>,
    pub owner: u32,
    pub start: String,
    pub user: String,
    pub reported_at: u64,
    #[serde(default)]
    pub direct: bool,
    #[serde(default)]
    pub depth: u16,
}

impl fmt::Debug for PrivateResume {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PrivateResume")
            .field(
                "program",
                &self.argv.first().map(String::as_str).unwrap_or("program"),
            )
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
struct OwnerRecord {
    latest: u64,
    command: Option<ResumeCommand>,
    expires_at: Option<std::time::Instant>,
}

/// Per-pane protocol state. The token is fixed for one PTY lifetime.
#[derive(Clone)]
pub(crate) struct ProgramResume {
    token: ResumeToken,
    stream: Stream,
    owners: HashMap<u32, OwnerRecord>,
    selected: Option<u32>,
    pending: Vec<Report>,
    /// Restored hints stay until a live report replaces them. Their old pid
    /// is already gone and must not expire the hint.
    frozen: bool,
}

impl fmt::Debug for ProgramResume {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProgramResume")
            .field("token", &self.token)
            .field("owners", &self.owners)
            .field("selected", &self.selected)
            .finish_non_exhaustive()
    }
}

impl ProgramResume {
    pub(crate) fn new() -> Self {
        Self {
            token: ResumeToken::generate(),
            stream: Stream::default(),
            owners: HashMap::new(),
            selected: None,
            pending: Vec::new(),
            frozen: false,
        }
    }

    pub(crate) fn token(&self) -> &str {
        self.token.as_str()
    }

    pub(crate) fn command(&self) -> Option<&ResumeCommand> {
        self.selected
            .and_then(|owner| self.owners.get(&owner))
            .and_then(|record| record.command.as_ref())
    }

    pub(crate) fn restore(private: Option<PrivateResume>) -> Self {
        let mut state = Self::new();
        if let Some(command) = private.and_then(ResumeCommand::from_private) {
            let owner = command.owner;
            state.owners.insert(
                owner,
                OwnerRecord {
                    latest: command.reported_at,
                    command: Some(command),
                    expires_at: None,
                },
            );
            state.selected = Some(owner);
            state.frozen = true;
        }
        state
    }

    pub(crate) fn install_private(&mut self, private: PrivateResume) {
        let token = self.token.clone();
        let stream = std::mem::take(&mut self.stream);
        let pending = std::mem::take(&mut self.pending);
        *self = Self::restore(Some(private));
        self.token = token;
        self.stream = stream;
        self.pending = pending;
        // The saved pid is already gone. Leave the hint eligible for the exit
        // grace so a failed launch is not retried forever.
        self.frozen = false;
    }

    pub(crate) fn clear_reports(&mut self) {
        self.owners.clear();
        self.pending.clear();
        self.selected = None;
        self.frozen = false;
    }

    pub(crate) fn ingest(&mut self, bytes: &[u8]) {
        if !enabled() {
            return;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        for body in self.stream.feed(bytes) {
            if let Some(report) = authenticate(&body, self.token.as_str(), now) {
                self.pending.push(report);
            }
        }
    }

    pub(crate) fn take_pending(&mut self) -> Vec<Report> {
        std::mem::take(&mut self.pending)
    }

    pub(crate) fn restore_pending(&mut self, reports: Vec<Report>) {
        let mut reports = reports;
        reports.append(&mut self.pending);
        self.pending = reports;
    }

    #[cfg(test)]
    fn feed_with_depth<F, D>(
        &mut self,
        bytes: &[u8],
        now: SystemTime,
        mut identity: F,
        mut depth: D,
    ) where
        F: FnMut(u32) -> Option<ProcessIdentity>,
        D: FnMut(u32, &str) -> Option<u16>,
    {
        let now = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        for body in self.stream.feed(bytes) {
            self.accept(&body, now, &mut identity, &mut depth);
        }
    }

    pub(crate) fn tick(&mut self, now: std::time::Instant) -> bool {
        let before = self.owners.len();
        self.owners
            .retain(|_, record| record.expires_at.is_none_or(|deadline| deadline > now));
        self.reselect();
        self.owners.len() != before
    }

    pub(crate) fn next_deadline(&self) -> Option<std::time::Instant> {
        self.owners
            .values()
            .filter_map(|record| record.expires_at)
            .min()
    }

    #[cfg(test)]
    fn accept<F, D>(&mut self, body: &[u8], now: u64, identity: &mut F, depth: &mut D)
    where
        F: FnMut(u32) -> Option<ProcessIdentity>,
        D: FnMut(u32, &str) -> Option<u16>,
    {
        let Some(report) = authenticate(body, self.token.as_str(), now) else {
            return;
        };
        let process = identity(report.pid);
        let rank = process
            .as_ref()
            .and_then(|process| depth(report.pid, &process.start));
        let _ = self.apply_observed(report, process, rank);
    }

    pub(crate) fn apply_observed(
        &mut self,
        report: Report,
        process: Option<ProcessIdentity>,
        rank: Option<u16>,
    ) -> bool {
        let previous_time = self.owners.get(&report.pid).map(|record| record.latest);
        if previous_time.is_some_and(|latest| report.time < latest) {
            return false;
        }
        let Some(action) = report.action else {
            self.unfreeze();
            self.owners.insert(
                report.pid,
                OwnerRecord {
                    latest: report.time,
                    command: None,
                    expires_at: None,
                },
            );
            self.reselect();
            return true;
        };
        let Some(process) = process else {
            return false;
        };
        if process.start.is_empty() || process.user.is_empty() {
            return false;
        }
        if matches!(action, ReportAction::Clear) {
            self.unfreeze();
            self.owners.insert(
                report.pid,
                OwnerRecord {
                    latest: report.time,
                    command: None,
                    expires_at: None,
                },
            );
            self.reselect();
            return true;
        }
        let ReportAction::Command { argv, cwd } = action else {
            return false;
        };
        let Some(rank) = rank else {
            return false;
        };
        self.unfreeze();
        self.owners.insert(
            report.pid,
            OwnerRecord {
                latest: report.time,
                command: Some(ResumeCommand {
                    argv,
                    reported_cwd: cwd.map(PathBuf::from),
                    owner_cwd: process.cwd.filter(|path| path.is_absolute()),
                    owner: report.pid,
                    start: process.start,
                    user: process.user,
                    reported_at: report.time,
                    direct: process.direct,
                    depth: rank,
                }),
                expires_at: None,
            },
        );
        self.reselect();
        true
    }

    fn unfreeze(&mut self) {
        if self.frozen {
            self.owners.clear();
            self.frozen = false;
        }
    }

    pub(crate) fn live_owners(&self) -> Vec<(u32, String)> {
        if self.frozen {
            return Vec::new();
        }
        self.owners
            .iter()
            .filter_map(|(pid, record)| {
                record
                    .command
                    .as_ref()
                    .map(|command| (*pid, command.start.clone()))
            })
            .collect()
    }

    pub(crate) fn note_owner(&mut self, pid: u32, alive: bool, now: std::time::Instant) -> bool {
        if self.frozen {
            return false;
        }
        let Some(record) = self.owners.get_mut(&pid) else {
            return false;
        };
        if record.command.is_none() {
            return false;
        }
        match (record.expires_at, alive) {
            (Some(_), true) => {
                record.expires_at = None;
                true
            }
            (None, false) => {
                record.expires_at = Some(now + EXIT_GRACE);
                true
            }
            _ => false,
        }
    }

    fn reselect(&mut self) {
        self.reselect_with(owner_depth);
    }

    fn reselect_with<D>(&mut self, _depth_of: D)
    where
        D: FnMut(u32, &str) -> Option<u16>,
    {
        let mut best: Option<(u32, u16)> = None;
        for (pid, record) in &self.owners {
            let Some(command) = record.command.as_ref() else {
                continue;
            };
            let depth = command.depth;
            match best {
                Some((_, current)) if current <= depth => {}
                _ => best = Some((*pid, depth)),
            }
        }
        self.selected = best.map(|(pid, _)| pid);
    }
}

/// Process facts required before a report can replace a record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProcessIdentity {
    pub start: String,
    pub user: String,
    pub cwd: Option<PathBuf>,
    pub direct: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Report {
    pub pid: u32,
    pub time: u64,
    pub action: Option<ReportAction>,
}

impl fmt::Debug for Report {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Report")
            .field("pid", &self.pid)
            .field("time", &self.time)
            .field("action", &self.action.as_ref().map(ReportAction::kind))
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum ReportAction {
    Clear,
    Command {
        argv: Vec<String>,
        cwd: Option<String>,
    },
}

impl ReportAction {
    fn kind(&self) -> &'static str {
        match self {
            Self::Clear => "clear",
            Self::Command { .. } => "command",
        }
    }
}

impl fmt::Debug for ReportAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.kind())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Frame {
    #[default]
    Ground,
    Escape {
        report: bool,
    },
    Osc(usize),
    Body,
    Discard {
        bel: bool,
    },
}

#[derive(Clone, Debug, Default)]
struct Stream {
    frame: Frame,
    body: Vec<u8>,
}

impl Stream {
    fn feed(&mut self, mut bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut reports = Vec::new();
        loop {
            if matches!(self.frame, Frame::Ground) {
                let skip = bytes
                    .iter()
                    .position(|byte| *byte == 0x1b)
                    .unwrap_or(bytes.len());
                bytes = &bytes[skip..];
            }
            let Some((&byte, rest)) = bytes.split_first() else {
                break;
            };
            bytes = rest;
            let frame = self.frame;
            if matches!(
                (frame, byte),
                (Frame::Escape { report: true }, b'\\') | (Frame::Body, 7)
            ) {
                let terminator = if byte == 7 { 1 } else { 2 };
                if OPEN.len() + self.body.len() + terminator <= SEQUENCE_LIMIT {
                    reports.push(std::mem::take(&mut self.body));
                }
                self.body.clear();
                self.frame = Frame::Ground;
                continue;
            }
            if matches!(frame, Frame::Escape { .. }) || matches!(byte, 7 | 0x18 | 0x1a) {
                self.body.clear();
            }
            self.frame = match (frame, byte) {
                (_, 0x1b) => Frame::Escape {
                    report: matches!(frame, Frame::Body),
                },
                (Frame::Escape { .. }, b']') => Frame::Osc(2),
                (Frame::Escape { .. }, b'P' | b'X' | b'^' | b'_') => Frame::Discard { bel: false },
                (Frame::Ground | Frame::Escape { .. }, _) | (_, 0x18 | 0x1a) => Frame::Ground,
                (Frame::Discard { bel: false }, _) => frame,
                (_, 7) => Frame::Ground,
                (Frame::Osc(index), byte) if byte == OPEN[index] && index + 1 == OPEN.len() => {
                    Frame::Body
                }
                (Frame::Osc(index), byte) if byte == OPEN[index] => Frame::Osc(index + 1),
                (Frame::Body, _) if OPEN.len() + self.body.len() + 1 < SEQUENCE_LIMIT => {
                    self.body.push(byte);
                    Frame::Body
                }
                _ => Frame::Discard { bel: true },
            };
        }
        reports
    }
}

fn authenticate(body: &[u8], token: &str, now: u64) -> Option<Report> {
    let end = body.len().checked_sub(b":mac=".len() + 64)?;
    let (signed, suffix) = body.split_at(end);
    let sent = suffix.strip_prefix(b":mac=")?;
    if !mac_matches(signed, token, sent) {
        return None;
    }
    let time = number(envelope(signed, b"time=")?)?;
    if now.abs_diff(time) > CLOCK_SKEW {
        return None;
    }
    let pid = number(envelope(signed, b"pid=")?)?;
    let action = std::str::from_utf8(signed).ok().and_then(parse_action);
    Some(Report { pid, time, action })
}

fn parse_action(body: &str) -> Option<ReportAction> {
    let mut seen = HashSet::from(["mac"]);
    let mut argv = None;
    let mut cwd = None;
    let mut clear = false;
    for pair in body.split(':') {
        let (key, value) = pair.split_once('=')?;
        if key.is_empty()
            || !key.bytes().all(|byte| byte.is_ascii_lowercase())
            || !seen.insert(key)
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.,+/=-".contains(&byte))
        {
            return None;
        }
        match key {
            "argv" => {
                let args = value
                    .split(',')
                    .take(MAX_ARGS + 1)
                    .map(decode_text)
                    .collect::<Option<Vec<_>>>()?;
                if args.is_empty() || args.len() > MAX_ARGS || !command_name(&args[0]) {
                    return None;
                }
                argv = Some(args);
            }
            "cwd" => {
                let dir = decode_text(value)?;
                if !Path::new(&dir).is_absolute() {
                    return None;
                }
                cwd = Some(dir);
            }
            "clear" if value == "1" => clear = true,
            "clear" => return None,
            "need" if !value.split(',').all(|key| KNOWN_NEEDS.contains(&key)) => return None,
            _ => {}
        }
    }
    match (clear, argv) {
        (true, None) if cwd.is_none() => Some(ReportAction::Clear),
        (false, Some(argv)) => Some(ReportAction::Command { argv, cwd }),
        _ => None,
    }
}

fn envelope<'a>(body: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let mut values = body
        .split(|byte| *byte == b':')
        .filter_map(|pair| pair.strip_prefix(key));
    let first = values.next()?;
    values.all(|value| value == first).then_some(first)
}

fn number<T: std::str::FromStr>(bytes: &[u8]) -> Option<T> {
    if bytes
        .first()
        .is_none_or(|byte| !matches!(byte, b'1'..=b'9'))
        || !bytes.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn mac_matches(body: &[u8], token: &str, sent: &[u8]) -> bool {
    let mut hasher = Sha256::new();
    hasher.update(body);
    hasher.update(b":");
    hasher.update(token.as_bytes());
    let digest = hasher.finalize();
    if sent.len() != 64
        || !sent
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return false;
    }
    let mut difference = 0_u8;
    for (index, byte) in digest.iter().enumerate() {
        let high = hex_value(sent[index * 2]);
        let low = hex_value(sent[index * 2 + 1]);
        let decoded = (high << 4) | low;
        difference |= decoded ^ byte;
    }
    difference == 0
}

fn hex_value(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        _ => 0xff,
    }
}

fn command_name(value: &str) -> bool {
    if value.is_empty() || value.starts_with('-') {
        return false;
    }
    let path = Path::new(value);
    if path.is_absolute() {
        return path.components().all(|component| {
            matches!(
                component,
                Component::RootDir | Component::Normal(_) | Component::Prefix(_)
            )
        });
    }
    !value.chars().any(std::path::is_separator)
        && matches!(path.components().next(), Some(Component::Normal(_)))
}

fn decode_text(value: &str) -> Option<String> {
    let mut padded = value.to_string();
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    let bytes = decode_base64(&padded)?;
    let canonical = encode_base64(&bytes);
    if value != canonical && value != canonical.trim_end_matches('=') {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    (!text.chars().any(char::is_control)).then_some(text)
}

fn decode_base64(value: &str) -> Option<Vec<u8>> {
    fn digit(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    if value.is_empty() {
        return Some(Vec::new());
    }
    let bytes = value.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.as_chunks::<4>().0 {
        let mut sextets = [0_u8; 4];
        let mut pad = 0_u8;
        for (index, byte) in chunk.iter().copied().enumerate() {
            if byte == b'=' {
                if index < 2 {
                    return None;
                }
                pad += 1;
            } else if pad != 0 {
                return None;
            } else {
                sextets[index] = digit(byte)?;
            }
        }
        let acc = (u32::from(sextets[0]) << 18)
            | (u32::from(sextets[1]) << 12)
            | (u32::from(sextets[2]) << 6)
            | u32::from(sextets[3]);
        if pad == 1 && acc & 0xff != 0 || pad == 2 && acc & 0xffff != 0 {
            return None;
        }
        out.push((acc >> 16) as u8);
        if pad < 2 {
            out.push((acc >> 8) as u8);
        }
        if pad == 0 {
            out.push(acc as u8);
        }
    }
    Some(out)
}

fn encode_base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let mut acc = 0_u32;
        for (index, byte) in chunk.iter().enumerate() {
            acc |= u32::from(*byte) << (16 - 8 * index);
        }
        for index in 0..=chunk.len() {
            out.push(ALPHABET[((acc >> (18 - 6 * index)) & 0x3f) as usize] as char);
        }
        for _ in chunk.len()..3 {
            out.push('=');
        }
    }
    out
}

fn owner_depth(pid: u32, start: &str) -> Option<u16> {
    if crate::platform::process_start_marker(pid).as_deref() != Some(start) {
        return None;
    }
    let mut depth = 0_u16;
    let mut current = pid;
    let mut seen = HashSet::new();
    loop {
        if !seen.insert(current) {
            return None;
        }
        match crate::platform::process_parent(current) {
            Some(parent) if parent != current && parent != 0 => {
                depth = depth.saturating_add(1);
                current = parent;
            }
            _ => return Some(depth),
        }
    }
}

pub(crate) fn current_user_marker() -> Option<String> {
    #[cfg(unix)]
    {
        let effective = unsafe { libc::geteuid() };
        let real = unsafe { libc::getuid() };
        (effective != 0 && effective == real).then(|| format!("unix:{effective}"))
    }
    #[cfg(windows)]
    {
        crate::platform::current_resume_user()
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

pub(crate) fn user_marker_matches(recorded: &str) -> bool {
    current_user_marker().is_some_and(|current| current == recorded)
}

static ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub(crate) fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn enabled() -> bool {
    ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) enum ResumeLaunchMode {
    Direct(Vec<String>),
    Shell(String),
}

pub(crate) struct ResumeLaunch {
    pub program: String,
    pub cwd: PathBuf,
    pub mode: ResumeLaunchMode,
}

/// A stored hint can be launched only when it named a cwd and this process is
/// still the same ordinary user. The working directory is the one observed
/// from the OS at accept time, then the pane directory.
pub(crate) fn launch_plan(record: &PrivateResume, pane_cwd: &Path) -> Option<ResumeLaunch> {
    let command = ResumeCommand::from_private(record.clone())?;
    if command.reported_cwd.is_none() || !user_marker_matches(&command.user) {
        return None;
    }
    let program = command.program_name().to_string();
    let cwd = command
        .owner_cwd
        .clone()
        .filter(|path| path.is_dir())
        .or_else(|| pane_cwd.is_dir().then(|| pane_cwd.to_path_buf()))?;
    let mode = if command.direct {
        ResumeLaunchMode::Direct(command.argv)
    } else {
        ResumeLaunchMode::Shell(command.shell_source())
    };
    Some(ResumeLaunch { program, cwd, mode })
}

/// Write an owner-only script whose body is the resume command. The shell is
/// asked to source this path, so the secret arguments never appear as typed
/// terminal input. The script removes itself after the command returns.
pub(crate) fn private_shell_script(body: &str) -> Option<std::path::PathBuf> {
    #[cfg(not(unix))]
    {
        let _ = body;
        return None;
    }
    #[cfg(unix)]
    {
        let path = private_script_path("sh")?;
        let contents = format!(
            "{body}\nrm -f {}\n",
            shell_quote(&path.display().to_string())
        );
        write_private(&path, contents.as_bytes()).then_some(path)
    }
}

/// Direct launch wrapper. `exec` replaces this shell, so the program is the
/// pane's first process. A failed `exec` continues the script and replaces it
/// with the user's shell instead of closing the pane.
pub(crate) fn private_exec_script(argv: &[String], shell: &str) -> Option<std::path::PathBuf> {
    #[cfg(not(unix))]
    {
        let _ = (argv, shell);
        return None;
    }
    #[cfg(unix)]
    {
        if argv.is_empty() || shell.is_empty() || shell.contains('\'') {
            return None;
        }
        let path = private_script_path("sh")?;
        let contents = direct_exec_body(&path.display().to_string(), argv, shell);
        write_private(&path, contents.as_bytes()).then_some(path)
    }
}

fn direct_exec_body(path: &str, argv: &[String], shell: &str) -> String {
    format!(
        "rm -f {}\nexec {}\nexec {}\n",
        shell_quote(path),
        argv.iter()
            .map(|item| shell_quote(item))
            .collect::<Vec<_>>()
            .join(" "),
        shell_quote(shell),
    )
}

fn private_script_path(extension: &str) -> Option<std::path::PathBuf> {
    let dir = crate::persist::session_dir();
    crate::persist::ensure_private_dir(&dir);
    let mut nonce = [0_u8; 8];
    getrandom::fill(&mut nonce).ok()?;
    let name = format!("resume-{}.{extension}", hex_bytes(&nonce));
    Some(dir.join(name))
}

fn hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

fn write_private(path: &Path, bytes: &[u8]) -> bool {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let Ok(mut file) = options.open(path) else {
        return false;
    };
    if file.write_all(bytes).is_err() || file.sync_all().is_err() {
        let _ = std::fs::remove_file(path);
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = file
            .metadata()
            .map(|meta| meta.permissions().mode() & 0o777)
            .unwrap_or(0o777);
        if mode != 0o600 {
            let _ = std::fs::remove_file(path);
            return false;
        }
    }
    true
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Confirm the reporting pid is this pane's descendant and an ordinary user.
pub(crate) fn observe_owner(
    root: u32,
    root_start: Option<&str>,
    pid: u32,
) -> Option<(ProcessIdentity, u16)> {
    if root == 0 || pid == 0 {
        return None;
    }
    let root_start = root_start?;
    let user = crate::platform::process_user_marker(pid)?;
    if current_user_marker().as_deref() != Some(user.as_str()) {
        return None;
    }
    let start = crate::platform::process_start_marker(pid)?;
    let mut depth = 0_u16;
    let mut current = pid;
    let mut seen = HashSet::new();
    let inside = loop {
        if current == root {
            break crate::platform::process_start_marker(root).as_deref() == Some(root_start);
        }
        if !seen.insert(current) || depth == 64 {
            break false;
        }
        match crate::platform::process_parent(current) {
            Some(parent) if parent != 0 && parent != current => {
                depth = depth.saturating_add(1);
                current = parent;
            }
            _ => break false,
        }
    };
    inside.then_some((
        ProcessIdentity {
            start,
            user,
            cwd: crate::platform::process_cwd(pid).filter(|path| path.is_absolute()),
            direct: pid == root,
        },
        depth,
    ))
}

#[cfg(test)]
fn is_token(value: &str) -> bool {
    (TOKEN_MIN..=TOKEN_MAX).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    const TOKEN: &str = "dummy-token-replace-me";
    const TIME: u64 = 1_795_543_200;
    const NVIM: &str = "pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b";
    const LAZYGIT: &str = "pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1";
    const WRAPPED: &str = "pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94:mac=e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65";
    const CLEAR: &str = "pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93";

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    fn feed(body: &str, now: u64) -> ProgramResume {
        let mut state = ProgramResume::restore(None);
        state.token = ResumeToken::from_known(TOKEN);
        state.feed_with_depth(
            &frame(body),
            at(now),
            |_| {
                Some(ProcessIdentity {
                    start: "start".into(),
                    user: "unix:1000".into(),
                    cwd: Some(PathBuf::from("/observed")),
                    direct: false,
                })
            },
            |_, _| Some(1),
        );
        state
    }

    fn frame(body: &str) -> Vec<u8> {
        [OPEN, body.as_bytes(), b"\x1b\\"].concat()
    }

    #[test]
    fn published_reports_select_the_program() {
        let nvim = feed(NVIM, TIME);
        assert_eq!(nvim.command().unwrap().program_name(), "nvim");
        assert_eq!(nvim.command().unwrap().argv()[1], "-S");
        assert!(nvim.command().unwrap().reported_cwd().is_none());
        assert_eq!(
            nvim.command().unwrap().owner_cwd(),
            Some(Path::new("/observed"))
        );

        let lazygit = feed(LAZYGIT, TIME);
        assert_eq!(lazygit.command().unwrap().program_name(), "lazygit");
        assert_eq!(
            lazygit.command().unwrap().reported_cwd(),
            Some(Path::new("/home/user/src/project"))
        );

        let wrapped = feed(WRAPPED, TIME);
        assert_eq!(
            wrapped.command().unwrap().argv(),
            &[
                "resume-wrap".to_string(),
                "ssh".to_string(),
                "devbox".to_string()
            ]
        );
        let mut cleared = feed(NVIM, TIME);
        cleared.feed_with_depth(&frame(CLEAR), at(TIME), |_| identity(1), |_, _| Some(1));
        assert!(cleared.command().is_none());
        let mut refused = feed(NVIM, TIME);
        refused.feed_with_depth(&frame(CLEAR), at(TIME), |_| None, |_, _| Some(1));
        assert_eq!(refused.command().unwrap().program_name(), "nvim");
    }

    #[test]
    fn skew_bad_mac_and_malformed_input_do_not_replace_a_record() {
        let mut state = feed(NVIM, TIME);
        let kept = state.command().unwrap().clone();
        let mut forged = NVIM.to_string();
        forged.replace_range(forged.len() - 1.., "0");
        for (body, now) in [
            (forged.as_str(), TIME),
            (CLEAR, TIME + 61),
            (CLEAR, TIME - 61),
            (NVIM, TIME - 1),
        ] {
            state.feed_with_depth(&frame(body), at(now), |_| None, |_, _| Some(1));
            assert_eq!(state.command(), Some(&kept));
        }
        let mut within_skew = feed(NVIM, TIME);
        within_skew.feed_with_depth(
            &frame(CLEAR),
            at(TIME + 60),
            |_| identity(1),
            |_, _| Some(1),
        );
        assert!(within_skew.command().is_none());
        let mut early = ProgramResume::restore(None);
        early.token = ResumeToken::from_known(TOKEN);
        early.feed_with_depth(&frame(NVIM), at(TIME - 60), |_| identity(1), |_, _| Some(1));
        assert_eq!(early.command().unwrap().program_name(), "nvim");
    }

    #[test]
    fn malformed_report_keeps_the_time_gate() {
        let mut state = feed(NVIM, TIME);
        let duplicate = format!("pid=74877:time={}:argv=bnZpbQ==:argv=bnZpbQ==", TIME + 1);
        let body = format!("{duplicate}:mac={}", mac_for_test(&duplicate));
        state.feed_with_depth(&frame(&body), at(TIME + 1), |_| identity(1), |_, _| Some(1));
        assert!(state.command().is_none());
        state.feed_with_depth(&frame(NVIM), at(TIME + 1), |_| identity(1), |_, _| Some(1));
        assert!(
            state.command().is_none(),
            "an older report must not pass the tombstone"
        );
    }

    fn mac_for_test(body: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(body.as_bytes());
        hasher.update(b":");
        hasher.update(TOKEN.as_bytes());
        hex_bytes(&hasher.finalize())
    }

    #[test]
    fn secrets_do_not_appear_in_debug_output() {
        let state = feed(NVIM, TIME);
        let rendered = format!("{state:?}");
        assert!(!rendered.contains(TOKEN));
        assert!(!rendered.contains("8f2c1d.vim"));
        assert!(rendered.contains("nvim"));
        let private = state.command().unwrap().to_private();
        let private_debug = format!("{private:?}");
        assert!(!private_debug.contains("8f2c1d.vim"));
        let uppercase = vec![b'A'; 64];
        assert!(!mac_matches(b"pid=1:time=2", TOKEN, &uppercase));
    }

    #[test]
    fn ancestor_beats_a_deeper_report() {
        let mut state = ProgramResume::restore(None);
        state.token = ResumeToken::from_known(TOKEN);
        state.feed_with_depth(&frame(WRAPPED), at(TIME), |_| identity(3), |_, _| Some(4));
        state.feed_with_depth(&frame(LAZYGIT), at(TIME), |_| identity(1), |_, _| Some(1));
        assert_eq!(state.command().unwrap().program_name(), "lazygit");
    }

    fn identity(depth: u16) -> Option<ProcessIdentity> {
        let _ = depth;
        Some(ProcessIdentity {
            start: "start".into(),
            user: "unix:1000".into(),
            cwd: None,
            direct: false,
        })
    }

    #[test]
    fn tokens_are_unique_url_safe_and_bounded() {
        let first = ResumeToken::generate();
        let second = ResumeToken::generate();
        assert_ne!(first.as_str(), second.as_str());
        assert!(is_token(first.as_str()));
    }

    #[test]
    fn direct_wrapper_execs_the_program_and_falls_back_only_if_exec_fails() {
        let text = direct_exec_body(
            "/tmp/resume.sh",
            &["nvim".into(), "-S".into(), "a b".into()],
            "/bin/zsh",
        );
        assert_eq!(
            text,
            "rm -f '/tmp/resume.sh'\nexec 'nvim' '-S' 'a b'\nexec '/bin/zsh'\n"
        );
    }

    #[test]
    fn long_sequences_are_accepted_until_the_limit() {
        let mut stream = Stream::default();
        let body = vec![b'a'; SEQUENCE_LIMIT - OPEN.len() - 2];
        assert_eq!(stream.feed(&[OPEN, &body, b"\x1b\\"].concat()).len(), 1);
        assert!(stream.feed(&[OPEN, &body, b"a\x1b\\"].concat()).is_empty());
    }
}
