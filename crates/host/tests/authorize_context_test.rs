//! R2: dynamic authorizers receive a read-only [`AuthorizeContext`] that borrows
//! the request's matched path parameters.
//!
//! Covers:
//! * the authorizer sees the same source map the handler binds from (same
//!   address, raw captured values, no decoding/normalization/copy);
//! * static routes expose an empty parameter map;
//! * pre-2.x authorizers that override only `authorize` or
//!   `authorize_with_declared_rules` keep working through the default forward;
//! * every authorizer in an `AuthorizerSet` shares one context and one map;
//! * a missing/unexpected parameter fails closed (application's decision);
//! * the handler's bound parameters match what the authorizer saw, on both the
//!   `StubEndpoint` guard path and the `DirectRouteTarget` engine path.

mod test_utils;

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::sync::Mutex;

use webx_core::action::{EndpointResult, JsonResult, Response};
use webx_core::auth::{AuthorizeContext, IClaims, IDynamicAuthorizer};
use webx_core::error::{Error, Result as WebxResult};
use webx_core::http::{IClaimsExt, IHttpContext};
use webx_core::route::scan::{AuthorizeRule, DirectResponseEncoderFn};
use webx_core::routing::IEndpoint;
use webx_host::authz::AuthorizerSet;
use webx_host::endpoint::StubEndpoint;

const AUTHENTICATED_RULE: &[AuthorizeRule] = &[AuthorizeRule::authenticated()];

// ── Mock claims ────────────────────────────────────────────────────────────

struct MockClaims {
    sub: String,
    roles: Vec<String>,
    permissions: Vec<String>,
}

impl MockClaims {
    fn any() -> Self {
        Self {
            sub: "user-1".into(),
            roles: Vec::new(),
            permissions: Vec::new(),
        }
    }
}

impl IClaims for MockClaims {
    fn subject(&self) -> &str {
        &self.sub
    }
    fn roles(&self) -> &[String] {
        &self.roles
    }
    fn permissions(&self) -> &[String] {
        &self.permissions
    }
    fn claims(&self) -> &HashMap<String, String> {
        static EMPTY: std::sync::OnceLock<HashMap<String, String>> = std::sync::OnceLock::new();
        EMPTY.get_or_init(HashMap::new)
    }
    fn clone_box(&self) -> Box<dyn IClaims> {
        Box::new(MockClaims {
            sub: self.sub.clone(),
            roles: self.roles.clone(),
            permissions: self.permissions.clone(),
        })
    }
}

// ── Recording authorizer (new-style: reads `AuthorizeContext`) ──────────────

#[derive(Default, Clone)]
struct Recorded {
    params: HashMap<String, String>,
    params_ptr: usize,
    route_pattern: String,
    method: String,
    declared_ptr: usize,
}

#[derive(Default)]
struct RecordingAuthorizer {
    seen: Mutex<Vec<Recorded>>,
}

impl RecordingAuthorizer {
    fn recordings(&self) -> Vec<Recorded> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl IDynamicAuthorizer for RecordingAuthorizer {
    async fn authorize(
        &self,
        _claims: &dyn IClaims,
        _route_pattern: &str,
        _method: &str,
    ) -> WebxResult<()> {
        panic!("the new-style authorizer is reached through `authorize_ctx`");
    }

    async fn authorize_ctx(&self, ctx: &AuthorizeContext<'_>) -> WebxResult<()> {
        self.seen.lock().unwrap().push(Recorded {
            params: ctx.path_params.clone(),
            params_ptr: ctx.path_params as *const _ as usize,
            route_pattern: ctx.route_pattern.to_string(),
            method: ctx.method.to_string(),
            declared_ptr: ctx.declared.as_ptr() as usize,
        });
        Ok(())
    }
}

/// Authorizer that counts and panics on entry: it must never run on the
/// engine's compile-time direct dispatch path.
#[derive(Default)]
struct PanicAuthorizer {
    calls: Arc<AtomicUsize>,
}

impl PanicAuthorizer {
    fn call_count(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }
}

#[async_trait::async_trait]
impl IDynamicAuthorizer for PanicAuthorizer {
    async fn authorize(
        &self,
        _claims: &dyn IClaims,
        _route_pattern: &str,
        _method: &str,
    ) -> WebxResult<()> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        panic!("legacy `authorize` must not run on the direct fast path");
    }

