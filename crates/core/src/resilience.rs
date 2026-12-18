//! Shared resilience primitives: retry/backoff, circuit breaker, bulkhead.
//!
//! These are deliberately small and dependency-free (besides tokio). They used
//! to live in `rust-webx-ai`; the implementation now lives in core so the AI
//! gateway (`webx_ai::resilience` re-exports these types) and the outbound call
//! policy layer (`webx_client::call`) share one implementation and one set of
//! semantics.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Error classification consumed by [`RetryPolicy::should_retry`].
///
/// `rust-webx-ai` implements this for `ProviderError`; callers with their own
/// error type implement it once at their boundary.
pub trait Retryable {
    /// Whether another attempt may succeed.
    fn is_retryable(&self) -> bool;
}

/// Month abbreviations as they appear in RFC 1123 HTTP dates.
const HTTP_DATE_MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Convert a civil date to a proleptic-Gregorian day count (Howard Hinnant's
/// `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - if month <= 2 { 1 } else { 0 };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146097 + day_of_era - 719_468
}

/// Parse an RFC 1123 HTTP date (`Sun, 06 Nov 1994 08:49:37 GMT`) into Unix
/// epoch seconds. Returns `None` when the shape or any field is invalid.
fn http_date_to_epoch_seconds(value: &str) -> Option<u64> {
    let tokens: Vec<&str> = value
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|token| !token.is_empty())
        .collect();
    // RFC 1123: weekday, day, month, year, HH:MM:SS, zone. A weekday token is
    // optional here; tolerate both five- and six-token shapes.
    let (day, month, year, time) = match tokens.len() {
        6 => (tokens[1], tokens[2], tokens[3], tokens[4]),
        5 => (tokens[0], tokens[1], tokens[2], tokens[3]),
        _ => return None,
    };
    let day: u32 = day.parse().ok()?;
    let year: i64 = year.parse().ok()?;
    let month = HTTP_DATE_MONTHS
        .iter()
        .position(|candidate| *candidate == month)?;
    let month = month as u32 + 1;
    let mut time_parts = time.split(':');
    let hour: u32 = time_parts.next()?.parse().ok()?;
    let minute: u32 = time_parts.next()?.parse().ok()?;
    let second: u32 = time_parts.next()?.parse().ok()?;

    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour >= 24
        || minute >= 60
        || second >= 60
    {
        return None;
    }

    let days = days_from_civil(year, month as i64, day as i64);
    let seconds = days * 86_400 + hour as i64 * 3_600 + minute as i64 * 60 + second as i64;
    u64::try_from(seconds).ok()
}

/// Parse a `Retry-After` header value (RFC 9110 §10.2.3): either an integer
/// number of delta-seconds, or an HTTP-date.
///
/// A date in the past resolves to a zero wait. Malformed or unrecognized
/// values return `None` so the caller falls back to its computed backoff.
/// Parsers are kept std-only; the produced `Duration` is still bounded by the
/// caller's backoff cap and remaining budget before any sleep.
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(seconds) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let epoch_seconds = http_date_to_epoch_seconds(trimmed)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(Duration::from_secs(epoch_seconds.saturating_sub(now)))
}

impl Retryable for bool {
    fn is_retryable(&self) -> bool {
        *self
    }
}

/// Which failure classes a [`RetryPolicy`] may retry.
///
/// A small additive bit-set: combine classes with [`RetryClass::union`] or the
/// `|` operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryClass(u16);

