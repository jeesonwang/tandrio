# 暂停轮（`pause_turn`）重采样上限与回放保真实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 为 `tandrio` 实现 `StopReason::PauseTurn` 识别、Responses `AssistantPhase` 回放保真、会话循环连续 8 次无工具重采样上限（遇工具调用清零），以及 TUI / 子代理 / ACP v2 多轮无工具流式分段对齐。

**Architecture:** 自底向上分层落地：`protocol` 定义 `StopReason::PauseTurn` 与向后兼容的 `AssistantItem.phase` 并加固 Responses 跨响应 `fc_...` ID 边界；`sampler` 在 Responses 流解码器支持 data-only SSE 与 `response.done`，识别 `end_turn: false` 与无非空白输出的已完成 `web_search_call` 并按 `phase` 安全分段；`shell` 在 `process_conversation_turn` 实现 `MAX_PAUSED_TURN_CONTINUATIONS = 8` 续跑循环、`last_paused_text` 保真与子代理 `StreamStarted` 镜像；`acp` 与 `tandrio` TUI 分别在 `StreamStarted` 封口旧气泡并按单向游标去重子代理回放。

**Tech Stack:** Rust 2021、Tokio、Serde / `serde_json`、`wiremock`、`tempfile`、现有 workspace crates（`protocol`、`sampler`、`chat`、`shell`、`acp`、`tandrio`）。

