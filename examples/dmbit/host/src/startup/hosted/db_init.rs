//! Schema install on host start.
//!
//! * [`DbContext::bootstrap`] creates the model (tables, indexes, foreign
//!   keys) and inserts the `has_data` seeds without writing a migration
//!   history. Since rust-ef 2.12 it is idempotent: the live schema is
//!   introspected and only missing objects are created, so it is safe to call
//!   on every restart.
//! * Remaining live-schema drift (e.g. column changes on existing tables) is
//!   detected with runtime diff and applied as an additive upgrade;
//!   removal-type changes are reported, never executed silently.
//!
//! `ensure_created` / `ensure_deleted` are test-only and are not used here.

use std::sync::Arc;

use rust_ef::db_context::DbContext;
use rust_ef::migration::MigrationEngine;
use webx::*;

use dmbit_domain::configure_without_links;
use dmbit_domain::entities::RoleUser;
use dmbit_domain::ids;

async fn ensure_schema(ctx: &mut DbContext) -> Result<()> {
    // Idempotent since rust-ef 2.12: a fresh DB installs the whole model; an
    // existing DB keeps its data and only gains whatever is missing.
    ctx.bootstrap().await?;

    let model = ctx.model().build();
    let provider = ctx.provider();
    let dialect = provider.migration_dialect();
    let live = provider.introspect().await?;

    let diff = MigrationEngine::new(dialect).diff_metas(&model, &live);
    if diff.is_empty() {
        tracing::info!("[DbInit] schema is up to date ({} tables)", live.len());
        return Ok(());
    }
    tracing::warn!(
        report = %diff.report(),
        "[DbInit] live schema drifted from the model — applying the additive upgrade"
    );
    MigrationEngine::new(dialect)
        .apply_diff(ctx.provider(), &diff)
        .await?;
    Ok(())
}

#[derive(Inject)]
pub struct DbInitService {
    /// rust-dix built-in scope factory: startup work opens its own scope.
    #[inject]
    services: Arc<dyn ScopeFactory>,
}

#[inject]
#[async_trait]
impl IHostedService for DbInitService {
    async fn start(&self) -> Result<()> {
        tracing::info!("[DbInit] Starting initialization...");

        let scope = self.services.create_scope();
        let mut ctx: DbContext = scope
            .get_owned()
            .map_err(|e| Error::internal(format!("DbContext resolution failed: {}", e)))?;

        // Bootstrap inserts `has_data` rows in entity-discovery order, which
        // differs across linkers. Seed only the principals during bootstrap,
        // then add the join row explicitly once both FKs are satisfied.
        configure_without_links(&mut ctx);
        ensure_schema(&mut ctx).await?;

        ctx.add(RoleUser {
            id: ids::seed::ROLE_USER_ADMIN.into(),
            user_id: ids::seed::USER_ADMIN.into(),
            role_id: ids::seed::ROLE_ADMIN.into(),
            created_at: 0,
        });
        ctx.save_changes().await?;

        tracing::info!("[DbInit] Default admin: admin@dmbit.local / admin123");
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        tracing::info!("[DbInit] Shutting down.");
        Ok(())
    }
}
