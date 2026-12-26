//! Composition-point consumer tests for the S5 (UP-AI-06) gateway surface.
//!
//! Each combination point gets at least one end-to-end assertion:
//! - claims policy injected into [`StoreApiKeyValidator`];
//! - principal resolver remapping the billing key into the usage ledger;
//! - default resolver semantics: tenantless chat is rejected (403), public models stay open;
//! - wire options disabling the usage frame and the `[DONE]` sentinel;
//! - custom [`IOpenAiErrorMapper`] rendering the written error envelope.
//!
//! The default-behavior regressions live in `chat_completions_test.rs` and the
//! SSE encoder regressions in `src/sse.rs`; this file holds only the S5
//! opt-in combinations.

use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use jsonwebtoken::{EncodingKey, Header};
use serde::Serialize;
use serde_json::json;
use webx::{AppMode, Error, Host, IApiKeyValidator, IdentityUser};
use webx_ai::{
    hash_secret, Alias, ApiKeyRecord, CanonicalRequest, CanonicalResponse, CanonicalStream,
    ChatProvider, Delta, FinishReason, GatewayExecutor, IApiKeyStore, IGatewayPrincipalResolver,
    IOpenAiErrorMapper, MemoryApiKeyStore, MemoryUsageSink, ModelCatalog, ModelKey, ModelSpec,
    OpenAiError, ProviderCapabilities, ProviderError, RouteStrategy, RouteTarget, StreamEvent,
    Usage,
};
use webx_ai_gateway::{
    AiGatewayOptions, AiGatewayOptionsHostBuilderExt, IApiKeyClaimsPolicy, OpenAiWireOptions,
    StoreApiKeyValidator,
};

const JWT_SECRET: &str = "gateway-surface-jwt-secret-at-least-32-bytes";
const API_KEY_SECRET: &str = "0123456789abcdef";

struct MockProvider;

#[async_trait::async_trait]
impl ChatProvider for MockProvider {
    fn id(&self) -> &str {
        "mock"
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::chat_stream().tools()
    }

    async fn complete(
        &self,
        _request: CanonicalRequest,
    ) -> std::result::Result<CanonicalResponse, ProviderError> {
        Ok(CanonicalResponse {
            id: "chatcmpl-1".into(),
            model: "mock-model".into(),
            message: webx_ai::Message::text(webx_ai::Role::Assistant, "hello"),
            usage: Usage::new(3, 2),
            finish_reason: FinishReason::Stop,
        })
    }

    async fn stream(
        &self,
        _request: CanonicalRequest,
    ) -> std::result::Result<CanonicalStream, ProviderError> {
        Ok(futures_util::stream::iter(vec![
            Ok(StreamEvent::Start {
                id: "chatcmpl-1".into(),
                model: "mock-model".into(),
            }),
            Ok(StreamEvent::Delta(Delta::text("hello"))),
            Ok(StreamEvent::Usage(Usage::new(3, 2))),
            Ok(StreamEvent::Done(FinishReason::Stop)),
        ])
        .boxed())
    }
}

fn build_executor(usage: Option<Arc<MemoryUsageSink>>) -> GatewayExecutor {
    let mut catalog = ModelCatalog::new(1);
    catalog.add_provider(Arc::new(MockProvider));
    let key = ModelKey::new("mock", "mock-model");
    catalog.add_model(
        ModelSpec::new(key.clone()).with_capabilities(ProviderCapabilities::chat_stream().tools()),
    );
    catalog.add_alias(
        "fast",
        Alias::new(RouteStrategy::Fallback, vec![RouteTarget::new(key)]),
    );
    let catalog = Arc::new(catalog);
    let router = Arc::new(webx_ai::CatalogRouter::new(Arc::clone(&catalog)));
    let mut executor = GatewayExecutor::new(catalog, router);
    if let Some(sink) = usage {
        executor = executor.with_usage(sink);
    }
    executor
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .expect("local addr")
        .port()
}

