//! Single-flight port: coalesce concurrent identical work into one in-flight
//! call.
//!
//! Several tasks may ask for the same expensive computation (catalog refresh,
//! config fetch, warm-up) at the same moment. A singleflight keeps only one
//! producer per key; the other callers wait and receive the shared result.
//!
//! Semantics:
//! * **Concurrent merge** — callers hitting the same key while it is in flight
//!   share the producer's result.
//! * **Failures are not cached** — a producer error clears the in-flight slot;
//!   the next call retries instead of inheriting a stale failure.
//! * **No result memoization after completion** — singleflight only coalesces
//!   in-flight work; it is not a cache. Successful results are not retained
//!   for later callers.
//! * **Cancellation safety** — a cancelled producer does not poison the slot;
//!   the cell clears and the next call starts fresh.
//!
//! The in-memory [`InMemorySingleFlight`] coalesces within one process. The
//! Redis adapter implements the same port over a shared advisory lock; it
//! dedupes across instances by mutual exclusion, not by replicating results.

use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::ops::Deref;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use tokio::sync::OnceCell;

use crate::error::Error;

/// Shared output of a flight. Callers downcast back to the concrete type.
pub trait FlightValue: Send + Sync + 'static {
    /// Erase the type for storage and downcast.
    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync>;
}

/// Concrete value shared across waiters.
pub struct Shared<T>(pub T);

impl<T: Send + Sync + 'static> FlightValue for Shared<T> {
    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

impl<T> Deref for Shared<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl dyn FlightValue {
    /// Downcast the shared output to `T`. Fails with a state error when the
    /// concrete type does not match.
    pub fn downcast<T: FlightValue + 'static>(self: Arc<Self>) -> Result<Arc<T>, Error> {
        let any = self.into_any();
        any.downcast::<T>()
            .map_err(|_| Error::state("single-flight value type mismatch"))
    }
}

/// Producer for one flight. Implemented by [`flight_factory`] for closures;
/// adapters can provide their own.
#[async_trait::async_trait]
pub trait FlightFactory: Send + Sync + 'static {
    /// Produce the shared value. An error clears the in-flight slot.
    async fn produce(&self) -> Result<Arc<dyn FlightValue>, Error>;
}

/// Adapter that runs a closure as a [`FlightFactory`].
pub struct ClosureFactory<F> {
    f: F,
}

#[async_trait::async_trait]
impl<F, Fut, T> FlightFactory for ClosureFactory<F>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<T, Error>> + Send,
    T: Send + Sync + 'static,
{
    async fn produce(&self) -> Result<Arc<dyn FlightValue>, Error> {
        let value = (self.f)().await?;
        Ok(Arc::new(Shared(value)))
    }
}

/// Build a [`FlightFactory`] from a closure returning a future.
pub fn flight_factory<F, Fut, T>(f: F) -> Arc<dyn FlightFactory>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<T, Error>> + Send,
    T: Send + Sync + 'static,
{
    Arc::new(ClosureFactory { f })
}

/// Single-flight port.
#[async_trait]
pub trait ISingleFlight: Send + Sync + 'static {
    /// Run `factory` for `key`, coalescing concurrent callers of the same key.
    async fn execute(
        &self,
        key: &str,
        factory: &Arc<dyn FlightFactory>,
    ) -> Result<Arc<dyn FlightValue>, Error>;
}

type FlightCell = OnceCell<Arc<dyn FlightValue>>;

/// Process-local singleflight.
pub struct InMemorySingleFlight {
    inner: Mutex<HashMap<String, Arc<FlightCell>>>,
}

impl Default for InMemorySingleFlight {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemorySingleFlight {
    /// An empty singleflight.
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    fn cell(&self, key: &str) -> Arc<FlightCell> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(FlightCell::new()))
            .clone()
    }

    /// Drop the in-flight slot after completion so later calls start fresh.
    fn finish(&self, key: &str, cell: &Arc<FlightCell>) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(current) = inner.get(key) {
            if Arc::ptr_eq(current, cell) {
                inner.remove(key);
            }
        }
    }
}

