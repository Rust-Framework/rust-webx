//! Transactional outbox + inbox for `rust-webx` events, over `rust-ef`.
//!
//! The contract, the dispatcher and the in-memory stores live in the framework
//! crate [`webx_outbox`]; this adapter adds the pieces that must be
//! bound to the application's database:
//!
//! * the **producer** helper [`OutboxDbContextExt`], which writes the outbox row
//!   **in the same transaction as the business data** — an event is published
//!   if and only if the business change commits;
//! * the durable **outbox** store [`EfOutbox`] behind the framework [`IOutbox`]
//!   port;
//! * the durable **inbox** store [`EfInbox`] behind the framework
//!   [`IInboxStore`] port, with the consumer-side [`InboxDbContextExt`] that
//!   keeps the claim row, business write and commit on one transaction;
//! * the durable **dead-letter** store [`EfDeadLetterStore`] behind
//!   [`IDeadLetterStore`]; replay stays protected by the framework's
//!   [`DeadLetterReplayService`] and [`IReplayAuthorizer`] gate.
//!
//! ```text
//! use webx_outbox_ef::{register_consistency_model, OutboxDbContextExt, OutboxEfHostBuilderExt};
//!
//! // once, where the DbContext model is registered
//! register_consistency_model(&mut ctx);
//!
//! // in the handler: one transaction, one commit
//! ctx.use_transaction(|ctx| async move {
//!     ctx.add(order);
//!     ctx.enqueue_outbox(&OrderPlaced { order_id })?;
//!     ctx.save_changes().await
//! })
//! .await?;
//!
//! // in the host
//! Host::builder().add_outbox_ef(OutboxOptions::default());
//! ```
//!
//! [`OutboxDispatcher`] is a
//! [`PeriodicBackgroundService`](webx_core::hosted::PeriodicBackgroundService):
//! each tick claims due rows with a lease + compare-and-set (so two instances
//! never dispatch the same row), delivers each row through the process's
//! `#[handler] IEventHandler<T>` registrations or the registered
//! `IEventPublisher` relay, and marks it delivered or retries with exponential
//! backoff until the dead-letter threshold.
//!
//! # Semantics
//!
//! * **At-least-once delivery**: the handler runs before `delivered_at` is
//!   set, so a crash in between re-delivers the event — handlers must be
//!   idempotent.
//! * **Same transaction, no second connection**: producers enqueue on their own
//!   `DbContext`; the worker resolves an owned context per storage operation.
//! * **Bounded work**: `BatchSize` rows per tick, `LeaseSeconds` reclaim for a
//!   crashed worker, `MaxAttempts` before dead-letter, `RetentionDays` cleanup.
//! * **Schema**: the [`MIGRATIONS`] set (`0001_outbox_init`) creates
//!   `webx_outbox` and `webx_inbox`; assemble it with the other adapter
//!   migrations in a `MigrationSet`, write the scripts and run
//!   `ctx.migrate(dir)`. `ensure_created`/`bootstrap` are test-only shortcuts.
//!
//! # Migrations
//!
//! [`MIGRATIONS`] covers the two consistency tables. The dead-letter queue
//! reuses `webx_outbox` (rows flagged by `dead_lettered_at`); it has no
//! separate table. See `rust_webx_ef_migrations::MigrationSet` for assembly.

mod ef_dlq;
mod ef_inbox;
mod ef_outbox;
mod entity;
mod migrations;
mod register;

pub use ef_dlq::EfDeadLetterStore;
pub use ef_inbox::{EfInbox, InboxDbContextExt};
pub use ef_outbox::{EfOutbox, OutboxDbContextExt};
pub use entity::{
    inbox_key, register_consistency_model, register_inbox_model, register_outbox_model,
    InboxMessage, OutboxMessage,
};
pub use migrations::{INBOX_COLUMNS, MIGRATIONS, MIGRATION_ID, OUTBOX_COLUMNS};
pub use register::{OutboxEfHostBuilderExt, OutboxEfServiceCollectionExt};
pub use webx_outbox::{
    DeadLetterEntry, DeadLetterReplayService, DenyAllReplayAuthorizer, IDeadLetterStore,
    IInboxStore, IOutbox, IReplayAuthorizer, InMemoryInbox, InMemoryOutbox, InboxClaim,
    InboxProcessor, OutboxDispatcher, OutboxEntry, OutboxOptions, OutboxRelay, OutboxRelayOptions,
    PartitionedOutboxEntry,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_surface_is_reexported() {
        let _ = std::any::type_name::<EfOutbox>();
        let _ = std::any::type_name::<EfInbox>();
        let _ = std::any::type_name::<EfDeadLetterStore>();
        let _ = std::any::type_name::<OutboxDispatcher>();
        let _ = std::any::type_name::<OutboxOptions>();
        let _ = std::any::type_name::<OutboxRelayOptions>();
        let _ = std::any::type_name::<OutboxEntry>();
        let _ = std::any::type_name::<PartitionedOutboxEntry>();
        let _ = std::any::type_name::<OutboxMessage>();
        let _ = std::any::type_name::<InboxMessage>();
        fn assert_trait<T: ?Sized>() {}
        assert_trait::<dyn IOutbox>();
        assert_trait::<dyn IInboxStore>();
        assert_trait::<dyn IDeadLetterStore>();
        fn assert_host_ext<T: OutboxEfHostBuilderExt>() {}
        assert_host_ext::<webx_host::server::HostBuilder>();
        fn assert_collection_ext<T: OutboxEfServiceCollectionExt>() {}
        assert_collection_ext::<rust_dix::ServiceCollection>();
    }
}
