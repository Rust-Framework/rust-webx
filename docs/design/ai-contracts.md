# AI 域契约：错误信封、用量计量与计费口径

> 状态：契约层（M1 / 2.16.0）已落地于 `crates/ai/core`。本文是 AI 域错误信封、
> `UsageEvent` 计量字段与计费舍入口径的权威说明；类型与签名以 `rust-webx-ai`
> 源码为准，本文记录契约取舍、wire 形状与兼容边界。
> 结论先行：三处契约均为**加法变更**——既有构造器、既有方法签名与默认输出不变；
> 唯一默认 wire 变化是错误信封的 `param` 为 `None` 时由序列化 `null` 改为省略。

---

## 0. 结论摘要

1. **错误信封**：`OpenAiError` / `OpenAiErrorBody` 保持 OpenAI 兼容形状
   `{"error":{"message","type","param","code"}}`；`kind`/`code` 放宽为
   `Cow<'static, str>`，新增业务自定义构造 `OpenAiError::custom` 与错误映射钩子
   `IOpenAiErrorMapper`；写出器支持多个路径前缀与可注入 mapper。
2. **用量计量**：`UsageEvent` 加法补 `capability` / `reservation_id` / `charge_id`
   / `meters` 四个字段；token 计量仍以 `Usage` 四个桶为唯一真相，`meters` 只承载
   非 token 计量（图片张数、音频秒、字符数、请求数、字节）。
3. **计费口径**：保留历史逐桶 ceil（legacy）作为默认；新增聚合舍入
   `cost_micros_with` 与表级 `with_rounding`，支持 `Ceil` / `HalfUp` / `Floor`
   三种策略；未显式启用聚合舍入时，默认路径与历史结果字节级一致。
4. **兼容**：新增字段全部 `#[serde(default, skip_serializing_if)]`，旧事件 JSON
   可反序列化；`#[non_exhaustive]` 覆盖能力与计量单位枚举，后续扩展不破坏下游匹配。

---

## 1. 错误信封（AI-01）

### 1.1 信封形状

```rust
#[derive(Debug, Clone, Serialize)]
pub struct OpenAiError {
    pub error: OpenAiErrorBody,
}

#[derive(Debug, Clone, Serialize)]
pub struct OpenAiErrorBody {
    pub message: String,
    #[serde(rename = "type")]
    pub kind: Cow<'static, str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub param: Option<String>,
    pub code: Cow<'static, str>,
}
```

- `kind` / `code` 为 `Cow<'static, str>`：内置分类走 `Borrowed` 静态字面量，
  业务自定义可传入自有字符串，避免为每条业务错误分配 `'static` 静态项。
- `param` 为 `None` 时**省略该字段**（不再序列化为 `null`）；OpenAI 官方 SDK 均按
  可选字段解析，省略是合法 wire 形状。

### 1.2 构造入口

| 入口 | 语义 |
|---|---|
| `OpenAiError::from_status(status, message)` | 按状态码内置分类；签名与默认输出不变。 |
| `OpenAiError::from_error(status, error)` | 5xx 隐藏内部 detail；其余保留公共 detail；签名不变。 |
| `OpenAiError::quota(message)` | `insufficient_quota` 信封；签名不变。 |
| `OpenAiError::custom(kind, code, message, param)` | 业务自定义信封；`kind`/`code` 可静态或自有字符串，`param` 为 `None` 时省略。 |

### 1.3 错误映射钩子与优先级

```rust
pub trait IOpenAiErrorMapper:
    Send + Sync + std::panic::UnwindSafe + std::panic::RefUnwindSafe
{
    fn map_error(&self, status: u16, error: &Error) -> Option<OpenAiError>;
}
```

- `UnwindSafe` / `RefUnwindSafe` 是 supertrait 约束（2.16.0 起）：mapper 以
  `Arc<dyn IOpenAiErrorMapper>` 被 `OpenAiErrorWriter` 持有，加上这两个 auto trait
  约束使写出器保持 `UnwindSafe` / `RefUnwindSafe`（v2.15.0 起即有的隐式能力），
  避免下游 `catch_unwind` / `UnwindSafe` 边界回归。无状态的 mapper 类型自动满足。

- `OpenAiErrorWriter::with_mapper(Arc<dyn IOpenAiErrorMapper>)` 注入业务映射策略。
- **优先级**：mapper 返回 `Some` 即用业务信封；返回 `None` 回落内置
  `OpenAiError::from_error`。写出顺序在 `write()` 内固定，不存在第二套路由。
- 写出器前缀由私有字段 `path_prefixes: Vec<String>` 持有：
  - `with_path_prefix(prefix)`：替换为单前缀（保持既有语义）；
  - `with_path_prefixes(iter)`：替换为多前缀；
  - `matches` / `matches_path` 对任一前缀命中即归属本写出器。
- `new()` / `matches()` / `write()` 签名不变；默认仍只覆盖 `/v1/`。

### 1.4 不变量

- 5xx 消息永不回显上游/内部细节；mapper 若映射 5xx，须自行遵守同一约束。
- mapper 只做分类与信封塑形，不产生副作用；真正的错误记录仍由宿主链路负责。
- 无法确定的 `param` 留 `None` 并省略，不从 `raw`/文本中反推编造。

---

## 2. 用量计量（AI-03）

### 2.1 事件新字段

```rust
pub struct UsageEvent {
    // …既有字段（request_id / tenant_id / key_id / model / provider /
    // usage / cost_micros / latency_ms / ttft_ms / status /
    // created_at_unix_secs）不变…

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<AiCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reservation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub meters: BTreeMap<String, MeterQuantity>,
}
```

| 字段 | 语义 |
|---|---|
| `capability` | 本次请求服务的 AI 能力；模型别名能力含混时由调用方显式标注。 |
| `reservation_id` | 本次结算对应的配额预留 id；未持有预留时留 `None`。 |
| `charge_id` | 归因到的账单账本 charge id；账本尚未产生时留 `None`。 |
| `meters` | 非 token 计量读数；空 map 省略序列化。 |

### 2.2 能力与计量单位

