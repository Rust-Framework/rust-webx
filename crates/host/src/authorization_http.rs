//! External PDP authorization client over HTTP (F4 + W-05 productionization).
//!
//! [`HttpAuthorizationClient`] implements [`IAuthorizationClient`] by
//! `POST`ing JSON checks to a policy decision point (PDP) through the framework
//! [`IHttpClient`].
//!
//! Fail-closed invariants are unchanged: non-2xx, transport errors, timeouts,
//! oversized bodies and malformed JSON are [`Error::unavailable`] (`503`,
//! retryable). There is no degraded path that returns `Allow` without a
//! positive answer from the PDP.
//!
//! Production additions (all additive, default off unless noted):
//!
//! * **Decision profiles** — the strict `{"decision":"allow"|"deny"}` wire is
//!   the default; [`DecisionProfile::AllowedReason`] additionally maps
//!   `{"allowed": bool, "reason": string}`. Unknown shapes/type errors fail
//!   closed; the error never carries a URL or response body.
//! * **Secret bearer** — the PDP credential can be resolved from an
//!   [`ISecretStore`] instead of a static token; the value never enters `Debug`
//!   or logs.
//! * **Bounded, tenant-partitioned cache** — optional TTL, **`Allow` only**;
//!   per-tenant entry quota on top of the global bound; the key includes the
//!   tenant and every `AccessCheck` field. `ttl_ms` from the response clamps the
//!   cached TTL; `Deny` is never cached.
//! * **Singleflight** — concurrent identical checks coalesce into one PDP round
//!   trip; waiters share the outcome. Failures are not cached and do not hang
//!   the caller; different checks do not merge.
//! * **Breaker + budget + fail policy** — a configured [`CircuitBreaker`] opens
//!   fast (no wait) after the threshold; the whole exchange stays under the
//!   configured deadline. [`FailPolicy::AllowStaleCache`] may reuse a fresh-or-
//!   stale positive cached `Allow` only within the stale window; a `Deny` is
//!   never served from cache.
//! * **Outbound retry (default off)** — an optional core `RetryPolicy` bounds
//!   retries of the idempotent read check; `None` issues a single attempt. Only
//!   connect/timeout and the retryable status classes are retried under the
//!   attempt cap, backoff and amplification budget; `401`/`403`, a `Deny`, an
//!   open breaker, an unresolvable credential, a malformed answer and an
//!   oversized body are never retried.
//! * **Bounded metrics** — `pdp_checks_total{outcome}`, `pdp_cache_hits`,
//!   `pdp_cache_misses`, `pdp_cache_stale_allows`, `pdp_breaker_state`. Labels
//!   are fixed enumerations only; no tenant/subject/high-cardinality value.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;
use webx_client::{HttpClientError, IHttpClient, OutboundRequest};
use webx_core::authorization::{AccessCheck, AccessDecision, IAuthorizationClient};
use webx_core::error::{Error, Result};
use webx_core::metrics::IMeter;
use webx_core::resilience::{
    parse_retry_after, CircuitBreaker, CircuitBreakerPolicy, CircuitState, RetryClass, RetryPolicy,
};
use webx_core::secret_rotation::ISecretSnapshot;
use webx_core::secrets::{ISecretStore, SecretValue};
use webx_core::time::IClock;

use crate::server::HostBuilder;

/// Default deadline for one PDP request.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(2);
/// A PDP check sits on the request path; it must never hang longer than this.
const MAX_TIMEOUT: Duration = Duration::from_secs(10);
/// Below this a cold TLS handshake cannot complete, so every check would fail.
const MIN_TIMEOUT: Duration = Duration::from_millis(100);

/// Default maximum number of checks in one batch request.
const DEFAULT_MAX_BATCH: usize = 50;
/// Upper bound for one batch request (policy endpoints cap payloads too).
const MAX_MAX_BATCH: usize = 500;

/// Default upper bound of cached decisions.
const DEFAULT_MAX_CACHE_ENTRIES: usize = 1024;
/// Upper bound of cached decisions (process memory, not a shared cache).
const MAX_MAX_CACHE_ENTRIES: usize = 65_536;

/// Default per-tenant cached decision quota.
const DEFAULT_PER_TENANT_ENTRIES: usize = 256;
/// Upper bound of a per-tenant quota.
const MAX_PER_TENANT_ENTRIES: usize = 65_536;

/// Lower bound of a cache TTL: below this the cache is useless churn.
const MIN_CACHE_TTL: Duration = Duration::from_secs(1);
/// Upper bound of a cache TTL: a permission revocation must be visible in
/// bounded time even when nothing calls [`HttpAuthorizationClient::invalidate`].
const MAX_CACHE_TTL: Duration = Duration::from_secs(300);

/// Default stale-cache window for [`FailPolicy::AllowStaleCache`].
const DEFAULT_STALE_WINDOW: Duration = Duration::from_secs(30);
/// Upper bound of the stale window.
const MAX_STALE_WINDOW: Duration = Duration::from_secs(300);

/// A decision document is tiny; anything larger is a malformed/hostile answer.
const MAX_BODY_BYTES: usize = 256 * 1024;

/// Separator byte (unit separator) in canonical cache keys.
const KEY_SEPARATOR: char = '\u{1f}';

/// Outcome label for `pdp_checks_total`.
mod outcome {
    pub const ALLOW: &str = "allow";
    pub const DENY: &str = "deny";
    pub const ERROR: &str = "error";
    pub const STALE_ALLOW: &str = "stale_allow";
}

/// PDP decision document profile (W-05).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionProfile {
    /// Strict `{"decision": "allow"|"deny"}` (the existing wire, default).
    StrictDecision,
    /// Map `{"allowed": bool, "reason": string}` to an [`AccessDecision`].
    AllowedReason,
}

/// What the client does when the PDP fails (W-05).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailPolicy {
    /// Fail closed (default): a PDP outage is a `503`, never an `Allow`.
    FailClosed,
    /// Reuse a positive cached `Allow` that is still inside the stale window;
    /// otherwise fail closed. A `Deny` is never served from cache.
    AllowStaleCache,
}

/// A bearer credential resolved from a secret store (W-05).
#[derive(Clone)]
pub struct SecretBearerSource {
    /// Secret name looked up through [`Self::provider`].
    pub name: String,
    /// Secret provider; the resolved value is redacted everywhere it can leak.
    pub provider: Arc<dyn ISecretStore>,
}

// The provider is a plain configuration handle owned by the host; it never
// holds unwind-captured state. Implementing the auto traits here keeps the
// enclosing `AuthorizationHttpConfig` unwind-safe for existing callers (2.x
// source compatibility).
impl std::panic::UnwindSafe for SecretBearerSource {}
impl std::panic::RefUnwindSafe for SecretBearerSource {}

impl fmt::Debug for SecretBearerSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SecretBearerSource")
            .field("name", &self.name)
            .field("provider", &"<secret-store>")
            .finish()
    }
}

/// A PDP bearer resolved from a hot rotating secret snapshot (W-13).
///
/// The snapshot is read per request; a rotated credential is picked up by the
/// next decision check. A reload that failed to produce a new value keeps the
/// previous generation through the snapshot itself.
#[derive(Clone)]
pub struct RotatingBearerSource {
    snapshot: Arc<dyn ISecretSnapshot<SecretValue>>,
}

impl RotatingBearerSource {
    /// Bind the source to a rotating secret snapshot.
    pub fn new(snapshot: Arc<dyn ISecretSnapshot<SecretValue>>) -> Self {
        Self { snapshot }
    }

