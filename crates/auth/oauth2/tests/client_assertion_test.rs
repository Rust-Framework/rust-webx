//! Offline tests for the RFC 7523 `private_key_jwt` (RS256) client assertion.
//!
//! The RSA key pair is generated deterministically in-test; no key material is
//! stored in the repository. The fake implements [`IHttpClient`] and records
//! the token request so the tests assert the wire shape, the assertion claims
//! and the RS256 signature without opening a socket.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use rsa::pkcs8::{EncodePrivateKey, LineEnding};
use rsa::rand_core::{TryCryptoRng, TryRng};
use rsa::sha2::{Digest, Sha256};
use rsa::{Pkcs1v15Sign, PrivateKey, PublicKey};
use serde_json::Value;
use webx_client::testing::ok_response;
use webx_client::{HttpClientError, IHttpClient, OutboundRequest, OutboundResponse};
use webx_core::time::{IClock, TestClock};
use webx_oauth2::{
    ClientCredentialsClient, ClientCredentialsConfig, PrivateKeyJwtConfig, RotatingAssertionKey,
};

const TOKEN_URL: &str = "https://id.example.com/token";
/// Frozen clock start (2023-11-14T22:13:20Z).
const NOW: u64 = 1_700_000_000;

// ---------------------------------------------------------------- test RNG

/// Deterministic SHA-256 counter RNG (test-only; mirrors the payment adapters).
struct TestRng {
    counter: u64,
}

impl TestRng {
    fn new(seed: u64) -> Self {
        Self { counter: seed }
    }
}

impl TryRng for TestRng {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        self.try_next_u64().map(|value| (value >> 32) as u32)
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        let mut bytes = [0u8; 8];
        self.try_fill_bytes(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn try_fill_bytes(&mut self, output: &mut [u8]) -> Result<(), Self::Error> {
        const LABEL: &[u8] = b"webx-oauth2 assertion test rng";
        let mut offset = 0;
        while offset < output.len() {
            let mut block_input = [0u8; 40];
            block_input[..LABEL.len()].copy_from_slice(LABEL);
            block_input[32..].copy_from_slice(&self.counter.to_le_bytes());
            let block = Sha256::digest(block_input);
            let take = (output.len() - offset).min(block.len());
            output[offset..offset + take].copy_from_slice(&block[..take]);
            offset += take;
            self.counter += 1;
        }
        Ok(())
    }
}

impl TryCryptoRng for TestRng {}

struct KeyPair {
    private_pem: String,
    public: PublicKey,
}

fn key_pair() -> KeyPair {
    key_pair_seed(0x5EED_1234)
}

fn key_pair_seed(seed: u64) -> KeyPair {
    let private =
        PrivateKey::new(&mut TestRng::new(seed), 1024).expect("deterministic RSA key generation");
    let public = private.to_public_key();
    let private_pem = private
        .to_pkcs8_pem(LineEnding::LF)
        .expect("PKCS#8 PEM encoding")
        .to_string();
    KeyPair {
        private_pem,
        public,
    }
}

// ---------------------------------------------------------------- test double

#[derive(Clone)]
struct Recorded {
    headers: Vec<(String, String)>,
    body: String,
}

struct FakeHttp {
    scripts: Mutex<VecDeque<&'static str>>,
    requests: Mutex<Vec<Recorded>>,
    count: AtomicUsize,
}

impl FakeHttp {
    fn new(scripts: Vec<&'static str>) -> Self {
        Self {
            scripts: Mutex::new(scripts.into()),
            requests: Mutex::new(Vec::new()),
            count: AtomicUsize::new(0),
        }
    }

    fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().expect("requests lock").clone()
    }

    fn only_request(&self) -> Recorded {
        let mut requests = self.requests();
        assert_eq!(requests.len(), 1, "expected exactly one token request");
        requests.pop().expect("one request")
    }
}

#[async_trait]
impl IHttpClient for FakeHttp {
    fn name(&self) -> &str {
        "scripted"
    }

