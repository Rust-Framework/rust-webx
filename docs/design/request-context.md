# 请求上下文扩展与授权上下文（RequestContext Extensions / AuthorizeContext）

> 状态：已实现（`rust-webx` 2.15.0 起的加性能力）。
> 权威范围：本页是以下两个能力的唯一设计权威——(1) `RequestContext` 请求级类型化扩展容器；
> (2) 动态授权器只读 `AuthorizeContext`（含借用 `path_params`）。
> 手册的使用说明见 [request-lifecycle.md](../rust-webx/04-architecture/request-lifecycle.md) §4.1
> 与 [authorize-macro.md](../rust-webx/09-auth-security/authorize-macro.md)；
> 本页只记录契约、生命周期语义与不可越过的边界。

## 1. 定位

两项能力都遵循同一原则：**框架只传递请求内已解析的事实，不在框架层引入领域策略**。

| 能力 | 解决的问题 | 不做的事 |
|---|---|---|
| `RequestContext::{insert,get,remove}` | 同一请求内，前一层（如动态授权器）解析出的派生上下文（如 `AccessContext`）交给后一层（binder / handler / 审计 / 持久化回调）复用，避免重复解析或应用自建 task-local | 不是缓存、服务定位器、DI scope；不提供跨请求复用；不替代请求级 DI 服务（`DbContext` 是 Scoped 且非线程安全，授权阶段也不存在请求级 DI scope） |
| `AuthorizeContext` + `IDynamicAuthorizer::authorize_ctx` | 路由级授权层拿到路由匹配捕获的只读路径参数，集中做路由作用域断言（如路径租户 == 令牌租户，含管理员例外策略由应用定义） | 不内置租户语义、不做资源授权器、不替代 handler 的存在性/归属校验；不暴露 `IHttpContext`、请求体与响应 |

## 2. R1：`RequestContext` 请求级类型化扩展容器

### 2.1 API

```rust
impl RequestContext {
    pub fn insert<T: Send + Sync + 'static>(value: Arc<T>) -> Option<Arc<T>>;
    pub fn get<T: Send + Sync + 'static>() -> Option<Arc<T>>;
    pub fn remove<T: Send + Sync + 'static>() -> Option<Arc<T>>;
}
```

- 键是 `TypeId`：一个类型一个槽，**没有字符串键**，`T` **不需要 `Clone`**。
- 值以 `Arc<dyn Any + Send + Sync>` 持有；`get` 返回与 `insert` 相同的 `Arc<T>`（`Arc::ptr_eq` 成立）。
- `insert` 为覆盖语义并返回旧值（HashMap 语义）；未提供 `try_insert`，需要冲突检测的调用方自行检查 `get` 或使用独立新类型。
- 在请求作用域外调用 `insert`/`remove` 是无害的 no-op（返回 `None`）；`get` 返回 `None`。

### 2.2 生命周期语义

| 场景 | 语义 | 依据/测试 |
|---|---|---|
| 最外层请求入口 | `run` / `run_with_trace` / `run_with_trace_and_baggage` 在当前任务尚无容器时安装一个惰性槽 | `crates/core/tests/request_context_r1_test.rs` |
| 同请求嵌套入口 | 端点 → 宏生成的 dispatch → `#[handler]` 桥层层嵌套 `run_with_trace_and_baggage`，**全部复用同一容器**（不 shadow、不新建），因此授权器写入的值在 handler 可见且是同一个 `Arc` | `request_context_r1_host_test.rs`（真实 `StubEndpoint` 路径 + `Arc::ptr_eq`） |
| 并发请求 | 每个请求/任务独立容器，互不可见 | `concurrent_requests_see_only_their_own_values` |
| 最外层退出 | 容器随 scope 丢弃，之后 `get()` 为 `None` | `value_dies_when_the_outermost_entry_exits` |
| `tokio::spawn` | 后台任务不继承容器（task-local 不跨 spawn），需要时显式 `RequestContext::run*` 重新建立 | `spawned_background_task_does_not_inherit_the_container` |
| 实时消息 | `run_in_connection` 无论外层是否已有容器，**强制按每条消息新建容器**；同一连接的上一条消息写入的值在下一条消息不可见 | `realtime_messages_start_a_fresh_container_each_time` |
| 未使用扩展 | 槽体内联在 task-local 帧中，`HashMap`/`Arc` 仅在首次 `insert` 时惰性分配；不调用扩展 API 的请求零堆分配 | 设计保证（`ExtensionSlot(OnceLock<Arc<ExtensionMap>>)`） |

嵌套 `run*` 收窄 identity 时保留外层 trace id 的既有语义不变，扩展容器同样不被切断。

### 2.3 边界

- **只读投影**：容器是单请求的只读投影通道。禁止跨请求复用值、禁止在其中存放可变业务状态（`Arc<T>` 在层间共享，内部可变性会产生竞态）、禁止作为缓存或服务定位器。
- **作用域起点在端点**：`RequestContext` scope 由 endpoint 入口（`RequestEndpoint` / `StubEndpoint` / `DirectRouteTarget`）或 handler 宏桥建立；中间件运行在 scope 之外，应读取 `IHttpContext::claims()` 等显式状态。扩展容器同理，中间件写入无效（no-op）。
- **公开直达快路径**：无规则公开路由的 `direct()` 绕过 `StubEndpoint::handle`，不经过授权器，没有授权器写入；其 handler 桥内部才建立 scope。
- **实时连接**：容器按消息生命周期隔离，不挂到连接级。
- **`ControllerEndpoint`**：与 `RequestEndpoint` / `StubEndpoint` 一致，在进入 handler 前建立 `RequestContext` scope（identity / trace / baggage + 扩展容器），控制器 handler 内读写扩展容器与普通端点语义相同。
- **请求级 DI scope 不随本次前移**：`#[handler(inject)]` 的 DI scope 仍在 handler 阶段创建，授权阶段不存在 `IServiceScope`。
- **零堆分配硬门禁**：`testing/alloc-probe/src/bin/r1_alloc_gate.rs`（独立测试二进制，计数 `GlobalAlloc`）对 1000 次「外层 `run_with_trace_and_baggage` + 嵌套 `run` + 两次 `get::<u64>()`」断言分配增量 0，并用一次真实 `insert` 作为探针有效性对照。运行：`cargo run -p alloc-probe --bin r1_alloc_gate`。

