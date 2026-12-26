//! Real-database verification for PostgreSQL and MySQL.
//!
//! Ignored by default and opt-in per provider:
//!
//! ```text
//! cargo test -p rust-webx-ef-migrate --features postgres,mysql -- --ignored
//! ```
//!
//! PostgreSQL reads `POSTGRESQL_CONN` (fallback `RUST_EF_PG_URL`); MySQL reads
//! `MYSQL_CONN` (fallback `RUST_EF_MYSQL_URL`). Connection strings are read
//! in-process, never logged, and never written to disk. Every case uses a
//! unique probe table and migration id, then drops the probe table and deletes
//! its history row during cleanup.
//!
//! Test-only DSN normalization (not part of the shipped library):
//!
//! * MySQL accepts a `mysql://` / `mariadb://` URL as-is, or an ADO-style
//!   `key=value;...` DSN (`source`/`server`/`host`, `port`, `uid`/`user`,
//!   `pwd`/`password`, `database`/`initial catalog`) which is converted to a
//!   `mysql://` URL before reaching rust-ef.
//! * MySQL TLS: `RUST_EF_MYSQL_SSLMODE` overrides the `ssl-mode` query
//!   parameter and `RUST_EF_MYSQL_SSL_CA` names a PEM CA file appended as
//!   `ssl-ca`. When the CA is set and no mode is given the suite uses
//!   `verify_ca` (the Tencent Cloud CDB server certificate carries a generic
//!   CN without SAN, so `verify_identity` cannot match the endpoint hostname;
//!   CA-chain validation still runs). Unset leaves the provider's secure
//!   default (`required`). Note that sqlx spells the modes with underscores
//!   (`verify_ca` / `verify_identity`).
//! * PostgreSQL TLS: `RUST_EF_PG_SSLMODE` sets the `sslmode` query parameter
//!   and `RUST_EF_PG_SSLROOTCERT` names a PEM root certificate appended as the
//!   libpq-compatible `sslrootcert` parameter; when the root certificate is
//!   set and no mode is given the suite uses `verify-full`. The converted URL
//!   is never echoed to logs or assertions.

#![cfg(any(feature = "postgres", feature = "mysql"))]

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rust_ef::db_context::DbContextOptionsBuilder;
use rust_webx_ef_migrate::{
    DialectKind, MigrateCommand, MigrateRequest, MigrateStatus, OutputFormat,
};
use tempfile::TempDir;

fn unique_prefix(dialect: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{dialect}_{}_{}", std::process::id(), nanos)
}

/// Reads a connection string, preferring `primary` and falling back to
/// `fallback`; `None` when neither is configured, so `--ignored` can skip.
/// The string is read in-process only and is never logged or echoed.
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

