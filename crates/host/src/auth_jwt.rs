//! JWT authentication module for the rust-webx framework.
//!
//! Provides `JwtAuth` —an `IAuthenticationHandler` implementation that reads
//! a Bearer token from the `Authorization` header and validates it using
//! the `jsonwebtoken` crate.
//!
//! # Issuance and revocation (WEBX-2)
//!
//! Minting and invalidation are ports, so application code does not need its
//! own signing or session code:
//!
//! * [`JwtTokenIssuer`] implements `ITokenIssuer` and is registered
//!   automatically by `HostBuilder::use_authentication()` from `Jwt.Secret`.
//!   A login handler injects `Arc<dyn ITokenIssuer>` and calls
//!   [`ITokenIssuer::issue`].
//! * `.use_session_store(store)` registers an `ISessionStore`; the auth
//!   middleware then rejects a token whose `jti` was revoked. Revocation is
//!   opt-in: without a store the middleware only verifies signatures.
//!
//! # Asymmetric signing and JWKS publication (F1)
//!
//! `Jwt.Signing` turns the same issuer into an RSA/EC signer: [`JwtKeySet`]
//! loads the private key once at startup (fail-closed on a bad algorithm, key
//! id, key file, Unix permissions, or a `PublicKeyFile` that does not match),
//! [`JwtSigningKey`] signs with `alg` + `kid`, and [`JwtKeySet::jwks`] is the
//! document to serve at `/.well-known/jwks.json`. Retired public keys from
//! `Jwt.RetiredSigningKeys` keep verifying until their tokens expire, which is
//! all a rolling `kid` rotation needs. Without `Jwt.Signing` the HS256 path is
//! unchanged.
//!
//! # Secret sources (XR-2)
//!
//! The signing secret comes from the first non-empty of `APP__Jwt__Secret` /
//! `JWT_SECRET`, `Jwt.Secret`, and `Jwt.SecretFile`. The last one is read by
//! [`apply_jwt_secret_file`] during host start-up — a missing, unreadable,
//! short or (on Unix) group/other-accessible file aborts start-up with a
//! readable error instead of signing tokens with a broken key.
//!
//! # Custom issuers and the resolved secret
//!
//! `Jwt.SecretFile` is resolved **before** application service registrations
//! run, so a custom [`ITokenIssuer`] can use the same key the host's `JwtAuth`
//! verifies with in either of two ways:
//!
//! * `HostBuilder::register_with_options(|svc, options| ...)` — `options` is the
//!   final [`AppOptions`]; build the issuer from `options.jwt.secret`.
//! * `HostBuilder::register(|svc| ...)` plus the [`JwtSecret`] singleton — the
//!   host registers the resolved secret in DI before user registrations, so a
//!   lazily-invoked factory can call `resolve::<JwtSecret>()`.
//!
//! Both keep the `SecretFile`-only deployment working: the file is read before
//! the issuer is built, so an issuer never sees an empty key.
//!
//! ```ignore
//! // login: issue and remember the jti (or give it to the client)
//! let issued = token_issuer.issue(TokenClaims::new(&user.id)).await?;
//! // logout: revoke it; the next request with that token is 401
//! session_store.revoke(&issued.jti).await?;
//! ```
//!
//! # Example
//!
//! ```ignore
//! use webx_host::auth_jwt::{JwtAuth, jwt_middleware};
//! use jsonwebtoken::{DecodingKey, Validation};
//!
//! let auth = JwtAuth::new(
//!     DecodingKey::from_secret(b"my-secret"),
//!     Validation::default(),
//! );
//! let middleware = jwt_middleware(Arc::new(auth));
//! ```

use jsonwebtoken::{
    decode, decode_header, encode, Algorithm, DecodingKey, EncodingKey, Header, TokenData,
    Validation,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use webx_core::auth::{IAuthenticationHandler, IClaims};
use webx_core::config::{
    AppOptions, InvalidTokenBehavior, JwtAlgorithm, JwtJwksSection, JwtJwksSourceSection,
    JwtRetiredSigningKeySection, JwtSection, JwtSigningSection, DEFAULT_JWT_SCOPE_CLAIM,
    DEFAULT_JWT_SCOPE_SEPARATOR, MAX_JWT_CLOCK_SKEW_SECONDS, MAX_JWT_TOKEN_BYTES,
    MAX_JWT_TRUST_VALUES,
};
use webx_core::error::{Error, Result};
use webx_core::http::IHttpContext;
use webx_core::middleware::IMiddleware;
use webx_core::secret_rotation::{ISecretSnapshot, RotationMetrics, SecretSnapshot};
use webx_core::secrets::SecretValue;
use webx_core::security::{ISessionStore, ITokenIssuer, IssuedToken, TokenClaims};

use crate::auth_jwks::{IJwtKeyResolver, Jwk, JwkSet, StaticKeyResolver};

/// Default ceiling for an accepted compact JWT, in bytes.
///
/// Tokens are rejected before signature verification when they exceed this
/// size, so a hostile header cannot force a large allocation.
pub const DEFAULT_MAX_TOKEN_BYTES: usize = 8 * 1024;

/// Default clock-skew allowance for `exp`/`nbf`/`iat`, in seconds.
pub const DEFAULT_CLOCK_SKEW_SECONDS: u64 = 30;

// ---------------------------------------------------------------------------
// JwtClaims —IClaims implementation backed by JWT payload
// ---------------------------------------------------------------------------

/// Claims extracted from a JWT token.
///
/// By default, looks for `sub`, `roles`, and `permissions` claims.
/// All other claims are accessible via `claims()` as stringified values.
pub struct JwtClaims {
    sub: String,
    roles: Vec<String>,
    permissions: Vec<String>,
    /// OAuth 2.0 scopes extracted from the configured scope claim.
    scopes: Vec<String>,
    /// Audiences (`aud` claim) carried by the token; normalized to a list.
    audiences: Vec<String>,
    /// Pre-flattened raw claims map for the `claims()` method.
    raw: HashMap<String, String>,
}

/// `aud` claim accepts both a single string and a JSON array (RFC 7519 §4.1.3).
#[derive(Debug, Default, Serialize)]
struct AudienceClaim(Vec<String>);

impl AudienceClaim {
    fn from_value(value: Option<&serde_json::Value>) -> Vec<String> {
        let mut audiences = Vec::new();
        if let Some(value) = value {
            match value {
                serde_json::Value::String(text) => {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        audiences.push(trimmed.to_string());
                    }
                }
                serde_json::Value::Array(items) => {
                    for item in items {
                        if let Some(text) = item.as_str() {
                            let trimmed = text.trim();
                            if !trimmed.is_empty() && !audiences.iter().any(|seen| seen == trimmed)
                            {
                                audiences.push(trimmed.to_string());
                            }
                        }
                    }
                }
                // Any other JSON type carries no audience values.
                _ => {}
            }
        }
        audiences
    }
}

impl<'de> Deserialize<'de> for AudienceClaim {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        Ok(Self(AudienceClaim::from_value(Some(&value))))
    }
}

/// Intermediate deserialization target. After deserialization we convert
/// into `JwtClaims` which stores pre-computed data for `IClaims`.
#[derive(Debug, Deserialize, Serialize)]
struct RawClaims {
    #[serde(default)]
    sub: String,
    #[serde(default)]
    roles: Vec<String>,
    #[serde(default)]
    permissions: Vec<String>,
    #[serde(default, rename = "aud")]
    audience: AudienceClaim,
    #[serde(flatten)]
    extra: HashMap<String, serde_json::Value>,
}

impl JwtClaims {
    /// Create empty claims with just a subject.
    pub fn new(subject: impl Into<String>) -> Self {
        let sub = subject.into();
        let mut raw = HashMap::new();
        raw.insert("sub".to_string(), sub.clone());
        Self {
            sub,
            roles: Vec::new(),
            permissions: Vec::new(),
            scopes: Vec::new(),
            audiences: Vec::new(),
            raw,
        }
    }

    /// The OAuth 2.0 scopes extracted from the configured scope claim.
    ///
    /// Empty until [`Self::with_scopes`] ran; [`JwtAuth`] applies it to every
    /// token it accepts, so authenticated claims always carry them.
    pub fn scopes(&self) -> &[String] {
        &self.scopes
    }

    /// The audiences (`aud` claim) carried by the token, normalized to a list.
    pub fn audiences(&self) -> &[String] {
        &self.audiences
    }

    /// Test-only constructor carrying explicit scopes and audiences.
    #[cfg(test)]
    pub(crate) fn for_test(
        subject: impl Into<String>,
        scopes: &[&str],
        audiences: &[&str],
    ) -> Self {
        let mut claims = Self::new(subject);
        claims.scopes = scopes.iter().map(|s| s.to_string()).collect();
        claims.audiences = audiences.iter().map(|s| s.to_string()).collect();
        claims
    }

    /// Read scopes out of a decoded scope claim value.
    ///
    /// Both wire forms are accepted:
    ///
    /// * RFC 6749 string — `"orders.read orders.write"`, split on `separator`;
    /// * JSON array — `["orders.read", "orders.write"]`, as some providers send.
    ///
    /// Every value is trimmed, blank entries are dropped (an empty scope name
    /// must never become a permission), and duplicates are removed in order.
    pub fn scopes_from_claim(value: &serde_json::Value, separator: &str) -> Vec<String> {
        let mut scopes = Vec::new();
        let mut push = |candidate: &str| {
            let candidate = candidate.trim();
            if !candidate.is_empty() && !scopes.iter().any(|seen| seen == candidate) {
                scopes.push(candidate.to_string());
            }
        };
        match value {
            serde_json::Value::String(text) => {
                for scope in text.split(separator) {
                    push(scope);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    if let Some(scope) = item.as_str() {
                        push(scope);
                    }
                }
            }
            // Any other JSON type carries no scope names; the caller decides
            // whether that is fatal (`Jwt.RequireScope`) or just empty.
            _ => {}
        }
        scopes
    }

    /// Merge `scopes` into [`IClaims::permissions`].
    ///
    /// Scopes are appended after the token's own `permissions` claim, each one
    /// once, so `permissions` stays the authority and order is preserved:
    /// `permissions: ["orders.read"]` + scopes `["orders.read", "orders.write"]`
    /// yields `["orders.read", "orders.write"]`. Scopes never enter `roles` —
    /// an OAuth scope is not a role.
    pub fn with_scopes(mut self, scopes: impl IntoIterator<Item = String>) -> Self {
        for scope in scopes {
            if !self.scopes.contains(&scope) {
                self.scopes.push(scope.clone());
            }
            if !self.permissions.contains(&scope) {
                self.permissions.push(scope);
            }
        }
        self
    }
}

impl From<RawClaims> for JwtClaims {
    fn from(rc: RawClaims) -> Self {
        let mut raw = HashMap::new();
        raw.insert("sub".to_string(), rc.sub.clone());
        for (k, v) in &rc.extra {
            match v {
                serde_json::Value::String(s) => {
                    raw.insert(k.clone(), s.clone());
                }
                other => {
                    raw.insert(k.clone(), other.to_string());
                }
            }
        }
        // `aud` is a named field, so it must be copied into the raw map by hand
        // to preserve the introspection claim view (single value stays a string).
        match rc.audience.0.as_slice() {
            [single] => {
                raw.insert("aud".to_string(), single.clone());
            }
            many if !many.is_empty() => {
                if let Ok(array) = serde_json::to_string(many) {
                    raw.insert("aud".to_string(), array);
                }
            }
            _ => {}
        }
        Self {
            sub: rc.sub,
            roles: rc.roles,
            permissions: rc.permissions,
            scopes: Vec::new(),
            audiences: rc.audience.0,
            raw,
        }
    }
}

