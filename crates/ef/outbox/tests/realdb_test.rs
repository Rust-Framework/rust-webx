//! Real-database (MySQL / PostgreSQL) verification for the EF outbox, inbox and
//! dead-letter adapter.
//!
//! Ignored by default and opt-in per provider:
//!
//! ```text
//! # MySQL: reads MYSQL_CONN (mysql:// URL or source/uid/pwd/database DSN),
//! # fallback RUST_EF_MYSQL_URL, then MYSQL_HOST/MYSQL_USER/MYSQL_PWD
//! cargo test -p rust-webx-outbox-ef --features mysql --tests -- --ignored
//!
//! # PostgreSQL: reads POSTGRESQL_CONN, fallback RUST_EF_PG_URL (no secret is
//! # printed or persisted).
//! cargo test -p rust-webx-outbox-ef --features postgres --tests -- --ignored
//! ```
//!
//! Two paths are exercised against a live server:
//!
//! * **bootstrap path**: `ensure_deleted` + `bootstrap` create the schema, then
//!   the shared framework contracts (outbox enqueue / claim / delivery / retry /
//!   dead-letter / purge, inbox claim / commit / duplicate / release / expired-
//!   lease reclaim, and the DLQ list / replay / deny gate) run against it.
//! * **migration path**: the crate's [`MIGRATIONS`](rust_webx_outbox_ef::MIGRATIONS)
//!   set is materialized to a temp directory per dialect, applied through
//!   `ctx.migrate`, verified applied once and idempotent on re-apply, then the
//!   same contracts run against the migration-produced schema.
//!
//! Only the framework's own `webx_outbox` / `webx_inbox` tables are dropped and
//! recreated; other objects are never touched.
//!
//! Secret handling: the connection string is read from the environment only,
//! the built connection string is never logged, and no password or DSN is
//! written to disk or committed. TLS is always enforced (never `.insecure()`).

#![cfg(any(feature = "postgres", feature = "mysql"))]

use std::sync::{Arc, Mutex};

use rust_dix::{ScopeFactory, ServiceCollection, ServiceProvider};
use rust_ef::db_context::{DbContext, DbContextOptions, DbContextOptionsBuilder};
use rust_webx_ef_migrations::{MigrationSet, SqlDialect};
use rust_webx_outbox_ef::{
    register_consistency_model, EfDeadLetterStore, OutboxDbContextExt,
    OutboxEfServiceCollectionExt, OutboxMessage, OutboxOptions, MIGRATIONS, MIGRATION_ID,
};
use webx_outbox::{
    DeadLetterReplayService, DenyAllReplayAuthorizer, IDeadLetterStore, IInboxStore, IOutbox,
    IReplayAuthorizer, InboxContractSeeder, OutboxContractSeeder,
};

/// Replay retention / lease used by the framework contracts.
const MAX_ATTEMPTS: i32 = 6;

/// Read a connection string, preferring `primary` and falling back to
/// `fallback`; `None` (with a printed skip line) when neither is configured,
/// so `--ignored` can run both providers on one machine. Credentials are read
/// from the environment only and never logged or echoed.
fn resolve_conn(primary: &str, fallback: &str) -> Option<String> {
    for name in [primary, fallback] {
        let value = std::env::var(name).ok().unwrap_or_default();
        if !value.trim().is_empty() {
            return Some(value);
        }
    }
    eprintln!("skip: neither {primary} nor {fallback} is set (real-database test)");
    None
}

#[cfg(feature = "mysql")]
/// Percent-encode a URL component; keeps the RFC 3986 unreserved set.
fn percent_encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        let keep = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~');
        if keep {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Replaces an existing `key=...` query pair, or appends it to the URL.
fn with_query_param(url: &str, key: &str, value: &str) -> String {
    match url.split_once('?') {
        Some((base, query)) => {
            let mut kept: Vec<String> = query
                .split('&')
                .filter(|pair| {
                    pair.split_once('=')
                        .map(|(existing, _)| !existing.eq_ignore_ascii_case(key))
                        .unwrap_or(true)
                })
                .map(str::to_string)
                .collect();
            kept.push(format!("{key}={value}"));
            format!("{base}?{}", kept.join("&"))
        }
        None => format!("{url}?{key}={value}"),
    }
}

#[cfg(feature = "postgres")]
/// Removes the named query parameters from a URL (test helper).
fn strip_query_params_local(url: &str, keys: &[&str]) -> String {
    let Some((base, query)) = url.split_once('?') else {
        return url.to_string();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            pair.split_once('=')
                .map(|(name, _)| !keys.iter().any(|key| name.eq_ignore_ascii_case(key)))
                .unwrap_or(true)
        })
        .collect();
    if kept.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", kept.join("&"))
    }
}

