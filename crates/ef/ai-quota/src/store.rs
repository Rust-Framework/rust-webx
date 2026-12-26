//! rust-ef implementation of the quota store: counters + durable leases.
//!
//! Every reservation rides one database transaction: expired-lease reclaim,
//! the dimension checks, the counter increments and the lease insert commit
//! together. Cross-process races are resolved by conditional updates and the
//! lease primary/unique constraints — no process-local lock is held across the
//! connection. The plain `reserve` path never replays; `reserve_idempotent`
//! replays the active lease carrying the same `(key, idempotency_key)`.
//! `settle`/`release` are idempotent on the lease id.
//!
//! The settled event is written through the transactional outbox in the same
//! transaction as the lease settlement: the event is published if and only if
//! the settlement commits. This crate stores leases only — no ledger, no
//! reconciliation, no bill-query surface.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use rust_dix::ScopeFactory;
use rust_ef::db_context::DbContext;
use rust_ef::error::{EFError, EFResult};
use rust_ef::prelude::*;
use rust_webx_outbox_ef::OutboxDbContextExt;
use serde::Serialize;
use uuid::Uuid;
use webx_ai::{
    CachedQuotaPolicy, IAsyncQuotaPolicy, IQuotaPolicy, IQuotaStore, QuotaDimension, QuotaError,
    QuotaKey, QuotaLimits, Reservation, ReserveRequest, Usage, DEFAULT_LEASE_TTL,
};

use crate::entity::{
    QuotaCounterEntity, QuotaLeaseEntity, LEASE_ACTIVE, LEASE_EXPIRED, LEASE_RELEASED,
    LEASE_SETTLED, WINDOW_BUDGET, WINDOW_CONCURRENCY, WINDOW_DAY, WINDOW_MINUTE,
};
use crate::options::EfQuotaOptions;

/// Reclaim attempts for a counter-row insert that lost a concurrent race.
const INSERT_RETRIES: usize = 3;

/// Maximum stored length of the encoded quota key (`tenant:key:model`), matching
/// the `key VARCHAR(256)` columns in the migration DDL.
const QUOTA_KEY_MAX_LEN: usize = 256;

/// Maximum stored length of the operation-boundary idempotency key, matching
/// the `idempotency_key VARCHAR(256)` column in the migration DDL.
const IDEMPOTENCY_KEY_MAX_LEN: usize = 256;

/// Policy source behind the store: either the synchronous [`IQuotaPolicy`]
/// port or an async [`IAsyncQuotaPolicy`] (typically a
/// [`CachedQuotaPolicy`]).
enum PolicySource {
    Sync(Arc<dyn IQuotaPolicy>),
    Async(Arc<dyn IAsyncQuotaPolicy>),
}

/// Durable [`IQuotaStore`] backed by rust-ef.
pub struct EfQuotaStore {
    services: Arc<dyn ScopeFactory>,
    policy: PolicySource,
    options: EfQuotaOptions,
}

/// Domain error carried through a transaction alongside the EF error.
enum TxError {
    Domain(QuotaError),
    Ef(EFError),
}

impl From<EFError> for TxError {
    fn from(error: EFError) -> Self {
        Self::Ef(error)
    }
}

impl From<QuotaError> for TxError {
    fn from(error: QuotaError) -> Self {
        Self::Domain(error)
    }
}

impl EfQuotaStore {
    /// Build a store over the container's scopes and a synchronous policy.
    ///
    /// The `DbContext` must be registered as a scoped rust-ef service
    /// (`add_dbcontext`); the quota entities are registered through
    /// [`register_quota_model`](crate::register_quota_model).
    pub fn new(
        services: Arc<dyn ScopeFactory>,
        policy: Arc<dyn IQuotaPolicy>,
        options: EfQuotaOptions,
    ) -> Self {
        Self {
            services,
            policy: PolicySource::Sync(policy),
            options,
        }
    }

