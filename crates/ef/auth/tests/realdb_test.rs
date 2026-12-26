//! Real-database (PostgreSQL / MySQL) lifecycle tests for the auth EF adapter.
//!
//! Ignored by default and opt-in per provider:
//!
//! ```text
//! cargo test -p rust-webx-auth-ef --features postgres,mysql -- --ignored --test-threads=1
//! ```
//!
//! PostgreSQL reads `POSTGRESQL_CONN` (fallback `RUST_EF_PG_URL`); MySQL reads
//! `MYSQL_CONN` (fallback `RUST_EF_MYSQL_URL`). Connection strings are read
//! in-process only, never logged or persisted. Every case writes the crate's
//! migrations to a temp dir, runs the `ctx.migrate` path, exercises the
//! refresh-token and session contracts against the migrated schema, then
//! drops the adapter tables and deletes only this crate's history rows so a
//! shared database stays clean and the run is repeatable.

#![cfg(any(feature = "postgres", feature = "mysql"))]

use std::sync::Arc;

use rust_ef::db_context::{DbContext, DbContextOptions, DbContextOptionsBuilder};
use rust_webx_ef_migrations::{MigrationSet, SqlDialect};
use webx_auth_ef::{
    register_refresh_token_model, EfRefreshTokenStore, EfSessionRepository, MIGRATIONS,
    MIGRATION_ID,
};
use webx_core::security::{
    IRefreshTokenStore, ISessionRepository, RefreshRotation, RefreshTokenRecord,
    RefreshTokenStatus, SessionRecord,
};

const TABLES: &[&str] = &["auth_refresh_tokens", "auth_sessions"];

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

fn refresh_record(id: &str, family: &str, now: u64) -> RefreshTokenRecord {
    RefreshTokenRecord {
        token_id: id.to_string(),
        secret_hash: "hash".to_string(),
        family_id: family.to_string(),
        generation: 0,
        subject: "realdb-user-1".to_string(),
        tenant_id: Some("tenant-1".to_string()),
        client_id: None,
        issued_at_unix_secs: now,
        expires_at_unix_secs: now + 3600,
        used_at_unix_secs: None,
        status: RefreshTokenStatus::Active,
        family_created_at_unix_secs: now,
    }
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

/// Drops the adapter tables and deletes only this crate's history rows.
/// Errors are tolerated when the objects do not exist yet (first run).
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

    let mut ctx = DbContext::from_options(options).expect("context");
    register_refresh_token_model(&mut ctx);
    let applied = ctx.migrate(&dir).await.expect("first migrate");
    assert_eq!(
        applied,
        MIGRATIONS.len(),
        "fresh database applies all migrations"
    );
    let second = ctx.migrate(&dir).await.expect("re-apply migrate");
    assert_eq!(second, 0, "a second migrate must be a no-op");
}

