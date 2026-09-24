# nanobuild MVP 设计

> 日期：2026-08-18  
> 状态：待用户审阅  
> 仓库：新建独立仓库 `/Users/wjs/work/ossp/nanobuild`（不加入 grok-build workspace）  
> 后续对齐：bash 会话态 / 后台 / AcceptEdits / SystemReminder / compact / prompt 队列 / 流式输出见 `2026-08-19-session-ux-alignment-design.md`。下文已按落地行为修订过时硬约束，并不假装这些一开始就在 MVP 范围内。  
> 修订：斜杠 `/rewind` 不接受 `[N]`。见 `2026-09-24-rewind-picker-only-design.md`。

日常能用的轻量命令行编码助手。产品面跟 Pi 一样薄。实现层按 grok-build 的**对象职责和 turn loop**重写，不依赖 grok-build 的 crate。符号是简化后的 MVP 名（例如 `AgentHost`、`TextDelta`），不是 grok 源码的逐字拷贝。

## 1. 目标与非目标

### 目标

- 在真实 git 仓库里读代码、改文件、跑命令
- 终端输入 `nanobuild` 进入会话界面；`-p` 走无头
- 单一 OpenAI 兼容端点配置，同时支持 Chat Completions、Responses、Messages 三种请求形状
- 默认对写文件和 bash 确认；`--bypass` 跳过，兼容 `--always-approve` / `--yolo` 别名
- 实现层可读过 grok-build 的人对得上职责：`AgentDefinition` / `Agent` / `SessionActor` / `ToolBridge` / `SamplerHandle` / `ChatStateHandle`

### 非目标（第一版不做）

- ACP、MCP、子 Agent、workflow（全屏会话 TUI 见 `2026-08-23-session-tui-design.md`）
- skills / plugins / hooks / marketplace
- 会话分叉、workspace daemon、沙箱 / worktree
- OIDC、遥测、hosted tools
- thinking / reasoning 签名跨 backend 往返
- Windows 专项（先保证 macOS / Linux）

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 仓库位置 | 独立 repo，与 grok-build 并列 | grok-build 根 `Cargo.toml` 是生成物，crate 绑 proto / 遥测 / ACP，链进去无法保持轻量 |
| 实现策略 | 按 grok 骨架重写，不复用其 crate | 职责和循环对齐，符号简化，依赖面可控 |
| 产品裁剪 | 跟原版 Pi：7 工具、短 prompt、轻量会话 TUI | 日常够用；MCP / 子 Agent 不进 MVP。会话 UI 见 `2026-08-23-session-tui-design.md`。第七工具是自动放行的 `await_bash` |
| 只读探索 | `read_file` + `list_dir` + `grep` 一等工具，自动放行 | 无头 `-p` 不靠 bash 也能看仓库；否则 Default 会 Deny 掉 `ls`/`rg` |
| 权限 | `Default` / `AcceptEdits`（`--accept-edits` / `/accept-edits`：写/改自动过，bash 仍确认）/ `--bypass` → `BypassPermissions` | grok 还有 `Auto` / `DontAsk` / `Plan`，故意裁掉。确认输入 `y` 一次 / `a` 本会话这条 / `n` 拒绝 |
| 权限往返 | 只走 `PermissionHandle::request` → `Allow` / `Deny` / `Cancelled` | 普通 `Deny` 继续 turn；权限提问中的 Ctrl-C 必须是独立的 `Cancelled`，不能压成 `Deny`。不设 `PermissionRequest` 事件 |
| `/always-approve` | `PermissionHandle::set_bypass(true)` | 不重写已经构建好的 `AgentDefinition`；从下一个工具起生效 |
| 模型接入 | `base_url` + `api_key` + `model` + `api` | 一个端点配置；协议形状三选一 |
| 内部表示 | `ConversationItem` 与协议无关 | 与 grok 相同：session 不分支，转换关在 sampler |
| 会话 UI | 轻量全屏 TUI（ratatui）；`-p` 仍无头 | 原「原生滚动 + reedline」已被 `2026-08-23-session-tui-design.md` 取代。不复用 `xai-grok-pager-minimal` |
| 写文件 | 独立 `write_file`；`search_replace` 空 `old_string` 非法 | grok 用空串当整文件写，日常易误伤 |
| 同轮 tool call | **有意串行** | 降低文件竞态，更好测。grok 权限通过后并行 dispatch，这里不学 |
| 回 `n` vs Ctrl-C | `n` 只拒当前这次并继续 loop；Ctrl-C 结束整个 turn 并丢队列 | §11-3 要求模型看到 deny 的 tool result |
| 往返上限 | 默认不限次数；连续相同 tool call 8 次 nudge、16 次停；纯 `true` no-op 4 次停；可选 `--max-turns` | 对齐 grok-build。无头 Default 对需确认的工具回 Cancelled 结束 turn，不再 Deny 再采样 |
| 上下文超限 | 每个 Prompt 最多 compact 一次再采样；再超限才 `Error` | 不算 token，做不到「接近上限」。手动 `/compact` 同样可用 |
| 工具名 | `bash` / `write_file` 是产品选择 | grok 模型看到的是 `run_terminal_cmd`，没有独立 `write_file` |
| `bash` timeout | 模型参数是**毫秒**，默认 `120000`，上限 `300000` | grok schema 也是毫秒。按秒实现会被传来 `120000` 的模型挂死。`background` / `block_until_ms=0` 时省略或 0 表示无 deadline |
| bash 输出 | 截断约 32KB，保留头尾；前台按行或满 512 字节流式打印 | 历史仍截断。后台启动后的块继续以 `name=bash` 送事件；`await_bash` 不重放已流过的块 |
| `list_dir` / `grep` | 进程内实现；默认遵守 `.gitignore` | 不要再调 `bash`；否则 `list_dir(".")` 会把 `target/` 倒进上下文 |
| 重试 | 不重试 401/403；429 与 5xx / 断连只在尚未出现模型输出时退避 2～3 次 | 一旦出现 text / reasoning / tool-call delta 就不自动重试，避免重复文本和参数片段污染 |
| 事件 | `SessionHandle` + 单消费者可靠 `SessionEvent` 流 | UI / `-p` 不直连 sampler。事件走 `mpsc::UnboundedReceiver`，第一轮 `Prompt` 前恰好 `subscribe()` 一次；`Completed` oneshot 另带完整最终文本 |
| 持久化 | `ChatStateActor` 每条 item 追加 JSONL | `--resume` 按 mtime 取该 cwd 最新文件；加载后用当前 system 替换历史第一条 `System` |
| turn 中输入 | turn 进行中可排队下一条（FIFO，不 interject） | Ctrl-C 取消当前 turn 并丢队列。`/always-approve` `/accept-edits` 立刻拨开关；`/clear` `/exit` 先 `Cancel`，丢队列并杀后台 |
| 路径 | 相对路径相对 cwd；绝对路径原样；不拦 cwd 外 | 沙箱是非目标，实现时不要发明一层 |
| SessionActor | 普通 tokio task，turn 是独立子任务 | actor 邮箱循环不能内联等待整个 turn；它保存 `RunningTurn`，才能在采样、权限或 bash 阶段及时处理 `Cancel` |
| 多行输入 | 行尾 `\` 为主；`Shift+Enter` 尽力而为 | 很多终端分不出 Shift+Enter 和 Enter |

## 3. 架构

```text
nanobuild CLI
  ├─ 无 -p  → SessionUi（会话界面）
  └─ -p     → Headless
         两者只通过 SessionHandle
           · send(Prompt / Cancel / Shutdown)
           · subscribe() → mpsc::UnboundedReceiver<SessionEvent>
                                ↑ 第一轮 Prompt 前恰好取一次
         权限决策走注入的 PermissionHandle，不走 SessionEvent
              │
              ▼
         AgentHost::new_session          ← MVP 名；grok 对应物是 MvpAgent
              │
              ▼
         SessionActor                    ← 普通 tokio task，不必独立线程
           mailbox loop                  ← 始终可收 Cancel / Shutdown
             Prompt → spawn RunningTurn { cancel, join }
             Cancel → cancel token；清理完成后 ack
             TurnFinished → 解析 Prompt oneshot / Cancel ack
               process_conversation_turn ← stationarity / 可选 max_turns
                 ChatStateHandle::build_request
                 SamplerHandle::submit      ← 按 ApiBackend 出网
                 只接收当前 request_id 的 SamplingEvent
                 把 SamplingEvent 转成可靠 SessionEvent
                 execute_tool_calls
                   PermissionHandle::request ← Allow / Deny / Cancelled
                   ToolBridge::call
                 结果写回 ChatState（同时追加 JSONL），继续 loop
