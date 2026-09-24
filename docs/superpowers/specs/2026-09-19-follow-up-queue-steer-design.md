# nanobuild follow-up：Queue 与 Steer

日期：2026-09-19  
状态：主体已落地。2026-09-22 修订待实现。
范围：Turn 进行中的 follow-up 默认排队；可持久化切到 Steer；Ctrl+Enter / Ctrl+O 在下一个安全点注入当前 turn（不取消）。修正排队时立刻 `echo_user` 的观感。  
参考：Grok `FollowUpBehavior`（默认 queue）与 mid-turn interjection；本仓 `crates/shell/src/session/actor.rs`、`turn.rs`、`events.rs`；`crates/nanobuild/src/session_ui/commands.rs`、`tui/overlays/queue.rs`。  
姊妹 spec：`2026-09-11-tui-queue-pane-design.md`（`e`/`d`/`j`/`k`、Send now、Ctrl+C 丢队）；`2026-09-20-queue-pane-unfocused-auto-show-design.md`（入队自动亮、Unfocused 不抢 composer）；`2026-09-20-queue-inline-list-design.md`（Codex 式轻量列表）。本文改的是「Enter 进哪条通道、何时 echo、如何注入」。Send now 取消语义保持队列 spec。  
不抄：Grok 本地/服务双队列、combine follow-ups、ACP/leader、第一次排队教学 toast、设置弹窗、`<user_query>` 包装。  
修订：TUI 列表不再画 `skill` 旁注；`steer` / `steering` 着色见 `2026-09-21-tui-queue-list-color-design.md`。`QueuedKind::Skill`、中途 skill 只等待仍以本文为准。  
修订（2026-09-22）：运行中、composer 为空时 Enter 与 Ctrl+Enter / Ctrl+O 都是 Send now **队头**（取消当前 turn）。有正文的 Ctrl+Enter / Ctrl+O，以及 Steer 模式下有正文的 Enter，把新消息插在 steer / steering 前缀之后、普通等待行之前。列表聚焦时 Enter 仍 Send now 选中条；列表上的 Ctrl+Enter / Ctrl+O 改为 noop，不再 `QueueSteer`。聚焦 footer 去掉 `Ctrl+Enter steer`。`/skill` 始终追加到队尾且不注入。编辑中的 Enter / Ctrl+Enter 仍以 `2026-09-21-queue-edit-in-place-design.md` 为准。  
修订：TUI Ctrl+C 改为 `drop_queue: false`（清 inject、留队列、不开下一句），见 `2026-09-21-tui-ctrl-c-keep-queue-design.md`。合并优先级与 `/exit` 的 `drop_queue: true` 仍以本文为准。  
修订：普通 Ctrl+C 改为 `drop_queue: true` 且 `quiet_drop`，全文拼回 composer，见 `2026-09-22-tui-ctrl-c-restore-queue-design.md`。`/exit` 的丢队与合并优先级仍以本文为准。  
修订：`/settings` 的 Follow-up behavior 与 `/queue`、`/steer` 同一状态，见 `2026-09-23-tui-settings-design.md`。本文仍不做 Grok 那份完整设置目录。  
修订：Prompt、steer 和 skill 调用的载荷带上 `images`。通道、插入位置仍以本文为准，skill 调用仍不注入。见 `2026-09-24-image-input-design.md`。

## 1. 目标与架构

**Goal：** Turn 还在跑时，用户可以排队下一条，也可以在不取消当前工具/采样的前提下把一句话注入本轮。默认 Queue。空闲发送不变。

今日缺口：actor 已 FIFO 排队到 turn 结束，但 `handle_line` 立刻 `echo_user`，看起来像已经发出去；没有安全点注入（Grok/Codex Steer）。

**两条通道，一条 FIFO：** 等待和注入不是两个 deque 再拼接，而是 actor 同一 `VecDeque` 上的 `inject_target: Option<TurnKey>` 标记。`TurnKey` 至少含 running `prompt_id` 与 actor turn generation；不能只存 `bool`，否则当前 turn 完成边界上的晚到 steer 会误入下一 turn。lease 只原地标记行、不从 deque 取走，所以失败/取消只需原地清标记，不存在 append/requeue 顺序问题；`j`/`k` 在无活动 lease 时仍可跨类重排。

| 通道 | 何时进 | 何时出 | transcript |
| --- | --- | --- | --- |
| 等待（`inject_target == None`） | 运行中 + Queue 模式 + Enter | 当前 turn **整轮结束** 后 `start_next_queued`（已有）。`queue_edit_hold` 期间跳过，保存或放弃后再开；见 `2026-09-21-queue-edit-in-place-design.md` | 该条真正 `start_turn` 时才 `echo_user` |
| 注入（`inject_target == Some(current_turn)`） | 运行中、composer 有正文：Steer 模式 Enter，或 Ctrl+Enter / Ctrl+O。`/skill` 除外，见 §2.6 | 目标 turn 的下一个安全点 | 注入原子写入成功时才 `echo_user` |

