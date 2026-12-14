//! WeChat Mini Program `code2session` client.
//!
//! `wx.login()` returns a short-lived temporary `code`; the Mini Program
//! server exchanges it at `sns/jscode2session` for the stable `openid`
//! (and optionally `unionid`). This is not an OAuth 2.0 authorization-code
//! flow: there is no browser, redirect, `state` or PKCE, so it deliberately
//! does not go through [`OAuth2Client`](crate::OAuth2Client).
//!
//! Security contract (implemented once here, not in every application):
//!
//! * `session_key` is **never declared** in the response struct. `serde` drops
//!   the unknown member during deserialization, so the symmetric key never
//!   reaches any value, `Debug` output, error, log or storage.
//! * The `secret` lives only in the query string of the single outbound
//!   request. `Debug` redacts it, and failure paths never format the URL,
//!   `HttpClientError` or upstream JSON into an error or log record.
//! * The upstream `errmsg` is never returned to callers or logged; only
//!   `errcode` is logged at `debug` for operators.
//! * Configuration is validated at construction (appid/secret, endpoint and
//!   timeout). A missing credential or insecure endpoint is a startup error.
//!   An intentionally unconfigured deployment uses
//!   [`WechatMiniClient::disabled`], which fails closed with `503` without
//!   building an HTTP client or making a request.
//! * Account resolution, binding, tenant selection and session issuance remain
//!   application policy; this client only returns [`MiniIdentity`].
//!
//! [`ERROR_INVALID_CODE`] is an adapter-owned problem code: `invalid_code`
//! with HTTP `401` and `retryable = false`. It is exported here rather than
//! added to the generic `webx_core::error_codes` registry; see
//! `docs/design/error-codes.md` §4 and `docs/design/wechat.md`.

use std::fmt;
use std::time::Duration;

use serde::Deserialize;
use url::{Host, Url};
use webx_client::{HttpClient, HttpClientError, HttpClientOptions, IHttpClient, OutboundRequest};
use webx_core::error::{Error, ErrorKind, Result};

/// Default WeChat `jscode2session` endpoint.
pub const DEFAULT_CODE2SESSION_URL: &str = "https://api.weixin.qq.com/sns/jscode2session";

/// Default outbound timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Hard ceiling for one outbound `code2session` call.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(30);

/// Stable problem code for a rejected code or a failed exchange.
///
/// HTTP status `401`, not retryable: the application must not retry the same
/// one-time `wx.login()` code.
pub const ERROR_INVALID_CODE: &str = "invalid_code";

/// Upper bound for the JSON response body.
const MAX_BODY_BYTES: usize = 16 * 1024;

/// WeChat Mini Program credentials and endpoint configuration.
///
/// `Debug` redacts `secret`. The fields are public for explicit construction,
/// but invalid combinations are rejected by [`WechatMiniClient::new`]:
///
/// * both `appid` and `secret` set to non-empty values → configured client;
/// * either half missing/blank → startup error;
/// * an intentionally unconfigured deployment uses [`WechatMiniClient::disabled`];
/// * endpoint must be `https://`, or loopback `http://` with
///   [`allow_private_networks`](Self::allow_private_networks) enabled.
#[derive(Clone)]
pub struct WechatMiniConfig {
    pub appid: String,
    pub secret: String,
    pub code2session_url: String,
    pub allow_private_networks: bool,
    pub timeout: Duration,
}

impl fmt::Debug for WechatMiniConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WechatMiniConfig")
            .field("appid", &self.appid)
            .field("secret", &"<redacted>")
            .field(
                "code2session_url",
                &sanitized_endpoint(&self.code2session_url),
            )
            .field("allow_private_networks", &self.allow_private_networks)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl WechatMiniConfig {
    /// Build a configuration for one Mini Program.
    ///
    /// Both `appid` and `secret` must be non-empty when passed to
    /// [`WechatMiniClient::new`]; use [`WechatMiniClient::disabled`] for an
    /// explicitly unconfigured deployment.
    pub fn new(appid: impl Into<String>, secret: impl Into<String>) -> Self {
        Self {
            appid: appid.into(),
            secret: secret.into(),
            code2session_url: DEFAULT_CODE2SESSION_URL.to_string(),
            allow_private_networks: false,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Override the `code2session` endpoint (tests or a self-hosted gateway).
    ///
    /// A non-`https` endpoint is accepted only for loopback addresses when
    /// [`allow_private_networks`](Self::allow_private_networks) is enabled.
    pub fn with_endpoint(mut self, url: impl Into<String>) -> Self {
        self.code2session_url = url.into();
        self
    }

    /// Allow loopback `http://` endpoints and private/link-local destinations.
    ///
    /// Keep this disabled in production. The framework HTTP client still
    /// applies its SSRF guard with the same setting.
    pub fn allow_private_networks(mut self, allow: bool) -> Self {
        self.allow_private_networks = allow;
        self
    }

    /// Set the per-request timeout. [`WechatMiniClient::new`] caps it at
    /// [`MAX_TIMEOUT`] and rejects zero.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Whether both halves of the credential are present.
    pub fn is_configured(&self) -> bool {
        !self.appid.trim().is_empty() && !self.secret.trim().is_empty()
    }
}

/// Stable identity returned by `code2session`.
///
/// It deliberately has no `session_key` field and never carries the raw
/// upstream response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MiniIdentity {
    /// App-scoped stable subject.
    pub openid: String,
    /// Cross-application subject, when the Mini Program is bound to an Open
    /// Platform account.
    pub unionid: Option<String>,
}

/// WeChat Mini Program `code2session` client.
///
/// Holds the framework HTTP client (pooling, timeouts and SSRF guard) and is
/// intended to be registered once as `Arc<WechatMiniClient>` in the host's
/// composition root. It performs no persistence and applies no account policy.
pub struct WechatMiniClient {
    config: WechatMiniConfig,
    endpoint: Option<Url>,
    http: Option<HttpClient>,
}

impl fmt::Debug for WechatMiniClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WechatMiniClient")
            .field("configured", &self.is_configured())
            .field("config", &self.config)
            .finish()
    }
}