```

三个对象不能混（职责与 grok 相同，名字是 MVP 简化）：

| 对象 | 职责 | 生命周期 |
| --- | --- | --- |
| `AgentDefinition` | 名字、prompt、工具名单、`PermissionMode` | 构建前 |
| `Agent` | 渲染后的 system prompt + `Arc<ToolBridge>` | 会话级 |
| `SessionActor` | 收 prompt、采样、执行工具、发 `SessionEvent` | 一个会话一个 actor |

crate 与 grok-build 对应（职责对齐，不是 crate 级依赖）：

| nanobuild | 对齐 grok-build | 职责 |
| --- | --- | --- |
| `nanobuild` | `xai-grok-pager-bin` + `xai-grok-pager` 的 headless / `--minimal` 入口 | 二进制：会话界面、`-p`、`--bypass`。不对应 `xai-grok-pager-minimal` crate |
| `nanobuild-shell` | `xai-grok-shell` | `AgentHost`、`SessionActor`、turn loop |
| `nanobuild-agent` | `xai-grok-agent` | `AgentDefinition`、`AgentBuilder`、`Agent` |
| `nanobuild-tools` | `xai-grok-tools` + `xai-tool-runtime` + workspace `permission` 的薄切片 | `Tool` trait、`ToolBridge`、七个工具、`PermissionHandle` |
| `nanobuild-sampler` | `xai-grok-sampler` | `SamplerHandle` / `SamplerActor`、三条 SSE |
| `nanobuild-types` | `xai-grok-sampling-types` | `ConversationRequest`、`ConversationItem`、`ApiBackend` |
| `nanobuild-chat` | `xai-chat-state` | `ChatStateHandle` / `ChatStateActor`、JSONL 追加 |

依赖方向禁止反向：

```text
nanobuild → shell, agent, chat, sampler, tools, types
shell     → agent, chat, sampler, tools, types
agent     → tools, types
tools     → types
chat      → types
sampler   → types
```

`PermissionHandle` 的 trait 放在 `nanobuild-tools`，实现由 `nanobuild`（会话界面 / 无头）注入 `SessionActor`。`nanobuild` 依赖 `shell` 和 `tools`，不形成环。

## 4. 模块边界与关键类型

### 目录

```text
nanobuild/
  crates/
    nanobuild-types/src/
      conversation.rs
      conversation/{chat_completions,responses,messages}.rs
      types.rs                 # ApiBackend, AuthScheme
    nanobuild-sampler/src/
      handle.rs
      actor.rs
      client.rs
      config.rs
      events.rs
      stream/{chat_completions,responses,messages}.rs
    nanobuild-tools/src/
      tool.rs
      dispatch.rs
      bridge.rs
      permission.rs
      shell_state.rs
      tasks.rs
      implementations/{read_file,write_file,search_replace,bash,await_bash,list_dir,grep}.rs
    nanobuild-agent/src/
      config.rs
      builder.rs
      agent.rs
      prompt.rs
    nanobuild-chat/src/
      handle.rs
      actor.rs
      commands.rs
      persist.rs
      compact.rs
    nanobuild-shell/src/
      host.rs
      session/{actor,handle,commands,events,turn,tool_calls,spawn,compact}.rs
    nanobuild/src/
      main.rs
      cli.rs
      session_ui.rs
      headless.rs
```

### `AgentHost` / `SamplerConfig`

```rust
pub struct SamplerConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub api_backend: ApiBackend,
    pub auth_scheme: AuthScheme,
}

impl AgentHost {
    pub async fn new_session(
        cwd: PathBuf,
        definition: AgentDefinition,
        sampler: SamplerConfig,
        permission: Arc<dyn PermissionHandle>,
        resume_path: Option<PathBuf>,
    ) -> Result<SessionHandle, HostError>;
}
```

`resume_path` 为 `Some` 时加载该 JSONL，再用**当前**渲染的 system prompt 替换历史第一条 `System`（日期、cwd、`AGENTS.md` 可能已变），其余 item 原样。缺对应 `ToolResult` 的 `tool_calls` 补 `interrupted`。

会话创建是可失败边界：cwd canonicalize、会话目录/文件创建、JSONL 加载以及初始 `System` 的 write+flush 任一步失败，都返回 `HostError`，不能 panic 或先返回一个尚未就绪的 handle。`ChatStateHandle::spawn/load` 与所有会写 JSONL 的 `push_*` 都返回 `Result`；只有收到成功的 flush ack 后才可继续 turn 或解析 Cancel ack。持久化失败结束当前 turn 为 `TurnOutcome::Error`。

### `AgentDefinition`

```rust
pub struct AgentDefinition {
    pub name: String,
    pub description: String,
    pub prompt_mode: PromptMode,          // Extend | Full
    pub permission_mode: PermissionMode,  // Default | AcceptEdits | BypassPermissions
    pub tools: Vec<String>,               // 写死下面七个名字即可
    pub agents_md: bool,                  // 默认 true
    pub model: Option<String>,
}

