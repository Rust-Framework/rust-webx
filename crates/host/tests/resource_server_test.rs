//! W-04 — resource-server route policies: required audiences (any-of) and
//! required scopes (all-of), RFC 6750 failure semantics, and the additive
//! deployment-mode audience enforcement entry.
//!
//! Routes with no declared policy keep their exact previous behaviour.

mod test_utils;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use webx_core::auth::{IAuthenticationScheme, IClaims};
use webx_core::error::Result;
use webx_core::http::IClaimsExt;
use webx_core::middleware::IMiddleware;
use webx_host::auth::AuthenticationMiddleware;
use webx_host::resource_access::{
    enforce_audiences_for_mode, DeploymentMode as AccessDeploymentMode, RouteAccessPolicy,
};

/// Fixed claims returned by a test scheme; scopes/audiences are overridable so
/// the gate can be evaluated without signing a real JWT.
#[derive(Debug, Clone)]
struct TestClaims {
    subject: String,
    roles: Vec<String>,
    permissions: Vec<String>,
    scopes: Vec<String>,
    audiences: Vec<String>,
}

impl TestClaims {
    fn new(subject: &str, scopes: &[&str], audiences: &[&str]) -> Self {
        Self {
            subject: subject.to_string(),
            roles: Vec::new(),
            permissions: Vec::new(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            audiences: audiences.iter().map(|s| s.to_string()).collect(),
        }
    }
}

impl IClaims for TestClaims {
    fn subject(&self) -> &str {
        &self.subject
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
        Box::new(self.clone())
    }

    fn scopes(&self) -> &[String] {
        &self.scopes
    }

    fn audiences(&self) -> &[String] {
        &self.audiences
    }
}

/// A scheme that matches one header and returns fixed claims.
struct StaticScheme {
    name: &'static str,
    claims: TestClaims,
}

#[async_trait]
impl IAuthenticationScheme for StaticScheme {
    fn name(&self) -> &'static str {
        self.name
    }

    fn matches(&self, ctx: &dyn webx_core::http::IHttpContext) -> bool {
        ctx.request().header(self.name).is_some()
    }

    async fn authenticate(
        &self,
        _ctx: &mut dyn webx_core::http::IHttpContext,
    ) -> Result<Option<Box<dyn IClaims>>> {
        Ok(Some(Box::new(self.claims.clone())))
    }
}

fn middleware(policies: Vec<(&str, RouteAccessPolicy)>) -> AuthenticationMiddleware {
    AuthenticationMiddleware::new(vec![Arc::new(StaticScheme {
        name: "x-test",
        claims: TestClaims::new("user-1", &["orders.read", "orders.write"], &["api-a"]),
    })])
    .with_access_policies(
        policies
            .into_iter()
            .map(|(prefix, policy)| (prefix.to_string(), policy))
            .collect(),
    )
}

fn context(path: &str, authenticated: bool) -> test_utils::TestHttpContext {
    let mut ctx = test_utils::TestHttpContext::new("GET", path);
    if authenticated {
        ctx = ctx.with_header("x-test", "1");
    }
    ctx
}

#[tokio::test]
async fn anonymous_on_a_protected_route_gets_401_invalid_token() {
    let middleware = middleware(vec![(
        "/admin",
        RouteAccessPolicy::new().with_audiences(["admin-api"]),
    )]);
    let mut ctx = context("/admin/orders", false);

    let flow = middleware.invoke(&mut ctx).await.expect("invoke");
    assert!(matches!(flow, std::ops::ControlFlow::Break(())));
    let (status, headers, _) = ctx.into_response_parts();
    assert_eq!(status, 401);
    let challenge = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("www-authenticate"))
        .expect("a Bearer challenge is required");
    assert!(challenge.1.contains("invalid_token"));
}

#[tokio::test]
async fn authenticated_but_wrong_audience_gets_403_insufficient_scope() {
    let middleware = middleware(vec![(
        "/admin",
        RouteAccessPolicy::new().with_audiences(["admin-api"]),
    )]);
    let mut ctx = context("/admin/orders", true);

    let flow = middleware.invoke(&mut ctx).await.expect("invoke");
    assert!(matches!(flow, std::ops::ControlFlow::Break(())));
    let (status, headers, _) = ctx.into_response_parts();
    assert_eq!(status, 403);
    let challenge = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("www-authenticate"))
        .expect("a Bearer challenge is required");
    assert!(challenge.1.contains("insufficient_scope"));
}

#[tokio::test]
async fn matching_audience_and_scopes_continue() {
    let policy = RouteAccessPolicy::new()
        .with_audiences(["api-a"])
        .with_scopes(["orders.read", "orders.write"]);
    let middleware = middleware(vec![("/admin", policy)]);
    let mut ctx = context("/admin/orders", true);

    let flow = middleware.invoke(&mut ctx).await.expect("invoke");
    assert!(matches!(flow, std::ops::ControlFlow::Continue(())));
    assert_eq!(ctx.claims().expect("claims").subject(), "user-1");
}

#[tokio::test]
async fn scopes_are_all_of_a_partial_match_is_forbidden() {
    let policy = RouteAccessPolicy::new().with_scopes(["orders.read", "orders.write"]);
    let scheme = Arc::new(StaticScheme {
        name: "x-test",
        claims: TestClaims::new("user-1", &["orders.read"], &["api-a"]),
    });
    let middleware = AuthenticationMiddleware::new(vec![scheme])
        .with_access_policies(vec![("/admin".to_string(), policy)]);
    let mut ctx = context("/admin", true);

    let flow = middleware.invoke(&mut ctx).await.expect("invoke");
    assert!(matches!(flow, std::ops::ControlFlow::Break(())));
    let (status, _, _) = ctx.into_response_parts();
    assert_eq!(status, 403);
}