impl IClaims for JwtClaims {
    fn subject(&self) -> &str {
        &self.sub
    }

    fn roles(&self) -> &[String] {
        &self.roles
    }

    fn permissions(&self) -> &[String] {
        &self.permissions
    }

    fn scopes(&self) -> &[String] {
        &self.scopes
    }

    fn audiences(&self) -> &[String] {
        &self.audiences
    }

    fn claims(&self) -> &HashMap<String, String> {
        &self.raw
    }

    fn clone_box(&self) -> Box<dyn IClaims> {
        Box::new(Self {
            sub: self.sub.clone(),
            roles: self.roles.clone(),
            permissions: self.permissions.clone(),
            scopes: self.scopes.clone(),
            audiences: self.audiences.clone(),
            raw: self.raw.clone(),
        })
    }
}

// ---------------------------------------------------------------------------
// JwtAuth —IAuthenticationHandler implementation
// ---------------------------------------------------------------------------

/// Validated JWT verification settings.
///
/// Built from [`JwtSection`] by [`JwtValidation::from_section`] or from code
/// with [`JwtValidation::builder`]. Construction is **fail-closed**: an empty
/// algorithm list, an algorithm the host cannot verify, an empty issuer or
/// audience, a duplicated/oversized trust list, an ambiguous `Jwt.Jwks` +
/// `Jwt.JwksSources` pair, a source bound to an issuer that is not trusted, a
/// blank scope claim/separator, an oversized clock skew, or a zero/oversized
/// token budget is a typed error rather than a silent default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JwtValidation {
    algorithms: Vec<JwtAlgorithm>,
    issuers: Vec<String>,
    audiences: Vec<String>,
    leeway: Duration,
    max_token_bytes: usize,
    invalid_token_behavior: InvalidTokenBehavior,
    jwks: Option<JwtJwksSection>,
    jwks_sources: Vec<JwtJwksSourceSection>,
    require_scope: bool,
    scope_as_permissions: bool,
    scope_claim: String,
    scope_separator: String,
}

impl JwtValidation {
    /// Start building a validation configuration.
    pub fn builder() -> JwtValidationBuilder {
        JwtValidationBuilder::default()
    }

    /// Build from the merged `Jwt` configuration section.
    ///
    /// A configured `Jwt.Signing` key set verifies the asymmetric algorithms
    /// locally, and `Jwt.JwksSources` verifies them through one remote set per
    /// issuer, so `Jwt.Jwks` is not required in either case; without them the
    /// fail-closed rule is unchanged (asymmetric algorithms need a key source).
    pub fn from_section(section: &JwtSection) -> Result<Self> {
        // A retired key only verifies tokens this host signed: without an active
        // signing key it has no consumer, so a configured list is a startup
        // error instead of a silently ignored knob.
        if section.signing.is_none() && !section.retired_signing_keys.is_empty() {
            return Err(Error::di(
                "Jwt.RetiredSigningKeys requires Jwt.Signing: retired keys only verify tokens \
                 this host signed"
                    .to_string(),
            ));
        }
        // `Issuer` and `Issuers` (likewise `Audience` and `Audiences`) are two
        // spellings of one trust list. Accepting both would make "which one
        // wins" a deployment bug, so the pair is a startup error.
        if section.issuer.is_some() && !section.issuers.is_empty() {
            return Err(Error::di(
                "Jwt.Issuer and Jwt.Issuers are mutually exclusive; configure one of them"
                    .to_string(),
            ));
        }
        if section.audience.is_some() && !section.audiences.is_empty() {
            return Err(Error::di(
                "Jwt.Audience and Jwt.Audiences are mutually exclusive; configure one of them"
                    .to_string(),
            ));
        }
        let mut builder = JwtValidationBuilder::default()
            .algorithms(section.algorithms.iter().copied())
            .leeway(Duration::from_secs(section.clock_skew_seconds))
            .max_token_bytes(section.max_token_bytes)
            .invalid_token_behavior(section.invalid_token_behavior)
            .jwks(section.jwks.clone())
            .jwks_sources(section.jwks_sources.iter().cloned())
            .require_scope(section.require_scope)
            .scope_as_permissions(section.scope_as_permissions)
            .scope_claim(section.scope_claim.clone())
            .scope_separator(section.scope_separator.clone());
        if let Some(issuer) = &section.issuer {
            builder = builder.require_issuer(issuer.clone());
        } else if !section.issuers.is_empty() {
            builder = builder.require_issuers(section.issuers.iter().cloned());
        }
        if let Some(audience) = &section.audience {
            builder = builder.require_audience(audience.clone());
        } else if !section.audiences.is_empty() {
            builder = builder.require_audiences(section.audiences.iter().cloned());
        }
        builder.build_inner(section.signing.is_some(), !section.jwks_sources.is_empty())
    }

    /// Accepted algorithms.
    pub fn algorithms(&self) -> &[JwtAlgorithm] {
        &self.algorithms
    }

    /// Required `iss`, when exactly one issuer is configured.
    ///
    /// Returns `None` for zero issuers (no `iss` check) **and** for several
    /// issuers: a single-value getter must not pretend the list has one entry.
    /// Use [`Self::issuers`] for the authoritative list.
    pub fn issuer(&self) -> Option<&str> {
        match self.issuers.as_slice() {
            [issuer] => Some(issuer.as_str()),
            _ => None,
        }
    }

    /// Required `aud`, when exactly one audience is configured.
    ///
    /// Same semantics as [`Self::issuer`]; use [`Self::audiences`] for the list.
    pub fn audience(&self) -> Option<&str> {
        match self.audiences.as_slice() {
            [audience] => Some(audience.as_str()),
            _ => None,
        }
    }

    /// Accepted `iss` values (empty = no issuer check).
    pub fn issuers(&self) -> &[String] {
        &self.issuers
    }

    /// Accepted `aud` values (empty = no audience check).
    pub fn audiences(&self) -> &[String] {
        &self.audiences
    }

    /// Clock-skew allowance.
    pub fn leeway(&self) -> Duration {
        self.leeway
    }

    /// Maximum accepted token size, in bytes.
    pub fn max_token_bytes(&self) -> usize {
        self.max_token_bytes
    }

    /// Invalid-token semantics.
    pub fn invalid_token_behavior(&self) -> InvalidTokenBehavior {
        self.invalid_token_behavior
    }

    /// Remote JWKS configuration, when asymmetric algorithms are enabled.
    pub fn jwks(&self) -> Option<&JwtJwksSection> {
        self.jwks.as_ref()
    }

    /// Per-issuer JWKS sources (`Jwt.JwksSources`), empty when unused.
    pub fn jwks_sources(&self) -> &[JwtJwksSourceSection] {
        &self.jwks_sources
    }

    /// Whether an accepted token must carry at least one scope.
    pub fn require_scope(&self) -> bool {
        self.require_scope
    }

    /// Whether scopes are merged into the principal's permissions.
    pub fn scope_as_permissions(&self) -> bool {
        self.scope_as_permissions
    }

    /// Claim that carries OAuth 2.0 scopes.
    pub fn scope_claim(&self) -> &str {
        &self.scope_claim
    }

    /// Separator inside a string scope claim.
    pub fn scope_separator(&self) -> &str {
        &self.scope_separator
    }

    fn jsonwebtoken_validation(&self) -> Validation {
        // Base validation; the resolver path narrows `algorithms` to the token
        // header's algorithm after the key is resolved.
        let algorithms: Vec<Algorithm> = self
            .algorithms
            .iter()
            .map(|algorithm| jsonwebtoken_algorithm(*algorithm))
            .collect();
        let mut validation =
            Validation::new(algorithms.first().copied().unwrap_or(Algorithm::HS256));
        validation.algorithms = algorithms;
        validation.leeway = self.leeway.as_secs();
        // `nbf` is only checked when the claim is present.
        validation.validate_nbf = true;

        let mut required: HashSet<String> = HashSet::new();
        required.insert("exp".to_string());
        if !self.issuers.is_empty() {
            // `iss` must equal one of the accepted issuers (any-of).
            validation.set_issuer(&self.issuers);
            required.insert("iss".to_string());
        }
        if !self.audiences.is_empty() {
            // `aud` must contain one of the accepted audiences (any-of).
            validation.set_audience(&self.audiences);
            required.insert("aud".to_string());
        }
        validation.required_spec_claims = required;
        validation
    }
}

/// Builder for [`JwtValidation`].
#[derive(Debug, Clone)]
pub struct JwtValidationBuilder {
    algorithms: Vec<JwtAlgorithm>,
    issuers: Vec<String>,
    audiences: Vec<String>,
    leeway: Duration,
    max_token_bytes: usize,
    invalid_token_behavior: InvalidTokenBehavior,
    jwks: Option<JwtJwksSection>,
    jwks_sources: Vec<JwtJwksSourceSection>,
    require_scope: bool,
    scope_as_permissions: bool,
    scope_claim: String,
    scope_separator: String,
}

impl Default for JwtValidationBuilder {
    fn default() -> Self {
        Self {
            algorithms: vec![JwtAlgorithm::Hs256],
            issuers: Vec::new(),
            audiences: Vec::new(),
            leeway: Duration::from_secs(DEFAULT_CLOCK_SKEW_SECONDS),
            max_token_bytes: DEFAULT_MAX_TOKEN_BYTES,
            invalid_token_behavior: InvalidTokenBehavior::Anonymous,
            jwks: None,
            jwks_sources: Vec::new(),
            require_scope: false,
            scope_as_permissions: false,
            scope_claim: DEFAULT_JWT_SCOPE_CLAIM.to_string(),
            scope_separator: DEFAULT_JWT_SCOPE_SEPARATOR.to_string(),
        }
    }
}

impl JwtValidationBuilder {
    /// Replace the accepted algorithm list. Empty is rejected by [`Self::build`].
    pub fn algorithms(mut self, algorithms: impl IntoIterator<Item = JwtAlgorithm>) -> Self {
        self.algorithms = algorithms.into_iter().collect();
        self
    }

    /// Require the `iss` claim to equal `issuer` (single-value spelling).
    ///
    /// Equivalent to [`Self::require_issuers`] with one element: the trust list
    /// becomes exactly `[issuer]`.
    pub fn require_issuer(self, issuer: impl Into<String>) -> Self {
        self.require_issuers([issuer])
    }

    /// Replace the accepted `iss` list: a token's `iss` must equal one entry.
    ///
    /// An empty list means "no issuer check" (the pre-F2 behaviour). Blank,
    /// duplicated or oversized entries are rejected by [`Self::build`].
    pub fn require_issuers<I, S>(mut self, issuers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.issuers = issuers.into_iter().map(Into::into).collect();
        self
    }

    /// Require the `aud` claim to contain `audience` (single-value spelling).
    pub fn require_audience(self, audience: impl Into<String>) -> Self {
        self.require_audiences([audience])
    }

    /// Replace the accepted `aud` list: a token's `aud` must contain one entry.
    pub fn require_audiences<I, S>(mut self, audiences: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.audiences = audiences.into_iter().map(Into::into).collect();
        self
    }

    /// Clock-skew allowance (`exp`/`nbf`/`iat`).
    pub fn leeway(mut self, leeway: Duration) -> Self {
        self.leeway = leeway;
        self
    }

    /// Maximum accepted token size, in bytes.
    pub fn max_token_bytes(mut self, max_token_bytes: usize) -> Self {
        self.max_token_bytes = max_token_bytes;
        self
    }

    /// Invalid-token semantics (anonymous vs immediate `401`).
    pub fn invalid_token_behavior(mut self, behavior: InvalidTokenBehavior) -> Self {
        self.invalid_token_behavior = behavior;
        self
    }

