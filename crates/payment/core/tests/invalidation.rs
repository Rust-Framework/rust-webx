//! Contract tests for the controlled cache invalidation entry (UP-PAY-05, 2.17).
//!
//! Locks the eviction / factory-notification semantics per change granularity,
//! observer callback contract, idempotency, and the 2.16-compatible legacy
//! methods.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use webx_pay::{
    IPaymentInvalidationObserver, IPaymentProvider, IPaymentServiceFactory,
    IPaymentWebhookVerifier, PaymentAccount, PaymentConfigChange, PaymentError, PaymentEvent,
    PaymentIntent, PaymentRuntimeOptions, PaymentScope, Payments, ProviderCapabilities, ProviderId,
    WebhookCapability, WebhookPayload,
};

struct FakeVerifier;

#[async_trait]
impl IPaymentWebhookVerifier for FakeVerifier {
    fn provider(&self) -> ProviderId {
        ProviderId::Stripe
    }

    async fn verify(
        &self,
        _scope: &PaymentScope,
        _payload: &WebhookPayload,
    ) -> Result<PaymentEvent, PaymentError> {
        Err(PaymentError::internal("not used"))
    }

    fn ack(&self) -> webx_core::action::Response {
        webx_pay::text_success_ack()
    }
}

struct FakeProvider {
    verifier: FakeVerifier,
}

impl FakeProvider {
    fn new() -> Self {
        Self {
            verifier: FakeVerifier,
        }
    }
}

#[async_trait]
impl IPaymentProvider for FakeProvider {
    fn id(&self) -> ProviderId {
        ProviderId::Stripe
    }

    fn accounts(&self) -> &[PaymentAccount] {
        &[]
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::basic(WebhookCapability::HmacSha256)
    }

    fn validate(&self) -> Result<(), PaymentError> {
        Ok(())
    }

    async fn create_payment(
        &self,
        _scope: &PaymentScope,
        _request: webx_pay::CreatePayment,
    ) -> Result<PaymentIntent, PaymentError> {
        Err(PaymentError::internal("not used"))
    }

    async fn get_payment(
        &self,
        _scope: &PaymentScope,
        order_id: &str,
    ) -> Result<PaymentIntent, PaymentError> {
        Err(PaymentError::not_found(ProviderId::Stripe, order_id))
    }

    fn webhook_verifier(&self) -> &dyn IPaymentWebhookVerifier {
        &self.verifier
    }
}

struct FakeFactory {
    resolves: AtomicUsize,
    invalidations: Mutex<Vec<PaymentScope>>,
}

impl FakeFactory {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            resolves: AtomicUsize::new(0),
            invalidations: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl IPaymentServiceFactory for FakeFactory {
    async fn resolve(
        &self,
        _scope: &PaymentScope,
    ) -> Result<Arc<dyn IPaymentProvider>, PaymentError> {
        self.resolves.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::new(FakeProvider::new()))
    }

    fn invalidate(&self, scope: &PaymentScope) {
        self.invalidations.lock().unwrap().push(scope.clone());
    }
}

struct RecordingObserver {
    calls: Mutex<Vec<(PaymentConfigChange, webx_pay::InvalidationReport)>>,
}

impl RecordingObserver {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
        })
    }
}

impl IPaymentInvalidationObserver for RecordingObserver {
    fn on_invalidated(&self, change: &PaymentConfigChange, report: &webx_pay::InvalidationReport) {
        self.calls
            .lock()
            .unwrap()
            .push((change.clone(), report.clone()));
    }
}

fn make_payments(factory: Arc<FakeFactory>) -> Payments {
    Payments::new(
        factory,
        PaymentRuntimeOptions::default().with_cache_ttl(Duration::from_secs(60)),
    )
}

#[tokio::test]
async fn scope_change_evicts_hit_and_notifies_factory_once() {
    let factory = FakeFactory::new();
    let payments = make_payments(Arc::clone(&factory));
    let scope_a = PaymentScope::new(ProviderId::Stripe).tenant("tenant-a");
    let scope_b = PaymentScope::new(ProviderId::PayPal).tenant("tenant-b");
    payments.resolve(scope_a.clone()).await.unwrap();
    payments.resolve(scope_b.clone()).await.unwrap();
    assert_eq!(payments.cached_len(), 2);

    let report = payments.apply_config_change(scope_a.clone());

    assert_eq!(report.evicted, 1);
    assert_eq!(report.factory_notified, 1);
    assert_eq!(report.change, PaymentConfigChange::Scope(scope_a.clone()));
    assert_eq!(factory.invalidations.lock().unwrap().as_slice(), &[scope_a]);
    assert_eq!(payments.cached_len(), 1);

    // The retained scope still serves from cache: no second factory resolve.
    let resolves = factory.resolves.load(Ordering::SeqCst);
    payments.resolve(scope_b).await.unwrap();
    assert_eq!(factory.resolves.load(Ordering::SeqCst), resolves);
}

#[tokio::test]
async fn scope_change_miss_still_notifies_factory_once() {
    let factory = FakeFactory::new();
    let payments = make_payments(Arc::clone(&factory));
    let scope = PaymentScope::new(ProviderId::Stripe).tenant("missing");

    let report = payments.apply_config_change(scope);

    assert_eq!(report.evicted, 0);
    assert_eq!(report.factory_notified, 1);
    assert_eq!(factory.invalidations.lock().unwrap().len(), 1);
    assert_eq!(payments.cached_len(), 0);
}

