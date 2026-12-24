//! Per-request ambient context for handler and persistence layers.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};

use crate::auth::IdentityUser;

/// Request-scoped typed extension values.
///
/// Keys are the value's [`TypeId`] (one slot per type); the value is held as an
/// `Arc<dyn Any + Send + Sync>` and returned as the original `Arc<T>`.
type ExtensionMap = Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>;

/// Lazily initialized slot holding the request's extension container.
///
/// The slot lives inline in the task-local frame; the `Arc<HashMap>` is created
/// on the first [`RequestContext::insert`], so a request that never touches the
/// extension API pays no heap allocation for it.
struct ExtensionSlot(OnceLock<Arc<ExtensionMap>>);

tokio::task_local! {
    /// The full authenticated identity of the current request, if any.
    static IDENTITY: Option<Arc<IdentityUser>>;
    /// The trace id of the current request, if the host assigned one.
    static TRACE_ID: Option<Arc<str>>;
    /// The whitelist-filtered baggage carried by the current request.
    static BAGGAGE: Option<Arc<crate::baggage::Baggage>>;
    /// The real-time connection a message is being processed for.
    static CONNECTION: Arc<crate::realtime::ConnectionContext>;
    /// Per-request typed extension container (R1), bound to the outermost
    /// request entry. Nested `run*` entries reuse the ambient slot; real-time
    /// messages install a fresh one per message.
    static EXTENSIONS: ExtensionSlot;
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
///
/// In addition to identity/trace/baggage/connection, the context carries an
/// optional request-scoped typed extension container ([`Self::insert`],
/// [`Self::get`], [`Self::remove`]) for values resolved by an earlier layer
/// (for example an authorizer) and read by a later one in the same request.
/// The container is bound to the outermost request entry, inherited unchanged
/// by nested dispatch/handler bridges, isolated between concurrent requests,
/// dropped when the outermost entry exits, not inherited by `tokio::spawn`,
/// and started fresh for every real-time message. It is a read-only
/// projection channel: not a cache, service locator or DI scope.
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
        // Real-time messages are isolated per message: the extension container
        // shadows any outer one, so a value written for one message never
        // reaches the next message of the same connection.
        Self::scope_extensions(true, async {
            CONNECTION
                .scope(
                    connection,
                    IDENTITY.scope(identity, TRACE_ID.scope(trace_id, BAGGAGE.scope(None, f))),
                )
                .await
        })
        .await
    }

    /// Wrap `f` in the extension container scope.
    ///
    /// When `fresh` is `true` (real-time messages) a brand-new lazy slot is
    /// installed, shadowing whatever outer container exists. Otherwise an
    /// ambient container is reused unchanged: nested dispatch/handler bridges
    /// share the same container, and only the outermost entry installs a slot.
    async fn scope_extensions<F, R>(fresh: bool, f: F) -> R
    where
        F: Future<Output = R>,
    {
        if fresh {
            EXTENSIONS.scope(ExtensionSlot(OnceLock::new()), f).await
        } else {
            match EXTENSIONS.try_with(|_| ()) {
                Ok(()) => f.await,
                Err(_) => EXTENSIONS.scope(ExtensionSlot(OnceLock::new()), f).await,
            }
        }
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
        // Reuse an ambient container; only the outermost request entry installs
        // a fresh lazy slot.
        Self::scope_extensions(false, async {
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
        })
        .await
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

    /// Insert a typed value into the current request's extension container.
    ///
    /// The key is the value's [`TypeId`]: one slot per type, there are no
    /// string keys, and `T` does not need to be `Clone`. If a value of the
    /// same type is already present it is overwritten and the previous value
    /// is returned (HashMap semantics).
    ///
    /// The container is bound to the outermost request entry: an authorizer,
    /// binder, handler and any persistence callback running in the same request
    /// see the same `Arc<T>`. Values written here do not survive the request,
    /// do not leak into `tokio::spawn`ed tasks, and real-time messages start
    /// with an empty container.
    ///
    /// # Boundaries
    ///
    /// This is a single-request **read-only projection** channel, not a cache,
    /// a service locator or a DI scope:
    ///
    /// * do not reuse a value across requests (no background task may hold it
    ///   to read later);
    /// * do not store mutable business state — the `Arc<T>` is shared, so
    ///   interior mutability would race between layers;
    /// * do not replace a proper request-scoped DI service with a container
    ///   lookup.
    pub fn insert<T: Send + Sync + 'static>(value: Arc<T>) -> Option<Arc<T>> {
        let type_id = TypeId::of::<T>();
        EXTENSIONS
            .try_with(|slot| {
                let map = slot.0.get_or_init(|| Arc::new(Mutex::new(HashMap::new())));
                let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let any: Arc<dyn Any + Send + Sync> = value.clone();
                guard
                    .insert(type_id, any)
                    .map(|old| old.downcast::<T>().expect("TypeId matches the stored type"))
            })
            .ok()
            .flatten()
    }

    /// Read a typed value from the current request's extension container.
    ///
    /// Returns the very `Arc<T>` stored by [`Self::insert`] (so two reads
    /// share the same allocation), or `None` when no value of that type is in
    /// scope: outside a request, after the outermost entry exits, in a
    /// `tokio::spawn`ed task, or before the extension was inserted.
    pub fn get<T: Send + Sync + 'static>() -> Option<Arc<T>> {
        EXTENSIONS
            .try_with(|slot| {
                let map = slot.0.get()?;
                let guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                guard
                    .get(&TypeId::of::<T>())
                    .cloned()
                    .and_then(|any| any.downcast::<T>().ok())
            })
            .ok()
            .flatten()
    }

    /// Remove a typed value from the current request's extension container.
    ///
    /// Returns the removed `Arc<T>`, or `None` when no value of that type was
    /// present. A later [`Self::get`] for the same type then returns `None`.
    pub fn remove<T: Send + Sync + 'static>() -> Option<Arc<T>> {
        EXTENSIONS
            .try_with(|slot| {
                let map = slot.0.get()?;
                let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                guard
                    .remove(&TypeId::of::<T>())
                    .and_then(|any| any.downcast::<T>().ok())
            })
            .ok()
            .flatten()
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
