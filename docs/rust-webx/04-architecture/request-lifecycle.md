# 请求生命周期

## 全景流程图

```mermaid
sequenceDiagram
    participant Client
    participant Engine as Engine worker
    participant Pipeline as 中间件管道
    participant Router as matchit Router
    participant Target as RouteTarget
    participant Handler as #[handler]
    participant DI as ServiceProvider

    Client->>Engine: HTTP Request
    Engine->>Pipeline: EngineContext（移动 Parts，惰性 body）
    loop 每个中间件
        Pipeline->>Pipeline: IMiddleware::invoke
        Note over Pipeline: 可短路（设置 response status）
    end
    Pipeline->>Router: match_route(method, path)
    alt 匹配成功
        Router->>Target: 路由 pattern + route_params
        Target->>Target: #[authorize] / max_body_size 守卫
        alt 无 typed behavior
            Target->>Handler: 直接 bind + handle(request)
        else 有 IPipelineBehavior
            Target->>DI: mediated fallback（HandlerCache + scope）
        end
        Handler-->>Target: EndpointResult::{Empty, Json, Action}
        Target-->>Engine: 状态/头/Bytes
    else 未匹配
        Router-->>Engine: 404/405/OPTIONS/SPA fallback
    end
    Engine->>Pipeline: 逆序 after hooks（已写入真实错误状态）
    Pipeline-->>Client: finalize + hyper 响应
```

## 阶段详解

### 1. 连接与请求读取

当前 `Host::run()` 启动的是 `rust-webx-engine` 的 worker pool：一个 acceptor 在调用方 runtime 上 accept，把连接通过有界 channel 交给 N 个各自拥有 `current_thread` runtime 的 worker（安全 `into_std`/`from_std`，无 `unsafe`），每个 worker 用一个 hyper `auto::Builder` 服务连接。连接不会跨核迁移。

`EngineContext::new()` 不读取 body；body 由 `IHttpRequest::body_bytes()` 按需读取，并强制 `App.MaxBodySize` 限制（默认 10MB）。请求头、method、URI 直接移动/借用 hyper 的 `Parts`，query 只在被访问时解析。

### 2. 中间件管道

中间件按**注册顺序**依次调用。每个中间件可：

- 读取/修改请求头
- 设置认证 claims（JWT 中间件）
- 检查 CORS 预检
- 限流拒绝
- **短路**：设置 response status 后返回，跳过后续处理

### 3. 路由匹配

`Router` 基于 matchit（radix 树）匹配 HTTP method + path：

- 静态段精确匹配
- `{param}` 动态段提取到 `route_params`
- 匹配成功后设置 `route_pattern()`（如 `/api/users/{id}`），供授权使用
- 405/OPTIONS 由 engine 直接写 `Allow`，SPA 只接管真正的 miss（不会把 POST-only 路径伪装成 200）

### 4. 端点处理

`#[handler]` 生成的 `HandlerDispatch` 按 `(请求类型, 响应类型)` 的 `TypeId` 注册；`Host` 启动时把它和 `#[get]` 等路由 join：

1. 进入 `RequestContext`（identity/trace/baggage 作用域，外加可选的类型化扩展容器）：动态授权器、binder、Handler 与审计 helper 读到同一份身份；
2. 先执行静态 `#[authorize]` 规则，再运行已注册的 `IDynamicAuthorizer`（仅限有 `#[authorize]` 的路由）；全部通过才继续
3. 从 route params、query、body 绑定 Request struct（claims 已由认证中间件在步骤 2 注入 `IHttpContext`）
4. 若没有注册任何 `IPipelineBehavior`：直接构造 handler 并 `handle(request)`（不经过 `Mediator`、`Box<dyn Any>`、`JsonResult` 装箱）；有 behavior 时回退到 mediated 路径
5. `#[handler(inject)]` 按请求开一个 DI scope；普通 handler 不创建 scope
6. 响应转为 `EndpointResult::{Empty, Json(Bytes), Action(Response)}`，由 engine 写入状态/头/body

### 4.1 请求上下文与类型化扩展容器（RequestContext）

