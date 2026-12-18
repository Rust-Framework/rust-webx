//! Enhanced health check endpoints for Kubernetes.
//!
//! Provides HealthCheckRegistry and typed HealthStatus.
//! Endpoints follow the IETF API Health Check draft (`application/health+json`).
//!
//! Two registration styles coexist:
//!
//! * [`HealthCheckRegistry::register`] — a synchronous closure, evaluated on the
//!   calling thread (1.3 API; still supported).
//! * [`HealthCheckRegistry::register_async`] — an [`IHealthCheck`] port with its
//!   own timeout, evaluated concurrently by
//!   [`HealthCheckRegistry::snapshot_async`]. This is what probes a database, an
//!   HTTP dependency or a queue without blocking the runtime.

use futures_util::future::join_all;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use webx_core::error::Result;
use webx_core::http::IHttpContext;
use webx_core::routing::IEndpoint;

/// The timeout a host uses for an async probe unless the caller passes one.
pub const DEFAULT_HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(3);

pub type HealthCheckFn = Arc<dyn Fn() -> HealthStatus + Send + Sync>;

/// Async health-check port.
///
/// Implement it for probes that must `.await` (database ping, HTTP dependency,
/// queue depth). Each check is evaluated by
/// [`HealthCheckRegistry::snapshot_async`] concurrently with the others and
/// under its own timeout: a check that exceeds it is reported as
/// [`HealthStatus::fail`] with a `timed out after ...` detail, so a readiness
/// endpoint answers 503 instead of hanging.
#[async_trait::async_trait]
pub trait IHealthCheck: Send + Sync {
    /// Probe name reported in the `checks` array of the health payload.
    fn name(&self) -> &str;

    /// Run the probe: `pass` = healthy, `warn` = degraded but serving,
    /// `fail` = not ready.
    async fn check(&self) -> HealthStatus;
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct HealthStatus {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl HealthStatus {
    pub fn pass() -> Self {
        Self {
            status: "pass",
            detail: None,
        }
    }
    pub fn warn(d: impl Into<String>) -> Self {
        Self {
            status: "warn",
            detail: Some(d.into()),
        }
    }
    pub fn fail(d: impl Into<String>) -> Self {
        Self {
            status: "fail",
            detail: Some(d.into()),
        }
    }
}

/// Severity of a readiness contributor.
///
/// A [`ReadinessSeverity::Critical`] contributor that is not ready fails
/// readiness (`503`); a [`ReadinessSeverity::Degraded`] contributor that is not
/// ready keeps the endpoint at `200` but is reported as a `warn`/degraded
/// detail in the health payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
pub enum ReadinessSeverity {
    /// Critical: not ready fails readiness (503).
    #[default]
    Critical,
    /// Degraded: not ready keeps 200, reported as a degraded/warn detail.
    Degraded,
}

/// Startup warmup hook run after the hosted services start and before the
/// startup probe turns 200.
///
/// This is an additive, opt-in lifecycle seam: with no hook registered the host
/// behaves exactly as before. A hook that returns `Err` fails host startup and
/// keeps `/health/startup` at 503; a clean return completes startup. The hook
/// name must be short and must never carry a secret.
#[async_trait::async_trait]
pub trait IStartupWarmup: Send + Sync + 'static {
    /// Warmup name reported in startup diagnostics.
    fn name(&self) -> &str;

    /// Run the startup warmup. `Err` aborts startup; `Ok` lets the probe pass.
    async fn warmup(&self) -> Result<()>;
}

/// One readiness contribution evaluated by an [`IReadinessContributor`].
///
/// `detail` and `version` are bounded by the contributor and must never carry
/// secrets; the health payload is served to probes and may be logged.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ReadinessContribution {
    /// Whether the contributor reports ready.
    pub ready: bool,
    /// Human-readable detail for the current state (truncated to a bounded
    /// length by the registry).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Dependency/implementation version the contributor reports, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

impl ReadinessContribution {
    /// A ready contribution without detail or version.
    pub fn ready() -> Self {
        Self {
            ready: true,
            detail: None,
            version: None,
        }
    }

