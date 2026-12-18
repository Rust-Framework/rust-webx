//! Outbound service-token attachment and `401 invalid_token` refresh retry.
//!
//! [`ServiceTokenHttpClient`] wraps any [`IHttpClient`] so every outgoing
//! request carries `Authorization: Bearer <token>` obtained through the
//! [`IClientCredentials`] port. The port is the composition seam: the client
//! crate depends on the core abstraction, not on the OAuth2 implementation,
//! so no dependency cycle forms.
//!
//! Failures are fail-closed: when a token cannot be minted the request is never
//! sent, and the wrapper returns a non-retryable [`HttpClientError`].
//!
//! A single forced refresh is allowed when the resource server answers `401`
//! with `error="invalid_token"`:
//!
//! * only for [`Idempotency::Safe`] / [`Idempotency::Key`] requests (the
//!   `Unsafe` gate and single-use streaming bodies are never retried);
//! * only once — a second 401 after the refresh is returned as-is;
//! * only for the `invalid_token` signal — other 401s are passed through;
//! * concurrent 401s share the credentials implementation's single-flight, so
//!   the token endpoint is hit once, not per request.
//!
//! The bearer token itself is never logged or rendered by `Debug`.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use webx_core::error::Error;
use webx_core::security::IClientCredentials;

use crate::client::{IHttpClient, OutboundRequest, OutboundResponse, ResponseStream};
use crate::error::HttpClientError;

/// Upper bound of a 401 error body inspected for a problem+json `error`/`code`.
const ERROR_BODY_LIMIT: usize = 64 * 1024;

/// Wraps an [`IHttpClient`] and attaches a machine bearer token to every
/// outgoing request.
///
/// Layering (outermost first): `ServiceTokenHttpClient` →
/// [`PolicyHttpClient`](crate::PolicyHttpClient) → transport. The token wrapper
/// owns the 401 refresh-retry; the policy layer owns connect/timeout/429/5xx
/// retries and never retries a 401, so the two mechanisms cannot amplify each
/// other.
pub struct ServiceTokenHttpClient {
    inner: Arc<dyn IHttpClient>,
    credentials: Arc<dyn IClientCredentials>,
    scopes: Vec<String>,
}

impl fmt::Debug for ServiceTokenHttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceTokenHttpClient")
            .field("inner", &self.inner.name())
            .field("scopes", &self.scopes)
            .finish_non_exhaustive()
    }
}

impl ServiceTokenHttpClient {
    /// Wrap `inner`; tokens are minted through `credentials`.
    ///
    /// The credentials port is held as an `Arc<dyn …>` so a shared cached,
    /// single-flight client can be attached to several named clients.
    pub fn new(inner: Arc<dyn IHttpClient>, credentials: Arc<dyn IClientCredentials>) -> Self {
        Self {
            inner,
            credentials,
            scopes: Vec::new(),
        }
    }

    /// Pin the requested scopes for every request sent through this wrapper.
    ///
    /// An empty set (the default) forwards an empty scope slice, which asks the
    /// credentials implementation for its configured/default scope set.
    pub fn with_scopes<I, S>(mut self, scopes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.scopes = scopes.into_iter().map(Into::into).collect();
        self
    }

    /// The wrapped client's registry name.
    pub fn name(&self) -> &str {
        self.inner.name()
    }
}

#[async_trait]
impl IHttpClient for ServiceTokenHttpClient {
    fn name(&self) -> &str {
        self.name()
    }

    async fn execute(&self, request: OutboundRequest) -> Result<OutboundResponse, HttpClientError> {
        self.execute_authenticated(request)
            .await
            .map_err(token_error)
    }
}

impl ServiceTokenHttpClient {
    /// Authenticated send that returns the core [`Error`] classification.
    ///
    /// Prefer this when the wrapper is injected as the concrete type; the
    /// [`IHttpClient`] boundary maps it to a fixed, non-retryable
    /// [`HttpClientError`].
    pub async fn execute_authenticated(
        &self,
        mut request: OutboundRequest,
    ) -> Result<OutboundResponse, Error> {
        let scopes: Vec<&str> = self.scopes.iter().map(String::as_str).collect();
        let token = self.credentials.token(&scopes).await?;
        // A buffered copy is kept as the retry template. A single-use streaming
        // body has none; the refresh gate below excludes streaming requests.
        let template = request.clone_with_body();
        request.set_header(
            "authorization".to_string(),
            format!("Bearer {}", token.access_token),
        );
        let mut response = self.inner.execute(request).await.map_err(transport_error)?;

        // Single forced refresh: only the explicit invalid_token signal, only
        // for retryable idempotency classes, only once per request.
        if response.status == 401 {
            let (invalid_token, inspected) = detect_invalid_token(response).await?;
            response = inspected;
            let replayable = template
                .as_ref()
                .is_some_and(|template| template.idempotency_class().allows_retry());
            if invalid_token && replayable {
                // Drop the rejected token; the next `token` call re-fetches.
                // Concurrent 401s join the credentials implementation's
                // single-flight, so the token endpoint is called once.
                self.credentials.invalidate().await;
                let fresh = self.credentials.token(&scopes).await?;
                let mut retry = template.expect("buffered template for a replayable request");
                retry.set_header(
                    "authorization".to_string(),
                    format!("Bearer {}", fresh.access_token),
                );
                response = self.inner.execute(retry).await.map_err(transport_error)?;
            }
        }
        Ok(response)
    }
}

