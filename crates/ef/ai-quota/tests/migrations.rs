//! Migration assembly, on-disk layout and SQLite schema guard for the quota
//! tables.

use std::sync::Arc;

use rust_ef::db_context::{DbContext, DbContextOptionsBuilder};
use rust_ef::provider::DbValue;
use rust_ef_sqlite::DbContextOptionsBuilderExt as _;
use rust_webx_ai_quota_ef::{register_quota_model, MIGRATIONS};
use rust_webx_ef_migrations::{MigrationSet, SqlDialect};
use tempfile::TempDir;

#[tokio::test]
async fn migration_set_assembles_writes_and_applies_to_sqlite() {
    let dir = TempDir::new().expect("temp dir");
    let set = MigrationSet::new()
        .with(MIGRATIONS)
        .expect("assemble the quota migration set");
    assert_eq!(set.ids(), vec!["0040_ai_quota_init"]);

    let written = set
        .write_to(dir.path(), SqlDialect::Sqlite)
        .expect("write migration scripts");
    assert_eq!(written, 2, "one migration, up.sql + down.sql");

    let database = dir.path().join("quota.db");
    let mut builder = DbContextOptionsBuilder::new();
    builder.use_sqlite(&database.to_string_lossy());
    let options = Arc::new(builder.build());

    let mut ctx = DbContext::from_options(&options).expect("context");
    register_quota_model(&mut ctx);
    let applied = ctx.migrate(dir.path()).await.expect("apply migrations");
    assert_eq!(applied, MIGRATIONS.len(), "one pending migration applied");

    // Re-apply: nothing pending again (idempotent).
    let second = ctx.migrate(dir.path()).await.expect("re-apply migrations");
    assert_eq!(second, 0, "a second migrate must be a no-op");

    // PRAGMA column guard: every entity column is present under the expected name.
    let provider = options.create_provider().expect("provider");
    let mut connection = provider.get_connection().await.expect("connection");

    let counters = columns(&mut connection, "ai_quota_counters").await;
    assert_eq!(
        counters,
        vec![
            "concurrent",
            "cost_micros",
            "key",
            "requests",
            "tokens",
            "window_kind",
            "window_start"
        ]
    );

    let leases = columns(&mut connection, "ai_quota_leases").await;
    assert_eq!(
        leases,
        vec![
            "concurrency_streams",
            "created_at",
            "expires_at",
            "idempotency_key",
            "key",
            "lease_id",
            "reserved_cost_micros",
            "reserved_tokens",
            "status",
        ]
    );
}

async fn columns(
    connection: &mut Box<dyn rust_ef::provider::IAsyncConnection>,
    table: &str,
) -> Vec<String> {
    let rows = connection
        .query(&format!("PRAGMA table_info({table})"), &[])
        .await
        .expect("PRAGMA table_info");
    let mut names: Vec<String> = rows
        .into_iter()
        .filter_map(|row| match row.get(1) {
            Some(DbValue::String(name)) => Some(name.clone()),
            _ => None,
        })
        .collect();
    names.sort();
    names
}
