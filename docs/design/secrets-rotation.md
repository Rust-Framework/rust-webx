# 设计与红队记录 — W-13 配置与密钥轮换 / W-03 mTLS 客户端证书热加载

> 基线：`9c4480a`，分支 `w13-secrets-rotation`。
> 约束：2.x 公共 API 只加不改；既有公开 struct 不加字段；既有公开 enum 不加变体；
> 默认行为不变（轮换能力 opt-in，静态密钥路径保持）；不新增传输 / SHM / RPC / 第三方依赖。
> 结论先列：核心轮换原语、mTLS 证书热加载、PDP bearer 动态解析完成；JWT 签名密钥、
> JWKS 发布/验签双窗口、oauth2 服务凭据（client assertion / client credentials）轮换
> 均已按加性入口接线完成（见 §6），既有静态路径零变化；剩余为真实运行限制（§6.4）。

## 1. 范围与产物

| 能力 | 落点 | 状态 |
| --- | --- | --- |
| `ISecretProvider` 统一端口（env/file/store/命令占位） | `crates/core/src/secret_rotation.rs` | 完成 |
| `ISecretSnapshot<T>` / `SecretSnapshot<T>` 热快照、订阅、版本、双凭据窗口 | `crates/core/src/secret_rotation.rs` | 完成 |
| 启动摘要只显示来源与指纹，不打印密钥；指纹脱敏 | `secret_fingerprint` / `SecretSource` | 完成 |
| 低基数轮换指标（rotated / retained 计数） | `RotationMetrics` / `SecretSnapshot::metrics_snapshot` | 完成 |
| mTLS 客户端证书热加载（新连接生效、失败保留旧证书、脱敏） | `crates/client/src/client_identity.rs` | 完成 |
| PDP bearer 动态解析（快照每请求读取） | `crates/host/src/authorization_http.rs` | 完成 |
| JWT 签名密钥轮换接入（HS256 当前/上一代 + 非对称密钥集双窗口） | `crates/host/src/auth_jwt.rs` | 完成 |
| JWKS 发布 / 验签双窗口、retired keys 运行时切换 | `crates/host/src/auth_jwt.rs` `RotatingJwtKeySet` | 完成（验签侧既有 retired-key 机制保留） |
| oauth2 client assertion / client credentials 轮换接入 | `crates/auth/oauth2/src/client_assertion.rs`、`client_credentials.rs` | 完成 |

## 2. 核心原语设计（core）

### 2.1 端口与来源

- `ISecretProvider`（`#[async_trait]`）：`provide(name) -> Result<SecretValue, SecretError>`，
  默认 `source(name)` 返回来源描述。既有 `ISecretStore` 保持不变；`StoreSecretProvider` 把存量
  store 适配到新端口，便于迁移。`CommandSecretProvider` 是外部命令占位：trait 注入点就位，
  实际 argv / 超时 / 降权 / 输出解析尚未执行，当前解析为 `Unavailable`（fail-closed），不会
  静默起 shell。
- `SecretSource`：`kind`（env/file/store/provider/static/command）、`name`、`fingerprint`。
  `redacted()` 输出 `kind:name#fingerprint`，绝不携带材料。`Debug` 同样不落材料。

### 2.2 热快照与双窗口

`SecretSnapshot<T>`（`T: Send + Sync`）：

- 单一 `tokio::sync::watch` 通道发布整代 `SnapshotWindow<T> { current, previous, version }`，
  读者与订阅者看到同一代际，不存在“先改值后通知”的两阶段分歧。
- `set(value)`：旧 `current` 晋升为 `previous`（替换更早的 previous），版本号单调递增，
  通知订阅者，返回旧 current。
- `try_reload(produce)`：`Ok` 走 `set`；`Err` 状态保持不动，`retained` 计数 +1，错误原样
  返回供调用方分类告警。失败保留旧值，不中断在途业务。
- `subscribe()`：新订阅者从当前代际开始；`changed()` 在下次成功轮换后唤醒。
- 指标仅两个固定枚举计数（`rotated_total` / `retained_total`），不带密钥名 / kid 等高基数
  标签。

