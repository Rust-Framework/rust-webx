//! Realtime admission control: per-tenant / per-user connection quota and the
//! per-peer handshake rate limit are enforced before the `101` handshake.
//!
//! These are host-level tests: `HostBuilder::use_websocket` takes the handler
//! directly, so no inventory routes are needed. Anonymous connections carry no
//! tenant/user claim, so the quota counts them under the empty key.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use webx_core::error::Result;
use webx_core::mode::AppMode;
use webx_core::realtime::{
    IConnection, IWebSocketHandler, RealtimeAdmissionLimits, RealtimeMessage,
};
use webx_host::server::{Host, ServerHandle};

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("free port");
    listener.local_addr().expect("addr").port()
}

async fn wait_ready(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("host did not become ready");
}

async fn spawn_host(host: Host, port: u16) -> (ServerHandle, tokio::task::JoinHandle<()>) {
    let handle = host.server_handle();
    let address = format!("127.0.0.1:{port}");
    let server = tokio::spawn(async move {
        let _ = host.run_at(&address).await;
    });
    wait_ready(port).await;
    (handle, server)
}

type Client = tokio_tungstenite::WebSocketStream<TcpStream>;

async fn connect(port: u16) -> Client {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("client connect");
    let request = format!("ws://127.0.0.1:{port}/ws")
        .into_client_request()
        .expect("upgrade request");
    let (client, response) = tokio_tungstenite::client_async(request, stream)
        .await
        .expect("websocket handshake");
    assert_eq!(response.status(), 101);
    client
}

/// Raw upgrade handshake that returns the HTTP status without completing the
/// WebSocket switch; used to inspect a rejected handshake.
async fn raw_upgrade_status(port: u16) -> u16 {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("client connect");
    let request = format!(
        "GET /ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write upgrade request");
    let mut buf = [0u8; 256];
    let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
        .await
        .expect("read deadline")
        .expect("bytes");
    let head = String::from_utf8_lossy(&buf[..n]);
    head.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|status| status.parse::<u16>().ok())
        .unwrap_or(0)
}

/// Echo handler that keeps the session open until the framework ends it.
struct Recorder;

#[async_trait::async_trait]
impl IWebSocketHandler for Recorder {
    async fn on_connect(&self, connection: Arc<dyn IConnection>) -> Result<()> {
        while let Some(message) = connection.recv().await {
            match message? {
                RealtimeMessage::Text(text) => connection.send_text(text).await?,
                RealtimeMessage::Binary(bytes) => connection.send_binary(bytes).await?,
                RealtimeMessage::Close { .. } => break,
            }
        }
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tenant_quota_rejects_the_excess_connection_with_403() {
    let _serial = SERIAL.lock().await;
    let port = free_port();
    let limits = RealtimeAdmissionLimits::default()
        .with_max_connections_per_tenant(1)
        .with_max_connections_per_user(1);
    let host = Host::builder()
        .mode(AppMode::Development)
        .no_spa()
        .use_websocket("/ws", Arc::new(Recorder))
        .use_realtime_admission(limits)
        .build();
    let (shutdown, server) = spawn_host(host, port).await;

    // The first connection fills the single quota slot.
    let _first = connect(port).await;
    // The excess upgrade is rejected before any session exists.
    let status = raw_upgrade_status(port).await;
    assert_eq!(status, 403, "tenant quota exhaustion answers 403");

    shutdown.shutdown();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("host must stop")
        .expect("host task must not panic");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handshake_rate_limit_rejects_the_flood_with_429() {
    let _serial = SERIAL.lock().await;
    let port = free_port();
    let limits = RealtimeAdmissionLimits::default().with_max_handshakes_per_second(3);
    let host = Host::builder()
        .mode(AppMode::Development)
        .no_spa()
        .use_websocket("/ws", Arc::new(Recorder))
        .use_realtime_admission(limits)
        .build();
    let (shutdown, server) = spawn_host(host, port).await;

    // Three handshakes within the one-second window are admitted.
    let first = connect(port).await;
    let second = connect(port).await;
    let third = connect(port).await;
    // The flood handshake exceeds the per-peer rate limit.
    let status = raw_upgrade_status(port).await;
    assert_eq!(status, 429, "handshake rate limit answers 429");

    drop((first, second, third));
    shutdown.shutdown();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("host must stop")
        .expect("host task must not panic");
}
