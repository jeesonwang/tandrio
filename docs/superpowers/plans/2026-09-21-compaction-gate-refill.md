# Compaction Gate Refill Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 堵住 2026-09-21 现场（77K/56K、compact 已成功、同轮 read 回填后残缺收轮）：同轮 85% 可再压、occupancy 不再低估、截断/超窗 Completed 走 Hard+resample、写入历史的 tool result 有 16KiB 顶。

**Architecture:** 闸门仍只在 `process_conversation_turn` 采样前（外加 persist 后超窗收轮回闸）。`CompactTurnState::allow` 用增长门（`current > last_after`）替代「Auto 终身一次」。Occupancy 取 ledger effective、请求 bytes/4、conservative 的 max。不改 full-replace 骨架、85% 公式、16k tail、two-pass/prefire。

**Tech Stack:** 现有 workspace（Rust 2021 / tokio / cargo test `--offline`）。

规格：`docs/superpowers/specs/2026-09-18-compaction-strategy-design.md` §3 / §11。

## Global Constraints

- `CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target`
- 一次 cargo 至多一个 TESTNAME；`--offline`；不要 `cargo test --workspace`
- 集成测试 `cargo test -p shell --offline --test turn_loop <filter>` 链的是非 `cfg(test)` lib，`compact_retry_delay` 为 3s；禁止退化摘要重试路径
- 成功 summarizer 响应清洗后 ≥ 500 字，用现有 `completed_compact_summary`
- 不改 85% 阈值、16k working tail、32K Fitted reserve、`CompactionCompleted` 字段、Sticky Size 语义
- 不做 Grok two-pass/prefire、Codex token-budget 换窗、过半窗旧 tool prune（规格 D4）
- 提交：显式路径，`<type>: <description>`，无 co-author trailer

## File Structure

```text
crates/shell/src/session/compact_policy.rs   # allow() 增长门对 Auto 生效
crates/shell/src/session/compact.rs          # compact_occupancy
crates/shell/src/session/turn.rs             # occupancy 入闸；MaxTokensTruncation；超窗 Completed
crates/shell/src/session/tool_calls.rs       # ToolResult content 16KiB 顶
crates/sampler/src/budget.rs                 # conservative_input_tokens() getter
crates/shell/tests/turn_loop.rs              # H1/H3/H4 集成
crates/tools/src/implementations/read_file.rs  # 若 clamp 下沉到工具层（优先 shell 一处）
```

---

### Task 1: allow 增长门 + occupancy

**Files:**
- Modify: `crates/shell/src/session/compact_policy.rs`
- Modify: `crates/sampler/src/budget.rs`
- Modify: `crates/shell/src/session/compact.rs`
- Modify: `crates/shell/src/session/turn.rs`（只改估点，不改 Completed/截断）
- Test: `crates/shell/src/session/compact_policy.rs` `compact_turn_state_allow_table`

**Interfaces:**
- Consumes: `TokenLedger::effective_input_tokens`, `RequestTokenEstimate`
- Produces:
  ```rust
  impl RequestTokenEstimate {
      pub fn input_tokens(self) -> u64;
      pub fn conservative_input_tokens(self) -> u64;
  }
  pub(crate) fn compact_occupancy(
      ledger_effective: u64,
      request: sampler::RequestTokenEstimate,
  ) -> u64 {
      ledger_effective
          .max(request.input_tokens())
          .max(request.conservative_input_tokens())
  }
  ```

- [ ] **Step 1: 改 allow 表，先让它失败**

`progressed.allow(Auto, SUPPRESS_NONE, 200)` 必须为 true（用量上升后允许第二次 Auto）。`progressed.allow(Auto, SUPPRESS_NONE, 50)` 必须为 false。

```rust
        let progressed = CompactTurnState {
            successful: 1,
            last_before: 100,
            last_after: 50,
        };
        assert!(progressed.allow(CompactTrigger::Auto, SUPPRESS_NONE, 200));
        assert!(progressed.allow(CompactTrigger::Hard, SUPPRESS_NONE, 200));
        assert!(!progressed.allow(CompactTrigger::Auto, SUPPRESS_NONE, 50));
        assert!(!progressed.allow(CompactTrigger::Hard, SUPPRESS_NONE, 50));
        assert!(!progressed.allow(CompactTrigger::Hard, SUPPRESS_NONE, 40));
```