    /// Build a store over a cached async policy. On every reserve the store
    /// refreshes limits through [`CachedQuotaPolicy::refresh`]; a refresh
    /// failure fails closed with [`QuotaError::Unavailable`] — a stale cached
    /// limit is never served to let the request through.
    pub fn with_cached_policy<P: IAsyncQuotaPolicy + 'static>(
        services: Arc<dyn ScopeFactory>,
        policy: CachedQuotaPolicy<P>,
        options: EfQuotaOptions,
    ) -> Self {
        Self {
            services,
            policy: PolicySource::Async(Arc::new(policy)),
            options,
        }
    }

    /// Open a scope and resolve the owned `DbContext` for one operation.
    fn context(&self) -> Result<DbContext, QuotaError> {
        let scope = self.services.create_scope();
        scope.get_owned::<DbContext>().map_err(|error| {
            QuotaError::Unavailable(format!(
                "quota store needs a scoped DbContext registered with rust-ef; resolving it failed: {error}"
            ))
        })
    }

    /// Resolve limits, failing closed on an async policy lookup error.
    async fn limits_for(&self, key: &QuotaKey) -> Result<QuotaLimits, QuotaError> {
        match &self.policy {
            PolicySource::Sync(policy) => Ok(policy.limits_for(key)),
            PolicySource::Async(policy) => policy.limits_for(key).await,
        }
    }

    fn validate(request: &ReserveRequest) -> Result<(), QuotaError> {
        if request.key.tenant_id.trim().is_empty()
            || request.key.key_id.trim().is_empty()
            || request.key.model.trim().is_empty()
        {
            return Err(QuotaError::Invalid(
                "quota key requires tenant_id, key_id and model".to_string(),
            ));
        }
        Ok(())
    }

    /// Reclaim expired active leases for one key: release their slots and mark
    /// them expired. Token/cost estimates stay charged (conservative, never
    /// undercharge); only the concurrency slot returns.
    async fn reclaim_expired(ctx: &mut DbContext, key: &str, now: i64) -> EFResult<()> {
        let expired = linq!(
            ctx.set::<QuotaLeaseEntity>(),
            |lease: QuotaLeaseEntity| lease.key == key
                && lease.status == LEASE_ACTIVE
                && lease.expires_at <= now
        )
        .to_list()
        .await?;
        if expired.is_empty() {
            return Ok(());
        }
        let streams: i64 = expired
            .iter()
            .map(|lease| i64::from(lease.concurrency_streams))
            .sum();
        if streams > 0 {
            linq!(
                ctx.set::<QuotaCounterEntity>(),
                |counter: QuotaCounterEntity| counter.key == key
                    && counter.window_kind == WINDOW_CONCURRENCY
                    && counter.window_start == 0
            )
            .execute_update()
            .decrement(QuotaCounterEntity::COLUMN_CONCURRENT, streams)
            .execute()
            .await?;
        }
        for lease in expired {
            linq!(ctx.set::<QuotaLeaseEntity>(), |row: QuotaLeaseEntity| row
                .lease_id
                == lease.lease_id
                && row.status == LEASE_ACTIVE)
            .execute_update()
            .set_column(QuotaLeaseEntity::COLUMN_STATUS, LEASE_EXPIRED)
            .execute()
            .await?;
        }
        Ok(())
    }

    /// Find the active lease carrying `idempotency_key` for `key`, if any.
    async fn find_active_replay(
        ctx: &mut DbContext,
        key: &str,
        idempotency_key: &str,
    ) -> EFResult<Option<QuotaLeaseEntity>> {
        linq!(
            ctx.set::<QuotaLeaseEntity>(),
            |lease: QuotaLeaseEntity| lease.key == key
                && lease.idempotency_key == Some(idempotency_key.to_string())
                && lease.status == LEASE_ACTIVE
        )
        .first_or_default()
        .await
    }

    /// Load a counter row, inserting a zero row when it does not exist yet.
    /// A unique-violation from a concurrent first insert is left to the
    /// caller's retry loop.
    async fn get_or_create_counter(
        ctx: &mut DbContext,
        key: &str,
        window_kind: &str,
        window_start: i64,
    ) -> EFResult<QuotaCounterEntity> {
        let existing = linq!(
            ctx.set::<QuotaCounterEntity>(),
            |row: QuotaCounterEntity| row.key == key
                && row.window_kind == window_kind
                && row.window_start == window_start
        )
        .first_or_default()
        .await?;
        if let Some(row) = existing {
            return Ok(row);
        }
        let row = QuotaCounterEntity {
            key: key.to_string(),
            window_kind: window_kind.to_string(),
            window_start,
            requests: 0,
            tokens: 0,
            cost_micros: 0,
            concurrent: 0,
        };
        ctx.add(row.clone());
        ctx.save_changes().await?;
        Ok(row)
    }

    /// Read the active lease for `lease_id` (any terminal state is reported as
    /// missing by the caller).
    async fn load_active_lease(
        ctx: &mut DbContext,
        lease_id: &str,
    ) -> EFResult<Option<QuotaLeaseEntity>> {
        linq!(
            ctx.set::<QuotaLeaseEntity>(),
            |lease: QuotaLeaseEntity| lease.lease_id == lease_id
        )
        .first_or_default()
        .await
    }

    /// Apply `actual` in place of `reserved` on one numeric counter: refund
    /// when lower, charge the delta when higher.
    async fn adjust_counter(
        ctx: &mut DbContext,
        key: &str,
        window_kind: &str,
        window_start: i64,
        column: &'static str,
        reserved: i64,
        actual: i64,
    ) -> EFResult<()> {
        let target = linq!(
            ctx.set::<QuotaCounterEntity>(),
            |counter: QuotaCounterEntity| counter.key == key
                && counter.window_kind == window_kind
                && counter.window_start == window_start
        );
        if actual >= reserved {
            let delta = actual.saturating_sub(reserved);
            if delta > 0 {
                target
                    .execute_update()
                    .increment(column, delta)
                    .execute()
                    .await?;
            }
        } else {
            let delta = reserved.saturating_sub(actual);
            if delta > 0 {
                target
                    .execute_update()
                    .decrement(column, delta)
                    .execute()
                    .await?;
            }
        }
        Ok(())
    }

    /// Shared internal reserve path for both the plain [`IQuotaStore::reserve`]
    /// entry (`idempotency_key = None`) and the idempotent
    /// [`IQuotaStore::reserve_idempotent`] entry (`Some(key)`).
    ///
    /// The whole reclaim → replay → check → bump → insert rides one
    /// transaction; cross-process races are resolved by conditional updates and
    /// the lease constraints, never by a process-local lock held across the
    /// connection.
    async fn reserve_once(
        &self,
        request: &ReserveRequest,
        idempotency_key: Option<&str>,
    ) -> Result<Reservation, QuotaError> {
        let now = SystemTime::now();
        let now_secs = unix_secs(now);
        let limits = self.limits_for(&request.key).await?;
        let mut ctx = self.context()?;

        let encoded = encode_key(&request.key);
        if encoded.chars().count() > QUOTA_KEY_MAX_LEN {
            return Err(QuotaError::Invalid(format!(
                "encoded quota key must not exceed {QUOTA_KEY_MAX_LEN} characters"
            )));
        }
        let ttl = request
            .lease_ttl
            .or(self.options.default_lease_ttl)
            .unwrap_or(DEFAULT_LEASE_TTL);
        let expires_at = now_secs.saturating_add(ttl.as_secs() as i64);

        let reservation = ctx
            .use_transaction_generic(|ctx| {
                let encoded = encoded.clone();
                let limits = limits.clone();
                let idempotency_key = idempotency_key.map(str::to_string);
                let request = request.clone();
                Box::pin(async move {
                    // 1. Reclaim expired leases for this key before checking.
                    EfQuotaStore::reclaim_expired(ctx, &encoded, now_secs).await?;

                    // 2. Idempotent replay: reuse the active lease as-is.
                    if let Some(idem) = idempotency_key.as_deref() {
                        if let Some(lease) =
                            EfQuotaStore::find_active_replay(ctx, &encoded, idem).await?
                        {
                            return Ok(lease_to_reservation(&request.key, lease));
                        }
                    }

                    // 3. Load the counter rows.
                    let minute_start = (now_secs / 60) * 60;
                    let day_start = (now_secs / 86_400) * 86_400;
                    let minute = EfQuotaStore::get_or_create_counter(
                        ctx,
                        &encoded,
                        WINDOW_MINUTE,
                        minute_start,
                    )
                    .await?;
                    let day =
                        EfQuotaStore::get_or_create_counter(ctx, &encoded, WINDOW_DAY, day_start)
                            .await?;
                    let concurrency =
                        EfQuotaStore::get_or_create_counter(ctx, &encoded, WINDOW_CONCURRENCY, 0)
                            .await?;
                    let budget =
                        EfQuotaStore::get_or_create_counter(ctx, &encoded, WINDOW_BUDGET, 0)
                            .await?;

                    // 4. Dimension checks, one per limit.
                    check_requests(
                        limits.requests_per_minute,
                        minute.requests,
                        minute_start,
                        now_secs,
                    )?;
                    check_tokens(
                        limits.tokens_per_minute,
                        minute.tokens,
                        request.estimated_tokens,
                        QuotaDimension::TokensPerMinute,
                        minute_start,
                        now_secs,
                    )?;
                    check_tokens(
                        limits.tokens_per_day,
                        day.tokens,
                        request.estimated_tokens,
                        QuotaDimension::TokensPerDay,
                        day_start,
                        now_secs,
                    )?;
                    check_concurrency(
                        limits.concurrent_streams,
                        concurrency.concurrent,
                        request.streams,
                    )?;
                    check_budget(
                        limits.budget_micros,
                        budget.cost_micros,
                        request.estimated_cost_micros,
                    )?;

                    // 5. Charge the estimate on the counter rows.
                    bump(
                        ctx,
                        &encoded,
                        WINDOW_MINUTE,
                        minute_start,
                        QuotaCounterEntity::COLUMN_REQUESTS,
                        1,
                    )
                    .await?;
                    bump(
                        ctx,
                        &encoded,
                        WINDOW_MINUTE,
                        minute_start,
                        QuotaCounterEntity::COLUMN_TOKENS,
                        request.estimated_tokens as i64,
                    )
                    .await?;
                    bump(
                        ctx,
                        &encoded,
                        WINDOW_DAY,
                        day_start,
                        QuotaCounterEntity::COLUMN_TOKENS,
                        request.estimated_tokens as i64,
                    )
                    .await?;
                    bump(
                        ctx,
                        &encoded,
                        WINDOW_CONCURRENCY,
                        0,
                        QuotaCounterEntity::COLUMN_CONCURRENT,
                        request.streams as i64,
                    )
                    .await?;
                    bump(
                        ctx,
                        &encoded,
                        WINDOW_BUDGET,
                        0,
                        QuotaCounterEntity::COLUMN_COST_MICROS,
                        request.estimated_cost_micros as i64,
                    )
                    .await?;

                    // 6. Insert the lease.
                    let lease_id = Uuid::new_v4().to_string();
                    ctx.add(QuotaLeaseEntity {
                        lease_id: lease_id.clone(),
                        key: encoded.clone(),
                        idempotency_key: idempotency_key.clone(),
                        reserved_tokens: request.estimated_tokens as i64,
                        reserved_cost_micros: request.estimated_cost_micros as i64,
                        concurrency_streams: request.streams as i32,
                        status: LEASE_ACTIVE.to_string(),
                        expires_at,
                        created_at: now_secs,
                    });
                    ctx.save_changes().await?;

                    Ok(Reservation {
                        lease_id,
                        key: request.key,
                        reserved_tokens: request.estimated_tokens,
                        reserved_cost_micros: request.estimated_cost_micros,
                        concurrency_streams: request.streams,
                        lease_ttl: ttl,
                    })
                })
            })
            .await
            .map_err(into_quota)?;

        Ok(reservation)
    }

    /// Retry one read-check-write cycle on a concurrent counter-row insert race;
    /// the whole attempt re-runs on a fresh transaction.
    async fn reserve_with_retry(
        &self,
        request: &ReserveRequest,
        idempotency_key: Option<&str>,
    ) -> Result<Reservation, QuotaError> {
        let mut attempt = 0;
        loop {
            match self.reserve_once(request, idempotency_key).await {
                Ok(reservation) => return Ok(reservation),
                Err(error @ QuotaError::Unavailable(_)) if attempt < INSERT_RETRIES => {
                    attempt += 1;
                    tracing::warn!(
                        error = %error,
                        attempt,
                        "quota reserve retrying after a concurrent store conflict"
                    );
                }
                Err(error) => return Err(error),
            }
        }
    }
}

