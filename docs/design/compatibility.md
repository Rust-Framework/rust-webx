# 兼容性政策（SemVer、N-2 升级、锁步版本）

> 当前发布 rust-webx 2.16.0；SemVer 门禁基线 v2.11.2。门禁在 `.github/workflows/ci.yml` 的
> `semver`、`upgrade`、`lint`（内部版本钉）三个 job。

## 1. 三条承诺

1. **公开 API 只加性演进**：2.x minor 不删除/改名公开项，不收紧泛型 bound，不移除
   auto trait，不给既有函数新增 `#[deprecated]`（会让下游 `-D warnings` 构建失败）。
   **2.9.1 是破坏性补丁（semver 例外）**：维护者决定把原计划的 3.0 契约迁移整体并入这个
   补丁发布，此后不再有独立的 3.0，恢复加性演进。同一次补丁里的例外面：
   - `Error` 变为 `rust_core::AppError` 的别名（2.9 的 enum 删除，模式匹配改访问器）；
   - 分页 / keyset / operation 契约改由共享 `rust-core` 提供（`webx_core::pagination` /
     `::keyset` / `::operation` 的历史模块路径保留为 re-export）；
   - `rust-webx-ef`（`webx_ef`）兼容壳删除（`map_ef_error` / `EfResultExt` 早已移除；持久化幂等
     改由端口实现提供，参考适配器在 `examples/adapters/idempotency/ef`，不随框架发布）；
   - `HostAppBuilder::use_options` → `options`，驼峰别名 `useOptions` 删除；
   - 2.x 兼容层整体删除（无别名）：`DeclaredRules` / `IDynamicAuthorizer::authorize_with_rules`
     → `authorize_with_declared_rules`；`ResourceAuthorization` / `IAuthorizationPolicy` /
     `authz::resource_auth_middleware` → `#[authorize]`（静态/动态）+ `IDynamicAuthorizer` +
     Handler 内 `require_owner` / `require_same_tenant`；`init_jwt_secret` / `jwt_secret()` →
     `ITokenIssuer` + `Jwt.SecretFile` / `register_with_options`；`RateLimit.TrustProxy` /
     `RateLimit.TrustedProxies` 与 `RateLimiter::with_trust_proxy` → `ClientInfo` 转发头信任键；
   - `SelectQueryBuilder` 的字符串排序 `order_by(&str)` / `order_by_desc(&str)` → `order_by_raw` /
     `order_by_desc_raw`（强类型 `order_by_field*` 仍是主入口）；
   - 健康检查与中间件注册 spec 化（`HealthCheckSpec` / `MiddlewareSpec` 成为唯一入口）；
   - `HostBuilder::add_authentication` → `use_authentication`；
   - 通知端口 `use_email_sender` / `use_sms_sender` → `use_email` / `use_sms`。

   逐条源码改动见
   [`upgrade-to-2.9.1.md`](../rust-webx/16-migration/upgrade-to-2.9.1.md)；门禁例外登记见 §3。
2. **内部 crate 锁步发布**：`rust-webx*` 之间使用**精确版本** `=x.y.z` 依赖，
   消费者无法解析出 umbrella 与子 crate 混版本组合。与 ORM/数据库耦合的持久化适配器不在发布序列里
   （`examples/adapters/*` 全部 `publish = false`）：它们是参考实现，可复制不可依赖
   （见 [端口与适配器归属](integrations.md)）。
3. **N-2 源码兼容**：同一份只使用 N-2 稳定 API 的应用源码，必须能同时编译
   针对 N-2 发布 `rust-webx = "=2.9.5"`（2.11.x 的 N-2）与当前工作区路径。

**补丁政策**：补丁版本（`x.y.z`）原则上只修 bug/安全问题——不删除或改名公开 API、不改默认值
与语义。任何例外必须同批在 CHANGELOG 标注 `behavior change`、给出迁移说明，并登记到 §3 与 §7
检查单。2.9.1 是已登记的破坏性补丁；**2.9.3 是已登记的行为变更补丁**（见 §3 第 7 条）；
**2.9.4 是加性能力 + 安全硬化补丁**（见 §3 第 8 条）；**2.9.5 是加性补丁**（见 §3 第 9 条）；
**2.10.0 是依赖对齐版本**（见 §3 第 10 条）；**2.11.0 是加性版本**（见 §3 第 11 条）；
**2.11.1 是 Fuzz 加固补丁**（见 §3 第 12 条）；**2.11.2 是 Fuzz 幂等性与依赖安全补丁**
（见 §3 第 13 条）；**2.16.0（M1 契约层）是加性契约版本**（见 §3 第 14 条）；**同一 2.16.0 窗口合并 M2 配置与组合点、M3 适配器与持久化产品化、M4 能力端口与工具链的加性补全**（见 §3 第 15、16 条）。

## 2. 门禁

### semver（对上一发布）

```text
cargo semver-checks --package rust-webx-core   --baseline-rev v2.11.1
cargo semver-checks --package rust-webx-engine --baseline-rev v2.11.1
cargo semver-checks --package rust-webx-host   --baseline-rev v2.11.1
cargo semver-checks --package rust-webx        --baseline-rev v2.11.1
cargo semver-checks --package rust-webx-oauth2 --baseline-rev v2.11.1
```

例外：`constructible_struct_adds_field = "allow"`（见 §3），以及 2.8.0 幂等值类型的
`struct_marked_non_exhaustive` / `enum_marked_non_exhaustive = "allow"`（同见 §3），
2.9.1 限流枚举/通知端口改名的两条 `allow` 已在 2.9.2 删除：semver baseline 当时前移到
v2.9.1（2.9.3 起为 v2.9.2，2.9.4 起为 v2.9.3），这些 2.9.1 例外不再参与门禁，只在 §3 留档。
2.11.0 曾以 2.10.0 发布提交 `a2eb750` 作为 baseline；2.11.1 使用 `v2.11.0` tag；2.11.2 起
使用 `v2.11.1` tag，并继续把 `rust-webx-oauth2` 纳入公开 API 门禁。

### upgrade（N-2 源码兼容）

`testing/upgrade-smoke/src/main.rs` 只用 N-2 稳定 API，分别在两个独立 workspace 编译。
N-2 基线随当前版本滚动：2.11.x 的 N-2 是 **rust-webx 2.9.5**。

