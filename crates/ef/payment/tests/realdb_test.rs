//! Real-database (PostgreSQL / MySQL) lifecycle tests for the payment EF inbox
//! adapter.
//!
//! Ignored by default and opt-in per provider:
//!
//! ```text
//! cargo test -p rust-webx-pay-ef --features postgres,mysql -- --ignored --test-threads=1
//! ```
//!
//! PostgreSQL reads `POSTGRESQL_CONN` (fallback `RUST_EF_PG_URL`); MySQL reads
//! `MYSQL_CONN` (fallback `RUST_EF_MYSQL_URL`). Connection strings are read
//! in-process only, never logged or persisted. Every case writes the crate's
//! migrations to a temp dir, runs the `ctx.migrate` path, exercises the inbox
//! contract (dedup, lease/claim, complete, retry/backoff, dead-letter, purge)
//! against the migrated schema, then drops the adapter table and deletes only
//! this crate's history rows so a shared database stays clean and the run is
//! repeatable.

#![cfg(any(feature = "postgres", feature = "mysql"))]

use std::sync::Arc;

use rust_dix::{ScopeFactory, ServiceCollection, ServiceProvider};
use rust_ef::db_context::{DbContext, DbContextOptions, DbContextOptionsBuilder};
use rust_ef::prelude::*;
use rust_webx_ef_migrations::{MigrationSet, SqlDialect};
use webx_pay::{PaymentEvent, PaymentEventType, ProviderId};
use webx_pay_ef::{
    EfPaymentInbox, IPaymentInbox, PaymentWebhookInbox, RecordOutcome, MIGRATIONS, MIGRATION_ID,
};

const TABLES: &[&str] = &["payment_webhook_inbox"];

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn event(dedupe_key: &str) -> PaymentEvent {
    PaymentEvent::new(ProviderId::Stripe, PaymentEventType::Succeeded, dedupe_key)
}

// ---------------------------------------------------------------------------
// Connection helpers (test-only; credentials originate only from the env).
// ---------------------------------------------------------------------------

/// Reads a connection string, preferring `primary` and falling back to
/// `fallback`; `None` when neither is configured, so `--ignored` can skip.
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

/// Percent-encodes a URL component; keeps the RFC 3986 unreserved set.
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
/// A `mysql://` / `mariadb://` URL passes through unchanged; otherwise the
/// value is parsed as an ADO-style `key=value;...` DSN (`source`/`server`/
/// `host`, `port`, `uid`/`user`, `pwd`/`password`, `database`).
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
            "uid" | "user" | "user id" => user = Some(value.trim()),
            "pwd" | "password" => password = Some(value.trim()),
            "database" | "initial catalog" => database = Some(value.trim()),
            _ => {}
        }
    }

    let Some(host) = host else {
        return raw.to_string();
    };
    let (host_name, host_port) = match host.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => (h, Some(p)),
        _ => (host, None),
    };
    let port = port.or(host_port).unwrap_or("3306");
    let Some(user) = user else {
        return raw.to_string();
    };
    let Some(database) = database else {
        return raw.to_string();
    };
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

#[cfg(feature = "postgres")]
/// Builds PostgreSQL options from the environment: optional `RUST_EF_PG_SSLMODE`
/// and `RUST_EF_PG_SSLROOTCERT` PEM root CA (verify-full when the CA is set
/// and no mode is given). Never calls `.insecure()`.
fn pg_options(raw: &str) -> DbContextOptions {
    use rust_ef_postgres::{DbContextOptionsBuilderExt as _, PgTlsMode};

    let sslmode = std::env::var("RUST_EF_PG_SSLMODE")
        .ok()
        .map(|mode| mode.trim().to_ascii_lowercase())
        .filter(|mode| !mode.is_empty());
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
        .map(|path| path.trim().to_string())
        .filter(|path| !path.is_empty())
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
    builder.build()
}

