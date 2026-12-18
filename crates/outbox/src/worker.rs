//! Background dispatcher that drains the outbox through the event handlers.
//!
//! One tick is one bounded unit of work: open a DI scope, resolve the outbox
//! port, claim up to `batch_size` due rows (lease-based, compare-and-set), and
//! dispatch each row as an [`EventMessage`](webx_core::mediator::EventMessage)
//! through the process's `#[handler] IEventHandler<T>` registrations. A failed
//! tick is logged and the next one runs on schedule (a poller must survive a
//! transient database outage).
//!
//! Delivery is **at-least-once**: the event handler runs before the row is marked
//! delivered, so a crash in between re-delivers the event. Handlers must be
//! idempotent.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rust_dix::{ScopeFactory, ServiceProvider};
use webx_core::error::{Error, Result};
use webx_core::hosted::PeriodicBackgroundService;
use webx_core::mediator::{EventDispatcher, EventHandlerCache, IEventPublisher};

use crate::options::{OutboxOptions, OutboxRelayOptions};
use crate::port::IOutbox;
use crate::relay::{KeyedRelay, OutboxRelay};
use crate::time::unix_now_secs;

/// Minimum time between retention cleanups (a full delete on every tick would be
/// wasteful; once an hour is enough for day-granularity retention).
const PURGE_INTERVAL_SECS: i64 = 3_600;

/// Drains the outbox and dispatches events to the application's handlers.
pub struct OutboxDispatcher {
    services: Arc<dyn ScopeFactory>,
    provider: Arc<ServiceProvider>,
    handlers: Arc<EventHandlerCache>,
    options: OutboxOptions,
    relay_options: OutboxRelayOptions,
    last_purge: AtomicI64,
}

impl OutboxDispatcher {
    /// Build a dispatcher over the container's scopes and this process's event
    /// registrations, with the default relay (local dispatch).
    pub fn new(
        services: Arc<dyn ScopeFactory>,
        provider: Arc<ServiceProvider>,
        options: OutboxOptions,
    ) -> Self {
        Self::new_with_relay(services, provider, options, OutboxRelayOptions::default())
    }

    /// Build a dispatcher with an explicit relay mode and partition concurrency.
    pub fn new_with_relay(
        services: Arc<dyn ScopeFactory>,
        provider: Arc<ServiceProvider>,
        options: OutboxOptions,
        relay_options: OutboxRelayOptions,
    ) -> Self {
        Self {
            services,
            provider,
            handlers: Arc::new(EventHandlerCache::build()),
            options,
            relay_options,
            last_purge: AtomicI64::new(0),
        }
    }

    /// Options this dispatcher was built with.
    pub fn options(&self) -> &OutboxOptions {
        &self.options
    }

    /// Relay mode and partition concurrency this dispatcher was built with.
    pub fn relay_options(&self) -> &OutboxRelayOptions {
        &self.relay_options
    }

    async fn drain(&self) -> Result<()> {
        let scope = self.services.create_scope();
        let outbox = scope.get::<dyn IOutbox>().map_err(|error| {
            Error::internal(format!(
                "outbox dispatcher needs Arc<dyn IOutbox> registered (call add_outbox): {error}"
            ))
        })?;

        let entries = outbox
            .claim_partitioned(
                unix_now_secs(),
                self.options.batch_size(),
                self.options.lease_seconds(),
            )
            .await?;
        if entries.is_empty() {
            return Ok(());
        }

        // Broker relay publishes rows to the registered transport; local relay
        // dispatches to the process's registered handlers. Broker mode is an
        // explicit opt-in through [`OutboxRelayOptions::with_relay`].
        let publisher: Option<Arc<dyn IEventPublisher>> = match self.relay_options.relay() {
            OutboxRelay::Local => None,
            OutboxRelay::Broker => Some(scope.get::<dyn IEventPublisher>().map_err(|error| {
                Error::internal(format!(
                    "outbox broker relay needs Arc<dyn IEventPublisher> registered: {error}"
                ))
            })?),
        };

        let dispatcher =
            EventDispatcher::with_cache(Arc::clone(&self.provider), Arc::clone(&self.handlers));

        // Local-only permanent dead-letter: an event with no registered handler
        // can never succeed, so it is dead-lettered instead of retrying until
        // the retention window ends. Broker mode leaves routing to the broker
        // consumer, which owns its own dead-letter policy.
        let mut actionable = Vec::with_capacity(entries.len());
        for entry in entries {
            if publisher.is_none() && !dispatcher.has_event(&entry.entry.event_name) {
                tracing::warn!(
                    outbox_id = %entry.entry.id,
                    event = %entry.entry.event_name,
                    "outbox row dead-lettered: no handler is registered"
                );
                outbox
                    .dead_letter(
                        entry.id(),
                        &format!(
                            "no #[handler] registration for outbox event `{}`",
                            entry.entry.event_name
                        ),
                    )
                    .await?;
                continue;
            }
            actionable.push(entry);
        }

        let relay = KeyedRelay::new(self.relay_options.max_concurrent_partitions());
        let outcomes = relay
            .process(actionable, move |entry| match &publisher {
                Some(publisher) => {
                    let message = entry.to_message();
                    let publisher = Arc::clone(publisher);
                    Box::pin(async move { publisher.publish(message).await })
                }
                None => {
                    let dispatcher = dispatcher.clone();
                    Box::pin(async move { dispatcher.dispatch(&entry.to_message()).await })
                }
            })
            .await;

        for (entry, result) in outcomes {
            match result {
                Ok(()) => outbox.complete(entry.id()).await?,
                Err(error) => {
                    outbox
                        .fail(
                            entry.id(),
                            &error.to_string(),
                            self.options.retry_base_seconds(),
                        )
                        .await?;
                }
            }
        }
        Ok(())
    }

    async fn purge_if_due(&self) -> Result<()> {
        let retention = self.options.retention_seconds();
        if retention == 0 {
            return Ok(());
        }
        let now = unix_now_secs();
        let last = self.last_purge.load(Ordering::Relaxed);
        if now.saturating_sub(last) < PURGE_INTERVAL_SECS {
            return Ok(());
        }
        self.last_purge.store(now, Ordering::Relaxed);

        let scope = self.services.create_scope();
        let outbox = scope.get::<dyn IOutbox>().map_err(|error| {
            Error::internal(format!("outbox dispatcher needs Arc<dyn IOutbox>: {error}"))
        })?;
        outbox.purge(now.saturating_sub(retention)).await?;
        Ok(())
    }
}

#[async_trait]
impl PeriodicBackgroundService for OutboxDispatcher {
    fn interval(&self) -> Duration {
        self.options.interval()
    }

    async fn tick(&self) -> Result<()> {
        self.drain().await?;
        self.purge_if_due().await
    }
}
