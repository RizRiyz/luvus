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
const MAX_PENDING_REPORTS: usize = 32;
const MAX_PENDING_BYTES: usize = 64 * 1024;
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

#[derive(Clone)]
struct QueuedReport {
    seq: u64,
    report: Report,
}

/// Per-pane protocol state. The token is fixed for one PTY lifetime.
#[derive(Clone)]
pub(crate) struct ProgramResume {
    token: ResumeToken,
    stream: Stream,
    owners: HashMap<u32, OwnerRecord>,
    selected: Option<u32>,
    pending: Vec<QueuedReport>,
    next_seq: u64,
    /// Bumped when reports are cleared or the PTY identity is replaced, so an
    /// in-flight observation cannot land on a later state.
    epoch: u64,
    /// Private launcher files for one foreground resume. Removed on exit,
    /// disable, or spawn failure.
    cleanup: Vec<PathBuf>,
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
            next_seq: 0,
            epoch: 0,
            cleanup: Vec::new(),
            frozen: false,
        }
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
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
        let next_seq = self.next_seq;
        let cleanup = std::mem::take(&mut self.cleanup);
        let epoch = self.epoch;
        *self = Self::restore(Some(private));
        self.token = token;
        self.stream = stream;
        self.pending = pending;
        self.next_seq = next_seq;
        self.cleanup = cleanup;
        self.epoch = epoch;
        // The saved pid is already gone. Leave the hint eligible for the exit
        // grace so a failed launch is not retried forever.
        self.frozen = false;
    }

    pub(crate) fn track_cleanup(&mut self, paths: Vec<PathBuf>) {
        self.cleanup.extend(paths);
    }

    pub(crate) fn take_cleanup(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.cleanup)
    }

    pub(crate) fn clear_reports(&mut self) {
        self.delete_cleanup();
        self.owners.clear();
        self.pending.clear();
        self.selected = None;
        self.frozen = false;
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn delete_cleanup(&mut self) {
        for path in self.cleanup.drain(..) {
            let _ = std::fs::remove_file(path);
        }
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
                self.push_report(report);
            }
        }
    }

    #[cfg(test)]
    fn ingest_at(&mut self, bytes: &[u8], now: u64) {
        for body in self.stream.feed(bytes) {
            if let Some(report) = authenticate(&body, self.token.as_str(), now) {
                self.push_report(report);
            }
        }
    }

    pub(crate) fn take_pending(&mut self) -> Vec<Report> {
        let mut pending = std::mem::take(&mut self.pending);
        pending.sort_by_key(|item| item.seq);
        pending.into_iter().map(|item| item.report).collect()
    }

    /// Put an in-flight batch back ahead of reports that arrived while it was
    /// away. Equal timestamps keep the later arrival, so an older command
    /// cannot replace a same-second clear that landed in between.
    pub(crate) fn restore_pending(&mut self, reports: Vec<Report>) {
        let newer = std::mem::take(&mut self.pending);
        for report in reports {
            self.push_report(report);
        }
        for queued in newer {
            self.push_report(queued.report);
        }
    }

    fn push_report(&mut self, report: Report) {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        if let Some(existing) = self
            .pending
            .iter_mut()
            .find(|item| item.report.pid == report.pid)
        {
            if report.time >= existing.report.time {
                existing.report = report;
                existing.seq = seq;
            }
        } else {
            self.pending.push(QueuedReport { seq, report });
        }
        self.trim_pending();
    }

    fn trim_pending(&mut self) {
        while self.pending.len() > 1
            && (self.pending.len() > MAX_PENDING_REPORTS
                || self.pending_bytes() > MAX_PENDING_BYTES)
        {
            let Some(oldest) = self
                .pending
                .iter()
                .enumerate()
                .min_by_key(|(_, queued)| (queued.report.time, queued.seq))
                .map(|(index, _)| index)
            else {
                break;
            };
            self.pending.remove(oldest);
        }
    }

    fn pending_bytes(&self) -> usize {
        self.pending
            .iter()
            .map(|queued| report_bytes(&queued.report))
            .sum()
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
        // A clear, a command, and a malformed authenticated body all move the
        // time gate. None of them may do so for a pid we did not observe.
        let Some(process) = process else {
            return false;
        };
        if process.start.is_empty() || process.user.is_empty() {
            return false;
        }
        let Some(action) = report.action else {
            self.insert_tombstone(report.pid, report.time);
            return true;
        };
        if matches!(action, ReportAction::Clear) {
            self.insert_tombstone(report.pid, report.time);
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

    fn insert_tombstone(&mut self, pid: u32, time: u64) {
        self.unfreeze();
        self.owners.insert(
            pid,
            OwnerRecord {
                latest: time,
                command: None,
                expires_at: Some(std::time::Instant::now() + tombstone_ttl(time)),
            },
        );
        self.reselect();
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

/// How long a tombstone must keep blocking replays. A signed time up to
/// `CLOCK_SKEW` in the future is still authentic, so an older stamp just below
/// it stays inside the acceptance window for about two skew intervals.
fn tombstone_ttl(latest: u64) -> Duration {
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let horizon = latest.saturating_add(CLOCK_SKEW);
    Duration::from_secs(horizon.saturating_sub(now_unix))
}

fn report_bytes(report: &Report) -> usize {
    let action = match &report.action {
        Some(ReportAction::Command { argv, cwd }) => {
            argv.iter().map(String::len).sum::<usize>() + cwd.as_ref().map(String::len).unwrap_or(0)
        }
        _ => 0,
    };
    action + 24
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
    /// Foreground job inside the user's interactive shell. Arguments stay a
    /// literal argv; they are never rebuilt as shell syntax.
    Shell(Vec<String>),
}

pub(crate) struct ResumeLaunch {
    pub program: String,
    pub cwd: PathBuf,
    pub mode: ResumeLaunchMode,
}

/// How a supported interactive shell runs a foreground resume job and returns
/// to its prompt. The shell text never contains the program's arguments.
pub(crate) enum ForegroundLaunch {
    Argv(Vec<String>),
    AfterStartup(String),
}

pub(crate) struct ForegroundResume {
    pub launch: ForegroundLaunch,
    pub cleanup: Vec<PathBuf>,
}

/// A stored hint can be launched only when its explicitly reported directory
/// exists and this process is still the same ordinary user. The working
/// directory is the one observed from the OS at accept time, then the pane
/// directory, then that reported directory.
pub(crate) fn launch_plan(record: &PrivateResume, pane_cwd: &Path) -> Option<ResumeLaunch> {
    let command = ResumeCommand::from_private(record.clone())?;
    let reported = command.reported_cwd.as_deref()?;
    if !reported.is_dir() || !user_marker_matches(&command.user) {
        return None;
    }
    let program = command.program_name().to_string();
    let cwd = command
        .owner_cwd
        .clone()
        .filter(|path| path.is_dir())
        .or_else(|| pane_cwd.is_dir().then(|| pane_cwd.to_path_buf()))
        .unwrap_or_else(|| reported.to_path_buf());
    let mode = if command.direct {
        ResumeLaunchMode::Direct(command.argv)
    } else {
        ResumeLaunchMode::Shell(command.argv)
    };
    Some(ResumeLaunch { program, cwd, mode })
}

/// Prepare a foreground resume for a supported interactive shell. Unsupported
/// shells and any failure to create an owner-only argv file return `None`,
/// which launches an ordinary shell and never types the secret arguments.
pub(crate) fn foreground_resume(shell: &str, argv: &[String]) -> Option<ForegroundResume> {
    if argv.is_empty() {
        return None;
    }
    let dir = crate::persist::session_dir();
    crate::persist::ensure_private_dir(&dir);
    foreground_resume_in(&dir, shell, argv)
}

fn foreground_resume_in(dir: &Path, shell: &str, argv: &[String]) -> Option<ForegroundResume> {
    let kind = shell_kind(shell)?;
    let argv_path = private_nonce_path(dir, "argv")?;
    let script_path = private_nonce_path(dir, kind.extension())?;
    let script = match kind {
        ShellKind::Posix => posix_launcher(&argv_path, &script_path),
        ShellKind::PowerShell => powershell_launcher(&argv_path, &script_path),
    };
    let cleanup = vec![argv_path.clone(), script_path.clone()];
    if !write_secret(&argv_path, &argv_bytes(argv))
        || !write_secret(&script_path, script.as_bytes())
    {
        for path in &cleanup {
            let _ = std::fs::remove_file(path);
        }
        return None;
    }
    let launch = match kind {
        ShellKind::Posix => ForegroundLaunch::AfterStartup(format!(
            "/bin/sh {}\n",
            shell_quote(&script_path.display().to_string())
        )),
        ShellKind::PowerShell => ForegroundLaunch::Argv(vec![
            shell.to_string(),
            "-NoExit".to_string(),
            "-File".to_string(),
            script_path.display().to_string(),
        ]),
    };
    Some(ForegroundResume { launch, cleanup })
}

#[derive(Clone, Copy)]
enum ShellKind {
    Posix,
    PowerShell,
}

impl ShellKind {
    fn extension(self) -> &'static str {
        match self {
            Self::Posix => "sh",
            Self::PowerShell => "ps1",
        }
    }
}

fn shell_kind(shell: &str) -> Option<ShellKind> {
    let base = Path::new(shell).file_name()?.to_str()?.to_ascii_lowercase();
    let base = base.strip_suffix(".exe").unwrap_or(&base);
    match base {
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" => Some(ShellKind::Posix),
        "pwsh" | "powershell" => Some(ShellKind::PowerShell),
        _ => None,
    }
}

fn posix_launcher(argv_file: &Path, script_file: &Path) -> String {
    let argv_file = shell_quote(&argv_file.display().to_string());
    let script_file = shell_quote(&script_file.display().to_string());
    // Open the argv bytes on fd 9, unlink both staging files, then run xargs
    // once from that fd. The program's stdin is the controlling terminal, and
    // the private fd is closed before exec so the child does not inherit it.
    // Reports are capped at MAX_ARGS, so `-n` is one invocation. macOS `-x`
    // ignores that cap and runs once per argument; other systems use it to
    // refuse a split instead of launching twice.
    let once = if cfg!(target_os = "macos") {
        format!("-n {MAX_ARGS}")
    } else {
        format!("-n {MAX_ARGS} -x")
    };
    format!(
        "#!/bin/sh\nexec 9< {argv_file} || exit 1\nrm -f {argv_file} {script_file}\nxargs -0 {once} sh -c 'exec 9<&-; exec < /dev/tty; exec \"$0\" \"$@\"' <&9\n"
    )
}

fn powershell_launcher(argv_file: &Path, script_file: &Path) -> String {
    let argv_file = powershell_literal(&argv_file.display().to_string());
    let script_file = powershell_literal(&script_file.display().to_string());
    format!(
        "$argvFile = {argv_file}\n$self = {script_file}\n$bytes = [System.IO.File]::ReadAllBytes($argvFile)\nRemove-Item -LiteralPath $argvFile, $self -Force -ErrorAction SilentlyContinue\n$text = [System.Text.Encoding]::UTF8.GetString($bytes)\nif ($text.EndsWith([char]0)) {{ $text = $text.Substring(0, $text.Length - 1) }}\n$resumeArgs = @($text.Split([char]0))\nif ($resumeArgs.Length -gt 0 -and -not [string]::IsNullOrEmpty($resumeArgs[0])) {{\n  $command = $resumeArgs[0]\n  if ($resumeArgs.Length -eq 1) {{\n    & $command\n  }} else {{\n    $commandArgs = $resumeArgs[1..($resumeArgs.Length - 1)]\n    & $command @commandArgs\n  }}\n}}\n"
    )
}

/// Delete resume staging files left behind when a shell crashed before it
/// opened them. Names are the nonce files this module creates, nothing else.
pub(crate) fn remove_staged_resume_files(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_resume_staging_name(name) {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if metadata.file_type().is_file() || metadata.file_type().is_symlink() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn is_resume_staging_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("resume-") else {
        return false;
    };
    let Some((body, ext)) = rest.rsplit_once('.') else {
        return false;
    };
    matches!(ext, "argv" | "sh" | "ps1")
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

fn private_nonce_path(dir: &Path, extension: &str) -> Option<PathBuf> {
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).ok()?;
    Some(dir.join(format!("resume-{}.{extension}", hex_bytes(&nonce))))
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

/// Create an empty owner-only file, prove that privacy, and only then write.
fn write_secret(path: &Path, bytes: &[u8]) -> bool {
    use std::io::Write;
    let Some(mut file) = crate::platform::create_private_file(path) else {
        return false;
    };
    if file.write_all(bytes).is_err() || file.sync_all().is_err() {
        let _ = std::fs::remove_file(path);
        return false;
    }
    true
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn powershell_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Observe every report in one batch against a single process-parent snapshot.
pub(crate) fn observe_batch(
    root: u32,
    root_start: Option<&str>,
    reports: &[Report],
) -> Vec<Option<(ProcessIdentity, u16)>> {
    let parents = crate::platform::process_parents();
    reports
        .iter()
        .map(|report| {
            parents
                .as_ref()
                .and_then(|parents| observe_with_parents(parents, root, root_start, report.pid))
        })
        .collect()
}

fn observe_with_parents(
    parents: &HashMap<u32, u32>,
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
    let depth = depth_within(parents, root, pid)?;
    if crate::platform::process_start_marker(root).as_deref() != Some(root_start) {
        return None;
    }
    Some((
        ProcessIdentity {
            start,
            user,
            cwd: crate::platform::process_cwd(pid).filter(|path| path.is_absolute()),
            direct: pid == root,
        },
        depth,
    ))
}

fn depth_within(parents: &HashMap<u32, u32>, root: u32, pid: u32) -> Option<u16> {
    if pid == root {
        return Some(0);
    }
    let mut depth = 0_u16;
    let mut current = pid;
    let mut seen = HashSet::new();
    while depth < 64 && seen.insert(current) {
        let parent = *parents.get(&current)?;
        if parent == 0 || parent == current {
            return None;
        }
        depth = depth.saturating_add(1);
        if parent == root {
            return Some(depth);
        }
        current = parent;
    }
    None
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
    fn malformed_report_without_identity_does_not_move_the_record() {
        let mut state = feed(NVIM, TIME);
        let duplicate = format!("pid=74877:time={}:argv=bnZpbQ==:argv=bnZpbQ==", TIME + 1);
        let body = format!("{duplicate}:mac={}", mac_for_test(&duplicate));
        state.feed_with_depth(&frame(&body), at(TIME + 1), |_| None, |_, _| Some(1));
        assert_eq!(state.command().unwrap().program_name(), "nvim");
    }

    #[test]
    fn tombstones_cover_a_future_stamp_for_two_skew_intervals() {
        let mut state = ProgramResume::restore(None);
        state.token = ResumeToken::from_known(TOKEN);
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let stamp = now_unix + CLOCK_SKEW;
        let body = format!("pid=9:time={stamp}:clear=1");
        let body = format!("{body}:mac={}", mac_for_test(&body));
        state.feed_with_depth(&frame(&body), at(now_unix), |_| identity(1), |_, _| Some(1));
        assert!(state.command().is_none());
        let hold = Duration::from_secs(CLOCK_SKEW * 2);
        assert!(
            !state.tick(std::time::Instant::now() + hold - Duration::from_secs(2)),
            "a +60s stamp is still inside the acceptance window"
        );
        assert!(state.tick(std::time::Instant::now() + hold + Duration::from_secs(2)));
    }

    #[test]
    fn restore_pending_keeps_a_newer_same_second_clear() {
        let mut state = ProgramResume::restore(None);
        state.token = ResumeToken::from_known(TOKEN);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let clear = format!("pid=9:time={now}:clear=1");
        let clear = format!("{clear}:mac={}", mac_for_test(&clear));
        state.ingest_at(&frame(&clear), now);
        let older = Report {
            pid: 9,
            time: now,
            action: Some(ReportAction::Command {
                argv: vec!["nvim".into()],
                cwd: None,
            }),
        };
        state.restore_pending(vec![older]);
        let pending = state.take_pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].action, Some(ReportAction::Clear));
    }

    #[test]
    fn pending_reports_keep_the_newest_action_inside_the_bound() {
        let mut state = ProgramResume::restore(None);
        state.token = ResumeToken::from_known(TOKEN);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let older = format!("pid=9:time={}:argv=bnZpbQ==", now - 1);
        let older = format!("{older}:mac={}", mac_for_test(&older));
        state.ingest_at(&frame(&older), now);
        let clear = format!("pid=9:time={now}:clear=1");
        let clear = format!("{clear}:mac={}", mac_for_test(&clear));
        state.ingest_at(&frame(&clear), now);
        let coalesced = state.take_pending();
        assert_eq!(coalesced.len(), 1);
        assert_eq!(coalesced[0].action, Some(ReportAction::Clear));
        state.restore_pending(coalesced);
        for index in 1..=80 {
            let body = format!("pid={}:time={now}:argv=bnZpbQ==", 100 + index);
            let body = format!("{body}:mac={}", mac_for_test(&body));
            state.ingest_at(&frame(&body), now);
        }
        let pending = state.take_pending();
        assert!(pending.len() <= MAX_PENDING_REPORTS);
        assert!(pending.iter().map(report_bytes).sum::<usize>() <= MAX_PENDING_BYTES);
        if let Some(report) = pending.iter().find(|report| report.pid == 9) {
            assert_eq!(report.action, Some(ReportAction::Clear));
        }
        assert!(
            pending.iter().any(|report| report.pid == 180),
            "the newest report survives the bound"
        );
    }

    #[test]
    fn explicit_cwd_must_exist_and_shell_resume_keeps_literal_argv() {
        let present = std::env::temp_dir().join(format!(
            "luvus-resume-cwd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir(&present).unwrap();
        let missing = present.join("missing");
        let record = |cwd: PathBuf, user: &str, direct: bool| PrivateResume {
            argv: vec!["nvim".into(), "secret arg".into()],
            reported_cwd: Some(cwd),
            owner_cwd: None,
            owner: 7,
            start: "start".into(),
            user: user.to_string(),
            reported_at: TIME,
            direct,
            depth: 1,
        };
        assert!(launch_plan(&record(missing, "unix:1", false), &present).is_none());
        assert!(
            launch_plan(&record(present.clone(), "unix:0", false), &present).is_none(),
            "an elevated or foreign marker fails closed"
        );
        if let Some(user) = current_user_marker() {
            match launch_plan(&record(present.clone(), &user, false), &present)
                .unwrap()
                .mode
            {
                ResumeLaunchMode::Shell(argv) => {
                    assert_eq!(argv, vec!["nvim".to_string(), "secret arg".to_string()])
                }
                ResumeLaunchMode::Direct(_) => panic!("a nested program is a foreground job"),
            }
            match launch_plan(&record(present.clone(), &user, true), &present)
                .unwrap()
                .mode
            {
                ResumeLaunchMode::Direct(argv) => assert_eq!(argv[0], "nvim"),
                ResumeLaunchMode::Shell(_) => panic!("a root program launches directly"),
            }
        } else {
            assert!(
                launch_plan(&record(present.clone(), "unix:1", true), &present).is_none(),
                "root cannot launch a stored hint"
            );
        }
        let _ = std::fs::remove_dir(&present);
    }

    #[test]
    fn foreground_launcher_quotes_its_path_and_omits_argv() {
        let argv_file = PathBuf::from("/tmp/resume dir/argv");
        let script_file = PathBuf::from("/tmp/resume dir/job.sh");
        let script = posix_launcher(&argv_file, &script_file);
        assert!(script.contains("'/tmp/resume dir/argv'"));
        assert!(script.contains("'/tmp/resume dir/job.sh'"));
        let open = script.find("exec 9<").expect("argv fd");
        let unlink = script.find("rm -f").expect("unlink");
        let launch = script.find("xargs -0").expect("xargs");
        assert!(open < unlink && unlink < launch);
        assert!(script.contains("-n 64 "));
        assert!(script.contains("exec < /dev/tty"));
        assert!(script.contains("exec 9<&-"));
        assert!(script.contains("<&9"));
        assert!(!script.contains("secret arg"));
        let powershell = powershell_launcher(&argv_file, &script_file);
        let read = powershell.find("ReadAllBytes").unwrap();
        let remove = powershell.find("Remove-Item").unwrap();
        let invoke = powershell.find("& $command @commandArgs").unwrap();
        assert!(read < remove && remove < invoke);
        assert!(!powershell.contains("secret arg"));
    }

    #[test]
    fn startup_removes_orphaned_resume_staging_files() {
        let dir = std::env::temp_dir().join(format!(
            "luvus-resume-orphan-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let orphan = private_nonce_path(&dir, "argv").unwrap();
        let keep = dir.join("resume-abcd.argv");
        std::fs::write(&orphan, b"secret").unwrap();
        std::fs::write(&keep, b"{}").unwrap();
        remove_staged_resume_files(&dir);
        assert!(!orphan.exists());
        assert_eq!(std::fs::read(&keep).unwrap(), b"{}");
        let _ = std::fs::remove_file(&keep);
        let _ = std::fs::remove_dir(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn foreground_job_runs_literal_argv_and_deletes_its_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "luvus-resume-files-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let prepared = foreground_resume_in(
            &dir,
            "/bin/zsh",
            &["/usr/bin/true".into(), "secret arg".into()],
        )
        .expect("posix shell can stage a foreground job");
        let ForegroundLaunch::AfterStartup(line) = &prepared.launch else {
            panic!("posix resume is typed only after the interactive shell starts");
        };
        assert!(!line.contains("secret arg"));
        for path in &prepared.cleanup {
            assert!(
                path.exists(),
                "private file exists before the job: {path:?}"
            );
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "private file mode {mode:o}");
        }
        let ran = pty_output(line, b"");
        assert_eq!(
            ran.status,
            Some(0),
            "literal argv launch failed: {} script {line}",
            ran.text
        );
        for path in &prepared.cleanup {
            assert!(!path.exists(), "private file lingered: {path:?}");
        }

        let interactive = foreground_resume_in(
            &dir,
            "/bin/bash",
            &[
                "/bin/sh".into(),
                "-c".into(),
                "IFS= read -r line; printf 'GOT:%s\\n' \"$line\"".into(),
                "secret arg".into(),
            ],
        )
        .expect("interactive argv");
        let ForegroundLaunch::AfterStartup(line) = &interactive.launch else {
            panic!("posix resume is typed only after the interactive shell starts");
        };
        let output = pty_output(line, b"hello-from-pty\n");
        assert!(
            output.contains("GOT:hello-from-pty"),
            "foreground stdin was not the terminal: {}",
            output.text
        );
        assert!(!output.contains("secret arg"));
        for path in &interactive.cleanup {
            assert!(!path.exists(), "interactive job left {path:?}");
        }
        let _ = std::fs::remove_dir(&dir);
    }

    #[cfg(unix)]
    fn pty_output(line: &str, input: &[u8]) -> PtyRun {
        use std::io::{Read, Write};
        let system = portable_pty::native_pty_system();
        let pair = system
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("pty");
        if let Some(fd) = pair.master.as_raw_fd() {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags >= 0 {
                unsafe {
                    libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
            }
        }
        let mut command = portable_pty::CommandBuilder::new("/bin/sh");
        command.arg("-c");
        command.arg(line.trim());
        let mut child = pair.slave.spawn_command(command).expect("spawn launcher");
        drop(pair.slave);
        let mut writer = pair.master.take_writer().expect("writer");
        if !input.is_empty() {
            let _ = writer.write_all(input);
            let _ = writer.flush();
        }
        let mut reader = pair.master.try_clone_reader().expect("reader");
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        let mut status = None;
        let mut output = Vec::new();
        let mut buf = [0_u8; 256];
        while std::time::Instant::now() < deadline {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(count) => output.extend_from_slice(&buf[..count]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
            if status.is_none() {
                match child.try_wait() {
                    Ok(Some(exit)) => status = Some(exit.exit_code()),
                    Ok(None) => {}
                    Err(_) => break,
                }
            } else if output
                .windows(b"GOT:".len())
                .any(|window| window == b"GOT:")
                || std::time::Instant::now() + Duration::from_millis(50) > deadline
            {
                break;
            }
            if status.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if status.is_none() {
            let _ = child.kill();
            status = child.try_wait().ok().flatten().map(|exit| exit.exit_code());
        }
        PtyRun {
            status,
            text: String::from_utf8_lossy(&output).into_owned(),
        }
    }

    #[cfg(unix)]
    struct PtyRun {
        status: Option<u32>,
        text: String,
    }

    #[cfg(unix)]
    impl std::ops::Deref for PtyRun {
        type Target = str;
        fn deref(&self) -> &str {
            &self.text
        }
    }

    #[test]
    fn long_sequences_are_accepted_until_the_limit() {
        let mut stream = Stream::default();
        let body = vec![b'a'; SEQUENCE_LIMIT - OPEN.len() - 2];
        assert_eq!(stream.feed(&[OPEN, &body, b"\x1b\\"].concat()).len(), 1);
        assert!(stream.feed(&[OPEN, &body, b"a\x1b\\"].concat()).is_empty());
    }
}
