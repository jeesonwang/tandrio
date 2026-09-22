# Ctrl+C 停当前轮，队列留下

日期：2026-09-21  
状态：已选定  
修订：普通 Ctrl+C 改为把排队全文拼回 composer 并静默丢队、不自动提交，见 `2026-09-22-tui-ctrl-c-restore-queue-design.md`。手动 `/compact`、`/new` `/exit`、Send now 仍以本文为准。  
范围：用户按 Ctrl+C **打断正在跑的 turn** 时，等待队列还在不在、列表还画不画、会不会立刻开下一句；同时覆盖保留队列后的空闲 Ctrl+C 与编辑退出。Send now、`e` 的保存 / Esc、lease 写入规则、`/new` `/exit` 丢队不变；手动 `/compact` 的 Ctrl+C 仍丢队。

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
- 正在 `e` 编辑：还 stash、结束编辑会话、清 `queue_edit_hold`；普通 turn 取消 / 空闲退出编辑时该行留在队列，手动 compact 取消按下述例外丢队。
- 无 running、无 compact / 权限请求 / 扩展操作，仅有等待项：非编辑时 Ctrl+C 只清 composer；编辑时只放弃编辑、保留恢复的 stash。两者都不发 `Cancel`、不自动开队头。
- 手动 `/compact` 中 Ctrl+C：仍 `drop_queue: true`，排队项 `Cancelled`，压缩结束后不开队头。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 排队项 | 留下 | Grok 交互取消保留队列；用户已经写好的 follow-up 不是当前轮的一部分 |
| 呈现 | 仍是逐条列表 | nanobuild 已有 `e` / 重排 / Send now；不要拼进 composer |
| 取消后 drip-feed | 不开队头 | stop 停这一轮；下一句用 Send now，或等之后一轮正常结束 |
| TUI Ctrl+C 的 `Cancel` | 普通 turn 为 `false`；手动 compact 为 `true` | 保留普通 turn 的等待项；压缩取消保留旧行为 |
| Ctrl+C 忙闲判断 | 专用判断，不修改共享 `queue.busy()` | 等待项不是当前可取消的工作；其他命令仍使用原来的 busy 语义 |
| 普通 turn 的 actor 收尾 | `complete_running_turn` 中任何 `Cancel { .. }` 都不 `maybe_start_next` | `drop_queue: true` 时队列已空，跳过也成立；手动 compact 独立路径见 §3.2 |
| 列表 | 不 `hide_queue` | 立刻藏掉会在 actor ack 前把列表抹掉；`queue_prev_len = 0` 还会挡住 auto-show |
| 编辑中 | 普通取消清 hold；空闲用 `QueueAbortEdit { drain: false }` | 还 composer 草稿；不留下 hold，也不因释放 hold 开队头 |
| `/exit` `/new` Delete | 仍 `drop_queue: true` | 离开会话才丢草稿 |
| 无头 `-p` | 仍 `drop_queue: true` | 没有队列列表，打断即结束 |

## 3. 命令与收尾

`SessionCommand::Cancel { drop_queue, .. }` 形状不变。

`SessionCommand::QueueAbortEdit` 增加 `drain: bool`。现有 Esc 路径传 `true`，Ctrl+C 的空闲编辑退出传 `false`，见 §5。TUI 的 Ctrl+C 事件携带 `queue_edit_aborted: bool`，记录本次按键是否刚结束队列编辑，供 session_ui 保留 stash 并释放 actor hold；其他 Ctrl+C 事件来源传 `false`。

| 来源 | `drop_queue` | 队列 | 取消完成后 |
| --- | --- | --- | --- |
| TUI / session_ui Ctrl+C：普通 turn / 权限请求 / 扩展操作 | `false` | 留下；有 running 时清旧 target | **不** `maybe_start_next` |
| TUI / session_ui Ctrl+C：手动 `/compact`（`compact_rx.is_some()`） | `true` | `fail_queue(Cancelled)`；清 hold | 保持原有压缩取消行为，队列已空 |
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

### 3.1 Ctrl+C 专用忙闲判断

当前 `PromptQueueView::busy()` 是 `running_prompt_id.is_some() || queued_count() > 0`；仅有等待项时仍为真。**不修改这个共享方法，也不修改供退出等路径使用的 `cancellable_busy`**。

