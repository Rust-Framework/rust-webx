//! The durable event envelope carried between the outbox, the relay and the
//! inbox consumer.
//!
//! [`EventEnvelope`] adds the stable identity and routing metadata that
//! [`EventMessage`](webx_core::mediator::EventMessage) does not carry: the
//! producer-assigned event id used for inbox de-duplication, the event schema
//! version, the owning tenant, the partition key that orders same-key delivery
//! and the trace correlation id. The envelope is `#[non_exhaustive]`: future
//! metadata fields are an additive change and never break struct construction.
//!
//! Transport-agnostic adapters convert the envelope to an [`EventMessage`] with
//! [`EventEnvelope::to_message`]; only the event name and the JSON payload
//! travel on the wire. The remaining fields ride the outbox/inbox rows the
//! durable adapter persists next to its transaction.

use webx_core::mediator::EventMessage;

/// One event recorded by the producer and handed to the relay.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EventEnvelope {
    /// Producer-assigned stable identity (unique per event); the inbox keys
    /// de-duplication on `(consumer, event_id)`.
    pub event_id: String,
    /// Stable routing name (`IEventRequest::event_name`).
    pub event_name: String,
    /// Event schema version; `1` is the current baseline.
    pub version: u16,
    /// Owning tenant, when the event belongs to one.
    pub tenant_id: Option<String>,
    /// Partition key for ordered delivery: same-key events are processed in
    /// enqueue order, different keys may run concurrently.
    pub partition_key: Option<String>,
    /// Correlation trace id propagated with the event, when available.
    pub trace_id: Option<String>,
    /// JSON encoded event body.
    pub payload: Vec<u8>,
}

impl EventEnvelope {
    /// Build an envelope with the required identity and payload; metadata fields
    /// default to `None` and are attached with the `with_*` builders.
    pub fn new(
        event_id: impl Into<String>,
        event_name: impl Into<String>,
        payload: impl Into<Vec<u8>>,
    ) -> Self {
        Self {
            event_id: event_id.into(),
            event_name: event_name.into(),
            version: 1,
            tenant_id: None,
            partition_key: None,
            trace_id: None,
            payload: payload.into(),
        }
    }

    /// Attach the event schema version.
    pub fn with_version(mut self, version: u16) -> Self {
        self.version = version;
        self
    }

    /// Attach the owning tenant id.
    pub fn with_tenant_id(mut self, tenant_id: impl Into<String>) -> Self {
        self.tenant_id = Some(tenant_id.into());
        self
    }

    /// Attach the partition key for ordered delivery.
    pub fn with_partition_key(mut self, partition_key: impl Into<String>) -> Self {
        self.partition_key = Some(partition_key.into());
        self
    }

    /// Attach the correlation trace id.
    pub fn with_trace_id(mut self, trace_id: impl Into<String>) -> Self {
        self.trace_id = Some(trace_id.into());
        self
    }

    /// Convert the envelope to the transport message the event handlers decode.
    ///
    /// Only the event name and the payload travel on the wire; the identity,
    /// tenant, partition key and trace id are read from the durable rows by the
    /// adapter and re-attached where the consumer needs them.
    pub fn to_message(&self) -> EventMessage {
        EventMessage::new(&self.event_name, self.payload.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_builders_attach_metadata() {
        let envelope = EventEnvelope::new("evt-1", "order.placed", r#"{"order_id":"o-1"}"#)
            .with_version(2)
            .with_tenant_id("tenant-1")
            .with_partition_key("order:o-1")
            .with_trace_id("trace-1");

        assert_eq!(envelope.event_id, "evt-1");
        assert_eq!(envelope.event_name, "order.placed");
        assert_eq!(envelope.version, 2);
        assert_eq!(envelope.tenant_id.as_deref(), Some("tenant-1"));
        assert_eq!(envelope.partition_key.as_deref(), Some("order:o-1"));
        assert_eq!(envelope.trace_id.as_deref(), Some("trace-1"));

        let message = envelope.to_message();
        assert_eq!(message.event_name, "order.placed");
        assert_eq!(message.payload, r#"{"order_id":"o-1"}"#.as_bytes());
    }
}