```text
testing/upgrade-smoke/stable/Cargo.toml   → rust-webx = "=2.9.5"（固定 2.9.5 全套）
testing/upgrade-smoke/current/Cargo.toml  → rust-webx = { path = "../../../crates/webx" }
```

### 内部版本钉一致性

工作区所有 `path = "crates/..."` 内部依赖的 `version` 必须等于
`[workspace.package].version`；否则 CI 失败。

### 依赖重复（duplicate versions）

`cargo tree --workspace -d` 列出同一 crate 同时解析出多个版本的组。当前集合钉在
[`scripts/dependency-duplicates.baseline.txt`](../../scripts/dependency-duplicates.baseline.txt)，
每行 `crate@版本列表`，**只按 crate 名比较**：

- 出现基线外的新组 → `python3 scripts/check-dependency-dedup.py` 退出 1，`Dependencies
  (duplicate versions)` job 失败并打印组名；
- 某组收敛成单版本 → 通过并提示可收紧基线（`--update` 重写，禁止手工编辑）；
- 组内版本变化（例行升级）→ 通过，只打印 `~ crate: 旧版本 -> 新版本`。

脚本读 `cargo metadata --locked`：包集合与 `cargo tree -d` 相同，但包含所有目标平台的依赖，
不受被检查机器影响，所以同一份基线在 ubuntu runner 与开发者工作站上都成立（`cargo tree -d`
的行数更多，因为它把同一版本按依赖种类重复打印）。基线里保留一个分组等于承认这处分叉暂时
无法收敛：新增分组必须写清原因与收口计划，并在依赖收敛后同步收紧基线。

### 供应链与全量测试覆盖

| job | 覆盖 | 外部服务 |
|---|---|---|
| `Security Audit` | `cargo audit` 分别扫描根 workspace 与 `examples/adapters/Cargo.lock` | advisory-db（联网） |
| `Dependencies (duplicate versions)` | `cargo tree -d` + 基线门禁（只解析，不编译） | 无 |
| `Test (<os>)` | 根 `cargo test --workspace --locked`（默认特性）+ `examples/adapters`（`--locked`） | 无 |
| `Features (workspace --all-features)` | `cargo test --workspace --all-features --locked --no-fail-fast`（全特性整树测试） | 无 |
| `Real databases (idempotency store)` | adapters 的 `#[ignore]` 真库测试（PostgreSQL 16 / MySQL 8） | GHA service 容器 |
| `Broker adapters (redis/nats/rabbitmq/kafka)` | `scripts/test-brokers.sh`：四个适配器集成套件 | `docker-compose.brokers.yml` |
| `Examples (<app>)` | `examples/docbit` / `dmbit` / `imbit` 三个独立 workspace 的 `cargo test --workspace` | 无 |

适配器集成测试在 `WEBX_*_URL` / `RUST_EF_*_URL` 未设置时会静默跳过，默认特性下的
`cargo test --workspace` 因此无法证明它们：**"全量 test（含 broker）"的承载点是 `realdb` 与
`brokers` 两个 job**。nightly 的 `stability.yml` 保留同一套 broker 检查用于长跑回归；
打发布 tag 前这两个 job 必须为绿。特性策略：`Test (<os>)` 在三个 OS 上跑默认特性，
`Features (workspace --all-features)` 在 linux 上把整棵工作区的每个 target 用全特性跑一遍，
两处互补而不是互相替代。

## 3. 已知例外：幂等值类型的新增字段与 `#[non_exhaustive]`（配置 section / `IdempotentResponse`）、2.9.1 通知端口改名、`EmailMessage` 新字段、限流枚举新变体、2.9.3 行为变更、2.16.0 契约层新字段与错误信封省略

`constructible_struct_adds_field`、`struct_marked_non_exhaustive` 与
`enum_marked_non_exhaustive` 设为 `allow`，覆盖以下已文档化的 2.8.0 变更；第 7 条不靠 lint
`allow`，按 §1 补丁政策登记：

1. **配置 section**（`ServerSection`、`JwtSection`、`IdempotencySection` …）是 serde DTO：
   文档化构造路径是 `Default` + `appsettings.json` / `APP__*`，不是结构体字面量。
   因此新增配置开关对文档化用法是加性的。下一破坏性版本一次性为配置 section 加
   `#[non_exhaustive]`（配迁移指南），随后删除该部分例外。
2. **2.8.0 的 `IdempotentResponse`** 新增 `headers`（缓存响应的可重放响应头），只破坏
   结构体字面量构造；同时与 `IdempotencyLease`、`IdempotencyBegin` 一起标记
   `#[non_exhaustive]`，以便 2.x 内继续加入状态/元数据而不再产生破坏性版本。
   CHANGELOG `[2.8.0]` 的 Breaking 段给出迁移写法：`IdempotentResponse` 用
   `::new(status, content_type, content_encoding, body)` + `.with_headers(..)` 构造，
   `IdempotencyLease` 用 `::new(token)`，`match IdempotencyBegin` 补 `_` 通配分支。
   `IIdempotencyStore` 仍保持对象安全，新增的租约方法都有默认实现。
   该部分与配置 section 同窗口在下一破坏性版本复核收口。
3. **2.9.1 通知端口改名**：`HostBuilder::use_email_sender` / `use_sms_sender` 删除，改为
   `use_email` / `use_sms`（参数类型本来就是 `Arc<dyn IEmailSender>` / `Arc<dyn ISmsSender>`，
   名字与 `use_clock` / `use_meter` / `use_session_store` 同形）。维护者决定**不给兼容别名、
   不走弃用窗口**，因此一个补丁版本里出现了公开方法移除——这与 §1 的加性承诺相悖，作为已登记
   例外处理：

   - 影响面：只有通知端口的两个 builder 方法；DI 注册方式、「默认不注册发送器」契约、
     `InMemoryEmailSender` / `InMemorySmsSender` 全部不变；
   - 迁移：调用点改一个标识符，见 CHANGELOG `[2.9.1]` → Breaking 与 `deprecations.md`；
   - 门禁：`inherent_method_missing` 的 `allow` **只写在 `crates/host/Cargo.toml` 的
     `[package.metadata.cargo-semver-checks.lints]`**，`rust-webx-core` / `rust-webx-engine` /
     `rust-webx` 仍保持完整的方法移除检测；
   - 锁定：`crates/webx/tests/notifications_test.rs` 覆盖 `use_email` / `use_sms` 的注册与捕获；
   - 收口：`semver` job 的 baseline 前移到 v2.9.1 之后，该条目与 crate 级 `allow` 一并删除。

