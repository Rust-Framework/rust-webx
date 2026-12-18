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
    redis.call('HMSET', lease_key, 'subject', subject_arg, 'cost', ask, 'settled', 0)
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
}
