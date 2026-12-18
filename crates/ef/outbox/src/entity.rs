//! The durable outbox and inbox rows.
//!
//! # Outbox row state machine
//!
//! * `delivered_at IS NULL AND dead_lettered_at IS NULL` — pending;
//! * claimed by a dispatcher when `next_attempt_at <= now` and the lease
//!   (`locked_until`) is expired or was never taken;
//! * `delivered_at` is set after the event handlers succeeded;
//! * `dead_lettered_at` is set after `max_attempts` failures (or when no
//!   handler is registered for the event name);
//! * rows are purged by the worker after the retention window.
//!
//! `locked_until = 0` means "never claimed" (there is no SQL `NULL` lease: the
//! column is a non-null Unix-seconds timestamp, so the expired-lease test is
//! `locked_until <= now`).
//!
//! # Inbox row state machine
//!
//! A consumer claims an incoming message by `(consumer, event_id)`. The row
//! starts `in_progress`; a successful handler commits it (`committed`), and
//! every later delivery resolves to duplicate. A failed handler or a crash
//! releases the lease; after the lease expires the redelivery can claim the row
//! again. Committed rows are purged after the retention window.
//!
//! The schema comes from the entities and is materialized by the official
//! rust-ef migration tooling — never hand-written DDL.

use rust_ef::prelude::*;

/// Inbox row state: the message is claimed and the handler has not committed.
pub const INBOX_STATE_PENDING: &str = "pending";

/// Inbox row state: another delivery is still processing.
pub const INBOX_STATE_IN_PROGRESS: &str = "in_progress";

/// Inbox row state: the handler succeeded and the message is committed.
pub const INBOX_STATE_COMMITTED: &str = "committed";

/// One queued event awaiting delivery.
#[derive(Debug, Clone, EntityType)]
#[table("webx_outbox")]
pub struct OutboxMessage {
    /// Application-assigned primary key (a deterministic id makes producer
    /// retries idempotent: a duplicate insert is a `UniqueViolation`).
    #[primary_key]
    #[max_length(36)]
    pub id: String,
    /// Stable event name (`IEventRequest::event_name`).
    #[required]
    #[max_length(128)]
    #[index]
    pub event_name: String,
    /// JSON payload handed back to the event handlers.
    #[required]
    pub payload: String,
    /// Failed delivery attempts so far.
    #[required]
    pub attempts: i32,
    /// Earliest Unix-seconds time for the next delivery attempt.
    #[required]
    #[index]
    pub next_attempt_at: i64,
    /// Lease deadline (Unix seconds); `0` means the row was never claimed.
    #[required]
    pub locked_until: i64,
    /// Unix-seconds time the event handlers succeeded.
    pub delivered_at: Option<i64>,
    /// Unix-seconds time the row was dead-lettered.
    pub dead_lettered_at: Option<i64>,
    /// Last delivery error (truncated; never secrets or full payloads).
    pub last_error: Option<String>,
    /// Row creation time (Unix seconds).
    #[required]
    pub created_at: i64,
    /// Partition key for ordered delivery: same-key rows stay sequential,
    /// different keys may run concurrently. `None` when the producer declared
    /// no affinity.
    pub partition_key: Option<String>,
}

/// One consumed inbox message.
///
/// The primary key is the encoded `(consumer, event_id)` pair so a duplicate
/// INSERT can only be a unique-constraint violation; `consumer` and `event_id`
/// are indexed for lookup and reporting.
#[derive(Debug, Clone, EntityType)]
#[table("webx_inbox")]
pub struct InboxMessage {
    /// Encoded primary key: `{consumer}:{event_id}`.
    #[primary_key]
    #[max_length(256)]
    pub id: String,
    /// Consumer identifier owning the claim.
    #[required]
    #[max_length(128)]
    #[index]
    pub consumer: String,
    /// Producer-assigned event identity, unique per delivered message.
    #[required]
    #[max_length(128)]
    #[index]
    pub event_id: String,
    /// Stable event name (`IEventRequest::event_name`).
    #[required]
    #[max_length(128)]
    pub event_name: String,
    /// JSON payload handed to the event handler.
    #[required]
    pub payload: String,
    /// Partition key the message arrived on, if declared.
    pub partition_key: Option<String>,
    /// [`INBOX_STATE_PENDING`], [`INBOX_STATE_IN_PROGRESS`] or
    /// [`INBOX_STATE_COMMITTED`].
    #[required]
    #[max_length(16)]
    pub state: String,
    /// Lease deadline (Unix seconds); `0` means the row is not leased.
    #[required]
    pub locked_until: i64,
    /// Claim attempts so far.
    #[required]
    pub attempts: i32,
    /// Row creation time (Unix seconds).
    #[required]
    pub created_at: i64,
    /// Unix-seconds time the handler committed the message.
    pub committed_at: Option<i64>,
    /// Last handler error (truncated; never secrets or full payloads).
    pub last_error: Option<String>,
}

/// Encode the inbox primary key for a `(consumer, event_id)` pair.
pub fn inbox_key(consumer: &str, event_id: &str) -> String {
    format!("{consumer}:{event_id}")
}

/// Register [`OutboxMessage`] in an application `DbContext` model.
///
/// Call it from the same place the application registers its own entities
/// (`ctx.set::<T>()`), before `bootstrap`/`migrate`; the outbox table is then
/// created and migrated by the official rust-ef tooling.
pub fn register_outbox_model(ctx: &mut rust_ef::db_context::DbContext) {
    ctx.set::<OutboxMessage>();
}

/// Register [`InboxMessage`] in an application `DbContext` model.
pub fn register_inbox_model(ctx: &mut rust_ef::db_context::DbContext) {
    ctx.set::<InboxMessage>();
}

/// Register both consistency tables (`webx_outbox`, `webx_inbox`).
pub fn register_consistency_model(ctx: &mut rust_ef::db_context::DbContext) {
    register_outbox_model(ctx);
    register_inbox_model(ctx);
}
