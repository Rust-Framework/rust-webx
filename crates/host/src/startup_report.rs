//! D-04 structured startup report assembly (host side).
//!
//! dix owns the [`StartupReport`] data shape, the collection snapshot and JSON
//! serialization; this module enriches the base report with host-specific
//! entries: listeners, probes, secret-source fingerprints and warnings. The
//! report never carries secret material: secret sources record a source label
//! plus an opaque truncated SHA-256 fingerprint only.

use rust_dix::StartupReport;
use sha2::{Digest as _, Sha256};
use webx_core::config::{AppOptions, DeploymentMode};

use crate::health::HealthCheckRegistry;

/// Build the enriched startup report from the dix base snapshot, options and the
/// health registry.
pub fn build_report(
    base: StartupReport,
    options: &AppOptions,
    health: &HealthCheckRegistry,
) -> StartupReport {
    let mut report = base;

    // Listeners from `App.Urls`.
    for url in &options.app.urls {
        let (scheme, address) = split_listener(url);
        report.add_endpoint(scheme, Some(address));
    }

    // Registered readiness/liveness probes.
    for entry in health.snapshot() {
        report.add_probe(entry.name, None);
    }

    add_jwt_secret_source(&mut report, options);
    add_warnings(&mut report, options, health);

    report
}

/// Split a listen URL into scheme and bound address.
fn split_listener(url: &str) -> (String, String) {
    match url.split_once("://") {
        Some((scheme, address)) => (scheme.to_string(), address.to_string()),
        None => ("http".to_string(), url.to_string()),
    }
}

fn add_jwt_secret_source(report: &mut StartupReport, options: &AppOptions) {
    let jwt = &options.jwt;
    if !jwt.secret.is_empty() {
        report.add_secret_source("jwt:secret", fingerprint(jwt.secret.as_bytes()));
    } else if let Some(file) = &jwt.secret_file {
        report.add_secret_source(format!("jwt:file:{file}"), None);
    } else {
        report.add_secret_source("jwt:none", None);
    }
}

fn add_warnings(report: &mut StartupReport, options: &AppOptions, health: &HealthCheckRegistry) {
    let deployment = &options.deployment;
    if deployment.mode == DeploymentMode::Standalone && !deployment.multi_replica {
        report.add_warning(
            "single_replica",
            "running as a standalone replica; no cross-node replication or shared store configured",
        );
    }
    if !options.jwt.secret.is_empty() && options.jwt.secret.len() < 32 {
        report.add_warning("weak_secret", "JWT secret is shorter than 32 bytes");
    }
    if health.snapshot().is_empty() {
        report.add_warning("no_health_probe", "no readiness/liveness probes registered");
    }
}

/// Truncated SHA-256 fingerprint of a secret: `sha256:<16 hex>`.
///
/// Non-reversible rotation label; the plaintext secret is not copied into the
/// report.
fn fingerprint(secret: &[u8]) -> Option<String> {
    if secret.is_empty() {
        return None;
    }
    let digest = Sha256::digest(secret);
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Some(format!("sha256:{}", &hex[..16]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use webx_core::config::AppOptions;

    fn options_with_secret(secret: &str) -> AppOptions {
        let mut options = AppOptions::default();
        options.app.urls = vec!["http://0.0.0.0:5000".to_string()];
        options.jwt.secret = secret.to_string();
        options
    }

    #[test]
    fn listeners_and_probes_are_recorded() {
        let health = HealthCheckRegistry::new();
        health.register("database", Arc::new(crate::health::HealthStatus::pass));
        let report = build_report(StartupReport::default(), &options_with_secret("x"), &health);

        let json = serde_json::to_string(&report).expect("json");
        assert!(json.contains("0.0.0.0:5000"));
        assert!(json.contains("database"));
    }

    #[test]
    fn plaintext_secret_is_absent_from_json_and_summary() {
        const PLAINTEXT: &str = "super-secret-value-9f2c";
        let health = HealthCheckRegistry::new();
        let report = build_report(
            StartupReport::default(),
            &options_with_secret(PLAINTEXT),
            &health,
        );

        let json = serde_json::to_string(&report).expect("json");
        assert!(!json.contains(PLAINTEXT), "plaintext must not leak: {json}");
        assert!(json.contains("sha256:"), "fingerprint must be present");

        let summary = report.log_summary();
        assert!(
            !summary.contains(PLAINTEXT),
            "plaintext must not leak: {summary}"
        );
    }

    #[test]
    fn standalone_deployment_records_single_replica_warning() {
        let health = HealthCheckRegistry::new();
        let report = build_report(StartupReport::default(), &options_with_secret("x"), &health);
        let codes: Vec<&str> = report.warnings.iter().map(|w| w.code.as_str()).collect();
        assert!(codes.contains(&"single_replica"));
        assert!(codes.contains(&"no_health_probe"));
    }
}
