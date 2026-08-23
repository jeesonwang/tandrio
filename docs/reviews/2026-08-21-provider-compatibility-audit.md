# nanobuild 多 Provider 兼容性问题报告

- 审查日期：2026-08-21
- 审查范围：整个 Rust workspace，重点覆盖配置解析、HTTP 请求构造、模型发现、三种 API backend 的请求/流解析、错误分类与重试
- 参考实现：`/Users/wjs/work/ossp/grok-build`
- 审查性质：只读审查；本报告不包含实现修改
- 结论：确认 6 类兼容性问题，其中高优先级 3 类、中优先级 2 类、低优先级 1 类

## 1. 执行摘要

nanobuild 已经能够通过 `base_url`、`model` 和 `api` 接入 xAI、OpenAI 兼容服务、vLLM 和 Anthropic Messages 形状的服务，但 HTTP 配置层仍然把协议、鉴权和厂商请求头混在一起。这会使部分标准兼容或中转站 provider 无法被准确表达。

最需要优先解决的三个问题是：

1. `AuthScheme::XApiKey` 被强制绑定 `anthropic-version`，并且用户不能覆盖鉴权方式或添加额外请求头。
2. API key 是必填字段，无法直接连接无需鉴权的本地 vLLM 服务。
3. URL 通过字符串拼接，带查询参数的 `base_url` 会产生错误端点。

Grok Build 已经将 `auth_scheme`、`extra_headers`、`env_http_headers` 和 `query_params` 分开建模。nanobuild 可以采用同样的职责边界，但不需要引入任何 `x-nanobuild-*` 私有协议头。

## 2. 审查方法和证据

本次审查执行了以下检查：

- 扫描所有 workspace Rust 源码以及中英文 README 中的 provider、鉴权、URL、模型和协议字段。
- 跟踪 `AppConfig -> SamplerConfig -> apply_auth -> /models / 推理端点` 调用链。
- 检查 Chat Completions、Responses 和 Messages 的请求编码与 SSE 响应解析。
- 对照 Grok Build 的 sampler 配置和 HTTP client 实现。
- 使用真实 vLLM 服务 `http://192.168.1.107:7225` 验证无鉴权模型目录和推理请求。
- 运行 workspace 格式、Clippy、测试和 diff 检查。

真实 vLLM 验证结果：

- 无鉴权 `GET /v1/models` 成功，模型为 `instruct_model`，返回 `max_model_len = 131072`。
- 无鉴权 `POST /v1/chat/completions` 成功，模型返回 `OK`。
- nanobuild 当前仍要求提供一个无实际用途的 `NANOBUILD_API_KEY=unused`。

## 3. 问题总览

| 编号 | 优先级 | 问题 | 主要影响 |
| --- | --- | --- | --- |
| NB-PROVIDER-001 | 高 | 鉴权方式、协议和 Anthropic 版本头耦合 | Messages + Bearer、自定义 API key 头和非 Anthropic `x-api-key` provider 无法正确配置 |
| NB-PROVIDER-002 | 高 | API key 强制必填 | 无鉴权 vLLM、Ollama 兼容层及本地网关需要伪造 key |
| NB-PROVIDER-003 | 高 | URL 使用字符串拼接且没有独立查询参数 | 带 `api-version` 等查询参数的 endpoint 会生成错误 URL |
| NB-PROVIDER-004 | 中 | 请求体无条件发送可选字段 | 严格兼容实现可能拒绝空 `tools` 或未实现的 `stream_options` |
| NB-PROVIDER-005 | 中 | 模型发现端点和策略不可配置 | 不提供 `/models` 或使用独立目录地址的 provider 会延迟首个请求或无法发现能力 |
| NB-PROVIDER-006 | 低 | 错误和重试解析只覆盖有限返回形状 | 包装错误可能无法触发上下文压缩，HTTP 日期格式的 `Retry-After` 被忽略 |

## 4. 详细问题

### NB-PROVIDER-001：鉴权方式、协议和厂商版本头耦合

优先级：高

代码位置：

- `crates/nanobuild-sampler/src/client.rs:15`
- `crates/nanobuild-types/src/types.rs:53`
- `crates/nanobuild/src/config.rs:151`

当前行为：