空闲时 Enter 与 Ctrl+Enter / Ctrl+O 都立刻 `start_turn`，无信封。运行中且 composer trim 后为空：Enter 与 Ctrl+Enter / Ctrl+O 都是 Send now 队头，不是 `start_turn`，也不是注入（§2.3）。正在 `e` 编辑排队行时除外：composer Enter 是 `QueueEdit`，不是新的空闲 `Line`，也不能再入队一句新的；编辑中的空 Enter 仍 noop。slash/@ 下拉开着时 Enter 仍是补全/命令。

**组件**

| 组件 | 职责 |
| --- | --- |
| TUI / session_ui | 运行中提交不乐观 echo；保存 actor 通过 `PromptQueueState.running_key` 发出的当前 `TurnKey` capability，Steer 命令原样带回；`/steer` 写配置 |
| session actor | **唯一**持有 `queued`、completion oneshot 与 steer lease；仅当命令的 `expected_target` 与自己的 running `TurnKey` 完全相等且仍开放时才绑定；活动 lease 未 resolve 时延迟同 target 的 cancel / Send now / finish 终态切换 |
| turn worker | 安全点发 `LeasePendingSteers { target }`；只拿可复制的 payload 与 `lease_id`，不拿队列项/oneshot。RAII guard 记录已经原子持久化的 prompt id；在正常结束、取消、panic、drop 时都发幂等 `ResolveSteerLease` |
| chat actor | 提供 `[SystemReminder, User]` 的原子 batch 写入；失败时两条都不可见，不允许孤立 reminder |
| turn loop | 工具批次结束后、下一次 sample 前、正常完成前注入；取消/终止错误不注入，由 actor 在 finish 时把目标 steer 降级为普通等待 |
| finish handshake | actor 处理 `TurnFinished(target)` 时先关闭该 `TurnKey` 的 steer admission；若仍有活动 lease，记录 pending finish，等 `ResolveSteerLease` 区分已持久化/未持久化条目；随后清掉晚到 steer 的 target，再 `start_next_queued` |

**明确不做**

- 连续 follow-up 合并成一条 prompt
- Steer 技能展开（中途 skill 默认只等待；见 §2）
- 打断正在进行的 `drain_sample` / `execute_tool_calls` / `compact_chat`
- CLI 旗标或 `NANOBUILD_*` 环境变量
- 常驻 transcript 队列预览条（仍只走输入框上方轻量列表）

## 2. 路由

### 2.1 空闲

没有 running turn、composer 有正文：Enter 与 Ctrl+Enter / Ctrl+O 都立刻 `start_turn`。composer 清空。仍立刻 `echo_user`（与今日空闲路径相同）。没有 running 且 composer trim 后为空：不发送，也不 Send now。

### 2.2 Turn 正在跑，composer 有内容

| 操作 | Queue 模式（默认） | Steer 模式 |
| --- | --- | --- |
| Enter | `inject_target == None`，等本轮结束后当下一轮 | 携带 UI 最后收到的 `expected_target`；actor 校验等于当前 `TurnKey` 后绑定，下一个安全点注入本轮 |
| Ctrl+Enter / Ctrl+O | 同样携带并校验 `expected_target` | 同样携带并校验 `expected_target` |

Composer 清空。transcript 先不画用户气泡。条目出现在队列面板；注入条目标 `steer`。

新的 `SteerCurrent` 不追加到队尾。插入下标取这两个位置里更靠后的那个：从队头数，第一条「未 lease 且 `inject_target == None`」的普通等待行；没有这种行则用队尾。以及最后一条 `lease_id.is_some()` 的下一格；没有 leased 行则用 0。已在队列里的条目不因这次提交而改标记或挪位。

因此新 steer 尽量排在普通等待行前面，但绝不会插到已经 lease 的行前面。`j`/`k` 把普通行排到某条尚未 lease 的 steer 前面时，新 steer 停在那条普通行前，不越过它去归并更后面的、尚未 lease 的 steer。编辑中的 Ctrl+Enter 不挪位，所以 leased 行可以不在队头；这时普通行若排在 leased 行前面，新 steer 改插到最后一条 leased 行之后。整队都已是 steer 或 steering 时，插入下标就是队尾。

`SessionCommand::Prompt` 增加 `route: FollowUpRoute::{Queue, SteerCurrent { expected_target: TurnKey }}`。`SkillPrompt` 始终 `Queue`，并且始终 `push_back`（中途 skill 只等待，不进 steer 前缀）。actor **不读** `follow_up_behavior`。UI 带回的 key 只是不可伪造新目标的 capability：actor 必须用自己的 running 状态校验它，绝不能因为命令处理时已经换到 B 就把原本针对 A 的输入重绑到 B。key 缺失、closed 或不匹配时，带正文的 Prompt 降级为普通等待并 `push_back`（若已 idle 则普通开 turn）；`QueueSteer` 保持原行不变并 noop。设置只活在 session_ui。

