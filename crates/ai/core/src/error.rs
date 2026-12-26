//! OpenAI-compatible error envelope and host error writer.
//!
//! OpenAI SDKs expect failures as `{"error":{"message","type","param","code"}}`
//! rather than RFC 9457 `problem+json`. [`OpenAiErrorWriter`] is registered with
//! `HostBuilder::add_error_writer` and takes over for `/v1/` paths (including
//! 404s, where no route pattern exists); every other path keeps the framework's
//! `problem+json` response.

use async_trait::async_trait;
use serde::Serialize;
use std::borrow::Cow;
use std::sync::Arc;
use webx_core::error::{Error, IErrorResponseWriter};
use webx_core::http::IHttpContext;

/// OpenAI-style error envelope.
#[derive(Debug, Clone, Serialize)]
pub struct OpenAiError {
    /// The nested error object.
    pub error: OpenAiErrorBody,
}

/// Body of an OpenAI-style error.
#[derive(Debug, Clone, Serialize)]
pub struct OpenAiErrorBody {
    /// Client-facing message (5xx messages are generic).
    pub message: String,
    /// OpenAI error type, e.g. `invalid_request_error`.
    #[serde(rename = "type")]
    pub kind: Cow<'static, str>,
    /// Offending parameter, when known; omitted from the wire when `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub param: Option<String>,
    /// Stable error code, e.g. `rate_limit_exceeded`.
    pub code: Cow<'static, str>,
}

impl OpenAiError {
    /// Build an envelope from an HTTP status and message.
    pub fn from_status(status: u16, message: impl Into<String>) -> Self {
        let (kind, code) = classification(status);
        Self {
            error: OpenAiErrorBody {
                message: message.into(),
                kind: Cow::Borrowed(kind),
                param: None,
                code: Cow::Borrowed(code),
            },
        }
    }

    /// The OpenAI `insufficient_quota` envelope (budget/dimension exhausted).
    pub fn quota(message: impl Into<String>) -> Self {
        Self {
            error: OpenAiErrorBody {
                message: message.into(),
                kind: Cow::Borrowed("insufficient_quota"),
                param: None,
                code: Cow::Borrowed("insufficient_quota"),
            },
        }
    }

    /// Build an envelope from a framework error, hiding 5xx detail.
    pub fn from_error(status: u16, error: &Error) -> Self {
        let message = if status >= 500 {
            "an unexpected error occurred".to_string()
        } else {
            error
                .public_detail()
                .unwrap_or("request failed")
                .to_string()
        };
        Self::from_status(status, message)
    }

    /// Business-defined envelope: `kind`/`code` may be static literals or owned
    /// strings; `param` is omitted from the wire when `None`.
    pub fn custom(
        kind: impl Into<Cow<'static, str>>,
        code: impl Into<Cow<'static, str>>,
        message: impl Into<String>,
        param: Option<String>,
    ) -> Self {
        Self {
            error: OpenAiErrorBody {
                message: message.into(),
                kind: kind.into(),
                param,
                code: code.into(),
            },
        }
    }
}

/// Business error-classification hook (Strategy): return `Some` to use a
/// business envelope; return `None` to fall back to the built-in mapping.
///
/// The mapper is consulted before [`OpenAiError::from_error`] when a writer was
/// configured with [`OpenAiErrorWriter::with_mapper`].
/// The mapper is shared behind `Arc<dyn IOpenAiErrorMapper>` inside
/// [`OpenAiErrorWriter`]; requiring [`UnwindSafe`](std::panic::UnwindSafe) and
/// [`RefUnwindSafe`](std::panic::RefUnwindSafe) keeps the writer unwind-safe
/// (and therefore usable across `catch_unwind` and any `UnwindSafe` host
/// boundary) despite the trait object.
pub trait IOpenAiErrorMapper:
    Send + Sync + std::panic::UnwindSafe + std::panic::RefUnwindSafe
{
    /// Map a framework error to an OpenAI envelope.
    ///
    /// Return `Some` to render this envelope; `None` lets the built-in status
    /// classification take over.
    fn map_error(&self, status: u16, error: &Error) -> Option<OpenAiError>;
}

