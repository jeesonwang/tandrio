# Ctrl+C 把排队拼回输入框

日期：2026-09-22  
状态：已选定  
范围：用户按 Ctrl+C **打断**时，等待队列里的全文放进 composer，不自动提交。覆盖普通 turn、权限请求、扩展操作，以及已经没有 running、只剩等待队列时的 Ctrl+C。Send now、`e` 的保存 / Esc、`/new` `/exit`、手动 `/compact` 的 Ctrl+C 仍丢队且不拼回。

参考：Codex `on_interrupted_turn` 把排队按顺序拼进 composer，不自动提交。今日 nanobuild 普通 Ctrl+C 是 `Cancel { drop_queue: false }`：列表留下、不开下一句（`2026-09-21-tui-ctrl-c-keep-queue-design.md`）。`QueuedPromptView.text` 已是全文：Prompt 的正文，或 Skill 的 `original_input`。`SessionView::set_input` 替换 composer 并把光标放到末尾。

不抄：Codex 的图片、mention binding、paste 占位符重编号。Grok / Claude Code 取消后立刻跑下一条。权限卡上的 `n`（`PermissionDecision::Deny`）不在本文。

## 1. 目标

Ctrl+C 停掉当前这一轮之后，排队的句子回到输入框，等用户自己按 Enter。列表不再空挂着，也不要接着自动开队头。

成功标准：

- 运行中，队列有 A、B，composer 有草稿 D。Ctrl+C：running `Cancelled`；A、B 的 oneshot 为 `Cancelled`；`queued` 空；不开下一句。composer 为 `A\nB\nD`（各段用全文，不是 80 字 preview）。不发送新 Prompt。
- 队列只有 A、composer 为空：composer 为 A 的全文。
- 队列为空、composer 有 D、正在跑：只取消当前轮，D 原样留下。
- 无 running、无 compact / 权限请求 / 扩展操作，队列有 A、B，草稿 D：Ctrl+C 同样拼成 `A\nB\nD`，队列清空，不发取消 ack，不设 cancelling，不退出进程。再按一次 Ctrl+C 才清掉这份草稿。
- 正在 `e` 编辑某一行：该行用输入框里尚未保存的正文（去空白后非空时）；被换下来的旧草稿接在队列各段之后。未保存的修改不丢。
- Skill 行放回的是 `original_input`（例如 `/skill review`），不是截断 preview。从未跑起来的 Skill 不另画一条 cancelled。
- 手动 `/compact` 的 Ctrl+C、`/new`、`/exit`、Shutdown、Delete、无头 `-p`：仍丢掉整队，不写入 composer。
- Send now 仍取消当前轮并立刻跑选中条，其余继续排队。
- 取消尚未 ack 时再按 Ctrl+C：仍返回退出码 1。

## 2. 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 排队项 | 拼回 composer 后从队列删除 | 留在列表里又不开，下一轮正常结束还会 drip-feed，和输入框里的草稿重复 |
| 顺序 | 队头到队尾，然后才是原来的 composer 草稿 | 与 Codex interrupt 相同：先排队，后正在打的草稿 |
| 分隔 | 各段去掉首尾空白后，用一个 `\n` 连接；空白段跳过 | 多行正文内部的换行保留 |
| 结果为空 | `clear_input` | 没有可放回的字 |
| 提交 | 只 `set_input`，不 `take_input`、不 `send_prompt` | 等用户按 Enter |
| 普通 Ctrl+C 的队列 | 静默丢掉 | oneshot `Cancelled`，清 `queue_edit_hold`；不发 `SkillInvocationUpdated` |
| 手动 compact / 退出 | 仍是今日 `fail_queue` | 那些路径本来就要丢，且不把字放进输入框 |
| 权限卡 `n` | 不改 | `Deny` 结束回合后仍走 `Finish`，可能 drip-feed。本文只改 Ctrl+C |
| 第二次 Ctrl+C（ack 未到） | 仍退出码 1 | 沿用今日；拼回的草稿随进程退出丢掉 |

## 3. 拼回的文字

数据来自 Ctrl+C 当下的 `PromptQueueView.queued`（顺序即列表顺序）和 composer。

每一行的正文：

- 没在编辑：`QueuedPromptView.text`。
- 正在编辑这一行，且输入框去空白后非空：输入框里的当前正文。否则用该行的 `text`。
- 被 `e` 换下来的旧草稿（stash）不算队列行，接在所有队列段后面。没有 stash 则到队列段结束。
- 没在编辑时，输入框里已有的草稿接在队列段后面。
- 没有任何队列行时不要 `set_input`。正在跑的 turn 配上已有草稿时，草稿、光标和 mention chip 都保持原样。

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

`set_input` 之后焦点在输入框，光标在末尾。`@` 仍是正文里的字符，不在这次重建 mention chip。

## 4. 命令

`SessionCommand::Cancel` 增加 `quiet_drop: bool`。`drop_queue: false` 时忽略它。

