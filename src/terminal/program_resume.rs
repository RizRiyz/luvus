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
    /// Restored foreground job. Liveness follows the launcher marker, not
    /// unrelated shell children or this record's pre-restart pid.
    foreground: bool,
    /// Confirmed "job gone" observations. One miss must not start the exit
    /// grace: the next scan can be delayed by the scan interval itself.
    foreground_misses: u8,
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
    // A restored process can retain its original argv after replacing or clearing its hint.
    hide_process_arguments: bool,
    /// Private marker file tracking the restored foreground launcher's
    /// startup and exit.
    foreground_marker: Option<PathBuf>,
    /// Shell root and launcher marker of a restored foreground job, with that
    /// shell's start marker. `None` for direct resumes and ordinary reports.
    foreground_root: Option<(u32, String, PathBuf)>,
    /// Command identities that may already be in `session.json`. The restored
    /// record keeps its original owner and start time; adopt and later reports
    /// add the identities an in-flight snapshot could still write. Pane ids are
    /// not stable across restart, so retirement is keyed by these records.
    snapshot_identities: Vec<PrivateResume>,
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
            hide_process_arguments: false,
            foreground_marker: None,
            foreground_root: None,
            snapshot_identities: Vec::new(),
        }
    }

    /// Records whose on-disk copies must be retired with this pane. The oldest
    /// restored identity is kept so a snapshot from before adopt still matches.
    pub(crate) fn snapshot_identities(&self) -> Vec<PrivateResume> {
        self.snapshot_identities.clone()
    }

    fn remember_snapshot_identity(&mut self, command: &ResumeCommand) {
        const LIMIT: usize = 16;
        let record = command.to_private();
        if self
            .snapshot_identities
            .iter()
            .any(|saved| saved == &record)
        {
            return;
        }
        if self.snapshot_identities.len() >= LIMIT {
            // Drop the second-oldest. Index 0 may be the pre-restart snapshot.
            self.snapshot_identities.remove(1);
        }
        self.snapshot_identities.push(record);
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

    pub(crate) fn hide_process_arguments(&self) -> bool {
        self.hide_process_arguments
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
                    foreground: false,
                    foreground_misses: 0,
                },
            );
            state.selected = Some(owner);
            state.frozen = true;
            state.hide_process_arguments = true;
            if let Some(command) = state.command().cloned() {
                state.remember_snapshot_identity(&command);
            }
        }
        state
    }

    pub(crate) fn install_private(&mut self, private: PrivateResume) {
        let token = self.token.clone();
        let stream = std::mem::take(&mut self.stream);
        let pending = std::mem::take(&mut self.pending);
        let next_seq = self.next_seq;
        let cleanup = std::mem::take(&mut self.cleanup);
        let foreground_marker = self.foreground_marker.take();
        let epoch = self.epoch;
        *self = Self::restore(Some(private));
        self.token = token;
        self.stream = stream;
        self.pending = pending;
        self.next_seq = next_seq;
        self.cleanup = cleanup;
        self.foreground_marker = foreground_marker;
        self.epoch = epoch;
        // The saved pid is already dead. Stay frozen until the spawned root
        // adopts the hint, so restart does not start the exit grace early.
    }

    pub(crate) fn track_cleanup(&mut self, paths: Vec<PathBuf>) {
        self.cleanup.extend(paths);
    }

    pub(crate) fn track_foreground_marker(&mut self, path: PathBuf) {
        self.foreground_marker = Some(path);
    }

    pub(crate) fn take_cleanup(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.cleanup)
    }

    pub(crate) fn clear_reports(&mut self) -> Vec<PathBuf> {
        let cleanup = std::mem::take(&mut self.cleanup);
        self.owners.clear();
        self.pending.clear();
        self.selected = None;
        self.frozen = false;
        self.foreground_marker = None;
        self.foreground_root = None;
        // An unterminated OSC body must not complete after resume is enabled
        // again. Complete reports that arrive later still parse normally.
        self.stream = Stream::default();
        self.epoch = self.epoch.wrapping_add(1);
        cleanup
    }

    /// Drop only the restored hint that failed to spawn, plus its staging
    /// files. Pending and in-flight reports from the fallback root stay
    /// valid, and a command already replaced by a newer report stays applied.
    pub(crate) fn discard_failed_restore(&mut self) -> Vec<PathBuf> {
        self.hide_process_arguments = false;
        let mut cleanup = std::mem::take(&mut self.cleanup);
        if let Some(marker) = self.foreground_marker.take() {
            cleanup.push(marker);
        }
        self.foreground_root = None;
        if self.frozen {
            self.owners.clear();
            self.selected = None;
            self.frozen = false;
        } else {
            for record in self.owners.values_mut() {
                record.foreground = false;
                record.foreground_misses = 0;
            }
        }
        cleanup
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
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
        if self.foreground_root.is_some()
            && !self
                .owners
                .values()
                .any(|record| record.foreground && record.command.is_some())
        {
            self.foreground_root = None;
            self.foreground_marker = None;
        }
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
        let _ = self.apply_observed_at(report, process, rank, now);
    }

    /// Whether applying `report` would remove a command. Mirrors the gates in
    /// [`Self::apply_observed_at`] so a clear that will be rejected is not
    /// retired from disk.
    pub(crate) fn retires_command(
        &self,
        report: &Report,
        process: Option<&ProcessIdentity>,
        now: u64,
    ) -> bool {
        if now.abs_diff(report.time) > CLOCK_SKEW {
            return false;
        }
        let previous_time = self.owners.get(&report.pid).map(|record| record.latest);
        if previous_time.is_some_and(|latest| report.time < latest) {
            return false;
        }
        let Some(process) = process else {
            return false;
        };
        if process.start.is_empty() || process.user.is_empty() {
            return false;
        }
        matches!(report.action, None | Some(ReportAction::Clear))
    }

    pub(crate) fn apply_observed(
        &mut self,
        report: Report,
        process: Option<ProcessIdentity>,
        rank: Option<u16>,
    ) -> bool {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.apply_observed_at(report, process, rank, now)
    }

    /// `now` is the unix time at which the report is applied. A delayed
    /// observation must not reinstate a command after its acceptance window,
    /// including after a tombstone from that window has expired.
    pub(crate) fn apply_observed_at(
        &mut self,
        report: Report,
        process: Option<ProcessIdentity>,
        rank: Option<u16>,
        now: u64,
    ) -> bool {
        if now.abs_diff(report.time) > CLOCK_SKEW {
            return false;
        }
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
                foreground: false,
                foreground_misses: 0,
            },
        );
        self.reselect();
        if let Some(command) = self.command().cloned() {
            self.remember_snapshot_identity(&command);
        }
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
                foreground: false,
                foreground_misses: 0,
            },
        );
        self.reselect();
    }

    fn unfreeze(&mut self) {
        if self.frozen {
            self.owners.clear();
            self.frozen = false;
        }
        self.foreground_root = None;
        self.foreground_marker = None;
        for record in self.owners.values_mut() {
            record.foreground = false;
        }
    }

    /// Point a restored hint at the process that actually spawned.
    ///
    /// Direct launches take the new root's pid and start time, so the exit
    /// grace belongs to that process. Foreground launches follow their own
    /// launcher marker rather than unrelated shell children. A fallback shell
    /// is not the resumed program: drop the hint and return staging paths for
    /// out-of-lock removal.
    pub(crate) fn adopt_spawned_root(
        &mut self,
        root: u32,
        root_start: &str,
        used_fallback: bool,
    ) -> Vec<PathBuf> {
        if used_fallback {
            return self.discard_failed_restore();
        }
        if !self.frozen || root == 0 || root_start.is_empty() {
            return Vec::new();
        }
        let Some(owner) = self.selected else {
            return Vec::new();
        };
        let Some(existing) = self.owners.get(&owner) else {
            return Vec::new();
        };
        let Some(command) = existing.command.as_ref() else {
            return Vec::new();
        };
        if command.direct {
            let mut record = self.owners.remove(&owner).expect("selected owner");
            if let Some(command) = record.command.as_mut() {
                command.owner = root;
                command.start = root_start.to_string();
                command.depth = 0;
            }
            record.foreground = false;
            record.expires_at = None;
            self.owners.insert(root, record);
            self.selected = Some(root);
            self.foreground_root = None;
            self.foreground_marker = None;
            self.frozen = false;
            if let Some(command) = self.command().cloned() {
                self.remember_snapshot_identity(&command);
            }
        } else if let Some(record) = self.owners.get_mut(&owner) {
            record.foreground = true;
            record.expires_at = None;
            self.foreground_root = self
                .foreground_marker
                .clone()
                .map(|marker| (root, root_start.to_string(), marker));
        }
        Vec::new()
    }

    /// Shell root and private launcher marker for a restored foreground hint.
    pub(crate) fn foreground_watch(&self) -> Option<(u32, String, PathBuf)> {
        let (root, start, marker) = self.foreground_root.clone()?;
        self.owners
            .values()
            .any(|record| record.foreground && record.command.is_some())
            .then_some((root, start, marker))
    }

    /// `alive` means the launcher marker still names a live job, or startup
    /// has not finished. A single confirmed miss does not start the exit
    /// grace: the confirming scan can arrive after this grace window when
    /// the process snapshot itself is late. Callers omit uncertain reads
    /// instead of passing `false`.
    pub(crate) fn note_foreground(&mut self, alive: bool, now: std::time::Instant) -> bool {
        if self.foreground_root.is_none() {
            return false;
        }
        let Some(record) = self
            .owners
            .values_mut()
            .find(|record| record.foreground && record.command.is_some())
        else {
            return false;
        };
        if alive {
            record.foreground_misses = 0;
            return record.expires_at.take().is_some();
        }
        if record.expires_at.is_some() {
            return false;
        }
        record.foreground_misses = record.foreground_misses.saturating_add(1);
        if record.foreground_misses < 2 {
            return false;
        }
        record.expires_at = Some(now + EXIT_GRACE);
        true
    }

    pub(crate) fn live_owners(&self) -> Vec<(u32, String)> {
        if self.frozen {
            return Vec::new();
        }
        self.owners
            .iter()
            .filter_map(|(pid, record)| {
                if record.foreground {
                    return None;
                }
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
    let program = command.program_name().to_string();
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
pub(crate) fn foreground_resume(
    shell: &str,
    argv: &[String],
    cwd: &Path,
) -> Option<ForegroundResume> {
    if argv.is_empty() {
        return None;
    }
    let dir = crate::persist::session_dir();
    crate::persist::ensure_private_dir(&dir);
    foreground_resume_in(&dir, shell, argv, cwd)
}

fn foreground_resume_in(
    dir: &Path,
    shell: &str,
    argv: &[String],
    cwd: &Path,
) -> Option<ForegroundResume> {
    let kind = shell_kind(shell)?;
    let argv_path = private_nonce_path(dir, "argv")?;
    let live_path = private_nonce_path(dir, "live")?;
    let mut cleanup = vec![argv_path.clone(), live_path.clone()];
    if !write_secret(&argv_path, &argv_bytes(argv)) || !write_secret(&live_path, b"") {
        remove_resume_paths(&cleanup);
        return None;
    }
    let prepared = match kind {
        ShellKind::PowerShell => Some(ForegroundResume {
            argv: vec![
                shell.to_string(),
                "-NoExit".to_string(),
                "-Command".to_string(),
                powershell_command(&argv_path, &live_path, cwd),
            ],
            extra_env: Vec::new(),
            cleanup: cleanup.clone(),
            live_path,
        }),
        ShellKind::Fish | ShellKind::Bash | ShellKind::Zsh | ShellKind::Env => {
            posix_script_launch(dir, shell, kind, &argv_path, &live_path, cwd, &mut cleanup)
        }
    };
    if prepared.is_none() {
        remove_resume_paths(&cleanup);
    }
    prepared
}

fn posix_script_launch(
    dir: &Path,
    shell: &str,
    kind: ShellKind,
    argv_path: &Path,
    live_path: &Path,
    cwd: &Path,
    cleanup: &mut Vec<PathBuf>,
) -> Option<ForegroundResume> {
    let script_path = private_nonce_path(dir, "sh")?;
    cleanup.push(script_path.clone());
    let script = posix_launcher(argv_path, &script_path, live_path, cwd);
    if !write_secret(&script_path, script.as_bytes()) {
        return None;
    }
    let script_quoted = shell_quote(&script_path.display().to_string());
    let (argv, extra_env) = match kind {
        ShellKind::Fish => (
            vec![
                shell.to_string(),
                "-i".to_string(),
                "-C".to_string(),
                format!("/bin/sh {script_quoted}"),
            ],
            Vec::new(),
        ),
        ShellKind::Bash => {
            let rcfile = private_nonce_path(dir, "rc")?;
            cleanup.push(rcfile.clone());
            let rc = bash_rcfile(&rcfile, &script_quoted);
            if !write_secret(&rcfile, rc.as_bytes()) {
                return None;
            }
            (
                vec![
                    shell.to_string(),
                    "--rcfile".to_string(),
                    rcfile.display().to_string(),
                    "-i".to_string(),
                ],
                Vec::new(),
            )
        }
        ShellKind::Zsh => {
            let zdot = private_nonce_path(dir, "zdot")?;
            cleanup.push(zdot.clone());
            if !create_private_dir(&zdot) {
                return None;
            }
            if !write_zsh_startup(&zdot, &script_quoted) {
                return None;
            }
            let mut extra_env = vec![("ZDOTDIR".to_string(), zdot.display().to_string())];
            if let Ok(original) = std::env::var("ZDOTDIR") {
                extra_env.push(("LUVUS_ORIG_ZDOTDIR".to_string(), original));
            } else {
                extra_env.push(("LUVUS_ORIG_ZDOTDIR".to_string(), String::new()));
            }
            (vec![shell.to_string(), "-i".to_string()], extra_env)
        }
        ShellKind::Env => {
            let env_file = private_nonce_path(dir, "env")?;
            cleanup.push(env_file.clone());
            let body = env_launcher(&env_file, &script_quoted);
            if !write_secret(&env_file, body.as_bytes()) {
                return None;
            }
            let mut extra_env = vec![("ENV".to_string(), env_file.display().to_string())];
            if let Ok(original) = std::env::var("ENV") {
                extra_env.push(("LUVUS_ORIG_ENV".to_string(), original));
            }
            (vec![shell.to_string(), "-i".to_string()], extra_env)
        }
        ShellKind::PowerShell => return None,
    };
    Some(ForegroundResume {
        argv,
        extra_env,
        cleanup: cleanup.clone(),
        live_path: live_path.to_path_buf(),
    })
}

#[derive(Clone, Copy)]
enum ShellKind {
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

fn bash_rcfile(rcfile: &Path, script_quoted: &str) -> String {
    let rcfile = shell_quote(&rcfile.display().to_string());
    format!(
        "rm -f {rcfile}\nif [ -f \"$HOME/.bashrc\" ]; then\n  . \"$HOME/.bashrc\"\nfi\n/bin/sh {script_quoted}\n"
    )
}

fn env_launcher(env_file: &Path, script_quoted: &str) -> String {
    let env_file = shell_quote(&env_file.display().to_string());
    // Parameter-expand the user's original ENV (`${HOME}/profile`) the way an
    // interactive POSIX shell does. The expander accepts only `$NAME` and
    // `${NAME}` and copies every other character, including command
    // substitution, as literal text. Resume report fields never reach it.
    format!(
        "{ENV_EXPANDER}\nrm -f {env_file}\nif [ -n \"${{LUVUS_ORIG_ENV+x}}\" ]; then\n  luvus_env_path=$(luvus_expand_env \"$LUVUS_ORIG_ENV\")\n  if [ -n \"$luvus_env_path\" ] && [ -f \"$luvus_env_path\" ]; then\n    . \"$luvus_env_path\"\n  fi\n  ENV=$LUVUS_ORIG_ENV\n  export ENV\n  unset luvus_env_path\nelse\n  unset ENV\nfi\nunset LUVUS_ORIG_ENV\nunset -f luvus_expand_env\n/bin/sh {script_quoted}\n"
    )
}

const ENV_EXPANDER: &str = r#"luvus_expand_env() {
  _in=$1
  _out=
  while [ -n "$_in" ]; do
    case $_in in
      '${'[A-Za-z_]*'}'*)
        _name=${_in#\$\{}
        _name=${_name%%\}*}
        case $_name in
          *[!A-Za-z0-9_]*)
            _out="$_out$_in"
            _in=
            ;;
          *)
            eval "_val=\${$_name-}"
            _out="$_out$_val"
            _in=${_in#\$\{$_name\}}
            ;;
        esac
        ;;
      '$'[A-Za-z_]*)
        _rest=${_in#\$}
        _name=
        while [ -n "$_rest" ]; do
          _c=${_rest%"${_rest#?}"}
          case $_c in
            [A-Za-z0-9_])
              _name=$_name$_c
              _rest=${_rest#?}
              ;;
            *)
              break
              ;;
          esac
        done
        eval "_val=\${$_name-}"
        _out="$_out$_val"
        _in=$_rest
        ;;
      '`'*)
        _out="$_out$_in"
        _in=
        ;;
      '$('*)
        _out="$_out$_in"
        _in=
        ;;
      *)
        _c=${_in%"${_in#?}"}
        _out="$_out$_c"
        _in=${_in#?}
        ;;
    esac
  done
  printf '%s' "$_out"
}"#;

