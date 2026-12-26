//! Versioned SQL migration for the `webx_idempotency` table.
//!
//! The [`MIGRATIONS`] set carries one up/down script per dialect (SQLite,
//! PostgreSQL, MySQL). Columns mirror [`IdempotencyRecord`] one-to-one; the
//! `PRAGMA table_info` guard in `tests/migrations.rs` fails the build when a
//! migration column set drifts from the entity columns.
//!
//! Dialect notes:
//! - `body` (`Option<Vec<u8>>`) maps to `BYTEA` on PostgreSQL and to `BLOB` on
//!   SQLite / MySQL.
//! - SQLite and PostgreSQL accept `CREATE INDEX IF NOT EXISTS`; MySQL 8.0 does
//!   not, so its index DDL has no `IF NOT EXISTS` (the statement runs once,
//!   after the history check).
//! - Every up script records its own history row; `ctx.migrate` reads the
//!   history table to decide which migrations are pending.

use rust_webx_ef_migrations::{SqlMigration, SqlScript};

/// Migration id for the idempotency table initial schema.
pub const MIGRATION_ID: &str = "0010_idempotency_init";

const UP_SQLITE: &str = r#"CREATE TABLE IF NOT EXISTS webx_idempotency (
  key_hash VARCHAR(64) NOT NULL PRIMARY KEY,
  key TEXT NOT NULL,
  state VARCHAR(16) NOT NULL,
  status INTEGER NULL,
  content_type TEXT NULL,
  content_encoding TEXT NULL,
  attempt VARCHAR(64) NULL,
  headers TEXT NULL,
  body BLOB NULL,
  created_at BIGINT NOT NULL,
  expires_at BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_webx_idempotency_expires_at ON webx_idempotency (expires_at);

INSERT INTO __ef_migrations_history (migration_id, product_version) VALUES ('0010_idempotency_init', 'rust-webx');
"#;

const UP_POSTGRES: &str = r#"CREATE TABLE IF NOT EXISTS webx_idempotency (
  key_hash VARCHAR(64) NOT NULL PRIMARY KEY,
  key TEXT NOT NULL,
  state VARCHAR(16) NOT NULL,
  status INTEGER NULL,
  content_type TEXT NULL,
  content_encoding TEXT NULL,
  attempt VARCHAR(64) NULL,
  headers TEXT NULL,
  body BYTEA NULL,
  created_at BIGINT NOT NULL,
  expires_at BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_webx_idempotency_expires_at ON webx_idempotency (expires_at);

INSERT INTO __ef_migrations_history (migration_id, product_version) VALUES ('0010_idempotency_init', 'rust-webx');
"#;

const UP_MYSQL: &str = r#"CREATE TABLE IF NOT EXISTS webx_idempotency (
  key_hash VARCHAR(64) NOT NULL PRIMARY KEY,
  `key` TEXT NOT NULL,
  state VARCHAR(16) NOT NULL,
  status INTEGER NULL,
  content_type TEXT NULL,
  content_encoding TEXT NULL,
  attempt VARCHAR(64) NULL,
  headers TEXT NULL,
  body BLOB NULL,
  created_at BIGINT NOT NULL,
  expires_at BIGINT NOT NULL
);

CREATE INDEX idx_webx_idempotency_expires_at ON webx_idempotency (expires_at);

INSERT INTO __ef_migrations_history (migration_id, product_version) VALUES ('0010_idempotency_init', 'rust-webx');
"#;

const DOWN_SQL: &str = r#"DROP TABLE IF EXISTS webx_idempotency;
"#;

/// The idempotency-table migration, in application order.
pub const MIGRATIONS: &[SqlMigration] = &[SqlMigration {
    id: MIGRATION_ID,
    description: "Initial idempotency reservation and response table",
    up: SqlScript::per_dialect(UP_SQLITE, UP_POSTGRES, UP_MYSQL),
    down: SqlScript::shared(DOWN_SQL),
}];

/// Entity column names for the idempotency record, used by the migration guard test.
pub const COLUMNS: &[&str] = &[
    "key_hash",
    "key",
    "state",
    "status",
    "content_type",
    "content_encoding",
    "attempt",
    "headers",
    "body",
    "created_at",
    "expires_at",
];
