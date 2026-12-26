//! Binary subprocess tests for the `webx-ef-migrate` CLI.
//!
//! Each test spawns the compiled binary through `CARGO_BIN_EXE_*` and asserts
//! the exit code and stdout payload. The SQLite database and migration
//! directory live in a per-test temporary directory.

use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;
use tempfile::TempDir;

fn seed_migrations(dir: &Path) {
    fs::create_dir_all(dir).expect("dir");
    let first = dir.join("0001_init");
    fs::create_dir_all(&first).expect("migration dir");
    fs::write(
        first.join("up.sql"),
        "CREATE TABLE webx_migrate_cli_one (id INTEGER PRIMARY KEY);\n\
         INSERT INTO __ef_migrations_history (migration_id, product_version) \
         VALUES ('0001_init', 'rust-webx');",
    )
    .expect("up.sql");
    fs::write(first.join("down.sql"), "DROP TABLE webx_migrate_cli_one;").expect("down.sql");

    let second = dir.join("0002_second");
    fs::create_dir_all(&second).expect("migration dir");
    fs::write(
        second.join("up.sql"),
        "CREATE TABLE webx_migrate_cli_two (id INTEGER PRIMARY KEY);\n\
         INSERT INTO __ef_migrations_history (migration_id, product_version) \
         VALUES ('0002_second', 'rust-webx');",
    )
    .expect("up.sql");
    fs::write(second.join("down.sql"), "DROP TABLE webx_migrate_cli_two;").expect("down.sql");
}

fn run_cli<I: AsRef<OsStr>>(args: &[I]) -> (i32, String, String) {
    let exe = env!("CARGO_BIN_EXE_webx-ef-migrate");
    let output = Command::new(exe)
        .args(args)
        .output()
        .expect("spawn webx-ef-migrate");
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (code, stdout, stderr)
}

fn base_args(dir: &Path, database: &Path, command: &str) -> Vec<String> {
    vec![
        command.to_string(),
        "--dialect".to_string(),
        "sqlite".to_string(),
        "--database".to_string(),
        database.to_string_lossy().into_owned(),
        "--dir".to_string(),
        dir.to_string_lossy().into_owned(),
        "--format".to_string(),
        "json".to_string(),
    ]
}

#[test]
fn cli_check_fresh_database_reports_pending_exit_one() {
    let tmp = TempDir::new().expect("temp dir");
    let dir = tmp.path().join("migrations");
    seed_migrations(&dir);
    let database = tmp.path().join("cli-fresh.db");

    let args = base_args(&dir, &database, "check");
    let (code, stdout, stderr) = run_cli(&args);

    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    let report: Value = serde_json::from_str(&stdout).expect("stdout JSON");
    assert_eq!(report["status"], "pending");
    assert_eq!(report["pending"].as_array().unwrap().len(), 2);
    assert!(report["applied"].as_array().unwrap().is_empty());
    assert!(report["drift"].as_array().unwrap().is_empty());
    assert!(stderr.is_empty(), "stderr must stay empty for JSON reports");
}

#[test]
fn cli_apply_then_check_is_up_to_date() {
    let tmp = TempDir::new().expect("temp dir");
    let dir = tmp.path().join("migrations");
    seed_migrations(&dir);
    let database = tmp.path().join("cli-apply.db");

    let (apply_code, apply_stdout, apply_stderr) = run_cli(&base_args(&dir, &database, "apply"));
    assert_eq!(
        apply_code, 0,
        "stdout: {apply_stdout}\nstderr: {apply_stderr}"
    );
    let applied: Value = serde_json::from_str(&apply_stdout).expect("apply JSON");
    assert_eq!(applied["status"], "applied");
    assert_eq!(applied["applied_count"], 2);

    let (check_code, check_stdout, check_stderr) = run_cli(&base_args(&dir, &database, "check"));
    assert_eq!(
        check_code, 0,
        "stdout: {check_stdout}\nstderr: {check_stderr}"
    );
    let checked: Value = serde_json::from_str(&check_stdout).expect("check JSON");
    assert_eq!(checked["status"], "up_to_date");
    assert!(checked["pending"].as_array().unwrap().is_empty());
}

#[test]
fn cli_default_subcommand_is_check() {
    let tmp = TempDir::new().expect("temp dir");
    let dir = tmp.path().join("migrations");
    seed_migrations(&dir);
    let database = tmp.path().join("cli-default.db");

    let mut args = base_args(&dir, &database, "check");
    args.remove(0); // omit the explicit `check` subcommand
    let (code, stdout, _) = run_cli(&args);
    assert_eq!(code, 1, "stdout: {stdout}");
    let report: Value = serde_json::from_str(&stdout).expect("stdout JSON");
    assert_eq!(report["status"], "pending");
}

#[test]
fn cli_unknown_dialect_exits_two_with_error_json() {
    let tmp = TempDir::new().expect("temp dir");
    let dir = tmp.path().join("migrations");
    seed_migrations(&dir);
    let database = tmp.path().join("cli-bad.db");

    let args = [
        "check",
        "--dialect",
        "oracle",
        "--database",
        &database.to_string_lossy(),
        "--dir",
        &dir.to_string_lossy(),
        "--format",
        "json",
    ];
    let (code, stdout, _) = run_cli(&args);

    assert_eq!(code, 2);
    let error: Value = serde_json::from_str(&stdout).expect("error JSON");
    assert_eq!(error["status"], "error");
    assert_eq!(error["kind"], "unknown_dialect");
}

#[test]
fn cli_missing_required_option_exits_two() {
    let tmp = TempDir::new().expect("temp dir");
    let args = ["check", "--dialect", "sqlite", "--format", "json"];
    let (code, stdout, _) = run_cli(&args);
    assert_eq!(code, 2);
    let error: Value = serde_json::from_str(&stdout).expect("error JSON");
    assert_eq!(error["status"], "error");
    assert_eq!(error["kind"], "usage");
    let _ = tmp;
}

#[test]
fn cli_text_format_prints_human_report() {
    let tmp = TempDir::new().expect("temp dir");
    let dir = tmp.path().join("migrations");
    seed_migrations(&dir);
    let database = tmp.path().join("cli-text.db");

    let args = [
        "check",
        "--dialect",
        "sqlite",
        "--database",
        &database.to_string_lossy(),
        "--dir",
        &dir.to_string_lossy(),
    ];
    let (code, stdout, _) = run_cli(&args);
    assert_eq!(code, 1);
    assert!(stdout.contains("status: pending"));
    assert!(stdout.contains("0001_init"));
}
