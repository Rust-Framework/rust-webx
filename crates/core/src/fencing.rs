//! Fenced lease / leadership lock port.
//!
//! A plain advisory lock can release its holder after a GC pause, clock jump,
//! or network partition; the holder then keeps writing while another node has
//! acquired the same lock. A [`FencedLease`] carries a **monotonically
//! increasing fencing token** so the backend can reject writes that arrive from
//! a stale holder: conditional writes compare the token (`WHERE fencing <
//! :token`) and drop older ones.
//!
//! This is a *new* port; the existing [`crate::locking::IAdvisoryLock`] stays
//! untouched. A fenced lease is valid only while its token matches the backend
//! holder; once the lease is lost, continuing to write is unsafe and callers
//! must stop.
//!
//! ## Safety contract
//!
//! * [`IFencedLock::acquire`] returns `None` when the key is held by another
//!   non-expired holder.
//! * [`IFencedLock::renew`] fails when the lease expired or was taken over; the
//!   holder must treat a `false` result as "lease lost" and stop touching the
//!   protected resource.
//! * [`IFencedLock::release`] only succeeds when the token still matches; an
//!   expired/taken-over lease cannot release the new holder's lock.
//! * The fencing token strictly increases per key across acquisitions, even
//!   after an expired lease is taken over.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;

/// A held fenced lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FencedLease {
    /// Resource the lock guards.
    pub key: String,
    /// Holder identity (instance / process / worker id).
    pub owner: String,
    /// Opaque backend token; renew/release match on it.
    pub token: String,
    /// Monotonic fencing token for this key; larger than every previous lease
    /// on the same key.
    pub fencing: u64,
    /// Lease lifetime used at acquire/renew time.
    pub ttl: Duration,
}

/// Fenced lock port.
///
/// Implementations must be safe to share across tasks. The port is additive:
/// existing advisory-lock consumers do not depend on it.
#[async_trait]
pub trait IFencedLock: Send + Sync + 'static {
    /// Try to acquire `key` for `owner` with `ttl`.
    ///
    /// Returns `None` when another non-expired holder owns it. On success the
    /// lease's fencing token is greater than every previous one for the key.
    async fn acquire(
        &self,
        key: &str,
        owner: &str,
        ttl: Duration,
    ) -> Result<Option<FencedLease>, crate::error::Error>;

    /// Extend the lease. Returns `false` when the lease expired or was taken
    /// over; the holder must then stop.
    async fn renew(&self, lease: &FencedLease) -> Result<bool, crate::error::Error>;

    /// Release the lease. Returns `false` when the token no longer matches
    /// (expired or taken over), so a stale holder cannot free the new owner.
    async fn release(&self, lease: &FencedLease) -> Result<bool, crate::error::Error>;
}

struct Entry {
    token: String,
    fencing: u64,
    expires_at: Instant,
}

struct Inner {
    entries: HashMap<String, Entry>,
    /// Monotonic fencing counter per key, kept across release/expiry so a
    /// reacquire never reuses a token a stale holder might still present.
    fencing: HashMap<String, u64>,
}

/// Process-local fenced lock.
///
/// Used for tests and single-node deployments; the Redis adapter implements
/// the same port for multi-instance coordination.
pub struct InMemoryFencedLock {
    inner: Mutex<Inner>,
}

