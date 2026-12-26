//! Health-probe contract: Square explicitly does not expose a readiness probe.
//!
//! Square has no verified account-level read-only ping endpoint callable with
//! the configured credentials; the adapter keeps the default
//! [`IPaymentProvider::health_probe`] = `None` (explicitly unsupported, plan
//! 2.17). The probe path must never invoke a write endpoint such as
//! `create_payment`.

use webx_pay::IPaymentProvider;
use webx_pay_square::{SquareOptions, SquareProvider};

#[test]
fn square_does_not_expose_a_health_probe() {
    let provider = SquareProvider::new(SquareOptions::empty());
    assert!(provider.health_probe().is_none());
}
