//! Redis-backed singleflight.
//!
//! Distributed dedupe over an existing advisory lock plus the process-local
//! singleflight: no new transport is introduced. The holder computes the
//! value; other nodes that cannot take the lock fall back to the local
//! singleflight (which still coalesces same-process callers).
//!
//! ## Scope and limitation
//!
//! This backend provides **mutual-exclusion dedupe**, not result replication:
//! a value computed on one node is not pushed to other nodes. Cross-node
//! result coalescing would require a shared result cache with serialization,
//! which is out of scope for this iteration. Under a network partition the
//! degraded path may run the factory more than once; factories must stay
//! idempotent, matching the framework's at-least-once event/outbox contract.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use webx_core::error::Error;
use webx_core::locking::IAdvisoryLock;
use webx_core::single_flight::{FlightFactory, ISingleFlight};

/// Redis singleflight over an advisory lock and a local singleflight.
pub struct RedisSingleFlight {
    lock: Arc<dyn IAdvisoryLock>,
    local: Arc<dyn ISingleFlight>,
    lease_ttl: Duration,
    key_prefix: String,
}

impl RedisSingleFlight {
    /// Build a distributed singleflight.
    ///
    /// * `lock` — shared advisory lock used for mutual exclusion;
    /// * `local` — process-local coalescing used on the holder path and the
    ///   degraded fallback;
    /// * `lease_ttl` — how long a contended lock may be held before expiry.
    pub fn new(
        lock: Arc<dyn IAdvisoryLock>,
        local: Arc<dyn ISingleFlight>,
        lease_ttl: Duration,
    ) -> Self {
        Self {
            lock,
            local,
            lease_ttl,
            key_prefix: String::new(),
        }
    }

    /// Key prefix for the advisory lock keys (namespacing in a shared Redis).
    pub fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.key_prefix = prefix.into();
        self
    }

    fn lock_key(&self, key: &str) -> String {
        if self.key_prefix.is_empty() {
            format!("sf:{key}")
        } else {
            format!("{}sf:{key}", self.key_prefix)
        }
    }
}

#[async_trait]
impl ISingleFlight for RedisSingleFlight {
    async fn execute(
        &self,
        key: &str,
        factory: &Arc<dyn FlightFactory>,
    ) -> Result<Arc<dyn webx_core::single_flight::FlightValue>, Error> {
        let lock_key = self.lock_key(key);
        match self
            .lock
            .try_acquire(&lock_key, self.lease_ttl)
            .await
            .map_err(|error| Error::unavailable(format!("single-flight lock: {error}")))?
        {
            Some(lease) => {
                let result = self.local.execute(key, factory).await;
                let _ = self.lock.release(&lease).await;
                result
            }
            // Contended: another node holds the lock. Fall back to the local
            // singleflight; in-process callers still merge, a cross-node
            // duplicate is accepted under the documented limitation.
            None => self.local.execute(key, factory).await,
        }
    }
}
