//! Contract tests for [`EfQuotaStore`](rust_webx_ai_quota_ef::EfQuotaStore) over
//! in-memory SQLite: concurrent reserve, idempotent settle/release, lease expiry
//! reclaim, idempotency replay, the same-transaction outbox write, and the
//! cached async policy path.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use rust_dix::{ScopeFactory, ServiceCollection, ServiceProvider};
use rust_ef::db_context::DbContext;
use rust_ef::prelude::*;
use rust_ef_sqlite::DbContextOptionsBuilderExt as _;
use rust_webx_ai_quota_ef::{
    register_quota_model, EfQuotaOptions, EfQuotaStore, LEASE_ACTIVE, LEASE_SETTLED,
};
use rust_webx_outbox_ef::{register_consistency_model, OutboxMessage};
use webx_ai::{
    CachedQuotaPolicy, IAsyncQuotaPolicy, IQuotaStore, QuotaError, QuotaKey, QuotaLimits,
    Reservation, ReserveRequest, StaticQuotaPolicy, Usage,
};

const MODEL: &str = "gpt-4o";

fn key(tenant: &str) -> QuotaKey {
    QuotaKey::new(tenant, "key-1", MODEL)
}

fn options() -> Arc<rust_ef::db_context::DbContextOptions> {
    let mut builder = rust_ef::db_context::DbContextOptionsBuilder::new();
    builder.use_sqlite_in_memory();
    Arc::new(builder.build())
}

/// Build a provider whose scoped context registers the quota model and the
/// outbox consistency tables.
async fn provider() -> Arc<ServiceProvider> {
    let options = options();
    let provider = ServiceCollection::new()
        .scoped::<DbContext>(move |_| {
            let mut ctx = DbContext::from_options(&options).expect("context");
            register_quota_model(&mut ctx);
            register_consistency_model(&mut ctx);
            Arc::new(ctx)
        })
        .build()
        .expect("provider");
    let ctx = own_context(&provider).await;
    ctx.ensure_created()
        .await
        .expect("bootstrap quota and outbox tables");
    provider
}

fn sync_store(provider: &Arc<ServiceProvider>, limits: QuotaLimits) -> Arc<EfQuotaStore> {
    let policy = Arc::new(StaticQuotaPolicy::new(limits));
    Arc::new(EfQuotaStore::new(
        provider.clone(),
        policy,
        EfQuotaOptions::default(),
    ))
}

async fn own_context(provider: &Arc<ServiceProvider>) -> DbContext {
    provider
        .create_scope()
        .get_owned::<DbContext>()
        .expect("scoped DbContext")
}

async fn lease_row(
    provider: &Arc<ServiceProvider>,
    lease_id: &str,
) -> Option<rust_webx_ai_quota_ef::QuotaLeaseEntity> {
    let mut ctx = own_context(provider).await;
    linq!(
        ctx.set::<rust_webx_ai_quota_ef::QuotaLeaseEntity>(),
        |row: rust_webx_ai_quota_ef::QuotaLeaseEntity| row.lease_id == lease_id
    )
    .first_or_default()
    .await
    .expect("lease query")
}

#[tokio::test]
async fn concurrent_reserve_within_limit_do_not_exceed() {
    let provider = provider().await;
    let limits = QuotaLimits::default()
        .requests_per_minute(3)
        .concurrent_streams(4);
    let store = sync_store(&provider, limits);

    let (first, second, third) = tokio::join!(
        store.reserve(ReserveRequest::new(key("tenant-a"), 10)),
        store.reserve(ReserveRequest::new(key("tenant-a"), 10)),
        store.reserve(ReserveRequest::new(key("tenant-a"), 10)),
    );
    for result in [first, second, third] {
        result.expect("reserve within the request limit");
    }

    let fourth = store
        .reserve(ReserveRequest::new(key("tenant-a"), 10))
        .await
        .expect_err("the fourth reserve exceeds the minute request limit");
    assert!(matches!(fourth, QuotaError::Exceeded { .. }));
}

#[tokio::test]
async fn settle_and_release_are_idempotent() {
    let provider = provider().await;
    let limits = QuotaLimits::default().concurrent_streams(2);
    let store = sync_store(&provider, limits);

    let reservation = store
        .reserve(ReserveRequest::new(key("tenant-b"), 50).streams(1))
        .await
        .expect("reserve");

    let usage = Usage::new(20, 10);
    store
        .settle(reservation.clone(), usage, 150)
        .await
        .expect("first settle");
    // A repeated settle must not double-adjust the counters.
    store
        .settle(reservation.clone(), usage, 150)
        .await
        .expect("repeated settle is a no-op");
    // Release after settle is also a no-op.
    store
        .release(reservation.clone())
        .await
        .expect("release after settle is a no-op");

    let row = lease_row(&provider, &reservation.lease_id)
        .await
        .expect("lease row");
    assert_eq!(row.status, LEASE_SETTLED);
}

