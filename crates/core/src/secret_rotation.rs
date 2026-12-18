//! Secret rotation primitives (W-13 / R-12): provider port, hot snapshot and
//! the current/previous credential window.
//!
//! The default static configuration path is unchanged: applications that keep
//! resolving a secret through [`crate::secrets::ISecretStore`] see no new
//! behaviour. This module adds an additive, opt-in rotation seam:
//!
//! * [`ISecretProvider`] unifies the source behind a secret (env, file, store,
//!   a custom adapter, or a future external-command placeholder). A provider
//!   returns the value and a [`SecretSource`] descriptor that carries only the
//!   provenance label and a truncated fingerprint — never the material.
//! * [`SecretSnapshot<T>`] is a hot, immutable snapshot holder with a
//!   current/previous dual window. A reload that fails keeps the old credential
//!   and records a retention; a successful reload atomically promotes the old
//!   current to `previous` and installs the new value.
//! * [`ISecretSnapshot<T>`] is the read port a consumer depends on.
//!
//! Concurrency: the snapshot state is published through a single
//! `tokio::sync::watch` channel, so `current()` and a subscriber always observe
//! the same generation; there is no two-step "swap the value then notify"
//! window where two readers diverge. Replacements are whole snapshots, never
//! in-place mutation.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use sha1::Digest;
use tokio::sync::watch;

use crate::secrets::{ISecretStore, SecretError, SecretValue};

/// Truncated fingerprint of secret material.
///
/// SHA-1 over the material, first 8 bytes rendered as hex. This is a
/// correlation/diagnostic fingerprint only: it is never used for a security
/// decision and must not be treated as a key-verification digest. The fingerprint
/// is stable for the same material and differs across rotations, which lets a
/// startup summary or log line show "which generation is live" without printing
/// the secret.
pub fn secret_fingerprint(material: &[u8]) -> String {
    let digest = sha1::Sha1::digest(material);
    let mut out = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Provenance descriptor for one resolved secret (startup summary / diagnostics).
///
/// Carries the source kind, the secret name and a truncated fingerprint only.
/// The material itself is never stored here and never rendered by `Debug` or
/// [`SecretSource::redacted`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretSource {
    /// Provenance kind: `"env"`, `"file"`, `"store"`, `"provider"`,
    /// `"static"`, or `"command"`.
    pub kind: &'static str,
    /// Secret name (not the value).
    pub name: String,
    /// Truncated fingerprint of the resolved material; empty when unknown.
    pub fingerprint: String,
}

impl SecretSource {
    /// Describe a secret source.
    pub fn new(
        kind: &'static str,
        name: impl Into<String>,
        fingerprint: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            name: name.into(),
            fingerprint: fingerprint.into(),
        }
    }

    /// A redacted one-line descriptor: `kind:name#fingerprint`.
    ///
    /// The fingerprint is the only material-derived value present; the secret
    /// itself is never included.
    pub fn redacted(&self) -> String {
        format!("{}:{}#{}", self.kind, self.name, self.fingerprint)
    }
}

/// Unified secret provider port (W-13).
///
/// This is the seam a rotating consumer resolves through. The legacy
/// [`ISecretStore`] port stays unchanged; [`StoreSecretProvider`] adapts an
/// existing store to this trait so a deployment can migrate to rotation without
/// rewriting its secret mounts.
#[async_trait]
pub trait ISecretProvider: Send + Sync {
    /// Resolve the named secret.
    ///
    /// [`SecretError::NotFound`] means the deployment never provisioned it;
    /// [`SecretError::Unavailable`] means the backend could not answer right now.
    async fn provide(&self, name: &str) -> Result<SecretValue, SecretError>;

    /// Provenance descriptor for the startup summary. The default omits the
    /// fingerprint because the value has not been resolved yet; an adapter that
    /// knows the material overrides this to report the fingerprint.
    fn source(&self, name: &str) -> SecretSource {
        SecretSource {
            kind: "provider",
            name: name.to_string(),
            fingerprint: String::new(),
        }
    }
}

/// Adapt a legacy [`ISecretStore`] to [`ISecretProvider`].
pub struct StoreSecretProvider {
    store: Arc<dyn ISecretStore>,
}