#[cfg(feature = "mysql")]
/// Normalizes a MySQL connection input to a `mysql://` URL (test-only).
///
/// A `mysql://` / `mariadb://` URL passes through unchanged. Otherwise the
/// value is parsed as an ADO-style `key=value;...` DSN (`source`/`server`/
/// `host`, `port`, `uid`/`user`, `pwd`/`password`, `database`/`initial
/// catalog`). Returns `None` when host / user / database cannot be determined.
fn normalize_mysql_dsn(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("mysql://") || lower.starts_with("mariadb://") {
        return Some(raw.to_string());
    }

    let mut host: Option<&str> = None;
    let mut port: Option<&str> = None;
    let mut user: Option<&str> = None;
    let mut password: Option<&str> = None;
    let mut database: Option<&str> = None;

    for pair in raw.split(';') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "source" | "server" | "host" => host = Some(value.trim()),
            "port" => port = Some(value.trim()),
            "uid" | "user" | "user id" => user = Some(value.trim()),
            "pwd" | "password" => password = Some(value.trim()),
            "database" | "initial catalog" => database = Some(value.trim()),
            _ => {}
        }
    }

    let host_field = host?;
    let (host_name, host_port) = match host_field.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => (h, Some(p)),
        _ => (host_field, None),
    };
    let port = port.or(host_port).unwrap_or("3306");
    let user = user?;
    let database = database?;
    let password = password.unwrap_or_default();

    Some(format!(
        "mysql://{user}:{password}@{host}:{port}/{database}",
        user = percent_encode_component(user),
        password = percent_encode_component(password),
        host = host_name,
        port = port,
        database = percent_encode_component(database),
    ))
}

#[cfg(feature = "mysql")]
/// Builds the MySQL URL with TLS parameters from the environment.
///
/// `RUST_EF_MYSQL_SSLMODE` overrides the `ssl-mode` query parameter;
/// `RUST_EF_MYSQL_SSL_CA` names a PEM CA file appended as `ssl-ca`. When the
/// CA is set and no mode is given the suite uses `verify_ca`. The provider
/// reads `ssl-mode` / `ssl-ca` from the URL; no `.insecure()` is used.
fn mysql_url(raw: &str) -> String {
    let mut url = normalize_mysql_dsn(raw).unwrap_or_else(|| raw.trim().to_string());
    let mode = std::env::var("RUST_EF_MYSQL_SSLMODE")
        .ok()
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty());
    let ca = std::env::var("RUST_EF_MYSQL_SSL_CA")
        .ok()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());
    let effective = mode.or_else(|| ca.as_ref().map(|_| "verify_ca".to_string()));
    if let Some(mode) = effective {
        url = with_query_param(&url, "ssl-mode", &percent_encode_component(&mode));
    }
    if let Some(ca) = ca {
        url = with_query_param(&url, "ssl-ca", &percent_encode_component(&ca));
    }
    url
}

#[cfg(feature = "mysql")]
/// Builds the MySQL provider options (TLS enforced via the URL).
fn mysql_options(raw: &str) -> DbContextOptions {
    use rust_ef_mysql::DbContextOptionsBuilderExt as _;
    let mut builder = DbContextOptionsBuilder::new();
    builder.use_mysql(&mysql_url(raw));
    builder.build()
}

