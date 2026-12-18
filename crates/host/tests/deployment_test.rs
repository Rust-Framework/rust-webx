//! W-12 deployment topology validation at host build time.
//!
//! These tests exercise the two startup guards that depend on the built DI
//! container: the standalone/multi-replica conflict, and the distributed
//! shared-adapter gap (all missing adapters listed in one failure). They also
//! register minimal in-test fakes for the five shared coordination ports and
//! prove the Distributed and Kubernetes modes build through when the adapters
//! are present.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use webx_core::cache::{CacheResult, DistributedCacheEntryOptions, IDistributedCache};
use webx_core::locking::{AdvisoryLease, IAdvisoryLock};
use webx_core::mediator::{EventMessage, IEventPublisher};
use webx_core::rate_limit::{IRateLimiter, RateLimitDecision};
use webx_core::security::ISessionStore;
use webx_core::Result;
use webx_host::server::Host;

/// Minimal in-test fake: every shared coordination port returns a success
/// decision / empty read. These fakes exist only to satisfy the distributed
/// adapter presence check; they do not back any real cross-process state.
struct FakeSharedAdapters;

#[async_trait]
impl IRateLimiter for FakeSharedAdapters {
    async fn check(&self, _key: &str) -> RateLimitDecision {
        RateLimitDecision::allow()
    }
}

#[async_trait]
impl IEventPublisher for FakeSharedAdapters {
    async fn publish(&self, _message: EventMessage) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl IDistributedCache for FakeSharedAdapters {
    async fn get(&self, _key: &str) -> CacheResult<Option<Vec<u8>>> {
        Ok(None)
    }

    async fn set(
        &self,
        _key: &str,
        _value: Vec<u8>,
        _options: Option<&DistributedCacheEntryOptions>,
    ) -> CacheResult<()> {
        Ok(())
    }

    async fn remove(&self, _key: &str) -> CacheResult<()> {
        Ok(())
    }

    async fn refresh(&self, _key: &str) -> CacheResult<()> {
        Ok(())
    }

    async fn exists(&self, _key: &str) -> CacheResult<bool> {
        Ok(false)
    }
}

#[async_trait]
impl ISessionStore for FakeSharedAdapters {
    async fn revoke(&self, _jti: &str) -> Result<()> {
        Ok(())
    }

    async fn is_revoked(&self, _jti: &str) -> Result<bool> {
        Ok(false)
    }
}

#[async_trait]
impl IAdvisoryLock for FakeSharedAdapters {
    async fn try_acquire(&self, key: &str, ttl: Duration) -> Result<Option<AdvisoryLease>> {
        Ok(Some(AdvisoryLease {
            key: key.to_string(),
            token: "fake-test-lease".to_string(),
            ttl,
        }))
    }

    async fn release(&self, _lease: &AdvisoryLease) -> Result<bool> {
        Ok(true)
    }

    async fn renew(&self, _lease: &AdvisoryLease) -> Result<bool> {
        Ok(true)
    }
}

/// Register the five shared coordination ports so the distributed build guard
/// passes. Kept as one helper so both topology modes exercise the same wiring.
fn register_shared_adapters(
    builder: webx_host::server::HostBuilder,
) -> webx_host::server::HostBuilder {
    let adapters = Arc::new(FakeSharedAdapters);
    let rate_limiter: Arc<dyn IRateLimiter> = adapters.clone();
    let event_publisher: Arc<dyn IEventPublisher> = adapters.clone();
    let distributed_cache: Arc<dyn IDistributedCache> = adapters.clone();
    let session_store: Arc<dyn ISessionStore> = adapters.clone();
    let advisory_lock: Arc<dyn IAdvisoryLock> = adapters.clone();
    builder.register(move |svc| {
        svc.instance(rate_limiter)
            .instance(event_publisher)
            .instance(distributed_cache)
            .instance(session_store)
            .instance(advisory_lock)
    })
}

#[tokio::test]
async fn standalone_multi_replica_is_a_build_conflict() {
    let host = Host::builder()
        .mode(webx_core::mode::AppMode::Development)
        .no_spa()
        .configure(|app| {
            app.options(|o| {
                o.deployment.mode = webx_core::config::DeploymentMode::Standalone;
                o.deployment.multi_replica = true;
            });
        })
        .try_build();

    let message = match host {
        Err(error) => error.to_string(),
        Ok(_) => panic!("Standalone + MultiReplica must fail build"),
    };
    assert!(
        message.contains("MultiReplica") || message.contains("Standalone"),
        "conflict must name the deployment field, got: {message}"
    );
}

#[tokio::test]
async fn distributed_without_shared_adapters_lists_every_gap_in_one_failure() {
    let host = Host::builder()
        .mode(webx_core::mode::AppMode::Development)
        .no_spa()
        .configure(|app| {
            app.options(|o| {
                o.deployment.mode = webx_core::config::DeploymentMode::Distributed;
            });
        })
        .try_build();

    let message = match host {
        Err(error) => error.to_string(),
        Ok(_) => panic!("Distributed without shared adapters must fail build"),
    };
    for capability in [
        "rate limiter",
        "event publisher",
        "distributed cache",
        "session store",
        "advisory lock",
    ] {
        assert!(
            message.contains(capability),
            "missing {capability} in build error: {message}"
        );
    }
}

#[tokio::test]
async fn default_standalone_builds_without_adapter_requirements() {
    let host = Host::builder()
        .mode(webx_core::mode::AppMode::Development)
        .no_spa()
        .try_build();
    assert!(
        host.is_ok(),
        "default standalone must build with no shared adapters"
    );
}

#[tokio::test]
async fn distributed_with_all_shared_adapters_builds_through() {
    let host = register_shared_adapters(
        Host::builder()
            .mode(webx_core::mode::AppMode::Development)
            .no_spa(),
    )
    .configure(|app| {
        app.options(|o| {
            o.deployment.mode = webx_core::config::DeploymentMode::Distributed;
            o.deployment.multi_replica = true;
        });
    })
    .try_build();

    if let Err(error) = &host {
        panic!("Distributed with all five shared adapters must build: {error}");
    }
}

#[tokio::test]
async fn kubernetes_with_all_shared_adapters_builds_through() {
    let host = register_shared_adapters(
        Host::builder()
            .mode(webx_core::mode::AppMode::Development)
            .no_spa(),
    )
    .configure(|app| {
        app.options(|o| {
            o.deployment.mode = webx_core::config::DeploymentMode::Kubernetes;
            o.deployment.multi_replica = true;
        });
    })
    .try_build();

    if let Err(error) = &host {
        panic!("Kubernetes with all five shared adapters must build: {error}");
    }
}
