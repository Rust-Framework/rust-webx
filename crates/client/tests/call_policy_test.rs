//! Outbound call policy tests against a real hyper HTTP/1.1 server:
//! bounded retry, idempotency gate, problem+json mapping, budget, bulkhead,
//! breaker and metrics.

use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Request, Response};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use webx_client::{
    CallError, CallPolicy, HttpClient, HttpClientOptions, IHttpClient, Idempotency,
    PolicyHttpClient, TransportErrorKind,
};
use webx_core::metrics::{IMeter, MemoryMeter};
use webx_core::resilience::CircuitBreakerPolicy;
use webx_core::time::RequestBudget;

type TestBody = UnsyncBoxBody<Bytes, Infallible>;

fn full(body: impl Into<Bytes>) -> TestBody {
    Full::new(body.into())
        .map_err(|never| match never {})
        .boxed_unsync()
}

#[derive(Debug, Clone)]
struct Seen {
    attempt: String,
    deadline: String,
    idempotency_key: String,
}

#[derive(Default)]
struct State {
    flaky_calls: AtomicUsize,
    status_calls: AtomicUsize,
    slow_calls: AtomicUsize,
    problem_true_calls: AtomicUsize,
    seen: Mutex<Vec<Seen>>,
}

impl State {
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("seen lock").clone()
    }
}

async fn handle(
    req: Request<Incoming>,
    state: Arc<State>,
) -> Result<Response<TestBody>, Infallible> {
    let path = req.uri().path().to_string();
    let header = |name: &str| {
        req.headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string()
    };
    state.seen.lock().expect("seen lock").push(Seen {
        attempt: header("x-webx-attempt"),
        deadline: header("x-webx-deadline-ms"),
        idempotency_key: header("idempotency-key"),
    });

    match path.as_str() {
        "/ok" => Ok(Response::builder()
            .status(200)
            .body(full(Bytes::from_static(b"ok")))
            .expect("response builds")),
        "/flaky" => {
            let call = state.flaky_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call <= 2 {
                Ok(Response::builder()
                    .status(503)
                    .header("retry-after", "0")
                    .body(full(Bytes::from_static(b"busy")))
                    .expect("response builds"))
            } else {
                Ok(Response::builder()
                    .status(200)
                    .body(full(format!("served-{call}")))
                    .expect("response builds"))
            }
        }
        "/status503" => {
            state.status_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Response::builder()
                .status(503)
                .body(full(Bytes::from_static(b"down")))
                .expect("response builds"))
        }
        "/retry_after_big" => {
            state.status_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Response::builder()
                .status(429)
                .header("retry-after", "3600")
                .body(full(Bytes::from_static(b"slow down")))
                .expect("response builds"))
        }
        "/teapot" => Ok(Response::builder()
            .status(418)
            .body(full(Bytes::from_static(b"brew")))
            .expect("response builds")),
        "/stream503" => {
            state.status_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Response::builder()
                .status(503)
                .body(full(Bytes::from_static(b"down")))
                .expect("response builds"))
        }
        "/problem503_false" => {
            state.status_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Response::builder()
                .status(503)
                .header("content-type", "application/problem+json")
                .body(full(Bytes::from_static(br#"{"retryable":false}"#)))
                .expect("response builds"))
        }
        "/problem503_true" => {
            let call = state.problem_true_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call <= 2 {
                Ok(Response::builder()
                    .status(503)
                    .header("content-type", "application/problem+json")
                    .body(full(Bytes::from_static(br#"{"retryable":true}"#)))
                    .expect("response builds"))
            } else {
                Ok(Response::builder()
                    .status(200)
                    .body(full(format!("served-{call}")))
                    .expect("response builds"))
            }
        }
        "/problem" => Ok(Response::builder()
            .status(409)
            .header("content-type", "application/problem+json")
            .body(full(Bytes::from_static(
                br#"{"title":"Conflict","status":409,"code":"stale_version","retryable":false,"traceId":"trace-abc"}"#,
            )))
            .expect("response builds")),
        "/slow" => {
            state.slow_calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(300)).await;
            Ok(Response::builder()
                .status(200)
                .body(full(Bytes::from_static(b"late")))
                .expect("response builds"))
        }
        _ => Ok(Response::builder()
            .status(404)
            .body(full(Bytes::from_static(b"missing")))
            .expect("response builds")),
    }
}

async fn spawn_app() -> (String, Arc<State>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test port");
    let addr = listener.local_addr().expect("local addr");
    let state = Arc::new(State::default());
    let state_for_server = Arc::clone(&state);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let state = Arc::clone(&state_for_server);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let service = service_fn(move |req| {
                    let state = Arc::clone(&state);
                    async move { handle(req, state).await }
                });
                let _ = http1::Builder::new().serve_connection(io, service).await;
            });
        }
    });
    (format!("http://{addr}"), state)
}

