//! Resource-server route access policy (W-04).
//!
//! A route (or route group) may declare the audiences and OAuth scopes an
//! authenticated principal must carry. This is additive: routes with no policy
//! keep their exact previous behaviour.
//!
//! # RFC 6750 failure semantics
//!
//! * No authenticated principal on a protected route → `401` with
//!   `error="invalid_token"` and a `Bearer` challenge.
//! * Authenticated but missing a required scope or audience → `403` with
//!   `error="insufficient_scope"` and a `Bearer` challenge listing the scopes
//!   still required.
//!
//! # Scope / audience matching
//!
//! * **Scopes are all-of:** every declared required scope must be present in
//!   the token's scope list. A partial match is denied.
//! * **Audiences are any-of:** the token's audience list must contain at least
//!   one declared required audience.
//!
//! Both comparisons are exact, case-sensitive string matches (scope/audience
//! values are opaque identifiers).

use std::collections::HashMap;

use webx_core::auth::IClaims;
use webx_core::error::{Error, Result};
use webx_core::http::IHttpContext;
use webx_core::problem::ProblemDetails;

use crate::problem_response::{build_problem, problem_to_bytes, AUTH_REALM};

/// Required audiences and scopes for one route (or route-group prefix).
///
/// An empty list means "no requirement on that dimension". A route policy with
/// both lists empty is a no-op and never rejects a request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RouteAccessPolicy {
    /// Audiences the token must target (any-of).
    pub required_audiences: Vec<String>,
    /// Scopes the token must carry (all-of).
    pub required_scopes: Vec<String>,
}

impl RouteAccessPolicy {
    /// An empty policy (no audience or scope requirement).
    pub fn new() -> Self {
        Self::default()
    }

    /// Declare required audiences (any-of).
    pub fn with_audiences<I, S>(mut self, audiences: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.required_audiences = audiences.into_iter().map(Into::into).collect();
        self
    }

    /// Declare required scopes (all-of).
    pub fn with_scopes<I, S>(mut self, scopes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.required_scopes = scopes.into_iter().map(Into::into).collect();
        self
    }

    /// Whether the policy declares any requirement at all.
    pub fn is_empty(&self) -> bool {
        self.required_audiences.is_empty() && self.required_scopes.is_empty()
    }
}

/// Outcome of evaluating a route policy against an authenticated principal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessVerdict {
    /// The principal satisfies the policy (or the policy is empty).
    Allow,
    /// No authenticated principal was present on a protected route.
    Unauthorized,
    /// Authenticated but missing scopes and/or audiences.
    Forbidden {
        /// Scopes still required (all-of unmatched).
        missing_scopes: Vec<String>,
        /// Audiences still required (any-of unmatched).
        missing_audiences: Vec<String>,
    },
}

impl AccessVerdict {
    /// Whether the request may proceed.
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allow)
    }
}

