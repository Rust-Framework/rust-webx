//! Audit port: [`IAuditSink`], the bounded async implementation and default
//! redaction.
//!
//! An audit record is a security/compliance event: actor, tenant, trace,
//! resource, action and a free-form detail. Business code hands a record to an
//! injected sink; the sink port is non-blocking by contract: `record()`
//! enqueues or drops and returns immediately, draining and persistence happen
//! off the business success path. A sink that fails or runs slow must never
//! turn a successful business operation into a failure.
//!
//! The default sink is the no-op [`NoopAuditSink`]: audit is disabled unless an
//! implementation (or the bounded queue below) is injected. No record, queue
//! or worker is created when nothing is registered.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

use crate::metrics::IMeter;

/// Redaction placeholder written over sensitive values.
pub const REDACTED: &str = "***";

/// An audit record handed to an [`IAuditSink`].
///
/// Sensitive free-form values are redacted on the way out
/// ([`redact_record`]); callers must still avoid putting raw secrets in
/// `detail`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuditRecord {
    /// Stable event name, e.g. `order.approved`.
    pub event: String,
    /// Acting principal id; `None` for a system/anonymous action.
    pub actor: Option<String>,
    /// Tenant id the action belongs to; `None` when not tenant-scoped.
    pub tenant: Option<String>,
    /// Trace id joined from the request context.
    pub trace_id: Option<String>,
    /// Affected resource identifier.
    pub resource: Option<String>,
    /// Action taken (approve/revoke/…).
    pub action: Option<String>,
    /// Free-form human-readable detail.
    pub detail: Option<String>,
    /// Additional structured metadata.
    pub metadata: Vec<(String, String)>,
}

/// Audit sink port.
///
/// Implementations must be non-blocking: [`record`](Self::record) returns
/// immediately after enqueueing or dropping; slow or failing persistence is
/// isolated from the business path and reported through metrics/logs.
pub trait IAuditSink: fmt::Debug + Send + Sync {
    /// Enqueue one record. Never blocks the business caller on I/O.
    fn record(&self, record: AuditRecord);
}

/// Disabled sink: every record is dropped silently. The framework default.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopAuditSink;

impl IAuditSink for NoopAuditSink {
    fn record(&self, _record: AuditRecord) {}
}

// ---------------------------------------------------------------------------
// Redaction
// ---------------------------------------------------------------------------

const SENSITIVE_KEYS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "cookie",
    "authorization",
    "auth",
    "api_key",
    "apikey",
    "access_key",
    "refresh_token",
    "client_secret",
    "private_key",
    "jwt",
];

/// Whether a metadata key names a sensitive field.
pub fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SENSITIVE_KEYS.iter().any(|sensitive| {
        lower == *sensitive || lower.starts_with(sensitive) || lower.ends_with(sensitive)
    }) || lower.ends_with("_key")
        || lower.ends_with("_token")
        || lower.starts_with("secret")
}

/// Redact sensitive values inside a record, returning a copy.
///
/// Metadata entries whose key looks sensitive are replaced wholesale; other
/// metadata values and the detail text are scrubbed of Bearer tokens, JWT-shaped
/// strings and cookie assignments.
pub fn redact_record(mut record: AuditRecord) -> AuditRecord {
    record.metadata = record
        .metadata
        .into_iter()
        .map(|(key, value)| {
            if is_sensitive_key(&key) {
                (key, REDACTED.to_string())
            } else {
                (key, redact_value(value))
            }
        })
        .collect();
    record.detail = record.detail.map(redact_value);
    record
}

/// Scrub a free-form value of embedded secrets.
pub fn redact_value(value: String) -> String {
    let mut out = value;
    // `Bearer <token>` / `bearer <token>` header-like values.
    if let Some(regex) = bearer_regex() {
        out = regex.replace_all(&out, "Bearer ***").into_owned();
    }
    // Compact JWT: three base64url segments separated by dots.
    if let Some(regex) = jwt_regex() {
        out = regex.replace_all(&out, "***").into_owned();
    }
    // `cookie=<value>` / `Cookie: <value>` assignments.
    if let Some(regex) = cookie_regex() {
        out = regex.replace_all(&out, "cookie=***").into_owned();
    }
    out
}

fn bearer_regex() -> Option<&'static regex::Regex> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"(?i)bearer\s+[A-Za-z0-9._~+/=-]+").unwrap());
    RE.get()
}

fn jwt_regex() -> Option<&'static regex::Regex> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}").unwrap()
    });
    RE.get()
}

fn cookie_regex() -> Option<&'static regex::Regex> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"(?i)cookie\s*[:=]\s*[^\s;,]+").unwrap());
    RE.get()
}

// ---------------------------------------------------------------------------
// Bounded async queue
// ---------------------------------------------------------------------------

/// What the queue does when it reaches capacity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AuditDropPolicy {
    /// Reject the newest record; the older queued records stay.
    #[default]
    DropNewest,
    /// Evict the oldest record to make room for the new one.
    DropOldest,
}