    /// The live bearer value.
    pub fn current(&self) -> Arc<SecretValue> {
        self.snapshot.current()
    }
}

impl fmt::Debug for RotatingBearerSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RotatingBearerSource")
            .field("version", &self.snapshot.version())
            .finish()
    }
}

/// Settings for one HTTP PDP.
///
/// [`AuthorizationHttpConfig::new`] fills every value with the documented
/// default; the `with_*` builders change one knob at a time. Values are clamped
/// to their bounds when the client is built (see
/// [`HttpAuthorizationClient::new`]), not when they are set.
#[derive(Clone)]
pub struct AuthorizationHttpConfig {
    /// Absolute decision endpoint. Must be `https://` unless
    /// [`allow_private_networks`](Self::allow_private_networks) is enabled.
    pub endpoint: String,
    /// End-to-end deadline for one decision exchange (headers, body and parse),
    /// clamped to `100ms..=10s`.
    pub timeout: Duration,
    /// Maximum checks in one batch request, clamped to `1..=500`. A larger
    /// [`IAuthorizationClient::check_batch`] is a configuration error.
    pub max_batch: usize,
    /// Optional static PDP bearer credential. Never rendered by `Debug`.
    pub bearer_token: Option<String>,
    /// Optional secret-store bearer source (additive; overrides the static
    /// token when present).
    pub secret_bearer: Option<SecretBearerSource>,
    /// Decision cache lifetime. `None` (default) disables caching; `Some` is
    /// clamped to `1s..=300s`, and only `Allow` decisions are cached.
    pub cache_ttl: Option<Duration>,
    /// Upper bound of cached decisions, clamped to `1..=65536`.
    pub max_cache_entries: usize,
    /// Per-tenant cached decision quota, clamped to `1..=65536`.
    pub per_tenant_cache_entries: usize,
    /// Allow a plaintext/private endpoint (tests, intranet PDP).
    pub allow_private_networks: bool,
    /// Decision document profile (default strict).
    pub decision_profile: DecisionProfile,
    /// Failure policy (default fail-closed).
    pub fail_policy: FailPolicy,
    /// Stale-cache window for [`FailPolicy::AllowStaleCache`].
    pub stale_window: Duration,
    /// Optional circuit-breaker policy; `None` (default) leaves the breaker
    /// disabled, preserving the previous behavior.
    pub breaker: Option<CircuitBreakerPolicy>,
}

impl Default for AuthorizationHttpConfig {
    fn default() -> Self {
        Self {
            endpoint: String::new(),
            timeout: DEFAULT_TIMEOUT,
            max_batch: DEFAULT_MAX_BATCH,
            bearer_token: None,
            secret_bearer: None,
            cache_ttl: None,
            max_cache_entries: DEFAULT_MAX_CACHE_ENTRIES,
            per_tenant_cache_entries: DEFAULT_PER_TENANT_ENTRIES,
            allow_private_networks: false,
            decision_profile: DecisionProfile::StrictDecision,
            fail_policy: FailPolicy::FailClosed,
            stale_window: DEFAULT_STALE_WINDOW,
            breaker: None,
        }
    }
}

impl fmt::Debug for AuthorizationHttpConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuthorizationHttpConfig")
            .field("endpoint", &self.endpoint)
            .field("timeout", &self.timeout)
            .field("max_batch", &self.max_batch)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "<redacted>"),
            )
            .field("secret_bearer", &self.secret_bearer)
            .field("cache_ttl", &self.cache_ttl)
            .field("max_cache_entries", &self.max_cache_entries)
            .field("per_tenant_cache_entries", &self.per_tenant_cache_entries)
            .field("allow_private_networks", &self.allow_private_networks)
            .field("decision_profile", &self.decision_profile)
            .field("fail_policy", &self.fail_policy)
            .field("stale_window", &self.stale_window)
            .field("breaker", &self.breaker.as_ref().map(|_| "<policy>"))
            .finish()
    }
}

impl AuthorizationHttpConfig {
    /// Configuration for `endpoint` with framework defaults.
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            ..Self::default()
        }
    }

    /// Set the per-request deadline (clamped to `100ms..=10s`).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Set the maximum batch size (clamped to `1..=500`).
    pub fn with_max_batch(mut self, max_batch: usize) -> Self {
        self.max_batch = max_batch;
        self
    }

    /// Send `Authorization: Bearer <token>` with every decision request.
    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }

    /// Resolve the PDP bearer credential from a secret store (additive).
    ///
    /// The resolved value is never logged or rendered by `Debug`.
    pub fn with_secret_bearer(
        mut self,
        name: impl Into<String>,
        provider: Arc<dyn ISecretStore>,
    ) -> Self {
        self.secret_bearer = Some(SecretBearerSource {
            name: name.into(),
            provider,
        });
        self
    }

    /// Cache `Allow` decisions for `ttl` (clamped to `1s..=300s`).
    pub fn with_cache_ttl(mut self, ttl: Duration) -> Self {
        self.cache_ttl = Some(ttl);
        self
    }

    /// Disable the decision cache (the default).
    pub fn without_cache(mut self) -> Self {
        self.cache_ttl = None;
        self
    }

    /// Set the cache entry bound (clamped to `1..=65536`).
    pub fn with_max_cache_entries(mut self, entries: usize) -> Self {
        self.max_cache_entries = entries;
        self
    }

    /// Set the per-tenant cached decision quota (clamped to `1..=65536`).
    pub fn with_per_tenant_cache_entries(mut self, entries: usize) -> Self {
        self.per_tenant_cache_entries = entries;
        self
    }

    /// Allow a plaintext endpoint (tests, intranet PDP).
    pub fn allow_private_networks(mut self, allow: bool) -> Self {
        self.allow_private_networks = allow;
        self
    }

    /// Select the decision document profile (default strict).
    pub fn with_decision_profile(mut self, profile: DecisionProfile) -> Self {
        self.decision_profile = profile;
        self
    }

    /// Select the failure policy (default fail-closed).
    pub fn with_fail_policy(mut self, policy: FailPolicy) -> Self {
        self.fail_policy = policy;
        self
    }

    /// Set the stale-cache window for [`FailPolicy::AllowStaleCache`].
    pub fn with_stale_window(mut self, window: Duration) -> Self {
        self.stale_window = window;
        self
    }

    /// Attach a circuit-breaker policy; `None` disables the breaker.
    pub fn with_breaker_policy(mut self, policy: Option<CircuitBreakerPolicy>) -> Self {
        self.breaker = policy;
        self
    }
}

/// Shared in-flight singleflight state for one cache key.
/// A cloneable snapshot of a PDP failure, shared across singleflight waiters.
///
/// [`Error`] is not `Clone`; the snapshot carries only the client-visible
/// detail and rebuilds an unavailable (`503`, retryable) error on return.
#[derive(Debug, Clone)]
struct SharedError {
    detail: String,
}

impl SharedError {
    fn from_error(error: &Error) -> Self {
        Self {
            detail: error
                .public_detail()
                .unwrap_or("the authorization PDP is unavailable")
                .to_string(),
        }
    }

    fn rebuild(&self) -> Error {
        Error::unavailable(self.detail.clone())
    }
}

type SharedFlightResult = std::result::Result<ExchangeOutcome, SharedError>;

struct FlightState {
    /// Whether a leader is running this flight.
    leader: Mutex<bool>,
    /// Shared outcome once the leader finished.
    result: Arc<Mutex<Option<Arc<SharedFlightResult>>>>,
    /// Waiters block on this until the leader records the result.
    notify: Arc<tokio::sync::Notify>,
}

