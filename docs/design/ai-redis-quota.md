# W-11 AI 聚合域：Redis 配额平面设计（`rust-webx-ai-redis`）

> 状态：实现完成（本迭代）。范围对应迭代计划 W-11；W-08（Redis 限流/原子预算
> 原语）、§5.7/R-10（配置/命令/决策/目录/管理面分区）与既有 `rust-webx-ai`
> 端口作为前置约束。`ai-sql` 维持条件项未实现；OTLP 及其余 P2 项不在本迭代。

## 1. 目标与边界

### 1.1 目标

- 新发布 crate `rust-webx-ai-redis`（目录 `crates/ai/redis`），提供分布式配额
  平面：`IQuotaStore` 的 Redis 实现，支持幂等预留/结算/释放/过期回收/对账语义，
  复用 W-08 的 Redis 原子预算 Lua 模式（hash tag、lease、TTL、服务端时间）。
- 配额维度作用域覆盖租户 / API key / 模型；指标为低基数（固定 `outcome` 标签）。
- 失败语义显式：默认 fail-closed；fail-open 为显式可选逃生门。
- 加性能力：公平/优先级（交互 > 批量）、远程策略版本化短 TTL + 事件失效、
  供应商 429/`Retry-After`/`x-ratelimit-*` 反馈与按端点退避、流式生命周期
  （超时拆分、心跳、断开取消、按实际用量结算）、多租户目录作用域、管理面/
  数据面分离。

### 1.2 非目标（本迭代不做）

- 不新增传输 / SHM / RPC；不引入新第三方依赖（复用 workspace 已有 redis、tokio 等）。
- 不把 Redis 塞进 `ai-core`：Redis 依赖只出现在新 crate。
- 不重写完整 HTTP 管理后台；管理面只给端口与最小逻辑，由宿主绑定自身受保护表面。
- 不改既有公开 struct 的字段、不改既有公开 enum 的变体；默认运行路径行为不变。
- 不实现 `ai-sql`；不接 OTLP；不做供应商 SDK 与 HTTP 引擎。

## 2. 依赖与装配

```text
rust-webx-ai-redis ──▶ rust-webx-ai      (端口 / 模型 / 错误类型)
                  ──▶ rust-webx-redis    (共享 RedisConnection)
                  ──▶ rust-webx-core     (IMeter 等)
```

`rust-webx-ai-redis` 不被伞 crate 或 `rust-webx-ai-gateway` 依赖；宿主在组合根显式
装配。发布顺序（`publish.sh` / `publish.yml` / `check-publish-order.py`）：
`rust-webx-redis` 与 `rust-webx-ai` 之后、`rust-webx-pay` 之前；与 `rust-webx-ai-gateway`
按依赖图正确排列（gateway 不依赖本 crate）。

## 3. 数据模型（Redis）

键的集群 hash tag 携带作用域，lease 与计数器共置同一槽位：

```text
{<prefix>aiq:<tenant>:<key>:<model>}:lease:<lease_id>   # 租约哈希
{<prefix>aiq:<tenant>:<key>:<model>}:active              # 在飞 lease 集合
{<prefix>aiq:<tenant>:<key>:<model>}:m:req:<minute>    # 分钟窗口请求数（TTL 120s）
{<prefix>aiq:<tenant>:<key>:<model>}:m:tok:<minute>    # 分钟窗口 token（TTL 120s）
{<prefix>aiq:<tenant>:<key>:<model>}:d:tok:<day>       # 日窗口 token（TTL 2d）
{<prefix>aiq:<tenant>:<key>:<model>}:conc               # 并发流数（持久）
{<prefix>aiq:<tenant>:<key>:<model>}:budget             # 已花费 micro-USD（持久）
```

策略缓存键：`{<prefix>aiq:policy:<tenant>:<key>:<model>}`（哈希：`limits_json` /
`version` / `expires_at_ms`）；全局版本键 `{<prefix>aiq:policy:version}`。

租约哈希字段：`tenant / key / model / reserved_tokens / reserved_cost / streams /
expires_at / settled / actual_tokens / actual_cost`。时间由 Redis `TIME` 提供，
避免调用方时钟漂移；窗口桶由服务端秒数取整。

## 4. 配额生命周期（Lua 单脚本）

一份 Lua 脚本覆盖 `reserve / settle / release / reclaim / snapshot`，检查与扣费在
同一原子单元内完成。

### 4.1 Reserve

