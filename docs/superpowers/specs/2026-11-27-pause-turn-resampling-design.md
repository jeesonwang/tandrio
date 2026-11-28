# 暂停轮（`pause_turn`）重采样上限与回放保真设计

日期：2026-11-27（2026-11-28 合并 ACP 后补齐 §5.5）  
状态：已定稿  
范围：`crates/protocol`、`crates/sampler`、`crates/shell`（含子代理事件镜像）、`crates/acp`（v2 实时消息分段与停止原因）、`crates/tandrio`（TUI 实时流与子代理回放对齐）  
参考：`oh-my-pi`（`packages/agent/src/agent-loop.ts`、`packages/ai/src/providers/openai-shared.ts`）

## 1. 背景与动机（Intent & Why）

部分模型与后端在长任务或服务端工具执行中途会结束单次 HTTP/SSE 响应，但明确告知当前用户轮次（turn）尚未完结：

1. **Codex / Responses 系列**：在仅输出进度播报（`phase: "commentary"` / `"partial_answer"`）且未发起客户端工具调用时，`response.completed` 携带 `"end_turn": false`。
2. **Responses 服务端托管搜索**：`web_search_call` 已完成（`status: "completed"` 或省略 `status`），但响应未产出任何可见 assistant 文本或客户端 `function_call`，属于中间进展而非最终答复。

当前 `tandrio` 将上述情况全部折叠为普通 `StopReason::Stop`，并在无本地 `tool_calls` 时直接结束当前用户轮次，导致模型刚发完“我先扫描仓库……”就提前交回输入提示符。同时若不对无工具续跑次数设上限，异常后端持续返回 `pause_turn` 会造成死循环。

> 注：Anthropic `Messages` 虽有原生 `stop_reason = "pause_turn"`，但它仅出现在服务端工具（`server_tool_use`）达到迭代上限时，且要求原样回放末尾的 `server_tool_use` 块；当前 `tandrio` 的 `Messages` v1 未捕获或回放服务端工具块，且在 Claude 4.6+ 自适应思考（`thinking: {"type": "adaptive"}`）下回放孤立末尾 `role: "assistant"` 会触发 HTTP 400（`oh-my-pi` 在 `anthropic.ts` 中同样未对原生 `"pause_turn"` 启用自动重采样）。因此本次 `Messages` 保持现有 `"pause_turn" -> StopReason::Stop` 不变。

## 2. 目标、非目标与反目标

### 目标（Goals）
- 在 `protocol::StopReason` 中显式建模 `PauseTurn`，并在 Responses 流解码器中覆盖 `end_turn: false` 与无可见输出的已完成 `web_search_call` 两类非终结停止信号。
- 在 `AssistantItem` 中以向后兼容的可选字段保留 Responses `"message"` 的 `phase`（`commentary` / `partial_answer` / `final_answer`），并在 Responses 回放时写回 `"phase"`，避免 Codex 续跑时将进度播报误判为最终回答。
- 在 `shell` 会话循环（`process_conversation_turn`）中支持通用 `StopReason::PauseTurn` 自动续跑：将刚产出的响应项（`AssistantItem`、`ReasoningItem`、`BackendToolCallItem` 等）原样落盘后，发起一次完整的下轮模型请求（走正常的循环顶部安全点 steer/inbox 注入、预检自动/硬压缩与配额估算）。
- 限制连续无工具调用的 `PauseTurn` 重采样最多 **8 次**（`MAX_PAUSED_TURN_CONTINUATIONS = 8`，即初始采样 + 最多 8 次续跑 = 最多 9 次请求）；一旦某次响应携带客户端 `tool_calls`，计数器立即清零；连续满 8 次仍无工具调用时干净结束本轮。
- 保证跨 `PauseTurn` 续跑后若终结响应自身无可见文本（例如第 1 轮已输出回答正文，续跑轮仅输出 `Reasoning` 后 `end_turn: true`），`TurnOutcome::Completed { final_text }` 回退保留同段最近一次非空 assistant 文本，避免 `headless` 输出与子代理 `TurnResult` 变为空串。
- 保证 TUI 主会话（`TranscriptModel`）与子代理面板（`subagent_transcript`）在无工具连续多轮流式采样时，每轮流独立成段，不把两轮文本粘连到同一个气泡，与 `.jsonl` 持久化恢复结果一致。

