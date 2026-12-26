//! Health-probe contract: Alipay explicitly does not expose a readiness probe.
//!
//! Alipay has no verified account-level read-only ping endpoint callable with
//! the configured credentials; the adapter keeps the default
//! [`IPaymentProvider::health_probe`] = `None` (explicitly unsupported, plan
//! 2.17). The probe path must never invoke a write endpoint such as
//! `create_payment`.

use webx_pay::IPaymentProvider;
use webx_pay_alipay::{AlipayOptions, AlipayProvider};

#[test]
fn alipay_does_not_expose_a_health_probe() {
    let provider = AlipayProvider::new(AlipayOptions::empty());
    assert!(provider.health_probe().is_none());
}
