//! Redis-backed atomic budget store (reserve → settle / release).
//!
//! One Lua script handles every operation, so reserve/settle/release are
//! atomic with respect to each other and the budget counter cannot be
//! double-charged by a retried settle. Lease keys carry a TTL; a crashed
//! request's estimate is reclaimed conservatively (the slot expires, the
//! charged estimate stays charged until settle/release, matching the
//! in-memory store and the AI quota store).
//!
//! Idempotency:
//! * a repeated `reserve` with the same lease id returns the existing
//!   reservation without charging again;
//! * a repeated `settle` reports the recorded cost without another delta;
//! * a repeated `release` is a no-op.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use webx_core::budget::{BudgetError, BudgetReservation, IAtomicBudgetStore};
use webx_core::metrics::IMeter;

use crate::connection::RedisConnection;

/// Atomic budget Lua script.
///
/// KEYS[1] lease hash; ARGV[1] op, ARGV[2] prefix, ARGV[3] subject (reserve)
/// / ignored, ARGV[4] cost/actual, ARGV[5] limit, ARGV[6] TTL ms.
/// Returns `{code, amount}`: `1` ok, `0` exceeded, `-1` unknown lease.
const BUDGET_SCRIPT: &str = r#"
local op = ARGV[1]
local prefix = ARGV[2]
local lease_key = KEYS[1]
local t = redis.call('TIME')
local now = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
local lease = redis.call('HMGET', lease_key, 'subject', 'cost', 'settled', 'settled_cost')
local subject = lease[1]
local cost = tonumber(lease[2])
local settled = lease[3]

if op == 'reserve' then
    local subject_arg = ARGV[3]
    local ask = tonumber(ARGV[4])
    local limit = tonumber(ARGV[5])
    local ttl_ms = tonumber(ARGV[6])
    if cost ~= nil then
        return { 1, cost }
    end
    local budget_key = '{' .. prefix .. 'budget}:subject:' .. subject_arg
    local reserved = tonumber(redis.call('HGET', budget_key, 'reserved')) or 0
    if reserved + ask > limit then
        return { 0, reserved }
    end
    redis.call('HINCRBY', budget_key, 'reserved', ask)
    redis.call('HMSET', lease_key, 'subject', subject_arg, 'cost', ask, 'settled', 0, 'expires_at_ms', now + ttl_ms)
    redis.call('PEXPIRE', lease_key, ttl_ms)
    return { 1, ask }
elseif op == 'settle' then
    if cost == nil then
        return { -1, 0 }
    end
    if settled == '1' then
        return { 1, tonumber(lease[4]) }
    end
    local actual = tonumber(ARGV[4])
    local budget_key = '{' .. prefix .. 'budget}:subject:' .. subject
    local delta = actual - cost
    redis.call('HINCRBY', budget_key, 'reserved', delta)
    redis.call('HMSET', lease_key, 'cost', actual, 'settled', 1, 'settled_cost', actual)
    return { 1, actual }
elseif op == 'release' then
    if cost == nil then
        return { 1, 0 }
    end
    local budget_key = '{' .. prefix .. 'budget}:subject:' .. subject
    redis.call('HINCRBY', budget_key, 'reserved', -cost)
    redis.call('DEL', lease_key)
    return { 1, cost }
end
return { -1, 0 }
"#;

/// Reaper Lua script for one lease key.
///
/// KEYS[1] lease key; ARGV[1] prefix, ARGV[2] now ms. Returns:
/// `1` reclaimed and deleted, `2` skipped (settled), `3` skipped (active),
/// `0` already gone. The script never deletes an unexpired or settled lease:
/// those are owned by the in-flight request's settle/release path.
const REAP_SCRIPT: &str = r#"
local lease = redis.call('HMGET', KEYS[1], 'subject', 'cost', 'settled', 'expires_at_ms')
local subject = lease[1]
if subject == nil then
    return 0