`RotatingSecret` 是面向单值凭据（JWT 密钥、PDP bearer 等）的便利包装，持有快照与来源描述。

### 2.3 指纹

`secret_fingerprint`：SHA-1 取材料前 8 字节的 16 位 hex。定位为诊断 / 相关性指纹，**不用于
安全决策**，不作为密钥校验摘要。同一材料稳定、轮换后变化，足以在启动摘要 / 日志里区分“哪一代
在役”，且不泄露密钥。测试断言：指纹长度 16、全 hex、同材料稳定、异材料不同、redacted 不含材料。

### 2.4 S3 增补：密钥写面与自举原语（2026-12-25）

- **写端口 `ISecretWriter`**（`crates/core/src/secrets.rs`）：与只读的 `ISecretStore` 分离（ISP），KMS/Vault 适配器不必被迫实现写。三个方法：
  - `put_if_absent(name, value) -> Result<bool, SecretError>`：原子"不存在才写"；`Ok(true)`=本次创建，`Ok(false)`=已存在且未改动。并发下只有一方返回 `true`，败者不动现有值。
  - `replace(name, value)`：临时文件 + fsync + 原子 rename；不跟随符号链接。
  - `delete(name)`：幂等删除，缺失返回 `Ok(())`。
- **`FileSecretStore` 写规则**：
  - secret 名校验复用 `path_for`（`[A-Za-z0-9._-]`，拒绝 `..` 与分隔符）；
  - Unix 临时文件 `O_CREAT|O_EXCL` + 模式 `0600`，写入后 `sync_all`，`rename` 到目标，目录 fsync；
  - 目标已存在且为符号链接 / 权限宽于 `0600` 时拒绝覆盖，返回 `Unavailable`，绝不改写现有文件；
  - `put_if_absent` 以 `create_new`（`O_EXCL`）保证并发下仅一方成功；
  - `read_only(root)` 构造的实例所有写方法返回 `Unavailable("store is read-only")`；`new(root)` 仍可写；
  - Windows 退化为 `create_new` / 原子 rename，保留 `symlink_metadata` 符号链接检查；
  - 失败 detail 只含路径与系统错误，永不含密钥值。
- **自举原语 `SecretMaterial` / `SecretFile`**（同模块，共用路径安全规则）：
  - `SecretMaterial(Zeroizing<Vec<u8>>)`：`Debug` 打码、Drop 清零、不可 `Clone`；`expose() -> &[u8]`、`into_zeroizing() -> Zeroizing<Vec<u8>>`。
  - `SecretFile::load_or_create(path, expected_len)`：文件必须存在、非符号链接、Unix 权限 `0600`、长度等于 `expected_len`；不存在则 CSPRNG（`getrandom::fill`）生成 `expected_len` 字节、`0600` 原子创建；并发创建失败则回读校验，绝不覆盖。已存在但权限过宽 / 长度不符 / 是符号链接 → `Err(Unavailable)`，绝不覆盖。`expected_len < 16` 拒绝（防误配弱密钥）；父目录不存在以 `0700` 创建；文件创建不继承 group/world 权限。
  - `SecretFile::load_existing(path, expected_len)`：只读加载，缺失返回 `NotFound` 语义，供 host 跨 crate 使用；present-but-invalid 仍为 `Unavailable`。
- **目录入口 `AesGcmSecretProtector::from_key_dir(dir, key_ids, active_key_id)`**（`crates/host/src/secret_protector.rs`）：
  - 每个 `key_id` 对应 `<dir>/<key_id>.key`（32 字节原始材料）；目录不存在以 `0700` 创建；
  - `active_key_id` 文件缺失时自动生成并持久化；其余 key id 必须已存在，缺失报 `Unavailable`；
  - `key_id` 进入文件名，沿用 `[A-Za-z0-9._-]{1,64}` 校验，防止 `../` 路径穿越；
  - 加载后交给 `from_keys` 统一校验（长度、重复、active 存在）。