```rust
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum AiCapability { Chat, Embedding, Fim, Image, Audio, Transcription,
    Video, VideoStatus, Balance, Other }

#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum MeterUnit { Tokens, Characters, Seconds, Images, Requests, Bytes }

pub struct MeterQuantity { pub unit: MeterUnit, pub quantity: u64 }
```

- 两个枚举均 `#[non_exhaustive]` + `snake_case`：后续新增能力/单位不破坏下游
  `match`，wire 名称稳定为 snake_case。
- 未列出的能力先填 `Other`，并在后续版本扩充枚举；不得把业务编码塞进 `Other`。

### 2.3 Meter key 约定

- `meters` 的键为 **snake_case**，例如 `images`、`audio_seconds`、`characters`、
  `requests`、`bytes`。
- 同一键后写覆盖先写；一个 `MeterQuantity` 是一个单位 + 非负数量。
- **token 计量真相仍在 `Usage`**（`prompt_tokens` / `completion_tokens` /
  `cached_tokens` / `reasoning_tokens`）；`meters` 不重复记录 token，
  `MeterUnit::Tokens` 仅为兼容性保留，新代码优先使用 `Usage` 桶。

### 2.4 Builder

```rust
event
    .with_capability(AiCapability::Image)
    .with_reservation("res-1")
    .with_charge("charge-1")
    .with_meter("images", MeterUnit::Images, 3)
    .with_meter("audio_seconds", MeterUnit::Seconds, 15);
```

- `UsageEvent::new(...)` 签名与既有 builder（`with_cost` / `with_latency` /
  `with_ttft` / `with_timestamp`）不变；新字段由新 builder 挂载。
- 旧事件 JSON（不含新字段）反序列化时新字段取 `None` / 空 map。

---

## 3. 计费口径（AI-04）

### 3.1 价格模型

`ModelPrice` 四字段不变（`*_micros_per_million`，微美元 / 百万 token）。
新增按每千 token 定价的构造，内部饱和 `×1000` 规范化为每百万：

```rust
pub const fn from_per_thousand(
    prompt: u64, completion: u64, cached: u64, reasoning: u64,
) -> Self;
```

### 3.2 两种舍入路径

**Legacy 逐桶 ceil（默认，保持不变）**：`ModelPrice::cost_micros` 对每个桶
`tokens × 单价` 各自 `div_ceil(1_000_000)` 后再求和。历史结果锁定，2.x 不改变。

**聚合舍入（opt-in）**：`ModelPrice::cost_micros_with` 先把四个桶的乘积求和为
一个分子，再只除一次，按策略舍入：

```rust
pub fn cost_micros_with(&self, usage: &Usage, rounding: Rounding) -> u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rounding {
    #[default] Ceil,
    HalfUp,
    Floor,
}
```

| 策略 | 整数实现（`den = 1_000_000`） | 语义 |
|---|---|---|
| `Ceil` | `numerator.div_ceil(den)` | 向上取整（最保守，默认）。 |
| `HalfUp` | `(numerator.saturating_add(den/2)) / den` | 四舍五入，0.5 向上；分子已饱和到 `u128::MAX` 时不再溢出。 |
| `Floor` | `numerator / den` | 向下取整。 |

- 中间算术使用 `u128` 防溢出；最终结果饱和到 `u64::MAX`，不回绕。
- 表级开关：`StaticCostTable::with_rounding(Rounding)`；**未设置时**走 legacy
  逐桶 ceil，与历史 `cost_micros` 字节级一致（兼容测试锁定）。

### 3.3 选型建议

- **既有部署/迁移**：不调用 `with_rounding`，维持逐桶 ceil，行为零变化。
- **新代码**：默认选 `Rounding::HalfUp`——聚合后只除一次，避免逐桶 ceil 把四个
  小数误差逐项抬高；四舍五入对账单双方都最易解释。
- **成本保守/预付场景**：选 `Rounding::Ceil`；聚合 Ceil 与 legacy 逐桶 ceil 仍可能
  差 1 微单位（聚合只抬一次），差异属于启用 `with_rounding` 的既定取舍。
- **对账/按量下限场景**：`Floor` 仅在明确要求不向上凑整时使用。
- 聚合舍入与逐桶 ceil 的差额在每请求 0–数个微美元量级；批量对账以聚合口径为准。

### 3.4 计费不变量

- 缓存 token 按 `cached` 单价、推理 token 按 `reasoning` 单价，其余桶按基础单价；
  缓存/推理子集不重复计入基础桶（与 `Usage::total_tokens` 口径一致）。
- 零用量恒为 0；单价/用量溢出时结果饱和到 `u64::MAX`，不回绕、不产生负费用。

---

## 4. 兼容性说明

### 4.1 加法兼容

- 既有方法签名：`OpenAiError::from_status` / `from_error` / `quota`、
  `OpenAiErrorWriter::new` / `with_path_prefix` / `matches` / `write`、
  `UsageEvent::new` 及既有 builder、`ModelPrice::new` / `cost_micros`、
  `StaticCostTable::new` / `with_price` / `with_default_price` 全部保持不变。
- `UsageEvent` 新增字段带 `#[serde(default)]`；旧 JSON 反序列化兼容，`None`/空 map
  序列化省略。
- `AiCapability` / `MeterUnit` 为 `#[non_exhaustive]`，下游 `match` 须保留 `_` 分支；
  `Rounding` 是三态普通枚举（新增变体会是破坏性变更）。

### 4.2 唯一默认 wire 变化

- `OpenAiErrorBody.param` 为 `None` 时：由 `"param": null` 改为省略 `param` 键。
  上游 SDK 均按可选字段解析；依赖 `null` 字面量的下游断言需同步改为"字段不存在"。

### 4.3 semver 实测（无例外登记）

- 2.16.0 收口阶段以 `cargo-semver-checks --baseline-rev v2.15.0` 对 `rust-webx-ai` 与
  `rust-webx-ai-gateway` 全量实测：199 项检查全部通过（61 项跳过），`no semver update
  required`，**0 failure、无例外登记**；`compatibility.md` §3 不记录本域例外。
