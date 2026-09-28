# 会话轻量 TUI

日期：2026-08-23  
状态：已确认  
范围：默认交互入口从「原生滚动 + reedline」换成全屏轻量 TUI。`-p` 无头不变。  
取代：`2026-08-18-nanobuild-mvp-design.md` 里「不用 alt-screen / ratatui」和「reedline DefaultPrompt」两条会话 UI 决策。  
修订：screen footer 权限词着色见 `2026-09-21-tui-footer-permission-color-design.md`。toast 按 kind 整行上色、权限开关文案、流式块光标见 `2026-09-21-tui-toast-kind-and-streaming-cursor-design.md`。footer 文案与拼接仍以本文 §3 为准。  
修订：斜杠集合增加 `/settings`，见 `2026-09-23-tui-settings-design.md`。  
修订：内置工具增加 `todo_write`，当前清单画在输入框上方。见 `2026-09-23-todo-write-design.md`。  
修订：`/rewind` 只打开 turn picker；后面的文字忽略。见 `2026-09-24-rewind-picker-only-design.md`。  
修订：有多家 provider 时 footer 的模型段改为 `provider/id`。只有隐式一家时仍是裸 id。见 `2026-09-28-providers-and-effort-design.md`。

视觉对齐 Grok Build 会话壳的骨架（用户全宽底条、助手左文右时间、菱形工具行、底部输入盒），但只做瘦身版，不搬 pager crate。

## 1. 目标与非目标

### 目标

- 消掉当前 reedline `DefaultPrompt` 与流式 `print!` 抢 stdout 造成的乱版（右侧重绘时间戳、CJK 被截、markdown 原样、工具行糊进正文）
- 默认 `nanobuild` 进入全屏 TUI：顶栏、可滚动 transcript、底部输入、权限叠层
- 斜杠命令输入 `/` 后前缀推荐，Tab 补全；命令集合与现在一致
- 现有斜杠、队列、权限 `y/a/n`、Ctrl-C、compact/rewind/clear/resume 语义保持
- 交互模式要求 stdin **和** stdout 都是 TTY；否则提示改用 `-p` 并以退出码 2 离开。测试注入 `InputEvent` 时走 `NullView`，不进 alt-screen、不要求 TTY
- `-p` 零变化

### 非目标（第一版不做）

- hooks、`user_prompt_submit`、屏幕上的 stop 按钮、工具聚合（「Read 3 files, Listed 1 dir」）、工具组左侧绿条
- 把 bash `ToolOutputDelta` 写进 transcript
- skill 搜索、斜杠命令面板以外的 palette、会话选择器 UI（`/resume` 仍打字 + System 列表）
- transcript pager、多 pane、点击选区、把 grok-pager / `xai-grok-pager-minimal` 链进本仓库
- `/quit` 别名（退出只有 `/exit`）
- 思考正文展开、语法高亮、图片、表格
- `Shift+Enter` 专项（带 SHIFT 的 Enter 当普通 Enter 发送）
- Windows 专项
- PTY 端到端截屏测试作为合并门槛

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 形态 | ratatui 全屏 alt-screen，自绘 transcript | 根上隔离绘制与输入，才能对齐认可的 Grok 瘦身骨架 |
| 输入 | 去掉 reedline；交互必须 TTY；测试注入 `InputEvent` | reedline DefaultPrompt 就是乱版源。不维护第二套 PrintView 交互 UI |
| 依赖 | `ratatui`、`crossterm`、`unicode-width`；不引入 pulldown-cmark / git2 / tui-textarea | 浅 markdown 和一次性 git 分支足够 |
| 事件 | UI 仍只消费 `SessionHandle`；新增 `SessionEvent::Usage { used_tokens }` | 顶栏 token 不能猜，也不能让 UI 直连 ChatState 竞态读 |
| 历史 | 启动 / resume / rewind / clear 后经 `SessionCommand::GetItems` 回放 | 空屏 resume 会让用户以为会话丢了 |
| 工具输出 | 丢弃 `ToolOutputDelta` | 第一版瘦身；状态只体现在 Tool 行 |
| 斜杠 | `/` 浮层 + Tab；前缀匹配；无 `/quit` | 对齐手感，不扩大命令集 |
| 权限 | 叠层单键 `y/a/n`，不必 Enter | 全屏里比「再打一行」更合适；Ctrl-C 仍是 Cancelled |
| 队列 | User 条立刻出现；不再为 `PromptQueued` 打 System 行；footer 显示 `queued N` | 避免和 User 条重复 |
| 颜色 | 真彩 RGB，背景 `Color::Reset` | 跟 mockup；macOS/Linux 目标终端支持真彩 |
| 测试 | 内存快照 + 现有 session_ui 注入；不强制 PTY | 折行/事件表能钉死，闪烁和滚轮不能 |

