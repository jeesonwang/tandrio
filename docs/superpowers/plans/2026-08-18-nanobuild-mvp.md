# nanobuild MVP Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 从空仓库实现可日常使用的 `nanobuild` CLI：会话界面与 `-p` 无头共用同一套 turn loop，六工具、三种 API 形状、JSONL 恢复、写/bash 确认。

**Architecture:** 按规格 crate 分层，禁止反向依赖：`nanobuild` → `nanobuild-shell` → `nanobuild-agent` → `nanobuild-tools`，同时 `shell` → `nanobuild-chat` / `nanobuild-sampler` → `nanobuild-types`。SessionActor 邮箱循环只调度，turn 是独立子任务；权限只走注入的 `PermissionHandle`，不走 `SessionEvent`。

**Tech Stack:** Rust 1.85 / edition 2021 / tokio / serde_json / reqwest (rustls) / clap / reedline / ignore / regex / similar / uuid (v7) / sha2 / tokio-util / async-trait / thiserror / tempfile / wiremock。

## Global Constraints

- 独立仓库，不加入 grok-build workspace，不依赖 grok crate
- 符号是 MVP 名（`AgentHost`、`TextDelta`），不是 grok 源码逐字拷贝
- 只做 macOS / Linux；Windows 专项不做
- 六工具：`read_file` / `list_dir` / `grep`（自动放行）；`write_file` / `search_replace` / `bash`（确认）
- 权限只有 `Default` 与 `BypassPermissions`；主旗标是 `--bypass`，并提供 `--always-approve` / `--yolo` 别名
- `PermissionHandle::request` → `Allow` / `Deny` / `Cancelled`；不设 `SessionEvent::PermissionRequest`
- `/always-approve` 只调用 `PermissionHandle::set_bypass(true)`，不改 `AgentDefinition`
- 同轮 tool call **有意串行**
- 单次 `Prompt` 最多 **20** 次模型采样
- `bash` timeout 单位**毫秒**，默认 `120000`，上限 `300000`；输出截断约 **32KB** 保留头尾
- `list_dir` / `grep` 进程内实现，默认遵守 `.gitignore`，不 spawn `bash`/`rg`
- `list_dir` BFS 输出预算约 **10KB**；`grep` 最多约 **100** 条
- `search_replace` 空 `old_string` 非法，不改文件
- 相对路径相对会话 cwd；绝对路径原样；不拦 cwd 外
- 重试：不重试 401/403/其它 4xx/上下文超限 400；429 与 5xx/断连只在尚未出现模型输出时退避 2～3 次
- `StreamStarted` 不算模型输出；任意 `TextDelta` / `ReasoningDelta` / `ToolCallDelta` 之后不再自动重试
- 每次 retry 重建 accumulator
- Chat Completions / Responses / Messages 的历史 tool arguments 都必须是 JSON 对象；非法 JSON 及 `null`/数组/字符串/数字统一编码为 `{}`
- sampler 在 session 启动时只订阅一次；唯一 `broadcast::Receiver` 放入 `Arc<tokio::sync::Mutex<_>>`，由当前 turn 的 `drain_sample` 独占
- HTTP、SSE 与 retry/backoff sleep 共用 request cancellation token；worker cancel 分支对当前 request id 再发一次 cancel，覆盖 submit/cancel 注册竞态
- `SessionEvent` 用 `mpsc::UnboundedReceiver`；每个 session 只能 `subscribe()` 一次，且必须在第一轮 `Prompt` 之前
- JSONL：`~/.nanobuild/sessions/<cwd-hash>/<session-id>.jsonl`；cwd-hash = canonicalize 后 UTF-8 的 SHA-256 前 16 hex；session id = UUIDv7 = 文件名去 `.jsonl`
- 新会话 `create_new(true)`；碰撞则重新生成 UUIDv7，禁止覆盖
- ChatState 构造、追加和 flush 全部返回 `Result`；只有成功 flush 后才继续 turn 或解析 Cancel ack
- `--resume` 按该 cwd 目录 **mtime** 取最新，同毫秒按文件名
- 加载后用当前 system 替换历史第一条 `System`；缺 ToolResult 补 `interrupted`
- 出网路径拼在 `base_url` 后，默认 `https://api.x.ai/v1`，不要再重复 `/v1`
- Messages：`x-api-key` + `anthropic-version: 2023-06-01`（本计划默认 `max_tokens = 8192`，Messages API 必填，规格未写死）
- Chat Completions / Responses：`Authorization: Bearer`
- `api = "messages"` 且未指定 auth 时默认 `XApiKey`；另外两种默认 `Bearer`
- 思考内容只打 UI，不写回下一轮 request；Messages 默认不带 `thinking`
- 退出码：`Completed` / `Empty` → 0；`Cancelled` / `Error` → 1；缺 key / 坏配置 → 2
- 配置优先级：CLI 旗标 > 环境变量 `NANOBUILD_API_KEY` / `NANOBUILD_BASE_URL` / `NANOBUILD_MODEL` > `~/.nanobuild/config.toml` > 内置默认
- 含 `api_key` 的 config 权限应为 `0600`
- bash 必须并发 drain stdout/stderr 与等待 child；Cancel/timeout 后杀进程组、reap child，再等待 reader 收尾
- Shutdown/mailbox 关闭必须显式 cancel 并 abort/await RunningTurn，禁止仅 drop `JoinHandle`
- 每个 session 只构造一次 `ToolBridge`（一份 bash registry）；注入 `Agent` 与 `TurnCtx` 的必须是同一 `Arc`
- `run()` 只解析一次 `resume_path`，会话界面与 `-p` 共用；无头与会话界面的 SIGINT / Ctrl-C 都走 `SessionCommand::Cancel` 并等待 ack
- `nanobuild-types` 只负责 **请求 encode**；入站 stream 的 decode 在 `nanobuild-sampler`
- 不做：全屏 TUI、ACP、MCP、子 Agent、workflow、skills、compaction、沙箱、Windows 专项、真模型 E2E 作为合并门槛

本计划覆盖规格 §1–§12 的全部 MVP。§13「以后再说」明确不做。

仓库目前不是 git repo。Task 1 负责 `git init`。实现时若要隔离工作树，用 `superpowers:using-git-worktrees`。

---

## File Structure

```text
nanobuild/
  Cargo.toml                         # workspace
  Cargo.lock
  rust-toolchain.toml                # 1.85.0
  rustfmt.toml
  .gitignore
  crates/
    nanobuild-types/src/
      lib.rs
      types.rs                       # ApiBackend, AuthScheme
      conversation.rs                # ConversationItem / Request / Response / ToolSpec / ToolCall
      conversation/
        chat_completions.rs
        responses.rs
        messages.rs
      error.rs
    nanobuild-sampler/src/
      lib.rs
      handle.rs
      actor.rs
      client.rs
      config.rs
      events.rs
      retry.rs
      scripted.rs                    # feature = "test-util"
      stream/mod.rs
      stream/{chat_completions,responses,messages}.rs
    nanobuild-tools/src/
      lib.rs
      tool.rs
      dispatch.rs
      bridge.rs
      permission.rs
      paths.rs
      implementations/mod.rs
      implementations/{read_file,write_file,search_replace,bash,list_dir,grep}.rs
    nanobuild-agent/src/
      lib.rs
      config.rs
      builder.rs
      agent.rs
      prompt.rs
    nanobuild-chat/src/
      lib.rs
      handle.rs
      actor.rs
      commands.rs
      persist.rs
      session_id.rs
    nanobuild-shell/src/
      lib.rs
      host.rs
      session/{mod,actor,handle,commands,events,turn,tool_calls,spawn}.rs
    nanobuild/src/
      main.rs
      cli.rs
      config.rs
      session_ui.rs
      headless.rs
      input.rs
      permission_ui.rs
      permission_headless.rs
```

职责：`types` 只做协议无关模型和三种 encode；`sampler` 只出网与 SSE；`tools` 是工具 + 权限 trait；`chat` 是历史与 JSONL；`agent` 是定义与 system prompt；`shell` 是 actor 与 turn loop；`nanobuild` 是 CLI / 会话界面 / `-p`。

---

### Task 1: Workspace 与 `nanobuild-types` 核心类型

**Files:**
- Create: `Cargo.toml`
- Create: `rust-toolchain.toml`
- Create: `rustfmt.toml`
- Create: `.gitignore`
- Create: `crates/nanobuild-types/Cargo.toml`
- Create: `crates/nanobuild-types/src/lib.rs`
- Create: `crates/nanobuild-types/src/types.rs`
- Create: `crates/nanobuild-types/src/conversation.rs`（`pub mod chat_completions` 等指向 `conversation/*.rs`，不要再写 `conversation/mod.rs`）
- Create: `crates/nanobuild-types/src/error.rs`
- Create: 其余六个 crate 的 `Cargo.toml` + `src/lib.rs` 空壳（锁定目录树；本 task 不写逻辑）

**Interfaces:**
- Consumes: 无
- Produces:
  - `ApiBackend` / `AuthScheme` / `default_auth_scheme(ApiBackend) -> AuthScheme`
  - `ConversationItem::{System,User,Assistant,ToolResult}`
  - `SystemItem { content: String }`
  - `UserItem { content: String }`
  - `AssistantItem { content: String, tool_calls: Vec<ToolCall> }`
  - `ToolResultItem { tool_call_id: String, content: String }`
  - `ToolCall { id: String, name: String, arguments: String }`
  - `ToolSpec { name: String, description: String, parameters: serde_json::Value }`
  - `ConversationRequest { items, tools, model }`
  - `ConversationResponse { content, tool_calls }`
  - `sanitize_tool_arguments(id: &str, name: &str, arguments: &str) -> String`

- [ ] **Step 1: 初始化 git 与 workspace 清单**

```bash
cd /Users/wjs/work/ossp/nanobuild
git init
```

`rust-toolchain.toml`:

```toml
[toolchain]
channel = "1.85.0"
components = ["rustfmt", "clippy"]
```

`rustfmt.toml`:

```toml
edition = "2021"
```

`.gitignore`:

```gitignore
/target
**/*.rs.bk
.DS_Store
```

根 `Cargo.toml`:

```toml
[workspace]
resolver = "2"
members = [
    "crates/nanobuild-types",
    "crates/nanobuild-sampler",
    "crates/nanobuild-tools",
    "crates/nanobuild-agent",
    "crates/nanobuild-chat",
    "crates/nanobuild-shell",
    "crates/nanobuild",
]

[workspace.package]
edition = "2021"
license = "MIT"
version = "0.1.0"

[workspace.dependencies]
async-trait = "0.1"
chrono = { version = "0.4", default-features = false, features = ["clock", "std"] }
clap = { version = "4", features = ["derive", "env"] }
dirs = "6"
futures = "0.3"
ignore = "0.4"
regex = "1"
reqwest = { version = "0.12", default-features = false, features = ["json", "rustls-tls", "stream"] }
reedline = "0.40"
serde = { version = "1", features = ["derive"] }
serde_json = "1"
sha2 = "0.10"
similar = "2"
tempfile = "3"
thiserror = "2"
tokio = { version = "1", features = ["fs", "io-util", "macros", "process", "rt-multi-thread", "signal", "sync", "time"] }
tokio-util = { version = "0.7", features = ["rt"] }
toml = "0.8"
tracing = "0.1"
uuid = { version = "1", features = ["v7", "std"] }
wiremock = "0.6"
```

每个库 crate 的 `Cargo.toml` 先写成：

```toml
[package]
name = "nanobuild-types"
version.workspace = true
edition.workspace = true
license.workspace = true

[dependencies]
serde = { workspace = true }
serde_json = { workspace = true }
thiserror = { workspace = true }
```

`nanobuild` 二进制 crate：

```toml
[package]
name = "nanobuild"
version.workspace = true
edition.workspace = true
license.workspace = true

[[bin]]
name = "nanobuild"
path = "src/main.rs"

[dependencies]
```

空壳 `src/lib.rs` / `src/main.rs`：

```rust
// crates/nanobuild-sampler 等
```

```rust
// crates/nanobuild/src/main.rs
fn main() {}
```

- [ ] **Step 2: 写失败测试（类型 JSONL 形状 + 默认 auth）**

`crates/nanobuild-types/src/conversation.rs` 先只放测试会引用的空模块路径；测试写在 `crates/nanobuild-types/src/types.rs` 和 `conversation.rs` 底部。

先在 `crates/nanobuild-types/src/lib.rs` 写：

```rust
pub mod conversation;
pub mod error;
pub mod types;

pub use conversation::*;
pub use error::*;
pub use types::*;
```

在 `types.rs` 底部加：

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_defaults_to_x_api_key() {
        assert_eq!(default_auth_scheme(ApiBackend::Messages), AuthScheme::XApiKey);
        assert_eq!(default_auth_scheme(ApiBackend::ChatCompletions), AuthScheme::Bearer);
        assert_eq!(default_auth_scheme(ApiBackend::Responses), AuthScheme::Bearer);
    }

    #[test]
    fn api_backend_from_cli_string() {
        assert_eq!("chat_completions".parse::<ApiBackend>().unwrap(), ApiBackend::ChatCompletions);
        assert_eq!("responses".parse::<ApiBackend>().unwrap(), ApiBackend::Responses);
        assert_eq!("messages".parse::<ApiBackend>().unwrap(), ApiBackend::Messages);
        assert!("nope".parse::<ApiBackend>().is_err());
    }
}
```

在 `conversation.rs` 底部加：

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonl_tagged_roundtrip() {
        let items = vec![
            ConversationItem::System(SystemItem { content: "sys".into() }),
            ConversationItem::User(UserItem { content: "hi".into() }),
            ConversationItem::Assistant(AssistantItem {
                content: "ok".into(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: r#"{"target_file":"a.rs"}"#.into(),
                }],
            }),
            ConversationItem::ToolResult(ToolResultItem {
                tool_call_id: "c1".into(),
                content: "fn main() {}".into(),
            }),
        ];
        let line = serde_json::to_string(&items[2]).unwrap();
        assert!(line.contains(r#""type":"assistant""#));
        assert!(line.contains(r#""name":"read_file""#));
        let back: ConversationItem = serde_json::from_str(&line).unwrap();
        match back {
            ConversationItem::Assistant(a) => {
                assert_eq!(a.tool_calls[0].arguments, r#"{"target_file":"a.rs"}"#);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn sanitize_invalid_arguments_becomes_empty_object() {
        assert_eq!(sanitize_tool_arguments("c1", "bash", "not-json"), "{}");
        assert_eq!(
            sanitize_tool_arguments("c1", "bash", r#"{"command":"ls"}"#),
            r#"{"command":"ls"}"#
        );
        for non_object in ["null", "[]", "\"text\"", "42"] {
            assert_eq!(sanitize_tool_arguments("c1", "bash", non_object), "{}");
        }
    }
}
```

- [ ] **Step 3: 跑测试，确认失败**

```bash
cargo test -p nanobuild-types
```

Expected: FAIL，`ApiBackend` / `ConversationItem` / `sanitize_tool_arguments` 未定义。不要加 `--offline`：空仓库第一次拉依赖时会因缓存缺失失败，错误不是「类型未定义」，TDD 信号是错的。

- [ ] **Step 4: 最小实现**

`crates/nanobuild-types/src/error.rs`:

```rust
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TypesError {
    #[error("unknown api backend: {0}")]
    UnknownApiBackend(String),
    #[error("invalid conversation item: {0}")]
    InvalidItem(String),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, TypesError>;
```

`crates/nanobuild-types/src/types.rs`:

```rust
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::{Result, TypesError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiBackend {
    ChatCompletions,
    Responses,
    Messages,
}

impl FromStr for ApiBackend {
    type Err = TypesError;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "chat_completions" => Ok(Self::ChatCompletions),
            "responses" => Ok(Self::Responses),
            "messages" => Ok(Self::Messages),
            other => Err(TypesError::UnknownApiBackend(other.to_string())),
        }
    }
}

impl ApiBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat_completions",
            Self::Responses => "responses",
            Self::Messages => "messages",
        }
    }

    pub fn path(self) -> &'static str {
        match self {
            Self::ChatCompletions => "/chat/completions",
            Self::Responses => "/responses",
            Self::Messages => "/messages",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthScheme {
    Bearer,
    XApiKey,
}

pub fn default_auth_scheme(backend: ApiBackend) -> AuthScheme {
    match backend {
        ApiBackend::Messages => AuthScheme::XApiKey,
        ApiBackend::ChatCompletions | ApiBackend::Responses => AuthScheme::Bearer,
    }
}
```

`crates/nanobuild-types/src/conversation.rs`:

```rust
use serde::{Deserialize, Serialize};

pub mod chat_completions;
pub mod messages;
pub mod responses;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConversationItem {
    System(SystemItem),
    User(UserItem),
    Assistant(AssistantItem),
    ToolResult(ToolResultItem),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SystemItem {
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserItem {
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AssistantItem {
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolResultItem {
    pub tool_call_id: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

pub type ToolDefinition = ToolSpec;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationRequest {
    pub items: Vec<ConversationItem>,
    pub tools: Vec<ToolSpec>,
    pub model: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationResponse {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
}

/// Providers that validate `function.arguments` reject the whole request.
/// Execution still sees the original text and writes an error ToolResult.
pub fn sanitize_tool_arguments(_id: &str, _name: &str, arguments: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(arguments) {
        Ok(value) if value.is_object() => arguments.to_string(),
        _ => "{}".to_string(),
    }
}

impl ConversationItem {
    pub fn system(content: impl Into<String>) -> Self {
        Self::System(SystemItem { content: content.into() })
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self::User(UserItem { content: content.into() })
    }
    pub fn assistant(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self::Assistant(AssistantItem { content: content.into(), tool_calls })
    }
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self::ToolResult(ToolResultItem {
            tool_call_id: tool_call_id.into(),
            content: content.into(),
        })
    }
}
```

三个子模块先放空文件：

```rust
// conversation/chat_completions.rs / responses.rs / messages.rs
```

- [ ] **Step 5: 跑测试确认通过并提交**

```bash
cargo test -p nanobuild-types
```

Expected: PASS。

```bash
git add Cargo.toml rust-toolchain.toml rustfmt.toml .gitignore crates
git commit -m "$(cat <<'EOF'
feat: scaffold workspace and nanobuild-types conversation items

EOF
)"
```

---

### Task 2: Chat Completions 请求编码

**Files:**
- Modify: `crates/nanobuild-types/src/conversation/chat_completions.rs`
- Create: `crates/nanobuild-types/tests/chat_completions.rs`
- Create: `crates/nanobuild-types/tests/fixtures/chat_completions/request_text_and_tools.json`

**Interfaces:**
- Consumes: `ConversationRequest`, `ConversationItem`, `sanitize_tool_arguments`
- Produces:
  - `pub fn encode_chat_completions(req: &ConversationRequest) -> serde_json::Value`
  - `pub fn items_to_chat_messages(items: &[ConversationItem]) -> Vec<serde_json::Value>`
  - 不是 JSON 对象的 `arguments`（含语法错误及合法标量/数组）在 encode 时变成 `"{}"`，历史 item 本身不改
  - 本 crate **不**提供 Chat Completions 响应 decode；入站 SSE 在 Task 5 解析。规格 §10 的 fixture 往返 = `ConversationRequest` encode 等于 fixture JSON

- [ ] **Step 1: 写失败测试**

`tests/fixtures/chat_completions/request_text_and_tools.json`（期望 wire，不含 stream 字段以外的多余键）：

```json
{
  "model": "grok-4",
  "stream": true,
  "messages": [
    { "role": "system", "content": "you are nanobuild" },
    { "role": "user", "content": "read a.rs" },
    {
      "role": "assistant",
      "content": "",
      "tool_calls": [
        {
          "id": "c1",
          "type": "function",
          "function": {
            "name": "read_file",
            "arguments": "{\"target_file\":\"a.rs\"}"
          }
        }
      ]
    },
    { "role": "tool", "tool_call_id": "c1", "content": "fn main() {}" }
  ],
  "tools": [
    {
      "type": "function",
      "function": {
        "name": "read_file",
        "description": "Read a file",
        "parameters": {
          "type": "object",
          "properties": { "target_file": { "type": "string" } }
        }
      }
    }
  ]
}
```

`tests/chat_completions.rs`:

```rust
use nanobuild_types::conversation::chat_completions::encode_chat_completions;
use nanobuild_types::*;

fn sample_req(arguments: &str) -> ConversationRequest {
    ConversationRequest {
        model: "grok-4".into(),
        tools: vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "target_file": { "type": "string" } }
            }),
        }],
        items: vec![
            ConversationItem::system("you are nanobuild"),
            ConversationItem::user("read a.rs"),
            ConversationItem::assistant(
                "",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: arguments.into(),
                }],
            ),
            ConversationItem::tool_result("c1", "fn main() {}"),
        ],
    }
}

#[test]
fn encode_system_user_assistant_tool_roundtrip() {
    let got = encode_chat_completions(&sample_req(r#"{"target_file":"a.rs"}"#));
    let expected: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/chat_completions/request_text_and_tools.json"
    ))
    .unwrap();
    assert_eq!(got, expected);
}

#[test]
fn illegal_arguments_become_empty_object_on_the_wire() {
    let got = encode_chat_completions(&sample_req("not-json{{{"));
    let args = got["messages"][2]["tool_calls"][0]["function"]["arguments"]
        .as_str()
        .unwrap();
    assert_eq!(args, "{}");

    for non_object in ["null", "[]", "\"text\"", "42"] {
        let got = encode_chat_completions(&sample_req(non_object));
        assert_eq!(
            got["messages"][2]["tool_calls"][0]["function"]["arguments"],
            "{}",
        );
    }
}
```

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild-types --test chat_completions
```

Expected: FAIL，`encode_chat_completions` 未定义。

- [ ] **Step 3: 实现 encode**

```rust
use serde_json::{json, Value};

