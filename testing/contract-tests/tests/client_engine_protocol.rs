//! End-to-end protocol contract: `HttpClient` -> `rust-webx` engine.
//!
//! Pins the outbound wire contract the three-process deployment relies on:
//! 1. cleartext h2c requires `http2_only = true` and actually reports HTTP/2;
//! 2. the default cleartext client keeps speaking HTTP/1.1;
//! 3. TLS negotiates HTTP/2 through ALPN with the default client.

use std::time::Duration;

use http::Version;
use webx::{
    free_port, spawn, AppMode, CallPolicy, Host, HttpClient, HttpClientOptions, IHttpClient,
    Idempotency, OutboundRequest, PolicyHttpClient,
};

fn dev_host() -> Host {
    Host::builder().mode(AppMode::Development).no_spa().build()
}

async fn wait_port(port: u16) {
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("server on port {port} did not become ready");
}

#[tokio::test]
async fn h2c_prior_knowledge_and_default_http11_against_engine() {
    let port = free_port();
    let server = spawn(dev_host(), port).await;

    // Cleartext HTTP/2 (h2c prior knowledge) requires the explicit opt-in.
    let h2c = HttpClient::new(
        "engine-h2c",
        HttpClientOptions {
            base_url: server.base_url.clone(),
            http2_only: true,
            ..HttpClientOptions::default()
        },
    )
    .expect("h2c client builds");
    let response = h2c
        .execute(OutboundRequest::get("/health/live"))
        .await
        .expect("h2c request succeeds");
    assert_eq!(response.status, 200);
    assert_eq!(
        response.version,
        Version::HTTP_2,
        "http2_only=true must negotiate h2c prior knowledge against the engine"
    );
    let _ = response
        .body
        .collect(64 * 1024)
        .await
        .expect("body collects");

    // Default cleartext client keeps the HTTP/1.1 contract.
    let h1 = HttpClient::new(
        "engine-h1",
        HttpClientOptions {
            base_url: server.base_url.clone(),
            ..HttpClientOptions::default()
        },
    )
    .expect("default client builds");
    let response = h1
        .execute(OutboundRequest::get("/health/live"))
        .await
        .expect("http/1.1 request succeeds");
    assert_eq!(response.status, 200);
    assert_eq!(
        response.version,
        Version::HTTP_11,
        "the default cleartext client must stay on HTTP/1.1"
    );
    let _ = response
        .body
        .collect(64 * 1024)
        .await
        .expect("body collects");

    // The call-policy wrapper rides on the same IHttpClient and keeps h2c.
    let mut policy = CallPolicy::new();
    policy.retry = policy
        .retry
        .with_max_attempts(2)
        .with_base_delay(Duration::from_millis(1))
        .with_max_delay(Duration::from_millis(2))
        .with_jitter(false);
    let wrapped = PolicyHttpClient::new(
        HttpClient::new(
            "engine-policy",
            HttpClientOptions {
                base_url: server.base_url.clone(),
                http2_only: true,
                ..HttpClientOptions::default()
            },
        )
        .expect("policy client builds"),
        policy,
    );
    let response = wrapped
        .call(
            OutboundRequest::get("/health/live")
                .idempotency(Idempotency::Safe)
                .budget(webx_core::time::RequestBudget::after(Duration::from_secs(
                    2,
                ))),
        )
        .await
        .expect("policy-wrapped request succeeds");
    assert_eq!(response.status, 200);
    assert_eq!(response.version, Version::HTTP_2);
    let _ = response
        .body
        .collect(64 * 1024)
        .await
        .expect("body collects");

    server.teardown().await;
}

#[tokio::test]
async fn tls_alpn_negotiates_http2_with_default_client() {
    let port = free_port();
    let dir = tempfile::tempdir().expect("tempdir");
    let cert_path = dir.path().join("cert.pem");
    let key_path = dir.path().join("key.pem");
    let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).expect("generate");
    std::fs::write(&cert_path, cert.cert.pem()).expect("write cert");
    std::fs::write(&key_path, cert.key_pair.serialize_pem()).expect("write key");

    let url = format!("https://127.0.0.1:{port}");
    let cert_s = cert_path.to_string_lossy().into_owned();
    let key_s = key_path.to_string_lossy().into_owned();
    let host = Host::builder()
        .mode(AppMode::Development)
        .no_spa()
        .configure(move |app| {
            app.options(move |o| {
                o.app.urls = vec![url.clone()];
                o.tls.cert_path = cert_s.clone();
                o.tls.key_path = key_s.clone();
            });
        })
        .build();
    let handle = host.server_handle();
    tokio::spawn(async move {
        let _ = host.run().await;
    });
    wait_port(port).await;

    let client = HttpClient::new(
        "engine-tls",
        HttpClientOptions {
            base_url: format!("https://127.0.0.1:{port}"),
            root_certificates: Some(cert_path),
            ..HttpClientOptions::default()
        },
    )
    .expect("tls client builds");
    let response = client
        .execute(OutboundRequest::get("/health/live"))
        .await
        .expect("tls request succeeds");
    assert_eq!(response.status, 200);
    assert_eq!(
        response.version,
        Version::HTTP_2,
        "TLS ALPN must negotiate HTTP/2 with the default client"
    );
    let _ = response
        .body
        .collect(64 * 1024)
        .await
        .expect("body collects");

    handle.shutdown();
}
