//! E-04: rust-ef [`MigrationGate`] as a webx readiness contributor.
//!
//! This adapter binds a migration gate to a database provider and migration set,
//! and exposes it through the host's
//! [`IReadinessContributor`](webx_host::health::IReadinessContributor) port. The
//! gate only evaluates readiness: it never applies migrations, blocks startup,
//! or alters the schema. A not-ready gate fails `/health/ready` with `503`;
//! liveness (`/health/live`) is unaffected.
//!
//! Dependency direction stays unchanged: rust-ef remains Web-agnostic, and this
//! crate is the Web-side mapping. Applications register the contributor with
//! the host's readiness registry instead of wiring rust-ef directly into the
//! HTTP layer.

use std::sync::Arc;

use rust_ef::migration::{Migration, MigrationGate, MigrationGateConfig, ModelSnapshot};
use rust_ef::provider::IDatabaseProvider;
use webx_host::health::{IReadinessContributor, ReadinessContribution, ReadinessSeverity};

/// Binds a [`MigrationGate`] to its provider, migration set and optional model
/// snapshot, and reports readiness through the webx host.
///
/// Severity is [`ReadinessSeverity::Critical`]: a failed gate or an evaluation
/// error makes readiness report not-ready (503). The gate stays read-only.
pub struct MigrationReadinessContributor {
    provider: Arc<dyn IDatabaseProvider>,
    migrations: Vec<Migration>,
    snapshot: Option<ModelSnapshot>,
    gate: MigrationGate,
    version: Option<String>,
}

impl MigrationReadinessContributor {
    /// Bind the gate to `provider`, the local `migrations` set, and an optional
    /// model `snapshot` (enables the model/live drift check when supplied).
    pub fn new(
        provider: Arc<dyn IDatabaseProvider>,
        migrations: Vec<Migration>,
        snapshot: Option<ModelSnapshot>,
        config: MigrationGateConfig,
    ) -> Self {
        Self {
            provider,
            migrations,
            snapshot,
            gate: MigrationGate::new(config),
            version: None,
        }
    }

    /// Attach a version label reported in the health payload (non-secret).
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }
}

#[async_trait::async_trait]
impl IReadinessContributor for MigrationReadinessContributor {
    fn name(&self) -> &str {
        "migration-gate"
    }

    fn severity(&self) -> ReadinessSeverity {
        ReadinessSeverity::Critical
    }

    fn version(&self) -> Option<String> {
        self.version.clone()
    }

    async fn check(&self) -> ReadinessContribution {
        let mut contribution = match self
            .gate
            .evaluate(
                self.provider.as_ref(),
                &self.migrations,
                self.snapshot.as_ref(),
            )
            .await
        {
            Ok(report) if report.ready => ReadinessContribution::ready(),
            Ok(report) => ReadinessContribution::not_ready(report.reasons.join("; ")),
            Err(error) => ReadinessContribution::not_ready(format!(
                "migration gate evaluation failed: {error}"
            )),
        };
        if let Some(version) = &self.version {
            contribution = contribution.with_version(version.clone());
        }
        contribution
    }
}
