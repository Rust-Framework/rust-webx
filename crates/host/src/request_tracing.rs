//! Structured request tracing middleware with trace_id injection.

use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use webx_core::baggage::{Baggage, BaggageWhitelist};
use webx_core::error::Result;
use webx_core::http::IHttpContext;
use webx_core::middleware::IMiddleware;

static COUNTER: AtomicU64 = AtomicU64::new(0);
static TRACE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Structured request tracing middleware with `x-trace-id` propagation.
///
/// The struct keeps its original single public `log_all` field so existing
/// struct-literal construction continues to work. To also propagate an inbound
/// `baggage` header through a closed whitelist, build the paired
/// [`RequestTracingWithBaggage`] middleware with
/// [`RequestTracing::with_baggage_keys`].
pub struct RequestTracing {
    pub log_all: bool,
}

impl RequestTracing {
    pub fn new() -> Self {
        Self { log_all: true }
    }
    pub fn errors_only() -> Self {
        Self { log_all: false }
    }

    /// Return a middleware that runs this tracing middleware and additionally
    /// parses the inbound `baggage` header through the given closed whitelist.
    pub fn with_baggage_keys<I, T>(self, keys: I) -> RequestTracingWithBaggage
    where
        I: IntoIterator<Item = T>,
        T: Into<String>,
    {
        RequestTracingWithBaggage {
            tracing: self,
            baggage_whitelist: BaggageWhitelist::new(keys),
        }
    }
}

/// [`RequestTracing`] plus a closed-default whitelist for inbound `baggage`
/// keys (the additive W-14 baggage seam).
pub struct RequestTracingWithBaggage {
    tracing: RequestTracing,
    baggage_whitelist: BaggageWhitelist,
}

impl Default for RequestTracing {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl IMiddleware for RequestTracing {
    async fn invoke(&self, ctx: &mut dyn IHttpContext) -> Result<ControlFlow<()>> {
        invoke_tracing(self, &BaggageWhitelist::empty(), ctx).await
    }

    async fn after(&self, ctx: &mut dyn IHttpContext) -> Result<()> {
        finish_tracing(self, ctx).await
    }
}

#[async_trait::async_trait]
impl IMiddleware for RequestTracingWithBaggage {
    async fn invoke(&self, ctx: &mut dyn IHttpContext) -> Result<ControlFlow<()>> {
        invoke_tracing(&self.tracing, &self.baggage_whitelist, ctx).await
    }

    async fn after(&self, ctx: &mut dyn IHttpContext) -> Result<()> {
        finish_tracing(&self.tracing, ctx).await
    }
}

async fn invoke_tracing(
    tracing: &RequestTracing,
    baggage_whitelist: &BaggageWhitelist,
    ctx: &mut dyn IHttpContext,
) -> Result<ControlFlow<()>> {
    // Propagate an explicit request id, otherwise adopt a W3C traceparent,
    // otherwise generate a new 32-hex trace id.
    let tid = ctx
        .request()
        .header("x-request-id")
        .filter(|value| crate::request_id::is_valid_request_id(value))
        .map(str::to_string)
        .or_else(|| {
            ctx.request()
                .header("traceparent")
                .and_then(traceparent_trace_id)
        })
        .unwrap_or_else(next_trace_id);
    // Store on the context *and* echo in the header: handlers read the same
    // value through `RequestContext::trace_id()`, so an audit row can be
    // joined with the access log line for this request.
    ctx.set_trace_id(&tid);
    ctx.response_mut().set_header("x-trace-id", &tid);

    // Parse the inbound `baggage` header through the closed-default whitelist;
    // retained pairs ride the request context to outbound calls. The plain
    // `RequestTracing` carries an empty whitelist, so every pair is dropped.
    if let Some(header) = ctx.request().header("baggage") {
        let parsed = Baggage::parse(header, baggage_whitelist);
        if !parsed.baggage.is_empty() {
            ctx.set_baggage(Some(Arc::new(parsed.baggage)));
        }
    }
    let _ = tracing;
    Ok(ControlFlow::Continue(()))
}

async fn finish_tracing(tracing: &RequestTracing, ctx: &mut dyn IHttpContext) -> Result<()> {
    let status = ctx.response().status();
    let is_err = status >= 400;

    if tracing.log_all || is_err {
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        let method = ctx.request().method().to_string();
        let path = ctx.request().path().to_string();
        let user = ctx.claims().map(|c| c.subject().to_string());

        if is_err {
            tracing::warn!(
                count = count, method = %method, path = %path,
                status = status, user = %user.as_deref().unwrap_or("anon"),
                "request error"
            );
        } else {
            tracing::info!(
                count = count, method = %method, path = %path,
                status = status, user = %user.as_deref().unwrap_or("anon"),
                "request ok"
            );
        }
    }
    Ok(())
}

fn next_trace_id() -> String {
    let id = TRACE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{:032x}", id)
}

/// Extract the trace id from a W3C `traceparent` header.
///
/// Format: `version-32hex-trace-16hex-parent-2hex-flags`. Only version `00` is
/// accepted here; malformed or all-zero ids are ignored so the host generates a
/// fresh trace instead of trusting a broken upstream.
fn traceparent_trace_id(value: &str) -> Option<String> {
    let mut parts = value.trim().split('-');
    let version = parts.next()?;
    let trace_id = parts.next()?;
    let parent_id = parts.next()?;
    let flags = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let valid = version == "00"
        && trace_id.len() == 32
        && parent_id.len() == 16
        && flags.len() == 2
        && trace_id.bytes().all(|byte| byte.is_ascii_hexdigit())
        && parent_id.bytes().all(|byte| byte.is_ascii_hexdigit())
        && flags.bytes().all(|byte| byte.is_ascii_hexdigit())
        && trace_id.bytes().any(|byte| byte != b'0');
    valid.then(|| trace_id.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::traceparent_trace_id;

    #[test]
    fn accepts_a_valid_traceparent() {
        let value = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        assert_eq!(
            traceparent_trace_id(value).as_deref(),
            Some("4bf92f3577b34da6a3ce929d0e0e4736")
        );
    }

    #[test]
    fn rejects_malformed_or_zero_traceparent() {
        assert!(traceparent_trace_id("00-short-00f067aa0ba902b7-01").is_none());
        assert!(
            traceparent_trace_id("00-00000000000000000000000000000000-00f067aa0ba902b7-01")
                .is_none()
        );
        assert!(
            traceparent_trace_id("01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")
                .is_none()
        );
    }
}
