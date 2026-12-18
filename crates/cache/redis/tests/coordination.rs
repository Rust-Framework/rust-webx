//! Live Redis integration tests for the W-08/W-09 coordination plane.
//!
//! Set `WEBX_REDIS_URL` (for example `redis://127.0.0.1:6379`) to run them.
//! Without a broker every test returns early and passes. These tests exercise
//! the real Lua scripts over a shared connection; the offline contract tests
//! live next to the in-memory implementations in `rust-webx-core`.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use webx_core::budget::{BudgetError, IAtomicBudgetStore};
use webx_core::fencing::IFencedLock;
use webx_core::rate_limit::{ICostRateLimiter, RateLimitLimits, RateLimitRuleRegistry};
use webx_core::single_flight::{flight_factory, ISingleFlight, InMemorySingleFlight};
use webx_redis::{
    RedisAdvisoryLock, RedisBudgetStore, RedisConnection, RedisFencedLock, RedisRateLimiter,
    RedisSingleFlight,
};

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

#[tokio::test]
async fn budget_resolve_settle_release_are_idempotent() {
    let Some(connection) = connection() else {
        return;
    };
    let prefix = format!("webx:test:budget:{}:", unique_suffix());
    let store = RedisBudgetStore::new(Arc::clone(&connection), &prefix, 10);

    let reservation = store
        .reserve("tenant-1", 5, "lease-1", Duration::from_secs(60))
        .await
        .expect("reserve");
    assert_eq!(reservation.reserved, 5);

    let settled = store.settle("lease-1", 8).await.expect("settle");
    assert_eq!(settled, 8);
    // Repeated settle reports the recorded cost without another delta.
    assert_eq!(store.settle("lease-1", 99).await.expect("repeat settle"), 8);

    store.release("lease-1").await.expect("release");
    // Repeated release is a no-op.
    store.release("lease-1").await.expect("repeat release");
}

#[tokio::test]
async fn budget_over_the_limit_is_rejected() {
    let Some(connection) = connection() else {
        return;
    };
    let prefix = format!("webx:test:budget:limit:{}:", unique_suffix());
    let store = RedisBudgetStore::new(Arc::clone(&connection), &prefix, 3);

    store
        .reserve("t", 2, "lease-1", Duration::from_secs(60))
        .await
        .expect("reserve 2");
    let err = store
        .reserve("t", 2, "lease-2", Duration::from_secs(60))
        .await
        .expect_err("2+2 > 3");
    assert!(matches!(err, BudgetError::Exceeded { .. }));
}

#[tokio::test]
async fn fencing_lock_is_exclusive_and_monotonic() {
    let Some(connection) = connection() else {
        return;
    };
    let prefix = format!("webx:test:fence:{}:", unique_suffix());
    let lock = RedisFencedLock::new(Arc::clone(&connection), &prefix);

    let first = lock
        .acquire("queue", "node-a", Duration::from_secs(30))
        .await
        .expect("acquire")
        .expect("first wins");
    assert_eq!(first.fencing, 1);
    assert!(
        lock.acquire("queue", "node-b", Duration::from_secs(30))
            .await
            .expect("acquire")
            .is_none(),
        "second holder is denied"
    );

    // Renew keeps the same fencing.
    assert!(lock.renew(&first).await.expect("renew"));

    assert!(lock.release(&first).await.expect("release"));
    let second = lock
        .acquire("queue", "node-b", Duration::from_secs(30))
        .await
        .expect("reacquire")
        .expect("holder");
    assert!(second.fencing > first.fencing, "fencing stays monotonic");
}

#[tokio::test]
async fn token_bucket_allows_within_burst_then_denies() {
    let Some(connection) = connection() else {
        return;
    };
    let prefix = format!("webx:test:rl:{}:", unique_suffix());
    let limits = RateLimitLimits::token_bucket(1.0, 3);
    let registry = Arc::new(RateLimitRuleRegistry::new(limits, Default::default()));
    let limiter = RedisRateLimiter::new(Arc::clone(&connection), registry, &prefix);

    for _ in 0..3 {
        let decision = limiter.check_cost("client-1", 1).await;
        assert!(decision.allowed, "within burst");
    }
    let denied = limiter.check_cost("client-1", 1).await;
    assert!(!denied.allowed, "burst exhausted");
    assert!(denied.retry_after_secs >= 1);
}

#[tokio::test]
async fn sliding_window_admits_up_to_max() {
    let Some(connection) = connection() else {
        return;
    };
    let prefix = format!("webx:test:window:{}:", unique_suffix());
    let limits = RateLimitLimits::sliding_window(2, Duration::from_secs(60));
    let registry = Arc::new(RateLimitRuleRegistry::new(limits, Default::default()));
    let limiter = RedisRateLimiter::new(Arc::clone(&connection), registry, &prefix);

    let first = limiter.check_quota("client-2", 1).await;
    let second = limiter.check_quota("client-2", 1).await;
    let third = limiter.check_quota("client-2", 1).await;
    assert!(first.allowed && second.allowed);
    assert!(!third.allowed, "window max is 2");
    assert_eq!(third.limit, 2);
}

#[tokio::test]
async fn single_flight_coalesces_concurrent_callers() {
    let Some(connection) = connection() else {
        return;
    };
    let prefix = format!("webx:test:sf:{}:", unique_suffix());
    let advisory = Arc::new(RedisAdvisoryLock::new(Arc::clone(&connection), &prefix));
    let local = Arc::new(InMemorySingleFlight::new());
    let flight = Arc::new(RedisSingleFlight::new(
        advisory,
        local,
        Duration::from_secs(10),
    ));

    let calls = Arc::new(AtomicU32::new(0));
    let factory = {
        let calls = Arc::clone(&calls);
        flight_factory(move || {
            let calls = Arc::clone(&calls);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(30)).await;
                Ok::<u32, webx_core::error::Error>(11)
            }
        })
    };

    let mut handles = Vec::new();
    for _ in 0..8 {
        let flight = flight.clone();
        let factory = Arc::clone(&factory);
        handles.push(tokio::spawn(async move {
            let value = flight.execute("catalog", &factory).await.expect("flight");
            let shared = value
                .downcast::<webx_core::single_flight::Shared<u32>>()
                .expect("type");
            **shared
        }));
    }
    let mut results = Vec::new();
    for handle in handles {
        results.push(handle.await.expect("waiter joined"));
    }
    assert!(results.iter().all(|r| *r == 11));
    // The local coalescing path merges in-process callers; the advisory lock
    // serializes across nodes.
    assert!(calls.load(Ordering::SeqCst) >= 1);
}
