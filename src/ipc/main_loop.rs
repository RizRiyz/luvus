//! Liveness of the server's main loop, readable without the main loop.
//!
//! A slow server and a dead one look the same to a ping, because the main loop
//! answers pings. The loop marks itself waiting only while it is blocked on its
//! event queue and busy for the rest of each pass. The API thread reads that state (through `uhp.stats`),
//! so a client can tell an overloaded server, which recovers, from a wedged
//! one, which never does. Two relaxed atomic stores per wake keep it cheap.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Sentinel for "the loop is blocked waiting for its next event".
const WAITING: u64 = 0;
/// Sentinel for "the loop has not made its first pass yet".
const STARTING: u64 = u64::MAX;

static EPOCH: OnceLock<Instant> = OnceLock::new();
/// `WAITING`, `STARTING`, or one plus the milliseconds since `EPOCH` when the
/// current loop iteration woke.
static BUSY_SINCE: AtomicU64 = AtomicU64::new(STARTING);

/// What the main loop is doing right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// The main loop has not made its first pass yet.
    Starting { elapsed: Duration },
    /// Blocked waiting for work, so it can answer at once.
    Waiting,
    /// Handling one batch of work for `elapsed`.
    Busy { elapsed: Duration },
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            Self::Starting { .. } => "starting",
            Self::Waiting => "waiting",
            Self::Busy { .. } => "busy",
        }
    }

    pub fn elapsed(self) -> Duration {
        match self {
            Self::Starting { elapsed } | Self::Busy { elapsed } => elapsed,
            Self::Waiting => Duration::ZERO,
        }
    }
}

fn epoch() -> Instant {
    *EPOCH.get_or_init(Instant::now)
}

fn millis_since_epoch(now: Instant) -> u64 {
    u64::try_from(now.saturating_duration_since(epoch()).as_millis()).unwrap_or(u64::MAX - 1)
}

/// Records the process start, so `Starting` reports how long startup has run.
pub fn start() {
    let _ = epoch();
}

/// How long the current pass has been busy so far, or `None` before the
/// first pass. It only reads the state.
pub fn pass_duration() -> Option<Duration> {
    busy_duration(BUSY_SINCE.load(Ordering::Relaxed), Instant::now())
}

/// Runs `receive` marked as waiting, then marks the loop busy again. Wrap only
/// the blocking receive: other work, such as writing a log line, must still
/// read as busy, or a loop stuck in it would look idle.
pub fn waiting<T>(receive: impl FnOnce() -> T) -> T {
    BUSY_SINCE.store(WAITING, Ordering::Relaxed);
    let received = receive();
    start_pass();
    received
}

/// Marks the start of a new busy pass.
pub fn start_pass() {
    let since = millis_since_epoch(Instant::now()).saturating_add(1);
    BUSY_SINCE.store(since.min(STARTING - 1), Ordering::Relaxed);
}

/// The current state, read from any thread.
pub fn state() -> State {
    decode(BUSY_SINCE.load(Ordering::Relaxed), Instant::now())
}

fn busy_duration(raw: u64, now: Instant) -> Option<Duration> {
    match raw {
        WAITING | STARTING => None,
        since => Some(Duration::from_millis(
            millis_since_epoch(now).saturating_sub(since - 1),
        )),
    }
}

fn decode(raw: u64, now: Instant) -> State {
    match raw {
        WAITING => State::Waiting,
        STARTING => State::Starting {
            elapsed: now.saturating_duration_since(epoch()),
        },
        since => State::Busy {
            elapsed: Duration::from_millis(millis_since_epoch(now).saturating_sub(since - 1)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_each_state_from_the_raw_marker() {
        let now = epoch() + Duration::from_millis(5_000);
        assert_eq!(decode(WAITING, now), State::Waiting);
        assert_eq!(
            decode(STARTING, now),
            State::Starting {
                elapsed: Duration::from_millis(5_000)
            }
        );
        // Woke 1.2 s after the epoch, read 5 s after it.
        assert_eq!(
            decode(1_201, now),
            State::Busy {
                elapsed: Duration::from_millis(3_800)
            }
        );
    }

    #[test]
    fn busy_duration_ignores_waiting_and_starting() {
        let now = epoch() + Duration::from_millis(2_000);
        assert_eq!(busy_duration(WAITING, now), None);
        assert_eq!(busy_duration(STARTING, now), None);
        assert_eq!(busy_duration(501, now), Some(Duration::from_millis(1_500)));
    }

    #[test]
    fn a_wake_never_reads_as_a_sentinel() {
        // A reading taken before the epoch's first millisecond still counts as busy.
        let at_epoch = epoch();
        let raw = millis_since_epoch(at_epoch).saturating_add(1);
        assert_ne!(raw, WAITING);
        assert_ne!(raw, STARTING);
        assert!(matches!(decode(raw, at_epoch), State::Busy { .. }));
    }

    #[test]
    fn state_names_match_the_documented_values() {
        assert_eq!(State::Waiting.name(), "waiting");
        assert_eq!(
            State::Busy {
                elapsed: Duration::ZERO
            }
            .name(),
            "busy"
        );
        assert_eq!(
            State::Starting {
                elapsed: Duration::ZERO
            }
            .name(),
            "starting"
        );
    }
}
