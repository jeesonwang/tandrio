# 暂停轮（`pause_turn`）重采样上限与回放保真设计

日期：2026-11-27  
状态：待评审  
范围：`crates/protocol`、`crates/sampler`、`crates/shell`（含子代理事件镜像）、`crates/tandrio`（TUI 实时流与子代理回放对齐）  
参考：`oh-my-pi`（`packages/agent/src/agent-loop.ts`、`packages/ai/src/providers/openai-shared.ts`）

## 1. 背景与动机（Intent & Why）

部分模型与后端在长任务或服务端工具执行中途会结束单次 HTTP/SSE 响应，但明确告知当前用户轮次（turn）尚未完结：

1. **Codex / Responses 系列**：在仅输出进度播报（`phase: "commentary"` / `"partial_answer"`）且未发起客户端工具调用时，`response.completed` 携带 `"end_turn": false`。
2. **Responses 服务端托管搜索**：`web_search_call` 已完成（`status: "completed"` 或省略 `status`），但响应未产出任何可见 assistant 文本或客户端 `function_call`，属于中间进展而非最终答复。
3. **Anthropic Messages**：长耗时服务端回合返回 `message_delta.delta.stop_reason = "pause_turn"`，要求客户端将当前响应原样回放以继续生成。

当前 `tandrio` 将上述情况全部折叠为普通 `StopReason::Stop`，并在无本地 `tool_calls` 时直接结束当前用户轮次，导致模型刚发完“我先扫描仓库……”就提前交回输入提示符。同时若不对无工具续跑次数设上限，异常后端持续返回 `pause_turn` 会造成死循环。

## 2. 目标、非目标与反目标

### 目标（Goals）
- 在 `protocol::StopReason` 中显式建模 `PauseTurn`，覆盖上述三类非终结停止信号。
- 在 `AssistantItem` 中以向后兼容的可选字段保留 Responses `"message"` 的 `phase`（`commentary` / `partial_answer` / `final_answer`），并在 Responses 回放时写回 `"phase"`，避免 Codex 续跑时将进度播报误判为最终回答。
- 在 `shell` 会话循环（`process_conversation_turn`）中支持 `PauseTurn` 自动续跑：将刚产出的响应项（`AssistantItem`、`ReasoningItem`、`BackendToolCallItem` 等）原样落盘后，发起一次完整的下轮模型请求（走正常的循环顶部安全点 steer/inbox 注入、预检自动/硬压缩与配额估算）。
- 限制连续无工具调用的 `PauseTurn` 重采样最多 **8 次**（`MAX_PAUSED_TURN_CONTINUATIONS = 8`，即初始采样 + 最多 8 次续跑 = 最多 9 次请求）；一旦某次响应携带客户端 `tool_calls`，计数器立即清零；连续满 8 次仍无工具调用时干净结束本轮。
- 保证 TUI 主会话（`TranscriptModel`）与子代理面板（`subagent_transcript`）在无工具连续多轮流式采样时，每轮流独立成段，不把两轮文本粘连到同一个气泡，与 `.jsonl` 持久化恢复结果一致。

### 非目标（Non-Goals）
- 不修改 JSONL schema 版本号（`JSONL_SCHEMA_VERSION` 保持 `4`；`AssistantItem.phase` 缺省省略序列化，旧会话无缝读取）。
- 不为 `Messages` 后端新增服务端工具块（`BackendToolCall`）回放协议（保持现有 `messages.rs` v1 行为）。
- 不新增用户可配置的 `MAX_PAUSED_TURN_CONTINUATIONS` 设置项（固定常量 `8`，与 `oh-my-pi` 一致）。
- 不在用户 steer 或 inbox 注入时重置 `paused_turn_continuations`（严格仅在响应含客户端 `tool_calls` 时清零）。

### 反目标（Anti-Goals）
- **禁止**在 `PauseTurn` 续跑点调用 `inject_at_safe_point(..., close_if_empty = true)`：续跑时本轮仍在进行，提前关闭注入窗口会导致运行中到达的 steer 被错误拒之门外或拆成独立轮次。
- **禁止**把超上限的第 8 次续跑（第 9 次响应）当成错误抛出：达到重采样上限后必须按正常无工具收尾（返回 `TurnOutcome::Completed` 或空响应 `TurnOutcome::Empty`），不得报 `Error` 或 `MaxTurnsReached`。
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

### 5.2 `crates/sampler`：三类 `PauseTurn` 识别与 `phase` 提取

