//! Type scanning and automatic service registration logic.
//!
//! In the rust-webx framework, "scanning" is achieved at compile time via:
//!
//! 1. `#[rust_dix::module]` + `rust_dix::inject!` — declare handlers in a module group
//! 2. `#[endpoint]` (or shortcuts `#[get]`, `#[post]`, `#[put]`, `#[delete]`) — register route metadata via `inventory::submit!`
//!
//! This module provides the `RouteEntry` type that connects compile-time
//! macro output to runtime routing.

use crate::localization::TextRef;
use crate::routing::HttpMethod;
use std::any::Any;
use std::collections::HashMap;

/// One declared request-field constraint, reflected into OpenAPI.
///
/// The request derive emits these next to the runtime validation checks, so the
/// document and the runtime behavior cannot disagree.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ParamConstraint {
    /// Minimum string length (characters) or collection length (items).
    MinLength(u64),
    /// Maximum string length (characters) or collection length (items).
    MaxLength(u64),
    /// Inclusive numeric lower bound.
    Minimum(f64),
    /// Inclusive numeric upper bound.
    Maximum(f64),
    /// The value must be an exact multiple of this number.
    MultipleOf(f64),
    /// Semantic format (`"email"`, `"url"`, `"uuid"`, `"phone"`, `"id-card"`).
    Format(&'static str),
    /// Regular-expression shape constraint (JSON Schema `pattern`).
    Pattern(&'static str),
    /// The closed set of allowed values (JSON Schema `enum`).
    Enum(&'static [&'static str]),
    /// Constraints applied to each collection item (`each(...)`).
    Items(&'static [ParamConstraint]),
}

/// Metadata about a request parameter for OpenAPI generation.
#[derive(Debug, Clone)]
pub struct ParamMeta {
    /// Field name (e.g., "id", "body").
    pub name: &'static str,

    /// Parameter location: "path", "query", "header", "form", "body",
    /// "claim", or "" for an unmarked field that the route method resolves.
    pub source: &'static str,

    /// Type hint for OpenAPI schema (e.g., "string", "integer", "object").
    pub type_hint: &'static str,

    /// Whether the parameter must be present (`Option<T>` and `Vec<T>` are
    /// not required; path parameters always are).
    pub required: bool,

    /// Declared `#[validate(...)]` constraints (empty when none).
    pub constraints: &'static [ParamConstraint],

    /// The JSON object key this parameter binds from, when it can bind from a
    /// JSON body: an explicit `#[frombody]` field, a composite field, or an
    /// unmarked field on a write method (the route method decides; `source` is
    /// `""` for those).
    ///
    /// `None` for parameters bound from the path, query, header, form or
    /// claims, and for a body field with no JSON key of its own — a
    /// `#[serde(flatten)]` field spreads its inner properties into the body
    /// object instead of owning one key.
    pub json_key: Option<&'static str>,
}

/// One `#[authorize]` declaration on an endpoint.
///
/// Every rule on an endpoint must be satisfied (AND). Within a rule, a non-empty
/// `roles` list means "the user has any of these roles" and a non-empty
/// `permissions` list means "the user has any of these permissions"; the two
/// dimensions are ANDed. Empty lists leave a dimension unconstrained, so a rule
/// with both empty means "any authenticated user".
///
/// Multiple values in one declaration
/// (`#[authorize(roles = ["admin", "auditor"])]`) express alternatives; multiple
/// `#[authorize]` attributes express requirements that all have to hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct AuthorizeRule {
    /// Any-of role names; empty = no role constraint.
    pub roles: &'static [&'static str],

    /// Any-of permission names; empty = no permission constraint.
    pub permissions: &'static [&'static str],
}

impl AuthorizeRule {
    /// A rule that only requires a valid authenticated principal.
    pub const fn authenticated() -> Self {
        Self {
            roles: &[],
            permissions: &[],
        }
    }

    /// A rule that requires the authenticated principal to carry a tenant.
    ///
    /// This is a **framework gate**, not a claim comparison: the host checks
    /// `IClaims::get_tenantid()` before dispatch and answers 403 when the
    /// tenant is absent. It is deliberately encoded with the existing
    /// `roles`/`permissions` fields so `AuthorizeRule` stays a literal-
    /// constructible struct and 2.x keeps its additive API. The sentinel is
    /// encapsulated here instead of being a string users have to know.
    pub const fn tenant() -> Self {
        Self {
            roles: &["__webx_tenant__"],
            permissions: &[],
        }
    }