#[async_trait]
impl IQuotaStore for EfQuotaStore {
    async fn reserve(&self, request: ReserveRequest) -> Result<Reservation, QuotaError> {
        Self::validate(&request)?;
        self.reserve_with_retry(&request, None).await
    }

    async fn reserve_idempotent(
        &self,
        request: ReserveRequest,
        idempotency_key: &str,
    ) -> Result<Reservation, QuotaError> {
        Self::validate(&request)?;
        let trimmed = idempotency_key.trim();
        if trimmed.is_empty() {
            return Err(QuotaError::Invalid(
                "idempotency key must not be empty".to_string(),
            ));
        }
        if trimmed.chars().count() > IDEMPOTENCY_KEY_MAX_LEN {
            return Err(QuotaError::Invalid(format!(
                "idempotency key must not exceed {IDEMPOTENCY_KEY_MAX_LEN} characters"
            )));
        }
        self.reserve_with_retry(&request, Some(trimmed)).await
    }

    async fn settle(
        &self,
        reservation: Reservation,
        usage: Usage,
        cost_micros: u64,
    ) -> Result<(), QuotaError> {
        let mut ctx = self.context()?;
        let encoded = encode_key(&reservation.key);
        let now_secs = unix_secs(SystemTime::now());
        let actual_tokens = usage.total_tokens() as i64;
        let actual_cost = cost_micros as i64;
        let settled_topic = self.options.settled_topic.clone();

        ctx.use_transaction_generic(|ctx| {
            let encoded = encoded.clone();
            let reservation = reservation.clone();
            Box::pin(async move {
                let Some(lease) =
                    EfQuotaStore::load_active_lease(ctx, &reservation.lease_id).await?
                else {
                    return Ok(());
                };
                if lease.status != LEASE_ACTIVE {
                    // Already settled/released/expired: idempotent no-op.
                    return Ok(());
                }

                let reserved_tokens = lease.reserved_tokens;
                let reserved_cost = lease.reserved_cost_micros;
                let streams = i64::from(lease.concurrency_streams);
                let encoded_key = encoded.as_str();

                linq!(ctx.set::<QuotaLeaseEntity>(), |row: QuotaLeaseEntity| row
                    .lease_id
                    == reservation.lease_id
                    && row.status == LEASE_ACTIVE)
                .execute_update()
                .set_column(QuotaLeaseEntity::COLUMN_STATUS, LEASE_SETTLED)
                .execute()
                .await?;

                if streams > 0 {
                    linq!(
                        ctx.set::<QuotaCounterEntity>(),
                        |counter: QuotaCounterEntity| counter.key == encoded_key
                            && counter.window_kind == WINDOW_CONCURRENCY
                            && counter.window_start == 0
                    )
                    .execute_update()
                    .decrement(QuotaCounterEntity::COLUMN_CONCURRENT, streams)
                    .execute()
                    .await?;
                }

                let minute_start = (now_secs / 60) * 60;
                let day_start = (now_secs / 86_400) * 86_400;
                EfQuotaStore::adjust_counter(
                    ctx,
                    encoded_key,
                    WINDOW_MINUTE,
                    minute_start,
                    QuotaCounterEntity::COLUMN_TOKENS,
                    reserved_tokens,
                    actual_tokens,
                )
                .await?;
                EfQuotaStore::adjust_counter(
                    ctx,
                    encoded_key,
                    WINDOW_DAY,
                    day_start,
                    QuotaCounterEntity::COLUMN_TOKENS,
                    reserved_tokens,
                    actual_tokens,
                )
                .await?;
                EfQuotaStore::adjust_counter(
                    ctx,
                    encoded_key,
                    WINDOW_BUDGET,
                    0,
                    QuotaCounterEntity::COLUMN_COST_MICROS,
                    reserved_cost,
                    actual_cost,
                )
                .await?;

                if let Some(topic) = &settled_topic {
                    let payload = serde_json::to_string(&SettledPayload {
                        lease_id: &lease.lease_id,
                        key: encoded_key,
                        reservation_id: &lease.lease_id,
                        charge_id: None,
                        usage: &usage,
                        cost_micros,
                    })
                    .map_err(|error| {
                        TxError::Domain(QuotaError::Unavailable(format!(
                            "failed to encode the settled outbox event: {error}"
                        )))
                    })?;
                    // Same transaction: the outbox row rolls back with the settlement.
                    ctx.enqueue_outbox_wire(&lease.lease_id, topic, &payload)?;
                }

                ctx.save_changes().await?;
                Ok(())
            })
        })
        .await
        .map_err(into_quota)?;

        Ok(())
    }