fn write_zsh_startup(zdot: &Path, script_quoted: &str) -> bool {
    let private_dir = shell_quote(&zdot.display().to_string());
    let env = zsh_startup_file(".zshenv", &private_dir, script_quoted, false);
    let profile = zsh_startup_file(".zprofile", &private_dir, script_quoted, false);
    let rc = zsh_startup_file(".zshrc", &private_dir, script_quoted, true);
    write_secret(&zdot.join(".zshenv"), env.as_bytes())
        && write_secret(&zdot.join(".zprofile"), profile.as_bytes())
        && write_secret(&zdot.join(".zshrc"), rc.as_bytes())
}

fn zsh_startup_file(name: &str, private_dir: &str, script_quoted: &str, finish: bool) -> String {
    let mut script = format!(
        "_luvus_private={private_dir}\nif [ -n \"${{LUVUS_ORIG_ZDOTDIR+x}}\" ]; then\n  if [ -n \"$LUVUS_ORIG_ZDOTDIR\" ]; then\n    ZDOTDIR=\"$LUVUS_ORIG_ZDOTDIR\"\n    export ZDOTDIR\n  else\n    unset ZDOTDIR\n  fi\nfi\n_luvus_user=${{ZDOTDIR:-$HOME}}/{name}\nif [ -f \"$_luvus_user\" ]; then\n  . \"$_luvus_user\"\nfi\n"
    );
    if finish {
        script.push_str(&format!(
            "rm -f \"$_luvus_private/.zshenv\" \"$_luvus_private/.zprofile\" \"$_luvus_private/.zshrc\"\nrmdir \"$_luvus_private\" 2>/dev/null || rm -rf \"$_luvus_private\"\nunset LUVUS_ORIG_ZDOTDIR\nunset _luvus_private _luvus_user\n/bin/sh {script_quoted}\n"
        ));
    } else {
        script.push_str(
            "if [ -n \"${ZDOTDIR+x}\" ]; then\n  if [ \"$ZDOTDIR\" != \"$_luvus_private\" ]; then\n    LUVUS_ORIG_ZDOTDIR=\"$ZDOTDIR\"\n    export LUVUS_ORIG_ZDOTDIR\n  fi\nelse\n  LUVUS_ORIG_ZDOTDIR=\"\"\n  export LUVUS_ORIG_ZDOTDIR\nfi\nZDOTDIR=\"$_luvus_private\"\nexport ZDOTDIR\nunset _luvus_private _luvus_user\n",
        );
    }
    script
}

