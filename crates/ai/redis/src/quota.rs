//! Distributed [`IQuotaStore`] over Redis.
//!
//! One Lua script owns reserve → settle / release for every quota dimension, so
//! the check and the charge are atomic and a retried settlement cannot
//! double-charge. Lease keys carry a TTL; a crashed request's estimate stays
//! charged (conservative, never undercharged) while its concurrency slot is
//! reclaimed lazily on the next operation for that key, or explicitly through
//! [`IQuotaAdmin::reclaim_expired`].
//!
//! Keys carry the tenant / API key / model scope in the cluster hash tag so the
//! lease and its counters co-locate on one slot. The hot path resolves limits
//! from an [`IQuotaPolicy`]; the remote/versioned policy cache lives in
//! [`crate::policy`].
//!
//! Failure semantics are explicit: [`QuotaFailureMode::FailClosed`] (default)
//! turns every Redis command failure into [`QuotaError::Unavailable`] (503);
//! [`QuotaFailureMode::FailOpen`] is an opt-in availability escape hatch that
//! bypasses the distributed quota on backend failure — it must be enabled only
//! deliberately.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use webx_ai::{
    IQuotaPolicy, IQuotaStore, QuotaDimension, QuotaError, QuotaKey, QuotaLimits, Reservation,
    ReserveRequest,
};
use webx_core::metrics::IMeter;
use webx_redis::RedisConnection;

use crate::admin::{IQuotaAdmin, QuotaSnapshot};

const MINUTE_SECS: u64 = 60;
const DAY_SECS: u64 = 86_400;

/// Lua script for the whole quota lifecycle.
///
/// ARGV[1] op, ARGV[2] tag, ARGV[3] lease_id, ARGV[4] ask/actual tokens,
/// ARGV[5] ask/actual cost, ARGV[6] ask streams, ARGV[7] TTL ms,
/// ARGV[8..12] limits (requests/minute, tokens/minute, tokens/day, concurrency,
/// budget; `0` = unlimited), ARGV[13..15] tenant/key/model (reserve only).
///
/// Returns `{code, ...}`: `code = 1` ok, `0` exceeded; the remaining integers
/// depend on the operation.
const QUOTA_SCRIPT: &str = r#"
local op = ARGV[1]
local tag = ARGV[2]
local lease_id = ARGV[3]
local now = redis.call('TIME')
local now_sec = tonumber(now[1])
local mb = math.floor(now_sec / 60)
local db = math.floor(now_sec / 86400)

local function lease_key(id) return tag .. ':lease:' .. id end
local function active_key() return tag .. ':active' end

local function reclaim_expired()
  local active = redis.call('SMEMBERS', active_key())
  local reclaimed = 0
  for _, id in ipairs(active) do
    local l = redis.call('HMGET', lease_key(id), 'streams', 'expires_at')
    if l[2] == false then
      redis.call('SREM', active_key(), id)
    elseif tonumber(l[2]) <= now_sec then
      redis.call('SREM', active_key(), id)
      redis.call('INCRBY', tag .. ':conc', -tonumber(l[1] or 0))
      reclaimed = reclaimed + 1
    end
  end
  return reclaimed
end

