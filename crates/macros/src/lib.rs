//! Procedural macros for the rust-webx framework (package `rust-webx-macros`,
//! imported as `webx_macros`).
//!
//! - `#[get]` / `#[post]` / `#[put]` / `#[delete]` / `#[endpoint]` — route registration
//! - `#[handler]` — handler auto-registration via `inventory`
//! - `#[webx::main]` / `#[webx::main(embed)]` — application entry + asset embedding
//! - `#[webx::embed_assets]` — asset table include for integration tests
//! - `#[derive(WebxRequestMeta)]` — OpenAPI parameter metadata
//! - `#[derive(WebxSchema)]` — OpenAPI component schema metadata for response DTOs
//! - `#[authorize]` — declarative route authorization
//! - `#[display]` / `#[description]` — endpoint name and description resource
//!   references
//! - `#[category]` — optional display grouping for endpoint listings
//!
//! Endpoint text priority is `#[display]` / `#[description]` first, then the
//! `impl` block's `///` doc comment. A doc comment's first line is the name
//! (OpenAPI `summary`); the full comment is the description. When there is no
//! text at all, the name is derived from the request type.
//!
//! `#[display(key = "endpoint.blog.list.name")]` stores a resource key; the
//! translation lives in a resource file and is resolved by the host's
//! `Culture.Default`. `#[display("博客列表")]` stores a literal instead.

mod app_main;
mod endpoint;
mod handler;
mod request_meta;
mod schema;

use proc_macro::TokenStream;
use quote::quote;
use syn::parse_quote;

/// Application entry — ASP.NET Core `Main` analogue (`#[tokio::main]`).
///
/// | Attribute | Baked-in wwwroot |
/// |-----------|------------------|
/// | `#[webx::main]` | No — disk SPA only (`.use_spa` / auto-detect) |
/// | `#[webx::main(embed)]` | Yes — requires `build.rs` `web_root(...).build()` |
///
/// ```ignore
/// // Disk-only (no build.rs embed step)
/// #[webx::main]
/// async fn main() {
///     Host::builder().use_spa("wwwroot").build().run().await.unwrap();
/// }
///
/// // Baked into the binary
/// // build.rs: webx::builder().web_root("wwwroot").build()?;
/// #[webx::main(embed)]
/// async fn main() {
///     Host::builder().use_spa("wwwroot").build().run().await.unwrap();
/// }
/// ```
///
/// - **`web_root` (build.rs)** — which files are compiled into the executable  
/// - **`.use_spa(...)` (runtime)** — disk directory consulted first (operator overrides)  
/// - Without `build.rs` / without `(embed)` — nothing is baked in
#[proc_macro_attribute]
pub fn main(attr: TokenStream, item: TokenStream) -> TokenStream {
    app_main::main_impl(attr, item)
}

/// Include the `OUT_DIR` asset table (for integration tests that never run `main`).
#[proc_macro_attribute]
pub fn embed_assets(attr: TokenStream, item: TokenStream) -> TokenStream {
    app_main::embed_assets_impl(attr, item)
}

// ---------------------------------------------------------------------------
// Route macros: full form + shortcuts
// ---------------------------------------------------------------------------

/// Full form: marks an IRequest impl with HTTP method and route path.
///
/// ```ignore
/// #[endpoint(HttpGet, "/users/{id}")]
/// impl IRequest<UserModel> for GetUserRequest {}
/// ```
#[proc_macro_attribute]
pub fn endpoint(attr: TokenStream, item: TokenStream) -> TokenStream {
    endpoint::endpoint_impl(attr, item)
}

/// Set a per-route request body cap in bytes.
///
/// ```ignore
/// #[post("/v1/files")]
/// #[max_body_size(64 * 1024 * 1024)]
/// impl IRequest<FileInfo> for UploadRequest {}
/// ```
///
/// The limit is applied before request binding and returns `413` when the body
/// exceeds it; routes without the attribute keep the global `App.MaxBodySize`.
/// Only non-multipart bodies are affected (multipart uses `Form.MaxRequestSize`).
#[proc_macro_attribute]
pub fn max_body_size(attr: TokenStream, item: TokenStream) -> TokenStream {
    rewrite_as_hidden(attr, item, "__webx_max_body_size", "max_body_size")
}

/// Internal carrier for [`max_body_size`] — do not use directly.
#[proc_macro_attribute]
pub fn __webx_max_body_size(_attr: TokenStream, item: TokenStream) -> TokenStream {
    item
}

/// Shortcut: registers an IRequest impl at GET /path.
///
/// ```ignore
/// #[get("/users/{id}")]
/// impl IRequest<UserModel> for GetUserRequest {}
/// ```
#[proc_macro_attribute]
pub fn get(attr: TokenStream, item: TokenStream) -> TokenStream {
    endpoint::shortcut_get(attr, item)
}