### 非目标（Non-Goals）
- 不修改 JSONL schema 版本号（`JSONL_SCHEMA_VERSION` 保持 `4`；`AssistantItem.phase` 缺省省略序列化，旧会话无缝读取）。
- 不为 Anthropic `Messages` 启用 `"pause_turn"` 自动重采样或新增服务端工具块回放协议（保持现有 `messages.rs` 行为与 `pause_turn_is_a_normal_stop` 契约）。
- 不新增用户可配置的 `MAX_PAUSED_TURN_CONTINUATIONS` 设置项（固定常量 `8`，与 `oh-my-pi` 一致）。
- 不在用户 steer 或 inbox 注入时重置 `paused_turn_continuations`（严格仅在响应含客户端 `tool_calls` 时清零）。

### 反目标（Anti-Goals）
- **禁止**在 `PauseTurn` 续跑点调用 `inject_at_safe_point(..., close_if_empty = true)`：续跑时本轮仍在进行，提前关闭注入窗口会导致运行中到达的 steer 被错误拒之门外或拆成独立轮次。
- **禁止**把超上限的第 8 次续跑（第 9 次响应）当成错误抛出，也**禁止**在达到 8 次上限后因 `over_window` 兜底硬压缩再额外触发第 10 次请求：达到重采样上限后必须按正常无工具收尾（返回 `TurnOutcome::Completed` 或空响应 `TurnOutcome::Empty`），不得报 `Error` 或 `MaxTurnsReached`。
- **禁止**在 `AssistantItem` 中挂载整包 `ProviderRawItem` 来透传 Responses message：避免 `.jsonl` 双份正文膨胀，也避免在缺少配对 `rs_...` reasoning 时回放孤立 `msg_...` ID 触发网关报错。

## 3. 约束条件（Constraints）

- **向后兼容与跨路由切换**：用户在会话中途通过 `/model` 切换到 `Messages` 或 `ChatCompletions` 时，历史 `AssistantItem` 上的 `phase` 字段必须被静默忽略，不影响其它后端编码。
- **`ctx.max_turns` 约束**：每次 `PauseTurn` 重采样都是一次完整模型请求，必须递增 `loop_turn_count`；若触发续跑前 `loop_turn_count >= limit`，与现有 `tool_calls.is_empty()` 分支保持一致，不再继续采样，直接以当前响应干净收尾（`Completed { final_text }` 或 `Empty`）。
- **流式工具投机调度器清理**：进入无工具分支时仍须先清理 `stream_dispatcher`（`abort_discard`），与现有逻辑一致。

## 4. 方案对比与选型（Approaches）

| 方案 | 做法摘要 | 权衡 | 结论 |
| --- | --- | --- | --- |
| **方案 A（选定）** | `StopReason::PauseTurn` + `AssistantItem` 增加可选 `phase: Option<AssistantPhase>`；Responses 解析按 `phase` 变化分段生成 `AssistantItem`，`encode_responses` 回写 `"phase"` | JSONL 无双份文本冗余；不回放易踩网关校验坑的 `msg_...` ID；跨后端切换天然降级。若未来 Responses message 再增新字段需显式扩枚举 | **采用** |
| **方案 B（放弃）** | `StopReason::PauseTurn` + `AssistantItem` 挂 `ProviderScope` 与 `ProviderRawItem` 原样透传 `"message"` JSON | 免维护枚举，但每条消息存双份正文并占用 `provider_state` 字节配额，且无配对 `rs_...` reasoning 时回放 `msg_...` ID 会被部分网关拒绝 | 放弃 |

## 5. 详细设计（Chosen Design）

### 5.1 `crates/protocol`：停止原因与 `AssistantPhase`