#[cfg(feature = "mysql")]
/// Builds MySQL options from the environment: `ssl-mode` from
/// `RUST_EF_MYSQL_SSLMODE` (defaults to `verify_ca` when `RUST_EF_MYSQL_SSL_CA`
/// is set), and the PEM CA appended as `ssl-ca`. Never calls `.insecure()`.
fn mysql_options(raw: &str) -> DbContextOptions {
    use rust_ef_mysql::DbContextOptionsBuilderExt as _;

    let mut url = normalize_mysql_dsn(raw);
    let mode = std::env::var("RUST_EF_MYSQL_SSLMODE")
        .ok()
        .map(|mode| mode.trim().to_string())
        .filter(|mode| !mode.is_empty());
    let ca = std::env::var("RUST_EF_MYSQL_SSL_CA")
        .ok()
        .map(|path| path.trim().to_string())
        .filter(|path| !path.is_empty());
    let effective = mode.or_else(|| ca.as_ref().map(|_| "verify_ca".to_string()));
    if let Some(mode) = effective {
        url = with_query_param(&url, "ssl-mode", &percent_encode_component(&mode));
    }
    if let Some(ca) = ca {
        url = with_query_param(&url, "ssl-ca", &percent_encode_component(&ca));
    }
    let mut builder = DbContextOptionsBuilder::new();
    builder.use_mysql(&url);
    builder.build()
}

// ---------------------------------------------------------------------------
// Migration path and contract exercise.
// ---------------------------------------------------------------------------

/// Drops the adapter table and deletes only this crate's history rows. Errors
/// are tolerated when the objects do not exist yet (first run).
async fn cleanup(options: &Arc<DbContextOptions>) {
    let provider = options.create_provider().expect("provider");
    for table in TABLES {
        let _ = provider
            .execute_migration_command(&format!("DROP TABLE IF EXISTS {table}"))
            .await;
    }
    if let Ok(mut conn) = provider.get_connection().await {
        let sql =
            format!("DELETE FROM __ef_migrations_history WHERE migration_id = '{MIGRATION_ID}'");
        let _ = conn.execute(&sql, &[]).await;
    }
}

/// Writes the migrations for `dialect`, applies them through `ctx.migrate`, and
/// proves a second apply is a no-op.
async fn migrate_and_verify(options: &Arc<DbContextOptions>, dialect: SqlDialect) {
    let tmp = tempfile::TempDir::new().expect("temp dir");
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).expect("dir");

    let set = MigrationSet::new().with(MIGRATIONS).expect("assemble set");
    set.write_to(&dir, dialect).expect("write scripts");

    let ctx = DbContext::from_options(options).expect("context");
    let applied = ctx.migrate(&dir).await.expect("first migrate");
    assert_eq!(
        applied,
        MIGRATIONS.len(),
        "fresh database applies all migrations"
    );
    let second = ctx.migrate(&dir).await.expect("re-apply migrate");
    assert_eq!(second, 0, "a second migrate must be a no-op");
}

/// Resolves a scoped inbox over the shared options, mirroring the application
/// DI wiring. The provider is returned alongside the inbox so the DI container
/// outlives the services it creates.
fn inbox_over(
    options: &Arc<DbContextOptions>,
    max_attempts: i32,
) -> (Arc<ServiceProvider>, Arc<dyn IPaymentInbox>) {
    let scoped = Arc::clone(options);
    let provider = ServiceCollection::new()
        .scoped::<DbContext>(move |_| Arc::new(DbContext::from_options(&scoped).expect("context")))
        .build()
        .expect("provider");
    let services: Arc<dyn ScopeFactory> =
        provider.get::<dyn ScopeFactory>().expect("scope factory");
    let inbox = Arc::new(EfPaymentInbox::new(services, max_attempts));
    (provider, inbox)
}

/// Reads one inbox row by id through a fresh scoped context (assertions only).
async fn read_row(options: &Arc<DbContextOptions>, id: &str) -> PaymentWebhookInbox {
    let mut ctx = DbContext::from_options(options).expect("context");
    let target = id.to_string();
    linq!(
        ctx.set::<PaymentWebhookInbox>(),
        |row: PaymentWebhookInbox| row.id == target
    )
    .first_or_default()
    .await
    .expect("query row")
    .expect("row exists")
}

