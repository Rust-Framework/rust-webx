//! Test host factory — mirrors `src/main.rs` for `webx::spawn`.

// The route metadata lives in `inventory` statics, so the test binary has to
// reference the handler crate explicitly; otherwise the linker drops it and
// every endpoint answers 404.
use dmbit_handlers as _;

use dmbit_contracts::site::SiteConfig;
use dmbit_host::startup::{HostBuilderExt, ServiceCollectionExt};
use webx::*;

/// Build a test host with an explicit SQLite path.
///
/// `#[serial]` serialises test *functions*, but a host's schema bootstrap runs
/// in a background task and the next test can start before that task has
/// released its connections. A per-test database path removes that shared-state
/// race instead of relying on timing.
pub fn build_host_with_db(db_path: std::path::PathBuf) -> Host {
    let mut builder = Host::builder()
        .register(move |svc| svc.add_dmbit_db_at(&db_path))
        .register(|svc| svc.add_mediator())
        .add_options::<SiteConfig>("Site")
        .use_authentication();

    if AppMode::from_env() == AppMode::Production {
        builder = builder.use_production_middleware();
    }

    builder.build()
}
