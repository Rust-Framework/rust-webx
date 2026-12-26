//! Migration check/apply CLI and library for the `rust-webx-*` rust-ef adapters.
//!
//! The crate wraps rust-ef 2.14's migration engine behind a single gated flow:
//!
//! * `check` evaluates the local migration directory against the target
//!   database **read-only** (it never creates the history table or any schema
//!   object) and reports pending migrations and drift;
//! * `apply` runs the same evaluation first, refuses to touch the database
//!   when drift is detected unless `allow_drift` is set, and only then applies
//!   the pending scripts through [`rust_ef::db_context::DbContext::migrate`].
//!
//! The library API ([`run`]) is callable from scripts and CI; the `webx-ef-migrate`
//! binary exposes the same flow on the command line. Connection strings are
//! never echoed into reports, logs, or error output.
//!
//! # Drift definitions
//!
//! rust-ef 2.14's history table records only `migration_id` and
//! `product_version` (no script checksum). This crate therefore detects two
//! drift classes:
//!
//! * `missing_in_dir`: an id recorded in the history table has no matching
//!   migration directory on disk;
//! * `changed_script`: an applied migration's current `up.sql`/`down.sql`
//!   hashes differ from the baseline persisted by the last `apply` run. When
//!   no baseline manifest exists (database provisioned outside this CLI),
//!   content drift is unverifiable and is not flagged.

#![forbid(unsafe_code)]

mod driver;
mod manifest;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Display, Formatter};
use std::path::PathBuf;
use std::str::FromStr;

use rust_ef::db_context::DbContext;
use rust_ef::migration::{Migration, MigrationStore};
use serde::{Deserialize, Serialize};

use crate::manifest::hash_script;

/// Which way the migration runner should act.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MigrateCommand {
    /// Read-only evaluation: report pending migrations and drift, write nothing.
    #[default]
    Check,
    /// Apply pending migrations after the gate evaluation passes.
    Apply,
}

/// Supported database dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialectKind {
    Sqlite,
    Postgres,
    Mysql,
}

impl DialectKind {
    /// Lowercase dialect identifier accepted by the CLI and serialized in reports.
    pub fn as_str(self) -> &'static str {
        match self {
            DialectKind::Sqlite => "sqlite",
            DialectKind::Postgres => "postgres",
            DialectKind::Mysql => "mysql",
        }
    }
}

impl FromStr for DialectKind {
    type Err = MigrateError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "sqlite" => Ok(DialectKind::Sqlite),
            "postgres" | "postgresql" | "pg" => Ok(DialectKind::Postgres),
            "mysql" | "mariadb" => Ok(DialectKind::Mysql),
            other => Err(MigrateError::UnknownDialect(other.to_string())),
        }
    }
}

impl Display for DialectKind {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl From<DialectKind> for rust_webx_ef_migrations::SqlDialect {
    fn from(dialect: DialectKind) -> Self {
        match dialect {
            DialectKind::Sqlite => Self::Sqlite,
            DialectKind::Postgres => Self::Postgres,
            DialectKind::Mysql => Self::Mysql,
        }
    }
}

/// Report/output format selected on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputFormat {
    /// Human-readable lines on stdout.
    #[default]
    Text,
    /// A single JSON object on stdout ([`MigrateReport`] or an error object).
    Json,
}

impl FromStr for OutputFormat {
    type Err = MigrateError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "text" => Ok(OutputFormat::Text),
            "json" => Ok(OutputFormat::Json),
            other => Err(MigrateError::Usage(format!("unknown format '{other}'"))),
        }
    }
}

/// One reported drift item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftItem {
    /// Migration id the drift applies to.
    pub id: String,
    /// Drift class (see [`DriftKind`]).
    pub kind: DriftKind,
    /// Human-readable explanation; never carries connection details.
    pub reason: String,
}

impl DriftItem {
    fn missing_in_dir(id: &str) -> Self {
        Self {
            id: id.to_string(),
            kind: DriftKind::MissingInDir,
            reason: "recorded in the migration history but absent from the local directory"
                .to_string(),
        }
    }

    fn changed_script(id: &str) -> Self {
        Self {
            id: id.to_string(),
            kind: DriftKind::ChangedScript,
            reason: "up.sql/down.sql checksum differs from the last apply baseline".to_string(),
        }
    }
}

/// Class of a detected drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriftKind {
    /// History records an id the local directory no longer contains.
    MissingInDir,
    /// An applied migration's script body no longer matches the stored baseline.
    ChangedScript,
}

