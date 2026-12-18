//! Outbound service-token wrapper tests: bearer attachment, fail-closed token
//! acquisition, and the single `401 invalid_token` refresh retry under the
//! idempotency gate.
//!
//! Both fakes implement the port traits — no socket is opened. The inner fake
//! queues scripted responses and records every bearer header it saw; the
//! credentials fake counts token calls and invalidations.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::stream;
use webx_client::{
    HttpClientError, IHttpClient, Idempotency, OutboundRequest, OutboundResponse,
    ServiceTokenHttpClient,
};
use webx_core::error::Error;
use webx_core::security::{IClientCredentials, ServiceToken};

// ---------------------------------------------------------------- fakes

struct RecordedRequest {
    authorization: Option<String>,
}

struct FakeHttp {
    responses: Mutex<VecDeque<OutboundResponse>>,
    requests: Mutex<Vec<RecordedRequest>>,
    calls: AtomicUsize,
}

impl FakeHttp {
    fn new(responses: Vec<OutboundResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn bearer(&self) -> Vec<Option<String>> {
        self.requests
            .lock()
            .expect("requests lock")
            .iter()
            .map(|record| record.authorization.clone())
            .collect()
    }
}

#[async_trait]
impl IHttpClient for FakeHttp {
    fn name(&self) -> &str {
        "fake"
    }

    async fn execute(&self, request: OutboundRequest) -> Result<OutboundResponse, HttpClientError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let authorization = request
            .headers()
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            .map(|(_, value)| value.clone());
        self.requests
            .lock()
            .expect("requests lock")
            .push(RecordedRequest { authorization });
        let response = self
            .responses
            .lock()
            .expect("responses lock")
            .pop_front()
            .expect("a scripted response is queued");
        Ok(response)
    }
}

struct FakeCredentials {
    tokens: Mutex<VecDeque<ServiceToken>>,
    token_calls: AtomicUsize,
    invalidate_calls: AtomicUsize,
    fail: bool,
}

impl FakeCredentials {
    fn new(tokens: Vec<ServiceToken>) -> Self {
        Self {
            tokens: Mutex::new(tokens.into()),
            token_calls: AtomicUsize::new(0),
            invalidate_calls: AtomicUsize::new(0),
            fail: false,
        }
    }

    fn failing() -> Self {
        Self {
            tokens: Mutex::new(VecDeque::new()),
            token_calls: AtomicUsize::new(0),
            invalidate_calls: AtomicUsize::new(0),
            fail: true,
        }
    }

    fn token_calls(&self) -> usize {
        self.token_calls.load(Ordering::SeqCst)
    }

