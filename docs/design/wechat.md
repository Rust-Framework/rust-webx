# 微信登录协议（网页扫码 / 小程序 `code2session`）

> 来源：RXStudio `server/docs/99-feedback/08-wechat-mini-upstream-proposal.md`（2026-12-14），
> 按 rust-webx 2.10.0 源码重新核验。本页是微信登录的协议边界、API 形状、配置状态与安全
> 要求的**唯一权威页**；使用方式在 [oauth2-social.md](../rust-webx/09-auth-security/oauth2-social.md)，
> 错误码归属见 [error-codes.md](error-codes.md) §4。实现落点：
> [`crates/auth/oauth2/src/wechat`](../../crates/auth/oauth2/src/wechat/mod.rs)。

## 1. 两条协议，一个 vendor 命名空间

微信的网页扫码登录与小程序登录是两条不同协议，框架不把它们塞进同一个
`OAuth2Client`，也不复制两套 HTTP 栈：

| | 网页扫码（已有） | 小程序登录（本迭代新增） |
|---|---|---|
| 入口 | `OAuth2Provider::wechat()` | `wechat::mini::WechatMiniClient` |
| 换身份 | `sns/oauth2/access_token` → `sns/userinfo` | `sns/jscode2session` → `openid`（可选 `unionid`） |
| 凭证 | `appid` + `secret` + `redirect_uri` | `appid` + `secret` + `js_code`（无 redirect） |
| 交互 | 浏览器回调、`state`、PKCE | 无浏览器、无回调、无 `state` |
| 返回敏感物 | access token | `session_key`（对称密钥，**不得外泄**） |
| Framework 归属 | provider preset，保持不动 | 专用协议客户端，置于 `wechat::mini` |

`rust-webx-oauth2` 用 `wechat` 作为微信 vendor 命名空间：`wechat::mini` 承载小程序协议，
网页扫码仍是 provider 表里的一个 OAuth 2.0 preset。旧路径
`OAuth2Provider::wechat()` 的签名与行为不变。

## 2. API 形状

规范路径是 `webx_oauth2::wechat::mini::*`；为便于使用，`WechatMiniConfig`、
`WechatMiniClient`、`MiniIdentity`、`ERROR_INVALID_CODE` 同时从 `wechat` 模块和
crate 根重导出。

```rust
pub struct WechatMiniConfig {
    pub appid: String,
    pub secret: String,
    pub code2session_url: String,
    pub allow_private_networks: bool,
    pub timeout: Duration,
}

impl WechatMiniConfig {
    pub fn new(appid: impl Into<String>, secret: impl Into<String>) -> Self;
    pub fn with_endpoint(self, url: impl Into<String>) -> Self;
    pub fn allow_private_networks(self, allow: bool) -> Self;
    pub fn with_timeout(self, timeout: Duration) -> Self;
    pub fn is_configured(&self) -> bool;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MiniIdentity {
    pub openid: String,
    pub unionid: Option<String>,
}

impl WechatMiniClient {
    /// 构造期校验配置（凭据必须两半都非空）；失败即启动期失败。
    pub fn new(config: WechatMiniConfig) -> Result<Self>;
    /// 显式未配置客户端：不构建 HTTP 客户端，每次调用返回 503 且不发请求。
    pub fn disabled() -> Self;
    /// 是否为已配置客户端（两半凭据都存在）。
    pub fn is_configured(&self) -> bool;
    /// 一次 `wx.login()` code → 稳定身份；不重试、不持久化。
    pub async fn code2session(&self, code: &str) -> Result<MiniIdentity>;
}
```

`WechatMiniClient` 持有框架 `webx_client::HttpClient`（连接池、超时、SSRF 守卫），
不新增 HTTP 抽象；应用在组合根构造一次，以 `Arc<WechatMiniClient>` 注册为 DI 单例。
客户端不依赖 DI，也不需要 `rust-webx-host` 额外注册方法。

