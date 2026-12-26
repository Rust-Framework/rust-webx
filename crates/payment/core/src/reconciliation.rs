//! Reconciliation port, normalized settlement records and the pure matching
//! engine (UP-PAY-03, M4).
//!
//! This module owns the provider-neutral settlement model, the comparison
//! rules and the pure matching function only. Channel settlement adapters
//! (Stripe balance transactions, Alipay/WeChat settlement statements, ...) are
//! later slices: they project provider statements into [`SettlementRecord`]
//! through [`ISettlementSource`]. The core never depends on a channel DTO, and
//! this slice ships no adapter implementation ("port first, adapter later").
//!
//! Time follows the existing payment model: Unix seconds as `i64`, matching
//! [`PaymentEvent::occurred_at`](crate::PaymentEvent). Money already carries its
//! ISO 4217 currency, so records do not duplicate a currency field.

use std::collections::BTreeMap;

use async_trait::async_trait;

use crate::error::PaymentError;
use crate::ids::ProviderId;
use crate::money::Money;
use crate::scope::PaymentScope;

/// Granularity covered by one settlement record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SettlementKind {
    /// A captured charge.
    Charge,
    /// A refund.
    Refund,
    /// A dispute / chargeback.
    Dispute,
    /// A payout to a bank account.
    Payout,
    /// A provider fee line.
    Fee,
    /// A manual ledger adjustment / correction.
    Adjustment,
}

impl SettlementKind {
    /// Stable wire name.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Charge => "charge",
            Self::Refund => "refund",
            Self::Dispute => "dispute",
            Self::Payout => "payout",
            Self::Fee => "fee",
            Self::Adjustment => "adjustment",
        }
    }
}

/// Three-state settlement model: every record is in exactly one state.
///
/// The three states are exhaustive and independent from the payment/refund
/// lifecycle enums: a settlement line can still be pending, be settled, or
/// have failed/reversed. A [`Pending`](Self::Pending) record is still
/// compared for existence and amount; a [`Failed`](Self::Failed) record is a
/// failed settlement, not a missing record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SettlementStatus {
    /// Record observed, settlement not finalized.
    Pending,
    /// Funds settled on both sides.
    Settled,
    /// Settlement failed or reversed.
    Failed,
}

impl SettlementStatus {
    /// Stable wire name.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Settled => "settled",
            Self::Failed => "failed",
        }
    }
}

/// Normalized single settlement / reconciliation record.
///
/// Produced by a channel adapter from its settlement statement and consumed by
/// the core comparison engine. Fields are private; construction goes through
/// [`SettlementRecord::builder`] so the invariants below are checked once in
/// [`SettlementRecordBuilder::build`]. Amounts are integer minor units carried
/// by [`Money`]; references are provider-side identifiers, never credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettlementRecord {
    provider: ProviderId,
    scope: Option<PaymentScope>,
    kind: SettlementKind,
    status: SettlementStatus,
    provider_ref: String,
    charge_id: Option<String>,
    provider_refund_id: Option<String>,
    provider_dispute_id: Option<String>,
    amount: Money,
    fee: Option<Money>,
    net: Option<Money>,
    occurred_at: i64,
    settled_at: Option<i64>,
}

impl SettlementRecord {
    /// Start a builder with the required fields.
    ///
    /// Required: `provider`, `kind`, `status`, `provider_ref`, `amount`,
    /// `occurred_at`. Optional fields are attached with `with_*` setters;
    /// invariants are enforced in [`SettlementRecordBuilder::build`].
    pub fn builder(
        provider: ProviderId,
        kind: SettlementKind,
        status: SettlementStatus,
        provider_ref: impl Into<String>,
        amount: Money,
        occurred_at: i64,
    ) -> SettlementRecordBuilder {
        SettlementRecordBuilder {
            provider,
            scope: None,
            kind,
            status,
            provider_ref: provider_ref.into(),
            charge_id: None,
            provider_refund_id: None,
            provider_dispute_id: None,
            amount,
            fee: None,
            net: None,
            occurred_at,
            settled_at: None,
        }
    }

    /// Provider that owns the record.
    pub fn provider(&self) -> &ProviderId {
        &self.provider
    }

    /// Trusted runtime scope, when the projection carried one.
    pub fn scope(&self) -> Option<&PaymentScope> {
        self.scope.as_ref()
    }

