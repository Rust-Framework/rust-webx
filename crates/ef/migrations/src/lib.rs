//! Migration collection and on-disk writer for the rust-webx EF adapter family.
//!
//! This crate only assembles [`SqlMigration`] records and writes them to a
//! versioned migration directory (`{root}/{id}/up.sql`, `{root}/{id}/down.sql`)
//! in the layout [`rust_ef::migration::MigrationStore`] reads. It never parses,
//! executes or validates SQL; applying and reverting migrations stay with the
//! rust-ef migration engine.
//!
//! # Dialects
//!
//! SQLite, PostgreSQL and MySQL share most DDL but not all of it: MySQL has no
//! `CREATE INDEX IF NOT EXISTS`, rejects `TEXT`/`BLOB` columns in keys without
//! a prefix length, and PostgreSQL has no `BLOB` type (`BYTEA`). Every script
//! therefore carries one variant per [`SqlDialect`], and
//! [`MigrationSet::write_to`] materializes the variant for the dialect the
//! caller is about to migrate. [`SqlScript::shared`] is only for SQL that is
//! genuinely identical across all three dialects.
//!
//! # Layout
//!
//! ```text
//! Migrations/
//!   0001_outbox_init/
//!     up.sql
//!     down.sql
//! ```
//!
//! Migration ids carry a numeric prefix so [`MigrationSet::ids`] (and the on-disk
//! directory listing) apply migrations in creation order across crates.

use std::collections::BTreeMap;
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// SQL dialect a migration script is materialized for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SqlDialect {
    /// SQLite.
    Sqlite,
    /// PostgreSQL.
    Postgres,
    /// MySQL / MariaDB.
    Mysql,
}

impl SqlDialect {
    /// Lowercase dialect identifier.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Postgres => "postgres",
            Self::Mysql => "mysql",
        }
    }
}

impl Display for SqlDialect {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for SqlDialect {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "sqlite" => Ok(Self::Sqlite),
            "postgres" | "postgresql" | "pg" => Ok(Self::Postgres),
            "mysql" | "mariadb" => Ok(Self::Mysql),
            other => Err(format!("unknown SQL dialect '{other}'")),
        }
    }
}

/// One script variant per [`SqlDialect`].
///
/// Use [`SqlScript::shared`] when the SQL is identical on every dialect and
/// [`SqlScript::per_dialect`] otherwise; mixed cases simply repeat the shared
/// text for the dialects that agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SqlScript {
    /// Script for SQLite.
    pub sqlite: &'static str,
    /// Script for PostgreSQL.
    pub postgres: &'static str,
    /// Script for MySQL / MariaDB.
    pub mysql: &'static str,
}

impl SqlScript {
    /// One script text used verbatim for every dialect.
    pub const fn shared(sql: &'static str) -> Self {
        Self {
            sqlite: sql,
            postgres: sql,
            mysql: sql,
        }
    }

    /// Explicit script text per dialect.
    pub const fn per_dialect(
        sqlite: &'static str,
        postgres: &'static str,
        mysql: &'static str,
    ) -> Self {
        Self {
            sqlite,
            postgres,
            mysql,
        }
    }

    /// The script text for `dialect`.
    pub const fn for_dialect(self, dialect: SqlDialect) -> &'static str {
        match dialect {
            SqlDialect::Sqlite => self.sqlite,
            SqlDialect::Postgres => self.postgres,
            SqlDialect::Mysql => self.mysql,
        }
    }
}

/// One versioned migration: an identifier, a description, and the up/down SQL
/// scripts for each supported dialect.
///
/// The selected script is written to disk verbatim (no header comments) so the
/// files round-trip byte-for-byte against a rust-ef `MigrationStore`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SqlMigration {
    /// Stable migration id; a safe, ordered directory name.
    pub id: &'static str,
    /// Human-readable description (not written to the SQL scripts).
    pub description: &'static str,
    /// Forward DDL applied by the rust-ef migration engine.
    pub up: SqlScript,
    /// Revert DDL; must be non-empty for every dialect (the rollback contract).
    pub down: SqlScript,
}

/// Failure assembling or persisting a [`MigrationSet`].
#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    /// Two migrations in the set share the same id (cross-crate collision).
    #[error("duplicate migration id '{0}'")]
    DuplicateId(String),

    /// The id is empty, carries an illegal character, or a `down` script is
    /// empty for at least one dialect.
    #[error("invalid migration: {0}")]
    InvalidId(String),

    /// A migration file already exists on disk with different content. The
    /// existing file is never overwritten (fail-closed).
    #[error("migration '{id}' conflicts with existing file {path}")]
    Conflict {
        /// Migration id that collided.
        id: String,
        /// Existing file whose content differs.
        path: PathBuf,
    },

    /// Filesystem failure while reading or writing a migration file.
    #[error("migration io error at {path}: {source}")]
    Io {
        /// File involved in the failure.
        path: PathBuf,
        /// Underlying OS error.
        source: std::io::Error,
    },
}

