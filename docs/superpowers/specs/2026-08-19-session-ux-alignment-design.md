# nanobuild 会话体验对齐（1–7）

> 日期：2026-08-19
> 状态：待用户审阅
> 范围：在现有 MVP 上对齐 grok-build 日常会踩到的 7 点。不引入 ACP / MCP / 子 Agent / hooks / doom-loop / 沙箱。

日常能用的薄 CLI。上一轮已经对齐循环停条件（无头 Cancel、stationarity 8/16/4、可选 `--max-turns`）。本规格补齐 bash 会话态、后台任务、权限中间档、system-reminder、上下文可恢复、prompt 队列、bash 流式输出。

## 1. 目标与非目标

### 目标

1. **bash 跨调用保留 cwd / 导出的环境变量**
2. **后台 bash**：`background` / `block_until_ms` + 第七个工具 `await_bash`
3. **权限中间档**：本会话允许这条命令/这个路径；`AcceptEdits`（写文件自动过，bash 仍确认）
4. **`SystemReminder` 一等 item**：stationarity nudge 与 compact 摘要不再伪装成 User
5. **上下文可恢复**：`/compact`；采样撞上下文超限时 compact 一次再重试
6. **turn 中可排队下一条 prompt**（FIFO，不中途 interject）
7. **bash 输出流到滚动区 / 无头 stderr**

### 非目标

- grok 完整 shell dump（函数、alias、shopt、额外 fd 3/4）
- 同轮 tool 并行、`search_replace` 空串当整文件写、工具改名 `run_terminal_cmd`
- doom-loop / laziness / todo-gate / stop-hooks / `--deny` / PolicyDeny
- ACP、MCP、子 Agent、workflow、skills、沙箱、worktree、OIDC
- token 计数驱动的预压缩、thinking 签名往返、web_fetch、CLAUDE.md
- 中途 interject（把新输入插进当前采样循环）

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| bash 状态 | 每次仍是新 `/bin/sh -lc`；命令前预创建权限 `0600`、RAII 删除的私有临时文件，命令后 dump `pwd` + `export -p`，下次先 `cd` 再 `eval` 导出 | 借用 grok 私有 pipe 的保密原则，但不复制完整 fd 3/4 shell dump；覆盖 `cd` / `export` 这两个日常痛点 |
| 文件工具 cwd | `read_file` / `write_file` / `search_replace` / `list_dir` / `grep` 仍相对**会话 cwd** | 与 grok 一致：shell cwd ≠ workspace cwd |
| 后台模型 | `bash` 增加 `background`、`block_until_ms`；新工具 `await_bash` | 一个工具两种模式会把 schema 搞糊；等待/快照必须只读自动放行 |
| FG 超时 | 无 `background` / `block_until_ms` 时行为不变：等到 `timeout`（默认 120s，上限 300s）后杀进程组 | 不默认超时转后台，避免用户没看见的长任务残留 |
| `block_until_ms` | 先等这么久；仍在跑则转入后台并返回 `task_id`，但保留已经解析出的 `timeout` deadline | 对齐 grok：转后台不应偷偷取消调用方明确给出的超时 |
| 后台寿命 | 立即后台且 `timeout` 省略/为 0 时无超时；显式正数 `timeout` 始终是 kill deadline。Cancel 当前 turn **不杀**后台；`/clear`、`/exit`、Shutdown 杀全部后台并等待回收 | 后台可跨 turn，但仍尊重显式资源上限且退出不留孤儿进程 |
| 权限档 | `Default` / `AcceptEdits` / `BypassPermissions` | 第三档覆盖「改文件别问、跑命令还要问」 |
| 确认输入 | `y` 一次、`n` 拒绝、`a` 本会话允许这个 grant | 不把 AcceptEdits 塞进 y/N；用 `/accept-edits` 与 `--accept-edits` |
| Grant 键 | 写/改：`(tool, 解析后的绝对路径)`；bash：完整 `command` 字符串 | 精确、可测；不解析命令语义 |
| Reminder | `ConversationItem::SystemReminder`；出网编成 **user** 消息，外包 `<system-reminder>` | 模型看得到；JSONL / resume 不当作用户原话 |
| Compact | 保留第一条 `System` + 末尾 2 个完整 user turn（含后续 assistant/tool）；中间用一次无工具采样做成 reminder；手动 `/compact` 在 actor mailbox 内串行执行 | 不算 token；也不让 compact 与新 Prompt 竞争 sampler receiver 或覆盖历史 |
| 超限 | 每个 Prompt 最多 compact+重试 **1** 次；再超限 `Error` | 防止 compact 后仍爆然后死循环 |
| Compact 采样失败 | 仍丢掉中间段，插入固定 reminder「Earlier turns were dropped after a context overflow.」 | 会话还能继续 |
| 队列 | `SessionActor` 在 turn 进行中收下一条 `Prompt`，结束后 FIFO 开下一轮，并发布权威的 running/queued 状态快照 | UI 不靠事件增减猜队列长度；不改 `SessionHandle` 单消费者约定 |
| Ctrl-C | 取消当前 turn，**清空队列** | 「停」的直觉；`/clear` `/exit` 同样丢队列并杀后台 |
| 流式 | `SessionEvent::ToolOutputDelta { name, text }`；`ToolContext.output` 是 tools 层通道，shell 再转事件 | tools 不依赖 shell |

