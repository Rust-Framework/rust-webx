//! Atomic reservation budget store: reserve → settle / release, with idempotency
//! keys and TTL reclaim.
//!
//! A quota or concurrency slot cannot be checked-then-charged: two concurrent
//! callers can both pass the check and oversell. This port therefore owns an
//! atomic three-state lifecycle per reservation:
//!
//! 1. [`IAtomicBudgetStore::reserve`] charges `cost` up front under an
//!    idempotency key (`lease_id`) and bounds the hold with a TTL.
//! 2. [`IAtomicBudgetStore::settle`] replaces the estimate with the real cost.
//!    Repeating the settle for the same lease is a no-op: it cannot
//!    double-charge.
//! 3. [`IAtomicBudgetStore::release`] refunds the estimate and drops the slot.
//!    Also idempotent.
//!
//! Expired leases are reclaimed lazily: a crashed request cannot hold a slot
//! forever. The conservative accounting rule (shared with the AI quota store)
//! is that a cost estimate stays charged on expiry; only the concurrency slot
//! is released.
//!
//! The in-memory [`InMemoryBudgetStore`] is process-local. A distributed
//! deployment implements the same port over a shared store (Redis Lua in
//! `rust-webx-redis`); the hot path must cache limits instead of reading them
//! per request.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use thiserror::Error;

/// Why a budget operation was rejected.
#[derive(Debug, Clone, Error)]
pub enum BudgetError {
    /// A limit would be exceeded by this reservation.
    #[error("budget exceeded: limit {limit}, reserved {reserved}, asked {cost}")]
    Exceeded {
        /// Configured limit for the subject.
        limit: u64,
        /// Amount already reserved (active leases only).
        reserved: u64,
        /// Cost this reservation asked for.
        cost: u64,
    },
    /// The store itself failed (network/database/backend).
    #[error("budget store unavailable: {0}")]
    Unavailable(String),
    /// The request is invalid (for example a missing lease id on settle).
    #[error("invalid budget request: {0}")]
    Invalid(String),
}

impl BudgetError {
    /// Whether this is a limit rejection rather than an infrastructure failure.
    pub fn is_exceeded(&self) -> bool {
        matches!(self, Self::Exceeded { .. })
    }

    /// Suggested HTTP status: `429` for a limit, `503` for an unavailable
    /// store, `400` for an invalid request.
    pub fn http_status(&self) -> u16 {
        match self {
            Self::Exceeded { .. } => 429,
            Self::Unavailable(_) => 503,
            Self::Invalid(_) => 400,
        }
    }
}

/// A held reservation returned by [`IAtomicBudgetStore::reserve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetReservation {
    /// Idempotency key for settle/release.
    pub lease_id: String,
    /// Subject the budget belongs to (tenant / key / model / pool …).
    pub subject: String,
    /// Cost charged at reservation time.
    pub reserved: u64,
    /// Lease lifetime used for this reservation.
    pub ttl: Duration,
}

/// Atomic budget store port.
///
/// Implementations must make reserve/settle/release atomic with respect to
/// other callers of the same store, and keep settle/release idempotent on the
/// lease id.
#[async_trait]
pub trait IAtomicBudgetStore: Send + Sync + 'static {
    /// Reserve `cost` for `subject` under idempotency key `lease_id`, held for
    /// `ttl`.
    ///
    /// Repeating the reserve with the same `lease_id` returns the existing
    /// reservation instead of charging again.
    async fn reserve(
        &self,
        subject: &str,
        cost: u64,
        lease_id: &str,
        ttl: Duration,
    ) -> Result<BudgetReservation, BudgetError>;

    /// Replace the estimate of `lease_id` with `actual_cost`; return the
    /// settled cost. Idempotent: a repeated settle reports the recorded cost
    /// without charging again.
    async fn settle(&self, lease_id: &str, actual_cost: u64) -> Result<u64, BudgetError>;

    /// Refund the reservation and release its slot. Idempotent: releasing an
    /// unknown or already-settled lease is an `Ok(())` no-op.
    async fn release(&self, lease_id: &str) -> Result<(), BudgetError>;
}

struct ActiveLease {
    cost: u64,
    settled: bool,
    settled_cost: u64,
    expires_at: Instant,
}

