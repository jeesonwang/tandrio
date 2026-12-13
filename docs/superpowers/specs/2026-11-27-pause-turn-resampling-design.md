# 暂停轮（`pause_turn`）重采样上限与回放保真设计

日期：2026-11-27（2026-11-28 合并 ACP 后补齐 §5.5；2026-12-13 按评审意见补充消息分类、取消与压缩边界、Commentary 过滤、总暂停上限、未知 `phase`/跨路由门控及 `web_search_call` 流式兜底）  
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
- 在 `protocol::StopReason` 中显式建模 `PauseTurn`，并在 Responses 流解码器中覆盖 `end_turn: false` 与无可见输出的已完成 `web_search_call`（含流式 `response.web_search_call.completed` 兜底）两类非终结停止信号。
- 在 `AssistantItem` 中以向后兼容的可选字段保留 Responses `"message"` 的 `phase`（已知值 `commentary` / `partial_answer` / `final_answer` 及未知值 `Other(String)` 原样持久化），仅在同路由/模型下回写已知 `"phase"`，避免跨 Responses 兼容网关/模型切换时被拒，同时避免 Codex 续跑时将进度播报误判为最终回答。
- 在 `shell` 会话循环（`process_conversation_turn`）中支持通用 `StopReason::PauseTurn` 自动续跑：将刚产出的响应项（`AssistantItem`、`ReasoningItem`、`BackendToolCallItem` 等）原样落盘后，发起一次完整的下轮模型请求（走正常的循环顶部安全点注入、预检自动/硬压缩与配额估算）。
- 明确暂停续跑间的消息分类边界：仅**用户本人发送的 steer** 能在安全点注入并重置连续暂停计数与最终文本候选；用户 `queue` 等回合结束；`note` 与子代理/后台任务完成通知按既有交付规则处理（本就应在安全点交付的 agent inbox 消息可注入），但**不重置暂停计数、不清空最终文本候选**。
- 限制连续无工具调用的 `PauseTurn` 重采样最多 **8 次**（`MAX_PAUSED_TURN_CONTINUATIONS = 8`，即连续无工具段内最多 1 次初始 + 8 次续跑 = 9 次逻辑主采样轮次，不含传输重试与压缩摘要请求），并增加**单用户回合总暂停次数上限 24 次**（`MAX_TOTAL_PAUSED_TURN_CONTINUATIONS = 24`）；连续计数器仅在**用户 steer 注入**或**工具批次至少有一项成功执行并产生有效结果**（不含 `MaxTokens` 截断或全失败/拒绝）时清零；触及上限时干净结束本轮并发送用户可见提示（`SessionEvent::Notice`）。
- 保证 `final_text` 语义保真：显式标记为 `AssistantPhase::Commentary` 的进度播报不得充当最终回答或写入 `last_paused_text`；仅 `PartialAnswer`、`FinalAnswer`、`Other(_)` 及未标 `phase`（`None`）的非空白文本可作为有效回答候选。跨 `PauseTurn` 续跑后若终结响应自身无有效回答文本，回退保留同段最近一次有效回答文本；若全程仅 `Commentary` 或空响应且触及上限，返回 `TurnOutcome::Empty` 并附提示，避免 `headless`、子代理 `TurnResult` 与 ACP 把进度话当最终答案。
- 保证 TUI 主会话（`TranscriptModel`）与子代理面板（`subagent_transcript`）在无工具连续多轮流式采样时，每轮流独立成段，不把两轮文本粘连到同一个气泡，与 `.jsonl` 持久化恢复结果一致。

### 非目标（Non-Goals）
- 不修改 JSONL schema 版本号（`JSONL_SCHEMA_VERSION` 保持 `4`；`AssistantItem.phase` 缺省省略序列化，已知值与未知值均序列化为扁平字符串，旧会话无缝读取）。
- 不为 Anthropic `Messages` 启用 `"pause_turn"` 自动重采样或新增服务端工具块回放协议（保持现有 `messages.rs` 行为与 `pause_turn_is_a_normal_stop` 契约，直至未来单独支持 `server_tool_use` 块捕获与原样回放）。
- 不新增用户可配置的 `MAX_PAUSED_TURN_CONTINUATIONS` / `MAX_TOTAL_PAUSED_TURN_CONTINUATIONS` 设置项，也不在本设计中另造独立于现有 `max_turns` / 内容预算的 token 或时间计费系统。
- 不为本设计重构 TUI/ACP/子代理回放的跨进程事件身份协议（`sampler` 严格只做零输出重试，无部分输出重试；`StreamStarted` 在首个 delta 与 `DisplayStarted` 之前到达，顺序确定）。