pub enum PermissionMode {
    Default,
    AcceptEdits,
    BypassPermissions,
}
```

`Agent` 持有 `definition`、`system_prompt`、`Arc<ToolBridge>`。不做 hosted tools。stationarity nudge 与 compact 摘要走 `ConversationItem::SystemReminder`，不是 User。

`AgentBuilder` 的 tool bridge 是可注入的：显式 `.tools(Arc<ToolBridge>)` 必须原样保留；只有未注入时才构造 `ToolBridge::mvp()`。禁止提供一个表面可注入、实际在 `build()` 中被默认 registry 覆盖的接口。

内置定义 `nanobuild`：`prompt_mode = Extend`，工具为下列七个，`agents_md = true`。system prompt 保持 Pi 量级（七个工具描述合计约 1k token，每条描述必须几行以内），只追加工作目录、日期、以及 `AGENTS.md`。

`AGENTS.md` 比 grok 窄：只从 cwd 向上走到 git 根（没有 git 则只看 cwd），把路径上的 `AGENTS.md` 按根→叶顺序拼进 **system prompt**。不扫 `Claude.md`、`.grok/rules/`、`~/.grok/`，也不注入第一条 user 消息。

`--bypass` 只在 **spawn 前**把定义里的 `permission_mode` 设为 `BypassPermissions`。`--accept-edits` 在 spawn 前设为 `AcceptEdits`。会话中途的 `/always-approve` 只调用 `PermissionHandle::set_bypass(true)`；`/accept-edits` 调用 `set_accept_edits(true)`。

### `ConversationItem`

五种：`System` / `User` / `Assistant` / `ToolResult` / `SystemReminder`。不要 grok 的 `BackendToolCall`、`Reasoning`。`Assistant` 带 `content` 和 `tool_calls: Vec<ToolCall>`。`SystemReminder` 出网编成 user（外包 `<system-reminder>`），JSONL / resume 不当作用户原话。stationarity nudge 只存裸正文。

`ConversationRequest` MVP 最小字段：`items` + `tools` + `model`。不要 hosted tools、`json_schema`、`prompt_cache_key`。

历史里每条 assistant `tool_calls[].arguments` 必须是 **JSON 对象**。编码进 Chat Completions、Responses 或 Messages 前，语法非法以及合法的 `null` / 数组 / 字符串 / 数字都改成 `{}`，避免下一轮被 function schema 拒绝。执行期仍保留原始参数并写错误 `ToolResult`。

### `SessionCommand` / `SessionEvent` / `TurnOutcome`

```rust
pub enum SessionCommand {
    Prompt { prompt_id: String, text: String, respond_to: oneshot::Sender<TurnOutcome> },
    Cancel { respond_to: oneshot::Sender<()> },
    Compact { respond_to: oneshot::Sender<Result<bool, String>> },
    Shutdown,
}

#[derive(Clone)]
pub enum TurnOutcome {
    Completed { final_text: String }, // 正常结束；`-p` 以此输出完整最终文本
    Cancelled,   // Ctrl-C / Cancel
    Empty,       // 无文本也无 tool call
    Error { message: String }, // 采样失败（401 / 重试耗尽 / 上下文超限 400）
    StationarityEnded,         // 连续相同 tool call 触达 hard stop
    MaxTurnsReached { limit: u32 },
}

pub enum SessionEvent {
    TextDelta { text: String },
    ReasoningDelta { text: String },
    ToolStarted { name: String, summary: String },
    ToolFinished { name: String, ok: bool },
    ToolOutputDelta { name: String, text: String },
    Error { message: String },
    PromptQueued { prompt_id: String, preview: String },
    PromptQueueState { running_prompt_id: Option<String>, queued_count: usize },
    TurnEnded { prompt_id: String, outcome: TurnOutcome },
}

impl SessionHandle {
    pub fn send(&self, cmd: SessionCommand) { /* ... */ }
    // 每个 session 只能成功调用一次；第二次返回错误。
    pub fn subscribe(&self) -> Result<mpsc::UnboundedReceiver<SessionEvent>, SubscribeError> {
        /* ... */
    }
}
```

没有 `SessionEvent::PermissionRequest`。权限提问由 `PermissionHandle::request` 的实现自己往滚动区打摘要并收 `y` / `a` / `n`。

`Prompt` 的 oneshot 表示整轮结束；`Completed.final_text` 是该 turn 最后一次 assistant 响应的完整文本。`-p` 只以它生成最终 stdout，不靠拼接可能中断的 UI delta。流式文本和工具摘要走 `subscribe()`。前端不订阅 `SamplerHandle`。

`SessionEvent` 是主前端的可靠单消费者流，使用 `mpsc::UnboundedReceiver`，不允许静默丢 `TextDelta`。调用方必须在第一轮 `Prompt` 之前恰好 `subscribe()` 一次；MVP 不支持多个观察者。若以后需要遥测或旁路观察，再从 actor 单独 fan-out，不能把主 UI 改回会丢事件的 `broadcast`。

`SessionActor` 的邮箱循环不能直接 `.await process_conversation_turn()`。收到 `Prompt` 后，它启动一个独立、`Send` 的 turn 子任务，并保存：

```rust
pub struct RunningTurn {
    pub prompt_id: String,
    pub prompt_reply: oneshot::Sender<TurnOutcome>,
    pub cancel: CancellationToken,
    pub supervisor_join: JoinHandle<()>,
    pub worker_abort: tokio::task::AbortHandle,
    pub cancel_acks: Vec<oneshot::Sender<()>>,
}
```

turn 子任务通过内部 `TurnFinished { prompt_id, outcome }` 消息回到 actor。actor 在收到完成消息后清空 `RunningTurn`，通过 `prompt_reply` 解析原始 Prompt oneshot，发送可靠的 `TurnEnded`，并解析所有 `cancel_acks`。任务包装层还必须把 panic / 意外退出转换成 `TurnOutcome::Error` 的 `TurnFinished`，不能让 Prompt 或 Cancel 永久悬挂。

Sampler 的共享 `broadcast::Receiver` 在 session 启动时只创建一次，放入 session 级 `Arc<tokio::sync::Mutex<Receiver<SamplingEvent>>>`。独立 turn task 只通过这个拥有所有权且满足 `'static` 的对象接收事件；一次 `drain_sample` 独占 mutex guard，过滤目标 `request_id` 后再释放。禁止从 actor 栈借用 `&mut Receiver` 进 `tokio::spawn`，也禁止每轮重新订阅而跳过已排队事件。