1. **`StopReason`（`crates/protocol/src/conversation.rs`）**
   - 新增变体 `PauseTurn`（serde `snake_case` 序列化为 `"pause_turn"`）：
     ```rust
     pub enum StopReason {
         Stop,
         PauseTurn,
         ToolCalls,
         MaxTokens,
         ModelContextWindowExceeded,
         ProviderRefusal,
     }
     ```
2. **`AssistantPhase` 与 `AssistantItem`（`crates/protocol/src/conversation.rs`）**
   - 定义枚举：
     ```rust
     #[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
     #[serde(rename_all = "snake_case")]
     pub enum AssistantPhase {
         Commentary,
         PartialAnswer,
         FinalAnswer,
     }
     ```
   - `AssistantItem` 新增字段：
     ```rust
     #[serde(default, skip_serializing_if = "Option::is_none")]
     pub phase: Option<AssistantPhase>,
     ```
   - `ConversationItem::assistant(content, tool_calls)` 默认设 `phase: None`，另提供 `ConversationItem::assistant_with_phase(content, tool_calls, phase)` 供 Responses 解码器使用。
3. **Responses 请求编码（`crates/protocol/src/conversation/responses.rs`）**
   - 在 `encode_responses_with_options` 处理 `ConversationItem::Assistant(a)` 时，若 `!a.content.is_empty()`，生成的 `{"type": "message", "role": "assistant", ...}` 对象在 `a.phase` 为 `Some(phase)` 时写入 `"phase": phase`。
   - **设计拍板（跨 `PauseTurn` 响应的 `fc_...` ID 边界）**：在每个 `ConversationItem::Assistant` 分支编码完自身的 `tool_calls` 后，将 `can_replay_tool_item_ids` 置回 `false`。这样单次常规响应 `[Reasoning("rs_1"), Assistant(tool_calls: ["c1|fc_1"])]` 仍保留 `"id": "fc_1"`，而 `PauseTurn` 落盘无工具 `[Reasoning("rs_1"), Assistant(Commentary, [])]` 后，下一轮无 `Reasoning` 的 `[Assistant(tool_calls: ["c2|fc_2"])]` 不会跨响应误借第 1 轮的 `rs_1` 发出孤立 `"id": "fc_2"`（避免触发网关 400）。
   - `messages.rs` 与 `chat_completions.rs` 编码时不读取 `a.phase`，跨后端无缝忽略。

### 5.2 `crates/sampler`：Responses `PauseTurn` 识别与 `phase` 提取

1. **Messages 流解析保持不变（`crates/sampler/src/stream/messages.rs`）**
   - `"end_turn" | "stop_sequence" | "pause_turn"` 仍映射为 `Some(StopReason::Stop)`（原因见 §1 注释：缺少 `server_tool_use` 块回放时对 adaptive thinking 模型回放末尾 assistant 会触发 400）。