    async fn execute(&self, request: OutboundRequest) -> Result<OutboundResponse, HttpClientError> {
        self.count.fetch_add(1, Ordering::SeqCst);
        let body = request
            .body_bytes()
            .expect("a token request carries a buffered form body");
        self.requests.lock().expect("requests lock").push(Recorded {
            headers: request.headers().to_vec(),
            body: String::from_utf8_lossy(body).into_owned(),
        });
        let script = self
            .scripts
            .lock()
            .expect("scripts lock")
            .pop_front()
            .expect("a scripted token response");
        Ok(ok_response(script))
    }
}

// -------------------------------------------------------------------- helpers

fn form_pairs(body: &str) -> HashMap<String, String> {
    url::form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect()
}

fn b64url_decode(input: &str) -> Vec<u8> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(input)
        .expect("base64url segment decodes")
}

struct JwtParts {
    header: Value,
    claims: Value,
    signature: Vec<u8>,
    signing_input: String,
}

fn decode_jwt(jwt: &str) -> JwtParts {
    let mut parts = jwt.split('.');
    let header_b64 = parts.next().expect("header segment");
    let claims_b64 = parts.next().expect("claims segment");
    let signature_b64 = parts.next().expect("signature segment");
    assert!(parts.next().is_none(), "a JWT has three segments");
    let header: Value = serde_json::from_slice(&b64url_decode(header_b64)).expect("header JSON");
    let claims: Value = serde_json::from_slice(&b64url_decode(claims_b64)).expect("claims JSON");
    let signature = b64url_decode(signature_b64);
    let signing_input = format!("{header_b64}.{claims_b64}");
    JwtParts {
        header,
        claims,
        signature,
        signing_input,
    }
}

fn bearer_token_body() -> &'static str {
    r#"{"access_token":"tok-1","token_type":"Bearer","expires_in":3600}"#
}

fn build_client(
    key: &KeyPair,
    audience: Option<&str>,
    ttl: Option<Duration>,
    fake: Arc<FakeHttp>,
    clock: Arc<dyn IClock>,
) -> ClientCredentialsClient {
    let mut jwt = PrivateKeyJwtConfig::new(key.private_pem.clone());
    if let Some(audience) = audience {
        jwt = jwt.with_audience(audience);
    }
    if let Some(ttl) = ttl {
        jwt = jwt.with_assertion_ttl(ttl);
    }
    let config = ClientCredentialsConfig::new(TOKEN_URL, "svc-client", "", Vec::<&str>::new())
        .with_private_key_jwt(jwt);
    let http: Arc<dyn IHttpClient> = fake;
    ClientCredentialsClient::new(config, http, clock).expect("client builds")
}

// ---------------------------------------------------------------------- tests

#[tokio::test]
async fn assertion_request_carries_no_secret_and_presents_the_jwt_bearer() {
    let key = key_pair();
    let fake = Arc::new(FakeHttp::new(vec![bearer_token_body()]));
    let clock: Arc<dyn IClock> = Arc::new(TestClock::from_unix(NOW));
    let client = build_client(&key, None, None, Arc::clone(&fake), clock);

    let token = client.token().await.expect("token");
    assert_eq!(token.access_token, "tok-1");

    let recorded = fake.only_request();
    let headers: HashMap<_, _> = recorded.headers.iter().cloned().collect();
    assert!(
        !headers.contains_key("authorization"),
        "assertion mode sends no Basic secret header"
    );
    let form = form_pairs(&recorded.body);
    assert_eq!(
        form.get("client_assertion_type").map(String::as_str),
        Some("urn:ietf:params:oauth:client-assertion-type:jwt-bearer")
    );
    let assertion = form
        .get("client_assertion")
        .expect("client_assertion is present");
    assert!(!form.contains_key("client_secret"), "no secret is posted");
    assert!(
        !form.contains_key("client_id"),
        "the id rides the assertion"
    );

    let decoded = decode_jwt(assertion);
    assert_eq!(decoded.header["alg"], "RS256");
    assert_eq!(decoded.header["typ"], "JWT");
}