impl WechatMiniClient {
    /// Validate the configuration and build the client.
    ///
    /// Fails closed at startup for a zero timeout, a malformed or insecure
    /// endpoint, and any missing credential half. Surrounding whitespace on
    /// credentials and the endpoint is ignored. For an intentionally
    /// unconfigured deployment use [`Self::disabled`].
    pub fn new(mut config: WechatMiniConfig) -> Result<Self> {
        config.appid = config.appid.trim().to_string();
        config.secret = config.secret.trim().to_string();
        config.code2session_url = config.code2session_url.trim().to_string();
        if config.timeout.is_zero() {
            return Err(Error::di(
                "WeChat mini program timeout must be greater than zero",
            ));
        }
        if config.timeout > MAX_TIMEOUT {
            config.timeout = MAX_TIMEOUT;
        }
        if !config.is_configured() {
            return Err(Error::di(
                "WeChat mini program appid and secret must both be non-empty; \
                 use WechatMiniClient::disabled() for an explicitly unconfigured client",
            ));
        }
        let endpoint = validated_endpoint(&config)?;

        let mut options = HttpClientOptions::new(config.code2session_url.clone());
        options.connect_timeout = Duration::from_secs(3).min(config.timeout);
        options.request_timeout = Some(config.timeout);
        options.read_timeout = Some(config.timeout);
        options.allow_private_networks = config.allow_private_networks;
        let http = HttpClient::new("wechat-mini", options)
            .map_err(|_| Error::di("WeChat mini program HTTP client could not be initialized"))?;

        Ok(Self {
            config,
            endpoint: Some(endpoint),
            http: Some(http),
        })
    }

    /// Explicitly unconfigured client: every call fails closed with `503`.
    ///
    /// No HTTP client is built, so no request can ever leave the process for
    /// this state. This is the supported way to keep a Mini Program login
    /// endpoint mounted while credentials are not deployed.
    pub fn disabled() -> Self {
        Self {
            config: WechatMiniConfig::new(String::new(), String::new()),
            endpoint: None,
            http: None,
        }
    }

    /// Whether this client is configured (both credential halves present).
    pub fn is_configured(&self) -> bool {
        self.http.is_some()
    }

    /// Exchange one `wx.login()` code for the stable Mini Program identity.
    ///
    /// * disabled client → `503 service_unavailable`, no network request;
    /// * blank code → `400 validation_failed`, no network request;
    /// * rejected code (`errcode != 0`), network/upstream failure, non-2xx,
    ///   invalid JSON or missing `openid` → `401 invalid_code` with a fixed
    ///   client-safe detail; upstream `errmsg` is never echoed;
    /// * success → [`MiniIdentity`] (`session_key` was dropped at parse time).
    ///
    /// The code is single-use on WeChat's side; this method never retries.
    pub async fn code2session(&self, code: &str) -> Result<MiniIdentity> {
        let (Some(http), Some(endpoint)) = (self.http.as_ref(), self.endpoint.as_ref()) else {
            return Err(Error::unavailable(
                "WeChat mini program sign-in is not configured",
            ));
        };
        let code = code.trim();
        if code.is_empty() {
            return Err(Error::validation(
                "WeChat mini program login code must not be empty",
            ));
        }

        let url = code2session_url(endpoint, &self.config, code);
        let response = http
            .execute(OutboundRequest::get(&url).header("accept", "application/json"))
            .await
            .map_err(|error| {
                tracing::debug!(
                    kind = http_error_kind(&error),
                    "wechat mini program code2session transport failed"
                );
                invalid_code_error("WeChat mini program sign-in failed")
            })?;
        if !(200..300).contains(&response.status) {
            tracing::debug!(
                status = response.status,
                "wechat mini program code2session returned non-2xx"
            );
            return Err(invalid_code_error("WeChat mini program sign-in failed"));
        }

        let payload = response
            .body
            .json::<Code2SessionResponse>(MAX_BODY_BYTES)
            .await
            .map_err(|_| {
                tracing::debug!("wechat mini program code2session response is not readable");
                invalid_code_error("WeChat mini program sign-in failed")
            })?;
        if payload.errcode != 0 {
            tracing::debug!(
                errcode = payload.errcode,
                "wechat mini program code2session rejected the code"
            );
            return Err(invalid_code_error(
                "The WeChat mini program login code is invalid or expired",
            ));
        }
        if payload.openid.trim().is_empty() {
            return Err(invalid_code_error("WeChat mini program sign-in failed"));
        }

        Ok(MiniIdentity {
            openid: payload.openid,
            unionid: payload.unionid.filter(|value| !value.trim().is_empty()),
        })
    }
}