    /// A not-ready contribution with a detail message.
    pub fn not_ready(detail: impl Into<String>) -> Self {
        Self {
            ready: false,
            detail: Some(detail.into()),
            version: None,
        }
    }

    /// Attach a version label to this contribution.
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }
}

/// Additive readiness port for dependencies the host waits for at startup.
///
/// This complements [`IHealthCheck`]: health checks report liveness/healthy
/// state for `/health/live`, while readiness contributors report whether a
/// dependency (database, queue, cache, session store, ...) is ready to serve
/// traffic for `/health/ready`.
///
/// Implement the port, then register it with
/// [`HealthCheckRegistry::register_readiness`]. Each contributor is evaluated
/// concurrently under its own [`Self::timeout`]; a timeout is treated by the
/// contributor's [`Self::severity`]: a critical timeout fails readiness, a
/// degraded timeout only reports `warn`.
#[async_trait::async_trait]
pub trait IReadinessContributor: Send + Sync + 'static {
    /// Contributor name reported in the `checks` array of the health payload.
    fn name(&self) -> &str;

    /// How this contributor's not-ready state is weighed. Defaults to
    /// [`ReadinessSeverity::Critical`].
    fn severity(&self) -> ReadinessSeverity {
        ReadinessSeverity::Critical
    }

    /// Per-contributor evaluation timeout. Defaults to
    /// [`DEFAULT_HEALTH_CHECK_TIMEOUT`].
    fn timeout(&self) -> Duration {
        DEFAULT_HEALTH_CHECK_TIMEOUT
    }

    /// Version label reported alongside the contribution, if any.
    fn version(&self) -> Option<String> {
        None
    }

    /// Evaluate the dependency. `ready = false` means the contributor is not
    /// ready; `detail` is a short, non-secret explanation.
    async fn check(&self) -> ReadinessContribution;
}

/// A single health check entry in a registry snapshot.
#[derive(Debug, Clone, serde::Serialize)]
pub struct HealthCheckEntry {
    pub name: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Readiness severity for a contributor entry; `None` for a plain health
    /// check. Echoed in the payload so operators can tell critical from
    /// degraded contributions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub severity: Option<&'static str>,
    /// Dependency/implementation version reported by a contributor, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Clone)]
enum HealthCheck {
    Sync(HealthCheckFn),
    Async {
        check: Arc<dyn IHealthCheck>,
        timeout: Duration,
    },
}

enum HealthCheckSpecKind {
    Sync(HealthCheckFn),
    Async(Arc<dyn IHealthCheck>),
}

/// One health check to register, sync or async.
///
/// The spec keeps the name, the probe and its timeout in one value so the host
/// has a single registration entry:
///
/// ```ignore
/// builder.add_health_check(
///     HealthCheckSpec::async_check(DatabaseProbe { db }).timeout(Duration::from_secs(2)),
/// );
/// ```
pub struct HealthCheckSpec {
    name: String,
    kind: HealthCheckSpecKind,
    timeout: Option<Duration>,
}

impl HealthCheckSpec {
    /// A synchronous probe (cheap, non-blocking).
    pub fn sync<F>(name: impl Into<String>, check: F) -> Self
    where
        F: Fn() -> HealthStatus + Send + Sync + 'static,
    {
        Self {
            name: name.into(),
            kind: HealthCheckSpecKind::Sync(Arc::new(check)),
            timeout: None,
        }
    }

    /// An async probe; the default timeout is [`DEFAULT_HEALTH_CHECK_TIMEOUT`].
    pub fn async_check<C: IHealthCheck + 'static>(check: C) -> Self {
        Self::async_arc(Arc::new(check))
    }

    /// An already-shared async probe.
    pub fn async_arc(check: Arc<dyn IHealthCheck>) -> Self {
        Self {
            name: check.name().to_string(),
            kind: HealthCheckSpecKind::Async(check),
            timeout: None,
        }
    }

