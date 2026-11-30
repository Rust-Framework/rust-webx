# 声明式校验（`#[validate]` 与 rule 别名）

绑定负责"值能解析成声明的类型"，`#[validate(...)]` 负责"值符合输入约定"。两者共用一套
`400 problem+json` 的 `errors` 聚合：一次请求的绑定错误和校验错误一起返回，客户端不必分两轮修。

```rust
#[derive(WebxRequestMeta)]
pub struct CreateUserRequest {
    #[validate(email, length(min = 3, max = 64))]
    pub email: String,
    #[validate(range(min = 18, max = 120))]
    pub age: u8,
    #[validate(length(min = 1, max = 20))]
    pub tags: Vec<String>,
    #[validate(custom = "validate_slug")]
    pub slug: String,
}
```

## 两种写法，同一份实现

每条规则既可以写在 `#[validate(...)]` 里，也可以直接写成同名属性——**别名是同义词，不是第二套
实现**（同一个解析器、同一份代码生成、同一个 OpenAPI 映射）：

```rust
// 等价的两份声明
#[validate(email, length(min = 3, max = 64))] email: String,
#[email] #[length(min = 3, max = 64)]          email: String,
```

一条 `#[validate(...)]` 可以写多条规则，按声明顺序执行。属性名是平铺的 helper attribute，所以
名字都取自规则名，**新增名字等于占用一个全局属性名**——扩展规则请优先加在 `#[validate(...)]`
里面。

写裸别名时的语法约束（Rust 属性语法的限制，不是框架选择）：`= 值` 后面只能是字面量。

| 规则 | 别名写法 | 说明 |
|------|----------|------|
| `one_of` | `#[one_of("draft", "published")]` | 用括号列表，**不能**写 `#[one_of = [...]]` |
| 其余取值规则 | `#[pattern = "^[a-z]+$"]`、`#[eq_field = "password"]` | `= 字面量` |

## 规则一览

| 规则 | 适用字段 | 语义 | OpenAPI |
|------|----------|------|---------|
| `required` | `String`、集合、`Option<T>` | 必须存在且非空（空字符串 / 空集合都不算）；`Option` 为 `None` 时报 "is required" | `required: true` |
| `length(min = N, max = N)` | `String`、`Vec<T>` | 字符串按**字符数**（不是字节数）；集合按**元素个数**；两端可只写一端 | `minLength`/`maxLength`（集合为 `minItems`/`maxItems`） |
| `range(min = N, max = N)` | 数值标量（整数/浮点） | 闭区间；边界只能是数字字面量（可带负号） | `minimum`/`maximum` |
| `multiple_of = N` | 数值标量 | 必须能被 N 整除；整数字段拒绝小数边界，无符号字段拒绝负数，N 不能为 0 | `multipleOf` |
| `email` | `String` | 形状检查（单个 `@`、非空 local ≤64、带点域名、无空白、总长 ≤254），**不**验证可投递性 | `format: "email"` |
| `url` | `String` | `http/https` + 非空 authority，无空白/控制字符，总长 ≤2048；不是完整 RFC 3986 解析器 | `format: "url"` |
| `uuid` | `String` | 仅标准带连字符形式（8-4-4-4-12 十六进制） | `format: "uuid"` |
| `phone` | `String` | 两种形状：E.164（`+` + 8..15 位数字，首位 1-9）或中国大陆手机号（`1[3-9]` + 9 位） | `format: "phone"` |
| `id_card` | `String` | 中国大陆 18 位居民身份证：GB 11643 校验位 + 出生日期合理性 | `format: "id-card"` |
| `pattern = "..."` | `String` | 任意正则；**语法与大小限制在编译期用运行时同一个引擎校验**，进程内只编译一次 | `pattern` |
| `one_of("a", "b")` | `String` | 闭集合（状态机取值、枚举的线上值） | `enum` |
| `starts_with = "..."` | `String` | 前缀 | `pattern: "^..."`（已转义） |
| `ends_with = "..."` | `String` | 后缀 | `pattern: "...$"`（已转义） |
| `contains = "..."` | `String` | 子串 | `pattern: "..."`（已转义） |
| `each(...)` | `Vec<T>` | 对**每个元素**执行括号内的规则；命中第一个失败项就报告并带下标；不能再嵌套 `each`，也不能放 `required` / 跨字段规则 | 写进 `items` schema |
| `eq_field = "other"` | 标量 / `Option<标量>` | 与同请求的另一个字段**相等** | 无 |
| `ne_field = "other"` | 同上 | 不相等 | 无 |
| `lt_field` / `le_field` / `gt_field` / `ge_field` | 同上 | 与另一个字段比较大小 | 无 |
| `nested` | 内嵌请求模型字段 | 对**内嵌对象**执行它自己的 `#[validate]`/别名规则，错误键带外层字段前缀（`address.city`） | 内嵌字段写进 `properties`，约束随内嵌声明 |
| `custom = "path::to::fn"` | 任意字段类型 | `fn(&T) -> std::result::Result<(), String>`，`Err` 文案直接进入 `errors` | 无 |