    /// Remote JWKS source for asymmetric algorithms.
    ///
    /// Mutually exclusive with [`Self::jwks_sources`].
    pub fn jwks(mut self, jwks: Option<JwtJwksSection>) -> Self {
        self.jwks = jwks;
        self
    }

    /// One remote JWKS per trusted issuer (`Jwt.JwksSources`).
    ///
    /// Mutually exclusive with [`Self::jwks`]. Every entry's `Issuer` must be
    /// listed in [`Self::require_issuers`] — a source the verifier would never
    /// accept tokens from is a configuration error, not dead configuration.
    pub fn jwks_sources(mut self, sources: impl IntoIterator<Item = JwtJwksSourceSection>) -> Self {
        self.jwks_sources = sources.into_iter().collect();
        self
    }

    /// Require at least one scope on every accepted token.
    pub fn require_scope(mut self, require_scope: bool) -> Self {
        self.require_scope = require_scope;
        self
    }

    /// Merge extracted scopes into the principal's permissions.
    ///
    /// Off by default: a foreign `scope` claim must not silently widen the
    /// permissions the application authorizes against.
    pub fn scope_as_permissions(mut self, scope_as_permissions: bool) -> Self {
        self.scope_as_permissions = scope_as_permissions;
        self
    }

    /// Claim that carries OAuth 2.0 scopes (default `scope`).
    pub fn scope_claim(mut self, claim: impl Into<String>) -> Self {
        self.scope_claim = claim.into();
        self
    }

    /// Separator inside a string scope claim (default `" "`).
    pub fn scope_separator(mut self, separator: impl Into<String>) -> Self {
        self.scope_separator = separator.into();
        self
    }

    /// Validate cross-field constraints and produce the configuration.
    pub fn build(self) -> Result<JwtValidation> {
        let has_jwks_sources = !self.jwks_sources.is_empty();
        self.build_inner(false, has_jwks_sources)
    }

    /// [`Self::build`] with the two "no `Jwt.Jwks` needed" exceptions:
    ///
    /// * `local_signing_keys` — F1: a local `Jwt.Signing` key set verifies its
    ///   own asymmetric tokens;
    /// * `has_jwks_sources` — F2: `Jwt.JwksSources` supplies one remote set per
    ///   issuer instead of the single `Jwt.Jwks`.
    fn build_inner(
        self,
        local_signing_keys: bool,
        has_jwks_sources: bool,
    ) -> Result<JwtValidation> {
        if self.algorithms.is_empty() {
            return Err(Error::di(
                "Jwt.Algorithms must not be empty; set at least [\"HS256\"]".to_string(),
            ));
        }

        let issuers = normalize_claim_list("Jwt.Issuers", self.issuers)?;
        let audiences = normalize_claim_list("Jwt.Audiences", self.audiences)?;

        // Two sources of truth for the same keys is a startup error: `Jwks` is
        // "one remote set", `JwksSources` is "one per issuer".
        if self.jwks.is_some() && !self.jwks_sources.is_empty() {
            return Err(Error::di(
                "Jwt.Jwks and Jwt.JwksSources are mutually exclusive; configure one of them"
                    .to_string(),
            ));
        }
        let has_jwks_sources = has_jwks_sources || !self.jwks_sources.is_empty();

        // An HMAC secret is one shared key: it cannot express "issuer A may use
        // this key, issuer B may not". Multi-issuer deployments need asymmetric
        // keys so each source can be bound to its own key set.
        if self.algorithms.contains(&JwtAlgorithm::Hs256) && issuers.len() > 1 {
            return Err(Error::di(
                "Jwt.Algorithms must not contain HS256 with multiple Jwt.Issuers: a shared \
                 HMAC secret cannot express per-issuer trust; drop HS256 or trust one issuer"
                    .to_string(),
            ));
        }
        // A single shared JWKS cannot bind its keys to more than one issuer
        // either: `kid` is the only pre-verification routing data, so every
        // issuer trusting the same document could claim every identity in it.
        if self.jwks.is_some() && issuers.len() > 1 {
            return Err(Error::di(
                "Jwt.Jwks is one shared key set and cannot bind keys to multiple Jwt.Issuers; \
                 configure one Jwt.JwksSources entry per issuer"
                    .to_string(),
            ));
        }

        let has_asymmetric = self
            .algorithms
            .iter()
            .any(|algorithm| *algorithm != JwtAlgorithm::Hs256);
        if has_asymmetric && self.jwks.is_none() && !has_jwks_sources && !local_signing_keys {
            return Err(Error::di(
                "Jwt.Algorithms contains an asymmetric algorithm but neither Jwt.Jwks nor \
                 Jwt.JwksSources is configured"
                    .to_string(),
            ));
        }
        if let Some(jwks) = &self.jwks {
            validate_jwks_endpoint("Jwt.Jwks", jwks)?;
        }

        // A source is bound to one `iss`; a source nobody trusts can never
        // verify a token, and a free-floating key source would let an operator
        // think a key is trusted when it is not.
        if !self.jwks_sources.is_empty() && issuers.is_empty() {
            return Err(Error::di(
                "Jwt.JwksSources requires Jwt.Issuers: every source is bound to one accepted issuer"
                    .to_string(),
            ));
        }
        let mut seen_sources: HashSet<String> = HashSet::new();
        let mut jwks_sources = Vec::with_capacity(self.jwks_sources.len());
        for mut source in self.jwks_sources {
            let issuer =
                normalize_required_claim_value("Jwt.JwksSources[].Issuer", source.issuer.clone())?;
            if !seen_sources.insert(issuer.clone()) {
                return Err(Error::di(format!(
                    "Jwt.JwksSources[].Issuer '{issuer}' is not unique"
                )));
            }
            if !issuers.iter().any(|listed| listed == &issuer) {
                return Err(Error::di(format!(
                    "Jwt.JwksSources[].Issuer '{issuer}' is not listed in Jwt.Issuers; \
                     add it there or remove the source"
                )));
            }
            let endpoint = source.jwks_section();
            validate_jwks_endpoint(&format!("Jwt.JwksSources['{issuer}']"), &endpoint)?;
            source.issuer = issuer;
            jwks_sources.push(source);
        }

        // The scope claim name is trimmed like every other claim name; the
        // separator is kept verbatim (a single space is the default) but must not
        // be empty — `split("")` would turn a scope name into characters.
        let scope_claim = self.scope_claim.trim();
        if scope_claim.is_empty() {
            return Err(Error::di(
                "Jwt.ScopeClaim must not be blank; name the claim that carries OAuth 2.0 scopes"
                    .to_string(),
            ));
        }
        if scope_claim.len() > 1024 {
            return Err(Error::di(
                "Jwt.ScopeClaim must be at most 1024 bytes".to_string(),
            ));
        }
        let scope_claim = scope_claim.to_string();
        if self.scope_separator.is_empty() {
            return Err(Error::di(
                "Jwt.ScopeSeparator must not be empty; use \" \" (the default) for space-separated \
                 scopes"
                    .to_string(),
            ));
        }
        if self.scope_separator.len() > 1024 {
            return Err(Error::di(
                "Jwt.ScopeSeparator must be at most 1024 bytes".to_string(),
            ));
        }
        let scope_separator = self.scope_separator;

        if self.leeway > Duration::from_secs(MAX_JWT_CLOCK_SKEW_SECONDS) {
            return Err(Error::di(format!(
                "Jwt.ClockSkewSeconds must be <= {MAX_JWT_CLOCK_SKEW_SECONDS} (got {})",
                self.leeway.as_secs()
            )));
        }
        if self.max_token_bytes == 0 || self.max_token_bytes > MAX_JWT_TOKEN_BYTES {
            return Err(Error::di(format!(
                "Jwt.MaxTokenBytes must be between 1 and {MAX_JWT_TOKEN_BYTES} (got {})",
                self.max_token_bytes
            )));
        }

        Ok(JwtValidation {
            algorithms: self.algorithms,
            issuers,
            audiences,
            leeway: self.leeway,
            max_token_bytes: self.max_token_bytes,
            invalid_token_behavior: self.invalid_token_behavior,
            jwks: self.jwks,
            jwks_sources,
            require_scope: self.require_scope,
            scope_as_permissions: self.scope_as_permissions,
            scope_claim,
            scope_separator,
        })
    }
}

fn jsonwebtoken_algorithm(algorithm: JwtAlgorithm) -> Algorithm {
    match algorithm {
        JwtAlgorithm::Hs256 => Algorithm::HS256,
        JwtAlgorithm::Rs256 => Algorithm::RS256,
        JwtAlgorithm::Es256 => Algorithm::ES256,
        JwtAlgorithm::Ps256 => Algorithm::PS256,
    }
}

/// Trim a mandatory claim value, rejecting blank or oversized input.
fn normalize_required_claim_value(label: &str, value: String) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(Error::di(format!(
            "{label} must not be empty when configured; remove the key or set a value"
        )));
    }
    if trimmed.len() > 1024 {
        return Err(Error::di(format!("{label} must be at most 1024 bytes")));
    }
    Ok(trimmed.to_string())
}

/// Normalize a trust list (`Jwt.Issuers` / `Jwt.Audiences`).
///
/// Every entry is trimmed and must be non-blank and at most 1024 bytes; the list
/// is capped at [`MAX_JWT_TRUST_VALUES`] entries and may not repeat one. A blank
/// entry would silently accept `iss: ""`, and a duplicate widens nothing while
/// hiding an operator mistake — both abort startup.
fn normalize_claim_list(label: &str, values: Vec<String>) -> Result<Vec<String>> {
    if values.len() > MAX_JWT_TRUST_VALUES {
        return Err(Error::di(format!(
            "{label} must have at most {MAX_JWT_TRUST_VALUES} entries (got {})",
            values.len()
        )));
    }
    let mut normalized: Vec<String> = Vec::with_capacity(values.len());
    for value in values {
        let value = normalize_required_claim_value(label, value)?;
        if normalized.contains(&value) {
            return Err(Error::di(format!(
                "{label} contains the duplicated entry '{value}'"
            )));
        }
        normalized.push(value);
    }
    Ok(normalized)
}

