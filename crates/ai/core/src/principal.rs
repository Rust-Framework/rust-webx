//! Gateway principal projection: authenticated identity → billing/authorization subject.
//!
//! The gateway never hands the raw credential (API key secret, JWT) to the
//! executor or to a provider. The authenticated [`IdentityUser`](webx_core::auth::IdentityUser)
//! is projected onto a [`GatewayPrincipal`] by an [`IGatewayPrincipalResolver`];
//! the default [`IdentityPrincipalResolver`] copies the identity fields verbatim,
//! while a custom resolver can remap the billing key, roles or permissions for a
//! different claims scheme.

use webx_core::auth::IdentityUser;
use webx_core::error::{Error, Result};

/// One billing/authorization principal for a gateway call.
///
/// The principal carries no raw credential: it is the projection of the already
/// authenticated identity onto the fields the executor and authorization
/// decisions read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayPrincipal {
    /// API key id / caller subject — the billing key, never the secret itself.
    pub key_id: String,
    /// Owning tenant. The empty string means "no tenant claim"; use
    /// [`require_tenant`](Self::require_tenant) to reject such a principal.
    pub tenant_id: String,
    /// Roles assigned to the principal.
    pub roles: Vec<String>,
    /// Fine-grained permissions assigned to the principal.
    pub permissions: Vec<String>,
}

impl GatewayPrincipal {
    /// Require a non-empty tenant.
    ///
    /// Returns the framework's `403` error ([`Error::forbidden`]) when the
    /// principal carries no tenant claim, exactly like
    /// [`IdentityUser::require_tenant`](webx_core::auth::IdentityUser::require_tenant):
    /// an authenticated principal without a tenant is a scope problem (403), not
    /// an authentication failure (401), so the client must not retry with the
    /// same valid credentials.
    pub fn require_tenant(&self) -> Result<&str> {
        if self.tenant_id.is_empty() {
            Err(Error::forbidden(
                "the authenticated principal has no tenant claim",
            ))
        } else {
            Ok(&self.tenant_id)
        }
    }

    /// Whether the principal holds `permission`.
    ///
    /// A boolean check only; for a 401/403 decision route the call through the
    /// request authorization pipeline instead.
    pub fn has_permission(&self, permission: &str) -> bool {
        self.permissions
            .iter()
            .any(|assigned| assigned == permission)
    }
}

/// Identity → gateway principal projection strategy.
///
/// The default implementation is [`IdentityPrincipalResolver`]; a custom
/// JWT/claims scheme can replace it with an application-owned resolver.
pub trait IGatewayPrincipalResolver: Send + Sync {
    /// Project the authenticated identity onto a gateway principal.
    ///
    /// Projection failures use the framework error model ([`Error`]), for
    /// example [`Error::forbidden`] when a custom policy requires a claim that
    /// is absent, so the HTTP surface keeps the framework's `401`/`403`
    /// semantics.
    fn resolve(&self, identity: &IdentityUser) -> Result<GatewayPrincipal>;
}

/// Default projection: copies identity fields verbatim.
///
/// `key_id = identity.id`, `tenant_id = identity.tenant_id` (which may be
/// empty; whether that is rejected is the caller's [`require_tenant`] decision),
/// roles/permissions copied as-is. It performs no network call and no store
/// lookup.
pub struct IdentityPrincipalResolver;

impl IGatewayPrincipalResolver for IdentityPrincipalResolver {
    fn resolve(&self, identity: &IdentityUser) -> Result<GatewayPrincipal> {
        Ok(GatewayPrincipal {
            key_id: identity.id.clone(),
            tenant_id: identity.tenant_id.clone(),
            roles: identity.roles.clone(),
            permissions: identity.permissions.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(tenant: &str) -> IdentityUser {
        IdentityUser {
            id: "key-1".into(),
            name: String::new(),
            email: String::new(),
            client_id: String::new(),
            tenant_id: tenant.into(),
            roles: vec!["admin".into()],
            permissions: vec!["chat.write".into()],
        }
    }

    #[test]
    fn default_resolver_copies_identity_fields_verbatim() {
        let principal = IdentityPrincipalResolver
            .resolve(&identity("tenant-1"))
            .expect("resolve");
        assert_eq!(principal.key_id, "key-1");
        assert_eq!(principal.tenant_id, "tenant-1");
        assert_eq!(principal.roles, &["admin"]);
        assert!(principal.has_permission("chat.write"));
        assert!(!principal.has_permission("other"));
    }

    #[test]
    fn require_tenant_rejects_empty_tenant_with_forbidden_status() {
        let principal = IdentityPrincipalResolver
            .resolve(&identity(""))
            .expect("resolve");
        let error = principal
            .require_tenant()
            .expect_err("empty tenant is rejected");
        // Mirrors `IdentityUser::require_tenant`: a scope problem is 403, not 401.
        assert_eq!(error.status_code(), 403);
        assert_eq!(error.code(), "forbidden");
        assert!(!error.retryable());
        assert_eq!(
            error.public_detail(),
            Some("the authenticated principal has no tenant claim")
        );
    }

    #[test]
    fn require_tenant_accepts_a_present_tenant() {
        let principal = IdentityPrincipalResolver
            .resolve(&identity("tenant-1"))
            .expect("resolve");
        assert_eq!(principal.require_tenant().expect("tenant"), "tenant-1");
    }
}
