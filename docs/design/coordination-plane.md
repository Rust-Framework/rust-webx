# 协调平面：限流 / 原子预算 / fencing 租约 / 选主托管 / SingleFlight（W-08 / W-09）

> 对应定稿报告 `upstream-service-split-iteration-plan.md` 的 W-08、W-09，并为 W-11
> （AI 分布式配额）提供共用原子预算底座；风险条目 R-06、R-07。
> 基线：rust-webx 2.11.2。本文记录**设计决策、正确性边界与红队审查**，不是功能说明书。

## 1. 范围与落点

| 能力 | 核心端口（`webx_core`） | 进程内实现 | Redis 适配（`webx_redis`） | Host 装配 |
|---|---|---|---|---|
| 分布式限流（令牌桶 + 滑窗、加权、失败模式、规则源热更新） | `ICostRateLimiter`、`IRateLimitRuleSource`、`RateLimitRuleRegistry`、`RateLimitAlgorithm`、`RateLimitFailureMode`、`RateLimitLimits`、`RateLimitQuotaDecision` | — | `RedisRateLimiter` | 既有 `use_rate_limiter` 契约不变 |
| 原子预算（reserve / settle / release + 幂等 + TTL 回收） | `IAtomicBudgetStore`、`BudgetReservation`、`BudgetError` | `InMemoryBudgetStore` | `RedisBudgetStore` | — |
| fencing 租约 / 选主锁 | `IFencedLock`、`FencedLease` | `InMemoryFencedLock` | `RedisFencedLock` | `LeaderElectedService` + `HostBuilder::add_leader_elected_service` |
| SingleFlight | `ISingleFlight`、`FlightFactory`、`FlightValue` / `Shared<T>`、`flight_factory` | `InMemorySingleFlight` | `RedisSingleFlight` | — |

### 兼容性约束（2.x 只加不改）

- 既有 `IRateLimiter`、`IAdvisoryLock`、`AdvisoryLease` 的签名与字段**未改动**；新能力全部以
  新 trait / 新类型 / trait 默认方法叠加。`ICostRateLimiter` 的默认方法委托旧 `check`，既有
  限流器无需修改即可编译。
- 既有公开 struct 未加字段、既有公开 enum 未加变体；`RateLimitLimits` 含 `f64`，因此不
  派生 `Eq`。
- 默认零行为变化：不注册任何新端口、不开启 Redis 路径；只有显式构造并注入适配器后才生效。
- 未引入新的第三方依赖、未引入新传输/协议；Redis 实现复用既有 `RedisConnection` 与命令封装。

## 2. 关键语义

### 2.1 Redis 限流

- **两种算法**
  - 令牌桶：按 `rate_per_sec` 补令牌至 `burst` 上限，一次 Lua 原子扣减 `cost`；
  - 滑动窗口：先按分数剔除窗口外成员，`count + cost <= burst` 才准入，准入时写入 `cost` 个成员。
- **服务端时间防时钟漂移**：脚本内用 `redis.call('TIME')` 取 Redis 服务端毫秒时间戳，
  不调用方本机墙钟；节点间时钟偏差不会加宽或收窄窗口（与报告 §5「时钟偏移」口径一致：
  预算/本机单调钟用 `Instant`，限流/配额时间用 Redis `TIME`）。
- **集群 hash tag**：限流键为 `{prefix:rl:<key>}`，预算 lease 键与 subject 预算键共享
  `{prefix:budget}` 标签，fencing 键为 `{prefix:lock:<key>}`，同一资源的多键落同槽，
  避免 Cluster 跨槽访问。
- **失败模式**（`RateLimitFailureMode`）
  - `FailClosed`（默认）：后端不可达 → 拒绝（配额保护优先）；
  - `FailOpen`：后端不可达 → 放行（可用性优先）；
  - `DegradeLocal`：回退可选的进程内限流器；未注入本地回退时按 fail-closed 处理。