impl Default for InMemoryFencedLock {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryFencedLock {
    /// An empty process-local lock.
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                entries: HashMap::new(),
                fencing: HashMap::new(),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl IFencedLock for InMemoryFencedLock {
    async fn acquire(
        &self,
        key: &str,
        owner: &str,
        ttl: Duration,
    ) -> Result<Option<FencedLease>, crate::error::Error> {
        if key.is_empty() {
            return Err(crate::error::Error::validation(
                "fencing key must not be empty",
            ));
        }
        if owner.is_empty() {
            return Err(crate::error::Error::validation(
                "fencing owner must not be empty",
            ));
        }
        if ttl.is_zero() {
            return Err(crate::error::Error::validation(
                "lease ttl must be positive",
            ));
        }

        let now = Instant::now();
        let mut inner = self.lock();

        match inner.entries.get(key) {
            Some(entry) if entry.expires_at > now => Ok(None),
            _ => {
                let previous = inner.entries.remove(key);
                let previous_fencing = previous
                    .map(|e| e.fencing)
                    .unwrap_or_else(|| inner.fencing.get(key).copied().unwrap_or(0));
                let fencing = previous_fencing + 1;
                inner.fencing.insert(key.to_string(), fencing);
                let token = uuid_token();
                inner.entries.insert(
                    key.to_string(),
                    Entry {
                        token: token.clone(),
                        fencing,
                        expires_at: now + ttl,
                    },
                );
                Ok(Some(FencedLease {
                    key: key.to_string(),
                    owner: owner.to_string(),
                    token,
                    fencing,
                    ttl,
                }))
            }
        }
    }

    async fn renew(&self, lease: &FencedLease) -> Result<bool, crate::error::Error> {
        let now = Instant::now();
        let mut inner = self.lock();
        let Some(entry) = inner.entries.get_mut(&lease.key) else {
            return Ok(false);
        };
        if entry.token != lease.token || entry.expires_at <= now {
            return Ok(false);
        }
        entry.expires_at = now + lease.ttl;
        Ok(true)
    }

    async fn release(&self, lease: &FencedLease) -> Result<bool, crate::error::Error> {
        let mut inner = self.lock();
        let Some(entry) = inner.entries.get(&lease.key) else {
            return Ok(false);
        };
        if entry.token != lease.token {
            return Ok(false);
        }
        inner.entries.remove(&lease.key);
        Ok(true)
    }
}

/// Process-wide lease id counter, mixed with nanoseconds since the epoch so a
/// token is unique per lease without pulling in a uuid dependency.
static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Opaque per-lease token: renew/release match on it. Uniqueness within the
/// process comes from the counter; the time component keeps restarts from
/// reusing a recently live token shape.
fn uuid_token() -> String {
    let seq = TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("{nanos:016x}-{seq:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn second_acquire_is_denied_while_held() {
        let lock = InMemoryFencedLock::new();
        let first = lock
            .acquire("queue", "node-a", Duration::from_secs(60))
            .await
            .expect("acquire")
            .expect("first wins");
        let second = lock
            .acquire("queue", "node-b", Duration::from_secs(60))
            .await
            .expect("acquire");
        assert!(second.is_none());
        assert_eq!(first.fencing, 1);
    }

    #[tokio::test]
    async fn fencing_increases_monotonically_across_takeover() {
        let lock = InMemoryFencedLock::new();
        let first = lock
            .acquire("queue", "node-a", Duration::from_millis(20))
            .await
            .expect("acquire")
            .expect("first wins");
        assert_eq!(first.fencing, 1);
        tokio::time::sleep(Duration::from_millis(40)).await;

        let second = lock
            .acquire("queue", "node-b", Duration::from_secs(60))
            .await
            .expect("expired lease taken over")
            .expect("second wins");
        assert!(second.fencing > first.fencing);
        assert_eq!(second.fencing, 2);
    }

    #[tokio::test]
    async fn renew_only_works_for_the_holder() {
        let lock = InMemoryFencedLock::new();
        let lease = lock
            .acquire("queue", "node-a", Duration::from_millis(20))
            .await
            .expect("acquire")
            .expect("holder");
        assert!(lock.renew(&lease).await.expect("renew"));

        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(!lock.renew(&lease).await.expect("expired renew fails"));
    }

    #[tokio::test]
    async fn stale_holder_cannot_release_new_owner() {
        let lock = InMemoryFencedLock::new();
        let old = lock
            .acquire("queue", "node-a", Duration::from_millis(20))
            .await
            .expect("acquire")
            .expect("old holder");
        tokio::time::sleep(Duration::from_millis(40)).await;
        let new = lock
            .acquire("queue", "node-b", Duration::from_secs(60))
            .await
            .expect("takeover")
            .expect("new holder");

        assert!(!lock.release(&old).await.expect("stale release fails"));
        assert!(lock.release(&new).await.expect("new owner releases"));
    }

    #[tokio::test]
    async fn release_then_reacquire_keeps_fencing_monotonic() {
        let lock = InMemoryFencedLock::new();
        let first = lock
            .acquire("queue", "node-a", Duration::from_secs(60))
            .await
            .expect("acquire")
            .expect("holder");
        assert!(lock.release(&first).await.expect("release"));
        let second = lock
            .acquire("queue", "node-b", Duration::from_secs(60))
            .await
            .expect("reacquire")
            .expect("holder");
        assert!(second.fencing > first.fencing);
    }
}
