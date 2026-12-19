//! Host builder and hyper server integration.
//!
//! Includes built-in exception middleware: errors produced by endpoints
//! are caught and converted to well-formed HTTP error responses using
//! `Error::status_code()`.

use rust_dix::{IServiceResolverExt, ServiceCollection, ServiceProvider};
use webx_core::app::IHost;
use webx_core::auth::IAuthenticationScheme;
use webx_core::config::{self, AppOptions};
use webx_core::error::{Error, IErrorResponseWriter, Result};
use webx_core::handler::IHostedService;
use webx_core::hosted::BackgroundServiceSpec;
use webx_core::hosted::{CancellationToken, ShutdownToken};
use webx_core::localization::{IStringLocalizer, LocalizationOptions, StringLocalizer};
use webx_core::mediator::IEventPublisher;
use webx_core::metrics::{Gauge, IMeter, NoopMeter};
use webx_core::middleware::IMiddleware;
use webx_core::mode::AppMode;
use webx_core::route::catalog::{EndpointCatalog, IEndpointCatalog};
use webx_core::routing::{HttpMethod, IEndpoint};
use webx_core::security::{ISessionStore, ITokenIssuer};

use crate::auth::{AuthenticationMiddleware, JwtScheme};
use crate::auth_cookie::SESSION_COOKIE_SCHEME_NAME;
use crate::auth_jwt::{JwtAuth, JwtKeySet, JwtSecret, JwtTokenIssuer, JwtValidation};
use crate::cors::{CorsConfig, CorsMiddleware};
use crate::csrf::{CsrfConfig, CsrfMiddleware};
use crate::endpoint::{StaticHtmlEndpoint, StaticJsonEndpoint, StubEndpoint};
use crate::health::{
    HealthCheckEndpoint, HealthCheckRegistry, HealthCheckSpec, IReadinessContributor,
    IStartupWarmup, StartupEndpoint,
};
use crate::memory_cache::{CacheOptions, MemoryCache};
use crate::metrics::{HttpMetrics, MetricsEndpoint, MetricsMiddleware};
use crate::openapi::{OpenApiEndpoint, OpenApiExposure};
use crate::pipeline::MiddlewarePipeline;
use crate::rate_limit::RateLimitMiddleware;
use jsonwebtoken::DecodingKey;
use webx_core::route::scan::RouteEntry;
use webx_core::DispatchRuntime;
use webx_openapi::{generate_openapi_spec, APIUI_HTML};
use webx_spa::{EmbeddedAssets, SpaMiddleware, SpaSource};

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// The only entry of `values`, when the list holds exactly one.
///
/// A one-element `Jwt.Issuers` / `Jwt.Audiences` list is the multi-value
/// spelling of the single-value key, so the host's own minted token carries the
/// same claim either way. A longer list cannot name the host itself, and picking
/// one entry would be a guess.
fn single_entry(values: &[String]) -> Option<String> {
    match values {
        [value] => Some(value.clone()),
        _ => None,
    }
}

/// Returns true when the JWT secret is missing, too short, or a known placeholder.
fn is_weak_jwt_secret(secret: &str) -> bool {
    secret.is_empty()
        || secret.len() < 32
        || secret.contains("change-in-production")
        || secret.contains("please-change")
        || secret.contains("demo-secret")
        || secret.contains("dev-secret")
}

/// Log where the SPA files come from and which embedded files are overridden.
///
/// Overrides are the point of the feature, but a stale one silently defeats an
/// updated build, so the list is logged instead of waiting to be discovered.
fn log_spa_source(spa: &SpaMiddleware) {
    tracing::info!("[Host] SPA root: {}", spa.resolved_root().display());
    let Some(assets) = spa.embedded() else {
        return;
    };
    tracing::info!(
        "[Host] Embedded assets: {} files, {:.1} MiB embedded ({:.1} MiB uncompressed), built from `{}`",
        assets.len(),
        assets.total_bytes() as f64 / (1024.0 * 1024.0),
        assets.total_raw_bytes() as f64 / (1024.0 * 1024.0),
        assets.root(),
    );
    let shadowed = assets.shadowed_by(spa.resolved_root());
    if !shadowed.is_empty() {
        tracing::warn!(
            "[Host] {} embedded file(s) are overridden on disk: {}. \
             An override older than the current build stays in effect until it is \
             updated or deleted.",
            shadowed.len(),
            shadowed.join(", "),
        );
    }
}

/// Layer a compiled-in table under `source` when one was registered.
///
/// Opt-in is `#[webx::main(embed)]` (plus `build.rs` `web_root`).
/// `use_spa` names the disk overlay; without it, the table's build-time root
/// is used as the overlay path.
fn with_embedded_assets(
    source: Option<SpaSource>,
    assets: Option<EmbeddedAssets>,
) -> Option<SpaSource> {
    let Some(assets) = assets else {
        return source;
    };
    let overlay_root = match source.as_ref() {
        Some(existing) => existing.disk_root().to_string(),
        None => assets.root().to_string(),
    };
    Some(SpaSource::Embedded {
        assets,
        overlay_root,
    })
}

/// Shutdown signal shared by the host, its handle and every listener.
///
/// `watch` (not `Notify`) because a signal must not be lost: `Notify::notify_waiters`
/// drops the wakeup when no listener is parked yet, which is exactly the case in
/// the documented "spawn(run) then handle.shutdown()" pattern. A `watch` keeps
/// the `true` value, so a listener that subscribes later still sees it.
type ShutdownSignal = Arc<tokio::sync::watch::Sender<bool>>;

/// Bound on `IHostedService::start` during host startup.
const HOSTED_START_TIMEOUT_SECS: u64 = 30;
/// Bound on `IHostedService::stop` during graceful shutdown.
const HOSTED_STOP_TIMEOUT_SECS: u64 = 30;

pub struct Host {
    provider: Arc<ServiceProvider>,
    dispatch_runtime: Arc<DispatchRuntime>,
    pub options: AppOptions,
    /// Endpoint metadata for this host, built once from the compile-time routes.
    endpoints: Arc<dyn IEndpointCatalog>,
    /// Resolves endpoint resource keys for the host's configured culture.
    localizer: Arc<dyn IStringLocalizer>,
    /// 2.0 execution engine state (workers, router, pipeline).
    engine: Arc<webx_engine::Shared>,
    /// Kept for introspection; the middleware already holds its own copy.
    #[allow(dead_code)]
    spa_source: Option<SpaSource>,
    shutdown: ShutdownSignal,
    /// Hosted services that are started on host start
    /// and stopped on graceful shutdown.
    hosted_services: Arc<Vec<Arc<dyn IHostedService>>>,
    /// Set once the hosted services were stopped: shutdown stops them as soon as
    /// the signal arrives (before connections drain), and the teardown path calls
    /// in again; both go through this cell so `stop()` runs exactly once.
    hosted_stopped: Arc<tokio::sync::OnceCell<()>>,
    /// Cancelled when the host starts graceful shutdown; registered in DI as
    /// [`ShutdownToken`] so long-lived SSE responses can end cleanly.
    shutdown_token: CancellationToken,
    /// Single-use lifecycle state; see [`HostState`].
    state: std::sync::atomic::AtomicU8,
    /// Whether this host serves the direct (non-mediated) dispatch path.
    /// Decided per host from its own DI registrations, never from global state.
    direct_dispatch_enabled: bool,
    /// Listener-level transport backends started with the host (2.9).
    http_transports: Vec<Arc<dyn webx_engine::IHttpTransport>>,
    /// Health/readiness registry shared with the probe endpoints.
    health_registry: Arc<HealthCheckRegistry>,
    /// Set once startup completed (hosted services started, startup stable).
    /// Drives `/health/startup`; once true it never reverts.
    startup_completed: Arc<AtomicBool>,
    /// Startup warmup hooks carried from the builder; run before the startup
    /// probe passes. Empty by default.
    startup_warmups: Arc<Vec<Arc<dyn IStartupWarmup>>>,
    /// Gauge for the draining state (`0` serving, `1` draining); no labels, so
    /// the series count stays fixed. Resolved from the registered meter, falling
    /// back to the no-op meter when none is registered.
    draining_gauge: Arc<dyn Gauge>,
    /// D-04 structured startup report ( dix snapshot + host enrichment ).
    /// Carries no secret material; secret sources keep a source label and an
    /// opaque truncated fingerprint only.
    startup_report: rust_dix::StartupReport,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HostState {
    Built,
    Running,
    Disposed,
    Failed,
}

impl HostState {
    fn load(self) -> u8 {
        self as u8
    }
}

/// Cancellation guard for one host run.
struct HostRunGuard<'a> {
    host: &'a Host,
    armed: bool,
}

impl<'a> HostRunGuard<'a> {
    fn new(host: &'a Host) -> Self {
        Self { host, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for HostRunGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.host
                .state
                .store(HostState::Failed.load(), Ordering::Release);
            self.host.request_immediate_shutdown();
        }
    }
}

/// Factory for a user-registered middleware.
type MiddlewareFactory = Box<dyn Fn() -> Arc<dyn IMiddleware> + Send + Sync>;

/// A deferred service registration.
///
/// Receives the fully merged [`AppOptions`] — including a resolved
/// `Jwt.SecretFile` — so a registration that constructs a security primitive
/// reads the same configuration the host itself uses.
type ServiceConfig = Box<dyn FnOnce(ServiceCollection, &AppOptions) -> ServiceCollection + Send>;

/// A user middleware waiting to be placed in the pipeline at its slot.
///
/// Build one with [`MiddlewareSpec::new`] (a `Default` middleware type) or
/// [`MiddlewareSpec::factory`] (a custom constructor), then place it with
/// [`MiddlewareSpec::at`] and register it through
/// [`HostBuilder::use_middleware`].
pub struct MiddlewareSpec {
    slot: webx_core::middleware::MiddlewareSlot,
    factory: MiddlewareFactory,
}

impl MiddlewareSpec {
    /// A middleware created with `M::default()` in the default `AfterAuth` slot.
    pub fn new<M: IMiddleware + Default + 'static>() -> Self {
        Self {
            slot: webx_core::middleware::MiddlewareSlot::AfterAuth,
            factory: Box::new(|| Arc::new(M::default()) as Arc<dyn IMiddleware>),
        }
    }

    /// A middleware created by a custom factory in the default `AfterAuth` slot.
    pub fn factory<F>(factory: F) -> Self
    where
        F: Fn() -> Arc<dyn IMiddleware> + Send + Sync + 'static,
    {
        Self {
            slot: webx_core::middleware::MiddlewareSlot::AfterAuth,
            factory: Box::new(factory),
        }
    }

    /// Place the middleware in a specific pipeline slot.
    pub fn at(mut self, slot: webx_core::middleware::MiddlewareSlot) -> Self {
        self.slot = slot;
        self
    }
}

#[allow(clippy::type_complexity)]
pub struct HostBuilder {
    service_configs: Vec<ServiceConfig>,
    mode: AppMode,
    openapi_exposure: OpenApiExposure,
    spa_source: Option<SpaSource>,
    spa_disabled: bool,
    options_modifiers: Vec<Box<dyn FnOnce(&mut AppOptions) + Send>>,
    cors_config: Option<CorsConfig>,
    auth_enabled: bool,
    /// Additional authentication schemes, tried before the JWT scheme.
    auth_schemes: Vec<Arc<dyn IAuthenticationScheme>>,
    /// Clock override (2.4-5); `None` registers [`webx_core::time::SystemClock`].
    clock: Option<Arc<dyn webx_core::time::IClock>>,
    /// TURN/STUN override; `None` derives it from the `Turn` config section.
    turn_config: Option<webx_core::realtime::TurnRestConfig>,
    /// Optional per-path scheme allow-lists; first matching prefix wins.
    auth_route_policies: Vec<(String, Vec<&'static str>)>,
    /// Required audiences/scopes per route-group prefix (W-04 resource server).
    route_access_policies: Vec<(String, crate::resource_access::RouteAccessPolicy)>,
    /// Revocation listeners registered through `add_revocation_listener`.
    revocation_listeners: Vec<Arc<dyn webx_core::security::IRevocationListener>>,
    /// Explicit JWT verification settings; `None` derives them from `Jwt`.
    jwt_validation: Option<JwtValidation>,
    /// Double-submit CSRF protection for cookie-authenticated requests.
    csrf: Option<CsrfConfig>,
    localization: Option<LocalizationOptions>,
    health_registry: Arc<HealthCheckRegistry>,
    /// Startup warmup hooks run after hosted services start and before the
    /// startup probe passes. Empty by default: zero behavior change.
    startup_warmups: Vec<Arc<dyn IStartupWarmup>>,
    /// Middlewares registered through the builder, kept with their slot so
    /// ordering does not depend on DI enumeration order.
    middleware_specs: Vec<MiddlewareSpec>,
    /// Error writers registered through the builder, tried in order.
    error_writers: Vec<Arc<dyn IErrorResponseWriter>>,
    /// Named outbound clients registered through `add_http_client`.
    http_clients: Vec<(String, Arc<dyn webx_client::IHttpClient>)>,
    /// Event transport registered through `use_event_publisher`; `None` keeps
    /// the default in-memory queue that `add_mediator()` wires.
    event_publisher: Option<Arc<dyn IEventPublisher>>,
    /// Route allow-list by call-site module path; `None` registers every
    /// compiled route (the pre-2.2 behavior).
    route_sources: Option<Vec<&'static str>>,
    /// Listener-level transport backends started with the host (2.9).
    http_transports: Vec<Arc<dyn webx_engine::IHttpTransport>>,
    /// Whether `Host::build` scans the route inventory at all (default `true`).
    inventory_routes: bool,
    /// WebSocket routes registered through `use_websocket`.
    websockets: Vec<(
        &'static str,
        Arc<dyn webx_core::realtime::IWebSocketHandler>,
    )>,
    /// Per-connection WebSocket limits (backpressure, rates, frame size, idle).
    websocket_limits: webx_core::realtime::WebSocketLimits,
    /// Browser origins allowed to open a WebSocket session (empty = no check).
    websocket_origins: Vec<String>,
    /// Admission limits (tenant/user quota, handshake rate limit) for realtime
    /// connections; `None` keeps the historical no-check behavior.
    realtime_admission: Option<webx_core::realtime::RealtimeAdmissionLimits>,
    /// Explicit real-time replay log; `None` keeps the in-memory default when
    /// the host has WebSocket routes.
    realtime_event_store: Option<Arc<dyn webx_core::realtime::IRealtimeEventStore>>,
    /// Presence observers registered through `use_presence_observer`.
    presence_observers: Vec<Arc<dyn webx_core::realtime::IPresenceObserver>>,
    /// Explicit rate-limit store for the pre-authentication middleware.
    rate_limit_limiter: Option<Arc<dyn webx_core::rate_limit::IRateLimiter>>,
    /// Per-route/subject rate-limit policy installed after authentication.
    rate_limit_policy: Option<webx_core::rate_limit::RateLimitPolicy>,
    /// Explicit idempotency store (overrides the `Idempotency` section).
    idempotency: Option<(
        Arc<dyn webx_core::idempotency::IIdempotencyStore>,
        std::time::Duration,
    )>,
    /// Opt back into the pre-1.0 lenient root-scope behavior (rust-dix 0.7).
    /// Migration-only: 1.0 defaults to strict scope validation.
    lenient_scope_validation: bool,
}

/// Everything `prepare` collects before the DI provider is built.
///
/// Splitting at the provider boundary is what lets `try_build` and
/// `try_build_async` share the whole assembly (options, host defaults, pipeline,
/// router) while choosing rust-dix's sync or async provider builder.
struct PreparedHost {
    builder: HostBuilder,
    svc: ServiceCollection,
    provider_options: rust_dix::ServiceProviderOptions,
    options: AppOptions,
    endpoints: Arc<dyn IEndpointCatalog>,
    localizer: Arc<dyn IStringLocalizer>,
    handler_cache: Arc<webx_core::route::scan::HandlerCache>,
    /// Host shutdown token, created before the DI provider so it can be
    /// registered as a service instance.
    shutdown_token: CancellationToken,
    /// D-04 dix base snapshot, enriched during assembly.
    startup_report: rust_dix::StartupReport,
}

#[allow(clippy::type_complexity)]
pub struct HostAppBuilder {
    options_modifiers: Vec<Box<dyn FnOnce(&mut AppOptions) + Send>>,
}

impl HostAppBuilder {
    fn new() -> Self {
        Self {
            options_modifiers: Vec::new(),
        }
    }

    /// Set fields on this host's [`AppOptions`] (the app-options slot).
    ///
    /// The only way to reach this builder is [`HostBuilder::configure`]:
    /// `.configure(|app| app.options(|o| ...))`. Closures run in chain order
    /// when the host is built, so a later write overrides an earlier one.
    ///
    /// **Slot:** `configure` — `AppOptions` only; never DI registration.
    pub fn options<F>(&mut self, f: F)
    where
        F: FnOnce(&mut AppOptions) + Send + 'static,
    {
        self.options_modifiers.push(Box::new(f));
    }
}

/// Bind `section` once, apply `modify`, and register the three options instances.
///
/// This is the single registration path behind [`HostBuilder::add_options`],
/// [`HostBuilder::add_options_with`] and [`HostBuilder::watch_options_file`].
/// The monitor is returned so a watcher publishes into the exact instance that
/// is registered: registering the snapshot and the monitor from two places
/// would put a second, silently overriding monitor in the container while the
/// poller updated the first one.
fn register_options_instances<T, F>(
    svc: ServiceCollection,
    mode: AppMode,
    section: &str,
    modify: F,
) -> (
    ServiceCollection,
    Arc<webx_core::options_monitor::OptionsMonitor<T>>,
)
where
    T: for<'de> serde::Deserialize<'de> + Default + Send + Sync + 'static,
    F: FnOnce(&mut T) + Send + 'static,
{
    let appsettings = config::load_appsettings(mode).unwrap_or_default();
    let mut bound: T = config::bind_config(&appsettings, section);
    modify(&mut bound);
    let monitor = Arc::new(webx_core::options_monitor::OptionsMonitor::new(bound));
    let port: Arc<dyn webx_core::options_monitor::IOptionsMonitor<T>> = monitor.clone();
    let snapshot = monitor.current();
    (
        svc.instance(snapshot)
            .instance(Arc::clone(&monitor))
            .instance(port),
        monitor,
    )
}

impl HostBuilder {
    pub fn new() -> Self {
        Self {
            service_configs: Vec::new(),
            // 默认从 `APP_ENV` 环境变量解析运行模式；未设置时为 Production。
            // 应用可通过 `.mode()` 显式覆盖（本机开发通常设 APP_ENV=Development）。
            mode: AppMode::from_env(),
            openapi_exposure: OpenApiExposure::default(),
            spa_source: None,
            spa_disabled: false,
            options_modifiers: Vec::new(),
            cors_config: None,
            auth_enabled: false,
            auth_schemes: Vec::new(),
            clock: None,
            turn_config: None,
            auth_route_policies: Vec::new(),
            route_access_policies: Vec::new(),
            revocation_listeners: Vec::new(),
            jwt_validation: None,
            csrf: None,
            localization: None,
            health_registry: HealthCheckRegistry::new(),
            startup_warmups: Vec::new(),
            middleware_specs: Vec::new(),
            error_writers: Vec::new(),
            http_clients: Vec::new(),
            event_publisher: None,
            route_sources: None,
            inventory_routes: true,
            http_transports: Vec::new(),
            websockets: Vec::new(),
            websocket_limits: webx_core::realtime::WebSocketLimits::default(),
            websocket_origins: Vec::new(),
            realtime_admission: None,
            realtime_event_store: None,
            presence_observers: Vec::new(),
            rate_limit_limiter: None,
            rate_limit_policy: None,
            idempotency: None,
            lenient_scope_validation: false,
        }
    }

    /// Add a listener-level transport backend (2.9).
    ///
    /// The backend is started with the host and receives the engine's
    /// [`webx_engine::TransportRuntime`] (shared pipeline state and shutdown
    /// signal), so it serves the same routes, middleware and errors as the
    /// hyper HTTP/1.1+2 listeners. Use this for HTTP/3 or any other transport
    /// model without changing application code.
    pub fn use_http_transport(mut self, transport: Arc<dyn webx_engine::IHttpTransport>) -> Self {
        self.http_transports.push(transport);
        self
    }

    /// Defer service registration until host build.
    ///
    /// The closure runs during [`Self::try_build`] / [`Self::try_build_async`],
    /// after configuration has been merged and `Jwt.SecretFile` resolved, and
    /// before the host's own defaults are registered. Use
    /// [`Self::register_with_options`] when the registration itself needs the
    /// final [`AppOptions`].
    pub fn register<F>(self, f: F) -> Self
    where
        F: FnOnce(ServiceCollection) -> ServiceCollection + Send + 'static,
    {
        self.register_with_options(move |svc, _options| f(svc))
    }

