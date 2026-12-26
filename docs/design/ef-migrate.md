# EF-01 迁移 CLI/库：`rust-webx-ef-migrate`（check 优先，apply 受门控）

> M3 切片 S11 / UP-EF-01。crate 位于 `crates/ef/migrate`：包名 `rust-webx-ef-migrate`，
> 库名 `rust_webx_ef_migrate`，二进制名 `webx-ef-migrate`。本文是该能力包的唯一权威设计落点，
> 代码、测试、命令三方名字一致。本文只覆盖迁移 check/apply 这一条线，S8 的 EF 适配器总览见
> `docs/design/ef-adapters.md`，不在此重复。

## 1. 目的与范围

把 rust-ef 2.14 的迁移引擎包装成脚本、CI 和其他服务可直接调用的库函数与命令行工具，统一
走"只读 check 先行、apply 被 check 门控"的流程：

- **check（默认）**：把本地迁移目录与目标数据库做只读比对，报告待应用迁移与漂移；**不创建
  历史表、不创建业务表、不写任何数据**。
- **apply**：先跑同一份评估，漂移未被显式放行时直接拒绝、数据库零改动；评估通过后才经 rust-ef
  的 `DbContext::migrate` 应用待执行脚本。

### 1.1 明确不做（边界）

- 不做模型 diff、脚手架生成或 up/down.sql 生成——这是 rust-ef 模型侧与
  `rust-webx-ef-migrations`（MigrationSet 落盘）的职责。
- 不执行 down（回滚）脚本；本 CLI 只向前推进。
- 不管数据库账号、权限、账号生命周期。
- 不作为运行时健康探针——那是 `rust-webx-readiness-ef` 的职责。

## 2. 与相邻 crate 的分工

| crate | 职责 | 明确不做 |
|---|---|---|
| `rust-webx-ef-migrations` | 各 adapter 的 `MigrationSet` 合并后落盘为 `{id}/up.sql` + `down.sql` 目录 | 不连接数据库、不评估运行状态 |
| `rust-webx-readiness-ef` | 把 rust-ef `MigrationGate` 包成只读 readiness 贡献者，不达标使 `/health/ready` 返回 503 | 不 apply 迁移、不阻塞启动、不改 schema |
| `rust-webx-ef-migrate` | 运维 / CI 侧的 check 评估与 apply 落库，提供库 API 与 CLI | 不进入运行时健康探针链路 |

典型数据流：各 adapter 的 `MIGRATIONS` → `MigrationSet::write_to(dir, dialect)` 按目标方言
生成迁移目录 →
`webx-ef-migrate apply` 经 rust-ef 引擎落库；运行时 readiness 再由 `MigrationGate` 读取数据库
历史与内存中的 `Migration` / `ModelSnapshot` 做只读判定。三者各自独立、互不替代。

## 3. 迁移目录与历史契约

- **磁盘布局**：迁移目录下每个迁移一个子目录，`{dir}/{id}/up.sql` 与 `{id}/down.sql`；
  `MigrationStore::load_all()` 按 id 字典序加载。
- **历史表**：rust-ef 历史表为 `__ef_migrations_history(migration_id, product_version)`，
  只记录迁移 id 与产品版本，**没有脚本 checksum / 哈希列**。
- **历史行写入约定**：rust-ef 2.14 的文件型迁移，历史行 INSERT 由 up.sql 自身携带（参照
  outbox adapter 的 `MIGRATIONS`）；本 CLI 不在 apply 时代补历史 INSERT。
- **不在 DB 侧维护第二份校验账本**：内容漂移基线见 §7，以迁移目录旁的侧车清单承载。

## 4. 库 API

库类型全部公开、可被脚本/CI 或其他 crate 直接调用；形状可按 rust-ef 2.14 实际 API 微调，整体
自洽。

### 4.1 枚举与输入