2. **Responses 流解析（`crates/sampler/src/stream/responses.rs`）**
   - **`phase` 解析、分段与流式兜底**：
     - 从 `"message"` item 的 `item["phase"].as_str()` 解析已知值 `"commentary"`、`"partial_answer"`、`"final_answer"` 为 `Option<AssistantPhase>`（未知值或缺失映射为 `None`）。
     - 在 `response.output_item.added`（`item["type"] == "message"`）中同步记录 `streamed_phase: Option<AssistantPhase>`；当精简流未携带 `response.output_item.done` 且 `response.completed` 未内嵌 `output` 数组（即 `self.output_items == None` 走 `self.content` 兜底构造 `AssistantItem`）时，使用 `streamed_phase` 保留 `phase`。
     - 在 `items_from_output` 遍历终态 `output` 时维护 `pending_phase: Option<AssistantPhase>`（每次 flush 时一并消费重置）：
       - 仅当 `tool_calls.is_empty() && !text.is_empty() && pending_phase != item_phase` 时，在遇到新的 `"message"` item 前先调用 `flush_assistant` 将前一段落定为独立无工具 `AssistantItem`，再开始累积新段并记录 `pending_phase = item_phase`。
       - 若 `tool_calls` 已非空（例如 `[function_call, message]` 或夹带工具调用的段），**禁止**在后续 `"message"` 前提前 flush 带 `tool_calls` 的 `AssistantItem`——确保带 `tool_calls` 的 `AssistantItem` 与其后的 `ToolResult` 之间永远不会插入额外的无工具 `AssistantItem`（严格满足 `protocol::notice::tool_group_end` 不变量）。
   - **SSE 事件兜底、`response.done` 与 `PauseTurn` 判定**：
     - 在 `apply_at` 入口处理无 `event:` 行的 data-only SSE：`let event_type = if event == "message" { data.get("type").and_then(|v| v.as_str()).unwrap_or(event) } else { event };`（匹配 `SseParser` 缺省 `event: "message"` 的行为），并同步使用 `event_type` 分派所有事件。
     - `ResponsesAccumulator` 记录 `end_turn: Option<bool>`：统一处理 `"response.completed" | "response.done"`（与 `oh-my-pi` 的 `openai-shared.ts` 对齐），根据 `/response/status` 分派终态原因（`Some("incomplete")` 映射为 `StopReason::MaxTokens`，其余为 `StopReason::Stop`），并读取 `/response/end_turn` 的布尔值。
     - 在 `into_response` 组装完 `items` 后计算最终 `stop_reason`：
       - 若 `self.stop_reason == Some(StopReason::Stop)` 且响应不含客户端 `tool_calls`（`response.tool_calls().is_empty()`）：
         - 当 `self.end_turn == Some(false)` 时，升级为 `StopReason::PauseTurn`；
         - 或当终态 `output_items` 中包含至少一个已完成的 `"web_search_call"`（`item["type"] == "web_search_call"` 且 `status` 为 `None` 或 `Some("completed")`），且响应无非空白可见 assistant 文本（`response.text().trim().is_empty()`，与 `oh-my-pi` 的 `hasVisibleAssistantContent` 一致）时，升级为 `StopReason::PauseTurn`。
   - **客户端工具调用优先**：`crates/sampler/src/actor.rs` 的 `StreamSession::into_response` 保持现有规则——只要 `!response.tool_calls().is_empty()` 且不是 `MaxTokens` / `ModelContextWindowExceeded`，统一设为 `StopReason::ToolCalls`（因此即使 `end_turn: false` 同时带了 `function_call`，也会走工具执行分支并清零暂停计数）。

### 5.3 `crates/shell`：会话循环重采样、计数上限与 `final_text` 保真

在 `crates/shell/src/session/turn.rs` 的 `process_conversation_turn` 中：

1. 定义常量 `pub(crate) const MAX_PAUSED_TURN_CONTINUATIONS: u32 = 8;`，并在进入 `loop` 前初始化：
   - `let mut paused_turn_continuations = 0u32;`
   - `let mut last_paused_text: Option<String> = None;`（**仅**在进入 `PauseTurn` 续跑时记录非空进度话，避免改变既有非暂停路径的 `TurnOutcome::Empty` 语义）。
2. **顶部安全点注入**：若循环顶部 `inject_at_safe_point(..., false)` 返回 `Ok(true)`（有新 user steer / agent 消息注入），清空 `last_paused_text = None`（注意 `paused_turn_continuations` **不**在此处清零，严格仅在工具分支清零）。
3. **上下文溢出预判（`reported_overflow_input`）**：保持现有逻辑——当 `response.items.is_empty()` 且 `input > window` 时，`StopReason::PauseTurn` 与 `StopReason::Stop` 一样先尝试硬压缩恢复，不误消耗暂停计数；当 `HardCompactAction::Continue` 触发重采样时清空 `last_paused_text = None`。
4. **空 `response.items` 分支（`response.items.is_empty()`）**：
   - 若 `stop_reason == Some(StopReason::PauseTurn)` 且 `paused_turn_continuations < MAX_PAUSED_TURN_CONTINUATIONS`：
     - 先检查 `if ctx.max_turns.is_some_and(|limit| loop_turn_count >= limit)`：若已达上限，当 `last_paused_text` 为 `Some(text)` 时返回 `TurnOutcome::Completed { final_text: text }`，否则返回 `TurnOutcome::Empty`；
     - 未达上限则 `paused_turn_continuations += 1; loop_turn_count += 1; continue;`（无需落盘空项，直接进入下一轮完整请求）。
   - 若已达 8 次上限或非 `PauseTurn`：执行 `inject_at_safe_point(..., true)`；若注入了新消息则清空 `last_paused_text = None`、递增 `loop_turn_count` 并 `continue`；若无注入，当 `last_paused_text` 为 `Some(text)` 时返回 `TurnOutcome::Completed { final_text: text }`，否则返回 `TurnOutcome::Empty`。