/// Match a registered prefix against a request path.
///
/// A prefix matches the exact path or any child path one segment deep, mirroring
/// the existing scheme route policies: `/mtls` matches `/mtls/resource` but not
/// `/mtlsx`.
pub fn prefix_matches(prefix: &str, path: &str) -> bool {
    let prefix = prefix.trim_end_matches('/');
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Evaluate `policy` against the request's claims.
///
/// `claims` is `None` when the request is anonymous.
pub fn evaluate(policy: &RouteAccessPolicy, claims: Option<&dyn IClaims>) -> AccessVerdict {
    if policy.is_empty() {
        return AccessVerdict::Allow;
    }
    let Some(claims) = claims else {
        return AccessVerdict::Unauthorized;
    };

    let token_scopes = claims.scopes();
    let missing_scopes: Vec<String> = policy
        .required_scopes
        .iter()
        .filter(|scope| !token_scopes.iter().any(|have| have == *scope))
        .cloned()
        .collect();

    // Audiences are any-of: a single matching audience satisfies the policy.
    // Only when nothing matches do we report the whole required list as missing.
    let token_audiences = claims.audiences();
    let audience_ok = token_audiences.iter().any(|have| {
        policy
            .required_audiences
            .iter()
            .any(|required| required == have)
    });
    let missing_audiences: Vec<String> = if audience_ok {
        Vec::new()
    } else {
        policy.required_audiences.clone()
    };

    if missing_scopes.is_empty() && missing_audiences.is_empty() {
        AccessVerdict::Allow
    } else {
        AccessVerdict::Forbidden {
            missing_scopes,
            missing_audiences,
        }
    }
}

/// Write the RFC 6750 `401 invalid_token` response with a `Bearer` challenge.
pub async fn write_unauthorized(ctx: &mut dyn IHttpContext, detail: &str) {
    let problem = build_problem(401, detail);
    let challenge = format!("Bearer realm=\"{AUTH_REALM}\", error=\"invalid_token\"");
    ctx.response_mut().set_status(problem.status);
    ctx.response_mut()
        .set_header("content-type", "application/problem+json");
    ctx.response_mut()
        .set_header("www-authenticate", &challenge);
    let _ = ctx
        .response_mut()
        .write_bytes(problem_to_bytes(&problem))
        .await;
}

/// Write the RFC 6750 `403 insufficient_scope` response with a `Bearer`
/// challenge listing the scopes still required.
pub async fn write_insufficient_scope(
    ctx: &mut dyn IHttpContext,
    missing_scopes: &[String],
    missing_audiences: &[String],
) {
    let mut extensions = HashMap::new();
    if !missing_scopes.is_empty() {
        extensions.insert(
            "required_scopes".to_string(),
            serde_json::json!(missing_scopes),
        );
    }
    if !missing_audiences.is_empty() {
        extensions.insert(
            "required_audiences".to_string(),
            serde_json::json!(missing_audiences),
        );
    }

    let mut problem: ProblemDetails =
        build_problem(403, "Forbidden: insufficient scope or audience");
    if !extensions.is_empty() {
        problem.extensions = Some(extensions);
    }

    let scope_list = missing_scopes.join(" ");
    let challenge = format!(
        "Bearer realm=\"{AUTH_REALM}\", error=\"insufficient_scope\"{}",
        if scope_list.is_empty() {
            String::new()
        } else {
            format!(", scope=\"{scope_list}\"")
        }
    );
    ctx.response_mut().set_status(problem.status);
    ctx.response_mut()
        .set_header("content-type", "application/problem+json");
    ctx.response_mut()
        .set_header("www-authenticate", &challenge);
    let _ = ctx
        .response_mut()
        .write_bytes(problem_to_bytes(&problem))
        .await;
}

// ---------------------------------------------------------------------------
// Deployment-mode audience enforcement (additive entry; W-12 wires the mode).
// ---------------------------------------------------------------------------

/// Deployment execution mode for audience enforcement.
///
/// Maps from the framework's [`webx_core::config::DeploymentMode`] (W-12):
/// `Standalone` keeps the historical posture; `Distributed` and `Kubernetes`
/// both require a trusted audience list so the resource server can tell which
/// audience a token targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeploymentMode {
    /// Single-process deployment: the existing default audience posture holds.
    Standalone,
    /// Multi-replica / distributed deployment: a trusted audience list is
    /// required so the resource server can tell which audience a token targets.
    Distributed,
}

impl From<webx_core::config::DeploymentMode> for DeploymentMode {
    fn from(mode: webx_core::config::DeploymentMode) -> Self {
        match mode {
            webx_core::config::DeploymentMode::Standalone => Self::Standalone,
            webx_core::config::DeploymentMode::Distributed
            | webx_core::config::DeploymentMode::Kubernetes => Self::Distributed,
            // `DeploymentMode` is `#[non_exhaustive]`: future modes default to
            // the stricter distributed posture (fail-closed).
            _ => Self::Distributed,
        }
    }
}