/// Inbox contract walk-through on the migrated schema.
async fn exercise_payment(options: &Arc<DbContextOptions>) {
    let (_provider, inbox) = inbox_over(options, 2);

    // Persist-first: the first delivery is inserted; the duplicate is detected
    // by the unique `(provider, dedupe_key)` index.
    assert_eq!(
        inbox.record(event("evt_p1")).await.expect("first record"),
        RecordOutcome::Inserted
    );
    assert_eq!(
        inbox
            .record(event("evt_p1"))
            .await
            .expect("duplicate record"),
        RecordOutcome::Duplicate
    );
    assert_eq!(
        inbox
            .record(event("evt_p2"))
            .await
            .expect("second provider event"),
        RecordOutcome::Inserted
    );

    let now = unix_now();
    let claimed = inbox.claim(now, 10, 30).await.expect("claim");
    assert_eq!(claimed.len(), 2);
    let mut keys: Vec<String> = claimed
        .iter()
        .map(|entry| entry.event().expect("payload").dedupe_key)
        .collect();
    keys.sort();
    assert_eq!(keys, ["evt_p1", "evt_p2"]);

    // The lease is still held: another tick claims nothing.
    assert!(inbox
        .claim(now + 1, 10, 30)
        .await
        .expect("claim during lease")
        .is_empty());

    // Complete both rows; a repeated complete is a no-op and the rows leave
    // the claimable set.
    let first_id = claimed[0].id.clone();
    let second_id = claimed[1].id.clone();
    inbox.complete(&first_id).await.expect("complete");
    inbox
        .complete(&first_id)
        .await
        .expect("idempotent complete");
    inbox.complete(&second_id).await.expect("complete second");

    // Failure path: with max_attempts = 2 the first failure backs off, the
    // second dead-letters the row.
    inbox.record(event("evt_p3")).await.expect("record p3");
    let p3 = inbox.claim(unix_now(), 10, 30).await.expect("claim p3");
    assert_eq!(p3.len(), 1);
    let p3_id = p3[0].id.clone();

    let before = unix_now();
    inbox.fail(&p3_id, "provider down", 2).await.expect("fail");
    let first = read_row(options, &p3_id).await;
    assert_eq!(first.attempts, 1);
    assert_eq!(first.last_error.as_deref(), Some("provider down"));
    assert_eq!(first.locked_until, 0, "failure releases the lease");
    assert!(
        first.next_attempt_at >= before + 2,
        "first retry uses base delay"
    );
    assert!(first.dead_lettered_at.is_none());

    // A row in backoff is not claimable before its own `next_attempt_at`; the
    // other two rows are already processed. The claim time is derived from the
    // persisted schedule so second-resolution clock ticks cannot blur the
    // boundary.
    let backoff_claim = inbox
        .claim(first.next_attempt_at - 1, 10, 30)
        .await
        .expect("claim during backoff");
    assert!(backoff_claim.is_empty());

    inbox
        .fail(&p3_id, "provider down again", 2)
        .await
        .expect("fail again");
    let second = read_row(options, &p3_id).await;
    assert_eq!(second.attempts, 2);
    assert!(second.dead_lettered_at.is_some(), "row is dead-lettered");
    // p3 is dead-lettered and the other rows are processed: nothing claimable
    // far in the future.
    assert!(inbox
        .claim(unix_now() + 86_400, 10, 30)
        .await
        .expect("claim after dead-letter")
        .is_empty());

    // Purge processed rows before a future cutoff; a second purge is a no-op.
    let purged = inbox
        .purge_processed(unix_now() + 3600)
        .await
        .expect("purge processed");
    assert!(purged >= 1, "at least one processed row is purged");
    assert_eq!(
        inbox
            .purge_processed(unix_now() + 3600)
            .await
            .expect("purge again"),
        0
    );
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "requires a live PostgreSQL; set POSTGRESQL_CONN (or RUST_EF_PG_URL)"]
async fn postgres_payment_lifecycle() {
    let Some(raw) = resolve_conn("POSTGRESQL_CONN", "RUST_EF_PG_URL") else {
        return;
    };
    let options = Arc::new(pg_options(&raw));
    cleanup(&options).await;
    migrate_and_verify(&options, SqlDialect::Postgres).await;
    exercise_payment(&options).await;
    cleanup(&options).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
#[ignore = "requires a live MySQL; set MYSQL_CONN (or RUST_EF_MYSQL_URL)"]
async fn mysql_payment_lifecycle() {
    let Some(raw) = resolve_conn("MYSQL_CONN", "RUST_EF_MYSQL_URL") else {
        return;
    };
    let options = Arc::new(mysql_options(&raw));
    cleanup(&options).await;
    migrate_and_verify(&options, SqlDialect::Mysql).await;
    exercise_payment(&options).await;
    cleanup(&options).await;
}
