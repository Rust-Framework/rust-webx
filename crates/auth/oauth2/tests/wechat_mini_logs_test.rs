//! Isolated log-capture test for the WeChat Mini Program client.
//!
//! This lives in its own integration-test binary so the library's `tracing`
//! callsites are first evaluated with the capturing subscriber installed;
//! parallel tests in the main binary must not pre-warm the interest cache.

use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use webx_oauth2::wechat::mini::ERROR_INVALID_CODE;
use webx_oauth2::{WechatMiniClient, WechatMiniConfig};

#[derive(Clone)]
struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureWriter {
    type Writer = CaptureWriter;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl std::io::Write for CaptureWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn logs_never_contain_secret_errmsg_or_session_key() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request).await;
            let body =
                r#"{"errcode":40029,"errmsg":"ERRMSG-SENTINEL","session_key":"SESSION-SENTINEL"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });
    let client = WechatMiniClient::new(
        WechatMiniConfig::new("wx-appid", "SECRET-SENTINEL")
            .with_endpoint(format!(
                "http://127.0.0.1:{}/sns/jscode2session",
                addr.port()
            ))
            .allow_private_networks(true),
    )
    .expect("client");

    let buffer = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .with_writer(CaptureWriter(Arc::clone(&buffer)))
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .finish();
    let result = {
        let guard = tracing::subscriber::set_default(subscriber);
        let result = client.code2session("code").await;
        drop(guard);
        result
    };

    let error = result.expect_err("invalid code");
    assert_eq!(error.status_code(), 401);
    assert_eq!(error.code(), ERROR_INVALID_CODE);
    server.abort();

    let logs = String::from_utf8_lossy(&buffer.lock().expect("lock")).to_string();
    assert!(logs.contains("rejected the code"), "{logs}");
    assert!(!logs.contains("SECRET-SENTINEL"), "{logs}");
    assert!(!logs.contains("ERRMSG-SENTINEL"), "{logs}");
    assert!(!logs.contains("SESSION-SENTINEL"), "{logs}");
}