5. **非空响应落盘后无工具分支（`tool_calls.is_empty()`）**：
   - 计算本轮终结兜底文本 `let effective_final_text = if !final_text.is_empty() { final_text.clone() } else { last_paused_text.clone().unwrap_or_default() };`（注意：此处**不**提前写入 `last_paused_text`，仅在确认继续 `PauseTurn` 续跑时更新）。
   - 先清理 `stream_dispatcher`。
   - 若 `stop_reason == Some(StopReason::PauseTurn)` 且 `paused_turn_continuations < MAX_PAUSED_TURN_CONTINUATIONS`：
     - 若 `ctx.max_turns.is_some_and(|limit| loop_turn_count >= limit)`，直接返回 `TurnOutcome::Completed { final_text: effective_final_text }`；
     - 否则仅当 `!final_text.is_empty()` 时更新 `last_paused_text = Some(final_text)`，再递增 `paused_turn_continuations += 1; loop_turn_count += 1; continue;`（**不调用** `inject_at_safe_point(..., true)`，回到 `loop` 顶部走 `inject_at_safe_point(..., false)`、预检 `auto || hard` 压缩与新 `request_id` 采样）。
   - 若 `stop_reason == Some(StopReason::PauseTurn)` 且已达 `MAX_PAUSED_TURN_CONTINUATIONS` 上限：
     - **跳过** `over_window` 兜底重采样分支（确保失控暂停后端最多触发 `1 + 8 = 9` 次请求，不会因硬压缩多跑第 10 次），直接检查 `ctx.max_turns` 与 `inject_at_safe_point(..., true)`（若有外部注入则清空 `last_paused_text = None`、递增 `loop_turn_count` 并 `continue`；若无外部注入则返回 `TurnOutcome::Completed { final_text: effective_final_text }`）。
   - 若非 `PauseTurn`（常规 `Stop` / `MaxTokens` 无工具）：沿用原有 `over_window` 兜底检查（若 `HardCompactAction::Continue` 触发则清空 `last_paused_text = None`）+ `inject_at_safe_point(..., true)`（有注入时清空 `last_paused_text = None`），结束时返回 `TurnOutcome::Completed { final_text: effective_final_text }`。
6. **含工具调用分支（`!tool_calls.is_empty()`）**：
   - 进入工具处理前执行 `paused_turn_continuations = 0; last_paused_text = None;`（无论正常执行工具还是因 `MaxTokens` 将截断工具标记失败，只要该轮模型产出了工具调用即重置连续无工具暂停计数与前序暂停文本缓存）。

### 5.4 `crates/shell` 子代理镜像与 `crates/tandrio` TUI 多轮无工具流式分段对齐

1. **子代理 `StreamStarted` 事件透传（设计拍板，`crates/shell/src/subagents/manager.rs`）**
   - 在 `mirrored_child_event` 与 `handle_child_event` 中放行 `SessionEvent::StreamStarted` 进入 `SessionEvent::SubagentTranscript`，确保真实运行中的子代理在发生无工具 `PauseTurn` 重采样时，TUI 子代理面板能收到每轮采样的流起点边界。