## 3. R2：动态授权器只读 `AuthorizeContext`

### 3.1 API（纯加性，源码兼容）

```rust
pub struct AuthorizeContext<'a> {
    pub claims: &'a dyn IClaims,
    pub route_pattern: &'a str,
    pub method: &'a str,
    pub declared: &'static [AuthorizeRule],
    pub path_params: &'a HashMap<String, String>,
}

pub trait IDynamicAuthorizer: Send + Sync {
    async fn authorize(&self, claims: &dyn IClaims, route_pattern: &str, method: &str) -> Result<()>;
    async fn authorize_with_declared_rules(
        &self, claims: &dyn IClaims, route_pattern: &str, method: &str,
        declared: &'static [AuthorizeRule],
    ) -> Result<()> { /* 默认转发到 authorize */ }
    async fn authorize_ctx(&self, ctx: &AuthorizeContext<'_>) -> Result<()> {
        self.authorize_with_declared_rules(ctx.claims, ctx.route_pattern, ctx.method, ctx.declared).await
    }
}
```

- 默认转发链：`authorize_ctx`（默认）→ `authorize_with_declared_rules`（默认）→ `authorize`。只覆写旧方法的既有实现**源码不变、行为不变**；新实现覆写 `authorize_ctx` 即可读取 `path_params`。
- `authorize` 仍是 trait 的必需项（为保持 2.x 源码兼容未加默认体），只覆写 `authorize_ctx` 的新实现需保留一个 legacy `authorize` 桩。
- `AuthorizeContext` 通过 `webx_core::auth` 定义，并由伞 crate `webx` 导出（`use webx::AuthorizeContext`）；`webx` 的模块文档提供可编译 doctest 示例。
- `AuthorizerSet::authorize_ctx(&AuthorizeContext)` 是 host 统一入口，所有已注册授权器依次调用 `authorize_ctx`，共享同一个上下文与同一份 `path_params` 借用。旧的 `AuthorizerSet::authorize` / `authorize_with_declared_rules` 保留为 source-compatible 包装（传入空 `path_params` 的上下文）。
- host 调用点统一：`StubEndpoint::authorize`（`#[authorize(dynamic)]` 与静态规则 + 已注册授权器两条分支）经私有 `run_authorizers` 构造 `AuthorizeContext` 并调用 `AuthorizerSet::authorize_ctx`；`DirectRouteTarget` 复用 `StubEndpoint::authorize`，自动走同一路径。
- 无规则公开路由的 `direct_safe()` / `direct()` 快路径未改动，不新增任何开销。有授权器的路由仅新增一次对既有 `IHttpRequest::route_params()` 的借用，无复制、无额外解析。

### 3.2 `path_params` 的来源与同源同值

- `path_params` 直接借用 `IHttpRequest::route_params()`：路由匹配（matchit）捕获后由 engine 填充的同一 map，与 handler 参数绑定看到的值**同源同值**（指针一致）。
- **不做 URL 解码、大小写/空白归一化或复制**。当前值为路由匹配原始捕获值（未 percent-decode）；若未来路由器改为解码，上下文自动跟随，授权器与 handler 仍然一致。
- 缺失或意外参数由应用授权器自行 `fail-closed` 拒绝；框架不替应用判空、不补默认值。
- 静态路由的 `path_params` 为空 map。
- `AuthorizeContext` 刻意不实现 `Debug`/`Clone`/`Default`；只读借用，不提供所有权。

### 3.3 授权边界（与 `#[authorize]` / handler 的分工）

| 判断类型 | 归属 | 说明 |
|---|---|---|
| 「这类路由是否允许该主体访问」 | `#[authorize]` 静态规则 / `IDynamicAuthorizer` | 既有 |
| 「路径声明的租户/主体作用域是否与令牌一致（含平台管理员等例外策略）」 | `IDynamicAuthorizer::authorize_ctx` + `path_params` | **本能力**；纯值比较的路由作用域断言，不查对象是否存在 |
| 「`id=123` 这条记录是否存在、归属谁、是否属于该租户」 | Handler | 不变；用 `RequestUser::require_owner` / `require_same_tenant` 等 helper；`path_params` 只作断言输入，不是权限真相 |

`path_params` 不推翻「资源授权器不做、实例归属仍在 Handler」的既有决策，而是把路由级统一断言所需的只读输入交给授权层，避免每个 handler 重复 `require_same_tenant` 或漏写。

## 4. 非目标

- 不把请求级 DI scope 前移到授权阶段；不向授权器暴露 `IServiceScope` / `DbContext`。
- 不在框架内置「路径租户 == 令牌租户」声明式门禁（无法表达管理员跨租户等策略，且会把业务策略硬编码）。
- 不新增字符串键扩展、全局缓存、跨请求传递或后台任务继承。
- 不提供 `AuthorizeContext` 的请求体/响应/可变 `IHttpContext` 访问。