#[tokio::test]
async fn assertion_claims_match_rfc_7523_and_signature_verifies() {
    let key = key_pair();
    let fake = Arc::new(FakeHttp::new(vec![bearer_token_body()]));
    let clock: Arc<dyn IClock> = Arc::new(TestClock::from_unix(NOW));
    let client = build_client(&key, None, None, Arc::clone(&fake), clock);

    // Mint the assertion through the client's own token endpoint request.
    let token = client.token().await.expect("token");
    let _ = token;
    let recorded = fake.only_request();
    let form = form_pairs(&recorded.body);
    let assertion = form.get("client_assertion").expect("client_assertion");
    let decoded = decode_jwt(assertion);

    let claims = &decoded.claims;
    assert_eq!(claims["iss"], "svc-client");
    assert_eq!(claims["sub"], "svc-client");
    assert_eq!(
        claims["aud"], TOKEN_URL,
        "audience defaults to the token endpoint"
    );
    assert!(claims["jti"].as_str().is_some_and(|jti| !jti.is_empty()));
    assert_eq!(claims["iat"], NOW);
    assert_eq!(claims["exp"], NOW + 120, "default 120s lifetime");

    // Verify the RS256 signature with the matching public key.
    let digest = Sha256::digest(decoded.signing_input.as_bytes());
    key.public
        .verify(Pkcs1v15Sign::new::<Sha256>(), &digest, &decoded.signature)
        .expect("the assertion signature verifies");

    // A tampered signing input must fail verification.
    let tampered = Sha256::digest(b"not-the-signing-input");
    assert!(key
        .public
        .verify(Pkcs1v15Sign::new::<Sha256>(), &tampered, &decoded.signature)
        .is_err());
}

#[tokio::test]
async fn audience_override_and_lifetime_clamp_are_honored() {
    let key = key_pair();
    let fake = Arc::new(FakeHttp::new(vec![bearer_token_body()]));
    let clock: Arc<dyn IClock> = Arc::new(TestClock::from_unix(NOW));
    let client = build_client(
        &key,
        Some("https://api.example.com"),
        Some(Duration::from_secs(10)), // below the 60s floor
        Arc::clone(&fake),
        clock,
    );

    let _ = client.token().await.expect("token");
    let recorded = fake.only_request();
    let form = form_pairs(&recorded.body);
    let decoded = decode_jwt(form.get("client_assertion").expect("assertion"));

    assert_eq!(decoded.claims["aud"], "https://api.example.com");
    // The 10s request is clamped to the 60s floor, not accepted verbatim.
    assert_eq!(decoded.claims["exp"], NOW + 60);
}

#[tokio::test]
async fn assertions_are_minted_per_request_with_fresh_jti() {
    let key = key_pair();
    let fake = Arc::new(FakeHttp::new(vec![
        bearer_token_body(),
        bearer_token_body(),
    ]));
    let clock: Arc<dyn IClock> = Arc::new(TestClock::from_unix(NOW));
    let client = build_client(&key, None, None, Arc::clone(&fake), clock);

    let _ = client.token().await.expect("first token");
    let _ = client.token().await.expect("second token");
    // The first token is cached, so the second call must not hit the endpoint;
    // invalidate to force a second assertion mint.
    client.invalidate().await;
    let _ = client.token().await.expect("refreshed token");

    assert_eq!(fake.count(), 2, "cache and invalidate behave as before");
    let requests = fake.requests();
    let first = decode_jwt(
        form_pairs(&requests[0].body)
            .get("client_assertion")
            .unwrap(),
    );
    let second = decode_jwt(
        form_pairs(&requests[1].body)
            .get("client_assertion")
            .unwrap(),
    );
    assert_ne!(
        first.claims["jti"], second.claims["jti"],
        "every assertion carries a fresh nonce"
    );
}

#[test]
fn an_invalid_pem_fails_at_construction_and_is_redacted_from_debug() {
    let config = ClientCredentialsConfig::new(TOKEN_URL, "svc-client", "", Vec::<&str>::new())
        .with_private_key_jwt(PrivateKeyJwtConfig::new(
            "-----BEGIN PRIVATE KEY-----\nnot-a-key\n-----END PRIVATE KEY-----",
        ));
    let fake: Arc<dyn IHttpClient> = Arc::new(FakeHttp::new(Vec::new()));
    let clock: Arc<dyn IClock> = Arc::new(TestClock::from_unix(NOW));
    let error = ClientCredentialsClient::new(config, fake, clock)
        .expect_err("a malformed key must fail start-up");
    assert_eq!(error.status_code(), 500);

    let redacted = format!("{:?}", PrivateKeyJwtConfig::new("SECRET-PEM-BODY"));
    assert!(
        !redacted.contains("SECRET-PEM-BODY"),
        "the PEM must be redacted"
    );
    assert!(redacted.contains("<redacted>"));
}