    /// Whether this is the framework's tenant gate rule.
    pub fn is_tenant(&self) -> bool {
        self.roles.len() == 1 && self.roles[0] == "__webx_tenant__" && self.permissions.is_empty()
    }

    /// Whether this rule is satisfied by the given claims.
    ///
    /// The `"authenticated"` sentinel is accepted in `roles` for hand-written
    /// metadata; a rule with no constraints has the same meaning. A tenant rule
    /// is always reported as satisfied here because its enforcement happens in
    /// the host's static gate before any dynamic authorizer runs.
    pub fn matches(&self, roles: &[String], permissions: &[String]) -> bool {
        if self.is_tenant() {
            return true;
        }
        let role_ok = self.roles.is_empty()
            || self.roles.iter().any(|required| {
                *required == "authenticated" || roles.iter().any(|actual| actual == required)
            });
        let permission_ok = self.permissions.is_empty()
            || self
                .permissions
                .iter()
                .any(|required| permissions.iter().any(|actual| actual == required));
        role_ok && permission_ok
    }
}

/// A route entry registered at compile time via `#[endpoint]` (or its shortcuts `#[get]`/`#[post]`/...).
///
/// Collected by the `inventory` crate and read at application startup.
#[derive(Debug, Clone)]
pub struct RouteEntry {
    /// HTTP method for this route.
    pub method: HttpMethod,

    /// Route path pattern (e.g., "/users/{id}").
    pub path: &'static str,

    /// Compile-time identity of the request type this route dispatches to.
    ///
    /// OpenAPI looks the request type's parameter metadata up by this identity,
    /// so a qualified `self_ty` (`contracts::ListOrdersRequest`) and two
    /// same-named request types in different modules/crates stay distinct.
    /// `TypeId::of::<()>()` is the "not provided" sentinel written by
    /// [`RouteEntry::new`]; [`RouteEntry::with_type_id`] fills it in.
    pub req_type_id: std::any::TypeId,

    /// Type name of the request handler.
    /// Used to dispatch to the correct handler at runtime.
    pub handler_type: &'static str,

    /// Stable, module-qualified identity of the request type
    /// (`docbit_contracts::blog::CreateBlogRequest`).
    ///
    /// Written by the endpoint macro as `concat!(module_path!(), "::",
    /// stringify!(Req))`; hand-written entries default it to
    /// [`Self::handler_type`]. The endpoint catalog derives its `id` and
    /// deterministic GUID from this string, so it survives route-pattern changes.
    pub request_id: &'static str,

    /// OpenAPI response type name (e.g., `"UserModel"`, `"Vec<UserModel>"`, `"String"`).
    pub rsp_type: &'static str,

    /// Compile-time identity of the response type, when the route macro emitted
    /// it. Used to join a route with its `HandlerDispatch` by `(Req, Rsp)`.
    pub rsp_type_id: Option<std::any::TypeId>,

    /// Human-readable endpoint name, as a resource reference.
    ///
    /// From `#[display]`, else the first line of the impl block's `///` doc
    /// comment, else a name generated from the request type.
    pub name: TextRef,

    /// Long-form description, as a resource reference.
    ///
    /// From `#[description]`, else the impl block's `///` doc comment.
    pub description: TextRef,

    /// Optional grouping label, as a resource reference.
    ///
    /// From `#[category]`; empty when the endpoint is uncategorized. Categories
    /// are for display grouping only — they do not affect routing or
    /// authorization.
    pub category: TextRef,

    /// OpenAPI parameter metadata: path params, body params, etc.
    pub params: &'static [ParamMeta],

    /// Authorization rules from `#[authorize]`; empty = public endpoint.
    ///
    /// When [`Self::authorization_dynamic`] is `true`, these rules are the
    /// requirement handed to the dynamic authorizers rather than a gate the
    /// endpoint enforces itself.
    pub authorization: &'static [AuthorizeRule],

