//! Controlled cache invalidation after a configuration write.
//!
//! [`PaymentConfigChange`] describes the granularity of a configuration change,
//! [`InvalidationReport`] records what one invalidation evicted, and
//! [`IPaymentInvalidationObserver`] receives the outcome for audit, metrics or
//! testing. The only code that acts on these values is
//! [`crate::Payments::apply_config_change`]; there is no second evict path.

use crate::ids::ProviderId;
use crate::scope::PaymentScope;

/// Which cached provider instances a configuration change invalidates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaymentConfigChange {
    /// A single `(provider, tenant, account…)` scope changed its configuration.
    Scope(PaymentScope),
    /// Every scope of one provider changed its configuration.
    Provider(ProviderId),
    /// The global configuration changed.
    All,
}

impl From<PaymentScope> for PaymentConfigChange {
    fn from(scope: PaymentScope) -> Self {
        Self::Scope(scope)
    }
}

impl From<ProviderId> for PaymentConfigChange {
    fn from(provider: ProviderId) -> Self {
        Self::Provider(provider)
    }
}

/// Observer invoked once after a controlled invalidation completes.
///
/// Used for audit, metrics and tests. The callback runs synchronously and must
/// not block: record the observed values and defer any heavy side effect.
pub trait IPaymentInvalidationObserver: Send + Sync {
    /// Report a finished invalidation to the observer.
    fn on_invalidated(&self, change: &PaymentConfigChange, report: &InvalidationReport);
}

/// Outcome of one invalidation: how many cached entries were evicted and how
/// many times the service factory was notified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidationReport {
    /// The change that was applied.
    pub change: PaymentConfigChange,
    /// Cached entries removed from the runtime cache.
    pub evicted: usize,
    /// Times the service factory was notified through
    /// [`crate::factory::IPaymentServiceFactory::invalidate`].
    pub factory_notified: usize,
}
