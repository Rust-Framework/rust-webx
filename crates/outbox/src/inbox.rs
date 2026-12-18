//! Inbox port: at-least-once delivery turned into effect-once consumption.
//!
//! A broker consumer receives a message, claims it through [`IInboxStore`] in
//! the same transaction as its business write, runs the handler, and commits
//! the inbox row. A duplicate delivery — one already committed, or one owned by
//! another in-flight attempt — reports [`InboxClaim::Duplicate`] and the consumer
//! skips it. A crash before commit leaves the row leased; once the lease
//! expires the message is re-delivered, so consumption stays at-least-once and
//! handlers remain responsible for idempotency.
//!
//! The port is deliberately independent of any transport: a Redis stream
//! consumer, a durable database inbox or an in-memory test double implements the
//! same contract. The reusable suite lives in [`crate::testing`]
//! (`run_inbox_contract`).

use std::sync::Arc;

use async_trait::async_trait;
use webx_core::error::Result;
use webx_core::mediator::EventDispatcher;

use crate::envelope::EventEnvelope;
use crate::time::unix_now_secs;

/// Outcome of claiming an inbox message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboxClaim {
    /// This caller owns the message: run the handler, then [`IInboxStore::commit`].
    Started,
    /// Already processed, or owned by another in-flight attempt: skip without
    /// running the handler again.
    Duplicate,
}

/// Inbox storage operations used by a consumer to de-duplicate delivered
/// messages.
///
/// Implementations must keep the `(consumer, event_id)` pair unique: two
/// concurrent claims for the same pair cannot both return [`InboxClaim::Started`].
#[async_trait]
pub trait IInboxStore: Send + Sync {
    /// Claim `event_id` for `consumer`, leasing it for `lease_secs` from `now`
    /// (Unix seconds).
    ///
    /// * an unclaimed (or expired-lease) message → [`InboxClaim::Started`];
    /// * a message committed earlier, or still owned by a live lease →
    ///   [`InboxClaim::Duplicate`].
    async fn claim(
        &self,
        consumer: &str,
        event_id: &str,
        lease_secs: i64,
        now: i64,
    ) -> Result<InboxClaim>;

    /// Mark a claimed message committed after the handler succeeded.
    ///
    /// A late commit for an already-committed row is a no-op; committing a row
    /// that no longer exists is a no-op.
    async fn commit(&self, consumer: &str, event_id: &str) -> Result<()>;

    /// Release a claimed lease so a later delivery may retry (handler failed,
    /// or the worker crashed before commit). A committed row stays committed.
    async fn release(&self, consumer: &str, event_id: &str) -> Result<()>;

    /// Delete committed messages older than `before` (Unix seconds); pending
    /// and in-flight rows survive.
    async fn purge(&self, before: i64) -> Result<u64>;
}

/// Row lifecycle kept by the in-memory inbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InboxState {
    /// Not claimed, or released after a failed attempt.
    Pending,
    /// Claimed and owned by a live lease.
    InProgress,
    /// Handler succeeded; the message is committed and de-duplicated.
    Committed,
}

struct InboxRow {
    state: InboxState,
    locked_until: i64,
    attempts: i32,
    committed_at: Option<i64>,
}

impl InboxRow {
    fn is_committed(&self) -> bool {
        self.state == InboxState::Committed
    }
}

/// A `Mutex`-backed [`IInboxStore`] for development, tests and single-process
/// prototypes.
///
/// Rows live in memory only: a restart loses pending state, so a multi-instance
/// service uses a durable adapter behind the same port.
pub struct InMemoryInbox {
    rows: std::sync::Mutex<std::collections::BTreeMap<(String, String), InboxRow>>,
}

