//! PayPal readiness probe over the OAuth2 client-credentials token endpoint.
//!
//! The probe forces a fresh token request for the account selected by `scope`,
//! reusing the shared transport's credentials, Basic header and error mapping.
//! A 200 means the credentials are accepted; 401/403 are classified as
//! unhealthy with a fixed non-secret note; every other status and any transport
//! failure propagates as [`PaymentError`]. The issued token and the client
//! secret are never returned or logged.

use async_trait::async_trait;
use webx_pay::{IPaymentProviderHealthProbe, PaymentError, PaymentScope, ProviderHealth};

use crate::provider::PayPalProvider;

#[async_trait]
impl IPaymentProviderHealthProbe for PayPalProvider {
    async fn probe(&self, scope: &PaymentScope) -> Result<ProviderHealth, PaymentError> {
        let account = self.account_for(scope.account_ref())?;
        match self.transport().probe_oauth_token(account).await {
            Ok(()) => Ok(ProviderHealth::healthy()),
            Err(error) => match error {
                PaymentError::Provider {
                    http_status: Some(401 | 403),
                    ..
                } => Ok(ProviderHealth::unhealthy("paypal rejected the credentials")),
                other => Err(other),
            },
        }
    }
}