    /// Settlement granularity.
    pub fn kind(&self) -> SettlementKind {
        self.kind
    }

    /// Settlement three-state status.
    pub fn status(&self) -> SettlementStatus {
        self.status
    }

    /// Provider-side settlement/transaction reference (same reference domain as
    /// `PaymentEvent.provider_*_id`).
    pub fn provider_ref(&self) -> &str {
        &self.provider_ref
    }

    /// Local/merchant charge id, when known.
    pub fn charge_id(&self) -> Option<&str> {
        self.charge_id.as_deref()
    }

    /// Provider-side refund id, when the record belongs to a refund.
    pub fn provider_refund_id(&self) -> Option<&str> {
        self.provider_refund_id.as_deref()
    }

    /// Provider-side dispute id, when the record belongs to a dispute.
    pub fn provider_dispute_id(&self) -> Option<&str> {
        self.provider_dispute_id.as_deref()
    }

    /// Gross amount in minor units.
    pub fn amount(&self) -> &Money {
        &self.amount
    }

    /// Provider fee, when the statement exposes one.
    pub fn fee(&self) -> Option<&Money> {
        self.fee.as_ref()
    }

    /// Net amount after fee, when the statement exposes one.
    pub fn net(&self) -> Option<&Money> {
        self.net.as_ref()
    }

    /// Observation time (Unix seconds).
    pub fn occurred_at(&self) -> i64 {
        self.occurred_at
    }

    /// Settlement completion time (Unix seconds), when known.
    pub fn settled_at(&self) -> Option<i64> {
        self.settled_at
    }

    fn primary_key(&self) -> PrimaryKey {
        PrimaryKey {
            provider: self.provider.clone(),
            kind: self.kind,
            provider_ref: self.provider_ref.clone(),
        }
    }

    fn fallback_key(&self) -> Option<FallbackKey> {
        if self.charge_id.is_none()
            && self.provider_refund_id.is_none()
            && self.provider_dispute_id.is_none()
        {
            return None;
        }
        Some(FallbackKey {
            kind: self.kind,
            charge_id: self.charge_id.clone(),
            provider_refund_id: self.provider_refund_id.clone(),
            provider_dispute_id: self.provider_dispute_id.clone(),
        })
    }
}

/// Builder for [`SettlementRecord`].
///
/// Required fields are passed to [`SettlementRecord::builder`]; optional
/// fields are mounted through `with_*` setters. The builder returns
/// [`PaymentError::Validation`] from [`build`](Self::build) instead of
/// panicking, so invalid records are rejected at construction time rather than
/// at comparison time.
pub struct SettlementRecordBuilder {
    provider: ProviderId,
    scope: Option<PaymentScope>,
    kind: SettlementKind,
    status: SettlementStatus,
    provider_ref: String,
    charge_id: Option<String>,
    provider_refund_id: Option<String>,
    provider_dispute_id: Option<String>,
    amount: Money,
    fee: Option<Money>,
    net: Option<Money>,
    occurred_at: i64,
    settled_at: Option<i64>,
}

impl SettlementRecordBuilder {
    /// Attach the runtime scope.
    pub fn with_scope(mut self, scope: PaymentScope) -> Self {
        self.scope = Some(scope);
        self
    }

    /// Attach the local/merchant charge id.
    pub fn with_charge_id(mut self, id: impl Into<String>) -> Self {
        self.charge_id = Some(id.into());
        self
    }

    /// Attach the provider-side refund id.
    pub fn with_provider_refund_id(mut self, id: impl Into<String>) -> Self {
        self.provider_refund_id = Some(id.into());
        self
    }

    /// Attach the provider-side dispute id.
    pub fn with_provider_dispute_id(mut self, id: impl Into<String>) -> Self {
        self.provider_dispute_id = Some(id.into());
        self
    }

    /// Attach the provider fee.
    pub fn with_fee(mut self, fee: Money) -> Self {
        self.fee = Some(fee);
        self
    }

    /// Attach the net amount after fee.
    pub fn with_net(mut self, net: Money) -> Self {
        self.net = Some(net);
        self
    }

    /// Attach the settlement completion time (Unix seconds).
    pub fn with_settled_at(mut self, settled_at: i64) -> Self {
        self.settled_at = Some(settled_at);
        self
    }

