//! Real-database (PostgreSQL / MySQL) lifecycle tests for
//! [`EfQuotaStore`](rust_webx_ai_quota_ef::EfQuotaStore).
//!
//! Ignored by default: they need a live server and are opt-in per provider.
//! Connection strings are read in-process only from
//! `POSTGRESQL_CONN` (fallback `RUST_EF_PG_URL`) / `MYSQL_CONN` (fallback
//! `RUST_EF_MYSQL_URL`); secrets are never printed, logged or persisted.
//!
//! ```text
//! cargo test -p rust-webx-ai-quota-ef --features postgres,mysql -- --ignored --test-threads=1
//! ```
//!
//! The suite writes the crate's [`MIGRATIONS`] to a temp directory per dialect,
//! resets the quota tables and this crate's history rows, runs `ctx.migrate`
//! (first pass applies every migration, second pass is a no-op), then exercises
//! the store contract on the migrated schema: plain reserve, idempotent replay
//! through `reserve_idempotent`, settle, release, and the same-transaction
//! outbox write. Teardown drops only the quota tables, removes this crate's
//! history row and deletes the outbox row this test wrote; other adapters'
//! tables and history rows are left untouched.

#![cfg(any(feature = "postgres", feature = "mysql"))]

use std::sync::Arc;

use rust_dix::{ScopeFactory, ServiceCollection, ServiceProvider};
use rust_ef::db_context::{DbContext, DbContextOptions, DbContextOptionsBuilder};
use rust_ef::prelude::*;
use rust_webx_ai_quota_ef::{
    register_quota_model, EfQuotaOptions, EfQuotaStore, QuotaCounterEntity, QuotaLeaseEntity,
    MIGRATIONS, MIGRATION_ID,
};
use rust_webx_ef_migrations::{MigrationSet, SqlDialect};
use rust_webx_outbox_ef::{register_consistency_model, OutboxMessage};
use tempfile::TempDir;
use webx_ai::{IQuotaStore, QuotaKey, QuotaLimits, ReserveRequest, StaticQuotaPolicy, Usage};

/// Read a connection string, preferring `primary` and falling back to
/// `fallback`; `None` (with a skip line) when neither is configured, so an
/// opt-in `--ignored` run can skip the provider. The value never leaves this
/// process.
fn resolve_conn(primary: &str, fallback: &str) -> Option<String> {
    for name in [primary, fallback] {
        if let Ok(value) = std::env::var(name) {
            if !value.trim().is_empty() {
                return Some(value);
            }
        }
    }
    eprintln!("skip: neither {primary} nor {fallback} is set (real-database test)");
    None
}

/// Percent-encode a URL component; keeps the RFC 3986 unreserved set.
#[cfg(feature = "mysql")]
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

/// Replace an existing `key=...` query pair, or append it to the URL.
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

/// Remove the named query parameters from a URL (test helper).
#[cfg(feature = "postgres")]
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

/// Normalize an ADO-style `key=value;...` MySQL DSN to a `mysql://` URL; a
/// `mysql://` / `mariadb://` URL passes through unchanged.
#[cfg(feature = "mysql")]
fn normalize_mysql_dsn(raw: &str) -> String {
    let raw = raw.trim();
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("mysql://") || lower.starts_with("mariadb://") {
        return raw.to_string();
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
            "uid" | "user" => user = Some(value.trim()),
            "pwd" | "password" => password = Some(value.trim()),
            "database" | "initial catalog" => database = Some(value.trim()),
            _ => {}
        }
    }
    let host_field = host.expect("MYSQL_CONN is missing `source`/`host`");
    let (host_name, host_port) = match host_field.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => (h, Some(p)),
        _ => (host_field, None),
    };
    let port = port.or(host_port).unwrap_or("3306");
    let user = user.expect("MYSQL_CONN is missing `uid`");
    let database = database.expect("MYSQL_CONN is missing `database`");
    let password = password.unwrap_or_default();
    format!(
        "mysql://{user}:{password}@{host}:{port}/{database}",
        user = percent_encode_component(user),
        password = percent_encode_component(password),
        host = host_name,
        port = port,
        database = percent_encode_component(database),
    )
}