- **加权检查**：`check_cost(key, cost: u32)`；`check_quota` 返回配额快照（limit / remaining /
  retry-after / reset-after），供响应头映射。
- **配额响应头**：具备 `ICostRateLimiter`（`check_quota` 可出决策）时，既有限流中间件把
  `RateLimit-Limit` / `RateLimit-Remaining` / `RateLimit-Reset` 写入成功响应，429 另写
  `Retry-After`；普通 `IRateLimiter` 不挂任何 `RateLimit-*` 头，旧行为不变。
- **按租户覆盖 / 热更新**：`IRateLimitRuleSource::limits_for(key)` 每检一次解析；
  `RateLimitRuleRegistry` 用互斥锁保护覆盖表，可在运行期 `set_override` / `remove_override`。
  覆盖键只允许租户/路由/客户端标识等低基数维度，禁止放入请求 ID 或逐 caller IP。
- **指标基数**：可选 `IMeter` 只挂固定枚举标签 `outcome`（allowed / denied / closed / opened /
  degraded），序列数量不随 subject 数量增长。

### 2.2 原子预算存储

三态生命周期，禁止 check-then-charge 的超卖：

1. `reserve(subject, cost, lease_id, ttl)`：预扣估算额，幂等键 `lease_id` 绑定 TTL；
   同一 lease_id 重复 reserve 返回既有预订，不重复扣费。
2. `settle(lease_id, actual_cost)`：用真实成本替换估算额；重复 settle 只回显已记录成本，
   不能二次扣费。
3. `release(lease_id)`：退还估算额并释放槽位；对未知/已结算 lease 是幂等 no-op。

- **TTL 回收**：崩溃请求不能永久占槽。进程内实现惰性过期（下次访问该 subject 时清理），
  另提供 `purge_expired` 供后台扫描；Redis 实现 lease 键自带 `PEXPIRE`，并额外提供
  `RedisBudgetStore::reap_expired()` 与后台服务 `RedisBudgetLeaseReaper` 做主动扫描：
  只回收已过期且未结算的 lease，活跃/已结算条目保持不动，扫描幂等、单项失败跳过、
  连接故障按 `BudgetError::Unavailable` 上报。
- **保守会计口径**（与 AI 配额存储一致）：lease 过期后槽位释放，估算额保守保留，直到
  settle/release 对账。
- **错误分类**：`BudgetError::Exceeded`（限额拒绝，HTTP 429）、`Unavailable`（后端故障，
  503）、`Invalid`（请求非法，400）；`http_status()` 给出建议状态码。
- **Lua 原子性**：Redis 侧 reserve / settle / release 共用一份脚本，彼此互斥；重复 settle
  的 delta 在脚本内只应用一次。

### 2.3 FencedLease / IFencedLock

- 既有 `IAdvisoryLock` 保持不动；fencing 是**新端口**，避免给 `AdvisoryLease` 加字段。
- **单调 fencing token**：同一 key 每次成功 acquire 返回的 fencing 严格大于历史所有值，
  即使旧 lease 过期后被接管；进程内实现把计数持久化在独立映射中，release/过期后不复用旧号。
- **条件写防护**：业务写入携带 fencing token，后端条件写比较 `WHERE fencing < :token`
  拒绝过期持有者；lease 一旦丢失，继续写即不安全，调用方必须停止触碰受保护资源。
- **过期/接管不能释放新持有者**：renew / release 都先比对不透明 token；token 不匹配返回
  `false`，旧持有者无法延长或释放新持有者的锁。
- Redis acquire 脚本：键存在且 `PTTL > 0` 时，同 token 续约、异 token 拒绝；键过期后
  fencing 计数在旧值上 +1 落新持有者。

### 2.4 选主托管服务

- `LeaderElectedService` 包装一个既有 `BackgroundService`，只在当前 leader 上运行内层。
- **续期**：按 `ttl / 3` 间隔续约；续约失败（lease 过期、被接管、后端不可达）立即取消
  内层子任务并 join，内层循环停止。
