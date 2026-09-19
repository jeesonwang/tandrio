# nanobuild follow-up：Queue 与 Steer

日期：2026-09-19  
状态：待审核  
范围：Turn 进行中的 follow-up 默认排队；可持久化切到 Steer；Ctrl+Enter / Ctrl+O 在下一个安全点注入当前 turn（不取消）。修正排队时立刻 `echo_user` 的观感。  
参考：Grok `FollowUpBehavior`（默认 queue）与 mid-turn interjection；本仓 `crates/shell/src/session/actor.rs`、`turn.rs`、`events.rs`；`crates/nanobuild/src/session_ui/commands.rs`、`tui/overlays/queue.rs`。  
姊妹 spec：`2026-09-11-tui-queue-pane-design.md`（`/queue` 卡、`e`/`d`/`j`/`k`、Send now、Ctrl+C 丢队）。本文改的是「Enter 进哪条通道、何时 echo、如何注入」；队列卡打开方式与 Send now 取消语义保持该文。  
不抄：Grok 本地/服务双队列、combine follow-ups、ACP/leader、第一次排队教学 toast、设置弹窗、`<user_query>` 包装。

## 1. 目标与架构

**Goal：** Turn 还在跑时，用户可以排队下一条，也可以在不取消当前工具/采样的前提下把一句话注入本轮。默认 Queue。空闲发送不变。

今日缺口：actor 已 FIFO 排队到 turn 结束，但 `handle_line` 立刻 `echo_user`，看起来像已经发出去；没有安全点注入（Grok/Codex Steer）。

**两条通道，一条 FIFO：** 等待和注入不是两个 deque 再拼接，而是同一队列上的 `inject` 标记。否则 `j`/`k` 无法跨类重排，面板也做不到到达序。

| 通道 | 何时进 | 何时出 | transcript |
| --- | --- | --- | --- |
| 等待（`inject == false`） | 运行中 + Queue 模式 + Enter | 当前 turn **整轮结束** 后 `start_next_queued`（已有） | 该条真正 `start_turn` 时才 `echo_user` |
| 注入（`inject == true`） | Steer 模式 Enter，或 Ctrl+Enter / Ctrl+O | 当前 turn 的下一个安全点 | 注入写入成功时才 `echo_user` |

空闲时 Enter 与 Ctrl+Enter / Ctrl+O 都立刻 `start_turn`，无信封。

**组件**

| 组件 | 职责 |
| --- | --- |
| TUI / session_ui | 运行中提交不乐观 echo；按设置和按键选择 `inject`；`/steer` 写配置 |
| session actor | **唯一**持有 `queued`（含 oneshot）；`PromptQueueState` 含 `inject` 标记 |
| turn worker | 安全点发 `SessionCommand::TakePendingSteers`（oneshot）；actor 抽出当时所有 `inject == true` 的条目交回。禁止 worker 与 actor 共用 `Mutex<VecDeque>` |
| turn loop | 工具批次结束后、下一次 sample 前、以及除 Cancelled / persist Error 外所有「本轮要结束」的路径上注入，不 `cancel` |

**明确不做**

- 连续 follow-up 合并成一条 prompt
- Steer 技能展开（中途 skill 默认只等待；见 §2）
- 打断正在进行的 `drain_sample` / `execute_tool_calls` / `compact_chat`
- CLI 旗标或 `NANOBUILD_*` 环境变量
- 常驻 transcript 队列预览条（仍只走队列卡）

## 2. 路由

### 2.1 空闲

没有 running turn：Enter 与 Ctrl+Enter / Ctrl+O 都立刻 `start_turn`。composer 清空。仍立刻 `echo_user`（与今日空闲路径相同）。

### 2.2 Turn 正在跑，composer 有内容

| 操作 | Queue 模式（默认） | Steer 模式 |
| --- | --- | --- |
| Enter | `inject == false`，等本轮结束后当下一轮 | `inject == true`，下一个安全点注入本轮 |
| Ctrl+Enter / Ctrl+O | 强制 `inject == true` | 同样 `inject == true` |