```rust
AuthScheme::XApiKey => builder
    .header("x-api-key", api_key)
    .header("anthropic-version", "2023-06-01")
```

同时，配置加载完全根据 backend 推导鉴权：Messages 固定为 `XApiKey`，Chat Completions 和 Responses 固定为 Bearer。

影响：

- 使用 `x-api-key` 但不是 Anthropic Messages 的 provider 会收到多余的 `anthropic-version`。
- 使用 Messages 请求形状但要求 Bearer 的中转站无法配置。
- 使用 `api-key`、`x-goog-api-key`、租户头或其他自定义头的 provider 无法接入。
- `anthropic-version` 无法升级、覆盖或按 endpoint 单独设置。

建议：

1. `apply_auth` 只负责凭据头，不再设置协议版本头。
2. 允许从 TOML 显式设置 `auth_scheme`，backend 仅提供默认值。
3. 增加 `extra_headers`，原样应用到模型发现和推理请求。
4. 增加 `env_http_headers`，用“请求头名 -> 环境变量名”表达不应写入配置文件的敏感头。
5. 增加无鉴权模式，见 NB-PROVIDER-002。

建议配置示例：

```toml
api = "messages"
auth_scheme = "x_api_key"
extra_headers = { "anthropic-version" = "2023-06-01" }
```

验收标准：

- `XApiKey` 只发送 `x-api-key`。
- Anthropic 配置可以显式发送 `anthropic-version`。
- Messages backend 可以改用 Bearer。
- 自定义 header 同时出现在 `/models` 和推理请求中。
- header 名称和值非法时返回配置错误，不能静默丢弃。

### NB-PROVIDER-002：API key 强制必填

优先级：高

代码位置：

- `crates/nanobuild/src/config.rs:121`
- `crates/nanobuild-sampler/src/config.rs:10`

当前行为：

- `load_config` 在没有 API key 时返回 `ConfigError::MissingApiKey`。
- `SamplerConfig.api_key` 是必填 `String`。
- `apply_auth` 总会尝试发送一个鉴权头。

影响：

- 本地 vLLM 服务即使允许匿名访问，nanobuild 仍不能在没有伪 key 的情况下启动。
- 仅依赖 mTLS、反向代理网络边界或自定义 header 的服务也被强制要求 API key。

建议：

- 将 `api_key` 改成 `Option<String>`。
- 增加 `AuthScheme::None`，或者在 key 缺失时不应用默认鉴权。
- 只有显式选择 Bearer / XApiKey 且没有 key 时才报配置错误。
- README 不再把 `NANOBUILD_API_KEY` 标记为无条件必填。

验收标准：

- 不设置任何 API key 时可以调用无鉴权 vLLM。
- Bearer 和 XApiKey 模式仍拒绝缺失或空 key。
- 无鉴权模式不会发送空 `Authorization` 或 `x-api-key`。

### NB-PROVIDER-003：URL 拼接不能正确保留查询参数

优先级：高

代码位置：

- `crates/nanobuild-sampler/src/client.rs:4`
- `crates/nanobuild-sampler/src/actor.rs:371`
- `crates/nanobuild-sampler/src/models.rs:48`

当前行为：

`join_url` 只对字符串末尾 `/` 做处理，然后直接追加协议路径。

例如：

```text
base_url = https://host/v1?api-version=preview
```

当前会生成：

```text
https://host/v1?api-version=preview/chat/completions
```

而不是：

```text
https://host/v1/chat/completions?api-version=preview
```

影响：

- 需要 `api-version` 的 Azure 或其他网关 endpoint 无法通过 `base_url` 正确表达。
- 同一个查询参数需要应用到 `/models` 和推理端点时没有可靠配置方式。
- 不能安全处理编码、重复 key 或配置覆盖。

建议：

- 使用 `reqwest::Url` 解析和拼接路径。
- 增加独立的 `query_params` 映射。
- 配置项覆盖 `base_url` 中同名 query key，避免重复。
- 可选增加完整推理 endpoint / models endpoint 覆盖，但不要用字符串猜测 provider。

验收标准：

- 带 query 的 base URL 可以正确生成三个 backend URL 和 models URL。
- 查询参数经过百分号编码。
- 配置覆盖同名参数时结果中只有一个 key。
- 原有 `https://api.x.ai/v1` 和 vLLM base URL 行为保持不变。