/// `value` trimmed, or `fallback` when it is blank.
fn default_if_blank(value: String, fallback: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Enforce the shared JWKS endpoint rules (`Jwt.Jwks` and every
/// `Jwt.JwksSources` entry): HTTPS only, bounded cache/timeout/key count.
fn validate_jwks_endpoint(label: &str, jwks: &JwtJwksSection) -> Result<()> {
    if !jwks.url.starts_with("https://") {
        return Err(Error::di(format!(
            "{label}.Url must be https:// (got '{}')",
            jwks.url
        )));
    }
    if jwks.cache_seconds == 0 || jwks.cache_seconds > 86_400 {
        return Err(Error::di(format!(
            "{label}.CacheSeconds must be between 1 and 86400"
        )));
    }
    if !(100..=10_000).contains(&jwks.timeout_ms) {
        return Err(Error::di(format!(
            "{label}.TimeoutMs must be between 100 and 10000"
        )));
    }
    if !(1..=256).contains(&jwks.max_keys) {
        return Err(Error::di(format!(
            "{label}.MaxKeys must be between 1 and 256"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Asymmetric signing keys (F1): JwtSigningKey / JwtKeySet
// ---------------------------------------------------------------------------

/// Maximum accepted length, in bytes, of a signing key id (`Jwt.Signing.KeyId`).
pub const MAX_JWT_SIGNING_KEY_ID_LEN: usize = 128;

/// Minimum RSA modulus size accepted for asymmetric signing, in bits.
pub const MIN_RSA_SIGNING_KEY_BITS: usize = 2048;

/// The locally configured asymmetric signing key.
///
/// Built from a PEM private key: the PEM is parsed by the key-type crate (not
/// by the JWT library), which both accepts PKCS#8 / PKCS#1 / SEC1 and yields
/// the public parameters the JWKS needs. `Debug` never prints key material.
pub struct JwtSigningKey {
    kid: String,
    algorithm: JwtAlgorithm,
    encoding_key: EncodingKey,
    public_jwk: Jwk,
}

impl std::fmt::Debug for JwtSigningKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JwtSigningKey")
            .field("kid", &self.kid)
            .field("algorithm", &self.algorithm)
            .field("private_key", &"<redacted>")
            .finish()
    }
}

impl JwtSigningKey {
    /// Parse a PEM private key for `algorithm` (`RS256`/`ES256`/`PS256`).
    ///
    /// `kid` becomes the JWT header `kid` and the JWKS entry's `kid`; it must
    /// be non-blank, at most [`MAX_JWT_SIGNING_KEY_ID_LEN`] bytes, and free of
    /// whitespace/control characters.
    pub fn from_pem(
        algorithm: JwtAlgorithm,
        kid: impl Into<String>,
        private_pem: &[u8],
    ) -> Result<Self> {
        let algorithm = require_asymmetric_algorithm("Jwt.Signing.Algorithm", algorithm)?;
        let kid = normalize_signing_key_id("Jwt.Signing.KeyId", &kid.into())?;
        let pem = std::str::from_utf8(private_pem).map_err(|_| {
            Error::di("Jwt.Signing.PrivateKeyFile is not valid UTF-8 PEM".to_string())
        })?;
        if pem.trim().is_empty() {
            return Err(Error::di(
                "Jwt.Signing.PrivateKeyFile is empty; it must hold a PEM private key".to_string(),
            ));
        }

        let (encoding_key, public_jwk) = match algorithm {
            JwtAlgorithm::Rs256 | JwtAlgorithm::Ps256 => {
                use rsa::pkcs8::EncodePrivateKey as _;

                let private_key = rsa_private_key_from_pem(pem)?;
                ensure_rsa_key_strength(&private_key)?;
                let public_jwk = crate::auth_jwks::rsa_public_jwk(
                    algorithm,
                    &kid,
                    &private_key.to_public_key(),
                )?;
                // Normalize to PKCS#8 so jsonwebtoken always sees the format it
                // documents, whatever the operator provisioned.
                let pkcs8 = private_key
                    .to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)
                    .map_err(|error| {
                        Error::di(format!(
                            "Jwt.Signing.PrivateKeyFile could not be re-encoded as PKCS#8: {error}"
                        ))
                    })?;
                let encoding_key =
                    EncodingKey::from_rsa_pem(pkcs8.as_bytes()).map_err(|error| {
                        Error::di(format!(
                            "Jwt.Signing.PrivateKeyFile is not a usable RSA key: {error}"
                        ))
                    })?;
                (encoding_key, public_jwk)
            }
            JwtAlgorithm::Es256 => {
                use p256::pkcs8::EncodePrivateKey as _;

                let secret_key = p256_secret_key_from_pem(pem)?;
                let public_jwk = crate::auth_jwks::p256_public_jwk(&kid, &secret_key.public_key())?;
                let pkcs8 = secret_key
                    .to_pkcs8_pem(p256::pkcs8::LineEnding::LF)
                    .map_err(|error| {
                        Error::di(format!(
                            "Jwt.Signing.PrivateKeyFile could not be re-encoded as PKCS#8: {error}"
                        ))
                    })?;
                let encoding_key = EncodingKey::from_ec_pem(pkcs8.as_bytes()).map_err(|error| {
                    Error::di(format!(
                        "Jwt.Signing.PrivateKeyFile is not a usable EC key: {error}"
                    ))
                })?;
                (encoding_key, public_jwk)
            }
            JwtAlgorithm::Hs256 => unreachable!("rejected by require_asymmetric_algorithm"),
        };

        Ok(Self {
            kid,
            algorithm,
            encoding_key,
            public_jwk,
        })
    }

    /// The `kid` this key signs with.
    pub fn key_id(&self) -> &str {
        &self.kid
    }

    /// The algorithm this key signs with.
    pub fn algorithm(&self) -> JwtAlgorithm {
        self.algorithm
    }

    /// The public JWK (never contains private parameters).
    pub fn public_jwk(&self) -> Jwk {
        self.public_jwk.clone()
    }

    /// Sign `payload` with the `alg` + `kid` header this key promises.
    fn sign_payload(&self, payload: &serde_json::Value) -> Result<String> {
        let mut header = Header::new(jsonwebtoken_algorithm(self.algorithm));
        header.kid = Some(self.kid.clone());
        encode(&header, payload, &self.encoding_key)
            .map_err(|error| Error::internal(format!("JWT signing failed: {error}")))
    }
}

/// Active signing key plus the retired public keys that must keep verifying.
///
/// Rotation is a rolling deployment: the new key is the active one, the old
/// public keys stay in `Jwt.RetiredSigningKeys` until their tokens expire.
pub struct JwtKeySet {
    active: JwtSigningKey,
    retired: Vec<Jwk>,
}

impl std::fmt::Debug for JwtKeySet {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JwtKeySet")
            .field("active", &self.active)
            .field("retired", &self.retired_key_ids())
            .finish()
    }
}

impl JwtKeySet {
    /// Load the key set from `Jwt.Signing` + `Jwt.RetiredSigningKeys`.
    ///
    /// Every rule is enforced here, at startup: algorithm support, key-id
    /// shape, key-file readability, Unix file permissions, RSA key strength,
    /// retired-key uniqueness, and the `PublicKeyFile` <-> private key
    /// cross-check. Any failure is a startup error, never a degraded key set.
    pub fn from_section(
        signing: &JwtSigningSection,
        retired: &[JwtRetiredSigningKeySection],
    ) -> Result<Self> {
        let algorithm = require_asymmetric_algorithm("Jwt.Signing.Algorithm", signing.algorithm)?;
        let private_path = signing.private_key_file.trim();
        if private_path.is_empty() {
            return Err(Error::di(
                "Jwt.Signing.PrivateKeyFile must be configured".to_string(),
            ));
        }
        let private_path = Path::new(private_path);
        verify_signing_key_file_permissions(private_path)?;
        let private_pem = read_signing_file(private_path, "Jwt.Signing.PrivateKeyFile")?;

        let active = JwtSigningKey::from_pem(algorithm, signing.key_id.clone(), &private_pem)?;

        // An optional public key file is an operator cross-check, not a source
        // of truth: it must match the private key or startup fails.
        if let Some(public_path) = signing
            .public_key_file
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
        {
            let public_pem =
                read_signing_file(Path::new(public_path), "Jwt.Signing.PublicKeyFile")?;
            let declared =
                Jwk::from_public_key_pem(active.algorithm(), active.key_id(), &public_pem)?;
            verify_public_key_matches(&active, &declared, public_path)?;
        }

        let mut seen: HashSet<String> = HashSet::new();
        seen.insert(active.key_id().to_string());
        let mut retired_keys = Vec::with_capacity(retired.len());
        for entry in retired {
            let retired_algorithm =
                require_asymmetric_algorithm("Jwt.RetiredSigningKeys.Algorithm", entry.algorithm)?;
            let kid = normalize_signing_key_id("Jwt.RetiredSigningKeys.KeyId", &entry.key_id)?;
            if !seen.insert(kid.clone()) {
                return Err(Error::di(format!(
                    "Jwt.RetiredSigningKeys.KeyId '{kid}' is not unique"
                )));
            }
            let public_path = entry.public_key_file.trim();
            if public_path.is_empty() {
                return Err(Error::di(format!(
                    "Jwt.RetiredSigningKeys.PublicKeyFile must be configured for key id '{kid}'"
                )));
            }
            let public_pem = read_signing_file(
                Path::new(public_path),
                "Jwt.RetiredSigningKeys.PublicKeyFile",
            )?;
            retired_keys.push(Jwk::from_public_key_pem(
                retired_algorithm,
                &kid,
                &public_pem,
            )?);
        }

        Ok(Self {
            active,
            retired: retired_keys,
        })
    }

    /// The key new tokens are signed with.
    pub fn active(&self) -> &JwtSigningKey {
        &self.active
    }

    /// The published key set: the active key plus every retired public key.
    pub fn jwks(&self) -> JwkSet {
        let mut set = JwkSet::single(self.active.public_jwk());
        set.keys.extend(self.retired.iter().cloned());
        set
    }

    /// Verifier for every key in the set (self-issued-token closed loop).
    pub fn verification_resolver(&self) -> Arc<dyn IJwtKeyResolver> {
        let mut resolver = StaticKeyResolver::new();
        for jwk in self.public_jwks() {
            // Keys are built from parsed material, so this cannot fail; if it
            // ever did, the key would be missing and the startup self-check
            // would fail closed instead of signing unverifiable tokens.
            if let Err(error) = resolver.push_jwk(jwk) {
                tracing::error!(%error, "JWT signing key skipped by the verification resolver");
            }
        }
        Arc::new(resolver)
    }

    /// Startup probe: sign with the active key, verify through
    /// [`Self::verification_resolver`] by `kid`, and confirm the subject.
    pub(crate) fn self_check(&self) -> Result<()> {
        const PROBE_SUBJECT: &str = "jwt-signing-self-check";
        let now = unix_now();
        let token = self.active.sign_payload(&serde_json::json!({
            "sub": PROBE_SUBJECT,
            "iat": now,
            "exp": now.saturating_add(60),
        }))?;

        let header = decode_header(&token).map_err(|error| {
            Error::di(format!("Jwt.Signing startup self-check failed: {error}"))
        })?;
        let expected = jsonwebtoken_algorithm(self.active.algorithm());
        if header.alg != expected || header.kid.as_deref() != Some(self.active.key_id()) {
            return Err(Error::di(
                "Jwt.Signing startup self-check failed: the probe token header does not match \
                 the active key"
                    .to_string(),
            ));
        }

        let resolver = self.verification_resolver();
        let key = resolve_synchronously(resolver.as_ref(), self.active.key_id(), expected)?;
        let mut validation = Validation::new(expected);
        validation.algorithms = vec![expected];
        let decoded =
            decode::<serde_json::Value>(&token, key.as_ref(), &validation).map_err(|error| {
                Error::di(format!(
                    "Jwt.Signing startup self-check failed to verify the probe token: {error}"
                ))
            })?;
        if decoded.claims.get("sub").and_then(|value| value.as_str()) != Some(PROBE_SUBJECT) {
            return Err(Error::di(
                "Jwt.Signing startup self-check failed: the probe subject did not round-trip"
                    .to_string(),
            ));
        }
        tracing::debug!(
            key_id = self.active.key_id(),
            algorithm = self.active.algorithm().as_str(),
            "[Auth] JWT signing key set self-check passed"
        );
        Ok(())
    }

    fn public_jwks(&self) -> impl Iterator<Item = &Jwk> {
        std::iter::once(&self.active.public_jwk).chain(self.retired.iter())
    }

    fn retired_key_ids(&self) -> Vec<&str> {
        self.retired
            .iter()
            .map(|jwk| jwk.kid.as_deref().unwrap_or(""))
            .collect()
    }
}

/// Hot-rotating asymmetric signing-key set (W-13).
///
/// Holds the active signing key and retains the previous active generation in
/// the publication / verification window. A successful [`Self::rotate`] atomically
/// promotes the active key to the previous slot; a failed reload never installs a
/// bad key (the snapshot keeps the current generation). The static `retired`
/// list mirrors the existing `Jwt.RetiredSigningKeys` configuration.
///
/// This is an additive seam: the existing [`JwtKeySet`] startup-loaded path is
/// unchanged.
pub struct RotatingJwtKeySet {
    keys: Arc<SecretSnapshot<Arc<JwtSigningKey>>>,
    retired: Vec<Jwk>,
}

impl std::fmt::Debug for RotatingJwtKeySet {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let window = self.keys.window();
        let active = window.current().key_id().to_string();
        let previous = window
            .previous()
            .map(|previous| previous.key_id().to_string());
        let retired = self.retired_key_ids();
        formatter
            .debug_struct("RotatingJwtKeySet")
            .field("active", &active)
            .field("previous", &previous)
            .field("retired", &retired)
            .finish()
    }
}

impl RotatingJwtKeySet {
    /// Start from the initial active signing key; no static retired keys.
    pub fn initial(active: JwtSigningKey) -> Self {
        Self::with_retired(active, Vec::new())
    }

    /// Start from the active key plus static retired public keys (the existing
    /// `Jwt.RetiredSigningKeys` configuration).
    pub fn with_retired(active: JwtSigningKey, retired: Vec<Jwk>) -> Self {
        Self {
            keys: Arc::new(SecretSnapshot::new(Arc::new(active))),
            retired,
        }
    }

    /// Atomically rotate to a new active key. The previous active enters the
    /// previous-generation verification window; the generation counter advances.
    pub fn rotate(&self, next: JwtSigningKey) {
        self.keys.set(Arc::new(next));
    }

    /// The active signing key new tokens are signed with.
    pub fn active(&self) -> Arc<JwtSigningKey> {
        Arc::clone(&self.keys.window().current)
    }

    /// The previous active generation, when one has been rotated away.
    pub fn previous(&self) -> Option<Arc<JwtSigningKey>> {
        self.keys
            .window()
            .previous
            .as_ref()
            .map(|p| Arc::clone(p.as_ref()))
    }

    /// Published JWKS: the active public key, the previous active public key
    /// (grace window), and every static retired public key.
    pub fn jwks(&self) -> JwkSet {
        let window = self.keys.window();
        let mut set = JwkSet::single(window.current().public_jwk());
        if let Some(previous) = &window.previous {
            set.keys.push(previous.public_jwk());
        }
        set.keys.extend(self.retired.iter().cloned());
        set
    }

    /// Verification resolver covering the active, previous and retired keys.
    pub fn verification_resolver(&self) -> Arc<dyn IJwtKeyResolver> {
        let mut resolver = StaticKeyResolver::new();
        for jwk in &self.jwks().keys {
            // Keys here are built from parsed material; a push failure means the
            // key is unusable and must be logged, not silently dropped.
            if let Err(error) = resolver.push_jwk(jwk) {
                tracing::error!(%error, "rotating JWT signing key skipped by the verification resolver");
            }
        }
        Arc::new(resolver)
    }

    /// Low-cardinality rotation counters (rotated / retained).
    pub fn metrics(&self) -> RotationMetrics {
        self.keys.metrics_snapshot()
    }

    fn retired_key_ids(&self) -> Vec<&str> {
        self.retired
            .iter()
            .map(|jwk| jwk.kid.as_deref().unwrap_or(""))
            .collect()
    }
}

/// Reject `HS256` for local signing: it stays on `Jwt.Secret`.
fn require_asymmetric_algorithm(label: &str, algorithm: JwtAlgorithm) -> Result<JwtAlgorithm> {
    if algorithm == JwtAlgorithm::Hs256 {
        return Err(Error::di(format!(
            "{label} must be RS256, ES256 or PS256; HS256 signs with Jwt.Secret/Jwt.SecretFile"
        )));
    }
    Ok(algorithm)
}

/// Prove that `declared` is the public half of `active`: sign once with the
/// private key and verify that signature with the configured public key.
fn verify_public_key_matches(
    active: &JwtSigningKey,
    declared: &Jwk,
    public_path: &str,
) -> Result<()> {
    let probe = active.sign_payload(&serde_json::json!({
        "sub": "jwt-signing-public-key-check",
        "exp": unix_now().saturating_add(60),
    }))?;
    let Some((algorithm, decoding_key)) = declared.decoding_key() else {
        return Err(Error::di(format!(
            "Jwt.Signing.PublicKeyFile '{public_path}' is not a usable {} public key",
            active.algorithm().as_str()
        )));
    };
    let mut validation = Validation::new(algorithm);
    validation.algorithms = vec![algorithm];
    decode::<serde_json::Value>(&probe, &decoding_key, &validation).map_err(|error| {
        Error::di(format!(
            "Jwt.Signing.PublicKeyFile '{public_path}' does not match \
             Jwt.Signing.PrivateKeyFile (key id '{}'): {error}",
            active.key_id()
        ))
    })?;
    Ok(())
}

/// Validate a JWT `kid` used for signing and publishing.
fn normalize_signing_key_id(label: &str, kid: &str) -> Result<String> {
    let trimmed = kid.trim();
    if trimmed.is_empty() {
        return Err(Error::di(format!("{label} must not be empty")));
    }
    if trimmed.len() > MAX_JWT_SIGNING_KEY_ID_LEN {
        return Err(Error::di(format!(
            "{label} must be at most {MAX_JWT_SIGNING_KEY_ID_LEN} bytes"
        )));
    }
    if trimmed
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(Error::di(format!(
            "{label} must not contain whitespace or control characters"
        )));
    }
    Ok(trimmed.to_string())
}

/// Parse an RSA private key PEM (PKCS#8 first, then PKCS#1).
fn rsa_private_key_from_pem(pem: &str) -> Result<rsa::PrivateKey> {
    use rsa::pkcs8::DecodePrivateKey as _;

    if let Ok(key) = rsa::PrivateKey::from_pkcs8_pem(pem) {
        return Ok(key);
    }
    use rsa::pkcs1::DecodeRsaPrivateKey as _;
    rsa::PrivateKey::from_pkcs1_pem(pem).map_err(|error| {
        Error::di(format!(
            "Jwt.Signing.PrivateKeyFile is not a valid RSA PKCS#8/PKCS#1 private key: {error}"
        ))
    })
}

/// Parse a P-256 private key PEM (PKCS#8 first, then SEC1).
fn p256_secret_key_from_pem(pem: &str) -> Result<p256::SecretKey> {
    use p256::pkcs8::DecodePrivateKey as _;

    if let Ok(key) = p256::SecretKey::from_pkcs8_pem(pem) {
        return Ok(key);
    }
    p256::SecretKey::from_sec1_pem(pem).map_err(|error| {
        Error::di(format!(
            "Jwt.Signing.PrivateKeyFile is not a valid P-256 PKCS#8/SEC1 private key: {error}"
        ))
    })
}

/// Reject an RSA key weaker than [`MIN_RSA_SIGNING_KEY_BITS`].
fn ensure_rsa_key_strength(key: &rsa::PrivateKey) -> Result<()> {
    use rsa::traits::PublicKeyParts as _;

    let modulus = key.n().to_be_bytes();
    let first_significant = modulus
        .iter()
        .position(|byte| *byte != 0)
        .unwrap_or(modulus.len());
    let significant = &modulus[first_significant..];
    let bits = significant
        .first()
        .map(|first| significant.len() * 8 - first.leading_zeros() as usize)
        .unwrap_or(0);
    if bits < MIN_RSA_SIGNING_KEY_BITS {
        return Err(Error::di(format!(
            "Jwt.Signing.PrivateKeyFile has a {bits}-bit RSA modulus; at least \
             {MIN_RSA_SIGNING_KEY_BITS} bits are required"
        )));
    }
    Ok(())
}

/// Reject a private key file that group/other can read or write (Unix only).
///
/// Same guard as `Jwt.SecretFile`: anything looser than mode `0600` is refused,
/// so a private signing key is never group/world-readable. Windows has no
/// POSIX mode model; restrict the file to the service account there.
#[cfg(unix)]
fn verify_signing_key_file_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = std::fs::metadata(path).map_err(|error| {
        Error::di(format!(
            "Jwt.Signing.PrivateKeyFile '{}' could not be inspected: {error}",
            path.display()
        ))
    })?;
    let mode = metadata.permissions().mode();
    if mode & 0o077 != 0 {
        return Err(Error::di(format!(
            "Jwt.Signing.PrivateKeyFile '{}' has mode {mode:04o}; group/other access must be \
             removed (`chmod 600`).",
            path.display()
        )));
    }
    Ok(())
}

