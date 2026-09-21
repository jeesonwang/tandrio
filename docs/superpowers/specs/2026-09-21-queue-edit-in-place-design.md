# 队列：`e` 原位编辑

日期：2026-09-21  
状态：已选定  
范围：Focused 列表按 `e` 之后，选中条 **留在原下标**；composer 改字；Enter **原位保存**（不 append、不开一轮）。  
参考：Grok `PromptMode::EditingQueued` + `save_edited_queued_row`（行不离开队列，Enter 改 `entry.text`）；nanobuild 今日 `QueueTake` 会拿走再入队到队尾。  
姊妹 spec：`2026-09-11-tui-queue-pane-design.md`、`2026-09-20-queue-inline-list-design.md`、`2026-09-20-queue-pane-unfocused-auto-show-design.md`、`2026-09-19-follow-up-queue-steer-design.md`。本文覆盖 **`e` / 保存 / Esc / Ctrl+Enter**；列表绘制、auto-show、Send now 打断、lease、延迟 echo 仍以姊妹文为准。

不抄：Grok 脏锁、切走 composer 的确认框、`QueueHoldEdit` RPC、双队列、列表单元格内改字。

## 1. 目标

三条排队时选中第一条、`e`、改完回车，第一条仍是第一条，只是文案换成改过的。

成功标准：

- `e` 不发 `QueueTake`；该行仍在原下标；composer 换成该行全文。
- 按 `e` 时 composer 里已有草稿则收进 stash；Esc 放弃或保存成功后还回去。不再 toast `replaced draft`。
- 非空 Enter：actor 原位改文案；同一 `prompt_id`、同一下标；跑着或空闲都 **不** `start_turn`、不 append。
- 空 Enter：不保存、不入队、不开一轮。
- Skill 行保存后仍是 Skill，只改 `original_input`。
- Esc 放弃：actor 不改；不武装 rewind / clear。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 编辑时行是否还在列表 | 留在原位 | 对齐 Grok；避免 Take 后再 append 变成队尾 |
| 改字在哪 | 仍是 composer，不在列表单元格 | 列表只有 preview 一行，全文放 composer |
| 草稿 | stash；Esc / 保存成功 / 丢掉该行 / Ctrl+C / `/new` 时还回 | 对齐 Grok；不再盖掉草稿 |
| 空闲 Enter | 仍只保存 | 对齐 Grok；要发用 Send now 或等轮到它 |
| 空 Enter | 不保存 | 避免把队列写成空字符串 |
| 保存后选中 | 停在刚改的那一行 | 不是 auto-show 的「选中队尾」 |
| `QueueTake` | TUI 的 `e` 不再调用；命令可留着 | 本变更不要求删除 actor API |

## 3. TUI 会话

```text
editing_queue: Option<{ prompt_id, original, stash }>
```

- `prompt_id`：正在改的那一行。
- `original`：进入编辑时的全文（Prompt 为 `text`，Skill 为 `original_input`，即 `QueuedPromptView.text`）。
- `stash`：按 `e` 时 composer 内容；当时为空则 `None`。

仅 Focused 列表、选中行未 lease 时 `e` 进入会话。进入后：

1. 若 composer 非空，把当前 buffer 写入 `stash`。
2. composer 换成该行 `text`。
3. 列表 → VisibleUnfocused（键还给 composer）。
4. 该行仍在 `queued` 原下标；preview 仍是保存前的原文，行尾 DIM `editing`（盖过 `steer` / `steering` / `skill`）。

编辑中 **不要** 把 composer Enter 当成新入队或 `start_turn`。Shift+Enter 仍换行。

## 4. 按键

