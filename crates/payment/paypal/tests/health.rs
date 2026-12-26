//! PayPal health-probe mock HTTP contract.
//!
//! The probe forces a fresh OAuth2 token request with the account's Basic
//! credentials; 200 → healthy, 401/403 → unhealthy with a fixed non-secret
//! note, other statuses and transport failures → `Err`. The client secret and
//! issued token never appear in the result detail.

use std::time::Duration;

use webx_client::testing::{MockUpstream, RecordedRequest};
use webx_pay::{IPaymentProvider, PaymentScope, ProviderId};
use webx_pay_paypal::{PayPalOptions, PayPalProvider};

const CLIENT_SECRET: &str = "probe-secret-value";

fn provider_for(base_url: &str) -> PayPalProvider {
    PayPalProvider::new(
        PayPalOptions::new("probe-client", CLIENT_SECRET, "")
            .with_api_base(base_url)
            .allow_private_networks(true)
            .with_timeout(Duration::from_secs(5)),
    )
}

fn header<'a>(request: &'a RecordedRequest, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn token_response() -> serde_json::Value {
    serde_json::json!({
        "scope": "https://uri.paypal.com/services/payments",
        "access_token": "A21AA-probe-token",
        "token_type": "Bearer",
        "expires_in": 32400
    })
}

#[tokio::test]
async fn token_success_is_healthy() {
    let upstream = MockUpstream::start().await.expect("mock starts");
    upstream.json(200, &token_response());
    let provider = provider_for(upstream.base_url());

    let probe = provider.health_probe().expect("paypal exposes a probe");
    let health = probe
        .probe(&PaymentScope::new(ProviderId::PayPal))
        .await
        .expect("probe succeeds");

    assert!(health.healthy);
    assert!(health.detail.is_none());

    let requests = upstream.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/oauth2/token");
    let authorization = header(request, "authorization").expect("basic auth is sent");
    assert!(authorization.starts_with("Basic "));
    assert!(!authorization.contains(CLIENT_SECRET));
    assert_eq!(
        String::from_utf8_lossy(&request.body),
        "grant_type=client_credentials"
    );
}

#[tokio::test]
async fn unauthorized_credentials_are_unhealthy_without_leaking_the_body() {
    let upstream = MockUpstream::start().await.expect("mock starts");
    upstream.json(
        401,
        &serde_json::json!({
            "error": "invalid_client",
            "error_description": "Client authentication failed"
        }),
    );
    let provider = provider_for(upstream.base_url());

    let probe = provider.health_probe().expect("paypal exposes a probe");
    let health = probe
        .probe(&PaymentScope::new(ProviderId::PayPal))
        .await
        .expect("401 is classified as unhealthy");

    assert!(!health.healthy);
    let detail = health.detail.expect("unhealthy carries a note");
    assert_eq!(detail, "paypal rejected the credentials");
    assert!(!detail.contains(CLIENT_SECRET));
    assert!(!detail.contains("Client authentication failed"));
}

#[tokio::test]
async fn forbidden_credentials_are_unhealthy_without_leaking_the_body() {
    let upstream = MockUpstream::start().await.expect("mock starts");
    upstream.json(
        403,
        &serde_json::json!({
            "error": "invalid_client",
            "error_description": "Forbidden: app credentials are disabled"
        }),
    );
    let provider = provider_for(upstream.base_url());

    let probe = provider.health_probe().expect("paypal exposes a probe");
    let health = probe
        .probe(&PaymentScope::new(ProviderId::PayPal))
        .await
        .expect("403 is classified as unhealthy");

    assert!(!health.healthy);
    let detail = health.detail.expect("unhealthy carries a note");
    assert!(!detail.contains(CLIENT_SECRET));
    assert!(!detail.contains("Forbidden"));
}

#[tokio::test]
async fn server_error_propagates_as_error() {
    let upstream = MockUpstream::start().await.expect("mock starts");
    upstream.json(500, &serde_json::json!({ "error": "internal" }));
    let provider = provider_for(upstream.base_url());

    let probe = provider.health_probe().expect("paypal exposes a probe");
    let error = probe
        .probe(&PaymentScope::new(ProviderId::PayPal))
        .await
        .expect_err("500 propagates as Err");
    assert!(error.retryable());
}

#[tokio::test]
async fn transport_failure_propagates_as_error() {
    let provider = provider_for("http://127.0.0.1:1");
    let probe = provider.health_probe().expect("paypal exposes a probe");
    let error = probe
        .probe(&PaymentScope::new(ProviderId::PayPal))
        .await
        .expect_err("unreachable host propagates as Err");
    assert!(matches!(error, webx_pay::PaymentError::Transport(_)));
}