注入成功后该条的 `respond_to` 必须正常发送 `TurnOutcome::Steered { target_prompt_id }`；禁止通过丢 sender / `RecvError` 表示成功。`RecvError` 仍只表示 actor 异常退出。本轮仍由 running 那条 oneshot 在真正 `TurnEnded` 时回复。禁止对注入条发送 `Completed`，也禁止把 `Steered` 放进 `SessionEvent::TurnEnded`；headless/transcript 等穷举匹配要显式处理这个“只用于 prompt completion”的变体。技能行见 §2.6。

### 2.3 Turn 正在跑，composer 为空

| 操作 | 行为 |
| --- | --- |
| Enter | 有 running、列表 **Unfocused**、不在 `e` 编辑：Send now **队头**。取消当前 turn，**不** `fail_queue`；按 §2.5 清掉整队针对旧 turn 的 `inject_target`，队头按今日 `QueueSendNow` 立刻开（Skill 行仍是 Skill）。队头已 lease 时走同一条 Send now 门控。Steer 模式开着也是 Send now，不是注入。队列空或没有 running：noop，不另开一轮。列表 **Focused** 时 Enter 是 Send now **选中条**（§2.4），不是队头。正在 `e` 编辑：空 Enter noop |
| Ctrl+Enter / Ctrl+O | 只在 composer 收键时与本表的空 Enter 相同：Send now 队头，不再 `QueueSteer` 队头。列表 **Focused** 时这两键是 noop（§2.4），不是 Send now 选中条，也不是 Send now 队头。正在 `e` 编辑时不走本表，见 `2026-09-21-queue-edit-in-place-design.md` |

权限卡、slash / `@` 下拉，以及 Help、status、model 等已经吃掉按键的叠层：空 Enter 与 Ctrl+Enter / Ctrl+O 都不是 Send now 队头。队头是 Skill 时，Send now 仍走今日 `QueueSendNow`，请求保持 Skill，不改成普通 Prompt。

### 2.4 队列面板

打开：运行中入队自动 VisibleUnfocused（不抢 composer）；`/queue` 或空输入 ↑ 为 VisibleFocused。按键（仅 Focused；Unfocused 键进输入框）：

| 键 | 行为 |
| --- | --- |
| `d` | 删除选中（等待或尚未 lease 的注入都从这一条队列拿走） |
| `e` | 取回 composer（同上，尚未 lease 的注入一并撤回） |
| `j` / `k` | 按当前 deque 顺序重排整队（等待与注入混排）；任一 lease 活动时暂时 noop |
| Enter（无 Ctrl） | Send now：取消 running，**不** `fail_queue`；选中条移到队头并作为**普通新 turn** 立刻开（无信封）。按 §2.5 清掉整队针对旧 turn 的 `inject_target`，选中条不会再安全点插入。Steer 模式开着也是 Send now，不是注入 |
| Ctrl+Enter | noop。必须在裸 `KeyCode::Enter` 之前拦住：该键不看修饰键，不拦就会变成 Send now |
| Ctrl+O | noop。必须在 `overlay_blocks_modified_char` **之前**处理：该守卫会吞掉 `Ctrl+Char` |
| Esc | 回到 Unfocused（列表仍在） |

队列列表 **Focused** 时 composer 不收键；Ctrl+Enter / Ctrl+O 不作用于选中行。**Unfocused** 且有 running、不在编辑时，空 Enter 与空 Ctrl+Enter / Ctrl+O 都是 Send now 队头。见 `2026-09-20-queue-pane-unfocused-auto-show-design.md` 与 `2026-09-20-queue-inline-list-design.md`。

面板顺序 = actor 当前 deque 顺序。`QueuedPromptView` 增加 `inject: bool`（由 `inject_target.is_some()` 派生）与 `leased: bool`。行标记：`inject` 时标 `steer`；lease 后的极短窗口标 `steering`。leased 行不可 `d`/`e`/Send now/重复 steer；只要任一行 leased，整队 `j`/`k` 暂停，防止已复制 payload 的顺序与 UI 顺序分叉。锁定必须由 actor 再校验，不能只靠可能落后的 UI view。仅 skill 且未注入时标 `skill`；同时是 skill 又强制注入时只标 `steer`（注入走 `original_input` 原文，本轮不再 skill 展开）。

### 2.5 FIFO 与插队

- 强制 Steer 不把等待条目提前开成下一轮。
- 它只把「这一条」绑定到当前 `TurnKey`，并按 §2.2 插在 steer / steering 前缀之后；其余 `inject_target == None` 仍等本轮（含注入后的续跑）全部结束，相对顺序不变。
- 同一安全点 `LeasePendingSteers { target }` lease **当时所有绑定该 target** 的条目（穿过夹在中间的等待项），按当前 deque 顺序各写一组 reminder+User，然后 **一次** sample。不把正文合并。
- 无 running 时 `QueueSteer` 忽略；`expected_target` 已关闭或与当前 running 不同也忽略，不得重新绑定到新 turn。
- Send now 仍是插队：取消当前 turn；按 §3.5 先挂起终态、等待活动 lease resolve，并**清掉整队针对旧 target 的 `inject_target`**，选中条作为普通新 turn。其余条目保留为等待。

