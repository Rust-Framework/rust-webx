//! Per-request ambient context for handler and persistence layers.

use std::future::Future;
use std::sync::Arc;

use crate::auth::IdentityUser;

tokio::task_local! {
    /// The full authenticated identity of the current request, if any.
    static IDENTITY: Option<Arc<IdentityUser>>;
    /// The trace id of the current request, if the host assigned one.
    static TRACE_ID: Option<Arc<str>>;
    /// The whitelist-filtered baggage carried by the current request.
    static BAGGAGE: Option<Arc<crate::baggage::Baggage>>;
    /// The real-time connection a message is being processed for.
    static CONNECTION: Arc<crate::realtime::ConnectionContext>;
}

/// Scoped identity **and trace id** of the current request, shared by every
/// layer.
///
/// This is the single source of truth for "who is acting" and "which request is
/// this". The HTTP adapter establishes the context **before** the endpoint's
/// authorization guard and request binding (`RequestModel::bind`), so dynamic
/// authorizers, the binder, the handler and the persistence layer all read the
/// very same `Arc<IdentityUser>` and the very same trace id — there is no second
/// copy of `sub` and no way for audit and handler code to disagree.
///
/// The context starts **at the endpoint**, after the authentication middleware
/// has attached the claims: middleware registered before the endpoint runs
/// outside the scope and must read `IHttpContext::claims()` instead. This is
/// the same ordering the framework documents for authentication (auth attaches
/// claims, the endpoint then authorizes and binds).
///
/// The trace id is the one the tracing middleware echoes in the `x-trace-id`
/// response header, so a handler that stamps it onto an audit row can be joined
/// with the access log line for the same request:
///
/// ```ignore
/// let trace_id = RequestContext::trace_id().map(|id| id.to_string());
/// audit.trace_id = trace_id;
/// ```
///
/// Background work (`IHostedService`, spawned tasks, timers) has **no** ambient
/// identity by default: `identity()` and `operator_id()` return `None` there,
/// which audit code must treat as the System principal. A background job that
/// acts on behalf of a user scopes that identity explicitly:
///
/// ```ignore
/// let identity = Arc::new(IdentityUser { id: "user-1".into(), ..Default::default() });
/// RequestContext::run(Some(identity), async move {
///     // audit here sees user-1
/// })
/// .await;
/// ```
pub struct RequestContext;

impl RequestContext {
    /// Run an async block with `identity` in scope.
    ///
    /// Pass `None` for an anonymous request (or a system-initiated task); inside
    /// `f`, `identity()` and `operator_id()` then return `None`.
    ///
    /// An enclosing trace id is preserved: nesting a narrower identity scope
    /// (audit helpers do this) must not make the trace id disappear.
    pub async fn run<F, R>(identity: Option<Arc<IdentityUser>>, f: F) -> R
    where
        F: Future<Output = R>,
    {
        let trace_id = Self::trace_id();
        Self::run_with_trace(identity, trace_id, f).await
    }

    /// Run an async block with `identity` and `trace_id` in scope.
    ///
    /// The HTTP adapter uses this: it passes the context's
    /// [`IHttpContext::trace_id`](crate::http::IHttpContext::trace_id) so the
    /// handler reads exactly the id emitted in the `x-trace-id` response header.
    /// Pass `None` for a request that has no trace id.
    pub async fn run_with_trace<F, R>(
        identity: Option<Arc<IdentityUser>>,
        trace_id: Option<Arc<str>>,
        f: F,
    ) -> R
    where
        F: Future<Output = R>,
    {
        Self::run_with_trace_and_baggage(identity, trace_id, None, f).await
    }

    /// Run an async block with `identity`, `trace_id` and filtered `baggage` in
    /// scope.
    ///
    /// The HTTP adapter uses this to carry the whitelist-filtered
    /// [`Baggage`](crate::baggage::Baggage) parsed from the inbound `baggage`
    /// header; outbound clients read [`Self::baggage`] and serialize only the
    /// retained pairs. Pass `None` for a request with no baggage (the default
    /// for existing callers).
    pub async fn run_with_trace_and_baggage<F, R>(
        identity: Option<Arc<IdentityUser>>,
        trace_id: Option<Arc<str>>,
        baggage: Option<Arc<crate::baggage::Baggage>>,
        f: F,
    ) -> R
    where
        F: Future<Output = R>,
    {
        let connection = Self::connection();
        Self::scope_with_connection(identity, trace_id, baggage, connection, f).await
    }

    /// Run an async block for a real-time **message**, with the connection that
    /// carries it in scope.
    ///
    /// The WebSocket request dispatcher uses this: within `f`,
    /// [`Self::connection`] returns the connection (metadata, trace id,
    /// identity and the connection-scoped resolver), [`Self::identity`] and
    /// [`Self::trace_id`] reflect the connection's authentication, and the
    /// handler runs in the per-message DI scope created by the mediator.
    pub async fn run_in_connection<F, R>(
        identity: Option<Arc<IdentityUser>>,
        trace_id: Option<Arc<str>>,
        connection: Arc<crate::realtime::ConnectionContext>,
        f: F,
    ) -> R
    where
        F: Future<Output = R>,
    {
        CONNECTION
            .scope(
                connection,
                IDENTITY.scope(identity, TRACE_ID.scope(trace_id, BAGGAGE.scope(None, f))),
            )
            .await
    }

