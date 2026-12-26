# rust-webx-idempotency-ef

Durable `Idempotency-Key` store for [rust-webx](https://github.com/Rust-Framework/rust-webx),
backed by [rust-ef](https://github.com/Rust-Framework/rust-ef).

`EfIdempotencyStore` implements `webx_core::idempotency::IIdempotencyStore` on the
`webx_idempotency` table, so multiple application instances share reservations and
replay cached responses. Register `IdempotencyRecord` once
(`register_idempotency_model`), hand the application's `Arc<DbContextOptions>` to the
store, and enable the `Idempotency` configuration section.

```rust,ignore
let store = Arc::new(EfIdempotencyStore::new(Arc::clone(&db_options)));
host.use_idempotency(store, ttl);
```

The store uses a fencing token (`attempt`) and conditional updates: a reclaimed lease's late
completion/release cannot overwrite the new owner; `IdempotencyHousekeeping` purges expired rows in
bounded batches.

## Migrations

The [`MIGRATIONS`](rust_webx_idempotency_ef::MIGRATIONS) set (`0010_idempotency_init`)
creates `webx_idempotency` plus the expiry index. Assemble it with the other adapter
sets into a `MigrationSet`, write the scripts, and run `ctx.migrate(dir)`:

```rust,ignore
use rust_webx_ef_migrations::{MigrationSet, SqlDialect};
use rust_webx_idempotency_ef::MIGRATIONS;

let set = MigrationSet::new().with(MIGRATIONS)?;
set.write_to(Path::new("db/migrations"), SqlDialect::Sqlite)?;
// ctx.migrate("db/migrations").await?;
```

Each migration carries a per-dialect up/down script (SQLite / PostgreSQL /
MySQL); `write_to` materializes the variant for the dialect the caller is about
to migrate. The `body` column is `BYTEA` on PostgreSQL and `BLOB` on SQLite /
MySQL; MySQL 8.0 index DDL has no `IF NOT EXISTS`.

`ensure_created` / `bootstrap` are test-only shortcuts; production schema changes go
through versioned migrations.
