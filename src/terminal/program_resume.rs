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

mod identity;
mod launch;
mod posix;
mod powershell;
mod protocol;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use identity::current_user_marker;
use identity::user_marker_matches;
pub(crate) use identity::{observe_batch, ProcessIdentity};
pub(crate) use launch::{
    foreground_resume, launch_plan, read_foreground_marker, remove_resume_paths,
    remove_staged_resume_files, ForegroundMarker, ResumeLaunchMode,
};
use protocol::{authenticate, command_name, Stream};

const CLOCK_SKEW: u64 = 60;
const SEQUENCE_LIMIT: usize = 8192;
const OPEN: &[u8] = b"\x1b]7577;";
const MAX_ARGS: usize = 64;
const MAX_PENDING_REPORTS: usize = 32;
const MAX_PENDING_BYTES: usize = 64 * 1024;
#[cfg(test)]
const TOKEN_MIN: usize = 22;
const TOKEN_MAX: usize = 64;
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
        if value.argv.len() > MAX_ARGS
            || value
                .argv
                .iter()
                .any(|arg| arg.chars().any(char::is_control))
            || !command_name(value.argv.first()?)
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
    /// Launcher of the restored job, kept after its hint is replaced or
    /// cleared, until that job exits. `None` for a restored pane root.
    restored_job: Option<(u32, String, PathBuf)>,
    restored_job_misses: u8,
    /// Private marker file tracking the restored foreground launcher's
    /// startup and exit.
    foreground_marker: Option<PathBuf>,
    /// Shell root and launcher marker of a restored foreground job, with that
    /// shell's start marker. `None` for direct resumes and ordinary reports.
    foreground_root: Option<(u32, String, PathBuf)>,
    /// An earlier or queued session capture may contain a hint for this PTY.
    /// Cleared only after a newer snapshot omitting it commits.
    pub(crate) may_be_saved: bool,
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
            restored_job: None,
            restored_job_misses: 0,
            foreground_marker: None,
            foreground_root: None,
            may_be_saved: false,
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
            state.may_be_saved = true;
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
        // The marker file goes away with the reports, so it can no longer
        // prove that the restored job exited.
        self.restored_job = None;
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
        self.restored_job = None;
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

    fn accepts(&self, report: &Report, process: Option<&ProcessIdentity>, now: u64) -> bool {
        now.abs_diff(report.time) <= CLOCK_SKEW
            && self
                .owners
                .get(&report.pid)
                .is_none_or(|owner| report.time >= owner.latest)
            && process.is_some_and(|p| !p.start.is_empty() && !p.user.is_empty())
    }

    pub(crate) fn retires_command(
        &self,
        report: &Report,
        process: Option<&ProcessIdentity>,
        now: u64,
    ) -> bool {
        self.may_be_saved
            && (self.frozen || self.selected == Some(report.pid))
            && matches!(report.action, None | Some(ReportAction::Clear))
            && self.accepts(report, process, now)
    }

    /// `now` is the unix time at which the report is judged. A delayed
    /// observation must not reinstate a command after its acceptance window,
    /// including after a tombstone from that window has expired. A clear that
    /// was already accepted keeps the time of that decision.
    pub(crate) fn apply_observed_at(
        &mut self,
        report: Report,
        process: Option<ProcessIdentity>,
        rank: Option<u16>,
        now: u64,
    ) -> bool {
        if !self.accepts(&report, process.as_ref(), now) {
            return false;
        }
        let Some(process) = process else { return false };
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
        } else if let Some(record) = self.owners.get_mut(&owner) {
            record.foreground = true;
            record.expires_at = None;
            self.foreground_root = self
                .foreground_marker
                .clone()
                .map(|marker| (root, root_start.to_string(), marker));
            self.restored_job.clone_from(&self.foreground_root);
            self.restored_job_misses = 0;
        }
        Vec::new()
    }

    /// Shell root and private launcher marker of a restored foreground job,
    /// while its hint or its hidden arguments still depend on it.
    pub(crate) fn foreground_watch(&self) -> Option<(u32, String, PathBuf)> {
        self.foreground_root
            .as_ref()
            .filter(|_| {
                self.owners
                    .values()
                    .any(|record| record.foreground && record.command.is_some())
            })
            .or(self.restored_job.as_ref())
            .cloned()
    }

    pub(crate) fn watches_restored_job(&self) -> bool {
        self.restored_job.is_some()
    }

    /// Stop hiding arguments once the restored job is gone, so an agent the
    /// user starts in the pane later keeps its launch options.
    fn note_restored_job(&mut self, alive: bool) -> bool {
        if self.restored_job.is_none() {
            return false;
        }
        if alive {
            self.restored_job_misses = 0;
            return false;
        }
        self.restored_job_misses = self.restored_job_misses.saturating_add(1);
        if self.restored_job_misses < 2 {
            return false;
        }
        self.restored_job = None;
        std::mem::take(&mut self.hide_process_arguments)
    }

    /// `alive` means the launcher marker still names a live job, or startup
    /// has not finished. A single confirmed miss does not start the exit
    /// grace: the confirming scan can arrive after this grace window when
    /// the process snapshot itself is late. Callers omit uncertain reads
    /// instead of passing `false`.
    pub(crate) fn note_foreground(&mut self, alive: bool, now: std::time::Instant) -> bool {
        let shown = self.note_restored_job(alive);
        self.note_foreground_hint(alive, now) || shown
    }

    fn note_foreground_hint(&mut self, alive: bool, now: std::time::Instant) -> bool {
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

    pub(crate) fn needs_liveness(&self) -> bool {
        self.foreground_root.is_some()
            || self.restored_job.is_some()
            || (!self.frozen
                && self.owners.values().any(|record| {
                    record
                        .command
                        .as_ref()
                        .is_some_and(|command| !command.direct)
                }))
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

    /// Apply one liveness result. `start` is the start marker the scan
    /// checked: a result for an earlier process that reused this pid must not
    /// expire the record a newer report installed while the scan ran.
    pub(crate) fn note_owner(
        &mut self,
        pid: u32,
        start: &str,
        alive: bool,
        now: std::time::Instant,
    ) -> bool {
        if self.frozen {
            return false;
        }
        let Some(record) = self.owners.get_mut(&pid) else {
            return false;
        };
        if record
            .command
            .as_ref()
            .is_none_or(|command| command.start != start)
        {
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

static ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub(crate) fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn enabled() -> bool {
    ENABLED.load(std::sync::atomic::Ordering::Relaxed)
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