- **非 leader 保持就绪**： follower 空闲等待，**不注册任何 readiness contributor**，
  与 W-12 `/health/ready` 契约空白兼容；非 leader 不拖垮就绪探针。
- **切换收敛 ≤ 2×TTL**：丢失 lease 后退避 `ttl / 3` 重新抢选；最坏情况切换在两个 TTL 内
  完成（报告 R-07 / §5 口径）。
- **lease 丢失即终态**：本次运行不再继续写受保护资源；重新抢选是新一轮 lease，不继承
  旧 fencing token。
- 装配入口 `HostBuilder::add_leader_elected_service(service, lock, key, owner, ttl)`，
  经既有 `BackgroundServiceSpec::with_factory` 注册为后台服务，未新增 DI 词汇。

### 2.5 SingleFlight

- **并发合并**：同一 key 在飞期间，后续调用者等待并共享生产者结果。
- **失败不缓存**：生产者出错清空在飞槽位，下一次调用重试，不继承陈旧失败。
- **完成后不记忆化**：singleflight 只合并在飞工作，不是缓存；成功结果不留存给后来者。
- **取消安全**：被取消的生产者不毒化槽位；槽位清空，下次调用重新开始。
- **Redis 实现边界**：共享 `IAdvisoryLock` + 本地 `ISingleFlight`。持有者计算结果；
  抢不到锁的节点回退本地合并。**只做互斥去重，不跨节点复制结果**——跨节点结果合并需要
  带序列化的共享结果缓存，超出本迭代范围。网络分区下降级路径可能重复执行 factory，
  因此 factory 必须幂等，对齐框架事件/outbox 的 at-least-once 约定。

## 3. 红队审查

| # | 攻击面 / 故障场景 | 缓解措施 | 代码落点 | 残余风险 |
|---|---|---|---|---|
| R1 | 节点时钟漂移导致限流窗口失真 | 脚本内一律用 Redis `TIME` 服务端时间；本机预算用 `Instant` 单调钟 | redis `rate_limit.rs` / `budget.rs` | Redis 主从切换瞬间 `TIME` 跳变，脚本内 `elapsed < 0` 已钳制为 0 |
| R2 | 续约竞争：旧 leader 续约与新 leader acquire 并发 | fencing 锁 token 比对；过期/接管后旧 token renew 必然失败；内层任务随失败取消 | redis `fencing.rs`；host `leader_elected.rs` | 旧 leader 在已丢失 lease 后、感知失败前的极短窗口内仍可能发写；该写必须由后端条件写（fencing 比较）拒绝 |
| R3 | 网络分区：leader 与 Redis 断开 | 续约失败即停内层；fail 策略按限流/锁端口显式配置；不静默继续写 | host `leader_elected.rs`；redis `fencing.rs` | 分区期间被隔离的一侧若续约超时，会按丢失处理；恢复后重新抢选，可能出现一次主备切换 |
| R4 | 锁过期后旧持有者继续写入（GC pause / 慢调度） | fencing token 单调递增；后端条件写拒绝旧 token；旧 token release 不能释放新持有者 | core `fencing.rs`；redis `fencing.rs` | 后端若未做 fencing 条件写，本层无法兜底；需在消费侧落实 `WHERE fencing < :token` |
| R5 | fencing 号复用（release/接管后旧号复活） | 计数独立持久化，跨 release/过期不回退；Redis 脚本在旧 fencing 上 +1 | core `fencing.rs`；redis `fencing.rs` | 进程重启后计数从 1 起；重启间隔内的旧 lease 已 TTL 过期，不构成活冲突 |
| R6 | 滑窗精度：边界成员重复/遗漏 | 先 `ZREMRANGEBYSCORE` 剔除窗口外，再 `ZCARD` 计数；窗口键 `PEXPIRE` 兜底清理 | redis `rate_limit.rs` `WINDOW_SCRIPT` | 成员分数用 `now` 拼接序号去重；同毫秒多成员靠 `:i` 序号区分 |
| R7 | Lua 原子性：脚本中途失败导致计数不一致 | 整段脚本在 Redis 单线程内原子执行；预算 reserve/settle/release 同一脚本；重复 settle 的 delta 只应用一次 | redis `budget.rs` `BUDGET_SCRIPT` | 脚本依赖的 Redis 命令语义随版本变化；未在真 Redis 上做集成验证（见 §5） |
| R8 | `degrade_local` 状态一致性：降级期间本地桶与远端配额脱节 | 降级只在后端故障时触发；本地回退是进程内有界桶；恢复后回到远端口径；指标单独记 `degraded` | redis `rate_limit.rs` `check_inner` | 降级窗口内多副本各自本地桶，聚合配额可能偏松；这是可用性换公平性的显式取舍 |
| R9 | 指标基数爆炸（把 tenant / IP / 模型名打进标签） | 指标只挂固定枚举 `outcome`；覆盖表键维度在文档中限定低基数；不记录敏感值 | redis `rate_limit.rs` / `budget.rs` | 业务侧若自定义 meter 标签需自行控基数 |
| R10 | 幂等键冲突：重复 reserve 被误判为既有预订 | lease_id 作为幂等键在 lease 映射中索引；重复 settle/release 均为 no-op；未知 lease 报错/空操作 | core `budget.rs`；redis `budget.rs` | 跨进程 lease_id 碰撞概率依赖生成方；端口不规定 lease_id 生成算法 |
| R11 | 选主服务在 follower 上误报不就绪 | follower 不注册 readiness contributor；不写入任何健康状态 | host `leader_elected.rs` | 若未来要暴露「是否 leader」指标，需另加显式 contributor，不复用就绪通道 |
| R12 | SingleFlight 失败结果被后续调用继承 | 出错即清槽；成功结果完成后也清槽，不做记忆化；取消不毒化槽位 | core `single_flight.rs` | Redis 路径在分区下可能重复执行 factory，要求 factory 幂等 |