`SamplerHandle::cancel` 按 `request_id` abort 当前 HTTP。收到 `SessionCommand::Cancel` 时，actor 立即触发 `RunningTurn.cancel` 并对当前 request id 做一次 best-effort cancel；turn 子任务在自己的 cancel 分支还必须再次调用 `sampler.cancel(request_id)`。worker 必须先记录 id、检查 token、再 `submit`，且 `submit` 与 worker 的兜底 `cancel` 使用同一个 sender 顺序发送，从而覆盖“Cancel 先于 SamplerActor 注册 request”的竞态。HTTP、SSE 读取和 retry/backoff sleep 都监听同一个 token。

turn 子任务随后杀当前 bash 进程组、给尚未执行的 tool call 补 `cancelled` 的 `ToolResult`，最终返回 `TurnOutcome::Cancelled`。`Cancel.respond_to` 只有在上述清理和持久化成功后才解析；持久化失败则 Prompt 以 `Error` 收尾后再解析 Cancel ack。无正在运行的 turn 时立刻解析。`/clear`、`/exit` 必须等待该 ack，不能在旧 turn 仍可能写 ChatState 时切文件或退出。

`Shutdown` 与 mailbox sender 被全部丢弃也是显式 teardown：若有 `RunningTurn`，先 cancel token、cancel sampler、杀 bash，再通过 `worker_abort` 终止 worker，最后 abort 并 await completion supervisor；不能只 drop 任一 `JoinHandle`，否则 Tokio task 会脱离并继续产生副作用。退出前必须解析或关闭所有 Prompt/Cancel oneshot。

单次 `Prompt` 默认不限采样次数。连续相同 tool call：8 次注入 `SystemReminder` nudge（裸正文，出网再包 `<system-reminder>`），16 次 `StationarityEnded`；单独一次 `bash` 且 command 为 `true`（忽略大小写与首尾空白）计为 no-op，连续 4 次即停。可选 `--max-turns N`（`N >= 1`）在第 N 次仍有 tool 批次后结束为 `MaxTurnsReached`。无头 Default 对需要确认的工具回 `Cancelled` 并结束 turn；交互里回 `n` 仍是否认并继续。turn 进行中再来的 `Prompt` 入队；`Cancel` / `/clear` / `/exit` / Shutdown 丢弃队列。

### `PermissionHandle`

```rust
pub enum PermissionGrant {
    Path { tool: String, path: String },
    Command { command: String },
}

pub enum PermissionDecision {
    Allow,
    Deny,
    Cancelled,
}

#[async_trait]
pub trait PermissionHandle: Send + Sync {
    async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision;
    fn set_bypass(&self, on: bool);
    fn bypass(&self) -> bool;
    fn set_accept_edits(&self, on: bool);
    fn accept_edits(&self) -> bool;
    fn grant(&self, grant: PermissionGrant);
    fn is_granted(&self, grant: &PermissionGrant) -> bool;
}
```

- `bypass() == true`（`--bypass` 或 `/always-approve`）时，`SessionActor` 不调用 `request`，直接执行。
- `accept_edits() == true` 时，`write_file` / `search_replace` 自动过，`bash` 仍 `request`。
- `read_file` / `list_dir` / `grep` / `await_bash` 永远不调用 `request`。
- 已 `is_granted` 的同一 grant 不再提问。
- 会话界面的 `request`：锁住发送，收 `y` / `a` / `n`；`y` → 一次 `Allow`，`a` → 先 `grant` 再 `Allow`，`n` → `Deny`，Ctrl-C 或 waiter 被取消 → `Cancelled`。
- 无头 `Default` 的 `request`：立刻 `Cancelled`，结束当前 turn。
- `/always-approve` 调用 `set_bypass(true)`，从**下一个**工具起不再提问。
- `/accept-edits` 调用 `set_accept_edits(true)`，立刻生效。

### `SamplerHandle` / `SamplingEvent`

`submit(request_id, ConversationRequest)` 为 fire-and-forget，事件走 sampler 的共享 channel，因此**每一个** `SamplingEvent` 都必须携带 `request_id`。MVP 最小形状：

```rust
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
```

`ToolCallDelta.arguments_delta` 是 JSON 片段，必须按 `tool_index` 累积，不能逐片解析。`Completed.response` 带本次 attempt 组装完成的文本和 tool calls。

`SessionActor` 只处理当前 `request_id` 的事件；已经取消、已经完成或属于旧请求的迟到事件全部忽略。它把当前请求的 `SamplingEvent` 转成可靠 `SessionEvent` 发给主前端。

自动重试遵循 `retry_only_before_output`：

- `StreamStarted` 本身不算模型输出；在首个模型输出前，429、5xx、连接失败、SSE 断开可按策略重试，并发送 `Retrying`。
- 一旦观察到任意 `TextDelta`、`ReasoningDelta` 或 `ToolCallDelta`，该请求不再自动重试；后续断线直接发送 `Error`。否则新 attempt 会把已经展示的文本或已累积的 tool arguments 重复一遍。
- 每个重试 attempt 必须重建自己的 response accumulator；不得沿用上一次的文本或 tool-call buffer。
- retry/backoff 的 sleep 必须 `select!` 同一个 request cancellation token；包括很长的 `Retry-After` 在内，Cancel 都要及时打断。

出网路径拼在 `base_url` 后（默认 `https://api.x.ai/v1`，不要再重复 `/v1`）：

| `ApiBackend` | 路径 | Auth |
| --- | --- | --- |
| `ChatCompletions` | `{base_url}/chat/completions` | `Authorization: Bearer` |
| `Responses` | `{base_url}/responses` | `Authorization: Bearer` |
| `Messages` | `{base_url}/messages` | `x-api-key` + `anthropic-version: 2023-06-01` |

### `Tool` / `ToolBridge`

`Tool` trait 对齐 `xai-tool-runtime` 的薄切片：`type Args` / `type Output`、`id()`、`description()`、`run(ctx, args)`。由于关联类型使 `Tool` 不能直接作为异构 `dyn Tool`，类型擦除必须是显式边界：

```rust
#[async_trait]
pub trait ErasedTool: Send + Sync {
    fn id(&self) -> &str;
    fn definition(&self) -> ToolDefinition;
    async fn call(&self, ctx: ToolContext, args: serde_json::Value) -> ToolRunResult;
}

pub struct ToolAdapter<T: Tool>(pub T); // 在这里反序列化 T::Args、调用 T::run

pub struct ToolBridge {
    tools: HashMap<String, Arc<dyn ErasedTool>>,
    // 另存可独立取消的 foreground bash handle；不受 call 路由锁约束。
}
```

