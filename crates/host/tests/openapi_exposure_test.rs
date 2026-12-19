//! 2.13.0 — OpenAPI exposure modes (`OpenApiExposure`).
//!
//! * `Development` (default): mounted only in `AppMode::Development` (2.12 behaviour).
//! * `Internal`: mounted in every mode, authenticated principals only (401 otherwise).
//! * `Off`: never mounted, including Development.

use std::net::TcpListener;
use std::sync::Arc;

use async_trait::async_trait;
use webx_core::auth::{IAuthenticationScheme, IClaims};
use webx_core::error::Result;
use webx_core::http::IHttpContext;
use webx_core::mode::AppMode;
use webx_host::auth_jwt::JwtClaims;
use webx_host::openapi::OpenApiExposure;
use webx_host::server::Host;

/// Test scheme: any request carrying the `x-test-auth` header authenticates.
struct HeaderScheme;

#[async_trait]
impl IAuthenticationScheme for HeaderScheme {
    fn name(&self) -> &'static str {
        "test-header"
    }

    fn matches(&self, ctx: &dyn IHttpContext) -> bool {
        ctx.request().header("x-test-auth").is_some()
    }

    async fn authenticate(&self, _ctx: &mut dyn IHttpContext) -> Result<Option<Box<dyn IClaims>>> {
        Ok(Some(Box::new(JwtClaims::new("service-client".to_string()))))
    }
}

fn find_free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

async fn spawn(port: u16, builder: webx_host::server::HostBuilder) {
    let host = builder
        .no_spa()
        .try_build()
        .unwrap_or_else(|e| panic!("host should build: {e}"));
    let addr = format!("127.0.0.1:{port}");
    tokio::spawn(async move {
        let _ = host.run_at(&addr).await;
    });
    tokio::time::sleep(tokio::time::Duration::from_millis(400)).await;
}

#[test]
fn internal_exposure_without_authentication_fails_startup() {
    let err = Host::builder()
        .mode(AppMode::Production)
        .no_spa()
        .openapi_exposure(OpenApiExposure::Internal)
        .try_build()
        .err()
        .expect("Internal exposure without authentication must fail startup");
    assert!(
        err.to_string().contains("OpenApi.Exposure=Internal"),
        "error should name the exposure mode, got: {err}"
    );
}

#[tokio::test]
async fn internal_exposure_requires_authentication_in_production() {
    let port = find_free_port();
    spawn(
        port,
        Host::builder()
            .mode(AppMode::Production)
            .openapi_exposure(OpenApiExposure::Internal)
            .add_authentication_scheme(Arc::new(HeaderScheme)),
    )
    .await;

    let client = reqwest::Client::new();

    // Anonymous → 401 invalid_token with a Bearer challenge.
    let anon = client
        .get(format!("http://127.0.0.1:{port}/api/openapi.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(anon.status().as_u16(), 401);
    assert_eq!(
        anon.headers().get("content-type").unwrap(),
        "application/problem+json"
    );
    let challenge = anon
        .headers()
        .get("www-authenticate")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(challenge.contains("Bearer"), "challenge: {challenge}");
    assert!(
        challenge.contains("invalid_token"),
        "challenge: {challenge}"
    );

    // The HTML UI is gated too.
    let anon_html = client
        .get(format!("http://127.0.0.1:{port}/api/openapi.html"))
        .send()
        .await
        .unwrap();
    assert_eq!(anon_html.status().as_u16(), 401);

    // Service token (authenticated principal) → the spec.
    let authed = client
        .get(format!("http://127.0.0.1:{port}/api/openapi.json"))
        .header("x-test-auth", "service-token")
        .send()
        .await
        .unwrap();
    assert_eq!(authed.status().as_u16(), 200);
    let body: serde_json::Value = authed.json().await.unwrap();
    assert!(body.get("openapi").is_some());
    assert!(body.get("paths").is_some());

    let authed_html = client
        .get(format!("http://127.0.0.1:{port}/api/openapi.html"))
        .header("x-test-auth", "service-token")
        .send()
        .await
        .unwrap();
    assert_eq!(authed_html.status().as_u16(), 200);
}

#[tokio::test]
async fn development_exposure_is_hidden_in_production() {
    let port = find_free_port();
    spawn(port, Host::builder().mode(AppMode::Production)).await;

    let resp = reqwest::get(format!("http://127.0.0.1:{port}/api/openapi.json"))
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 404);
}

#[tokio::test]
async fn off_exposure_never_mounts_even_in_development() {
    let port = find_free_port();
    spawn(
        port,
        Host::builder()
            .mode(AppMode::Development)
            .openapi_exposure(OpenApiExposure::Off),
    )
    .await;

    let client = reqwest::Client::new();
    let json = client
        .get(format!("http://127.0.0.1:{port}/api/openapi.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(json.status().as_u16(), 404);

    let html = client
        .get(format!("http://127.0.0.1:{port}/api/openapi.html"))
        .send()
        .await
        .unwrap();
    assert_eq!(html.status().as_u16(), 404);
}