    async fn release(&self, reservation: Reservation) -> Result<(), QuotaError> {
        let mut ctx = self.context()?;
        let encoded = encode_key(&reservation.key);
        let now_secs = unix_secs(SystemTime::now());

        ctx.use_transaction_generic(|ctx| {
            let encoded = encoded.clone();
            let reservation = reservation.clone();
            Box::pin(async move {
                let Some(lease) =
                    EfQuotaStore::load_active_lease(ctx, &reservation.lease_id).await?
                else {
                    return Ok(());
                };
                if lease.status != LEASE_ACTIVE {
                    return Ok(());
                }

                let reserved_tokens = lease.reserved_tokens;
                let reserved_cost = lease.reserved_cost_micros;
                let streams = i64::from(lease.concurrency_streams);
                let encoded_key = encoded.as_str();

                linq!(ctx.set::<QuotaLeaseEntity>(), |row: QuotaLeaseEntity| row
                    .lease_id
                    == reservation.lease_id
                    && row.status == LEASE_ACTIVE)
                .execute_update()
                .set_column(QuotaLeaseEntity::COLUMN_STATUS, LEASE_RELEASED)
                .execute()
                .await?;

                if streams > 0 {
                    linq!(
                        ctx.set::<QuotaCounterEntity>(),
                        |counter: QuotaCounterEntity| counter.key == encoded_key
                            && counter.window_kind == WINDOW_CONCURRENCY
                            && counter.window_start == 0
                    )
                    .execute_update()
                    .decrement(QuotaCounterEntity::COLUMN_CONCURRENT, streams)
                    .execute()
                    .await?;
                }

                let minute_start = (now_secs / 60) * 60;
                let day_start = (now_secs / 86_400) * 86_400;
                EfQuotaStore::adjust_counter(
                    ctx,
                    encoded_key,
                    WINDOW_MINUTE,
                    minute_start,
                    QuotaCounterEntity::COLUMN_TOKENS,
                    reserved_tokens,
                    0,
                )
                .await?;
                EfQuotaStore::adjust_counter(
                    ctx,
                    encoded_key,
                    WINDOW_DAY,
                    day_start,
                    QuotaCounterEntity::COLUMN_TOKENS,
                    reserved_tokens,
                    0,
                )
                .await?;
                EfQuotaStore::adjust_counter(
                    ctx,
                    encoded_key,
                    WINDOW_BUDGET,
                    0,
                    QuotaCounterEntity::COLUMN_COST_MICROS,
                    reserved_cost,
                    0,
                )
                .await?;

                ctx.save_changes().await?;
                Ok(())
            })
        })
        .await
        .map_err(into_quota)?;

        Ok(())
    }
}

