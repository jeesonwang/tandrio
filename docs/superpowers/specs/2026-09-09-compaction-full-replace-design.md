# nanobuild 压缩改为 full-replace

日期：2026-09-09
状态：已审阅，已实现。Layer 1 闸门 / suppress（「每 Prompt 一次成功 compact」「本轮 auto_compact_suppressed bool」）已由 [2026-09-18-compaction-strategy-design.md](./2026-09-18-compaction-strategy-design.md) 取代；Layer 2 结构化 verbatim / fitted / lossy 阶梯已落地（见本文「输入降级」与 2026-09-18 §2 / §5 / §8）。本文骨架、working tail、摘要阶梯与跨压 rewind sidecar 仍有效。  
修订：自动压缩百分比可在 `/settings` 修改，内建默认仍是 85。见 `2026-09-23-tui-settings-design.md`。闸门仍以 `2026-09-18-compaction-strategy-design.md` 为准。  
修订：斜杠不再接受 `/rewind 2`。压缩后回到 u2 仍由 picker 或 `SessionCommand::Rewind { target: Some(2) }` 完成。见 `2026-09-24-rewind-picker-only-design.md`。
范围：手动 `/compact`、85% 自动压缩、采样超限后 compact-once。对齐 grok-build 的 code_compaction 与 Codex local memento 里「丢掉 tool 原文、整段替换」的产品语义。
取代：`2026-08-19-session-ux-alignment-design.md` §3.5 Compact，以及该文档关键决策表里「保留末尾 2 个完整 user turn / 采样失败写 stub」两条。其余会话体验规格不变。
参考：grok-build `xai-grok-compaction::code_compaction`；Codex `codex-rs/core/src/compact.rs`。

## 背景

现行压缩用 `split_for_compact(items, keep_user_turns=2)`：从末尾数 2 个 `User`，只摘要更早的 prefix。prefix 空则 `nothing to compact`。因此：

- 至少要 3 条用户提问才会压
- 一轮里再长的工具输出也不算可压内容
- `/compact` 在「1 轮很长的编码会话」上对用户表现为空操作

grok-build 与 Codex 都是 **full-replace**：摘要整段对话，替换后的模型上下文里 **不保留 assistant / tool 原文**。grok-build 留下 system + 最后一条真用户问题 + continuation 摘要；Codex local 留下截断后的用户原文列表 + 摘要。nanobuild 窗口更小、本地/兼容模型更常见，采用 grok-build 的骨架（只留最后一条 User），不采用 Codex 的「最多 20k tokens 用户原文」。

## 目标

1. 有可丢掉的模型上下文（旧 User、assistant、tool、reasoning）时，手动 `/compact` 真正压缩，包括 **只有 1 个 User 但后面有一串工具** 的会话。
2. 压缩成功后的 live history 为 `[System, 最后一条真实 User, 预算内 working tail, SystemReminder(continuation 摘要), 可选 AGENTS.md / 运行时 reminder]`。working tail 默认 16k token（bytes/4）；装不下则整段丢掉，避免孤儿 ToolResult。
3. 手动、85% 自动、采样超限三条入口共用这一套组装。
4. 摘要失败不把 stub 写进历史冒充成功。
5. summarizer 自己超窗时有降级阶梯，且不拆 tool 对。

## 非目标

- 远端 `/v1/responses/compact`、Codex v2 `CompactionTrigger`、token-budget「只换窗不摘要」
- Grok chat 的 intra/inter 双管线、50% tail-keep、chunk DnC
- two-pass prefire、`compaction/segment_*.md`、compaction checkpoint 文件、跨 compact 的 rewind replay
- 专用 compaction 模型；执行 summarizer 返回的 tool_calls（允许附带会话 ToolSpec + `tool_choice=none`）
- 改变 TUI transcript 回放（压缩仍只改模型上下文，滚动区不删旧卡片）
- 改变自动阈值百分比（仍是 85%）
- 闸门次数、Turn/Sticky suppress、骨架拟合：见 [2026-09-18-compaction-strategy-design.md](./2026-09-18-compaction-strategy-design.md)（不再以「每 Prompt 一次」为防循环合同；跨压 rewind 走 sidecar，见下文 Rewind 节）

## 关键决策