#[tokio::test]
async fn audiences_are_any_of_array_and_single_value() {
    // Token audience list: ["api-a", "api-b"].
    let scheme = Arc::new(StaticScheme {
        name: "x-test",
        claims: TestClaims::new("user-1", &[], &["api-a", "api-b"]),
    });
    let middleware = AuthenticationMiddleware::new(vec![scheme]).with_access_policies(vec![
        (
            "/docs".to_string(),
            RouteAccessPolicy::new().with_audiences(["api-b"]),
        ),
        (
            "/secret".to_string(),
            RouteAccessPolicy::new().with_audiences(["api-c"]),
        ),
    ]);

    // `/docs` matches any declared audience → allow.
    let mut docs = context("/docs", true);
    let flow = middleware.invoke(&mut docs).await.expect("invoke");
    assert!(matches!(flow, std::ops::ControlFlow::Continue(())));

    // `/secret` matches none → 403.
    let mut secret = context("/secret", true);
    let flow = middleware.invoke(&mut secret).await.expect("invoke");
    assert!(matches!(flow, std::ops::ControlFlow::Break(())));
    let (status, _, _) = secret.into_response_parts();
    assert_eq!(status, 403);
}

#[tokio::test]
async fn unmatched_path_keeps_the_previous_behaviour() {
    let middleware = middleware(vec![(
        "/admin",
        RouteAccessPolicy::new().with_audiences(["admin-api"]),
    )]);
    // No policy on `/public`: an anonymous request must continue exactly as before.
    let mut ctx = context("/public", false);

    let flow = middleware.invoke(&mut ctx).await.expect("invoke");
    assert!(matches!(flow, std::ops::ControlFlow::Continue(())));
    assert!(ctx.claims().is_none());
}

#[test]
fn distributed_mode_requires_a_trusted_audience_list() {
    // Standalone keeps the existing default: no extra requirement.
    assert!(enforce_audiences_for_mode(AccessDeploymentMode::Standalone, &[]).is_ok());

    // Distributed (multi-replica) without an audience list fails closed at start-up.
    let err = enforce_audiences_for_mode(AccessDeploymentMode::Distributed, &[])
        .expect_err("distributed without an audience must fail");
    assert!(err.status_code() == 500, "got {err:?}");

    // A configured trusted audience list satisfies the requirement.
    assert!(
        enforce_audiences_for_mode(AccessDeploymentMode::Distributed, &["api-a".to_string()])
            .is_ok()
    );

    // W-12's DeploymentMode maps standalone to standalone and both distributed
    // modes to the audience-enforcing variant.
    assert_eq!(
        AccessDeploymentMode::from(webx_core::config::DeploymentMode::Standalone),
        AccessDeploymentMode::Standalone
    );
    assert_eq!(
        AccessDeploymentMode::from(webx_core::config::DeploymentMode::Distributed),
        AccessDeploymentMode::Distributed
    );
    assert_eq!(
        AccessDeploymentMode::from(webx_core::config::DeploymentMode::Kubernetes),
        AccessDeploymentMode::Distributed
    );
}

/// W-04 × W-12 wiring: the host build validation reads `Deployment.Mode` and
/// the effective `JwtValidation` audiences. Distributed without audiences
/// fails closed at start-up, and a configured audience passes the audience
/// gate (the next distributed startup guard is the shared-adapter probe).
#[tokio::test]
async fn distributed_deployment_requires_jwt_audiences_at_host_build() {
    use webx_core::mode::AppMode;
    use webx_host::auth_jwt::JwtValidation;
    use webx_host::server::Host;

    let missing = Host::builder()
        .mode(AppMode::Development)
        .no_spa()
        .use_authentication()
        .use_jwt_validation(JwtValidation::builder().build().expect("validation"))
        .configure(|app| {
            app.options(|o| {
                o.deployment.mode = webx_core::config::DeploymentMode::Distributed;
                o.deployment.multi_replica = true;
            });
        })
        .try_build()
        .err()
        .expect("distributed deployment without trusted audiences must fail")
        .to_string();
    assert!(
        missing.contains("Jwt.Audience") || missing.contains("trusted audience"),
        "expected the W-04 audience violation, got: {missing}"
    );

    let with_audience = Host::builder()
        .mode(AppMode::Development)
        .no_spa()
        .use_authentication()
        .use_jwt_validation(
            JwtValidation::builder()
                .require_audience("api-a")
                .build()
                .expect("validation"),
        )
        .configure(|app| {
            app.options(|o| {
                o.deployment.mode = webx_core::config::DeploymentMode::Distributed;
                o.deployment.multi_replica = true;
            });
        })
        .try_build()
        .err()
        .expect("distributed deployment still needs shared adapters")
        .to_string();
    assert!(
        !with_audience.contains("trusted audience"),
        "configured audience must pass the W-04 gate, got: {with_audience}"
    );
    assert!(
        with_audience.contains("rate limiter") || with_audience.contains("shared"),
        "expected the W-12 shared-adapter probe next, got: {with_audience}"
    );
}
