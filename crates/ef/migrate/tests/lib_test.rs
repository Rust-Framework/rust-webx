//! Library-level behavior tests against a temporary SQLite database.
//!
//! The suite covers the full check/apply lifecycle: fresh-database pending
//! evaluation (read-only), apply, idempotent re-apply, script-modification
//! drift, gate rejection, `--allow-drift` override, and missing-directory drift.

use std::fs;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use rust_ef::db_context::DbContextOptionsBuilder;
use rust_ef::provider::{DbValue, IDatabaseProvider};
use rust_ef_sqlite::DbContextOptionsBuilderExt as _;
use rust_webx_ef_migrate::{
    DialectKind, DriftKind, MigrateCommand, MigrateError, MigrateReport, MigrateRequest,
    MigrateStatus, OutputFormat,
};
use tempfile::TempDir;

fn write_migration(dir: &Path, id: &str, up: &str, down: &str) {
    let migration_dir = dir.join(id);
    fs::create_dir_all(&migration_dir).expect("migration dir");
    fs::write(migration_dir.join("up.sql"), up).expect("up.sql");
    fs::write(migration_dir.join("down.sql"), down).expect("down.sql");
}

fn seed_two_migrations(dir: &Path) {
    write_migration(
        dir,
        "0001_init",
        "CREATE TABLE webx_migrate_probe_one (id INTEGER PRIMARY KEY);\n\
         INSERT INTO __ef_migrations_history (migration_id, product_version) \
         VALUES ('0001_init', 'rust-webx');",
        "DROP TABLE webx_migrate_probe_one;",
    );
    write_migration(
        dir,
        "0002_second",
        "CREATE TABLE webx_migrate_probe_two (id INTEGER PRIMARY KEY);\n\
         INSERT INTO __ef_migrations_history (migration_id, product_version) \
         VALUES ('0002_second', 'rust-webx');",
        "DROP TABLE webx_migrate_probe_two;",
    );
}

fn check_request(dir: &Path, database: &Path) -> MigrateRequest {
    MigrateRequest::new(
        DialectKind::Sqlite,
        dir.to_path_buf(),
        database.to_string_lossy().to_string(),
    )
    .with_command(MigrateCommand::Check)
    .with_format(OutputFormat::Json)
}

fn apply_request(dir: &Path, database: &Path) -> MigrateRequest {
    MigrateRequest::new(
        DialectKind::Sqlite,
        dir.to_path_buf(),
        database.to_string_lossy().to_string(),
    )
    .with_command(MigrateCommand::Apply)
}

fn sqlite_provider(database: &Path) -> Arc<dyn IDatabaseProvider> {
    let mut builder = DbContextOptionsBuilder::new();
    builder.use_sqlite(&database.to_string_lossy());
    builder.build().create_provider().expect("provider")
}