| 决策 | 选择 | 理由 |
| --- | --- | --- |
| 替换策略 | full-replace，丢掉全部 assistant / tool / reasoning / 旧 User | grok-build 与 Codex 都丢掉 tool 原文；nanobuild 的痛点是单轮 tool dump，留 tail 压不下去 |
| 骨架 | `[System, last User, ≤16k working tail, continuation, 可选 AGENTS/runtime reminder]` | grok-build 的 last_user + summary；nanobuild 另留本轮 working tail，并把 AGENTS/runtime 写进骨架（启动链 AGENTS 仍在 System） |
| 摘要载体 | 继续 `SystemReminder`，加 continuation 前缀 | 不学 Codex 把摘要伪装成 user；与 stationarity nudge 同一 item 类型 |
| 可压判定 | 存在 droppable item，而不是 User 条数 ≥ 3 | 一轮 tool 会话必须能压；已是骨架则 `nothing to compact` |
| Droppable | 非最后一条的 `User`，以及任何 `Assistant` / `ToolResult` / `Reasoning` / `BackendToolCall` | 单独的旧摘要 / AGENTS / stationarity reminder 不构成「有东西可压」，避免对骨架反复摘要 |
| 无最后 User | 骨架为 `[System, SystemReminder]` | 罕见（turn 总从 User 起）；与 grok-build `last_user_query: None` 一致 |
| `/compact [焦点]` | `/compact` 后的剩余行作为可选焦点，拼进 summarizer 末尾 **User** 的 5 节指令（非 system） | grok-build / Codex 都支持；空则无焦点。会话 System / AGENTS 保持原文；焦点是指令不是对话历史 |
| Summarizer | 当前会话模型；附带会话 ToolSpec，`tool_choice = none`；永不执行返回的 tool_calls | tools 空则省略字段；与 live turn 同模型，不为 KV cache 专用带 tools |
| Prompt | 精简版 grok-build 结构化 5 节（挂在末尾 User） | 编码续做需要文件路径和全部用户消息；不要求几千字 dump；不扩到 9 节 |
| 失败 | 清洗后 &lt; 500 字当瞬时失败，最多 3 次；仍失败不写历史 | 取代 2026-08-19 的 stub 成功路径 |
| 超限 / 自动失败抑制 | 见 2026-09-18：Auto 每 Prompt 至多 1 次，总成功 ≤ 2，Hard/413 可再压，Turn/Sticky | 旧「每 Prompt 一次 + 本轮 bool」已被门闩拆开后的闸门取代 |
| 输入降级 | Verbatim → Fitted → Lossy 结构化 ConversationItem | 整请求估点已超窗则跳过该档采样；413 降档；不展平再按字节切 |
| transcript | 不回放、不删滚动区 | 与现行 TUI 合同一致 |
| token | 成功后 `reseed_after_compaction` | 已有，保持 |

## 行为合同

### 可压判定

纯函数，放在 `nanobuild-chat`（取代 `split_for_compact`）：

```rust
pub fn last_user_index(items: &[ConversationItem]) -> Option<usize> {
    items.iter().rposition(|item| matches!(item, ConversationItem::User(_)))
}

pub fn is_compactable(items: &[ConversationItem]) -> bool {
    let last_user = last_user_index(items);
    items.iter().enumerate().any(|(i, item)| match item {
        ConversationItem::User(_) => last_user != Some(i),
        ConversationItem::Assistant(_)
        | ConversationItem::ToolResult(_)
        | ConversationItem::Reasoning(_)
        | ConversationItem::BackendToolCall(_) => true,
        ConversationItem::System(_) | ConversationItem::SystemReminder(_) => false,
    })
}
```

| 历史 | 结果 |
| --- | --- |
| 空 / 只有 System | `nothing to compact` |
| System + 一条 User | `nothing to compact` |
| System + User + Assistant/Tool/Reasoning | **压**（即使只有 1 个 User） |
| System + User1 + … + User2 + Assistant/Tool | **压**，骨架只留 User2 |
| System + last User + 仅 SystemReminder（已是骨架） | `nothing to compact` |
| 已是骨架后又有新 User + 工具 | **压**，旧摘要进入 summarizer 输入，骨架只留最新 User |

`is_compactable == false` 时手动路径打 `nothing to compact`，且 **不发** `OperationStarted`（与现测试 `NothingToCompact must not emit operation events` 一致）。自动 / overflow 路径把 `NothingToCompact` 当「这次没压成」：auto 继续采样；overflow 退回原来的超限错误。

### 替换后形状

`assemble_compacted_history(items, summary_text) -> Vec<ConversationItem>`：

1. `items[0]` 必须是 `System`，否则 compact 返回错误（不静默编造）。
2. 若存在最后一条 `User`，原样 clone（含 `prompt_index`）。
3. 追加该 User 之后、预算内的 working tail（Assistant / ToolResult / Reasoning / BackendToolCall）。旧 SystemReminder 不进 tail。超预算或会留下孤儿 ToolResult 时丢掉整段 tail。
4. 追加一条 `SystemReminder`，正文为 continuation 前缀 + 清洗后的摘要。
5. 可选 extra reminders：启动链 + 动态发现的 `AGENTS.md` 正文，以及后台任务 / 最近改过的文件。