impl EfQuotaStore {
    /// Reclaim every active lease expired by `now`: release its slot, refund
    /// nothing of the estimate (conservative), and mark it `expired`. Returns
    /// the number of reclaimed leases. Idempotent: already-expired leases are
    /// not touched again.
    pub async fn expire_stale(&self, now: SystemTime) -> Result<usize, QuotaError> {
        let now_secs = unix_secs(now);
        let mut ctx = self.context()?;

        let reclaimed = ctx
            .use_transaction_generic(|ctx| {
                Box::pin(async move {
                    let expired = linq!(
                        ctx.set::<QuotaLeaseEntity>(),
                        |lease: QuotaLeaseEntity| lease.status == LEASE_ACTIVE
                            && lease.expires_at <= now_secs
                    )
                    .to_list()
                    .await?;
                    let count = expired.len();
                    for lease in expired {
                        let streams = i64::from(lease.concurrency_streams);
                        if streams > 0 {
                            linq!(
                                ctx.set::<QuotaCounterEntity>(),
                                |counter: QuotaCounterEntity| counter.key == lease.key
                                    && counter.window_kind == WINDOW_CONCURRENCY
                                    && counter.window_start == 0
                            )
                            .execute_update()
                            .decrement(QuotaCounterEntity::COLUMN_CONCURRENT, streams)
                            .execute()
                            .await?;
                        }
                        linq!(ctx.set::<QuotaLeaseEntity>(), |row: QuotaLeaseEntity| row
                            .lease_id
                            == lease.lease_id
                            && row.status == LEASE_ACTIVE)
                        .execute_update()
                        .set_column(QuotaLeaseEntity::COLUMN_STATUS, LEASE_EXPIRED)
                        .execute()
                        .await?;
                    }
                    Ok(count)
                })
            })
            .await
            .map_err(into_quota)?;

        Ok(reclaimed)
    }