impl RetryClass {
    /// Nothing is retryable.
    pub const NONE: Self = Self(0);
    /// Connection establishment failed (DNS/TCP/TLS).
    pub const CONNECT: Self = Self(1 << 0);
    /// A connect, header or body deadline elapsed.
    pub const TIMEOUT: Self = Self(1 << 1);
    /// HTTP `408 Request Timeout`.
    pub const STATUS_408: Self = Self(1 << 2);
    /// HTTP `425 Too Early`.
    pub const STATUS_425: Self = Self(1 << 3);
    /// HTTP `429 Too Many Requests` (honors `Retry-After`).
    pub const STATUS_429: Self = Self(1 << 4);
    /// HTTP `502 Bad Gateway`.
    pub const STATUS_502: Self = Self(1 << 5);
    /// HTTP `503 Service Unavailable`.
    pub const STATUS_503: Self = Self(1 << 6);
    /// HTTP `504 Gateway Timeout`.
    pub const STATUS_504: Self = Self(1 << 7);
    /// The default outbound set: connect, timeout, 429, 502, 503, 504.
    pub const DEFAULT: Self = Self(
        Self::CONNECT.0
            | Self::TIMEOUT.0
            | Self::STATUS_429.0
            | Self::STATUS_502.0
            | Self::STATUS_503.0
            | Self::STATUS_504.0,
    );

    /// Whether every class in `other` is present in `self`.
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Union of two class sets.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Add `other` to this set.
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

impl Default for RetryClass {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl std::ops::BitOr for RetryClass {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        self.union(rhs)
    }
}

/// Retry/backoff policy for one request.
///
/// The defaults preserve the pre-lift AI gateway behavior (`max_attempts = 3`,
/// 100 ms base, 2 s cap, jittered). Outbound callers start from
/// [`RetryPolicy::outbound_default`] where `max_attempts = 1` (no retries until
/// explicitly enabled).
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    max_attempts: usize,
    base_delay: Duration,
    max_delay: Duration,
    jitter: bool,
    retry_budget_percent: f64,
    retry_on: RetryClass,
    honor_retry_after: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(2),
            jitter: true,
            retry_budget_percent: 10.0,
            retry_on: RetryClass::DEFAULT,
            honor_retry_after: true,
        }
    }
}

impl RetryPolicy {
    /// A policy that never waits between attempts (tests, local providers).
    pub fn immediate() -> Self {
        Self {
            max_attempts: 3,
            base_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            jitter: false,
            ..Self::default()
        }
    }

    /// The outbound call-policy default: one attempt (retry off until enabled),
    /// 50 ms base, 500 ms cap, full retry budget.
    pub fn outbound_default() -> Self {
        Self {
            max_attempts: 1,
            base_delay: Duration::from_millis(50),
            max_delay: Duration::from_millis(500),
            jitter: true,
            retry_budget_percent: 10.0,
            retry_on: RetryClass::DEFAULT,
            honor_retry_after: true,
        }
    }

    /// Override the attempt cap (must be at least 1).
    pub fn with_max_attempts(mut self, max_attempts: usize) -> Self {
        self.max_attempts = max_attempts.max(1);
        self
    }

    /// Override the exponential backoff base.
    pub fn with_base_delay(mut self, base_delay: Duration) -> Self {
        self.base_delay = base_delay;
        self
    }

    /// Override the backoff cap.
    pub fn with_max_delay(mut self, max_delay: Duration) -> Self {
        self.max_delay = max_delay;
        self
    }

    /// Enable or disable full jitter.
    pub fn with_jitter(mut self, jitter: bool) -> Self {
        self.jitter = jitter;
        self
    }

    /// Set the retry-amplification budget (percent of normal calls; default 10).
    ///
    /// Negative values clamp to `0` (no retry tokens) and values above `100`
    /// clamp to `100`.
    pub fn with_retry_budget_percent(mut self, percent: f64) -> Self {
        self.retry_budget_percent = if percent.is_finite() {
            percent.clamp(0.0, 100.0)
        } else {
            0.0
        };
        self
    }

    /// Override which failure classes are retryable.
    pub fn with_retry_on(mut self, retry_on: RetryClass) -> Self {
        self.retry_on = retry_on;
        self
    }

    /// Honor an upstream `Retry-After` hint instead of computed backoff.
    pub fn with_honor_retry_after(mut self, honor: bool) -> Self {
        self.honor_retry_after = honor;
        self
    }

    /// Maximum attempts for one request.
    pub fn max_attempts(&self) -> usize {
        self.max_attempts
    }

