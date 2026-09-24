# Ctrl+C 把排队拼回输入框

日期：2026-09-22  
状态：已选定  
范围：用户按 Ctrl+C **打断**时，等待队列里的全文放进 composer，不自动提交。覆盖普通 turn、权限请求、扩展操作，以及已经没有 running、只剩等待队列时的 Ctrl+C。Send now、`e` 的保存 / Esc、`/new` `/exit` 仍丢队且不改 composer。手动 `/compact` 的 Ctrl+C 仍丢队且不拼队列；正在编辑时只把 stash 放回。

参考：Codex `on_interrupted_turn` 把排队按顺序拼进 composer，不自动提交。今日 nanobuild 普通 Ctrl+C 是 `Cancel { drop_queue: false }`：列表留下、不开下一句（`2026-09-21-tui-ctrl-c-keep-queue-design.md`）。`QueuedPromptView.text` 已是全文：Prompt 的正文，或 Skill 的 `original_input`。`SessionView::set_input` 替换 composer 并把光标放到末尾。

不抄：Codex 的图片、mention binding、paste 占位符重编号。Grok / Claude Code 取消后立刻跑下一条。权限卡上的 `n`（`PermissionDecision::Deny`）不在本文。  
修订：拼回的各段带上图片芯片，配对规则见 `2026-09-24-image-input-design.md`。何时拼回、不自动提交，仍以本文为准。

## 1. 目标

Ctrl+C 停掉当前这一轮之后，排队的句子回到输入框，等用户自己按 Enter。列表不再空挂着，也不要接着自动开队头。

成功标准：

- 运行中，队列有 A、B，composer 有草稿 D。Ctrl+C：running `Cancelled`；A、B 的 oneshot 为 `Cancelled`；`queued` 空；不开下一句。composer 为 `A\nB\nD`（各段用全文，不是 80 字 preview）。这一拼回用 actor 在丢队时交回的条目，不是按下瞬间的 UI 快照。不发送新 Prompt。
- 队列只有 A、composer 为空：composer 为 A 的全文。
- 队列为空、composer 有 D、正在跑：只取消当前轮，D 原样留下。
- 已经进了 actor 队列、UI 的 `PromptQueueState` 还没到：这行仍被拼回。
- UI 里已经显示、但 lease 结算时写成了 `Steered` 的行：不拼回，oneshot 为 `Steered`。同一批里没写进去的行仍拼回。
- 无 running、无 compact / 权限请求 / 扩展操作，队列有 A、B，草稿 D：Ctrl+C 同样拼成 `A\nB\nD`，队列清空，不把这次回复记成退出用的 ack，不设 cancelling，不退出进程。再按一次 Ctrl+C 才清掉这份草稿。
- 正在 `e` 编辑某一行，且这行确实被这次丢队取回：该行用按下 Ctrl+C 时输入框里尚未保存的正文（去空白后非空时）；被换下来的旧草稿接在队列各段之后。未保存的修改不丢。这行若已 `Steered`，未保存正文也不再拼进去。
- Skill 行放回的是 `original_input`（例如 `/skill review`），不是截断 preview。从未跑起来的 Skill 不另画一条 cancelled。
- 手动 `/compact` 的 Ctrl+C：仍丢掉整队，不把队列拼进 composer。若当时正在编辑，先把 stash 放回（没有 stash 就清空），再丢队。`/new`、`/exit`、Shutdown、Delete、无头 `-p` 仍只丢队，不改 composer。
- Send now 仍取消当前轮并立刻跑选中条，其余继续排队。
- 取消尚未 ack 时再按 Ctrl+C：仍返回退出码 1。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 排队项 | 拼回 composer 后从队列删除 | 留在列表里又不开，下一轮正常结束还会 drip-feed，和输入框里的草稿重复 |
| 拼回的那一批 | actor 在 lease 结算后实际丢掉的条目 | UI 快照和 actor 队列不同步：已显示的行可能随后变成 `Steered`，刚入队的行可能还没画出来 |
| 顺序 | 队头到队尾，然后才是原来的 composer 草稿 | 与 Codex interrupt 相同：先排队，后正在打的草稿 |
| 分隔 | 各段去掉首尾空白后，用一个 `\n` 连接；空白段跳过 | 多行正文内部的换行保留 |
| 结果为空 | `clear_input` | 没有可放回的字 |
| 提交 | 只 `set_input`，不 `take_input`、不 `send_prompt` | 等用户按 Enter |
| 普通 Ctrl+C 的队列 | 静默丢掉 | oneshot `Cancelled`，清 `queue_edit_hold`；不发 `SkillInvocationUpdated` |
| 手动 compact / 退出 | 仍是今日 `fail_queue` | 那些路径本来就要丢，且不把队列拼进输入框。compact 时若正在编辑，先恢复 stash |
| 等待拼回结果时继续打字 | 保留已经改过的正文，再接上其它取回行；正在编辑时再接一次 stash | 结果晚到时不能盖掉新文字，也不能把被换下来的原草稿弄丢 |
| 权限卡 `n` | 不改 | `Deny` 结束回合后仍走 `Finish`，可能 drip-feed。本文只改 Ctrl+C |
| 第二次 Ctrl+C（ack 未到） | 仍退出码 1 | 沿用今日；拼回的草稿随进程退出丢掉 |