4. **2.9.1 `EmailMessage` 新增 `from` / `reply_to` / `headers`**（上游反馈 §7）：邮件发送器需要
   按租户/品牌选发件人、设置 `Reply-To`、附加 `List-Unsubscribe` 等头。只破坏**结构体字面量**
   构造；文档化构造是 `EmailMessage::new(..)` + `with_from(..)` / `with_reply_to(..)` /
   `with_header(..)`。`validate()` 同时校验地址与头（拒绝 CRLF/控制字符注入）。
   CHANGELOG `[2.9.1]` → Breaking 给迁移写法，`constructible_struct_adds_field` 的全局允许在
   `Cargo.toml` 注释里登记为第三种用例。

5. **2.9.1 `RateLimitRoute` 新增 `Pattern`、`RateLimitSubject` 新增 `Composite`**（上游反馈 §5）：
   - 这两个仍是公开 enum，新增变体意味着下游**穷举 `match`** 需要补通配分支；这是 2.x 加性
     承诺的登记例外，`crates/core/Cargo.toml` 里以 `enum_variant_added = "allow"` 限定在
     `rust-webx-core`，baseline 前移后删除；
   - `Error` 已不是 enum：2.9.1 的 `Error::too_many_requests(secs, msg)` /
     `Error::conflict_retryable(msg)` 是 `rust_core::AppError` 的**构造器**（不是新变体），
     不产生本例外；`Error` 的稳定面是构造器 / 访问器 / code 注册表，见
     [`app-error-migration.md`](app-error-migration.md)；
   - 行为不变的部分：`RateLimitRoute::Exact/Prefix/Any` 与 `RateLimitSubject::{Ip,User,Tenant,ApiKey}`
     的匹配/键派生不变，新增分支只是让模板与组合主体可用；`Pattern` 只实现路由语义的文档化子集；
   - 迁移：限流规则按需改 `RateLimitRoute::pattern(..)` / `RateLimitSubject::Composite(..)`，旧的
     exact/prefix 规则不需要改；429 的等待值改用 `Error::too_many_requests(secs, msg)`，"等待
     冲突方完成可重试"的 409 改用 `Error::conflict_retryable(msg)`；
   - 锁定：`crates/core/src/rate_limit.rs` 单测 + `docs/design/error-codes.md`
     的码表一致性测试。

6. **2.9.2 加性补丁的字段（结构体字面量构造受影响）**：`WebSocketLimits` 新增 `session_revalidation`（用 `Default` + `.with_session_revalidation(d)` 构造）；`RedisEventsOptions` / `NatsOptions` / `RabbitMqOptions` 新增广播通道字段（serde 默认值，配置绑定属加性；字面量构造请用 `Default` + `with_*`）。本版不删除 API、不改默认行为，不需要迁移；`constructible_struct_adds_field` 的全局允许已在根 `Cargo.toml` 登记。

7. **2.9.3 行为变更补丁的登记**：`cargo-semver-checks` 对 v2.9.2 只报告新增项（不改签名），
   涉及**运行期默认行为、启动校验口径与内部数据布局**，因此不新增 lint `allow`，而是按
   §1 补丁政策登记、在 CHANGELOG 标 `behavior change` 并给迁移说明。逐项：
   - **`RedisEventsOptions::start_id` 默认值 `"$"` → `"0"`**：新建 consumer group 时重放
     stream 保留历史，避免"事件已发布、消费组尚未创建"的启动窗口丢事件。既有 group 上该值被
     Redis 忽略；需要"只看新消息"时显式设 `"$"`。迁移：确认 handler 幂等（at-least-once），
     边界与运维窗口见 [known-boundaries.md](known-boundaries.md) C1-02 / C4-03。
   - **保留实时扇出事件 handler 启动 fail-closed**：应用对 `RealtimeFanoutEvent` /
     `RealtimeUserFanoutEvent` 写 `#[handler]` 时，host **构建期失败**（此前 inventory 注册
     可能静默替换框架 DI 桥接、导致跨节点扇出丢失）。迁移：删除自定义保留事件 handler，
     自定义跨节点事件改用独立 `IEventRequest` 类型；**不要手工 DI 注册**保留事件的
     `IEventHandler`——它不在该 inventory 校验范围内，会与框架 DI handler 同时执行（双投递，
     见 C1-09）。
   - **`add_redis` 启动校验的分类**：只对**确实无法工作的配置**硬失败（URL 空/不可解析、
     `events.stream`/`events.group` 为空、`start_id` 非法且含首尾空白或数字段溢出 `u64`）；
     2.9.2 会 clamp 的数值（`max_len`/`read_count`/`block_ms`/`claim_idle_ms`/
     `max_deliveries = 0`）继续接受、只 warn，`dead_letter_stream == stream` 也只 warn
     （死信禁用）——升级不会因为一句可 clamp 的配置直接启动失败（见 C1-03）。
   - **`PresenceMember::key()` 格式变更**：由裸分隔符拼接改为长度前缀身份编码（id 内含分隔符
     不再与另一个三元组碰撞）。它只承诺同一身份稳定，**不承诺跨版本字面格式**；把 `key()`
     当展示串或持久化键的应用需自行迁移（见 C1-11）。
   - **Redis presence key 布局迁移**：ZSET member 由整段 `PresenceMember` JSON 改为稳定身份
     `[user_id, connection_id, node_id]`，成员载荷（含 `joined_at`）移入
     `{prefix}:members:{scope}` HASH。2.9.2 旧 JSON member 仍可读，升级窗口 ≤1 TTL 收敛，
     见 [known-boundaries.md](known-boundaries.md) C1-10 / C4-02。

需要保持字面量构造的结构体（如 `ProblemDetails`）由
`crates/webx/tests/api_stability_test.rs` 锁定字段集合。