fn http_client(base: impl Into<String>) -> HttpClient {
    HttpClient::new(
        "svc",
        HttpClientOptions {
            base_url: base.into(),
            ..HttpClientOptions::default()
        },
    )
    .expect("client builds")
}

fn retrying_policy(attempts: u32) -> CallPolicy {
    let mut policy = CallPolicy::new();
    policy.retry = policy
        .retry
        .with_max_attempts(attempts as usize)
        .with_base_delay(Duration::from_millis(1))
        .with_max_delay(Duration::from_millis(2))
        .with_jitter(false)
        .with_retry_budget_percent(100.0);
    policy
}

#[tokio::test]
async fn retries_retryable_status_for_safe_requests_and_bounds_attempts() {
    let (base, state) = spawn_app().await;
    let client = PolicyHttpClient::new(http_client(base), retrying_policy(3));

    let response = client
        .call(
            webx_client::OutboundRequest::get("/flaky")
                .idempotency(Idempotency::Safe)
                .budget(RequestBudget::after(Duration::from_secs(2))),
        )
        .await
        .expect("third attempt succeeds");
    assert_eq!(response.status, 200);
    let body = response.body.collect(1024).await.expect("body collects");
    assert_eq!(&body[..], b"served-3");
    assert_eq!(state.flaky_calls.load(Ordering::SeqCst), 3);

    let seen = state.seen();
    let attempts: Vec<_> = seen.iter().map(|entry| entry.attempt.as_str()).collect();
    assert_eq!(attempts, vec!["1", "2", "3"]);
    assert!(
        seen.iter().all(|entry| !entry.deadline.is_empty()),
        "every attempt propagates the remaining budget"
    );
}