## 3. 屏幕分区

全屏，从上到下：

```text
header      一行： [branch]  cwd          右侧 used / window
transcript  剩余高度，可滚动（含 Thought / Tool / Worked / System 条目）
slash/perm  有则浮在输入盒上方
input       边框盒，前缀 ›
footer      右对齐：model · permission · queued N
```

- 无启动 banner、无欢迎段落、session id 不进顶栏（`/help` 第一行写 `session <id>`，接着才是命令列表）
- 分支：启动时 `git -C <cwd> rev-parse --abbrev-ref HEAD`，超时 500ms 或非 0 则省略。不显示「worktree of …」
- cwd：把 `$HOME` 前缀换成 `~`
- token：尚未收到 `Usage` 时右侧留空，禁止画 `0 / 256K`
- token 格式：`<1000` 原样；否则 `{n}K`（`n = used / 1000`，四舍五入到整数）。分母同格式，来自 `SamplerConfig.context_window`
- 宽度不够：先丢右侧 token，再中间截断 cwd（`~/wo…/nanobuild`）

footer 权限档文案：

- bypass → `always-approve`
- 否则 accept-edits → `accept-edits`
- 否则 `default`

`queued_count == 0` 时不写 queued 段。例：`grok-4 · default`、`grok-4 · accept-edits · queued 2`。`always-approve` / `accept-edits` 的前景色见修订 spec；`default` 与其余 footer 段仍为 `DIM`。

## 4. Transcript 条目

```rust
enum TranscriptEntry {
    User { text: String, time: Option<Timestamp> },
    Assistant { text: String, time: Option<Timestamp> },
    Thought { duration: Option<Duration>, live: bool },
    Tool { name: String, summary: String, status: ToolStatus },
    Worked { duration: Duration },
    System { text: String, kind: SystemKind },
}

enum ToolStatus { Running, Ok, Failed }
enum SystemKind { Info, Error }
```

绘制：

| 条目 | 样子 |
| --- | --- |
| User | 全宽底色 `#1B1F27`，左文本右时间 |
| Assistant | 左 markdown，右暗色时间 |
| Thought live | `◆ Thinking…` 暗色，tick 更新 |
| Thought done | `◆ Thought for 0.8s`；回放无时长则 `◆ Thought` |
| Tool running | `◆ name  summary` |
| Tool ok | 同上，行尾 `ok` 绿色。第一版不显示 `+N/-N`（事件里没有这份数据） |
| Tool failed | `failed` 红色 |
| Worked | 暗色 `Worked 3s` / `Worked 1m28s` |
| System info | 暗色一行 |
| System error | 红色一行 |

时间戳：`chrono` 本地 `format("%-I:%M %p")` 再 `trim()`（`5:29 PM`）。`Timestamp` 就是这根 `String`。回放条目 `time = None`，该行不画时间。终端宽度 `< 40` 时所有时间列关闭，折行用全宽。

User / Tool / Thought / Worked / System 按预格式文本折行（`wrap_display`），**不**走 markdown。只有 Assistant 走 §5 浅 markdown。

时间列宽 11 列（含左侧 1 空格）。Assistant/User 文本折行宽度 = 终端宽 − 11（时间列开启时）。

滚动：默认 `follow = true` 钉底。PageUp / 滚轮向上把 `follow = false`。`echo_user`（含 `first_prompt`）、或 PageDown/滚轮到最后一行，恢复 `follow = true`。`follow` 是 `TuiView` 状态，不进 `TranscriptModel`。

## 5. 事件 → 画面

现有 `SessionEvent` 保留。新增：

```rust
SessionEvent::Usage { used_tokens: u64 }
```

session actor 在这些点调用 `chat.usage_snapshot()` 与 `estimate_items_tokens(items)`，发送 `used_tokens = ledger.effective_input_tokens(estimate)`：

- 每次 `TurnEnded` 之前
- compact 成功提交新历史之后
- rewind 成功提交新历史之后