```rust
pub enum MigrateCommand { Check, Apply }          // Check 为默认
pub enum DialectKind { Sqlite, Postgres, Mysql }  // FromStr: sqlite|postgres|mysql（别名见 §8）
pub enum OutputFormat { Text, Json }
pub enum DriftKind { MissingInDir, ChangedScript } // serde snake_case
pub enum MigrateStatus { UpToDate, Pending, Applied, Drift, Failed } // serde snake_case

pub struct DriftItem { pub id: String, pub kind: DriftKind, pub reason: String }

pub struct MigrateRequest {
    pub command: MigrateCommand,
    pub dialect: DialectKind,
    pub dir: PathBuf,
    pub database: String,      // 连接串或 SQLite 文件路径，绝不进入任何输出
    pub format: OutputFormat,
    pub allow_drift: bool,
}

impl MigrateRequest {
    pub fn new(dialect: DialectKind, dir: PathBuf, database: impl Into<String>) -> Self;
    pub fn with_command(self, command: MigrateCommand) -> Self;
    pub fn with_format(self, format: OutputFormat) -> Self;
    pub fn with_allow_drift(self, allow_drift: bool) -> Self;
}
```

### 4.2 报告

```rust
#[derive(Serialize, Deserialize)]
pub struct MigrateReport {
    pub status: MigrateStatus,
    pub dialect: String,
    pub pending: Vec<String>,
    pub applied: Vec<String>,
    pub drift: Vec<DriftItem>,
    pub checked: bool,
    pub applied_count: usize,
}
```

- `pending`：历史表尚未记录的本地迁移 id；
- `applied`：本次运行实际应用的 id（check 模式与幂等 no-op 为空）；
- `applied_count`：本次应用数量，与 `applied.len()` 一致；
- `checked`：评估是否在任何动作之前完成（恒为 `true`）。

### 4.3 错误

```rust
#[derive(thiserror::Error)]
pub enum MigrateError {
    Usage(String),
    UnknownDialect(String),
    DirMissing(PathBuf),
    Configuration(String),
    Io(String),
    Connect,
    Execution,
    DriftRejected(Vec<DriftItem>),
}

impl MigrateError {
    pub fn exit_code(&self) -> i32;   // 见 §5.2
    pub fn kind(&self) -> &'static str; // JSON 错误对象的机器可读类别
}
```

错误消息只承载类别与位置信息，**不包含连接串、SQL 原文或凭据**。

### 4.4 入口

```rust
pub async fn run(req: &MigrateRequest) -> Result<MigrateReport, MigrateError>;
```

内部先完成只读评估，Apply 分支在门控通过后才落库；返回报告或错误由调用方映射退出码。

## 5. CLI（`webx-ef-migrate`）

参数手写解析，不引入额外 CLI crate。

### 5.1 用法

```text
webx-ef-migrate [check|apply] [options]

  check     只读评估 pending / drift（默认，可省略）
  apply     门控通过后应用待执行迁移

  --dialect <sqlite|postgres|mysql>  目标方言（必填）
  --database <url|path>              连接串或 SQLite 文件路径（必填）
  --dir <path>                       迁移目录（必填）
  --format <text|json>               输出格式（默认 text）
  --allow-drift                      apply 允许在漂移存在时放行（漂移仍写入报告）
  -h, --help                         帮助
```

### 5.2 退出码

| 退出码 | 含义 | 典型情形 |
|---|---|---|
| `0` | up to date，或 apply 成功 | check 无 pending、无 drift；apply 全部应用；重复 apply 幂等 no-op |
| `1` | check 发现 pending 或 drift；apply 被漂移门控拒绝，或执行失败 | 待应用存在、漂移存在、`DriftRejected`、迁移脚本执行出错 |
| `2` | 用法 / 配置 / 方言 / 目录 / 连接类错误 | 缺必填参数、方言无法解析、目录不存在、清单损坏、数据库连不上、可选 provider 未编译 |

### 5.3 输出格式

- `--format json`：stdout 只打印**单个** JSON 对象。成功时是 `MigrateReport`；失败时是
  错误对象：

  ```json
  { "status": "error", "kind": "unknown_dialect", "error": "unknown dialect 'oracle'" }
  ```

- `--format text`：人类可读行输出到 stdout；错误信息到 stderr。
- 日志、警告、诊断一律走 stderr；stdout 不夹带其他内容。
- 无论哪种格式，连接串都不会 echoed 到 stdout 或 stderr。

## 6. check / apply 门控语义与只读保证

**check** 路径：

