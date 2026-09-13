# Compaction Full-Replace Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 把 nanobuild 的 `/compact`、85% 自动压缩和 overflow compact-once 改成 grok-build 式 full-replace：丢掉 assistant/tool 原文，骨架为 `[System, last User, SystemReminder]`。

**Architecture:** 判定和组装是 `nanobuild-chat` 纯函数。LLM 摘要、清洗、输入阶梯、失败不写 stub 仍只在 `nanobuild-shell/src/session/compact.rs`。三条入口共用 `compact_chat(ctx, cancel, focus)`。turn loop 增加本 Prompt 的 auto-compact suppress。斜杠把可选焦点送进 summarizer 的 system prompt。

**Tech Stack:** 现有 workspace（Rust edition 2021 / tokio / cargo test）。不新增 crate，不引入远端 compact。

规格：`docs/superpowers/specs/2026-09-09-compaction-full-replace-design.md`

## Global Constraints

- 独立仓库，不依赖 grok / Codex crate
- 只做 macOS / Linux
- 自动阈值仍是 85%（`should_auto_compact` 公式不变）
- 每条 Prompt 最多 **成功** compact 1 次
- summarizer 当前会话模型、`tools = []`
- 摘要失败不写 `COMPACT_STUB`，历史不变
- TUI transcript 不回放、不删滚动区
- rewind：被丢掉的 `prompt_index` 仍拒绝；不引入 checkpoint replay
- AGENTS.md 仍走 `on_agents_md_compaction()`，不写进骨架
- 测试一律 `cargo test -p <crate> --offline`
- 真模型 E2E 不是合并门槛
- 测试里 compact 重试 delay：`cfg!(test)` 为 0，否则 3s。**注意 `cargo test --test foo` 编译 shell crate 时没有 `cfg(test)`**，集成测试禁止走「瞬时失败 × 3 次 sleep」或耗尽 scripted 脚本（空脚本 = `HangUntilCancel`，会把 5–8s timeout 测挂掉）
- 所有 **成功** compact 的 scripted summarizer 响应，清洗后必须 ≥ `MIN_SUMMARY_SEED_CHARS`（500）。禁止再用 `"sum"` / `"summary"` 当成功摘要。各测试文件放同名 helper `compacted_summary(marker)`
- 三次退化摘要（规格第 9 条）做成 `nanobuild-shell --lib` 单测（有 `cfg!(test)`）。集成失败用例用 **阶梯 overflow**（overflow 不 sleep、不占 attempt）：三阶各一次 overflow → `Failed`

---

## File Structure

```text
crates/nanobuild-chat/src/compact.rs      # 替换 split_for_compact → is_compactable / assemble
crates/nanobuild-chat/src/lib.rs          # 导出新符号
crates/nanobuild-shell/src/session/compact.rs   # full-replace 编排、清洗、阶梯、prompt
crates/nanobuild-shell/src/session/commands.rs  # Compact { focus, respond_to }
crates/nanobuild-shell/src/session/actor.rs     # 传入 focus；Failed → Err(message)
crates/nanobuild-shell/src/session/turn.rs      # compact_chat(..., None)；auto suppress
crates/nanobuild-shell/tests/{turn_loop,session_tui_events,parity_matrix}.rs
crates/nanobuild/src/input.rs
crates/nanobuild/src/session_ui.rs
crates/nanobuild/src/session_ui_tests.rs
crates/nanobuild/src/tui/slash.rs
README.md  README.zh-CN.md
docs/superpowers/specs/2026-09-09-compaction-full-replace-design.md  # Task 5 把状态改为已实现
```

不要改：远端协议、rewind 事务格式、`should_auto_compact` 公式、`CompactionCompleted` 事件形状。

`crates/nanobuild/src/session_ui_tests.rs` 是 `lib.rs` 里的 `#[cfg(test)] mod`，**不是** `tests/` 集成测试。验证命令用 `--lib session_ui_tests`，不要 `--test session_ui_tests`。

---

### Task 1: chat 纯函数（判定 + 组装）

**Files:**
- Modify: `crates/nanobuild-chat/src/compact.rs`（**追加**新 API 和新测试；本 task **保留** `split_for_compact` / `CompactSplit` 给 shell 旧路径，Task 3 再删）
- Modify: `crates/nanobuild-chat/src/lib.rs`（追加导出，不删旧导出）

**Interfaces:**
- Consumes: `nanobuild_types::ConversationItem`（`system` / `user` / `indexed_user` / `assistant` / `tool_result` / `system_reminder` / `Reasoning`）
- Produces:（旧 `split_for_compact` / `CompactSplit` 仍导出，直到 Task 3）
  ```rust
  pub const CONTINUATION_PREFIX: &str =
      "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n\n";

  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  pub enum CompactAssembleError {
      MissingSystem,
  }

  pub fn last_user_index(items: &[ConversationItem]) -> Option<usize>;
  pub fn is_compactable(items: &[ConversationItem]) -> bool;
  pub fn assemble_compacted_history(
      items: &[ConversationItem],
      summary_text: &str,
  ) -> Result<Vec<ConversationItem>, CompactAssembleError>;
  ```

- [ ] **Step 1: 在现有 `compact.rs` 测试模块末尾追加规格表测试（先红）**

不要删现有 `split_for_compact` 测试。在同一 `mod tests` 里追加函数（已有 `use super::*` 和 `ToolCall`）：