### 2.6 中途 skill

`/skill` 与技能 slash 只进等待队列（`inject_target == None`），并且始终 `push_back` 到队尾。Ctrl+Enter / Ctrl+O 与 Steer 模式都不把新的 skill 提交插进 steer 前缀，也不在本轮做 skill 展开。列表聚焦时不再对选中的技能行 `QueueSteer`。正在 `e` 编辑的那一行按 `2026-09-21-queue-edit-in-place-design.md`：Ctrl+Enter 保存后 `QueueSteer` 这一行（技能行走 `original_input`），行留在原下标。

今日 `submit_skill_turn` 在 `queue.busy()` 时仍立刻 `echo_skill_user`。必须改成和普通 prompt 一样：运行中提交 **不** echo；该 skill 真正 `start_turn` 时再 `echo_skill_user`（`PromptStarted` 带 skill 名）。注入技能行走原文，用 `echo_user` / `PromptSteered`，不画 skill 卡片。

技能尚未 `start_turn`，注入时 **不要**走 `complete_queued` 的 `SkillInvocationUpdated` Failed/Cancelled（队列里的 skill 从未出现在 transcript）。原子写入成功后正常回复 `TurnOutcome::Steered`。`d` / `QueueTake` 才是 Cancelled。`e` 原位保存（`QueueEdit`）不 Cancelled，Skill 行仍是 Skill（`name` 不变）。见 `2026-09-21-queue-edit-in-place-design.md`。

### 2.7 Overlay

权限卡、slash/@、Help/status/model 等 modal **不**把 Ctrl+Enter / Ctrl+O 当成注入。队列列表聚焦时这两键也不是注入，而是 noop（§2.4）。

权限卡今日 `KeyCode::Enter` 不看 Ctrl，Ctrl+Enter 会走 **确认允许**。必须改成：权限卡上 Ctrl+Enter 与 Ctrl+O 都是 **noop**（不确认、不拒绝、不注入）。Ctrl+O 已会被 `overlay_blocks_modified_char` 吞掉；Ctrl+Enter 要在 `submit_selection` 之前拦掉。

Ctrl+M 仍是 Enter（现有 TTY 测试），不能当 steer。

### 2.8 `/steer`

无参数开关：`queue` ↔ `steer`，写回 `follow_up_behavior`。带参数 → `InvalidUsage`，usage：`/steer`。

已在队列里的条目不因切换而改 `inject`。之后新的 Enter 才跟新设置走。busy 时也可以切设置。

## 3. 安全点与信封

### 3.1 何时注入

当前 sample 和当前工具批次都结束后再看注入槽。worker 只通过 `LeasePendingSteers { target }` 向 actor 申请 lease，自己不持有队列项与 completion oneshot。actor 把原条目留在 deque 原位置并保留所有权，worker 只拿 `SteerPayload { prompt_id, text }` 副本。

取出之后、写入之前的顺序：

1. **Loop 顶、stationarity 硬停 return 之前。** 有待注入则 lease、原子写入、resolve lease，再 `continue`；禁止硬停把未注入的 steer 吃掉。
2. 工具批次 `Continue` 之后、下一次 sample 之前（含 compact 成功后回到 loop 顶，走同一套 loop 顶逻辑）。
3. 模型返回最终文本、本来要 `Completed` 时：助手文本照常落盘，**不要结束 turn**；注入后再 `continue`。
4. 其它可继续的正常边界同样：`Empty`、`StationarityEnded`、`MaxTurnsReached` 在 `return` 前先 lease 注入；有货则写入再 `continue`。`MaxTurnsReached`：这次注入续跑不增加 `tool_turn_count`；若注入后的下一轮还要跑工具，再按上限结束。

**不注入：** `drain_sample` 流式中、`execute_tool_calls` 进行中（含权限卡等待）、`compact_chat` 进行中、`Cancelled`、persist `Error`、sampler/provider/tool terminal `Error`。这些期间只把条目标进队列；turn finish 时 actor 按 §3.5 降级为普通等待，不能悄悄绑定到下一 turn。Codex 的 terminal-error 路径同样保留 pending input，而不是把它误当本轮已消费。

**最终 admission 关闭：** worker 的最后一次空 lease 不是完成屏障。actor 收到 `TurnFinished(target)` 时必须先：

1. 将该 `TurnKey` 标记为 closed，之后携带该 expected target 的 `SteerCurrent` / `QueueSteer` 不得再绑定任何 turn；
   同时立刻广播 `PromptQueueState.running_key = None`（`busy` 仍可因 pending finish/lease 为 true），让 UI 后续输入直接走普通 Queue；
