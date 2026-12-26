# rust-webx-ef-migrations

Migration set registry and rust-ef migration directory writer shared by the
`rust-webx-*` rust-ef adapters (`rust-webx-outbox-ef`, `rust-webx-idempotency-ef`,
`rust-webx-auth-ef`, `rust-webx-pay-ef`, `rust-webx-ai-quota-ef`) and the
`webx-ef-migrate` CLI.

Each adapter crate ships its own `MIGRATIONS` set; an application merges the sets of
the adapters it uses, writes the scripts for its target dialect to a directory, and
hands that directory to rust-ef's `DbContext::migrate(dir)`.

```rust,ignore
use rust_webx_ef_migrations::{MigrationSet, SqlDialect};
use rust_webx_outbox_ef::MIGRATIONS as OUTBOX;
use webx_pay_ef::MIGRATIONS as PAY;

let set = MigrationSet::new().with(OUTBOX)?.with(PAY)?;
set.write_to(Path::new("db/migrations"), SqlDialect::Postgres)?;
// ctx.migrate("db/migrations").await?;
```

## Dialects

Each `SqlMigration` carries `up: SqlScript` and `down: SqlScript`, and each
`SqlScript` holds one SQL text per `SqlDialect` (`Sqlite`, `Postgres`, `Mysql`).
`SqlScript::shared` is only for SQL identical on all three; `SqlScript::per_dialect`
spells out the variants where dialects diverge (MySQL has no
`CREATE [UNIQUE] INDEX IF NOT EXISTS`, MySQL reserved word `key` needs backticks,
PostgreSQL has `BYTEA` instead of `BLOB`). `write_to(root, dialect)` writes
`{root}/{id}/up.sql` and `{root}/{id}/down.sql` using the chosen dialect's variant.

## Migration ids

| Adapter crate | Migration id | Tables |
|---|---|---|
| `rust-webx-outbox-ef` | `0001_outbox_init` | `webx_outbox`, `webx_inbox` |
| `rust-webx-idempotency-ef` | `0010_idempotency_init` | `webx_idempotency` |
| `rust-webx-auth-ef` | `0020_auth_init` | `auth_refresh_tokens`, `auth_sessions` |
| `rust-webx-pay-ef` | `0030_pay_webhook_inbox_init` | `payment_webhook_inbox` |
| `rust-webx-ai-quota-ef` | `0040_ai_quota_init` | `ai_quota_counters`, `ai_quota_leases` |

Ids are stable identifiers; the set rejects duplicates, ids that fail the
`[A-Za-z0-9_-]+` check, and an empty `down` script for any dialect. `write_to`
skips files that are already identical and fails closed on a conflicting rewrite
rather than overwriting.