Composer 清空。transcript 先不画用户气泡。条目出现在队列面板；注入条目标 `steer`。

`SessionCommand::Prompt` 增加 `inject: bool`。`SkillPrompt` 始终 `inject == false`（中途 skill 只等待；要注入走队列上的 `QueueSteer`，用 `original_input`）。actor **不读** `follow_up_behavior`；只接收这条标记。设置只活在 session_ui。

注入成功后该条的 `respond_to` **丢弃、不 send** `TurnOutcome`（TUI 本就不 await 队列项；调用方看到 `RecvError` 表示已并入 running）。本轮仍由 running 那条 oneshot 在真正 `TurnEnded` 时回复。禁止对注入条 `complete_queued(Completed)`。技能行见 §2.6。

### 2.3 Turn 正在跑，composer 为空

| 操作 | 行为 |
| --- | --- |
| Enter | 不发送。队列卡已打开时，Enter **永远是 Send now**（取消当前 turn），**即使** steer 模式开着 |
| Ctrl+Enter / Ctrl+O | `QueueSteer` 队列头；队列空则 noop |

### 2.4 队列面板

打开方式不变：`/queue` 或空输入 ↑。按键：

| 键 | 行为 |
| --- | --- |
| `d` | 删除选中（等待或未写入的注入都从这一条队列拿走） |
| `e` | 取回 composer（同上，未写入的注入一并撤回） |
| `j` / `k` | 按到达序重排整队（等待与注入混排） |
| Enter（无 Ctrl） | Send now：取消 running，**不** `fail_queue`；选中条移到队头并作为**普通新 turn** 立刻开（无信封）。Steer 模式开着也是 Send now，不是注入 |
| Ctrl+Enter | `QueueSteer` 选中行。必须和裸 Enter 分开：今日卡内 `KeyCode::Enter` 不看修饰键，不改的话 Ctrl+Enter 会变成 Send now |
| Ctrl+O | 同上 `QueueSteer`。必须在 `overlay_blocks_modified_char` **之前**处理：该守卫会吞掉 `Ctrl+Char`，否则卡内 Ctrl+O 是 noop |
| Esc | 关卡 |

队列卡打开时 **composer 不收键**（与今日 overlay 抢键一致）。此时 Ctrl+Enter / Ctrl+O 只作用于选中行，不提交输入框里的草稿。

面板顺序 = 到达顺序。`QueuedPromptView` 增加 `inject: bool`。行标记：`inject` 时标 `steer`；仅 skill 且未注入时标 `skill`。同时是 skill 又强制注入时只标 `steer`（注入走 `original_input` 原文，本轮不再 skill 展开）。

### 2.5 FIFO 与插队

- 强制 Steer 不把等待条目提前开成下一轮。
- 它只把「这一条」标注入；其余 `inject == false` 仍等本轮（含注入后的续跑）全部结束。
- 同一安全点 `TakePendingSteers` 抽出**当时所有** `inject == true` 的条目（穿过夹在中间的等待项），各写一组 reminder+User，然后 **一次** sample。不把正文合并。无 running 时 `QueueSteer` 忽略。
- Send now 仍是插队：取消当前 turn；按 §3.5 **清掉整队 `inject`**，选中条作为普通新 turn。其余条目保留为等待。

### 2.6 中途 skill

`/skill` 与技能 slash 只进等待队列（`inject == false`）。Ctrl+Enter / `QueueSteer` 打在技能行上：把 `original_input` 当普通文本注入，不在本轮做 skill 展开。

今日 `submit_skill_turn` 在 `queue.busy()` 时仍立刻 `echo_skill_user`。必须改成和普通 prompt 一样：运行中提交 **不** echo；该 skill 真正 `start_turn` 时再 `echo_skill_user`（`PromptStarted` 带 skill 名）。注入技能行走原文，用 `echo_user` / `PromptSteered`，不画 skill 卡片。