if op == 'reserve' then
  local lk = lease_key(lease_id)
  local existing = redis.call('HMGET', lk, 'reserved_tokens', 'reserved_cost', 'streams', 'settled')
  if existing[1] ~= false then
    -- Idempotent replay: a repeated reserve with the same lease id does not charge again.
    return { 1, tonumber(existing[1]), tonumber(existing[2]), tonumber(existing[3]), 0 }
  end

  reclaim_expired()

  local ask_tok = tonumber(ARGV[4])
  local ask_cost = tonumber(ARGV[5])
  local ask_streams = tonumber(ARGV[6])
  local ttl_ms = tonumber(ARGV[7])
  local lim_req = tonumber(ARGV[8])
  local lim_tok_min = tonumber(ARGV[9])
  local lim_tok_day = tonumber(ARGV[10])
  local lim_conc = tonumber(ARGV[11])
  local lim_budget = tonumber(ARGV[12])

  local req = tonumber(redis.call('GET', tag .. ':m:req:' .. mb)) or 0
  local tok_min = tonumber(redis.call('GET', tag .. ':m:tok:' .. mb)) or 0
  local tok_day = tonumber(redis.call('GET', tag .. ':d:tok:' .. db)) or 0
  local conc = tonumber(redis.call('GET', tag .. ':conc')) or 0
  local budget = tonumber(redis.call('GET', tag .. ':budget')) or 0

  if lim_req > 0 and req + 1 > lim_req then return { 0, 1, lim_req, req } end
  if lim_tok_min > 0 and tok_min + ask_tok > lim_tok_min then return { 0, 2, lim_tok_min, tok_min } end
  if lim_tok_day > 0 and tok_day + ask_tok > lim_tok_day then return { 0, 3, lim_tok_day, tok_day } end
  if lim_conc > 0 and conc + ask_streams > lim_conc then return { 0, 4, lim_conc, conc } end
  if lim_budget > 0 and budget + ask_cost > lim_budget then return { 0, 5, lim_budget, budget } end

  redis.call('INCR', tag .. ':m:req:' .. mb)
  redis.call('EXPIRE', tag .. ':m:req:' .. mb, 120)
  redis.call('INCRBY', tag .. ':m:tok:' .. mb, ask_tok)
  redis.call('EXPIRE', tag .. ':m:tok:' .. mb, 120)
  redis.call('INCRBY', tag .. ':d:tok:' .. db, ask_tok)
  redis.call('EXPIRE', tag .. ':d:tok:' .. db, 172800)
  if ask_streams > 0 then
    redis.call('INCRBY', tag .. ':conc', ask_streams)
    redis.call('SADD', active_key(), lease_id)
  end
  redis.call('INCRBY', tag .. ':budget', ask_cost)
  redis.call('HMSET', lk, 'tenant', ARGV[13], 'key', ARGV[14], 'model', ARGV[15],
    'reserved_tokens', ask_tok, 'reserved_cost', ask_cost, 'streams', ask_streams,
    'expires_at', now_sec + math.floor(ttl_ms / 1000), 'settled', 0)
  redis.call('PEXPIRE', lk, ttl_ms)
  return { 1, ask_tok, ask_cost, ask_streams, 0 }

elseif op == 'settle' then
  local lk = lease_key(lease_id)
  local l = redis.call('HMGET', lk, 'reserved_tokens', 'reserved_cost', 'streams', 'settled')
  if l[1] == false then return { 1, 0 } end
  if l[4] == '1' then return { 1, tonumber(l[2]) } end
  local actual_tok = tonumber(ARGV[4])
  local actual_cost = tonumber(ARGV[5])
  local reserved_tok = tonumber(l[1])
  local reserved_cost = tonumber(l[2])
  local streams = tonumber(l[3])
  redis.call('INCRBY', tag .. ':m:tok:' .. mb, actual_tok - reserved_tok)
  redis.call('INCRBY', tag .. ':d:tok:' .. db, actual_tok - reserved_tok)
  redis.call('INCRBY', tag .. ':budget', actual_cost - reserved_cost)
  if streams > 0 then
    redis.call('INCRBY', tag .. ':conc', -streams)
    redis.call('SREM', active_key(), lease_id)
  end
  redis.call('HMSET', lk, 'settled', 1, 'actual_tokens', actual_tok, 'actual_cost', actual_cost)
  return { 1, actual_cost }

elseif op == 'release' then
  local lk = lease_key(lease_id)
  local l = redis.call('HMGET', lk, 'reserved_tokens', 'reserved_cost', 'streams')
  if l[1] == false then return { 1, 0 } end
  redis.call('INCRBY', tag .. ':m:tok:' .. mb, -tonumber(l[1]))
  redis.call('INCRBY', tag .. ':d:tok:' .. db, -tonumber(l[1]))
  redis.call('INCRBY', tag .. ':budget', -tonumber(l[2]))
  if tonumber(l[3]) > 0 then
    redis.call('INCRBY', tag .. ':conc', -tonumber(l[3]))
    redis.call('SREM', active_key(), lease_id)
  end
  redis.call('DEL', lk)
  return { 1, 0 }