进入端点后，`RequestContext` 以 task-local 形式承载本请求的 ambient 信息：身份（identity）、trace id、白名单过滤后的 baggage、实时连接。此外还提供一个**请求级类型化扩展容器**（`RequestContext::insert` / `get` / `remove`），用于把前一层（如动态授权器）解析出的派生值在同一请求内传递给后一层（binder、handler、审计或持久化回调）。容器以 `TypeId` 为键（一个类型一个槽，无字符串键），值以 `Arc<T>` 持有，`T` 不需要 `Clone`。

生命周期边界：

- **绑定最外层入口**：容器在 `run` / `run_with_trace` / `run_with_trace_and_baggage` / `run_in_connection` 的最外层请求入口建立；同一请求内的嵌套 dispatch 桥、handler 桥直接复用同一容器，不 shadow、不新建。
- **嵌套继承不切断**：`run()` 保留外层 trace id；收窄 identity 的嵌套 `run_with_trace*` 同样不会切断请求级扩展容器——授权器在端点入口写入的值，经过多层嵌套后 handler 仍能读到同一个 `Arc<T>`。
- **并发隔离**：不同并发请求各有独立容器，互不可见；最外层入口退出后 `get()` 为 `None`；`tokio::spawn` 出的后台任务不继承该容器。
- **实时消息逐消息隔离**：`run_in_connection` 无论外层是否已有容器，都按每条消息强制新建容器，一条消息写入的值不会进入同一连接的下一条消息。
- **惰性分配**：未使用扩展时不分配容器；容器（`HashMap`）仅在首次 `insert` 时惰性创建，未使用扩展的请求没有额外堆开销。
- **只读投影，不是服务定位器**：容器是单请求的只读投影通道，不是缓存、服务定位器或 DI scope。禁止跨请求复用值、禁止在其中存放可变业务状态（`Arc<T>` 共享，内部可变性会在层间产生竞态），也不能替代请求级 DI 服务。

路径边界：

- 受保护路由（`StubEndpoint` / `DirectRouteTarget` / `RequestEndpoint`）：scope 覆盖授权 + dispatch，容器对授权器与 handler 同时可见。
- 无规则公开路由的直达快路径（`direct()`）：不经过授权器，没有授权器写入；其 handler 桥内部才建立 scope。
- `ControllerEndpoint`：与 `RequestEndpoint` / `StubEndpoint` 一致，同样在进入 handler 前建立 `RequestContext` scope（identity / trace / baggage + 扩展容器）。
- WebSocket / 实时：容器按消息生命周期隔离，不挂到连接级。

最小示例（授权器解析一次，handler 直接复用同一 `Arc`）：

```rust
use std::sync::Arc;
use webx::*;

/// 请求级只读派生上下文：授权器解析，handler 读取。
#[derive(Debug)]
pub struct AccessContext {
    pub tenant_id: String,
    pub can_write: bool,
}

#[async_trait::async_trait]
impl IDynamicAuthorizer for AccessAuthorizer {
    // 旧方法仍需保留一个桩（trait 源码兼容）；实际入口是 authorize_ctx。
    async fn authorize(&self, _: &dyn IClaims, _: &str, _: &str) -> Result<()> {
        Ok(())
    }

    async fn authorize_ctx(&self, ctx: &AuthorizeContext<'_>) -> Result<()> {
        // 1) 路由作用域断言：路径租户 == 令牌租户（平台管理员例外由应用策略决定）
        let path_tenant = ctx
            .path_params
            .get("tenant")
            .ok_or_else(|| Error::forbidden("missing tenant path parameter".into()))?;
        let token_tenant = ctx.claims.get_tenantid().unwrap_or_default();
        if !ctx.claims.has_role("platform.admin") && path_tenant.as_str() != token_tenant {
            return Err(Error::forbidden("cross-tenant access is not allowed".into()));
        }
        // 2) 解析结果写入请求级容器（同类型重复 insert 覆盖并返回旧值）
        RequestContext::insert(Arc::new(AccessContext {
            tenant_id: path_tenant.clone(),
            can_write: ctx.method != "GET",
        }));
        Ok(())
    }
}

#[derive(Default, WebxRequestMeta)]
pub struct GetOrderRequest {
    #[frompath]
    pub tenant: String,
    #[frompath]
    pub id: String,
}

#[derive(serde::Serialize)]
pub struct OrderView {
    pub order_id: String,
}

#[get("/api/tenants/{tenant}/orders/{id}")]
#[authorize(dynamic, permission = "order.read")]
impl IRequest<OrderView> for GetOrderRequest {}

#[handler]
#[async_trait::async_trait]
impl IRequestHandler<GetOrderRequest, OrderView> for GetOrderHandler {
    async fn handle(&mut self, req: GetOrderRequest) -> ActionResult<OrderView> {
        // 与授权器写入的是同一个 Arc（Arc::ptr_eq 成立），无需重复查库；
        // 资源是否存在/属于谁仍在这里用实体 + req.user.require_owner/require_same_tenant 校验。
        let access = RequestContext::get::<AccessContext>()
            .ok_or_else(|| Error::internal("AccessContext missing".into()))?;
        let _ = (req.id.as_str(), access.tenant_id.as_str(), access.can_write);
        // ... load + instance ownership check + return view
        Ok(OrderView {
            order_id: req.id,
        })
    }
}
```