```rust
    fn tool_pair(id: &str, out: &str) -> (ConversationItem, ConversationItem) {
        (
            ConversationItem::assistant(
                "",
                vec![ToolCall {
                    id: id.into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result(id, out),
        )
    }

    #[test]
    fn compactable_table() {
        assert!(!is_compactable(&[]));
        assert!(!is_compactable(&[ConversationItem::system("sys")]));
        assert!(!is_compactable(&[
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
        ]));
        let (asst, tool) = tool_pair("c", "out");
        assert!(is_compactable(&[
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            asst.clone(),
            tool.clone(),
        ]));
        assert!(is_compactable(&[
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::assistant("a1", vec![]),
            ConversationItem::indexed_user("u2", 2),
            asst,
            tool,
        ]));
        assert!(!is_compactable(&[
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::system_reminder("old summary"),
        ]));
        assert!(is_compactable(&[
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u2", 2),
            ConversationItem::system_reminder("old summary"),
            ConversationItem::indexed_user("u3", 3),
            ConversationItem::assistant("a3", vec![]),
        ]));
    }

    #[test]
    fn assemble_keeps_last_user_and_drops_tools() {
        let (a1, t1) = tool_pair("1", "out1");
        let (a2, t2) = tool_pair("2", "out2");
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            a1,
            t1,
            ConversationItem::indexed_user("u2", 2),
            a2,
            t2,
        ];
        let out = assemble_compacted_history(&items, "did work").unwrap();
        assert_eq!(out.len(), 3);
        assert!(matches!(&out[0], ConversationItem::System(s) if s.content == "sys"));
        assert!(matches!(
            &out[1],
            ConversationItem::User(u) if u.content == "u2" && u.prompt_index == Some(2)
        ));
        assert!(matches!(
            &out[2],
            ConversationItem::SystemReminder(r)
                if r.content.starts_with(CONTINUATION_PREFIX) && r.content.ends_with("did work")
        ));
        assert!(!out.iter().any(|i| matches!(i, ConversationItem::ToolResult(_))));
        assert!(!out.iter().any(|i| matches!(i, ConversationItem::Assistant(_))));
        assert!(!out
            .iter()
            .any(|i| matches!(i, ConversationItem::User(u) if u.content == "u1")));
    }

    #[test]
    fn assemble_without_user_is_system_plus_reminder() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::assistant("orphan", vec![]),
        ];
        let out = assemble_compacted_history(&items, "sum").unwrap();
        assert_eq!(out.len(), 2);
        assert!(matches!(&out[0], ConversationItem::System(_)));
        assert!(matches!(&out[1], ConversationItem::SystemReminder(_)));
    }

    #[test]
    fn assemble_rejects_missing_system() {
        let items = vec![
            ConversationItem::user("u"),
            ConversationItem::assistant("a", vec![]),
        ];
        assert_eq!(
            assemble_compacted_history(&items, "sum"),
            Err(CompactAssembleError::MissingSystem)
        );
    }

    #[test]
    fn reasoning_is_droppable_and_does_not_enter_skeleton() {
        let reasoning = ConversationItem::Reasoning(nanobuild_types::ReasoningItem {
            scope: nanobuild_types::ProviderScope::new(
                nanobuild_types::ApiBackend::Messages,
                "anthropic",
                "claude-test",
            ),
            text: Some("think".into()),
            encrypted: Some("secret-enc".into()),
            id: None,
            raw: None,
        });
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            reasoning,
            ConversationItem::assistant("a1", vec![]),
        ];
        assert!(is_compactable(&items));
        let out = assemble_compacted_history(&items, "sum").unwrap();
        assert!(!out
            .iter()
            .any(|i| matches!(i, ConversationItem::Reasoning(_))));
        assert!(matches!(&out[1], ConversationItem::User(u) if u.content == "u1"));
    }
```

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild-chat --offline --lib compact -- --nocapture
```

Expected: FAIL（`is_compactable` / `assemble_compacted_history` 未定义，或仍是旧的 `split_for_compact`）。

- [ ] **Step 3: 实现纯函数（保留文件顶部现有 `split_for_compact`）**

文件顶部已有 `use nanobuild_types::ConversationItem;`，追加代码时不要再写一遍。在 `CompactSplit` / `split_for_compact` **之后**追加：

```rust
pub const CONTINUATION_PREFIX: &str =
    "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactAssembleError {
    MissingSystem,
}

