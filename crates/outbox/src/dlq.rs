//! Dead-letter queue (DLQ) port and the protected replay surface.
//!
//! A row that failed past the backoff budget, or an event with no handler, ends
//! up dead-lettered instead of blocking its partition. The [`IDeadLetterStore`]
//! port lets operators inspect those rows and replay them back into the pending
//! stream.
//!
//! # Replay is protected, never a public call
//!
//! Re-delivery is a state-changing operation: a poison message replayed without
//! controls can loop or re-run side effects. Every replay goes through
//! [`DeadLetterReplayService`], which first resolves an [`IReplayAuthorizer`]
//! gate. The framework ships no HTTP route and no unauthenticated replay entry;
//! the host or CLI binds the authorizer to the service's authenticated admin
//! surface and denies actors without the required operation. A store
//! implementation must not expose a replay method that bypasses the gate.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use webx_core::error::{Error, Result};

use crate::time::unix_now_secs;

/// One dead-lettered row available for inspection and protected replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadLetterEntry {
    /// Row primary key.
    pub id: String,
    /// Stable event name.
    pub event_name: String,
    /// JSON payload recorded by the producer.
    pub payload: String,
    /// Failed delivery attempts before the dead letter.
    pub attempts: i32,
    /// Last delivery error (truncated; never secrets or full payloads).
    pub last_error: Option<String>,
    /// Unix-seconds time the row was dead-lettered.
    pub dead_lettered_at: i64,
    /// Partition key the row belonged to, if declared.
    pub partition_key: Option<String>,
}

/// Persisted dead-letter rows: inspection plus protected replay.
///
/// The store itself does not authenticate callers; the authorization gate sits
/// in front of it (see [`IReplayAuthorizer`] and [`DeadLetterReplayService`]).
#[async_trait]
pub trait IDeadLetterStore: Send + Sync {
    /// List up to `limit` dead-lettered rows, most recently dead-lettered first.
    async fn list(&self, limit: usize) -> Result<Vec<DeadLetterEntry>>;

    /// Replay one dead-lettered row back into the pending stream.
    ///
    /// Called only after the authorizer gate accepted the actor; the row's
    /// lease and next-attempt time are reset so the dispatcher re-delivers it.
    async fn replay(&self, id: &str, actor: &str) -> Result<()>;
}

/// Authorization gate checked before a dead-letter replay is accepted.
///
/// The host/CLI binds this to the service's authenticated admin surface: the
/// implementation resolves the actor's claims or roles and returns
/// [`Error::forbidden`] when the actor lacks the replay operation.
#[async_trait]
pub trait IReplayAuthorizer: Send + Sync {
    /// Check `actor` may replay the dead-lettered row `id`.
    async fn authorize_replay(&self, actor: &str, id: &str) -> Result<()>;
}

/// Safe default authorizer that denies every replay.
///
/// Production hosts register a real [`IReplayAuthorizer`] behind an admin
/// route or CLI command; this default keeps an unconfigured service from
/// accepting an unguarded replay.
pub struct DenyAllReplayAuthorizer;

#[async_trait]
impl IReplayAuthorizer for DenyAllReplayAuthorizer {
    async fn authorize_replay(&self, actor: &str, _id: &str) -> Result<()> {
        Err(Error::forbidden(format!(
            "dead-letter replay is not authorized for actor `{actor}`"
        )))
    }
}

/// Protected replay service: the only path that moves a dead-lettered row back
/// to pending.
///
/// Every call resolves the authorizer before touching the store, so a store
/// method cannot be reached without the gate.
pub struct DeadLetterReplayService {
    store: Arc<dyn IDeadLetterStore>,
    authorizer: Arc<dyn IReplayAuthorizer>,
}

impl DeadLetterReplayService {
    /// Build the service over a store and its authorization gate.
    pub fn new(store: Arc<dyn IDeadLetterStore>, authorizer: Arc<dyn IReplayAuthorizer>) -> Self {
        Self { store, authorizer }
    }

    /// Inspect dead-lettered rows (read-only; no authorization gate beyond the
    /// admin surface the service itself is bound to).
    pub async fn list(&self, limit: usize) -> Result<Vec<DeadLetterEntry>> {
        self.store.list(limit).await
    }

    /// Authorize `actor` for row `id`, then replay the row back to pending.
    ///
    /// Returns [`Error::forbidden`] when the authorizer denies the actor; the
    /// row is untouched in that case.
    pub async fn replay(&self, id: &str, actor: &str) -> Result<()> {
        self.authorizer.authorize_replay(actor, id).await?;
        self.store.replay(id, actor).await
    }
}

/// In-memory [`IDeadLetterStore`] for development, tests and single-process
/// prototypes.
pub struct InMemoryDeadLetter {
    rows: Mutex<BTreeMap<String, DeadLetterEntry>>,
}

impl Default for InMemoryDeadLetter {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryDeadLetter {
    /// Build an empty in-memory DLQ.
    pub fn new() -> Self {
        Self {
            rows: Mutex::new(BTreeMap::new()),
        }
    }

    /// Record a dead-lettered row (test/seed helper).
    pub fn record(&self, entry: DeadLetterEntry) {
        self.rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(entry.id.clone(), entry);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, DeadLetterEntry>> {
        self.rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[async_trait]
impl IDeadLetterStore for InMemoryDeadLetter {
    async fn list(&self, limit: usize) -> Result<Vec<DeadLetterEntry>> {
        let mut rows: Vec<DeadLetterEntry> = self.lock().values().cloned().collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.dead_lettered_at));
        rows.truncate(limit);
        Ok(rows)
    }

    async fn replay(&self, id: &str, _actor: &str) -> Result<()> {
        let mut rows = self.lock();
        if let Some(row) = rows.get_mut(id) {
            // Reset the lease and backoff state; the dispatcher re-delivers the
            // original payload and event name on the next due tick.
            row.attempts = 0;
            row.last_error = None;
            row.dead_lettered_at = unix_now_secs();
        }
        Ok(())
    }
}
