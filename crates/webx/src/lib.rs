//! Umbrella crate for the rust-webx framework (package `rust-webx`, imported as
//! `webx`).
//!
//! Re-exports the whole framework so applications need a single dependency:
//!
//! ```toml
//! [dependencies]
//! rust-webx = "1.1"
//! ```
//!
//! ```ignore
//! use webx::*;
//! ```
//!
//! A dynamic authorizer receives the read-only [`AuthorizeContext`] for one
//! request; the umbrella re-exports it alongside the rest of the auth surface:
//!
//! ```rust
//! use webx::AuthorizeContext;
//!
//! // A dynamic authorizer inspects the borrowed context for one request.
//! fn inspect(_ctx: &AuthorizeContext<'_>) {}
//! ```
//!
//! The dependency name is `rust-webx`; the import name is `webx`. The same
//! applies to the sub-crates (`rust-webx-core` → `webx_core`,
//! `rust-webx-host` → `webx_host`, `rust-webx-macros` → `webx_macros`,
//! `rust-webx-spa` → `webx_spa`, `rust-webx-openapi` → `webx_openapi`).

// --- Core traits ---
pub use webx_core::action::{
    ContentResult, EndpointResult, FileResult, IActionResult, JsonResult, NoContentResult,
    Response, StatusCodeResult,
};
pub use webx_core::app::IHost;
pub use webx_core::auth::{
    AuthorizeContext, IAuthenticationHandler, IAuthenticationScheme, IClaims, IDynamicAuthorizer,
    IdentityUser, RequestUser,
};
pub use webx_core::authorization::{AccessCheck, AccessDecision, IAuthorizationClient};
pub use webx_core::cache::{
    cache_ext::DistributedCacheExtensions,
    options::DistributedCacheEntryOptions,
    trait_def::{CacheError, IDistributedCache},
};
pub use webx_core::client_info::{
    client_from_forwarded_for, resolve_client_info, ClientInfo, IpCidr,
};
pub use webx_core::config::{
    bind_config, bind_root, load_appsettings, try_bind_config, try_bind_root, try_load_appsettings,
    AppOptions, AppSection, ClientInfoSection, ConfigError, ConfigSources, CorsSection,
    CultureSection, IAppOptions, IdempotencySection, InvalidTokenBehavior, JwtAlgorithm,
    JwtJwksSourceSection, JwtRetiredSigningKeySection, JwtSection, JwtSigningSection,
    MetricsSection, RateLimitSection, TlsSection, DEFAULT_JWT_SCOPE_CLAIM,
    DEFAULT_JWT_SCOPE_SEPARATOR, MAX_JWT_TRUST_VALUES,
};
pub use webx_core::dispatch_runtime::DispatchRuntime;
pub use webx_core::error::{ActionResult, Error, ErrorKind, IErrorResponseWriter, Result};
pub use webx_core::error_codes::{ErrorCodeSpec, ERROR_CODES, FALLBACK_STATUS};
pub use webx_core::form::{
    sanitize_file_name, set_spool_root, spool_root, FormField, FormFile, FormFileBuilder,
    MultipartForm, SPOOL_FILE_PREFIX,
};
pub use webx_core::handler::{IEventHandler, IHostedService, IRequestHandler};
/// Background worker helpers: `BackgroundService`, `delay`, `CancellationToken`.
pub use webx_core::hosted as background;
pub use webx_core::hosted::{
    BackgroundService, BackgroundServiceHost, BackgroundServiceSpec, CancellationToken,
    HostedServiceSpec, PeriodicBackgroundService, ShutdownToken,
};
pub use webx_core::http::{
    content_disposition_value, read_json_body, write_json_response, ByteRange, Disposition,
    FileBody, FileSource, HttpStatus, IClaimsExt, IHttpContext, IHttpRequest, IHttpResponse,
    RequestBodyStream, ResponseBody, SeekableReader, STREAM_BUF_SIZE,
};
pub use webx_core::idempotency::{
    IIdempotencyStore, IdempotencyBegin, IdempotencyLease, IdempotentResponse, DEFAULT_LEASE,
    IDEMPOTENCY_KEY_HEADER, IDEMPOTENCY_REPLAYED_HEADER, REPLAYABLE_RESPONSE_HEADERS,
};
pub use webx_core::json;
pub use webx_core::keyset::{Cursor, CursorError, CursorPage, KeysetRequest, MAX_CURSOR_BYTES};
pub use webx_core::localization::{
    IStringLocalizer, LocalizationOptions, LocalizedString, StringLocalizer, TextRef,
};
pub use webx_core::locking::{AdvisoryLease, IAdvisoryLock};
pub use webx_core::media::{
    IMediaPlaneAdapter, InMemoryMediaPlaneAdapter, MediaSession, MediaStats, MediaTrackInfo,
    MediaTrackKind,
};
pub use webx_core::mediator::dispatch;
pub use webx_core::mediator::{
    dispatch_event_handlers, BoxedEventDispatch, BoxedEventHandlerCall, EventDispatchFn,
    EventDispatcher, EventHandlerCache, EventHandlerCall, EventHandlerFactory,
    EventHandlerRegistration, EventMessage, EventMetrics, EventMetricsSnapshot, EventRegistration,
    IEventPublisher, InMemoryEventPublisher, InMemoryEventWorker, DEFAULT_EVENT_QUEUE_CAPACITY,
};
pub use webx_core::mediator::{EventDelivery, IEventRequest, IMediator, IRequest};
pub use webx_core::metrics::{
    Counter, Gauge, Histogram, IMeter, MemoryMeter, MetricKind, MetricSample, NoopMeter,
};
pub use webx_core::middleware::{
    BoxedNextFuture, IMiddleware, MiddlewareSlot, NextStage, TimeoutMiddleware,
};
pub use webx_core::mode::AppMode;
pub use webx_core::notifications::{EmailMessage, IEmailSender, ISmsSender, SmsMessage};
pub use webx_core::operation::OperationResult;
pub use webx_core::options_monitor::{IOptionsMonitor, OptionsMonitor};
pub use webx_core::pagination::{PagedRequest, PagedResult};
pub use webx_core::paths::{
    app_base, framework_root, looks_like_app_base, looks_like_framework_root,
};
pub use webx_core::pipeline::{IPipelineBehavior, Next};
pub use webx_core::problem::{FieldError, ProblemDetails};
pub use webx_core::push::{
    IPushSender, PushMessage, PushNotification, PushOutcome, PushPlatform, PushPriority,
};
pub use webx_core::rate_limit::{
    IRateLimiter, RateLimitDecision, RateLimitPolicy, RateLimitRoute, RateLimitRule,
    RateLimitSubject,
};
pub use webx_core::realtime::{
    close_user_connections, BackpressurePolicy, CloseReason, ConnectionContext, ConnectionId,
    ConnectionMeta, ConnectionScope, ConnectionStats, IConnection, IConnectionRegistry,
    IOnlinePresence, IPresenceObserver, IRealtimeEventStore, IUpgradeSession, IWebSocketHandler,
    InMemoryConnectionRegistry, InMemoryOnlinePresence, InMemoryRealtimeEventStore,
    OnlinePresenceLimits, Presence, PresenceDirection, PresenceMember, PresenceScope,
    PresenceStatus, PresenceTransition, RealtimeEvent, RealtimeEventStoreLimits,
    RealtimeFanoutEvent, RealtimeMessage, RealtimeMetrics, RealtimeMetricsSnapshot,
    RealtimeUserFanoutEvent, ResumeFrame, ResumeRequest, SignalingKind, SignalingMessage,
    Transport, TransportKind, TurnCredentials, TurnRestConfig, UpgradedTransport, WebSocketLimits,
    DEFAULT_TURN_TTL_SECONDS, MAX_TURN_TTL_SECONDS,
};
pub use webx_core::request_context::RequestContext;
pub use webx_core::route::catalog::{
    EndpointCatalog, EndpointDescriptor, EndpointGuid, EndpointInfo, IEndpointCatalog,
};
pub use webx_core::route::diagnostics::{
    duplicate_handlers, format_route_diagnostics, orphan_handlers, orphan_route_details,
    orphan_routes, route_snapshots,
};
pub use webx_core::route::scan::ParamConstraint;
pub use webx_core::routing::{HttpMethod, IEndpoint, IRouter, RouteMeta};
pub use webx_core::schema;
pub use webx_core::schema::{ResponseSchemaEntry, SchemaEntry, SchemaNode};
pub use webx_core::schema_node_of;
pub use webx_core::secrets::{
    ChainSecretStore, EnvSecretStore, FileSecretStore, ISecretProtector, ISecretStore, SecretError,
    SecretRef, SecretValue, PROTECTED_SECRET_PREFIX,
};
pub use webx_core::security::{
    constant_time_eq, IClientCredentials, IPasswordHasher, IRefreshTokenStore, ISessionRepository,
    ISessionStore, ITokenIssuer, InMemoryRefreshTokenStore, InMemorySessionRepository,
    InMemorySessionStore, IssuedToken, OneTimeSecret, OneTimeSecretState, RefreshRotation,
    RefreshTokenRecord, RefreshTokenStatus, ServiceToken, SessionRecord, TokenClaims,
};
pub use webx_core::storage::{
    FileSystemObjectStore, IObjectStore, InMemoryObjectStore, ObjectMeta, PartEtag, RecordingMeta,
    RecordingSegment, RecordingStatus, StoredObject, UploadId,
};
pub use webx_core::stream::{SseEvent, SseResult, StreamEnd};
pub use webx_core::time::{IClock, SystemClock, TestClock};
pub use webx_core::validation::{
    char_len, email_is_valid, id_card_is_valid, phone_is_valid, url_is_valid, uuid_is_valid,
    Pattern,
};
pub use webx_core::IPatchable;