规则与字段形状不匹配（`email` 用在数字上、`each` 用在标量上、`nested` 用在标量上、跨字段两边类型不同、正则语法错误、`required` 用在数字上）都是**编译期错误**，不会拖到运行期。

## 消息：默认、覆盖、本地化

默认文案由规则在编译期生成（英文、带字段名），零配置可用。需要改文案时，**每条规则**都可以带一个
覆盖：

```rust
// 字面量覆盖（直接进 errors）
#[validate(email, message = "邮箱格式不正确")]
#[email(message = "邮箱格式不正确")]                    // 别名同义写法
#[pattern("^[0-9]{6}$", message = "邮编必须是 6 位数字")]

// 资源键覆盖：请求期经宿主 IStringLocalizer 解析
#[length(min = 3, max = 32, message_key = "validation.username.too_short")]
```

- 一个字段有多条规则时，覆盖**跟随它前面那条规则**：`#[validate(length(min = 3), message = "太短了")]`。
  同一条规则要区分 min/max 文案，就拆成两条声明（`#[length(min = 3, message = "太短")]`
  `#[length(max = 64, message = "太长")]`）。
- `message_key` 只在宿主配置了 `use_localization(...)` 且键存在时生效；**找不到就回退到该规则的默认
  英文文案**（不会把键名当文案吐给客户端）。
- `message` 与 `message_key` 互斥，空字符串是编译错误；不带 message 的默认行为完全不变。
- `each(...)` 里的覆盖：字面量/解析后的文案中写 `{}` 会被替换成失败项下标；不写则原样输出。
- 覆盖文案**不参与 OpenAPI**（schema 只有形状约束），但它会被 `custom` 的 `Err` 文案同样处理——
  都是客户端可见文本，不要放内部细节。
- `nested` 的错误键是 JSON 路径（`address.city`），默认文案点名的是嵌套字段本身
  （``The `city` field ...``），与 ASP.NET ModelState 的写法一致。

## 跨字段

```rust
#[derive(WebxRequestMeta)]
struct ChangePasswordRequest {
    #[frombody] password: String,
    #[frombody]
    #[validate(eq_field = "password")]
    confirm: String,
    #[frombody] #[validate(lt_field = "ends_at")] starts_at: String,
    #[frombody] ends_at: String,
}
```

- 两边必须是**同一类型的标量字段**（`String`、数值、`Option<T>`），集合/文件不能参与。
- 只有两边都成功绑定（都是 `Some`）时才比较：字段缺失应先报"必填"，而不是报"不一致"。
- 错误记在**声明规则的那一方**（上例是 `confirm`、`starts_at`），文案同时点名两个字段。

## 集合逐项

```rust
#[each(length(min = 1, max = 32))] tags: Vec<String>,
#[each(email)] recipients: Vec<String>,
```