    /// `true` when the endpoint declared `#[authorize(dynamic)]`.
    ///
    /// In that mode the static gate only requires an authenticated principal
    /// (no claims → 401), and the rules in [`Self::authorization`] are handed to
    /// the registered [`IDynamicAuthorizer`](crate::auth::IDynamicAuthorizer)s,
    /// which decide. This is what lets "the database is the source of truth for
    /// permissions" work without a login-time claims snapshot.
    ///
    /// `false` for every other endpoint, including public ones: the rules are
    /// then enforced statically, exactly as before 1.3.0.
    pub authorization_dynamic: bool,

    /// Per-route request body cap in bytes, from `#[max_body_size(..)]`.
    ///
    /// `None` uses the global `App.MaxBodySize`. The host applies the route
    /// limit before binding, so an oversized body is rejected with `413` even
    /// when the global limit would allow it.
    pub max_body_size: Option<usize>,
}

// Collect RouteEntry instances at compile time using `inventory`.
inventory::collect!(RouteEntry);

/// Where a compiled route was declared.
///
/// Emitted by `#[get]` / `#[endpoint]` next to [`RouteEntry`] with the call-site
/// module path (`module_path!()`), so an application can allow-list the routes
/// that come from a specific crate or module subtree via
/// [`HostBuilder::routes_from`](https://docs.rs/rust-webx/latest/rust_webx/struct.HostBuilder.html).
///
/// The source is a **separate** inventory item rather than a new [`RouteEntry`]
/// field: adding a public field would break downstream struct construction, and
/// this data is only needed at startup filtering time.
#[derive(Debug, Clone, Copy)]
pub struct RouteSource {
    /// HTTP method of the route.
    pub method: HttpMethod,
    /// Route path pattern, matching the corresponding [`RouteEntry::path`].
    pub path: &'static str,
    /// Call-site module path (`module_path!()`).
    pub module_path: &'static str,
}

impl RouteSource {
    /// Record a route's origin.
    pub const fn new(method: HttpMethod, path: &'static str, module_path: &'static str) -> Self {
        Self {
            method,
            path,
            module_path,
        }
    }
}

// Collect RouteSource instances at compile time using `inventory`.
inventory::collect!(RouteSource);

/// Optional query/path/body metadata for a request type, collected via
/// `#[derive(WebxRequestMeta)]` on the request struct.
#[derive(Debug, Clone)]
pub struct RequestParamEntry {
    /// Request type name, kept for diagnostics and for the legacy name lookup.
    ///
    /// The bare name is not unique (qualified paths, same-named types in
    /// different modules), so consumers must prefer [`Self::req_type_id`].
    pub request_type: &'static str,

    /// Compile-time identity of the request type — the authoritative key.
    ///
    /// The derive is the only producer of real values. Hand-written entries can
    /// use `TypeId::of::<()>()` as the "unknown" sentinel and fall back to the
    /// name.
    pub req_type_id: std::any::TypeId,

    /// Parameter metadata for the request type.
    ///
    /// A function (not a static slice) so a derived request can splice a nested
    /// model's parameters lazily while keeping the inventory value const.
    pub params: fn() -> &'static [ParamMeta],
}

inventory::collect!(RequestParamEntry);