`used_tokens` 在权威 total 缺失时仍用估算，不要因此跳过。仅当 `usage_snapshot()` 或读 items 失败时不发。`TurnEnded` 形状不变。

| 来源 | 画面 |
| --- | --- |
| 用户提交普通 prompt | 立刻 `User`（本地时间）。**只插条，不改 `turn_started`** |
| `TextDelta` | 最后一条不是未完成 Assistant 则新开；追加文本。时间取第一条 delta，之后不变 |
| `ReasoningDelta` | 不展示正文。若没有 `live=true` 的 Thought 则插入一条；在下一条 `TextDelta` / `ToolStarted` / `TurnEnded` 时把该条改成 `live=false` 并写入 duration |
| `ToolStarted` | 若最后一条已是同名 Running（权限预览插的），只更新 summary，不再新开一行。否则新开 Tool Running。`ToolFinished` 只更新最后一条 Running |
| `ToolFinished` | 最后一条 Running → Ok/Failed；没有 Running 则忽略 |
| `ToolOutputDelta` | 丢弃 |
| `PromptQueued` | 忽略（User 条已存在） |
| `PromptQueueState` | **apply_event 忽略**；协调循环调用 `set_queue` |
| `Error` | System error |
| `Usage` | 只更新顶栏 used |
| `TurnEnded` | 收口 Assistant/Thought。仅 `Completed` / `Empty` 追加 Worked，时长 = `now - turn_started`（缺 `turn_started` 则不画 Worked）。`Cancelled` → `cancelled`；`StationarityEnded` / `MaxTurnsReached` 用现有 `session_ui` 文案。`TurnOutcome::Error` 不再打一行（避免与 `SessionEvent::Error` 重复）。画完 Worked 后清空 `turn_started` |

`turn_started` 只由 `begin_turn(at)` 写入。`echo_user` **不得**调用 `begin_turn`：turn 中排队的下一条 User 会先出现，若此时重置计时，当前轮 Worked 会短一截。

协调循环：

- `send_prompt` 之前若 `!queue.busy()`：`echo_user` 后 `begin_turn`
- `first_prompt`：同样 `echo_user` → `begin_turn` → `send_prompt`
- `TurnEnded` 的 `apply_event` 之后若 `queue.busy()`（下一条已在跑或仍在排队）：再 `begin_turn`，给已经 echo 出来的那条排队 User 记新一轮起点

斜杠的帮助、会话列表、rewind 报告、`compacted` / `nothing to compact` / `auto-approve enabled` 等全部 `system()`，禁止 `println!`。

### Markdown（每次重绘整段 Assistant 缓冲）