Continuation 前缀（英文，与 grok-build 载体同语义）：

```
This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.

```

成功提交顺序（与现在相同，只是 items 变了）：

1. `chat.replace_items(new_items)`
2. `chat.reseed_after_compaction(&compacted_items)`
3. `bridge.on_agents_md_compaction()`
4. `emit_usage`
5. `SessionEvent::CompactionCompleted { elapsed, before_tokens, after_tokens }`

TUI 仍把 `CompactionCompleted` 渲染成 `Context compacted: X → Y tokens`。手动成功不另打 `compacted` 一行（现状已是事件那一行）。

### 入口

**手动。** idle（无 running turn、队列空、无 in-flight compact/rewind）才接受。busy 拒绝文案不变。

```
/compact
/compact 关注 auth 流程
```

解析：行以 `/compact` 开头（后接空白或结束）。剩余 trim 后的文本为 `focus: Option<String>`；空则 `None`。`/compacted` 仍是 unknown command。

```rust
// SlashCommand::Compact { focus: Option<String> }
// SessionCommand::Compact { focus: Option<String>, respond_to }
```

斜杠浮层 help 改为 `Compact conversation [focus]`，tab 仍 `/compact`。`/help` 写明可选焦点会进入摘要指令。

**自动 / Overflow / 每 Prompt 成功次数与 suppress。** 旧「每条 Prompt 最多成功 compact 一次」与「确定性失败置本轮 `auto_compact_suppressed`」已废止。2026-09-18 曾规定 Auto 每 Prompt 至多一次、第二票只留给整窗 Hard；**2026-09-21 修订**：Auto 在用量上升（`occupancy > last_after`）且仍 ≥ 85% 时可再开；Hard 仍是 occupancy > 整窗；截断 / 无 tool_calls 超窗收轮走 Hard+resample。同 Prompt 总成功 ≤ 2 且第二次须有进展；Turn / Sticky 会话级 suppress。详见 [2026-09-18-compaction-strategy-design.md](./2026-09-18-compaction-strategy-design.md) §3 / §11。

取消（`CompactOutcome::Cancelled`）结束 turn，不消耗「成功」票，也不 suppress。Ctrl-C 在 compact 进行中：现有 mailbox `Cancel` → cancel token → `compact cancelled`。不 suppress。

### 摘要生成

一次结构化 `ConversationRequest`（不展平成单条 user 字符串）：

- items = `prepare_compact_history(live)`（丢掉 SessionMeta / env context User / Reasoning；截掉末尾无 ToolResult 配对的 dangling `tool_use` Assistant）+ 末尾一条 **User** = 下面 5 节指令（`focus` 非空时追加焦点段）
- 会话 **System**（及其中 AGENTS）保持原文，排在 prepared history 前部；摘要指令 **不是** system
- `tools` = 当前会话 ToolSpec；`tool_choice = none`（tools 空则省略该字段）。采样若返回非空 `tool_calls`，当作瞬时失败重试，**永不执行**

结构化 prompt（固定字符串，实现里用常量，测试可断言关键节标题；挂在末尾 User，不扩到 9 节）：

```
Your task is to produce a faithful, concise summary of the conversation so far so that a successor assistant can continue the work after earlier turns are discarded. The successor will see the user's latest query plus this summary; it will not see tool calls or tool outputs.

If earlier turns include a prior compaction summary, treat it as authoritative for the early history and carry still-relevant information forward.

Do NOT emit a separate analysis block. Do NOT call tools. Output the final summary inside a single <summary>...</summary> block. Include every section heading; write "None" if a section is empty. Prefer a few hundred to ~1500 words. Do not dump raw tool output.

1. Primary Request and Intent: the user's explicit requests, constraints, and preferences.
2. Files and Code: files examined or changed, with full paths and the key snippets still needed to continue.
3. Errors and Fixes: failures encountered and how they were resolved.
4. All User Messages: every real user message in order. Do not include this summarization instruction.
5. Current Work and Next Step: what was in progress and the single next step that continues the latest explicit request.

{optional focus section}
```

焦点段（仅 `focus` 非空时）：

```
**User-provided context for this compaction:**
{focus}

Incorporate this context into the relevant sections.
```

`format_item` / 旧展平路径 **不再**作为 summarizer 采样输入。采样走结构化 ConversationItem；`format_prefix` / `COMPACT_INPUT_STEPS` / `tools = []` 已从采样路径删除。