    /// Validate the invariants and build the record.
    ///
    /// Errors:
    /// * `provider_ref` is empty or contains control characters;
    /// * `fee`/`net` currency differs from the `amount` currency.
    pub fn build(self) -> Result<SettlementRecord, PaymentError> {
        let provider_ref = self.provider_ref.trim();
        if provider_ref.is_empty() {
            return Err(PaymentError::validation("provider_ref must not be empty"));
        }
        if provider_ref.chars().any(char::is_control) {
            return Err(PaymentError::validation(
                "provider_ref must not contain control characters",
            ));
        }
        if let Some(fee) = self.fee {
            if fee.currency != self.amount.currency {
                return Err(PaymentError::validation(
                    "fee currency must match amount currency",
                ));
            }
        }
        if let Some(net) = self.net {
            if net.currency != self.amount.currency {
                return Err(PaymentError::validation(
                    "net currency must match amount currency",
                ));
            }
        }
        Ok(SettlementRecord {
            provider: self.provider,
            scope: self.scope,
            kind: self.kind,
            status: self.status,
            provider_ref: provider_ref.to_string(),
            charge_id: self.charge_id,
            provider_refund_id: self.provider_refund_id,
            provider_dispute_id: self.provider_dispute_id,
            amount: self.amount,
            fee: self.fee,
            net: self.net,
            occurred_at: self.occurred_at,
            settled_at: self.settled_at,
        })
    }
}

/// Query sent to [`ISettlementSource::fetch_settlements`].
///
/// All filters are optional; an empty query asks the source for its default
/// time range. `cursor` is an opaque continuation token echoed back by the
/// source; the core does not parse it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettlementQuery {
    provider: Option<ProviderId>,
    scope: Option<PaymentScope>,
    from: Option<i64>,
    to: Option<i64>,
    cursor: Option<String>,
}

impl SettlementQuery {
    /// An empty query (no provider, scope, time range or cursor).
    pub fn new() -> Self {
        Self {
            provider: None,
            scope: None,
            from: None,
            to: None,
            cursor: None,
        }
    }

    /// Restrict to one provider.
    pub fn with_provider(mut self, provider: ProviderId) -> Self {
        self.provider = Some(provider);
        self
    }

    /// Restrict to one runtime scope.
    pub fn with_scope(mut self, scope: PaymentScope) -> Self {
        self.scope = Some(scope);
        self
    }

    /// Inclusive lower bound (Unix seconds).
    pub fn with_from(mut self, from: i64) -> Self {
        self.from = Some(from);
        self
    }

    /// Inclusive upper bound (Unix seconds).
    pub fn with_to(mut self, to: i64) -> Self {
        self.to = Some(to);
        self
    }

    /// Opaque pagination cursor.
    pub fn with_cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }

    /// Provider filter, when set.
    pub fn provider(&self) -> Option<&ProviderId> {
        self.provider.as_ref()
    }

    /// Scope filter, when set.
    pub fn scope(&self) -> Option<&PaymentScope> {
        self.scope.as_ref()
    }

    /// Inclusive lower bound (Unix seconds).
    pub fn from(&self) -> Option<i64> {
        self.from
    }

    /// Inclusive upper bound (Unix seconds).
    pub fn to(&self) -> Option<i64> {
        self.to
    }

    /// Opaque pagination cursor.
    pub fn cursor(&self) -> Option<&str> {
        self.cursor.as_deref()
    }
}

impl Default for SettlementQuery {
    fn default() -> Self {
        Self::new()
    }
}

/// One page of settlement records returned by an [`ISettlementSource`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettlementBatch {
    /// Records on this page.
    pub records: Vec<SettlementRecord>,
    /// Continuation cursor for the next page; `None` means no more pages.
    pub next_cursor: Option<String>,
}

impl SettlementBatch {
    /// Build a batch from records and an optional continuation cursor.
    pub fn new(records: Vec<SettlementRecord>, next_cursor: Option<String>) -> Self {
        Self {
            records,
            next_cursor,
        }
    }
}

