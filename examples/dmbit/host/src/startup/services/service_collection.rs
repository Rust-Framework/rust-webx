//! `IServiceCollection` extensions — ASP.NET Core `AddDbContext` analogue.

use std::sync::Arc;

use dmbit_domain::prepare_context;
use rust_ef::db_context::{DbContext, DbContextOptionsBuilder};
use rust_ef_sqlite::DbContextOptionsBuilderExt as _;
use webx::rust_dix::ServiceCollection;
use webx::*;

/// Dmbit DI registration helpers.
pub trait ServiceCollectionExt {
    /// Scoped SQLite `DbContext` at `<app_base>/app.db`.
    fn add_dmbit_db(self) -> Self;

    /// Scoped SQLite `DbContext` at an explicit path.
    ///
    /// Used by tests that need a database isolated from other hosts in the
    /// same process; production composition should use [`Self::add_dmbit_db`].
    fn add_dmbit_db_at(self, path: &std::path::Path) -> Self;
}

impl ServiceCollectionExt for ServiceCollection {
    fn add_dmbit_db(self) -> Self {
        self.add_dmbit_db_at(&app_base().join("app.db"))
    }

    fn add_dmbit_db_at(self, path: &std::path::Path) -> Self {
        let path = path.to_path_buf();
        let mut db = DbContextOptionsBuilder::new();
        db.use_sqlite(&path.to_string_lossy());
        tracing::info!("[dmbit] SQLite path: {}", path.display());

        let options = Arc::new(db.build());
        // Build the provider once at composition time so a broken connection
        // string fails the host start instead of the first request.
        options
            .create_provider()
            .expect("DbContext provider initialization failed at startup");

        self.scoped(move |_| {
            let mut ctx = DbContext::from_options(&options).expect("Failed to create DbContext");
            prepare_context(&mut ctx);
            Arc::new(ctx)
        })
    }
}