    async fn authorize_ctx(&self, ctx: &AuthorizeContext<'_>) -> WebxResult<()> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        panic!(
            "`authorize_ctx` must not run on the direct fast path: {}",
            ctx.route_pattern
        );
    }
}

// ── Legacy authorizers (pre-context trait shape) ────────────────────────────

/// Overrides only the rule-less `authorize`.
#[derive(Default)]
struct AuthorizeOnly {
    calls: Mutex<Vec<(String, String)>>,
}

#[async_trait::async_trait]
impl IDynamicAuthorizer for AuthorizeOnly {
    async fn authorize(
        &self,
        _claims: &dyn IClaims,
        route_pattern: &str,
        method: &str,
    ) -> WebxResult<()> {
        self.calls
            .lock()
            .unwrap()
            .push((route_pattern.to_string(), method.to_string()));
        Ok(())
    }
}

/// Overrides only the rules-aware entry; must not fall through to `authorize`.
#[derive(Default)]
struct RulesOnly {
    seen: Mutex<Vec<usize>>,
}

#[async_trait::async_trait]
impl IDynamicAuthorizer for RulesOnly {
    async fn authorize(
        &self,
        _claims: &dyn IClaims,
        _route_pattern: &str,
        _method: &str,
    ) -> WebxResult<()> {
        panic!("`authorize` must not run when the rules-aware entry is overridden");
    }

    async fn authorize_with_declared_rules(
        &self,
        _claims: &dyn IClaims,
        _route_pattern: &str,
        _method: &str,
        declared: &'static [AuthorizeRule],
    ) -> WebxResult<()> {
        self.seen.lock().unwrap().push(declared.as_ptr() as usize);
        Ok(())
    }
}

// ── Dispatch stubs ────────────────────────────────────────────────────────

fn mock_dispatch_ok(
    _ctx: &mut dyn IHttpContext,
) -> Pin<Box<dyn std::future::Future<Output = WebxResult<Response>> + Send + '_>> {
    Box::pin(
        async move { Ok(Box::new(JsonResult::new(serde_json::json!({"ok": true}))) as Response) },
    )
}

fn noop_encoder(_: &dyn std::any::Any) -> WebxResult<EndpointResult> {
    Ok(EndpointResult::Empty)
}

fn recording_endpoint(
    authorizer: Arc<RecordingAuthorizer>,
    authorization: &'static [AuthorizeRule],
    path: &'static str,
) -> StubEndpoint {
    StubEndpoint {
        method: "GET",
        path,
        handler_type: "OrdersRequest",
        dispatch_fn: Some(mock_dispatch_ok),
        authorization,
        authorization_dynamic: false,
        max_body_size: None,
        authorizers: Some(Arc::new(AuthorizerSet::new(vec![authorizer]))),
    }
}

fn set_params(ctx: &mut dyn IHttpContext, params: &[(&str, &str)]) {
    *ctx.request_mut().route_params_mut() = params
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
}

// ── Tests ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn authorizer_sees_borrowed_request_path_params() {
    let authorizer = Arc::new(RecordingAuthorizer::default());
    let endpoint = recording_endpoint(
        authorizer.clone(),
        AUTHENTICATED_RULE,
        "/api/orders/{tenant}/{id}",
    );

    let mut ctx = test_utils::TestHttpContext::new("GET", "/api/orders/acme/7");
    *ctx.request_mut().route_pattern_mut() = Some("/api/orders/{tenant}/{id}".into());
    set_params(&mut ctx, &[("tenant", "acme"), ("id", "7")]);
    ctx.set_claims(Box::new(MockClaims::any()));

    endpoint.handle(&mut ctx).await.expect("allowed");

    let recordings = authorizer.recordings();
    assert_eq!(recordings.len(), 1);
    let rec = &recordings[0];
    assert_eq!(
        rec.params,
        HashMap::from([
            ("tenant".to_string(), "acme".to_string()),
            ("id".to_string(), "7".to_string())
        ])
    );
    assert_eq!(rec.route_pattern, "/api/orders/{tenant}/{id}");
    assert_eq!(rec.method, "GET");
    // The context borrows the request map directly: same address, no copy.
    assert_eq!(
        rec.params_ptr,
        ctx.request().route_params() as *const _ as usize,
        "path_params must be the request's own map, not a copy"
    );
    assert_eq!(rec.declared_ptr, AUTHENTICATED_RULE.as_ptr() as usize);
}