    /// Override the per-check timeout (async probes only).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

pub struct HealthCheckRegistry {
    checks: Mutex<Vec<(String, HealthCheck)>>,
    readiness: Mutex<Vec<ReadinessEntry>>,
    /// Set while the host is draining: readiness reports 503 regardless of the
    /// contributor verdicts. Shared with the host so the shutdown path flips
    /// one flag.
    draining: Arc<AtomicBool>,
}

fn entry(name: &str, status: HealthStatus) -> HealthCheckEntry {
    HealthCheckEntry {
        name: name.to_string(),
        status: status.status.to_string(),
        detail: status.detail,
        severity: None,
        version: None,
    }
}

/// Bounded length for a contributor detail string in the health payload.
const MAX_DETAIL_CHARS: usize = 512;

fn truncate_detail(detail: Option<String>) -> Option<String> {
    detail.map(|detail| {
        if detail.chars().count() <= MAX_DETAIL_CHARS {
            detail
        } else {
            let truncated: String = detail.chars().take(MAX_DETAIL_CHARS).collect();
            format!("{truncated}…")
        }
    })
}

/// A registered readiness contributor and its fixed evaluation settings.
#[derive(Clone)]
struct ReadinessEntry {
    name: String,
    severity: ReadinessSeverity,
    version: Option<String>,
    contributor: Arc<dyn IReadinessContributor>,
    timeout: Duration,
}

/// One evaluated readiness contribution, flattened into a health entry.
struct ReadinessOutcome {
    name: String,
    severity: ReadinessSeverity,
    ready: bool,
    detail: Option<String>,
    version: Option<String>,
}

fn severity_label(severity: ReadinessSeverity) -> &'static str {
    match severity {
        ReadinessSeverity::Critical => "critical",
        ReadinessSeverity::Degraded => "degraded",
    }
}

/// Sync view of a registered check.
///
/// An async check cannot be awaited here, so it is reported as `warn` instead of
/// running it on the caller's thread or pretending it passed. `warn` keeps
/// readiness endpoints at 200 and does not fail liveness; use
/// [`HealthCheckRegistry::snapshot_async`] for the real verdict.
fn sync_entry(name: &str, check: &HealthCheck) -> HealthCheckEntry {
    match check {
        HealthCheck::Sync(f) => entry(name, f()),
        HealthCheck::Async { .. } => HealthCheckEntry {
            name: name.to_string(),
            status: "warn".to_string(),
            detail: Some(format!(
                "async health check '{name}' requires async evaluation"
            )),
            severity: None,
            version: None,
        },
    }
}

/// Overall status: `fail` dominates `warn`, which dominates `pass`; empty = pass.
fn overall_status_of(entries: &[HealthCheckEntry]) -> &'static str {
    if entries.iter().any(|entry| entry.status == "fail") {
        "fail"
    } else if entries.iter().any(|entry| entry.status == "warn") {
        "warn"
    } else {
        "pass"
    }
}

fn health_body(entries: &[HealthCheckEntry], overall: &'static str) -> Vec<u8> {
    let body = if entries.is_empty() {
        serde_json::json!({ "status": overall })
    } else {
        serde_json::json!({
            "status": overall,
            "checks": entries
        })
    };
    serde_json::to_vec(&body).unwrap_or_default()
}