## 3. 行为合同

### 3.1 bash 会话态

`ToolBridge` 持有一份 `Arc<Mutex<ShellState>>`：

```rust
pub struct ShellState {
    pub cwd: PathBuf,      // 初始 = 会话 cwd
    pub exports: String,   // 可直接 `eval` 的 `export -p` 正文；初始空
}
```

每次前台 `bash`：

1. 用 `tempfile::NamedTempFile` 预创建仅当前用户可读写（Unix mode `0600`）的状态文件，并在整个子进程运行期间保留其 RAII guard；禁止先拼出 `/tmp` 路径再让 shell 创建文件。包一层 `/bin/sh -lc` 脚本：先 `cd` 到 `ShellState.cwd`，再 `eval` `exports`，再跑用户命令，最后把 `pwd` 与 `export -p` 写进该文件，以用户命令的退出码退出。
2. 命令结束后读 dump。第一行是新 cwd（必须是绝对路径且存在），其余是 `export -p`。
3. 丢掉这些变量后再保存：`_`、`SHLVL`、`PPID`、`PWD`、`OLDPWD`、`PS1`、`PS2`，以及以 `NANOBUILD_` 开头的内部变量。
4. dump 缺失或 cwd 已不存在：保留上一份 `ShellState`，tool result 照常返回命令输出。guard 离开作用域即删除文件，所有成功、错误、timeout、Cancel 路径都不得遗留 dump。

后台任务**启动时**复制当时的 cwd/exports，wrapper 只恢复这份快照，不创建状态 dump，也**不写回** `ShellState`。

`true` no-op 判定仍看用户原始 `command`（trim + 忽略大小写等于 `true`），不看包装脚本。

### 3.2 后台 bash 与 `await_bash`

`BashArgs` 增加：

| 字段 | 含义 |
| --- | --- |
| `background` | `true` → 立刻后台，返回 `task_id` |
| `block_until_ms` | 先等这么久；仍在跑则转后台。`0` 等价于立刻后台 |

`timeout` 解析规则：

- 纯前台（未要求后台且没有 `block_until_ms`）：省略或 `0` 使用默认 120000；正数上限 300000。
- 立即后台（`background=true` 或 `block_until_ms=0`）：省略或 `0` 表示无 deadline；正数上限 300000，并在 deadline 到达时杀进程组。
- `block_until_ms>0`：先按纯前台规则解析 `timeout`。若在 block budget 内结束则返回前台结果；若仍运行则转后台，但原 deadline 继续生效。若 `timeout <= block_until_ms`，到 `timeout` 杀进程且不返回 `task_id`。

前台结果多一行 `task_id: <id>` 当且仅当转入了后台。

`await_bash`：

- 参数：`task_id`（必填）、`timeout`（毫秒，默认 0 = 只快照不阻塞，上限 300000）
- 自动放行
- 返回累计 stdout/stderr（同样 32KB 头尾）、`running` / `exit: N` / `killed` / `unknown task`
- `timeout > 0` 时等到结束或等到超时；超时仍返回当前快照且 `ok: true`（任务还在跑）

`task_id` 形如 `b-` + UUIDv7。`ToolBridge` 持有 `TaskRegistry`；任务快照显式区分 `running` / `exited(code)` / `signaled(signal)` / `killed`。等待完成时必须先注册通知兴趣再检查终态，避免完成通知丢失。

会话 Shutdown、mailbox 关闭、`/clear`、`/exit` 都无条件执行同一个异步清理路径：对所有仍在运行的后台进程组发 `SIGTERM`，等待 200ms，再向剩余进程发 `SIGKILL`，最后做有界 wait/reap 后才返回。该路径不依赖当前是否有前台 turn。当前 turn 的 `Cancel` 只杀**前台**进程组。

### 3.3 权限

```rust
pub enum PermissionMode { Default, AcceptEdits, BypassPermissions }

pub enum PermissionGrant {
    Path { tool: String, path: String },
    Command { command: String },
}
```

