//! DbContext model configuration entry points.

use rust_ef::db_context::DbContext;

use crate::filters;
use crate::seed;

pub fn prepare_context(ctx: &mut DbContext) {
    filters::register_soft_delete(ctx);
}

pub fn register_seed(ctx: &mut DbContext) {
    seed::register(ctx);
}

pub fn configure_for_init(ctx: &mut DbContext) {
    prepare_context(ctx);
    register_seed(ctx);
}

/// Configure a fresh context with only the principal seeds.
///
/// An isolated test database can bootstrap with this configuration and add
/// the `role_users` link afterwards, avoiding a cross-linker seed-order race
/// on the foreign keys.
pub fn configure_without_links(ctx: &mut DbContext) {
    prepare_context(ctx);
    seed::register_principals(ctx);
}