支持：`#`/`##`/`###`（加粗一行）、行首 `- `/`* ` 无序列表、行首 `1. `/`2. `/… 有序列表、`**bold**`、`*italic*`、`` `code` ``、` ``` ` 围栏（语言标记忽略，无语法高亮）。围栏和行内代码内部不再解析 markdown。不渲染链接/图片/表格（原文照印）。未闭合围栏按预格式文本画，不得 panic。

折行：`unicode-width` 显示宽度；ASCII 优先在空格断，CJK 可在字间断。禁止把半个 ANSI 序列或半个时间戳折进正文。Assistant 先 `parse_markdown` 得到「原始行 → spans」，再对**该行拼接后的纯文本**做 `wrap_display`；续行继承该行第一个非空 span 的 `Mark`（行内混排折行不保证样式边界落在折点上）。

回归句（宽度 80、时间列开）不得在任何一行出现 `23/2026` 或把 `PM` 接在汉字后面：

```text
我是 **nanobuild**，一个 CLI 编程助手。我在这个 git 仓库里工作，可以通过文件读写、bash 命令、搜索等工具来帮你开发、修改和调试代码。
```

## 6. Resume / rewind / clear 回放

`SessionCommand` 增加：

```rust
GetItems {
    respond_to: oneshot::Sender<Result<Vec<ConversationItem>, String>>,
}
```

`SessionHandle::items(&self)` 发该命令并 await。Actor **在邮箱循环里立刻应答**（`chat.items()`），不得等当前 turn 结束，否则 UI 启动/rewind 会卡死。主循环与 `run_manual_compact` 内层 `match cmd` 都要有 `GetItems` 臂。UI 在启动（含 `--resume`）、`/resume <id>` 换会话、rewind 成功、`/clear` 之后调用。compact **不**回放（transcript 是用户可见日志，压缩只影响模型上下文）。

`replace_items` 同时把顶栏 used 视为「尚未收到 Usage」（禁止继续画上一会话的 `12K / 256K`），直到下一条 `Usage`。

回放规则：

- `System` / `SystemReminder` / `BackendToolCall`：跳过
- `User` → User 条，`time = None`
- `Reasoning` → Thought `{ duration: None, live: false }`
- `Assistant`：`content` 非空才插 Assistant 条（`time = None`）。**无论 content 是否为空**，其 `tool_calls` 都各生成 Tool 行。随后按 id 匹配 `ToolResult`：
  - 无 result → `Failed`
  - `content == "interrupted"` 或 `content.contains("permission denied")` → `Failed`（含 `permission denied: …`）
  - 否则 `Ok`
- 回放 Tool 的 `summary` **不**调用 `preview_summary`（要 `ToolContext`、且是 async）。用 `arguments` 压成单行（空白折成空格）再截到 80 显示列；解析失败则 summary 为空，只显示工具名
- `/clear`：先清空 transcript 再回放新会话（应几乎为空，只可能有新 System prompt，仍跳过）

不把 JSONL 当 UI 的持久层去直接读文件，避免与 actor 追加竞态。

## 7. 模块

全部 TUI 在 `crates/nanobuild`。shell 只加 `Usage` 与 `GetItems`。

```text
crates/nanobuild/src/
  session_ui.rs       协调循环；对 SessionView 说话；不 print
  input.rs            parse_input / 续行 / SlashCommand（不加 /quit）
  permission_ui.rs    不变
  tui/mod.rs
  tui/app.rs          alt-screen、raw mode、mouse 滚轮、panic/Drop 还原终端
  tui/transcript.rs   条目 + apply_event + 回放
  tui/markdown.rs     浅解析 → 带 style 的 spans
  tui/wrap.rs         显示宽度折行
  tui/input_box.rs    编辑、历史、行尾 \
  tui/slash.rs        前缀过滤、选中、Tab 补全
  tui/render.rs       header / entries / overlay / input / footer
  tui/theme.rs        RGB 常量
  tui/git_header.rs   一次性 git 分支
```

```rust
trait SessionView {
    fn echo_user(&mut self, text: &str);
    fn begin_turn(&mut self);
    fn apply_event(&mut self, event: &SessionEvent);
    fn system(&mut self, text: &str, kind: SystemKind);
    fn set_permission_ask(&mut self, ask: Option<(&str, &str)>);
    fn permission_resolved(&mut self, allowed: bool);
    fn set_permission_mode(&mut self, bypass: bool, accept_edits: bool);
    fn set_queue(&mut self, queue: &PromptQueueView);
    fn set_model(&mut self, model: &str);
    fn set_header(&mut self, branch: Option<&str>, cwd: &Path);
    fn set_context_window(&mut self, window: u64);
    fn replace_items(&mut self, items: &[ConversationItem]);
    fn tick(&mut self, now: Instant);
    fn input_is_empty(&self) -> bool;
    fn clear_input(&mut self);
}
```

`NullView::input_is_empty` 恒为 `true`；`begin_turn` / `clear_input` 为空操作。`TuiView::echo_user` 另外把 `follow = true`。`replace_items` 清空 used。`/always-approve` 与 `/accept-edits` 成功后必须 `set_permission_mode`，否则 footer 会停在 `default`。

绘制：`TuiView` 在协调循环每次状态变化和 100ms tick 后 `terminal.draw`。

选择哪一种 view：

| 条件 | View |
| --- | --- |
| 测试注入 `input_rx`（`run_session_ui_with_input*`） | `NullView`，**不**进 alt-screen |
| stdin 与 stdout 都是 TTY，且走真实输入 | `TuiView` |
| 其它交互启动（缺 TTY、管道） | **不进入会话循环**：stderr 提示 `nanobuild interactive UI requires a TTY; use -p`，退出码 2 |

不实现第二套行式交互 UI。`-p` 仍走 `headless.rs`（它已有 `_ => {}`，可忽略 `Usage`）。

去掉 `reedline` 依赖。

workspace `Cargo.toml` 增加 `ratatui`（0.29 线）、`crossterm`（与 ratatui 匹配，启用 `event-stream` 以便 tokio 收键）、`unicode-width`。`chrono` 已有，时间戳用它。

`theme.rs` 最少常量：背景 `Reset`；用户条 `#1B1F27`；正文近白；时间/Thought/System `#6A6A6A`；分支 `#C4B5FD`；`ok` `#7EE787`；`failed` 红；斜杠选中条 `#3A2F55`；输入框边框 `#3A3A3A`，聚焦 `#5B4D82`。

