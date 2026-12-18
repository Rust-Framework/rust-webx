//! Live Redis integration tests for the W-11 quota plane.
//!
//! Set `WEBX_REDIS_URL` (for example `redis://127.0.0.1:6379`) to run them.
//! Without a broker every test returns early and passes. The offline unit
//! tests next to the pure primitives live in the crate's `#[cfg(test)]`
//! modules; the in-memory store contract suite lives in `rust-webx-ai`.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use webx_ai::{
    IQuotaStore, QuotaError, QuotaKey, QuotaLimits, ReserveRequest, StaticQuotaPolicy, Usage,
};
use webx_ai_redis::{IAsyncQuotaPolicy, IQuotaAdmin, RedisQuotaPolicy, RedisQuotaStore};
use webx_redis::RedisConnection;

fn unique_suffix() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos().to_string())
        .unwrap_or_else(|_| "0".to_string())
}

fn connection() -> Option<Arc<RedisConnection>> {
    let Ok(url) = std::env::var("WEBX_REDIS_URL") else {
        return None;
    };
    Some(Arc::new(RedisConnection::new(
        url,
        Duration::from_secs(15),
        Duration::from_secs(15),
    )))
}

fn policy(limits: QuotaLimits) -> Arc<StaticQuotaPolicy> {
    Arc::new(StaticQuotaPolicy::new(limits))
}

#[tokio::test]
async fn reserve_settle_release_are_idempotent() {
    let Some(connection) = connection() else {
        return;
    };
    let prefix = format!("webx:test:aiq:idemp:{}:", unique_suffix());
    let store = RedisQuotaStore::new(
        Arc::clone(&connection),
        policy(QuotaLimits::unlimited()),
        &prefix,
    );

    let key = QuotaKey::new("tenant-a", "key-1", "fast");
    let reservation = store
        .reserve(
            ReserveRequest::new(key.clone(), 10)
                .estimated_cost_micros(100)
                .streams(1),
        )
        .await
        .expect("reserve");

    store
        .settle(reservation.clone(), Usage::new(12, 0), 120)
        .await
        .expect("settle");
    // Repeated settlement must not charge a second delta.
    store
        .settle(reservation.clone(), Usage::new(99, 0), 999)
        .await
        .expect("repeat settle");
    // Release after settle is a no-op.
    store
        .release(reservation.clone())
        .await
        .expect("repeat release");

    let snapshot = store.snapshot(&key).await.expect("snapshot");
    assert_eq!(snapshot.concurrency, 0);
    assert_eq!(snapshot.active_leases, 0);
}

#[tokio::test]
async fn concurrent_slots_reject_over_limit_then_release_refunds() {
    let Some(connection) = connection() else {
        return;
    };
    let prefix = format!("webx:test:aiq:conc:{}:", unique_suffix());
    let limits = QuotaLimits::unlimited().concurrent_streams(1);
    let store = RedisQuotaStore::new(Arc::clone(&connection), policy(limits), &prefix);

    let key = QuotaKey::new("tenant-a", "key-1", "fast");
    let first = store
        .reserve(ReserveRequest::new(key.clone(), 5).streams(1))
        .await
        .expect("first reserve");

    let second = store
        .reserve(ReserveRequest::new(key.clone(), 5).streams(1))
        .await;
    assert!(matches!(second, Err(QuotaError::Exceeded { .. })));

    store.release(first).await.expect("release first");

    let third = store
        .reserve(ReserveRequest::new(key.clone(), 5).streams(1))
        .await
        .expect("reserve after release");
    store.release(third).await.expect("release third");
}

