# 红队审查记录 — W-14 可观测与审计 / D-04 启动报告

> 基线：`9c4480a`，分支 `w14-observability-audit`。
> 审查轴：默认行为零变化、2.x 兼容性、秘密脱敏、指标基数、背压与失败路径、攻击面与残留风险。
> 结论先列：指标契约化、`webx.outbound` span、baggage 白名单、有界审计队列与 D-04
> 启动报告均为加性实现；默认路径行为与基线一致；秘密明文不进指标 / 日志 / 报告 / span。

## 1. 默认行为零变化

| 项 | 核查 | 结论 |
| --- | --- | --- |
| 指标契约表 | 只在 core 侧新增静态契约表与测试；既有 `IMeter` 端口、MemoryMeter 行为、`/metrics` 渲染路径未改。旧指标名称与输出保持不变。 | 通过 |
| Baggage | 白名单默认为空，入站 `baggage` 头全被丢弃；未注册 `with_baggage_keys` 时，出站不注入任何 baggage。与基线（不传 baggage）一致。 | 通过 |
| 出站 span | `webx.outbound` 为 DEBUG 级别；默认 INFO subscriber 不创建 span，热路径只做调用点兴趣检查。既有重试 / 超时 / 熔断语义不变。 | 通过 |
| 审计 sink | 默认 `NoopAuditSink`；未注册实现时不创建记录、队列或 worker。`IAuditSink` 是新增端口，既有业务路径不依赖它。 | 通过 |
| 启动报告 | 报告在装配期生成、warmup 后输出；不阻塞启动、不改变探针转 200 的时机。无注册探针等场景只产生告警条目，不报错。 | 通过 |

## 2. 2.x 兼容性（API 只加不改）

- 新增公开端口 / 类型：`IAuditSink`、`AuditRecord`、`BoundedAuditSink`、
  `BoundedAuditSinkConfig`、`AuditDropPolicy`、`redact_record`、`redact_value`、
  `is_sensitive_key`、`BaggageWhitelist`、`Baggage`、`ParsedBaggage`；
  `RequestContext` 增加 `baggage()` 访问器与 `run_with_trace_and_baggage` 作用域方法，
  旧 `run_with_trace` 委托为 None 兼容。
- 既有公开 struct 未加公开字段；既有公开 enum 未加变体。`RequestTracing` 仍只有原字段
  `pub log_all`（baggage 白名单由新增 `RequestTracingWithBaggage` 承载），`Host` 新增私有
  `startup_report` 字段，经 `startup_report()` 只读访问。
- 未新增第三方传输 / SHM / RPC；client 仅补 `tracing` 依赖（workspace 既有）。
- dix 侧 D-04 模型与渲染已在 rust-dix main（commit `5293f20`）合并，本切片不修改 dix。

## 3. 秘密 / 敏感信息泄露面

### 3.1 审计记录脱敏

- 敏感键整值替换为 `***`；覆盖 token、secret、password、passwd、cookie、authorization、
  auth、api_key、apikey、access_key、refresh_token、client_secret、private_key、jwt，
  以及 `_key` / `_token` 后缀、`secret` 前缀。
- 非敏感键的值与 `detail` 文本抹除 Bearer 令牌、三段式 JWT、Cookie 赋值。
- 测试 `redact_masks_sensitive_keys_and_embedded_secrets` 断言 `api_key`、
  `authorization` 被整值替换，Cookie 形态串被打码，非敏感值保留。

### 3.2 启动报告指纹

- 秘密来源只记录来源标签与可选截断 SHA-256 指纹（`sha256:<16 hex>`），不复制明文。
- 测试 `plaintext_secret_is_absent_from_json_and_summary` 断言明文既不出现在 JSON，
  也不出现在 `log_summary()`；指纹存在。
- 来源标签只含槽位（`jwt:secret` / `jwt:file:<file>` / `jwt:none`），不放密钥内容；
  文件路径属于配置元数据，不计为秘密，但接入时应评审路径是否泄露内部拓扑。

### 3.3 Span / 指标 / 日志

- `webx.outbound` span 字段只有 `client`（静态命名）、`attempt`、`outcome`、
  `retry_reason`；不记录请求体、响应体、URL 查询串或认证头。
- 指标标签白名单不含 `tenant_id`、`user_id`、`subject`、`request_id`、`trace_id`、
  `key_id`、`session_id`、`ip`、`path`、`url`、`email`、`token`、`secret`、
  `authorization`、`cookie`；契约测试 `labels_are_allowed_and_not_blocked` 强制。
