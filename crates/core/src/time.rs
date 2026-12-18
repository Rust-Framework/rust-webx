//! Clock port (2.4-5).
//!
//! Application code that needs "now" (audit timestamps, expiries, scheduling
//! decisions, quota windows) injects [`IClock`] instead of calling
//! `SystemTime::now()` directly. Production resolves [`SystemClock`]; tests
//! resolve [`TestClock`] and move time deterministically — no sleeps, no
//! flakiness.
//!
//! ```ignore
//! #[derive(Inject)]
//! struct CreateOrderHandler {
//!     #[inject]
//!     clock: Arc<dyn IClock>,
//! }
//! ```
//!
//! Monotonic durations (timeouts, retries, backoff) are **not** clock-based:
//! they stay on tokio timers, which `tokio::time::pause()` /
//! `#[tokio::test(start_paused = true)]` controls deterministically.

use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;

/// Time source injection point.
pub trait IClock: Send + Sync {
    /// Current wall-clock time.
    fn now(&self) -> SystemTime;

    /// Current unix time in seconds (clamped at the epoch).
    fn now_unix(&self) -> u64 {
        self.now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0)
    }

    /// Current unix time in milliseconds (clamped at the epoch).
    fn now_unix_millis(&self) -> u64 {
        self.now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0)
    }
}

/// Production clock: reads the system wall clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl IClock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Controllable clock for tests and simulations.
///
/// Starts at a fixed instant and only moves when [`TestClock::advance`] or
/// [`TestClock::set`] is called.
#[derive(Debug)]
pub struct TestClock {
    now: Mutex<SystemTime>,
}

impl TestClock {
    /// Clock frozen at `at`.
    pub fn new(at: SystemTime) -> Self {
        Self {
            now: Mutex::new(at),
        }
    }

    /// Clock frozen at `unix_seconds` after the epoch.
    pub fn from_unix(unix_seconds: u64) -> Self {
        Self::new(UNIX_EPOCH + Duration::from_secs(unix_seconds))
    }

    /// Move the clock forward by `by`.
    pub fn advance(&self, by: Duration) {
        let mut now = self
            .now
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *now = now
            .checked_add(by)
            .unwrap_or_else(|| UNIX_EPOCH + Duration::from_secs(u64::MAX));
    }

    /// Set the clock to an absolute instant.
    pub fn set(&self, at: SystemTime) {
        let mut now = self
            .now
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *now = at;
    }
}

impl Default for TestClock {
    fn default() -> Self {
        Self::new(SystemTime::now())
    }
}

impl IClock for TestClock {
    fn now(&self) -> SystemTime {
        *self
            .now
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Outbound header carrying the remaining end-to-end budget in milliseconds.
pub const X_WEBX_DEADLINE_MS: &str = "x-webx-deadline-ms";
/// Outbound header carrying the 1-based attempt number for one logical call.
pub const X_WEBX_ATTEMPT: &str = "x-webx-attempt";

/// Why a derived [`RequestBudget`] could not be granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum BudgetError {
    /// The remaining budget is below the configured minimum viable slice.
    #[error("insufficient request budget: {remaining:?} remaining, {min_viable:?} required")]
    Insufficient {
        /// Budget left on the parent deadline.
        remaining: Duration,
        /// Minimum slice required to start the call.
        min_viable: Duration,
    },
}

/// End-to-end remaining time budget for one logical call chain.
///
/// Monotonic (`std::time::Instant`): wall-clock jumps never extend or shrink a
/// budget. `None` deadline means unlimited. Values are cheap `Copy` and are
/// meant to be derived explicitly at each outbound call — never stored in
/// task-local state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestBudget {
    deadline: Option<Instant>,
}

impl RequestBudget {
    /// A budget with no deadline.
    pub fn unlimited() -> Self {
        Self { deadline: None }
    }

    /// A budget starting now that expires after `timeout`.
    ///
    /// A zero timeout yields an already-expired budget. An unrepresentable
    /// (overflowing) deadline saturates to "expired now" instead of panicking.
    pub fn after(timeout: Duration) -> Self {
        let now = Instant::now();
        Self {
            deadline: Some(now.checked_add(timeout).unwrap_or(now)),
        }
    }

    /// A budget from an explicit deadline.
    pub fn at(deadline: Instant) -> Self {
        Self {
            deadline: Some(deadline),
        }
    }