impl StoreSecretProvider {
    /// Wrap an existing secret store.
    pub fn new(store: Arc<dyn ISecretStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl ISecretProvider for StoreSecretProvider {
    async fn provide(&self, name: &str) -> Result<SecretValue, SecretError> {
        self.store.get(name).await
    }

    fn source(&self, name: &str) -> SecretSource {
        SecretSource::new("store", name, String::new())
    }
}

/// Placeholder provider backed by an external command.
///
/// The trait injection point exists now; actually executing a mounted command
/// (argv, working directory, output parsing, timeout and privilege drop) is a
/// future capability and is deliberately not wired here. Until then this adapter
/// resolves as [`SecretError::Unavailable`] with an operator-facing message, so a
/// misconfigured deployment fails closed instead of silently running a shell.
#[derive(Debug, Clone)]
pub struct CommandSecretProvider {
    program: String,
    args: Vec<String>,
}

impl CommandSecretProvider {
    /// Register a future external-command provider by program and arguments.
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
        }
    }
}

#[async_trait]
impl ISecretProvider for CommandSecretProvider {
    async fn provide(&self, _name: &str) -> Result<SecretValue, SecretError> {
        Err(SecretError::Unavailable {
            name: self.program.clone(),
            detail: format!(
                "external command secret provider is a placeholder in this build (program `{}`, {} args); register a custom ISecretProvider",
                self.program,
                self.args.len()
            ),
        })
    }

    fn source(&self, name: &str) -> SecretSource {
        SecretSource::new("command", name, String::new())
    }
}

/// One generation of a rotating credential: current plus the previous one.
///
/// `previous` is the generation superseded by the latest successful reload. It
/// stays available so in-flight work bound to the old credential can finish;
/// once outstanding sessions/tokens age out, the next reload drops it.
pub struct SnapshotWindow<T> {
    /// The live credential.
    pub current: Arc<T>,
    /// The previous generation, if one has been rotated away.
    pub previous: Option<Arc<T>>,
    /// Monotonic generation counter; starts at 0 and increments per successful
    /// reload.
    pub version: u64,
}

impl<T> Clone for SnapshotWindow<T> {
    fn clone(&self) -> Self {
        Self {
            current: Arc::clone(&self.current),
            previous: self.previous.as_ref().map(Arc::clone),
            version: self.version,
        }
    }
}

impl<T> SnapshotWindow<T> {
    /// The live credential.
    pub fn current(&self) -> Arc<T> {
        Arc::clone(&self.current)
    }

    /// The previous generation, when present.
    pub fn previous(&self) -> Option<Arc<T>> {
        self.previous.as_ref().map(Arc::clone)
    }
}

/// Read port for a rotating credential snapshot.
pub trait ISecretSnapshot<T: Send + Sync>: Send + Sync {
    /// The full current/previous window.
    fn window(&self) -> SnapshotWindow<T>;

    /// Subscribe to every subsequent generation.
    ///
    /// The receiver starts from the current window; `changed()` resolves after
    /// the next successful reload. Dropping it unsubscribes.
    fn subscribe(&self) -> watch::Receiver<SnapshotWindow<T>>;

    /// The live credential.
    fn current(&self) -> Arc<T> {
        self.window().current()
    }

    /// The previous generation, when present.
    fn previous(&self) -> Option<Arc<T>> {
        self.window().previous()
    }

    /// Monotonic generation counter.
    fn version(&self) -> u64 {
        self.window().version
    }
}

/// Low-cardinality rotation counters.
///
/// Labels are fixed enumerations only; no secret name, kid or other
/// high-cardinality value is carried.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RotationMetrics {
    /// Successful credential rotations.
    pub rotated_total: u64,
    /// Reloads that failed and kept the previous credential in place.
    pub retained_total: u64,
}

/// Hot, immutable snapshot holder with a current/previous dual window.
///
/// Construct with [`SecretSnapshot::new`]. Consumers hold an
/// `Arc<dyn ISecretSnapshot<T>>`; producers call [`SecretSnapshot::set`] or
/// [`SecretSnapshot::try_reload`].
pub struct SecretSnapshot<T: Send + Sync> {
    updates: watch::Sender<SnapshotWindow<T>>,
    rotated: AtomicU64,
    retained: AtomicU64,
}

impl<T: Send + Sync> fmt::Debug for SecretSnapshot<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretSnapshot").finish_non_exhaustive()
    }
}

impl<T: Send + Sync> SecretSnapshot<T> {
    /// A holder whose initial generation is `initial`.
    pub fn new(initial: T) -> Self {
        let window = SnapshotWindow {
            current: Arc::new(initial),
            previous: None,
            version: 0,
        };
        let (updates, _receiver) = watch::channel(window);
        Self {
            updates,
            rotated: AtomicU64::new(0),
            retained: AtomicU64::new(0),
        }
    }

