//! Redis-backed distributed rate limiter.
//!
//! Implements the core cost-aware ports over the shared [`RedisConnection`]:
//!
//! * **Token bucket** — refills `rate_per_sec` tokens up to `burst`; one Lua
//!   script atomically drains `cost` tokens.
//! * **Sliding window** — at most `burst` admissions inside `window`; members
//!   are pruned by score before counting.
//!
//! Time comes from Redis `TIME` inside the script, not the caller's clock, so
//! node clock drift cannot widen or narrow a window. Keys carry a hash tag
//! (`{...}`) so bucket/window keys for one subject land on the same cluster
//! slot.
//!
//! Backend failures follow the configured [`RateLimitFailureMode`]:
//! * `FailClosed` — deny on error (quota protection wins);
//! * `FailOpen` — allow on error (availability wins);
//! * `DegradeLocal` — fall back to an optional process-local limiter; a
//!   missing fallback degrades to fail-closed.
//!
//! Metrics use fixed labels only (`outcome`), so the series count stays bounded
//! regardless of how many subjects exist.

use std::sync::Arc;

use async_trait::async_trait;
use webx_core::error::Error;
use webx_core::metrics::IMeter;
use webx_core::rate_limit::{
    ICostRateLimiter, IRateLimitRuleSource, IRateLimiter, RateLimitAlgorithm, RateLimitDecision,
    RateLimitFailureMode, RateLimitQuotaDecision,
};

use crate::connection::{transport_error, RedisConnection};

/// Token-bucket Lua script.
///
/// KEYS[1] bucket key; ARGV[1] rate/sec, ARGV[2] burst, ARGV[3] cost,
/// ARGV[4] TTL ms. Returns `{allowed(0/1), remaining, burst}`.
const BUCKET_SCRIPT: &str = r#"
local key = KEYS[1]
local rate = tonumber(ARGV[1])
local burst = tonumber(ARGV[2])
local cost = tonumber(ARGV[3])
local ttl_ms = tonumber(ARGV[4])
local t = redis.call('TIME')
local now = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
local bucket = redis.call('HMGET', key, 'tokens', 'last')
local tokens = tonumber(bucket[1])
if tokens == nil then tokens = burst end
local last = tonumber(bucket[2])
if last == nil then last = now end
local elapsed = now - last
if elapsed < 0 then elapsed = 0 end
tokens = math.min(burst, tokens + elapsed * rate / 1000)
local allowed = 0
if tokens >= cost then
    allowed = 1
    tokens = tokens - cost
end
redis.call('HMSET', key, 'tokens', tokens, 'last', now)
redis.call('PEXPIRE', key, ttl_ms)
local remaining = math.max(0, math.floor(tokens))
return { allowed, remaining, burst }
"#;

/// Sliding-window Lua script.
///
/// KEYS[1] window key; ARGV[1] window ms, ARGV[2] max, ARGV[3] cost.
/// Returns `{allowed(0/1), remaining, max}`.
const WINDOW_SCRIPT: &str = r#"
local key = KEYS[1]
local window_ms = tonumber(ARGV[1])
local max = tonumber(ARGV[2])
local cost = tonumber(ARGV[3])
local t = redis.call('TIME')
local now = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
redis.call('ZREMRANGEBYSCORE', key, 0, now - window_ms)
local count = tonumber(redis.call('ZCARD', key))
local allowed = 0
if count + cost <= max then
    allowed = 1
    for i = 1, cost do
        redis.call('ZADD', key, now, now .. ':' .. i)
    end
end
redis.call('PEXPIRE', key, window_ms)
local remaining = math.max(0, max - count)
return { allowed, remaining, max }
"#;

/// Redis distributed limiter over a shared connection.
pub struct RedisRateLimiter {
    connection: Arc<RedisConnection>,
    rules: Arc<dyn IRateLimitRuleSource>,
    fallback: Option<Arc<dyn IRateLimiter>>,
    meter: Option<Arc<dyn IMeter>>,
    prefix: String,
}

impl RedisRateLimiter {
    /// Build a limiter resolving limits/failure mode from `rules`.
    ///
    /// `prefix` namespaces keys in a shared Redis; keys become
    /// `{prefix:rl:<key>}` (hash tag for cluster placement).
    pub fn new(
        connection: Arc<RedisConnection>,
        rules: Arc<dyn IRateLimitRuleSource>,
        prefix: impl Into<String>,
    ) -> Self {
        Self {
            connection,
            rules,
            fallback: None,
            meter: None,
            prefix: prefix.into(),
        }
    }

    /// Process-local limiter used on backend failure when the failure mode is
    /// [`RateLimitFailureMode::DegradeLocal`].
    pub fn with_fallback(mut self, fallback: Arc<dyn IRateLimiter>) -> Self {
        self.fallback = Some(fallback);
        self
    }

    /// Optional meter for low-cardinality check outcomes.
    pub fn with_meter(mut self, meter: Arc<dyn IMeter>) -> Self {
        self.meter = Some(meter);
        self
    }

    fn redis_key(&self, key: &str) -> String {
        if self.prefix.is_empty() {
            format!("{{rl:{key}}}")
        } else {
            format!("{{{}rl:{key}}}", self.prefix)
        }
    }

    fn record(&self, outcome: &'static str) {
        if let Some(meter) = &self.meter {
            meter
                .counter("webx_ratelimit_checks_total", &[("outcome", outcome)])
                .inc();
        }
    }