1. 校验目录存在；`MigrationStore::load_all()` 加载本地迁移。
2. 按方言构造 provider 选项。
3. 打开原始连接，对 `__ef_migrations_history` 发一条只读 `SELECT migration_id`：
   - 缺表错误按方言分类（PG `42P01`、MySQL `42S02`/`1146`、SQLite `no such table` 等），
     视为空集合；
   - 其他错误归为连接失败。
4. 读取侧车清单基线（§7），比对 pending 与漂移。
5. 返回报告；**不实例化写路径 DbContext，不调用会建表的引擎方法**。

**apply** 路径：

1. 跑完全相同的评估。
2. 存在漂移且 `allow_drift = false` → 返回 `DriftRejected`，**数据库零改动**。
3. 门控通过后：`DbContext::from_options` → `context.migrate(&dir)` 应用待执行脚本。
4. 应用成功后写侧车清单基线；`applied` 按 pending 顺序取本次实际应用数量。

**幂等**：rust-ef 引擎跳过历史表已记录的 id；重复 apply 的 `applied_count = 0`，状态为
`UpToDate`。

## 7. 漂移定义与基线清单

rust-ef 历史表没有 checksum 列，内容漂移只能靠目录侧基线比对。漂移分两类：

| 类别 | 判定 | 含义 |
|---|---|---|
| `missing_in_dir` | 历史表记录了某 id，但本地目录没有对应子目录 | 历史与目录失配；脚本被移除或换库时遗留 |
| `changed_script` | 已应用 id 的当前 `up.sql` / `down.sql` 哈希与基线不符 | 已落库的迁移脚本事后被改动 |

**基线清单**：apply 成功后在迁移目录旁写入 `webx-migrate.manifest.json`（FNV-1a 64 哈希，
十六进制十六位；哈希只用于跨运行检测误改，不是安全摘要，不引入外部哈希 crate）。

**基线缺失时的不可判定性**：若数据库由本 CLI 之外的工具初始化（目录旁没有清单），脚本级内容
漂移**无法验证**，此时不标记 `changed_script`；`missing_in_dir` 仍可由历史表直接判定。清单
损坏或不可读按配置/IO 错误失败关闭，不猜测基线。

`allow_drift = true` 时 apply 放行漂移，但报告 `drift` 列表照常列出；放行后清单刷新为当前脚本
的新基线。

**取舍说明**：没有在数据库里再建一张 companion checksum 表，避免维护第二套可能与历史表、
迁移源目录三者失步的账本，也保持迁移源目录干净。相应代价是清单随目录走，迁移目录被整体
复制/迁移时基线随之迁移。

## 8. 方言支持与差异

| 方言 | 编译方式 | `--database` 取值 | 备注 |
|---|---|---|---|
| SQLite | 默认编译 | 数据库文件路径 | 历史表/业务表在 check 阶段不创建 |
| PostgreSQL | optional feature `postgres` | `postgresql://user:pass@host/db` URL | TLS 跟随 rust-ef provider 默认（安全优先）；URL 可带 libpq 风格 `sslmode` / `sslrootcert`（driver 读取后者构造 `native-tls` 根证书，`verify-full`/`verify-ca`）；未编译 feature 时报用法错误 |
| MySQL | optional feature `mysql` | sqlx `mysql://user:pass@host/db` URL | provider 只解析 URL；TLS 由 URL `ssl-mode` / `ssl-ca`（sqlx 拼写 `verify_ca` / `verify_identity`，`ssl-ca` 为百分号编码的 PEM 路径）控制；ADO 风格 DSN 的归一化仅在测试 helper 内完成（见 §8.1） |

方言字符串解析别名：`postgres` 接受 `postgres` / `postgresql` / `pg`；`mysql` 接受
`mysql` / `mariadb`；`sqlite` 仅 `sqlite`。

### 8.1 TLS 与 DSN 归一化

库与 CLI 的连接策略沿用 rust-ef provider 默认：PG/MySQL 未显式给 TLS 模式时按安全默认
（Require）处理，本 CLI 不做隐式明文降级，也不猜测连接串格式。

驱动侧（发布库，`src/driver.rs`）：