fn create_private_dir(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        if builder.create(path).is_err() {
            return false;
        }
        let mode = std::fs::metadata(path)
            .ok()
            .map(|metadata| metadata.permissions().mode() & 0o777);
        if mode != Some(0o700) {
            if std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).is_err() {
                let _ = std::fs::remove_dir_all(path);
                return false;
            }
            let mode = std::fs::metadata(path)
                .ok()
                .map(|metadata| metadata.permissions().mode() & 0o777);
            if mode != Some(0o700) {
                let _ = std::fs::remove_dir_all(path);
                return false;
            }
        }
        true
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

fn posix_launcher(argv_file: &Path, script_file: &Path, live_file: &Path, cwd: &Path) -> String {
    let argv_file = shell_quote(&argv_file.display().to_string());
    let script_file = shell_quote(&script_file.display().to_string());
    let live_file = shell_quote(&live_file.display().to_string());
    let cwd = shell_quote(&cwd.display().to_string());
    let trap_cmd = shell_quote(&format!("rm -f {live_file}"));
    // Open the argv bytes on fd 9, unlink the argv/script files, record this
    // launcher's pid in the private live marker, then run xargs once from fd 9.
    // The live marker is removed on EXIT so liveness tracks this job rather
    // than unrelated shell children or slow startup files. The selected
    // directory is restored after the user's startup files; a missing
    // directory deletes the staged argv and returns to the shell.
    let once = if cfg!(target_os = "macos") {
        format!("-n {MAX_ARGS}")
    } else {
        format!("-n {MAX_ARGS} -x")
    };
    format!(
        "#!/bin/sh\ntrap {trap_cmd} EXIT\nif ! cd -P {cwd}; then\n  rm -f {argv_file} {script_file}\n  exit 1\nfi\n[ -f {live_file} ] && printf '%s\\n' \"$$\" > {live_file}\nexec 9< {argv_file} || exit 1\nrm -f {argv_file} {script_file}\nxargs -0 {once} sh -c 'exec 9<&-; exec < /dev/tty; exec \"$0\" \"$@\"' <&9\n"
    )
}

/// Inline `-Command` body. The only substituted values are the private argv
/// and live-marker paths. Arguments, including empty ones, are read from the
/// argv file and the file is deleted before the child is created. Native
/// `.exe` binaries use `ArgumentList` on PowerShell 7+ and `CommandLineToArgvW`
/// quoting on Windows PowerShell 5.1. `.cmd`/`.bat` shims run through
/// `cmd.exe /d /s /c` only when every argument can be preserved literally
/// without batch metacharacter expansion; otherwise the launch fails closed.
fn powershell_command(argv_file: &Path, live_file: &Path, cwd: &Path) -> String {
    POWERSHELL_COMMAND
        .replace(
            "@@ARGV@@",
            &powershell_literal(&argv_file.display().to_string()),
        )
        .replace(
            "@@LIVE@@",
            &powershell_literal(&live_file.display().to_string()),
        )
        .replace("@@CWD@@", &powershell_literal(&cwd.display().to_string()))
}