## 8. 交互

### 输入盒

- Enter 发送；行尾 `\` 续行
- Up/Down 历史：`InputBox::submit` 成功返回非空行时 `remember`（含斜杠命令）。不含权限键、不含 `first_prompt`、不含未发送草稿。最多 256 条，超出丢最旧的
- 斜杠浮层可见时 Up/Down 移动选中，不翻历史
- Ctrl-C 优先级：① 已有未完成 cancel ack → 退出码 1（与现在相同）；② 有权限 ask → `Cancelled` 并 Cancel turn；③ session busy（turn / 队列 / compact / rewind）→ Cancel turn 且丢队列，**即使输入盒非空也不只清草稿**；④ 输入非空 → 清空盒并关浮层；⑤ idle 且输入空 → 无操作
- Ctrl-D 或 `/exit` → 先 Cancel（若 busy）再 Shutdown
- bracketed paste 进输入盒

### 滚动

- PageUp / PageDown、鼠标滚轮只滚 transcript
- 不捕获点击；无 stop 按钮
- 退出时关闭 mouse capture、离开 alt-screen、关 raw mode（`Drop` + panic hook）

### 权限叠层

权限提问发生在 `ToolStarted` **之前**（见 `execute_tool_calls`）。`search_replace` 的 `summary` 是 unified diff，可能很长，不能只塞在底栏。

`set_permission_ask(Some(name, summary))` 时：

1. transcript 追加一条 Tool `Running`，summary **全文**按预格式文本画（可滚动）。这是用户看 diff 的地方。
2. 输入盒上方只留矮叠层：一行工具名，一行 `y once   a this session   n deny`。不要把整份 diff 再画进叠层。

按键：

- `y`/`Y` → Allow 一次，然后 `permission_resolved(true)`：叠层关掉，Running 行留下等 `ToolStarted`/`ToolFinished`
- `a`/`A` → grant + Allow，同上
- `n`/`N` → Deny，然后 `permission_resolved(false)`：叠层关掉，该 Running → Failed（Deny **不会**发 `ToolStarted`/`ToolFinished`）
- Ctrl-C → `Cancelled` + Cancel turn + `permission_resolved(false)`（Running → Failed）
- **视图层**：Enter 和其它键不产生 `InputEvent`（避免 `y` 之后误发空 prompt）。叠层打开时不显示斜杠浮层
- **`handle_line`**：叠层期间只有 `y`/`Y`/`a`/`A`/`n`/`N` 有效。空行和其它文本**不得**再当成 Deny（当前 reedline 路径 `"" => Deny` 要删掉），也不得当 prompt；可静默 return

`ToolStarted` 到来时若最后一条已是同名 Running，视为同一调用，不重复插入。

### 斜杠浮层

当缓冲区匹配 `^/[^\s]*$` 时打开。内置命令（顺序固定）：

| 命令 | 说明 | Tab 后 |
| --- | --- | --- |
| `/help` | show this list | `/help` |
| `/always-approve` | auto-approve remaining tool calls | `/always-approve` |
| `/accept-edits` | auto-approve file edits this session | `/accept-edits` |
| `/resume` | list sessions, or switch to one | `/resume `（尾空格） |
| `/clear` | start a new session (keeps the old JSONL) | `/clear` |
| `/compact` | summarize older turns | `/compact` |
| `/rewind` | open the turn picker | `/rewind `（尾空格） |
| `/exit` | exit | `/exit` |

过滤：`command.starts_with(buffer)`（区分大小写，命令本身全小写）。`/ex` 只中 `/exit`，不中 `/accept-edits`。无匹配则不画浮层。默认选中第一条。最多 8 行。

- Tab：用选中项按上表替换缓冲区
- Enter：浮层可见时总是提交**选中项**（无强制尾空格）。缓冲区只有 `/` 时发送默认选中的 `/help`；`/ex`+Enter 发送 `/exit`
- Esc：关浮层，保留已输入字符
- 出现空格后关闭

**没有 `/quit`。** `/quit` 仍是 unknown command。

busy 时 compact/rewind 拒绝文案不变。clear/exit/resume 仍先 Cancel 再执行。

### 队列

Turn 中可发送。User 条立刻出现。footer `queued N`。Ctrl-C 丢队列。

### Resize

收到 resize 后按新宽度重新折行并 draw。

## 9. 协调循环

仍是单一 `tokio::select!`（与现在相同的 busy/ask/compact/rewind/after_cancel 规则），增加：

- crossterm 键/鼠标/resize 通道（仅 TuiView）
- 100ms tick → `view.tick` + draw（光标、`Thinking…`、Worked 不必 live 跳秒，Worked 只在 TurnEnded 写死）

键到 `InputEvent` 的边界：只有「提交行 / Ctrl-C / Ctrl-D / 权限单键」进入 `handle_line` / `handle_ctrl_c`。权限单键在 view 层转成 `InputEvent::Line("y")` 等，以便现有 `handle_line` 分支复用。`handle_line` 处理完 `y/a/n` 后必须调用 `permission_resolved`。

`first_prompt`：先 `echo_user`，再 `begin_turn`，再 `send_prompt`。不写入输入历史。

启动顺序：先确认 stdin+stdout 为 TTY（测试注入输入则跳过）→ `InteractivePermission` pair → `new_session` → 一次 `subscribe()` → `GetItems` 回放 → 读 git 分支 → 进 alt-screen → 若有 first_prompt 再 Prompt → 协调循环。缺 TTY 时不要先 `new_session`（避免留下空 JSONL）。

## 10. 测试

合并门槛：`cargo test --workspace`。

现有 `crates/nanobuild/tests/session_ui.rs` 继续注入 `InputEvent`，不得进入 alt-screen。

新单测（`crates/nanobuild/src/tui/` 或 `crates/nanobuild/tests/tui_*.rs`）：

| 对象 | 断言 |
| --- | --- |
| transcript apply | §5 表：delta 合并、Thought 收口、串行 ToolFinished、丢弃 ToolOutputDelta、Completed 出 Worked、Cancelled 不出 Worked、PromptQueued 不插行 |
| wrap | 英文；上面那句中文在宽度 80 下时间戳不吃汉字 |
| markdown | 粗体/列表/围栏；未闭合围栏不崩 |
| slash | `/` 列出 8 条；`/ex` 仅 `/exit`；`/`+Enter 发送 `/help`；Tab 补全；空格关闭；**无 `/quit`** |
| input_box | `\` 续行；`submit` 自动入历史；权限键 / `first_prompt` 不入 |
| render | 给定宽度输出 `Vec<String>`：User 条、Tool 行、footer `queued 2` 结构正确；CJK 回归句在宽 80 下时间戳在右列，不接在汉字后 |
| 回放 | User+Assistant+ToolResult 序列变成对应条目；System 被跳过；空 content 的 Assistant 仍展开 tool_calls |
| 权限预览 | ask 插入 Running + 全文 summary；Deny 后该行 Failed 且不再来 ToolStarted；Allow 后再来同名 ToolStarted 不重复行 |
| Worked 计时 | turn 中再 echo 一条排队 User，当前轮 Worked 仍从本轮 `begin_turn` 起算 |
| TuiView 键 | 权限叠层 Enter 不产生 Line；idle 时 Ctrl-C 清非空草稿 |

shell：

- turn 结束 / compact 成功 / rewind 成功各至少一次 `Usage`
- snapshot 失败则该点不发 Usage（实现是 `emit_usage` 早退；可用注释钉死，不强制 mock `ChatStateHandle` 失败）
- `GetItems` 返回当前 chat items；turn 挂起时 1s 内必须返回

不测：光标闪烁、滚轮手感、alt-screen 进出、与 grok 像素对比。

## 11. 文档与杂项

- `README.md` / `README.zh-CN.md`：会话界面改为全屏 TUI；补充斜杠浮层、单键权限、token 顶栏；去掉「终端原生滚动 + reedline」
- `.gitignore` 已有 `.superpowers/`，不必再改
- 本规格落地后，MVP 规格中会话 UI 段落以本文为准

## 12. 落地切分

可独立评审的增量，不是实现步骤细节（细节进 plan）：

1. shell：`Usage` + `GetItems` + 测试
2. `transcript` / `markdown` / `wrap` + 测试（还不上屏）
3. `input_box` + `slash` + 测试
4. `SessionView` 接入协调循环；TTY 走 ratatui；去掉 reedline；权限叠层；README

每步 `cargo test --workspace` 保持绿。