### 反目标（Anti-Goals）
- **禁止**在 `PauseTurn` 续跑点调用 `inject_at_safe_point(..., close_if_empty = true)`：续跑时本轮仍在进行，提前关闭注入窗口会导致运行中到达的 steer 被错误拒之门外或拆成独立轮次。
- **禁止**把超上限的第 8 次续跑（或总暂停第 24 次续跑）当成错误抛出，也**禁止**在达到暂停上限后因 `over_window` 或 `reported_overflow_input` 兜底硬压缩再额外触发新一轮主采样：达到重采样上限后必须按正常无工具收尾（发送 `SessionEvent::Notice` 提示，返回 `TurnOutcome::Completed` 或无有效回答时的 `TurnOutcome::Empty`），不得报 `Error` 或 `MaxTurnsReached`。
- **禁止**在 `AssistantItem` 中挂载整包 `ProviderRawItem` 来透传 Responses message：避免 `.jsonl` 双份正文膨胀，也避免在缺少配对 `rs_...` reasoning 时回放孤立 `msg_...` ID 触发网关报错。

## 3. 约束条件（Constraints）

- **向后兼容与跨路由/跨网关切换**：
  - 切换到 `Messages` 或 `ChatCompletions` 时，历史 `AssistantItem` 上的 `phase` 字段静默忽略；
  - 切换到另一家 `Responses` 兼容网关或另一模型（由历史 `ConversationItem::Route` 与 `req.provider_scope` 判定不匹配）时，旧路由产出的 `phase` 不回写；未知 `AssistantPhase::Other(_)` 仅持久化保存、不回写到请求体。
  - `web_search_call` 复用既有 `BackendToolCallItem` 的 `ProviderScope` 契约：仅同 scope 的 `Responses` 请求原样回放（剥离 `status`/`incomplete_details`），跨后端静默省略，跨 provider 模型切换与压缩沿用 `model_switch.rs` / `compact.rs` 既有规则。