/// Channel-side settlement data source port.
///
/// A later adapter implements this by reading the provider's settlement
/// statement (balance transactions, payout reports, fee ledgers) and projecting
/// it into [`SettlementRecord`]. The port is object-safe (`&self` receiver,
/// [`PaymentError`] error type) and usable as `Arc<dyn ISettlementSource>`.
#[async_trait]
pub trait ISettlementSource: Send + Sync {
    /// Fetch one page of settlement records matching `query`.
    ///
    /// Transport/protocol failures propagate as [`PaymentError`]; an empty page
    /// with `next_cursor = None` is a normal successful result. The source
    /// honors `query.cursor` for pagination; it must not invent records to
    /// satisfy a filter.
    async fn fetch_settlements(
        &self,
        query: &SettlementQuery,
    ) -> Result<SettlementBatch, PaymentError>;
}

/// Which compared field a [`SettlementDiff`] describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettlementDiffField {
    /// Record kind differs.
    Kind,
    /// Three-state status differs.
    Status,
    /// Gross amount differs beyond the configured tolerance.
    Amount,
    /// Fee differs.
    Fee,
    /// Net amount differs.
    Net,
    /// Currency differs.
    Currency,
    /// Occurrence/settlement time differs.
    OccurredAt,
}

impl SettlementDiffField {
    /// Stable wire name.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Kind => "kind",
            Self::Status => "status",
            Self::Amount => "amount",
            Self::Fee => "fee",
            Self::Net => "net",
            Self::Currency => "currency",
            Self::OccurredAt => "occurred_at",
        }
    }
}

/// One field-level difference between a paired local and provider record.
///
/// `local`/`provider` are operator-facing labels (amounts, codes, status names,
/// timestamps); they carry no credentials or raw provider payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettlementDiff {
    /// Compared field.
    pub field: SettlementDiffField,
    /// Local side label.
    pub local: String,
    /// Provider side label.
    pub provider: String,
}

/// Outcome of pairing one local record with one provider record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatchVerdict {
    /// Both sides agree on every compared field.
    Matched,
    /// Both sides exist but one or more fields differ.
    Mismatched {
        /// Field-level differences, one per divergent field.
        differences: Vec<SettlementDiff>,
    },
    /// The record exists only on one side.
    Unmatched,
}

/// One reconciled pair (or single-side record) in the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconciliationItem {
    /// Local record, when present.
    pub local: Option<SettlementRecord>,
    /// Provider record, when present.
    pub provider: Option<SettlementRecord>,
    /// Pairing verdict.
    pub verdict: MatchVerdict,
}

/// Comparison knobs for [`reconcile`](reconcile).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileOptions {
    /// Allowed gross-amount difference in minor units (non-negative). The
    /// tolerance applies to the gross amount only; fee/net/status/currency
    /// comparisons are exact.
    pub amount_tolerance_minor: i64,
    /// Whether [`SettlementStatus`] is compared (default `true`).
    pub compare_status: bool,
    /// Whether fee and net are compared (default `true`).
    pub compare_fee: bool,
    /// Whether occurrence/settlement times are compared (default `false`).
    pub compare_times: bool,
}

impl Default for ReconcileOptions {
    fn default() -> Self {
        Self {
            amount_tolerance_minor: 0,
            compare_status: true,
            compare_fee: true,
            compare_times: false,
        }
    }
}

impl ReconcileOptions {
    /// Default options (exact amount match, compare status and fee, skip times).
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the gross-amount tolerance in minor units. Negative values are
    /// clamped to zero.
    pub fn with_amount_tolerance_minor(mut self, minor: i64) -> Self {
        self.amount_tolerance_minor = minor.max(0);
        self
    }

    /// Toggle status comparison.
    pub fn with_compare_status(mut self, compare: bool) -> Self {
        self.compare_status = compare;
        self
    }

    /// Toggle fee/net comparison.
    pub fn with_compare_fee(mut self, compare: bool) -> Self {
        self.compare_fee = compare;
        self
    }

    /// Toggle occurrence/settlement time comparison.
    pub fn with_compare_times(mut self, compare: bool) -> Self {
        self.compare_times = compare;
        self
    }
}

/// Outcome of reconciling a local record slice against a provider slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconciliationReport {
    /// Pairs that agreed on every compared field.
    pub matched: usize,
    /// Pairs that exist on both sides but differ in at least one field.
    pub mismatched: usize,
    /// Records present locally only.
    pub local_only: usize,
    /// Records present on the provider side only.
    pub provider_only: usize,
    /// Every reconciled item, local-side records first in input order, then
    /// provider-only records in provider input order.
    pub items: Vec<ReconciliationItem>,
}

