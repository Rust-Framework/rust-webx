//! Reconciliation port and pure-matcher contract tests (UP-PAY-03, M4).
//!
//! Locks the three-state model, primary/fallback pairing keys, tolerance and
//! comparison flags, single-side reports, deterministic duplicate-key
//! handling, builder validation, object-safe port usage and error pass-through.
//! No channel adapter or network call is involved.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use webx_pay::{
    reconcile, ISettlementSource, MatchVerdict, Money, PaymentError, ProviderId, ReconcileOptions,
    SettlementBatch, SettlementDiffField, SettlementKind, SettlementQuery, SettlementRecord,
    SettlementStatus,
};

const OCCURRED_AT: i64 = 1_700_000_000;

fn charge_record(provider_ref: &str, minor: i64) -> SettlementRecord {
    SettlementRecord::builder(
        ProviderId::Stripe,
        SettlementKind::Charge,
        SettlementStatus::Settled,
        provider_ref,
        Money::cny(minor),
        OCCURRED_AT,
    )
    .build()
    .expect("base record is valid")
}

fn charge_record_with(
    provider_ref: &str,
    minor: i64,
    status: SettlementStatus,
    fee: Option<Money>,
    net: Option<Money>,
) -> SettlementRecord {
    let mut builder = SettlementRecord::builder(
        ProviderId::Stripe,
        SettlementKind::Charge,
        status,
        provider_ref,
        Money::cny(minor),
        OCCURRED_AT,
    );
    if let Some(fee) = fee {
        builder = builder.with_fee(fee);
    }
    if let Some(net) = net {
        builder = builder.with_net(net);
    }
    builder.build().expect("record is valid")
}

#[test]
fn exact_match_is_clean() {
    let local = vec![charge_record("ch_1", 1000)];
    let provider = vec![charge_record("ch_1", 1000)];

    let report = reconcile(&local, &provider, ReconcileOptions::new());

    assert!(report.is_clean());
    assert_eq!(report.matched, 1);
    assert_eq!(report.mismatched, 0);
    assert_eq!(report.local_only, 0);
    assert_eq!(report.provider_only, 0);
}

#[test]
fn amount_one_minor_off_without_tolerance_mismatches() {
    let local = vec![charge_record("ch_1", 1000)];
    let provider = vec![charge_record("ch_1", 1001)];

    let report = reconcile(&local, &provider, ReconcileOptions::new());

    assert!(!report.is_clean());
    assert_eq!(report.matched, 0);
    assert_eq!(report.mismatched, 1);
    let item = &report.items[0];
    let MatchVerdict::Mismatched { differences } = &item.verdict else {
        panic!("expected Mismatched verdict");
    };
    assert!(differences
        .iter()
        .any(|diff| diff.field == SettlementDiffField::Amount));
}

#[test]
fn amount_within_tolerance_matches() {
    let local = vec![charge_record("ch_1", 1000)];
    let provider = vec![charge_record("ch_1", 1001)];
    let opts = ReconcileOptions::new().with_amount_tolerance_minor(1);

    let report = reconcile(&local, &provider, opts);

    assert!(report.is_clean());
    assert_eq!(report.matched, 1);
}

#[test]
fn pending_vs_settled_status_mismatches() {
    let local = vec![charge_record_with(
        "ch_1",
        1000,
        SettlementStatus::Pending,
        None,
        None,
    )];
    let provider = vec![charge_record_with(
        "ch_1",
        1000,
        SettlementStatus::Settled,
        None,
        None,
    )];

    let report = reconcile(&local, &provider, ReconcileOptions::new());

    assert_eq!(report.mismatched, 1);
    let MatchVerdict::Mismatched { differences } = &report.items[0].verdict else {
        panic!("expected Mismatched verdict");
    };
    assert!(differences
        .iter()
        .any(|diff| diff.field == SettlementDiffField::Status));
}

#[test]
fn settled_vs_failed_status_mismatches() {
    let local = vec![charge_record_with(
        "ch_1",
        1000,
        SettlementStatus::Settled,
        None,
        None,
    )];
    let provider = vec![charge_record_with(
        "ch_1",
        1000,
        SettlementStatus::Failed,
        None,
        None,
    )];

    let report = reconcile(&local, &provider, ReconcileOptions::new());

    assert_eq!(report.mismatched, 1);
}

#[test]
fn status_difference_is_skipped_when_compare_status_is_off() {
    let local = vec![charge_record_with(
        "ch_1",
        1000,
        SettlementStatus::Pending,
        None,
        None,
    )];
    let provider = vec![charge_record_with(
        "ch_1",
        1000,
        SettlementStatus::Settled,
        None,
        None,
    )];
    let opts = ReconcileOptions::new().with_compare_status(false);

    let report = reconcile(&local, &provider, opts);

    assert!(report.is_clean());
    assert_eq!(report.matched, 1);
}

