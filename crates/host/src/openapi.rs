//! OpenAPI document exposure policy (2.13.0).
//!
//! The host mounts `GET /api/openapi.json` (specification) and
//! `GET /api/openapi.html` (built-in API UI) according to [`OpenApiExposure`].
//! Before 2.13.0 both endpoints existed only when the host ran in
//! [`AppMode::Development`]; 2.13.0 keeps that as the default and adds the two
//! deployment choices a host actually needs:
//!
//! * [`OpenApiExposure::Internal`] serves the document in any mode to
//!   authenticated callers only (service tokens included). Anonymous requests
//!   get `401 invalid_token` with a `Bearer` challenge; additional audience /
//!   scope requirements can be layered with
//!   [`HostBuilder::use_route_access`](crate::server::HostBuilder::use_route_access).
//!   Hosts without any authentication configuration fail startup instead of
//!   serving an endpoint nobody can read.
//! * [`OpenApiExposure::Off`] never mounts the endpoints, even in Development.
//!
//! The generator ([`webx_openapi`]) stays a pure function of route metadata;
//! exposure and its authentication gate belong to the host.

use std::sync::Arc;

use webx_core::error::Result;
use webx_core::http::IHttpContext;
use webx_core::mode::AppMode;
use webx_core::routing::IEndpoint;

/// Who may fetch the built-in OpenAPI document endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpenApiExposure {
    /// Default (2.12.0 behaviour): mount both endpoints only when the host runs
    /// in [`AppMode::Development`]. Production does not mount them.
    #[default]
    Development,
    /// Mount in every mode; every request must carry an authenticated
    /// principal. Anonymous requests get `401 invalid_token` + `Bearer`
    /// challenge. Requires authentication to be configured on the host.
    Internal,
    /// Never mount the endpoints, including in Development.
    Off,
}

impl OpenApiExposure {
    /// Stable lower-case label used in startup errors and logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Development => "Development",
            Self::Internal => "Internal",
            Self::Off => "Off",
        }
    }

    /// Whether the host mounts `/api/openapi.json` and `/api/openapi.html`.
    pub fn is_mounted(self, mode: AppMode) -> bool {
        match self {
            Self::Development => mode == AppMode::Development,
            Self::Internal => true,
            Self::Off => false,
        }
    }

    /// Whether mounted requests require an authenticated principal.
    pub fn requires_authentication(self) -> bool {
        matches!(self, Self::Internal)
    }
}

/// Endpoint wrapper that enforces the `Internal` authentication gate in front
/// of a built-in OpenAPI endpoint.
pub(crate) struct OpenApiEndpoint {
    inner: Arc<dyn IEndpoint>,
    require_auth: bool,
}

impl OpenApiEndpoint {
    pub(crate) fn new(inner: Arc<dyn IEndpoint>, require_auth: bool) -> Self {
        Self {
            inner,
            require_auth,
        }
    }
}

#[async_trait::async_trait]
impl IEndpoint for OpenApiEndpoint {
    async fn handle(&self, ctx: &mut dyn IHttpContext) -> Result<()> {
        if self.require_auth && ctx.claims().is_none() {
            crate::resource_access::write_unauthorized(
                ctx,
                "Authentication required to access the OpenAPI document",
            )
            .await;
            return Ok(());
        }
        self.inner.handle(ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_exposure_keeps_development_only_mounting() {
        let exposure = OpenApiExposure::default();
        assert_eq!(exposure, OpenApiExposure::Development);
        assert!(exposure.is_mounted(AppMode::Development));
        assert!(!exposure.is_mounted(AppMode::Production));
        assert!(!exposure.requires_authentication());
    }

    #[test]
    fn internal_exposure_mounts_in_every_mode_and_requires_auth() {
        let exposure = OpenApiExposure::Internal;
        assert!(exposure.is_mounted(AppMode::Development));
        assert!(exposure.is_mounted(AppMode::Production));
        assert!(exposure.requires_authentication());
        assert_eq!(exposure.as_str(), "Internal");
    }

    #[test]
    fn off_exposure_never_mounts() {
        let exposure = OpenApiExposure::Off;
        assert!(!exposure.is_mounted(AppMode::Development));
        assert!(!exposure.is_mounted(AppMode::Production));
        assert!(!exposure.requires_authentication());
    }
}