    async fn run_script(&self, key: &str, cost: u32) -> Result<(bool, u64, u64), Error> {
        let limits = self.rules.limits_for(key);
        let mut connection = self
            .connection
            .manager()
            .await
            .map_err(|error| transport_error("rate-limit connection failed", error))?;
        let redis_key = self.redis_key(key);

        let (allowed, remaining, limit): (i64, i64, i64) = match limits.algorithm {
            RateLimitAlgorithm::TokenBucket => {
                let ttl_ms = limits.window.as_millis().max(1) as u64;
                redis::cmd("EVAL")
                    .arg(BUCKET_SCRIPT)
                    .arg(1)
                    .arg(&redis_key)
                    .arg(limits.rate_per_sec)
                    .arg(limits.burst)
                    .arg(cost)
                    .arg(ttl_ms)
                    .query_async(&mut connection)
                    .await
                    .map_err(|error| transport_error("rate-limit bucket script failed", error))?
            }
            RateLimitAlgorithm::SlidingWindow => {
                let window_ms = limits.window.as_millis().max(1) as u64;
                redis::cmd("EVAL")
                    .arg(WINDOW_SCRIPT)
                    .arg(1)
                    .arg(&redis_key)
                    .arg(window_ms)
                    .arg(limits.burst)
                    .arg(cost)
                    .query_async(&mut connection)
                    .await
                    .map_err(|error| transport_error("rate-limit window script failed", error))?
            }
        };

        Ok((allowed == 1, remaining.max(0) as u64, limit.max(0) as u64))
    }

    fn retry_after(
        limits: &webx_core::rate_limit::RateLimitLimits,
        cost: u32,
        allowed: bool,
    ) -> u64 {
        if allowed {
            return 1;
        }
        match limits.algorithm {
            RateLimitAlgorithm::TokenBucket if limits.rate_per_sec > 0.0 => {
                let wait = (cost as f64 / limits.rate_per_sec).ceil() as u64;
                wait.max(1)
            }
            RateLimitAlgorithm::SlidingWindow => limits.window.as_secs().max(1),
            _ => 1,
        }
    }

    /// Shared internal check returning the quota decision.
    async fn check_inner(&self, key: &str, cost: u32) -> RateLimitQuotaDecision {
        let limits = self.rules.limits_for(key);
        match self.run_script(key, cost).await {
            Ok((allowed, remaining, limit)) => {
                let retry_after = Self::retry_after(&limits, cost, allowed);
                self.record(if allowed { "allowed" } else { "denied" });
                RateLimitQuotaDecision {
                    allowed,
                    limit,
                    remaining,
                    retry_after_secs: retry_after,
                    reset_after_secs: limits.window.as_secs(),
                }
            }
            Err(_error) => match self.rules.failure_mode() {
                RateLimitFailureMode::FailClosed => {
                    self.record("closed");
                    RateLimitQuotaDecision {
                        allowed: false,
                        limit: limits.burst as u64,
                        remaining: 0,
                        retry_after_secs: 1,
                        reset_after_secs: limits.window.as_secs(),
                    }
                }
                RateLimitFailureMode::FailOpen => {
                    self.record("opened");
                    RateLimitQuotaDecision {
                        allowed: true,
                        limit: limits.burst as u64,
                        remaining: limits.burst as u64,
                        retry_after_secs: 1,
                        reset_after_secs: limits.window.as_secs(),
                    }
                }
                RateLimitFailureMode::DegradeLocal => match &self.fallback {
                    Some(fallback) => {
                        self.record("degraded");
                        let decision = fallback.check(key).await;
                        RateLimitQuotaDecision {
                            allowed: decision.allowed,
                            limit: limits.burst as u64,
                            remaining: 0,
                            retry_after_secs: decision.retry_after_secs,
                            reset_after_secs: limits.window.as_secs(),
                        }
                    }
                    None => {
                        self.record("closed");
                        RateLimitQuotaDecision {
                            allowed: false,
                            limit: limits.burst as u64,
                            remaining: 0,
                            retry_after_secs: 1,
                            reset_after_secs: limits.window.as_secs(),
                        }
                    }
                },
            },
        }
    }
}

#[async_trait]
impl ICostRateLimiter for RedisRateLimiter {
    async fn check(&self, key: &str) -> RateLimitDecision {
        self.check_inner(key, 1).await.into()
    }

    async fn check_cost(&self, key: &str, cost: u32) -> RateLimitDecision {
        self.check_inner(key, cost).await.into()
    }

    async fn check_quota(&self, key: &str, cost: u32) -> RateLimitQuotaDecision {
        self.check_inner(key, cost).await
    }
}

#[async_trait]
impl IRateLimiter for RedisRateLimiter {
    async fn check(&self, key: &str) -> RateLimitDecision {
        ICostRateLimiter::check(self, key).await
    }

    fn cost_limiter(&self) -> Option<&dyn ICostRateLimiter> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use webx_core::rate_limit::RateLimitRuleRegistry;

    #[test]
    fn keys_carry_hash_tag_and_namespace() {
        let connection = Arc::new(RedisConnection::new(
            "redis://127.0.0.1:6379",
            Duration::from_secs(1),
            Duration::from_secs(1),
        ));
        let registry = Arc::new(RateLimitRuleRegistry::default());
        let limiter = RedisRateLimiter::new(connection, registry, "app:");
        assert_eq!(limiter.redis_key("tenant-1"), "{app:rl:tenant-1}");

        let unprefixed = RedisRateLimiter::new(
            Arc::new(RedisConnection::new(
                "redis://127.0.0.1:6379",
                Duration::from_secs(1),
                Duration::from_secs(1),
            )),
            Arc::new(RateLimitRuleRegistry::default()),
            "",
        );
        assert_eq!(unprefixed.redis_key("k"), "{rl:k}");
    }
}
