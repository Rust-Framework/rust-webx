//! Node-local event deduplication (W-10).
//!
//! A broadcast event can arrive on a node more than once (broker redelivery,
//! reconnect replay, a duplicate cross-node publish). [`EventDeduplicator`] keeps
//! a bounded LRU of recently seen `event_id`s so a duplicate is dropped before
//! it reaches local connections.
//!
//! Bounds:
//!
//! * capacity is explicit and eviction is oldest-first; the map never grows past
//!   the configured capacity;
//! * the critical section is pure bookkeeping (no I/O, no awaits);
//! * metrics are low-cardinality counters only: no per-room or per-tenant label
//!   is recorded, so an unbounded fan-out topic cannot blow up the label set.
//!
//! The deduplicator is process-local; it cannot catch a duplicate that arrived
//! on a different node. Cross-node idempotence stays the application's contract
//! (at-least-once delivery).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Default dedup capacity: enough for a high-fan-out room's recent window, small
/// enough to stay a few KiB of hash table on an idle node.
pub const DEFAULT_DEDUP_CAPACITY: usize = 4096;

/// Counters exposed by an [`EventDeduplicator`] for tests and metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DedupStats {
    /// Events recorded as new (accepted through the dedup gate).
    pub inserted: u64,
    /// Events recognized as duplicates and dropped.
    pub duplicates: u64,
    /// Entries evicted by the capacity bound (oldest-first).
    pub evicted: u64,
    /// Entries currently tracked.
    pub len: usize,
    /// Configured capacity.
    pub capacity: usize,
}

struct DedupState {
    /// `event_id` -> last-used monotonic stamp; the smallest stamp is the LRU entry.
    seen: HashMap<String, u64>,
    next_stamp: u64,
    capacity: usize,
}

impl DedupState {
    fn new(capacity: usize) -> Self {
        Self {
            seen: HashMap::with_capacity(capacity.min(DEFAULT_DEDUP_CAPACITY)),
            next_stamp: 0,
            capacity,
        }
    }

    /// Returns `(is_new, evicted)`: `is_new` is true when `event_id` is new (and
    /// recorded); `evicted` is true when an LRU entry was dropped to make room.
    fn record(&mut self, event_id: &str) -> (bool, bool) {
        if let Some(stamp) = self.seen.get_mut(event_id) {
            self.next_stamp = self.next_stamp.saturating_add(1);
            *stamp = self.next_stamp;
            return (false, false);
        }
        let mut evicted = false;
        if self.seen.len() >= self.capacity {
            // Evict the least-recently-used entry (smallest stamp). Ties are
            // resolved by the HashMap iterator; the stamp order is what matters.
            let lru = self
                .seen
                .iter()
                .min_by_key(|(_, stamp)| **stamp)
                .map(|(id, _)| id.clone());
            if let Some(id) = lru {
                self.seen.remove(&id);
                evicted = true;
            }
        }
        self.next_stamp = self.next_stamp.saturating_add(1);
        self.seen.insert(event_id.to_string(), self.next_stamp);
        (true, evicted)
    }
}

/// Bounded LRU deduplicator for event ids on one node.
pub struct EventDeduplicator {
    state: Mutex<DedupState>,
    inserted: AtomicU64,
    duplicates: AtomicU64,
    evicted: AtomicU64,
}

impl Default for EventDeduplicator {
    fn default() -> Self {
        Self::new(DEFAULT_DEDUP_CAPACITY)
    }
}

impl EventDeduplicator {
    /// New deduplicator bounded to `capacity` distinct event ids.
    ///
    /// A capacity below one is clamped to one entry; the map can never grow
    /// beyond the bound.
    pub fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(DedupState::new(capacity.max(1))),
            inserted: AtomicU64::new(0),
            duplicates: AtomicU64::new(0),
            evicted: AtomicU64::new(0),
        }
    }

    /// Check `event_id` and record it when new.
    ///
    /// Returns `true` for a new event (caller should deliver it), `false` for a
    /// duplicate (caller must drop it).
    pub fn check_insert(&self, event_id: &str) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (is_new, evicted) = state.record(event_id);
        if evicted {
            self.evicted.fetch_add(1, Ordering::Relaxed);
        }
        if is_new {
            self.inserted.fetch_add(1, Ordering::Relaxed);
        } else {
            self.duplicates.fetch_add(1, Ordering::Relaxed);
        }
        is_new
    }

    /// Whether `event_id` is currently tracked as seen (does not touch LRU order).
    pub fn is_duplicate(&self, event_id: &str) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .seen
            .contains_key(event_id)
    }

    /// Snapshot the counters and current load.
    pub fn stats(&self) -> DedupStats {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        DedupStats {
            inserted: self.inserted.load(Ordering::Relaxed),
            duplicates: self.duplicates.load(Ordering::Relaxed),
            evicted: self.evicted.load(Ordering::Relaxed),
            len: state.seen.len(),
            capacity: state.capacity,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_events_pass_through_and_duplicates_are_dropped() {
        let dedup = EventDeduplicator::new(16);
        assert!(dedup.check_insert("evt-1"));
        assert!(dedup.check_insert("evt-2"));
        assert!(!dedup.check_insert("evt-1"));
        assert!(!dedup.check_insert("evt-2"));
        let stats = dedup.stats();
        assert_eq!(stats.inserted, 2);
        assert_eq!(stats.duplicates, 2);
        assert_eq!(stats.len, 2);
        assert!(dedup.is_duplicate("evt-1"));
        assert!(!dedup.is_duplicate("evt-3"));
    }

    #[test]
    fn capacity_is_bounded_and_oldest_is_evicted() {
        let dedup = EventDeduplicator::new(3);
        dedup.check_insert("a");
        dedup.check_insert("b");
        dedup.check_insert("c");
        // Touch `a` so it is not the LRU entry; inserting `d` evicts `b`.
        assert!(!dedup.check_insert("a"));
        dedup.check_insert("d");

        let stats = dedup.stats();
        assert_eq!(stats.capacity, 3);
        assert_eq!(stats.len, 3);
        assert!(stats.evicted >= 1);
        assert!(dedup.is_duplicate("a"));
        assert!(dedup.is_duplicate("c"));
        assert!(dedup.is_duplicate("d"));
        assert!(!dedup.is_duplicate("b"), "oldest entry must be evicted");
    }

    #[test]
    fn capacity_below_one_is_clamped() {
        let dedup = EventDeduplicator::new(0);
        assert!(dedup.check_insert("x"));
        assert!(dedup.check_insert("y"));
        assert_eq!(dedup.stats().capacity, 1);
        assert_eq!(dedup.stats().len, 1);
    }

    #[test]
    fn repeated_touch_updates_lru_order() {
        let dedup = EventDeduplicator::new(2);
        dedup.check_insert("a");
        dedup.check_insert("b");
        assert!(!dedup.check_insert("a")); // a is fresh now
        dedup.check_insert("c"); // evicts b, keeps a
        assert!(dedup.is_duplicate("a"));
        assert!(!dedup.is_duplicate("b"));
        assert!(dedup.is_duplicate("c"));
    }
}
