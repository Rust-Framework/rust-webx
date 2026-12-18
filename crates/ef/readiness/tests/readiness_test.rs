//! Unit tests for the rust-ef MigrationGate readiness contributor.
//!
//! A fake provider stands in for the database; no real server is required.
//! The cases cover ready / not-ready / drift-allowed / drift-blocked / version
//! reporting / evaluation-error mapping.

use std::sync::Arc;

use rust_ef::error::{EFError, EFResult};
use rust_ef::migration::{
    Migration, MigrationDialect, MigrationGateConfig, ModelSnapshot, SnapshotEntityType,
};
use rust_ef::provider::{DbValue, IAsyncConnection, IDatabaseProvider, ISqlGenerator};
use rust_webx_readiness_ef::MigrationReadinessContributor;
use webx_host::health::IReadinessContributor;

struct FakeConn;

#[async_trait::async_trait]
impl IAsyncConnection for FakeConn {
    async fn execute(&mut self, _sql: &str, _params: &[DbValue]) -> EFResult<u64> {
        Ok(0)
    }
    async fn query(&mut self, _sql: &str, _params: &[DbValue]) -> EFResult<Vec<Vec<DbValue>>> {
        Ok(Vec::new())
    }
    async fn begin_transaction(&mut self) -> EFResult<()> {
        Ok(())
    }
    async fn commit_transaction(&mut self) -> EFResult<()> {
        Ok(())
    }
    async fn rollback_transaction(&mut self) -> EFResult<()> {
        Ok(())
    }
    async fn create_savepoint(&mut self, _name: &str) -> EFResult<()> {
        Ok(())
    }
    async fn release_savepoint(&mut self, _name: &str) -> EFResult<()> {
        Ok(())
    }
    async fn rollback_to_savepoint(&mut self, _name: &str) -> EFResult<()> {
        Ok(())
    }
    async fn set_transaction_isolation(
        &mut self,
        _level: rust_ef::provider::IsolationLevel,
    ) -> EFResult<()> {
        Ok(())
    }
    fn discard(self: Box<Self>) {}
}

struct FakeGenerator;

impl ISqlGenerator for FakeGenerator {
    fn insert(&self, _t: &str, _c: &[&str], _r: bool) -> String {
        String::new()
    }
    fn update(&self, _t: &str, _s: &[&str], _w: &str) -> String {
        String::new()
    }
    fn delete(&self, _t: &str, _w: &str) -> String {
        String::new()
    }
    fn create_table(&self, _t: &str, _c: &[(String, String)]) -> String {
        String::new()
    }
    fn drop_table(&self, _t: &str) -> String {
        String::new()
    }
    fn pagination(&self, _s: Option<usize>, _t: Option<usize>) -> String {
        String::new()
    }
    fn parameter_placeholder(&self, _i: usize) -> String {
        "?".into()
    }
    fn auto_increment_syntax(&self) -> &'static str {
        ""
    }
}

/// Provider returning an empty history and empty live schema.
struct FakeProvider;

#[async_trait::async_trait]
impl IDatabaseProvider for FakeProvider {
    fn sql_generator(&self) -> &'static dyn ISqlGenerator {
        &FakeGenerator
    }
    async fn get_connection(&self) -> EFResult<Box<dyn IAsyncConnection>> {
        Ok(Box::new(FakeConn))
    }
    async fn execute_migration_command(&self, _sql: &str) -> EFResult<()> {
        Ok(())
    }
    fn name(&self) -> &str {
        "fake"
    }
    fn migration_dialect(&self) -> MigrationDialect {
        MigrationDialect::Sqlite
    }
    async fn introspect(&self) -> EFResult<Vec<rust_ef::schema::DbTable>> {
        Ok(Vec::new())
    }
}

/// Provider whose evaluation surfaces an error (connection/introspection down).
struct FailingProvider;