impl HealthCheckRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            checks: Mutex::new(Vec::new()),
            readiness: Mutex::new(Vec::new()),
            draining: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Shared flag tracking whether the host is draining.
    ///
    /// The host flips it at the start of graceful shutdown; readiness then
    /// answers `503` until the process exits.
    pub fn draining_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.draining)
    }

    /// Whether the host is currently draining.
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    /// Mark the host as draining (idempotent).
    pub fn set_draining(&self, value: bool) {
        self.draining.store(value, Ordering::Release);
    }

    /// Register a synchronous probe.
    ///
    /// The closure runs on the calling thread. Prefer
    /// [`Self::register_async`] for anything that blocks on I/O: a sync probe
    /// runs inside the request task and cannot be timed out.
    pub fn register(self: &Arc<Self>, name: impl Into<String>, check: HealthCheckFn) {
        self.checks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((name.into(), HealthCheck::Sync(check)));
    }

    /// Register an async probe with its own timeout.
    ///
    /// The name comes from [`IHealthCheck::name`]. Timeouts are independent per
    /// check: one slow dependency becomes a single `fail` entry (503) while the
    /// other probes still report their real status.
    pub fn register_async(self: &Arc<Self>, check: Arc<dyn IHealthCheck>, timeout: Duration) {
        let name = check.name().to_string();
        self.checks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((name, HealthCheck::Async { check, timeout }));
    }

    /// Register a [`HealthCheckSpec`] (sync or async, with its timeout).
    pub fn register_spec(self: &Arc<Self>, spec: HealthCheckSpec) {
        let check = match spec.kind {
            HealthCheckSpecKind::Sync(check) => HealthCheck::Sync(check),
            HealthCheckSpecKind::Async(check) => HealthCheck::Async {
                check,
                timeout: spec.timeout.unwrap_or(DEFAULT_HEALTH_CHECK_TIMEOUT),
            },
        };
        self.checks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((spec.name, check));
    }

    /// Snapshot of the registered probes.
    ///
    /// A probe that panics while holding the registry lock cannot brick
    /// readiness: the poisoned lock is recovered, so `/health/ready` keeps
    /// reporting real probe state (and recovers as soon as the probe passes
    /// again) instead of pinning the host to a permanent 503.
    fn probes(&self) -> Vec<(String, HealthCheck)> {
        self.checks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// `true` when no check reports `fail` in the **synchronous** view.
    ///
    /// Async checks appear as `warn` here, so they never make this return
    /// `false`; use [`Self::all_healthy_async`] for the authoritative answer.
    pub fn all_healthy(&self) -> bool {
        self.probes()
            .iter()
            .all(|(name, check)| sync_entry(name, check).status != "fail")
    }

    /// 返回所有健康检查项的当前快照（同步视图）。
    ///
    /// Async 检查不会在这里执行，而是以 `warn` 计入，detail 说明需要异步求值；
    /// 需要真实结论时用 [`Self::snapshot_async`]。
    pub fn snapshot(&self) -> Vec<HealthCheckEntry> {
        self.probes()
            .iter()
            .map(|(name, check)| sync_entry(name, check))
            .collect()
    }

    /// 计算整体状态（同步视图）：fail 优先于 warn 优先于 pass；空列表视为 pass。
    pub fn overall_status(&self) -> &'static str {
        let entries: Vec<HealthCheckEntry> = self
            .probes()
            .iter()
            .map(|(name, check)| sync_entry(name, check))
            .collect();
        overall_status_of(&entries)
    }

    /// 并发执行所有检查并返回快照，顺序与注册顺序一致。
    ///
    /// Sync 检查照常执行，async 检查并发执行且各自受注册时的 timeout 约束：
    /// 超时记为 `fail`（detail 含 `timed out after ...`），整体状态随即变为
    /// fail，readiness 端点返回 503。
    pub async fn snapshot_async(&self) -> Vec<HealthCheckEntry> {
        let checks = self.probes();
        join_all(checks.iter().map(|(name, check)| async move {
            match check {
                HealthCheck::Sync(f) => entry(name, f()),
                HealthCheck::Async { check, timeout } => {
                    let status = match tokio::time::timeout(*timeout, check.check()).await {
                        Ok(status) => status,
                        Err(_) => {
                            HealthStatus::fail(format!("timed out after {}ms", timeout.as_millis()))
                        }
                    };
                    entry(name, status)
                }
            }
        }))
        .await
    }

    /// 计算整体状态（异步视图）：并发执行所有检查，超时按 `fail` 处理。
    pub async fn overall_status_async(&self) -> &'static str {
        let entries = self.snapshot_async().await;
        overall_status_of(&entries)
    }

    /// `true` when no check reports `fail` in the **async** view (timeouts included).
    pub async fn all_healthy_async(&self) -> bool {
        self.snapshot_async()
            .await
            .iter()
            .all(|entry| entry.status != "fail")
    }

    /// Register a readiness contributor, using its own timeout, severity and
    /// version.
    pub fn register_readiness(self: &Arc<Self>, contributor: Arc<dyn IReadinessContributor>) {
        let entry = ReadinessEntry {
            name: contributor.name().to_string(),
            severity: contributor.severity(),
            version: contributor.version(),
            timeout: contributor.timeout(),
            contributor,
        };
        self.readiness
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
    }

    /// Register a readiness contributor with an explicit timeout override.
    pub fn register_readiness_with_timeout(
        self: &Arc<Self>,
        contributor: Arc<dyn IReadinessContributor>,
        timeout: Duration,
    ) {
        let entry = ReadinessEntry {
            name: contributor.name().to_string(),
            severity: contributor.severity(),
            version: contributor.version(),
            timeout,
            contributor,
        };
        self.readiness
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
    }

    fn readiness_entries(&self) -> Vec<ReadinessEntry> {
        self.readiness
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Evaluate every registered contributor concurrently under its own timeout.
    async fn readiness_outcomes(&self) -> Vec<ReadinessOutcome> {
        let entries = self.readiness_entries();
        join_all(entries.into_iter().map(|entry| async move {
            match tokio::time::timeout(entry.timeout, entry.contributor.check()).await {
                Ok(contribution) => ReadinessOutcome {
                    name: entry.name,
                    severity: entry.severity,
                    ready: contribution.ready,
                    detail: truncate_detail(contribution.detail),
                    version: contribution.version.or(entry.version),
                },
                Err(_) => ReadinessOutcome {
                    name: entry.name,
                    severity: entry.severity,
                    ready: false,
                    detail: Some(format!("timed out after {}ms", entry.timeout.as_millis())),
                    version: entry.version,
                },
            }
        }))
        .await
    }

    /// Combined evaluation used by the readiness and aggregate endpoints.
    ///
    /// While draining, readiness answers `503` without evaluating contributors.
    /// Otherwise existing health checks and readiness contributors are evaluated
    /// concurrently; a critical not-ready or a health failure dominates, a
    /// degraded not-ready or a health warn keeps the endpoint at `200`.
    pub async fn evaluate(&self) -> (Vec<HealthCheckEntry>, &'static str) {
        if self.is_draining() {
            let entry = HealthCheckEntry {
                name: "host".to_string(),
                status: "fail".to_string(),
                detail: Some("host is draining".to_string()),
                severity: None,
                version: None,
            };
            return (vec![entry], "fail");
        }

        let mut entries = self.snapshot_async().await;
        let outcomes = self.readiness_outcomes().await;
        entries.extend(outcomes.into_iter().map(outcome_to_entry));
        let overall = overall_status_of(&entries);
        (entries, overall)
    }
}