**Spec:** [docs/superpowers/specs/2026-11-27-pause-turn-resampling-design.md](file:///Users/wjs/work/ossp/tandrio/docs/superpowers/specs/2026-11-27-pause-turn-resampling-design.md)（基线提交 `28ca1ed1`）。

## Global Constraints

- JSONL schema 版本保持 `JSONL_SCHEMA_VERSION = 4`；`AssistantItem.phase` 使用 `#[serde(default, skip_serializing_if = "Option::is_none")]`，旧 JSONL 无缝反序列化且跨后端（`Messages` / `ChatCompletions`）编码自动忽略。
- Anthropic `Messages` 保持 `"pause_turn" => StopReason::Stop` 不变（不得改为 `PauseTurn`，保持 `pause_turn_is_a_normal_stop` 契约）。
- 暂停轮连续重采样上限固定为常量 `MAX_PAUSED_TURN_CONTINUATIONS = 8`（初始 1 次 + 最多 8 次续跑 = 最多 9 次请求），不新增用户配置项；仅在响应携带客户端 `tool_calls` 时清零计数，不在 steer / inbox 注入时清零。
- 续跑点禁止调用 `inject_at_safe_point(..., close_if_empty = true)`；达到 8 次上限收尾时禁止报 `Error` / `MaxTurnsReached`，且必须跳过 `over_window` 兜底硬压缩重采样。
- 每次 `PauseTurn` 重采样都递增 `loop_turn_count` 并受 `ctx.max_turns` 约束；触及 `max_turns` 时按无工具分支干净返回 `TurnOutcome::Completed`（或无非空前序文本时返回 `Empty`）。
- 任何携带 `tool_calls` 的 `AssistantItem` 与其后的 `ToolResult` 之间禁止插入额外的无工具 `AssistantItem`（严格守住 `protocol::notice::tool_group_end` 不变量）。
- 每个任务独立可测、独立提交；暂存提交时只包含本任务改动文件，禁止触碰工作区中无关的未跟踪文件（如 `docs/superpowers/specs/2026-11-28-read-before-edit-design.md`、`evidence/`）。

## Review Focus

1. **第 9 次请求（满 8 次 `PauseTurn` 上限）恰好触发 `over_window`**：若不跳过 `over_window` 硬压缩续跑，会多发第 10 次模型请求突破硬上限 → 由 **Task 3** 单测 `pause_turn_cap_skips_over_window_recompact_tenth_sample` 锁定。
2. **第 1 轮 `PauseTurn` 输出了正文，续跑终结轮仅含 `Reasoning` 或空 `items`**：若 `final_text` 仅取尾轮 `response.text()`，`headless` 与子代理 `TurnResult` 会变为空串；反之尾轮有新文本时不得把前序进度话拼进 `final_text`，且非 `PauseTurn` 轮次不得污染既有 `TurnOutcome::Empty` 语义 → 由 **Task 3** 单测 `pause_turn_preserves_last_paused_text_only_when_terminal_has_no_text` 锁定。
3. **Responses 终态输出 `[function_call, message(phase)]` 与同响应后跨 `PauseTurn` 的 `[Reasoning("rs_1"), Assistant(Commentary, [])]` + `[Assistant(tool_calls: ["c2|fc_2"])]`**：前者拆分会破坏 `notice::tool_group_end` 抛 `UnfinishedToolGroup`，后者不清零 `can_replay_tool_item_ids` 会发出孤立 `"id": "fc_2"` 触发 Responses 400 → 分别由 **Task 2** 与 **Task 1** 单测锁定。
4. **子代理多轮 `PauseTurn` 产出完全相同的进度文案（如连续两轮 `"still working"`，第 1 轮已落盘、第 2 轮正在流式输出）**：无游标的 `.any()` 查找会误吞正在流式输出的第 2 轮 → 由 **Task 5** 单测 `subagent_replay_forward_cursor_does_not_swallow_duplicate_live_progress` 锁定。
5. **`PauseTurn` 期间有用户 steer 入队**：若续跑错误关闭注入窗口，steer 会被拆成独立新轮而非注入第 2 次采样；若 steer 错误清零 `paused_turn_continuations`，持续暂停的后端会绕过 8 次上限 → 由 **Task 3** 单测 `pause_turn_folds_mid_turn_steer_without_resetting_continuation_cap` 锁定。

---

## 文件结构与职责边界

| Task | 涉及文件 | 职责 |
| --- | --- | --- |
| Task 1 | `crates/protocol/src/conversation.rs`、`crates/protocol/src/conversation/responses.rs`、`crates/protocol/tests/{responses,messages,chat_completions}.rs` 及 workspace 40 处 `AssistantItem` 字面量 | 定义 `StopReason::PauseTurn`、`AssistantPhase`、`AssistantItem.phase`、`ConversationItem::assistant_with_phase`；Responses 编码回写 `phase` 并按 `Assistant` 边界清零 `can_replay_tool_item_ids` |
| Task 2 | `crates/sampler/src/stream/responses.rs`、`crates/sampler/tests/responses_sse.rs` | Responses 解码 `end_turn: false`、无可见输出的已完成 `web_search_call`、`phase` 分段与 `output_item.added` 兜底 |
| Task 3 | `crates/shell/src/session/turn.rs`、`crates/shell/src/subagents/manager.rs`、`crates/shell/tests/turn_loop.rs`、`crates/shell/src/subagents/manager_tests.rs` | `MAX_PAUSED_TURN_CONTINUATIONS = 8` 重采样循环、`last_paused_text` 保真、满上限跳过 `over_window`、子代理 `mirrored_child_event` 放行 `StreamStarted` |
| Task 4 | `crates/acp/src/events/v2.rs`、`crates/acp/src/session_receipt_tests.rs` | ACP v2 在 `StreamStarted` 封口旧 `assistant`/`thought` 并验证 `PauseTurn` 映射 `EndTurn` 与独立 `messageId` |
| Task 5 | `crates/tandrio/src/tui/transcript.rs`、`crates/tandrio/src/tui/app/subagent_transcript.rs`、`crates/tandrio/src/tui/app/tests/subagents.rs` | 主会话 `StreamStarted` 封口气泡 + `append_assistant` 仅追加 `live: true`；子代理按 `StreamStarted` 单向游标去重与 `window_matches_turn` 多段拼接匹配 |

---

### Task 1: `protocol` 停止原因、`AssistantPhase` 与 Responses 编码边界

**Files:**
- Modify: `crates/protocol/src/conversation.rs:242-252, 585-595, 1215-1235, 1510-1525`
- Modify: `crates/protocol/src/conversation/responses.rs:51-74`
- Modify: 现有测试中构造 `AssistantItem { ... }` 的 40 处字面量（分布在 `crates/chat/tests/{persist,session_transactions}.rs`、`crates/chat/src/{persist,handle}.rs`、`crates/shell/tests/{background_tasks,turn_loop,skills_history}.rs`、`crates/shell/src/session/{compact,tasks,turn}.rs`、`crates/shell/src/subagents/manager_tests.rs`、`crates/tandrio/src/tui/transcript.rs`）
- Test: `crates/protocol/tests/responses.rs`、`crates/protocol/tests/messages.rs`、`crates/protocol/tests/chat_completions.rs`

**Interfaces:**
- Consumes: 现有 `protocol::ConversationItem`、`protocol::AssistantItem`、`protocol::StopReason`、`encode_responses`
- Produces:
  - `pub enum StopReason { Stop, PauseTurn, ToolCalls, MaxTokens, ModelContextWindowExceeded, ProviderRefusal }`（serde `snake_case` -> `"pause_turn"`）
  - `pub enum AssistantPhase { Commentary, PartialAnswer, FinalAnswer }`（`Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq`，serde `snake_case`，通过 `pub use conversation::*;` 自动导出为 `protocol::AssistantPhase`）
  - `AssistantItem.phase: Option<AssistantPhase>`（`#[serde(default, skip_serializing_if = "Option::is_none")]`）
  - `ConversationItem::assistant_with_phase(content: impl Into<String>, tool_calls: Vec<ToolCall>, phase: Option<AssistantPhase>) -> Self`

- [ ] **Step 1: Write failing protocol tests**

在 `crates/protocol/tests/responses.rs` 新增 3 个测试，在 `crates/protocol/tests/messages.rs` 与 `crates/protocol/tests/chat_completions.rs` 各新增 1 个忽略 `phase` 的测试：

```rust
// crates/protocol/tests/responses.rs
#[test]
fn assistant_phase_encodes_on_responses_and_deserializes_legacy_without_phase() {
    let legacy: ConversationItem = serde_json::from_str(
        r#"{"type":"assistant","content":"legacy"}"#,
    )
    .unwrap();
    assert!(matches!(legacy, ConversationItem::Assistant(ref a) if a.phase.is_none()));

    let target = scope(ApiBackend::Responses, "openai", "gpt-test");
    let items = vec![
        ConversationItem::user("go"),
        ConversationItem::assistant_with_phase(
            "Scanning...",
            vec![],
            Some(AssistantPhase::Commentary),
        ),
        ConversationItem::assistant_with_phase(
            "Done.",
            vec![],
            Some(AssistantPhase::FinalAnswer),
        ),
    ];
    let body = encode_responses(&ConversationRequest::new(target, items, vec![])).unwrap();
    let assistant_msgs: Vec<_> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v["type"] == "message" && v["role"] == "assistant")
        .collect();
    assert_eq!(assistant_msgs.len(), 2);
    assert_eq!(assistant_msgs[0]["phase"], "commentary");
    assert_eq!(assistant_msgs[1]["phase"], "final_answer");
}

#[test]
fn stop_reason_pause_turn_serializes_as_snake_case() {
    let encoded = serde_json::to_string(&StopReason::PauseTurn).unwrap();
    assert_eq!(encoded, r#""pause_turn""#);
    assert_eq!(
        serde_json::from_str::<StopReason>(&encoded).unwrap(),
        StopReason::PauseTurn
    );
}

#[test]
fn function_call_after_paused_toolless_assistant_does_not_borrow_prior_reasoning() {
    let target = scope(ApiBackend::Responses, "openai", "gpt-test");
    let items = vec![
        ConversationItem::user("scan"),
        ConversationItem::Reasoning(ReasoningItem {
            scope: target.clone(),
            text: Some("plan".into()),
            encrypted: Some("enc-1".into()),
            id: Some("rs_1".into()),
            raw: Some(raw(
                r#"{"type":"reasoning","id":"rs_1","encrypted_content":"enc-1","summary":[]}"#,
            )),
            duration_ms: None,
        }),
        ConversationItem::assistant_with_phase(
            "Scanning...",
            vec![],
            Some(AssistantPhase::Commentary),
        ),
        ConversationItem::assistant(
            "",
            vec![ToolCall {
                id: "c2|fc_next".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        ),
    ];
    let body = encode_responses(&ConversationRequest::new(target, items, vec![])).unwrap();
    let call = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["type"] == "function_call")
        .unwrap();
    assert_eq!(call["call_id"], "c2");
    assert!(call.get("id").is_none(), "must not borrow rs_1 across pause_turn: {call}");
}
```

在 `crates/protocol/tests/messages.rs` 与 `crates/protocol/tests/chat_completions.rs` 分别断言：对包含 `ConversationItem::assistant_with_phase("Scanning...", vec![], Some(AssistantPhase::Commentary))` 的请求编码成功，且输出 JSON 中不包含 `"phase"` 键。

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p protocol --test responses assistant_phase_encodes_on_responses_and_deserializes_legacy_without_phase`
Expected: FAIL 编译错误（缺少 `AssistantPhase`、`assistant_with_phase`、`StopReason::PauseTurn`）。

- [ ] **Step 3: Implement `protocol` types, Responses encoder, and update `AssistantItem` literals**

1. 在 `crates/protocol/src/conversation.rs`：
   - 定义 `pub enum AssistantPhase { Commentary, PartialAnswer, FinalAnswer }`（`#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]`、`#[serde(rename_all = "snake_case")]`）。
   - 给 `AssistantItem` 增加 `#[serde(default, skip_serializing_if = "Option::is_none")] pub phase: Option<AssistantPhase>`。
   - 给 `StopReason` 增加 `PauseTurn` 变体。
   - `ConversationItem::assistant` 委托给新增的 `pub fn assistant_with_phase(content: impl Into<String>, tool_calls: Vec<ToolCall>, phase: Option<AssistantPhase>) -> Self`。
2. 在 `crates/protocol/src/conversation/responses.rs` 的 `ConversationItem::Assistant(a)` 分支：
   - 若 `!a.content.is_empty()`，当 `let Some(phase) = a.phase` 时给消息 JSON 写入 `msg["phase"] = json!(phase)`。
   - 在该分支处理完 `for tc in &a.tool_calls` 后，设置 `can_replay_tool_item_ids = false;`（同一 `AssistantItem` 内的 `tool_calls` 仍能复用前序 `rs_...`，但下一条 `AssistantItem` 不会跨 `PauseTurn` 借用）。
3. 补齐 workspace 中全部 40 处 `AssistantItem { ... }` 结构体字面量的 `phase: None`。

- [ ] **Step 4: Run tests and workspace check**

Run: `cargo test -p protocol && cargo check --workspace --all-targets`
Expected: 全部 PASS，无编译错误或警告。

- [ ] **Step 5: Commit**

```bash
git add crates/protocol crates/chat crates/shell crates/tandrio
git commit -m "feat(protocol): add StopReason::PauseTurn, AssistantPhase, and Responses phase replay"
```

---

### Task 2: `sampler` Responses `PauseTurn` 判定与 `phase` 提取

**Files:**
- Modify: `crates/sampler/src/stream/responses.rs:243-360, 399-445, 566-652`
- Test: `crates/sampler/tests/responses_sse.rs`

**Interfaces:**
- Consumes: `protocol::{AssistantPhase, ConversationItem::assistant_with_phase, StopReason::PauseTurn}`（来自 Task 1）
- Produces: `ResponsesAccumulator::into_response` 输出：
  - `response.stop_reason == Some(StopReason::PauseTurn)`（当 Responses `end_turn == Some(false)` 且无客户端 `tool_calls`，或存在已完成/无 `status` 的 `web_search_call` 且无可见文本与客户端 `tool_calls`）
  - 带 `phase: Option<AssistantPhase>` 的 `ConversationItem::Assistant`（含多 `phase` 无工具分段及 `output_item.added` 兜底）

- [ ] **Step 1: Write failing Responses SSE tests**

在 `crates/sampler/tests/responses_sse.rs` 新增以下测试（并核实 `crates/sampler/tests/messages_sse.rs` 的 `pause_turn_is_a_normal_stop` 保持原样）：

```rust
#[test]
fn completed_end_turn_false_maps_to_pause_turn_and_preserves_phase() {
    let mut acc = ResponsesAccumulator::new(responses_scope());
    apply_responses(
        &mut acc,
        "response.output_item.done",
        r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"msg_1","role":"assistant","status":"completed","phase":"commentary","content":[{"type":"output_text","text":"Scanning the repo first."}]}}"#,
    );
    apply_responses(
        &mut acc,
        "response.completed",
        r#"{"type":"response.completed","response":{"id":"resp_paused","status":"completed","end_turn":false}}"#,
    );
    let response = acc.into_response().unwrap();
    assert_eq!(response.stop_reason, Some(StopReason::PauseTurn));
    assert!(matches!(
        &response.items[..],
        [ConversationItem::Assistant(a)]
            if a.content == "Scanning the repo first." && a.phase == Some(AssistantPhase::Commentary)
    ));
}

#[test]
fn completed_end_turn_false_with_function_call_prefers_tool_calls() {
    // response.output_item.done(message phase=commentary) + response.output_item.done(function_call c1)
    // + response.completed(end_turn=false)
    // 通过 SamplerHandle 端到端或直接检查 into_response:
    // assert_ne!(response.stop_reason, Some(StopReason::PauseTurn));
    // assert_eq!(response.tool_calls().len(), 1);
    // 端到端 SamplerHandle 断言 response.stop_reason == Some(StopReason::ToolCalls)
}

#[test]
fn completed_web_search_without_visible_output_maps_to_pause_turn() {
    // 1) web_search_call status="completed" 且无 message/function_call -> Some(StopReason::PauseTurn)
    // 2) web_search_call 省略 status 且无 message/function_call -> Some(StopReason::PauseTurn)
    // 3) web_search_call status="completed" + 仅空白 message(" \n\t") -> Some(StopReason::PauseTurn)
    // 4) web_search_call status="completed" + message("done") -> Some(StopReason::Stop)
    // 5) web_search_call status="in_progress" 且无 message -> Some(StopReason::Stop)
}

#[test]
fn data_only_sse_and_response_done_dispatch_end_turn_and_status() {
    // 1) 省略 `event:` 行的 data-only SSE（SseParser 输出 event="message"，type 在 JSON body 内）携带 response.done + end_turn: false -> Some(StopReason::PauseTurn)
    // 2) response.completed + end_turn: true -> Some(StopReason::Stop)
    // 3) response.done + status: "incomplete" -> Some(StopReason::MaxTokens)（不误升为 PauseTurn）
}

#[test]
fn multi_phase_toolless_messages_split_while_tool_group_stays_single_assistant() {
    // 1) [message(commentary, "Checking."), message(final_answer, "Ready.")]
    //    -> 2 条 AssistantItem: (Commentary, "Checking.") 与 (FinalAnswer, "Ready.")
    // 2) [function_call(c1), message(commentary, "Running.")]
    //    -> 1 条 AssistantItem（tool_calls=[c1], content="Running.", phase=Some(Commentary)）
    //    且加上 ToolResult(c1) 和 BackgroundTaskNotice 后 normalize_notices 返回 Ok(...)
}

#[test]
fn delta_only_stream_preserves_phase_from_output_item_added_and_pause_turn() {
    // response.output_item.added(type=message, phase=partial_answer)
    // + response.output_text.delta("Part 1.")
    // + response.completed(response: { end_turn: false })（无 output、无 output_item.done）
    // -> stop_reason == Some(StopReason::PauseTurn), Assistant(content="Part 1.", phase=Some(PartialAnswer))
}
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p sampler --test responses_sse completed_end_turn_false_maps_to_pause_turn_and_preserves_phase`
Expected: FAIL（`stop_reason` 当前为 `Some(StopReason::Stop)` 且 `phase` 为 `None`）。

- [ ] **Step 3: Implement `phase` parsing & `PauseTurn` promotion in `crates/sampler/src/stream/responses.rs`**

1. 新增私有辅助函数 `parse_assistant_phase(raw: Option<&str>) -> Option<AssistantPhase>`：仅映射 `"commentary" | "partial_answer" | "final_answer"`，其它返回 `None`。
2. 新增私有辅助函数 `flush_assistant_with_phase(items: &mut Vec<ConversationItem>, text: &mut String, tools: &mut Vec<ToolCall>, phase: &mut Option<AssistantPhase>)`：非空时推入 `ConversationItem::assistant_with_phase(take(text), take(tools), phase.take())`，否则清空 `*phase = None`。
3. 更新 `items_from_output`：
   - 维护 `pending_phase: Option<AssistantPhase> = None`，在 `Some("reasoning")`、`Some(_)`（`BackendToolCall`）及函数末尾统一调用 `flush_assistant_with_phase`。
   - 在 `Some("message")` 分支：提取 `item_phase = parse_assistant_phase(item["phase"].as_str())`。**仅当** `tool_calls.is_empty() && !text.is_empty() && pending_phase != item_phase` 时先调用 `flush_assistant_with_phase`；随后若 `pending_phase.is_none()` 则设置 `pending_phase = item_phase`（当 `tool_calls` 非空且此前未设 `phase` 时也允许附着 `item_phase`），再追加 `output_text`。
4. 在 `ResponsesAccumulator` 新增字段 `end_turn: Option<bool>` 与 `streamed_phase: Option<AssistantPhase>`，并加固 `apply_at` 与终态事件分发：
   - `apply_at` 入口解析 `let event_type = if event == "message" { data.get("type").and_then(|v| v.as_str()).unwrap_or(event) } else { event };`，后续 `match event_type` 覆盖无 `event:` 行的 data-only SSE。
   - `response.output_item.added`：若 `item["type"].as_str() == Some("message")`，记录 `self.streamed_phase = parse_assistant_phase(item["phase"].as_str())` 后返回 `Ok(vec![])`。
   - `"response.completed" | "response.done"`：根据 `data.pointer("/response/status").and_then(serde_json::Value::as_str)` 分派终态原因（`Some("incomplete")` 映射为 `StopReason::MaxTokens`，其余为 `StopReason::Stop`），并记录 `self.end_turn = data.pointer("/response/end_turn").and_then(serde_json::Value::as_bool)`（保留对 `usage` / `output_items` 的提取）。
   - `into_response`：
     - 先根据 `self.output_items` 计算 `has_completed_web_search`（存在 `item.value["type"].as_str() == Some("web_search_call")` 且 `matches!(item.value.get("status").and_then(|s| s.as_str()), None | Some("completed"))`）。
     - `self.output_items == None` 兜底构造时使用 `ConversationItem::assistant_with_phase(self.content, tools, self.streamed_phase)`。
     - 组装 `response` 后，若 `response.stop_reason == Some(StopReason::Stop) && response.tool_calls().is_empty()`，且满足 `self.end_turn == Some(false) || (has_completed_web_search && response.text().trim().is_empty())`，将 `response.stop_reason = Some(StopReason::PauseTurn)`。

- [ ] **Step 4: Run sampler tests**

Run: `cargo test -p sampler`
Expected: `sampler` 全部单测与集成测试 PASS（含既有 `messages_sse::pause_turn_is_a_normal_stop` 与 `responses_sse::completed_output_captures_reasoning_before_assistant_and_keeps_raw_lexically`）。

- [ ] **Step 5: Commit**

```bash
git add crates/sampler/src/stream/responses.rs crates/sampler/tests/responses_sse.rs
git commit -m "feat(sampler): decode Responses pause_turn and assistant phase"
```

---

### Task 3: `shell` 暂停轮重采样上限、文本保真与子代理 `StreamStarted` 镜像

**Files:**
- Modify: `crates/shell/src/session/turn.rs:855-875, 1115-1315`
- Modify: `crates/shell/src/subagents/manager.rs:214-235`
- Test: `crates/shell/tests/turn_loop.rs`、`crates/shell/src/subagents/manager_tests.rs`

**Interfaces:**
- Consumes: `protocol::StopReason::PauseTurn`、`protocol::AssistantPhase`（来自 Task 1）
- Produces:
  - `pub(crate) const MAX_PAUSED_TURN_CONTINUATIONS: u32 = 8;`（`crates/shell/src/session/turn.rs`）
  - `process_conversation_turn` 对 `StopReason::PauseTurn` 的续跑上限（1 初始 + 最多 8 续跑 = 9 次）、工具调用清零、无文本尾轮 `final_text` 回退
  - `mirrored_child_event` 对 `SessionEvent::StreamStarted` 返回 `true`（经 `handle_child_event:8470` 自动透传至 `SessionEvent::SubagentTranscript`）

- [ ] **Step 1: Write failing shell turn-loop and subagent-mirror tests**

在 `crates/shell/tests/turn_loop.rs` 新增以下测试，并在 `crates/shell/src/subagents/manager_tests.rs` 新增 `mirrored_child_event_forwards_stream_started`：

```rust
// crates/shell/tests/turn_loop.rs
#[tokio::test]
async fn pause_turn_replays_assistant_with_phase_and_resamples_until_stop() {
    // ScriptedResponse 1: Assistant("Scanning...", phase=Commentary), stop_reason=PauseTurn
    // ScriptedResponse 2: Assistant("All done.", phase=FinalAnswer), stop_reason=Stop
    // 断言：
    // - TurnOutcome::Completed { final_text: "All done." }
    // - 共收到 2 次模型请求
    // - 整个 turn 期间 SessionEvent::TurnEnded 仅发出 1 次
    // - 第 2 次请求的 req.items 末尾为 Assistant("Scanning...", phase=Some(Commentary))，中间无合成 User/ToolResult
}

#[tokio::test]
async fn pause_turn_caps_at_eight_continuations_and_ends_cleanly() {
    // 准备 12 个连续 PauseTurn("still working") 响应
    // 断言：
    // - 实际请求总数 == 9（初始 1 + 8 次续跑）
    // - 返回 TurnOutcome::Completed { final_text: "still working" }（不是 Error / MaxTurnsReached）
}

#[tokio::test]
async fn pause_turn_cap_skips_over_window_recompact_tenth_sample() {
    // 使用 scripted_handle_with_limits 设置较小 context_window，使第 9 次 PauseTurn 响应后 ledger_effective > window
    // 准备 9 个 PauseTurn + 1 个 compact summary + 1 个第 10 次响应
    // 断言：
    // - 实际采样请求数 == 9（未触发第 9 次之后的 over_window compact 与第 10 次请求）
    // - 返回 TurnOutcome::Completed
}

#[tokio::test]
async fn pause_turn_counter_resets_when_intervening_tool_call_runs() {
    // 5 次 PauseTurn -> 1 次带只读工具调用（如 list_dir）-> 8 次 PauseTurn -> 1 次 Stop("done")
    // 断言：总共发出 5 + 1 + 8 + 1 = 15 次请求，最终返回 TurnOutcome::Completed { final_text: "done" }
}

#[tokio::test]
async fn pause_turn_preserves_last_paused_text_only_when_terminal_has_no_text() {
    // 子用例 A：Sample 1 PauseTurn("First answer.") -> Sample 2 Stop([Reasoning("done")])
    //   => TurnOutcome::Completed { final_text: "First answer." }
    // 子用例 B：Sample 1 PauseTurn("First answer.") -> Sample 2 Stop(items=[])
    //   => TurnOutcome::Completed { final_text: "First answer." }
    // 子用例 C：Sample 1 PauseTurn("Progress...") -> Sample 2 Stop("Final answer.")
    //   => TurnOutcome::Completed { final_text: "Final answer." }（不拼接前序进度话）
}

#[tokio::test]
async fn pause_turn_respects_max_turns_limit() {
    // ctx.max_turns = Some(3)，准备 5 个 PauseTurn("step")
    // 断言：仅发 3 次请求，返回 TurnOutcome::Completed { final_text: "step" }
}

#[tokio::test]
async fn pause_turn_folds_mid_turn_steer_without_resetting_continuation_cap() {
    // 在第 1 次 PauseTurn 采样进行中发送 FollowUpRoute::Steer("focus on lib.rs")，后续持续返回 PauseTurn
    // 断言：
    // - steer 在第 2 次采样前以 interjection 注入（未拆成第二个独立 turn）
    // - 总请求数仍严格停在 9 次（steer 未重置 paused_turn_continuations）
}

#[tokio::test]
async fn empty_pause_turn_retries_up_to_cap_then_returns_empty() {
    // 10 个 items=[] 且 stop_reason=PauseTurn 的响应
    // 断言：发 9 次请求后返回 TurnOutcome::Empty
}
```

在 `crates/shell/src/subagents/manager_tests.rs`：断言 `super::mirrored_child_event(&SessionEvent::StreamStarted)` 为 `true`。

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p shell --test turn_loop pause_turn_caps_at_eight_continuations_and_ends_cleanly`
Expected: FAIL（当前仅发 1 次请求就结束了 turn）。

- [ ] **Step 3: Implement `PauseTurn` loop in `crates/shell/src/session/turn.rs` and mirror `StreamStarted` in `manager.rs`**

1. 在 `crates/shell/src/session/turn.rs`：
   - 定义 `pub(crate) const MAX_PAUSED_TURN_CONTINUATIONS: u32 = 8;`。
   - 在 `process_conversation_turn` 的 `loop` 前声明 `let mut paused_turn_continuations = 0u32;` 和 `let mut last_paused_text: Option<String> = None;`（仅在进入 `PauseTurn` 续跑时写入，避免影响非 `PauseTurn` 路径的 `TurnOutcome::Empty` 语义）。
   - 顶部 `inject_at_safe_point(..., false)` 返回 `Ok(true)` 时执行 `last_paused_text = None;`（保持 `paused_turn_continuations` 不变）。
   - 上下文溢出硬压缩路径（`reported_overflow_input` 空项分支与 `over_window` 分支）：若 `HardCompactAction::Continue` 触发重采样，清空 `last_paused_text = None;`。
   - `if response.items.is_empty()` 分支：
     - 定义 `let empty_or_last = |last: &Option<String>| match last { Some(text) => TurnOutcome::Completed { final_text: text.clone() }, None => TurnOutcome::Empty };`。
     - 若 `stop_reason == Some(StopReason::PauseTurn) && paused_turn_continuations < MAX_PAUSED_TURN_CONTINUATIONS`：若 `ctx.max_turns.is_some_and(|limit| loop_turn_count >= limit)` 返回 `empty_or_last(&last_paused_text)`；否则 `paused_turn_continuations += 1; loop_turn_count += 1; continue;`。
     - 否则走原 `max_turns` + `inject_at_safe_point(..., true)`：注入返回 `Ok(true)` 时清空 `last_paused_text = None;`、`loop_turn_count += 1; continue;`；返回 `Ok(false)` 或触及 `max_turns` 时返回 `empty_or_last(&last_paused_text)`。
   - `if tool_calls.is_empty()` 分支（已落盘非空响应）：
     - 计算 `let effective_final_text = if !final_text.is_empty() { final_text.clone() } else { last_paused_text.clone().unwrap_or_default() };`（注意此处不提前更新 `last_paused_text`）。
     - 清理 `stream_dispatcher`。
     - 若 `stop_reason == Some(StopReason::PauseTurn) && paused_turn_continuations < MAX_PAUSED_TURN_CONTINUATIONS`：若 `ctx.max_turns.is_some_and(|limit| loop_turn_count >= limit)` 返回 `TurnOutcome::Completed { final_text: effective_final_text }`；否则仅在 `!final_text.is_empty()` 时更新 `last_paused_text = Some(final_text);`，再执行 `paused_turn_continuations += 1; loop_turn_count += 1; continue;`（不调用 `inject_at_safe_point(..., true)`）。
     - 若 `stop_reason != Some(StopReason::PauseTurn)`（未触发暂停上限的常规结束），执行原 `over_window` 兜底检查（其返回与后续结束均使用 `effective_final_text`，若 `HardCompactAction::Continue` 触发则清空 `last_paused_text = None;`）；若 `stop_reason == Some(StopReason::PauseTurn)`（已满 8 次上限），**跳过** `over_window` 块直接进入 `ctx.max_turns` 与 `inject_at_safe_point(..., true)`（`Ok(true)` 时清空 `last_paused_text = None;` 后 `continue`，`Ok(false)` 返回 `TurnOutcome::Completed { final_text: effective_final_text }`）。
   - `!tool_calls.is_empty()` 分支进入工具执行前：`paused_turn_continuations = 0; last_paused_text = None;`。
2. 在 `crates/shell/src/subagents/manager.rs:214` 的 `mirrored_child_event` 匹配中加入 `SessionEvent::StreamStarted`。

- [ ] **Step 4: Run shell tests**

Run: `cargo test -p shell`
Expected: `shell` 全部单测与集成测试 PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/shell/src/session/turn.rs crates/shell/src/subagents/manager.rs crates/shell/tests/turn_loop.rs crates/shell/src/subagents/manager_tests.rs
git commit -m "feat(shell): resample pause_turn up to 8 times and mirror StreamStarted for subagents"
```

---

### Task 4: `acp` v2 `StreamStarted` 消息边界与 `PauseTurn` 端到端验证

**Files:**
- Modify: `crates/acp/src/events/v2.rs:709-735`
- Test: `crates/acp/src/events/v2.rs`、`crates/acp/src/session_receipt_tests.rs`

**Interfaces:**
- Consumes: `shell` 对 `StopReason::PauseTurn` 的续跑循环与 `SessionEvent::StreamStarted` / `DisplayStarted`（来自 Task 3）
- Produces: ACP v2 `V2Events::translate_inner` 在 `SessionEvent::StreamStarted` 重置 `self.thought = None; self.assistant = None;`

- [ ] **Step 1: Write failing ACP v2 tests**

在 `crates/acp/src/events/v2.rs` 单元测试模块新增：
```rust
#[test]
fn stream_started_opens_new_message_id_across_toolless_resamples() {
    let mut translator = V2Events::default();
    let u1 = translator.translate(&SessionEvent::StreamStarted).unwrap();
    assert!(u1.is_empty());
    let u2 = translator.translate(&SessionEvent::TextDelta { text: "Scanning...".into() }).unwrap();
    let u3 = translator.translate(&SessionEvent::StreamStarted).unwrap();
    assert!(u3.is_empty());
    let u4 = translator.translate(&SessionEvent::TextDelta { text: "All done.".into() }).unwrap();
    // 断言 u2 与 u4 均为 AgentMessage upsert（而非第二段变成 AgentMessageChunk 复用第一段 messageId）
    // 且二者的 message_id 不相等
}
```
在 `crates/acp/src/session_receipt_tests.rs` 新增集成测试 `pause_turn_continuation_completes_as_end_turn_with_distinct_v2_messages`：
- 脚本返回 `PauseTurn("Scanning...")` -> `Stop("All done.")`，断言最终 ACP stop reason 为 `EndTurn`，且 v2 实时流与重放均为两条独立 `messageId` 的 `AgentMessage`。

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p acp stream_started_opens_new_message_id_across_toolless_resamples`
Expected: FAIL（`u4` 当前复用第一段的 `messageId` 发成了 `AgentMessageChunk`）。

- [ ] **Step 3: Reset open text buffers on `SessionEvent::StreamStarted` in `crates/acp/src/events/v2.rs`**

将 `SessionEvent::StreamStarted` 从第 709 行的空操作匹配臂移出为独立分支：
```rust
SessionEvent::StreamStarted => {
    self.thought = None;
    self.assistant = None;
}
```

- [ ] **Step 4: Run acp tests**

Run: `cargo test -p acp`
Expected: `acp` 全部单测与集成测试 PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/acp/src/events/v2.rs crates/acp/src/session_receipt_tests.rs
git commit -m "feat(acp): seal v2 open message on StreamStarted for pause_turn resampling"
```

---

### Task 5: `tandrio` TUI 实时流分段封口与子代理单向游标去重

**Files:**
- Modify: `crates/tandrio/src/tui/transcript.rs:488-516, 1449-1472`
- Modify: `crates/tandrio/src/tui/app/subagent_transcript.rs:1340-1462, 1523-1535`
- Test: `crates/tandrio/src/tui/transcript.rs`、`crates/tandrio/src/tui/app/tests/subagents.rs`

**Interfaces:**
- Consumes: `SessionEvent::StreamStarted`（含 Task 3 透传进 `SubagentTranscript` 的子代理事件）与 Task 2 可能在同一终态响应拆出的多条 `AssistantItem`
- Produces:
  - `TranscriptModel`: `StreamStarted` 封口旧 `live` 思考/助手气泡，`append_assistant` 仅向 `live: true` 助手条目追加文本
  - `subagent_transcript::replay_post_persisted_mirror_events`: 按 `StreamStarted` 切分无工具采样步并在 `tail_after_results` 上用单向游标逐一匹配跳过
  - `subagent_transcript::window_matches_turn`: 支持单条或连续多条无工具 `AssistantItem` 拼接匹配 `final_text`

- [ ] **Step 1: Write failing TUI transcript & subagent replay tests**

在 `crates/tandrio/src/tui/transcript.rs` 新增：
```rust
#[test]
fn stream_started_seals_previous_assistant_for_pause_turn_resampling() {
    let mut t = TranscriptModel::default();
    t.apply_event(&SessionEvent::StreamStarted, now(), tick());
    t.apply_event(&SessionEvent::TextDelta { text: "Scanning...".into() }, now(), tick());
    t.apply_event(&SessionEvent::StreamStarted, now(), tick());
    t.apply_event(&SessionEvent::TextDelta { text: "All done.".into() }, now(), tick());
    // 断言 entries 包含两条独立 TranscriptEntry::Assistant：
    // [0]: text == "Scanning...", live == false
    // [1]: text == "All done.", live == true
}

#[test]
fn zero_output_retry_stream_started_does_not_create_empty_bubble() {
    let mut t = TranscriptModel::default();
    t.apply_event(&SessionEvent::StreamStarted, now(), tick());
    t.apply_event(&SessionEvent::Retrying { attempt: 1 }, now(), tick());
    t.apply_event(&SessionEvent::StreamStarted, now(), tick());
    t.apply_event(&SessionEvent::TextDelta { text: "ok".into() }, now(), tick());
    // 断言仅 1 条 Assistant("ok", live == true)
}
```

在 `crates/tandrio/src/tui/app/tests/subagents.rs` 新增 2 个测试：
1. `subagent_replay_forward_cursor_does_not_swallow_duplicate_live_progress`：
   - 磁盘 `items` 已有 `[User("go"), Assistant("still working")]`；
   - 内存镜像事件包含 `[PromptStarted("go"), StreamStarted, TextDelta("still working"), StreamStarted, TextDelta("still working")]`（第 1 轮已落盘，第 2 轮正在流式输出且文案相同）；
   - 打开子代理视图后断言 transcript 恰好包含 **2** 条 `TranscriptEntry::Assistant`（`[0]` `live: false`, `[1]` `live: true`，文本均为 `"still working"`），既不重复回放第 1 轮，也不吞掉第 2 轮。
2. `subagent_window_matches_turn_accepts_multi_phase_split_assistant_items`：
   - 磁盘 `items` 为 `[User("go"), Assistant("Checking.", phase=Commentary), Assistant("Ready.", phase=FinalAnswer)]`；
   - 内存镜像已收到 `TurnEnded { outcome: Completed { final_text: "Checking.Ready." } }`；
   - 打开子代理视图后断言整轮被判定为 `Persisted`，transcript 仅有 2 条 Assistant（不重复回放文本）。

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p tandrio stream_started_seals_previous_assistant_for_pause_turn_resampling`
Expected: FAIL（当前两段文本被粘成 `"Scanning...All done."`）。

- [ ] **Step 3: Implement TUI `StreamStarted` sealing and subagent forward-cursor step dedup**

1. 在 `crates/tandrio/src/tui/transcript.rs`：
   - 将 `SessionEvent::StreamStarted` 从第 488 行空操作分支拆出：
     ```rust
     SessionEvent::StreamStarted => {
         self.finish_thought(tick);
         self.finish_assistant();
     }
     ```
   - 在 `append_assistant`（第 1451 行）将模式匹配改为 `if let Some(TranscriptEntry::Assistant { text: buf, live: true, .. }) = self.entries.last_mut()`（删除对 `*live = true` 的冗余赋值）。
2. 在 `crates/tandrio/src/tui/app/subagent_transcript.rs`：
   - 在 `replay_post_persisted_mirror_events` 中针对 `replay_slice[step_start..step_end]` 引入内部辅助切分逻辑：从起点起按 `SessionEvent::StreamStarted`（仅当当前步已有非空文本或思考时开启新步，以兼容不含前导 `StreamStarted` 的旧单测与零输出重试）将无工具区间划分为采样步 `(range, live_text, live_reasoning)`。
   - 仅当 `persisted_step_cutoff.is_some() || starter_matches_for_sample` 时，在 `tail_after_results` 上以单向递增索引 `cursor: usize = 0` 依次匹配每一步：
     - 若该步有非空 `live_reasoning`，先从 `cursor` 起找下一条 `ConversationItem::Reasoning(r)` 且 `r.text.as_deref() == Some(&live_reasoning)`；若找到则推进 `cursor = pos + 1`；
     - 若该步有非空 `live_text`，从当前 `cursor` 起找下一条无工具 `ConversationItem::Assistant(a)`（或连续无工具 `AssistantItem` 拼接）等于 `live_text`；若找到则推进 `cursor = end_pos`；
     - 仅当该步包含的 `live_reasoning` / `live_text` 全部按序命中后，才将该步标记为已落盘并跳过其区间内的 `TextDelta` / `ReasoningDelta`（以及紧随其后的多余 `StreamStarted` 若前一步全跳过且该步也跳过），**一旦某步未命中立即 `break`**，确保其自身及后续实时步完整回放。
   - 在 `window_matches_turn`（第 1524 行）的 `TurnOutcome::Completed { final_text } if !final_text.trim().is_empty()` 分支，抽出辅助函数 `window_contains_toolless_assistant_text(window: &[ConversationItem], target: &str) -> bool`：先检查是否存在单条无工具 `AssistantItem` 满足 `a.content == target`，否则扫描所有连续无工具 `AssistantItem` 片段，检查是否存在任意连续子段拼接后等于 `target`。

- [ ] **Step 4: Run tandrio tests and full workspace verification**

Run:
```bash
cargo test -p tandrio
cargo test --workspace
cargo clippy --workspace --all-targets
```
Expected: 全部测试 PASS，clippy 零新告警。

- [ ] **Step 5: Commit**

```bash
git add crates/tandrio/src/tui/transcript.rs crates/tandrio/src/tui/app/subagent_transcript.rs crates/tandrio/src/tui/app/tests/subagents.rs
git commit -m "feat(tui): segment toolless pause_turn streams and dedup subagent replay with forward cursor"
```