1. **Messages 流解析（`crates/sampler/src/stream/messages.rs`）**
   - `message_delta` 的 `delta.stop_reason`：
     - `"end_turn" | "stop_sequence"` -> `Some(StopReason::Stop)`
     - `"pause_turn"` -> `Some(StopReason::PauseTurn)`
2. **Responses 流解析（`crates/sampler/src/stream/responses.rs`）**
   - **`phase` 解析与分段**：
     - 从终态 output `"message"` item 的 `item["phase"].as_str()` 解析已知值 `"commentary"`、`"partial_answer"`、`"final_answer"` 为 `Option<AssistantPhase>`（未知值或缺失映射为 `None`）。
     - 在 `items_from_output` 遍历 `output` 时维护 `pending_phase: Option<AssistantPhase>`：
       - 若遇到新的 `"message"` item 时已有非空 `tool_calls`，或已有非空 `text` 且 `pending_phase != item_phase`，先调用 `flush_assistant` 将前一段落定为独立 `AssistantItem`，再开始累积新段并记录 `pending_phase = item_phase`。
       - 若同一轮只有 `"message"` + 紧随其后的 `"function_call"`，两者仍合并在同一 `AssistantItem`（同时携带 `phase` 与 `tool_calls`），编码回放时先输出带 `phase` 的 `"message"` 再输出 `"function_call"`，顺序与原流完全一致。
   - **`PauseTurn` 判定**：
     - `ResponsesAccumulator` 记录 `end_turn: Option<bool>`（在 `response.completed` 中读取 `/response/end_turn` 的布尔值）。
     - 在 `into_response` 组装完 `items` 后计算最终 `stop_reason`：
       - 若 `self.stop_reason == Some(StopReason::Stop)` 且响应不含客户端 `tool_calls`（`response.tool_calls().is_empty()`）：
         - 当 `self.end_turn == Some(false)` 时，升级为 `StopReason::PauseTurn`；
         - 或当终态 `output_items` 中包含至少一个已完成的 `"web_search_call"`（`item["type"] == "web_search_call"` 且 `status` 为 `None` 或 `Some("completed")`），且响应无可见 assistant 文本（`response.text().is_empty()`）时，升级为 `StopReason::PauseTurn`。
   - **客户端工具调用优先**：`crates/sampler/src/actor.rs` 的 `StreamSession::into_response` 保持现有规则——只要 `!response.tool_calls().is_empty()` 且不是 `MaxTokens` / `ModelContextWindowExceeded`，统一设为 `StopReason::ToolCalls`（因此即使 `end_turn: false` 同时带了 `function_call`，也会走工具执行分支并清零暂停计数）。

### 5.3 `crates/shell`：会话循环重采样与计数上限

在 `crates/shell/src/session/turn.rs` 的 `process_conversation_turn` 中：

1. 定义常量 `pub(crate) const MAX_PAUSED_TURN_CONTINUATIONS: u32 = 8;`，并在进入 `loop` 前初始化 `let mut paused_turn_continuations = 0u32;`。
2. **上下文溢出预判（`reported_overflow_input`）**：保持现有逻辑——当 `response.items.is_empty()` 且 `input > window` 时，`StopReason::PauseTurn` 与 `StopReason::Stop` 一样先尝试硬压缩恢复，不误消耗暂停计数。
3. **空 `response.items` 分支（`response.items.is_empty()`）**：
   - 若 `stop_reason == Some(StopReason::PauseTurn)` 且 `paused_turn_continuations < MAX_PAUSED_TURN_CONTINUATIONS`：
     - 先检查 `if ctx.max_turns.is_some_and(|limit| loop_turn_count >= limit) { return TurnOutcome::Empty; }`；
     - 否则 `paused_turn_continuations += 1; loop_turn_count += 1; continue;`（无需落盘空项，直接进入下一轮完整请求）。
   - 若已达 8 次上限或非 `PauseTurn`，沿用现有逻辑（`inject_at_safe_point(..., true)` -> 无注入则返回 `TurnOutcome::Empty`）。