    /// Exponential backoff base delay.
    pub fn base_delay(&self) -> Duration {
        self.base_delay
    }

    /// Backoff cap.
    pub fn max_delay(&self) -> Duration {
        self.max_delay
    }

    /// Whether jitter is enabled.
    pub fn jitter(&self) -> bool {
        self.jitter
    }

    /// Retry-amplification budget percent.
    pub fn retry_budget_percent(&self) -> f64 {
        self.retry_budget_percent
    }

    /// Retryable failure classes.
    pub fn retry_on(&self) -> RetryClass {
        self.retry_on
    }

    /// Whether an upstream `Retry-After` hint is honored.
    pub fn honor_retry_after(&self) -> bool {
        self.honor_retry_after
    }

    /// Delay before attempt `attempt` (1-based). `retry_after` wins when set
    /// and honor_retry_after is enabled.
    pub fn delay(&self, attempt: usize, retry_after: Option<Duration>) -> Duration {
        if self.honor_retry_after {
            if let Some(retry_after) = retry_after {
                return retry_after;
            }
        }
        let exponent = attempt.saturating_sub(1).min(31) as u32;
        let backoff = self
            .base_delay
            .saturating_mul(2u32.saturating_pow(exponent))
            .min(self.max_delay);
        if !self.jitter || backoff.is_zero() {
            return backoff;
        }
        // 50%..100% of the capped backoff; deterministic enough for a retry hint.
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.subsec_nanos())
            .unwrap_or_default();
        let factor = 0.5 + f64::from(nanos % 1000) / 2000.0;
        backoff.mul_f64(factor)
    }

    /// Whether another attempt is allowed by the attempt cap.
    pub fn can_retry(&self, attempt: usize) -> bool {
        attempt < self.max_attempts
    }

    /// Whether a retryable error should be retried after `attempt` (1-based).
    pub fn should_retry<T: Retryable + ?Sized>(&self, attempt: usize, error: &T) -> bool {
        attempt < self.max_attempts && error.is_retryable()
    }
}

/// Observable circuit state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    /// Normal traffic.
    Closed,
    /// Rejecting traffic until the cooldown ends.
    Open,
    /// Probes are allowed.
    HalfOpen,
}

/// One circuit's state, for readiness/metrics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CircuitSnapshot<K> {
    /// Circuit key (model, service name, ...).
    pub key: K,
    /// Effective state at the snapshot instant (an expired cooldown reports
    /// `HalfOpen`, because the next request is allowed as the probe).
    pub state: CircuitState,
}

/// Policy for a circuit breaker.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CircuitBreakerPolicy {
    /// Sliding failure-ratio window.
    pub window: Duration,
    /// Minimum samples in the window before the ratio can trip the breaker.
    pub min_requests: u32,
    /// Failure ratio (`0.0..=1.0`) that trips the breaker once `min_requests`
    /// samples are present.
    pub failure_ratio: f64,
    /// Consecutive failures that trip the breaker regardless of the window.
    pub consecutive_failures: u32,
    /// How long the breaker stays open before allowing half-open probes.
    pub open_for: Duration,
    /// Number of concurrent probes allowed in the half-open state.
    pub half_open_probes: u32,
}