- 审计记录的 `actor` / `tenant` / `trace_id` / `resource` 是关联标识，不进指标标签。

### 3.4 Baggage 泄露面

- 闭默认白名单 + 对数 / 键长 / 值长上限（16 / 64 / 128），剥离 `;properties`，
  序列化转义分隔符与控制字符。
- 会话 / 用户 / 租户 / 请求标识不得加入白名单；放行某个键前必须评审其携带内容。

## 4. 指标基数

| 指标 | 类型 | 标签 | 基数核查 |
| --- | --- | --- | --- |
| `webx_audit_events_total` | counter | `outcome ∈ {accepted, dropped}` | 固定枚举，无主体 / 租户原值。 |
| `webx_audit_queue_depth` | gauge | 无 | 固定单序列。 |
| `webx_client_calls_total` | counter | `client`, `outcome` | `client` 为命名客户端（低基数）；`outcome` 九值固定枚举。 |
| `http_route_requests_total` | counter | `route`, `status` | `route` 为匹配模板，超 512 个标签被丢弃；`status ∈ {2xx,4xx,5xx}`。 |

契约表覆盖出站客户端、协调平面、PDP、AI 网关、实时连接、HTTP RED、准入 / 传输、
事件传输与审计系列；未注册 meter 时全部走空操作，不物化零值序列。

## 5. 失败路径、背压与死锁

- **非阻塞契约**：`IAuditSink::record()` 入队或丢弃后立即返回；慢 / 失败的下游持久化
  隔离在 drain worker 内，不把成功业务操作转为失败。
- **背压**：队列满时按策略丢弃并计数（`webx_audit_events_total{outcome=dropped}`）；
  不阻塞调用方、不反压业务请求。`DropOldest` 逐出最旧腾位，仍计入 accepted。
- **锁纪律**：队列互斥锁只在入队 / 逐出临界区持有；深度与计数在锁外刷新。
  评审中发现并修复了一处非可重入互斥锁二次加锁自死锁（持锁内再次取队深锁），
  已改为先在锁内确定 outcome，锁外记录指标与深度。
- **worker 退出**：`shutdown()` 通知 worker 退出并排空剩余队列；`spawn` 的 worker 与
  sink 生命周期通过 `Arc` 共享。
- **启动报告失败**：报告生成不抛错阻断启动；JWT 密钥缺失走 `jwt:none` 标签，不记录
  空指纹。

## 6. 攻击面与残留风险

| 风险 | 缓解 | 残留 / 后续 |
| --- | --- | --- |
| 入站 baggage 注入恶意键值做日志 / 下游污染 | 白名单闭默认、长度与字符有界、序列化转义 | 放行键需应用逐键评审；框架不预判业务语义。 |
| 审计队列被高频事件打满 | 容量有界、丢弃计数、队列深度 gauge | 满队列丢弃不补偿；合规场景需接持久化 sink 并监控 `dropped`。 |
| 下游审计 sink 慢或挂死 | drain worker 隔离；业务路径不等待 | worker 内部阻塞未做超时 / 熔断（与下游 sink 实现责任相关）。 |
| 秘密经 detail 自由文本泄露 | 正则抹除 Bearer / JWT / Cookie 形态 | 正则不覆盖所有秘密形态；调用方仍不得把原始秘密放进 `detail`。 |
| 跨 broker 事件 trace 关联 | 进程内事件继承 ambient `RequestContext` trace_id；WS 由 `run_in_connection` 带 trace 作用域 | 跨 broker 的 `traceparent` 传输本轮未新增（无新传输 / 依赖），列入后续。 |
| OTLP 导出 | 保持 P2：框架不引入 OTel 依赖，经 Collector 拉取 `/metrics` 桥接 | 进程内 OTel exporter 未内置。 |
| 迁移版本 | 宿主配置节暂无迁移版本时报告 `None` | 接入 EF 迁移段后由宿主写入 `set_migration_version`。 |

## 7. 验收门禁

```text
cargo +1.99.1 fmt --all -- --check
cargo +1.99.1 clippy --workspace --all-targets -- -D warnings
cargo +1.99.1 test --workspace --lib
```

本轮实测：core 337 passed、host 142 passed、client+engine 99 passed；
workspace `--lib` 全绿；fmt 与 clippy `-D warnings` 干净。
