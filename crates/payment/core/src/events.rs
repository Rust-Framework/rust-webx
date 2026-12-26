//! Normalized callback events and their event-bus envelope.

use std::fmt;
use std::str::FromStr;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use webx_core::mediator::EventMessage;

use crate::error::PaymentError;
use crate::ids::{AccountId, ProviderId};
use crate::money::Money;

/// Event-name prefix used when publishing to the framework event bus.
pub const PAYMENT_EVENT_PREFIX: &str = "payments.";

/// What happened, normalized across providers.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PaymentEventType {
    /// Payment succeeded (funds captured).
    Succeeded,
    /// Authorization succeeded but capture is still pending.
    AuthorizationSucceeded,
    /// Payment failed/declined/expired.
    Failed,
    /// Payment canceled/closed.
    Canceled,
    /// Refund succeeded.
    RefundSucceeded,
    /// Refund failed.
    RefundFailed,
    /// Dispute/chargeback opened.
    DisputeOpened,
    /// Provider event type not mapped by this adapter.
    Unknown(String),
}

impl PaymentEventType {
    /// Wire name (`"succeeded"`, `"refund_succeeded"`, ...).
    pub fn as_str(&self) -> &str {
        match self {
            Self::Succeeded => "succeeded",
            Self::AuthorizationSucceeded => "authorization_succeeded",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
            Self::RefundSucceeded => "refund_succeeded",
            Self::RefundFailed => "refund_failed",
            Self::DisputeOpened => "dispute_opened",
            Self::Unknown(name) => name,
        }
    }

    /// Event-bus name (`"payments.succeeded"`, ...).
    pub fn event_name(&self) -> String {
        format!("{PAYMENT_EVENT_PREFIX}{}", self.as_str())
    }
}

impl fmt::Display for PaymentEventType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PaymentEventType {
    type Err = std::convert::Infallible;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(match value.trim() {
            "succeeded" => Self::Succeeded,
            "authorization_succeeded" => Self::AuthorizationSucceeded,
            "failed" => Self::Failed,
            "canceled" => Self::Canceled,
            "refund_succeeded" => Self::RefundSucceeded,
            "refund_failed" => Self::RefundFailed,
            "dispute_opened" => Self::DisputeOpened,
            other => Self::Unknown(other.to_string()),
        })
    }
}

/// A normalized callback event ready for business processing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaymentEvent {
    /// Provider that sent the callback.
    pub provider: ProviderId,
    /// Merchant account the callback belongs to, when known.
    pub account: Option<AccountId>,
    /// Provider event id, when the provider has one.
    pub provider_event_id: Option<String>,
    /// Raw provider status carried by the event, when the payload has one.
    pub provider_status: Option<String>,
    /// Stable de-duplication key (contract, see adapter docs).
    pub dedupe_key: String,
    /// Normalized event type.
    pub event_type: PaymentEventType,
    /// Merchant order id, when the callback carries it.
    pub order_id: Option<String>,
    /// Provider payment id, when the callback carries it.
    pub provider_payment_id: Option<String>,
    /// Provider-side refund id: the channel's own refund number (Stripe `re_*`,
    /// WeChat Pay `refund_id`, PayPal refund id, Adyen refund `pspReference`,
    /// Square refund id). Same role as `Refund.provider_refund_id`.
    ///
    /// Filled only when the callback payload carries it; it is never derived
    /// from `raw`. Refund events that do not expose a channel refund number
    /// leave this `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_refund_id: Option<String>,
    /// Merchant-side refund id: the refund number issued by the merchant
    /// (WeChat Pay `out_refund_no`, Alipay `out_request_no`, …). Same role as
    /// `Refund.refund_id`.
    ///
    /// Filled only when the callback payload carries it; it is never derived
    /// from `raw`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merchant_refund_id: Option<String>,
    /// Provider-side dispute/chargeback id (Stripe `dp_*`/`du_*`, Adyen dispute
    /// `pspReference`, PayPal dispute id, …). Filled only on dispute events
    /// whose adapter mapping already produces [`DisputeOpened`]; it is never
    /// derived from `raw`.
    ///
    /// [`DisputeOpened`]: PaymentEventType::DisputeOpened
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_dispute_id: Option<String>,
    /// Amount, when the callback carries it.
    pub amount: Option<Money>,
    /// Event time (Unix seconds).
    pub occurred_at: i64,
    /// Whether the event came from live mode (when the provider says so).
    pub livemode: Option<bool>,
    /// Raw provider event, bounded by the webhook body limit; useful for audit.
    pub raw: serde_json::Value,
}

impl PaymentEvent {
    /// Build an event with the required fields.
    pub fn new(
        provider: ProviderId,
        event_type: PaymentEventType,
        dedupe_key: impl Into<String>,
    ) -> Self {
        Self {
            provider,
            account: None,
            provider_event_id: None,
            provider_status: None,
            dedupe_key: dedupe_key.into(),
            event_type,
            order_id: None,
            provider_payment_id: None,
            provider_refund_id: None,
            merchant_refund_id: None,
            provider_dispute_id: None,
            amount: None,
            occurred_at: 0,
            livemode: None,
            raw: serde_json::Value::Null,
        }
    }

    /// Attach the provider-side refund id (channel refund number).
    ///
    /// See [`provider_refund_id`](Self::provider_refund_id) for the filled-in
    /// contract: the adapter must read it from the callback payload, not derive
    /// it from `raw`.
    pub fn with_provider_refund_id(mut self, id: impl Into<String>) -> Self {
        self.provider_refund_id = Some(id.into());
        self
    }