/// The outcome of one PDP exchange, plus any `ttl_ms` the PDP advertised.
#[derive(Clone)]
struct ExchangeOutcome {
    decision: AccessDecision,
    /// Advertised cache TTL in seconds (`None` when absent/illegal).
    pdp_ttl_secs: Option<u64>,
}

/// Retained classification of one failed attempt, used for the retry decision.
///
/// The classification is kept before the collapse into a framework `Error` so
/// that `401`/`403`, blocked destinations and malformed answers are never
/// retried, and only the policy-selected transient classes may be retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttemptWire {
    /// Bearer credential could not be resolved.
    Secret,
    /// Request body could not be encoded (configuration defect).
    Encode,
    /// Connection establishment / TLS handshake failed.
    Connect,
    /// A connect/header/body deadline elapsed.
    Timeout,
    /// Non-2xx answer; the status is retained for the class mapping.
    Status(u16),
    /// Malformed answer, oversized body, blocked destination or protocol error.
    Protocol,
}

impl AttemptWire {
    /// Rebuild the framework error for the caller; details are redacted.
    fn into_framework(self) -> Error {
        match self {
            Self::Secret => {
                Error::unavailable("the authorization PDP bearer credential could not be resolved")
            }
            Self::Encode => Error::internal("cannot encode an authorization check"),
            Self::Connect => Error::unavailable("the authorization PDP is unreachable"),
            Self::Timeout => Error::unavailable("the authorization PDP request timed out"),
            Self::Status(status) => status_error(status),
            Self::Protocol => malformed("the response body is not JSON"),
        }
    }
}

/// One failed attempt: the framework error, its retained wire class and any
/// upstream `Retry-After` hint captured with a retryable status.
struct AttemptFailure {
    error: Error,
    wire: AttemptWire,
    retry_after: Option<Duration>,
}

/// Map a transport error onto the retained wire classification.
fn transport_wire(error: HttpClientError) -> AttemptWire {
    match error {
        HttpClientError::Timeout(_) => AttemptWire::Timeout,
        HttpClientError::Connect(_) => AttemptWire::Connect,
        HttpClientError::BodyTooLarge { .. } => AttemptWire::Protocol,
        HttpClientError::BlockedAddress(_) => AttemptWire::Protocol,
        _ => AttemptWire::Protocol,
    }
}

/// Small token bucket bounding retry amplification (mirrors the outbound
/// call-policy budget). One successful exchange funds the configured refill.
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
}

/// An external PDP client: JSON over HTTP, fail-closed, optional decision cache.
///
/// Build it with [`HttpAuthorizationClient::new`] and register it with
/// [`HostBuilder::use_authorization_client`]; business code injects
/// `Arc<dyn IAuthorizationClient>`.
pub struct HttpAuthorizationClient {
    config: AuthorizationHttpConfig,
    http: Arc<dyn IHttpClient>,
    clock: Arc<dyn IClock>,
    cache: Mutex<DecisionCache>,
    flights: Mutex<HashMap<String, Arc<FlightState>>>,
    breaker: Option<CircuitBreaker<&'static str>>,
    meter: Option<Arc<dyn IMeter>>,
    /// Retry-amplification budget; `None` when retries are disabled.
    retry_budget: Option<RetryBudget>,
    /// Optional bounded retry policy for the idempotent read check. Kept on
    /// the client rather than `AuthorizationHttpConfig` so that adding retry
    /// support does not make the public config struct unconstructible for
    /// existing callers (2.x source compatibility).
    retry: Option<RetryPolicy>,
    /// Additive rotating bearer snapshot; wins over the static/store source.
    rotating_bearer: Option<Arc<RotatingBearerSource>>,
}

impl fmt::Debug for HttpAuthorizationClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Response bodies and decision payloads are never rendered: they can
        // carry internal subject and resource data.
        formatter
            .debug_struct("HttpAuthorizationClient")
            .field("config", &self.config)
            .finish()
    }
}

impl HttpAuthorizationClient {
    /// Build a client over the framework HTTP client.
    ///
    /// The endpoint is validated and every tunable is clamped here, so a
    /// misconfigured service fails at start-up instead of on its first check.
    ///
    /// Errors are [`Error::di`] (`500`): they are configuration defects, not a
    /// PDP outage.
    ///
    /// `config.allow_private_networks` gates this client's own `https://` check
    /// only; the injected `IHttpClient` keeps its own SSRF policy.
    pub fn new(
        config: AuthorizationHttpConfig,
        http: Arc<dyn IHttpClient>,
        clock: Arc<dyn IClock>,
    ) -> Result<Self> {
        let config = normalize_config(config)?;
        let cache = DecisionCache::new(
            config.cache_ttl.map(|ttl| ttl.as_secs()),
            config.max_cache_entries,
            config.per_tenant_cache_entries,
            config.stale_window.as_secs(),
        );
        let breaker = config
            .breaker
            .as_ref()
            .map(|policy| CircuitBreaker::from_policy(*policy));
        Ok(Self {
            config,
            http,
            clock,
            cache: Mutex::new(cache),
            flights: Mutex::new(HashMap::new()),
            breaker,
            meter: None,
            retry_budget: None,
            retry: None,
            rotating_bearer: None,
        })
    }

    /// Attach an optional bounded retry policy for the read check.
    ///
    /// `None` (default) keeps a single attempt. When set, only the retryable
    /// failure classes in the policy are retried under the attempt cap, backoff
    /// and retry-amplification budget; `401`/`403`, a `Deny`, an open breaker,
    /// an unresolvable credential, a malformed answer and an oversized body are
    /// never retried.
    pub fn with_retry_policy(mut self, policy: Option<RetryPolicy>) -> Self {
        self.retry_budget = policy
            .as_ref()
            .map(|policy| RetryBudget::new(policy.retry_budget_percent()));
        self.retry = policy;
        self
    }

    /// Additive constructor: same fail-closed PDP client, but the bearer
    /// credential is read from a rotating snapshot on every check.
    pub fn new_with_rotating_bearer(
        config: AuthorizationHttpConfig,
        http: Arc<dyn IHttpClient>,
        clock: Arc<dyn IClock>,
        bearer: RotatingBearerSource,
    ) -> Result<Self> {
        let mut client = Self::new(config, http, clock)?;
        client.rotating_bearer = Some(Arc::new(bearer));
        Ok(client)
    }

    /// Attach a metrics meter (additive; counters/gauge are bounded labels).
    pub fn with_meter(mut self, meter: Arc<dyn IMeter>) -> Self {
        self.meter = Some(meter);
        self
    }

    /// The effective configuration (after validation and clamping).
    pub fn config(&self) -> &AuthorizationHttpConfig {
        &self.config
    }

    /// Drop every cached decision.
    ///
    /// Call this after a role or permission change for a subject that must not
    /// wait for its TTL; `invalidate` is global because the cache is per client.
    pub fn invalidate(&self) {
        self.cache_guard().clear();
    }

    fn cache_guard(&self) -> std::sync::MutexGuard<'_, DecisionCache> {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // ---------------------------------------------------------------- metrics

    fn record_check(&self, outcome: &str) {
        if let Some(meter) = &self.meter {
            meter
                .counter("pdp_checks_total", &[("outcome", outcome)])
                .inc();
        }
    }

    fn record_cache_hit(&self) {
        if let Some(meter) = &self.meter {
            meter.counter("pdp_cache_hits", &[]).inc();
        }
    }