#[test]
fn fee_difference_mismatches() {
    let local = vec![charge_record_with(
        "ch_1",
        1000,
        SettlementStatus::Settled,
        Some(Money::cny(10)),
        Some(Money::cny(990)),
    )];
    let provider = vec![charge_record_with(
        "ch_1",
        1000,
        SettlementStatus::Settled,
        Some(Money::cny(12)),
        Some(Money::cny(988)),
    )];

    let report = reconcile(&local, &provider, ReconcileOptions::new());

    let MatchVerdict::Mismatched { differences } = &report.items[0].verdict else {
        panic!("expected Mismatched verdict");
    };
    assert!(differences
        .iter()
        .any(|diff| diff.field == SettlementDiffField::Fee));
    assert!(differences
        .iter()
        .any(|diff| diff.field == SettlementDiffField::Net));
}

#[test]
fn currency_difference_mismatches_even_with_equal_minor() {
    let local = vec![SettlementRecord::builder(
        ProviderId::Stripe,
        SettlementKind::Charge,
        SettlementStatus::Settled,
        "ch_1",
        Money::cny(1000),
        OCCURRED_AT,
    )
    .build()
    .unwrap()];
    let provider = vec![SettlementRecord::builder(
        ProviderId::Stripe,
        SettlementKind::Charge,
        SettlementStatus::Settled,
        "ch_1",
        Money::usd(1000),
        OCCURRED_AT,
    )
    .build()
    .unwrap()];

    let report = reconcile(&local, &provider, ReconcileOptions::new());

    let MatchVerdict::Mismatched { differences } = &report.items[0].verdict else {
        panic!("expected Mismatched verdict");
    };
    assert!(differences
        .iter()
        .any(|diff| diff.field == SettlementDiffField::Currency));
}

#[test]
fn local_only_record_is_unmatched() {
    let local = vec![charge_record("ch_1", 1000), charge_record("ch_2", 500)];
    let provider = vec![charge_record("ch_1", 1000)];

    let report = reconcile(&local, &provider, ReconcileOptions::new());

    assert_eq!(report.matched, 1);
    assert_eq!(report.local_only, 1);
    assert_eq!(report.provider_only, 0);
    let only = &report.items[1];
    assert!(only.local.is_some());
    assert!(only.provider.is_none());
    assert!(matches!(only.verdict, MatchVerdict::Unmatched));
}

#[test]
fn provider_only_record_is_unmatched() {
    let local = vec![charge_record("ch_1", 1000)];
    let provider = vec![
        charge_record("ch_1", 1000),
        charge_record("ch_2", 500),
        charge_record("ch_3", 700),
    ];

    let report = reconcile(&local, &provider, ReconcileOptions::new());

    assert_eq!(report.matched, 1);
    assert_eq!(report.provider_only, 2);
    assert_eq!(report.local_only, 0);
}

#[test]
fn fallback_key_matches_when_provider_ref_differs() {
    let local = SettlementRecord::builder(
        ProviderId::Stripe,
        SettlementKind::Refund,
        SettlementStatus::Settled,
        "local-ref-1",
        Money::cny(300),
        OCCURRED_AT,
    )
    .with_charge_id("ch_1")
    .with_provider_refund_id("re_1")
    .build()
    .unwrap();
    let provider = SettlementRecord::builder(
        ProviderId::Stripe,
        SettlementKind::Refund,
        SettlementStatus::Settled,
        "provider-statement-9",
        Money::cny(300),
        OCCURRED_AT,
    )
    .with_charge_id("ch_1")
    .with_provider_refund_id("re_1")
    .build()
    .unwrap();

    let report = reconcile(&[local], &[provider], ReconcileOptions::new());

    assert!(report.is_clean());
    assert_eq!(report.matched, 1);
}

#[test]
fn duplicate_keys_pair_in_source_order_and_extras_are_single_side() {
    // Two locals share the primary key; two providers share it too.
    let local = vec![charge_record("ch_1", 100), charge_record("ch_1", 200)];
    let provider = vec![charge_record("ch_1", 200), charge_record("ch_1", 100)];

    let report = reconcile(&local, &provider, ReconcileOptions::new());

    // Deterministic zip by input order: both pairs exist, neither side drops a
    // record as single-side; the result does not depend on map iteration.
    assert_eq!(report.mismatched, 2);
    assert_eq!(report.local_only, 0);
    assert_eq!(report.provider_only, 0);

    // Extra duplicates on one side are reported single-side, paired first.
    let local_extra = vec![
        charge_record("ch_1", 100),
        charge_record("ch_1", 200),
        charge_record("ch_1", 300),
    ];
    let provider_extra = vec![charge_record("ch_1", 100), charge_record("ch_1", 200)];
    let report_extra = reconcile(&local_extra, &provider_extra, ReconcileOptions::new());

    assert_eq!(report_extra.matched, 2);
    assert_eq!(report_extra.local_only, 1);
    assert_eq!(report_extra.provider_only, 0);
}

#[test]
fn empty_inputs_are_clean() {
    let report = reconcile(&[], &[], ReconcileOptions::new());

    assert!(report.is_clean());
    assert!(report.items.is_empty());
    assert_eq!(report.matched, 0);
    assert_eq!(report.mismatched, 0);
    assert_eq!(report.local_only, 0);
    assert_eq!(report.provider_only, 0);
}