技能尚未 `start_turn`，注入时 **不要**走 `complete_queued` 的 `SkillInvocationUpdated` Failed/Cancelled（队列里的 skill 从未出现在 transcript）。只丢弃该条 `respond_to`。`d` / `e` 仍按队列卡 spec：Remove/Take 才是 Cancelled。

### 2.7 Overlay

权限卡、slash/@、Help/status/model 等 modal **不**把 Ctrl+Enter / Ctrl+O 当成注入。队列卡除外（§2.4）。

权限卡今日 `KeyCode::Enter` 不看 Ctrl，Ctrl+Enter 会走 **确认允许**。必须改成：权限卡上 Ctrl+Enter 与 Ctrl+O 都是 **noop**（不确认、不拒绝、不注入）。Ctrl+O 已会被 `overlay_blocks_modified_char` 吞掉；Ctrl+Enter 要在 `submit_selection` 之前拦掉。

Ctrl+M 仍是 Enter（现有 TTY 测试），不能当 steer。

### 2.8 `/steer`

无参数开关：`queue` ↔ `steer`，写回 `follow_up_behavior`。带参数 → `InvalidUsage`，usage：`/steer`。

已在队列里的条目不因切换而改 `inject`。之后新的 Enter 才跟新设置走。busy 时也可以切设置。

## 3. 安全点与信封

### 3.1 何时注入

当前 sample 和当前工具批次都结束后再看注入槽。worker 只通过 `TakePendingSteers` 向 actor 要条目，自己不持有队列。

取出之后、写入之前的顺序：

1. **Loop 顶、stationarity 硬停 return 之前。** 有待注入则先写入再 `continue`；禁止硬停把未注入的 steer 吃掉。
2. 工具批次 `Continue` 之后、下一次 sample 之前（含 compact 成功后回到 loop 顶，走同一套 loop 顶逻辑）。
3. 模型返回最终文本、本来要 `Completed` 时：助手文本照常落盘，**不要结束 turn**；注入后再 `continue`。
4. 其它非取消结束路径同样：`Empty`、`StationarityEnded`、`MaxTurnsReached` 在 `return` 前先取注入槽；有货则写入再 `continue`。`MaxTurnsReached`：这次注入续跑不增加 `tool_turn_count`；若注入后的下一轮还要跑工具，再按上限结束。

**不注入：** `drain_sample` 流式中、`execute_tool_calls` 进行中（含权限卡等待）、`compact_chat` 进行中、`Cancelled`、persist `Error`。这些期间只把条目标进队列（Cancelled / persist Error 见 §3.5）。

注入写入成功后 **复位** `identical_tool_calls`（新指令重新计数）。不增加 `max_turns` / `tool_turn_count`。

### 3.2 写入对话

nanobuild User 没有 `<user_query>` 包装，这里也不加。一次注入写两条：

1. `SystemReminder`，内容固定为：

   ```
   The user sent a message while you were working:

   Make sure to complete any unfinished tasks from previous turns.
   ```

2. `User`：composer **原文**（与普通 prompt 相同）。`prompt_index = None`，不占 rewind 槽（`rewind_picks_from_items` 用 `prompt_index?`，会跳过）。禁止复用当前 turn 的 index：否则 picker 会出现两行、preview 不同，truncate 却切在同一处。

TUI 只 `echo_user(原文)`。Reminder 不画成用户气泡。

常量放在 shell 会话代码里，不引入 Grok `xai-interjection-core`。

### 3.3 Turn / rewind / compact

- 仍是同一 `prompt_id` / running turn，不发 `TurnEnded`。
- `/rewind` picker 只列出带 `prompt_index` 的 User（opening user）；steer 不出现为独立槽。rewind 该 index 仍截到本轮 opening User 之前，steer 作为这轮后半段一起丢掉。
- compact 的「最后一条真实 User」= 最后一条 **`prompt_index.is_some()`** 的非 env User（本轮 opening User），**不是** steer。禁止 `rposition(User)` 把 `prompt_index == None` 当成骨架锚点。live JSONL 的开 turn 已走 `indexed_user`；改 `last_user_index` 时不要把仅用 `ConversationItem::user("…")` 当锚点的旧 compact 单测误改语义——那些夹具应改成 `indexed_user`，或测试显式覆盖「无 index 不是锚点」。
- **今日 `is_keepable_tail_item` / `select_working_tail` 只留 Assistant / ToolResult / Reasoning / BackendToolCall。** 只改 `last_user_index` 会把 steer User 和注入 reminder **丢掉**。必须同时把下列项算进 working tail（参与 16k 预算，可被 fit 丢掉，但不能在 assemble 时无声消失）：
  - 非 env、且 `prompt_index == None` 的 User（steer）
  - 注入用的 `SystemReminder`（内容以 `The user sent a message while you were working:` 开头）