/// Handler registration collected at compile time.
/// Each `#[handler]` annotation submits one of these to inventory.
///
/// The factory is called **per request** with the request-scoped `IServiceResolver`
/// so it can resolve Scoped dependencies (e.g. `DbContext`) via `get_owned`.
/// The result is an owned, type-erased handler — no `Arc<dyn Trait>` caching,
/// so `handle(&mut self)` works without interior mutability.
pub struct HandlerRegistration {
    /// Compile-time type id of the request type — primary dispatch key.
    pub req_type_id: std::any::TypeId,
    /// Request type name (e.g., "HelloRequest") — used for diagnostics and route matching.
    pub req_type_name: &'static str,
    /// Constructs a fresh owned handler, boxed as `Box<dyn Any + Send>`.
    /// Called per-request with the per-request scope as resolver.
    pub factory:
        fn(&dyn rust_dix::IServiceResolver) -> crate::error::Result<Box<dyn std::any::Any + Send>>,
    /// Type-erased call bridge: receives the owned handler and the boxed request,
    /// invokes `handle(&mut self, req)`, and returns the boxed response.
    #[allow(clippy::type_complexity)]
    pub call: fn(
        handler: Box<dyn std::any::Any + Send>,
        request: Box<dyn std::any::Any + Send>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = crate::error::Result<Box<dyn std::any::Any + Send>>>
                + Send,
        >,
    >,
}

inventory::collect!(HandlerRegistration);

/// The signature every route dispatch function implements.
///
/// It receives the live request context — headers, route parameters, claims and
/// the body stream — and returns the response to write.
pub type RouteDispatchFn = fn(
    ctx: &mut dyn crate::http::IHttpContext,
) -> std::pin::Pin<
    Box<
        dyn std::future::Future<Output = crate::error::Result<crate::action::Response>> + Send + '_,
    >,
>;

/// A dispatch function registered at compile time via the endpoint macros.
///
/// The function receives the live request context, so it can inspect headers,
/// stream the body as `multipart/form-data`, and produce any
/// [`Response`](crate::action::Response) — including streamed file downloads.
pub struct RouteDispatch {
    pub handler_type: &'static str,
    pub dispatch: RouteDispatchFn,
}

inventory::collect!(RouteDispatch);

/// Type-identified route dispatch.
///
/// The endpoint macros submit this alongside [`RouteDispatch`]. Unlike the
/// legacy name-keyed entry, the request type's [`std::any::TypeId`] is the key,
/// so two request types that happen to share a bare name in different modules
/// can never dispatch to each other's handler.
///
/// Hand-written registrations may keep using [`RouteDispatch`]; the host falls
/// back to the name lookup only for routes whose request type has no entry
/// here (e.g. fixtures using [`RouteEntry::new`]).
pub struct RouteDispatchById {
    pub req_type_id: std::any::TypeId,
    /// Request type name, for diagnostics only.
    pub handler_type: &'static str,
    pub dispatch: RouteDispatchFn,
}

inventory::collect!(RouteDispatchById);

/// A compile-time direct dispatch generated by `#[handler]`.
///
/// Unlike [`RouteDispatch`], this bridge knows the concrete handler type, binds
/// the request and constructs the handler without the mediator. Response
/// encoding is supplied by the route macro through
/// [`DirectResponseEncoder`], so this bridge does **not** require the response
/// type to implement `Serialize`: a mediator-only handler with a non-serializable
/// response still compiles, while an HTTP route returning such a type fails at
/// the route's encoder. The host uses this path when no typed pipeline behavior
/// is registered.
pub struct HandlerDispatch {
    /// Request type this bridge handles.
    pub req_type_id: std::any::TypeId,
    /// Response type this bridge produces.
    pub rsp_type_id: std::any::TypeId,
    /// Request type name, for diagnostics.
    pub req_type_name: &'static str,
    /// `true` for `#[handler(inject)]`: the bridge opens a request scope.
    pub needs_scope: bool,
    /// Direct dispatch: binds `T`, constructs the handler, calls it and
    /// converts the response.
    pub dispatch: crate::route::scan::HandlerDispatchFn,
}

inventory::collect!(HandlerDispatch);

/// Encodes the concrete response value of a direct dispatch into an
/// [`EndpointResult`](crate::action::EndpointResult).
///
/// The route macro emits this because only the route knows whether the
/// declared response is a raw `Response`, `()`, or a JSON DTO. Keeping the
/// encoder out of `#[handler]` is what makes route-less mediator handlers
/// compile without an opt-in annotation while preserving compile-time
/// serialization safety for real HTTP routes.
pub type DirectResponseEncoderFn =
    for<'a> fn(&'a dyn std::any::Any) -> crate::error::Result<crate::action::EndpointResult>;

/// Route-owned response encoder for a `(request, response)` pair.
pub struct DirectResponseEncoder {
    /// Request type the route declares.
    pub req_type_id: std::any::TypeId,
    /// Response type the route declares.
    pub rsp_type_id: std::any::TypeId,
    /// Encodes a borrowed response produced by the direct handler.
    pub encode: DirectResponseEncoderFn,
}

inventory::collect!(DirectResponseEncoder);

/// Type-erased request binder emitted by the route macro.
///
/// The direct HTTP dispatch does not need a compile-time `RequestModel` bound:
/// it looks the binder up by `TypeId`. This keeps `#[handler]` usable for
/// in-process mediator handlers whose request type has no HTTP metadata.
pub struct RequestBinder {
    /// Request type this binder produces.
    pub req_type_id: std::any::TypeId,
    /// Bind the request from the live HTTP context.
    pub bind: BoxedBindFutureFn,
}

