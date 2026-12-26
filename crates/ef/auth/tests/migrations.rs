//! Migration lifecycle tests for the auth adapter over SQLite.
//!
//! Walks the productized path end to end: assemble the [`MIGRATIONS`] set,
//! write the scripts to a temp migration directory, apply them with
//! `ctx.migrate`, verify the persisted column sets against
//! [`REFRESH_TOKEN_COLUMNS`] / [`SESSION_COLUMNS`], run a refresh-token and
//! session round-trip, and re-apply to prove idempotency.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rust_ef::db_context::{DbContext, DbContextOptionsBuilder};
use rust_ef_sqlite::DbContextOptionsBuilderExt as _;
use rust_webx_ef_migrations::{MigrationSet, SqlDialect};
use webx_auth_ef::{
    register_refresh_token_model, EfRefreshTokenStore, EfSessionRepository, MIGRATIONS,
    REFRESH_TOKEN_COLUMNS, SESSION_COLUMNS,
};
use webx_core::security::{
    IRefreshTokenStore, ISessionRepository, RefreshTokenRecord, RefreshTokenStatus, SessionRecord,
};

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

fn refresh_record(id: &str, family: &str, now: u64) -> RefreshTokenRecord {
    RefreshTokenRecord {
        token_id: id.to_string(),
        secret_hash: "hash".to_string(),
        family_id: family.to_string(),
        generation: 0,
        subject: "user-1".to_string(),
        tenant_id: Some("tenant-1".to_string()),
        client_id: None,
        issued_at_unix_secs: now,
        expires_at_unix_secs: now + 3600,
        used_at_unix_secs: None,
        status: RefreshTokenStatus::Active,
        family_created_at_unix_secs: now,
    }
}

#[tokio::test]
async fn migrate_guard_roundtrip_and_reapply() {
    let sequence = SEQ.fetch_add(1, Ordering::Relaxed);
    let tag = format!("{}-{}-{}", std::process::id(), now(), sequence);
    let db = std::env::temp_dir().join(format!("webx-auth-migrate-{tag}.db"));
    let migrations_dir = std::env::temp_dir().join(format!("webx-auth-migrate-{tag}"));
    let _ = std::fs::remove_file(&db);

    let set = MigrationSet::new()
        .with(MIGRATIONS)
        .expect("assemble migration set");
    set.write_to(&migrations_dir, SqlDialect::Sqlite)
        .expect("write scripts");

    let options = sqlite_options(&db);

    // First apply: every migration is pending and applied once.
    let mut ctx = DbContext::from_options(&options).expect("context");
    register_refresh_token_model(&mut ctx);
    let applied = ctx.migrate(&migrations_dir).await.expect("first migrate");
    assert_eq!(
        applied,
        MIGRATIONS.len(),
        "fresh database applies all migrations"
    );
    assert_columns(&ctx, "auth_refresh_tokens", REFRESH_TOKEN_COLUMNS).await;
    assert_columns(&ctx, "auth_sessions", SESSION_COLUMNS).await;

    // Refresh-token round-trip on the migrated schema.
    let tokens = EfRefreshTokenStore::from_options(Arc::clone(&options));
    let now = now();
    tokens
        .insert(refresh_record("t1", "f1", now))
        .await
        .expect("insert refresh token");
    let loaded = tokens
        .get("t1")
        .await
        .expect("get refresh token")
        .expect("token row exists");
    assert_eq!(loaded.family_id, "f1");
    assert_eq!(loaded.status, RefreshTokenStatus::Active);

    // Session round-trip on the migrated schema.
    let sessions = EfSessionRepository::from_options(Arc::clone(&options));
    let session = SessionRecord::new("s1", "user-1", now, now + 3600)
        .with_name("Ada")
        .with_email("ada@example.com")
        .with_tenant("tenant-1")
        .with_roles(["admin", "user"])
        .with_permissions(["read"]);
    sessions.create(session).await.expect("create session");
    let stored = sessions
        .get("s1")
        .await
        .expect("get session")
        .expect("session row exists");
    assert_eq!(stored.subject, "user-1");
    assert_eq!(stored.roles, vec!["admin".to_string(), "user".to_string()]);

    // Re-apply: nothing pending again (idempotent).
    let second = ctx
        .migrate(&migrations_dir)
        .await
        .expect("re-apply migrate");
    assert_eq!(second, 0, "a second migrate must be a no-op");

    let _ = std::fs::remove_file(&db);
    let _ = std::fs::remove_dir_all(&migrations_dir);
}
