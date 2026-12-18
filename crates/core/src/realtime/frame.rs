//! Live frame envelope for multi-node real-time delivery (W-10).
//!
//! [`RealtimeFrame`] is the additive wire envelope a node stamps on a live
//! message before fan-out: a dedup-safe `event_id`, the `room` it targets, a
//! per-`(room, tenant)` monotonic `seq`, a machine-readable `kind`, the `tenant`
//! claim and the opaque `payload`.
//!
//! Compatibility: the envelope is a **new** type. Existing public real-time
//! structs ([`crate::realtime::RealtimeFanoutEvent`],
//! [`crate::realtime::RealtimeUserFanoutEvent`], [`crate::realtime::RealtimeEvent`])
//! keep their fields unchanged, and decoding a frame that omits an additive
//! field falls back to the default. Unknown future fields are ignored by serde,
//! the same forward-compatibility rule as the revocation event.
//!
//! The `seq` is a per-`(room, tenant)` order marker the client uses to detect a
//! gap: a reconnecting client that sees `seq` jump past `last + 1` knows frames
//! were lost and must re-sync from state (the resume log reports the same hole
//! through [`crate::realtime::ResumeFrame::truncated`]).

use serde::{Deserialize, Serialize};

/// Schema version stamped on every [`RealtimeFrame`]. Unknown future fields are
/// ignored on decode; bump this number when a required field is added or renamed.
pub const FRAME_SCHEMA_VERSION: u16 = 1;

/// One live frame addressed to a room.
///
/// All addresses are stamped by the server from the authenticated connection;
/// a client must not be trusted for `room`/`tenant`/`user`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RealtimeFrame {
    /// Dedup-safe event identifier (unique per published event).
    pub event_id: String,
    /// Subscription (room/topic/document) the frame targets.
    pub room: String,
    /// Per-`(room, tenant)` monotonic sequence number.
    #[serde(default)]
    pub seq: u64,
    /// Machine-readable frame kind (e.g. `message`, `presence`, `control`).
    #[serde(default)]
    pub kind: String,
    /// Tenant claim of the publishing connection (`""` when absent).
    #[serde(default)]
    pub tenant: String,
    /// Opaque payload already encoded for the client.
    pub payload: serde_json::Value,
    /// Schema version for forward/backward compatibility.
    #[serde(default = "default_schema_version")]
    pub schema_version: u16,
}

fn default_schema_version() -> u16 {
    FRAME_SCHEMA_VERSION
}

impl RealtimeFrame {
    /// Build a frame with `seq = 0` and the current schema version.
    pub fn new(
        event_id: impl Into<String>,
        room: impl Into<String>,
        kind: impl Into<String>,
        tenant: impl Into<String>,
        payload: serde_json::Value,
    ) -> Self {
        Self {
            event_id: event_id.into(),
            room: room.into(),
            seq: 0,
            kind: kind.into(),
            tenant: tenant.into(),
            payload,
            schema_version: FRAME_SCHEMA_VERSION,
        }
    }

    /// Attach the per-`(room, tenant)` sequence number.
    pub fn with_seq(mut self, seq: u64) -> Self {
        self.seq = seq;
        self
    }

    /// Whether this frame's `seq` follows `last` with no gap in between.
    ///
    /// A gap means one or more frames were lost; the client must re-sync rather
    /// than fill the hole from its own state.
    pub fn follows(&self, last: u64) -> bool {
        self.seq == last.saturating_add(1)
    }
}

/// Per-`(room, tenant)` monotonic sequence allocator.
///
/// Process-local by design: the resume store's `event_id` is the cross-node
/// cursor; this tracker only orders frames delivered on one node. After a
/// restart the tracker starts again from zero, which the store-level cursor
/// and the `truncated` gap signal cover. The counter saturates at `u64::MAX`
/// instead of wrapping to zero.
#[derive(Default)]
pub struct RealtimeSeqTracker {
    seqs: std::sync::Mutex<std::collections::HashMap<(String, String), u64>>,
}

impl RealtimeSeqTracker {
    /// Empty tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Allocate the next sequence for `(room, tenant)`, strictly monotonic.
    pub fn next(&self, room: &str, tenant: &str) -> u64 {
        let mut seqs = self
            .seqs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (room.to_string(), tenant.to_string());
        let next = seqs.get(&key).copied().unwrap_or(0).saturating_add(1);
        seqs.insert(key, next);
        next
    }

    /// Last sequence allocated for `(room, tenant)` (`0` when none).
    pub fn current(&self, room: &str, tenant: &str) -> u64 {
        self.seqs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&(room.to_string(), tenant.to_string()))
            .copied()
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seq_is_monotonic_per_room_tenant_and_isolated_across_keys() {
        let tracker = RealtimeSeqTracker::new();
        assert_eq!(tracker.next("room-a", "t1"), 1);
        assert_eq!(tracker.next("room-a", "t1"), 2);
        // A different room or tenant starts its own sequence.
        assert_eq!(tracker.next("room-b", "t1"), 1);
        assert_eq!(tracker.next("room-a", "t2"), 1);
        assert_eq!(tracker.current("room-a", "t1"), 2);
        assert_eq!(tracker.current("room-a", "missing"), 0);
    }

    #[test]
    fn frame_round_trips_and_reports_gaps() {
        let frame = RealtimeFrame::new(
            "evt-1",
            "room-1",
            "message",
            "acme",
            serde_json::json!({"text": "hi"}),
        )
        .with_seq(4);
        let bytes = serde_json::to_vec(&frame).expect("serialize");
        let decoded: RealtimeFrame = serde_json::from_slice(&bytes).expect("deserialize");
        assert_eq!(decoded, frame);
        assert!(decoded.follows(3));
        assert!(!decoded.follows(2));
        assert_eq!(decoded.schema_version, FRAME_SCHEMA_VERSION);
    }

    #[test]
    fn old_frame_without_additive_fields_decodes_with_defaults() {
        // A frame published by an older node carries only the base fields.
        let json = serde_json::json!({
            "event_id": "evt-9",
            "room": "room-9",
            "payload": serde_json::json!({"text": "legacy"})
        });
        let decoded: RealtimeFrame = serde_json::from_value(json).expect("decode legacy frame");
        assert_eq!(decoded.event_id, "evt-9");
        assert_eq!(decoded.seq, 0);
        assert_eq!(decoded.kind, "");
        assert_eq!(decoded.tenant, "");
        assert_eq!(decoded.schema_version, FRAME_SCHEMA_VERSION);
    }
}