    /// Replay the active reservation for `(key, idempotency_key)`, if one is
    /// still held. `None` when no active lease matches (the caller reserves
    /// again).
    pub async fn replay(
        &self,
        key: &QuotaKey,
        idempotency_key: &str,
    ) -> Result<Option<Reservation>, QuotaError> {
        let mut ctx = self.context()?;
        let encoded = encode_key(key);
        let lease = EfQuotaStore::find_active_replay(&mut ctx, &encoded, idempotency_key)
            .await
            .map_err(|error| QuotaError::Unavailable(error.to_string()))?;
        Ok(lease.map(|lease| lease_to_reservation(key, lease)))
    }
}

/// Outbox payload for a settled lease.
#[derive(Serialize)]
struct SettledPayload<'a> {
    /// Lease id of the settled reservation.
    lease_id: &'a str,
    /// Encoded quota identity.
    key: &'a str,
    /// Reservation id mirrored from the lease id.
    reservation_id: &'a str,
    /// Ledger charge id; this crate ships no ledger, so it stays `None`.
    charge_id: Option<&'a str>,
    /// Real usage reported by the provider.
    usage: &'a Usage,
    /// Real cost in micro-USD.
    cost_micros: u64,
}

/// Atomically increment one counter column on one window row.
async fn bump(
    ctx: &mut DbContext,
    key: &str,
    window_kind: &str,
    window_start: i64,
    column: &'static str,
    by: i64,
) -> EFResult<()> {
    if by == 0 {
        return Ok(());
    }
    linq!(
        ctx.set::<QuotaCounterEntity>(),
        |counter: QuotaCounterEntity| counter.key == key
            && counter.window_kind == window_kind
            && counter.window_start == window_start
    )
    .execute_update()
    .increment(column, by)
    .execute()
    .await?;
    Ok(())
}