    /// Attach the merchant-side refund id.
    ///
    /// See [`merchant_refund_id`](Self::merchant_refund_id) for the filled-in
    /// contract: the adapter must read it from the callback payload, not derive
    /// it from `raw`.
    pub fn with_merchant_refund_id(mut self, id: impl Into<String>) -> Self {
        self.merchant_refund_id = Some(id.into());
        self
    }

    /// Attach the provider-side dispute/chargeback id.
    ///
    /// See [`provider_dispute_id`](Self::provider_dispute_id) for the filled-in
    /// contract: the adapter must read it from the callback payload, not derive
    /// it from `raw`.
    pub fn with_provider_dispute_id(mut self, id: impl Into<String>) -> Self {
        self.provider_dispute_id = Some(id.into());
        self
    }

    /// Event-bus name for this event (`payments.succeeded`).
    pub fn event_name(&self) -> String {
        self.event_type.event_name()
    }

    /// Encode the event for [`webx_core::mediator::event::IEventPublisher`].
    pub fn to_event_message(&self) -> Result<EventMessage, PaymentError> {
        let payload = serde_json::to_vec(self).map_err(|error| {
            PaymentError::Serialization(format!("failed to encode payment event: {error}"))
        })?;
        Ok(EventMessage::new(self.event_name(), payload))
    }
}

impl Serialize for PaymentEventType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for PaymentEventType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EventVisitor;
        impl Visitor<'_> for EventVisitor {
            type Value = PaymentEventType;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a payment event type")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                PaymentEventType::from_str(value).map_err(E::custom)
            }
        }
        deserializer.deserialize_str(EventVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_names_are_stable() {
        assert_eq!(
            PaymentEventType::RefundSucceeded.event_name(),
            "payments.refund_succeeded"
        );
        assert_eq!(
            PaymentEventType::Unknown("authorized".into()).event_name(),
            "payments.authorized"
        );
    }

    #[test]
    fn event_message_roundtrips() {
        let mut event = PaymentEvent::new(ProviderId::Stripe, PaymentEventType::Succeeded, "evt_1");
        event.order_id = Some("ORDER-1".into());
        let message = event.to_event_message().unwrap();
        assert_eq!(message.event_name, "payments.succeeded");
        let decoded: PaymentEvent = serde_json::from_slice(&message.payload).unwrap();
        assert_eq!(decoded.event_type, PaymentEventType::Succeeded);
    }

    #[test]
    fn builders_attach_the_reference_ids() {
        let event = PaymentEvent::new(
            ProviderId::WechatPay,
            PaymentEventType::RefundSucceeded,
            "notif-1",
        )
        .with_provider_refund_id("50000000382019052709732678859")
        .with_merchant_refund_id("REFUND-1")
        .with_provider_dispute_id("dp_1");

        assert_eq!(
            event.provider_refund_id.as_deref(),
            Some("50000000382019052709732678859")
        );
        assert_eq!(event.merchant_refund_id.as_deref(), Some("REFUND-1"));
        assert_eq!(event.provider_dispute_id.as_deref(), Some("dp_1"));
    }

    #[test]
    fn reference_ids_survive_a_serde_roundtrip() {
        let event = PaymentEvent::new(ProviderId::Stripe, PaymentEventType::DisputeOpened, "evt_d")
            .with_provider_dispute_id("dp_1");
        let encoded = serde_json::to_string(&event).unwrap();
        let decoded: PaymentEvent = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, event);
        assert_eq!(decoded.provider_dispute_id.as_deref(), Some("dp_1"));
        assert_eq!(decoded.provider_refund_id, None);
        assert_eq!(decoded.merchant_refund_id, None);
    }

    #[test]
    fn legacy_json_without_reference_fields_deserializes_to_none() {
        // Pre-M1 event shape: the three reference fields are absent.
        let legacy = r#"{
            "provider": "stripe",
            "account": null,
            "provider_event_id": "evt_old",
            "provider_status": "succeeded",
            "dedupe_key": "evt_old",
            "event_type": "succeeded",
            "order_id": "ORDER-1",
            "provider_payment_id": "pi_1",
            "amount": null,
            "occurred_at": 1700000000,
            "livemode": null,
            "raw": null
        }"#;
        let event: PaymentEvent = serde_json::from_str(legacy).unwrap();
        assert_eq!(event.provider_refund_id, None);
        assert_eq!(event.merchant_refund_id, None);
        assert_eq!(event.provider_dispute_id, None);
        assert_eq!(event.order_id.as_deref(), Some("ORDER-1"));
        assert_eq!(event.provider_payment_id.as_deref(), Some("pi_1"));
    }

    #[test]
    fn none_reference_fields_are_omitted_from_serialization() {
        let bare = PaymentEvent::new(ProviderId::Stripe, PaymentEventType::Succeeded, "evt_1");
        let bare_json = serde_json::to_value(&bare).unwrap();
        assert!(bare_json.get("provider_refund_id").is_none());
        assert!(bare_json.get("merchant_refund_id").is_none());
        assert!(bare_json.get("provider_dispute_id").is_none());

        let with_refund = bare
            .clone()
            .with_provider_refund_id("re_1")
            .with_merchant_refund_id("RF-1");
        let refund_json = serde_json::to_value(&with_refund).unwrap();
        assert_eq!(refund_json["provider_refund_id"], "re_1");
        assert_eq!(refund_json["merchant_refund_id"], "RF-1");
        assert!(refund_json.get("provider_dispute_id").is_none());
    }
}