    /// Atomically install a new generation.
    ///
    /// The old current becomes `previous` (replacing any earlier previous), the
    /// version increments, and subscribers are notified through the single
    /// channel. Returns the previous current credential.
    pub fn set(&self, value: T) -> Arc<T> {
        let prev = self.updates.borrow().current();
        let window = SnapshotWindow {
            current: Arc::new(value),
            previous: Some(prev.clone()),
            version: self.updates.borrow().version.wrapping_add(1),
        };
        self.rotated.fetch_add(1, Ordering::Relaxed);
        self.updates.send_replace(window);
        prev
    }

    /// Reload through a producer, keeping the old credential on failure.
    ///
    /// `produce` builds the next generation. On `Ok` the new value is installed
    /// exactly as [`SecretSnapshot::set`]; on `Err` the state is left untouched
    /// and the retention counter is incremented. The error is returned unchanged
    /// so the caller can log/alert with its own classification.
    pub fn try_reload<E>(&self, produce: impl FnOnce() -> Result<T, E>) -> Result<(), E> {
        match produce() {
            Ok(value) => {
                self.set(value);
                Ok(())
            }
            Err(error) => {
                self.retained.fetch_add(1, Ordering::Relaxed);
                Err(error)
            }
        }
    }

    /// The full current/previous window.
    pub fn window(&self) -> SnapshotWindow<T> {
        self.updates.borrow().clone()
    }

    /// Low-cardinality rotation counters.
    pub fn metrics_snapshot(&self) -> RotationMetrics {
        RotationMetrics {
            rotated_total: self.rotated.load(Ordering::Relaxed),
            retained_total: self.retained.load(Ordering::Relaxed),
        }
    }
}

impl<T: Send + Sync> ISecretSnapshot<T> for SecretSnapshot<T> {
    fn window(&self) -> SnapshotWindow<T> {
        SecretSnapshot::window(self)
    }

    fn subscribe(&self) -> watch::Receiver<SnapshotWindow<T>> {
        self.updates.subscribe()
    }
}

/// A rotating secret value carrying its provenance descriptor.
///
/// This is the concrete convenience behind the JWT signing secret, the PDP
/// bearer and similar single-value credentials. The legacy static configuration
/// path does not construct one; this type is only reachable through the opt-in
/// rotation seam.
pub struct RotatingSecret {
    snapshot: SecretSnapshot<SecretValue>,
    source: SecretSource,
}

impl RotatingSecret {
    /// Start from the initial value and its provenance descriptor.
    pub fn new(value: SecretValue, source: SecretSource) -> Self {
        Self {
            snapshot: SecretSnapshot::new(value),
            source,
        }
    }

    /// The live secret value.
    pub fn current(&self) -> Arc<SecretValue> {
        self.snapshot.current()
    }

    /// The previous generation, when one has been rotated away.
    pub fn previous(&self) -> Option<Arc<SecretValue>> {
        self.snapshot.previous()
    }

    /// Provenance descriptor (source label + fingerprint only).
    pub fn source(&self) -> &SecretSource {
        &self.source
    }

    /// Monotonic generation counter.
    pub fn version(&self) -> u64 {
        self.snapshot.version()
    }

    /// Install a new generation, returning the previous current value.
    pub fn set(&self, value: SecretValue) -> Arc<SecretValue> {
        self.snapshot.set(value)
    }

    /// Low-cardinality rotation counters.
    pub fn metrics(&self) -> RotationMetrics {
        self.snapshot.metrics_snapshot()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_is_truncated_hex_and_stable() {
        let a = secret_fingerprint(b"rotation-secret");
        let b = secret_fingerprint(b"rotation-secret");
        let c = secret_fingerprint(b"other-secret");
        assert_eq!(a.len(), 16);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.chars().all(|ch| ch.is_ascii_hexdigit()));
    }

    #[test]
    fn source_redacted_never_carries_material() {
        let source = SecretSource::new("file", "Jwt__Secret", secret_fingerprint(b"top-secret"));
        let redacted = source.redacted();
        assert!(redacted.starts_with("file:Jwt__Secret#"));
        assert!(!redacted.contains("top-secret"));
    }

    #[tokio::test]
    async fn set_promotes_previous_and_notifies_subscribers() {
        let snapshot = SecretSnapshot::new("first".to_string());
        let mut receiver = snapshot.subscribe();
        assert_eq!(snapshot.current().as_str(), "first");
        assert!(snapshot.previous().is_none());
        assert_eq!(snapshot.version(), 0);

        let old = snapshot.set("second".to_string());
        assert_eq!(old.as_str(), "first");
        assert_eq!(snapshot.current().as_str(), "second");
        assert_eq!(snapshot.previous().unwrap().as_str(), "first");
        assert_eq!(snapshot.version(), 1);

        receiver
            .changed()
            .await
            .expect("a new generation is published");
        assert_eq!(receiver.borrow().current().as_str(), "second");
        assert_eq!(receiver.borrow().previous().unwrap().as_str(), "first");

        let metrics = snapshot.metrics_snapshot();
        assert_eq!(metrics.rotated_total, 1);
        assert_eq!(metrics.retained_total, 0);
    }

