# W-10 实时集群：帧信封、节点去重、续传裁剪、准入与降级

> 迭代计划：`reports/upstream-service-split-iteration-plan.md` W-10（§5.7 实时事件存储、
> §7.4 多实例一致性）。本文是 W-10 设计落点与红队审查记录。
>
> 兼容性基线：2.x 公共 API **只加不改**；既有公开 struct 不加字段、既有公开 enum 不加
> 变体；新类型 / 新方法 / 默认关闭配置允许；默认运行行为不变；不新增传输、SHM、RPC 或
> 第三方依赖。

## 1. 范围与目标

1. **live 帧信封**：`event_id / room / seq / kind / tenant`，新类型承载，不破坏既有公开
   帧结构；旧帧缺字段时按默认解码。
2. **节点 LRU 去重**：容量有界、最久未用淘汰、并发安全；指标为低基数计数器，不按房间/
   租户打标签。
3. **续传日志裁剪**：每订阅事件数 + 字节双预算，裁剪计数指标；缺口语义复用既有
   `ResumeFrame::truncated`，客户端可识别缺口而非静默丢帧。
4. **慢消费者与准入**：既有界队列 + 溢出策略保持不变；新增每租户 / 每用户连接配额与
   每对端握手限速；默认全部 `0`（不限），旧行为不变。
5. **关闭码与降级**：撤销事件关闭 `1008`、节点 drain `1001`（既有语义复用，带刷出宽限）；
   共享后端故障进入可观测的降级状态，离线用 fake 连接测试；无真实 Redis 的环境如实标注。

## 2. 新增 API（全部加性）

| 类型（`webx_core::realtime`） | 职责 | 关键方法 |
|---|---|---|
| `RealtimeFrame` | live 帧信封（event_id/room/seq/kind/tenant/payload/schema_version） | `new(..)`、`with_seq(..)`、`follows(last)` |
| `RealtimeSeqTracker` | 进程内每 `(room, tenant)` 单调序号 | `next(room, tenant)`、`current(room, tenant)` |
| `EventDeduplicator` | 有界 LRU 事件去重 | `new(capacity)`、`check_insert(id)`、`is_duplicate(id)`、`stats()` |
| `DedupStats` | 去重计数器快照（inserted/duplicates/evicted/len/capacity） | — |
| `RealtimeAdmissionLimits` | 准入限额（配额 + 握手限速，默认不限） | `with_max_connections_per_tenant` / `_per_user` / `_per_second` |
| `RealtimeAdmissionController` | 进程内准入控制器（并发安全） | `admit(tenant, user, peer)`、`release(..)`、`stats()`、计数诊断 |
| `AdmissionDecision` / `AdmissionOutcome` / `AdmissionStats` | 准入结果、原因枚举、拒绝计数 | `allowed()`、`as_str()` |
| `RealtimeDegradationState` | 共享后端在线/离线状态持有者 | `mark_online()`、`mark_offline(err)`、`is_online()`、`snapshot()` |
| `DegradationSnapshot` | 降级快照（online/degraded_since/last_error） | — |
| `RealtimeEventStoreByteLimits` | 续传日志事件数 + 字节 + 年龄预算 | `from_limits(limits, bytes)` |

主机侧装配入口（`webx_host::server::HostBuilder`）：

- `use_realtime_admission(limits: RealtimeAdmissionLimits)`：注册单例
  `RealtimeAdmissionController`，WebSocket 中间件在 `101` 之前执行准入。

Redis 侧新增类型（`webx_redis`）：

- `DegradedRedisRealtimeEventStore`：包装既有 `RedisRealtimeEventStore` 并挂载
  `RealtimeDegradationState`；`new(inner, state)` 构造，`degradation_snapshot()` 返回
  当前快照。`append`/`resume` 成功置在线、失败置离线；`latest_cursor` 为尽力读取，
  不改状态。既有 `RedisRealtimeEventStore` 未加字段，降级状态由这个新类型承载。

> 合规说明：`HostBuilder`、`WebSocketMiddleware` 只追加了**私有**内部字段（二者均为
> 组合根/中间件形态，外部没有结构体字面量构造，字段不出现在公开构造或序列化形状中）；
> 公开 DTO / 枚举未加字段或变体，既有公开类型的字段与变体保持原样。

