# 一致性与事件：Outbox Broker Relay、Inbox、分区有序、DLQ（W-07 / W-15 / E-07）

> 能力包 `pkg-consistency`（对应计划 §8.2）。框架侧契约/派发器/内存实现落在
> `crates/outbox`；发布型 rust-ef 参考适配器落在 `crates/ef/outbox`
> （`rust-webx-outbox-ef`，`publish = false`）。本文是该包的唯一权威设计落点，
> 代码/测试/CHANGELOG 三方名字一致。

## 1. 目的与范围

把“业务提交”与“事件外发”用事务一致性绑定：

- **Outbox 生产者**：业务写与 outbox 行同一事务提交，事件外发与否由业务提交决定；
  派发器按租约 claim、指数退避、死信，保持既有语义。
- **Broker relay 发布模式**：派发器除进程内 handler 分发（Local）外，可改为把已
  claim 的行发布到注册的 `IEventPublisher`（Broker）。**默认仍是 Local**，旧行为不变。
- **Inbox 端口**：`IInboxStore` 支持同事务 claim → 处理 → commit；重复投递效果一次；
  提供内存实现与可复用契约测试；与现有 `IEventPublisher`/outbox 衔接，不新增传输、
  SHM、RPC 或额外第三方依赖。
- **分区有序**：按 `partition_key` 保证同 key 串行、不同 key 可并行，并发受上限约束。
- **DLQ 端口 + 受保护重放**：死信存储端口；重放必须经过授权闸门，框架不提供无保护
  公开接口，也不默认暴露 HTTP 路由。

### 1.1 明确不做（边界）

- 不新增消息传输、共享内存（SHM）、自研 RPC、第二套事件总线；复用现有 `IEventPublisher`
  端口与既有 broker 适配器。
- 不在框架层实现 NATS JetStream 式消费组/持久流语义（计划 P2）；本包只提供端口、
  租约、退避、死信、分区有序与事务衔接。
- 框架不替业务保证 handler 幂等：投递语义为 **at-least-once**，副作用必须可重放。
- 适配器不随 crates.io 发布：下游服务把 `rust-webx-outbox-ef` 复制进自己仓库，
  改名/实体/迁移归下游所有；框架从不把它解析为外部依赖。

## 2. 分层与端口归属

| 层 | crate | 职责 | 不得依赖 |
|---|---|---|---|
| 框架契约 | `rust-webx-outbox`（`crates/outbox`） | `IOutbox`、`IInboxStore`、`IDeadLetterStore`、`IReplayAuthorizer`、`EventEnvelope`、`OutboxDispatcher`、`InboxProcessor`、`KeyedRelay`、内存实现、契约测试套件 | rust-ef、host、broker SDK |
| 参考适配器 | `rust-webx-outbox-ef`（`crates/ef/outbox`） | outbox/inbox/死信表实体、`enqueue_outbox*`、`claim_inbox/commit_inbox/release_inbox`、`add_outbox_ef` 三端口注册、事务示例与集成测试 | 业务路由/业务规则 |

命名遵循端口规范：trait 一律 `I<名词>`，实现类型不带 `I`；业务只依赖 `Arc<dyn I…>`。
2.x 公共 API 只加不改：未给既有公开 struct 加字段、未给公开 enum 加变体；分区键经新类型
`PartitionedOutboxEntry` 与新方法 `IOutbox::claim_partitioned` 传递，relay 配置经新类型
`OutboxRelayOptions` 与新注册入口 `add_outbox_with_relay` 接收。`OutboxEntry` /
`OutboxRecord` / `OutboxOptions` 字段集合与基线完全一致，不登记 semver 例外。

## 3. 生产者：同事务入队

适配器侧 `OutboxDbContextExt` 在调用方自己的 `DbContext` 上 **attach** outbox 行；
提交点由调用方的事务决定，失败事务不留 outbox 行。

- `enqueue_outbox(&event)`：生成 UUID，返回 id；
- `enqueue_outbox_with_id(id, &event)`：确定性 id，生产者重试幂等——重复 INSERT 报
  `UniqueViolation`，调用方可视为“已入队”；