async fn sqlite_tables(provider: &dyn IDatabaseProvider) -> Vec<String> {
    let mut connection = provider.get_connection().await.expect("connection");
    let rows = connection
        .query(
            "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name",
            &[],
        )
        .await
        .expect("sqlite_master query");
    rows.into_iter()
        .filter_map(|row| match row.first() {
            Some(DbValue::String(name)) => Some(name.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn check_fresh_database_is_pending_and_read_only() {
    let tmp = TempDir::new().expect("temp dir");
    let dir = tmp.path().join("migrations");
    fs::create_dir_all(&dir).expect("dir");
    seed_two_migrations(&dir);
    let database = tmp.path().join("fresh.db");

    let report = rust_webx_ef_migrate::run(&check_request(&dir, &database))
        .await
        .expect("check");

    assert_eq!(report.status, MigrateStatus::Pending);
    assert_eq!(report.pending, vec!["0001_init", "0002_second"]);
    assert!(report.applied.is_empty());
    assert!(report.drift.is_empty());
    assert_eq!(report.applied_count, 0);

    // The check must not create the history table or any application table.
    let tables = sqlite_tables(sqlite_provider(&database).as_ref()).await;
    assert!(
        tables.is_empty(),
        "tables after read-only check: {tables:?}"
    );
}

#[tokio::test]
async fn apply_then_check_is_up_to_date() {
    let tmp = TempDir::new().expect("temp dir");
    let dir = tmp.path().join("migrations");
    fs::create_dir_all(&dir).expect("dir");
    seed_two_migrations(&dir);
    let database = tmp.path().join("applied.db");

    let applied = rust_webx_ef_migrate::run(&apply_request(&dir, &database))
        .await
        .expect("apply");
    assert_eq!(applied.status, MigrateStatus::Applied);
    assert_eq!(applied.applied_count, 2);
    assert_eq!(applied.applied, vec!["0001_init", "0002_second"]);

    let tables = sqlite_tables(sqlite_provider(&database).as_ref()).await;
    assert!(tables.iter().any(|t| t == "__ef_migrations_history"));
    assert!(tables.iter().any(|t| t == "webx_migrate_probe_one"));
    assert!(tables.iter().any(|t| t == "webx_migrate_probe_two"));

    let checked = rust_webx_ef_migrate::run(&check_request(&dir, &database))
        .await
        .expect("check");
    assert_eq!(checked.status, MigrateStatus::UpToDate);
    assert!(checked.pending.is_empty());
    assert!(checked.drift.is_empty());
}

#[tokio::test]
async fn repeat_apply_is_idempotent() {
    let tmp = TempDir::new().expect("temp dir");
    let dir = tmp.path().join("migrations");
    fs::create_dir_all(&dir).expect("dir");
    seed_two_migrations(&dir);
    let database = tmp.path().join("idempotent.db");

    rust_webx_ef_migrate::run(&apply_request(&dir, &database))
        .await
        .expect("first apply");

    let second = rust_webx_ef_migrate::run(&apply_request(&dir, &database))
        .await
        .expect("second apply");
    assert_eq!(second.status, MigrateStatus::UpToDate);
    assert_eq!(second.applied_count, 0);
    assert!(second.applied.is_empty());
}

#[tokio::test]
async fn check_detects_modified_applied_script() {
    let tmp = TempDir::new().expect("temp dir");
    let dir = tmp.path().join("migrations");
    fs::create_dir_all(&dir).expect("dir");
    seed_two_migrations(&dir);
    let database = tmp.path().join("drift.db");

    rust_webx_ef_migrate::run(&apply_request(&dir, &database))
        .await
        .expect("apply");

    fs::write(
        dir.join("0001_init").join("up.sql"),
        "CREATE TABLE webx_migrate_probe_one (id INTEGER PRIMARY KEY, note TEXT);",
    )
    .expect("rewrite up.sql");

    let report = rust_webx_ef_migrate::run(&check_request(&dir, &database))
        .await
        .expect("check");
    assert_eq!(report.status, MigrateStatus::Drift);
    assert_eq!(report.drift.len(), 1);
    assert_eq!(report.drift[0].kind, DriftKind::ChangedScript);
    assert_eq!(report.drift[0].id, "0001_init");
}

#[tokio::test]
async fn apply_is_rejected_on_drift_without_allow_flag() {
    let tmp = TempDir::new().expect("temp dir");
    let dir = tmp.path().join("migrations");
    fs::create_dir_all(&dir).expect("dir");
    seed_two_migrations(&dir);
    let database = tmp.path().join("rejected.db");

    rust_webx_ef_migrate::run(&apply_request(&dir, &database))
        .await
        .expect("apply");
    fs::write(
        dir.join("0001_init").join("up.sql"),
        "CREATE TABLE webx_migrate_probe_one (id INTEGER PRIMARY KEY, note TEXT);",
    )
    .expect("rewrite up.sql");

    let error = rust_webx_ef_migrate::run(&apply_request(&dir, &database))
        .await
        .expect_err("apply must be gated");
    assert!(matches!(error, MigrateError::DriftRejected(_)));
    assert_eq!(error.exit_code(), 1);

    // The gate ran before any script: both originally applied tables remain.
    let tables = sqlite_tables(sqlite_provider(&database).as_ref()).await;
    assert!(tables.iter().any(|t| t == "webx_migrate_probe_one"));
    assert!(tables.iter().any(|t| t == "webx_migrate_probe_two"));
}

#[tokio::test]
async fn apply_with_allow_drift_still_reports_drift() {
    let tmp = TempDir::new().expect("temp dir");
    let dir = tmp.path().join("migrations");
    fs::create_dir_all(&dir).expect("dir");
    seed_two_migrations(&dir);
    let database = tmp.path().join("allow-drift.db");

    rust_webx_ef_migrate::run(&apply_request(&dir, &database))
        .await
        .expect("apply");
    fs::write(
        dir.join("0001_init").join("up.sql"),
        "CREATE TABLE webx_migrate_probe_one (id INTEGER PRIMARY KEY, note TEXT);",
    )
    .expect("rewrite up.sql");

    let mut request = apply_request(&dir, &database);
    request.allow_drift = true;
    let report = rust_webx_ef_migrate::run(&request)
        .await
        .expect("apply with allow-drift");

    assert_eq!(report.status, MigrateStatus::UpToDate);
    assert!(report
        .drift
        .iter()
        .any(|item| item.id == "0001_init" && item.kind == DriftKind::ChangedScript));
    assert_eq!(report.applied_count, 0);
}

#[tokio::test]
async fn check_detects_history_id_missing_from_directory() {
    let tmp = TempDir::new().expect("temp dir");
    let dir = tmp.path().join("migrations");
    fs::create_dir_all(&dir).expect("dir");
    seed_two_migrations(&dir);
    let database = tmp.path().join("missing.db");

    rust_webx_ef_migrate::run(&apply_request(&dir, &database))
        .await
        .expect("apply");
    fs::remove_dir_all(dir.join("0001_init")).expect("remove migration dir");

    let report = rust_webx_ef_migrate::run(&check_request(&dir, &database))
        .await
        .expect("check");
    assert_eq!(report.status, MigrateStatus::Drift);
    assert_eq!(report.drift.len(), 1);
    assert_eq!(report.drift[0].kind, DriftKind::MissingInDir);
    assert_eq!(report.drift[0].id, "0001_init");
}

#[test]
fn report_serializes_with_expected_fields() {
    let report = MigrateReport {
        status: MigrateStatus::Pending,
        dialect: "sqlite".to_string(),
        pending: vec!["0001_init".to_string()],
        applied: Vec::new(),
        drift: Vec::new(),
        checked: true,
        applied_count: 0,
    };
    let value = serde_json::to_value(&report).expect("json");
    assert_eq!(value["status"], "pending");
    assert_eq!(value["dialect"], "sqlite");
    assert_eq!(value["pending"][0], "0001_init");
    assert_eq!(value["applied_count"], 0);
    assert_eq!(value["checked"], true);

    let back: MigrateReport = serde_json::from_value(value).expect("roundtrip");
    assert_eq!(back.status, MigrateStatus::Pending);
}

#[test]
fn dialect_parsing_rejects_unknown_values() {
    assert!(DialectKind::from_str("sqlite").is_ok());
    assert!(DialectKind::from_str("postgres").is_ok());
    assert!(DialectKind::from_str("mysql").is_ok());
    assert!(DialectKind::from_str("oracle").is_err());
}

#[test]
fn missing_directory_is_a_config_error() {
    let tmp = TempDir::new().expect("temp dir");
    let dir = tmp.path().join("does-not-exist");
    let request = MigrateRequest::new(
        DialectKind::Sqlite,
        dir,
        tmp.path().join("x.db").to_string_lossy().to_string(),
    );
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let error = runtime
        .block_on(rust_webx_ef_migrate::run(&request))
        .expect_err("missing dir");
    assert_eq!(error.exit_code(), 2);
}
