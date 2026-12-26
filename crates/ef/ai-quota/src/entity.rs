//! Durable quota counter and lease rows.
//!
//! The split mirrors the framework's reserve → settle/release port:
//!
//! * [`QuotaCounterEntity`] holds the fixed-window counters per
//!   `(key, window_kind, window_start)`. The concurrency slot and the spend
//!   budget are kept on their own window rows so every dimension is one
//!   conditional counter update; there is no per-request process-local state.
//! * [`QuotaLeaseEntity`] holds one reservation: its estimate, slot, state
//!   machine and lease deadline. Settled/released/expired rows stay readable
//!   for replay and audit; this crate ships no ledger or reconciliation.
//!
//! The schema comes from the entities and is materialized by the official
//! rust-ef migration tooling — never hand-written DDL.

use rust_ef::db_context::DbContext;
use rust_ef::prelude::*;

/// Fixed window: requests and tokens in the current minute.
pub const WINDOW_MINUTE: &str = "minute";
/// Fixed window: tokens in the current UTC day.
pub const WINDOW_DAY: &str = "day";
/// Counter row holding the live concurrency slots for the key.
pub const WINDOW_CONCURRENCY: &str = "concurrency";
/// Counter row holding the live spend budget (micro-USD) for the key.
pub const WINDOW_BUDGET: &str = "budget";

/// Lease state: the request is in flight and holds its estimate/slot.
pub const LEASE_ACTIVE: &str = "active";
/// Lease state: settled; the estimate was replaced by real usage/cost.
pub const LEASE_SETTLED: &str = "settled";
/// Lease state: released before producing billable output; estimate refunded.
pub const LEASE_RELEASED: &str = "released";
/// Lease state: expired past its deadline; the slot was reclaimed.
pub const LEASE_EXPIRED: &str = "expired";

/// One fixed-window counter row for a quota key.
///
/// The primary key is the logical composite `(key, window_kind, window_start)`.
/// `window_start` is a Unix-seconds window boundary; the concurrency and
/// budget rows use `window_start = 0` because they are not windowed.
#[derive(Debug, Clone, EntityType)]
#[table("ai_quota_counters")]
pub struct QuotaCounterEntity {
    /// Encoded [`QuotaKey`](webx_ai::QuotaKey) identity.
    #[primary_key]
    #[max_length(256)]
    pub key: String,
    /// [`WINDOW_MINUTE`] / [`WINDOW_DAY`] / [`WINDOW_CONCURRENCY`] /
    /// [`WINDOW_BUDGET`].
    #[primary_key]
    #[max_length(16)]
    pub window_kind: String,
    /// Window boundary (Unix seconds); `0` for non-windowed rows.
    #[primary_key]
    pub window_start: i64,
    /// Reserved requests in the minute window.
    #[required]
    pub requests: i64,
    /// Reserved tokens in the minute/day window.
    #[required]
    pub tokens: i64,
    /// Reserved spend in micro-USD on the budget row.
    #[required]
    pub cost_micros: i64,
    /// Live concurrency slots on the concurrency row.
    #[required]
    pub concurrent: i64,
}

/// One quota reservation lease.
///
/// `expires_at` is a Unix-seconds lease deadline: after it the slot is
/// reclaimable by [`crate::EfQuotaStore::expire_stale`]. `idempotency_key`
/// is `NULL` when the request carried no idempotency key; a repeated active
/// lease with the same `(key, idempotency_key)` replays the original
/// reservation without counting again.
#[derive(Debug, Clone, EntityType)]
#[table("ai_quota_leases")]
pub struct QuotaLeaseEntity {
    /// Lease id (UUID v4), also the settle/release idempotency handle.
    #[primary_key]
    #[max_length(36)]
    pub lease_id: String,
    /// Encoded [`QuotaKey`](webx_ai::QuotaKey) identity.
    #[required]
    #[max_length(256)]
    #[index]
    pub key: String,
    /// Client-supplied idempotency key, if any.
    #[max_length(256)]
    pub idempotency_key: Option<String>,
    /// Tokens charged at reservation time.
    #[required]
    pub reserved_tokens: i64,
    /// Cost charged at reservation time, in micro-USD.
    #[required]
    pub reserved_cost_micros: i64,
    /// Concurrency slots held by the lease.
    #[required]
    pub concurrency_streams: i32,
    /// [`LEASE_ACTIVE`] / [`LEASE_SETTLED`] / [`LEASE_RELEASED`] /
    /// [`LEASE_EXPIRED`].
    #[required]
    #[max_length(16)]
    pub status: String,
    /// Lease deadline (Unix seconds).
    #[required]
    pub expires_at: i64,
    /// Row creation time (Unix seconds).
    #[required]
    pub created_at: i64,
}

/// Register both quota entities in an application `DbContext` model.
///
/// Call it from the same place the application registers its own entities
/// (`ctx.set::<T>()`), before `bootstrap`/`migrate`; the quota tables are
/// then created and migrated by the official rust-ef tooling.
pub fn register_quota_model(ctx: &mut DbContext) {
    ctx.set::<QuotaCounterEntity>();
    ctx.set::<QuotaLeaseEntity>();
}