#[tokio::test]
async fn authorizer_sees_per_request_param_values_on_one_pattern() {
    let authorizer = Arc::new(RecordingAuthorizer::default());
    let endpoint = recording_endpoint(
        authorizer.clone(),
        AUTHENTICATED_RULE,
        "/api/orders/{tenant}/{id}",
    );

    for (tenant, id) in [("acme", "7"), ("other", "9")] {
        let mut ctx =
            test_utils::TestHttpContext::new("GET", &format!("/api/orders/{tenant}/{id}"));
        *ctx.request_mut().route_pattern_mut() = Some("/api/orders/{tenant}/{id}".into());
        set_params(&mut ctx, &[("tenant", tenant), ("id", id)]);
        ctx.set_claims(Box::new(MockClaims::any()));

        endpoint.handle(&mut ctx).await.expect("allowed");

        let recordings = authorizer.recordings();
        let rec = recordings.last().expect("one recording per request");
        assert_eq!(rec.params.get("tenant").map(String::as_str), Some(tenant));
        assert_eq!(rec.params.get("id").map(String::as_str), Some(id));
        assert_eq!(
            rec.params_ptr,
            ctx.request().route_params() as *const _ as usize
        );
    }

    assert_eq!(authorizer.recordings().len(), 2);
}

#[tokio::test]
async fn static_route_exposes_empty_path_params() {
    let authorizer = Arc::new(RecordingAuthorizer::default());
    let endpoint = recording_endpoint(authorizer.clone(), AUTHENTICATED_RULE, "/health");

    let mut ctx = test_utils::TestHttpContext::new("GET", "/health");
    ctx.set_claims(Box::new(MockClaims::any()));

    endpoint.handle(&mut ctx).await.expect("allowed");

    let recordings = authorizer.recordings();
    assert_eq!(recordings.len(), 1);
    assert!(
        recordings[0].params.is_empty(),
        "a static route captures no path parameters"
    );
}

#[tokio::test]
async fn legacy_authorize_only_implementation_keeps_working() {
    let authorizer = Arc::new(AuthorizeOnly::default());
    let endpoint = StubEndpoint {
        method: "GET",
        path: "/api/orders/{tenant}/{id}",
        handler_type: "OrdersRequest",
        dispatch_fn: Some(mock_dispatch_ok),
        authorization: AUTHENTICATED_RULE,
        authorization_dynamic: false,
        max_body_size: None,
        authorizers: Some(Arc::new(AuthorizerSet::new(vec![authorizer.clone()]))),
    };

    let mut ctx = test_utils::TestHttpContext::new("GET", "/api/orders/acme/7");
    *ctx.request_mut().route_pattern_mut() = Some("/api/orders/{tenant}/{id}".into());
    set_params(&mut ctx, &[("tenant", "acme"), ("id", "7")]);
    ctx.set_claims(Box::new(MockClaims::any()));

    endpoint
        .handle(&mut ctx)
        .await
        .expect("legacy authorizer must still pass");

    let calls = authorizer.calls.lock().unwrap();
    assert_eq!(
        calls.as_slice(),
        &[("/api/orders/{tenant}/{id}".to_string(), "GET".to_string())]
    );
}

#[tokio::test]
async fn legacy_declared_rules_override_reached_through_default_forward() {
    let authorizer = Arc::new(RulesOnly::default());
    let endpoint = StubEndpoint {
        method: "GET",
        path: "/api/orders/{tenant}/{id}",
        handler_type: "OrdersRequest",
        dispatch_fn: Some(mock_dispatch_ok),
        authorization: AUTHENTICATED_RULE,
        authorization_dynamic: false,
        max_body_size: None,
        authorizers: Some(Arc::new(AuthorizerSet::new(vec![authorizer.clone()]))),
    };

    let mut ctx = test_utils::TestHttpContext::new("GET", "/api/orders/acme/7");
    *ctx.request_mut().route_pattern_mut() = Some("/api/orders/{tenant}/{id}".into());
    set_params(&mut ctx, &[("tenant", "acme"), ("id", "7")]);
    ctx.set_claims(Box::new(MockClaims::any()));

    endpoint
        .handle(&mut ctx)
        .await
        .expect("the rules-aware override must be reached via the default forward");

    let seen = authorizer.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0], AUTHENTICATED_RULE.as_ptr() as usize);
}