- [ ] **Step 2: 跑 allow 表确认失败**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --lib compact_turn_state_allow_table
```

Expected: FAIL，`progressed.allow(Auto, …, 200)` 仍是 false。

- [ ] **Step 3: 实现 allow + occupancy + turn 闸门估点**

`CompactTurnState::allow`：删除 `trigger == Auto && successful >= 1 { return false }`。`successful >= 1 && current_estimate <= last_after` 对 Auto/Hard 都生效（与规格 §3.1 一致）。

`RequestTokenEstimate::conservative_input_tokens` 公开。

`crates/shell/src/session/compact.rs`：

```rust
pub(crate) fn compact_occupancy(
    ledger_effective: u64,
    request: sampler::RequestTokenEstimate,
) -> u64 {
    ledger_effective
        .max(request.input_tokens())
        .max(request.conservative_input_tokens())
}
```

`turn.rs` 采样前：

```rust
let token_estimate = estimate_request_token_budget(&req);
let estimated_input_tokens = super::compact::compact_occupancy(
    chat_request.ledger.effective_input_tokens(token_estimate.input_tokens()),
    token_estimate,
);
```

lib 单测 `compact_occupancy_takes_max_of_ledger_and_conservative`：ledger 10、input 8、conservative 12 → 12。

- [ ] **Step 4: 跑 allow 表 + occupancy + 旧闸门测试**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --lib compact_turn_state_allow_table
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop auto_compact_does_not_reenter
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop auto_then_tool_overflow
```

Expected: PASS（无增长不重入仍成立；超窗 Hard 第二次仍成立）。

- [ ] **Step 5: Commit**

```bash
git add crates/shell/src/session/compact_policy.rs crates/shell/src/session/compact.rs crates/shell/src/session/turn.rs crates/sampler/src/budget.rs
git commit -m "fix(shell): allow post-compact auto when occupancy grows"
```

---

### Task 2: 同轮 85% 回填再 Auto（H1）

**Files:**
- Test: `crates/shell/tests/turn_loop.rs`
- Modify: 仅当 Task 1 的 allow 未接入 turn 闸时改 `turn.rs`（应已接入）

**Interfaces:**
- Consumes: Task 1 `allow` + `compact_occupancy`
- Produces: `auto_then_tool_refill_past_threshold_compacts_second_time`

- [ ] **Step 1: 写失败集成测试**

窗口选能让「压完骨架 < 窗」且「加一个中等 read 后 ≥85% 且 ≤ 窗」的值。参考 `auto_then_tool_overflow_compacts_second_time`（窗 3000、README 8000 是超窗）。本测试 README 要更短，使 occupancy 落在 `[ceil(window*85/100), window]`。

```rust
#[tokio::test]
async fn auto_then_tool_refill_past_threshold_compacts_second_time() {
    let (handle, probe, chat, cwd) = spawn_session_with_chat_context_perm(
        vec![
            completed_compact_summary("auto"),
            completed_with_calls(
                "",
                vec![tool_call("c1", "read_file", r#"{"target_file":"README"}"#)],
            ),
            completed_compact_summary("refill-auto"),
            completed_text("after refill auto"),
        ],
        3000,
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    std::fs::write(cwd.join("README"), "x".repeat(1200)).unwrap();
    seed_user_turns_with(&chat, 5, &"x".repeat(800)).await;
    let mut ev = handle.subscribe().unwrap();
    let outcome = prompt_and_wait(&handle, "refill-auto", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after refill auto".into()
        }
    );
    let events = recv_until_ended(&mut ev).await;
    assert_eq!(
        compaction_completed_count(&events),
        2,
        "tool refill past 85% must Auto-compact again under window: {events:?}"
    );
    let items = chat.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(reminder)
            if reminder.content.contains(CONTINUATION_PREFIX)
                && reminder.content.contains("refill-auto")
    )));
    let _ = probe;
}
```

若 1200 字节仍超窗或仍不到 85%，按 `probe.submits` / 第一次 `CompactionCompleted.after` 微调文件长度，保持「第二次是 Auto 不是 Hard」（occupancy ≤ window）。

- [ ] **Step 2: 跑测试确认失败**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop auto_then_tool_refill_past_threshold -- --nocapture
```

Expected: FAIL，只有 1 次 `CompactionCompleted`（旧 Auto 终身一次）。

- [ ] **Step 3: 若 Task 1 已改 allow，本步应已变绿；否则补 turn 闸**

不要为了过测试把窗口降到工具 schema 就会 Hard 的 64。

- [ ] **Step 4: 再跑 H1 + 无增长不重入**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop auto_then_tool_refill_past_threshold
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop auto_compact_does_not_reenter
```