- **终态错误与拒绝前置不变量**：`ResponsesAccumulator::finish` 必须先于 `PauseTurn` 判定将 `error`、`response.failed`、`status ∈ {failed, error, cancelled}`、非空 `error` 载荷以及 `incomplete` 中的 `content_filter`/`refusal`/无原因截断转为故障或 `StopReason::ProviderRefusal`；`into_response` 中 `refused` 优先于 `PauseTurn` 映射为 `StopReason::ProviderRefusal`，确保错误/取消/拒绝永不误升级为自动续跑。
- **取消（Ctrl+C）不变量**：暂停续跑不改变既有取消语义。无论取消发生在 `PauseTurn` 落盘后下一请求发出前、安全点注入中、压缩中还是流式输出中途，均直接收敛为 `TurnOutcome::Cancelled`，绝不把已输出的 `Commentary` 或 `last_paused_text` 包装为 `Completed`；排队中的未消费 steer 沿用既有取消语义。
- **压缩相互作用**：循环顶部自动/硬压缩（`CompactOutcome::Compacted`）以及各处 `HardCompactAction::Continue` 在触发续采前均须清空 `last_paused_text = None`，防止已被摘要吸收的旧文本在后续空响应时重复回吐；压缩失败/取消/未确认分支沿用现有 `turn.rs` 处理（不误消费暂停计数）。
- **`ctx.max_turns` 约束**：每次 `PauseTurn` 重采样都是一次完整模型请求，必须递增 `loop_turn_count`；若触发续跑前 `loop_turn_count >= limit`，与现有 `tool_calls.is_empty()` 分支保持一致，不再继续采样，按过滤后的有效回答文本干净收尾（`Completed { final_text }` 或 `Empty`）。
- **流式工具投机调度器清理与前置不变量**：现有 `StreamToolDispatcher` 通过 `is_early_eligible` 仅允许内置只读文件工具（`read_file` / `grep` / `list_dir`）提前进入投机执行，其它工具（含 `bash`、写文件、MCP 等）均延后至终态确认后执行；且正常 `PauseTurn` 响应不含客户端 `function_call`。进入无工具分支时仍须先调用 `stream_dispatcher.abort_discard().await` 取消任务、释放读锁并对已准备项补发 `ToolFinished(Cancelled)`。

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
   - 定义枚举（自定义扁平字符串 serde，保留未知非空字符串）：
     ```rust
     #[derive(Debug, Clone, PartialEq, Eq)]
     pub enum AssistantPhase {
         Commentary,
         PartialAnswer,
         FinalAnswer,
         Other(String),
     }
     ```
   - 提供辅助方法：`AssistantPhase::parse(&str) -> Option<Self>`、`as_str(&self) -> &str`、`is_known(&self) -> bool`、`is_commentary(&self) -> bool`。
   - `ConversationResponse` 提供 `answer_text(&self) -> String`，拼接响应中非 `AssistantPhase::Commentary` 的 assistant 文本（保留 `PartialAnswer`、`FinalAnswer`、`Other(_)` 与 `None`）。
   - `AssistantItem` 新增字段：
     ```rust
     #[serde(default, skip_serializing_if = "Option::is_none")]
     pub phase: Option<AssistantPhase>,
     ```
   - `ConversationItem::assistant(content, tool_calls)` 默认设 `phase: None`，另提供 `ConversationItem::assistant_with_phase(content, tool_calls, phase)` 供 Responses 解码器使用。
3. **Responses 请求编码（`crates/protocol/src/conversation/responses.rs`）**
   - 在 `encode_responses_with_options` 中跟踪历史 `ConversationItem::Route(route)`：
     - 取历史末尾 `last_route`（`(provider, model)`）；若存在 `Route` 项，则仅当 `last_route.model == req.provider_scope.model` 且该 `Assistant` 所在区间的 `active_route == Some(last_route)` 时才允许回写 `phase`（无任何 `Route` 项的单路由/旧历史默认允许）；
     - 且仅回写已知枚举值（`phase.is_known()`），`AssistantPhase::Other(_)` 仅持久化保存、不写入请求体。
   - **设计拍板（跨 `PauseTurn` 响应的 `fc_...` ID 边界）**：在每个 `ConversationItem::Assistant` 仅当同一次采样内存在前置 `Reasoning("rs_...")`（通过 `responses_tool_ids_paired` 显式记录，旧历史回退区间检查）时才发出 `"id": "fc_..."`，避免 `PauseTurn` 落盘无工具消息后下一轮误借前序 `rs_1` 触发网关 400。
   - `messages.rs` 与 `chat_completions.rs` 编码时不读取 `a.phase`，跨后端无缝忽略。

### 5.2 `crates/sampler`：Responses `PauseTurn` 识别与 `phase` 提取

1. **Messages 流解析保持不变（`crates/sampler/src/stream/messages.rs`）**
   - `"end_turn" | "stop_sequence" | "pause_turn"` 仍映射为 `Some(StopReason::Stop)`（原因见 §1 注释：缺少 `server_tool_use` 块回放时对 adaptive thinking 模型回放末尾 assistant 会触发 400）。
