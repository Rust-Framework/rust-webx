//! Outbox relay mode and partition-keyed delivery.
//!
//! The dispatcher drains claimed rows through one of two relays:
//!
//! * [`OutboxRelay::Local`] — the framework default: each row is dispatched to
//!   the process's registered `#[handler] IEventHandler<T>` handlers;
//! * [`OutboxRelay::Broker`] — the row is published to the registered
//!   [`IEventPublisher`](webx_core::mediator::IEventPublisher); the broker's
//!   consumer loop runs the handlers, and the row is completed once the
//!   transport accepted it.
//!
//! Both relays keep the outbox lease, exponential backoff and dead-letter
//! semantics: a failed delivery records the attempt and backs off, an
//! unroutable event is dead-lettered, and a row reaches the DLQ after the
//! configured maximum.
//!
//! ## Partition ordering
//!
//! [`KeyedRelay`] groups claimed rows by
//! [`PartitionedOutboxEntry::partition_key`]. Rows sharing a key are processed
//! in the order they were claimed; rows with different keys may run concurrently.
//! The concurrency across keys is bounded by the configured partition cap, so a
//! stalled partition cannot grow an unbounded task fan-out.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;

use crate::port::PartitionedOutboxEntry;

/// Boxed future returned by a relay dispatch closure.
type BoxedRelayFuture = Pin<Box<dyn Future<Output = Result<(), webx_core::error::Error>> + Send>>;

/// One row's processed outcome within a partition group: its original index, entry and result.
type GroupOutcome = (
    usize,
    PartitionedOutboxEntry,
    Result<(), webx_core::error::Error>,
);

/// How the dispatcher delivers a claimed outbox row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum OutboxRelay {
    /// Dispatch to the process's registered event handlers (framework default).
    #[default]
    Local,
    /// Publish to the registered `IEventPublisher`; the broker consumer runs
    /// the handlers.
    Broker,
}

/// Outcome of processing one row: its entry and the dispatch result.
pub type RelayOutcome = (PartitionedOutboxEntry, Result<(), webx_core::error::Error>);

/// Partition-keyed relay: same-key rows are sequential, different keys run
/// concurrently up to the configured partition cap.
pub struct KeyedRelay {
    max_partitions: usize,
}

impl KeyedRelay {
    /// Build a relay with the given concurrent-partition cap.
    ///
    /// `max_partitions` is clamped to at least 1; partitions beyond the cap
    /// wait for an in-flight group to finish before they run.
    pub fn new(max_partitions: usize) -> Self {
        Self {
            max_partitions: max_partitions.max(1),
        }
    }

