//! Leader-elected hosted service.
//!
//! Wraps a regular [`BackgroundService`] so it only runs on the current
//! leader instance. Election uses a [`IFencedLock`](webx_core::fencing::IFencedLock)
//! lease:
//!
//! * the leader renews the lease at `ttl / 3`;
//! * a renewal failure (lease expired, taken over, backend unreachable) stops
//!   the inner service immediately;
//! * a non-leader instance stays idle and **remains ready** — it contributes
//!   no readiness failure, matching the W-12 `/health/ready` contract;
//! * after losing the lease the service loops back to re-acquire, with a
//!   `ttl / 3` backoff so takeover and failover converge within `2 × ttl`.
//!
//! The inner service only ever runs while its holder still owns the lease. A
//! lease loss is terminal for that run: the service must keep working from
//! the fencing token / conditional writes it already holds, never write after
//! losing the lease.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use webx_core::error::Error;
use webx_core::fencing::IFencedLock;
use webx_core::hosted::{delay, BackgroundService, CancellationToken};

/// Runs an inner service only on the elected leader.
pub struct LeaderElectedService {
    inner: Arc<dyn BackgroundService>,
    lock: Arc<dyn IFencedLock>,
    key: String,
    owner: String,
    ttl: Duration,
}

impl LeaderElectedService {
    /// Wrap `inner` behind `lock`; election lease key is `key`, holder identity
    /// is `owner`, lease lifetime is `ttl`.
    pub fn new(
        inner: Arc<dyn BackgroundService>,
        lock: Arc<dyn IFencedLock>,
        key: impl Into<String>,
        owner: impl Into<String>,
        ttl: Duration,
    ) -> Self {
        Self {
            inner,
            lock,
            key: key.into(),
            owner: owner.into(),
            ttl,
        }
    }

    /// Lease renewal interval: one third of the TTL.
    fn renew_interval(&self) -> Duration {
        self.ttl / 3
    }
}

#[async_trait]
impl BackgroundService for LeaderElectedService {
    async fn execute(&self, ct: CancellationToken) -> webx_core::error::Result<()> {
        let renew_interval = self.renew_interval();

        loop {
            if ct.is_cancelled() {
                return Ok(());
            }

            let lease = match self.lock.acquire(&self.key, &self.owner, self.ttl).await {
                Ok(Some(lease)) => lease,
                Ok(None) => {
                    // Another holder owns the lease: stay idle and ready.
                    if !delay(&ct, renew_interval).await {
                        return Ok(());
                    }
                    continue;
                }
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        key = %self.key,
                        "leader lease acquire failed; retrying"
                    );
                    if !delay(&ct, renew_interval).await {
                        return Ok(());
                    }
                    continue;
                }
            };

            let child = CancellationToken::new();
            let child_token = child.clone();
            let inner = Arc::clone(&self.inner);
            let mut task = tokio::spawn(async move { inner.execute(child_token).await });

            let mut lease_lost = false;
            loop {
                tokio::select! {
                    _ = ct.cancelled() => {
                        child.cancel();
                        let _ = task.await;
                        break;
                    }
                    _ = child.cancelled() => {
                        break;
                    }
                    _ = tokio::time::sleep(renew_interval) => {
                        match self.lock.renew(&lease).await {
                            Ok(true) => {}
                            Ok(false) | Err(_) => {
                                lease_lost = true;
                                tracing::warn!(
                                    key = %self.key,
                                    "leader lease lost; stopping inner service"
                                );
                                child.cancel();
                                let _ = task.await;
                                break;
                            }
                        }
                    }
                    completed = &mut task => {
                        return completed.unwrap_or_else(|join| {
                            Err(Error::state(format!("leader service task joined: {join}")))
                        });
                    }
                }
            }

            // Best-effort release; a stale holder cannot free a new owner's lock
            // (the fenced lock rejects a token mismatch).
            let _ = self.lock.release(&lease).await;
            if ct.is_cancelled() {
                return Ok(());
            }
            if lease_lost && !delay(&ct, renew_interval).await {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Mutex, PoisonError};
    use webx_core::fencing::{FencedLease, IFencedLock, InMemoryFencedLock};

    struct CountingService {
        runs: Arc<AtomicU32>,
    }

    #[async_trait::async_trait]
    impl BackgroundService for CountingService {
        async fn execute(&self, ct: CancellationToken) -> webx_core::error::Result<()> {
            while delay(&ct, Duration::from_millis(5)).await {
                self.runs.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }
    }

    /// Scripted fenced lock: the first acquisition wins; the configured renew
    /// outcomes are consumed in order, after which the lease is sealed (another
    /// holder owns it) so neither renewal, release, nor re-acquisition can
    /// succeed. This removes real-clock timing from the lease-loss test.
    enum ScriptedState {
        Free,
        Held { token: String },
        Sealed,
    }