2. **Responses 流解析（`crates/sampler/src/stream/responses.rs`）**
   - **`phase` 解析、分段与精简流多段保真**：
     - 从 `"message"` item 的 `item["phase"].as_str()` 通过 `AssistantPhase::parse` 解析已知值 `"commentary"`、`"partial_answer"`、`"final_answer"`，并将其他非空字符串原样保留为 `AssistantPhase::Other(String)`（空串或缺失映射为 `None`）。
     - 在 `ResponsesAccumulator` 中维护按输出序号索引的 `streamed_items: BTreeMap<u64, StreamedItem>`，记录每个流式 `"message"` 的 `message_id`、`phase` 与 `text_ranges`；当精简流未携带 `response.output_item.done` 且 `response.completed` 未内嵌 `output` 数组（即 `self.output_items == None`）时，按 `streamed_items` 顺序逐段调用 `start_message(item.phase)` 重建多段 `AssistantItem`，各自保留独立 `phase`。
     - 在 `items_from_output` 遍历终态 `output` 时维护 `pending_phase: Option<AssistantPhase>`（每次 flush 时一并消费重置）：
       - 仅当 `tool_calls.is_empty() && !text.is_empty() && pending_phase != item_phase` 时，在遇到新的 `"message"` item 前先调用 `flush_assistant` 将前一段落定为独立无工具 `AssistantItem`，再开始累积新段并记录 `pending_phase = item_phase`。
       - 若 `tool_calls` 已非空（例如 `[commentary, function_call, final_answer]` 或夹带工具调用的段），**禁止**在后续 `"message"` 前提前 flush 带 `tool_calls` 的 `AssistantItem`——确保带 `tool_calls` 的 `AssistantItem` 与其后的 `ToolResult` 之间永远不会插入额外的无工具 `AssistantItem`（严格满足 `protocol::notice::tool_group_end` 不变量；代价是该极少见混排段的后续文本并入同一 `AssistantItem` 并沿用首段 `phase`）。
   - **SSE 事件兜底、`response.done`、终态错误拦截与 `PauseTurn` 判定**：
     - 在 `apply_at` 入口处理无 `event:` 行的 data-only SSE：`let event_type = if event == "message" { data.get("type").and_then(|v| v.as_str()).unwrap_or(event) } else { event };`（匹配 `SseParser` 缺省 `event: "message"` 的行为），并同步使用 `event_type` 分派所有事件。
     - `ResponsesAccumulator` 记录 `end_turn: Option<bool>` 与流式 `completed_web_search: bool`：
       - 在流式事件 `"response.web_search_call.completed"`、带 `status == "completed"` 的 `"response.output_item.added"`（`type == "web_search_call"`）及 `"response.output_item.done"`（`type == "web_search_call"` 且 `status` 为 `None | Some("completed")`）中同步置位 `self.completed_web_search = true`（`response.web_search_call.completed` 同时置 `self.saw_output = true`），防止精简流漏检。
       - `finish()` 统一处理 `"response.completed" | "response.done" | "response.incomplete" | "error" | "response.failed"`：先将 `error`/`response.failed`/`status ∈ {"failed", "error", "cancelled"}`/非空错误载荷转为 `note_fault`；`incomplete` 仅 `max_output_tokens`（或旧格式无原因）映射 `StopReason::MaxTokens`，`content_filter`/`refusal` 映射 `StopReason::ProviderRefusal` 并 `note_fault`；其余正常终态设 `StopReason::Stop` 并读取 `/response/end_turn`。
     - 在 `into_response` 组装完 `items` 后计算最终 `stop_reason`：
       - 若 `self.stop_reason == Some(StopReason::Stop)`：
         - 若 `output.refused || self.refused`，优先映射为 `StopReason::ProviderRefusal`；
         - 否则若响应不含客户端 `tool_calls`（`response.tool_calls().is_empty()`）：
           - 当 `self.end_turn == Some(false)` 时，升级为 `StopReason::PauseTurn`；
           - 或当 `(output.completed_web_search || self.completed_web_search)` 且响应无非空白 assistant 文本（`response.text().trim().is_empty()`；注：当前 `tandrio` 的 `AssistantItem` 仅承载文本与 `tool_calls`，不含输出图片，区别于 `oh-my-pi` 将 `image` 一并计入可见内容）时，升级为 `StopReason::PauseTurn`。
   - **客户端工具调用优先**：`crates/sampler/src/actor.rs` 的 `StreamSession::into_response` 保持现有规则——只要 `!response.tool_calls().is_empty()` 且不是 `MaxTokens` / `ModelContextWindowExceeded`，统一设为 `StopReason::ToolCalls`（因此即使 `end_turn: false` 同时带了 `function_call`，也会走工具执行分支并清零暂停计数）。