`PermissionHandle::request` 改为 `(name, summary, grant: Option<PermissionGrant>)`。另增 `set_accept_edits` / `accept_edits` / `grant` / `is_granted`。测试用 `AtomicPermission` 也实现（内存里记 grant）。交互 impl 把 `grant` 放进 `PermissionAsk`，`a` 先 `grant` 再 `Allow`。

`execute_tool_calls` 自动过行：

- `is_auto_allow(name)`（现有三工具 + `await_bash`）
- `bypass()`
- `accept_edits()` 且 name 是 `write_file` 或 `search_replace`
- `is_granted(grant_for(name, args))`

否则 `request`。交互界面：

```
allow? y=once  a=this session  n=deny
```

`a`：先 `grant` 再 `Allow`。`--accept-edits` 与 `/accept-edits` 立刻 `set_accept_edits(true)`。`/always-approve` 仍是全局 bypass。

无头 Default 仍对需确认的调用回 `Cancelled`（grant / AcceptEdits 在无头里不会出现，除非测试注入）。

### 3.4 SystemReminder

```rust
ConversationItem::SystemReminder(SystemReminderItem { content: String })
```

出网：

- Chat Completions：`role=user`，`content` 为包装后的文本
- Responses：一条 user `input_text`
- Messages：一条 user 文本消息

包装：若 `content` 已含 `<system-reminder>` 则原样，否则包一层。stationarity nudge 只存**裸正文**（不要双重包装）。`ChatStateHandle::push_system_reminder`。resume 时 reminder **保留**，不把第一条 `System` 以外的东西改掉。

### 3.5 Compact

`nanobuild-chat` 提供纯函数 `split_for_compact(items, keep_user_turns=2) -> Option<CompactSplit>`：

- 第一条 `System` 必须留下
- 从末尾数 2 个 `User`（`SystemReminder` 不算 user turn），从较早那个 User 一直留到结尾；中间的 assistant/tool 整段带走，禁止拆开一对 tool_call / tool_result
- 若没有可丢掉的中间段（历史太短）→ `None`

`ChatStateHandle::replace_items(items)`：rewrite JSONL（已有 `rewrite` 路径）。

`nanobuild-shell/src/session/compact.rs`：

1. `split_for_compact`
2. 把 prefix（不含第一条 System）格式化成文本，单条 item 最多 2000 字符，整段最多 80_000
3. 用当前 `SamplerHandle` 发一次无工具请求（system：`Summarize the dropped conversation for a coding assistant. Keep file paths, decisions, and unfinished work. Be concise.`）
4. 成功：`SystemReminder` 正文 = 模型文本
5. 失败 / 空：固定英文 stub
6. 新历史 = `[System] + [SystemReminder] + tail`，`replace_items`

入口：

- 斜杠 `/compact`：仅当没有 running turn 且队列为空；`SessionCommand::Compact { respond_to }`。actor 在处理该 command 的分支内直接 `await compact_chat`，期间不继续读取 mailbox；禁止把 compact `tokio::spawn` 到 actor 外。这样随后到达的 Prompt 只会在 compact 完成并提交 `replace_items` 后开始。
- turn 里采样得到 `SamplingError::ContextOverflow`：compact 一次，`continue` 再采样；本 Prompt 只允许一次

`/compact` 成功在滚动区打一行 `compacted`；无事可压打 `nothing to compact`。

### 3.6 Prompt 队列

`SessionActor` 增加 `queued: VecDeque<QueuedPrompt { prompt_id, text, respond_to }>`。

- turn 进行中再 `Prompt`：入队，发 `SessionEvent::PromptQueued { prompt_id, preview }`（preview 最多 80 字符）
- turn 结束且队列非空：立刻 spawn 下一轮
- `Cancel` / `/clear` / `/exit` / Shutdown：丢弃队列里尚未开始的 Prompt，oneshot 回 `TurnOutcome::Cancelled`
- actor 在每次 enqueue、start、finish、Cancel 清队列、`/clear`、`/exit`、Shutdown 后都发 `SessionEvent::PromptQueueState { running_prompt_id, queued_count }`。若 finish 后有下一条，actor 先 dequeue/start，再只发布指向新 Prompt 的最终快照，禁止在两轮之间短暂发布 idle。`TurnEnded` 带对应 `prompt_id`。

会话界面：`InputPolicy.can_submit` 恒为 true。turn 中普通输入不再打印 “wait…”，而是入队并打印 `queued`。UI 只用最近一次 `PromptQueueState` 判断 busy/idle 和队列长度，不通过 `PromptQueued` / `TurnEnded` 自增自减猜状态；Ctrl-C 后即使被丢弃的 queued Prompt 不再产生 `TurnEnded`，状态也能收敛到 `queued_count=0`。

