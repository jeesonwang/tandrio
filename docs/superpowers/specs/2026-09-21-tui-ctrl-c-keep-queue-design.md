# Ctrl+C 停当前轮，队列留下

日期：2026-09-21  
状态：已选定  
范围：用户按 Ctrl+C **打断正在跑的 turn** 时，等待队列还在不在、列表还画不画、会不会立刻开下一句。Send now、`e`、lease 写入规则、`/new` `/exit` 丢队不变。  
参考：今日 TUI `app.rs` Ctrl+C 立刻 `hide_queue()`；`session_ui/input.rs` `handle_ctrl_c` 发 `Cancel { drop_queue: true }`；actor `fail_queue` + `complete_running_turn` 末尾 `maybe_start_next`。Grok 交互取消保留 `pending_inputs`（`cancel_running_task_interactive_preserves_queued_work`）；Codex interrupt 把排队拼回 composer 且不自动提交。  
姊妹 spec：`2026-09-11-tui-queue-pane-design.md` §7（今日 Ctrl+C 丢整队）；`2026-09-20-queue-inline-list-design.md`（Ctrl+C → Hidden）；`2026-09-19-follow-up-queue-steer-design.md`（lease resolve 与 `drop_queue`）；`2026-09-21-queue-edit-in-place-design.md`（Ctrl+C 清 hold）。本文覆盖 **停这一轮之后队列怎么活**。

不抄：Codex 把多条拼进 composer；Grok 取消后立刻 drain 队头；新的「清空队列」快捷键。

## 1. 目标

Ctrl+C 表示停 **当前这一轮**。已经打进队列的 follow-up 是下一轮的草稿，不要跟着扔掉。停完之后也不要立刻把队头送出去：状态栏写的是 stop，立刻开下一句会和 Send now 抢语义。

成功标准：

- 运行中、队列有 N 条，Ctrl+C：running `Cancelled`；N 条仍在 `queued`；oneshot 仍 pending。
- 列表 VisibleUnfocused（有条目就继续画）；composer 收键。
- 绑在被取消那一轮上的 `inject` / lease 未写入项清成普通等待；已持久化注入仍 `Steered`。
- 取消完成后 **不** `start_next_queued` / `maybe_start_next`。
- 之后某一轮 **正常结束**（Completed / terminal Error）仍 drip-feed 队头。
- 聚焦列表 Enter Send now 仍取消当前轮并立刻跑选中条。
- `/new`、`/exit`、Shutdown、Delete 仍丢掉整队。
- 正在 `e` 编辑：还 stash、结束编辑会话、清 `queue_edit_hold`；该行留在队列。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 排队项 | 留下 | Grok 交互取消保留队列；用户已经写好的 follow-up 不是当前轮的一部分 |
| 呈现 | 仍是逐条列表 | nanobuild 已有 `e` / 重排 / Send now；不要拼进 composer |
| 取消后 drip-feed | 不开队头 | stop 停这一轮；下一句用 Send now，或等之后一轮正常结束 |
| TUI Ctrl+C 的 `Cancel` | `drop_queue: false` | 与 Send now 一样不 `fail_queue`；Send now 另走 `QueueSendNow` 才会开下一句 |
| actor 收尾 | 任何 `Cancel { .. }` 都不 `maybe_start_next` | `drop_queue: true` 时队列已空，跳过也成立 |
| 列表 | 不 `hide_queue` | 立刻藏掉会在 actor ack 前把列表抹掉；`queue_prev_len = 0` 还会挡住 auto-show |
| 编辑中 | Abort 编辑，不清队列 | 还 composer 草稿；hold 不能留下挡住以后的 drip-feed |
| `/exit` `/new` Delete | 仍 `drop_queue: true` | 离开会话才丢草稿 |
| 无头 `-p` | 仍 `drop_queue: true` | 没有队列列表，打断即结束 |

## 3. 命令与收尾

`SessionCommand::Cancel { drop_queue, .. }` 形状不变。

| 来源 | `drop_queue` | 队列 | 取消完成后 |
| --- | --- | --- | --- |
| TUI / session_ui Ctrl+C（`handle_ctrl_c`） | `false` | 留下；`clear_target` 当前 running | **不** `maybe_start_next` |
| Send now | （仍是 `QueueSendNow`，不是这条 Cancel） | 留下；选中条移到队头 | `start_next_queued` |
| `/exit`、`wait_cancel_ack`、`request_cancel`（`/new` / Delete 在 busy 时） | `true` | `fail_queue(Cancelled)` | 随后 Shutdown / replace / delete |
| 无头 `run_headless` interrupt | `true` | `fail_queue` | 进程收尾 |

`complete_running_turn` 今日：

```
QueueSendNow → start_next_queued
其它（含 Cancel / Finish） → maybe_start_next
```

改为：

```
QueueSendNow → start_next_queued
Cancel { drop_queue: _ } → 不调用 maybe_start_next
Finish / TerminalError → maybe_start_next（仍受 queue_edit_hold 挡住）
```

