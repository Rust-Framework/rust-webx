//! W-05 — PDP client productionization regression tests.
//!
//! Every check goes through a scripted [`FakeHttp`] (the one transport seam)
//! and a controllable [`TestClock`]; no network, no real sleep beyond the
//! short fake latency used to exercise singleflight coalescing.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use webx_client::testing::ok_response;
use webx_client::{HttpClientError, IHttpClient, OutboundRequest, OutboundResponse};
use webx_core::authorization::{AccessCheck, AccessDecision, IAuthorizationClient};
use webx_core::metrics::MemoryMeter;
use webx_core::resilience::{CircuitBreakerPolicy, RetryPolicy};
use webx_core::secrets::{ISecretStore, SecretError, SecretValue};
use webx_core::time::{IClock, TestClock};
use webx_host::{AuthorizationHttpConfig, DecisionProfile, FailPolicy, HttpAuthorizationClient};

const ENDPOINT: &str = "http://127.0.0.1:9/v1/check";

// ---------------------------------------------------------------- test doubles

#[derive(Debug, Clone)]
struct Recorded {
    headers: Vec<(String, String)>,
}

struct FakeHttp {
    responses: Mutex<VecDeque<OutboundResponse>>,
    failures: Mutex<VecDeque<HttpClientError>>,
    requests: Mutex<Vec<Recorded>>,
    calls: AtomicUsize,
    latency: Duration,
}

impl FakeHttp {
    fn new(responses: Vec<OutboundResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            failures: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            latency: Duration::ZERO,
        }
    }

    fn with_failures(mut self, failures: Vec<HttpClientError>) -> Self {
        self.failures = Mutex::new(failures.into());
        self
    }

    fn stalling(responses: Vec<OutboundResponse>, latency: Duration) -> Self {
        Self {
            latency,
            ..Self::new(responses)
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().expect("fake log").clone()
    }
}

#[async_trait]
impl IHttpClient for FakeHttp {
    fn name(&self) -> &str {
        "fake-pdp"
    }

    async fn execute(
        &self,
        request: OutboundRequest,
    ) -> std::result::Result<OutboundResponse, HttpClientError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().expect("fake log").push(Recorded {
            headers: request.headers().to_vec(),
        });
        if let Some(failure) = self
            .failures
            .lock()
            .expect("fake failure queue")
            .pop_front()
        {
            return Err(failure);
        }
        let response = self
            .responses
            .lock()
            .expect("fake queue")
            .pop_front()
            .expect("exactly the scripted number of PDP requests");
        if !self.latency.is_zero() {
            tokio::time::sleep(self.latency).await;
        }
        Ok(response)
    }
}

struct FakeSecretStore(Mutex<HashMap<String, String>>);

#[async_trait]
impl ISecretStore for FakeSecretStore {
    async fn get(&self, name: &str) -> std::result::Result<SecretValue, SecretError> {
        let map = self.0.lock().expect("secret map");
        map.get(name)
            .map(|value| SecretValue::new(value.clone()))
            .ok_or_else(|| SecretError::NotFound(name.to_string()))
    }
}

// ------------------------------------------------------------------ helpers

fn config() -> AuthorizationHttpConfig {
    AuthorizationHttpConfig::new(ENDPOINT).allow_private_networks(true)
}

fn as_clock(clock: &Arc<TestClock>) -> Arc<dyn IClock> {
    let concrete: Arc<TestClock> = Arc::clone(clock);
    concrete
}

fn as_http(http: &Arc<FakeHttp>) -> Arc<dyn IHttpClient> {
    let concrete: Arc<FakeHttp> = Arc::clone(http);
    concrete
}

fn client(
    config: AuthorizationHttpConfig,
    http: &Arc<FakeHttp>,
    clock: &Arc<TestClock>,
) -> HttpAuthorizationClient {
    HttpAuthorizationClient::new(config, as_http(http), as_clock(clock)).expect("client builds")
}

fn check(subject: &str, permission: &str) -> AccessCheck {
    AccessCheck {
        subject: subject.to_string(),
        permission: permission.to_string(),
        ..AccessCheck::default()
    }
}

fn ok(body: &'static [u8]) -> OutboundResponse {
    ok_response(body)
}

