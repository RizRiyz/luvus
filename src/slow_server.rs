//! Decides what `luvus` does when a running server misses its pings.
//!
//! The main loop answers pings, so a loaded machine can delay a ping for
//! seconds while the server is fine. Restarting then ends every agent in every
//! pane. `uhp.stats` is answered off the main loop and reports whether that
//! loop is still moving, so the client waits for a slow server and restarts
//! only one that is stuck or gone.

use std::time::Duration;

use serde_json::Value;

use crate::ipc::main_loop::State;

/// How long `luvus` waits for a slow server before giving up on attaching.
pub(crate) const BUSY_PATIENCE: Duration = Duration::from_secs(30);
/// One main-loop pass this long means the loop is stuck, not slow.
const STUCK_PASS: Duration = Duration::from_secs(60);
/// Startup (session restore) this long means startup is stuck.
const STUCK_STARTUP: Duration = Duration::from_secs(120);

/// What the server said about its main loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LoopHealth {
    /// The server reported its main-loop state.
    Reported(State),
    /// The server answered but is too old to report its main loop.
    Unreported,
    /// No answer.
    Silent,
}

/// What to do with a server that missed its pings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SlowServer {
    /// Keep waiting for a ping to succeed.
    Wait,
    /// The server is stuck or gone: restart it.
    Restart,
    /// The server is alive but slow: give up attaching and leave it running.
    LeaveRunning,
}

/// Decides from the latest reading, whether any reading during this wait
/// showed a live loop, and how long the client has waited out of `patience`.
pub(crate) fn decide(
    latest: LoopHealth,
    seen_alive: bool,
    waited: Duration,
    patience: Duration,
) -> SlowServer {
    if let LoopHealth::Reported(state) = latest {
        match state {
            State::Busy { elapsed } if elapsed >= STUCK_PASS => return SlowServer::Restart,
            State::Starting { elapsed } if elapsed >= STUCK_STARTUP => return SlowServer::Restart,
            _ => {}
        }
    }
    if waited < patience {
        return SlowServer::Wait;
    }
    if seen_alive {
        SlowServer::LeaveRunning
    } else {
        SlowServer::Restart
    }
}

/// Reads the main-loop state from a `uhp.stats` response.
pub(crate) fn health_from_stats(response: &Value) -> LoopHealth {
    let Some(main_loop) = response
        .get("result")
        .and_then(|result| result.get("main_loop"))
    else {
        return LoopHealth::Unreported;
    };
    let elapsed = Duration::from_millis(
        main_loop
            .get("busy_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    );
    match main_loop.get("state").and_then(Value::as_str) {
        Some("waiting") => LoopHealth::Reported(State::Waiting),
        Some("busy") => LoopHealth::Reported(State::Busy { elapsed }),
        Some("starting") => LoopHealth::Reported(State::Starting { elapsed }),
        _ => LoopHealth::Unreported,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SHORT: Duration = Duration::from_secs(1);

    fn busy(seconds: u64) -> LoopHealth {
        LoopHealth::Reported(State::Busy {
            elapsed: Duration::from_secs(seconds),
        })
    }

    #[test]
    fn a_slow_server_is_never_restarted_while_its_loop_moves() {
        for health in [LoopHealth::Reported(State::Waiting), busy(5), busy(59)] {
            assert_eq!(decide(health, true, SHORT, BUSY_PATIENCE), SlowServer::Wait);
            assert_eq!(
                decide(health, true, BUSY_PATIENCE, BUSY_PATIENCE),
                SlowServer::LeaveRunning,
                "{health:?}"
            );
        }
    }

    #[test]
    fn a_stuck_loop_is_restarted_at_once() {
        assert_eq!(
            decide(busy(60), true, SHORT, BUSY_PATIENCE),
            SlowServer::Restart
        );
        let stuck_startup = LoopHealth::Reported(State::Starting {
            elapsed: Duration::from_secs(120),
        });
        assert_eq!(
            decide(stuck_startup, true, SHORT, BUSY_PATIENCE),
            SlowServer::Restart
        );
    }

    #[test]
    fn a_long_restore_counts_as_alive() {
        let restoring = LoopHealth::Reported(State::Starting {
            elapsed: Duration::from_secs(90),
        });
        assert_eq!(
            decide(restoring, true, SHORT, BUSY_PATIENCE),
            SlowServer::Wait
        );
        assert_eq!(
            decide(restoring, true, BUSY_PATIENCE, BUSY_PATIENCE),
            SlowServer::LeaveRunning
        );
    }

    #[test]
    fn a_silent_or_old_server_is_restarted_only_after_the_wait() {
        for health in [LoopHealth::Silent, LoopHealth::Unreported] {
            assert_eq!(
                decide(health, false, SHORT, BUSY_PATIENCE),
                SlowServer::Wait
            );
            assert_eq!(
                decide(health, false, BUSY_PATIENCE, BUSY_PATIENCE),
                SlowServer::Restart,
                "{health:?}"
            );
        }
    }

    #[test]
    fn one_missed_reading_after_a_live_one_does_not_restart() {
        assert_eq!(
            decide(LoopHealth::Silent, true, BUSY_PATIENCE, BUSY_PATIENCE),
            SlowServer::LeaveRunning
        );
    }

    #[test]
    fn reads_each_state_from_stats() {
        let stats = |state: &str, busy_ms: u64| json!({"id":"1","result":{"type":"uhp_stats","main_loop":{"state":state,"busy_ms":busy_ms}}});
        assert_eq!(
            health_from_stats(&stats("waiting", 0)),
            LoopHealth::Reported(State::Waiting)
        );
        assert_eq!(health_from_stats(&stats("busy", 2_500)), busy_ms(2_500));
        assert_eq!(
            health_from_stats(&stats("starting", 7_000)),
            LoopHealth::Reported(State::Starting {
                elapsed: Duration::from_millis(7_000)
            })
        );
        assert_eq!(
            health_from_stats(&stats("dancing", 0)),
            LoopHealth::Unreported
        );
        assert_eq!(
            health_from_stats(&json!({"id":"1","result":{"type":"uhp_stats"}})),
            LoopHealth::Unreported
        );
    }

    #[test]
    fn reads_the_servers_own_stats_reply() {
        let reply = json!({"id":"1","result":crate::ipc::api::uhp_stats()});
        assert!(matches!(health_from_stats(&reply), LoopHealth::Reported(_)));
    }

    fn busy_ms(ms: u64) -> LoopHealth {
        LoopHealth::Reported(State::Busy {
            elapsed: Duration::from_millis(ms),
        })
    }
}