inventory::collect!(RequestBinder);

/// Future returned by a type-erased request binder.
pub type BoxedBindFuture<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = crate::error::Result<Box<dyn std::any::Any + Send>>>
            + Send
            + 'a,
    >,
>;

/// Signature of a type-erased request binder.
pub type BoxedBindFutureFn =
    for<'a> fn(&'a mut dyn crate::http::IHttpContext) -> BoxedBindFuture<'a>;

/// Bind `T` through its route-generated binder.
pub async fn bind_request<T: Send + 'static>(
    ctx: &mut dyn crate::http::IHttpContext,
) -> crate::error::Result<T> {
    use std::collections::HashMap;
    use std::sync::OnceLock;

    static BINDERS: OnceLock<HashMap<std::any::TypeId, BoxedBindFutureFn>> = OnceLock::new();
    let binders = BINDERS.get_or_init(|| {
        inventory::iter::<RequestBinder>
            .into_iter()
            .map(|binder| (binder.req_type_id, binder.bind))
            .collect()
    });
    let binder = binders
        .get(&std::any::TypeId::of::<T>())
        .copied()
        .ok_or_else(|| {
            crate::error::Error::internal(format!(
                "no HTTP request binder registered for {}",
                std::any::type_name::<T>()
            ))
        })?;
    let boxed = binder(ctx).await?;
    boxed.downcast::<T>().map(|boxed| *boxed).map_err(|_| {
        crate::error::Error::internal(format!(
            "request binder returned the wrong type for {}",
            std::any::type_name::<T>()
        ))
    })
}

/// Signature of a direct handler dispatch.
pub type HandlerDispatchFn = for<'a> fn(
    ctx: &'a mut dyn crate::http::IHttpContext,
    encoder: DirectResponseEncoderFn,
) -> std::pin::Pin<
    Box<
        dyn std::future::Future<Output = crate::error::Result<crate::action::EndpointResult>>
            + Send
            + 'a,
    >,
>;

impl RouteEntry {
    /// Create a new route entry without a request type identity.
    ///
    /// Kept for hand-written entries and fixtures; [`RouteEntry::with_type_id`]
    /// records the request type's `TypeId` so OpenAPI can index its parameter
    /// metadata unambiguously.
    #[allow(clippy::too_many_arguments)]
    pub const fn new(
        method: HttpMethod,
        path: &'static str,
        handler_type: &'static str,
        rsp_type: &'static str,
        name: TextRef,
        description: TextRef,
        category: TextRef,
        params: &'static [ParamMeta],
        authorization: &'static [AuthorizeRule],
    ) -> Self {
        Self {
            method,
            path,
            req_type_id: std::any::TypeId::of::<()>(),
            handler_type,
            request_id: handler_type,
            rsp_type,
            rsp_type_id: None,
            name,
            description,
            category,
            params,
            authorization,
            authorization_dynamic: false,
            max_body_size: None,
        }
    }

    /// Create a new route entry carrying its request type's `TypeId`.
    ///
    /// The endpoint macros use this so OpenAPI resolves parameter metadata by
    /// type instead of by a name string.
    #[allow(clippy::too_many_arguments)]
    pub const fn with_type_id(
        method: HttpMethod,
        path: &'static str,
        req_type_id: std::any::TypeId,
        handler_type: &'static str,
        rsp_type: &'static str,
        name: TextRef,
        description: TextRef,
        category: TextRef,
        params: &'static [ParamMeta],
        authorization: &'static [AuthorizeRule],
    ) -> Self {
        Self {
            method,
            path,
            req_type_id,
            handler_type,
            request_id: handler_type,
            rsp_type,
            rsp_type_id: None,
            name,
            description,
            category,
            params,
            authorization,
            authorization_dynamic: false,
            max_body_size: None,
        }
    }

    /// Attach the response type identity, enabling exact `(Req, Rsp)` handler
    /// joins for routes produced by the macros.
    pub const fn with_response_type_id(mut self, rsp_type_id: std::any::TypeId) -> Self {
        self.rsp_type_id = Some(rsp_type_id);
        self
    }

    /// Set a per-route request body cap (see [`Self::max_body_size`]).
    pub const fn with_max_body_size(mut self, limit: Option<usize>) -> Self {
        self.max_body_size = limit;
        self
    }