/// Windows (and other non-Unix targets): no permission model to inspect.
#[cfg(not(unix))]
fn verify_signing_key_file_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

/// Read a PEM file, failing startup when it is missing or empty.
fn read_signing_file(path: &Path, label: &str) -> Result<Vec<u8>> {
    let bytes = std::fs::read(path).map_err(|error| {
        Error::di(format!(
            "{label} '{}' could not be read: {error}",
            path.display()
        ))
    })?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Err(Error::di(format!(
            "{label} '{}' is empty; provision a PEM key file",
            path.display()
        )));
    }
    Ok(bytes)
}

/// Resolve a key through an async resolver from the synchronous startup path.
///
/// The resolver built from a [`JwtKeySet`] is a [`StaticKeyResolver`], whose
/// `resolve` future is ready on its first poll. A pending future would mean
/// awaiting something that needs a runtime the startup path may not have, so
/// it is reported as a startup error instead of being driven to completion.
fn resolve_synchronously(
    resolver: &dyn IJwtKeyResolver,
    kid: &str,
    algorithm: Algorithm,
) -> Result<Arc<DecodingKey>> {
    use std::task::{Context, Poll, Waker};

    let mut future = std::pin::pin!(resolver.resolve(kid, algorithm));
    let mut context = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut context) {
        Poll::Ready(result) => result,
        Poll::Pending => Err(Error::di(
            "Jwt.Signing startup self-check could not resolve the probe key synchronously"
                .to_string(),
        )),
    }
}

/// JWT-based authentication handler.
///
/// Reads the `Authorization: Bearer <token>` header, decodes and validates
/// the JWT, and returns the resulting claims. A missing header, a non-`Bearer`
/// scheme or a token that fails validation is **anonymous by default**; the
/// endpoint then decides (public endpoints stay reachable, protected ones
/// answer `401`). Configure [`InvalidTokenBehavior::Reject`] for OAuth 2.0
/// resource-server semantics, where a presented-but-invalid token is a `401`
/// immediately.
pub struct JwtAuth {
    decoding_key: Option<DecodingKey>,
    key_resolver: Option<Arc<dyn IJwtKeyResolver>>,
    /// Additive rotating HS256 secret snapshot (current + previous generation).
    /// When set, the fixed [`Self::decoding_key`] is ignored for HS256 verification.
    rotating_hmac: Option<Arc<dyn ISecretSnapshot<SecretValue>>>,
    validation: Validation,
    max_token_bytes: usize,
    invalid_token_behavior: InvalidTokenBehavior,
    scope_claim: String,
    scope_separator: String,
    require_scope: bool,
    scope_as_permissions: bool,
}

// `JwtAuth` is shared across middleware invocations. The trait-object resolver
// owns its own synchronization (the JWKS cache is behind a lock), so a panic
// during authentication leaves no observable broken invariant in `JwtAuth`
// itself. Asserting unwind safety keeps the 2.1 auto-trait surface intact
// (a removed auto trait is a semver-major change for `catch_unwind` users).
impl std::panic::UnwindSafe for JwtAuth {}
impl std::panic::RefUnwindSafe for JwtAuth {}