impl ReconciliationReport {
    /// Whether the report has no mismatched or single-side records: every
    /// local record was paired and every paired record matched.
    pub fn is_clean(&self) -> bool {
        self.mismatched == 0 && self.local_only == 0 && self.provider_only == 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PrimaryKey {
    provider: ProviderId,
    kind: SettlementKind,
    provider_ref: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct FallbackKey {
    kind: SettlementKind,
    charge_id: Option<String>,
    provider_refund_id: Option<String>,
    provider_dispute_id: Option<String>,
}

/// Pure, deterministic matching engine.
///
/// Pairing order:
/// 1. **Primary key** `(provider, kind, provider_ref)`.
/// 2. **Fallback key** `(kind, charge_id, provider_refund_id,
///    provider_dispute_id)`, used only for records the primary phase left
///    unpaired; records without any of the three references cannot fall back.
/// 3. Remaining records are `local_only` / `provider_only`.
///
/// Duplicate keys are not deduplicated: records sharing one key pair in
/// stable input order (first local with first provider, second with second,
/// ...); excess duplicates are reported single-side. The result never depends
/// on map iteration order.
///
/// Comparison rules: currency must match; the gross amount is compared in
/// minor units with `amount_tolerance_minor`; status, fee, net and times are
/// gated by the corresponding [`ReconcileOptions`] flags.
pub fn reconcile(
    local: &[SettlementRecord],
    provider: &[SettlementRecord],
    opts: ReconcileOptions,
) -> ReconciliationReport {
    let mut local_used = vec![false; local.len()];
    let mut provider_used = vec![false; provider.len()];
    let mut pair_of_local: BTreeMap<usize, usize> = BTreeMap::new();

    // Primary phase: (provider, kind, provider_ref).
    let mut local_primary: BTreeMap<PrimaryKey, Vec<usize>> = BTreeMap::new();
    for (idx, record) in local.iter().enumerate() {
        local_primary
            .entry(record.primary_key())
            .or_default()
            .push(idx);
    }
    let mut provider_primary: BTreeMap<PrimaryKey, Vec<usize>> = BTreeMap::new();
    for (idx, record) in provider.iter().enumerate() {
        provider_primary
            .entry(record.primary_key())
            .or_default()
            .push(idx);
    }
    for (key, locs) in &local_primary {
        if let Some(prov) = provider_primary.get(key) {
            for (l, p) in locs.iter().zip(prov.iter()) {
                pair_of_local.insert(*l, *p);
                local_used[*l] = true;
                provider_used[*p] = true;
            }
        }
    }

    // Fallback phase: (kind, charge_id, provider_refund_id, provider_dispute_id).
    let mut local_fallback: BTreeMap<FallbackKey, Vec<usize>> = BTreeMap::new();
    for (idx, record) in local.iter().enumerate() {
        if local_used[idx] {
            continue;
        }
        if let Some(key) = record.fallback_key() {
            local_fallback.entry(key).or_default().push(idx);
        }
    }
    let mut provider_fallback: BTreeMap<FallbackKey, Vec<usize>> = BTreeMap::new();
    for (idx, record) in provider.iter().enumerate() {
        if provider_used[idx] {
            continue;
        }
        if let Some(key) = record.fallback_key() {
            provider_fallback.entry(key).or_default().push(idx);
        }
    }
    for (key, locs) in &local_fallback {
        if let Some(prov) = provider_fallback.get(key) {
            for (l, p) in locs.iter().zip(prov.iter()) {
                pair_of_local.insert(*l, *p);
                local_used[*l] = true;
                provider_used[*p] = true;
            }
        }
    }

    let mut matched = 0usize;
    let mut mismatched = 0usize;
    let mut local_only = 0usize;
    let mut provider_only = 0usize;
    let mut items: Vec<ReconciliationItem> = Vec::new();

    // Local side in original input order: paired first, then local-only.
    for (idx, local_record) in local.iter().enumerate() {
        if let Some(&provider_idx) = pair_of_local.get(&idx) {
            let provider_record = &provider[provider_idx];
            let differences = compare(local_record, provider_record, &opts);
            let verdict = if differences.is_empty() {
                matched += 1;
                MatchVerdict::Matched
            } else {
                mismatched += 1;
                MatchVerdict::Mismatched { differences }
            };
            items.push(ReconciliationItem {
                local: Some(local_record.clone()),
                provider: Some(provider_record.clone()),
                verdict,
            });
        } else {
            local_only += 1;
            items.push(ReconciliationItem {
                local: Some(local_record.clone()),
                provider: None,
                verdict: MatchVerdict::Unmatched,
            });
        }
    }

    // Provider-only records in provider input order.
    for (idx, provider_record) in provider.iter().enumerate() {
        if provider_used[idx] {
            continue;
        }
        provider_only += 1;
        items.push(ReconciliationItem {
            local: None,
            provider: Some(provider_record.clone()),
            verdict: MatchVerdict::Unmatched,
        });
    }

    ReconciliationReport {
        matched,
        mismatched,
        local_only,
        provider_only,
        items,
    }
}

fn compare(
    local: &SettlementRecord,
    provider: &SettlementRecord,
    opts: &ReconcileOptions,
) -> Vec<SettlementDiff> {
    let mut diffs: Vec<SettlementDiff> = Vec::new();

    if local.kind != provider.kind {
        diffs.push(SettlementDiff {
            field: SettlementDiffField::Kind,
            local: local.kind.as_str().to_string(),
            provider: provider.kind.as_str().to_string(),
        });
    }

    if local.amount.currency != provider.amount.currency {
        diffs.push(SettlementDiff {
            field: SettlementDiffField::Currency,
            local: local.amount.currency.code().to_string(),
            provider: provider.amount.currency.code().to_string(),
        });
    } else {
        let within_tolerance = match local.amount.minor.checked_sub(provider.amount.minor) {
            Some(delta) => delta.unsigned_abs() <= opts.amount_tolerance_minor.unsigned_abs(),
            None => false,
        };
        if !within_tolerance {
            diffs.push(SettlementDiff {
                field: SettlementDiffField::Amount,
                local: local.amount.to_string(),
                provider: provider.amount.to_string(),
            });
        }
    }

    if opts.compare_status && local.status != provider.status {
        diffs.push(SettlementDiff {
            field: SettlementDiffField::Status,
            local: local.status.as_str().to_string(),
            provider: provider.status.as_str().to_string(),
        });
    }

    if opts.compare_fee {
        match (&local.fee, &provider.fee) {
            (Some(left), Some(right)) => {
                if !left.same_currency(right) || left.minor != right.minor {
                    diffs.push(SettlementDiff {
                        field: SettlementDiffField::Fee,
                        local: left.to_string(),
                        provider: right.to_string(),
                    });
                }
            }
            (None, None) => {}
            (left, right) => diffs.push(SettlementDiff {
                field: SettlementDiffField::Fee,
                local: money_label(left),
                provider: money_label(right),
            }),
        }
        match (&local.net, &provider.net) {
            (Some(left), Some(right)) => {
                if !left.same_currency(right) || left.minor != right.minor {
                    diffs.push(SettlementDiff {
                        field: SettlementDiffField::Net,
                        local: left.to_string(),
                        provider: right.to_string(),
                    });
                }
            }
            (None, None) => {}
            (left, right) => diffs.push(SettlementDiff {
                field: SettlementDiffField::Net,
                local: money_label(left),
                provider: money_label(right),
            }),
        }
    }

    if opts.compare_times {
        if local.occurred_at != provider.occurred_at {
            diffs.push(SettlementDiff {
                field: SettlementDiffField::OccurredAt,
                local: local.occurred_at.to_string(),
                provider: provider.occurred_at.to_string(),
            });
        }
        match (local.settled_at, provider.settled_at) {
            (Some(left), Some(right)) if left != right => diffs.push(SettlementDiff {
                field: SettlementDiffField::OccurredAt,
                local: left.to_string(),
                provider: right.to_string(),
            }),
            (None, None) => {}
            (left, right) => diffs.push(SettlementDiff {
                field: SettlementDiffField::OccurredAt,
                local: left.map_or_else(|| "none".to_string(), |value| value.to_string()),
                provider: right.map_or_else(|| "none".to_string(), |value| value.to_string()),
            }),
        }
    }

    diffs
}

fn money_label(money: &Option<Money>) -> String {
    money.map_or_else(|| "none".to_string(), |value| value.to_string())
}