命中第一个不合格元素就停止，错误形如 ``The `tags` item at index 2 must be at most 32 characters.``

## 嵌套对象

两种嵌套，两种处理：

- **`#[fromquery(nested)]`**（扁平查询参数，如分页）：绑定会调用嵌套模型自己的 `bind_inline`，规则
  照常执行，字段键保持扁平（`page`、`page_size`）；外层字段上写规则是编译错误。
- **body 里的内嵌结构体**走 `serde` 反序列化，它自己的 `bind` 不会执行——所以需要**显式声明**
  `#[validate(nested)]`：

```rust
#[derive(Deserialize, WebxRequestMeta)]
struct Address {
    #[length(min = 2, max = 40)] city: String,
    #[pattern("^[0-9]{6}$")] zip: String,
}

#[derive(WebxRequestMeta)]
struct ProfileRequest {
    #[length(min = 3)] username: String,
    #[frombody]
    #[validate(nested)]
    address: Address,
}
```

- 内嵌类型必须**同时** `derive(Deserialize)`（serde 要解码）和 `derive(WebxRequestMeta)`（规则要有
  载体）；漏掉后者是编译错误（"cannot be bound from an HTTP request"）。
- 错误键带前缀：`address.city`、`address.zip`，与外层同名字段不会冲突；可嵌套多层。
- 声明了 `nested` 但内嵌类型没有规则 = 无额外开销（生成的是空检查）。
- 与 `#[fromquery(nested)]` 互斥（后者由自己的 bind 负责，再写 `nested` 是编译错误）。

## 错误响应

```json
{
  "title": "Validation Failed",
  "status": 400,
  "detail": "One or more validation errors occurred",
  "errors": {
    "name": ["The `name` field must be at least 3 characters."],
    "email": ["The `email` field must be a valid email address."],
    "tags": ["The `tags` item at index 1 must be at most 32 characters."],
    "confirm": ["The `confirm` field must match `password`."]
  }
}
```

`errors` 的键是**字段名**（与绑定错误一致），每个字符串是已命名的完整句子，可直接展示给终端用户。
规则失败**不会**进入 Handler，也不会返回 500：它们是请求错误（400）。

## 与 OpenAPI 的关系

同一份声明写进 `param_meta()`，OpenAPI 生成器把它翻译成 schema 关键字（见上表）。没有可声明形状
的规则（`custom`、跨字段比较）不进入文档，需要时用端点描述补语义；`required` 不生成关键字，而是
把参数标记为 `required: true`。

## 场景覆盖矩阵：哪一类校验放在哪

"校验"在工程上不是一件事。下面把常见需求按**执行位置**分类，声明式这一层只承担第一类，其余必须
落在 Handler / 领域层 / 数据库，但错误仍然收敛到同一个 `400 problem+json`。

### A. 输入形状（声明式，`#[validate]` / 别名）

| 场景 | 用法 |
|------|------|
| 必填、非空 | `required` |
| 字符串长度、字符数限制 | `length(min, max)` |
| 集合大小 | `length(min, max)`（`Vec<T>`） |
| 数值区间（年龄、分页、数量） | `range(min, max)` |
| 步长/整除（按 5 个一组、金额精度） | `multiple_of = N` |
| 邮箱 | `email` |
| URL / 回调地址 | `url` |
| 外部 ID / 请求 ID | `uuid` |
| 手机号 | `phone` |
| 身份证 | `id_card` |
| 任意格式（slug、单号、编码、日期 `^\d{4}-\d{2}-\d{2}$`） | `pattern = "..."` |
| 枚举 / 状态取值 | `one_of("a", "b")` |
| 前缀 / 后缀 / 包含 | `starts_with` / `ends_with` / `contains` |
| 数组每个元素 | `each(...)` |
| 两次输入一致（密码、邮箱确认） | `eq_field` |
| 区间关系（`starts_at < ends_at`、`min <= max`） | `lt_field` / `le_field` / `gt_field` / `ge_field` |
| 字段间互斥（新密码与旧密码不同） | `ne_field` |
| 内嵌对象（地址、配置块、明细行头） | `#[validate(nested)]`（键带 `address.` 前缀） |
| 业务自定义的纯函数规则 | `custom = "fn"` |
| 文案改写 / 多语言 | `message = "…"` / `message_key = "…"` |