    fn record_cache_miss(&self) {
        if let Some(meter) = &self.meter {
            meter.counter("pdp_cache_misses", &[]).inc();
        }
    }

    fn record_stale_allow(&self) {
        if let Some(meter) = &self.meter {
            meter.counter("pdp_cache_stale_allows", &[]).inc();
            meter
                .counter("pdp_checks_total", &[("outcome", outcome::STALE_ALLOW)])
                .inc();
        }
    }

    fn record_breaker_state(&self) {
        let Some(meter) = &self.meter else {
            return;
        };
        let Some(breaker) = &self.breaker else {
            return;
        };
        let value = match breaker.state(&"pdp") {
            CircuitState::Closed => 0.0,
            CircuitState::HalfOpen => 2.0,
            CircuitState::Open => 1.0,
        };
        meter.gauge("pdp_breaker_state", &[]).set(value);
    }

    // ------------------------------------------------------------------ cache

    /// Resolve the bearer credential for one request.
    ///
    /// The secret source wins when present; otherwise the static token. A
    /// missing/unavailable secret fails closed (`503`). The value never enters a
    /// log or `Debug`.
    async fn resolve_bearer(&self) -> Result<Option<String>> {
        if let Some(rotating) = &self.rotating_bearer {
            return Ok(Some(rotating.current().expose().to_string()));
        }
        match &self.config.secret_bearer {
            Some(secret) => secret
                .provider
                .get(&secret.name)
                .await
                .map(|value| Some(value.expose().to_string()))
                .map_err(|_| {
                    Error::unavailable(
                        "the authorization PDP bearer credential could not be resolved",
                    )
                }),
            None => Ok(self.config.bearer_token.clone()),
        }
    }

    /// Send one JSON body to the PDP and return the raw `(status, body,
    /// retry-after)`.
    ///
    /// `retry_after` is the upstream `Retry-After` hint captured on a
    /// non-2xx answer; it is honored only when the status class is retryable.
    async fn post(
        &self,
        body: &[u8],
        bearer: Option<&str>,
    ) -> std::result::Result<(u16, Vec<u8>, Option<Duration>), (AttemptWire, Option<Duration>)>
    {
        let timeout = self.config.timeout;
        let mut request = OutboundRequest::post(self.config.endpoint.as_str())
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .body(body.to_vec())
            .timeout(timeout);
        if let Some(token) = bearer {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = match self.http.execute(request).await {
            Ok(response) => response,
            Err(error) => return Err((transport_wire(error), None)),
        };
        let status = response.status;
        // Read (and bound) the body before the status check: an oversized answer
        // is a malformed answer whether or not the status is a success.
        let body = match response.body.collect(MAX_BODY_BYTES).await {
            Ok(body) => body,
            Err(error) => return Err((transport_wire(error), None)),
        };
        let retry_after = response
            .headers
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| parse_retry_after(value.trim()));
        if !(200..300).contains(&status) {
            return Err((AttemptWire::Status(status), retry_after));
        }
        Ok((status, body.to_vec(), retry_after))
    }

    /// Run one PDP exchange under the configured end-to-end deadline.
    ///
    /// The timeout wraps the transport call **and** everything that follows it
    /// (body collection, size limit, JSON parse). A timeout is a retryable `503`
    /// and never carries the URL or the response body.
    async fn deadline<T>(&self, exchange: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::time::timeout(self.config.timeout, exchange)
            .await
            .map_err(|_| Error::unavailable("the authorization PDP request timed out"))?
    }

    /// Parse one decision response according to the configured profile.
    fn parse_response(&self, body: &[u8]) -> Result<ExchangeOutcome> {
        let value: Value =
            serde_json::from_slice(body).map_err(|_| malformed("the response body is not JSON"))?;
        let decision = match self.config.decision_profile {
            DecisionProfile::StrictDecision => decision_strict(&value),
            DecisionProfile::AllowedReason => decision_allowed_reason(&value),
        }?;
        let pdp_ttl_secs = parse_ttl_ms(&value);
        Ok(ExchangeOutcome {
            decision,
            pdp_ttl_secs,
        })
    }

    /// Whether a retained wire failure is retryable under the policy class.
    ///
    /// `401`/`403`, blocked destinations, oversized bodies, protocol errors and
    /// malformed answers are never retried; the breaker-open and secret-resolution
    /// failures are handled before classification.
    fn wire_retryable(wire: AttemptWire, retry_on: RetryClass) -> bool {
        match wire {
            AttemptWire::Connect => retry_on.contains(RetryClass::CONNECT),
            AttemptWire::Timeout => retry_on.contains(RetryClass::TIMEOUT),
            AttemptWire::Status(status) => match status {
                408 => retry_on.contains(RetryClass::STATUS_408),
                425 => retry_on.contains(RetryClass::STATUS_425),
                429 => retry_on.contains(RetryClass::STATUS_429),
                502 => retry_on.contains(RetryClass::STATUS_502),
                503 => retry_on.contains(RetryClass::STATUS_503),
                504 => retry_on.contains(RetryClass::STATUS_504),
                // 401/403 and every other 4xx/5xx are not retryable.
                _ => false,
            },
            AttemptWire::Secret | AttemptWire::Encode | AttemptWire::Protocol => false,
        }
    }

    /// One leader-run PDP attempt: credential resolution, post, parse.
    ///
    /// Returns the parsed outcome on success, otherwise the framework error and
    /// the retained failure class for the retry decision. The breaker is updated
    /// only on the final attempt of an exchange.
    async fn one_attempt(
        &self,
        check: &AccessCheck,
    ) -> std::result::Result<ExchangeOutcome, AttemptFailure> {
        let bearer = match self.resolve_bearer().await {
            Ok(bearer) => bearer,
            Err(error) => {
                return Err(AttemptFailure {
                    error,
                    wire: AttemptWire::Secret,
                    retry_after: None,
                });
            }
        };
        let body = match encode_single(check) {
            Ok(body) => body,
            Err(error) => {
                return Err(AttemptFailure {
                    error,
                    wire: AttemptWire::Encode,
                    retry_after: None,
                });
            }
        };

        let timed =
            tokio::time::timeout(self.config.timeout, self.post(&body, bearer.as_deref())).await;
        let (_status, body, _) = match timed {
            Err(_) => {
                return Err(AttemptFailure {
                    error: Error::unavailable("the authorization PDP request timed out"),
                    wire: AttemptWire::Timeout,
                    retry_after: None,
                })
            }
            Ok(Err((wire, retry_after))) => {
                return Err(AttemptFailure {
                    error: wire.into_framework(),
                    wire,
                    retry_after,
                })
            }
            Ok(Ok(ok)) => ok,
        };
        let outcome = match self.parse_response(&body) {
            Ok(outcome) => outcome,
            Err(error) => {
                return Err(AttemptFailure {
                    error,
                    wire: AttemptWire::Protocol,
                    retry_after: None,
                })
            }
        };
        Ok(outcome)
    }