Ctrl+C 分支单独判断可取消工作：`queue.running_prompt_id.is_some() || compact_rx.is_some() || active_ask.is_some() || extension_busy`。`extension_busy` 沿用今日连接 / MCP / skills 操作的判断。发送 `Cancel` 和设置 cancelling 状态都使用这份判断，不再因 queued 非空设置 cancelling。`handle_ctrl_c` 接收调用者选择的 `drop_queue`，手动 compact 为 `true`，其余为 `false`；不把共享入口无条件写死为 `false`。

在今日 rewind / delete / replace 等专用拦截规则之后，处理顺序为：

1. 若已有 `cancel_ack`，沿用第二次 Ctrl+C 返回退出码 1；此判断先于空闲清草稿，避免状态更新与 ack 到达的先后影响退出行为。
2. 有可取消工作：发送上述 `Cancel`，不额外发送 `QueueAbortEdit`。取消路径负责清 hold，避免先释放 hold、当前轮恰好结束而提前开队头。
3. 无可取消工作且 `queue_edit_aborted == true`：发送 `QueueAbortEdit { drain: false }`，不清输入、不创建 `cancel_ack`、不设 cancelling。
4. 无可取消工作且本次未退出编辑：只清 composer；不发 `Cancel`，不设 cancelling。队列保持原样。

如果专用拦截规则消费了本次按键，但 TUI 已结束编辑，也须释放 hold（`QueueAbortEdit { drain: false }`），不能只清 TUI 会话。若该拦截正在执行会丢队的会话操作，则由其 `fail_queue` 清理即可。

### 3.2 手动压缩的独立取消路径

`run_manual_compact` 有自己的 `Cancel` 分支和收尾，不经过 `complete_running_turn`。本次保持手动压缩取消的旧行为：session_ui 在 `compact_rx.is_some()` 时发送 `Cancel { drop_queue: true }`；压缩分支继续 `fail_queue(Cancelled)`，清 hold、取消压缩并完成 ack。其末尾原有 `maybe_start_next()` 不作改动；在仅取消、没有后续新提交的场景中，队列已空，不会开新 turn。

这是手动压缩的明确例外，不适用于普通 turn 内部的自动压缩；自动压缩仍属于当前 running turn，按普通 turn 取消并保留等待项。

## 4. TUI

`TuiView` 收到 Ctrl+C：

1. 先记录本次是否有 `editing_queue`，再还 stash、清编辑会话、取消 Esc 武装、关 modal / copy / status / model / rename。
2. **不要** `hide_queue()`。若列表 Focused → Unfocused。`queue_prev_len` 保持当前条数。
3. 发出 `InputEvent::CtrlC { queue_edit_aborted }`。session_ui 必须保留这份标记，不能因 TUI 已清会话而把恢复的 stash 当成普通空闲草稿再次清掉。

`set_queue`：条目还在则按今日 auto-show / 刷新规则画 Unfocused；空了才 Hidden。Ctrl+C 与 actor `PromptQueueState` 之间那一小段，本地 `queued` 仍在，列表继续画。

删掉「Ctrl+C 藏列表且把 `queue_prev_len` 置 0，避免下一帧复活」这条边沿。那个测试（`ctrl_c_hide_does_not_auto_show_on_next_draw`）改为：Ctrl+C 之后列表仍在且 Unfocused；本地 `queued` 仍非空。

`close_all`（Help 等整屏关掉）仍可 `hide_queue`；那不是 Ctrl+C。

取消尚未 ack 时再按 Ctrl+C：仍是今日退出码 1；随后 Shutdown 丢掉剩下的队列。已经停完、只剩等待队列时，非编辑态的 Ctrl+C 只清 composer 草稿；编辑态的第一次 Ctrl+C 还 stash 并退出编辑，再按一次才清这份草稿。

## 5. 编辑中

Ctrl+C 时若 `editing_queue` 有值：还 stash、清会话。分两条 actor 路径：

- **仍有可取消工作**：由同一个 `Cancel` 清 hold。`handle_cancel(drop_queue: false)` 在检查 `running.is_none()` 的提前返回之前清 `queue_edit_hold`，不 drain；有 running 时仍按取消 / lease 收尾规则处理，不能额外先发 Abort。手动 compact 的 `drop_queue: true` 则由 `fail_queue` 清 hold，并按 §3.2 丢队。
- **已无可取消工作**：session_ui 根据事件中的 `queue_edit_aborted` 发送 `QueueAbortEdit { drain: false }`。actor 清 hold、不改 queued 文案、不调用 `maybe_start_next`，并发布队列状态；不发 Cancel、不产生取消 ack。