    /// Like [`Self::register`], but the closure also receives the final
    /// [`AppOptions`].
    ///
    /// `options` is the appsettings / environment /
    /// `configure(|app| app.options(..))` merge **after** `Jwt.SecretFile` was
    /// resolved into `Jwt.Secret`. A custom
    /// [`ITokenIssuer`] can therefore be
    /// built from exactly the key the host's JWT middleware verifies with — no
    /// second read of the secret file, no empty-key signature in a
    /// `SecretFile`-only deployment:
    ///
    /// ```ignore
    /// use std::time::Duration;
    ///
    /// Host::builder()
    ///     .use_authentication()
    ///     .register_with_options(|svc, options| {
    ///         let issuer = JwtTokenIssuer::from_secret(
    ///             options.jwt.secret.as_bytes(),
    ///             Duration::from_secs(3600),
    ///         );
    ///         svc.try_add_singleton::<dyn ITokenIssuer>(move |_| Arc::new(issuer))
    ///     })
    ///     .build()
    /// ```
    ///
    /// If the issuer is created lazily by a DI factory instead, resolve
    /// [`JwtSecret`]: the host registers it before
    /// these closures, and a missing value means no secret was configured
    /// (resolving it fails the provider build rather than signing with `""`).
    pub fn register_with_options<F>(mut self, f: F) -> Self
    where
        F: FnOnce(ServiceCollection, &AppOptions) -> ServiceCollection + Send + 'static,
    {
        self.service_configs.push(Box::new(f));
        self
    }

    /// Register a business-domain module ([`rust_dix::IModule`]) on this host.
    ///
    /// Builder-style, no `add_` prefix. The module's `register` runs in the same
    /// `register` slot as [`Self::register`], preserving builder call order; its
    /// declared `requires` / `forbids` capabilities and any `provide(...)`
    /// registrations participate in rust-dix's startup capability validation
    /// (`build` / `build_async`), which reports every missing, forbidden or
    /// duplicate capability in one error.
    ///
    /// A host that never calls `module(...)` keeps the existing `register`
    /// behavior exactly.
    ///
    /// ```ignore
    /// const CAP_REDIS: rust_dix::Capability = rust_dix::Capability::of("redis");
    ///
    /// struct ImModule;
    /// impl rust_dix::IModule for ImModule {
    ///     fn name(&self) -> &'static str { "im" }
    ///     fn register(&self, services: &mut ServiceCollection) {
    ///         services.provide(CAP_REDIS);
    ///     }
    /// }
    ///
    /// Host::builder().module(ImModule).build();
    /// ```
    pub fn module<M>(mut self, module: M) -> Self
    where
        M: rust_dix::IModule + 'static,
    {
        self.service_configs
            .push(Box::new(move |mut svc, _options| {
                svc.module(module);
                svc
            }));
        self
    }

    /// Attach the host-process assembly profile ([`rust_dix::HostProfile`]):
    /// its `name` plus required/forbidden capability lists.
    ///
    /// Plain data; validated together with module capabilities at provider
    /// build time. Missing required, forbidden-provided and duplicate-provide
    /// problems are reported together in one startup error.
    pub fn profile(mut self, profile: rust_dix::HostProfile) -> Self {
        self.service_configs
            .push(Box::new(move |mut svc, _options| {
                svc.profile(profile);
                svc
            }));
        self
    }

    /// Replace the default in-memory event transport.
    ///
    /// `IMediator::publish` only hands an encoded
    /// [`EventMessage`](webx_core::mediator::EventMessage) to this
    /// port; it never waits for handlers. A Redis / NATS / RabbitMQ adapter
    /// implements [`IEventPublisher`] and forwards `event_name` + `payload` to
    /// the broker, then runs its consumer loop against
    /// [`EventDispatcher`](webx_core::mediator::EventDispatcher) to route
    /// messages back to the same `#[handler]` event handlers.
    ///
    /// ```ignore
    /// Host::builder()
    ///     .use_event_publisher(Arc::new(RedisEventPublisher::new(redis)))
    ///     .register(|svc| svc.add_mediator())
    ///     .build()
    /// ```
    ///
    /// When set, the default in-memory publisher is not registered (and its
    /// worker, if `add_mediator()` already queued it, has no producer).
    pub fn use_event_publisher(mut self, publisher: Arc<dyn IEventPublisher>) -> Self {
        self.event_publisher = Some(publisher);
        self
    }

    /// Configure this host's [`AppOptions`] (the app-options slot).
    ///
    /// The closure receives a [`HostAppBuilder`]; its only field-level entry is
    /// [`HostAppBuilder::options`]:
    ///
    /// ```ignore
    /// Host::builder()
    ///     .configure(|app| app.options(|o| o.metrics.enabled = false))
    ///     .build();
    /// ```
    ///
    /// `configure` never touches DI — use [`Self::register`] for the object
    /// graph. Successive calls run in chain order, so the last write wins.
    ///
    /// **Slot:** `configure` — `AppOptions` only.
    pub fn configure<F>(mut self, f: F) -> Self
    where
        F: FnOnce(&mut HostAppBuilder) + Send + 'static,
    {
        let mut builder = HostAppBuilder::new();
        f(&mut builder);
        self.options_modifiers
            .append(&mut builder.options_modifiers);
        self
    }

    pub fn mode(mut self, mode: AppMode) -> Self {
        self.mode = mode;
        self
    }

    /// Choose who may fetch the built-in OpenAPI document endpoints
    /// (`/api/openapi.json`, `/api/openapi.html`).
    ///
    /// * [`OpenApiExposure::Development`] (default) keeps the 2.12.0 behaviour:
    ///   mounted only when the host runs in [`AppMode::Development`].
    /// * [`OpenApiExposure::Internal`] mounts the endpoints in every mode and
    ///   requires an authenticated principal (a service token is enough);
    ///   anonymous requests receive `401 invalid_token` with a `Bearer`
    ///   challenge. The host must configure authentication
    ///   ([`Self::use_authentication`] or [`Self::add_authentication_scheme`]),
    ///   otherwise startup fails. Layer audience/scope requirements with
    ///   [`Self::use_route_access`] on `/api/openapi` when needed.
    /// * [`OpenApiExposure::Off`] never mounts the endpoints.
    ///
    /// ```ignore
    /// Host::builder()
    ///     .mode(AppMode::Production)
    ///     .use_authentication()
    ///     .openapi_exposure(OpenApiExposure::Internal)
    ///     .build();
    /// ```
    pub fn openapi_exposure(mut self, exposure: OpenApiExposure) -> Self {
        self.openapi_exposure = exposure;
        self
    }

    /// Keep the pre-1.0 (rust-dix 0.7) lenient root-scope behavior.
    ///
    /// 1.0 defaults to **strict** scope validation (MEDI `ValidateScopes = true`):
    /// resolving a Scoped service from the root `ServiceProvider` returns
    /// [`webx::Error::di`](webx_core::error::Error::di) instead of silently caching it on the
    /// root. Existing code that resolves Scoped services from
    /// `host.provider()` can opt back in here while it migrates to explicit
    /// scopes (`provider.scope()` / `get_owned`) — see the migration notes in
    /// `CHANGELOG.md`.
    pub fn lenient_scope_validation(mut self) -> Self {
        self.lenient_scope_validation = true;
        self
    }

    /// Bind a configuration section once and register all three injection forms.
    ///
    /// The section is read from the merged appsettings (base file + `{Mode}`
    /// overlay + `APP__` environment overrides) when the host is built, bound to
    /// `T` once, and then registered for every injection style:
    ///
    /// * `Arc<T>` — the frozen startup snapshot, for code that never reloads;
    /// * `Arc<OptionsMonitor<T>>` — the concrete holder; calling
    ///   [`OptionsMonitor::set`](webx_core::options_monitor::OptionsMonitor::set)
    ///   or `replace` on it publishes a new snapshot;
    /// * `Arc<dyn IOptionsMonitor<T>>` — the port, for handlers/services.
    ///
    /// All three start from the same bound value. Without a publisher
    /// ([`HostBuilder::watch_options_file`] or a custom
    /// `PeriodicBackgroundService`) the snapshot never changes: `Arc<T>` is
    /// immutable by construction, and the monitor only changes when something
    /// calls `set` / `replace` on it.
    ///
    /// Use [`Self::add_options_with`] when the deployment needs a code-level
    /// override applied after binding.
    ///
    /// ```ignore
    /// Host::builder()
    ///     .add_options::<SiteConfig>("Site")
    ///     .build()
    /// ```
    ///
    /// **Slot:** `add_options*` — one configuration section bound to one `T`.
    pub fn add_options<T>(self, section: &str) -> Self
    where
        T: for<'de> serde::Deserialize<'de> + Default + Send + Sync + 'static,
    {
        let mode = self.mode;
        let section = section.to_string();
        self.register(move |svc| {
            tracing::info!(
                "[Host] add_options<{}>(\"{}\") registered",
                std::any::type_name::<T>(),
                section
            );
            register_options_instances::<T, _>(svc, mode, &section, |_| {}).0
        })
    }

    /// Bind `section`, apply a code-level override, and register all three
    /// injection forms.
    ///
    /// Same contract as [`Self::add_options`], plus `f`, which runs on the bound
    /// value **before** the snapshot, monitor and port are created — so the
    /// override is visible through every form (`Arc<T>`,
    /// `Arc<OptionsMonitor<T>>`, `Arc<dyn IOptionsMonitor<T>>`).
    ///
    /// Use this only for environment differences (a CI endpoint, a local
    /// toggle) that are awkward to express as `appsettings.json` / `APP__`
    /// overrides. It is not a way around deployment validation: a weak JWT
    /// secret or a wildcard CORS origin in [`AppOptions`] is still rejected
    /// fail-closed at startup.
    ///
    /// ```ignore
    /// Host::builder()
    ///     .add_options_with::<SiteConfig>("Site", |site| {
    ///         site.public_url = std::env::var("SITE_URL").unwrap_or_default();
    ///     })
    ///     .build()
    /// ```
    ///
    /// **Slot:** `add_options*` — one configuration section bound to one `T`.
    pub fn add_options_with<T>(self, section: &str, f: impl FnOnce(&mut T) + Send + 'static) -> Self
    where
        T: for<'de> serde::Deserialize<'de> + Default + Send + Sync + 'static,
    {
        let mode = self.mode;
        let section = section.to_string();
        self.register(move |svc| {
            tracing::info!(
                "[Host] add_options_with<{}>(\"{}\") registered",
                std::any::type_name::<T>(),
                section
            );
            register_options_instances::<T, _>(svc, mode, &section, f).0
        })
    }

    /// Bind `section` at startup and poll `path` for replacements.
    ///
    /// The file is read on the worker interval; unchanged bytes are ignored and
    /// a malformed file leaves the current snapshot active (see
    /// [`OptionsFileWatcher`](crate::options_watch::OptionsFileWatcher)).
    /// Registers the same three instances as [`HostBuilder::add_options`] and
    /// publishes reloads into that very monitor, so the port and the concrete
    /// monitor consumers inject always see the same snapshot.
    ///
    /// ```ignore
    /// Host::builder()
    ///     .watch_options_file::<GatewayConfig>(
    ///         "Gateway",
    ///         "config/gateway.json",
    ///         Duration::from_secs(5),
    ///     )
    ///     .build();
    /// ```
    ///
    /// **Slot:** `watch_options_file` — hot reload for an already registered
    /// options section.
    pub fn watch_options_file<T>(
        self,
        section: &str,
        path: impl Into<std::path::PathBuf>,
        interval: Duration,
    ) -> Self
    where
        T: for<'de> serde::Deserialize<'de> + Default + Send + Sync + 'static,
    {
        use webx_core::route::ext::IServiceCollectionExt;

        let mode = self.mode;
        let section = section.to_string();
        let path = path.into();
        self.register(move |svc| {
            tracing::info!(
                "[Host] watch_options_file<{}>(\"{}\", {}) registered",
                std::any::type_name::<T>(),
                section,
                path.display()
            );
            let (svc, monitor) = register_options_instances::<T, _>(svc, mode, &section, |_| {});
            let watcher = crate::options_watch::OptionsFileWatcher::new(
                Arc::clone(&monitor),
                section,
                path,
                interval,
            );
            svc.add_background_service(BackgroundServiceSpec::with_factory(move |_| {
                Arc::new(watcher.clone())
            }))
        })
    }

    /// Register a named outbound HTTP client for injection.
    ///
    /// The host collects all `add_http_client` calls into one
    /// [`HttpClientRegistry`](webx_client::HttpClientRegistry) and registers it
    /// twice: as `Arc<HttpClientRegistry>` and as
    /// `Arc<dyn IHttpClientFactory>`. Handlers inject either form and resolve a
    /// provider by name (`clients.create("openai")?`) — no hyper code in the
    /// application.
    ///
    /// ```ignore
    /// Host::builder()
    ///     .add_http_client("openai", HttpClient::new("openai", options)?)
    ///     .build();
    /// ```
    ///
    /// A registry registered manually with `.register(...)` wins: the host
    /// default only fills the port when it is still empty.
    pub fn add_http_client(
        mut self,
        name: impl Into<String>,
        client: webx_client::HttpClient,
    ) -> Self {
        self.http_clients.push((
            name.into(),
            Arc::new(client) as Arc<dyn webx_client::IHttpClient>,
        ));
        self
    }

    /// Register a named outbound client wrapped with a [`CallPolicy`]
    /// (`webx_client::PolicyHttpClient`): budget gate, bulkhead, circuit
    /// breaker, bounded retry with idempotency gate, `CallError` mapping and
    /// optional metrics (attach a meter with `PolicyHttpClient::with_meter`
    /// before registering, or use this method for the unmetered path).
    ///
    /// `HttpClientOptions` and the unlocked client's default behavior are
    /// unchanged; the policy only applies to this named client.
    ///
    /// [`CallPolicy`]: webx_client::CallPolicy
    pub fn add_http_client_with_policy(
        mut self,
        name: impl Into<String>,
        client: webx_client::HttpClient,
        policy: webx_client::CallPolicy,
    ) -> Self {
        self.http_clients.push((
            name.into(),
            Arc::new(webx_client::PolicyHttpClient::new(client, policy))
                as Arc<dyn webx_client::IHttpClient>,
        ));
        self
    }

    /// Register a named outbound client that attaches a service bearer token to
    /// every request.
    ///
    /// The token is minted through the [`IClientCredentials`] port; a shared
    /// cached, single-flight credentials client may be attached to several named
    /// clients. The wrapper owns the `401 invalid_token` refresh retry; the
    /// policy layer owns connect/timeout/429/5xx retries and never retries a
    /// 401. No `HttpClientOptions` field or default registration changes:
    /// clients registered without this method stay anonymous.
    ///
    /// [`IClientCredentials`]: webx_core::security::IClientCredentials
    pub fn add_http_client_with_service_token(
        mut self,
        name: impl Into<String>,
        client: webx_client::HttpClient,
        credentials: Arc<dyn webx_core::security::IClientCredentials>,
    ) -> Self {
        let wrapper = webx_client::ServiceTokenHttpClient::new(
            Arc::new(client) as Arc<dyn webx_client::IHttpClient>,
            credentials,
        );
        self.http_clients.push((
            name.into(),
            Arc::new(wrapper) as Arc<dyn webx_client::IHttpClient>,
        ));
        self
    }

    /// Register a named outbound client wrapped with both a [`webx_client::CallPolicy`] and
    /// a service-token attachment.
    ///
    /// Layering (outermost first): token wrapper → policy client → transport.
    /// The token wrapper owns the `401 invalid_token` refresh retry; the policy
    /// client owns budget gate, bulkhead, breaker and bounded retry. The two
    /// mechanisms cannot amplify each other: the policy layer does not retry a
    /// 401, and the token wrapper does not retry connect/timeout/429/5xx.
    pub fn add_http_client_with_policy_and_service_token(
        mut self,
        name: impl Into<String>,
        client: webx_client::HttpClient,
        policy: webx_client::CallPolicy,
        credentials: Arc<dyn webx_core::security::IClientCredentials>,
    ) -> Self {
        let policy_client = Arc::new(webx_client::PolicyHttpClient::new(client, policy));
        let wrapper = webx_client::ServiceTokenHttpClient::new(policy_client, credentials);
        self.http_clients.push((
            name.into(),
            Arc::new(wrapper) as Arc<dyn webx_client::IHttpClient>,
        ));
        self
    }

    /// Serve SPA static files from a directory on disk.
    ///
    /// ```ignore
    /// Host::builder().use_spa("wwwroot").build()
    /// ```
    ///
    /// **Runtime disk root** — the directory next to the process (or under
    /// `app_base`) where operators may drop overrides. This is not
    /// `build.rs` `web_root` (that path only names what was baked in).
    ///
    /// When the binary was built with `#[webx::main(embed)]` (and
    /// `build.rs` wrote a table), that table is layered underneath this
    /// directory at [`build`](Self::build): same-named disk files win.
    /// Without `(embed)`, only the disk directory is served.
    pub fn use_spa(mut self, source: impl Into<SpaSource>) -> Self {
        self.spa_source = Some(match (self.spa_source.take(), source.into()) {
            // Compiled-in files are already configured: only move the directory
            // overrides are read from, rather than dropping the baseline.
            (Some(SpaSource::Embedded { assets, .. }), SpaSource::Disk(root)) => {
                SpaSource::Embedded {
                    assets,
                    overlay_root: root,
                }
            }
            (_, incoming) => incoming,
        });
        self
    }

    /// Explicitly disable SPA, including auto-detection.
    ///
    /// By default, the framework auto-detects `wwwroot/` under `app_base()`.
    /// Call this when you want a pure API host without SPA fallback,
    /// or in tests to isolate framework behavior from filesystem state.
    pub fn no_spa(mut self) -> Self {
        self.spa_disabled = true;
        self
    }

    /// Only register compiled routes whose call-site module path starts with one
    /// of `prefixes` (for example `&["my_app", "my_shared_web"]`).
    ///
    /// By default every compiled route is registered, including routes that a
    /// dependency crate ships in its own `#[get]`/`#[endpoint]` blocks. Use this
    /// when a dependency exposes endpoints you do not want to serve: while a
    /// whitelist is active the default is **fail-closed**, so routes without a
    /// recorded [`RouteSource`](webx_core::route::scan::RouteSource) (hand-written
    /// `RouteEntry` fixtures) are filtered out too.
    ///
    /// The match is a plain `module_path!()` string prefix:
    /// `routes_from(&["my_app::api"])` accepts `my_app::api::users`. Because it
    /// is a *string* prefix, `my_app::apiv2` also matches; include the trailing
    /// `::` when you need a module boundary.
    pub fn routes_from(mut self, prefixes: &'static [&'static str]) -> Self {
        self.route_sources = Some(prefixes.to_vec());
        self
    }

    /// Whether `Host::build` scans the compile-time route inventory (default
    /// `true`).
    ///
    /// Turn it off when the application mounts every route manually (or mounts
    /// the framework as a library inside a larger router) so no `#[get]` block
    /// is auto-registered. `/metrics`, `/health*` and the OpenAPI/SPA endpoints
    /// are host-owned and are not affected.
    pub fn use_inventory_routes(mut self, enabled: bool) -> Self {
        self.inventory_routes = enabled;
        self
    }

    /// Serve a WebSocket endpoint at `path`.
    ///
    /// Upgrade requests (`Connection: Upgrade` + `Upgrade: websocket`) are
    /// answered with the RFC 6455 handshake and then handed to `handler` as an
    /// [`IConnection`](webx_core::realtime::IConnection); plain HTTP requests to
    /// the same path receive `426 Upgrade Required`. The engine keeps the
    /// upgraded connection counted by admission, metrics and graceful drain for
    /// the whole session.
    ///
    /// Route matching is exact (no path parameters); WebSocket authentication
    /// via the normal pipeline (cookies/query token) is the host's job and is
    /// configured separately, since browsers cannot set `Authorization` on the
    /// upgrade request.
    pub fn use_websocket(
        mut self,
        path: &'static str,
        handler: Arc<dyn webx_core::realtime::IWebSocketHandler>,
    ) -> Self {
        self.websockets.push((path, handler));
        self.register_default_realtime_services()
    }