- 对 `UsageEvent` 的公共字段加法、`IQuotaStore::reserve_idempotent` 的默认实现方法
  均为加法变更，`ReserveRequest` 保持 2.15 形态（无私有字段变化），
  `GatewayError::Forbidden` 变体已删除（不在公共 API 中新增变体）。

### 4.4 不在本切片范围

- 配额持久化租约（AI-02）、非 chat 能力端口（AI-05）留待 M3 / M4；网关 claims 策略与 wire
  options（AI-06）已在 2.17 由 §5 落地；本切片本身不改动 `IQuotaPolicy` / 预留/结算链路。

---

## 5. 网关组合点（AI-06 · 2.17）

> 状态：组合点层（M2 / 2.16.0）落地于 `crates/ai/core`（principal 投影）与
> `crates/ai/gateway`（claims 策略、wire 选项、组合 helper）。本节只描述 2.17 新增的
> 可注入插槽与默认等价性；类型与签名以源码为准。

### 5.1 边界取舍（先于组合点）

- **路由权威不变**：路由仍是编译期 `inventory` 的唯一权威
  （`/v1/chat/completions`、`/v1/models`）。组合点不建第二路由器、不加新路由、
  不改路由表；`add_ai_gateway*` 只写框架既有组合槽位（DI 实例、错误写出器）。
- **身份边界不绕过**：框架 `#[fromclaim]` 只接受 `IdentityUser`，这是 fail-closed
  身份边界。通用 claims 绑定不另开字段类型，而是先由认证链路填好 `IdentityUser`，
  再经 principal 投影产出 `GatewayPrincipal`。请求结构体字段类型保持 `IdentityUser`。
- **凭据不进数据面**：`GatewayPrincipal` 只携带计费/授权字段（`key_id` / `tenant_id`
  / `roles` / `permissions`），不携带原始 API key 秘密或 JWT。

### 5.2 Claims 策略（`ApiKeyRecord` → claims）

```rust
pub trait IApiKeyClaimsPolicy: Send + Sync {
    fn claims_for(&self, record: &ApiKeyRecord) -> ApiKeyClaims;
}
pub struct DefaultApiKeyClaimsPolicy; // 现行 2.16 逐字段行为
impl StoreApiKeyValidator {
    pub fn with_claims_policy(self, policy: Arc<dyn IApiKeyClaimsPolicy>) -> Self;
}
```

- `validate()` 统一走 `self.claims_policy.claims_for(&record)`；原内联构造逻辑收敛为
  `DefaultApiKeyClaimsPolicy` 的实现，仓库内不保留两份等价投影。
- 默认策略：`subject = key_id`，附带 `tenant_id`、`roles`、`permissions` 与
  `pepper_id` 额外 claim，与 2.16 字节级一致；自定义策略可改写主体、租户、角色/权限
  或附加 claim，查找、HMAC 校验、吊销/过期判断流程不变。

### 5.3 Principal 投影（`IdentityUser` → 网关主体）

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayPrincipal {
    pub key_id: String,
    pub tenant_id: String,
    pub roles: Vec<String>,
    pub permissions: Vec<String>,
}

pub trait IGatewayPrincipalResolver: Send + Sync {
    fn resolve(&self, identity: &IdentityUser) -> Result<GatewayPrincipal, Error>;
}
pub struct IdentityPrincipalResolver; // 默认：逐字段拷贝，不联网、不查存储
```

- `IdentityPrincipalResolver`：`key_id = identity.id`，`tenant_id = identity.tenant_id`
  （**可为空**，是否强制由调用方决定），`roles` / `permissions` 原样拷贝。
- `resolve` 使用框架错误模型 `webx_core::error::{Error, Result}`（不再使用
  `GatewayError`）：自定义 resolver 可在缺失声明时返回 `Error::forbidden` 等框架错误，
  HTTP 层保持框架的 401/403 语义（`framework_error_response` 写出，`OpenAiErrorResult::from_error`
  隐藏 5xx 内部 detail）。
- `GatewayPrincipal::require_tenant()`：空租户返回 `Error::forbidden(...)`，HTTP 状态
  **403**、`code() == "forbidden"`、不可重试，与框架 `IdentityUser::require_tenant()` 同一
  失败语义——已认证主体缺少租户是作用域问题（403），不是认证失败（401），避免客户端
  用同一有效凭据重试。该状态码由单元测试锁定。
- `GatewayError` 不提供 `Forbidden` 变体；403 统一由框架错误模型承载。
- `GatewayPrincipal::has_permission(&self, &str)`：布尔判定，不产生 401/403 决策。
- **处理器分工**：
  - `/v1/chat/completions`：`resolve(...)?` 后 `require_tenant()?`，用投影得到的
    `key_id` 组 `GatewayContext`；缺租户按 403 返回。
  - `/v1/models`：只做 `resolve(...)?` 主体投影，**不**调用 `require_tenant()`；无租户
    令牌仍可列出公开模型，保持 2.16 语义。

### 5.4 Wire 帧选项（SSE 边界帧）

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiWireOptions {
    pub include_usage_frame: bool, // 默认 true：Usage 事件编码为 usage chunk
    pub done_sentinel: bool,      // 默认 true：流/错误帧后发送 `data: [DONE]`
}
impl OpenAiWireOptions {
    pub fn new() -> Self;
    pub fn with_usage_frame(self, enabled: bool) -> Self;
    pub fn with_done_sentinel(self, enabled: bool) -> Self;
}
```

- 只影响 SSE 边界帧（usage chunk、`[DONE]` 哨兵），不改动 chunk 内容。
- `include_usage_frame == false`：不发 usage 帧；`done_sentinel == false`：不发
  `[DONE]`，**错误帧终止路径同样不再追加哨兵**。
- 编码器入口：`OpenAiSseEncoder::with_options(self, OpenAiWireOptions)`；`new()` 保持
  全默认。处理器流式分支传入 `options.wire().clone()`。
- 默认逐帧等于 2.16：既有 SSE 编码器回归用例不改而全绿。

### 5.5 `AiGatewayOptions` 与组合 helper