## 4. 测试与门禁

### 已执行（本机，工具链 `cargo +1.99.1` / rustc 1.99.1）

- `cargo +1.99.1 fmt --all -- --check`：通过。
- `cargo +1.99.1 clippy --workspace --all-targets -- -D warnings`：通过。
- 单元/契约测试：
  - `webx_core`：319 passed（预算并发不超卖、幂等 settle/release、过期回收、fencing
    互斥/单调/旧持有者不可释放、singleflight 合并/失败不缓存/取消安全等）；
  - `webx_host`：139 passed（leader 运行内层、follower 空闲、租约丢失后内层停止）；
  - `webx_redis`：52 passed（键命名/哈希标签等编译期与内存断言）。

### 未做真 Redis 集成验证（明确声明）

本机无 Redis 服务，`crates/cache/redis/tests/coordination.rs` 中的 6 个活 Redis 用例
（预算幂等/超限、fencing 互斥单调、桶限流、滑窗配额、singleflight 合并）在未设置
`WEBX_REDIS_URL` 时 early-return，**未连接真实 Redis 执行**。Lua 脚本仅通过编译检查，
其运行期语义（脚本错误码、跨槽行为、TTL 清理）需要在带 Redis 的环境补跑：

```powershell
$env:WEBX_REDIS_URL = "redis://127.0.0.1:6379/"
cargo +1.99.1 test -p rust-webx-redis --test coordination
```

## 5. 限制与未完成项

- **Redis SingleFlight 不复制结果**：仅互斥去重；跨节点结果合并需共享结果缓存 + 序列化，
  列为后续迭代，不在本迭代扩张。
- **DB 租约表适配、租约任务队列端口**：报告 W-09 标注为 P1，本迭代未实现；当前 Redis
  适配器与进程内实现覆盖内存/Redis 两类后端。
- **W-11 AI 配额**：本迭代只交付共用 `IAtomicBudgetStore` 底座；公平/优先级、供应商 429
  反馈退避、流式分段结算等属于 W-11 范围，未在此落地。
