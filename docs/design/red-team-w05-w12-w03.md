# 红队审查记录 — W-05 PDP 重试 / W-12 生命周期收尾 / W-03 mTLS 延后

> 基线：`1b56e4c`，worktree `w05-w12-w03-gaps`。
> 审查轴：默认行为零变化、2.x 兼容性、失败路径、密钥脱敏、指标基数、测试可靠性。
> 结论先列：W-05 完成（重试默认关闭）；W-12 完成（warmup 钩子 / draining 指标 / 适配器齐备构建测试 / 基线校验定位复核）；W-03 mTLS 热加载延后 W-13，不伪造实现。

## 1. 默认行为零变化

| 项 | 核查 | 结论 |
| --- | --- | --- |
| W-05 重试 | `HttpAuthorizationClient.retry` 默认 `None`；`retry_budget` 为 `None`；循环内 `policy.map(...).unwrap_or(false)`、预算 `unwrap_or(false)`。未注入策略时只发一次请求，退避/预算/单飞语义与基线一致。 | 通过 |
| W-12 warmup | `HostBuilder.startup_warmups` 默认空 `Vec`；`run()` 空列表跳过循环，不 spawn 钩子、不引入延迟。 | 通过 |
| W-12 draining gauge | 无注册 `IMeter` 时回退 `NoopMeter`，不产生任何序列；构建期不物化零值 gauge 序列，服务中读 0，仅在停机桥内置 1。 | 通过 |
| W-03 | 本切片未新增任何运行时 TLS 路径；既有连接器仍 `with_no_client_auth()`。 | 通过 |

## 2. 2.x 兼容性（API 只加不改）

- W-05：未改公开方法签名；`AuthorizationHttpConfig` 未新增字段（保持既有结构体字面量可构造），重试策略保存在 `HttpAuthorizationClient` 私有字段并经 `HttpAuthorizationClient::with_retry_policy(Option<RetryPolicy>)` 注入；`AccessCheck` 未加公开字段。
- W-12：新增公开 trait `IStartupWarmup`（加性端口）与 builder 方法 `add_startup_warmup`；`Host` 新增两个私有字段，无公开字段、无公开 enum 变体。既有结构体字面量 / 构造路径不受影响。
- W-03：未给公开 `HttpClientOptions` 追加公开字段；未改动既有连接器构造。
- 无新增 crate、无新传输、无第三方依赖膨胀。

## 3. 失败路径

### W-05 重试分类

- **不重试**：`401 / 403` 及其余 `4xx`、`5xx`（除可重试集合）、被拒目的地、畸形答案、超大响应体、协议错误（`Protocol`）、编码失败（`Encode`）。
- **循环前短路**：熔断打开、密钥解析失败（`Secret`）在进入重试循环前直接 fail-closed，绝不触网。
- **可重试**：连接建立失败（`Connect`）、超时（`Timeout`）、`408 / 425 / 429 / 502 / 503 / 504`，且按策略 `RetryClass` 与令牌桶预算判定。
- **预算 / 上限**：尝试次数受 `max_attempts` 约束；令牌桶耗尽即停止重试并记一次熔断失败；成功后回补预算。
- **不缓存失败**：任何失败都不进决策缓存，下次检查重新请求；单飞只共享在飞结果，不持久化错误。
- **fail-closed 语义保持**：可重试集合耗尽后仍返回 503，永不变 Allow；403/超时/连接失败在框架 `Error` 上 `status_code()` 归 503（测试断言以此为准）。

### W-12 启动 / 停机

- warmup 失败：回滚状态到 `Built`、解除 run guard、返回 `Err`，与既有 hosted-service 失败路径一致；探针保持 503。
- 已启动的 hosted service 由既有 guard / 停止路径回收；warmup 钩子不持有 DbContext 等作用域资源（与后台服务同一约束）。
- draining 只置标志与 gauge，不阻断在途请求；在途 HTTP / SSE / WS 仍走既有排空预算。

### W-03 边界

- 明确不做：匿名连接降级、跳过证书校验、回退内存密钥、“换了但不生效”的空转轮换接口。

## 4. 密钥脱敏

- W-05：`AuthorizationHttpConfig` 的 `Debug` 对策略字段脱敏；解析出的 bearer 不进 Debug / 日志 / 错误文案；密钥缺失错误不携带上游 URL 或响应体。
- W-12：warmup 钩子名仅作诊断，要求短且不含秘密；启动横幅 / 探针明细不输出 token、地址或内部拓扑秘密。
- W-03：私钥、断言、签名不进 Debug / 日志（既有 private_key_jwt 路径保持）；W-13 验收需覆盖路径 / 权限 / 解析错误不泄露密钥内容。

## 5. 指标基数

| 指标 | 类型 | 标签 | 基数核查 |
| --- | --- | --- | --- |
| `host_draining` | gauge | 无 | 固定单序列；不按租户 / 节点 / 主体拆分。 |
| `pdp_checks_total` | counter | `outcome ∈ {allow, deny, error, stale_allow}` | 固定枚举，无 tenant/subject/permission 原值。 |
| `pdp_cache_hits / misses / stale_allows` | counter | 无 | 无高基数标签。 |
| `pdp_breaker_state` | gauge | 无 | 0 closed / 1 open / 2 half-open。 |

未注册 meter 时全部走空操作；不新增带动态键（kid、issuer、tenant、subject）的标签。

## 6. 测试可靠性

- 全部走脚本化 `FakeHttp` / 内存 meter / 测试时钟，无真实网络、无外网；退避在测试策略内置零（`base_delay=0`、`max_delay=0`、`jitter=false`），避免睡眠抖动。
- W-05 覆盖：连接瞬态恢复、可重试 503 / 429（含 `Retry-After: 0`）恢复、尝试上限耗尽 fail-closed、0% 预算不重试、403 不重试、密钥解析失败不触网；失败不缓存、Deny 不缓存、熔断快速拒绝、单飞合并由既有用例覆盖。
- W-12 覆盖：warmup 执行在探针通过前；失败 warmup 中止启动；`host_draining` 0→1 且单序列；Distributed / Kubernetes 经最小 fake 适配器构建通过；缺失适配器仍一次列全。
- 探针 / 停机测试沿用既有 `find_free_port` + 轮询等待健康探针的模式；失败 warmup 的 `ERROR` 日志是预期分支，不是测试告警。

## 7. 延后项与风险

- **W-03 mTLS 客户端证书热加载 → W-13**：`HttpClientOptions` 公开字段冻结、连接器在 `HttpClient::new` 一次性构建且无换配置接缝；热轮换需要内部可热快照身份 + 按握手读取快照的连接器，属传输生命周期改造，超出本切片并与“不新增传输”约束冲突。W-13 落地时再补：轮换后新连接生效、加载失败保留旧证书不中断在途、路径/权限错误不泄露密钥、接缝加性且默认 off。
- **`validate_process_baseline` 不接入通用启动守卫**：默认 standalone 保留 auto workers，通用守卫会拒绝这一旧默认；该校验保持显式三进程 profile 检查（部署测试 / 运维校验调用）。构建路径上的分布式守卫是共享适配器探测，`DeploymentSection::violations()` 是构建期纯配置校验器。
- 风险：W-12 warmup 钩子若在内部做阻塞 IO，会推迟启动探针；文档已要求钩子为短任务 / 异步编排，复用框架端口取作用域资源。
