# 服务令牌出站集成（W-03）

> 迭代：W-03「服务令牌出站集成（P0-min，不含 DPoP）」。
> 范围依据：报告《upstream-service-split-iteration-plan》§5.6、§6.1。
> 状态：实现落地；mTLS 客户端证书依赖 W-13，DPoP 明确列为 P2。

## 1. 背景与目标

服务到服务调用需要把机器身份令牌附着到出站请求上。本迭代在不改变既有匿名客户端行为的前提下，提供：

1. RFC 7523 `private_key_jwt`（RS256）客户端断言认证，作为共享密钥之外的加性认证模式；
2. 命名出站客户端的服务令牌附着（自动 `Authorization: Bearer <token>`）；
3. 对资源服务器 `401 invalid_token` 的单次强制刷新重试，受幂等闸门约束；
4. 明确标注 mTLS 客户端证书（热加载）与 DPoP 的边界。

默认关闭：未注册令牌包装的客户端行为与 M1 基线完全一致；`HttpClientOptions` 公共字段不变，既有 `add_http_client` / `add_http_client_with_policy` 默认行为不变。

## 2. 端口与依赖方向

依赖方向保持单向，不形成环：

```text
rust-webx-core            IClientCredentials 端口（token / invalidate）
        ▲
        │
rust-webx-oauth2          ClientCredentialsClient：缓存、提前刷新、并发单飞、失败不缓存
        ▲
        │
rust-webx-client          ServiceTokenHttpClient：只依赖 core 端口，不感知 OAuth2 实现
        ▲
        │
rust-webx-host            HostBuilder 注册辅助方法
```

- `rust-webx-core::security::IClientCredentials` 端口新增一个默认 no-op 方法
  `invalidate()`：缓存实现覆写它以丢弃已缓存令牌；无缓存的实现保持默认空实现。
  这是 trait 的加性默认方法，不破坏既有实现。
- `rust-webx-oauth2::ClientCredentialsClient` 覆写 `invalidate()`，清空 `(scope, audience)`
  缓存桶；失败响应本就不缓存，行为不变。

## 3. 客户端认证模式

### 3.1 共享密钥（默认，行为不变）

既有 `ClientSecretAuth::Basic` / `ClientSecretAuth::Post` 保持不变：默认 Basic，
密钥只在端点认证时使用，不进入 Debug。

### 3.2 RFC 7523 `private_key_jwt`（加性）

`PrivateKeyJwtConfig` 通过 `ClientCredentialsConfig::with_private_key_jwt(...)` 注入。
配置存在时，令牌请求改为：

- `client_assertion_type=urn:ietf:params:oauth:client-assertion-type:jwt-bearer`
- `client_assertion=<RS256 JWT>`
- 不再发送 Basic 密钥头，也不在表单中提交 `client_secret` / `client_id`（身份由断言承载）。

断言 claims（RFC 7523 §3.1）：

| Claim | 值 |
| --- | --- |
| `iss` / `sub` | 注册的 `client_id` |
| `aud` | 令牌端点 URL；可通过 `PrivateKeyJwtConfig::with_audience` 覆盖 |
| `jti` | 随机 UUID（每次断言新鲜，作为重放 nonce） |
| `iat` | 当前 Unix 秒 |
| `exp` | `iat + ttl`，TTL 钳制在 `[60s, 300s]`（默认 120s，上限 5 分钟） |

签名：RS256（PKCS#1 v1.5 + SHA-256），使用既有 `rsa` / `sha2` / `base64` 依赖，
不新增第三方 crate。私钥在客户端构造时一次性解析（PKCS#8 `BEGIN PRIVATE KEY` 或
PKCS#1 `BEGIN RSA PRIVATE KEY`），启动期即拒绝畸形 PEM。

**保密边界**：私钥 PEM、断言、签名一律不进入 `Debug`、日志、span 或面向调用方的错误；
`PrivateKeyJwtConfig` 与内部 `SigningKey` 的 `Debug` 均把私钥材料渲染为 `<redacted>`。

缓存、提前刷新、并发单飞、失败不缓存等语义与共享密钥模式完全沿用：断言本身只在
每次实际打令牌端点时重新签发，`jti` 每次不同。

## 4. 出站令牌附着

`webx_client::ServiceTokenHttpClient` 包装任意 `IHttpClient`：

- 发送前通过 `IClientCredentials::token(scope)` 取令牌；
- 替换（而非追加）请求上既有的 `authorization` 头，附着 `Authorization: Bearer <token>`；
- **fail-closed**：取令牌失败时请求不发出，返回错误。令牌获取失败映射为
  `HttpClientError::Protocol`（固定、不可重试），避免策略层对故障令牌端点重试放大；
  通过 `execute_authenticated()` 注入具体类型时保留 core `Error` 的
  status / code / retryable 分类。

### 4.1 包装顺序（避免重试放大）

外层到内层：

```text
ServiceTokenHttpClient   ← 拥有 401 invalid_token 刷新重试
        │
PolicyHttpClient          ← 拥有 connect / timeout / 429 / 5xx 有界重试、隔舱、熔断
        │
HttpClient（传输）
```

两层重试职责不重叠：策略层不重试 401；令牌包装层不处理 connect/timeout/429/5xx。
两者不会互相放大。

## 5. `401 invalid_token` 刷新重试