/// Shortcut: registers an IRequest impl at POST /path.
///
/// ```ignore
/// #[post("/users")]
/// impl IRequest<UserModel> for CreateUserRequest {}
/// ```
#[proc_macro_attribute]
pub fn post(attr: TokenStream, item: TokenStream) -> TokenStream {
    endpoint::shortcut_post(attr, item)
}

/// Shortcut: registers an IRequest impl at PUT /path.
///
/// ```ignore
/// #[put("/users/{id}")]
/// impl IRequest<UserModel> for UpdateUserRequest {}
/// ```
#[proc_macro_attribute]
pub fn put(attr: TokenStream, item: TokenStream) -> TokenStream {
    endpoint::shortcut_put(attr, item)
}

/// Shortcut: registers an IRequest impl at DELETE /path.
///
/// ```ignore
/// #[delete("/users/{id}")]
/// impl IRequest<String> for DeleteUserRequest {}
/// ```
#[proc_macro_attribute]
pub fn delete(attr: TokenStream, item: TokenStream) -> TokenStream {
    endpoint::shortcut_delete(attr, item)
}

// ---------------------------------------------------------------------------
// Handler auto-registration
// ---------------------------------------------------------------------------

/// Auto-registers an IRequestHandler implementation at compile time via inventory.
///
/// Place on `impl IRequestHandler<T, R> for Handler` blocks.
/// The handler struct MUST implement `Default`.
///
/// ```ignore
/// #[handler]
/// #[async_trait]
/// impl IRequestHandler<HelloRequest, String> for HelloHandler {
///     async fn handle(&mut self, _req: HelloRequest) -> ActionResult<String> { ... }
/// }
/// ```
#[proc_macro_attribute]
pub fn handler(attr: TokenStream, item: TokenStream) -> TokenStream {
    handler::handler_impl(attr, item)
}

// ---------------------------------------------------------------------------
// Parameter binding (OpenAPI metadata via WebxRequestMeta derive helpers)
// ---------------------------------------------------------------------------
//
// `frompath`, `fromquery`, `frombody`, `fromform`, `fromfile`, `fromheader`
// and `fromclaim` are helper attributes for `#[derive(WebxRequestMeta)]` — not
// standalone attribute macros (avoids rustc conflicts on struct fields).

/// Registers parameter metadata and the request binder from `#[from*]` fields.
///
/// Markers: `#[frompath]`, `#[fromquery]`, `#[frombody]`, `#[fromform]`,
/// `#[fromfile]`, `#[fromheader("Name")]`, `#[fromclaim("key")]`,
/// `#[fromclient]`. Every marker
/// except `#[frombody]` accepts an optional source key.
///
/// # Identity fields (fail-closed)
///
/// The authenticated identity is a normal request field of type `IdentityUser`.
/// Anonymous access must be declared explicitly, so a request that silently
/// works for anonymous callers cannot happen by accident:
///
/// | Field | Declaration | Anonymous callers |
/// |-------|-------------|-------------------|
/// | `user: IdentityUser` | `#[fromclaim]` | rejected with `401` |
/// | `user: Option<IdentityUser>` | `#[fromclaim(optional)]` | allowed, filled with `None` |
///
/// A bare `#[fromclaim]` on `Option<IdentityUser>` is a compile error, and so is
/// `#[fromclaim(optional)]` on anything else. A request may carry at most one
/// identity field.
///
/// # What the derive actually generates
///
/// For an identity field, the derive implements `RequestUser` by supplying only
/// the required `current_user()` method. The other 13 accessors are **default
/// methods on the `RequestUser` trait**, not generated code: `user_id`,
/// `user_name`, `user_email`, `tenant_id`, `roles`, `permissions`, `is_in_role`,
/// `has_permission`, `require_user` (401 when anonymous), `require_role`
/// (401/403), `require_tenant` (401/403), `require_owner` and
/// `require_same_tenant` (403). They are available after `use webx::RequestUser`;
/// they do not appear as inherent methods on the request struct.
///
/// Unmarked fields follow the request method: `GET`/`HEAD`/`DELETE`/`OPTIONS`
/// bind from the query string, then the route; `POST`/`PUT`/`PATCH` bind from
/// the JSON body, then the form, then the query string. Headers and claims are
/// opt-in only. `#[request(queryall)]` forces unmarked fields to the query.
///
/// The derive also registers the request type's `TypeId`, so OpenAPI resolves
/// its parameter metadata unambiguously — a qualified `self_ty`
/// (`contracts::ListOrdersRequest`) or two same-named request types in
/// different modules/crates never lose or share parameters.
#[proc_macro_derive(
    WebxRequestMeta,
    attributes(
        frompath, fromquery, frombody, fromform, fromfile, fromheader, fromclaim, fromclient,
        validate, request, serde,
        // Aliases for `#[validate(<rule>)]`: a bare rule name is the same rule.
        required, length, range, multiple_of, email, url, uuid, phone, id_card, pattern, one_of,
        starts_with, ends_with, contains, each, nested, eq_field, ne_field, lt_field, le_field,
        gt_field, ge_field, custom
    )
)]
pub fn webx_request_meta(input: TokenStream) -> TokenStream {
    request_meta::derive_request_meta(input)
}

