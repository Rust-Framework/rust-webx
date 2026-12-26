//! Migration lifecycle tests for the outbox/inbox adapter over SQLite.
//!
//! Walks the productized path end to end: assemble the [`MIGRATIONS`] set,
//! write the scripts to a temp migration directory, apply them with
//! `ctx.migrate`, verify the persisted column sets against [`OUTBOX_COLUMNS`]
//! / [`INBOX_COLUMNS`], run an outbox enqueue + inbox claim/duplicate round-trip,
//! and re-apply to prove idempotency.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rust_ef::db_context::{DbContext, DbContextOptionsBuilder};
use rust_ef::prelude::*;
use rust_ef_sqlite::DbContextOptionsBuilderExt as _;
use rust_webx_ef_migrations::{MigrationSet, SqlDialect};
use rust_webx_outbox_ef::{
    inbox_key, register_consistency_model, InboxDbContextExt, InboxMessage, OutboxDbContextExt,
    OutboxMessage, INBOX_COLUMNS, MIGRATIONS, OUTBOX_COLUMNS,
};
use webx_outbox::InboxClaim;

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

#[tokio::test]
async fn migrate_guard_roundtrip_and_reapply() {
    let sequence = SEQ.fetch_add(1, Ordering::Relaxed);
    let tag = format!("{}-{}-{}", std::process::id(), now(), sequence);
    let db = std::env::temp_dir().join(format!("webx-outbox-migrate-{tag}.db"));
    let migrations_dir = std::env::temp_dir().join(format!("webx-outbox-migrate-{tag}"));
    let _ = std::fs::remove_file(&db);

    let set = MigrationSet::new()
        .with(MIGRATIONS)
        .expect("assemble migration set");
    set.write_to(&migrations_dir, SqlDialect::Sqlite)
        .expect("write scripts");

    let options = sqlite_options(&db);

    // First apply: every migration is pending and applied once.
    let mut ctx = DbContext::from_options(&options).expect("context");
    register_consistency_model(&mut ctx);
    let applied = ctx.migrate(&migrations_dir).await.expect("first migrate");
    assert_eq!(
        applied,
        MIGRATIONS.len(),
        "fresh database applies all migrations"
    );
    assert_columns(&ctx, "webx_outbox", OUTBOX_COLUMNS).await;
    assert_columns(&ctx, "webx_inbox", INBOX_COLUMNS).await;

    // Outbox producer round-trip on the migrated schema.
    ctx.enqueue_outbox_wire("evt-out-1", "order.placed", "{}")
        .expect("enqueue outbox row");
    ctx.save_changes().await.expect("save outbox row");
    let stored = linq!(ctx.set::<OutboxMessage>(), |row: OutboxMessage| row.id
        == "evt-out-1")
    .first_or_default()
    .await
    .expect("query outbox row")
    .expect("outbox row exists");
    assert_eq!(stored.event_name, "order.placed");

    // Inbox claim round-trip: first claim owns the row, the duplicate is rejected.
    let first = ctx
        .claim_inbox("consumer-1", "evt-in-1", "order.placed", "{}", None, 30)
        .await
        .expect("first inbox claim");
    assert!(matches!(first, InboxClaim::Started));
    let second = ctx
        .claim_inbox("consumer-1", "evt-in-1", "order.placed", "{}", None, 30)
        .await
        .expect("duplicate inbox claim");
    assert!(matches!(second, InboxClaim::Duplicate));
    ctx.commit_inbox("consumer-1", "evt-in-1")
        .await
        .expect("commit inbox row");
    let _ = linq!(ctx.set::<InboxMessage>(), |row: InboxMessage| row.id
        == inbox_key("consumer-1", "evt-in-1"))
    .first_or_default()
    .await
    .expect("query inbox row");

    // Re-apply: nothing pending again (idempotent).
    let second = ctx
        .migrate(&migrations_dir)
        .await
        .expect("re-apply migrate");
    assert_eq!(second, 0, "a second migrate must be a no-op");

    let _ = std::fs::remove_file(&db);
    let _ = std::fs::remove_dir_all(&migrations_dir);
}