既有公开类型未改动：`RealtimeFanoutEvent`、`RealtimeUserFanoutEvent`、`RealtimeEvent`、
`ResumeFrame`、`WebSocketLimits`、`BackpressurePolicy`、`CloseReason` 字段与变体保持原样。

## 3. 组件设计

### 3.1 帧信封与序号

`RealtimeFrame` 序列化携带全部地址字段；`#[serde(default)]` 让缺省的 `seq/kind/tenant`
与 `schema_version` 解码为默认值，未知未来字段被忽略（与撤销事件同一前向兼容规则）。
`follows(last)` 判断帧是否紧接 `last` 之后；客户端发现序号跳变即应从状态重同步，而不是
补洞。

`RealtimeSeqTracker` 以 `(room, tenant)` 为键在 `Mutex<HashMap>` 内单调递增；计数器在
`u64::MAX` 饱和而非回绕到 0。重启后序号从 0 起：跨节点游标由续传日志的 `event_id` 承担，
重启/epoch 切换由 `truncated` 缺口信号覆盖（见 §3.3）。

### 3.2 节点 LRU 去重

`EventDeduplicator` 用 `HashMap<event_id, 单调时间戳>` 实现近似 LRU：命中刷新时间戳；
容量满时淘汰时间戳最小项。容量下限钳到 1，表大小永不超过配置容量。临界区只做记账，不做
I/O 或 await。

计数器（`inserted / duplicates / evicted`）为进程内原子计数；**不**按房间、租户、对端打
标签，避免高扇出主题撑爆指标基数。`stats()` 返回当前负载（len/capacity）与累计计数。

边界：去重是进程内的，无法识别落在其他节点的重复；跨节点幂等仍由应用契约承担
（至少一次投递，handler 须幂等）。

### 3.3 续传日志裁剪与缺口

`InMemoryRealtimeEventStore` 新增字节预算：`RealtimeEventStoreByteLimits` 同时约束
事件数、字节数、年龄。每次 append/resume 按年龄 → 事件数 → 字节顺序从前淘汰；淘汰累计到
`pruned_events / pruned_bytes` 计数器（`prune_stats()` 读取）。

缺口判定复用既有 `ResumeFrame::truncated`：

- 游标早于已淘汰前缀（`evicted_through > cursor`）→ `truncated = true`；
- 游标领先于本日志已知最大值（跨 epoch/实例）→ 空回放 + `truncated = true`，游标回退到最新
  已知 id，避免永久停滞；
- 年龄窗口丢弃的事件同样报告 `truncated`，与物理淘汰同一信号。

客户端必须把 `truncated` 当作“状态需要重同步”，不能假设日志连续。

### 3.4 准入：配额与握手限速

`RealtimeAdmissionController` 在中间件发出 `101` 之前检查：

- **握手限速**：每对端地址一个 1 秒滑动窗口；超限拒绝 `429`。对端键归一化到主机部分
  （剥离 `:port` / `[host]:port`），避免每个临时端口各开一个窗口。
- **租户配额**：每租户声明的在连数上限；超限拒绝 `403`。
- **用户配额**：每认证用户在连数上限；超限拒绝 `403`。

准入通过后连接计入对应键，会话结束（注销注册表后）释放槽位；计数不会下溢，未知键释放为空
操作。拒绝计数分租户 / 用户 / 握手三类，快照于 `AdmissionStats`。

默认 `RealtimeAdmissionLimits::default()` 三个维度全为 `0`（不限），未调用
`use_realtime_admission` 的主机行为与此前完全一致。

### 3.5 慢消费者（既有机制，未改契约）

出站队列仍是 `WebSocketLimits::outbound_queue`（默认 64）有界 `mpsc`；溢出策略复用既有
`BackpressurePolicy`（`Drop` / `Disconnect`）。慢速客户端不会阻塞发送方；队列满按策略丢弃
或断开，不在内存里无界堆积。本迭代未新增队列策略变体。

### 3.6 关闭码与节点 drain

复用既有终止语义（见 [close-codes.md](close-codes.md)）：

- **撤销 / 会话失效**：`SessionRevoked` → wire `1008`（reason `session revoked`）。
- **节点 drain**：`ServerShutdown` → wire `1001`；会话把 Handler future 与
  `ShutdownToken::cancelled()` 一起 `select!`，先记录原因并写关闭帧；writer 任务在宽限
  `WRITER_JOIN_GRACE` 内刷出，超时仍结束会话。客户端按 `1001` + reason 触发重连。