    struct ScriptedLock {
        inner: Mutex<(ScriptedState, VecDeque<bool>)>,
    }

    impl ScriptedLock {
        fn new(renews: Vec<bool>) -> Self {
            Self {
                inner: Mutex::new((ScriptedState::Free, VecDeque::from(renews))),
            }
        }
    }

    #[async_trait]
    impl IFencedLock for ScriptedLock {
        async fn acquire(
            &self,
            key: &str,
            owner: &str,
            ttl: Duration,
        ) -> Result<Option<FencedLease>, webx_core::error::Error> {
            let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            match state.0 {
                ScriptedState::Free => {
                    let fencing = 1;
                    let token = format!("token-{fencing}");
                    state.0 = ScriptedState::Held {
                        token: token.clone(),
                    };
                    Ok(Some(FencedLease {
                        key: key.to_string(),
                        owner: owner.to_string(),
                        token,
                        fencing,
                        ttl,
                    }))
                }
                _ => Ok(None),
            }
        }

        async fn renew(&self, lease: &FencedLease) -> Result<bool, webx_core::error::Error> {
            let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let ScriptedState::Held { token } = &state.0 else {
                return Ok(false);
            };
            if token != &lease.token {
                return Ok(false);
            }
            let ok = state.1.pop_front().unwrap_or(true);
            if !ok {
                state.0 = ScriptedState::Sealed;
            }
            Ok(ok)
        }

        async fn release(&self, lease: &FencedLease) -> Result<bool, webx_core::error::Error> {
            let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let ScriptedState::Held { token } = &state.0 else {
                return Ok(false);
            };
            if token != &lease.token {
                return Ok(false);
            }
            state.0 = ScriptedState::Free;
            Ok(true)
        }
    }

    struct RecorderService {
        ticks: Arc<AtomicU32>,
        started: Arc<AtomicBool>,
        stopped: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl BackgroundService for RecorderService {
        async fn execute(&self, ct: CancellationToken) -> webx_core::error::Result<()> {
            self.started.store(true, Ordering::SeqCst);
            while delay(&ct, Duration::from_millis(5)).await {
                self.ticks.fetch_add(1, Ordering::SeqCst);
            }
            self.stopped.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn leader_runs_inner_service_and_non_leader_stays_idle() {
        let lock: Arc<dyn IFencedLock> = Arc::new(InMemoryFencedLock::new());
        let runs_a = Arc::new(AtomicU32::new(0));
        let runs_b = Arc::new(AtomicU32::new(0));

        let service_a = Arc::new(CountingService {
            runs: Arc::clone(&runs_a),
        });
        let service_b = Arc::new(CountingService {
            runs: Arc::clone(&runs_b),
        });

        let leader = LeaderElectedService::new(
            service_a,
            Arc::clone(&lock),
            "queue",
            "node-a",
            Duration::from_secs(30),
        );
        let follower = LeaderElectedService::new(
            service_b,
            Arc::clone(&lock),
            "queue",
            "node-b",
            Duration::from_secs(30),
        );

        let ct = CancellationToken::new();
        let a = tokio::spawn({
            let ct = ct.clone();
            async move { leader.execute(ct).await }
        });
        let b = tokio::spawn({
            let ct = ct.clone();
            async move { follower.execute(ct).await }
        });

        tokio::time::sleep(Duration::from_millis(40)).await;
        ct.cancel();
        let _ = a.await;
        let _ = b.await;

        assert!(runs_a.load(Ordering::SeqCst) > 0, "leader runs the service");
        assert_eq!(runs_b.load(Ordering::SeqCst), 0, "follower stays idle");
    }

    #[tokio::test]
    async fn losing_the_lease_stops_the_inner_service() {
        // First renewal succeeds; the second fails, sealing the lease.
        let lock: Arc<dyn IFencedLock> = Arc::new(ScriptedLock::new(vec![true, false]));
        let ticks = Arc::new(AtomicU32::new(0));
        let started = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let inner = Arc::new(RecorderService {
            ticks: Arc::clone(&ticks),
            started: Arc::clone(&started),
            stopped: Arc::clone(&stopped),
        });

        let service =
            LeaderElectedService::new(inner, lock, "queue", "node-a", Duration::from_millis(30));

        let ct = CancellationToken::new();
        let handle = tokio::spawn({
            let ct = ct.clone();
            async move { service.execute(ct).await }
        });

        // Wait for the inner service to start, then for the lease loss to wind
        // it down; a bounded poll keeps the test deterministic.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !started.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(started.load(Ordering::SeqCst), "inner service started");

        while !stopped.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        ct.cancel();
        let _ = handle.await;

        assert!(
            stopped.load(Ordering::SeqCst),
            "inner loop stopped after lease loss"
        );
        let after_loss = ticks.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            ticks.load(Ordering::SeqCst),
            after_loss,
            "no ticks after the inner service wound down"
        );
    }
}