/// `#[derive(WebxSchema)]` — describe a response DTO's JSON shape for OpenAPI.
///
/// The derive registers a `webx::SchemaEntry` for the type so the OpenAPI
/// generator can emit a real `components.schemas` entry (`properties`,
/// `required`, `nullable`, `enum`, nested `$ref`s, `allOf` for
/// `#[serde(flatten)]`) instead of the placeholder object.
///
/// ```ignore
/// #[derive(serde::Serialize, webx::WebxSchema)]
/// #[serde(rename_all = "camelCase")]
/// pub struct UserView {
///     pub id: u64,
///     pub display_name: String,
///     #[serde(skip_serializing_if = "Option::is_none")]
///     pub tenant_id: Option<String>,
/// }
/// ```
///
/// * Serde's serialize-side attributes are honored: `rename`, `rename_all`
///   (including `serialize = "..."`), `skip`, `skip_serializing`,
///   `skip_serializing_if`, `flatten`.
/// * `Option<T>` is `nullable: true`; it stays `required` unless
///   `skip_serializing_if` can drop the key (serialization semantics).
/// * Field and type doc comments become `description`.
/// * Supported shapes: named-field structs, single-field newtypes and unit
///   enums. Framework wrappers `Vec<T>`, `Option<T>`, `HashMap<K, V>`,
///   `PagedResult<T>`, `OperationResult<T>` and `CursorPage<T>` are expanded
///   automatically, both in fields and in route response types.
/// * `#[webx_schema(name = "...")]` overrides the component key.
///
/// Generic DTOs, data-carrying enums and tagged enums are rejected at compile
/// time (the type would need a schema that cannot be registered per
/// monomorphization). Types without the derive keep the explicitly marked
/// placeholder component (`x-webx-placeholder: true`).
#[proc_macro_derive(WebxSchema, attributes(webx_schema, serde))]
pub fn webx_schema(input: TokenStream) -> TokenStream {
    schema::derive_schema(input)
}

// ---------------------------------------------------------------------------
// Declaration macros
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Authorization attribute (declarative, handled by emit_endpoint)
// ---------------------------------------------------------------------------

/// Declares authorization requirements on a route.
///
/// Each attribute is one rule and **every** rule must be satisfied. Inside a
/// rule, `roles` / `permissions` are any-of lists and the two dimensions are
/// ANDed; a bare `#[authorize]` requires a valid authenticated principal.
///
/// ```ignore
/// #[get("/api/users")]
/// #[authorize(role = "admin")]
/// impl IRequest<Vec<UserModel>> for ListUsersRequest {}
///
/// #[get("/api/auth/me")]
/// #[authorize]
/// impl IRequest<UserView> for AuthMeRequest {}
///
/// // Either role is enough.
/// #[get("/api/reports")]
/// #[authorize(roles = ["admin", "auditor"])]
/// impl IRequest<Vec<Report>> for ListReportsRequest {}
///
/// // Both rules must hold: admin role and the export permission.
/// #[post("/api/reports/export")]
/// #[authorize(role = "admin")]
/// #[authorize(permission = "reports:export")]
/// impl IRequest<Response> for ExportReportsRequest {}
///
/// // Dynamic mode: the static gate only requires authentication; the declared
/// // rules are handed to the registered `IDynamicAuthorizer` to decide (e.g. a
/// // database-backed permission check). `dynamic` combines with role/permission,
/// // and makes the whole endpoint dynamic when mixed with other `#[authorize]`s.
/// #[delete("/api/orders/{id}")]
/// #[authorize(dynamic, permission = "order.delete")]
/// impl IRequest<()> for DeleteOrderRequest {}
///
/// // Tenant gate: the framework requires an authenticated principal with a
/// // tenant claim before dispatch. It is enforced even in dynamic mode and is
/// // visible in `IEndpointCatalog`, so permission tooling can read it.
/// #[post("/api/orders")]
/// #[authorize(permission = "tenant.order.write", tenant)]
/// impl IRequest<OrderModel> for CreateOrderRequest {}
/// ```
#[proc_macro_attribute]
pub fn authorize(attr: TokenStream, item: TokenStream) -> TokenStream {
    // Rewrite to a hidden attribute so the declaration survives either order:
    // `#[authorize]` above `#[get]` expands first and would otherwise be
    // invisible to the route macro. Same mechanism as `#[display]`.
    rewrite_as_hidden(attr, item, "__webx_authorize", "authorize")
}