- **PostgreSQL**：解析 URL 的 `sslmode` 与 `sslrootcert`（libpq 风格，值做百分号解码）。
  `sslrootcert` 指向 PEM 根证书时读入 `native-tls::Certificate::from_pem` 并加入
  `TlsConnector`，经 rust-ef `use_postgres_with` + `PgTlsMode::Require` 连接；`verify-ca`
  关闭主机名校验、`verify-full` 同时校验链与主机名；`disable`/`allow` 走明文；URL 中的
  `sslmode`/`sslrootcert` 参数在交给 rust-ef（其 URL 校验不接受未知参数）前剥离。配置错误
  映射为 `MigrateError::Configuration`，不回显连接串或路径。
- **MySQL**：连接串原样交给 rust-ef/sqlx，由 URL `ssl-mode` / `ssl-ca` 决定 TLS 模式与 CA。

`tests/realdb_test.rs` 内的测试 helper（仅 `#[ignore]` 真实库测试使用）提供显式、可审计的
环境归一化，转换结果与原值都不进入日志、断言或错误消息：

- **MySQL ADO DSN → URL**：`mysql://` / `mariadb://` 原样使用；否则按 ADO `key=value;...`
  解析，键别名大小写不敏感：`source`/`server`/`host`、`port`、`uid`/`user`、
  `pwd`/`password`、`database`/`initial catalog`；`source` 可含 `host:port`；密码与库名做
  百分号编码，拼成 `mysql://<uid>:<pwd>@<host>:<port>/<database>`（缺省端口 3306）。
- **显式 TLS 注入**：`RUST_EF_PG_SSLMODE` → `sslmode=<mode>`，`RUST_EF_PG_SSLROOTCERT`
  → 百分号编码的 `sslrootcert=<path>`（设置根证书且未设置模式时默认 `verify-full`）；
  `RUST_EF_MYSQL_SSLMODE` → `ssl-mode=<mode>`（sqlx 拼写，如 `verify_ca`），
  `RUST_EF_MYSQL_SSL_CA` → 百分号编码的 `ssl-ca=<path>`（设置 CA 且未设置模式时默认
  `verify_ca`）。CA 只从环境变量给出的路径读取，内容不打印、不落盘。

rust-ef 上游 TLS 能力核对（本地 `E:\GitCode\RF\rust-ef`，2.14.0）：

- PG：provider 支持 TLS（`native-tls` + `postgres-native-tls`），TLS 模式由连接串
  `sslmode` 决定；缺省无 `sslmode` 按 `Encrypted`（Require）处理（`crates/postgres/src/tls.rs`
  `pg_tls_preference`、`crates/postgres/src/provider.rs` `resolve_tls` / `PgTlsMode`）。
  `sslmode=disable` 选择 NoTls 明文。
- MySQL：provider 接受 URL `ssl-mode` / `sslmode` 参数选择 `Disabled`/`Preferred`/`Required`
  等（`crates/mysql/src/tls.rs` `tls_mode_from_connection_string`）；缺省无参数按 `Required`。

## 9. 安全与脱敏

- 连接串、密码、SQL 原文不进入报告、错误消息、日志或落盘 fixture。
- 真实数据库连接串只从环境变量读取（§11），不在代码、测试 fixture 或文档里写死。
- 外部传入的错误在构造 `MigrateError` 时已剥离底层 provider 细节，只保留类别。

## 10. CI 用法示例

迁移前先做只读 check，pending 或漂移直接使 CI 失败：

```bash
webx-ef-migrate check \
  --dialect postgres \
  --database "$POSTGRESQL_CONN" \
  --dir db/migrations \
  --format json \
  || exit 1

# 门控通过后再应用
webx-ef-migrate apply \
  --dialect postgres \
  --database "$POSTGRESQL_CONN" \
  --dir db/migrations \
  --format json
```

库方式调用：

```rust
use rust_webx_ef_migrate::{MigrateCommand, MigrateRequest, DialectKind, OutputFormat, run};

let request = MigrateRequest::new(DialectKind::Sqlite, migrations_dir, database_path)
    .with_command(MigrateCommand::Check)
    .with_format(OutputFormat::Json);

let report = run(&request).await?;
```

## 11. 测试矩阵

