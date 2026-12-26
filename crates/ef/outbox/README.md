# rust-webx-outbox-ef

Transactional outbox + inbox durable adapter for [rust-webx](https://github.com/Rust-Framework/rust-webx),
backed by [rust-ef](https://github.com/Rust-Framework/rust-ef).

The framework contract, dispatcher and in-memory stores live in `rust-webx-outbox`; this
adapter binds them to the application's database:

- `EfOutbox` implements `webx_outbox::IOutbox` on the `webx_outbox` table;
- `EfInbox` implements `webx_outbox::IInboxStore` on the `webx_inbox` table;
- `EfDeadLetterStore` implements `webx_outbox::IDeadLetterStore`; dead-letter replay
  stays behind the framework's `DeadLetterReplayService` and `IReplayAuthorizer` gate.

## Register the model and the stores

```rust,ignore
use rust_webx_outbox_ef::{register_consistency_model, OutboxEfHostBuilderExt};

// once, where the DbContext model is registered (before migrate)
register_consistency_model(&mut ctx);

// in the host
Host::builder().add_outbox_ef(OutboxOptions::default());
```

`add_outbox_ef` registers `Arc<dyn IOutbox>`, `Arc<dyn IInboxStore>` and
`Arc<dyn IDeadLetterStore>` and, when `options.enabled`, the framework
`OutboxDispatcher`. The application registers its scoped `DbContext` with rust-ef's
`add_dbcontext`; each store resolves an owned context from a fresh DI scope per storage
operation.

## Migrations

The [`MIGRATIONS`](rust_webx_outbox_ef::MIGRATIONS) set (`0001_outbox_init`) creates
`webx_outbox` and `webx_inbox`. The dead-letter queue reuses `webx_outbox` (rows flagged
by `dead_lettered_at`); it has no separate table. Assemble the sets of the adapters you
use into a `MigrationSet`, write the scripts, and run `ctx.migrate(dir)`:

```rust,ignore
use rust_webx_ef_migrations::{MigrationSet, SqlDialect};
use rust_webx_outbox_ef::MIGRATIONS;

let set = MigrationSet::new().with(MIGRATIONS)?;
set.write_to(Path::new("db/migrations"), SqlDialect::Sqlite)?;
// ctx.migrate("db/migrations").await?;
```

Each migration carries a per-dialect up/down script (SQLite / PostgreSQL /
MySQL); `write_to` materializes the variant for the dialect the caller is about
to migrate. MySQL 8.0 index DDL has no `IF NOT EXISTS` (it runs once after the
history check).

`ensure_created` / `bootstrap` are test-only shortcuts; production schema changes go
through versioned migrations.

## Enqueue in the same transaction as the business write

```rust,ignore
use rust_webx_outbox_ef::OutboxDbContextExt;

ctx.use_transaction(|ctx| async move {
    ctx.add(order);
    ctx.enqueue_outbox(&OrderPlaced { order_id })?;
    ctx.save_changes().await
})
.await?;
```

The outbox row commits (or rolls back) with the business data: an event is published if
and only if the business change commits. Deterministic ids make producer retries
idempotent — the duplicate insert fails with `UniqueViolation`, which the caller can treat
as "already queued".

## Consume with an inbox claim

On the consumer side, the claim row, the business write and the commit ride one transaction:

```rust,ignore
use rust_webx_outbox_ef::InboxDbContextExt;

let claim = ctx.claim_inbox(
    "order-projection",
    &event.event_id,
    &event.event_name(),
    &payload,
    event.partition_key.as_deref(),
    60,
)
.await?;

if claim == InboxClaim::Started {
    apply(&event, &mut ctx).await?;
    ctx.commit_inbox("order-projection", &event.event_id).await?;
}
// `Duplicate` means: already processed, or owned by another in-flight attempt — skip.
```

## Semantics

- **At-least-once delivery**: the handler runs before the row is completed, so a crash in
  between re-delivers the event — handlers must be idempotent.
- **Lease-based single-winner claim**: claiming is a lease + compare-and-set, so two
  dispatchers never deliver the same row; a crashed worker's rows are reclaimed after
  `lease_seconds`.
- **Same transaction, no second connection**: producers enqueue on their own `DbContext`;
  the worker resolves an owned context per storage operation.
- **Bounded work**: `BatchSize` rows per tick, `LeaseSeconds` reclaim for a crashed
  worker, `MaxAttempts` before dead-letter, `RetentionDays` cleanup.
- **Partition ordering**: rows declaring the same partition key stay sequential; rows
  on different keys may run concurrently, bounded by the `OutboxRelayOptions.max_concurrent_partitions` cap.
