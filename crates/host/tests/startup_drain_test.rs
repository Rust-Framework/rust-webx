//! W-12 lifecycle: startup probe, drain readiness, pre-stop delay and the
//! shutdown hard cutoff.
//!
//! These tests drive a real spawned host and hit the probe endpoints over the
//! loopback listener. Default configuration keeps the historical behaviour;
//! the drain phases are exercised through explicit `Deployment` options.

use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use webx_core::error::Result;
use webx_core::handler::IHostedService;
use webx_core::http::IHttpContext;
use webx_core::metrics::MemoryMeter;
use webx_core::middleware::IMiddleware;
use webx_core::route::ext::IServiceCollectionExt;
use webx_host::health::{
    IReadinessContributor, IStartupWarmup, ReadinessContribution, ReadinessSeverity,
};
use webx_host::server::{Host, ServerHandle};

fn find_free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn wait_healthy(base: &str) {
    let client = reqwest::Client::new();
    for _ in 0..150 {
        if client
            .get(format!("{base}/health/live"))
            .send()
            .await
            .is_ok()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("host never became healthy");
}

#[tokio::test]
async fn startup_probe_turns_200_after_host_starts() {
    let port = find_free_port();
    let addr = format!("127.0.0.1:{port}");
    let base = format!("http://{addr}");

    let host = Host::builder()
        .mode(webx_core::mode::AppMode::Development)
        .no_spa()
        .build();
    let handle = host.server_handle();
    let runner = tokio::spawn(async move { host.run_at(&addr).await });

    wait_healthy(&base).await;
    let client = reqwest::Client::new();

    // Once startup completes, the startup probe is 200 and stays independent of
    // liveness/readiness.
    let startup = client
        .get(format!("{base}/health/startup"))
        .send()
        .await
        .expect("startup probe responds");
    assert_eq!(startup.status().as_u16(), 200);

    // Existing probes keep their historical verdicts with no contributors.
    for path in ["/health/live", "/health/ready", "/health"] {
        let resp = client
            .get(format!("{base}{path}"))
            .send()
            .await
            .expect("existing probe responds");
        assert_eq!(resp.status().as_u16(), 200, "{path} should be 200");
    }

    handle.shutdown();
    runner.await.unwrap().unwrap();
}

/// Sleeps 300ms when the request carries `?slow=1`, so one request is in
/// flight while shutdown starts.
struct SlowOnDemand;

#[async_trait::async_trait]
impl IMiddleware for SlowOnDemand {
    async fn invoke(&self, ctx: &mut dyn IHttpContext) -> Result<std::ops::ControlFlow<()>> {
        if ctx.request().query().get("slow").is_some() {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        Ok(std::ops::ControlFlow::Continue(()))
    }
}

#[tokio::test]
async fn readiness_returns_503_while_draining() {
    let port = find_free_port();
    let addr = format!("127.0.0.1:{port}");
    let base = format!("http://{addr}");

    let host = Host::builder()
        .mode(webx_core::mode::AppMode::Development)
        .no_spa()
        .use_middleware(webx_host::MiddlewareSpec::factory(|| {
            Arc::new(SlowOnDemand)
        }))
        .configure(|app| {
            app.options(|o| {
                // Hold the listener open through the pre-stop window so the
                // draining readiness verdict can be observed before the acceptor
                // stops.
                o.deployment.pre_stop_delay_ms = 300;
            });
        })
        .build();
    let handle = host.server_handle();
    let runner = tokio::spawn(async move { host.run_at(&addr).await });
    wait_healthy(&base).await;

    let client = reqwest::Client::new();
    let slow_base = base.clone();
    let slow = tokio::spawn(async move {
        client
            .get(format!("{slow_base}/health/live?slow=1"))
            .send()
            .await
            .is_ok()
    });

    tokio::time::sleep(Duration::from_millis(120)).await;
    handle.shutdown();

    // During drain, readiness refuses new traffic (503) even though the in-flight
    // request is still being served.
    let client = reqwest::Client::new();
    let mut draining_seen = false;
    for _ in 0..50 {
        let resp = client.get(format!("{base}/health/ready")).send().await;
        if let Ok(resp) = resp {
            if resp.status().as_u16() == 503 {
                draining_seen = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(draining_seen, "readiness must return 503 while draining");

    let request_completed = slow.await.unwrap();
    assert!(request_completed, "in-flight request must finish draining");
    runner.await.unwrap().unwrap();
}

#[tokio::test]
async fn pre_stop_delay_holds_before_listener_stops() {
    let port = find_free_port();
    let addr = format!("127.0.0.1:{port}");
    let base = format!("http://{addr}");
    let pre_stop_ms: u64 = 300;

    let host = Host::builder()
        .mode(webx_core::mode::AppMode::Development)
        .no_spa()
        .configure(move |app| {
            app.options(move |o| {
                o.deployment.pre_stop_delay_ms = pre_stop_ms;
            });
        })
        .build();
    let handle = host.server_handle();
    let runner = tokio::spawn(async move { host.run_at(&addr).await });
    wait_healthy(&base).await;

    let started = Instant::now();
    handle.shutdown();
    runner.await.unwrap().unwrap();

    // The pre-stop delay runs before the listener stops, so the shutdown path
    // cannot finish before it elapses.
    let pre_stop = Duration::from_millis(pre_stop_ms);
    assert!(
        started.elapsed() >= pre_stop - Duration::from_millis(50),
        "pre-stop delay should be honoured, elapsed {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn shutdown_hard_cutoff_forves_a_stuck_stop() {
    let port = find_free_port();
    let addr = format!("127.0.0.1:{port}");

    struct HangingStop {
        stopped: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl IHostedService for HangingStop {
        async fn start(&self) -> Result<()> {
            Ok(())
        }
        async fn stop(&self) -> Result<()> {
            // Hangs well past the configured hard cutoff.
            tokio::time::sleep(Duration::from_secs(5)).await;
            self.stopped.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    let stopped = Arc::new(AtomicBool::new(false));
    let stopped_for_factory = Arc::clone(&stopped);
    let cutoff_ms: u64 = 200;

    let host = Host::builder()
        .mode(webx_core::mode::AppMode::Development)
        .no_spa()
        .register(move |svc| {
            svc.add_hosted_service(webx_core::hosted::HostedServiceSpec::with_factory(
                move |_| {
                    Arc::new(HangingStop {
                        stopped: Arc::clone(&stopped_for_factory),
                    })
                },
            ))
        })
        .configure(move |app| {
            app.options(move |o| {
                o.deployment.shutdown_timeout_ms = cutoff_ms;
            });
        })
        .build();
    let handle: ServerHandle = host.server_handle();
    let runner = tokio::spawn(async move { host.run_at(&addr).await });

    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = Instant::now();
    handle.shutdown();
    runner.await.unwrap().unwrap();

    // The hard cutoff releases the process instead of waiting for the 5s
    // hanging stop.
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "hard cutoff must bound shutdown, elapsed {:?}",
        started.elapsed()
    );
    assert!(
        !stopped.load(Ordering::SeqCst),
        "the hanging stop must not have completed before cutoff"
    );
}

struct StaticContributor {
    name: &'static str,
    ready: bool,
    severity: ReadinessSeverity,
    version: Option<&'static str>,
}

#[async_trait::async_trait]
impl IReadinessContributor for StaticContributor {
    fn name(&self) -> &str {
        self.name
    }

    fn severity(&self) -> ReadinessSeverity {
        self.severity
    }

    fn version(&self) -> Option<String> {
        self.version.map(|version| version.to_string())
    }

    async fn check(&self) -> ReadinessContribution {
        if self.ready {
            ReadinessContribution::ready()
        } else {
            ReadinessContribution::not_ready("dependency down")
        }
    }
}

#[tokio::test]
async fn critical_contributor_fails_readiness() {
    let port = find_free_port();
    let addr = format!("127.0.0.1:{port}");
    let base = format!("http://{addr}");

    let host = Host::builder()
        .mode(webx_core::mode::AppMode::Development)
        .no_spa()
        .add_readiness_contributor(Arc::new(StaticContributor {
            name: "database",
            ready: false,
            severity: ReadinessSeverity::Critical,
            version: Some("pg-16"),
        }))
        .build();
    let handle = host.server_handle();
    let runner = tokio::spawn(async move { host.run_at(&addr).await });
    wait_healthy(&base).await;

    let client = reqwest::Client::new();
    let ready = client
        .get(format!("{base}/health/ready"))
        .send()
        .await
        .expect("readiness responds");
    assert_eq!(ready.status().as_u16(), 503);

    // Liveness is independent of readiness and stays 200.
    let live = client
        .get(format!("{base}/health/live"))
        .send()
        .await
        .expect("liveness responds");
    assert_eq!(live.status().as_u16(), 200);

    handle.shutdown();
    runner.await.unwrap().unwrap();
}

#[tokio::test]
async fn degraded_contributor_keeps_readiness_200() {
    let port = find_free_port();
    let addr = format!("127.0.0.1:{port}");
    let base = format!("http://{addr}");

    let host = Host::builder()
        .mode(webx_core::mode::AppMode::Development)
        .no_spa()
        .add_readiness_contributor(Arc::new(StaticContributor {
            name: "cache-warmup",
            ready: false,
            severity: ReadinessSeverity::Degraded,
            version: None,
        }))
        .build();
    let handle = host.server_handle();
    let runner = tokio::spawn(async move { host.run_at(&addr).await });
    wait_healthy(&base).await;

    let client = reqwest::Client::new();
    let ready = client
        .get(format!("{base}/health/ready"))
        .send()
        .await
        .expect("readiness responds");
    assert_eq!(ready.status().as_u16(), 200);

    handle.shutdown();
    runner.await.unwrap().unwrap();
}

/// Records whether the startup warmup ran; can be told to fail on demand.
struct RecordingWarmup {
    ran: Arc<AtomicBool>,
    fail: bool,
}

#[async_trait::async_trait]
impl IStartupWarmup for RecordingWarmup {
    fn name(&self) -> &str {
        "test-warmup"
    }

    async fn warmup(&self) -> Result<()> {
        self.ran.store(true, Ordering::SeqCst);
        if self.fail {
            return Err(webx_core::error::Error::unavailable("warmup boom"));
        }
        Ok(())
    }
}

#[tokio::test]
async fn warmup_runs_before_startup_probe_passes() {
    let port = find_free_port();
    let addr = format!("127.0.0.1:{port}");
    let base = format!("http://{addr}");

    let ran = Arc::new(AtomicBool::new(false));
    let host = Host::builder()
        .mode(webx_core::mode::AppMode::Development)
        .no_spa()
        .add_startup_warmup(Arc::new(RecordingWarmup {
            ran: Arc::clone(&ran),
            fail: false,
        }))
        .build();
    let handle = host.server_handle();
    let runner = tokio::spawn(async move { host.run_at(&addr).await });

    wait_healthy(&base).await;
    assert!(
        ran.load(Ordering::SeqCst),
        "warmup must run before startup completes"
    );

    let client = reqwest::Client::new();
    let startup = client
        .get(format!("{base}/health/startup"))
        .send()
        .await
        .expect("startup probe responds");
    assert_eq!(startup.status().as_u16(), 200);

    handle.shutdown();
    runner.await.unwrap().unwrap();
}

#[tokio::test]
async fn failing_warmup_aborts_startup() {
    let port = find_free_port();
    let addr = format!("127.0.0.1:{port}");

    let ran = Arc::new(AtomicBool::new(false));
    let host = Host::builder()
        .mode(webx_core::mode::AppMode::Development)
        .no_spa()
        .add_startup_warmup(Arc::new(RecordingWarmup {
            ran: Arc::clone(&ran),
            fail: true,
        }))
        .build();
    let runner = tokio::spawn(async move { host.run_at(&addr).await });

    let outcome = runner.await.unwrap();
    assert!(outcome.is_err(), "failing warmup must abort run()");
    assert!(ran.load(Ordering::SeqCst), "the failing hook still ran");
}

#[tokio::test]
async fn draining_gauge_flips_to_one_on_shutdown() {
    let meter = MemoryMeter::new();
    let meter_port: Arc<dyn webx_core::metrics::IMeter> = Arc::new(meter.clone());
    let port = find_free_port();
    let addr = format!("127.0.0.1:{port}");
    let base = format!("http://{addr}");

    let host = Host::builder()
        .mode(webx_core::mode::AppMode::Development)
        .no_spa()
        .use_meter(meter_port)
        .configure(|app| {
            app.options(|o| {
                o.deployment.pre_stop_delay_ms = 200;
            });
        })
        .build();
    let handle = host.server_handle();
    let runner = tokio::spawn(async move { host.run_at(&addr).await });

    wait_healthy(&base).await;
    assert_eq!(meter.gauge_value("host_draining", &[]), 0.0);

    handle.shutdown();
    runner.await.unwrap().unwrap();

    assert_eq!(meter.gauge_value("host_draining", &[]), 1.0);
    assert_eq!(
        meter.series_count(),
        1,
        "the draining gauge must stay a single label-free series"
    );
}