七个 typed tool 都通过 `ToolAdapter<T>` 注册。`ToolBridge::tool_definitions()` 与 `ToolBridge::call(ctx, name, args_json, call_id)` 必须读取同一张 registry，避免“模型看得见但无法调用”或反向漂移。`ctx` 必须携带会话 cwd、当前 turn 的 cancellation token，以及可选的 `output` 通道（bash 流式输出）。未知名称和参数反序列化错误都返回错误 `ToolResult`，不 panic。

`ToolBridge` 必须能在不持有 `call()` 锁的情况下杀掉前台 bash（进程组）。`Cancel` / Ctrl-C 不能卡在正在执行的 `run()` 上。

`bash` 用 `setsid`（或等价物）拉起进程组；取消时对整个组发信号。

路径约定（文件工具共用）：相对路径相对**会话 cwd**；绝对路径原样使用；MVP 不拦 cwd 外写入或读取。`bash` 的 shell cwd 与会话 cwd 独立，跨调用保留。

### 七个工具

| 工具 | 模型看到的参数 | 权限 |
| --- | --- | --- |
| `read_file` | `target_file`, `offset`, `limit`（对齐 grok `ReadFileInput`） | 自动放行 |
| `list_dir` | `target_directory` | 自动放行 |
| `grep` | `pattern`, `path`（可选）, `glob`（可选） | 自动放行 |
| `write_file` | `path`, `content` | 确认（`AcceptEdits` 下自动过） |
| `search_replace` | `file_path`, `old_string`, `new_string`, `replace_all` | 确认（`AcceptEdits` 下自动过） |
| `bash` | `command`, `timeout`（毫秒）, `description`, `background`, `block_until_ms` | 确认 |
| `await_bash` | `task_id`, `timeout`（毫秒，默认 0 = 只快照） | 自动放行 |

参数名故意和 grok 一样不统一（`target_file` / `path` / `file_path` / `target_directory`），以贴训练数据。

`read_file` 对齐 grok：`offset` 从 1 起算；负数从末尾倒数；省略时最多读 1000 行。

`search_replace`：`old_string` 为空（或未匹配）都返回错误文本，**不改文件**。整文件写只走 `write_file`。

`list_dir`：

- 进程内实现，不调 `bash`
- 默认遵守 `.gitignore`（以及 `.git/`）
- 从 `target_directory` 做有预算的 BFS 递归（对齐 grok：先铺一层再往下扩），输出预算约 10KB 字符；超限截断并注明
- `"."` / `""` 视为 cwd

`grep`：

- 进程内实现（`ignore` + 正则，或内嵌 `rg` 库），**不要**再 spawn `bash`/`rg` 当实现
- `path` 省略则搜 cwd
- 默认遵守 `.gitignore`
- 最多返回约 100 条匹配；单行截断；`prompt_text` 注明是否截断

无头 Default 下 `-p "这个仓库是干什么的？"` 应靠 `read_file` / `list_dir` / `grep` 完成，不必 `--bypass`。

`bash`：每次仍是新 `/bin/sh -lc`；跨调用保留 cwd 与 `export -p`（过滤 `_` / `SHLVL` / `PPID` / `PWD` / `OLDPWD` / `PS1` / `PS2` / `NANOBUILD_*`）。`timeout` 单位毫秒；纯前台默认 `120000`、上限 `300000`。`background=true` 或 `block_until_ms=0` 立刻后台；`block_until_ms>0` 先等这么久，仍在跑则转后台并返回 `task_id`，原 timeout deadline 继续生效。输出截断约 32KB，保留头尾，并在 `prompt_text` 里注明已截断；前台按行或满 512 字节发 `ToolOutputDelta`。实现必须在等待 child/timeout/cancel 的同时并发读取 stdout 与 stderr，避免管道写满后父子进程互等；终止后必须 reap child 并等待两个 reader 收尾。Unix 进程组创建使用安全的 `process_group(0)`，或把 `pre_exec + setsid` 放在带安全说明的显式 `unsafe` 边界内。当前 turn 的 `Cancel` 只杀前台进程组；`/clear` `/exit` Shutdown 杀全部后台。

收到**上下文超限**的 400 时 compact 一次再采样；本 Prompt 只允许一次，再超限才 `Error`。MVP 不自行估算 token，也谈不上「接近上限」。手动 `/compact` 在 actor mailbox 内串行执行。

### `ChatStateHandle`

`spawn/load -> Result<ChatStateHandle, ChatError>`；`push_user_message`、`push_assistant`（grok 叫 `push_assistant_response`）、`push_tool_result` 均为 `Result<(), ChatError>`；`build_request(tools) -> Result<ConversationRequest, ChatError>`。

`build_request` 拼 system + history + tool specs，不按 token 预压缩。手动 `/compact` 与超限 compact 会 `replace_items`：保留第一条 `System` + 末尾 2 个完整 user turn，中间做成 `SystemReminder`。

持久化由 `ChatStateActor` 负责：每成功追加一条 `ConversationItem` 就往当前会话 JSONL 写一行并 flush，oneshot ack 携带 `Result`。半行（崩溃截断）恢复时丢弃。打开、写入、flush 或 actor channel 关闭都必须返回 `ChatError`，不得只记录日志后假装成功。

## 5. 数据流

```text
用户输入（会话界面或 -p）
  → 已 subscribe 的 SessionHandle.send(Prompt { text, respond_to })
  → SessionActor mailbox
       spawn RunningTurn（mailbox 继续收 Cancel / Shutdown）
         ChatState.push_user_message(User(text))?    ← write+flush 成功才继续
         process_conversation_turn:
           loop（stationarity / 可选 max_turns）:
             tools = ToolBridge.tool_definitions()
             req   = ChatState.build_request(tools)?
             request_id = 新 UUID
             SamplerHandle.submit(request_id, req)
             通过 session 唯一 SharedSamplerEvents 只收该 request_id → 转可靠 SessionEvent
             Completed:
               有 tool_calls → execute_tool_calls → Continue
               无 tool_calls → TurnOutcome::Completed { final_text }，跳出
         内部发送 TurnFinished
  → SessionActor 清 RunningTurn、发送 TurnEnded、解析 Prompt / Cancel oneshot
```

助手消息在 `Completed` 时一次性写入 ChatState。流式只更新 UI，不改历史。

同一轮多个 tool call **串行**（有意不并行）：

1. `ToolBridge.try_parse` — 非法 JSON 写错误 `ToolResult`，不执行
2. 自动过行：`is_auto_allow`（只读三工具 + `await_bash`）、`bypass()`、`accept_edits()` 且是写/改、或 `is_granted`。否则 `PermissionHandle.request(name, summary, grant)`
3. `Allow` → `ToolBridge.call(ToolContext { cwd, cancel, output }, ...)`；`Deny` → 不执行，写带原因的 `ToolResult`
4. `Cancelled` → 当前及未执行调用补 `cancelled`，结束 turn，不当成普通 deny
5. `ChatState.push_tool_result` 并确认 flush；失败则 turn 为 `Error`