impl JwtAuth {
    /// Create a JWT authenticator with the framework defaults: anonymous on
    /// invalid tokens, 8 KiB token ceiling, the supplied `Validation`.
    pub fn new(decoding_key: DecodingKey, validation: Validation) -> Self {
        Self {
            decoding_key: Some(decoding_key),
            key_resolver: None,
            rotating_hmac: None,
            validation,
            max_token_bytes: DEFAULT_MAX_TOKEN_BYTES,
            invalid_token_behavior: InvalidTokenBehavior::Anonymous,
            scope_claim: DEFAULT_JWT_SCOPE_CLAIM.to_string(),
            scope_separator: DEFAULT_JWT_SCOPE_SEPARATOR.to_string(),
            require_scope: false,
            scope_as_permissions: false,
        }
    }

    /// Build from a validated [`JwtValidation`] (issuer/audience/leeway/size/
    /// behavior all applied consistently).
    pub fn from_validation(decoding_key: DecodingKey, validation: &JwtValidation) -> Self {
        Self {
            decoding_key: Some(decoding_key),
            key_resolver: None,
            rotating_hmac: None,
            validation: validation.jsonwebtoken_validation(),
            max_token_bytes: validation.max_token_bytes,
            invalid_token_behavior: validation.invalid_token_behavior,
            scope_claim: validation.scope_claim.clone(),
            scope_separator: validation.scope_separator.clone(),
            require_scope: validation.require_scope,
            scope_as_permissions: validation.scope_as_permissions,
        }
    }

    /// Build from a validated [`JwtValidation`] plus a key resolver.
    ///
    /// `decoding_key` is the HS256 secret when the host accepts HS256 for
    /// self-issued tokens; asymmetric tokens are resolved per `kid`.
    pub fn from_validation_with_resolver(
        decoding_key: Option<DecodingKey>,
        validation: &JwtValidation,
        resolver: Arc<dyn IJwtKeyResolver>,
    ) -> Self {
        Self {
            decoding_key,
            key_resolver: Some(resolver),
            rotating_hmac: None,
            validation: validation.jsonwebtoken_validation(),
            max_token_bytes: validation.max_token_bytes,
            invalid_token_behavior: validation.invalid_token_behavior,
            scope_claim: validation.scope_claim.clone(),
            scope_separator: validation.scope_separator.clone(),
            require_scope: validation.require_scope,
            scope_as_permissions: validation.scope_as_permissions,
        }
    }

    /// Build from a validated [`JwtValidation`] plus a rotating HS256 secret
    /// snapshot.
    ///
    /// Tokens are verified against the active secret first, then the previous
    /// generation, so a token minted before a rotation still verifies inside
    /// the grace window. The fixed `decoding_key` is not consulted in this mode.
    pub fn from_validation_with_rotating_secret(
        validation: &JwtValidation,
        snapshot: Arc<dyn ISecretSnapshot<SecretValue>>,
    ) -> Self {
        Self {
            decoding_key: None,
            key_resolver: None,
            rotating_hmac: Some(snapshot),
            validation: validation.jsonwebtoken_validation(),
            max_token_bytes: validation.max_token_bytes,
            invalid_token_behavior: validation.invalid_token_behavior,
            scope_claim: validation.scope_claim.clone(),
            scope_separator: validation.scope_separator.clone(),
            require_scope: validation.require_scope,
            scope_as_permissions: validation.scope_as_permissions,
        }
    }

    /// Override the token-size ceiling.
    pub fn with_max_token_bytes(mut self, max_token_bytes: usize) -> Self {
        self.max_token_bytes = max_token_bytes;
        self
    }

    /// Override what an invalid token means.
    pub fn with_invalid_token_behavior(mut self, behavior: InvalidTokenBehavior) -> Self {
        self.invalid_token_behavior = behavior;
        self
    }

    /// Override which claim carries scopes and how a string claim is split.
    ///
    /// Both values are trimmed; a blank one keeps the documented default
    /// (`scope` / a single space) instead of matching nothing or splitting a
    /// scope name into single characters. The configuration path
    /// ([`JwtValidation::builder`]) is stricter and rejects blanks at startup.
    pub fn with_scope_extraction(
        mut self,
        claim: impl Into<String>,
        separator: impl Into<String>,
    ) -> Self {
        self.scope_claim = default_if_blank(claim.into(), DEFAULT_JWT_SCOPE_CLAIM);
        self.scope_separator = default_if_blank(separator.into(), DEFAULT_JWT_SCOPE_SEPARATOR);
        self
    }

    /// Require at least one scope on every accepted token (`Jwt.RequireScope`).
    pub fn with_require_scope(mut self, require_scope: bool) -> Self {
        self.require_scope = require_scope;
        self
    }

    /// Merge extracted scopes into `permissions()` (`Jwt.ScopeAsPermissions`).
    ///
    /// Off by default: scope extraction alone never widens the permissions the
    /// application authorizes against.
    pub fn with_scope_as_permissions(mut self, scope_as_permissions: bool) -> Self {
        self.scope_as_permissions = scope_as_permissions;
        self
    }

    fn reject(&self, reason: &str) -> Result<Option<Box<dyn IClaims>>> {
        // The decoder's message is for operators, not for the client.
        tracing::debug!(reason, "JWT rejected");
        match self.invalid_token_behavior {
            InvalidTokenBehavior::Anonymous => Ok(None),
            InvalidTokenBehavior::Reject => Err(Error::unauthorized("invalid token".to_string())),
        }
    }

    fn iat_is_plausible(&self, claims: &JwtClaims) -> bool {
        let Some(issued_at) = claims.raw.get("iat").and_then(|v| v.parse::<u64>().ok()) else {
            return true;
        };
        let now = unix_now();
        issued_at <= now.saturating_add(self.validation.leeway)
    }

    /// Decode an HS256 token against the rotating secret snapshot (current, then
    /// previous generation), or the fixed `decoding_key` in the static path.
    ///
    /// The first generation that verifies wins; every failed generation is
    /// recorded so a rotation that left only a bad secret is observable.
    fn decode_hs256(&self, token: &str, validation: &Validation) -> Result<TokenData<RawClaims>> {
        if let Some(rotating) = &self.rotating_hmac {
            let window = rotating.window();
            let mut keys = vec![DecodingKey::from_secret(
                window.current().expose().as_bytes(),
            )];
            if let Some(previous) = window.previous() {
                keys.push(DecodingKey::from_secret(previous.expose().as_bytes()));
            }
            let mut last_error: Option<jsonwebtoken::errors::Error> = None;
            for key in keys {
                match decode::<RawClaims>(token, &key, validation) {
                    Ok(data) => return Ok(data),
                    Err(error) => last_error = Some(error),
                }
            }
            Err(Error::unauthorized(format!(
                "JWT decode failed: {}",
                last_error.expect("at least one HS256 key is configured")
            )))
        } else {
            let Some(key) = &self.decoding_key else {
                return Err(Error::unauthorized(
                    "no JWT verification key is configured".to_string(),
                ));
            };
            decode::<RawClaims>(token, key, validation)
                .map_err(|error| Error::unauthorized(format!("JWT decode failed: {error}")))
        }
    }
}

#[async_trait::async_trait]
impl IAuthenticationHandler for JwtAuth {
    async fn authenticate(&self, ctx: &mut dyn IHttpContext) -> Result<Option<Box<dyn IClaims>>> {
        // Extract the token synchronously — avoids holding `&dyn IHttpContext`
        // across any async boundary, keeping the future `Send`.
        let header = match ctx.request().header("authorization") {
            Some(header) => header,
            None => return Ok(None),
        };

        // RFC 6750: the scheme is case-insensitive. `split_once` keeps the
        // slice on a char boundary even for a non-ASCII header value.
        let token = match header.split_once(' ') {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("Bearer") => rest.trim(),
            _ => return Ok(None),
        };
        if token.is_empty() {
            return Ok(None);
        }
        self.validate_token(token).await
    }
}

impl JwtAuth {
    /// Validate a token string (no request extraction).
    ///
    /// Used by [`JwtAuth::authenticate`] and by sender-constrained schemes
    /// (DPoP) that carry the access token under a different scheme name.
    pub async fn validate_token(&self, token: &str) -> Result<Option<Box<dyn IClaims>>> {
        if token.len() > self.max_token_bytes {
            return self.reject("token exceeds Jwt.MaxTokenBytes");
        }

        // Which issuer owns the key that verified the signature, when the
        // resolver knows it. `JwtAuth` binds the verified key back to that
        // issuer after decoding: a `kid` is unauthenticated routing data, so a
        // token signed by trusted issuer B must not be able to claim issuer A's
        // `iss`. `resolve_bound` returns the binding together with the key, so
        // no concurrent request can invalidate it in between.
        let mut key_issuer: Option<Arc<str>> = None;

        let decoded = if let Some(resolver) = &self.key_resolver {
            let header = match decode_header(token) {
                Ok(header) => header,
                Err(error) => return self.reject(&format!("invalid JWT header: {error}")),
            };
            if !self.validation.algorithms.contains(&header.alg) {
                return self.reject(&format!(
                    "JWT algorithm {:?} is not in Jwt.Algorithms",
                    header.alg
                ));
            }
            let mut validation = self.validation.clone();
            validation.algorithms = vec![header.alg];
            if header.alg == Algorithm::HS256 {
                self.decode_hs256(token, &validation)
            } else {
                let kid = header.kid.as_deref().unwrap_or("");
                let (key, bound_issuer) = match resolver.resolve_bound(kid, header.alg).await {
                    // A key-backend outage is not "anonymous": fail closed.
                    Ok(resolved) => resolved,
                    Err(error) if error.status_code() == 503 => return Err(error),
                    Err(error) => {
                        return self.reject(&format!("JWKS key resolution failed: {error}"))
                    }
                };
                key_issuer = bound_issuer;
                decode::<RawClaims>(token, key.as_ref(), &validation)
                    .map_err(|error| Error::unauthorized(format!("JWT decode failed: {error}")))
            }
        } else {
            self.decode_hs256(token, &self.validation)
        };

        let token_data = match decoded {
            Ok(data) => data,
            Err(error) => {
                return self.reject(&format!(
                    "JWT decode failed (invalid/expired/algorithm/issuer/audience): {error}"
                ))
            }
        };

        // Read the scope claim before the payload is flattened into `JwtClaims`:
        // the raw JSON value is what distinguishes the RFC 6749 string form from
        // an array, and the flattening would only leave its textual rendering.
        let scope_value = token_data.claims.extra.get(&self.scope_claim).cloned();
        let claims: JwtClaims = token_data.claims.into();
        // Issuer-to-key binding (multi-issuer resource server): when the resolver
        // reported which `Jwt.JwksSources` entry published the verifying key, the
        // token's `iss` must be that source's issuer. The plain `Jwt.Issuers`
        // list stays a coarse trust list for resolvers without provenance.
        if let Some(key_issuer) = &key_issuer {
            let token_issuer = claims.claims().get("iss").map(String::as_str);
            if token_issuer != Some(key_issuer.as_ref()) {
                return self.reject(
                    "token `iss` does not match the issuer that published the verification key",
                );
            }
        }
        // A signed token without a subject must never become an authenticated
        // identity: `IdentityUser::id` would be empty and tenant/ownership
        // checks would operate on a phantom principal.
        if claims.subject().trim().is_empty() {
            return self.reject("JWT has an empty `sub`");
        }
        if !self.iat_is_plausible(&claims) {
            return self.reject("JWT `iat` is in the future");
        }

        // OAuth 2.0 resource-server scope semantics: parse the token's scopes
        // (required when configured) and merge them into permissions only when
        // the operator opted in — a foreign `scope` claim must not silently
        // widen the application's permission surface.
        let scopes = scope_value
            .as_ref()
            .map(|value| JwtClaims::scopes_from_claim(value, &self.scope_separator))
            .unwrap_or_default();
        if scopes.is_empty() && self.require_scope {
            // Authentic but out of scope is a 403, not a 401: retrying with the
            // same credentials cannot help, and `InvalidTokenBehavior::Anonymous`
            // must not turn "no scope" into "not authenticated".
            return Err(Error::forbidden("token has no scope".to_string()));
        }
        let claims = if scopes.is_empty() || !self.scope_as_permissions {
            claims
        } else {
            claims.with_scopes(scopes)
        };
        Ok(Some(Box::new(claims)))
    }
}

