# 队列：`e` 原位编辑

日期：2026-09-21  
状态：已选定  
范围：Focused 列表按 `e` 之后，选中条 **留在原下标**；composer 改字；Enter **原位保存**（不 append）。编辑期间挡住 drip-feed；保存或放弃后若没有 running，再 `start_next_queued` 开队头。  
参考：Grok `PromptMode::EditingQueued` + `save_edited_queued_row`（行不离开队列；改队头时 Enter 可 drain）；nanobuild 今日 `QueueTake` 会拿走再入队到队尾，turn 结束立刻 `start_next_queued`。  
姊妹 spec：`2026-09-11-tui-queue-pane-design.md`、`2026-09-20-queue-inline-list-design.md`、`2026-09-20-queue-pane-unfocused-auto-show-design.md`、`2026-09-19-follow-up-queue-steer-design.md`。本文覆盖 **`e` / 保存 / Esc / Ctrl+Enter / 编辑中的 drip-feed**；列表绘制、auto-show、Send now 打断、lease、延迟 echo 仍以姊妹文为准。  
修订：编辑中行尾旁注仍是 `editing`（盖过 `steer` / `steering`）；前景 `WRITING`，且不再有 `skill` 旁注可盖，见 `2026-09-21-tui-queue-list-color-design.md`。  
修订：Ctrl+C 还 stash、清 hold，**排队项留下**；`/new` 仍整队丢掉。见 `2026-09-21-tui-ctrl-c-keep-queue-design.md`。  
修订：普通 Ctrl+C 改为把未保存编辑和 stash 一起拼回 composer 并静默丢队，见 `2026-09-22-tui-ctrl-c-restore-queue-design.md`。  
修订：不在编辑时，空 Enter / 空 Ctrl+Enter 改为 Send now 队头，列表 Ctrl+Enter 不再注入。编辑会话中的空 Enter、非空 Enter、Ctrl+Enter 仍以本文为准（空 Enter noop；Ctrl+Enter 保存后 `QueueSteer` 这一行，行不挪位）。见 `2026-09-19-follow-up-queue-steer-design.md`（2026-09-22 修订）。  
修订：`e` 按占位符恢复 Image 芯片，保存时带回 `images`。见 `2026-09-24-image-input-design.md`。行不挪位、hold 和 Skill 的 `kind` / `name` 仍以本文为准。

不抄：Grok 脏锁、切走 composer 的确认框、共享队列 `QueueHoldEdit` RPC、双队列、列表单元格内改字。本 actor 仍需要 **进程内** `queue_edit_hold`（不是 Grok 那条 RPC），否则 turn 结束会把正在改的队头开走。编辑中 footer 不换成 `Enter save · Esc discard`（仍是 Unfocused `queued N`）。

## 1. 目标

三条排队时选中第一条、`e`、改完回车，第一条仍是第一条，只是文案换成改过的。上一轮若在编辑中结束，先别开下一轮。

成功标准：

