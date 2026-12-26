//! Health-probe contract: WeChat Pay explicitly does not expose a readiness
//! probe.
//!
//! WeChat Pay APIv3 has no verified account-level read-only ping endpoint
//! callable with the configured credentials; the adapter keeps the default
//! [`IPaymentProvider::health_probe`] = `None` (explicitly unsupported, plan
//! 2.17). The probe path must never invoke a write endpoint such as
//! `create_payment`.

use webx_pay::IPaymentProvider;
use webx_pay_wechatpay::{WechatPayOptions, WechatPayProvider};

#[test]
fn wechatpay_does_not_expose_a_health_probe() {
    let provider = WechatPayProvider::new(WechatPayOptions::empty());
    assert!(provider.health_probe().is_none());
}