```rust
pub struct AiGatewayOptions { /* 私有字段 */ }
impl AiGatewayOptions {
    pub fn new() -> Self;
    pub fn with_wire_options(self, wire: OpenAiWireOptions) -> Self;
    pub fn with_principal_resolver(self, resolver: Arc<dyn IGatewayPrincipalResolver>) -> Self;
    pub fn with_error_mapper(self, mapper: Arc<dyn IOpenAiErrorMapper>) -> Self;
    pub fn with_error_path_prefixes(self, prefixes: impl IntoIterator<Item = impl Into<String>>) -> Self;
    pub fn wire(&self) -> &OpenAiWireOptions;
    pub fn principal_resolver(&self) -> &Arc<dyn IGatewayPrincipalResolver>;
    pub fn error_writer(&self) -> OpenAiErrorWriter;
}
```

- 字段私有，只读访问器 + `with_*` builder；`Debug` 只报告 resolver/mapper 的存在性，
  不打印内部依赖细节。
- `Default` = `IdentityPrincipalResolver` + 默认 wire 帧 + 裸 `OpenAiErrorWriter`（无
  mapper、默认 `/v1/` 前缀），即 2.16 行为。
- 写出器按选项构造：mapper 存在时挂到写出器（优先级高于内置分类），前缀列表非空时
  替换默认前缀。
- 组合入口（`HostBuilder` 扩展，拆成两个 trait 保持 2.15 表面不变）：
  - `AiGatewayHostBuilderExt::add_ai_gateway(executor)`（2.15 既有 trait，表面不变）：
    委托 `add_ai_gateway_with(executor, AiGatewayOptions::default())`；
  - `AiGatewayOptionsHostBuilderExt::add_ai_gateway_with(executor, options)`（2.16 新增
    的独立扩展 trait，需同时 `use` 该 trait）：同一次注册链里写入
    `Arc<AiGatewayOptions>`、executor 与 `options.error_writer()`；不引入第三套 builder
    状态。
  - 之所以拆出独立 trait：向既有非 sealed 扩展 trait 追加必需方法会破坏下游实现者
    （semver `trait_method_added`），拆分是纯加性变更。

### 5.6 组合点验收映射

| 组合点 | 消费者测试 |
|---|---|
| 自定义 claims 策略 | `custom_claims_policy_overrides_subject_tenant_and_permissions` |
| 自定义 resolver 重映射计费键 | `remapping_resolver_records_billing_key_in_usage_event` |
| 默认 resolver：chat 缺租户 403 / models 仍 200 | `default_resolver_rejects_tenantless_chat_but_lists_models` |
| wire 关 usage 帧 / 关哨兵（成功 + 错误路径） | `wire_options_disable_usage_frame_and_done_sentinel`；编码器级 `usage_frame_disabled_omits_the_usage_chunk`、`done_sentinel_disabled_omits_the_sentinel_on_success`、`done_sentinel_disabled_omits_the_sentinel_on_error` |
| 自定义错误 mapper | `custom_error_mapper_overrides_the_written_envelope` |
| 主投影 403 语义锁定 | core 单测 `require_tenant_rejects_empty_tenant_with_forbidden_status` |

---

## 6. 持久化配额租约（UP-AI-02 / S9）

### 6.1 范围与定位

- 本切片只落地**租约 + 固定窗口计数器**：`MemoryQuotaStore` 只看得到本进程的计数，
  多实例部署下重试落到另一实例会重复扣预估、耗尽并发槽；`EfQuotaStore` 把固定窗口
  计数与租约落在同一数据库，所有实例对同一状态达成一致。
- **不做**：账本/对账、多租户账单查询、`IQuotaPolicy` 同步签名变更、新 HTTP 路由。
- 对 core 是**加法变更**：既有 `IQuotaPolicy` / `IQuotaStore` 签名与默认行为不变；
  新增异步策略端口、缓存策略，以及操作边界幂等入口 `IQuotaStore::reserve_idempotent`
  （带默认 fail-closed 实现）；`ReserveRequest` 保持 2.15 形态。

### 6.2 公共 API

```rust
// core 端口（`rust-webx-ai`）
#[async_trait]
pub trait IAsyncQuotaPolicy: Send + Sync {
    async fn limits_for(&self, key: &QuotaKey) -> Result<QuotaLimits, QuotaError>;
}

pub struct CachedQuotaPolicy<P: IAsyncQuotaPolicy> { /* 私有 */ }
impl<P: IAsyncQuotaPolicy> CachedQuotaPolicy<P> {
    pub fn new(inner: P, ttl: Duration) -> Self;
    pub async fn refresh(&self, key: &QuotaKey) -> Result<QuotaLimits, QuotaError>;
    pub fn cached(&self, key: &QuotaKey) -> Option<QuotaLimits>;
    pub fn invalidate(&self, key: &QuotaKey);
    pub fn invalidate_all(&self);
}

pub trait IQuotaStore: Send + Sync {
    async fn reserve(&self, request: ReserveRequest) -> Result<Reservation, QuotaError>;

    /// 操作边界幂等入口；默认实现 fail-closed 返回 503 `QuotaError::Unavailable`。
    async fn reserve_idempotent(
        &self,
        request: ReserveRequest,
        idempotency_key: &str,
    ) -> Result<Reservation, QuotaError> {
        Err(QuotaError::Unavailable(
            "this quota store does not support idempotent reservations".into(),
        ))
    }

    async fn settle(&self, reservation: Reservation, usage: Usage, cost_micros: u64)
        -> Result<(), QuotaError>;
    async fn release(&self, reservation: Reservation) -> Result<(), QuotaError>;
}

// `ReserveRequest` 保持 2.15 形态（无幂等键字段：`ReserveRequest::new` 等既有构造不变）。

// EF 适配（`rust-webx-ai-quota-ef`）
pub struct EfQuotaOptions {
    pub settled_topic: Option<String>,      // 默认 Some("ai.quota.settled")；None 关闭 outbox 写入
    pub default_lease_ttl: Option<Duration>, // None 用框架默认 DEFAULT_LEASE_TTL
}
impl EfQuotaOptions {
    pub fn new() -> Self;
    pub fn with_settled_topic(self, topic: Option<String>) -> Self;
    pub fn with_default_lease_ttl(self, ttl: Duration) -> Self;
}

pub struct EfQuotaStore { /* 私有 */ }
impl EfQuotaStore {
    pub fn new(
        services: Arc<dyn ScopeFactory>,
        policy: Arc<dyn IQuotaPolicy>,
        options: EfQuotaOptions,
    ) -> Self;
    pub fn with_cached_policy<P: IAsyncQuotaPolicy + 'static>(
        services: Arc<dyn ScopeFactory>,
        policy: CachedQuotaPolicy<P>,
        options: EfQuotaOptions,
    ) -> Self;
    pub async fn expire_stale(&self, now: SystemTime) -> Result<usize, QuotaError>;
    pub async fn replay(&self, key: &QuotaKey, idempotency_key: &str)
        -> Result<Option<Reservation>, QuotaError>;
}
#[async_trait]
impl IQuotaStore for EfQuotaStore { reserve / reserve_idempotent / settle / release }
```

