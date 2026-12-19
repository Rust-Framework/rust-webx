# OpenAPI 契约与暴露档位（2.13.0）

> 来源：RXStudio `server/docs/09-roadmap-and-decisions.md` §6.2 UF-01 / UF-02。
> 定位：OpenAPI 是 **发现 + 授权契约**，不是第二套目录服务；生成器保持纯函数，
> 暴露策略与鉴权门禁归 host。

## 1. `x-webx-authorize`（UF-01）

### 问题

2.12.0 的 OpenAPI operation 只有 `operationId/summary/description/tags/x-webx-endpoint-id/x-webx-endpoint-guid`；
`#[authorize]` 规则在 `RouteEntry.authorization` / `authorization_dynamic` 与
`EndpointDescriptor` 中已经存在，但生成器没有输出。下游只能按
`slug(tags[0]) + HTTP 方法` 猜权限码。

### 决定

生成器对**非公开** operation（`authorization_dynamic || !authorization.is_empty()`）输出：

```json
"x-webx-authorize": {
  "requiresAuth": true,
  "dynamic": false,
  "tenant": false,
  "rules": [{ "roles": ["admin"], "permissions": ["blog.read"] }]
}
```

* `rules` 与声明同序，逐条保留 `roles` / `permissions`（规则间 AND，规则内 any-of）；
  不把多条规则拍平成单一集合，避免丢失语义。
* 租户门禁 `AuthorizeRule::tenant()` 以 `tenant: true` 表达，并移出 `rules`；
  `authenticated` 哨兵角色归一化为空列表。不泄露 `__webx_tenant__` 内部哨兵。
* `dynamic: true` 表示规则交给动态授权器判定；端点仍要求已认证。
* 公开端点不输出扩展，保持 2.12 文档形状。
* 与 `IEndpointCatalog` 的 `EndpointDescriptor.authorization/dynamic/requires_auth` 同源；
  测试直接与 catalog 对账。

### 不在本批

`RouteAccessPolicy`（`required_audiences` / `required_scopes`）是 host 级按路径前缀登记
的配置，不在 `RouteEntry` 元数据里，本批不输出；需要时另立条目设计。

### 验收

* 多规则、租户门禁、authenticated-only、dynamic、公开端点五类 fixture 测试；
* `authorize_extension_agrees_with_the_endpoint_catalog` 逐 operation 对账；
* 下游升级后删除 `resource = slug(tags[0])` 派生规则，改读扩展。

## 2. `OpenApiExposure`（UF-02）

### 问题

2.12.0 只在 `AppMode::Development` 挂载 `/api/openapi.json` 与 `/api/openapi.html`
（`crates/host/src/server.rs`），生产服务间发现无法使用 OpenAPI。

### 决定

新增 `webx_host::openapi::OpenApiExposure`（伞 crate 重导出 `webx::OpenApiExposure`）
与 `HostBuilder::openapi_exposure(..)`：

| 档位 | 挂载 | 鉴权 |
|---|---|---|
| `Development`（默认/`#[default]`） | 仅 `AppMode::Development` | 无额外门禁，与 2.12 完全一致 |
| `Internal` | 任何模式 | `ctx.claims()` 必须存在；否则 `401 invalid_token` + `Bearer` 挑战（复用 `resource_access::write_unauthorized`）。host 无任何可用认证方案时 `try_build` 返回 `Error::di`，失败关闭 |
| `Off` | 任何模式都不挂载 | — |

* 暴露决策在 host；`webx-openapi` 不感知模式。
* JSON 与 HTML 两个端点共用同一门禁。
* 受众/scope 细化复用既有 `use_route_access("/api/openapi", ..)`，不新增配置面。
* 启动横幅仅在 OpenAPI 实际挂载时打印端点地址。

### 验收

* 三档单元测试（`openapi.rs` 内）；
* host 集成测试（`tests/openapi_exposure_test.rs`）：Internal 无认证配置启动失败、
  Internal 生产模式匿名 401 + 已认证 200（JSON 与 HTML）、Production 默认 404、
  Development + Off 404；
* 默认档行为与 2.12.0 一致：既有 Development 可见 / Production 不可见测试不变。