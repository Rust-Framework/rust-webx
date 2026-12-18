//! Redis adapters for the `rust-webx-ai` gateway domain kit (W-11).
//!
//! This opt-in crate implements the distributed quota plane over a shared
//! [`RedisConnection`](webx_redis::RedisConnection):
//!
//! * [`RedisQuotaStore`] — distributed [`IQuotaStore`](webx_ai::IQuotaStore):
//!   atomic reserve → settle / release, idempotent on the lease id, expired
//!   lease reclamation, per-tenant/key/model scoped keys, explicit fail-closed
//!   (default) / fail-open failure modes, and a separate [`IQuotaAdmin`]
//!   control-plane port for reconciliation and snapshots.
//! * [`RedisQuotaPolicy`] / [`CachedQuotaPolicy`] — versioned, short-TTL policy
//!   resolution with explicit invalidation.
//! * [`ProviderBackoffRegistry`] — 429 / `Retry-After` / `x-ratelimit-*`
//!   feedback and per-endpoint exponential backoff.
//! * [`RequestPriority`] / [`FairnessGate`] — interactive vs. batch priority
//!   classification (additive; the default keeps the baseline schedule).
//! * [`StreamLifecycleConfig`] / [`StreamHeartbeat`] / [`UsageAccumulator`] —
//!   split timeouts, heartbeat tracking and actual-usage settlement after a
//!   disconnect.
//! * [`TenantCatalogPolicy`] — per-tenant model allowlist.
//!
//! # Scope rules
//!
//! * No HTTP engine, no provider SDKs, no database code in this crate.
//! * The crate depends on `rust-webx-ai` (ports/models) and `rust-webx-redis`
//!   (shared connection); Redis is not pulled into `ai-core`.
//! * All public additions are additive: existing core structs gain no fields,
//!   existing core enums gain no variants, and the default runtime path keeps
//!   its previous behavior. The crate is opt-in: nothing here registers itself
//!   in a host unless the application wires the adapter.

pub mod admin;
pub mod catalog;
pub mod fairness;
pub mod feedback;
pub mod policy;
pub mod quota;
pub mod streaming;

pub use admin::{IQuotaAdmin, QuotaSnapshot};
pub use catalog::TenantCatalogPolicy;
pub use fairness::{DefaultPriorityPolicy, FairnessGate, PriorityPolicy, RequestPriority};
pub use feedback::{
    feedback_from_error, parse_ratelimit_headers, ProviderBackoffRegistry, ProviderEndpoint,
    RateLimitFeedback, SharedBackoffRegistry,
};
pub use policy::{CachedQuotaPolicy, IAsyncQuotaPolicy, RedisQuotaPolicy};
pub use quota::{QuotaFailureMode, RedisQuotaStore};
pub use streaming::{StreamHeartbeat, StreamLifecycleConfig, StreamOutcome, UsageAccumulator};
