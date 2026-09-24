# TUI 队列窗格

日期：2026-09-11  
状态：待审核  
范围：查看、编辑、删除、重排排队中的 prompt；Enter 打断当前 turn 立刻发送选中条。  
参考：Grok 队列窗格（改、删、重排、Send now）；Codex `pending_input_preview`（输入框上方轻量列表）；nanobuild 今日 turn 中 Enter 入队、footer `queued N`、Ctrl+C 取消 turn **并丢掉整队**。  
姊妹 spec：`2026-09-11-tui-transcript-chrome-design.md`（滚动条）、`2026-09-11-tui-copy-status-model-design.md`（叠层）、`2026-09-11-tui-session-rename-design.md`、`2026-09-11-tui-file-mentions-design.md`（`e` 回输入框的文本可含 `@`）、`2026-09-20-queue-inline-list-design.md`（Codex 式轻量列表；取代 8 行 `Queue` 底卡）。  
修订：列表不再画行尾 `skill` 旁注；正文与 `steer` / `steering` / `editing` 着色见 `2026-09-21-tui-queue-list-color-design.md`。Skill 排队项的 `d` / 重排 / Send now / `e` 仍保留 Skill 请求。  
修订：Ctrl+C 只取消当前 turn、等待队列留下且不立刻开下一句，见 `2026-09-21-tui-ctrl-c-keep-queue-design.md`。Send now、`/new` `/exit` 丢队仍以本文为准。  
修订：普通 Ctrl+C 改为拼回 composer 并静默丢队，见 `2026-09-22-tui-ctrl-c-restore-queue-design.md`。  
修订：聚焦 footer 去掉 `Ctrl+Enter steer`；运行中空 composer 的 Enter 改为 Send now 队头。按键与插入位置见 `2026-09-19-follow-up-queue-steer-design.md`（2026-09-22 修订）。  
修订：列表外观改为圆角卡片，未聚焦提示改到下边框。见 `2026-09-24-tui-queue-card-design.md`。`e` / `d` / `j` / `k` / Send now 与 footer 仍以本文为准。

## 1. 目标与非目标

### 目标

- `/queue` 与「空输入 ↑ 且队列非空」**聚焦**同一份输入框上方轻量列表。运行中入队自动亮出但不抢焦点，见 `2026-09-20-queue-pane-unfocused-auto-show-design.md` 与 `2026-09-20-queue-inline-list-design.md`。
- 每行一条 preview；`e` 把全文取回输入框、`d` 删、`j`/`k` 重排、Enter Send now。
- Send now 打断当前 turn，但**保留其余队列**。
- Ctrl+C 语义不变：取消当前 turn **并清空整队**。

### 非目标

- 常驻 transcript 队列预览条。
- 编辑正在 **running** 的那一条（只能取消）。
- 多会话队列、持久化未发送草稿到 JSONL。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 打开 | 入队自动 Unfocused；`/queue` + 空输入 ↑ 聚焦 | 对齐 Grok auto-show 不抢 composer；↑ 在空队列时仍是输入历史 |
| Send now | 新取消路径：停 running，**不** `fail_queue`；把选中条移到队头，turn 结束后立刻跑它 | 与 Ctrl+C 的丢队分开 |
| `e` | 行留在原下标；全文进 composer；已有草稿 stash；Enter 原位保存 | 对齐 Grok；Take 后再入队会变成队尾。见 `2026-09-21-queue-edit-in-place-design.md` |
| 队列空 | 自动隐藏列表 | 避免空列表 |

## 3. 共享叠层

Queue **不再**与 copy/status/model/rename 抢同一底卡槽。那些卡打开时队列列表 Yielded。**仅 VisibleFocused** 计入 `modal_overlay_open`；Unfocused 列表不抢键、不挡 Ctrl+D。优先级见 copy-status-model spec §3。Focused 时 Paste 吞掉（改文案走 `e` 回到输入框）。Unfocused 时 Paste 进 composer。

空输入 ↑：仅当 `input.is_empty()`、`queued_count > 0`、没有更高优先级叠层、焦点在 Input。已 Unfocused 可见则改为 Focused。否则保持今日「输入历史 / 光标」行为。细节见 `2026-09-20-queue-pane-unfocused-auto-show-design.md`。

Turn 结束且 `queued_count == 0`：若列表开着则关闭。

## 4. 斜杠

| command | help | tab | ghost |
| --- | --- | --- | --- |
| `/queue` | `Review queued prompts` | `/queue` | `` |

`BUILTIN_SLASH_NAMES` 增加 `queue`。`/` 菜单位置见 copy-status-model spec 终态表序（`/rename` 之后、`/exit` 之前）。`/help` Commands 段加入 `/queue`。

| 输入 | 结果 |
| --- | --- |
| `/queue` | 队列非空则聚焦列表；空则 toast `queue empty` |
| `/queue` 带参数 | `InvalidUsage`，usage：`/queue` |

`NullView`：按**队头先发**顺序打印 `1. {preview}`，无交互编辑。空队列 system `queue empty`。

## 5. Actor API

今日 `PromptQueueView` 只有 `queued_count`。扩展为：

```rust
pub struct QueuedPromptView {
    pub prompt_id: String,
    pub preview: String,   // 第一行，已有 80 字截断
    pub text: String,      // Prompt 全文；Skill 则为 original_input
    pub kind: QueuedKind,  // Prompt | Skill
}

pub struct PromptQueueView {
    pub running_prompt_id: Option<String>,
    pub queued: Vec<QueuedPromptView>, // 队头先发
}

impl PromptQueueView {
    pub fn queued_count(&self) -> usize { self.queued.len() }
    pub fn busy(&self) -> bool { ... } // running 或 queued 非空，语义不变
}
```

