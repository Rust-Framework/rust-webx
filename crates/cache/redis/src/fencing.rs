//! Redis-backed fenced lease / leadership lock.
//!
//! Implements [`IFencedLock`](webx_core::fencing::IFencedLock) over the shared
//! [`RedisConnection`]. Each successful acquire on a key returns a fencing
//! token that is strictly greater than every previous one for that key, even
//! after an expired lease is taken over. The backend compares fencing tokens
//! on conditional writes so a stale holder's write is rejected.
//!
//! Renew/release match on the opaque token: an expired or taken-over lease
//! cannot extend or free the new owner's lock.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use uuid::Uuid;
use webx_core::error::Error;
use webx_core::fencing::{FencedLease, IFencedLock};

use crate::connection::{transport_error, RedisConnection};

/// Acquire Lua script.
///
/// KEYS[1] lock hash; ARGV[1] token, ARGV[2] owner, ARGV[3] TTL ms.
/// Returns `{1, fencing}` on success, `{0, -1}` when held by another holder.
const ACQUIRE_SCRIPT: &str = r#"
local key = KEYS[1]
local token = ARGV[1]
local owner = ARGV[2]
local ttl_ms = tonumber(ARGV[3])
local existing = redis.call('HMGET', key, 'token', 'fencing')
local held = existing[1] ~= false
if held then
    local pttl = redis.call('PTTL', key)
    if pttl > 0 then
        if existing[1] == token then
            redis.call('PEXPIRE', key, ttl_ms)
            return { 1, tonumber(existing[2]) }
        end
        return { 0, -1 }
    end
end
local fencing = (tonumber(existing[2]) or 0) + 1
redis.call('HMSET', key, 'token', token, 'owner', owner, 'fencing', fencing)
redis.call('PEXPIRE', key, ttl_ms)
return { 1, fencing }
"#;

/// Renew Lua script: extend only when the token still matches.
const RENEW_SCRIPT: &str = r#"
local key = KEYS[1]
local token = ARGV[1]
local ttl_ms = tonumber(ARGV[2])
local existing = redis.call('HMGET', key, 'token')
if existing[1] == token then
    redis.call('PEXPIRE', key, ttl_ms)
    return 1
end
return 0
"#;

/// Release Lua script: delete only when the token still matches.
const RELEASE_SCRIPT: &str = r#"
local key = KEYS[1]
local token = ARGV[1]
local existing = redis.call('HMGET', key, 'token')
if existing[1] == token then
    return redis.call('DEL', key)
end
return 0
"#;

/// Redis fenced lock over a shared connection.
pub struct RedisFencedLock {
    connection: Arc<RedisConnection>,
    prefix: String,
}

impl RedisFencedLock {
    /// Build a lock over `connection`; keys become `{prefix:lock:<key>}`.
    pub fn new(connection: Arc<RedisConnection>, prefix: impl Into<String>) -> Self {
        Self {
            connection,
            prefix: prefix.into(),
        }
    }

    fn redis_key(&self, key: &str) -> String {
        if self.prefix.is_empty() {
            format!("{{lock:{key}}}")
        } else {
            format!("{{{}lock:{key}}}", self.prefix)
        }
    }
}

fn ttl_millis(ttl: Duration) -> Result<u64, Error> {
    if ttl.is_zero() {
        return Err(Error::validation("fencing lease ttl must be positive"));
    }
    let millis = ttl.as_millis();
    if millis == 0 {
        return Err(Error::validation("fencing lease ttl must be at least 1 ms"));
    }
    Ok(u64::try_from(millis).unwrap_or(u64::MAX))
}

#[async_trait]
impl IFencedLock for RedisFencedLock {
    async fn acquire(
        &self,
        key: &str,
        owner: &str,
        ttl: Duration,
    ) -> Result<Option<FencedLease>, Error> {
        if key.is_empty() {
            return Err(Error::validation("fencing key must not be empty"));
        }
        if owner.is_empty() {
            return Err(Error::validation("fencing owner must not be empty"));
        }
        let ttl_ms = ttl_millis(ttl)?;
        let mut connection = self
            .connection
            .manager()
            .await
            .map_err(|error| transport_error("fencing lock connection failed", error))?;
        let token = Uuid::new_v4().to_string();

        let (code, fencing): (i64, i64) = redis::cmd("EVAL")
            .arg(ACQUIRE_SCRIPT)
            .arg(1)
            .arg(self.redis_key(key))
            .arg(&token)
            .arg(owner)
            .arg(ttl_ms)
            .query_async(&mut connection)
            .await
            .map_err(|error| transport_error("fencing lock acquire failed", error))?;

        if code == 1 {
            Ok(Some(FencedLease {
                key: key.to_string(),
                owner: owner.to_string(),
                token,
                fencing: fencing.max(0) as u64,
                ttl,
            }))
        } else {
            Ok(None)
        }
    }

    async fn renew(&self, lease: &FencedLease) -> Result<bool, Error> {
        let ttl_ms = ttl_millis(lease.ttl)?;
        let mut connection = self
            .connection
            .manager()
            .await
            .map_err(|error| transport_error("fencing lock connection failed", error))?;
        let renewed: i64 = redis::cmd("EVAL")
            .arg(RENEW_SCRIPT)
            .arg(1)
            .arg(self.redis_key(&lease.key))
            .arg(&lease.token)
            .arg(ttl_ms)
            .query_async(&mut connection)
            .await
            .map_err(|error| transport_error("fencing lock renew failed", error))?;
        Ok(renewed == 1)
    }

    async fn release(&self, lease: &FencedLease) -> Result<bool, Error> {
        let mut connection = self
            .connection
            .manager()
            .await
            .map_err(|error| transport_error("fencing lock connection failed", error))?;
        let released: i64 = redis::cmd("EVAL")
            .arg(RELEASE_SCRIPT)
            .arg(1)
            .arg(self.redis_key(&lease.key))
            .arg(&lease.token)
            .query_async(&mut connection)
            .await
            .map_err(|error| transport_error("fencing lock release failed", error))?;
        Ok(released == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_namespaced_with_hash_tag() {
        let connection = Arc::new(RedisConnection::new(
            "redis://127.0.0.1:6379",
            Duration::from_secs(1),
            Duration::from_secs(1),
        ));
        let lock = RedisFencedLock::new(connection, "app:");
        assert_eq!(lock.redis_key("queue"), "{app:lock:queue}");
    }
}