#[tokio::test]
async fn expired_lease_reclaims_concurrency_slot_lazily() {
    let Some(connection) = connection() else {
        return;
    };
    let prefix = format!("webx:test:aiq:expire:{}:", unique_suffix());
    let limits = QuotaLimits::unlimited().concurrent_streams(1);
    let store = RedisQuotaStore::new(Arc::clone(&connection), policy(limits), &prefix);

    let key = QuotaKey::new("tenant-a", "key-1", "fast");
    let first = store
        .reserve(
            ReserveRequest::new(key.clone(), 5)
                .streams(1)
                .lease_ttl(Duration::from_millis(1_200)),
        )
        .await
        .expect("reserve");

    // Lease expires while the caller crashed; the slot is reclaimed on the next
    // reservation for this key.
    tokio::time::sleep(Duration::from_millis(1_600)).await;
    let second = store
        .reserve(ReserveRequest::new(key.clone(), 5).streams(1))
        .await
        .expect("reserve after lease expiry");
    let _ = first;
    store.release(second).await.expect("release second");
}

#[tokio::test]
async fn tenants_are_isolated_by_key_scope() {
    let Some(connection) = connection() else {
        return;
    };
    let prefix = format!("webx:test:aiq:tenant:{}:", unique_suffix());
    let limits = QuotaLimits::unlimited().concurrent_streams(1);
    let store = RedisQuotaStore::new(Arc::clone(&connection), policy(limits), &prefix);

    let tenant_a = QuotaKey::new("tenant-a", "key-1", "fast");
    let tenant_b = QuotaKey::new("tenant-b", "key-1", "fast");

    let reservation_a = store
        .reserve(ReserveRequest::new(tenant_a.clone(), 5).streams(1))
        .await
        .expect("tenant a reserve");
    // Tenant B's slot is independent: the limit is per (tenant, key, model).
    let reservation_b = store
        .reserve(ReserveRequest::new(tenant_b.clone(), 5).streams(1))
        .await
        .expect("tenant b reserve");

    store.release(reservation_a).await.expect("release a");
    store.release(reservation_b).await.expect("release b");
}

#[tokio::test]
async fn policy_cache_serves_second_lookup_and_invalidates() {
    let Some(connection) = connection() else {
        return;
    };
    let prefix = format!("webx:test:aiq:policy:{}:", unique_suffix());

    struct FakeSource {
        calls: AtomicU32,
    }
    #[async_trait::async_trait]
    impl IAsyncQuotaPolicy for FakeSource {
        async fn limits_for(&self, _key: &QuotaKey) -> Result<QuotaLimits, QuotaError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(QuotaLimits::unlimited())
        }
    }

    let source = Arc::new(FakeSource {
        calls: AtomicU32::new(0),
    });
    let cached = RedisQuotaPolicy::new(
        Arc::clone(&connection),
        source.clone(),
        &prefix,
        Duration::from_secs(30),
    );

    let key = QuotaKey::new("tenant-a", "key-1", "fast");
    cached.limits_for(&key).await.expect("first lookup");
    cached.limits_for(&key).await.expect("cached lookup");
    assert_eq!(source.calls.load(Ordering::SeqCst), 1);

    cached.invalidate(&key).await.expect("invalidate");
    cached
        .limits_for(&key)
        .await
        .expect("post-invalidate lookup");
    assert_eq!(source.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn admin_snapshot_and_reclaim_report_state() {
    let Some(connection) = connection() else {
        return;
    };
    let prefix = format!("webx:test:aiq:admin:{}:", unique_suffix());
    let store = RedisQuotaStore::new(
        Arc::clone(&connection),
        policy(QuotaLimits::unlimited()),
        &prefix,
    );

    let key = QuotaKey::new("tenant-a", "key-1", "fast");
    let reservation = store
        .reserve(
            ReserveRequest::new(key.clone(), 8)
                .estimated_cost_micros(50)
                .streams(1),
        )
        .await
        .expect("reserve");

    let snapshot = store.snapshot(&key).await.expect("snapshot");
    assert_eq!(snapshot.concurrency, 1);
    assert_eq!(snapshot.active_leases, 1);
    assert_eq!(snapshot.spent_micros, 50);

    let reclaimed = store.reclaim_expired(&key).await.expect("reclaim");
    assert_eq!(reclaimed, 0);

    store.release(reservation).await.expect("release");
}