### NB-PROVIDER-004：可选请求字段被无条件发送

优先级：中

代码位置：

- `crates/nanobuild-types/src/conversation/chat_completions.rs:21`
- `crates/nanobuild-types/src/conversation/responses.rs:59`
- `crates/nanobuild-types/src/conversation/messages.rs:79`

当前行为：

- 三种 backend 即使没有工具，也会发送 `tools: []`。
- Chat Completions 运行时请求始终发送 `stream_options.include_usage = true`。
- Chat Completions 的输出限制固定使用 `max_tokens`，没有 provider capability 开关。

影响：

- 一些严格校验请求 schema 的兼容服务可能拒绝空工具数组。
- 未实现 `stream_options` 的服务可能直接返回 400。
- 某些模型或网关要求不同的 Chat Completions 输出限制字段，当前只能修改代码适配。

建议：

- 空工具列表时省略 `tools`。
- 将 `include_usage` 变成 provider capability 或配置项；默认行为需要兼顾现有 usage 统计。
- 后续增加 Chat Completions token-limit 字段策略，但保留当前 `max_tokens` 作为 Grok Build / vLLM 兼容默认值。
- 不建议通过检测 hostname 自动切换字段。

验收标准：

- 无工具请求不包含 `tools`。
- 有工具请求的现有三种编码保持不变。
- 可以关闭 `stream_options`，关闭后流仍能正常完成，只是 usage 可以为空。
- vLLM 和现有 SSE fixtures 继续通过。

### NB-PROVIDER-005：模型发现端点和策略不可配置

优先级：中

代码位置：

- `crates/nanobuild-sampler/src/models.rs:21`
- `crates/nanobuild-sampler/src/models.rs:44`
- `crates/nanobuild-sampler/src/handle.rs:95`

当前行为：

- 自动发现固定访问 `{base_url}/models`。
- 没有显式的启用/禁用开关。
- 没有单独的 `models_url`。
- 只要 context window 和 max completion tokens 没有同时显式配置，首个已排队请求就会等待发现结束，最长约 3 秒。

现有缓解措施：

- 同时显式配置 `context_window` 和 `max_completion_tokens` 会跳过发现。
- 发现失败会静默保留配置值。
- actor 在发现期间仍能立即处理取消。

建议：

```toml
model_discovery = true
models_url = "https://catalog.example/v1/models"
```

- `model_discovery = false` 时立即使用显式值或默认值。
- `models_url` 缺失时继续使用 `{base_url}/models`。
- `extra_headers` 和 `query_params` 同样应用到发现请求。
- 不建议根据 provider hostname 内置分支。

验收标准：

- 可以完全关闭网络发现。
- 可以指定与推理 base URL 不同的模型目录。
- 发现失败、超时、取消和显式配置优先级都有回归测试。

### NB-PROVIDER-006：错误和重试解析覆盖面有限

优先级：低

代码位置：

- `crates/nanobuild-sampler/src/actor.rs:283`
- `crates/nanobuild-sampler/src/retry.rs:23`
- `crates/nanobuild-sampler/src/events.rs:69`

当前行为：

- 错误码仅从 `/error/code`、`/error/type` 和顶层 `/code` 读取。
- provider 将上游 JSON 错误包装为字符串时不会继续解包。
- `Retry-After` 只接受整数秒，不接受标准 HTTP 日期格式。
- 上下文溢出主要依赖有限的错误码和英文消息片段。

影响：

- 被网关包装的上下文溢出错误可能无法触发 compact-on-error。
- HTTP 日期形式的 `Retry-After` 会被忽略，退回本地指数退避。

建议：

- 引入统一的 provider error normalizer，递归处理常见的嵌套对象和 JSON 字符串包装。
- 保留原始 body 用于最终错误展示，但使用规范化的 code/message 做分类。
- 同时支持 `Retry-After` 的 delta-seconds 和 HTTP-date。
- `x-should-retry` 继续作为可选提示，不应成为必需协议。

验收标准：

- OpenAI、Anthropic、网关字符串包装三类错误都有 fixtures。
- 包装后的 context overflow 仍能被识别。
- HTTP 日期 Retry-After 能转换成非负等待时间。
- 无法识别的错误继续安全地使用现有重试策略。