impl MigrationError {
    fn io(path: &Path, source: std::io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

/// Ordered collection of [`SqlMigration`] records keyed by id.
///
/// Insertion validates the id and the non-empty `down` script of every dialect;
/// [`MigrationSet::push`] rejects duplicates fail-closed so a cross-crate id
/// collision cannot silently shadow an earlier migration.
#[derive(Debug, Clone, Default)]
pub struct MigrationSet {
    migrations: BTreeMap<&'static str, SqlMigration>,
}

impl MigrationSet {
    /// An empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a batch of migrations to the set.
    ///
    /// Returns [`MigrationError::DuplicateId`] when an id collides with one
    /// already present or repeated inside the batch; [`MigrationError::InvalidId`]
    /// when an id fails the `[A-Za-z0-9_-]+` check or a `down` script is empty
    /// for any dialect.
    pub fn push(&mut self, migrations: &[SqlMigration]) -> Result<(), MigrationError> {
        for migration in migrations {
            validate_id(migration.id)?;
            for dialect in [SqlDialect::Sqlite, SqlDialect::Postgres, SqlDialect::Mysql] {
                if migration.down.for_dialect(dialect).trim().is_empty() {
                    return Err(MigrationError::InvalidId(format!(
                        "migration '{id}': down script must not be empty for {dialect}",
                        id = migration.id
                    )));
                }
            }
            if self.migrations.contains_key(migration.id) {
                return Err(MigrationError::DuplicateId(migration.id.to_string()));
            }
            self.migrations.insert(migration.id, *migration);
        }
        Ok(())
    }

    /// Builder style: add a batch and return the set.
    pub fn with(mut self, migrations: &[SqlMigration]) -> Result<Self, MigrationError> {
        self.push(migrations)?;
        Ok(self)
    }

    /// Migration ids in ascending order (equals rust-ef `MigrationStore` apply
    /// order).
    pub fn ids(&self) -> Vec<&'static str> {
        self.migrations.keys().copied().collect()
    }

    /// Number of migrations in the set.
    pub fn len(&self) -> usize {
        self.migrations.len()
    }

    /// Whether the set has no migrations.
    pub fn is_empty(&self) -> bool {
        self.migrations.is_empty()
    }

    /// Look up a migration by id.
    pub fn get(&self, id: &str) -> Option<&SqlMigration> {
        self.migrations.get(id)
    }

    /// Write every migration under `root` as `{root}/{id}/up.sql` and
    /// `{root}/{id}/down.sql`, using the script variant for `dialect`.
    ///
    /// - Existing files with identical content are skipped; a different
    ///   content returns [`MigrationError::Conflict`] and leaves the existing
    ///   file untouched.
    /// - Missing files are created; the directory is created when absent.
    ///
    /// Returns the number of files newly written.
    pub fn write_to(&self, root: &Path, dialect: SqlDialect) -> Result<usize, MigrationError> {
        let mut written = 0usize;
        for migration in self.migrations.values() {
            let dir = root.join(migration.id);
            fs::create_dir_all(&dir).map_err(|error| MigrationError::io(&dir, error))?;

            let up_path = dir.join("up.sql");
            let down_path = dir.join("down.sql");
            written += write_file(migration.id, &up_path, migration.up.for_dialect(dialect))?;
            written += write_file(
                migration.id,
                &down_path,
                migration.down.for_dialect(dialect),
            )?;
        }
        Ok(written)
    }
}

/// Validate the id against the safe directory-name subset: ASCII letters,
/// digits, `-` and `_`, non-empty, with no path separator, `.` or `..`.
fn validate_id(id: &str) -> Result<(), MigrationError> {
    if id.is_empty() {
        return Err(MigrationError::InvalidId(
            "migration id must not be empty".into(),
        ));
    }
    let legal = id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    if !legal {
        return Err(MigrationError::InvalidId(format!(
            "migration id '{id}' must match [A-Za-z0-9_-]+"
        )));
    }
    Ok(())
}

/// Write one script file, skipping when an identical file already exists.
/// Returns `1` when the file was written, `0` when it was skipped.
fn write_file(migration_id: &str, path: &Path, content: &str) -> Result<usize, MigrationError> {
    match fs::read_to_string(path) {
        Ok(existing) => {
            if existing == content {
                Ok(0)
            } else {
                Err(MigrationError::Conflict {
                    id: migration_id.to_string(),
                    path: path.to_path_buf(),
                })
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::write(path, content).map_err(|error| MigrationError::io(path, error))?;
            Ok(1)
        }
        Err(error) => Err(MigrationError::io(path, error)),
    }
}