fn outcome_to_entry(outcome: ReadinessOutcome) -> HealthCheckEntry {
    let status = if outcome.ready {
        "pass"
    } else if outcome.severity == ReadinessSeverity::Critical {
        "fail"
    } else {
        "warn"
    };
    HealthCheckEntry {
        name: outcome.name,
        status: status.to_string(),
        detail: outcome.detail,
        severity: Some(severity_label(outcome.severity)),
        version: outcome.version,
    }
}

/// Build an IETF API Health Check `application/health+json` body from the registry
/// (synchronous view; async checks count as `warn`).
///
/// When the registry has no checks, returns `{"status":"pass"}`.
/// Otherwise returns `{"status":<overall>,"checks":[...]}`.
pub fn build_health_response(registry: &HealthCheckRegistry) -> Vec<u8> {
    let entries = registry.snapshot();
    let overall = registry.overall_status();
    health_body(&entries, overall)
}

/// Async counterpart of [`build_health_response`]: evaluates async probes
/// concurrently and applies their timeouts.
pub async fn build_health_response_async(registry: &HealthCheckRegistry) -> Vec<u8> {
    let entries = registry.snapshot_async().await;
    let overall = overall_status_of(&entries);
    health_body(&entries, overall)
}

/// HTTP status for a health overall status: `fail` → 503, otherwise 200.
pub fn health_http_status(overall: &str) -> u16 {
    if overall == "fail" {
        503
    } else {
        200
    }
}