impl Default for CircuitBreakerPolicy {
    fn default() -> Self {
        Self {
            window: Duration::from_secs(10),
            min_requests: 20,
            failure_ratio: 0.5,
            consecutive_failures: 5,
            open_for: Duration::from_secs(5),
            half_open_probes: 2,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum State {
    Closed {
        failures: u32,
    },
    Open {
        until: Instant,
    },
    /// A probe window. `probe_until` bounds the probes so a caller that obtains
    /// permission but never records a result (provider hot-reloaded away,
    /// bulkhead full, task cancelled) cannot wedge the circuit forever.
    HalfOpen {
        probe_until: Instant,
        in_flight: u32,
    },
}

/// Per-key circuit breaker.
///
/// `new(threshold, cooldown)` preserves the original consecutive-failure
/// behavior; [`Self::from_policy`] enables sliding-window failure ratios and
/// multiple half-open probes for outbound calls.
pub struct CircuitBreaker<K = String> {
    policy: CircuitBreakerPolicy,
    /// When true, the ratio rule is disabled (`min_requests = 0`).
    ratio_enabled: bool,
    outcomes: Mutex<HashMap<K, VecDeque<(Instant, bool)>>>,
    states: Mutex<HashMap<K, State>>,
}

impl<K> CircuitBreaker<K>
where
    K: Eq + Hash + Clone,
{
    /// A breaker that opens after `failure_threshold` consecutive failures and
    /// probes again after `cooldown`.
    pub fn new(failure_threshold: u32, cooldown: Duration) -> Self {
        Self {
            policy: CircuitBreakerPolicy {
                window: cooldown,
                min_requests: 0,
                failure_ratio: 1.0,
                consecutive_failures: failure_threshold.max(1),
                open_for: cooldown,
                half_open_probes: 1,
            },
            ratio_enabled: false,
            outcomes: Mutex::new(HashMap::new()),
            states: Mutex::new(HashMap::new()),
        }
    }

    /// A breaker configured by a [`CircuitBreakerPolicy`].
    pub fn from_policy(policy: CircuitBreakerPolicy) -> Self {
        let ratio_enabled = policy.min_requests > 0 && policy.failure_ratio > 0.0;
        Self {
            policy: CircuitBreakerPolicy {
                consecutive_failures: policy.consecutive_failures.max(1),
                open_for: policy.open_for,
                half_open_probes: policy.half_open_probes.max(1),
                ..policy
            },
            ratio_enabled,
            outcomes: Mutex::new(HashMap::new()),
            states: Mutex::new(HashMap::new()),
        }
    }

    /// The effective policy.
    pub fn policy(&self) -> CircuitBreakerPolicy {
        self.policy
    }

    /// Whether a request may be attempted now.
    pub fn allow(&self, key: &K) -> bool {
        let now = Instant::now();
        let mut states = self.lock_states();
        match states.get(key).copied() {
            None | Some(State::Closed { .. }) => true,
            Some(State::Open { until }) => {
                if now >= until {
                    states.insert(
                        key.clone(),
                        State::HalfOpen {
                            probe_until: now + self.policy.open_for,
                            in_flight: 1,
                        },
                    );
                    true
                } else {
                    false
                }
            }
            Some(State::HalfOpen {
                probe_until,
                in_flight,
            }) => {
                if in_flight < self.policy.half_open_probes {
                    states.insert(
                        key.clone(),
                        State::HalfOpen {
                            probe_until,
                            in_flight: in_flight + 1,
                        },
                    );
                    true
                } else if now < probe_until {
                    false
                } else {
                    // The previous probe never reported back; start a fresh
                    // window instead of wedging the circuit permanently.
                    states.insert(
                        key.clone(),
                        State::HalfOpen {
                            probe_until: now + self.policy.open_for,
                            in_flight: 1,
                        },
                    );
                    true
                }
            }
        }
    }

    /// Record a successful call.
    pub fn record_success(&self, key: &K) {
        self.record_outcome(key, true);
        self.lock_states()
            .insert(key.clone(), State::Closed { failures: 0 });
    }

    /// Abandon an in-flight probe without counting it as success or failure.
    ///
    /// Call this when a previously permitted attempt is given up before it
    /// reaches the upstream (provider hot-reloaded away, bulkhead full, budget
    /// exhausted). It releases the half-open permit so the circuit is not
    /// locked out waiting for a result that will never arrive.
    pub fn release_probe(&self, key: &K) {
        let now = Instant::now();
        let mut states = self.lock_states();
        if let Some(State::HalfOpen {
            probe_until,
            in_flight,
        }) = states.get(key).copied()
        {
            let remaining = in_flight.saturating_sub(1);
            states.insert(
                key.clone(),
                State::HalfOpen {
                    probe_until: if remaining == 0 { now } else { probe_until },
                    in_flight: remaining,
                },
            );
        }
    }

    /// Record a failed call; opens the circuit at the policy threshold.
    pub fn record_failure(&self, key: &K) {
        self.record_outcome(key, false);
        let now = Instant::now();
        let mut states = self.lock_states();
        let next = match states.get(key).copied() {
            Some(State::HalfOpen { .. }) => State::Open {
                until: now + self.policy.open_for,
            },
            Some(State::Closed { failures }) => {
                let failures = failures.saturating_add(1);
                if failures >= self.policy.consecutive_failures {
                    State::Open {
                        until: now + self.policy.open_for,
                    }
                } else {
                    State::Closed { failures }
                }
            }
            Some(State::Open { until }) => State::Open { until },
            None => {
                if self.policy.consecutive_failures <= 1 {
                    State::Open {
                        until: now + self.policy.open_for,
                    }
                } else {
                    State::Closed { failures: 1 }
                }
            }
        };
        let should_trip = matches!(next, State::Open { .. });
        states.insert(key.clone(), next);
        drop(states);
        if should_trip {
            self.lock_outcomes().remove(key);
        }
    }

    /// Current state (for metrics/admin).
    pub fn state(&self, key: &K) -> CircuitState {
        match self.lock_states().get(key).copied() {
            None | Some(State::Closed { .. }) => CircuitState::Closed,
            Some(State::Open { .. }) => CircuitState::Open,
            Some(State::HalfOpen { .. }) => CircuitState::HalfOpen,
        }
    }

    /// Remaining open cooldown for `key`, if currently open.
    pub fn retry_after(&self, key: &K) -> Option<Duration> {
        let now = Instant::now();
        match self.lock_states().get(key).copied() {
            Some(State::Open { until }) if now < until => Some(until - now),
            _ => None,
        }
    }

    /// Snapshot every tracked key. An `Open` circuit whose cooldown elapsed
    /// reports `HalfOpen`: the next request becomes the probe.
    pub fn snapshot(&self) -> Vec<CircuitSnapshot<K>> {
        let now = Instant::now();
        self.lock_states()
            .iter()
            .map(|(key, state)| CircuitSnapshot {
                key: key.clone(),
                state: match state {
                    State::Closed { .. } => CircuitState::Closed,
                    State::HalfOpen { .. } => CircuitState::HalfOpen,
                    State::Open { until } if now >= *until => CircuitState::HalfOpen,
                    State::Open { .. } => CircuitState::Open,
                },
            })
            .collect()
    }

    fn record_outcome(&self, key: &K, success: bool) {
        if !self.ratio_enabled {
            return;
        }
        let now = Instant::now();
        let window = self.policy.window;
        let mut outcomes = self.lock_outcomes();
        let entry = outcomes.entry(key.clone()).or_default();
        entry.push_back((now, success));
        while let Some((at, _)) = entry.front() {
            if now.duration_since(*at) > window {
                entry.pop_front();
            } else {
                break;
            }
        }
        let samples = entry.len() as u32;
        let failures = entry.iter().filter(|(_, ok)| !*ok).count() as u32;
        drop(outcomes);
        if !success
            && samples >= self.policy.min_requests
            && f64::from(failures) / f64::from(samples.max(1)) >= self.policy.failure_ratio
        {
            let mut states = self.lock_states();
            states.insert(
                key.clone(),
                State::Open {
                    until: now + self.policy.open_for,
                },
            );
            drop(states);
            self.lock_outcomes().remove(key);
        }
    }

    fn lock_states(&self) -> std::sync::MutexGuard<'_, HashMap<K, State>> {
        self.states
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_outcomes(&self) -> std::sync::MutexGuard<'_, HashMap<K, VecDeque<(Instant, bool)>>> {
        self.outcomes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Bulkhead failure.
#[derive(Debug, Error)]
pub enum BulkheadError {
    /// The upstream already has `max_concurrent` in-flight calls.
    #[error("provider concurrency limit reached: {provider}")]
    Full {
        /// Upstream/provider key.
        provider: String,
    },
    /// The semaphore was closed.
    #[error("provider bulkhead closed: {provider}")]
    Closed {
        /// Upstream/provider key.
        provider: String,
    },
}

/// A held concurrency slot; dropping it releases the slot.
pub struct BulkheadPermit {
    _permit: OwnedSemaphorePermit,
}

impl std::fmt::Debug for BulkheadPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BulkheadPermit").finish_non_exhaustive()
    }
}

/// Per-key concurrency limit.
pub struct Bulkhead {
    max_concurrent: usize,
    max_wait: Duration,
    providers: Mutex<HashMap<String, Arc<Semaphore>>>,
}

impl Bulkhead {
    /// Cap each key at `max_concurrent` in-flight calls; wait up to `max_wait`
    /// for a slot before failing fast.
    pub fn new(max_concurrent: usize, max_wait: Duration) -> Self {
        Self {
            max_concurrent: max_concurrent.max(1),
            max_wait,
            providers: Mutex::new(HashMap::new()),
        }
    }

    /// The configured per-key concurrency cap.
    pub fn max_concurrent(&self) -> usize {
        self.max_concurrent
    }

    /// Acquire a slot for `provider`.
    pub async fn acquire(&self, provider: &str) -> Result<BulkheadPermit, BulkheadError> {
        let semaphore = self.semaphore(provider);
        match tokio::time::timeout(self.max_wait, semaphore.acquire_owned()).await {
            Ok(Ok(permit)) => Ok(BulkheadPermit { _permit: permit }),
            Ok(Err(_)) => Err(BulkheadError::Closed {
                provider: provider.to_string(),
            }),
            Err(_) => Err(BulkheadError::Full {
                provider: provider.to_string(),
            }),
        }
    }

    /// Try to acquire a slot without waiting.
    pub fn try_acquire(&self, provider: &str) -> Option<BulkheadPermit> {
        self.semaphore(provider)
            .try_acquire_owned()
            .ok()
            .map(|permit| BulkheadPermit { _permit: permit })
    }

    fn semaphore(&self, provider: &str) -> Arc<Semaphore> {
        let mut providers = self
            .providers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        providers
            .entry(provider.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(self.max_concurrent)))
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_is_exponential_and_capped() {
        let policy = RetryPolicy::default()
            .with_base_delay(Duration::from_millis(100))
            .with_max_delay(Duration::from_millis(250))
            .with_jitter(false);
        assert_eq!(policy.delay(1, None), Duration::from_millis(100));
        assert_eq!(policy.delay(2, None), Duration::from_millis(200));
        assert_eq!(policy.delay(3, None), Duration::from_millis(250));
        assert_eq!(
            policy.delay(1, Some(Duration::from_secs(2))),
            Duration::from_secs(2)
        );
    }

    #[test]
    fn retry_requires_a_retryable_error_and_an_attempt_left() {
        let policy = RetryPolicy::default().with_max_attempts(2);
        assert!(policy.should_retry(1, &true));
        assert!(!policy.should_retry(2, &true));
        assert!(!policy.should_retry(1, &false));
        assert_eq!(RetryPolicy::outbound_default().max_attempts(), 1);
    }

    #[test]
    fn retry_after_parses_delta_seconds_and_http_dates() {
        assert_eq!(parse_retry_after("120"), Some(Duration::from_secs(120)));
        // RFC 1123 date in the past resolves to a zero wait.
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(Duration::ZERO)
        );
        // Malformed / unrecognized values fall back to computed backoff.
        assert_eq!(parse_retry_after(""), None);
        assert_eq!(parse_retry_after("not-a-date"), None);
        assert_eq!(parse_retry_after("300.5"), None);
    }

    #[test]
    fn retry_class_combines_and_contains() {
        let mut class = RetryClass::CONNECT | RetryClass::STATUS_503;
        assert!(class.contains(RetryClass::CONNECT));
        assert!(!class.contains(RetryClass::TIMEOUT));
        class.insert(RetryClass::TIMEOUT);
        assert!(class.contains(RetryClass::CONNECT | RetryClass::TIMEOUT));
        assert!(RetryClass::DEFAULT.contains(RetryClass::STATUS_429));
        assert!(!RetryClass::DEFAULT.contains(RetryClass::STATUS_408));
    }

    #[test]
    fn circuit_opens_at_threshold_and_half_opens_after_cooldown() {
        let cooldown = Duration::from_millis(5);
        let breaker = CircuitBreaker::new(2, cooldown);
        assert_eq!(breaker.state(&"k".to_string()), CircuitState::Closed);
        assert!(breaker.allow(&"k".to_string()));
        breaker.record_failure(&"k".to_string());
        assert!(breaker.allow(&"k".to_string()));
        breaker.record_failure(&"k".to_string());
        assert_eq!(breaker.state(&"k".to_string()), CircuitState::Open);
        assert!(!breaker.allow(&"k".to_string()));

        std::thread::sleep(cooldown + Duration::from_millis(1));
        // After cooldown, the next allow becomes the single half-open probe.
        assert!(breaker.allow(&"k".to_string()));
        assert_eq!(breaker.state(&"k".to_string()), CircuitState::HalfOpen);
        assert!(!breaker.allow(&"k".to_string()), "only one probe");
        breaker.record_success(&"k".to_string());
        assert_eq!(breaker.state(&"k".to_string()), CircuitState::Closed);
    }

    #[test]
    fn half_open_probe_self_heals_when_result_is_never_recorded() {
        let cooldown = Duration::from_millis(10);
        let breaker = CircuitBreaker::new(1, cooldown);
        assert!(breaker.allow(&"k".to_string()));
        breaker.record_failure(&"k".to_string());
        assert_eq!(breaker.state(&"k".to_string()), CircuitState::Open);

        std::thread::sleep(cooldown + Duration::from_millis(1));
        // First probe is granted, then the caller disappears (never records).
        assert!(breaker.allow(&"k".to_string()));
        assert_eq!(breaker.state(&"k".to_string()), CircuitState::HalfOpen);
        assert!(!breaker.allow(&"k".to_string()), "one probe at a time");

        // The probe window expires on its own: the circuit must not wedge.
        std::thread::sleep(cooldown + Duration::from_millis(1));
        assert!(
            breaker.allow(&"k".to_string()),
            "a stuck probe must not lock the model out forever"
        );

        // release_probe hands back the window immediately.
        breaker.release_probe(&"k".to_string());
        assert!(
            breaker.allow(&"k".to_string()),
            "release_probe frees the window at once"
        );
    }

    #[test]
    fn ratio_policy_trips_after_min_requests() {
        let breaker = CircuitBreaker::from_policy(CircuitBreakerPolicy {
            min_requests: 4,
            failure_ratio: 0.5,
            consecutive_failures: 100,
            open_for: Duration::from_millis(20),
            half_open_probes: 2,
            ..CircuitBreakerPolicy::default()
        });
        let key = "svc".to_string();
        breaker.record_success(&key);
        breaker.record_success(&key);
        breaker.record_failure(&key);
        assert_eq!(breaker.state(&key), CircuitState::Closed);
        breaker.record_failure(&key);
        assert_eq!(breaker.state(&key), CircuitState::Open);
        assert!(!breaker.allow(&key));
        assert!(breaker.retry_after(&key).is_some());
    }

    #[tokio::test]
    async fn bulkhead_limits_concurrency_and_releases_on_drop() {
        let bulkhead = Bulkhead::new(1, Duration::from_millis(1));
        let first = bulkhead.acquire("p").await.expect("first slot");
        assert!(bulkhead.try_acquire("p").is_none());
        assert!(matches!(
            bulkhead.acquire("p").await,
            Err(BulkheadError::Full { .. })
        ));
        drop(first);
        assert!(bulkhead.try_acquire("p").is_some());
    }
}
