# 资源服务器与生产化 PDP（W-04 / W-05）

> 来源：迭代计划报告 `reports/upstream-service-split-iteration-plan.md` §5.7 / §6.1 / §7.4。
> 本页是 W-04（资源服务器，P0-min）与 W-05（PDP 客户端生产化，P0-min）的**权威设计页**：
> 判定语义、API 形状、安全约束、指标基数与跨工作树接线点。代码实现位于
> `crates/host/src/resource_access.rs`、`revocation.rs`、`authorization_http.rs`、
> `auth_jwks.rs`、`auth.rs` 与 `crates/core/src/security/revocation.rs`。
>
> 全部为**加性**改动：未声明策略的路由、未启用配置的客户端，行为与基线完全一致；
> 不引入新传输、新 crate 或第三方依赖膨胀。

## 1. W-04 资源服务器

### 1.1 路由/路由组级 audience 与 scope 策略

`HostBuilder::use_route_access(prefix, policy)`（等价地，`AuthenticationMiddleware::with_access_policies`）
按 URL 前缀挂载 `RouteAccessPolicy`，认证完成后在中间件内求值。

| 维度 | 语义 | 判定 |
|------|------|------|
| `with_audiences([...])` | **any-of**：token `aud`（字符串或 JSON 数组，RFC 7519 §4.1.3）命中任一声明值即满足 | 未命中 → 403 |
| `with_scopes([...])` | **all-of**：声明的 scope 必须**全部**出现在 token scope 集合中，缺任一即不满足 | 未命中 → 403 |

求值顺序遵循 RFC 6750：

1. **未认证 / 无有效 token**（匿名、scheme 未命中、claims 为空）→ `401 invalid_token`，
   挑战头 `WWW-Authenticate: Bearer realm="...", error="invalid_token"`。
2. **已认证但缺 scope / audience** → `403 insufficient_scope`，挑战头
   `WWW-Authenticate: Bearer realm="...", error="insufficient_scope"`；响应体不回显具体
   token 或敏感字段。
3. 策略满足 → 继续管线，claims 保持在上下文里。

**未声明任何策略的路径行为完全不变**：中间件不拦截、不强制认证。前缀匹配是最长前缀
优先（`prefix_matches`），与现有路由声明体系并存，不替换 `#[authorize]` /
`IDynamicAuthorizer`。

`IClaims` 增加带默认实现的 `scopes()` / `audiences()`；不建模 scope/audience 的 claims
类型默认返回空列表，保持旧实现可编译。

### 1.2 按部署模式强制校验受众

`DeploymentSection` 由 W-12 在 `core/config.rs` 定义
（字段 `{Mode, MultiReplica, PreStopDelayMs, ShutdownTimeoutMs}`）；本处提供受众强制入口，
并已完成与 W-12 的接线：

- `webx_host::resource_access::{DeploymentMode, enforce_audiences_for_mode}`。
- `webx_core::config::DeploymentMode` 映射：`Standalone → Standalone`，
  `Distributed | Kubernetes → Distributed`（`#[non_exhaustive]` 的未知模式按更严格的
  `Distributed` fail-closed 处理）。
- `DeploymentMode::Standalone`：保持基线默认，空受众配置通过。
- `DeploymentMode::Distributed`：多副本部署要求配置了受信受众列表；**缺少配置则启动失败**
  （fail-closed），已配置则通过。

**接线位置**：`crates/host/src/server.rs` 的 `HostBuilder::config_violations`，与
`JwtValidation::from_section(&options.jwt)` 同一校验阶段。仅当 `auth_enabled` 为真且
JWT 配置解析成功时，取有效 `JwtValidation`（显式 `use_jwt_validation` 覆盖优先，否则
section 解析结果）的 `audiences()`，连同 `options.deployment.mode` 调用
`enforce_audiences_for_mode`；失败作为 `Deployment.Mode` 配置违规汇总进启动错误。
回归测试见 `crates/host/tests/resource_server_test.rs`
（`distributed_deployment_requires_jwt_audiences_at_host_build`）。

### 1.3 JWKS 未知 kid 冷却、指标与轮换演练

`auth_jwks.rs` 保留既有 `with_min_refresh_interval` 最小刷新间隔；在此之上：

