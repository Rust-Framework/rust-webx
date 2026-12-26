//! Configuration for the durable quota store.

use std::time::Duration;

/// Options for [`crate::EfQuotaStore`].
///
/// The settled event is written in the same transaction as the lease
/// settlement; setting [`settled_topic`](Self::settled_topic) to `None`
/// disables the outbox write (the settlement itself still commits).
#[derive(Debug, Clone)]
pub struct EfQuotaOptions {
    /// Outbox topic for the settled event. `Some("ai.quota.settled")` by
    /// default; `None` disables the outbox write.
    pub settled_topic: Option<String>,
    /// Lease TTL applied when the reservation request does not set one.
    /// `None` uses the framework default [`DEFAULT_LEASE_TTL`].
    pub default_lease_ttl: Option<Duration>,
}

impl Default for EfQuotaOptions {
    fn default() -> Self {
        Self {
            settled_topic: Some("ai.quota.settled".to_string()),
            default_lease_ttl: None,
        }
    }
}

impl EfQuotaOptions {
    /// Default options: the `ai.quota.settled` topic and the framework lease
    /// TTL.
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the settled-event outbox topic; pass `None` to disable the
    /// outbox write.
    pub fn with_settled_topic(mut self, topic: Option<String>) -> Self {
        self.settled_topic = topic;
        self
    }

    /// Override the lease TTL used when the request does not set one.
    pub fn with_default_lease_ttl(mut self, ttl: Duration) -> Self {
        self.default_lease_ttl = Some(ttl);
        self
    }
}
