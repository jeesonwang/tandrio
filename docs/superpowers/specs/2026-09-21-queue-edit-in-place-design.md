# 队列：`e` 原位编辑

日期：2026-09-21  
状态：已选定  
范围：Focused 列表按 `e` 之后，选中条 **留在原下标**；composer 改字；Enter **原位保存**（不 append）。编辑期间挡住 drip-feed；保存或放弃后若没有 running，再 `start_next_queued` 开队头。  
参考：Grok `PromptMode::EditingQueued` + `save_edited_queued_row`（行不离开队列；改队头时 Enter 可 drain）；nanobuild 今日 `QueueTake` 会拿走再入队到队尾，turn 结束立刻 `start_next_queued`。  
姊妹 spec：`2026-09-11-tui-queue-pane-design.md`、`2026-09-20-queue-inline-list-design.md`、`2026-09-20-queue-pane-unfocused-auto-show-design.md`、`2026-09-19-follow-up-queue-steer-design.md`。本文覆盖 **`e` / 保存 / Esc / Ctrl+Enter / 编辑中的 drip-feed**；列表绘制、auto-show、Send now 打断、lease、延迟 echo 仍以姊妹文为准。

不抄：Grok 脏锁、切走 composer 的确认框、共享队列 `QueueHoldEdit` RPC、双队列、列表单元格内改字。本 actor 仍需要 **进程内** `queue_edit_hold`（不是 Grok 那条 RPC），否则 turn 结束会把正在改的队头开走。

## 1. 目标

三条排队时选中第一条、`e`、改完回车，第一条仍是第一条，只是文案换成改过的。上一轮若在编辑中结束，先别开下一轮。

成功标准：

- `e` 不发 `QueueTake`；该行仍在原下标；composer 换成该行全文。
- 按 `e` 时 composer 里已有草稿则收进 stash；Esc 放弃或保存后还回去。不再 toast `replaced draft`。
- **还在编辑、上一轮已结束**：不 `start_next_queued`。列表里那一行还在，输入框继续改。
- **回车保存**：原文换成改过的，仍在原位、同一 `prompt_id`。然后若没有 running，`start_next_queued`（改的是队头则用改过的正文开下一轮；改的是后面的条则开走原来的队头）。
- **Esc 放弃**：该行保持原样；草稿还回输入框。然后若没有 running，`start_next_queued`（用原来的队头）。
- 空 Enter：不保存、不入队、不开一轮、不解除 hold。
- Skill 行保存后仍是 Skill，只改 `original_input`。
- Esc 放弃不武装 rewind / clear。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 编辑时行是否还在列表 | 留在原位 | 对齐 Grok；避免 Take 后再 append 变成队尾 |
| 改字在哪 | 仍是 composer，不在列表单元格 | 列表只有 preview 一行，全文放 composer |
| 草稿 | stash；Esc / 保存 / 丢掉该行 / Ctrl+C / `/new` 时还回 | 对齐 Grok；不再盖掉草稿 |
| 编辑中 turn 结束 | **不** `start_next_queued`（整队冻结，不单冻正在改的那一行） | 否则正在改的队头会被开走 |
| 保存或 Esc 后无 running | 解除 hold，再 `start_next_queued` | 队头开下一轮；不是 Send now 选中条 |
| 空 Enter | 不保存、不解除 hold | 避免把队列写成空字符串，也避免误开一轮 |
| 保存后选中 | 该 `prompt_id` 若还在 queued 里则停在它；若已变成 running 则按今日 `set_queue` | 不是 auto-show 的「选中队尾」 |
| `QueueTake` | TUI 的 `e` 不再调用；命令可留着 | 本变更不要求删除 actor API |

## 3. TUI 会话

```text
editing_queue: Option<{ prompt_id, original, stash }>
```

- `prompt_id`：正在改的那一行。
- `original`：进入编辑时的全文（Prompt 为 `text`，Skill 为 `original_input`，即 `QueuedPromptView.text`）。
- `stash`：按 `e` 时 composer 内容；当时为空则 `None`。

仅 Focused 列表、选中行未 lease 时 `e` 进入会话。进入后：

1. 发 `QueueBeginEdit { prompt_id }`（actor 记下 hold）。
2. 若 composer 非空，把当前 buffer 写入 `stash`。
3. composer 换成该行 `text`。
4. 列表 → VisibleUnfocused（键还给 composer）。
5. 该行仍在 `queued` 原下标；preview 仍是保存前的原文，行尾 DIM `editing`（盖过 `steer` / `steering` / `skill`）。

编辑中 **不要** 把 composer Enter 当成新入队或空闲 `Line`→`start_turn`。Shift+Enter 仍换行。

## 4. 按键