use super::{sanitize_tool_arguments, ConversationItem, ConversationRequest};

pub fn encode_chat_completions(req: &ConversationRequest) -> Value {
    json!({
        "model": req.model,
        "stream": true,
        "messages": items_to_chat_messages(&req.items),
        "tools": req.tools.iter().map(|t| json!({
            "type": "function",
            "function": {
                "name": t.name,
                "description": t.description,
                "parameters": t.parameters,
            }
        })).collect::<Vec<_>>(),
    })
}

pub fn items_to_chat_messages(items: &[ConversationItem]) -> Vec<Value> {
    items
        .iter()
        .map(|item| match item {
            ConversationItem::System(s) => json!({"role": "system", "content": s.content}),
            ConversationItem::User(u) => json!({"role": "user", "content": u.content}),
            ConversationItem::Assistant(a) => {
                let mut msg = json!({"role": "assistant", "content": a.content});
                if !a.tool_calls.is_empty() {
                    msg["tool_calls"] = Value::Array(
                        a.tool_calls
                            .iter()
                            .map(|tc| {
                                json!({
                                    "id": tc.id,
                                    "type": "function",
                                    "function": {
                                        "name": tc.name,
                                        "arguments": sanitize_tool_arguments(&tc.id, &tc.name, &tc.arguments),
                                    }
                                })
                            })
                            .collect(),
                    );
                }
                msg
            }
            ConversationItem::ToolResult(t) => json!({
                "role": "tool",
                "tool_call_id": t.tool_call_id,
                "content": t.content,
            }),
        })
        .collect()
}
```

在 `conversation.rs` 里 `pub use chat_completions::encode_chat_completions;`。

- [ ] **Step 4: 跑测试确认通过**

```bash
cargo test -p nanobuild-types --test chat_completions
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-types
git commit -m "$(cat <<'EOF'
feat: encode ConversationRequest as Chat Completions wire JSON

EOF
)"
```

---

### Task 3: Responses 请求编码

**Files:**
- Modify: `crates/nanobuild-types/src/conversation/responses.rs`
- Create: `crates/nanobuild-types/tests/responses.rs`
- Create: `crates/nanobuild-types/tests/fixtures/responses/request_text_and_tools.json`

**Interfaces:**
- Consumes: `ConversationRequest`
- Produces: `pub fn encode_responses(req: &ConversationRequest) -> serde_json::Value`
- 映射：`System` → 顶层 `instructions`（多条 system 用 `\n\n` 拼接）；`User` → `{type:message, role:user, content:[{type:input_text,text}]}`；`Assistant` 文本 → `{type:message, role:assistant, content:[{type:output_text,text}]}`；每个 tool call → `{type:function_call, call_id, name, arguments}`；`ToolResult` → `{type:function_call_output, call_id, output}`
- 工具：`{type:function, name, description, parameters}`
- 不是 JSON 对象的 arguments encode 成 `"{}"`

- [ ] **Step 1: 写失败测试**

`tests/fixtures/responses/request_text_and_tools.json`:

```json
{
  "model": "grok-4",
  "stream": true,
  "instructions": "you are nanobuild",
  "input": [
    {
      "type": "message",
      "role": "user",
      "content": [{ "type": "input_text", "text": "read a.rs" }]
    },
    {
      "type": "function_call",
      "call_id": "c1",
      "name": "read_file",
      "arguments": "{\"target_file\":\"a.rs\"}"
    },
    {
      "type": "function_call_output",
      "call_id": "c1",
      "output": "fn main() {}"
    }
  ],
  "tools": [
    {
      "type": "function",
      "name": "read_file",
      "description": "Read a file",
      "parameters": {
        "type": "object",
        "properties": { "target_file": { "type": "string" } }
      }
    }
  ]
}
```

`tests/responses.rs`：构造与 Task 2 相同的 `ConversationRequest`（含空 content 的 assistant+tool_call），断言 `encode_responses` 等于 fixture。另测非法 arguments → `"{}"`。assistant 若 `content` 非空，`input` 里 function_call **之前**必须有一条 assistant message。

```rust
use nanobuild_types::conversation::responses::encode_responses;
use nanobuild_types::*;

fn sample_req(args: &str, assistant_text: &str) -> ConversationRequest {
    ConversationRequest {
        model: "grok-4".into(),
        tools: vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "target_file": { "type": "string" } }
            }),
        }],
        items: vec![
            ConversationItem::system("you are nanobuild"),
            ConversationItem::user("read a.rs"),
            ConversationItem::assistant(
                assistant_text,
                vec![ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: args.into(),
                }],
            ),
            ConversationItem::tool_result("c1", "fn main() {}"),
        ],
    }
}