fn denied_response() -> OutboundResponse {
    OutboundResponse::from_bytes(
        500,
        vec![("content-type".into(), "application/json".into())],
        Bytes::from_static(br#"{"decision":"allow"}"#),
    )
    .expect("valid response")
}

// -------------------------------------------------------------------- tests

#[tokio::test]
async fn concurrent_identical_checks_coalesce_into_one_pdp_call() {
    let fake = Arc::new(FakeHttp::stalling(
        vec![ok(br#"{"decision":"allow"}"#)],
        Duration::from_millis(30),
    ));
    let clock = Arc::new(TestClock::from_unix(1_700_000_000));
    let client = Arc::new(client(config(), &fake, &clock));
    let probe = check("alice", "orders.read");

    let mut tasks = Vec::new();
    for _ in 0..16 {
        let client = Arc::clone(&client);
        let probe = probe.clone();
        tasks.push(tokio::spawn(async move { client.check(&probe).await }));
    }

    for task in tasks {
        let decision = task.await.expect("join").expect("shared outcome");
        assert_eq!(decision, AccessDecision::Allow);
    }
    assert_eq!(
        fake.calls(),
        1,
        "16 identical checks share one PDP round trip"
    );
}

#[tokio::test]
async fn distinct_checks_do_not_merge() {
    let fake = Arc::new(FakeHttp::new(vec![
        ok(br#"{"decision":"allow"}"#),
        ok(br#"{"decision":"allow"}"#),
    ]));
    let clock = Arc::new(TestClock::from_unix(1_700_000_000));
    let client = client(config(), &fake, &clock);

    let first = check("alice", "orders.read");
    let second = check("bob", "orders.write");
    assert_eq!(
        client.check(&first).await.expect("allow"),
        AccessDecision::Allow
    );
    assert_eq!(
        client.check(&second).await.expect("allow"),
        AccessDecision::Allow
    );
    assert_eq!(fake.calls(), 2, "different questions do not share a flight");
}

#[tokio::test]
async fn a_failure_is_not_cached_and_the_next_check_re_requests() {
    let fake = Arc::new(FakeHttp::new(vec![denied_response(), denied_response()]));
    let clock = Arc::new(TestClock::from_unix(1_700_000_000));
    let client = client(config(), &fake, &clock);
    let probe = check("alice", "orders.read");

    let first = client.check(&probe).await;
    assert!(first.is_err(), "a PDP failure must never become an Allow");
    let second = client.check(&probe).await;
    assert!(
        second.is_err(),
        "the next check must not read back the failure"
    );
    assert_eq!(fake.calls(), 2, "failures are never cached");
}

#[tokio::test]
async fn breaker_opens_fast_and_rejects_without_waiting() {
    let policy = CircuitBreakerPolicy {
        consecutive_failures: 1,
        open_for: Duration::from_secs(30),
        ..CircuitBreakerPolicy::default()
    };
    let fake = Arc::new(FakeHttp::new(vec![denied_response()]));
    let clock = Arc::new(TestClock::from_unix(1_700_000_000));
    let meter = Arc::new(MemoryMeter::new());
    let client =
        client(config().with_breaker_policy(Some(policy)), &fake, &clock).with_meter(meter.clone());
    let probe = check("alice", "orders.read");

    let _ = client.check(&probe).await; // records the failure and opens the breaker
    let error = client
        .check(&probe)
        .await
        .expect_err("an open breaker fails closed");
    assert_eq!(error.status_code(), 503);
    assert!(error.retryable());
    assert_eq!(
        fake.calls(),
        1,
        "an open breaker rejects without another HTTP call"
    );
    assert_eq!(
        meter.gauge_value("pdp_breaker_state", &[]),
        1.0,
        "breaker is Open"
    );
}

#[tokio::test]
async fn stale_cache_only_serves_recent_positive_allows_and_never_a_deny() {
    let config = config()
        .with_cache_ttl(Duration::from_secs(30))
        .with_fail_policy(FailPolicy::AllowStaleCache)
        .with_stale_window(Duration::from_secs(30));
    let fake = Arc::new(FakeHttp::new(vec![
        ok(br#"{"decision":"allow"}"#),
        denied_response(),
        denied_response(),
    ]));
    let clock = Arc::new(TestClock::from_unix(1_700_000_000));
    let meter = Arc::new(MemoryMeter::new());
    let client = client(config, &fake, &clock).with_meter(meter.clone());
    let probe = check("alice", "orders.read");

    client.check(&probe).await.expect("allow");

    // Within the TTL: a fresh cached Allow answers without HTTP.
    clock.advance(Duration::from_secs(10));
    let decision = client.check(&probe).await.expect("fresh cache");
    assert_eq!(decision, AccessDecision::Allow);

    // Expired but still inside the stale window: the PDP fails, the positive
    // cached Allow may be reused.
    clock.advance(Duration::from_secs(25));
    let decision = client.check(&probe).await.expect("stale allow");
    assert_eq!(decision, AccessDecision::Allow);
    assert_eq!(meter.counter_value("pdp_cache_stale_allows", &[]), 1);

    // Past the stale window: fail closed. A Deny is never served from cache.
    clock.advance(Duration::from_secs(40));
    let error = client
        .check(&probe)
        .await
        .expect_err("past the stale window the PDP must be asked");
    assert_eq!(error.status_code(), 503);
}

#[tokio::test]
async fn deny_is_never_cached() {
    let fake = Arc::new(FakeHttp::new(vec![
        ok(br#"{"decision":"deny"}"#),
        ok(br#"{"decision":"deny"}"#),
    ]));
    let clock = Arc::new(TestClock::from_unix(1_700_000_000));
    let client = client(
        config().with_cache_ttl(Duration::from_secs(300)),
        &fake,
        &clock,
    );
    let probe = check("alice", "orders.read");

    assert_eq!(
        client.check(&probe).await.expect("deny"),
        AccessDecision::Deny
    );
    assert_eq!(
        client.check(&probe).await.expect("deny again"),
        AccessDecision::Deny
    );
    assert_eq!(fake.calls(), 2, "a revocation must take effect immediately");
}

#[tokio::test]
async fn tenants_are_isolated_and_the_per_tenant_quota_evicts_oldest() {
    let config = config()
        .with_cache_ttl(Duration::from_secs(60))
        .with_per_tenant_cache_entries(2);
    let fake = Arc::new(FakeHttp::new(vec![
        ok(br#"{"decision":"allow"}"#),
        ok(br#"{"decision":"allow"}"#),
        ok(br#"{"decision":"allow"}"#),
        ok(br#"{"decision":"allow"}"#),
        ok(br#"{"decision":"allow"}"#),
    ]));
    let clock = Arc::new(TestClock::from_unix(1_700_000_000));
    let client = client(config, &fake, &clock);

    let alice = AccessCheck::builder()
        .subject("alice")
        .tenant_id(Some("acme".to_string()))
        .permission("read")
        .build();
    let bob = AccessCheck::builder()
        .subject("bob")
        .tenant_id(Some("other".to_string()))
        .permission("read")
        .build();
    let carol = AccessCheck::builder()
        .subject("carol")
        .tenant_id(Some("acme".to_string()))
        .permission("read")
        .build();
    let dave = AccessCheck::builder()
        .subject("dave")
        .tenant_id(Some("acme".to_string()))
        .permission("read")
        .build();

    client.check(&alice).await.expect("allow");
    client.check(&bob).await.expect("allow");
    client.check(&carol).await.expect("allow");
    client.check(&dave).await.expect("allow");

    // The third entry for `acme` evicts the oldest (`alice`). `bob` lives in a
    // different tenant and keeps its entry.
    client.check(&bob).await.expect("bob still cached");
    let evicted = client.check(&alice).await.expect("alice refetched");
    assert_eq!(evicted, AccessDecision::Allow);
    assert_eq!(
        fake.calls(),
        5,
        "eviction forces a refetch for the evicted key"
    );
}

#[tokio::test]
async fn secret_bearer_is_resolved_and_redacted_from_debug() {
    let store = Arc::new(FakeSecretStore(Mutex::new(HashMap::from([(
        "pdp-token".to_string(),
        "secret-token".to_string(),
    )]))));
    let config = config().with_secret_bearer("pdp-token", store);
    let fake = Arc::new(FakeHttp::new(vec![ok(br#"{"decision":"allow"}"#)]));
    let clock = Arc::new(TestClock::from_unix(1_700_000_000));
    let client = client(config, &fake, &clock);

    let decision = client
        .check(&check("alice", "orders.read"))
        .await
        .expect("allow");
    assert_eq!(decision, AccessDecision::Allow);

    let request = &fake.requests()[0];
    let authorization = request
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .expect("bearer header");
    assert_eq!(authorization.1, "Bearer secret-token");

    let rendered = format!("{:?}", client.config());
    assert!(
        !rendered.contains("secret-token"),
        "the resolved secret must never leak into Debug"
    );
}

#[tokio::test]
async fn a_missing_secret_fails_closed_without_a_request() {
    let store = Arc::new(FakeSecretStore(Mutex::new(HashMap::new())));
    let config = config().with_secret_bearer("pdp-token", store);
    let fake = Arc::new(FakeHttp::new(Vec::new()));
    let clock = Arc::new(TestClock::from_unix(1_700_000_000));
    let client = client(config, &fake, &clock);

    let error = client
        .check(&check("alice", "orders.read"))
        .await
        .expect_err("an unresolvable credential fails closed");
    assert_eq!(error.status_code(), 503);
    assert_eq!(
        fake.calls(),
        0,
        "no request leaves when the credential is missing"
    );
}

#[tokio::test]
async fn allowed_reason_profile_maps_allowed_and_rejects_bad_types() {
    let config = config().with_decision_profile(DecisionProfile::AllowedReason);
    let fake = Arc::new(FakeHttp::new(vec![
        ok(br#"{"allowed":true,"reason":"ok"}"#),
        ok(br#"{"allowed":false,"reason":"no"}"#),
        ok(br#"{"allowed":"yes"}"#),
    ]));
    let clock = Arc::new(TestClock::from_unix(1_700_000_000));
    let client = client(config, &fake, &clock);
    let probe = check("alice", "orders.read");

    assert_eq!(
        client.check(&probe).await.expect("allowed"),
        AccessDecision::Allow
    );
    assert_eq!(
        client.check(&probe).await.expect("denied"),
        AccessDecision::Deny
    );
    let error = client
        .check(&probe)
        .await
        .expect_err("a non-boolean allowed is malformed");
    assert_eq!(error.status_code(), 503);
}

#[tokio::test]
async fn metrics_record_outcomes_and_cache_state() {
    let meter = Arc::new(MemoryMeter::new());
    let fake = Arc::new(FakeHttp::new(vec![
        ok(br#"{"decision":"allow"}"#),
        ok(br#"{"decision":"deny"}"#),
        denied_response(),
    ]));
    let clock = Arc::new(TestClock::from_unix(1_700_000_000));
    let client = client(
        config().with_cache_ttl(Duration::from_secs(60)),
        &fake,
        &clock,
    )
    .with_meter(meter.clone());

    let alice = check("alice", "orders.read");
    let bob = check("bob", "orders.write");
    let carol = check("carol", "orders.delete");

    client.check(&alice).await.expect("allow");
    client.check(&bob).await.expect("deny");
    let _ = client.check(&carol).await;

    assert_eq!(
        meter.counter_value("pdp_checks_total", &[("outcome", "allow")]),
        1
    );
    assert_eq!(
        meter.counter_value("pdp_checks_total", &[("outcome", "deny")]),
        1
    );
    assert_eq!(
        meter.counter_value("pdp_checks_total", &[("outcome", "error")]),
        1
    );

    // A second check for alice serves from the (enabled) cache and counts a hit.
    let cached = client.check(&alice).await.expect("cached allow");
    assert_eq!(cached, AccessDecision::Allow);
    assert_eq!(meter.counter_value("pdp_cache_hits", &[]), 1);
    assert_eq!(meter.counter_value("pdp_cache_misses", &[]), 3);
}

// ------------------------------------------------------------------ retries

/// A zero-backoff, full-budget retry policy for deterministic tests.
fn retry_policy(max_attempts: usize) -> RetryPolicy {
    RetryPolicy::default()
        .with_max_attempts(max_attempts)
        .with_base_delay(Duration::ZERO)
        .with_max_delay(Duration::ZERO)
        .with_jitter(false)
        .with_retry_budget_percent(100.0)
}

#[tokio::test]
async fn retry_recovers_after_a_transient_connect_failure() {
    let fake = Arc::new(
        FakeHttp::new(vec![ok(br#"{"decision":"allow"}"#)])
            .with_failures(vec![HttpClientError::Connect("reset".into())]),
    );
    let clock = Arc::new(TestClock::from_unix(1_700_000_000));
    let client = client(
        config().with_retry_policy(Some(retry_policy(3))),
        &fake,
        &clock,
    );

    let decision = client
        .check(&check("alice", "orders.read"))
        .await
        .expect("recovered after the transient failure");
    assert_eq!(decision, AccessDecision::Allow);
    assert_eq!(fake.calls(), 2, "one transient retry, then a success");
}

#[tokio::test]
async fn retry_recovers_after_a_retryable_status() {
    let retryable_503 = OutboundResponse::from_bytes(
        503,
        vec![("content-type".into(), "application/json".into())],
        Bytes::from_static(br#"{"decision":"deny"}"#),
    )
    .expect("valid response");
    let fake = Arc::new(FakeHttp::new(vec![
        retryable_503,
        ok(br#"{"decision":"allow"}"#),
    ]));
    let clock = Arc::new(TestClock::from_unix(1_700_000_000));
    let client = client(
        config().with_retry_policy(Some(retry_policy(3))),
        &fake,
        &clock,
    );

    let decision = client
        .check(&check("alice", "orders.read"))
        .await
        .expect("recovered after the 503");
    assert_eq!(decision, AccessDecision::Allow);
    assert_eq!(fake.calls(), 2);
}

#[tokio::test]
async fn retry_honors_a_429_retry_after_hint() {
    let rate_limited = OutboundResponse::from_bytes(
        429,
        vec![
            ("content-type".into(), "application/json".into()),
            ("retry-after".into(), "0".into()),
        ],
        Bytes::from_static(br#"{"decision":"deny"}"#),
    )
    .expect("valid response");
    let fake = Arc::new(FakeHttp::new(vec![
        rate_limited,
        ok(br#"{"decision":"allow"}"#),
    ]));
    let clock = Arc::new(TestClock::from_unix(1_700_000_000));
    let client = client(
        config().with_retry_policy(Some(retry_policy(3))),
        &fake,
        &clock,
    );

    let decision = client
        .check(&check("alice", "orders.read"))
        .await
        .expect("recovered after the 429");
    assert_eq!(decision, AccessDecision::Allow);
    assert_eq!(
        fake.calls(),
        2,
        "a 429 carries a retryable Retry-After hint"
    );
}

#[tokio::test]
async fn retry_exhausts_the_attempt_cap_and_fails_closed() {
    let fake = Arc::new(FakeHttp::new(Vec::new()).with_failures(vec![
        HttpClientError::Timeout(Duration::from_millis(1)),
        HttpClientError::Timeout(Duration::from_millis(1)),
    ]));
    let clock = Arc::new(TestClock::from_unix(1_700_000_000));
    let client = client(
        config().with_retry_policy(Some(retry_policy(2))),
        &fake,
        &clock,
    );

    let error = client
        .check(&check("alice", "orders.read"))
        .await
        .expect_err("repeated timeouts fail closed");
    assert_eq!(error.status_code(), 503);
    assert_eq!(fake.calls(), 2, "the attempt cap is the only bound left");
}

#[tokio::test]
async fn zero_budget_retries_nothing() {
    let policy = retry_policy(3).with_retry_budget_percent(0.0);
    let fake = Arc::new(
        FakeHttp::new(Vec::new()).with_failures(vec![HttpClientError::Connect("reset".into())]),
    );
    let clock = Arc::new(TestClock::from_unix(1_700_000_000));
    let client = client(config().with_retry_policy(Some(policy)), &fake, &clock);

    let error = client
        .check(&check("alice", "orders.read"))
        .await
        .expect_err("a 0% budget funds no retry");
    assert_eq!(error.status_code(), 503);
    assert_eq!(
        fake.calls(),
        1,
        "budget exhaustion blocks the second attempt"
    );
}

#[tokio::test]
async fn non_retryable_status_is_not_retried() {
    let forbidden = OutboundResponse::from_bytes(
        403,
        vec![("content-type".into(), "application/json".into())],
        Bytes::from_static(br#"{"decision":"deny"}"#),
    )
    .expect("valid response");
    let fake = Arc::new(FakeHttp::new(vec![forbidden]));
    let clock = Arc::new(TestClock::from_unix(1_700_000_000));
    let client = client(
        config().with_retry_policy(Some(retry_policy(3))),
        &fake,
        &clock,
    );

    let error = client
        .check(&check("alice", "orders.read"))
        .await
        .expect_err("a 403 is not retried");
    assert_eq!(error.status_code(), 503);
    assert_eq!(
        fake.calls(),
        1,
        "an authorization rejection must not be retried"
    );
}

#[tokio::test]
async fn unreachable_secret_is_not_retried() {
    let store = Arc::new(FakeSecretStore(Mutex::new(HashMap::new())));
    let config = config()
        .with_secret_bearer("pdp-token", store)
        .with_retry_policy(Some(retry_policy(3)));
    let fake = Arc::new(FakeHttp::new(Vec::new()));
    let clock = Arc::new(TestClock::from_unix(1_700_000_000));
    let client = client(config, &fake, &clock);

    let error = client
        .check(&check("alice", "orders.read"))
        .await
        .expect_err("an unresolvable credential fails closed");
    assert_eq!(error.status_code(), 503);
    assert_eq!(
        fake.calls(),
        0,
        "a secret failure never reaches the network"
    );
}