## 3. 配置状态与启动期失败关闭

| `appid` | `secret` | `WechatMiniClient::new` | `code2session` |
|---|---|---|---|
| 非空 | 非空 | `Ok`，已配置 | 正常调用 |
| 任一为空（或仅空白） | 任一为空（或仅空白） | `Err(dependency_injection)` | 不适用 |
| —（使用 `WechatMiniClient::disabled()`） | — | `Ok`，未配置 | `503 service_unavailable`，不构建 HTTP 客户端、不发请求 |

`WechatMiniClient::new` 会对 `appid`、`secret` 与端点做首尾空白裁剪，并要求两半凭据都非空，
任何缺失都让启动失败。

端点在构造期解析与校验：

- 必须是无 fragment 的绝对 URL；
- 默认 `https://api.weixin.qq.com/sns/jscode2session`；
- 仅 `https://`，或 **loopback** `http://`（`localhost` / `127.0.0.0/8` / `::1`）且
  `allow_private_networks(true)` 时接受；
- `timeout` 默认 10s、上限 30s（超出截断到 30s）、0 视为配置缺陷；
- `allow_private_networks` 同时传给 `HttpClientOptions`，SSRF 守卫保持一致。

可选功能关闭必须显式走 `WechatMiniClient::disabled()`（返回 503、无 HTTP 客户端）；
“空凭据构造新客户端”是配置错误（启动失败）。这同时满足 fail-closed 与可选部署，且不把
“看起来已配置”的客户端放进运行期。

## 4. 安全契约（框架统一实现）

1. **`session_key` 不落地**：响应反序列化结构体不声明 `session_key`，serde 在解析阶段直接
   丢弃未知成员；不保留原始 JSON，不写存储，不出现在任何值、`Debug`、错误或日志中。
2. **`errmsg` 不回显**：上游 `errmsg` 不进入 detail/operator/日志；仅以 `debug` 记录
   `errcode` 与静态失败分类。
3. **`secret` 不泄漏**：只在 `code2session` 请求的 query 中发送；`WechatMiniConfig` /
   `WechatMiniClient` 的 `Debug` 脱敏。失败路径绝不格式化请求 URL、`HttpClientError`
   或响应体（`InvalidUrl` 等错误文本可能包含带 `secret` 的 URL）。
4. **查询参数**：`appid`、`secret`、`js_code`、`grant_type` 全部按 RFC 3986 非保留字符规则
   编码（空格为 `%20`，不是 `+`）；保留端点已有 query。
5. **边界**：响应体上限 16 KiB；`request_timeout` 与 `read_timeout` 均取客户端超时；
   仅一次 GET、无重试（`wx.login()` code 一次性）；调用前 `trim()`，空白 code 在发请求前
   返回 400。
6. **无误用路径**：不提供 `into_identity()`；`MiniIdentity` 只有 `openid`/`unionid`，
   小程序首登拿不到昵称/头像/邮箱，强行返回空 profile 会误导调用方。

## 5. 错误语义与错误码归属

| 场景 | HTTP | `code` | 说明 |
|---|---|---|---|
| 空白 `code` | 400 | `validation_failed` | 不发起请求 |
| 显式 `disabled()` 客户端 | 503 | `service_unavailable` | 不构建 HTTP 客户端、不发起请求 |
| `errcode != 0`、传输失败、非 2xx、非 JSON、响应过大、缺 `openid` | 401 | `invalid_code` | 固定安全 detail；`retryable = false` |
| 构造期配置缺陷（凭据缺失/端点/超时） | 500 | `dependency_injection` | 启动失败，operator 不含凭据 |