#[tokio::test]
async fn authorizer_set_shares_one_context_and_path_params() {
    let first = Arc::new(RecordingAuthorizer::default());
    let second = Arc::new(RecordingAuthorizer::default());
    let endpoint = StubEndpoint {
        method: "GET",
        path: "/api/orders/{tenant}/{id}",
        handler_type: "OrdersRequest",
        dispatch_fn: Some(mock_dispatch_ok),
        authorization: AUTHENTICATED_RULE,
        authorization_dynamic: false,
        max_body_size: None,
        authorizers: Some(Arc::new(AuthorizerSet::new(vec![
            first.clone(),
            second.clone(),
        ]))),
    };

    let mut ctx = test_utils::TestHttpContext::new("GET", "/api/orders/acme/7");
    *ctx.request_mut().route_pattern_mut() = Some("/api/orders/{tenant}/{id}".into());
    set_params(&mut ctx, &[("tenant", "acme"), ("id", "7")]);
    ctx.set_claims(Box::new(MockClaims::any()));

    endpoint.handle(&mut ctx).await.expect("allowed");

    let first_rec = first.recordings();
    let second_rec = second.recordings();
    assert_eq!(first_rec.len(), 1);
    assert_eq!(second_rec.len(), 1);
    assert_eq!(first_rec[0].params, second_rec[0].params);
    assert_eq!(first_rec[0].params_ptr, second_rec[0].params_ptr);
    assert_eq!(
        first_rec[0].params_ptr,
        ctx.request().route_params() as *const _ as usize,
        "both authorizers borrow the same request map"
    );
}

/// Route-scope gate: the path's `tenant` must equal the expected tenant. A
/// missing parameter is rejected by the application (fail-closed); the
/// framework does not judge emptiness.
struct TenantGate {
    expected: String,
}

#[async_trait::async_trait]
impl IDynamicAuthorizer for TenantGate {
    async fn authorize(
        &self,
        _claims: &dyn IClaims,
        _route_pattern: &str,
        _method: &str,
    ) -> WebxResult<()> {
        panic!("the new-style authorizer is reached through `authorize_ctx`");
    }

    async fn authorize_ctx(&self, ctx: &AuthorizeContext<'_>) -> WebxResult<()> {
        let tenant = ctx
            .path_params
            .get("tenant")
            .ok_or_else(|| Error::forbidden("missing tenant path parameter".to_string()))?;
        if tenant == &self.expected {
            Ok(())
        } else {
            Err(Error::forbidden(
                "cross-tenant access is not allowed".to_string(),
            ))
        }
    }
}

#[tokio::test]
async fn missing_path_param_fails_closed_and_handler_does_not_run() {
    let authorizer = Arc::new(TenantGate {
        expected: "acme".into(),
    });
    let endpoint = StubEndpoint {
        method: "GET",
        path: "/api/orders/{tenant}/{id}",
        handler_type: "OrdersRequest",
        dispatch_fn: None,
        authorization: AUTHENTICATED_RULE,
        authorization_dynamic: false,
        max_body_size: None,
        authorizers: Some(Arc::new(AuthorizerSet::new(vec![authorizer]))),
    };

    // No `tenant` parameter in the captured route params.
    let mut ctx = test_utils::TestHttpContext::new("GET", "/api/orders/7");
    *ctx.request_mut().route_pattern_mut() = Some("/api/orders/{tenant}/{id}".into());
    set_params(&mut ctx, &[("id", "7")]);
    ctx.set_claims(Box::new(MockClaims::any()));

    let err = endpoint
        .handle(&mut ctx)
        .await
        .expect_err("the missing tenant must fail closed");
    assert_eq!(err.status_code(), 403);
}