    /// Register the process-local realtime defaults once per builder.
    ///
    /// `try_add_*` keeps an application-provided registry (via
    /// [`Self::use_connection_registry`] or a manual DI registration)
    /// authoritative.
    fn register_default_realtime_services(mut self) -> Self {
        self.service_configs.push(Box::new(|svc, _options| {
            svc.try_add_singleton::<dyn webx_core::realtime::IConnectionRegistry>(|_| {
                Arc::new(webx_core::realtime::InMemoryConnectionRegistry::new())
            })
            .try_add_singleton::<webx_core::realtime::RealtimeMetrics>(|_| {
                Arc::new(webx_core::realtime::RealtimeMetrics::new())
            })
            // Cross-node fan-out is an event handler (2.3-4b converged onto the
            // event transport): the broker consumer routes RealtimeFanoutEvent
            // back to this node, and this handler writes it to local rooms.
            .try_add_singleton::<
                dyn webx_core::handler::IEventHandler<webx_core::realtime::RealtimeFanoutEvent>,
            >(|resolver| {
                let registry = IServiceResolverExt::resolve::<dyn webx_core::realtime::IConnectionRegistry>(resolver)
                    .expect(
                        "the realtime registry is registered before the fan-out handler",
                    );
                Arc::new(crate::realtime_fanout::RealtimeFanoutHandler::new(registry))
                    as Arc<
                        dyn webx_core::handler::IEventHandler<
                            webx_core::realtime::RealtimeFanoutEvent,
                        >,
                    >
            })
            // User-targeted fan-out covers 1:1 signaling, direct messages and
            // device control messages, where a room is not the right address.
            .try_add_singleton::<
                dyn webx_core::handler::IEventHandler<
                    webx_core::realtime::RealtimeUserFanoutEvent,
                >,
            >(|resolver| {
                let registry = IServiceResolverExt::resolve::<dyn webx_core::realtime::IConnectionRegistry>(resolver)
                    .expect(
                        "the realtime registry is registered before the user fan-out handler",
                    );
                Arc::new(crate::realtime_fanout::RealtimeUserFanoutHandler::new(registry))
                    as Arc<
                        dyn webx_core::handler::IEventHandler<
                            webx_core::realtime::RealtimeUserFanoutEvent,
                        >,
                    >
            })
        }));
        self
    }

    /// Replace the process-local connection registry (tests, shared registry,
    /// adapter-backed presence).
    ///
    /// `use_*` means "replace the single port": a later call wins, and this call
    /// also wins over the process-local default [`Self::use_websocket`] queues
    /// (`instance` appends; rust-dix resolves the last registration).
    pub fn use_connection_registry(
        mut self,
        registry: Arc<dyn webx_core::realtime::IConnectionRegistry>,
    ) -> Self {
        self.service_configs.push(Box::new(move |svc, _options| {
            svc.instance::<dyn webx_core::realtime::IConnectionRegistry>(registry)
        }));
        self
    }

    /// Replace the process-local real-time replay log.
    ///
    /// The default is an [`InMemoryRealtimeEventStore`](webx_core::realtime::InMemoryRealtimeEventStore)
    /// (1024 events per subscription), registered when the host has WebSocket
    /// routes. A durable/shared store implements
    /// [`IRealtimeEventStore`](webx_core::realtime::IRealtimeEventStore) so
    /// replay also works across instances.
    pub fn use_realtime_event_store(
        mut self,
        store: Arc<dyn webx_core::realtime::IRealtimeEventStore>,
    ) -> Self {
        self.realtime_event_store = Some(store);
        self
    }

    /// Observe user-level presence transitions (first/last connection).
    ///
    /// Every authenticated WebSocket connection reports its atomic transition:
    /// `Connected` after registration (before `on_connect`), `Disconnected`
    /// after unregistration. Use [`PresenceTransition::is_first`](webx_core::realtime::PresenceTransition::is_first) /
    /// [`PresenceTransition::is_last`](webx_core::realtime::PresenceTransition::is_last)
    /// to broadcast online/offline exactly once without counting connections in
    /// business code. Calling this several times registers several observers.
    pub fn use_presence_observer(
        mut self,
        observer: Arc<dyn webx_core::realtime::IPresenceObserver>,
    ) -> Self {
        self.presence_observers.push(observer);
        self
    }

    /// Share online presence across instances through an [`IOnlinePresence`]
    /// store.
    ///
    /// Registers the store, a bridge that maps this node's atomic first/last
    /// transitions to `user:<id>` / `tenant:<id>` scopes, and a heartbeat
    /// background service that refreshes the TTL of the members this node owns.
    /// A crashed node stops refreshing them, so its users disappear from the
    /// shared store within the TTL instead of staying online forever.
    ///
    /// The default member TTL is 60 s; use [`Self::use_online_presence_with`]
    /// to tune it. The shared
    /// implementation for multi-instance deployments ships with
    /// `rust-webx-redis` (`RedisOnlinePresence`).
    ///
    /// [`IOnlinePresence`]: webx_core::realtime::IOnlinePresence
    pub fn use_online_presence(self, store: Arc<dyn webx_core::realtime::IOnlinePresence>) -> Self {
        self.use_online_presence_with(store, crate::presence::DEFAULT_PRESENCE_TTL)
    }

    /// [`Self::use_online_presence`] with an explicit member TTL.
    pub fn use_online_presence_with(
        mut self,
        store: Arc<dyn webx_core::realtime::IOnlinePresence>,
        ttl: std::time::Duration,
    ) -> Self {
        let store_for_bridge = Arc::clone(&store);
        self.service_configs.push(Box::new(move |svc, _options| {
            use webx_core::route::ext::IServiceCollectionExt as _;
            let node_id = presence_node_id();
            svc.instance::<dyn webx_core::realtime::IOnlinePresence>(store)
                .try_add_singleton::<crate::presence::PresenceBridge>(move |resolver| {
                    let clock =
                        IServiceResolverExt::resolve::<dyn webx_core::time::IClock>(resolver)
                            .expect("the host registers a clock before service configs run");
                    Arc::new(crate::presence::PresenceBridge::new(
                        Arc::clone(&store_for_bridge),
                        ttl,
                        node_id.clone(),
                        clock,
                    ))
                })
                .try_add_singleton::<dyn webx_core::realtime::IPresenceObserver>(|resolver| {
                    IServiceResolverExt::resolve::<crate::presence::PresenceBridge>(resolver)
                        .expect("the presence bridge is registered above")
                        as Arc<dyn webx_core::realtime::IPresenceObserver>
                })
                .add_background_service(BackgroundServiceSpec::with_factory(|resolver| {
                    let bridge =
                        IServiceResolverExt::resolve::<crate::presence::PresenceBridge>(resolver)
                            .expect("the presence bridge is registered above");
                    Arc::new(crate::presence::PresenceHeartbeat::new(bridge))
                }))
        }));
        self
    }

    /// Register the email delivery port.
    ///
    /// No sender is registered by default: a missing adapter fails at DI
    /// resolution instead of silently dropping mail. Production passes an
    /// SMTP/API adapter; tests and local development pass
    /// [`InMemoryEmailSender`](crate::notifications::InMemoryEmailSender).
    pub fn use_email(mut self, sender: Arc<dyn webx_core::notifications::IEmailSender>) -> Self {
        self.service_configs.push(Box::new(move |svc, _options| {
            svc.instance::<dyn webx_core::notifications::IEmailSender>(sender)
        }));
        self
    }

    /// Register the SMS delivery port.
    ///
    /// No sender is registered by default; see [`Self::use_email`].
    pub fn use_sms(mut self, sender: Arc<dyn webx_core::notifications::ISmsSender>) -> Self {
        self.service_configs.push(Box::new(move |svc, _options| {
            svc.instance::<dyn webx_core::notifications::ISmsSender>(sender)
        }));
        self
    }

    /// Register the mobile push delivery port.
    ///
    /// No sender is registered by default: a host that tries to push without an
    /// adapter fails at DI resolution instead of silently dropping offline
    /// messages. Production passes `rust-webx-apns` /
    /// `rust-webx-fcm`; tests pass
    /// [`InMemoryPushSender`](crate::push::InMemoryPushSender).
    ///
    /// [`IPushSender`]: webx_core::push::IPushSender
    pub fn use_push(mut self, sender: Arc<dyn webx_core::push::IPushSender>) -> Self {
        self.service_configs.push(Box::new(move |svc, _options| {
            svc.instance::<dyn webx_core::push::IPushSender>(sender)
        }));
        self
    }

    /// Register the at-rest secret protection port.
    ///
    /// No protector is registered by default: code that needs one fails at DI
    /// resolution instead of silently storing plaintext. Production builds an
    /// [`AesGcmSecretProtector`](crate::secret_protector::AesGcmSecretProtector)
    /// from the secret store at startup (key material never in
    /// `appsettings.json`); tests pass a fixed-key ring.
    pub fn use_secret_protector(
        mut self,
        protector: Arc<dyn webx_core::secrets::ISecretProtector>,
    ) -> Self {
        self.service_configs.push(Box::new(move |svc, _options| {
            svc.instance::<dyn webx_core::secrets::ISecretProtector>(protector)
        }));
        self
    }

    /// Register the advisory-lock port.
    ///
    /// No lock is registered by default (a process-local default would silently
    /// stop coordinating across instances). Tests/single-node deployments pass
    /// [`InMemoryAdvisoryLock`](crate::advisory_lock::InMemoryAdvisoryLock);
    /// multi-instance deployments pass a shared backend such as
    /// `rust-webx-redis`'s `RedisAdvisoryLock`.
    pub fn use_advisory_lock(mut self, lock: Arc<dyn webx_core::locking::IAdvisoryLock>) -> Self {
        self.service_configs.push(Box::new(move |svc, _options| {
            svc.instance::<dyn webx_core::locking::IAdvisoryLock>(lock)
        }));
        self
    }

    /// Register a background service that only runs on the elected leader.
    ///
    /// The wrapped service runs only while this instance holds the fenced lease
    /// for `key`; followers stay idle and keep contributing ready. The lease is
    /// renewed at `ttl / 3`; a lost lease stops the inner service immediately.
    /// `owner` is a stable instance identity (hostname + process id in
    /// production). Non-leader instances add no readiness contributor, so the
    /// host's `/health/ready` contract stays unchanged.
    pub fn add_leader_elected_service<B>(
        mut self,
        service: Arc<B>,
        lock: Arc<dyn webx_core::fencing::IFencedLock>,
        key: impl Into<String>,
        owner: impl Into<String>,
        ttl: std::time::Duration,
    ) -> Self
    where
        B: webx_core::hosted::BackgroundService + 'static,
    {
        use webx_core::route::ext::IServiceCollectionExt;
        let wrapped = Arc::new(crate::leader_elected::LeaderElectedService::new(
            service, lock, key, owner, ttl,
        ));
        self.service_configs.push(Box::new(move |svc, _options| {
            svc.add_background_service(BackgroundServiceSpec::with_factory(move |_| {
                Arc::clone(&wrapped)
            }))
        }));
        self
    }

    /// Replace the pre-authentication rate-limit store.
    ///
    /// The store applies to every request keyed by client IP, matching the
    /// built-in middleware position (before authentication). Use a distributed
    /// `IRateLimiter` (Redis) for multi-instance deployments. An explicit store
    /// wins over the `RateLimit` configuration section.
    pub fn use_rate_limiter(
        mut self,
        limiter: Arc<dyn webx_core::rate_limit::IRateLimiter>,
    ) -> Self {
        self.rate_limit_limiter = Some(limiter);
        self
    }

    /// Install a per-route/subject rate-limit policy.
    ///
    /// Installed **after** authentication so `User`/`Tenant`/`ApiKey` subjects
    /// resolve; rules match the request path (`Exact` > longest `Prefix` >
    /// `Any`). Each rule owns its limiter, so different areas can have different
    /// budgets. A policy wins over both `use_rate_limiter` and the `RateLimit`
    /// configuration section.
    pub fn use_rate_limit_policy(mut self, policy: webx_core::rate_limit::RateLimitPolicy) -> Self {
        self.rate_limit_policy = Some(policy);
        self
    }

    /// Install request-level idempotency (`Idempotency-Key`).
    ///
    /// Runs after authentication: state-changing requests (`POST`/`PUT`/`PATCH`/
    /// `DELETE`) with the header are executed at most once per principal, route
    /// and key; a successful response is replayed for retries and a concurrent
    /// duplicate gets `409`. Multi-instance deployments pass a shared store; the
    /// process-local
    /// [`InMemoryIdempotencyStore`](crate::idempotency::InMemoryIdempotencyStore)
    /// is enough for one node.
    ///
    /// Without this call, `Idempotency.Enabled = true` in configuration: (1)
    /// uses a `dyn IIdempotencyStore` already registered in DI (for example
    /// `svc.instance::<dyn IIdempotencyStore>(store)`), otherwise (2) enables the
    /// bounded in-memory store. An explicit `use_idempotency` always wins over
    /// both. The explicit call supplies the store and the replay-retention TTL;
    /// the reservation lease, `Paths` / `SkipPaths`, `MaxBodyBytes` and
    /// `AllowAnonymous` come from the `Idempotency` section either way.
    pub fn use_idempotency(
        mut self,
        store: Arc<dyn webx_core::idempotency::IIdempotencyStore>,
        ttl: std::time::Duration,
    ) -> Self {
        self.idempotency = Some((store, ttl));
        self
    }

    /// Configure per-connection WebSocket limits (2.3-5).
    ///
    /// Applies to every WebSocket route: inbound frame size cap, message/byte
    /// rate limits, bounded outbound queue and backpressure policy, idle
    /// timeout. Defaults are permissive (no rate limit, no idle timeout,
    /// 1 MiB frames, 64-deep outbound queue, drop on overflow).
    pub fn use_websocket_limits(mut self, limits: webx_core::realtime::WebSocketLimits) -> Self {
        self.websocket_limits = limits;
        self
    }
    /// Restrict which browser origins may open a WebSocket session.
    ///
    /// A browser attaches cookies to a cross-site WebSocket handshake, so a
    /// session cookie with SameSite=None can be hijacked by any site unless the
    /// upgrade's Origin is checked. When this list is non-empty the host answers
    /// 403 for a handshake whose Origin is missing or not listed; non-browser
    /// clients (which send no Origin) then need an explicit entry or no list.
    /// When it is empty and CORS has explicit origins configured, those origins
    /// are used, so enabling CORS does not silently leave WebSocket open.
    pub fn use_websocket_origins(mut self, origins: Vec<String>) -> Self {
        self.websocket_origins = origins;
        self
    }