示例细节（trait 形状、`AuthorizeContext` 字段、路由租户策略）见
[authorize-macro.md](../09-auth-security/authorize-macro.md)；权威契约见
[request-context.md](../../design/request-context.md)。

### 5. 错误处理

若 Handler 返回 `Err(Error::...)`、中间件失败或触发 panic，engine 在 **after hooks 之前** 把错误转换成响应，使 metrics/tracing/compression 看到真实状态；随后由单一错误渲染器写入统一的 `problem+json`，并清除成功表示特有的 `content-encoding`、`etag`、`cache-control` 等头：

```json
{
  "type": "https://httpstatuses.com/404",
  "title": "Not Found",
  "status": 404,
  "detail": "User abc not found"
}
```

响应头为 `content-type: application/problem+json`（RFC 9457）。

### 6. 响应发送

`EngineContext::finalize()` 生成 `hyper::Response`，通过已建立的连接返回客户端；HEAD/204/304、Range/ETag/SSE 语义在此统一处理。

## 与 Mediator 的关系

普通 HTTP 快路径不经过 `Mediator`：`#[handler]` 生成按 `(Req, Rsp)` 键控的直接 dispatch，Host 在启动时与路由 join。响应编码由**路由宏**提供（`DirectResponseEncoder`），所以 handler 侧不要求 `Rsp: Serialize`；没有路由的 handler 自然就是 `IMediator` handler，无需额外标注。注册了任意 `IPipelineBehavior` 时，Host 保守回退到 mediated 路径，保证行为链语义不变。

## DispatchRuntime

每个 `Host` 持有实例级 `DispatchRuntime`（`ServiceProvider` + `HandlerCache`），它只是显式句柄：
HTTP 请求通过 `IHttpContext::dispatch_runtime()` 取得该句柄；直接 dispatch 只在需要时打开 scope，
typed-pipeline fallback 才用其中的 provider + registry 构造 `Mediator`。没有 task-local 全局入口。

多 Host 集成测试：`host.dispatch_runtime()` / `host.provider()` 直接使用；后台任务通过注入的
`Arc<dyn ScopeFactory>`（rust-dix 内建）显式 `create_scope()`。

## 启动与关闭生命周期

```mermaid
graph TD
    A[Host::build] --> B[加载 appsettings]
    B --> C[扫描 inventory 路由]
    C --> D[构建 DI 容器]
    D --> E[注册中间件]
    E --> F[构建 Router]
    F --> G[Host::run]
    G --> H[IHostedService::start × N]
    H --> I[启动 HTTP 监听]
    I --> J[等待 shutdown 信号]
    J --> K[IHostedService::stop × N 逆序]
    K --> L[关闭连接]
```

## 小结

一次 HTTP 请求经历：中间件管道 → 路由匹配 → 端点调度 → Handler 执行 → 序列化响应。理解这条链路是调试和扩展的基础。

下一节：[分层模型与依赖方向](layering-model.md)