2. **主会话与子代理 Transcript 气泡封口（`crates/tandrio/src/tui/transcript.rs`）**
   - `SessionEvent::StreamStarted`：调用 `self.finish_thought(tick); self.finish_assistant();`，使新一轮模型请求开启前将上一轮流式气泡封口（`live = false`）；若前一次请求因零输出重试未产生气泡，该调用为空操作。
   - `append_assistant`：仅当 `self.entries.last_mut()` 是 `TranscriptEntry::Assistant { live: true, .. }` 时才向其 `buf` 追加文本；若上一条已是 `live: false`（例如上一轮 `PauseTurn` 已在新的 `StreamStarted` 时封口），则新建一条 `TranscriptEntry::Assistant`。
   - **设计拍板（不新增单流内消息分段事件）**：不扩展 `sampler::Delta` / `SamplingEvent` / `SessionEvent` 去表达单次 SSE 流内连续无 reasoning 间隔的多 `phase` message 边界（实际 Codex 多段输出通常夹带 reasoning delta 或跨 `PauseTurn` 请求，现有 `ReasoningDelta` + `StreamStarted` 已自然分段）。
3. **子代理面板回放去重对齐（设计拍板，`crates/tandrio/src/tui/app/subagent_transcript.rs`）**
   - 按 `StreamStarted`（忽略无任何文本/思考增量的空重试流）将无工具区间切分为有序采样步序列，并在 `.jsonl` 的 `tail_after_results` 上使用**单向推进游标（forward cursor）**依次消费匹配的已落盘项（`ReasoningItem` / `AssistantItem`）：一旦某采样步在当前游标之后未能匹配，立即停止跳过，将该步及其后的采样步完整实时回放（防止多轮 `PauseTurn` 输出相同进度文案如 `"still working"` 时，正在流式输出的新一轮被误判为已落盘旧轮而吞掉）。
   - 在 `window_matches_turn` 校验 `TurnOutcome::Completed { final_text }` 是否已落盘时，除匹配单条无工具 `AssistantItem`（`a.content == *final_text`）外，还支持匹配连续无工具 `AssistantItem` 子序列的拼接结果等于 `*final_text`（兼容单次终态响应因 `phase` 变化拆出多条 `AssistantItem` 的情况）。

### 5.5 `crates/acp`：v2 流式分段与终态停止原因对齐

1. **v2 `StreamStarted` 消息分段（`crates/acp/src/events/v2.rs`）**
   - `V2Events::translate_inner` 收到 `SessionEvent::StreamStarted` 时清空 `self.thought = None; self.assistant = None;`（从第 709 行无操作分支拆出），使非 `DisplayStarted` 路径与无工具 `PauseTurn` 连续采样都在每轮新采样开启新的 v2 `messageId`；当 `drain_sample` 已发 `DisplayStarted` 时，后续 `DisplayStarted` 仍按既有逻辑以服务端分配的权威 ID 覆盖。
2. **停止原因映射（`crates/acp/src/session.rs`、`crates/acp/src/events/v2.rs`）**
   - `StopReason::PauseTurn` 不设置 `StopCause::ProviderRefusal` / `TokenLimit` / `RequestLimit` / `Stationarity` / `Error`；无论续跑正常完成还是触及 8 次上限干净收尾，ACP v1/v2 均按 `TurnOutcome::Completed` / `Empty` 映射为 `end_turn`。

## 6. 留给实现者的细节（Left to Builder）

- `AssistantItem` 新增 `phase: None` 后各测试文件中结构体字面量的机械补齐方式（直接补字段或提供便捷构造函数）。
- `subagent_transcript.rs` 中多段 `StreamStarted` 步切分与单向游标匹配的内部辅助函数组织与命名。
- 单测与集成测试的具体文件分布（建议覆盖：`protocol` 编解码与跨 `PauseTurn` `fc_...` 隔离测试、`sampler` 的 `responses_sse` 测试、`shell` 的 `turn_loop` 8 次上限 + 工具清零 + 空尾轮 `final_text` 回退 + `max_turns` + steer 交互测试、`tandrio` 的 `transcript` 与 `subagent_transcript` 多轮重复文案流式测试）。