// ---------------------------------------------------------------------------
// JwtTokenIssuer —ITokenIssuer implementation (default token minting)
// ---------------------------------------------------------------------------

/// Default token lifetime used by [`JwtTokenIssuer::from_secret`] when the
/// caller does not pass one explicitly.
///
/// The host does **not** use this constant: `add_authentication()` builds the
/// issuer from the `Jwt.ExpirationMinutes` appsettings key (default 60 minutes).
pub const DEFAULT_TOKEN_LIFETIME: Duration = Duration::from_secs(3600);

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// What a [`JwtTokenIssuer`] signs with.
/// Auto-trait wrapper for the rotating-secret trait object.
///
/// The issuer is a plain configuration value; wrapping the trait object keeps
/// `JwtTokenIssuer` `UnwindSafe`/`RefUnwindSafe` as it was before the additive
/// rotating-secret constructor, preserving 2.x auto-trait compatibility.
struct UnwindSafeSnapshot(Arc<dyn ISecretSnapshot<SecretValue>>);

impl std::panic::UnwindSafe for UnwindSafeSnapshot {}
impl std::panic::RefUnwindSafe for UnwindSafeSnapshot {}

/// Auto-trait wrapper for the rotating asymmetric key set (the inner snapshot
/// uses a `watch::Sender`, which is not unwind-safe).
struct UnwindSafeKeySet(Arc<RotatingJwtKeySet>);

impl std::panic::UnwindSafe for UnwindSafeKeySet {}
impl std::panic::RefUnwindSafe for UnwindSafeKeySet {}

enum SigningMaterial {
    /// Shared-secret `HS256` (`Jwt.Secret` / `Jwt.SecretFile`).
    Hs256(EncodingKey),
    /// Local asymmetric key set (`Jwt.Signing`), which also verifies itself.
    Asymmetric(Arc<JwtKeySet>),
    /// Hot-rotating HS256 secret snapshot (current + previous generation).
    RotatingHs256(UnwindSafeSnapshot),
    /// Hot-rotating asymmetric signing-key set (active + previous generation).
    RotatingKeySet(UnwindSafeKeySet),
}

/// JWT token issuer — the default [`ITokenIssuer`].
///
/// Two signing modes:
///
/// * [`JwtTokenIssuer::from_secret`] — `HS256` with the shared secret
///   `Jwt.Secret` / `Jwt.SecretFile`. The token is signed with
///   `Header::default()` and verified by `JwtAuth` with the same secret; this
///   is the pre-F1 behaviour and stays byte-for-byte identical.
/// * [`JwtTokenIssuer::from_key_set`] — `RS256`/`ES256`/`PS256` with the local
///   `Jwt.Signing` private key. The header carries `alg` and `kid`, and the
///   matching public keys are published as JWKS for other services.
///
/// Mints a token carrying `sub`, `roles`, `permissions`, the caller's extra
/// claims, and the framework-managed `jti` / `iat` / `exp`. The `jti` is what
/// [`ISessionStore::revoke`] later invalidates, so a login endpoint only needs:
///
/// ```ignore
/// let issued = issuer.issue(TokenClaims::new(&user.id)).await?;
/// sessions.revoke(&issued.jti).await?; // logout
/// ```
///
/// `HostBuilder::use_authentication()` registers one from the configured
/// `Jwt.Secret` + `Jwt.ExpirationMinutes`, or from `Jwt.Signing` when that
/// section is present; register a custom [`ITokenIssuer`] in DI to replace it.
/// `HostBuilder::register_with_options` hands the closure the final
/// `AppOptions` (with `Jwt.SecretFile` already resolved), so a custom issuer can
/// sign with the same key the host verifies.
pub struct JwtTokenIssuer {
    material: SigningMaterial,
    default_lifetime: Duration,
    issuer: Option<String>,
    audience: Option<String>,
}

impl JwtTokenIssuer {
    /// Build an HS256 issuer from a shared secret — the same secret
    /// `JwtAuth` verifies with.
    ///
    /// `default_lifetime` applies when [`TokenClaims::expires_in`] is `None`;
    /// `DEFAULT_TOKEN_LIFETIME` (1 hour) is the framework default.
    pub fn from_secret(secret: impl AsRef<[u8]>, default_lifetime: Duration) -> Self {
        Self {
            material: SigningMaterial::Hs256(EncodingKey::from_secret(secret.as_ref())),
            default_lifetime,
            issuer: None,
            audience: None,
        }
    }

    /// Build an asymmetric issuer from a local key set (`Jwt.Signing`).
    ///
    /// Tokens are signed with the active key's algorithm and carry its `kid`,
    /// so verifiers can select the right JWKS key.
    pub fn from_key_set(keys: Arc<JwtKeySet>, default_lifetime: Duration) -> Self {
        Self {
            material: SigningMaterial::Asymmetric(keys),
            default_lifetime,
            issuer: None,
            audience: None,
        }
    }

    /// Build a rotating HS256 issuer from a hot secret snapshot.
    ///
    /// The active secret is read on every issuance; a rotated secret applies to
    /// tokens minted after the snapshot update. The verification side pairs this
    /// with a rotating secret verifier so tokens signed by the previous
    /// generation still verify inside the grace window.
    pub fn from_rotating_secret(
        snapshot: Arc<dyn ISecretSnapshot<SecretValue>>,
        default_lifetime: Duration,
    ) -> Self {
        Self {
            material: SigningMaterial::RotatingHs256(UnwindSafeSnapshot(snapshot)),
            default_lifetime,
            issuer: None,
            audience: None,
        }
    }

    /// Build an asymmetric issuer backed by a hot-rotating signing-key set.
    ///
    /// New tokens are signed with the active key; the previous generation and
    /// static retired keys remain in the published JWKS and verification resolver.
    pub fn from_rotating_key_set(keys: Arc<RotatingJwtKeySet>, default_lifetime: Duration) -> Self {
        Self {
            material: SigningMaterial::RotatingKeySet(UnwindSafeKeySet(keys)),
            default_lifetime,
            issuer: None,
            audience: None,
        }
    }

    /// Set the `iss` claim.
    pub fn with_issuer(mut self, issuer: impl Into<String>) -> Self {
        self.issuer = Some(issuer.into());
        self
    }

    /// Set the `aud` claim.
    pub fn with_audience(mut self, audience: impl Into<String>) -> Self {
        self.audience = Some(audience.into());
        self
    }
}

#[async_trait::async_trait]
impl ITokenIssuer for JwtTokenIssuer {
    async fn issue(&self, claims: TokenClaims) -> Result<IssuedToken> {
        let subject = claims.subject.trim();
        if subject.is_empty() {
            return Err(Error::validation(
                "token subject must not be empty".to_string(),
            ));
        }

        let lifetime = claims.expires_in.unwrap_or(self.default_lifetime);
        let issued_at = unix_now();
        let expires_at_unix_secs = issued_at.saturating_add(lifetime.as_secs());
        let jti = uuid::Uuid::new_v4().to_string();

        // Extra claims first: reserved claims must win, otherwise a caller could
        // override `sub`/`exp`/`jti` through `TokenClaims::extra`.
        let mut payload = serde_json::Map::new();
        for (key, value) in &claims.extra {
            payload.insert(key.clone(), serde_json::Value::String(value.clone()));
        }
        // `iss`/`aud`/`nbf` are owned by the issuer even when no `Jwt.Issuer`/
        // `Jwt.Audience` is configured: a caller must not be able to inject them
        // through `extra` (a foreign `iss` changes the token's trust identity).
        payload.remove("iss");
        payload.remove("aud");
        payload.remove("nbf");
        payload.insert("sub".into(), serde_json::json!(subject));
        payload.insert("roles".into(), serde_json::json!(claims.roles));
        payload.insert("permissions".into(), serde_json::json!(claims.permissions));
        payload.insert("jti".into(), serde_json::json!(jti));
        payload.insert("iat".into(), serde_json::json!(issued_at));
        payload.insert("exp".into(), serde_json::json!(expires_at_unix_secs));
        if let Some(issuer) = &self.issuer {
            payload.insert("iss".into(), serde_json::json!(issuer));
        }
        if let Some(audience) = &self.audience {
            payload.insert("aud".into(), serde_json::json!(audience));
        }

        // HS256 keeps `Header::default()` (byte-for-byte the pre-F1 token);
        // the asymmetric path names its `alg` and `kid` so verifiers can pick
        // the right JWKS key.
        let claims = serde_json::Value::Object(payload);
        let token = match &self.material {
            SigningMaterial::Hs256(encoding_key) => {
                encode(&Header::default(), &claims, encoding_key)
            }
            SigningMaterial::Asymmetric(keys) => {
                let active = keys.active();
                let mut header = Header::new(jsonwebtoken_algorithm(active.algorithm()));
                header.kid = Some(active.key_id().to_string());
                encode(&header, &claims, &active.encoding_key)
            }
            SigningMaterial::RotatingHs256(snapshot) => {
                let secret = snapshot.0.current();
                let encoding_key = EncodingKey::from_secret(secret.expose().as_bytes());
                encode(&Header::default(), &claims, &encoding_key)
            }
            SigningMaterial::RotatingKeySet(keys) => {
                let active = keys.0.active();
                let mut header = Header::new(jsonwebtoken_algorithm(active.algorithm()));
                header.kid = Some(active.key_id().to_string());
                encode(&header, &claims, &active.encoding_key)
            }
        }
        .map_err(|error| Error::internal(format!("JWT signing failed: {error}")))?;

        Ok(IssuedToken {
            token,
            jti,
            expires_at_unix_secs,
        })
    }
}

// ---------------------------------------------------------------------------
// Middleware
// ---------------------------------------------------------------------------

/// Authenticate with a handler and apply the optional revocation check.
///
/// Shared by the standalone JWT middleware and the scheme chain
/// ([`crate::auth::JwtScheme`]) so both paths reject the same revoked tokens.
pub(crate) async fn authenticate_with_revocation(
    handler: &dyn IAuthenticationHandler,
    session_store: Option<&Arc<dyn ISessionStore>>,
    ctx: &mut dyn IHttpContext,
) -> Result<Option<Box<dyn IClaims>>> {
    let Some(claims) = handler.authenticate(ctx).await? else {
        return Ok(None);
    };

    if let Some(store) = session_store {
        // A token without `jti` cannot be matched against a revocation record;
        // it keeps its `exp`-based lifetime (no re-reject).
        if let Some(jti) = claims.jti() {
            if store.is_revoked(jti).await? {
                // Revoked credentials are a credentials problem, not an
                // anonymous request: fail here so the host writes its single
                // 401 (problem+json + `WWW-Authenticate`).
                return Err(Error::unauthorized("token has been revoked".to_string()));
            }
        }
    }

    Ok(Some(claims))
}

/// Authentication middleware: verify the token, then reject revoked tokens.
struct AuthMiddleware {
    handler: Arc<dyn IAuthenticationHandler>,
    /// `None` = signature verification only (1.1 behaviour).
    session_store: Option<Arc<dyn ISessionStore>>,
}