/// Dynamic health endpoint — evaluates registered probes on each request.
pub struct HealthCheckEndpoint {
    registry: Arc<HealthCheckRegistry>,
}

impl HealthCheckEndpoint {
    pub fn new(registry: Arc<HealthCheckRegistry>) -> Self {
        Self { registry }
    }
}

#[async_trait::async_trait]
impl IEndpoint for HealthCheckEndpoint {
    async fn handle(&self, ctx: &mut dyn IHttpContext) -> Result<()> {
        // Evaluate once: `evaluate` is the only place probes run, so a request
        // executes each check exactly once even though it needs both the
        // entries and the overall status.
        let (entries, overall) = self.registry.evaluate().await;
        let body = health_body(&entries, overall);
        ctx.response_mut().set_status(health_http_status(overall));
        ctx.response_mut()
            .set_header("content-type", "application/health+json");
        ctx.response_mut().write_bytes(body).await
    }
}

/// Startup probe endpoint (`/health/startup`).
///
/// Reports `503` while the host is still starting (hosted services not yet
/// started, startup contributors not stable) and `200` once startup completed.
/// The verdict is independent of readiness and liveness: once it turns `200`
/// it never reverts to `503` for the lifetime of the process.
pub struct StartupEndpoint {
    startup_completed: Arc<AtomicBool>,
}

impl StartupEndpoint {
    /// Wrap the shared startup-completed flag.
    pub fn new(startup_completed: Arc<AtomicBool>) -> Self {
        Self { startup_completed }
    }
}