async fn spawn_host_with(options: AiGatewayOptions, usage: Option<Arc<MemoryUsageSink>>) -> String {
    let port = free_port();
    let addr = format!("127.0.0.1:{port}");
    let base = format!("http://{addr}");
    let executor = build_executor(usage);

    let host = Host::builder()
        .mode(AppMode::Development)
        .no_spa()
        .use_authentication()
        .configure(|app| {
            app.options(|options| {
                options.jwt.secret = JWT_SECRET.to_string();
            });
        })
        .add_ai_gateway_with(Arc::new(executor), options)
        .build();

    tokio::spawn(async move {
        let _ = host.run_at(&addr).await;
    });

    for _ in 0..100 {
        if reqwest::get(format!("{base}/health/live")).await.is_ok() {
            return base;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("host did not start");
}

fn token_with_tenant(tenant: Option<&str>) -> String {
    #[derive(Serialize)]
    struct Claims<'a> {
        sub: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        tenant_id: Option<&'a str>,
        exp: usize,
    }

    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs() as usize
        + 3600;
    jsonwebtoken::encode(
        &Header::default(),
        &Claims {
            sub: "key-1".into(),
            tenant_id: tenant,
            exp,
        },
        &EncodingKey::from_secret(JWT_SECRET.as_bytes()),
    )
    .expect("token encodes")
}

fn chat_body() -> serde_json::Value {
    json!({
        "model": "fast",
        "messages": [{ "role": "user", "content": "hi" }]
    })
}

// ---------------------------------------------------------------------------
// Claims policy
// ---------------------------------------------------------------------------

/// A policy that rewrites the subject, tenant and permissions derived from the
/// stored record, dropping the record's roles.
struct RewriteClaimsPolicy;

impl IApiKeyClaimsPolicy for RewriteClaimsPolicy {
    fn claims_for(&self, record: &ApiKeyRecord) -> webx::ApiKeyClaims {
        webx::ApiKeyClaims::new(format!("custom:{}", record.key_id))
            .with_tenant(format!("custom:{}", record.tenant_id))
            .with_permissions(["custom.permission"])
            .with_claim("pepper_id", record.pepper_id.as_str())
    }
}

#[tokio::test]
async fn custom_claims_policy_overrides_subject_tenant_and_permissions() {
    let concrete = Arc::new(MemoryApiKeyStore::new());
    concrete.insert(
        ApiKeyRecord::new(
            "key-1",
            "tenant-1",
            hash_secret(b"pepper-v1", API_KEY_SECRET).to_vec(),
            "v1",
        )
        .with_roles(["admin"])
        .with_permissions(["default.permission"]),
    );
    let store: Arc<dyn IApiKeyStore> = concrete;

    let validator = StoreApiKeyValidator::new(store, "v1", b"pepper-v1".to_vec())
        .with_claims_policy(Arc::new(RewriteClaimsPolicy));

    let claims = validator
        .validate(&format!("sk-key-1-{API_KEY_SECRET}"))
        .await
        .expect("validate")
        .expect("claims");

    assert_eq!(claims.subject(), "custom:key-1");
    assert_eq!(claims.get_tenantid(), Some("custom:tenant-1"));
    assert_eq!(claims.permissions(), &["custom.permission"]);
    // The policy owns the roles projection: the record's default role is dropped.
    assert!(claims.roles().is_empty());
}

// ---------------------------------------------------------------------------
// Principal projection
// ---------------------------------------------------------------------------

/// Remaps the billing key to a `billing:`-prefixed composite id; the tenant and
/// permissions are copied verbatim from the authenticated identity.
struct BillingKeyResolver;

impl IGatewayPrincipalResolver for BillingKeyResolver {
    fn resolve(
        &self,
        identity: &IdentityUser,
    ) -> std::result::Result<webx_ai::GatewayPrincipal, Error> {
        Ok(webx_ai::GatewayPrincipal {
            key_id: format!("billing:{}", identity.id),
            tenant_id: identity.tenant_id.clone(),
            roles: identity.roles.clone(),
            permissions: identity.permissions.clone(),
        })
    }
}

#[tokio::test]
async fn remapping_resolver_records_billing_key_in_usage_event() {
    let sink = Arc::new(MemoryUsageSink::new());
    let options = AiGatewayOptions::default().with_principal_resolver(Arc::new(BillingKeyResolver));
    let base = spawn_host_with(options, Some(Arc::clone(&sink))).await;

    let response = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(token_with_tenant(Some("tenant-1")))
        .json(&chat_body())
        .send()
        .await
        .expect("request succeeds");
    assert_eq!(response.status(), 200);

    let events = sink.snapshot();
    assert_eq!(events.len(), 1, "one usage row per completion");
    let event = &events[0];
    assert_eq!(event.key_id, "billing:key-1");
    assert_eq!(event.tenant_id, "tenant-1");
}

#[tokio::test]
async fn default_resolver_rejects_tenantless_chat_but_lists_models() {
    let options = AiGatewayOptions::default();
    let base = spawn_host_with(options, None).await;
    let client = reqwest::Client::new();

    // The authenticated identity carries no tenant claim: a scope problem (403),
    // not an authentication failure (401), matching `IdentityUser::require_tenant`.
    let chat = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(token_with_tenant(None))
        .json(&chat_body())
        .send()
        .await
        .expect("request succeeds");
    assert_eq!(chat.status(), 403);
    let chat_body: serde_json::Value = chat.json().await.expect("JSON body");
    assert_eq!(chat_body["error"]["code"], "permission_denied");

    // `/v1/models` only projects the principal; it never requires a tenant, so
    // the same token still lists public models.
    let models = client
        .get(format!("{base}/v1/models"))
        .bearer_auth(token_with_tenant(None))
        .send()
        .await
        .expect("request succeeds");
    assert_eq!(models.status(), 200);
}

// ---------------------------------------------------------------------------
// Wire options
// ---------------------------------------------------------------------------

#[tokio::test]
async fn wire_options_disable_usage_frame_and_done_sentinel() {
    let options = AiGatewayOptions::default().with_wire_options(
        OpenAiWireOptions::new()
            .with_usage_frame(false)
            .with_done_sentinel(false),
    );
    let base = spawn_host_with(options, None).await;

    let response = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(token_with_tenant(Some("tenant-1")))
        .json(&json!({
            "model": "fast",
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": true
        }))
        .send()
        .await
        .expect("request succeeds");

    assert_eq!(response.status(), 200);
    let body = response.text().await.expect("SSE body");
    assert!(body.contains("hello"), "{body}");
    assert!(!body.contains("\"usage\""), "{body}");
    assert!(!body.contains("[DONE]"), "{body}");
}

// ---------------------------------------------------------------------------
// Error mapper
// ---------------------------------------------------------------------------

/// Maps every framework error onto a business-owned envelope.
struct FixedMapper;

impl IOpenAiErrorMapper for FixedMapper {
    fn map_error(&self, _status: u16, _error: &Error) -> Option<OpenAiError> {
        Some(OpenAiError::custom(
            "mapped_error",
            "mapped_code",
            "mapped by the business policy",
            None,
        ))
    }
}

#[tokio::test]
async fn custom_error_mapper_overrides_the_written_envelope() {
    let options = AiGatewayOptions::default().with_error_mapper(Arc::new(FixedMapper));
    let base = spawn_host_with(options, None).await;

    // The missing-auth failure is written by the registered error writer; the
    // mapper wins over the built-in 401 classification.
    let response = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .json(&chat_body())
        .send()
        .await
        .expect("request succeeds");

    assert_eq!(response.status(), 401);
    let body: serde_json::Value = response.json().await.expect("JSON body");
    assert_eq!(body["error"]["type"], "mapped_error");
    assert_eq!(body["error"]["code"], "mapped_code");
    assert!(body["error"].get("param").is_none());
}
