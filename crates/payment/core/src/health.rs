//! Provider-level readiness health probe port (independent of the offline
//! [`IPaymentProvider::validate`] configuration check).
//!
//! The probe may perform a real-time network call against a read-only
//! account-level endpoint; it is orthogonal to startup validation and must
//! never touch a write endpoint (`create_payment`, refund, capture, ...).

use async_trait::async_trait;

use crate::error::PaymentError;
use crate::payments::Payments;
use crate::scope::PaymentScope;

/// One real-time health-probe result for a provider/account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderHealth {
    /// Whether the provider accepted the account and its credentials.
    pub healthy: bool,
    /// Short operator-facing note; never contains secrets, credentials or a
    /// raw provider response body.
    pub detail: Option<String>,
}

impl ProviderHealth {
    /// Healthy result without a note.
    pub fn healthy() -> Self {
        Self {
            healthy: true,
            detail: None,
        }
    }

    /// Unhealthy result with a short, non-secret note.
    pub fn unhealthy(detail: impl Into<String>) -> Self {
        Self {
            healthy: false,
            detail: Some(detail.into()),
        }
    }
}

/// Provider-level health probe port (ISP, separate from [`IPaymentProvider`]).
///
/// A provider that supports a verified read-only ping returns [`Some`] from
/// [`IPaymentProvider::health_probe`]; a provider that does not keeps the
/// default `None`. `None` means the capability is explicitly unsupported,
/// distinct from a misconfigured or unreachable adapter.
#[async_trait]
pub trait IPaymentProviderHealthProbe: Send + Sync {
    /// Run one real-time check for the account selected by `scope`.
    ///
    /// Implementations classify credential/permission failures as an
    /// unhealthy [`ProviderHealth`]; transport and other protocol failures are
    /// propagated as [`PaymentError`]. The returned `detail` must never carry
    /// secrets, credentials or a raw response body.
    async fn probe(&self, scope: &PaymentScope) -> Result<ProviderHealth, PaymentError>;
}

impl Payments {
    /// Resolve the provider for `scope` and run its health probe.
    ///
    /// - The provider exposes no probe (`health_probe()` is `None`) →
    ///   `Ok(None)` (explicitly unsupported).
    /// - A probe result is passed through as `Some(ProviderHealth)`.
    /// - A transport/protocol failure is propagated as `Err(PaymentError)`.
    pub async fn provider_health(
        &self,
        scope: impl Into<PaymentScope>,
    ) -> Result<Option<ProviderHealth>, PaymentError> {
        let scope = scope.into();
        let provider = self.resolve(scope.clone()).await?;
        let Some(probe) = provider.health_probe() else {
            return Ok(None);
        };
        let health = probe.probe(&scope).await?;
        Ok(Some(health))
    }
}