- `IAsyncQuotaPolicy::limits_for` 返回 `Result`：策略查询失败按 fail-closed 处理，
  与既有 `redis` 策略实现对齐；`CachedQuotaPolicy::refresh` 在 TTL 内命中缓存直接
  返回，过期才回源；回源失败**不回退过期缓存**放行。
- 幂等在**操作边界**表达：`reserve_idempotent(request, idempotency_key)` 是重放保护
  的唯一入口；`reserve` 保持原签名且永不重放。默认实现 fail-closed（503
  `Unavailable`），未覆写该方法的 store 绝不会静默重复扣费。`MemoryQuotaStore` 与
  `EfQuotaStore` 均覆写：空/纯空白 key 与超长 key（>256 字符）在入口返回
  `QuotaError::Invalid`（400）。

### 6.3 表结构

迁移 id `0040_ai_quota_init`（`rust-webx-ef-migrations` 装配；`SqlScript::per_dialect`
三方言变体：MySQL 的 `key` 列加反引号、索引不带 `IF NOT EXISTS`；PG/SQLite 一致）。

**`ai_quota_counters`** — 固定窗口计数，复合主键 `(key, window_kind, window_start)`：

| 列 | 类型 | 说明 |
|---|---|---|
| `key` | VARCHAR(256) | 编码后的 `QuotaKey`：`tenant:key:model` |
| `window_kind` | VARCHAR(16) | `minute` / `day` / `concurrency` / `budget` |
| `window_start` | BIGINT | 窗口边界（Unix 秒）；并发/预算行恒为 `0` |
| `requests` | BIGINT | minute 窗口内已保留请求数 |
| `tokens` | BIGINT | minute/day 窗口内已保留 token |
| `cost_micros` | BIGINT | budget 行上已保留花费（micro-USD） |
| `concurrent` | BIGINT | concurrency 行上在持并发槽 |

窗口分工：`minute` 行记 requests + tokens，`day` 行记 tokens，`concurrency` 行记
并发槽，`budget` 行记花费；并发与预算独立成行，每个维度一次条件计数更新。

**`ai_quota_leases`** — 一条预留租约，主键 `lease_id`：

| 列 | 类型 | 说明 |
|---|---|---|
| `lease_id` | VARCHAR(36) | UUID v4，也是 settle/release 幂等句柄 |
| `key` | VARCHAR(256) | 编码后的配额身份（索引） |
| `idempotency_key` | VARCHAR(256) NULL | 请求幂等键；`NULL` 不参与重放 |
| `reserved_tokens` | BIGINT | 预留时占用的预估 token |
| `reserved_cost_micros` | BIGINT | 预留时占用的预估花费（micro-USD） |
| `concurrency_streams` | INTEGER | 该租约持有的并发槽 |
| `status` | VARCHAR(16) | `active` / `settled` / `released` / `expired` |
| `expires_at` | BIGINT | 租约截止（Unix 秒） |
| `created_at` | BIGINT | 行创建时间（Unix 秒） |

终态（settled/released/expired）行保留可读，供重放与审计；本切片不做账本归集。

### 6.4 事务与并发模型

**`reserve`**（单事务内顺序执行）：

1. 回收该 key 已过期的 active 租约（槽位减回、状态置 `expired`）；
2. 经 `reserve_idempotent` 传入幂等键且存在同 `(key, idempotency_key)` 的 active 重放
   租约时，直接返回原 `Reservation`，不重复计数（`reserve` 无幂等键，跳过此步）；
3. 读取/插入四个窗口计数行；
4. 逐维校验：分钟请求、分钟 token、日 token、并发槽、预算花费；超限返回
   `QuotaError::Exceeded { dimension, limit, retry_after }`；
5. 条件更新计数（预估 token/花费/槽/请求数），插入租约行。

- 内部单一入口私有 `reserve_once(request, Option<&str>)`；`reserve` 传 `None`（非幂等、
  不重放），`reserve_idempotent` 传 `Some(key)`。列宽保持 `VARCHAR(256)` 对齐实体
  `#[max_length]`，不在 DB 侧截断：编码后 `tenant:key:model` >256 字符或幂等 key
  >256 字符（及空/纯空白 key）在入口确定性返回 `QuotaError::Invalid`（400）。
- 跨进程并发靠**条件更新 + 唯一约束**解决，连接上不持有进程内锁；计数行首行插入
  冲突（并发首插）整事务最多重试 3 次。
- 错误分类：参数非法 → `Invalid`；维度超限 → `Exceeded`；存储/策略故障 →
  `Unavailable`。
- **`settle`**（单事务）：校验 active → 置 `settled` → 释放并发槽 → 按实际
  usage/cost 对 token/预算计数**少退多补** → 同事务写 outbox 事件；outbox 写入
  失败（含序列化/校验失败）整事务回滚，租约仍为 active。
- **`release`**（单事务）：释放预估 token/花费、并发槽，置 `released`；已在终态
  的租约再次调用为 no-op 成功。