impl DriftKind {
    /// Lowercase wire identifier.
    pub fn as_str(self) -> &'static str {
        match self {
            DriftKind::MissingInDir => "missing_in_dir",
            DriftKind::ChangedScript => "changed_script",
        }
    }
}

impl Display for DriftKind {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Outcome of a [`run`] evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrateStatus {
    /// No pending migrations and no drift.
    UpToDate,
    /// Check found pending migrations (check mode); nothing was applied.
    Pending,
    /// Apply succeeded and at least one migration was applied.
    Applied,
    /// Evaluation found drift.
    Drift,
    /// Apply failed during execution.
    Failed,
}

impl MigrateStatus {
    /// Lowercase wire identifier.
    pub fn as_str(self) -> &'static str {
        match self {
            MigrateStatus::UpToDate => "up_to_date",
            MigrateStatus::Pending => "pending",
            MigrateStatus::Applied => "applied",
            MigrateStatus::Drift => "drift",
            MigrateStatus::Failed => "failed",
        }
    }
}

impl Display for MigrateStatus {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Request consumed by [`run`].
#[derive(Debug, Clone)]
pub struct MigrateRequest {
    /// `check` (default) or `apply`.
    pub command: MigrateCommand,
    /// Target dialect.
    pub dialect: DialectKind,
    /// Migration directory containing `{id}/up.sql` + `down.sql` pairs.
    pub dir: PathBuf,
    /// Connection string or SQLite file path. Never echoed in output.
    pub database: String,
    /// Output format (library consumers may ignore this; it drives the CLI).
    pub format: OutputFormat,
    /// Allow `apply` to proceed despite reported drift.
    pub allow_drift: bool,
}

impl Default for MigrateRequest {
    fn default() -> Self {
        Self {
            command: MigrateCommand::Check,
            dialect: DialectKind::Sqlite,
            dir: PathBuf::new(),
            database: String::new(),
            format: OutputFormat::Text,
            allow_drift: false,
        }
    }
}

impl MigrateRequest {
    /// A check request for `dialect`/`dir`/`database` with default settings.
    pub fn new(dialect: DialectKind, dir: PathBuf, database: impl Into<String>) -> Self {
        Self {
            dialect,
            dir,
            database: database.into(),
            ..Self::default()
        }
    }

    /// Sets the command (check/apply).
    pub fn with_command(mut self, command: MigrateCommand) -> Self {
        self.command = command;
        self
    }

    /// Sets the output format.
    pub fn with_format(mut self, format: OutputFormat) -> Self {
        self.format = format;
        self
    }

    /// Sets whether apply may proceed despite drift.
    pub fn with_allow_drift(mut self, allow_drift: bool) -> Self {
        self.allow_drift = allow_drift;
        self
    }
}

/// Machine-readable evaluation result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrateReport {
    /// Outcome status.
    pub status: MigrateStatus,
    /// Dialect identifier ([`DialectKind::as_str`]).
    pub dialect: String,
    /// Migration ids pending against the target database.
    pub pending: Vec<String>,
    /// Ids applied by this run (empty for check mode and no-op apply).
    pub applied: Vec<String>,
    /// Detected drift items.
    pub drift: Vec<DriftItem>,
    /// Whether the state was evaluated before any action.
    pub checked: bool,
    /// Number of migrations applied by this run.
    pub applied_count: usize,
}

impl MigrateReport {
    fn new(
        status: MigrateStatus,
        req: &MigrateRequest,
        pending: Vec<String>,
        applied: Vec<String>,
        drift: Vec<DriftItem>,
    ) -> Self {
        Self {
            status,
            dialect: req.dialect.as_str().to_string(),
            pending,
            applied_count: applied.len(),
            applied,
            drift,
            checked: true,
        }
    }
}

/// Failure categories for a migration run.
///
/// Messages never embed the connection string or SQL payload; the underlying
/// provider error is mapped to a generic category at construction time.
#[derive(Debug, thiserror::Error)]
pub enum MigrateError {
    /// Command-line usage / option validation failure.
    #[error("invalid usage: {0}")]
    Usage(String),

    /// Dialect string could not be parsed.
    #[error("unknown dialect '{0}'")]
    UnknownDialect(String),

    /// Migration directory does not exist.
    #[error("migration directory does not exist: {0}")]
    DirMissing(PathBuf),

    /// Local configuration or manifest problem.
    #[error("configuration error: {0}")]
    Configuration(String),

    /// Local filesystem or migration-file problem.
    #[error("migration directory io error: {0}")]
    Io(String),

    /// Provider unreachable or rejected the connection.
    #[error("database connection failed: provider unreachable or rejected the connection")]
    Connect,