- **多实例部署约束**：自动生成仅适用于**单实例首次引导**。多实例部署必须在每个节点预置同一密钥环（同一密钥目录 / 同一 KMS）；否则各节点生成不同密钥，节点 A 写出的密文节点 B 无法解密。轮换时部署新 active key、保留旧 key 供读，行在下一次写入时重加密。

## 3. mTLS 客户端证书热加载（client）

### 3.1 公开面（加性，不破坏 `HttpClientOptions`）

- `ClientIdentity`：解析后的证书链 + 私钥；`Debug` / 访问器只暴露指纹，私钥留在 rustls
  `CertifiedKey` 内。`from_pem(cert_pem, key_pem)` 校验链非空、PEM 可解、密钥与端实体证书
  匹配、crypto provider 可加载；错误文案面向运维、不含密钥材料。
- `ClientIdentitySnapshot`：持有在役代际；`set` 整代替换并把上一代返回给调用方（由调用方按需
  保留），`record_retained()` 记录一次失败保留；`version()` / `retained_total()` 诊断读数。只有成功解析
  的身份才会进入 `set`，失败解析不会替换在役证书；在途 TLS 会话本身持有旧 `CertifiedKey` 直到排空。
- `HotReloadClientCertResolver`：实现 rustls `ResolvesClientCert`，每次握手从快照读取最新身份；
  无身份时返回 `None`（不提供客户端认证，等价既有默认路径）。
- 新构造入口 `HttpClient::new_with_identity(name, options, snapshot)`；既有 `HttpClient::new`
  与 `HttpClientOptions` 字段不变。

### 3.2 生效边界（红队重点）

- **新连接生效**：resolver 在每次握手时读快照，握手发生在快照更新之后即使用新证书。
- **既有连接 / 池化连接**：已建立的 TLS 连接保留协商时的身份；池内连接在被排空前复用既有
  会话。轮换不对在途会话追溯生效，需要生效窗口时配合连接排空 / 池空闲超时。
- **失败保留**：新证书解析失败 → 快照保留旧证书，下一次握手继续用旧证书，不中断出站调用。
- **校验不降级**：证书 / 私钥匹配由 rustls `CertifiedKey::from_der` 校验；不跳过链校验、
  不关闭主机名校验；根证书路径仍走既有 `HttpClientOptions`（webpki roots 或企业 CA 包）。

### 3.3 依赖

复用既有 `rustls 0.23` / `hyper-rustls` / `rustls-pki-types`；未新增第三方 crate。证书解析
复用 core 既有指纹函数。

## 4. PDP bearer 动态解析（host）

- 新增 `RotatingBearerSource`：绑定 `Arc<dyn ISecretSnapshot<SecretValue>>`，每请求读取在役值；
  `Debug` 只带版本号。
- 新构造入口 `HttpAuthorizationClient::new_with_rotating_bearer(...)`；既有 `new`、
  `AuthorizationHttpConfig` 公开字段、静态 / store 来源路径不变。
- 解析顺序：轮换快照 > `secret_bearer`（store）> 静态 `bearer_token`。失败语义保持
  fail-closed：快照取值本身不抛；底层凭据不可用时沿用既有 503 路径。

## 5. 红队审查

### 5.1 竞态轮换

- 快照整代替换 + 单一 watch 通道：读者要么看到旧整代、要么看到新整代，不会读到半更新的
  字段组合。`previous` 仅在成功 `set` 后晋升，轮换失败期间窗口不滑动。
- 订阅者先拿当前代际再 `changed()`；不存在漏看（首播即当前值）。

### 5.2 旧密钥滥用

- 双窗口保留上一代是为在途请求 / 未过期令牌收尾；旧代际只在 `previous` 中保留一代，下一次
  成功轮换即被挤出。验签侧既有 retired-key 机制承担“旧令牌在宽限期内仍可验签”的窗口，
  签名侧不得长期保留多代私钥。
- 旧代际不参与新签名 / 新断言：轮换签发器只取快照当前代际；旧密钥只用于验签兼容窗口。

