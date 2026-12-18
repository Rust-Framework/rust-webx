//! rust-ef implementation of the inbox: consumer-side claim + worker storage.
//!
//! The [`IInboxStore`] implementation opens a fresh DI scope per operation so a
//! request never shares a `DbContext` across an `.await` point. The
//! [`InboxDbContextExt`] extension attaches the inbox row to the caller's own
//! unit of work: for an incoming message the claim row, the business write and
//! the commit all ride the same transaction, so a rollback leaves no inbox
//! marker behind.

use std::sync::Arc;

use async_trait::async_trait;
use rust_dix::ScopeFactory;
use rust_ef::db_context::DbContext;
use rust_ef::error::{EFError, EFResult};
use rust_ef::prelude::*;
use webx_core::error::{Error, Result};
use webx_outbox::{IInboxStore, InboxClaim};

use crate::entity::{
    inbox_key, InboxMessage, INBOX_STATE_COMMITTED, INBOX_STATE_IN_PROGRESS, INBOX_STATE_PENDING,
};

/// Inbox helpers for the application's `DbContext` (consume side).
///
/// The claim/commit/release operations attach or update the row on the current
/// unit of work; the caller persists it with `ctx.save_changes().await`,
/// normally inside `ctx.use_transaction(...)` together with the business
/// changes. A failed transaction therefore leaves no inbox marker behind.
#[async_trait]
pub trait InboxDbContextExt {
    /// Claim `event_id` for `consumer`, leasing it for `lease_secs` within the
    /// caller's transaction.
    ///
    /// Returns [`InboxClaim::Started`] when this call owns the message, and
    /// [`InboxClaim::Duplicate`] when it was already committed or another
    /// delivery still owns a live lease.
    async fn claim_inbox(
        &mut self,
        consumer: &str,
        event_id: &str,
        event_name: &str,
        payload: &str,
        partition_key: Option<&str>,
        lease_secs: i64,
    ) -> EFResult<InboxClaim>;

    /// Mark a claimed message committed on the current unit of work.
    async fn commit_inbox(&mut self, consumer: &str, event_id: &str) -> EFResult<()>;

    /// Release a claimed lease on the current unit of work.
    async fn release_inbox(&mut self, consumer: &str, event_id: &str) -> EFResult<()>;
}

#[async_trait]
impl InboxDbContextExt for DbContext {
    async fn claim_inbox(
        &mut self,
        consumer: &str,
        event_id: &str,
        event_name: &str,
        payload: &str,
        partition_key: Option<&str>,
        lease_secs: i64,
    ) -> EFResult<InboxClaim> {
        let now = unix_now_secs();
        let lease_until = now.saturating_add(lease_secs.max(1));
        let key = inbox_key(consumer, event_id);

        // The current unit of work first: a claim attached earlier in this
        // transaction is still tracked, so it must not be reported as a second
        // fresh claim. A pending/released tracked row is reclaimed on the UoW.
        if let Some(tracked) = self
            .set::<InboxMessage>()
            .tracked_entries_mut()
            .find(|row| row.id == key)
        {
            if tracked.state != INBOX_STATE_PENDING {
                return Ok(InboxClaim::Duplicate);
            }
            tracked.state = INBOX_STATE_IN_PROGRESS.to_string();
            tracked.locked_until = lease_until;
            tracked.attempts = tracked.attempts.saturating_add(1);
            tracked.last_error = None;
            return Ok(InboxClaim::Started);
        }

        let target = key.clone();
        let existing = linq!(self.set::<InboxMessage>(), |row: InboxMessage| row.id
            == target)
        .first_or_default()
        .await?;
        match existing {
            Some(row) if row.state == INBOX_STATE_COMMITTED => Ok(InboxClaim::Duplicate),
            Some(row) if row.state == INBOX_STATE_IN_PROGRESS && row.locked_until > now => {
                Ok(InboxClaim::Duplicate)
            }
            Some(row) => {
                self.attach(row);
                let Some(tracked) = self
                    .set::<InboxMessage>()
                    .tracked_entries_mut()
                    .find(|row| row.id == key)
                else {
                    return Ok(InboxClaim::Duplicate);
                };
                tracked.state = INBOX_STATE_IN_PROGRESS.to_string();
                tracked.locked_until = lease_until;
                tracked.attempts = tracked.attempts.saturating_add(1);
                tracked.last_error = None;
                Ok(InboxClaim::Started)
            }
            None => {
                self.add(InboxMessage {
                    id: key.clone(),
                    consumer: consumer.to_string(),
                    event_id: event_id.to_string(),
                    event_name: event_name.to_string(),
                    payload: payload.to_string(),
                    partition_key: partition_key.map(str::to_string),
                    state: INBOX_STATE_IN_PROGRESS.to_string(),
                    locked_until: lease_until,
                    attempts: 1,
                    created_at: now,
                    committed_at: None,
                    last_error: None,
                });
                Ok(InboxClaim::Started)
            }
        }
    }