/// Fail-closed audience enforcement for a deployment mode.
///
/// * [`DeploymentMode::Standalone`]: no extra requirement (existing default).
/// * [`DeploymentMode::Distributed`]: the JWT validation must declare at least
///   one trusted audience; otherwise startup fails with a typed configuration
///   error. A token with an unknown audience cannot be safely accepted in a
///   multi-replica deployment.
pub fn enforce_audiences_for_mode(
    mode: DeploymentMode,
    required_audiences: &[String],
) -> Result<()> {
    match mode {
        DeploymentMode::Standalone => Ok(()),
        DeploymentMode::Distributed => {
            if required_audiences.is_empty() {
                Err(Error::di(
                    "distributed (multi-replica) deployment requires Jwt.Audience or Jwt.Audiences: \
                     a resource server without a trusted audience list cannot validate token audiences"
                        .to_string(),
                ))
            } else {
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth_jwt::JwtClaims;

    #[test]
    fn empty_policy_allows_anonymous_and_authenticated() {
        let policy = RouteAccessPolicy::new();
        assert!(policy.is_empty());
        assert!(evaluate(&policy, None).is_allowed());
        let claims = JwtClaims::for_test("user-1", &[], &[]);
        assert!(evaluate(&policy, Some(&claims)).is_allowed());
    }

    #[test]
    fn scopes_are_all_of_and_audiences_any_of() {
        let policy = RouteAccessPolicy::new()
            .with_scopes(["orders.read", "orders.write"])
            .with_audiences(["api-a", "api-b"]);

        // Missing one scope → forbidden.
        let partial = JwtClaims::for_test("user-1", &["orders.read"], &["api-a"]);
        let verdict = evaluate(&policy, Some(&partial));
        match verdict {
            AccessVerdict::Forbidden { missing_scopes, .. } => {
                assert_eq!(missing_scopes, vec!["orders.write"]);
            }
            other => panic!("expected forbidden, got {other:?}"),
        }

        // All scopes, one audience → allow.
        let decoded = JwtClaims::for_test("user-1", &["orders.read", "orders.write"], &["api-b"]);
        assert!(evaluate(&policy, Some(&decoded)).is_allowed());
    }

    #[test]
    fn audience_mismatch_is_forbidden_not_unauthorized() {
        let policy = RouteAccessPolicy::new().with_audiences(["api-a"]);
        let claims = JwtClaims::for_test("user-1", &[], &["api-other"]);
        match evaluate(&policy, Some(&claims)) {
            AccessVerdict::Forbidden {
                missing_audiences, ..
            } => assert_eq!(missing_audiences, vec!["api-a"]),
            other => panic!("expected forbidden, got {other:?}"),
        }
    }

    #[test]
    fn anonymous_on_protected_route_is_unauthorized() {
        let policy = RouteAccessPolicy::new().with_audiences(["api-a"]);
        assert_eq!(evaluate(&policy, None), AccessVerdict::Unauthorized);
    }

    #[test]
    fn prefix_matches_children_not_similar_strings() {
        assert!(prefix_matches("/mtls", "/mtls"));
        assert!(prefix_matches("/mtls", "/mtls/resource"));
        assert!(!prefix_matches("/mtls", "/mtlsx"));
        assert!(!prefix_matches("/mtls", "/other/mtls"));
    }

    #[test]
    fn distributed_mode_requires_an_audience() {
        assert!(enforce_audiences_for_mode(DeploymentMode::Standalone, &[]).is_ok());
        let err = enforce_audiences_for_mode(DeploymentMode::Distributed, &[])
            .expect_err("distributed mode without an audience must fail closed");
        assert_eq!(err.status_code(), 500);
        assert!(
            enforce_audiences_for_mode(DeploymentMode::Distributed, &["api-a".to_string()]).is_ok()
        );
    }
}