/// Compose the absolute `code2session` URL.
///
/// All four query values are RFC 3986 percent-encoded with the unreserved set
/// (`ALPHA / DIGIT / "-" / "." / "_" / "~"`). An existing query on the
/// configured endpoint is preserved.
fn code2session_url(endpoint: &Url, config: &WechatMiniConfig, code: &str) -> String {
    let mut url = endpoint.clone();
    let mut query = String::new();
    if let Some(existing) = url.query() {
        query.push_str(existing);
        if !existing.is_empty() && !existing.ends_with('&') {
            query.push('&');
        }
    }
    query.push_str("appid=");
    push_encoded(&mut query, &config.appid);
    query.push_str("&secret=");
    push_encoded(&mut query, &config.secret);
    query.push_str("&js_code=");
    push_encoded(&mut query, code);
    query.push_str("&grant_type=");
    push_encoded(&mut query, "authorization_code");
    url.set_query(Some(&query));
    url.to_string()
}

/// Wire shape of `jscode2session`.
///
/// `session_key` and `errmsg` are intentionally absent: serde drops unknown
/// members at parse time, so neither the symmetric key nor the upstream text
/// can reach application state, errors or logs.
#[derive(Deserialize)]
struct Code2SessionResponse {
    #[serde(default)]
    openid: String,
    #[serde(default)]
    unionid: Option<String>,
    #[serde(default)]
    errcode: i32,
}

fn validated_endpoint(config: &WechatMiniConfig) -> Result<Url> {
    let url = Url::parse(&config.code2session_url)
        .map_err(|_| Error::di("WeChat mini program code2session endpoint is not a valid URL"))?;
    if url.fragment().is_some() {
        return Err(Error::di(
            "WeChat mini program code2session endpoint must not include a fragment",
        ));
    }
    let loopback = {
        let host = url.host().ok_or_else(|| {
            Error::di("WeChat mini program code2session endpoint must include a host")
        })?;
        is_loopback(&host)
    };
    match url.scheme() {
        "https" => Ok(url),
        "http" if config.allow_private_networks && loopback => Ok(url),
        "http" => Err(Error::di(
            "WeChat mini program code2session endpoint must use https://; http:// is allowed \
             only for loopback endpoints with allow_private_networks enabled",
        )),
        _ => Err(Error::di(
            "WeChat mini program code2session endpoint must use https://",
        )),
    }
}

fn is_loopback(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(name) => name.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    }
}