Expected: 都 PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/shell/tests/turn_loop.rs
git commit -m "test(shell): auto-compact again after in-turn 85% refill"
```

---

### Task 3: MaxTokensTruncation 走 Hard（H3）

**Files:**
- Modify: `crates/shell/src/session/turn.rs` `drain_sample` Error 分支
- Test: `crates/shell/tests/turn_loop.rs`

**Interfaces:**
- Consumes: `SamplingError::MaxTokensTruncation`；现有 Hard compact+continue
- Produces: `max_tokens_truncation_hard_compacts_and_resamples`

- [ ] **Step 1: 写失败测试**

```rust
#[tokio::test]
async fn max_tokens_truncation_hard_compacts_and_resamples() {
    let (handle, probe, chat) = spawn_session_with_chat_context(
        vec![
            ScriptedResponse::Events(vec![SamplingEvent::Error {
                request_id: String::new(),
                error: SamplingError::MaxTokensTruncation,
            }]),
            completed_compact_summary("trunc"),
            completed_text("after truncation compact"),
        ],
        3000,
    )
    .await;
    seed_user_turns_with(&chat, 5, &"x".repeat(800)).await;
    let outcome = prompt_and_wait(&handle, "trunc", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after truncation compact".into()
        }
    );
    assert!(probe.submits.load(Ordering::SeqCst) >= 3);
}
```

- [ ] **Step 2: 跑测试确认失败**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop max_tokens_truncation_hard -- --nocapture
```

Expected: FAIL，`TurnOutcome::Error`（`MaxTokensTruncation` 不是 `is_context_overflow_hint`）。

- [ ] **Step 3: 实现**

`turn.rs` overflow 条件改为：

```rust
if (error.is_context_overflow_hint()
    || matches!(error, sampler::SamplingError::MaxTokensTruncation))
    && turn.allow(CompactTrigger::Hard, ctx.compact.load(), estimated_input_tokens)
```

不要把 `MaxTokensTruncation` 改成 `Api` 变体；只扩展闸门。

- [ ] **Step 4: 跑测试**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop max_tokens_truncation_hard
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop context_overflow_compacts_once
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/shell/src/session/turn.rs crates/shell/tests/turn_loop.rs
git commit -m "fix(shell): treat output truncation as hard compact"
```

---

### Task 4: 超窗无 tool_calls Completed 走 Hard+resample（H4）

**Files:**
- Modify: `crates/shell/src/session/turn.rs` `persist_sample_response` 之后
- Test: `crates/shell/tests/turn_loop.rs`

**Interfaces:**
- Consumes: `ConversationResponse.usage`；`compact_occupancy`；Hard compact+continue
- Produces: `complete_over_window_without_tools_hard_compacts_and_resamples`

- [ ] **Step 1: 写失败测试**

给「看起来像完成」的 assistant 挂上 Complete usage，`total_tokens` 大于窗口：

```rust
fn completed_text_with_usage(text: &str, total: u64) -> ScriptedResponse {
    let mut response = ConversationResponse::assistant(text, vec![]);
    response.usage = Some(protocol::TokenUsage {
        total_tokens: Some(total),
        completeness: protocol::UsageCompleteness::Complete,
        ..Default::default()
    });
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response,
    }])
}

#[tokio::test]
async fn complete_over_window_without_tools_hard_compacts_and_resamples() {
    let (handle, _probe, chat) = spawn_session_with_chat_context(
        vec![
            completed_text_with_usage("<tool_call>", 4000),
            completed_compact_summary("over-complete"),
            completed_text("recovered"),
        ],
        3000,
    )
    .await;
    seed_user_turns_with(&chat, 5, &"x".repeat(800)).await;
    let outcome = prompt_and_wait(&handle, "over-complete", "go").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "recovered".into()
        }
    );
    let items = chat.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::SystemReminder(reminder)
            if reminder.content.contains("over-complete")
    )));
}
```

- [ ] **Step 2: 跑测试确认失败**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop complete_over_window_without_tools -- --nocapture
```

Expected: FAIL，outcome 为 `Completed { final_text: "<tool_call>" }`。

- [ ] **Step 3: persist 后、判 Completed 前插入 Hard**

`turn.rs` 在 `persist_sample_response` 成功之后：