`ToolLoop` 第一版只有 `Continue`（用户回 `n` 之后仍把结果喂回模型，再采样）。

权限与取消的结束方式：

| 动作 | 当前工具 | 同轮后续 tool call | turn |
| --- | --- | --- | --- |
| 回 `n` | `Deny`，写 tool result | 继续问 / 执行 | **继续** loop，模型再说话 → 最终 `Completed` |
| 回 `a` | `grant` 后 `Allow`，执行 | 同 grant 不再问 | **继续** |
| 权限提问中 Ctrl-C | `Cancelled`，补 cancelled tool result | 未跑的补 `cancelled` | **结束**，`Cancelled`；队列清空 |
| turn 中 Ctrl-C / `Cancel` | 杀当前前台 bash | 未跑的补 `cancelled` | **结束**，`Cancelled`；队列清空 |

`SessionCommand::Cancel` 通过 `RunningTurn.cancel` 触发以下清理：

1. `SamplerHandle.cancel(request_id)` abort HTTP
2. 杀当前 bash 进程组
3. 已完成的工具结果保留
4. 未跑的补 `cancelled` 的 `ToolResult`，保证 assistant `tool_calls` 与 result 成对
5. flush ChatState 后发送 `TurnFinished(Cancelled)`，最后解析 `Cancel.respond_to`

权限提问中的 Ctrl-C 返回 `PermissionDecision::Cancelled`（`request` 的 waiter 必须可取消），并结束当前 turn；绝不能转换为会继续 loop 的 `Deny`。再按一次 Ctrl-C 退出进程。与「先取消 turn、再退出」同一套计数，不打架。

## 6. 三种 API 形状

`SessionActor` 和 `ChatState` 只认 `ConversationItem` / `ConversationRequest` / `SamplingEvent`。协议差异关在 `nanobuild-types` 转换层和 `nanobuild-sampler` stream 层。

```rust
pub enum ApiBackend {
    ChatCompletions,  // 默认
    Responses,
    Messages,
}

pub enum AuthScheme {
    Bearer,   // Chat Completions / Responses
    XApiKey,  // Messages：x-api-key + anthropic-version: 2023-06-01
}
```

`AuthScheme` 放在 `nanobuild-types`（grok 放在 sampler config；MVP 集中放 types，避免 sampler 和 CLI 两套定义）。`api = "messages"` 且未指定 auth 时默认 `XApiKey`；另外两种默认 `Bearer`。

| 层 | 职责 |
| --- | --- |
| `client.rs` | 按 backend 发 HTTP（路径见 §4） |
| `stream/{chat_completions,responses,messages}.rs` | 各协议 SSE → `SamplingEvent` |
| `actor.rs` | 读 `api_backend`，选 client + stream |

编解码 MVP 必须跑通 **文本 + tool calling 往返**：

| 内部 | Chat Completions | Responses | Messages |
| --- | --- | --- | --- |
| `System` | `role: system` | `instructions` | 顶层 `system` |
| `User` | `role: user` | `message` | `role: user` |
| `SystemReminder` | `role: user`，外包 `<system-reminder>` | user `input_text` | user 文本消息 |
| `Assistant` + `tool_calls` | `tool_calls[]` | `function_call` items | `tool_use` blocks |
| `ToolResult` | `role: tool` | `function_call_output` | **收成 user 消息里的 `tool_result` blocks**，不是独立 role |

思考内容若出现在流里，走 `ReasoningDelta` → `SessionEvent::ReasoningDelta` 打到 UI，**不写回**下一轮 request。Messages 默认不带 `thinking`。

不做：hosted tools、thinking 签名往返、`prompt_cache_key`、json_schema。

## 7. 权限与错误

| 模式 | 来源 | 行为 |
| --- | --- | --- |
| `Default` | 默认 | `read_file` / `list_dir` / `grep` / `await_bash` 自动过；写/改/bash 走 `request` |
| `AcceptEdits` | `--accept-edits`（spawn 前改定义），或会话内 `/accept-edits` → `set_accept_edits(true)` | 写/改自动过，bash 仍确认 |
| `BypassPermissions` | `--bypass`（spawn 前改定义），或会话内 `/always-approve` → `set_bypass(true)` | 全部自动过 |

确认摘要（`request` 的 `summary`，会话界面同时打到滚动区）：

- `write_file`：路径 + 行数
- `search_replace`：路径 + unified diff
- `bash`：`command` + `description`

`PermissionHandle` 由前端注入 `SessionActor`：

- 会话界面：`request` 锁住发送，收 `y` / `a` / `n`
- 无头 `Default`：需确认的调用直接 `Cancelled`，补齐未执行调用的 tool result 后结束 turn，退出码为 1
- 无头 `BypassPermissions`：不调用 `request`

Deny 不执行工具。只读三工具与 `await_bash` 在两种入口、各权限档下都不提问。

`Ctrl-C`：权限提问中 = `PermissionDecision::Cancelled` 并结束 turn；否则发送 `SessionCommand::Cancel`。前端等待 Cancel ack 后才允许 `/clear` 切换 ChatState 或退出；再按一次可强制退出进程。

| 层 | 失败 | 处理 |
| --- | --- | --- |
| HTTP / SSE | 401 / 403 | 不重试。`TurnOutcome::Error`。会话界面打印；`-p` 退出码 1 |
| HTTP / SSE | 429 | 仅在尚无模型输出时最多重试 2 次，尊重 `Retry-After`，否则指数退避 |
| HTTP / SSE | 5xx、连接失败、SSE 断开 | 尚无模型输出时指数退避重试 2～3 次；已有任意 delta 时不重试，直接 `Error` |
| HTTP / SSE | 上下文超限 400 | 本 Prompt 尚未 compact 过则 compact 一次再采样；已 compact 过则 `Error` |
| HTTP / SSE | 其它 4xx | 不重试。`Error` |
| 空响应 | 无文本也无 tool call | `TurnOutcome::Empty` |
| 连续相同 tool call 16 次 / `true` no-op 4 次 | | `StationarityEnded` |
| `--max-turns` 用尽 | | `MaxTurnsReached` |
| 未知工具 / 参数非法 | parse 失败 | `ToolResult` 带错误，loop 继续 |
| 工具 I/O / 命令非零 | 业务失败 | 写进 `prompt_text`，不当成采样失败 |
| `search_replace` 未匹配或空 `old_string` | | 返回错误文本，不改文件 |
| 会话创建 / JSONL load / 初始 flush | I/O 或解析失败 | `HostError`；CLI 启动失败并退出码 2，不创建半初始化 session |
| turn 中 JSONL write / flush | 持久化失败 | `SessionEvent::Error` + `TurnOutcome::Error`；不能继续使用只更新了内存的 history |
| actor 挂了 | channel 关闭 | CLI 报错退出 |