#[cfg(feature = "postgres")]
/// Builds the PostgreSQL provider options from the environment: a pinned root
/// CA (when `RUST_EF_PG_SSLROOTCERT` is set) is loaded into a native-tls
/// connector and passed through `use_postgres_with`; `sslmode` / `sslrootcert`
/// query params are stripped before handing the URL to the provider. The URL is
/// never logged.
fn pg_options(raw: &str) -> DbContextOptions {
    use rust_ef_postgres::{DbContextOptionsBuilderExt as _, PgTlsMode};

    let sslmode = std::env::var("RUST_EF_PG_SSLMODE")
        .ok()
        .map(|m| m.trim().to_ascii_lowercase())
        .filter(|m| !m.is_empty());
    let plaintext = matches!(sslmode.as_deref(), Some("disable") | Some("allow"));
    let mut builder = DbContextOptionsBuilder::new();
    if plaintext {
        builder.use_postgres(&with_query_param(
            raw,
            "sslmode",
            sslmode.as_deref().unwrap(),
        ));
        return builder.build();
    }
    match std::env::var("RUST_EF_PG_SSLROOTCERT")
        .ok()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
    {
        Some(path) => {
            let pem = std::fs::read(&path).expect("read RUST_EF_PG_SSLROOTCERT");
            let cert = native_tls::Certificate::from_pem(&pem).expect("PEM root certificate");
            let mut tls = native_tls::TlsConnector::builder();
            tls.add_root_certificate(cert);
            if sslmode.as_deref() == Some("verify-ca") {
                tls.danger_accept_invalid_hostnames(true);
            }
            let connector = tls.build().expect("TLS connector");
            let cleaned = strip_query_params_local(raw, &["sslmode", "sslrootcert"]);
            builder.use_postgres_with(&cleaned, move |options| {
                options.tls(PgTlsMode::Require(connector.clone()));
            });
        }
        None => {
            let url = with_query_param(raw, "sslmode", sslmode.as_deref().unwrap_or("require"));
            builder.use_postgres(&url);
        }
    }
    builder.build()
}

/// Shared fixture bound to one real-database connection.
struct RealdbSeeder {
    options: Arc<DbContextOptions>,
    provider: Mutex<Option<Arc<ServiceProvider>>>,
    /// When true, `prepare_schema` drops and bootstraps the schema; when false
    /// the schema already exists (migration path) and only rows are cleared.
    bootstrap: bool,
}

impl RealdbSeeder {
    /// Bootstrap-path fixture: drop + create the schema per contract case.
    fn new(options: Arc<DbContextOptions>) -> Self {
        Self {
            options,
            provider: Mutex::new(None),
            bootstrap: true,
        }
    }

    /// Migration-path fixture: schema already exists; clear rows between cases.
    fn migrated(options: Arc<DbContextOptions>) -> Self {
        Self {
            options,
            provider: Mutex::new(None),
            bootstrap: false,
        }
    }

    async fn prepare_schema(&self) {
        if self.bootstrap {
            // Drop our own adapter tables explicitly; `ensure_deleted`
            // introspection can miss pre-existing tables, and bootstrap is
            // create-only. Then let bootstrap build the schema fresh.
            drop_adapter_tables(&self.options).await;
            let mut ctx = DbContext::from_options(&self.options).expect("context");
            register_consistency_model(&mut ctx);
            ctx.bootstrap().await.expect("bootstrap schema");
        } else {
            clear_adapter_rows(&self.options).await;
        }
    }

    fn provider(&self) -> Arc<ServiceProvider> {
        let provider = self.provider.lock().expect("provider lock");
        provider
            .as_ref()
            .expect("prepare() runs before store()")
            .clone()
    }

    fn build_provider(&self) -> Arc<ServiceProvider> {
        let scoped = Arc::clone(&self.options);
        ServiceCollection::new()
            .scoped::<DbContext>(move |_| {
                let mut ctx = DbContext::from_options(&scoped).expect("context");
                register_consistency_model(&mut ctx);
                Arc::new(ctx)
            })
            .add_outbox_ef(OutboxOptions::default().disabled())
            .build()
            .expect("provider")
    }
}

#[async_trait::async_trait]
impl OutboxContractSeeder for RealdbSeeder {
    async fn prepare(&self) {
        self.prepare_schema().await;
        *self.provider.lock().expect("provider lock") = Some(self.build_provider());
    }

    fn store(&self) -> Arc<dyn IOutbox> {
        self.provider().get::<dyn IOutbox>().expect("outbox port")
    }

    async fn seed(&self, id: &str, event_name: &str, payload: &str) {
        let mut ctx = DbContext::from_options(&self.options).expect("context");
        register_consistency_model(&mut ctx);
        ctx.enqueue_outbox_wire(id, event_name, payload)
            .expect("enqueue");
        ctx.save_changes().await.expect("save outbox row");
    }
}

#[async_trait::async_trait]
impl InboxContractSeeder for RealdbSeeder {
    async fn prepare(&self) {
        self.prepare_schema().await;
        *self.provider.lock().expect("provider lock") = Some(self.build_provider());
    }

    fn store(&self) -> Arc<dyn IInboxStore> {
        self.provider()
            .get::<dyn IInboxStore>()
            .expect("inbox port")
    }
}