/// Configuration for [`BoundedAuditSink`].
#[derive(Clone)]
pub struct BoundedAuditSinkConfig {
    /// Queue capacity. Records beyond it follow `drop_policy`.
    pub capacity: usize,
    /// Eviction strategy when the queue is full.
    pub drop_policy: AuditDropPolicy,
    /// Optional meter for accepted/dropped counters and queue depth.
    pub meter: Option<Arc<dyn IMeter>>,
    /// Apply [`redact_record`] before enqueueing. Defaults to `true`.
    pub redact: bool,
}

impl Default for BoundedAuditSinkConfig {
    fn default() -> Self {
        Self {
            capacity: 1024,
            drop_policy: AuditDropPolicy::DropNewest,
            meter: None,
            redact: true,
        }
    }
}

impl fmt::Debug for BoundedAuditSinkConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoundedAuditSinkConfig")
            .field("capacity", &self.capacity)
            .field("drop_policy", &self.drop_policy)
            .field("redact", &self.redact)
            .field("meter", &self.meter.is_some())
            .finish()
    }
}

/// Bounded, non-blocking audit queue that drains to an injected downstream sink.
///
/// `record()` applies redaction (when enabled), then enqueues to an in-memory
/// deque. A dedicated worker pulls the deque and calls the downstream sink. A
/// full queue drops records per the configured policy and increments the drop
/// counter; the business caller never waits on the downstream sink.
pub struct BoundedAuditSink {
    queue: Arc<Mutex<VecDeque<AuditRecord>>>,
    capacity: usize,
    drop_policy: AuditDropPolicy,
    meter: Option<Arc<dyn IMeter>>,
    redact: bool,
    accepted: AtomicU64,
    dropped: AtomicU64,
    notify: Arc<Notify>,
    shutdown: Arc<Notify>,
}

impl fmt::Debug for BoundedAuditSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoundedAuditSink")
            .field("capacity", &self.capacity)
            .field("drop_policy", &self.drop_policy)
            .field("accepted", &self.accepted.load(Ordering::Relaxed))
            .field("dropped", &self.dropped.load(Ordering::Relaxed))
            .finish()
    }
}

impl BoundedAuditSink {
    /// Build the enqueueing sink without a drain worker.
    ///
    /// Tests use this to exercise the bounded queue, drop policy and redaction
    /// deterministically; production wiring calls [`Self::spawn`], which starts
    /// the drain worker.
    pub fn new(config: BoundedAuditSinkConfig) -> Arc<Self> {
        Arc::new(Self {
            queue: Arc::new(Mutex::new(VecDeque::new())),
            capacity: config.capacity.max(1),
            drop_policy: config.drop_policy,
            meter: config.meter,
            redact: config.redact,
            accepted: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            notify: Arc::new(Notify::new()),
            shutdown: Arc::new(Notify::new()),
        })
    }

    /// Spawn the drain worker and return the enqueueing sink.
    ///
    /// `downstream` receives drained records; it must itself be non-blocking.
    pub fn spawn(config: BoundedAuditSinkConfig, downstream: Arc<dyn IAuditSink>) -> Arc<Self> {
        let sink = Self::new(config);
        let worker_queue = Arc::clone(&sink.queue);
        let worker_notify = Arc::clone(&sink.notify);
        let worker_shutdown = Arc::clone(&sink.shutdown);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = worker_shutdown.notified() => break,
                    _ = worker_notify.notified() => {}
                }
                while let Some(record) = worker_queue
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .pop_front()
                {
                    downstream.record(record);
                }
            }
            // Drain anything still queued before exiting.
            while let Some(record) = worker_queue
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .pop_front()
            {
                downstream.record(record);
            }
        });
        sink
    }

    /// Number of records accepted since startup.
    pub fn accepted_count(&self) -> u64 {
        self.accepted.load(Ordering::Relaxed)
    }

    /// Number of records dropped by the queue since startup.
    pub fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Current queued depth.
    pub fn queue_depth(&self) -> usize {
        self.queue.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    /// Signal the drain worker to stop and flush the remaining queue.
    pub fn shutdown(&self) {
        self.shutdown.notify_one();
    }

    fn record_metric(&self, outcome: &str) {
        if let Some(meter) = &self.meter {
            meter
                .counter("webx_audit_events_total", &[("outcome", outcome)])
                .inc();
        }
    }

    fn record_depth(&self) {
        if let Some(meter) = &self.meter {
            meter
                .gauge("webx_audit_queue_depth", &[])
                .set(self.queue_depth() as f64);
        }
    }
}