pub fn last_user_index(items: &[ConversationItem]) -> Option<usize> {
    items
        .iter()
        .rposition(|item| matches!(item, ConversationItem::User(_)))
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

pub fn assemble_compacted_history(
    items: &[ConversationItem],
    summary_text: &str,
) -> Result<Vec<ConversationItem>, CompactAssembleError> {
    match items.first() {
        Some(ConversationItem::System(_)) => {}
        _ => return Err(CompactAssembleError::MissingSystem),
    }
    let mut out = Vec::with_capacity(3);
    out.push(items[0].clone());
    if let Some(index) = last_user_index(items) {
        out.push(items[index].clone());
    }
    out.push(ConversationItem::system_reminder(format!(
        "{CONTINUATION_PREFIX}{summary_text}"
    )));
    Ok(out)
}
```

`crates/nanobuild-chat/src/lib.rs` 把导出扩成：

```rust
pub use compact::{
    assemble_compacted_history, is_compactable, last_user_index, split_for_compact,
    CompactAssembleError, CompactSplit, CONTINUATION_PREFIX,
};
```

本 task 不改 shell。workspace 应仍能编译。

- [ ] **Step 4: 跑 chat 测试确认通过**

```bash
cargo test -p nanobuild-chat --offline --lib compact
```

Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-chat/src/compact.rs crates/nanobuild-chat/src/lib.rs
git commit -m "$(cat <<'EOF'
feat(chat): add compactable check and full-replace assemble

Keep split_for_compact until the shell compact path is rewritten.
EOF
)"
```

---

### Task 2: 摘要清洗、prompt、输入阶梯（纯函数，先不接线）

**Files:**
- Modify: `crates/nanobuild-shell/src/session/compact.rs`

**Interfaces:**
- Consumes: Task 1 的 `CONTINUATION_PREFIX`（本 task 的清洗函数 **不** 加 continuation；组装时再加）
- Produces（都是 `pub(crate)` 或模块私有，供 Task 3 调用）:
  ```rust
  pub(crate) const MIN_SUMMARY_SEED_CHARS: usize = 500;
  pub(crate) const TOOL_OUTPUT_STUB: &str = "Output truncated for compaction";
  pub(crate) fn build_summarizer_system(focus: Option<&str>) -> String;
  pub(crate) fn format_compact_summary(raw: &str) -> String;
  pub(crate) fn is_degenerate_summary(raw: &str) -> bool;
  fn flattened_text(items: &[ConversationItem]) -> String; // 现有 format_item join \n
  fn stub_oldest_tool_results(items: &mut [ConversationItem], max_bytes: usize);
  fn lossy_copy(items: &[ConversationItem]) -> Vec<ConversationItem>;
  ```
- 保留现有 `format_prefix` / `format_item` / `compact_input_budget` / `should_auto_compact` 和完整 `compact_chat`（仍走 `split_for_compact`）。本 task 只加 helpers + 单测，不改采样循环。`format_item` 已省略 encrypted reasoning、BackendToolCall 用 summary 否则 name，不要改这些分支。

- [ ] **Step 1: 追加清洗 / prompt / 阶梯测试**

在 `crates/nanobuild-shell/src/session/compact.rs` 的 `#[cfg(test)] mod tests` **追加**（不要删现有 `format_prefix` 测试）：

```rust
    #[test]
    fn summarizer_system_contains_five_sections_and_optional_focus() {
        let base = build_summarizer_system(None);
        assert!(base.contains("1. Primary Request and Intent"));
        assert!(base.contains("4. All User Messages"));
        assert!(!base.contains("User-provided context for this compaction"));
        let focused = build_summarizer_system(Some("关注 auth"));
        assert!(focused.contains("关注 auth"));
        assert!(focused.contains("**User-provided context for this compaction:**"));
    }

    #[test]
    fn format_compact_summary_strips_analysis_and_unwraps_summary() {
        let raw = "<analysis>scratch</analysis>\n<summary>\n1. Primary Request and Intent: ship it\n</summary>";
        let cleaned = format_compact_summary(raw);
        assert!(!cleaned.contains("<analysis>"));
        assert!(!cleaned.contains("<summary>"));
        assert!(cleaned.contains("1. Primary Request and Intent: ship it"));
    }

    #[test]
    fn short_summary_is_degenerate() {
        assert!(is_degenerate_summary("ok"));
        assert!(is_degenerate_summary(&"<summary>ok</summary>".to_string()));
        let long = "x".repeat(MIN_SUMMARY_SEED_CHARS);
        assert!(!is_degenerate_summary(&long));
    }

    #[test]
    fn stub_oldest_tools_shrinks_from_the_front() {
        let mut items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("u"),
            ConversationItem::assistant(
                "",
                vec![nanobuild_types::ToolCall {
                    id: "old".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("old", "Y".repeat(200)),
            ConversationItem::assistant(
                "",
                vec![nanobuild_types::ToolCall {
                    id: "new".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("new", "Z".repeat(200)),
        ];
        let before = flattened_text(&items).len();
        stub_oldest_tool_results(&mut items, before / 2);
        assert!(matches!(
            &items[3],
            ConversationItem::ToolResult(t) if t.content == TOOL_OUTPUT_STUB
        ));
        assert!(flattened_text(&items).len() < before);
    }

    #[test]
    fn lossy_copy_stubs_all_tool_io_and_keeps_user_text() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("keep me"),
            ConversationItem::assistant(
                "said",
                vec![nanobuild_types::ToolCall {
                    id: "c".into(),
                    name: "bash".into(),
                    arguments: "{\"cmd\":\"secret\"}".into(),
                }],
            ),
            ConversationItem::tool_result("c", "huge output"),
        ];
        let lossy = lossy_copy(&items);
        assert!(matches!(&lossy[1], ConversationItem::User(u) if u.content == "keep me"));
        assert!(matches!(
            &lossy[2],
            ConversationItem::Assistant(a)
                if a.content == "said" && a.tool_calls[0].arguments == "{}"
        ));
        assert!(matches!(
            &lossy[3],
            ConversationItem::ToolResult(t) if t.content == TOOL_OUTPUT_STUB
        ));
    }
```

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild-shell --offline --lib compact -- --nocapture
```

Expected: FAIL（新函数未定义）。`compact_chat` 仍走旧 split，crate 必须能编译。

- [ ] **Step 3: 实现辅助函数（不要改 `compact_chat`）**

1. `build_summarizer_system`：规格 5 节英文 prompt 做成常量；`focus` 非空时在末尾追加焦点段。不要把焦点放进展平 user 文本。
2. `format_compact_summary`：
   - 循环剥 leading `<analysis>…</analysis>`（开始位置必须在任何 `<summary>` 之前，或紧跟 `<summary>` 开标签后的空白）
   - `find("<summary>")` + `rfind("</summary>")` 取 inner
   - 残留 `<summary>` / `</summary>` / `<analysis>` / `</analysis>` / `<summary_request>` / `</summary_request>` 里的 `<` 换成 `"<\u{200b}"`
   - `\n\n\n` → `\n\n`，然后 `trim`
3. `is_degenerate_summary(raw)` = `format_compact_summary(raw).chars().count() < MIN_SUMMARY_SEED_CHARS`
4. `flattened_text` = `items.iter().map(format_item).collect::<Vec<_>>().join("\n")`
5. `stub_oldest_tool_results`：从前往后找 content 不是 stub 的 `ToolResult`，改成 `TOOL_OUTPUT_STUB`，直到 `flattened_text(items).len() <= max_bytes` 或没有可 stub 的
6. `lossy_copy`：clone；所有 `ToolResult.content = TOOL_OUTPUT_STUB`；每个 assistant `tool_calls[].arguments = "{}"`（arguments 用空 JSON 对象，不用 `TOOL_OUTPUT_STUB` 文案）

- [ ] **Step 4: 跑 compact 模块测试**

```bash
cargo test -p nanobuild-shell --offline --lib compact
```

Expected: PASS（含旧 `format_prefix` 测试和新 helpers 测试）。旧 `compact_chat` 行为不变。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-shell/src/session/compact.rs
git commit -m "$(cat <<'EOF'
feat(shell): add compact summary clean, prompt, and input-ladder helpers
EOF
)"
```

---

### Task 3: 重写 `compact_chat`（full-replace + 失败不写 stub）

**Files:**
- Modify: `crates/nanobuild-shell/src/session/compact.rs`
- Modify: `crates/nanobuild-shell/src/session/turn.rs`（`compact_chat(..., None)`；auto suppress；文件末尾 `#[cfg(test)]` 里 `Compact` 调用与 `"sum"`/`"summary"` fixture）
- Modify: `crates/nanobuild-shell/src/session/actor.rs`（`Failed` → `Err(message)`；`compact_chat(..., None)`）
- Modify: `crates/nanobuild-chat/src/compact.rs` 与 `lib.rs`（本 task 才删 `split_for_compact`）
- Modify: `crates/nanobuild-shell/tests/turn_loop.rs`
- Modify: `crates/nanobuild-shell/tests/session_tui_events.rs`
- Modify: `crates/nanobuild-shell/tests/parity_matrix.rs`（本 task 必须改 skeleton / 摘要 fixture，否则 `cargo test -p nanobuild-shell` 会 HangUntilCancel）

**Interfaces:**
- Consumes: Task 1 组装函数；Task 2 helpers
- Produces:
  ```rust
  pub(crate) enum CompactOutcome {
      Compacted { before_tokens: u64, after_tokens: u64 },
      NothingToCompact,
      Cancelled,
      Failed { message: String },
  }

  pub async fn compact_chat(
      ctx: &TurnCtx,
      cancel: &CancellationToken,
      focus: Option<&str>,
  ) -> Result<CompactOutcome, ChatError>;
  ```
- 删除 `COMPACT_KEEP_USER_TURNS`、`COMPACT_STUB`、`COMPACT_SUMMARIZER`、`compact_after_split`。
- 删除 chat crate 的 `split_for_compact` / `CompactSplit` 及其测试；`lib.rs` 不再导出它们。
- `SessionCommand::Compact` **本 task 不加** `focus` 字段。actor / 测试匹配臂保持 `{ respond_to }`。`compact_chat` 的第三参在生产路径写死 `None`，Task 4 再接。

各测试文件加同一 helper（不要新建 test util crate）：

```rust
fn compacted_summary(marker: &str) -> String {
    format!("<summary>\n{marker}\n{}\n</summary>", "x".repeat(500))
}

fn completed_compact_summary(marker: &str) -> ScriptedResponse {
    completed_text(&compacted_summary(marker))
}
```

`reminder.content` 断言改成：含 `"This session is being continued from a previous conversation"` **且** 含 `marker`（例如 `"sum"`）。不要断言 `== "sum"` 或 `== "summary"`。

Grep 必须替换的成功摘要 fixture（漏一条就会 HangUntilCancel）：

| 文件 | 现码 |
| --- | --- |
| `tests/turn_loop.rs` | `completed_text("summary")`、overflow 成功路径里的 `"sum"` |
| `tests/session_tui_events.rs` | 三处 `completed_text("summary")` |
| `tests/parity_matrix.rs` | `compact_keeps_scaled_authoritative_total` 与 `rewind_target_uses_prompt_index_not_user_ordinal` 的 `completed_text("summary")` |
| `src/session/turn.rs` `#[cfg(test)]` | `completed_text("summary")`、`completed_text("sum")` |

- [ ] **Step 1: 改测试与签名（会编译失败，这就是红灯）**

API 变更无法「只改测试再 cargo test」：旧 `compact_chat(&ctx, &cancel)` 与新三参对不上。本步把生产签名、调用点和测试断言一起改，然后编译/测试红。

`crates/nanobuild-shell/tests/turn_loop.rs`：

1. `compact_sample_failure_uses_stub_without_session_error` **改名**为 `compact_sample_failure_leaves_history_and_fails_overflow`。脚本改为：
   - 第 1 条：prompt 采样 overflow
   - 第 2–4 条：summarizer 三阶各一次 overflow（`context_overflow_error()`）
   - **不要**第三条 `completed_text("after compact")`，也 **不要** 单条 `SamplingError::Transport`（那会 retry → 脚本耗尽 → HangUntilCancel → 5s timeout）
   - 断言：`TurnOutcome::Error`；history **没有** `"Earlier turns were dropped after a context overflow."`；没有任何 `SystemReminder` 以 continuation 前缀开头。
2. `context_overflow_compacts_once_then_resamples`（现约 831 行）：summarizer 脚本换成 `completed_compact_summary("sum")`。骨架断言：
   - `items[0]` System
   - `items[1]` 最后一条真实 User（内容 `"go"`，因为 overflow 发生在新 prompt 入列之后）
   - `items[2]` SystemReminder，含 continuation 前缀且含 `"sum"`
   - users 恰好 `["go"]`（不再是 `["u5", "go"]`）
   - 无 `u1`，无旧 assistant `"a1"`；仍有 compact 之后那次 `"after compact"`
3. `preflight_budget_compacts_before_first_user_sample`：summarizer 用 `completed_compact_summary("summary")`；reminder 含 `"summary"` 与 continuation 前缀；users 含 `"go"`，不含 `u1`。
4. 手动 compact 成功（`manual_compact_serializes_prompt_behind_history_rewrite`）：summarizer 用 `compacted_summary("sum")`。compact 刚完成、prompt 尚未跑完时 items 为骨架：只剩最后一个 seed user `u5` + reminder，无 tool/assistant。prompt 结束后多 `"go"` 和 `"after compact"`。
5. **新增** `manual_compact_one_user_with_tools_replaces_history`：`push_indexed_user_message("only", 1)` + assistant（带 `ToolCall`）+ `push_item(tool_result(...))`，然后 `SessionCommand::Compact`。`Ok(true)`；items 恰好 3 条；User 仍是 `"only"` / `prompt_index == Some(1)`；无 `ToolResult` / `Assistant`。
6. 所有生产 `compact_chat(&ctx, &cancel)` 改为 `compact_chat(&ctx, &cancel, None)`。

`session_tui_events.rs`：三处 `"3 user turns with KEEP=2 must compact the middle"` 改成三轮后 `Ok(true)`；summarizer 用 `completed_compact_summary("summary")`。`operation_compact_nothing_to_compact_emits_no_operation_events`：空会话（只有 System）仍 `Ok(false)` 且无 OperationStarted。该文件的 `spawn_session` 不暴露 `chat`，不要在这里硬 seed。System+User 无 assistant → `Ok(false)` 放到 `turn_loop.rs`：`push_user_message("u1")` 后 Compact。一轮 prompt（有 assistant）之后手动 compact 必须 `Ok(true)`（可用现成三轮成功测试覆盖，不必再加）。

`parity_matrix.rs`：两处 compact summarizer 换成 `completed_compact_summary("summary")`。`rewind_target_uses_prompt_index_not_user_ordinal` compact 后 `user_indices == [3]`；`rewind 2` 拒绝（`message != "rewound"`）；`rewind 3` 成功后只剩 System、无 User。`compact_keeps_scaled_authoritative_total` 仍 `Ok(true)` 且 `authoritative_total` 为 `Some`。

`turn.rs` 末尾两个 compact 相关单测同样换成长摘要，reminder 断言改为 `contains`。

- [ ] **Step 2: 跑这些测试确认失败**

```bash
cargo test -p nanobuild-shell --offline --test turn_loop compact -- --nocapture
```

Expected: 编译失败或行为断言 FAIL（旧 split / stub / 双 User tail）。不要在这一步留下可编译的旧 `compact_chat` 双参签名。

- [ ] **Step 3: 实现完整 `compact_chat`**

伪代码必须落地为真实代码，要点：

```rust
pub async fn compact_chat(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    focus: Option<&str>,
) -> Result<CompactOutcome, ChatError> {
    let items = ctx.chat.items().await?;
    if !is_compactable(&items) {
        return Ok(CompactOutcome::NothingToCompact);
    }
    if !matches!(items.first(), Some(ConversationItem::System(_))) {
        return Ok(CompactOutcome::Failed {
            message: "compaction failed: no system message in conversation history".into(),
        });
    }
    let started_at = Instant::now();
    let guard = SessionOperationGuard::start(ctx.events.clone(), SessionOperation::Compacting);
    let before_tokens = estimated_context_tokens(ctx).await?;
    let result = compact_full_replace(ctx, cancel, focus, items, before_tokens).await;
    drop(guard);
    if let Ok(CompactOutcome::Compacted { before_tokens, after_tokens }) = &result {
        let _ = ctx.events.send(SessionEvent::CompactionCompleted {
            elapsed: started_at.elapsed(),
            before_tokens: *before_tokens,
            after_tokens: *after_tokens,
        });
    }
    result
}
```

`compact_full_replace`：

1. 准备 `working: Vec<ConversationItem> = items.clone()`。
2. 阶梯枚举 `ToolStub` → `Budget { divisor: 1|2|4 }` → `Lossy`。每个阶梯内 `attempt` 从 0 到 `max_attempts=3`：
   - 取消 → `Cancelled`
   - 按阶梯得到 user 文本：
     - ToolStub：`stub_oldest_tool_results(&mut working, compact_input_budget(window)*4)` 然后 `flattened_text(&working)`
     - Budget：`format_prefix(&working, compact_input_budget(window) / divisor)`（现有函数，孤儿 tool 规则已有）
     - Lossy：`format_prefix(&lossy_copy(&working), compact_input_budget(window)*7/10)`
   - `ConversationRequest::new(scope, [system(build_summarizer_system(focus)), user(text)], vec![])`
   - `sampler.submit` + `drain_sample`（quiet events，禁止把摘要 delta 打进 session）
   - `Cancelled` → 返回 Cancelled
   - overflow hint → **break 内层 attempt，进下一阶梯**（不计入 attempt 耗尽）
   - `Response` 非空：`cleaned = format_compact_summary(text)`；若 `cleaned.chars().count() < 500` 当瞬时失败，`sleep(compact_retry_delay())` 后 continue attempt；否则用 `cleaned` 成功跳出全部循环
   - 其它 Error / 空 Response：瞬时，sleep 后 continue attempt
3. 阶梯用尽没有 usable summary → `Failed { message }`（`compaction failed: empty summary` 或 sampler 最后错误）。**不要** `replace_items`。
4. 成功：`assemble_compacted_history(&items, &cleaned)`（注意用 **原始** items 不是 stub 后的 working，skeleton 只取决于 last user）。`replace_items` → `reseed_after_compaction` → `on_agents_md_compaction` → `emit_usage` → `Compacted`。

```rust
fn compact_retry_delay() -> std::time::Duration {
    if cfg!(test) {
        std::time::Duration::ZERO
    } else {
        std::time::Duration::from_secs(3)
    }
}
```

`actor.rs` `run_manual_compact`：

```rust
let work = compact_chat(&ctx, &cancel, None); // Task 4 改成 focus
...
Ok(CompactOutcome::Compacted { .. }) => Ok(true),
Ok(CompactOutcome::NothingToCompact) => Ok(false),
Ok(CompactOutcome::Cancelled) => Err("compact cancelled".into()),
Ok(CompactOutcome::Failed { message }) => Err(message),
Err(error) => Err(error.to_string()),
```

第二次 `SessionCommand::Compact { respond_to }` 仍回 `"compact is already running"`。**不要**在本 task 给 command 加 `focus`。

在 `compact.rs` 的 `#[cfg(test)]`（或 `turn.rs` 的 `#[cfg(test)]`，此处有 `cfg!(test)` → delay 0）新增：

```rust
    #[tokio::test]
    async fn degenerate_summary_three_times_fails_closed_without_rewriting_history() {
        // seed ≥1 user + assistant，使 is_compactable。
        // scripted：9 次 completed_text("ok")（3 阶 × 3 attempt）。
        // Compact → Err(...)；items 与 compact 前相等；无 continuation reminder。
    }

    #[tokio::test]
    async fn auto_compact_failure_suppresses_retry_and_samples_uncompressed() {
        // scripted_handle_with_limits(..., 64, 8)
        // seed_user_turns(5, &"x".repeat(400))
        // scripts: 三次 context_overflow_error（compact 三阶）+ completed_text("after fail")
        // Prompt "go" → Completed { "after fail" }
        // history 仍含 u1；无 continuation reminder
        // 不得再发第二次 compact（submits == 4：3 次 summarizer overflow + 1 次成功采样）
    }
```

`turn.rs` 循环局部变量：

```rust
let mut compacted = false;
let mut auto_compact_suppressed = false;
```

auto 分支：

```rust
if !compacted
    && !auto_compact_suppressed
    && super::compact::should_auto_compact(...)
{
    match super::compact::compact_chat(&ctx, &cancel, None).await {
        Ok(CompactOutcome::Compacted { .. }) => { compacted = true; continue; }
        Ok(CompactOutcome::NothingToCompact) => {}
        Ok(CompactOutcome::Cancelled) => return TurnOutcome::Cancelled,
        Ok(CompactOutcome::Failed { .. }) => { auto_compact_suppressed = true; }
        Err(error) => return persistence_outcome(&ctx.events, error),
    }
}
```

overflow 分支：`Failed` 与 `NothingToCompact` 一样退回 `sample_error` 原错误。不要 `persistence_outcome` Failed。

- [ ] **Step 4: 跑 shell compact 相关测试**

```bash
cargo test -p nanobuild-chat --offline --lib compact
cargo test -p nanobuild-shell --offline --lib compact
cargo test -p nanobuild-shell --offline --lib turn
cargo test -p nanobuild-shell --offline --test turn_loop
cargo test -p nanobuild-shell --offline --test session_tui_events
cargo test -p nanobuild-shell --offline --test parity_matrix
```

Expected: PASS。`rg 'split_for_compact|CompactSplit|COMPACT_STUB|COMPACT_KEEP_USER_TURNS|COMPACT_SUMMARIZER' --glob '*.rs'` 无命中。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-chat/src/compact.rs \
        crates/nanobuild-chat/src/lib.rs \
        crates/nanobuild-shell/src/session/compact.rs \
        crates/nanobuild-shell/src/session/turn.rs \
        crates/nanobuild-shell/src/session/actor.rs \
        crates/nanobuild-shell/tests/turn_loop.rs \
        crates/nanobuild-shell/tests/session_tui_events.rs \
        crates/nanobuild-shell/tests/parity_matrix.rs
git commit -m "$(cat <<'EOF'
feat(shell): full-replace compact and fail closed on empty summaries

Drop tool tails, keep last user + continuation reminder, and leave
history unchanged when the summarizer fails.
EOF
)"
```

---

### Task 4: `/compact [焦点]` 命令管道

**Files:**
- Modify: `crates/nanobuild/src/input.rs`
- Modify: `crates/nanobuild/src/session_ui.rs`
- Modify: `crates/nanobuild/src/session_ui_tests.rs`
- Modify: `crates/nanobuild/src/tui/slash.rs`
- Modify: `crates/nanobuild-shell/src/session/commands.rs`
- Modify: `crates/nanobuild-shell/src/session/actor.rs`
- Modify: 所有 `SessionCommand::Compact { respond_to }` 构造点。现码至少这些（漏一处编译失败）：
  - `crates/nanobuild/src/session_ui.rs`（生产发送）
  - `crates/nanobuild/src/session_ui_tests.rs`（约 9 处 mock 匹配臂）
  - `crates/nanobuild-shell/src/session/actor.rs`（两处：busy 二次 Compact、idle 入口）
  - `crates/nanobuild-shell/src/session/turn.rs`（`#[cfg(test)]` 一处）
  - `crates/nanobuild-shell/tests/turn_loop.rs`（3 处）
  - `crates/nanobuild-shell/tests/session_tui_events.rs`（5 处）
  - `crates/nanobuild-shell/tests/parity_matrix.rs`（`compact_and_wait`）

