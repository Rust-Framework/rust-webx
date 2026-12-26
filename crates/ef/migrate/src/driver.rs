//! Provider construction and the read-only migration-history probe.
//!
//! `check` mode must never write to the target database: it must not create
//! the history table, the checksum companion table, or any application table.
//! rust-ef's `MigrationEngine::get_applied_migrations` creates the history
//! table on first access, so this module opens a raw connection and issues a
//! plain `SELECT`; a "table does not exist" result is classified as an empty
//! applied set rather than propagated as a connection failure.

use rust_ef::db_context::{DbContextOptions, DbContextOptionsBuilder};
use rust_ef::error::EFError;
use rust_ef::migration::MIGRATION_HISTORY_TABLE;
use rust_ef::provider::{DbValue, IDatabaseProvider};

use crate::{DialectKind, MigrateError};

/// Builds the provider options for `dialect`/`database`.
///
/// The provider itself is created lazily by the caller (`create_provider` or
/// `DbContext::from_options`). An optional provider compiled out returns a
/// usage error naming the missing feature.
pub fn build_options(
    dialect: DialectKind,
    database: &str,
) -> Result<DbContextOptions, MigrateError> {
    let mut builder = DbContextOptionsBuilder::new();
    match dialect {
        DialectKind::Sqlite => {
            use rust_ef_sqlite::DbContextOptionsBuilderExt as _;
            builder.use_sqlite(database);
        }
        DialectKind::Postgres => {
            #[cfg(feature = "postgres")]
            {
                use rust_ef_postgres::DbContextOptionsBuilderExt as _;

                // libpq-compatible `sslrootcert`: when the connection string
                // names a PEM root certificate, validate the server chain
                // against it (the platform trust store does not know private
                // CAs such as Supabase's). Without it, the provider default
                // (TLS required, OS trust store) applies.
                let sslmode =
                    query_param(database, "sslmode").map(|v| v.trim().to_ascii_lowercase());
                let plaintext = matches!(sslmode.as_deref(), Some("disable") | Some("allow"));
                let root_cert = if plaintext {
                    None
                } else {
                    query_param(database, "sslrootcert")
                };
                match root_cert {
                    Some(path) => {
                        let pem = std::fs::read(&path).map_err(|_| {
                            MigrateError::Configuration(
                                "sslrootcert must name a readable PEM certificate file".to_string(),
                            )
                        })?;
                        let certificate =
                            native_tls::Certificate::from_pem(&pem).map_err(|_| {
                                MigrateError::Configuration(
                                    "sslrootcert is not a valid PEM certificate".to_string(),
                                )
                            })?;
                        let mut connector = native_tls::TlsConnector::builder();
                        connector.add_root_certificate(certificate);
                        // libpq semantics: `verify-ca` validates the chain
                        // without the hostname; `verify-full` (and the default)
                        // validates both.
                        if sslmode.as_deref() == Some("verify-ca") {
                            connector.danger_accept_invalid_hostnames(true);
                        }
                        let connector = connector.build().map_err(|_| {
                            MigrateError::Configuration(
                                "failed to build the PostgreSQL TLS connector".to_string(),
                            )
                        })?;
                        let cleaned = strip_query_params(database, &["sslmode", "sslrootcert"]);
                        builder.use_postgres_with(&cleaned, move |options| {
                            options.tls(rust_ef_postgres::PgTlsMode::Require(connector.clone()));
                        });
                    }
                    None => {
                        builder.use_postgres(database);
                    }
                }
            }
            #[cfg(not(feature = "postgres"))]
            {
                return Err(MigrateError::Usage(
                    "postgres provider requires the `postgres` feature to be compiled in"
                        .to_string(),
                ));
            }
        }
        DialectKind::Mysql => {
            #[cfg(feature = "mysql")]
            {
                use rust_ef_mysql::DbContextOptionsBuilderExt as _;
                builder.use_mysql(database);
            }
            #[cfg(not(feature = "mysql"))]
            {
                return Err(MigrateError::Usage(
                    "mysql provider requires the `mysql` feature to be compiled in".to_string(),
                ));
            }
        }
    }
    Ok(builder.build())
}

/// Reads the migration ids recorded in `__ef_migrations_history` without
/// creating the table when it is absent.
///
/// Returns an empty vec when the history table does not exist yet (a fresh
/// database). Every other failure is mapped to [`MigrateError::Connect`].
pub async fn read_applied_ids(
    provider: &dyn IDatabaseProvider,
) -> Result<Vec<String>, MigrateError> {
    let mut connection = provider
        .get_connection()
        .await
        .map_err(|_| MigrateError::Connect)?;
    let sql = format!("SELECT migration_id FROM {MIGRATION_HISTORY_TABLE}");
    match connection.query(&sql, &[]).await {
        Ok(rows) => Ok(rows
            .into_iter()
            .filter_map(|row| match row.first() {
                Some(DbValue::String(id)) => Some(id.clone()),
                _ => None,
            })
            .collect()),
        Err(error) if is_missing_table(&error) => Ok(Vec::new()),
        Err(_) => Err(MigrateError::Connect),
    }
}

/// Reads a query parameter from a PostgreSQL URL (case-insensitive key,
/// percent-decoded value).
#[cfg(feature = "postgres")]
fn query_param(connection_string: &str, key: &str) -> Option<String> {
    let (_, query) = connection_string.split_once('?')?;
    for pair in query.split('&') {
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        if name.eq_ignore_ascii_case(key) {
            return Some(percent_decode(value));
        }
    }
    None
}

/// Removes the named query parameters from a URL, preserving the rest.
#[cfg(feature = "postgres")]
fn strip_query_params(connection_string: &str, keys: &[&str]) -> String {
    let Some((base, query)) = connection_string.split_once('?') else {
        return connection_string.to_string();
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

/// Minimal percent-decoding for URL query values (invalid escapes are kept).
#[cfg(feature = "postgres")]
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = (bytes[index + 1] as char).to_digit(16);
            let low = (bytes[index + 2] as char).to_digit(16);
            if let (Some(high), Some(low)) = (high, low) {
                decoded.push((high * 16 + low) as u8);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Whether the driver error reports that the queried table does not exist.
///
/// The check covers PostgreSQL (`42P01`), MySQL (`42S02` / vendor `1146`),
/// SQLite (`code 1` / `no such table`) and the free-text messages each driver
/// surfaces, because the providers do not normalise this case into one
/// variant.
fn is_missing_table(error: &EFError) -> bool {
    match error {
        EFError::Database(info, _) => {
            let state = info.sqlstate.as_deref().unwrap_or_default();
            if matches!(state, "42P01" | "42S02") {
                return true;
            }
            if matches!(info.code.as_deref(), Some("1146") | Some("1")) {
                return true;
            }
            let message = info.message.to_ascii_lowercase();
            message.contains("no such table")
                || message.contains("does not exist")
                || message.contains("doesn't exist")
        }
        EFError::Query(message, _)
        | EFError::Migration(message, _)
        | EFError::Provider(message, _)
        | EFError::Other(message, _) => {
            let message = message.to_ascii_lowercase();
            message.contains("no such table")
                || message.contains("does not exist")
                || message.contains("doesn't exist")
        }
        _ => false,
    }
}