1. lease 已存在 → 幂等重放，返回已预留的估算值，不二次扣费。
2. 先惰性回收 `active` 集合中已过期的 lease（并发槽位归还；估算额保留，保守口径）。
3. 读取当前窗口计数器，按策略限额校验：请求/分钟、token/分钟、token/日、并发流、
   预算；任一超限返回 `Exceeded`（维度 + 限额 + 重试提示）。
4. 通过后原子增量各计数器、SADD `active`、写租约哈希并设 TTL。

### 4.2 Settle（结算）

1. lease 不存在或已 `settled` → 幂等空操作。
2. 按 `实际用量 - 预留估算` 调整 token/预算计数器；并发槽位归还、移出 `active`；
   标记 `settled` 并记录实际用量/成本。重复结算不重复扣费。

### 4.3 Release（释放）

lease 不存在 → 空操作；否则按预留值回退 token/预算，归还并发槽位，删除租约。

### 4.4 Reclaim / Snapshot

- `reclaim_expired`：扫描 `active`，归还过期 lease 的并发槽位，返回回收数量。
- `snapshot`：返回分钟请求/token、日 token、并发、花费、在飞租约数。

## 5. 端口与实现映射

| 能力 | 端口（加性） | Redis 实现 | 说明 |
|---|---|---|---|
| 数据面配额 | `webx_ai::IQuotaStore` | `RedisQuotaStore` | reserve/settle/release，幂等 |
| 控制面对账/观测 | `IQuotaAdmin`（本 crate） | `RedisQuotaStore` | `reclaim_expired` / `snapshot`，与数据面分离 |
| 远程策略（异步） | `IAsyncQuotaPolicy`（本 crate） | `RedisQuotaPolicy` | 版本化短 TTL 缓存 + 显式失效 |
| 本地策略（同步） | `webx_ai::IQuotaPolicy` | `CachedQuotaPolicy` | 进程内 TTL 正缓存 + `invalidate/clear` |
| 供应商反馈 | 纯解析 + 注册表 | `ProviderBackoffRegistry` | 429/Retry-After/ratelimit 头，按端点退避 |
| 优先级 | `PriorityPolicy` + `FairnessGate` | `DefaultPriorityPolicy` | 默认全部交互型，调度行为不变 |
| 流式生命周期 | `StreamLifecycleConfig` / `StreamHeartbeat` / `UsageAccumulator` | — | 超时拆分、心跳、一次性按实际用量结算 |
| 目录作用域 | `TenantCatalogPolicy` | — | 租户模型白名单；无条目 = 全量放行 |

## 6. 失败语义

`QuotaFailureMode`：

- **`FailClosed`（默认）**：Redis 命令失败 → `QuotaError::Unavailable`（503），
  不放行未计量流量。
- **`FailOpen`（显式可选）**：后端故障期间绕过分布式配额；settle/release 尽力而为。
  仅在可用性优先于计量时显式开启；README 与类型文档标注风险。

指标：`ai_quota_ops_total{outcome}`，`outcome` ∈ `reserved / settled / released /
exceeded / unavailable / fail_open`，低基数。

## 7. 策略版本化与失效

`RedisQuotaPolicy` 读缓存：版本号与全局版本一致且未过期 → 命中；否则回源
`IAsyncQuotaPolicy`，写回缓存并记录版本与过期时间。

- `invalidate(key)`：删除单条缓存；`invalidate_all()`：INCR 全局版本，使全部
  旧副本失效。
- 事件失效入口是端口方法本身；不新增事件总线。宿主在既有 `IEventPublisher`
  收到策略变更事件后调用这些方法（本 crate 不订阅、不新建 bus）。

## 8. 反馈退避

- `parse_ratelimit_headers` 识别 `retry-after`、`x-ratelimit-remaining`、
  `x-ratelimit-reset(-after)` 及非前缀 `ratelimit-*`；非法值忽略，不致调用失败。
- 注册表按 `(provider, key_id, model)` 记录冷却：`Retry-After` 优先；否则指数
  退避（base 1s，cap 60s，连续 429 递增）。成功调用清零。单个被限流端点不拖垮
  健康端点，避免重试风暴。

## 9. 公平与优先级（加性）

`RequestPriority::{Interactive, Batch}`；`DefaultPriorityPolicy` 对所有 key 返回
`Interactive`，保持既有调度不变。`FairnessGate` 是纯判断：有交互型在飞等待时
批量型排队。把优先级接入 router/executor 排队是后续迭代；本 crate 只提供分类与
门控原语，不重排既有调用管线。

## 10. 流式生命周期

