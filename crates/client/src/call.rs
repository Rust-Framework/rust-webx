//! Outbound call policy layer: budget, bulkhead, circuit breaker, bounded
//! retry with idempotency gate, `CallError` mapping and metrics.
//!
//! The layer wraps an existing [`HttpClient`] (`IHttpClient` stays the port);
//! it does not add a transport, protocol or crate. When no policy is attached
//! to a client, behavior is exactly the pre-existing client behavior.
//!
//! Order of one logical call:
//!
//! 1. **Budget gate** — an expired [`RequestBudget`] fails with
//!    [`CallError::BudgetExhausted`] without sending a request.
//! 2. **Bulkhead** — per-service `max_in_flight`; full fails immediately
//!    (`queue_timeout = 0`, [`CallError::Overloaded`]).
//! 3. **Breaker** — open circuit fails fast with [`CallError::Overloaded`]
//!    without taking a concurrency slot.
//! 4. **Retry loop** — only retryable classes, only `Safe`/`Key(k)` requests,
//!    bounded by `max_attempts`, the retry budget and the remaining deadline;
//!    backoff sleeps count against the budget.
//! 5. **Send** — the existing pooled hyper client (HTTP/1.1 keep-alive or h2c
//!    when `http2_only`), with `timeout_at` semantics from the budget.
//! 6. **Map** — `CallError` (status/problem+json, transport, overloaded,
//!    budget, cancelled, decode) converts to `webx_core::Error` preserving
//!    `status`, `code`, `retryable` and `trace_id`.
//! 7. **Observe** — `webx_client_*` metrics through [`IMeter`].

use crate::client::{HttpClient, IHttpClient, OutboundRequest, OutboundResponse, ResponseStream};
use crate::error::HttpClientError;
use async_trait::async_trait;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;
use tracing::Instrument;
use webx_core::error::{default_code_for_status, status_is_retryable, Error, ErrorKind};
use webx_core::metrics::IMeter;
use webx_core::resilience::{
    parse_retry_after, Bulkhead, CircuitBreaker, CircuitBreakerPolicy, CircuitState, RetryClass,
    RetryPolicy,
};
use webx_core::time::{RequestBudget, X_WEBX_ATTEMPT, X_WEBX_DEADLINE_MS};

/// Idempotency declaration for one outbound request.
///
/// Requests default to [`Idempotency::Unsafe`]: the policy layer never retries
/// an undeclared call. `Safe` (read-only / explicitly safe) and `Key(k)` (the
/// server deduplicates through the existing `Idempotency-Key` middleware)
/// unlock bounded retries.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Idempotency {
    /// Read-only or otherwise safe to repeat.
    Safe,
    /// Unsafe to repeat unless the server deduplicates by this key; `Key(k)`
    /// sets `Idempotency-Key: k` when the request did not supply one.
    Key(String),
    /// Not safe to repeat (the default).
    #[default]
    Unsafe,
}

impl Idempotency {
    /// Whether the policy layer may retry this request.
    pub fn allows_retry(&self) -> bool {
        matches!(self, Self::Safe | Self::Key(_))
    }
}

/// Per-service concurrency cap for outbound calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BulkheadPolicy {
    /// Maximum in-flight calls; excess calls fail immediately.
    pub max_in_flight: u32,
}

impl Default for BulkheadPolicy {
    fn default() -> Self {
        Self { max_in_flight: 64 }
    }
}

/// Outbound call policy attached to one named client.
///
/// Retry is off by default (`max_attempts = 1`); attaching a policy is itself
/// opt-in, so an unmodified `HttpClient` behaves exactly as before.
#[derive(Debug, Clone)]
pub struct CallPolicy {
    /// Retry/backoff and retry-amplification budget.
    pub retry: RetryPolicy,
    /// Sliding-window / consecutive-failure circuit breaker.
    pub breaker: CircuitBreakerPolicy,
    /// Concurrency bulkhead.
    pub bulkhead: BulkheadPolicy,
}