#[cfg(feature = "mysql")]
/// Normalizes a MySQL connection input to a `mysql://` URL (test-only).
///
/// A `mysql://` / `mariadb://` URL passes through unchanged. Otherwise the
/// value is parsed as an ADO-style `key=value;...` DSN. `sslmode` is an
/// explicit TLS override appended as `ssl-mode`; `None` leaves the URL to the
/// provider's secure default. Returns `None` when host / user /
/// database cannot be determined. The result is never logged.
fn normalize_mysql_dsn(raw: &str, sslmode: Option<&str>) -> Option<String> {
    let raw = raw.trim();
    let lower = raw.to_ascii_lowercase();
    let url = if lower.starts_with("mysql://") || lower.starts_with("mariadb://") {
        raw.to_string()
    } else {
        let mut host: Option<&str> = None;
        let mut port: Option<&str> = None;
        let mut user: Option<&str> = None;
        let mut password: Option<&str> = None;
        let mut database: Option<&str> = None;

        for pair in raw.split(';') {
            let Some((key, value)) = pair.split_once('=') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            match key.as_str() {
                "source" | "server" | "host" => host = Some(value),
                "port" => port = Some(value),
                "uid" | "user" | "user id" => user = Some(value),
                "pwd" | "password" => password = Some(value),
                "database" | "initial catalog" => database = Some(value),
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

        format!(
            "mysql://{user}:{password}@{host}:{port}/{database}",
            user = percent_encode_component(user),
            password = percent_encode_component(password),
            host = host_name,
            port = port,
            database = percent_encode_component(database),
        )
    };

    let Some(mode) = sslmode.map(str::trim).filter(|m| !m.is_empty()) else {
        return Some(url);
    };
    Some(with_query_param(
        &url,
        "ssl-mode",
        &percent_encode_component(mode),
    ))
}

#[cfg(feature = "postgres")]
/// Applies an explicit PostgreSQL `sslmode` override (test-only, auditable).
///
/// When `mode` is empty, the URL is returned unchanged. Otherwise the existing
/// `sslmode` query pair is replaced, or the parameter is appended.
fn apply_pg_sslmode(url: &str, mode: Option<&str>) -> String {
    let Some(mode) = mode.map(str::trim).filter(|m| !m.is_empty()) else {
        return url.to_string();
    };
    with_query_param(url, "sslmode", &percent_encode_component(mode))
}

#[cfg(feature = "postgres")]
/// Builds the PostgreSQL test connection from the environment: `sslmode` and
/// libpq-compatible `sslrootcert` (percent-encoded path to a PEM CA file).
/// When the root certificate is set and no mode is given, `verify-full` is
/// used so chain and hostname are both validated. The URL is never logged.
fn pg_connection(raw: &str) -> String {
    let sslmode = std::env::var("RUST_EF_PG_SSLMODE")
        .ok()
        .map(|mode| mode.trim().to_string())
        .filter(|mode| !mode.is_empty());
    let root_cert = std::env::var("RUST_EF_PG_SSLROOTCERT")
        .ok()
        .map(|path| path.trim().to_string())
        .filter(|path| !path.is_empty());
    let effective_mode = sslmode
        .clone()
        .or_else(|| root_cert.as_ref().map(|_| "verify-full".to_string()));
    let plaintext = matches!(
        effective_mode
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("disable") | Some("allow")
    );
    let mut url = apply_pg_sslmode(raw, effective_mode.as_deref());
    if !plaintext {
        if let Some(path) = root_cert.as_deref() {
            url = with_query_param(&url, "sslrootcert", &percent_encode_component(path));
        }
    }
    url
}

#[cfg(feature = "postgres")]
/// Removes the named query parameters from a URL (test helper; the library
/// strips them internally before handing the URL to the provider).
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

#[cfg(feature = "postgres")]
/// Builds provider options with the same TLS policy as [`pg_connection`]
/// (used for cleanup, which talks to the provider directly).
fn pg_provider_options(conn: &str) -> rust_ef::db_context::DbContextOptions {
    use rust_ef_postgres::{DbContextOptionsBuilderExt as _, PgTlsMode};

    let sslmode = std::env::var("RUST_EF_PG_SSLMODE")
        .ok()
        .map(|mode| mode.trim().to_ascii_lowercase())
        .filter(|mode| !mode.is_empty());
    let plaintext = matches!(sslmode.as_deref(), Some("disable") | Some("allow"));
    let mut builder = DbContextOptionsBuilder::new();
    if plaintext {
        builder.use_postgres(conn);
        return builder.build();
    }
    let root_cert = std::env::var("RUST_EF_PG_SSLROOTCERT")
        .ok()
        .map(|path| path.trim().to_string())
        .filter(|path| !path.is_empty());
    match root_cert {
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
            let cleaned = strip_query_params_local(conn, &["sslmode", "sslrootcert"]);
            builder.use_postgres_with(&cleaned, move |options| {
                options.tls(PgTlsMode::Require(connector.clone()));
            });
        }
        None => {
            builder.use_postgres(&strip_query_params_local(conn, &["sslrootcert"]));
        }
    }
    builder.build()
}

fn seed_probe(dir: &Path, migration_id: &str, table: &str) {
    let migration_dir = dir.join(migration_id);
    std::fs::create_dir_all(&migration_dir).expect("migration dir");
    std::fs::write(
        migration_dir.join("up.sql"),
        format!(
            "CREATE TABLE {table} (id INT PRIMARY KEY);\n\
             INSERT INTO __ef_migrations_history (migration_id, product_version) \
             VALUES ('{migration_id}', 'rust-webx');"
        ),
    )
    .expect("up.sql");
    std::fs::write(
        migration_dir.join("down.sql"),
        format!("DROP TABLE {table};"),
    )
    .expect("down.sql");
}

#[cfg(feature = "postgres")]
/// Snapshots and clears `__ef_migrations_history` so drift is evaluated only
/// against this probe run; [`restore_history_postgres`] puts the previous rows
/// back after cleanup.
async fn take_history_postgres(conn: &str) -> Vec<(String, String)> {
    use rust_ef::provider::DbValue;

    let options = pg_provider_options(conn);
    let provider = options.create_provider().expect("provider");
    let Ok(mut connection) = provider.get_connection().await else {
        return Vec::new();
    };
    let Ok(rows) = connection
        .query(
            "SELECT migration_id, product_version FROM __ef_migrations_history",
            &[],
        )
        .await
    else {
        return Vec::new();
    };
    let entries: Vec<(String, String)> = rows
        .into_iter()
        .filter_map(|row| match (row.first(), row.get(1)) {
            (Some(DbValue::String(id)), Some(DbValue::String(version))) => {
                Some((id.clone(), version.clone()))
            }
            _ => None,
        })
        .collect();
    let _ = connection
        .execute("DELETE FROM __ef_migrations_history", &[])
        .await;
    entries
}

#[cfg(feature = "postgres")]
async fn restore_history_postgres(conn: &str, entries: &[(String, String)]) {
    if entries.is_empty() {
        return;
    }
    let options = pg_provider_options(conn);
    let provider = options.create_provider().expect("provider");
    let mut connection = provider.get_connection().await.expect("connection");
    for (id, version) in entries {
        let sql = format!(
            "INSERT INTO __ef_migrations_history (migration_id, product_version) \
             VALUES ('{}', '{}')",
            id.replace('\'', "''"),
            version.replace('\'', "''")
        );
        let _ = connection.execute(&sql, &[]).await;
    }
}

#[cfg(feature = "mysql")]
/// Snapshots and clears `__ef_migrations_history` so drift is evaluated only
/// against this probe run; [`restore_history_mysql`] puts the previous rows
/// back after cleanup.
async fn take_history_mysql(conn: &str) -> Vec<(String, String)> {
    use rust_ef::provider::DbValue;
    use rust_ef_mysql::DbContextOptionsBuilderExt as _;

    let mut builder = DbContextOptionsBuilder::new();
    builder.use_mysql(conn);
    let provider = builder.build().create_provider().expect("provider");
    let Ok(mut connection) = provider.get_connection().await else {
        return Vec::new();
    };
    let Ok(rows) = connection
        .query(
            "SELECT migration_id, product_version FROM __ef_migrations_history",
            &[],
        )
        .await
    else {
        return Vec::new();
    };
    let entries: Vec<(String, String)> = rows
        .into_iter()
        .filter_map(|row| match (row.first(), row.get(1)) {
            (Some(DbValue::String(id)), Some(DbValue::String(version))) => {
                Some((id.clone(), version.clone()))
            }
            _ => None,
        })
        .collect();
    let _ = connection
        .execute("DELETE FROM __ef_migrations_history", &[])
        .await;
    entries
}

#[cfg(feature = "mysql")]
async fn restore_history_mysql(conn: &str, entries: &[(String, String)]) {
    use rust_ef_mysql::DbContextOptionsBuilderExt as _;

    if entries.is_empty() {
        return;
    }
    let mut builder = DbContextOptionsBuilder::new();
    builder.use_mysql(conn);
    let provider = builder.build().create_provider().expect("provider");
    let mut connection = provider.get_connection().await.expect("connection");
    for (id, version) in entries {
        let sql = format!(
            "INSERT INTO __ef_migrations_history (migration_id, product_version) \
             VALUES ('{}', '{}')",
            id.replace('\'', "''"),
            version.replace('\'', "''")
        );
        let _ = connection.execute(&sql, &[]).await;
    }
}

#[cfg(feature = "postgres")]
async fn cleanup_postgres(conn: &str, migration_id: &str, table: &str) {
    let options = pg_provider_options(conn);
    let provider = options.create_provider().expect("provider");
    let mut connection = provider.get_connection().await.expect("connection");
    let _ = connection
        .execute(
            &format!("DELETE FROM __ef_migrations_history WHERE migration_id = '{migration_id}'"),
            &[],
        )
        .await;
    let _ = provider
        .execute_migration_command(&format!("DROP TABLE IF EXISTS {table}"))
        .await;
}

#[cfg(feature = "mysql")]
async fn cleanup_mysql(conn: &str, migration_id: &str, table: &str) {
    use rust_ef_mysql::DbContextOptionsBuilderExt as _;

    let mut builder = DbContextOptionsBuilder::new();
    builder.use_mysql(conn);
    let provider = builder.build().create_provider().expect("provider");
    let mut connection = provider.get_connection().await.expect("connection");
    let _ = connection
        .execute(
            &format!("DELETE FROM __ef_migrations_history WHERE migration_id = '{migration_id}'"),
            &[],
        )
        .await;
    let _ = provider
        .execute_migration_command(&format!("DROP TABLE IF EXISTS {table}"))
        .await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "requires a live PostgreSQL; set POSTGRESQL_CONN"]
async fn postgres_apply_check_cycle() {
    let Some(raw) = resolve_conn("POSTGRESQL_CONN", "RUST_EF_PG_URL") else {
        return;
    };
    let conn = pg_connection(&raw);
    let saved_history = take_history_postgres(&conn).await;

    let tmp = TempDir::new().expect("temp dir");
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).expect("dir");
    let prefix = unique_prefix("pg");
    let migration_id = format!("0001_probe_{prefix}");
    let table = format!("webx_migrate_probe_{prefix}");
    seed_probe(&dir, &migration_id, &table);

    let check = MigrateRequest::new(DialectKind::Postgres, dir.to_path_buf(), conn.as_str())
        .with_command(MigrateCommand::Check)
        .with_format(OutputFormat::Json);
    let pending = rust_webx_ef_migrate::run(&check).await.expect("check");
    assert_eq!(pending.status, MigrateStatus::Pending);
    assert_eq!(pending.pending, vec![migration_id.as_str()]);

    let apply = check.clone().with_command(MigrateCommand::Apply);
    let applied = rust_webx_ef_migrate::run(&apply).await.expect("apply");
    assert_eq!(applied.status, MigrateStatus::Applied);
    assert_eq!(applied.applied_count, 1);

    let checked = rust_webx_ef_migrate::run(&check).await.expect("re-check");
    assert_eq!(checked.status, MigrateStatus::UpToDate);

    cleanup_postgres(&conn, &migration_id, &table).await;
    restore_history_postgres(&conn, &saved_history).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
#[ignore = "requires a live MySQL; set MYSQL_CONN"]
async fn mysql_apply_check_cycle() {
    let Some(raw) = resolve_conn("MYSQL_CONN", "RUST_EF_MYSQL_URL") else {
        return;
    };
    let sslmode = std::env::var("RUST_EF_MYSQL_SSLMODE").ok();
    let ssl_ca = std::env::var("RUST_EF_MYSQL_SSL_CA")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let effective_mode = sslmode
        .clone()
        .filter(|mode| !mode.trim().is_empty())
        .or_else(|| ssl_ca.as_ref().map(|_| "verify_ca".to_string()));
    let Some(mut conn) = normalize_mysql_dsn(&raw, effective_mode.as_deref()) else {
        eprintln!("skip: unrecognized MySQL DSN format (expected mysql:// URL or ADO key=value)");
        return;
    };
    if let Some(ca) = ssl_ca.as_deref() {
        conn = with_query_param(&conn, "ssl-ca", &percent_encode_component(ca));
    }
    let saved_history = take_history_mysql(&conn).await;

    let tmp = TempDir::new().expect("temp dir");
    let dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&dir).expect("dir");
    let prefix = unique_prefix("my");
    let migration_id = format!("0001_probe_{prefix}");
    let table = format!("webx_migrate_probe_{prefix}");
    seed_probe(&dir, &migration_id, &table);

    let check = MigrateRequest::new(DialectKind::Mysql, dir.to_path_buf(), conn.as_str())
        .with_command(MigrateCommand::Check)
        .with_format(OutputFormat::Json);
    let pending = rust_webx_ef_migrate::run(&check).await.expect("check");
    assert_eq!(pending.status, MigrateStatus::Pending);
    assert_eq!(pending.pending, vec![migration_id.as_str()]);

    let apply = check.clone().with_command(MigrateCommand::Apply);
    let applied = rust_webx_ef_migrate::run(&apply).await.expect("apply");
    assert_eq!(applied.status, MigrateStatus::Applied);
    assert_eq!(applied.applied_count, 1);

    let checked = rust_webx_ef_migrate::run(&check).await.expect("re-check");
    assert_eq!(checked.status, MigrateStatus::UpToDate);

    cleanup_mysql(&conn, &migration_id, &table).await;
    restore_history_mysql(&conn, &saved_history).await;
}

