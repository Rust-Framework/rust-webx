//! W-12 deployment topology validation at host build time.
//!
//! These tests exercise the two startup guards that depend on the built DI
//! container: the standalone/multi-replica conflict, and the distributed
//! shared-adapter gap (all missing adapters listed in one failure).

use webx_host::server::Host;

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