**Interfaces:**
- Consumes: Task 3 `compact_chat(..., focus)`
- Produces:
  ```rust
  // input.rs
  Compact { focus: Option<String> }
  // commands.rs
  Compact { focus: Option<String>, respond_to: oneshot::Sender<Result<bool, String>> }
  ```

- [ ] **Step 1: 写解析测试**

`crates/nanobuild/src/input.rs` 的 tests 追加：

```rust
    #[test]
    fn parse_compact_optional_focus() {
        assert!(matches!(
            parse_input("/compact"),
            ParsedInput::Slash(SlashCommand::Compact { focus: None })
        ));
        assert!(matches!(
            parse_input("/compact 关注 auth"),
            ParsedInput::Slash(SlashCommand::Compact { focus: Some(ref s) }) if s == "关注 auth"
        ));
        assert!(matches!(
            parse_input("/compacted"),
            ParsedInput::Slash(SlashCommand::Unknown(ref s)) if s == "/compacted"
        ));
    }
```

`slash.rs` 的 rows 断言把 `"/compact"` help 改成 `"Compact conversation [focus]"`。`show_help` 遍历同一张表，`/help` 会自动带上 `[focus]`，不必另写一段长说明。

- [ ] **Step 2: 跑测试确认失败**

```bash
cargo test -p nanobuild --offline --lib input::tests::parse_compact_optional_focus
cargo test -p nanobuild --offline --lib tui::slash
```

