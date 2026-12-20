# OpenAPI 字段级 DTO schema（2.14.0）

> 来源：RXStudio `server/docs/09-roadmap-and-decisions.md` §6.2 UF-03。
> 定位：`components.schemas` 输出与 Rust 编译期类型、运行时 serde 输出同源的字段级
> schema；生成器仍保持纯函数，运行时热路径不读取任何 schema 元数据。

## 1. 问题

2.13.0 的响应 schema 只有占位：生成器按响应类型的 `type_name` 写一个
`{"type":"object", ...}` 占位组件，字段、必填性、枚举值都不可见，OpenAPI 无法用于
生成类型或对账。与此同时，请求侧已有 `WebxRequestMeta` 的字段级元数据，响应侧却
没有任何等价的类型信息。

## 2. 决定：trait 驱动的 schema 元数据

新增 `webx_core::schema`（伞 crate 重导出 `webx::schema`、`webx::WebxSchema` 等）：

```rust
pub trait WebxSchema: 'static {
    fn schema_name() -> Option<&'static str> { None }
    fn definition() -> SchemaNode;
    fn node() -> SchemaNode { /* Some(name) => Ref; None => definition() */ }
}
```

* **单一事实来源**：Rust 类型 → JSON 形状的映射全部以 trait impl 表达，宏里没有类型名
  匹配表。标量、集合、`Option`、`Box`/`Arc`、`HashMap`/`BTreeMap` 以及 rust-core 信封
  （`OperationResult<T>`、`PagedResult<T>`、`CursorPage<T>`）都由 core 的内建 impl 提供。
* **命名组件 vs 内联**：派生非泛型 DTO 的 `schema_name()` 返回类型名（可用
  `#[webx_schema(name = "...")]` 覆盖），并在 `inventory` 中注册一条
  `SchemaEntry { type_id, name, type_name, schema }`；字段/响应引用它时得到
  `SchemaNode::Ref { type_id, ... }`，生成器据此把组件写入 `components.schemas` 并以
  `#/components/schemas/<name>` 引用。泛型 DTO、容器与标量返回 `None`，总是内联展开。
* **bound 传播与 serde 一致**：`Vec<T>`、`Option<T>`、`PagedResult<T>` 等容器 impl 要求
  `T: WebxSchema`，派生 DTO 的字段类型也因此必须实现 `WebxSchema`，否则编译失败；
  泛型 DTO 的 derive 自动追加 `T: WebxSchema` bound 且不注册组件，在使用点内联。
* **自引用终止**：字段和响应永远引用 `node()` 而不是 `definition()`，嵌套 DTO 不会在
  宏展开期递归；环由生成器按组件 key 截断。

### 2.1 `#[derive(WebxSchema)]` 的 serde 语义

derive 在宏内实现与 serde 一致的命名与省略规则（不复用请求侧 `WebxRequestMeta`
的规则，因为字段与变体的重命名算法并不相同）：

| serde 特性 | schema 行为 |
|---|---|
| 结构体/枚举文档注释 | 作为组件 `description`；字段文档作为属性 `description` |
| `rename` / `rename_all`（含 `serialize = "..."` 形式） | 输出真实 JSON key；`required` 与 `properties` 使用重命名后的 key；变体规则按 serde 实际算法（如 `OnHold` + `snake_case` → `on_hold`） |
| `skip` / `skip_serializing` | 字段省略，不出现在 `properties` / `required` |
| `skip_serializing_if` | 属性保留但 `required = false`（运行时可能缺键） |
| `Option<T>`（无 `skip_serializing_if`） | `required = true` + `nullable: true`（serde 输出 `null`） |
| `flatten` | 被展开字段作为独立对象，结构本体输出 `allOf` 合并 |
| `transparent` / 单字段 tuple struct | 透传内部类型的 node（newtype） |
| `rename_all_fields` 等未列出的容器属性 | 不识别，文档按默认命名规则生成 |

支持的形状：命名字段结构体、单元结构体（空 object）、单字段 tuple / transparent
newtype、单元枚举（字符串枚举，`rename_all` + `rename` + `skip`）。明确拒绝并在编译期
报错：带数据的枚举变体（仅支持 unit enum）、`#[serde(tag = ...)]` / `content` /
`untagged` 枚举（仅支持外部标记的 unit enum）、多字段 tuple struct、union、带泛型生命
周期的 DTO。

### 2.2 端点宏

`#[get]` / `#[post]` / `#[endpoint]` 等路由宏为每个具名响应类型生成：