- `e` 不发 `QueueTake`；该行仍在原下标；composer 换成该行全文。
- 按 `e` 时 composer 里已有草稿则收进 stash；Esc 放弃或保存后还回去。不再 toast `replaced draft`。
- **还在编辑、上一轮已结束**：不 `start_next_queued`。列表里那一行还在，输入框继续改。
- **回车保存**：原文换成改过的，仍在原位、同一 `prompt_id`。然后若没有 running，`start_next_queued`（改的是队头则用改过的正文开下一轮；改的是后面的条则开走原来的队头）。
- **Esc 放弃**：该行保持原样；草稿还回输入框。然后若没有 running，`start_next_queued`（用原来的队头）。
- **保存/Esc 时上一轮还在跑**：只清 hold，不 `start_next_queued`。本轮稍后结束时 hold 已空，走今日 drip-feed。
- 空 Enter：不保存、不入队、不开一轮、不解除 hold。
- Skill 行保存后仍是 Skill，`name` 不变；显示用 `original_input` 和执行用 `args` 同步更新。
- 编辑中不能再入队一句新的；要排队先保存或 Esc。
- Esc 放弃不武装 rewind / clear。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 编辑时行是否还在列表 | 留在原位 | 对齐 Grok；避免 Take 后再 append 变成队尾 |
| 改字在哪 | 仍是 composer，不在列表单元格 | 列表只有 preview 一行，全文放 composer |
| 草稿 | stash；Esc / 保存 / 丢掉该行 / Ctrl+C / `/new` 时还回 | 对齐 Grok；不再盖掉草稿 |
| 编辑中 turn 结束 | **不** `start_next_queued`（整队冻结，不单冻正在改的那一行） | 否则正在改的队头会被开走 |
| 保存或 Esc 后无 running | composer Enter / Esc：`drain=true`，再 `start_next_queued` | 队头开下一轮 |
| 对正在编辑的那一行 Send now | `QueueEdit { drain: false }` 再 `QueueSendNow` | 避免先开走队头再把刚开的 turn 取消 |
| 编辑中对 **另一行** Send now / `d` | 不结束编辑会话；hold 仍在当前编辑行 | 其它行的操作不丢掉正在改的全文 |
| 保存或 Esc 后仍有 running | 只清 hold；本轮结束再 drip-feed | 先写好文案，等当前 turn 自己结束 |
| 空 Enter | 不保存、不解除 hold | 避免把队列写成空字符串，也避免误开一轮 |
| 同一行再 `e` | noop | 否则会把改了一半 stash 掉并还原旧原文 |
| 编辑中 slash / `@` | 下拉开着时 Enter 走今日补全/命令，不是 `QueueEdit` | 与 composer 其它叠层一致 |
| `QueueEdit` 打到已 lease | 不改文案；清理对应 hold 并提示保存失败 | TUI 已退出编辑，不能留下无法解除的 hold |
| Skill | `kind` 与 `name` 不变，更新 `original_input` 和 `args` | 显示文案与实际执行一致 |
| 编辑中再入队 | 不可以；Enter 被占用 | 要排队先保存或 Esc |
| 保存后选中 | 该 `prompt_id` 若还在 queued 里则停在它；若已变成 running 则按今日 `set_queue` | 不是 auto-show 的「选中队尾」 |
| `QueueTake` | TUI 的 `e` 不再调用；命令可留着 | 本变更不要求删除 actor API |

## 3. TUI 会话

```text
pub(crate) editing_queue: Option<{ prompt_id, original, stash }>
```

- `prompt_id`：正在改的那一行。
- `original`：进入编辑时的全文（Prompt 为 `text`，Skill 为 `original_input`，即 `QueuedPromptView.text`）。
- `stash`：按 `e` 时 composer 内容；当时为空则 `None`。

仅 Focused 列表、选中行未 lease、且不是「已经在改这一行」时 `e` 进入会话。进入后：

1. 发 `QueueBeginEdit { prompt_id }`（actor 记下 hold）。
2. 若 composer 非空，把当前 buffer 写入 `stash`。
3. composer 换成该行 `text`。
4. 列表 → VisibleUnfocused（键还给 composer）。
5. 该行仍在 `queued` 原下标；preview 仍是保存前的原文，行尾 DIM `editing`（盖过 `steer` / `steering` / `skill`）。

编辑中 **不要** 把 composer Enter 当成新入队或空闲 `Line`→`start_turn`。Shift+Enter 仍换行。要再排一句新的，先保存或 Esc。

## 4. 按键

