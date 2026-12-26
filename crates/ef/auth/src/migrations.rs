//! Versioned SQL migrations for the durable refresh-token and browser-session
//! tables.
//!
//! The [`MIGRATIONS`] set carries one script variant per [`SqlDialect`]:
//! SQLite and PostgreSQL keep `CREATE [UNIQUE] INDEX IF NOT EXISTS`, while
//! MySQL 8.0 has no `CREATE INDEX IF NOT EXISTS` and uses a plain
//! `CREATE [UNIQUE] INDEX`. Columns mirror
//! [`RefreshTokenEntity`](crate::RefreshTokenEntity) and
//! [`SessionEntity`](crate::SessionEntity) one-to-one; the `PRAGMA table_info`
//! guard in `tests/migrations.rs` fails the build when a migration column set
//! drifts from the entity columns.

use rust_webx_ef_migrations::{SqlMigration, SqlScript};

/// Migration id for the auth tables initial schema.
pub const MIGRATION_ID: &str = "0020_auth_init";

const UP_SQLITE: &str = r#"CREATE TABLE IF NOT EXISTS auth_refresh_tokens (
  token_id VARCHAR(64) NOT NULL PRIMARY KEY,
  secret_hash VARCHAR(128) NOT NULL,
  family_id VARCHAR(64) NOT NULL,
  generation BIGINT NOT NULL,
  subject VARCHAR(128) NOT NULL,
  tenant_id VARCHAR(128) NULL,
  client_id VARCHAR(64) NULL,
  issued_at_unix_secs BIGINT NOT NULL,
  expires_at_unix_secs BIGINT NOT NULL,
  used_at_unix_secs BIGINT NULL,
  status VARCHAR(16) NOT NULL,
  family_created_at_unix_secs BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_auth_refresh_tokens_family_id ON auth_refresh_tokens (family_id);
CREATE INDEX IF NOT EXISTS idx_auth_refresh_tokens_subject ON auth_refresh_tokens (subject);
CREATE INDEX IF NOT EXISTS idx_auth_refresh_tokens_expires_at ON auth_refresh_tokens (expires_at_unix_secs);

CREATE TABLE IF NOT EXISTS auth_sessions (
  id VARCHAR(64) NOT NULL PRIMARY KEY,
  subject VARCHAR(128) NOT NULL,
  name VARCHAR(256) NULL,
  email VARCHAR(256) NULL,
  tenant_id VARCHAR(128) NULL,
  roles_json TEXT NOT NULL,
  permissions_json TEXT NOT NULL,
  issued_at_unix_secs BIGINT NOT NULL,
  expires_at_unix_secs BIGINT NOT NULL,
  last_seen_unix_secs BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_auth_sessions_subject ON auth_sessions (subject);
CREATE INDEX IF NOT EXISTS idx_auth_sessions_expires_at ON auth_sessions (expires_at_unix_secs);

INSERT INTO __ef_migrations_history (migration_id, product_version) VALUES ('0020_auth_init', 'rust-webx');
"#;

/// PostgreSQL honors `CREATE INDEX IF NOT EXISTS`; the table and index DDL
/// matches SQLite byte-for-byte.
const UP_POSTGRES: &str = UP_SQLITE;

/// MySQL 8.0 rejects `CREATE INDEX IF NOT EXISTS`; indexes are plain
/// `CREATE INDEX`. Key columns stay `VARCHAR(n)` aligned with the entity
/// `#[max_length(n)]` (utf8mb4, 3072 bytes per index key).
const UP_MYSQL: &str = r#"CREATE TABLE IF NOT EXISTS auth_refresh_tokens (
  token_id VARCHAR(64) NOT NULL PRIMARY KEY,
  secret_hash VARCHAR(128) NOT NULL,
  family_id VARCHAR(64) NOT NULL,
  generation BIGINT NOT NULL,
  subject VARCHAR(128) NOT NULL,
  tenant_id VARCHAR(128) NULL,
  client_id VARCHAR(64) NULL,
  issued_at_unix_secs BIGINT NOT NULL,
  expires_at_unix_secs BIGINT NOT NULL,
  used_at_unix_secs BIGINT NULL,
  status VARCHAR(16) NOT NULL,
  family_created_at_unix_secs BIGINT NOT NULL
);

CREATE INDEX idx_auth_refresh_tokens_family_id ON auth_refresh_tokens (family_id);
CREATE INDEX idx_auth_refresh_tokens_subject ON auth_refresh_tokens (subject);
CREATE INDEX idx_auth_refresh_tokens_expires_at ON auth_refresh_tokens (expires_at_unix_secs);

CREATE TABLE IF NOT EXISTS auth_sessions (
  id VARCHAR(64) NOT NULL PRIMARY KEY,
  subject VARCHAR(128) NOT NULL,
  name VARCHAR(256) NULL,
  email VARCHAR(256) NULL,
  tenant_id VARCHAR(128) NULL,
  roles_json TEXT NOT NULL,
  permissions_json TEXT NOT NULL,
  issued_at_unix_secs BIGINT NOT NULL,
  expires_at_unix_secs BIGINT NOT NULL,
  last_seen_unix_secs BIGINT NOT NULL
);

CREATE INDEX idx_auth_sessions_subject ON auth_sessions (subject);
CREATE INDEX idx_auth_sessions_expires_at ON auth_sessions (expires_at_unix_secs);

INSERT INTO __ef_migrations_history (migration_id, product_version) VALUES ('0020_auth_init', 'rust-webx');
"#;

const DOWN_SQL: &str = r#"DROP TABLE IF EXISTS auth_sessions;
DROP TABLE IF EXISTS auth_refresh_tokens;
"#;

/// The auth-table migrations, in application order.
pub const MIGRATIONS: &[SqlMigration] = &[SqlMigration {
    id: MIGRATION_ID,
    description: "Initial refresh-token and browser-session tables",
    up: SqlScript::per_dialect(UP_SQLITE, UP_POSTGRES, UP_MYSQL),
    down: SqlScript::shared(DOWN_SQL),
}];

/// Entity column names for [`crate::RefreshTokenEntity`].
pub const REFRESH_TOKEN_COLUMNS: &[&str] = &[
    "token_id",
    "secret_hash",
    "family_id",
    "generation",
    "subject",
    "tenant_id",
    "client_id",
    "issued_at_unix_secs",
    "expires_at_unix_secs",
    "used_at_unix_secs",
    "status",
    "family_created_at_unix_secs",
];

/// Entity column names for [`crate::SessionEntity`].
pub const SESSION_COLUMNS: &[&str] = &[
    "id",
    "subject",
    "name",
    "email",
    "tenant_id",
    "roles_json",
    "permissions_json",
    "issued_at_unix_secs",
    "expires_at_unix_secs",
    "last_seen_unix_secs",
];