#[tokio::test]
async fn a_pkcs8_pem_key_is_accepted_and_signs() {
    // The generated fixture is PKCS#8; the PKCS#1 parser fallback in
    // [`SigningKey::from_pem`] covers the legacy `BEGIN RSA PRIVATE KEY`
    // layout but is not exercised here: the rsa crate does not expose a
    // PKCS#1 private-key encoder, so a PKCS#1 round-trip fixture is absent.
    let key = key_pair();
    let fake = Arc::new(FakeHttp::new(vec![bearer_token_body()]));
    let clock: Arc<dyn IClock> = Arc::new(TestClock::from_unix(NOW));
    let config = ClientCredentialsConfig::new(TOKEN_URL, "svc-client", "", Vec::<&str>::new())
        .with_private_key_jwt(PrivateKeyJwtConfig::new(key.private_pem.clone()));
    let http: Arc<dyn IHttpClient> = Arc::clone(&fake) as Arc<dyn IHttpClient>;
    let client =
        ClientCredentialsClient::new(config, http, clock).expect("the key parses at construction");

    let _ = client.token().await.expect("token");
    assert_eq!(fake.count(), 1);
}

// ---------------------------------------------------------------- W-13 rotation

#[tokio::test]
async fn rotating_assertion_signs_with_the_latest_key_after_rotation() {
    let old = key_pair();
    let new = key_pair_seed(0xCAFE_9999);
    let jwt = PrivateKeyJwtConfig::new(old.private_pem.clone());
    let keys = Arc::new(RotatingAssertionKey::initial(&jwt).expect("initial key parses"));
    let fake = Arc::new(FakeHttp::new(vec![
        bearer_token_body(),
        bearer_token_body(),
    ]));
    let clock: Arc<dyn IClock> = Arc::new(TestClock::from_unix(NOW));
    let config = ClientCredentialsConfig::new(TOKEN_URL, "svc-client", "", Vec::<&str>::new())
        .with_private_key_jwt(jwt);
    let http: Arc<dyn IHttpClient> = Arc::clone(&fake) as Arc<dyn IHttpClient>;
    let client = ClientCredentialsClient::new_with_rotating_assertion(
        config,
        http,
        clock,
        Arc::clone(&keys),
    )
    .expect("rotating-assertion client builds");

    client.token().await.expect("first token");
    let first = decode_jwt(
        form_pairs(&fake.requests()[0].body)
            .get("client_assertion")
            .expect("assertion"),
    );
    let digest = Sha256::digest(first.signing_input.as_bytes());
    old.public
        .verify(Pkcs1v15Sign::new::<Sha256>(), &digest, &first.signature)
        .expect("the old assertion verifies with the old key");
    assert!(
        new.public
            .verify(Pkcs1v15Sign::new::<Sha256>(), &digest, &first.signature)
            .is_err(),
        "the old assertion must not verify against the future key"
    );

    // A malformed rotated key retains the active generation and counts retention.
    let bad = keys.rotate_pem("-----BEGIN PRIVATE KEY-----\nnot-a-key\n-----END PRIVATE KEY-----");
    assert!(bad.is_err(), "a bad PEM must fail the rotation");
    assert_eq!(keys.metrics().retained_total, 1);

    // A good rotation: invalidate, then the next assertion signs with the new key.
    keys.rotate_pem(&new.private_pem)
        .expect("rotate to the new key");
    client.invalidate().await;
    client.token().await.expect("refreshed token");
    let second = decode_jwt(
        form_pairs(&fake.requests()[1].body)
            .get("client_assertion")
            .expect("assertion"),
    );
    let digest2 = Sha256::digest(second.signing_input.as_bytes());
    new.public
        .verify(Pkcs1v15Sign::new::<Sha256>(), &digest2, &second.signature)
        .expect("the new assertion verifies with the new key");
    assert!(
        old.public
            .verify(Pkcs1v15Sign::new::<Sha256>(), &digest2, &second.signature)
            .is_err(),
        "the new assertion must not verify against the retired key"
    );
    assert_eq!(keys.metrics().rotated_total, 1);
}