`ERROR_INVALID_CODE = "invalid_code"` 是 **`rust-webx-oauth2` 协议适配器自有码**：
固定 401、不可重试，由 `wechat::mini::ERROR_INVALID_CODE` 公开常量声明。它经
`AppError::new(ErrorKind::Unauthorized, ERROR_INVALID_CODE)` 返回，**不**加入通用
`webx_core::error_codes::ERROR_CODES`：该注册表的权威在 rust-core，只覆盖核心
构造器/kind 映射的通用码；适配器协议码由所属 crate 以公开常量 + rustdoc 作为契约
（规则见 [error-codes.md](error-codes.md) §4）。应用若需要区分此失败，匹配
`error.code() == ERROR_INVALID_CODE` 即可，不要解析 detail。

## 6. 明确不做

- 账号绑定/建号/租户解析/会话签发/审计：全部是应用策略，框架只返回身份；
- 不把 `openid`/`unionid` 加入框架 `TokenClaims` 或 JWT 常规声明：`openid` 是微信
  app-scoped 标识，不是 OIDC 的 `sub`，也不是跨 provider 的通用声明；应用应把
  `(provider, openid)` 解析为本地账号并以本地用户 ID 作为 `sub`。确需在令牌中携带时，
  由应用通过 `TokenClaims::with_claim("wechat_openid", ...)` 这类**命名空间私有声明**写入
  `extra`，不要使用无限定的 `openid`；`unionid` 更不应进入令牌；
- `getPhoneNumber` 解密、手机号获取、`unionid` 跨应用身份解析；
- webhook/回调端点（小程序无回调）；
- 持久化、自动重试、缓存 code/身份；
- 把网页扫码与小程序强制合并成同一个 trait 或统一结果类型。

## 7. 验收与测试

- 单元测试（`wechat/mini.rs`）：配置校验、空/半配置拒绝、`disabled()` 状态、超时上限、
  端点协议与 loopback 规则、凭据与端点裁剪、`Debug` 脱敏（含 URL 凭据/query）、RFC 3986
  query 编码与既有 query 保留。
- 集成测试（[`crates/auth/oauth2/tests/wechat_mini_test.rs`](../../crates/auth/oauth2/tests/wechat_mini_test.rs)）
  使用本地 TCP mock：`session_key`/`errmsg` 哨兵不泄漏、`errcode` 映射与优先级、
  缺 `openid`、非 2xx、非法 JSON、16 KiB 上限、超时、传输失败、禁用客户端 503 且零请求、
  空白 code 400 且零请求、一次调用只发一次请求；[`wechat_mini_logs_test.rs`](../../crates/auth/oauth2/tests/wechat_mini_logs_test.rs)
  在独立测试进程中捕获 `tracing` 日志并断言不含敏感哨兵。
- 发布验证：`cargo test -p rust-webx-oauth2 --locked`、`cargo clippy -p rust-webx-oauth2
  --all-targets -- -D warnings`、`cargo fmt --all --check`、rustdoc `-D warnings`。

## 8. 下游接线（RXStudio / Arc）

1. 组合根用 `WechatMiniConfig::new(appid, secret)` 构建并注册
   `Arc<webx_oauth2::WechatMiniClient>`；部署配置解析继续留在应用侧。
2. handler 注入 `Arc<WechatMiniClient>` 并调用 `code2session(&code).await?`；
   按 `MiniIdentity` 做账号解析/绑定/会话签发。
3. 删除应用侧 `handlers/src/auth/miniprogram/client.rs` 的自研 HTTP 实现；
   未配置时注册 `WechatMiniClient::disabled()`（客户端自身返回 503）；原 `enabled()` 预检查
   移除或改用 `is_configured()`。账号策略（`login.rs` 的建号/邮箱/租户逻辑）保持不变。
4. 若业务需要区分登录失败，比较 `error.code() == ERROR_INVALID_CODE`。

## 9. 相关

- [oauth2-social.md](../rust-webx/09-auth-security/oauth2-social.md)：社交登录与小程序用法
- [error-codes.md](error-codes.md)：HTTP 错误码注册表与边界
- [`wechat/mini.rs`](../../crates/auth/oauth2/src/wechat/mini.rs)：实现与安全注释