```rust
fn __webx_rsp_schema_get_the_request() -> ::webx::SchemaNode {
    ::webx::schema_node_of!(PagedResult<OrderView>)
}
inventory::submit! {
    ::webx::ResponseSchemaEntry {
        rsp_type_id: ::core::any::TypeId::of::<PagedResult<OrderView>>(),
        schema: __webx_rsp_schema_get_the_request,
    }
}
```

`raw` 响应与 `()` 不生成条目。`schema_node_of!` 使用稳定 Rust 的 autoref specialization
在**调用点**决议：类型实现 `WebxSchema` 时走 `T::node()`（容器因此展开到元素类型），
否则回退到 `SchemaNode::Ref` 兜底。决议必须发生在调用点——在泛型函数体内只会看到
`T: 'static` 约束，永远命中兜底路径。

### 2.3 生成器

`response_schema` 从 `ResponseSchemaEntry + SchemaRegistry` 得到响应根节点：

* 根节点是已注册组件的 `Ref`：响应 schema 为 `{"$ref": "#/components/schemas/<name>"}`，
  组件写入 `components.schemas`。
* 根节点是内联结构（数组、信封对象等）：递归渲染为真实 schema，嵌套 DTO 字段为
  `$ref`；`PagedResult<OrderView>` 因此是带 `items: {type: array, items: {$ref: ...}}`、
  `total` 等字段的对象。
* 根节点是未注册类型的 `Ref`（该类型没有 derive `WebxSchema`，或 `Vec<未派生类型>`
  整包兜底）：**回退 2.13.0 的旧字符串占位路径**，保持未迁移 DTO 的 OpenAPI 形状
  逐字节兼容。
* 所有占位组件带 `"x-webx-placeholder": true` 与描述
  `Placeholder for \`<key>\` — see the Rust type for its fields.`，下游可以可靠地区分
  真实 schema 与占位。

OpenAPI 3.0 边界处理：

* `Option<T>` 的 `nullable` 加在字段节点上；`$ref` 无法与 `nullable` 并列时输出
  `{"nullable": true, "allOf": [{"$ref": ...}]}`。
* 带文档的 `$ref` 字段输出 `{"allOf": [{"$ref": ...}], "description": ...}`。
* `PagedResult` / `CursorPage` 的 `items` 保留字段描述（`Rows of this page`）。
* 枚举为 `{"type": "string", "enum": [...]}`。

## 3. 兼容性

* 加性变更：未 derive `WebxSchema` 的 DTO 输出与 2.13.0 相同（占位 + `$ref` 不悬空），
  新增的只有 `x-webx-placeholder: true` 标记；已 derive 的 DTO 输出真实字段。
* 请求侧 schema 生成路径不变（`WebxRequestMeta` 未改动）。
* 运行时零成本：`SchemaEntry` / `ResponseSchemaEntry` 只在生成 OpenAPI 文档时读取。

## 4. 边界与后续

* **外部类型**（`chrono::DateTime`、`uuid::Uuid`、`Decimal` 等）：框架不新增第三方
  依赖，也不为它们提供隐式 impl。下游用 newtype + `#[derive(WebxSchema)]`，或手写
  `impl WebxSchema for MyType { fn definition() -> SchemaNode { ... } }`（手写 impl 若
  覆盖 `schema_name()` 需要自行注册组件，建议 newtype 派生）。
* **泛型 DTO 内联**：`struct Envelope<T> { ... }` 派生的 schema 在使用点展开为对象，
  不生成 `Envelope_T` 之类的组件名。
* **内部标记枚举**：服务端若使用 `#[serde(tag = ...)]` 的内部标记枚举，当前不支持；
  需要时以 `oneOf` 单独设计，不在本批范围。
* **验证约束**：`#[validate]` 等校验规则尚未映射到 `minimum` / `maxLength` 等 JSON
  Schema 约束，后续按需扩展。

## 5. 验收

* `crates/core` schema 单测：标量/容器/信封形状、自引用、`Option` 必填与 nullable。
* `crates/macros` 单测：serde 重命名算法、字段省略、flatten、transparent、枚举值、
  编译期错误信息。
* `crates/openapi/tests/schema_test.rs`：组件注册、同名类型隔离、自引用环、flatten
  `allOf`、框架信封展开、未注册类型占位兼容、所有 `$ref` 可解析。
* `crates/webx/tests/openapi_schema_test.rs`：derive + 路由宏 + 生成器端到端，并用真实
  `serde_json::to_value` 输出的键与组件 `properties` / `required` / 枚举值对账。