8. **2.9.4 加性能力 + 安全硬化补丁的登记**：`cargo-semver-checks` 对 v2.9.3 只报告新增项
   （`JwtKeySet`/`JwtSigningKey`、`Jwt.JwksSources` 等配置字段、`IClientCredentials`、
   `IAuthorizationClient`、`ISessionStore::supports_refresh_family_revocation`、
   `IJwtKeyResolver::resolve_bound`，全部带默认实现或为 serde 字段）。三项运行期收紧按 §1
   补丁政策登记（CHANGELOG 标 `behavior change`）：
   - **`TokenClaims::extra` 不再能注入 `iss`/`aud`/`nbf`**：这三个 claim 由 issuer 拥有，即使
     未配置 `Jwt.Issuer`/`Jwt.Audience` 也会被剥离。迁移：不要通过 `extra` 传这些键；需要
     `iss` 时用 `Jwt.Signing.Issuer`（多 issuer）或自定义 `ITokenIssuer`。
   - **多 issuer 配置的启动校验收紧**：`Jwt.Jwks`（单份共享 JWKS）与多值 `Jwt.Issuers` 同配，
     或 `Jwt.Algorithms` 含 `HS256` 且 `Jwt.Issuers` 多值，现在**启动失败**（此前能启动但无法
     表达 per-issuer 信任）。迁移：每个 issuer 配一条 `Jwt.JwksSources`，并使用非对称签名。
   - **JWKS 文档内重复 `(kid, alg)` → 503**（此前取第一个匹配）：轮换期同一 `kid` 的双 key 必须
     改用新 `kid`；多 key 文档里的空 `kid` 条目被跳过。
   其余为纯加性：F1 非对称签发/JWKS 发布、F2 多 issuer/scope、F3 client credentials、F4 PDP
   端口与安全硬化（F3 缓存上界、F3/F4 端到端 deadline、F1/F2 来源绑定）。

9. **2.9.5 加性补丁的登记**：`cargo-semver-checks` 对 v2.9.4 只报告新增项——声明式校验的规则集
   从 4 条扩到 22 条，逐条 `message` / `message_key` 文案覆盖（后者经宿主 `IStringLocalizer`
   解析），body 内嵌对象的 `#[validate(nested)]` 校验；`Binder` 新增 `with_localizer` /
   `localize` / `child` / `validate_nested`，`RequestModel` 新增带默认实现的 `validate_bound`，
   `DispatchRuntime` 新增 `with_localizer` / `localizer`，`ParamConstraint` 新增 `MultipleOf` /
   `Pattern` / `Enum` / `Items`（core 的 `enum_variant_added = "allow"` 覆盖）。`pattern` 在编译期
   用与运行期相同的 `regex` 引擎校验（含大小限制）。无删除、无默认行为变更、无迁移。

10. **2.10.0 依赖对齐发布**：把 `IServiceResolverExt::resolve_arc` 调用对齐 rust-dix 1.2 的
    `resolve`，并把依赖收紧为 `rust-dix = "1.2"`、`rust-ef = "2.10"`。webx 自身不删除或改名
    公开 API；下游若直接调用 rust-dix 的旧方法，按 CHANGELOG `[2.10.0]` 的 Migration 同步升级
    rust-dix。此版本没有新增 lint `allow`，只记录依赖级迁移说明。

11. **2.11.0 加性版本**：`rust-webx-oauth2` 新增 `wechat::mini`
    （`WechatMiniConfig` / `WechatMiniClient` / `MiniIdentity` / `ERROR_INVALID_CODE`，并从
    `wechat` 与 crate 根重导出），`OAuth2Provider::wechat()`（网页扫码）不变；
    `webx_core::error` 与 `webx` 额外重导出 `ErrorKind`。`invalid_code` 是适配器自有协议码，
    不进入通用 `ERROR_CODES`（见 [error-codes.md](error-codes.md) §4）。无删除、无默认行为
    变更、无迁移。

12. **2.11.1 Fuzz 加固补丁**：`sanitize_file_name` 在截断后的保留名规范化阶段可能追加 `_`，
    使 200 字节上限被突破且结果不幂等；现重新截断并归一化，保证结果 ≤200 字节且幂等。
    无公开 API 变更、无迁移。同步刷新独立 `fuzz/Cargo.lock`，CI lint 与 `publish.sh` 以
    `--locked` 校验它；新增稳定回归测试与 fuzz 语料种子。

13. **2.11.2 Fuzz 幂等性与依赖安全补丁**：`sanitize_file_name` 归一化时同时裁剪尾部 Unicode
    空白与点，修复 `"_\u{a0}.\u{a0}."` 这类输入二次清洗仍会变化的问题（幂等）；并将
    `p256` 0.14 的传递依赖 `ecdsa` 锁文件推进到 0.17.1，覆盖 RUSTSEC-2026-0675。
    无公开 API 变更、无迁移。新增第二个 fuzz 崩溃种子。

14. **2.16.0（M1 契约层）加性契约补全的登记**：`cargo-semver-checks` 对 v2.15.0 只报告
    新增项，以下三处语义面按本节既有口径登记（`constructible_struct_adds_field` 的全局 allow
    见根 `Cargo.toml`）：
   - **公共 struct 加字段**：`PaymentEvent` 新增 `provider_refund_id` / `merchant_refund_id` /
     `provider_dispute_id`（`#[serde(default, skip_serializing_if = "Option::is_none")]`）；
     `UsageEvent` 新增 `capability` / `reservation_id` / `charge_id` / `meters`
     （`#[serde(default)]`，`None` 与空 map 省略）。既有字段、JSON 既有键、`new()` 与 builder
     全部不变；旧事件 JSON（无新字段）反序列化兼容；只破坏结构体字面量构造，文档化构造是
     `PaymentEvent::new(..)` / `UsageEvent::new(..)` + `with_*`。字段语义见
     [ai-contracts.md](ai-contracts.md)（`UsageEvent`）与 [payments.md](payments.md) §6.3.1
     （`PaymentEvent` 事件引用）。
   - **`OpenAiErrorBody.param` 缺省 wire 变化**：`param: None` 由 `"param": null` 改为省略
     `param` 键（OpenAI 官方响应同样省略可选字段，OpenAI SDK 都按可选字段解析）。
     `OpenAiErrorBody.kind` / `code` 由 `&'static str` 放宽为 `Cow<'static, str>`（只放宽，
     静态字面量调用点无需修改）。`new()` / `with_path_prefix()` / `write()` / `matches()` /
     `from_error()` / `from_status()` 签名与内置分类表不变；新增 `OpenAiError::custom`、
     `IOpenAiErrorMapper`、`OpenAiErrorWriter::with_path_prefixes` / `with_mapper`（mapper 返回
     `Some` 时优先于内置映射，返回 `None` 回落内置映射）。迁移：若有逐字节响应快照断言，改为
     断言 `param` 键不存在。
   - **`OpenAiErrorWriter` 保持 `UnwindSafe` / `RefUnwindSafe`**：`IOpenAiErrorMapper` 以
     `UnwindSafe + RefUnwindSafe` 为 supertrait，新增 `mapper: Option<Arc<dyn IOpenAiErrorMapper>>`
     字段不改变 writer 的 auto trait（无需 `AssertUnwindSafe` 兜底）；`new()` / builder /
     `write()` 签名不变。
   - **新增公开枚举**：`AiCapability` / `MeterUnit` 为 `#[non_exhaustive]`，下游 `match`
     必须保留 `_` 分支；`Rounding` 为三态普通枚举（`#[default] Ceil` / `HalfUp` / `Floor`）。
     `StaticCostTable::with_rounding` 未调用时保持历史逐桶 `ceil` 语义（`ModelPrice::cost_micros`）
     字节级不变，只有显式 opt-in 才切换到聚合舍入（`ModelPrice::cost_micros_with`）。
   - **纯加性（无例外）**：`ISecretWriter` 写端口、`FileSecretStore::read_only` +
     `ISecretWriter` 实现、`SecretMaterial` / `SecretFile::{load_or_create, load_existing}`、
     `AesGcmSecretProtector::from_key_dir`；`ISecretStore` 保持只读、签名未动，
     `FileSecretStore::new(root)` 语义不变（仍可写）。`from_key_dir` 的自动生成只适用于单实例
     首次引导，多实例须预置同一密钥环（见 [secrets-rotation.md](secrets-rotation.md) §2.4）。