### 输入降级

`SUMMARY_BUDGET_RESERVE_TOKENS = 32_768` 保留。`tool_tokens` 来自空 history + 会话 ToolSpec 的 `estimate_request_token_budget`（与 Grok `estimate_tool_definitions_tokens` 同职责）。Fitted 预算 = `context_window.saturating_sub(reserve).saturating_sub(tool_tokens).max(1)`。Lossy 预算 = `(context_window * 7/10).saturating_sub(tool_tokens).max(1)`。不换模型。一档一次 fit，**不加档内循环**。每档先用整请求 `estimate_request_token_budget` 估点：已超窗则 **跳过该档采样**，直接降下一档。

三档结构化请求（`CompactInputStage`）：

1. **Verbatim**：prepared history + 末尾 User 指令，原样发送。
2. **Fitted**：对 prepared history 跑 `fit_conversation_to_budget`（保留 leading System；按整轮丢最旧 item；不拆 tool 对 / 不以孤儿 ToolResult 起头；装不下则末轮文本截断并加 `[... truncated N bytes ...]`），再挂末尾 User 指令。预算用上式 Fitted 预算。
3. **Lossy**：`prepare_lossy_history`——丢掉 `ToolResult` / `BackendToolCall`，assistant `tool_calls` 展平成正文 `[Called tools: …]`——再 `fit_conversation_to_budget` 到上式 Lossy 预算，挂末尾 User 指令。

413 / `is_context_overflow_hint()`：**降档**（换下一 stage），不计入该档瞬时重试。Lossy 仍 413，或三档估点均已超窗跳过：`CompactFailKind::Size`。

未配对 `tool_use`：开启新一轮的 User 入列时先 `fill_missing_tool_results`（合成 `interrupted`）并 rewrite live，再 append User。`load` / `build_request` 的 repair 仍是幂等兜底。environment-context User 不触发。`prepare_compact_history` **只 pop 末尾**仍带着 `tool_calls` 的 Assistant（正在飞、还没有下一条 User 的那轮不编假 result 给摘要）；不在 compact 里丢掉中间 unpaired Assistant，也不只修 summarizer 副本。

每个阶梯内，瞬时错误（空流、退化摘要清洗后 &lt; 500 字、5xx、timeout、**非空 tool_calls**）最多 `max_attempts = 3`，间隔 3s（`cfg!(test)` 为 0）。换档重置重试计数。最多 3 档 × 3 次采样。

`cfg!(test)` 只作用于 `cargo test --lib`。`tests/*.rs` 集成测试编译 shell crate 时没有 `cfg(test)`，禁止用「短摘要 / Transport 错误 × 3」做集成用例（会实睡或 scripted 脚本耗尽后 `HangUntilCancel`）。三次退化做成 lib 单测；集成失败用例用阶梯 overflow / Size。

### 清洗与退化

对齐 grok-build `format_compact_summary` 的最小集：

1. 丢掉 leading `<analysis>…</analysis>`
2. 将 `<summary>…</summary>` 的 inner 取出（用 `rfind` 配外层闭合）
3. 中和残留 `<summary>` / `<analysis>` / `<summary_request>` 标签，避免下一轮再当控制标签
4. 压缩 3+ 连续空行为 2 行，trim

清洗后字符数 `< 500`（`MIN_SUMMARY_SEED_CHARS`）视为瞬时失败，重试。三次仍退化或空：

- 手动：`respond_to` 回 `Err`，TUI `SystemKind::Error`，历史不变
- auto / overflow：历史不变；Transient → Turn suppress，Size → Sticky（见 2026-09-18）；继续用未压缩历史采样或退回原超限错误

删除 `COMPACT_STUB`。禁止把 `"Earlier turns were dropped after a context overflow."` 写进 history。

### Rewind 与 AGENTS.md

- compact 成功后 **live JSONL**（模型上下文）里只剩最后一条 User（若有）。压缩前把当时的 live items 合并进 sidecar `*.jsonl.rewind_history`。`/rewind` picker 和 target 查找走这份历史，因此压完仍可回到 u1/u2。
- 现测试 `parity_matrix::rewind_target_uses_prompt_index_not_user_ordinal`：三轮 `u1/u2/u3` compact 后 live `user_indices == [3]`，rewind 历史仍是 `[1, 2, 3]`。`SessionCommand::Rewind { target: Some(2) }` 成功，live 截到 u2 之前（只剩 u1）。用户从 picker 选中这一轮，不使用斜杠编号。工作区文件仍不恢复。
- `on_agents_md_compaction()` 仍调用，让 tracker 在下一轮重新注入 discovery reminder。