## 3. 拼回的文字

队列各段只来自 actor 交回的那一批，顺序是丢弃时的队列顺序。按下 Ctrl+C 时在本地记下的只有草稿，不是队列全文：

- `S0`：按下时输入框里的正文。
- 正在编辑的 `prompt_id`，以及 stash。不在编辑时没有这两项。

交回的每一行带 `prompt_id` 和全文（Prompt 正文或 Skill 的 `original_input`）。已作为 `Steered` 离开队列的行不在这批里。

每一行放进 composer 的正文：

- 这行就是当时正在编辑的那一行，且 `S0` 去空白后非空：用 `S0`。否则用交回的全文。
- 正在编辑的那一行若没有被交回（已经 `Steered`）：不要把 `S0` 当成队列段。
- 被 `e` 换下来的 stash 不算队列行。输入框仍等于 `S0` 时：这行被交回，stash 接在队列各段后面；没有 stash 则到队列段结束。这行没有被交回，用 stash 换掉 `S0`（没有 stash 就清空这一段未保存编辑）。
- 没在编辑、输入框仍等于 `S0` 时，按下时的草稿 `S0` 接在队列段后面。
- 按下之后输入框已经不是 `S0`（继续打过字，或已经按 Enter）：不替换当前正文。交回批次里不是正在编辑的那一行，按顺序接在当前正文后面。正在编辑的那一行不接，当前正文已经是它的未保存修改。若当时有 stash，再接在这些行后面，只接一次。同一 `prompt_id` 只出现一次。stash 和队列行各算一段，不因为文字相同就并成一段。
- actor 交回的批次为空、也没有需要换回或追加的 stash：不要 `set_input`。正在跑的 turn 配上已有草稿时，草稿、光标和 mention chip 都保持原样。

例：队列 `继续`、`/skill review`，草稿 `等等`。结果：

```text
继续
/skill review
等等
```

例：正在编辑第一行，输入框是 `继续改`，stash 是 `等等`，第二行是 `d`。结果：

```text
继续改
d
等等
```

例：正在编辑，按下时输入框是 `A2`，stash 是 `D`，交回前改成 `A3`。交回 A、B。结果：

```text
A3
B
D
```

`set_input` 之后焦点在输入框，光标在末尾。`@` 仍是正文里的字符，不在这次重建 mention chip。

## 4. 命令

`SessionCommand::Cancel` 增加 `quiet_drop: bool`。`drop_queue: false` 时忽略它。

| 来源 | `drop_queue` | `quiet_drop` | composer | ack |
| --- | --- | --- | --- | --- |
| 普通 Ctrl+C（running / 权限请求 / 扩展操作） | `true` | `true` | 等交回的批次再按 §3 拼回 | 沿用今日：记下 ack，再按一次退出 |
| 仅有等待队列的空闲 Ctrl+C | `true` | `true` | 等交回的批次再按 §3 拼回 | 不把回复记成退出用的 ack，不设 cancelling |
| 手动 `/compact` | `true` | `false` | 不拼队列。正在编辑则先恢复 stash | 沿用今日 |
| `/exit`、`/new`、Delete、无头 interrupt | `true` | `false` | 不动 | 沿用今日 |
| Send now | 仍是 `QueueSendNow` | — | 不动 | — |

`quiet_drop: true` 的丢队发生在活动 lease 结算之后。没有活动 lease 时立刻做。结算时已经持久化的行先按今日变成 `Steered` 并离开队列，不进入交回批次。然后清 `queue_edit_hold`，把剩下的 `queued` 排空，每条 oneshot 送 `TurnOutcome::Cancelled`，发布空的队列状态，**不**发送 `SkillInvocationUpdated`。回复把这批实际丢掉的条目按当时顺序交回，每条是 `prompt_id` 加全文。`Cancel` 处理之前已经在 actor 邮箱里的入队算进这批。`quiet_drop: false` 仍走今日 `fail_queue`（含 Skill 的 cancelled 事件），不交回条目。