#[async_trait::async_trait]
impl IDatabaseProvider for FailingProvider {
    fn sql_generator(&self) -> &'static dyn ISqlGenerator {
        &FakeGenerator
    }
    async fn get_connection(&self) -> EFResult<Box<dyn IAsyncConnection>> {
        Err(EFError::connection("simulated connection failure"))
    }
    async fn execute_migration_command(&self, _sql: &str) -> EFResult<()> {
        Ok(())
    }
    fn name(&self) -> &str {
        "failing"
    }
    fn migration_dialect(&self) -> MigrationDialect {
        MigrationDialect::Sqlite
    }
    async fn introspect(&self) -> EFResult<Vec<rust_ef::schema::DbTable>> {
        Err(EFError::connection("simulated introspection failure"))
    }
}

fn empty_migrations() -> Vec<Migration> {
    Vec::new()
}

fn model_snapshot() -> ModelSnapshot {
    ModelSnapshot {
        migration_id: "2026-12-18".to_string(),
        entity_types: vec![SnapshotEntityType {
            type_name: "Order".to_string(),
            table_name: "order".to_string(),
            columns: Vec::new(),
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            table_options: Default::default(),
            is_view: false,
            is_keyless: false,
            comment: None,
        }],
    }
}

#[tokio::test]
async fn default_gate_without_snapshot_is_ready() {
    let contributor = MigrationReadinessContributor::new(
        Arc::new(FakeProvider),
        empty_migrations(),
        None,
        MigrationGateConfig::default(),
    );
    let contribution = contributor.check().await;
    assert!(contribution.ready);
    assert!(contribution.detail.is_none());
}

#[tokio::test]
async fn missing_minimum_version_is_not_ready() {
    let config = MigrationGateConfig::default().with_min_version("m001");
    let contributor = MigrationReadinessContributor::new(
        Arc::new(FakeProvider),
        empty_migrations(),
        None,
        config,
    );
    let contribution = contributor.check().await;
    assert!(!contribution.ready);
    assert!(contribution
        .detail
        .as_deref()
        .unwrap()
        .contains("minimum migration 'm001'"));
}

#[tokio::test]
async fn disallowed_drift_is_not_ready() {
    // The model snapshot declares an `order` table; the fake live schema is
    // empty, so the gate reports drift. Drift is disallowed by default.
    let contributor = MigrationReadinessContributor::new(
        Arc::new(FakeProvider),
        empty_migrations(),
        Some(model_snapshot()),
        MigrationGateConfig::default(),
    );
    let contribution = contributor.check().await;
    assert!(!contribution.ready);
    assert!(contribution.detail.as_deref().unwrap().contains("drift"));
}

#[tokio::test]
async fn allowed_drift_stays_ready() {
    let contributor = MigrationReadinessContributor::new(
        Arc::new(FakeProvider),
        empty_migrations(),
        Some(model_snapshot()),
        MigrationGateConfig::default().allow_drift(true),
    );
    let contribution = contributor.check().await;
    assert!(contribution.ready);
}

#[tokio::test]
async fn contributor_reports_attached_version() {
    let contributor = MigrationReadinessContributor::new(
        Arc::new(FakeProvider),
        empty_migrations(),
        None,
        MigrationGateConfig::default(),
    )
    .with_version("migration-2026-12-18");
    assert_eq!(
        contributor.version().as_deref(),
        Some("migration-2026-12-18")
    );
    let contribution = contributor.check().await;
    assert_eq!(
        contribution.version.as_deref(),
        Some("migration-2026-12-18")
    );
}

#[tokio::test]
async fn evaluation_error_maps_to_not_ready() {
    let contributor = MigrationReadinessContributor::new(
        Arc::new(FailingProvider),
        empty_migrations(),
        None,
        MigrationGateConfig::default(),
    );
    let contribution = contributor.check().await;
    assert!(!contribution.ready);
    assert!(contribution
        .detail
        .as_deref()
        .unwrap()
        .contains("evaluation failed"));
}