### 5.3 `crates/shell`：会话循环重采样、计数上限、消息分类与 `final_text` 保真

在 `crates/shell/src/session/turn.rs` 的 `process_conversation_turn` 中：

1. 定义常量 `pub(crate) const MAX_PAUSED_TURN_CONTINUATIONS: u32 = 8;` 与 `pub(crate) const MAX_TOTAL_PAUSED_TURN_CONTINUATIONS: u32 = 24;`，并在进入 `loop` 前初始化：
   - `let mut paused_turn_continuations = 0u32;`
   - `let mut total_paused_turn_continuations = 0u32;`
   - `let mut last_paused_text: Option<String> = None;`（**仅**在进入 `PauseTurn` 续跑且响应含非 `Commentary` 有效回答文本时更新）。
2. **安全点消息分类（`inject_at_safe_point`）**：
   - 返回结构化 `SafePointInjection { user_steer: bool, agent_message: bool }`（不把用户 steer 与 agent inbox 通知混为单一 `bool`）。
   - 用户 `queue` 留在队列等回合结束（`lease_pending_steers` 仅租借 `inject_target == Some(&target)` 的 steer）；后台任务通知沿用回合边界/空闲唤醒（`flush_pending_task_notices`），不走安全点；agent inbox 在运行中仅按既有规则交付 `Note | Steer`（`Queue` 留箱）。
   - **仅当 `injection.user_steer == true`** 时重置 `paused_turn_continuations = 0` 并清空 `last_paused_text = None`；仅有 `injection.agent_message == true` 时不重置暂停计数、不清空 `last_paused_text`。
3. **压缩清理**：
   - 循环顶部预检触发自动/硬压缩返回 `Ok(CompactOutcome::Compacted { .. })` 并 `continue` 时，必须清空 `last_paused_text = None`（与后续 `HardCompactAction::Continue` 一致），不消耗暂停计数。
   - **上下文溢出预判（`reported_overflow_input`）**：仅当 `!pause_turn_capped` 时尝试硬压缩恢复，不误消耗暂停计数；当 `HardCompactAction::Continue` 触发重采样时清空 `last_paused_text = None`。
4. **暂停上限判定**：
   - `let pause_turn_capped = stop_reason == Some(StopReason::PauseTurn) && (paused_turn_continuations >= MAX_PAUSED_TURN_CONTINUATIONS || total_paused_turn_continuations >= MAX_TOTAL_PAUSED_TURN_CONTINUATIONS);`
   - 当本轮因 `pause_turn_capped` 真正收尾（且末尾 `inject_at_safe_point(..., true)` 未继续本轮）时，发送 `SessionEvent::Notice` 提示用户模型已达到暂停续跑上限（TUI 显示 toast，headless 打印到 stderr，ACP v2 转为 `NoticeSeverity::Info`）。
5. **空 `response.items` 分支（`response.items.is_empty()`）**：
   - 若 `stop_reason == Some(StopReason::PauseTurn)` 且 `!pause_turn_capped`：
     - 先检查 `if ctx.max_turns.is_some_and(|limit| loop_turn_count >= limit)`：若已达上限，返回 `empty_or_last_paused(&last_paused_text)`；
     - 未达上限则 `paused_turn_continuations += 1; total_paused_turn_continuations += 1; loop_turn_count += 1; continue;`（无需落盘空项，直接进入下一轮完整请求）。
   - 若已达上限或非 `PauseTurn`：执行 `inject_at_safe_point(..., true)`；若 `injection.any()`，在 `injection.user_steer` 时重置计数并清空 `last_paused_text`，递增 `loop_turn_count` 并 `continue`；否则若 `pause_turn_capped` 发送上限提示，并返回 `empty_or_last_paused(&last_paused_text)`。