### 3.7 流式输出

```rust
// nanobuild-tools
pub struct ToolOutputDelta { pub text: String }

pub struct ToolContext {
    pub cwd: PathBuf,
    pub cancel: CancellationToken,
    pub output: Option<mpsc::UnboundedSender<ToolOutputDelta>>,
}

// nanobuild-shell
SessionEvent::ToolOutputDelta { name: String, text: String }
```

`execute_tool_calls` 给每次 call 建一条 channel，把 delta 转成带 `name` 的 `SessionEvent`。bash 读 stdout/stderr 时按行或满 512 字节发一次（取先到者）。后台任务在 `await_bash` **不会**重放已经流过的块；新的前台 bash 才流。后台启动后的输出：若该 bash call 已返回 `task_id`，后续块仍用原来的 `name=bash` 往会话事件送，直到进程结束或会话退出。

无头：`ToolOutputDelta` 写 stderr，不写 stdout。

## 4. 模块与类型

```text
nanobuild-types    ConversationItem::SystemReminder；三套 encoder 增加一臂
nanobuild-chat     push_system_reminder / replace_items / split_for_compact
nanobuild-tools    shell_state.rs, tasks.rs, await_bash.rs
                   BashArgs.{background,block_until_ms}
                   PermissionGrant + PermissionHandle 新方法
                   ToolContext.output
                   is_auto_allow 含 await_bash
                   is_edit_tool(name)
nanobuild-agent    PermissionMode::AcceptEdits
                   builtin tools 加上 await_bash
                   短 prompt 补一句后台 / compact
nanobuild-shell    session/compact.rs
                   SessionCommand::Compact
                   SessionEvent::{PromptQueued, PromptQueueState, ToolOutputDelta}
                   TurnEnded 携带 prompt_id
                   actor 队列；turn 里 ContextOverflow → compact once
                   stationarity 改 push_system_reminder
                   execute_tool_calls 走 grant / accept_edits / 输出转发
nanobuild          --accept-edits
                   /compact /accept-edits
                   权限提示 y/a/n
                   打印 queued / compacted / ToolOutputDelta
```

依赖方向不变。`await_bash` 是第七个产品工具。

## 5. 测试要点

| 项 | 断言 |
| --- | --- |
| cwd | `cd` 到临时子目录后下一次 `pwd` 仍在子目录 |
| env | `export FOO=1` 后下一次 `printf $FOO` 得到 1 |
| 状态文件 | shell 运行期间状态文件 mode 为 `0600`；成功、失败、timeout、Cancel 后均已删除 |
| 过滤 | dump 里的 `NANOBUILD_*` 不得进 exports |
| 后台 | `background=true` 且未给 timeout 的 `sleep 30` 在 1s 内返回 `task_id`；`await_bash` timeout=200 仍 running；显式 `timeout=200` 会在后台杀掉任务；idle session Shutdown/drop 也会完成 TERM→KILL→reap |
| block_until | `sleep 2` + `block_until_ms=200` 转后台；转后台后原 timeout deadline 仍生效；`timeout=200, block_until_ms=5000` 的 `sleep 30` 被杀且无 task_id |
| AcceptEdits | write_file 不 request；bash 仍 request |
| grant | 同一路径第二次 write 不 request；另一路径仍 request |
| reminder | JSONL `type=system_reminder`；encoder 出网是 user；stationarity 第 8 次 nudge 不再是 User |
| compact 函数 | 5 个 user turn 压完后留下 System + reminder + 最后 2 个 user 段 |
| 超限 | scripted 依次给 ContextOverflow、compact summary、重采样 Completed 三个响应 |
| Compact 串行 | 手动 compact 的 summary 采样被 gate 挂起时再发 Prompt；Prompt 不启动，compact 完成后新 Prompt 仍在历史里 |
| 队列 | 第一个 scripted 采样挂起时发第二条 Prompt，结束顺序是先 1 后 2；权威状态依次反映 running/queued |
| Ctrl-C | 队列里尚未开始的 Prompt 得到 Cancelled，并收到 `queued_count=0`、最终 `running_prompt_id=None` |
| 流式 | `printf 'aaaa\n'` 至少收到一次 `ToolOutputDelta` |

## 6. 文档

改 `README.md` / `README.zh-CN.md` / `docs/superpowers/specs/2026-08-18-nanobuild-mvp-design.md` 里已过时的「六工具、两档权限、turn 中不能发送、不做 compaction、nudge 当 user」。历史 plan `2026-08-18-nanobuild-mvp.md` 不改写。