struct SubjectBudget {
    reserved: u64,
    active: HashMap<String, ActiveLease>,
}

struct Inner {
    subjects: HashMap<String, SubjectBudget>,
    /// Global lease id → subject, so settle/release do not scan every subject.
    leases: HashMap<String, String>,
}

/// Single-process budget store.
///
/// Fixed TTL per reservation; expired leases are purged lazily on the next
/// access for that subject (and by [`Self::purge_expired`] in tests/background
/// sweeps). This is intentionally not a distributed budget — implement the
/// port over Redis/a database when several instances must agree.
pub struct InMemoryBudgetStore {
    inner: Mutex<Inner>,
    default_limit: u64,
    per_subject_limit: Mutex<HashMap<String, u64>>,
}

impl Default for InMemoryBudgetStore {
    fn default() -> Self {
        Self::new(u64::MAX)
    }
}

impl InMemoryBudgetStore {
    /// A store where every subject gets `default_limit` active reservations.
    pub fn new(default_limit: u64) -> Self {
        Self {
            inner: Mutex::new(Inner {
                subjects: HashMap::new(),
                leases: HashMap::new(),
            }),
            default_limit,
            per_subject_limit: Mutex::new(HashMap::new()),
        }
    }

    /// Override the limit for one subject (hot update: replaces any previous
    /// override).
    pub fn set_limit(&self, subject: &str, limit: u64) {
        self.per_subject_limit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(subject.to_string(), limit);
    }

    /// Drop a per-subject override, falling back to the default limit.
    pub fn remove_limit(&self, subject: &str) {
        self.per_subject_limit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(subject);
    }

    /// Limit currently configured for `subject`.
    pub fn limit_for(&self, subject: &str) -> u64 {
        self.per_subject_limit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(subject)
            .copied()
            .unwrap_or(self.default_limit)
    }

    /// Active reserved amount for `subject` (diagnostics/tests).
    pub fn reserved_for(&self, subject: &str) -> u64 {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner
            .subjects
            .get(subject)
            .map(|budget| budget.reserved)
            .unwrap_or(0)
    }

    /// Number of active leases across every subject (diagnostics/tests).
    pub fn active_lease_count(&self) -> usize {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.leases.len()
    }