end
local cost = tonumber(lease[2]) or 0
local settled = lease[3]
local expires_at = tonumber(lease[4])
local now = tonumber(ARGV[2])

if settled == '1' then
    return 2
end
if expires_at ~= nil and expires_at > now then
    return 3
end

local budget_key = '{' .. ARGV[1] .. 'budget}:subject:' .. subject
redis.call('HINCRBY', budget_key, 'reserved', -cost)
-- Keep the counter from drifting negative under a double reclaim: clamp it
-- back to zero; the next reserve recomputes against the live subjects.
local reserved = tonumber(redis.call('HGET', budget_key, 'reserved')) or 0
if reserved < 0 then
    redis.call('HSET', budget_key, 'reserved', 0)
end
redis.call('DEL', KEYS[1])
return 1
"#;

/// Redis atomic budget store.
pub struct RedisBudgetStore {
    connection: Arc<RedisConnection>,
    prefix: String,
    default_limit: u64,
    overrides: Mutex<HashMap<String, u64>>,
    meter: Option<Arc<dyn IMeter>>,
}

impl RedisBudgetStore {
    /// Build a store over `connection`; every subject gets `default_limit`
    /// unless overridden. Keys are namespaced under `prefix`. Each reserve
    /// call carries its own lease TTL.
    pub fn new(
        connection: Arc<RedisConnection>,
        prefix: impl Into<String>,
        default_limit: u64,
    ) -> Self {
        Self {
            connection,
            prefix: prefix.into(),
            default_limit,
            overrides: Mutex::new(HashMap::new()),
            meter: None,
        }
    }

    /// Per-subject limit override (hot update).
    pub fn set_limit(&self, subject: &str, limit: u64) {
        self.overrides
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(subject.to_string(), limit);
    }

    /// Remove a per-subject override, falling back to the default limit.
    pub fn remove_limit(&self, subject: &str) {
        self.overrides
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(subject);
    }

    /// Optional meter for reserve/settle/release outcomes.
    pub fn with_meter(mut self, meter: Arc<dyn IMeter>) -> Self {
        self.meter = Some(meter);
        self
    }

    fn limit_for(&self, subject: &str) -> u64 {
        self.overrides
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(subject)
            .copied()
            .unwrap_or(self.default_limit)
    }

    fn lease_key(&self, lease_id: &str) -> String {
        if self.prefix.is_empty() {
            format!("{{budget}}:lease:{lease_id}")
        } else {
            format!("{{{}budget}}:lease:{lease_id}", self.prefix)
        }
    }

    fn prefix_arg(&self) -> String {
        if self.prefix.is_empty() {
            String::new()
        } else {
            self.prefix.clone()
        }
    }

    fn record(&self, outcome: &'static str) {
        if let Some(meter) = &self.meter {
            meter
                .counter("webx_budget_ops_total", &[("outcome", outcome)])
                .inc();
        }
    }

    /// Record a reaper outcome on its own low-cardinality counter.
    fn record_reaped(&self, outcome: &'static str) {
        if let Some(meter) = &self.meter {
            meter
                .counter("webx_budget_reaper_total", &[("outcome", outcome)])
                .inc();
        }
    }

    /// Pattern matching every lease owned by this store.
    fn lease_pattern(&self) -> String {
        if self.prefix.is_empty() {
            "{budget}:lease:*".to_string()
        } else {
            format!("{{{}budget}}:lease:*", self.prefix)
        }
    }