15. **2.16.0（M2 配置与组合点）加性契约补全的登记**：
   - **AI 网关组合点（纯加性）**：`GatewayPrincipal` / `IGatewayPrincipalResolver` /
     `IdentityPrincipalResolver`（`rust-webx-ai`）；`IApiKeyClaimsPolicy` /
     `DefaultApiKeyClaimsPolicy` / `StoreApiKeyValidator::with_claims_policy`；
     `OpenAiWireOptions` / `AiGatewayOptions`；`AiGatewayOptionsHostBuilderExt::add_ai_gateway_with`
     （独立加性扩展 trait；`AiGatewayHostBuilderExt` 维持 2.15 表面，只含 `add_ai_gateway`）；
     `OpenAiSseEncoder::with_options`。`add_ai_gateway(executor)` 与 `AiGatewayOptions::default()`
     逐帧等价 2.16，默认 claims 投影逐字段等于 2.16；`#[fromclaim]` 字段仍为 `IdentityUser`
     （没有新路由、没有第二路由器）。`GatewayPrincipal::require_tenant()` 与 resolver 投影失败
     使用既有框架错误模型 `webx::Error`（缺租户 → `Error::forbidden`，403），不新增
     `GatewayError` 变体。规则详见 [ai-contracts.md](ai-contracts.md) §5。
   - **支付配置 schema（纯加性）**：`ConfigFieldKind` / `ConfigSecretClass` / `ConfigFieldSchema` /
     `ConfigSchema`（`rust-webx-pay`）；`IPaymentProviderBuilder` 新增带默认实现的方法
     `config_schema`（默认空 schema，既有自定义 builder 零改动）/ `validate_settings` /
     `assemble_settings` / `validate_constraints`；`PaymentProviderBuilders::{schema,
     validate_settings, assemble_settings}`。6 家适配器 `build()` 改为先按 schema 补默认值再反序列化
     （默认值与 serde 默认一致，行为不变）；未知键保留、`null` 等同缺失；错误只含字段路径、不回显值；
     schema 不含 label/help/文案。详见 [payments.md](payments.md) §6.4.2。
   - **支付健康探测端口（纯加性）**：`IPaymentProviderHealthProbe`、`ProviderHealth`、
     `Payments::provider_health`；`IPaymentProvider::health_probe()` 默认返回 `None`（既有实现者零
     改动）。`None` = 显式不支持（2.17：Stripe / PayPal 支持；alipay / wechatpay / adyen / square
     显式不支持）。`validate()` 仍绝不联网。详见 [payments.md](payments.md) §6.8。
   - **支付缓存失效受控入口（纯加性，含一处修正）**：`PaymentConfigChange`、
     `IPaymentInvalidationObserver`、`InvalidationReport`、`Payments::apply_config_change`、
     `Payments::with_invalidation_observer`；`invalidate` / `invalidate_provider` / `clear` 签名不变
     并委托新入口。修正：`invalidate_provider` 现在会对每个被驱逐 scope 调用
     `IPaymentServiceFactory::invalidate`（2.16 不调用），自持缓存的工厂按 scope 收到通知；该修正
     只影响工厂的通知次数，不影响缓存命中语义。详见
     [payment-runtime-factory.md](payment-runtime-factory.md) §10。