- **`expire_stale(now)`**：扫描 `active` 且 `expires_at <= now` 的租约，回收其并发
  槽，预估**不退**（保守，绝不少计），状态置 `expired`；重复调用幂等，返回本次回收
  条数。运维契约：由后台调度周期调用；只回收已过期租约，不主动结束在期租约。
- **`replay(key, idempotency_key)`**：按 `(key, idempotency_key)` 查 active 租约，
  命中返回对应 `Reservation`，无命中返回 `None`（调用方再走 reserve）。

### 6.5 幂等语义

- 幂等仅在操作边界 `reserve_idempotent(request, idempotency_key)` 生效（`reserve` 不重放）：
  同一 `(key, idempotency_key)` 在租约有效期内重复调用复用原租约，不重复计数；
  `idempotency_key` 为 `NULL` 的租约（来自 `reserve`）不参与重放。
- 空/纯空白幂等键与超过 256 字符的幂等键返回 `QuotaError::Invalid`（400）；
  未覆写 `reserve_idempotent` 的 store 默认返回 `QuotaError::Unavailable`（503，fail-closed）。
- `settle` / `release` 以 `lease_id` 为幂等句柄；租约进入终态后再次调用均为
  成功 no-op，不重复退补计数。

### 6.6 Outbox 事件格式

`settled_topic` 默认为 `ai.quota.settled`，置 `None` 关闭 outbox 写入（结算仍提交）。
Outbox 行 id = `lease_id`；事件与租约结算同事务，**发布当且仅当结算提交**。

```json
{
  "lease_id": "<uuid>",
  "key": "tenant:key:model",
  "reservation_id": "<uuid>",
  "charge_id": null,
  "usage": {
    "prompt_tokens": 0,
    "completion_tokens": 0,
    "cached_tokens": 0,
    "reasoning_tokens": 0
  },
  "cost_micros": 0
}
```

- `reservation_id` 镜像 `lease_id`；`charge_id` 恒为 `null`（本切片无账本，账本落地后
  由结算链路回填）。
- `usage` 为 `Usage` 四桶（`prompt_tokens` / `completion_tokens` / `cached_tokens` /
  `reasoning_tokens`）；`cost_micros` 为实际花费（micro-USD）。

### 6.7 方言支持矩阵（实测）

真实库用例由环境变量 `POSTGRESQL_CONN` / `MYSQL_CONN`（回退 `RUST_EF_PG_URL` /
`RUST_EF_MYSQL_URL`）提供连接串，连接串与证书只从环境变量读取，不打印、不落盘、不写入
断言消息；TLS 由驱动侧参数注入（PG `sslmode`/`rootcert`，默认 `verify-full`；MySQL
`ssl-mode`/`ssl-ca`，默认 `verify_ca`）。用例使用独立 tenant 前缀（`realdb-pg` /
`realdb-mysql`），先 `ctx.migrate` 落盘迁移（首次 `applied == len`、再次 `0`），在迁移
产出的 schema 上跑预留/幂等重放/结算/释放/outbox 事件断言，最后只清理本测试写入的
租约、计数、outbox 行与本 crate 的迁移历史行；共享 outbox 表由 outbox 实体模型单独
bootstrap（混合模型排序 bug 规避），不删其它适配器表结构。

| 方言 | 迁移（`ctx.migrate`） | reserve / reserve_idempotent / settle / release / outbox | 测试覆盖 | 实测结论 |
|---|---|---|---|---|
| SQLite | 迁移落盘 + migrate + 二次 migrate 幂等 | 契约全绿 | 10 个 `quota_store` 契约/边界用例 + 1 个迁移守卫（内存库） | 通过 |
| PostgreSQL | 实测通过（applied 1、再次 0） | 实测通过（含幂等重放、outbox 事件） | `postgres_quota_lifecycle`（`--ignored`） | 通过 |
| MySQL | 实测通过（applied 1、再次 0） | 实测通过（含幂等重放、outbox 事件） | `mysql_quota_lifecycle`（`--ignored`）；索引键字节实测见 `ef-adapters.md` §4.1 | 通过 |

MySQL 索引实测（utf8mb4，无前缀截断）：`ai_quota_counters` 复合 PK ≈1,096 B、
`ai_quota_leases (key, idempotency_key)` ≈2,048 B、`(key, status)` ≈1,088 B，均低于
InnoDB 3,072 B 上限。共享 Supabase/MySQL 测试库被并行套件并发清理会引入噪声，真实库
用例应串行运行（`--test-threads=1`）。

### 6.8 验收测试映射

| 契约点 | 测试 |
|---|---|
| 并发不超限 | `concurrent_reserve_within_limit_do_not_exceed` |
| settle/release 幂等 | `settle_and_release_are_idempotent` |
| 过期回收后额度恢复 | `expire_stale_reclaims_slots_and_recovers_quota` |
| 幂等键重放复用原租约 | `idempotent_replay_reuses_the_same_active_lease` |
| 幂等入口空/空白 key 400 | `idempotent_rejects_empty_and_whitespace_key` |
| 超长配额 key / 幂等 key 400 | `over_length_quota_key_and_idempotency_key_are_rejected` |
| 未覆写幂等入口的 store 503 fail-closed | `store_without_idempotent_support_fails_closed_503` |
| settle 与 outbox 同事务 | `settle_writes_the_outbox_event_in_the_same_transaction` |
| outbox 失败整事务回滚 | `settlement_rolls_back_when_the_outbox_write_fails` |
| 异步缓存策略成功 / 刷新失败 fail-closed | `cached_async_policy_reserves_and_a_refresh_failure_fails_closed` |
| 迁移装配与 sqlite 落库 | `migration_set_assembles_writes_and_applies_to_sqlite` |
| 真实库生命周期 | `postgres_quota_lifecycle`、`mysql_quota_lifecycle`（均通过，见 6.7） |

---

## 7. 非 chat 能力端口与能力位↔端口对照（UP-AI-05 / S12）