| 操作 | 结果 |
| --- | --- |
| Focused `e`（未 lease） | 进入 §3 |
| Focused `e`（leased） | 忽略，与今日相同 |
| 编辑中 composer 非空 Enter | 发 `QueueEdit { prompt_id, text }`（trim 后非空），乐观还 `stash`、清 `editing_queue`；列表保持 Unfocused；`selected` 按 `prompt_id` 对齐（不是队尾） |
| 编辑中空 Enter（trim 后空） | noop |
| 编辑中 Esc | 放弃：不发 actor；composer 还 `stash`（无 stash 则清空）；清 `editing_queue`；**不** 武装 rewind / clear。列表仍 Unfocused |
| 编辑中 Ctrl+Enter / Ctrl+O | trim 非空则先 `QueueEdit`，再对同一 `prompt_id` `QueueSteer`；然后还 `stash`、清会话。空则 noop（不 steer） |
| 列表 Focused 时 Esc | 仍是 Unfocused 列表（今日）；**不** 结束编辑会话（composer 里还是正在改的全文） |
| 编辑中再 Focused `e` 另一行 | 当前未保存改动丢弃（actor 仍是 original）；开始编辑新行。最外层 `stash` 仍是第一次 `e` 之前的草稿 |
| 对正在编辑的那一行 Send now | 先 `QueueEdit`（composer 全文，允许非空），再 `QueueSendNow`；清会话并还 `stash` |
| 对正在编辑的那一行 `d` | `QueueRemove`；清会话并还 `stash` |
| Ctrl+C / `/new` | 整队丢掉（今日）；清会话并还 `stash`（避免改了一半的队列正文留在 composer 里当新 prompt） |

Unfocused 且 **没有** `editing_queue` 时：Enter / Esc / Ctrl+Enter 仍是今日 composer 语义（入队、rewind 武装、steer）。

编辑中打开 slash/@/copy 等：列表仍可 Yielded；`editing_queue` 不丢。关掉后按 auto-show spec 恢复 Unfocused。

## 5. Actor

```text
QueueEdit { prompt_id: String, text: String }
```

- 按 `prompt_id` 找到 queued 行且未 lease：  
  - `TurnRequest::Prompt` → 改 `text`  
  - `TurnRequest::Skill` → 改 `original_input`，**仍是 Skill**（不降成 Prompt）  
  - preview = 新全文第一行 80 字截断  
  - 不碰 `respond_to` / `inject_target` / `lease_id`  
  - 不 `Cancelled`、不 `complete_queued`  
  - `publish_queue_state`
- 找不到、已 lease、或 `text` trim 后为空：忽略（不改队列）。
- 不 `start_turn`。

TUI 在之后的 `PromptQueueState` 里若看不到该 `prompt_id`（已删、Send now、轮到执行）：清 `editing_queue`，还 `stash`，toast `queued prompt is no longer in the queue`。

`QueueTake` 行为不变，但 TUI `e` 不再发它。NullView 无交互编辑。

## 6. 绘制

列表 chrome 仍见 inline-list spec。仅正在编辑的那一行在 preview 后加 DIM 正体 `editing`（与今日 `steer` 同样贴在 preview 后）。保存成功后拿掉 `editing`，preview 换成新第一行。

Unfocused 仍无选中底；内部 `selected` 保存后停在该行。

## 7. 非目标

- 列表单元格内改字。
- 编辑 **running** 那一条。
- Grok 脏锁 / EditConfirm / hold-edit / ACP 双队列。
- 把 stash 持久化到 JSONL。
- 空闲保存后自动 Send now。

## 8. 测试（必须覆盖）

- 三条 `[A,B,C]`，选中 A，`e`，改成 A'，Enter → 队列 `[A',B,C]`，同一 `prompt_id`，`selected` 指向 A'。
- 按 `e` 前 composer 有草稿 D；Esc → 队列仍 `[A,B,C]`，composer 为 D。
- 同上，保存成功 → 队列文案已改，composer 为 D。
- 空闲时编辑 Enter → 不 `start_turn`、不 echo 新 user 气泡。
- Skill 行保存后 `kind` 仍是 Skill。
- 空 Enter 不改队列。
- leased 行 `e` 不进入会话。