| 操作 | 结果 |
| --- | --- |
| Focused `e`（未 lease，且不是当前编辑行） | 进入 §3 |
| Focused `e`（leased） | 忽略，与今日相同 |
| Focused `e`（已在编辑同一 `prompt_id`） | **noop**（不改 stash、不还原 composer） |
| 编辑中 composer 非空 Enter（无 slash/@ 下拉） | `QueueEdit { prompt_id, text, drain: true }`（trim 后非空）。成功则清 hold；`drain && running.is_none()` 才 `start_next_queued`。TUI 还 `stash`、清 `editing_queue`；列表 Unfocused |
| 编辑中空 Enter（trim 后空） | noop（hold 仍在） |
| 编辑中 Esc | `QueueAbortEdit`：不改文案、清 hold；**仅当 `running.is_none()`** 才 `start_next_queued`。TUI 还 `stash`（无则清空）、清会话；**不** 武装 rewind / clear。列表仍 Unfocused |
| 编辑中 Ctrl+Enter / Ctrl+O | trim 非空。是否 busy 看 `queue.running_prompt_id`（TUI `transcript.running_prompt_id()`，由 `set_queue` 写入）。有 running：`QueueEdit { drain: true }` 再对同一 `prompt_id` `QueueSteer`；若目标已结束，保存后正常排空队列。无 running：与 Enter 相同，不发 `QueueSteer`。空则 noop |
| 编辑中 slash / `@` 下拉开着 | Enter / Tab 走今日补全或执行 slash 命令，**不是** `QueueEdit`。`/model`、`/steer` 等与今日相同。下拉关掉后 Enter 才回到保存 |
| 列表 Focused 时 Esc | 仍是 Unfocused 列表（今日）；**不** 结束编辑会话 |
| 编辑中再 Focused `e` 另一行 | 未保存改动丢弃（actor 文案仍是 original）；`QueueBeginEdit` 换成新 id。最外层 `stash` 仍是第一次 `e` 之前的草稿。不 `start_next_queued` |
| 对正在编辑的那一行 Send now | `QueueEdit { drain: false }` 再 `QueueSendNow`；清会话并还 `stash`。Send now 自己开这一条 |
| 对 **另一行** Send now | 今日 `QueueSendNow`；**不**结束编辑会话、不改 stash、hold 仍在当前编辑行 |
| 对正在编辑的那一行 `d` | `QueueRemove`（actor 见 §5 自清 hold）；若无 running 则 `start_next_queued`。TUI 清会话并还 `stash` |
| 对 **另一行** `d` | 今日 `QueueRemove`；不结束编辑会话（hold 仍在当前编辑行） |
| Ctrl+C / `/new` | 整队丢掉（今日）；清 hold 与会话并还 `stash`。不要 `start_next_queued` |

Unfocused 且 **没有** `editing_queue` 时：Enter / Esc / Ctrl+Enter 仍是今日 composer 语义（入队、rewind 武装、steer）。

编辑中打开 slash/@/copy 等：列表仍可 Yielded；`editing_queue` 与 actor hold 不丢。关掉后按 auto-show spec 恢复 Unfocused。

## 5. Actor

进程内 `queue_edit_hold: Option<String>`（`prompt_id`）。**不是** Grok 共享队列 hold-edit RPC。

```text
QueueBeginEdit { prompt_id: String }
QueueAbortEdit
QueueEdit { prompt_id: String, text: String, drain: bool }
```

`maybe_start_next`：仅当 `queue_edit_hold.is_none()` **且** `running.is_none()` 时调用 `start_next_queued()`。

`QueueBeginEdit`：该行在 queued 且未 lease → `queue_edit_hold = Some(prompt_id)`。否则忽略（TUI 不进入会话）。换行再 `e` 时直接改成新 id。

Turn 结束（今日会 `start_next_queued` 的那条路径）：若 `queue_edit_hold.is_some()`，**跳过** `start_next_queued`。running 清掉，queued 不动。hold 已空则走今日 drip-feed（因此：编辑中先保存、本轮稍后结束 → 会用刚保存的文案开队头）。TUI 仅在下一条 `PromptStarted` 时启动等待回复状态，不能仅凭队列非空提前启动。

租约分配跳过当前 hold 的行；该行保存或放弃后可按原有 steer/队列流程继续。

`QueueEdit`：

- 找到 queued 行且未 lease：  
  - `TurnRequest::Prompt` → 改 `text`  
  - `TurnRequest::Skill` → 更新 `original_input` 与执行用 `args`，**`kind` 与 `name` 不变**。新正文仍以原 skill 的 slash 前缀开头时取后续参数；否则把全文作为参数。
  - preview = 新全文第一行 80 字截断  
  - 不碰 `respond_to` / `inject_target` / `lease_id`  
  - 不 `Cancelled`、不 `complete_queued`  
  - `publish_queue_state`  
  - **清 `queue_edit_hold`**；仅当 `drain` 为真时 `maybe_start_next`
- **已 lease**：不改文案；若 hold 等于该 id 则清 hold，发保存失败提示，并尝试 `maybe_start_next`。
- 找不到该行：不改文案；若 `queue_edit_hold` 等于该 id 则清 hold；当 `drain` 为真或刚清掉 hold 时 `maybe_start_next`（行已不在，hold 不能卡住）。
- `text` trim 后为空：不改文案、不清 hold、不 `maybe_start_next`。

`drain` 映射（TUI `QueueEditThen` → actor）：

