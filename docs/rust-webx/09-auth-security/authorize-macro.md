# authorize 宏与声明式授权

## 基本用法

```rust
// 需要认证（任意已登录用户）
#[get("/api/auth/me")]
#[authorize]
impl IRequest<UserView> for AuthMeRequest {}

// 需要 admin 角色
#[post("/api/users")]
#[authorize(role = "admin")]
impl IRequest<UserDto> for CreateUserRequest {}

// 任意一个角色即可
#[get("/api/reports")]
#[authorize(roles = ["admin", "auditor"])]
impl IRequest<Vec<Report>> for ListReportsRequest {}

// 需要特定 permission
#[put("/api/settings")]
#[authorize(permission = "settings:write")]
impl IRequest<SettingsDto> for UpdateSettingsRequest {}

// 两条规则都必须满足
#[post("/api/reports/export")]
#[authorize(role = "admin")]
#[authorize(permission = "reports:export")]
impl IRequest<Response> for ExportReportsRequest {}

// 动态委托：静态 gate 只要求已认证，声明规则整包交给 IDynamicAuthorizer 裁决
#[delete("/api/orders/{id}")]
#[authorize(dynamic, permission = "order.delete")]
impl IRequest<()> for DeleteOrderRequest {}
```

`#[authorize(dynamic)]` 可与 `role` / `permission` 写在同一属性里；多条 `#[authorize]` 中只要有
一条带 `dynamic`，整个端点就进入动态模式（声明规则本身保持不变，只是改由动态授权器评判）。

```rust
// 租户 gate：已认证且必须带 tenant claim，与动态授权器无关
#[post("/api/orders")]
#[authorize(permission = "tenant.order.write", tenant)]
impl IRequest<OrderModel> for CreateOrderRequest {}
```

`tenant` 是 flag：`#[authorize(tenant = true)]` 是编译错误。它可单独使用，也可与
`role` / `permission` / `dynamic` 混写；混写时只影响这一个端点。

## 租户 gate 的语义

"调用者必须带租户"是一条**框架 gate**，不是交给 `IDynamicAuthorizer` 的规则：

- 匿名 → `401`，与所有受保护端点一致；
- 已认证但 `tenant_id` / `tenant` claim 都为空 → `403`；
- 在 `#[authorize(dynamic, tenant)]` 上，租户判定先于动态授权器执行，授权器无法静默忽略它；
- 编译期写入 `RouteEntry.authorization` 的 `AuthorizeRule::tenant()`，因此
  `IEndpointCatalog` 的 `authorization` 数组自动可见；权限同步工具也可用
  `catalog.requires_tenant(method, path)` 查询；
- Handler 里的 `req.user.require_tenant()` 仍可作为深度防御保留，但不是必须。

实例级归属（`require_same_tenant` / `require_owner`）**不纳入**宏：授权器可以读到路由捕获的
路径参数（用于路由作用域断言，例如「路径租户 == 令牌租户」），但看不到资源实体；先查资源再判
归属的两步流程必须留在 Handler。

## 状态码速查

| 场景 | 结果 |
|---|---|
| 未认证（claims 为空）访问受保护端点 | `401 Unauthorized` |
| 已认证但 `#[authorize(role/permission)]` 不满足 | `403 Forbidden` |
| 已认证但 `#[authorize(tenant)]` 无租户 claim | `403 Forbidden` |
| 已认证但 `#[fromclaim("key")]` 的具体 key 缺失 | `400 Validation`（不是 403） |
| `#[authorize(dynamic)]` 未注册授权器 | `Host::build()` 失败；请求期 guard 再兜底 500 |
| `tenant_id` / `tenant` claim 回退 | `IClaims::get_tenantid()` 先 `tenant_id` 再 `tenant` |
| 已认证但无租户时 `RequestUser::tenant_id()` | `Some("")`；`require_tenant()` 才返回 403 |
| 一个请求出现两个 `#[fromclaim] IdentityUser` 字段 | 编译错误 |
| `#[fromquery(nested)]` 上写字段级规则 | 不支持；规则写在嵌套类型自身 |

## 模型：规则组

`#[authorize]` 在编译期写入 `RouteEntry.authorization: &[AuthorizeRule]`，`AuthorizeRule` 只有两个
字段：

```rust
pub struct AuthorizeRule {
    pub roles: &'static [&'static str],        // any-of；空 = 不限制
    pub permissions: &'static [&'static str],  // any-of；空 = 不限制
}
```

判定规则：