    /// Time left, or `None` when unlimited. An elapsed budget reports zero.
    pub fn remaining(&self) -> Option<Duration> {
        self.deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    /// The absolute monotonic deadline, if any.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Whether the deadline has elapsed (unlimited budgets never expire).
    pub fn is_expired(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// The tighter of two budgets (unlimited loses to any deadline).
    pub fn min(self, other: Self) -> Self {
        match (self.deadline, other.deadline) {
            (Some(a), Some(b)) => Self {
                deadline: Some(a.min(b)),
            },
            (Some(a), None) => Self { deadline: Some(a) },
            (None, Some(b)) => Self { deadline: Some(b) },
            (None, None) => Self::unlimited(),
        }
    }

    /// Derive a per-call budget:
    ///
    /// `cap = min(per_call, remaining - reserve)`; when the usable remainder is
    /// below `min_viable`, return [`BudgetError::Insufficient`] and do not send
    /// the request. An unlimited parent yields exactly `after(per_call)`.
    pub fn derive(
        &self,
        per_call: Duration,
        reserve: Duration,
        min_viable: Duration,
    ) -> Result<Self, BudgetError> {
        let Some(remaining) = self.remaining() else {
            if per_call < min_viable {
                return Err(BudgetError::Insufficient {
                    remaining: per_call,
                    min_viable,
                });
            }
            return Ok(Self::after(per_call));
        };
        let usable = remaining.saturating_sub(reserve);
        let selected = per_call.min(usable);
        if selected < min_viable {
            return Err(BudgetError::Insufficient {
                remaining: usable,
                min_viable,
            });
        }
        Ok(Self::after(selected))
    }
}

impl Default for RequestBudget {
    fn default() -> Self {
        Self::unlimited()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clock_only_moves_when_told_to() {
        let clock = TestClock::from_unix(1_700_000_000);
        assert_eq!(clock.now_unix(), 1_700_000_000);
        assert_eq!(clock.now_unix_millis(), 1_700_000_000_000);
        clock.advance(Duration::from_secs(90));
        assert_eq!(clock.now_unix(), 1_700_000_090, "no wall-clock drift");
        clock.set(UNIX_EPOCH + Duration::from_secs(5));
        assert_eq!(clock.now_unix(), 5);
    }

    #[test]
    fn system_clock_tracks_wall_time() {
        let clock = SystemClock;
        let first = clock.now_unix();
        let second = SystemClock.now_unix();
        assert!(second >= first);
    }

    #[test]
    fn unlimited_budget_derives_the_per_call_cap() {
        let budget = RequestBudget::unlimited();
        assert_eq!(budget.remaining(), None);
        assert!(!budget.is_expired());
        let derived = budget
            .derive(
                Duration::from_millis(200),
                Duration::from_millis(50),
                Duration::from_millis(10),
            )
            .expect("unlimited parent allows any call");
        let remaining = derived.remaining().expect("derived has a deadline");
        assert!(remaining <= Duration::from_millis(200));
        assert!(remaining > Duration::from_millis(150));
    }

    #[test]
    fn derive_caps_by_remaining_minus_reserve() {
        let parent = RequestBudget::after(Duration::from_millis(300));
        let derived = parent
            .derive(
                Duration::from_millis(500),
                Duration::from_millis(50),
                Duration::from_millis(10),
            )
            .expect("viable slice");
        let remaining = derived.remaining().expect("deadline");
        assert!(remaining <= Duration::from_millis(250));
        assert!(remaining > Duration::from_millis(200));
    }

    #[test]
    fn derive_rejects_an_insufficient_remaining_budget() {
        let parent = RequestBudget::after(Duration::ZERO);
        assert!(parent.is_expired());
        let error = parent
            .derive(
                Duration::from_millis(100),
                Duration::from_millis(10),
                Duration::from_millis(5),
            )
            .expect_err("expired budget cannot start a call");
        assert!(matches!(error, BudgetError::Insufficient { .. }));
    }

    #[test]
    fn an_overflowing_deadline_saturates_instead_of_panicking() {
        let budget = RequestBudget::after(Duration::from_secs(u64::MAX));
        assert!(
            budget.is_expired(),
            "saturating to now means the budget is exhausted"
        );
        assert_eq!(budget.remaining(), Some(Duration::ZERO));
    }

    #[test]
    fn min_keeps_the_tightest_deadline() {
        let tight = RequestBudget::after(Duration::from_millis(5));
        let loose = RequestBudget::after(Duration::from_secs(5));
        assert_eq!(tight.min(loose), tight);
        assert_eq!(RequestBudget::unlimited().min(tight), tight);
        assert_eq!(tight.min(RequestBudget::unlimited()), tight);
    }
}
