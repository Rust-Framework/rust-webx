//! Token / session revocation event and listener port.
//!
//! When a token is revoked (logout, forced sign-out, refresh-family reuse) the
//! framework publishes a lightweight [`RevocationEvent`] over the existing event
//! transport (`IEventPublisher` / `EventMessage`) and fans it out to every
//! registered [`IRevocationListener`].
//!
//! # Privacy and safety
//!
//! The event carries only identity material needed to react to a revocation:
//! `jti`, session id, subject, tenant, a machine-readable reason and the
//! revocation timestamp. It deliberately excludes tokens, signatures, refresh
//! secrets and request bodies. Listener failures are isolated: one failing
//! listener must never break the revocation path or abort the other listeners.
//! With no listeners registered, behaviour is unchanged.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::mediator::{EventDelivery, IEventRequest};

/// Stable routing name of the revocation event.
pub const REVOCATION_EVENT_NAME: &str = "webx.auth.revoked";

/// Revocation schema version. Unknown future fields are ignored on decode; this
/// number bumps when a required field is added or renamed.
pub const REVOCATION_SCHEMA_VERSION: u16 = 1;

/// Why a token / session was revoked.
///
/// These are stable machine-readable labels; free-text reasons belong in the
/// listener's own audit trail, not on the event wire.
pub mod revocation_reason {
    /// Explicit logout of one session.
    pub const LOGOUT: &str = "logout";
    /// Administrator / policy forced sign-out.
    pub const FORCED_SIGNOUT: &str = "forced_signout";
    /// Revoked because the refresh family was reused (token reuse detection).
    pub const REFRESH_FAMILY: &str = "refresh_family";
    /// Every token of a subject was revoked ("sign out everywhere").
    pub const SUBJECT: &str = "subject";
}

/// A token / session has been revoked.
///
/// Optional fields are `None` when the revocation path did not know them (for
/// example a store that only records `jti`). Absence of a field is not an
/// authorization signal; listeners must treat an unknown subject/tenant as
/// "cannot scope this revocation" rather than "everyone".
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RevocationEvent {
    /// Revocation identifier (`jti` claim) of the revoked token, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jti: Option<String>,
    /// Session identifier (`sid` / session claim), when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Subject (`sub`) of the revoked token, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// Tenant id, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    /// Machine-readable reason (see [`revocation_reason`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Revocation time, Unix seconds.
    pub revoked_at_unix_secs: u64,
    /// Schema version for forward/backward compatibility.
    pub schema_version: u16,
}

impl RevocationEvent {
    /// Build an event from its known fields, stamping the schema version.
    pub fn new(
        jti: Option<String>,
        session_id: Option<String>,
        subject: Option<String>,
        tenant_id: Option<String>,
        reason: Option<String>,
        revoked_at_unix_secs: u64,
    ) -> Self {
        Self {
            jti,
            session_id,
            subject,
            tenant_id,
            reason,
            revoked_at_unix_secs,
            schema_version: REVOCATION_SCHEMA_VERSION,
        }
    }
}

impl IEventRequest for RevocationEvent {
    fn event_name() -> &'static str {
        REVOCATION_EVENT_NAME
    }

    /// Revocation signals are cross-node control messages: every node's
    /// listeners should learn about a revocation, so the event broadcasts
    /// rather than competing for one subscriber group.
    fn delivery() -> EventDelivery {
        EventDelivery::Broadcast
    }
}

/// React to a token / session revocation.
///
/// Implementations are registered with the host (see the host's revocation
/// notifier). Calls are made after the backing store recorded the revocation.
/// Returning `Err` is logged and isolated: it does not roll back the revocation
/// and does not stop the remaining listeners.
#[async_trait]
pub trait IRevocationListener: Send + Sync {
    /// Handle one revocation event.
    async fn on_revoked(&self, event: &RevocationEvent) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_name_and_delivery_are_stable() {
        assert_eq!(RevocationEvent::event_name(), "webx.auth.revoked");
        assert_eq!(
            <RevocationEvent as IEventRequest>::delivery(),
            EventDelivery::Broadcast
        );
    }

    #[test]
    fn event_round_trips_through_json_with_optional_fields() {
        let event = RevocationEvent::new(
            Some("jti-1".to_string()),
            None,
            Some("user-1".to_string()),
            Some("acme".to_string()),
            Some(revocation_reason::LOGOUT.to_string()),
            1_700_000_000,
        );
        let bytes = serde_json::to_vec(&event).expect("serialize");
        let decoded: RevocationEvent = serde_json::from_slice(&bytes).expect("deserialize");
        assert_eq!(decoded, event);
        assert_eq!(decoded.schema_version, REVOCATION_SCHEMA_VERSION);
        // `session_id` is skipped when absent, keeping the wire payload small.
        let json = String::from_utf8(bytes).expect("utf-8");
        assert!(!json.contains("session_id"));
    }
}
