# rust-webx-pay-ef

Durable payment webhook inbox for `rust-webx-pay`, backed by [rust-ef](https://github.com/Rust-Framework/rust-ef).

Payment callbacks are delivered **at least once** and may arrive out of order. The reliable
shape is "persist first, acknowledge, process later":

1. the webhook handler verifies the provider signature (core crate), then calls
   [`IPaymentInbox::record`](webx_pay_ef::IPaymentInbox::record) — the unique
   `(provider, dedupe_key)` index makes duplicate deliveries harmless;
2. the provider callback is acknowledged as soon as the event is durable;
3. `PaymentInboxWorker` (a framework `PeriodicBackgroundService`) leases due rows,
   decodes the `PaymentEvent` and calls the application's `IPaymentEventHandler`; failures
   back off exponentially and are dead-lettered after the configured attempt count.

## Register the inbox

```rust,ignore
use std::sync::Arc;
use rust_ef::di::DbContextServiceCollectionExt as _;
use rust_ef_sqlite::DbContextOptionsBuilderExt as _;
use webx_host::server::Host;
use webx_pay::PaymentEvent;
use webx_pay_ef::{IPaymentEventHandler, PaymentInboxHostBuilderExt, PaymentInboxOptions};

struct OrderHandler; // application-owned

#[async_trait::async_trait]
impl IPaymentEventHandler for OrderHandler {
    async fn handle(&self, event: PaymentEvent) -> Result<(), webx_pay::PaymentError> {
        // idempotent business processing keyed by event.dedupe_key
        Ok(())
    }
}

let host = Host::builder()
    .register(|services| {
        services.add_dbcontext(|options| {
            options.use_sqlite("app.db");
        })
    })
    .add_payment_inbox_with_handler(PaymentInboxOptions::default(), Arc::new(OrderHandler))
    .build();
```

## Migrations

The [`MIGRATIONS`](webx_pay_ef::MIGRATIONS) set (`0030_pay_webhook_inbox_init`) creates
`payment_webhook_inbox` with the unique `(provider, dedupe_key)` index. Each migration
carries one script variant per `SqlDialect`: SQLite and PostgreSQL keep
`CREATE UNIQUE INDEX IF NOT EXISTS`, while MySQL 8.0 does not support that form and uses a plain
`CREATE UNIQUE INDEX`. Assemble it with the other adapter sets into a `MigrationSet`,
write the scripts for the target dialect, and run `ctx.migrate(dir)`:

```rust,ignore
use rust_webx_ef_migrations::{MigrationSet, SqlDialect};
use webx_pay_ef::MIGRATIONS;

let set = MigrationSet::new().with(MIGRATIONS)?;
set.write_to(Path::new("db/migrations"), SqlDialect::Sqlite)?;
// ctx.migrate("db/migrations").await?;
```

`ensure_created` / `bootstrap` are test-only shortcuts; production schema changes go
through versioned migrations.
