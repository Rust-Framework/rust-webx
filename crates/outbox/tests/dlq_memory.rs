//! In-memory DLQ: inspection order, protected replay and the deny-by-default
//! authorization gate.

use std::sync::Arc;

use async_trait::async_trait;
use webx_core::error::Result;
use webx_outbox::{
    DeadLetterEntry, DeadLetterReplayService, DenyAllReplayAuthorizer, IDeadLetterStore,
    IReplayAuthorizer, InMemoryDeadLetter,
};

struct AllowAllAuthorizer;

#[async_trait]
impl IReplayAuthorizer for AllowAllAuthorizer {
    async fn authorize_replay(&self, _actor: &str, _id: &str) -> Result<()> {
        Ok(())
    }
}

fn entry(
    id: &str,
    dead_lettered_at: i64,
    attempts: i32,
    last_error: Option<&str>,
) -> DeadLetterEntry {
    DeadLetterEntry {
        id: id.to_string(),
        event_name: "test.event".to_string(),
        payload: "{}".to_string(),
        attempts,
        last_error: last_error.map(str::to_string),
        dead_lettered_at,
        partition_key: None,
    }
}

#[tokio::test]
async fn list_returns_newest_first() {
    let store = Arc::new(InMemoryDeadLetter::new());
    store.record(entry("old", 100, 3, Some("boom")));
    store.record(entry("new", 200, 2, Some("oops")));

    let listed = store.list(10).await.expect("list");
    assert_eq!(
        listed.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        vec!["new", "old"]
    );
}

#[tokio::test]
async fn replay_is_blocked_when_the_authorizer_denies() {
    let memory = InMemoryDeadLetter::new();
    memory.record(entry("d-1", 100, 3, Some("boom")));
    let store: Arc<dyn IDeadLetterStore> = Arc::new(memory);

    let service =
        DeadLetterReplayService::new(Arc::clone(&store), Arc::new(DenyAllReplayAuthorizer));
    let error = service
        .replay("d-1", "alice")
        .await
        .expect_err("the deny-all authorizer must reject replay");
    assert_eq!(error.status_code(), 403);

    // The row is untouched: attempts and error survive the denied replay.
    let listed = store.list(10).await.expect("list");
    assert_eq!(listed[0].attempts, 3);
    assert_eq!(listed[0].last_error.as_deref(), Some("boom"));
}

#[tokio::test]
async fn an_authorized_replay_resets_attempts_and_error() {
    let memory = InMemoryDeadLetter::new();
    memory.record(entry("d-1", 100, 3, Some("boom")));
    let store: Arc<dyn IDeadLetterStore> = Arc::new(memory);

    let service = DeadLetterReplayService::new(Arc::clone(&store), Arc::new(AllowAllAuthorizer));
    service
        .replay("d-1", "ops")
        .await
        .expect("authorized replay");

    let listed = store.list(10).await.expect("list");
    assert_eq!(listed[0].attempts, 0);
    assert!(listed[0].last_error.is_none());
}