JSONL 会话：`~/.nanobuild/sessions/<cwd-hash>/<session-id>.jsonl`。

- `cwd-hash`：会话 cwd 做 `canonicalize` 后的 UTF-8 字节的 SHA-256，取前 16 个 hex
- **session id**：UUIDv7；文件名去掉 `.jsonl` 即 session id（启动时打印的就是它）
- 新会话文件必须用 `create_new(true)` 创建；极小概率碰撞时重新生成 UUIDv7，禁止追加、覆盖或截断已有会话
- 每条 `ConversationItem` 一行，由 `ChatStateActor` 追加并 flush
- `--resume` 在该 cwd 目录下按 **mtime** 取最新文件；同毫秒则按文件名
- 加载后用当前渲染的 system 替换历史第一条 `System`
- `/clear` 先等待当前 turn 的 Cancel ack，再生成新 UUIDv7 并开新文件；旧 JSONL 保留。之后 `--resume` 命中新文件（mtime 更新）
- 恢复时跳过截断的最后半行；`assistant.tool_calls` 若缺对应 `ToolResult`，补一条 `interrupted` 再继续
- 第一版不做分支。`/compact` 与超限 compact 会 rewrite JSONL
- `Cancel` 必须 abort HTTP，并在清理、补齐 ToolResult、flush JSONL 后才 ack

## 8. 两种入口

```text
nanobuild                      → 会话界面
nanobuild "看一下这个仓库"      → 会话界面，并自动发出第一条消息
nanobuild -p "..."             → 无头，跑完退出
nanobuild --accept-edits       → 会话界面，写/改不确认，bash 仍确认
nanobuild --bypass             → 会话界面，本进程不确认
nanobuild --bypass -p "..."    → 无头且跳过确认
nanobuild --resume             → 会话界面，恢复该 cwd 最近 JSONL
nanobuild --resume -p "..."    → 无头，在最近 JSONL 上再跑一轮
```

### 会话界面（默认）

交互会话为全屏轻量 TUI（alt-screen / ratatui）。布局、事件合同、斜杠浮层和测试见 `2026-08-23-session-tui-design.md`。交互模式需要 TTY，否则退出码 2 并提示使用 `-p`。`-p` 仍无头。不复用 `xai-grok-pager-minimal`。

启动顺序：先确认 stdin **和** stdout 都是 TTY（测试注入输入则跳过）→ 创建 `InteractivePermission` pair → `new_session().await` → **立刻且只调用一次 `subscribe()`** → `GetItems` 回放历史 → 进入 TUI → 若有首条消息再 `Prompt` → 进入单一异步协调循环。缺 TTY 时不要 `new_session`（避免空 JSONL），stderr 提示 `nanobuild interactive UI requires a TTY; use -p`，退出码 2。不维护第二套行式交互 UI。协调循环同时消费 `SessionEvent`、权限请求、输入事件和 Prompt 完成通知；不再启动另一个事件 drain task，也不让多个任务分别修改 UI 状态。

第一版：

- 多轮对话，流式助手文本（`SessionEvent::TextDelta`）
- 工具一行摘要；`search_replace` 确认前打 unified diff
- 权限提问由 `PermissionHandle::request` 打到滚动区并收 `y` / `a` / `n`；提问期间输入区只收这些键
- 多行：行尾 `\` 换行并继续编辑；不专项 `Shift+Enter`
- `Enter` 发送；**turn 进行中再提交则入队**（footer `queued N`，不再为 `PromptQueued` 打一行），不 interject 当前采样。Ctrl-C 取消当前 turn 并丢队列
- 斜杠命令：`/help` `/exit` `/always-approve` `/accept-edits` `/resume [id]` `/clear` `/compact` `/rewind`
- `/always-approve`：立刻 `set_bypass(true)`，turn 中也生效（下一个工具起）
- `/accept-edits`：立刻 `set_accept_edits(true)`
- `/compact`：仅 idle（无 running turn 且队列为空）时在 actor 内串行摘要；成功 System `compacted`，无事可压 System `nothing to compact`
- `/clear`、`/exit`：若 turn 进行中，先 `Cancel` 并等待 ack，丢队列并杀后台，再开新文件或退出
- `/clear` 开新会话文件，旧 JSONL 保留
- `/always-approve` 不改磁盘上的定义、不改 config.toml

会话界面 = `SessionHandle.send` + `subscribe()` + 注入的 `PermissionHandle`。

### 无头（`-p`）

对齐 grok `-p` / Pi `--print`：一条 prompt，跑完 turn loop，以 `TurnOutcome::Completed.final_text` 把完整最终助手文本一次性写到 stdout 后退出。Headless 也必须在 Prompt 前 `subscribe()` 并并发 drain 事件，防止无界队列积压；默认纯文本模式不把 `TextDelta` 写到 stdout，避免最后再写 `final_text` 时重复。必要的工具状态、错误摘要和 `ToolOutputDelta` 写 stderr，不写 stdout。

stdin **不是 TTY** 且有数据时，把内容拼进 prompt。stdin 是 TTY 时不读，避免把交互终端当管道。不把明显二进制拼进 prompt。

退出码：`Completed { .. }` / `Empty` → 0（含工具被 Deny 但 turn 正常收尾）；`Cancelled` / `Error { .. }` → 1。缺 key / 坏配置仍为 2。

第一版只出纯文本，不加 `--output json`。

两套入口共用权限、三种 API、`--resume`。

## 9. 配置

`~/.nanobuild/config.toml`。若写入 `api_key`，文件权限应为 `0600`。环境变量覆盖文件：`NANOBUILD_API_KEY`、`NANOBUILD_BASE_URL`、`NANOBUILD_MODEL`。优先级：CLI 旗标 > 环境变量 > 配置文件 > 内置默认。

```toml
api = "chat_completions"   # chat_completions | responses | messages
base_url = "https://api.x.ai/v1"
api_key = "..."
model = "grok-4"
```

CLI：`--api`、`--base-url`、`--model`、`--accept-edits`、`--bypass`（别名 `--yolo` / `--always-approve`）、`--max-turns`、`-p` / `--print`、`--resume`。

启动校验：

- 配置文件不存在：用内置默认，不自动创建（第一次成功跑或用户显式写文件再落盘，实现自定；缺文件本身不是错误）
- `api_key` 与 `NANOBUILD_API_KEY` 都空：会话界面打印如何配置后退出码 2；`-p` 同样退出码 2，不发网
- `base_url` 不是 `http://` / `https://`：立刻报错退出码 2
- `api` 无法识别：立刻报错退出码 2