impl Default for CallPolicy {
    fn default() -> Self {
        Self {
            retry: RetryPolicy::outbound_default(),
            breaker: CircuitBreakerPolicy::default(),
            bulkhead: BulkheadPolicy::default(),
        }
    }
}

impl CallPolicy {
    /// A policy with retries disabled (the default).
    pub fn new() -> Self {
        Self::default()
    }

    /// Enable bounded retries up to `max_attempts` (hard-capped at 4).
    pub fn with_max_attempts(mut self, max_attempts: u32) -> Self {
        self.retry = self
            .retry
            .with_max_attempts(max_attempts.clamp(1, 4) as usize);
        self
    }

    /// Override the per-service in-flight cap.
    pub fn with_max_in_flight(mut self, max_in_flight: u32) -> Self {
        self.bulkhead.max_in_flight = max_in_flight.max(1);
        self
    }
}

/// Transport failure class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportErrorKind {
    /// DNS/TCP/TLS connection establishment failed.
    Connect,
    /// A connect, header or body deadline elapsed (including budget timeout).
    Timeout,
    /// Connection reset/closed mid-exchange.
    Reset,
    /// TLS handshake/validation failure.
    Tls,
    /// Malformed HTTP exchange / invalid request / blocked destination.
    Protocol,
}

/// Rich error for one outbound call.
///
/// [`IHttpClient::execute`] keeps its historical `HttpClientError` signature;
/// [`PolicyHttpClient::call`] returns `CallError` and
/// `From<CallError> for webx_core::Error` maps it onto the shared error carrier
/// preserving `status`, `code`, `retryable` and `trace_id`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CallError {
    /// The peer answered with a non-2xx status (problem+json parsed when
    /// present).
    #[error("upstream returned status {status} ({code})")]
    Status {
        /// HTTP status.
        status: u16,
        /// Stable machine-readable code (from problem+json or the status default).
        code: String,
        /// Whether the caller may retry.
        retryable: bool,
        /// Upstream trace id, when supplied.
        trace_id: Option<String>,
    },
    /// The exchange failed before a response status was received.
    #[error("transport error ({kind:?}): {message}")]
    Transport {
        /// Transport failure class.
        kind: TransportErrorKind,
        /// Diagnostic message (logs only, never put on the wire).
        message: String,
    },
    /// Local overload rejection (bulkhead full or circuit open).
    #[error("outbound call overloaded (retry after {retry_after_ms} ms)")]
    Overloaded {
        /// Suggested wait before retrying, in milliseconds.
        retry_after_ms: u64,
    },
    /// The end-to-end request budget was already exhausted.
    #[error("request budget exhausted")]
    BudgetExhausted,
    /// The call was cancelled (usually the caller dropped the future).
    #[error("outbound call cancelled")]
    Cancelled,
    /// The response body could not be decoded/collected.
    #[error("response decode error: {0}")]
    Decode(String),
}

impl CallError {
    /// HTTP status this error maps to on the wire.
    pub fn status_code(&self) -> u16 {
        match self {
            Self::Status { status, .. } => *status,
            Self::Transport { kind, .. } => match kind {
                TransportErrorKind::Timeout => 504,
                TransportErrorKind::Connect
                | TransportErrorKind::Reset
                | TransportErrorKind::Tls => 503,
                TransportErrorKind::Protocol => 502,
            },
            Self::Overloaded { .. } => 503,
            Self::BudgetExhausted => 504,
            Self::Cancelled => 499,
            Self::Decode(_) => 502,
        }
    }