    /// One leader-run PDP exchange: breaker check, bounded retry loop, parse,
    /// outcome recording.
    async fn exchange(&self, check: &AccessCheck) -> Result<ExchangeOutcome> {
        if let Some(breaker) = &self.breaker {
            if !breaker.allow(&"pdp") {
                self.record_breaker_state();
                return Err(Error::unavailable(
                    "the authorization PDP circuit breaker is open",
                ));
            }
        }

        let policy = self.retry;
        let mut attempt: usize = 1;
        loop {
            let outcome = self.one_attempt(check).await;
            match outcome {
                Ok(decision) => {
                    self.record_breaker_success();
                    return Ok(decision);
                }
                Err(failure) => {
                    let retry_on = self
                        .retry
                        .map(|policy| policy.retry_on())
                        .unwrap_or(RetryClass::NONE);
                    let retry = Self::wire_retryable(failure.wire, retry_on)
                        && policy
                            .map(|policy| policy.can_retry(attempt))
                            .unwrap_or(false)
                        && self
                            .retry_budget
                            .as_ref()
                            .map(|budget| budget.try_take())
                            .unwrap_or(false);

                    if !retry {
                        self.record_breaker_failure();
                        return Err(failure.error);
                    }

                    let delay = policy
                        .expect("retry policy present when retrying")
                        .delay(attempt, failure.retry_after);
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    attempt += 1;
                }
            }
        }
    }

    fn record_breaker_success(&self) {
        if let Some(breaker) = &self.breaker {
            breaker.record_success(&"pdp");
        }
        if let Some(budget) = &self.retry_budget {
            budget.replenish();
        }
        self.record_breaker_state();
    }

    fn record_breaker_failure(&self) {
        if let Some(breaker) = &self.breaker {
            breaker.record_failure(&"pdp");
        }
        self.record_breaker_state();
    }

    /// Singleflight check: concurrent identical checks share one leader's result.
    async fn check_singleflight(&self, check: &AccessCheck) -> Result<ExchangeOutcome> {
        let key = cache_key(check);
        let state = {
            let mut flights = self.flights.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(existing) = flights.get(&key) {
                Arc::clone(existing)
            } else {
                let state = Arc::new(FlightState {
                    leader: Mutex::new(false),
                    result: Arc::new(Mutex::new(None)),
                    notify: Arc::new(tokio::sync::Notify::new()),
                });
                flights.insert(key.clone(), Arc::clone(&state));
                state
            }
        };

        let is_leader = {
            let mut guard = state.leader.lock().unwrap_or_else(|p| p.into_inner());
            if *guard {
                false
            } else {
                *guard = true;
                true
            }
        };

        if !is_leader {
            // Wait for the leader to record the shared outcome. No lock guard
            // is held across the await, so the future stays `Send`.
            loop {
                state.notify.notified().await;
                let guard = state.result.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(shared) = guard.as_ref() {
                    return clone_exchange(shared);
                }
            }
        }

        let outcome = self.exchange(check).await;
        let shared: Arc<SharedFlightResult> =
            Arc::new(outcome.map_err(|error| SharedError::from_error(&error)));
        *state.result.lock().unwrap_or_else(|p| p.into_inner()) = Some(shared.clone());
        state.notify.notify_waiters();
        self.flights
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&key);

        match shared.as_ref() {
            Ok(outcome) => Ok(outcome.clone()),
            Err(shared) => Err(shared.rebuild()),
        }
    }

    /// Resolve the cached TTL for an Allow decision: min(PDP advertised TTL,
    /// configured cache TTL). An absent/illegal `ttl_ms` falls back to the
    /// configured TTL; the result is clamped to `1s..=300s`.
    fn cached_ttl_secs(&self, pdp_ttl_secs: Option<u64>) -> Option<u64> {
        let configured = self.config.cache_ttl?.as_secs();
        let effective = match pdp_ttl_secs {
            Some(pdp) => pdp.min(configured),
            None => configured,
        };
        Some(effective.clamp(MIN_CACHE_TTL.as_secs(), MAX_CACHE_TTL.as_secs()))
    }

    async fn request_batch(&self, checks: &[&AccessCheck]) -> Result<Vec<AccessDecision>> {
        let bearer = self.resolve_bearer().await?;
        let body = encode_batch(checks)?;
        self.deadline(async {
            let (_, body, _) = self
                .post(&body, bearer.as_deref())
                .await
                .map_err(|(wire, _)| wire.into_framework())?;
            parse_batch(&body, checks.len(), self.config.decision_profile)
        })
        .await
    }
}

#[async_trait]
impl IAuthorizationClient for HttpAuthorizationClient {
    async fn check(&self, check: &AccessCheck) -> Result<AccessDecision> {
        // Fresh cached Allow is served locally; misses go through singleflight.
        if self.config.cache_ttl.is_some() {
            let key = cache_key(check);
            let now = self.clock.now_unix();
            if self.cache_guard().take_allow(&key, now) {
                self.record_cache_hit();
                return Ok(AccessDecision::Allow);
            }
            self.record_cache_miss();
        }

        match self.check_singleflight(check).await {
            Ok(outcome) => {
                match outcome.decision {
                    AccessDecision::Allow => {
                        if let Some(ttl_secs) = self.cached_ttl_secs(outcome.pdp_ttl_secs) {
                            let key = cache_key(check);
                            let now = self.clock.now_unix();
                            self.cache_guard().insert_allow(
                                key,
                                check.tenant_id.clone(),
                                now,
                                ttl_secs,
                            );
                        }
                        self.record_check(outcome::ALLOW);
                    }
                    AccessDecision::Deny => {
                        // Deny is never cached: revocation must take effect.
                        self.record_check(outcome::DENY);
                    }
                }
                Ok(outcome.decision)
            }
            Err(error) => {
                self.record_check(outcome::ERROR);
                // Fail-closed by default; AllowStaleCache may reuse a positive
                // cached Allow still inside the stale window. A Deny is never
                // served from cache.
                if self.config.fail_policy == FailPolicy::AllowStaleCache {
                    let key = cache_key(check);
                    let now = self.clock.now_unix();
                    if self.cache_guard().take_stale_allow(&key, now) {
                        self.record_stale_allow();
                        return Ok(AccessDecision::Allow);
                    }
                }
                Err(error)
            }
        }
    }

    async fn check_batch(&self, checks: &[AccessCheck]) -> Result<Vec<AccessDecision>> {
        if checks.is_empty() {
            return Ok(Vec::new());
        }
        if checks.len() > self.config.max_batch {
            return Err(Error::di(format!(
                "authorization batch of {} checks exceeds the configured max_batch of {}",
                checks.len(),
                self.config.max_batch
            )));
        }

        if self.config.cache_ttl.is_none() {
            let refs: Vec<&AccessCheck> = checks.iter().collect();
            return self.request_batch(&refs).await;
        }

        // Serve cached `Allow`s locally; ask the PDP only about the misses, then
        // merge back in the caller's order.
        let mut decisions: Vec<Option<AccessDecision>> = vec![None; checks.len()];
        let mut misses: Vec<(usize, &AccessCheck, String)> = Vec::new();
        let now = self.clock.now_unix();
        for (index, check) in checks.iter().enumerate() {
            let key = cache_key(check);
            if self.cache_guard().take_allow(&key, now) {
                decisions[index] = Some(AccessDecision::Allow);
                self.record_cache_hit();
            } else {
                self.record_cache_miss();
                misses.push((index, check, key));
            }
        }
        if misses.is_empty() {
            return Ok(decisions
                .into_iter()
                .map(|decision| decision.unwrap_or(AccessDecision::Deny))
                .collect());
        }

        let refs: Vec<&AccessCheck> = misses.iter().map(|(_, check, _)| *check).collect();
        let returned = self.request_batch(&refs).await?;
        for ((index, check, key), decision) in misses.into_iter().zip(returned) {
            if decision == AccessDecision::Allow {
                let now = self.clock.now_unix();
                let ttl_secs = self
                    .cached_ttl_secs(None)
                    .unwrap_or_else(|| self.config.cache_ttl.unwrap_or(MIN_CACHE_TTL).as_secs());
                self.cache_guard()
                    .insert_allow(key, check.tenant_id.clone(), now, ttl_secs);
                self.record_check(outcome::ALLOW);
            } else {
                self.record_check(outcome::DENY);
            }
            decisions[index] = Some(decision);
        }
        Ok(decisions
            .into_iter()
            .map(|decision| decision.unwrap_or(AccessDecision::Deny))
            .collect())
    }
}