`PendingTurnTransition` 合并优先级不变：Shutdown/Delete > `Cancel { drop_queue: true }` > QueueSendNow > `Cancel { drop_queue: false }` > terminal Error > Finish。Ctrl+C 占用 false 那一档；随后 `/exit` 的 true 仍能盖过来。

lease resolve 表（相对 09-19）：

| 操作 | resolve 后 |
| --- | --- |
| Ctrl+C（`drop_queue=false`） | 已持久化仍 `Steered`；未写入 lease 项与整队等待项留下，清旧 `inject_target`；**不开下一句** |
| `/exit` 等（`drop_queue=true`） | 已持久化仍 `Steered`；其余 `Cancelled`（与今日相同） |
| Send now | 与今日相同：清旧 target，选中条无信封开新 turn |

空闲、只剩等待队列、没有 running / compact：`queue.busy()` 为假。再按 Ctrl+C 只走今日清草稿，**不**发 `Cancel`，也就不会 `fail_queue`。

## 4. TUI

`TuiView` 收到 Ctrl+C：

1. 今日：还 `editing_queue` stash、清编辑会话、取消 Esc 武装、关 modal / copy / status / model / rename。
2. **不要** `hide_queue()`。若列表 Focused → Unfocused。`queue_prev_len` 保持当前条数。
3. 仍发出 `InputEvent::CtrlC`。

`set_queue`：条目还在则按今日 auto-show / 刷新规则画 Unfocused；空了才 Hidden。Ctrl+C 与 actor `PromptQueueState` 之间那一小段，本地 `queued` 仍在，列表继续画。

删掉「Ctrl+C 藏列表且把 `queue_prev_len` 置 0，避免下一帧复活」这条边沿。那个测试（`ctrl_c_hide_does_not_auto_show_on_next_draw`）改为：Ctrl+C 之后列表仍在且 Unfocused；本地 `queued` 仍非空。

`close_all`（Help 等整屏关掉）仍可 `hide_queue`；那不是 Ctrl+C。

取消尚未 ack 时再按 Ctrl+C：仍是今日退出码 1；随后 Shutdown 丢掉剩下的队列。已经停完、只剩等待队列时，再按 Ctrl+C 只清 composer 草稿。

## 5. 编辑中

Ctrl+C 时若 `editing_queue` 有值：还 stash、清会话（与今日相同）。actor 侧：`drop_queue: false` **不再**走 `fail_queue`，因此必须在 `handle_cancel(drop_queue: false)` 里 **只清 `queue_edit_hold`**，不要 `drain` 队列。之后若用户再 Send now 或某一轮正常结束，drip-feed 不再被幽灵 hold 挡住。

`/new` 仍 `fail_queue`，顺带清 hold。

## 6. 测试

shell `turn_loop`：

1. **`cancel_drop_queue_false_keeps_queued_without_starting`**：C 在跑，A、B 排队。`Cancel { drop_queue: false }`。C `Cancelled`；A、B oneshot 仍空；`queued == [A, B]`；`running` 空。等一小段，A **不得**变成 running。
2. **`cancel_drop_queue_true_cancels_running_and_queued`**：保持今日（`/exit` 路径）。
3. **`finish_after_kept_queue_starts_head`**：先 `drop_queue: false` 留下 A、B；再发一条新 Prompt D 跑完 Completed；随后 A 应被 `maybe_start_next` 开走。
4. **`queue_send_now_still_starts_selected`**：运行中 Send now 仍取消当前轮并开选中条（回归）。
5. **`ctrl_c_clears_inject_keeps_row`**：B 为 inject/steer；Ctrl+C 等价 `drop_queue: false` 后 B 仍在，`inject == false`。
6. **`ctrl_c_clears_edit_hold_keeps_row`**：hold 在 A 上时 `drop_queue: false`；hold 空，A 仍在 queued。

TUI / session_ui：

7. **`ctrl_c_keeps_unfocused_queue_list`**：取代 `ctrl_c_hide_does_not_auto_show_on_next_draw`。两条排队，Ctrl+C：`InputEvent::CtrlC`；`queue` 仍 Some 且 `focused == false`；`draw` 后仍能看见 `Queued follow-up inputs`。
8. session_ui 把 Ctrl+C 打到 actor 时 `drop_queue == false`（改现有 Ctrl+C 测例或加一条匹配 `SessionCommand::Cancel`）。

不测 Codex 式拼 composer，不测新快捷键。

## 7. 非目标

- 不改 Send now、FIFO 顺序、lease 已写入即 `Steered`。
- 不把排队拼进 composer。
- 不在 Ctrl+C 后立刻开队头。
- 不新增「清空队列」键；要丢用 `d`、`/new` 或退出。
- 不改无头 `-p` 的 `drop_queue: true`。
- 不改状态栏 `Ctrl+C stop` 文案。