/// Debug-safe endpoint: hide userinfo, query and fragment so a custom gateway
/// URL cannot leak credentials through `Debug`.
fn sanitized_endpoint(raw: &str) -> String {
    let Ok(mut url) = Url::parse(raw) else {
        return "<invalid>".to_string();
    };
    if !url.username().is_empty() {
        let _ = url.set_username("");
    }
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

/// RFC 3986 query-component encoding for opaque ASCII values.
fn push_encoded(out: &mut String, value: &str) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            _ => {
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
}

fn invalid_code_error(detail: &'static str) -> Error {
    Error::new(ErrorKind::Unauthorized, ERROR_INVALID_CODE).with_detail(detail)
}

/// Static classification only; `HttpClientError` display text can contain the
/// request URL (including `secret`) and must never be logged or returned.
fn http_error_kind(error: &HttpClientError) -> &'static str {
    match error {
        HttpClientError::InvalidRequest(_) => "invalid_request",
        HttpClientError::InvalidUrl(_) => "invalid_url",
        HttpClientError::Connect(_) => "connect",
        HttpClientError::Timeout(_) => "timeout",
        HttpClientError::Protocol(_) => "protocol",
        HttpClientError::BlockedAddress(_) => "blocked_address",
        HttpClientError::Body(_) => "body",
        HttpClientError::BodyTooLarge { .. } => "body_too_large",
        HttpClientError::UnknownClient(_) => "unknown_client",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_secret() {
        let secret = "SECRET-SENTINEL";
        let config = WechatMiniConfig::new("wx-appid", secret).with_endpoint(
            "https://user:URL-PASSWORD-SENTINEL@api.example.com/sns/jscode2session?token=URL-TOKEN-SENTINEL",
        );
        let config_debug = format!("{config:?}");
        assert!(!config_debug.contains(secret));
        assert!(!config_debug.contains("URL-PASSWORD-SENTINEL"));
        assert!(!config_debug.contains("URL-TOKEN-SENTINEL"));
        assert!(!config_debug.contains("user:"));
        assert!(config_debug.contains("<redacted>"));

        let client = WechatMiniClient::new(config).expect("client");
        let client_debug = format!("{client:?}");
        assert!(!client_debug.contains(secret));
        assert!(client_debug.contains("<redacted>"));
    }

    #[test]
    fn query_values_are_rfc3986_encoded_and_existing_query_is_preserved() {
        let client = WechatMiniClient::new(
            WechatMiniConfig::new("wx&1", "s=cret")
                .with_endpoint("https://api.example.com/sns/jscode2session?foo=bar"),
        )
        .expect("client");
        let url = code2session_url(
            client.endpoint.as_ref().expect("enabled endpoint"),
            &client.config,
            "code 1&2=+",
        );
        assert!(url.starts_with("https://api.example.com/sns/jscode2session?foo=bar&"));
        assert!(url.contains("appid=wx%261"), "{url}");
        assert!(url.contains("secret=s%3Dcret"), "{url}");
        assert!(url.contains("js_code=code%201%262%3D%2B"), "{url}");
        assert!(url.contains("grant_type=authorization_code"), "{url}");
    }

    #[test]
    fn timeout_is_capped_and_zero_is_rejected() {
        let client = WechatMiniClient::new(
            WechatMiniConfig::new("appid", "secret").with_timeout(Duration::from_secs(90)),
        )
        .expect("client");
        assert_eq!(client.config.timeout, MAX_TIMEOUT);

        let error = WechatMiniClient::new(
            WechatMiniConfig::new("appid", "secret").with_timeout(Duration::ZERO),
        )
        .expect_err("zero timeout");
        assert_eq!(error.code(), "dependency_injection");
    }

    #[test]
    fn endpoint_requires_https_or_explicit_loopback_http() {
        let config =
            |endpoint: &str| WechatMiniConfig::new("appid", "secret").with_endpoint(endpoint);
        assert!(
            WechatMiniClient::new(config("https://api.example.com/sns/jscode2session")).is_ok()
        );
        assert!(WechatMiniClient::new(config("http://127.0.0.1:9000/sns/jscode2session")).is_err());
        assert!(WechatMiniClient::new(
            config("http://127.0.0.1:9000/sns/jscode2session").allow_private_networks(true)
        )
        .is_ok());
        assert!(WechatMiniClient::new(
            config("http://[::1]:9000/sns/jscode2session").allow_private_networks(true)
        )
        .is_ok());
        assert!(WechatMiniClient::new(
            config("http://example.com/sns/jscode2session").allow_private_networks(true)
        )
        .is_err());
        assert!(WechatMiniClient::new(config("ftp://api.example.com/sns/jscode2session")).is_err());
        assert!(WechatMiniClient::new(config("not a url")).is_err());
        assert!(WechatMiniClient::new(config(
            "https://api.example.com/sns/jscode2session#fragment"
        ))
        .is_err());
    }

    #[test]
    fn half_configured_and_disabled_states() {
        let disabled = WechatMiniClient::disabled();
        assert!(!disabled.is_configured());
        assert!(WechatMiniClient::new(WechatMiniConfig::new("", "")).is_err());
        assert!(WechatMiniClient::new(WechatMiniConfig::new(" ", " ")).is_err());
        assert!(WechatMiniClient::new(WechatMiniConfig::new("appid", "")).is_err());
        assert!(WechatMiniClient::new(WechatMiniConfig::new("", "secret")).is_err());
        assert!(!WechatMiniConfig::new("", "").is_configured());
    }

    #[test]
    fn credentials_and_endpoint_are_trimmed_at_construction() {
        let client = WechatMiniClient::new(
            WechatMiniConfig::new(" wx-appid ", " wx-secret ")
                .with_endpoint("  https://api.example.com/sns/jscode2session  "),
        )
        .expect("client");
        assert_eq!(client.config.appid, "wx-appid");
        assert_eq!(client.config.secret, "wx-secret");
        assert_eq!(
            client.config.code2session_url,
            "https://api.example.com/sns/jscode2session"
        );
    }
}
