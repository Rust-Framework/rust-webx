//! Durable DLQ: inspection order, protected replay and the deny-by-default gate.

use std::sync::Arc;

use async_trait::async_trait;
use rust_dix::{ScopeFactory, ServiceCollection};
use rust_ef::db_context::DbContext;
use rust_ef::db_context::DbContextOptionsBuilder;
use rust_ef_sqlite::DbContextOptionsBuilderExt as _;
use rust_webx_outbox_ef::{
    register_consistency_model, EfDeadLetterStore, OutboxEfServiceCollectionExt, OutboxMessage,
    OutboxOptions,
};
use webx_core::error::Result;
use webx_outbox::{
    DeadLetterReplayService, DenyAllReplayAuthorizer, IDeadLetterStore, IReplayAuthorizer,
};

struct AllowAllAuthorizer;

#[async_trait]
impl IReplayAuthorizer for AllowAllAuthorizer {
    async fn authorize_replay(&self, _actor: &str, _id: &str) -> Result<()> {
        Ok(())
    }
}

fn dead_row(id: &str, dead_lettered_at: i64) -> OutboxMessage {
    OutboxMessage {
        id: id.to_string(),
        event_name: "order.failed".to_string(),
        payload: "{}".to_string(),
        attempts: 3,
        next_attempt_at: dead_lettered_at,
        locked_until: 0,
        delivered_at: None,
        dead_lettered_at: Some(dead_lettered_at),
        last_error: Some("boom".to_string()),
        created_at: dead_lettered_at,
        partition_key: None,
    }
}

struct Fixture {
    provider: Arc<rust_dix::ServiceProvider>,
}

async fn build_fixture() -> Fixture {
    let mut builder = DbContextOptionsBuilder::new();
    builder.use_sqlite_in_memory();
    let options = Arc::new(builder.build());

    let mut ctx = DbContext::from_options(&options).expect("context");
    register_consistency_model(&mut ctx);
    ctx.bootstrap().await.expect("bootstrap schema");
    ctx.add(dead_row("old", 100));
    ctx.add(dead_row("new", 200));
    ctx.save_changes().await.expect("seed dead-lettered rows");

    let scoped = Arc::clone(&options);
    let provider = ServiceCollection::new()
        .scoped::<DbContext>(move |_| {
            let mut ctx = DbContext::from_options(&scoped).expect("context");
            register_consistency_model(&mut ctx);
            Arc::new(ctx)
        })
        .add_outbox_ef(OutboxOptions::default().disabled())
        .build()
        .expect("provider");

    Fixture { provider }
}

fn dlq(provider: &Arc<rust_dix::ServiceProvider>) -> Arc<dyn IDeadLetterStore> {
    let services: Arc<dyn ScopeFactory> = provider.clone();
    Arc::new(EfDeadLetterStore::new(services))
}

#[tokio::test]
async fn list_returns_newest_first() {
    let fixture = build_fixture().await;
    let listed = dlq(&fixture.provider).list(10).await.expect("list");
    assert_eq!(
        listed.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        vec!["new", "old"]
    );
}

#[tokio::test]
async fn replay_is_blocked_when_the_authorizer_denies() {
    let fixture = build_fixture().await;
    let service =
        DeadLetterReplayService::new(dlq(&fixture.provider), Arc::new(DenyAllReplayAuthorizer));

    let error = service
        .replay("old", "alice")
        .await
        .expect_err("the deny-all authorizer must reject replay");
    assert_eq!(error.status_code(), 403);

    let listed = dlq(&fixture.provider).list(10).await.expect("list");
    let row = listed.iter().find(|row| row.id == "old").expect("old row");
    assert_eq!(row.attempts, 3);
    assert_eq!(row.last_error.as_deref(), Some("boom"));
}

#[tokio::test]
async fn an_authorized_replay_resets_the_row_to_pending() {
    let fixture = build_fixture().await;
    let service =
        DeadLetterReplayService::new(dlq(&fixture.provider), Arc::new(AllowAllAuthorizer));

    service
        .replay("old", "ops")
        .await
        .expect("authorized replay");

    let listed = dlq(&fixture.provider).list(10).await.expect("list");
    assert!(
        listed.iter().all(|row| row.id != "old"),
        "the replayed row leaves the DLQ"
    );

    let mut ctx = fixture
        .provider
        .create_scope()
        .get_owned::<DbContext>()
        .expect("scoped DbContext");
    use rust_ef::prelude::*;
    let row = linq!(ctx.set::<OutboxMessage>(), |row: OutboxMessage| row.id
        == "old")
    .first_or_default()
    .await
    .expect("row");
    let row = row.expect("replayed row exists");
    assert_eq!(row.attempts, 0);
    assert!(row.last_error.is_none());
    assert!(row.dead_lettered_at.is_none());
    assert!(row.delivered_at.is_none());
}