一次 `drop_queue` 取消，从被接受到这次取消的 oneshot 发出，是同一段过程。拒绝新等待项的 cutoff，和这次要交回的批次，都属于这段过程。第一次 drain 之后不要清 cutoff。同一段过程里再来的 `Cancel` 不另开一段，也不把 cutoff 重新置上却留到结束之后。cutoff 和批次只在发出这些 oneshot 的完成路径上一起清掉。

这段过程还没结束时，新的 Prompt / Skill 不进入 `queued`。`Cancel` 完成后不 `maybe_start_next`，若这时入队，这句话会留在队列里。quiet 取消把这句话的全文追加进尚未发出的交回批次（每个 `prompt_id` 一次），它自己的 oneshot 仍是 `Cancelled`，文字因此会随拼回进 composer。不能只取消、不把文字放回。lease 还没结算时到达的新提交先记在这段过程里，drain 时排在已经丢掉的队列行后面，同样不留在 `queued`。loud 取消不把这些文字放进交回批次。手动 compact 不打开这段长期 cutoff：它当场按今日丢队，结束时原有的 `maybe_start_next` 仍可以开走 compact 期间后来的入队。空闲 Ctrl+C 在同一次处理里 drain、发出 oneshot 并结束这段过程，后面的邮箱命令不再被 cutoff 挡住。

`complete_running_turn` 里任何 `Cancel { .. }` 仍不 `maybe_start_next`。普通 Ctrl+C 现在把队列排空，这一点只是不再留下可被稍后 `Finish` 开走的行。

合并优先级不变。普通 Ctrl+C 占用 `Cancel { drop_queue: true }` 那一档，和 compact / exit 同级；同级先到者保留。

lease：已持久化的注入仍 `Steered`，不拼回。未写入的等待行随静默丢队结束，出现在交回批次里，不再留在列表里，也不再带 `inject`。

### 4.1 按键顺序

TUI 收到 Ctrl+C 时**先不要** `restore_queue_edit_stash`。编辑会话先记下来（正在编辑的 `prompt_id`、stash、输入框正文），再清编辑标记、取消 Esc 武装、关 modal / copy / status / model / rename、列表改 Unfocused。然后把这些交给 session_ui。

`InputEvent::CtrlC` 增加 `editing_prompt_id: Option<String>` 和 `edit_stash: Option<String>`。`queue_edit_aborted` 仍表示刚才在编辑。不在编辑时后两个字段为空。

session_ui 在今日 rewind / delete / replace 拦截之后：

1. 已有退出用的 `cancel_ack`：仍返回 1。不开始新的拼回。已经在途的交回结果作废，不再 `set_input`。
2. 手动 compact：不向 actor 要拼回批次。若正在编辑，先把 stash 放回（没有 stash 就清空），再 `Cancel { drop_queue: true, quiet_drop: false }`。不在编辑则 composer 保持按下时的正文。
3. 其余可取消工作，或没有可取消工作但本地队列非空，或仍可能有尚未画出来的等待项：记下 `S0`、编辑行和 stash，发送 `Cancel { drop_queue: true, quiet_drop: true }`。按下时不 `set_input`。只有「有可取消工作」才把这次回复同时记成退出用的 ack，并 `set_cancelling`。空闲丢队也要等这批条目，但不记退出 ack。
4. 本地队列为空、没有可取消工作、也没有尚未确认的入队：不在编辑则清 composer；在编辑则把 stash 放回（无 stash 则清空），并 `QueueAbortEdit { drain: false }`。不丢队，不记 ack。

「尚未确认的入队」指已经 `send` 了 Prompt / Skill，但对应的 `PromptQueueState` 还没到达。这种按下也走第 3 步，让 actor 决定这批里有没有这行。

交回到达时只处理这一代。拼回规则见 §3，再加上：

- composer 仍等于 `S0`：按 §3 整段替换，或在编辑行未被交回时换回 stash。
- composer 已经不是 `S0`：不替换当前正文。其它取回行接在后面；正在编辑则再接一次 stash。正在编辑的那一行不接。同一 `prompt_id` 和这份 stash 都只出现一次。
- 等待期间按 Enter 发出的 Prompt / Skill 走 §4 的这段取消过程：不留在 `queued`。quiet 时它的全文进入交回批次，拼回后能在 composer 里看到。不能只得到 `Cancelled`、文字却消失。
- 空闲等待期间再按 Ctrl+C 不退出、也不再发一次丢队；仍等第一次的交回。