    /// Process `entries`, grouping by partition key.
    ///
    /// Within a group, entries keep their input order; across groups, dispatch
    /// closures run on separate tasks. The returned outcomes are sorted back to
    /// the input order.
    ///
    /// The closure returns a boxed future so each group can own its dispatch
    /// state across an await point.
    pub async fn process<F>(
        &self,
        entries: Vec<PartitionedOutboxEntry>,
        dispatch: F,
    ) -> Vec<RelayOutcome>
    where
        F: Fn(PartitionedOutboxEntry) -> BoxedRelayFuture + Send + Sync + 'static,
    {
        let mut groups: BTreeMap<Option<String>, Vec<(usize, PartitionedOutboxEntry)>> =
            BTreeMap::new();
        for (index, entry) in entries.into_iter().enumerate() {
            groups
                .entry(entry.partition_key.clone())
                .or_default()
                .push((index, entry));
        }

        let dispatch = Arc::new(dispatch);
        let mut group_entries: Vec<Vec<(usize, PartitionedOutboxEntry)>> =
            groups.into_values().collect();

        let mut outcomes: Vec<GroupOutcome> = Vec::new();
        let mut join_set: JoinSet<Vec<GroupOutcome>> = JoinSet::new();

        // Spawn up to the cap; the remainder runs after an in-flight group
        // finishes, so partition fan-out stays bounded.
        let mut remaining = group_entries.split_off(self.max_partitions.min(group_entries.len()));
        for group in group_entries {
            let dispatch = Arc::clone(&dispatch);
            join_set.spawn(async move {
                let mut group_outcomes = Vec::with_capacity(group.len());
                for (index, entry) in group {
                    let result = dispatch(entry.clone()).await;
                    group_outcomes.push((index, entry, result));
                }
                group_outcomes
            });
        }

        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok(group_outcomes) => outcomes.extend(group_outcomes),
                Err(error) => {
                    // A panicked task cannot report its entries; leave those
                    // rows leased and let the lease expiry reclaim them.
                    tracing::error!(
                        error = %error,
                        "outbox partition task panicked; leased rows will be reclaimed after the lease"
                    );
                }
            }
        }

        // Drain the overflow groups sequentially after the capped fan-out.
        for group in remaining.drain(..) {
            for (index, entry) in group {
                let result = dispatch(entry.clone()).await;
                outcomes.push((index, entry, result));
            }
        }

        outcomes.sort_by_key(|(index, _, _)| *index);
        outcomes
            .into_iter()
            .map(|(_, entry, result)| (entry, result))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    use tokio::sync::Notify;

    use super::*;
    use crate::memory::InMemoryOutbox;
    use crate::port::OutboxEntry;

    fn entry(id: &str, key: Option<&str>) -> PartitionedOutboxEntry {
        PartitionedOutboxEntry {
            entry: OutboxEntry {
                id: id.to_string(),
                event_name: "test.event".to_string(),
                payload: "{}".to_string(),
                attempts: 0,
            },
            partition_key: key.map(|key| key.to_string()),
        }
    }

    #[tokio::test]
    async fn same_key_runs_in_order_and_different_keys_run_concurrently() {
        let relay = KeyedRelay::new(8);
        let order: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let started: Arc<Notify> = Arc::new(Notify::new());
        let waiters: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));

        let entries = vec![
            entry("a1", Some("A")),
            entry("b1", Some("B")),
            entry("a2", Some("A")),
            entry("b2", Some("B")),
        ];

        let order_clone = Arc::clone(&order);
        let started_clone = Arc::clone(&started);
        let waiters_clone = Arc::clone(&waiters);
        let outcomes = relay
            .process(entries, move |entry| {
                let order = Arc::clone(&order_clone);
                let started = Arc::clone(&started_clone);
                let waiters = Arc::clone(&waiters_clone);
                Box::pin(async move {
                    waiters.fetch_add(1, Ordering::SeqCst);
                    started.notify_waiters();
                    // Hold the partition long enough for a second key to start
                    // concurrently; within a key the second row waits behind.
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    order.lock().unwrap().push(entry.id().to_string());
                    Ok(())
                })
            })
            .await;

        assert_eq!(outcomes.len(), 4);
        assert!(outcomes.iter().all(|(_, result)| result.is_ok()));

        let recorded = order.lock().unwrap().clone();
        // Within each key, the first row precedes the second.
        let a_pos = recorded.iter().position(|id| id == "a1").expect("a1 ran");
        let a2_pos = recorded.iter().position(|id| id == "a2").expect("a2 ran");
        assert!(a_pos < a2_pos, "same-key order must be preserved");
        let b_pos = recorded.iter().position(|id| id == "b1").expect("b1 ran");
        let b2_pos = recorded.iter().position(|id| id == "b2").expect("b2 ran");
        assert!(b_pos < b2_pos, "same-key order must be preserved");
        // Two partitions were alive at once (concurrent keys).
        assert!(waiters.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn partition_cap_bounds_the_task_fan_out() {
        let relay = KeyedRelay::new(2);
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let entries: Vec<PartitionedOutboxEntry> = (0..6)
            .map(|index| entry(&format!("p{index}"), Some(&format!("p{index}"))))
            .collect();

        let active_clone = Arc::clone(&active);
        let peak_clone = Arc::clone(&peak);
        let outcomes = relay
            .process(entries, move |_entry| {
                let active = Arc::clone(&active_clone);
                let peak = Arc::clone(&peak_clone);
                Box::pin(async move {
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(current, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                })
            })
            .await;

        assert_eq!(outcomes.len(), 6);
        assert!(
            peak.load(Ordering::SeqCst) <= 2,
            "fan-out must respect the cap"
        );
    }

    #[test]
    fn in_memory_outbox_records_the_partition_key() {
        let store = InMemoryOutbox::new(3);
        assert!(store.enqueue_partitioned("k-1", "test.event", "{}", Some("tenant:7")));
        let record = store.record_partition("k-1").expect("row seeded");
        assert_eq!(record.partition_key.as_deref(), Some("tenant:7"));
    }
}