#[tokio::test]
async fn expire_stale_reclaims_slots_and_recovers_quota() {
    let provider = provider().await;
    let limits = QuotaLimits::default().concurrent_streams(1);
    let store = sync_store(&provider, limits);

    let first = store
        .reserve(ReserveRequest::new(key("tenant-c"), 10).streams(1))
        .await
        .expect("first reserve");
    let second = store
        .reserve(ReserveRequest::new(key("tenant-c"), 10).streams(1))
        .await
        .expect_err("the second reserve exhausts the single slot");
    assert!(matches!(second, QuotaError::Exceeded { .. }));

    // Move the clock past the lease deadline and reclaim expired leases.
    let reclaimed = store
        .expire_stale(SystemTime::now() + Duration::from_secs(3_600))
        .await
        .expect("expire stale");
    assert_eq!(reclaimed, 1);

    let third = store
        .reserve(ReserveRequest::new(key("tenant-c"), 10).streams(1))
        .await
        .expect("the reclaimed slot serves the next reserve");
    assert_ne!(first.lease_id, third.lease_id);
}

#[tokio::test]
async fn idempotent_replay_reuses_the_same_active_lease() {
    let provider = provider().await;
    let limits = QuotaLimits::default().requests_per_minute(1);
    let store = sync_store(&provider, limits);

    let first = store
        .reserve_idempotent(ReserveRequest::new(key("tenant-d"), 10), "idem-1")
        .await
        .expect("first reserve");

    let replay = store
        .reserve_idempotent(ReserveRequest::new(key("tenant-d"), 10), "idem-1")
        .await
        .expect("idempotent replay");
    assert_eq!(first.lease_id, replay.lease_id);

    let replayed = store
        .replay(&key("tenant-d"), "idem-1")
        .await
        .expect("replay lookup")
        .expect("active lease for the idempotency key");
    assert_eq!(replayed.lease_id, first.lease_id);

    // A different idempotency key cannot reuse the single-slot reservation.
    let other = store
        .reserve_idempotent(ReserveRequest::new(key("tenant-d"), 10), "idem-2")
        .await
        .expect_err("a different idempotency key takes a new slot");
    assert!(matches!(other, QuotaError::Exceeded { .. }));

    assert!(store
        .replay(&key("tenant-d"), "unknown-idem")
        .await
        .expect("replay lookup")
        .is_none());
}

#[tokio::test]
async fn idempotent_rejects_empty_and_whitespace_key() {
    let provider = provider().await;
    let store = sync_store(&provider, QuotaLimits::unlimited());

    for bad in ["", "   ", "\t\n"] {
        let error = store
            .reserve_idempotent(ReserveRequest::new(key("tenant-empty"), 10), bad)
            .await
            .expect_err("an empty idempotency key must be rejected");
        assert!(matches!(error, QuotaError::Invalid(_)), "got {error:?}");
        assert_eq!(error.http_status(), 400);
    }
}

#[tokio::test]
async fn over_length_quota_key_and_idempotency_key_are_rejected() {
    let provider = provider().await;
    let store = sync_store(&provider, QuotaLimits::unlimited());

    // Encoded key `tenant:key:model` exceeds the 256-character DDL column.
    let long_tenant = "x".repeat(260);
    let long_key = QuotaKey::new(long_tenant, "k", "m");
    let error = store
        .reserve(ReserveRequest::new(long_key, 10))
        .await
        .expect_err("an over-length encoded quota key must be rejected");
    assert!(matches!(error, QuotaError::Invalid(_)));

    // The idempotency key exceeds the 256-character DDL column.
    let long_idem = "y".repeat(257);
    let error = store
        .reserve_idempotent(ReserveRequest::new(key("tenant-long-idem"), 10), &long_idem)
        .await
        .expect_err("an over-length idempotency key must be rejected");
    assert!(matches!(error, QuotaError::Invalid(_)));
}

/// Minimal store that does not override [`IQuotaStore::reserve_idempotent`],
/// so the trait's default fail-closed implementation is exercised directly.
struct NoIdempotentStore;

#[async_trait::async_trait]
impl IQuotaStore for NoIdempotentStore {
    async fn reserve(&self, request: ReserveRequest) -> Result<Reservation, QuotaError> {
        Ok(Reservation {
            lease_id: "stub".to_string(),
            key: request.key,
            reserved_tokens: 0,
            reserved_cost_micros: 0,
            concurrency_streams: 0,
            lease_ttl: Duration::from_secs(60),
        })
    }

    async fn settle(
        &self,
        _reservation: Reservation,
        _usage: Usage,
        _cost_micros: u64,
    ) -> Result<(), QuotaError> {
        Ok(())
    }

    async fn release(&self, _reservation: Reservation) -> Result<(), QuotaError> {
        Ok(())
    }
}