### 5.3 时钟

- JWT / OAuth 接线沿用既有注入时钟，不读 `SystemTime::now()` 做安全判断。

### 5.4 文件替换半写

- 快照只接受“已完整解析成功”的材料；文件被半写 / 截断导致解析失败时，`try_reload` /
  `record_retained` 保留旧值并计数，不会把半写材料装上。读取方（env/file store）后续接入时
  应在解析成功后再发布快照，避免裸读文件内容直接入窗。

### 5.5 指纹 / 材料泄露

- 启动摘要、`Debug`、错误文案、指标标签均不含材料；指纹是单向截断摘要，反推不出材料。
- `SecretValue` 既有 zeroize 语义保持；`ClientIdentity` 不渲染私钥 / PEM 块。
- 测试断言 redacted / Debug 不含 `PRIVATE KEY`、`BEGIN`、密钥明文。

### 5.6 TLS 连接复用旧证书边界

- 见 §3.2：轮换只对握手后的新连接生效；池化 / 在途连接沿用旧身份。文档与构造入口注释明确
  该边界，不宣称“热替换已建立连接”。
- resolver 为 `Send + Sync`，`Debug` 脱敏；不持有可被闭包捕获的原始 PEM。

### 5.7 兼容性核查

- 未改既有公开方法签名；未给公开 struct 加公开字段；未给公开 enum 加变体。
- 新增的轮换字段（PDP `rotating_bearer`、host `rotating_hmac`、oauth2 `rotating_secret` /
  `rotating_signing`）均为**私有**字段；`SigningMaterial` 是私有枚举，追加变体不触及公开面；
  `AuthorizationHttpConfig` / `ClientCredentialsConfig` 既有公开字段未动。
- 无新 crate、无新传输 / SHM / RPC 依赖；Cargo.lock 未引入新第三方包。

## 6. 运行时接线（加性入口，静态路径零变化）

### 6.1 JWT 签名密钥轮换（host）

- HS256：`JwtTokenIssuer::from_rotating_secret(Arc<dyn ISecretSnapshot<SecretValue>>,
  lifetime)` 每次签发读取在役秘密；`JwtAuth::from_validation_with_rotating_secret(validation,
  snapshot)` 验签先试当前秘密、再试上一代秘密，首验通过即返回。
- 非对称密钥集：`RotatingJwtKeySet` 包 `Arc<SecretSnapshot<Arc<JwtSigningKey>>>` + 静态
  `retired: Vec<Jwk>`；`initial(active)` / `with_retired(active, retired)` /
  `rotate(next)` / `active()` / `previous()` / `jwks()` / `verification_resolver()` /
  `metrics()`。`JwtTokenIssuer::from_rotating_key_set(Arc<RotatingJwtKeySet>, lifetime)` 用
  在役密钥与对应 `kid` 签发新令牌。
- 既有 `JwtTokenIssuer::from_secret` / `from_key_set`、`JwtAuth::new` /
  `from_validation` / `from_validation_with_resolver` 把轮换字段置 `None`，静态 HS256
  与非对称路径行为与此前一致。`SigningMaterial` 是私有枚举，追加变体不触及公开 API。
- 轮换失败：快照 `try_reload` 保留旧值并计数；在途令牌在双窗口内继续验签，旧代际不参与
  新签名 / 新断言。

### 6.2 JWKS 发布 / 验签双窗口（host）

- 发布侧 `RotatingJwtKeySet::jwks()` 输出在役公钥 + 上一代公钥（宽限窗口）+ 静态 retired
  公钥；每个 `kid` 独立可辨。`rotate()` 后上一代进入窗口，再下一次成功轮换即把更早一代
  挤出。
- 验签侧 `verification_resolver()` 用 `StaticKeyResolver::push_jwk` 装载在役 / 上一代 /
  静态 retired 三代密钥；既有 `RetiredSigningKeys` 与 local-first resolver 机制保留不变。
- 远端 JWKS 源的热刷新仍走既有 `IJwtKeyResolver` 端口，本切片未改动。