#[test]
fn encode_matches_fixture() {
    let got = encode_responses(&sample_req(r#"{"target_file":"a.rs"}"#, ""));
    let expected: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/responses/request_text_and_tools.json")).unwrap();
    assert_eq!(got, expected);
}

#[test]
fn assistant_text_emitted_before_function_call() {
    let got = encode_responses(&sample_req(r#"{"target_file":"a.rs"}"#, "working"));
    assert_eq!(got["input"][1]["type"], "message");
    assert_eq!(got["input"][1]["role"], "assistant");
    assert_eq!(got["input"][2]["type"], "function_call");
}

#[test]
fn illegal_arguments_become_empty_object() {
    let got = encode_responses(&sample_req("nope", ""));
    assert_eq!(got["input"][1]["arguments"], "{}");

    for non_object in ["null", "[]", "\"text\"", "42"] {
        let got = encode_responses(&sample_req(non_object, ""));
        assert_eq!(got["input"][1]["arguments"], "{}");
    }
}
```

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild-types --test responses
```

Expected: FAIL，`encode_responses` 未定义。

- [ ] **Step 3: 实现**

```rust
use serde_json::{json, Value};

use super::{sanitize_tool_arguments, ConversationItem, ConversationRequest};

pub fn encode_responses(req: &ConversationRequest) -> Value {
    let mut instructions = String::new();
    let mut input = Vec::new();

    for item in &req.items {
        match item {
            ConversationItem::System(s) => {
                if !instructions.is_empty() {
                    instructions.push_str("\n\n");
                }
                instructions.push_str(&s.content);
            }
            ConversationItem::User(u) => input.push(json!({
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": u.content }],
            })),
            ConversationItem::Assistant(a) => {
                if !a.content.is_empty() {
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": a.content }],
                    }));
                }
                for tc in &a.tool_calls {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": tc.id,
                        "name": tc.name,
                        "arguments": sanitize_tool_arguments(&tc.id, &tc.name, &tc.arguments),
                    }));
                }
            }
            ConversationItem::ToolResult(t) => input.push(json!({
                "type": "function_call_output",
                "call_id": t.tool_call_id,
                "output": t.content,
            })),
        }
    }

    json!({
        "model": req.model,
        "stream": true,
        "instructions": instructions,
        "input": input,
        "tools": req.tools.iter().map(|t| json!({
            "type": "function",
            "name": t.name,
            "description": t.description,
            "parameters": t.parameters,
        })).collect::<Vec<_>>(),
    })
}
```

- [ ] **Step 4: 跑测试确认通过**

```bash
cargo test -p nanobuild-types --test responses
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-types
git commit -m "$(cat <<'EOF'
feat: encode ConversationRequest as Responses wire JSON

EOF
)"
```

---

### Task 4: Messages 请求编码

**Files:**
- Modify: `crates/nanobuild-types/src/conversation/messages.rs`
- Create: `crates/nanobuild-types/tests/messages.rs`
- Create: `crates/nanobuild-types/tests/fixtures/messages/request_text_and_tools.json`

**Interfaces:**
- Consumes: `ConversationRequest`
- Produces: `pub fn encode_messages(req: &ConversationRequest) -> serde_json::Value`
- `System` → 顶层 `system` 字符串（多条 `\n\n`）
- `Assistant` + `tool_calls` → `role: assistant` 的 `content` blocks：可选 `text` + 每个 `tool_use`
- **连续** `ToolResult` 收成 **一条** `role: user` 消息里的多个 `tool_result` blocks，不是独立 role
- `tool_use.input` 必须是 JSON 对象；语法非法或合法非对象 arguments 用 `{}`
- 工具用 `input_schema`（不是 `parameters`）
- 不带 `thinking`
- 带 `"max_tokens": 8192`

- [ ] **Step 1: 写失败测试**

`tests/fixtures/messages/request_text_and_tools.json`:

```json
{
  "model": "grok-4",
  "stream": true,
  "max_tokens": 8192,
  "system": "you are nanobuild",
  "messages": [
    { "role": "user", "content": "read a.rs" },
    {
      "role": "assistant",
      "content": [
        {
          "type": "tool_use",
          "id": "c1",
          "name": "read_file",
          "input": { "target_file": "a.rs" }
        }
      ]
    },
    {
      "role": "user",
      "content": [
        {
          "type": "tool_result",
          "tool_use_id": "c1",
          "content": "fn main() {}"
        }
      ]
    }
  ],
  "tools": [
    {
      "name": "read_file",
      "description": "Read a file",
      "input_schema": {
        "type": "object",
        "properties": { "target_file": { "type": "string" } }
      }
    }
  ]
}
```

`tests/messages.rs`：

- fixture 往返（与 Task 2 相同的 4 条 item）
- 两个连续 `ToolResult` 必须合成 **一条** user 消息、两个 `tool_result` block
- 非法 arguments → `input: {}`
- 编码结果 **没有** `thinking` 字段

```rust
use nanobuild_types::conversation::messages::encode_messages;
use nanobuild_types::*;

fn base_items(args: &str) -> Vec<ConversationItem> {
    vec![
        ConversationItem::system("you are nanobuild"),
        ConversationItem::user("read a.rs"),
        ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: args.into(),
            }],
        ),
        ConversationItem::tool_result("c1", "fn main() {}"),
    ]
}

#[test]
fn encode_matches_fixture() {
    let req = ConversationRequest {
        model: "grok-4".into(),
        tools: vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "target_file": { "type": "string" } }
            }),
        }],
        items: base_items(r#"{"target_file":"a.rs"}"#),
    };
    let expected: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/messages/request_text_and_tools.json")).unwrap();
    assert_eq!(encode_messages(&req), expected);
}

#[test]
fn consecutive_tool_results_become_one_user_message() {
    let req = ConversationRequest {
        model: "grok-4".into(),
        tools: vec![],
        items: vec![
            ConversationItem::assistant(
                "",
                vec![
                    ToolCall { id: "c1".into(), name: "read_file".into(), arguments: "{}".into() },
                    ToolCall { id: "c2".into(), name: "list_dir".into(), arguments: "{}".into() },
                ],
            ),
            ConversationItem::tool_result("c1", "a"),
            ConversationItem::tool_result("c2", "b"),
        ],
    };
    let msgs = encode_messages(&req)["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[1]["role"], "user");
    assert_eq!(msgs[1]["content"].as_array().unwrap().len(), 2);
    assert_eq!(msgs[1]["content"][0]["type"], "tool_result");
    assert_eq!(msgs[1]["content"][1]["tool_use_id"], "c2");
}

#[test]
fn illegal_arguments_become_empty_object_and_no_thinking() {
    let req = ConversationRequest {
        model: "m".into(),
        tools: vec![],
        items: base_items("not-json"),
    };
    let got = encode_messages(&req);
    assert_eq!(got["messages"][1]["content"][0]["input"], serde_json::json!({}));
    assert!(got.get("thinking").is_none());

    for non_object in ["null", "[]", "\"text\"", "42"] {
        let req = ConversationRequest {
            model: "m".into(),
            tools: vec![],
            items: base_items(non_object),
        };
        assert_eq!(
            encode_messages(&req)["messages"][1]["content"][0]["input"],
            serde_json::json!({}),
            "tool_use.input must be an object: {non_object}",
        );
    }
}
```

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild-types --test messages
```

Expected: FAIL，`encode_messages` 未定义。

- [ ] **Step 3: 实现**

```rust
use serde_json::{json, Value};

use super::{ConversationItem, ConversationRequest};

const MAX_TOKENS: u32 = 8192;

pub fn encode_messages(req: &ConversationRequest) -> Value {
    let mut system = String::new();
    let mut messages: Vec<Value> = Vec::new();
    let mut pending_tool_results: Vec<Value> = Vec::new();

    let flush_tools = |pending: &mut Vec<Value>, msgs: &mut Vec<Value>| {
        if !pending.is_empty() {
            msgs.push(json!({"role": "user", "content": pending.clone()}));
            pending.clear();
        }
    };

    for item in &req.items {
        match item {
            ConversationItem::System(s) => {
                flush_tools(&mut pending_tool_results, &mut messages);
                if !system.is_empty() {
                    system.push_str("\n\n");
                }
                system.push_str(&s.content);
            }
            ConversationItem::User(u) => {
                flush_tools(&mut pending_tool_results, &mut messages);
                messages.push(json!({"role": "user", "content": u.content}));
            }
            ConversationItem::Assistant(a) => {
                flush_tools(&mut pending_tool_results, &mut messages);
                let mut content = Vec::new();
                if !a.content.is_empty() {
                    content.push(json!({"type": "text", "text": a.content}));
                }
                for tc in &a.tool_calls {
                    let input = serde_json::from_str::<Value>(&tc.arguments)
                        .ok()
                        .filter(Value::is_object)
                        .unwrap_or_else(|| json!({}));
                    content.push(json!({
                        "type": "tool_use",
                        "id": tc.id,
                        "name": tc.name,
                        "input": input,
                    }));
                }
                messages.push(json!({"role": "assistant", "content": content}));
            }
            ConversationItem::ToolResult(t) => {
                pending_tool_results.push(json!({
                    "type": "tool_result",
                    "tool_use_id": t.tool_call_id,
                    "content": t.content,
                }));
            }
        }
    }
    flush_tools(&mut pending_tool_results, &mut messages);

    json!({
        "model": req.model,
        "stream": true,
        "max_tokens": MAX_TOKENS,
        "system": system,
        "messages": messages,
        "tools": req.tools.iter().map(|t| json!({
            "name": t.name,
            "description": t.description,
            "input_schema": t.parameters,
        })).collect::<Vec<_>>(),
    })
}
```

- [ ] **Step 4: 跑测试确认通过**

```bash
cargo test -p nanobuild-types --test messages
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-types
git commit -m "$(cat <<'EOF'
feat: encode ConversationRequest as Anthropic Messages wire JSON

EOF
)"
```

---

### Task 5: Sampler handle、Chat Completions SSE、首个输出前重试、Cancel

**Files:**
- Modify: `crates/nanobuild-sampler/Cargo.toml`
- Create: `crates/nanobuild-sampler/src/{lib,handle,actor,client,config,events,retry}.rs`
- Create: `crates/nanobuild-sampler/src/stream/mod.rs`
- Create: `crates/nanobuild-sampler/src/stream/chat_completions.rs`
- Create: `crates/nanobuild-sampler/src/scripted.rs`
- Create: `crates/nanobuild-sampler/tests/chat_completions_sse.rs`

**Interfaces:**
- Consumes: `ConversationRequest`, `ConversationResponse`, `ApiBackend`, `AuthScheme`, `encode_chat_completions`
- Produces:

```rust
pub struct SamplerConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub api_backend: ApiBackend,
    pub auth_scheme: AuthScheme,
}

pub enum SamplingEvent {
    StreamStarted { request_id: String },
    TextDelta { request_id: String, text: String },
    ReasoningDelta { request_id: String, text: String },
    ToolCallDelta {
        request_id: String,
        tool_index: u32,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: Option<String>,
    },
    Retrying { request_id: String, attempt: u32, reason: String },
    Completed { request_id: String, response: ConversationResponse },
    Error { request_id: String, error: SamplingError },
}

pub enum SamplingError {
    Auth { status: u16, message: String },
    ContextOverflow { message: String },
    Http { status: u16, message: String },
    Transport { message: String },
    Cancelled,
    Lagged,
}

#[derive(Clone)]
pub struct SamplerHandle { /* command sender + broadcast sender */ }

impl SamplerHandle {
    pub fn spawn(config: SamplerConfig) -> Self;
    pub fn submit(&self, request_id: String, request: ConversationRequest);
    pub fn cancel(&self, request_id: &str);
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<SamplingEvent>;
}

pub fn join_url(base_url: &str, path: &str) -> String; // trim trailing / on base, do not add extra /v1
```

- 共享 channel 用 `broadcast`，容量 **1024**。订阅方若收到 `Lagged`，必须转成 `SamplingEvent::Error { error: Lagged }`，禁止静默丢 delta。
- `submit` fire-and-forget。每个事件带 `request_id`。
- Chat Completions：`POST {base_url}/chat/completions`，`Authorization: Bearer`。
- `ToolCallDelta.arguments_delta` 按 `tool_index` 累积，禁止对单片 JSON parse。
- 重试（`retry.rs` 的 `classify` + `actor`）：
  - 401 / 403 → `Auth`，不重试
  - 上下文超限 400（body 含 `context_length_exceeded` / `maximum context` / `context length` / `too many tokens`）→ `ContextOverflow`，不重试
  - 其它 4xx → `Http`，不重试
  - 429：尚无模型输出时最多再试 **2** 次（共 3 次）；尊重 `Retry-After`（秒），否则指数退避 `200ms * 2^attempt`
  - 5xx / 连接失败 / SSE 中途断开：尚无模型输出时最多再试 **2** 次
  - 任意 Text/Reasoning/ToolCall delta 之后不再重试
  - `StreamStarted` 不算输出
  - 每次 attempt 新建 `ChatCompletionsAccumulator`
- `cancel(request_id)` 取消该 request 的 `CancellationToken`，abort HTTP；发 `Error { Cancelled }`（若尚未 Completed）
- HTTP request、SSE 读取和每次 retry/backoff sleep 都在 `tokio::select!` 中监听同一个 token；`Retry-After` 再长也能立即 Cancel
- request terminal 后通过内部 `RequestFinished` 从 actor 的 token map 移除；Cancel 不得在 Completed/Error 后再产生第二个 terminal event
- feature `test-util` 导出 `scripted::scripted_handle`

- [ ] **Step 1: 写失败的假 server 测试**

`crates/nanobuild-sampler/Cargo.toml`:

```toml
[package]
name = "nanobuild-sampler"
version.workspace = true
edition.workspace = true
license.workspace = true

[features]
default = []
test-util = []

[dependencies]
futures = { workspace = true }
nanobuild-types = { path = "../nanobuild-types" }
reqwest = { workspace = true }
serde = { workspace = true }
serde_json = { workspace = true }
thiserror = { workspace = true }
tokio = { workspace = true }
tokio-util = { workspace = true }
tracing = { workspace = true }

[dev-dependencies]
wiremock = { workspace = true }
nanobuild-sampler = { path = ".", features = ["test-util"] }
```

`tests/chat_completions_sse.rs`（完整；先写测试，实现放 Step 3）：

```rust
use std::time::{Duration, Instant};

use nanobuild_sampler::{SamplerConfig, SamplerHandle, SamplingError, SamplingEvent};
use nanobuild_types::{ApiBackend, AuthScheme, ConversationRequest};
use tokio::time::timeout;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn cfg(server: &MockServer) -> SamplerConfig {
    SamplerConfig {
        base_url: server.uri(),
        api_key: "test-key".into(),
        model: "grok-4".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::Bearer,
    }
}

fn req() -> ConversationRequest {
    ConversationRequest {
        model: "grok-4".into(),
        tools: vec![],
        items: vec![nanobuild_types::ConversationItem::user("hi")],
    }
}

fn sse_body(chunks: &[&str]) -> String {
    let mut out = String::new();
    for c in chunks {
        out.push_str("data: ");
        out.push_str(c);
        out.push_str("\n\n");
    }
    out.push_str("data: [DONE]\n\n");
    out
}

async fn collect_until_terminal(
    rx: &mut tokio::sync::broadcast::Receiver<SamplingEvent>,
) -> Vec<SamplingEvent> {
    let mut out = Vec::new();
    loop {
        let ev = timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        let done = matches!(
            ev,
            SamplingEvent::Completed { .. } | SamplingEvent::Error { .. }
        );
        out.push(ev);
        if done {
            break;
        }
    }
    out
}

#[tokio::test]
async fn streams_text_deltas_then_completed() {
    let server = MockServer::start().await;
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"content":"Hel"}}]}"#,
        r#"{"choices":[{"delta":{"content":"lo"}}]}"#,
    ]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;

    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r1".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    let texts: Vec<_> = evs
        .iter()
        .filter_map(|e| match e {
            SamplingEvent::TextDelta { request_id, text } => Some((request_id.as_str(), text.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(texts, vec![("r1", "Hel"), ("r1", "lo")]);
    match evs.last() {
        Some(SamplingEvent::Completed { request_id, response }) => {
            assert_eq!(request_id, "r1");
            assert_eq!(response.content, "Hello");
            assert!(response.tool_calls.is_empty());
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn accumulates_tool_arguments_by_index() {
    let server = MockServer::start().await;
    let body = sse_body(&[
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read_file","arguments":""}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"t"}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"arget\":\"a.rs\"}"}}]}}]}"#,
    ]);
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r2".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => {
            assert_eq!(response.tool_calls.len(), 1);
            assert_eq!(response.tool_calls[0].id, "c1");
            assert_eq!(response.tool_calls[0].name, "read_file");
            assert_eq!(response.tool_calls[0].arguments, r#"{"target":"a.rs"}"#);
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn does_not_retry_401() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(401).set_body_string(r#"{"error":"no"}"#))
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r3".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs.iter().all(|e| !matches!(e, SamplingEvent::Retrying { .. })));
    match evs.last() {
        Some(SamplingEvent::Error { error: SamplingError::Auth { status: 401, .. }, .. }) => {}
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn retries_429_before_output_then_succeeds() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body(&[r#"{"choices":[{"delta":{"content":"ok"}}]}"#])),
        )
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r4".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs.iter().any(|e| matches!(e, SamplingEvent::Retrying { attempt: 1, .. })));
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => assert_eq!(response.content, "ok"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn disconnect_before_output_retries_with_fresh_accumulator() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(""),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body(&[r#"{"choices":[{"delta":{"content":"ok"}}]}"#])),
        )
        .mount(&server)
        .await;

    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r-disc".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs.iter().any(|e| matches!(e, SamplingEvent::Retrying { attempt: 1, .. })));
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => assert_eq!(response.content, "ok"),
        other => panic!("{other:?}"),
    }
    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);
}

#[tokio::test]
async fn five_xx_before_output_retries_with_fresh_accumulator() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(503).set_body_string("unavailable"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse_body(&[r#"{"choices":[{"delta":{"content":"ok"}}]}"#])),
        )
        .mount(&server)
        .await;

    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r-503".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs.iter().any(|e| matches!(e, SamplingEvent::Retrying { attempt: 1, .. })));
    match evs.last() {
        Some(SamplingEvent::Completed { response, .. }) => assert_eq!(response.content, "ok"),
        other => panic!("{other:?}"),
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn does_not_retry_403() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(403).set_body_string(r#"{"error":"forbidden"}"#))
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r-403".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs.iter().all(|e| !matches!(e, SamplingEvent::Retrying { .. })));
    match evs.last() {
        Some(SamplingEvent::Error { error: SamplingError::Auth { status: 403, .. }, .. }) => {}
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn cancel_interrupts_retry_after_sleep() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "30"))
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("retry-cancel".into(), req());
    loop {
        if matches!(rx.recv().await.unwrap(), SamplingEvent::Retrying { .. }) {
            break;
        }
    }
    let started = Instant::now();
    handle.cancel("retry-cancel");
    let evs = collect_until_terminal(&mut rx).await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(matches!(
        evs.last(),
        Some(SamplingEvent::Error { error: SamplingError::Cancelled, .. })
    ));
}

#[tokio::test]
async fn does_not_retry_disconnect_after_text_delta() {
    let server = MockServer::start().await;
    // One chunk then close without [DONE] — parser treats as mid-stream disconnect.
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string("data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r5".into(), req());
    let evs = collect_until_terminal(&mut rx).await;
    assert!(evs.iter().any(|e| matches!(e, SamplingEvent::TextDelta { text, .. } if text == "Hi")));
    assert!(evs.iter().all(|e| !matches!(e, SamplingEvent::Retrying { .. })));
    assert!(matches!(
        evs.last(),
        Some(SamplingEvent::Error { error: SamplingError::Transport { .. }, .. })
    ));
}

#[tokio::test]
async fn cancel_aborts_hanging_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .mount(&server)
        .await;
    let handle = SamplerHandle::spawn(cfg(&server));
    let mut rx = handle.subscribe();
    handle.submit("r6".into(), req());
    tokio::time::sleep(Duration::from_millis(50)).await;
    handle.cancel("r6");
    let evs = collect_until_terminal(&mut rx).await;
    assert!(matches!(
        evs.last(),
        Some(SamplingEvent::Error { request_id, error: SamplingError::Cancelled })
            if request_id == "r6"
    ));
}

#[test]
fn join_url_does_not_duplicate_v1() {
    assert_eq!(
        nanobuild_sampler::join_url("https://api.x.ai/v1", "/chat/completions"),
        "https://api.x.ai/v1/chat/completions"
    );
    assert_eq!(
        nanobuild_sampler::join_url("https://api.x.ai/v1/", "/chat/completions"),
        "https://api.x.ai/v1/chat/completions"
    );
}
```

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild-sampler --test chat_completions_sse
```

Expected: FAIL，`SamplerHandle` 未定义。

- [ ] **Step 3: 实现**

`events.rs`：按 Interfaces 定义 `SamplingEvent` / `SamplingError`（`SamplingError` 要 `Clone`）。

`retry.rs`:

```rust
use crate::events::SamplingError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryClass {
    FatalAuth,
    FatalContext,
    FatalHttp,
    RetryRateLimit { retry_after_ms: u64 },
    RetryTransient,
}

pub fn is_context_overflow(status: u16, body: &str) -> bool {
    if status != 400 {
        return false;
    }
    let b = body.to_ascii_lowercase();
    b.contains("context_length_exceeded")
        || b.contains("maximum context")
        || b.contains("context length")
        || b.contains("too many tokens")
}

pub fn classify(status: u16, body: &str, retry_after: Option<&str>) -> RetryClass {
    match status {
        401 | 403 => RetryClass::FatalAuth,
        400 if is_context_overflow(status, body) => RetryClass::FatalContext,
        400..=499 if status != 429 => RetryClass::FatalHttp,
        429 => {
            let ms = retry_after
                .and_then(|s| s.parse::<u64>().ok())
                .map(|s| s.saturating_mul(1000))
                .unwrap_or(0);
            RetryClass::RetryRateLimit { retry_after_ms: ms }
        }
        _ => RetryClass::RetryTransient,
    }
}

pub fn backoff_ms(attempt: u32, retry_after_ms: Option<u64>) -> u64 {
    if let Some(ms) = retry_after_ms {
        if ms > 0 {
            return ms;
        }
    }
    200u64.saturating_mul(1u64 << attempt.min(4))
}

pub const MAX_RETRIES: u32 = 2;

pub fn to_error(class: RetryClass, status: u16, body: &str) -> SamplingError {
    match class {
        RetryClass::FatalAuth => SamplingError::Auth { status, message: body.into() },
        RetryClass::FatalContext => SamplingError::ContextOverflow { message: body.into() },
        _ => SamplingError::Http { status, message: body.into() },
    }
}
```

`config.rs`：`SamplerConfig` 原样。

`client.rs`：`join_url`；按 `AuthScheme` 填 header（Bearer / `x-api-key` + `anthropic-version: 2023-06-01`）；`POST` JSON。

`stream/chat_completions.rs`：按行读 SSE。空行分隔事件。只处理 `data:` 行。`data: [DONE]` 结束。每条 JSON 读 `choices[0].delta.content` 和 `choices[0].delta.tool_calls[]`（`index`/`id`/`function.name`/`function.arguments`）。

```rust
pub enum Delta {
    Text(String),
    Thinking(String),
    Tool {
        index: u32,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: Option<String>,
    },
}

pub struct AccumTool {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Default)]
pub struct ChatCompletionsAccumulator {
    pub content: String,
    pub tools: Vec<AccumTool>,
    pub saw_output: bool,
    pub saw_done: bool,
}

impl ChatCompletionsAccumulator {
    pub fn apply_chunk(&mut self, v: &serde_json::Value) -> Vec<Delta> {
        let mut out = Vec::new();
        let Some(delta) = v.pointer("/choices/0/delta") else {
            return out;
        };
        if let Some(text) = delta.get("content").and_then(|c| c.as_str()) {
            if !text.is_empty() {
                self.saw_output = true;
                self.content.push_str(text);
                out.push(Delta::Text(text.to_string()));
            }
        }
        if let Some(calls) = delta.get("tool_calls").and_then(|c| c.as_array()) {
            for call in calls {
                let index = call.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as u32;
                while self.tools.len() <= index as usize {
                    self.tools.push(AccumTool {
                        id: String::new(),
                        name: String::new(),
                        arguments: String::new(),
                    });
                }
                let slot = &mut self.tools[index as usize];
                let id = call.get("id").and_then(|x| x.as_str()).map(str::to_string);
                let name = call
                    .pointer("/function/name")
                    .and_then(|x| x.as_str())
                    .map(str::to_string);
                let arguments_delta = call
                    .pointer("/function/arguments")
                    .and_then(|x| x.as_str())
                    .map(str::to_string);
                if let Some(id) = id.as_ref() {
                    slot.id = id.clone();
                }
                if let Some(name) = name.as_ref() {
                    slot.name = name.clone();
                }
                if let Some(chunk) = arguments_delta.as_ref() {
                    slot.arguments.push_str(chunk);
                }
                if id.is_some() || name.is_some() || arguments_delta.as_ref().is_some_and(|s| !s.is_empty()) {
                    self.saw_output = true;
                    out.push(Delta::Tool { index, id, name, arguments_delta });
                }
            }
        }
        out
    }

    pub fn into_response(self) -> ConversationResponse {
        ConversationResponse {
            content: self.content,
            tool_calls: self
                .tools
                .into_iter()
                .map(|t| ToolCall { id: t.id, name: t.name, arguments: t.arguments })
                .collect(),
        }
    }
}

/// 按行消费 SSE。`data: [DONE]` 设 `saw_done`。没有 `event:` 行。
pub fn push_sse_line(acc: &mut ChatCompletionsAccumulator, line: &str) -> Result<Vec<Delta>, SamplingError> {
    let line = line.trim_end();
    let Some(data) = line.strip_prefix("data:") else {
        return Ok(Vec::new());
    };
    let data = data.trim();
    if data.is_empty() {
        return Ok(Vec::new());
    }
    if data == "[DONE]" {
        acc.saw_done = true;
        return Ok(Vec::new());
    }
    let v: serde_json::Value = serde_json::from_str(data)
        .map_err(|e| SamplingError::Transport { message: e.to_string() })?;
    Ok(acc.apply_chunk(&v))
}
```

流在发出任何 `Delta` 之后若连接断开且没有 `[DONE]`（`saw_output && !saw_done`），返回 `Transport`；`actor` 见 `saw_output` 则不得重试。

`handle.rs` / `actor.rs`：

```rust
enum SamplerCommand {
    Submit { request_id: String, request: ConversationRequest },
    Cancel { request_id: String },
    RequestFinished { request_id: String },
}
```

Actor 对每个 `Submit` spawn 一个 attempt loop：先把该 `request_id` 的 `CancellationToken` 放进 map，再启动 worker。`Cancel` 取消 token。worker 的所有等待都监听 token：HTTP 建连、SSE 下一块数据以及 retry/backoff sleep。terminal 前只发送一次 `Completed` 或 `Error`，随后发内部 `RequestFinished` 删除 map；迟到的 Cancel 不再产生事件。

retry sleep 必须是：

```rust
tokio::select! {
    _ = cancel.cancelled() => return finish_cancelled_once(...),
    _ = tokio::time::sleep(delay) => {}
}
```

流在没有任何 delta 且没有正常结束标记时断开，同样是可重试的 `Transport`；有 delta 后断开则直接 terminal Error。每次进入新 attempt 前创建全新的 accumulator。

成功路径：`StreamStarted` → 若干 delta → `Completed`。每次 retry 先发 `Retrying { attempt, reason }`，再 **new** accumulator。

`scripted.rs`（`#[cfg(feature = "test-util")]`）：

```rust
pub enum ScriptedResponse {
    Events(Vec<SamplingEvent>),
    HangUntilCancel,
    /// 先发 `Retrying { attempt: 1, reason }`，再挂起直到 cancel（供 shell 测 retry 等待中 Cancel）
    RetryThenHang { reason: String },
}

#[derive(Clone)]
pub struct ScriptedProbe {
    pub submits: Arc<AtomicU32>,
    pub subscriptions: Arc<AtomicU32>,
    pub active_requests: Arc<AtomicU32>,
}

pub fn scripted_handle(scripts: Vec<ScriptedResponse>) -> (SamplerHandle, ScriptedProbe);
```

`submit` 按次序取出下一条脚本并更新 probe。`HangUntilCancel` 等到 `cancel` 再发 `Error { Cancelled }`。`RetryThenHang` 先发 `Retrying`，再与 `HangUntilCancel` 相同地等待 cancel。事件里的 `request_id` 若脚本写了占位，handle 应改写成当前 `request_id`（约定：脚本可用 `request_id: ""`，spawn 时替换）。`subscriptions` 在每次 `SamplerHandle::subscribe()` 时增加；`active_requests` terminal 后归零，用于所有权与取消竞态断言。

- [ ] **Step 4: 跑测试确认通过**

```bash
cargo test -p nanobuild-sampler
```

Expected: PASS（Task 6 的 Responses/Messages 测试尚未加入）。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-sampler
git commit -m "$(cat <<'EOF'
feat: stream Chat Completions SSE with pre-output retry and cancel

EOF
)"
```

---

### Task 6: Responses 与 Messages SSE

**Files:**
- Create: `crates/nanobuild-sampler/src/stream/responses.rs`
- Create: `crates/nanobuild-sampler/src/stream/messages.rs`
- Create: `crates/nanobuild-sampler/tests/responses_sse.rs`
- Create: `crates/nanobuild-sampler/tests/messages_sse.rs`
- Modify: `crates/nanobuild-sampler/src/actor.rs`（按 `api_backend` 选 stream）
- Modify: `crates/nanobuild-sampler/src/client.rs`（Messages 头）

**Interfaces:**
- Consumes: Task 5 的 `SamplerHandle` / accumulator 模式
- Produces: 同一套 `SamplingEvent`；Responses 路径 `/responses` + Bearer；Messages 路径 `/messages` + `x-api-key` + `anthropic-version: 2023-06-01`
- Responses 识别：`response.output_text.delta` 的 `delta` 字符串；`response.output_item.added` 且 `item.type == function_call`（记下 `output_index` / `call_id` / `name`）；`response.function_call_arguments.delta` 的 `delta` 按 `output_index` 累积；`response.completed` 结束
- Messages 识别：`content_block_start`（`text` / `tool_use` / `thinking`）；`content_block_delta` 的 `text_delta` / `input_json_delta` / `thinking_delta`；`message_stop` 结束。`thinking_delta` → `ReasoningDelta`，**不**进入 `ConversationResponse.content`
- 假 server 各覆盖：纯文本流 + tool-call 流

- [ ] **Step 1: 写失败测试**

`tests/responses_sse.rs` 文本流：

```
event: response.output_text.delta
data: {"type":"response.output_text.delta","delta":"Hi"}

event: response.completed
data: {"type":"response.completed"}
```

tool 流：

```
event: response.output_item.added
data: {"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"read_file","arguments":""}}

event: response.function_call_arguments.delta
data: {"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"target_file\":\"a.rs\"}"}

event: response.completed
data: {"type":"response.completed"}
```

断言 `Authorization: Bearer test-key` 且 path `/responses`。

`tests/messages_sse.rs` 文本流：

```
event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}

event: message_stop
data: {"type":"message_stop"}
```

tool 流：

```
event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"c1","name":"read_file","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"target_file\":\"a.rs\"}"}}

event: message_stop
data: {"type":"message_stop"}
```

另加一条 `thinking_delta` → 必须出现 `ReasoningDelta`，且 `Completed.response.content` **不含**思考文本。

再加混合 block 测试：`index=0` 是 text，`index=1` 是 `tool_use`，随后 `index=1` 收到 `input_json_delta`。最终 `Completed.response.tool_calls` 必须恰好只有一个真实工具 `c1`，不得因 content block index 补出 `id/name` 为空的占位工具。

断言 header `x-api-key: test-key` 与 `anthropic-version: 2023-06-01`，path `/messages`。

辅助函数与 Task 5 的 `collect_until_terminal` 相同（每个测试文件复制一份，不要引用尚未稳定的内部测试工具）。

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild-sampler --test responses_sse --test messages_sse
```

Expected: FAIL（路径仍走 Chat Completions 或模块不存在）。

- [ ] **Step 3: 实现两个 stream + actor 分支**

`stream/mod.rs` 把字节拼成行，累积 `event:` / `data:`，空行刷新一个 SSE 事件。Chat Completions 常常没有 `event:` 行（视为 `message`）。

```rust
pub struct SseEvent {
    pub event: String, // default "message"
    pub data: String,
}

pub enum StreamKind { ChatCompletions, Responses, Messages }
```

Responses accumulator（`stream/responses.rs`）：

```rust
#[derive(Default)]
pub struct ResponsesAccumulator {
    pub content: String,
    pub tools: Vec<AccumTool>,
    pub index_map: HashMap<u32, usize>, // output_index -> tools slot
    pub saw_output: bool,
    pub completed: bool,
}

impl ResponsesAccumulator {
    pub fn apply(&mut self, event: &str, data: &serde_json::Value) -> Vec<Delta> {
        match event {
            "response.output_text.delta" => {
                let text = data.get("delta").and_then(|d| d.as_str()).unwrap_or("");
                if text.is_empty() {
                    return vec![];
                }
                self.saw_output = true;
                self.content.push_str(text);
                vec![Delta::Text(text.to_string())]
            }
            "response.output_item.added" => {
                let item = &data["item"];
                if item["type"].as_str() != Some("function_call") {
                    return vec![];
                }
                let output_index = data.get("output_index").and_then(|i| i.as_u64()).unwrap_or(0) as u32;
                let slot = self.tools.len();
                self.index_map.insert(output_index, slot);
                let id = item.get("call_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let name = item.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
                self.tools.push(AccumTool { id: id.clone(), name: name.clone(), arguments: String::new() });
                self.saw_output = true;
                vec![Delta::Tool {
                    index: output_index,
                    id: Some(id),
                    name: Some(name),
                    arguments_delta: None,
                }]
            }
            "response.function_call_arguments.delta" => {
                let output_index = data.get("output_index").and_then(|i| i.as_u64()).unwrap_or(0) as u32;
                let chunk = data.get("delta").and_then(|d| d.as_str()).unwrap_or("");
                if let Some(&slot) = self.index_map.get(&output_index) {
                    self.tools[slot].arguments.push_str(chunk);
                }
                self.saw_output = true;
                vec![Delta::Tool {
                    index: output_index,
                    id: None,
                    name: None,
                    arguments_delta: Some(chunk.to_string()),
                }]
            }
            "response.completed" => {
                self.completed = true;
                vec![]
            }
            _ => vec![],
        }
    }
}
```

Messages accumulator（`stream/messages.rs`）：

```rust
pub enum BlockKind { Text, Tool, Thinking }

#[derive(Default)]
pub struct MessagesAccumulator {
    pub content: String,
    pub tools: Vec<AccumTool>,
    pub blocks: HashMap<u32, BlockKind>,
    pub tool_slots: HashMap<u32, usize>, // content block index -> tools slot
    pub saw_output: bool,
    pub stopped: bool,
}

impl MessagesAccumulator {
    pub fn apply(&mut self, event: &str, data: &serde_json::Value) -> Vec<Delta> {
        match event {
            "content_block_start" => {
                let index = data["index"].as_u64().unwrap_or(0) as u32;
                let block = &data["content_block"];
                match block["type"].as_str() {
                    Some("tool_use") => {
                        self.blocks.insert(index, BlockKind::Tool);
                        let id = block["id"].as_str().unwrap_or("").to_string();
                        let name = block["name"].as_str().unwrap_or("").to_string();
                        let slot = self.tools.len();
                        self.tools.push(AccumTool { id: id.clone(), name: name.clone(), arguments: String::new() });
                        self.tool_slots.insert(index, slot);
                        self.saw_output = true;
                        vec![Delta::Tool { index, id: Some(id), name: Some(name), arguments_delta: None }]
                    }
                    Some("thinking") => {
                        self.blocks.insert(index, BlockKind::Thinking);
                        vec![]
                    }
                    _ => {
                        self.blocks.insert(index, BlockKind::Text);
                        vec![]
                    }
                }
            }
            "content_block_delta" => {
                let index = data["index"].as_u64().unwrap_or(0) as u32;
                let delta = &data["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        let text = delta["text"].as_str().unwrap_or("");
                        self.saw_output = true;
                        self.content.push_str(text);
                        vec![Delta::Text(text.to_string())]
                    }
                    Some("input_json_delta") => {
                        let chunk = delta["partial_json"].as_str().unwrap_or("");
                        if let Some(&slot) = self.tool_slots.get(&index) {
                            self.tools[slot].arguments.push_str(chunk);
                        }
                        self.saw_output = true;
                        vec![Delta::Tool { index, id: None, name: None, arguments_delta: Some(chunk.to_string()) }]
                    }
                    Some("thinking_delta") => {
                        let text = delta["thinking"].as_str()
                            .or_else(|| delta["text"].as_str())
                            .unwrap_or("");
                        if text.is_empty() {
                            return vec![];
                        }
                        self.saw_output = true;
                        vec![Delta::Thinking(text.to_string())]
                    }
                    _ => vec![],
                }
            }
            "message_stop" => {
                self.stopped = true;
                vec![]
            }
            _ => vec![],
        }
    }
}
```

Messages 的 block `index` 属于整个 content 数组，不能直接当 `tools: Vec<_>` 下标；只有看到 `tool_use` 时才向 `tools` push，并通过 `tool_slots` 找回该工具。`into_response` 只遍历这些真实工具，不生成占位项。

把 Task 5 的 `Delta` 加上 `Thinking(String)`，映射为 `SamplingEvent::ReasoningDelta`。`into_response` **忽略** thinking。

`actor` 按 `config.api_backend` 选 encode（`encode_chat_completions` / `encode_responses` / `encode_messages`）和 `ApiBackend::path()`。Messages 不要加 `thinking` 字段。正常结束条件：Chat Completions 看 `saw_done`；Responses 看 `completed`；Messages 看 `stopped`。否则若 `saw_output` → 不重试的 `Transport`。

- [ ] **Step 4: 跑测试确认通过**

```bash
cargo test -p nanobuild-sampler
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-sampler
git commit -m "$(cat <<'EOF'
feat: parse Responses and Messages SSE into SamplingEvent

EOF
)"
```

---

### Task 7: `Tool` / `ErasedTool` / `ToolBridge` / `PermissionHandle`

**Files:**
- Modify: `crates/nanobuild-tools/Cargo.toml`
- Create: `crates/nanobuild-tools/src/{lib,tool,dispatch,bridge,permission,paths}.rs`
- Create: `crates/nanobuild-tools/src/implementations/mod.rs`（空）
- Create: `crates/nanobuild-tools/tests/bridge.rs`

**Interfaces:**
- Consumes: `ToolSpec`（types）
- Produces:

```rust
#[async_trait]
pub trait Tool: Send + Sync + 'static {
    type Args: DeserializeOwned + Send;
    type Output: Into<ToolRunResult> + Send;
    fn id(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn parameters_schema(&self) -> serde_json::Value;
    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output;
}

#[derive(Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
    pub cancel: CancellationToken,
}

pub struct ToolRunResult {
    pub ok: bool,
    pub prompt_text: String,
    pub summary: String,
}

#[async_trait]
pub trait ErasedTool: Send + Sync {
    fn id(&self) -> &str;
    fn definition(&self) -> ToolSpec;
    async fn call(&self, ctx: ToolContext, args: serde_json::Value) -> ToolRunResult;
}

pub struct ToolAdapter<T: Tool>(pub T);

pub struct ToolBridge {
    tools: HashMap<String, Arc<dyn ErasedTool>>,
    bash: Option<Arc<BashRegistry>>, // Task 10 填完整实现；现在保持 None
}

/// Task 7 只放类型占位，Task 10 再加 pgid / kill。不要再引入 `BashHandle`。
#[derive(Default)]
pub struct BashRegistry;

impl ToolBridge {
    pub fn new() -> Self;
    pub fn register<T: Tool>(&mut self, tool: T);
    pub fn tool_definitions(&self) -> Vec<ToolSpec>; // 与 call 同一张 registry
    pub fn contains(&self, name: &str) -> bool;
    pub async fn call(
        &self,
        ctx: ToolContext,
        name: &str,
        args_json: serde_json::Value,
        call_id: &str,
    ) -> ToolRunResult;
    pub fn kill_foreground_bash(&self);
}

pub fn resolve_path(cwd: &Path, raw: &str) -> PathBuf; // 绝对原样，相对拼 cwd；不拦 cwd 外

pub const AUTO_ALLOW_TOOLS: &[&str] = &["read_file", "list_dir", "grep"];
pub fn is_auto_allow(name: &str) -> bool;

pub enum PermissionDecision { Allow, Deny, Cancelled }

#[async_trait]
pub trait PermissionHandle: Send + Sync {
    async fn request(&self, name: &str, summary: &str) -> PermissionDecision;
    fn set_bypass(&self, on: bool);
    fn bypass(&self) -> bool;
}

pub struct AtomicPermission {
    bypass: AtomicBool,
    mode: HeadlessMode, // AlwaysAllow / AlwaysDeny
}
```

未知工具与反序列化失败：返回 `ToolRunResult { ok: false, prompt_text: "...", .. }`，不 panic。`ToolContext` 由 turn 按调用构造：`cwd` 是会话 cwd，`cancel` 是当前 `RunningTurn.cancel` 的 clone；禁止在 `ToolBridge` 里临时使用进程 cwd 或创建一个与 turn 无关的新 token。

- [ ] **Step 1: 写失败测试**

`tests/bridge.rs`：定义测试用 `PingTool { Args = { n: u32 }, Output = ToolRunResult }`，`id = "ping"`。

```rust
#[tokio::test]
async fn definitions_and_call_share_registry() {
    let mut bridge = ToolBridge::new();
    bridge.register(PingTool);
    let defs = bridge.tool_definitions();
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].name, "ping");
    let out = bridge.call(test_ctx(), "ping", serde_json::json!({"n": 2}), "c1").await;
    assert!(out.ok);
    assert_eq!(out.prompt_text, "pong-2");
}

#[tokio::test]
async fn unknown_tool_and_bad_args_are_errors() {
    let bridge = ToolBridge::new();
    let unknown = bridge.call(test_ctx(), "nope", serde_json::json!({}), "c1").await;
    assert!(!unknown.ok);
    assert!(unknown.prompt_text.contains("unknown tool"));

    let mut bridge = ToolBridge::new();
    bridge.register(PingTool);
    let bad = bridge.call(test_ctx(), "ping", serde_json::json!({"n": "x"}), "c1").await;
    assert!(!bad.ok);
    assert!(bad.prompt_text.contains("invalid arguments"));
}

#[tokio::test]
async fn call_forwards_cwd_and_turn_cancel_context() {
    // ContextProbeTool 的 run() 把 ctx.cwd 与 ctx.cancel.is_cancelled() 写入 prompt_text。
    let mut bridge = ToolBridge::new();
    bridge.register(ContextProbeTool);
    let cancel = CancellationToken::new();
    cancel.cancel();
    let out = bridge.call(
        ToolContext { cwd: PathBuf::from("/tmp/session-a"), cancel },
        "context_probe",
        serde_json::json!({}),
        "c-context",
    ).await;
    assert_eq!(out.prompt_text, "/tmp/session-a|cancelled=true");
}

#[test]
fn auto_allow_names() {
    assert!(is_auto_allow("read_file"));
    assert!(is_auto_allow("list_dir"));
    assert!(is_auto_allow("grep"));
    assert!(!is_auto_allow("bash"));
    assert!(!is_auto_allow("write_file"));
    assert!(!is_auto_allow("search_replace"));
}

#[test]
fn resolve_path_absolute_and_relative() {
    let cwd = Path::new("/tmp/proj");
    assert_eq!(resolve_path(cwd, "src/a.rs"), PathBuf::from("/tmp/proj/src/a.rs"));
    assert_eq!(resolve_path(cwd, "/etc/passwd"), PathBuf::from("/etc/passwd"));
}

#[tokio::test]
async fn permission_bypass_and_set() {
    let p = AtomicPermission::deny_by_default();
    assert!(!p.bypass());
    assert_eq!(p.request("bash", "ls").await, PermissionDecision::Deny);
    p.set_bypass(true);
    assert!(p.bypass());
}
```

`PingTool` 与 `ContextProbeTool` 放在测试文件内。测试辅助上下文固定为：

```rust
fn test_ctx() -> ToolContext {
    ToolContext {
        cwd: PathBuf::from("."),
        cancel: CancellationToken::new(),
    }
}
```

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild-tools --test bridge
```

Expected: FAIL。

- [ ] **Step 3: 实现**

`Cargo.toml` 依赖：`async-trait`, `nanobuild-types`, `serde`, `serde_json`, `tokio`, `tokio-util`, `thiserror`。

`ToolAdapter::call`：`serde_json::from_value::<T::Args>(args)` 失败则返回错误 result；成功则 `tool.run`。

`ToolBridge::call`：查表，没有就 unknown tool；命中后把调用方传入的同一个 `ToolContext` 移交给 `ErasedTool::call`。不得丢掉 cwd，亦不得用新的 `CancellationToken` 替换 turn token。

`AtomicPermission`：`deny_by_default()` 的 `request` 在 `bypass()` 时仍可被调用方跳过；trait 自己的 `request` 在测试里直接 Deny。`allow_all()` 的 `request` 返回 Allow（给 `--bypass` 无头用，但 SessionActor 应先看 `bypass()`）。

`resolve_path`：`if Path::new(raw).is_absolute() { raw } else { cwd.join(raw) }`。`"."` / `""` 解析为 `cwd`。

- [ ] **Step 4: 跑测试确认通过**

```bash
cargo test -p nanobuild-tools --test bridge
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-tools
git commit -m "$(cat <<'EOF'
feat: add Tool adapter registry and PermissionHandle

EOF
)"
```

---

### Task 8: `read_file` / `list_dir` / `grep`

**Files:**
- Create: `crates/nanobuild-tools/src/implementations/{read_file,list_dir,grep}.rs`
- Modify: `crates/nanobuild-tools/src/implementations/mod.rs`
- Modify: `crates/nanobuild-tools/Cargo.toml`（`ignore`, `regex`）
- Create: `crates/nanobuild-tools/tests/readonly_tools.rs`

**Interfaces:**
- Consumes: `Tool`, `ToolContext`, `resolve_path`
- Produces: 三个 typed tool，参数名与 grok 对齐：

```rust
// read_file
pub struct ReadFileArgs {
    pub target_file: String,
    pub offset: Option<i64>, // 1-indexed；负数从末尾倒数
    pub limit: Option<usize>,
}
// 省略时最多 1000 行。输出每行 `N|...`，N 为 1-indexed 原文件行号。