6. **非空响应落盘后无工具分支（`tool_calls.is_empty()`）**：
   - 使用 `let answer_text = response.answer_text();`（排除 `AssistantPhase::Commentary`，保留 `PartialAnswer` / `FinalAnswer` / `Other(_)` / `None`），并计算 `has_visible_answer = !answer_text.trim().is_empty()` 与 `is_commentary_only`（无有效回答但含非空白 `Commentary`）。
   - 先清理 `stream_dispatcher`。
   - 若 `stop_reason == Some(StopReason::PauseTurn)` 且 `!pause_turn_capped` 且 `ctx.max_turns.is_none_or(|limit| loop_turn_count < limit)`：
     - 仅当 `has_visible_answer` 时更新 `last_paused_text = Some(answer_text)`，再递增 `paused_turn_continuations += 1; total_paused_turn_continuations += 1; loop_turn_count += 1; continue;`（**不调用** `inject_at_safe_point(..., true)`，回到 `loop` 顶部走 `inject_at_safe_point(..., false)`、预检 `auto || hard` 压缩与新 `request_id` 采样）。
   - 否则准备收尾：
     - 若非 `PauseTurn`（常规 `Stop` / `MaxTokens` 无工具）：沿用原有 `over_window` 兜底检查（若 `HardCompactAction::Continue` 触发则清空 `last_paused_text = None`）；若为 `PauseTurn`（无论触及连续/总上限还是 `max_turns`），**跳过** `over_window` 兜底重采样。
     - 若未触及 `max_turns`，执行 `inject_at_safe_point(..., true)`：若 `injection.any()`，在 `injection.user_steer` 时重置 `paused_turn_continuations = 0; last_paused_text = None;`（注意仅 agent 注入时不提前消费 `last_paused_text`），递增 `loop_turn_count` 并 `continue`。
     - 最终返回时：若 `pause_turn_capped` 先发送上限 `SessionEvent::Notice`；若 `has_visible_answer` 返回 `Completed { final_text: answer_text }`；否则若 `last_paused_text` 为 `Some(text)` 返回 `Completed { final_text: text }`；否则若 `is_commentary_only || pause_turn_capped` 返回 `TurnOutcome::Empty`（确保纯 `Commentary` 或无有效回答的暂停上限收尾不伪装成带正文完成）；其余常规无文本非空响应（如仅含 `Reasoning` 的正常 `Stop`）保持既有 `Completed { final_text: String::new() }` 语义。
7. **含工具调用分支（`!tool_calls.is_empty()`）**：
   - 进入工具处理前清空 `last_paused_text = None;`（模型已进入工具步骤，前序暂停文本不再适用）。
   - 连续计数器 `paused_turn_continuations` **不在**执行前无条件清零：仅当本批次非 `StopReason::MaxTokens` 截断、执行后返回 `ToolBatch::Continue` 且**至少有一项工具成功执行并产生有效结果**（`outcome.ok == true`）时，才清零 `paused_turn_continuations = 0`；`total_paused_turn_continuations` 在单回合内不因工具调用清零。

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
2. **停止原因映射与上限提示（`crates/acp/src/session.rs`、`crates/acp/src/events/v2.rs`）**
   - `StopReason::PauseTurn` 不设置 `StopCause::ProviderRefusal` / `TokenLimit` / `RequestLimit` / `Stationarity` / `Error`；无论续跑正常完成还是触及暂停上限干净收尾，ACP v1/v2 均保持 `end_turn`（不破坏 wire 兼容性）；触及上限时由 `SessionEvent::Notice` 转为 v2 `NoticeSeverity::Info` 向客户端呈现明确提示。

## 6. 留给实现者的细节（Left to Builder）

- `AssistantItem` 新增 `phase: None` 后各测试文件中结构体字面量的机械补齐方式（直接补字段或提供便捷构造函数）。
- `subagent_transcript.rs` 中多段 `StreamStarted` 步切分与单向游标匹配的内部辅助函数组织与命名。
- 单测与集成测试的具体文件分布（建议覆盖：`protocol` 编解码与跨 `PauseTurn` `fc_...` 隔离测试、`sampler` 的 `responses_sse` 测试、`shell` 的 `turn_loop` 8 次上限 + 工具清零 + 空尾轮 `final_text` 回退 + `max_turns` + steer 交互测试、`tandrio` 的 `transcript` 与 `subagent_transcript` 多轮重复文案流式测试）。