- `enqueue_outbox_wire(id, event_name, payload_json)`：已编码 wire 事件；
- `enqueue_outbox_wire_partitioned(..., partition_key)`：带分区键。

校验在入队前完成：id 1–36 字符、event_name 1–128 字符、payload ≤ 1 MiB、分区键
1–128 字符；大对象落对象存储，入队只放引用。

## 4. 消费者：Inbox claim → 处理 → commit

### 4.1 端口语义

`IInboxStore`：

- `claim(consumer, event_id, lease_secs, now) -> InboxClaim`
  - 未占用（或租约已过期）→ `Started`，调用方跑 handler 后 `commit`；
  - 已提交，或仍被活跃租约占用 → `Duplicate`，跳过；
- `commit(consumer, event_id)`：成功后标记已提交；迟到的 commit 与不存在的行均为 no-op；
- `release(consumer, event_id)`：释放租约，供失败后的重投重试；已提交行保持已提交；
- `purge(before)`：删除早于 `before` 的已提交行；pending / 在途行保留。

`(consumer, event_id)` 对必须唯一：两个并发 claim 不能同时返回 `Started`。适配器
靠唯一约束 + CAS 更新保证；内存实现靠互斥锁保证。

### 4.2 处理器接缝

`InboxProcessor::process(consumer, envelope, lease_secs)` 把去重与租约处理留在端口上：
claim 为 `Duplicate` → `Ok(())` 不跑 handler；`Started` → 经 `EventDispatcher` 跑
注册的 `#[handler] IEventHandler<T>`，成功 `commit`，失败 `release` 并传播错误。

### 4.3 同事务消费（适配器）

`InboxDbContextExt` 把 claim 行、业务写、commit 挂在同一事务上：claim 先查当前 UoW
tracking（同事务内已 attach 的行不会被当作第二次新 claim），再落库；事务回滚不留
inbox 标记。

## 5. Broker relay 发布模式

`OutboxRelay`（派生 `Serialize`/`Deserialize`，配置可绑定）：

- `Local`（**默认**）：行分发到进程内注册的 handler；事件名无 handler 时立即死信，
  不无限重试；
- `Broker`：行发布到注册的 `Arc<dyn IEventPublisher>`；broker 消费循环跑 handler，
  传输接受该行即 complete。Broker 模式不再做“无 handler 立即死信”——路由与死信策略
  归 broker 消费侧。

两种 relay 都保持租约、指数退避与死信语义：投递失败记录 attempt 并退避；超过
`max_attempts` 进 DLQ。Broker 模式下若未注册 `IEventPublisher`，派发器给出可读错误
（`internal`，5xx 不回显内部细节）。

relay 配置不进入 `OutboxOptions`（保持基线字段集合），而是落在新增独立类型
`OutboxRelayOptions`：

- `relay: OutboxRelay`（默认 `Local`）；
- `max_concurrent_partitions: usize`（默认 32）；
- builder：`with_relay(..)`、`with_max_concurrent_partitions(..)`。

既有 `add_outbox(store, options)` 与 `OutboxDispatcher::new(..)` 行为零变化，默认 Local；
显式 relay 经新入口 `add_outbox_with_relay(store, options, relay_options)` /
`OutboxDispatcher::new_with_relay(..)` 接收。

## 6. 分区有序

`KeyedRelay` 把已 claim 的行按 `PartitionedOutboxEntry.partition_key` 分组：

- **同 key**：按 claim 顺序串行处理；
- **不同 key**：可在独立任务上并发；
- **并发上限**：跨 key 扇出受 `max_partitions` 约束；超出上限的分组在在途分组结束后
  串行补跑，分区扇出无界增长被封死；
- 结果按输入顺序回填；分组任务 panic 时无法上报其行，这些行保持租约，等租约过期
  回收（不静默 complete）。

无分区键（`None`）的行归同一“无亲和”分组，组内串行。

## 7. DLQ 端口与受保护重放

### 7.1 端口