    fn invalidate_calls(&self) -> usize {
        self.invalidate_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl IClientCredentials for FakeCredentials {
    async fn token(&self, _scope: &[&str]) -> Result<ServiceToken, Error> {
        self.token_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(Error::unavailable("token endpoint is down"));
        }
        let token = self
            .tokens
            .lock()
            .expect("tokens lock")
            .pop_front()
            .expect("a scripted token is queued");
        Ok(token)
    }

    async fn invalidate(&self) {
        self.invalidate_calls.fetch_add(1, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------- helpers

fn token(access_token: &str) -> ServiceToken {
    ServiceToken {
        access_token: access_token.to_string(),
        expires_at_unix_secs: 1_700_003_600,
        scope: String::new(),
    }
}

fn ok() -> OutboundResponse {
    OutboundResponse::from_bytes(200, Vec::new(), Bytes::from_static(b"ok"))
        .expect("response builds")
}

fn unauthorized(headers: Vec<(&str, &str)>, body: &str) -> OutboundResponse {
    OutboundResponse::from_bytes(
        401,
        headers
            .into_iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
        Bytes::copy_from_slice(body.as_bytes()),
    )
    .expect("response builds")
}

fn invalid_token_www_authenticate() -> OutboundResponse {
    unauthorized(
        vec![(
            "www-authenticate",
            "Bearer realm=\"https://idp\", error=\"invalid_token\"",
        )],
        "",
    )
}

fn insufficient_scope() -> OutboundResponse {
    unauthorized(
        vec![("www-authenticate", "Bearer error=\"insufficient_scope\"")],
        "",
    )
}

fn invalid_token_problem_json() -> OutboundResponse {
    unauthorized(
        vec![("content-type", "application/json")],
        r#"{"error":"invalid_token","error_description":"expired"}"#,
    )
}

fn wrapper(http: Arc<FakeHttp>, credentials: Arc<FakeCredentials>) -> ServiceTokenHttpClient {
    ServiceTokenHttpClient::new(
        http as Arc<dyn IHttpClient>,
        credentials as Arc<dyn IClientCredentials>,
    )
}

// ---------------------------------------------------------------------- tests

#[tokio::test]
async fn attaches_the_bearer_token_on_a_successful_call() {
    let http = Arc::new(FakeHttp::new(vec![ok()]));
    let credentials = Arc::new(FakeCredentials::new(vec![token("tok-a")]));
    let client = wrapper(http.clone(), credentials.clone());

    let response = client
        .execute(OutboundRequest::get("/orders"))
        .await
        .expect("request succeeds");
    assert_eq!(response.status, 200);

    assert_eq!(http.calls(), 1, "the inner client is called once");
    assert_eq!(credentials.token_calls(), 1, "one token is minted");
    assert_eq!(
        http.bearer(),
        vec![Some("Bearer tok-a".to_string())],
        "the bearer header replaces any earlier value"
    );
    assert_eq!(credentials.invalidate_calls(), 0);
}

#[tokio::test]
async fn refreshes_once_on_invalid_token_when_idempotent() {
    let http = Arc::new(FakeHttp::new(vec![invalid_token_www_authenticate(), ok()]));
    let credentials = Arc::new(FakeCredentials::new(vec![token("tok-a"), token("tok-b")]));
    let client = wrapper(http.clone(), credentials.clone());

    let response = client
        .execute(OutboundRequest::get("/orders").idempotency(Idempotency::Safe))
        .await
        .expect("retry succeeds");
    assert_eq!(response.status, 200);

    assert_eq!(http.calls(), 2, "the request is sent twice");
    assert_eq!(
        credentials.token_calls(),
        2,
        "initial token plus one refresh"
    );
    assert_eq!(
        credentials.invalidate_calls(),
        1,
        "the rejected token is dropped"
    );
    assert_eq!(
        http.bearer(),
        vec![
            Some("Bearer tok-a".to_string()),
            Some("Bearer tok-b".to_string()),
        ],
        "the retry carries the fresh token"
    );
}

#[tokio::test]
async fn does_not_refresh_an_unsafe_request() {
    let http = Arc::new(FakeHttp::new(vec![invalid_token_www_authenticate()]));
    let credentials = Arc::new(FakeCredentials::new(vec![token("tok-a")]));
    let client = wrapper(http.clone(), credentials.clone());

    let response = client
        .execute(OutboundRequest::post("/orders").idempotency(Idempotency::Unsafe))
        .await
        .expect("the 401 is passed through");
    assert_eq!(response.status, 401);

    assert_eq!(http.calls(), 1, "no retry for an unsafe request");
    assert_eq!(credentials.token_calls(), 1);
    assert_eq!(
        credentials.invalidate_calls(),
        0,
        "no refresh for an unsafe request"
    );
}

#[tokio::test]
async fn does_not_retry_a_streaming_body_even_when_idempotent() {
    let http = Arc::new(FakeHttp::new(vec![invalid_token_www_authenticate()]));
    let credentials = Arc::new(FakeCredentials::new(vec![token("tok-a")]));
    let client = wrapper(http.clone(), credentials.clone());
    let chunks = stream::iter(vec![Ok::<Bytes, HttpClientError>(Bytes::from_static(
        b"{}",
    ))]);
    let request = OutboundRequest::post("/orders")
        .idempotency(Idempotency::Safe)
        .body_stream(chunks);

    let response = client.execute(request).await.expect("401 passes through");
    assert_eq!(response.status, 401);
    assert_eq!(http.calls(), 1, "a single-use stream is never replayed");
    assert_eq!(credentials.invalidate_calls(), 0);
}

#[tokio::test]
async fn does_not_refresh_for_a_non_invalid_token_401() {
    let http = Arc::new(FakeHttp::new(vec![insufficient_scope()]));
    let credentials = Arc::new(FakeCredentials::new(vec![token("tok-a")]));
    let client = wrapper(http.clone(), credentials.clone());

    let response = client
        .execute(OutboundRequest::get("/orders").idempotency(Idempotency::Safe))
        .await
        .expect("the 401 is passed through");
    assert_eq!(response.status, 401);

    assert_eq!(http.calls(), 1, "other 401s are not refreshed");
    assert_eq!(credentials.invalidate_calls(), 0);
}

#[tokio::test]
async fn does_not_retry_more_than_once() {
    let http = Arc::new(FakeHttp::new(vec![
        invalid_token_www_authenticate(),
        invalid_token_www_authenticate(),
    ]));
    let credentials = Arc::new(FakeCredentials::new(vec![token("tok-a"), token("tok-b")]));
    let client = wrapper(http.clone(), credentials.clone());

    let response = client
        .execute(OutboundRequest::get("/orders").idempotency(Idempotency::Safe))
        .await
        .expect("the second 401 is returned");
    assert_eq!(response.status, 401);

    assert_eq!(http.calls(), 2, "at most one refresh retry");
    assert_eq!(credentials.token_calls(), 2, "one refresh only");
    assert_eq!(credentials.invalidate_calls(), 1);
}

#[tokio::test]
async fn refreshes_from_a_problem_json_invalid_token_body() {
    let http = Arc::new(FakeHttp::new(vec![invalid_token_problem_json(), ok()]));
    let credentials = Arc::new(FakeCredentials::new(vec![token("tok-a"), token("tok-b")]));
    let client = wrapper(http.clone(), credentials.clone());

    let response = client
        .execute(OutboundRequest::get("/orders").idempotency(Idempotency::Key("id-1".into())))
        .await
        .expect("retry succeeds");
    assert_eq!(response.status, 200);

    assert_eq!(http.calls(), 2);
    assert_eq!(credentials.token_calls(), 2);
    assert_eq!(credentials.invalidate_calls(), 1);
}

#[tokio::test]
async fn fails_closed_when_the_token_cannot_be_obtained() {
    let http = Arc::new(FakeHttp::new(vec![ok()]));
    let credentials = Arc::new(FakeCredentials::failing());
    let client = wrapper(http.clone(), credentials.clone());

    let error = client
        .execute(OutboundRequest::get("/orders"))
        .await
        .expect_err("a token failure is an error");
    assert!(matches!(error, HttpClientError::Protocol(_)));
    assert_eq!(http.calls(), 0, "the request is never sent without a token");
    assert_eq!(credentials.token_calls(), 1);
}

#[tokio::test]
async fn the_inherent_method_returns_the_core_error_classification() {
    let http = Arc::new(FakeHttp::new(vec![ok()]));
    let credentials = Arc::new(FakeCredentials::failing());
    let client = wrapper(http.clone(), credentials.clone());

    let error = client
        .execute_authenticated(OutboundRequest::get("/orders"))
        .await
        .expect_err("the core error propagates");
    assert_eq!(error.status_code(), 503);
    assert!(error.public_detail().is_some());
}