#[async_trait::async_trait]
impl IMiddleware for AuthMiddleware {
    async fn invoke(&self, ctx: &mut dyn IHttpContext) -> Result<ControlFlow<()>> {
        if let Some(claims) =
            authenticate_with_revocation(&*self.handler, self.session_store.as_ref(), ctx).await?
        {
            // IHttpContext extends IClaimsExt, so set_claims is available directly.
            ctx.set_claims(claims);
        }
        Ok(ControlFlow::Continue(()))
    }
}

/// Create a JWT authentication middleware from an authentication handler.
///
/// Reads the Bearer token from `Authorization` header, validates it, and
/// stores the resulting claims in the HTTP context for downstream use.
pub fn jwt_middleware(handler: Arc<dyn IAuthenticationHandler>) -> impl IMiddleware {
    AuthMiddleware {
        handler,
        session_store: None,
    }
}

/// Create a JWT authentication middleware that also rejects revoked tokens.
///
/// After the signature check, the token's `jti` is looked up in `session_store`;
/// a revoked token is answered with the framework's 401 (problem+json +
/// `WWW-Authenticate`) before the endpoint runs. Tokens without a `jti` pass
/// through unchanged.
///
/// **Advanced entry point** — only for a hand-assembled middleware pipeline.
/// A regular host enables revocation with
/// [`HostBuilder::use_session_store`](crate::server::HostBuilder::use_session_store),
/// which registers the store and wires this middleware itself.
pub fn jwt_middleware_with_revocation(
    handler: Arc<dyn IAuthenticationHandler>,
    session_store: Arc<dyn ISessionStore>,
) -> impl IMiddleware {
    AuthMiddleware {
        handler,
        session_store: Some(session_store),
    }
}

// ---------------------------------------------------------------------------
// Jwt.SecretFile resolution (XR-2)
// ---------------------------------------------------------------------------

/// Minimum accepted length, in bytes, of a JWT signing secret read from a file.
///
/// HS256 keys shorter than 256 bits are brute-forceable, so a too-short file is
/// a startup error rather than a warning.
pub const MIN_JWT_SECRET_LEN: usize = 32;

/// The final JWT signing secret, registered in DI by the host.
///
/// `Jwt.SecretFile` is resolved before the application's service registrations
/// run, and the resolved value is registered as this singleton. A custom
/// [`ITokenIssuer`] factory can therefore lazily obtain exactly the key
/// `JwtAuth` verifies with:
///
/// ```ignore
/// svc.try_add_singleton::<dyn ITokenIssuer>(|resolver| {
///     let secret = resolver.resolve::<JwtSecret>()?;
///     Arc::new(JwtTokenIssuer::from_secret(secret.as_str(), lifetime))
/// });
/// ```
///
/// The type is only registered when a non-empty secret was resolved: resolving
/// it is a start-up error rather than a silent empty-key signature.
#[derive(Clone)]
pub struct JwtSecret(Arc<str>);

impl JwtSecret {
    /// Wrap an already-resolved secret.
    pub fn new(secret: impl Into<Arc<str>>) -> Self {
        Self(secret.into())
    }

    /// Borrow the secret bytes as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Resolve `Jwt.SecretFile` into `Jwt.Secret`, failing fast on a bad file.
///
/// This is the third source in the documented priority chain — the first
/// non-empty one wins:
///
/// 1. `APP__Jwt__Secret` / `JWT_SECRET` — applied over the JSON by
///    `webx_core::config::load_appsettings`, so they are already in `Secret`;
/// 2. `Jwt.Secret` — an explicit value in `appsettings.json` or a
///    `configure(|app| app.options(..))` override;
/// 3. `Jwt.SecretFile` — the path configured here, read from disk.
///
/// The host calls this once while preparing itself (before any application
/// service registration, the default `ITokenIssuer` and the authentication
/// middleware are built), registers the resolved value as [`JwtSecret`] in DI,
/// and every later reader of `options.jwt.secret` — issuer, verifier, the
/// Production weak-secret guard — sees the resolved value.
///
/// # Behaviour
///
/// * No-op (`Ok(())`) when a secret is already configured or `SecretFile` is
///   unset/blank, so existing appsettings are unaffected.
/// * The file's content is trimmed; its surrounding whitespace (e.g. the
///   trailing newline `echo` writes) is not part of the key.
/// * Fails with [`Error::di`] — a host startup error, never a panic — when the
///   file is missing/unreadable, empty, shorter than [`MIN_JWT_SECRET_LEN`]
///   bytes, or (on Unix) accessible by group/other. `Error::di` is what the
///   existing Production configuration guards return; the message names the
///   path and the fix so an operator can act on it.
/// * **Windows:** the ACL is *not* validated — the POSIX mode model does not
///   exist there. Restrict the file to the service account (and
///   `Administrators`) yourself. DPAPI-wrapped secrets are a future item, not
///   part of this release.
///
/// # Example
///
/// ```
/// use webx_core::config::AppOptions;
/// use webx_host::auth_jwt::apply_jwt_secret_file;
///
/// let path = std::env::temp_dir().join(format!(
///     "webx-jwt-secret-{}-{}.key",
///     std::process::id(),
///     std::time::SystemTime::now()
///         .duration_since(std::time::UNIX_EPOCH)
///         .unwrap()
///         .as_nanos()
/// ));
/// # #[cfg(unix)]
/// # {
/// # use std::os::unix::fs::PermissionsExt;
/// # std::fs::write(&path, b"test-only-secret-material-32-bytes\n").unwrap();
/// # std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
/// # }
/// # #[cfg(not(unix))]
/// # std::fs::write(&path, b"test-only-secret-material-32-bytes\n").unwrap();
///
/// let mut options = AppOptions::default();
/// options.jwt.secret_file = Some(path.to_string_lossy().into_owned());
/// apply_jwt_secret_file(&mut options).unwrap();
/// assert_eq!(options.jwt.secret, "test-only-secret-material-32-bytes");
///
/// # std::fs::remove_file(&path).ok();
/// ```
pub fn apply_jwt_secret_file(options: &mut AppOptions) -> Result<()> {
    if !options.jwt.secret.trim().is_empty() {
        if options.jwt.secret_file.is_some() {
            // Deliberate, documented precedence — `Jwt.Secret` wins.
            tracing::debug!("[Auth] Jwt.Secret is set; ignoring Jwt.SecretFile");
        }
        return Ok(());
    }

    let Some(path) = options
        .jwt
        .secret_file
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    else {
        return Ok(());
    };

    let secret = read_jwt_secret_file(Path::new(path))?;
    tracing::info!(
        "[Auth] JWT signing secret loaded from '{}' ({} bytes)",
        path,
        secret.len()
    );
    options.jwt.secret = secret;
    Ok(())
}

fn read_jwt_secret_file(path: &Path) -> Result<String> {
    verify_secret_file_permissions(path)?;

    let content = std::fs::read_to_string(path).map_err(|error| {
        Error::di(format!(
            "JWT secret file '{}' could not be read: {error}. \
             Provision a readable file (at least {MIN_JWT_SECRET_LEN} bytes, Unix mode 0600), \
             or set Jwt.Secret / APP__Jwt__Secret / JWT_SECRET.",
            path.display()
        ))
    })?;
    let secret = content.trim();
    if secret.is_empty() {
        return Err(Error::di(format!(
            "JWT secret file '{}' is empty; it must contain at least {MIN_JWT_SECRET_LEN} bytes of secret material.",
            path.display()
        )));
    }
    if secret.len() < MIN_JWT_SECRET_LEN {
        return Err(Error::di(format!(
            "JWT secret file '{}' contains only {} bytes; at least {MIN_JWT_SECRET_LEN} bytes are required.",
            path.display(),
            secret.len()
        )));
    }
    Ok(secret.to_string())
}

/// Reject a secret file that group/other can read or write (Unix only).
///
/// The POSIX analog of "the key file is private": anything but mode `0600`-or-
/// stricter (e.g. `0400`, `0700` for the owner) is refused. On Windows the ACL
/// is not inspected — start-up trusts the operator there.
#[cfg(unix)]
fn verify_secret_file_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = std::fs::metadata(path).map_err(|error| {
        Error::di(format!(
            "JWT secret file '{}' could not be inspected: {error}. \
             Provision it (at least {MIN_JWT_SECRET_LEN} bytes, Unix mode 0600), \
             or set Jwt.Secret / APP__Jwt__Secret / JWT_SECRET.",
            path.display()
        ))
    })?;
    let mode = metadata.permissions().mode();
    // 0o077 covers group/other read, write and execute bits.
    if mode & 0o077 != 0 {
        return Err(Error::di(format!(
            "JWT secret file '{}' has mode {mode:04o}; group/other access must be removed (`chmod 600`).",
            path.display()
        )));
    }
    Ok(())
}

/// Windows (and other non-Unix targets): no permission model to inspect.
#[cfg(not(unix))]
fn verify_secret_file_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod rotation_tests {
    use super::*;

    fn validation() -> JwtValidation {
        JwtValidation::builder()
            .algorithms([JwtAlgorithm::Hs256])
            .build()
            .expect("HS256 validation builds")
    }

    #[tokio::test]
    async fn rotating_hmac_keeps_old_token_in_window_then_drops_it() {
        let concrete = Arc::new(SecretSnapshot::new(SecretValue::new("old-secret")));
        let snapshot: Arc<dyn ISecretSnapshot<SecretValue>> =
            Arc::clone(&concrete) as Arc<dyn ISecretSnapshot<SecretValue>>;
        let auth =
            JwtAuth::from_validation_with_rotating_secret(&validation(), Arc::clone(&snapshot));
        let issuer =
            JwtTokenIssuer::from_rotating_secret(Arc::clone(&snapshot), Duration::from_secs(3600));

        let old = issuer
            .issue(TokenClaims::new("user-1"))
            .await
            .expect("issue old token");
        // The active generation verifies; JwtAuth decodes against the same snapshot.
        let active = DecodingKey::from_secret(snapshot.current().expose().as_bytes());
        assert!(
            decode::<RawClaims>(&old.token, &active, &Validation::new(Algorithm::HS256)).is_ok()
        );
        assert!(auth.decode_hs256(&old.token, &auth.validation).is_ok());

        concrete.set(SecretValue::new("new-secret"));
        let new = issuer
            .issue(TokenClaims::new("user-1"))
            .await
            .expect("issue new token");
        assert!(auth.decode_hs256(&new.token, &auth.validation).is_ok());
        // The old token still verifies against the previous generation in the window.
        let previous = snapshot.previous().expect("previous in window");
        let prev_key = DecodingKey::from_secret(previous.expose().as_bytes());
        assert!(
            decode::<RawClaims>(&old.token, &prev_key, &Validation::new(Algorithm::HS256)).is_ok()
        );
        assert!(auth.decode_hs256(&old.token, &auth.validation).is_ok());

        // A second rotation drops the first generation from the window.
        concrete.set(SecretValue::new("third-secret"));
        assert!(auth.decode_hs256(&old.token, &auth.validation).is_err());
        let fresh = issuer
            .issue(TokenClaims::new("user-1"))
            .await
            .expect("issue fresh token");
        assert!(auth.decode_hs256(&fresh.token, &auth.validation).is_ok());
    }

    #[test]
    fn rotating_hmac_failed_reload_keeps_the_old_secret() {
        let snapshot = Arc::new(SecretSnapshot::new(SecretValue::new("live-secret")));
        let retained =
            snapshot.try_reload(|| Err::<SecretValue, Error>(Error::unavailable("unavailable")));
        assert!(retained.is_err());
        assert_eq!(snapshot.current().expose(), "live-secret");
        assert!(snapshot.previous().is_none());
        assert_eq!(snapshot.metrics_snapshot().retained_total, 1);
    }
}
