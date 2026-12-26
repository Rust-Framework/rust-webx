//! Migration lifecycle tests for the idempotency store over SQLite.
//!
//! Walks the productized path end to end: assemble the [`MIGRATIONS`] set,
//! write the scripts to a temp migration directory, apply them with
//! `ctx.migrate`, verify the persisted column set against [`COLUMNS`], run a
//! store round-trip, and re-apply to prove idempotency.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rust_ef::db_context::{DbContext, DbContextOptionsBuilder};
use rust_ef_sqlite::DbContextOptionsBuilderExt as _;
use rust_webx_ef_migrations::{MigrationSet, SqlDialect};
use rust_webx_idempotency_ef::{
    register_idempotency_model, EfIdempotencyStore, COLUMNS, MIGRATIONS,
};
use webx_core::idempotency::{IIdempotencyStore, IdempotencyBegin, IdempotentResponse};

const TTL: Duration = Duration::from_secs(60);
const LEASE: Duration = Duration::from_secs(30);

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
    let db = std::env::temp_dir().join(format!(
        "webx-idem-migrate-{}-{}-{}.db",
        std::process::id(),
        now(),
        sequence
    ));
    let migrations_dir = std::env::temp_dir().join(format!(
        "webx-idem-migrate-{}-{}-{}",
        std::process::id(),
        now(),
        sequence
    ));
    let _ = std::fs::remove_file(&db);

    let set = MigrationSet::new()
        .with(MIGRATIONS)
        .expect("assemble migration set");
    set.write_to(&migrations_dir, SqlDialect::Sqlite)
        .expect("write scripts");

    let options = sqlite_options(&db);

    // First apply: every migration is pending and applied once.
    let mut ctx = DbContext::from_options(&options).expect("context");
    register_idempotency_model(&mut ctx);
    let applied = ctx.migrate(&migrations_dir).await.expect("first migrate");
    assert_eq!(
        applied,
        MIGRATIONS.len(),
        "fresh database applies all migrations"
    );
    assert_columns(&ctx, "webx_idempotency", COLUMNS).await;

    // Port contract round-trip on the migrated schema.
    let store = EfIdempotencyStore::new(Arc::clone(&options));
    let (begin, lease) = store
        .begin_lease("migrate-key", TTL, LEASE)
        .await
        .expect("begin reservation");
    assert_eq!(begin, IdempotencyBegin::Started);
    let lease = lease.expect("fencing token");

    let response = IdempotentResponse::new(
        201,
        Some("application/json".to_string()),
        None,
        br#"{"ok":1}"#.to_vec(),
    );
    store
        .complete_lease("migrate-key", Some(&lease), response, TTL)
        .await
        .expect("complete");
    match store.begin("migrate-key", TTL).await.expect("replay") {
        IdempotencyBegin::Replay(replayed) => {
            assert_eq!(replayed.status, 201);
            assert_eq!(replayed.body, br#"{"ok":1}"#.to_vec());
        }
        other => panic!("expected a replay, got {other:?}"),
    }

    // Re-apply: nothing pending again (idempotent).
    let second = ctx
        .migrate(&migrations_dir)
        .await
        .expect("re-apply migrate");
    assert_eq!(second, 0, "a second migrate must be a no-op");

    let _ = std::fs::remove_file(&db);
    let _ = std::fs::remove_dir_all(&migrations_dir);
}
