//! Deployment topology validation for the host.
//!
//! [`webx_core::config::DeploymentSection`] declares whether the host runs standalone (single
//! process, single replica) or distributed (multiple processes / replicas).
//! Standalone may use the framework's in-process defaults; a distributed
//! deployment must wire shared cross-process adapters for the coordination
//! ports the framework exposes.
//!
//! The adapter presence check probes the built DI container for the ports that
//! already exist in `webx_core` (no invented adapter). Every missing port is
//! collected into a single violation so one startup failure lists the whole
//! gap instead of surfacing one missing piece at a time.

use rust_dix::ServiceProvider;
use webx_core::cache::IDistributedCache;
use webx_core::config::AppOptions;
use webx_core::locking::IAdvisoryLock;
use webx_core::mediator::IEventPublisher;
use webx_core::rate_limit::IRateLimiter;
use webx_core::security::ISessionStore;

use crate::config_validation::ConfigViolation;

/// Human-readable labels for the shared coordination ports probed in a
/// distributed deployment.
const SHARED_CAPABILITIES: &[(&str, AdapterProbe)] = &[
    ("rate limiter", probe_rate_limiter),
    ("event publisher", probe_event_publisher),
    ("distributed cache", probe_distributed_cache),
    ("session store", probe_session_store),
    ("advisory lock", probe_advisory_lock),
];

type AdapterProbe = fn(&ServiceProvider) -> bool;

fn probe_rate_limiter(provider: &ServiceProvider) -> bool {
    !provider.get_all::<dyn IRateLimiter>().is_empty()
}

fn probe_event_publisher(provider: &ServiceProvider) -> bool {
    !provider.get_all::<dyn IEventPublisher>().is_empty()
}

fn probe_distributed_cache(provider: &ServiceProvider) -> bool {
    !provider.get_all::<dyn IDistributedCache>().is_empty()
}

fn probe_session_store(provider: &ServiceProvider) -> bool {
    !provider.get_all::<dyn ISessionStore>().is_empty()
}

fn probe_advisory_lock(provider: &ServiceProvider) -> bool {
    !provider.get_all::<dyn IAdvisoryLock>().is_empty()
}

/// Probe the built DI container for shared adapters required by a distributed
/// deployment.
///
/// Returns an empty list for [`webx_core::config::DeploymentMode::Standalone`] (in-process
/// defaults are valid). For [`webx_core::config::DeploymentMode::Distributed`] /
/// [`webx_core::config::DeploymentMode::Kubernetes`] the returned list contains one entry per
/// missing coordination port; the single operator-facing message names every
/// missing adapter in that same entry.
pub fn validate_deployment_adapters(
    provider: &ServiceProvider,
    options: &AppOptions,
) -> Vec<ConfigViolation> {
    let deployment = &options.deployment;
    if !deployment.mode.is_distributed() {
        return Vec::new();
    }

    let missing: Vec<&str> = SHARED_CAPABILITIES
        .iter()
        .filter(|(_, probe)| !probe(provider))
        .map(|(label, _)| *label)
        .collect();

    if missing.is_empty() {
        return Vec::new();
    }

    vec![ConfigViolation::new(
        "Deployment",
        "Deployment.Mode",
        format!(
            "Mode={} requires shared cross-process adapters for: {}. Standalone may use \
             in-process defaults; wire a shared adapter before running this host distributed.",
            deployment.mode.as_str(),
            missing.join(", ")
        ),
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_dix::ServiceCollection;

    #[test]
    fn standalone_requires_no_shared_adapters() {
        let provider = ServiceCollection::new()
            .build()
            .expect("empty container builds");
        let options: AppOptions =
            serde_json::from_value(serde_json::json!({})).expect("default options parse");
        assert!(validate_deployment_adapters(&provider, &options).is_empty());
    }

    #[test]
    fn distributed_lists_every_missing_adapter_in_one_violation() {
        let provider = ServiceCollection::new()
            .build()
            .expect("empty container builds");
        let options: AppOptions = serde_json::from_value(serde_json::json!({
            "Deployment": { "Mode": "Distributed" }
        }))
        .expect("distributed options parse");

        let violations = validate_deployment_adapters(&provider, &options);
        assert_eq!(violations.len(), 1);
        let message = &violations[0].message;
        for capability in [
            "rate limiter",
            "event publisher",
            "distributed cache",
            "session store",
            "advisory lock",
        ] {
            assert!(
                message.contains(capability),
                "missing {capability} in {message}"
            );
        }
    }

    #[test]
    fn kubernetes_requires_the_same_shared_adapters_as_distributed() {
        let provider = ServiceCollection::new()
            .build()
            .expect("empty container builds");
        let options: AppOptions = serde_json::from_value(serde_json::json!({
            "Deployment": { "Mode": "Kubernetes" }
        }))
        .expect("kubernetes options parse");

        let violations = validate_deployment_adapters(&provider, &options);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].message.contains("advisory lock"));
    }
}