2. 若该 target 仍有活动 lease，只记录 pending finish，**不得**直接回滚、回复 running oneshot 或启动下一 turn；worker guard 必须先用 `ResolveSteerLease` 报告其中哪些 batch 已经持久化；
3. resolve 时移除并正常回执已持久化条目，未持久化条目清 target 后留在 deque 原位置；
4. 将队列中仍指向该 target 的晚到、未 lease steer 清为普通等待；
5. 所有 lease 已 resolve 后才发送 `TurnEnded`、回复 running oneshot、`start_next_queued`。

这样 final drain 与 `TurnFinished` 之间到达的消息最多降级为下一轮；已经写进 chat、但 actor 尚未确认的消息也不会因 finish 竞态被重复排队。

注入写入成功后 **复位** `identical_tool_calls`（新指令重新计数）。不增加 `max_turns` / `tool_turn_count`。

### 3.2 写入对话

nanobuild User 没有 `<user_query>` 包装，这里也不加。一次注入通过 chat actor 的**单个原子 batch**写两条：

1. `SystemReminder`，内容固定为：

   ```
   The user sent a message while you were working:

   Make sure to complete any unfinished tasks from previous turns.
   ```

2. `User`：composer **原文**（与普通 prompt 相同）。`prompt_index = None`，`interjection = true`，不占 rewind 槽（`rewind_picks_from_items` 用 `prompt_index?`，会跳过）。禁止复用当前 turn 的 index：否则 picker 会出现两行、preview 不同，truncate 却切在同一处。

`UserItem.interjection` 是 `#[serde(default, skip_serializing_if = "is_false")]` 的显式内部标记；旧 JSONL 缺字段时为 `false`。不能再用 `prompt_index == None` 推断 steer，因为旧版本真实 User 也没有 index。

batch 必须 all-or-nothing：任一条持久化失败时，内存与 JSONL 都不出现 reminder/User；guard resolve 时当前条与尚未提交条目一起恢复普通等待。实现可用 chat actor 原子 rewrite/事务命令；禁止在 shell 连续调用两次独立 `push_item` 冒充 batch。

后端能力要显式分支：`ChatPersistence::File` 先构造完整 `next_items`，用现有临时文件 + rename 的 atomic rewrite 成功后再替换内存；`ChatPersistence::Injected(AsyncWrite)` 无法回滚部分写，必须在写任何字节、改任何内存前返回 `AtomicBatchUnsupported`。不得用一次 `write_all` 假装事务（错误时仍可能只写一部分）。该错误按 persist Error 结束当前 turn，lease 中未持久化行安全降级等待。

TUI 只 `echo_user(原文)`。Reminder 不画成用户气泡。

常量放在 shell 会话代码里，不引入 Grok `xai-interjection-core`。

### 3.3 Turn / rewind / compact

- 仍是同一 `prompt_id` / running turn，不发 `TurnEnded`。
- `/rewind` picker 只列出带 `prompt_index` 的 User（opening user）；steer 不出现为独立槽。rewind 该 index 仍截到本轮 opening User 之前，steer 作为这轮后半段一起丢掉。
- compact 的「最后一条真实 User」= 最后一条非 env 且 `interjection == false` 的 User；当前 opening User 通常带 `prompt_index`，旧 JSONL 的真实 User 虽然 `prompt_index == None`，仍然是合法锚点。禁止用 index 是否存在推断消息种类。
- **今日 `is_keepable_tail_item` / `select_working_tail` 只留 Assistant / ToolResult / Reasoning / BackendToolCall。** 只改 `last_user_index` 会把 steer User 和注入 reminder **丢掉**。必须同时把下列项算进 working tail（参与 16k 预算，可被 fit 丢掉，但不能在 assemble 时无声消失）：
  - 非 env、且 `interjection == true` 的 User（steer）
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

lease 的线性化点是 chat actor 对 reminder+User 原子 batch 的持久化 commit。为跨过“chat 已 commit、session actor 尚未收 commit 命令”的窗口，session actor 对持有活动 lease 的 target 使用 **pending transition**：先关闭 admission 并触发 worker cancel，但在 lease resolve 前不销毁队列项、不回复 completion oneshot、不启动下一 turn。

`SteerLeaseGuard` 持有 `persisted_prompt_ids`。每个 batch 成功返回后必须在任何下一次 `.await` / cancellation check 之前把该 id 记入 guard；guard 的正常路径与 `Drop` 都发送同一条幂等命令：

```text
ResolveSteerLease { lease_id, persisted_prompt_ids, reason }
```

actor 对 `persisted_prompt_ids` 移除队列项、回复 `TurnOutcome::Steered`、发 `PromptSteered`；其余 lease item 按 pending transition 取消或清 target 回到普通等待。重复/迟到 resolve 是 noop。禁止 guard 一律 rollback 整个 lease，否则 batch commit 后的 cancel/panic 会造成历史已有 User、队列又重跑一次。

`reason` 只取 `Completed | Cancelled | PersistenceError | WorkerDropped`，用于诊断和“没有 pending transition 时把未持久化行原地降级等待”的 fallback；它不能推翻 `persisted_prompt_ids` 事实，也不能覆盖更高优先级的 pending transition。

