//! Streaming lifecycle primitives: split timeouts, heartbeat tracking,
//! disconnect settlement.
//!
//! The executor already drives the overall deadline and deferred settle; this
//! module factors the lifecycle decisions into small, testable primitives so a
//! custom gateway can enforce:
//!
//! * **headers timeout** — wait for the first upstream headers/delta;
//! * **idle timeout** — watchdog between streamed deltas (heartbeats reset it);
//! * **overall deadline** — hard upper bound for the whole stream;
//! * **actual-usage settle** — after a disconnect, settle with the usage
//!   accumulated up to that point, never the pre-flight estimate alone.
//!
//! Settlement is idempotent: a second `finish` is a no-op and cannot double-charge.

use std::time::Duration;
use std::time::Instant;

use webx_ai::{Usage, UsageStatus};

/// Timeout split for one streamed response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamLifecycleConfig {
    /// Time to wait for the first headers/delta from the upstream.
    pub headers_timeout: Duration,
    /// Time the stream may sit idle between deltas.
    pub idle_timeout: Duration,
    /// Hard upper bound for the whole stream.
    pub overall_deadline: Duration,
}

impl Default for StreamLifecycleConfig {
    fn default() -> Self {
        Self {
            headers_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(30),
            overall_deadline: Duration::from_secs(120),
        }
    }
}

impl StreamLifecycleConfig {
    /// Build a config with all three timeouts.
    pub fn new(
        headers_timeout: Duration,
        idle_timeout: Duration,
        overall_deadline: Duration,
    ) -> Self {
        Self {
            headers_timeout,
            idle_timeout,
            overall_deadline,
        }
    }

    /// Instant by which the first headers/delta must arrive.
    pub fn headers_deadline(&self, started: Instant) -> Instant {
        started + self.headers_timeout
    }

    /// Instant by which the next delta must arrive, given `last_activity`.
    pub fn idle_deadline(&self, last_activity: Instant) -> Instant {
        last_activity + self.idle_timeout
    }

    /// Hard deadline for the whole stream.
    pub fn overall_deadline(&self, started: Instant) -> Instant {
        started + self.overall_deadline
    }

    /// Whether the headers window has elapsed with no activity.
    pub fn headers_expired(&self, started: Instant, now: Instant) -> bool {
        now >= self.headers_deadline(started)
    }

    /// Whether the idle watchdog has elapsed since `last_activity`.
    pub fn idle_expired(&self, last_activity: Instant, now: Instant) -> bool {
        now >= self.idle_deadline(last_activity)
    }

    /// Whether the overall deadline has elapsed.
    pub fn overall_expired(&self, started: Instant, now: Instant) -> bool {
        now >= self.overall_deadline(started)
    }
}

/// Tracks the last activity (delta or heartbeat) of an open stream.
#[derive(Debug, Clone)]
pub struct StreamHeartbeat {
    last_activity: Instant,
}

impl StreamHeartbeat {
    /// Start tracking at `now`.
    pub fn new(now: Instant) -> Self {
        Self { last_activity: now }
    }

    /// Record activity (a delta or a keep-alive heartbeat).
    pub fn touch(&mut self, now: Instant) {
        self.last_activity = now;
    }

    /// Last activity instant.
    pub fn last_activity(&self) -> Instant {
        self.last_activity
    }

    /// Whether the idle watchdog has elapsed.
    pub fn idle_expired(&self, idle_timeout: Duration, now: Instant) -> bool {
        now >= self.last_activity + idle_timeout
    }
}

/// Outcome of settling a stream after completion or disconnect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamOutcome {
    /// Usage accumulated up to the finish point.
    pub usage: Usage,
    /// Actual cost in micro-USD for the accumulated usage.
    pub cost_micros: u64,
    /// How the stream ended.
    pub status: UsageStatus,
    /// Whether settlement ran. A repeated finish leaves this `false`.
    pub settled: bool,
}

/// Folds streamed usage deltas and settles exactly once.
#[derive(Debug, Clone)]
pub struct UsageAccumulator {
    usage: Usage,
    settled: bool,
}

impl Default for UsageAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl UsageAccumulator {
    /// Empty accumulator.
    pub fn new() -> Self {
        Self {
            usage: Usage::ZERO,
            settled: false,
        }
    }

    /// Fold another usage delta.
    pub fn add(&mut self, usage: Usage) {
        self.usage += usage;
    }

    /// Usage accumulated so far.
    pub fn current(&self) -> Usage {
        self.usage
    }

    /// Settle with the accumulated usage and final cost. Idempotent: a second
    /// call returns the previous outcome with `settled = false`.
    pub fn finish(&mut self, status: UsageStatus, cost_micros: u64) -> StreamOutcome {
        if self.settled {
            return StreamOutcome {
                usage: self.usage,
                cost_micros,
                status,
                settled: false,
            };
        }
        self.settled = true;
        StreamOutcome {
            usage: self.usage,
            cost_micros,
            status,
            settled: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_timeouts_fire_in_order() {
        let config = StreamLifecycleConfig::default();
        let started = Instant::now();
        let now = started + Duration::from_secs(5);

        assert!(!config.headers_expired(started, now));
        assert!(!config.idle_expired(started, now));
        assert!(!config.overall_expired(started, now));

        let late = started + Duration::from_secs(11);
        assert!(config.headers_expired(started, late));
        assert!(!config.idle_expired(started, late));
        assert!(!config.overall_expired(started, late));

        let idle_late = started + Duration::from_secs(31);
        assert!(config.idle_expired(started, idle_late));
    }

    #[test]
    fn heartbeat_touch_resets_idle_window() {
        let mut heartbeat = StreamHeartbeat::new(Instant::now());
        let now = Instant::now();
        heartbeat.touch(now + Duration::from_secs(20));
        assert!(!heartbeat.idle_expired(Duration::from_secs(30), now + Duration::from_secs(40)));
    }

    #[test]
    fn accumulator_folds_usage_and_settles_once() {
        let mut accumulator = UsageAccumulator::new();
        accumulator.add(Usage::new(10, 4));
        accumulator.add(Usage::new(2, 6));

        let outcome = accumulator.finish(UsageStatus::ClientGone, 1_200);
        assert!(outcome.settled);
        assert_eq!(outcome.usage.total_tokens(), 22);
        assert_eq!(outcome.cost_micros, 1_200);

        let repeat = accumulator.finish(UsageStatus::Completed, 9_999);
        assert!(!repeat.settled);
        assert_eq!(repeat.cost_micros, 9_999);
        // The settled usage is preserved; the second settle does not add it again.
        assert_eq!(accumulator.current().total_tokens(), 22);
    }
}