// list_dir
pub struct ListDirArgs { pub target_directory: String }
// "." / "" = cwd；进程内 Walk + ignore；跳过 .git/ 与 gitignore；
// 先铺一层再 BFS；输出预算 10_000 字符；超限截断并在 prompt_text 注明 truncated。

// grep
pub struct GrepArgs {
    pub pattern: String,
    pub path: Option<String>,
    pub glob: Option<String>,
}
// path 省略 = cwd；ignore + Regex；最多 100 条；单行超过 400 字符截断；
// 注明 truncated；禁止 Command::new("rg") / bash。
```

- [ ] **Step 1: 写失败测试**

`tests/readonly_tools.rs` 用 `tempfile::tempdir`：

1. `read_file` 写 20 行，`offset=5, limit=3` → 行号 5,6,7。
2. `offset=-2` 且共 10 行 → 从第 9 行开始（末尾倒数 2 行起，1-indexed）。
3. 省略 offset/limit、文件 1200 行 → 恰好 1000 行。
4. `list_dir`：建 `src/a.rs`、`target/debug.o`、`.gitignore` 含 `target/`、以及 `.git/HEAD`。`list_dir(".")` 的 `prompt_text` 含 `src`，**不含** `debug.o`，也不把 `.git` 当普通目录展开。
5. `list_dir` 预算：生成足够深/宽的树，断言出现 `truncated`。
6. `grep`：在 cwd 搜 `Hello`，省略 path；命中 `src/a.rs`。
7. `grep` 造 120 个匹配文件/行，断言最多 100 条且 `prompt_text` 含 truncated。
8. 用 `std::os::unix::process::parent_id` 或更简单：在 `grep` 实现文件里 `rg`/`Command` 字符串搜索由本测试的注释约定；另加单元测试旁边的静态检查——实现文件不得出现 `Command::new`。测试里：

```rust
#[test]
fn grep_and_list_dir_sources_do_not_spawn_shell() {
    let grep = include_str!("../src/implementations/grep.rs");
    let list = include_str!("../src/implementations/list_dir.rs");
    assert!(!grep.contains("Command::new"));
    assert!(!list.contains("Command::new"));
    assert!(!grep.contains("std::process"));
    assert!(!list.contains("std::process"));
}
```

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild-tools --test readonly_tools
```

Expected: FAIL。

- [ ] **Step 3: 实现**

`read_file`：读全部行到 `Vec<String>`（大文件可按行 iterate）。`offset`：

```rust
let total = lines.len() as i64;
let start = match offset {
    None | Some(0) | Some(1) => 0usize,
    Some(n) if n > 0 => (n as usize).saturating_sub(1),
    Some(n) => {
        let from_end = n.unsigned_abs() as usize;
        total.saturating_sub(from_end as i64).max(0) as usize
    }
};
let limit = limit.unwrap_or(1000);
```

`list_dir`：用 `ignore::WalkBuilder::new(root).git_ignore(true).hidden(false).filter_entry(|e| e.file_name() != ".git")`。**不要**用默认深度优先当输出顺序：自己做 BFS——先读 `target_directory` 的直接子项（sorted），再按队列往下。每追加一行（`path` 相对 target，目录带 `/`）检查累计字符，超 10000 则停止并追加 `\n[truncated]`。

`grep`：`WalkBuilder` + `Regex::new(&pattern)`。`glob` 用 `ignore::overrides` 或手动 `globset`：为少依赖，可用 `ignore::overrides::OverrideBuilder` 加 `*.rs` 这类模式。命中格式 `{path}:{line_no}:{line}`。行长 `> 400` 截到 400 加 `…`。满 100 条后停止 walk，设 truncated。

三个 tool 的 `description` 必须各只有几行（合计进 system prompt 约 1k）。例如：

```text
read_file: Read a text file. offset is 1-indexed; negative counts from the end. Default 1000 lines.
list_dir: List a directory (BFS). Honors .gitignore. "." is cwd.
grep: Search file contents with a regex. Optional path and glob. Honors .gitignore. Max 100 hits.
```

- [ ] **Step 4: 跑测试确认通过**

```bash
cargo test -p nanobuild-tools --test readonly_tools --test bridge
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-tools
git commit -m "$(cat <<'EOF'
feat: add in-process read_file, list_dir, and grep tools

EOF
)"
```

---

### Task 9: `write_file` / `search_replace`

**Files:**
- Create: `crates/nanobuild-tools/src/implementations/{write_file,search_replace}.rs`
- Modify: `crates/nanobuild-tools/src/implementations/mod.rs`
- Modify: `crates/nanobuild-tools/Cargo.toml`（`similar`）
- Create: `crates/nanobuild-tools/tests/edit_tools.rs`

**Interfaces:**

```rust
pub struct WriteFileArgs { pub path: String, pub content: String }
// 创建父目录；ok 时 prompt_text 简短确认。
// summary 供权限：`"{path} ({n} lines)"`

pub struct SearchReplaceArgs {
    pub file_path: String,
    pub old_string: String,
    pub new_string: String,
    #[serde(default)]
    pub replace_all: bool,
}
// old_string 为空 → 错误，不改文件
// 未命中 → 错误，不改文件
// replace_all=false 且出现多次 → 错误，不改文件（避免误伤；与「空 old_string 非法」同一精神）
// 成功后 summary = `"{file_path}\n{unified_diff}"`，diff 用 similar::TextDiff unified，上下文 3 行
```

- [ ] **Step 1: 写失败测试**

```rust
#[tokio::test]
async fn write_file_creates_nested_path() { /* tmp/a/b.txt */ }

#[tokio::test]
async fn search_replace_hits_once() {
    // "hello world" -> "hello rust"
}

#[tokio::test]
async fn search_replace_replace_all() {
    // "a a a" old=a new=b → "b b b"
}

#[tokio::test]
async fn empty_old_string_does_not_change_file() {
    let before = std::fs::read_to_string(&path).unwrap();
    let out = tool.run(..., SearchReplaceArgs { old_string: "".into(), ... }).await;
    assert!(!out.ok);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
}

#[tokio::test]
async fn missing_old_string_does_not_change_file() { /* old_string = "zzz" */ }

#[tokio::test]
async fn summary_contains_unified_diff() {
    assert!(out.summary.contains("---"));
    assert!(out.summary.contains("+++"));
}
```

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild-tools --test edit_tools
```

Expected: FAIL。

- [ ] **Step 3: 实现**

`search_replace`：

```rust
if args.old_string.is_empty() {
    return ToolRunResult { ok: false, prompt_text: "old_string must not be empty; use write_file to replace the whole file".into(), summary: String::new() };
}
let src = fs::read_to_string(&path).await...;
let count = src.matches(&args.old_string).count();
if count == 0 { /* error, file unchanged */ }
if !args.replace_all && count > 1 {
    return error "old_string matched {count} times; pass replace_all=true or provide a larger unique string";
}
let new = if args.replace_all { src.replace(...) } else { src.replacen(..., 1) };
fs::write(&path, &new).await?;
let diff = similar::TextDiff::from_lines(&src, &new)
    .unified_diff()
    .context_radius(3)
    .header(&args.file_path, &args.file_path)
    .to_string();
```

- [ ] **Step 4: 跑测试确认通过**

```bash
cargo test -p nanobuild-tools --test edit_tools
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-tools
git commit -m "$(cat <<'EOF'
feat: add write_file and search_replace with empty-old_string guard

EOF
)"
```

---

### Task 10: `bash`（毫秒超时、进程组可杀、输出截断）

**Files:**
- Create: `crates/nanobuild-tools/src/implementations/bash.rs`
- Modify: `crates/nanobuild-tools/src/bridge.rs`（把 `BashRegistry` 从占位补成带 pgid 的实现）
- Create: `crates/nanobuild-tools/tests/bash.rs`

**Interfaces:**

```rust
pub struct BashArgs {
    pub command: String,
    pub timeout: Option<u64>,      // 毫秒；默认 120000；上限 300000
    pub description: Option<String>,
}
// 无 background。setsid 拉起。取消或 timeout 对进程组发 SIGTERM，200ms 后 SIGKILL。
// 输出截断 32 * 1024，保留头尾，prompt_text 注明 truncated。
// 非零退出：ok=false，prompt_text 仍含 stdout/stderr/exit。
// summary：`"{description}\n$ {command}"` 或只有 command。
// ToolBridge::kill_foreground_bash 不拿 call() 锁。
```

`BashRegistry`：`Arc<Mutex<Option<i32>>>` 存当前 child pgid；注册和清理都校验 pgid，避免旧进程完成时清掉新进程。`kill()` 不等待 `call()` 路由锁，直接对 `-pgid` 发信号。

- [ ] **Step 1: 写失败测试**

```rust
#[tokio::test]
async fn nonzero_exit_is_ok_false_but_captures_output() {
    // command: "echo hi; exit 3"
    assert!(!out.ok);
    assert!(out.prompt_text.contains("hi"));
    assert!(out.prompt_text.contains('3'));
}

#[tokio::test]
async fn timeout_kills_process() {
    let start = Instant::now();
    let out = run("sleep 30", Some(200)).await;
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(!out.ok);
    assert!(out.prompt_text.to_lowercase().contains("timeout"));
}

#[tokio::test]
async fn cancel_kills_process_group() {
    // command: "sleep 60"
    // spawn run() 与 100ms 后 ctx.cancel.cancel() / bridge.kill_foreground_bash()
    // 必须在 2s 内返回
}

#[tokio::test]
async fn truncates_large_output_head_and_tail() {
    // command: python/perl 打印 80KB 'x'；或 `python3 -c 'print("x"*80000)'`
    assert!(out.prompt_text.contains("truncated"));
    assert!(out.prompt_text.len() < 40_000);
}

#[tokio::test]
async fn drains_stdout_and_stderr_concurrently_without_pipe_deadlock() {
    // shell 同时向 stdout/stderr 各写 256KB；必须在 3s 内完成，而不是等到 timeout。
    // 断言结果含两个流的头尾标记和 truncated。
}

#[tokio::test]
async fn timeout_is_milliseconds_not_seconds() {
    // timeout=500 对 `sleep 0.2` 必须成功（若误把 500 当秒也会成功；
    // 用 timeout=50 对 `sleep 2`：若把 50 当秒会等 50 秒。断言 2s 内返回 timeout）
    let start = Instant::now();
    let out = run("sleep 2", Some(50)).await;
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(!out.ok);
}

#[test]
fn default_and_cap() {
    assert_eq!(clamp_timeout(None), 120_000);
    assert_eq!(clamp_timeout(Some(1_000)), 1_000);
    assert_eq!(clamp_timeout(Some(1_000_000)), 300_000);
}
```

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild-tools --test bash
```

Expected: FAIL。

- [ ] **Step 3: 实现**

```rust
pub fn clamp_timeout(ms: Option<u64>) -> u64 {
    ms.unwrap_or(120_000).clamp(1, 300_000)
}

pub fn truncate_head_tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let keep = max / 2;
    let head = crate::paths::floor_char_boundary(s, keep);
    let tail_start = crate::paths::ceil_char_boundary(s, s.len() - keep);
    format!("{}\n\n[truncated {} bytes]\n\n{}", &s[..head], s.len() - max, &s[tail_start..])
}
```

Unix `Command` 必须明确通过 shell 执行复合命令，并为整个 shell tree 建独立进程组：

```rust
use std::os::unix::process::CommandExt;
use std::process::Stdio;

let mut cmd = tokio::process::Command::new("/bin/sh");
cmd.arg("-lc")
    .arg(&args.command)
    .current_dir(&ctx.cwd)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .process_group(0)
    .kill_on_drop(true);
```

`Cargo.toml` 加 `libc = "0.2"`。`process_group(0)` 在本 MVP 的 macOS/Linux 范围内足以让 shell 成为新进程组 leader，避免不必要的 `unsafe pre_exec`。若实现者坚持 `setsid`，必须把 `pre_exec` 与 `libc::setsid` 放进带安全说明的显式 `unsafe` block，不能照抄一个无法编译的安全调用。

spawn 后立即 `take()` stdout/stderr，各启动一个异步 reader。reader 必须持续 drain 管道，同时用有界 head/tail collector 只保留预算内字节和总字节数；禁止先 `child.wait()` 再读取，也禁止无界 `read_to_end`。主 future 才执行 `tokio::select!`：

```rust
let stdout_task = tokio::spawn(read_capped(stdout, OUTPUT_BUDGET / 2));
let stderr_task = tokio::spawn(read_capped(stderr, OUTPUT_BUDGET / 2));
let termination = tokio::select! {
    status = child.wait() => Termination::Exited(status?),
    _ = tokio::time::sleep(timeout) => Termination::Timeout,
    _ = ctx.cancel.cancelled() => Termination::Cancelled,
};
```