fn clone_exchange(shared: &Arc<SharedFlightResult>) -> Result<ExchangeOutcome> {
    match shared.as_ref() {
        Ok(outcome) => Ok(outcome.clone()),
        Err(shared) => Err(shared.rebuild()),
    }
}

/// Register the external PDP port (DI singleton).
///
/// Business code injects `Arc<dyn IAuthorizationClient>`; the host does not
/// call it automatically — a route opts in through `#[authorize(dynamic)]` plus
/// an `IDynamicAuthorizer`, or handler code calls `check` directly.
impl HostBuilder {
    /// Register this host's [`IAuthorizationClient`].
    pub fn use_authorization_client(self, client: Arc<dyn IAuthorizationClient>) -> Self {
        self.register(move |services| services.instance::<dyn IAuthorizationClient>(client))
    }
}

// ---------------------------------------------------------------- wire format

/// The single-check and batch-element JSON shape.
///
/// Field order is the documented contract: `subject`, `tenant_id`, `permission`,
/// `resource`, `context`. Absent optionals stay present as `null`; an empty
/// context stays `{}`.
#[derive(Serialize)]
struct WireCheck<'a> {
    subject: &'a str,
    tenant_id: Option<&'a str>,
    permission: &'a str,
    resource: Option<&'a str>,
    context: &'a BTreeMap<String, String>,
}

impl<'a> From<&'a AccessCheck> for WireCheck<'a> {
    fn from(check: &'a AccessCheck) -> Self {
        Self {
            subject: &check.subject,
            tenant_id: check.tenant_id.as_deref(),
            permission: &check.permission,
            resource: check.resource.as_deref(),
            context: &check.context,
        }
    }
}

fn encode_single(check: &AccessCheck) -> Result<Vec<u8>> {
    serde_json::to_vec(&WireCheck::from(check))
        .map_err(|error| Error::internal(format!("cannot encode an authorization check: {error}")))
}

fn encode_batch(checks: &[&AccessCheck]) -> Result<Vec<u8>> {
    let wire: Vec<WireCheck<'_>> = checks.iter().map(|check| WireCheck::from(*check)).collect();
    serde_json::to_vec(&wire)
        .map_err(|error| Error::internal(format!("cannot encode an authorization batch: {error}")))
}

// ------------------------------------------------------------- wire response

fn malformed(detail: &str) -> Error {
    Error::unavailable(format!(
        "the authorization PDP returned a malformed decision: {detail}"
    ))
}

fn status_error(status: u16) -> Error {
    // Includes 401/403 from the PDP: a rejected *client credential* is still an
    // outage for this caller, and must never become an `Allow`.
    Error::unavailable(format!(
        "the authorization PDP is unavailable (HTTP {status})"
    ))
}

/// Strict profile: accept only `{"decision": "allow"}` / `{"decision": "deny"}`.
fn decision_strict(value: &Value) -> Result<AccessDecision> {
    let decision = value
        .get("decision")
        .and_then(Value::as_str)
        .ok_or_else(|| malformed("expected a `decision` string"))?;
    if decision.eq_ignore_ascii_case("allow") {
        Ok(AccessDecision::Allow)
    } else if decision.eq_ignore_ascii_case("deny") {
        Ok(AccessDecision::Deny)
    } else {
        Err(malformed("`decision` must be `allow` or `deny`"))
    }
}

/// AllowedReason profile: accept `{"allowed": bool, "reason": string}`.
///
/// A non-boolean `allowed` or a missing field is malformed; the PDP reason is
/// never echoed into the framework error.
fn decision_allowed_reason(value: &Value) -> Result<AccessDecision> {
    let allowed = value
        .get("allowed")
        .and_then(Value::as_bool)
        .ok_or_else(|| malformed("expected an `allowed` boolean"))?;
    Ok(if allowed {
        AccessDecision::Allow
    } else {
        AccessDecision::Deny
    })
}

/// Parse an optional `ttl_ms` advertisement from a decision response.
///
/// Returns `None` when the field is absent, non-numeric, zero, negative or
/// oversized; the caller then falls back to the configured cache TTL. A valid
/// value is clamped by the caller to `1s..=300s`.
fn parse_ttl_ms(value: &Value) -> Option<u64> {
    let raw = value.get("ttl_ms")?;
    let ms = match raw {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }?;
    if ms == 0 {
        return None;
    }
    // Clamp anything above the 300s ceiling before it becomes a seconds value.
    let secs = ms.div_ceil(1000);
    if secs > MAX_CACHE_TTL.as_secs() {
        Some(MAX_CACHE_TTL.as_secs())
    } else {
        Some(secs)
    }
}

/// The batch answer must be an array of exactly `expected` decision objects.
fn parse_batch(
    body: &[u8],
    expected: usize,
    profile: DecisionProfile,
) -> Result<Vec<AccessDecision>> {
    let value: Value =
        serde_json::from_slice(body).map_err(|_| malformed("the response body is not JSON"))?;
    let Value::Array(items) = value else {
        return Err(malformed("a batch answer must be a JSON array"));
    };
    if items.len() != expected {
        return Err(Error::unavailable(format!(
            "the authorization PDP returned {} decisions for {expected} checks",
            items.len()
        )));
    }
    items
        .iter()
        .map(|item| match profile {
            DecisionProfile::StrictDecision => decision_strict(item),
            DecisionProfile::AllowedReason => decision_allowed_reason(item),
        })
        .collect()
}

// ------------------------------------------------------------------- caching

/// Bounded FIFO cache of `Allow` decisions, partitioned per tenant.
///
/// `Deny` is never stored: revocation must take effect, and a negative cache is
/// the wrong default for an authorization decision.
struct DecisionCache {
    /// `None` disables the cache entirely.
    ttl_secs: Option<u64>,
    max_entries: usize,
    per_tenant_entries: usize,
    /// Stale window in seconds: a cached Allow may still be served under
    /// [`FailPolicy::AllowStaleCache`] for this long after its TTL expired.
    stale_window_secs: u64,
    entries: HashMap<String, CacheEntry>,
    /// Tenant → live entry count, for the per-tenant quota.
    tenant_counts: HashMap<Option<String>, usize>,
    /// Insertion order, guarded by the entry generation so an overwritten key
    /// is not removed by its stale position.
    order: VecDeque<(String, u64)>,
    sequence: u64,
}

struct CacheEntry {
    expires_at_unix: u64,
    sequence: u64,
    tenant: Option<String>,
}

impl DecisionCache {
    fn new(
        ttl_secs: Option<u64>,
        max_entries: usize,
        per_tenant_entries: usize,
        stale_window_secs: u64,
    ) -> Self {
        Self {
            ttl_secs,
            max_entries,
            per_tenant_entries,
            stale_window_secs,
            entries: HashMap::new(),
            tenant_counts: HashMap::new(),
            order: VecDeque::new(),
            sequence: 0,
        }
    }