#[cfg(feature = "mysql")]
#[test]
fn normalize_mysql_ado_dsn_builds_url() {
    let raw = "source=db.example.com:63675;uid=appuser;pwd=p@ss w/rd;database=appdb";
    let url = normalize_mysql_dsn(raw, None).expect("normalized");
    assert_eq!(
        url,
        "mysql://appuser:p%40ss%20w%2Frd@db.example.com:63675/appdb"
    );
}

#[cfg(feature = "mysql")]
#[test]
fn normalize_mysql_ado_defaults_port() {
    let url = normalize_mysql_dsn("host=db.example.com;uid=u;pwd=p;database=d", None)
        .expect("normalized");
    assert!(url.contains("@db.example.com:3306/"));
}

#[cfg(feature = "mysql")]
#[test]
fn normalize_mysql_ado_appends_ssl_mode() {
    let url = normalize_mysql_dsn(
        "host=db.example.com;uid=u;pwd=p;database=d",
        Some("disabled"),
    )
    .expect("normalized");
    assert!(url.contains("?ssl-mode=disabled"));
}

#[cfg(feature = "postgres")]
#[test]
fn pg_sslmode_param_replaces_existing() {
    let url = apply_pg_sslmode("postgres://u:p@host/db?sslmode=require", Some("disable"));
    assert_eq!(url, "postgres://u:p@host/db?sslmode=disable");
}

#[cfg(feature = "postgres")]
#[test]
fn pg_rootcert_appends_percent_encoded_sslrootcert() {
    let url = with_query_param(
        "postgres://u:p@host/db?sslmode=verify-full",
        "sslrootcert",
        &percent_encode_component(r"C:\certs\ca.pem"),
    );
    assert!(url.contains("sslmode=verify-full"));
    assert!(url.contains("sslrootcert=C%3A%5Ccerts%5Cca.pem"));
}