    /// Switch this entry to the `#[authorize(dynamic)]` mode.
    ///
    /// The endpoint macros emit this only when the declaration contains
    /// `dynamic`; hand-written fixtures can chain it the same way:
    /// `RouteEntry::new(....).with_dynamic_authorization()`.
    ///
    /// Const so it stays usable in `inventory::submit!`.
    pub const fn with_dynamic_authorization(mut self) -> Self {
        self.authorization_dynamic = true;
        self
    }

    /// Attach the module-qualified request identity used by the endpoint
    /// catalog (`id` + deterministic GUID).
    ///
    /// The endpoint macros emit this as
    /// `concat!(module_path!(), "::", stringify!(Req))`; hand-written fixtures
    /// keep the `handler_type` default from [`Self::new`].
    ///
    /// Const so it stays usable in `inventory::submit!`.
    pub const fn with_request_id(mut self, request_id: &'static str) -> Self {
        self.request_id = request_id;
        self
    }
}

// --- Handler Cache ---

/// Boxed future returned by a type-erased handler dispatch.
pub type BoxedDispatchFuture = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = crate::error::Result<Box<dyn std::any::Any + Send>>>
            + Send,
    >,
>;

/// Type-erased dispatch function for one request type.
///
/// `#[handler]` generates one per `impl IRequestHandler<T, R>`: it downcasts the
/// boxed request to `T`, runs the typed dispatch (pipeline + handler) and boxes
/// the `R` response. This is what lets `IMediator::send_boxed` work through
/// `Arc<dyn IMediator>` without knowing `T`/`R` at the call site.
pub type BoxedDispatchFn = fn(
    std::sync::Arc<rust_dix::ServiceProvider>,
    std::sync::Arc<HandlerCache>,
    Box<dyn std::any::Any + Send>,
) -> BoxedDispatchFuture;

/// Inventory item tying a request type to its type-erased dispatch function.
pub struct BoxedDispatch {
    /// The request type's `TypeId`.
    pub req_type_id: std::any::TypeId,
    /// Dispatch for that request type.
    pub dispatch: BoxedDispatchFn,
}

inventory::collect!(BoxedDispatch);

/// Runtime registry of compiled handler registrations.
///
/// Built at startup from `HandlerRegistration` inventory items.
/// Maps request type name to handler entry (factory + call bridge).
///
/// Unlike the previous design, entries do **not** cache a handler instance:
/// the factory is invoked per request with the request-scoped resolver so
/// Scoped dependencies (DbContext) are freshly owned each time.
pub struct HandlerCache {
    pub entries: HashMap<&'static str, HandlerEntry>,
    pub entries_by_id: HashMap<std::any::TypeId, HandlerEntry>,
    boxed_dispatch: HashMap<std::any::TypeId, BoxedDispatchFn>,
}

impl HandlerCache {
    /// Build the cache from all `HandlerRegistration` inventory items.
    pub fn build() -> Self {
        let mut entries = HashMap::new();
        let mut entries_by_id = HashMap::new();
        for reg in inventory::iter::<HandlerRegistration> {
            let entry = HandlerEntry {
                factory: reg.factory,
                call: reg.call,
            };
            entries.insert(reg.req_type_name, entry.clone());
            entries_by_id.insert(reg.req_type_id, entry);
        }
        let mut boxed_dispatch = HashMap::new();
        for reg in inventory::iter::<BoxedDispatch> {
            boxed_dispatch.insert(reg.req_type_id, reg.dispatch);
        }
        Self {
            entries,
            entries_by_id,
            boxed_dispatch,
        }
    }

    /// Look up a handler entry by request type name (route / OpenAPI diagnostics).
    pub fn get(&self, req_type_name: &str) -> Option<&HandlerEntry> {
        self.entries.get(req_type_name)
    }

    /// Look up a handler entry by request type id (Mediator / in-process dispatch).
    pub fn get_by_type_id(&self, type_id: std::any::TypeId) -> Option<&HandlerEntry> {
        self.entries_by_id.get(&type_id)
    }

    /// Type-erased dispatch for `IMediator::send_boxed`.
    ///
    /// `None` when the request type has no `#[handler]` (or a hand-written
    /// handler registration without the boxed bridge).
    pub fn boxed_dispatch(&self, type_id: std::any::TypeId) -> Option<BoxedDispatchFn> {
        self.boxed_dispatch.get(&type_id).copied()
    }
}