impl IAuditSink for BoundedAuditSink {
    fn record(&self, record: AuditRecord) {
        let record = if self.redact {
            redact_record(record)
        } else {
            record
        };

        // Lock the deque only to enqueue or evict. Metrics are recorded after
        // the guard is released: the queue mutex is not reentrant, and taking
        // it again from `queue_depth()` would deadlock under contention.
        let outcome: &str = {
            let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
            if queue.len() >= self.capacity {
                match self.drop_policy {
                    AuditDropPolicy::DropNewest => {
                        self.dropped.fetch_add(1, Ordering::Relaxed);
                        tracing::warn!(
                            audit_queue_depth = queue.len(),
                            audit_capacity = self.capacity,
                            "audit queue full; newest record dropped"
                        );
                        "dropped"
                    }
                    AuditDropPolicy::DropOldest => {
                        queue.pop_front();
                        self.dropped.fetch_add(1, Ordering::Relaxed);
                        queue.push_back(record);
                        self.accepted.fetch_add(1, Ordering::Relaxed);
                        "accepted"
                    }
                }
            } else {
                queue.push_back(record);
                self.accepted.fetch_add(1, Ordering::Relaxed);
                "accepted"
            }
        };

        self.record_metric(outcome);
        self.record_depth();
        self.notify.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::MemoryMeter;

    #[derive(Default, Debug)]
    struct CollectingSink {
        records: Mutex<Vec<AuditRecord>>,
    }

    impl IAuditSink for CollectingSink {
        fn record(&self, record: AuditRecord) {
            self.records.lock().unwrap().push(record);
        }
    }

    fn sample_record() -> AuditRecord {
        AuditRecord {
            event: "order.approved".into(),
            actor: Some("user-1".into()),
            tenant: Some("acme".into()),
            trace_id: Some("trace-1".into()),
            resource: Some("order-9".into()),
            action: Some("approve".into()),
            detail: Some("approved by user-1".into()),
            metadata: vec![
                ("reason".into(), "manager".into()),
                ("api_key".into(), "secret-123".into()),
                ("authorization".into(), "Bearer abc.def.ghi".into()),
                ("note".into(), "cookie=session=xyz; other=1".into()),
            ],
        }
    }

    #[test]
    fn redact_masks_sensitive_keys_and_embedded_secrets() {
        let redacted = redact_record(sample_record());
        let metadata: std::collections::HashMap<_, _> = redacted.metadata.into_iter().collect();
        assert_eq!(metadata.get("api_key").map(String::as_str), Some(REDACTED));
        assert_eq!(
            metadata.get("authorization").map(String::as_str),
            Some(REDACTED)
        );
        assert_eq!(metadata.get("reason").map(String::as_str), Some("manager"));
        assert_eq!(
            metadata.get("note").map(String::as_str),
            Some("cookie=***; other=1")
        );
        assert_eq!(redacted.detail.as_deref(), Some("approved by user-1"));
    }

    #[test]
    fn sensitive_key_detection_covers_common_names() {
        for key in [
            "token",
            "client_secret",
            "refresh_token",
            "aws_access_key",
            "password",
            "cookie",
        ] {
            assert!(is_sensitive_key(key), "{key} should be sensitive");
        }
        for key in ["reason", "order_id", "approval_code"] {
            assert!(!is_sensitive_key(key), "{key} should not be sensitive");
        }
    }

    #[tokio::test]
    async fn bounded_queue_accepts_and_drains_records() {
        let downstream = Arc::new(CollectingSink::default());
        let sink = BoundedAuditSink::spawn(
            BoundedAuditSinkConfig {
                capacity: 8,
                ..Default::default()
            },
            Arc::clone(&downstream) as Arc<dyn IAuditSink>,
        );

        for i in 0..5 {
            let mut record = sample_record();
            record.event = format!("event-{i}");
            sink.record(record);
        }

        // Let the drain worker catch up.
        for _ in 0..50 {
            if downstream.records.lock().unwrap().len() == 5 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(downstream.records.lock().unwrap().len(), 5);
        assert_eq!(sink.accepted_count(), 5);
        assert_eq!(sink.dropped_count(), 0);
    }

    #[test]
    fn full_queue_drops_newest_and_counts_drops() {
        let meter = Arc::new(MemoryMeter::default());
        let sink = BoundedAuditSink::new(BoundedAuditSinkConfig {
            capacity: 2,
            drop_policy: AuditDropPolicy::DropNewest,
            meter: Some(Arc::clone(&meter) as Arc<dyn IMeter>),
            redact: false,
        });

        for i in 0..6 {
            let mut record = sample_record();
            record.event = format!("event-{i}");
            sink.record(record);
        }

        assert_eq!(sink.accepted_count(), 2);
        assert_eq!(sink.dropped_count(), 4);
        let dropped = meter.counter_value("webx_audit_events_total", &[("outcome", "dropped")]);
        assert_eq!(dropped, 4);
    }

    #[test]
    fn drop_oldest_evicts_queued_records() {
        let sink = BoundedAuditSink::new(BoundedAuditSinkConfig {
            capacity: 2,
            drop_policy: AuditDropPolicy::DropOldest,
            meter: None,
            redact: false,
        });

        for i in 0..6 {
            let mut record = sample_record();
            record.event = format!("event-{i}");
            sink.record(record);
        }

        // Every record enters the queue; four oldest are evicted under pressure.
        assert_eq!(sink.accepted_count(), 6);
        assert_eq!(sink.dropped_count(), 4);
    }

    #[test]
    fn noop_sink_drops_everything() {
        let sink = NoopAuditSink;
        sink.record(sample_record());
        // No panic, no state: disabled by default.
    }
}