`QueueAbortEdit { drain }` 的实现只在 `drain == true` 时调用 `maybe_start_next`。现有 Esc / 普通放弃编辑的调用者显式传 `true`，保留姊妹 spec 的保存 / Esc 后 drain 行为。Ctrl+C 的 `false` 是本次新增的例外。

必须覆盖「编辑 A → 当前轮正常结束，被 hold 挡住 → Ctrl+C」：A 仍在原位、hold 空、无 running、stash 保留；之后提交 D 并正常结束时，A 可以继续 drip-feed。仅给 `handle_cancel` 增加清 hold 不足以满足此场景。

本节覆盖姊妹编辑 spec 中 Ctrl+C 的旧描述；其 `/new`、保存、Esc 及 Send now 规则不变。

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

7. **`ctrl_c_keeps_unfocused_queue_list`**：取代 `ctrl_c_hide_does_not_auto_show_on_next_draw`。两条排队，非编辑态 Ctrl+C：`InputEvent::CtrlC { queue_edit_aborted: false }`；`queue` 仍 Some 且 `focused == false`；`draw` 后仍能看见 `Queued follow-up inputs`。
8. 普通 running turn 的 session_ui Ctrl+C 发送 `Cancel { drop_queue: false }`；手动 compact 则发送 `true`，不能仅测共用 helper 的默认值。
9. **`idle_ctrl_c_clears_draft_keeps_queue`**：无 running / compact / ask / extension 操作，有 A、B 和草稿 D。Ctrl+C 清 D；A、B 不变；不发送 Cancel、不创建 ack、不设置 cancelling。共享 `queue.busy()` 仍为 true。
10. **`idle_edit_ctrl_c_restores_stash_releases_hold_without_drain`**：编辑 A，stash 为 D；当前轮结束并受 hold 阻挡。贯穿 TUI → session_ui → actor 按 Ctrl+C，验证只发送 `QueueAbortEdit { drain: false }`，A 原文及顺序不变、hold 空、无 running、composer 为 D。再按 Ctrl+C 才清 D；再提交新 Prompt 并正常结束，队头能启动。无 stash 时另验 composer 为空且不启动队头。
11. **`running_edit_ctrl_c_uses_single_cancel`**：编辑 A 且 C 仍在跑，Ctrl+C 恢复 D，仅发 `Cancel(false)`，不先发 Abort；取消后 hold 空、A 留下、无 running、D 保留。
12. **`second_ctrl_c_before_ack_exits`**：有 cancel ack 等待时，即使队列状态已先更新成无 running，第二次 Ctrl+C 仍返回 1；后续 Shutdown 取消保留队列。
13. **`manual_compact_ctrl_c_keeps_previous_drop_queue_behavior`**：手动 compact 中排入 A、B，Ctrl+C 经 session_ui 发送 `Cancel(true)`；A、B oneshot 均为 Cancelled，hold 清空，压缩及 ack 完成，未发生队头 PromptStarted。普通 turn 内自动压缩取消另验仍保留队列。
14. **`abort_edit_drain_flag_preserves_esc_behavior`**：actor 无 running、有 held A 时，Abort(false) 只清 hold，Abort(true) 仍开队头；TUI Esc 仍映射 true。Cancel(false) 在无 running 时也清 hold、不 drain。
15. 编辑态 Ctrl+C 被 rewind / delete 等专用拦截消费时，验证不会留下 TUI 已退出、actor hold 仍在的状态；恢复的 stash 不被本次空闲清输入逻辑删除。

不测 Codex 式拼 composer，不测新快捷键。

## 7. 非目标

- 不改 Send now、FIFO 顺序、lease 已写入即 `Steered`。
- 不把排队拼进 composer。
- 不在 Ctrl+C 后立刻开队头。
- 不新增「清空队列」键；要丢用 `d`、`/new` 或退出。
- 不改无头 `-p` 的 `drop_queue: true`。
- 不改变手动 `/compact` 取消的 `drop_queue: true`；不修改共享 `queue.busy()` / `cancellable_busy` 的语义。
- 不改状态栏 `Ctrl+C stop` 文案。