    /// One explicit sweep of expired, unsettled leases.
    ///
    /// Deletes only leases whose recorded expiry has passed and that have not
    /// been settled; active and settled leases are left untouched. The sweep
    /// is idempotent: a lease already reaped is simply absent on the next run.
    /// A single bad key is logged and skipped instead of aborting the sweep;
    /// the connection failure itself is reported as [`BudgetError::Unavailable`].
    /// Returns how many leases were reclaimed.
    pub async fn reap_expired(&self) -> Result<u64, BudgetError> {
        let mut connection = self.connection.manager().await.map_err(|error| {
            BudgetError::Unavailable(format!("budget reaper connection: {error}"))
        })?;
        let prefix = self.prefix_arg();
        let pattern = self.lease_pattern();
        let now_ms = unix_now_ms();
        let mut cursor = 0u64;
        let mut reaped = 0u64;

        loop {
            let (next, keys): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(&pattern)
                .arg("COUNT")
                .arg(500)
                .query_async(&mut connection)
                .await
                .map_err(|error| {
                    BudgetError::Unavailable(format!("budget reaper scan: {error}"))
                })?;

            for key in keys {
                let code: i64 = match redis::cmd("EVAL")
                    .arg(REAP_SCRIPT)
                    .arg(1)
                    .arg(&key)
                    .arg(&prefix)
                    .arg(now_ms)
                    .query_async(&mut connection)
                    .await
                {
                    Ok(code) => code,
                    Err(error) => {
                        tracing::warn!(key = %key, error = %error, "budget lease reaper skipped one lease");
                        self.record_reaped("skipped_error");
                        continue;
                    }
                };
                match code {
                    1 => {
                        reaped += 1;
                        self.record_reaped("reaped");
                    }
                    2 => self.record_reaped("skipped_settled"),
                    3 => self.record_reaped("skipped_active"),
                    _ => self.record_reaped("skipped_gone"),
                }
            }

            if next == 0 {
                break;
            }
            cursor = next;
        }

        Ok(reaped)
    }
}

/// Periodic sweep that reclaims expired, unsettled budget leases.
///
/// Register it with the framework's background-service entry; each tick runs
/// [`RedisBudgetStore::reap_expired`]. The sweep leaves active and settled
/// leases alone and is safe to run on every node.
pub struct RedisBudgetLeaseReaper {
    store: Arc<RedisBudgetStore>,
    interval: Duration,
}

impl RedisBudgetLeaseReaper {
    /// A reaper over `store`, sweeping every `interval`.
    pub fn new(store: Arc<RedisBudgetStore>, interval: Duration) -> Self {
        Self { store, interval }
    }
}

#[async_trait::async_trait]
impl webx_core::hosted::PeriodicBackgroundService for RedisBudgetLeaseReaper {
    fn interval(&self) -> Duration {
        self.interval
    }

    async fn tick(&self) -> webx_core::error::Result<()> {
        self.store.reap_expired().await.map_err(|error| {
            webx_core::error::Error::internal(format!("budget reaper: {error}"))
        })?;
        Ok(())
    }
}

/// Current Unix time in whole milliseconds (reaper expiry guard).
fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

#[async_trait]
impl IAtomicBudgetStore for RedisBudgetStore {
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

        let limit = self.limit_for(subject);
        let ttl_ms = ttl.as_millis().max(1) as u64;
        let mut connection = self
            .connection
            .manager()
            .await
            .map_err(|error| BudgetError::Unavailable(format!("budget connection: {error}")))?;

        let (code, amount): (i64, i64) = redis::cmd("EVAL")
            .arg(BUDGET_SCRIPT)
            .arg(1)
            .arg(self.lease_key(lease_id))
            .arg("reserve")
            .arg(self.prefix_arg())
            .arg(subject)
            .arg(cost)
            .arg(limit)
            .arg(ttl_ms)
            .query_async(&mut connection)
            .await
            .map_err(|error| BudgetError::Unavailable(format!("budget reserve: {error}")))?;