Timeout/Cancelled：对进程组 SIGTERM，等待最多 200ms；仍未退出则 SIGKILL；随后对 `child.wait()` 再加有界 reap timeout。无论哪条路径，最后都等待两个 reader task，合并 stdout/stderr，再生成最多 32KB 的 head/tail `prompt_text`。外部 `kill_foreground_bash()` 使 child 退出，主 future 仍负责 reap 和 reader 收尾。

`ToolBridge` 增加 `bash: Arc<BashRegistry>`，`BashTool` 构造时注入。`call()` 用 registry 的方法，不要用 `Mutex<HashMap<...>>` 包住整个 `run()`。

- [ ] **Step 4: 跑测试确认通过**

```bash
cargo test -p nanobuild-tools
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-tools
git commit -m "$(cat <<'EOF'
feat: add bash tool with ms timeout and process-group cancel

EOF
)"
```

---

### Task 11: `nanobuild-chat` JSONL 追加 / 恢复 / 换 System

**Files:**
- Modify: `crates/nanobuild-chat/Cargo.toml`
- Create: `crates/nanobuild-chat/src/{lib,handle,actor,commands,persist,session_id}.rs`
- Create: `crates/nanobuild-chat/tests/persist.rs`

**Interfaces:**

```rust
pub fn cwd_hash(cwd: &Path) -> std::io::Result<String>;
// canonicalize → UTF-8 bytes → SHA-256 → 前 16 hex

pub fn sessions_dir(home: &Path, cwd: &Path) -> std::io::Result<PathBuf>;
// {home}/.nanobuild/sessions/{cwd_hash}/

pub fn create_session_file(dir: &Path) -> std::io::Result<(String, PathBuf)>;
// 循环：id = Uuid::now_v7()；OpenOptions::create_new(true)；已存在则重试
// 内部委托给可注入 id 生成器的 private helper，便于确定性测试碰撞分支

pub fn latest_session_path(dir: &Path) -> std::io::Result<Option<PathBuf>>;
// 按 mtime，同毫秒按文件名
// 内部先把 mtime 归一化为 Unix epoch 毫秒，再委托给 pure selector

fn select_latest(
    entries: impl IntoIterator<Item = (PathBuf, SystemTime)>,
) -> Option<PathBuf>; // private；供 session_id.rs unit tests

#[derive(Clone)]
pub struct ChatStateHandle { /* mpsc to actor */ }

#[derive(Debug, thiserror::Error)]
pub enum ChatError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("chat state actor closed")]
    ActorClosed,
    #[error("chat state persistence failed: {0}")]
    PersistenceFailed(String),
}

pub type ChatResult<T> = Result<T, ChatError>;

impl ChatStateHandle {
    pub async fn spawn(path: PathBuf, initial_system: String) -> ChatResult<Self>;
    pub async fn load(path: PathBuf, current_system: String) -> ChatResult<Self>;
    pub async fn push_user_message(&self, text: String) -> ChatResult<()>;
    pub async fn push_assistant(&self, item: AssistantItem) -> ChatResult<()>;
    pub async fn push_tool_result(&self, item: ToolResultItem) -> ChatResult<()>;
    pub async fn build_request(&self, tools: Vec<ToolSpec>, model: String) -> ChatResult<ConversationRequest>;
    pub async fn items(&self) -> ChatResult<Vec<ConversationItem>>;
    pub fn path(&self) -> PathBuf;
}

// load 规则：
// - 按行 serde JSON；最后半行（崩溃截断）丢弃
// - 用 current_system 替换历史第一条 System；若没有 System 则插到最前
// - assistant.tool_calls 缺对应 ToolResult：按缺失 id 顺序补
//   ToolResult { content: "interrupted" }
// - 每条成功追加后 write_all + flush
```

`spawn` 在返回 handle 前完成文件 open 和初始 `System` 的 write+flush；`load` 在返回前完成读取、修复以及 append handle 打开。`push_*` 必须在 JSONL flush 成功后才返回（测试能立刻读文件），oneshot 携带 `ChatResult<()>`，不能用不带状态的 ack。`build_request/items` 在 actor 已失败或 channel 关闭时也返回错误。

actor 第一次遇到 write/flush 错误后进入 failed 状态，保存错误文本；当前命令返回原始 `ChatError`，后续命令返回 `PersistenceFailed`，不得继续修改仅存在于内存的 history 并假装已持久化。测试用 private `spawn_with_writer` 注入实现 `AsyncWrite` 的确定性 failing writer，生产路径仍使用 Tokio file。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn cwd_hash_is_16_hex_of_canonical_sha256() { /* 手算或用 sha2 对照 */ }

#[tokio::test]
async fn appends_one_json_object_per_item_and_flushes() { /* 3 条 → 3 行 */ }

#[tokio::test]
async fn write_or_flush_failure_is_returned_to_caller() {
    // actor.rs unit test：spawn_with_writer 注入 FailAfterNWriter，允许初始 System，
    // 在下一次 write 或 flush 返回 io::Error。
    let err = chat.push_user_message("must fail".into()).await.unwrap_err();
    assert!(matches!(err, ChatError::Io(_) | ChatError::PersistenceFailed(_)));
    assert!(chat.build_request(vec![], "m".into()).await.is_err());
}

#[tokio::test]
async fn drops_truncated_last_line() {
    // 写合法行 + 半行 `{ "type": "user"`
}

#[tokio::test]
async fn replaces_first_system_on_load() {
    // 文件里 System("old")；load(..., "new")；items[0] == System("new")
}

#[tokio::test]
async fn fills_missing_tool_results_with_interrupted() {
    // Assistant 带 c1,c2；只有 c1 的 ToolResult → 补 c2 interrupted
}

#[tokio::test]
async fn consecutive_uuid_v7_sessions_use_distinct_paths() {
    let dir = tempdir();
    let (id1, p1) = create_session_file(dir.path()).unwrap();
    let (id2, p2) = create_session_file(dir.path()).unwrap();
    assert_ne!(id1, id2);
    assert_ne!(p1, p2);
    assert!(p1.exists() && p2.exists());
}

#[test]
fn forced_uuid_collision_retries_without_overwriting() {
    // 放在 session_id.rs 的 #[cfg(test)] unit tests，可调用 private helper。
    let dir = tempdir().unwrap();
    let collision = Uuid::now_v7();
    let fresh = loop {
        let id = Uuid::now_v7();
        if id != collision { break id; }
    };
    let old_path = dir.path().join(format!("{collision}.jsonl"));
    std::fs::write(&old_path, "sentinel").unwrap();
    let mut ids = VecDeque::from([collision, fresh]);

    let (created_id, created_path) =
        create_session_file_with(dir.path(), || ids.pop_front().unwrap()).unwrap();

    assert_eq!(created_id, fresh.to_string());
    assert_eq!(std::fs::read_to_string(old_path).unwrap(), "sentinel");
    assert!(created_path.exists());
}

#[test]
fn latest_session_uses_mtime_then_filename_at_millisecond_precision() {
    // 放在 session_id.rs 的 #[cfg(test)] unit tests，直接测 pure selector。
    let base = UNIX_EPOCH + Duration::from_millis(10_000);
    let older = PathBuf::from("z.jsonl");
    let newer = PathBuf::from("a.jsonl");
    assert_eq!(
        select_latest([(older, base), (newer.clone(), base + Duration::from_millis(1))]),
        Some(newer),
    );

    let a = PathBuf::from("a.jsonl");
    let b = PathBuf::from("b.jsonl");
    assert_eq!(
        select_latest([
            (a, base),
            (b.clone(), base + Duration::from_nanos(900_000)), // 仍在同一毫秒
        ]),
        Some(b),
    );
}

#[tokio::test]
async fn build_request_order_is_system_then_history() {
    // push user, assistant, tool；build_request 顺序不变
}
```

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild-chat
```

Expected: FAIL。

- [ ] **Step 3: 实现**

依赖：`nanobuild-types`, `tokio`, `serde_json`, `sha2`, `uuid`, `thiserror`。

`persist.rs` 读文件：`BufRead::read_line`，`from_str` 失败且是最后一行则跳过；中间坏行也跳过并 `tracing::warn`（MVP：中间坏行同样跳过，避免整个会话不可用）。文件 open/read 失败返回 `ChatError`。

补 `interrupted`：扫描 items，维护未关闭的 `tool_call_id` 集合；遇到 `ToolResult` 就移除；结束时对剩余 id 追加 `ToolResult`。

`commands.rs` 的每个命令都携带 typed oneshot，例如 `Push { item, reply: oneshot::Sender<ChatResult<()>> }`。actor 必须按“serialize → write_all → flush → 更新内存 items → reply Ok”的顺序提交；任何一步失败 reply Err，不能先更新内存。恢复时合成的 `interrupted` 结果在 `load` 返回前追加并 flush，避免下一次崩溃重复修复同一批 call。

`create_session_file` 使用 private helper 注入 UUID 来源；生产路径始终传 `Uuid::now_v7`：

```rust
pub fn create_session_file(dir: &Path) -> io::Result<(String, PathBuf)> {
    create_session_file_with(dir, Uuid::now_v7)
}

fn create_session_file_with(
    dir: &Path,
    mut next_id: impl FnMut() -> Uuid,
) -> io::Result<(String, PathBuf)> {
    loop {
        let id = next_id().to_string();
        let path = dir.join(format!("{id}.jsonl"));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok((id, path)),
            Err(e) if e.kind() == AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}
```

`latest_session_path` 把每个候选转换为 `(mtime_epoch_millis, file_name, path)` 后取字典序最大值。比较时必须先截断到毫秒；不要直接比较纳秒级 `SystemTime` 后才在完全相等时看文件名，否则不符合“同毫秒按文件名”的契约。pure selector 与文件系统枚举分开，使用显式的时间输入完成上述两个确定性测试。

- [ ] **Step 4: 跑测试确认通过**

```bash
cargo test -p nanobuild-chat
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-chat
git commit -m "$(cat <<'EOF'
feat: persist conversation items as JSONL and resume with new system

EOF
)"
```

---

### Task 12: `nanobuild-agent` prompt 与 `AGENTS.md`

**Files:**
- Modify: `crates/nanobuild-agent/Cargo.toml`
- Create: `crates/nanobuild-agent/src/{lib,config,builder,agent,prompt}.rs`
- Create: `crates/nanobuild-agent/tests/prompt.rs`

**Interfaces:**

```rust
pub enum PromptMode { Extend, Full }
pub enum PermissionMode { Default, BypassPermissions }

pub struct AgentDefinition {
    pub name: String,
    pub description: String,
    pub prompt_mode: PromptMode,
    pub permission_mode: PermissionMode,
    pub tools: Vec<String>,
    pub agents_md: bool,
    pub model: Option<String>,
}

impl AgentDefinition {
    pub fn builtin() -> Self; // name="nanobuild", Extend, 六个工具名, agents_md=true
}

pub struct Agent {
    pub definition: AgentDefinition,
    pub system_prompt: String,
    pub tools: Arc<ToolBridge>,
}

pub struct AgentBuilder {
    cwd: PathBuf,
    definition: AgentDefinition,
    tools: Option<Arc<ToolBridge>>,
}
impl AgentBuilder {
    pub fn new(cwd: PathBuf, definition: AgentDefinition) -> Self;
    pub fn tools(self, tools: Arc<ToolBridge>) -> Self;
    pub fn build(self) -> Agent; // 注入优先；未注入才 ToolBridge::mvp()
}

pub fn collect_agents_md(cwd: &Path) -> String;
// 只从 cwd 向上走到含 `.git` 的目录（没有 git 则只看 cwd）。
// 收集路径上的 AGENTS.md，按 根→叶 拼接。不读 Claude.md / .grok/rules / ~/.grok。

pub fn render_system_prompt(cwd: &Path, definition: &AgentDefinition, now: chrono::NaiveDate) -> String;
```

内置 prompt 正文（`prompt.rs` 常量，必须短）：

```text
You are nanobuild, a CLI coding assistant in a git checkout.
Use read_file, list_dir, and grep to explore. Use write_file to create or overwrite a file.
Use search_replace for surgical edits; never pass an empty old_string.
Use bash only when a real shell is required (timeout is milliseconds).
Prefer small, correct changes. Be concise.
```

然后追加：

```text
Working directory: {canonical cwd}
Date: {YYYY-MM-DD}

# AGENTS.md
{joined files, each prefixed by its path}
```

`PromptMode::Full` 只用调用方以后扩展；MVP `builtin` 是 `Extend`（即上面这段 + AGENTS.md）。`Full` 行为：不附加那段内置短文，但仍附加 cwd/date/AGENTS.md。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn builtin_tools_are_the_six_mvp_names() {
    assert_eq!(
        AgentDefinition::builtin().tools,
        vec!["read_file","list_dir","grep","write_file","search_replace","bash"]
    );
}

#[test]
fn six_tool_descriptions_stay_small() {
    let bridge = ToolBridge::mvp();
    assert_eq!(bridge.tool_definitions().len(), 6);
    let joined: String = bridge.tool_definitions().iter().map(|t| t.description.clone()).collect();
    assert!(joined.len() < 4000, "keep tool blurbs near 1k tokens");
}

#[test]
fn builder_preserves_injected_tool_bridge() {
    let custom = Arc::new(ToolBridge::new());
    let agent = AgentBuilder::new(cwd(), AgentDefinition::builtin())
        .tools(custom.clone())
        .build();
    assert!(Arc::ptr_eq(&agent.tools, &custom));
}

#[test]
fn agents_md_walks_to_git_root_root_to_leaf() {
    // tmp/root/.git + tmp/root/AGENTS.md ("root-rules")
    // tmp/root/pkg/AGENTS.md ("leaf-rules")
    // cwd = tmp/root/pkg
    let text = collect_agents_md(&pkg);
    let root_at = text.find("root-rules").unwrap();
    let leaf_at = text.find("leaf-rules").unwrap();
    assert!(root_at < leaf_at);
}

#[test]
fn agents_md_ignores_claude_md_and_home_grok() {
    // 同树放 Claude.md 与 .grok/rules/x.md，collect 结果不得包含它们的独特字符串
}

#[test]
fn no_git_reads_only_cwd_agents() {
    // 无 .git；cwd/AGENTS.md 读入；父目录 AGENTS.md 不读
}

#[test]
fn render_includes_cwd_and_date() {
    let s = render_system_prompt(cwd, &AgentDefinition::builtin(), NaiveDate::from_ymd_opt(2026,8,18).unwrap());
    assert!(s.contains("2026-08-18"));
    assert!(s.contains(cwd.to_str().unwrap()));
}
```

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild-agent
```

Expected: FAIL。

- [ ] **Step 3: 实现**

`collect_agents_md`：

```rust
let mut dirs = vec![cwd.to_path_buf()];
let mut cur = cwd.to_path_buf();
let mut found_git = cwd.join(".git").exists();
while let Some(parent) = cur.parent() {
    if found_git { break; }
    cur = parent.to_path_buf();
    dirs.push(cur.clone());
    if cur.join(".git").exists() {
        found_git = true;
        break;
    }
}
if !found_git {
    dirs.truncate(1); // 只有 cwd
} else {
    dirs.reverse(); // 根 → 叶
}
```

依赖：`nanobuild-tools`, `nanobuild-types`, `chrono`。

`AgentBuilder::new` 把 `tools` 初始化为 `None`；`.tools(...)` 写成 `Some`；`build` 使用 `self.tools.unwrap_or_else(|| Arc::new(ToolBridge::mvp()))`。因此生产默认得到六工具，测试/未来调用方的显式注入不会被覆盖。在 `crates/nanobuild-tools/src/bridge.rs` 加入：

```rust
impl ToolBridge {
    pub fn mvp() -> Self {
        let mut b = Self::new();
        b.register(crate::implementations::read_file::ReadFileTool);
        b.register(crate::implementations::list_dir::ListDirTool);
        b.register(crate::implementations::grep::GrepTool);
        b.register(crate::implementations::write_file::WriteFileTool);
        b.register(crate::implementations::search_replace::SearchReplaceTool);
        let bash = Arc::new(crate::implementations::bash::BashRegistry::new());
        b.bash = Some(bash.clone());
        b.register(crate::implementations::bash::BashTool { registry: bash });
        b
    }
}
```

六个工具的 `id()` 必须正好是 `read_file` / `list_dir` / `grep` / `write_file` / `search_replace` / `bash`。

- [ ] **Step 4: 跑测试确认通过**

```bash
cargo test -p nanobuild-agent
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-agent crates/nanobuild-tools
git commit -m "$(cat <<'EOF'
feat: render short system prompt and inject AGENTS.md

EOF
)"
```

---

### Task 13: SessionHandle、mailbox、RunningTurn、可靠 SessionEvent

**Files:**
- Modify: `crates/nanobuild-shell/Cargo.toml`（dev-dep：`nanobuild-sampler = { path = "../nanobuild-sampler", features = ["test-util"] }`，不要等到 Task 14 才加）
- Create: `crates/nanobuild-shell/src/lib.rs`
- Create: `crates/nanobuild-shell/src/host.rs`
- Create: `crates/nanobuild-shell/src/session/{mod,actor,handle,commands,events,turn,tool_calls,spawn}.rs`
- Create: `crates/nanobuild-shell/tests/subscribe.rs`

**Interfaces:**

```rust
pub enum SessionCommand {
    Prompt { prompt_id: String, text: String, respond_to: oneshot::Sender<TurnOutcome> },
    Cancel { respond_to: oneshot::Sender<()> },
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnOutcome {
    Completed { final_text: String },
    Cancelled,
    Empty,
    Error { message: String },
}

#[derive(Clone, Debug)]
pub enum SessionEvent {
    TextDelta { text: String },
    ReasoningDelta { text: String },
    ToolStarted { name: String, summary: String },
    ToolFinished { name: String, ok: bool },
    Error { message: String },
    TurnEnded { outcome: TurnOutcome },
}

pub struct SessionHandle { /* cmd_tx, subscribe OnceLock or AtomicBool + event_tx */ }
impl SessionHandle {
    pub fn send(&self, cmd: SessionCommand);
    pub fn subscribe(&self) -> Result<mpsc::UnboundedReceiver<SessionEvent>, SubscribeError>;
}

pub enum SubscribeError { AlreadySubscribed }

pub struct RunningTurn {
    pub prompt_id: String,
    pub prompt_reply: Option<oneshot::Sender<TurnOutcome>>,
    pub cancel: CancellationToken,
    pub supervisor_join: JoinHandle<()>,
    pub worker_abort: tokio::task::AbortHandle,
    pub cancel_acks: Vec<oneshot::Sender<()>>,
}

pub type SharedSamplerEvents = Arc<tokio::sync::Mutex<
    tokio::sync::broadcast::Receiver<SamplingEvent>,
>>;

#[derive(Clone)]
pub struct TurnCtx {
    pub sampler: SamplerHandle,
    pub sampler_events: SharedSamplerEvents,
    pub current_request_id: Arc<std::sync::Mutex<Option<String>>>,
    pub chat: ChatStateHandle,
    pub bridge: Arc<ToolBridge>,
    pub permission: Arc<dyn PermissionHandle>,
    pub cwd: PathBuf,
    pub model: String,
    pub events: mpsc::UnboundedSender<SessionEvent>,
}

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Chat(#[from] nanobuild_chat::ChatError),
    #[error("cannot resume session: {0}")]
    Resume(String),
}

pub use nanobuild_sampler::SamplerConfig; // 唯一类型，不要在 shell 再定义一份

impl AgentHost {
    pub async fn new_session(
        cwd: PathBuf,
        definition: AgentDefinition,
        sampler: SamplerConfig,
        permission: Arc<dyn PermissionHandle>,
        resume_path: Option<PathBuf>,
    ) -> Result<SessionHandle, HostError>;

    pub fn new_session_with_handles(
        cwd: PathBuf,
        definition: AgentDefinition,
        sampler: SamplerHandle,
        chat: ChatStateHandle,
        permission: Arc<dyn PermissionHandle>,
        model: String,
    ) -> SessionHandle; // 内部同样只建一次 ToolBridge（或接收调用方注入的 Arc）；禁止再 mvp() 一份给 TurnCtx
}
```

行为（本 task 先钉调度，turn 内部可以是 stub：收到 Prompt 立刻 `Completed { final_text: text }`，但必须走 RunningTurn 子任务，不能在 mailbox 里直接 await 长循环）：

- mailbox 只处理 `Prompt` / `Cancel` / `Shutdown` / 内部 `TurnFinished { prompt_id, outcome }`
- `Prompt` 时若已有 RunningTurn：本 MVP **没有队列**；立即 `Error { "a turn is already running" }` 回 oneshot，不覆盖旧 turn
- `Cancel`：无 RunningTurn → 立刻 ack；有 → `cancel.cancel()`，把 oneshot 推进 `cancel_acks`
- turn 包装：由唯一的 completion supervisor await 真正的 worker；worker 的 `JoinError`（panic / abort）转换为 `Error { "turn task exited: ..." }`，并且只发送一次 `TurnFinished`
- `TurnFinished`：清空 RunningTurn、`event_tx.send(TurnEnded)`、解析 `prompt_reply`、解析全部 `cancel_acks`
- `subscribe` 第二次 → `AlreadySubscribed`
- `definition.permission_mode == BypassPermissions` 时 `permission.set_bypass(true)`
- `new_session` 在返回前完成 cwd canonicalize、会话文件 create/load 与初始 System flush；失败返回 `HostError`
- **只构造一次** `ToolBridge`：`let tools = Arc::new(ToolBridge::mvp());` → `AgentBuilder::new(...).tools(tools.clone()).build()` → 同一 `Arc` 放进 `TurnCtx.bridge`。禁止再 `ToolBridge::mvp()` 一次
- `SamplerHandle::subscribe()` 在 session 构造时恰好调用一次，Receiver 放进 `Arc<tokio::sync::Mutex<_>>` 后传给所有 turn；turn 不再自行 subscribe
- `Shutdown` 或 mailbox 关闭时显式 cancel worker、abort worker 与 supervisor、等待 supervisor 结束并解析所有 oneshot；drop JoinHandle 不算取消