未新增 `CloseReason` 变体；重连提示由既有 reason / 控制帧承载。

### 3.7 共享后端降级状态

`RealtimeDegradationState` 初始健康；一次后端失败置离线并记录首个降级时间戳与错误，重复
失败保留原时间戳、更新末错误；一次成功置在线并清空错误。`DegradedRedisRealtimeEventStore`
在每次 `append`/`resume` 后更新该状态：成功 `mark_online`，失败 `mark_offline` 并把错误
映射为 `503`。未包装降级状态的底层存储行为与此前一致。

## 4. 故障 / 降级矩阵

| 场景 | 行为 | 可观测信号 | 残余风险 |
|---|---|---|---|
| Redis 不可达（append/resume） | 操作失败并返回 `503`；状态置离线；不 panic、不静默丢帧 | `degradation_snapshot().online == false`、`last_error`、`degraded_since` | 离线期间新事件不落共享日志；本地内存日志按既有规则裁剪 |
| Redis 瞬时抖动后恢复 | 下一次成功操作置在线、清空错误 | 快照回到 `online = true` | 抖动窗口内的缺口需客户端重同步 |
| 节点停机 drain | 长连接 `1001` 收尾，writer 宽限刷出 | `CloseReason::ServerShutdown`、连接关闭指标 | 宽限内未刷出的帧随连接结束 |
| 慢消费者撑爆队列 | 有界队列按 `Drop/Disconnect` 策略处置 | 背压错误 / 队列满计数 | 被丢弃帧不在重放窗口内，需应用层重传 |
| 配额被占满 | 超额握手 `403`，不建会话 | `AdmissionStats.rejected_tenant/user` | 匿名连接共用空键，配额按匿名总量计 |
| 握手洪水 | 超对端速率 `429`，临界区不持锁做 I/O | `AdmissionStats.rejected_handshake` | 单节点速率上限不跨实例共享 |
| 续传日志被裁剪 | 回放标记 `truncated`，游标推进 | `prune_stats()` 累计淘汰事件/字节 | 超出窗口的历史不可回放 |

## 5. 红队审查

| 攻击 / 失效模式 | 审查结论 | 缓解 | 残余风险 |
|---|---|---|---|
| **重放**（重复投递同一事件） | 节点去重在本地拦截重复 `event_id`；重复事件不重复下发连接 | `EventDeduplicator` LRU 拦截 | 去重窗口之外的重放不识别；依赖应用幂等 |
| **跨节点重复**（同一事件发到多个节点） | 进程内去重无法跨节点；跨节点幂等是应用契约 | 事件传输 Broadcast/Competing 语义 + handler 幂等；`event_id` 作为幂等键 | 分区下重复执行可能发生，工厂/handler 必须幂等 |
| **seq 回绕 / 重启** | 序号在 `u64::MAX` 饱和不回绕；重启从 0 起由续传游标 + `truncated` 覆盖，不依赖序号连续性 | `RealtimeSeqTracker` 饱和；缺口由日志层报告 | 重启后旧客户端若只信序号会误判缺口，须以 `truncated`/游标为准 |
| **背压 OOM** | 出站队列有界；慢速消费者按策略丢弃或断开；准入在 `101` 前拦截洪水，不堆积 writer 任务 | 既有 `outbound_queue` + `BackpressurePolicy`；新增配额/限速 | 单连接帧体积仍受既有帧上限约束；超限帧按协议错误处置 |
| **配额绕过** | 配额以服务端身份声明为准，不取 body/query；匿名共用空键；会话结束即释放槽位 | `admit` 只接受上下文身份；`release` 配对 | 伪造身份绕过属于认证层问题，不在本迭代范围 |
| **握手 DoS** | 每对端 1 秒滑动窗口；拒绝握手不建会话、不占注册表槽位；临界区纯记账 | `max_handshakes_per_second` | 速率为进程内，分布式洪水需入口层限流配合 |
| **关闭码竞态** | 原因先记录后发帧；同一连接保留首个原因，收尾路径不覆盖；准入拒绝不产生会话记录 | 既有 `record_close_reason` 顺序；本迭代未改关闭路径 | 对端主动关闭与框架关闭竞态时以对端码透传为准（既有语义） |
| **降级丢帧** | 后端故障时操作明确失败（`503`），不假装成功；离线期间不写入共享日志，缺口由客户端重同步发现 | `RealtimeDegradationState` + `truncated` | 离线窗口内事件无持久副本；恢复后不会自动回填 |
| **LRU 淘汰误伤** | 容量有界、近似 LRU；时间戳最小项淘汰；命中刷新顺序 | `EventDeduplicator` | 近似 LRU 在极端热点下可能淘汰近期项，重复窗口取决于容量 |
| **指标基数爆炸** | 计数器不按房间/租户/对端打标签；低基数固定口径 | §3.2 | 高扇出下计数器本身不增长标签集 |