- 这样注入后自动压缩：骨架锚点仍是 opening User（工具史还在 tail 里），steer 指令也还在 tail 里。
- 不增加 `max_turns`；steer 续跑不是新的 tool turn。

### 3.4 @ 提及

注入走与普通 prompt 相同的 `attach_mentions`（超限 / 二进制 / 拒绝仍 notice）。附件必须绑在**这条 steer User** 上。

今日 `apply_current_user_attachments` 取「同一 `prompt_index` 的最后一条 User」。Steer 的 `prompt_index` 为 None，若不改绑定逻辑，steer 的 `@` 会丢、或原附件绑错行。本功能必须按 User 身份绑定：

- 开 turn 时的附件 → 本轮 opening User（该 `prompt_index` 的第一条）
- steer 的附件 → **那条** steer User（按写入时的 item 身份，不靠 `prompt_index`）

这是本 spec 的一部分，不是跟进项。

### 3.5 取消与失败

| 操作 | 尚未 `push_item` 的注入条 |
| --- | --- |
| Ctrl+C（`drop_queue=true`） | 与等待队列一起 `Cancelled` |
| Send now / 只取消 running（`drop_queue=false`） | **不丢**。对**队列里每一条**（含没被选中的）清 `inject = false`；选中条移到队头，作为**普通新 turn** 立刻开（无信封）。禁止残留 `inject == true` 在下一轮 loop 顶被注入进这条新 turn |
| 本轮正常 Completed（注入槽已抽空） | 等待队列照旧 `start_next_queued` |
| `/new`、`/exit`、Shutdown | 未写入的等待 + 注入随会话丢掉 |

`push_item` 一旦成功，这条 User 已进对话；之后 cancel 只停后续 sample/工具，不撤回。该条 `respond_to` 在写入成功时丢弃（§2.2）。

同一安全点多条注入、中途 `push_item` 失败：

- 已经写入的 reminder+User **留下**
- 当前失败条：turn `Error`（与今日 user persist 失败相同）
- **尚未写出**的条目清 `inject`，放回等待队列（无信封），不丢

单条 reminder 或 User 落盘失败：同样 turn `Error`；尚未写出的回等待。`TakePendingSteers` 已经从 `queued` 拿走的条目，失败回退时 worker 发 `SessionCommand::Requeue { items, inject: false }`，不要让 worker 自己改 `queued`。

## 4. 设置、slash、快捷键、chrome

### 4.1 配置

`~/.nanobuild/config.toml` 顶层：

```toml
follow_up_behavior = "queue"   # 默认；或 "steer"
```

缺省或非法值 → `queue`。不新增 CLI / 环境变量。

`/steer` 用 `toml_edit` + `write_config_atomic`（与 `write_skills_disabled` 相同：只改这一项，其余 TOML 不动）。文件不存在则创建只含该项的文档。

进程内 `follow_up_behavior` 存在 session_ui，启动时从配置加载。

### 4.2 `/steer`

| 输入 | 结果 |
| --- | --- |
| `/steer` | 切换并写盘；toast |
| `/steer` 带参数 | `InvalidUsage`，usage：`/steer` |

Toast（`ephemeral_info`，不进 scrollback System 行）：

- 打开：`steer on · inject follow-ups mid-turn`
- 关闭：`steer off · queue until turn ends`

斜杠表：`/queue` 之后、`/exit` 之前。help：`Toggle mid-turn queue vs steer`。tab：`/steer `（与其它无参命令一样带尾空格，overlay 因空格关闭）。