/// Build the MySQL URL with TLS: `ssl-mode=verify_ca` (default when a CA file
/// is set) plus the percent-encoded `ssl-ca` path. The server certificate has
/// a generic CN without SAN, so `verify_identity` is not used; CA-chain
/// verification still runs. The URL is never logged.
#[cfg(feature = "mysql")]
fn mysql_url(raw: &str) -> String {
    let mut url = normalize_mysql_dsn(raw);
    let mode = std::env::var("RUST_EF_MYSQL_SSLMODE")
        .ok()
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty());
    let ca = std::env::var("RUST_EF_MYSQL_SSL_CA")
        .ok()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());
    let effective_mode = mode.or_else(|| ca.as_ref().map(|_| "verify_ca".to_string()));
    if let Some(mode) = effective_mode {
        url = with_query_param(&url, "ssl-mode", &percent_encode_component(&mode));
    }
    if let Some(ca) = ca {
        url = with_query_param(&url, "ssl-ca", &percent_encode_component(&ca));
    }
    url
}

/// Build the PostgreSQL options: load the root CA into a `native_tls` connector
/// and pass it through `use_postgres_with` (`verify-full` when the CA is set
/// and no mode is given). `sslmode`/`sslrootcert` are stripped from the URL
/// before `use_postgres_with` (the provider rejects unknown query params).
#[cfg(feature = "postgres")]
fn pg_options(raw: &str) -> Arc<DbContextOptions> {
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
            sslmode.as_deref().unwrap_or("disable"),
        ));
        return Arc::new(builder.build());
    }
    match std::env::var("RUST_EF_PG_SSLROOTCERT")
        .ok()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
    {
        Some(path) => {
            let pem = std::fs::read(&path).expect("read RUST_EF_PG_SSLROOTCERT");
            let certificate =
                native_tls::Certificate::from_pem(&pem).expect("PEM root certificate");
            let mut tls = native_tls::TlsConnector::builder();
            tls.add_root_certificate(certificate);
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
    Arc::new(builder.build())
}

#[cfg(feature = "mysql")]
fn mysql_options(raw: &str) -> Arc<DbContextOptions> {
    use rust_ef_mysql::DbContextOptionsBuilderExt as _;
    let mut builder = DbContextOptionsBuilder::new();
    builder.use_mysql(&mysql_url(raw));
    Arc::new(builder.build())
}

/// Build a provider whose scoped context registers the quota and consistency
/// models.
fn provider(options: Arc<DbContextOptions>) -> Arc<ServiceProvider> {
    ServiceCollection::new()
        .scoped::<DbContext>(move |_| {
            let mut ctx = DbContext::from_options(&options).expect("context");
            register_quota_model(&mut ctx);
            register_consistency_model(&mut ctx);
            Arc::new(ctx)
        })
        .build()
        .expect("provider")
}

/// Drop the quota tables and delete this crate's history row, ignoring errors
/// when the objects do not exist yet.
async fn reset_schema(ctx: &mut DbContext) {
    let db = ctx.provider();
    let _ = db
        .execute_migration_command("DROP TABLE IF EXISTS ai_quota_leases")
        .await;
    let _ = db
        .execute_migration_command("DROP TABLE IF EXISTS ai_quota_counters")
        .await;
    let mut connection = db.get_connection().await.expect("connection");
    let _ = connection
        .execute(
            &format!("DELETE FROM __ef_migrations_history WHERE migration_id = '{MIGRATION_ID}'"),
            &[],
        )
        .await;
}

/// Delete the rows this test wrote, drop the quota tables and remove this
/// crate's history row. The shared `webx_outbox` / `webx_inbox` tables and the
/// other adapters' history rows are left in place.
async fn cleanup(ctx: &mut DbContext, encoded: &str, outbox_ids: &[String]) {
    linq!(
        ctx.set::<QuotaLeaseEntity>(),
        |lease: QuotaLeaseEntity| lease.key == encoded
    )
    .execute_delete()
    .await
    .expect("delete test leases");
    linq!(
        ctx.set::<QuotaCounterEntity>(),
        |counter: QuotaCounterEntity| counter.key == encoded
    )
    .execute_delete()
    .await
    .expect("delete test counters");
    for outbox_id in outbox_ids {
        let outbox_id = outbox_id.clone();
        linq!(ctx.set::<OutboxMessage>(), |row: OutboxMessage| row.id
            == outbox_id)
        .execute_delete()
        .await
        .expect("delete test outbox row");
    }
    reset_schema(ctx).await;
}

/// Provision the shared `webx_outbox` / `webx_inbox` consistency tables when
/// they are absent on a reused database. The outbox migration DDL is reused
/// verbatim; the history INSERT is stripped so a pre-existing outbox history
/// row is never duplicated. This crate does not drop or delete the outbox
/// adapter's tables or history rows.
/// Provision the shared `webx_outbox` / `webx_inbox` consistency tables from
/// the outbox entity model, in a context that registers only those entities.
/// This mirrors the outbox adapter's own bootstrap path; quota tables are
/// untouched and no migration history rows are written here.
async fn ensure_consistency_tables(options: &Arc<DbContextOptions>) {
    let mut ctx = DbContext::from_options(options).expect("context");
    register_consistency_model(&mut ctx);
    ctx.bootstrap()
        .await
        .expect("bootstrap the shared consistency tables");
}

/// Run the port contract against the schema produced by the migration set.
async fn exercise(options: Arc<DbContextOptions>, tenant: &str, dialect: SqlDialect) {
    let provider = provider(options.clone());
    let dir = TempDir::new().expect("temp dir");
    // Only this crate's quota migration set is applied; the shared consistency
    // tables are provisioned from the outbox entity model below.
    let set = MigrationSet::new()
        .with(MIGRATIONS)
        .expect("assemble the quota migration set");
    set.write_to(dir.path(), dialect)
        .expect("write migration scripts");

    let mut ctx = provider
        .create_scope()
        .get_owned::<DbContext>()
        .expect("scoped context");
    reset_schema(&mut ctx).await;

    let applied = ctx.migrate(dir.path()).await.expect("first migrate");
    assert_eq!(
        applied,
        MIGRATIONS.len(),
        "every quota migration applies once"
    );
    let second = ctx.migrate(dir.path()).await.expect("re-apply migrate");
    assert_eq!(second, 0, "a second migrate must be a no-op");

    ensure_consistency_tables(&options).await;

    let key = QuotaKey::new(tenant, "realdb-key", "gpt-4o");
    let encoded = format!("{tenant}:realdb-key:gpt-4o");

    let policy = Arc::new(StaticQuotaPolicy::new(
        QuotaLimits::default()
            .requests_per_minute(4)
            .concurrent_streams(2),
    ));
    let store = Arc::new(EfQuotaStore::new(
        provider.clone(),
        policy,
        EfQuotaOptions::default(),
    ));

    let first = store
        .reserve(ReserveRequest::new(key.clone(), 10).streams(1))
        .await
        .expect("reserve the first slot");
    let second = store
        .reserve(ReserveRequest::new(key.clone(), 10).streams(1))
        .await
        .expect("reserve the second slot");

    let replay = store
        .reserve_idempotent(ReserveRequest::new(key.clone(), 10), "realdb-idem")
        .await
        .expect("reserve the idempotent lease");
    let replay_again = store
        .reserve_idempotent(ReserveRequest::new(key.clone(), 10), "realdb-idem")
        .await
        .expect("idempotent replay");
    assert_eq!(replay.lease_id, replay_again.lease_id);

    store
        .settle(first.clone(), Usage::new(5, 5), 60)
        .await
        .expect("settle the first lease");
    store
        .release(second.clone())
        .await
        .expect("release the second lease");

    let mut check = provider
        .create_scope()
        .get_owned::<DbContext>()
        .expect("scoped context");
    let first_id = first.lease_id.clone();
    let settled = linq!(
        check.set::<QuotaLeaseEntity>(),
        |lease: QuotaLeaseEntity| lease.lease_id == first_id.clone()
    )
    .first_or_default()
    .await
    .expect("lease query");
    assert_eq!(settled.expect("settled lease").status, "settled");

    let events = linq!(check.set::<OutboxMessage>(), |row: OutboxMessage| row
        .event_name
        == "ai.quota.settled".to_string())
    .to_list()
    .await
    .expect("outbox query");
    assert_eq!(
        events.len(),
        1,
        "exactly one settled event in the settle transaction"
    );
    let outbox_id = events[0].id.clone();

    cleanup(&mut check, &encoded, &[outbox_id]).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "requires a PostgreSQL server (POSTGRESQL_CONN / RUST_EF_PG_URL); run with --ignored"]
async fn postgres_quota_lifecycle() {
    let Some(raw) = resolve_conn("POSTGRESQL_CONN", "RUST_EF_PG_URL") else {
        return;
    };
    let options = pg_options(&raw);
    exercise(options, "realdb-pg", SqlDialect::Postgres).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
#[ignore = "requires a MySQL server (MYSQL_CONN / RUST_EF_MYSQL_URL); run with --ignored"]
async fn mysql_quota_lifecycle() {
    let Some(raw) = resolve_conn("MYSQL_CONN", "RUST_EF_MYSQL_URL") else {
        return;
    };
    let options = mysql_options(&raw);
    exercise(options, "realdb-mysql", SqlDialect::Mysql).await;
}