Expected: FAIL。

- [ ] **Step 3: 实现解析与传递**

`parse_input` 的 `"/compact"` 臂：

```rust
"/compact" => {
    let focus = line
        .strip_prefix("/compact")
        .map(str::trim)
        .filter(|rest| !rest.is_empty())
        .map(str::to_string);
    SlashCommand::Compact { focus }
}
```

`session_ui.rs`：

```rust
ParsedInput::Slash(SlashCommand::Compact { focus }) => {
    if session_busy(...) { ... return None; }
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact { focus, respond_to: tx });
    *compact_rx = Some(rx);
}
```

`run_manual_compact(&mut self, focus: Option<String>, respond_to: ...)` 调 `compact_chat(&ctx, &cancel, focus.as_deref())`。

mailbox 里第二次 Compact 仍 `Err("compact is already running")`，解构 `focus: _`。

用 ripgrep 把

```rust
SessionCommand::Compact { respond_to
```

全部补上 `focus: None`（测试 mock 同样）。`session_ui_tests.rs` 里 `SlashCommand::Compact` 改成 `Compact { focus: None }`。

- [ ] **Step 4: 焦点进入 summarizer system 的集成测试**

在 `turn_loop.rs` 增加：seed 1 user + assistant（`seed_user_turns` 至少 1 且有 assistant 内容），scripted 第一条响应是 summarizer。用 `completed_compact_summary(...)` 过退化门槛。手动：