- `IDeadLetterStore::list(limit)`：按死信时间倒序列出；
- `IDeadLetterStore::replay(id, actor)`：把行重置回 pending 流。**只能在授权闸门
  通过后调用**；
- `IReplayAuthorizer::authorize_replay(actor, id)`：宿主/CLI 绑定到服务的已认证管理
  面，缺权限返回 `Error::forbidden`（403）；
- `DenyAllReplayAuthorizer`：安全默认，拒绝一切重放；未配置服务不会接受无防护重放。

### 7.2 受保护服务

`DeadLetterReplayService` 是把死信行移回 pending 的唯一路径：每次调用先过授权闸门，
再触达 store；store 实现不得暴露绕过闸门的重放方法。`list` 为只读检查面，其访问控制
随服务绑定的管理面。

### 7.3 适配器落库

`EfDeadLetterStore` 在 `webx_outbox` 表上操作：重放把 `delivered_at`/`dead_lettered_at`/
`last_error` 置空、`attempts` 归零、`locked_until=0`、`next_attempt_at=now`，派发器
下一 tick 重投原 payload 与 event_name。

> 内存 `InMemoryDeadLetter` 是开发/测试替身：`replay` 只重置记账字段，不把行重新
> 排队进内存 outbox；跨存储重放以 durable 适配器为准。

## 8. 事件信封

`EventEnvelope`（`#[non_exhaustive]`）携带 `event_id / event_name / version /
tenant_id / partition_key / trace_id / payload`，builder 构造，`to_message()` 转为
框架既有 `EventMessage`。信封是增量结构：不替换既有 `IEventRequest`/`IEventHandler`
模型。

## 9. 事务 UnitOfWork 语义（E-07）

- **单提交点**：一个业务操作只 commit 一次；outbox 行与业务写同一事务，inbox 行与
  业务写同一事务。
- **不嵌套**：事务嵌套走 savepoint（FK 先落库才 flush 的场景），不开第二个事务；
  不在事务内做外部网络调用。
- **worker 上下文**：派发器/各 store 每次存储操作从新 DI scope 解析 owned `DbContext`，
  上下文不跨 await 点；worker 不在调用方事务里写 outbox。
- **崩溃窗口**：handler 在行完成前运行，崩溃后重投 → at-least-once；租约到期回收
  卡死的 worker。事务回滚则不留 outbox/inbox 痕迹。

## 10. 红队审查结论

审查对照计划 §7.2/§7.4 与本包风险面逐项过；“已覆盖”指有对应实现或测试，
“残留风险”指当前版本已知边界。

