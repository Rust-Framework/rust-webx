# rust-webx-readiness-ef

Thin adapter that exposes a rust-ef [`MigrationGate`] to the rust-webx readiness
probe as an [`IReadinessContributor`](https://docs.rs/rust-webx).

The gate only evaluates readiness — it never applies migrations, blocks startup,
or alters the schema. A not-ready gate fails `/health/ready` with `503`; liveness
(`/health/live`) is unaffected. Dependency direction stays unchanged: rust-ef
remains Web-agnostic, and this crate is the Web-side mapping.

## Register the contributor

```rust,ignore
use rust_webx_readiness_ef::MigrationReadinessContributor;
use rust_ef::migration::{Migration, MigrationGateConfig};

let contributor = MigrationReadinessContributor::new(
    provider,            // Arc<dyn IDatabaseProvider>
    migrations,          // Vec<Migration>
    model_snapshot,      // Option<ModelSnapshot> (enables the drift check)
    MigrationGateConfig::default().with_min_version("m001"),
)
.with_version("migration-2026-12-18");

// register with the host readiness registry
registry.register_readiness(Arc::new(contributor));
```

## Reported states

- **Ready**: the applied history meets the minimum version and (when a snapshot
  is supplied) matches the model without drift.
- **Not ready (Critical, 503)**: a required migration is missing, the live
  schema drifts from the model and drift is not allowed, or the gate evaluation
  itself fails (connection/introspection down).
- **Version**: the optional label attached to the contribution is reported in
  the health payload; it must never carry a secret.

## Reference adapter note

This crate ships with `publish = false`: it is copied into a downstream service,
where the package name and wiring are owned by that service. The framework never
resolves it as an external crates.io dependency.

> Pairing: the `MigrationGate` API is released with rust-ef 2.13. Until that
> release, local builds pair this crate against a sibling rust-ef checkout via a
> temporary `[patch.crates-io]` entry that is **not** committed; release builds
> depend on rust-ef 2.13 directly.
