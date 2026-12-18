//! P1 resilience primitives: retry/backoff, circuit breaker, bulkhead.
//!
//! The implementations live in [`webx_core::resilience`] so the AI gateway and
//! the outbound call-policy layer (`webx_client::call`) share one set of
//! primitives and one set of semantics. This module re-exports the core types;
//! the `ProviderError` classification and the model-keyed breaker stay
//! AI-specific adapters over the shared implementation.

use crate::provider::{ModelKey, ProviderError};
use std::time::Duration;

pub use webx_core::resilience::{
    Bulkhead, BulkheadError, BulkheadPermit, CircuitState, RetryPolicy,
};

impl webx_core::resilience::Retryable for ProviderError {
    fn is_retryable(&self) -> bool {
        ProviderError::is_retryable(self)
    }
}

/// One model's circuit state, for readiness/metrics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CircuitSnapshot {
    /// Upstream key.
    pub model: ModelKey,
    /// Effective state at the snapshot instant (an expired cooldown reports
    /// `HalfOpen`, because the next request is allowed as the probe).
    pub state: CircuitState,
}

/// Per-model circuit breaker (thin adapter over the shared core breaker).
pub struct CircuitBreaker {
    inner: webx_core::resilience::CircuitBreaker<ModelKey>,
}

impl CircuitBreaker {
    /// A breaker that opens after `failure_threshold` consecutive failures and
    /// probes again after `cooldown`.
    pub fn new(failure_threshold: u32, cooldown: Duration) -> Self {
        Self {
            inner: webx_core::resilience::CircuitBreaker::new(failure_threshold, cooldown),
        }
    }

    /// Whether a request may be attempted now.
    pub fn allow(&self, key: &ModelKey) -> bool {
        self.inner.allow(key)
    }

    /// Record a successful call.
    pub fn record_success(&self, key: &ModelKey) {
        self.inner.record_success(key);
    }

    /// Abandon an in-flight probe without counting it as success or failure.
    pub fn release_probe(&self, key: &ModelKey) {
        self.inner.release_probe(key);
    }

    /// Record a failed call; opens the circuit at the threshold.
    pub fn record_failure(&self, key: &ModelKey) {
        self.inner.record_failure(key);
    }

    /// Current state (for metrics/admin).
    pub fn state(&self, key: &ModelKey) -> CircuitState {
        self.inner.state(key)
    }

    /// Snapshot every tracked model.
    pub fn snapshot(&self) -> Vec<CircuitSnapshot> {
        self.inner
            .snapshot()
            .into_iter()
            .map(|entry| CircuitSnapshot {
                model: entry.key,
                state: entry.state,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> ModelKey {
        ModelKey::new("provider", "model")
    }

    #[test]
    fn retry_requires_a_retryable_error_and_an_attempt_left() {
        let policy = RetryPolicy::default().with_max_attempts(2);
        assert!(policy.should_retry(1, &ProviderError::Unavailable("down".into())));
        assert!(!policy.should_retry(2, &ProviderError::Unavailable("down".into())));
        assert!(!policy.should_retry(1, &ProviderError::InvalidRequest("bad".into())));
    }

    #[test]
    fn circuit_opens_at_threshold_and_half_opens_after_cooldown() {
        let cooldown = Duration::from_millis(5);
        let breaker = CircuitBreaker::new(2, cooldown);
        assert_eq!(breaker.state(&key()), CircuitState::Closed);
        assert!(breaker.allow(&key()));
        breaker.record_failure(&key());
        assert!(breaker.allow(&key()));
        breaker.record_failure(&key());
        assert_eq!(breaker.state(&key()), CircuitState::Open);
        assert!(!breaker.allow(&key()));

        std::thread::sleep(cooldown + Duration::from_millis(1));
        assert!(breaker.allow(&key()));
        assert_eq!(breaker.state(&key()), CircuitState::HalfOpen);
        assert!(!breaker.allow(&key()), "only one probe");
        breaker.record_success(&key());
        assert_eq!(breaker.state(&key()), CircuitState::Closed);
        let snapshot = breaker.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].model, key());
    }
}
