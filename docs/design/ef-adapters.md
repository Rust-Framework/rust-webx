# rust-ef 适配器家族：实体、表、迁移集与方言支持矩阵

> 本文是 `crates/ef/` 下 rust-webx 各 rust-ef 适配器的统一设计落点：家族清单、
> 表与迁移 id、迁移集装配方式、SQLite / PostgreSQL / MySQL 方言支持矩阵与实测
> 差异。契约与端口归属见 `crates/outbox`、`crates/core`、`crates/payment`、
> `crates/ai/core`，本文不重复端口语义。

## 1. 家族清单

| 适配器 crate | 库名 | 实现端口 / 职责 | 表 | 迁移 id |
|---|---|---|---|---|
| `rust-webx-outbox-ef` | `rust_webx_outbox_ef` | `IOutbox` / `IInboxStore` / `IDeadLetterStore` | `webx_outbox`、`webx_inbox`（DLQ 复用 `webx_outbox`，无独立表） | `0001_outbox_init` |
| `rust-webx-idempotency-ef` | `rust_webx_idempotency_ef` | `IIdempotencyStore` | `webx_idempotency` | `0010_idempotency_init` |
| `rust-webx-auth-ef` | `webx_auth_ef` | `IRefreshTokenStore` / `ISessionRepository` | `auth_refresh_tokens`、`auth_sessions` | `0020_auth_init` |
| `rust-webx-pay-ef` | `webx_pay_ef` | `IPaymentInbox` | `payment_webhook_inbox`（唯一索引 `(provider, dedupe_key)`） | `0030_pay_webhook_inbox_init` |
| `rust-webx-ai-quota-ef` | `rust_webx_ai_quota_ef` | `IQuotaStore`（`reserve` / `reserve_idempotent` / `settle` / `release` / `replay`） | `ai_quota_counters`、`ai_quota_leases` | `0040_ai_quota_init` |
| `rust-webx-readiness-ef` | `rust_webx_readiness_ef` | `IReadinessContributor`（`MigrationGate` 只读评估） | 无表、无迁移（真实库测试内联探针迁移） | — |
| `rust-webx-ef-migrations` | `rust_webx_ef_migrations` | 迁移集注册表与三方言迁移目录写入器 | 无表 | — |
| `rust-webx-ef-migrate` | `rust_webx_ef_migrate`（CLI `webx-ef-migrate`） | 迁移 `check` / `apply` CLI 与库（驱动侧 TLS） | 只读写 rust-ef 的 `__ef_migrations_history` | — |

依赖方向：业务宿主装配各适配器；适配器依赖框架契约 crate 与 rust-ef；迁移集由
`rust-webx-ef-migrations` 提供，适配器只持有自己的 `MIGRATIONS` 常量，不互相依赖。
`rust-webx-ef-migrate` 依赖 `rust-webx-ef-migrations` 解析迁移目录。

## 2. 迁移集装配

每个持久化适配器导出一个 `MIGRATIONS: &[SqlMigration]`；`SqlMigration` 含 `id`、
`description`、`up: SqlScript`、`down: SqlScript`，`SqlScript` 为 SQLite /
PostgreSQL / MySQL 各持一份脚本文本（`SqlScript::shared` 用于三方言完全一致的
语句，`SqlScript::per_dialect` 用于存在方言差异的语句）。应用把用到的适配器迁移
合并进一个 `MigrationSet`，按目标方言落盘到迁移目录后交给 `DbContext::migrate(dir)`：

```rust,ignore
use rust_webx_ef_migrations::{MigrationSet, SqlDialect};
use rust_webx_outbox_ef::MIGRATIONS as OUTBOX;
use rust_webx_idempotency_ef::MIGRATIONS as IDEMPOTENCY;
use webx_auth_ef::MIGRATIONS as AUTH;
use webx_pay_ef::MIGRATIONS as PAY;
use rust_webx_ai_quota_ef::MIGRATIONS as AI_QUOTA;

let set = MigrationSet::new()
    .with(OUTBOX)?
    .with(IDEMPOTENCY)?
    .with(AUTH)?
    .with(PAY)?
    .with(AI_QUOTA)?;
set.write_to(Path::new("db/migrations"), SqlDialect::Postgres)?;
// ctx.migrate("db/migrations").await?;
```

