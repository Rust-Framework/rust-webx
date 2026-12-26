//! Migration lifecycle tests for the payment inbox adapter over SQLite.
//!
//! Walks the productized path end to end: assemble the [`MIGRATIONS`] set,
//! write the scripts to a temp migration directory, apply them with
//! `ctx.migrate`, verify the persisted column set against [`COLUMNS`], run a
//! record/duplicate round-trip, and re-apply to prove idempotency.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rust_dix::{ScopeFactory, ServiceCollection};
use rust_ef::db_context::{DbContext, DbContextOptionsBuilder};
use rust_ef_sqlite::DbContextOptionsBuilderExt as _;
use rust_webx_ef_migrations::{MigrationSet, SqlDialect};
use webx_pay::{PaymentEvent, PaymentEventType, ProviderId};
use webx_pay_ef::{EfPaymentInbox, IPaymentInbox, RecordOutcome, COLUMNS, MIGRATIONS};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

fn sqlite_options(db: &Path) -> Arc<rust_ef::db_context::DbContextOptions> {
    let mut builder = DbContextOptionsBuilder::new();
    builder.use_sqlite(&db.to_string_lossy());
    Arc::new(builder.build())
}

/// Assert every expected entity column exists in the persisted table (the
/// persisted schema is allowed to carry extra dialect bookkeeping columns).
async fn assert_columns(ctx: &DbContext, table: &str, expected: &[&str]) {
    let mut conn = ctx.provider().get_connection().await.expect("connection");
    let rows = conn
        .query(&format!("PRAGMA table_info({table})"), &[])
        .await
        .expect("PRAGMA table_info");
    let actual: Vec<String> = rows
        .into_iter()
        .filter_map(|row| String::try_from(row[1].clone()).ok())
        .collect();
    for column in expected {
        assert!(
            actual.contains(&column.to_string()),
            "table {table} is missing column '{column}'; persisted columns: {actual:?}"
        );
    }
}

fn event(dedupe_key: &str) -> PaymentEvent {
    PaymentEvent::new(ProviderId::Stripe, PaymentEventType::Succeeded, dedupe_key)
}

#[tokio::test]
async fn migrate_guard_roundtrip_and_reapply() {
    let sequence = SEQ.fetch_add(1, Ordering::Relaxed);
    let tag = format!("{}-{}-{}", std::process::id(), now(), sequence);
    let db = std::env::temp_dir().join(format!("webx-pay-migrate-{tag}.db"));
    let migrations_dir = std::env::temp_dir().join(format!("webx-pay-migrate-{tag}"));
    let _ = std::fs::remove_file(&db);

    let set = MigrationSet::new()
        .with(MIGRATIONS)
        .expect("assemble migration set");
    set.write_to(&migrations_dir, SqlDialect::Sqlite)
        .expect("write scripts");

    let options = sqlite_options(&db);

    // First apply: every migration is pending and applied once.
    let ctx = DbContext::from_options(&options).expect("context");
    let applied = ctx.migrate(&migrations_dir).await.expect("first migrate");
    assert_eq!(
        applied,
        MIGRATIONS.len(),
        "fresh database applies all migrations"
    );
    assert_columns(&ctx, "payment_webhook_inbox", COLUMNS).await;

    // Record/duplicate round-trip on the migrated schema.
    let scoped = Arc::clone(&options);
    let provider = ServiceCollection::new()
        .scoped::<DbContext>(move |_| Arc::new(DbContext::from_options(&scoped).expect("context")))
        .build()
        .expect("provider");
    let services: Arc<dyn ScopeFactory> =
        provider.get::<dyn ScopeFactory>().expect("scope factory");
    let inbox = EfPaymentInbox::new(services, 3);

    assert_eq!(
        inbox.record(event("evt_1")).await.expect("first record"),
        RecordOutcome::Inserted
    );
    assert_eq!(
        inbox
            .record(event("evt_1"))
            .await
            .expect("duplicate record"),
        RecordOutcome::Duplicate
    );

    // Re-apply: nothing pending again (idempotent).
    let second = ctx
        .migrate(&migrations_dir)
        .await
        .expect("re-apply migrate");
    assert_eq!(second, 0, "a second migrate must be a no-op");

    let _ = std::fs::remove_file(&db);
    let _ = std::fs::remove_dir_all(&migrations_dir);
}