    async fn commit_inbox(&mut self, consumer: &str, event_id: &str) -> EFResult<()> {
        let key = inbox_key(consumer, event_id);
        let now = unix_now_secs();
        linq!(self.set::<InboxMessage>(), |row: InboxMessage| row.id
            == key
            && row.state == INBOX_STATE_IN_PROGRESS)
        .execute_update()
        .set_column(InboxMessage::COLUMN_STATE, INBOX_STATE_COMMITTED)
        .set_column(InboxMessage::COLUMN_COMMITTED_AT, Some(now))
        .set_column(InboxMessage::COLUMN_LOCKED_UNTIL, 0i64)
        .execute()
        .await?;
        Ok(())
    }

    async fn release_inbox(&mut self, consumer: &str, event_id: &str) -> EFResult<()> {
        let key = inbox_key(consumer, event_id);
        linq!(self.set::<InboxMessage>(), |row: InboxMessage| row.id
            == key
            && row.state == INBOX_STATE_IN_PROGRESS)
        .execute_update()
        .set_column(InboxMessage::COLUMN_STATE, INBOX_STATE_PENDING)
        .set_column(InboxMessage::COLUMN_LOCKED_UNTIL, 0i64)
        .execute()
        .await?;
        Ok(())
    }
}

/// Durable [`IInboxStore`] backed by rust-ef.
pub struct EfInbox {
    services: Arc<dyn ScopeFactory>,
}

impl EfInbox {
    /// Build a store over the container's scopes.
    ///
    /// The `DbContext` must be registered as a scoped rust-ef service
    /// (`add_dbcontext`); the inbox fails with a readable error when it is not.
    pub fn new(services: Arc<dyn ScopeFactory>) -> Self {
        Self { services }
    }

    /// Open a scope and resolve the owned `DbContext` for one operation.
    fn context(&self) -> Result<DbContext> {
        let scope = self.services.create_scope();
        scope.get_owned::<DbContext>().map_err(|error| {
            Error::internal(format!(
                "inbox needs a scoped DbContext registered with rust-ef `add_dbcontext`; \
                 resolving it from a fresh DI scope failed: {error}"
            ))
        })
    }
}