/// Detect an `invalid_token` signal from a 401 response.
///
/// Returns `(is_invalid_token, response)`. When the body had to be inspected
/// it is collected and buffered back onto the response so the caller can still
/// read it.
async fn detect_invalid_token(
    response: OutboundResponse,
) -> Result<(bool, OutboundResponse), Error> {
    if www_authenticate_invalid_token(&response) {
        return Ok((true, response));
    }
    let body = response
        .body
        .collect(ERROR_BODY_LIMIT)
        .await
        .unwrap_or_default();
    let invalid = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .or_else(|| value.get("code"))
                .and_then(|code| code.as_str())
                .map(|code| code.eq_ignore_ascii_case("invalid_token"))
        })
        .unwrap_or(false);
    let buffered = OutboundResponse {
        status: response.status,
        version: response.version,
        headers: response.headers,
        body: ResponseStream::from_bytes(body),
    };
    Ok((invalid, buffered))
}

/// Parse `WWW-Authenticate: Bearer …, error="invalid_token"`.
fn www_authenticate_invalid_token(response: &OutboundResponse) -> bool {
    response
        .headers
        .get("www-authenticate")
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value.split(',').any(|param| {
                let Some((name, raw)) = param.split_once('=') else {
                    return false;
                };
                let name = name.trim().to_ascii_lowercase();
                let raw = raw.trim().trim_matches('"').to_ascii_lowercase();
                name == "error" && raw == "invalid_token"
            })
        })
        .unwrap_or(false)
}

/// Map a credentials failure to a fixed, non-retryable wire error.
///
/// The core [`Error`] keeps operator detail; the [`HttpClientError`] variant
/// exposes no secret material and is not treated as a transient connect/timeout
/// failure, so the policy layer does not retry against a failing token endpoint.
fn token_error(error: Error) -> HttpClientError {
    let public = error.public_detail().unwrap_or("service token unavailable");
    HttpClientError::Protocol(public.to_string())
}

/// Map a transport failure to a core unavailable error (no secret detail).
fn transport_error(error: HttpClientError) -> Error {
    match error {
        HttpClientError::Timeout(_) => Error::unavailable("the service request timed out"),
        HttpClientError::Connect(_) => Error::unavailable("the service endpoint is unreachable"),
        HttpClientError::Body(_) => {
            Error::unavailable("the service response body could not be read")
        }
        _ => Error::unavailable("the service request could not be completed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn www_authenticate_recognizes_invalid_token() {
        let response = OutboundResponse::from_bytes(
            401,
            vec![(
                "www-authenticate".to_string(),
                "Bearer realm=\"https://idp\", error=\"invalid_token\"".to_string(),
            )],
            Vec::<u8>::new(),
        )
        .expect("response builds");
        assert!(www_authenticate_invalid_token(&response));
    }

    #[test]
    fn www_authenticate_ignores_other_errors() {
        let response = OutboundResponse::from_bytes(
            401,
            vec![(
                "www-authenticate".to_string(),
                "Bearer error=\"insufficient_scope\"".to_string(),
            )],
            Vec::<u8>::new(),
        )
        .expect("response builds");
        assert!(!www_authenticate_invalid_token(&response));
    }

    #[test]
    fn bearer_header_replaces_an_existing_value() {
        let request = OutboundRequest::get("/orders").header("authorization", "Bearer stale");
        let mut attached = request.clone_with_body().expect("buffered test request");
        attached.set_header(
            "authorization".to_string(),
            "Bearer fresh-token".to_string(),
        );
        let values: Vec<&str> = attached
            .headers()
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            .map(|(_, value)| value.as_str())
            .collect();
        assert_eq!(values, vec!["Bearer fresh-token"]);
    }
}
