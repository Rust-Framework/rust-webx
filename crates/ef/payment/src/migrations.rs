//! Versioned SQL migration for the `payment_webhook_inbox` table.
//!
//! The [`MIGRATIONS`] set carries one script variant per [`SqlDialect`]:
//! SQLite and PostgreSQL keep `CREATE UNIQUE INDEX IF NOT EXISTS`, while MySQL
//! 8.0 has no `CREATE [UNIQUE] INDEX IF NOT EXISTS` and uses a plain
//! `CREATE UNIQUE INDEX`. Columns mirror
//! [`PaymentWebhookInbox`](crate::entity::PaymentWebhookInbox) one-to-one; the
//! `PRAGMA table_info` guard in `tests/migrations.rs` fails the build when a
//! migration column set drifts from the entity columns.

use rust_webx_ef_migrations::{SqlMigration, SqlScript};

/// Migration id for the payment webhook inbox initial schema.
pub const MIGRATION_ID: &str = "0030_pay_webhook_inbox_init";

const UP_SQLITE: &str = r#"CREATE TABLE IF NOT EXISTS payment_webhook_inbox (
  id VARCHAR(36) NOT NULL PRIMARY KEY,
  provider VARCHAR(64) NOT NULL,
  account VARCHAR(64) NULL,
  dedupe_key VARCHAR(255) NOT NULL,
  event_type VARCHAR(64) NOT NULL,
  order_id VARCHAR(255) NULL,
  payload TEXT NOT NULL,
  attempts INTEGER NOT NULL,
  next_attempt_at BIGINT NOT NULL,
  locked_until BIGINT NOT NULL,
  processed_at BIGINT NULL,
  dead_lettered_at BIGINT NULL,
  last_error TEXT NULL,
  created_at BIGINT NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS uq_payment_webhook_inbox_dedupe
  ON payment_webhook_inbox (provider, dedupe_key);

INSERT INTO __ef_migrations_history (migration_id, product_version) VALUES ('0030_pay_webhook_inbox_init', 'rust-webx');
"#;

/// PostgreSQL honors `CREATE UNIQUE INDEX IF NOT EXISTS`; the DDL matches
/// SQLite byte-for-byte.
const UP_POSTGRES: &str = UP_SQLITE;

/// MySQL 8.0 rejects `CREATE [UNIQUE] INDEX IF NOT EXISTS`; the unique index
/// is a plain `CREATE UNIQUE INDEX`. Key columns stay `VARCHAR(n)` aligned with
/// the entity `#[max_length(n)]`: `(provider(64), dedupe_key(255))` is
/// 64×4 + 255×4 = 1276 bytes under the utf8mb4 3072-byte per-key limit.
const UP_MYSQL: &str = r#"CREATE TABLE IF NOT EXISTS payment_webhook_inbox (
  id VARCHAR(36) NOT NULL PRIMARY KEY,
  provider VARCHAR(64) NOT NULL,
  account VARCHAR(64) NULL,
  dedupe_key VARCHAR(255) NOT NULL,
  event_type VARCHAR(64) NOT NULL,
  order_id VARCHAR(255) NULL,
  payload TEXT NOT NULL,
  attempts INTEGER NOT NULL,
  next_attempt_at BIGINT NOT NULL,
  locked_until BIGINT NOT NULL,
  processed_at BIGINT NULL,
  dead_lettered_at BIGINT NULL,
  last_error TEXT NULL,
  created_at BIGINT NOT NULL
);

CREATE UNIQUE INDEX uq_payment_webhook_inbox_dedupe
  ON payment_webhook_inbox (provider, dedupe_key);

INSERT INTO __ef_migrations_history (migration_id, product_version) VALUES ('0030_pay_webhook_inbox_init', 'rust-webx');
"#;

const DOWN_SQL: &str = r#"DROP TABLE IF EXISTS payment_webhook_inbox;
"#;

/// The payment-inbox migration, in application order.
pub const MIGRATIONS: &[SqlMigration] = &[SqlMigration {
    id: MIGRATION_ID,
    description: "Initial payment webhook inbox table",
    up: SqlScript::per_dialect(UP_SQLITE, UP_POSTGRES, UP_MYSQL),
    down: SqlScript::shared(DOWN_SQL),
}];

/// Entity column names for the payment webhook inbox, used by the migration guard test.
pub const COLUMNS: &[&str] = &[
    "id",
    "provider",
    "account",
    "dedupe_key",
    "event_type",
    "order_id",
    "payload",
    "attempts",
    "next_attempt_at",
    "locked_until",
    "processed_at",
    "dead_lettered_at",
    "last_error",
    "created_at",
];