```rust
h.send(SessionCommand::Compact {
    focus: Some("关注 auth".into()),
    respond_to: compact_tx,
});
```

在 `compact.rs` 单测已经覆盖 `build_summarizer_system(Some("关注 auth"))`。集成层再断言 compact `Ok(true)` 且 reminder 含 continuation。若 sampler probe 暴露最后 request items，断言 system 文本含 `关注 auth` 且 user 文本（展平对话）**不含** `**User-provided context for this compaction:**`。

查 `spawn_session_with_chat` / probe 是否已有 last request。有就断言；没有就只依赖 compact.rs 单测 + 本测试 `Ok(true)`，不要为断言去加新 probe 框架。

- [ ] **Step 5: 跑测试**

```bash
cargo test -p nanobuild --offline --lib input
cargo test -p nanobuild --offline --lib tui::slash
cargo test -p nanobuild --offline --lib session_ui_tests
cargo test -p nanobuild-shell --offline --test turn_loop
```

Expected: PASS。

- [ ] **Step 6: Commit**

```bash
git add crates/nanobuild/src/input.rs \
        crates/nanobuild/src/session_ui.rs \
        crates/nanobuild/src/session_ui_tests.rs \
        crates/nanobuild/src/tui/slash.rs \
        crates/nanobuild-shell/src/session/commands.rs \
        crates/nanobuild-shell/src/session/actor.rs \
        crates/nanobuild-shell/tests
git commit -m "$(cat <<'EOF'
feat(tui): pass optional /compact focus into the summarizer prompt
EOF
)"
```

