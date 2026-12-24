//! R1: `ControllerEndpoint::handle` establishes the same request context scope
//! as `RequestEndpoint` / `StubEndpoint`: the controller handler runs inside the
//! identity, trace-id and baggage scope, reads the very same identity the
//! authentication middleware attached, and sees the per-request extension
//! container inside the scope.
//!
//! Exercises the real `ControllerEndpoint::handle` chain: the endpoint installs
//! the scope, the controller handler bridge reads back the identity, trace id
//! and a typed extension value, and the container dies when the scope exits.

mod test_utils;

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use webx_core::auth::{IClaims, IdentityUser};
use webx_core::error::Result as WebxResult;
use webx_core::http::{IClaimsExt, IHttpContext, IHttpRequest, IHttpResponse};
use webx_core::request_context::RequestContext;
use webx_core::routing::IEndpoint;
use webx_host::endpoint::ControllerEndpoint;

/// Value the controller handler bridge reads back from the extension container.
#[derive(Debug)]
struct Captured {
    label: String,
}

struct MockClaims {
    sub: String,
    tenant: String,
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
        EMPTY.get_or_init(|| {
            let mut map = HashMap::new();
            map.insert("tenant_id".to_string(), "acme".to_string());
            map
        })
    }

    fn clone_box(&self) -> Box<dyn IClaims> {
        Box::new(MockClaims {
            sub: self.sub.clone(),
            tenant: self.tenant.clone(),
            roles: self.roles.clone(),
            permissions: self.permissions.clone(),
        })
    }
}

/// Test context that carries a fixed trace id, so the endpoint's scope
/// propagation of `trace_id` can be asserted. Delegates the request/response
/// halves to the shared [`test_utils::TestHttpContext`].
struct TraceContext(test_utils::TestHttpContext);

impl IClaimsExt for TraceContext {
    fn set_claims(&mut self, claims: Box<dyn IClaims>) {
        self.0.set_claims(claims);
    }

    fn claims(&self) -> Option<&dyn IClaims> {
        self.0.claims()
    }
}

impl IHttpContext for TraceContext {
    fn request(&self) -> &dyn IHttpRequest {
        self.0.request()
    }

    fn request_mut(&mut self) -> &mut dyn IHttpRequest {
        self.0.request_mut()
    }

    fn response(&self) -> &dyn IHttpResponse {
        self.0.response()
    }

    fn response_mut(&mut self) -> &mut dyn IHttpResponse {
        self.0.response_mut()
    }

    fn trace_id(&self) -> Option<&str> {
        Some("trace-controller-7")
    }
}

/// Shared slot the plain `fn` dispatch bridge hands the read identity to the
/// test (a fn pointer carries no captured state).
static IDENTITY: std::sync::OnceLock<Arc<Mutex<Option<Arc<IdentityUser>>>>> =
    std::sync::OnceLock::new();
static CAPTURED: std::sync::OnceLock<Arc<Mutex<Option<Arc<Captured>>>>> =
    std::sync::OnceLock::new();

fn controller_handler(
    _ctx: &mut dyn IHttpContext,
) -> Pin<Box<dyn std::future::Future<Output = WebxResult<()>> + Send + '_>> {
    Box::pin(async move {
        // The identity handed back twice is the same `Arc` the endpoint built:
        // resolving it again must not allocate a second copy.
        let first = RequestContext::identity().expect("identity must be in scope");
        let second = RequestContext::identity().expect("identity stays in scope");
        assert!(
            Arc::ptr_eq(&first, &second),
            "identity() must hand back the same Arc, not a second copy"
        );
        assert_eq!(first.id, "user-1");
        assert_eq!(first.tenant_id, "acme");

        assert_eq!(
            RequestContext::trace_id().as_deref(),
            Some("trace-controller-7"),
            "the handler reads the endpoint's scoped trace id"
        );

        let captured = Arc::new(Captured {
            label: "controller-handler".into(),
        });
        RequestContext::insert(Arc::clone(&captured));
        let read = RequestContext::get::<Captured>().expect("the extension is in scope");

        IDENTITY
            .get()
            .expect("identity slot set by the test")
            .lock()
            .expect("identity lock")
            .replace(first);
        CAPTURED
            .get()
            .expect("captured slot set by the test")
            .lock()
            .expect("captured lock")
            .replace(read);
        Ok(())
    })
}

#[tokio::test]
async fn controller_handler_sees_request_identity_trace_and_extensions() {
    let identity_slot = Arc::new(Mutex::new(None));
    let captured_slot = Arc::new(Mutex::new(None));
    IDENTITY
        .set(Arc::clone(&identity_slot))
        .expect("identity slot installed once");
    CAPTURED
        .set(Arc::clone(&captured_slot))
        .expect("captured slot installed once");

    let endpoint = ControllerEndpoint::new(controller_handler);

    let mut ctx = TraceContext(test_utils::TestHttpContext::new("GET", "/controller"));
    ctx.set_claims(Box::new(MockClaims {
        sub: "user-1".into(),
        tenant: "acme".into(),
        roles: Vec::new(),
        permissions: Vec::new(),
    }));

    endpoint
        .handle(&mut ctx)
        .await
        .expect("endpoint handles the controller request");

    let identity = identity_slot
        .lock()
        .expect("identity lock")
        .take()
        .expect("handler captured the identity");
    assert_eq!(identity.id, "user-1");
    assert_eq!(identity.tenant_id, "acme");

    let captured = captured_slot
        .lock()
        .expect("captured lock")
        .take()
        .expect("handler read the extension value");
    assert_eq!(captured.label, "controller-handler");

    // The extension container dies with the outermost endpoint entry.
    assert!(
        RequestContext::get::<Captured>().is_none(),
        "the extension is gone after the controller scope exits"
    );
    assert!(
        RequestContext::identity().is_none(),
        "the identity does not outlive the controller scope"
    );
}

#[tokio::test]
async fn anonymous_controller_request_has_no_identity() {
    let endpoint = ControllerEndpoint::new(|_ctx: &mut dyn IHttpContext| {
        Box::pin(async move {
            assert!(RequestContext::identity().is_none());
            assert!(RequestContext::operator_id().is_none());
            Ok(())
        })
    });

    let mut ctx = TraceContext(test_utils::TestHttpContext::new("GET", "/anonymous"));
    endpoint
        .handle(&mut ctx)
        .await
        .expect("endpoint handles the anonymous request");
}