/// Map a status to OpenAI's `type`/`code` pair.
fn classification(status: u16) -> (&'static str, &'static str) {
    match status {
        400 => ("invalid_request_error", "invalid_request"),
        401 => ("authentication_error", "invalid_api_key"),
        403 => ("permission_error", "permission_denied"),
        404 => ("not_found_error", "not_found"),
        409 => ("conflict_error", "conflict"),
        413 => ("request_too_large", "request_too_large"),
        415 => ("unsupported_media_type", "unsupported_media_type"),
        429 => ("rate_limit_error", "rate_limit_exceeded"),
        502 => ("server_error", "upstream_error"),
        503 => ("server_error", "service_unavailable"),
        504 => ("server_error", "upstream_timeout"),
        _ => ("server_error", "server_error"),
    }
}

/// Writes OpenAI-style errors for one or more route prefixes.
pub struct OpenAiErrorWriter {
    path_prefixes: Vec<String>,
    mapper: Option<Arc<dyn IOpenAiErrorMapper>>,
}

impl OpenAiErrorWriter {
    /// A writer for `/v1/`.
    pub fn new() -> Self {
        Self {
            path_prefixes: vec!["/v1/".to_string()],
            mapper: None,
        }
    }

    /// Use a single different path prefix (replaces the previous prefix list).
    pub fn with_path_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.path_prefixes = vec![prefix.into()];
        self
    }

    /// Use several path prefixes (replaces the previous prefix list).
    pub fn with_path_prefixes(
        mut self,
        prefixes: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.path_prefixes = prefixes.into_iter().map(Into::into).collect();
        self
    }

    /// Attach a business error mapper; it wins over the built-in mapping.
    pub fn with_mapper(mut self, mapper: Arc<dyn IOpenAiErrorMapper>) -> Self {
        self.mapper = Some(mapper);
        self
    }

    /// Whether `path` belongs to this surface.
    pub fn matches_path(&self, path: &str) -> bool {
        self.path_prefixes
            .iter()
            .any(|prefix| path.starts_with(prefix))
    }
}

impl Default for OpenAiErrorWriter {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl IErrorResponseWriter for OpenAiErrorWriter {
    fn matches(&self, route_pattern: Option<&str>, path: &str, _accept: Option<&str>) -> bool {
        route_pattern
            .map(|pattern| {
                self.path_prefixes
                    .iter()
                    .any(|prefix| pattern.starts_with(prefix))
            })
            .unwrap_or(false)
            || self.matches_path(path)
    }