- **未知 kid 强刷冷却 / 限频**：命中未知 kid 时触发一次受控刷新；冷却窗口内的后续未知
  kid 直接被拒绝（不打到 IdP），不能被随机 kid 打爆身份提供方。多来源 / issuer 绑定逻辑
  不回归。
- **低基数指标快照**：`JwksMetricsSnapshot { unknown_kid_total, forced_refresh_total,
  cooldown_rejected_total }`，经 `metrics_snapshot()` 查询。计数标签**不**携带 kid / issuer
  原值，避免无基数增长。
- **轮换演练测试**：旧 kid → 新 kid 轮换可刷新并解析新 kid；并发未知 kid 合并为一次刷新，
  其余由冷却门限拒绝；指标计数与冷却拒绝可观测。

### 1.4 撤销事件 `webx.auth.revoked` 与监听端口

复用既有 `IEventPublisher` / `EventMessage` 事件传输，**不新增传输**：

- core `security/revocation.rs`：`RevocationEvent`（`jti` / `session_id` / `subject` /
  `tenant_id` / `reason` / `revoked_at_unix_secs` / `schema_version=1`）与
  `IRevocationListener` 端口。事件**不含** token、签名、refresh secret 或请求体；可选字段
  缺失即序列化为 `null`/省略，缺省不是授权信号。
- host `revocation.rs`：`RevocationNotifier` 做失败隔离扇出——单个监听者失败不回滚、不中断
  其余监听者；`RevocationNotifyingSessionStore` 包装 `ISessionStore`，在
  `revoke` / `revoke_until` / `revoke_all_for_subject` / `revoke_by_refresh_family`
  成功后发布事件并通知监听者。
- `HostBuilder::add_revocation_listener(listener)` 注册监听者；装配时把监听者与事件 publisher
  组成 notifier 并包裹会话存储。**无监听者时行为不变**；监听者失败不破坏主流程、不无限增长。

## 2. W-05 PDP 客户端生产化

端口 `IAuthorizationClient`（`check` / `check_batch`）与公开结构体字面量构造保持兼容；
新增能力全部经 builder / 辅助方法加性提供，不给 `AccessCheck` 增加新的 pub 字段。

### 2.1 协议 profile

- **默认严格 `StrictDecision`**：只接受 `{"decision":"allow"|"deny"}`（大小写不敏感）。
- **`DecisionProfile::AllowedReason`**：可映射 `{"allowed": bool, "reason": string}`。
- 未知形状、类型错误（如 `allowed` 非布尔）一律 **fail-closed**：返回 503，不猜 Allow；
  错误信息不携带上游 URL 或响应体。

### 2.2 鉴权头来源

`AuthorizationHttpConfig` 保留既有 `bearer_token: Option<String>`；加性支持
`secret_bearer: SecretBearerSource { name, provider: Arc<dyn ISecretStore> }`：

- 优先级：静态 `bearer_token` 行为不变；配置密钥来源时经 `ISecretProvider` 解析。
- 解析失败 fail-closed（503），不发起请求。
- `Debug` 全量脱敏，密钥不进日志 / 调试输出。

### 2.3 `AccessCheck` 扩展上下文

- `AccessCheck::builder()` / `AccessCheckBuilder` 提供扩展上下文的加性构造方式；既有结构体
  字面量继续可用（2.x 兼容）。
- 上下文走既有 `context` map，**全量进入缓存键与请求体**；键按有序序列化，保证同输入
  同键、不同输入键隔离。

### 2.4 `ttl_ms` 与缓存 TTL

- 解析 PDP 响应可选 `ttl_ms`（数字或数字字符串）；非法 / 0 / 超大值安全钳制到
  `1s..=300s`。
- 缓存 TTL = `min(pdp_ttl_ms, cache_max_ttl)`；无 token remaining 时取前两者。
- **Deny 永不缓存**：撤权 / 禁用最迟 `cache_ttl` 后生效；缓存里也不保存 Deny 原因。

### 2.5 按租户配额缓存

- 全局条目上限之外，实现**每租户条目配额**（有界、FIFO 淘汰）；超配额时淘汰该租户最旧条目，
  不跨租户清理。
- 缓存键包含 `tenant` 与全部 `AccessCheck` 字段；租户之间不串缓存。

### 2.6 批量合并 / 单飞（singleflight）