elseif op == 'reclaim' then
  return { 1, reclaim_expired() }

elseif op == 'snapshot' then
  local active = redis.call('SMEMBERS', active_key())
  return {
    1,
    tonumber(redis.call('GET', tag .. ':m:req:' .. mb)) or 0,
    tonumber(redis.call('GET', tag .. ':m:tok:' .. mb)) or 0,
    tonumber(redis.call('GET', tag .. ':d:tok:' .. db)) or 0,
    tonumber(redis.call('GET', tag .. ':conc')) or 0,
    tonumber(redis.call('GET', tag .. ':budget')) or 0,
    #active
  }
end
return { -1, 0 }
"#;

/// What the store does when Redis is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuotaFailureMode {
    /// Deny on backend failure (default). A Redis outage returns 503 instead
    /// of letting traffic through unmeasured.
    #[default]
    FailClosed,
    /// Allow on backend failure (opt-in). The distributed quota is bypassed
    /// while the backend is down; settle/release best-effort. Enable only
    /// deliberately, where availability outweighs metering.
    FailOpen,
}

/// Redis-backed [`IQuotaStore`].
pub struct RedisQuotaStore {
    connection: Arc<RedisConnection>,
    policy: Arc<dyn IQuotaPolicy>,
    prefix: String,
    failure_mode: QuotaFailureMode,
    meter: Option<Arc<dyn IMeter>>,
}

impl RedisQuotaStore {
    /// Build a store over `connection`; limits come from `policy`.
    ///
    /// `prefix` namespaces every key (for example `"app:"`); it is embedded in
    /// the cluster hash tag alongside the tenant/key/model scope.
    pub fn new(
        connection: Arc<RedisConnection>,
        policy: Arc<dyn IQuotaPolicy>,
        prefix: impl Into<String>,
    ) -> Self {
        Self {
            connection,
            policy,
            prefix: prefix.into(),
            failure_mode: QuotaFailureMode::default(),
            meter: None,
        }
    }

    /// Choose the backend-failure behavior. Defaults to [`QuotaFailureMode::FailClosed`].
    pub fn with_failure_mode(mut self, mode: QuotaFailureMode) -> Self {
        self.failure_mode = mode;
        self
    }

    /// Optional meter for low-cardinality outcome counters.
    pub fn with_meter(mut self, meter: Arc<dyn IMeter>) -> Self {
        self.meter = Some(meter);
        self
    }

    fn tag(&self, key: &QuotaKey) -> String {
        format!(
            "{{{}aiq:{}:{}:{}}}",
            self.prefix, key.tenant_id, key.key_id, key.model
        )
    }

    fn record(&self, outcome: &'static str) {
        if let Some(meter) = &self.meter {
            meter
                .counter("ai_quota_ops_total", &[("outcome", outcome)])
                .inc();
        }
    }

    async fn run_script(
        &self,
        op: &str,
        tag: &str,
        lease_id: &str,
        argv: &[&str],
    ) -> Result<Vec<i64>, QuotaError> {
        let mut connection = self
            .connection
            .manager()
            .await
            .map_err(|error| QuotaError::Unavailable(format!("quota connection: {error}")))?;
        let mut cmd = redis::cmd("EVAL");
        cmd.arg(QUOTA_SCRIPT).arg(0).arg(op).arg(tag).arg(lease_id);
        for arg in argv {
            cmd.arg(*arg);
        }
        cmd.query_async::<Vec<i64>>(&mut connection)
            .await
            .map_err(|error| QuotaError::Unavailable(format!("quota {op}: {error}")))
    }

    fn limits_to_argv(limits: &QuotaLimits) -> [u64; 5] {
        [
            limits.requests_per_minute.unwrap_or(0),
            limits.tokens_per_minute.unwrap_or(0),
            limits.tokens_per_day.unwrap_or(0),
            limits.concurrent_streams.map(u64::from).unwrap_or(0),
            limits.budget_micros.unwrap_or(0),
        ]
    }