fn check_requests(
    limit: Option<u64>,
    current: i64,
    window_start: i64,
    now: i64,
) -> Result<(), QuotaError> {
    let Some(limit) = limit else { return Ok(()) };
    if (current as u64).saturating_add(1) > limit {
        Err(QuotaError::Exceeded {
            dimension: QuotaDimension::RequestsPerMinute,
            limit,
            retry_after: Some(minute_retry_after(window_start, now)),
        })
    } else {
        Ok(())
    }
}

fn check_tokens(
    limit: Option<u64>,
    current: i64,
    estimated: u64,
    dimension: QuotaDimension,
    window_start: i64,
    now: i64,
) -> Result<(), QuotaError> {
    let Some(limit) = limit else { return Ok(()) };
    if (current as u64).saturating_add(estimated) > limit {
        let retry_after = match dimension {
            QuotaDimension::TokensPerDay => Some(day_retry_after(now)),
            _ => Some(minute_retry_after(window_start, now)),
        };
        Err(QuotaError::Exceeded {
            dimension,
            limit,
            retry_after,
        })
    } else {
        Ok(())
    }
}

fn check_concurrency(limit: Option<u32>, current: i64, streams: u32) -> Result<(), QuotaError> {
    let Some(limit) = limit else { return Ok(()) };
    if (current as u64).saturating_add(streams as u64) > limit as u64 {
        Err(QuotaError::Exceeded {
            dimension: QuotaDimension::ConcurrentStreams,
            limit: u64::from(limit),
            retry_after: None,
        })
    } else {
        Ok(())
    }
}