impl Default for InMemoryInbox {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryInbox {
    /// Build an empty in-memory inbox.
    pub fn new() -> Self {
        Self {
            rows: std::sync::Mutex::new(std::collections::BTreeMap::new()),
        }
    }

    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::BTreeMap<(String, String), InboxRow>> {
        self.rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[async_trait]
impl IInboxStore for InMemoryInbox {
    async fn claim(
        &self,
        consumer: &str,
        event_id: &str,
        lease_secs: i64,
        now: i64,
    ) -> Result<InboxClaim> {
        let lease_until = now.saturating_add(lease_secs.max(1));
        let mut rows = self.lock();
        let key = (consumer.to_string(), event_id.to_string());

        match rows.get_mut(&key) {
            Some(row) if row.is_committed() => Ok(InboxClaim::Duplicate),
            Some(row) if row.state == InboxState::InProgress && row.locked_until > now => {
                Ok(InboxClaim::Duplicate)
            }
            Some(row) => {
                row.state = InboxState::InProgress;
                row.locked_until = lease_until;
                row.attempts = row.attempts.saturating_add(1);
                Ok(InboxClaim::Started)
            }
            None => {
                rows.insert(
                    key,
                    InboxRow {
                        state: InboxState::InProgress,
                        locked_until: lease_until,
                        attempts: 1,
                        committed_at: None,
                    },
                );
                Ok(InboxClaim::Started)
            }
        }
    }

    async fn commit(&self, consumer: &str, event_id: &str) -> Result<()> {
        let now = unix_now_secs();
        let mut rows = self.lock();
        let key = (consumer.to_string(), event_id.to_string());
        if let Some(row) = rows.get_mut(&key) {
            if !row.is_committed() {
                row.state = InboxState::Committed;
                row.committed_at = Some(now);
                row.locked_until = 0;
            }
        }
        Ok(())
    }

    async fn release(&self, consumer: &str, event_id: &str) -> Result<()> {
        let mut rows = self.lock();
        let key = (consumer.to_string(), event_id.to_string());
        if let Some(row) = rows.get_mut(&key) {
            if row.state == InboxState::InProgress {
                row.state = InboxState::Pending;
                row.locked_until = 0;
            }
        }
        Ok(())
    }

    async fn purge(&self, before: i64) -> Result<u64> {
        let mut rows = self.lock();
        let previous = rows.len();
        rows.retain(|_, row| {
            !(row.is_committed() && row.committed_at.is_some_and(|at| at < before))
        });
        Ok(u64::try_from(previous.saturating_sub(rows.len())).unwrap_or(u64::MAX))
    }
}

/// Consumer-side wiring: claim an inbox message, run the registered handler,
/// and commit or release the lease.
///
/// This is the seam a broker consumer calls after receiving a delivery: the
/// processor keeps de-duplication and lease handling on the [`IInboxStore`]
/// port, while the handler itself stays an `#[handler] IEventHandler<T>`
/// registered with the mediator. A duplicate delivery returns `Ok(())`
/// without running the handler again; a failed handler releases the lease so
/// the redelivery after the lease expiry can retry.
pub struct InboxProcessor {
    store: Arc<dyn IInboxStore>,
    dispatcher: EventDispatcher,
}

impl InboxProcessor {
    /// Build the processor over the inbox store and a mediator dispatcher.
    pub fn new(store: Arc<dyn IInboxStore>, dispatcher: EventDispatcher) -> Self {
        Self { store, dispatcher }
    }

    /// Process one delivered envelope for `consumer`.
    ///
    /// Returns `Ok(())` for a successful commit or a skipped duplicate; the
    /// handler error is propagated after releasing the lease.
    pub async fn process(
        &self,
        consumer: &str,
        envelope: &EventEnvelope,
        lease_secs: i64,
    ) -> Result<()> {
        let claim = self
            .store
            .claim(consumer, &envelope.event_id, lease_secs, unix_now_secs())
            .await?;
        if claim == InboxClaim::Duplicate {
            return Ok(());
        }

        match self.dispatcher.dispatch(&envelope.to_message()).await {
            Ok(()) => self.store.commit(consumer, &envelope.event_id).await,
            Err(error) => {
                let _ = self.store.release(consumer, &envelope.event_id).await;
                Err(error)
            }
        }
    }
}