    fn exceeded(dimension_code: i64, limit: i64, _used: i64) -> QuotaError {
        let dimension = match dimension_code {
            1 => QuotaDimension::RequestsPerMinute,
            2 => QuotaDimension::TokensPerMinute,
            3 => QuotaDimension::TokensPerDay,
            4 => QuotaDimension::ConcurrentStreams,
            _ => QuotaDimension::Budget,
        };
        let retry_after = match dimension {
            QuotaDimension::RequestsPerMinute | QuotaDimension::TokensPerMinute => {
                Some(minute_retry_after())
            }
            QuotaDimension::TokensPerDay => Some(day_retry_after()),
            _ => None,
        };
        QuotaError::Exceeded {
            dimension,
            limit: limit.max(0) as u64,
            retry_after,
        }
    }
}

#[async_trait]
impl IQuotaStore for RedisQuotaStore {
    async fn reserve(&self, request: ReserveRequest) -> Result<Reservation, QuotaError> {
        let limits = self.policy.limits_for(&request.key);
        let lease_id = uuid::Uuid::new_v4().to_string();
        let tag = self.tag(&request.key);
        let ttl_ms = request
            .lease_ttl
            .unwrap_or(webx_ai::quota::DEFAULT_LEASE_TTL)
            .as_millis()
            .max(1) as u64;
        let lim = Self::limits_to_argv(&limits);
        let tokens = request.estimated_tokens.to_string();
        let cost = request.estimated_cost_micros.to_string();
        let streams = request.streams.to_string();
        let ttl = ttl_ms.to_string();
        let l0 = lim[0].to_string();
        let l1 = lim[1].to_string();
        let l2 = lim[2].to_string();
        let l3 = lim[3].to_string();
        let l4 = lim[4].to_string();
        let argv: [&str; 12] = [
            &tokens,
            &cost,
            &streams,
            &ttl,
            &l0,
            &l1,
            &l2,
            &l3,
            &l4,
            request.key.tenant_id.as_str(),
            request.key.key_id.as_str(),
            request.key.model.as_str(),
        ];

        match self.run_script("reserve", &tag, &lease_id, &argv).await {
            Ok(result) => {
                if result.first() == Some(&1) {
                    self.record("reserved");
                    Ok(Reservation {
                        lease_id,
                        key: request.key,
                        reserved_tokens: result.get(1).copied().unwrap_or(0) as u64,
                        reserved_cost_micros: result.get(2).copied().unwrap_or(0) as u64,
                        concurrency_streams: result.get(3).copied().unwrap_or(0) as u32,
                        lease_ttl: request
                            .lease_ttl
                            .unwrap_or(webx_ai::quota::DEFAULT_LEASE_TTL),
                    })
                } else {
                    self.record("exceeded");
                    Err(Self::exceeded(
                        result.get(1).copied().unwrap_or(0),
                        result.get(2).copied().unwrap_or(0),
                        result.get(3).copied().unwrap_or(0),
                    ))
                }
            }
            Err(error) => match self.failure_mode {
                QuotaFailureMode::FailClosed => {
                    self.record("unavailable");
                    Err(error)
                }
                QuotaFailureMode::FailOpen => {
                    self.record("fail_open");
                    // Bypass the distributed quota while the backend is down.
                    Ok(Reservation {
                        lease_id,
                        key: request.key,
                        reserved_tokens: request.estimated_tokens,
                        reserved_cost_micros: request.estimated_cost_micros,
                        concurrency_streams: request.streams,
                        lease_ttl: request
                            .lease_ttl
                            .unwrap_or(webx_ai::quota::DEFAULT_LEASE_TTL),
                    })
                }
            },
        }
    }