/// Refresh-token and session contract walk-through on the migrated schema.
async fn exercise_auth(options: &Arc<DbContextOptions>) {
    let tokens = EfRefreshTokenStore::from_options(Arc::clone(options));
    let now = now();

    // Issue / load / rotate round-trip.
    tokens
        .insert(refresh_record("realdb-t1", "realdb-f1", now))
        .await
        .expect("insert refresh token");
    let loaded = tokens
        .get("realdb-t1")
        .await
        .expect("get refresh token")
        .expect("token row exists");
    assert_eq!(loaded.family_id, "realdb-f1");
    assert_eq!(loaded.status, RefreshTokenStatus::Active);

    let rotated = tokens
        .rotate(
            "realdb-t1",
            now + 10,
            refresh_record("realdb-t2", "realdb-f1", now + 10),
        )
        .await
        .expect("rotate");
    assert_eq!(rotated, RefreshRotation::Rotated);
    assert_eq!(
        tokens.get("realdb-t1").await.unwrap().unwrap().status,
        RefreshTokenStatus::Used
    );
    assert_eq!(
        tokens.get("realdb-t2").await.unwrap().unwrap().status,
        RefreshTokenStatus::Active
    );

    // Reuse detection: replaying the consumed token reports `Reused`.
    assert_eq!(
        tokens
            .rotate(
                "realdb-t1",
                now + 20,
                refresh_record("realdb-t3", "realdb-f1", now + 20)
            )
            .await
            .unwrap(),
        RefreshRotation::Reused
    );

    // Family revocation: the rotated token in the same family can no longer
    // rotate; its status becomes `Revoked`.
    assert_eq!(tokens.revoke_family("realdb-f1").await.unwrap(), 2);
    assert_eq!(
        tokens
            .rotate(
                "realdb-t2",
                now + 30,
                refresh_record("realdb-t4", "realdb-f1", now + 30)
            )
            .await
            .unwrap(),
        RefreshRotation::Revoked
    );

    // Subject-scoped revocation only touches that subject's tokens.
    tokens
        .insert(refresh_record("realdb-a1", "realdb-fa", now))
        .await
        .expect("insert a1");
    let mut other = refresh_record("realdb-b1", "realdb-fb", now);
    other.subject = "realdb-user-2".to_string();
    tokens.insert(other).await.expect("insert b1");
    assert_eq!(
        tokens
            .revoke_all_for_subject("realdb-user-1")
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        tokens.get("realdb-a1").await.unwrap().unwrap().status,
        RefreshTokenStatus::Revoked
    );
    assert_eq!(
        tokens.get("realdb-b1").await.unwrap().unwrap().status,
        RefreshTokenStatus::Active
    );

    // An expired token reports `Expired`, not `Rotated`.
    tokens
        .insert(refresh_record("realdb-old", "realdb-fx", now - 10_000))
        .await
        .expect("insert expired token");
    assert_eq!(
        tokens
            .rotate(
                "realdb-old",
                now + 10_000,
                refresh_record("realdb-old2", "realdb-fx", now + 10_000)
            )
            .await
            .unwrap(),
        RefreshRotation::Expired
    );

    // Sessions: create / load / touch round-trip.
    let sessions = EfSessionRepository::from_options(Arc::clone(options));
    let session = SessionRecord::new("realdb-s1", "realdb-user-1", now, now + 3600)
        .with_name("Ada")
        .with_email("ada@example.com")
        .with_tenant("tenant-1")
        .with_roles(["admin", "user"])
        .with_permissions(["read"]);
    sessions.create(session).await.expect("create session");
    let stored = sessions
        .get("realdb-s1")
        .await
        .expect("get session")
        .expect("session row exists");
    assert_eq!(stored.subject, "realdb-user-1");
    assert_eq!(stored.roles, vec!["admin".to_string(), "user".to_string()]);
    sessions.touch("realdb-s1", now + 10).await.expect("touch");
    assert_eq!(
        sessions
            .get("realdb-s1")
            .await
            .unwrap()
            .unwrap()
            .last_seen_unix_secs,
        now + 10
    );

    // Expired sessions are invisible and purgeable.
    sessions
        .create(SessionRecord::new(
            "realdb-old-s",
            "realdb-user-1",
            now,
            now.saturating_sub(1),
        ))
        .await
        .expect("create expired session");
    assert!(sessions.get("realdb-old-s").await.unwrap().is_none());
    assert_eq!(sessions.purge_expired().await.unwrap(), 1);

    // Drop the round-trip session before the subject-scoped deletion.
    sessions.delete("realdb-s1").await.expect("delete s1");

    // Subject-scoped session deletion.
    sessions
        .create(SessionRecord::new(
            "realdb-a",
            "realdb-user-1",
            now,
            now + 60,
        ))
        .await
        .expect("create session a");
    sessions
        .create(SessionRecord::new(
            "realdb-b",
            "realdb-user-2",
            now,
            now + 60,
        ))
        .await
        .expect("create session b");
    assert_eq!(
        sessions
            .delete_all_for_subject("realdb-user-1")
            .await
            .unwrap(),
        1
    );
    assert!(sessions.get("realdb-a").await.unwrap().is_none());
    assert!(sessions.get("realdb-b").await.unwrap().is_some());
}

#[cfg(feature = "postgres")]
#[tokio::test]
#[ignore = "requires a live PostgreSQL; set POSTGRESQL_CONN (or RUST_EF_PG_URL)"]
async fn postgres_auth_lifecycle() {
    let Some(raw) = resolve_conn("POSTGRESQL_CONN", "RUST_EF_PG_URL") else {
        return;
    };
    let options = Arc::new(pg_options(&raw));
    cleanup(&options).await;
    migrate_and_verify(&options, SqlDialect::Postgres).await;
    exercise_auth(&options).await;
    cleanup(&options).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
#[ignore = "requires a live MySQL; set MYSQL_CONN (or RUST_EF_MYSQL_URL)"]
async fn mysql_auth_lifecycle() {
    let Some(raw) = resolve_conn("MYSQL_CONN", "RUST_EF_MYSQL_URL") else {
        return;
    };
    let options = Arc::new(mysql_options(&raw));
    cleanup(&options).await;
    migrate_and_verify(&options, SqlDialect::Mysql).await;
    exercise_auth(&options).await;
    cleanup(&options).await;
}