- [ ] **Step 1: 写失败测试**

```rust
#[tokio::test]
async fn subscribe_only_once() {
    let h = spawn_stub_session().await;
    assert!(h.subscribe().is_ok());
    assert!(matches!(h.subscribe(), Err(SubscribeError::AlreadySubscribed)));
}

#[tokio::test]
async fn prompt_returns_completed_and_emits_turn_ended() {
    let h = spawn_stub_session().await;
    let mut ev = h.subscribe().unwrap();
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Prompt { prompt_id: "p1".into(), text: "hi".into(), respond_to: tx });
    let outcome = rx.await.unwrap();
    assert_eq!(outcome, TurnOutcome::Completed { final_text: "hi".into() });
    // drain until TurnEnded
}

#[tokio::test]
async fn sequential_turns_reuse_the_single_sampler_subscription() {
    let (h, probe) = spawn_stub_session_with_probe().await;
    let _events = h.subscribe().unwrap(); // 这是 SessionEvent，不影响 sampler probe
    prompt_and_wait(&h, "p1", "one").await;
    prompt_and_wait(&h, "p2", "two").await;
    assert_eq!(probe.subscriptions.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancel_without_turn_acks_immediately() {
    let h = spawn_stub_session().await;
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Cancel { respond_to: tx });
    rx.await.unwrap();
}

#[tokio::test]
async fn turn_panic_becomes_error_outcome() {
    // 给 stub 一个特殊 prompt 文本 "__panic__" 让子任务 panic
    let h = spawn_stub_session().await;
    let mut events = h.subscribe().unwrap();
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "panic-1".into(),
        text: "__panic__".into(),
        respond_to: tx,
    });
    match timeout(Duration::from_secs(2), rx).await.unwrap().unwrap() {
        TurnOutcome::Error { message } => assert!(!message.is_empty()),
        other => panic!("{other:?}"),
    }
    let mut ended = 0;
    while let Ok(Some(ev)) = timeout(Duration::from_secs(1), events.recv()).await {
        if matches!(ev, SessionEvent::TurnEnded { .. }) {
            ended += 1;
        }
    }
    assert_eq!(ended, 1);
    let (tx2, rx2) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "after-panic".into(),
        text: "hi".into(),
        respond_to: tx2,
    });
    assert_eq!(
        timeout(Duration::from_secs(2), rx2).await.unwrap().unwrap(),
        TurnOutcome::Completed { final_text: "hi".into() }
    );
}

#[tokio::test]
async fn shutdown_aborts_running_worker_and_resolves_prompt() {
    let dropped = Arc::new(AtomicBool::new(false));
    let h = spawn_stub_session_with_drop_probe(dropped.clone()).await;
    let mut events = h.subscribe().unwrap();
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "hang-1".into(),
        text: "__hang__".into(),
        respond_to: tx,
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    h.send(SessionCommand::Shutdown);
    match timeout(Duration::from_secs(2), rx).await.unwrap().unwrap() {
        TurnOutcome::Error { message } => assert!(message.contains("shut down") || !message.is_empty()),
        other => panic!("{other:?}"),
    }
    assert!(dropped.load(Ordering::SeqCst));
    let mut ended = 0;
    while let Ok(Some(ev)) = timeout(Duration::from_millis(200), events.recv()).await {
        if matches!(ev, SessionEvent::TurnEnded { .. }) {
            ended += 1;
        }
    }
    assert_eq!(ended, 1);
}

#[tokio::test]
async fn new_session_reports_resume_open_error() {
    let missing = std::env::temp_dir().join("nanobuild-no-such-session.jsonl");
    let err = AgentHost::new_session(
        std::env::temp_dir(),
        AgentDefinition::builtin(),
        SamplerConfig {
            base_url: "https://example.invalid/v1".into(),
            api_key: "k".into(),
            model: "grok-4".into(),
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::Bearer,
        },
        Arc::new(AtomicPermission::deny_by_default()),
        Some(missing),
    )
    .await
    .expect_err("missing resume file must be HostError");
    assert!(matches!(err, HostError::Resume(_) | HostError::Chat(_) | HostError::Io(_)));
}
```

`spawn_stub_session` 放在 `tests/subscribe.rs`：先 `ChatStateHandle::spawn(tempfile, "sys").await.unwrap()`，再取 `let (sampler, probe) = scripted_handle(vec![])`，用 `AgentHost::new_session_with_handles` + `sampler` + `AtomicPermission::deny_by_default()`；需要时返回 probe 做订阅次数断言。

`spawn_stub_session_with_drop_probe(flag)`：把 `Arc<AtomicBool>` 放进 worker 局部 `DropProbe { flag }`，`__hang__` 分支在 `pending().await` 前持有它；abort/cancel 后 Drop 把 flag 置 true。

本 task 的 stub turn：**不要调 sampler**。`text == "__hang__"` 时 worker 注册 `DropProbe` 后 `pending().await`；`text == "__panic__"` 时 panic；其它文本 echo 为 `Completed { final_text: text }`。真实 loop 在 Task 14，且 **Task 14 必须先改这些测试再删 stub**，否则 subscribe 测试会挂起。

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild-shell --test subscribe
```

Expected: FAIL。

- [ ] **Step 3: 实现 mailbox + stub turn**

`session/actor.rs` 伪代码必须落实，不能在 mailbox 里 `.await process_conversation_turn()`：

```rust
loop {
    tokio::select! {
        cmd = mailbox.recv() => match cmd {
            None => {
                shutdown_running(&mut self.running, &self.turn_ctx, &events).await;
                break;
            },
            Some(SessionCommand::Prompt { prompt_id, text, respond_to }) => {
                if self.running.is_some() {
                    let _ = respond_to.send(TurnOutcome::Error {
                        message: "a turn is already running".into(),
                    });
                    continue;
                }
                let cancel = CancellationToken::new();
                let (supervisor_join, worker_abort) = spawn_turn_supervisor(
                    prompt_id.clone(),
                    text,
                    cancel.clone(),
                    finished_tx.clone(),
                    /* ctx: chat, sampler, bridge, permission, events */
                );
                self.running = Some(RunningTurn {
                    prompt_id,
                    prompt_reply: Some(respond_to),
                    cancel,
                    supervisor_join,
                    worker_abort,
                    cancel_acks: Vec::new(),
                });
            }
            Some(SessionCommand::Cancel { respond_to }) => {
                if let Some(run) = &mut self.running {
                    run.cancel.cancel();
                    run.cancel_acks.push(respond_to);
                } else {
                    let _ = respond_to.send(());
                }
            }
            Some(SessionCommand::Shutdown) => {
                shutdown_running(&mut self.running, &self.turn_ctx, &events).await;
                break;
            },
        },
        fin = finished_rx.recv() => {
            let Some(TurnFinished { prompt_id, outcome }) = fin else {
                shutdown_running(&mut self.running, &self.turn_ctx, &events).await;
                break;
            };
            if let Some(mut run) = self.running.take() {
                if run.prompt_id != prompt_id {
                    self.running = Some(run);
                    continue;
                }
                let _ = events.send(SessionEvent::TurnEnded { outcome: outcome.clone() });
                if let Some(reply) = run.prompt_reply.take() {
                    let _ = reply.send(outcome);
                }
                for ack in run.cancel_acks.drain(..) {
                    let _ = ack.send(());
                }
            }
        }
    }
}


// mailbox/finished channel 关闭都走同一个 shutdown_running；TurnCtx 提供
// sampler/current_request_id/bridge，确保 HTTP 与 bash 一并停止。
```

turn 的 worker 不直接给 actor 发完成消息；completion supervisor 是唯一终态生产者。它 await worker 的 `JoinHandle<TurnOutcome>`，把正常返回和 `JoinError` 统一转换为一次 `TurnFinished`。supervisor 自身再用 drop guard 兜底，避免其意外退出导致 Prompt/Cancel 悬挂：

```rust
struct FinishGuard {
    prompt_id: String,
    tx: mpsc::UnboundedSender<TurnFinished>,
    finished: bool,
}

impl FinishGuard {
    fn finish(mut self, outcome: TurnOutcome) {
        let _ = self.tx.send(TurnFinished {
            prompt_id: self.prompt_id.clone(),
            outcome,
        });
        self.finished = true;
    }
}

impl Drop for FinishGuard {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.tx.send(TurnFinished {
                prompt_id: self.prompt_id.clone(),
                outcome: TurnOutcome::Error {
                    message: "turn completion supervisor exited".into(),
                },
            });
        }
    }
}

fn spawn_turn_supervisor(...) -> (JoinHandle<()>, tokio::task::AbortHandle) {
    let worker = tokio::spawn(async move {
        if text == "__panic__" {
            panic!("test panic");
        }
        process_conversation_turn(...).await
    });
    let worker_abort = worker.abort_handle();
    let supervisor = tokio::spawn(async move {
        let guard = FinishGuard {
            prompt_id: prompt_id.clone(),
            tx: finished_tx,
            finished: false,
        };
        let outcome = match worker.await {
            Ok(outcome) => outcome,
            Err(error) => TurnOutcome::Error {
                message: format!("turn task exited: {error}"),
            },
        };
        guard.finish(outcome);
    });
    (supervisor, worker_abort)
}
```

actor 正常运行时**只**从 `finished_rx` 接受 turn 终态，不再同时观察 join 并自行合成第二个终态，否则 worker 正常完成与 join 之间会产生竞态。`supervisor_join` / `worker_abort` 只用于生命周期管理；正常 Cancel 走 token并等待 supervisor 发回完成。

Shutdown 是唯一例外：先 `cancel.cancel()`、cancel current request、杀 bash，再 `worker_abort.abort()`，随后 `supervisor_join.abort()` 并 await；最后由 `shutdown_running` 自己发送一个 `TurnEnded(Error("session shut down"))`、解析 Prompt reply 和所有 Cancel ack。因为 worker 已先 abort，不会因 supervisor JoinHandle 被 drop 而脱离运行。内部通道为 `mpsc::unbounded_channel::<TurnFinished>()`，退出时队列里的 guard fallback 可以丢弃，但不能再次解析 reply。

**不要**把 `process_conversation_turn().await` 写进 mailbox 循环。

`host.rs`：`new_session` canonicalize cwd、**一次** `let tools = Arc::new(ToolBridge::mvp())`、`AgentBuilder::new(cwd, definition).tools(tools.clone()).build()`、创建或 load ChatState（全部 `await?`）、`SamplerHandle::spawn`、立即且只一次 `sampler.subscribe()` 并包装为 `SharedSamplerEvents`、若 `BypassPermissions` 则 `set_bypass(true)`、`TurnCtx { bridge: tools, .. }`、最后 `session::spawn`。`Agent.tools` 与 `TurnCtx.bridge` 必须 `Arc::ptr_eq`。任何前置失败直接返回 `HostError`，不得启动半初始化 actor。

- [ ] **Step 4: 跑测试确认通过**

```bash
cargo test -p nanobuild-shell --test subscribe
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-shell
git commit -m "$(cat <<'EOF'
feat: add SessionActor mailbox with RunningTurn and one-shot subscribe

EOF
)"
```

---

### Task 14: Turn loop（文本、串行工具、N 继续、20 次上限、过滤旧 request）

**Files:**
- Modify: `crates/nanobuild-shell/src/session/{turn,tool_calls}.rs`
- Create: `crates/nanobuild-shell/tests/turn_loop.rs`
- Modify: `crates/nanobuild-shell/Cargo.toml`（dev-dep `nanobuild-sampler` feature `test-util`）

**Interfaces:**
- Consumes: `SamplerHandle`, `ChatStateHandle`, `ToolBridge`, `PermissionHandle`, `CancellationToken`
- Produces: `process_conversation_turn(...) -> TurnOutcome`
- 循环最多 `MAX_MODEL_SAMPLES = 20`
- `build_request` → 新 UUID `request_id` → `submit` → 只处理该 id 的事件
- 所有 ChatState `push_*` / `build_request` 都处理 `ChatError`；写入或 flush 失败时发 `SessionEvent::Error` 并结束为 `TurnOutcome::Error`
- `TextDelta` / `ReasoningDelta` 转 `SessionEvent`（reasoning **不**写入 ChatState）
- `Completed` 且无 tool_calls：若 `content` 空 → `Empty`，否则 `push_assistant` 后 `Completed { final_text }`
- `Completed` 且有 tool_calls：`push_assistant`（含原始 arguments），然后 `execute_tool_calls` 串行
- `execute_tool_calls`：
  1. `serde_json::from_str` 失败 → 错误 ToolResult，不执行
  2. `is_auto_allow(name) || permission.bypass()` → 不 `request`
  3. 否则 `select!` cancel vs `permission.request(name, summary)`
  4. `Allow` → 构造 `ToolContext { cwd: session_cwd.clone(), cancel: turn_cancel.clone() }` → `ToolStarted` → `ToolBridge::call(ctx, ...)` → `ToolFinished` → `push_tool_result`
  5. `Deny` → 不执行，写带原因的 ToolResult，**继续下一个 call**，整轮 loop **继续**
  6. `Cancelled` → 当前及后续补 `cancelled`，返回 `TurnOutcome::Cancelled`
- 第 20 次采样后若仍有 tool_calls：执行完再 `Error { "exceeded 20 model samples" }`，**不再** `submit`
- 采样 `Error::ContextOverflow` / `Auth` / 重试耗尽 → `TurnOutcome::Error`，对应 `SessionEvent::Error`
- 迟到的其它 `request_id` 事件忽略

- [ ] **Step 1: 先改写 `tests/subscribe.rs`，再写 turn_loop 失败测试**

**必须先做：** 删掉 Task 13 的 echo stub 之前，把 mailbox 测试改成依赖 **scripted sampler**，否则 `prompt_returns_completed_*` / `sequential_turns_*` 会对空脚本 `submit` 后挂起。

`tests/subscribe.rs` 改为：

```rust
fn completed_text(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(), // scripted_handle 填当前 request_id
        response: ConversationResponse { content: text.into(), tool_calls: vec![] },
    }])
}

async fn spawn_session(scripts: Vec<ScriptedResponse>) -> (SessionHandle, ScriptedProbe) {
    let chat = ChatStateHandle::spawn(tempfile_path(), "sys".into()).await.unwrap();
    let (sampler, probe) = scripted_handle(scripts);
    let h = AgentHost::new_session_with_handles(
        cwd(),
        AgentDefinition::builtin(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        "grok-4".into(),
    );
    (h, probe)
}

#[tokio::test]
async fn prompt_returns_completed_and_emits_turn_ended() {
    let (h, _) = spawn_session(vec![completed_text("hi")]).await;
    let mut ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "hi").await;
    assert_eq!(outcome, TurnOutcome::Completed { final_text: "hi".into() });
    assert!(matches!(
        timeout(Duration::from_secs(1), ev.recv()).await.unwrap(),
        Some(SessionEvent::TurnEnded { outcome: TurnOutcome::Completed { .. } })
    ));
}