### 4.3 快捷键

| 键 | 行为 |
| --- | --- |
| Enter | 空闲发送；运行中跟设置走 |
| Ctrl+Enter、Ctrl+O | 空闲与 Enter 相同；运行中强制注入；空 composer 提升队头；队列卡提升选中行 |
| Shift+Enter / Alt+Enter | 换行，不发送 |

Help Keyboard：

- 新增：`Ctrl+Enter / Ctrl+O` → `steer into current turn`
- Enter 改为：`submit; queue or steer while turn running`

### 4.4 Footer / 队列卡 / status / README

Footer：`queued N` 照旧（N=0 不写）。仅 steer 模式加 `· steer`，例如 `grok-4 · default · steer · queued 2`。默认 Queue **不**写 `· queue`。窄宽度：现有压缩 footer，保留顺序为 model → permission → `steer` → `queued N`。

队列卡 footer：

- 正常：`↑/↓ · j/k reorder · e edit · d delete · Enter send now · Ctrl+Enter steer · Esc`
- 窄：`Enter send · Ctrl+Enter steer · Esc close · ↑↓ · j/k · e · d`

`/status` 增加一行 `follow-up`：`queue` 或 `steer`。

README（中英）：turn 中 Enter 默认入等待队列且不立刻画用户气泡；`/steer` 切模式并写配置；Ctrl+Enter / Ctrl+O 注入当前 turn。队列卡按键表补 Ctrl+Enter steer。

不做：第一次排队的 send-now 教学 toast；Grok 式设置弹窗。

## 5. Echo 去重

| 路径 | 何时 `echo_user` |
| --- | --- |
| 空闲提交 | `handle_line` 立刻 echo（今日行为） |
| 运行中提交（prompt 或 skill） | **不** echo |
| 等待条被 `start_turn` | 事件（`prompt_id` + 原文；skill 带 name）→ `echo_user` / `echo_skill_user` |
| 注入 `push_item` 成功 | 事件（`prompt_id` + 原文）→ `echo_user`（含从技能行提升的原文） |

TUI 按 `prompt_id` 去重，避免空闲路径若也发了 start 事件会画两次。`begin_turn`：空闲提交且当时不 busy 时与今日相同；等待条轮到时按现有「队列非空才开下一轮时钟」；注入不 `begin_turn`、不重置 worked 时钟。

建议事件名（实现可合并，语义要有）：`PromptStarted { prompt_id, text, skill_name: Option<String> }`（等待条开 turn）、`PromptSteered { prompt_id, text }`（注入成功）。`PromptQueueState` 仍广播整队（含 `inject`）。

## 6. 边界

- **busy：** `queued` 含注入条，`queue.busy()` 仍为真。`/compact`、`/rewind`、`/model`、skill enable 等继续拒绝。`/steer` 可在 busy 时切换。
- **权限卡：** 工具批次未结束，不是安全点。Steer 只进队。y/a/w/n 仍有效。Ctrl+Enter / Ctrl+O 在权限卡上是 noop。
- **Compact：** 压缩过程中不注入；压完 loop 顶再取。注入后的下一次 sample 走现有预采样闸。骨架锚点仍是 opening User（§3.3）。
- **队列卡 vs 输入框：** 卡开着时输入框不收键；Ctrl+Enter 只 `QueueSteer` 选中行。Steer 模式不改变卡内 Enter = Send now。
- **重复提交：** 一条不会既等待又注入。已 `inject` 的行再 Ctrl+Enter：noop。
- **空白：** 与今日一样不发送。空 composer 的 Ctrl+Enter 只提升队头。
- **Headless `-p`：** 单发，无中途第二句。配置仍可读。
- **NullView：** 运行中提交不 echo；队列非空时 `/queue` 仍按到达序打印 `1. {preview}`（与今日相同，不另打 `steer` 标签）。无交互键。

## 7. 测试

### 7.1 Harness（`turn_loop` / compact / mentions）