16. **2.16.0（M3 适配器与持久化产品化 / M4 能力端口与工具链）加性补全的登记**：
   - **rust-ef 适配器家族进入发布线（纯加性）**：`rust-webx-ef-migrations`（`SqlDialect` /
     `SqlScript::{shared, per_dialect, for_dialect}` / `SqlMigration { id, description, up, down }` /
     `MigrationError` / `MigrationSet::{new, push, with, ids, len, is_empty, get, write_to(root, dialect)}`，
     `write_to` 按方言物化脚本）；
     `rust-webx-idempotency-ef`、`rust-webx-auth-ef`、`rust-webx-pay-ef`、`rust-webx-outbox-ef`、
     `rust-webx-readiness-ef` 由未发布参考适配器转为发布成员（包名、lib 名、表名不变：
     `webx_outbox` / `webx_inbox` / `webx_idempotency` / `auth_refresh_tokens` / `auth_sessions` /
     `payment_webhook_inbox`）；新增 `rust-webx-ai-quota-ef`（`EfQuotaStore` / `EfQuotaOptions` /
     `MIGRATIONS`，表 `ai_quota_counters` / `ai_quota_leases`）。每家 crate 暴露
     `pub const MIGRATIONS: &[SqlMigration]`（id：`0001_outbox_init`、`0010_idempotency_init`、
     `0020_auth_init`、`0030_pay_webhook_inbox_init`、`0040_ai_quota_init`）。详见
     [ef-adapters.md](ef-adapters.md)。
   - **rust-ef 迁移 CLI/库（新增 crate）**：`rust-webx-ef-migrate`（lib `rust_webx_ef_migrate`，
     bin `webx-ef-migrate`）：`MigrateRequest` / `MigrateReport` / `MigrateError` / `run`；
     `--check` 优先、`--apply` 受 check 门控；退出码 0 / 1 / 2；`--format json` 单对象输出。
     依赖 rust-ef 2.14.0 迁移 API。详见 [ef-migrate.md](ef-migrate.md)。
   - **AI 配额租约（纯加性）**：`IQuotaStore::reserve_idempotent(request, idempotency_key)` 为带
     默认实现的加性方法（未覆写时 fail-closed `QuotaError::Unavailable` 503；`MemoryQuotaStore` /
     `EfQuotaStore` 覆写；空 key 返回 `QuotaError::Invalid` 400），`ReserveRequest` 保持 2.15
     形态（字段与 `new` / builder 不变，可继续字面量构造；无幂等键字段/builder 残留）；
     `IAsyncQuotaPolicy`（`async fn limits_for(&self, &QuotaKey) -> Result<QuotaLimits, QuotaError>`）、
     `CachedQuotaPolicy`（`new` / `refresh` / `cached` / `invalidate` / `invalidate_all`）、
     `DEFAULT_LEASE_TTL` 重导出。`IQuotaPolicy` / `IQuotaStore` 既有方法签名不变。详见
     [ai-contracts.md](ai-contracts.md) §6。
   - **AI 非 chat 能力端口（纯加性）**：`IEmbeddingService` / `IFimService` / `IMediaService` /
     `IBalanceProbe` 及各自请求/响应类型（私有字段 + builder）；`CapabilitySet` /
     `ICapabilityProfile` / `CAPABILITY_PORTS` / `AiServiceRegistry`；`AiCapability` 增
     `ALL`、`bit`、`from_bit`。**`GatewayError` 不新增变体**：未注册服务 = 注册表 `None`（fail-closed），
     错误信封复用既有 `NoProvider` 与 `Provider(InvalidRequest | Unsupported)`。详见
     [ai-contracts.md](ai-contracts.md) §7。
   - **支付对账端口与三态结算模型（纯加性）**：`SettlementKind`、`SettlementStatus`
     （`Pending` / `Settled` / `Failed` 三态）、`SettlementRecord`（私有字段 + builder）、
     `SettlementRecordBuilder`、`SettlementQuery`、`SettlementBatch`、`ISettlementSource`、
     `ReconcileOptions`、`MatchVerdict`、`SettlementDiffField`、`SettlementDiff`、
     `ReconciliationItem`、`ReconciliationReport`、`reconcile`。既有事件/状态枚举与
     `IPaymentProvider` 不变；2.16 不提供渠道适配器实现。详见 [payments.md](payments.md) §6.9。
   - **对象存储可选能力（纯加性，默认实现）**：`ListPage`；`IObjectStore::presign_get`（默认 `None`）、
     `IObjectStore::list_prefix`（默认 501 `not_implemented`，fail-closed）；`UploadId::{new, as_str}`。
     既有实现者零改动。新增 crate `rust-webx-storage-s3`（`S3Options` / `S3ObjectStore` /
     `S3Transport` / `S3Clock` / `SystemClock`）。详见 [storage-s3.md](storage-s3.md)。
   - **`rust-webx-build` exclude 过滤（纯加性）**：`Builder::exclude(pattern: impl Into<String>) -> Self`
     （可多次累积；`*` 不跨 `/`、`**` 任意深度、`?` 单字符；`\` 与前导 `/` 归一）；未调用
     `exclude` 时生成结果字节级不变；`embed_assets(dir)` 签名不变。

**2.16.0 对 v2.15.0 的 `cargo-semver-checks` 实测**（cargo-semver-checks 0.51.0，`--baseline-rev v2.15.0`）：
30 个既有库 crate `no semver update required`（0 failure）；`rust-webx-macros` 无库目标（proc-macro）
跳过；9 个新发布 crate（`ef-migrations` / `ef-migrate` / `outbox-ef` / `readiness-ef` /
`idempotency-ef` / `auth-ef` / `pay-ef` / `ai-quota-ef` / `storage-s3`）在 v2.15.0 无发布基线。
无失败项、无例外登记；`rust-webx-ai` 与 `rust-webx-ai-gateway` 各 199 项检查全部通过。

## 4. 边界约定：rust-ef 错误映射

`rust-ef` 是 Web 无关的 ORM：2.6 起它不再提供 `webx` feature，也不依赖 `rust-webx`。
2.9.1 起持久层错误到应用错误的翻译**归 rust-ef 自己的边界**：`rust-ef` 2.9.1 实现
`impl From<EFError> for rust_core::AppError`，handler 直接 `?`：

```rust
// Handler：不再需要适配层函数，`?` 直接产出 webx::Error（= rust_core::AppError）
let blogs = ctx.set::<Blog>().query().to_list().await?;
```

`rust-webx-ef`（lib 名 `webx_ef`）已在 2.9.1 **删除**（不再有兼容重导出），因此错误映射侧不需要
任何 crate：

- `map_ef_error`、`EfResultExt`（`.map_ef()`）与固定文案的 `DETAIL_*` 常量随该 crate 一起消失；
  历史 `webx_ef::*` 与 `webx_ef::idempotency::*` 路径**没有替代别名**；
- 新代码的依赖目标：

| 需求 | 依赖 |
|---|---|
| 持久层错误 → `AppError` | 不需要额外 crate；用 `rust-ef` 的 `From<EFError> for AppError`（2.9.1 起） |
| 持久化 `Idempotency-Key` store | 框架端口 `IIdempotencyStore`；持久化实现由下游提供，2.16.0 起官方实现为发布 crate `rust-webx-idempotency-ef`（`crates/ef/idempotency`） |

配对发布：2.9.1 时是 **rust-ef 2.9.1 → rust-webx 2.9.1**（历史顺序）；当前 2.16.0 按
`rust-ef` 2.14 配对验证（发布顺序为
**rust-ef 2.14 → rust-webx 2.16.0**）。workspace 依赖写
`rust-ef = "2.13"`（semver 范围，已含 2.13.x / 2.14.x，本版按 2.14.0 验证），不收紧为精确 pin——
否则在 ORM 发布前 `Cargo.lock` 不可解析。

> **2.12.0 的影响（"bootstrap 幂等"）**：rust-ef 2.12 让 `bootstrap()` 先内省当前库、
> 只创建缺失的表/索引/外键，重复调用为 no-op，已有表与数据保持不变；模型后续新增的实体/
> 索引会在下次启动补齐。对 webx 的实际影响是**启动初始化更简单**：`examples/dmbit` 的
> 启动服务不再需要自己判断"空库才 bootstrap"，`examples/docbit` 的无条件 bootstrap 重启
> 也安全；webx 持久层表名/结构无变更，适配器示例无 SQL 文本断言。已有表的列结构升级仍走
> `ctx.migrate(..)` / 运行时 diff，bootstrap 不会改已有表。

- 不在 `rust-webx-core` / umbrella 增加 `ef` feature 或可选 `rust-ef` 依赖。即使
  默认关闭，也会把 ORM 概念带进 core 的 feature 图与发布清单，破坏“小核心”边界。
- 不启用 `rust-ef` 的 `features = ["webx"]`，不恢复历史上的 `webx-core-shim` 兼容层或
  `[patch.crates-io]`。
- 应用侧不写 `impl From<EFError> for webx::Error`（孤儿规则），也不重复实现映射：边界转换
  由 rust-ef 提供，应用只写 `?`。

`From<EFError> for AppError` 的分类契约（推导权威见
[`app-error-migration.md`](app-error-migration.md) §5，唯一分类源是
`rust_ef::database_error_is_transient`；本版按 rust-ef 2.12 配对验证）：

| `EFError` | HTTP | `AppError`（构造器） | 客户端可见 detail |
|---|---|---|---|
| `NotFound` | 404 | `not_found` | 业务文案（原样） |
| `ModelValidation` | 400 | `validation` | 业务文案（原样） |
| `ConcurrencyConflict` | 409 | `conflict` | 业务文案（原样） |
| `Query`、`TypeConversion` | 400 | `validation` | 固定文案（不回显 SQL/列名） |
| `UniqueViolation` | 409 | `conflict` | 固定文案（不回显 constraint/table） |
| `Connection`、`Transaction` | 503 | `unavailable` | 固定文案、可重试 |
| `Database` 的瞬态条件（`SQLSTATE` 08/40/57P0*、SQLite `busy`/`locked`、MySQL 1205/1213） | 503 | `unavailable` | 固定文案、可重试 |
| `Database`、`Migration`、`Configuration`、`Provider`、`ChangeTracking`、`Other` | 500 | `internal(operator)` | 无（`public_detail() = None`，原文与 source 链只进日志） |

瞬态判定由 rust-ef 读 `DatabaseErrorInfo` 的 `sqlstate`/`code` 完成：provider 只把唯一约束提升为
`UniqueViolation`，其余驱动错误都以 `Database` 上报，应用侧不再需要 `code == 5/6` 或
`"database is locked"` 之类的前置判断。

运行期 DI 解析失败不属于持久层：`impl From<rust_dix::RdiError> for AppError` 把失败转成
`di(operator)`（500、`public_detail()` 为 `None`、容器消息只进运维日志），端口实现里
`scope.get_owned()?` 直接可用，应用不再需要本地 `map_di_error`。

5xx 的原文与 `source` 链进 `internal(operator)`，`public_detail()` 为 `None`，由
host 写入日志。新增 rust-ef 变体走同一隐藏 500 分支，升级依赖不会扩大客户端可见
信息。参考实现见 `examples/docbit` / `examples/dmbit` 的 handlers（持久层调用直接 `?`，
不再有 db 映射 helper 文件）。

若未来确需框架级的 ORM 桥接，也只能作为**下游数据适配**（参考实现放在 `examples/adapters/`，
`publish = false`），不能进入 core/umbrella——本仓始终零 ef 依赖，也不允许 ORM → Web 框架。

### 配对验证（pairing verified）的证据边界

发布顺序：2.9.1 时为 **rust-ef 2.9.1 → rust-webx 2.9.1**；当前 2.16.0 为
**rust-ef 2.14 → rust-webx 2.16.0**（见上）。发布前用本地 rust-ef
checkout 做编译级配对验证：

```bash
# 在 rust-webx 仓库根执行；RUST_EF_PATH 指向本地 rust-ef 仓库根。
RUST_EF_PATH=/path/to/rust-ef bash scripts/check-pairing-rust-ef.sh
```

脚本在临时目录生成 `[patch.crates-io]`（只把 `rust-ef` / `rust-ef-sqlite` 指向
本地源码树，其余依赖仍走 crates.io），先对齐根 workspace 的 `Cargo.lock` 再执行
`cargo check --workspace --locked`；EF 参考适配器自 2.9.1 起位于独立 workspace
`examples/adapters/`（`publish = false`，不是发布物），因此改用
`cargo test --manifest-path examples/adapters/Cargo.toml -p rust-webx-idempotency-ef` 验证；两个 lockfile
退出时都恢复原状，不污染工作树。CI 的可选 `pairing` job 只在配置了
`vars.RUST_EF_PATH`（自托管 runner 上已有 checkout）或
`vars.RUST_EF_REPO`（+ `RUST_EF_REF` / `rust_ef_ref` dispatch 输入，由 job 自行
checkout）时运行；未配置时打印 notice 并跳过，不阻塞普通 PR。

**"pairing verified" 只证明**：给定的 rust-ef 源码树能让 rust-webx 根工作区与 `examples/adapters`
工作区编译通过，并让参考适配器的测试通过。**不证明**：crates.io 上已发布
制品可下载/可解析、该 rust-ef 树自身的 semver 门禁、也不覆盖真 PostgreSQL/MySQL
（由 CI 真库 job 覆盖）。发布记录里写证据时应同时记录 rust-ef 的 commit/tag 与
rust-webx 的 commit，例如 "pairing verified: rust-ef@<sha> × rust-webx@<sha>"。

在 rust-ef 2.14.0 上线 crates.io 之前，`Cargo.lock` 允许继续解析到已发布的旧版本（保持可构建）；
rust-ef 发布后、给 rust-webx 打 tag 前，执行 `cargo update -p rust-ef --precise 2.14.0`
（`rust-ef-sqlite` / providers 同步），确认 `cargo tree -i rust-ef` 只有 2.14.0，再提交锁文件。

## 5. 弃用政策

- **2.x 不新增 `#[deprecated]`**：等价做法是"文档标注 + 迁移指南 + 兼容层"。2.x 里唯一用过这条
  路的是 2.5 的 `init_jwt_secret` / `jwt_secret()` shim，它已在 2.9.1 随其余兼容层一并删除
  （登记见 [`deprecations.md`](deprecations.md)），因此当前没有存活的文档标注兼容层。