    /// Enforce realtime admission control: per-tenant and per-user connection
    /// quota plus a per-peer handshake rate limit.
    ///
    /// Limits are opt-in: every dimension is `0` (unlimited) by default, so a
    /// host that does not call this keeps its previous behavior. A rejected
    /// handshake gets `429` when the rate limit fired, `403` when a quota is
    /// exhausted; the slot is released when the session ends.
    pub fn use_realtime_admission(
        mut self,
        limits: webx_core::realtime::RealtimeAdmissionLimits,
    ) -> Self {
        self.realtime_admission = Some(limits);
        self.service_configs.push(Box::new(move |svc, _options| {
            svc.instance::<webx_core::realtime::RealtimeAdmissionController>(Arc::new(
                webx_core::realtime::RealtimeAdmissionController::new(limits),
            ))
        }));
        self
    }
    /// Serve a WebSocket endpoint whose frames are **requests** (2.3-3).
    ///
    /// Each text frame is decoded from JSON into `Req`, dispatched through the
    /// mediator — the same `#[handler] IRequestHandler<Req, Rsp>` HTTP endpoints
    /// use, running in a per-message DI scope — and the `Rsp` is sent back as a
    /// JSON text frame. Failures become
    /// `{"error":{"code","message","retryable"}}` frames.
    ///
    /// Message handlers can reach the connection through
    /// `RequestContext::connection()` (metadata, trace id, identity and
    /// connection-scoped services) while their own `#[inject]` dependencies are
    /// resolved per message.
    ///
    /// Requires `add_mediator()` (register it in the host's `register` block);
    /// the handler fails the connection with a diagnostic when the mediator is
    /// missing.
    ///
    /// # Identity comes from the upgrade, never from the frame
    ///
    /// The frame is untrusted client JSON, so a request type must **not** declare
    /// `#[fromclaim]`, `#[fromheader]` or `#[fromclient]` fields: those binders
    /// fill the field from the request, and on this path the "request" is the
    /// frame — a client could then choose its own identity, roles or client IP.
    /// Read the connection identity instead:
    ///
    /// ```ignore
    /// let identity = RequestContext::identity();            // inside the handler
    /// let identity = connection.context().identity();       // inside on_connect
    /// ```
    ///
    /// Tagged-enum request types (the usual shape for message protocols) cannot
    /// express binding sources at all, which is why this is a documented contract
    /// rather than a compile-time bound (2.9.2 tracks a derive-emitted marker).
    pub fn use_websocket_request<Req, Rsp>(self, path: &'static str) -> Self
    where
        Req: webx_core::mediator::IRequest<Rsp> + serde::de::DeserializeOwned + Send + 'static,
        Rsp: serde::Serialize + Send + 'static,
    {
        self.use_websocket(
            path,
            Arc::new(crate::websocket::WebSocketRequestHandler::<Req, Rsp>::new()),
        )
    }

    pub fn use_cors(mut self, config: CorsConfig) -> Self {
        self.cors_config = Some(config);
        self
    }

    /// Register the JWT authentication service and middleware.
    ///
    /// The ASP.NET Core `AddAuthentication()` + `UseAuthentication()` pair: it
    /// enables JWT bearer authentication so endpoints that declare
    /// `#[authorize]` receive claims. Route authorization itself is part of each
    /// endpoint's compile-time metadata and is always enforced after routing —
    /// there is no second switch to turn it on.
    ///
    /// ```ignore
    /// Host::builder()
    ///     .use_authentication()
    ///     .build()
    /// ```
    ///
    /// # Custom token issuers
    ///
    /// The host resolves `Jwt.SecretFile` before application service
    /// registrations and registers the result as
    /// [`JwtSecret`]. A custom
    /// [`ITokenIssuer`] therefore reaches the
    /// final key either through [`Self::register_with_options`] (read
    /// `options.jwt.secret` in the closure) or by resolving `JwtSecret` in a
    /// factory. The host's default issuer is added with `try_add`, so an issuer
    /// registered by the application wins.
    pub fn use_authentication(mut self) -> Self {
        self.auth_enabled = true;
        self
    }

    /// Register a custom authentication scheme.
    ///
    /// Schemes are tried in registration order, before the JWT scheme enabled
    /// by [`use_authentication`](Self::use_authentication); the first scheme
    /// whose `matches` returns `true` handles the request. This is how a
    /// management-plane JWT and a data-plane `sk-` API key coexist:
    ///
    /// ```ignore
    /// Host::builder()
    ///     .add_authentication_scheme(Arc::new(ApiKeyScheme::new(validator)))
    ///     .use_authentication() // JWT, tried after the API-key scheme
    ///     .build()
    /// ```
    ///
    /// A scheme that never matches leaves the request anonymous; a scheme that
    /// matches an explicitly presented but invalid credential returns 401.
    pub fn add_authentication_scheme(mut self, scheme: Arc<dyn IAuthenticationScheme>) -> Self {
        self.auth_schemes.push(scheme);
        self
    }

    /// Restrict authentication on paths under `path_prefix` to `schemes`.
    ///
    /// The first matching prefix wins; unmatched paths keep the full chain.
    /// This is opt-in: most deployments use the global chain plus
    /// `#[authorize]`. A request that presents no allowed credential continues
    /// anonymously; protected endpoints still return 401.
    pub fn use_auth_scheme_for<I>(mut self, path_prefix: impl Into<String>, schemes: I) -> Self
    where
        I: IntoIterator<Item = &'static str>,
    {
        self.auth_route_policies
            .push((path_prefix.into(), schemes.into_iter().collect()));
        self
    }

    /// Declare required audiences and scopes for every route under `path_prefix`.
    ///
    /// Audiences are any-of; scopes are all-of. Unauthenticated requests on a
    /// protected prefix get `401 invalid_token`; authenticated principals
    /// missing a requirement get `403 insufficient_scope`. Routes with no
    /// declared policy keep their previous behaviour.
    ///
    /// ```ignore
    /// Host::builder()
    ///     .use_authentication()
    ///     .use_route_access(
    ///         "/admin",
    ///         RouteAccessPolicy::new()
    ///             .with_audiences(["admin-api"])
    ///             .with_scopes(["admin.read"]),
    ///     )
    ///     .build();
    /// ```
    pub fn use_route_access(
        mut self,
        path_prefix: impl Into<String>,
        policy: crate::resource_access::RouteAccessPolicy,
    ) -> Self {
        self.route_access_policies
            .push((path_prefix.into(), policy));
        self
    }

    /// Register a revocation listener that receives `webx.auth.revoked` events.
    ///
    /// Listener failures are isolated: they never roll back the revocation or
    /// stop the remaining listeners. With no listeners, behaviour is unchanged.
    pub fn add_revocation_listener(
        mut self,
        listener: Arc<dyn webx_core::security::IRevocationListener>,
    ) -> Self {
        self.revocation_listeners.push(listener);
        self
    }

    /// Override the JWT verification settings that are otherwise derived from
    /// the `Jwt` configuration section.
    ///
    /// The host validates the configuration fail-closed when it builds:
    /// an empty algorithm list, an algorithm it cannot verify, an empty
    /// issuer/audience, a clock skew above 300s, or a zero/oversized token
    /// budget aborts startup with a typed error.
    ///
    /// ```ignore
    /// Host::builder()
    ///     .use_authentication()
    ///     .use_jwt_validation(
    ///         JwtValidation::builder()
    ///             .require_issuer("https://id.example.com")
    ///             .require_audience("travel-api")
    ///             .build()?,
    ///     )
    ///     .build();
    /// ```
    pub fn use_jwt_validation(mut self, validation: JwtValidation) -> Self {
        self.jwt_validation = Some(validation);
        self
    }

    /// Enable double-submit CSRF protection for cookie-authenticated requests.
    ///
    /// Required whenever a [`SessionCookieScheme`](crate::auth_cookie::SessionCookieScheme)
    /// is registered: the host refuses to build a cookie login without it.
    /// Requests without the session cookie (Bearer/API-key clients) are not
    /// checked, so this is safe to enable on a mixed host.
    ///
    /// ```ignore
    /// Host::builder()
    ///     .add_authentication_scheme(Arc::new(SessionCookieScheme::new(repo, CookieOptions::default())?))
    ///     .use_csrf(CsrfConfig::double_submit())
    ///     .build();
    /// ```
    pub fn use_csrf(mut self, config: CsrfConfig) -> Self {
        self.csrf = Some(config);
        self
    }

    /// Register an error-response writer.
    ///
    /// Writers are tried in registration order before the default RFC 9457
    /// `problem+json` path. This is how an OpenAI-compatible `/v1/` surface can
    /// answer with `{"error": {...}}` while the rest of the host keeps
    /// `problem+json`:
    ///
    /// ```ignore
    /// Host::builder()
    ///     .add_error_writer(Arc::new(OpenAiErrorWriter::new()))
    ///     .build();
    /// ```
    pub fn add_error_writer(mut self, writer: Arc<dyn IErrorResponseWriter>) -> Self {
        self.error_writers.push(writer);
        self
    }

    /// Register a session store so authentication rejects revoked tokens.
    ///
    /// After verifying a token, the authentication middleware asks the store
    /// whether the token's `jti` has been revoked; a revoked token is answered
    /// with the framework's 401 (problem+json + `WWW-Authenticate`) before the
    /// endpoint runs. Without a store, authentication only verifies signatures
    /// — the 1.1 behaviour.
    ///
    /// [`InMemorySessionStore`](webx_core::security::InMemorySessionStore) is
    /// the dependency-free store for a single-process deployment; pass a
    /// persistent [`ISessionStore`] implementation when revocations must survive
    /// a restart.
    ///
    /// **This is the only recommended entry point.** Revocation is enabled when
    /// the container has a `dyn ISessionStore` registration — this method
    /// registers exactly that. Registering the *concrete* type instead (for
    /// example `svc.instance(Arc::new(InMemorySessionStore::new()))`) leaves the
    /// `dyn` key unresolved and revocation silently stays off; register with
    /// `svc.try_add_singleton::<dyn ISessionStore>(...)` if not using this
    /// builder. The host logs the on/off decision at startup (debug level).
    ///
    /// `jwt_middleware_with_revocation` is the escape hatch for a hand-assembled
    /// middleware pipeline only; regular hosts use this method.
    ///
    /// ```ignore
    /// Host::builder()
    ///     .use_authentication()
    ///     .use_session_store(Arc::new(InMemorySessionStore::new()))
    ///     .build()
    /// ```
    pub fn use_session_store(mut self, store: Arc<dyn ISessionStore>) -> Self {
        // `use_*` = replace: the last call wins (`instance` appends; rust-dix
        // resolves the last registration), unlike the build-time defaults which
        // use `try_add_*` and only fill in when the application registered none.
        self.service_configs.push(Box::new(move |svc, _options| {
            svc.instance::<dyn ISessionStore>(store)
        }));
        self
    }

    /// Register the metrics factory used by built-in components.
    ///
    /// Authentication emits `auth.requests{scheme,outcome}` and
    /// `auth.duration{scheme}` through this meter. Without one the framework
    /// uses [`NoopMeter`], so instrumentation is
    /// opt-in and has no cost until a meter is registered.
    ///
    /// ```ignore
    /// Host::builder()
    ///     .use_meter(Arc::new(MemoryMeter::new()))
    ///     .build();
    /// ```
    pub fn use_meter(mut self, meter: Arc<dyn IMeter>) -> Self {
        // `use_*` = replace: the last call wins. The build-time default meter
        // (metrics enabled) uses `try_add_singleton`, so it never overrides this.
        self.service_configs.push(Box::new(move |svc, _options| {
            svc.instance::<dyn IMeter>(meter)
        }));
        self
    }

    /// Replace the default password hasher registered in DI.
    ///
    /// Host startup registers `Argon2PasswordHasher` (feature
    /// `password-argon2`, on by default) so handlers can inject
    /// `Arc<dyn IPasswordHasher>` without any hashing code of their own. Use this
    /// to change the Argon2 cost parameters, or to plug a different algorithm;
    /// register through DI (`svc.singleton::<dyn IPasswordHasher>`) for the same
    /// effect when building services by hand.
    ///
    /// ```ignore
    /// // raise the Argon2 cost for this deployment
    /// Host::builder().use_password_hasher(Arc::new(
    ///     Argon2PasswordHasher::with_params(Argon2Params::new(65536, 3, 1)),
    /// ))
    /// ```
    pub fn use_password_hasher(
        mut self,
        hasher: Arc<dyn webx_core::security::IPasswordHasher>,
    ) -> Self {
        // `use_*` = replace: the last call wins. The build-time default
        // `Argon2PasswordHasher` uses `try_add_singleton`, so it never overrides
        // an application hasher regardless of call order.
        self.service_configs.push(Box::new(move |svc, _options| {
            svc.instance::<dyn webx_core::security::IPasswordHasher>(hasher)
        }));
        self
    }

    /// Enable localization.
    ///
    /// Reads `<culture>.json` files from `locales/` under the application base
    /// (for example `locales/zh-CN.json`, `locales/en.json`). The active culture
    /// is `Culture.Default` from appsettings (or `APP__Culture__Default`); it
    /// decides the language of endpoint names, OpenAPI, and the endpoint
    /// catalog.
    ///
    /// ```ignore
    /// Host::builder().use_localization(LocalizationOptions::new()).build()
    /// ```
    ///
    /// A missing `locales/` directory is not an error; keys then fall back to
    /// their literal or the key itself. For a single-file deployment, pass
    /// `LocalizationOptions::none().resources(...)` instead.
    pub fn use_localization(mut self, options: LocalizationOptions) -> Self {
        self.localization = Some(options);
        self
    }

    /// Register an in-process memory cache as a singleton `IDistributedCache`.
    ///
    /// The default cap is [`MemoryCache::DEFAULT_MAX_ENTRIES`]; use
    /// [`CacheOptions::max_entries`] to bound it. Handlers receive the cache by
    /// injecting `Arc<MemoryCache>` or the `IDistributedCache` port.
    ///
    /// ```ignore
    /// Host::builder()
    ///     .add_memory_cache(CacheOptions::default())
    ///     .build()
    ///     .run().await;
    /// ```
    pub fn add_memory_cache(mut self, options: CacheOptions) -> Self {
        assert!(
            options.max_entries > 0,
            "add_memory_cache: CacheOptions::max_entries must be greater than zero"
        );
        let cache = Arc::new(MemoryCache::new().with_max_entries(options.max_entries));
        self.service_configs
            .push(Box::new(move |svc, _options| svc.instance(cache)));
        self
    }

    /// Register a middleware through [`MiddlewareSpec`].
    ///
    /// `MiddlewareSpec::new::<M>()` creates `M::default()` in the default
    /// `AfterAuth` slot; `.at(slot)` moves it, and `MiddlewareSpec::factory`
    /// supplies constructor parameters.
    ///
    /// ```ignore
    /// Host::builder()
    ///     .use_middleware(MiddlewareSpec::new::<TimingMiddleware>())
    ///     .build()
    /// ```
    /// Override the framework clock (2.4-5).
    ///
    /// Business code injects `Arc<dyn IClock>` instead of calling
    /// `SystemTime::now()`; tests register a
    /// [`webx_core::time::TestClock`] here (or use `TestHost`) and move time
    /// deterministically. Default: [`webx_core::time::SystemClock`].
    pub fn use_clock(mut self, clock: Arc<dyn webx_core::time::IClock>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Override the TURN/STUN credential configuration (2.4 config closure).
    ///
    /// Without an override the host derives it from the `Turn` configuration
    /// section (`Turn.Secret`, `Turn.Urls`, `Turn.TtlSeconds`, `Turn.Realm` /
    /// `APP__Turn__*`). A configured but invalid section fails host startup.
    pub fn use_turn_config(mut self, config: webx_core::realtime::TurnRestConfig) -> Self {
        self.turn_config = Some(config);
        self
    }

    /// Register a user middleware through [`MiddlewareSpec`].
    ///
    /// ```ignore
    /// Host::builder()
    ///     .use_middleware(MiddlewareSpec::new::<TimingMiddleware>())
    ///     .use_middleware(
    ///         MiddlewareSpec::factory(|| Arc::new(
    ///             CorsMiddleware::new("api"),
    ///         ) as Arc<dyn IMiddleware>)
    ///         .at(MiddlewareSlot::BeforeCors),
    ///     )
    ///     .build()
    /// ```
    pub fn use_middleware(mut self, spec: MiddlewareSpec) -> Self {
        self.middleware_specs.push(spec);
        self
    }

    /// Advertise an `Alt-Svc` value on every HTTP/1.1+2 response (2.9).
    ///
    /// Configure this only when the advertised alternative service is actually
    /// reachable. For an HTTP/3 endpoint pass the conventional value (or the raw
    /// header from [`crate::alt_svc::AltSvcMiddleware::h3`]); the raw form also
    /// covers other alternative services and custom `ma` policies.
    /// See [`crate::alt_svc`] for the deployment/UDP caveats.
    pub fn use_alt_svc(mut self, value: impl Into<String>) -> Self {
        let value = value.into();
        self.middleware_specs.push(MiddlewareSpec {
            slot: webx_core::middleware::MiddlewareSlot::AfterAuth,
            factory: Box::new(move || crate::alt_svc::factory(value.clone())),
        });
        self
    }

    /// Register a health check through [`HealthCheckSpec`].
    ///
    /// Health checks are exposed via `/health` and `/health/ready` endpoints
    /// following the IETF API Health Check draft (`application/health+json`). The spec carries the
    /// name, the sync/async probe and its timeout, so there is one registration
    /// entry:
    ///
    /// ```ignore
    /// Host::builder()
    ///     .add_health_check(HealthCheckSpec::sync("database", || {
    ///         if db_ping() { HealthStatus::pass() } else { HealthStatus::fail("db unreachable") }
    ///     }))
    ///     .add_health_check(
    ///         HealthCheckSpec::async_check(DatabaseProbe { db })
    ///             .timeout(Duration::from_secs(2)),
    ///     )
    ///     .build()
    /// ```
    ///
    /// Async checks are evaluated concurrently, each under its own timeout; a
    /// timeout is a single `fail` entry while the other probes still report.
    pub fn add_health_check(self, spec: HealthCheckSpec) -> Self {
        self.health_registry.register_spec(spec);
        self
    }

    /// Register a readiness contributor (see [`IReadinessContributor`]).
    ///
    /// Contributors are evaluated concurrently under their own timeouts; a
    /// critical not-ready fails readiness (503), a degraded not-ready keeps 200
    /// with a warn detail. The registry also exposes
    /// [`HealthCheckRegistry::register_readiness`] for direct registration.
    pub fn add_readiness_contributor(self, contributor: Arc<dyn IReadinessContributor>) -> Self {
        self.health_registry.register_readiness(contributor);
        self
    }

    /// Register a startup warmup hook (see [`IStartupWarmup`]).
    ///
    /// Hooks run after the hosted services start and before the startup probe
    /// turns 200. An empty list (the default) leaves startup unchanged. A hook
    /// that fails aborts host startup and keeps `/health/startup` at 503.
    pub fn add_startup_warmup(mut self, hook: Arc<dyn IStartupWarmup>) -> Self {
        self.startup_warmups.push(hook);
        self
    }

    /// Build the host, reporting configuration problems as `Err` instead of
    /// panicking.
    ///
    /// This is the non-panicking form of [`HostBuilder::build`]. Production
    /// guards (missing/weak JWT secret, wildcard CORS), a failing DI provider
    /// build, invalid localization resources and inconsistent route/handler
    /// metadata all come back as [`Error::di`] carrying the same operator-facing
    /// message [`HostBuilder::build`] panics with.
    ///
    /// Configuration violations are collected before the first one is reported:
    /// one `Error::di` lists every invalid key, sorted by section and key, so a
    /// broken `appsettings.json` does not require a redeploy per fix. See
    /// [`crate::config_validation`] for the validator and the reusable
    /// [`validate_options`](crate::config_validation::validate_options) entry
    /// point.
    ///
    /// ```ignore
    /// match Host::builder().mode(AppMode::Production).try_build() {
    ///     Ok(host) => host.run().await?,
    ///     Err(error) => eprintln!("invalid configuration: {error}"),
    /// }
    /// ```
    pub fn try_build(self) -> Result<Host> {
        let prepared = self.prepare()?;
        let PreparedHost {
            builder,
            svc,
            provider_options,
            options,
            endpoints,
            localizer,
            handler_cache,
            shutdown_token,
            startup_report,
        } = prepared;
        let provider = svc
            .build_with(provider_options)
            .map_err(build_provider_error)?;
        let deployment_violations =
            crate::deployment::validate_deployment_adapters(&provider, &options);
        if !deployment_violations.is_empty() {
            return Err(Error::di(crate::config_validation::format_violations(
                &deployment_violations,
            )));
        }
        builder.assemble(
            provider,
            handler_cache,
            options,
            endpoints,
            localizer,
            shutdown_token,
            startup_report,
        )
    }

    /// Build the host, awaiting rust-dix's `build_async` for async singletons.
    ///
    /// Use this instead of [`HostBuilder::try_build`] when the service
    /// collection contains `async_*` registrations (for example rust-ef's
    /// `add_dbcontext_async`). Async singletons are initialised dependency-first
    /// by rust-dix before the host is assembled; failures surface as `Error::di`.
    ///
    /// ```ignore
    /// let host = Host::builder()
    ///     .register(|svc| svc.add_dbcontext_async(|options| { /* ... */ }))
    ///     .try_build_async()
    ///     .await?;
    /// ```
    pub async fn try_build_async(self) -> Result<Host> {
        let prepared = self.prepare()?;
        let PreparedHost {
            builder,
            svc,
            provider_options,
            options,
            endpoints,
            localizer,
            handler_cache,
            shutdown_token,
            startup_report,
        } = prepared;
        let provider = svc
            .build_async_with(provider_options)
            .await
            .map_err(build_provider_error)?;
        let deployment_violations =
            crate::deployment::validate_deployment_adapters(&provider, &options);
        if !deployment_violations.is_empty() {
            return Err(Error::di(crate::config_validation::format_violations(
                &deployment_violations,
            )));
        }
        builder.assemble(
            provider,
            handler_cache,
            options,
            endpoints,
            localizer,
            shutdown_token,
            startup_report,
        )
    }

    fn prepare(mut self) -> Result<PreparedHost> {
        // A `#[handler]` impl for the reserved realtime fan-out events would
        // replace the framework's DI bridge (inventory wins over DI in
        // `dispatch_event_handlers`), silently disabling cross-node fan-out.
        // Reject that at build time instead of losing frames at runtime.
        webx_core::realtime::validate_reserved_event_handlers()?;

        // Initialize structured logging based on app mode.
        // This is idempotent —subsequent calls are no-ops.
        let env_filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into());
        if self.mode == AppMode::Development {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(env_filter)
                .without_time()
                .with_target(false)
                .try_init();
        } else {
            let _ = tracing_subscriber::fmt()
                .json()
                .with_env_filter(env_filter)
                .try_init();
        }

        // Load configuration first: the localizer and endpoint catalog need the
        // host-wide culture, and both are registered in DI.
        //
        // Strict binding: a wrong type or a typo inside a framework section is a
        // startup error. Silently falling back to defaults used to switch off
        // rate limiting / CORS after a single misspelled key.
        let (appsettings, config_sources) = config::try_load_appsettings(self.mode)
            .map_err(|error| Error::di(format!("Invalid configuration: {error}")))?;
        if config_sources.is_default_only() {
            if self.mode == AppMode::Production {
                tracing::warn!(
                    "[Config] no appsettings file and no APP__ overrides: running on built-in defaults"
                );
            }
        } else {
            tracing::info!("[Config] effective sources: {}", config_sources.summary());
        }
        let appsettings = appsettings.unwrap_or_else(|| serde_json::json!({}));
        let mut options: AppOptions = config::try_bind_root(&appsettings)
            .map_err(|error| Error::di(format!("Invalid configuration: {error}")))?;
        for modifier in std::mem::take(&mut self.options_modifiers) {
            modifier(&mut options);
        }

        // XR-2: resolve Jwt.SecretFile into Jwt.Secret (env/code secret wins; fail fast).
        crate::auth_jwt::apply_jwt_secret_file(&mut options)?;

        // Fail closed, but report everything at once: collect all startup
        // configuration violations and return one `Error::di` listing them in a
        // deterministic order instead of stopping at the first `?`. The rules
        // are the existing startup guards (TLS client auth, bounded engine
        // server, Production secret/CORS guards, JWT and TURN
        // sections); only the reporting changed.
        let violations = self.config_violations(&options);
        if !violations.is_empty() {
            return Err(Error::di(crate::config_validation::format_violations(
                &violations,
            )));
        }

        // TURN/STUN: explicit builder override wins, otherwise the `Turn`
        // section. Partial/invalid configuration fails startup (no silent
        // half-configured TURN endpoint).
        let turn_config = match self.turn_config.take() {
            Some(config) => {
                config
                    .validate()
                    .map_err(|error| Error::di(format!("Invalid Turn configuration: {error}")))?;
                Some(config)
            }
            None if options.turn.is_configured() => Some(
                webx_core::realtime::TurnRestConfig::from_section(&options.turn)
                    .map_err(|error| Error::di(format!("Invalid Turn configuration: {error}")))?,
            ),
            None => None,
        };

        let default_culture = if options.culture.default.trim().is_empty() {
            "en".to_string()
        } else {
            options.culture.default.clone()
        };
        let localization = self
            .localization
            .take()
            .unwrap_or_else(LocalizationOptions::none);
        let localizer: Arc<dyn IStringLocalizer> = Arc::new(
            StringLocalizer::new(default_culture, &localization)
                .map_err(|error| Error::di(format!("Invalid localization resources: {error}")))?,
        );
        // Endpoint identity must be unambiguous before the catalog is exposed
        // through DI: a duplicate `id` makes the permission key ambiguous, so
        // this fails startup as `Error::di` instead of building a catalog whose
        // `(method, path)` entries collide.
        let endpoints: Arc<dyn IEndpointCatalog> = Arc::new(EndpointCatalog::try_from_inventory()?);

        let mut svc = ServiceCollection::from_injected();
        // WEBX-01: expose the resolved signing secret to application service
        // factories before their closures run. Only a non-empty secret is
        // registered: an empty `JwtSecret` would let a custom issuer sign with
        // `""`, which is the failure mode this registration exists to prevent.
        if !options.jwt.secret.trim().is_empty() {
            // A PEM block is a public key or private key, never HMAC material.
            // Pasting a public key here would let anyone holding it mint HS256
            // tokens, so this is a startup error rather than a warning.
            if options.jwt.secret.trim_start().starts_with("-----BEGIN") {
                return Err(Error::di(
                    "Jwt.Secret must be random HMAC material, not a PEM key: a public key in this \
                     field would let anyone forge HS256 tokens (use Jwt.Signing for asymmetric \
                     signing)"
                        .to_string(),
                ));
            }
            svc = svc.instance(Arc::new(JwtSecret::new(options.jwt.secret.clone())));
        }
        // F1: `Jwt.Signing` is loaded once, before application registrations, so
        // an application factory can resolve the same key set the host signs
        // with. Loading is fail-closed: a bad algorithm, key id, key file or
        // permission aborts startup instead of signing with a broken key.
        let jwt_key_set: Option<Arc<JwtKeySet>> = match options.jwt.signing.as_ref() {
            Some(signing) => Some(Arc::new(JwtKeySet::from_section(
                signing,
                &options.jwt.retired_signing_keys,
            )?)),
            None => None,
        };
        if let Some(keys) = &jwt_key_set {
            svc = svc.instance(Arc::clone(keys));
        }
        // The explicit event transport is registered before application
        // registrations run, so `add_mediator()` sees it and does not replace
        // it with the default in-memory publisher.
        if let Some(publisher) = self.event_publisher.take() {
            svc = svc.instance::<dyn IEventPublisher>(publisher);
        }
        // 2.4-5: every host has a clock; tests replace it with a TestClock.
        let clock: Arc<dyn webx_core::time::IClock> = self
            .clock
            .take()
            .unwrap_or_else(|| Arc::new(webx_core::time::SystemClock));
        svc = svc.instance::<dyn webx_core::time::IClock>(clock);
        if let Some(turn) = turn_config {
            svc = svc.instance(Arc::new(turn));
        }
        // Realtime replay log: an explicit store always wins; otherwise the
        // process-local default is registered when the host has WebSocket
        // routes. Registered before application configs so `try_add_*` and
        // factory resolution see it.
        let realtime_event_store = self.realtime_event_store.take().or_else(|| {
            (!self.websockets.is_empty()).then(|| {
                Arc::new(webx_core::realtime::InMemoryRealtimeEventStore::default())
                    as Arc<dyn webx_core::realtime::IRealtimeEventStore>
            })
        });
        if let Some(store) = realtime_event_store {
            svc = svc.instance::<dyn webx_core::realtime::IRealtimeEventStore>(store);
        }
        // Presence observers are singletons; the WebSocket session resolves all
        // of them and reports every authenticated connection's transition.
        for observer in std::mem::take(&mut self.presence_observers) {
            svc = svc.instance::<dyn webx_core::realtime::IPresenceObserver>(observer);
        }
        for cfg in std::mem::take(&mut self.service_configs) {
            svc = cfg(svc, &options);
        }

        // D-04: snapshot the dix startup report before the provider builds; the
        // host layer enriches it during assembly.
        let startup_report = svc.startup_report();

        // `/metrics` bridge: with metrics enabled, a bounded in-memory meter is
        // the default factory so business metrics emitted through `IMeter` show
        // up without extra wiring. An application `use_meter` registration wins
        // (`try_add` keeps the existing one).
        if options.metrics.enabled {
            let max_series = options.metrics.max_series;
            svc = svc.try_add_singleton::<dyn webx_core::metrics::IMeter>(move |_| {
                Arc::new(webx_core::metrics::MemoryMeter::new().with_max_series(max_series))
            });
        }

        // Named outbound clients collected by `HostBuilder::add_http_client`.
        // `try_add*` keeps an application-registered registry/factory.
        if !self.http_clients.is_empty() {
            let mut registry = webx_client::HttpClientRegistry::new();
            for (name, client) in std::mem::take(&mut self.http_clients) {
                registry.insert(name, client);
            }
            tracing::info!(
                "[Host] {} outbound HTTP client(s) registered",
                registry.len()
            );
            let registry = Arc::new(registry);
            let factory: Arc<dyn webx_client::IHttpClientFactory> = registry.clone();
            let registry_for_di = Arc::clone(&registry);
            svc = svc.try_add_singleton::<webx_client::HttpClientRegistry>(move |_| {
                Arc::clone(&registry_for_di)
            });
            svc = svc.try_add_singleton::<dyn webx_client::IHttpClientFactory>(move |_| {
                Arc::clone(&factory)
            });
        }

        // WEBX-2: the default JWT issuer is a host service, so a login endpoint
        // injects `Arc<dyn ITokenIssuer>` instead of hand-rolling signing. It is
        // registered through `try_add*`: an application registration of its own
        // issuer (added above) wins over this default. The lifetime comes from
        // `Jwt.ExpirationMinutes` (PascalCase in appsettings, default 60); `0`
        // falls back to the default instead of minting already-expired tokens.
        //
        // F1: with `Jwt.Signing` configured the default issuer signs
        // asymmetrically (RS256/ES256/PS256) with the local key set; without it
        // the HS256 path is unchanged.
        if self.auth_enabled && (jwt_key_set.is_some() || !options.jwt.secret.trim().is_empty()) {
            let lifetime_minutes = match options.jwt.expiration_minutes {
                0 => 60,
                minutes => minutes,
            };
            let lifetime = Duration::from_secs(lifetime_minutes.saturating_mul(60));
            // The default issuer must mint the same `iss`/`aud` the verifier
            // requires; otherwise enabling either check would reject every
            // token this host itself issues. F2: `Issuers: [X]` is the
            // multi-value spelling of `Issuer: X`, so a one-element list is the
            // same claim. A longer list cannot name the host itself unless
            // `Jwt.Signing.Issuer` says so, so nothing is guessed.
            let issuer_claim = options.jwt.issuer.clone().or_else(|| {
                single_entry(&options.jwt.issuers).or_else(|| {
                    options
                        .jwt
                        .signing
                        .as_ref()
                        .and_then(|signing| signing.issuer.clone())
                })
            });
            let audience_claim = options
                .jwt
                .audience
                .clone()
                .or_else(|| single_entry(&options.jwt.audiences));
            if let Some(keys) = jwt_key_set.clone() {
                svc = svc.try_add_singleton::<dyn ITokenIssuer>(move |_| {
                    let mut issuer = JwtTokenIssuer::from_key_set(Arc::clone(&keys), lifetime);
                    if let Some(issuer_claim) = issuer_claim.clone() {
                        issuer = issuer.with_issuer(issuer_claim);
                    }
                    if let Some(audience_claim) = audience_claim.clone() {
                        issuer = issuer.with_audience(audience_claim);
                    }
                    Arc::new(issuer)
                });
            } else {
                let secret = options.jwt.secret.clone();
                svc = svc.try_add_singleton::<dyn ITokenIssuer>(move |_| {
                    let mut issuer = JwtTokenIssuer::from_secret(secret.as_bytes(), lifetime);
                    if let Some(issuer_claim) = issuer_claim.clone() {
                        issuer = issuer.with_issuer(issuer_claim);
                    }
                    if let Some(audience_claim) = audience_claim.clone() {
                        issuer = issuer.with_audience(audience_claim);
                    }
                    Arc::new(issuer)
                });
            }
        }

        // WEBX-3: the default password hasher is a host service as well, so a
        // login handler injects `Arc<dyn IPasswordHasher>` and keeps no crypto
        // code. `try_add*`: an application registration (e.g. custom cost
        // parameters via `HostBuilder::use_password_hasher`) wins. The default
        // is wrapped in `BoundedPasswordHasher` so a login burst cannot spawn
        // unbounded CPU-bound hashing work.
        #[cfg(feature = "password-argon2")]
        {
            svc = svc.try_add_singleton::<dyn webx_core::security::IPasswordHasher>(|_| {
                let inner: Arc<dyn webx_core::security::IPasswordHasher> =
                    Arc::new(crate::password_argon2::Argon2PasswordHasher::default());
                Arc::new(crate::login::BoundedPasswordHasher::new(
                    inner,
                    crate::login::default_password_concurrency(),
                    Duration::from_millis(100),
                ))
            });
        }

        // The compiled handler registry is a host service: `add_mediator`
        // resolves it from DI, and the HTTP path reads it from DispatchRuntime.
        let handler_cache = Arc::new(webx_core::route::scan::HandlerCache::build());
        svc = svc.instance(Arc::clone(&handler_cache));

        // Host-provided defaults use `try_add*`: rust-dix 0.8+ resolves the *last*
        // registration, so an earlier user registration must win over these.
        let health_registry = Arc::clone(&self.health_registry);
        svc = svc.try_add(move |_| Arc::clone(&health_registry));

        // Endpoint metadata and localization are host services, not globals.
        let endpoints_for_di = Arc::clone(&endpoints);
        svc = svc.try_add_singleton::<dyn IEndpointCatalog>(move |_| Arc::clone(&endpoints_for_di));
        let localizer_for_di = Arc::clone(&localizer);
        svc = svc.try_add_singleton::<dyn IStringLocalizer>(move |_| Arc::clone(&localizer_for_di));

        // Host shutdown token: registered before the provider is built so
        // long-lived responses can inject it. Cancelled by every shutdown path
        // (signal, `ServerHandle::shutdown`, `IHost::stop`).
        let shutdown_token = CancellationToken::new();
        svc = svc.instance(Arc::new(ShutdownToken::new(shutdown_token.clone())));

        let provider_options = if self.lenient_scope_validation {
            rust_dix::ServiceProviderOptions::lenient()
        } else {
            rust_dix::ServiceProviderOptions::default()
        };
        Ok(PreparedHost {
            builder: self,
            svc,
            provider_options,
            options,
            endpoints,
            localizer,
            handler_cache,
            shutdown_token,
            startup_report,
        })
    }

    /// Collect every startup configuration violation that can be decided before
    /// the DI provider is built.
    ///
    /// [`crate::config_validation::validate_options`] covers checks that depend
    /// on the merged [`AppOptions`] and mode alone. The checks below need builder
    /// state (whether authentication is enabled, an explicit `use_cors` /
    /// `use_turn_config` / `JwtValidation` override), so they mirror the
    /// assembly-time guards; those guards stay in [`Self::assemble`] as the
    /// enforcement point and report the same shared messages.
    fn config_violations(
        &self,
        options: &AppOptions,
    ) -> Vec<crate::config_validation::ConfigViolation> {
        let mut violations = crate::config_validation::validate_options(options, self.mode);

        // CORS: validate the list the middleware will actually use — an explicit
        // `use_cors` override supersedes the `Cors` section.
        let cors_origins = match self.cors_config.as_ref() {
            Some(config) => config.origins.as_slice(),
            None => options.cors.origins.as_slice(),
        };
        let cors_allow_credentials = match self.cors_config.as_ref() {
            Some(config) => config.allow_credentials,
            None => options.cors.allow_credentials,
        };
        if let Some(violation) =
            crate::config_validation::production_cors_violation(self.mode, cors_origins)
        {
            violations.push(violation);
        }
        if let Some(violation) = crate::config_validation::cors_credentials_wildcard_violation(
            cors_origins,
            cors_allow_credentials,
        ) {
            violations.push(violation);
        }

        // JWT verification settings are only validated when authentication is
        // enabled (an unused `Jwt` section keeps building today), and an explicit
        // `JwtValidation` builder override supersedes the section.
        if self.auth_enabled && self.jwt_validation.is_none() {
            if let Err(error) = JwtValidation::from_section(&options.jwt) {
                violations.push(crate::config_validation::violation_from_error(
                    "Jwt", "Jwt", &error,
                ));
            }
        }
        // Production never signs with a weak/missing HMAC secret.
        if let Some(violation) = crate::config_validation::production_jwt_secret_violation(
            self.mode,
            self.auth_enabled,
            options
                .jwt
                .algorithms
                .contains(&webx_core::config::JwtAlgorithm::Hs256),
            is_weak_jwt_secret(&options.jwt.secret),
        ) {
            violations.push(violation);
        }

        // W-04 × W-12: in a distributed / Kubernetes deployment the resource
        // server must declare at least one trusted JWT audience (fail-closed
        // start-up). Standalone keeps the historical default. Only evaluated
        // when authentication is enabled and the JWT settings parsed cleanly
        // (a parse failure is already reported as its own Jwt violation).
        if self.auth_enabled {
            let audiences = match &self.jwt_validation {
                Some(validation) => Some(validation.audiences().to_vec()),
                None => JwtValidation::from_section(&options.jwt)
                    .ok()
                    .map(|validation| validation.audiences().to_vec()),
            };
            if let Some(audiences) = audiences {
                let deployment_mode: crate::resource_access::DeploymentMode =
                    options.deployment.mode.into();
                if let Err(error) =
                    crate::resource_access::enforce_audiences_for_mode(deployment_mode, &audiences)
                {
                    violations.push(crate::config_validation::violation_from_error(
                        "Deployment",
                        "Deployment.Mode",
                        &error,
                    ));
                }
            }
        }

        // CSRF: the configured session cookie name must be the cookie the
        // registered scheme actually reads, otherwise the check never runs.
        if let Some(csrf) = &self.csrf {
            if let Some(name) = self
                .auth_schemes
                .iter()
                .find_map(|scheme| scheme.session_cookie_name())
            {
                if name != csrf.session_cookie_name {
                    violations.push(crate::config_validation::ConfigViolation::new(
                        "Csrf",
                        "Csrf.SessionCookieName",
                        format!(
                            "session_cookie_name '{}' does not match the session cookie the \
                             registered scheme reads ('{name}')",
                            csrf.session_cookie_name
                        ),
                    ));
                }
            }
        }

        // TURN: an explicit builder config wins over the `Turn` section.
        let turn_error = match self.turn_config.as_ref() {
            Some(config) => config.validate().err(),
            None if options.turn.is_configured() => {
                webx_core::realtime::TurnRestConfig::from_section(&options.turn).err()
            }
            None => None,
        };
        if let Some(error) = turn_error {
            violations.push(crate::config_validation::violation_from_error(
                "Turn", "Turn", &error,
            ));
        }

        violations
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble(
        mut self,
        provider: Arc<ServiceProvider>,
        handler_cache: Arc<webx_core::route::scan::HandlerCache>,
        options: AppOptions,
        endpoints: Arc<dyn IEndpointCatalog>,
        localizer: Arc<dyn IStringLocalizer>,
        shutdown_token: CancellationToken,
        startup_report: rust_dix::StartupReport,
    ) -> Result<Host> {
        // Per-host dispatch runtime (provider + handler registry).
        let dispatch_runtime = Arc::new(
            DispatchRuntime::new(Arc::clone(&provider), handler_cache)
                .with_localizer(Arc::clone(&localizer)),
        );

        // Set once startup completes; drives `/health/startup`. The flag is
        // created before the router so the startup endpoint can hold a clone.
        let startup_completed = Arc::new(AtomicBool::new(false));

        // Upload spooling and body limits come from the same merged config.
        // Multipart parsing passes `spool_dir` explicitly, so no process-wide
        // setter is involved: two hosts can use different temp directories.
        let body_limits = Arc::new(webx_engine::BodyLimits::from_options(&options));
        tracing::info!(
            "[Host] Uploads: max request {} bytes, max file {} bytes, spool >{} bytes to {}",
            body_limits.multipart_body,
            body_limits.file,
            body_limits.memory_threshold,
            body_limits.spool_dir.display()
        );

        let http_metrics = HttpMetrics::new();

        let mut pipeline = MiddlewarePipeline::new();

        // WebSocket upgrades short-circuit before the HTTP middleware chain: the
        // `101` response must go out unchanged and the session takes over the
        // connection.
        // (WebSocket endpoints are registered after authentication — see below.)

        // Pipeline order (see docs/rust-webx/07-middleware/ordering-strategy.md):
        //
        //   SecurityHeaders → RequestId → user(BeforeCors) → CORS → Metrics →
        //   RateLimit → auth → user(AfterAuth, default) → WebSocket → SPA →
        //   user(AfterSpa) → Router
        //
        // CORS runs before the short-circuiting middlewares so a 429/413/401
        // still carries Access-Control-Allow-Origin; Metrics runs before
        // RateLimit so rate-limited requests are counted; user middleware
        // defaults to AfterAuth so it can read the authenticated principal.
        // Security headers are applied by the engine's finalizer (static
        // HeaderName/HeaderValue, no per-request middleware allocation). The
        // public `SecurityHeadersMiddleware` remains available for custom
        // pipelines, but the host does not add it a second time.
        pipeline.add_middleware(Arc::new(crate::request_id::RequestIdMiddleware::new()));

        // Trusted client information (`X-Forwarded-For`) runs before everything
        // that may read the client address (rate limiting, auth, binding).
        if options.client_info.trust_forwarded_headers {
            if options.client_info.trusted_proxies.is_empty() {
                tracing::warn!(
                    "ClientInfo.TrustForwardedHeaders is enabled but TrustedProxies is \
                     empty; forwarded headers are ignored (a client could otherwise spoof them)"
                );
            }
            pipeline.add_middleware(Arc::new(
                crate::client_info::ClientInfoMiddleware::from_section(&options.client_info),
            ));
        }

        // Metrics wrap CORS so preflight responses (which short-circuit in the
        // CORS stage) are observable, and wrap rate limiting/auth so rejected
        // requests are counted with their real status.
        if options.metrics.enabled {
            tracing::info!("[Host] Metrics enabled at GET /metrics");
            pipeline.add_middleware(Arc::new(MetricsMiddleware::new(Arc::clone(&http_metrics))));
        }

        for spec in self
            .middleware_specs
            .iter()
            .filter(|spec| spec.slot == webx_core::middleware::MiddlewareSlot::BeforeCors)
        {
            pipeline.add_middleware((spec.factory)());
        }

        let cors = self.cors_config.unwrap_or_else(|| {
            let cs = &options.cors;
            CorsConfig {
                origins: cs.origins.clone(),
                methods: cs.methods.clone(),
                headers: cs.headers.clone(),
                expose_headers: cs.expose_headers.clone(),
                allow_credentials: cs.allow_credentials,
                max_age: cs.max_age,
            }
        });
        // Validate the configuration the middleware will actually use. The
        // previous guard checked `options.cors` only, so
        // `use_cors(CorsConfig::default())` could ship `ACAO: *` in Production.
        if let Some(violation) =
            crate::config_validation::production_cors_violation(self.mode, &cors.origins)
        {
            return Err(Error::di(violation.message));
        }
        if let Some(violation) = crate::config_validation::cors_credentials_wildcard_violation(
            &cors.origins,
            cors.allow_credentials,
        ) {
            return Err(Error::di(violation.message));
        }
        // The WebSocket origin policy falls back to these origins, so keep them
        // before the CORS middleware takes ownership.
        let cors_origins_for_websocket = cors.origins.clone();
        if !cors.origins.is_empty() {
            pipeline.add_middleware(Arc::new(CorsMiddleware::new(cors)));
        }

        if let Some(limiter) = self.rate_limit_limiter.take() {
            tracing::info!("[Host] RateLimit uses an explicitly registered IRateLimiter");
            pipeline.add_middleware(Arc::new(RateLimitMiddleware::with_limiter(limiter)));
        } else if options.rate_limit.enabled {
            tracing::info!(
                "[Host] RateLimit enabled: {} req/s, burst {}, max_ips {}",
                options.rate_limit.requests_per_second,
                options.rate_limit.burst_size,
                options.rate_limit.max_tracked_ips
            );
            pipeline.add_middleware(Arc::new(RateLimitMiddleware::from_config(
                &options.rate_limit,
            )));
        }

        // CSRF sits before authentication: a cross-site request must be
        // rejected before the session repository is queried. It only applies
        // when the request carries the session cookie, so Bearer/API-key
        // traffic is untouched.
        let has_cookie_scheme = self
            .auth_schemes
            .iter()
            .any(|scheme| scheme.name() == SESSION_COOKIE_SCHEME_NAME);
        if has_cookie_scheme && self.csrf.is_none() {
            return Err(Error::di(
                "SessionCookieScheme is registered without CSRF protection. \
                 Call HostBuilder::use_csrf(CsrfConfig::double_submit())."
                    .to_string(),
            ));
        }
        // A drifted cookie name silently disables the double-submit check: the
        // middleware looks for a cookie the scheme never reads. Refuse to start
        // instead of shipping a host that logs `csrf = true` but checks nothing.
        if let Some(csrf) = &self.csrf {
            for scheme in &self.auth_schemes {
                let Some(name) = scheme.session_cookie_name() else {
                    continue;
                };
                if name != csrf.session_cookie_name {
                    return Err(Error::di(format!(
                        "CsrfConfig::session_cookie_name ('{}') does not match the session cookie \
                         name of the registered {} scheme ('{}'). CSRF checks would never run; set \
                         `CsrfConfig::session_cookie_name` to the cookie name the scheme reads.",
                        csrf.session_cookie_name,
                        scheme.name(),
                        name
                    )));
                }
            }
        }
        if let Some(csrf) = self.csrf.clone() {
            pipeline.add_middleware(Arc::new(CsrfMiddleware::new(csrf)?));
        }

        // Long-lived sessions re-check the credential that authorized the
        // upgrade. The provider is built only when the operator opted in
        // (`WebSocketLimits::session_revalidation`) and a session store or
        // cookie repository exists to check against; otherwise this stays
        // `None` and costs nothing per upgrade.
        let websocket_credentials = if self.websocket_limits.session_revalidation.is_some() {
            let session_store = provider.get_all::<dyn ISessionStore>().into_iter().last();
            let session_repository = self
                .auth_schemes
                .iter()
                .find_map(|scheme| scheme.session_repository());
            let session_cookie_name = self
                .auth_schemes
                .iter()
                .find_map(|scheme| scheme.session_cookie_name())
                .map(str::to_string);
            let clock = provider
                .get_all::<dyn webx_core::time::IClock>()
                .into_iter()
                .last();
            match clock {
                Some(clock) => {
                    let provider = crate::session_credential::SessionCredentialProvider::new(
                        session_store,
                        session_repository,
                        session_cookie_name,
                        clock,
                    );
                    provider.is_useful().then(|| Arc::new(provider))
                }
                None => None,
            }
        } else {
            None
        };

        let mut auth_schemes = self.auth_schemes;
        if self.auth_enabled {
            let secret = options.jwt.secret.clone();
            // Fail-closed: invalid `Jwt` settings (unsupported algorithm,
            // missing JWKS, empty issuer/audience, oversized skew/token
            // budget) abort startup instead of silently falling back.
            let validation = match self.jwt_validation {
                Some(validation) => validation,
                None => JwtValidation::from_section(&options.jwt)?,
            };
            let has_jwks = validation.jwks().is_some();
            // F2: one remote JWKS per trusted issuer. A source list verifies
            // asymmetric tokens without the single-source `Jwt.Jwks`.
            let has_jwks_sources = !validation.jwks_sources().is_empty();
            // F1: the local signing key set (loaded in `prepare`) is a host
            // singleton, so an application registration replaces nothing and a
            // factory can resolve it. Its self-check runs here, on the startup
            // path, before any request is served.
            let jwt_key_set = provider.get::<JwtKeySet>().ok();
            if let Some(signing) = options.jwt.signing.as_ref() {
                // No silent widening: the host must accept the algorithm it
                // signs with, and every retired key's algorithm must remain
                // acceptable or the old tokens could never verify.
                if !validation.algorithms().contains(&signing.algorithm) {
                    return Err(Error::di(format!(
                        "Jwt.Signing.Algorithm {} is not listed in Jwt.Algorithms; add it to \
                         Jwt.Algorithms or change the signing key",
                        signing.algorithm.as_str()
                    )));
                }
                // A multi-issuer host cannot infer which listed issuer it is;
                // without an explicit `Jwt.Signing.Issuer` its own tokens carry
                // no `iss` and its own verifier rejects them.
                match signing.issuer.as_deref().map(str::trim) {
                    Some(self_issuer) if !self_issuer.is_empty() => {
                        if !validation
                            .issuers()
                            .iter()
                            .any(|issuer| issuer == self_issuer)
                        {
                            return Err(Error::di(format!(
                                "Jwt.Signing.Issuer '{self_issuer}' is not listed in Jwt.Issuers"
                            )));
                        }
                    }
                    Some(_) => {
                        return Err(Error::di(
                            "Jwt.Signing.Issuer must not be blank".to_string(),
                        ))
                    }
                    None if validation.issuers().len() > 1 => {
                        tracing::warn!(
                            issuers = validation.issuers().len(),
                            "[Host] Jwt.Signing is configured with multiple trusted issuers but \
                             no Jwt.Signing.Issuer; tokens signed by this host will carry no `iss` \
                             and its own multi-issuer verifier will reject them"
                        );
                    }
                    None => {}
                }
                for entry in &options.jwt.retired_signing_keys {
                    if !validation.algorithms().contains(&entry.algorithm) {
                        return Err(Error::di(format!(
                            "Jwt.RetiredSigningKeys.Algorithm {} is not listed in Jwt.Algorithms; \
                             its tokens could never verify",
                            entry.algorithm.as_str()
                        )));
                    }
                }
            }
            if let Some(keys) = &jwt_key_set {
                // Sign a short-lived probe and verify it back through the same
                // resolver that will verify production tokens.
                keys.self_check()?;
            }
            if !secret.is_empty() || has_jwks || has_jwks_sources || jwt_key_set.is_some() {
                let decoding_key =
                    (!secret.is_empty()).then(|| DecodingKey::from_secret(secret.as_bytes()));
                let remote_resolver: Option<Arc<dyn crate::auth_jwks::IJwtKeyResolver>> =
                    if has_jwks_sources {
                        // F2: each source owns one issuer's keys; a `kid`
                        // published by more than one source fails closed
                        // instead of guessing which issuer it belongs to.
                        Some(Arc::new(
                            crate::auth_jwks::MultiIssuerKeyResolver::from_sections(
                                validation.jwks_sources(),
                            )?,
                        ))
                    } else if let Some(jwks) = validation.jwks() {
                        // An explicitly configured `Jwt.Jwks` is the trust
                        // anchor for foreign tokens.
                        Some(Arc::new(crate::auth_jwks::JwksResolver::from_section(
                            jwks,
                        )?))
                    } else {
                        None
                    };
                let local_resolver = jwt_key_set
                    .as_ref()
                    .map(|keys| keys.verification_resolver());
                // F1+F2 composition: a host that signs locally *and* trusts
                // remote sources resolves its own `kid`s first, so a partner
                // IdP outage cannot reject self-issued tokens. Without a local
                // key set the remote resolver is the only trust anchor; without
                // either, the HS256 secret verifies (pre-2.9 behaviour).
                let resolver: Option<Arc<dyn crate::auth_jwks::IJwtKeyResolver>> =
                    match (local_resolver, remote_resolver) {
                        (Some(local), Some(remote)) => Some(Arc::new(
                            crate::auth_jwks::LocalFirstKeyResolver::new(local, remote),
                        )),
                        (Some(local), None) => Some(local),
                        (None, Some(remote)) => Some(remote),
                        (None, None) => None,
                    };
                let jwt_auth = match resolver {
                    Some(resolver) => Arc::new(JwtAuth::from_validation_with_resolver(
                        decoding_key,
                        &validation,
                        resolver,
                    )),
                    None => Arc::new(JwtAuth::from_validation(
                        decoding_key.expect("secret is non-empty in this branch"),
                        &validation,
                    )),
                };
                tracing::debug!(
                    algorithms = ?validation.algorithms(),
                    issuers = ?validation.issuers(),
                    audiences = ?validation.audiences(),
                    leeway_seconds = validation.leeway().as_secs(),
                    max_token_bytes = validation.max_token_bytes(),
                    invalid_token_behavior = ?validation.invalid_token_behavior(),
                    jwks = has_jwks,
                    jwks_sources = validation.jwks_sources().len(),
                    require_scope = validation.require_scope(),
                    scope_claim = validation.scope_claim(),
                    signing_key_id = jwt_key_set.as_ref().map(|keys| keys.active().key_id()),
                    signing_algorithm = jwt_key_set
                        .as_ref()
                        .map(|keys| keys.active().algorithm().as_str()),
                    "[Host] JWT validation configured"
                );
                // WEBX-2: when the application registered an `ISessionStore`,
                // verified tokens are additionally checked for revocation.
                // Without one this stays the 1.1 verify-only behaviour. The
                // *last* registration wins, exactly like `get` and the `use_*`
                // contract (`use_session_store` replaces, never stacks).
                let mut notifier = crate::revocation::RevocationNotifier::new();
                for listener in self.revocation_listeners.iter().cloned() {
                    notifier.add(listener);
                }
                if let Some(publisher) = self.event_publisher.clone() {
                    notifier = notifier.with_publisher(publisher);
                }
                let notifier = Arc::new(notifier);
                let session_store = provider
                    .get_all::<dyn ISessionStore>()
                    .into_iter()
                    .last()
                    .map(|store| {
                        Arc::new(crate::revocation::RevocationNotifyingSessionStore::new(
                            store,
                            Arc::clone(&notifier),
                        )) as Arc<dyn ISessionStore>
                    });
                match &session_store {
                    Some(_) => tracing::debug!(
                        "[Host] JWT revocation enabled (a dyn ISessionStore is registered)"
                    ),
                    None => tracing::debug!(
                        "[Host] JWT revocation disabled (no dyn ISessionStore registered; \
                         use HostBuilder::use_session_store)"
                    ),
                }
                auth_schemes.push(Arc::new(JwtScheme::new(jwt_auth, session_store)));
            } else {
                tracing::warn!(
                    "add_authentication() enabled but neither Jwt.Secret, Jwt.Jwks nor Jwt.Signing \
                     is configured. Set Jwt.Secret/JWT_SECRET, Jwt.Jwks.Url or Jwt.Signing."
                );
            }
        }

        // Internal OpenAPI exposure is an authenticated surface: a host with
        // no usable authentication scheme would mount a document nobody can
        // read (and a misconfigured auth setup would silently turn every
        // fetch into 401). Fail closed at startup instead.
        if self.openapi_exposure.requires_authentication() && auth_schemes.is_empty() {
            return Err(Error::di(
                "OpenApi.Exposure=Internal requires authentication: call \
                 use_authentication() with Jwt settings or register a scheme with \
                 add_authentication_scheme(..)"
                    .to_string(),
            ));
        }

        if !auth_schemes.is_empty() {
            let mut middleware = AuthenticationMiddleware::new(auth_schemes)
                .with_route_policies(self.auth_route_policies.clone())
                .with_access_policies(self.route_access_policies.clone());
            // Like `get`, the last `IMeter` registration is the effective one
            // (`use_meter` replaces; the default fallback is `try_add_*`).
            if let Some(meter) = provider.get_all::<dyn IMeter>().into_iter().last() {
                middleware = middleware.with_metrics(meter.as_ref());
            }
            tracing::info!(
                schemes = ?middleware.names(),
                csrf = self.csrf.is_some(),
                session_stores = provider.get_all::<dyn ISessionStore>().len(),
                "authentication schemes enabled"
            );
            pipeline.add_middleware(Arc::new(middleware));
        }

        // Per-route/subject rate limiting runs after authentication so
        // `User`/`Tenant`/`ApiKey` subjects can be resolved.
        if let Some(policy) = self.rate_limit_policy.take() {
            tracing::info!(
                rules = policy.rule_count(),
                "[Host] rate limit policy installed (per-route/subject)"
            );
            pipeline.add_middleware(Arc::new(RateLimitMiddleware::from_policy(policy)));
        }

        // M8: warn (do not fail) when Production enables idempotency with the
        // risky default scope — every path plus anonymous replay scoped only by
        // client IP. The same fail-closed *style* as the CORS / legacy RateLimit
        // guards, but a warning here: the middleware is safe for the common
        // authenticated-only deployment, and disabling it outright would break
        // existing opt-ins.
        if self.mode == AppMode::Production
            && options.idempotency.enabled
            && options.idempotency.allow_anonymous
            && options.idempotency.paths.is_empty()
        {
            tracing::warn!(
                "[Host] Idempotency is enabled in Production with AllowAnonymous=true and an \
                 empty Paths list: anonymous state-changing requests on every path replay by \
                 client IP, so clients behind one NAT/proxy can replay each other's responses. \
                 Set Idempotency.AllowAnonymous=false and/or restrict Idempotency.Paths."
            );
        }

        // Request-level idempotency: an explicit store wins, then a store
        // registered in DI (2.8 auto-discovery, so `Idempotency.Enabled=true` is
        // enough to pick up e.g. `EfIdempotencyStore`), then the bounded
        // in-memory default.
        let idempotency = match self.idempotency.take() {
            Some(custom) => Some(custom),
            None if options.idempotency.enabled => {
                let ttl = std::time::Duration::from_secs(options.idempotency.ttl_seconds.max(1));
                match provider
                    .get_all::<dyn webx_core::idempotency::IIdempotencyStore>()
                    .into_iter()
                    .next()
                {
                    Some(store) => {
                        tracing::info!(
                            "[Host] Idempotency enabled: using the IIdempotencyStore registered in DI"
                        );
                        Some((store, ttl))
                    }
                    None => Some((
                        Arc::new(crate::idempotency::InMemoryIdempotencyStore::with_max_keys(
                            options.idempotency.max_tracked_keys,
                        ))
                            as Arc<dyn webx_core::idempotency::IIdempotencyStore>,
                        ttl,
                    )),
                }
            }
            None => None,
        };
        if let Some((store, ttl)) = idempotency {
            let lease = std::time::Duration::from_secs(options.idempotency.lease_seconds.max(1));
            tracing::info!(
                ttl_seconds = ttl.as_secs(),
                lease_seconds = lease.as_secs().min(ttl.as_secs()),
                "[Host] Idempotency enabled (Idempotency-Key middleware)"
            );
            let middleware = crate::idempotency::IdempotencyMiddleware::new(store, ttl)
                .with_lease(lease)
                .with_max_body_bytes(options.idempotency.max_body_bytes)
                .with_anonymous_allowed(options.idempotency.allow_anonymous)
                .with_paths(
                    options.idempotency.paths.clone(),
                    options.idempotency.skip_paths.clone(),
                );
            pipeline.add_middleware(Arc::new(middleware));
        }

        // User middlewares in the default slot: after authentication, so
        // `ctx.claims()` is populated. Middlewares registered directly on the
        // DI container join the same slot, after the builder-registered ones.
        for spec in self
            .middleware_specs
            .iter()
            .filter(|spec| spec.slot == webx_core::middleware::MiddlewareSlot::AfterAuth)
        {
            pipeline.add_middleware((spec.factory)());
        }
        for mw in provider.get_all::<dyn IMiddleware>() {
            pipeline.add_middleware(mw);
        }

        // WebSocket endpoints run **after** authentication and user middlewares:
        // the upgrade request is authenticated by the same pipeline as HTTP
        // (cookies/bearer/API key), then the endpoint short-circuits with the
        // `101` handshake and the session takes over the connection.
        if !self.websockets.is_empty() {
            let routes = self
                .websockets
                .iter()
                .map(|(path, handler)| crate::websocket::WebSocketRoute {
                    path,
                    handler: Arc::clone(handler),
                })
                .collect();
            // Origin allow-list: explicit builder value, else the CORS origins
            // when those are an explicit list (a `*` CORS policy cannot protect
            // a WebSocket handshake and would reject everything).
            let websocket_origins = if !self.websocket_origins.is_empty() {
                self.websocket_origins.clone()
            } else {
                cors_origins_for_websocket
                    .iter()
                    .filter(|origin| origin.as_str() != "*")
                    .cloned()
                    .collect()
            };
            let websocket_middleware = crate::websocket::WebSocketMiddleware::new(
                routes,
                Arc::clone(&provider),
                self.websocket_limits.clone(),
                provider
                    .get_all::<dyn webx_core::realtime::IPresenceObserver>()
                    .into(),
            )
            .with_origins(websocket_origins);
            let websocket_middleware = match provider
                .get_all::<webx_core::realtime::RealtimeAdmissionController>()
                .into_iter()
                .last()
            {
                Some(controller) => websocket_middleware.with_admission(controller),
                None => websocket_middleware,
            };
            let websocket_middleware = match websocket_credentials {
                Some(credentials) => websocket_middleware.with_credentials(credentials),
                None => websocket_middleware,
            };
            pipeline.add_middleware(Arc::new(websocket_middleware));
        }

        // SPA 自动启用：若应用显式调用 `use_spa`，使用指定的文件源；
        // 否则框架自动检测应用基准目录下的 `wwwroot/`，存在即启用 SPA。
        // 这样新应用无需在 main.rs 手写 `use_spa("wwwroot")` 样板。
        // `no_spa()` 可显式禁用此行为（含自动检测），用于纯 API 主机或测试隔离。
        // A registered `embed_assets!()` table is layered underneath automatically.
        // SPA runs after JWT so auth middleware sees API requests first; SpaMiddleware
        // skips /api/* paths so unmatched API routes return 404 from the router.
        let spa_source = if self.spa_disabled {
            None
        } else {
            let base = self.spa_source.clone().or_else(|| {
                let candidate = webx_core::paths::app_base().join("wwwroot");
                if candidate.is_dir() {
                    tracing::info!("[Host] Auto-detected SPA root: {}", candidate.display());
                    Some(SpaSource::Disk(candidate.to_string_lossy().into_owned()))
                } else {
                    None
                }
            });
            with_embedded_assets(base, EmbeddedAssets::registered().copied())
        };
        let mut spa_fallback: Option<Arc<SpaMiddleware>> = None;
        if let Some(ref source) = spa_source {
            let spa = Arc::new(SpaMiddleware::from_source(source.clone()));
            log_spa_source(&spa);
            pipeline.add_middleware(Arc::clone(&spa) as Arc<dyn IMiddleware>);
            // Kept for the post-routing index fallback: static files are served
            // before routing, but the SPA shell is only served when the router
            // has no match.
            spa_fallback = Some(spa);
        }

        // Last-chance hooks: after static files/SPA, immediately before routing.
        for spec in self
            .middleware_specs
            .iter()
            .filter(|spec| spec.slot == webx_core::middleware::MiddlewareSlot::AfterSpa)
        {
            pipeline.add_middleware((spec.factory)());
        }

        let pipeline = Arc::new(pipeline);

        // Security: fail fast in production when auth is enabled, HS256 is in
        // use, and the shared secret is missing or weak. JWKS-only deployments
        // (asymmetric algorithms) do not need a local HMAC secret.
        let uses_hs256 = options
            .jwt
            .algorithms
            .contains(&webx_core::config::JwtAlgorithm::Hs256);
        if let Some(violation) = crate::config_validation::production_jwt_secret_violation(
            self.mode,
            self.auth_enabled,
            uses_hs256,
            is_weak_jwt_secret(&options.jwt.secret),
        ) {
            return Err(Error::di(violation.message));
        }

        let mut engine_router = webx_engine::Router::new();
        let mut route_count = 0usize;

        crate::diagnostics::validate_route_configuration()?;

        // Build dispatch maps. The TypeId map is authoritative for routes
        // produced by the endpoint macros; the name map remains only as a
        // compatibility fallback for hand-written fixtures.
        let mut dispatch_map: std::collections::HashMap<
            &'static str,
            webx_core::route::scan::RouteDispatchFn,
        > = std::collections::HashMap::new();
        let mut dispatch_by_id: std::collections::HashMap<
            std::any::TypeId,
            webx_core::route::scan::RouteDispatchFn,
        > = std::collections::HashMap::new();

        for dispatch in inventory::iter::<webx_core::route::scan::RouteDispatch> {
            dispatch_map.insert(dispatch.handler_type, dispatch.dispatch);
        }
        for dispatch in inventory::iter::<webx_core::route::scan::RouteDispatchById> {
            dispatch_by_id.insert(dispatch.req_type_id, dispatch.dispatch);
        }

        // Collect dynamic authorizers once for the whole host. A dynamic
        // endpoint without one used to fall open (authenticated-only); make
        // that a startup error instead of a silent permission downgrade.
        let authorizers = crate::authz::collect_authorizers(provider.as_ref());
        let has_dynamic_routes =
            inventory::iter::<RouteEntry>().any(|entry| entry.authorization_dynamic);
        if has_dynamic_routes && authorizers.is_none() {
            return Err(Error::di(
                "A route declares `#[authorize(dynamic)]` but no IDynamicAuthorizer is \
                 registered. Register one with `instance::<dyn IDynamicAuthorizer>(...)` \
                 or remove the dynamic declaration."
                    .to_string(),
            ));
        }

        // Direct dispatch is observationally identical only when **this host**
        // did not register a typed pipeline behavior. The marker lives in this
        // host's own service collection, so another host (or a test) building
        // in the same process can never downgrade this host's fast path.
        let direct_dispatch_enabled = provider
            .get_optional::<webx_core::route::ext::TypedPipelineRegistered>()
            .is_none();
        let mut direct_by_pair: std::collections::HashMap<
            (std::any::TypeId, std::any::TypeId),
            webx_core::route::scan::HandlerDispatchFn,
        > = std::collections::HashMap::new();
        let mut encoder_by_pair: std::collections::HashMap<
            (std::any::TypeId, std::any::TypeId),
            webx_core::route::scan::DirectResponseEncoderFn,
        > = std::collections::HashMap::new();
        if direct_dispatch_enabled {
            for dispatch in inventory::iter::<webx_core::route::scan::HandlerDispatch> {
                let key = (dispatch.req_type_id, dispatch.rsp_type_id);
                if direct_by_pair.insert(key, dispatch.dispatch).is_some() {
                    return Err(Error::di(format!(
                        "duplicate direct handler registration for request type '{}'; \
                         each (request, response) pair may have exactly one #[handler]",
                        dispatch.req_type_name
                    )));
                }
            }
            for encoder in inventory::iter::<webx_core::route::scan::DirectResponseEncoder> {
                encoder_by_pair.insert((encoder.req_type_id, encoder.rsp_type_id), encoder.encode);
            }
        }

        // Deterministic route order: `inventory` iteration order is not
        // specified, so sorting here makes startup diagnostics (duplicate
        // method+path, conflicting fallbacks) and logs reproducible.
        let mut route_entries: Vec<&RouteEntry> = if self.inventory_routes {
            inventory::iter::<RouteEntry>().collect()
        } else {
            tracing::info!(
                "[Host] route inventory scan disabled; no compiled routes are registered"
            );
            Vec::new()
        };
        if let Some(prefixes) = self.route_sources.as_deref() {
            let sources: Vec<&webx_core::route::scan::RouteSource> =
                inventory::iter::<webx_core::route::scan::RouteSource>().collect();
            let before = route_entries.len();
            route_entries.retain(|entry| {
                sources.iter().any(|source| {
                    source.method == entry.method
                        && source.path == entry.path
                        && prefixes
                            .iter()
                            .any(|prefix| source.module_path.starts_with(prefix))
                })
            });
            tracing::info!(
                before,
                after = route_entries.len(),
                prefixes = ?prefixes,
                "[Host] compiled route allow-list applied"
            );
        }
        route_entries.sort_by(|left, right| {
            (left.path, left.method.as_str(), left.handler_type).cmp(&(
                right.path,
                right.method.as_str(),
                right.handler_type,
            ))
        });

        for entry in route_entries {
            route_count += 1;
            // Macro-produced routes are always keyed by TypeId. The legacy name
            // map exists only for hand-written `RouteEntry::new` fixtures; using
            // it for a macro route would silently pick the wrong dispatch
            // function when two request types share a bare name.
            let dispatch_fn = match dispatch_by_id.get(&entry.req_type_id).copied() {
                Some(dispatch) => Some(dispatch),
                None if entry.rsp_type_id.is_some() => {
                    return Err(Error::di(format!(
                        "route `{} {}` ({}) has no TypeId dispatch; the route macro metadata is \
                         incomplete (mixed macro versions?)",
                        entry.method.as_str(),
                        entry.path,
                        entry.handler_type
                    )));
                }
                None => dispatch_map.get(entry.handler_type).copied(),
            };
            let stub = Arc::new(StubEndpoint {
                method: entry.method.as_str(),
                path: entry.path,
                handler_type: entry.handler_type,
                dispatch_fn,
                authorization: entry.authorization,
                authorization_dynamic: entry.authorization_dynamic,
                authorizers: authorizers.clone(),
                max_body_size: entry.max_body_size,
            });
            let direct = entry.rsp_type_id.and_then(|rsp| {
                let key = (entry.req_type_id, rsp);
                direct_by_pair
                    .get(&key)
                    .zip(encoder_by_pair.get(&key))
                    .map(|(dispatch, encoder)| (*dispatch, *encoder))
            });
            let engine_target: Arc<dyn webx_engine::RouteTarget> = match direct {
                Some((dispatch, encoder)) => Arc::new(crate::endpoint::DirectRouteTarget::new(
                    Arc::clone(&stub),
                    dispatch,
                    encoder,
                )),
                None => Arc::new(webx_engine::EndpointTarget::new(
                    Arc::clone(&stub) as Arc<dyn IEndpoint>
                )),
            };
            engine_router.try_insert(entry.method, entry.path, engine_target)?;
        }

        tracing::info!(
            routes = route_count,
            direct = direct_by_pair.len(),
            typed_behaviors = !direct_dispatch_enabled,
            "engine dispatch inventory"
        );

        let openapi_spec = generate_openapi_spec(
            "Rust WebX API",
            env!("CARGO_PKG_VERSION"),
            localizer.as_ref(),
        );
        let openapi_mounted = self.openapi_exposure.is_mounted(self.mode);
        if openapi_mounted {
            let require_auth = self.openapi_exposure.requires_authentication();
            let openapi_bytes = serde_json::to_vec(&openapi_spec).unwrap_or_default();
            let openapi_json: Arc<dyn IEndpoint> = Arc::new(OpenApiEndpoint::new(
                Arc::new(StaticJsonEndpoint::new(openapi_bytes)),
                require_auth,
            ));
            engine_router.try_insert(
                HttpMethod::Get,
                "/api/openapi.json",
                Arc::new(webx_engine::EndpointTarget::new(openapi_json)),
            )?;
            let openapi_html: Arc<dyn IEndpoint> = Arc::new(OpenApiEndpoint::new(
                Arc::new(StaticHtmlEndpoint { body: APIUI_HTML }),
                require_auth,
            ));
            engine_router.try_insert(
                HttpMethod::Get,
                "/api/openapi.html",
                Arc::new(webx_engine::EndpointTarget::new(openapi_html)),
            )?;
        }

        // Health check endpoints (IETF API Health Check application/health+json)
        // Probes are evaluated on each request (not baked at build time).
        let health_registry = Arc::clone(&self.health_registry);
        let health_endpoint: Arc<dyn IEndpoint> =
            Arc::new(HealthCheckEndpoint::new(Arc::clone(&health_registry)));
        engine_router.try_insert(
            HttpMethod::Get,
            "/health",
            Arc::new(webx_engine::EndpointTarget::new(Arc::clone(
                &health_endpoint,
            ))),
        )?;
        engine_router.try_insert(
            HttpMethod::Get,
            "/healthz",
            Arc::new(webx_engine::EndpointTarget::new(health_endpoint)),
        )?;

        // /health/live: liveness (process alive → pass, no probe queries)
        let live_body =
            serde_json::to_vec(&serde_json::json!({"status":"pass"})).unwrap_or_default();
        let live_endpoint: Arc<dyn IEndpoint> = Arc::new(StaticJsonEndpoint {
            body: live_body,
            content_type: "application/health+json",
        });
        engine_router.try_insert(
            HttpMethod::Get,
            "/health/live",
            Arc::new(webx_engine::EndpointTarget::new(live_endpoint)),
        )?;

        // /health/ready: readiness (queries registry, same as /health)
        let ready_endpoint: Arc<dyn IEndpoint> =
            Arc::new(HealthCheckEndpoint::new(health_registry));
        engine_router.try_insert(
            HttpMethod::Get,
            "/health/ready",
            Arc::new(webx_engine::EndpointTarget::new(ready_endpoint)),
        )?;

        // /health/startup: startup probe (503 until hosted services started and
        // startup stable; 200 afterwards, never reverting). Independent of
        // liveness/readiness.
        let startup_endpoint: Arc<dyn IEndpoint> =
            Arc::new(StartupEndpoint::new(Arc::clone(&startup_completed)));
        engine_router.try_insert(
            HttpMethod::Get,
            "/health/startup",
            Arc::new(webx_engine::EndpointTarget::new(startup_endpoint)),
        )?;

        // Admission counters: updated by the engine's accept loop, rendered by
        // `/metrics` when enabled.
        let admission_stats = Arc::new(webx_engine::shared::AdmissionStats::default());
        admission_stats.set_capacity(options.app.max_connections);

        if options.metrics.enabled {
            // Share the admission counters with `/metrics` (the engine updates
            // them; the host only renders the snapshot).
            let mut metrics_endpoint =
                MetricsEndpoint::new(http_metrics).with_admission(Arc::clone(&admission_stats));
            // Real-time counters are registered only when WebSocket routes exist.
            if let Ok(realtime_metrics) = provider.get::<webx_core::realtime::RealtimeMetrics>() {
                if let Some(registry) = provider
                    .get_all::<dyn webx_core::realtime::IConnectionRegistry>()
                    .into_iter()
                    .last()
                {
                    metrics_endpoint = metrics_endpoint.with_realtime(realtime_metrics, registry);
                }
            }
            if let Ok(events) = provider.get::<webx_core::mediator::EventMetrics>() {
                metrics_endpoint = metrics_endpoint.with_events(events);
            }
            if let Ok(meter) = provider.get::<dyn webx_core::metrics::IMeter>() {
                metrics_endpoint = metrics_endpoint.with_meter(meter);
            }
            let metrics_endpoint: Arc<dyn IEndpoint> = Arc::new(metrics_endpoint);
            engine_router.try_insert(
                HttpMethod::Get,
                "/metrics",
                Arc::new(webx_engine::EndpointTarget::new(metrics_endpoint)),
            )?;
        }

        if self.mode == AppMode::Development {
            let version = env!("CARGO_PKG_VERSION");
            tracing::info!("");
            tracing::info!("  ----------------------------------------------------------------");
            tracing::info!("    Rust WebX Framework v{}", version);
            tracing::info!("  ----------------------------------------------------------------");
            tracing::info!("    App:      {}", options.app.name);
            tracing::info!(
                "    CORS:     {}",
                if options.cors.origins.is_empty() {
                    "disabled (no origins configured)"
                } else {
                    "enabled"
                }
            );
            tracing::info!(
                "    Deploy:   {} ({})",
                options.deployment.mode.as_str(),
                if options.deployment.is_multi_replica() {
                    "multi-replica"
                } else {
                    "single replica"
                }
            );
            if let Some(source) = spa_source.as_ref() {
                tracing::info!("    SPA Root: {}", source.disk_root());
                if let Some(assets) = source.embedded() {
                    tracing::info!(
                        "    Embedded: {} files, {:.1} MiB from {:.1} MiB (built from {})",
                        assets.len(),
                        assets.total_bytes() as f64 / (1024.0 * 1024.0),
                        assets.total_raw_bytes() as f64 / (1024.0 * 1024.0),
                        assets.root(),
                    );
                }
            }
            if route_count > 0 {
                tracing::info!("    Routes:   {} registered", route_count);
            }
            crate::diagnostics::log_startup_diagnostics();
            let banner_urls = if options.app.urls.is_empty() {
                vec!["http://localhost:5000".to_string()]
            } else {
                options
                    .app
                    .urls
                    .iter()
                    .map(|u| u.replace("0.0.0.0", "localhost"))
                    .collect::<Vec<_>>()
            };
            if openapi_mounted {
                for url in &banner_urls {
                    tracing::info!("    OpenAPI:  {}/api/openapi.html", url);
                    tracing::info!("    OpenAPI:  {}/api/openapi.json", url);
                }
            }
            tracing::info!("  ----------------------------------------------------------------");
            tracing::info!("");
        } else if route_count > 0 {
            tracing::info!("{} route(s) registered", route_count);
        }

        if let Some(spa) = spa_fallback.clone() {
            let fallback: Arc<dyn IEndpoint> =
                Arc::new(crate::endpoint::SpaFallbackEndpoint::new(spa));
            engine_router.set_fallback(Arc::new(webx_engine::EndpointTarget::new(fallback)));
        }

        let error_writers = Arc::new(self.error_writers);

        // Build the 2.0 engine state. TLS is attached per run for HTTPS
        // listeners; the common assemble path keeps it out of `Shared`.
        let mut engine_config = webx_engine::EngineConfig::from_options(&options);
        engine_config.mode = self.mode;
        let (engine_shutdown, _) = tokio::sync::watch::channel(false);
        let engine = Arc::new(webx_engine::Shared {
            config: Arc::new(engine_config),
            router: Arc::new(engine_router),
            pipeline: Arc::new(webx_engine::Pipeline::new(pipeline.stages().to_vec())),
            dispatch: Arc::clone(&dispatch_runtime),
            body_limits: Arc::clone(&body_limits),
            error_writers: Arc::clone(&error_writers),
            tls: None,
            shutdown: engine_shutdown,
            shutdown_token: CancellationToken::new(),
            immediate_shutdown: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            immediate_watch: tokio::sync::watch::channel(false).0,
            started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            admission: Arc::clone(&admission_stats),
        });
        // Resolve all registered hosted services from the DI container.
        // These will be started when `run()` is called and stopped on shutdown.
        //
        // Sort by `order()` (stable): equal orders keep the DI registration
        // order, so the historical registration-order behavior is unchanged and
        // `add_hosted_service_ordered` can move a service earlier/later.
        let mut hosted_services: Vec<Arc<dyn IHostedService>> =
            provider.get_all::<dyn IHostedService>();
        hosted_services.sort_by_key(|service| service.order());

        // The draining gauge has a fixed, label-free series. Without a registered
        // meter the no-op meter keeps the same shape but emits nothing. The series
        // is not materialized at build time (a zero-valued gauge would be an extra
        // baseline series); it reads 0 while serving and is set to 1 in the
        // shutdown bridge.
        let draining_gauge: Arc<dyn Gauge> = provider
            .get::<dyn IMeter>()
            .ok()
            .map(|meter| meter.gauge("host_draining", &[]))
            .unwrap_or_else(|| Arc::new(NoopMeter).gauge("host_draining", &[]));

        let startup_report =
            crate::startup_report::build_report(startup_report, &options, &self.health_registry);

        Ok(Host {
            provider,
            dispatch_runtime,
            options,
            endpoints,
            localizer,
            engine,
            spa_source,
            shutdown: Arc::new(tokio::sync::watch::channel(false).0),
            hosted_services: Arc::new(hosted_services),
            hosted_stopped: Arc::new(tokio::sync::OnceCell::new()),
            shutdown_token,
            state: AtomicU8::new(HostState::Built.load()),
            direct_dispatch_enabled,
            http_transports: self.http_transports,
            health_registry: self.health_registry,
            startup_completed,
            startup_warmups: Arc::new(self.startup_warmups),
            draining_gauge,
            startup_report,
        })
    }

    /// Build the host, panicking on configuration errors (fail fast at startup).
    ///
    /// Equivalent to [`HostBuilder::try_build`] followed by a panic that keeps
    /// the historical message, so a misconfigured deployment stops the process
    /// instead of serving with weakened guards. When several keys are invalid the
    /// panic lists all of them in the same aggregate message `try_build` returns.
    /// Call `try_build` directly when the caller wants to handle the error itself.
    pub fn build(self) -> Host {
        match self.try_build() {
            Ok(host) => host,
            // `Error::di` carries the operator-facing text without a variant
            // prefix, keeping the panic message identical to pre-0.10 builds.
            Err(error) => panic!("{}", build_failure_message(&error)),
        }
    }
}

/// Map a rust-dix provider build failure to the host `Error::di` form.
fn build_provider_error(error: rust_dix::RdiError) -> Error {
    Error::di(format!(
        "Failed to build ServiceProvider: {}. Check your DI registrations.",
        error
    ))
}

/// Fail closed at **build** time when mTLS is half-configured.
///
/// Without this, `ClientAuth=Required` with an HTTP-only listener would build a
/// host that silently serves plaintext; the engine would only reject it when
/// `run()` starts a listener.
///
/// Retained as the single rule implementation: [`crate::config_validation::validate_options`]
/// calls it and turns the first failure into a [`crate::config_validation::ConfigViolation`]
/// for the aggregate startup report.
pub(crate) fn validate_tls_client_auth(options: &AppOptions) -> Result<()> {
    let tls = &options.tls;
    let enabled = tls.client_auth != webx_core::config::TlsClientAuth::Off;
    if !enabled {
        if !tls.client_ca_path.trim().is_empty() {
            return Err(Error::di(
                "Tls.ClientCaPath is set but Tls.ClientAuth is Off".to_string(),
            ));
        }
        return Ok(());
    }
    if tls.client_ca_path.trim().is_empty() {
        return Err(Error::di(
            "Tls.ClientAuth requires Tls.ClientCaPath".to_string(),
        ));
    }
    if !std::path::Path::new(&tls.client_ca_path).is_file() {
        return Err(Error::di(format!(
            "Tls.ClientCaPath '{}' does not exist",
            tls.client_ca_path
        )));
    }
    if !options
        .app
        .urls
        .iter()
        .any(|url| url.starts_with("https://"))
    {
        return Err(Error::di(
            "Tls.ClientAuth requires at least one https:// App.Urls listener".to_string(),
        ));
    }
    Ok(())
}

/// Operator-facing text of a `try_build` failure, without the `Error` variant
/// prefix (the `build()` panic message must not change in 0.10).
fn build_failure_message(error: &Error) -> String {
    error
        .public_detail()
        .or_else(|| error.operator())
        .map(str::to_string)
        .unwrap_or_else(|| error.to_string())
}

/// Handle for a running server, allowing programmatic graceful shutdown.
pub struct ServerHandle {
    shutdown: ShutdownSignal,
    shutdown_token: CancellationToken,
}

impl ServerHandle {
    /// Signal the server to stop accepting new connections and begin
    /// draining existing ones.
    ///
    /// The signal is stored in a `watch` channel, so calling this before the
    /// server's accept loops start is not lost. The host shutdown token is
    /// cancelled at the same time, which lets long SSE responses end with a
    /// `server_shutdown` event instead of waiting for the drain timeout.
    pub fn shutdown(self) {
        trigger_shutdown(&self.shutdown, &self.shutdown_token);
    }
}

/// A fully built server that owns its runtime lifecycle.
///
/// Created via `Host::into_server()`. Provides a graceful shutdown
/// handle alongside the `run()` method.
///
/// ```ignore
/// let server = Host::builder().build().into_server();
/// let handle = server.handle();
/// tokio::spawn(async move { server.run().await });
/// handle.shutdown();
/// ```
pub struct Server {
    host: Host,
}

impl Server {
    /// Start listening on all configured URLs.
    pub async fn run(self) -> Result<()> {
        self.host.run().await
    }

    /// Start listening on a single address (convenience).
    pub async fn run_at(self, addr: &str) -> Result<()> {
        self.host.run_at(addr).await
    }

    /// Obtain a shutdown handle before starting.
    pub fn handle(&self) -> ServerHandle {
        self.host.server_handle()
    }
}

impl Default for HostBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl Host {
    pub fn builder() -> HostBuilder {
        HostBuilder::new()
    }

    pub fn options(&self) -> &AppOptions {
        &self.options
    }

    /// Health/readiness registry shared with the probe endpoints.
    pub fn health_registry(&self) -> &Arc<HealthCheckRegistry> {
        &self.health_registry
    }

    /// D-04 structured startup report. The report contains no secret material;
    /// secret sources keep a source label and an opaque truncated fingerprint.
    pub fn startup_report(&self) -> &rust_dix::StartupReport {
        &self.startup_report
    }

    /// Whether the host has entered graceful shutdown (draining).
    ///
    /// While draining, `/health/ready` and `/health` answer `503` regardless of
    /// contributor verdicts.
    pub fn is_draining(&self) -> bool {
        self.health_registry.is_draining()
    }

    /// Whether host startup has completed (hosted services started, startup
    /// stable). Drives `/health/startup`; once `true` it never reverts.
    pub fn is_startup_completed(&self) -> bool {
        self.startup_completed.load(Ordering::Acquire)
    }

    /// Root DI container for this host instance.
    pub fn provider(&self) -> &Arc<ServiceProvider> {
        &self.provider
    }

    /// Engine state this host runs with (router, pipeline, config, admission).
    ///
    /// In-crate wire/test harnesses drive one connection through the real engine
    /// loop and need the exact [`webx_engine::Shared`]; deliberately not public
    /// API.
    pub(crate) fn engine_shared(&self) -> Arc<webx_engine::Shared> {
        Arc::clone(&self.engine)
    }

    /// Whether this host serves the direct (non-mediated) HTTP dispatch path.
    ///
    /// Diagnostic/test hook: the decision is per host and depends only on
    /// whether this host's own service collection registered a typed pipeline
    /// behavior. Other hosts built in the same process do not affect it.
    #[doc(hidden)]
    pub fn uses_direct_dispatch(&self) -> bool {
        self.direct_dispatch_enabled
    }

    /// Dispose the DI provider after the server and hosted services stopped.
    ///
    /// rust-dix releases singletons/root-scoped instances in reverse creation
    /// order, runs cleanup closures in reverse registration order and marks the
    /// provider disposed; later resolution returns `ProviderDisposed`. The call
    /// is idempotent, so a second shutdown is harmless.
    fn dispose_di(&self) {
        self.provider.dispose();
        tracing::debug!("[Host] DI provider disposed");
    }

    /// Immediate, non-graceful teardown used when a supervising future is
    /// dropped. Normal shutdowns use [`Host::stop`] or `ServerHandle::shutdown`.
    fn request_immediate_shutdown(&self) {
        trigger_shutdown(&self.shutdown, &self.shutdown_token);
        self.engine.trigger_immediate_shutdown();
    }

    /// Stop every hosted service exactly once (reverse start order).
    ///
    /// Two callers race here on purpose: the shutdown watcher stops workers as
    /// soon as the signal arrives, and the teardown path calls in after the
    /// listeners finish. The cell makes the second call a no-op instead of
    /// running `stop()` twice on services whose cleanup is not idempotent.
    async fn stop_hosted_services_once(&self) {
        let services = Arc::clone(&self.hosted_services);
        self.hosted_stopped
            .get_or_init(|| async move { stop_hosted_services(&services).await })
            .await;
    }

    /// Spawn the task that stops hosted services the moment shutdown starts.
    ///
    /// Waiting for the listeners to drain first would let workers keep running
    /// (and keep touching databases/caches) while the process is already
    /// closing; cancelling them first is what `BackgroundService` promises.
    /// The returned handle is aborted once teardown is done so a host that ends
    /// without a shutdown signal does not leak the watcher.
    fn spawn_hosted_shutdown_watcher(&self) -> tokio::task::JoinHandle<()> {
        let mut shutdown = self.shutdown.subscribe();
        let stopped = Arc::clone(&self.hosted_stopped);
        let services = Arc::clone(&self.hosted_services);
        tokio::spawn(async move {
            // `wait_for` returns immediately when the signal was already sent.
            if shutdown.wait_for(|signalled| *signalled).await.is_ok() {
                stopped
                    .get_or_init(|| async move { stop_hosted_services(&services).await })
                    .await;
            }
        })
    }

    /// Instance-scoped dispatch runtime (provider + handler cache).
    pub fn dispatch_runtime(&self) -> &Arc<DispatchRuntime> {
        &self.dispatch_runtime
    }

    /// Endpoint metadata for this host.
    ///
    /// Built once from the compile-time route table; use it instead of reading
    /// `inventory` directly. Resolve names through [`Self::localizer`] or the
    /// DI-registered `IStringLocalizer`.
    pub fn endpoints(&self) -> &dyn IEndpointCatalog {
        &*self.endpoints
    }

    /// Localizer for this host's configured `Culture.Default`.
    pub fn localizer(&self) -> &dyn IStringLocalizer {
        &*self.localizer
    }

    /// Start the server on all URLs configured in AppOptions.app.Urls.
    ///
    /// Automatically detects http:// and https:// URLs from the array.
    /// Starts a plain TCP listener for each http:// URL and a TLS listener
    /// for each https:// URL. All listeners run concurrently.
    ///
    /// Supports graceful shutdown on Ctrl+C/SIGTERM with 30s connection drain.
    ///
    /// # Example
    ///
    /// ```json
    /// { "App": { "Urls": ["http://localhost:5000", "https://localhost:5030"] } }
    /// ```
    pub async fn run(&self) -> Result<()> {
        let urls = if self.options.app.urls.is_empty() {
            vec!["http://0.0.0.0:5000".to_string()]
        } else {
            self.options.app.urls.clone()
        };

        let mut parsed = Vec::with_capacity(urls.len());
        for url in urls {
            let (scheme, addr) = parse_url(&url)?;
            parsed.push((scheme.to_string(), addr));
        }
        self.run_on(parsed).await
    }

    /// Bind every configured address first, then run one engine worker pool per
    /// listener sharing the host's DI, router, pipeline and shutdown signal.
    async fn run_on(&self, urls: Vec<(String, String)>) -> Result<()> {
        if urls.is_empty() {
            return Err(Error::bad_request("no URLs configured".to_string()));
        }

        let mut listeners = Vec::with_capacity(urls.len());
        for (scheme, addr) in urls {
            if scheme != "http" && scheme != "https" {
                return Err(Error::bad_request(format!(
                    "Unsupported URL scheme '{scheme}'; use http:// or https://"
                )));
            }
            let listener = std::net::TcpListener::bind(&addr).map_err(|err| {
                Error::bad_request(format!("failed to bind HTTP on {addr}: {err}"))
            })?;
            listeners.push((scheme, addr, listener));
        }

        let mut tls_configs = Vec::with_capacity(listeners.len());
        if self.options.tls.client_auth != webx_core::config::TlsClientAuth::Off
            && !listeners.iter().any(|(scheme, _, _)| scheme == "https")
        {
            return Err(Error::bad_request(
                "Tls.ClientAuth requires at least one https:// listener".to_string(),
            ));
        }
        for (scheme, _, _) in &listeners {
            if scheme == "https" {
                let tls = &self.options.tls;
                if tls.cert_path.is_empty() || tls.key_path.is_empty() {
                    return Err(Error::bad_request(
                        "HTTPS URLs require Tls.CertPath and Tls.KeyPath".to_string(),
                    ));
                }
                tls_configs.push(Some(webx_engine::tls::with_key_log(
                    webx_engine::tls::build_server_config_with_client_auth(
                        &tls.cert_path,
                        &tls.key_path,
                        &tls.client_ca_path,
                        tls.client_auth,
                    )?,
                    self.engine.config.mode,
                )));
            } else {
                tls_configs.push(None);
            }
        }

        if self
            .state
            .compare_exchange(
                HostState::Built.load(),
                HostState::Running.load(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return Err(Error::state(
                "Host is single-use; build a new Host to run again".to_string(),
            ));
        }
        let mut run_guard = HostRunGuard::new(self);

        if let Err(err) = start_hosted_services(&self.hosted_services).await {
            // Startup rollback already stopped the services that did start; the
            // provider is still valid, so leave the host retryable instead of
            // disposing it and turning every later construction into a 500.
            self.state.store(HostState::Built.load(), Ordering::Release);
            run_guard.disarm();
            return Err(err);
        }

        // Run the optional startup warmup hooks before the startup probe passes.
        // An empty list (the default) leaves startup unchanged; a hook failure
        // aborts startup and keeps `/health/startup` at 503.
        for hook in self.startup_warmups.iter() {
            if let Err(err) = hook.warmup().await {
                tracing::error!(warmup = hook.name(), "startup warmup failed");
                self.state.store(HostState::Built.load(), Ordering::Release);
                run_guard.disarm();
                return Err(err);
            }
        }

        // D-04: structured startup summary. One-line summary at INFO, the full
        // JSON payload at DEBUG. The payload carries no secret material.
        tracing::info!("{}", self.startup_report.log_summary());
        if let Ok(json) = serde_json::to_string(&self.startup_report) {
            tracing::debug!(startup_report = %json, "structured startup report");
        }

        // Hosted services are up and startup contributors are stable: the
        // startup probe turns 200 here and never reverts for the process life.
        self.startup_completed.store(true, Ordering::Release);

        install_shutdown_handler(Arc::clone(&self.shutdown), self.shutdown_token.clone());
        let signal_listener =
            spawn_async_shutdown_listener(Arc::clone(&self.shutdown), self.shutdown_token.clone());
        let hosted_watcher = self.spawn_hosted_shutdown_watcher();

        let engine_for_shutdown = (*self.engine).clone();
        let registry_for_shutdown = Arc::clone(&self.health_registry);
        let pre_stop_delay = Duration::from_millis(self.options.deployment.pre_stop_delay_ms);
        let mut host_shutdown = self.shutdown.subscribe();
        let draining_gauge_for_shutdown = Arc::clone(&self.draining_gauge);
        let shutdown_bridge = tokio::spawn(async move {
            if host_shutdown.wait_for(|value| *value).await.is_ok() {
                // Drain phase: refuse new traffic (readiness 503) before the
                // listener stops, then honour the configured pre-stop delay.
                registry_for_shutdown.set_draining(true);
                draining_gauge_for_shutdown.set(1.0);
                if !pre_stop_delay.is_zero() {
                    tokio::time::sleep(pre_stop_delay).await;
                }
                engine_for_shutdown.trigger_shutdown();
            }
        });

        // The reverse direction matters on engine-internal failure: the engine
        // signals its own shutdown before it drains. Mirror that into the host
        // watch so hosted services stop before in-flight requests are joined.
        let engine_shutdown_watch = self.engine.shutdown.subscribe();
        let host_shutdown_signal = Arc::clone(&self.shutdown);
        let host_shutdown_token = self.shutdown_token.clone();
        let engine_to_host_shutdown = tokio::spawn(async move {
            let mut watch = engine_shutdown_watch;
            if watch.wait_for(|value| *value).await.is_ok() {
                trigger_shutdown(&host_shutdown_signal, &host_shutdown_token);
            }
        });

        let mut engine_listeners = Vec::with_capacity(listeners.len());
        for ((_scheme, _addr, raw), tls) in listeners.into_iter().zip(tls_configs) {
            engine_listeners.push(match tls {
                Some(tls) => webx_engine::Listener::tls(raw, tls),
                None => webx_engine::Listener::plain(raw),
            });
        }

        // One Shared, one worker pool, one global connection governor for all
        // URLs. TLS is per Listener; `config.tls` must not leak one certificate
        // onto another listener.
        let mut shared = (*self.engine).clone();
        shared.shutdown_token = self.shutdown_token.clone();
        let mut config = (*shared.config).clone();
        config.tls = None;
        shared.config = Arc::new(config);
        shared.tls = None;
        let shared = Arc::new(shared);

        // Listener-level transports (HTTP/3, ...) run alongside the hyper
        // listeners against the same shared pipeline and shutdown signal.
        let mut transport_tasks = Vec::with_capacity(self.http_transports.len());
        for transport in &self.http_transports {
            let engine = webx_engine::Server::new(Arc::clone(&shared));
            let transport = Arc::clone(transport);
            let label = transport.kind();
            // The adapter owns its protocol-level drain budget; the host only
            // enforces it (and aborts a backend that refuses to stop).
            let stop_budget = transport.stop_budget();
            let task = tokio::spawn(async move {
                if let Err(error) = engine.run_transport(transport).await {
                    tracing::warn!(transport = label, %error, "host: transport backend stopped");
                }
            });
            transport_tasks.push((task, stop_budget, label));
        }

        let shutdown_timeout = self.options.deployment.shutdown_timeout_ms;
        let mut listeners_task = tokio::spawn(async move {
            webx_engine::Server::new(Arc::clone(&shared))
                .run_listeners(engine_listeners)
                .await
        });

        let run_result = if shutdown_timeout > 0 {
            match tokio::time::timeout(Duration::from_millis(shutdown_timeout), &mut listeners_task)
                .await
            {
                Ok(joined) => joined.unwrap_or_else(|join_error| {
                    tracing::error!(%join_error, "host: listeners task panicked while stopping");
                    Err(webx_core::error::Error::internal(
                        "listeners task panicked".to_string(),
                    ))
                }),
                Err(_) => {
                    // Hard ceiling: the drain + hosted-stop sequence refused to
                    // finish within `ShutdownTimeoutMs`. Abandon pending
                    // connections so the process can release its resources.
                    tracing::warn!(
                        timeout_ms = shutdown_timeout,
                        "host: shutdown hard cutoff reached; forcing immediate shutdown"
                    );
                    self.engine.trigger_immediate_shutdown();
                    let _ = tokio::time::timeout(Duration::from_millis(50), listeners_task).await;
                    Ok(())
                }
            }
        } else {
            listeners_task.await.unwrap_or_else(|join_error| {
                tracing::error!(%join_error, "host: listeners task panicked");
                Err(webx_core::error::Error::internal(
                    "listeners task panicked".to_string(),
                ))
            })
        };

        // The shared shutdown signal stops transports; wait for their graceful
        // close, then abort a backend that refuses to stop within its own budget.
        for (task, stop_budget, label) in transport_tasks {
            if run_result.is_err() {
                task.abort();
                continue;
            }
            let abort = task.abort_handle();
            match tokio::time::timeout(stop_budget, task).await {
                Ok(Ok(())) => {}
                Ok(Err(join_error)) => {
                    if join_error.is_panic() {
                        tracing::error!(
                            transport = label,
                            %join_error,
                            "host: transport backend panicked while stopping"
                        );
                    }
                }
                Err(_) => {
                    tracing::warn!(
                        transport = label,
                        budget = ?stop_budget,
                        "host: transport backend did not stop within its budget; aborting"
                    );
                    abort.abort();
                }
            }
        }

        // Stop hosted services under the overall shutdown hard cutoff when one
        // is configured; the engine drain and stream budgets already bound the
        // connection phase. A cutoff expiry abandons a service that refuses to
        // stop so the process can release its resources.
        if shutdown_timeout > 0 {
            let stop = self.stop_hosted_services_once();
            if tokio::time::timeout(Duration::from_millis(shutdown_timeout), stop)
                .await
                .is_err()
            {
                tracing::warn!(
                    timeout_ms = shutdown_timeout,
                    "host: hosted services did not stop within the shutdown hard cutoff"
                );
                self.engine.trigger_immediate_shutdown();
            }
        } else {
            self.stop_hosted_services_once().await;
        }
        shutdown_bridge.abort();
        engine_to_host_shutdown.abort();
        hosted_watcher.abort();
        signal_listener.abort();

        if run_result.is_ok() {
            self.dispose_di();
            self.state
                .store(HostState::Disposed.load(), Ordering::Release);
        } else {
            // A join timeout can leave a blocking worker alive; disposing the
            // provider here would let that worker resolve a disposed container.
            // Keep the provider and make the host permanently unusable.
            self.state
                .store(HostState::Failed.load(), Ordering::Release);
        }
        run_guard.disarm();
        run_result
    }

    /// Start the server at a single explicit address.
    ///
    /// This is the engine path: bind once, start hosted services, map both
    /// shutdown directions (host↔engine), then let the shared worker pool
    /// accept/drain.
    pub async fn run_at(&self, addr: &str) -> Result<()> {
        let (scheme, bind_addr) = match parse_url(addr) {
            Ok((scheme, bind_addr)) => (scheme.to_string(), bind_addr),
            Err(_) => ("http".to_string(), addr.to_string()),
        };
        self.run_on(vec![(scheme, bind_addr)]).await
    }

    /// Return a `ServerHandle` that can be used to signal graceful shutdown
    /// from application code (e.g., integration tests, health checks).
    ///
    /// ```ignore
    /// let host = Host::builder().build();
    /// let handle = host.server_handle();
    /// tokio::spawn(async move { host.run().await });
    /// // ... later:
    /// handle.shutdown();
    /// ```
    /// The host's clock (2.4-5).
    ///
    /// Resolves the registered [`webx_core::time::IClock`]; hosts built through
    /// [`HostBuilder`] always have one (system clock by default, test clock when
    /// [`HostBuilder::use_clock`] was used).
    pub fn clock(&self) -> Arc<dyn webx_core::time::IClock> {
        self.provider
            .get::<dyn webx_core::time::IClock>()
            .unwrap_or_else(|_| Arc::new(webx_core::time::SystemClock))
    }

    pub fn server_handle(&self) -> ServerHandle {
        ServerHandle {
            shutdown: Arc::clone(&self.shutdown),
            shutdown_token: self.shutdown_token.clone(),
        }
    }

    /// Consume the host and return a `Server` that owns the runtime lifecycle.
    ///
    /// The returned `Server` can be `.run().await`-ed and provides a
    /// handle for graceful shutdown.
    pub fn into_server(self) -> Server {
        Server { host: self }
    }
}

#[async_trait::async_trait]
impl IHost for Host {
    async fn run(&self, addr: &str) -> Result<()> {
        self.run_at(addr).await
    }
    async fn stop(&self) -> Result<()> {
        tracing::info!("Stop requested.");
        trigger_shutdown(&self.shutdown, &self.shutdown_token);
        Ok(())
    }
}

/// Stable-per-process id for this node's shared-presence members.
///
/// The host has no configured instance id; process id + startup time is enough
/// to keep two nodes from overwriting each other's presence members. It is not
/// a security boundary.
fn presence_node_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0);
    format!(
        "node-{}-{}-{}",
        std::process::id(),
        started,
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

fn trigger_shutdown(shutdown: &ShutdownSignal, token: &CancellationToken) {
    // `send_replace` stores the value unconditionally. `send` would fail while
    // no receiver exists (e.g. `handle.shutdown()` called before `run()`
    // subscribes) and silently drop the signal — the exact bug this type
    // replaces `Notify` for.
    shutdown.send_replace(true);
    // Wake long-lived responses (SSE) so they can close cleanly before the
    // drain deadline instead of being aborted.
    token.cancel();
}

fn install_shutdown_handler(shutdown: ShutdownSignal, token: CancellationToken) {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Mutex, OnceLock, Weak};

    /// A host that is alive: its watch signal plus the token registered in DI.
    type LiveHost = (Weak<tokio::sync::watch::Sender<bool>>, CancellationToken);

    static HANDLERS: OnceLock<Mutex<Vec<LiveHost>>> = OnceLock::new();
    static CTRL_COUNT: AtomicUsize = AtomicUsize::new(0);
    static INSTALLED: AtomicBool = AtomicBool::new(false);

    let handlers = HANDLERS.get_or_init(|| Mutex::new(Vec::new()));
    {
        let mut registered = handlers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Drop hosts that have already exited before adding this one.
        registered.retain(|(weak, _)| weak.strong_count() > 0);
        registered.push((Arc::downgrade(&shutdown), token));
    }

    // `ctrlc::set_handler` is process-wide and may only be called once. The
    // flag (not the registry length) decides: hosts may come and go, but the
    // handler stays installed and raises whichever hosts are alive.
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }

    if let Err(e) = ctrlc::set_handler(move || {
        let n = CTRL_COUNT.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            tracing::info!("Shutdown signal received, draining connections...");
            let registered = handlers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for (weak, token) in registered.iter() {
                if let Some(shutdown) = weak.upgrade() {
                    trigger_shutdown(&shutdown, token);
                }
            }
        } else {
            tracing::warn!("Second interrupt — force exiting.");
            std::process::exit(130);
        }
    }) {
        tracing::warn!("Could not install Ctrl+C handler: {}", e);
    }
}

fn spawn_async_shutdown_listener(
    shutdown: ShutdownSignal,
    token: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let cancelled = token.clone();
    tokio::spawn(async move {
        // Exit if shutdown was triggered by another source (another host, an
        // explicit handle.shutdown(), or the server loop ending). Otherwise
        // each run() leaks a listener that holds the watch channel alive for
        // the entire process lifetime — a problem for tests and embedded
        // multi-host deployments.
        tokio::select! {
            _ = wait_for_shutdown_signal() => {
                tracing::info!("Async shutdown signal received, draining connections...");
                trigger_shutdown(&shutdown, &token);
            }
            _ = cancelled.cancelled() => {
                tracing::debug!("Shutdown listener stopped: already shutting down");
            }
        }
    })
}

async fn start_hosted_services(services: &[Arc<dyn IHostedService>]) -> Result<()> {
    if services.is_empty() {
        return Ok(());
    }
    tracing::info!("Starting {} hosted service(s)...", services.len());
    let mut started = 0usize;
    let mut timed_out: Option<usize> = None;
    let mut failure: Option<webx_core::error::Error> = None;

    for svc in services {
        // No ambient DI scope is created here: hosted services own their scope
        // via an injected `Arc<dyn ScopeFactory>` (rust-dix built-in) and dispose
        // it themselves, so scoped dependencies never outlive the service run.
        let attempt = tokio::time::timeout(
            std::time::Duration::from_secs(HOSTED_START_TIMEOUT_SECS),
            svc.start(),
        )
        .await;
        match attempt {
            Ok(Ok(())) => started += 1,
            Ok(Err(err)) => {
                failure = Some(err);
                break;
            }
            Err(_) => {
                timed_out = Some(started);
                failure = Some(webx_core::error::Error::internal(format!(
                    "hosted service start timed out after {HOSTED_START_TIMEOUT_SECS}s"
                )));
                break;
            }
        }
    }

    match failure {
        None => {
            tracing::info!("All {started} hosted service(s) started.");
            Ok(())
        }
        Some(err) => {
            // A timed-out `start` may have spawned its loop before blocking;
            // include it in the best-effort rollback.
            if let Some(index) = timed_out {
                if let Some(svc) = services.get(index) {
                    stop_hosted_service(index, svc).await;
                }
            }
            // Roll back the services that did start, newest first, so a failed
            // startup does not leave pools/loops running.
            for (index, svc) in services[..started].iter().enumerate().rev() {
                stop_hosted_service(index, svc).await;
            }
            Err(err)
        }
    }
}

async fn stop_hosted_services(services: &[Arc<dyn IHostedService>]) {
    if services.is_empty() {
        return;
    }
    tracing::info!("Stopping {} hosted service(s)...", services.len());
    for (index, svc) in services.iter().enumerate().rev() {
        stop_hosted_service(index, svc).await;
    }
    tracing::info!("All hosted services stopped.");
}

fn parse_url(url: &str) -> Result<(&str, String)> {
    if let Some(rest) = url.strip_prefix("https://") {
        Ok(("https", rest.to_string()))
    } else if let Some(rest) = url.strip_prefix("http://") {
        Ok(("http", rest.to_string()))
    } else {
        Err(webx_core::error::Error::bad_request(format!(
            "Invalid URL '{}'. Use http://host:port or https://host:port",
            url
        )))
    }
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            res = tokio::signal::ctrl_c() => {
                if let Err(e) = res {
                    tracing::warn!("Ctrl+C listener error: {}", e);
                }
            }
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::warn!("Ctrl+C listener error: {}", e);
        }
    }
}

async fn stop_hosted_service(index: usize, svc: &Arc<dyn IHostedService>) {
    match tokio::time::timeout(
        std::time::Duration::from_secs(HOSTED_STOP_TIMEOUT_SECS),
        svc.stop(),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::warn!(service_index = index, error = %err, "hosted service stop error")
        }
        Err(_) => tracing::error!(
            service_index = index,
            timeout_secs = HOSTED_STOP_TIMEOUT_SECS,
            "hosted service stop timed out"
        ),
    }
}