const POWERSHELL_COMMAND: &str = r#"$argvFile = @@ARGV@@
$liveFile = @@LIVE@@
$resumeCwd = @@CWD@@
function Quote-Win32Arg([string]$Arg) {
  if ($null -eq $Arg) { $Arg = '' }
  if ($Arg.Length -gt 0 -and $Arg -notmatch '[\s"]') { return $Arg }
  $sb = New-Object System.Text.StringBuilder
  [void]$sb.Append('"')
  $i = 0
  while ($i -lt $Arg.Length) {
    $slashes = 0
    while ($i -lt $Arg.Length -and $Arg[$i] -eq [char]92) { $slashes++; $i++ }
    if ($i -ge $Arg.Length) {
      [void]$sb.Append(([char]92).ToString() * ($slashes * 2))
      break
    } elseif ($Arg[$i] -eq [char]34) {
      [void]$sb.Append(([char]92).ToString() * ($slashes * 2 + 1))
      [void]$sb.Append([char]34)
      $i++
    } else {
      if ($slashes -gt 0) { [void]$sb.Append(([char]92).ToString() * $slashes) }
      [void]$sb.Append($Arg[$i])
      $i++
    }
  }
  [void]$sb.Append('"')
  $sb.ToString()
}
function Test-SafeBatchArg([string]$Arg) {
  if ($null -eq $Arg) { return $true }
  return $Arg -notmatch '["%!\r\n]'
}
function Quote-BatchArg([string]$Arg) {
  if ($null -eq $Arg) { $Arg = '' }
  $slashes = 0
  $i = $Arg.Length - 1
  while ($i -ge 0 -and $Arg[$i] -eq [char]92) { $slashes++; $i-- }
  return '"' + $Arg + (([char]92).ToString() * $slashes) + '"'
}
try {
  $bytes = [System.IO.File]::ReadAllBytes($argvFile)
  Remove-Item -LiteralPath $argvFile -Force -ErrorAction SilentlyContinue
  $text = [System.Text.Encoding]::UTF8.GetString($bytes)
  if ($text.EndsWith([char]0)) { $text = $text.Substring(0, $text.Length - 1) }
  $resumeArgs = @($text.Split([char]0))
  if ($resumeArgs.Length -lt 1 -or [string]::IsNullOrEmpty([string]$resumeArgs[0])) { return }
  if (-not [string]::IsNullOrEmpty($resumeCwd)) {
    try { Set-Location -LiteralPath $resumeCwd -ErrorAction Stop } catch { return }
  }
  $command = [string]$resumeArgs[0]
  $resolved = Get-Command -Name $command -CommandType Application -TotalCount 1 -ErrorAction SilentlyContinue
  if ($null -ne $resolved -and $resolved.Source) { $command = [string]$resolved.Source }
  $argList = @()
  if ($resumeArgs.Length -gt 1) { $argList = @($resumeArgs[1..($resumeArgs.Length - 1)]) }
  $extension = [System.IO.Path]::GetExtension($command)
  $psi = New-Object System.Diagnostics.ProcessStartInfo
  $psi.UseShellExecute = $false
  try { $psi.WorkingDirectory = (Get-Location).Path } catch { }
  if ($extension -eq '.cmd' -or $extension -eq '.bat') {
    if (-not (Test-SafeBatchArg $command)) { return }
    foreach ($arg in $argList) {
      if (-not (Test-SafeBatchArg ([string]$arg))) { return }
    }
    $comspec = $env:ComSpec
    if ([string]::IsNullOrEmpty($comspec)) { $comspec = 'cmd.exe' }
    $parts = @((Quote-BatchArg $command))
    foreach ($arg in $argList) { $parts += (Quote-BatchArg ([string]$arg)) }
    $psi.FileName = $comspec
    $psi.Arguments = '/d /s /c "' + ($parts -join ' ') + '"'
  } else {
    $psi.FileName = $command
    if (@($psi.PSObject.Properties.Name) -contains 'ArgumentList') {
      foreach ($arg in $argList) { [void]$psi.ArgumentList.Add([string]$arg) }
    } else {
      $quoted = foreach ($arg in $argList) { Quote-Win32Arg ([string]$arg) }
      $psi.Arguments = (@($quoted) -join ' ')
    }
  }
  $process = [System.Diagnostics.Process]::Start($psi)
  if ($null -ne $process) {
    try {
      if (Test-Path -LiteralPath $liveFile) {
        [System.IO.File]::WriteAllText($liveFile, [string]$process.Id)
      }
    } catch { }
    $null = $process.WaitForExit()
  }
} finally {
  Remove-Item -LiteralPath $argvFile, $liveFile -Force -ErrorAction SilentlyContinue
}
"#;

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
        remove_resume_path(&entry.path());
    }
}

