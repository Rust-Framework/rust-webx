//! Stripe health-probe mock HTTP contract.
//!
//! The probe calls a read-only balance endpoint with the account's bearer
//! credential; 2xx → healthy, 401/403 → unhealthy with a fixed non-secret
//! note, other statuses and transport failures → `Err`. The secret key and
//! provider response bodies never appear in the result detail.

use std::time::Duration;

use webx_client::testing::{MockUpstream, RecordedRequest};
use webx_pay::{IPaymentProvider, PaymentScope, ProviderId};
use webx_pay_stripe::{StripeOptions, StripeProvider};

const SECRET_KEY: &str = "sk_test_probe_secret";

fn provider_for(base_url: &str) -> StripeProvider {
    let options = StripeOptions::new(SECRET_KEY, "")
        .with_api_base(base_url)
        .allow_private_networks(true)
        .with_timeout(Duration::from_secs(5));
    StripeProvider::new(options)
}

fn header<'a>(request: &'a RecordedRequest, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

#[tokio::test]
async fn healthy_balance_response_is_healthy() {
    let upstream = MockUpstream::start().await.expect("mock starts");
    upstream.json(200, &serde_json::json!({ "balance": 1000 }));
    let provider = provider_for(upstream.base_url());

    let probe = provider.health_probe().expect("stripe exposes a probe");
    let health = probe
        .probe(&PaymentScope::new(ProviderId::Stripe))
        .await
        .expect("probe succeeds");

    assert!(health.healthy);
    assert!(health.detail.is_none());

    let requests = upstream.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "GET");
    assert_eq!(request.path, "/v1/balance");
    assert_eq!(
        header(request, "authorization"),
        Some(format!("Bearer {SECRET_KEY}").as_str())
    );
}

#[tokio::test]
async fn unauthorized_credentials_are_unhealthy_without_leaking_the_body() {
    let upstream = MockUpstream::start().await.expect("mock starts");
    upstream.json(
        401,
        &serde_json::json!({
            "error": { "type": "invalid_request", "message": "Invalid API Key provided" }
        }),
    );
    let provider = provider_for(upstream.base_url());

    let probe = provider.health_probe().expect("stripe exposes a probe");
    let health = probe
        .probe(&PaymentScope::new(ProviderId::Stripe))
        .await
        .expect("401 is classified as unhealthy");

    assert!(!health.healthy);
    let detail = health.detail.expect("unhealthy carries a note");
    assert_eq!(detail, "stripe rejected the credentials");
    assert!(!detail.contains(SECRET_KEY));
    assert!(!detail.contains("Invalid API Key"));
}

#[tokio::test]
async fn forbidden_credentials_are_unhealthy_without_leaking_the_body() {
    let upstream = MockUpstream::start().await.expect("mock starts");
    upstream.json(
        403,
        &serde_json::json!({
            "error": { "type": "invalid_request", "message": "Forbidden: restricted key" }
        }),
    );
    let provider = provider_for(upstream.base_url());

    let probe = provider.health_probe().expect("stripe exposes a probe");
    let health = probe
        .probe(&PaymentScope::new(ProviderId::Stripe))
        .await
        .expect("403 is classified as unhealthy");

    assert!(!health.healthy);
    let detail = health.detail.expect("unhealthy carries a note");
    assert!(!detail.contains(SECRET_KEY));
    assert!(!detail.contains("Forbidden"));
}

#[tokio::test]
async fn server_error_propagates_as_error() {
    let upstream = MockUpstream::start().await.expect("mock starts");
    upstream.json(500, &serde_json::json!({ "error": { "message": "boom" } }));
    let provider = provider_for(upstream.base_url());

    let probe = provider.health_probe().expect("stripe exposes a probe");
    let error = probe
        .probe(&PaymentScope::new(ProviderId::Stripe))
        .await
        .expect_err("500 propagates as Err");
    assert!(error.retryable());
}

#[tokio::test]
async fn transport_failure_propagates_as_error() {
    let provider = provider_for("http://127.0.0.1:1");
    let probe = provider.health_probe().expect("stripe exposes a probe");
    let error = probe
        .probe(&PaymentScope::new(ProviderId::Stripe))
        .await
        .expect_err("unreachable host propagates as Err");
    assert!(matches!(error, webx_pay::PaymentError::Transport(_)));
}