`MigrationSet` 在装配期校验：id 必须匹配 `[A-Za-z0-9_-]+`、不含路径分隔符或
`.`/`..`；`down` 在三种方言下都必须非空；重复 id 报 `DuplicateId` 失败闭合，
不静默覆盖。`write_to(root, dialect)` 按 `{root}/{id}/up.sql`、`{root}/{id}/down.sql`
写出所选方言的脚本：内容相同跳过、内容冲突报 `Conflict` 不覆盖、返回新写入文件数。

### 2.1 迁移生命周期（测试与生产一致路径）

1. 合并适配器 `MIGRATIONS` 并 `write_to(root, dialect)` 迁移目录；
2. 在 `DbContext` 上注册对应实体模型（`register_*_model`）；
3. `ctx.migrate(dir)` 应用待执行迁移（up 脚本自带
   `INSERT INTO __ef_migrations_history` 行）；第二次执行必须返回 0（幂等 no-op）；
4. 迁移后的库上跑端口契约往返（入队/去重、幂等往返、令牌/会话往返、回调去重、
   配额预留/结算/释放与幂等重放）；
5. 列集守卫：以 `PRAGMA table_info`（SQLite）读取持久化列集，断言实体期望列
   全部存在（持久化列集允许方言额外记账列）。

`ensure_created` / `bootstrap` 仅用于测试/内存库，不写迁移历史、不建独立索引与
外键；生产 schema 演进只走版本化迁移。真实库测试统一通过环境变量注入 TLS
配置（`RUST_EF_PG_SSLMODE`/`RUST_EF_PG_SSLROOTCERT`、
`RUST_EF_MYSQL_SSLMODE`/`RUST_EF_MYSQL_SSL_CA`），未设置时默认
`verify-full`（PG）/ `verify_ca`（MySQL），凭据与证书不进仓库。

## 3. 方言支持矩阵

实测基准：仓库工作区 `cargo test` 默认 SQLite 构建；PostgreSQL / MySQL 用
`--features postgres,mysql -- --ignored --test-threads=1` 的真实库用例，连接串仅从
环境变量读取（`POSTGRESQL_CONN` / `MYSQL_CONN`，旧变量 `RUST_EF_PG_URL` /
`RUST_EF_MYSQL_URL`、`MYSQL_HOST`/`MYSQL_USER`/`MYSQL_PWD` 作为回退）。

| 适配器 / 组合 | SQLite | PostgreSQL | MySQL |
|---|---|---|---|
| outbox / inbox / DLQ | 已验证：迁移落盘 → migrate → 列集守卫 → 往返 → 二次 migrate 幂等 | 已验证：`ctx.migrate` 迁移路径（首次 `applied == len`、再次 `0`）→ `run_contract` / `run_inbox_contract` / `exercise_dlq` | 已验证：同左 `ctx.migrate` 迁移路径 + 生命周期契约 |
| idempotency | 已验证：迁移落盘 → migrate → 列集守卫 → 往返 → 二次 migrate 幂等 | 已验证：`ctx.migrate` 迁移路径 + 存储契约（含 128 KiB body 往返） | 已验证：`ctx.migrate` 迁移路径 + 存储契约 + BLOB 预算探针 |
| auth（refresh tokens / sessions） | 已验证：迁移落盘 → migrate → 列集守卫 → 往返 → 二次 migrate 幂等 | 已验证：`ctx.migrate` 迁移路径 + refresh token / session 生命周期 | 已验证：`ctx.migrate` 迁移路径 + refresh token / session 生命周期（全列索引无前缀截断） |
| pay webhook inbox | 已验证：迁移落盘 → migrate → 列集守卫 → 去重往返 → 二次 migrate 幂等 | 已验证：`ctx.migrate` 迁移路径 + 去重生命周期 | 已验证：`ctx.migrate` 迁移路径 + 去重生命周期（唯一索引 `(provider, dedupe_key)` 可建） |
| ai-quota | 已验证：迁移落盘 → migrate → 列集守卫 → 预留/重放/结算/释放 | 已验证：`ctx.migrate` 迁移路径 + 配额存储契约 | 已验证：`ctx.migrate` 迁移路径 + 配额存储契约（复合 PK 与二级索引可建） |
| readiness（`MigrationGate`） | 已验证：迁移前 not ready → `ctx.migrate` → ready | 已验证：同左（探针迁移 id 字母开头） | 已验证：同左 |