#[tokio::test]
async fn unsafe_requests_are_never_retried() {
    let (base, state) = spawn_app().await;
    let client = PolicyHttpClient::new(http_client(base), retrying_policy(3));

    // `IHttpClient::execute` keeps the historical non-2xx-is-Ok convention.
    let response = client
        .execute(webx_client::OutboundRequest::get("/flaky"))
        .await
        .expect("non-2xx is a normal response");
    assert_eq!(response.status, 503);
    assert_eq!(state.flaky_calls.load(Ordering::SeqCst), 1);

    // `call()` maps it to a rich CallError with the same single attempt.
    let error = client
        .call(webx_client::OutboundRequest::get("/flaky"))
        .await
        .expect_err("still 503 after one attempt");
    assert!(matches!(
        error,
        CallError::Status {
            status: 503,
            retryable: true,
            ..
        }
    ));
    assert_eq!(state.flaky_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn keyed_idempotency_allows_retry_and_sends_the_key() {
    let (base, state) = spawn_app().await;
    let client = PolicyHttpClient::new(http_client(base), retrying_policy(3));

    let response = client
        .call(
            webx_client::OutboundRequest::post("/flaky")
                .json(&serde_json::json!({"n": 1}))
                .expect("json serializes")
                .idempotency(Idempotency::Key("order-42".into())),
        )
        .await
        .expect("retried to success");
    assert_eq!(response.status, 200);
    let seen = state.seen();
    assert_eq!(seen.len(), 3);
    assert!(
        seen.iter().all(|entry| entry.idempotency_key == "order-42"),
        "the same idempotency key must accompany every retry"
    );
}

#[tokio::test]
async fn problem_json_maps_to_call_error_and_shared_error_preserving_fields() {
    let (base, _) = spawn_app().await;
    let client = PolicyHttpClient::new(http_client(base), retrying_policy(1));

    let error = client
        .call(webx_client::OutboundRequest::get("/problem"))
        .await
        .expect_err("409 is an error for call()");
    assert_eq!(
        error,
        CallError::Status {
            status: 409,
            code: "stale_version".into(),
            retryable: false,
            trace_id: Some("trace-abc".into()),
        }
    );

    let mapped: webx_core::error::Error = error.into();
    assert_eq!(mapped.status_code(), 409);
    assert_eq!(mapped.code(), "stale_version");
    assert!(!mapped.retryable());
    assert_eq!(
        mapped
            .extensions()
            .get("traceId")
            .and_then(|value| value.as_str()),
        Some("trace-abc")
    );
}

#[tokio::test]
async fn expired_budget_fails_before_sending() {
    let (base, state) = spawn_app().await;
    let client = PolicyHttpClient::new(http_client(base), retrying_policy(3));

    let error = client
        .call(webx_client::OutboundRequest::get("/ok").budget(RequestBudget::after(Duration::ZERO)))
        .await
        .expect_err("expired budget cannot start a call");
    assert_eq!(error, CallError::BudgetExhausted);
    assert_eq!(state.seen().len(), 0, "no request reaches the upstream");
}

#[tokio::test]
async fn budget_caps_a_slow_upstream_and_reports_timeout() {
    let (base, _) = spawn_app().await;
    let client = PolicyHttpClient::new(http_client(base), retrying_policy(1));

    let started = Instant::now();
    let error = client
        .call(
            webx_client::OutboundRequest::get("/slow")
                .idempotency(Idempotency::Safe)
                .budget(RequestBudget::after(Duration::from_millis(60))),
        )
        .await
        .expect_err("the 60ms budget fires before the 300ms response");
    assert!(matches!(
        error,
        CallError::Transport {
            kind: TransportErrorKind::Timeout,
            ..
        }
    ));
    assert!(
        started.elapsed() < Duration::from_millis(250),
        "the call must not wait for the upstream timeout"
    );
}

#[tokio::test]
async fn bulkhead_rejects_excess_concurrency_immediately() {
    let (base, state) = spawn_app().await;
    let mut policy = retrying_policy(1);
    policy.bulkhead.max_in_flight = 1;
    let client = Arc::new(PolicyHttpClient::new(http_client(base), policy));

    let first = {
        let client = Arc::clone(&client);
        tokio::spawn(async move {
            client
                .call(webx_client::OutboundRequest::get("/slow"))
                .await
        })
    };
    // Wait until the first request is in flight.
    for _ in 0..50 {
        if state.slow_calls.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let started = Instant::now();
    let error = client
        .call(webx_client::OutboundRequest::get("/ok"))
        .await
        .expect_err("bulkhead is full");
    assert_eq!(error, CallError::Overloaded { retry_after_ms: 0 });
    assert!(started.elapsed() < Duration::from_millis(50));
    let first = first.await.expect("join");
    assert!(first.is_ok());
}

#[tokio::test]
async fn breaker_opens_after_consecutive_failures_and_fails_fast() {
    let (base, state) = spawn_app().await;
    let mut policy = retrying_policy(1);
    policy.breaker = CircuitBreakerPolicy {
        consecutive_failures: 2,
        min_requests: 0,
        open_for: Duration::from_secs(60),
        half_open_probes: 1,
        ..CircuitBreakerPolicy::default()
    };
    let client = PolicyHttpClient::new(http_client(base), policy);

    for _ in 0..2 {
        let error = client
            .call(webx_client::OutboundRequest::get("/status503"))
            .await
            .expect_err("503");
        assert!(matches!(error, CallError::Status { status: 503, .. }));
    }
    assert_eq!(state.status_calls.load(Ordering::SeqCst), 2);

    let error = client
        .call(webx_client::OutboundRequest::get("/status503"))
        .await
        .expect_err("circuit is open");
    assert!(matches!(error, CallError::Overloaded { .. }));
    assert_eq!(
        state.status_calls.load(Ordering::SeqCst),
        2,
        "open circuit must not hit the upstream"
    );
}

#[tokio::test]
async fn metrics_record_outcome_attempts_duration_and_gauges() {
    let (base, _) = spawn_app().await;
    let meter = Arc::new(MemoryMeter::new());
    let dyn_meter: Arc<dyn IMeter> = meter.clone();
    let client = PolicyHttpClient::new(http_client(base), retrying_policy(3)).with_meter(dyn_meter);

    let response = client
        .execute(webx_client::OutboundRequest::get("/ok"))
        .await
        .expect("ok");
    assert_eq!(response.status, 200);

    assert_eq!(
        meter.counter_value(
            "webx_client_calls_total",
            &[("client", "svc"), ("outcome", "ok")]
        ),
        1
    );
    assert_eq!(
        meter
            .histogram_values("webx_client_attempts_per_call", &[("client", "svc")])
            .len(),
        1
    );
    assert!(meter.histogram_values("webx_client_duration_seconds", &[("client", "svc")])[0] >= 0.0);
    assert_eq!(
        meter.gauge_value("webx_client_breaker_state", &[("client", "svc")]),
        0.0
    );
    assert_eq!(
        meter.gauge_value("webx_client_inflight", &[("client", "svc")]),
        0.0
    );
    assert_eq!(
        meter.gauge_value("webx_client_retry_budget_remaining", &[("client", "svc")]),
        10.0,
        "100% retry budget starts with its full ten-token burst"
    );
}

#[tokio::test]
async fn oversized_retry_after_is_clamped_to_the_backoff_cap() {
    let (base, state) = spawn_app().await;
    let mut policy = retrying_policy(2);
    policy.retry = policy
        .retry
        .with_base_delay(Duration::from_millis(1))
        .with_max_delay(Duration::from_millis(2));
    let client = PolicyHttpClient::new(http_client(base), policy);

    let started = Instant::now();
    let error = client
        .call(webx_client::OutboundRequest::get("/retry_after_big").idempotency(Idempotency::Safe))
        .await
        .expect_err("429 after the single bounded retry");
    assert!(matches!(error, CallError::Status { status: 429, .. }));
    // The upstream hints one hour; the clamp must keep the wait at ~2 ms.
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "an oversized Retry-After must not sleep for the hinted hour"
    );
    assert_eq!(
        state.status_calls.load(Ordering::SeqCst),
        2,
        "one bounded retry still happened"
    );
}

#[tokio::test]
async fn non_retryable_4xx_is_not_retried() {
    let (base, state) = spawn_app().await;
    let client = PolicyHttpClient::new(http_client(base), retrying_policy(3));

    let error = client
        .call(webx_client::OutboundRequest::get("/teapot"))
        .await
        .expect_err("418 maps to an error");
    assert!(matches!(
        error,
        CallError::Status {
            status: 418,
            retryable: false,
            ..
        }
    ));
    assert_eq!(state.seen().len(), 1, "418 is not retried");
}

#[tokio::test]
async fn explicit_retryable_false_suppresses_the_retry() {
    let (base, state) = spawn_app().await;
    let client = PolicyHttpClient::new(http_client(base), retrying_policy(3));

    let error = client
        .call(webx_client::OutboundRequest::get("/problem503_false").idempotency(Idempotency::Safe))
        .await
        .expect_err("503 marked non-retryable");
    assert!(matches!(
        error,
        CallError::Status {
            status: 503,
            retryable: false,
            ..
        }
    ));
    assert_eq!(
        state.status_calls.load(Ordering::SeqCst),
        1,
        "explicit false means no retry"
    );
}

#[tokio::test]
async fn explicit_retryable_true_keeps_the_retry_path() {
    let (base, state) = spawn_app().await;
    let client = PolicyHttpClient::new(http_client(base), retrying_policy(3));

    let response = client
        .call(webx_client::OutboundRequest::get("/problem503_true").idempotency(Idempotency::Safe))
        .await
        .expect("retried to success");
    assert_eq!(response.status, 200);
    let body = response.body.collect(1024).await.expect("body collects");
    assert_eq!(&body[..], b"served-3");
    assert_eq!(state.problem_true_calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn streaming_body_is_not_retried() {
    let (base, state) = spawn_app().await;
    let client = PolicyHttpClient::new(http_client(base), retrying_policy(3));

    let stream = futures_util::stream::once(async {
        Ok::<Bytes, webx_client::HttpClientError>(Bytes::from_static(b"{}"))
    });
    let request = webx_client::OutboundRequest::post("/stream503")
        .body_stream(stream)
        .idempotency(Idempotency::Safe);

    let error = client.call(request).await.expect_err("503 once");
    assert!(matches!(error, CallError::Status { status: 503, .. }));
    assert_eq!(
        state.status_calls.load(Ordering::SeqCst),
        1,
        "a non-replayable streamed body must not be retried"
    );
}