#[async_trait]
impl ISingleFlight for InMemorySingleFlight {
    async fn execute(
        &self,
        key: &str,
        factory: &Arc<dyn FlightFactory>,
    ) -> Result<Arc<dyn FlightValue>, Error> {
        if key.is_empty() {
            return Err(Error::validation("single-flight key must not be empty"));
        }
        let cell = self.cell(key);
        // `get_or_try_init` coalesces concurrent callers onto the first
        // initializer; on error the cell clears itself, so the next call
        // retries instead of inheriting the failure.
        let value = cell
            .get_or_try_init(|| factory.produce())
            .await
            .inspect_err(|_| self.finish(key, &cell))?;
        let value = Arc::clone(value);
        self.finish(key, &cell);
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    #[tokio::test]
    async fn concurrent_callers_share_one_producer() {
        let flight = Arc::new(InMemorySingleFlight::new());
        let calls = Arc::new(AtomicU32::new(0));

        let factory = {
            let calls = Arc::clone(&calls);
            flight_factory(move || {
                let calls = Arc::clone(&calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Ok::<u32, Error>(42)
                }
            })
        };

        let mut handles = Vec::new();
        for _ in 0..12 {
            let flight = Arc::clone(&flight);
            let factory = Arc::clone(&factory);
            handles.push(tokio::spawn(async move {
                let value = flight.execute("catalog", &factory).await.expect("flight");
                let shared = value.downcast::<Shared<u32>>().expect("type");
                **shared
            }));
        }
        let mut results = Vec::new();
        for handle in handles {
            results.push(handle.await.expect("waiter joined"));
        }
        assert!(results.iter().all(|r| *r == 42));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one producer only");
    }

    #[tokio::test]
    async fn failure_is_not_cached() {
        let flight = Arc::new(InMemorySingleFlight::new());
        let attempts = Arc::new(AtomicU32::new(0));

        let factory = {
            let attempts = Arc::clone(&attempts);
            flight_factory(move || {
                let attempts = Arc::clone(&attempts);
                async move {
                    let n = attempts.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        Err::<u32, Error>(Error::unavailable("transient"))
                    } else {
                        Ok(7)
                    }
                }
            })
        };

        let first = flight.execute("key", &factory).await;
        assert!(first.is_err());
        let second = flight
            .execute("key", &factory)
            .await
            .expect("retry after failure is not cached");
        let shared = second.downcast::<Shared<u32>>().expect("type");
        assert_eq!(**shared, 7);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn different_keys_do_not_merge() {
        let flight = Arc::new(InMemorySingleFlight::new());
        let calls = Arc::new(AtomicU32::new(0));
        let factory = {
            let calls = Arc::clone(&calls);
            flight_factory(move || {
                let calls = Arc::clone(&calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok::<u32, Error>(1)
                }
            })
        };
        let _ = flight.execute("a", &factory).await;
        let _ = flight.execute("b", &factory).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn cancelled_producer_does_not_poison_the_slot() {
        let flight = Arc::new(InMemorySingleFlight::new());
        let calls = Arc::new(AtomicU32::new(0));
        let factory = {
            let calls = Arc::clone(&calls);
            flight_factory(move || {
                let calls = Arc::clone(&calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    Ok::<u32, Error>(3)
                }
            })
        };

        let first = tokio::spawn({
            let flight = Arc::clone(&flight);
            let factory = Arc::clone(&factory);
            async move { flight.execute("k", &factory).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        first.abort();

        let second = flight
            .execute("k", &factory)
            .await
            .expect("cancelled slot retries");
        let shared = second.downcast::<Shared<u32>>().expect("type");
        assert_eq!(**shared, 3);
    }
}