    /// Consume a fresh cached `Allow`. Expired entries are left in place so the
    /// stale policy can still consider them; they are dropped when the stale
    /// window has elapsed (or by the global eviction bound).
    fn take_allow(&mut self, key: &str, now: u64) -> bool {
        if self.ttl_secs.is_none() {
            return false;
        }
        matches!(self.entries.get(key), Some(entry) if now < entry.expires_at_unix)
    }

    /// Look up a stale cached `Allow` still inside the stale window.
    ///
    /// Returns `true` when a positive entry (fresh or within the stale window)
    /// can be reused; an entry past the stale window is dropped.
    fn take_stale_allow(&mut self, key: &str, now: u64) -> bool {
        let Some(entry) = self.entries.get(key) else {
            return false;
        };
        if now < entry.expires_at_unix {
            return true;
        }
        // Stale grace runs after the entry expired: an expired Allow may still
        // be served for at most `stale_window` past its expiry.
        if now.saturating_sub(entry.expires_at_unix) <= self.stale_window_secs {
            true
        } else {
            self.remove_entry(key);
            false
        }
    }

    /// Store an `Allow` decision, evicting the oldest live entry when full.
    fn insert_allow(&mut self, key: String, tenant: Option<String>, now: u64, ttl_secs: u64) {
        if self.ttl_secs.is_none() {
            return;
        }

        // Per-tenant quota: evict the oldest entry of this tenant before the
        // tenant count crosses its quota.
        let tenant_count = self.tenant_counts.get(&tenant).copied().unwrap_or(0);
        if tenant_count >= self.per_tenant_entries {
            self.evict_oldest_for_tenant(&tenant);
        }

        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        let existing = self.entries.insert(
            key.clone(),
            CacheEntry {
                expires_at_unix: now.saturating_add(ttl_secs),
                sequence,
                tenant: tenant.clone(),
            },
        );
        if existing.is_none() {
            *self.tenant_counts.entry(tenant).or_insert(0) += 1;
        }
        self.order.push_back((key, sequence));

        // Global bound: evict the oldest live entry while the order exceeds it.
        while self.order.len() > self.max_entries {
            let Some((oldest, sequence)) = self.order.pop_front() else {
                break;
            };
            if self
                .entries
                .get(&oldest)
                .is_some_and(|entry| entry.sequence == sequence)
            {
                self.remove_entry(&oldest);
            }
        }
    }

    fn evict_oldest_for_tenant(&mut self, tenant: &Option<String>) {
        let Some(position) = self.order.iter().position(|(key, sequence)| {
            self.entries
                .get(key)
                .is_some_and(|entry| entry.tenant == *tenant && entry.sequence == *sequence)
        }) else {
            return;
        };
        let (oldest, _) = self.order.remove(position).expect("position exists");
        self.remove_entry(&oldest);
    }