同一 target 在等待 resolve 时可能继续收到命令。`PendingTurnTransition` 必须按固定优先级单调合并：Shutdown/Delete > `Cancel { drop_queue: true }` > QueueSendNow > `Cancel { drop_queue: false }` > terminal Error > normal finish；同级保留先到命令。高优先级可覆盖低优先级，反向不可降级，避免 actor 因 mailbox/select 时序选择不同结局。

| 操作 | lease resolve 后的结果 |
| --- | --- |
| Ctrl+C（`drop_queue=true`） | actor 先把 cancel 记为 pending 并触发 worker cancel；已持久化条目仍 `Steered`，其余 lease item 与等待队列都 `Cancelled`；完成后才结束 running turn |
| Send now / 只取消 running（`drop_queue=false`） | actor 先记 pending Send now 并触发 worker cancel；已持久化条目仍 `Steered`，其余 lease item 清 target、留在 deque 原位置；对**队列里每一条**清旧 target，选中条作为普通新 turn 开始（无信封） |
| 本轮正常 Completed / terminal Error | 关闭 admission；已持久化条目仍 `Steered`，未持久化与晚到条目降级普通等待；所有 lease resolve 后才完成 finish handshake |
| `/new`、`/exit`、Shutdown | 先触发 worker cancel 并 resolve 活动 lease；已持久化条目保留，未写入等待项按现有会话关闭语义取消/丢弃 |

同一安全点多条注入、中途 batch 失败：

- 已 commit 的 reminder+User **留下**，对应 lease item 正常 `Steered`
- 当前 batch 失败：两条都不可见；当前条与尚未提交条全部 rollback
- 未持久化条目原地清 `inject_target`，留在等待队列（无信封），不丢、不 append 到队尾

chat batch 任一落盘失败：turn `Error`；guard resolve 已持久化集合，当前失败条及后续条目恢复为普通等待。若 worker 被 cancel、panic 或 drop，RAII guard 仍发送同一种 resolve；即使该命令与 `TurnFinished` 交错，actor 也以 pending transition 等它完成，不能先回滚整 lease。

取消语义按 batch commit 线性化：

- Ctrl+C / Send now 在 batch commit 前被 worker 观察到：该条不写入，resolve 后按表格取消或转普通等待。
- batch commit 先发生：guard 报告该 id 为 persisted；即使取消命令先被 session actor 处理，该条最终也必须 `Steered`，取消只阻止后续 sample/工具，不撤回已提交历史。

## 4. 设置、slash、快捷键、chrome

### 4.1 配置

`~/.nanobuild/config.toml` 顶层：

```toml
follow_up_behavior = "queue"   # 默认；或 "steer"
```

缺省或非法值 → `queue`。不新增 CLI / 环境变量。

`/steer` 用 `toml_edit` + `write_config_atomic`（与 `write_skills_disabled` 相同：只改这一项，其余 TOML 不动）。文件不存在则创建只含该项的文档。

进程内 `follow_up_behavior` 存在 session_ui，启动时从 `AppConfig` 经 `SessionUiOptions` → `run_session_ui_with_input_options` → `run_session_loop_with_max_turns` 显式传给 `SessionRuntime`。不能只传 `config_path` 后在 UI 内重新解析一份配置；测试/嵌入式入口用 `Queue` 默认值。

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
| Enter | 空闲发送；运行中且有正文时跟设置走；运行中且 composer 为空、列表未聚焦、不在编辑时 Send now 队头 |
| Ctrl+Enter、Ctrl+O | 空闲与 Enter 相同；运行中且有正文时强制注入（插在 steer 前缀后）；运行中且 composer 为空时 Send now 队头；队列列表聚焦时 noop |
| Shift+Enter / Alt+Enter | 换行，不发送 |

Help Keyboard：

- 新增：`Ctrl+Enter / Ctrl+O` → `steer into current turn; empty sends queue head now`
- Enter 改为：`submit; queue or steer while turn running; empty sends queue head now`

### 4.4 Footer / 队列列表 / status / README

Footer：`queued N` 照旧（N=0 不写）。仅 steer 模式加 `· steer`，例如 `grok-4 · default · steer · queued 2`。默认 Queue **不**写 `· queue`。窄宽度：现有压缩 footer，保留顺序为 model → permission → `steer` → `queued N`。

队列列表 Focused footer：

- 正常：`↑/↓ · j/k reorder · e edit · d delete · Enter send now · Esc back`
- 窄：`Enter send · Esc back · ↑↓ · j/k · e · d`

Esc 只取消聚焦，不是关列表。

`/status` 增加一行 `follow-up`：`queue` 或 `steer`。

README（中英）：turn 中有正文的 Enter 默认入等待队列且不立刻画用户气泡；`/steer` 切模式并写配置；有正文的 Ctrl+Enter / Ctrl+O 注入当前 turn。运行中空 Enter / 空 Ctrl+Enter 是 Send now 队头。队列列表 Enter 仍是 Send now 选中条，footer 不写 Ctrl+Enter。

