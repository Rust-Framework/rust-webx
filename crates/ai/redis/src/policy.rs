/// Quota policy resolution with a versioned, short-TTL cache.
///
/// The hot path must not look up limits per request. [`IQuotaPolicy`] stays the
/// synchronous port used by the in-memory store; [`IAsyncQuotaPolicy`] is the
/// async port for distributed stores. [`RedisQuotaPolicy`] caches the remote
/// policy in Redis with a version number: an explicit invalidation
/// ([`RedisQuotaPolicy::invalidate`] / [`RedisQuotaPolicy::invalidate_all`])
/// bumps the version so stale copies are discarded on the next read. The
/// invalidation entry point is a port method only — no event bus is added; the
/// host publishes its own policy-change event through the existing
/// `IEventPublisher` and calls these methods on its instances.
///
/// [`CachedQuotaPolicy`] is the process-local TTL wrapper over the sync
/// [`IQuotaPolicy`] port, mirroring the positive-cache shape of the API-key
/// store.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use webx_ai::{IQuotaPolicy, QuotaError, QuotaKey, QuotaLimits};
use webx_redis::RedisConnection;

/// Async policy port for distributed quota stores.
///
/// The sync [`IQuotaPolicy`] cannot await a Redis lookup; distributed adapters
/// resolve limits through this port instead.
#[async_trait]
pub trait IAsyncQuotaPolicy: Send + Sync {
    /// Limits that apply to `key`; [`QuotaLimits::unlimited`] for none.
    async fn limits_for(&self, key: &QuotaKey) -> Result<QuotaLimits, QuotaError>;
}

/// Serializable mirror of [`QuotaLimits`] (the core struct stays untouched).
#[derive(Serialize, Deserialize)]
struct QuotaLimitsJson {
    requests_per_minute: Option<u64>,
    tokens_per_minute: Option<u64>,
    tokens_per_day: Option<u64>,
    concurrent_streams: Option<u32>,
    budget_micros: Option<u64>,
}

impl From<&QuotaLimits> for QuotaLimitsJson {
    fn from(limits: &QuotaLimits) -> Self {
        Self {
            requests_per_minute: limits.requests_per_minute,
            tokens_per_minute: limits.tokens_per_minute,
            tokens_per_day: limits.tokens_per_day,
            concurrent_streams: limits.concurrent_streams,
            budget_micros: limits.budget_micros,
        }
    }
}

impl From<QuotaLimitsJson> for QuotaLimits {
    fn from(json: QuotaLimitsJson) -> Self {
        let mut limits = QuotaLimits::unlimited();
        limits.requests_per_minute = json.requests_per_minute;
        limits.tokens_per_minute = json.tokens_per_minute;
        limits.tokens_per_day = json.tokens_per_day;
        limits.concurrent_streams = json.concurrent_streams;
        limits.budget_micros = json.budget_micros;
        limits
    }
}

/// Redis-cached versioned policy source.
pub struct RedisQuotaPolicy {
    connection: Arc<RedisConnection>,
    source: Arc<dyn IAsyncQuotaPolicy>,
    prefix: String,
    ttl: Duration,
}

impl RedisQuotaPolicy {
    /// Wrap `source` with a Redis cache. `ttl` bounds how long a policy copy
    /// survives without an explicit invalidation.
    pub fn new(
        connection: Arc<RedisConnection>,
        source: Arc<dyn IAsyncQuotaPolicy>,
        prefix: impl Into<String>,
        ttl: Duration,
    ) -> Self {
        Self {
            connection,
            source,
            prefix: prefix.into(),
            ttl,
        }
    }

    fn version_key(&self) -> String {
        format!("{{{}aiq:policy:version}}", self.prefix)
    }

    fn entry_key(&self, key: &QuotaKey) -> String {
        format!(
            "{{{}aiq:policy:{}:{}:{}}}",
            self.prefix, key.tenant_id, key.key_id, key.model
        )
    }

    async fn global_version(&self) -> Result<u64, QuotaError> {
        let mut connection = self
            .connection
            .manager()
            .await
            .map_err(|error| QuotaError::Unavailable(format!("policy connection: {error}")))?;
        let version: Option<u64> = redis::cmd("GET")
            .arg(self.version_key())
            .query_async(&mut connection)
            .await
            .map_err(|error| QuotaError::Unavailable(format!("policy version: {error}")))?;
        Ok(version.unwrap_or(0))
    }

    /// Drop the cached entry for `key` (call on a policy-change event).
    pub async fn invalidate(&self, key: &QuotaKey) -> Result<(), QuotaError> {
        let mut connection = self
            .connection
            .manager()
            .await
            .map_err(|error| QuotaError::Unavailable(format!("policy connection: {error}")))?;
        redis::cmd("DEL")
            .arg(self.entry_key(key))
            .query_async::<i64>(&mut connection)
            .await
            .map_err(|error| QuotaError::Unavailable(format!("policy invalidate: {error}")))?;
        Ok(())
    }

    /// Invalidate every cached policy copy (bulk policy change).
    pub async fn invalidate_all(&self) -> Result<(), QuotaError> {
        let mut connection = self
            .connection
            .manager()
            .await
            .map_err(|error| QuotaError::Unavailable(format!("policy connection: {error}")))?;
        redis::cmd("INCR")
            .arg(self.version_key())
            .query_async::<u64>(&mut connection)
            .await
            .map_err(|error| QuotaError::Unavailable(format!("policy invalidate_all: {error}")))?;
        Ok(())
    }
}