#[tokio::test]
async fn store_without_idempotent_support_fails_closed_503() {
    let store = NoIdempotentStore;
    let error = store
        .reserve_idempotent(ReserveRequest::new(key("tenant-stub"), 10), "stub-idem")
        .await
        .expect_err("the default implementation must fail closed");
    match &error {
        QuotaError::Unavailable(message) => {
            assert!(
                message.contains("idempotent reservations"),
                "message: {message}"
            );
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    assert_eq!(error.http_status(), 503);
}

#[tokio::test]
async fn settle_writes_the_outbox_event_in_the_same_transaction() {
    let provider = provider().await;
    let limits = QuotaLimits::unlimited();
    let store = sync_store(&provider, limits);

    let reservation = store
        .reserve(ReserveRequest::new(key("tenant-e"), 40))
        .await
        .expect("reserve");
    let usage = Usage::new(25, 15);
    store
        .settle(reservation.clone(), usage, 200)
        .await
        .expect("settle");

    let mut ctx = own_context(&provider).await;
    let topic = "ai.quota.settled".to_string();
    let events = linq!(ctx.set::<OutboxMessage>(), |row: OutboxMessage| row
        .event_name
        == topic)
    .to_list()
    .await
    .expect("outbox rows");
    assert_eq!(events.len(), 1, "exactly one settled event");
    let event = &events[0];
    assert_eq!(event.id, reservation.lease_id);

    let payload: serde_json::Value = serde_json::from_str(&event.payload).expect("payload is JSON");
    assert_eq!(payload["lease_id"], reservation.lease_id);
    assert_eq!(payload["reservation_id"], reservation.lease_id);
    assert!(payload["charge_id"].is_null());
    assert_eq!(payload["cost_micros"], 200);
    assert_eq!(payload["usage"]["completion_tokens"], 15);
    assert_eq!(payload["usage"]["prompt_tokens"], 25);
}

#[tokio::test]
async fn settlement_rolls_back_when_the_outbox_write_fails() {
    let provider = provider().await;
    let limits = QuotaLimits::unlimited();
    // An over-length event name fails the outbox validation inside the
    // settlement transaction; the whole transaction must roll back.
    let bad_topic = "x".repeat(129);
    let store = Arc::new(EfQuotaStore::new(
        provider.clone(),
        Arc::new(StaticQuotaPolicy::new(limits)),
        EfQuotaOptions::default().with_settled_topic(Some(bad_topic.clone())),
    ));

    let reservation = store
        .reserve(ReserveRequest::new(key("tenant-f"), 40))
        .await
        .expect("reserve");

    let settle_error = store
        .settle(reservation.clone(), Usage::new(5, 5), 80)
        .await
        .expect_err("the outbox write fails validation");
    assert!(matches!(settle_error, QuotaError::Unavailable(_)));

    // The settlement rolled back: the lease is still active and no event exists.
    let row = lease_row(&provider, &reservation.lease_id)
        .await
        .expect("lease row");
    assert_eq!(row.status, LEASE_ACTIVE);

    let mut ctx = own_context(&provider).await;
    let bad_topic = bad_topic.clone();
    let events = linq!(ctx.set::<OutboxMessage>(), |row: OutboxMessage| row
        .event_name
        == bad_topic)
    .to_list()
    .await
    .expect("outbox rows");
    assert!(events.is_empty());
}

#[tokio::test]
async fn cached_async_policy_reserves_and_a_refresh_failure_fails_closed() {
    let provider = provider().await;
    let policy = StubAsyncPolicy::new(QuotaLimits::default().requests_per_minute(2));
    let cached = CachedQuotaPolicy::new(policy, Duration::from_secs(60));
    let store = Arc::new(EfQuotaStore::with_cached_policy(
        provider.clone(),
        cached,
        EfQuotaOptions::default(),
    ));

    store
        .reserve(ReserveRequest::new(key("tenant-g"), 10))
        .await
        .expect("cached policy serves a reserve");
    store
        .reserve(ReserveRequest::new(key("tenant-g"), 10))
        .await
        .expect("cached policy serves a second reserve");

    let failing = Arc::new(EfQuotaStore::with_cached_policy(
        provider.clone(),
        CachedQuotaPolicy::new(StubAsyncPolicy::failing(), Duration::from_secs(60)),
        EfQuotaOptions::default(),
    ));
    let error = failing
        .reserve(ReserveRequest::new(key("tenant-h"), 10))
        .await
        .expect_err("a refresh failure fails closed");
    assert!(matches!(error, QuotaError::Unavailable(_)));
}

/// Minimal async policy stub for the cached-policy path.
struct StubAsyncPolicy {
    limits: QuotaLimits,
    fail: bool,
}

impl StubAsyncPolicy {
    fn new(limits: QuotaLimits) -> Self {
        Self {
            limits,
            fail: false,
        }
    }

    fn failing() -> Self {
        Self {
            limits: QuotaLimits::unlimited(),
            fail: true,
        }
    }
}

#[async_trait::async_trait]
impl IAsyncQuotaPolicy for StubAsyncPolicy {
    async fn limits_for(&self, _key: &QuotaKey) -> Result<QuotaLimits, QuotaError> {
        if self.fail {
            Err(QuotaError::Unavailable("policy lookup failed".into()))
        } else {
            Ok(self.limits.clone())
        }
    }
}