    async fn write(&self, ctx: &mut dyn IHttpContext, error: &Error) {
        let status = error.status_code();
        let body = self
            .mapper
            .as_ref()
            .and_then(|mapper| mapper.map_error(status, error))
            .unwrap_or_else(|| OpenAiError::from_error(status, error));
        let bytes = serde_json::to_vec(&body).unwrap_or_default();

        ctx.response_mut().set_status(status);
        ctx.response_mut()
            .set_header("content-type", "application/json");
        let _ = ctx.response_mut().write_bytes(bytes).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn error_envelope_has_the_openai_shape() {
        let error = OpenAiError::from_status(429, "slow down");
        let value = serde_json::to_value(error).expect("serializes");
        assert_eq!(value["error"]["message"], "slow down");
        assert_eq!(value["error"]["type"], "rate_limit_error");
        assert_eq!(value["error"]["code"], "rate_limit_exceeded");
        assert!(
            value["error"].get("param").is_none(),
            "an absent param must be omitted, not null"
        );
    }

    #[test]
    fn custom_envelope_keeps_param_when_present_and_omits_it_when_absent() {
        let with_param = OpenAiError::custom(
            "invalid_request_error",
            "invalid_request",
            "model is required",
            Some("model".to_string()),
        );
        let value = serde_json::to_value(&with_param).expect("serializes");
        assert_eq!(value["error"]["param"], json!("model"));
        assert_eq!(value["error"]["type"], "invalid_request_error");
        assert_eq!(value["error"]["code"], "invalid_request");

        let without_param = OpenAiError::custom(
            "invalid_request_error",
            "invalid_request",
            "model is required",
            None,
        );
        let value = serde_json::to_value(&without_param).expect("serializes");
        assert!(value["error"].get("param").is_none());
    }

    #[test]
    fn five_hundreds_do_not_echo_internal_detail() {
        let error =
            OpenAiError::from_error(500, &Error::internal("db password in /var/lib/secret"));
        assert_eq!(error.error.message, "an unexpected error occurred");
        assert_eq!(error.error.kind, "server_error");
        assert!(!error.error.message.contains("secret"));
    }

    #[test]
    fn client_errors_keep_public_detail() {
        let error = OpenAiError::from_error(400, &Error::validation("model is required"));
        assert_eq!(error.error.message, "model is required");
        assert_eq!(error.error.kind, "invalid_request_error");
    }

    #[test]
    fn writer_matches_only_its_prefix() {
        let writer = OpenAiErrorWriter::new();
        assert!(writer.matches_path("/v1/chat/completions"));
        assert!(!writer.matches_path("/api/health"));
        assert!(writer.matches(Some("/v1/models"), "/v1/models", None));
        assert!(writer.matches(None, "/v1/missing", None));
        assert!(!writer.matches(Some("/api/users"), "/api/users", None));
    }

    #[test]
    fn writer_matches_every_configured_prefix() {
        let writer = OpenAiErrorWriter::new()
            .with_path_prefixes(["/v1/", "/anthropic/"])
            .with_path_prefix("/v1/");
        assert!(writer.matches_path("/v1/models"));
        assert!(!writer.matches_path("/anthropic/v1/messages"));

        let multi = OpenAiErrorWriter::new().with_path_prefixes(["/v1/", "/anthropic/"]);
        assert!(multi.matches_path("/v1/models"));
        assert!(multi.matches_path("/anthropic/v1/messages"));
        assert!(!multi.matches_path("/api/health"));
        assert!(multi.matches(Some("/anthropic/messages"), "/anthropic/messages", None));
    }

    #[test]
    fn mapper_wins_over_built_in_mapping() {
        struct FixedMapper;
        impl IOpenAiErrorMapper for FixedMapper {
            fn map_error(&self, status: u16, _error: &Error) -> Option<OpenAiError> {
                Some(OpenAiError::custom(
                    "permission_error",
                    "permission_denied",
                    format!("blocked: {status}"),
                    None,
                ))
            }
        }

        let writer = OpenAiErrorWriter::new().with_mapper(Arc::new(FixedMapper));
        let error = Error::validation("model is required");
        let mapped = writer
            .mapper
            .as_ref()
            .and_then(|mapper| mapper.map_error(400, &error))
            .expect("mapper answers");
        assert_eq!(mapped.error.code, "permission_denied");
        assert_eq!(mapped.error.message, "blocked: 400");

        struct NullMapper;
        impl IOpenAiErrorMapper for NullMapper {
            fn map_error(&self, _status: u16, _error: &Error) -> Option<OpenAiError> {
                None
            }
        }
        let fallback = OpenAiErrorWriter::new().with_mapper(Arc::new(NullMapper));
        let fallback_body = fallback
            .mapper
            .as_ref()
            .and_then(|mapper| mapper.map_error(400, &error))
            .unwrap_or_else(|| OpenAiError::from_error(400, &error));
        assert_eq!(fallback_body.error.code, "invalid_request");
    }

    #[test]
    fn classification_covers_gateway_statuses() {
        let cases = [
            (400, "invalid_request_error", "invalid_request"),
            (401, "authentication_error", "invalid_api_key"),
            (429, "rate_limit_error", "rate_limit_exceeded"),
            (502, "server_error", "upstream_error"),
            (504, "server_error", "upstream_timeout"),
        ];
        for (status, kind, code) in cases {
            let (actual_kind, actual_code) = classification(status);
            assert_eq!(actual_kind, kind);
            assert_eq!(actual_code, code);
        }
        assert_eq!(
            serde_json::to_value(OpenAiError::from_status(404, "x")).unwrap()["error"]["code"],
            json!("not_found")
        );
    }
}