> 状态：M4 契约层落地于 `crates/ai/core/src/ports.rs`。本节只定义端口、canonical
> 请求/响应、能力档案与组合根注册表；**渠道/协议适配器留待后续里程碑**（"先 port 后
> 适配器"）。对 core 是加法变更：既有 chat 端口、IR 默认语义、`UsageEvent` /
> `AiCapability` 取值不变；`GatewayError` 不新增变体。

### 7.1 能力位 ↔ 端口对照

| 能力位 | 端口 | 说明 |
|---|---|---|
| `Chat` | `GatewayExecutor`（既有具体类型，非 `Arc<dyn>`） | 唯一已有完整实现的能力；2.x 仅允许加法，提升为 trait 端口是 3.x 变更 |
| `Embedding` | `IEmbeddingService` | 向量生成 |
| `Fim` | `IFimService` | fill-in-the-middle 补全 |
| `Image` / `Audio` / `Transcription` | `IMediaService` | 媒体生成/转写，按 `MediaRequest::capability` 分派 |
| `Balance` | `IBalanceProbe` | 渠道余额/配额探测；**运维能力，非生成能力位**，不进入生成能力集 |

- 对照表常量：`ports::CAPABILITY_PORTS: &[(AiCapability, &str)]`；
  `AiCapability::ALL` 列出本里程碑有端口归属的能力位（`Other` 为非穷尽哨兵，不在其中）。
- 契约测试守卫：`ALL` 每个成员在对照表中恰好归属一个端口；表内条目均在 `ALL` 内，
  无悬空端口名。`Video` / `VideoStatus` 等既有变体本里程碑无端口，调用方按不支持
  处理，不得静默落到其他端口。

### 7.2 端口类型表

#### Embedding

```rust
pub struct EmbeddingRequest { /* 私有字段 */ }
impl EmbeddingRequest {
    pub fn new(model: impl Into<String>, inputs: Vec<String>) -> Result<Self, GatewayError>;
    pub fn with_dimensions(self, dimensions: usize) -> Self;
    pub fn with_user(self, user: impl Into<String>) -> Self;
    pub fn model(&self) -> &str;
    pub fn inputs(&self) -> &[String];
    pub fn dimensions(&self) -> Option<usize>;
    pub fn user(&self) -> Option<&str>;
}

pub struct EmbeddingResponse { /* 私有字段 */ }
impl EmbeddingResponse {
    pub fn new(model: impl Into<String>, vectors: Vec<Vec<f32>>, usage: UsageEvent) -> Self;
    pub fn model(&self) -> &str;
    pub fn vectors(&self) -> &[Vec<f32>];
    pub fn usage(&self) -> &UsageEvent;
}

#[async_trait]
pub trait IEmbeddingService: Send + Sync {
    async fn embed(&self, req: EmbeddingRequest) -> Result<EmbeddingResponse, GatewayError>;
}
```

| 字段 | 类型 | 单位/语义 |
|---|---|---|
| `model` | `String` | 公共模型/别名；非空 |
| `inputs` | `Vec<String>` | 待嵌入文本；非空，元素不得为空串 |
| `dimensions` | `Option<usize>` | 目标向量宽度；模型不支持时省略 |
| `user` | `Option<String>` | 终端用户标识，滥用监控/分组用 |
| `vectors` | `Vec<Vec<f32>>` | 与 `inputs` 同序；归一化口径由适配器/模型约定 |
| `usage` | `UsageEvent` | `capability = Embedding` |

#### FIM

```rust
pub struct FimRequest { /* 私有字段 */ }
impl FimRequest {
    pub fn new(model: impl Into<String>, prefix: impl Into<String>, suffix: impl Into<String>) -> Result<Self, GatewayError>;
    pub fn with_max_tokens(self, max_tokens: u32) -> Self;
    pub fn with_temperature(self, temperature: f32) -> Self;
    pub fn with_stop(self, stop: Vec<String>) -> Self;
    /* 访问器 model/prefix/suffix/max_tokens/temperature/stop */
}

pub struct FimResponse { /* 私有字段 */ }
impl FimResponse {
    pub fn new(model: impl Into<String>, text: String, finish_reason: FinishReason, usage: UsageEvent) -> Self;
    /* 访问器 model/text/finish_reason/usage */
}

#[async_trait]
pub trait IFimService: Send + Sync {
    async fn complete(&self, req: FimRequest) -> Result<FimResponse, GatewayError>;
}
```

| 字段 | 类型 | 单位/语义 |
|---|---|---|
| `model` | `String` | 公共模型/别名；非空 |
| `prefix` | `String` | 左上下文；非空 |
| `suffix` | `String` | 右上下文；可为空 |
| `max_tokens` | `Option<u32>` | 生成 token 上限 |
| `temperature` | `Option<f32>` | 采样温度 |
| `stop` | `Vec<String>` | 停止序列；默认空 |
| `text` | `String` | 生成的补全文本 |
| `finish_reason` | `FinishReason` | 复用既有 IR 终止原因 |
| `usage` | `UsageEvent` | `capability = Fim` |

#### Media

```rust
pub enum MediaInput { Url(String), Inline { content_type: String, bytes: Vec<u8> }, Text(String) }
pub enum MediaItem { Url(String), Inline { content_type: String, bytes: Vec<u8> }, Text(String) }
pub struct MediaOptions; // 最小占位；适配器专有旋钮走适配器配置
pub struct MediaRequest { /* 私有字段 */ }
impl MediaRequest {
    pub fn new(capability: AiCapability, model: impl Into<String>) -> Result<Self, GatewayError>;
    pub fn with_prompt(self, prompt: impl Into<String>) -> Self;
    pub fn with_input(self, input: MediaInput) -> Self;
    pub fn with_options(self, options: MediaOptions) -> Self;
    /* 访问器 capability/model/prompt/input/options */
}
pub struct MediaResponse { /* 私有字段 */ }
impl MediaResponse {
    pub fn new(capability: AiCapability, model: impl Into<String>, items: Vec<MediaItem>, usage: Option<UsageEvent>) -> Self;
    /* 访问器 capability/model/items/usage */
}

#[async_trait]
pub trait IMediaService: Send + Sync {
    async fn generate(&self, req: MediaRequest) -> Result<MediaResponse, GatewayError>;
}
```

