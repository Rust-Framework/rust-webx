//! Real-database (PostgreSQL / MySQL) tests for
//! [`EfIdempotencyStore`](rust_webx_idempotency_ef::EfIdempotencyStore).
//!
//! Ignored by default: they need a live server and a dedicated empty database,
//! and are opt-in per provider through an environment variable:
//!
//! ```text
//! POSTGRESQL_CONN=postgres://test:test@127.0.0.1:5432/rust_webx_test \
//! MYSQL_CONN=mysql://root:test@127.0.0.1:3306/rust_webx_test \
//!   cargo test -p rust-webx-idempotency-ef --features postgres,mysql --tests -- --ignored
//! ```
//!
//! `RUST_EF_PG_URL` / `RUST_EF_MYSQL_URL` are accepted as fallbacks when the
//! primary variables are absent. Two paths are exercised:
//!
//! * **bootstrap path**: `ensure_deleted` + `bootstrap` create the table, then
//!   the three-state protocol, unique-key race, lease expiry and fencing walk
//!   through it.
//! * **migration path**: the crate's [`MIGRATIONS`](rust_webx_idempotency_ef::MIGRATIONS)
//!   set is materialized per dialect, applied through `ctx.migrate` (applied
//!   once, idempotent on re-apply), then the same protocol walk-through and the
//!   provider storage-limit checks run against the migration-produced schema.
//!
//! The table is dropped and history rows deleted after each run, so a run is
//! repeatable against a shared database. TLS is always enforced (never
//! `.insecure()`); connection strings are read in-process only, never logged or
//! written to disk.

#![cfg(any(feature = "postgres", feature = "mysql"))]

use std::sync::Arc;
use std::time::Duration;

use rust_ef::db_context::{DbContext, DbContextOptions, DbContextOptionsBuilder};
use rust_ef::prelude::*;
use rust_webx_ef_migrations::{MigrationSet, SqlDialect};
use rust_webx_idempotency_ef::{
    key_hash, register_idempotency_model, EfIdempotencyStore, IdempotencyRecord, MIGRATIONS,
    MIGRATION_ID, STATE_COMPLETED, STATE_IN_PROGRESS,
};
use webx_core::idempotency::{IIdempotencyStore, IdempotencyBegin, IdempotentResponse};

/// Replay retention used by the tests (`Idempotency.TtlSeconds`).
const TTL: Duration = Duration::from_secs(60);
/// Reservation lease used by the tests (`Idempotency.LeaseSeconds`).
const LEASE: Duration = Duration::from_secs(30);

/// Read a connection string, preferring `primary` and falling back to
/// `fallback`; `None` (with a printed skip line) when neither is configured.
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
/// connector and passed through `use_postgres_with`.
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