// --- DI extensions ---
pub use webx_core::route::binding;
pub use webx_core::route::binding::RequestModel;
pub use webx_core::route::ext::{
    is_mediator_active, should_scan_endpoints, typed_pipeline_count, IServiceCollectionExt,
};
pub use webx_core::route::scan::{
    bind_request, AuthorizeRule, BoxedBindFuture, BoxedBindFutureFn, BoxedDispatch,
    BoxedDispatchFn, BoxedDispatchFuture, DirectResponseEncoder, DirectResponseEncoderFn,
    HandlerCache, HandlerDispatch, HandlerDispatchFn, HandlerEntry, HandlerRegistration,
    HandlerRegistry, ParamMeta, RequestBinder, RequestParamEntry, RouteDispatch, RouteDispatchById,
    RouteDispatchFn, RouteEntry, RouteSource,
};

// --- HTTP layer ---
pub use webx_client::{
    BodySource, BulkheadPolicy, CallError, CallPolicy, HttpClient, HttpClientError,
    HttpClientOptions, HttpClientRegistry, IHttpClient, IHttpClientFactory, Idempotency,
    OutboundRequest, OutboundResponse, PolicyHttpClient, ResponseStream, SseStream,
    TransportErrorKind,
};
pub use webx_host::advisory_lock::InMemoryAdvisoryLock;
pub use webx_host::alt_svc::AltSvcMiddleware;
pub use webx_host::auth::{
    ApiKeyClaims, ApiKeyHeader, ApiKeyScheme, AuthMetrics, AuthOutcome, AuthenticationMiddleware,
    IApiKeyValidator, JwtScheme, AUTH_DURATION_METRIC, AUTH_REQUESTS_METRIC,
};
pub use webx_host::auth_basic::{
    BasicClaims, BasicScheme, IBasicCredentialValidator, BASIC_SCHEME_NAME,
};
pub use webx_host::auth_cookie::{
    CookieOptions, IssuedSession, SameSite, SessionCookieScheme, SESSION_COOKIE_SCHEME_NAME,
};
pub use webx_host::auth_dpop::{DpopConfig, DpopScheme, IDpopReplayStore, InMemoryDpopReplayStore};
pub use webx_host::auth_jwks::{
    HttpJwksFetcher, IJwksFetcher, IJwtKeyResolver, Jwk, JwkSet, JwksHealthCheck, JwksResolver,
    LocalFirstKeyResolver, MultiIssuerKeyResolver, ResolvedJwk, StaticKeyResolver,
    JWKS_MAX_DOCUMENT_BYTES,
};
pub use webx_host::auth_jwt::{
    apply_jwt_secret_file, jwt_middleware, jwt_middleware_with_revocation, JwtAuth, JwtClaims,
    JwtKeySet, JwtSecret, JwtSigningKey, JwtTokenIssuer, JwtValidation, JwtValidationBuilder,
    DEFAULT_CLOCK_SKEW_SECONDS, DEFAULT_MAX_TOKEN_BYTES, DEFAULT_TOKEN_LIFETIME,
    MAX_JWT_SIGNING_KEY_ID_LEN, MIN_JWT_SECRET_LEN, MIN_RSA_SIGNING_KEY_BITS,
};
pub use webx_host::auth_mtls::{IMtlsIdentityResolver, MtlsScheme};
pub use webx_host::authorization_http::{AuthorizationHttpConfig, HttpAuthorizationClient};
pub use webx_host::authz::collect_authorizers;
pub use webx_host::authz::AuthorizerSet;
pub use webx_host::compression::{compress_gzip, CompressionConfig, CompressionMiddleware};
pub use webx_host::config_validation::{format_violations, validate_options, ConfigViolation};
pub use webx_host::cors::{CorsConfig, CorsMiddleware};
pub use webx_host::csrf::{CsrfConfig, CsrfMiddleware};
pub use webx_host::diagnostics::log_startup_diagnostics;
pub use webx_host::endpoint::{
    ControllerEndpoint, RequestEndpoint, StaticHtmlEndpoint, StaticJsonEndpoint,
};
pub use webx_host::health::{
    HealthCheckEntry, HealthCheckFn, HealthCheckRegistry, HealthCheckSpec, HealthStatus,
    IHealthCheck, DEFAULT_HEALTH_CHECK_TIMEOUT,
};
pub use webx_host::idempotency::{IdempotencyMiddleware, InMemoryIdempotencyStore};
pub use webx_host::introspection::{
    IntrospectionBasicAuth, IntrospectionResponse, TokenIntrospector, TokenRevoker,
};
pub use webx_host::login::{
    default_password_concurrency, verify_password_or_dummy, BoundedPasswordHasher, ILoginThrottle,
    LoginThrottleDecision, MemoryLoginThrottle, PasswordPolicy, ThrottlePolicy, MAX_PASSWORD_BYTES,
};
pub use webx_host::memory_cache::CacheOptions;
pub use webx_host::memory_cache::MemoryCache;
pub use webx_host::notifications::{InMemoryEmailSender, InMemorySmsSender};
pub use webx_host::openapi::OpenApiExposure;
#[cfg(feature = "password-argon2")]
pub use webx_host::password_argon2::{Argon2Params, Argon2PasswordHasher};
pub use webx_host::pipeline::{HandlerFn, MiddlewarePipeline};
pub use webx_host::push::InMemoryPushSender;
pub use webx_host::rate_limit::{
    token_bucket, InMemoryRateLimiter, RateLimitMiddleware, RateLimiter,
};
pub use webx_host::refresh::{
    revoke_session_and_family, FamilyRevocation, IssuedRefreshToken, RefreshTokenService,
    RotateOutcome,
};
pub use webx_host::request_id::RequestIdMiddleware;
pub use webx_host::request_tracing::{RequestTracing, RequestTracingWithBaggage};
pub use webx_host::router::Router;
pub use webx_host::secret_protector::{protector_from_base64_keys, AesGcmSecretProtector};
pub use webx_host::security_headers::SecurityHeadersMiddleware;
pub use webx_host::server::{Host, HostAppBuilder, HostBuilder, Server, ServerHandle};
pub use webx_host::session_cache::CachedSessionStore;
#[cfg(feature = "testing")]
pub use webx_host::testing::{free_port, spawn, spawn_with_health, wait_until_ready, TestServer};
pub use webx_host::testing::{ChaosControl, TestHost, WireConnection};
pub use webx_host::timing::TimingMiddleware;
pub use webx_host::MiddlewareSpec;