- **3.x 起**：窗口 ≥2 个 minor（N 标记 → 最早 N+2 移除），每项必须在 CHANGELOG、
  迁移指南和 rustdoc 三处给出替代 API；运行时行为不变；锁步 crate 一起弃用。
- 登记表见 [`deprecations.md`](deprecations.md)。

## 6. 语义稳定面

以下内容在 2.x 内**只加不改**；任何行为变更必须在 CHANGELOG 标注 `behavior change`
并提供 opt-in 开关：

| 面 | 具体内容 |
|---|---|
| HTTP 错误 | `ProblemDetails` 字段与语义、`code`/`status` 映射、`WWW-Authenticate` 行为 |
| 绑定/路由 | 绑定失败 400/415 语义、`#[frompath]`/`#[fromquery]`/`#[fromclaim]` 规则、路由优先级 |
| 中间件 | `IMiddleware` 的 `invoke`/`after`/`ControlFlow` 语义与 `Next` continuation |
| 实时 | WS 帧协议、关闭码 1000/1001/1008、`WebSocketLimits` 默认值 |
| 观测 | 指标名与标签（`http_requests_total`、`realtime_*`、`media_*`）、`/metrics` 文本格式 |
| 配置 | `AppOptions` 键名、`APP__Section__Key` 覆盖规则、`Jwt.SecretFile` 优先级 |
| 端口 | `IObjectStore`/`IMediaPlaneAdapter` 方法语义、`RealtimeFanoutEvent` 事件名 |