#[tokio::test]
async fn matching_tenant_param_passes_the_gate() {
    let authorizer = Arc::new(TenantGate {
        expected: "acme".into(),
    });
    let endpoint = StubEndpoint {
        method: "GET",
        path: "/api/orders/{tenant}/{id}",
        handler_type: "OrdersRequest",
        dispatch_fn: Some(mock_dispatch_ok),
        authorization: AUTHENTICATED_RULE,
        authorization_dynamic: false,
        max_body_size: None,
        authorizers: Some(Arc::new(AuthorizerSet::new(vec![authorizer]))),
    };

    let mut ctx = test_utils::TestHttpContext::new("GET", "/api/orders/acme/7");
    *ctx.request_mut().route_pattern_mut() = Some("/api/orders/{tenant}/{id}".into());
    set_params(&mut ctx, &[("tenant", "acme"), ("id", "7")]);
    ctx.set_claims(Box::new(MockClaims::any()));

    endpoint
        .handle(&mut ctx)
        .await
        .expect("matching tenant passes");
}

// ── Handler-vs-authorizer consistency (stub dispatch path) ─────────────────

thread_local! {
    static STUB_HANDLER_SEEN: Mutex<Option<HashMap<String, String>>> = const { Mutex::new(None) };
}

fn stub_capture_dispatch(
    ctx: &mut dyn IHttpContext,
) -> Pin<Box<dyn std::future::Future<Output = WebxResult<Response>> + Send + '_>> {
    STUB_HANDLER_SEEN.with(|seen| {
        *seen.lock().unwrap() = Some(ctx.request().route_params().clone());
    });
    Box::pin(
        async move { Ok(Box::new(JsonResult::new(serde_json::json!({"ok": true}))) as Response) },
    )
}

#[tokio::test]
async fn handler_sees_same_params_as_authorizer_on_stub_path() {
    let authorizer = Arc::new(RecordingAuthorizer::default());
    let endpoint = StubEndpoint {
        method: "GET",
        path: "/api/orders/{tenant}/{id}",
        handler_type: "OrdersRequest",
        dispatch_fn: Some(stub_capture_dispatch),
        authorization: AUTHENTICATED_RULE,
        authorization_dynamic: false,
        max_body_size: None,
        authorizers: Some(Arc::new(AuthorizerSet::new(vec![authorizer.clone()]))),
    };

    STUB_HANDLER_SEEN.with(|seen| *seen.lock().unwrap() = None);
    let mut ctx = test_utils::TestHttpContext::new("GET", "/api/orders/acme/7");
    *ctx.request_mut().route_pattern_mut() = Some("/api/orders/{tenant}/{id}".into());
    set_params(&mut ctx, &[("tenant", "acme"), ("id", "7")]);
    ctx.set_claims(Box::new(MockClaims::any()));

    endpoint.handle(&mut ctx).await.expect("allowed");

    let recordings = authorizer.recordings();
    let handler_params = STUB_HANDLER_SEEN
        .with(|seen| seen.lock().unwrap().clone())
        .expect("handler ran");
    assert_eq!(recordings[0].params, handler_params);
}

// ── DirectRouteTarget (engine dispatch path) ───────────────────────────────

thread_local! {
    static DIRECT_HANDLER_SEEN: Mutex<Option<HashMap<String, String>>> = const { Mutex::new(None) };
}

fn direct_capture_dispatch(
    ctx: &mut dyn IHttpContext,
    _encoder: DirectResponseEncoderFn,
) -> Pin<Box<dyn std::future::Future<Output = WebxResult<EndpointResult>> + Send + '_>> {
    DIRECT_HANDLER_SEEN.with(|seen| {
        *seen.lock().unwrap() = Some(ctx.request().route_params().clone());
    });
    Box::pin(async move { Ok(EndpointResult::Empty) })
}