## 10. 测试

转换层和 turn loop 用单元测试钉死；HTTP 用假 server；工具用 `tempfile`。真打付费 API 不是合并门槛。

| crate | 必测 |
| --- | --- |
| `nanobuild-types` | 三种 backend fixture JSON ↔ `ConversationItem`；system / tool_call / tool_result 各至少一条往返；Messages 的 `tool_use`/`tool_result` 成对；非法 JSON及合法非对象 arguments 都编码成 `{}` |
| `nanobuild-sampler` | SSE → 带 `request_id` 的 `SamplingEvent`；tool delta 按 index 累积；旧/迟到 request 事件可过滤；401/403 不重试；429 / 5xx / 断连在首个输出前重试；任意 delta 后断连不重试；每次 retry 清空 accumulator；Cancel abort HTTP、立即 Cancel 不漏 submit、retry/backoff 中 Cancel 及时。假 server 覆盖三条路径，各回一段 tool-call 流和一段纯文本流 |
| `nanobuild-tools` | typed `Tool` 经 `ToolAdapter` 擦除并与 definitions 共用 registry；未知工具/坏参数返回错误；`read_file` offset/limit/负数 offset；`list_dir` BFS 截断且跳过 gitignore；`grep` 默认 cwd、命中上限 100、不 spawn bash；`write_file` 建文件；`search_replace` 命中/未命中/`replace_all`/空 `old_string` 不改文件；`bash` 超时、非零退出、进程组可杀、同时大量 stdout/stderr 不死锁；cwd/export 跨调用保留；`background` / `block_until_ms` / `await_bash`；流式 `ToolOutputDelta` |
| `nanobuild-agent` | 短 prompt 渲染（七工具描述合计约 1k）；`AGENTS.md` 只从 cwd→git 根注入 system |
| `nanobuild-chat` | `build_request` 顺序；assistant+tool_calls 与 tool_result 成对；追加 JSONL；半行丢弃；缺 ToolResult 时补并持久化 `interrupted`；加载后替换第一条 System；同一秒连续建会话和 `/clear` 生成不同 UUIDv7 文件且不覆盖旧文件；注入 write/flush 失败会返回 `ChatError` 且不只更新内存；`split_for_compact` 留下 System + 末尾 2 个 user turn；`SystemReminder` 保留 |
| `nanobuild-shell` | 纯文本结束并返回完整 `final_text`；一轮 tool 再结束；非法 JSON 不崩；回 `n` 不执行仍写回 ToolResult 且 loop 继续；权限 Ctrl-C 返回 `Cancelled` 而非 `Deny`；actor 在 HTTP/重试、权限、bash 等待期间仍能处理 Cancel；Cancel 后未跑的 call 有 `cancelled`，flush 后才 ack，并丢队列；只读工具与 `await_bash` 不走 `request`；连续相同 tool call 8 次 `SystemReminder` nudge、16 次 hard stop，纯 `true` no-op 4 次停；可选 `--max-turns`；超限 compact 一次再采样；turn 中 Prompt 入队；旧 request 的迟到事件被忽略；唯一 sampler Receiver 跨 turn 复用；Shutdown 中 worker 不脱离；Host/Chat 错误向上传播 |
| `nanobuild` | `-p` / `--bypass` / `--accept-edits` / `--api` / `--max-turns` 分流；`-p` 并发 drain 事件但只把 `Completed.final_text` 一次性写 stdout；事件 drain 不静默丢 delta；无 `-p` 走 SessionUi；斜杠命令解析（含 `/accept-edits` `/compact`）；`/clear` `/exit` 等 Cancel ack；无头 Default 下 `bash`/`write_file` 返回 `Cancelled` 并结束 turn、`list_dir`/`grep`/`read_file`/`await_bash` 放行；stdin 是 TTY 时不读；turn 中输入入队，Ctrl-C 丢队列 |

不测：真模型 E2E（可 `ignored`）、TUI 绘制、thinking 回放、Windows。

## 11. MVP 完成标准

在一个真实 git 仓库里，不加 `--bypass`：

1. `nanobuild -p "这个仓库是干什么的？"` 用 `read_file` / `list_dir` / `grep` 只读探索后打印完整最终结论；stdout 与 `Completed.final_text` 完全一致（不该去调 `bash`；即便模型调了也会 Deny，结论仍应主要来自只读工具）
2. 会话界面里改一个小 bug：`search_replace` 弹出 diff，回 `y` 后文件正确变更（`a` 则本会话同一路径不再问）
3. 回 `n` 时文件不变，模型能看到 deny 的 tool result 并再说话
4. `--bypass` 下同样修改不再提问
5. `--api chat_completions|responses|messages` 各完成「文本 + 一轮 tool call」（假 server 或真实 key）
6. `Ctrl-C` 在 HTTP/SSE、retry/backoff、权限和 bash 阶段都能及时结束 turn；立即 Cancel 不会漏掉刚 submit 的 request；进行中的 bash（含子进程）和 HTTP 被停掉，补齐并成功 flush ToolResult 后才返回 Cancel ack
7. 崩溃后 `nanobuild --resume` 能接着上一轮 JSONL 说话（system 为当前渲染）；同一秒连续 `/clear` 不碰撞、不覆盖旧会话；会话创建或运行中 write/flush 失败以 typed Error 向上传播，不产生半初始化或仅内存成功的 session
8. `cargo test --workspace` 全绿

日常可用性底线是 2 + 3 + 4。§11-1 依赖只读三件套，不再依赖 `--bypass`。

## 12. 实现顺序

1. `nanobuild-types`：三种编解码 + fixture
2. `nanobuild-sampler`：带 request id 的假 server 流式 + 首个输出前重试 + cancel
3. `nanobuild-tools` + `ErasedTool` registry + `PermissionHandle`（含 `list_dir` / `grep`、gitignore）
4. `nanobuild-chat` + `nanobuild-agent`（JSONL 追加 / 恢复换 System）
5. `nanobuild-shell` actor mailbox + 独立 turn task + 可靠 `SessionEvent` + Cancel ack + stationarity / 可选 `--max-turns`
6. `nanobuild` CLI：会话界面 / `-p` / `--bypass` / `--max-turns` / `--resume`

每一档有可跑测试再往下加。

## 13. 以后再说

- `--output json`、RPC / ACP
- 会话分叉与标题
- thinking 签名往返、json_schema
- MCP、子 Agent、transcript pager / 多 pane
- 更细的权限规则（只确认破坏性 bash，只读命令自动过）
- 扫描 `Claude.md` / rules 目录，以及把 AGENTS.md 注入第一条 user 消息
- 中途 interject（把新输入插进当前采样循环）
- 路径沙箱（拦 cwd 外写入）