## 5. 不应视为问题的内容

以下代码虽然包含厂商或协议名称，但不应为了“中立”而删除：

- `x-api-key`：这是合法的鉴权方式，不是 nanobuild 私有协议。
- `anthropic-version`：Anthropic Messages API 的必要协议头；问题在于当前放错层级，而不是该头本身存在。
- `/chat/completions`、`/responses`、`/messages`：属于所选 backend 的协议路径。
- `reasoning_content`：对部分 provider 的增量兼容，其他 provider 不返回时不会产生副作用。
- 测试中的 `x-grok-context-window` 和 `x-grok-max-completion-tokens`：当前用于验证响应头不会修改模型能力，生产代码没有读取它们。
- 默认 `https://api.x.ai/v1` 和 `grok-4`：都是可覆盖的产品默认值，不构成结构性 provider 锁定。
- `/v1/models` 的 OpenAI `data` 数组：符合当前明确采用的 OpenAI 兼容模型目录，并已经通过真实 vLLM 验证；其他目录形状可以后续增量支持。
- Chat Completions 默认使用 `max_tokens`：这是当前与 Grok Build、vLLM 对齐的协议选择，不应直接全局替换成 `max_completion_tokens`。

## 6. 建议实施顺序

### 第一阶段：统一 HTTP 配置边界

一次完成 NB-PROVIDER-001、002、003：

- `AuthScheme::{Bearer, XApiKey, None}`
- `api_key: Option<String>`
- `extra_headers`
- `env_http_headers`
- `query_params`
- 基于 `reqwest::Url` 的 endpoint 构造

这些字段需要贯穿：

```text
CLI / TOML / EnvSnapshot
        -> AppConfig
        -> SamplerConfig
        -> /models discovery
        -> inference request
```

### 第二阶段：请求体兼容性

- 空工具时省略 `tools`。
- 为 `stream_options.include_usage` 增加配置或 capability。
- 保持现有三种 backend 的 wire schema 与流解析回归测试。

### 第三阶段：发现与错误适配

- 增加 discovery 开关和 models URL 覆盖。
- 规范化 provider 错误。
- 支持标准 HTTP 日期形式的 Retry-After。

## 7. 修复后的建议验证矩阵

| 场景 | 鉴权 | Backend | 重点验证 |
| --- | --- | --- | --- |
| xAI | Bearer | Chat Completions / Responses | 保持现有默认行为 |
| 本地 vLLM | None | Chat Completions | 无伪 API key、自动发现 `max_model_len` |
| Anthropic | XApiKey + extra header | Messages | `anthropic-version` 显式配置 |
| Messages 中转站 | Bearer | Messages | backend 与 auth 解耦 |
| Azure / 查询参数网关 | `api-key` 或 Bearer | Chat Completions | header、query 和路径正确合并 |
| 严格 OpenAI 兼容实现 | 可配置 | Chat Completions | 无工具时省略 `tools`，可关闭 `stream_options` |

建议至少运行：

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
git diff --check
```

并对真实 vLLM 追加以下端到端验证：

1. 不设置 `NANOBUILD_API_KEY`。
2. 自动发现 `instruct_model` 的 `max_model_len = 131072`。
3. 执行一次流式 Chat Completions。
4. 使用高于上下文窗口的 max completion 配置，确认本地预算仍会正确收窄。

## 8. 本次审查验证状态

- `cargo fmt --all -- --check`：通过
- `cargo clippy --workspace --all-targets -- -D warnings`：通过
- `cargo test --workspace`：通过
- `git diff --check`：通过
- 真实 vLLM `/v1/models`：无鉴权通过
- 真实 vLLM `/v1/chat/completions`：无鉴权通过
- 实现代码修改：无（仅新增本报告）
- 提交：无
- 推送：无

## 9. 外部协议参考

- Anthropic Messages API 示例：<https://docs.anthropic.com/ko/docs/agents-and-tools/tool-use/overview>
- Microsoft Foundry / Azure OpenAI Chat REST：<https://learn.microsoft.com/en-us/rest/api/aifoundry/model-inference/get-chat-completions/get-chat-completions?view=rest-aifoundry-model-inference-2024-05-01-preview>
- OpenAI Chat API：<https://platform.openai.com/docs/api-reference/chat/create>
