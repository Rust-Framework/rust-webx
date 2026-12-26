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

## Real-database verification

The crate ships ignored PG/MySQL integration tests under `tests/realdb_test.rs`:
they seed one probe migration through `ctx.migrate`, assert the contributor
reports not-ready before the probe is recorded and ready afterward, then drop
the probe table and delete its history row. TLS is enforced (a pinned root CA
when the `RUST_EF_PG_SSLROOTCERT` / `RUST_EF_MYSQL_SSL_CA` variables are set);
connection strings are read in-process only.

```text
cargo test -p rust-webx-readiness-ef --features postgres,mysql -- --ignored --test-threads=1
```
