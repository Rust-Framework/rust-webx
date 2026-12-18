//! Shared-backend degradation state for realtime ports (W-10).
//!
//! A Redis (or other shared backend) outage does not give a binary "up/down"
//! to callers: the resume store and fan-out publish fail predictably while the
//! backend is unreachable, and the node tracks the degradation state so
//! readiness, metrics and operators can see it.
//!
//! [`RealtimeDegradationState`] is a small concurrency-safe holder:
//!
//! * initially healthy (`online = true`);
//! * a backend failure marks it offline and records the first degradation
//!   timestamp plus the last error; a successful operation marks it online
//!   again and clears the error;
//! * counters/state stay low-cardinality: no per-room or per-tenant label.
//!
//! The state holder is optional on the port implementation: a store built
//! without it behaves exactly as before.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Read-only snapshot of the degradation state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DegradationSnapshot {
    /// Whether the shared backend is currently reachable.
    pub online: bool,
    /// Unix seconds when the current offline period started (`0` while online).
    pub degraded_since_unix_secs: u64,
    /// Last recorded backend error (`None` while online).
    pub last_error: Option<String>,
}

/// Concurrency-safe holder for the shared-backend degradation state.
#[derive(Default)]
pub struct RealtimeDegradationState {
    online: AtomicBool,
    degraded_since: AtomicU64,
    last_error: Mutex<Option<String>>,
}

impl RealtimeDegradationState {
    /// New state starting healthy.
    pub fn new() -> Self {
        Self {
            online: AtomicBool::new(true),
            degraded_since: AtomicU64::new(0),
            last_error: Mutex::new(None),
        }
    }

    /// Mark the backend reachable and clear the recorded error.
    pub fn mark_online(&self) {
        self.online.store(true, Ordering::Relaxed);
        self.degraded_since.store(0, Ordering::Relaxed);
        let mut last_error = self
            .last_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *last_error = None;
    }

    /// Mark the backend unreachable, recording the first failure timestamp and
    /// the error. A repeated failure while already offline keeps the original
    /// degradation timestamp and updates the last error.
    pub fn mark_offline(&self, error: impl Into<String>) {
        let was_online = self.online.swap(false, Ordering::Relaxed);
        if was_online {
            self.degraded_since
                .store(now_unix_secs(), Ordering::Relaxed);
        }
        let mut last_error = self
            .last_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *last_error = Some(error.into());
    }

    /// Whether the shared backend is currently reachable.
    pub fn is_online(&self) -> bool {
        self.online.load(Ordering::Relaxed)
    }

    /// Snapshot the current state.
    pub fn snapshot(&self) -> DegradationSnapshot {
        let last_error = self
            .last_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        DegradationSnapshot {
            online: self.online.load(Ordering::Relaxed),
            degraded_since_unix_secs: self.degraded_since.load(Ordering::Relaxed),
            last_error,
        }
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_healthy_and_records_first_offline_period() {
        let state = RealtimeDegradationState::new();
        assert!(state.is_online());
        assert_eq!(state.snapshot().degraded_since_unix_secs, 0);

        state.mark_offline("connection refused");
        let offline = state.snapshot();
        assert!(!offline.online);
        assert!(offline.degraded_since_unix_secs > 0);
        assert_eq!(offline.last_error.as_deref(), Some("connection refused"));

        // A repeated failure keeps the original degradation timestamp.
        let first_since = offline.degraded_since_unix_secs;
        state.mark_offline("command timeout");
        let still_offline = state.snapshot();
        assert_eq!(still_offline.degraded_since_unix_secs, first_since);
        assert_eq!(still_offline.last_error.as_deref(), Some("command timeout"));
    }

    #[test]
    fn recovery_clears_error_and_timestamp() {
        let state = RealtimeDegradationState::new();
        state.mark_offline("boom");
        assert!(!state.is_online());
        state.mark_online();
        let online = state.snapshot();
        assert!(online.online);
        assert_eq!(online.degraded_since_unix_secs, 0);
        assert_eq!(online.last_error, None);
    }
}