    async fn settle(
        &self,
        reservation: Reservation,
        usage: webx_ai::Usage,
        cost_micros: u64,
    ) -> Result<(), QuotaError> {
        let tag = self.tag(&reservation.key);
        let tokens = usage.total_tokens().to_string();
        let cost = cost_micros.to_string();
        let argv: [&str; 12] = [
            &tokens, &cost, "0", "0", "0", "0", "0", "0", "0", "", "", "",
        ];
        match self
            .run_script("settle", &tag, &reservation.lease_id, &argv)
            .await
        {
            Ok(_) => self.record("settled"),
            Err(error) => match self.failure_mode {
                QuotaFailureMode::FailClosed => {
                    self.record("unavailable");
                    return Err(error);
                }
                QuotaFailureMode::FailOpen => self.record("fail_open"),
            },
        }
        Ok(())
    }

    async fn release(&self, reservation: Reservation) -> Result<(), QuotaError> {
        let tag = self.tag(&reservation.key);
        let argv: [&str; 12] = ["0", "0", "0", "0", "0", "0", "0", "0", "0", "", "", ""];
        match self
            .run_script("release", &tag, &reservation.lease_id, &argv)
            .await
        {
            Ok(_) => self.record("released"),
            Err(error) => match self.failure_mode {
                QuotaFailureMode::FailClosed => {
                    self.record("unavailable");
                    return Err(error);
                }
                QuotaFailureMode::FailOpen => self.record("fail_open"),
            },
        }
        Ok(())
    }
}

#[async_trait]
impl IQuotaAdmin for RedisQuotaStore {
    async fn reclaim_expired(&self, key: &QuotaKey) -> Result<usize, QuotaError> {
        let tag = self.tag(key);
        let result = self.run_script("reclaim", &tag, "", &[]).await?;
        Ok(result.get(1).copied().unwrap_or(0).max(0) as usize)
    }

    async fn snapshot(&self, key: &QuotaKey) -> Result<QuotaSnapshot, QuotaError> {
        let tag = self.tag(key);
        let result = self.run_script("snapshot", &tag, "", &[]).await?;
        Ok(QuotaSnapshot {
            minute_requests: result.get(1).copied().unwrap_or(0).max(0) as u64,
            minute_tokens: result.get(2).copied().unwrap_or(0).max(0) as u64,
            day_tokens: result.get(3).copied().unwrap_or(0).max(0) as u64,
            concurrency: result.get(4).copied().unwrap_or(0).max(0) as u32,
            spent_micros: result.get(5).copied().unwrap_or(0).max(0) as u64,
            active_leases: result.get(6).copied().unwrap_or(0).max(0) as u32,
        })
    }
}

fn minute_retry_after() -> Duration {
    let elapsed = unix_secs() % MINUTE_SECS;
    Duration::from_secs(MINUTE_SECS.saturating_sub(elapsed).max(1))
}

fn day_retry_after() -> Duration {
    let elapsed = unix_secs() % DAY_SECS;
    Duration::from_secs(DAY_SECS.saturating_sub(elapsed).max(1))
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_embeds_tenant_key_model_in_hash_tag() {
        let store = RedisQuotaStore::new(
            Arc::new(RedisConnection::new(
                "redis://127.0.0.1:6379",
                Duration::from_secs(1),
                Duration::from_secs(1),
            )),
            Arc::new(webx_ai::StaticQuotaPolicy::default()),
            "app:",
        );
        let key = QuotaKey::new("tenant-1", "key-1", "fast");
        assert_eq!(store.tag(&key), "{app:aiq:tenant-1:key-1:fast}");
    }

    #[test]
    fn failure_mode_defaults_to_closed() {
        assert_eq!(QuotaFailureMode::default(), QuotaFailureMode::FailClosed);
    }

    #[test]
    fn limits_argv_zero_means_unlimited() {
        let argv = RedisQuotaStore::limits_to_argv(&QuotaLimits::unlimited());
        assert_eq!(argv, [0, 0, 0, 0, 0]);
        let limited = QuotaLimits::default()
            .requests_per_minute(10)
            .concurrent_streams(3);
        assert_eq!(RedisQuotaStore::limits_to_argv(&limited), [10, 0, 0, 3, 0]);
    }
}