### 5.1 触发信号（仅明确信号）

只在以下任一明确信号出现时刷新：

- `WWW-Authenticate: Bearer …, error="invalid_token"`（参数解析，大小写不敏感）；
- 或 `application/problem+json`（及等价 JSON）体中 `error` / `code` 字段为
  `invalid_token`。

其他 401（例如 `insufficient_scope`、未带错误参数的 401）原样透传，不刷新。

### 5.2 闸门（一次、受限、不放大）

- 仅 `Idempotency::Safe` / `Idempotency::Key(_)` 允许刷新重试；`Unsafe` 与单次使用的
  流式请求体不重试；
- 每个请求最多刷新一次：第二次 401 直接返回，不再打令牌端点；
- 刷新前先 `invalidate()` 丢弃被拒令牌；刷新失败不缓存，错误返回调用方；
- 并发 401 复用 `ClientCredentialsClient` 的按缓存键单飞：失效后的首个调用方取新令牌，
  其余调用方在飞内等待，令牌端点不会被每个请求各打一次。

## 6. 配置占位（本期程序化注册）

本期通过 composition root 程序化注册，不新增 serde 配置节：

- `HostBuilder::add_http_client_with_service_token(name, client, credentials)`
  仅挂令牌包装；
- `HostBuilder::add_http_client_with_policy_and_service_token(name, client, policy, credentials)`
  同时挂策略与令牌包装（令牌层在外）。

规划中的配置节（对齐 W-06 策略配置与 W-13 密钥热加载，本期不落地）：

```jsonc
"Http": {
  "Clients": {
    "billing": {
      "BaseUrl": "https://billing.internal",
      "ServiceToken": {
        "Audience": "https://billing.internal",
        "Scopes": ["billing.write"],
        "ClientId": "webx-backend",
        "Assertion": { "PrivateKeyFile": "secrets/svc-client.pem" }
      }
    }
  }
}
```

旧配置不受影响；配置节落地时遵循 `core/config.rs` 的 serde / 校验 / 默认关闭风格。

## 7. mTLS 客户端证书（依赖 W-13，本期未实现）

**现状评估**：出站 TLS 由 `rustls::ClientConfig` 构建，当前调用
`.with_no_client_auth()`。rustls 支持 `.with_client_auth_cert(certs, key)`，技术 seam 存在。

本期不实现完整 mTLS，原因（受既有边界限制，不硬造伪实现、不新增传输或 crate）：

1. `HttpClientOptions` 公共字段在本轮加性约束下冻结，没有挂客户端证书/私钥的位置；
2. 证书与私钥的热加载、轮换双凭据窗口依赖 W-13 的密钥热快照能力（`ISecretProvider`
   刷新语义），而 W-13 属 P1；
3. 客户端 TLS 配置在 `HttpClient::new` 时一次性构建，热加载需要重建 rustls 连接器 /
   hyper-rustls 连接器，属于传输生命周期改动，超出本迭代边界。

**保留的接口/配置占位**（W-13 落地时接入）：

- 配置形如上节 `ServiceToken` 旁的 `ClientCertificate: { CertificateFile, KeyFile }`；
- 私钥经 `ISecretStore` 解析，文件权限检查（私钥 600），密钥材料不进 Debug/日志；
- 轮换期保留新旧双证书，握手失败不静默降级为匿名客户端。

**本切片边界**：不提供空转的轮换接口或“换了但不生效”的占位运行时路径；不做匿名连接降级、
跳过证书校验、回退内存密钥。W-13 验收须覆盖：证书轮换后新连接生效；新加载失败保留旧证书且
不中断在途连接；路径 / 权限 / 解析错误不泄露密钥内容；轮换接缝走加性内部类型，默认 off。

## 8. DPoP（P2，明确不做）

DPoP 证明（独立的 HTTP 方法/URL 绑定签名头）属 P2 范围，本迭代不提供出站 DPoP 签发、
不预留半成品接口。

## 9. 测试证据

| 关注点 | 测试位置 | 覆盖分支 |
| --- | --- | --- |
| 断言请求形状（无密钥、jwt-bearer） | `crates/auth/oauth2/tests/client_assertion_test.rs` | 表单/头断言 |
| 断言 claims + RS256 签名验签 | 同上 | iss/sub/aud/jti/iat/exp；篡改签名验签失败 |
| audience 覆盖、TTL 钳制 | 同上 | 60s 下限测试覆盖；300s 上限钳制在实现中（无 fixture 往返） |
| 断言每次新鲜 jti | 同上 | 两次签发 jti 不同 |
| 畸形 PEM 启动失败、Debug 脱敏 | 同上 | 构造错误；PEM 不出现在 Debug |
| 令牌附着 Bearer | `crates/client/tests/service_token_test.rs` | 成功路径、头替换 |
| 401 invalid_token 刷新（Safe/Key） | 同上 | WWW-Authenticate、problem+json 两条信号 |
| 不刷新：Unsafe / 其他 401 / 二次 401 | 同上 | 闸门、非 invalid_token、只重试一次 |
| fail-closed | 同上 | 令牌失败不发请求；core Error 分类保留 |
| 失效后并发刷新单飞 | `crates/auth/oauth2/tests/client_credentials_test.rs` | 8 并发，端点仅一次重取 |