#[tokio::test]
async fn sequential_turns_reuse_the_single_sampler_subscription() {
    let (h, probe) = spawn_session(vec![completed_text("one"), completed_text("two")]).await;
    let _events = h.subscribe().unwrap();
    assert_eq!(prompt_and_wait(&h, "p1", "ignored").await, TurnOutcome::Completed { final_text: "one".into() });
    assert_eq!(prompt_and_wait(&h, "p2", "ignored").await, TurnOutcome::Completed { final_text: "two".into() });
    assert_eq!(probe.subscriptions.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn shutdown_aborts_running_worker_and_resolves_prompt() {
    let (h, probe) = spawn_session(vec![ScriptedResponse::HangUntilCancel]).await;
    let mut events = h.subscribe().unwrap();
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Prompt { prompt_id: "hang-1".into(), text: "hi".into(), respond_to: tx });
    tokio::time::sleep(Duration::from_millis(30)).await;
    h.send(SessionCommand::Shutdown);
    match timeout(Duration::from_secs(2), rx).await.unwrap().unwrap() {
        TurnOutcome::Error { .. } | TurnOutcome::Cancelled => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(probe.active_requests.load(Ordering::SeqCst), 0);
    let mut ended = 0;
    while let Ok(Some(ev)) = timeout(Duration::from_millis(200), events.recv()).await {
        if matches!(ev, SessionEvent::TurnEnded { .. }) { ended += 1; }
    }
    assert_eq!(ended, 1);
}
```

`__panic__` 仍由 supervisor 在调用 `process_conversation_turn` **之前**拦截（保留 Task 13 的特殊文本）。`__hang__` 不再作为 turn stub 魔法字符串；shutdown 测试改走 `HangUntilCancel`。

改写时**保留**并改用 `spawn_session`：`subscribe_only_once`、`cancel_without_turn_acks_immediately`、`turn_panic_becomes_error_outcome`、`new_session_reports_resume_open_error`。不要只留下上面三个测试。`spawn_stub_session()` 可写成 `spawn_session(vec![]).await.0`（仅用于不 submit 的用例）。

然后在 `tests/turn_loop.rs` 写真 loop 测试。全部用 `scripted_handle` + 真 `ToolBridge`（至少 register 一个 `write_file` 和一个 `read_file`）+ tempfile cwd。

```rust
#[tokio::test]
async fn plain_text_returns_full_final_text() {
    // ScriptedResponse::Events([TextDelta("Hel"), TextDelta("lo"), Completed { content:"Hello" }])
    // subscribe 必须先于 Prompt
    // oneshot == Completed { "Hello" }
    // 事件含两个 TextDelta，且 TurnEnded 的 final_text == "Hello"
}

#[tokio::test]
async fn one_tool_then_final_text() {
    // 第一次 Completed: tool_calls=[read_file README]
    // 第二次 Completed: content="done"
}

#[tokio::test]
async fn illegal_json_arguments_do_not_panic_and_continue() {
    // tool_calls arguments = "not-json"；下一轮采样仍发生
}

#[tokio::test]
async fn deny_does_not_execute_but_loop_continues() {
    // write_file 到 tmp/x；ScriptedPermission 返回 Deny
    // 文件不存在；下一轮脚本返回文本 "refused"
    // outcome Completed { "refused" }
}

#[tokio::test]
async fn permission_cancelled_ends_turn_not_deny() {
    // request 返回 Cancelled
    // outcome Cancelled；文件未写
}

#[tokio::test]
async fn readonly_tools_skip_request() {
    // ScriptedPermission 记录 request() 调用
    // 脚本调用 list_dir / grep / read_file
    // requests 为空
}

#[tokio::test]
async fn twenty_first_sample_is_not_sent() {
    // 20 次 Completed 都带一个 read_file tool call
    // ScriptedSampler 记录 submit 次数
    // 次数 == 20；outcome Error 含 "20"
}

#[tokio::test]
async fn stale_request_id_is_ignored() {
    // 脚本先插入一个 request_id="old" 的 TextDelta("NO")，再发当前 id 的 TextDelta("YES") + Completed("YES")
    // UI 事件不得含 "NO"
}
```

`scripted_handle` 必须支持：发出的事件若 `request_id` 非空则保留（供 stale 测试）；空则填当前 id。通过返回的 `ScriptedProbe` 读取 submits/subscriptions/active_requests，禁止依赖拿不到的内部 `ScriptedSampler` 字段。

`ScriptedPermission`（写在 `nanobuild-tools/src/permission.rs` 的 `#[cfg(any(test, feature="test-util"))]` 或 shell 测试文件里）：

```rust
pub struct ScriptedPermission {
    pub bypass: AtomicBool,
    pub decisions: Mutex<VecDeque<PermissionDecision>>,
    pub seen: Mutex<Vec<(String, String)>>,
}
```

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild-shell --test turn_loop
```

Expected: FAIL（仍是 stub）。

- [ ] **Step 3: 实现 `turn.rs` + `tool_calls.rs`**

删掉 Task 13 的 echo stub 与 `__hang__` 分支。`process_conversation_turn` 成为唯一 turn 实现。supervisor 仍对 `"__panic__"` 先 panic（只为 subscribe 测试），其它 prompt 一律进真 loop。

`turn.rs` 核心：

```rust
pub const MAX_MODEL_SAMPLES: u32 = 20;

pub async fn process_conversation_turn(...) -> TurnOutcome {
    if let Err(error) = chat.push_user_message(user_text).await {
        return persistence_outcome(&events, error);
    }
    let mut samples = 0u32;
    loop {
        if samples >= MAX_MODEL_SAMPLES {
            return TurnOutcome::Error { message: "exceeded 20 model samples".into() };
        }
        samples += 1;
        let tools = bridge.tool_definitions();
        let req = match chat.build_request(tools, model.clone()).await {
            Ok(req) => req,
            Err(error) => return persistence_outcome(&events, error),
        };
        let request_id = uuid::Uuid::now_v7().to_string();
        let _current = CurrentRequestGuard::set(current_request_id.clone(), request_id.clone());
        if cancel.is_cancelled() {
            return TurnOutcome::Cancelled;
        }
        sampler.submit(request_id.clone(), req);
        let response = match drain_sample(..., &request_id).await {
            SampleOut::Response(r) => r,
            SampleOut::Outcome(o) => return o,
        };
        // drain_sample：SamplingError::Cancelled → TurnOutcome::Cancelled（不要收成 Error）
        drop(_current); // 采样已 terminal，后续工具阶段不再暴露旧 request id
        if response.tool_calls.is_empty() {
            if response.content.is_empty() {
                return TurnOutcome::Empty;
            }
            if let Err(error) = chat.push_assistant(AssistantItem { content: response.content.clone(), tool_calls: vec![] }).await {
                return persistence_outcome(&events, error);
            }
            return TurnOutcome::Completed { final_text: response.content };
        }
        if let Err(error) = chat.push_assistant(AssistantItem { content: response.content, tool_calls: response.tool_calls.clone() }).await {
            return persistence_outcome(&events, error);
        }
        match execute_tool_calls(...).await {
            ToolBatch::Continue => {
                if samples >= MAX_MODEL_SAMPLES {
                    return TurnOutcome::Error { message: "exceeded 20 model samples".into() };
                }
            }
            ToolBatch::Stop(outcome) => return outcome,
        }
    }
}
```

`drain_sample` 不调用 `sampler.subscribe()`。`AgentHost` 在 session 启动时订阅一次，把唯一 Receiver 包装成 `SharedSamplerEvents = Arc<tokio::sync::Mutex<_>>` 放入 `TurnCtx`。`drain_sample` 获取 owned Arc，再 `lock().await` 独占 receiver，整个等待满足 `tokio::spawn` 的 `'static` 要求且不会并发 recv。逐事件过滤 `request_id`；`Lagged` → Error。

等待事件时必须同时监听 turn cancel，并在 worker 内再发一次 cancel：

```rust
let mut rx = sampler_events.lock().await;
loop {
    tokio::select! {
        _ = cancel.cancelled() => {
            // submit 与这里的 cancel 由同一个 worker 顺序发送；即使 actor 的
            // best-effort cancel 早于 SamplerActor 注册，这一次也在 submit 之后。
            sampler.cancel(request_id);
            return SampleOut::Outcome(TurnOutcome::Cancelled);
        }
        event = rx.recv() => { /* Lagged/Closed/按 request_id 过滤 */ }
    }
}
```

`CurrentRequestGuard` 在 submit 前写入共享 id，并在每次 sample 的所有退出路径清空；写入后先检查一次已取消 token。`persistence_outcome` 同时发送 `SessionEvent::Error` 并返回 `TurnOutcome::Error`。`execute_tool_calls` 中每个 `push_tool_result` 同样使用 `?` 风格显式转成 `ToolBatch::Stop(Error)`，不能丢弃 flush 失败。

权限 `summary`：在 `request` 前由工具预计算——对 `write_file`/`search_replace`/`bash` 用 args 生成（行数 / unified diff / command）。只读工具不生成。可在 `nanobuild-tools` 加 `pub async fn preview_summary(ctx: &ToolContext, name: &str, args: &Value) -> String`：`search_replace` 必须使用 `ctx.cwd` 解析目标路径后读取原文件生成 diff，不能依赖进程 cwd。

- [ ] **Step 4: 跑测试确认通过**

```bash
cargo test -p nanobuild-shell --test turn_loop --test subscribe
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-shell crates/nanobuild-tools
git commit -m "$(cat <<'EOF'
feat: run serial tool loop with deny-continue and 20-sample cap

EOF
)"
```

---

### Task 15: HTTP/重试、权限、bash 等等待期间 Cancel，ack 在清理与 flush 之后

**Files:**
- Modify: `crates/nanobuild-shell/src/session/{actor,turn,tool_calls}.rs`
- Modify: `crates/nanobuild-tools/src/implementations/bash.rs`（确保 cancel token 生效）
- Create: `crates/nanobuild-shell/tests/cancel.rs`

**Interfaces:**
- `SessionCommand::Cancel` → `RunningTurn.cancel.cancel()` + best-effort `SamplerHandle.cancel(current_request_id)` + `ToolBridge::kill_foreground_bash()`
- turn 在 HTTP/SSE、retry/backoff、`permission.request`、bash `run` 四类等待处响应 cancel；worker 在 submit 后的 drain cancel 分支再次调用 `SamplerHandle.cancel(request_id)`
- 未跑的 tool call 补 `ToolResult { content: "cancelled" }`
- 已完成的结果保留
- **先** `push_tool_result` flush，**再** `TurnFinished(Cancelled)`，**最后** actor 解析 `cancel_acks`
- 无运行 turn 时 Cancel 立刻 ack

- [ ] **Step 1: 写失败测试**

```rust
#[tokio::test]
async fn cancel_during_http() {
    let (sampler, probe) = scripted_handle(vec![ScriptedResponse::HangUntilCancel]);
    // Prompt "hi"；50ms 后 Cancel
    // outcome Cancelled；cancel ack 在 outcome 之后或同时，但 ack.await 返回前 JSONL 已有 User
}

#[tokio::test]
async fn cancel_immediately_after_prompt_cannot_miss_sampler_submit() {
    for i in 0..20 {
        let (sampler, probe) = scripted_handle(vec![ScriptedResponse::HangUntilCancel]);
        let h = spawn_session_with_sampler(sampler).await;
        let _ev = h.subscribe().unwrap();
        let (ptx, prx) = oneshot::channel();
        h.send(SessionCommand::Prompt {
            prompt_id: format!("race-{i}"),
            text: "hi".into(),
            respond_to: ptx,
        });
        let (ctx, crx) = oneshot::channel();
        h.send(SessionCommand::Cancel { respond_to: ctx });
        let outcome = timeout(Duration::from_secs(2), prx).await.unwrap().unwrap();
        assert!(
            matches!(outcome, TurnOutcome::Cancelled | TurnOutcome::Error { .. }),
            "iter {i}: {outcome:?}"
        );
        timeout(Duration::from_secs(2), crx).await.unwrap().unwrap();
        assert_eq!(probe.active_requests.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn cancel_during_retry_backoff_completes_promptly() {
    let (sampler, probe) = scripted_handle(vec![ScriptedResponse::RetryThenHang {
        reason: "429".into(),
    }]);
    let (h, chat) = spawn_session_with_sampler_and_chat(sampler).await;
    let _ev = h.subscribe().unwrap();
    let (ptx, prx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: "retry-1".into(),
        text: "hi".into(),
        respond_to: ptx,
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    let started = Instant::now();
    let (ctx, crx) = oneshot::channel();
    h.send(SessionCommand::Cancel { respond_to: ctx });
    assert!(matches!(
        timeout(Duration::from_secs(2), prx).await.unwrap().unwrap(),
        TurnOutcome::Cancelled
    ));
    timeout(Duration::from_secs(2), crx).await.unwrap().unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(probe.active_requests.load(Ordering::SeqCst), 0);
    let _ = chat;
}

#[tokio::test]
async fn cancel_during_permission() {
    // ScriptedPermission::pending()：request() 等到外部 cancel 或 drop
    // 脚本 Completed 带 write_file
    // Prompt 后等 seen 非空，再 Cancel
    // 文件未创建；JSONL 含 cancelled ToolResult；ack 在文件出现该行之后
}

#[tokio::test]
async fn cancel_during_bash() {
    // bypass=true；脚本 Completed 带 bash sleep 30
    // 等 ToolStarted，再 Cancel
    // 2s 内 Cancelled；ack 后 JSONL 有 cancelled 或 bash 被中断的 result
}

#[tokio::test]
async fn remaining_calls_get_cancelled_results() {
    // 一轮两个 write_file；permission 对第一个返回 Cancelled
    // items 里两个 ToolResult 都含 cancelled
}
```

断言 ack 顺序：

```rust
let ack = cancel_rx.await;
let items = chat.items().await.unwrap();
assert!(items.iter().any(|i| matches!(i, ConversationItem::ToolResult(t) if t.content.contains("cancelled") || t.content.contains("interrupt"))));
```

先 await ack，再读文件——若实现先 ack 后写，本断言仍可能碰巧过。加强：`cancel_rx.await` 之后立刻 `std::fs::read_to_string(chat.path())`，必须已经能 parse 到对应 ToolResult 行。

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild-shell --test cancel
```

Expected: FAIL。

- [ ] **Step 3: 实现**

在 turn 里保存 `current_request_id: Option<String>`（`Arc<Mutex<...>>` 给 actor 读），由 `CurrentRequestGuard` 设置/清理。actor 收到 Cancel 做 best-effort 快速取消：

```rust
if let Some(run) = &mut self.running {
    run.cancel.cancel();
    if let Some(id) = current_request_id.lock().unwrap().clone() {
        sampler.cancel(&id);
    }
    bridge.kill_foreground_bash();
    run.cancel_acks.push(respond_to);
} else {
    let _ = respond_to.send(());
}
```

这不是唯一取消路径：worker 的 `drain_sample` cancel 分支必须在 `submit` 之后通过同一个 `SamplerHandle` sender 再发送一次 cancel，从而消除 actor Cancel 命令早于 sampler 注册 request 的竞态。

`ScriptedPermission::pending`：

```rust
impl ScriptedPermission {
    pub fn pending() -> Arc<Self> {
        Arc::new(Self {
            bypass: AtomicBool::new(false),
            decisions: Mutex::new(VecDeque::new()), // 空队列
            seen: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl PermissionHandle for ScriptedPermission {
    async fn request(&self, name: &str, summary: &str) -> PermissionDecision {
        self.seen.lock().unwrap().push((name.into(), summary.into()));
        if let Some(d) = self.decisions.lock().unwrap().pop_front() {
            return d;
        }
        // 空队列：挂起直到 turn 的 select! 因 cancel 把它 drop 掉
        std::future::pending::<()>().await;
        PermissionDecision::Cancelled
    }
    fn set_bypass(&self, on: bool) { self.bypass.store(on, Ordering::SeqCst); }
    fn bypass(&self) -> bool { self.bypass.load(Ordering::SeqCst) }
}
```

turn 侧必须：

```rust
let decision = tokio::select! {
    _ = cancel.cancelled() => PermissionDecision::Cancelled,
    d = permission.request(name, &summary) => d,
};
```

这样 Cancel 会 drop `pending().await`，返回 `Cancelled`，不会变成 `Deny`。补 cancelled ToolResult 的每次 `push_tool_result` 都必须检查 `ChatResult`；若 write/flush 失败，turn 返回 `Error("failed to persist cancellation: ...")`，actor 先解析 Prompt 为 Error，再解析所有 Cancel ack，绝不能把失败伪装成已持久化的 `Cancelled`。

`HangUntilCancel` 已在 Task 5 定义。

- [ ] **Step 4: 跑测试确认通过**

```bash
cargo test -p nanobuild-shell
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-shell crates/nanobuild-tools crates/nanobuild-sampler
git commit -m "$(cat <<'EOF'
feat: cancel in-flight HTTP, permission, and bash before ack

EOF
)"
```

---

### Task 16: CLI 配置、旗标、启动校验

**Files:**
- Modify: `crates/nanobuild/Cargo.toml`
- Create: `crates/nanobuild/src/lib.rs`（`pub async fn run(...) -> i32`）
- Create: `crates/nanobuild/src/{main,cli,config}.rs`
- Create: `crates/nanobuild/tests/cli_config.rs`

**Interfaces:**

```rust
#[derive(Parser)]
pub struct Cli {
    pub prompt: Option<String>,          // 位置参数，会话界面首条 或 与 -p 一起
    #[arg(long, short = 'p')]
    pub print: bool,                     // --print / -p
    #[arg(long)]
    pub bypass: bool,
    #[arg(long)]
    pub resume: bool,
    #[arg(long)]
    pub api: Option<String>,             // chat_completions|responses|messages
    #[arg(long = "base-url")]
    pub base_url: Option<String>,
    #[arg(long)]
    pub model: Option<String>,
}

pub struct AppConfig {
    pub api: ApiBackend,
    pub auth: AuthScheme,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

pub enum ConfigError {
    MissingApiKey,
    BadBaseUrl(String),
    BadApi(String),
}

pub fn load_config(cli: &Cli, env: &EnvSnapshot, file: Option<&str /* toml */>) -> Result<AppConfig, ConfigError>;
// 优先级：CLI > env NANOBUILD_* > toml > 默认
// 默认：api=ChatCompletions, base_url=https://api.x.ai/v1, model=grok-4
// api 无法识别 → BadApi
// base_url 不是 http:// 或 https:// → BadBaseUrl
// api_key 与 env 都空 → MissingApiKey

pub fn config_path(home: &Path) -> PathBuf; // ~/.nanobuild/config.toml
pub fn write_config_atomic(path: &Path, contents: &str, has_key: bool) -> std::io::Result<()>;
// has_key 时 unix 权限 0o600

pub enum ResumeError { NotFound }

/// `want == false` → `Ok(None)`。`want == true` 且 `latest` 为空 → `Err(NotFound)`。
pub fn resolve_resume_path(want: bool, latest: Option<PathBuf>) -> Result<Option<PathBuf>, ResumeError>;

pub struct LaunchPlan {
    pub print: bool,
    pub resume_path: Option<PathBuf>,
}

/// 两个入口共用：先算 resume，再按 print 分流。禁止 headless / session_ui 各自再解析。
pub fn launch_plan(cli: &Cli, latest: Option<PathBuf>) -> Result<LaunchPlan, ResumeError> {
    Ok(LaunchPlan {
        print: cli.print,
        resume_path: resolve_resume_path(cli.resume, latest)?,
    })
}
```

`main.rs` 本 task 只做到：parse → load → 缺 key/坏配置打印到 stderr 并以 2 退出。好配置且无 `-p` 先打印一行 stub 并以 0 退出亦可，但不要发网。完整 UI / headless 在 17–18。从一开始就抽出 `pub async fn run(cli, env, home) -> i32`，避免 Task 17 引入异步 session 构造时再改入口形状。

`run()` 在分流 `-p` / 会话界面 **之前** 只解析一次 resume：

```rust
let latest = if cli.resume {
    nanobuild_chat::latest_session_path(&nanobuild_chat::sessions_dir(&home, &cwd)?)?
} else {
    None
};
let plan = match launch_plan(&cli, latest) {
    Ok(p) => p,
    Err(ResumeError::NotFound) => {
        eprintln!("no session to continue in this directory");
        return 2;
    }
};
// plan.resume_path 同时传给 run_headless_entry / run_session_ui；plan.print 决定分流
```

Task 16 可先把 `resolve_resume_path` 测绿；`run()` 里真正调用 `latest_session_path` 可在 Task 17 接上 `nanobuild-chat` 依赖后补全，但两个入口不得各自再写一套。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn cli_parses_print_bypass_resume_api() {
    let c = Cli::try_parse_from(["nanobuild", "-p", "--bypass", "--resume", "--api", "messages", "hello"]).unwrap();
    assert!(c.print && c.bypass && c.resume);
    assert_eq!(c.api.as_deref(), Some("messages"));
    assert_eq!(c.prompt.as_deref(), Some("hello"));
}

#[test]
fn missing_key_is_config_error() {
    let err = load_config(&empty_cli(), &EnvSnapshot::default(), None).unwrap_err();
    assert!(matches!(err, ConfigError::MissingApiKey));
}

#[test]
fn env_overrides_file_and_cli_overrides_env() {
    let file = r#"
api = "responses"
base_url = "https://file.example/v1"
api_key = "file-key"
model = "file-model"
"#;
    let env = EnvSnapshot {
        api_key: Some("env-key".into()),
        base_url: Some("https://env.example/v1".into()),
        model: Some("env-model".into()),
    };
    let mut cli = empty_cli();
    cli.model = Some("cli-model".into());
    let cfg = load_config(&cli, &env, Some(file)).unwrap();
    assert_eq!(cfg.api, ApiBackend::Responses);
    assert_eq!(cfg.api_key, "env-key");
    assert_eq!(cfg.base_url, "https://env.example/v1");
    assert_eq!(cfg.model, "cli-model");
    assert_eq!(cfg.auth, AuthScheme::Bearer);
}

#[test]
fn messages_defaults_x_api_key() {
    let mut cli = empty_cli();
    cli.api = Some("messages".into());
    let cfg = load_config(&cli, &EnvSnapshot { api_key: Some("k".into()), ..Default::default() }, None).unwrap();
    assert_eq!(cfg.auth, AuthScheme::XApiKey);
}

#[test]
fn bad_api_and_bad_base_url() {
    let mut cli = empty_cli();
    cli.api = Some("nope".into());
    assert!(matches!(load_config(&cli, &key_env(), None), Err(ConfigError::BadApi(_))));
    cli = empty_cli();
    cli.base_url = Some("ftp://x".into());
    assert!(matches!(load_config(&cli, &key_env(), None), Err(ConfigError::BadBaseUrl(_))));
}

#[test]
fn write_config_with_key_is_0600() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    write_config_atomic(&path, "api_key = \"x\"\n", true).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
}

#[tokio::test]
async fn run_missing_key_exits_2() {
    assert_eq!(run_with(empty_cli(), EnvSnapshot::default(), tempfile_home()).await, 2);
}

#[test]
fn resolve_resume_path_none_when_flag_off() {
    assert_eq!(
        resolve_resume_path(false, Some(PathBuf::from("/tmp/a.jsonl"))).unwrap(),
        None
    );
}

#[test]
fn resolve_resume_path_errors_when_flag_on_and_missing() {
    assert!(matches!(
        resolve_resume_path(true, None),
        Err(ResumeError::NotFound)
    ));
}

#[test]
fn resolve_resume_path_returns_latest_when_flag_on() {
    let p = PathBuf::from("/tmp/a.jsonl");
    assert_eq!(resolve_resume_path(true, Some(p.clone())).unwrap(), Some(p));
}

#[test]
fn launch_plan_resume_without_print_still_sets_resume_path() {
    let mut cli = empty_cli();
    cli.resume = true;
    cli.print = false;
    let p = PathBuf::from("/tmp/sess.jsonl");
    let plan = launch_plan(&cli, Some(p.clone())).unwrap();
    assert!(!plan.print);
    assert_eq!(plan.resume_path, Some(p));
}

#[test]
fn launch_plan_resume_with_print_shares_same_resume_path() {
    let mut cli = empty_cli();
    cli.resume = true;
    cli.print = true;
    let p = PathBuf::from("/tmp/sess.jsonl");
    let plan = launch_plan(&cli, Some(p.clone())).unwrap();
    assert!(plan.print);
    assert_eq!(plan.resume_path, Some(p));
}
```

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild --test cli_config
```

Expected: FAIL。

- [ ] **Step 3: 实现**

`config.toml` 反序列化结构：

```rust
#[derive(Default, Deserialize)]
struct FileConfig {
    api: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    model: Option<String>,
}
```

缺文件不是错误。`run` 映射：`MissingApiKey`/`Bad*` → stderr 一段如何配置的说明（会话与 `-p` 相同）→ 2。

```rust
pub fn resolve_resume_path(want: bool, latest: Option<PathBuf>) -> Result<Option<PathBuf>, ResumeError> {
    match (want, latest) {
        (false, _) => Ok(None),
        (true, Some(path)) => Ok(Some(path)),
        (true, None) => Err(ResumeError::NotFound),
    }
}
```

`main`：

```rust
#[tokio::main]
async fn main() {
    let code = nanobuild::run(Cli::parse(), EnvSnapshot::from_env(), dirs::home_dir()).await;
    std::process::exit(code);
}
```

- [ ] **Step 4: 跑测试确认通过**

```bash
cargo test -p nanobuild --test cli_config
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild
git commit -m "$(cat <<'EOF'
feat: parse CLI flags and merge config with env overrides

EOF
)"
```

---

### Task 17: 无头 `-p`

**Files:**
- Create: `crates/nanobuild/src/headless.rs`
- Create: `crates/nanobuild/src/permission_headless.rs`
- Modify: `crates/nanobuild/src/main.rs` / `lib.rs`（把逻辑放到 `lib.rs` 以便测 `run`）
- Create: `crates/nanobuild/tests/headless.rs`

**Interfaces:**

```rust
pub struct HeadlessPermission { bypass: AtomicBool }
// request() 永远 Deny（bypass 时 SessionActor 不会调用 request）

pub async fn run_headless(
    handle: SessionHandle,
    prompt: String,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
    interrupt: CancellationToken, // run() 把 ctrl_c 接到这个 token；测试可手动 cancel
) -> i32;

pub fn merge_stdin_prompt(cli_prompt: Option<String>, stdin_is_tty: bool, stdin: &str) -> Result<String, String>;
// tty → 只用 cli_prompt（可空）
// 非 tty 且 stdin 非空 → 拼到 prompt 后（cli 在前，stdin 在后，中间换行）
// 检测明显二进制：含 NUL → Err
```

行为：

- `AgentHost::new_session(..., resume_path).await` 成功后 → **立刻且只一次** `subscribe()` → 在 `run_headless` 自身的异步协调循环中并发 drain（不把借用的 writer 移进 `tokio::spawn`）
- `new_session` 的 cwd/会话文件/load/初始 flush 错误打印 stderr 并退出 2；不能 unwrap 或进入半初始化 headless
- drain：`ToolStarted`/`ToolFinished`/`Error` 写 **stderr**；`TextDelta` **不**写 stdout
- 然后 `send(Prompt)`；同一协调循环并发等待 oneshot、drain 事件与 `interrupt`，不能先单独 await oneshot
- `interrupt` 被取消（`run()` 里 `tokio::signal::ctrl_c()`）：`send(SessionCommand::Cancel)`，继续 drain 直到 `TurnEnded` 且 Cancel ack 返回，再按 outcome 退出（`Cancelled` → 1）。禁止让 SIGINT 直接杀掉进程而不走 Cancel 清理
- `Completed { final_text }`：stdout **一次**写入 `final_text` + 换行，退出 0
- `Empty`：stdout 不写正文，退出 0
- `Cancelled` / `Error`：stderr 写 message，退出 1
- `--resume`：`latest_session_path` 传入 `resume_path`
- `--bypass`：`definition.permission_mode = BypassPermissions`
- 无头 Default：`write_file`/`bash` Deny；只读三件套放行（由 shell 保证）

- [ ] **Step 1: 写失败测试**

`tests/headless.rs` 用 `AgentHost::new_session_with_handles` + scripted sampler，不发真网。

```rust
#[tokio::test]
async fn stdout_is_exactly_final_text_not_concatenated_deltas() {
    // 脚本 TextDelta("Hel"), TextDelta("lo"), Completed("Hello world")  ← 注意 final 不是 delta 拼接
    let (code, stdout, stderr) = run_captured("hi").await;
    assert_eq!(code, 0);
    assert_eq!(stdout, "Hello world\n");
    assert!(!stdout.contains("Helo")); // 没有把 delta 拼进 stdout
}

#[tokio::test]
async fn empty_is_exit_0() {
    // Completed content "" 且无 tool → Empty
}

#[tokio::test]
async fn error_is_exit_1() {
    // SamplingError::Auth
}

#[tokio::test]
async fn session_creation_error_is_exit_2_without_sending_prompt() {
    // resume_path 不存在或 ChatState failing opener；断言 stderr 有原因、sampler submits == 0。
}

#[tokio::test]
async fn interrupt_sends_cancel_and_exits_1() {
    let (sampler, probe) = scripted_handle(vec![ScriptedResponse::HangUntilCancel]);
    let handle = AgentHost::new_session_with_handles(
        cwd(),
        AgentDefinition::builtin(),
        sampler,
        ChatStateHandle::spawn(tempfile_path(), "sys".into()).await.unwrap(),
        Arc::new(HeadlessPermission::new(false)),
        "grok-4".into(),
    );
    let interrupt = CancellationToken::new();
    let cancel_flag = interrupt.clone();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let run = run_headless(handle, "hi".into(), &mut stdout, &mut stderr, interrupt);
    tokio::pin!(run);
    tokio::time::sleep(Duration::from_millis(30)).await;
    cancel_flag.cancel();
    let code = timeout(Duration::from_secs(2), run).await.unwrap();
    assert_eq!(code, 1);
    assert_eq!(probe.active_requests.load(Ordering::SeqCst), 0);
    assert!(String::from_utf8_lossy(&stdout).is_empty());
}



#[tokio::test]
async fn default_denies_bash_and_write_allows_readonly() {
    // 第一轮 tool=write_file；permission 应 Deny；第二轮 list_dir；第三轮文本
    // cwd 里文件未被创建
}

#[test]
fn stdin_tty_is_not_read() {
    assert_eq!(merge_stdin_prompt(Some("p".into()), true, "FROMSTDIN").unwrap(), "p");
}

#[test]
fn stdin_pipe_appended() {
    assert_eq!(merge_stdin_prompt(Some("p".into()), false, "BODY").unwrap(), "p\nBODY");
}

#[test]
fn stdin_binary_rejected() {
    assert!(merge_stdin_prompt(None, false, "a\0b").is_err());
}
```

再加一个解析测试：无 `-p` 时 `Cli.print == false`（SessionUi 走 Task 18）。本 task `run()`：若 `cli.print` 则 headless。

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild --test headless
```

Expected: FAIL。

- [ ] **Step 3: 实现**

`permission_headless.rs`：`HeadlessPermission::new(bypass: bool)`，`bypass` 为真时跳过确认。

`headless.rs` 必须在同一个非 `'static` future 内并发等待 Prompt oneshot 与事件流。`stdout` / `stderr` 是调用方借用，禁止捕获进 `tokio::spawn`。循环只有在已经拿到 `TurnOutcome` 且看到对应 `TurnEnded`（或事件通道关闭）后才返回，确保 stderr 状态不会被后台任务截断：

```rust
let mut events = handle.subscribe().expect("subscribe once");
let (reply_tx, mut reply_rx) = oneshot::channel();
handle.send(SessionCommand::Prompt {
    prompt_id: Uuid::now_v7().to_string(),
    text: prompt,
    respond_to: reply_tx,
});

let mut outcome = None;
let mut saw_turn_end = false;
let mut cancel_ack = None::<oneshot::Receiver<()>>;
let mut sent_cancel = false;
while outcome.is_none() || !saw_turn_end || cancel_ack.is_some() {
    tokio::select! {
        _ = interrupt.cancelled(), if !sent_cancel => {
            let (tx, rx) = oneshot::channel();
            handle.send(SessionCommand::Cancel { respond_to: tx });
            cancel_ack = Some(rx);
            sent_cancel = true;
        }
        ack = async {
            match cancel_ack.as_mut() {
                Some(rx) => rx.await.ok(),
                None => None,
            }
        }, if cancel_ack.is_some() => {
            cancel_ack = None;
        }
        reply = &mut reply_rx, if outcome.is_none() => {
            outcome = Some(reply.unwrap_or_else(|_| TurnOutcome::Error {
                message: "session actor dropped prompt reply".into(),
            }));
        }
        event = events.recv(), if !saw_turn_end => match event {
            Some(SessionEvent::ToolStarted { name, summary }) => {
                let _ = writeln!(stderr, "{name}: {summary}");
            }
            Some(SessionEvent::ToolFinished { name, ok }) => {
                let _ = writeln!(stderr, "{name} {}", if ok { "ok" } else { "failed" });
            }
            Some(SessionEvent::Error { message }) => {
                let _ = writeln!(stderr, "{message}");
            }
            Some(SessionEvent::TurnEnded { .. }) | None => saw_turn_end = true,
            _ => {}
        }
    }
}

let outcome = outcome.expect("loop exits only with outcome");
// 这里再按 Completed / Empty / Cancelled / Error 写最终 stdout/stderr 和退出码。
```

`run()` 组装 `SamplerConfig` 时用 `cfg.base_url`（已含 `/v1` 则不再加）。先按 Task 16 算出 **一份** `resume_path`，再：

```rust
let interrupt = CancellationToken::new();
let sig = interrupt.clone();
tokio::spawn(async move {
    let _ = tokio::signal::ctrl_c().await;
    sig.cancel();
});
```

`run()` 必须先 `match AgentHost::new_session(..., resume_path).await`；`Err(HostError)` 写 stderr 并返回 2，只有 `Ok(handle)` 才调用 `run_headless(..., interrupt)`。测试用的 `new_session_with_handles` 接收已经成功构造的 ChatState，保持同步即可。

找不到 `--resume` 文件：stderr 说明后退出 2（视为坏状态，与缺 key 同类）。规格没写这一支：按 **退出码 2** 处理。

- [ ] **Step 4: 跑测试确认通过**

```bash
cargo test -p nanobuild --test headless --test cli_config
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild
git commit -m "$(cat <<'EOF'
feat: add headless -p mode that prints Completed.final_text

EOF
)"
```

---

### Task 18: 会话界面、斜杠命令、权限 y/N、turn 中不可发送

**Files:**
- Create: `crates/nanobuild/src/{session_ui,input,permission_ui}.rs`
- Modify: `crates/nanobuild/src/lib.rs`
- Create: `crates/nanobuild/tests/session_ui.rs`

**Interfaces:**

```rust
pub enum SlashCommand { Help, Exit, AlwaysApprove, Clear, Resume { id: Option<String> }, Unknown(String) }

pub fn parse_input(line: &str) -> ParsedInput {
    // 先 trim 右
    // 以 `/` 开头且无空格前缀 → Slash
    // 其它 → Prompt(text)
}

pub enum ParsedInput { Empty, Prompt(String), Slash(SlashCommand) }

pub struct InputPolicy { pub turn_running: bool }
impl InputPolicy {
    pub fn can_submit(&self) -> bool { !self.turn_running }
}

pub struct InteractivePermission { /* 见下 */ }

pub async fn run_session_ui(
    cwd: PathBuf,
    definition: AgentDefinition,
    sampler: SamplerConfig,
    permission: Arc<InteractivePermission>,
    resume_path: Option<PathBuf>,
    first_prompt: Option<String>,
    // 测试可注入 input_rx / 不启动 reedline
) -> i32;
```

`InteractivePermission`：

```rust
pub struct PermissionAsk {
    pub name: String,
    pub summary: String,
    pub reply: oneshot::Sender<PermissionDecision>,
}

pub struct InteractivePermission {
    bypass: AtomicBool,
    asks: mpsc::UnboundedSender<PermissionAsk>,
}
// request() 把 Ask 发给 UI；等待 oneshot
// oneshot 被 drop → Cancelled

pub enum InputEvent {
    Line(String),
    CtrlC,
    Eof,
    Error(String),
}
```

`InteractivePermission::pair()` 返回 `(Arc<InteractivePermission>, mpsc::UnboundedReceiver<PermissionAsk>)`。`request()` 必须由 turn 正常 poll；UI 端消费 `PermissionAsk` 后保存为 `active_ask`，后续输入只解释为 `y/N`，并通过其中的 oneshot 回复。

会话界面启动顺序（必须按此写 `run_session_ui`）：

1. `InteractivePermission::pair()`，保留 `Arc<InteractivePermission>` 与唯一的 `asks_rx`
2. `AgentHost::new_session(..., resume_path).await`，注入上一步的 permission；`resume_path` **必须**来自 `run()` 里那一次 `resolve_resume_path`（`nanobuild --resume` 与 `nanobuild --resume -p` 同一条路径）。失败打印原因并退出 2
3. **立刻且只一次** `subscribe()`
4. 用 `spawn_blocking` 启动唯一的 Reedline 输入生产者；它持有 Reedline，并把 `Signal::Success(line)` / `CtrlC` / `CtrlD` 转成 `InputEvent` 发给异步侧
5. 打印 `model` / `api` / `cwd` / `session id`（session id = JSONL 文件名 stem）。给 `SessionHandle` 加 `pub fn session_id(&self) -> String`、`pub fn cwd(&self) -> PathBuf`、`pub fn session_path(&self) -> PathBuf`（来自 `ChatStateHandle::path()`）
6. 若有首条位置参数，`send(Prompt)`
7. 进入**单一异步协调循环**，`tokio::select!` 同时消费 `SessionEvent`、`PermissionAsk`、`InputEvent` 和 Prompt 完成通知；所有 stdout 状态更新及 `turn_running` / `active_ask` 状态切换都在这里完成

禁止在 async 主循环里直接调用阻塞的 `reedline.read_line()`；否则 permission waiter 已经发出 `PermissionAsk` 时，UI 可能仍卡在另一个阻塞调用里而无法展示或回复。也不要让事件 drain task 和输入线程分别修改 `turn_running`，状态只归协调循环所有。

斜杠：

- `/help`：打印命令列表
- `/always-approve`：立刻 `permission.set_bypass(true)`，**不等** turn 结束
- `/resume [id]`：不带 id 时列出当前 cwd 的会话；带 id 时按完整 id 或唯一前缀切换，若 turn 在跑则先等待 Cancel ack
- `/clear`：若 turn 在跑，先 `Cancel` 并 **await ack**；再尝试 `new_session(...).await`（新 UUIDv7 文件，旧文件保留）。只有新 session 创建、初始 System flush、subscribe 全部成功后才 swap handle 并 Shutdown 旧 handle；失败则报告错误并继续使用旧 session
- `/exit`：若 turn 在跑，先 Cancel ack，再 `Shutdown`，退出 0
- turn 进行中 Enter 提交普通文本：拒绝，提示 `wait for the turn to finish or Ctrl-C`
- 多行：行尾 `\` → 去掉 `\` 后换行继续缓冲；`Shift+Enter` 能识别则同样换行，不能则当 Enter

Ctrl-C 状态（同一轮共享；`TurnEnded` 后重置）：

- 权限提问活动中：第一下把 `PermissionDecision::Cancelled` 送进 Ask.reply（**不是** Deny），并 `send(Cancel)`
- 非提问、turn 在跑：`send(Cancel)`
- 当前 Cancel ack 尚未返回时再按一下：立即 `std::process::exit(1)` 或从 `run` 返回 1

权限提问期间：输入区只接受 `y`/`Y` → Allow，`n`/`N`/空 → Deny。摘要已由 `request` 前打到滚动区（drain 也可打 `ToolStarted`；权限摘要必须在提问时打印 `summary`）。

不要用 ratatui 全屏，不要进 alt-screen。

- [ ] **Step 1: 写失败测试（纯逻辑，不测绘制）**

```rust
#[test]
fn parse_slash_commands() {
    assert!(matches!(parse_input("/help"), ParsedInput::Slash(SlashCommand::Help)));
    assert!(matches!(parse_input("/exit"), ParsedInput::Slash(SlashCommand::Exit)));
    assert!(matches!(parse_input("/always-approve"), ParsedInput::Slash(SlashCommand::AlwaysApprove)));
    assert!(matches!(parse_input("/resume"), ParsedInput::Slash(SlashCommand::Resume { id: None })));
    assert!(matches!(parse_input("/clear"), ParsedInput::Slash(SlashCommand::Clear)));
    assert!(matches!(parse_input(" /always-approve"), ParsedInput::Prompt(_))); // 前导空格不当命令
    assert!(matches!(parse_input("hello"), ParsedInput::Prompt(s) if s == "hello"));
}

#[test]
fn mid_turn_cannot_submit() {
    assert!(!InputPolicy { turn_running: true }.can_submit());
    assert!(InputPolicy { turn_running: false }.can_submit());
}

#[test]
fn backslash_continues_line() {
    assert_eq!(split_continuation("hello\\"), Some("hello".into()));
    assert_eq!(split_continuation("hello"), None);
}

#[tokio::test]
async fn always_approve_sets_bypass_immediately() {
    let (p, _asks) = InteractivePermission::pair();
    assert!(!p.bypass());
    p.set_bypass(true);
    assert!(p.bypass());
}

#[tokio::test]
async fn permission_ctrl_c_is_cancelled_not_deny() {
    let (p, mut asks) = InteractivePermission::pair();
    let request = tokio::spawn({
        let p = p.clone();
        async move { p.request("write_file", "diff").await }
    });
    let ask = asks.recv().await.unwrap();
    let _ = ask.reply.send(PermissionDecision::Cancelled);
    assert_eq!(request.await.unwrap(), PermissionDecision::Cancelled);
}

#[tokio::test]
async fn permission_ask_is_serviced_while_turn_is_running() {
    // scripted turn 发出 write_file；协调循环收到 PermissionAsk 后仍能消费 InputEvent::Line("n")
    // 断言 request 返回 Deny、文件未写、turn 后续继续并最终 Completed。
}

#[tokio::test]
async fn clear_and_exit_wait_for_cancel_ack() {
    // 不要用「ack 耗时 ≥80ms」：HangUntilCancel 会很快 ack，正确实现反而失败。
    // 用 oneshot 门闩：handle_clear 发出 Cancel 后，测试这边 50ms 才让 actor 完成清理并 ack。
    // 断言 handle_clear 的 future 在门闩打开之前不完成，打开之后才返回。
}

#[tokio::test]
async fn clear_creation_failure_keeps_old_session_alive() {
    // 注入下一次 create/load 失败；/clear 报错后旧 handle 仍能接收一个新 Prompt，
    // 且旧 handle 在失败前没有收到 Shutdown。
}

#[test]
fn resume_without_print_still_resolves_resume_path() {
    let latest = Some(PathBuf::from("/tmp/sess.jsonl"));
    assert_eq!(
        resolve_resume_path(true, latest.clone()).unwrap(),
        latest
    );
}

#[tokio::test]
async fn session_ui_new_session_receives_resume_path() {
    let dir = tempfile::tempdir().unwrap();
    let (id, path) = nanobuild_chat::create_session_file(dir.path()).unwrap();
    let chat = ChatStateHandle::spawn(path.clone(), "old-sys".into()).await.unwrap();
    chat.push_user_message("remember me".into()).await.unwrap();
    drop(chat);

    let h = AgentHost::new_session(
        dir.path().to_path_buf(),
        AgentDefinition::builtin(),
        test_sampler_config(),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(path),
    )
    .await
    .unwrap();
    assert_eq!(h.session_id(), id);
    let jsonl = std::fs::read_to_string(h.session_path()).unwrap();
    assert!(jsonl.contains("remember me"));
    assert!(!jsonl.lines().next().unwrap().contains("old-sys"));
}
```

`run_session_ui` 签名必须带 `resume_path: Option<PathBuf>`，由 `run()` 传入，禁止在 session_ui 内部再调一次 `latest_session_path`。

`handle_clear` / `handle_exit` 做成 `session_ui.rs` 里的 pub(crate) async fn，便于测。

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild --test session_ui
```

Expected: FAIL。

- [ ] **Step 3: 实现**

`input.rs`：`parse_input`、`split_continuation`、`InputPolicy`。

`permission_ui.rs`：`InteractivePermission`。

`session_ui.rs`：reedline `Reedline::create()` + 默认 Emacs 绑定。Reedline 只运行在 `spawn_blocking` 输入生产者中；异步协调循环持有 `events_rx`、`asks_rx`、`input_rx`、当前 Prompt reply 状态、`turn_running`、`active_ask` 和 Ctrl-C 状态。

协调规则：

- `PermissionAsk`：打印 `name + summary`，保存为 `active_ask`；此时 `InputEvent::Line` 只接受 `y/Y`、`n/N` 或空行，其它输入提示重试
- `InputEvent::Line` 且无 `active_ask`：走斜杠/多行/普通 Prompt 解析；`turn_running` 时普通 Prompt 只提示、不发送
- `InputEvent::CtrlC`：有 `active_ask` 时先回复 `Cancelled`，再发送 `SessionCommand::Cancel`；无 ask 但 turn 在跑时发送 Cancel；已经存在未完成 Cancel ack 时再按才强制退出
- `SessionEvent::TurnEnded`：清 `turn_running`、清本轮 Ctrl-C/Cancel 状态；不能让上一轮的一次 Ctrl-C 变成下一轮的“第二次”
- Prompt oneshot 只用于取得终态；UI 状态仍以 `TurnEnded` 收尾。协调循环不得因等待 Prompt oneshot 而停止消费 asks/events/input

`/clear` 重建 session：调用 `AgentHost::new_session(..., resume_path=None).await`。先完整构造并订阅新 handle，再原子替换协调循环持有的 handle/events，最后向旧 handle 发 `Shutdown`；任何构造错误都保留旧 handle。初次启动的 HostError 返回退出码 2。

启动打印：

```text
nanobuild  model=grok-4  api=chat_completions  cwd=/...  session=<uuid>
```

`SessionHandle` 增加字段（Task 13 可先不加，本 task 补）：`session_id: String`, `cwd: PathBuf`, `permission: Arc<dyn PermissionHandle>`。

- [ ] **Step 4: 跑全部测试**

```bash
cargo test --workspace
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild crates/nanobuild-shell
git commit -m "$(cat <<'EOF'
feat: add scrolling session UI with slash commands and y/N permissions

EOF
)"
```

---

## 规格对照（自检）

| 规格 | Task |
| --- | --- |
| §1 目标 / 非目标 | 16–18；§13 不做 |
| §2 决策表 | 全局约束 + 对应 task |
| §3 架构 / crate 依赖方向 | 1，13 |
| §4 AgentHost / SamplerConfig / 类型 | 1–7，13 |
| §4 六工具行为 | 8–10 |
| §4 ChatState | 11 |
| §4 Agent / AGENTS.md | 12 |
| §5 数据流 / N vs Ctrl-C | 14–15 |
| §6 三种 API | 2–4，5–6 |
| §7 权限、重试、JSONL、cwd-hash、UUIDv7 | 5，7，11，16–18 |
| §8 两种入口、subscribe 顺序、stdin、退出码、`--resume` 两入口共用 resume_path | 16–18 |
| 无头 SIGINT → Cancel ack | 17 |
| §9 配置 / 0600 / 校验 | 16 |
| §10 必测表 | 各 task 测试 |
| §11 完成标准 1–8 | 见下 |
| §12 实现顺序 | Task 顺序与之一致 |

§11 完成标准如何验收（实现结束后手动 / 已有测试）：

1. `-p` 只读探索：Task 17 Default Deny bash + Task 8 只读工具；真模型可 `ignored`，假 server 脚本覆盖
2. 会话里 `search_replace` 回 `y`：Task 9 + 18
3. 回 `N` 文件不变且模型再说话：Task 14 `deny_does_not_execute_but_loop_continues`
4. `--bypass` 不再提问：Task 16/17 Bypass
5. 三种 `--api` 文本+tool：Task 5–6 假 server
6. Ctrl-C / Cancel 覆盖 HTTP/SSE、retry/backoff、权限和 bash，且 submit 注册竞态不漏：Task 5 + 15 + 17 无头 interrupt + 18 会话 Ctrl-C
7. `--resume` 换 System + `/clear` 不覆盖：Task 11 + `run()` 共用 `resolve_resume_path` + 18 传入 `resume_path`
8. `cargo test --workspace`

## 占位符扫描

计划中无 TBD / TODO /「implement later」/「similar to Task N」作为实现步骤。Messages `max_tokens = 8192` 与「`--resume` 找不到文件退出 2」是规格未写死的实现默认，已在 Global Constraints / Task 16–17 标明。Task 14 必须先改写 `subscribe.rs` 再替换 echo stub。每个 session 只允许一份 `ToolBridge`。
