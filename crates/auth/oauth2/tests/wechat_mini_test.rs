use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use webx::Error;
use webx_oauth2::wechat::mini::ERROR_INVALID_CODE;
use webx_oauth2::{MiniIdentity, WechatMiniClient, WechatMiniConfig};

struct MockServer {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}

impl MockServer {
    async fn start(status: &'static str, body: String) -> Self {
        Self::start_with_delay(status, body, None).await
    }

    async fn start_with_delay(status: &'static str, body: String, delay: Option<Duration>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buffer = Vec::with_capacity(4096);
                loop {
                    let mut chunk = [0u8; 1024];
                    match stream.read(&mut chunk).await {
                        Ok(0) => break,
                        Ok(read) => {
                            buffer.extend_from_slice(&chunk[..read]);
                            if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                                break;
                            }
                            if buffer.len() > 64 * 1024 {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                if buffer.is_empty() {
                    continue;
                }
                let request = String::from_utf8_lossy(&buffer);
                if let Some(target) = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                {
                    captured.lock().expect("lock").push(target.to_string());
                }
                if let Some(delay) = delay {
                    tokio::time::sleep(delay).await;
                }
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        Self {
            url: format!("http://127.0.0.1:{}/sns/jscode2session", addr.port()),
            requests,
            task,
        }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().expect("lock").clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn client(endpoint: &str) -> WechatMiniClient {
    client_with(endpoint, Duration::from_secs(2))
}

fn client_with(endpoint: &str, timeout: Duration) -> WechatMiniClient {
    WechatMiniClient::new(
        WechatMiniConfig::new("wx-appid", "wx-secret")
            .with_endpoint(endpoint)
            .allow_private_networks(true)
            .with_timeout(timeout),
    )
    .expect("client")
}

fn assert_invalid_code(error: &Error, forbidden: &[&str]) {
    assert_eq!(error.status_code(), 401, "{error:?}");
    assert_eq!(error.code(), ERROR_INVALID_CODE, "{error:?}");
    assert!(!error.retryable(), "{error:?}");
    let detail = error.public_detail().unwrap_or_default();
    let operator = error.operator().unwrap_or_default();
    let rendered = format!("{error:?}");
    for sentinel in forbidden {
        assert!(
            !detail.contains(sentinel),
            "detail leaked {sentinel}: {detail}"
        );
        assert!(
            !operator.contains(sentinel),
            "operator leaked {sentinel}: {operator}"
        );
        assert!(
            !rendered.contains(sentinel),
            "Debug leaked {sentinel}: {rendered}"
        );
    }
}

#[tokio::test]
async fn success_returns_identity_without_materializing_session_key() {
    let mock = MockServer::start(
        "200 OK",
        r#"{"openid":"openid-1","unionid":"unionid-1","session_key":"SESSION-SENTINEL","errcode":0,"errmsg":"ERRMSG-SENTINEL"}"#
            .to_string(),
    )
    .await;
    let identity = client(&mock.url)
        .code2session("code-1")
        .await
        .expect("identity");
    assert_eq!(
        identity,
        MiniIdentity {
            openid: "openid-1".to_string(),
            unionid: Some("unionid-1".to_string()),
        }
    );
    let rendered = format!("{identity:?}");
    assert!(!rendered.contains("SESSION-SENTINEL"));
    assert!(!rendered.contains("ERRMSG-SENTINEL"));

    let requests = mock.requests();
    assert_eq!(requests.len(), 1, "one code must make exactly one request");
    assert!(requests[0].contains("js_code=code-1"), "{}", requests[0]);
}

#[tokio::test]
async fn unionid_is_optional_and_blank_unionid_becomes_none() {
    let mock = MockServer::start(
        "200 OK",
        r#"{"openid":"openid-2","unionid":""}"#.to_string(),
    )
    .await;
    let identity = client(&mock.url)
        .code2session("code")
        .await
        .expect("identity");
    assert_eq!(
        identity,
        MiniIdentity {
            openid: "openid-2".to_string(),
            unionid: None,
        }
    );
}

#[tokio::test]
async fn query_values_are_percent_encoded_on_the_wire() {
    let mock = MockServer::start("200 OK", r#"{"openid":"openid-1"}"#.to_string()).await;
    let identity = client(&mock.url)
        .code2session("a b&c=d+e")
        .await
        .expect("identity");
    assert_eq!(identity.openid, "openid-1");
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].contains("js_code=a%20b%26c%3Dd%2Be"),
        "{}",
        requests[0]
    );
    assert!(requests[0].contains("appid=wx-appid"), "{}", requests[0]);
    assert!(requests[0].contains("secret=wx-secret"), "{}", requests[0]);
    assert!(
        requests[0].contains("grant_type=authorization_code"),
        "{}",
        requests[0]
    );
}

#[tokio::test]
async fn upstream_errcode_maps_to_invalid_code_without_echoing_upstream_text() {
    let mock = MockServer::start(
        "200 OK",
        r#"{"errcode":40029,"errmsg":"ERRMSG-SENTINEL","session_key":"SESSION-SENTINEL"}"#
            .to_string(),
    )
    .await;
    let error = client(&mock.url)
        .code2session("code")
        .await
        .expect_err("invalid code");
    assert_invalid_code(
        &error,
        &["ERRMSG-SENTINEL", "SESSION-SENTINEL", "wx-secret"],
    );
}

#[tokio::test]
async fn errcode_takes_precedence_over_a_present_openid() {
    let mock = MockServer::start(
        "200 OK",
        r#"{"errcode":40029,"openid":"openid-1"}"#.to_string(),
    )
    .await;
    let error = client(&mock.url)
        .code2session("code")
        .await
        .expect_err("invalid code");
    assert_invalid_code(&error, &[]);
}

#[tokio::test]
async fn missing_openid_is_invalid_code() {
    let mock = MockServer::start(
        "200 OK",
        r#"{"errcode":0,"openid":"   ","session_key":"SESSION-SENTINEL"}"#.to_string(),
    )
    .await;
    let error = client(&mock.url)
        .code2session("code")
        .await
        .expect_err("missing openid");
    assert_invalid_code(&error, &["SESSION-SENTINEL"]);
}

#[tokio::test]
async fn blank_code_is_a_validation_error_and_never_calls_upstream() {
    let mock = MockServer::start("200 OK", r#"{"openid":"openid-1"}"#.to_string()).await;
    let error = client(&mock.url)
        .code2session(" \t\n")
        .await
        .expect_err("blank code");
    assert_eq!(error.status_code(), 400);
    assert_eq!(error.code(), "validation_failed");
    assert!(mock.requests().is_empty());
}

#[tokio::test]
async fn disabled_client_fails_closed_with_service_unavailable_without_a_request() {
    let client = WechatMiniClient::disabled();
    assert!(!client.is_configured());
    let error = client.code2session("code").await.expect_err("503");
    assert_eq!(error.status_code(), 503);
    assert_eq!(error.code(), "service_unavailable");
}

#[tokio::test]
async fn non_2xx_maps_to_invalid_code_without_echoing_the_body() {
    let mock = MockServer::start(
        "500 Internal Server Error",
        r#"{"errmsg":"ERRMSG-SENTINEL"}"#.to_string(),
    )
    .await;
    let error = client(&mock.url)
        .code2session("code")
        .await
        .expect_err("non-2xx");
    assert_invalid_code(&error, &["ERRMSG-SENTINEL", "wx-secret"]);
}

#[tokio::test]
async fn malformed_json_maps_to_invalid_code_without_echoing_the_body() {
    let mock = MockServer::start("200 OK", "not json ERRMSG-SENTINEL".to_string()).await;
    let error = client(&mock.url)
        .code2session("code")
        .await
        .expect_err("malformed");
    assert_invalid_code(&error, &["ERRMSG-SENTINEL", "wx-secret"]);
}

#[tokio::test]
async fn oversized_response_maps_to_invalid_code() {
    let mut body = String::from(r#"{"openid":"openid-1","padding":""#);
    body.push_str(&"a".repeat(17 * 1024));
    body.push_str(r#""}"#);
    let mock = MockServer::start("200 OK", body).await;
    let error = client(&mock.url)
        .code2session("code")
        .await
        .expect_err("oversized");
    assert_invalid_code(&error, &["wx-secret"]);
}

#[tokio::test]
async fn transport_failure_maps_to_invalid_code_without_echoing_the_secret() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    let config = WechatMiniConfig::new("wx-appid", "SECRET-SENTINEL")
        .with_endpoint(format!(
            "http://127.0.0.1:{}/sns/jscode2session",
            addr.port()
        ))
        .allow_private_networks(true)
        .with_timeout(Duration::from_millis(500));
    let client = WechatMiniClient::new(config).expect("client");
    let error = client.code2session("code").await.expect_err("transport");
    server.abort();
    assert_invalid_code(&error, &["SECRET-SENTINEL"]);
}

#[tokio::test]
async fn timeout_maps_to_invalid_code() {
    let mock = MockServer::start_with_delay(
        "200 OK",
        r#"{"openid":"openid-1"}"#.to_string(),
        Some(Duration::from_millis(1000)),
    )
    .await;
    let error = client_with(&mock.url, Duration::from_millis(100))
        .code2session("code")
        .await
        .expect_err("timeout");
    assert_invalid_code(&error, &["wx-secret"]);
}

#[test]
fn half_configured_credentials_are_rejected_at_construction() {
    assert!(WechatMiniClient::new(WechatMiniConfig::new("wx-appid", "")).is_err());
    assert!(WechatMiniClient::new(WechatMiniConfig::new("", "wx-secret")).is_err());
}
