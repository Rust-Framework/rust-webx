//! [`MigrationSet`] assembly, validation and on-disk round-trip tests.

use std::fs;

use rust_webx_ef_migrations::{MigrationError, MigrationSet, SqlDialect, SqlMigration, SqlScript};

fn migration(id: &'static str, up: &'static str, down: &'static str) -> SqlMigration {
    SqlMigration {
        id,
        description: "test migration",
        up: SqlScript::shared(up),
        down: SqlScript::shared(down),
    }
}

fn dialect_migration(id: &'static str) -> SqlMigration {
    SqlMigration {
        id,
        description: "dialect migration",
        up: SqlScript::per_dialect(
            "CREATE TABLE t (body BLOB);",
            "CREATE TABLE t (body BYTEA);",
            "CREATE TABLE t (body BLOB); CREATE INDEX idx_t ON t (body(16));",
        ),
        down: SqlScript::shared("DROP TABLE IF EXISTS t;"),
    }
}

fn sample() -> Vec<SqlMigration> {
    vec![
        migration(
            "0002_beta",
            "CREATE TABLE beta (id INTEGER);",
            "DROP TABLE IF EXISTS beta;",
        ),
        migration(
            "0001_alpha",
            "CREATE TABLE alpha (id INTEGER);",
            "DROP TABLE IF EXISTS alpha;",
        ),
    ]
}

#[test]
fn ids_are_returned_in_ascending_order() {
    let set = MigrationSet::new().with(&sample()).expect("build");
    assert_eq!(set.ids(), vec!["0001_alpha", "0002_beta"]);
    assert_eq!(set.len(), 2);
    assert!(!set.is_empty());
    assert!(set.get("0001_alpha").is_some());
    assert!(set.get("missing").is_none());
}

#[test]
fn two_sets_merge_into_one_ordered_set() {
    let first = [migration(
        "0001_alpha",
        "CREATE TABLE alpha (id INTEGER);",
        "DROP TABLE IF EXISTS alpha;",
    )];
    let second = [migration(
        "0002_beta",
        "CREATE TABLE beta (id INTEGER);",
        "DROP TABLE IF EXISTS beta;",
    )];

    let merged = MigrationSet::new()
        .with(&first)
        .expect("merge first")
        .with(&second)
        .expect("merge second");

    assert_eq!(merged.ids(), vec!["0001_alpha", "0002_beta"]);
}

#[test]
fn a_repeated_id_is_a_duplicate_error() {
    let mut set = MigrationSet::new()
        .with(&[migration(
            "0001_alpha",
            "CREATE TABLE alpha (id INTEGER);",
            "DROP TABLE IF EXISTS alpha;",
        )])
        .expect("seed");

    let result = set.push(&[migration(
        "0001_alpha",
        "CREATE TABLE alpha (id INTEGER);",
        "DROP TABLE IF EXISTS alpha;",
    )]);

    assert!(matches!(result, Err(MigrationError::DuplicateId(id)) if id == "0001_alpha"));
}

#[test]
fn an_id_repeated_inside_one_batch_is_a_duplicate_error() {
    let result = MigrationSet::new().push(&[
        migration(
            "0001_alpha",
            "CREATE TABLE alpha (id INTEGER);",
            "DROP TABLE IF EXISTS alpha;",
        ),
        migration(
            "0001_alpha",
            "CREATE TABLE alpha (id INTEGER);",
            "DROP TABLE IF EXISTS alpha;",
        ),
    ]);

    assert!(matches!(result, Err(MigrationError::DuplicateId(_))));
}

#[test]
fn illegal_ids_are_rejected() {
    for bad in [
        "",
        "0001/alpha",
        "0001\\alpha",
        "0001.alpha",
        "0001..alpha",
        "0001 alpha",
    ] {
        let result = MigrationSet::new().push(&[migration(
            bad,
            "CREATE TABLE t (id INTEGER);",
            "DROP TABLE IF EXISTS t;",
        )]);
        assert!(
            matches!(result, Err(MigrationError::InvalidId(_))),
            "id '{bad}' must be rejected"
        );
    }
}

#[test]
fn an_empty_down_sql_is_rejected() {
    let result = MigrationSet::new().push(&[migration(
        "0001_alpha",
        "CREATE TABLE alpha (id INTEGER);",
        "  ",
    )]);
    assert!(matches!(result, Err(MigrationError::InvalidId(_))));
}