    /// A migration script failed during apply.
    #[error("migration execution failed during apply")]
    Execution,

    /// Apply was gated by drift; the database was not modified.
    #[error("apply blocked by drift")]
    DriftRejected(Vec<DriftItem>),
}

impl MigrateError {
    /// Process exit code associated with this error category.
    ///
    /// * `2` — usage, configuration, or connection failure;
    /// * `1` — gate rejection or execution failure.
    pub fn exit_code(&self) -> i32 {
        match self {
            MigrateError::Usage(_)
            | MigrateError::UnknownDialect(_)
            | MigrateError::DirMissing(_)
            | MigrateError::Configuration(_)
            | MigrateError::Io(_)
            | MigrateError::Connect => 2,
            MigrateError::Execution | MigrateError::DriftRejected(_) => 1,
        }
    }

    /// Stable machine-readable error category for the JSON error object.
    pub fn kind(&self) -> &'static str {
        match self {
            MigrateError::Usage(_) => "usage",
            MigrateError::UnknownDialect(_) => "unknown_dialect",
            MigrateError::DirMissing(_) => "dir_missing",
            MigrateError::Configuration(_) => "configuration",
            MigrateError::Io(_) => "io",
            MigrateError::Connect => "connect",
            MigrateError::Execution => "execution",
            MigrateError::DriftRejected(_) => "drift_rejected",
        }
    }
}

/// Evaluates (and optionally applies) migrations for `req`.
///
/// Check mode performs no write against the target database. Apply mode
/// evaluates first: drift without `allow_drift` returns
/// [`MigrateError::DriftRejected`] before any script runs.
pub async fn run(req: &MigrateRequest) -> Result<MigrateReport, MigrateError> {
    if !req.dir.is_dir() {
        return Err(MigrateError::DirMissing(req.dir.clone()));
    }

    let store = MigrationStore::new(&req.dir);
    let migrations = store
        .load_all()
        .map_err(|error| MigrateError::Io(error.to_string()))?;
    let local: BTreeMap<String, Migration> = migrations
        .into_iter()
        .map(|migration| (migration.id.clone(), migration))
        .collect();

    let options = driver::build_options(req.dialect, &req.database)?;
    let provider = options
        .create_provider()
        .map_err(|_| MigrateError::Connect)?;
    let applied_history = driver::read_applied_ids(provider.as_ref()).await?;
    let history: BTreeSet<String> = applied_history.into_iter().collect();

    let baseline = manifest::read_baseline(&req.dir)
        .map_err(|error| MigrateError::Configuration(error.to_string()))?;

    let pending: Vec<String> = local
        .keys()
        .filter(|id| !history.contains(*id))
        .cloned()
        .collect();

    let mut drift: Vec<DriftItem> = Vec::new();
    for id in &history {
        match local.get(id) {
            None => drift.push(DriftItem::missing_in_dir(id)),
            Some(migration) => {
                if let Some((up, down)) = baseline.get(id) {
                    if *up != hash_script(&migration.up_sql)
                        || *down != hash_script(&migration.down_sql)
                    {
                        drift.push(DriftItem::changed_script(id));
                    }
                }
            }
        }
    }
    drift.sort_by(|left, right| left.id.cmp(&right.id));

    match req.command {
        MigrateCommand::Check => {
            let status = if !drift.is_empty() {
                MigrateStatus::Drift
            } else if !pending.is_empty() {
                MigrateStatus::Pending
            } else {
                MigrateStatus::UpToDate
            };
            Ok(MigrateReport::new(status, req, pending, Vec::new(), drift))
        }
        MigrateCommand::Apply => {
            if !drift.is_empty() && !req.allow_drift {
                return Err(MigrateError::DriftRejected(drift));
            }

            let context = DbContext::from_options(&options).map_err(|_| MigrateError::Connect)?;
            let applied_count = context
                .migrate(&req.dir)
                .await
                .map_err(|_| MigrateError::Execution)?;

            let entries: BTreeMap<String, (String, String)> = local
                .iter()
                .map(|(id, migration)| {
                    (
                        id.clone(),
                        (
                            hash_script(&migration.up_sql),
                            hash_script(&migration.down_sql),
                        ),
                    )
                })
                .collect();
            manifest::write_baseline(&req.dir, &entries)
                .map_err(|error| MigrateError::Configuration(error.to_string()))?;

            let applied: Vec<String> = pending.iter().take(applied_count).cloned().collect();
            let status = if applied_count > 0 {
                MigrateStatus::Applied
            } else {
                MigrateStatus::UpToDate
            };
            Ok(MigrateReport::new(status, req, pending, applied, drift))
        }
    }
}