| 层级 | 位置 | 覆盖 |
|---|---|---|
| 库测试 | `tests/lib_test.rs` | 真空库只读 pending、apply 后 up to date、重复 apply 幂等、改脚本漂移、漂移拒绝 apply、`--allow-drift` 放行且仍报漂移、历史 id 目录缺失漂移、JSON 往返、方言解析、缺目录错误 |
| CLI 子进程测试 | `tests/cli_test.rs` | 经 `CARGO_BIN_EXE_webx-ef-migrate` 调子进程，断言退出码与 stdout JSON；默认子命令即 check；未知方言/缺参数退出码 2；text 格式人类可读 |
| 真实库测试 | `tests/realdb_test.rs` | `#[ignore]`，PG / MySQL 各一：check pending → apply → re-check up to date；唯一 pid+纳秒前缀的探针表与迁移 id；连接按 §8.1 注入 TLS；开跑前快照并清空 `__ef_migrations_history`（结束后恢复原行），避免共享库其它迁移 id 触发 `missing_in_dir` 漂移；结束后删除探针历史行并 DROP 探针表 |

运行方式：

```bash
# 默认（仅 SQLite）
cargo test -p rust-webx-ef-migrate

# 含 PG/MySQL 编译目标
cargo test -p rust-webx-ef-migrate --features postgres,mysql

# 真实库（需要环境变量，默认忽略）
cargo test -p rust-webx-ef-migrate --features postgres,mysql -- --ignored
```

PG 读取 `POSTGRESQL_CONN`（回退 `RUST_EF_PG_URL`），MySQL 读取 `MYSQL_CONN`（回退
`RUST_EF_MYSQL_URL`）。环境变量缺失时测试直接 skip，不失败。

### 11.1 真实库验证结果（本机环境，脱敏）

配置项：`POSTGRESQL_CONN` + `RUST_EF_PG_SSLROOTCERT`（PG 固定根 CA，`verify-full`）；
`MYSQL_CONN` + `RUST_EF_MYSQL_SSL_CA`（MySQL `verify_ca` CA 链校验）。均不降级明文、不使用
`.insecure()`。

| 方言 | 连接来源 | 状态 | 脱敏说明 |
|---|---|---|---|
| SQLite | 临时文件 | **通过** | 库测试 + CLI 子进程测试，全绿 |
| PostgreSQL | `POSTGRESQL_CONN` + `RUST_EF_PG_SSLROOTCERT`（`verify-full`） | **通过** | 真实库的根 CA 为私有 CA（不在操作系统信任库，平台信任栈校验失败）；注入固定根证书后 `native-tls` 完整校验证书链与主机名，check → apply → re-check 全链路通过 |
| MySQL | `MYSQL_CONN`（ADO DSN → URL）+ `RUST_EF_MYSQL_SSL_CA`（`verify_ca`） | **通过** | 服务端叶证书 CN 为通用名且无 SAN，`verify_identity` 无法匹配主机名；`verify_ca` 完成 CA 链校验；测试使用专用 `Travel` 库（utf8mb4），探针表与历史行在用例内清理 |

未设置 CA / TLS 模式时，PG/MySQL 测试按 provider 安全默认连接，环境不满足时返回连接类错误
（退出码 2 类别）。

## 12. 遗留风险与后续增量

- **侧车清单而非 DB 侧 checksum**：清单随目录走；目录被替换而清单未跟随，内容漂移会变为
  不可判定（按 §7 规则不标记），不产生误报。
- **不执行 down 脚本**：回滚能力留给后续版本。
- **TLS 由连接串显式控制，无独立 CLI 开关**：PG 认 URL `sslmode` / `sslrootcert`，MySQL 认
  URL `ssl-mode` / `ssl-ca`；未显式给出时沿用 rust-ef 安全默认（Require），fail-closed 不
  变。测试 helper 仅额外从环境变量注入模式与 CA 路径（§8.1）。
- **并发协调**：apply 沿用 rust-ef 引擎默认开启的服务端咨询锁（`rust_ef_migration_lock`，
  PG `pg_advisory_lock` / MySQL `GET_LOCK`，默认等待 30s），本 CLI 不自建第二把锁；check 只
  做只读 SELECT，不取锁。
- **MySQL DSN 格式**：rust-ef mysql provider 只接受 sqlx URL；CLI 不做隐式格式猜测。ADO 风格
  DSN 到 URL 的归一化目前只在测试 helper 内（§8.1）；若生产部署需要，后续再以加性配置入口提供。