| 来源 | `drop_queue` | `quiet_drop` | composer | ack |
| --- | --- | --- | --- | --- |
| 普通 Ctrl+C（running / 权限请求 / 扩展操作） | `true` | `true` | 按 §3 拼回 | 沿用今日：记下 ack，再按一次退出 |
| 仅有等待队列的空闲 Ctrl+C | `true` | `true` | 按 §3 拼回 | 不记 ack，不设 cancelling |
| 手动 `/compact` | `true` | `false` | 不动 | 沿用今日 |
| `/exit`、`/new`、Delete、无头 interrupt | `true` | `false` | 不动 | 沿用今日 |
| Send now | 仍是 `QueueSendNow` | — | 不动 | — |

`quiet_drop: true` 的丢队：清 `queue_edit_hold`，排空 `queued`，每条 oneshot 送 `TurnOutcome::Cancelled`，发布空的队列状态，**不**发送 `SkillInvocationUpdated`。`quiet_drop: false` 仍走今日 `fail_queue`（含 Skill 的 cancelled 事件）。

`complete_running_turn` 里任何 `Cancel { .. }` 仍不 `maybe_start_next`。普通 Ctrl+C 现在把队列排空，这一点只是不再留下可被稍后 `Finish` 开走的行。

合并优先级不变。普通 Ctrl+C 占用 `Cancel { drop_queue: true }` 那一档，和 compact / exit 同级；同级先到者保留。

lease：已持久化的注入仍 `Steered`。未写入的等待行随静默丢队结束，不再留在列表里，也不再带 `inject`。

### 4.1 按键顺序

TUI 收到 Ctrl+C 时**先不要** `restore_queue_edit_stash`。编辑会话先记下来（正在编辑的 `prompt_id`、stash、输入框正文），再清编辑标记、取消 Esc 武装、关 modal / copy / status / model / rename、列表改 Unfocused。然后把这些交给 session_ui。

`InputEvent::CtrlC` 增加 `editing_prompt_id: Option<String>` 和 `edit_stash: Option<String>`。`queue_edit_aborted` 仍表示刚才在编辑。不在编辑时后两个字段为空。

session_ui 在今日 rewind / delete / replace 拦截之后：

1. 已有 `cancel_ack`：仍返回 1。不拼回。
2. 手动 compact：不拼回，`Cancel { drop_queue: true, quiet_drop: false }`。
3. 其余可取消工作，或没有可取消工作但队列非空：先按 §3 `set_input` / `clear_input`，再 `Cancel { drop_queue: true, quiet_drop: true }`。只有「有可取消工作」才记下 ack 并 `set_cancelling`。
4. 队列为空且没有可取消工作：不在编辑则清 composer；在编辑则把 stash 放回（无 stash 则清空），并 `QueueAbortEdit { drain: false }`。不丢队（队列已空），不记 ack。

rewind /「rewind cannot be stopped」/ delete / Creating 这些拦截若消费了按键：不拼回、不静默丢队。若当时在编辑，按今日把 stash 放回，并 `QueueAbortEdit { drain: false }`，避免 hold 留下。

列表跟着下一次空的 `PromptQueueState` 消失。不要在 ack 之前把 `queue_prev_len` 置 0。

## 5. 测试

1. **`ctrl_c_restores_queue_text_without_submit`**：C 在跑，A、B 排队，草稿 D。Ctrl+C 后 composer 为 `A\nB\nD`，队列空，C `Cancelled`，A、B oneshot `Cancelled`，没有新的 PromptStarted。等一小段仍无 running。
2. **`ctrl_c_restore_uses_full_text_not_preview`**：A 的正文长于 80 字且含换行。composer 含全文，不是 preview。
3. **`ctrl_c_restore_skill_uses_original_input`**：Skill 行的 `original_input` 进入 composer；没有 `SkillInvocationUpdated`。
4. **`ctrl_c_restore_keeps_unsaved_edit_then_stash`**：编辑 A 时输入框是 `A2`，stash 是 D，B 在后面。结果 `A2\nB\nD`。hold 空。
5. **`idle_ctrl_c_restores_queue_without_ack`**：无 running，有 A 和草稿 D。拼成 `A\nD`，不记 ack，不设 cancelling。再按一次清掉 composer。
6. **`manual_compact_ctrl_c_drops_without_restore`**：compact 中排队 A，Ctrl+C 不改 composer，A `Cancelled`，且走带 Skill 事件的今日丢队（若该行是 Skill）。
7. **`queue_send_now_still_starts_selected`**：回归。Send now 不把其余行拼进 composer。
8. **`second_ctrl_c_before_ack_exits`**：回归。第一次已经拼回，第二次仍返回 1。

## 6. 非目标

- 不改权限卡 `n` / `Deny`。
- 不改 Send now、Esc 保存编辑、`d` 删除一行。
- 不改手动 `/compact`、`/new`、`/exit`、无头 `-p` 的丢队语义。
- 不自动提交拼回的草稿。
- 不恢复 mention chip、图片或 Codex paste 占位符。
- 不改状态栏 `Ctrl+C stop` 文案。