```rust
        if tool_calls.is_empty() {
            let occupancy = /* rebuild request + compact_occupancy，与 loop 顶相同 */;
            if occupancy > window
                && turn.allow(CompactTrigger::Hard, ctx.compact.load(), occupancy)
            {
                match super::compact::compact_chat(...).await {
                    Ok(CompactOutcome::Compacted { before_tokens, after_tokens, request_tokens }) => {
                        turn.record_success(before_tokens, after_tokens);
                        if request_tokens > window {
                            ctx.compact.suppress_sticky();
                        }
                        continue;
                    }
                    Ok(CompactOutcome::NothingToCompact) if has_compaction_continuation => {
                        ctx.compact.suppress_sticky();
                    }
                    Ok(CompactOutcome::Failed { kind, .. }) => { /* 现有 Size/Transient suppress */ }
                    Ok(CompactOutcome::Cancelled) => return TurnOutcome::Cancelled,
                    Err(error) => return persistence_outcome(&ctx.events, error),
                    _ => {}
                }
            }
            match inject_at_safe_point(...) { /* 现有 Completed 路径 */ }
        }
```

抽取与 413 分支相同的 compact+continue，避免三份复制到不可读；允许一个 `async fn try_hard_compact(...) -> Option<TurnOutcome>` 返回 `Some(continue-signal)` 用现有 loop `continue`。

occupancy > 窗口才 resample。≥85% 且 ≤ 窗的干净完成走现有 Completed（下一 Prompt Auto）。

- [ ] **Step 4: 跑 H4 + 普通完成**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop complete_over_window_without_tools
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop empty_chat_completions_is_turn_empty
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/shell/src/session/turn.rs crates/shell/tests/turn_loop.rs
git commit -m "fix(shell): resample when complete usage exceeds the window"
```

---

### Task 5: ToolResult 写入历史 16KiB 顶（H5）

**Files:**
- Modify: `crates/shell/src/session/tool_calls.rs` `from_result` / `push_tool_result`
- Test: `crates/shell/src/session/tool_calls.rs` 或 `crates/tools` 若 clamp 放在 `ToolRunResult`

**Interfaces:**
- Consumes: `tools::MAX_DISPLAY_BYTES`（16KiB）、现有 `truncate_head_tail`（bash）或 `clamp_display_text`
- Produces: 历史 `ToolResultItem.content.len() <= MAX_DISPLAY_BYTES`（截断标记可另计短后缀）

- [ ] **Step 1: 写失败测试**

在 `tool_calls.rs` 测 `ExecutedTool::from_result`（若私有，测 `push` 后 `chat.items()` 的 content 长度）。构造 `prompt_text` 为 20KiB `a`：

```rust
assert!(result.content.len() <= MAX_DISPLAY_BYTES + 64);
assert!(result.content.contains("truncated") || result.content.contains("…"));
```

display 仍可有独立 clamp，不要求与 content 字节完全相等。

- [ ] **Step 2: 跑测试确认失败**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --lib tool_result_prompt_text_clamped
```

Expected: FAIL，content 仍是 20KiB。

- [ ] **Step 3: 在写入历史前 clamp**

`from_result` 里对 `result.prompt_text`：

```rust
let content = if result.prompt_text.len() > MAX_DISPLAY_BYTES {
    format!(
        "{}\n\n[truncated {} bytes]",
        clamp_display_text(&result.prompt_text, MAX_DISPLAY_BYTES),
        result.prompt_text.len() - MAX_DISPLAY_BYTES
    )
} else {
    result.prompt_text
};
```

一处覆盖 read_file / grep / bash / MCP。不要只改 TUI display。

- [ ] **Step 4: 跑测试**

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --lib tool_result_prompt_text_clamped
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p tools --offline --lib read_file
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/shell/src/session/tool_calls.rs
git commit -m "fix(shell): cap tool-result history bytes at display limit"
```

---

## Self-Review

1. **Spec coverage:** H1 Task 1–2；H2 Task 1 occupancy；H3 Task 3；H4 Task 4；H5 Task 5。D1–D5 规格已列为不改，无 task。
2. **Placeholder scan:** 无 TBD。H1 文件长度允许按实测微调，范围写死在 85%～窗。
3. **Types:** `compact_occupancy(u64, RequestTokenEstimate) -> u64`；`allow` 签名不变。

验证全部闸门相关（执行阶段，本 plan 不跑）：

```bash
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --lib compact
CARGO_TARGET_DIR=/Users/wjs/work/ossp/nanobuild/target cargo test -p shell --offline --test turn_loop compact
```