    fn remove_entry(&mut self, key: &str) {
        if let Some(entry) = self.entries.remove(key) {
            if let Some(count) = self.tenant_counts.get_mut(&entry.tenant) {
                *count = count.saturating_sub(1);
            }
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.tenant_counts.clear();
        self.order.clear();
    }
}

/// Canonical cache identity of a check: every field, length-prefixed with unit
/// separators so `("ab", Some("c"))` cannot collide with `("a", Some("bc"))`.
fn cache_key(check: &AccessCheck) -> String {
    let mut key = String::new();
    push_text(&mut key, &check.subject);
    match check.tenant_id.as_deref() {
        Some(tenant_id) => {
            key.push('1');
            push_text(&mut key, tenant_id);
        }
        None => key.push('0'),
    }
    push_text(&mut key, &check.permission);
    match check.resource.as_deref() {
        Some(resource) => {
            key.push('1');
            push_text(&mut key, resource);
        }
        None => key.push('0'),
    }
    key.push_str(&check.context.len().to_string());
    key.push(KEY_SEPARATOR);
    for (name, value) in &check.context {
        push_text(&mut key, name);
        push_text(&mut key, value);
    }
    key
}

fn push_text(key: &mut String, value: &str) {
    key.push_str(&value.len().to_string());
    key.push(KEY_SEPARATOR);
    key.push_str(value);
    key.push(KEY_SEPARATOR);
}

// ------------------------------------------------------------------ validation

/// Validate the endpoint and clamp every tunable to its documented bounds.
fn normalize_config(mut config: AuthorizationHttpConfig) -> Result<AuthorizationHttpConfig> {
    config.endpoint = config.endpoint.trim().to_string();
    if config.endpoint.is_empty() {
        return Err(Error::di(
            "authorization PDP endpoint must not be empty".to_string(),
        ));
    }
    let uri: hyper::Uri = config.endpoint.parse().map_err(|error| {
        Error::di(format!(
            "authorization PDP endpoint is not an absolute URL: {error}"
        ))
    })?;
    if uri.scheme().is_none() || uri.authority().is_none() {
        return Err(Error::di(format!(
            "authorization PDP endpoint must be an absolute URL (scheme + host): {}",
            config.endpoint
        )));
    }
    match uri.scheme_str() {
        Some("https") => {}
        Some("http") if config.allow_private_networks => {}
        Some("http") => return Err(Error::di(
            "authorization PDP endpoint must be https:// unless allow_private_networks is enabled"
                .to_string(),
        )),
        Some(scheme) => {
            return Err(Error::di(format!(
                "authorization PDP endpoint must use https:// (got scheme '{scheme}')"
            )))
        }
        None => {
            return Err(Error::di(
                "authorization PDP endpoint must be an absolute URL (scheme + host)".to_string(),
            ))
        }
    }

    config.timeout = config.timeout.clamp(MIN_TIMEOUT, MAX_TIMEOUT);
    config.max_batch = config.max_batch.clamp(1, MAX_MAX_BATCH);
    config.max_cache_entries = config.max_cache_entries.clamp(1, MAX_MAX_CACHE_ENTRIES);
    config.per_tenant_cache_entries = config
        .per_tenant_cache_entries
        .clamp(1, MAX_PER_TENANT_ENTRIES);
    config.cache_ttl = config
        .cache_ttl
        .map(|ttl| ttl.clamp(MIN_CACHE_TTL, MAX_CACHE_TTL));
    config.stale_window = config.stale_window.clamp(Duration::ZERO, MAX_STALE_WINDOW);
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_the_documented_ones() {
        let config = AuthorizationHttpConfig::new("https://pdp.example.com/check");
        assert_eq!(config.timeout, Duration::from_secs(2));
        assert_eq!(config.max_batch, 50);
        assert_eq!(config.cache_ttl, None);
        assert_eq!(config.max_cache_entries, 1024);
        assert_eq!(config.per_tenant_cache_entries, 256);
        assert!(!config.allow_private_networks);
        assert!(config.bearer_token.is_none());
        assert_eq!(config.decision_profile, DecisionProfile::StrictDecision);
        assert_eq!(config.fail_policy, FailPolicy::FailClosed);
        assert!(config.breaker.is_none());
    }

    #[test]
    fn rotating_bearer_source_picks_up_the_latest_generation() {
        use webx_core::secret_rotation::SecretSnapshot;
        use webx_core::secrets::SecretValue;

        let snapshot = Arc::new(SecretSnapshot::new(SecretValue::new("bearer-a")));
        let source = RotatingBearerSource::new(
            Arc::clone(&snapshot) as Arc<dyn ISecretSnapshot<SecretValue>>
        );
        assert_eq!(source.current().expose(), "bearer-a");

        snapshot.set(SecretValue::new("bearer-b"));
        assert_eq!(source.current().expose(), "bearer-b");
        assert_eq!(
            snapshot.previous().expect("retained generation").expose(),
            "bearer-a"
        );
    }

    #[test]
    fn debug_redacts_the_bearer_token() {
        let config = AuthorizationHttpConfig::new("https://pdp.example.com/check")
            .with_bearer_token("pdp-secret-token");
        let rendered = format!("{config:?}");
        assert!(rendered.contains("<redacted>"));
        assert!(!rendered.contains("pdp-secret-token"));
    }

    #[test]
    fn cache_keys_are_unambiguous() {
        let first = AccessCheck {
            subject: "ab".to_string(),
            tenant_id: Some("c".to_string()),
            permission: "read".to_string(),
            ..AccessCheck::default()
        };
        let second = AccessCheck {
            subject: "a".to_string(),
            tenant_id: Some("bc".to_string()),
            permission: "read".to_string(),
            ..AccessCheck::default()
        };
        assert_ne!(cache_key(&first), cache_key(&second));

        let mut with_ctx = first.clone();
        with_ctx.context.insert("k".to_string(), "v".to_string());
        let mut with_ctx_other = second.clone();
        with_ctx_other
            .context
            .insert("k".to_string(), "v".to_string());
        assert_ne!(cache_key(&with_ctx), cache_key(&with_ctx_other));
        assert_eq!(cache_key(&with_ctx), cache_key(&with_ctx.clone()));

        let unscoped = AccessCheck {
            tenant_id: None,
            ..first.clone()
        };
        assert_ne!(
            cache_key(&unscoped),
            cache_key(&first),
            "`None` is a different question from an empty tenant"
        );
    }

    #[test]
    fn config_clamping_keeps_the_deadline_and_the_cache_bounded() {
        let config = normalize_config(
            AuthorizationHttpConfig::new("https://pdp.example.com/check")
                .with_timeout(Duration::ZERO)
                .with_max_batch(0)
                .with_max_cache_entries(0)
                .with_per_tenant_cache_entries(0)
                .with_cache_ttl(Duration::from_secs(9_999)),
        )
        .expect("valid endpoint");
        assert_eq!(config.timeout, MIN_TIMEOUT);
        assert_eq!(config.max_batch, 1);
        assert_eq!(config.max_cache_entries, 1);
        assert_eq!(config.per_tenant_cache_entries, 1);
        assert_eq!(config.cache_ttl, Some(MAX_CACHE_TTL));
    }

    #[test]
    fn plaintext_endpoints_need_the_explicit_opt_in() {
        let error = normalize_config(AuthorizationHttpConfig::new("http://127.0.0.1:8080/check"))
            .expect_err("plaintext is rejected by default");
        assert_eq!(error.status_code(), 500);
        assert_eq!(error.code(), "dependency_injection");

        let config = AuthorizationHttpConfig::new("http://127.0.0.1:8080/check")
            .allow_private_networks(true);
        assert!(normalize_config(config).is_ok());
    }

    #[test]
    fn the_wire_shape_keeps_null_optionals_and_an_empty_context() {
        let body = encode_single(&AccessCheck {
            subject: "alice".to_string(),
            permission: "orders.read".to_string(),
            ..AccessCheck::default()
        })
        .expect("encodes");
        assert_eq!(
            String::from_utf8(body).expect("UTF-8"),
            r#"{"subject":"alice","tenant_id":null,"permission":"orders.read","resource":null,"context":{}}"#
        );
    }

    #[test]
    fn per_tenant_quota_evicts_oldest_without_crossing_tenants() {
        let mut cache = DecisionCache::new(Some(60), 100, 2, 0);
        let now = 1_700_000_000;
        cache.insert_allow("acme-alice".into(), Some("acme".into()), now, 60);
        cache.insert_allow("other-bob".into(), Some("other".into()), now, 60);
        cache.insert_allow("acme-carol".into(), Some("acme".into()), now, 60);
        cache.insert_allow("acme-dave".into(), Some("acme".into()), now, 60);

        // The third `acme` entry evicts the oldest (`alice`); the other tenant
        // keeps its entry.
        assert!(!cache.take_allow("acme-alice", now));
        assert!(cache.take_allow("other-bob", now));
        assert!(cache.take_allow("acme-carol", now));
        assert!(cache.take_allow("acme-dave", now));
    }

    #[test]
    fn strict_profile_rejects_allowed_shape() {
        for body in [
            br#"{"allowed":true}"#.as_slice(),
            br#"{"decision":"maybe"}"#.as_slice(),
            br#"{"decision":true}"#.as_slice(),
            b"not json".as_slice(),
            b"".as_slice(),
        ] {
            let error =
                parse_response_strict(body).expect_err("malformed answers must fail closed");
            assert_eq!(error.status_code(), 503);
            assert!(error.retryable());
        }
        assert_eq!(
            parse_response_strict(br#"{"decision":"ALLOW"}"#).expect("case-insensitive"),
            AccessDecision::Allow
        );
        assert_eq!(
            parse_response_strict(br#"{"decision":"Deny"}"#).expect("case-insensitive"),
            AccessDecision::Deny
        );
    }

    #[test]
    fn allowed_reason_profile_maps_allowed_and_rejects_bad_types() {
        assert_eq!(
            decision_allowed_reason(&serde_json::json!({"allowed": true, "reason": "ok"}))
                .expect("allowed"),
            AccessDecision::Allow
        );
        assert_eq!(
            decision_allowed_reason(&serde_json::json!({"allowed": false, "reason": "no"}))
                .expect("denied"),
            AccessDecision::Deny
        );
        for bad in [
            serde_json::json!({"allowed": "yes"}),
            serde_json::json!({"reason": "no"}),
            serde_json::json!({"allowed": 1}),
        ] {
            assert!(decision_allowed_reason(&bad).is_err());
        }
    }

    #[test]
    fn ttl_ms_parsing_is_safe_and_clamped() {
        assert_eq!(
            parse_ttl_ms(&serde_json::json!({"ttl_ms": 30_000})),
            Some(30)
        );
        assert_eq!(
            parse_ttl_ms(&serde_json::json!({"ttl_ms": "5000"})),
            Some(5)
        );
        // Zero / missing / non-numeric fall back to the configured TTL.
        assert_eq!(parse_ttl_ms(&serde_json::json!({"ttl_ms": 0})), None);
        assert_eq!(parse_ttl_ms(&serde_json::json!({"ttl_ms": "abc"})), None);
        assert_eq!(parse_ttl_ms(&serde_json::json!({})), None);
        // Oversized value clamps to the 300s ceiling.
        assert_eq!(
            parse_ttl_ms(&serde_json::json!({"ttl_ms": 99_999_999})),
            Some(MAX_CACHE_TTL.as_secs())
        );
    }

    #[test]
    fn batch_answers_must_match_the_request_length() {
        let error = parse_batch(
            br#"[{"decision":"allow"}]"#,
            2,
            DecisionProfile::StrictDecision,
        )
        .expect_err("a short batch answer is malformed");
        assert_eq!(error.status_code(), 503);
        assert_eq!(
            parse_batch(
                br#"[{"decision":"allow"},{"decision":"deny"}]"#,
                2,
                DecisionProfile::StrictDecision
            )
            .expect("ordered batch"),
            vec![AccessDecision::Allow, AccessDecision::Deny]
        );
    }

    fn parse_response_strict(body: &[u8]) -> Result<AccessDecision> {
        let value: Value =
            serde_json::from_slice(body).map_err(|_| malformed("the response body is not JSON"))?;
        decision_strict(&value)
    }
}