fn check_budget(limit: Option<u64>, current: i64, estimated: u64) -> Result<(), QuotaError> {
    let Some(limit) = limit else { return Ok(()) };
    if (current as u64).saturating_add(estimated) > limit {
        Err(QuotaError::Exceeded {
            dimension: QuotaDimension::Budget,
            limit,
            retry_after: None,
        })
    } else {
        Ok(())
    }
}

fn minute_retry_after(window_start: i64, now: i64) -> Duration {
    let elapsed = (now - window_start).max(0);
    Duration::from_secs(60u64.saturating_sub(elapsed as u64).max(1))
}

fn day_retry_after(now: i64) -> Duration {
    let seconds_today = (now % 86_400).max(0);
    Duration::from_secs(86_400u64.saturating_sub(seconds_today as u64).max(1))
}

fn encode_key(key: &QuotaKey) -> String {
    format!("{}:{}:{}", key.tenant_id, key.key_id, key.model)
}

fn lease_to_reservation(key: &QuotaKey, lease: QuotaLeaseEntity) -> Reservation {
    Reservation {
        lease_id: lease.lease_id,
        key: key.clone(),
        reserved_tokens: lease.reserved_tokens.max(0) as u64,
        reserved_cost_micros: lease.reserved_cost_micros.max(0) as u64,
        concurrency_streams: lease.concurrency_streams.max(0) as u32,
        lease_ttl: DEFAULT_LEASE_TTL,
    }
}

fn unix_secs(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Map the transaction error onto the quota error surface.
fn into_quota(error: TxError) -> QuotaError {
    match error {
        TxError::Domain(domain) => domain,
        TxError::Ef(error) => QuotaError::Unavailable(error.to_string()),
    }
}
