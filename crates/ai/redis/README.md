# rust-webx-ai-redis

Redis adapters for the [`rust-webx-ai`](https://crates.io/crates/rust-webx-ai)
gateway domain kit: distributed quota storage, versioned policy cache and
provider 429 feedback/backoff.

```rust
use std::sync::Arc;
use webx_ai::{IQuotaStore, StaticQuotaPolicy};
use webx_ai_redis::{IQuotaAdmin, RedisQuotaStore};
use webx_redis::RedisConnection;

let connection = Arc::new(RedisConnection::new(
    "redis://127.0.0.1:6379",
    Duration::from_secs(15),
    Duration::from_secs(15),
));
let policy = Arc::new(StaticQuotaPolicy::new(QuotaLimits::unlimited()));
let store = RedisQuotaStore::new(connection, policy, "app:");

// Data plane: reserve -> settle / release.
let reservation = store.reserve(request).await?;
store.settle(reservation, usage, cost_micros).await?;

// Control plane: reconciliation and snapshot (separate port).
let snapshot = store.snapshot(&key).await?;
let reclaimed = store.reclaim_expired(&key).await?;
```

## What this crate provides

- **`RedisQuotaStore`** — distributed [`IQuotaStore`](webx_ai::IQuotaStore): one
  Lua script owns reserve → settle / release; the check and charge are atomic.
  Lease ids make settle/release idempotent; expired leases release concurrency
  slots lazily on the next operation for that key, or explicitly through
  [`IQuotaAdmin`](webx_ai_redis::IQuotaAdmin). Keys carry the
  tenant / API key / model scope in the cluster hash tag.
- **Failure semantics** — [`QuotaFailureMode::FailClosed`] (default) returns
  503 on Redis failure; [`QuotaFailureMode::FailOpen`] is an opt-in availability
  escape hatch that bypasses the distributed quota while the backend is down.
- **`RedisQuotaPolicy`** — versioned, short-TTL policy cache in Redis; explicit
  `invalidate` / `invalidate_all` bumps the version so stale copies are discarded.
  [`CachedQuotaPolicy`] is the process-local TTL wrapper for the sync policy port.
- **`ProviderBackoffRegistry`** — per (provider, key, model) cooldown from
  429s, `Retry-After` and `x-ratelimit-*` headers; exponential growth capped
  to a limit; reset on success.
- **Priority and fairness** — [`RequestPriority`] (interactive vs. batch) and a
  pure [`FairnessGate`]; the default policy marks everything interactive, so the
  existing schedule is unchanged.
- **Streaming lifecycle** — [`StreamLifecycleConfig`] splits headers/idle/overall
  timeouts, [`StreamHeartbeat`] tracks activity, [`UsageAccumulator`] settles
  once with actual usage after a disconnect.
- **`TenantCatalogPolicy`** — per-tenant model allowlist for the catalog.

## Scope rules

- No HTTP engine, provider SDKs, or database code in this crate.
- Depends on `rust-webx-ai` (ports/models) and `rust-webx-redis` (shared
  connection); Redis is not pulled into `ai-core`.
- Additive only: existing core structs gain no fields, existing core enums gain
  no variants, and the default runtime path keeps its previous behavior. The
  crate is opt-in: a host must wire the adapter explicitly.

## Tests

Offline unit tests cover policy caching, backoff, fairness, lifecycle and
catalog logic. The Lua store is covered by live Redis tests gated on
`WEBX_REDIS_URL`; without a broker they return early and pass.