| 攻击 / 质疑 | 方案回应 | 状态 |
|---|---|---|
| **重复消费幂等**：同一消息投递多次，副作用跑多遍 | Inbox `(consumer, event_id)` 唯一；已提交/在途租约 → `Duplicate` 跳过；`InboxProcessor` 重复投递返回 `Ok(())` 不跑 handler；契约用例覆盖首 claim、在途重复、提交后重复。handler 自身幂等仍归业务。 | 已覆盖（端口 + 契约测试） |
| **崩溃窗口**：handler 跑到一半进程被杀，行状态如何 | 行在 handler 成功后才 complete；崩溃后行仍被租约占用，租约过期后另一 worker 回收重投；inbox 未 commit 的行同理重投。迟到的 complete/commit 对已完成行为 no-op。 | 已覆盖（租约 + CAS） |
| **租约 / claim 过期**：卡死 worker 长期占行 | `lease_seconds` 到期判定 `locked_until <= now`；过期行可被重 claim；退避 `next_attempt_at` 控制重试间隔。跨副本时钟偏移可能让活跃租约被提前回收——与既有 outbox 同一已知边界，未引入跨机单调钟。 | 已覆盖；时钟偏移为残留风险 |
| **重启**：服务重启后积压是否丢失 |  durable 适配器行落库，重启后派发器按 `next_attempt_at` 继续 claim；内存实现重启丢 pending 状态，仅用于开发/测试/单进程原型。 | 已覆盖（分实现记录语义） |
| **DLQ 重放权限**：毒消息被无权限操作者重放形成循环 | 重放唯一路径 `DeadLetterReplayService::replay`，先过 `IReplayAuthorizer`；默认 `DenyAll`；拒绝时行不被触碰（403）；store 不暴露绕闸门方法。框架不默认暴露 HTTP 重放路由，宿主/CLI 绑定真实授权器。 | 已覆盖（闸门 + 默认拒绝） |
| **分区有序与并发**：同 key 乱序、不同 key 互相阻塞、扇出无界 | `KeyedRelay` 同 key 串行保序、不同 key 并发；并发上限 `max_partitions`，超上限分组串行补跑；单测覆盖同 key 顺序、双 key 并发、扇出峰值 ≤ 上限。 | 已覆盖（实现 + 并发/上限测试） |
| **故障注入失败路径**：存储失败、handler 报错、分组 panic | 投递失败 `fail` 记 attempt + 退避；超 `max_attempts` 死信；分组任务 panic 时行保持租约等回收，不静默 complete；store 失败映射为 `internal` 且不回显 SQL/约束细节。契约测试覆盖无 handler 立即死信、失败退避至死信、重复 id 唯一冲突、超大 payload 入队前拒绝。 | 已覆盖（失败路径 + 集成测试） |
| **重复投递与 broker 重试叠加放大** | 框架侧不自动重试 handler；退避只作用于 outbox 行；Broker 模式把消费重试归 broker 消费侧。文档要求“只在一层重试”。 | 已覆盖（边界登记） |
| **适配器孤岛 / 死代码** | 晋级有准入：W-15 计划项；随包带契约测试与集成测试；`publish = false` 复制进下游。 | 已覆盖 |
| **公开 API 破坏 2.x** | 纯加性：只新增类型（`PartitionedOutboxEntry`、`OutboxRelayOptions`、`OutboxPartitionView`）、trait 默认方法 `claim_partitioned`、构造/注册入口；`OutboxEntry`/`OutboxRecord`/`OutboxOptions` 字段集合与基线零变更，未给既有公开 struct 加字段、未给公开 enum 加变体；不登记 semver 例外。 | 已覆盖 |

### 10.1 已知缺口与残留风险（本包未闭环）

1. **真实数据库验证**：`crates/ef/outbox/tests/realdb_test.rs` 提供 env-gated
   `#[ignore]` MySQL/PostgreSQL 集成测试（无环境变量自动 skip），覆盖 outbox 同事务
   入队 / claim / 投递 / 重试 / 死信 / 清理、inbox claim / commit / duplicate / release /
   过期回收、DLQ 列表顺序 / 拒绝 403 / 重放重置。MySQL 与 PostgreSQL 已在本环境实跑
   通过；PG 批量更新的类型推断依赖 rust-ef 2.13 的逐行回退（见 §11.3）。
2. **Broker 消费侧 DLQ**：框架只负责把行发布到 `IEventPublisher`；broker 消费失败后的
   死信/重投策略归 broker 适配器，本包不提供 broker 侧 DLQ 端口（计划 P2）。
3. **时钟语义**：租约用 Unix 秒；跨副本时钟偏移可能提前回收活跃租约。未引入跨机单调钟
   或 fencing token（归 W-09 协调平面）。
4. **内存替身**：`InMemoryOutbox`/`InMemoryInbox`/`InMemoryDeadLetter` 不持久化，
   多实例服务必须用 durable 适配器；内存 DLQ 重放不重新入队（见 §7.3）。
5. **无默认管理面**：框架不自带重放管理端点；下游需要时在已认证管理路由后绑定
   `IReplayAuthorizer` 与 `DeadLetterReplayService`。

## 11. 测试与门禁

### 11.1 契约测试套件（`crates/outbox/src/testing.rs`）

- `run_contract(seeder, max_attempts)`：outbox 端口契约；
- `run_inbox_contract(seeder)`：inbox 端口契约，覆盖首 claim、在途重复、提交后重复、
  租约过期回收、release 后重 claim、purge 保留 pending。

### 11.2 本轮执行命令与结果（工具链 `cargo +1.99.1`）