// --- Mediator ---
pub use webx_core::mediator::Mediator;

// --- Transactional outbox (framework contract; durable stores stay opt-in) ---
pub use webx_outbox::{
    IOutbox, InMemoryOutbox, KeyedRelay, OutboxDispatcher, OutboxEntry, OutboxHostBuilderExt,
    OutboxOptions, OutboxRecord, OutboxRelay, OutboxRelayOptions, OutboxServiceCollectionExt,
    PartitionedOutboxEntry,
};

// --- Web (SPA) ---
pub use webx_spa::SpaMiddleware;

/// Static file hosting, including files compiled into the executable.
///
/// ```ignore
/// // build.rs: webx::builder().web_root("wwwroot").build()
/// #[webx::main(embed)]
/// async fn main() {
///     Host::builder().use_spa("wwwroot").build()
/// }
/// ```
pub mod spa {
    pub use webx_spa::{
        embed_assets, inventory, ContentEncoding, EmbeddedAsset, EmbeddedAssets, SpaMiddleware,
        SpaSource, EMBED_ENV,
    };
}

/// Files compiled into the executable by `#[webx::main(embed)]`, read by path.
///
/// ```ignore
/// let config = webx::assets::read_str("config/default.json");
/// ```
pub mod assets {
    pub use webx_spa::assets::{read, read_str};
}

// --- OpenAPI ---
pub use webx_openapi::{generate_openapi_spec, APIUI_HTML};

// --- Macros ---
pub use webx_macros::__webx_max_body_size;
#[doc(hidden)]
pub use webx_macros::{__webx_authorize, __webx_category, __webx_description, __webx_display};
pub use webx_macros::{
    authorize, category, delete, description, display, embed_assets, endpoint, get, handler, main,
    max_body_size, post, put, WebxRequestMeta, WebxSchema,
};

// --- Re-export rust_dix (for manual registration, #[inject] auto-registration, and module blocks) ---
pub use rust_dix;
pub use rust_dix::inject;
pub use rust_dix::ScopeFactory;
pub use rust_dix_macros;
pub use rust_dix_macros::{module, Inject};

// --- Re-export common dependencies ---
pub use async_trait::async_trait;
pub use bytes;
pub use hyper;
/// Compile-time registration used by the derive macros.
pub use inventory;
pub use serde;
pub use serde_json;
pub use tokio;