## 6. 测试覆盖

| 验收点 | 测试位置 |
|---|---|
| 去重识别重复 / 新事件通过 | `core/realtime/dedup.rs` `new_events_pass_through_and_duplicates_are_dropped` |
| 容量有界 + 最久未用淘汰 | `core/realtime/dedup.rs` `capacity_is_bounded_and_oldest_is_evicted`、`repeated_touch_updates_lru_order`、`capacity_below_one_is_clamped` |
| seq 单调、跨键隔离 | `core/realtime/frame.rs` `seq_is_monotonic_per_room_tenant_and_isolated_across_keys` |
| 帧编解码与缺口判断、旧帧兼容 | `core/realtime/frame.rs` `frame_round_trips_and_reports_gaps`、`old_frame_without_additive_fields_decodes_with_defaults` |
| 续传事件数 / 字节裁剪 + 计数指标 | `core/realtime/event_store.rs` `byte_bound_evicts_oldest_and_records_prune_counters`（既有年龄/计数测试保持通过） |
| Gap 非静默丢帧 | 既有 `retention_reports_a_truncated_gap`、`a_cursor_ahead_of_the_log_is_reported_as_a_gap`；字节预算测试断言 `truncated` |
| 慢消费者溢出策略 | 既有 `host/websocket.rs` `full_outbound_queue_drops_or_errors_per_policy`（Drop/Disconnect） |
| 租户 / 用户配额拒绝 | `core/realtime/admission.rs` `tenant_quota_rejects_and_releases`、`user_quota_rejects_independently_of_tenant`；主机级 `host/tests/realtime_admission_test.rs` `tenant_quota_rejects_the_excess_connection_with_403` |
| 握手限速拒绝 | `core/realtime/admission.rs` `handshake_rate_limit_flood_per_peer`；主机级 `handshake_rate_limit_rejects_the_flood_with_429` |
| 1008 / 1001 关闭码 | 既有 `host/tests/close_semantics_test.rs`（`TokenExpired` 1008、`ServerShutdown` 1001）；会话吊销 `session_revocation_test.rs` |
| 故障降级（离线 fake） | `redis/src/realtime.rs` `unreachable_backend_is_recorded_offline_without_panicking`（连不可达端口，无需真实 Redis） |

## 7. 未验证与环境标注

- **真实 Redis 集成**：`crates/cache/redis/tests/**` 由 `WEBX_REDIS_URL` 环境变量门禁；本轮
  未提供真实 Redis，相关用例按既有约定提前返回（pass），**未对真实 Redis 跑通**。离线降级
  路径用不可达端口的 fake 连接验证。
- **workspace 全量门禁**：本轮 `cargo +1.99.1 clippy --workspace --all-targets -- -D warnings`
  退出 0；`cargo +1.99.1 fmt --all -- --check` 通过；`cargo +1.99.1 test --workspace`
  2534 passed / 0 failed / 153 ignored（忽略项为既有环境变量门禁的真实集成测试）。
- 跨节点重复投递的端到端行为需要多实例 + 真实 broker 环境，本轮未在该环境验证。

## 8. 相关

- 迭代计划：`reports/upstream-service-split-iteration-plan.md` W-10 / §5.7 / §7.4。
- 关闭码权威：[close-codes.md](close-codes.md)。
- 既有实时硬化：[im-hardening.md](im-hardening.md)。
- 源码：`crates/core/src/realtime/{frame,dedup,admission,degradation,event_store}.rs`、
  `crates/host/src/websocket.rs`、`crates/host/src/server.rs`、
  `crates/cache/redis/src/realtime.rs`。