---

### Task 5: README + 规格状态

**Files:**
- Modify: `README.md`
- Modify: `README.zh-CN.md`
- Modify: `docs/superpowers/specs/2026-09-09-compaction-full-replace-design.md`（状态行）
- Modify: `crates/nanobuild/src/tui/slash.rs` 若 help 文案 Task 4 已改则跳过
- Verify only: `crates/nanobuild-shell/tests/parity_matrix.rs`（rewind 断言已在 Task 3 改完）

**Interfaces:**
- Consumes: Task 3 骨架（compact 后只剩最后一个 `prompt_index`）
- Produces: 文档与 rewind 测试与规格一致

- [ ] **Step 1: 确认 rewind 测试已绿**

```bash
cargo test -p nanobuild-shell --offline --test parity_matrix rewind_target_uses_prompt_index -- --nocapture
```

Expected: PASS（`user_indices == [3]`，rewind `2` 拒绝，rewind `3` 后只剩 System）。若 Task 3 漏改，本步补上再继续，不要只改 README。

- [ ] **Step 2: README**

`README.md` 把

```
- `/compact`; token-budgeted auto-compaction ...
```

改成：

```
- `/compact [focus]`; full-replace compaction keeps the system prompt, the latest user message, and a continuation summary (tool output is dropped). Auto-compacts at 85% of the context window, plus one compact-and-resample recovery on prompt overflow
```