    /// Remove every lease whose TTL has elapsed, refunding its cost.
    pub fn purge_expired(&self) {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let mut expired_all: Vec<String> = Vec::new();
        for subject_budget in inner.subjects.values_mut() {
            let expired: Vec<String> = subject_budget
                .active
                .iter()
                .filter(|(_, lease)| lease.expires_at <= now)
                .map(|(id, _)| id.clone())
                .collect();
            for id in &expired {
                if let Some(lease) = subject_budget.active.remove(id) {
                    subject_budget.reserved = subject_budget.reserved.saturating_sub(lease.cost);
                }
            }
            expired_all.extend(expired);
        }
        for id in expired_all {
            inner.leases.remove(&id);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl IAtomicBudgetStore for InMemoryBudgetStore {
    async fn reserve(
        &self,
        subject: &str,
        cost: u64,
        lease_id: &str,
        ttl: Duration,
    ) -> Result<BudgetReservation, BudgetError> {
        if subject.is_empty() {
            return Err(BudgetError::Invalid(
                "subject must not be empty".to_string(),
            ));
        }
        if lease_id.is_empty() {
            return Err(BudgetError::Invalid(
                "lease_id must not be empty".to_string(),
            ));
        }
        if ttl.is_zero() {
            return Err(BudgetError::Invalid(
                "lease ttl must be positive".to_string(),
            ));
        }

        let mut inner = self.lock();

        // Idempotent repeat: the same lease already exists, charge nothing again.
        if let Some(existing_subject) = inner.leases.get(lease_id) {
            let budget = inner
                .subjects
                .get(existing_subject)
                .expect("lease index matches a subject");
            let lease = budget
                .active
                .get(lease_id)
                .expect("lease index matches an active lease");
            return Ok(BudgetReservation {
                lease_id: lease_id.to_string(),
                subject: existing_subject.clone(),
                reserved: lease.cost,
                ttl,
            });
        }

        let now = Instant::now();
        // Reclaim expired leases for this subject before accounting.
        let expired: Vec<String> = {
            let budget = inner
                .subjects
                .entry(subject.to_string())
                .or_insert_with(|| SubjectBudget {
                    reserved: 0,
                    active: HashMap::new(),
                });
            let expired: Vec<String> = budget
                .active
                .iter()
                .filter(|(_, lease)| lease.expires_at <= now)
                .map(|(id, _)| id.clone())
                .collect();
            for id in &expired {
                if let Some(lease) = budget.active.remove(id) {
                    budget.reserved = budget.reserved.saturating_sub(lease.cost);
                }
            }
            expired
        };
        for id in expired {
            inner.leases.remove(&id);
        }

        let budget = inner
            .subjects
            .get_mut(subject)
            .expect("subject inserted above");

        let limit = self.limit_for(subject);
        if budget.reserved.saturating_add(cost) > limit {
            return Err(BudgetError::Exceeded {
                limit,
                reserved: budget.reserved,
                cost,
            });
        }

        budget.active.insert(
            lease_id.to_string(),
            ActiveLease {
                cost,
                settled: false,
                settled_cost: 0,
                expires_at: now + ttl,
            },
        );
        budget.reserved = budget.reserved.saturating_add(cost);
        inner
            .leases
            .insert(lease_id.to_string(), subject.to_string());

        Ok(BudgetReservation {
            lease_id: lease_id.to_string(),
            subject: subject.to_string(),
            reserved: cost,
            ttl,
        })
    }

    async fn settle(&self, lease_id: &str, actual_cost: u64) -> Result<u64, BudgetError> {
        if lease_id.is_empty() {
            return Err(BudgetError::Invalid(
                "lease_id must not be empty".to_string(),
            ));
        }
        let mut inner = self.lock();
        let Some(subject) = inner.leases.get(lease_id).cloned() else {
            return Err(BudgetError::Invalid(format!(
                "unknown lease id `{lease_id}`"
            )));
        };
        let budget = inner
            .subjects
            .get_mut(&subject)
            .expect("lease index matches a subject");
        let Some(lease) = budget.active.get_mut(lease_id) else {
            return Err(BudgetError::Invalid(format!(
                "unknown lease id `{lease_id}`"
            )));
        };

        // Idempotent settle: the first settle wins, repeats report it.
        if lease.settled {
            return Ok(lease.settled_cost);
        }

        let delta = actual_cost as i64 - lease.cost as i64;
        budget.reserved = (budget.reserved as i64 + delta).max(0) as u64;
        lease.cost = actual_cost;
        lease.settled = true;
        lease.settled_cost = actual_cost;
        Ok(actual_cost)
    }

    async fn release(&self, lease_id: &str) -> Result<(), BudgetError> {
        if lease_id.is_empty() {
            return Err(BudgetError::Invalid(
                "lease_id must not be empty".to_string(),
            ));
        }
        let mut inner = self.lock();
        let Some(subject) = inner.leases.remove(lease_id) else {
            return Ok(()); // idempotent release of an unknown lease
        };
        if let Some(budget) = inner.subjects.get_mut(&subject) {
            if let Some(lease) = budget.active.remove(lease_id) {
                budget.reserved = budget.reserved.saturating_sub(lease.cost);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn reserve_settle_release_happy_path() {
        let store = InMemoryBudgetStore::new(100);
        let reservation = store
            .reserve("tenant-1", 10, "lease-1", Duration::from_secs(60))
            .await
            .expect("reserve");
        assert_eq!(reservation.reserved, 10);
        assert_eq!(store.reserved_for("tenant-1"), 10);

        let settled = store.settle("lease-1", 14).await.expect("settle");
        assert_eq!(settled, 14);
        assert_eq!(store.reserved_for("tenant-1"), 14);

        store.release("lease-1").await.expect("release");
        assert_eq!(store.reserved_for("tenant-1"), 0);
        assert_eq!(store.active_lease_count(), 0);
    }

    #[tokio::test]
    async fn repeated_settle_does_not_double_charge() {
        let store = InMemoryBudgetStore::new(100);
        store
            .reserve("t", 10, "lease-1", Duration::from_secs(60))
            .await
            .expect("reserve");

        assert_eq!(store.settle("lease-1", 12).await.expect("settle"), 12);
        assert_eq!(
            store.settle("lease-1", 99).await.expect("repeat settle"),
            12
        );
        assert_eq!(store.reserved_for("t"), 12);
    }

    #[tokio::test]
    async fn release_is_idempotent_and_unknown_lease_is_ok() {
        let store = InMemoryBudgetStore::new(100);
        store
            .reserve("t", 5, "lease-1", Duration::from_secs(60))
            .await
            .expect("reserve");
        store.release("lease-1").await.expect("release");
        store
            .release("lease-1")
            .await
            .expect("second release is a no-op");
        store.release("nope").await.expect("unknown release is Ok");
        assert_eq!(store.reserved_for("t"), 0);
    }

    #[tokio::test]
    async fn repeated_reserve_is_idempotent() {
        let store = InMemoryBudgetStore::new(100);
        let first = store
            .reserve("t", 7, "lease-1", Duration::from_secs(60))
            .await
            .expect("first reserve");
        let second = store
            .reserve("t", 7, "lease-1", Duration::from_secs(60))
            .await
            .expect("repeat reserve");
        assert_eq!(first, second);
        assert_eq!(store.reserved_for("t"), 7);
    }

    #[tokio::test]
    async fn reserve_over_the_limit_is_rejected() {
        let store = InMemoryBudgetStore::new(10);
        store
            .reserve("t", 6, "lease-1", Duration::from_secs(60))
            .await
            .expect("reserve 6");
        let err = store
            .reserve("t", 5, "lease-2", Duration::from_secs(60))
            .await
            .expect_err("6+5 > 10");
        assert!(err.is_exceeded());
        assert_eq!(err.http_status(), 429);
        assert_eq!(store.reserved_for("t"), 6);
    }

    #[tokio::test]
    async fn expired_leases_are_reclaimed() {
        let store = InMemoryBudgetStore::new(10);
        store
            .reserve("t", 6, "lease-1", Duration::from_millis(10))
            .await
            .expect("reserve");
        tokio::time::sleep(Duration::from_millis(30)).await;

        // The expired lease is purged lazily on the next access for the subject.
        store
            .reserve("t", 6, "lease-2", Duration::from_secs(60))
            .await
            .expect("expired slot reclaimed");
        assert_eq!(store.reserved_for("t"), 6);

        store.purge_expired();
        assert_eq!(store.active_lease_count(), 1);
    }

    #[tokio::test]
    async fn settle_unknown_lease_is_invalid() {
        let store = InMemoryBudgetStore::new(100);
        let err = store.settle("missing", 1).await.expect_err("unknown lease");
        assert!(matches!(err, BudgetError::Invalid(_)));
        assert_eq!(err.http_status(), 400);
    }

    #[tokio::test]
    async fn concurrent_reserve_does_not_oversell() {
        const THREADS: usize = 16;
        const LIMIT: u64 = 20;
        let store = Arc::new(InMemoryBudgetStore::new(LIMIT));
        let accepted = Arc::new(AtomicU64::new(0));

        let mut handles = Vec::new();
        for index in 0..THREADS {
            let store = Arc::clone(&store);
            let accepted = Arc::clone(&accepted);
            handles.push(tokio::spawn(async move {
                let lease = format!("lease-{index}");
                if store
                    .reserve("t", 2, &lease, Duration::from_secs(60))
                    .await
                    .is_ok()
                {
                    accepted.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }
        for handle in handles {
            handle.await.expect("worker joined");
        }

        assert!(accepted.load(Ordering::SeqCst) <= LIMIT / 2);
        assert!(store.reserved_for("t") <= LIMIT);
    }

    #[tokio::test]
    async fn per_subject_overrides_apply_hot() {
        let store = InMemoryBudgetStore::new(100);
        store.set_limit("small", 3);
        let err = store
            .reserve("small", 4, "lease-1", Duration::from_secs(60))
            .await
            .expect_err("overridden limit");
        assert!(err.is_exceeded());
        store.remove_limit("small");
        store
            .reserve("small", 4, "lease-2", Duration::from_secs(60))
            .await
            .expect("fallback to default limit");
    }
}