- `cargo +1.99.1 test -p rust-webx-outbox -p rust-webx-outbox-ef`：
  - `rust-webx-outbox`：单元 10 + dispatcher 5（含 broker relay 与默认 Local）+ dlq 内存 3 +
    内存 outbox 契约 1 + inbox 契约 1，全部通过；
  - `rust-webx-outbox-ef`：lib 1 + DLQ 3 + inbox 契约 2 + outbox 集成 6，全部通过
    （另有 2 个 env-gated 忽略用例）。
- 门禁依次：`cargo +1.99.1 fmt --all -- --check`、
  `cargo +1.99.1 clippy --workspace --all-targets -- -D warnings`、
  `python scripts/check-crate-layout.py`；全 workspace 测试视时间补跑。

### 11.3 真实数据库集成测试（env-gated，默认 `#[ignore]`）

MySQL 用 `MYSQL_HOST` / `MYSQL_USER` / `MYSQL_PWD`（库 `rust_ef_test`）；PostgreSQL
连接信息从本机受保护文件进程内读取，口令不打印、不落盘、不进提交物。测试只建/清理
`webx_outbox` / `webx_inbox` 两张框架表，不 DROP 其他对象。

```powershell
# MySQL
cargo +1.99.1 test -p rust-webx-outbox-ef --features mysql --test realdb_test -- --ignored
# PostgreSQL
cargo +1.99.1 test -p rust-webx-outbox-ef --features postgres --test realdb_test -- --ignored
```

PG 注意：rust-ef 在 PG 上不把 `SET col = CASE pk WHEN $1 THEN $2 END` 的目标列类型
下推到 CASE 参数，混合类型批量更新会被推断为 `text` 而触发 42804；该回退（PG 走逐行
UPDATE）随 rust-ef 2.13 发布。在此之前，本地配对兄弟检出 rust-ef 时以临时
`[patch.crates-io]` 指向本地路径，该 patch 不提交。

### 11.3 关键文件

框架侧：

- `crates/outbox/src/port.rs` — `IOutbox`（含默认方法 `claim_partitioned`）/ `OutboxEntry` /
  `PartitionedOutboxEntry`；
- `crates/outbox/src/inbox.rs` — `IInboxStore` / `InboxClaim` / `InMemoryInbox` /
  `InboxProcessor`；
- `crates/outbox/src/dlq.rs` — `IDeadLetterStore` / `IReplayAuthorizer` /
  `DenyAllReplayAuthorizer` / `DeadLetterReplayService` / `InMemoryDeadLetter`；
- `crates/outbox/src/relay.rs` — `OutboxRelay` / `KeyedRelay`；
- `crates/outbox/src/options.rs` — `OutboxOptions`（基线字段不变）/ 新增 `OutboxRelayOptions`；
- `crates/outbox/src/worker.rs` — Broker relay 接线与分区派发；
- `crates/outbox/src/envelope.rs` — `EventEnvelope`；
- `crates/outbox/src/testing.rs` — 契约测试套件。

适配器侧：

- `crates/ef/outbox/src/entity.rs` — `OutboxMessage` / `InboxMessage` 与模型注册；
- `crates/ef/outbox/src/ef_outbox.rs` — `EfOutbox` + `OutboxDbContextExt`；
- `crates/ef/outbox/src/ef_inbox.rs` — `EfInbox` + `InboxDbContextExt`；
- `crates/ef/outbox/src/ef_dlq.rs` — `EfDeadLetterStore`；
- `crates/ef/outbox/src/register.rs` — `add_outbox_ef` 三端口注册；
- `crates/ef/outbox/tests/` — outbox / inbox 契约 / DLQ 集成测试。

## 12. 迁移（EF 适配器）

`rust-webx-outbox-ef` 的版本化迁移集 `0001_outbox_init` 创建 `webx_outbox`、
`webx_inbox`；DLQ 复用 `webx_outbox` 行（`dead_lettered_at` 标记），无独立表。
迁移集装配方式、三方言支持矩阵与各方言实测差异见 [EF 适配器家族](ef-adapters.md)。