#[tokio::test]
async fn direct_route_target_handler_sees_same_params_as_authorizer() {
    use webx_engine::{BodyLimits, EngineContext, RouteTarget};

    let authorizer = Arc::new(RecordingAuthorizer::default());
    let auth = Arc::new(StubEndpoint {
        method: "GET",
        path: "/api/orders/{tenant}/{id}",
        handler_type: "OrdersRequest",
        dispatch_fn: None,
        authorization: AUTHENTICATED_RULE,
        authorization_dynamic: false,
        max_body_size: None,
        authorizers: Some(Arc::new(AuthorizerSet::new(vec![authorizer.clone()]))),
    });
    let target =
        webx_host::endpoint::DirectRouteTarget::new(auth, direct_capture_dispatch, noop_encoder);

    let (parts, _) = http::Request::builder()
        .method("GET")
        .uri("/api/orders/acme/7")
        .body(())
        .expect("test request builds")
        .into_parts();
    let mut ctx = EngineContext::from_parts(
        parts,
        bytes::Bytes::new(),
        Arc::new(BodyLimits::default()),
        None,
        None,
    );
    ctx.set_route(
        Arc::from("/api/orders/{tenant}/{id}"),
        vec![("tenant", "acme".to_string()), ("id", "7".to_string())],
    );
    ctx.set_claims(Box::new(MockClaims::any()));

    DIRECT_HANDLER_SEEN.with(|seen| *seen.lock().unwrap() = None);
    target.handle(&mut ctx).await.expect("allowed");

    let recordings = authorizer.recordings();
    let handler_params = DIRECT_HANDLER_SEEN
        .with(|seen| seen.lock().unwrap().clone())
        .expect("handler ran");
    assert_eq!(recordings[0].params, handler_params);
    assert_eq!(
        recordings[0].params_ptr,
        ctx.request().route_params() as *const _ as usize
    );
}

// ── Raw percent-encoded captured values (same source, no decoding) ────────────

#[tokio::test]
async fn authorizer_and_handler_see_raw_encoded_params_on_stub_path() {
    let authorizer = Arc::new(RecordingAuthorizer::default());
    let endpoint = StubEndpoint {
        method: "GET",
        path: "/api/orders/{tenant}/{id}",
        handler_type: "OrdersRequest",
        dispatch_fn: Some(stub_capture_dispatch),
        authorization: AUTHENTICATED_RULE,
        authorization_dynamic: false,
        max_body_size: None,
        authorizers: Some(Arc::new(AuthorizerSet::new(vec![authorizer.clone()]))),
    };

    STUB_HANDLER_SEEN.with(|seen| *seen.lock().unwrap() = None);
    let mut ctx = test_utils::TestHttpContext::new("GET", "/api/orders/acme/a%20b");
    *ctx.request_mut().route_pattern_mut() = Some("/api/orders/{tenant}/{id}".into());
    set_params(&mut ctx, &[("tenant", "acme"), ("id", "a%20b")]);
    ctx.set_claims(Box::new(MockClaims::any()));

    endpoint.handle(&mut ctx).await.expect("allowed");

    let recordings = authorizer.recordings();
    let rec = &recordings[0];
    assert_eq!(rec.params.get("id").map(String::as_str), Some("a%20b"));
    assert_eq!(
        rec.params_ptr,
        ctx.request().route_params() as *const _ as usize,
        "path_params borrow the request map directly"
    );
    let handler_params = STUB_HANDLER_SEEN
        .with(|seen| seen.lock().unwrap().clone())
        .expect("handler ran");
    assert_eq!(handler_params.get("id").map(String::as_str), Some("a%20b"));
    assert_eq!(rec.params, handler_params);
}

#[tokio::test]
async fn direct_target_authorizer_and_handler_see_raw_encoded_params() {
    use webx_engine::{BodyLimits, EngineContext, RouteTarget};

    let authorizer = Arc::new(RecordingAuthorizer::default());
    let auth = Arc::new(StubEndpoint {
        method: "GET",
        path: "/api/orders/{tenant}/{id}",
        handler_type: "OrdersRequest",
        dispatch_fn: None,
        authorization: AUTHENTICATED_RULE,
        authorization_dynamic: false,
        max_body_size: None,
        authorizers: Some(Arc::new(AuthorizerSet::new(vec![authorizer.clone()]))),
    });
    let target =
        webx_host::endpoint::DirectRouteTarget::new(auth, direct_capture_dispatch, noop_encoder);

    let (parts, _) = http::Request::builder()
        .method("GET")
        .uri("/api/orders/acme/a%20b")
        .body(())
        .expect("test request builds")
        .into_parts();
    let mut ctx = EngineContext::from_parts(
        parts,
        bytes::Bytes::new(),
        Arc::new(BodyLimits::default()),
        None,
        None,
    );
    ctx.set_route(
        Arc::from("/api/orders/{tenant}/{id}"),
        vec![("tenant", "acme".to_string()), ("id", "a%20b".to_string())],
    );
    ctx.set_claims(Box::new(MockClaims::any()));

    DIRECT_HANDLER_SEEN.with(|seen| *seen.lock().unwrap() = None);
    target.handle(&mut ctx).await.expect("allowed");

    let recordings = authorizer.recordings();
    let rec = &recordings[0];
    assert_eq!(rec.params.get("id").map(String::as_str), Some("a%20b"));
    let handler_params = DIRECT_HANDLER_SEEN
        .with(|seen| seen.lock().unwrap().clone())
        .expect("handler ran");
    assert_eq!(handler_params.get("id").map(String::as_str), Some("a%20b"));
    assert_eq!(rec.params, handler_params);
    assert_eq!(
        rec.params_ptr,
        ctx.request().route_params() as *const _ as usize
    );
}

