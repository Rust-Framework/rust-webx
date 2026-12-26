//! Health-probe facade contract.
//!
//! A provider that exposes no probe resolves to `Ok(None)`; a probe
//! implementation's healthy/unhealthy result is passed through; a probe
//! transport/protocol failure propagates as `Err`. The offline `validate()`
//! resolution path is unchanged.

use std::sync::Arc;

use async_trait::async_trait;
use webx_pay::{
    CreatePayment, IPaymentProvider, IPaymentProviderHealthProbe, IPaymentServiceFactory,
    IPaymentWebhookVerifier, PaymentAccount, PaymentError, PaymentEvent, PaymentIntent,
    PaymentRuntimeOptions, PaymentScope, Payments, ProviderCapabilities, ProviderHealth,
    ProviderId, WebhookCapability, WebhookPayload,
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

/// Provider that keeps the default `None` probe.
struct NoProbeProvider {
    verifier: FakeVerifier,
}

#[async_trait]
impl IPaymentProvider for NoProbeProvider {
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
        _request: CreatePayment,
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

/// Fixed outcome returned by the probe fake.
enum ProbeOutcome {
    Healthy,
    Unhealthy(&'static str),
    Failing,
}

/// Provider that exposes a probe returning a fixed outcome.
struct ProbeProvider {
    verifier: FakeVerifier,
    outcome: ProbeOutcome,
}

#[async_trait]
impl IPaymentProvider for ProbeProvider {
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
        _request: CreatePayment,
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

    fn health_probe(&self) -> Option<&dyn IPaymentProviderHealthProbe> {
        Some(self)
    }

    fn webhook_verifier(&self) -> &dyn IPaymentWebhookVerifier {
        &self.verifier
    }
}

#[async_trait]
impl IPaymentProviderHealthProbe for ProbeProvider {
    async fn probe(&self, _scope: &PaymentScope) -> Result<ProviderHealth, PaymentError> {
        match self.outcome {
            ProbeOutcome::Healthy => Ok(ProviderHealth::healthy()),
            ProbeOutcome::Unhealthy(detail) => Ok(ProviderHealth::unhealthy(detail)),
            ProbeOutcome::Failing => Err(PaymentError::unavailable(
                ProviderId::Stripe,
                "config source down",
            )),
        }
    }
}

struct FakeFactory {
    provider: Arc<dyn IPaymentProvider>,
}

#[async_trait]
impl IPaymentServiceFactory for FakeFactory {
    async fn resolve(
        &self,
        _scope: &PaymentScope,
    ) -> Result<Arc<dyn IPaymentProvider>, PaymentError> {
        Ok(Arc::clone(&self.provider))
    }
}

fn facade(provider: Arc<dyn IPaymentProvider>) -> Payments {
    Payments::new(
        Arc::new(FakeFactory { provider }),
        PaymentRuntimeOptions::default(),
    )
}

#[tokio::test]
async fn provider_without_a_probe_resolves_to_none() {
    let payments = facade(Arc::new(NoProbeProvider {
        verifier: FakeVerifier,
    }));
    let health = payments
        .provider_health(ProviderId::Stripe)
        .await
        .expect("resolution succeeds");
    assert!(health.is_none());
}

#[tokio::test]
async fn healthy_probe_result_is_passed_through() {
    let provider = ProbeProvider {
        verifier: FakeVerifier,
        outcome: ProbeOutcome::Healthy,
    };
    let payments = facade(Arc::new(provider));

    let health = payments
        .provider_health(ProviderId::Stripe)
        .await
        .expect("probe succeeds")
        .expect("probe is exposed");
    assert!(health.healthy);
    assert!(health.detail.is_none());
}

#[tokio::test]
async fn unhealthy_probe_result_is_passed_through() {
    let provider = ProbeProvider {
        verifier: FakeVerifier,
        outcome: ProbeOutcome::Unhealthy("stripe rejected the credentials"),
    };
    let payments = facade(Arc::new(provider));

    let health = payments
        .provider_health(ProviderId::Stripe)
        .await
        .expect("probe returns a classification")
        .expect("probe is exposed");
    assert!(!health.healthy);
    assert_eq!(
        health.detail.as_deref(),
        Some("stripe rejected the credentials")
    );
}

#[tokio::test]
async fn probe_error_is_propagated() {
    let provider = ProbeProvider {
        verifier: FakeVerifier,
        outcome: ProbeOutcome::Failing,
    };
    let payments = facade(Arc::new(provider));

    let error = payments
        .provider_health(ProviderId::Stripe)
        .await
        .expect_err("probe failure propagates");
    assert_eq!(error.http_status(), 503);
    assert!(error.retryable());
}

#[tokio::test]
async fn offline_validation_path_is_unchanged() {
    let provider = Arc::new(NoProbeProvider {
        verifier: FakeVerifier,
    });
    assert!(provider.validate().is_ok());

    let payments = facade(provider);
    let scope = PaymentScope::new(ProviderId::Stripe).account("acct_1");
    // Resolution still runs the offline validate; it neither calls a network
    // probe nor requires one to be exposed.
    payments.resolve(scope).await.expect("resolves offline");
}
