# rust-webx-ai-quota-ef

Durable, cross-process AI quota lease and counter store implementing
`webx_ai::IQuotaStore` over rust-ef. The contract, state machine and outbox event
format are documented in `docs/design/ai-contracts.md` §6.

## Tables

- `ai_quota_counters` — fixed-window counters, composite primary key
  `(key, window_kind, window_start)`; windows: `minute`, `day`, `concurrency`,
  `budget`.
- `ai_quota_leases` — one reservation lease (`lease_id` PK), with estimate, slot,
  state (`active` / `settled` / `released` / `expired`), deadline and optional
  idempotency key.

## Reserve paths

- `reserve` — plain reservation; no replay.
- `reserve_idempotent(request, idempotency_key)` — operation-boundary reservation.
  While an active lease carrying the same `(key, idempotency_key)` exists, the
  original reservation is replayed without counting the estimate again; an empty
  or whitespace-only key is rejected with `QuotaError::Invalid` (400). Stores
  without replay support fail closed with `QuotaError::Unavailable` (503).

## Register the model and the store

```rust,ignore
use rust_dix::ScopeFactory;
use rust_webx_ai_quota_ef::{register_quota_model, EfQuotaStore, EfQuotaOptions};

// once, where the DbContext model is registered (before migrate)
register_quota_model(&mut ctx);

let store = Arc::new(EfQuotaStore::new(
    services,
    Arc::clone(&policy),
    EfQuotaOptions::default(),
));
```

For an async policy lookup, use `EfQuotaStore::with_cached_policy` with a
`CachedQuotaPolicy`; a refresh failure fails closed with `QuotaError::Unavailable`.

## Migrations

The [`MIGRATIONS`](rust_webx_ai_quota_ef::MIGRATIONS) set
(`0040_ai_quota_init`) creates both quota tables with per-dialect DDL for
SQLite, PostgreSQL and MySQL. Assemble it with the other adapter sets into a
`MigrationSet`, write the scripts for the target dialect, and run `ctx.migrate(dir)`:

```rust,ignore
use rust_webx_ef_migrations::{MigrationSet, SqlDialect};
use rust_webx_ai_quota_ef::MIGRATIONS;

let set = MigrationSet::new().with(MIGRATIONS)?;
set.write_to(Path::new("db/migrations"), SqlDialect::Postgres)?;
// ctx.migrate("db/migrations").await?;
```

`ensure_created` / `bootstrap` are test-only shortcuts; production schema changes
go through versioned migrations.
