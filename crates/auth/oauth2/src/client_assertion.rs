//! RFC 7523 `private_key_jwt` client assertion (RS256).
//!
//! Instead of sending a shared secret at the token endpoint, the client signs a
//! short-lived JWT with its RSA private key and presents it as the
//! `client_assertion` form parameter. The assertion carries:
//!
//! * `iss` / `sub` — the registered `client_id`;
//! * `aud` — the token endpoint (the authorization server), overridable;
//! * `jti` — a random per-assertion identifier (replay nonce);
//! * `iat` / `exp` — issued now, expired after a short lifetime clamped to
//!   `[60s, 300s]` (5 minutes, RFC 7523 §3.1).
//!
//! The private key, the assertion and the signature are **never** rendered by
//! `Debug`, logged or placed in a client-visible error. The signing key is
//! parsed once at client construction; a malformed key fails start-up instead
//! of on the first call.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::sha2::{Digest, Sha256};
use rsa::{Pkcs1v15Sign, PrivateKey};
use serde_json::json;
use uuid::Uuid;
use webx_core::error::{Error, Result};
use webx_core::secret_rotation::{ISecretSnapshot, RotationMetrics, SecretSnapshot};
use webx_core::time::IClock;

/// Assertion lifetime floor: a zero/negative expiry is rejected outright by
/// most IdPs, so the assertion must outlive a single round trip.
const MIN_ASSERTION_TTL: Duration = Duration::from_secs(60);

/// Assertion lifetime ceiling: RFC 7523 §3.1 calls for a short-lived token;
/// 5 minutes is the W-03 upper bound, not a configurable knob beyond it.
const MAX_ASSERTION_TTL: Duration = Duration::from_secs(300);

/// Default assertion lifetime.
const DEFAULT_ASSERTION_TTL: Duration = Duration::from_secs(120);

/// RFC 7523 `private_key_jwt` settings for one service account.
///
/// This is an additive authentication mode: when [`Some`](Some) the client
/// authenticates with an RS256 assertion and the configured shared secret is
/// never sent. [`None`] (the default) keeps the existing
/// `client_secret_basic` / `client_secret_post` behavior.
#[derive(Clone)]
pub struct PrivateKeyJwtConfig {
    /// RSA private key in PEM (PKCS#8 `BEGIN PRIVATE KEY` or PKCS#1
    /// `BEGIN RSA PRIVATE KEY`). Redacted from `Debug`.
    pub private_key_pem: String,
    /// `aud` claim of the assertion; defaults to the token endpoint URL when
    /// `None` (RFC 7523 §3.1: the audience is the authorization server).
    pub audience: Option<String>,
    /// Assertion lifetime, clamped to `[60s, 300s]`; default 120s.
    pub assertion_ttl: Duration,
}

impl Default for PrivateKeyJwtConfig {
    fn default() -> Self {
        Self {
            private_key_pem: String::new(),
            audience: None,
            assertion_ttl: DEFAULT_ASSERTION_TTL,
        }
    }
}

impl fmt::Debug for PrivateKeyJwtConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrivateKeyJwtConfig")
            .field("private_key_pem", &"<redacted>")
            .field("audience", &self.audience)
            .field("assertion_ttl", &self.assertion_ttl)
            .finish()
    }
}

impl PrivateKeyJwtConfig {
    /// Settings with the given PEM private key; audience defaults to the token
    /// endpoint, lifetime to 120s.
    pub fn new(private_key_pem: impl Into<String>) -> Self {
        Self {
            private_key_pem: private_key_pem.into(),
            ..Self::default()
        }
    }

    /// Override the assertion `aud` claim (default: the token endpoint URL).
    pub fn with_audience(mut self, audience: impl Into<String>) -> Self {
        self.audience = Some(audience.into());
        self
    }

    /// Set the assertion lifetime; clamped to `[60s, 300s]`.
    pub fn with_assertion_ttl(mut self, ttl: Duration) -> Self {
        self.assertion_ttl = ttl;
        self
    }
}

/// Parsed RSA signing key, held outside `Debug` so neither the key nor its
/// PEM source can leak through a `tracing` field or an error context.
pub(crate) struct SigningKey {
    key: PrivateKey,
}

impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigningKey").finish_non_exhaustive()
    }
}

impl SigningKey {
    /// Parse a PKCS#8 or PKCS#1 PEM private key.
    ///
    /// The two formats are tried in order; a key that is neither returns a
    /// configuration defect ([`Error::di`]) without echoing the PEM back.
    pub(crate) fn from_pem(pem: &str) -> Result<Self> {
        let pem = pem.trim();
        let key = PrivateKey::from_pkcs8_pem(pem)
            .or_else(|_| PrivateKey::from_pkcs1_pem(pem))
            .map_err(|_| {
                Error::di("OAuth2 private_key_jwt private key is not a valid PKCS#8 or PKCS#1 PEM")
            })?;
        Ok(Self { key })
    }

    /// Mint one RS256 client assertion (RFC 7523 §3.1).
    ///
    /// `audience` is the assertion audience (already defaulted to the token
    /// endpoint by the caller). The returned compact JWT is signed over the
    /// base64url-encoded header and claims; the signing input and signature are
    /// secret-adjacent and must not be logged.
    pub(crate) fn assertion(
        &self,
        client_id: &str,
        audience: &str,
        clock: &dyn IClock,
        ttl: Duration,
    ) -> Result<String> {
        let ttl = ttl.clamp(MIN_ASSERTION_TTL, MAX_ASSERTION_TTL);
        let iat = clock.now_unix();
        let exp = iat.saturating_add(ttl.as_secs());

        let header = json!({ "alg": "RS256", "typ": "JWT" });
        let claims = json!({
            "iss": client_id,
            "sub": client_id,
            "aud": audience,
            "jti": Uuid::new_v4().to_string(),
            "iat": iat,
            "exp": exp,
        });
        let header_b64 = b64url(
            serde_json::to_vec(&header).map_err(|_| Error::di("cannot encode the JWT header"))?,
        );
        let claims_b64 = b64url(
            serde_json::to_vec(&claims).map_err(|_| Error::di("cannot encode the JWT claims"))?,
        );
        let signing_input = format!("{header_b64}.{claims_b64}");

        let digest = Sha256::digest(signing_input.as_bytes());
        let signature = self
            .key
            .sign(Pkcs1v15Sign::new::<Sha256>(), &digest)
            .map_err(|_| Error::di("OAuth2 private_key_jwt assertion signing failed"))?;
        Ok(format!("{signing_input}.{}", b64url(signature)))
    }
}

/// Hot-rotating RFC 7523 signing-key holder (W-13).
///
/// Holds the active signing key and retains the previous generation in the
/// verification window. A key that fails to parse keeps the current key and
/// records a retention; the old generation stays available so an assertion
/// minted before the rotation still verifies for its short lifetime.
pub struct RotatingAssertionKey {
    inner: Arc<SecretSnapshot<SigningKey>>,
}

impl fmt::Debug for RotatingAssertionKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RotatingAssertionKey")
            .field("version", &self.inner.window().version)
            .finish()
    }
}

impl RotatingAssertionKey {
    /// Start from the signing key described by `config`.
    pub fn initial(config: &PrivateKeyJwtConfig) -> Result<Self> {
        let key = SigningKey::from_pem(config.private_key_pem.as_str())?;
        Ok(Self {
            inner: Arc::new(SecretSnapshot::new(key)),
        })
    }

    /// Rotate to a new PEM private key.
    ///
    /// A parse failure leaves the active key in place and records a retention;
    /// the previous generation remains available in the window.
    pub fn rotate_pem(&self, private_pem: &str) -> Result<()> {
        self.inner.try_reload(|| SigningKey::from_pem(private_pem))
    }

    /// The active signing key.
    pub(crate) fn current(&self) -> Arc<SigningKey> {
        self.inner.current()
    }

    /// Low-cardinality rotation counters.
    pub fn metrics(&self) -> RotationMetrics {
        self.inner.metrics_snapshot()
    }
}

/// Standard JWT base64url: URL-safe alphabet, no padding.
fn b64url(bytes: impl AsRef<[u8]>) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}