rewind /「rewind cannot be stopped」/ delete / Creating 这些拦截若消费了按键：不拼回、不静默丢队。若当时在编辑，按今日把 stash 放回，并 `QueueAbortEdit { drain: false }`，避免 hold 留下。

列表跟着下一次空的 `PromptQueueState` 消失。不要在 ack 之前把 `queue_prev_len` 置 0。

## 5. 测试

1. **`ctrl_c_restores_queue_text_without_submit`**：C 在跑，A、B 排队，草稿 D。Ctrl+C 后 composer 为 `A\nB\nD`，队列空，C `Cancelled`，A、B oneshot `Cancelled`，没有新的 PromptStarted。等一小段仍无 running。正文来自 actor 交回的批次。
2. **`ctrl_c_restore_uses_full_text_not_preview`**：A 的正文长于 80 字且含换行。composer 含全文，不是 preview。
3. **`ctrl_c_restore_skill_uses_original_input`**：Skill 行的 `original_input` 进入 composer；没有 `SkillInvocationUpdated`。
4. **`ctrl_c_restore_keeps_unsaved_edit_then_stash`**：编辑 A 时输入框是 `A2`，stash 是 D，B 在后面。结果 `A2\nB\nD`。hold 空。A 的交回全文仍是保存过的旧字，拼回时用 `A2`。
5. **`idle_ctrl_c_restores_queue_without_ack`**：无 running，有 A 和草稿 D。拼成 `A\nD`，不记退出 ack，不设 cancelling。再按一次清掉 composer。
6. **`manual_compact_ctrl_c_drops_without_restore`**：compact 中排队 A，不在编辑。Ctrl+C 不改 composer，A `Cancelled`，且走带 Skill 事件的今日丢队（若该行是 Skill）。
7. **`manual_compact_ctrl_c_editing_restores_stash_then_drops`**：compact 中正在编辑 A，输入框是 `A2`，stash 是 D，队列里还有 B。Ctrl+C 后 composer 为 D，A 与 B 被丢掉，`A2` 不留在输入框里，也不另开一轮。
8. **`ctrl_c_restore_includes_row_not_yet_in_ui`**：A 已经进了 actor 队列，UI 的 `PromptQueueState` 还没有 A。Ctrl+C 的交回批次含 A，composer 含 A 的全文。
9. **`ctrl_c_restore_omits_row_steered_before_drop`**：B 已租约、随后持久化为 `Steered`，A 仍只是等待。Ctrl+C 与这次结算交错。交回批次只有 A；composer 含 A、不含 B。B 的 oneshot 为 `Steered`，A 为 `Cancelled`。
10. **`ctrl_c_restore_typing_while_waiting_does_not_overwrite`**：正在编辑 A，按下时输入框是 `A2`，stash 是 D，队列还有 B。交回前把输入框改成 `A3`。交回 A、B。composer 为 `A3\nB\nD`。A 不重复，D 出现一次。不在编辑、没有 stash 时，只把其它取回行接在新文字后面。
11. **`queue_send_now_still_starts_selected`**：回归。Send now 不把其余行拼进 composer。
12. **`second_ctrl_c_before_ack_exits`**：回归。有退出 ack 时第二次仍返回 1，在途交回不再 `set_input`。
13. **`quiet_drop_submit_while_worker_still_running_restores_text`**：没有活动 lease，队列已经 drain，worker 还没结束。此时再提交 L。L 不留在 `queued`，交回批次含 L 的全文，L 的 oneshot 为 `Cancelled`。这次取消完成后，新的 Prompt 能再开一轮。
14. **`quiet_drop_second_cancel_clears_cutoff_with_the_episode`**：同一轮里连续两个 quiet `Cancel`。两份 ack 都含已经丢掉的队列行。完成后新的 Prompt 能再开一轮。
15. **`ctrl_c_restore_turn_ended_before_ack_splices_once`**：走真实 session 循环。先处理 `TurnEnded`，这时还不拼回；随后 oneshot 带到批次，composer 只被 `set_input` 一次。

## 6. 非目标

- 不改权限卡 `n` / `Deny`。
- 不改 Send now、Esc 保存编辑、`d` 删除一行。
- 不改手动 `/compact`、`/new`、`/exit`、无头 `-p` 的丢队语义。
- 不自动提交拼回的草稿。
- 不恢复 mention chip、图片或 Codex paste 占位符。
- 不改状态栏 `Ctrl+C stop` 文案。
