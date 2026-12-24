//! R1: the real host endpoint path carries the request extension container
//! from the dynamic authorizer to the dispatch/handler.
//!
//! Exercises the real `StubEndpoint::handle` chain: the endpoint installs the
//! request scope, the registered `IDynamicAuthorizer` writes a typed value,
//! and the dispatch bridge reads back the very same `Arc`. Direct
//! nested-scope, concurrency, spawn and per-message semantics are covered by
//! `crates/core/tests/request_context_r1_test.rs`.

mod test_utils;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use webx_core::action::{JsonResult, Response};
use webx_core::auth::{IClaims, IDynamicAuthorizer};
use webx_core::error::Result as LrwfResult;
use webx_core::http::{IClaimsExt, IHttpContext};
use webx_core::request_context::RequestContext;
use webx_core::route::scan::AuthorizeRule;
use webx_core::routing::IEndpoint;
use webx_host::authz::AuthorizerSet;
use webx_host::endpoint::StubEndpoint;

/// Value the authorizer resolves and the handler bridge reads back.
#[derive(Debug)]
struct Captured {
    label: String,
}

/// Shared slot the plain `fn` dispatch bridge hands the read `Arc` to the
/// test (a fn pointer carries no captured state).
static READ: std::sync::OnceLock<Arc<Mutex<Option<Arc<Captured>>>>> = std::sync::OnceLock::new();

const AUTHENTICATED: &[AuthorizeRule] = &[AuthorizeRule::authenticated()];

struct MockClaims {
    sub: String,
    roles: Vec<String>,
    permissions: Vec<String>,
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

/// Authorizer that resolves a [`Captured`] value and stashes it into the
/// request extension container. Keeps the trait's default
/// `authorize_with_declared_rules` forwarding to `authorize`.
struct ProbeAuthorizer {
    written: Arc<Mutex<Option<Arc<Captured>>>>,
}

#[async_trait::async_trait]
impl IDynamicAuthorizer for ProbeAuthorizer {
    async fn authorize(
        &self,
        _claims: &dyn IClaims,
        _route_pattern: &str,
        _method: &str,
    ) -> LrwfResult<()> {
        let captured = Arc::new(Captured {
            label: "resolved-by-authorizer".into(),
        });
        RequestContext::insert(Arc::clone(&captured));
        *self.written.lock().expect("written slot not poisoned") = Some(captured);
        Ok(())
    }
}

fn probe_dispatch(
    _ctx: &mut dyn IHttpContext,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = LrwfResult<Response>> + Send + '_>> {
    Box::pin(async move {
        let read = RequestContext::get::<Captured>()
            .expect("the dispatch bridge sees the value the authorizer wrote");
        READ.get()
            .expect("read slot set by the test")
            .lock()
            .expect("read slot not poisoned")
            .replace(read);
        Ok(Box::new(JsonResult::new(serde_json::json!({"ok": true}))) as Response)
    })
}

#[tokio::test]
async fn authorizer_value_reaches_handler_on_the_real_endpoint_path() {
    let written = Arc::new(Mutex::new(None));
    let read_slot = Arc::new(Mutex::new(None));
    READ.set(Arc::clone(&read_slot))
        .expect("read slot installed once");

    let authorizer = Arc::new(ProbeAuthorizer {
        written: Arc::clone(&written),
    });
    let endpoint = StubEndpoint {
        method: "GET",
        path: "/probe",
        handler_type: "ProbeRequest",
        dispatch_fn: Some(probe_dispatch),
        // An empty rule list keeps the static gate satisfied (authenticated
        // principal present) and lets the configured authorizer run.
        authorization: AUTHENTICATED,
        authorization_dynamic: false,
        max_body_size: None,
        authorizers: Some(Arc::new(AuthorizerSet::new(vec![authorizer]))),
    };

    let mut ctx = test_utils::TestHttpContext::new("GET", "/probe");
    ctx.set_claims(Box::new(MockClaims {
        sub: "user-1".into(),
        roles: vec![],
        permissions: vec![],
    }));

    endpoint
        .handle(&mut ctx)
        .await
        .expect("endpoint handles the request");

    let wrote = written
        .lock()
        .expect("written lock")
        .take()
        .expect("authorizer wrote a value");
    let read = read_slot
        .lock()
        .expect("read lock")
        .take()
        .expect("handler read a value");
    assert!(
        Arc::ptr_eq(&wrote, &read),
        "the handler reads the very same Arc the authorizer stored"
    );
    assert_eq!(wrote.label, "resolved-by-authorizer");

    // The container dies with the outermost endpoint entry.
    assert!(
        RequestContext::get::<Captured>().is_none(),
        "the extension is gone after the endpoint scope exits"
    );
}