- 并发相同 check 合并为一次 PDP 往返：等待者共享 leader 结果。
- 失败不缓存、不永久挂起、取消安全、不跨键串结果。
- 既有 `check_batch` 批接口与 `max_batch` 限制保留不变。

### 2.7 熔断、预算与路由级 fail 策略

复用 core `resilience` 的 `CircuitBreaker` / `CircuitBreakerPolicy` 与 `RequestBudget` /
deadline：

- 配置化熔断：打开后快速 fail-closed，不等待上游；半开探针沿用核心状态机。
- 整次交换（请求 + 读响应体 + 解析）受配置 deadline 约束。
- **FailPolicy**：
  - `FailClosed`（默认）：任何错误 → 503，永不变 Allow。
  - `AllowStaleCache`（默认关闭）：仅放行**未过期或过期后 ≤ stale_window 的正缓存 Allow**；
    Deny 不可用；过期超出 stale_window 仍 fail-closed。

### 2.8 指标（低基数标签）

| 指标 | 类型 | 标签 |
|------|------|------|
| `pdp_checks_total` | counter | `outcome ∈ {allow, deny, error, stale_allow}` |
| `pdp_cache_hits` | counter | 无 |
| `pdp_cache_misses` | counter | 无 |
| `pdp_cache_stale_allows` | counter | 无 |
| `pdp_breaker_state` | gauge | 0 closed / 1 open / 2 half-open |

标签只用固定枚举；**不**把 tenant / subject / permission 等高基数或敏感值做成标签。
指标经既有 `IMeter` 接入；无 meter 时为空操作。

### 2.9 出站重试（`RetryPolicy`，默认关闭）

复用 core `resilience::RetryPolicy`，对幂等读检查做有界重试：

- **默认关闭**：`retry: None`（基线行为）只发一次请求，不重试、不引入退避；既有调用方行为不变。
- **可重试类别**（按策略 `RetryClass` 选择）：连接建立失败、超时，以及 `408 / 425 / 429 / 502 / 503 / 504`。
  `401 / 403` 与其余 `4xx / 5xx`、被拒绝的目的地、畸形答案、超大响应体、协议错误一律**不重试**。
- **不重试的前置条件**：熔断打开、密钥解析失败在进入重试循环前直接 fail-closed，绝不触网。
- **预算与退避**：令牌桶预算限制重试放大（成功后回补）；尝试次数受策略上限约束；退避按指数 + 可选抖动计算，
  当策略 `honor_retry_after` 开启时，上游 `Retry-After`（秒数或 HTTP 日期）优先于计算退避。
- **失败不缓存**：任何失败都不进入决策缓存，下次检查重新请求；单飞只共享同一在飞结果，不缓存错误。
- 策略经 `AuthorizationHttpConfig::with_retry_policy(Option<RetryPolicy>)` 注入；`None` 保持单次尝试。

## 3. 测试覆盖（离线 fake，不依赖外网）

- 资源服务器：多路由组策略、scope all-of 部分匹配拒绝、audience any-of（字符串 / 数组）、
  401/403 挑战头、未声明路径行为不变、Distributed 缺受众失败 / 已配置通过。
- JWKS：旧 kid→新 kid 轮换、未知 kid 冷却拒绝、16 并发未知 kid 合并为一次刷新、指标快照。
- 撤销：监听者注册 / 分发 / 无监听者行为不变 / 失败隔离。
- PDP：16 并发同 check → 1 次调用；不同 check 不合并；失败后下次重新请求；熔断开启快速
  503 且不二次请求；stale 边界与 Deny 不可 stale；Deny 不缓存；多租户隔离与配额淘汰；
  密钥来源解析与 Debug 脱敏；profile 映射与形状错误 fail-closed；ttl 钳制；指标计数 / 状态。
- PDP 重试：连接瞬态恢复、可重试 503 / 429（含 `Retry-After`）恢复；尝试上限耗尽 fail-closed；
  0% 预算不重试；403 不重试；密钥解析失败不触网。

## 4. 边界与未决

- 与 W-12 的受众强制接线已在 §1.2 完成，见 `HostBuilder::config_violations`。
- 缓存的 Allow 在 TTL 内不再询问 PDP，是 TTL 缓存的固有语义；需要立即生效时调用
  `invalidate()` 或关闭缓存。
- 框架只提供端口与 HTTP 适配器，不定义角色 / 权限模型；决策逻辑属于 PDP 侧。