#[async_trait::async_trait]
impl IEndpoint for StartupEndpoint {
    async fn handle(&self, ctx: &mut dyn IHttpContext) -> Result<()> {
        let completed = self.startup_completed.load(Ordering::Acquire);
        let overall = if completed { "pass" } else { "fail" };
        let detail = (!completed).then(|| "host startup not complete".to_string());
        let body = serde_json::to_vec(&serde_json::json!({
            "status": overall,
            "detail": detail,
        }))
        .unwrap_or_default();
        ctx.response_mut().set_status(health_http_status(overall));
        ctx.response_mut()
            .set_header("content-type", "application/health+json");
        ctx.response_mut().write_bytes(body).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_spec_registers_name_and_status() {
        let registry = HealthCheckRegistry::new();
        registry.register_spec(HealthCheckSpec::sync("database", HealthStatus::pass));
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].name, "database");
        assert_eq!(snapshot[0].status, "pass");
        assert!(registry.all_healthy());
    }

    #[test]
    fn async_spec_keeps_its_timeout() {
        struct Probe;
        #[async_trait::async_trait]
        impl IHealthCheck for Probe {
            fn name(&self) -> &str {
                "queue"
            }
            async fn check(&self) -> HealthStatus {
                HealthStatus::pass()
            }
        }

        let registry = HealthCheckRegistry::new();
        registry
            .register_spec(HealthCheckSpec::async_check(Probe).timeout(Duration::from_millis(20)));
        assert_eq!(registry.snapshot()[0].name, "queue");
        // The sync view cannot evaluate an async probe, but the probe was
        // registered under its name and is not a failure.
        assert_eq!(registry.snapshot()[0].status, "warn");
    }

    struct StaticContributor {
        name: &'static str,
        ready: bool,
        severity: ReadinessSeverity,
        version: Option<&'static str>,
        delay: Duration,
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
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            if self.ready {
                ReadinessContribution::ready()
            } else {
                ReadinessContribution::not_ready("dependency down")
            }
        }
    }

    #[tokio::test]
    async fn empty_readiness_set_keeps_pass() {
        let registry = HealthCheckRegistry::new();
        let (entries, overall) = registry.evaluate().await;
        assert!(entries.is_empty());
        assert_eq!(overall, "pass");
    }

    #[tokio::test]
    async fn critical_not_ready_fails_readiness() {
        let registry = HealthCheckRegistry::new();
        registry.register_readiness(Arc::new(StaticContributor {
            name: "database",
            ready: false,
            severity: ReadinessSeverity::Critical,
            version: Some("pg-16"),
            delay: Duration::ZERO,
        }));
        let (entries, overall) = registry.evaluate().await;
        assert_eq!(overall, "fail");
        assert_eq!(entries[0].status, "fail");
        assert_eq!(entries[0].severity, Some("critical"));
        assert_eq!(entries[0].version.as_deref(), Some("pg-16"));
        assert_eq!(entries[0].detail.as_deref(), Some("dependency down"));
    }

    #[tokio::test]
    async fn degraded_not_ready_keeps_200_with_warn() {
        let registry = HealthCheckRegistry::new();
        registry.register_readiness(Arc::new(StaticContributor {
            name: "cache-warmup",
            ready: false,
            severity: ReadinessSeverity::Degraded,
            version: None,
            delay: Duration::ZERO,
        }));
        let (entries, overall) = registry.evaluate().await;
        assert_eq!(overall, "warn");
        assert_eq!(entries[0].status, "warn");
        assert_eq!(entries[0].severity, Some("degraded"));
        assert_eq!(health_http_status(overall), 200);
    }

    #[tokio::test]
    async fn critical_timeout_fails_readiness() {
        let registry = HealthCheckRegistry::new();
        registry.register_readiness_with_timeout(
            Arc::new(StaticContributor {
                name: "queue",
                ready: true,
                severity: ReadinessSeverity::Critical,
                version: None,
                delay: Duration::from_millis(100),
            }),
            Duration::from_millis(20),
        );
        let (entries, overall) = registry.evaluate().await;
        assert_eq!(overall, "fail");
        assert!(entries[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("timed out after 20ms"));
    }

    #[tokio::test]
    async fn degraded_timeout_only_warns() {
        let registry = HealthCheckRegistry::new();
        registry.register_readiness_with_timeout(
            Arc::new(StaticContributor {
                name: "presence",
                ready: true,
                severity: ReadinessSeverity::Degraded,
                version: None,
                delay: Duration::from_millis(100),
            }),
            Duration::from_millis(20),
        );
        let (entries, overall) = registry.evaluate().await;
        assert_eq!(overall, "warn");
        assert_eq!(entries[0].status, "warn");
        assert_eq!(health_http_status(overall), 200);
    }

    #[tokio::test]
    async fn draining_overrides_readiness_with_503() {
        let registry = HealthCheckRegistry::new();
        registry.register_readiness(Arc::new(StaticContributor {
            name: "database",
            ready: true,
            severity: ReadinessSeverity::Critical,
            version: None,
            delay: Duration::ZERO,
        }));
        registry.set_draining(true);
        let (entries, overall) = registry.evaluate().await;
        assert_eq!(overall, "fail");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "host");
        assert_eq!(health_http_status(overall), 503);
    }

    #[tokio::test]
    async fn mixed_critical_and_degraded_dominates_fail() {
        let registry = HealthCheckRegistry::new();
        registry.register_readiness(Arc::new(StaticContributor {
            name: "cache",
            ready: false,
            severity: ReadinessSeverity::Degraded,
            version: None,
            delay: Duration::ZERO,
        }));
        registry.register_readiness(Arc::new(StaticContributor {
            name: "database",
            ready: false,
            severity: ReadinessSeverity::Critical,
            version: None,
            delay: Duration::ZERO,
        }));
        let (_entries, overall) = registry.evaluate().await;
        assert_eq!(overall, "fail");
    }
}