#[test]
fn an_empty_down_sql_for_one_dialect_is_rejected() {
    let partial = SqlMigration {
        id: "0001_alpha",
        description: "partial down",
        up: SqlScript::shared("CREATE TABLE alpha (id INTEGER);"),
        down: SqlScript::per_dialect(
            "DROP TABLE IF EXISTS alpha;",
            "",
            "DROP TABLE IF EXISTS alpha;",
        ),
    };
    let result = MigrationSet::new().push(&[partial]);
    assert!(matches!(result, Err(MigrationError::InvalidId(_))));
}

#[test]
fn dialect_scripts_select_the_variant_for_the_requested_dialect() {
    let dir = tempfile::tempdir().expect("temp dir");
    let set = MigrationSet::new()
        .with(&[dialect_migration("0001_dialect")])
        .expect("build");

    for (dialect, expected) in [
        (SqlDialect::Sqlite, "CREATE TABLE t (body BLOB);"),
        (SqlDialect::Postgres, "CREATE TABLE t (body BYTEA);"),
        (
            SqlDialect::Mysql,
            "CREATE TABLE t (body BLOB); CREATE INDEX idx_t ON t (body(16));",
        ),
    ] {
        let target = dir.path().join(dialect.as_str());
        assert_eq!(set.write_to(&target, dialect).expect("write"), 2);
        let up = fs::read_to_string(target.join("0001_dialect").join("up.sql")).expect("up.sql");
        assert_eq!(up, expected, "dialect {dialect}");
        let down =
            fs::read_to_string(target.join("0001_dialect").join("down.sql")).expect("down.sql");
        assert_eq!(down, "DROP TABLE IF EXISTS t;");
    }
}

#[test]
fn dialect_names_round_trip() {
    for dialect in [SqlDialect::Sqlite, SqlDialect::Postgres, SqlDialect::Mysql] {
        assert_eq!(
            dialect.as_str().parse::<SqlDialect>().expect("parse"),
            dialect
        );
    }
    assert!("postgresql".parse::<SqlDialect>().is_ok());
    assert!("oracle".parse::<SqlDialect>().is_err());
}

#[test]
fn write_to_round_trips_ids_order_and_script_content() {
    let dir = tempfile::tempdir().expect("temp dir");
    let set = MigrationSet::new().with(&sample()).expect("build");

    let written = set.write_to(dir.path(), SqlDialect::Sqlite).expect("write");
    assert_eq!(written, 4, "two migrations, two scripts each");

    // The on-disk layout matches the rust-ef MigrationStore contract.
    let mut on_disk: Vec<String> = fs::read_dir(dir.path())
        .expect("read dir")
        .filter_map(|entry| {
            entry
                .ok()
                .and_then(|entry| entry.file_name().into_string().ok())
        })
        .collect();
    on_disk.sort();
    assert_eq!(on_disk, vec!["0001_alpha", "0002_beta"]);

    for migration in &sample() {
        let dir = dir.path().join(migration.id);
        let up = fs::read_to_string(dir.join("up.sql")).expect("up.sql");
        let down = fs::read_to_string(dir.join("down.sql")).expect("down.sql");
        assert_eq!(up, migration.up.for_dialect(SqlDialect::Sqlite));
        assert_eq!(down, migration.down.for_dialect(SqlDialect::Sqlite));
    }
}

#[test]
fn a_second_write_is_skipped_and_writes_nothing_new() {
    let dir = tempfile::tempdir().expect("temp dir");
    let set = MigrationSet::new().with(&sample()).expect("build");

    assert_eq!(
        set.write_to(dir.path(), SqlDialect::Sqlite)
            .expect("first write"),
        4
    );
    assert_eq!(
        set.write_to(dir.path(), SqlDialect::Sqlite)
            .expect("second write"),
        0,
        "identical files are skipped"
    );
}

#[test]
fn a_conflicting_rewrite_keeps_the_existing_file() {
    let dir = tempfile::tempdir().expect("temp dir");
    let set = MigrationSet::new().with(&sample()).expect("write");
    set.write_to(dir.path(), SqlDialect::Sqlite).expect("seed");

    let conflict = MigrationSet::new().with(&[migration(
        "0001_alpha",
        "CREATE TABLE alpha (other_column INTEGER);",
        "DROP TABLE IF EXISTS alpha;",
    )]);

    let error = conflict
        .expect("set")
        .write_to(dir.path(), SqlDialect::Sqlite)
        .expect_err("conflict");
    match error {
        MigrationError::Conflict { id, path } => {
            assert_eq!(id, "0001_alpha");
            assert_eq!(path, dir.path().join("0001_alpha").join("up.sql"));
        }
        other => panic!("expected Conflict, got {other:?}"),
    }

    // The original up.sql is preserved.
    let up = fs::read_to_string(dir.path().join("0001_alpha").join("up.sql")).expect("up.sql");
    assert_eq!(up, "CREATE TABLE alpha (id INTEGER);");
}