    /// Short stable failure class for the outbound span `retry_reason` attribute.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Status { .. } => "status",
            Self::Transport { kind, .. } => match kind {
                TransportErrorKind::Connect => "connect",
                TransportErrorKind::Timeout => "timeout",
                TransportErrorKind::Reset => "reset",
                TransportErrorKind::Tls => "tls",
                TransportErrorKind::Protocol => "protocol",
            },
            Self::Overloaded { .. } => "overloaded",
            Self::BudgetExhausted => "budget",
            Self::Cancelled => "cancelled",
            Self::Decode(_) => "decode",
        }
    }

    /// Whether the caller may retry the same request.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Status {
                status, retryable, ..
            } => *retryable && matches!(status, 408 | 425 | 429 | 502 | 503 | 504),
            Self::Transport { kind, .. } => matches!(
                kind,
                TransportErrorKind::Connect | TransportErrorKind::Timeout
            ),
            Self::Overloaded { .. } => true,
            Self::BudgetExhausted | Self::Cancelled | Self::Decode(_) => false,
        }
    }

    /// Convert into the shared framework error carrier, preserving `status`,
    /// `code`, `retryable` and `trace_id`.
    pub fn into_error(self) -> Error {
        self.into()
    }
}

impl From<CallError> for Error {
    fn from(error: CallError) -> Self {
        match error {
            CallError::Status {
                status,
                code,
                retryable,
                trace_id,
            } => {
                let mut mapped = Error::new(ErrorKind::from_status(status), code)
                    .with_status(status)
                    .with_retryable(retryable);
                if let Some(trace_id) = trace_id {
                    mapped = mapped.with_extension("traceId", trace_id);
                }
                mapped
            }
            CallError::Transport { kind, message } => match kind {
                TransportErrorKind::Timeout => {
                    Error::new(ErrorKind::Unavailable, "upstream_timeout")
                        .with_status(504)
                        .with_retryable(true)
                        .with_operator(message)
                }
                TransportErrorKind::Connect
                | TransportErrorKind::Reset
                | TransportErrorKind::Tls => {
                    Error::new(ErrorKind::Unavailable, "upstream_unavailable")
                        .with_status(503)
                        .with_retryable(true)
                        .with_operator(message)
                }
                TransportErrorKind::Protocol => {
                    Error::new(ErrorKind::Unavailable, "upstream_protocol_error")
                        .with_status(502)
                        .with_retryable(false)
                        .with_operator(message)
                }
            },
            CallError::Overloaded { retry_after_ms } => {
                let seconds = retry_after_ms.div_ceil(1000).max(1);
                Error::too_many_requests(seconds, "upstream call overloaded")
            }
            CallError::BudgetExhausted => Error::new(ErrorKind::Unavailable, "budget_exhausted")
                .with_status(504)
                .with_retryable(false),
            CallError::Cancelled => Error::new(ErrorKind::Other, "cancelled")
                .with_status(499)
                .with_retryable(false),
            CallError::Decode(message) => {
                Error::new(ErrorKind::Unavailable, "upstream_decode_error")
                    .with_status(502)
                    .with_retryable(false)
                    .with_operator(message)
            }
        }
    }
}

impl CallError {
    fn from_http_error(error: HttpClientError) -> Self {
        match error {
            HttpClientError::Timeout(_) => Self::Transport {
                kind: TransportErrorKind::Timeout,
                message: error.to_string(),
            },
            HttpClientError::Connect(message) => {
                let kind = if message.to_ascii_lowercase().contains("tls")
                    || message.to_ascii_lowercase().contains("certificate")
                    || message.to_ascii_lowercase().contains("handshake")
                {
                    TransportErrorKind::Tls
                } else {
                    TransportErrorKind::Connect
                };
                Self::Transport { kind, message }
            }
            HttpClientError::Protocol(message) => {
                let lower = message.to_ascii_lowercase();
                let kind = if lower.contains("reset")
                    || lower.contains("broken pipe")
                    || lower.contains("closed")
                {
                    TransportErrorKind::Reset
                } else {
                    TransportErrorKind::Protocol
                };
                Self::Transport { kind, message }
            }
            HttpClientError::Body(message) => Self::Decode(message),
            HttpClientError::BodyTooLarge { limit } => {
                Self::Decode(format!("response body exceeded {limit} bytes"))
            }
            other @ (HttpClientError::InvalidRequest(_)
            | HttpClientError::InvalidUrl(_)
            | HttpClientError::BlockedAddress(_)
            | HttpClientError::UnknownClient(_)) => Self::Transport {
                kind: TransportErrorKind::Protocol,
                message: other.to_string(),
            },
        }
    }