/// Preferred name for [`HandlerCache`] — emphasizes registry semantics over caching.
pub type HandlerRegistry = HandlerCache;

/// A single compiled handler entry in the registry.
///
/// Stores only the factory and call bridge — no cached instance.
/// The factory is called per request to produce a fresh owned handler.
#[derive(Clone)]
pub struct HandlerEntry {
    /// Per-request factory: receives the scoped resolver, returns an owned handler.
    pub factory: fn(&dyn rust_dix::IServiceResolver) -> crate::error::Result<Box<dyn Any + Send>>,
    /// Type-erased call bridge: invokes `handle(&mut self, req)` on the owned handler.
    #[allow(clippy::type_complexity)]
    pub call: fn(
        handler: Box<dyn Any + Send>,
        request: Box<dyn Any + Send>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = crate::error::Result<Box<dyn Any + Send>>> + Send>,
    >,
}

#[cfg(test)]
mod tests {
    use super::{AuthorizeRule, RouteEntry};
    use crate::localization::TextRef;
    use crate::routing::HttpMethod;

    const AUTHENTICATED: &[AuthorizeRule] = &[AuthorizeRule::authenticated()];

    const STATIC_ENTRY: RouteEntry = RouteEntry::new(
        HttpMethod::Get,
        "/static",
        "StaticRequest",
        "()",
        TextRef::text("static"),
        TextRef::text(""),
        TextRef::text(""),
        &[],
        AUTHENTICATED,
    );

    const DYNAMIC_ENTRY: RouteEntry = STATIC_ENTRY.with_dynamic_authorization();

    #[test]
    fn route_entry_defaults_to_static_authorization() {
        // Bind to a local so clippy keeps treating this as a runtime assertion
        // (the value is a constant, but the intent is to test the default).
        let entry: RouteEntry = STATIC_ENTRY;
        assert!(
            !entry.authorization_dynamic,
            "hand-written entries and `RouteEntry::new` must stay static"
        );
        assert_eq!(entry.authorization, AUTHENTICATED);
    }

    #[test]
    fn tenant_rule_is_a_framework_gate_rule() {
        let tenant = AuthorizeRule::tenant();
        assert!(tenant.is_tenant());
        assert!(!AuthorizeRule::authenticated().is_tenant());
        assert!(
            tenant.matches(&[], &[]),
            "the host enforces the tenant gate; matches() must not re-deny it"
        );
        let serialized = serde_json::to_value(tenant).expect("serialize");
        assert_eq!(serialized["roles"][0], "__webx_tenant__");
    }

    #[test]
    fn with_dynamic_authorization_flips_only_the_flag() {
        let dynamic: RouteEntry = DYNAMIC_ENTRY;
        let statik: RouteEntry = STATIC_ENTRY;
        assert!(dynamic.authorization_dynamic);
        assert_eq!(
            dynamic.authorization, statik.authorization,
            "the declared rules are untouched — they move to the dynamic authorizer"
        );
        assert_eq!(dynamic.path, "/static");
    }

    /// A response DTO that cannot be represented in JSON — the stand-in for the
    /// server-side defect this mapping exists to catch.
    struct AlwaysFails;

    impl serde::Serialize for AlwaysFails {
        fn serialize<S: serde::Serializer>(
            &self,
            _serializer: S,
        ) -> std::result::Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("DTO cannot be serialized"))
        }
    }

    /// A response that discards everything: enough for the serialization path.
    struct DiscardResponse;

    #[async_trait::async_trait]
    impl crate::http::IHttpResponse for DiscardResponse {
        fn status(&self) -> u16 {
            200
        }
        fn set_status(&mut self, _code: u16) {}
        fn set_header(&mut self, _key: &str, _value: &str) {}
        async fn write_bytes(&mut self, _data: Vec<u8>) -> crate::error::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn json_response_serialization_failure_is_a_server_error() {
        let err = crate::http::write_json_response(&mut DiscardResponse, &AlwaysFails)
            .await
            .unwrap_err();
        assert!(
            err.code() == "response_serialization",
            "response serialization must not reuse the request-parse variant: {err:?}"
        );
        assert_eq!(err.status_code(), 500);
        assert_eq!(err.public_detail(), None);
    }
}
