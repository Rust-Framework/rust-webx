//! Stripe readiness probe over the account-level balance endpoint.
//!
//! The probe performs a read-only `GET /v1/balance` for the account selected
//! by `scope`, carrying that account's bearer credential. A 2xx response means
//! the credentials are accepted; 401/403 are classified as unhealthy with a
//! fixed non-secret note; every other status and any transport failure
//! propagates as [`PaymentError`].

use async_trait::async_trait;
use webx_pay::{IPaymentProviderHealthProbe, PaymentError, PaymentScope, ProviderHealth};

use crate::provider::{StripeProvider, Verb};

#[async_trait]
impl IPaymentProviderHealthProbe for StripeProvider {
    async fn probe(&self, scope: &PaymentScope) -> Result<ProviderHealth, PaymentError> {
        let account = self.account_for(scope.account_ref())?;
        match self
            .send(account, Verb::Get, "/v1/balance".to_string(), &[], None)
            .await
        {
            Ok(_) => Ok(ProviderHealth::healthy()),
            Err(error) => match error {
                PaymentError::Provider {
                    http_status: Some(401 | 403),
                    ..
                } => Ok(ProviderHealth::unhealthy("stripe rejected the credentials")),
                other => Err(other),
            },
        }
    }
}