    fn to_http_error(&self) -> HttpClientError {
        match self {
            Self::Status { status, code, .. } => {
                HttpClientError::Protocol(format!("upstream status {status}: {code}"))
            }
            Self::Transport { kind, message } => match kind {
                TransportErrorKind::Timeout => HttpClientError::Timeout(Duration::ZERO),
                TransportErrorKind::Connect | TransportErrorKind::Tls => {
                    HttpClientError::Connect(message.clone())
                }
                TransportErrorKind::Reset | TransportErrorKind::Protocol => {
                    HttpClientError::Protocol(message.clone())
                }
            },
            Self::Overloaded { .. } | Self::Cancelled => {
                HttpClientError::Protocol(self.to_string())
            }
            Self::BudgetExhausted => HttpClientError::Timeout(Duration::ZERO),
            Self::Decode(message) => HttpClientError::Body(message.clone()),
        }
    }
}

/// Small token bucket bounding retry amplification.
struct RetryBudget {
    state: Mutex<RetryBudgetState>,
    refill: f64,
    capacity: f64,
}

struct RetryBudgetState {
    tokens: f64,
}

impl RetryBudget {
    fn new(percent: f64) -> Self {
        let percent = if percent.is_finite() {
            percent.clamp(0.0, 100.0)
        } else {
            0.0
        };
        let refill = percent / 100.0;
        // 10% -> one-token burst; 100% -> ten-token burst.
        let capacity = if percent <= 0.0 {
            0.0
        } else {
            (percent / 10.0).max(1.0)
        };
        Self {
            state: Mutex::new(RetryBudgetState { tokens: capacity }),
            refill,
            capacity,
        }
    }

    fn try_take(&self) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.tokens >= 1.0 - 1e-9 {
            state.tokens = (state.tokens - 1.0).max(0.0);
            true
        } else {
            false
        }
    }

    fn replenish(&self) {
        if self.refill <= 0.0 {
            return;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.tokens = (state.tokens + self.refill).min(self.capacity);
    }

    fn remaining(&self) -> f64 {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .tokens
    }
}

struct InflightGuard {
    counter: Arc<AtomicU64>,
    meter: Option<Arc<dyn IMeter>>,
    name: String,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        let value = self
            .counter
            .fetch_sub(1, Ordering::Relaxed)
            .saturating_sub(1);
        if let Some(meter) = &self.meter {
            meter
                .gauge("webx_client_inflight", &[("client", self.name.as_str())])
                .set(value as f64);
        }
    }
}

/// Policy-wrapped named HTTP client.
///
/// Register it through `HostBuilder::add_http_client_with_policy`; callers keep
/// injecting `Arc<dyn IHttpClient>`. Use [`Self::call`] when the rich
/// [`CallError`] (problem+json `code` / `retryable` / `trace_id`) is wanted.
pub struct PolicyHttpClient {
    inner: HttpClient,
    name: String,
    policy: CallPolicy,
    bulkhead: Bulkhead,
    breaker: CircuitBreaker<String>,
    retry_budget: RetryBudget,
    meter: Option<Arc<dyn IMeter>>,
    inflight: Arc<AtomicU64>,
}