`PromptQueueState` 事件改为携带 `queued: Vec<QueuedPromptView>`（或紧随一条明细事件）。TUI `set_queue` 存完整列表；footer 仍只显示 `queued N`（N=0 不写该段）。

新会话命令（名称可调）：

| 命令 | 行为 |
| --- | --- |
| `QueueRemove { prompt_id }` | 从队列拿掉；oneshot 对该项 `Cancelled`。running 不改。未知 id 忽略。若 id 等于 `queue_edit_hold`，清 hold 后若无 running 则 `start_next_queued` |
| `QueueReorder { prompt_id, delta }` | `delta` = ±1，clamp 在队列两端。running 不参与重排 |
| `QueueSendNow { prompt_id }` | 见 §7 |
| `QueueTake { prompt_id }` | 与 Remove 相同，但把 `text` 经事件还给调用方。TUI 的 `e` **不再**发这条；可留给测试或其它入口 |
| `QueueBeginEdit { prompt_id }` | 记下 `queue_edit_hold`；turn 结束不 `start_next_queued` |
| `QueueAbortEdit` | 清 hold；不改文案；若无 running 则 `start_next_queued` |
| `QueueEdit { prompt_id, text, drain }` | 原位改文案与 preview（Skill 只改 `original_input`，`name` 不变）；清 hold；仅 `drain && 无 running` 才 `start_next_queued`。已 lease：不改、不清 hold、不开一轮。见 `2026-09-21-queue-edit-in-place-design.md` |

TUI `e`：`QueueBeginEdit` + 编辑会话（行不离开队列）；composer 换成该行全文；已有草稿 stash。Enter `QueueEdit { drain: true }` 原位保存。Esc `QueueAbortEdit` 并还草稿。对正在编辑的那一行 Send now 用 `drain: false`。`d` 正在编辑的那一行：结束会话并还 stash；其它行不结束编辑。

Skill 排队项：`d` / 重排 / Send now 保留 Skill 请求。`e` 保存只改 `original_input`，**仍是 Skill**。行尾 DIM 旁注 `skill`；正在编辑时旁注改为 `editing`。

## 6. 列表

绘制与 Unfocused hint 见 `2026-09-20-queue-inline-list-design.md`。一行一项 `preview`（第一行）；全文只在 `e` 进输入框后可见。条目区最多 8 行。

↑↓ 改选中（不要用 `j`/`k` 改选中：它们用于重排）。

| 键 | 动作 |
| --- | --- |
| ↑ / ↓ | 移动选中，clamp |
| `j` | 与下一项交换（选中跟着走） |
| `k` | 与上一项交换 |
| `d` | 删除选中 |
| `e` | 原位编辑（全文进 composer，行留在列表） |
| Enter | Send now |
| Esc | 回到 Unfocused，队列不变 |
| PageUp/Down | 按 8 行翻选中 |

Focused footer：`↑/↓ · j/k reorder · e edit · d delete · Enter send now · Esc back`（窄版 `Enter send · Esc back · ↑↓ · j/k · e · d`；`Esc back` 不是 `Esc close`）。Unfocused 不换 footer，列表下画 `↑ to review`。聚焦默认选中最后一条；Enter Send now 发选中条。列表上的 Ctrl+Enter 不再注入。

## 7. Send now 与 Ctrl+C

**Ctrl+C / `SessionCommand::Cancel`：** 保持今日行为：`fail_queue(Cancelled)` + `cancel_running`。列表若开着则关闭。

**Enter Send now：**

1. 未知 `prompt_id` 或队列空：忽略。
2. 将该项移到 `queued` 队头（不 Cancel 它的 oneshot）。
3. 若无 running：`start_next_queued`（即立刻发它）。剩余 → Unfocused；空 → Hidden。
4. 若有 running：调用 `cancel_running` **不要** `fail_queue`。TurnEnded 之后现有 `start_next_queued` 会弹出新的队头。剩余 → Unfocused；空 → Hidden。
5. 被打断的 running turn：与今日取消相同（工具 interrupted、TurnEnded Cancelled）。只是其余排队项还在。

`SessionCommand::Cancel` 增加 `drop_queue: bool`（Ctrl+C 为 true，Send now 为 false）。TUI 叠层方法叫 `set_queue_pane`，与现有 `set_queue(&PromptQueueView)` 分开。

Send now 不要求输入框为空。

## 8. 测试

- 空输入 ↑：队列空 → 不聚焦列表（输入历史）；队列有 2 条 → 聚焦。
- `/queue` 空 toast；有参 InvalidUsage。
- `j`/`k` 顺序与下一次 turn 的 prompt_id 一致（脚本化 session）。
- `d` 减少 count；删空则隐藏列表。
- `e` 填 input 且 count **不变**；input 原先有字时 stash，Esc / 保存后还回；编辑中 turn 结束不开下一轮；Enter 原位保存后若无 running 则开队头。见 `2026-09-21-queue-edit-in-place-design.md`。
- Send now 在 running 时：running Cancelled，下一条是被选中的 id，第三项仍在队列。
- Ctrl+C：running + 整队 Cancelled。
- footer `queued N` 仍只在 N>0 显示。

## 9. README

写明：turn 中 Enter 入队；`/queue` 或空输入 ↑ 查看轻量列表；`e`/`d`/`j`/`k`/Enter；Ctrl+C 取消并清空队列，Send now 只取消当前 turn。