#[tokio::test]
async fn provider_change_evicts_only_that_provider_and_notifies_per_scope() {
    let factory = FakeFactory::new();
    let payments = make_payments(Arc::clone(&factory));
    let stripe_a = PaymentScope::new(ProviderId::Stripe).tenant("a");
    let stripe_b = PaymentScope::new(ProviderId::Stripe).tenant("b");
    let paypal_c = PaymentScope::new(ProviderId::PayPal).tenant("c");
    for scope in [&stripe_a, &stripe_b, &paypal_c] {
        payments.resolve(scope.clone()).await.unwrap();
    }
    assert_eq!(payments.cached_len(), 3);

    let report = payments.apply_config_change(ProviderId::Stripe);

    assert_eq!(report.evicted, 2);
    assert_eq!(report.factory_notified, 2);
    assert_eq!(
        report.change,
        PaymentConfigChange::Provider(ProviderId::Stripe)
    );
    {
        let invalidated = factory.invalidations.lock().unwrap();
        assert!(invalidated.contains(&stripe_a));
        assert!(invalidated.contains(&stripe_b));
        assert!(!invalidated.contains(&paypal_c));
        assert_eq!(invalidated.len(), 2);
    }

    assert_eq!(payments.cached_len(), 1);
    let resolves = factory.resolves.load(Ordering::SeqCst);
    payments.resolve(paypal_c).await.unwrap();
    assert_eq!(factory.resolves.load(Ordering::SeqCst), resolves);
}

#[tokio::test]
async fn all_change_clears_cache_and_notifies_per_evicted_scope() {
    let factory = FakeFactory::new();
    let payments = make_payments(Arc::clone(&factory));
    let scope_a = PaymentScope::new(ProviderId::Stripe).tenant("a");
    let scope_b = PaymentScope::new(ProviderId::PayPal).tenant("b");
    payments.resolve(scope_a).await.unwrap();
    payments.resolve(scope_b).await.unwrap();

    let report = payments.apply_config_change(PaymentConfigChange::All);

    assert_eq!(report.evicted, 2);
    assert_eq!(report.factory_notified, 2);
    assert_eq!(payments.cached_len(), 0);
    assert_eq!(factory.invalidations.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn all_change_on_empty_cache_reports_zero_zero() {
    let factory = FakeFactory::new();
    let payments = make_payments(Arc::clone(&factory));

    let report = payments.apply_config_change(PaymentConfigChange::All);

    assert_eq!(report.evicted, 0);
    assert_eq!(report.factory_notified, 0);
    assert!(factory.invalidations.lock().unwrap().is_empty());
    assert_eq!(payments.cached_len(), 0);
}

#[tokio::test]
async fn observer_receives_one_callback_with_correct_report() {
    let factory = FakeFactory::new();
    let observer = RecordingObserver::new();
    let payments = make_payments(Arc::clone(&factory)).with_invalidation_observer(observer.clone());
    let scope = PaymentScope::new(ProviderId::Stripe).tenant("tenant-a");
    payments.resolve(scope.clone()).await.unwrap();

    let report = payments.apply_config_change(scope.clone());

    {
        let calls = observer.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let (change, recorded) = &calls[0];
        assert_eq!(change, &PaymentConfigChange::Scope(scope));
        assert_eq!(recorded, &report);
        assert_eq!(recorded.evicted, 1);
        assert_eq!(recorded.factory_notified, 1);
    }
}

#[tokio::test]
async fn repeated_scope_change_is_idempotent() {
    let factory = FakeFactory::new();
    let payments = make_payments(Arc::clone(&factory));
    let scope = PaymentScope::new(ProviderId::Stripe).tenant("tenant-a");
    payments.resolve(scope.clone()).await.unwrap();

    let first = payments.apply_config_change(scope.clone());
    let second = payments.apply_config_change(scope);

    assert_eq!(first.evicted, 1);
    assert_eq!(first.factory_notified, 1);
    assert_eq!(second.evicted, 0);
    assert_eq!(second.factory_notified, 1);
    // The factory is notified once per call, even on the second miss.
    assert_eq!(factory.invalidations.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn legacy_invalidate_forces_a_fresh_resolution() {
    let factory = FakeFactory::new();
    let payments = make_payments(Arc::clone(&factory));
    let scope = PaymentScope::new(ProviderId::Stripe);
    payments.resolve(scope.clone()).await.unwrap();
    payments.resolve(scope.clone()).await.unwrap();
    assert_eq!(factory.resolves.load(Ordering::SeqCst), 1);

    payments.invalidate(scope.clone());
    payments.resolve(scope).await.unwrap();

    assert_eq!(factory.resolves.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn legacy_invalidate_provider_retains_other_providers() {
    let factory = FakeFactory::new();
    let payments = make_payments(Arc::clone(&factory));
    let stripe = PaymentScope::new(ProviderId::Stripe).tenant("a");
    let paypal = PaymentScope::new(ProviderId::PayPal).tenant("c");
    payments.resolve(stripe).await.unwrap();
    payments.resolve(paypal.clone()).await.unwrap();
    assert_eq!(payments.cached_len(), 2);

    payments.invalidate_provider(&ProviderId::Stripe);

    assert_eq!(payments.cached_len(), 1);
    let resolves = factory.resolves.load(Ordering::SeqCst);
    payments.resolve(paypal).await.unwrap();
    assert_eq!(factory.resolves.load(Ordering::SeqCst), resolves);
}

#[tokio::test]
async fn legacy_clear_drops_the_whole_cache() {
    let factory = FakeFactory::new();
    let payments = make_payments(Arc::clone(&factory));
    let scope_a = PaymentScope::new(ProviderId::Stripe).tenant("a");
    let scope_b = PaymentScope::new(ProviderId::PayPal).tenant("b");
    payments.resolve(scope_a).await.unwrap();
    payments.resolve(scope_b).await.unwrap();

    payments.clear();

    assert_eq!(payments.cached_len(), 0);
}