#[async_trait]
impl IInboxStore for EfInbox {
    async fn claim(
        &self,
        consumer: &str,
        event_id: &str,
        lease_secs: i64,
        now: i64,
    ) -> Result<InboxClaim> {
        let lease_until = now.saturating_add(lease_secs.max(1));
        let key = inbox_key(consumer, event_id);
        let mut ctx = self.context()?;

        let existing = {
            let target = key.clone();
            linq!(ctx.set::<InboxMessage>(), |row: InboxMessage| row.id
                == target)
            .first_or_default()
            .await
            .map_err(store_error)?
        };
        match existing {
            Some(row) if row.state == INBOX_STATE_COMMITTED => Ok(InboxClaim::Duplicate),
            Some(row) if row.state == INBOX_STATE_IN_PROGRESS && row.locked_until > now => {
                Ok(InboxClaim::Duplicate)
            }
            Some(row) => {
                let attempts = row.attempts.saturating_add(1);
                let target = key.clone();
                let affected = linq!(ctx.set::<InboxMessage>(), |guard: InboxMessage| guard.id
                    == target
                    && guard.state != INBOX_STATE_COMMITTED)
                .execute_update()
                .set_column(InboxMessage::COLUMN_STATE, INBOX_STATE_IN_PROGRESS)
                .set_column(InboxMessage::COLUMN_LOCKED_UNTIL, lease_until)
                .set_column(InboxMessage::COLUMN_ATTEMPTS, attempts)
                .execute()
                .await
                .map_err(store_error)?;
                Ok(if affected == 1 {
                    InboxClaim::Started
                } else {
                    InboxClaim::Duplicate
                })
            }
            None => {
                let row = InboxMessage {
                    id: key.clone(),
                    consumer: consumer.to_string(),
                    event_id: event_id.to_string(),
                    event_name: String::new(),
                    payload: String::new(),
                    partition_key: None,
                    state: INBOX_STATE_IN_PROGRESS.to_string(),
                    locked_until: lease_until,
                    attempts: 1,
                    created_at: now,
                    committed_at: None,
                    last_error: None,
                };
                ctx.add(row);
                match ctx.save_changes().await {
                    Ok(_) => Ok(InboxClaim::Started),
                    Err(EFError::UniqueViolation { .. }) => {
                        // Another instance inserted the same key between our SELECT
                        // and INSERT; resolve the row the winner created.
                        ctx.clear_tracking();
                        let target = key.clone();
                        let Some(existing) =
                            linq!(ctx.set::<InboxMessage>(), |row: InboxMessage| row.id
                                == target)
                            .first_or_default()
                            .await
                            .map_err(store_error)?
                        else {
                            return Ok(InboxClaim::Duplicate);
                        };
                        Ok(
                            if existing.state == INBOX_STATE_COMMITTED
                                || (existing.state == INBOX_STATE_IN_PROGRESS
                                    && existing.locked_until > now)
                            {
                                InboxClaim::Duplicate
                            } else {
                                InboxClaim::Started
                            },
                        )
                    }
                    Err(error) => Err(store_error(error)),
                }
            }
        }
    }

    async fn commit(&self, consumer: &str, event_id: &str) -> Result<()> {
        let mut ctx = self.context()?;
        let key = inbox_key(consumer, event_id);
        let now = unix_now_secs();
        linq!(ctx.set::<InboxMessage>(), |row: InboxMessage| row.id == key
            && row.state == INBOX_STATE_IN_PROGRESS)
        .execute_update()
        .set_column(InboxMessage::COLUMN_STATE, INBOX_STATE_COMMITTED)
        .set_column(InboxMessage::COLUMN_COMMITTED_AT, Some(now))
        .set_column(InboxMessage::COLUMN_LOCKED_UNTIL, 0i64)
        .execute()
        .await
        .map_err(store_error)?;
        Ok(())
    }

    async fn release(&self, consumer: &str, event_id: &str) -> Result<()> {
        let mut ctx = self.context()?;
        let key = inbox_key(consumer, event_id);
        linq!(ctx.set::<InboxMessage>(), |row: InboxMessage| row.id == key
            && row.state == INBOX_STATE_IN_PROGRESS)
        .execute_update()
        .set_column(InboxMessage::COLUMN_STATE, INBOX_STATE_PENDING)
        .set_column(InboxMessage::COLUMN_LOCKED_UNTIL, 0i64)
        .execute()
        .await
        .map_err(store_error)?;
        Ok(())
    }

    async fn purge(&self, before: i64) -> Result<u64> {
        let mut ctx = self.context()?;
        linq!(ctx.set::<InboxMessage>(), |row: InboxMessage| row.state
            == INBOX_STATE_COMMITTED
            && row.committed_at.is_not_null()
            && row.committed_at < before)
        .execute_delete()
        .await
        .map_err(store_error)
    }
}

/// Current Unix time in whole seconds.
fn unix_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Map a persistence failure into the framework error surface.
fn store_error(error: EFError) -> Error {
    Error::internal(format!("inbox storage error: {error}"))
}
