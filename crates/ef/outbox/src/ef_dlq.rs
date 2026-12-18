//! rust-ef implementation of the dead-letter queue over the outbox table.
//!
//! Dead-lettered rows live in `webx_outbox` with `dead_lettered_at` set; the
//! [`IDeadLetterStore`] lists them and replays a row back to the pending
//! stream. Replay itself must go through the framework's
//! [`DeadLetterReplayService`](webx_outbox::DeadLetterReplayService) with its
//! [`IReplayAuthorizer`](webx_outbox::IReplayAuthorizer) gate — this store does
//! not expose an unauthenticated replay entry.

use std::sync::Arc;

use async_trait::async_trait;
use rust_dix::ScopeFactory;
use rust_ef::db_context::DbContext;
use rust_ef::error::EFError;
use rust_ef::prelude::*;
use webx_core::error::{Error, Result};
use webx_outbox::{DeadLetterEntry, IDeadLetterStore};

use crate::entity::OutboxMessage;

/// Durable [`IDeadLetterStore`] backed by rust-ef.
pub struct EfDeadLetterStore {
    services: Arc<dyn ScopeFactory>,
}

impl EfDeadLetterStore {
    /// Build a store over the container's scopes.
    pub fn new(services: Arc<dyn ScopeFactory>) -> Self {
        Self { services }
    }

    /// Open a scope and resolve the owned `DbContext` for one operation.
    fn context(&self) -> Result<DbContext> {
        let scope = self.services.create_scope();
        scope.get_owned::<DbContext>().map_err(|error| {
            Error::internal(format!(
                "dead-letter store needs a scoped DbContext registered with rust-ef \
                 `add_dbcontext`; resolving it from a fresh DI scope failed: {error}"
            ))
        })
    }
}

#[async_trait]
impl IDeadLetterStore for EfDeadLetterStore {
    async fn list(&self, limit: usize) -> Result<Vec<DeadLetterEntry>> {
        let mut ctx = self.context()?;
        let rows = linq!(ctx.set::<OutboxMessage>(), |row: OutboxMessage| row
            .dead_lettered_at
            .is_not_null())
        .take(limit.max(1))
        .to_list()
        .await
        .map_err(store_error)?;

        let mut entries: Vec<DeadLetterEntry> = rows
            .into_iter()
            .map(|row| DeadLetterEntry {
                id: row.id,
                event_name: row.event_name,
                payload: row.payload,
                attempts: row.attempts,
                last_error: row.last_error,
                dead_lettered_at: row.dead_lettered_at.unwrap_or(0),
                partition_key: row.partition_key,
            })
            .collect();
        entries.sort_by_key(|row| std::cmp::Reverse(row.dead_lettered_at));
        Ok(entries)
    }

    async fn replay(&self, id: &str, _actor: &str) -> Result<()> {
        let mut ctx = self.context()?;
        let target = id.to_string();
        let now = unix_now_secs();
        linq!(ctx.set::<OutboxMessage>(), |row: OutboxMessage| row.id
            == target
            && row.dead_lettered_at.is_not_null())
        .execute_update()
        .set_column(OutboxMessage::COLUMN_DELIVERED_AT, DbValue::Null)
        .set_column(OutboxMessage::COLUMN_DEAD_LETTERED_AT, DbValue::Null)
        .set_column(OutboxMessage::COLUMN_LAST_ERROR, DbValue::Null)
        .set_column(OutboxMessage::COLUMN_ATTEMPTS, 0i32)
        .set_column(OutboxMessage::COLUMN_LOCKED_UNTIL, 0i64)
        .set_column(OutboxMessage::COLUMN_NEXT_ATTEMPT_AT, now)
        .execute()
        .await
        .map_err(store_error)?;
        Ok(())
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
    Error::internal(format!("dead-letter storage error: {error}"))
}