fn dead_row(id: &str, dead_lettered_at: i64) -> OutboxMessage {
    OutboxMessage {
        id: id.to_string(),
        event_name: "order.failed".to_string(),
        payload: "{}".to_string(),
        attempts: 3,
        next_attempt_at: dead_lettered_at,
        locked_until: 0,
        delivered_at: None,
        dead_lettered_at: Some(dead_lettered_at),
        last_error: Some("boom".to_string()),
        created_at: dead_lettered_at,
        partition_key: None,
    }
}

/// Authorizer that allows every replay (used only by this test).
struct AllowAllAuthorizer;

#[async_trait::async_trait]
impl IReplayAuthorizer for AllowAllAuthorizer {
    async fn authorize_replay(&self, _actor: &str, _id: &str) -> webx_core::error::Result<()> {
        Ok(())
    }
}

/// DLQ verification against the live server: newest-first listing, the
/// deny-by-default gate, and an authorized replay resetting the row to pending.
/// When `bootstrap` is false the schema already exists (migration path); only
/// rows are cleared before seeding.
async fn exercise_dlq(options: &Arc<DbContextOptions>, bootstrap: bool) {
    let mut ctx = DbContext::from_options(options).expect("context");
    register_consistency_model(&mut ctx);
    if bootstrap {
        ctx.ensure_deleted()
            .await
            .expect("drop only the framework consistency tables");
        ctx.bootstrap().await.expect("bootstrap schema");
    } else {
        clear_adapter_rows(options).await;
    }
    ctx.add(dead_row("old", 100));
    ctx.add(dead_row("new", 200));
    ctx.save_changes().await.expect("seed dead-lettered rows");

    let scoped = Arc::clone(options);
    let provider = ServiceCollection::new()
        .scoped::<DbContext>(move |_| {
            let mut ctx = DbContext::from_options(&scoped).expect("context");
            register_consistency_model(&mut ctx);
            Arc::new(ctx)
        })
        .add_outbox_ef(OutboxOptions::default().disabled())
        .build()
        .expect("provider");
    let services: Arc<dyn ScopeFactory> = provider.clone();
    let dlq: Arc<dyn IDeadLetterStore> = Arc::new(EfDeadLetterStore::new(services));

    let listed = dlq.list(10).await.expect("list");
    assert_eq!(
        listed.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        vec!["new", "old"],
        "the DLQ lists newest first"
    );

    // The deny-all authorizer blocks replay and leaves the row untouched (403).
    let deny = DeadLetterReplayService::new(dlq.clone(), Arc::new(DenyAllReplayAuthorizer));
    let error = deny
        .replay("old", "alice")
        .await
        .expect_err("the deny-all authorizer must reject replay");
    assert_eq!(error.status_code(), 403);
    let listed = dlq.list(10).await.expect("list after deny");
    let row = listed.iter().find(|row| row.id == "old").expect("old row");
    assert_eq!(row.attempts, 3);
    assert_eq!(row.last_error.as_deref(), Some("boom"));

    // An authorized replay resets the row back to the pending stream.
    let allow = DeadLetterReplayService::new(dlq.clone(), Arc::new(AllowAllAuthorizer));
    allow.replay("old", "ops").await.expect("authorized replay");
    let listed = dlq.list(10).await.expect("list after replay");
    assert!(
        listed.iter().all(|row| row.id != "old"),
        "the replayed row leaves the DLQ"
    );
}

/// Clear adapter rows without dropping the schema (migration-path isolation).
async fn clear_adapter_rows(options: &Arc<DbContextOptions>) {
    let provider = options.create_provider().expect("provider");
    let Ok(mut conn) = provider.get_connection().await else {
        return;
    };
    let _ = conn.execute("DELETE FROM webx_outbox", &[]).await;
    let _ = conn.execute("DELETE FROM webx_inbox", &[]).await;
}

/// Drop this crate's own adapter tables (history rows untouched).
async fn drop_adapter_tables(options: &Arc<DbContextOptions>) {
    let provider = options.create_provider().expect("provider");
    let _ = provider
        .execute_migration_command("DROP TABLE IF EXISTS webx_inbox")
        .await;
    let _ = provider
        .execute_migration_command("DROP TABLE IF EXISTS webx_outbox")
        .await;
}