实测环境说明：PostgreSQL 17（SSL `verify-full`，固定根 CA）；MySQL 8.0（SSL
`verify_ca`，专用测试库，utf8mb4/utf8mb4_unicode_ci）。共享测试库会被并行套件
并发建表/清理，真实库用例应串行运行（`--test-threads=1`）。"已验证"表示该组合
在本次切片中经 `ctx.migrate` 迁移路径在真实库上跑通。

## 4. 三方言 DDL 变体与实测边界

同一迁移在三方言上的差异由 `SqlScript::per_dialect` 显式承载，不做运行期字符串
改写：

| 项 | SQLite | PostgreSQL | MySQL 8.0 |
|---|---|---|---|
| 表/索引存在性守卫 | `CREATE TABLE IF NOT EXISTS` / `CREATE [UNIQUE] INDEX IF NOT EXISTS` | 同 SQLite | `CREATE TABLE IF NOT EXISTS`；索引为裸 `CREATE [UNIQUE] INDEX`（MySQL 无 `IF NOT EXISTS`，由历史表跳过已应用迁移） |
| idempotency `body` | `BLOB` | `BYTEA` | `BLOB`（65,535 字节上限） |
| idempotency `key` 列 | 裸 `key` | 裸 `key` | `` `key` `` 反引号（保留字，否则 1064） |
| ai-quota `key` 列 | 裸 `key` | 裸 `key` | `` `key` `` 反引号 |
| down | 三方言共享 `DROP TABLE IF EXISTS`，非空 | 同左 | 同左 |
| up 历史行 | 三方言均自带 `INSERT INTO __ef_migrations_history` | 同左 | 同左 |
| 事务语义 | 语句与历史行同事务，失败回滚 | 同左 | DDL 逐条隐式提交，失败不记录历史，需人工修复后重试 |

列类型与实体对齐：有 `max_length` 的字符串列一律 `VARCHAR(n)`（与实体
`#[max_length]` 一致），无上限用 `TEXT`；`i32` → `INTEGER`，`i64` 时间戳 →
`BIGINT`；布尔语义用 `INTEGER`；标识符小写蛇形，MySQL 保留字按方言加反引号。
进入主键/索引/唯一索引的列不使用 `TEXT`/`BLOB`（MySQL 不允许无前缀长度）。

### 4.1 MySQL 索引键字节实测（utf8mb4，`sub_part=NULL`，无前缀截断）

| 表 / 索引 | 组成 | 字节 |
|---|---|---|
| `auth_refresh_tokens` PK | `token_id VARCHAR(64)` | 256 B |
| `auth_refresh_tokens` 索引 | `family_id VARCHAR(64)` / `subject VARCHAR(128)` / `expires_at BIGINT` | 256 / 512 / 8 B |
| `auth_sessions` PK / 索引 | `id VARCHAR(64)` / `subject VARCHAR(128)` / `expires_at BIGINT` | 256 / 512 / 8 B |
| `payment_webhook_inbox` PK / 唯一索引 | `id VARCHAR(36)` / `(provider VARCHAR(64), dedupe_key VARCHAR(255))` | 144 B / 1,276 B |
| `ai_quota_counters` 复合 PK | `(key VARCHAR(256), window_kind VARCHAR(16), window_start BIGINT)` | 1,096 B |
| `ai_quota_leases` 索引 | `(key VARCHAR(256), idempotency_key VARCHAR(256))` / `(key, status VARCHAR(16))` | 2,048 B / 1,088 B |