/// Internal carrier for [`authorize`] — do not use directly.
#[doc(hidden)]
#[proc_macro_attribute]
pub fn __webx_authorize(_attr: TokenStream, item: TokenStream) -> TokenStream {
    item
}

// ---------------------------------------------------------------------------
// Endpoint text attributes (declarative, handled by emit_endpoint)
// ---------------------------------------------------------------------------

/// Declares an endpoint's display name as a resource reference.
///
/// `#[display("literal")]` is a fixed name. `#[display(key = "...")]` resolves
/// the key from the host's resource files; `text` supplies a literal fallback
/// when the key is absent. Localization is a host-wide culture setting, not one
/// attribute per language.
///
/// ```ignore
/// #[get("/api/blog")]
/// #[display(key = "endpoint.blog.list.name", text = "博客模块-博客列表")]
/// impl IRequest<Vec<BlogModel>> for ListBlogRequest {}
/// ```
#[proc_macro_attribute]
pub fn display(attr: TokenStream, item: TokenStream) -> TokenStream {
    rewrite_as_hidden(attr, item, "__webx_display", "display")
}

/// Declares an endpoint's long description as a resource reference.
///
/// Takes priority over the impl block's `///` doc comment. Accepts the same
/// forms as [`display`].
///
/// ```ignore
/// #[get("/api/blog")]
/// #[description(key = "endpoint.blog.list.description")]
/// impl IRequest<Vec<BlogModel>> for ListBlogRequest {}
/// ```
#[proc_macro_attribute]
pub fn description(attr: TokenStream, item: TokenStream) -> TokenStream {
    rewrite_as_hidden(attr, item, "__webx_description", "description")
}

/// Declares an optional display grouping for the endpoint.
///
/// The category is metadata for endpoint listings (permission trees, admin
/// navigation, OpenAPI tags); it does not affect routing or authorization.
/// It accepts the same forms as [`display`].
///
/// ```ignore
/// #[get("/api/blog")]
/// #[category("博客模块")]
/// impl IRequest<Vec<BlogModel>> for ListBlogRequest {}
/// ```
#[proc_macro_attribute]
pub fn category(attr: TokenStream, item: TokenStream) -> TokenStream {
    rewrite_as_hidden(attr, item, "__webx_category", "category")
}

/// Rewrite an endpoint-text attribute into a hidden attribute the route macro
/// can read regardless of declaration order.
///
/// Attribute macros expand outermost-first, so a `#[display]` above `#[post]`
/// runs first and would otherwise be invisible to the route macro. Carrying the
/// same arguments on `#[webx::__webx_display(...)]` lets the route macro read it
/// in either order; the hidden attribute is a no-op passthrough afterwards.
fn rewrite_as_hidden(
    attr: TokenStream,
    item: TokenStream,
    hidden: &str,
    public: &str,
) -> TokenStream {
    let mut item_impl: syn::ItemImpl = match syn::parse(item) {
        Ok(item_impl) => item_impl,
        Err(_) => {
            return syn::Error::new(
                proc_macro2::Span::call_site(),
                format!("`#[{public}]` must be placed on the `impl` block of a route"),
            )
            .to_compile_error()
            .into()
        }
    };

    let hidden = syn::Ident::new(hidden, proc_macro2::Span::call_site());
    let args = proc_macro2::TokenStream::from(attr);
    let hidden_attr: syn::Attribute = parse_quote!(#[::webx::#hidden(#args)]);
    item_impl.attrs.push(hidden_attr);

    quote!(#item_impl).into()
}

/// Internal carrier for [`display`] — do not use directly.
#[doc(hidden)]
#[proc_macro_attribute]
pub fn __webx_display(_attr: TokenStream, item: TokenStream) -> TokenStream {
    item
}

/// Internal carrier for [`description`] — do not use directly.
#[doc(hidden)]
#[proc_macro_attribute]
pub fn __webx_description(_attr: TokenStream, item: TokenStream) -> TokenStream {
    item
}

/// Internal carrier for [`category`] — do not use directly.
#[doc(hidden)]
#[proc_macro_attribute]
pub fn __webx_category(_attr: TokenStream, item: TokenStream) -> TokenStream {
    item
}