### B. 数据库 / 外部事实（Handler 或领域层）

| 场景 | 做法 |
|------|------|
| 唯一性（邮箱、用户名、单号） | 事务内唯一索引兜底 → `409`；预检查只用于体验，不是保证 |
| 引用的实体存在（`category_id` 有效） | 事务内查询 + `404`，或外键约束 |
| 验证码、风控、黑名单 | 领域端口调用，失败映射成同一个 400/403 |
| 库存/余额足够 | 领域不变量 + 条件更新（乐观锁） |

### C. 状态与权限（不属于值校验）

| 场景 | 做法 |
|------|------|
| 权限、角色、租户边界 | `#[authorize]` + `require_owner` / `require_same_tenant` |
| 资源归属 | 加载后 `require_owner`（403） |
| 状态机迁移是否合法 | 领域方法（`Order::ship()`），冲突返回 `409` |
| 条件必填（选了 A 才需要 B） | Handler 第一段或领域用例；声明式只做单字段和同型比较 |

### D. 传输与协议（绑定/中间件）

| 场景 | 做法 |
|------|------|
| 缺字段、类型不匹配、非法枚举反序列化 | 绑定层自动 `400` |
| 分页参数默认值与越界 | `PagedRequest` 绑定层（1/20，1..=100） |
| 上传文件类型/大小/数量 | `FormFile` + 上传配置（`Uploads` 节） |
| 重复提交 | 幂等中间件（`use_idempotency`） |
| 请求体过大、Content-Type 不符 | 框架 `413` / `415` |

### E. 不适合声明式的原因

- **需要 IO**：声明式是同步纯函数，不做查询、不调外部服务。
- **需要看到"最终值"**：`custom` 拿到的只是本字段值；跨字段已支持同型比较，但"组合后的业务含义"
  （例：优惠券叠加后的价格）属于领域规则。
- **需要动态配置**：规则来自数据库/租户配置时，写 Handler 或自定义校验端口。
- **需要本地化文案**：用 `message_key = "..."` 接宿主的 `IStringLocalizer`（缺键回退英文默认）；
  文案随规则走，不需要写代码。
- **需要错误码**：`errors` 只有字段名 + 人读文案；需要机器码时用 `ProblemDetails` 的 extensions
  或 `custom` 约定文案格式。

## 实现边界（为什么不做成"万能校验框架"）

- 声明式校验**只做输入形状**，不承载业务规则；业务规则有状态、有 IO、有事务边界，硬塞进来会让
  请求模型依赖数据库，也让错误语义混乱。
- 规则是**编译期展开的内联检查**：没有运行时反射、没有规则对象、没有额外分配（`pattern` 的正则
  在进程内只编译一次）。
- 未知/越界场景的逃生口是 `custom`（纯函数）或 Handler（有状态）：两者都把错误送回同一个
  `400 problem+json`，客户端不需要第二套处理。

## 与绑定的关系

| 阶段 | 负责 | 失败结果 |
|------|------|----------|
| 绑定 | 类型、必填、来源（query/body/...） | 400，`errors` 按字段聚合 |
| `#[validate]` | 输入形状（长度、范围、格式、集合逐项、同型跨字段） | 400，同一 `errors` 信封，与绑定错误合并 |
| Handler | 查库、外部服务、状态机、条件必填 | 400/403/409 等，自行返回 |

校验在 `RequestModel::bind` 内、handler 之前执行：失败时 handler 一次都不会被调用。

下一节：[用户身份与多租户](user-identity.md)