不做：第一次排队的 send-now 教学 toast；Grok 式设置弹窗。

## 5. Echo 去重

| 路径 | 何时 `echo_user` |
| --- | --- |
| 空闲提交 | `handle_line` 立刻 echo（今日行为） |
| 运行中提交（prompt 或 skill） | **不** echo |
| 等待条被 `start_turn` | 事件（`prompt_id` + 原文；skill 带 name）→ `echo_user` / `echo_skill_user` |
| 注入 batch 持久化 + lease resolve 成功 | `PromptSteered`（`prompt_id` + 原文）→ `echo_user`（含从技能行提升的原文） |

TUI 按 `prompt_id` 去重，避免空闲路径若也发了 start 事件会画两次。`begin_turn`：空闲提交且当时不 busy 时与今日相同；等待条轮到时按现有「队列非空才开下一轮时钟」；注入不 `begin_turn`、不重置 worked 时钟。

建议事件名（实现可合并，语义要有）：`PromptStarted { prompt_id, text, skill_name: Option<String> }`（等待条开 turn）、`PromptSteered { prompt_id, text }`（注入成功）。`PromptQueueState` 广播 `running_key: Option<TurnKey>` 与整队（含 `inject`/`leased`）；session_ui 只能回传这个 key，actor 负责最终校验。

## 6. 边界

- **busy：** `queued` 含注入条，`queue.busy()` 仍为真。`/compact`、`/rewind`、`/model`、skill enable 等继续拒绝。`/steer` 可在 busy 时切换。
- **权限卡：** 工具批次未结束，不是安全点。Steer 只进队。y/a/w/n 仍有效。Ctrl+Enter / Ctrl+O 在权限卡上是 noop。
- **Compact：** 压缩过程中不注入；压完 loop 顶再取。注入后的下一次 sample 走现有预采样闸。骨架锚点仍是 opening User（§3.3）。
- **队列列表 vs 输入框：** 仅 Focused 时输入框不收键；Unfocused 时输入框收键。Focused 时 Ctrl+Enter / Ctrl+O 是 noop，不发 `QueueSteer`。key 已过期时 actor 对仍会到达的 `QueueSteer` noop。Steer 模式不改变 Focused 列表内 Enter = Send now，也不改变空 composer 的 Send now 队头。
- **重复提交：** 一条不会既等待又注入。已绑定 `inject_target` 或已 lease 的行，编辑中的 Ctrl+Enter 再 `QueueSteer`：noop。Send now 清掉被发送那条的 `inject_target`，它只作为普通新 turn。
- **空白：** 有正文才入队或注入。运行中空 composer 的 Enter / Ctrl+Enter / Ctrl+O 是 Send now 队头；没有 running 时不发送。编辑中的空 Enter 仍 noop。
- **Headless `-p`：** 单发，无中途第二句。配置仍可读。
- **NullView：** 运行中提交不 echo；队列非空时 `/queue` 仍按当前队列顺序打印 `1. {preview}`（与今日相同，不另打 `steer` 标签）。无交互键。

## 7. 测试

### 7.1 Harness（`turn_loop` / compact / mentions）

- 运行中普通 Enter：等 `Completed` 再开下一轮；当前 sample 的请求里没有第二句 User。
- 工具批次结束后才注入；流式中和 tool 执行中不注入。
- 无 tool 的最终回复：先落盘助手，再注入，再 sample，而不是立刻 `Completed`。
- `Empty` / `StationarityEnded` / `MaxTurnsReached`：有待注入则先注入再 continue，不直接结束。硬停检查在取出之后。
- 注入成功后 identical tool-call 计数清零；同一工具再空转才重新累加。
- 同一安全点两条 steer：两条 User + 两条 reminder，一次 sample，正文不合并。deque 顺序是插入顺序：已有 steer 前缀时，新 steer 在前缀末尾、普通等待行之前。
- 队列是 `[steer A, 等待 B, 等待 C]` 时再 Ctrl+Enter 一条 D：顺序变成 `[A, D, B, C]`，只有 A 与 D 带 `inject_target`。A 已 lease 时 D 仍排在 A 后、B 前。
- 队列是 `[等待 B, leased A]` 时再插入 D：顺序变成 `[B, A, D]`。D 不插到 A 前面。
- 队列是 `[steer A, 等待 B, steer C]` 且都未 lease 时再插入 D：顺序变成 `[A, D, B, C]`。D 不越过 B 去跟 C 排在一起。
- `/skill` 在 Steer 模式或 Ctrl+Enter 下仍 `push_back` 且 `inject_target == None`，不插进前缀。
- 第二个 batch persist 失败：第一条留下；失败条 reminder/User 都不可见；失败条及未写条在 deque 原位置转回等待。
- 注入条的 `respond_to` 得到 `TurnOutcome::Steered { target_prompt_id }`，不得是 `RecvError`；running 的 oneshot 仍在本轮真正结束时回复。技能行注入不发 `SkillInvocationUpdated`。
- Ctrl+C `drop_queue`：覆盖 lease 后、batch 前取消，以及 batch commit 后、session actor resolve 前取消；前者未写条 `Cancelled`，后者已写条仍 `Steered`，不得重复排队。
- Send now / `drop_queue=false`：覆盖 lease 后、batch 前与 commit 后、resolve 前两种门控；已写条仍 `Steered`，其余条目 `inject_target == None`；选中条无信封开新 turn；下一轮 sample 不得出现未选中的旧 steer 信封。
- final drain 返回空之后、actor 收到 `TurnFinished` 之前到达 steer：降级为普通等待，不注入下一 turn。
- UI 在 A 运行时发出 steer，但 actor 先完成 A 并启动 B 才处理：`expected_target=A` 失配，Prompt 只能普通排队，`QueueSteer` 只能 noop；两者都不得绑定 B。
- sampler/provider/tool terminal Error 时已有 steer：保留并降级等待，不丢、不误注入。
- legacy JSONL User 无 `prompt_index` / 无 `interjection` 字段：compact 仍以最后真实 User 为锚点。
- 中途 skill：busy 时不 `echo_skill_user`；`PromptStarted` 才画 skill 气泡。
- 原 turn 的 `@` 仍附在 opening User；steer 的 `@` 附在 steer User。
- 注入后 compact：骨架 last User 仍是 opening User；steer User 与注入 reminder 出现在 working tail（`select_working_tail` 不得丢它们）。
- rewind picker 不出现 steer 行；同 index 不会变成两行。