    async fn scope_with_connection<F, R>(
        identity: Option<Arc<IdentityUser>>,
        trace_id: Option<Arc<str>>,
        baggage: Option<Arc<crate::baggage::Baggage>>,
        connection: Option<Arc<crate::realtime::ConnectionContext>>,
        f: F,
    ) -> R
    where
        F: Future<Output = R>,
    {
        match connection {
            Some(connection) => {
                CONNECTION
                    .scope(
                        connection,
                        IDENTITY.scope(
                            identity,
                            TRACE_ID.scope(trace_id, BAGGAGE.scope(baggage, f)),
                        ),
                    )
                    .await
            }
            None => {
                IDENTITY
                    .scope(
                        identity,
                        TRACE_ID.scope(trace_id, BAGGAGE.scope(baggage, f)),
                    )
                    .await
            }
        }
    }

    /// The real-time connection the current message belongs to, if any.
    ///
    /// Message handlers use this to reach connection-scoped services
    /// (`RequestContext::connection()?.resolve::<T>()`) even though the handler
    /// itself runs in the per-message DI scope. `None` for HTTP requests and
    /// background work.
    pub fn connection() -> Option<Arc<crate::realtime::ConnectionContext>> {
        CONNECTION.try_with(Arc::clone).ok()
    }

    /// The authenticated identity of the current request, if any.
    ///
    /// Returns the very `Arc` the HTTP adapter created, so resolving the
    /// identity twice never allocates a second copy.
    pub fn identity() -> Option<Arc<IdentityUser>> {
        IDENTITY
            .try_with(|identity| identity.as_ref().map(Arc::clone))
            .ok()
            .flatten()
    }

    /// The trace id of the current request, if the host assigned one.
    ///
    /// Identical to the `x-trace-id` response header. `None` outside a request
    /// scope (background work) and for hosts that do not run the tracing
    /// middleware.
    pub fn trace_id() -> Option<Arc<str>> {
        TRACE_ID.try_with(|trace| trace.clone()).ok().flatten()
    }

    /// The whitelist-filtered baggage of the current request, if any.
    ///
    /// `None` outside a request scope and for requests whose inbound `baggage`
    /// header carried no allowed pair. Outbound clients serialize this value
    /// into the `baggage` header; nothing else reads it.
    pub fn baggage() -> Option<Arc<crate::baggage::Baggage>> {
        BAGGAGE.try_with(|baggage| baggage.clone()).ok().flatten()
    }

    /// The current operator id (`IdentityUser::id`), if authenticated.
    ///
    /// `None` for anonymous requests and for background work that did not scope
    /// an identity — audit code should record those as System.
    pub fn operator_id() -> Option<String> {
        Self::identity().map(|identity| identity.id.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(id: &str, tenant: &str) -> Arc<IdentityUser> {
        Arc::new(IdentityUser {
            id: id.to_string(),
            tenant_id: tenant.to_string(),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn identity_and_operator_id_are_visible_inside_run() {
        let user = identity("user-1", "acme");

        RequestContext::run(Some(Arc::clone(&user)), async {
            let current = RequestContext::identity().expect("identity must be in scope");
            assert!(
                Arc::ptr_eq(&current, &user),
                "identity() must hand back the same Arc, not a second copy"
            );
            assert_eq!(current.tenant(), Some("acme"));
            assert_eq!(RequestContext::operator_id().as_deref(), Some("user-1"));
        })
        .await;
    }

    #[tokio::test]
    async fn anonymous_scope_has_no_identity() {
        RequestContext::run(None, async {
            assert!(RequestContext::identity().is_none());
            assert!(RequestContext::operator_id().is_none());
        })
        .await;
    }

    #[test]
    fn outside_run_work_is_system() {
        // No `run` on this task: background paths default to no identity.
        assert!(RequestContext::identity().is_none());
        assert!(RequestContext::operator_id().is_none());
    }

    #[tokio::test]
    async fn nested_scope_restores_the_outer_identity() {
        let outer = identity("outer-user", "");

        RequestContext::run(Some(Arc::clone(&outer)), async {
            RequestContext::run(None, async {
                assert!(RequestContext::identity().is_none());
            })
            .await;

            assert_eq!(
                RequestContext::operator_id().as_deref(),
                Some("outer-user"),
                "inner scope must not leak into the outer request"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn trace_id_is_visible_and_matches_the_scoped_value() {
        RequestContext::run_with_trace(None, Some(Arc::from("trace-42")), async {
            assert_eq!(RequestContext::trace_id().as_deref(), Some("trace-42"));
        })
        .await;

        assert!(
            RequestContext::trace_id().is_none(),
            "the trace id must not outlive its scope"
        );
    }

    #[tokio::test]
    async fn nested_run_keeps_the_enclosing_trace_id() {
        RequestContext::run_with_trace(
            Some(identity("user-1", "acme")),
            Some(Arc::from("t-1")),
            async {
                // A narrower identity scope (an audit helper, a background step)
                // must not lose the request's trace id.
                RequestContext::run(None, async {
                    assert_eq!(RequestContext::trace_id().as_deref(), Some("t-1"));
                })
                .await;

                assert_eq!(RequestContext::trace_id().as_deref(), Some("t-1"));
            },
        )
        .await;
    }

    #[tokio::test]
    async fn anonymous_request_without_tracing_has_no_trace_id() {
        RequestContext::run(None, async {
            assert!(RequestContext::trace_id().is_none());
        })
        .await;
    }
}