交互模式那一段斜杠列表把 `/compact` 写成 `/compact [focus]`。

`README.zh-CN.md` 对应：

```
- `/compact [焦点]`：整段替换压缩，留下系统提示、最后一条用户消息和续做摘要（丢掉工具原文）；用量到窗口 85% 自动压，prompt 超限再压一次并重采样
```

规格文件头把 `待实现` 改成 `已实现`（本 task 结束、测试全绿之后）。

- [ ] **Step 3: 全量 compact 相关测试**

```bash
cargo test -p nanobuild-chat --offline --lib compact
cargo test -p nanobuild-shell --offline --lib compact
cargo test -p nanobuild-shell --offline --lib turn
cargo test -p nanobuild-shell --offline --test turn_loop
cargo test -p nanobuild-shell --offline --test session_tui_events
cargo test -p nanobuild-shell --offline --test parity_matrix
cargo test -p nanobuild --offline --lib input
cargo test -p nanobuild --offline --lib tui::slash
cargo test -p nanobuild --offline --lib session_ui_tests
```

Expected: PASS。

- [ ] **Step 4: Commit**

```bash
git add README.md README.zh-CN.md \
        docs/superpowers/specs/2026-09-09-compaction-full-replace-design.md
git commit -m "$(cat <<'EOF'
docs: describe full-replace /compact
EOF
)"
```

---

## Spec coverage（自检）

| 规格条款 | Task |
| --- | --- |
| `is_compactable` 表 | 1 |
| `assemble_compacted_history` 三件套、无 User、缺 System | 1 |
| continuation 前缀 | 1 |
| 5 节 prompt + 焦点进 system | 2、4 |
| 清洗 `<analysis>` / `<summary>` | 2 |
| 退化 &lt; 500 字 | 2、3 |
| 阶梯 stub → budget → lossy | 2、3 |
| 不拆 tool 对（`format_prefix` 已有） | 2 保留原测试 |
| 手动 1 User+工具成功 | 3（新增 `manual_compact_one_user_with_tools_replaces_history`） |
| 仅 System+User / 骨架 → nothing to compact，无 OperationStarted | 3 |
| 失败不写 stub | 3（overflow 三阶 overflow，不用 Transport） |
| 三次退化 `"ok"` 手动 `Err`、历史不变 | 3（`--lib`，9 次 `"ok"`） |
| 每 Prompt 成功 compact 一次；overflow 再采样 | 3（现 turn_loop overflow 测试改断言） |
| auto 85% + Failed suppress | 3（新增 `auto_compact_failure_suppresses_retry_and_samples_uncompressed`） |
| 成功摘要 fixture ≥ 500 字 | 3（`compacted_summary` helper） |
| `/compact [焦点]` | 4 |
| rewind 只剩 last index；rewind 2 拒绝、3 回到 System | 3（Task 5 只复核） |
| README | 5 |
| 非目标（远端 / prefire / checkpoint） | 无 task，禁止实现 |

## 类型一致性

- `compact_chat(ctx, cancel, focus: Option<&str>)` 从 Task 3 起不变
- `SessionCommand::Compact { focus: Option<String>, respond_to }` 从 Task 4 起不变；Task 3 期间 command **没有** focus 字段，actor 调 `compact_chat(..., None)`
- `CompactOutcome::Failed { message: String }` 不要再加 `deterministic` 字段（auto 对任何 Failed 都 suppress）
- `CONTINUATION_PREFIX` 只在 chat crate 定义一次；shell 不要复制字符串
- `MIN_SUMMARY_SEED_CHARS = 500` 只在 shell compact.rs
- lossy 的 tool **结果**用 `TOOL_OUTPUT_STUB`；assistant tool-call **arguments** 用 `"{}"`（保持 JSON 形，不是同一句 stub 文案）
- 禁止残留 `split_for_compact` / `CompactSplit` / `COMPACT_STUB` / `COMPACT_KEEP_USER_TURNS` / `COMPACT_SUMMARIZER`（Task 3 结束时对 `*.rs` grep 必须为零）
- `session_ui_tests` 用 `--lib session_ui_tests`，不是 `--test session_ui_tests`