### 7.2 TUI / session_ui / config

- 运行中 Enter：不 `echo_user`，footer `queued N`，面板看得到。
- 轮到 / 注入后才出现用户气泡。
- `/steer` 写 `follow_up_behavior`、toast、footer `· steer`；再一次回到 queue；非法 toml 回落 `queue`；写回保留文件其它键。
- Ctrl+Enter 与 Ctrl+O：有字进注入，并排在 steer 前缀之后；运行中空输入 Send now 队头，不 `QueueSteer`；没有 running 时空输入不发送。
- 队列列表：裸 Enter 仍 Send now 选中条（会取消 turn）；Ctrl+Enter 与 Ctrl+O 都是 noop，不触发 Send now。
- Unfocused、有 running、不在编辑：空 Enter 是 Send now 队头。编辑中空 Enter 仍不保存、不 Send now。
- 权限卡：Ctrl+Enter / Ctrl+O 不确认、不注入。slash/@ overlay 不触发注入。队列列表把这两键拦成 noop。
- Help、队列 footer、`/status` 文案。
- `mid_turn_can_submit` 仍为 true（运行中可提交，只是不 echo）。

不测：combine follow-ups、leader/ACP、教学 toast。

## 8. 实现落点（供后续 plan，不在本文展开任务切分）

- `crates/nanobuild/src/config.rs`：读/写 `follow_up_behavior`
- `crates/nanobuild/src/input.rs`、`tui/slash.rs`：`/steer`、Help
- `crates/nanobuild/src/session_ui/commands.rs`：运行中不 echo、投递 `inject`、空 Enter / 空 Ctrl+Enter Send now 队头；`SteerCurrent` 按前缀插入
- `crates/shell/src/session/actor.rs`：`enqueue_prompt` 对带 `inject_target` 的普通 Prompt 插在第一条普通等待行之前
- `crates/nanobuild/src/tui/app.rs`、`overlays/queue.rs`、`overlays/mod.rs`、`render.rs`：键、footer、列表标记；Focused 时 Ctrl+Enter / Ctrl+O 是 noop 且不等于 Send now；Ctrl+O 仍在 `overlay_blocks_modified_char` 之前被列表消费
- `crates/shell/src/session/commands.rs`、`actor.rs`、`events.rs`：`FollowUpRoute`、`TurnKey`、原地 lease/resolve、pending transition、finish admission 关闭、显式 `Steered` 回执、队列广播、start/steer 事件
- `crates/shell/src/session/turn.rs`、`mentions.rs`：安全点（含 Empty / stationarity / max turns）、cancel-aware lease guard、信封、附件绑定、注入后复位 stationarity
- `crates/chat/src/actor.rs`、`handle.rs`：原子 `push_items_batch`
- `crates/protocol/src/conversation.rs`：向后兼容的 `UserItem.interjection`
- `crates/chat/src/compact.rs`：真实 User 按 `interjection == false` 识别；working tail 保留 steer User 与注入 reminder
- `crates/nanobuild/src/session_ui/mod.rs`、`event_loop.rs`、`lib.rs`：经 `SessionUiOptions` 传递初始 `follow_up_behavior`
- `README.md` / `README.zh-CN.md`

现有队列 spec 的 Send now / Ctrl+C / `e`/`d`/`j`/`k` 仍然有效；本文覆盖「Enter 默认排队不 echo」和 Steer 注入。