    #[tokio::test]
    async fn failed_reload_keeps_the_old_credential_and_counts_retention() {
        let snapshot = SecretSnapshot::new("live".to_string());
        let attempt: Result<String, &str> = Err("unavailable");

        let retained = snapshot.try_reload(|| attempt);
        assert!(retained.is_err());
        assert_eq!(snapshot.current().as_str(), "live");
        assert!(snapshot.previous().is_none());
        assert_eq!(snapshot.version(), 0);

        let metrics = snapshot.metrics_snapshot();
        assert_eq!(metrics.rotated_total, 0);
        assert_eq!(metrics.retained_total, 1);

        // A subsequent successful reload installs the new generation and the
        // previous window points at the retained credential.
        snapshot
            .try_reload(|| Ok::<String, &str>("rotated".to_string()))
            .expect("reload");
        assert_eq!(snapshot.current().as_str(), "rotated");
        assert_eq!(snapshot.previous().unwrap().as_str(), "live");
        assert_eq!(snapshot.metrics_snapshot().rotated_total, 1);
    }

    #[test]
    fn a_late_subscriber_starts_from_the_latest_generation() {
        let snapshot = SecretSnapshot::new("one".to_string());
        snapshot.set("two".to_string());
        let receiver = snapshot.subscribe();
        assert_eq!(receiver.borrow().current().as_str(), "two");
        assert_eq!(receiver.borrow().previous().unwrap().as_str(), "one");
    }

    #[test]
    fn store_provider_adapts_the_legacy_port() {
        use crate::secrets::EnvSecretStore;
        std::env::set_var("WEBX_W13_PROBE", "adapted-value");
        let provider = StoreSecretProvider::new(Arc::new(EnvSecretStore::new()));
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let value = runtime
            .block_on(provider.provide("WEBX_W13_PROBE"))
            .expect("resolved");
        assert_eq!(value.expose(), "adapted-value");
        std::env::remove_var("WEBX_W13_PROBE");
    }

    #[test]
    fn command_provider_is_a_fail_closed_placeholder() {
        let provider =
            CommandSecretProvider::new("vault", vec!["read".to_string(), "x".to_string()]);
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let error = runtime
            .block_on(provider.provide("x"))
            .expect_err("placeholder fails closed");
        assert!(matches!(error, SecretError::Unavailable { .. }));
    }

    #[test]
    fn rotation_dual_window_covers_jwt_jwks_service_credential_pdp() {
        let roles: [(&str, &str, &str); 4] = [
            ("jwt-hmac", "old-jwt-secret", "new-jwt-secret"),
            ("jwks-signing", "old-key-pair", "new-key-pair"),
            (
                "service-credential",
                "old-client-secret",
                "new-client-secret",
            ),
            ("pdp-bearer", "old-bearer", "new-bearer"),
        ];
        for (role, old, new) in roles {
            let snapshot = SecretSnapshot::new(old.to_string());

            let failed: Result<String, &str> = Err("unavailable");
            assert!(
                snapshot.try_reload(|| failed).is_err(),
                "{role}: failed reload is surfaced"
            );
            assert_eq!(snapshot.current().as_str(), old, "{role}: old retained");

            snapshot
                .try_reload(|| Ok::<String, &str>(new.to_string()))
                .expect("{role}: rotate");
            assert_eq!(snapshot.current().as_str(), new, "{role}: new live");
            assert_eq!(
                snapshot.previous().unwrap().as_str(),
                old,
                "{role}: old in previous window"
            );
            assert_ne!(
                secret_fingerprint(old.as_bytes()),
                secret_fingerprint(new.as_bytes()),
                "{role}: fingerprints differ"
            );
        }
    }

    #[test]
    fn rotating_secret_exposes_source_and_dual_window() {
        let value = SecretValue::new("hello");
        let source = SecretSource::new("file", "Jwt__Secret", secret_fingerprint(b"hello"));
        let secret = RotatingSecret::new(value, source);

        assert_eq!(secret.current().expose(), "hello");
        assert!(secret.previous().is_none());

        secret.set(SecretValue::new("world"));
        assert_eq!(secret.current().expose(), "world");
        assert_eq!(secret.previous().unwrap().expose(), "hello");
        assert!(secret.source().redacted().starts_with("file:Jwt__Secret#"));
        assert_eq!(secret.metrics().rotated_total, 1);
    }
}
