//! Versioned SQL migrations for the consistency (`webx_outbox` / `webx_inbox`) tables.
//!
//! The [`MIGRATIONS`] set carries one up/down script per dialect (SQLite,
//! PostgreSQL, MySQL). Columns mirror [`OutboxMessage`] and [`InboxMessage`]
//! one-to-one; the `PRAGMA table_info` guard in `tests/migrations.rs` fails the
//! build when a migration column set drifts from the entity columns.
//!
//! Dialect notes:
//! - SQLite and PostgreSQL accept `CREATE INDEX IF NOT EXISTS`; MySQL 8.0 does
//!   not, so its index DDL has no `IF NOT EXISTS` (the statement runs once,
//!   after the history check).
//! - Every up script records its own history row; `ctx.migrate` reads the
//!   history table to decide which migrations are pending.

use rust_webx_ef_migrations::{SqlMigration, SqlScript};

/// Migration id for the consistency tables initial schema.
pub const MIGRATION_ID: &str = "0001_outbox_init";

const UP_SQLITE: &str = r#"CREATE TABLE IF NOT EXISTS webx_outbox (
  id VARCHAR(36) NOT NULL PRIMARY KEY,
  event_name VARCHAR(128) NOT NULL,
  payload TEXT NOT NULL,
  attempts INTEGER NOT NULL,
  next_attempt_at BIGINT NOT NULL,
  locked_until BIGINT NOT NULL,
  delivered_at BIGINT NULL,
  dead_lettered_at BIGINT NULL,
  last_error TEXT NULL,
  created_at BIGINT NOT NULL,
  partition_key TEXT NULL
);

CREATE INDEX IF NOT EXISTS idx_webx_outbox_event_name ON webx_outbox (event_name);
CREATE INDEX IF NOT EXISTS idx_webx_outbox_next_attempt_at ON webx_outbox (next_attempt_at);

CREATE TABLE IF NOT EXISTS webx_inbox (
  id VARCHAR(256) NOT NULL PRIMARY KEY,
  consumer VARCHAR(128) NOT NULL,
  event_id VARCHAR(128) NOT NULL,
  event_name VARCHAR(128) NOT NULL,
  payload TEXT NOT NULL,
  partition_key TEXT NULL,
  state VARCHAR(16) NOT NULL,
  locked_until BIGINT NOT NULL,
  attempts INTEGER NOT NULL,
  created_at BIGINT NOT NULL,
  committed_at BIGINT NULL,
  last_error TEXT NULL
);

CREATE INDEX IF NOT EXISTS idx_webx_inbox_consumer ON webx_inbox (consumer);
CREATE INDEX IF NOT EXISTS idx_webx_inbox_event_id ON webx_inbox (event_id);

INSERT INTO __ef_migrations_history (migration_id, product_version) VALUES ('0001_outbox_init', 'rust-webx');
"#;

const UP_POSTGRES: &str = UP_SQLITE;

const UP_MYSQL: &str = r#"CREATE TABLE IF NOT EXISTS webx_outbox (
  id VARCHAR(36) NOT NULL PRIMARY KEY,
  event_name VARCHAR(128) NOT NULL,
  payload TEXT NOT NULL,
  attempts INTEGER NOT NULL,
  next_attempt_at BIGINT NOT NULL,
  locked_until BIGINT NOT NULL,
  delivered_at BIGINT NULL,
  dead_lettered_at BIGINT NULL,
  last_error TEXT NULL,
  created_at BIGINT NOT NULL,
  partition_key TEXT NULL
);

CREATE INDEX idx_webx_outbox_event_name ON webx_outbox (event_name);
CREATE INDEX idx_webx_outbox_next_attempt_at ON webx_outbox (next_attempt_at);

CREATE TABLE IF NOT EXISTS webx_inbox (
  id VARCHAR(256) NOT NULL PRIMARY KEY,
  consumer VARCHAR(128) NOT NULL,
  event_id VARCHAR(128) NOT NULL,
  event_name VARCHAR(128) NOT NULL,
  payload TEXT NOT NULL,
  partition_key TEXT NULL,
  state VARCHAR(16) NOT NULL,
  locked_until BIGINT NOT NULL,
  attempts INTEGER NOT NULL,
  created_at BIGINT NOT NULL,
  committed_at BIGINT NULL,
  last_error TEXT NULL
);

CREATE INDEX idx_webx_inbox_consumer ON webx_inbox (consumer);
CREATE INDEX idx_webx_inbox_event_id ON webx_inbox (event_id);

INSERT INTO __ef_migrations_history (migration_id, product_version) VALUES ('0001_outbox_init', 'rust-webx');
"#;

const DOWN_SQL: &str = r#"DROP TABLE IF EXISTS webx_inbox;
DROP TABLE IF EXISTS webx_outbox;
"#;

/// The consistency-table migrations, in application order.
///
/// Combine with other adapter migrations in a single [`MigrationSet`]
/// (`rust_webx_ef_migrations::MigrationSet`) before `write_to` and
/// `ctx.migrate(dir)`.
pub const MIGRATIONS: &[SqlMigration] = &[SqlMigration {
    id: MIGRATION_ID,
    description: "Initial outbox and inbox consistency tables",
    up: SqlScript::per_dialect(UP_SQLITE, UP_POSTGRES, UP_MYSQL),
    down: SqlScript::shared(DOWN_SQL),
}];

/// Entity column names for [`OutboxMessage`], used by the migration guard test.
pub const OUTBOX_COLUMNS: &[&str] = &[
    "id",
    "event_name",
    "payload",
    "attempts",
    "next_attempt_at",
    "locked_until",
    "delivered_at",
    "dead_lettered_at",
    "last_error",
    "created_at",
    "partition_key",
];

/// Entity column names for [`InboxMessage`], used by the migration guard test.
pub const INBOX_COLUMNS: &[&str] = &[
    "id",
    "consumer",
    "event_id",
    "event_name",
    "payload",
    "partition_key",
    "state",
    "locked_until",
    "attempts",
    "created_at",
    "committed_at",
    "last_error",
];