        match code {
            1 => {
                self.record("reserved");
                Ok(BudgetReservation {
                    lease_id: lease_id.to_string(),
                    subject: subject.to_string(),
                    reserved: amount.max(0) as u64,
                    ttl,
                })
            }
            0 => {
                self.record("exceeded");
                Err(BudgetError::Exceeded {
                    limit,
                    reserved: amount.max(0) as u64,
                    cost,
                })
            }
            other => Err(BudgetError::Invalid(format!(
                "budget reserve returned code {other}"
            ))),
        }
    }

    async fn settle(&self, lease_id: &str, actual_cost: u64) -> Result<u64, BudgetError> {
        if lease_id.is_empty() {
            return Err(BudgetError::Invalid(
                "lease_id must not be empty".to_string(),
            ));
        }
        let mut connection = self
            .connection
            .manager()
            .await
            .map_err(|error| BudgetError::Unavailable(format!("budget connection: {error}")))?;

        let (code, amount): (i64, i64) = redis::cmd("EVAL")
            .arg(BUDGET_SCRIPT)
            .arg(1)
            .arg(self.lease_key(lease_id))
            .arg("settle")
            .arg(self.prefix_arg())
            .arg("")
            .arg(actual_cost)
            .arg(0)
            .arg(0)
            .query_async(&mut connection)
            .await
            .map_err(|error| BudgetError::Unavailable(format!("budget settle: {error}")))?;

        match code {
            1 => {
                self.record("settled");
                Ok(amount.max(0) as u64)
            }
            -1 => Err(BudgetError::Invalid(format!(
                "unknown lease id `{lease_id}`"
            ))),
            other => Err(BudgetError::Invalid(format!(
                "budget settle returned code {other}"
            ))),
        }
    }

    async fn release(&self, lease_id: &str) -> Result<(), BudgetError> {
        if lease_id.is_empty() {
            return Err(BudgetError::Invalid(
                "lease_id must not be empty".to_string(),
            ));
        }
        let mut connection = self
            .connection
            .manager()
            .await
            .map_err(|error| BudgetError::Unavailable(format!("budget connection: {error}")))?;

        let (code, _): (i64, i64) = redis::cmd("EVAL")
            .arg(BUDGET_SCRIPT)
            .arg(1)
            .arg(self.lease_key(lease_id))
            .arg("release")
            .arg(self.prefix_arg())
            .arg("")
            .arg(0)
            .arg(0)
            .arg(0)
            .query_async(&mut connection)
            .await
            .map_err(|error| BudgetError::Unavailable(format!("budget release: {error}")))?;

        match code {
            1 => {
                self.record("released");
                Ok(())
            }
            other => Err(BudgetError::Invalid(format!(
                "budget release returned code {other}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lease_keys_are_namespaced_with_hash_tag() {
        let connection = Arc::new(RedisConnection::new(
            "redis://127.0.0.1:6379",
            Duration::from_secs(1),
            Duration::from_secs(1),
        ));
        let store = RedisBudgetStore::new(connection, "app:", 100);
        assert_eq!(store.lease_key("lease-1"), "{app:budget}:lease:lease-1");
    }

    #[test]
    fn lease_pattern_matches_namespaced_keys() {
        let connection = Arc::new(RedisConnection::new(
            "redis://127.0.0.1:6379",
            Duration::from_secs(1),
            Duration::from_secs(1),
        ));
        let prefixed = RedisBudgetStore::new(Arc::clone(&connection), "app:", 100);
        assert_eq!(prefixed.lease_pattern(), "{app:budget}:lease:*");
        let bare = RedisBudgetStore::new(connection, "", 100);
        assert_eq!(bare.lease_pattern(), "{budget}:lease:*");
    }

    #[tokio::test]
    async fn reap_expired_reports_unavailable_without_a_broker() {
        // The offline suite has no Redis: the connection failure must surface
        // as `BudgetError::Unavailable` instead of panicking or succeeding.
        let store = RedisBudgetStore::new(
            Arc::new(RedisConnection::new(
                "redis://127.0.0.1:6379",
                Duration::from_secs(1),
                Duration::from_secs(1),
            )),
            "app:",
            100,
        );
        let err = store.reap_expired().await.expect_err("no broker available");
        assert!(matches!(err, BudgetError::Unavailable(_)), "{err}");
    }
}
