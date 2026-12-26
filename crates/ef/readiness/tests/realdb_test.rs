//! Real-database (PostgreSQL / MySQL) readiness-gate verification.
//!
//! Ignored by default and opt-in per provider:
//!
//! ```text
//! # PostgreSQL: reads POSTGRESQL_CONN, fallback RUST_EF_PG_URL.
//! cargo test -p rust-webx-readiness-ef --features postgres -- --ignored
//! # MySQL: reads MYSQL_CONN, fallback RUST_EF_MYSQL_URL.
//! cargo test -p rust-webx-readiness-ef --features mysql -- --ignored
//! ```
//!
//! The gate is read-only: it never applies migrations. This test seeds one
//! probe migration through `ctx.migrate`, asserts the contributor reports
//! not-ready before the probe is recorded and ready afterward, then drops the
//! probe table and deletes its history row. Connection strings are read
//! in-process only, never logged or written to disk; TLS is always enforced.

#![cfg(any(feature = "postgres", feature = "mysql"))]

use std::sync::Arc;

use rust_ef::db_context::{DbContext, DbContextOptions, DbContextOptionsBuilder};
use rust_ef::migration::MigrationGateConfig;
use rust_ef::provider::IDatabaseProvider;
use rust_webx_ef_migrations::{MigrationSet, SqlDialect, SqlMigration, SqlScript};
use rust_webx_readiness_ef::MigrationReadinessContributor;
use tempfile::TempDir;
use webx_host::health::IReadinessContributor;

/// Probe migration id this suite seeds and checks against the history table.
///
/// The id leads with a letter so the gate's legacy exact-match path applies:
/// a digit-leading id would parse as a product version and be compared against
/// the (non-version) recorded product version instead of matched by id.
const PROBE_ID: &str = "readiness_probe_init";
/// Probe table this suite creates and drops (own object only).
const PROBE_TABLE: &str = "webx_readiness_probe";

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

/// One probe migration: creates the probe table and records its history row.
fn probe_set() -> MigrationSet {
    let migration = SqlMigration {
        id: PROBE_ID,
        description: "readiness probe migration",
        up: SqlScript::shared(
            "CREATE TABLE IF NOT EXISTS webx_readiness_probe (id INTEGER PRIMARY KEY);\n\
             INSERT INTO __ef_migrations_history (migration_id, product_version) \
             VALUES ('readiness_probe_init', 'rust-webx');",
        ),
        down: SqlScript::shared("DROP TABLE IF EXISTS webx_readiness_probe;"),
    };
    MigrationSet::new()
        .with(&[migration])
        .expect("assemble probe migration set")
}

/// Drop the probe table and delete this suite's own history row (errors on a
/// missing history table are ignored).
async fn reset_probe(provider: &Arc<dyn IDatabaseProvider>) {
    let _ = provider
        .execute_migration_command(&format!("DROP TABLE IF EXISTS {PROBE_TABLE}"))
        .await;
    if let Ok(mut conn) = provider.get_connection().await {
        let _ = conn
            .execute(
                &format!("DELETE FROM __ef_migrations_history WHERE migration_id = '{PROBE_ID}'"),
                &[],
            )
            .await;
    }
}

/// Shared readiness-gate path: not-ready before the probe migration, ready after.
async fn run_readiness_path(options: Arc<DbContextOptions>, dialect: SqlDialect) {
    let provider = options.create_provider().expect("provider");
    let contributor = MigrationReadinessContributor::new(
        provider.clone(),
        Vec::new(),
        None,
        MigrationGateConfig::default().with_min_version(PROBE_ID),
    );

    let before = contributor.check().await;
    assert!(
        !before.ready,
        "not ready before the probe migration is applied: {:?}",
        before.detail
    );

    reset_probe(&provider).await;

    let tmp = TempDir::new().expect("temp dir");
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).expect("create migrations dir");
    probe_set()
        .write_to(&dir, dialect)
        .expect("write probe scripts");

    let ctx = DbContext::from_options(&options).expect("context");
    let applied = ctx.migrate(&dir).await.expect("first migrate");
    assert_eq!(applied, 1, "fresh database applies the probe migration");
    let again = ctx.migrate(&dir).await.expect("second migrate");
    assert_eq!(again, 0, "a second migrate must be a no-op");

    let after = contributor.check().await;
    assert!(
        after.ready,
        "ready after the probe migration is applied: {:?}",
        after.detail
    );

    reset_probe(&provider).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "requires a PostgreSQL server (POSTGRESQL_CONN / RUST_EF_PG_URL); run with --ignored"]
async fn postgres_readiness_gate() {
    let Some(raw) = resolve_conn("POSTGRESQL_CONN", "RUST_EF_PG_URL") else {
        return;
    };
    let options = Arc::new(pg_options(&raw));
    run_readiness_path(options, SqlDialect::Postgres).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
#[ignore = "requires a MySQL server (MYSQL_CONN / RUST_EF_MYSQL_URL); run with --ignored"]
async fn mysql_readiness_gate() {
    let Some(raw) = resolve_conn("MYSQL_CONN", "RUST_EF_MYSQL_URL") else {
        return;
    };
    let options = Arc::new(mysql_options(&raw));
    run_readiness_path(options, SqlDialect::Mysql).await;
}
