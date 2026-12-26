# Changelog

All notable changes to **rust-webx** are documented in this file.

## [2.16.0] — 2026-12-26

Four milestones shipped as one additive minor release: M1 contract layer, M2 configuration and
composition points, M3 adapters and persistence productization, M4 capability ports and toolchain.
All changes are additive; existing applications need no migration.

### M1 — contract layer

- `webx-pay`: `PaymentEvent` gains `provider_refund_id` / `merchant_refund_id` / `provider_dispute_id` (+ builders); Stripe / WeChat Pay / PayPal / Adyen / Square webhook normalization fills them (Alipay has no async refund notification; documented); Stripe `charge.refund.updated` is detected by payload object shape first.
- `webx-ai`: `OpenAiError::custom`, `OpenAiErrorBody { kind, code }` (`param` omitted when `None`), `IOpenAiErrorMapper` (requires `UnwindSafe + RefUnwindSafe`, so `OpenAiErrorWriter` stays unwind-safe), `OpenAiErrorWriter::{with_path_prefixes, with_mapper}`; `UsageEvent` gains `capability` / `reservation_id` / `charge_id` / `meters` + `AiCapability` / `MeterUnit` / `MeterQuantity`; `ModelPrice::{from_per_thousand, cost_micros_with}`, `Rounding { Ceil, HalfUp, Floor }`, `StaticCostTable::with_rounding` (legacy per-bucket ceil stays byte-identical by default).
- `webx-core` / `webx-host`: `ISecretWriter`, `FileSecretStore::read_only`, `SecretMaterial`, `SecretFile::{load_or_create, load_existing, MIN_LEN}`, `AesGcmSecretProtector::from_key_dir`.
- Design authority: [`docs/design/ai-contracts.md`](docs/design/ai-contracts.md) (new), `payments.md` §6.3.1, `secrets-rotation.md` §2.4.

### M2 — configuration and composition points

- Payment config schema: `ConfigSchema` / `ConfigFieldSchema` / `ConfigFieldKind` / `ConfigSecretClass`; `IPaymentProviderBuilder::{config_schema, validate_settings, assemble_settings, validate_constraints}`; `PaymentProviderBuilders::{schema, validate_settings, assemble_settings}`; the six provider adapters declare their schema and enum constraints (no label/help text; secrets classified; errors carry field paths only).
- AI gateway composition: `GatewayPrincipal` / `IGatewayPrincipalResolver` / `IdentityPrincipalResolver`; `IApiKeyClaimsPolicy` / `DefaultApiKeyClaimsPolicy` / `StoreApiKeyValidator::with_claims_policy`; `OpenAiWireOptions` / `AiGatewayOptions`; `AiGatewayOptionsHostBuilderExt::add_ai_gateway_with` (separate additive trait; `AiGatewayHostBuilderExt` keeps its 2.15 surface); `OpenAiSseEncoder::with_options`. Principal scope/projection failures use the framework error model (`webx::Error`; `GatewayPrincipal::require_tenant` returns 403), not a new `GatewayError` variant. The default path is frame-identical to 2.15 and no route is added.
- Payment health probe: `IPaymentProviderHealthProbe` / `ProviderHealth` / `Payments::provider_health`; `IPaymentProvider::health_probe()` defaults to `None`; Stripe (`GET /v1/balance`) and PayPal (`POST /v1/oauth2/token`) implemented; alipay / wechatpay / adyen / square explicitly unsupported.
- Payment cache invalidation: `PaymentConfigChange` / `IPaymentInvalidationObserver` / `InvalidationReport` / `Payments::apply_config_change` / `with_invalidation_observer`; `invalidate` / `invalidate_provider` / `clear` delegate to the single entry; `invalidate_provider` now notifies the factory for every evicted scope (fix).

### M3 — adapters and persistence

- New crate `rust-webx-ef-migrations`: `SqlDialect` / `SqlScript` (`shared` / `per_dialect` / `for_dialect`) / `SqlMigration { id, description, up, down }` / `MigrationError` / `MigrationSet` (`write_to(root, dialect)` materializes the selected dialect variant into the rust-ef `{id}/up.sql` + `down.sql` layout; duplicate id and conflicting content fail closed).
- New crate `rust-webx-ef-migrate` (lib `rust_webx_ef_migrate`, bin `webx-ef-migrate`): `--check` first, `--apply` gated by the check, `--format json`; exit codes 0 / 1 / 2; drift = history id missing from the dir + script hash mismatch against the sidecar manifest. PostgreSQL connections honour libpq-style `sslmode` / `sslrootcert` (`verify-ca` / `verify-full` via `native-tls`), and MySQL connections accept sqlx-style `ssl-mode` / `ssl-ca`.
- New crate `rust-webx-ai-quota-ef`: `EfQuotaStore` / `EfQuotaOptions` / `MIGRATIONS` (`ai_quota_counters`, `ai_quota_leases`); cross-process atomic reserve, `idempotency_key` replay, `expire_stale`, settle + `ai.quota.settled` outbox event in one transaction. `webx-ai`: `IQuotaStore::reserve_idempotent(request, idempotency_key)` (defaulted method that fails closed with 503; `MemoryQuotaStore` / `EfQuotaStore` override it; empty key = 400), `IAsyncQuotaPolicy`, `CachedQuotaPolicy`; `ReserveRequest` keeps its 2.15 shape (literal construction unchanged).
- New crate `rust-webx-storage-s3`: `S3ObjectStore` (`S3Options` / `S3Transport` / `S3Clock` / `SystemClock`) implementing `IObjectStore` incl. multipart, `presign_put` / `presign_get` and `list_prefix` (ListObjectsV2); SigV4 via `aws-sigv4`. `webx-core`: `ListPage`, `IObjectStore::{presign_get (default None), list_prefix (default 501)}`, `UploadId::{new, as_str}`.
- EF adapters on the release line: `rust-webx-idempotency-ef`, `rust-webx-auth-ef`, `rust-webx-pay-ef`, `rust-webx-outbox-ef`, `rust-webx-readiness-ef` moved to `crates/ef/*` and published; each exposes `MIGRATIONS` with per-dialect SQLite / PostgreSQL / MySQL scripts and migration-path contract tests (`write_to(dir, dialect)` → `DbContext::migrate` → column-set guard → port round-trip), plus opt-in real-database suites that run the migration path and port contracts against PostgreSQL and MySQL over TLS (MySQL uses `verify_ca` with its CA certificate; PostgreSQL pins its root CA and uses `verify-full`).
- Design authority: [`docs/design/ef-adapters.md`](docs/design/ef-adapters.md), [`ef-migrate.md`](docs/design/ef-migrate.md), [`storage-s3.md`](docs/design/storage-s3.md) (new), `ai-contracts.md` §6.

### M4 — capability ports and toolchain

- `webx-ai`: non-chat capability ports `IEmbeddingService`, `IFimService`, `IMediaService`, `IBalanceProbe` with request/response types; `CapabilitySet`, `ICapabilityProfile`, `CAPABILITY_PORTS`, `AiServiceRegistry`; `AiCapability::{ALL, bit, from_bit}`. No new `GatewayError` variant (unregistered = `None`, error envelopes reuse `NoProvider` / `Provider(InvalidRequest | Unsupported)`).
- `webx-pay`: reconciliation port and three-state settlement model — `SettlementKind`, `SettlementStatus { Pending, Settled, Failed }`, `SettlementRecord` (+ builder), `SettlementQuery`, `SettlementBatch`, `ISettlementSource`, `ReconcileOptions`, `MatchVerdict`, `SettlementDiffField`, `SettlementDiff`, `ReconciliationItem`, `ReconciliationReport`, `reconcile`.
- `webx-build`: `Builder::exclude(pattern)` (`*` does not cross `/`, `**` any depth, `?` one character; backslash and leading `/` normalized); default output is byte-identical.
- Design authority: `ai-contracts.md` §7, `payments.md` §6.9.

### 简体中文

四个里程碑合并为一个加性 minor 发布：M1 契约层、M2 配置与组合点、M3 适配器与持久化产品化、M4 能力端口与工具链。全部为加性变更，既有应用无需迁移。

**M1 契约层**

- `webx-pay`：`PaymentEvent` 新增 `provider_refund_id` / `merchant_refund_id` / `provider_dispute_id`（+ builder）；Stripe / 微信支付 / PayPal / Adyen / Square 回调归一填充（alipay 无异步退款通知，已文档化）；Stripe `charge.refund.updated` 先按载荷 object 结构判定。
- `webx-ai`：`OpenAiError::custom`、`OpenAiErrorBody { kind, code }`（`param` 为 `None` 时省略）、`IOpenAiErrorMapper`（以 `UnwindSafe + RefUnwindSafe` 为 supertrait，`OpenAiErrorWriter` 保持 unwind-safe）、`OpenAiErrorWriter::{with_path_prefixes, with_mapper}`；`UsageEvent` 新增 `capability` / `reservation_id` / `charge_id` / `meters` + `AiCapability` / `MeterUnit` / `MeterQuantity`；`ModelPrice::{from_per_thousand, cost_micros_with}`、`Rounding { Ceil, HalfUp, Floor }`、`StaticCostTable::with_rounding`（默认仍为历史逐桶 ceil，字节级一致）。
- `webx-core` / `webx-host`：`ISecretWriter`、`FileSecretStore::read_only`、`SecretMaterial`、`SecretFile::{load_or_create, load_existing, MIN_LEN}`、`AesGcmSecretProtector::from_key_dir`。
- 设计权威：[`docs/design/ai-contracts.md`](docs/design/ai-contracts.md)（新建）、`payments.md` §6.3.1、`secrets-rotation.md` §2.4。

**M2 配置与组合点**

- 支付配置 schema：`ConfigSchema` / `ConfigFieldSchema` / `ConfigFieldKind` / `ConfigSecretClass`；`IPaymentProviderBuilder::{config_schema, validate_settings, assemble_settings, validate_constraints}`；`PaymentProviderBuilders::{schema, validate_settings, assemble_settings}`；六家适配器声明 schema 与枚举约束（不含 label/help 文案；密钥分类；错误只含字段路径）。
- AI 网关组合点：`GatewayPrincipal` / `IGatewayPrincipalResolver` / `IdentityPrincipalResolver`；`IApiKeyClaimsPolicy` / `DefaultApiKeyClaimsPolicy` / `StoreApiKeyValidator::with_claims_policy`；`OpenAiWireOptions` / `AiGatewayOptions`；`AiGatewayOptionsHostBuilderExt::add_ai_gateway_with`（独立加性 trait；`AiGatewayHostBuilderExt` 保持 2.15 表面）；`OpenAiSseEncoder::with_options`。主体作用域/投影失败用框架错误模型表达（`webx::Error`；`GatewayPrincipal::require_tenant` 返回 403），不新增 `GatewayError` 变体。默认路径与 2.15 逐帧等价，不新增路由。
- 支付健康探测：`IPaymentProviderHealthProbe` / `ProviderHealth` / `Payments::provider_health`；`IPaymentProvider::health_probe()` 默认 `None`；Stripe（`GET /v1/balance`）与 PayPal（`POST /v1/oauth2/token`）真实实现；alipay / wechatpay / adyen / square 显式不支持。
- 支付缓存失效：`PaymentConfigChange` / `IPaymentInvalidationObserver` / `InvalidationReport` / `Payments::apply_config_change` / `with_invalidation_observer`；`invalidate` / `invalidate_provider` / `clear` 委托单一入口；`invalidate_provider` 现在对每个被驱逐 scope 通知工厂（修正）。

**M3 适配器与持久化**

- 新 crate `rust-webx-ef-migrations`：`SqlDialect` / `SqlScript`（`shared` / `per_dialect` / `for_dialect`）/ `SqlMigration { id, description, up, down }` / `MigrationError` / `MigrationSet`（`write_to(root, dialect)` 按指定方言落盘为 rust-ef 的 `{id}/up.sql` + `down.sql` 布局；重复 id 与内容冲突 fail closed）。
- 新 crate `rust-webx-ef-migrate`（lib `rust_webx_ef_migrate`，bin `webx-ef-migrate`）：`--check` 优先、`--apply` 受 check 门控、`--format json`；退出码 0 / 1 / 2；漂移 = 历史 id 在目录缺失 + 脚本哈希与侧车清单不符。PostgreSQL 连接支持 libpq 风格 `sslmode` / `sslrootcert`（经 `native-tls` 做 `verify-ca` / `verify-full`），MySQL 连接接受 sqlx 风格 `ssl-mode` / `ssl-ca`。
- 新 crate `rust-webx-ai-quota-ef`：`EfQuotaStore` / `EfQuotaOptions` / `MIGRATIONS`（`ai_quota_counters`、`ai_quota_leases`）；跨进程原子 reserve、`idempotency_key` 重放、`expire_stale`、settle 同事务写 `ai.quota.settled` outbox 事件。`webx-ai`：`IQuotaStore::reserve_idempotent(request, idempotency_key)`（带默认实现的加性方法，未覆写时 fail-closed 503；`MemoryQuotaStore` / `EfQuotaStore` 覆写；空 key = 400）、`IAsyncQuotaPolicy`、`CachedQuotaPolicy`；`ReserveRequest` 保持 2.15 形态（字面量构造不变）。
- 新 crate `rust-webx-storage-s3`：`S3ObjectStore`（`S3Options` / `S3Transport` / `S3Clock` / `SystemClock`）实现 `IObjectStore`，含 multipart、`presign_put` / `presign_get`、`list_prefix`（ListObjectsV2）；SigV4 由 `aws-sigv4` 完成。`webx-core`：`ListPage`、`IObjectStore::{presign_get（默认 None）, list_prefix（默认 501）}`、`UploadId::{new, as_str}`。
- EF 适配器进入发布线：`rust-webx-idempotency-ef`、`rust-webx-auth-ef`、`rust-webx-pay-ef`、`rust-webx-outbox-ef`、`rust-webx-readiness-ef` 迁入 `crates/ef/*` 并发布；各自暴露 `MIGRATIONS`（按方言给出 SQLite / PostgreSQL / MySQL 脚本）与迁移路径契约测试（`write_to(dir, dialect)` → `DbContext::migrate` → 列集守卫 → 端口往返），并提供可选真实库套件：在 PostgreSQL / MySQL 上经 TLS 实跑迁移路径与端口契约（MySQL 用其 CA 证书做 `verify_ca`；PostgreSQL 固定根 CA 做 `verify-full`）。
- 设计权威：[`docs/design/ef-adapters.md`](docs/design/ef-adapters.md)、[`ef-migrate.md`](docs/design/ef-migrate.md)、[`storage-s3.md`](docs/design/storage-s3.md)（新建）、`ai-contracts.md` §6。

**M4 能力端口与工具链**

- `webx-ai`：非 chat 能力端口 `IEmbeddingService`、`IFimService`、`IMediaService`、`IBalanceProbe` 及请求/响应类型；`CapabilitySet`、`ICapabilityProfile`、`CAPABILITY_PORTS`、`AiServiceRegistry`；`AiCapability::{ALL, bit, from_bit}`。不新增 `GatewayError` 变体（未注册 = `None`，错误信封复用 `NoProvider` / `Provider(InvalidRequest | Unsupported)`）。
- `webx-pay`：对账端口与三态结算模型——`SettlementKind`、`SettlementStatus { Pending, Settled, Failed }`、`SettlementRecord`（+ builder）、`SettlementQuery`、`SettlementBatch`、`ISettlementSource`、`ReconcileOptions`、`MatchVerdict`、`SettlementDiffField`、`SettlementDiff`、`ReconciliationItem`、`ReconciliationReport`、`reconcile`。
- `webx-build`：`Builder::exclude(pattern)`（`*` 不跨 `/`、`**` 任意深度、`?` 单字符；反斜杠与前导 `/` 归一）；默认输出字节级不变。
- 设计权威：`ai-contracts.md` §7、`payments.md` §6.9。

## [2.15.0] — 2026-12-24

### English

**Request-level typed context and read-only authorization context (additive).**

- `webx-core`: `RequestContext` gains a request-scoped typed extension container —
  `insert<T: Send + Sync + 'static>(Arc<T>) -> Option<Arc<T>>` (overwrites and returns the
  previous value), `get<T>() -> Option<Arc<T>>`, `remove<T>() -> Option<Arc<T>>`. Keys are
  `TypeId`s (no string keys, no `Clone` bound). The container is bound to the outermost
  request entry and inherited unchanged by nested `run` / `run_with_trace*` bridges
  (endpoint → dispatch macro → handler macro), isolated between concurrent requests,
  dropped when the outermost entry exits, not inherited by `tokio::spawn`, and started
  fresh for every real-time message in `run_in_connection`. Allocation is lazy: requests
  that never use the extension API pay no heap allocation (enforced by
  `testing/alloc-probe/src/bin/r1_alloc_gate.rs`: 0 allocations over 1000 nested scope
  entries with `get()`).
- `webx-host`: `ControllerEndpoint::handle` now establishes the same `RequestContext`
  scope as `RequestEndpoint` / `StubEndpoint` (identity, trace id, baggage, extension
  container), so every HTTP endpoint path has one consistent request-context semantics.
- `webx-core`: new read-only `AuthorizeContext<'a>` (`claims`, `route_pattern`, `method`,
  `declared`, `path_params`) and default-forwarding `IDynamicAuthorizer::authorize_ctx`,
  re-exported by the umbrella crate `webx`. `path_params` borrows
  `IHttpRequest::route_params()` directly — same map the handler binds from, no URL
  decoding, normalization, or copy. The existing `authorize` and
  `authorize_with_declared_rules` remain source-compatible.
- `webx-host`: `AuthorizerSet::authorize_ctx` is the unified entry and `StubEndpoint` /
  `DirectRouteTarget` pass the borrowed route parameters; the public direct fast path
  (`direct_safe` / `direct`) is unchanged with zero added overhead. Scope boundary:
  `path_params` is for route-scope assertions (e.g. path tenant == token tenant) and does
  not replace the handler's resource existence/ownership checks; an application
  authorizer must reject missing parameters (fail-closed).
- Design authority: [`docs/design/request-context.md`](docs/design/request-context.md).
  Additive; no migration required.

### 简体中文

**请求级类型化上下文与只读授权上下文（加性）。**

- `webx-core`：`RequestContext` 新增请求级类型化扩展容器——`insert<T: Send + Sync + 'static>(Arc<T>) -> Option<Arc<T>>`（覆盖并返回旧值）、`get<T>() -> Option<Arc<T>>`、`remove<T>() -> Option<Arc<T>>`。键为 `TypeId`（无字符串键、无 `Clone` 约束）。容器绑定到最外层请求入口，嵌套 `run` / `run_with_trace*` 桥（端点 → dispatch 宏 → handler 宏）继承同一容器；并发请求隔离，最外层退出即清理，`tokio::spawn` 不继承，`run_in_connection` 按每条实时消息新建容器。惰性分配：未使用扩展 API 的请求零堆分配（由 `testing/alloc-probe/src/bin/r1_alloc_gate.rs` 强制门禁：1000 次嵌套 scope + `get()` 分配增量为 0）。
- `webx-host`：`ControllerEndpoint::handle` 与 `RequestEndpoint` / `StubEndpoint` 对齐，建立同一 `RequestContext` scope（identity、trace、baggage、扩展容器），全部 HTTP 端点路径语义一致。
- `webx-core`：新增只读 `AuthorizeContext<'a>`（`claims`、`route_pattern`、`method`、`declared`、`path_params`）与默认转发的 `IDynamicAuthorizer::authorize_ctx`，并由伞 crate `webx` 重导出。`path_params` 直接借用 `IHttpRequest::route_params()`——与 handler 绑定看到的是同一份 map，不做 URL 解码、归一化或复制。既有 `authorize` / `authorize_with_declared_rules` 保持源码兼容。
- `webx-host`：`AuthorizerSet::authorize_ctx` 作为统一入口，`StubEndpoint` / `DirectRouteTarget` 传入借用的路由参数；无规则公开路由直达快路径（`direct_safe` / `direct`）不变、零新增开销。边界：`path_params` 仅用于路由作用域断言（如路径租户 == 令牌租户），不替代 handler 的资源存在性/归属校验；缺失参数由应用授权器 fail-closed 拒绝。
- 设计权威：[`docs/design/request-context.md`](docs/design/request-context.md)。加性变更，无需迁移。

## [2.14.0] — 2026-12-20

### English

**OpenAPI field-level DTO schemas (UF-03).**

- `webx-core`: new `schema` module with `WebxSchema`, `SchemaNode`, `SchemaEntry`,
  `ResponseSchemaEntry` and `schema_node_of!`. Every Rust-to-schema mapping lives in
  trait impls (scalars, collections, `Option`, `Box`/`Arc`, maps and the rust-core
  envelopes `OperationResult<T>`, `PagedResult<T>`, `CursorPage<T>`); container impls
  require `T: WebxSchema`, mirroring serde's bound propagation.
- `webx-macros`: new `#[derive(WebxSchema)]` for named-field structs, unit structs,
  single-field tuple / `#[serde(transparent)]` newtypes and unit enums. It mirrors serde's
  serialize-side `rename`, `rename_all`, `skip`, `skip_serializing`,
  `skip_serializing_if`, `flatten` and doc comments, and supports
  `#[webx_schema(name = "...")]` plus generic DTOs (inlined at use sites). Endpoint macros
  now submit a `ResponseSchemaEntry` per route carrying the resolved response node.
- `webx-openapi`: response schemas resolve through the registry into real
  `components.schemas` entries (`properties`, `required`, enums, descriptions) with
  nested `$ref`s, `nullable`/`allOf` handling for `Option<T>` and flattened objects.
  DTOs without `WebxSchema` keep the 2.13 placeholder shape and are marked
  `"x-webx-placeholder": true`.
- Umbrella `webx` re-exports the schema module and `WebxSchema` derive. Additive; no
  migration required.

### 简体中文

**OpenAPI 字段级 DTO schema（UF-03）。**

- `webx-core`：新增 `schema` 模块（`WebxSchema`、`SchemaNode`、`SchemaEntry`、
  `ResponseSchemaEntry`、`schema_node_of!`）。Rust 类型到 schema 的映射全部由 trait impl
  表达（标量、集合、`Option`、`Box`/`Arc`、Map 以及 rust-core 信封
  `OperationResult<T>`、`PagedResult<T>`、`CursorPage<T>`）；容器 impl 要求
  `T: WebxSchema`，与 serde 的 bound 传播一致。
- `webx-macros`：新增 `#[derive(WebxSchema)]`，支持命名字段结构体、单元结构体、单字段
  tuple / `#[serde(transparent)]` newtype 与单元枚举；与 serde 序列化侧一致的 `rename`、
  `rename_all`、`skip`、`skip_serializing`、`skip_serializing_if`、`flatten` 和文档注释，
  并支持 `#[webx_schema(name = "...")]` 与泛型 DTO（使用点内联）。端点的路由宏为每个具名
  响应类型提交 `ResponseSchemaEntry`。
- `webx-openapi`：响应 schema 通过注册表解析为真实 `components.schemas`
  （`properties`、`required`、枚举、描述，嵌套 `$ref`），并处理 `Option<T>` 的
  `nullable`/`allOf` 与 `flatten` 对象合并。未派生 `WebxSchema` 的 DTO 保留 2.13 占位
  形状并标记 `"x-webx-placeholder": true`。
- 伞 crate `webx` 重导出 schema 模块与 `WebxSchema` 派生。加性变更，无需迁移。

## [2.13.0] ? 2026-12-19

### English

**OpenAPI contract and exposure (2.13.0).**

- `webx-openapi`: non-public operations (`#[authorize]`, static or dynamic) now emit
  `x-webx-authorize` (`requiresAuth`, `dynamic`, `tenant`, `rules`) derived from
  `RouteEntry.authorization` / `authorization_dynamic`; public operations are unchanged.
- `webx-host`: new `OpenApiExposure` (`Development` default, `Internal`, `Off`) and
  `HostBuilder::openapi_exposure(..)`. `Internal` mounts `/api/openapi.json` and
  `/api/openapi.html` in every mode and requires an authenticated principal
  (`401 invalid_token` + `Bearer` challenge otherwise); startup fails when no
  authentication scheme is configured.
- Umbrella `webx` re-exports `OpenApiExposure`.

### 简体中文

**OpenAPI 契约与暴露档位（2.13.0）。**

- `webx-openapi`：非公开操作（声明了 `#[authorize]`，静态或 dynamic）输出
  `x-webx-authorize`（`requiresAuth`、`dynamic`、`tenant`、`rules`），与
  `RouteEntry.authorization` / `authorization_dynamic` 及端点目录同源；公开端点不变。
- `webx-host`：新增 `OpenApiExposure`（默认 `Development`、`Internal`、`Off`）与
  `HostBuilder::openapi_exposure(..)`。`Internal` 在任何模式挂载 `/api/openapi.json`
  与 `/api/openapi.html`，要求已认证主体（匿名返回 `401 invalid_token` + `Bearer`
  挑战）；宿主未配置认证方案时启动失败。
- 伞 crate `webx` 重导出 `OpenApiExposure`。

## [2.12.0] — 2026-12-18 — 生产化基线：安全、协调平面、实时集群、可观测审计与密钥轮换

### English

**Observability and audit: metric contracts, `webx.outbound` span, closed-default baggage
whitelist, bounded audit queue and the structured startup report (additive, default-off).**

- **Metric contract.** Every framework-owned series is registered in a static `CONTRACTS`
  table (`crates/core/src/metrics/contract.rs`): name, kind, producer side, labels, bounded
  outcome values and cardinality. Contract tests lock unique snake_case names, the `_total`
  counter suffix (legacy PDP cache counters excepted), allowed/blocked label keys, and bounded
  outcome enums. No second metrics system is introduced; existing `IMeter` behaviour and the
  `/metrics` output are unchanged.
- **Outbound span.** Each outbound HTTP call is wrapped in a DEBUG `webx.outbound` span
  (`target = webx.outbound`) with fields `client`, `attempt`, `outcome`, `retry_reason`.
  `CallError::reason()` returns a stable failure class (`status`, `connect`, `timeout`,
  `reset`, `tls`, `protocol`, `overloaded`, `budget`, `cancelled`, `decode`).
- **Baggage propagation.** A closed-default `BaggageWhitelist` filters the inbound `baggage`
  header; only explicitly allowed keys survive, bounded to 16 pairs, 64-byte keys, 128-byte
  values, with `;properties` stripped and separators escaped. The filtered pairs ride the
  existing request-context/traceparent machinery and are injected outbound after `traceparent`.
- **Audit port.** New `IAuditSink` port with the disabled `NoopAuditSink` default. Records are
  redacted before enqueue: sensitive keys are replaced wholesale; other values and `detail`
  scrub Bearer tokens, JWT-shaped strings and cookie assignments. `BoundedAuditSink` queues
  records behind a configurable capacity (default 1024) with `DropNewest`/`DropOldest` policy;
  `spawn()` starts the drain worker, `new()` keeps one worker-free for deterministic tests,
  `shutdown()` stops and flushes. Metrics: `webx_audit_events_total{outcome}` and
  `webx_audit_queue_depth`. Audit failures never turn a successful business operation into a
  failure.
- **Startup report (D-04).** dix owns the `StartupReport` data shape, snapshot, JSON and log
  summary; the host enriches it with listeners (`App.Urls`), probes (health registry snapshot),
  secret-source fingerprints and warnings. Secret sources carry a source label and an opaque
  truncated SHA-256 fingerprint only — no plaintext secret. After warmup the one-line summary
  logs at INFO and the full JSON at DEBUG.
- **Compatibility.** No new third-party transport or dependency. Existing public structs gained
  no public fields, existing public enums no variants, and the default runtime path keeps its
  previous behaviour. Cross-broker `traceparent` transport and the in-process OTel exporter remain
  P2. See `docs/design/observability-contract.md` and `docs/design/red-team-w14-observability-audit.md`.

### 简体中文

**可观测与审计：指标契约、`webx.outbound` span、闭默认 baggage 白名单、有界审计队列与
结构化启动报告（加性、默认关闭）。**

- **指标契约。** 框架自有系列集中登记在静态 `CONTRACTS` 表（`crates/core/src/metrics/
  contract.rs`）：名称、类型、来源侧、标签、有界 outcome 值域与基数纪律。契约测试锁定
  名称唯一且 snake_case、counter 以 `_total` 结尾（三个历史 PDP 缓存计数器例外）、标签键
  在白名单内且不在敏感黑名单、outcome/status 标签必须有有界取值。未引入第二套指标系统；
  既有 `IMeter` 行为与 `/metrics` 输出不变。
- **出站 span。** 每次出站 HTTP 调用由 DEBUG 级 `webx.outbound` span（`target =
  webx.outbound`）包裹，字段 `client`、`attempt`、`outcome`、`retry_reason`。
  `CallError::reason()` 给出稳定失败归类（`status` / `connect` / `timeout` / `reset` /
  `tls` / `protocol` / `overloaded` / `budget` / `cancelled` / `decode`）。
- **Baggage 传播。** 闭默认 `BaggageWhitelist` 过滤入站 `baggage` 头；仅显式放行的键
  保留，对数 16、键长 64、值长 128 有界，剥离 `;properties`，分隔符转义。过滤后的对
  复用既有请求上下文 / traceparent 机制，出站在 `traceparent` 之后注入。
- **审计端口。** 新增 `IAuditSink` 端口，默认 `NoopAuditSink` 静默丢弃。记录入队前脱敏：
  敏感键整值替换；其余值与 `detail` 抹除 Bearer 令牌、JWT 形态串与 Cookie 赋值。
  `BoundedAuditSink` 队列容量可配（默认 1024），策略 `DropNewest` / `DropOldest`；
  `spawn()` 起 drain worker，`new()` 无 worker 供确定性测试，`shutdown()` 退出并排空。
  指标 `webx_audit_events_total{outcome}`、`webx_audit_queue_depth`。审计失败不影响业务
  成功路径。
- **启动报告（D-04）。** dix 拥有 `StartupReport` 结构、快照、JSON 与日志摘要；host 追加
  监听端点（`App.Urls`）、探针（健康注册表快照）、秘密来源指纹与告警。秘密来源只带来源
  标签与不透明截断 SHA-256 指纹，不含明文秘密。warmup 后一行摘要走 INFO，完整 JSON 走
  DEBUG。
- **兼容性。** 未新增第三方传输或依赖；既有公开 struct 未加公开字段、既有公开 enum 未加
  变体，默认运行路径行为与既往一致。跨 broker `traceparent` 传输与进程内 OTel exporter
  保持 P2。详见 `docs/design/observability-contract.md` 与
  `docs/design/red-team-w14-observability-audit.md`。


### 实时集群：帧信封 / 节点去重 / 续传裁剪 / 准入 / 降级（W-10）

### English

**Realtime cluster: live frame envelope, node-local LRU dedupe, byte-bounded resume log,
admission control and shared-backend degradation state (additive, default-off, no new
transport/SHM/RPC/dependency).**

- **Live frame envelope.** New `RealtimeFrame` carries `event_id` / `room` / `seq` / `kind` /
  `tenant` / `payload` / `schema_version`. Missing additive fields decode to defaults and unknown
  future fields are ignored. `RealtimeSeqTracker` allocates a strictly monotonic `(room, tenant)`
  sequence that saturates at `u64::MAX` instead of wrapping; `follows(last)` lets a client detect a
  gap and re-sync from state.
- **Node-local LRU dedupe.** `EventDeduplicator` keeps a bounded LRU of recently seen `event_id`s:
  capacity is clamped to at least one, oldest-first eviction runs under a short bookkeeping lock, and
  counters (`inserted` / `duplicates` / `evicted`) are low-cardinality — no per-room or per-tenant
  label. Cross-node duplicates remain the application's idempotence contract (at-least-once).
- **Resume log retention.** `RealtimeEventStoreByteLimits` bounds each subscription by event count,
  payload bytes and age; eviction accumulates `pruned_events` / `pruned_bytes` counters. Gap
  reporting reuses the existing `ResumeFrame::truncated`: an evicted prefix, a cursor ahead of the
  log, or an age-window drop all surface as a gap rather than a silent drop.
- **Admission control.** `RealtimeAdmissionLimits` + `RealtimeAdmissionController` enforce per-tenant
  and per-user connection quotas and a per-peer one-second handshake rate limit before the `101`
  upgrade. Quota exhaustion answers `403`; the handshake limit answers `429`. The slot is released
  when the session ends. Every dimension defaults to `0` (unlimited), so a host that does not call
  `use_realtime_admission` keeps its previous behavior exactly.
- **Slow consumers.** The existing bounded outbound queue and `BackpressurePolicy` (Drop / Disconnect)
  are unchanged; admission stops a flood from pinning writer tasks or queue memory before a session
  exists.
- **Close codes and drain.** Revocation keeps close `1008` (`SessionRevoked`); node drain keeps
  close `1001` (`ServerShutdown`) with the existing writer flush grace. No new `CloseReason` variant
  was added; reconnect hints travel on the existing reason / control frame.
- **Degradation state.** `RealtimeDegradationState` records online/offline, the first degradation
  timestamp and the last error. The new `DegradedRedisRealtimeEventStore` wraps the existing store
  with this state: a successful `append`/`resume` marks the backend online, a failure marks it offline
  and maps the error to `503`. The underlying store behaves exactly as before when unwrapped.
- **Compatibility.** No new third-party dependency and no new transport. Existing public structs
  gained no fields, existing public enums gained no variants, and the default runtime path keeps its
  exact previous behavior. Redis live integration tests are gated behind `WEBX_REDIS_URL` and were not
  run against a real Redis in this iteration; the offline degradation path is exercised with an
  unreachable-port fake connection. See `docs/design/realtime-cluster-w10.md`.

### 简体中文

**实时集群：live 帧信封、节点 LRU 去重、字节有界续传日志、准入控制与共享后端降级状态（全部加性、
默认关闭；不新增传输/SHM/RPC/依赖）。**

- **live 帧信封。** 新增 `RealtimeFrame`，携带 `event_id` / `room` / `seq` / `kind` / `tenant` /
  `payload` / `schema_version`；缺省加性字段按默认解码，未知未来字段被忽略。`RealtimeSeqTracker`
  按 `(room, tenant)` 分配严格单调序号，在 `u64::MAX` 饱和而非回绕；`follows(last)` 供客户端识别
  缺口并从状态重同步。
- **节点 LRU 去重。** `EventDeduplicator` 以有界 LRU 缓存近期 `event_id`：容量下限钳到 1，最久
  未用淘汰在短记账锁内完成；计数器（inserted/duplicates/evicted）低基数，不按房间或租户打标签。
  跨节点重复仍是应用幂等契约（至少一次投递）。
- **续传日志裁剪。** `RealtimeEventStoreByteLimits` 按事件数、字节数、年龄约束每订阅；淘汰累计
  `pruned_events / pruned_bytes` 计数。缺口判定复用既有 `ResumeFrame::truncated`：被淘汰前缀、
  领先日志的游标、年龄窗口丢弃都报告为缺口，而非静默丢帧。
- **准入控制。** `RealtimeAdmissionLimits` + `RealtimeAdmissionController` 在 `101` 升级前执行
  每租户 / 每用户连接配额与每对端 1 秒握手限速；配额耗尽回答 `403`，握手超限回答 `429`，会话结束
  释放槽位。三个维度默认全 `0`（不限），未调用 `use_realtime_admission` 的主机行为与此前完全一致。
- **慢消费者。** 既有界出站队列与 `BackpressurePolicy`（Drop / Disconnect）保持不变；准入在会话
  建立前拦截洪水，避免占住 writer 任务或队列内存。
- **关闭码与排空。** 撤销保持关闭 `1008`（`SessionRevoked`）；节点 drain 保持关闭 `1001`
  （`ServerShutdown`），带既有 writer 刷出宽限。未新增 `CloseReason` 变体；重连提示由既有 reason /
  控制帧承载。
- **降级状态。** `RealtimeDegradationState` 记录在线/离线、首个降级时间戳与末错误。新增
  `DegradedRedisRealtimeEventStore` 包装既有存储并挂载该状态：`append`/`resume` 成功置在线，
  失败置离线并把错误映射为 `503`；未包装降级状态的底层存储行为与此前一致。
- **兼容性。** 未新增第三方依赖、未引入新传输。既有公开 struct 未加字段、既有公开 enum 未加变体，
  默认运行路径行为完全不变。Redis 活集成测试由 `WEBX_REDIS_URL` 门控，本迭代未连真实 Redis 运行；
  离线降级路径用不可达端口的 fake 连接验证。详见 `docs/design/realtime-cluster-w10.md`。

### AI 聚合域 Redis 配额平面（W-11）

### English

**Distributed quota plane for the AI gateway: new opt-in `rust-webx-ai-redis` crate
(additive, default-off, no new transport/SHM/RPC/dependency).**

- **`RedisQuotaStore`** implements `webx_ai::IQuotaStore` over the shared
  `RedisConnection`: one Lua script owns reserve → settle / release atomically.
  Lease ids make settle/release idempotent; expired leases release concurrency slots
  lazily on the next operation for that key, or explicitly through the separate
  `IQuotaAdmin` control plane (`reclaim_expired` / `snapshot`). Keys carry the
  tenant / API key / model scope in the cluster hash tag. Failure mode is explicit:
  `FailClosed` (default, 503 on Redis error) or `FailOpen` (opt-in availability
  escape hatch that bypasses the distributed quota while the backend is down).
- **Policy cache.** `RedisQuotaPolicy` implements the new async `IAsyncQuotaPolicy`
  port: versioned, short-TTL cache in Redis with `invalidate` / `invalidate_all`
  version bumps; no event bus is added. `CachedQuotaPolicy` wraps the sync
  `IQuotaPolicy` port with a process-local TTL and explicit invalidation.
- **Provider feedback and backoff.** `ProviderBackoffRegistry` keeps a per
  `(provider, key, model)` cooldown from 429s, `Retry-After` and `x-ratelimit-*`
  headers; exponential growth capped to a limit, reset on success, so one throttled
  endpoint does not drain retries onto healthy ones.
- **Fairness and priority (additive).** `RequestPriority` (interactive vs. batch) and
  a pure `FairnessGate`; `DefaultPriorityPolicy` marks every request interactive, so
  the existing schedule is unchanged.
- **Streaming lifecycle.** `StreamLifecycleConfig` splits headers / idle / overall
  timeouts; `StreamHeartbeat` tracks activity; `UsageAccumulator` settles once with
  actual usage after a disconnect.
- **Tenant catalog scope.** `TenantCatalogPolicy` holds a per-tenant model allowlist;
  a tenant without an entry keeps the full catalog.
- **Compatibility.** No new third-party dependency and no new transport. Existing
  public structs gained no fields, existing public enums gained no variants, and the
  default runtime path keeps its previous behavior. Redis is not pulled into
  `ai-core`. Redis live integration tests are gated behind `WEBX_REDIS_URL` and were
  not run against a real Redis in this iteration. See `docs/design/ai-redis-quota.md`.

### 简体中文

**AI 网关分布式配额平面：新增可选 crate `rust-webx-ai-redis`（全部加性、默认关闭；
不新增传输/SHM/RPC/依赖）。**

- **`RedisQuotaStore`** 基于共享 `RedisConnection` 实现 `webx_ai::IQuotaStore`：一份
  Lua 脚本原子完成 reserve → settle / release。lease_id 使结算/释放幂等；过期租约
  在同 key 下次操作时惰性归还并发槽位，或经独立的 `IQuotaAdmin` 控制面
  （`reclaim_expired` / `snapshot`）主动回收。键的集群 hash tag 携带租户 / API key /
  模型作用域。失败语义显式：`FailClosed`（默认，Redis 故障返回 503）或 `FailOpen`
  （显式可选逃生门，后端故障期绕过分布式配额）。
- **策略缓存。** `RedisQuotaPolicy` 实现新的异步 `IAsyncQuotaPolicy` 端口：Redis 内
  版本化短 TTL 缓存，`invalidate` / `invalidate_all` 版本号失效；未新增事件总线。
  `CachedQuotaPolicy` 以进程内 TTL 包装同步 `IQuotaPolicy` 端口并支持显式失效。
- **供应商反馈退避。** `ProviderBackoffRegistry` 按 `(provider, key, model)` 维护
  冷却，依据 429、`Retry-After`、`x-ratelimit-*` 头；指数递增封顶、成功清零，避免
  被限流端点拖垮健康端点、防止重试风暴。
- **公平与优先级（加性）。** `RequestPriority`（交互 / 批量）与纯 `FairnessGate`；
  `DefaultPriorityPolicy` 默认全部交互型，既有调度行为不变。
- **流式生命周期。** `StreamLifecycleConfig` 拆分 headers / idle / overall 超时；
  `StreamHeartbeat` 跟踪活动；`UsageAccumulator` 断开后按实际用量一次性结算。
- **多租户目录作用域。** `TenantCatalogPolicy` 维护租户模型白名单；无条目的租户保留
  全量目录。
- **兼容性。** 未新增第三方依赖、未引入新传输。既有公开 struct 未加字段、既有公开
  enum 未加变体，默认运行路径行为不变；Redis 未被引入 `ai-core`。Redis 活集成测试由
  `WEBX_REDIS_URL` 门控，本迭代未连真实 Redis 运行。详见
  `docs/design/ai-redis-quota.md`。

### 集成收尾：限流响应头 / 预算 lease reaper / 真库验证 / 迁移闸门就绪适配（W-08 / W-07 / W-15 / E-04）

### English

**Follow-up integration: quota response headers, explicit Redis budget lease reaper, real MySQL/PostgreSQL outbox/inbox/DLQ verification, and a MigrationGate readiness adapter (additive; default behaviour unchanged).**

- **W-08 quota response headers.** The existing rate-limit middleware now writes
  `RateLimit-Limit` / `RateLimit-Remaining` / `RateLimit-Reset` on successful
  responses and `Retry-After` on `429`, but only when the limiter exposes a cost
  quota decision (`ICostRateLimiter` / `check_quota`). A plain `IRateLimiter` writes
  no `RateLimit-*` headers; the old `IRateLimiter` behaviour is unchanged. The
  limiter port gains an additive default `cost_limiter()` accessor returning
  `None`.
- **Redis budget lease reaper.** `RedisBudgetStore::reap_expired()` performs one
  explicit sweep of expired, unsettled leases; `RedisBudgetLeaseReaper` is a
  `PeriodicBackgroundService` that runs it on an interval. The sweep deletes only
  leases whose recorded expiry has passed and that have not been settled; active
  and settled leases are left untouched, the sweep is idempotent, a single bad
  key is skipped, and connection failure surfaces as `BudgetError::Unavailable`.
  Outcomes are counted on a low-cardinality `webx_budget_reaper_total` metric.
- **W-07 / W-15 real-database verification.** `crates/ef/outbox/tests/realdb_test.rs`
  adds env-gated `#[ignore]` MySQL and PostgreSQL integration tests that skip when
  the environment is absent. They cover outbox same-transaction enqueue, claim,
  delivery, retry, dead-letter and retention cleanup; inbox claim / commit /
  duplicate / release / expiry reclaim; and DLQ list order, deny (`403`) and
  replay reset. Tests use a fixed table prefix and clean only their own tables.
- **E-04 readiness adapter.** New reference crate `crates/ef/readiness`
  (`rust-webx-readiness-ef`, `publish = false`) maps the rust-ef `MigrationGate`
  to the host `IReadinessContributor`. The contributor is `Critical`: a missing
  minimum version, disallowed drift, or an evaluation failure makes
  `/health/ready` report `503`; liveness (`/health/live`) is unaffected. The
  gate stays read-only and the rust-ef dependency direction is unchanged.
- **Pairing / residual.** The `MigrationGate` API is released with rust-ef 2.13.
  Local builds pair against a sibling rust-ef checkout through a temporary
  `[patch.crates-io]` entry that is **not** committed; release builds depend on
  rust-ef 2.13. The PostgreSQL batch-update type inference fallback (per-row
  UPDATE) is carried in that rust-ef release; until then a local patched rust-ef
  checkout is required to run the PG real-database tests.

### 简体中文

**集成收尾：配额响应头、显式 Redis 预算 lease reaper、真实 MySQL/PostgreSQL outbox/inbox/DLQ 验证，以及迁移闸门就绪适配器（全部加性；默认行为不变）。**

- **W-08 配额响应头。** 既有限流中间件在成功响应上写 `RateLimit-Limit` /
  `RateLimit-Remaining` / `RateLimit-Reset`，429 另写 `Retry-After`；仅当限流器暴露
  成本配额决策（`ICostRateLimiter` / `check_quota`）时才写头。普通 `IRateLimiter`
  不挂任何 `RateLimit-*` 头，旧 `IRateLimiter` 行为不变。限流端口新增一个加性默认
  访问器 `cost_limiter()`，默认返回 `None`。
- **Redis 预算 lease reaper。** `RedisBudgetStore::reap_expired()` 做一轮显式扫描，
  回收已过期且未结算的 lease；`RedisBudgetLeaseReaper` 是一个 `PeriodicBackgroundService`，
  按间隔运行扫描。扫描只删除已过记录过期时间且未结算的 lease，活跃/已结算条目保持
  不动；扫描幂等、单项失败跳过，连接故障按 `BudgetError::Unavailable` 上报。结果记入
  低基数指标 `webx_budget_reaper_total`。
- **W-07 / W-15 真库验证。** `crates/ef/outbox/tests/realdb_test.rs` 新增 env-gated
  `#[ignore]` MySQL 与 PostgreSQL 集成测试，缺环境变量自动 skip。覆盖 outbox 同事务
  入队、claim、投递、重试、死信、保留期清理；inbox claim / commit / duplicate /
  release / 过期回收；DLQ 列表顺序、拒绝（`403`）与重放重置。测试使用固定表前缀，
  只清理自身表。
- **E-04 就绪适配。** 新参考 crate `crates/ef/readiness`（`rust-webx-readiness-ef`，
  `publish = false`）把 rust-ef `MigrationGate` 映射到宿主 `IReadinessContributor`。
  贡献者为 `Critical`：缺最小版本、未放行 drift 或评估失败时 `/health/ready` 返回
  `503`；liveness（`/health/live`）不受影响。闸门保持只读，rust-ef 依赖方向不变。
- **配对 / 残留。** `MigrationGate` API 随 rust-ef 2.13 发布。本地构建以临时
  `[patch.crates-io]` 指向兄弟检出 rust-ef，该 patch **不提交**；发布构建直接依赖
  rust-ef 2.13。PostgreSQL 批量更新类型推断的逐行回退随该 rust-ef 版本发布；在此之前，
  跑 PG 真库测试需要本地打过补丁的 rust-ef 检出。

### 密钥轮换与 mTLS 证书热加载（W-13 / W-03）

### English

**Secret rotation primitives and hot-reloadable mTLS client certificates (additive, default-off).**

- **Core rotation seam.** New `ISecretProvider` port unifies env/file/store resolution behind a
  trait; `StoreSecretProvider` adapts the existing `ISecretStore`, and `CommandSecretProvider` is a
  fail-closed external-command placeholder. `ISecretSnapshot<T>` / `SecretSnapshot<T>` provide a hot,
  immutable current/previous dual window with monotonic version, watch-based subscription and
  low-cardinality `rotated_total` / `retained_total` counters. A failed reload keeps the old credential
  and records a retention; a successful reload atomically promotes the old current to `previous`.
  `SecretSource` carries only the source label and a truncated fingerprint; the startup summary and
  `Debug` never print the material. `RotatingSecret` wraps a single-value rotating secret.
- **mTLS client certificate hot reload.** Additive `ClientIdentity` / `ClientIdentitySnapshot` /
  `HotReloadClientCertResolver` and `HttpClient::new_with_identity` read the latest certificate at
  handshake time. A rotated certificate applies to newly established connections; pooled and in-flight
  sessions keep their negotiated identity until drained. A failed parse retains the old certificate;
  chain/key matching is validated by rustls with no verification downgrade. No new third-party
  dependency.
- **PDP bearer dynamic resolution.** `RotatingBearerSource` reads a rotating secret snapshot per
  check through the additive `HttpAuthorizationClient::new_with_rotating_bearer` constructor; the
  static and store-backed bearer paths are unchanged.
- **JWT signing-key rotation.** Additive `JwtTokenIssuer::from_rotating_secret` /
  `from_rotating_key_set` and `JwtAuth::from_validation_with_rotating_secret` hold a hot snapshot
  with a current/previous dual window. The verifier tries the active secret then the previous
  generation; a failed reload keeps the old secret. `RotatingJwtKeySet` publishes the active and
  previous public keys plus static retired keys, and its verification resolver covers the same
  generations. Static `from_secret` / `from_key_set` and the existing validation constructors keep
  their exact previous behaviour.
- **oauth2 service credentials rotation.** `RotatingAssertionKey` parses an initial private key and
  rotates via `rotate_pem`, retaining the old key on a failed parse;
  `ClientCredentialsClient::new_with_rotating_secret` / `new_with_rotating_assertion` read the
  rotating secret or assertion per exchange. The existing `new` constructor is unchanged. A cached
  access token survives until its refresh point; call `invalidate()` to force the next exchange to
  use the new credential.
- **Compatibility.** No public fields were added to existing public structs, existing public enums
  gained no variants, and the static secret path keeps its exact previous behaviour. New rotation
  fields are private; the composition root does not auto-wire the new constructors. See
  `docs/design/secrets-rotation.md` §6.4 for the remaining real limits.

### 简体中文

**密钥轮换原语与 mTLS 客户端证书热加载（加性、默认关闭）。**

- **核心轮换接缝。** 新增 `ISecretProvider` 端口，把 env/file/store 解析统一到 trait 之后；
  `StoreSecretProvider` 适配既有 `ISecretStore`，`CommandSecretProvider` 是 fail-closed 的外部
  命令占位。`ISecretSnapshot<T>` / `SecretSnapshot<T>` 提供不可变的当前/上一代双窗口，带单调
  版本号、watch 订阅与低基数 `rotated_total` / `retained_total` 计数。失败轮换保留旧凭据并
  计数；成功轮换原子地把旧 current 晋升为 `previous`。`SecretSource` 只带来源标签与截断
  指纹，启动摘要与 `Debug` 不打印材料。`RotatingSecret` 包装单值轮换密钥。
- **mTLS 证书热加载。** 加性的 `ClientIdentity` / `ClientIdentitySnapshot` /
  `HotReloadClientCertResolver` 与 `HttpClient::new_with_identity` 在握手时读取最新证书。
  轮换对新建立的连接生效；池化与在途连接在排空前沿用协商身份。解析失败保留旧证书；链 /
  密钥匹配由 rustls 校验，不降级校验。无新增第三方依赖。
- **PDP bearer 动态解析。** `RotatingBearerSource` 经加性构造函数
  `HttpAuthorizationClient::new_with_rotating_bearer` 每检查读取轮换快照；静态与 store 来源
  路径不变。
- **JWT 签名密钥轮换。** 加性的 `JwtTokenIssuer::from_rotating_secret` /
  `from_rotating_key_set` 与 `JwtAuth::from_validation_with_rotating_secret` 持有热快照与
  当前/上一代双窗口；验签先试当前秘密、再试上一代，轮换失败保留旧秘密。`RotatingJwtKeySet`
  发布在役与上一代公钥及静态 retired 公钥，验签 resolver 覆盖同三代密钥。静态
  `from_secret` / `from_key_set` 与既有验签构造函数行为不变。
- **oauth2 服务凭据轮换。** `RotatingAssertionKey` 解析初始私钥并经 `rotate_pem` 轮换，解析
  失败保留旧钥；`ClientCredentialsClient::new_with_rotating_secret` /
  `new_with_rotating_assertion` 每次交换读取轮换 secret 或 assertion。既有 `new` 构造不变。
  已缓存的 access token 存活到刷新点；如需强制下次交换用新钥，调用 `invalidate()`。
- **兼容性。** 既有公开 struct 未加公开字段，既有公开 enum 未加变体，静态密钥路径行为与此前
  完全一致。新增轮换字段均为私有；组合根未自动接线新构造函数。剩余真实限制见
  `docs/design/secrets-rotation.md` §6.4。


### 协调平面：限流 / 原子预算 / fencing / 选主 / SingleFlight（W-08 / W-09）

### English

**Coordination plane: distributed rate limiting, atomic budget store, fenced leases,
leader-elected hosted service and singleflight (additive, default-off).**

- **W-08 Redis rate limiter.** `RedisRateLimiter` implements the core cost-aware ports over the
  shared `RedisConnection`: token bucket and sliding window, weighted `check_cost`, and a quota
  snapshot (`limit` / `remaining` / `retry-after` / `reset-after`) from `check_quota`. Scripts
  read time from Redis `TIME` (no caller-clock drift) and keys carry cluster hash tags
  (`{prefix:rl:<key>}`). Backend failures follow the configured `RateLimitFailureMode`:
  `FailClosed` (default, deny), `FailOpen` (allow), or `DegradeLocal` (optional process-local
  fallback; missing fallback fails closed). `IRateLimitRuleSource` + `RateLimitRuleRegistry`
  serve per-tenant limits with hot-reloadable overrides. Metrics use the fixed `outcome` label
  only. The existing `IRateLimiter` signature is unchanged; `ICostRateLimiter` default methods
  delegate to it.
- **W-08 atomic budget store.** `IAtomicBudgetStore` owns reserve → settle / release with an
  idempotency key (`lease_id`) and TTL reclaim. Repeated reserve/settle/release are idempotent and
  never double-charge; expired leases are reclaimed lazily (in-memory) or by key TTL (Redis).
  `BudgetError` classifies `Exceeded` (429) / `Unavailable` (503) / `Invalid` (400).
  `InMemoryBudgetStore` is process-local; `RedisBudgetStore` runs one shared Lua script for every
  operation, with per-subject hot-updatable limits. Conservative accounting: an expired lease's
  estimate stays charged until settle/release.
- **W-09 fenced lease.** New `IFencedLock` / `FencedLease` port (the existing `IAdvisoryLock` and
  `AdvisoryLease` stay untouched). The fencing token is strictly monotonic per key, even after an
  expired lease is taken over; renew/release compare the opaque token, so a stale holder cannot
  extend or free the new owner's lock. `InMemoryFencedLock` and `RedisFencedLock` implement the
  same port. Conditional writes compare the token (`WHERE fencing < :token`) to reject a stale
  holder.
- **W-09 leader-elected hosted service.** `HostBuilder::add_leader_elected_service(service, lock,
  key, owner, ttl)` wraps a regular `BackgroundService` so it runs only on the elected leader.
  The lease is renewed at `ttl / 3`; a renewal failure stops the inner service immediately.
  Followers stay idle and contribute no readiness contributor, keeping the `/health/ready`
  contract unchanged; failover converges within `2 × TTL`.
- **W-09 singleflight.** `ISingleFlight` coalesces concurrent identical work into one in-flight
  producer. Failures are not cached; completed flights are not memoized; cancellation does not
  poison the slot. `InMemorySingleFlight` coalesces in-process; `RedisSingleFlight` layers a
  shared advisory lock over the local singleflight for mutual-exclusion dedupe across instances.
  It does not replicate results cross-node; under a partition the degraded path may run the factory
  more than once, so factories must be idempotent (at-least-once contract).
- **Compatibility.** No new third-party dependency and no new transport. Existing public structs
  gained no fields, existing public enums gained no variants, and the default runtime path keeps
  its exact previous behaviour. Redis live integration tests are gated behind `WEBX_REDIS_URL` and
  were not run against a real Redis in this iteration. See `docs/design/coordination-plane.md`.

### 简体中文

**协调平面：分布式限流、原子预算存储、fencing 租约、选主托管服务与 SingleFlight（全部加性、默认关闭）。**

- **W-08 Redis 限流器。** `RedisRateLimiter` 基于共享 `RedisConnection` 实现核心加权端口：
  令牌桶与滑动窗口、`check_cost` 加权检查，以及 `check_quota` 返回的配额快照（limit /
  remaining / retry-after / reset-after）。脚本内用 Redis `TIME` 取服务端时间（避免调用方
  时钟漂移），键带集群 hash tag（`{prefix:rl:<key>}`）。后端故障按 `RateLimitFailureMode`
  处理：`FailClosed`（默认，拒绝）、`FailOpen`（放行）、`DegradeLocal`（可选进程内回退；
  未注入回退时 fail-closed）。`IRateLimitRuleSource` + `RateLimitRuleRegistry` 提供按租户
  限额与热更新覆盖。指标只挂固定 `outcome` 标签。既有 `IRateLimiter` 签名未改；
  `ICostRateLimiter` 默认方法委托旧 `check`。
- **W-08 原子预算存储。** `IAtomicBudgetStore` 覆盖 reserve → settle / release 生命周期，
  带幂等键（`lease_id`）与 TTL 回收。重复 reserve/settle/release 幂等且不重复扣费；过期
  lease 在进程内惰性回收、在 Redis 侧按键 TTL 回收。`BudgetError` 区分 `Exceeded`（429）/
  `Unavailable`（503）/ `Invalid`（400）。`InMemoryBudgetStore` 为进程内实现；
  `RedisBudgetStore` 一份 Lua 脚本处理全部操作，支持按 subject 热更新限额。保守会计口径：
  过期 lease 的估算额保留至 settle/release 对账。
- **W-09 fencing 租约。** 新增 `IFencedLock` / `FencedLease` 端口（既有 `IAdvisoryLock`
  与 `AdvisoryLease` 保持不动）。fencing token 按 key 严格单调递增，即使旧 lease 过期后
  被接管；renew/release 比对不透明 token，旧持有者不能延长或释放新持有者的锁。
  `InMemoryFencedLock` 与 `RedisFencedLock` 实现同一端口。条件写比较 token（
  `WHERE fencing < :token`）拒绝过期持有者。
- **W-09 选主托管服务。** `HostBuilder::add_leader_elected_service(service, lock, key, owner,
  ttl)` 包装普通 `BackgroundService`，仅在当选 leader 上运行。租约按 `ttl / 3` 续期；续约
  失败立即停止内层服务。follower 空闲且不注册 readiness contributor，`/health/ready`
  契约保持不变；主备切换在 `2 × TTL` 内收敛。
- **W-09 SingleFlight。** `ISingleFlight` 把并发的相同工作合并到一个在飞生产者。失败不
  缓存；完成后不做结果记忆化；取消不毒化槽位。`InMemorySingleFlight` 进程内合并；
  `RedisSingleFlight` 在本地 singleflight 之上叠加共享咨询锁，做跨实例互斥去重。它不跨
  节点复制结果；分区下降级路径可能重复执行 factory，因此 factory 必须幂等（at-least-once
  约定）。
- **兼容性。** 未新增第三方依赖、未引入新传输。既有公开 struct 未加字段、既有公开 enum
  未加变体，默认运行路径行为完全不变。Redis 活集成测试由 `WEBX_REDIS_URL` 门控，本迭代
  未连真实 Redis 运行。详见 `docs/design/coordination-plane.md`。

### 一致性与事件 + 发布型 outbox-ef 适配器（W-07 / W-15 / E-07）

### English

**Consistency primitives: broker relay, inbox port, partition ordering, protected DLQ replay; plus the published-reference `rust-webx-outbox-ef` adapter (additive, default-off, no new transport/SHM/RPC/dependency).**

- **Event envelope.** `EventEnvelope` (`#[non_exhaustive]`) carries `event_id` / `event_name` / `version` / `tenant_id` / `partition_key` / `trace_id` / `payload`, built through a constructor and converted to the existing `EventMessage`. It does not replace the existing `IEventRequest` / `IEventHandler` model.
- **Outbox broker relay mode.** `OutboxRelay::{Local, Broker}` (serde-bound) selects how the dispatcher delivers claimed rows. `Local` (framework default) dispatches to the process's registered handlers; `Broker` publishes to the registered `Arc<dyn IEventPublisher>`. Lease, exponential backoff and dead-letter semantics are preserved in both modes; broker mode leaves routing and consumer-side dead-letter policy to the broker consumer. A missing publisher fails with a readable internal error.
- **Inbox port.** `IInboxStore` (`claim` / `commit` / `release` / `purge`) turns at-least-once delivery into effect-once consumption: a committed message or a live in-flight lease resolves to `InboxClaim::Duplicate` and is skipped. `InMemoryInbox` is the development/test double; `InboxProcessor` wires claim → handler → commit/release. The reusable `run_inbox_contract` suite covers first claim, in-flight duplicate, post-commit duplicate, expired-lease reclaim, release-then-reclaim and purge-keeps-pending.
- **Partition-keyed ordering.** `KeyedRelay` groups claimed rows by the `PartitionedOutboxEntry.partition_key`: same-key rows stay sequential, different keys may run concurrently, and cross-key fan-out is bounded by `max_concurrent_partitions`; groups beyond the cap run after an in-flight group finishes. A partition task that panics leaves its rows leased for lease-expiry reclaim instead of silently completing.
- **DLQ port and protected replay.** `IDeadLetterStore` lists dead-lettered rows and replays one back to pending; `IReplayAuthorizer` gates every replay, with `DenyAllReplayAuthorizer` as the safe default. `DeadLetterReplayService` is the only path that moves a row back to pending: it resolves the authorizer before touching the store, and a denied replay leaves the row untouched (`403 forbidden`). The framework ships no default HTTP replay route; the host/CLI binds the authorizer to its authenticated admin surface.
- **Relay options (additive).** `OutboxOptions` keeps its baseline field set unchanged. Relay mode and the partition concurrency cap live on the new `OutboxRelayOptions` type (`relay: OutboxRelay` default `Local`, `max_concurrent_partitions: usize` default 32, with `with_relay(..)` / `with_max_concurrent_partitions(..)` builders), supplied through the new `add_outbox_with_relay(..)` / `OutboxDispatcher::new_with_relay(..)` entry points. The partition key travels on the new `PartitionedOutboxEntry` type via the new `IOutbox::claim_partitioned` default method; existing `claim` implementations keep compiling unchanged.
- **W-15 `rust-webx-outbox-ef` reference adapter.** Promoted from the old `examples/adapters/outbox/ef` to root workspace crate `crates/ef/outbox` (`publish = false`, adapter convention: copied into a downstream service, never resolved as an external crates.io dependency). It provides the `webx_outbox` / `webx_inbox` entities, `OutboxDbContextExt` (`enqueue_outbox` / `enqueue_outbox_with_id` / `enqueue_outbox_wire` / `enqueue_outbox_wire_partitioned`), `InboxDbContextExt` (`claim_inbox` / `commit_inbox` / `release_inbox`), `EfOutbox` / `EfInbox` / `EfDeadLetterStore`, and `add_outbox_ef` registering the outbox/inbox/DLQ ports plus the dispatcher. SQLite integration and contract tests cover same-transaction enqueue, lease claim, inbox de-duplication, dead-letter and retention purge.
- **Transaction UnitOfWork (E-07).** Producers enqueue on their own `DbContext`; the outbox row commits or rolls back with the business data. The worker resolves an owned context per storage operation and never crosses an await point on a context. One commit point per operation; no nested transactions (savepoints for FK flush); outbound calls stay after commit.
- **Red-team review.** The consistency package was reviewed against duplicate-consumption idempotency, crash windows, lease/claim expiry, restart, DLQ replay authorization, partition ordering and concurrency, and failure-injection paths; conclusions, mitigations and known gaps are recorded in `docs/design/consistency-outbox-inbox.md`.
- **Known gaps / residual risk.** Real MySQL/PostgreSQL inbox and outbox behaviour is covered by env-gated `#[ignore]` tests (see the follow-up integration section above); broker consumer-side DLQ is deferred to P2; lease expiry uses Unix seconds and cross-replica clock skew can reclaim a live lease early; the in-memory DLQ double does not requeue on replay.

### 简体中文

**一致性原语：Broker relay、inbox 端口、分区有序、受保护 DLQ 重放；并晋级发布型参考适配器 `rust-webx-outbox-ef`（全部加性、默认关闭；不新增传输/SHM/RPC/依赖）。**

- **事件信封。** `EventEnvelope`（`#[non_exhaustive]`）携带 `event_id` / `event_name` / `version` / `tenant_id` / `partition_key` / `trace_id` / `payload`，经构造器构建并转换为既有 `EventMessage`；不替换现有 `IEventRequest` / `IEventHandler` 模型。
- **Outbox Broker relay 模式。** `OutboxRelay::{Local, Broker}`（可由配置绑定）选择派发器交付已 claim 行的方式。`Local`（框架默认）分发到本进程注册的 handler；`Broker` 发布到注册的 `Arc<dyn IEventPublisher>`。两种模式都保留租约、指数退避与死信语义；Broker 模式把路由与消费侧死信策略归 broker 消费侧。未注册 publisher 时给出可读的内部错误。
- **Inbox 端口。** `IInboxStore`（`claim` / `commit` / `release` / `purge`）把至少一次投递收敛为效果一次：已提交消息或活跃在途租约解析为 `InboxClaim::Duplicate` 并跳过。`InMemoryInbox` 为开发/测试替身；`InboxProcessor` 完成 claim → handler → commit/release 接线。可复用的 `run_inbox_contract` 套件覆盖首 claim、在途重复、提交后重复、租约过期回收、release 后重 claim、purge 保留 pending。
- **分区键有序。** `KeyedRelay` 按 `PartitionedOutboxEntry.partition_key` 分组：同 key 行串行保序，不同 key 可并发，跨 key 扇出受 `max_concurrent_partitions` 上限约束；超出上限的分组在在途分组结束后补跑。分区任务 panic 时其行保持租约等待过期回收，不静默 complete。
- **DLQ 端口与受保护重放。** `IDeadLetterStore` 列出死信行并把一行重放回 pending；`IReplayAuthorizer` 为每次重放闸门，默认 `DenyAllReplayAuthorizer` 安全拒绝。`DeadLetterReplayService` 是把行移回 pending 的唯一路径：先过授权闸门再触达 store，拒绝时行不被改动（`403 forbidden`）。框架不默认提供 HTTP 重放路由，宿主/CLI 在已认证管理面绑定授权器。
- **Relay 选项（纯加性）。** `OutboxOptions` 保持基线字段集合不变；relay 模式与分区并发上限落在新类型 `OutboxRelayOptions`（`relay: OutboxRelay` 默认 `Local`，`max_concurrent_partitions: usize` 默认 32，配套 `with_relay(..)` / `with_max_concurrent_partitions(..)` 构造器），经新入口 `add_outbox_with_relay(..)` / `OutboxDispatcher::new_with_relay(..)` 传入。分区键经新类型 `PartitionedOutboxEntry` 与新默认方法 `IOutbox::claim_partitioned` 传递；既有 `claim` 实现无需改动即可编译。
- **W-15 `rust-webx-outbox-ef` 参考适配器。** 由旧 `examples/adapters/outbox/ef` 晋级为根 workspace crate `crates/ef/outbox`（`publish = false`，遵循适配器约定：复制进下游服务，不作为外部 crates.io 依赖解析）。提供 `webx_outbox` / `webx_inbox` 实体、`OutboxDbContextExt`（`enqueue_outbox` / `enqueue_outbox_with_id` / `enqueue_outbox_wire` / `enqueue_outbox_wire_partitioned`）、`InboxDbContextExt`（`claim_inbox` / `commit_inbox` / `release_inbox`）、`EfOutbox` / `EfInbox` / `EfDeadLetterStore`，以及一次注册 outbox/inbox/死信三端口与派发器的 `add_outbox_ef`。SQLite 集成与契约测试覆盖同事务入队、租约 claim、inbox 去重、死信与保留期清理。
- **事务 UnitOfWork（E-07）。** 生产者在自己的 `DbContext` 上入队；outbox 行随业务数据一同提交/回滚。worker 每次存储操作解析 owned 上下文，上下文不跨 await 点。每个操作单提交点；不嵌套事务（FK 落库 flush 走 savepoint）；外部调用留在提交之后。
- **红队审查。** 一致性包已对照重复消费幂等、崩溃窗口、租约/claim 过期、重启、DLQ 重放权限、分区有序与并发、故障注入失败路径逐项审查；结论、缓解措施与已知缺口记录在 `docs/design/consistency-outbox-inbox.md`。
- **已知缺口 / 残留风险。** 真实 MySQL/PostgreSQL 的 inbox/outbox 行为由 env-gated `#[ignore]` 测试覆盖（见上文集成收尾一节）；broker 消费侧 DLQ 延后至 P2；租约到期用 Unix 秒，跨副本时钟偏移可能提前回收活跃租约；内存 DLQ 替身重放不重新入队。
### 资源服务器与生产化 PDP（W-04 / W-05）

### English

**Resource-server access policies and production-grade PDP client (additive, default-off).**

- **W-04 route policies.** `HostBuilder::use_route_access(prefix, policy)` and
  `RouteAccessPolicy::with_audiences` (any-of) / `with_scopes` (all-of) declare the audiences and
  OAuth scopes a route or route group requires. RFC 6750 semantics: anonymous / invalid token →
  `401 invalid_token`; authenticated but missing scope/audience → `403 insufficient_scope` with a
  `Bearer` challenge. Routes with no declared policy keep their exact previous behaviour.
  `IClaims` gains default `scopes()` / `audiences()` accessors.
- **W-04 mode-driven audience enforcement.** Additive standalone entry
  `resource_access::enforce_audiences_for_mode(DeploymentMode, audiences)` is wired into
  `HostBuilder::config_violations` against W-12's `AppOptions.deployment.mode` and the effective
  `JwtValidation::audiences()`: `Standalone` keeps the existing default; `Distributed` and
  `Kubernetes` fail start-up without a trusted audience list. See
  `docs/design/resource-server-pdp.md` §1.2.
- **W-04 JWKS unknown-kid hardening.** Unknown-kid forced refreshes are rate-limited by the existing
  minimum refresh interval; a low-cardinality snapshot (`unknown_kid_total`,
  `forced_refresh_total`, `cooldown_rejected_total`) is queryable without raw kid/issuer labels.
  Tests cover old→new key rotation, cooldown rejection and concurrent unknown-kid coalescing.
- **W-04 revocation event.** `webx.auth.revoked` reuses the existing event transport;
  `core::security::RevocationEvent` carries only `jti` / session / subject / tenant / reason /
  timestamp (no token, signature or refresh secret) and `IRevocationListener` is the reaction port.
  `RevocationNotifier` fans out with failure isolation; the session store wrapper publishes events on
  revoke paths. No listeners ⇒ behaviour unchanged; one failing listener never breaks the others.
- **W-05 decision profiles.** The strict `{"decision":"allow"|"deny"}` profile remains the default;
  `DecisionProfile::AllowedReason` maps `{"allowed":bool,"reason":string}`. Unknown shapes / wrong
  types fail closed (503) without echoing URL or body.
- **W-05 PDP bearer source.** The static `bearer_token` behaviour is retained; an additive
  `secret_bearer` resolves the token through `ISecretStore`. A missing/unresolvable credential fails
  closed without a request; `Debug` redacts the secret.
- **W-05 extended context.** `AccessCheck::builder()` provides additive extended-context construction
  without adding public fields (2.x struct-literal compatibility kept). The full context enters both
  the cache key and the request body.
- **W-05 TTL and cache.** Optional PDP `ttl_ms` is parsed and clamped to `1s..=300s`; cached TTL is
  `min(pdp_ttl, cache_max_ttl)`. Deny is never cached. A per-tenant quota bounds entries per tenant
  with FIFO eviction; the key includes tenant and every `AccessCheck` field.
- **W-05 singleflight.** Concurrent identical checks coalesce into one PDP round trip; waiters share
  the leader result. Failures are not cached, the flight cannot hang permanently, cancellation is
  safe, and results never cross keys. `check_batch` and `max_batch` are retained.
- **W-05 breaker, budget and fail policy.** The client reuses core `resilience` breaker and the
  request budget/deadline. An open breaker rejects fast fail-closed. `FailPolicy::FailClosed` is the
  default; `AllowStaleCache` (off by default) may reuse only a fresh or recently-expired positive
  cached Allow, never a Deny. Errors never become Allow.
- **W-05 metrics.** `pdp_checks_total{outcome}`, `pdp_cache_hits`, `pdp_cache_misses`,
  `pdp_cache_stale_allows`, `pdp_breaker_state`, with fixed-enum labels only (no tenant/subject
  high-cardinality or sensitive values).
- **W-05 outbound retry (default off).** An optional core `RetryPolicy` is wired through
  `HttpAuthorizationClient::with_retry_policy(Option<RetryPolicy>)`; `None` (the default) keeps the
  single-attempt legacy behaviour. Retryable classes are connect failures, timeouts and
  `408/425/429/502/503/504`; `401/403`, other `4xx/5xx`, malformed answers, oversized bodies and
  protocol errors are not retried. An open breaker and a failed secret resolution short-circuit before
  any retry. A token budget bounds retry amplification, success replenishes it, and an upstream
  `Retry-After` wins when the policy honours it. Failures are never cached.

### 简体中文

**资源服务器访问策略与生产化 PDP 客户端（全部加性、默认关闭）。**

- **W-04 路由策略。** `HostBuilder::use_route_access(prefix, policy)` 与
  `RouteAccessPolicy::with_audiences`（any-of）/ `with_scopes`（all-of）声明路由或路由组所需
  的受众与 OAuth scope。遵循 RFC 6750：匿名 / 无效 token → `401 invalid_token`；已认证但缺
  scope/audience → `403 insufficient_scope` 并带 `Bearer` 挑战头。未声明策略的路由行为完全
  不变。`IClaims` 增加带默认实现的 `scopes()` / `audiences()`。
- **W-04 按模式强制受众校验。** 加性独立入口 `resource_access::enforce_audiences_for_mode`
  ：`Standalone` 保持既有默认；`Distributed` 缺少受信受众列表时启动失败。本框架不定义
  `DeploymentSection`（归 W-12）；接线点见 `docs/design/resource-server-pdp.md`。
- **W-04 JWKS 未知 kid 加固。** 未知 kid 强刷受既有最小刷新间隔限频；提供低基数快照
  （`unknown_kid_total` / `forced_refresh_total` / `cooldown_rejected_total`），不携带 kid/issuer
  原值。测试覆盖旧→新密钥轮换、冷却拒绝与并发未知 kid 合并。
- **W-04 撤销事件。** `webx.auth.revoked` 复用既有事件传输；`core::security::RevocationEvent`
  只携带 `jti` / 会话 / 主体 / 租户 / 原因 / 时间戳（不含 token、签名、refresh secret），
  `IRevocationListener` 为反应端口。`RevocationNotifier` 失败隔离扇出；会话存储包装层在撤销
  路径发布事件。无监听者行为不变；单个监听者失败不影响其余。
- **W-05 协议 profile。** 默认仍为严格 `{"decision":"allow"|"deny"}`；`AllowedReason` 映射
  `{"allowed":bool,"reason":string}`。未知形状 / 类型错误 fail-closed（503），不回显 URL 或响应体。
- **W-05 PDP 鉴权来源。** 保留静态 `bearer_token`；加性 `secret_bearer` 经 `ISecretStore` 解析
  令牌。凭据缺失 / 解析失败 fail-closed 且不发请求；`Debug` 脱敏。
- **W-05 扩展上下文。** `AccessCheck::builder()` 加性构造扩展上下文，不新增 pub 字段（保持
  2.x 字面量构造兼容）。完整上下文同时进入缓存键与请求体。
- **W-05 TTL 与缓存。** 解析可选 PDP `ttl_ms` 并钳制到 `1s..=300s`；缓存 TTL =
  `min(pdp_ttl, cache_max_ttl)`。Deny 永不缓存。每租户配额按 FIFO 淘汰；键包含租户与全部
  `AccessCheck` 字段。
- **W-05 单飞。** 并发相同 check 合并为一次 PDP 往返，等待者共享 leader 结果；失败不缓存、
  不永久挂起、取消安全、不跨键串结果。`check_batch` 与 `max_batch` 保留。
- **W-05 熔断、预算与 fail 策略。** 复用 core `resilience` 熔断与请求预算 / 截止时间；熔断
  打开后快速 fail-closed。`FailPolicy::FailClosed` 为默认；`AllowStaleCache`（默认关闭）仅可
  复用新鲜或刚过期的正缓存 Allow，绝不用 Deny。错误永不变 Allow。
- **W-05 指标。** `pdp_checks_total{outcome}`、`pdp_cache_hits`、`pdp_cache_misses`、
  `pdp_cache_stale_allows`、`pdp_breaker_state`，标签仅固定枚举（不含租户 / 主体等高基数或
  敏感值）。
- **W-05 出站重试（默认关闭）。** 可选 core `RetryPolicy` 经
  `HttpAuthorizationClient::with_retry_policy(Option<RetryPolicy>)` 接入；`None`（默认）保持单次
  尝试的旧行为。可重试类别为连接失败、超时与 `408/425/429/502/503/504`；`401/403`、其余
  `4xx/5xx`、畸形答案、超大响应体与协议错误一律不重试。熔断打开与密钥解析失败在任何重试前直接
  fail-closed。令牌桶预算限制重试放大，成功后回补；策略允许时上游 `Retry-After` 优先。失败不缓存。

### 服务令牌出站集成（W-03，P0-min）

### English

**Outbound service-token integration (additive, default-off; no DPoP).**

- **RFC 7523 `private_key_jwt` client assertion.** `webx_oauth2::PrivateKeyJwtConfig` plugs into `ClientCredentialsConfig::with_private_key_jwt(...)` as an additive authentication mode alongside the existing Basic/Post shared-secret auth. The client signs an RS256 JWT (`iss`/`sub` = client id, `aud` = token endpoint or override, random `jti`, `iat`/`exp` clamped to 60–300s) and presents it as the `client_assertion` form parameter; no Basic secret header or posted secret is sent. The RSA private key is parsed once at construction (PKCS#8 or PKCS#1 PEM); the key, assertion and signature stay out of `Debug`, logs and errors. Caching, early refresh, concurrent single-flight and fail-uncached semantics are unchanged.
- **Named-client service-token attachment.** `webx_client::ServiceTokenHttpClient` wraps any `IHttpClient` and attaches `Authorization: Bearer <token>` minted through the `webx_core::security::IClientCredentials` port (no dependency cycle: the client crate depends on the core port only). Acquisition is fail-closed: without a token the request is never sent. `HostBuilder::add_http_client_with_service_token(..)` and `add_http_client_with_policy_and_service_token(..)` register the wrapper; the token layer sits outermost, outside `PolicyHttpClient`, so the two retry mechanisms do not amplify each other.
- **Single `401 invalid_token` refresh retry.** A forced refresh runs once only for the explicit `invalid_token` signal (`WWW-Authenticate … error="invalid_token"` or a problem+json `error`/`code`), gated to `Idempotency::Safe`/`Key` requests; `Unsafe` and streaming bodies are never retried, other 401s pass through, and a second 401 is returned as-is. Concurrent 401s share the credentials implementation's single-flight, so the token endpoint is hit once per refresh, not per request.
- **Ports and compatibility.** The `IClientCredentials` trait gains a default no-op `invalidate()`; `HttpClientOptions` and the existing `add_http_client` / `add_http_client_with_policy` defaults are unchanged. Clients registered without a token wrapper behave exactly as before.
- **Deferred.** Outbound mTLS client certificates (hot reload) depend on W-13 secret hot snapshot/rotation and are documented as a W-13 dependency with a config/interface placeholder; no pseudo-implementation was added. DPoP remains a P2 item and is out of scope here.

### 简体中文

**服务令牌出站集成（加性、默认关闭；不含 DPoP）。**

- **RFC 7523 `private_key_jwt` 客户端断言。** `webx_oauth2::PrivateKeyJwtConfig` 通过 `ClientCredentialsConfig::with_private_key_jwt(...)` 注入，与既有 Basic/Post 共享密钥认证并列。客户端签发 RS256 JWT（`iss`/`sub` 为 client id，`aud` 为令牌端点或覆盖值，随机 `jti`，`iat`/`exp` 钳制在 60–300 秒），以 `client_assertion` 表单参数提交；不再发送 Basic 密钥头，也不在表单提交密钥。RSA 私钥在构造时一次性解析（PKCS#8 或 PKCS#1 PEM）；私钥、断言与签名不进入 `Debug`、日志与错误。缓存、提前刷新、并发单飞、失败不缓存等语义保持不变。
- **命名客户端令牌附着。** `webx_client::ServiceTokenHttpClient` 包装任意 `IHttpClient`，通过 `webx_core::security::IClientCredentials` 端口取令牌并附着 `Authorization: Bearer <token>`（不形成依赖环：client crate 只依赖 core 端口）。取令牌 fail-closed：无令牌则请求不发出。`HostBuilder::add_http_client_with_service_token(..)` 与 `add_http_client_with_policy_and_service_token(..)` 完成注册；令牌层位于 `PolicyHttpClient` 之外层，两套重试互不放大。
- **`401 invalid_token` 单次刷新重试。** 仅对明确的 `invalid_token` 信号（`WWW-Authenticate … error="invalid_token"` 或 problem+json 的 `error`/`code`）强制刷新一次；闸门限 `Idempotency::Safe`/`Key`，`Unsafe` 与流式请求体不重试，其他 401 原样透传，二次 401 直接返回。并发 401 复用凭据实现的单飞：每次刷新只打一次令牌端点，而非每请求各打一次。
- **端口与兼容。** `IClientCredentials` trait 新增默认 no-op `invalidate()`；`HttpClientOptions` 与既有 `add_http_client` / `add_http_client_with_policy` 默认行为不变。未挂令牌包装的客户端行为与之前完全一致。
- **延后项。** 出站 mTLS 客户端证书（热加载）依赖 W-13 密钥热快照/轮换，文档中标为 W-13 依赖并保留配置/接口占位，未做伪实现；DPoP 仍属 P2，不在本迭代范围。

### 部署形态与生命周期（W-12, P0-min）

### English

**Deployment topology, startup probe, readiness contributors, and an observable drain orchestration (additive; default configuration unchanged).**

- **`DeploymentSection` (`webx_core::config`).** `DeploymentMode { Standalone (default), Distributed, Kubernetes }` plus `MultiReplica`, `PreStopDelayMs`, `ShutdownTimeoutMs`, bound into `AppOptions` under the `Deployment` section and overridable through `APP__Deployment__*` environment variables. Validation rejects `Standalone` + `MultiReplica = true`, clamps pre-stop / shutdown delays to their bounds, and requires `PreStopDelayMs <= ShutdownTimeoutMs` when a shutdown timeout is set.
- **Distributed shared-adapter probe.** For `Distributed` / `Kubernetes`, the built DI container is probed for the existing coordination ports — `IRateLimiter`, `IEventPublisher`, `IDistributedCache`, `ISessionStore`, `IAdvisoryLock` — and every missing adapter is collected into one startup violation (one failure names the whole gap). `Standalone` requires no shared adapters.
- **`GET /health/startup`.** Startup probe alongside `/health/live` and `/health/ready`: 503 while startup is incomplete, 200 once hosted services have started and startup is stable; the verdict is independent of liveness/readiness and never reverts after passing. Existing probe behaviour is unchanged.
- **`IReadinessContributor` (`webx_host::health`).** Additive readiness port with contributor name, `Critical`/`Degraded` severity, per-contributor timeout, async detail, and version. Critical not-ready fails readiness (503); degraded not-ready keeps 200 with a warn/degraded detail. Contributors are evaluated concurrently under their own timeouts; detail is bounded and secrets are never emitted. An empty set behaves exactly as before and stays compatible with the existing `IHealthCheck` sync/async path.
- **Drain orchestration.** On shutdown the host enters draining (readiness 503), honours the pre-stop delay, stops the listener, drains in-flight HTTP and SSE/WS connections under existing budgets, stops hosted services, and applies the `ShutdownTimeoutMs` hard ceiling when configured. Default `ShutdownTimeoutMs = 0` keeps the legacy engine/stream/hosted-stop budgets as the only bounds; no new transport, shared-memory channel, RPC, crate, or dependency is introduced.
- **Three-process baseline check.** `validate_process_baseline(server, deployment)` validates an explicit `Server.Workers` (no per-process auto-to-core amplification), a sane request deadline, and an explicit replica declaration for distributed modes; the existing `ServerSection` has no separate pool/bulkhead/retry fields, so the check validates what it exposes without inventing unused fields. This validator is an explicit three-process profile check, not a generic build-path guard: the default standalone profile keeps auto workers, and wiring it into start-up would reject that legacy default. The build-path distributed guard is the shared-adapter probe above; `DeploymentSection::violations()` is the options-only validator collected at build time.
- **Startup warmup hook (`IStartupWarmup`).** Additive port in `webx_host::health`, registered via `HostBuilder::add_startup_warmup(..)`. Hooks run after hosted services start and before the startup probe turns 200; an empty list (the default) leaves startup unchanged. A failing hook aborts start-up and keeps `/health/startup` at 503; a clean return completes startup.
- **Draining gauge.** `host_draining` is a label-free gauge (0 serving, 1 draining) resolved from the registered `IMeter`, falling back to the no-op meter when none is registered. A single fixed series; it is not materialized at build time, reads 0 while serving, and flips to 1 in the shutdown bridge.
- **Adapter build-through tests.** Minimal in-test fakes for the five shared ports register successfully, and the Distributed and Kubernetes modes build through when the adapters are present; the missing-adapter gap is still listed in one failure when they are absent.

### 简体中文

**部署形态、启动探针、就绪贡献者与可观察的停机编排（全部加性；默认配置行为不变）。**

- **`DeploymentSection`（`webx_core::config`）。** 新增 `DeploymentMode { Standalone（默认）, Distributed, Kubernetes }` 以及 `MultiReplica`、`PreStopDelayMs`、`ShutdownTimeoutMs`，绑定到 `AppOptions` 的 `Deployment` 段，可用 `APP__Deployment__*` 环境变量覆盖。校验拒绝 `Standalone` + `MultiReplica = true`；pre-stop / 停机时长钳制到合理边界；设置了停机超时时要求 `PreStopDelayMs <= ShutdownTimeoutMs`。
- **分布式共享适配器探测。** `Distributed` / `Kubernetes` 下对已构建的 DI 容器探测既有协调端口——`IRateLimiter`、`IEventPublisher`、`IDistributedCache`、`ISessionStore`、`IAdvisoryLock`；所有缺失适配器合并为一条启动报错（一次失败列全缺口）。`Standalone` 不要求共享适配器。
- **`GET /health/startup`。** 与 `/health/live`、`/health/ready` 并列的启动探针：启动未完成返回 503，托管服务启动且启动稳定后返回 200；结论独立于存活/就绪，通过后不回退。既有探针行为不变。
- **`IReadinessContributor`（`webx_host::health`）。** 加性就绪端口，含贡献者名称、`Critical`/`Degraded` 分级、独立超时、异步明细与版本。Critical 未就绪使就绪失败（503）；Degraded 未就绪保持 200 并记录 warn/降级明细。各贡献者并发评估、独立超时；明细有界且不泄露敏感信息。空集合行为与之前完全一致，并与既有 `IHealthCheck` 同步/异步路径兼容。
- **停机编排。** 收到信号后进入 draining（就绪 503）→ pre-stop 延迟 → 停止监听 → 在途 HTTP 与 SSE/WS 按既有预算排空 → 停止托管服务；配置了 `ShutdownTimeoutMs` 时套用整体硬截止。默认 `ShutdownTimeoutMs = 0` 时，仍以既有引擎/流/托管停止超时为唯一边界；未引入新传输、共享内存通道、RPC、新 crate 或第三方依赖。
- **三进程基线校验。** `validate_process_baseline(server, deployment)` 校验显式 `Server.Workers`（避免每进程 auto=核数放大）、合理请求超时，以及分布式模式下显式声明副本数。既有 `ServerSection` 无独立的池/隔舱/重试字段，故该校验只验证其暴露的能力，不硬造无关字段。该校验是**显式三进程 profile 检查**，不是通用启动守卫：默认 standalone 保留 auto workers，接入启动路径会拒绝这一旧默认。构建路径上的分布式守卫是上面的共享适配器探测；`DeploymentSection::violations()` 是构建期汇总的纯配置校验器。
- **启动 warmup 钩子（`IStartupWarmup`）。** `webx_host::health` 加性端口，经 `HostBuilder::add_startup_warmup(..)` 注册。钩子在托管服务启动之后、启动探针转 200 之前执行；空列表（默认）不改变启动行为。钩子失败则中止启动并保持 `/health/startup` 503；成功则完成启动。
- **draining 指标。** `host_draining` 为无标签 gauge（0 服务中 / 1 排空），从已注册 `IMeter` 解析；未注册 meter 时回退空操作 meter。固定单序列，构建期不物化零值序列，服务中读 0，停机桥内翻转为 1。
- **适配器齐备构建测试。** 用测试内最小 fake 注册五个共享端口；适配器齐备时 Distributed、Kubernetes 模式均可构建通过；缺失时仍一次列全缺口。

### 三进程调用路径基线（M1）

### English

**Call path primitives for the upcoming three-process split (additive, default-off).**

- **W-01 `RequestBudget`.** `webx_core::time::RequestBudget` (monotonic deadline, `derive(per_call, reserve, min_viable)` → `BudgetError::Insufficient`) plus `X-Webx-Deadline-Ms` / `X-Webx-Attempt` propagation. Handlers read the end-to-end budget from `IHttpContext::budget()`; the engine derives it from `server.request_timeout_seconds` and only trusts an inbound `X-Webx-Deadline-Ms` from loopback internal hops (public ingress ignores it). `OutboundRequest::budget(b)` caps the request deadline and the response body/stream by the same deadline and emits the headers.
- **W-02 shared resilience.** `RetryPolicy`, `CircuitBreaker`, `Bulkhead` moved into `webx_core::resilience` (with `RetryClass`, `CircuitBreakerPolicy`, generic `CircuitBreaker<K>`); `webx_ai::resilience` keeps its public re-exports and model-keyed `CircuitBreaker`/`CircuitSnapshot` adapter, so AI behavior and tests are unchanged. The half-open probe now self-heals if a caller disappears without recording an outcome.
- **W-06 `rust-webx-client::call`.** `CallPolicy { retry, breaker, bulkhead }`, `Idempotency { Safe, Key(String), Unsafe }` (default `Unsafe`), `PolicyHttpClient`, `CallError` (`Status`/`Transport`/`Overloaded`/`BudgetExhausted`/`Cancelled`/`Decode`) with `From<CallError> for webx_core::Error` preserving status/code/retryable/`traceId`, token-bucket retry budget, immediate bulkhead, breaker state machine, `webx_client_*` metrics through `IMeter`, and `HostBuilder::add_http_client_with_policy(name, client, policy)`. `HttpClientOptions` is unchanged; a client without a policy behaves exactly as before. `OutboundRequest` adds `budget(b)` / `idempotency(i)`.
- **W-06 hardening (red-team).** `Retry-After` parses both delta-seconds and RFC 1123 HTTP-dates and is clamped to the policy `max_delay`; an oversized inbound deadline header is clamped to a 24 h ceiling and an overflowing `RequestBudget` saturates instead of panicking; unlimited budgets no longer emit a `x-webx-deadline-ms: 0` header; `CallError::is_retryable` aligns with the loop's retry decision (connect/timeout only); an explicit problem+json `retryable:false` suppresses a status-class retry (absent/non-boolean field keeps the existing status-class decision).
- **W-16 protocol contract and baseline.** `testing/contract-tests/tests/client_engine_protocol.rs` pins h2c prior-knowledge (`http2_only = true`), default cleartext HTTP/1.1, TLS ALPN h2 and the policy wrapper against the real engine. `load-probe` adds `--outbound-only` / `--outbound-connections 8,32`: `HttpClient → engine /api/echo` (1 KiB JSON echo), HTTP/1.1 pool vs h2c with req/s and p50/p90/p99. The echo probe body now wraps the model under the `body` key expected by `#[frombody]`.
- **Module/profile bridge (D-01 naming).** `HostBuilder::module(module)` registers any `rust_dix::IModule` and `HostBuilder::profile(profile)` attaches a `rust_dix::HostProfile`; both write into the existing `register` slot and capability validation reports missing/forbidden/duplicate capabilities together at startup. Requires rust-dix 1.3 (`IModule` / `HostProfile` / `Capability`); until 1.3 is published the workspace pins the sibling checkout via `[patch.crates-io]`.

### 简体中文

**为三进程拆分补齐调用路径原语（全部加性、默认关闭）。**

- **W-01 `RequestBudget`。** 新增 `webx_core::time::RequestBudget`（单调时钟截止时间，`derive(per_call, reserve, min_viable)` 不足时返回 `BudgetError::Insufficient`）与 `X-Webx-Deadline-Ms` / `X-Webx-Attempt` 传播。处理器通过 `IHttpContext::budget()` 读取端到端预算；引擎按 `server.request_timeout_seconds` 生成，且仅对 loopback 内部跳采信入站 `X-Webx-Deadline-Ms`（公网入口忽略）。`OutboundRequest::budget(b)` 同时收口请求截止时间与响应体/流并发送上述头。
- **W-02 韧性原语上提。** `RetryPolicy`、`CircuitBreaker`、`Bulkhead` 移入 `webx_core::resilience`（含 `RetryClass`、`CircuitBreakerPolicy`、泛型 `CircuitBreaker<K>`）；`webx_ai::resilience` 保持原公开路径（re-export 与按模型的 `CircuitBreaker`/`CircuitSnapshot` 适配），AI 行为与测试不回归。半开探针在调用方未回报结果时会自愈，避免熔断永久卡死。
- **W-06 `rust-webx-client::call`。** 新增 `CallPolicy { retry, breaker, bulkhead }`、`Idempotency { Safe, Key(String), Unsafe }`（默认 `Unsafe`）、`PolicyHttpClient`、`CallError` 及到 `webx_core::Error` 的保真映射（保留 status/code/retryable/`traceId`）、令牌桶重试预算、立即失败隔舱、熔断状态机、`IMeter` 出站 `webx_client_*` 指标，以及 `HostBuilder::add_http_client_with_policy(name, client, policy)`。`HttpClientOptions` 公共字段不变；未挂策略的客户端行为与之前完全一致。`OutboundRequest` 新增 `.budget(b)` / `.idempotency(i)`。
- **W-06 红队加固。** `Retry-After` 同时支持秒数与 RFC 1123 HTTP-date 解析，并被钳制到策略 `max_delay`；入站超大截止头钳制到 24 小时上限，溢出的 `RequestBudget` 饱和而非 panic；无限预算不再发送 `x-webx-deadline-ms: 0` 头；`CallError::is_retryable` 与循环重试判定对齐（仅 connect/timeout）；problem+json 显式 `retryable:false` 会压制状态类允许的重试（缺字段/非布尔时保持现有状态类判定）。
- **W-16 契约与基线。** `testing/contract-tests/tests/client_engine_protocol.rs` 对真实引擎锁定 h2c prior knowledge（`http2_only = true`）、默认明文 HTTP/1.1、TLS ALPN h2 与策略包装；`load-probe` 新增 `--outbound-only` / `--outbound-connections 8,32` 出站基线（`HttpClient → engine /api/echo`，1 KiB JSON echo，HTTP/1.1 池 vs h2c，输出 req/s 与 p50/p90/p99）。echo 探测请求体改为按 `#[frombody]` 绑定要求包在 `body` 键下。
- **模块/轮廓 Host 薄接入（D-01 命名）。** `HostBuilder::module(module)` 注册任意 `rust_dix::IModule`，`HostBuilder::profile(profile)` 附加 `rust_dix::HostProfile`；二者写入既有 `register` 槽，启动时由 rust-dix 一次性报告缺失/被禁/重复能力。依赖 rust-dix 1.3（`IModule` / `HostProfile` / `Capability`）；1.3 发布前工作区通过 `[patch.crates-io]` 指向同级 checkout。

### rust-ef 2.12 依赖对齐

### English

**Pairing moved from `rust-ef` 2.11 to 2.12.** rust-ef 2.12.0 makes `bootstrap()` idempotent: it introspects the live schema and creates only missing tables/indexes/foreign keys, leaving existing tables and data untouched; a restart becomes a no-op and model additions are picked up on the next run. Declared ranges moved to `rust-ef = "2.12"` (workspace table plus `examples/adapters`, `examples/dmbit`, `examples/docbit`), and those three lockfiles now pin the published 2.12.0 artifacts. `examples/dmbit`'s startup service no longer branches on an empty database before calling `bootstrap()`; `examples/docbit`'s unconditional bootstrap is restart-safe. No public API change in rust-webx and no migration.

### 简体中文

**配对版本从 `rust-ef` 2.11 抬到 2.12。** rust-ef 2.12.0 让 `bootstrap()` 幂等：先内省当前库，只创建缺失的表/索引/外键，已有表与数据保持不动；重启为 no-op，模型后续新增的实体/索引下次启动补齐。依赖范围改为 `rust-ef = "2.12"`（workspace 表 + `examples/adapters`、`examples/dmbit`、`examples/docbit`），三个示例锁文件抬到已发布的 2.12.0 制品。`examples/dmbit` 启动服务不再先判断空库再 bootstrap；`examples/docbit` 的无条件 bootstrap 重启安全。webx 无公开 API 变更、无迁移。

### rust-ef 2.11 依赖对齐

### English

**Pairing moved from `rust-ef` 2.10 to 2.11.** rust-ef 2.11.0 quotes every runtime identifier
(`FROM` / `JOIN` / `WHERE` / `GROUP BY` / `ORDER BY` / projection and the batch DML path), so
generated SQL *text* changes while execution semantics do not. Declared ranges moved to
`rust-ef = "2.11"` (workspace table plus `examples/adapters`, `examples/dmbit`,
`examples/docbit`), and those three example lockfiles now pin the published 2.11.0 artifacts
instead of 2.9.1. No public API change in rust-webx and no migration: webx table names are not
reserved words, and `docs/design/compatibility.md` §4 records the new pairing order. Also fixed
`examples/dmbit`'s device list query, which still called the pre-2.10 `order_by_field` /
`then_by_field` names and therefore failed to compile against any 2.10+ rust-ef.

### 简体中文

**配对版本从 `rust-ef` 2.10 抬到 2.11。** rust-ef 2.11.0 让所有运行期标识符统一加引号
（`FROM` / `JOIN` / `WHERE` / `GROUP BY` / `ORDER BY` / 投影列以及批量 DML 路径），因此生成的
SQL **文本**变化、执行语义不变。依赖范围改为 `rust-ef = "2.11"`（workspace 表 +
`examples/adapters`、`examples/dmbit`、`examples/docbit`），这三个示例锁文件也从 2.9.1 抬到
已发布的 2.11.0 制品。webx 无公开 API 变更、无迁移：webx 的表名都不是保留字，
`docs/design/compatibility.md` §4 已记录新的配对顺序。顺带修掉 `examples/dmbit` 设备列表查询
仍在调用 2.10 前的 `order_by_field` / `then_by_field`（导致它在任何 2.10+ 的 rust-ef 上都编译
不过）。

## [2.11.2] — 2026-12-15 — Fuzz 幂等性与依赖安全补丁

### English

**Fuzz follow-up and dependency security.** `sanitize_file_name` now trims trailing Unicode
whitespace and dots together during normalization, so a name such as `"_\u{a0}.\u{a0}."` reaches
the same fixed point on every pass (the previous two-pass trim still changed `"_"` to
`"_\u{a0}"`, violating idempotence). Added the minimized crash seed and a stable regression
test. Also advanced the `ecdsa` lockfile entry to 0.17.1 (transitive via `p256` 0.14) to cover
RUSTSEC-2026-0675; no public API change and no migration.

### 简体中文

**Fuzz 后续与依赖安全补丁。** `sanitize_file_name` 在归一化时同时裁剪尾部 Unicode 空白与点，
使 `"_\u{a0}.\u{a0}."` 这类输入每次清洗都收敛到同一结果（此前两段式裁剪在第二次清洗时仍会
由 `"_"` 变成 `"_\u{a0}"`，破坏幂等性）。新增最小化崩溃种子与稳定回归测试。同时把 `p256` 0.14
传递依赖的 `ecdsa` 锁文件版本推进到 0.17.1，覆盖 RUSTSEC-2026-0675；无公开 API 变更、无迁移。

## [2.11.1] — 2026-12-15 — Fuzz 加固与文件名清洗边界修复

### English

**Fuzz hardening.** `sanitize_file_name` re-bounds its result after the post-truncation reserved-name
normalization, so a Windows-reserved stem exposed by truncation can no longer exceed the documented
200-byte limit (the previous result could be 201 bytes and was not idempotent). Added a stable
regression test and committed fuzz seed for the minimized input. Refreshed the standalone `fuzz/`
lockfile (it embeds the path crate versions); the CI lint job and `publish.sh` now verify that
lockfile with `--locked` so a workspace version bump cannot leave the nightly Fuzz smoke job stale.

### 简体中文

**Fuzz 加固。** `sanitize_file_name` 在截断后的保留名规范化之后重新应用长度上限：截断暴露出的
Windows 保留名（如 `NUL`）不再让结果超过文档承诺的 200 字节（此前可能产出 201 字节且不满足
幂等）。同时加入稳定复现测试与最小化 fuzz 种子，并刷新独立 `fuzz/` 的 `Cargo.lock`（其锁定
包含 path crate 版本）；CI lint 与 `publish.sh` 现在用 `--locked` 校验该锁文件，避免 workspace
版本升级后 nightly Fuzz smoke 再次失效。

## [2.11.0] — 2026-12-14 — 微信小程序 `code2session` 客户端

### English

**WeChat Mini Program sign-in (`code2session`).** Additive: new `rust-webx-oauth2::wechat`
vendor namespace containing `wechat::mini::{WechatMiniConfig, WechatMiniClient, MiniIdentity,
ERROR_INVALID_CODE}` (also re-exported at the crate root). `OAuth2Provider::wechat()` (web QR
login) is unchanged. The client validates configuration at construction — a missing
credential, insecure endpoint or zero timeout fails closed — while an explicitly disabled
client (`WechatMiniClient::disabled()`) answers `503` without building an HTTP client or
sending a request. It reuses
`webx_client::HttpClient` (timeouts, pooling, SSRF guard), RFC 3986-encodes all query values,
drops `session_key` during deserialization, never echoes upstream `errmsg`, and maps code or
upstream failures to `401 invalid_code`. `invalid_code` is an adapter-owned protocol code
(not a generic core registry entry). Further hardening: `webx_core::error` and `webx` re-export
`ErrorKind` for custom problem codes. JWT/`TokenClaims` is intentionally unchanged: `openid` is
provider-scoped and is not a standard claim; map it to a local `sub` and, if a token-level
identity is needed, use a namespaced `TokenClaims::extra` claim. Release metadata (workspace and
example pins, docs version, SemVer baseline v2.10.0, N-2 smoke 2.9.5) advances in lockstep.
Security: workspace lockfiles advance `serde_json` to 1.0.157 (RUSTSEC-2026-0649 / -0650 / -0659)
and serde/serde_core/serde_derive to 1.0.230; the root workspace minimums reflect the patched
versions.
Authority: [docs/design/wechat.md](docs/design/wechat.md).

### 简体中文

**微信小程序登录（`code2session`）。** 加性变更：`rust-webx-oauth2` 新增 `wechat` vendor
命名空间及 `wechat::mini::{WechatMiniConfig, WechatMiniClient, MiniIdentity, ERROR_INVALID_CODE}`
（同时从 crate 根重导出）；`OAuth2Provider::wechat()`（网页扫码）不变。客户端在构造期校验配置：
凭据缺失、非安全端点或零超时启动失败；`WechatMiniClient::disabled()` 显式未配置客户端每次调用
返回 503，且不构建 HTTP 客户端、不发请求。复用 `webx_client::HttpClient`（超时、连接池、SSRF 守卫），对 query 做 RFC 3986
编码，反序列化阶段丢弃 `session_key`，绝不回显上游 `errmsg`，登录失败统一映射为
`401 invalid_code`。`invalid_code` 属于协议适配器自有码（不进入通用核心码表）。
另将 `ErrorKind` 从 `webx_core::error` 与 `webx` 重导出，便于自定义 problem code。
安全：workspace 锁文件将 `serde_json` 升级到 1.0.157（覆盖 RUSTSEC-2026-0649 / -0650 / -0659），
并将 serde/serde_core/serde_derive 升级到 1.0.230；根 workspace 的最低版本要求同步收紧到已修复版本。
JWT/`TokenClaims` 有意保持不变：`openid` 是 provider-scoped 标识，不是标准声明；应用应把它
映射到本地 `sub`，确需在令牌中携带时使用带命名空间的 `TokenClaims::extra` 声明。
发布元数据（workspace 与 example 版本钉、文档版本、SemVer 基线 v2.10.0、N-2 冒烟 2.9.5）
同步推进。
设计权威：[docs/design/wechat.md](docs/design/wechat.md)。

## [2.10.0] — 2026-12-03 — DI 依赖对齐 rust-dix 1.2（resolve 改名）

> 本次为依赖对齐版本：rust-dix 1.2 将 `IServiceResolverExt::resolve_arc` 改名为 `resolve`，
> webx 2.10 同步全部 20 处调用。内部 workspace 的 28 个 crate 版本统一升到 2.10.0。

### Changed (BREAKING via dependency)
- 全部 `IServiceResolverExt::resolve_arc::<T>()` 调用改为 `resolve::<T>()`；有同名 trait
  方法歧义的 5 处使用完全限定语法。
- `Cargo.toml` 依赖收紧：`rust-dix = "1.2"`（避免旧 webx 调用配新 DI API 的错配）、
  `rust-ef = "2.10"`（与 rust-ef 2.10 的 `order_by*` 改名对齐）。
- `rust-dix-macros` 保持 `"1.0"`：宏 crate 未参与改名，1.1.0 的 `module`/`Inject` 足够。

### Migration
- 从 webx 2.9.x 升级时，用户代码里若直接调用 `resolve_arc`，需改为 `resolve`。
- 建议同时升级 rust-dix 到 1.2、rust-ef 到 2.10，保持三者版本一致。

## [2.9.5] — 2026-11-30 — 声明式校验成熟（别名 · 规则全集 · 消息与本地化 · 嵌套）

> 设计权威：[docs/rust-webx/05-request-pattern/validation.md](docs/rust-webx/05-request-pattern/validation.md)

### English

**Additive patch.** Declarative validation grows from four rules into a complete input-shape
toolkit. Existing declarations keep their behavior and their generated messages, and no API is
removed; `cargo-semver-checks` against v2.9.4 reports additions only.

#### Added

- **Rule aliases** — a bare rule name is the same rule as `#[validate(<rule>)]`: `#[email]`,
  `#[length(min = 3, max = 64)]`, `#[pattern("^...$")]`. One parser, one codegen; the macro tests
  assert both spellings generate identical code.
- **Complete rule set** — `required`, `length`, `range`, `multiple_of`, `email`, `url`, `uuid`,
  `phone`, `id_card`, `pattern`, `one_of`, `starts_with`, `ends_with`, `contains`, `each(...)`,
  same-type cross-field `eq_field` / `ne_field` / `lt_field` / `le_field` / `gt_field` /
  `ge_field`, and `custom`. A rule that does not fit the field shape (for example `email` on a
  number, `each` on a scalar) is a compile error.
- **Per-rule messages** — `message = "..."` replaces the generated text; `message_key = "..."`
  resolves through the host's `IStringLocalizer` and falls back to the generated English default
  when no localizer or key exists. Both are rule arguments; omitting them keeps every existing
  message byte-for-byte.
- **Nested objects** — `#[validate(nested)]` runs a body object's own rules. The body path
  decodes nested structs with `serde`, so their `bind` never ran and their rules used to be
  silently ignored. Errors are keyed with the field prefix (`address.city`); the nested type must
  derive both `Deserialize` and `WebxRequestMeta`.
- **OpenAPI sync** — `multipleOf`, `pattern`, `enum` and `items` constraints, `format` for
  url/uuid/phone/id-card, and `required: true` for the `required` rule.
- **AI gateway assembly** — `webx_ai_gateway::AiGatewayHostBuilderExt::add_ai_gateway(Arc<GatewayExecutor>)`
  is the single composition-root entry for the OpenAI-compatible surface: it registers the
  executor, installs the `/v1/` OpenAI error writer and links the compile-time route inventory.
  The old `install()` no-op stays for source compatibility but is no longer documented as the
  assembly step. The extension lives in the domain crate, so no host capability or feature flag
  was added; `add_*` is deliberate — a gateway surface is appended to the route inventory, not a
  replacement of a single framework port (`use_*`).
- **Declarative tenant gate** — `#[authorize(tenant)]` (also combinable with `dynamic`,
  `role`/`permission`) declares that the caller must carry a tenant. The framework enforces it
  before dynamic authorizers (401 anonymous / 403 without tenant), so a custom authorizer cannot
  silently ignore it. The rule is exposed through `IEndpointCatalog.authorization` and the new
  `IEndpointCatalog::requires_tenant(method, path)` helper; `AuthorizeRule` gains constructors
  only, no new public fields. Instance-level ownership checks stay in handlers.

#### Changed

- `cargo-semver-checks` baseline advanced to v2.9.4; the N-2 smoke is pinned to rust-webx 2.9.3.
- `rust-webx-core` depends on `regex` (only for `pattern`). The derive crate validates `pattern`
  with the same engine **and size limit** at build time, so a pattern that passes the macro cannot
  fail on the request path.
- **Per-host upload spooling** — `Host::build()` no longer publishes `Form:TempDir` into the
  process-wide spool root. Multipart parsing already passes `BodyLimits::spool_dir` explicitly, so
  two hosts in one process can use different upload directories. `set_spool_root` and
  `BodyLimits::apply_spool_root` remain as source-compatible helpers for direct `FormFileBuilder`
  callers.
- **CI lockfiles** — regenerated the stale lockfiles for the N-2 smoke, reference adapters and
  fuzz workspaces; their recorded checksums no longer matched the current crates.io artifacts,
  so   `--locked` gates failed. The N-2 manifest's stale version comment was corrected too.
- `IDynamicAuthorizer` docs now match the implementation: a dynamic endpoint without a registered
  authorizer is rejected at `Host::build()` and fails closed at request time; it is not a
  pass-through to "authenticated only".

#### Fixed

- **Filename sanitisation idempotency** — `sanitize_file_name` re-normalises after byte truncation
  so a cut cannot leave a trailing space/dot that a second pass would remove (found by the
  `file_name_sanitize` fuzz target).

### 简体中文

**加性补丁。** 声明式校验从 4 条规则扩展为完整的输入形状工具集；已有声明的行为与文案保持不变，
没有删除任何 API。对 v2.9.4 的 `cargo-semver-checks` 只报告新增项。

#### 新增

- **规则别名** — 裸规则名与 `#[validate(<规则>)]` 是同一条规则：`#[email]`、
  `#[length(min = 3, max = 64)]`、`#[pattern("^...$")]`。同一解析器、同一份代码生成；宏测试断言
  两种写法生成完全相同的代码。
- **完整规则集** — `required`、`length`、`range`、`multiple_of`、`email`、`url`、`uuid`、
  `phone`、`id_card`、`pattern`、`one_of`、`starts_with`、`ends_with`、`contains`、`each(...)`、
  同型跨字段 `eq_field` / `ne_field` / `lt_field` / `le_field` / `gt_field` / `ge_field` 与
  `custom`。规则与字段形状不匹配（例如 `email` 用在数字上、`each` 用在标量上）是编译错误。
- **逐条文案** — `message = "..."` 替换生成的文案；`message_key = "..."` 经宿主
  `IStringLocalizer` 解析，未配置本地化或键缺失时回退到生成的英文默认。两者都是规则参数；
  不写时已有文案逐字不变。
- **嵌套对象** — `#[validate(nested)]` 执行 body 内嵌对象自己的规则。body 走 `serde` 解码，
  内嵌类型的 `bind` 不会执行，此前它的规则是静默忽略的。错误键带字段前缀（`address.city`）；
  内嵌类型必须同时 `derive(Deserialize)` 与 `derive(WebxRequestMeta)`。
- **OpenAPI 同步** — `multipleOf`、`pattern`、`enum`、`items` 约束，url/uuid/phone/id-card 的
  `format`，以及 `required` 规则生成的 `required: true`。
- **AI 网关装配** — `webx_ai_gateway::AiGatewayHostBuilderExt::add_ai_gateway(Arc<GatewayExecutor>)`
  成为 OpenAI 兼容表面的唯一组合根入口：注册执行器、安装 `/v1/` 错误写入器，并把编译期路由
  inventory 链入二进制。原 `install()` 空函数保留以维持源码兼容，但不再是文档推荐的装配步骤。
  扩展位于领域 crate，host 未新增能力或 feature；`add_*` 动词是刻意的——网关是追加到路由清单的
  HTTP 表面，不是替换单份框架端口（后者才是 `use_*`）。
- **声明式租户 gate** — `#[authorize(tenant)]`（可与 `dynamic`、`role` / `permission` 混写）声明
  调用者必须带租户。框架在动态授权器之前强制执行（匿名 401 / 无租户 403），自定义授权器无法
  静默忽略；声明随 `IEndpointCatalog.authorization` 暴露，并提供
  `IEndpointCatalog::requires_tenant(method, path)`。`AuthorizeRule` 只新增构造器，不新增公开字段。
  实例级归属检查仍留在 Handler。

#### 变更

- `cargo-semver-checks` 基线前移到 v2.9.4；N-2 冒烟固定 rust-webx 2.9.3。
- `rust-webx-core` 依赖 `regex`（只用于 `pattern`）。derive crate 在构建期用**同一个引擎与
  同一大小限制**校验 `pattern`，因此宏里通过校验的模式不会在请求路径上失败。
- **上传临时目录按 Host 隔离** — `Host::build()` 不再把 `Form:TempDir` 写入进程级 spool root；
  multipart 解析本来就会显式传递 `BodyLimits::spool_dir`，同一进程内的两个 Host 可以使用不同
  的上传目录。`set_spool_root` 与 `BodyLimits::apply_spool_root` 保留为源码兼容入口，供直接
  构造 `FormFileBuilder` 的调用方使用。
- **CI lockfile 修复** — 重新生成 N-2 冒烟、参考适配器与 fuzz workspace 的过期 lockfile；旧校验和
  已与 crates.io 当前发布物不一致，导致 `--locked` 门禁失败。同时修正升级冒烟 manifest 中过时
  的版本注释。
- `IDynamicAuthorizer` 文档与实现对齐：dynamic 端点没有注册授权器时 `Host::build()` 会拒绝，
  请求期也会 fail-closed，而不是静默降级为"仅已认证"。

#### 修复

- **文件名清理幂等性** — `sanitize_file_name` 在按字节截断后重新归一化，避免截断边界暴露尾部
  空白或点号，使第二次清理得到不同结果（Fuzz `file_name_sanitize` 发现的幂等性违约）。

## [2.9.4] — 2026-11-27 — 联邦认证与机器身份（F1–F4）+ 安全硬化

### English

**Federated authentication and machine identity (F1–F4).** Additive: no public API is removed and
the published crate set is unchanged. The authority for the decisions, API shapes and the
"deliberately not doing" list is `docs/design/federated-auth.md`; usage lives in the handbook pages
linked from each item.

- **Asymmetric signing + JWKS publication (F1)** — new `Jwt.Signing`
  (`Algorithm`/`KeyId`/`PrivateKeyFile`/`PublicKeyFile`) and `Jwt.RetiredSigningKeys[]`; new
  `JwtKeySet`/`JwtSigningKey`, `JwtTokenIssuer::from_key_set`, `JwkSet::to_json`,
  `Jwk::from_public_key_pem`, `StaticKeyResolver::with_jwk`. The host loads the key set at startup,
  registers `Arc<JwtKeySet>` and an asymmetric `ITokenIssuer`, and the JWKS endpoint reduces to
  `keys.jwks().to_json()`. Boundaries: startup is fail-closed (signing algorithm missing from
  `Jwt.Algorithms`, blank/duplicate `kid`, unreadable or non-`0600` key file, RSA < 2048, EC not
  P-256, mismatched key pair, failed sign-then-verify self-check); rotation is a rolling deployment,
  not runtime hot rotation; without `Jwt.Signing` the HS256 path is unchanged.
- **Multi issuer / multi audience / scope (F2)** — new `Jwt.Issuers`, `Jwt.Audiences`,
  `Jwt.JwksSources[{Issuer,Url,…}]`, `Jwt.RequireScope`, `Jwt.ScopeAsPermissions`,
  `Jwt.ScopeClaim`, `Jwt.ScopeSeparator`, and `IdentityUser::client_id` (`client_id`, falling back
  to `azp`). The scope claim is parsed for both wire forms (string/array); `RequireScope = true`
  without any scope answers `403`, and `ScopeAsPermissions = true` merges scopes into
  `permissions()` (deduplicated, order preserved) — the two switches are independent and both
  default to `false`. Boundaries: `Issuer`/`Issuers`, `Audience`/`Audiences` and
  `Jwks`/`JwksSources` are mutually exclusive; sources are resolved in declaration order and a
  `kid` published by more than one source is a `503`, never a guess; no role, organization or
  permission catalog.
- **OAuth 2.0 client credentials (F3)** — new `webx::IClientCredentials` port (`ServiceToken`) and
  `rust-webx-oauth2`'s `ClientCredentialsConfig`/`ClientCredentialsClient`
  (`token()`/`token_for()`/`invalidate()`), `ClientSecretAuth::{Basic,Post}`, `audience`, and
  `https://` enforcement (plaintext is accepted only for loopback hosts when `allow_private_networks`
  is on). Tokens are cached
  per `(scope, audience)` with early refresh and single-flight; a 4xx is `Error::di` (no retry),
  `429`/5xx/timeout is a retryable `503`. Boundaries: the framework never injects
  `Authorization: Bearer` and never reads the secret from the environment — the caller takes the
  token and sets the header.
- **External PDP client (F4)** — new `webx::{AccessCheck, AccessDecision, IAuthorizationClient}`
  port and the `HttpAuthorizationClient` adapter (`AuthorizationHttpConfig`), registered with
  `HostBuilder::use_authorization_client`. The wire contract is one JSON object per check
  (`subject`, `tenant_id`, `permission`, `resource`, `context`) answered by
  `{"decision":"allow"|"deny"}`; non-2xx, malformed or timed-out answers are a `503` fail-closed.
  Boundaries: only `Allow` is cached (TTL 1–300 s, disabled by default); no route is wired to the
  PDP automatically; the framework defines no permission model or roles.
- **Buffered outbound responses for tests** — new `OutboundResponse::from_bytes(status, headers,
  body)`, `ResponseStream::from_bytes` and `webx_client::testing::ok_response(body)`, so a fake
  `IHttpClient` can return a real status/body instead of only a transport error. Boundaries: a
  buffered body is delivered as one chunk with no inter-frame `read_timeout`, but `collect(limit)`
  keeps the same size limit and `BodyTooLarge` error as the network path.
- **Security hardening (F1–F4 audit)** — issuer-to-key binding is atomic
  (`IJwtKeyResolver::resolve_bound`): a key resolved from one `Jwt.JwksSources` entry can only verify
  tokens whose `iss` is that entry's issuer, and no concurrent request can drop the binding.
  Multi-issuer trust now requires one JWKS per issuer: a shared `Jwt.Jwks`, or `HS256` together with
  more than one `Jwt.Issuers` entry, is a startup error. `Jwt.Signing.Issuer` stamps the host's own
  `iss` in multi-issuer deployments. `iss`/`aud`/`nbf` can no longer be injected through
  `TokenClaims::extra`. F3/F4 requests have an end-to-end deadline (execute + body + parse), F3's
  token cache is bounded (256 entries, FIFO), and `ISessionStore` declares
  `supports_refresh_family_revocation()` instead of `revoke_session_and_family` inferring the
  capability from a `501`.
  **Behavior change:** `iss`/`aud`/`nbf` can no longer be injected through `TokenClaims::extra`; a
  shared `Jwt.Jwks` with several `Jwt.Issuers`, or `HS256` with several issuers, is a startup error;
  duplicate `(kid, alg)` entries inside one JWKS document are rejected with `503`. Registered in
  `docs/design/compatibility.md` §3 item 8.

### 简体中文

**联邦认证与机器身份（F1–F4）。** 只增不减：没有删除公开 API，发布 crate 集合不变。判定、API
形状与"不做"清单的唯一权威是 `docs/design/federated-auth.md`；用法见每条对应的手册页。

- **非对称签发 + JWKS 发布（F1）** — 新增 `Jwt.Signing`（`Algorithm`/`KeyId`/`PrivateKeyFile`/
  `PublicKeyFile`）与 `Jwt.RetiredSigningKeys[]`；新增 `JwtKeySet`/`JwtSigningKey`、
  `JwtTokenIssuer::from_key_set`、`JwkSet::to_json`、`Jwk::from_public_key_pem`、
  `StaticKeyResolver::with_jwk`。host 启动期加载密钥集，注册 `Arc<JwtKeySet>` 与非对称
  `ITokenIssuer`，JWKS 端点只是 `keys.jwks().to_json()`。边界：启动 fail-closed（签名算法不在
  `Jwt.Algorithms`、`kid` 空白或重复、密钥文件不可读或权限非 `0600`、RSA < 2048、EC 非 P-256、
  公私钥不匹配、签后验自检失败）；轮换是滚动部署，不是运行期热轮换；未配置 `Jwt.Signing` 时
  HS256 路径完全不变。
- **多 issuer / 多 audience / scope（F2）** — 新增 `Jwt.Issuers`、`Jwt.Audiences`、
  `Jwt.JwksSources[{Issuer,Url,…}]`、`Jwt.RequireScope`、`Jwt.ScopeAsPermissions`、
  `Jwt.ScopeClaim`、`Jwt.ScopeSeparator`，以及 `IdentityUser::client_id`（取 `client_id`，缺失回退
  `azp`）。scope claim 两种线上形式都解析（字符串/数组）；`RequireScope = true` 且没有任何 scope →
  403，`ScopeAsPermissions = true` 才把 scope 并入 `permissions()`（去重保序）——两个开关互相独立、
  默认都是 `false`。边界：`Issuer`/`Issuers`、`Audience`/`Audiences`、`Jwks`/`JwksSources` 三对互斥；
  多源按声明顺序解析，同一 `kid` 命中多个来源是 503，绝不猜归属；不建角色、组织或权限目录。
- **OAuth 2.0 client credentials（F3）** — 新增端口 `webx::IClientCredentials`（`ServiceToken`）与
  `rust-webx-oauth2` 的 `ClientCredentialsConfig`/`ClientCredentialsClient`
  （`token()`/`token_for()`/`invalidate()`）、`ClientSecretAuth::{Basic,Post}`、`audience`，以及
  `https://` 强制（只有开启 `allow_private_networks` 且目标是回环地址时才接受明文 http）。按
  `(scope, audience)` 缓存 + 提前刷新 +
  并发单飞；4xx → `Error::di`（不重试），429/5xx/超时 → 可重试 503。边界：框架不自动注入
  `Authorization: Bearer`，也不从环境变量读 secret——调用方取 token 后自行加头。
- **外部 PDP 客户端（F4）** — 新增端口 `webx::{AccessCheck, AccessDecision, IAuthorizationClient}`
  与 HTTP 适配器 `HttpAuthorizationClient`（`AuthorizationHttpConfig`），用
  `HostBuilder::use_authorization_client` 装配。线上契约是一条检查一个 JSON 对象
  （`subject`/`tenant_id`/`permission`/`resource`/`context`），回
  `{"decision":"allow"|"deny"}`；非 2xx、畸形或超时一律 503 fail-closed。边界：只缓存 `Allow`
  （TTL 1–300 秒，默认关闭）；框架不会自动给路由挂 PDP；不定义权限模型与角色。
- **测试可伪造出站响应** — 新增 `OutboundResponse::from_bytes(status, headers, body)`、
  `ResponseStream::from_bytes` 与 `webx_client::testing::ok_response(body)`，fake `IHttpClient`
  可以返回真实状态码与响应体，而不再只能返回传输错误。边界：缓冲流把 body 作为一个 chunk 交付、
  没有帧间 `read_timeout`，但 `collect(limit)` 保留与网络路径相同的大小上限与 `BodyTooLarge`。
- **安全硬化（F1–F4 复核）** — 来源绑定原子化：`IJwtKeyResolver::resolve_bound` 把"验签用的 key"
  与"发布它的 `Jwt.JwksSources` issuer"一起返回，token 的 `iss` 必须等于该 issuer，并发也不能让
  绑定被跳过。多 issuer 信任要求"每 issuer 一份 JWKS"：共享 `Jwt.Jwks`，或 `HS256` 配多个
  `Jwt.Issuers`，都是启动失败。多 issuer 部署下用 `Jwt.Signing.Issuer` 盖本机 `iss`。
  `iss`/`aud`/`nbf` 不能再经 `TokenClaims::extra` 注入。F3/F4 的请求有端到端 deadline
  （execute + 读 body + 解析），F3 token 缓存有界（256 条，FIFO），`ISessionStore` 以
  `supports_refresh_family_revocation()` 显式声明能力，`revoke_session_and_family` 不再用 `501`
  猜测能力。
  **行为变更：** `iss`/`aud`/`nbf` 不能再经 `TokenClaims::extra` 注入；共享 `Jwt.Jwks` 配多个
  `Jwt.Issuers`、或 `HS256` 配多个 issuer，都是启动失败；同一 JWKS 文档内重复 `(kid, alg)` 以
  `503` 拒绝。登记见 `docs/design/compatibility.md` §3 第 8 条。

## [2.9.3] — 2026-11-26 — 已知边界收口补丁

> 边界台账（唯一权威）：[docs/design/known-boundaries.md](docs/design/known-boundaries.md)

### English

**Boundary-closure patch.** No public API is removed and the published crate set is unchanged
(30 `rust-webx` crates at 2.9.3); `cargo-semver-checks` against v2.9.2 reports additions only
(`RedisRealtimeEventStore::with_max_age`, `validate_reserved_event_handlers`). The patch closes
the silent-failure boundaries recorded in the ledger and includes the documented behavior
changes below; migration notes are in `docs/design/compatibility.md` §3/§7 and
`docs/design/known-boundaries.md` C4.

- **Redis event transport** — `RedisEventsOptions::start_id` now defaults to `"0"`: a newly created
  consumer group replays the retained stream history, so an event published after the process
  starts but before the group exists is no longer silently skipped. Handlers are at-least-once and
  must be idempotent; set `start_id = "$"` explicitly to keep "new messages only". `add_redis` now
  validates the local Redis/event configuration in a hosted service **before the host accepts
  requests** (URL parse, stream/group/start-id; no network I/O), so a configuration that cannot work
  fails startup instead of looping in the background consumer. Values 2.9.2 silently clamped
  (`max_len`, `read_count`, `block_ms`, `claim_idle_ms`, `max_deliveries`) stay accepted and log a
  warning, so an upgrade does not turn a running deployment into a boot failure.
- **Redis realtime store `max_age`** — additive `RedisRealtimeEventStore::with_max_age(Duration)`:
  `resume` applies a logical replay window (`now - created_at > max_age` is dropped and reported as
  `truncated`), while physical memory remains bounded by `max_events` (`XTRIM MAXLEN ~`). There is no
  framework PG realtime implementation; applications that need durable time-based retention
  implement `IRealtimeEventStore`. Count retention is still the only physical retention.
- **Redis presence** — the ZSET member is now a stable identity `[user_id, connection_id, node_id]`
  and the member payload (including `joined_at`) lives in a per-scope HASH; join/leave/touch/purge
  run as atomic Lua scripts. Mutations address that exact triple (the join stamp is not part of the
  identity), the capacity check cannot overshoot, and expiry clears both keys. The host's node id is
  per-process, so a restart leaves the old entry to expire by TTL rather than addressing it again.
  2.9.2's JSON-member data stays readable and converges within one TTL; during a mixed-version
  window the new nodes are authoritative (`docs/design/known-boundaries.md` C4-02).
- **Reserved realtime fan-out events** — host construction now fails closed when an application
  `#[handler]` subscribes to `RealtimeFanoutEvent`/`RealtimeUserFanoutEvent`; previously the
  inventory registration could replace the framework DI bridge and silently stop cross-node fan-out.
- **Redis consumer robustness** — entries with an unreadable event/payload are acknowledged by their
  raw id (no PEL poisoning); an unparseable `XPENDING` reply is a visible transport error instead of
  being treated as "0 deliveries"; malformed subscription/member/event key components now fail with
  a typed validation error. Presence heartbeats refresh owned members in bounded-concurrency chunks.
- **`PresenceMember::key()`** — the rendered identity is now length-prefixed so an id containing the
  delimiter cannot collide with a different `(user, connection, node)` triple.
- **Realtime boundary guards/tests** — the new behavior is covered by the `realtime_max_age`,
  `presence_identity`, `validation` and `reserved_event_handler_test` suites, plus the Redis broker
  integration tests; the authoritative inventory (with alternatives for the `C2` adapter gaps) is
  `docs/design/known-boundaries.md`.

### 简体中文

**已知边界收口补丁。** 不删除公开 API，发布 crate 数量仍为 30 个（统一 2.9.3）；
`cargo-semver-checks` 对 v2.9.2 只应报告新增项（`RedisRealtimeEventStore::with_max_age`、
`validate_reserved_event_handlers`）。本补丁闭合台账里会“静默丢/静默错”的边界，并含下列
已登记的行为变更（迁移说明见下）。升级注意：`docs/design/compatibility.md` §3/§7 与
`docs/design/known-boundaries.md` C4。

- **Redis 事件传输**：`RedisEventsOptions::start_id` 默认改为 `"0"`（新消费组重放保留历史，避免
  组创建前发布的事件被静默跳过；handler 需幂等；显式设 `"$"` 可保持只看新消息）。`add_redis`
  现在在 host 启动期（接受请求前）由 hosted service 校验本地配置（URL 解析、stream/group/
  start_id），**无法工作的配置**启动失败，而不是在后台重连循环里静默重试；2.9.2 会 clamp 的
  数值（`max_len`/`read_count`/`block_ms`/`claim_idle_ms`/`max_deliveries`）保持可用并告警，
  避免升级把运行中的配置变成启动失败。
- **Redis 续传 `max_age`**：新增 `RedisRealtimeEventStore::with_max_age(Duration)` 逻辑回放窗口
  （过期事件在 `resume` 被过滤并置 `truncated`），物理内存仍由 `max_events`（`XTRIM MAXLEN ~`）
  封顶；框架不提供 PG 实现，需要持久/墙钟级时间保留时实现 `IRealtimeEventStore`。
- **Redis presence**：ZSET member 改为稳定身份 `[user_id, connection_id, node_id]`，成员载荷
  （含 `joined_at`）存 per-scope HASH；join/leave/touch/purge 原子 Lua。变更按该三元组精确寻址
  （join 时间戳不是身份的一部分），容量检查不越界，过期同时清理两个 key；host 的 node_id 是
  每进程生成，进程重启后旧条目按 TTL 过期而非被重新寻址。2.9.2 的 JSON member 可读，≤1 个 TTL
  收敛；混布期以新节点为准（`docs/design/known-boundaries.md` C4-02）。
- **保留实时扇出事件**：应用对 `RealtimeFanoutEvent`/`RealtimeUserFanoutEvent` 写 `#[handler]`
  时 host 构建失败（此前 inventory 注册可能替换框架 DI 桥接、静默停止跨节点扇出）。
- **Redis 消费者健壮性**：坏 entry 按 raw id XACK（不再毒化 PEL）；`XPENDING` 解析失败是可见
  传输错误（不再当 0 次投递）；非法 subscription/member/event key 组件是 typed 校验错误；
  presence 心跳按有界并发批量续期。
- **`PresenceMember::key()`**：渲染身份改为长度前缀，包含分隔符的 id 不会再与另一个
  `(user, connection, node)` 三元组碰撞。
- **验收与台账**：上述行为由 `realtime_max_age`、`presence_identity`、`validation`、
  `reserved_event_handler_test` 与真实 broker 集成测试覆盖；`C2` 适配器缺口与替代路径见
  `docs/design/known-boundaries.md`。


## [2.9.2] — 2026-11-25 — IM 实时硬化（加性补丁）

> 设计权威：[docs/design/im-hardening.md](docs/design/im-hardening.md)

### English

**Additive patch (maintainer decision).** Fills the five production gaps identified by the 2.9.1
IM/audio-video capability review. No API is removed, no default behavior changes and nothing
requires migration; `cargo-semver-checks` should report additions only. The 2.9 line ships the
follow-up hardening as patches, so the release is versioned 2.9.2 even though the changes are
additive.

#### Added

- **Event delivery classes** — `EventDelivery::{Competing, Broadcast}` on `IEventRequest::delivery()`;
  `IEventPublisher::broadcast` (default fails closed); `IMediator::publish` routes by delivery class.
  Framework events `RealtimeFanoutEvent` and the new `RealtimeUserFanoutEvent` are broadcast-class.
  Redis uses a Pub/Sub channel, NATS a dedicated broadcast subject and RabbitMQ a fanout exchange;
  Kafka declares broadcast unsupported instead of silently fanning out to one node.
- **Shared realtime state** — `RedisRealtimeEventStore` (global monotonic cursor over Redis Streams)
  and the `IOnlinePresence` port with in-memory/Redis implementations plus a host bridge
  (`HostBuilder::use_online_presence`) that maps presence transitions to online scopes and refreshes
  member TTLs with a heartbeat.
- **Mobile push** — `IPushSender` port (`PushMessage`/`PushOutcome`), `HostBuilder::use_push`,
  `InMemoryPushSender`, and the `rust-webx-apns` / `rust-webx-fcm` adapter crates
  (provider verdicts map to `Accepted`/`TokenInvalid`/`Retryable`, transport errors stay 5xx).
- **Session revocation on live connections** — `WebSocketLimits::with_session_revalidation`,
  `CloseReason::SessionRevoked` (close `1008`) and
  `close_user_connections`; the host reuses the JWT session store and the cookie session repository.
- **Browser realtime auth recipe** — imbit demonstrates `SessionCookieScheme` + CSRF + a WebSocket
  Origin allowlist end to end, including logout-triggered session close; the WebSocket handbook gains
  the browser/Cookie/Origin/revocation sections.
- **Redis transport hardening** — the event consumer now uses a dedicated blocking-read connection
  (a 5s `XREADGROUP BLOCK` no longer stalls cache/publish/health commands or trips the 5s command
  timeout), the consumer is registered in DI so dead-letter replay has an entry point, and the
  realtime store resumes/appends through atomic Lua scripts with a self-healing sequence and
  count-retention only. `RealtimeFanoutEvent` is now broadcast-class: a mixed 2.9.1/2.9.2 rollout
  loses cross-node room/user fan-out until every message node runs 2.9.2 — upgrade all nodes together
  or pause fan-out during the rollout.

- **Publish surface** — 30 crates: adds `rust-webx-apns` and `rust-webx-fcm` (the `crates/push` group), both covered by the publish-order and crate-layout gates.

#### 简体中文

**加性补丁（维护者决定）。** 填平 2.9.1 IM/音视频能力评估列出的 5 个生产级缺口；不删除任何 API、
不改变既有默认行为、不需要迁移，`cargo-semver-checks` 应只报告新增项。2.9 线以补丁交付硬化，
因此版本号取 2.9.2。

- **事件投递类**：`EventDelivery::{Competing, Broadcast}`、`IEventPublisher::broadcast`（默认
  fail-closed）、`IMediator::publish` 按投递类分派；`RealtimeFanoutEvent` 与新增
  `RealtimeUserFanoutEvent` 为广播类；Redis 走 Pub/Sub、NATS 走独立广播 subject、RabbitMQ 走
  fanout exchange，Kafka 明确登记不支持而不是静默单节点。
- **共享实时状态**：`RedisRealtimeEventStore`（Redis Streams 上的全局单调游标）与
  `IOnlinePresence` 端口（内存/Redis 实现）+ 宿主桥接 `HostBuilder::use_online_presence`
  （presence 转移映射到在线 scope，后台心跳续期 TTL）。
- **移动推送**：`IPushSender` 端口（`PushMessage`/`PushOutcome`）、`HostBuilder::use_push`、
  `InMemoryPushSender`，以及 `rust-webx-apns` / `rust-webx-fcm` 适配器 crate。
- **会话吊销联动长连接**：`WebSocketLimits::with_session_revalidation`、
  `CloseReason::SessionRevoked`（close `1008`）与 `close_user_connections`；JWT 走
  `ISessionStore`、Cookie 走 `ISessionRepository`。
- **浏览器接入配方**：imbit 端到端演示 `SessionCookieScheme` + CSRF + WS Origin 白名单，包含
  登出即关闭会话；WebSocket 手册新增浏览器/Cookie/Origin/吊销章节。
- **Redis 传输加固**：事件消费者改用独立阻塞读连接（5s 的 `XREADGROUP BLOCK` 不再阻塞缓存/发布/
  健康检查命令，也不会撞上 5s 命令超时），消费者注册进 DI 使死信 replay 有入口；共享续传日志的
  append/resume 改为原子 Lua 脚本，sequence 可自愈，且只支持条数保留。`RealtimeFanoutEvent` 现为
  广播投递类：2.9.1/2.9.2 混合滚动升级期间跨节点房间/用户扇出会不完整，必须全量升级或暂停扇出。

- **发布面**：30 个 crate，新增 `rust-webx-apns` / `rust-webx-fcm`（`crates/push` 组），已同步 publish-order 与 crate-layout 门禁。

## [2.9.1] — 2026-11-25 — 破坏性补丁版（semver 例外）：契约迁移 + 下游反馈修复

> **English** · **简体中文** · 迁移指南：[docs/rust-webx/16-migration/upgrade-to-2.9.1.md](docs/rust-webx/16-migration/upgrade-to-2.9.1.md)

### English

**Breaking patch release (semver exception).** The whole planned 3.0 contract migration ships in
this 2.9.1 patch; there is no separate 3.0 release. Pagination, cursor and business-envelope
contracts now come from the shared `rust-core` crate instead of `rust-webx-core`, `Error` becomes
`rust_core::AppError`, and the root workspace drops `rust-ef`. The framework publishes **contracts
and behavior only**: the EF-backed adapters are unpublished reference implementations under
`examples/adapters/`, `webx_ef` is deleted, and the outbox is split into a framework crate
(`rust-webx-outbox`) plus an EF store adapter. The same release carries the API-convergence batches,
the composition-root verb convergence, the removal of the 2.x compatibility layers, the E2
nested-request work, and the downstream-feedback fixes and hardening reported by RXStudio against
2.9.0 (downstream repository
`docs/design/upstream-framework-gaps.md`), plus the notification-port
rename from the earlier 2.9.1 draft. The downstream blockers are fixed here too: authorizers can
finally read `RequestContext::identity()` on the HTTP path, refresh-token reuse reports the family
that must be revoked, MFA recovery codes return the matched hash for a database CAS, secret
resolution maps to typed errors, and the rate limiter can express a `(tenant, user)` budget on a
templated route. A patch version cannot express these removals, so this entry
is the semver-exception record; the migration guide lists the source changes per contract.

#### Breaking — contract migration

##### Error = `rust_core::AppError` (second batch)

`webx_core::Error` is now `pub type Error = rust_core::AppError`; the 2.9 enum is deleted. The
`ProblemDetails ↔ AppError` bridge preserves the pre-built problem wire shape, and the default
writer renders every error through it.

- **Constructors are snake_case**: `Validation` → `validation`, `Internal` → `internal`,
  `Status` → `status`, `Http` → `bad_request`, `Routing` → `route_not_found`,
  `Serialization` → `invalid_json`, `ResponseSerialization` → `response_serialization`,
  `TooManyRequests { .. }` → `too_many_requests(secs, detail)`, `ConflictRetryable` →
  `conflict_retryable`, `Message` → `internal`.
- **Pattern matches become accessors**: use `err.kind()`, `err.code()`, `err.status_code()`,
  `err.public_detail()`, `err.operator()`, `err.fields()`, `err.extensions()`. An old
  `Error::Problem(problem)` construction becomes `problem.into()`.
- **`Display` changed**: it prints the operator detail, else the client detail, else the code; the
  old `"HTTP error: "` / `"DI error: "` prefixes are gone. Client output must keep using
  `public_detail()`/the status title, never `Display`.
- **`Result` / `ActionResult`** still exist as `rust_core::Result` aliases; `RdiError` and
  `EFError` convert at their own boundary (`From` impls in rust-dix 1.1 / rust-ef 2.9.1).
- **`x-webx-*` extensions are reserved**: custom `IErrorResponseWriter` implementations must use
  `webx_core::problem::extensions_for_wire`; the default writer writes `Retry-After` from
  `retry_after_of`.
- **Verification**: the full workspace test suite (`cargo test --workspace`) and
  `cargo clippy --workspace --all-targets -- -D warnings` pass in this release.

##### `ProblemDetails ↔ AppError` bridge

- **`ProblemDetails ↔ AppError` bridge** — `impl From<ProblemDetails> for rust_core::AppError` turns a
  pre-built problem into the shared carrier while storing `title`/`type`/`instance` in the reserved
  `x-webx-title` / `x-webx-type` / `x-webx-instance` extensions (verbatim mode);
  `ProblemDetails::from_app_error(&AppError, path, trace_id)` renders it back byte-for-byte
  (including an absent `type` and an unsanitized pre-built 5xx detail), or derives the title/type
  and sanitizes 5xx in the normal mode. `extensions_for_wire` filters the reserved keys and
  `retry_after_of` reads a typed 429 value; five wire-equivalence tests cover validation, 418, 500,
  derived 500 and 429. This is the prerequisite for the `Error = AppError` alias.

##### Pagination, keyset and business-envelope contracts

The pagination, cursor and business-envelope contracts now come from the shared **`rust-core`**
crate instead of `rust-webx-core`. The 2.9.x definitions are deleted; the historical
`webx_core::pagination` / `::keyset` / `::operation` module paths keep working as re-exports.

- **`PagedRequest` is the plain request contract**: fields `page` / `page_size` only; `new`,
  `from_parts`, `clamped`, `Default` and serde field defaults are gone. Defaults and range
  validation move to the binding layer (migration: use `#[serde(default = "..")]` +
  `#[validate(range(..))]`; out-of-range is `400`, not a silent clamp). `offset()` now returns
  `u64`; `limit()` returns `page_size`.
- **`PagedResult<T>` is the flat operation envelope**
  `{success,status,message,items,total}` (composed from `OperationResult<()>`; Rust has no
  inheritance). `PagedResult::new(items, total)` takes two arguments; `from_request` and the
  `page`/`page_size`/`total_pages` echo are removed. The page part still has no request echo;
  clients compute `total_pages = ceil(total / page_size)`.
- **`KeysetRequest` / `Cursor` / `CursorPage` / `CursorError` and `OperationResult<T>`** are
  re-exports from `rust-core`; their shapes are unchanged in this release (the keyset constructors
  and the `OperationResult` method convergence are the A batch below).
- **New dependency**: `rust-core` (0.1) must be published before `rust-webx` 2.9.1. `rust-webx`
  runtime crates still do not depend on `rust-ef`.

##### API convergence (A)

- **`OperationResult` constructors converged**: `ok`, `ok_with_status` and `success_with_status`
  are removed. Build a payload result with
  `OperationResult::success("created").with_status(7).with_result(value)`; the payload-less form is
  `OperationResult::success("deleted")`, and `failed(status, message)` is unchanged. The redundant
  constructors were only aliases of the `with_*` builders; `operation_contract` 6 tests and
  `operation_result_test` 3 tests cover the replacement.
- **`use_session_store_cached` removed**: wrap explicitly with
  `use_session_store(Arc::new(CachedSessionStore::new(store, ttl)))`. The cache is still a public
  decorator; there is no second registration entry.
- **`use_h3_alt_svc` removed**: `use_alt_svc("h3=\":443\"; ma=86400")` is the single entry (the raw
  value also covers non-H3 alt services). `AltSvcMiddleware::h3(port)` remains available when
  assembling the pipeline by hand.
- **Localization and memory cache have one entry each**: `add_localization()` / `_with(options)` are
  replaced by `use_localization(LocalizationOptions)`; `add_memory_cache()` / `_with(max_entries)` are
  replaced by `add_memory_cache(CacheOptions)` (`CacheOptions::default()` or
  `CacheOptions::default().max_entries(n)`). `max_entries(0)` is rejected at registration.

##### API convergence (B: registration specs)

- **`HealthCheckSpec` is the single health-check registration value**: `add_health_check(spec)` takes
  `HealthCheckSpec::sync(name, closure)` or `HealthCheckSpec::async_check(probe)` with an optional
  `.timeout(d)`. `add_health_check(name, closure)`, `add_health_check_async` and
  `add_health_check_async_with_timeout` are removed; the default async timeout remains
  `DEFAULT_HEALTH_CHECK_TIMEOUT`. Caches/queues/payment adapters migrated to the spec.
- The registry keeps `register`/`register_async` as the low-level primitives; host registration goes
  through the spec.
- **`MiddlewareSpec` is public and `use_middleware(spec)` is the single middleware entry**:
  `MiddlewareSpec::new::<M>()` uses `M::default()` in `AfterAuth`;
  `MiddlewareSpec::factory(|| Arc::new(M::new(..)) as Arc<dyn IMiddleware>).at(slot)` covers
  constructor parameters and explicit slots. `use_middleware::<M>()`, `use_middleware_at`,
  `use_middleware_with` and `use_middleware_with_at` are removed; the workspace call sites are
  migrated.
- **`BackgroundServiceSpec` is the single background-worker registration value**:
  `add_background_service(BackgroundServiceSpec::new::<B>())` for a `Default` worker, or
  `BackgroundServiceSpec::with_factory(|resolver| Arc::new(B::new(..))).enabled(flag)` for
  constructor/DI and conditional registration. `add_background_service_with` and
  `_with_if` are removed; adapters/starters migrated. `BackgroundServiceSpec` and
  `HostedServiceSpec` are also re-exported at the umbrella root (`webx::`), so a registration needs
  no module path.
- **`HostedServiceSpec` is the single hosted-service registration value**:
  `add_hosted_service(HostedServiceSpec::new::<T>())`, or
  `HostedServiceSpec::with_factory(..).ordered(n).enabled(flag)` for factory construction,
  start/stop order and conditional registration. `add_hosted_service_with`,
  `_ordered`, `_with_ordered`, `_if` and `_with_if` are removed; tests migrated.
- **Authentication enablement uses `use_authentication()`** (was `add_authentication()`): enabling
  JWT is a `use_*` action, while `add_authentication_scheme` still stacks an explicit scheme.
  `use_auth_scheme_for` keeps its per-prefix selection role. All workspace/docs call sites renamed.
- **`add_options` is the single options registration entry**: it registers `Arc<T>`,
  `Arc<OptionsMonitor<T>>` and `Arc<dyn IOptionsMonitor<T>>` from the same bound section;
  `add_options_monitor` is removed (the concrete monitor is already registered, and
  `watch_options_file` publishes reloads into it). `use_options(value)` stays the entry for a
  pre-constructed instance.
- **Binding spelling stays one mechanism**: field-level `#[fromquery]` is the default query binding;
  `#[request(queryall)]` is only a struct-level switch that makes unmarked fields bind from the query
  string on write methods. It does not create a second binding model.

##### Nested request models (E2)

- **`#[fromquery(nested)] field: RequestModel`** binds a field through its own
  `RequestModel::bind_inline`. `Option<Nested>`, collections and body nesting are rejected at
  compile time; validation belongs on the nested model.
- **`impl RequestModel for PagedRequest`** lives in webx-core (the trait's crate): absent
  `page`/`page_size` use the shared defaults, `page < 1` / `page_size` outside `1..=100` are `400`
  field errors, and `page`/`page_size` are documented in OpenAPI.
- **Nested errors aggregate**: `Binder::nested` folds a nested `400` into the same `errors` map as
  the outer fields; a 401/403/5xx nested failure is kept as a fatal error that wins when the binder
  is consumed. `RequestParamEntry::params` is now `fn() -> &'static [ParamMeta]` so the derive can
  splice nested metadata through a `OnceLock` (OpenAPI A2); the hand-written fixtures use closures.
- **E2 acceptance**: `binding_test` 27 passed (nested bind/defaults/out-of-range/unparsable + OpenAPI
  meta splice); OpenAPI `spec_test` 13 passed.

##### Downstream-feedback removals and breaking additions

- **`use_email_sender` / `use_sms_sender` are removed.** Rename the call site to `use_email` /
  `use_sms`; there is no forwarding shim and no `#[deprecated]` marker. `cargo-semver-checks`
  reports the removal through the documented `rust-webx-host` exception in
  [compatibility.md](docs/design/compatibility.md) §3, and the rename is recorded in
  [deprecations.md](docs/design/deprecations.md).
- **`EmailMessage` gains three public fields** (`from`, `reply_to`, `headers`): only
  struct-literal construction breaks. Build with `EmailMessage::new(..)` plus the `with_*`
  builders, as documented in [compatibility.md](docs/design/compatibility.md) §3.
- **Typed `429`/`409` on the shared carrier**: `Error::too_many_requests(retry_after_secs, detail)`
  and `Error::conflict_retryable(detail)` are part of `Error` (= `rust_core::AppError`), whose
  `ErrorKind` is `#[non_exhaustive]`; a downstream `match` needs a wildcard arm and the 2.9 enum
  arms are replaced by the accessors above. `Error::status(429, ..)` and `Error::status(409, ..)`
  keep their previous status/code/retryable behavior; the semver exception is scoped to
  `rust-webx-core` in its `Cargo.toml` and registered in
  [compatibility.md](docs/design/compatibility.md) §3.
- **`RateLimitRoute` gains `Pattern(String)` and `RateLimitSubject` gains
  `Composite(&'static [RateLimitSubject])`**: exhaustive matches need a wildcard arm. Existing
  `Exact`/`Prefix`/`Any` and `Ip`/`User`/`Tenant`/`ApiKey` behavior is unchanged; the same
  `rust-webx-core` semver exception and compatibility entry cover these additions.

##### Migration (2.9.x → 2.9.1)

| 2.9.x | 2.9.1 |
|---|---|
| `PagedRequest::from_parts(page, size)` | `PagedRequest { page, page_size }` with binding defaults/validation |
| `PagedResult::from_request(items, total, &req)` | `PagedResult::new(items, total)` (or `to_page` in rust-ef) |
| `result.page` / `result.page_size` / `result.total_pages` | request fields / `ceil(total / page_size)` on the client |
| `#[serde(default)]` requires `Deserialize` | `serde` is a `WebxRequestMeta` helper attribute (2.9.1+) |
| `HostBuilder::use_email_sender` / `use_sms_sender` | `HostBuilder::use_email` / `use_sms` |
| `HostBuilder::add_options_monitor::<T>("Section")` | `HostBuilder::add_options::<T>("Section")` (already registers the monitor) |

#### Added — downstream feedback

Downstream-feedback release: the fixes and additive APIs reported by RXStudio against 2.9.0
(downstream repository `docs/design/upstream-framework-gaps.md`).

- **Transient driver errors are classified as a retryable `503`.** The `From<EFError> for AppError`
  boundary (rust-ef 2.9.1; `webx_ef` no longer maps errors) classifies `EFError::Database` by its
  structured diagnostics: `SQLSTATE` class `08`/`40`/`57P0*`, SQLite
  `busy`/`locked` (extended result codes `5`/`6`, including `261`/`517`/`262`) and MySQL
  `1205`/`1213` now produce the same `503` + fixed retryable detail as `EFError::Connection`.
  Providers report these conditions as `Database` (only unique violations are promoted), so before
  this release a SQLite busy or a PostgreSQL deadlock reached the client as a non-retryable `500`.
  Applications no longer need a local pre-check for `code == 5/6` or `"database is locked"`.
- **`impl From<rust_dix::RdiError> for webx::Error`.** A failed runtime resolution now converts to
  `Error::Di` (500, `public_detail()` is `None`, the operator log keeps the container message), so
  `?` works in any function returning `webx::Error` and applications no longer need a local
  `map_di_error` helper.
- **`CursorPage::from_entities`** — build a keyset page from up to `page_size + 1` domain
  **entities** and map only the kept rows to the response items. The cursor is computed from the
  last kept entity through `sort_key`, so the entity type no longer needs `Serialize` and the
  response item does not need to expose the raw sort values; the probe row is dropped before
  `map` runs.
- **`CursorPage::map_items`** — transform the kept items while preserving `cursor` and `has_more`.
  Rebuilding a page by hand (`CursorPage::new(mapped, page.cursor)`) recomputes `has_more` from
  `cursor.is_some()`; this helper keeps the page envelope intact.
- **The request context now covers authorization.** `StubEndpoint`, `DirectRouteTarget` and
  `RequestEndpoint` establish `RequestContext::run_with_trace` **before** the authorization guard,
  so an `IDynamicAuthorizer` can read `RequestContext::identity()` (and `trace_id()`) exactly like
  the handler does. The handler/endpoint macros reuse the same `Arc<IdentityUser>`/trace id
  instead of allocating a second copy. Before this release the endpoint's authorization guard ran
  **outside** any request scope (only the later handler dispatch had one), so an authorizer read
  `None` and every authenticated dynamic authorization failed as a 401.
- **`IAdvisoryLock::acquire_with_timeout(key, ttl, wait)`** — the framework-owned waiting policy
  for advisory locks: one immediate attempt, then 10 ms/doubling/200 ms-capped backoff until
  `wait`; returns `Ok(None)` on contention, propagates backend errors unchanged, and treats
  `wait == Duration::ZERO` as one attempt. Business code no longer needs its own retry loop.
- **Rate-limit route templates, composite subjects and a token-bucket constructor** —
  `RateLimitRoute::pattern("/api/tenants/{id}/invitations")` matches one route shape without
  widening to a prefix, `RateLimitSubject::Composite(&[Tenant, User])` budgets the combination
  (each leaf keeps the anonymous-IP fallback, nested composites are flattened), and
  `webx_host::rate_limit::token_bucket(route, subject, rps, burst)` builds a rule over the same
  sharded `InMemoryRateLimiter` as the configuration path (re-exported as `webx::token_bucket`).
- **`EmailMessage` sender fields** — `from`, `reply_to` and `headers` (with `with_from`,
  `with_reply_to`, `with_header`) let a multi-tenant/branded sender choose the envelope instead of
  hiding it in the adapter; `validate()` now checks all addresses and rejects CRLF/control
  characters in header names and values (header-injection defense).
- **Typed `429`/`409` constructors** — `Error::too_many_requests(retry_after_secs, detail)` and
  `Error::conflict_retryable(detail)`. The engine's default problem writer emits `Retry-After`
  for the typed 429 exactly once; a bare `Error::status(429, ..)` keeps its previous behavior.
- **`impl From<SecretError> for Error`** — `NotFound` becomes a hidden 500 (a missing secret is a
  deployment defect; the name goes to the operator log only) and `Unavailable` a retryable 503;
  handlers can use `?` instead of a local `map_protector_error`. `AesGcmSecretProtector::from_env_names`
  is the synchronous composition-root entry for `build_host(config)` (async/KMS paths keep using
  `from_secret_store`).
- **`RotateOutcome`** — `RefreshTokenService::rotate_outcome` returns
  `Rotated(IssuedRefreshToken)` / `Reused { family_id }` / `Expired` / `Revoked` / `Invalid`;
  reuse still revokes the family before returning, and the family id lets the caller revoke the
  paired session row instead of leaving the leaked access token valid until expiry. `rotate`
  keeps its 401 behavior.
- **MFA recovery codes return the matched record** — `RecoveryCodeSet::find` and
  `consume_matched` expose the matched `RecoveryCodeRecord` (including its hash) so a database
  adapter can run one `WHERE code_hash = ? AND used IS NULL` CAS instead of hashing twice;
  `verify_and_consume` is unchanged. `TotpSecret::generate` now uses the OS CSPRNG
  (`getrandom`, 160 bits) instead of two UUIDs.
- **`serde` is a `WebxRequestMeta` helper attribute** — a request struct no longer needs a separate
  `#[derive(Deserialize)]` just to use `#[serde(default)]` / `rename` / `alias`; the query binder
  honors the default when every source is absent. This is the binding prerequisite for the 2.9.1
  `PagedRequest` defaults (the `from_parts` normalization can then move into binding: absent
  `page_size` → default, out-of-range → `400`).
- **`webx_auth_ef::register_refresh_token_model(ctx)`** — explicit, idempotent registration of the
  refresh-token entity, shaped like `register_idempotency_model`. It matters for **keyed** contexts
  (a keyed model only discovers `#[context("key")]` entities) and for model-based DDL
  (`bootstrap` / diff); a default context already discovers the entity through `inventory`, and
  `migrate(dir)` reads SQL files and does not use the model.

#### Changed

- `HostBuilder::use_email_sender` → **`HostBuilder::use_email`**,
  `HostBuilder::use_sms_sender` → **`HostBuilder::use_sms`**. Same parameter types, same DI
  registration, same "no adapter registered by default" contract. Capture-sender rustdoc,
  `notifications_test` and the extensibility guide (`13-extensibility/third-party-integration.md`)
  use the new names.

#### Hardening

- **WebSocket**: each outbound frame now has a write deadline (`WebSocketLimits::with_write_timeout`,
  default 10 s; `None` waits forever), so a peer that stops reading cannot pin a writer task and
  its queue for the process lifetime. Browser sessions can be restricted to an Origin allowlist
  (`HostBuilder::use_websocket_origins` / `WebSocketLimits::with_origins`); an empty list keeps the
  previous unchecked behavior.
- **JWKS**: an unknown `kid` is unauthenticated input; refreshes triggered by it are now spaced by
  `JwksResolver::with_min_refresh_interval` (default 5 s), so guesses cannot amplify into
  identity-provider fetches while the single-flight mutex serializes authentication.
- **CSRF**: `IAuthenticationScheme::session_cookie_name` exposes the cookie a scheme reads; the host
  refuses to start when it differs from `CsrfConfig::session_cookie_name` (a drifted name would make
  the CSRF middleware miss every request).
- **Startup validation**: CORS `"*"` combined with credentials is rejected in every mode, and an
  enabled `RateLimit` with zero burst or a non-positive rate is a startup error instead of a host
  that rejects/blocks every request.
- **Health**: a probe panic that poisons the registry mutex no longer pins readiness to `503`; the
  poisoned lock is recovered and real probe state is reported again.
- **Binding**: JSON media-type detection no longer lowercases a fresh `String` on every request.
- **Build**: router/pipeline benches moved to `rust-webx-engine` (the host bencher measured the 1.5
  compatibility embedder), and the `testing/load-probe` harness is registered.

#### Structure

- **No integration layer, no BOM.** The framework publishes **contracts and behavior only**. The
  EF-backed adapters (`*-ef`) are **unpublished reference implementations** under
  `examples/adapters/` (`publish = false`): copy one into your own crate, or implement the port
  yourself and run the port contract suite. There is no `rust-webx-stack`, no `integrations/`
  workspace and no version lockstep between the framework and any storage adapter.
- **`webx_ef` is deleted.** `map_ef_error`/`EfResultExt`/`DETAIL_*` are gone; persistence errors
  convert at the `rust-ef` boundary (`From<EFError> for AppError`), handlers use `?`. The durable
  idempotency store now lives in the unpublished `examples/adapters/idempotency/ef`
  (`rust-webx-idempotency-ef`) and is wired by implementing `IIdempotencyStore`.
- **Outbox split into framework + adapter.** New `rust-webx-outbox` framework crate (port
  `IOutbox`, `OutboxEntry`, `OutboxOptions`, `OutboxDispatcher`, `InMemoryOutbox`, `add_outbox` /
  `add_outbox_with`, and the reusable `IOutbox` contract suite) links **no** ORM. The rust-ef store
  (`register_outbox_model`, `OutboxDbContextExt::enqueue_outbox`, `add_outbox_ef`) is the
  unpublished adapter at `examples/adapters/outbox/ef`.
- **Root workspace is ef-free**: `cargo tree --workspace | rg rust-ef` is empty; `examples/adapters/`
  is a separate, unpublished workspace with its own lockfile and local `[patch.crates-io]`.
- **Composition root verbs converged.** `HostBuilder` keeps exactly the documented slots:
  `register` / `register_with_options` (DI graph), `configure(|app| app.options(..))` (`AppOptions`),
  `add_*` (stacking, order/slot sensitive), `use_*` (replace/enable one port; last call wins),
  `add_options` / `add_options_with` (typed config binding, the latter with a code-level override),
  `watch_options_file` (hot reload). `HostAppBuilder::use_options` renamed to `options`; the
  camelCase `useOptions` is deleted. The verb table lives in `docs/design/api-convergence.md`.
- **2.x compatibility layers removed**: `DeclaredRules` / `IDynamicAuthorizer::authorize_with_rules`,
  `ResourceAuthorization` / `IAuthorizationPolicy` / `resource_auth_middleware`, the legacy
  `RateLimit.TrustProxy` / `RateLimit.TrustedProxies` keys and `RateLimiter::with_trust_proxy`, and the
  `init_jwt_secret` / `jwt_secret()` globals. Use `authorize_with_declared_rules`,
  `#[authorize]`, `ClientInfo`, and `Jwt.SecretFile` / `register_with_options` respectively.
- **Endpoint catalog carries a stable identifier, a deterministic GUID and authorization flags.**
  The endpoint macro now records `request_id = concat!(module_path!(), "::", stringify!(Req))` with no
  extra developer attribute; `EndpointDescriptor` / `EndpointInfo` expose `id`, `guid`
  (RFC 4122 v5, SHA-1 over a fixed namespace + `id`), `dynamic`, `requires_auth` and
  `response_type`, plus `get_by_id` / `get_by_guid`. Use `guid` as a permission-table primary key;
  keep `(method, path)` as the natural/change-detection key.
- **Endpoint identity is validated at startup and mirrored into OpenAPI.**
  `EndpointCatalog::try_from_inventory()` (with `from_inventory()` kept as the historic alias) is now
  fallible: two routes that declare the same `request_id` return `Error::di` naming every duplicate
  `id` and its conflicting `METHOD /path` declarations — `HostBuilder::try_build()` reports it and
  `--doctor` lists it, with no panic and no ambiguous permission key. Every generated OpenAPI
  operation carries the additive extensions `x-webx-endpoint-id` (= `RouteEntry.request_id`) and
  `x-webx-endpoint-guid` (= the same v5 GUID as the catalog); `operationId` stays the human-facing
  camelCase request name, and `EndpointInfo` keeps serializing both `id` and `guid`
  (guid = external permission primary key, id = readable debugging key).
- **Struct-literal escape hatches closed**: the 13 public config sections are `#[non_exhaustive]`
  (build them through `Default` + config binding / `configure(|app| app.options(..))`), and
  `engine::Pipeline::stages` is private (assemble through `Pipeline::new`). Both prevent bypassing
  the validation and continuation-mode detection that the constructors perform.
- **Reference apps moved and rebuilt**: `examples/{docbit,dmbit,imbit}`, each an independent
  four-layer workspace (contracts → domain → handlers → host) with one operation per file, per-context
  mappers, identity only from `#[fromclaim]`, and framework-native pagination/errors/registration.
- **Publish surface**: 28 framework crates. `examples/adapters/*` are never published.

### 简体中文

**破坏性补丁版（semver 例外）**：原计划的 3.0 契约迁移整体并入本 2.9.1 补丁，不再有独立的 3.0。
分页/游标/业务信封契约改为来自共享 `rust-core` crate（2.9 定义已删除，历史模块路径保留为
re-export），`Error` 改为 `rust_core::AppError`，根 workspace 去 `rust-ef`。框架只发布**契约与行为**：
EF 落库适配改为 `examples/adapters/` 下的非发布参考实现，`webx_ef` 删除，outbox 拆为框架 crate
（`rust-webx-outbox`）+ EF 存储适配器。同一版本还包含 API 收敛批次、组合根动词收敛、删除 2.x 兼容层、
E2 嵌套请求模型，以及依据下游仓 `docs/design/upstream-framework-gaps.md` 对 2.9.0 的实测修复与硬化，
以及 2.9.1 草稿里的通知端口改名。
补丁版本无法表达这些移除，因此本条目即 semver 例外登记，迁移指南按契约逐项列出源码改动。
下游阻塞项在本版一并修复：动态授权器在 HTTP 路径上能读到 `RequestContext::identity()`、refresh
重用回报需撤销的 family、恢复码返回命中 hash 以支持 DB CAS、秘密错误映射为 typed error、限流可在
模板路由上表达 `(tenant, user)` 预算。

#### 破坏性变更 — 契约迁移

##### Error = `AppError`（第二批）

`webx_core::Error` 现在是 `pub type Error = rust_core::AppError`，2.9 的 enum 已删除；
`ProblemDetails ↔ AppError` 桥保证预构造 problem 的 wire 形状不变，默认 writer 统一走该桥。

- **构造器改为 snake_case**：`Validation` → `validation`、`Internal` → `internal`、
  `Status` → `status`、`Http` → `bad_request`、`Routing` → `route_not_found`、
  `Serialization` → `invalid_json`、`ResponseSerialization` → `response_serialization`、
  `TooManyRequests { .. }` → `too_many_requests(secs, detail)`、`ConflictRetryable` →
  `conflict_retryable`、`Message` → `internal`。
- **模式匹配改为访问器**：`err.kind()`、`err.code()`、`err.status_code()`、`err.public_detail()`、
  `err.operator()`、`err.fields()`、`err.extensions()`；旧的 `Error::Problem(problem)` 构造改为
  `problem.into()`。
- **`Display` 变化**：依次打印 operator detail、客户端 detail、code；不再有 `"HTTP error: "` /
  `"DI error: "` 前缀。客户端输出继续用 `public_detail()`/状态 title，绝不能用 `Display`。
- **`Result` / `ActionResult`** 仍是 `rust_core::Result` 别名；`RdiError`/`EFError` 在各自 crate
  的边界转换（rust-dix 1.1 / rust-ef 2.9.1 的 `From`）。
- **`x-webx-*` 是保留扩展键**：自定义 `IErrorResponseWriter` 必须用
  `webx_core::problem::extensions_for_wire`；默认 writer 用 `retry_after_of` 写 `Retry-After`。
- **验证**：本分支 full workspace test suite（`cargo test --workspace`）与
  `cargo clippy --workspace --all-targets -- -D warnings` 全过。

##### `ProblemDetails ↔ AppError` 桥

- **`ProblemDetails ↔ AppError` 桥**：`impl From<ProblemDetails> for rust_core::AppError` 把预构造
  problem 转成共享载体，`title`/`type`/`instance` 存入保留扩展键 `x-webx-title` /
  `x-webx-type` / `x-webx-instance`（verbatim 模式）；
  `ProblemDetails::from_app_error(&AppError, path, trace_id)` 原样还原（包括“没有 type”与预构造
  5xx 的 detail 不脱敏），普通模式派生 title/type 并对 5xx 脱敏。`extensions_for_wire` 过滤保留键，
  `retry_after_of` 读取 typed 429 值；5 条 wire 等价测试覆盖 validation/418/500/派生 500/429。
  这是 `Error = AppError` 别名化的前置。

##### 分页、游标与业务信封契约

分页/游标/业务信封契约改为来自共享 **`rust-core`** crate；2.9.x 定义已删除，历史
`webx_core::pagination` / `::keyset` / `::operation` 模块路径保留为 re-export。

- **`PagedRequest` 变成纯请求契约**：只剩 `page` / `page_size` 字段，删除 `new`、`from_parts`、
  `clamped`、`Default` 与 serde 字段默认值；默认值与范围校验移到 binding 层（迁移：用
  `#[serde(default = "..")]` + `#[validate(range(..))]`；越界是 400，不再静默夹紧）。`offset()`
  改返回 `u64`；`limit()` 返回 `page_size`。
- **`PagedResult<T>` 变成扁平业务信封** `{success,status,message,items,total}`（组合
  `OperationResult<()>`，Rust 无继承）。`PagedResult::new(items, total)` 两个参数；删除
  `from_request` 与 `page`/`page_size`/`total_pages` 回声。页面部分仍无请求回声；客户端按
  `ceil(total / page_size)` 计算总页数。
- **`KeysetRequest` / `Cursor` / `CursorPage` / `CursorError` 与 `OperationResult<T>`** 改为从
  `rust-core` 重导出；本版形状不变（keyset 构造器与 `OperationResult` 方法收敛见下方 A 批）。
- **新依赖**：`rust-webx` 2.9.1 依赖 `rust-core` 0.1，必须先发布 core；runtime crates 仍不依赖
  `rust-ef`。

##### API 收敛（A）

- **`OperationResult` 构造器收敛**：删除 `ok`、`ok_with_status`、`success_with_status`。带载荷用
  `OperationResult::success("created").with_status(7).with_result(value)`；无载荷用
  `OperationResult::success("deleted")`；`failed(status, message)` 不变。被删的只是 `with_*`
  的别名；`operation_contract` 6 条与 `operation_result_test` 3 条测试覆盖替代写法。
- **删除 `use_session_store_cached`**：显式用
  `use_session_store(Arc::new(CachedSessionStore::new(store, ttl)))` 装饰；缓存仍是公开装饰器，
  注册入口只保留一个。
- **删除 `use_h3_alt_svc`**：唯一入口是 `use_alt_svc("h3=\":443\"; ma=86400")`（原始值也覆盖
  非 H3 的 alt service）；手工组装 pipeline 时仍可用 `AltSvcMiddleware::h3(port)`。
- **localization 与 memory cache 各一个入口**：`add_localization()` / `_with(options)` 改为
  `use_localization(LocalizationOptions)`；`add_memory_cache()` / `_with(max_entries)` 改为
  `add_memory_cache(CacheOptions)`（`CacheOptions::default()` 或
  `CacheOptions::default().max_entries(n)`）；`max_entries(0)` 在注册期拒绝。

##### API 收敛（B：健康检查与注册 spec）

- **`HealthCheckSpec` 成为健康检查的唯一注册值**：`add_health_check(spec)` 接受
  `HealthCheckSpec::sync(name, closure)` 或 `HealthCheckSpec::async_check(probe)`，可链式
  `.timeout(d)`。删除 `add_health_check(name, closure)`、`add_health_check_async` 与
  `add_health_check_async_with_timeout`；异步默认超时仍是 `DEFAULT_HEALTH_CHECK_TIMEOUT`。
  cache/queue/payment 适配器已迁移。
- registry 的 `register`/`register_async` 保留为底层原语；宿主注册统一走 spec。
- **`MiddlewareSpec` 公开，`use_middleware(spec)` 成为唯一中间件入口**：
  `MiddlewareSpec::new::<M>()` 用 `M::default()` 放在 `AfterAuth`；
  `MiddlewareSpec::factory(|| Arc::new(M::new(..)) as Arc<dyn IMiddleware>).at(slot)` 覆盖构造参数
  与显式槽位。删除 `use_middleware::<M>()`、`use_middleware_at`、`use_middleware_with`、
  `use_middleware_with_at`；workspace 调用点已迁移。
- **`BackgroundServiceSpec` 成为后台 worker 的唯一注册值**：
  `add_background_service(BackgroundServiceSpec::new::<B>())` 用于 `Default` worker；
  `BackgroundServiceSpec::with_factory(|resolver| Arc::new(B::new(..))).enabled(flag)` 覆盖构造参数、
  DI 与条件注册。删除 `add_background_service_with` 与 `_with_if`；adapter/starter 已迁移。
  `BackgroundServiceSpec` / `HostedServiceSpec` 同时在伞 crate 根重导出（`webx::`），注册处不需要模块路径。
- **`HostedServiceSpec` 成为 hosted service 的唯一注册值**：
  `add_hosted_service(HostedServiceSpec::new::<T>())`，或
  `HostedServiceSpec::with_factory(..).ordered(n).enabled(flag)` 覆盖工厂构造、启动/停止顺序与
  条件注册。删除 `add_hosted_service_with`、`_ordered`、`_with_ordered`、`_if`、`_with_if`；
  测试已迁移。
- **认证启用改为 `use_authentication()`**（原 `add_authentication()`）：启用 JWT 属 `use_*` 动作；
  `add_authentication_scheme` 仍用于叠加显式 scheme，`use_auth_scheme_for` 保留按前缀选择职责。
  workspace/文档调用点已全部改名。
- **`add_options` 成为 options 的唯一注册入口**：一次注册 `Arc<T>`、`Arc<OptionsMonitor<T>>` 与
  `Arc<dyn IOptionsMonitor<T>>`；`add_options_monitor` 已删除（具体 monitor 本来就会注册，
  `watch_options_file` 直接向它发布新快照）。`use_options(value)` 仍用于预构造实例。
- **绑定写法只有一套**：字段级 `#[fromquery]` 是默认查询绑定；`#[request(queryall)]` 只是结构级开关，
  让写方法上未标记字段从 query 绑定，不构成第二套绑定模型。

##### 嵌套请求模型（E2）

- **`#[fromquery(nested)] field: RequestModel`** 通过该模型自己的 `RequestModel::bind_inline`
  绑定；`Option<Nested>`、集合与 body 嵌套在编译期拒绝，校验写在嵌套模型自身。
- **`impl RequestModel for PagedRequest`** 放在 webx-core（trait 所在 crate）：缺省
  `page`/`page_size` 用共享默认值，`page < 1` / `page_size` 超出 `1..=100` 为 400 字段错误，
  `page`/`page_size` 会进入 OpenAPI。
- **嵌套错误聚合**：`Binder::nested` 把嵌套 400 合并进同一个 `errors` 映射；401/403/5xx 作为
  fatal error 保留，消费 binder 时优先返回。`RequestParamEntry::params` 改为
  `fn() -> &'static [ParamMeta]`，derive 用 `OnceLock` 懒拼接嵌套元数据（OpenAPI A2），手写
  fixture 改用闭包。
- **E2 验收**：`binding_test` 27 passed（嵌套绑定/默认值/越界/非法值 + OpenAPI 元数据拼接）；
  OpenAPI `spec_test` 13 passed。

##### 下游反馈的移除与破坏性新增

- **`use_email_sender` / `use_sms_sender` 已删除。** 调用点改成 `use_email` / `use_sms`；没有转发
  别名，也没有 `#[deprecated]` 标记。`cargo-semver-checks` 的移除报告按
  [compatibility.md](docs/design/compatibility.md) §3 的已登记例外处理，改名同时登记在
  [deprecations.md](docs/design/deprecations.md)。
- **`EmailMessage` 新增三个公开字段**（`from` / `reply_to` / `headers`）：只破坏结构体字面量构造。
  用 `EmailMessage::new(..)` + `with_*` 构建器，迁移见
  [compatibility.md](docs/design/compatibility.md) §3。
- **共享载体上的 typed `429`/`409`**：`Error::too_many_requests(retry_after_secs, detail)` 与
  `Error::conflict_retryable(detail)` 属于 `Error`（= `rust_core::AppError`），其 `ErrorKind` 是
  `#[non_exhaustive]`；下游 `match` 需补通配分支，原 2.9 enum 分支改上面列出的访问器。
  `Error::status(429, ..)` 与 `Error::status(409, ..)` 的状态码/code/retryable 行为不变；semver
  例外只限定在 `rust-webx-core` 的 `Cargo.toml`，并登记在
  [compatibility.md](docs/design/compatibility.md) §3。
- **`RateLimitRoute` 新增 `Pattern(String)`、`RateLimitSubject` 新增
  `Composite(&'static [RateLimitSubject])`**：下游穷举 `match` 需补通配分支。既有
  `Exact`/`Prefix`/`Any` 与 `Ip`/`User`/`Tenant`/`ApiKey` 的匹配/键派生不变；同一份
  `rust-webx-core` semver 例外与 compatibility 登记覆盖这两个新增。

##### 迁移（2.9.x → 2.9.1）

| 2.9.x | 2.9.1 |
|---|---|
| `PagedRequest::from_parts(page, size)` | `PagedRequest { page, page_size }` + binding 默认/校验 |
| `PagedResult::from_request(items, total, &req)` | `PagedResult::new(items, total)`（或 rust-ef `to_page`） |
| `result.page` / `result.page_size` / `result.total_pages` | 请求字段 / 客户端 `ceil(total / page_size)` |
| `#[serde(default)]` 需 `Deserialize` | 2.9.1 起 `serde` 是 `WebxRequestMeta` helper attribute |
| `HostBuilder::use_email_sender` / `use_sms_sender` | `HostBuilder::use_email` / `use_sms` |
| `HostBuilder::add_options_monitor::<T>("Section")` | `HostBuilder::add_options::<T>("Section")`（已同时注册 monitor） |

#### 新增（下游反馈）

- **驱动层的瞬态错误归为可重试 `503`。** `From<EFError> for AppError` 边界（rust-ef 2.9.1；
  `webx_ef` 已不再映射错误）按结构化诊断分类 `EFError::Database`：`SQLSTATE` 类
  `08`/`40`/`57P0*`、SQLite `busy`/`locked`（扩展码
  `5`/`6`，含 `261`/`517`/`262`）、MySQL `1205`/`1213` 现在与 `EFError::Connection` 一样输出
  `503` + 固定可重试文案。provider 只把唯一约束提升为 `UniqueViolation`，其余驱动错误都以
  `Database` 上报，因此本次之前 SQLite busy / PostgreSQL 死锁会以不可重试的 `500` 到达客户端；
  应用不再需要本地的 `code == 5/6` / `"database is locked"` 前置判断。
- **`impl From<rust_dix::RdiError> for webx::Error`。** 运行期解析失败转成 `Error::Di`
  （500、`public_detail()` 为 `None`、容器消息只进运维日志），任何返回 `webx::Error` 的函数都能
  直接 `?`，应用不再需要本地 `map_di_error` 助手。
- **`CursorPage::from_entities`** —— 用最多 `page_size + 1` 条领域**实体**构建游标页，只把留在
  本页的行映射成响应项。游标取自最后一条保留实体，因此实体不必实现 `Serialize`、响应项也不必
  暴露原始排序值；多取的探测行在 `map` 之前就被丢弃。
- **`CursorPage::map_items`** —— 只转换本页项，保留 `cursor` 与 `has_more`。手工
  `CursorPage::new(mapped, page.cursor)` 会按 `cursor.is_some()` 重算 `has_more`，容易丢状态。
- **请求上下文覆盖授权阶段**：`StubEndpoint` / `DirectRouteTarget` / `RequestEndpoint` 在
  授权守卫**之前**建立 `RequestContext::run_with_trace`，动态授权器可以像 Handler 一样读
  `RequestContext::identity()` / `trace_id()`；handler/endpoint 宏复用同一个
  `Arc<IdentityUser>`/trace id，不再二次分配。修复前真实 HTTP 路径上 `identity()` 恒为 `None`，
  所有已认证的动态授权都会变成 401。
- **`IAdvisoryLock::acquire_with_timeout(key, ttl, wait)`**：框架统一的等待策略——先立即尝试一次，
  之后 10ms 起、倍增、上限 200ms 退避，直到 `wait`；争用返回 `Ok(None)`，后端错误原样上抛，
  `wait = Duration::ZERO` 只尝试一次。业务不再手写 `loop + sleep`。
- **限流模板路由、组合主体与 token-bucket 构造器**：`RateLimitRoute::pattern(
  "/api/tenants/{id}/invitations")` 精确匹配一种路由形状而不放大到前缀；
  `RateLimitSubject::Composite(&[Tenant, User])` 按组合预算（叶子仍回退 IP，嵌套被拒绝）；
  `webx_host::rate_limit::token_bucket(route, subject, rps, burst)` 复用配置路径同一个分片
  `InMemoryRateLimiter`，不复制实现。
- **`EmailMessage` 发件人字段**：新增 `from` / `reply_to` / `headers` 与
  `with_from` / `with_reply_to` / `with_header`，多租户/品牌发件人不再藏进适配器字段；
  `validate()` 校验全部地址并拒绝头名/头值中的 CRLF/控制字符（防头注入）。
- **typed `429`/`409` 构造器**：`Error::too_many_requests(retry_after_secs, detail)` 与
  `Error::conflict_retryable(detail)`。引擎默认 problem writer 只为 typed 429 写一次
  `Retry-After`；裸 `Error::status(429, ..)` 行为不变。
- **`impl From<SecretError> for Error`**：`NotFound` → 隐藏 500（部署缺密钥，名称只进运维日志），
  `Unavailable` → 可重试 503；Handler 直接 `?`，不再需要 `map_protector_error`。
  `AesGcmSecretProtector::from_env_names` 用于同步 `build_host(config)` 组合根；async/KMS 仍走
  `from_secret_store`。
- **`RotateOutcome`**：`RefreshTokenService::rotate_outcome` 返回
  `Rotated(IssuedRefreshToken)` / `Reused { family_id }` / `Expired` / `Revoked` / `Invalid`；
  reuse 仍先撤销 family，并返回 family id，调用方据此撤销配对 session，避免泄露的 access token
  活到自然过期。`rotate` 保持 401 语义。
- **MFA 恢复码返回命中记录**：`RecoveryCodeSet::find` / `consume_matched` 暴露命中的
  `RecoveryCodeRecord`（含 hash），数据库适配器可用一条 `WHERE code_hash = ? AND used IS NULL`
  条件更新完成单次使用，不再重复哈希；`verify_and_consume` 行为不变。`TotpSecret::generate`
  改用 OS CSPRNG（`getrandom`，160 位），不再用两个 UUID。
- **`serde` 成为 `WebxRequestMeta` 的 helper attribute**：请求结构体不必为了 `#[serde(default)]` /
  `rename` / `alias` 额外 `#[derive(Deserialize)]`；所有来源都缺失时查询绑定使用默认值。这是
  2.9.1 `PagedRequest` 默认值（`from_parts` 归一逻辑下沉到 binding：缺省 `page_size` → 默认值，
  越界 → 400）的前置能力。
- **`webx_auth_ef::register_refresh_token_model(ctx)`**：显式、幂等的 refresh token 实体注册入口，
  与 `register_idempotency_model` 同形。真正需要它的是 **keyed context**（keyed 模型只发现
  `#[context("key")]` 实体）与基于模型的 DDL（`bootstrap`/diff）；默认 context 已通过
  `inventory` 自动发现，`migrate(dir)` 读 SQL 文件、不读模型。

#### 变更

- `HostBuilder::use_email_sender` → **`HostBuilder::use_email`**，
  `HostBuilder::use_sms_sender` → **`HostBuilder::use_sms`**。参数类型、DI 注册方式、以及
  「默认不注册发送器，缺适配器即解析失败」的契约都不变。捕获发送器的 rustdoc、
  `notifications_test` 与扩展性指南（`13-extensibility/third-party-integration.md`）已改用新名。

#### 加固

- **WebSocket**：每帧写有截止时间（`WebSocketLimits::with_write_timeout`，默认 10 秒；`None` 永久
  等待），对端停止读取时不会永久占用 writer 任务与队列；浏览器会话可配置 Origin 白名单
  （`HostBuilder::use_websocket_origins` / `WebSocketLimits::with_origins`），空列表保持旧行为。
- **JWKS**：未知 `kid` 是未认证输入；由其触发的刷新用
  `JwksResolver::with_min_refresh_interval`（默认 5 秒）限速，避免猜测放大成对 IdP 的请求，
  同时 single-flight 锁不再被串行化认证拖住。
- **CSRF**：`IAuthenticationScheme::session_cookie_name` 暴露 scheme 读取的 cookie；与
  `CsrfConfig::session_cookie_name` 不一致时宿主拒绝启动（名字漂移会让 CSRF 中间件漏掉所有请求）。
- **启动校验**：CORS `"*"` + credentials 在任何模式都拒绝；`RateLimit` 启用但 burst 为 0 或速率
  非正时启动失败，而不是启动后把每个请求都拒掉/放行。
- **健康检查**：探针 panic 污染 registry mutex 后不再把 readiness 永久钉在 503；恢复锁并继续报告
  真实探针状态。
- **绑定**：JSON media-type 判断不再为每个请求分配小写 `String`。
- **构建**：router/pipeline bench 移到 `rust-webx-engine`（host bencher 测的是 1.5 兼容嵌入器），
  新增 `testing/load-probe` 压测 harness。

#### 结构

- **不再有集成层，也不再有 BOM**：框架只发布**契约与行为**；EF 落库适配（`*-ef`）改为
  `examples/adapters/` 下的**非发布参考实现**（`publish = false`）——下游复制一份改成自己的 crate，
  或按端口自己实现并跑端口契约测试。不存在 `rust-webx-stack`、不存在 `integrations/` workspace、
  框架与存储适配器之间也没有版本锁步。
- **`webx_ef` 已删除**：`map_ef_error`/`EfResultExt`/`DETAIL_*` 全部移除；持久层错误在 rust-ef 边界
  完成 `From<EFError> for AppError`，handler 直接 `?`。持久化幂等 store 位于非发布的
  `examples/adapters/idempotency/ef`（`rust-webx-idempotency-ef`），接入方式是实现 `IIdempotencyStore`。
- **outbox 拆为"框架 + 适配器"**：新增框架 crate `rust-webx-outbox`（端口 `IOutbox`、`OutboxEntry`、
  `OutboxOptions`、`OutboxDispatcher`、`InMemoryOutbox`、`add_outbox`/`add_outbox_with` 以及可复用
  的 `IOutbox` 契约测试），**不链接任何 ORM**；rust-ef 存储（`register_outbox_model`、
  `OutboxDbContextExt::enqueue_outbox`、`add_outbox_ef`）是非发布的
  `examples/adapters/outbox/ef`。
- **根 workspace 保持 ef-free**：`cargo tree --workspace | rg rust-ef` 为空；`examples/adapters/`
  是独立、非发布 workspace（自带 lock 与本地 `[patch.crates-io]`）。
- **组合根动词收敛**：`register`/`register_with_options`（DI 图）、
  `configure(|app| app.options(..))`（`AppOptions`）、`add_*`（叠加，顺序/槽位敏感）、
  `use_*`（替换/启用单端口，后设置胜）、`add_options`/`add_options_with`（配置节绑定，后者带代码覆盖）、
  `watch_options_file`（热更新）。`HostAppBuilder::use_options` 改名 `options`，驼峰 `useOptions` 删除；
  动词表落在 `docs/design/api-convergence.md`。
- **删除 2.x 兼容层**：`DeclaredRules` / `IDynamicAuthorizer::authorize_with_rules`、
  `ResourceAuthorization` / `IAuthorizationPolicy` / `resource_auth_middleware`、限流旧键
  `RateLimit.TrustProxy` / `RateLimit.TrustedProxies` 与 `RateLimiter::with_trust_proxy`、
  `init_jwt_secret` / `jwt_secret()` 全局。替代：`authorize_with_declared_rules`、`#[authorize]`、
  `ClientInfo`、`Jwt.SecretFile` / `register_with_options`。
- **端点目录带上稳定标识、确定性 GUID 与授权标志**：端点宏自动记录
  `request_id = concat!(module_path!(), "::", stringify!(Req))`（不需要任何新属性）；
  `EndpointDescriptor` / `EndpointInfo` 暴露 `id`、`guid`（RFC 4122 v5，固定命名空间 + `id` 的
  SHA-1）、`dynamic`、`requires_auth`、`response_type`，并提供 `get_by_id` / `get_by_guid`。
  权限表用 `guid` 作主键，`(method, path)` 作自然键/变更检测键。
- **端点身份在启动期校验并同步到 OpenAPI**：`EndpointCatalog::try_from_inventory()`
  （`from_inventory()` 保留为历史别名）改为返回 `Result`：两个路由声明同一 `request_id` 时返回
  `Error::di`，列出每个重复 `id` 及其冲突的 `METHOD /path`；`HostBuilder::try_build()` 原样上报、
  `--doctor` 也会列出，**不 panic**、也不会生成权限键有歧义的目录。生成的 OpenAPI operation 增加
  additive 扩展键 `x-webx-endpoint-id`（= `RouteEntry.request_id`）与 `x-webx-endpoint-guid`
  （与 catalog 同一 v5 派生算法）；`operationId` 仍是面向人的 camelCase 请求名，`EndpointInfo`
  继续同时序列化 `id` 与 `guid`（guid = 外部权限主键，id = 可读调试键）。
- **关闭结构体字面量逃生舱**：13 个公开配置 section 加 `#[non_exhaustive]`（只能经 `Default` +
  配置绑定 / `configure(|app| app.options(..))` 构造）；`engine::Pipeline::stages` 私有化
  （只能经 `Pipeline::new` 组装），避免绕过构造器里的校验与 continuation 模式探测。
- **参考应用迁入并重建**：`examples/{docbit,dmbit,imbit}`，各自独立四层 workspace
  （contracts → domain → handlers → host），一操作一文件、按上下文拆分 mappers、身份只来自
  `#[fromclaim]`、分页/错误/注册全走框架原生。
- **发布面**：28 个框架 crate；`examples/adapters/*` 永不发布。

## [2.9.0] — 2026-11-24

> **English** · **简体中文** · 迁移指南：[docs/rust-webx/16-migration/upgrade-to-2.9.1.md](docs/rust-webx/16-migration/upgrade-to-2.9.1.md)

### English

Transport-architecture release: the engine gains a **transport-neutral request/response port** and
a **listener-level `IHttpTransport` abstraction**, and the new optional `rust-webx-h3` crate serves
HTTP/3 (QUIC + rustls + h3) through the same router, middleware, binding, error writer, SSE
lifecycle, admission governor and DI as the hyper HTTP/1.1+2 path. Application code keeps using the
existing `webx` API; there are **no application-facing breaking changes**.

#### Added

- **Request-level transport port** (`webx_engine::transport`): `TransportRequest` /
  `TransportResponse`, neutral streaming request bodies (`Empty`/`Buffered`/`Streaming`
  with data/trailer frames) and response bodies (`None`/`Bytes`/`Stream`);
  `Server::serve_transport_request` runs the production pipeline for one decoded request,
  so a multiplexing transport (HTTP/3) needs no connection-level trait.
- **Listener-level transport port**: `IHttpTransport` + `TransportRuntime` +
  `Server::run_transport`, neutral `TransportUpgrade` (`IUpgradeSession` contract unchanged),
  `IHttpTransport::stop_budget()` for the host's bounded stop, and
  `HostBuilder::use_http_transport(...)` to start/stop a backend with the host.
- **Global admission for non-hyper transports**: `TransportRuntime::admit_connection()` shares the
  one `App.MaxConnections` governor and admitted/rejected/active counters with the TCP acceptors;
  h3 connections count as one connection each.
- **Per-transport metrics**: `/metrics` exposes
  `engine_transport_connections_total/active`, `engine_transport_requests_total`,
  `engine_transport_connections_rejected_total` and
  `engine_transport_handshake_failures_total` with a `transport="h3"` label.
- **`Alt-Svc` advertisement**: `HostBuilder::use_h3_alt_svc(udp_port)` (and the generic
  `use_alt_svc(value)`) advertises the HTTP/3 endpoint on HTTP/1.1+2 responses; nothing is
  advertised unless configured, and clients fall back to TCP when UDP is unreachable.
- **`rust-webx-h3` (new optional crate)**: QUIC endpoint + HTTP/3 listener with TLS 1.3-only /
  ALPN `h3`, mTLS client-CA verification, verified client-certificate SHA-256 injection,
  SSE/streaming responses, per-connection GOAWAY drain and engine admission. It is opt-in; default
  builds do not pull quinn/h3.
- **WebSocket over HTTP/3 (RFC 9220 extended CONNECT)**: the h3 adapter enables extended CONNECT,
  rewrites `:protocol: websocket` requests into the standard WebSocket upgrade form so the existing
  host middleware performs handshake/authentication/identity/limits, commits the successful
  extended CONNECT as HTTP `200`, and bridges the h3 request stream to `IUpgradeSession`.
  RFC-conformant clients that omit `Sec-WebSocket-Key` are accepted (the adapter supplies the
  middleware's placeholder; the h1 key/accept validation is not part of extended CONNECT), and a
  failed extended CONNECT never forwards a normal 2xx body. Real-client e2e covers text and binary
  echo with and without the key. This required upgrading the optional dependency from upstream
  `h3 0.0.8` to the pinned `trev-h3 0.3.0` fork.
- **WebTransport (adapter-level MVP)**: `H3Config::with_webtransport_handler` enables
  `:protocol: webtransport`, adopts RFC 9220 sessions and hands the application a concrete
  `WebTransportServerSession` (bidi/unidi streams + datagrams). The handler gets a pre-accept
  `authorize(&WebTransportRequestInfo)` hook (denial is `403` before any `200`), then
  `on_session(info, session)`; the hook is **fail-closed** (a handler that does not override it
  denies every session, because CONNECT bypasses the engine middleware pipeline). A real h3 client opens a WebTransport bidirectional stream and
  receives the echoed payload end to end. WebTransport CONNECT bypasses the engine HTTP
  middleware pipeline, so the handler authorizes the session itself; a transport-neutral
  WebTransport port for `webx`/`webx_core` remains future work.
- **QUIC keep-alive / idle / stream limits**: `H3Config` exposes
  `with_keep_alive_interval`, `with_max_idle_timeout` and `with_stream_limits` (defaults 15s /
  60s / 16+16) so long-lived realtime sessions survive quinn's idle timer and the buffered-body
  worst case stays bounded.
- **HTTP/3 interop example and evidence**: `crates/transport/h3/examples/interop_server.rs`
  serves the native `/health` probe and a JSON echo; it was exercised with `quiche-client`,
  `h3spec v0.1.15` (86 cases: 64 pass / 21 upstream-fork failures / 1 pending baseline) and
  `h3i 0.7.0` replay (GET/POST 200).
- **Parity and regression tests**: hyper-vs-neutral external parity matrix, fake/host transport
  end-to-end tests, and an HTTP/3 e2e suite (GET/POST/404/413, mTLS fingerprint, SSE, GOAWAY
  in-flight drain, admission rejection, shutdown, WebSocket extended CONNECT, WebTransport bidi
  stream echo).

#### Changed

- h3/h1/h2 share the same pipeline, error writer, response assembly and shutdown/drain lifecycle;
  the hyper path keeps its byte-identical output (alloc probe: Windows 10.42, Linux CI 12.42;
  the CI budget is 13, the Windows reference budget is 12).
- QUIC 0-RTT remains **disabled** (`max_early_data_size = 0`) until the idempotency replay story is
  designed end to end.
- WebSocket-over-HTTP/3 is delivered via the pinned `trev-h3 0.3.0` fork (upstream h3 0.0.8 cannot
  express `:protocol: websocket`). **WebTransport is delivered as an adapter-level MVP** on the
  same fork (`trev-h3-webtransport`): `H3Config::with_webtransport_handler` receives the concrete
  session with streams/datagrams and the e2e covers a bidi stream echo. A **transport-neutral**
  WebTransport port for `webx`/`webx_core` remains new-port work beyond 2.9.
- **Batched idempotency cleanup**: `EfIdempotencyStore::purge_expired` removes expired
  `webx_idempotency` rows in bounded batches (`PURGE_BATCH_SIZE`, 500 rows per statement) instead
  of one unbounded `DELETE`, so a large backlog can no longer become a single long write lock on
  the request hot path. Each batch re-checks `expires_at` inside the `DELETE`, so a row another
  instance reclaimed between the batch read and the delete keeps its new reservation. Behavior of
  `purge_expired(now, older_than)` and `IdempotencyHousekeeping` is otherwise unchanged.

#### Fixed

- **Graceful shutdown no longer truncates WebSocket close frames.** hyper resolves the connection
  future right after the `101` handoff, so a detached upgrade session could outlive the worker
  runtime that owned it and lose its `1001` close frame. `AdmissionStats` now counts live upgrade
  sessions and each worker waits (within the drain budget) for that count to reach zero before its
  runtime is dropped. Covered by the repeated `close_semantics_test` run.
- **Buffered request bodies honor the body limit on streaming reads.**
  `IHttpRequest::body_stream()` applies the same `413` check as `body_bytes()`, so a whole-body
  transport (HTTP/3, in-process backends) cannot bypass `App.MaxBodySize` or a route's
  `#[max_body_size]` by taking the streaming API.
- **The acceptor `waiting` gauge cannot leak on cancellation.** The TCP acceptor now uses an RAII
  guard around `AdmissionStats::begin_wait`/`end_wait`, so dropping the accept future
  (shutdown/task cancellation) no longer leaves the gauge non-zero and trips the shutdown
  invariant.

#### Breaking

- **None relative to 2.8.0.** `webx`, `webx_core`, `webx_host` and existing engine entry points
  keep their signatures and behavior. New transport APIs are additive; engine additions are
  documented above.
- **Upgrading from 2.7.0** (the last published release): 2.8.0 was never published separately;
  its documented Breaking changes ship in 2.9.0. Custom `IIdempotencyStore` implementations must
  apply the 2.8.0 migration (`IdempotentResponse::new(..)` + `.with_headers(..)`,
  `IdempotencyLease::new(..)`, wildcard arm for `IdempotencyBegin`) — see the [2.8.0] Breaking
  section below. All other 2.8.0 additions are source-compatible.
- **Behavior changes to apply when coming from 2.7.0:** `RateLimit.TrustProxy` /
  `RateLimit.TrustedProxies` are legacy no-ops (they were replaced by
  `ClientInfo.TrustForwardedHeaders` / `ClientInfo.TrustedProxies`); move the trust configuration
  to the `ClientInfo` section.

#### Notes

- MSRV stays **1.95**; `rust-webx-h3` pins `quinn = 0.11.12`, `trev-h3 = 0.3.0`,
  `trev-h3-quinn = 0.3.0` and `trev-h3-webtransport = 0.3.0` (the MIT h3 fork is isolated
  behind `H3Config`/`H3Transport`/`IWebTransportHandler`; exact pins keep fork changes contained).
- **`rust-webx-h3` is an opt-in preview transport in 2.9.** Default builds do not link it;
  the HTTP/1.1+2 engine is the stable path. Interop baseline: h3spec v0.1.15, 86 cases /
  64 pass / 21 failures in the pinned upstream `trev-h3 0.3.0` fork (H3/QPACK error handling
  and one quinn/rustls TLS case) / 1 pending. Those failures are tracked upstream and do not
  affect the default pipeline.
- Cross-repo pairing: rust-ef 2.9.0 first, then rust-webx 2.9.0 (unchanged ORM boundary).
- **Repository layout:** `crates/` is now the published surface only. The non-published
  harnesses moved to `testing/` (`alloc-probe`, `contract-tests`, `upgrade-smoke`), and the
  crate-layout gate rejects a `publish = false` package under `crates/`. No published API
  changed; only in-repo paths (CI commands, docs and the `contract-tests` dev-dependency path).
- **Composition root:** the host keeps exactly two assembly slots — `register` (DI object graph)
  and `configure` (`AppOptions`) — and the 2.9 transport/`Alt-Svc` helpers are sugar over the
  same builder state. `crates/host/tests/composition_slots_test.rs` pins the two-slot contract.

### 简体中文

传输架构版本：engine 新增**传输中立的请求/响应端口**与**监听级 `IHttpTransport` 抽象**；新增
可选 crate `rust-webx-h3`，通过同一 router、middleware、绑定、错误写入、SSE 生命周期、
准入 governor 与 DI 提供 HTTP/3（QUIC + rustls + h3）服务。应用代码继续使用原 `webx` API，
**对应用代码无破坏性变更**。

#### 新增

- 请求级传输端口：`TransportRequest`/`TransportResponse`，中立流式请求体
  （`Empty`/`Buffered`/`Streaming`，含 data/trailer 帧）与响应体（`None`/`Bytes`/`Stream`）；
  `Server::serve_transport_request` 复用生产 pipeline（多路复用传输按请求提交，无需连接级 trait）。
- 监听级传输端口：`IHttpTransport`/`TransportRuntime`/`Server::run_transport`、中立
  `TransportUpgrade`（`IUpgradeSession` 契约不变）、`IHttpTransport::stop_budget()` 供 Host
  有界停机、`HostBuilder::use_http_transport`。
- 非 hyper 传输共享全局准入：`TransportRuntime::admit_connection()` 与 TCP 共用
  `App.MaxConnections` governor 和 admitted/rejected/active 计数；一条 QUIC 连接占一个名额。
- per-transport 指标：`/metrics` 输出 `engine_transport_*{transport="h3"}` 系列。
- `Alt-Svc` 通告：`HostBuilder::use_h3_alt_svc(udp_port)`（以及通用 `use_alt_svc(value)`）
  在 HTTP/1.1+2 响应上显式通告 HTTP/3 端点；未显式配置时不发送，UDP 不可达时客户端回退 TCP。
- 新可选 crate `rust-webx-h3`：TLS1.3-only/ALPN h3、mTLS、客户端证书 SHA-256 注入、
  SSE/流式响应、每连接 GOAWAY 排空、engine 准入。默认构建不引入 quinn/h3 依赖。
- **WebSocket over HTTP/3（RFC 9220 extended CONNECT）**：h3 adapter 开启 extended CONNECT，
  把 `:protocol: websocket` 改写为标准 WebSocket upgrade，复用 host 的 handshake/鉴权/身份/
  限制中间件；成功响应按 extended CONNECT 要求返回 `200`，并把 h3 request stream 桥接到
  `IUpgradeSession`。RFC 合规客户端可省略 `Sec-WebSocket-Key`（adapter 为现有中间件补占位，
  extended CONNECT 不做 h1 的 key/accept 校验）；失败的 extended CONNECT 不会转发正常 2xx
  body。真实客户端 e2e 覆盖有/无 key 的文本/二进制回显。为此依赖从上游 `h3 0.0.8` 升级到
  精确钉版的 `trev-h3 0.3.0` fork。
- **WebTransport（adapter-level MVP）**：`H3Config::with_webtransport_handler` 启用
  `:protocol: webtransport`，接受 RFC 9220 session 并向应用暴露具体
  `WebTransportServerSession`（bidi/unidi streams + datagrams）；handler 先经过
  `authorize(&WebTransportRequestInfo)` 预授权（拒绝在 200 之前返回 403），再进入
  `on_session(info, session)`。该钩子**默认拒绝（fail-closed）**：WebTransport CONNECT 不经过
  engine middleware，未覆写 `authorize` 的 handler 不会收到未认证隧道。真实 h3 client 打开
  WebTransport bidi stream 并收到回显 payload 的 e2e 已覆盖；未覆写授权钩子返回 403 的 e2e
  也已覆盖。WebTransport CONNECT 不经过 engine HTTP middleware，handler 需自行认证授权。
  transport-neutral 的 WebTransport 端口仍是后续工作。
- **QUIC keep-alive / idle / stream limits**：`H3Config` 提供
  `with_keep_alive_interval`、`with_max_idle_timeout`、`with_stream_limits`（默认 15s/60s/16+16），
  避免长连接撞 quinn idle timer，并限制 buffered-body 最坏内存。
- **HTTP/3 互操作示例与证据**：`crates/transport/h3/examples/interop_server.rs` 提供
  native `/health` 与 JSON echo；已用 `quiche-client`、`h3spec v0.1.15`（86 cases：64 pass /
  21 个上游 fork 失败 / 1 pending 基线）和 `h3i 0.7.0` replay（GET/POST 200）验证。
- 测试：hyper/中立端口 parity 矩阵、fake/host e2e，以及 HTTP/3 e2e
  （GET/POST/404/413、mTLS 指纹、SSE、GOAWAY 在途请求、准入拒绝、停机、WebSocket 回显、
  WebTransport bidi stream echo）。

#### 变更

- h3/h1/h2 共用 pipeline、错误写入、响应组装与停机排空；hyper 路径保持字节一致
  （alloc 税：Windows 10.42、Linux CI 12.42；CI 预算 13，Windows 参考预算 12）。
- QUIC 0-RTT 保持关闭（`max_early_data_size = 0`），待幂等重放设计完成后再评估。
- WebSocket over HTTP/3 通过钉版 `trev-h3 0.3.0` fork 交付（上游 h3 0.0.8 无法表达
  `:protocol: websocket`）。WebTransport 以同一 fork 的 `trev-h3-webtransport` 交付
  **adapter-level MVP**（session + streams/datagrams，bidi stream echo e2e）；面向
  `webx`/`webx_core` 的 **transport-neutral** WebTransport 端口仍属后续新端口设计。
- 幂等清理分批：`EfIdempotencyStore::purge_expired` 改为按 `PURGE_BATCH_SIZE`（500 行/语句）
  分批删除过期 `webx_idempotency` 行，不再发一条无界 `DELETE`，积压再大也不会在请求热路径上
  形成一条长时间写锁。每批的 `DELETE` 内重复 `expires_at` 条件，因此另一实例在「读候选」与
  「删除」之间重新 claim 的行会保留新预约。`purge_expired(now, older_than)` 与
  `IdempotencyHousekeeping` 的对外行为不变。

#### 修复

- **优雅停机不再截断 WebSocket 关闭帧。** hyper 在 `101` 交棒后立刻结束连接 future，分离的升级
  会话可能比拥有它的 worker runtime 活得更久，从而丢失 `1001` 关闭帧。`AdmissionStats` 现在统计
  存活的升级会话，worker 在丢弃 runtime 之前、在排空预算内等待该计数归零。由反复运行的
  `close_semantics_test` 覆盖。
- **Buffered 请求体在流式读取路径同样受上限约束。** `IHttpRequest::body_stream()` 复用
  `body_bytes()` 的 `413` 检查，整包传输（HTTP/3、进程内后端）无法通过流式 API 绕过
  `App.MaxBodySize` 或路由 `#[max_body_size]`。
- **acceptor 的 `waiting` 计数不再在取消时泄漏。** TCP acceptor 用 RAII 守卫包裹
  `AdmissionStats::begin_wait`/`end_wait`，accept future 被 drop（停机/任务取消）不再留下非零
  计数并误触发停机不变量。

#### 破坏性变更

- **相对 2.8.0 无破坏性变更。** `webx`/`webx_core`/`webx_host` 与既有 engine 入口签名/行为不变；
  新传输 API 均为加性。
- **从 2.7.0 升级**（最近一个已发布版本）：2.8.0 未单独发布，其已文档化的 Breaking 变更随 2.9.0
  交付。自定义 `IIdempotencyStore` 实现需按下方 [2.8.0] Breaking 段迁移
  （`IdempotentResponse::new(..)` + `.with_headers(..)`、`IdempotencyLease::new(..)`、
  `IdempotencyBegin` 的 match 补通配分支）；2.8.0 的其余新增均源码兼容。

#### 备注

- MSRV 保持 **1.95**；`rust-webx-h3` 精确钉 `quinn = 0.11.12`、`trev-h3 = 0.3.0`、
  `trev-h3-quinn = 0.3.0`、`trev-h3-webtransport = 0.3.0`（MIT h3 fork 隔离在
  `H3Config`/`H3Transport`/`IWebTransportHandler` 后面，精确钉版限制 fork 变更的影响面）。
- **`rust-webx-h3` 在 2.9 是可选 preview 传输。** 默认构建不链接；HTTP/1.1+2 engine 仍是稳定
  路径。互操作基线：h3spec v0.1.15，86 cases / 64 pass / 21 个 pinned upstream
  `trev-h3 0.3.0` fork 失败（H3/QPACK 错误处理 + 1 个 quinn/rustls TLS case）/ 1 pending。
  失败按上游跟踪，不影响默认 pipeline。
- 跨仓配对：先 rust-ef 2.9.0，后 rust-webx 2.9.0（ORM 边界不变）。
- **仓库布局：** `crates/` 现在只放可发布 crate。非发布测试工具迁移到 `testing/`
  （`alloc-probe`、`contract-tests`、`upgrade-smoke`），布局门禁会拒绝 `crates/` 下的
  `publish = false` 包。公开 API 无变化，仅仓库内路径（CI 命令、文档与 `contract-tests`
  开发依赖路径）调整。
- **组合根：** Host 只有两个装配槽——`register`（DI 对象图）与 `configure`（`AppOptions`）；
  2.9 的传输/`Alt-Svc` helper 是同一 builder 状态的糖。
  `crates/host/tests/composition_slots_test.rs` 锁定两槽契约。

## [2.8.0] — unreleased

> This iteration was never tagged or published to crates.io; its changes ship in **2.9.0**.
> Kept here as the provenance of the 2.8 iteration.

> **English** · **简体中文** · 迁移指南：[docs/rust-webx/16-migration/upgrade-to-2.9.1.md](docs/rust-webx/16-migration/upgrade-to-2.9.1.md)

### English

Multi-instance hardening release: a durable `IIdempotencyStore` for `rust-webx-ef`, a complete
request-idempotency protocol (fencing tokens, replayable response headers, route allow-list, DI
auto-discovery), and a single source of truth for forwarded-header resolution (`ClientInfo`) that
rate limiting now consumes. Additive APIs plus documented breaking changes confined to the
idempotency value types and store protocol: `IdempotentResponse` gained a required `headers` field,
`IdempotentResponse`/`IdempotencyLease`/`IdempotencyBegin` are `#[non_exhaustive]`, and the lease
methods gained an explicit reservation-lease argument — see **Breaking**. The only other behavior
changes are that the legacy `RateLimit.TrustProxy` / `RateLimit.TrustedProxies` keys are ignored
(with a startup warning) and the idempotency scope encoding is now injective — see **Changed**.

#### Added

- **`Idempotency.AllowAnonymous`** (default `true`): opt out of idempotency for
  anonymous requests. Anonymous keys are scoped by client IP, so a body-derived
  client key on a public endpoint could replay another client's response from the
  same NAT/proxy; public deployments should set it to `false`.
- **`Idempotency.Paths` / `Idempotency.SkipPaths`** (default empty): restrict the
  `Idempotency-Key` middleware to path prefixes, matched on path-segment boundaries
  (`/api/orders` covers `/api/orders/123`, not `/api/orders-archive`; trailing `/`
  ignored; `SkipPaths` wins). Empty `Paths` keeps the pre-2.8 "every path" behavior;
  requests outside the list pass through before the key header is read, with no
  store round trip.
- **Idempotency fencing tokens and an explicit reservation lease** —
  `webx_core::idempotency::IdempotencyLease` plus three default-implemented
  `IIdempotencyStore` methods: `begin_lease(key, retention, lease)` (returns the
  attempt token with `Started`), `complete_lease(key, lease, response, retention)`
  and `release_lease(key, lease)` (pass the token back). The middleware calls the
  lease variants with `lease = min(Idempotency.LeaseSeconds, retention)`, so a
  reservation that expired and was reclaimed by a retry can no longer be
  completed/released by the old owner — the store's compare-and-set rejects the
  stale token even while the new lease is live. The default implementations
  delegate to `begin`/`complete`/`release` with the retention period and ignore
  the shorter lease, so stores written for 2.7 keep compiling and working
  unchanged (they keep the weaker "TTL must exceed the handler's worst case"
  guarantee).
- **`Idempotency.LeaseSeconds`** (default 60): the reservation lease is now a
  framework configuration knob, separate from `Idempotency.TtlSeconds` (the
  replay retention). A crashed handler becomes retryable after the lease instead
  of after the full retention; the middleware caps it at the retention. The host
  logs both effective durations at startup.
- **`IdempotentResponse::{new, with_headers}`** — constructors for the now
  `#[non_exhaustive]` idempotency value types, so custom stores can build the
  response without a struct literal (see **Breaking**).
- **`Idempotency` fail-open warning in `Production`**: with `Enabled=true`,
  `AllowAnonymous=true` (the default) and an empty `Paths` list the host logs a
  startup warning — every anonymous state-changing path is then replayed by
  client IP, so clients behind one NAT/proxy can replay each other's responses.
  Behavior is unchanged (unlike the CORS/legacy-RateLimit fail-closed guards):
  authenticated-only deployments are safe with the defaults.
- **`rust-webx-ef` real-database test coverage** — `idempotency_realdb_test.rs`
  (opt-in `postgres` / `mysql` features, `#[ignore]`d, driven by
  `RUST_EF_PG_URL` / `RUST_EF_MYSQL_URL`) exercises the store against a real
  PostgreSQL/MySQL server; a new CI `realdb` job runs them with `postgres:16` +
  `mysql:8` services. The two providers stay optional, so default builds/tests
  remain SQLite-only.
- **Replayable response headers** — `IdempotentResponse.headers` carries the
  `Location`, `ETag`, `Last-Modified` and `Cache-Control` headers of the cached
  response (case-insensitive whitelist, storage/replay order preserved); the
  middleware captures them and writes them back on a replay. Credential-bearing
  headers (`Set-Cookie`, `Authorization`, …) are never captured or replayed.
- **Host idempotency auto-discovery from DI** — with `Idempotency.Enabled = true`
  and no explicit `use_idempotency`, the host now uses the first
  `dyn IIdempotencyStore` registered in DI (e.g. `EfIdempotencyStore`) and falls back
  to the bounded in-memory store only when none is registered. An explicit
  `use_idempotency(store, ttl)` still wins over both.
- **`EfIdempotencyStore::with_max_body_bytes`**: the store caps response bodies
  to its column capacity (≈60 KiB on MySQL `BLOB`, unbounded on
  PostgreSQL/SQLite) and releases the reservation for larger bodies instead of
  failing. The reservation lease is no longer a store option: it is passed by
  the middleware (`Idempotency.LeaseSeconds`), so the store honours exactly the
  lease it is given and applies the retention to completed responses.
- **`rust-webx-ef::idempotency` — durable request idempotency over rust-ef.**
  `IdempotencyRecord` (table `webx_idempotency`, registered with
  `register_idempotency_model`), `EfIdempotencyStore` implementing the existing
  `IIdempotencyStore` port (`begin` / `complete` / `release` plus the lease variants),
  `purge_expired`, and `IdempotencyHousekeeping` (`PeriodicBackgroundService`) for TTL
  cleanup. The store owns the application's `Arc<DbContextOptions>` and opens a
  short-lived `DbContext` per operation, so it is constructed before
  `HostBuilder::build()` and wired with `use_idempotency(store, ttl)` — or registered
  in DI and picked up automatically by `Idempotency.Enabled`. Cross-instance
  correctness uses the primary-key uniqueness of the protocol key's SHA-256 digest
  (`key_hash`, fixed width; the full unbounded key is kept in a non-indexed `key`
  column) plus a compare-and-set lease claim
  (`UPDATE ... WHERE key_hash = ? AND expires_at <= ?`); a completed, unexpired key
  replays the stored status/content-type/content-encoding/replayable-headers/body
  (binary-safe), a live key returns `InProgress` (409), and an expired key is
  reclaimed by exactly one instance. Every claim writes a fresh `attempt` fencing
  token; `complete_lease`/`release_lease` add `attempt = ?` to the compare-and-set and
  clear it on success, so a late completion/release from a reclaimed attempt is
  discarded instead of overwriting the new owner. Completed responses persist the
  replayable headers as JSON in the `headers` column. Both columns are **nullable**
  (old rows keep working; upgrade with the official rust-ef migration tooling — no
  runtime/hand-written DDL).
  See `docs/rust-webx/11-production/idempotency.md` § 数据库持久化（多实例）.
- **`webx_core::client_info` — shared trusted-proxy resolution.**
  `IpCidr` (`parse` / `contains`), `client_from_forwarded_for` (right-most hop that is not
  a trusted proxy), and `resolve_client_info` (peer + forwarded chain + `X-Real-IP` under
  the trusted-proxy policy) now live in core, so every middleware resolves the client
  address the same way.
- **Aggregated startup configuration validation** (`webx_host::config_validation`):
  `HostBuilder::try_build` now collects every `AppOptions`/Production-guard violation and
  returns one sorted `Error::Di` listing all bad keys (`ConfigViolation { section, key,
  message }`, `validate_options`, `format_violations`) instead of aborting at the first
  invalid key. Existing rules and defaults are unchanged.
- **In-process wire test harness** (`TestHost::connect_wire`): serves an already-connected
  duplex stream through the real engine hyper/router/middleware/error/drain path without
  binding a port — HTTP/1.1 keep-alive, h2c prior knowledge, SSE bytes and malformed
  requests. The engine gains `Server::serve_stream` as the transport-neutral seam; tests
  live in `crates/webx/tests/wire_harness_test.rs`.
- **cargo-fuzz corpus** (`fuzz/`, a separate workspace that never enters the release):
  six targets — keyset cursor decode, config JSON binding, ClientInfo/`X-Forwarded-For`
  resolution, `ProblemDetails` JSON, file-name sanitization and event-wire framing — with
  committed seed corpora, stable-toolchain invariant tests, and the nightly
  `.github/workflows/fuzz.yml` job.
- **Stable observability contract** (`webx.http` / `webx.connection`): a DEBUG span tree
  (`http.server.request`, `auth.authenticate`, `http.route_match`, `http.handler`,
  `http.binding`, `http.response_write`) plus INFO `connection.opened`/`connection.closed`
  events; span/event names and fields are documented as a compatibility contract in
  `docs/design/observability-contract.md` (DEBUG keeps the default path allocation-free).
- **Unified close semantics**: `webx_core::realtime::CloseReason` (`ClientClosed`,
  `ServerShutdown`, `SessionCompleted`, `IdleTimeout`, `LifetimeExceeded`, `TokenExpired`,
  `ProtocolError`, `Internal`), `IConnection::close_reason()` and
  `ShutdownToken::is_draining()`; WebSocket close paths and SSE `StreamEnd` map onto it;
  the wire-code table is in `docs/design/close-codes.md`.
- **Error-code registry** (`webx_core::error_codes`): `ErrorCodeSpec`/`ERROR_CODES`/
  `FALLBACK_STATUS` register the 22 stable `problem+json` `code` values; a test ties every
  `Error` variant and `default_code_for_status` to the registry so an unregistered code
  fails CI. The `type` URI convention is in `docs/design/error-codes.md`.
- **Admission invariant metrics** (`/metrics`): `engine_admission_active_ratio`,
  `engine_admission_invariant_violations`, `engine_admission_invariant_violations_total`
  and `engine_admission_shutting_down`; the engine exposes `ServerStats` /
  `AdmissionStats::snapshot()` and warns once when permit/wait accounting invariants are
  violated. See `docs/rust-webx/11-production/metrics.md`.
- **Conformance gate** (`scripts/conformance.sh` and the `conformance` job in
  `stability.yml`): an external-client matrix over HTTP/1.1 + HTTP/2 h2c
  (200/400/401/413/415 and the problem+json envelope) plus optional bounded h2spec;
  h2-over-TLS ALPN stays covered by `http2_test.rs`.
- **Transport-port design** (`docs/design/transport-port.md`): an HTTP/3/WebTransport
  port sketch (`IHttpTransport`), the `EngineContext::from_parts` / `serve_stream` seam,
  quiche vs quinn trade-offs, and the explicit decision that a working H3 server is
  requirement-driven 3.0 work (2.x is additive-only).
- **Development-only TLS key logging**: setting `SSLKEYLOGFILE` with
  `APP_ENV=Development` attaches rustls' standard key logger so Wireshark can decrypt
  local TLS traffic (`webx_engine::tls::with_key_log` / `key_logging_allowed`).
  `Production` ignores the variable (one-time warning); the file is a credential and
  must not be shipped or collected. See `docs/rust-webx/11-production/cors-tls-health.md`.

#### Changed

- **WebSocket sessions end explicitly on host drain.** A WS session now selects on the
  host `ShutdownToken` (next to its idle/lifetime/token-expiry deadlines) and sends close
  code `1001` ("server shutting down") as soon as draining starts, instead of being
  aborted at the drain deadline; the session handler future is dropped at that point
  (matching SSE `on_server_shutdown`). `IConnection::close_reason()` reports why a session
  ended, and `ShutdownToken::is_draining()` lets handlers distinguish drain from
  cancellation. Every reason's wire code is in `docs/design/close-codes.md`.
- **Rate limiting keys on the resolved client address, and both configuration paths agree.**
  `RateLimitMiddleware` no longer parses `X-Forwarded-For` itself: `RateLimitSubject::Ip`
  (and the IP fallback for `User` / `Tenant` / `ApiKey`) reads
  `IHttpContext::client_info().client_ip`, i.e. the value produced by the `ClientInfo`
  middleware (or the peer address when that middleware is not installed). Consequently
  `RateLimitMiddleware::from_policy` and the `RateLimit` configuration section now behave
  identically; previously the policy path hard-coded "do not trust forwarded headers"
  while the config path could trust them.
- **`RateLimit.TrustProxy` / `RateLimit.TrustedProxies` are legacy (ignored).**
  The keys are still accepted by serde (old appsettings do not fail to start) but the rate
  limiter ignores them and the host logs a startup warning. Migrate to
  `ClientInfo.TrustForwardedHeaders` / `ClientInfo.TrustedProxies`. Per the repository 2.x
  policy no new `#[deprecated]` attributes are added (downstreams build with
  `-D warnings`); the items are registered in `docs/design/deprecations.md` for the 3.0
  window, and `RateLimiter::with_trust_proxy` remains as a no-op compatibility shell.
- **Idempotency scope now includes the tenant, the query string and the
  `ClientInfo` client address; the scope encoding is injective.** The scope
  segment is `tenant:<tenant>:user:<sub>` when the request carries a tenant claim
  (`user:<sub>` otherwise); anonymous requests use the resolved client IP (not
  the raw peer). The canonical query string (`k=v&...`, sorted) is part of the
  scope, so `POST /x?mode=a` and `?mode=b` no longer replay each other. Every
  dynamic component is now percent-escaped (`%`/`:`/`?`/`&`/`=`), so a subject,
  tenant, path or query value containing a separator can no longer alias another
  request's scope. Ordinary values (`u-1`, `/api/orders`, `mode=a`) produce the
  same key as before, so keys in flight during the upgrade keep matching;
  pathological values intentionally use a new key. The middleware reserves with
  the explicit reservation lease (`Idempotency.LeaseSeconds`) while a completed
  response is retained for the caller's TTL, so a killed instance is retried
  quickly.
- **In-memory idempotency eviction prefers completed keys.** At `MaxTrackedKeys`
  the bounded store now evicts a completed entry first (its handler already ran; a
  later retry simply re-executes), then an expired entry, and only as a last resort
  an in-progress reservation. Previously the entry with the earliest expiry was
  evicted regardless of state, so a burst of new keys could drop live reservations
  before completed ones. Single-process semantics are unchanged.
- **A replayed idempotent response now includes the whitelisted response headers**
  (`Location`, `ETag`, `Last-Modified`, `Cache-Control`) captured with the stored
  body; previously a replay restored only status/content-type/content-encoding/body
  and dropped `Location`/`ETag`. See **Added** for the whitelist.
- **Legacy `RateLimit.TrustProxy` / `RateLimit.TrustedProxies` fail the startup
  in `Production`** (they are still ignored with a warning in
  Development/Test). Silently ignoring them behind a reverse proxy would collapse
  every client into the proxy address's bucket, which an attacker can drain.
  Migrate to `ClientInfo.TrustForwardedHeaders` / `ClientInfo.TrustedProxies`.
- **Idempotency keys are tenant-scoped and use the `ClientInfo` client address.**
  The scope segment is now `tenant:<tenant>:user:<sub>` when the request carries a
  tenant claim (`user:<sub>` otherwise), and anonymous requests use the
  `ClientInfo`-resolved client IP instead of the raw peer address. This closes a
  cross-tenant replay window when the same subject exists in several tenants and
  makes proxied anonymous traffic scope by real client rather than by proxy. Keys
  stored by a previous 2.7 instance are not reused after the upgrade (they expire
  with the configured TTL); no configuration change is required.
- **`ClientInfoMiddleware` delegates to `webx_core::client_info::resolve_client_info`.**
  Behavior (trusted proxy gate, forwarded chain, fallback to the peer) is unchanged.
- **docbit production sample** now configures `ClientInfo.TrustForwardedHeaders` /
  `ClientInfo.TrustedProxies` (loopback Nginx) instead of `RateLimit.TrustProxy`.
- **Documentation toolchain**: CI and `docs/rust-webx/book.toml` moved to mdBook v0.5.4
  (the `multilingual` key was removed; it defaulted to `false`).

#### Fixed

- **A failed `complete` releases the reservation.** If storing the response fails
  (database hiccup, column limit), the middleware now attempts `release` so the
  client can retry immediately instead of receiving `409` until the TTL expires.
- **In-memory replays now filter stored response headers to the whitelist.** The
  middleware only ever stores `Location`/`ETag`/`Last-Modified`/`Cache-Control`,
  but a custom `complete` can supply anything; the in-memory store now filters
  and lower-cases on replay exactly like the durable store, so a hand-written
  `Set-Cookie`/`Authorization` can never reach a replayed response.
- **A completion that lost its reservation is now logged at `warn` (EF store)**
  instead of `debug`, with the `key_hash` and the attempt token. A pattern of
  these means the handler outlived `Idempotency.LeaseSeconds` (the handler may
  run twice for one key) or a clock skew shortened the lease; the documentation
  explains the log meaning.
- **File/stream responses are no longer cached as empty bodies.** A `200` with
  `FileResult`/streaming content reports `has_body() == true` but exposes no
  bytes; caching it would replay `200` + `0` bytes. Such responses now release
  the key (SSE was already excluded).
- **IPv4-mapped IPv6 peers/hops are normalized to IPv4 for trusted-proxy resolution.**
  A dual-stack listener reports IPv4 peers as `::ffff:a.b.c.d`; that form is now
  compared in its IPv4 shape, so an IPv4 `ClientInfo.TrustedProxies` range keeps
  matching (previously forwarded headers were ignored and every client behind the
  proxy shared the proxy's rate-limit bucket), and `ClientInfo::from_peer` reports
  the canonical IPv4 client address. Covered by client_info unit tests.

#### Breaking

Accepted under the documented 2.x policy (registered in the `cargo-semver-checks`
allowlist and `docs/design/compatibility.md`); all items are mechanical to migrate.

- **The idempotency value types are now `#[non_exhaustive]`.**
  `IdempotentResponse` gained a required `headers` field *and* is now
  `#[non_exhaustive]`; `IdempotencyLease` and `IdempotencyBegin` are
  `#[non_exhaustive]` too (the lease type is new in 2.8). Migrate:
  * construct a response with
    `IdempotentResponse::new(status, content_type, content_encoding, body)` and add
    replayable headers with `.with_headers(Vec<(String, String)>)` (previously a
    struct literal with `headers: Vec::new()`);
  * construct a fencing token with `IdempotencyLease::new(token)` (previously a
    literal);
  * add a wildcard arm (`_ =>`) to any `match` on `IdempotencyBegin`.

  Reading fields is unaffected and `IIdempotencyStore` stays object-safe with
  default methods. Custom store implementations should persist/round-trip
  `headers` so a replay is header-identical; ignoring it is valid but silently
  loses `Location`/`ETag`/`Last-Modified`/`Cache-Control` on replay. The
  `#[non_exhaustive]` markers are what let 2.x keep adding state/metadata without
  another breaking release.
- **`IIdempotencyStore` lease methods take an explicit reservation lease.**
  `begin_lease` is now
  `begin_lease(&self, key, retention: Duration, lease: Duration)` and
  `complete_lease` takes the response `retention` (parameter renames are not
  breaking; the added `lease` argument is). Stores written against the pre-2.8
  trait are unaffected: the provided defaults still delegate to
  `begin`/`complete`/`release` with the retention period. The middleware always
  calls the lease variants with `lease = min(Idempotency.LeaseSeconds, retention)`.
- **`EfIdempotencyStore::with_lease` / `EfIdempotencyStore::DEFAULT_LEASE` were
  removed** (both were introduced in this unreleased 2.8 cycle): the reservation
  lease now comes from the caller (`Idempotency.LeaseSeconds`), so the store's
  own option was redundant and could silently disagree with the middleware. Use
  the `Idempotency.LeaseSeconds` configuration key (the constant lives in
  `webx_core::idempotency::DEFAULT_LEASE`).
- **`rust-webx-ef::idempotency::IdempotencyRecord` gained two nullable columns**
  (`attempt: Option<String>`, `headers: Option<String>`) for fencing tokens and
  replayable headers. Struct-literal constructions add `attempt: None, headers: None`;
  existing databases upgrade with the official rust-ef migration tooling (generate a
  migration from the new snapshot and run `ctx.migrate`). Both columns are nullable,
  so the change is additive at the SQL level and pre-upgrade rows keep working.

#### Verification

- `cargo test --workspace` green; new host end-to-end tests assert (a) two forwarded
  clients behind a trusted proxy get independent rate-limit buckets, (b) a direct client
  forging `X-Forwarded-For` is still limited by its peer address, (c) `from_policy` and
  `from_config` produce the same decisions and bucket keys, (d) without the `ClientInfo`
  middleware the limiter falls back to the peer, (e) legacy keys only produce a warning.
- Idempotency: 14 host unit tests (protocol, replayable-header whitelist filtering,
  lease-vs-retention expiry, lease fencing/reclaim, eviction priority, route
  allow-list boundaries, scope isolation/injective-encoding collision
  counterexamples, canonical-query injectivity) + 9 host integration tests
  (whitelisted response-header capture/replay order, lease token and
  `(retention, lease)` passed to the store with the retention cap, route allow-list
  passthrough, DI auto-discovery and explicit-wins ordering, legacy token-less
  store fallback, Production scope warning not failing startup) + the 3 umbrella
  end-to-end tests (replay, concurrent 409, invalid key).
- `rust-webx-ef` idempotency: 8 unit + 24 SQLite integration tests (replay, in-progress
  conflict, TTL reclaim for both states, release, purge/grace, binary body round-trip,
  failed-INSERT recovery, over-244-byte protocol key by digest, late
  completion/release discarded after expiry, stale-lease fencing, explicit lease
  honoured without an internal `min(ttl)` correction, legacy `begin` reservation,
  replayable-header round-trip and whitelist filtering, pre-2.8 rows with NULL
  `attempt`/`headers`) + 2 `#[ignore]` real-database tests (PostgreSQL/MySQL).
- `cargo semver-checks --package {rust-webx-core,rust-webx-engine,rust-webx-host,rust-webx}
  --baseline-rev v2.7.0` passes locally; the CI `semver` job now baselines v2.7.0
  (previously v2.1.0) and the `docs/design/*` compatibility documents agree.
- Real databases: the CI `realdb` job runs
  `cargo test -p rust-webx-ef --features postgres,mysql --tests -- --ignored`
  against `postgres:16` + `mysql:8` service containers (unique-key INSERT race
  fallback, conditional UPDATE/DELETE, Unix-seconds TTL columns, binary bodies).
  The providers are optional features, so default builds stay SQLite-only.
- `cargo clippy --workspace --all-targets -D warnings`, rustdoc `-D warnings`, MSRV
  1.95 and both feature-matrix checks green; both mdBook sites build with mdBook v0.5.4.
- `cargo audit`: no vulnerabilities (the committed lockfile refreshed `url` 2.5.8 ->
  2.5.9 for RUSTSEC-2026-0592); the remaining advisories are the allowed unmaintained
  warnings (chrono, rustls-pemfile).
- **2.8 observability/quality gates (this batch).** `cargo fmt --all --check`,
  `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test --workspace --no-fail-fast`, `RUSTDOCFLAGS="-D warnings" cargo doc` for
  core/engine/host and `scripts/check-docs.sh` are green. New coverage: wire harness 4,
  aggregated config validation 7, observability 3, close semantics 4, error-code
  registry 6, admission invariant metrics 4, fuzz logic 8 (stable-toolchain
  `cargo test --manifest-path fuzz/Cargo.toml --lib`). Local `scripts/conformance.sh`
  HTTP/1.1 matrix passes 9/9; h2spec 2.6.0 against the same process records the
  documented one-known-deviation baseline (invalid connection preface closes TCP
  without GOAWAY). Nightly cargo-fuzz linkage and the Linux HTTP/2 h2c matrix remain
  CI-only (Windows libFuzzer has no entry point; local Windows curl lacks nghttp2).
- **Cross-repo pairing with rust-ef 2.8.0.** `scripts/check-pairing-rust-ef.sh` builds
  this workspace with `[patch.crates-io]` overrides that point `rust-ef` /
  `rust-ef-sqlite` at a local rust-ef checkout (`RUST_EF_PATH`), then runs
  `cargo test -p rust-webx-ef`; the optional CI `pairing` job runs the same script only
  when configured (`vars.RUST_EF_PATH` / `vars.RUST_EF_REPO`, or the `rust_ef_ref`
  dispatch input). Release order is **rust-ef 2.8.0 first, rust-webx 2.8.0 second**.
  Evidence boundary: this proves the workspace and the EF adapter compile — and the EF
  adapter's SQLite tests pass — against the provided rust-ef tree; it does not verify
  the crates.io artifacts, that tree's semver gate, or real PostgreSQL/MySQL (covered
  by the real-database job).

### 简体中文

多实例加固版本：`rust-webx-ef` 新增持久化 `IIdempotencyStore`；请求幂等协议补齐（fencing token、
可重放响应头、路由白名单、DI 自动装配、显式预约租约）；转发头解析收敛为 `ClientInfo` 唯一入口，
限流改为读取其解析结果。API 以加法为主，破坏性变更收敛在幂等值类型与 store 协议：
`IdempotentResponse` 新增必填 `headers` 字段、`IdempotentResponse`/`IdempotencyLease`/
`IdempotencyBegin` 标记 `#[non_exhaustive]`、租约方法新增显式 lease 参数（见「破坏性变更」）。
除此之外的行为变化是 `RateLimit.TrustProxy` / `RateLimit.TrustedProxies` 旧键被忽略（启动时 warn）
与幂等 scope 改为单射转义（见「变更」）。

#### 新增

- **`Idempotency.AllowAnonymous`**（默认 `true`）：按需关闭匿名请求的幂等。匿名键按客户端 IP
  分域，公开接口上由 body 确定性推导的客户端键可能在同一 NAT/反代 IP 下互相重放，对外部署
  建议设为 `false`。
- **`Idempotency.Paths` / `Idempotency.SkipPaths`**（默认空）：把幂等中间件收敛到路径前缀，
  按路径分段边界匹配（`/api/orders` 命中 `/api/orders/123`，不命中 `/api/orders-archive`；
  末尾 `/` 忽略；`SkipPaths` 优先）。`Paths` 为空保持 2.8 之前「所有路径」的行为；范围外的
  请求在读 `Idempotency-Key` 之前直接放行，不产生存储往返。
- **幂等 fencing token 与显式预约租约** —— `webx_core::idempotency::IdempotencyLease`，以及三个
  带默认实现的 `IIdempotencyStore` 方法：`begin_lease(key, retention, lease)`（`Started` 时返回
  本次尝试的 token）、`complete_lease(key, lease, response, retention)` / `release_lease(key, lease)`
  （把 token 传回）。中间件一律调用租约变体，并传
  `lease = min(Idempotency.LeaseSeconds, retention)`，因此「租约过期后被重试抢占」的旧 owner
  迟到 `complete`/`release` 会被存储的 CAS（`attempt = ?`）拒绝，即使新租约仍然 live 也不会互相
  覆盖。默认实现退回无 token 的 `begin`/`complete`/`release` 并用 retention 作预约期，
  2.7 时代的 store 不改代码即可继续编译与工作（保留「TTL 必须大于 Handler 最坏耗时」的较弱保证）。
- **`Idempotency.LeaseSeconds`**（默认 60）：预约租约成为框架配置项，与 `Idempotency.TtlSeconds`
  （已完成响应的重放保留期）分离。崩溃的 Handler 在租约到期后即可被重试抢占，不必等完整保留期；
  中间件下传时以保留期为上限。宿主启动日志会同时打印两个生效时长。
- **`IdempotentResponse::{new, with_headers}`** —— 为已标记 `#[non_exhaustive]` 的幂等值类型提供
  构造器，自定义 store 无需结构体字面量即可构造响应（见「破坏性变更」）。
- **`Production` 下的 `Idempotency` 启动 warn**：`Enabled=true` + `AllowAnonymous=true`（默认）
  + 空 `Paths` 时，宿主打 warn——这时所有匿名写路径都按客户端 IP 重放，同一 NAT/反代后的客户端
  可能互相重放响应。行为不变（与 CORS/旧限流键的 fail-closed 风格不同）：只启用已认证主体幂等
  的部署可安全使用默认值。
- **`rust-webx-ef` 真库测试覆盖** —— `idempotency_realdb_test.rs`（可选 `postgres` / `mysql`
  feature，`#[ignore]`，由 `RUST_EF_PG_URL` / `RUST_EF_MYSQL_URL` 驱动）在真实 PostgreSQL/MySQL
  上跑 store 协议；新增 CI `realdb` job 用 `postgres:16` + `mysql:8` service 执行。两个 provider
  为可选依赖，默认构建/测试仍只用 SQLite。
- **可重放响应头** —— `IdempotentResponse.headers` 保存缓存响应的 `Location`、`ETag`、
  `Last-Modified`、`Cache-Control`（大小写不敏感白名单，保存/重放顺序一致），中间件在首次响应
  时捕获、重放时写回。`Set-Cookie`、`Authorization` 等凭据头永不捕获、永不重放。
- **Host 从 DI 自动发现幂等存储** —— `Idempotency.Enabled = true` 且未显式 `use_idempotency`
  时，Host 使用 DI 中注册的第一个 `dyn IIdempotencyStore`（例如 `EfIdempotencyStore`），
  都没注册才退回有界内存存储；显式 `use_idempotency(store, ttl)` 仍然优先。
- **`EfIdempotencyStore::with_max_body_bytes`**：store 按列容量限制响应 body（MySQL `BLOB`
  约 60 KiB，PG/SQLite 由中间件 `MaxBodyBytes` 决定），超限时释放预约而不是失败。预约租约不再是
  store 选项，而由中间件（`Idempotency.LeaseSeconds`）下传：store 完全按收到的 lease 写预约、
  按 retention 写已完成响应。
- **`rust-webx-ef::idempotency` — 基于 rust-ef 的持久化请求幂等。**
  `IdempotencyRecord` 实体（表 `webx_idempotency`，用 `register_idempotency_model` 注册到
  应用模型，建表/迁移走官方 rust-ef 工具）；`EfIdempotencyStore` 实现既有
  `IIdempotencyStore` 端口（`begin`/`complete`/`release` 以及租约变体）；`purge_expired` 与
  `IdempotencyHousekeeping`（`PeriodicBackgroundService`）负责 TTL 清理。store 持有应用的
  `Arc<DbContextOptions>`，每次操作开短生命周期 `DbContext`，因此在 `HostBuilder::build()`
  之前即可构造并用 `use_idempotency(store, ttl)` 装配，也可注册到 DI 后由
  `Idempotency.Enabled` 自动发现。跨实例正确性靠主键唯一 + CAS 租约抢占
  （`UPDATE ... WHERE key_hash = ? AND expires_at <= ?`）：已完成且未过期的键重放
  status/content-type/content-encoding/可重放响应头/body（二进制安全）；进行中的键返回
  `InProgress`（409）；过期键恰好一个实例抢占成功。每次抢占写入新的 `attempt` fencing
  token；`complete_lease`/`release_lease` 的 CAS 增加 `attempt = ?` 并在成功后清空，
  因此被回收的旧尝试迟到完成/release 是 no-op，不会覆盖新 owner。已完成响应把可重放响应头
  以 JSON 存进 `headers` 列。两列都是**可空**列（旧行继续可用；升级走官方 rust-ef 迁移工具，
  无需手写 DDL）。
  详见 `docs/rust-webx/11-production/idempotency.md`「数据库持久化（多实例）」。
- **`webx_core::client_info` — 共享可信代理解析。**
  `IpCidr`（`parse`/`contains`）、`client_from_forwarded_for`（最右侧非可信代理 hop）、
  `resolve_client_info`（对端 + 转发链 + `X-Real-IP`，按可信代理策略）提升到 core，
  所有中间件用同一套解析。
- **启动期配置聚合校验**（`webx_host::config_validation`）：`HostBuilder::try_build`
  一次性收集全部 `AppOptions`/Production 守卫违规，按 section+key 排序后以一条
  `Error::Di` 返回（`ConfigViolation { section, key, message }`、`validate_options`、
  `format_violations`），不再“第一个非法键就退出”；既有规则与默认值不变。
- **进程内 wire 测试基座**（`TestHost::connect_wire`）：把一条已连接的双端流交给真实
  engine 的 hyper/路由/中间件/错误写入/排空路径，不绑定端口；覆盖 HTTP/1.1 keep-alive、
  h2c prior knowledge、SSE 字节与畸形请求。engine 新增 `Server::serve_stream` 作为
  传输无关接缝；验收见 `crates/webx/tests/wire_harness_test.rs`。
- **cargo-fuzz 语料**（`fuzz/`，独立 workspace，不进入发布）：6 个 target——keyset
  cursor 解码、配置 JSON 绑定、ClientInfo/`X-Forwarded-For` 解析、`ProblemDetails`
  JSON、文件名净化、事件线格式——提交种子语料、稳定工具链不变量测试，以及 nightly
  `.github/workflows/fuzz.yml`。
- **稳定的观测契约**（`webx.http` / `webx.connection`）：DEBUG span 树
  （`http.server.request`、`auth.authenticate`、`http.route_match`、`http.handler`、
  `http.binding`、`http.response_write`）与 INFO `connection.opened`/
  `connection.closed` 事件；span/事件名与字段作为兼容性契约写入
  `docs/design/observability-contract.md`（DEBUG 级保证默认路径零分配增量）。
- **统一关闭语义**：`webx_core::realtime::CloseReason`（`ClientClosed`/
  `ServerShutdown`/`SessionCompleted`/`IdleTimeout`/`LifetimeExceeded`/`TokenExpired`/
  `ProtocolError`/`Internal`）、`IConnection::close_reason()`、
  `ShutdownToken::is_draining()`；WebSocket 关闭路径与 SSE `StreamEnd` 统一映射，
  线协议码表见 `docs/design/close-codes.md`。
- **错误码注册表**（`webx_core::error_codes`）：`ErrorCodeSpec`/`ERROR_CODES`/
  `FALLBACK_STATUS` 登记 22 条稳定的 `problem+json` `code`；测试把每个 `Error`
  变体与 `default_code_for_status` 绑定到注册表，未登记的新 code 会让 CI 失败；
  `type` URI 约定见 `docs/design/error-codes.md`。
- **准入不变量指标**（`/metrics`）：新增 `engine_admission_active_ratio`、
  `engine_admission_invariant_violations`、`engine_admission_invariant_violations_total`、
  `engine_admission_shutting_down`；engine 暴露 `ServerStats`/
  `AdmissionStats::snapshot()`，permit/wait 记账不变量被违反时只告警一次。
  见 `docs/rust-webx/11-production/metrics.md`。
- **互操作门禁**（`scripts/conformance.sh` + `stability.yml` 的 `conformance` job）：
  外部客户端矩阵覆盖 HTTP/1.1 + HTTP/2 h2c（200/400/401/413/415 + problem+json
  信封）与可选、有界的 h2spec；h2-over-TLS ALPN 仍由 `http2_test.rs` 覆盖。
- **传输端口设计**（`docs/design/transport-port.md`）：HTTP/3/WebTransport 端口草案
  （`IHttpTransport`）、`EngineContext::from_parts`/`serve_stream` 接缝、quiche 与
  quinn 取舍，以及“可运行 H3 server 属需求驱动的 3.0 工作、2.x 只加性”的明确决策。
- **仅 Development 的 TLS 密钥日志**：`APP_ENV=Development` 且设置 `SSLKEYLOGFILE` 时，
  框架给 rustls 挂上标准 key logger，便于 Wireshark 解密本机 TLS 流量
  （`webx_engine::tls::with_key_log` / `key_logging_allowed`）。`Production` 忽略该变量
  （只告警一次）；该文件等同凭据，不得随镜像发布或进日志采集。见
  `docs/rust-webx/11-production/cors-tls-health.md`。

#### 变更

- **WebSocket 会话在主机排空时显式收尾。** WS 会话现在与自身 idle/lifetime/token 过期
  截止时间一起 `select` 主机 `ShutdownToken`：排空一开始立即发送 close code `1001`
  （"server shutting down"），而不是等到排空预算耗尽被 abort；此时 Handler future 会被
  drop（与 SSE `on_server_shutdown` 对齐）。`IConnection::close_reason()` 报告会话结束原因，
  `ShutdownToken::is_draining()` 让 Handler 区分“排空”与“取消”。每种原因的 wire code
  见 `docs/design/close-codes.md`。
- **限流按已解析客户端地址计桶，两条配置路径行为一致。**
  `RateLimitMiddleware` 不再自己解析 `X-Forwarded-For`：`RateLimitSubject::Ip`
  （以及 `User`/`Tenant`/`ApiKey` 的 IP 回退）读取
  `IHttpContext::client_info().client_ip`，即 `ClientInfo` 中间件的解析结果（未安装该
  中间件时即连接对端地址）。因此 `RateLimitMiddleware::from_policy` 与 `RateLimit`
  配置节现在行为一致；此前 policy 路径固定不信任转发头，而配置节路径可信任。
- **`RateLimit.TrustProxy` / `RateLimit.TrustedProxies` 变为 legacy（被忽略）。**
  serde 仍接受旧配置（旧 appsettings 不会启动失败），但限流器忽略并在宿主启动时
  打 warn。迁移到 `ClientInfo.TrustForwardedHeaders` / `ClientInfo.TrustedProxies`。
  按仓库 2.x 政策不新增 `#[deprecated]` 属性（下游常以 `-D warnings` 构建）；两项登记在
  `docs/design/deprecations.md` 的 3.0 窗口，`RateLimiter::with_trust_proxy` 保留为
  no-op 兼容壳。
- **幂等 scope 进入租户、查询串与 `ClientInfo` 客户端地址，且编码改为单射。**
  请求带 tenant claim 时 scope 为 `tenant:<tenant>:user:<sub>`（否则 `user:<sub>`）；匿名请求用
  解析后的客户端 IP（不再用原始对端地址）。规范化查询串（`k=v&...`，排序）进入 scope，
  `POST /x?mode=a` 与 `?mode=b` 不再互相重放。各动态段现在做百分号转义
  （`%`/`:`/`?`/`&`/`=`），主体/租户/路径/查询值里带分隔符也不再可能与另一个请求产生相同键；
  普通取值（`u-1`、`/api/orders`、`mode=a`）的键与升级前一致，在途键继续命中，异常取值会有意
  使用新键。预约使用显式租约（`Idempotency.LeaseSeconds`），完成写入使用调用方 TTL 作为保留期。
- **内存幂等存储在满额时优先淘汰已完成条目。** 达到 `MaxTrackedKeys` 时按优先级淘汰：先已
  完成条目（Handler 已执行过，后续重试重新执行即可），其次过期条目，最后才淘汰进行中的预约。
  此前的实现一律淘汰最早过期者，突发新键可能先丢掉仍 live 的预约。单进程语义不变。
- **幂等响应重放现在包含白名单响应头**（`Location`、`ETag`、`Last-Modified`、
  `Cache-Control`），此前只重放状态码/content-type/content-encoding/body 并丢弃
  `Location`/`ETag`。白名单见「新增」。
- **`RateLimit.TrustProxy` / `RateLimit.TrustedProxies` 在 Production 模式启动失败**
  （Development/Test 仍忽略并 warn）。反代后静默忽略会把所有客户端塌缩到代理地址的
  一个桶，攻击者可轻松打满；请迁移到 `ClientInfo.TrustForwardedHeaders` /
  `ClientInfo.TrustedProxies`。
- **幂等键按租户隔离，匿名主体使用 `ClientInfo` 解析后的客户端地址。**
  请求带 tenant claim 时 scope 段为 `tenant:<tenant>:user:<sub>`（否则 `user:<sub>`）；
  匿名请求用 `ClientInfo` 解析出的客户端 IP（替代原始对端地址）。这修掉了「同一用户
  存在于多个租户时按 sub 跨租户重放」的窗口，也让反代后的匿名流量按真实客户端而不是
  代理地址隔离。升级前 2.7 实例写入的键不会被复用（按配置 TTL 自然过期），无需改配置。
- **`ClientInfoMiddleware` 改为调用 `webx_core::client_info::resolve_client_info`。**
  行为（可信代理门控、转发链、回退对端）不变。
- **docbit 生产示例**改用 `ClientInfo.TrustForwardedHeaders` /
  `ClientInfo.TrustedProxies`（本机 Nginx），不再使用 `RateLimit.TrustProxy`。
- **文档工具链**：CI 与 `docs/rust-webx/book.toml` 升到 mdBook v0.5.4（移除
  `multilingual` 键，其原值即默认 false）。

#### 修复

- **`complete` 失败时释放预约。** 存储响应失败（DB 抖动/列上限）时，中间件会再尝试 `release`，
  客户端可立即重试，而不是在 TTL 内一直收到 409。
- **文件/流式响应不再被当作空 body 缓存。** `FileResult`/流式内容 `has_body() == true` 但
  `body_bytes()` 为空，缓存会重放 `200` + 0 字节；现在释放键（SSE 此前已排除）。
- **内存 store 重放时也按白名单过滤响应头。** 中间件只会存
  `Location`/`ETag`/`Last-Modified`/`Cache-Control`，但自定义 `complete` 可能写入任意头；
  内存 store 现在与持久化 store 一致，在重放时过滤并把名字规范为小写，
  `Set-Cookie`/`Authorization` 之类不会再出现在重放响应里。
- **完成写入丢失预约时改为 warn（EF store）**（之前是 debug），日志带 `key_hash` 与本次
  attempt token。频繁出现说明 Handler 超过 `Idempotency.LeaseSeconds`（同一键可能执行两次）
  或时钟偏差缩短了租约；文档写明了日志含义与处置方式。
- **IPv4-mapped IPv6 对端/hop 在可信代理解析中归一为 IPv4。** 双栈监听会把 IPv4 对端
  报告为 `::ffff:a.b.c.d`；现在按 IPv4 形态比较，IPv4 的 `ClientInfo.TrustedProxies`
  网段继续命中（此前会忽略转发头，导致代理后所有客户端共享代理地址的限流桶），
  `ClientInfo::from_peer` 也报告归一后的 IPv4 客户端地址。有 client_info 单元测试覆盖。

#### 破坏性变更

按仓库 2.x 已文档化破坏性变更政策接受（登记在 `cargo-semver-checks` allowlist 与
`docs/design/compatibility.md`）；以下各项都是机械迁移。

- **幂等值类型标记 `#[non_exhaustive]`。** `IdempotentResponse` 新增必填 `headers` 字段**并且**
  标记 `#[non_exhaustive]`；`IdempotencyLease`（2.8 新增）与 `IdempotencyBegin` 同样标记。
  迁移方式：
  * 用 `IdempotentResponse::new(status, content_type, content_encoding, body)` 构造响应，
    再用 `.with_headers(Vec<(String, String)>)` 附加可重放头（替代结构体字面量 +
    `headers: Vec::new()`）；
  * 用 `IdempotencyLease::new(token)` 构造围栏令牌（替代字面量）；
  * `match IdempotencyBegin` 补 `_` 通配分支。

  读取字段不受影响；`IIdempotencyStore` 仍对象安全且方法有默认实现。自定义 store 应持久化并
  原样返回 `headers`，否则重放会静默丢失 `Location`/`ETag`/`Last-Modified`/`Cache-Control`
  （仍可工作，只是不完整）。这些标记让 2.x 后续继续加状态/元数据时不再产生破坏性版本。
- **`IIdempotencyStore` 租约方法新增显式预约租约参数。** `begin_lease` 变为
  `begin_lease(&self, key, retention: Duration, lease: Duration)`，`complete_lease` 接收响应的
  `retention`（参数改名不破坏；新增 `lease` 参数是破坏性变更）。按 2.7 之前 trait 编写的 store
  不受影响：默认实现仍用 retention 委托 `begin`/`complete`/`release`。中间件始终以
  `lease = min(Idempotency.LeaseSeconds, retention)` 调用租约变体。
- **移除 `EfIdempotencyStore::with_lease` / `EfIdempotencyStore::DEFAULT_LEASE`**（二者都是本次
  未发布的 2.8 周期新增）：预约租约改由调用方（`Idempotency.LeaseSeconds`）决定，store 自己的
  选项既冗余又可能与中间件不一致。改用 `Idempotency.LeaseSeconds` 配置键；常量在
  `webx_core::idempotency::DEFAULT_LEASE`。
- **`rust-webx-ef::idempotency::IdempotencyRecord` 新增两个可空列**
  （`attempt: Option<String>`、`headers: Option<String>`），分别用于 fencing token 与可重放
  响应头。结构体字面量构造补 `attempt: None, headers: None`；已有数据库用官方 rust-ef 迁移
  工具升级（从新快照生成迁移并执行 `ctx.migrate`）。两列均可空，SQL 层是加性变更，升级前的
  行继续可用。

#### 验证

- `cargo test --workspace` 全绿；新增 host 端到端测试断言：(a) 可信代理后两个转发
  客户端各自独立限流桶；(b) 直连客户端伪造 `X-Forwarded-For` 仍按对端地址限流；
  (c) `from_policy` 与 `from_config` 决策与桶键一致；(d) 无 `ClientInfo` 中间件时回退
  对端；(e) 旧配置键只产生 warn。
- 幂等：14 个 host 单元测试（协议、重放头白名单过滤、租约/保留期过期、租约 fencing/抢占、
  淘汰优先级、路由白名单边界、scope 隔离与单射编码碰撞反例、查询串单射）+ 9 个 host 集成测试
  （白名单响应头捕获/重放顺序、传给 store 的 token 与 `(retention, lease)` 及 retention 截断、
  路由白名单直通、DI 自动发现与显式优先、旧 token-less store 默认实现回落、Production scope
  warn 不致启动失败）+ 3 个 umbrella 端到端测试（重放、并发 409、非法 key）。
- `rust-webx-ef` 幂等：8 个单元测试 + 24 个 SQLite 集成测试（重放、进行中冲突、两种状态的 TTL
  抢占、release、purge/grace、二进制 body 往返、失败 INSERT 恢复、>244 字节协议键走摘要、
  过期后的迟到 complete/release 被丢弃、旧 token fencing、显式 lease 不被内部 `min(ttl)` 纠正、
  旧 `begin` 预约期、可重放响应头往返与白名单过滤、2.8 之前 `attempt`/`headers` 为 NULL 的旧行）
  + 2 个 `#[ignore]` 真库测试（PostgreSQL/MySQL）。
- `cargo semver-checks --package {rust-webx-core,rust-webx-engine,rust-webx-host,rust-webx}
  --baseline-rev v2.7.0` 本地通过；CI `semver` job 的基线由 v2.1.0 升为 v2.7.0，
  `docs/design/*` 兼容性文档同步更新。
- 真库：CI `realdb` job 用 `postgres:16` + `mysql:8` service 运行
  `cargo test -p rust-webx-ef --features postgres,mysql --tests -- --ignored`
  （唯一键 INSERT 竞争回落、条件 UPDATE/DELETE、Unix 秒 TTL 列、二进制 body）。
  两个 provider 是可选 feature，默认构建仍只用 SQLite。
- `cargo clippy --workspace --all-targets -D warnings`、rustdoc `-D warnings`、MSRV
  1.95 与 feature 矩阵检查全绿；两个 mdBook 站点均可用 mdBook v0.5.4 构建。
- `cargo audit` 无漏洞（提交的 lockfile 把 `url` 2.5.8 升到 2.5.9，对应
  RUSTSEC-2026-0592）；剩余为允许的 unmaintained 告警（chrono、rustls-pemfile）。
- **2.8 观测/质量门禁（本批）**：`cargo fmt --all --check`、
  `cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo test --workspace --no-fail-fast`、core/engine/host 的
  `RUSTDOCFLAGS="-D warnings" cargo doc` 与 `scripts/check-docs.sh` 全绿。新增覆盖：
  wire harness 4、配置聚合校验 7、观测量 3、关闭语义 4、错误码注册表 6、准入不变量
  指标 4、fuzz 逻辑 8（稳定工具链
  `cargo test --manifest-path fuzz/Cargo.toml --lib`）。本机 `scripts/conformance.sh`
  的 HTTP/1.1 矩阵 9/9 通过；h2spec 2.6.0 对同一进程测得已登记的单条已知偏差基线
  （非法 connection preface 时关闭 TCP 而未发 GOAWAY）。nightly cargo-fuzz 链接与
  Linux HTTP/2 h2c 矩阵仍只在 CI 验证（Windows libFuzzer 无入口点；本机 Windows curl
  无 nghttp2）。
- **与 rust-ef 2.8.0 的跨仓配对**：`scripts/check-pairing-rust-ef.sh` 用
  `[patch.crates-io]` 把 `rust-ef` / `rust-ef-sqlite` 指向本地 rust-ef checkout
  （`RUST_EF_PATH`）后编译本工作区，并执行 `cargo test -p rust-webx-ef`；可选 CI
  `pairing` job 仅在配置了 `vars.RUST_EF_PATH` / `vars.RUST_EF_REPO` 或
  `rust_ef_ref` dispatch 输入时运行同一脚本。发布顺序为**先 rust-ef 2.8.0、
  后 rust-webx 2.8.0**。证据边界：证明本工作区与 EF 适配层能针对给定 rust-ef
  源码树编译、且适配层的 SQLite 测试通过；不证明 crates.io 已发布制品、该源码树
  的 semver 门禁，也不覆盖真库 PostgreSQL/MySQL（由真库 job 覆盖）。

---

## [2.7.0] — 2026-11-22

> **English** · **简体中文** · 迁移指南：[docs/rust-webx/16-migration/upgrade-to-2.9.1.md](docs/rust-webx/16-migration/upgrade-to-2.9.1.md)

### English

Payment domain release. New opt-in `crates/payment/` group: one provider-neutral port for
Stripe, Alipay, WeChat Pay APIv3, PayPal, Adyen and Square, plus a rust-ef webhook inbox.
No framework crate or umbrella crate links a payment adapter; no provider SDK and no second
HTTP stack is introduced.

#### Added

- **`rust-webx-pay`** — `Money` (integer minor units + ISO 4217 exponent table),
  normalized statuses/refunds/events, `IPaymentProvider` + `IPaymentWebhookVerifier`,
  raw-body `PaymentWebhook`, the `Payments` runtime (TTL cache, single-flight,
  invalidation), `PaymentScope` (provider/tenant/account), `AccountSet` (multi-account),
  `IPaymentServiceFactory`/`IPaymentProviderFactory`/`IPaymentProviderBuilder` for
  runtime/DB-driven configuration, provider-specific ACKs and `PaymentError → webx::Error`
  mapping (`Unavailable` → 503).
- **Adapters** — `rust-webx-pay-stripe` (PaymentIntents/Checkout, refunds,
  `Stripe-Signature`), `-alipay` (page/wap/app/precreate, RSA2 signing, notify
  verification in public-key/certificate mode), `-wechatpay` (APIv3 request signing,
  platform-certificate/public-key verification, AEAD resource decryption), `-paypal`
  (Orders v2, OAuth2 token cache, verify-webhook-signature), `-adyen` (Checkout
  payments/captures/cancels/refunds, HMAC notifications), `-square` (Payments/Refunds,
  Payment Links, HMAC notifications). Each exposes `add_*()` (runtime config from its
  `IOptionsMonitor` section) and `add_*_with(options)` (static), plus a provider
  factory/builder; there is no `add_payments()` or `add_*_from_config()`.
- **`rust-webx-pay-ef`** — durable webhook inbox on rust-ef: unique `(provider,
  dedupe_key)`, lease-based claim, exponential backoff and dead-letter, drained by a
  `PeriodicBackgroundService`.
- **Multi-account / service-provider mode** — several merchant accounts per adapter,
  selection through `PaymentScope::account`, tenant through `PaymentScope::tenant`, and an
  account-scoped webhook route using the same `PaymentWebhook` type.
- **`payment_webhook!`** — generates the application-local request type Rust's orphan
  rule requires for `IRequest<Response>`, binds the raw body and declares the route; the
  handler stays application code. One type/macro handles both plain and account-scoped
  callbacks.
- **Frontend payment catalog** — `PaymentOption`/`PaymentFlowKind` plus
  `Payments::payment_options(_for)` list the currently enabled provider/account/method/flow
  combinations with display metadata (`provider_name`, `display_name`, `description`, `icon`
  key, `brand_color`, `sort_order`) and public client config (Stripe publishable key, Adyen
  client key, PayPal client id, Square application id, Alipay/WeChat app id). Secrets are
  never included.
- **`IHttpRequest::header_pairs()`** — object-safe, zero-copy header enumeration in
  `rust-webx-core`, implemented by the engine; signature schemes can read headers whose
  names are only known to the adapter.
- **`WebSocketLimits` lifetime bounds** — `with_max_connection_lifetime` closes a session
  at an absolute deadline (`1001`, traffic never extends it) and `close_at_token_expiry()`
  closes it when the upgrade token's `exp` passes (`1008`); the earlier deadline wins.
- **Realtime resume** — `IRealtimeEventStore` contract (`RealtimeEvent`,
  `ResumeRequest`, `ResumeFrame`) with an in-memory default (bounded per-subscription
  retention), registered for WebSocket hosts and replaceable with
  `HostBuilder::use_realtime_event_store`; `IConnectionRegistry` gains
  `user_connection_count`/`room_connection_count`/`tenant_connection_count`.
- **Presence transitions** — `IPresenceObserver` + `PresenceTransition`
  (`PresenceDirection`, `is_first`/`is_last`) delivered atomically from
  `register_observed`/`unregister_observed` and wired with
  `HostBuilder::use_presence_observer`, so online/offline announcements never need
  app-side connection counting.
- **`rust-webx-ef`** — new opt-in ORM-boundary crate (`crates/ef/webx`):
  sanitized `EFError → webx::Error` mapping (`map_ef_error`, `EfResultExt::map_ef`)
  with the 404/400/409/503/500 contract; core/umbrella still never link `rust-ef`,
  and the reference apps now re-export the shared mapper instead of duplicating it.
- **Notification ports** — `IEmailSender`/`ISmsSender` with `EmailMessage`/`SmsMessage`
  shape validation, `HostBuilder::use_email_sender`/`use_sms_sender`, and bounded
  `InMemoryEmailSender`/`InMemorySmsSender` capture senders for tests and local
  development. No sender is registered by default: a missing adapter fails at DI
  resolution instead of silently dropping messages.
- **At-rest secret protection** — `ISecretProtector` (`protect`/`unprotect`,
  `active_key_id`) with `AesGcmSecretProtector` (AES-256-GCM, self-describing
  `webx1:<key-id>:…` ciphertext, rotatable key ring loaded from `ISecretStore`,
  fail-closed on tamper/unknown key) and `HostBuilder::use_secret_protector`.
- **Advisory locks** — `IAdvisoryLock` (`AdvisoryLease`, `try_acquire` / `release` /
  `renew`, contention as `None`, expired leases reclaimable) with
  `HostBuilder::use_advisory_lock`, the process-local `InMemoryAdvisoryLock`, and
  `rust-webx-redis`'s `RedisAdvisoryLock` (`add_redis_advisory_lock`, `SET NX PX`
  plus compare-and-delete/extend Lua). No lock is registered by default.
- **Rate-limit policies** — `RateLimitPolicy` / `RateLimitRule` / `RateLimitRoute`
  / `RateLimitSubject` (exact > longest prefix > any; IP, user, tenant and API-key
  subjects with an IP fallback for anonymous traffic), installed after
  authentication with `HostBuilder::use_rate_limit_policy`; `use_rate_limiter`
  registers an explicit `IRateLimiter` for the pre-auth middleware. The 429
  contract (`Retry-After` + `problem+json`) is unchanged.
- **Request idempotency** — `Idempotency-Key` middleware over `IIdempotencyStore`
  (`begin` / `complete` / `release`), the bounded process-local
  `InMemoryIdempotencyStore`, `HostBuilder::use_idempotency` and an `Idempotency`
  configuration section. Retries replay the stored 2xx response
  (`Idempotency-Replayed: true`), concurrent duplicates get `409` + `Retry-After`,
  and non-2xx/oversized/streaming responses release the key.
- **Business metrics on `/metrics`** — `IMeter::snapshot()` (default empty) with
  `MetricSample`/`MetricKind`; `MemoryMeter` now stores structured series and
  enforces a cardinality cap (`Metrics.MaxSeries`, `with_max_series`,
  `dropped_series`). A metrics-enabled host registers a bounded `MemoryMeter` by
  default (an application `use_meter` wins) and `/metrics` renders application
  counters/gauges/histograms (histograms as `_count`/`_sum` summaries).
- **Transactional outbox** — new opt-in starter crate `rust-webx-outbox-ef`
  (`crates/outbox/ef`): the `OutboxMessage` entity + `register_outbox_model`,
  same-transaction `enqueue_outbox`/`enqueue_outbox_with_id` (a duplicate id is a
  `UniqueViolation`), the `IOutbox` lease-claim port, and an `OutboxDispatcher`
  (`PeriodicBackgroundService`) that dispatches rows through the process's
  `EventDispatcher` with exponential backoff, dead-lettering (including events
  with no handler) and retention cleanup. Registered with `add_outbox`.
- **`ClientInfo` request binding** — `#[fromclient] client: ClientInfo` binds the
  listener peer address plus trusted `X-Forwarded-For` resolution
  (`peer_addr` / `client_ip` / `forwarded_for`; the chain stays empty unless
  forwarding is trusted). A `ClientInfo` config section
  (`TrustForwardedHeaders`, `TrustedProxies`) drives a host middleware that
  resolves the right-most untrusted hop before authentication and binding.
- **Keyset pagination** — `KeysetRequest` (`cursor` + `page_size`, defaults and
  clamping like offset pagination, `decoded()`), the opaque `Cursor` codec
  (base64url JSON sort-key components, 4 KiB limit, typed `CursorError` → 400),
  and `CursorPage<T>` (`items` / `cursor` / `has_more`; `from_rows` derives an
  exact `has_more` from one extra fetched row). Offset `PagedRequest` /
  `PagedResult` remain unchanged.
- **Declarative request validation** — `#[validate(...)]` on `WebxRequestMeta`
  fields (`length`, `range`, `email`, `custom`) is expanded at compile time and
  runs after binding; failures land in the same `400 problem+json` `errors` map
  as binding errors. The same rules emit `ParamMeta::constraints`, so generated
  OpenAPI schemas carry `minLength` / `maxLength` / `minItems` / `maxItems` /
  `minimum` / `maximum` / `format: "email"`.
- **Instance-level authorization helpers** — `RequestUser::require_owner(owner_id)`
  and `require_same_tenant(tenant_id)` turn the authenticated identity into the
  401/403 decision (anonymous → 401; mismatch → 403 with a message that does not
  disclose the owner/tenant), while the resource lookup and ownership check stay
  in the handler.
- **MFA login-flow recipe** — `crates/auth/mfa/tests/login_flow_test.rs` pins the
  documented two-step issuance: a password-only token cannot satisfy a step-up,
  a replayed TOTP step is rejected, and recovery codes are single use.
- **Multi-instance presence recipe** — the WebSocket handbook now spells out the
  two supported patterns (shared presence store for authoritative counts, or
  `PresenceTransition` events for eventually-consistent counts) without
  introducing a second pub/sub.

#### Changed

- Workspace version `2.6.0` → `2.7.0` (all internal `=2.6.0` pins moved together).

### 简体中文

支付领域发布。新增按需引入的 `crates/payment/` 组：Stripe、支付宝、微信支付 APIv3、PayPal、
Adyen、Square 共用一套与供应商无关的端口，并提供基于 rust-ef 的回调 inbox。框架 crate 与
umbrella 均不链接支付适配器；不引入服务商 SDK，也不引入第二套 HTTP 栈。

#### 新增

- **`rust-webx-pay`** — `Money`（最小单位整数 + ISO 4217 指数表）、规范化的状态/退款/事件、
  `IPaymentProvider` + `IPaymentWebhookVerifier`、原始 body 的 `PaymentWebhook`、
  `Payments` 运行时（TTL 缓存、单飞、失效）、`PaymentScope`（provider/tenant/account）、
  多账户 `AccountSet`、`IPaymentServiceFactory`/`IPaymentProviderFactory`/
  `IPaymentProviderBuilder`（运行时/DB 配置）、各供应商 ACK，以及
  `PaymentError → webx::Error` 映射（`Unavailable` → 503）。
- **适配器** — `rust-webx-pay-stripe`（PaymentIntents/Checkout、退款、`Stripe-Signature`）、
  `-alipay`（page/wap/app/precreate、RSA2 签名、公钥/证书模式异步通知验签）、
  `-wechatpay`（APIv3 请求签名、平台证书/公钥验签、AEAD 资源解密）、`-paypal`
  （Orders v2、OAuth2 令牌缓存、verify-webhook-signature）、`-adyen`（Checkout
  payments/captures/cancels/refunds、HMAC 回调）、`-square`（Payments/Refunds、
  Payment Links、HMAC 回调）。每个适配器提供 `add_*()`（运行时读取配置节）与
  `add_*_with(options)`（静态），并注册 provider factory/builder；不再有
  `add_payments()`/`add_*_from_config()`。
- **`rust-webx-pay-ef`** — rust-ef 持久化回调 inbox：`(provider, dedupe_key)` 唯一、
  租约领取、指数退避与死信，由 `PeriodicBackgroundService` 消费。
- **多账户/服务商模式** — 一个适配器多商户账户；账户用 `PaymentScope::account` 选择，
  租户用 `PaymentScope::tenant`；账户级回调复用同一个 `PaymentWebhook` 类型。
- **`payment_webhook!`** — 生成应用本地请求类型（满足 Rust 孤儿规则）、绑定原始 body
  并声明路由；业务 Handler 仍写在应用里。单一类型/宏同时覆盖普通与账户级回调。
- **前端支付方式目录** — `PaymentOption`/`PaymentFlowKind` 与
  `Payments::payment_options(_for)` 返回当前启用的 provider/account/method/flow，包含
  展示元数据（`provider_name`、`display_name`、`description`、`icon` key、`brand_color`、
  `sort_order`）及公开客户端配置（Stripe publishable key、Adyen client key、PayPal
  client id、Square application id、支付宝/微信 app id）；绝不包含密钥。
- **`IHttpRequest::header_pairs()`** — `rust-webx-core` 新增对象安全、零拷贝的请求头枚举，
  由 engine 实现；验签代码可读取只有适配器才知道名字的请求头。
- **`WebSocketLimits` 生命周期上限** — `with_max_connection_lifetime` 在绝对期限关闭会话
  （`1001`，入站流量不续期）；`close_at_token_expiry()` 让会话在升级令牌 `exp` 到期时关闭
  （`1008`）；两者取较早者。
- **实时续传** — `IRealtimeEventStore` 契约（`RealtimeEvent`、`ResumeRequest`、`ResumeFrame`）
  与进程内存默认实现（按 subscription 有界保留）；WebSocket 宿主自动注册，可用
  `HostBuilder::use_realtime_event_store` 换成共享实现；`IConnectionRegistry` 新增
  `user_connection_count`/`room_connection_count`/`tenant_connection_count`。
- **presence 原子转移** — `IPresenceObserver` + `PresenceTransition`（`PresenceDirection`、
  `is_first`/`is_last`）由 `register_observed`/`unregister_observed` 在注册表锁内计算并交付，
  用 `HostBuilder::use_presence_observer` 接入；上线/下线广播不再需要业务侧数连接。
- **`rust-webx-ef`** — 新增按需 ORM 边界 crate（`crates/ef/webx`）：脱敏的
  `EFError → webx::Error` 映射（`map_ef_error`、`EfResultExt::map_ef`，覆盖
  404/400/409/503/500 契约）；core/umbrella 仍不链接 `rust-ef`，参考应用改为
  re-export 共享映射，不再各自复制。
- **通知端口** — `IEmailSender`/`ISmsSender` 与 `EmailMessage`/`SmsMessage` 形状校验；
  `HostBuilder::use_email_sender`/`use_sms_sender` 注册适配器；测试与本地开发用有界
  `InMemoryEmailSender`/`InMemorySmsSender` 捕获实现。默认不注册发送器：缺适配器在 DI
  解析阶段失败，而不是静默吞信。
- **静态密钥保护** — `ISecretProtector`（`protect`/`unprotect`、`active_key_id`）与
  `AesGcmSecretProtector`（AES-256-GCM、自描述 `webx1:<key-id>:…` 密文、可轮换 key ring
  从 `ISecretStore` 加载、篡改/未知 key 失败关闭），用 `HostBuilder::use_secret_protector`
  注册；默认不注册，避免明文静默落库。
- **分布式锁** — `IAdvisoryLock`（`AdvisoryLease`、`try_acquire`/`release`/`renew`，冲突返回
  `None`、过期租约可回收）与 `HostBuilder::use_advisory_lock`；进程内 `InMemoryAdvisoryLock`
  用于测试/单节点，`rust-webx-redis` 提供 `RedisAdvisoryLock`（`add_redis_advisory_lock`，
  `SET NX PX` + compare-and-delete/extend Lua）。默认不注册任何锁。
- **限流策略层** — `RateLimitPolicy`/`RateLimitRule`/`RateLimitRoute`/`RateLimitSubject`
  （exact > 最长 prefix > Any；Ip/User/Tenant/ApiKey 主体，匿名流量回退 IP），在鉴权之后
  用 `HostBuilder::use_rate_limit_policy` 安装；`use_rate_limiter` 为鉴权前的中间件注册
  显式 `IRateLimiter`。429 契约（`Retry-After` + `problem+json`）不变。
- **请求级幂等** — `Idempotency-Key` 中间件 + `IIdempotencyStore`（`begin`/`complete`/`release`）
  与有界进程内 `InMemoryIdempotencyStore`；`HostBuilder::use_idempotency` 与 `Idempotency`
  配置节。重试重放已存的 2xx 响应（`Idempotency-Replayed: true`），并发重复请求返回
  `409` + `Retry-After`；非 2xx/超大/流式响应会释放键。
- **`/metrics` 业务指标导出** — `IMeter::snapshot()`（默认空）与 `MetricSample`/`MetricKind`；
  `MemoryMeter` 改为结构化存储并加基数上限（`Metrics.MaxSeries`、`with_max_series`、
  `dropped_series`）。启用 metrics 时 host 默认注册有界 `MemoryMeter`（应用 `use_meter` 优先），
  `/metrics` 渲染业务 counter/gauge/histogram（histogram 为 `_count`/`_sum` summary）。
- **事务性 outbox** — 新增按需 starter crate `rust-webx-outbox-ef`（`crates/outbox/ef`）：
  `OutboxMessage` 实体 + `register_outbox_model`；同事务 `enqueue_outbox`/
  `enqueue_outbox_with_id`（重复 id 为 `UniqueViolation`）；`IOutbox` 租约领取端口；
  `OutboxDispatcher`（`PeriodicBackgroundService`）通过 `EventDispatcher` 派发，
  指数退避、死信（含无 handler 事件）与保留期清理；用 `add_outbox` 注册。
- **`ClientInfo` 请求绑定** — `#[fromclient] client: ClientInfo` 绑定监听器对端地址与
  受信 `X-Forwarded-For` 解析（`peer_addr`/`client_ip`/`forwarded_for`；未启用信任时转发链为空）。
  `ClientInfo` 配置节（`TrustForwardedHeaders`、`TrustedProxies`）驱动 host 中间件在鉴权与绑定前
  解析最右侧非可信 hop。
- **Keyset 分页** — `KeysetRequest`（`cursor` + `page_size`，默认/夹紧与 offset 一致，
  `decoded()`）与不透明 `Cursor` 编解码（base64url JSON 排序键分量、4 KiB 上限、
  `CursorError` → 400），以及 `CursorPage<T>`（`items`/`cursor`/`has_more`；`from_rows` 用多取的
  一行给出精确 `has_more`）。offset `PagedRequest`/`PagedResult` 保持不变。
- **声明式校验** — `WebxRequestMeta` 字段上的 `#[validate(...)]`（`length`、`range`、`email`、
  `custom`）在编译期展开并在绑定后执行；失败进入与绑定错误相同的 `400 problem+json`
  `errors`。同一份规则写入 `ParamMeta::constraints`，生成的 OpenAPI schema 带
  `minLength`/`maxLength`/`minItems`/`maxItems`/`minimum`/`maximum`/`format: "email"`。
- **实例级授权 helper** — `RequestUser::require_owner(owner_id)` 与
  `require_same_tenant(tenant_id)` 把身份收敛成 401/403 判定（匿名 401；不匹配 403，
  文案不泄露 owner/tenant）；资源加载与归属校验仍留在 Handler。
- **MFA 登录流配方** — `crates/auth/mfa/tests/login_flow_test.rs` 固化两步签发：仅密码的 token
  不能满足 step-up、TOTP 重放被拒、恢复码单次使用。
- **多实例 presence 配方** — WebSocket 手册明确两种支持形态（共享 presence store 作为权威计数，
  或 `PresenceTransition` 事件做最终一致计数），不引入第二套 pub/sub。

#### 变更

- workspace 版本 `2.6.0` → `2.7.0`（所有内部 `=2.6.0` 钉版同步）。

## [2.6.0] — 2026-11-21

> **English** · **简体中文** · 迁移指南：[docs/rust-webx/16-migration/upgrade-to-2.9.1.md](docs/rust-webx/16-migration/upgrade-to-2.9.1.md)

### English

Dependency-alignment release. The workspace `rust-ef` dependency moves to 2.6 (the
ORM removed its `webx` feature and no longer depends on a web framework). There is
no public API change and no source migration: the `EFError -> webx::Error`
translation stays at the application boundary, and the reference apps now
implement the full sanitized contract.

#### Changed

- **rust-ef 2.6**: workspace dependency `2.5` -> `2.6`. rust-ef 2.6 removed its
  `webx` feature; this repository keeps **no** EF bridge at all (no core/umbrella
  feature, no shim, no `[patch.crates-io]`).

#### Fixed

- **Reference app mapping (docbit/dmbit `handlers/src/db.rs`)**: `UniqueViolation`
  maps to sanitized 409 (no constraint/table), `Connection`/`Transaction` to
  retryable 503 with fixed text, `Query`/`TypeConversion` to 400 with fixed text,
  and 5xx keeps the EF message plus its source chain for the operator log only.

### 简体中文

> 依赖对齐发布：workspace `rust-ef` 升到 2.6（ORM 移除了 `webx` feature，不再依赖
> Web 框架）。**无公开 API 变更、无源码迁移**：`EFError -> webx::Error` 映射仍在
> 应用边界，参考应用补齐完整脱敏契约。

#### 变更

- **rust-ef 2.6**：workspace 依赖 `2.5` → `2.6`。rust-ef 2.6 移除了 `webx`
  feature；本仓保持**零 ef 桥接**（core/umbrella 不加 feature、不恢复 shim 或
  `[patch.crates-io]`）。

#### 修复

- **参考应用映射（docbit/dmbit `handlers/src/db.rs`）**：`UniqueViolation` → 409
  （脱敏，不回显 constraint/table）；`Connection`/`Transaction` → 可重试 503 固定
  文案；`Query`/`TypeConversion` → 400 固定文案；5xx 原文与 source 链只进日志。

## [2.5.0] — 2026-11-21

> 2.5.0 是 2.x 的加性发布，汇总运行信任、实时执行模型、认证体系、事件/消息适配器、
> AI 网关与测试基座。详细说明见 [`docs/design/release-notes-2.5.0.md`](docs/design/release-notes-2.5.0.md)。

### Added

#### 运行信任

- **Strict configuration.** `try_load_appsettings`, `try_bind_root` and
  `try_bind_config` reject wrong value types, unknown keys inside framework
  sections and unreadable files at startup (`ConfigError` / `ConfigSources`);
  the host logs the effective sources with values redacted. Live option reload
  keeps the last known good snapshot on a bad file.
- **Inbound deadline.** `Server.RequestTimeoutSeconds` defaults to **30s**;
  Production refuses `0` (a hung handler would pin a connection and permit).
- **Bounded admission.** A connection that cannot get an admission slot within
  `Server.AdmissionTimeoutMs` (default 1000ms) receives `503` + `Retry-After`
  instead of waiting unbounded. New counters expose admitted/rejected/waiting.
- **RED observability.** `/metrics` exposes per-route request/status counters,
  a fixed-bucket latency histogram, inflight gauge, timeout counter and bounded
  label overflow; cancelled requests are counted.
- **Machine-readable errors.** `problem+json` (RFC 9457) carries `code`,
  `retryable`, `instance` and `traceId` (same value as `x-trace-id`);
  `Error::code()` / `Error::retryable()` expose the same mapping in Rust.
- **Rate-limit port.** `IRateLimiter` / `RateLimitDecision` plus a sharded
  in-memory implementation; `RateLimitMiddleware::with_limiter` accepts any
  store (e.g. Redis-backed).
- **Compile-time route diagnostics.** Route macros require
  `impl IRequest<Response>` and fail at compile time; startup sorts routes
  deterministically and rejects conflicts; compile-fail snapshots live in
  `crates/webx/tests/ui/`.
- **Allocation budget.** `crates/alloc-probe` compares the framework against a
  bare-hyper floor in the same window; CI gates the framework tax (≤12).

#### 实时执行模型

- **WebSocket.** Engine upgrade support, `IConnection` message abstraction,
  host `use_websocket`, connection scope shared by session state, and
  message-as-request dispatch through the same handler pipeline.
- **Fan-out and presence.** In-process connection registry/Hub with rooms and
  presence TTL; cross-node fan-out reuses `IEventPublisher` via
  `RealtimeFanoutEvent` (no second pub/sub port).
- **Backpressure.** Bounded per-connection outbound queue, inbound sliding-window
  limits, frame size cap, idle timeout and connection statistics.
- **Realtime metrics.** Connection gauges, message in/out counters, drops,
  rate limits, close codes and dispatch latency, mirrored into `IMeter`.
- **Media/object-store ports.** `IMediaPlaneAdapter` and `IObjectStore` with
  in-memory implementations and reusable contract suites.

#### 认证

- **JWT hardening:** configurable `iss`/`aud`/algorithm allow-list, clock skew,
  max token size, empty-`sub` rejection and `InvalidTokenBehavior::Reject`.
- **JWKS + asymmetric JWT:** RS256/ES256/PS256, `kid` rotation, cached
  single-flight fetch, SSRF guard, JWKS-only startup.
- **Cookie sessions + CSRF:** opaque 256-bit session ids, `ISessionRepository`,
  `__Host-` cookies, double-submit CSRF and `Sec-Fetch-Site` checks.
- **Login hardening:** NIST password policy, locked throttle/backoff, dummy-hash
  verification for unknown accounts, bounded Argon2 concurrency (503 on
  saturation) and the `IPasswordHasher` port with Argon2id default.
- **Revocation:** TTL-aware `ISessionStore::revoke_until`, negative cache and
  fail-closed backend errors.
- **Refresh tokens:** SHA-256 hashed storage, atomic rotation, reuse detection
  with family revocation and the `rust-webx-auth-ef` durable store.
- **Federated identity:** OIDC (discovery, PKCE, id_token validation, private-CA
  HTTPS) and OAuth2 social login with provider presets.
- **MFA and strong auth:** RFC 6238 TOTP, recovery codes, `amr`/`acr`, WebAuthn
  passkey verification, mTLS, DPoP (RFC 9449) and HTTP Basic.
- **Protocols:** RFC 7662 introspection, RFC 7009 revocation, per-path scheme
  policy, auth metrics and the `JwksHealthCheck` readiness probe.

#### 事件与适配器

- **Asynchronous events.** `IMediator::publish` encodes an `EventMessage` and
  hands it to `IEventPublisher`; the default in-memory transport is a bounded
  queue drained by a background service, and a full queue returns retryable 503.
  `#[handler]` / `#[handler(inject)]` on `impl IEventHandler<T>` emit event
  registrations, so no explicit DI registration is needed.
- **Wire envelope.** `EventMessage::to_wire` / `from_wire` (version byte + name +
  payload) is the single broker-neutral framing.
- **Delivery semantics.** Per-adapter reconnect/backoff, bounded retries,
  dead-letter outlets (Redis stream, Rabbit DLX), manual ack and readiness probes.
- **`rust-webx-redis`:** Redis Streams consumer-group transport (at-least-once,
  `XAUTOCLAIM` before delivery, trimmed-PEL cleanup, `max_deliveries` →
  dead-letter, `MAXLEN ~` bound) plus a Redis `IDistributedCache`.
- **`rust-webx-nats`:** core NATS publisher/subscriber with optional queue group.
- **`rust-webx-rabbitmq`:** quorum topic queue, `x-delivery-limit`, optional DLX,
  publisher confirms and requeue-on-failure.
- **`rust-webx-kafka`:** pure-Rust single-partition follower (no librdkafka;
  plaintext brokers, no consumer-group offset commits).
- **Event metrics:** published/failed/dispatch-failed/dropped/dead-lettered and
  reconnect counters. Adapters run the shared `EventTransportContract`.

#### AI 网关与测试基座

- **`rust-webx-ai`:** model catalog/routing, chat IR + provider port, OpenAI
  adapter, quota pre-charge/settlement, usage metering, resilience (retry,
  circuit breaker, bulkhead), caching/single-flight, secrets and gateway cache.
- **`rust-webx-ai-ef`:** durable usage ledger, outbox and rollup workers.
- **`rust-webx-ai-gateway`:** OpenAI-compatible `/v1/chat/completions`
  (JSON + SSE) and `/v1/models`.
- **`TestHost` + `IClock`/`TestClock` + chaos hooks:** in-process dispatch
  without binding a port, deterministic time and failure injection.
- **Reference apps:** `docbit`, `dmbit` and the new `imbit` real-time reference.

### Changed

- `IMediator::publish` is now fire-and-forget and transport-agnostic; it no
  longer awaits handlers or returns their errors.
- The direct HTTP fast path is decided per host from a DI marker instead of a
  process-global counter, so unrelated registrations cannot downgrade a host.
- Options reload keeps the last known good snapshot on invalid input.
- The in-memory rate limiter shards token buckets and removes the global mutex.
- Internal `rust-webx*` crates are pinned with exact `=x.y.z` versions.
- Optional capabilities are grouped under `crates/ai`, `crates/auth`,
  `crates/cache` and `crates/queue`; package names and import paths are unchanged.

### Fixed

- HTTPS through the rustls connector no longer fails with
  `invalid URL, scheme is not http`.
- Config binding failures, disabled deadlines and unbounded admission no longer
  degrade silently.
- Problem details now carry stable codes; cancelled requests are counted.
- Route macros no longer fall back to a response type of `()` on a wrong impl.
- Redis PEL growth and poison-message requeue loops are bounded; RabbitMQ
  quorum queue arguments are consistent between publisher and consumer; NATS
  connect errors redact credentials.

### Removed

- The duplicate `IPubSub` port: cross-node real-time fan-out now uses
  `IEventPublisher` / `RealtimeFanoutEvent`.
- The process-global direct-dispatch switch and the legacy name-keyed dispatch
  fallback for macro-produced routes.

### Security

- Upgraded `rsa` to 0.10, clearing RUSTSEC-2023-0071 (Marvin timing side
  channel). `cargo audit` now reports **0 vulnerabilities**.

### Performance & verification

- Allocation tax: **10.42 allocs/request** (hyper floor 6.00; CI upper bound 12).
- HS256 validation: p50 **2.3µs** / p99 **3.9µs** (release, 20k).
- Authentication layer allocation delta: **0**.
- Wire p99: **165µs** in the nightly budget test.
- Soak: 30min and 1h Linux runs with zero failures, RSS stable (~17.7MB).
- Chaos 3/3, fuzz-lite zero panics, broker contract tests in nightly CI.
- Full workspace `fmt` / `clippy -D warnings` / `test` green on three platforms.

## [2.1.0] — 2026-11-20

Production-stability pass over the 2.0 engine. No feature expansion; the focus
is admission, lifecycle, error semantics and wire-level verification.

> **English** · **简体中文** · 迁移指南：[docs/rust-webx/16-migration/upgrade-to-2.9.1.md](docs/rust-webx/16-migration/upgrade-to-2.9.1.md)

### English

- **Performance:** the direct JSON path remains allocation-free; same-host
  `/allocs` measurement is **22.06** allocs/request vs **23.06–23.07** in 2.0
  (about 4.4% fewer allocations). Median throughput is within co-tenant noise
  (152k vs 158k RPS in the 5-round 4-worker run; 2.0/2.1 latency effectively
  unchanged). Allocation counts are now tracked by the allocation gate (see `docs/design/alloc-budget.md`).
- **Global connection admission.** One `Semaphore(App.MaxConnections)` per
  `Server`, shared by every http/https listener and worker. Removes the
  per-worker floor that could exceed the documented global cap and the
  per-listener multiplication of workers/connections.
- **Pre-request deadline.** `Server.FirstRequestTimeoutSeconds` (default 10;
  zero uses the secure default) closes TCP connections that send no first
  request/partial h2 preface; HTTP/2 keepalive is enabled. Silent sockets can no
  longer pin admission permits forever.
- **Single-use lifecycle guards.** Host states Built/Running/Disposed/Failed;
  concurrent/repeated runs return `Error::State`. Dropping/aborting a run future
  triggers immediate shutdown; a join timeout no longer disposes DI while a
  blocking worker can still resolve it. Engine/Worker/Host cleanup is guarded
  against cancellation.
- **Error before after-hooks.** `Pipeline::execute_with_error` writes the error
  response before the reverse `after` pass, so metrics, tracing and compression
  observe the real 4xx/5xx status. The writer strips stale entity headers
  (`cache-control`, `content-encoding`, validators, ranges) and preserves
  `Allow`/CORS/`Vary`; a panicking custom writer falls back to a fixed 500.
- **File/cache/204/304 semantics.** Files with validators revalidate; unknown
  streams are `no-store`; 204/1xx never carry `Content-Length`; 304 keeps cache
  metadata instead of gaining `no-store`.
- **SSE and drain.** Shutdown cancellation is polled as a waker (quiet streams
  emit `event:server_shutdown`); drain budget is per worker, not process-global.
- **Request contracts.** JSON body binding returns 415 for non-JSON media types;
  route `#[max_body_size]` can tighten **or raise** the global cap and works for
  declared `Content-Length`; `#[max_body_size(64 * 1024 * 1024)]` accepts
  compile-time integer expressions.
- **No handler annotation for mediator-only code.** `#[handler]` now generates
  its direct bridge without naming the response type: the **route** supplies a
  route-owned response encoder. A handler whose Request has no route therefore
  compiles with any `Rsp` and is treated as `IMediator`-only; an actual HTTP
  route with a non-`Serialize` response still fails at the route encoder. This
  removes the 2.0 source break without a new `#[handler(in_process)]` syntax,
  while keeping the direct path allocation-free. The obsolete concrete
  `webx_host::HttpContext`/`HttpRequest`/`HttpResponse` runtime types were
  removed (use `webx_engine::EngineContext`; `IHttpContext` remains the
  application contract). `Router::try_insert` lets Host fail startup on route
  conflicts.
- **Verification.** New wire-level tests cover silent-connection admission,
  cross-listener global MaxConnections, TLS handshake + HTTP, h2c, Host
  single-use lifecycle, error-writer panic, metrics error status, media/body
  contracts and quiet SSE shutdown.

### 简体中文

- 连接准入改为每个 `Server` 一个全局 `MaxConnections` Semaphore，所有
  http/https listener 和 worker 共享；删除会被放大上限的 per-worker floor。
- 新增首请求超时（默认 10s，0 回退默认）和 h2 keepalive，静默连接不再永久
  占用 admission permit。
- Host 单次运行状态机 + run drop guard；并发/重复运行返回 `Error::State`；
  join 超时不再提前 dispose DI。
- 错误响应在 after hooks 之前写入，metrics/tracing/compression 看到真实状态；
  错误 writer 清理表示相关 headers，writer panic 回退 500。
- 文件缓存策略、204/304、SSE shutdown waker、per-worker drain 修正。
- JSON 非 JSON Content-Type 返回 415；route body limit 可收紧/放宽；
  无路由的 `#[handler]` 自动作为 mediator handler，无需额外标注。
- 删除旧具体 `HttpContext` 运行时类型；`IHttpContext` 应用契约不变。
- 新增 admission/TLS/h2/lifecycle/错误写入/media/SSE 等 wire-level 测试。

## [2.0.0] — 2026-11-20

The execution engine is rewritten from first principles on the new
`rust-webx-engine` crate. The application-facing API (macros, `Host`,
`IRequest`/`IRequestHandler`, `IMiddleware`, results, auth/config/DI) is kept;
the old single-runtime hyper loop is gone.

> **English** · **简体中文** · 迁移指南：[docs/rust-webx/16-migration/upgrade-to-2.9.1.md](docs/rust-webx/16-migration/upgrade-to-2.9.1.md)

### English

#### Execution engine

- **One acceptor, N current-thread worker runtimes.** `rust-webx-engine` binds a
  listener, accepts on the caller runtime, and hands each `std::net::TcpStream`
  to a worker thread through a bounded channel (`into_std`/`from_std`, no
  `unsafe`). Each worker owns a `current_thread` tokio runtime and one hyper
  `auto::Builder`; connections never migrate cores. `Server.Workers`
  (or `APP__Server__Workers`) selects the count; `0` = available parallelism,
  clamped to 1..=64.
- **Compile-time direct dispatch.** `#[handler]` now emits a `HandlerDispatch`
  bridge keyed by `(Req, Rsp)`; the host joins it with the route at build time
  and bypasses the mediator, `Box<dyn Any>` request/response and DI scope when no
  typed pipeline behavior is registered. `#[handler(inject)]` still creates one
  request scope; authorization from `#[authorize]` runs before the direct call.
- **Zero-copy request context.** hyper's request `Parts` are moved, method/URI
  borrowed, query parsed lazily, body kept as `Incoming` with a single-frame
  `Bytes` fast path, and JSON results stored as `Bytes`. The response uses one
  `HeaderMap`; static framework headers use `HeaderName::from_static` /
  `HeaderValue::from_static`.
- **Onion pipeline preserved.** `IMiddleware::invoke`/`after` order,
  short-circuiting, slot ordering and first-error-wins semantics are unchanged;
  the loop no longer allocates a per-request `Vec<Arc>`.
- **Graceful lifecycle.** Accept stop → SSE token cancel → connection
  `graceful_shutdown` → drain budget (`stream_drain_timeout` while streams are
  active) → worker join → hosted-service stop → DI dispose. TLS termination and
  HTTP/2 (ALPN) run inside the worker; a stalled TLS handshake is bounded.
- **Security headers and `cache-control` defaults** are applied by the engine
  finalizer with static header values, so they stay correct on 4xx/5xx and cost
  no per-request parse/allocation.

#### Performance (same host, 22 logical cores, 1 KiB JSON, 32 keep-alive conns)

| Version | RPS | Allocations/request |
|---|---:|---:|
| 1.5.0 (single multi-thread runtime) | ~88k | ~50.1 |
| 2.0.0 (worker pool + direct dispatch) | **~220–238k** burst / ~140k sustained under co-tenant load | **~23.1** |

The worker model alone reached ~219k in the hyper-only prototype; 2.0 keeps the
same architecture while preserving middleware/auth/DI semantics. Benchmarks are
sensitive to co-tenant CPU load, so the CI performance gate uses relative
thresholds against a pinned baseline rather than a single absolute number.

#### Compatibility / migration

- All existing route/handler macros, request binding attributes,
  `WebxRequestMeta`, `HostBuilder`, `IRequest`, `IRequestHandler`,
  `IMiddleware`, `IPipelineBehavior`, `IHttpContext`, result types,
  auth/session/password ports, paging, `OperationResult`, health, SPA, OpenAPI
  and config keys remain source-compatible.
- `EndpointResult` is a new additive internal type (re-exported by `webx`) used
  by direct dispatch; custom `IRequest<Response>` endpoints are unchanged.
- `RouteEntry` gained an additive `rsp_type_id` field (constructors default it
  to `None`). Hand-written struct literals should use `RouteEntry::new` /
  `with_response_type_id`.
- `#![forbid(unsafe_code)]` is preserved; the engine contains no `unsafe`.
- The old host-internal `serve_http`/`serve_https`, `HttpContext` runtime loop
  and name-keyed dispatch are no longer used by `Host`. The public
  `webx_host::HttpContext` type remains for downstream test/extension code.
- `rust-webx-engine` is a new published crate, published before
  `rust-webx-host`; the workspace is 2.0.0.

#### Verification

- `cargo test --workspace`: 999+ tests, 0 failures (1.5 host/webx/core suites +
  docbit/dmbit e2e), including routing, binding, auth, CORS, security headers,
  SSE, TLS/HTTP2, shutdown/drain, files/Range and request timeouts.
- `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --check`.
- `cargo doc --workspace --no-deps` with `-D warnings`.

### 简体中文

- 执行引擎全面重写到新 crate `rust-webx-engine`：单 acceptor + N 个
  `current_thread` worker 运行时、安全连接交接（无 `unsafe`）、每 worker 一个
  hyper `auto::Builder`，连接不再跨核迁移。
- `#[handler]` 生成按 `(Req, Rsp)` 键控的 `HandlerDispatch`，无 typed
  pipeline 时绕过 mediator / `Box<dyn Any>` / 请求级 DI scope；`inject` 仍按需
  开一个 scope，`#[authorize]` 鉴权在直达调用前执行。
- 请求上下文零拷贝：移动 hyper `Parts`，方法/URI 借用，query 惰性解析，body
  保持 `Incoming`，JSON 结果直接存 `Bytes`；框架静态响应头零分配。
- 中间件洋葱语义、槽位顺序、短路、错误传播完全保留，但去掉了每请求
  `Vec<Arc>` 分配。
- 生命周期：停止 accept → 取消 SSE token → `graceful_shutdown` → 按预算
  drain → join worker → 停 hosted → dispose DI；TLS/HTTP2 在 worker 内完成。
- 同机 32 连接 1 KiB JSON 基准：1.5 约 88k RPS / 50.1 allocs，2.0 约
  **220–238k** 峰值、~140k 持续（受同机负载影响）/ **23.1** allocs。
- 应用侧公共 API 保持兼容；新增 `EndpointResult` 与
  `RouteEntry::rsp_type_id`（增量），`rust-webx-engine` 为新发布 crate。
- `cargo test --workspace` 999+ 通过、0 失败；clippy/fmt/doc 全绿。

## [1.5.0] — 2026-11-20

Security/correctness hardening plus the 1.5 capability line (SSE, outbound client,
API-key auth, secrets, metrics, options hot reload, request-body streaming,
error writers, HTTP/2, AI gateway crates).

> **English** · **简体中文** · 迁移指南：[docs/rust-webx/16-migration/upgrade-to-2.9.1.md](docs/rust-webx/16-migration/upgrade-to-2.9.1.md)

### English

#### Security / correctness (behaviour changes)

- **Route dispatch is keyed by `TypeId`, not by request-type name.** Two request
  types that share a bare name in different modules previously collided in the
  dispatch map, so one route could execute another module's handler. The endpoint
  macros now also submit `RouteDispatchById`; `Host::build` keys dispatch by
  `TypeId` and falls back to the name only for hand-written fixtures. Duplicate
  `(method, path)` routes, duplicate dispatch bridges and duplicate `#[handler]`
  registrations now fail startup instead of being silently dropped.
- **`#[authorize]` is order-independent.** It is rewritten to `__webx_authorize`,
  the same mechanism `#[display]` already used, so writing it above `#[get]` no
  longer produces a public endpoint.
- **Dynamic authorization fails closed.** A route declaring
  `#[authorize(dynamic)]` without a registered `IDynamicAuthorizer` now fails
  `Host::build` (previously it silently degraded to "authenticated only").
- **`resource_auth_middleware` is deprecated and fails closed.** It runs before
  routing and can never see the matched pattern; it now returns `403` with a
  pointer to `#[authorize]` / `IDynamicAuthorizer` instead of allowing every
  request.
- **CORS is opt-in.** `Cors.Origins` defaults to an empty list (no CORS headers)
  instead of `"*"`, so a default Production host starts. The Production wildcard
  guard now validates the effective `CorsConfig` (including `use_cors`) and
  responses add `Vary: Origin`.
- **Header read timeout is enforced.** The hyper `auto` builders install a
  `TokioTimer` and bound the header buffer; previously hyper's 30s default was
  silently disabled, leaving the server open to slowloris. The accept loop also
  observes shutdown while waiting for a connection slot.
- **Panic isolation.** `#[handler(inject)]` uses the fallible rust-dix
  constructor and maps `RdiError` to `Error::Di`; the host catches middleware or
  handler panics at the request boundary and returns `500` (the workspace release
  profile no longer uses `panic = "abort"`).
- **Multi-valued response headers.** `IHttpResponse::append_header` and a
  `HeaderMap`-backed host response allow two `Set-Cookie` headers and correct
  `Vary` composition.

#### Performance

- Request and response headers use `http::HeaderMap` directly: no per-header
  `String` copies and no second copy into hyper.
- Request bodies are buffered as `Bytes`; `body_bytes_shared` lets JSON binding
  use the first read without copying the whole body again.
- Development access logging moved from `info` to `debug` (one synchronous line
  per request previously dominated local throughput by ~12x).
- Rate-limiter eviction is FIFO O(1) instead of an O(tracked IPs) scan;
  `MemoryCache` is bounded at 100,000 entries by default.
- AI quota leases are sized from the request deadline and released on
  cancellation; client-caused 4xx errors no longer trip shared model circuits.

#### Added

- `rust-webx-client` (pooled HTTP/1.1+HTTP/2 client, SSE, SSRF guard),
  `rust-webx-ai`, `rust-webx-ai-ef`, `rust-webx-ai-gateway`.
- `SseResult`/`SseEvent`, `#[max_body_size]`, `IErrorResponseWriter`,
  `IAuthenticationScheme`/API-key auth, `ISecretStore`, `IMeter`,
  `IOptionsMonitor` + `watch_options_file`, `IHealthCheck` async checks,
  `PagedRequest::from_parts`, `OperationResult`.
- Inbound/outbound HTTP/2 and request-level `Server.RequestTimeoutSeconds`.

#### Fixed

- AI gateway billing ids are server-generated UUIDs; the client `x-request-id`
  is correlation metadata only. Provider responses without a usage block settle
  with the reserved estimate instead of zero tokens.
- Gateway readiness fails on an empty model catalog.

### 简体中文

#### 安全 / 正确性（行为变更）

- **路由派发改为按 `TypeId` 键控**，不同模块中同名的请求类型不会再互相覆盖；
  重复路由、重复派发桥、重复 `#[handler]` 会在启动期失败。
- **`#[authorize]` 与书写顺序无关**；写在 `#[get]` 上方也不会再静默变成公开端点。
- **动态授权 fail-closed**：有 `#[authorize(dynamic)]` 路由但未注册
  `IDynamicAuthorizer` 时启动失败，不再降级为“仅已认证”。
- **`resource_auth_middleware` 弃用并 fail-closed**：它在路由前运行、看不到匹配
  模式，现在返回 403 并提示改用 `#[authorize]` / `IDynamicAuthorizer`。
- **CORS 默认关闭**：`Cors.Origins` 默认空列表，默认 Production host 可以启动；
  wildcard 守卫校验实际生效的 `CorsConfig`（含 `use_cors`），并发送
  `Vary: Origin`。
- **启用 header 读超时**（hyper `TokioTimer` + 有界 header 缓冲），修复 slowloris；
  accept 循环在等待连接槽时也能观察到停机。
- **panic 隔离**：`#[handler(inject)]` 改用可失败构造器；host 在请求边界捕获
  panic 并返回 500；workspace release 不再 `panic = "abort"`。
- **支持多值响应头**：`append_header` + `HeaderMap`，可发送多个 `Set-Cookie`
  并正确组合 `Vary`。

#### 性能

- 请求/响应头直接使用 `http::HeaderMap`，去掉每头两次 `String` 复制与二次拷贝。
- 请求体以 `Bytes` 缓冲；`body_bytes_shared` 避免 JSON 绑定时的整段复制。
- 开发模式访问日志从 `info` 降到 `debug`（此前默认每请求同步一行，实测拖慢约 12 倍）。
- 限流器改为 O(1) FIFO 淘汰；`MemoryCache` 默认上限 10 万条。
- AI 配额租约按请求 deadline 计算并在取消时释放；客户端 4xx 不再触发共享模型熔断。

#### 新增 / 修复

- 新增 `client`、`ai`、`ai-ef`、`ai-gateway` 四个 crate；SSE、出站客户端、
  API Key、密钥、指标、热配置、请求体流式、错误写入器、HTTP/2 等能力。
- AI 计费 id 改为服务端生成；provider 未返回 usage 时按预估值结算；
  空模型目录时 readiness 失败。

## [1.4.0] — 2026-11-14

Additive release on the 1.3 line: every existing API keeps working (`register`, `add_health_check`,
the synchronous health registry view, the default `ITokenIssuer`). It fixes the two upstream defects
found by the Travel production verification.

> **English** · **简体中文** · 迁移指南：[docs/rust-webx/16-migration/upgrade-to-2.9.1.md](docs/rust-webx/16-migration/upgrade-to-2.9.1.md)

### English

#### Fixed

- **WEBX-01 — a custom `ITokenIssuer` reaches the final JWT signing secret.** `Jwt.SecretFile`
  used to be resolved after the host's own authentication setup, so an issuer built during
  application DI registration could see an empty `Jwt.Secret` in a `SecretFile`-only deployment and
  mint tokens the same host's `JwtAuth` could not verify. The host now resolves the secret and
  registers `webx::JwtSecret` as a DI singleton **before** application service configurations run,
  and adds `HostBuilder::register_with_options(|svc, options| ...)`, which passes the final
  `AppOptions` (`options.jwt.secret` already resolved) to the registration closure. `register` keeps
  its signature and behaviour. The default issuer, `JwtAuth` and the Production weak-secret guard
  still read the same resolved value. `JwtSecret` is registered only when a non-empty secret was
  resolved: resolving it in an unconfigured deployment fails start-up instead of signing with `""`.
- **WEBX-02 — asynchronous health checks with per-check timeouts.** New `webx::IHealthCheck` port
  (`name()` + `async check()`) and `HostBuilder::add_health_check_async` /
  `add_health_check_async_with_timeout` (default `DEFAULT_HEALTH_CHECK_TIMEOUT` = 3 s).
  `HealthCheckRegistry::snapshot_async` / `overall_status_async` / `all_healthy_async` /
  `build_health_response_async` evaluate all checks concurrently (`futures_util::future::join_all`),
  preserve registration order, and apply an independent timeout to every async check. A timeout
  becomes `HealthStatus::fail("timed out after ...")`, so `/health` and `/health/ready` answer 503;
  `fail` dominates `warn`, and `warn` keeps 200.

#### Compatibility

- Existing synchronous API (`register`, `snapshot`, `overall_status`, `all_healthy`,
  `build_health_response`, `add_health_check`) is source- and behaviour-compatible. The sync view
  evaluates sync checks and reports each async check as
  `warn("async health check '<name>' requires async evaluation")` — never `fail` — so existing call
  sites compile unchanged and registering an async probe does not break readiness.
- `register`'s signature is unchanged; `register_with_options` is additive. No item was removed or
  renamed; the workspace version is 1.4.0.

### 简体中文

#### 修复

- **WEBX-01 — 自定义 `ITokenIssuer` 能拿到最终的 JWT 签名密钥。** 此前 `Jwt.SecretFile` 在 host
  自身认证装配之后才解析，应用在 DI 注册期构造 issuer 时可能看到空的 `Jwt.Secret`，在只配置
  `SecretFile` 的部署里签出的 token 无法被同一 host 的 `JwtAuth` 验证。现在 host 在**应用 service
  配置之前**完成密钥解析并把 `webx::JwtSecret` 以 DI 单例注册；新增
  `HostBuilder::register_with_options(|svc, options| ...)`，闭包直接拿到已解析的最终 `AppOptions`
  （`options.jwt.secret`）。`register` 的签名与行为保持不变；默认 issuer、`JwtAuth` 与 Production
  弱密钥守卫读取的仍是同一个最终值。仅在解析出非空密钥时注册 `JwtSecret`：未配置密钥时工厂解析它会
  启动失败，而不是用空密钥签名。
- **WEBX-02 — 异步健康检查 + 每项独立超时。** 新增 `webx::IHealthCheck` 端口（`name()` +
  `async check()`）与 `HostBuilder::add_health_check_async` /
  `add_health_check_async_with_timeout`（默认 `DEFAULT_HEALTH_CHECK_TIMEOUT` = 3 秒）。
  `HealthCheckRegistry::snapshot_async` / `overall_status_async` / `all_healthy_async` /
  `build_health_response_async` 用 `futures_util::future::join_all` 并发执行所有检查、保持注册顺序，
  并对每项异步检查独立计时。超时记为 `HealthStatus::fail("timed out after ...")`，`/health` 与
  `/health/ready` 返回 503；`fail` 优先于 `warn`，`warn` 仍为 200。

#### 兼容性

- 既有同步 API（`register`、`snapshot`、`overall_status`、`all_healthy`、`build_health_response`、
  `add_health_check`）源码与语义兼容。同步视图只执行同步检查，遇到异步检查以
  `warn("async health check '<name>' requires async evaluation")` 计入——不会 `fail`——既有调用点无需
  改动，注册异步探针也不会破坏 readiness。
- `register` 签名不变，`register_with_options` 为新增；没有删除或改名，工作区版本升级到 1.4.0。

## [1.3.0] — 2026-11-13

Additive release for the 1.2 line: every existing 1.2 API keeps working
(`IDynamicAuthorizer::authorize`/`authorize_with_rules`, `DeclaredRules`, static
`#[authorize]` enforcement, `PagedRequest::new/clamped`, the `Jwt.Secret` flow).
Two public structs gained a field (`RouteEntry::authorization_dynamic`,
`StubEndpoint::authorization_dynamic`), so hand-written struct literals must add the
field; the official constructors (`RouteEntry::new`/`with_type_id`) are unchanged.

### Added

- **WEBX-18 — `#[authorize(dynamic)]`: declarative rules can be delegated to
  `IDynamicAuthorizer`.** Combines with `role`/`permission` in one attribute
  (`#[authorize(dynamic, permission = "order.delete")]`); when an endpoint has several
  `#[authorize]` attributes, one `dynamic` makes the whole endpoint dynamic. In dynamic
  mode the static gate only requires an authenticated principal (no claims → 401) and the
  declared rules are passed to the registered authorizer, which decides (denial → 403).
  With **no** authorizer registered the endpoint is authenticated-only pass-through —
  documented behaviour, not a safe default. Static endpoints behave exactly as in 1.2.
  New `RouteEntry.authorization_dynamic: bool` and the `const`
  `RouteEntry::with_dynamic_authorization()` builder (usable from `inventory::submit!`).
- **WEBX-19 — `IDynamicAuthorizer::authorize_with_declared_rules(&self, claims,
  route_pattern, method, declared: &'static [AuthorizeRule])`.** Provided default method;
  the host now calls it with the endpoint's own `&'static [AuthorizeRule]` slice
  (zero allocation, no `DeclaredRules` wrapper on the hot path). The default chain is new
  method → `authorize_with_rules` → `authorize`, so 1.1/1.2 implementations compile and
  work unchanged. `AuthorizerSet::authorize_with_declared_rules` mirrors it host-side.
- **XR-4 — `PagedRequest::from_parts(page: Option<u32>, page_size: Option<u32>)`.**
  `None` → 1/20, then clamped to 1..=100; equivalent to `new(..).clamped()`.
- **XR-2 — `Jwt.SecretFile` configuration source.** `JwtSection.secret_file:
  Option<String>` (JSON `SecretFile`, env `APP__Jwt__SecretFile`), resolved at host build
  time by `webx::apply_jwt_secret_file`; precedence `APP__Jwt__Secret`/`JWT_SECRET` >
  `Jwt.Secret` (JSON or `useOptions`) > secret file contents. Missing/unreadable/empty/
  shorter-than-`MIN_JWT_SECRET_LEN` (32 bytes) or (Unix) non-`0600` files fail startup with
  a typed error instead of panicking; the resolved value feeds the default issuer, the
  `JwtAuth` middleware and the Production weak-secret guard. Windows ACLs are not checked;
  DPAPI remains a future item.
- **XR-3 — timing-safe comparison and single-use secrets.** `webx::security::
  constant_time_eq` (no early return; length leakage documented),
  `OneTimeSecret`/`OneTimeSecretState` (TTL + atomic compare-and-consume, `issue`/
  `consume`/`matches`/`state`/`revoke`, redacted `Debug`), exported from `webx::security`
  and the `webx` facade.
- Docs: authorize macro chapter (dynamic delegation, "database is the source of truth"
  pattern, static-vs-dynamic table), resource authorization, route macros, new pagination
  page, security best practices, appsettings/JWT page.

### Changed

- The host now calls `IDynamicAuthorizer::authorize_with_declared_rules` instead of
  building a `DeclaredRules` wrapper per request; the `DeclaredRules` type and
  `authorize_with_rules` stay as legacy aliases (removal scheduled for 2.0, no
  `#[deprecated]` attribute so 1.2 code keeps compiling without warnings).
- `StubEndpoint`/`RouteEntry` gained `authorization_dynamic`; the framework's own fixtures
  and the host constructor were updated. No other signature changed.

## [1.2.0] —2026-11-13

Additive release: every existing 1.1 API keeps working (`IDynamicAuthorizer::authorize`,
`add_hosted_service<T: Default>`, `RequestContext::run`, the `x-trace-id` response header).
New extension points are default methods or new types.

### Added

- **Declared authorization rules reach dynamic authorizers (WEBX-1).**
  `webx::DeclaredRules { roles, permissions }` plus
  `IDynamicAuthorizer::authorize_with_rules(claims, route_pattern, method, &DeclaredRules)`
  (default forwards to `authorize`, so 1.1 implementations are source-compatible). The
  endpoint call site now passes the role/permission literals declared by `#[authorize]`, so a
  DB-backed authorizer no longer has to re-derive the requirement from route + method.
- **Token issuance and session revocation ports (WEBX-2).** `webx::security` exposes
  `ITokenIssuer`, `TokenClaims`, `IssuedToken`, `ISessionStore` and `InMemorySessionStore`;
  `IClaims::jti()` reads the token id. `rust-webx-host` adds a default `JwtTokenIssuer`
  (registered by `add_authentication()` when `Jwt.Secret` is configured, overridable via DI),
  `jwt_middleware_with_revocation` and `HostBuilder::use_session_store()`. A revoked `jti`
  is rejected at the middleware layer with 401 `problem+json` + `WWW-Authenticate`.
- **Password hashing port with an Argon2id default (WEBX-3).** `IPasswordHasher`
  (`hash`/`verify`/`needs_rehash`, PHC strings, `spawn_blocking` inside) lives in
  `webx_core::security`; `rust-webx-host` ships `Argon2PasswordHasher` + `Argon2Params`
  behind the default `password-argon2` feature. Unknown algorithm/PHC input returns a typed
  error instead of panicking.
- **Trace id is visible to handlers (WEBX-4).** `IHttpContext::trace_id()/set_trace_id()`
  (default no-op), `RequestContext::run_with_trace()`/`RequestContext::trace_id()`, and the
  endpoint macro seeds the request scope, so a handler reads the same id that is written to
  the `x-trace-id` response header. The header behaviour is unchanged; an inbound
  `x-request-id` still wins.
- **Background services (WEBX-5).** `BackgroundService::execute(ct)`,
  `PeriodicBackgroundService` (interval + interruptible tick + stop/join),
  `BackgroundServiceHost`, `CancellationToken` and `delay(&ct, dur)`. Registration:
  `add_hosted_service_with` (factory, no `Default` bound), `_ordered`, `_if`,
  `add_background_service(_with/_with_if)`; `IHostedService::order()` provides stable ordering.
  A startup failure is returned as a typed error (with rollback of already-started services)
  instead of panicking.

### Changed

- **Host shutdown order (WEBX-5).** Signal →hosted services stop in reverse registration
  order (workers observe cancellation first) →connection drain →`provider.dispose()`.
  Previously hosted services stopped after the drain; code that relied on workers running
  during draining should read the shutdown token instead.
- `rust-dix` requirement raised to `1.0` (trait-object `instance<T: ?Sized>`, fallible typed
  factory resolution, macro crate-name resolution).

### Docs

- Handler-visible trace ids and the `#[fromheader("x-trace-id")]` caveat
  (`user-identity.md`), background/hosted-service registration and shutdown semantics
  (`hosted-services.md`, `graceful-shutdown.md`).

## [1.1.1] — 2026-11-12

### Fixed

- **Response header names are case-insensitive again.** `IHttpResponse::set_header` /
  `remove_header` / `header` normalize the name, so `.header("Content-Type", ...)` overrides the
  framework's `content-type` instead of emitting a duplicate header (the backing map used to be
  case-sensitive).
- **OpenAPI response detection matches the runtime.** Qualified spellings such as
  `IRequest<webx::Response>` and `std::string::String` now produce the same opaque/string schemas as
  their bare spellings, instead of a placeholder `$ref` to the wrapper type.
- **`publish.sh` no longer hides gate failures.** It runs under bash with `set -euo pipefail`, so a
  failing `cargo clippy` / `check` / `test` in the release preflight aborts instead of being masked
  by the `tail` at the end of the pipeline.
- **`publish.yml` fails on a version/tag mismatch** instead of skipping crates with a warning; a
  mistyped tag used to leave the workflow green with nothing published.

### Added

- **`rust-version = "1.95"`** in `[workspace.package]`, inherited by every published crate (the
  MSRV claim in the docs and README is now machine-readable); CI gained an MSRV job that builds the
  workspace with Rust 1.95.
- **`scripts/check-docs.sh`** and a CI gate: relative Markdown links, `INDEX.json` ↔ handbook files,
  removed API names in the live handbook and Cargo/CHANGELOG/INDEX version agreement are checked on
  every push.

### Docs

- README (EN/zh): the file-response feature list uses the 1.1 `FileResult` / `ContentResult` API;
  the error-mapping table covers all 17 `Error` variants and no longer claims 401/403 come from
  `Error::Http`; the rust-ef handbook link points at crates.io / docs.rs; a 1.0.x → 1.1 upgrade
  pointer was added.
- New [upgrade to 1.0.2](docs/rust-webx/16-migration/upgrade-to-1.0.2.md) page (`ActionResult`
  rename, `PagedResult`), so every breaking release has a migration page again.
- Handbook: raw-response type spelling, framework-managed file headers, header-name
  case-insensitivity, OpenAPI placeholder/opaque behaviour and a custom-`IActionResult` redirect
  example are documented.
- `docs/design/api.md`: the unit `()` → 204 rule is part of the frozen contract, the "CI 门禁"
  heading is corrected to "compiler + review", and the stale "3.x" reference is gone.

## [1.1.0] — 2026-11-12

> This release contains breaking changes (`ResponseData` removal). The project ships the
> work on the 1.x line as **1.1.0** instead of opening a 2.0 major; the former 2.0
> development branch is now `main`. Migration steps:
> `docs/rust-webx/16-migration/upgrade-to-1.1.md`.

### Breaking

- **`ResponseData` is replaced by the ASP.NET Core `IActionResult` family.** Endpoints that
  control the HTTP response now declare `IRequest<Response>` (where `Response` is
  `Box<dyn IActionResult>`) and return a result:
  - `ResponseData::file(p)` → `FileResult::path(p)`
  - `ResponseData::file_stream(r, ct)` → `FileResult::stream(r).content_type(ct)`
  - `ResponseData::file_seekable_stream(r, len, ct)` →
    `FileResult::seekable_stream(r, len).content_type(ct)`
  - `ResponseData::with_file(body)` → `FileResult::with_body(body)`
  - `ResponseData::bytes(v)` / `::text(s)` / `::html(s)` → `ContentResult::bytes(v, ct)` /
    `::text(s)` / `::html(s)`
  - `ResponseData::no_content()` → `NoContentResult`
  - `ResponseData::json(v)` → `JsonResult::new(v)` (ordinary DTO responses do this
    automatically)
  - `status` / `header` / `download_name` / `inline_name` / `enable_range_processing` /
    `entity_tag` / `last_modified` keep their names on the result types
  e.g. `Ok(Box::new(FileResult::path(path).download_name("report.csv")))`.

### Added

- `IActionResult` trait, `Response` (`Box<dyn IActionResult>`), and the result types
  `JsonResult<T>`, `ContentResult`, `FileResult`, `NoContentResult`, `StatusCodeResult` —
  the ASP.NET Core result vocabulary, so an action reports the same shapes as
  `File(...)`, `Content(...)`, `StatusCode(...)`, `NoContent()`.

### Removed

- The unused `webx::Json<T>` alias (use `JsonResult<T>`); no deprecated shims remain.

### Changed

- OpenAPI now emits placeholder `components.schemas` entries for every referenced response type
  (`$ref` no longer dangles) and marks `IRequest<Response>` endpoints opaque.
- Internal plans/reviews moved out of the shipped docs tree; `publish.sh` and the publish workflow
  share the crates.io index helpers (`scripts/crates-index.sh`); the phantom 1.0.1 changelog entry
  is merged into 1.0.2.

## [1.0.2] — 2026-11-12

### Breaking

- **`IRequestHandler::handle` returns `ActionResult<R>`** — the framework-level name for
  ASP.NET Core's `ActionResult<T>`: `Ok(value)` is the response payload, `Err(Error)` is
  mapped to the HTTP status and `problem+json` by the framework. It is the same type as
  `Result<R, Error>` (`T` defaults to `()`), so `?` and `Err(...)` keep working; `Result<T>`
  remains the general fallible alias for infrastructure code. `IPipelineBehavior::handle`
  and `Next::run` follow the same name.
- **`PagedResponse<T>` is removed in favour of `PagedResult<T>`** — the list envelope now
  pairs with `OperationResult`.

### Added

- **`OperationResult` / `OperationResult<T>`** — a framework-provided business result DTO:
  `success`, business `status`, `message` and an optional `result` (`OperationResult` has no
  `result` member). It saves every module from defining its own `{ success, status, message }`
  envelope. It is an ordinary DTO, not a transport shape: the HTTP status stays the framework's
  (200 with the serialized body, `problem+json` for `Err(webx::Error)`), and `status` is
  whatever the business assigns. Constructors: `ok`, `ok_with_status`, `failed`, `success`,
  `success_with_status`.
- **`OperationResult` can be adjusted while the operation runs**: `with_status`,
  `with_message` and `with_result` (unit envelope → payload) sit next to the public fields,
  so an outcome that different branches decide is set in place instead of rebuilt.

## [1.0.0] — 2026-11-11

### Breaking

- **rust-dix 0.10 alignment.** The DI container is now rust-dix 0.10 (rust-dix-macros 0.10,
  rust-ef 2.1 for the examples); MSRV is 1.95. User-visible semantics:
  - strict scope validation is the **default** — resolving a Scoped service from the root
    provider returns `Err(ScopedFromRootProvider)`; `provider.scope()` is the supported path,
    and `get_owned` / `try_get_owned` remain callable from the root (caller-owned, not cached);
  - single-service resolution is MEDI **last-registration-wins**; framework defaults are
    registered with `try_add*` so an earlier user registration still wins;
  - `get_all` returns **non-keyed** registrations only; use `get_all_keyed::<T>()` for keyed;
  - `get_owned` on a Singleton returns `Err(OwnedNotSupported)` instead of panicking;
  - `RdiError` is `#[non_exhaustive]` with new `ScopedFromRootProvider` / `ProviderDisposed` /
    `ScopeDisposed` variants.
- **Ambient DI removed.** `dispatch_provider()`, `dispatch_handler_cache()`,
  `DispatchRuntime::run()` and `DispatchRuntime::run_in_scope()` are gone; there is no
  task-local provider. `DispatchRuntime` is a plain per-host handle (`provider()`,
  `handler_cache()`, `scope()`). Handlers use `#[handler(inject)]` constructor injection;
  background work injects rust-dix's built-in `Arc<dyn ScopeFactory>` and opens scopes
  explicitly; `IHttpContext::dispatch_runtime()` gives endpoint adapters the host handles.
- **`Mediator::new` takes explicit handles**: `Mediator::new(provider, Arc<HandlerCache>)`.
  `add_mediator()` still registers a DI-injectable mediator (the host registers the handler
  registry in DI).
- **Typed pipeline only.** `IErasedPipelineBehavior`, `BoxedNextFn`, `BoxedPipelineFuture`,
  `add_pipeline` / `add_pipeline_with` and `build_pipeline_chain` are removed; dispatch runs a
  single `IPipelineBehavior<Req, Rsp>` chain (short-circuit values are compiler-checked).
- **Deprecated APIs removed**: `register_handlers!` (since 0.2) and
  `build_resource_policy_from_routes()` (since 0.6).
- **Host shutdown disposes the provider**: after hosted services stop and connections drain,
  `provider.dispose()` releases singletons in reverse creation order and marks the provider
  disposed (later resolution returns `ProviderDisposed`; the call is idempotent).

### Added

- **`HostBuilder::try_build_async()`** for async singletons (rust-ef `add_dbcontext_async`):
  it awaits rust-dix `build_async_with`, and `try_build()` reports an actionable error when
  async registrations are present. Host assembly is shared between the sync and async paths.
- **`HostBuilder::lenient_scope_validation()`**: migration-only opt-out that restores the
  pre-1.0 root-scope behavior (`ServiceProviderOptions::lenient()`).
- `DispatchRuntime::scope()` and `IHttpContext::dispatch_runtime()` as explicit DI handles.
- Migration guide `16-migration/upgrade-to-1.0.md` (Chinese + English summary).

### Changed

- Framework-provided defaults (`HealthCheckRegistry`, `IEndpointCatalog`, `IStringLocalizer`)
  use `try_add*`; rust-dix 0.10 resolves the last registration, so user overrides keep winning.
- docbit/dmbit examples migrated: `DbInitService` injects `Arc<dyn ScopeFactory>`, the SEO
  middleware opens its own scope, and the old ambient calls are gone.
- README / handbook version references moved to 1.0.

### Fixed

- Hosted services no longer depend on an implicit task-local scope: scoped dependencies are
  bound to the scope the service opens and are released with it.
- Endpoint dispatch no longer relies on a global provider lookup; a missing runtime is reported
  as a clear `Error::Internal` instead of a panic in a macro-generated dispatch.
## [0.10.0] — 2026-11-11

### Breaking

- **`IPipelineBehavior` is typed.** The pipeline trait is now
  `IPipelineBehavior<Req, Rsp>` with
  `async fn handle(&self, req: Req, next: Next<Req, Rsp>) -> Result<Rsp>`: the request and
  response are real types, and a behavior that short-circuits returns the handler's response
  type at compile time instead of being downcast from `Box<dyn Any + Send>` at runtime. The old
  type-erased trait is renamed `IErasedPipelineBehavior` and deprecated; it keeps running for
  one release, with its chain wrapped outermost around the typed chain (1.0 removes it).
- **Typed pipeline registration.** `IServiceCollectionExt::add_typed_pipeline::<B, Req, Rsp>()`
  (Default-constructed) and `add_typed_pipeline_with::<F, Req, Rsp>(factory)` (constructor
  injection) register typed behaviors. `add_pipeline` / `add_pipeline_with` still compile but
  now register `IErasedPipelineBehavior` and are deprecated.
- **`HostBuilder::use_resource_authorization()` is removed.** It had been a deprecated no-op
  since 0.6; authorization is enforced from endpoint metadata and `#[authorize]`.
- **The process-global provider shim is removed.** `set_global_provider`,
  `try_global_provider` and the `global_provider` fallback are gone. `dispatch_provider()`
  resolves only from the active `DispatchRuntime` and panics with the fix in the message when
  none is active; `Host::provider()` is the single source of truth for the host instance.

### Added

- **`Arc<dyn IMediator>` dispatch via `send_boxed`.** The mediator trait is now
  dyn-compatible for type-erased callers: `send_boxed(Box<dyn Any + Send>) -> Result<Box<dyn Any + Send>>`
  looks the request up by `TypeId` (one boxed dispatch per `#[handler]`), runs the same typed
  pipeline + handler path, and returns a boxed response to downcast. The generic `send`/`publish`
  gain `where Self: Sized`; `publish` stays generic (event handlers are resolved by concrete
  `IEventHandler<T>`), so boxed publish is not part of 0.10.
- **`HostBuilder::try_build() -> Result<Host, Error>`.** Production guards (weak or placeholder
  JWT secret, CORS `*`) now return an error instead of panicking, so a deployment can exit with
  a readable message. `build()` stays fail-fast: it delegates to `try_build()` and panics on
  the same conditions as before.




## [0.9.0] — 2026-11-10

### Breaking

- **`APP_ENV` unset now means Production.** The safe default protects deployments
  that forget the variable: weak/placeholder JWT secrets and CORS `*` are rejected
  at build time instead of warned about. Local development must set
  `APP_ENV=Development` explicitly (the warning says so).
- **Anonymous identity must be declared explicitly.** `Option<IdentityUser>` now
  requires `#[fromclaim(optional)]`; a plain `#[fromclaim]` on an optional identity
  is a compile error that names the fix. A request may carry only one identity
  field (`user: IdentityUser` plus `viewer: Option<IdentityUser>` is rejected).
  Rationale: an "optional login" endpoint used to be completely public by
  accident, so forgetting `require_user()` silently exposed it.
- **`RequestContext::run` takes an identity.** The signature is now
  `run(Option<Arc<IdentityUser>>, future)`; `operator_id()` keeps working and is
  derived from the identity. The HTTP adapter builds the identity before binding,
  so the binder, handler and audit helpers all observe the same `Arc`.

### Added

- **Identity accessors**: `IdentityUser::{tenant, require_tenant}` (empty
  `tenant_id` means “no tenant claim”, not a tenant called `""`) and
  `RequestUser::{permissions, has_permission, require_role, require_tenant}`, so
  generic helpers can distinguish 401 (anonymous) from 403 (authenticated but
  missing the role/tenant).
- **`RequestContext::identity()`** — the request-scoped `Arc<IdentityUser>`, for
  audit columns and persistence callbacks outside the handler.

- **`IHttpRequest::remote_addr()`** — a defaulted accessor for the client peer
  address (`None` by default so test contexts and alternative hosts keep
  compiling). The host records it at accept time; rate limiting and audit code
  use it instead of guessing a constant.
- **`Error::public_detail()`** — the client-facing message of a 4xx variant,
  without the operator-facing `Display` prefix (`"Unauthorized: …"`); 5xx
  variants return `None`, which is what makes detail redaction enforceable.
- **`Retry-After` on 429** — derived from the bucket refill rate.
- **`IHttpContext::take_early_error()`** — a defaulted hook for rejections the
  host detects from the request line (currently an oversized declared
  `Content-Length`). The context records them instead of writing a response, so
  the pipeline can still see the request.
- **`SpaMiddleware::try_index_fallback()`** — the SPA shell fallback, called by
  the host after a router miss.
- **Hosted-service start/stop timeouts** — `start()` and `stop()` are bounded
  (30s each) so one stuck service cannot block startup or shutdown forever.

### Changed

- **Invalid or expired tokens no longer fail the request.** A bad `Authorization`
  header is treated as "unauthenticated": the request continues anonymously and
  protected endpoints answer 401 through `#[authorize]` or a required
  `#[fromclaim] user: IdentityUser`. Public endpoints (login, health, config) keep
  working when a client sends a stale token — previously such a request was
  rejected everywhere, which could lock users out of the login endpoint. The 401
  detail is the stable `authentication required`; decoder reasons go to
  `tracing::debug!`.
- **`405` carries `Allow`, and plain `OPTIONS` reports methods.** Only a real CORS
  preflight (`Origin` + `Access-Control-Request-Method`) is short-circuited by the
  CORS middleware; a plain `OPTIONS` answers 204 + `Allow` for a known path and 404
  for an unknown one, instead of 204 for every path.
- **OpenAPI parameter metadata is keyed by `TypeId`.** Qualified request paths
  (`impl IRequest<T> for contracts::ListOrdersRequest`) and same-named request types
  in different modules no longer lose or mix up their parameter documentation;
  string keys remain only as a fallback for hand-written `RouteEntry::new` entries.
- **User middleware defaults to the after-authentication slot.** `use_middleware`
  / `use_middleware_with` (and DI-registered `IMiddleware`) now run after JWT, so a
  middleware that reads `ctx.claims()` sees the principal — the framework's own
  `RequestTracing` previously logged `anon` for every production request. Explicit
  positions use `use_middleware_at` / `use_middleware_with_at` with the new
  `MiddlewareSlot::{BeforeCors, AfterAuth, AfterSpa}`. Pipeline order is now
  SecurityHeaders → RequestId → user(BeforeCors) → CORS → Metrics → RateLimit →
  auth → user(AfterAuth) → SPA → user(AfterSpa) → Router, so 429/413 responses
  carry CORS headers and rate-limited requests are counted.
- **Hosted services run inside a DI scope.** Each `IHostedService::start`/`stop`
  gets a fresh scope: `dispatch_provider().get_owned::<DbContext>()` resolves
  scoped dependencies against that scope and they are disposed when the call
  returns, instead of being cached on the root provider for the process lifetime.
- **`add_pipeline_with` gives pipeline behaviors real constructor injection.**
  `add_pipeline` always required `Default` and discarded the DI resolver, so the
  documented "behaviors resolve dependencies via constructor injection" was a
  no-op. The new
  `add_pipeline_with(|resolver| Arc::new(MyBehavior::new(...)) as Arc<dyn IPipelineBehavior>)`
  receives the resolver at construction time (capture an `Arc` in the closure for
  the simple case; during DI build-time validation the portable resolver call is
  `resolver.get_any(type_name::<T>())` + downcast). A behavior that short-circuits
  with a different response type now produces an error naming the expected type
  and the fix instead of a generic "response type mismatch".
- **`after` hooks run on error paths.** The middleware pipeline now unwinds the
  middlewares that entered when a later `invoke` or the final handler returns an
  error, then returns the first error. Metrics, tracing, compression and cleanup
  finally observe failed requests (previously a `?` skipped the reverse pass).
- **One 401 write path.** Declarative authorization no longer writes its own
  401; it returns `Error::Unauthorized` and the host writes every 401 through
  `problem_response::write_unauthorized`, which sets `application/problem+json`
  and `WWW-Authenticate: Bearer realm="rust-webx"` (RFC 7235). Missing
  credentials and a rejected token keep distinct `detail` text.
- **Rate limiting keys on the real peer address.** Previously every request was
  bucketed under a constant `127.0.0.1`, silently turning per-client limits into
  one global bucket. When the host cannot report a peer address the limiter now
  passes the request through instead of bucketing everyone together.
- **`run()`/`run_at()` bind listeners before anything starts.** A port conflict
  now returns an error (non-zero exit) instead of being logged and followed by a
  successful shutdown; a failed startup also stops the hosted services that
  already started, in reverse order.
- **Shutdown signals are stored, not broadcast.** `ServerHandle::shutdown()` and
  `IHost::stop()` use a `watch` channel, so a signal sent before the accept loops
  start is not lost (the documented `spawn(run); handle.shutdown()` pattern used
  to hang). Connections are asked to close gracefully (`Connection: close`)
  during the drain window instead of being aborted after it.
- **Hosted services stop in reverse start order**, with rollback on a failed
  start. Docs previously disagreed with the implementation on this.
- **SPA index fallback runs after routing.** It is applied only when the router
  has no match and the client explicitly asked for HTML (`Accept: text/html`);
  unmatched API paths and data clients get a real 404. A handler response can no
  longer inherit the SPA file cache policy (`Cache-Control: public`), which used
  to make private JSON publicly cacheable.
- **Oversized declared bodies go through the middleware pipeline.** The eager
  413 response previously bypassed CORS, security headers, access logs, metrics
  and rate limiting; it is now a normal error raised inside the pipeline.
- **`Error::Serialization` only describes request parsing.** Response
  serialization failures are `Error::ResponseSerialization` (500) and body
  state-machine errors are `Error::State` (500), so a server-side bug can no
  longer be reported to the client as a 400/415.
- **`AppMode::from_env()` warns when `APP_ENV` is unset.** The default stays
  `Development` in this release, but a once-per-process warning now tells the
  operator to set `APP_ENV=Production` explicitly.
- **Embedded-asset compression defaults to brotli quality 9.** Quality 11 made a
  clean build of a ~27 MB `wwwroot` take over an hour (the build script is
  single-threaded), which blocked development and CI. Quality 9 is a few percent
  larger and an order of magnitude faster; `WEBX_BROTLI_QUALITY=11` restores the
  old behaviour for size-critical release builds, and changing it now retriggers
  the build script.

### Fixed

- **`rust-ef` upgraded to 2.0.1 (`libsqlite3-sys` 0.39).** The example apps pinned
  rust-ef 1.8.3, which resolved `libsqlite3-sys` 0.28 — affected by
  RUSTSEC-2026-0459 (CVE-2026-119375). Moving to the documented 2.0.1 baseline
  updates rusqlite 0.41 / libsqlite3-sys 0.39 and makes `cargo audit` pass.
- **5xx detail no longer leaks internals.** `Error::Internal` / `Di` / response
  serialization text and file-system paths were served verbatim; they are logged
  (`tracing::error!`) and replaced with a stable detail. File-download and
  ranged-response failures are redacted the same way.
- **`claims` is an ordinary field name again.** The derive special-cased a field
  named `claims` and silently skipped it — even when the user wrote
  `#[frombody] claims: Vec<Claim>` — which also meant a request whose only field
  was `claims` never read the body. That leftover from the removed `#[claims]`
  injection is gone.
- **`r#` identifiers use their unraw wire name.** `#[frombody] r#type: String`
  now binds the JSON key `type` (previously `r#type`), and query/header names
  match serde's behaviour.
- **`#[fromclaim]` reads the raw claim map first.** A token that literally
  carries `user_id` or `tenant` is no longer silently replaced by `sub` /
  `tenant_id`; the dedicated accessors are only a fallback.
- **`Option<composite>` fields on body-less methods are a 400, not a silent
  `None`.** The complex-type guard only covered required fields, so
  `Option<Filter>` on a GET never bound and never failed.
- **`?ids=` (present but empty) binds as `Some(vec![])`.** `Option<Vec<T>>` could
  not express an explicitly empty list: the empty string became one empty element
  and failed to parse.
- **JWT failures no longer echo the decoder's error text** (`InvalidToken`,
  signature/base64 details) into the 401 body.

## [0.8.0] — 2026-11-10

### Breaking

- **`CurrentUser` is now `IdentityUser`** — same fields, same binding
  (`#[fromclaim] user: IdentityUser`, `Option<IdentityUser>`), clearer name: it is a
  read-only projection of `IClaims`, not a persistence entity. Replace `CurrentUser`
  with `IdentityUser` in request structs; the `RequestUser` accessors (`user_id()`,
  `is_in_role()`, `require_user()`) are unchanged.
- **`#[claims]` and `IClaimsCarrier` removed** — identity now comes from
  `#[fromclaim] user: IdentityUser` (or `#[fromclaim("key")]` for a single claim).
  The dispatcher no longer injects a `claims` field; middleware/infrastructure code
  that needs the raw map reads it through `IClaimsExt`.

## [0.7.2] — 2026-11-10

### Added

- **`CurrentUser` in requests** — `#[fromclaim] user: CurrentUser` binds the authenticated
  identity (`id`, `name`, `email`, `tenant_id`, `roles`, `permissions`) as an ordinary
  field; `Option<CurrentUser>` keeps an endpoint usable by anonymous callers. The derive
  also implements `RequestUser` (`user_id()`, `user_name()`, `tenant_id()`,
  `is_in_role("admin")`, `require_user()`), so handlers no longer reach into
  `IHttpContext` or parse claim strings by hand.

## [0.7.1] — 2026-11-10

### Fixed

- **Consumer builds no longer need a direct `inventory` dependency** — `#[handler]`
  and the route macros now submit their registrations through `::webx::inventory`,
  the re-export `rust-webx` already publishes. A project created from the
  quickstart (only `rust-webx`, `serde`, `tokio`) compiles without adding
  `inventory` itself.

## [0.7.0] — 2026-11-10

### Breaking

- **Every request type must derive `WebxRequestMeta`** — the endpoint macros
  bind through `RequestModel`, which the derive implements. A missing derive is
  a compile error with an `add #[derive(WebxRequestMeta)]` hint.
- **Binding failures are 400s** — a value that cannot be parsed, a required
  field that is missing, or an unknown key under `deny_unknown_fields` returns
  `application/problem+json` with `errors: { "field": ["message"] }` keyed by
  **field name**.
- **A form endpoint rejects a non-multipart body with 415.**
- **Field markers are written without underscores**: `#[frompath]`,
  `#[fromquery]`, `#[frombody]`, `#[fromform]`, `#[fromfile]`,
  `#[fromheader]`, `#[fromclaim]`, and `#[request(queryall)]`. The previous
  snake_case spellings are gone.

### Added

- **`#[fromfile("avatar")]`** — binds a file part, and every marker except
  `#[frombody]` now accepts an optional source key (`#[fromquery("q")]`,
  `#[frompath("id")]`, `#[fromform("title")]`).
- **`#[fromheader("X-Tenant")]`** — binds a header, case-insensitively; the bare
  form derives the name from the field (`x_request_id` → `x-request-id`).
- **`#[fromclaim("tenant_id")]`** — binds a claim. `sub`, `roles` and
  `permissions` use their dedicated slots; a required claim on an
  unauthenticated request is 401.
- **`Vec<T>` query fields** — repeated keys (`?id=1&id=2`) and comma lists
  (`?id=1,2`) both bind; the host keeps every query value.
- **Type coercion for every non-body source** — each scalar is parsed with
  `FromStr`, so `page: u32` binds from `?page=2`.
- **One declaration for binding and OpenAPI** — `#[derive(WebxRequestMeta)]`
  emits both `RequestModel::bind` and `param_meta()`, so the spec and the runtime
  cannot disagree; `required` flags mirror the runtime exactly.
- **UTF-8 query decoding** — `%E4%B8%AD` decodes to `中`.

### Changed

- Unmarked fields follow the **request method**: `GET`/`HEAD`/`DELETE`/`OPTIONS`
  bind from the query string, then the route; `POST`/`PUT`/`PATCH` bind from the
  JSON body, then the form, then the query string. Header and claim values are
  never implicit.
- **Body fields bind one at a time** from the JSON object: presence is exact,
  so an absent key falls through to the next source while an explicitly `null`
  or mistyped value is a 400 for that field. `rename`, `rename_all`, `alias`,
  `default`, `flatten`, `deny_unknown_fields` and custom deserializers keep
  their serde meaning; defaults apply only after the fallback chain finds
  nothing.
- Composite fields (`ComponentModel`, `Option<ComponentModel>`,
  `Vec<ComponentModel>`, `#[serde(flatten)]`) bind from the JSON body; custom
  scalars (`Uuid`, enums) bind from query/path/header/claim only when marked
  explicitly.
- `Option<Vec<T>>` distinguishes "absent" (`None`) from "present, empty"
  (`Some([])`).
- `Error::Problem` carries a complete `ProblemDetails` through the pipeline so
  the `errors` extension reaches the client instead of a stringified `detail`.

### Removed

- `FromHttpContext`, `bind_form_request`, `try_deserialize_from_params`,
  `FormDeserializer` and `FormError` — the old single-pass binding helpers.
- `FormFile` no longer implements `Deserialize`. A file handle can only come
  from a parsed multipart body, so upload request structs derive
  `WebxRequestMeta` only (no `Deserialize`).

## [0.6.1] — 2026-11-04

### Fixed

- **CI on Rust 1.99** — `async-trait` updated to 0.1.92, which no longer emits the
  `#[must_use]` attribute that triggered `clippy::double_must_use`. No API change.
- **Security audit** — updated `rustls` 0.23.46, `rustls-webpki` 0.103.16,
  `webpki-roots` 1.0.10, `quinn-proto` 0.11.18, and `zip` 9.3.0. `cargo audit`
  now reports 0 vulnerabilities. The four allowed warnings (unmaintained
  `rustls-pemfile`, unsound `anyhow`/`tokio`, yanked `chacha20`) are dependency
  advisories, not vulnerabilities.
- **Docbit zip extraction on zip 9** — `ZipFile::name()` now returns a `Result`;
  the extractor maps the error to a validation error instead of unwrapping.
- **Coverage job** — replaced `cargo-tarpaulin` (segfaulted on the upload/download
  test binary) with `cargo-llvm-cov`, which produces `coverage/lcov.info`.

## [0.6.0] — 2026-11-04

### Added

- **Global `Culture` configuration** — `Culture.Default` in `appsettings.json`
  (or `APP__Culture__Default`) is the host-wide UI culture. Endpoint names,
  OpenAPI, and the endpoint catalog use it; request headers do not change
  administrative output, so permission/menu records cannot drift with the
  caller's browser language. Default: `"en"`.

  ```json
  { "Culture": { "Default": "zh-CN" } }
  ```

- **`#[display]` / `#[description]` take resource references, not translations** —
  `#[display("literal")]`, `#[display(key = "...")]`, or
  `#[display(key = "...", text = "literal")]`. Translations live in per-culture
  resource files; the active culture resolves them. When no `#[display]` is
  present, the first line of a `///` doc comment is used, and the request type
  name is the last fallback for the name.

  ```rust
  #[post("/api/blog")]
  #[display(key = "endpoint.blog.create.name", text = "博客模块-创建博客")]
  #[description(key = "endpoint.blog.create.description")]
  #[category("博客模块")]
  #[authorize(permission = "blog:create")]
  impl IRequest<BlogPostModel> for CreateBlogPostRequest {}
  ```

- **`#[category]` — optional grouping label** — accepted by the route macros and
  carried by `RouteEntry.category` / `EndpointDescriptor.category` /
  `EndpointInfo.category` (resolved like name/description). It is display-only
  metadata: it does not affect routing or authorization, and OpenAPI uses it as
  the operation tag when set. Localization/resource-key forms match
  `#[display]`.

- **`IStringLocalizer` / `StringLocalizer` / `LocalizationOptions`** — the .NET
  model in Rust: resources are JSON objects, either read from
  `locales/<culture>.json` at startup or embedded with `include_str!`; lookup
  falls back from the exact culture to parent cultures, the default culture, the
  literal fallback, then the key itself. `LocalizedString.resource_not_found`
  marks missing keys.

  ```rust
  // Conventional layout: locales/<culture>.json
  Host::builder().add_localization().build();

  // Single-file deployment: compile resources into the binary
  Host::builder().add_localization_with(
      LocalizationOptions::none()
          .resources("zh-CN", include_str!("../locales/zh-CN.json"))
          .resources("en", include_str!("../locales/en.json")),
  )
  ```

- **`IEndpointCatalog` — the runtime endpoint metadata service** — built once in
  `Host::build()`, registered in DI as `Arc<dyn IEndpointCatalog>`, and exposed
  as `Host::endpoints()` (the `EndpointDataSource` analogue). `all()` returns the
  language-neutral `&[EndpointDescriptor]` (also `Serialize`), `get(method, path)`
  looks one up, and `localized()` / `localized_for(culture)` produce
  `EndpointInfo` rows sorted by `path` then `method`.

  ```rust
  #[derive(Inject)]
  struct ListEndpointsHandler {
      #[inject]
      catalog: Arc<dyn IEndpointCatalog>,
  }

  // In handle:
  let all = self.catalog.all(); // &[EndpointDescriptor]
  ```

  See [`docs/rust-webx/05-request-pattern/route-macros.md`](docs/rust-webx/05-request-pattern/route-macros.md#在-handler-中返回所有路由).

### Changed

- **`#[display]` / `#[description]` / `#[category]` may be declared before or
  after the route macro.** The text macro carries its arguments on an internal
  attribute so the route macro reads them in either order; there is no ordering
  constraint.

- **`RouteEntry.summary` is now `RouteEntry.name`**, and both `name` and
  `description` are `TextRef` resource references instead of strings. OpenAPI
  still publishes the resolved name as `summary`, resolved through the host
  localizer.

- **`generate_openapi_spec(title, version)` is now
  `generate_openapi_spec(title, version, &dyn IStringLocalizer)`**. The document
  uses the localizer's default culture (the configured `Culture.Default`), not a
  per-request locale.

- **`RouteEntry.required_role` / `required_permission` are now
  `RouteEntry.authorization: &[AuthorizeRule]`**. Every `#[authorize]` is kept as
  one rule (no longer collapsed into two scalars), which is what makes multiple
  declarations representable:

  ```rust
  pub struct AuthorizeRule {
      pub roles: &'static [&'static str],        // any-of; empty = unconstrained
      pub permissions: &'static [&'static str],  // any-of; empty = unconstrained
  }
  ```

  All rules must be satisfied (AND); within a rule the two dimensions are ANDed,
  and `roles` / `permissions` accept arrays (`#[authorize(roles = ["admin",
  "auditor"])]`). The 403 problem response now reports `required_roles` /
  `required_permissions` arrays instead of `required_role` / `required_permission`
  strings.

### Deprecated

- **`HostBuilder::use_resource_authorization()`** — endpoints enforce their
  `#[authorize]` rules directly after routing, so there is no policy switch. The
  method is a no-op and will be removed in a future major release.

- **`build_resource_policy_from_routes()`** — a `ResourceAuthorization` policy
  stores one role/permission set per path and cannot faithfully represent several
  rules on one endpoint. Use an `IDynamicAuthorizer` for custom policies.

### Breaking

- Route metadata field renames and type changes above; `RouteEntry::new` now
  takes `name` / `description` (`TextRef`), `category`, and `authorization`
  instead of `summary` / `description` strings and required role/permission
  scalars. Code that read `RouteEntry.summary` / `required_role` must migrate to
  `RouteEntry.name` / `authorization`.
- **`generate_openapi_spec(title, version)` is now
  `generate_openapi_spec(title, version, &dyn IStringLocalizer)`** — pass
  `host.localizer()` or a custom localizer.
- **`StubEndpoint` fields** (host crate) — `auth_required_role`,
  `auth_required_permission`, and `resource_policy` are replaced by
  `authorization: &'static [AuthorizeRule]`. Custom endpoint construction must
  read the rule list instead of two scalars.

See [`docs/rust-webx/16-migration/upgrade-to-0.6.md`](docs/rust-webx/16-migration/upgrade-to-0.6.md)
for the step-by-step migration.


## [0.5.1] — 2026-10-07

### Added

- **`webx::assets` — read embedded files by path**: `webx::assets::read(path)`
  and `webx::assets::read_str(path)` return a file's original contents from the
  table linked by `#[webx::main(embed)]`, anywhere and without a `Host` —
  `std::fs::read` for the binary itself. Verbatim entries come back without a
  copy; brotli entries are decoded once and cached for the life of the process
  (the cache is shared with the SPA middleware). A leading `/` is accepted.
  Only the compiled-in copy is read — the disk overlay and `WEBX_EMBED` play no
  part. `None` when the file is not embedded, or nothing is.

  ```rust
  let config: Option<&'static str> = webx::assets::read_str("config/default.json");
  let logo: Option<&'static [u8]> = webx::assets::read("images/logo.png");
  ```

  The table-level form is `EmbeddedAssets::registered()` (`&'static`) with
  `read` / `read_str` on it, for code that needs the table itself.

  See [`docs/rust-webx/11-production/openapi-spa.md`](docs/rust-webx/11-production/openapi-spa.md#在代码里读取内嵌文件).

### Changed

- `Host::build` looks the table up through `EmbeddedAssets::registered()`, so
  the host and application code share one lookup (including the panic when
  more than one table is registered).


## [0.5.0] — 2026-09-20

> Upgrading from 0.4 or earlier: see
> [`docs/rust-webx/16-migration/upgrade-to-0.5.md`](docs/rust-webx/16-migration/upgrade-to-0.5.md),
> which walks through every breaking change below with verification steps.

### Breaking

- **Import path**: the crate **library names** are now `webx` / `webx_core` /
  `webx_host` / `webx_macros` / `webx_spa` / `webx_openapi`. Package names are
  unchanged (`rust-webx`, `rust-webx-core`, …), so `Cargo.toml` needs no edit —
  only `use` paths and macro paths do.

  ```bash
  # Only the underscore form is a code path; dashed package names are unaffected.
  grep -rl 'rust_webx' --include='*.rs' . | xargs sed -i 's/rust_webx_build/webx/g; s/rust_webx/webx/g'
  grep -rl 'RUST_WEBX' --include='*.rs' . | xargs sed -i 's/RUST_WEBX/WEBX/g'
  ```

  | Item | Before | After |
  |------|--------|-------|
  | Umbrella import | `use rust_webx::*;` | `use webx::*;` |
  | Sub-crate import | `rust_webx_core::…` | `webx_core::…` |
  | Entry macro | `#[rust_webx::main]` | `#[webx::main]` |
  | Embed macro | `rust_webx::spa::embed_assets!()` | `webx::spa::embed_assets!()` |
  | Build-time crate | `rust_webx_build::embed_assets("wwwroot")` | `webx::builder().web_root("wwwroot").build()` |
  | Generated file | `rust_webx_embedded_assets.rs` | `webx_embedded_assets.rs` |

- **Environment variables**: `RUST_WEBX_APP_BASE` → `WEBX_APP_BASE`;
  `RUST_WEBX_EMBED` → `WEBX_EMBED`.
- **SPA entry**: `HostBuilder::embed()` removed. `build.rs` writes the table with
  `webx::builder().web_root(...).build()` and the entry point links it with
  `#[webx::main(embed)]`; plain `#[webx::main]` never bakes assets. Integration
  tests that never run `fn main` register the same table with
  `#[webx::embed_assets]`.
- **Embedded assets are stored compressed** (see Added). Code that reads
  `EmbeddedAsset` fields directly must account for `raw_len` and `encoding`:
  `bytes` is the stored payload, which is only the file itself when `encoding`
  is `Identity`.

### Added

- **Compressed embedded assets**: `build.rs` brotli-encodes every compressible
  file (quality 11) and the SPA middleware hands the stored stream to clients
  that accept `Content-Encoding: br`, decoding once and caching it for clients
  that do not. Media that is already compressed (PNG, WOFF2, ZIP, …) and files
  under 256 bytes stay verbatim. On docbit's 27 MiB `wwwroot` this removes ~80%
  of the embedded footprint — and because static files were never compressed on
  the wire, they are now smaller in transit too.
- **Per-representation `ETag`s**: an embedded file served as brotli carries
  `<etag>-br`, and only responses that can vary by encoding send
  `Vary: Accept-Encoding`.
- **Migration guide**: [`docs/rust-webx/16-migration/upgrade-to-0.5.md`](docs/rust-webx/16-migration/upgrade-to-0.5.md)
  documents the import rename, the environment variables, the SPA embed model and
  the new payload encoding, with a verification checklist and a troubleshooting
  table.

- **Docbit — sixth work (`rust-agent-flow`)**: the `rust-flow` repository is now
  part of the portfolio. Its documentation slug is `rust-agent-flow`, so the
  wiring names it explicitly everywhere it appears: `DocService::WORK_SLUGS`,
  `sibling_doc_relative` (`rust-flow/docs/rust-agent-flow`), the seed exhibition
  row, and both `scripts/copy-ecosystem-docs` variants — the publish bundle now
  carries six doc trees instead of five.
- **Docbit — documentation bundle upload**: `POST /api/works/{slug}/docs`
  (admin-only) installs an uploaded zip as `<app_base>/docs/{slug}` and re-syncs
  the catalog in the same request. Extraction is sandboxed against path
  traversal, symlink entries and zip bombs; the install is an atomic swap with
  rollback, so the served documentation is never left half-replaced. Works with
  no seed template are created from their `INDEX.json`.
- **Docbit — blog media**: `POST /api/media` (authenticated) stores images and
  attachments under `<app_base>/uploads/`, served back by `GET /api/media/{*path}`.
  Raster images are inline; everything else — notably SVG — is sent as a download
  so it cannot execute on this origin. Vditor's `upload`/`insert` toolbar entries
  are wired to it.
- **Docbit — admin UI**: a "上传文档" action on each 作品管理 row, with progress
  and a post-upload summary.

### Changed

- **SPA embed**: `Host::build` layers the compiled-in table under `.use_spa(...)`
  automatically once the table is linked; `.use_spa` is the runtime disk overlay.
- **Build script API**: `webx::builder().web_root(...).build()` (the
  `rust-webx-build` package exposes the `webx` library name).
- **`EmbeddedAsset`** gained `raw_len` and `encoding`
  (`ContentEncoding::Identity` / `Brotli`). `EmbeddedAssets::total_bytes()` is now
  the stored payload size and `total_raw_bytes()` the uncompressed size; the host
  startup log reports both.

### Fixed

- **Docbit admin password**: the built-in `admin@docbit.local` / `admin123`
  account was created on every boot with no environment gate, and the password
  was written to the log. Production now provisions the admin only from
  `DOCBIT_ADMIN_PASSWORD` and never falls back to a built-in password.
- **`rust-webx-build` is now published.** The documented
  `[build-dependencies] rust-webx-build = "…"` dependency resolves; the crate was
  missing from the release lists (`publish.sh` and `.github/workflows/publish.yml`).
- **`cargo doc --workspace` no longer collides.** `rust-webx-build` shares the
  library name `webx` with the umbrella crate, so it is marked `doc = false`
  (it is a build-script helper with no runtime API to browse).
- **Crate-level rustdoc**: the crate roots now use `//!` docs (previously `//`
  comments, which left every docs.rs landing page without a description).
- **`publish.sh --check`** reports a dependent crate whose internal dependency is
  not yet on crates.io as "packages OK; dry-run skipped" instead of a hard
  failure, and its pre-flight now mirrors the CI gates (`fmt`, `clippy -D warnings`,
  workspace tests).


## [0.4.0] — 2026-09-16 — 文件上传与下载基础设施

> **English** · **简体中文** · 迁移指南：[docs/rust-webx/16-migration/upgrade-to-2.9.1.md](docs/rust-webx/16-migration/upgrade-to-2.9.1.md)

### English

#### Added

- **Uploads**: `multipart/form-data` binding into typed request structs. A request
  field declared as `FormFile` is filled from the matching file part; text fields,
  `bool`/numeric/`Option`/`Vec` and unit enums bind as usual. No extra derive and no
  custom middleware — `#[derive(Deserialize)]` is all a request struct needs.
- **Uploads**: file parts stream into a `FormFileBuilder` that buffers in memory up to
  `Form.MemoryThreshold` and then spools to `Form.TempDir`. Peak memory is independent
  of upload size, and spooled files are deleted when the request struct is dropped.
- **Uploads**: `FormFile` API — `file_name()` (sanitised), `original_file_name()`,
  `content_type()`, `size()`, `extension()`, `path()`, `open()`, `read_bytes()`,
  `copy_to()`, `save_as()` (atomic write).
- **Downloads**: `ResponseData` as a response type gives a handler full control of
  status, headers and body: `json` / `text` / `html` / `bytes` / `file` / `no_content`,
  plus `status()` / `content_type()` / `header()` / `download_name()` / `inline_name()`.
- **Downloads**: the `File(...)` family, mirroring ASP.NET Core. A response can come
  from a path (`ResponseData::file`), an async reader of unknown length
  (`ResponseData::file_stream`, sent chunked), or a seekable reader of known length
  (`ResponseData::file_seekable_stream`, which keeps exact `Content-Length` and
  `Range`). `ResponseData::with_file(FileBody)` exposes the file-level knobs:
  `enable_range_processing`, `entity_tag`, `last_modified`.
- **Downloads**: `ResponseData::file` is streamed and automatically carries
  `Content-Length`, `ETag`, `Last-Modified`, `Accept-Ranges` and a RFC 6266/5987
  `Content-Disposition`, and honours `Range` (`206`/`416`), `If-Range`,
  `If-None-Match`/`If-Modified-Since` (`304`) and `HEAD`.
- **Resumable downloads**: `Range` handling is RFC 7233-correct end to end. Ranges are
  coalesced — overlapping, adjacent and duplicate members merge — so a range request
  can never amplify traffic beyond the file size; up to eight disjoint parts are
  answered as `multipart/byteranges` with an exactly computed `Content-Length`; more
  than that falls back to the full representation. Unsatisfiable members are dropped,
  an entirely unsatisfiable set is `416` with `Content-Range: bytes */<len>`, and a
  syntactically invalid member invalidates the whole header (§2.1).
- **Resumable downloads**: correct validator semantics. `If-Range` uses a **strong**
  comparison as RFC 7233 §3.2 requires (a weak tag never matches), while
  `If-None-Match` uses the weak comparison RFC 7232 §3.2 requires. `ETag`s carry full
  mtime precision, so an in-place edit that preserves the file size is still detected;
  `Last-Modified` is suppressed when the mtime is in the future (RFC 7232 §2.2.2); and
  `Accept-Ranges: none` is sent when ranges are unavailable, so download managers stop
  probing instead of guessing.
- **Performance**: one shared 64 KiB `STREAM_BUF_SIZE` for streamed responses and
  spooled uploads (the previous `ReaderStream` default of 4 KiB cost ~16x more
  reads and socket writes per gigabyte); file responses `open()` once and take
  length/mtime from the same handle instead of `metadata()` + `open()`; spooled
  uploads write through a 64 KiB `BufWriter` so `tokio::fs` no longer dispatches
  to the blocking pool once per transport chunk; memory-backed uploads are held in
  a reference-counted `Bytes` so `FormFile::open` no longer copies them;
  `FormFile::copy_to` uses the 64 KiB buffer instead of `tokio::io::copy`'s 8 KiB.
- **Routing**: `HEAD` now falls back to the `GET` route for the same path, so download
  endpoints answer `HEAD` with the same headers and no body.
- **Static files**: `SpaMiddleware` hands files to the host as file bodies, so
  `wwwroot` assets are streamed with the same validators and range support, get MIME
  types from a full extension table, and no longer buffer into memory. It also
  overrides the default `cache-control: no-store` with a caching policy.
- **Config**: new `Form` section (`MaxRequestSize`, `MaxFileSize`, `MaxFieldSize`,
  `MemoryThreshold`, `TempDir`). Multipart requests are measured against it; other
  requests keep using `App.MaxBodySize`. A declared `Content-Length` above the limit
  is refused with `413` before the upload is read.
- **Errors**: `Error::PayloadTooLarge` → `413` and `Error::UnsupportedMediaType` → `415`.
- **Docs**: new chapter [文件上传与下载](docs/rust-webx/05-request-pattern/file-upload-download.md).

#### Changed

- **(breaking)** `IHttpRequest::body_bytes` / `body_text` take `&mut self`: reading the
  body consumes it, and reading it twice now reports an error instead of returning an
  empty body. `read_json_body` takes `&mut dyn IHttpRequest`.
- **(breaking)** `IHttpRequest` gained `content_type()`, `is_multipart()` and
  `multipart()`; `IHttpResponse` gained `write_body(ResponseBody)`. Both have defaults,
  so existing implementations keep compiling.
- **(breaking)** `ResponseData.body` is now a `ResponseBody` (`Bytes` or `File`) and
  `ResponseData` gained a `headers` field; use the constructors instead of a struct
  literal.
- **(breaking)** `IRequest<R>` / `IRequestHandler<T, R>` / `IMediator::send` no longer
  require `R: Serialize`; the bound is enforced where the value is serialized. This is
  what allows `IRequest<ResponseData>`.
- The route dispatch function now receives `&mut dyn IHttpContext` instead of the
  pre-read body, route/query maps and claims, so endpoints can stream the body.
- Request bodies are no longer read eagerly; they stay a live stream until the endpoint
  asks for them.
- `IHttpResponse` no longer defaults to `Content-Type: application/json`; writers set it
  explicitly (all built-in endpoints already did).
- `Cache-Control` defaulting moved from `SecurityHeadersMiddleware` into response
  finalisation, so it can depend on what the response is: `no-store` for ordinary
  responses, `public, max-age=0, must-revalidate` for file responses (an `ETag` paired
  with `no-store` could never be used). Either way an explicit `cache-control` set by
  the application always wins.
- Streamed responses are boxed as `UnsyncBoxBody`, so a body only has to be `Send` —
  requiring `Sync` would rule out most streaming readers.
- `HttpStatus` gained `PARTIAL_CONTENT`, `NOT_MODIFIED`, `PAYLOAD_TOO_LARGE`,
  `UNSUPPORTED_MEDIA_TYPE` and `RANGE_NOT_SATISFIABLE`.

#### Fixed

- **security**: `rustls` bumped to `0.23.45` and `rustls-webpki` to `0.103.15` for
  RUSTSEC-2026-0285 (TLS 1.3 handshake messages could be accepted across encryption
  level boundaries).
- `crates/spa` MIME lookup replaced with the full extension table (`.csv`, `.md`,
  `.webp`, `.mp4`, … no longer fell through to `application/octet-stream`).
- Static assets are no longer forced to `cache-control: no-store`.
- `docs/rust-webx/13-extensibility/custom-endpoints.md` no longer claims a custom
  `IEndpoint` can be registered through `register()`; it documents the two supported
  escape hatches.

#### Reference apps

- **dmbit**: inventory export is a real `text/csv` download with a
  `Content-Disposition` filename; inventory import is a real `multipart/form-data`
  upload (`file` + `confirm_update`) instead of a JSON-encoded CSV string.

### 简体中文

#### 新增

- **上传**：`multipart/form-data` 绑定到类型化请求结构体。字段声明为 `FormFile`
  即可接收对应文件部分；文本、布尔、数值、`Option`、`Vec` 与单元枚举照常绑定。
  请求结构体只需 `#[derive(Deserialize)]`，无需额外派生或中间件。
- **上传**：文件部分以流式写入 `FormFileBuilder`，超过 `Form.MemoryThreshold`
  即落盘到 `Form.TempDir`。峰值内存与文件大小无关，临时文件随请求结构体释放自动删除。
- **上传**：`FormFile` 提供 `file_name()`（已净化）、`original_file_name()`、
  `content_type()`、`size()`、`extension()`、`path()`、`open()`、`read_bytes()`、
  `copy_to()`、`save_as()`（原子写入）。
- **下载**：响应类型写 `ResponseData` 即可完全掌控状态码、响应头与响应体：
  `json` / `text` / `html` / `bytes` / `file` / `no_content`，配合
  `status()` / `content_type()` / `header()` / `download_name()` / `inline_name()`。
- **下载**：对齐 ASP.NET Core 的 `File(...)` 家族。响应内容可以来自磁盘路径
  （`ResponseData::file`）、未知长度的异步读取器（`ResponseData::file_stream`，
  以 chunked 发送）、或已知长度且可 seek 的读取器
  （`ResponseData::file_seekable_stream`，保留精确 `Content-Length` 与 `Range`）。
  `ResponseData::with_file(FileBody)` 暴露文件级开关：
  `enable_range_processing`、`entity_tag`、`last_modified`。
- **下载**：`ResponseData::file` 流式发送，自动带 `Content-Length`、`ETag`、
  `Last-Modified`、`Accept-Ranges` 与符合 RFC 6266/5987 的 `Content-Disposition`，
  并支持 `Range`（`206`/`416`）、`If-Range`、`If-None-Match`/`If-Modified-Since`
  （`304`）与 `HEAD`。
- **断点续传**：`Range` 处理端到端符合 RFC 7233。区间先做合并——重叠、相邻、
  重复的成员都会合并——因此范围请求不可能放大流量到超过文件本身；最多 8 个不相交
  区间会以 `multipart/byteranges` 应答，`Content-Length` 精确计算；超过上限则退回
  完整响应。不可满足的成员被丢弃，全部不可满足时返回 `416` 与
  `Content-Range: bytes */<len>`；语法非法的成员会使整个头失效（§2.1）。
- **断点续传**：校验器语义正确。`If-Range` 按 RFC 7233 §3.2 使用**强**比较
  （弱标签永不匹配），`If-None-Match` 按 RFC 7232 §3.2 使用弱比较。`ETag` 保留完整
  mtime 精度，因此原地修改但大小不变也能被识别；mtime 在未来时不发送
  `Last-Modified`（RFC 7232 §2.2.2）；不支持范围请求时显式发送
  `Accept-Ranges: none`，下载工具不必再试探。
- **性能**：流式响应与落盘上传共用 64 KiB 的 `STREAM_BUF_SIZE`（`ReaderStream`
  原先默认 4 KiB，每 GiB 会多出约 16 倍的 read 与 socket 写入）；文件响应只
  `open` 一次并从同一句柄取长度与 mtime，不再 `metadata()` 后再 `open()`；
  落盘上传走 64 KiB `BufWriter`，`tokio::fs` 不再为每个传输分片调度一次阻塞线程池；
  内存态上传改用引用计数的 `Bytes` 承载，`FormFile::open` 不再复制；
  `FormFile::copy_to` 改用 64 KiB 缓冲，而非 `tokio::io::copy` 的 8 KiB。
- **路由**：`HEAD` 自动回退到同路径的 `GET` 路由，下载端点的 HEAD 头部与 GET 一致、无响应体。
- **静态文件**：`SpaMiddleware` 改为交给宿主流式发送文件，`wwwroot` 资源同样获得
  校验器与范围请求支持，MIME 改用完整扩展名表，不再整份读入内存；并覆盖了默认的
  `cache-control: no-store`。
- **配置**：新增 `Form` 配置节（`MaxRequestSize`、`MaxFileSize`、`MaxFieldSize`、
  `MemoryThreshold`、`TempDir`）。multipart 请求按此度量，其余请求仍用
  `App.MaxBodySize`；声明超限的 `Content-Length` 会在读取上传内容前直接返回 `413`。
- **错误**：新增 `Error::PayloadTooLarge` → `413`、`Error::UnsupportedMediaType` → `415`。
- **文档**：新增[文件上传与下载](docs/rust-webx/05-request-pattern/file-upload-download.md)章节。

#### 变更

- **（破坏性）** `IHttpRequest::body_bytes` / `body_text` 改为 `&mut self`：读取即消费，
  重复读取会返回明确错误而不是空 body；`read_json_body` 改为接收 `&mut dyn IHttpRequest`。
- **（破坏性）** `IHttpRequest` 新增 `content_type()`、`is_multipart()`、`multipart()`；
  `IHttpResponse` 新增 `write_body(ResponseBody)`。两者都有默认实现，现有实现仍可编译。
- **（破坏性）** `ResponseData.body` 改为 `ResponseBody`（`Bytes` 或 `File`）并新增
  `headers` 字段；请改用构造方法而不是结构体字面量。
- **（破坏性）** `IRequest<R>` / `IRequestHandler<T, R>` / `IMediator::send` 不再要求
  `R: Serialize`，约束移到真正序列化的位置。这是 `IRequest<ResponseData>` 能成立的前提。
- 路由 dispatch 函数改为接收 `&mut dyn IHttpContext`，端点因此可以流式读取请求体。
- 请求体不再预先读入内存，在使用之前一直是活的流。
- `IHttpResponse` 不再默认 `Content-Type: application/json`，由写入方显式设置。
- `Cache-Control` 的默认值从 `SecurityHeadersMiddleware` 移到响应收尾阶段，
  以便按响应类型区分：普通响应 `no-store`，文件响应
  `public, max-age=0, must-revalidate`（`ETag` 配 `no-store` 永远用不上）。
  两种情况都只在应用未显式设置 `cache-control` 时生效，显式设置始终优先。
- 流式响应的 body 改用 `UnsyncBoxBody` 装箱，只要求 `Send`——要求 `Sync` 会
  排除掉大多数流式读取器。
- `HttpStatus` 新增 `PARTIAL_CONTENT`、`NOT_MODIFIED`、`PAYLOAD_TOO_LARGE`、
  `UNSUPPORTED_MEDIA_TYPE`、`RANGE_NOT_SATISFIABLE`。

#### 修复

- **安全**：`rustls` 升级到 `0.23.45`、`rustls-webpki` 升级到 `0.103.15`，修复
  RUSTSEC-2026-0285（TLS 1.3 握手消息曾可跨加密层级被接受）。
- `crates/spa` 的 MIME 推断改用完整扩展名表（`.csv`、`.md`、`.webp`、`.mp4` 等
  不再落到 `application/octet-stream`）。
- 静态资源不再被强制 `cache-control: no-store`。
- 修正 `custom-endpoints.md` 中「可在 `register()` 里注册自定义 `IEndpoint`」的错误说明。

#### 参考应用

- **dmbit**：库存导出改为带 `Content-Disposition` 的 `text/csv` 真下载；
  库存导入改为真正的 `multipart/form-data` 上传（`file` + `confirm_update`），
  不再把 CSV 编码进 JSON 字符串。

## [0.3.7] — 2026-09-01 — rust-ef 1.8.3 + docbit DbContext

> **English** · **简体中文** · 迁移指南：[docs/rust-webx/16-migration/upgrade-to-2.9.1.md](docs/rust-webx/16-migration/upgrade-to-2.9.1.md)

### English

#### Fixed

- **docbit**: migrate host seed / handler writes to `DbContext` add/update mutations required by rust-ef 1.8.
- **deps**: bump workspace `rust-ef` / `rust-ef-sqlite` / `rust-ef-mysql` to **1.8.3** (String FK `EntityType` fix).

### 简体中文

#### 修复

- **docbit**：主机种子与 handler 写入改为 rust-ef 1.8 所需的 `DbContext` add/update。
- **依赖**：工作区 `rust-ef` 系列升级到 **1.8.3**。

## [0.3.6] — 2026-09-01 — rust-dix 0.7 / rust-ef 1.8.2

> **English** · **简体中文** · 迁移指南：[docs/rust-webx/16-migration/upgrade-to-2.9.1.md](docs/rust-webx/16-migration/upgrade-to-2.9.1.md)

### English

#### Changed

- **DI / ORM**: `rust-dix 0.7` + `rust-ef 1.8.2` (single ServiceProvider graph; inject diagnostics; built-in `ScopeFactory`).

### 简体中文

#### 变更

- **DI / ORM**：升级到 `rust-dix 0.7` 与 `rust-ef 1.8.2`。

## [0.3.5] — 2026-08-31 — Cors appsettings bind + docbit Production

> **English** · **简体中文** · 迁移指南：[docs/rust-webx/16-migration/upgrade-to-2.9.1.md](docs/rust-webx/16-migration/upgrade-to-2.9.1.md)

### English

#### Fixed

- **CorsSection**: bind PascalCase `Origins` / `Methods` / `Headers` from `appsettings*.json` (previously ignored → default `*`, Production fail-fast panic).
- **docbit Production**: CORS whitelist for `https://www.lusida.net` (+ apex); `TrustProxy` for reverse proxy; SiteUrl `www.lusida.net`.
- **run.sh**: require `JWT_SECRET` / `APP__Jwt__Secret` before start; document lusida.net overrides.

### 简体中文

#### 修复

- **CorsSection**：正确绑定 appsettings 中的 PascalCase CORS 字段（此前回退为 `*`，生产启动直接 panic）。
- **docbit 生产配置**：CORS 含 `www.lusida.net`；反代 `TrustProxy`；站点 URL。
- **run.sh**：启动前校验 JWT 环境变量。

## [0.3.4] — 2026-08-31 — Docbit SQLite-only and rustls

> **English** · **简体中文** · 迁移指南：[docs/rust-webx/16-migration/upgrade-to-2.9.1.md](docs/rust-webx/16-migration/upgrade-to-2.9.1.md)

### English

Maintenance release focused on simpler docbit production packaging and OpenSSL-free TLS on Unix.

#### Changed

- **docbit**: SQLite-only runtime (MySQL path removed from production docs, compose, and host wiring).
- **rust-webx-host / docbit**: `reqwest` uses `rustls-tls` (no OpenSSL on Unix); `testing` feature not enabled for docbit production builds.
- **Docbit publish**: `publish.ps1 -Linux` cross-compiles `docbit-host` for `x86_64-unknown-linux-gnu` (Zig linker wrappers under `.tools/`).

### 简体中文

维护版本：docbit 仅 SQLite 部署，以及 Unix 上免 OpenSSL 的 TLS。

#### 变更

- **docbit**：生产环境仅 SQLite（移除 MySQL 相关说明与编排）。
- **rust-webx-host / docbit**：`reqwest` 使用 `rustls-tls`；生产构建不启用 `testing`。
- **Docbit 发布**：`publish.ps1 -Linux` 支持交叉编译。
## [0.3.3] — 2026-08-31 — Docbit cross-compile and docs

> **English** · **简体中文** · 迁移指南：[docs/rust-webx/16-migration/upgrade-to-2.9.1.md](docs/rust-webx/16-migration/upgrade-to-2.9.1.md)

### English

Maintenance release: docbit-host cross-compile tooling, ecosystem docs publishing, and documentation polish. Published crate APIs are unchanged from 0.3.2.

#### Changed

- **docbit-host**: use `native-tls` with vendored features instead of `openssl-sys` for Windows → linux-gnu cross builds.
- **Docbit publish**: copy ecosystem docs from source repos; PowerShell 5.1 UTF-8 BOM on scripts; Path wildcard fix for doc copy.
- **Docs**: standardized `INDEX.json` metadata; exhibition titles and descriptions in docs seed.

### 简体中文

维护版本：docbit-host 交叉编译、生态文档发布与文档润色。已发布 crate 的 API 与 0.3.2 一致。

#### 变更

- **docbit-host**：交叉编译改用 `native-tls` vendored。
- **Docbit 发布脚本**与**文档 INDEX/展览**更新。
## [0.3.2] — 2026-08-31 — Architecture remediation Phases 1–4

> **English** · **简体中文** · 迁移指南：[docs/rust-webx/16-migration/upgrade-to-2.9.1.md](docs/rust-webx/16-migration/upgrade-to-2.9.1.md)

### English

Breaking and behavioral changes from the architecture remediation (Phases 1–4). Migration guide: [docs/ARCHITECTURE_REMEDIATION.md](docs/ARCHITECTURE_REMEDIATION.md).

#### Breaking

- **Orphan routes/handlers fail at startup** — `HostBuilder::build()` panics when a route lacks `#[handler]`, a handler lacks a route, or duplicate `#[handler]` registrations exist. Run `cargo run -p <host> -- --doctor` before deploy.
- **SPA no longer serves `/api/*` unknown paths** — unmatched API routes return 404/501 from the router, not `index.html`.
- **`global_provider()` / `set_global_provider()` deprecated** — use `host.provider()` or `dispatch_provider()` inside `DispatchRuntime` scope. `Host::build()` no longer sets process-wide provider.
- **`register_handlers!` deprecated for HTTP** — inventory + `#[handler]` is the sole HTTP registration path; macro retained for Mediator-only scenarios.

#### Added

- **`DispatchRuntime`** on each `Host` — instance-scoped provider + `HandlerCache`; HTTP and `IHostedService::start` run inside `dispatch_runtime().run()`.
- **Query binding** — GET/DELETE merges route + query params via `Deserialize`.
- **`#[authorize(permission = "…")]`** — parsed into route metadata; Resource Auth via `use_resource_authorization()`.
- **`#[derive(WebxRequestMeta)]`** — OpenAPI query/path/body param metadata from field attributes (`#[from_query]`, `#[from_route]`, `#[from_body]`).
- **Route diagnostics** — `--doctor` reports orphan routes/handlers and duplicate registrations with fix hints.

#### Changed

- **Middleware order** — CORS → JWT → SPA → Router; `SpaMiddleware` skips `/api/*`.
- **Stub endpoints** — without dispatch return **501** (RFC 7807), not silent 200 stubs.
- **Docbit/dmbit** — `DbInitService` uses `dispatch_provider()`; GET DTOs use `WebxRequestMeta`.

#### Documented (not changed)

- **`jwt_secret()`** remains a process-wide config shim (separate from DI); see security-best-practices.md.

### 简体中文

架构整改 Phase 1–4 的破坏性变更与行为调整。迁移请参阅 [ARCHITECTURE_REMEDIATION.md](docs/ARCHITECTURE_REMEDIATION.md)。

#### 破坏性变更

- **孤儿路由/Handler 启动即 panic** — 运行 `cargo run -p <host> -- --doctor` 排查。
- **`/api/*` 未匹配路径不再返回 SPA `index.html`**。
- **`global_provider()` 已弃用** — 改用 `dispatch_provider()` / `host.provider()`。
- **HTTP 不再以 `register_handlers!` 为主路径** — 使用 inventory + `#[handler]`。

#### 新增

- **`DispatchRuntime`**、**Query 绑定**、**`#[authorize(permission)]`**、**`WebxRequestMeta`**、**`--doctor` 路由诊断**。

#### 变更

- 中间件顺序、Stub 501、Docbit GET DTO OpenAPI 元数据。

## [0.3.1] — 2026-08-16 — crates.io 再发布对齐 · Re-release alignment

> **English** · **简体中文** · 迁移指南：[docs/rust-webx/16-migration/upgrade-to-2.9.1.md](docs/rust-webx/16-migration/upgrade-to-2.9.1.md)

### English

The `rust-webx` crate family has been re-published to crates.io and is now managed
under the `Rust-Framework` organization.

### Changed

- **crates.io re-publish**: `rust-webx` / `rust-webx-core` / `rust-webx-host` /
  `rust-webx-macros` / `rust-webx-spa` / `rust-webx-openapi` aligned; repository
  metadata (`license`, `repository`, `documentation`) aligned with the GitHub repo.
- **Automated publishing**: new GitHub Actions `publish.yml` publishes crates in
  dependency order on `v*` tag push.
- **Docs landing page**: added `docs/README.md` bilingual navigation.

> Maintenance release; the runtime API is unchanged.

### 简体中文

- **crates.io 再发布**：`rust-webx` / `rust-webx-core` / `rust-webx-host` / `rust-webx-macros`
  / `rust-webx-spa` / `rust-webx-openapi` 全系重新发布到 crates.io，归入 `Rust-Framework`
  组织统一管理；仓库元数据（`license`、`repository`、`documentation`）对齐 GitHub 仓库。
- **自动化发布**：新增 GitHub Actions `publish.yml`，推送 `v*` tag 时按依赖顺序自动发布。
- **文档落地页**：新增 `docs/README.md` 中英文档导航入口。

> 本版本为发布维护迭代，不改变运行时 API。

## [0.3.0] — 2026-07-09

### Changed (Breaking)

- **`HandlerRegistration.factory` / `HandlerEntry.factory`** signature: `fn(&dyn IServiceResolver) -> Box<dyn Any + Send>` → `fn(&dyn IServiceResolver) -> Result<Box<dyn Any + Send>>`. The `#[handler]` macro generates the new signature automatically; only manual `HandlerRegistration` constructions need updating.

### Fixed

- **Cache stampede**: `get_or_create` / `get_or_try_create` use per-key mutex + double-check to prevent thundering herd under high concurrency.
- **`MemoryCache` lock contention**: `get` / `exists` use read-lock-first (clone data → drop → short write lock for refresh) instead of write-lock for every read.
- **`MemoryCache` eviction**: FIFO via `VecDeque` replaces random `keys().next()` for predictable, fair eviction.
- **Macro panics**: `#[handler]`-generated factory/call functions return `Result` instead of `panic!`/`expect` on downcast failure.
- **`RequestIdMiddleware`**: propagates upstream `x-request-id` header instead of always generating a new UUID.
- **413 short-circuit**: `handle_request` skips the pipeline when `HttpContext::new` already set a 4xx response (prevents deserialization errors from overwriting 413 Payload Too Large).
- **`RequestTracing`**: propagates upstream `x-request-id` as `x-trace-id` (lock-free `AtomicU64` for sequence).
- Various clippy warnings resolved across macro-generated code and test scaffolding.

### Added

- Integration test suite (`request_path_test.rs`) covering 16 request-processing paths: GET/POST/PUT/DELETE, path params, JSON body, 400/404/405/413/422/500 status mapping, x-request-id propagation, unit-response 204.

## [0.2.1] — 2026-07-08

### Changed

- **Unified dispatch**: HTTP endpoints and `Mediator::send` share `dispatch::dispatch` (HandlerCache → scope → pipeline → handler).
- **Handler lookup**: `HandlerRegistration` adds `req_type_id: TypeId` for reliable in-process dispatch.
- **`add_mediator()`**: registers `Mediator` as transient (DI-injectable after host build).
- **`HandlerRegistry`**: type alias for `HandlerCache`.

### Fixed

- docbit `DocService` resolves monorepo docs at `<workspace>/docs` when `<app_base>/docs` is absent.
- docbit startup recreates SQLite schema on datatype mismatch; skips doc index when docs dir missing.

## [0.2.0] — 2026-07-08

### Changed

- **Rebrand**: crate series renamed from `rust-webapp` to `rust-webx` (`rust_webx` import path).
- **DI**: upgraded to `rust-dix 0.6` (formerly `rust-dicore 0.5`); `build()` returns `Arc<ServiceProvider>`; `get()` / `get_owned()` return `Result`.
- **ORM**: upgraded to `rust-ef 1.5.1` (+ `rust-ef-sqlite`, `rust-ef-mysql` from crates.io).
- Removed local `[patch.crates-io]` overrides for rust-ef; all ecosystem crates resolve from crates.io.

### Fixed

- `ScopeFactory` trait import for per-request DI scopes (`create_scope()`).
- Mediator / host tests adapted to rust-dix 0.6 `ServiceProvider` API.

### Migration — 0.1.x → 0.2.0

1. `Cargo.toml`: `rust-webapp = "0.1"` → `rust-webx = "0.2"`.
2. `use rust_webapp::*` → `use rust_webx::*`.
3. `rust_dicore` → `rust_dix`; `rust-dicore` → `rust-dix`.
4. Remove `Arc::new()` around `ServiceCollection::build()`; handle `Result` from `get()` / `get_owned()`.
5. `rust-ef = "1.5.1"` with provider crates on crates.io (no path patch).

## [0.2.0] — production readiness (docbit)

### Added

- `JWT_SECRET` environment variable support (overridden by `APP__Jwt__Secret`).
- Production fail-fast when JWT secret is missing, short, or a known placeholder.
- docbit production middleware stack: rate limit, compression, timing, request tracing.
- `docbit/Dockerfile`, `docbit/docker-compose.yml`, `docbit/.env.example`, `docbit/publish.sh`, `docbit/PRODUCTION.md`.
- CI job: Docker build for docbit.

### Framework production fixes (0.2.0)

- **Dynamic health checks**: `/health` and `/health/ready` evaluate probes per request; `fail` returns HTTP 503.
- **SIGTERM**: Unix graceful shutdown via tokio signal listener (alongside Ctrl+C).
- **`IHost::stop()`** and **`run_at()`** now trigger shutdown and run hosted service lifecycle.
- **Production fail-fast** for CORS wildcard `*`.
- **OpenAPI UI** registered only in Development mode.
- Tests: runtime health probe, production guard panics, `APP__Jwt__Secret` precedence.

### Framework production fixes (0.2.0) — continued

- **Unified error format**: 401/403/429/413 统一为 RFC 7807 `application/problem+json`（`problem_response` 模块）。
- **SIGTERM / shutdown tests** + **TLS HTTPS 集成测试**（rcgen 自签证书）。
- **docs/rust-webx** 批量更新：`rust_dix`、`add_memory_cache`、TLS/health API。

### Framework P2 (0.2.0)

- **RateLimit appsettings**：`RateLimit.Enabled/RequestsPerSecond/BurstSize/MaxTrackedIps`，build 时自动注册中间件。
- **Rate limit LRU**：超过 `MaxTrackedIps` 时淘汰最久未刷新的 IP bucket。
- **`GET /metrics`**：Prometheus text 格式（`Metrics.Enabled`）。
- docbit Production 改用 appsettings 配置 RateLimit/Metrics。
- 测试：openapi spec、spa 工具函数、metrics 集成、rate limit LRU。

### Changed

- `appsettings.Production.json`: JWT secret removed from file; must be supplied via env.

### Known limitations (0.2.0)

- **OpenTelemetry export**: not built-in; use structured JSON logs (Production), `RequestTracing` middleware, and optional `GET /metrics` (Prometheus). OTLP planned for a future minor release.
- **rust-ef insert ID**: `save_changes` does not backfill auto-increment IDs (1.5.1); docbit handlers re-query by natural keys (documented as `FIXME(upstream)`).

## [0.1.0] — 2026-06

Initial release as `rust-webapp` (superseded by 0.2.0 rebrand).
