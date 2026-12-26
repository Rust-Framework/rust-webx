# S3 对象存储适配器（rust-webx-storage-s3）

> 状态：已落地。`crates/storage/s3` 实现 core 的 [`IObjectStore`](../rust-webx/04-architecture/crate-layout.md)
> 端口，对接 S3 兼容 REST 端点（AWS S3、MinIO 等）。签名委托
> [`aws-sigv4`](https://crates.io/crates/aws-sigv4)，适配器不手写 SigV4 密码学。
> 本文记录能力矩阵、配置、错误语义、寻址方式、依赖边界与验证覆盖；行为基准以
> core `storage` 端口与 S3 官方 API 文档为准。

---

## 0. 结论摘要

1. **领域组 crate**：`crates/storage/s3`（包名 `rust-webx-storage-s3`，库名
   `rust_webx_storage_s3`）。core / umbrella 不依赖该 crate，应用显式 opt-in，符合
   「core 不出现领域词、umbrella 不链接适配器」的分层约束。
2. **端口纯加法实现**：适配器实现 core `IObjectStore` 全部方法，包括本轮在 core
   新增的可选能力 `presign_get` 与 `list_prefix`；既有内存/文件系统存储零改动。
3. **签名不自制**：SigV4 计算（规范请求、字符串待签、派生签名密钥、
   `x-amz-content-sha256`、`x-amz-date`、Authorization / 查询串签名）全部交给
   `aws-sigv4`；适配器只组装请求、选择签名位置与设置项。
4. **传输与时钟可注入**：默认传输走框架出站 HTTP 客户端（`webx_client`，hyper +
   hyper-rustls 单栈）；测试注入 mock 传输回放缓冲响应，时钟可固定以复现签名向量。
5. **错误不泄露密钥**：非 2xx 映射为 core `Error`，消息只带 HTTP 状态与 S3
   `<Code>`，不含 Authorization 头、签名值或密钥。

---

## 1. 能力矩阵

| `IObjectStore` 方法 | S3 实现 | 端点 / API | 备注 |
|---|---|---|---|
| `put` | ✅ | `PUT /{bucket}/{key}` | ETag 取自响应 `ETag`（去引号）；大小为请求体字节数 |
| `get` | ✅ | `GET /{bucket}/{key}` | 404 → `Ok(None)`；类型取响应 `Content-Type`，大小取 `Content-Length` |
| `head` | ✅ | `HEAD /{bucket}/{key}` | 404 → `Ok(None)` |
| `delete` | ✅ | `DELETE /{bucket}/{key}` | 404 幂等成功 |
| `begin_upload` | ✅ | `POST /{bucket}/{key}?uploads=` | 解析 `<UploadId>`；不透明 `UploadId` 内同时保存 S3 upload id 与对象 key |
| `put_part` | ✅ | `PUT /{bucket}/{key}?partNumber=N&uploadId=…` | ETag 取自响应头 |
| `list_parts` | ✅ | `GET /{bucket}/{key}?uploadId=…` | 解析 `ListPartsResult` 的 `<Part>` |
| `complete_upload` | ✅ | `POST /{bucket}/{key}?uploadId=…` | 先 `list_parts` 取已提交分片，校验 1..=n 连续后组 `CompleteMultipartUpload` XML |
| `abort_upload` | ✅ | `DELETE /{bucket}/{key}?uploadId=…` | 404 幂等成功 |
| `presign_put` | ✅ | SigV4 查询串预签名（PUT） | 有效期内可直接上传；负载按 `UNSIGNED-PAYLOAD` 签名 |
| `presign_get` | ✅ | SigV4 查询串预签名（GET） | 同上 |
| `list_prefix` | ✅ | `GET /{bucket}/?list-type=2&prefix=…&max-keys=…&continuation-token=…` | 解析 `Contents/Key`、`IsTruncated`、`NextContinuationToken`；返回键去掉内部前缀 |

---

## 2. 配置项（`S3Options`）

| 字段 | 类型 | 默认 | 说明 |
|---|---|---|---|
| `endpoint` | `String` | 必填 | 绝对 `http(s)://` 端点，如 `https://s3.example.com`、`http://localhost:9000`（MinIO）；尾部斜杠在拼 URL 时去除 |
| `region` | `String` | 必填 | SigV4 签名区域，如 `us-east-1` |
| `bucket` | `String` | 必填 | 目标桶 |
| `access_key_id` | `String` | 必填 | 访问密钥 ID |
| `secret_access_key` | `String` | 必填 |  secret access key；`Debug` 脱敏为 `**redacted**`，不进日志 |
| `session_token` | `Option<String>` | `None` | 临时 STS 会话令牌；`Debug` 脱敏 |
| `path_style` | `bool` | `true` | `true`：路径式 `endpoint/bucket/key`；`false`：虚拟主机式 `bucket.endpoint/key` |
| `key_prefix` | `Option<String>` | `None` | 拼到每个对象键前的内部前缀，如 `recordings/`；列出时回报去掉此前缀的键 |

构造器：`S3Options::new(endpoint, region, bucket, access_key_id, secret_access_key)`，
链式 `with_session_token` / `with_path_style` / `with_key_prefix`。

### 2.1 寻址与键编码

- **路径式（默认）**：`{scheme}://{authority}/{bucket}/{encoded-key}`。
- **虚拟主机式**：`{scheme}://{bucket}.{authority}/{encoded-key}`。
- 键编码使用 RFC 3986 未保留字符集，**保留 `/`** 作为键分隔符；其余字符按百分号编码。
- 查询值（`uploadId`、`continuation-token`、`prefix` 等）单独编码，`/` 一并编码。

### 2.2 注入点

- `S3ObjectStore::with_transport(options, Arc<dyn S3Transport>)`：替换 HTTP 传输
  （自定义代理、TLS、测试 mock）。
- `S3ObjectStore::with_transport_and_clock(..., Arc<dyn S3Clock>)`：同时替换时钟。
- `S3ObjectStore::new(options)`：默认 `ClientS3Transport`（框架 HTTP 客户端）+ 墙钟。

> SSRF 说明：默认传输沿用框架出站客户端的 SSRF 防护（环回地址放行；私有/链路本地/
> 元数据地址默认拦截）。对接内网私有 MinIO 且被拦截时，应注入自定义 `S3Transport`，
> 不要在框架层关闭出站防护。

---

## 3. 错误语义

| 场景 | 映射 |
|---|---|
| 传输失败（连接、超时、协议、响应体、超限、SSRF 拦截） | `Error::unavailable`（503，可重试），消息 `S3 transport failure: …` |
| 适配器构造的请求/URL 非法（内部缺陷） | `Error::internal`（500，operator-only） |
| S3 返回 404（`get`/`head`/`delete`/`abort`） | 按端口语义返回 `Ok(None)` / 幂等 `Ok(())`，不报错 |
| S3 返回其他 4xx | `Error::status(4xx, …)`，detail 形如 `S3 <op> failed: HTTP 403 (AccessDenied)` |
| S3 返回 5xx | `Error::status(502, …)`（bad gateway，可重试） |
| 响应体缺字段（如 initiate 无 `UploadId`） | `Error::internal`（500，operator-only） |

错误 detail 只含 HTTP 状态与 S3 `<Code>`；**不**携带 Authorization 头、签名值、
secret key 或 session token。XML 解析宽容：未知标签忽略，缺字段走内部错误分支。

---

## 4. SigV4 依赖说明

- 直接依赖：`aws-sigv4 = "1"`（解析落地 1.7.2）；companion 直接引用
  `aws-credential-types = "1"`（`Credentials`）、`aws-smithy-runtime-api = { "1", features = ["client"] }`（`Identity`）。
- 签名设置（header 位置）：
  - `payload_checksum_kind = XAmzSha256`（S3 要求 `x-amz-content-sha256`）；
  - `uri_path_normalization_mode = Disabled`（S3 拒绝规范化后的路径）；
  - 负载为请求体字节，由签名器计算 SHA-256 小写十六进制摘要。
- 预签名（query 位置）：`SignatureLocation::QueryParams`、`expires_in`、`NoHeader`；
  GET 预签名负载为空体（空体摘要），PUT 预签名标记 `UNSIGNED-PAYLOAD`（签名时未知上传体）；
  签名参数经 `apply_to_request_http1x` 写入 URL 查询串。
- 适配器**不**实现 HMAC、派生密钥、规范请求或摘要算法；这些全部在 `aws-sigv4` 内。
- 凭证：`Credentials::new(access_key_id, secret_access_key, session_token, None, "rust-webx-storage-s3")`，
  转为 `Identity` 后交给签名器；`Debug` 由上游类型脱敏。

---

## 5. 与 `IObjectStore` 的兼容性（纯加法）

本轮在 core `crates/core/src/storage.rs` 的加性变更（既有类型签名未改）：

- 新增 `pub struct ListPage { keys: Vec<String>, next_continuation: Option<String> }`。
- `IObjectStore` 新增默认实现：
  - `presign_get(&self, key, expires) -> Option<String>`，默认 `None`；
  - `list_prefix(&self, prefix, limit, continuation) -> Result<ListPage>`，
    默认返回 `501 not_implemented`（fail-closed，不静默返回空页）。
- `UploadId` 新增公开构造器 `UploadId::new(impl Into<String>)`，供适配器封装不透明会话标识。
- 既有 `InMemoryObjectStore` / `FileSystemObjectStore` 与既有测试不改行为；默认
  `presign_get() == None`、`list_prefix` 返回 501，由 core 测试锁定。

适配器只消费上述端口与公开类型，不修改既有存储实现；新增能力对未升级的存储
实现保持向后兼容（默认实现兜底）。

---

## 6. 验证覆盖

`cargo test -p rust-webx-core -p rust-webx-storage-s3`（mock 传输，不触网）：

- **签名向量**（固定时钟 2015-08-30T12:36:00Z，`aws-sigv4` 测试套件已知答案）：
  - header 签名断言 Authorization 全量串与签名值
    `5fa00fa3…3fbf31`；
  - 查询串预签名断言 `X-Amz-Algorithm / Credential / Date / Expires / SignedHeaders / Signature`
    与签名值 `e93c787e…d3865d`。
- **PUT/GET/HEAD/DELETE**：方法、路径、`Content-Type`、Authorization 前缀、
  `x-amz-content-sha256`、`x-amz-date`、请求体字节；404 → `Ok(None)` / 幂等成功。
- **分片全流程**：initiate → 两个分片上传 → list_parts → complete；校验 complete
  请求 XML 含分片号与 ETag、查询串带 `uploadId`，最终元数据 ETag 与大小正确。
- **ListObjectsV2 分页**：首页两键 + `NextContinuationToken`，次页空键 + 无令牌；
  请求查询串含 `list-type=2` 与 `prefix`。
- **错误映射**：403 透传 detail 含 `AccessDenied`；500 映射 502。
- **预签名 URL**：含 `X-Amz-Expires` 与 `X-Amz-Signature`，路径键保留 `/`。
- **前缀与寻址**：`key_prefix` 进入请求路径；虚拟主机式桶名进入 authority、路径不带桶。
- **core 回归**：内存存储 `presign_put/presign_get == None`、`list_prefix` 501；
  既有存储测试全部通过。

可选集成测试 `live_s3_roundtrip`（`#[ignore]`，env 驱动）：读取 `S3_ENDPOINT` /
`S3_REGION` / `S3_BUCKET` / `S3_ACCESS_KEY_ID` / `S3_SECRET_ACCESS_KEY`，执行
PUT → GET → DELETE 闭环；默认不跑。

---

## 7. 已知边界与取舍

- **分片会话上下文**：S3 upload id 与对象 key 封装在不透明 `UploadId` 内（换行分隔），
  适配器不另维护进程内映射；进程重启后，若调用方只持有旧 `UploadId`，无法凭其
  反推 key 续传（端口未在 `put_part`/`complete` 回传 key，属端口级限制）。
- **complete 时的 Content-Type**：S3 `CompleteMultipartUpload` 响应不返回对象类型，
  完成后元数据 `content_type` 留空；需要类型的上层应在 `head`/`get` 时自行缓存或标注。
- **大对象**：端口本体以 `Vec<u8>` 承载字节，适配器按端口全量缓冲响应体；流式下载
  不在本轮范围。
- **未覆盖 S3 高级能力**：分段复制、托管加密（SSE-C/KMS）、版本锁、桶策略、
  生命周期、跨区复制、批量删除（DeleteObjects）等；按需在后续切片以加性方式扩展。
- **私有网络端点**：默认 SSRF 防护拦截私网地址；内网 MinIO 需注入自定义传输。