| 操作 | 结果 |
| --- | --- |
| Focused `e`（未 lease） | 进入 §3 |
| Focused `e`（leased） | 忽略，与今日相同 |
| 编辑中 composer 非空 Enter | `QueueEdit { prompt_id, text }`（trim 后非空）→ actor 原位保存、清 hold、若无 running 则 `start_next_queued`。TUI 还 `stash`、清 `editing_queue`；列表 Unfocused |
| 编辑中空 Enter（trim 后空） | noop（hold 仍在） |
| 编辑中 Esc | `QueueAbortEdit`：actor 不改文案、清 hold、若无 running 则 `start_next_queued`。TUI 还 `stash`（无则清空）、清会话；**不** 武装 rewind / clear。列表仍 Unfocused |
| 编辑中 Ctrl+Enter / Ctrl+O | trim 非空：`QueueEdit`。若仍有 running，再对同一 `prompt_id` `QueueSteer`；若没有 running，与 Enter 相同（保存后 `start_next_queued`），不发 `QueueSteer`。空则 noop |
| 列表 Focused 时 Esc | 仍是 Unfocused 列表（今日）；**不** 结束编辑会话 |
| 编辑中再 Focused `e` 另一行 | 未保存改动丢弃（actor 文案仍是 original）；`QueueBeginEdit` 换成新 id。最外层 `stash` 仍是第一次 `e` 之前的草稿。不 `start_next_queued` |
| 对正在编辑的那一行 Send now | 先 `QueueEdit`，再 `QueueSendNow`；清会话并还 `stash`。Send now 自己开这一条，不要再 `start_next_queued` |
| 对正在编辑的那一行 `d` | `QueueRemove`；actor 清 hold；若无 running 则 `start_next_queued`。TUI 清会话并还 `stash` |
| Ctrl+C / `/new` | 整队丢掉（今日）；清 hold 与会话并还 `stash`。不要 `start_next_queued` |

Unfocused 且 **没有** `editing_queue` 时：Enter / Esc / Ctrl+Enter 仍是今日 composer 语义（入队、rewind 武装、steer）。

编辑中打开 slash/@/copy 等：列表仍可 Yielded；`editing_queue` 与 actor hold 不丢。关掉后按 auto-show spec 恢复 Unfocused。

## 5. Actor

进程内 `queue_edit_hold: Option<String>`（`prompt_id`）。**不是** Grok 共享队列 hold-edit RPC。

```text
QueueBeginEdit { prompt_id: String }
QueueAbortEdit
QueueEdit { prompt_id: String, text: String }
```

`QueueBeginEdit`：该行在 queued 且未 lease → `queue_edit_hold = Some(prompt_id)`。否则忽略（TUI 不进入会话）。换行再 `e` 时直接改成新 id。

Turn 结束（今日会 `start_next_queued` 的那条路径）：若 `queue_edit_hold.is_some()`，**跳过** `start_next_queued`。running 清掉，queued 不动。

`QueueEdit`：

- 按 `prompt_id` 找到 queued 行且未 lease：  
  - `TurnRequest::Prompt` → 改 `text`  
  - `TurnRequest::Skill` → 改 `original_input`，**仍是 Skill**  
  - preview = 新全文第一行 80 字截断  
  - 不碰 `respond_to` / `inject_target` / `lease_id`  
  - 不 `Cancelled`、不 `complete_queued`  
  - `publish_queue_state`
- 找不到、已 lease、或 `text` trim 后为空：不改文案。
- 然后 **清 `queue_edit_hold`**。若 `running.is_none()`，`start_next_queued()`（队头；可能就是刚改的那一条）。

`QueueAbortEdit`：清 hold，不改 queued 文案。若 `running.is_none()`，`start_next_queued()`。

`maybe_start_next` 只在 hold 已空且 `running.is_none()` 时调用。Ctrl+C / `fail_queue` / `/new` 清 hold，不在清空后立刻 `start_next_queued`。

`QueueSendNow` 对正在 hold 的 id：先视为保存路径已由 TUI 发出 `QueueEdit`（hold 已空），再走今日 Send now；不要双重 `start_next_queued`。

TUI 在之后的 `PromptQueueState` 里：

- 该 `prompt_id` 仍在 `queued`：对齐 `selected`。
- 该 `prompt_id` 已是 `running_prompt_id`：成功开走，还 `stash`，**不要** toast。
- 该 id 两边都没有（`d`、意外消失）：还 `stash`，toast `queued prompt is no longer in the queue`。

`QueueTake` 行为不变，但 TUI `e` 不再发它。NullView 无交互编辑。

## 6. 绘制

列表 chrome 仍见 inline-list spec。仅正在编辑的那一行在 preview 后加 DIM 正体 `editing`（与今日 `steer` 同样贴在 preview 后）。保存或放弃后拿掉 `editing`；保存后 preview 换成新第一行（若该行还在 queued）。

Unfocused 仍无选中底。

## 7. 非目标

- 列表单元格内改字。
- 编辑 **running** 那一条。
- Grok 脏锁 / EditConfirm / 共享队列 hold-edit RPC / ACP 双队列。
- 把 stash 持久化到 JSONL。
- 空闲保存后对 **选中条** Send now（开走的是 FIFO 队头，不是「正在改第二条就发第二条」）。

## 8. 测试（必须覆盖）

- 三条 `[A,B,C]`，选中 A，`e`，改成 A'，Enter → 保存后若当时无 running，下一轮用 A' 开；B、C 仍排队。同一 `prompt_id` 变成 running。
- 还在改 A、上一轮结束 → 不 `start_turn`；列表仍是 `[A,B,C]`，composer 仍是正在改的全文。
- 同上然后 Esc → A 原文不变，composer 还草稿 D；若无 running，下一轮用原来的 A 开。
- 还在改 B（不是队头）、上一轮结束 → 也不开 A；保存后若无 running，开走的是 A（B 以新文案留在队列）。
- 按 `e` 前 composer 有草稿 D；Esc（仍有 running）→ 队列文案不变，composer 为 D，不开新一轮。
- Skill 行保存后 `kind` 仍是 Skill。
- 空 Enter 不改队列、不解除 hold、不开一轮。
- leased 行 `e` 不进入会话。
