//! mTLS client identity with hot reload (W-03).
//!
//! The existing [`HttpClientOptions`](crate::HttpClientOptions) surface is
//! unchanged. This module adds an additive identity snapshot that a new
//! [`HttpClient`](crate::HttpClient) constructor reads at handshake time:
//!
//! * [`ClientIdentity`] is a parsed certificate chain + private key, with a
//!   redacted [`Debug`](fmt::Debug) and a truncated fingerprint only.
//! * [`ClientIdentitySnapshot`] holds the live generation and the previous one.
//!   A replacement that fails to parse leaves the old certificate in place; the
//!   next handshake continues with the retained identity.
//! * [`HotReloadClientCertResolver`] implements rustls's
//!   [`ResolvesClientCert`] and reads the snapshot per handshake, so a rotated
//!   certificate is picked up by newly established connections.
//!
//! Boundary (red-team reviewed in `docs/design/secrets-rotation.md`): a TLS
//! connection already established keeps the certificate it negotiated; pooled
//! connections reuse the existing session until they are drained. Rotation
//! therefore applies to handshakes made after the snapshot was updated, not to
//! in-flight sessions.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use rustls::client::ResolvesClientCert;
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use rustls::sign::CertifiedKey;
use rustls::SignatureScheme;

use crate::error::HttpClientError;

/// A parsed mTLS client identity: certificate chain + matching private key.
///
/// The private key is held inside rustls's [`CertifiedKey`] and never rendered
/// by `Debug` or any accessor. The fingerprint is a truncated hash of the
/// end-entity certificate DER, suitable for a startup summary or a log line.
#[derive(Clone)]
pub struct ClientIdentity {
    certified: Arc<CertifiedKey>,
    fingerprint: String,
}

impl ClientIdentity {
    /// Parse a PEM certificate chain and a PEM private key.
    ///
    /// The key may be PKCS#1, PKCS#8 or SEC1 (EC). Parsing fails on an empty
    /// chain, undecodable PEM, a key that does not match the end-entity
    /// certificate, or a key the crypto provider cannot load. Error text is
    /// operator-facing and carries no key material.
    pub fn from_pem(cert_pem: &[u8], key_pem: &[u8]) -> Result<Self, HttpClientError> {
        let chain = CertificateDer::pem_slice_iter(cert_pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| {
                HttpClientError::InvalidRequest(format!("client certificate PEM: {error}"))
            })?;
        if chain.is_empty() {
            return Err(HttpClientError::InvalidRequest(
                "client certificate chain is empty".to_string(),
            ));
        }

        let key = PrivateKeyDer::from_pem_slice(key_pem).map_err(|error| {
            HttpClientError::InvalidRequest(format!("client private key PEM: {error}"))
        })?;

        let certified =
            CertifiedKey::from_der(chain, key, &rustls::crypto::ring::default_provider()).map_err(
                |error| {
                    HttpClientError::InvalidRequest(format!(
                        "client certificate/key pair rejected: {error}"
                    ))
                },
            )?;

        let end_entity = certified
            .end_entity_cert()
            .map_err(|error| HttpClientError::InvalidRequest(format!("{error}")))?;
        let fingerprint = webx_core::secret_fingerprint(end_entity.as_ref());

        Ok(Self {
            certified: Arc::new(certified),
            fingerprint,
        })
    }

    /// Truncated fingerprint of the end-entity certificate (DER).
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub(crate) fn certified(&self) -> Arc<CertifiedKey> {
        Arc::clone(&self.certified)
    }
}

impl fmt::Debug for ClientIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientIdentity")
            .field("fingerprint", &self.fingerprint)
            .finish_non_exhaustive()
    }
}

/// Hot holder for the live mTLS client identity.
///
/// Replaces are whole generations: the previous identity is retained until the
/// next replacement. A failed caller-side parse must never reach `set`; if it
/// did, the old generation would still remain available because `set` only runs
/// on a successfully parsed [`ClientIdentity`].
pub struct ClientIdentitySnapshot {
    inner: Arc<RwLock<Option<ClientIdentity>>>,
    version: AtomicU64,
    retained: AtomicU64,
}

impl ClientIdentitySnapshot {
    /// A snapshot starting from `identity` (possibly `None` = no client auth).
    pub fn new(identity: Option<ClientIdentity>) -> Self {
        Self {
            inner: Arc::new(RwLock::new(identity)),
            version: AtomicU64::new(0),
            retained: AtomicU64::new(0),
        }
    }

    /// Install a new generation, returning the previous one.
    pub fn set(&self, identity: Option<ClientIdentity>) -> Option<ClientIdentity> {
        let mut guard = self.inner.write().expect("identity lock is not poisoned");
        let previous = guard.take();
        *guard = identity;
        self.version.fetch_add(1, Ordering::Relaxed);
        previous
    }

    /// The live identity, if one is configured.
    pub fn current(&self) -> Option<Arc<ClientIdentity>> {
        let guard = self.inner.read().expect("identity lock is not poisoned");
        guard.as_ref().map(|identity| Arc::new(identity.clone()))
    }

    /// Whether any identity is configured.
    pub fn has_certs(&self) -> bool {
        self.inner
            .read()
            .expect("identity lock is not poisoned")
            .is_some()
    }

    /// Monotonic generation counter.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }

    /// Record a reload that failed and retained the previous identity.
    ///
    /// Call this after a failed parse/load; the snapshot itself never installs
    /// a replacement that failed to build.
    pub fn record_retained(&self) {
        self.retained.fetch_add(1, Ordering::Relaxed);
    }

    /// Number of failed reloads retained so far (low-cardinality diagnostic).
    pub fn retained_total(&self) -> u64 {
        self.retained.load(Ordering::Relaxed)
    }
}

impl fmt::Debug for ClientIdentitySnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientIdentitySnapshot")
            .field("version", &self.version.load(Ordering::Relaxed))
            .field("has_certs", &self.has_certs())
            .finish_non_exhaustive()
    }
}

/// rustls client-certificate resolver backed by a [`ClientIdentitySnapshot`].
///
/// The resolver is installed once on the [`rustls::ClientConfig`]; it reads the
/// latest identity from the snapshot at every handshake. It is `Send + Sync`
/// and redacted by `Debug`.
#[derive(Clone)]
pub struct HotReloadClientCertResolver {
    snapshot: Arc<ClientIdentitySnapshot>,
}

impl HotReloadClientCertResolver {
    /// Bind the resolver to a snapshot.
    pub fn new(snapshot: Arc<ClientIdentitySnapshot>) -> Self {
        Self { snapshot }
    }

    /// The snapshot this resolver reads.
    pub fn snapshot(&self) -> &Arc<ClientIdentitySnapshot> {
        &self.snapshot
    }
}

impl fmt::Debug for HotReloadClientCertResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HotReloadClientCertResolver")
            .field("version", &self.snapshot.version())
            .finish_non_exhaustive()
    }
}

impl ResolvesClientCert for HotReloadClientCertResolver {
    fn resolve(
        &self,
        _root_hint_subjects: &[&[u8]],
        _sigschemes: &[SignatureScheme],
    ) -> Option<Arc<CertifiedKey>> {
        self.snapshot.current().map(|identity| identity.certified())
    }

    fn has_certs(&self) -> bool {
        self.snapshot.has_certs()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{CertificateParams, KeyPair};

    fn self_signed_pair() -> (Vec<u8>, Vec<u8>) {
        let key_pair = KeyPair::generate().expect("key pair");
        let cert = CertificateParams::new([])
            .expect("params")
            .self_signed(&key_pair)
            .expect("cert");
        (
            cert.pem().into_bytes(),
            key_pair.serialize_pem().into_bytes(),
        )
    }

    #[test]
    fn parses_a_valid_pair_and_redacts_debug() {
        let (cert_pem, key_pem) = self_signed_pair();
        let identity = ClientIdentity::from_pem(&cert_pem, &key_pem).expect("valid pair");
        assert_eq!(identity.fingerprint().len(), 16);
        let debug = format!("{identity:?}");
        assert!(debug.contains("fingerprint"));
        assert!(!debug.contains("PRIVATE KEY"));
        assert!(!debug.contains("BEGIN"));
    }

    #[test]
    fn rejects_an_empty_chain_and_a_mismatched_key() {
        let (_, key_pem) = self_signed_pair();
        assert!(ClientIdentity::from_pem(b"", &key_pem).is_err());

        let other_key = KeyPair::generate().expect("other key");
        let other = CertificateParams::new([])
            .expect("params")
            .self_signed(&other_key)
            .expect("other cert");
        assert!(ClientIdentity::from_pem(&other.pem().into_bytes(), &key_pem).is_err());
    }

    #[test]
    fn snapshot_replaces_generations_and_retains_on_failed_parse() {
        let (cert_a, key_a) = self_signed_pair();
        let a = ClientIdentity::from_pem(&cert_a, &key_a).expect("a");
        let snapshot = ClientIdentitySnapshot::new(Some(a));
        assert!(snapshot.has_certs());
        assert_eq!(snapshot.version(), 0);

        let (cert_b, key_b) = self_signed_pair();
        let b = ClientIdentity::from_pem(&cert_b, &key_b).expect("b");
        let previous = snapshot.set(Some(b));
        assert!(previous.is_some());
        assert_eq!(snapshot.version(), 1);
        assert_ne!(
            snapshot.current().expect("current").fingerprint(),
            previous.expect("previous").fingerprint()
        );

        // A failed parse keeps the retained generation; the caller records the
        // retention instead of installing the bad replacement.
        let bad_parse = ClientIdentity::from_pem(b"not a pem", b"not a pem");
        if bad_parse.is_err() {
            snapshot.record_retained();
        }
        assert_eq!(snapshot.retained_total(), 1);
        assert!(snapshot.current().is_some());
    }

    #[test]
    fn resolver_presents_the_latest_identity_and_omits_when_none() {
        let snapshot = Arc::new(ClientIdentitySnapshot::new(None));
        let resolver = HotReloadClientCertResolver::new(Arc::clone(&snapshot));
        assert!(!resolver.has_certs());
        assert!(resolver.resolve(&[], &[]).is_none());

        let (cert_pem, key_pem) = self_signed_pair();
        let identity = ClientIdentity::from_pem(&cert_pem, &key_pem).expect("identity");
        snapshot.set(Some(identity));
        assert!(resolver.has_certs());
        assert!(resolver.resolve(&[], &[]).is_some());
    }
}