### 6.3 oauth2 服务凭据轮换（client assertion / client credentials）

- `RotatingAssertionKey`：`initial(config: &PrivateKeyJwtConfig)` 解析初始私钥；
  `rotate_pem(private_pem: &str) -> Result<()>` 经快照 `try_reload` 整代替换，解析失败
  保留旧钥并记 retained；`current()`（pub(crate)）与 `metrics()` 暴露在役代际与低基数
  计数。`Debug` 只带诊断信息，不落私钥材料。
- `ClientCredentialsClient::new_with_rotating_secret(config, http, clock, snapshot)` 与
  `new_with_rotating_assertion(config, http, clock, Arc<RotatingAssertionKey>)` 为加性构造；
  既有 `new` 路径两个轮换字段置 `None`。`build_request` 优先级：轮换 assertion → 静态
  `config.assertion` → 轮换 secret 在役值 / 静态 `client_secret`。
- 轮换后已缓存的 access token 仍存活到刷新点；需要强制下次交换使用新钥时调用既有
  `invalidate()`（见 §6.4）。

### 6.4 真实限制（未伪造完成）

- **缓存令牌存活期**：oauth2 已缓存 access token 在凭据轮换后仍有效到其过期 / 刷新提前量
  点；轮换不会追溯吊销在途授权。调用方在轮换窗口后按需 `invalidate()` 强制下次交换用新钥。
- **组合根未自动接线**：新轮换入口是加性构造函数，供 DI / 组合根注册使用；`HostBuilder` /
  既有 `Jwt.Secret` / `Jwt.Signing` / `RetiredSigningKeys` 启动路径未自动挂载快照，静态
  启动行为不变。
- **外部命令占位**：`CommandSecretProvider` 仍是 fail-closed 占位（解析为 `Unavailable`），
  尚未实现 argv / 超时 / 降权 / 输出解析。
- **连接复用边界**：mTLS 轮换只对握手后的新连接生效；池化 / 在途连接沿用旧身份（§3.2）。

## 7. 测试证据

- core `secret_rotation`：快照切换 / 通知、失败保留与计数、晚订阅者起点、store 适配、命令
  占位 fail-closed、四类凭据（JWT HMAC / JWKS 签名 / 服务凭据 / PDP bearer）双窗口与指纹差异、
  `RotatingSecret` 来源与双窗口。
- client `client_identity`：有效对解析与 Debug 脱敏、空链 / 错配密钥拒绝、快照代际替换与失败
  保留、resolver 最新身份与空身份省略。
- host PDP：`RotatingBearerSource` 读取最新代际并保留上一代。
- host JWT：轮换 HS256 旧令牌在窗口内仍可验签、新令牌用新钥、窗口结束后旧钥被拒；轮换失败
  保留旧秘密；`RotatingJwtKeySet` 轮换后 JWKS 同时含旧新公钥、旧令牌可验、下一代轮换后旧钥
  从验签窗口移除。
- core 写面 / 自举：`put_if_absent` 创建后二次返回 `false`；16 路并发仅一方 `true`；`replace`
  后权限仍 `0600`；已存在 `0644` 文件拒绝且不覆盖；符号链接在写路径全平台拒绝；`read_only`
  三种写方法 fail-closed；`delete` 幂等；`SecretFile` 空 / 截断文件拒绝且不覆盖；长度 `<16`
  拒绝；loose-perms 自举文件不被覆盖；`SecretMaterial` Debug 打码；`from_key_dir` 首次生成
  active、二次加载一致可解密、非 active 缺失报错、穿越 key id 拒绝。
- oauth2：轮换 assertion 后新断言用新钥验签、旧断言旧钥仍可验、旧钥验新断言失败；轮换 secret
  后下次取令牌用在役新钥、上一代留在窗口内；解析失败保留旧凭据。

门禁：`cargo +1.99.1 fmt --all -- --check`、`cargo +1.99.1 clippy --workspace --all-targets
-- -D warnings`、相关包测试（尽量全 workspace）。