- 运行中普通 Enter：等 `Completed` 再开下一轮；当前 sample 的请求里没有第二句 User。
- 工具批次结束后才注入；流式中和 tool 执行中不注入。
- 无 tool 的最终回复：先落盘助手，再注入，再 sample，而不是立刻 `Completed`。
- `Empty` / `StationarityEnded` / `MaxTurnsReached`：有待注入则先注入再 continue，不直接结束。硬停检查在取出之后。
- 注入成功后 identical tool-call 计数清零；同一工具再空转才重新累加。
- 同一安全点两条 steer：两条 User + 两条 reminder，一次 sample，正文不合并。
- 第二条 persist 失败：第一条留下，turn Error，未写的回等待。
- 注入条的 `respond_to` 立即断开（RecvError），running 的 oneshot 仍在本轮真正结束时回复。技能行注入不发 `SkillInvocationUpdated`。
- Ctrl+C `drop_queue`：等待 + 未写入注入都 `Cancelled`。
- Send now / `drop_queue=false`：队列里**所有**剩余条目 `inject == false`；选中条无信封开新 turn；下一轮 sample 不得出现未选中的 steer 信封。
- 中途 skill：busy 时不 `echo_skill_user`；`PromptStarted` 才画 skill 气泡。
- 原 turn 的 `@` 仍附在 opening User；steer 的 `@` 附在 steer User。
- 注入后 compact：骨架 last User 仍是 opening User；steer User 与注入 reminder 出现在 working tail（`select_working_tail` 不得丢它们）。
- rewind picker 不出现 steer 行；同 index 不会变成两行。

### 7.2 TUI / session_ui / config

- 运行中 Enter：不 `echo_user`，footer `queued N`，面板看得到。
- 轮到 / 注入后才出现用户气泡。
- `/steer` 写 `follow_up_behavior`、toast、footer `· steer`；再一次回到 queue；非法 toml 回落 `queue`；写回保留文件其它键。
- Ctrl+Enter 与 Ctrl+O：有字进注入；空输入提升队头；面板提升选中行。
- 队列卡：裸 Enter 仍 Send now（会取消 turn）；Ctrl+Enter 不触发 Send now；Ctrl+O 不是 noop。
- 权限卡：Ctrl+Enter / Ctrl+O 不确认、不注入。slash/@ overlay 不触发注入。队列卡不吞这两键。
- Help、队列 footer、`/status` 文案。
- `mid_turn_can_submit` 仍为 true（运行中可提交，只是不 echo）。

不测：combine follow-ups、leader/ACP、教学 toast。

## 8. 实现落点（供后续 plan，不在本文展开任务切分）

- `crates/nanobuild/src/config.rs`：读/写 `follow_up_behavior`
- `crates/nanobuild/src/input.rs`、`tui/slash.rs`：`/steer`、Help
- `crates/nanobuild/src/session_ui/commands.rs`：运行中不 echo、投递 `inject`、空 Ctrl+Enter 提升队头
- `crates/nanobuild/src/tui/app.rs`、`overlays/queue.rs`、`overlays/mod.rs`、`render.rs`：键、footer、面板标记；卡内 Ctrl+Enter ≠ Send now；Ctrl+O 绕过 `overlay_blocks_modified_char`
- `crates/shell/src/session/commands.rs`、`actor.rs`、`events.rs`：`Prompt.inject`、`QueueSteer`、`TakePendingSteers`、`Requeue`、队列广播、start/steer 事件
- `crates/shell/src/session/turn.rs`、`mentions.rs`：安全点（含 Empty / stationarity / max turns）、信封、附件绑定、注入后复位 stationarity
- `crates/chat/src/compact.rs`：`last_user_index` 忽略 `prompt_index == None`；`is_keepable_tail_item` / `select_working_tail` 保留 steer User 与注入 reminder
- `README.md` / `README.zh-CN.md`

现有队列卡 spec 的 Send now / Ctrl+C / `e`/`d`/`j`/`k` 仍然有效；本文覆盖「Enter 默认排队不 echo」和 Steer 注入。