- `StreamLifecycleConfig` 拆分 headers / idle / overall 三段超时；
- `StreamHeartbeat` 记录最近活动（delta 或心跳），idle 窗口据此判定；
- `UsageAccumulator` 折叠用量，`finish` 幂等：断开后按已累计的实际用量结算一次，
  重复 finish 不重复扣费。

## 11. 管理面 / 数据面分离

数据面走 `IQuotaStore`（请求热路径）；对账、快照、回收走独立 `IQuotaAdmin`。
管理端点由宿主在自身受保护（认证/授权）表面绑定，本 crate 不提供 HTTP 路由、
后台页面或管理数据库表。

## 12. 红队审查

| 风险点 | 分析 | 缓解 | 残余风险 |
|---|---|---|---|
| 配额超卖 | 并发/预算/窗口校验与扣费在同一 Lua 原子单元；脚本内先回收过期 lease 再校验。 | 单脚本原子性；Redis 单线程执行 EVAL。 | 固定窗口在窗口边界可能双刷；与内存口径一致，非本迭代新增缺陷。 |
| 重复结算 | settle 先查 `settled` 标志；已结算 lease 重复结算为空操作，不二次调整计数器。 | 幂等标志 + 哈希记录实际值。 | 若 Redis 故障且 FailOpen，结算尽力而为，可能漏账（显式标注）。 |
| 租约过期与在途请求 | 崩溃后 lease 到期；并发槽位在下次同 key 操作或 `reclaim_expired` 时归还；估算额保留不退款（保守）。 | 惰性回收 + 控制面主动回收；TTL 可配。 | 在途请求时钟边界内槽位未即时归还；回收前该 key 并发受限。 |
| Redis 故障 | 默认 fail-closed 返回 503，不放大为未计量流量；连接管理器复用 W-08 模式。 | `FailClosed` 默认；`FailOpen` 需显式开启并文档化。 | FailOpen 部署下故障期计量失效；需运营监控。 |
| 429 重试风暴 | 按端点独立冷却，`Retry-After` 优先，指数退避封顶；成功清零。 | 端点粒度隔离；健康端点不受牵连。 | 上游共享配额（多 key 同账户）不会被本注册表感知；依赖响应头反馈。 |
| 跨租户串扰 | hash tag 含 `tenant_id`；策略缓存、目录白名单均按租户作用域。 | 键空间隔离；`TenantCatalogPolicy` 无条目才全量放行。 | 键前缀/租户注入由调用方保证；非法租户名不做字符过滤（端口边界）。 |
| 流式取消泄漏 / 重复结算 | 累加器 `settled` 一次性标志；断开后按实际用量结算；watchdog 分段超时。 | 幂等 finish；心跳/空闲/整体超时拆分。 | 执行器侧的断开取消链路沿用既有 `GatewayExecutor`；本 crate 提供原语，未改执行器。 |
| 键基数 | 计数器键按分钟/日桶自动过期；持久键仅并发与预算；指标标签固定。 | 窗口键 TTL；不把模型名/请求 id 作为指标高基数标签。 | 模型别名集合若无限增长会增加持久键；目录侧需管控模型注册。 |
| 策略缓存陈旧 | 版本号 + 短 TTL 双保险；显式失效 bumped 版本。 | `invalidate` / `invalidate_all`；TTL 兜底。 | 缓存写入与失效之间的短暂窗口最终一致；TTL 有界。 |

## 13. 测试与验证状态

- **离线单元测试**（`#[cfg(test)]`，已通过）：策略缓存命中/失效、退避解析与指数
  封顶、公平门控、超时拆分/心跳/一次性结算、目录白名单、键命名、限额 argv 映射、
  故障模式默认值。
- **Redis 活测试**（`tests/redis_quota.rs`，`WEBX_REDIS_URL` 门控）：预留/结算/释放
  幂等、并发超限与释放归还、过期 lease 惰性回收、租户隔离、策略缓存失效、快照与
  回收。**本机无 Redis，未实际运行**；无 broker 时测试提前返回并通过，未伪造结果。
- **门禁**：`cargo +1.99.1 fmt --all -- --check`、`cargo +1.99.1 clippy --workspace
  --all-targets -- -D warnings`、相关包测试（ai / ai-redis / redis / gateway，尽量全
  workspace）。

## 14. 后续（P2 / 条件项）

- `ai-sql`：条件项，本迭代未实现。
- 优先级接入 router/executor 排队；共享账户级限流反馈。
- OTLP 指标导出；管理面 HTTP 表面（宿主侧）。