#[test]
fn builder_rejects_empty_provider_ref() {
    let result = SettlementRecord::builder(
        ProviderId::Stripe,
        SettlementKind::Charge,
        SettlementStatus::Pending,
        "   ",
        Money::cny(100),
        OCCURRED_AT,
    )
    .build();

    let error = result.expect_err("empty provider_ref must be rejected");
    assert!(matches!(error, PaymentError::Validation { .. }));
}

#[test]
fn builder_rejects_fee_currency_mismatch() {
    let result = SettlementRecord::builder(
        ProviderId::Stripe,
        SettlementKind::Charge,
        SettlementStatus::Pending,
        "ch_1",
        Money::cny(100),
        OCCURRED_AT,
    )
    .with_fee(Money::usd(1))
    .build();

    let error = result.expect_err("fee currency mismatch must be rejected");
    assert!(matches!(error, PaymentError::Validation { .. }));
}

#[test]
fn time_comparison_is_off_by_default_and_flags_a_difference_when_enabled() {
    let local = SettlementRecord::builder(
        ProviderId::Stripe,
        SettlementKind::Charge,
        SettlementStatus::Settled,
        "ch_1",
        Money::cny(1000),
        OCCURRED_AT,
    )
    .build()
    .unwrap();
    let provider = SettlementRecord::builder(
        ProviderId::Stripe,
        SettlementKind::Charge,
        SettlementStatus::Settled,
        "ch_1",
        Money::cny(1000),
        OCCURRED_AT + 60,
    )
    .build()
    .unwrap();

    let default_report = reconcile(
        std::slice::from_ref(&local),
        std::slice::from_ref(&provider),
        ReconcileOptions::new(),
    );
    assert!(default_report.is_clean());

    let timed_report = reconcile(
        &[local],
        &[provider],
        ReconcileOptions::new().with_compare_times(true),
    );
    assert_eq!(timed_report.mismatched, 1);
}

/// Settlement source fake: serves queued pages, records every query, and can
/// fail on demand. Held behind `Arc<dyn ISettlementSource>` to lock object
/// safety.
struct FakeSource {
    pages: Mutex<Vec<SettlementBatch>>,
    calls: Mutex<Vec<SettlementQuery>>,
    fail: bool,
}

#[async_trait]
impl ISettlementSource for FakeSource {
    async fn fetch_settlements(
        &self,
        query: &SettlementQuery,
    ) -> Result<SettlementBatch, PaymentError> {
        self.calls.lock().unwrap().push(query.clone());
        if self.fail {
            return Err(PaymentError::unavailable(
                ProviderId::Stripe,
                "statement down",
            ));
        }
        let mut pages = self.pages.lock().unwrap();
        if pages.is_empty() {
            return Ok(SettlementBatch::new(Vec::new(), None));
        }
        Ok(pages.remove(0))
    }
}

#[tokio::test]
async fn settlement_source_is_object_safe_and_passes_cursor_through_pages() {
    let first = SettlementBatch::new(vec![charge_record("ch_1", 1000)], Some("cursor-1".into()));
    let second = SettlementBatch::new(vec![charge_record("ch_2", 500)], None);
    let source = Arc::new(FakeSource {
        pages: Mutex::new(vec![first, second]),
        calls: Mutex::new(Vec::new()),
        fail: false,
    });
    let source_dyn: Arc<dyn ISettlementSource> = source.clone();

    let first_query = SettlementQuery::new().with_provider(ProviderId::Stripe);
    let first_page = source_dyn
        .fetch_settlements(&first_query)
        .await
        .expect("first page succeeds");
    assert_eq!(first_page.records.len(), 1);
    assert_eq!(first_page.next_cursor.as_deref(), Some("cursor-1"));

    let second_query = SettlementQuery::new()
        .with_provider(ProviderId::Stripe)
        .with_cursor("cursor-1");
    let second_page = source_dyn
        .fetch_settlements(&second_query)
        .await
        .expect("second page succeeds");
    assert_eq!(second_page.records.len(), 1);
    assert_eq!(second_page.next_cursor, None);

    let calls = source.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].cursor(), None);
    assert_eq!(calls[1].cursor(), Some("cursor-1"));
    assert_eq!(calls[1].provider(), Some(&ProviderId::Stripe));
}

#[tokio::test]
async fn settlement_source_error_is_propagated_as_payment_error() {
    let source = Arc::new(FakeSource {
        pages: Mutex::new(Vec::new()),
        calls: Mutex::new(Vec::new()),
        fail: true,
    });
    let source_dyn: Arc<dyn ISettlementSource> = source;

    let error = source_dyn
        .fetch_settlements(&SettlementQuery::new())
        .await
        .expect_err("transport/protocol failure propagates");
    assert!(matches!(error, PaymentError::Unavailable { .. }));
    assert_eq!(error.http_status(), 503);
}