- **规则之间 AND**：每个 `#[authorize]` 都必须满足；
- **规则内 any-of**：`roles` 中任一命中即可，`permissions` 同理；
- **两个维度 AND**：同时声明 `role` 和 `permission` 时，两者都要满足；
- **空规则**：bare `#[authorize]` 只要求有效的已认证身份。

这样多条 `#[authorize]` 不再被压缩成两个标量字段，而是完整保留为一组规则；权限系统直接读取
`Host::endpoints()` 返回的 `IEndpointCatalog` 中的 `authorization` 数组即可（见 [路由宏](../05-request-pattern/route-macros.md#运行时读取端点目录)）。

`RouteEntry` 另有 `authorization_dynamic: bool`：`#[authorize(dynamic)]` 把它置为 `true`，其余
端点一律为 `false`（包括公开端点）。规则列表本身不因 dynamic 改变——dynamic 只改变**谁来评判**
这些规则。

## 编译期收集与执行

元数据在编译期写入 `RouteEntry`；`StubEndpoint` 在 dispatch 前检查：

### 静态模式（默认）

- 没有规则（`authorization` 为空）→ 公开端点；
- 有规则但无 claims → `401 Unauthorized`（统一由 host 写出，带 `WWW-Authenticate: Bearer` 挑战）；
- 有 claims 但存在未满足的规则 → `403 Forbidden`，problem 扩展字段为
  `required_roles` / `required_permissions`（第一条未满足规则的数组）。

### 动态模式（`#[authorize(dynamic)]`）

- 有规则但无 claims → 仍然 `401 Unauthorized`（认证是动态模式的前提，不会被跳过）；
- 有 claims → **跳过** claims 快照上的 `matches` 判定，把整条声明（`&'static [AuthorizeRule]`）
  交给已注册的 `IDynamicAuthorizer`；由它决定放行或返回 `403`；
- 没有注册任何 `IDynamicAuthorizer` → `Host::build()` 直接失败（fail-closed），
  **不会**降级成"仅已认证"：使用 dynamic 就必须注册授权器。

> 动态模式下 `required_roles` / `required_permissions` 不再由框架的静态 403 产生；拒绝时的
> problem 详情由你的授权器返回的 `Error::forbidden` 决定。

## 与 use_authentication() 的关系

`use_authentication()` 只负责启用 JWT 认证，让受保护端点能拿到 claims；`#[authorize]` 的规则
由 endpoint 自己执行，不依赖额外开关。未启用认证时，受保护路由因无 claims 返回 401，规则
并非只收集不执行。

## 在 Handler 里读取身份

授权通过后，身份可以直接作为 Request 字段出现，不必再注入 `IHttpContext` 或手动解析 claims：

```rust
#[derive(WebxRequestMeta)]
pub struct UpdateProfileRequest {
    #[fromclaim]
    pub user: IdentityUser,       // 未登录 → 401
    pub display_name: String,    // JSON body
}

#[put("/api/profile")]
#[authorize]
impl IRequest<ProfileView> for UpdateProfileRequest {}
```

Handler 里 `req.user.id`、`req.user.tenant_id`、`req.user.is_in_role("admin")` 随取随用；
匿名可访问的端点用 `#[fromclaim(optional)] viewer: Option<IdentityUser>`。详见
[用户身份与多租户](../05-request-pattern/user-identity.md)。

## 动态授权：IDynamicAuthorizer

`#[authorize]` 适合**编译期固定**的角色/权限要求。如果授权依赖运行时数据（数据库里的
路由授权、功能开关、缓存中的黑名单/许可），用 `IDynamicAuthorizer`。

### 接口与参数

```rust
#[async_trait]
pub trait IDynamicAuthorizer: Send + Sync {
    // 上下文入口：身份 + 路由模式 + 方法 + 声明规则 + 借用的路径参数
    // 默认转调 authorize_with_declared_rules，旧实现不改一行仍工作
    async fn authorize_ctx(&self, ctx: &AuthorizeContext<'_>) -> Result<()>;

    // 无规则兜底：只看身份 + 路由 + 方法（保留兼容）
    async fn authorize(
        &self,
        claims: &dyn IClaims,
        route_pattern: &str, // 原始路由模式，如 /api/blog/{slug}
        method: &str,        // 大写方法，如 POST
    ) -> Result<()>;

    // 声明规则入口：直接传 RouteEntry.authorization 切片（保留兼容）
    async fn authorize_with_declared_rules(
        &self,
        claims: &dyn IClaims,
        route_pattern: &str,
        method: &str,
        declared: &'static [AuthorizeRule],
    ) -> Result<()>;
}

/// 只读授权上下文，授权器借用整个请求期间的路由状态。
pub struct AuthorizeContext<'a> {
    pub claims: &'a dyn IClaims,
    pub route_pattern: &'a str,
    pub method: &'a str,
    pub declared: &'static [AuthorizeRule],
    pub path_params: &'a HashMap<String, String>,
}
```

框架统一调用 `authorize_ctx`。它的默认实现转调 `authorize_with_declared_rules`，后者的默认实现
再转调 `authorize`：只覆写旧方法的既有实现**不改一行**仍能工作。新实现覆写 `authorize_ctx` 即可
读到 `path_params`。没有第二套声明视图（`DeclaredRules` / `authorize_with_rules` 已在 2.9.1 删除）。 <!-- docs:allow-stale-api -->

- `route_pattern` 与 `IEndpointCatalog` 的 `path`、运行时 `route_pattern()` 是同一个字符串；
  它**不是**具体请求路径，参数变化不会改变键，适合做授权资源键。
- `method` 是大写 HTTP 方法，和 `EndpointDescriptor.method` 一致。
- 执行到这里时 `claims` 一定存在：无 claims 的请求在静态阶段已经 401。
- `declared` 是端点 `#[authorize]` 的**原始切片**：每条属性一个 `AuthorizeRule`，规则之间 AND、
  规则内 any-of。动态模式下它是授权器的完整输入，不属于"提前拦截"的 gate。
- `path_params` 是路由匹配捕获值的**直接借用**，与 handler 绑定看到的 `route_params()` 同源同值；
  框架不做 percent-decode、归一化或复制。缺失的键直接不在 map 里，需要由授权器 fail-closed 判空，
  框架不替应用判断。
- 仍然拿不到 `IHttpContext`、请求体或响应。需要按资源实例（例如「只能改自己的博客」）判断时，
  应在 handler 里做，或自定义 `IEndpoint`；不要硬塞进 `IDynamicAuthorizer`。

### 执行顺序与触发条件

静态端点：

```text
路由匹配（route_pattern 可用）
  → 静态 #[authorize] 规则（失败直接 401/403，动态不再执行）
  → 已注册的 IDynamicAuthorizer（按注册顺序，全部通过才放行）
  → Handler
```

动态端点（`#[authorize(dynamic)]`）：

```text
路由匹配（route_pattern 可用）
  → 认证检查（无 claims → 401）
  → 已注册的 IDynamicAuthorizer 拿整条声明裁决（未注册 → 启动失败，不再直通）
  → Handler
```

几个容易踩的点：

1. **动态授权只在路由有 `#[authorize]` 时运行**（包括 bare `#[authorize]`）。完全没有
   `#[authorize]` 的公开路由不会触发它。想用纯动态策略，至少加一个 bare `#[authorize]`
   要求已认证；更推荐 `#[authorize(dynamic)]`，让意图显式化。
2. 多个 `IDynamicAuthorizer` 是 **AND**：任意一个返回 `Err` 即拒绝，后续不再执行。
   静态端点里静态规则与动态授权之间也是 AND（先过静态规则）；动态端点里静态规则不参与判定。
3. 动态端点**必须**注册授权器：存在 `#[authorize(dynamic)]` 路由但没有任何 `IDynamicAuthorizer` 时，`Host::build()` 直接失败（fail-closed），不会降级为“仅已认证”。

### 注册方式

自动注册（推荐，等价于 `#[inject]` 的构造函数注入）：

```rust
#[derive(Inject)]
pub struct RouteGrantAuthorizer {
    #[inject]
    grants: Arc<dyn IRouteGrantStore>,
}

#[inject]
#[async_trait]
impl IDynamicAuthorizer for RouteGrantAuthorizer { /* ... */ }
```

也可以手动注册：

```rust
svc.singleton::<dyn IDynamicAuthorizer>(|_| Arc::new(MyAuthorizer::default()))
```

自动注册的授权器是 Host 级单例：不要直接注入 scoped `DbContext`；需要数据库时使用单例授权缓存/仓储，
或在变更事件里刷新缓存。授权器每次受保护请求都会执行，避免同步网络/DB 阻塞热路径。

### 场景 1：数据库/cache 路由授权（推荐用法，"DB 为权限真相"）

这是 `IEndpointCatalog` 与权限同步最典型的配合方式：

1. 启动或定时任务用 `IEndpointCatalog` 同步资源表：`(method, path)` 作为主键，`name` 作为
   显示名，`authorization` 作为声明的默认要求；`category` 可作为菜单分组；
2. 管理端把资源授权给角色/用户（`role ↔ resource`）；
3. `IDynamicAuthorizer` 在请求时用 `(method, route_pattern)` 查当前用户的授权缓存/DB。

路由声明用 **`#[authorize(dynamic, permission = "...")]`**：

```rust
// 权限只存在于数据库：token 不需要 permissions 快照，也不需要重新登录。
#[delete("/api/orders/{id}")]
#[authorize(dynamic, permission = "order.delete")]
impl IRequest<()> for DeleteOrderRequest {}
```

动态模式下静态 gate 只保证"已认证"，`permission = "order.delete"` 这段声明通过
`authorize_with_declared_rules` 原样交给授权器——它可以选择直接信任 DB grants（按
`(method, route_pattern)` 判定），也可以把声明当作"默认要求"再叠加自己的策略：

```rust
pub trait IRouteGrantStore: Send + Sync {
    fn allows(&self, user: &str, method: &str, route: &str) -> bool;
}

#[derive(Inject)]
pub struct RouteGrantAuthorizer {
    #[inject]
    grants: Arc<dyn IRouteGrantStore>,
    #[inject]
    catalog: Arc<dyn IEndpointCatalog>,
}

#[inject]
#[async_trait]
impl IDynamicAuthorizer for RouteGrantAuthorizer {
    async fn authorize_with_declared_rules(
        &self,
        claims: &dyn IClaims,
        route_pattern: &str,
        method: &str,
        declared: &'static [AuthorizeRule],
    ) -> Result<()> {
        // 只接受目录中声明的路由，避免 DB 里残留的旧授权生效。
        if self.catalog.get(method, route_pattern).is_none() {
            return Err(Error::forbidden(format!(
                "unknown route {method} {route_pattern}"
            )));
        }

        // `declared` 里有端点的 permission 原文，可写审计、可做"声明 → 策略"映射。
        let _declared_permissions = declared.iter().flat_map(|rule| rule.permissions);

        if self.grants.allows(claims.subject(), method, route_pattern) {
            Ok(())
        } else {
            Err(Error::forbidden(format!(
                "no grant for {method} {route_pattern}"
            )))
        }
    }
}
```

同步侧只需要遍历目录，不需要再手工维护路由字符串：

```rust
for endpoint in catalog.all() {
    // endpoint.method: "POST"
    // endpoint.path:   "/api/blog"（原始路由模式）
    // endpoint.name:   TextRef，用 localizer 解析成显示名
}
```

`grants` 建议来自进程内缓存（启动加载 + 变更失效），不要在每次请求里直接查库；授权器是
热路径，DB 延迟会直接加到所有受保护 API。

如果授权完全由 DB grants 决定：用 `#[authorize(dynamic)]`（或 `#[authorize(dynamic, permission = ...)]`
保留声明的默认 permission 供审计/同步），**不要**写死 `#[authorize(role = "admin")]`——静态模式下
它会先拦掉非 admin，动态 grants 根本没机会执行；dynamic 模式下它只会作为声明交给授权器。

### 场景 2：功能开关 / 维护模式

按路由模式 + 方法做运行时开关，不需要请求参数：

```rust
// self.flags / self.catalog 等字段在结构体上省略
if method == "POST"
    && route_pattern.starts_with("/api/billing/")
    && self.flags.maintenance_mode()
{
    return Err(Error::forbidden(
        "billing writes are temporarily disabled".into(),
    ));
}
Ok(())
```

功能开关、维护模式、按路由的授权缓存都适合放在这里；全局限流、CORS 这类请求级策略
仍应使用中间件，不要混入授权器。

### 场景 3：路由作用域断言（路径租户 == 令牌租户）

`authorize_ctx` 拿到的 `path_params` 是路由捕获值的只读借用，可做纯值比较的路由作用域断言，
例如「路径里的 `{tenant}` 必须等于令牌的活跃租户」，平台管理员跨租户例外也在这条策略里：

```rust
#[async_trait]
impl IDynamicAuthorizer for TenantScopeAuthorizer {
    async fn authorize_ctx(&self, ctx: &AuthorizeContext<'_>) -> Result<()> {
        // 平台管理员例外由应用策略决定；框架只提供只读参数。
        if ctx.claims.has_role("platform.admin") {
            return Ok(());
        }
        let path_tenant = ctx
            .path_params
            .get("tenant")
            .ok_or_else(|| Error::forbidden("missing tenant path parameter".into()))?;
        let token_tenant = ctx.claims.get_tenantid().unwrap_or_default();
        if path_tenant.as_str() == token_tenant {
            Ok(())
        } else {
            Err(Error::forbidden("cross-tenant access is not allowed".into()))
        }
    }
}
```

`path_params` 是路由匹配的**原始捕获值**（当前未 percent-decode），与 handler 绑定看到的
`route_params()` 同源同值；编码、大小写、空白不做隐式归一。缺失/意外的参数由授权器自行判空
并 fail-closed，框架不替应用判断。

### 不要用它做资源所有权判断

`IDynamicAuthorizer` 仍然拿不到 `IHttpContext`、请求体或响应；`path_params` 只作为断言输入，
**不是**权限真相。因此：

| 需求 | 正确位置 |
|------|---------|
| 「用户是否有权访问这类路由」 | `#[authorize]` 或 `IDynamicAuthorizer` |
| 「路径声明的租户/主体作用域是否与令牌一致（含管理员例外策略）」 | `IDynamicAuthorizer` + `path_params`（纯值比较，不查对象） |
| 「id=123 这条记录是否存在、归属谁、是否属于该租户」 | Handler 内读取路径参数/实体后判断 |
| 全局限流、CORS、压缩 | 中间件 |
| 自定义策略（按路由/开关/路径作用域） | `IDynamicAuthorizer`（覆写 `authorize_ctx`；旧实现覆写 `authorize` / `authorize_with_declared_rules` 仍兼容） |

### 选择哪种授权

| 授权方式 | 数据来源 | 时机 | 适合 |
|---------|---------|------|------|
| `#[authorize]` | 编译期元数据 + token claims | endpoint 内、动态之前 | 固定角色/权限、bare 认证 |
| `#[authorize(dynamic)]` | 编译期声明作为输入，运行时由授权器裁决 | endpoint 内（跳过 claim gate） | DB 为权限真相、每请求动态判定 |
| `IDynamicAuthorizer` | DB/cache/配置 + 只读路径参数 | 静态规则之后（dynamic 端点上代替静态规则） | 路由级动态授权、功能开关、维护模式、路由作用域断言 |
| Handler 检查 | 请求上下文/实体 | handler 内 | 资源实例存在性与归属校验 |

静态与动态的差异：

| | 静态（默认） | 动态（`#[authorize(dynamic)]`） |
|---|---|---|
| 无 claims | 401 | 401 |
| 声明规则由谁评判 | `StubEndpoint`（claims 快照） | `IDynamicAuthorizer` |
| claims 缺 permission | 403（动态不执行） | 交给授权器，可能放行 |
| 未注册授权器 | 声明规则照常执行 | 启动失败（fail-closed） |
| 新增授权何时生效 | 重新登录/刷新 token 快照 | 下一次请求（授权器查 DB/cache） |
| 声明规则是否保留 | 是 | 是（作为授权器输入） |

错误映射遵循 `Error`：`Error::forbidden` → 403，`Error::unauthorized` → 401；多个授权器
按注册顺序执行，第一个 `Err` 决定响应。

## Docbit 实例

```rust
// contracts/auth.rs
#[get("/api/auth/me")]
#[authorize]
impl IRequest<UserView> for AuthMeRequest {}
```

任何携带有效 JWT 的用户可访问 `/api/auth/me` 获取自己的信息。管理路由由 docbit 的
`RoleAuthorizer`（`IDynamicAuthorizer`）额外约束——它是简化示例（按路由前缀 + `admin` 角色）；
需要按数据库授权表逐条判断时，参考上面的「场景 1：数据库/cache 路由授权」。

> `RoleAuthorizer` 中 `/api/comments*` 直接放行，所有权检查在 handler 内；这符合
> `IDynamicAuthorizer` 只做路由级判断的边界。

## 小结

`#[authorize]` 将授权要求声明在路由旁，与 ASP.NET Core 的 `[Authorize]` 体验一致。规则组模型
同时支持：仅认证、any-of 角色、any-of 权限、角色 AND 权限，以及多条规则的组合。
`#[authorize(dynamic)]` 在同一套声明之上把判定权交给 `IDynamicAuthorizer`，让"DB 是权限唯一
真相 + 每请求动态判定"成立，而不再依赖登录期的 permissions 快照。

下一节：[安全最佳实践](security-best-practices.md)