### UI 与文案

| 情况 | 文案 |
| --- | --- |
| 无可压内容 | `nothing to compact`（Info） |
| 成功 | `CompactionCompleted` → `Context compacted: X → Y tokens` |
| 取消 | `compact cancelled`（Error，与现在一致） |
| 摘要/采样失败 | 错误字符串（Error），历史不变 |
| busy | 现有 `compact is already running` / wait 文案 |

自动 compact 进行中继续发 `OperationStarted { Compacting }`，状态行已有 Compacting。不新增 pager 专有文案。

## 实现落点

| 文件 | 变化 |
| --- | --- |
| `crates/nanobuild-chat/src/compact.rs` | 删除 `split_for_compact` / `CompactSplit`；新增 `is_compactable`、`last_user_index`、`assemble_compacted_history` |
| `crates/nanobuild-chat/src/lib.rs` | 导出新符号，去掉旧导出 |
| `crates/nanobuild-shell/src/session/compact.rs` | full-replace 编排、结构化 prompt、清洗、阶梯、去掉 `COMPACT_KEEP_USER_TURNS` 与 `COMPACT_STUB`；`compact_chat` 接受 `focus: Option<&str>` |
| `crates/nanobuild-shell/src/session/commands.rs` | `Compact { focus: Option<String>, respond_to }` |
| `crates/nanobuild-shell/src/session/actor.rs` | 传入 focus；busy 时第二次 Compact 仍拒 |
| `crates/nanobuild-shell/src/session/turn.rs` | auto/overflow 调 `compact_chat(..., None)`；闸门与 suppress 见 2026-09-18 |
| `crates/nanobuild/src/input.rs` | `SlashCommand::Compact { focus: Option<String> }` |
| `crates/nanobuild/src/session_ui.rs` | 把 focus 送进 command |
| `crates/nanobuild/src/tui/slash.rs` | help 文案 |
| README / README.zh-CN | `/compact` 语义改为 full-replace，可带焦点 |
| 上表所列测试 | 按新骨架改断言 |

`nanobuild-chat` 保持纯函数、无 I/O。LLM 调用仍只在 shell `compact.rs`。

## 测试合同

必须有、且先于实现改测试（TDD）：

1. `is_compactable`：上表每一行一条单测。
2. `assemble_compacted_history`：输入 System + U1 + Asst + tool + U2 + Asst + tool → 输出恰好 3 项，User 是 U2（prompt_index 不变），无 ToolResult。
3. 无 User 时输出 `[System, Reminder]`。
4. 手动：1 User + 工具 → `Ok(true)`，items 为骨架。
5. 手动：仅 System+User → `Ok(false)`，无 `OperationStarted`。
6. 手动：已是骨架 → `Ok(false)`。
7. `/compact 关注 auth`：发给 summarizer 的末尾 **User** 指令含 `关注 auth`；会话 System / prepared history 不含这段指令包装。
8. 清洗：带 `<summary>` 与 leading `<analysis>` 的模型输出，写入 reminder 的是 inner，且含 continuation 前缀。
9. 退化：三次返回 `"ok"`（&lt; 500 字）→ 手动 `Err`，JSONL 仍是压缩前 items。此条做成 `--lib` 单测（需 3 阶 × 3 attempt = 9 次短响应）。成功 compact 的 scripted 摘要清洗后必须 ≥ 500 字。
10. overflow / 闸门：413 救援仍可一次 compact 再采样；工具后再压、Auto 不重入、progress / Sticky 等见 2026-09-18 测试合同。overflow 后 summarizer 也失败：用阶梯 overflow（不要单条 Transport），历史不变，退回原超限错误。
11. auto 85%：用量跨过阈值且可压则 compact；拟合后请求估计 ≤ 窗口且未增长则不得立刻第二次 Auto。Failed 按 Turn/Sticky suppress（见 2026-09-18）。
12. rewind：三轮后 compact，live `prompt_index` 只剩 `3`；rewind 历史仍含 `1/2/3`；rewind `2` 成功且 live 只剩 u1。

现有依赖 `keep_user_turns=2` / `COMPACT_STUB` / prefix 非空 的测试一并改掉，不要留双语义。

## 落地顺序

1. chat 纯函数 + 单测（判定 / 组装）
2. shell compact helpers（清洗 / prompt / 阶梯，先不接线）
3. 重写 `compact_chat` + turn auto/overflow/suppress + 全部 skeleton / fixture 测试（含 rewind 断言）
4. 斜杠 `/compact [焦点]` 管道
5. README 与规格状态

每步可单独审阅。不把远端 compact 或 checkpoint replay 塞进任一步。
