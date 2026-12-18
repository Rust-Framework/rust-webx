//! Administrative quota inspection and reconciliation.
//!
//! The data-plane port is [`IQuotaStore`](webx_ai::IQuotaStore); operators and
//! management surfaces interact through this separate [`IQuotaAdmin`] port so the
//! data path and the control path can be authenticated and scaled independently.
//! The framework ships no HTTP admin backend; the host binds this port behind
//! its own protected management surface.

use webx_ai::QuotaKey;

/// Snapshot of a quota key's current counters, for admin/observability reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct QuotaSnapshot {
    /// Requests charged in the current fixed minute.
    pub minute_requests: u64,
    /// Tokens charged in the current fixed minute.
    pub minute_tokens: u64,
    /// Tokens charged in the current UTC day.
    pub day_tokens: u64,
    /// Concurrent streams held right now.
    pub concurrency: u32,
    /// Spend charged in micro-USD.
    pub spent_micros: u64,
    /// Active leases (settle/release pending) recorded for this key.
    pub active_leases: u32,
}

/// Control-plane operations on a quota store.
///
/// These methods must never be called from the request hot path: they scan the
/// active lease set or read multiple counters. Reconciliation reclaims slots
/// held by leases whose TTL has expired (the estimate itself stays charged,
/// matching the conservative accounting rule of the data-plane port).
#[async_trait::async_trait]
pub trait IQuotaAdmin: Send + Sync {
    /// Release concurrency slots held by expired leases for `key`.
    ///
    /// Returns the number of leases reclaimed. A missing key is a no-op.
    async fn reclaim_expired(&self, key: &QuotaKey) -> Result<usize, webx_ai::QuotaError>;

    /// Read the current counters for `key`.
    async fn snapshot(&self, key: &QuotaKey) -> Result<QuotaSnapshot, webx_ai::QuotaError>;
}