// ── Direct fast path: public routes skip the authorization guard entirely ──

#[tokio::test]
async fn public_route_direct_path_never_calls_the_authorizer() {
    use webx_engine::{BodyLimits, EngineContext, RouteTarget};

    let authorizer = Arc::new(PanicAuthorizer::default());
    let auth = Arc::new(StubEndpoint {
        method: "GET",
        path: "/api/orders/{id}",
        handler_type: "OrdersRequest",
        dispatch_fn: None,
        // Public route: no declared rule, no dynamic gate, no body cap.
        authorization: &[],
        authorization_dynamic: false,
        max_body_size: None,
        authorizers: Some(Arc::new(AuthorizerSet::new(vec![authorizer.clone()]))),
    });
    let target =
        webx_host::endpoint::DirectRouteTarget::new(auth, direct_capture_dispatch, noop_encoder);

    let (parts, _) = http::Request::builder()
        .method("GET")
        .uri("/api/orders/a%20b")
        .body(())
        .expect("test request builds")
        .into_parts();
    let mut ctx = EngineContext::from_parts(
        parts,
        bytes::Bytes::new(),
        Arc::new(BodyLimits::default()),
        None,
        None,
    );
    ctx.set_route(
        Arc::from("/api/orders/{id}"),
        vec![("id", "a%20b".to_string())],
    );
    ctx.set_claims(Box::new(MockClaims::any()));

    let (dispatch, encoder) = target
        .direct()
        .expect("public route selects the compile-time direct fast path");

    // Mirror the engine's `dispatch_target`: direct dispatch skips the guard.
    let result = dispatch(&mut ctx, encoder).await.expect("direct dispatch");
    ctx.write_endpoint_result(result)
        .await
        .expect("write result");

    assert_eq!(
        authorizer.call_count(),
        0,
        "the direct fast path must not invoke the registered authorizer"
    );
}

#[tokio::test]
async fn guarded_routes_do_not_use_the_direct_fast_path() {
    use webx_engine::RouteTarget;

    // Declared authorization rule: the guard must run through `handle`.
    let static_auth = Arc::new(StubEndpoint {
        method: "GET",
        path: "/api/orders/{id}",
        handler_type: "OrdersRequest",
        dispatch_fn: None,
        authorization: AUTHENTICATED_RULE,
        authorization_dynamic: false,
        max_body_size: None,
        authorizers: None,
    });
    let static_target = webx_host::endpoint::DirectRouteTarget::new(
        static_auth,
        direct_capture_dispatch,
        noop_encoder,
    );
    assert!(
        static_target.direct().is_none(),
        "a route with an authorization rule goes through the guarded handle"
    );

    // Dynamic authorization: the guard must run through `handle`.
    let dynamic_auth = Arc::new(StubEndpoint {
        method: "GET",
        path: "/api/orders/{id}",
        handler_type: "OrdersRequest",
        dispatch_fn: None,
        authorization: &[],
        authorization_dynamic: true,
        max_body_size: None,
        authorizers: None,
    });
    let dynamic_target = webx_host::endpoint::DirectRouteTarget::new(
        dynamic_auth,
        direct_capture_dispatch,
        noop_encoder,
    );
    assert!(
        dynamic_target.direct().is_none(),
        "a dynamic-authorization route goes through the guarded handle"
    );
}