| 来源 | `drain` | 随后 |
| --- | --- | --- |
| composer Enter / 空闲 Ctrl+Enter | `true` | 无 |
| 对正在编辑的那一行 Send now | `false` | `QueueSendNow` |
| 有 `running_prompt_id` 时 Ctrl+Enter | `true` | `QueueSteer`；目标过期则正常 drain |

`QueueAbortEdit`：清 hold，不改 queued 文案，然后 `maybe_start_next`。

**hold 跟着 id 走，不靠 TUI 记得 Abort：**

- `QueueRemove` / `QueueTake` / `take_queued`：若被拿掉的 id 等于 `queue_edit_hold`，清 hold，然后 `maybe_start_next`。
- 租约结算若移除 hold 的 id，也清 hold；防止已消失的行挡住后续队列。
- `QueueSendNow` 开走 hold 的 id：TUI 已先 `QueueEdit { drain: false }`（hold 应已空）。若 hold 仍等于该 id，清 hold；Send now 自己开这一条，不要再 `maybe_start_next`。
- 其它行的 `d` / 重排 / Send now：hold 不变，编辑会话不结束。
- Ctrl+C / `fail_queue` / `/new`：清 hold，**不要** `maybe_start_next`。

TUI 在之后的 `PromptQueueState` 里：

- 该 `prompt_id` 仍在 `queued`：对齐 `selected`。
- 该 `prompt_id` 已是 `running_prompt_id`：成功开走，还 `stash`，**不要** toast。
- 该 id 两边都没有（`d`、意外消失）：还 `stash`，toast `queued prompt is no longer in the queue`。

`QueueTake` 行为不变，但 TUI `e` 不再发它。NullView 无交互编辑。

## 6. 绘制

列表 chrome 仍见 inline-list spec。仅正在编辑的那一行在 preview 后加 DIM 正体 `editing`（与今日 `steer` 同样贴在 preview 后）。保存或放弃后拿掉 `editing`；保存后 preview 换成新第一行（若该行还在 queued）。

Unfocused 仍无选中底。编辑中 footer 仍是 Unfocused（`queued N`），不换成保存/放弃 hint。

## 7. 非目标

- 列表单元格内改字。
- 编辑 **running** 那一条。
- Grok 脏锁 / EditConfirm / 共享队列 hold-edit RPC / ACP 双队列。
- 把 stash 持久化到 JSONL。
- 对正在编辑的那一行 Send now 时 `drain=true`（会先开走队头再取消）。
- 编辑中把 footer 换成 `Enter save · Esc discard`。

## 8. 测试（必须覆盖）

- 三条 `[A,B,C]`，选中 A，`e`，改成 A'，Enter → 保存后若当时无 running，下一轮用 A' 开；B、C 仍排队。同一 `prompt_id` 变成 running。
- 还在改 A、上一轮结束 → 不 `start_turn`；列表仍是 `[A,B,C]`，composer 仍是正在改的全文。
- 同上然后 Esc → A 原文不变，composer 还草稿 D；若无 running，下一轮用原来的 A 开。
- 还在改 B（不是队头）、上一轮结束 → 也不开 A；保存后若无 running，开走的是 A（B 以新文案留在队列）。
- 改 A 时上一轮还在跑 → 保存后本轮结束 → 下一轮用 A'（hold 已空，走今日 drip-feed）。
- 按 `e` 前 composer 有草稿 D；Esc（仍有 running）→ 队列文案不变，composer 为 D，不开新一轮。
- 同一行连按两次 `e`：stash 仍是第一次之前的 D，composer 仍是正在改的全文。
- 改 B 时 `d` 掉 B → actor 清 hold；若无 running 开原来的队头；composer 还 D。
- Skill 行保存后 `kind` 与 `name` 仍是原来的 Skill，`original_input` 和执行用 `args` 都反映新正文。
- 空 Enter 不改队列、不解除 hold、不开一轮。
- held 行暂缓租约；leased 行 `e` 不进入会话；保存被租约拒绝时清除失效 hold 并提示。
- 编辑中 slash 下拉 Enter 执行命令，不 `QueueEdit`。
- 空闲时对正在编辑的 **非队头** Send now：B 被开走，A 仍排队（不是先开 A 再取消 A）。
- 编辑 A 时对 B Send now / `d`：编辑会话还在，composer 仍是 A 的全文。