运行期边界（广播 at-most-once、Redis 续传只按条数物理保留、presence 计数口径等）不属于
`behavior change` 承诺范围，唯一台账见 [known-boundaries.md](known-boundaries.md)。

2.9.3 登记的行为变更（§3 第 7 条）只涉及 Redis 适配器默认值、保留事件装配与 presence
内部 key 布局，不改上表的公开语义面；升级窗口见
[known-boundaries.md](known-boundaries.md) C4。

## 7. LTS 与发布检查单

- 支持窗口：当前 minor 全程支持；N-1、N-2 只接收安全与关键缺陷修复。
- LTS 分支：每个 stable major 的最后一个 minor 建 `lts/<major>.<minor>`，维护 12 个月，
  只接受 backport 的安全/文档/兼容修复。
- 补丁版本原则上只修 bug/安全问题，不删 API、不改默认值、不改语义。已登记的例外：
  **2.9.1 是破坏性补丁**（见 §1）；**2.9.3 是行为变更补丁**（§3 第 7 条：`start_id`
  默认值、保留事件 handler fail-closed、presence 身份/key 布局）；**2.9.4 是加性能力 +
  安全硬化补丁**（§3 第 8 条：`extra` 不能注入 `iss`/`aud`/`nbf`、多 issuer 配置收紧、
  JWKS 重复 `kid` 拒绝）；**2.9.5 是加性补丁**（§3 第 9 条：校验规则与文案扩展，无迁移）；
  **2.10.0 是依赖对齐版本**（§3 第 10 条：rust-dix 1.2 / rust-ef 2.10，无 webx 公开 API 变更）；
  **2.11.0 是加性版本**（§3 第 11 条：微信小程序客户端，无迁移）；
  **2.11.1 是 Fuzz 加固补丁**（§3 第 12 条：文件名清洗边界修复，无迁移）；
  **2.11.2 是 Fuzz 幂等性与依赖安全补丁**（§3 第 13 条：尾随空白/点幂等修复与 ecdsa 0.17.1，
  无迁移）。
- 跨 minor 升级零代码改动（N-2 冒烟门禁）；跨 major 提供迁移指南与弃用窗口。

```text
□ CI 全绿（tests/clippy/fmt/MSRV/audit/dedup/features/docs/coverage/benches/alloc/semver/realdb/brokers/examples/upgrade）
□ CHANGELOG 含迁移说明（弃用/行为变更）
□ 行为变更已登记（§3 + CHANGELOG `behavior change`）并有升级窗口口径：2.9.3 的 `start_id`
  默认值、保留事件 handler fail-closed、presence 身份/key 布局（窗口见 known-boundaries C4）；
  2.9.4 的 `extra` 保留 claim 剥离、多 issuer 启动收紧、JWKS 重复 `kid` 拒绝（§3 第 8 条）
□ 启动校验只对不可工作配置硬失败：2.9.2 可运行的 clamp 数值（`max_len`/`read_count`/`block_ms`/
  `claim_idle_ms`/`max_deliveries = 0`）保持可用（仅 warn），`dead_letter_stream == stream` 仅 warn
□ 配对 ORM 已先行发布（rust-ef x.y.z → rust-webx x.y.z；当前 rust-ef 2.14 → rust-webx 2.16.0；`rust-ef = "2.13"` 范围覆盖 2.13.x / 2.14.x，不收紧为精确 pin）
□ 配对验证已跑：`RUST_EF_PATH=… bash scripts/check-pairing-rust-ef.sh`（或 CI `pairing` job）通过，证据边界见 §4
□ semver-checks 对上一发布通过（例外仅 §3）
□ N-2 冒烟通过（testing/upgrade-smoke；2.12.x 的 N-2 = rust-webx 2.10.0）
□ cargo audit 0 漏洞（根 + `examples/adapters/Cargo.lock` 两个 lockfile）+ 依赖重复基线通过 + 内部版本钉一致
□ LTS backport 只含安全/关键缺陷修复
```

## 8. 例外维护与本地运行

新增 `cargo-semver-checks` 例外必须：在本文档记录原因/影响面/收口版本；用
`api_stability_test` 锁定文档化构造路径；指定负责人与移除检查项。

```text
cargo semver-checks --package rust-webx-host --baseline-rev v2.11.1
cargo build --manifest-path testing/upgrade-smoke/stable/Cargo.toml
cargo build --manifest-path testing/upgrade-smoke/current/Cargo.toml
```