4. **非空响应落盘后无工具分支（`tool_calls.is_empty()`）**：
   - 先清理 `stream_dispatcher`。
   - 若 `stop_reason == Some(StopReason::PauseTurn)` 且 `paused_turn_continuations < MAX_PAUSED_TURN_CONTINUATIONS`：
     - 若 `ctx.max_turns.is_some_and(|limit| loop_turn_count >= limit)`，直接返回 `TurnOutcome::Completed { final_text }`；
     - 否则递增 `paused_turn_continuations += 1; loop_turn_count += 1; continue;`。
     - 注意：此处**不调用** `inject_at_safe_point(..., true)`，直接回到 `loop` 顶部：
       1. 顶部 `inject_at_safe_point(..., false)` 会把期间到达的 user steer / agent note 注入历史并保持注入窗口开启；
       2. 顶部 `build_request_with_extension_context` 包含刚落盘的 `AssistantItem` / `ReasoningItem` / `BackendToolCallItem`；
       3. 顶部 `auto || hard` 压缩门控按最新 token 占用执行必要压缩；
       4. 生成新 `request_id` 发起一次完整的采样请求。
   - 若已连续满 8 次（`paused_turn_continuations == MAX_PAUSED_TURN_CONTINUATIONS`）或非 `PauseTurn`，落入原有收尾路径（`over_window` 兜底检查 + `inject_at_safe_point(..., true)` -> `TurnOutcome::Completed { final_text }`）。
5. **含工具调用分支（`!tool_calls.is_empty()`）**：
   - 进入工具处理前执行 `paused_turn_continuations = 0;`（无论正常执行工具还是因 `MaxTokens` 将截断工具标记失败，只要该轮模型产出了工具调用即重置连续无工具暂停计数，与 `oh-my-pi` 一致）。

### 5.4 `crates/shell` 子代理镜像与 `crates/tandrio` TUI 多轮无工具流式分段对齐

1. **子代理 `StreamStarted` 事件透传（设计拍板，`crates/shell/src/subagents/manager.rs`）**
   - 在 `mirrored_child_event` 与 `handle_child_event` 中放行 `SessionEvent::StreamStarted` 进入 `SessionEvent::SubagentTranscript`，确保真实运行中的子代理在发生无工具 `PauseTurn` 重采样时，TUI 子代理面板能收到每轮采样的流起点边界。
2. **主会话与子代理 Transcript 气泡封口（`crates/tandrio/src/tui/transcript.rs`）**
   - `SessionEvent::StreamStarted`：调用 `self.finish_thought(tick); self.finish_assistant();`，使新一轮模型请求开启前将上一轮流式气泡封口（`live = false`）；若前一次请求因零输出重试未产生气泡，该调用为空操作。
   - `append_assistant`：仅当 `self.entries.last_mut()` 是 `TranscriptEntry::Assistant { live: true, .. }` 时才向其 `buf` 追加文本；若上一条已是 `live: false`（例如上一轮 `PauseTurn` 已在新的 `StreamStarted` 时封口），则新建一条 `TranscriptEntry::Assistant`。
   - **设计拍板（不新增单流内消息分段事件）**：不扩展 `sampler::Delta` / `SamplingEvent` / `SessionEvent` 去表达单次 SSE 流内连续无 reasoning 间隔的多 `phase` message 边界（实际 Codex 多段输出通常夹带 reasoning delta 或跨 `PauseTurn` 请求，现有 `ReasoningDelta` + `StreamStarted` 已自然分段）。
3. **子代理面板回放去重对齐（设计拍板，`crates/tandrio/src/tui/app/subagent_transcript.rs`）**
   - 按 `StreamStarted`（忽略无任何文本/思考增量的空重试流）将无工具区间切分为独立采样步：对已在 `.jsonl` 尾部落盘匹配的采样步跳过重复的 `TextDelta` / `ReasoningDelta`，仅回放尚未落盘的尾步增量。
   - 在 `window_matches_turn` 校验 `TurnOutcome::Completed { final_text }` 是否已落盘时，除匹配单条无工具 `AssistantItem`（`a.content == *final_text`）外，还支持匹配尾部连续无工具 `AssistantItem` 子序列的拼接结果等于 `*final_text`（兼容单次终态响应因 `phase` 变化拆出多条 `AssistantItem` 的情况）。

## 6. 留给实现者的细节（Left to Builder）

- `AssistantItem` 新增 `phase: None` 后各测试文件中结构体字面量的机械补齐方式（直接补字段或提供便捷构造函数）。
- `subagent_transcript.rs` 中多段 `StreamStarted` 步切分的内部辅助函数组织与命名。
- 单测与集成测试的具体文件分布（建议覆盖：`protocol` 编解码测试、`sampler` 的 `messages_sse` / `responses_sse` 测试、`shell` 的 `turn_loop` 8 次上限 + 工具清零 + `max_turns` + steer 交互测试、`tandrio` 的 `transcript` 与 `subagent_transcript` 多轮无工具流式测试）。