均低于 InnoDB 3,072 字节索引键上限，建表与建索引在真实 MySQL 8.0 成功。

### 4.2 二进制列上限实测

- **MySQL `BLOB`**：列上限 65,535 字节；`rust_webx_idempotency_ef::MYSQL_BLOB_LIMIT`
  （`pub const`，60_000 字节）为存储预算。60,000 字节 body 写入并回放逐字节一致；
  60,001 字节按既有存储语义释放预留、不缓存响应（再次 `begin` 返回 `Started`）。
- **PostgreSQL `BYTEA`**：128 KiB（131,072 字节）body 写入并回放逐字节一致，
  不受 64 KiB 限制。

### 4.3 MySQL 保留字与实体宽度

- MySQL 保留字 `` `key` `` 仅在 MySQL 变体加反引号（idempotency、ai-quota）。
- ai-quota 的 `key`（编码后的 `tenant:key:model`）与 `idempotency_key` 列宽保持
  `VARCHAR(256)` 对齐实体 `#[max_length]`，不在 DB 侧截断；超长在存储入口确定性
  返回 `QuotaError::Invalid`（400）。若未来需要更长的组合键，需同步加宽实体与
  三方言 DDL。

### 4.4 readiness 与迁移 id

`rust-ef` 2.14 的 `MigrationGate` 会把数字开头的 migration id 解析为版本号；
readiness 真实库用例的探针迁移 id 因此使用字母开头的 `readiness_probe_init`，
走按 migration id 的精确匹配路径。

## 5. 已解决的实测阻塞（本轮收口）

- **MySQL `1049 Unknown database`**：上一切片的 blocking 是目标库未创建；本轮在
  腾讯云 MySQL 8.0 创建专用测试库（utf8mb4/utf8mb4_unicode_ci），全部适配器的
  MySQL 真实库用例通过。
- **MySQL `CREATE INDEX IF NOT EXISTS` 语法不支持 → 1064**：改为方言化 `per_dialect`，
  MySQL 变体去掉该子句。
- **MySQL 保留字 `key` → 1064**：仅 MySQL 变体使用反引号。
- **MySQL `1050 Table already exists`**：测试 bootstrap 分支先 DROP 自有表，
  恢复 `ensure_deleted()` 后再 `bootstrap()`。
- **PG/MySQL 迁移路径**：全部持久化适配器均补齐 `ctx.migrate(dir)` 落盘迁移路径的
  真实库用例（首次 `applied == len`、再次 `0`、history 行存在，再跑端口契约）；
  `rust-webx-ef-migrate` 的 PG/MySQL realdb 用例同步通过（驱动侧 TLS：PG
  `sslmode`/`sslrootcert`、MySQL `ssl-mode`/`ssl-ca`）。
- **TLS 验证口径**：PG 固定根 CA 走 `verify-full`；MySQL 服务器证书
  `CN=TencentDB ROOT SERVER-CA` 无 SAN，`verify_identity` 因 CN 不匹配失败，测试走
  `verify_ca`（校验证书链，不校验主机名）。
- **doc 示例编译**：`outbox` / `idempotency` / `auth` / `payment` 的 `lib.rs` 接线
  示例由 `ignore` 改为 `text`，避免在 `--ignored` 下编译过期签名。

## 6. 与 readiness 的关系

`rust-webx-readiness-ef` 只把 rust-ef 的 `MigrationGate` 暴露为就绪探针贡献者：
评估迁移历史版本与模型漂移，**不应用迁移、不阻断启动、不改 schema**。它不持有
表与迁移集；`MigrationSet`/`MIGRATIONS` 属于各持久化适配器。

## 7. 发布线说明

迁移集由 `rust-webx-ef-migrations` 作为共享运行时依赖提供；各适配器按上表持有
自己的迁移常量。生产环境只允许单实例执行一次迁移；回滚仅对纯加性变更可行，
破坏性变更需备份与人工回滚计划。`rust-webx-ef-migrate` 作为独立 CLI 提供
`check` / `apply`，`apply` 以 `check` 为门控，检测到 drift 时拒绝执行。