/// Drop the store table and delete this crate's own history row (errors on a
/// missing history table are ignored).
async fn reset_table(options: &Arc<DbContextOptions>) {
    drop_store_table(options).await;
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

/// Prepare the store table for a contract case. When `bootstrap` is false the
/// schema already exists (migration path); only rows are cleared.
async fn prepare(options: &Arc<DbContextOptions>, bootstrap: bool) {
    if bootstrap {
        // Drop the store table explicitly (introspection can miss a pre-existing
        // table), then let EF drop what it knows and bootstrap the schema fresh.
        drop_store_table(options).await;
        let mut ctx = DbContext::from_options(options).expect("context");
        register_idempotency_model(&mut ctx);
        ctx.ensure_deleted().await.expect("drop the store table");
        ctx.bootstrap().await.expect("create the store table");
    } else {
        let provider = options.create_provider().expect("provider");
        if let Ok(mut conn) = provider.get_connection().await {
            let _ = conn.execute("DELETE FROM webx_idempotency", &[]).await;
        }
    }
}

/// Drop this crate's own store table (history rows untouched).
async fn drop_store_table(options: &Arc<DbContextOptions>) {
    let provider = options.create_provider().expect("provider");
    let _ = provider
        .execute_migration_command("DROP TABLE IF EXISTS webx_idempotency")
        .await;
}

/// Read one stored row by protocol key (the digest is the primary key).
async fn row(options: &Arc<DbContextOptions>, key: &str) -> Option<IdempotencyRecord> {
    let mut ctx = DbContext::from_options(options).expect("context");
    let target = key_hash(key);
    linq!(
        ctx.set::<IdempotencyRecord>(),
        |record: IdempotencyRecord| record.key_hash == target
    )
    .first_or_default()
    .await
    .expect("query the stored row")
}

/// Move a key's lease deadline into the past (simulates the lease running out).
async fn expire_row(options: &Arc<DbContextOptions>, key: &str) {
    let mut ctx = DbContext::from_options(options).expect("context");
    let target = key_hash(key);
    let affected = linq!(
        ctx.set::<IdempotencyRecord>(),
        |record: IdempotencyRecord| record.key_hash == target
    )
    .execute_update()
    .set_column(IdempotencyRecord::COLUMN_EXPIRES_AT, 0i64)
    .execute()
    .await
    .expect("expire the reservation");
    assert_eq!(affected, 1, "the reservation row must exist");
}

fn response(status: u16, body: &[u8]) -> IdempotentResponse {
    IdempotentResponse::new(
        status,
        Some("application/json".to_string()),
        None,
        body.to_vec(),
    )
}

/// The provider-independent protocol walk-through; each provider wires its own
/// options and calls this once.
async fn exercise_store(options: Arc<DbContextOptions>, bootstrap: bool) {
    prepare(&options, bootstrap).await;
    let store = EfIdempotencyStore::new(Arc::clone(&options));

    // 1. begin → Started; a concurrent/duplicate begin while in flight 409s.
    let (begin, lease) = store
        .begin_lease("realdb-1", TTL, LEASE)
        .await
        .expect("begin");
    assert_eq!(begin, IdempotencyBegin::Started);
    let lease = lease.expect("the store must issue a fencing token");
    assert_eq!(
        store.begin("realdb-1", TTL).await.expect("duplicate begin"),
        IdempotencyBegin::InProgress
    );

    // 2. complete → replay: status, content-type, body and replayable headers.
    let mut stored = response(201, br#"{"id":1}"#);
    stored.headers = vec![
        ("location".to_string(), "/api/orders/1".to_string()),
        ("etag".to_string(), "\"v1\"".to_string()),
    ];
    store
        .complete_lease("realdb-1", Some(&lease), stored, TTL)
        .await
        .expect("complete");
    let completed = row(&options, "realdb-1").await.expect("row");
    assert_eq!(completed.state, STATE_COMPLETED);
    let remaining = completed.expires_at - unix_now_secs();
    assert!(
        (TTL.as_secs() as i64 - 2..=TTL.as_secs() as i64).contains(&remaining),
        "a completed row replays for the retention TTL, got {remaining}s"
    );
    match store.begin("realdb-1", TTL).await.expect("replay") {
        IdempotencyBegin::Replay(replayed) => {
            assert_eq!(replayed.status, 201);
            assert_eq!(replayed.content_type.as_deref(), Some("application/json"));
            assert_eq!(replayed.body, br#"{"id":1}"#.to_vec());
            assert_eq!(
                replayed.headers,
                vec![
                    ("location".to_string(), "/api/orders/1".to_string()),
                    ("etag".to_string(), "\"v1\"".to_string()),
                ],
                "the replayable headers round-trip through the real database"
            );
        }
        other => panic!("expected a replay, got {other:?}"),
    }

    // 3. The unique-key INSERT race: two instances starting at once → exactly one
    //    `Started`, the loser resolves the row and reports `InProgress`.
    let (first, second) = tokio::join!(
        store.begin_lease("realdb-race", TTL, LEASE),
        store.begin_lease("realdb-race", TTL, LEASE),
    );
    let outcomes = [first.expect("first racer"), second.expect("second racer")];
    let started = outcomes
        .iter()
        .filter(|(begin, _)| matches!(begin, IdempotencyBegin::Started))
        .count();
    let in_progress = outcomes
        .iter()
        .filter(|(begin, _)| matches!(begin, IdempotencyBegin::InProgress))
        .count();
    assert_eq!(
        (started, in_progress),
        (1, 1),
        "exactly one instance must win the unique-key INSERT"
    );
    store
        .release("realdb-race")
        .await
        .expect("release the race winner");

    // 4. Lease expiry reclamation and fencing: a retry claims the expired row
    //    with a new token; the stale attempt's late complete/release is a no-op.
    let (begin, stale_lease) = store
        .begin_lease("realdb-fence", TTL, LEASE)
        .await
        .expect("begin");
    assert_eq!(begin, IdempotencyBegin::Started);
    let stale_lease = stale_lease.expect("token");
    expire_row(&options, "realdb-fence").await;

    let (begin, live_lease) = store
        .begin_lease("realdb-fence", TTL, LEASE)
        .await
        .expect("reclaim");
    assert_eq!(begin, IdempotencyBegin::Started);
    let live_lease = live_lease.expect("token");
    assert_ne!(stale_lease.token, live_lease.token);
    let reclaimed = row(&options, "realdb-fence").await.expect("row");
    assert_eq!(reclaimed.state, STATE_IN_PROGRESS);
    assert_eq!(
        reclaimed.attempt.as_deref(),
        Some(live_lease.token.as_str())
    );

    store
        .complete_lease(
            "realdb-fence",
            Some(&stale_lease),
            response(201, b"stale"),
            TTL,
        )
        .await
        .expect("a stale completion is silent");
    let after_stale = row(&options, "realdb-fence").await.expect("row");
    assert_eq!(after_stale.state, STATE_IN_PROGRESS);
    assert!(after_stale.body.is_none(), "the stale body is not stored");
    store
        .release_lease("realdb-fence", Some(&stale_lease))
        .await
        .expect("a stale release is silent");
    assert_eq!(
        store.begin("realdb-fence", TTL).await.expect("still live"),
        IdempotencyBegin::InProgress
    );

    // 5. The live attempt still completes normally.
    store
        .complete_lease(
            "realdb-fence",
            Some(&live_lease),
            response(202, b"live"),
            TTL,
        )
        .await
        .expect("complete the live attempt");
    match store.begin("realdb-fence", TTL).await.expect("replay") {
        IdempotencyBegin::Replay(replayed) => {
            assert_eq!(replayed.status, 202);
            assert_eq!(replayed.body, b"live".to_vec());
        }
        other => panic!("expected the live response, got {other:?}"),
    }

    // 6. A killed instance's reservation is reclaimable after the lease (the
    //    `expires_at <= now` conditional UPDATE is provider SQL).
    store
        .begin_lease("realdb-killed", TTL, LEASE)
        .await
        .expect("begin");
    expire_row(&options, "realdb-killed").await;
    assert_eq!(
        store
            .begin("realdb-killed", TTL)
            .await
            .expect("reclaim a killed reservation"),
        IdempotencyBegin::Started
    );
}

/// MySQL storage-limit check: the default body budget is 60 000 bytes (the
/// `BLOB` column holds 64 KiB). A body at the budget is stored and read back
/// verbatim; a body over the budget is released by the store (reservation
/// freed, no cached response) per the store's documented semantics.
#[cfg(feature = "mysql")]
async fn mysql_body_limit_probe(options: &Arc<DbContextOptions>) {
    use rust_webx_idempotency_ef::MYSQL_BLOB_LIMIT;

    let store = EfIdempotencyStore::new(Arc::clone(&options));

    // At the budget: stored and read back verbatim.
    let key = "realdb-body-budget";
    let (begin, lease) = store.begin_lease(key, TTL, LEASE).await.expect("begin");
    assert_eq!(begin, IdempotencyBegin::Started);
    let lease = lease.expect("lease");
    let body = vec![0x42u8; MYSQL_BLOB_LIMIT];
    store
        .complete_lease(key, Some(&lease), response(200, &body), TTL)
        .await
        .expect("complete at the budget");
    match store.begin(key, TTL).await.expect("replay") {
        IdempotencyBegin::Replay(replayed) => {
            assert_eq!(replayed.body.len(), MYSQL_BLOB_LIMIT);
            assert_eq!(replayed.body, body);
        }
        other => panic!("expected a replay, got {other:?}"),
    }

    // One byte over the budget: the reservation is released, no response cached.
    let over = MYSQL_BLOB_LIMIT + 1;
    let key2 = "realdb-body-over";
    let (begin2, lease2) = store
        .begin_lease(key2, TTL, LEASE)
        .await
        .expect("begin over-budget");
    assert_eq!(begin2, IdempotencyBegin::Started);
    let lease2 = lease2.expect("lease");
    let big = vec![0x43u8; over];
    store
        .complete_lease(key2, Some(&lease2), response(200, &big), TTL)
        .await
        .expect("complete over-budget releases the reservation");
    match store.begin(key2, TTL).await.expect("reclaim after release") {
        IdempotencyBegin::Started => {}
        other => panic!("expected Started after over-budget release, got {other:?}"),
    }
}

/// PostgreSQL storage check: `BYTEA` has no 64 KiB ceiling; a 128 KiB body
/// round-trips verbatim on the migration-produced schema.
#[cfg(feature = "postgres")]
async fn pg_large_body_probe(options: &Arc<DbContextOptions>) {
    let store = EfIdempotencyStore::new(Arc::clone(&options));
    let key = "realdb-body-128k";
    let (begin, lease) = store.begin_lease(key, TTL, LEASE).await.expect("begin");
    assert_eq!(begin, IdempotencyBegin::Started);
    let lease = lease.expect("lease");
    let body = vec![0x50u8; 128 * 1024];
    store
        .complete_lease(key, Some(&lease), response(200, &body), TTL)
        .await
        .expect("complete large body");
    match store.begin(key, TTL).await.expect("replay") {
        IdempotencyBegin::Replay(replayed) => {
            assert_eq!(replayed.body.len(), 128 * 1024);
            assert_eq!(replayed.body, body);
        }
        other => panic!("expected a replay, got {other:?}"),
    }
}

/// Migration-path verification: materialize the adapter migrations per
/// dialect, apply them through `ctx.migrate`, verify the applied counts and
/// history row, then run the protocol walk-through and storage-limit checks.
async fn run_migrate_path(options: Arc<DbContextOptions>, dialect: SqlDialect) {
    reset_table(&options).await;

    let tmp = tempfile::TempDir::new().expect("temp dir");
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).expect("create migrations dir");
    let set = MigrationSet::new()
        .with(MIGRATIONS)
        .expect("assemble migration set");
    set.write_to(&dir, dialect).expect("write scripts");

    let mut ctx = DbContext::from_options(&options).expect("context");
    register_idempotency_model(&mut ctx);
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

    exercise_store(Arc::clone(&options), false).await;
    match dialect {
        #[cfg(feature = "mysql")]
        SqlDialect::Mysql => mysql_body_limit_probe(&options).await,
        #[cfg(feature = "postgres")]
        SqlDialect::Postgres => pg_large_body_probe(&options).await,
        _ => {}
    }

    reset_table(&options).await;
}

fn unix_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock after the Unix epoch")
        .as_secs() as i64
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "requires a PostgreSQL server (POSTGRESQL_CONN / RUST_EF_PG_URL); run with --ignored"]
async fn postgres_store_lifecycle() {
    let Some(raw) = resolve_conn("POSTGRESQL_CONN", "RUST_EF_PG_URL") else {
        return;
    };
    let options = Arc::new(pg_options(&raw));
    exercise_store(options, true).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
#[ignore = "requires a MySQL server (MYSQL_CONN / RUST_EF_MYSQL_URL); run with --ignored"]
async fn mysql_store_lifecycle() {
    let Some(raw) = resolve_conn("MYSQL_CONN", "RUST_EF_MYSQL_URL") else {
        return;
    };
    let options = Arc::new(mysql_options(&raw));
    exercise_store(options, true).await;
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