pub(crate) fn remove_resume_path(path: &Path) {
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

fn is_resume_staging_name(name: &str) -> bool {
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

fn private_nonce_path(dir: &Path, extension: &str) -> Option<PathBuf> {
    let mut nonce = [0_u8; 16];
    getrandom::fill(&mut nonce).ok()?;
    Some(dir.join(format!("resume-{}.{extension}", hex_bytes(&nonce))))
}

/// Stable identity for one saved hint. Pane ids are remapped on restart and
/// are not part of the hash. Serialization follows the on-disk record.
pub(crate) fn resume_fingerprint(record: &PrivateResume) -> Option<String> {
    let bytes = serde_json::to_vec(record).ok()?;
    let digest = sha2::Sha256::digest(&bytes);
    Some(hex_bytes(&digest))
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

fn powershell_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Observe every report in one batch against a single process-parent snapshot.
///
/// Each reporting pid's start marker is read before the snapshot and checked
/// again afterwards, along with the root and every walked ancestor. A pid
/// recycled during the read fails closed instead of binding a different
/// process instance.
pub(crate) fn observe_batch(
    root: u32,
    root_start: Option<&str>,
    reports: &[Report],
) -> Vec<Option<(ProcessIdentity, u16)>> {
    let starts: Vec<Option<String>> = reports
        .iter()
        .map(|report| crate::platform::process_start_marker(report.pid))
        .collect();
    let parents = crate::platform::process_parents();
    reports
        .iter()
        .zip(starts)
        .map(|(report, start_before)| {
            let parents = parents.as_ref()?;
            let start_before = start_before?;
            observe_with_parents(parents, root, root_start, report.pid, &start_before)
        })
        .collect()
}

fn observe_with_parents(
    parents: &HashMap<u32, u32>,
    root: u32,
    root_start: Option<&str>,
    pid: u32,
    start_before: &str,
) -> Option<(ProcessIdentity, u16)> {
    if root == 0 || pid == 0 || start_before.is_empty() {
        return None;
    }
    let root_start = root_start?;
    let chain = ancestor_chain(parents, root, pid)?;
    if crate::platform::process_start_marker(pid).as_deref() != Some(start_before) {
        return None;
    }
    if crate::platform::process_start_marker(root).as_deref() != Some(root_start) {
        return None;
    }
    let mut markers = Vec::with_capacity(chain.len());
    for hop in &chain {
        markers.push((*hop, crate::platform::process_start_marker(*hop)?));
    }
    for (hop, marker) in &markers {
        if crate::platform::process_start_marker(*hop).as_deref() != Some(marker.as_str()) {
            return None;
        }
    }
    let user = crate::platform::process_user_marker(pid)?;
    if current_user_marker().as_deref() != Some(user.as_str()) {
        return None;
    }
    let depth = u16::try_from(chain.len().saturating_sub(1)).ok()?;
    Some((
        ProcessIdentity {
            start: start_before.to_string(),
            user,
            cwd: crate::platform::process_cwd(pid).filter(|path| path.is_absolute()),
            direct: pid == root,
        },
        depth,
    ))
}

/// `pid` through `root`, inclusive. `None` when the chain is broken, cyclic,
/// or longer than 64 hops.
fn ancestor_chain(parents: &HashMap<u32, u32>, root: u32, pid: u32) -> Option<Vec<u32>> {
    if pid == 0 || root == 0 {
        return None;
    }
    let mut chain = vec![pid];
    if pid == root {
        return Some(chain);
    }
    let mut current = pid;
    let mut seen = HashSet::from([pid]);
    while chain.len() <= 64 {
        let parent = *parents.get(&current)?;
        if parent == 0 || parent == current || !seen.insert(parent) {
            return None;
        }
        chain.push(parent);
        if parent == root {
            return Some(chain);
        }
        current = parent;
    }
    None
}

/// Ingest PTY bytes and arm `pending` when a report is waiting. The returned
/// flag is the false-to-true transition, so the caller emits one wake.
/// `Pane::send` must not clear `pending`.
pub(crate) fn ingest_and_arm(
    resume: &std::sync::Mutex<ProgramResume>,
    pending: &std::sync::atomic::AtomicBool,
    bytes: &[u8],
) -> bool {
    let has_pending = resume
        .lock()
        .map(|mut state| {
            state.ingest(bytes);
            state.has_pending()
        })
        .unwrap_or(false);
    has_pending && !pending.swap(true, std::sync::atomic::Ordering::AcqRel)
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
    #[cfg(unix)]
    const LAZYGIT: &str = "pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1";
    const WRAPPED: &str = "pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94:mac=e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65";
    const CLEAR: &str = "pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93";

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    fn observed_dir() -> PathBuf {
        std::env::temp_dir()
    }

    fn feed(body: &str, now: u64) -> ProgramResume {
        let cwd = observed_dir();
        let mut state = ProgramResume::restore(None);
        state.token = ResumeToken::from_known(TOKEN);
        state.feed_with_depth(
            &frame(body),
            at(now),
            move |_| {
                Some(ProcessIdentity {
                    start: "start".into(),
                    user: "unix:1000".into(),
                    cwd: Some(cwd.clone()),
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
            Some(observed_dir().as_path())
        );

        #[cfg(unix)]
        {
            let lazygit = feed(LAZYGIT, TIME);
            assert_eq!(lazygit.command().unwrap().program_name(), "lazygit");
            assert_eq!(
                lazygit.command().unwrap().reported_cwd(),
                Some(Path::new("/home/user/src/project"))
            );
        }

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
        state.feed_with_depth(&frame(NVIM), at(TIME), |_| identity(1), |_, _| Some(1));
        assert_eq!(state.command().unwrap().program_name(), "nvim");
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
        assert!(launch_plan(&record(missing.clone(), "unix:1", false), &present).is_none());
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
            let other = present.join("other");
            std::fs::create_dir(&other).unwrap();
            for direct in [false, true] {
                let mut explicit = record(other.clone(), &user, direct);
                explicit.owner_cwd = Some(present.clone());
                let plan = launch_plan(&explicit, &present).unwrap();
                assert_eq!(
                    plan.cwd, other,
                    "explicit cwd wins for direct={direct} even when owner and pane exist"
                );
            }
            let mut omitted = record(present.clone(), &user, false);
            omitted.reported_cwd = None;
            omitted.owner_cwd = Some(present.clone());
            let plan = launch_plan(&omitted, &missing).unwrap();
            assert_eq!(plan.cwd, present);
            omitted.owner_cwd = Some(missing.clone());
            let plan = launch_plan(&omitted, &present).unwrap();
            assert_eq!(
                plan.cwd, present,
                "pane cwd is used when the owner dir is gone"
            );
            omitted.owner_cwd = None;
            assert!(
                launch_plan(&omitted, &missing).is_none(),
                "an omitted cwd still needs some existing directory"
            );
        } else {
            assert!(
                launch_plan(&record(present.clone(), "unix:1", true), &present).is_none(),
                "root cannot launch a stored hint"
            );
        }
        let _ = std::fs::remove_dir_all(&present);
    }

    #[test]
    fn foreground_launcher_quotes_its_path_and_omits_argv() {
        let argv_file = PathBuf::from("/tmp/resume dir/argv");
        let script_file = PathBuf::from("/tmp/resume dir/job.sh");
        let live_file = PathBuf::from("/tmp/resume dir/job.live");
        let cwd = PathBuf::from("/tmp/resume dir/work");
        let script = posix_launcher(&argv_file, &script_file, &live_file, &cwd);
        assert!(script.contains("'/tmp/resume dir/argv'"));
        assert!(script.contains("'/tmp/resume dir/job.sh'"));
        assert!(script.contains("'/tmp/resume dir/job.live'"));
        assert!(script.contains("'/tmp/resume dir/work'"));
        assert!(script.contains("trap 'rm -f '\\''/tmp/resume dir/job.live'\\''' EXIT"));
        let open = script.find("exec 9<").expect("argv fd");
        let cd = script.find("cd -P '/tmp/resume dir/work'").expect("cwd");
        let unlink = script[open..]
            .find("rm -f '/tmp/resume dir/argv'")
            .expect("unlink")
            + open;
        let launch = script.find("xargs -0").expect("xargs");
        assert!(cd < open && open < unlink && unlink < launch);
        assert!(script.contains("-n 64 "));
        assert!(script.contains("exec < /dev/tty"));
        assert!(script.contains("exec 9<&-"));
        assert!(script.contains("<&9"));
        assert!(!script.contains("secret arg"));
        let powershell = powershell_command(&argv_file, &live_file, &cwd);
        let located = powershell.find("Set-Location -LiteralPath").unwrap();
        assert!(powershell.contains("'/tmp/resume dir/work'"));
        let read = powershell.find("ReadAllBytes").unwrap();
        let remove = powershell
            .find("Remove-Item -LiteralPath $argvFile")
            .unwrap();
        let start = powershell.find("Process]::Start").unwrap();
        assert!(read < remove && remove < located && located < start);
        assert!(powershell.contains("ArgumentList"));
        assert!(powershell.contains("Quote-Win32Arg"));
        assert!(powershell.contains("Test-SafeBatchArg"));
        assert!(powershell.contains("Quote-BatchArg"));
        assert!(powershell.contains("/d /s /c "));
        assert!(!powershell.contains("-File"));
        assert!(!powershell.contains("secret arg"));
        assert!(powershell.contains("'/tmp/resume dir/argv'"));
        assert!(powershell.contains("'/tmp/resume dir/job.live'"));
    }

    #[cfg(unix)]
    #[test]
    fn foreground_launcher_cd_p_resolves_symlink_parent() {
        let base = std::env::temp_dir().join(format!(
            "luvus-resume-cd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let a = base.join("A");
        let b = base.join("B");
        let child = b.join("child");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&child).unwrap();
        std::os::unix::fs::symlink(&child, a.join("link")).unwrap();
        let logical = a.join("link").join("..");
        let quoted = shell_quote(&logical.display().to_string());
        let script = posix_launcher(
            &base.join("argv"),
            &base.join("job.sh"),
            &base.join("job.live"),
            &logical,
        );
        assert!(
            script.contains(&format!("cd -P {quoted}")),
            "launcher must use physical cd: {script}"
        );
        let physical = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("cd -P {quoted} && pwd -P"))
            .output()
            .expect("cd -P");
        let logical_pwd = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("cd {quoted} && pwd -L"))
            .output()
            .expect("logical cd");
        assert!(physical.status.success(), "cd -P failed");
        assert!(logical_pwd.status.success(), "logical cd failed");
        let physical = String::from_utf8_lossy(&physical.stdout);
        let logical_pwd = String::from_utf8_lossy(&logical_pwd.stdout);
        let physical = PathBuf::from(physical.trim());
        let logical_pwd = PathBuf::from(logical_pwd.trim());
        assert_eq!(physical, b.canonicalize().unwrap());
        assert_ne!(
            physical, logical_pwd,
            "logical cd must stay on the symlink parent"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn powershell_launch_argv_is_noexit_command_without_the_secret() {
        let dir = std::env::temp_dir().join(format!(
            "luvus-resume-ps-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let prepared = foreground_resume_in(
            &dir,
            "powershell",
            &["nvim".into(), "secret arg".into(), String::new()],
            &dir,
        )
        .expect("powershell can stage an argv file");
        assert_eq!(
            &prepared.argv[..3],
            [
                "powershell".to_string(),
                "-NoExit".to_string(),
                "-Command".to_string()
            ]
        );
        assert!(!prepared.argv.iter().any(|arg| arg == "-File"));
        let command = &prepared.argv[3];
        assert!(!command.contains("secret arg"));
        assert!(!command.contains("-File"));
        assert!(command.contains("ArgumentList.Add"));
        let remove = command.find("Remove-Item").unwrap();
        let start = command.find("Process]::Start").unwrap();
        assert!(
            remove < start,
            "the argv file is deleted before the child starts"
        );
        assert_eq!(quote_win32_argument(""), "\"\"");
        assert_eq!(quote_win32_argument("plain"), "plain");
        assert_eq!(quote_win32_argument("has space"), "\"has space\"");
        assert_eq!(quote_win32_argument("say \"hi\""), "\"say \\\"hi\\\"\"");
        assert_eq!(quote_win32_argument("end\\"), "end\\");
        assert_eq!(quote_win32_argument("a\\b c"), "\"a\\b c\"");
        for path in &prepared.cleanup {
            remove_resume_path(path);
        }
        let _ = std::fs::remove_dir(&dir);
    }

    fn quote_win32_argument(arg: &str) -> String {
        if !arg.is_empty() && !arg.chars().any(|ch| ch.is_whitespace() || ch == '"') {
            return arg.to_string();
        }
        let mut out = String::from("\"");
        let chars: Vec<char> = arg.chars().collect();
        let mut index = 0;
        while index < chars.len() {
            let mut slashes = 0;
            while index < chars.len() && chars[index] == '\\' {
                slashes += 1;
                index += 1;
            }
            if index >= chars.len() {
                out.push_str(&"\\".repeat(slashes * 2));
                break;
            } else if chars[index] == '"' {
                out.push_str(&"\\".repeat(slashes * 2 + 1));
                out.push('"');
                index += 1;
            } else {
                out.push_str(&"\\".repeat(slashes));
                out.push(chars[index]);
                index += 1;
            }
        }
        out.push('"');
        out
    }

    #[test]
    fn platform_absolute_cwd_round_trips() {
        let cwd = observed_dir();
        let encoded = encode_base64(cwd.display().to_string().as_bytes());
        let body = format!("pid=11:time={TIME}:argv=bGF6eWdpdA==:cwd={encoded}");
        let body = format!("{body}:mac={}", mac_for_test(&body));
        let state = feed(&body, TIME);
        assert_eq!(state.command().unwrap().program_name(), "lazygit");
        assert_eq!(state.command().unwrap().reported_cwd(), Some(cwd.as_path()));
    }

    #[test]
    fn a_delayed_report_cannot_pass_the_acceptance_window() {
        let mut state = ProgramResume::restore(None);
        let report = Report {
            pid: 9,
            time: TIME,
            action: Some(ReportAction::Command {
                argv: vec!["nvim".into()],
                cwd: None,
            }),
        };
        let process = Some(ProcessIdentity {
            start: "start".into(),
            user: "user".into(),
            cwd: None,
            direct: true,
        });
        assert!(!state.apply_observed_at(report, process, Some(0), TIME + CLOCK_SKEW + 1,));
        assert!(state.command().is_none());
    }

    #[test]
    fn restored_direct_owner_follows_the_new_root_and_fallback_clears_it() {
        let record = PrivateResume {
            argv: vec!["nvim".into(), "secret".into()],
            reported_cwd: Some(observed_dir()),
            owner_cwd: Some(observed_dir()),
            owner: 4,
            start: "old".into(),
            user: "user".into(),
            reported_at: TIME,
            direct: true,
            depth: 0,
        };
        let mut state = ProgramResume::restore(Some(record.clone()));
        state.adopt_spawned_root(50, "new-start", false);
        let saved = state.command().unwrap().to_private();
        assert_eq!(saved.owner, 50);
        assert_eq!(saved.start, "new-start");
        assert!(saved.direct);
        assert!(state.live_owners().iter().any(|(pid, _)| *pid == 50));
        assert!(state.foreground_watch().is_none());
        let now = std::time::Instant::now();
        assert!(!state.note_owner(4, false, now));
        assert!(state.note_owner(50, false, now));
        assert!(!state.tick(now + Duration::from_secs(1)));
        assert!(state.command().is_some());
        assert!(state.tick(now + EXIT_GRACE + Duration::from_secs(1)));
        assert!(state.command().is_none());

        let mut cleared = ProgramResume::restore(Some(record));
        cleared.adopt_spawned_root(50, "new-start", true);
        assert!(cleared.command().is_none());
    }

    #[test]
    fn restored_foreground_grace_starts_only_after_the_job_is_gone() {
        let record = PrivateResume {
            argv: vec!["nvim".into()],
            reported_cwd: None,
            owner_cwd: Some(observed_dir()),
            owner: 4,
            start: "old".into(),
            user: "user".into(),
            reported_at: TIME,
            direct: false,
            depth: 1,
        };
        let mut state = ProgramResume::restore(Some(record));
        let marker = observed_dir().join("resume-foreground-marker.live");
        state.track_foreground_marker(marker.clone());
        state.adopt_spawned_root(50, "shell-start", false);
        assert!(state.live_owners().is_empty());
        assert_eq!(
            state.foreground_watch(),
            Some((50, "shell-start".to_string(), marker))
        );
        assert_eq!(state.command().unwrap().program_name(), "nvim");
        let now = std::time::Instant::now();
        assert!(!state.note_foreground(true, now));
        assert!(
            !state.note_foreground(false, now),
            "one missed observation does not start the exit grace"
        );
        assert!(!state.tick(now + EXIT_GRACE + Duration::from_secs(1)));
        assert!(
            state.command().is_some(),
            "a single miss cannot drop the hint even after the grace window"
        );
        assert!(state.note_foreground(false, now + EXIT_GRACE));
        assert!(!state.tick(now + EXIT_GRACE + Duration::from_secs(1)));
        assert!(state.command().is_some(), "the grace keeps the hint");
        assert!(state.note_foreground(true, now + EXIT_GRACE + Duration::from_secs(1)));
        assert!(!state.tick(now + EXIT_GRACE + EXIT_GRACE + Duration::from_secs(2)));
        assert!(
            state.command().is_some(),
            "a later alive observation cancels the grace and the miss count"
        );
        assert!(!state.note_foreground(false, now + EXIT_GRACE + EXIT_GRACE));
        assert!(state.note_foreground(false, now + EXIT_GRACE + EXIT_GRACE));
        assert!(state.tick(now + EXIT_GRACE + EXIT_GRACE + EXIT_GRACE + Duration::from_secs(2)));
        assert!(state.command().is_none());
        assert!(state.foreground_watch().is_none());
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

    #[test]
    fn fallback_keeps_pending_reports_and_an_applied_successor() {
        let record = PrivateResume {
            argv: vec!["nvim".into(), "secret".into()],
            reported_cwd: Some(observed_dir()),
            owner_cwd: Some(observed_dir()),
            owner: 4,
            start: "old".into(),
            user: "user".into(),
            reported_at: TIME,
            direct: true,
            depth: 0,
        };
        let mut frozen = ProgramResume::restore(Some(record.clone()));
        frozen.token = ResumeToken::from_known(TOKEN);
        let body = format!("pid=9:time={TIME}:argv=bnZpbQ==");
        let body = format!("{body}:mac={}", mac_for_test(&body));
        frozen.ingest_at(&frame(&body), TIME);
        let epoch = frozen.epoch();
        assert!(frozen.discard_failed_restore().is_empty());
        assert!(
            frozen.command().is_none(),
            "the failed restore hint is gone"
        );
        assert_eq!(frozen.epoch(), epoch, "in-flight observations stay valid");
        assert_eq!(frozen.take_pending().len(), 1);

        let mut replaced = ProgramResume::restore(Some(record));
        replaced.token = ResumeToken::from_known(TOKEN);
        let report = Report {
            pid: 12,
            time: TIME,
            action: Some(ReportAction::Command {
                argv: vec!["lazygit".into()],
                cwd: None,
            }),
        };
        assert!(replaced.apply_observed_at(
            report,
            Some(ProcessIdentity {
                start: "new".into(),
                user: "user".into(),
                cwd: Some(observed_dir()),
                direct: false,
            }),
            Some(1),
            TIME,
        ));
        replaced.ingest_at(&frame(&body), TIME);
        let epoch = replaced.epoch();
        assert!(replaced.discard_failed_restore().is_empty());
        assert_eq!(replaced.command().unwrap().program_name(), "lazygit");
        assert_eq!(replaced.epoch(), epoch);
        assert_eq!(replaced.take_pending().len(), 1);
    }

    #[test]
    fn clear_reports_drops_a_partial_osc_frame() {
        let mut state = ProgramResume::new();
        state.token = ResumeToken::from_known(TOKEN);
        let body = format!("pid=9:time={TIME}:argv=bnZpbQ==");
        let body = format!("{body}:mac={}", mac_for_test(&body));
        let bytes = frame(&body);
        state.ingest_at(&bytes[..bytes.len() - 2], TIME);
        assert!(state.take_pending().is_empty());
        let _ = state.clear_reports();
        state.ingest_at(b"\x1b\\", TIME);
        assert!(
            state.take_pending().is_empty(),
            "a BEL after disable must not finish the old body"
        );
        state.ingest_at(&bytes, TIME);
        assert_eq!(state.take_pending().len(), 1);
    }

    #[test]
    fn hiding_restored_arguments_outlives_the_saved_hint() {
        let private = feed(NVIM, TIME).command().unwrap().to_private();
        let mut state = ProgramResume::restore(Some(private));
        assert!(state.hide_process_arguments());
        state.clear_reports();
        assert!(state.hide_process_arguments());
        state.discard_failed_restore();
        assert!(!state.hide_process_arguments());
    }

    #[test]
    fn foreground_marker_reads_are_bounded_and_do_not_follow_links() {
        let dir = std::env::temp_dir().join(format!(
            "luvus-resume-marker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let marker = dir.join("job.live");
        crate::platform::create_private_file(&marker).unwrap();
        assert!(matches!(
            read_foreground_marker(&marker),
            ForegroundMarker::Startup
        ));
        std::fs::write(&marker, b"42\n").unwrap();
        assert!(matches!(
            read_foreground_marker(&marker),
            ForegroundMarker::Pid(42)
        ));
        std::fs::write(&marker, vec![b'1'; 80]).unwrap();
        assert!(matches!(
            read_foreground_marker(&marker),
            ForegroundMarker::Unknown
        ));
        assert!(matches!(
            read_foreground_marker(&dir.join("missing.live")),
            ForegroundMarker::Missing
        ));
        let nested = dir.join("nested");
        std::fs::create_dir(&nested).unwrap();
        assert!(matches!(
            read_foreground_marker(&nested),
            ForegroundMarker::Unknown
        ));
        #[cfg(unix)]
        {
            let link = dir.join("link.live");
            std::os::unix::fs::symlink(&marker, &link).unwrap();
            assert!(matches!(
                read_foreground_marker(&link),
                ForegroundMarker::Unknown
            ));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn interactive_profile_read_does_not_consume_the_resume_job() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "luvus-resume-files-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(".bashrc"), "read -r eaten || true\n").unwrap();
        std::fs::write(home.join(".zshrc"), "read -r eaten || true\n").unwrap();
        let profile = dir.join("profile");
        std::fs::write(&profile, "read -r eaten || true\n").unwrap();
        let marker = dir.join("job-ran");
        let argv = [
            "/bin/sh".to_string(),
            "-c".to_string(),
            "printf started > \"$1\"".to_string(),
            "sh".to_string(),
            marker.display().to_string(),
            "secret arg".to_string(),
        ];
        let shells = ["/bin/sh", "/bin/bash", "/bin/zsh"];
        for shell in shells {
            if !Path::new(shell).is_file() {
                continue;
            }
            let _ = std::fs::remove_file(&marker);
            let prepared = foreground_resume_in(&dir, shell, &argv, &dir)
                .unwrap_or_else(|| panic!("{shell} can stage a foreground job"));
            let command_line = prepared.argv.join(" ");
            assert!(
                !command_line.contains("secret arg"),
                "{shell} put the secret on the command line: {command_line}"
            );
            assert!(
                prepared
                    .extra_env
                    .iter()
                    .all(|(_, value)| !value.contains("secret arg")),
                "{shell} put the secret in the environment"
            );
            for path in &prepared.cleanup {
                if path.is_file() {
                    let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
                    assert_eq!(mode, 0o600, "{shell} private file mode {mode:o} {path:?}");
                }
            }
            let mut env = prepared.extra_env.clone();
            env.push(("HOME".to_string(), home.display().to_string()));
            if shell.ends_with("/sh") {
                env.push(("LUVUS_ORIG_ENV".to_string(), profile.display().to_string()));
            }
            if shell.ends_with("/zsh") {
                if let Some(origin) = env.iter_mut().find(|(key, _)| key == "LUVUS_ORIG_ZDOTDIR") {
                    origin.1.clear();
                }
            }
            assert!(
                pty_launch(
                    &prepared.argv,
                    &env,
                    b"stolen-by-profile\n",
                    &marker,
                    &prepared.cleanup,
                ),
                "{shell} profile read consumed the resume job"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn pty_launch(
        argv: &[String],
        env: &[(String, String)],
        input: &[u8],
        marker: &Path,
        cleanup: &[PathBuf],
    ) -> bool {
        use std::io::Write;
        let Some((program, args)) = argv.split_first() else {
            return false;
        };
        let system = portable_pty::native_pty_system();
        let pair = system
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("pty");
        let mut command = portable_pty::CommandBuilder::new(program);
        for arg in args {
            command.arg(arg);
        }
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = pair.slave.spawn_command(command).expect("spawn shell");
        drop(pair.slave);
        if let Ok(mut writer) = pair.master.take_writer() {
            let _ = writer.write_all(input);
            let _ = writer.flush();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(6);
        let mut ran = false;
        let mut reaped = false;
        while std::time::Instant::now() < deadline {
            let job_done =
                marker.is_file() && std::fs::metadata(marker).is_ok_and(|meta| meta.len() > 0);
            let cleaned = cleanup.iter().all(|path| !path.exists());
            if job_done && cleaned {
                ran = true;
                break;
            }
            if child.try_wait().ok().flatten().is_some() {
                reaped = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if !reaped && child.try_wait().ok().flatten().is_none() {
            if let Some(pid) = child.process_id() {
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
            }
            let _ = child.kill();
            let kill_deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < kill_deadline {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        }
        ran
    }

    #[cfg(unix)]
    #[test]
    fn zsh_wrapper_preserves_explicit_unset_zdotdir() {
        if !Path::new("/bin/zsh").is_file() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "luvus-resume-zsh-unset-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let home = dir.join("home");
        let old_zdot = dir.join("old-zdot");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&old_zdot).unwrap();
        let home_rc_ran = dir.join("home-rc-ran");
        let old_rc_ran = dir.join("old-rc-ran");
        let job_marker = dir.join("job-ran");
        std::fs::write(old_zdot.join(".zshenv"), "unset ZDOTDIR\n").unwrap();
        std::fs::write(
            old_zdot.join(".zshrc"),
            format!(
                "printf old > {}\n",
                shell_quote(&old_rc_ran.display().to_string())
            ),
        )
        .unwrap();
        std::fs::write(
            home.join(".zshrc"),
            format!(
                "printf home > {}\n",
                shell_quote(&home_rc_ran.display().to_string())
            ),
        )
        .unwrap();
        let argv = [
            "/bin/sh".to_string(),
            "-c".to_string(),
            "printf ok > \"$1\"".to_string(),
            "sh".to_string(),
            job_marker.display().to_string(),
        ];
        let prepared = foreground_resume_in(&dir, "/bin/zsh", &argv, &dir).expect("zsh foreground");
        let mut env = prepared.extra_env.clone();
        env.push(("HOME".to_string(), home.display().to_string()));
        if let Some(origin) = env.iter_mut().find(|(key, _)| key == "LUVUS_ORIG_ZDOTDIR") {
            origin.1 = old_zdot.display().to_string();
        }
        assert!(
            pty_launch(&prepared.argv, &env, b"", &job_marker, &prepared.cleanup),
            "zsh foreground job should run and clean up"
        );
        assert!(
            home_rc_ran.is_file(),
            "unset ZDOTDIR in .zshenv must cause $HOME/.zshrc to run"
        );
        assert!(
            !old_rc_ran.exists(),
            "old ZDOTDIR/.zshrc must not run after .zshenv unsets ZDOTDIR"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn foreground_job_returns_to_the_selected_directory_after_profile_chdir() {
        let shell = ["/bin/bash", "/bin/sh"]
            .into_iter()
            .find(|path| Path::new(path).is_file());
        let Some(shell) = shell else {
            return;
        };
        let dir = std::env::temp_dir().join(format!(
            "luvus-resume-cwd-job-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let home = dir.join("home");
        let work = dir.join("work");
        let elsewhere = dir.join("elsewhere");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let profile = format!("cd {}\n", shell_quote(&elsewhere.display().to_string()));
        std::fs::write(home.join(".bashrc"), &profile).unwrap();
        let env_profile = dir.join("profile");
        std::fs::write(&env_profile, &profile).unwrap();
        let marker = dir.join("pwd");
        let argv = [
            "/bin/sh".to_string(),
            "-c".to_string(),
            "pwd > \"$1\"".to_string(),
            "sh".to_string(),
            marker.display().to_string(),
        ];
        let prepared = foreground_resume_in(&dir, shell, &argv, &work).expect("stage");
        let mut env = prepared.extra_env.clone();
        env.push(("HOME".to_string(), home.display().to_string()));
        if shell.ends_with("/sh") {
            env.push((
                "LUVUS_ORIG_ENV".to_string(),
                env_profile.display().to_string(),
            ));
        }
        assert!(
            pty_launch(&prepared.argv, &env, b"\n", &marker, &prepared.cleanup),
            "{shell} should run the job"
        );
        let recorded = std::fs::read_to_string(&marker).unwrap();
        let expected = work.canonicalize().unwrap();
        let recorded = PathBuf::from(recorded.trim()).canonicalize().unwrap();
        assert_eq!(
            recorded, expected,
            "{shell} ran the job outside the selected directory"
        );

        let missing = dir.join("gone");
        std::fs::create_dir(&missing).unwrap();
        let skipped = dir.join("skipped");
        let argv = [
            "/bin/sh".to_string(),
            "-c".to_string(),
            "pwd > \"$1\"".to_string(),
            "sh".to_string(),
            skipped.display().to_string(),
        ];
        let prepared = foreground_resume_in(&dir, shell, &argv, &missing).expect("stage missing");
        std::fs::remove_dir(&missing).unwrap();
        assert!(
            !pty_launch(&prepared.argv, &env, b"\n", &skipped, &prepared.cleanup),
            "a missing directory must not run the command elsewhere"
        );
        assert!(!skipped.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn env_shell_expands_parameters_without_executing_substitutions() {
        if !Path::new("/bin/sh").is_file() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "luvus-resume-env-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let sourced = dir.join("sourced");
        std::fs::write(
            home.join("profile"),
            format!(
                "printf ok > {}\n",
                shell_quote(&sourced.display().to_string())
            ),
        )
        .unwrap();
        let marker = dir.join("job");
        let argv = [
            "/bin/sh".to_string(),
            "-c".to_string(),
            "printf ok > \"$1\"".to_string(),
            "sh".to_string(),
            marker.display().to_string(),
        ];
        let prepared = foreground_resume_in(&dir, "/bin/sh", &argv, &dir).expect("stage");
        let mut env = prepared.extra_env;
        env.push(("HOME".to_string(), home.display().to_string()));
        env.push(("LUVUS_ORIG_ENV".to_string(), "${HOME}/profile".into()));
        assert!(
            pty_launch(&prepared.argv, &env, b"", &marker, &prepared.cleanup),
            "expandable ENV should still reach the foreground job"
        );
        assert!(sourced.is_file(), "${{HOME}}/profile was not sourced");

        let bad = dir.join("bad");
        let prepared = foreground_resume_in(&dir, "/bin/sh", &argv, &dir).expect("stage unsafe");
        let mut env = prepared.extra_env;
        env.push(("HOME".to_string(), home.display().to_string()));
        env.push((
            "LUVUS_ORIG_ENV".to_string(),
            format!("$(touch {})", bad.display()),
        ));
        let _ = pty_launch(
            &prepared.argv,
            &env,
            b"",
            &dir.join("unused"),
            &prepared.cleanup,
        );
        assert!(!bad.exists(), "ENV command substitution must not run");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn powershell_batch_shim_preserves_safe_literal_args_and_rejects_unsafe_ones() {
        let dir = std::env::temp_dir().join(format!(
            "luvus-resume-ps-batch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let shim = dir.join("echo-args.cmd");
        let out = dir.join("out.txt");
        let injected = dir.join("injected.txt");
        // Batch shim forwards %* to PowerShell to record exact argv received.
        std::fs::write(
            &shim,
            format!(
                "@echo off\r\npowershell -NoProfile -Command \"Set-Content -LiteralPath '{}' -Value ($args -join '|')\" -- %*\r\n",
                out.display()
            ),
        )
        .unwrap();
        let prepared = foreground_resume_in(
            &dir,
            "powershell",
            &[
                shim.display().to_string(),
                "a&b".into(),
                "two words".into(),
                String::new(),
            ],
            &dir,
        )
        .expect("stage batch resume");
        let status = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &prepared.argv[3]])
            .status()
            .expect("run powershell batch launcher");
        assert!(status.success());
        assert!(!prepared.live_path.exists());
        let recorded = std::fs::read_to_string(&out).unwrap_or_default();
        assert_eq!(recorded.trim(), "a&b|two words|");

        // Unsafe characters (`%` or `"`) must fail closed without running the shim.
        let _ = std::fs::remove_file(&out);
        let unsafe_prepared = foreground_resume_in(
            &dir,
            "powershell",
            &[
                shim.display().to_string(),
                format!("\" & echo bad > \"{}\"", injected.display()),
            ],
            &dir,
        )
        .expect("stage unsafe batch resume");
        let status = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &unsafe_prepared.argv[3]])
            .status()
            .expect("run unsafe batch launcher");
        assert!(status.success());
        assert!(!out.exists(), "unsafe batch argument must fail closed");
        assert!(!injected.exists(), "unsafe batch argument must not execute");
        assert!(!unsafe_prepared.live_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_sequences_are_accepted_until_the_limit() {
        let mut stream = Stream::default();
        let body = vec![b'a'; SEQUENCE_LIMIT - OPEN.len() - 2];
        assert_eq!(stream.feed(&[OPEN, &body, b"\x1b\\"].concat()).len(), 1);
        assert!(stream.feed(&[OPEN, &body, b"a\x1b\\"].concat()).is_empty());
    }
}