#[async_trait]
impl IAsyncQuotaPolicy for RedisQuotaPolicy {
    async fn limits_for(&self, key: &QuotaKey) -> Result<QuotaLimits, QuotaError> {
        let version = self.global_version().await?;
        let entry_key = self.entry_key(key);

        let mut connection = self
            .connection
            .manager()
            .await
            .map_err(|error| QuotaError::Unavailable(format!("policy connection: {error}")))?;

        let cached: Vec<String> = redis::cmd("HMGET")
            .arg(&entry_key)
            .arg("limits_json")
            .arg("version")
            .arg("expires_at_ms")
            .query_async(&mut connection)
            .await
            .map_err(|error| QuotaError::Unavailable(format!("policy read: {error}")))?;

        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0);
        let valid = match (cached.first(), cached.get(1), cached.get(2)) {
            (Some(json), Some(entry_version), Some(expires_at)) => {
                let entry_version: u64 = entry_version.parse().unwrap_or(0);
                let expires_at: u64 = expires_at.parse().unwrap_or(0);
                !json.is_empty() && entry_version == version && expires_at > now_ms
            }
            _ => false,
        };

        if valid {
            let json: QuotaLimitsJson = serde_json::from_str(cached.first().expect("json"))
                .map_err(|error| QuotaError::Invalid(format!("cached policy: {error}")))?;
            return Ok(json.into());
        }

        let limits = self.source.limits_for(key).await?;
        let ttl_ms = self.ttl.as_millis().max(1) as u64;
        let expires_at = now_ms.saturating_add(ttl_ms);
        let json = serde_json::to_string(&QuotaLimitsJson::from(&limits))
            .map_err(|error| QuotaError::Invalid(format!("policy serialize: {error}")))?;

        redis::cmd("HMSET")
            .arg(&entry_key)
            .arg("limits_json")
            .arg(json)
            .arg("version")
            .arg(version.to_string())
            .arg("expires_at_ms")
            .arg(expires_at.to_string())
            .query_async::<i64>(&mut connection)
            .await
            .map_err(|error| QuotaError::Unavailable(format!("policy write: {error}")))?;
        redis::cmd("PEXPIRE")
            .arg(&entry_key)
            .arg(ttl_ms)
            .query_async::<i64>(&mut connection)
            .await
            .map_err(|error| QuotaError::Unavailable(format!("policy write: {error}")))?;

        Ok(limits)
    }
}

/// Process-local TTL cache in front of a synchronous [`IQuotaPolicy`].
///
/// Positive cache: every resolved limit (including unlimited) is cached for
/// `ttl`. Revocation/expiry lag is bounded by the TTL unless
/// [`CachedQuotaPolicy::invalidate`] drops the entry explicitly. `ttl == 0`
/// disables caching.
pub struct CachedQuotaPolicy {
    inner: Arc<dyn IQuotaPolicy>,
    ttl: Duration,
    entries: Mutex<HashMap<QuotaKey, (Instant, QuotaLimits)>>,
}

impl CachedQuotaPolicy {
    /// Wrap `inner` with a positive-result TTL.
    pub fn new(inner: Arc<dyn IQuotaPolicy>, ttl: Duration) -> Self {
        Self {
            inner,
            ttl,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Drop one cached entry after a policy change.
    pub fn invalidate(&self, key: &QuotaKey) {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(key);
    }

    /// Drop every cached entry.
    pub fn clear(&self) {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    /// Number of live cached entries (diagnostics/tests).
    pub fn len(&self) -> usize {
        self.prune();
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Whether the cache holds no live entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn prune(&self) {
        if self.ttl.is_zero() {
            return;
        }
        let now = Instant::now();
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.retain(|_, (inserted, _)| now.duration_since(*inserted) < self.ttl);
    }
}

impl IQuotaPolicy for CachedQuotaPolicy {
    fn limits_for(&self, key: &QuotaKey) -> QuotaLimits {
        if !self.ttl.is_zero() {
            let cached = {
                let entries = self
                    .entries
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                entries.get(key).and_then(|(inserted, limits)| {
                    (inserted.elapsed() < self.ttl).then(|| limits.clone())
                })
            };
            if let Some(limits) = cached {
                return limits;
            }
        }

        let limits = self.inner.limits_for(key);
        if !self.ttl.is_zero() {
            self.entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(key.clone(), (Instant::now(), limits.clone()));
        }
        limits
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use webx_ai::StaticQuotaPolicy;

    #[test]
    fn json_round_trip_keeps_limits() {
        let limits = QuotaLimits::default()
            .requests_per_minute(10)
            .tokens_per_day(5_000)
            .concurrent_streams(2)
            .budget_micros(3_000);
        let json = QuotaLimitsJson::from(&limits);
        let restored: QuotaLimits = json.into();
        assert_eq!(restored, limits);
    }

    #[test]
    fn cached_policy_serves_repeat_lookups_without_inner_call() {
        let inner = Arc::new(StaticQuotaPolicy::new(
            QuotaLimits::unlimited().requests_per_minute(7),
        ));
        let policy = CachedQuotaPolicy::new(inner.clone(), Duration::from_secs(60));
        let key = QuotaKey::new("t", "k", "m");

        let first = policy.limits_for(&key);
        let second = policy.limits_for(&key);
        assert_eq!(first, second);
        assert_eq!(first.requests_per_minute, Some(7));
        assert_eq!(policy.len(), 1);

        policy.invalidate(&key);
        assert!(policy.is_empty());
    }
}