impl PolicyHttpClient {
    /// Wrap `inner` with `policy`.
    pub fn new(inner: HttpClient, policy: CallPolicy) -> Self {
        let name = inner.name().to_string();
        let bulkhead = Bulkhead::new(
            policy.bulkhead.max_in_flight.max(1) as usize,
            Duration::ZERO,
        );
        let breaker = CircuitBreaker::from_policy(policy.breaker);
        let retry_budget = RetryBudget::new(policy.retry.retry_budget_percent());
        Self {
            inner,
            name,
            policy,
            bulkhead,
            breaker,
            retry_budget,
            meter: None,
            inflight: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Record `webx_client_*` metrics through `meter`.
    pub fn with_meter(mut self, meter: Arc<dyn IMeter>) -> Self {
        self.meter = Some(meter);
        self
    }

    /// The attached policy.
    pub fn policy(&self) -> &CallPolicy {
        &self.policy
    }

    /// Current circuit state of this client (for readiness/metrics).
    pub fn breaker_state(&self) -> CircuitState {
        self.breaker.state(&self.name)
    }

    /// Execute one logical call and return a rich [`CallError`] on failure.
    ///
    /// Unlike [`IHttpClient::execute`], a non-2xx response is returned as
    /// [`CallError::Status`] after parsing an `application/problem+json` body
    /// for `code` / `retryable` / `traceId`.
    pub async fn call(&self, request: OutboundRequest) -> Result<OutboundResponse, CallError> {
        let response = self.execute_inner(request).await?;
        if response.is_success() {
            return Ok(response);
        }
        Err(map_status_response(response).await)
    }

    async fn execute_inner(&self, request: OutboundRequest) -> Result<OutboundResponse, CallError> {
        let started = Instant::now();
        let client_name = self.name.clone();
        let inflight = self.inflight.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(meter) = &self.meter {
            meter
                .gauge("webx_client_inflight", &[("client", &client_name)])
                .set(inflight as f64);
        }
        let _inflight_guard = InflightGuard {
            counter: Arc::clone(&self.inflight),
            meter: self.meter.clone(),
            name: client_name.clone(),
        };

        let outcome = self.run_attempts(request).await;
        let attempts = match &outcome {
            Ok((_, attempts)) => *attempts,
            Err((_, attempts)) => *attempts,
        };

        // Breaker feedback and metrics use the final classified outcome.
        let outcome_label = match &outcome {
            Ok((response, _)) => {
                if response.status >= 500 || response.status == 429 {
                    self.breaker.record_failure(&self.name);
                } else {
                    self.breaker.record_success(&self.name);
                }
                outcome_label_for_status(response.status)
            }
            Err((error, _)) => {
                if breaker_counts_failure(error) {
                    self.breaker.record_failure(&self.name);
                } else {
                    self.breaker.record_success(&self.name);
                }
                outcome_label_for_error(error)
            }
        };
        if let Some(meter) = &self.meter {
            let tags = [("client", client_name.as_str())];
            meter
                .counter(
                    "webx_client_calls_total",
                    &[("client", client_name.as_str()), ("outcome", outcome_label)],
                )
                .inc();
            meter
                .histogram("webx_client_duration_seconds", &tags)
                .record(started.elapsed().as_secs_f64());
            meter
                .histogram("webx_client_attempts_per_call", &tags)
                .record(f64::from(attempts));
            meter
                .gauge("webx_client_retry_budget_remaining", &tags)
                .set(self.retry_budget.remaining());
            meter.gauge("webx_client_breaker_state", &tags).set(
                match self.breaker.state(&self.name) {
                    CircuitState::Closed => 0.0,
                    CircuitState::HalfOpen => 1.0,
                    CircuitState::Open => 2.0,
                },
            );
        }

        match outcome {
            Ok((response, _)) => Ok(response),
            Err((error, _)) => Err(error),
        }
    }

    async fn run_attempts(
        &self,
        request: OutboundRequest,
    ) -> Result<(OutboundResponse, u32), (CallError, u32)> {
        let span = tracing::debug_span!(
            target: "webx.outbound",
            "webx.outbound",
            client = %self.name,
            attempt = tracing::field::Empty,
            outcome = tracing::field::Empty,
            retry_reason = tracing::field::Empty,
        );
        let result = self
            .run_attempts_inner(request)
            .instrument(span.clone())
            .await;

        let attempts = match &result {
            Ok((_, attempts)) => *attempts,
            Err((_, attempts)) => *attempts,
        };
        let outcome = match &result {
            Ok((response, _)) => outcome_label_for_status(response.status),
            Err((error, _)) => outcome_label_for_error(error),
        };
        span.record("attempt", attempts);
        span.record("outcome", outcome);
        if let Err((error, _)) = &result {
            span.record("retry_reason", error.reason());
        }
        result
    }

    async fn run_attempts_inner(
        &self,
        request: OutboundRequest,
    ) -> Result<(OutboundResponse, u32), (CallError, u32)> {
        // Budget gate: an expired budget fails before touching concurrency or
        // the wire.
        if let Some(budget) = request.request_budget() {
            if budget.remaining().is_some_and(|left| left.is_zero()) {
                return Err((CallError::BudgetExhausted, 0));
            }
        }

        // Bulkhead: immediate failure when full (queue_timeout = 0).
        let _permit = match self.bulkhead.try_acquire(&self.name) {
            Some(permit) => permit,
            None => return Err((CallError::Overloaded { retry_after_ms: 0 }, 0)),
        };

        // Breaker: open circuits fail fast without a concurrency slot.
        if !self.breaker.allow(&self.name) {
            let retry_after_ms = self
                .breaker
                .retry_after(&self.name)
                .map(|left| left.as_millis().min(u128::from(u64::MAX)) as u64)
                .unwrap_or(0);
            return Err((CallError::Overloaded { retry_after_ms }, 0));
        }

        let idempotent = request.idempotency_class().allows_retry();
        let replayable = !request.is_streaming_body();
        let retry_on = self.policy.retry.retry_on();

        // The template keeps a replayable copy for buffered bodies; streaming
        // bodies are single-use and move out on the first attempt.
        let mut template = Some(request);
        let mut attempt: u32 = 1;
        loop {
            let template_ref = template.as_ref().expect("template present for attempt");
            let attempt_request = match template_ref.clone_with_body() {
                Some(cloned) => cloned,
                None => template.take().expect("streaming request present"),
            };
            let mut attempt_request = attempt_request.header(X_WEBX_ATTEMPT, attempt.to_string());
            if let Some(remaining) = attempt_request.request_budget().and_then(|b| b.remaining()) {
                if remaining.is_zero() {
                    self.breaker.release_probe(&self.name);
                    return Err((CallError::BudgetExhausted, attempt));
                }
                let millis = remaining.as_millis().min(u128::from(u64::MAX)) as u64;
                attempt_request = attempt_request.header(X_WEBX_DEADLINE_MS, millis.to_string());
            }

            let result = self.inner.execute(attempt_request).await;
            let (is_retryable, retry_hint, result) = match result {
                Ok(response) => {
                    let class_retryable = response_retryable(response.status, retry_on);
                    // Peek the non-2xx body for an explicit problem+json
                    // `retryable` flag; an explicit `false` suppresses retry
                    // even when the status class would allow it. Responses
                    // without the field keep the existing status-class decision.
                    let (explicit, buffered) = if response.is_success() {
                        (None, response)
                    } else {
                        peek_problem_retryable(response).await
                    };
                    let retryable = match explicit {
                        Some(false) => false,
                        _ => class_retryable,
                    };
                    (retryable, retry_after_hint(&buffered), Ok(buffered))
                }
                Err(error) => {
                    let mapped = CallError::from_http_error_ref(&error);
                    let retryable = match &mapped {
                        CallError::Transport { kind, .. } => match kind {
                            TransportErrorKind::Connect => retry_on.contains(RetryClass::CONNECT),
                            TransportErrorKind::Timeout => retry_on.contains(RetryClass::TIMEOUT),
                            _ => false,
                        },
                        _ => false,
                    };
                    (retryable, None, Err(error))
                }
            };

            let can_retry = is_retryable
                && idempotent
                && replayable
                && template.is_some()
                && self.policy.retry.can_retry(attempt as usize);

            if can_retry && self.retry_budget.try_take() {
                // The upstream hint never overrides our own backoff cap: a
                // malicious or misconfigured `Retry-After` cannot pin the task
                // on an unbounded sleep. The remaining budget is checked below.
                let hint = retry_hint.map(|hint| hint.min(self.policy.retry.max_delay()));
                let delay = self.policy.retry.delay(attempt as usize, hint);
                if let Some(budget) = request_budget_of(&template) {
                    if let Some(remaining) = budget.remaining() {
                        if remaining <= delay {
                            self.breaker.release_probe(&self.name);
                            return Err((CallError::BudgetExhausted, attempt));
                        }
                    }
                }
                if !delay.is_zero() {
                    let sleep = tokio::time::sleep(delay);
                    match request_budget_of(&template).and_then(|budget| budget.remaining()) {
                        Some(remaining) => {
                            if tokio::time::timeout(remaining, sleep).await.is_err() {
                                self.breaker.release_probe(&self.name);
                                return Err((CallError::BudgetExhausted, attempt));
                            }
                        }
                        None => sleep.await,
                    }
                }
                attempt += 1;
                continue;
            }

            return match result {
                Ok(response) => {
                    if attempt == 1 && response.status < 500 && response.status != 429 {
                        self.retry_budget.replenish();
                    }
                    Ok((response, attempt))
                }
                Err(error) => Err((CallError::from_http_error(error), attempt)),
            };
        }
    }
}

fn request_budget_of(request: &Option<OutboundRequest>) -> Option<RequestBudget> {
    request.as_ref().and_then(OutboundRequest::request_budget)
}

impl CallError {
    fn from_http_error_ref(error: &HttpClientError) -> Self {
        match error {
            HttpClientError::Timeout(_) => Self::Transport {
                kind: TransportErrorKind::Timeout,
                message: error.to_string(),
            },
            HttpClientError::Connect(message) => Self::Transport {
                kind: TransportErrorKind::Connect,
                message: message.clone(),
            },
            _ => Self::Transport {
                kind: TransportErrorKind::Protocol,
                message: error.to_string(),
            },
        }
    }
}

fn response_retryable(status: u16, retry_on: RetryClass) -> bool {
    match status {
        408 => retry_on.contains(RetryClass::STATUS_408),
        425 => retry_on.contains(RetryClass::STATUS_425),
        429 => retry_on.contains(RetryClass::STATUS_429),
        502 => retry_on.contains(RetryClass::STATUS_502),
        503 => retry_on.contains(RetryClass::STATUS_503),
        504 => retry_on.contains(RetryClass::STATUS_504),
        _ => false,
    }
}

fn retry_after_hint(response: &OutboundResponse) -> Option<Duration> {
    let value = response.headers.get("retry-after")?.to_str().ok()?.trim();
    parse_retry_after(value)
}

/// Read a non-2xx body to detect an explicit problem+json `retryable` flag,
/// buffering the bytes back into the response so the caller still receives the
/// body. Returns the explicit flag when the problem carried one (`None`
/// otherwise, leaving the status-class decision untouched).
async fn peek_problem_retryable(response: OutboundResponse) -> (Option<bool>, OutboundResponse) {
    let body = response.body.collect(64 * 1024).await.unwrap_or_default();
    // Read the extension member straight from the raw JSON: `ProblemDetails`
    // requires `title`/`status`, but an upstream problem body may only carry
    // the `retryable` flag. A missing or non-boolean field leaves `None`, so
    // the status-class decision is untouched.
    let explicit = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|value| value.get("retryable").and_then(|flag| flag.as_bool()));
    let buffered = OutboundResponse {
        status: response.status,
        version: response.version,
        headers: response.headers,
        body: ResponseStream::from_bytes(body),
    };
    (explicit, buffered)
}

fn breaker_counts_failure(error: &CallError) -> bool {
    match error {
        CallError::Status { status, .. } => *status >= 500 || *status == 429,
        CallError::Transport { .. } | CallError::Decode(_) => true,
        CallError::Overloaded { .. } | CallError::BudgetExhausted | CallError::Cancelled => false,
    }
}

fn outcome_label_for_status(status: u16) -> &'static str {
    match status {
        200..=299 => "ok",
        429 => "rate_limited",
        500..=599 => "retryable_5xx",
        400..=499 => "business_4xx",
        _ => "transport",
    }
}

