//! Versioned SQL migrations for the quota counters and leases.
//!
//! The crate owns its tables and ships one `up.sql` / `down.sql` pair per
//! migration id; [`MIGRATIONS`] is collected by the application's migration
//! assembly through `rust-webx-ef-migrations`. The schema is identical across
//! SQLite / PostgreSQL / MySQL; the dialect variants only differ where the
//! providers disagree:
//!
//! * MySQL 8.0 has no `CREATE INDEX IF NOT EXISTS`, so its index DDL omits the
//!   clause (the migration runs once, guarded by the history check).
//! * Index columns stay `VARCHAR(n)` matching the entity `#[max_length(n)]`;
//!   MySQL rejects `TEXT`/`BLOB` columns in keys without a prefix length.

use rust_webx_ef_migrations::{SqlMigration, SqlScript};

/// Migration id prefix for this crate's tables (`0040_` reserves the quota
/// slice in the shared EF adapter family ordering).
pub const MIGRATION_ID: &str = "0040_ai_quota_init";

const UP_SQLITE: &str = r#"CREATE TABLE IF NOT EXISTS ai_quota_counters (
  key VARCHAR(256) NOT NULL,
  window_kind VARCHAR(16) NOT NULL,
  window_start BIGINT NOT NULL,
  requests BIGINT NOT NULL,
  tokens BIGINT NOT NULL,
  cost_micros BIGINT NOT NULL,
  concurrent BIGINT NOT NULL,
  PRIMARY KEY (key, window_kind, window_start)
);

CREATE TABLE IF NOT EXISTS ai_quota_leases (
  lease_id VARCHAR(36) NOT NULL PRIMARY KEY,
  key VARCHAR(256) NOT NULL,
  idempotency_key VARCHAR(256) NULL,
  reserved_tokens BIGINT NOT NULL,
  reserved_cost_micros BIGINT NOT NULL,
  concurrency_streams INTEGER NOT NULL,
  status VARCHAR(16) NOT NULL,
  expires_at BIGINT NOT NULL,
  created_at BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_ai_quota_leases_key ON ai_quota_leases (key, status);
CREATE INDEX IF NOT EXISTS idx_ai_quota_leases_idem ON ai_quota_leases (key, idempotency_key);

INSERT INTO __ef_migrations_history (migration_id, product_version) VALUES ('0040_ai_quota_init', 'rust-webx');
"#;

const UP_POSTGRES: &str = UP_SQLITE;

const UP_MYSQL: &str = r#"CREATE TABLE IF NOT EXISTS ai_quota_counters (
  `key` VARCHAR(256) NOT NULL,
  `window_kind` VARCHAR(16) NOT NULL,
  `window_start` BIGINT NOT NULL,
  `requests` BIGINT NOT NULL,
  `tokens` BIGINT NOT NULL,
  `cost_micros` BIGINT NOT NULL,
  `concurrent` BIGINT NOT NULL,
  PRIMARY KEY (`key`, `window_kind`, `window_start`)
);

CREATE TABLE IF NOT EXISTS ai_quota_leases (
  `lease_id` VARCHAR(36) NOT NULL PRIMARY KEY,
  `key` VARCHAR(256) NOT NULL,
  `idempotency_key` VARCHAR(256) NULL,
  `reserved_tokens` BIGINT NOT NULL,
  `reserved_cost_micros` BIGINT NOT NULL,
  `concurrency_streams` INTEGER NOT NULL,
  `status` VARCHAR(16) NOT NULL,
  `expires_at` BIGINT NOT NULL,
  `created_at` BIGINT NOT NULL
);

CREATE INDEX idx_ai_quota_leases_key ON ai_quota_leases (`key`, `status`);
CREATE INDEX idx_ai_quota_leases_idem ON ai_quota_leases (`key`, `idempotency_key`);

INSERT INTO __ef_migrations_history (migration_id, product_version) VALUES ('0040_ai_quota_init', 'rust-webx');
"#;

const DOWN: &str = r#"DROP TABLE IF EXISTS ai_quota_leases;
DROP TABLE IF EXISTS ai_quota_counters;
"#;

/// Quota counters and leases migration.
pub const MIGRATIONS: &[SqlMigration] = &[SqlMigration {
    id: MIGRATION_ID,
    description: "AI quota counters and leases",
    up: SqlScript::per_dialect(UP_SQLITE, UP_POSTGRES, UP_MYSQL),
    down: SqlScript::shared(DOWN),
}];