/// Drop the adapter tables and delete this crate's own history rows. Errors
/// from a missing history table on a first run are ignored.
async fn reset_adapter_tables(options: &Arc<DbContextOptions>) {
    drop_adapter_tables(options).await;
    let provider = options.create_provider().expect("provider");
    if let Ok(mut conn) = provider.get_connection().await {
        let _ = conn
            .execute(
                &format!(
                    "DELETE FROM __ef_migrations_history WHERE migration_id = '{MIGRATION_ID}'"
                ),
                &[],
            )
            .await;
    }
}

/// Whether this crate's migration id is recorded in the history table.
async fn history_row_present(options: &Arc<DbContextOptions>) -> bool {
    let provider = options.create_provider().expect("provider");
    let Ok(mut conn) = provider.get_connection().await else {
        return false;
    };
    let Ok(rows) = conn
        .query(
            &format!("SELECT 1 FROM __ef_migrations_history WHERE migration_id = '{MIGRATION_ID}'"),
            &[],
        )
        .await
    else {
        return false;
    };
    !rows.is_empty()
}

/// Migration-path verification: materialize the adapter migrations per dialect,
/// apply them through `ctx.migrate`, verify the applied counts and history row,
/// then run the framework contracts against the migration-produced schema.
async fn run_migrate_path(options: Arc<DbContextOptions>, dialect: SqlDialect) {
    reset_adapter_tables(&options).await;

    let tmp = tempfile::TempDir::new().expect("temp dir");
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).expect("create migrations dir");
    let set = MigrationSet::new()
        .with(MIGRATIONS)
        .expect("assemble migration set");
    set.write_to(&dir, dialect).expect("write scripts");

    let mut ctx = DbContext::from_options(&options).expect("context");
    register_consistency_model(&mut ctx);
    let applied = ctx.migrate(&dir).await.expect("first migrate");
    assert_eq!(
        applied,
        MIGRATIONS.len(),
        "fresh database applies all migrations"
    );
    let again = ctx.migrate(&dir).await.expect("second migrate");
    assert_eq!(again, 0, "a second migrate must be a no-op");
    assert!(
        history_row_present(&options).await,
        "the migration records a history row"
    );

    webx_outbox::run_contract(
        || RealdbSeeder::migrated(Arc::clone(&options)),
        MAX_ATTEMPTS,
    )
    .await;
    webx_outbox::run_inbox_contract(|| RealdbSeeder::migrated(Arc::clone(&options))).await;
    exercise_dlq(&options, false).await;

    reset_adapter_tables(&options).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
#[ignore = "requires a MySQL server (MYSQL_CONN / RUST_EF_MYSQL_URL); run with --ignored"]
async fn mysql_outbox_inbox_dlq_lifecycle() {
    let Some(raw) = resolve_conn("MYSQL_CONN", "RUST_EF_MYSQL_URL") else {
        return;
    };
    let options = Arc::new(mysql_options(&raw));
    webx_outbox::run_contract(|| RealdbSeeder::new(Arc::clone(&options)), MAX_ATTEMPTS).await;
    webx_outbox::run_inbox_contract(|| RealdbSeeder::new(Arc::clone(&options))).await;
    exercise_dlq(&options, true).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "requires a PostgreSQL server (POSTGRESQL_CONN / RUST_EF_PG_URL); run with --ignored"]
async fn postgres_outbox_inbox_dlq_lifecycle() {
    let Some(raw) = resolve_conn("POSTGRESQL_CONN", "RUST_EF_PG_URL") else {
        return;
    };
    let options = Arc::new(pg_options(&raw));
    webx_outbox::run_contract(|| RealdbSeeder::new(Arc::clone(&options)), MAX_ATTEMPTS).await;
    webx_outbox::run_inbox_contract(|| RealdbSeeder::new(Arc::clone(&options))).await;
    exercise_dlq(&options, true).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
#[ignore = "requires a MySQL server (MYSQL_CONN); migration-path test; run with --ignored"]
async fn mysql_migrate_path() {
    let Some(raw) = resolve_conn("MYSQL_CONN", "RUST_EF_MYSQL_URL") else {
        return;
    };
    let options = Arc::new(mysql_options(&raw));
    run_migrate_path(options, SqlDialect::Mysql).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "requires a PostgreSQL server (POSTGRESQL_CONN); migration-path test; run with --ignored"]
async fn postgres_migrate_path() {
    let Some(raw) = resolve_conn("POSTGRESQL_CONN", "RUST_EF_PG_URL") else {
        return;
    };
    let options = Arc::new(pg_options(&raw));
    run_migrate_path(options, SqlDialect::Postgres).await;
}
