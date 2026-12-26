//! rust-ef durable quota adapter for `rust-webx-ai` (M3 slice S9 / UP-AI-02).
//!
//! The framework's [`MemoryQuotaStore`](webx_ai::MemoryQuotaStore) only sees
//! the counters of its own process, so a retry that lands on another instance
//! of a multi-instance deployment double-counts the estimate and can exhaust
//! the concurrency slot. [`EfQuotaStore`] keeps the fixed-window counters and
//! the reservation leases in one database, so every instance agrees on the
//! state:
//!
//! * **Reserve** — one transaction reclaims expired leases, replays an active
//!   idempotent reservation when `reserve_idempotent` is called, checks every
//!   limit dimension against the stored counters, charges the estimate and
//!   inserts the lease. The plain `reserve` path never replays.
//! * **Settle** — one transaction marks the lease settled, releases the slot,
//!   replaces the estimate with real usage/cost (refund when lower, charge the
//!   delta when higher), and writes the settled event through the transactional
//!   outbox in the same transaction.
//! * **Release** — one transaction releases the slot and refunds the estimate;
//!   settle/release are idempotent on the lease id.
//!
//! This crate stores leases only: no ledger, no reconciliation, no multi-tenant
//! bill-query surface and no HTTP route.
//!
//! # Wiring
//!
//! Register a scoped rust-ef `DbContext` (`add_dbcontext`) and the quota
//! entities through [`register_quota_model`], then hand the container's
//! `ScopeFactory` to the store:
//!
//! ```ignore
//! use std::sync::Arc;
//! use rust_dix::ScopeFactory;
//! use webx_ai::IQuotaPolicy;
//! use rust_webx_ai_quota_ef::{EfQuotaOptions, EfQuotaStore};
//!
//! // The scope factory and quota policy come from the application DI container;
//! // register the quota entities (`register_quota_model`) on the scoped
//! // `DbContext` before resolving the store.
//! fn build_store(
//!     services: Arc<dyn ScopeFactory>,
//!     policy: Arc<dyn IQuotaPolicy>,
//! ) -> Arc<EfQuotaStore> {
//!     Arc::new(EfQuotaStore::new(services, policy, EfQuotaOptions::default()))
//! }
//! ```
//!
//! For an async policy lookup, use [`EfQuotaStore::with_cached_policy`] with a
//! [`CachedQuotaPolicy`](webx_ai::CachedQuotaPolicy); a refresh failure fails
//! closed with [`QuotaError::Unavailable`](webx_ai::QuotaError), never letting a
//! stale cached limit through.

pub mod entity;
pub mod migrations;
pub mod options;
pub mod store;

pub use entity::{
    register_quota_model, QuotaCounterEntity, QuotaLeaseEntity, LEASE_ACTIVE, LEASE_EXPIRED,
    LEASE_RELEASED, LEASE_SETTLED, WINDOW_BUDGET, WINDOW_CONCURRENCY, WINDOW_DAY, WINDOW_MINUTE,
};
pub use migrations::{MIGRATIONS, MIGRATION_ID};
pub use options::EfQuotaOptions;
pub use store::EfQuotaStore;