| 字段 | 类型 | 单位/语义 |
|---|---|---|
| `capability` | `AiCapability` | 仅 `Image`/`Audio`/`Transcription`；其余能力位构造期拒绝 |
| `model` | `String` | 公共模型/别名；非空 |
| `prompt` | `Option<String>` | 生成提示词/指令 |
| `input` | `Option<MediaInput>` | 待转写音视频/参考内容；转写场景必填由适配器校验 |
| `items` | `Vec<MediaItem>` | 图片/音频片段/转写文本等输出项 |
| `usage` | `Option<UsageEvent>` | 提供商上报用量时存在；`capability` 与请求位一致 |
| `Inline.bytes` | `Vec<u8>` | `Debug` 只打印 `bytes_len`，不回显字节明文 |

#### Balance

```rust
pub struct ProviderBalance { /* 私有字段 */ }
impl ProviderBalance {
    pub fn new(provider: impl Into<String>) -> Self;
    pub fn with_currency(self, currency: impl Into<String>) -> Self;
    pub fn with_available_micros(self, available_micros: i64) -> Self;
    pub fn with_detail(self, detail: impl Into<String>) -> Self;
    /* 访问器 provider/currency/available_micros/detail */
}

#[async_trait]
pub trait IBalanceProbe: Send + Sync {
    async fn balance(&self) -> Result<ProviderBalance, GatewayError>;
}
```

| 字段 | 类型 | 单位/语义 |
|---|---|---|
| `provider` | `String` | 渠道标识 |
| `currency` | `Option<String>` | ISO 4217 货币码；未上报为 `None` |
| `available_micros` | `Option<i64>` | 可用余额，**微单位**（1 USD = 1_000_000），复用 M1 计量口径；可为负（授信/透支） |
| `detail` | `Option<String>` | 运维侧静态摘要；不得携带密钥、API key、账号标识 |

### 7.3 能力档案与三态 fail-closed

```rust
pub struct CapabilitySet(u16);
impl CapabilitySet {
    pub fn of(caps: &[AiCapability]) -> Self;
    pub fn insert(&mut self, cap: AiCapability);
    pub fn contains(&self, cap: AiCapability) -> bool;
    pub fn union(self, other: Self) -> Self;
    pub fn is_empty(&self) -> bool;
    pub fn iter(&self) -> impl Iterator<Item = AiCapability> + '_;
}

pub trait ICapabilityProfile: Send + Sync {
    fn capabilities(&self) -> CapabilitySet;
}
```

- **三态显式**：注册表每能力一个 `Option<Arc<dyn …>>`；未注册 = `None`（显式不支持），
  与"尚未实现"区分，绝不静默成功（fail-closed）。
- **能力集推导**：已注册 chat → `Chat`；embedding → `Embedding`；fim → `Fim`；
  media → `Image` + `Audio` + `Transcription`；**balance 不进入生成能力集**（运维探测）。
- **错误表达（不新增 `GatewayError` 变体）**：
  - 请求形状非法（空 `model` / `inputs` / `prefix`）→
    `GatewayError::Provider(ProviderError::InvalidRequest(…))`（400）；
  - 非媒体能力位进入媒体端口 →
    `GatewayError::Provider(ProviderError::Unsupported(…))`（400）；
  - 未注册服务：优先以 `Option::None` 表达；若需落回错误信封，映射到既有
    `GatewayError::NoProvider(String)`（503，"注册表未注册该服务"）。
- `CapabilitySet` 为 u16 位集；位位置由 `AiCapability::bit()` 稳定分配，`from_bit()`
  供迭代反查。

### 7.4 注册表组装示例

```rust
use std::sync::Arc;
use webx_ai::{
    AiServiceRegistry, GatewayError, IBalanceProbe, IEmbeddingService, IFimService,
    IMediaService,
};

let registry = AiServiceRegistry::new()
    .with_embedding(Arc::new(embedding_adapter))
    .with_fim(Arc::new(fim_adapter))
    .with_media(Arc::new(media_adapter))
    .with_balance(Arc::new(balance_probe));

match registry.embedding() {
    Some(svc) => svc.embed(req).await,
    None => Err(GatewayError::NoProvider("embedding service not registered".into())),
}
```

- chat 槽位持有既有具体 `Arc<GatewayExecutor>`（`with_chat`）；其余槽位为对象安全端口。
- `AiServiceRegistry` 实现 `ICapabilityProfile`；`capabilities()` 由已注册槽位推导，
  与注册表实际可用服务一致。

### 7.5 不做范围

- 不做任何渠道/协议适配器（OpenAI/Anthropic/其他 SDK 实现留待后续里程碑）。
- 不改 chat 既有端口、IR 默认语义、`UsageEvent` / `AiCapability` 既有取值。
- 不新增 HTTP 路由、不引入第二套路由权威；不做账本/对账（余额只读探测）。
- `MediaOptions` 为最小占位结构；共享选项后续以加法 builder 挂载。

### 7.6 验收测试映射

| 契约点 | 测试 |
|---|---|
| 端口对象安全（`Arc<dyn>`） | `embedding_service_is_object_safe_and_passes_usage_through`、`fim_service_is_object_safe_and_passes_usage_through`、`media_service_is_object_safe_and_keeps_capability_per_branch`、`balance_probe_is_object_safe` |
| 能力集运算 | `capability_set_insert_contains_union_and_iter` |
| 对照表全覆盖/唯一性 | `capability_port_table_covers_every_capability_exactly_once` |
| 注册表 fail-closed / 透传 | `registry_returns_none_when_unregistered_and_passes_registered_through` |
| 档案接口 | `registry_profile_reports_registered_capabilities` |
| MediaRequest 能力位校验 | `media_request_accepts_media_capabilities_and_rejects_the_rest` |
| 请求形状校验 | `embedding_request_rejects_empty_model_and_inputs`、`fim_request_rejects_empty_model_and_prefix` |
| `Inline` 字节 Debug 脱敏 | `media_inline_debug_hides_inline_bytes` |
| 余额不泄漏密钥材料 | `provider_balance_does_not_carry_secret_material` |