fn outcome_label_for_error(error: &CallError) -> &'static str {
    match error {
        CallError::Status { status, .. } => outcome_label_for_status(*status),
        CallError::Transport { kind, .. } => match kind {
            TransportErrorKind::Timeout => "timeout",
            _ => "transport",
        },
        CallError::Overloaded { .. } => "overloaded",
        CallError::BudgetExhausted => "budget",
        CallError::Cancelled => "cancelled",
        CallError::Decode(_) => "transport",
    }
}

async fn map_status_response(response: OutboundResponse) -> CallError {
    let status = response.status;
    let header_trace = response
        .headers
        .get("x-trace-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let body = response.body.collect(64 * 1024).await.unwrap_or_default();
    let problem = serde_json::from_slice::<webx_core::problem::ProblemDetails>(&body).ok();
    let raw = serde_json::from_slice::<serde_json::Value>(&body).ok();
    let code = problem
        .as_ref()
        .and_then(|problem| problem.code().map(str::to_string))
        .unwrap_or_else(|| default_code_for_status(status).to_string());
    // Read the flag from the raw JSON so a minimal problem body (no
    // `title`/`status` members) still reports its explicit decision.
    let retryable = raw
        .as_ref()
        .and_then(|value| value.get("retryable").and_then(|flag| flag.as_bool()))
        .unwrap_or_else(|| status_is_retryable(status));
    let trace_id = problem
        .as_ref()
        .and_then(|problem| {
            problem
                .extensions
                .as_ref()?
                .get("traceId")?
                .as_str()
                .map(str::to_string)
        })
        .or(header_trace);
    CallError::Status {
        status,
        code,
        retryable,
        trace_id,
    }
}

#[async_trait]
impl IHttpClient for PolicyHttpClient {
    fn name(&self) -> &str {
        &self.name
    }

    async fn execute(&self, request: OutboundRequest) -> Result<OutboundResponse, HttpClientError> {
        // Preserve the `IHttpClient` convention: non-2xx is a normal
        // `OutboundResponse`, not an error.
        self.execute_inner(request)
            .await
            .map_err(|error| error.to_http_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_budget_replenishes_and_drains() {
        let budget = RetryBudget::new(10.0);
        assert!(budget.try_take(), "one-token burst starts full");
        assert!(!budget.try_take(), "sustained retries need normal calls");
        for _ in 0..10 {
            budget.replenish();
        }
        assert!(budget.try_take(), "10 normal calls fund one retry");
    }

    #[test]
    fn zero_percent_budget_never_allows_a_retry() {
        let budget = RetryBudget::new(0.0);
        assert!(!budget.try_take());
        budget.replenish();
        assert!(!budget.try_take());
    }

    #[test]
    fn retry_class_default_set() {
        assert!(response_retryable(429, RetryClass::DEFAULT));
        assert!(response_retryable(503, RetryClass::DEFAULT));
        assert!(!response_retryable(400, RetryClass::DEFAULT));
        assert!(!response_retryable(500, RetryClass::DEFAULT));
        assert!(!response_retryable(408, RetryClass::DEFAULT));
    }
}
