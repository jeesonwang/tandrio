# 会话轻量 TUI Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 把默认 `nanobuild` 会话从 reedline + `print!` 换成全屏轻量 TUI，消掉 prompt 与流式输出抢行，并落地斜杠浮层、单键权限和 resume 回放。

**Architecture:** `SessionHandle` 仍是 UI 唯一入口。shell 只加 `SessionEvent::Usage` 与 `SessionCommand::GetItems`（邮箱立刻应答）。`crates/nanobuild/src/tui/` 自绘 transcript；协调循环对 `SessionView` 说话。TTY 走 ratatui；测试注入 `InputEvent` 走 `NullView`。不搬 grok-pager，不加 `/quit`。

**Tech Stack:** Rust 1.85 / tokio / ratatui 0.29 / crossterm（`event-stream`）/ unicode-width / chrono。去掉 `reedline`。

**Spec:** `docs/superpowers/specs/2026-08-23-session-tui-design.md`

## Global Constraints

- 独立仓库，不依赖 grok crate；不引入 pulldown-cmark / git2 / tui-textarea
- 只做 macOS / Linux；交互必须 stdin **和** stdout 都是 TTY，否则退出码 2 并提示 `nanobuild interactive UI requires a TTY; use -p`
- `-p` / headless 零变化（忽略 `Usage`）
- 工具调用仍然串行；`ToolOutputDelta` 不进 transcript
- 斜杠命令集合不变；**没有 `/quit`**
- 权限仍是 `y` 一次 / `a` 本会话 / `n` 拒绝；Ctrl-C = Cancelled
- `SessionEvent` 仍是单消费者；第一轮 Prompt 前恰好 `subscribe()` 一次
- `GetItems` 在 actor 邮箱立刻 `chat.items()`，不得等当前 turn
- compact 不回放 transcript；resume / rewind / clear / 启动要回放
- 合并门槛：`cargo test --workspace`；不强制 PTY 截屏
- 真模型 E2E 不是合并门槛
- 历史 plan 不改写

---

## File Structure

```text
Cargo.toml                                              # +ratatui/crossterm/unicode-width（按任务加）
crates/nanobuild-shell/src/session/events.rs            # +Usage
crates/nanobuild-shell/src/session/commands.rs          # +GetItems
crates/nanobuild-shell/src/session/handle.rs            # +items()
crates/nanobuild-shell/src/session/mod.rs               # TurnCtx::emit_usage
crates/nanobuild-shell/src/session/actor.rs             # GetItems + Usage 发射点
crates/nanobuild-shell/src/session/compact.rs           # compact 成功后 emit_usage
crates/nanobuild-shell/src/lib.rs                       # 如需再导出
crates/nanobuild-shell/tests/session_tui_events.rs      # NEW
crates/nanobuild/Cargo.toml
crates/nanobuild/src/lib.rs                             # mod tui
crates/nanobuild/src/tui/mod.rs                         # NEW SessionView / NullView
crates/nanobuild/src/tui/wrap.rs                        # NEW
crates/nanobuild/src/tui/markdown.rs                    # NEW
crates/nanobuild/src/tui/transcript.rs                  # NEW
crates/nanobuild/src/tui/slash.rs                       # NEW
crates/nanobuild/src/tui/input_box.rs                   # NEW
crates/nanobuild/src/tui/theme.rs                       # NEW
crates/nanobuild/src/tui/git_header.rs                  # NEW
crates/nanobuild/src/tui/render.rs                      # NEW 纯文本快照
crates/nanobuild/src/tui/app.rs                         # NEW ratatui
crates/nanobuild/src/session_ui.rs                      # 协调循环改走 SessionView
crates/nanobuild/tests/session_ui.rs                    # 继续注入 InputEvent
README.md  README.zh-CN.md
docs/superpowers/specs/2026-08-23-session-tui-design.md # 状态 → 已确认
```

`.gitignore` 已有 `.superpowers/`，Task 8 不必再改。

---

### Task 1: shell `Usage` + `GetItems`

**Files:**
- Modify: `crates/nanobuild-shell/src/session/events.rs`
- Modify: `crates/nanobuild-shell/src/session/commands.rs`
- Modify: `crates/nanobuild-shell/src/session/handle.rs`
- Modify: `crates/nanobuild-shell/src/session/mod.rs`
- Modify: `crates/nanobuild-shell/src/session/actor.rs`
- Modify: `crates/nanobuild-shell/src/session/compact.rs`
- Modify: `crates/nanobuild/src/session_ui.rs`（事件 match 加 `Usage` 空臂，否则 lib 编不过）
- Modify: `crates/nanobuild/tests/session_ui.rs`（三处假 actor 的 `match cmd` 必须应答 `GetItems`，否则以后 `items().await` 会挂死）
- Test: `crates/nanobuild-shell/tests/session_tui_events.rs`

**Interfaces:**
- Consumes: `ChatStateHandle::items` / `usage_snapshot` / `estimate_items_tokens` / `TokenLedger::effective_input_tokens`
- Produces:
  ```rust
  // SessionEvent
  Usage { used_tokens: u64 }

  // SessionCommand
  GetItems { respond_to: oneshot::Sender<Result<Vec<ConversationItem>, String>> }

  impl SessionHandle {
      pub async fn items(&self) -> Result<Vec<ConversationItem>, String>
  }

  impl TurnCtx {
      pub(crate) async fn emit_usage(&self)
  }
  ```

- [ ] **Step 1: Write the failing tests**

Create `crates/nanobuild-shell/tests/session_tui_events.rs`:

```rust
use std::sync::Arc;
use std::time::Duration;

use nanobuild_agent::AgentDefinition;
use nanobuild_chat::ChatStateHandle;
use nanobuild_sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
use nanobuild_shell::{
    AgentHost, SamplerConfig, SessionCommand, SessionEvent, SessionHandle, SessionWiring,
    TurnOutcome,
};
use nanobuild_tools::AtomicPermission;
use nanobuild_types::{ApiBackend, AuthScheme, ConversationResponse, ProviderScope};
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;

fn test_wiring() -> SessionWiring {
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "grok-4",
    ))
}

fn completed_text(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
}

async fn spawn_session(scripts: Vec<ScriptedResponse>) -> SessionHandle {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        AgentDefinition::builtin(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring(),
    );
    std::mem::forget(dir);
    handle
}

async fn prompt(handle: &SessionHandle, id: &str, text: &str) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: id.into(),
        text: text.into(),
        respond_to: tx,
    });
    rx.await.unwrap()
}

#[tokio::test]
async fn turn_end_emits_usage_before_turn_ended() {
    let handle = spawn_session(vec![completed_text("hi")]).await;
    let mut ev = handle.subscribe().unwrap();
    let _ = prompt(&handle, "p1", "hello").await;
    let mut saw_usage = false;
    let mut usage_before_end = false;
    while let Ok(Some(event)) = timeout(Duration::from_secs(2), ev.recv()).await {
        match event {
            SessionEvent::Usage { used_tokens } => {
                assert!(used_tokens > 0);
                saw_usage = true;
            }
            SessionEvent::TurnEnded { .. } => {
                usage_before_end = saw_usage;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_usage, "expected Usage");
    assert!(usage_before_end, "Usage must precede TurnEnded");
}

#[tokio::test]
async fn get_items_returns_system_and_user() {
    let handle = spawn_session(vec![completed_text("hi")]).await;
    let _ = handle.subscribe().unwrap();
    let _ = prompt(&handle, "p1", "hello").await;
    let items = handle.items().await.expect("items");
    assert!(items
        .iter()
        .any(|item| matches!(item, nanobuild_types::ConversationItem::User(_))));
}

#[tokio::test]
async fn get_items_answers_while_turn_hangs() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let handle = spawn_session(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("later", vec![]),
        }],
    }])
    .await;
    let _ = handle.subscribe().unwrap();
    let (tx, _rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: "hang".into(),
        text: "wait".into(),
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("turn started");
    let items = timeout(Duration::from_secs(1), handle.items())
        .await
        .expect("GetItems must not wait for the turn")
        .expect("items ok");
    assert!(!items.is_empty());
    release.notify_one();
}

#[tokio::test]
async fn compact_success_emits_usage() {
    let scripts = vec![
        completed_text("a"),
        completed_text("b"),
        completed_text("c"),
        completed_text("summary"),
    ];
    let handle = spawn_session(scripts).await;
    let mut ev = handle.subscribe().unwrap();
    let _ = prompt(&handle, "1", "one").await;
    let _ = prompt(&handle, "2", "two").await;
    let _ = prompt(&handle, "3", "three").await;
    while ev.try_recv().is_ok() {}
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact { respond_to: tx });
    let compacted = rx.await.unwrap().expect("compact command");
    assert!(
        compacted,
        "3 user turns with KEEP=2 must compact the middle"
    );
    let mut saw = false;
    while let Ok(Some(event)) = timeout(Duration::from_secs(2), ev.recv()).await {
        if matches!(event, SessionEvent::Usage { .. }) {
            saw = true;
            break;
        }
    }
    assert!(saw, "compact success must emit Usage");
}

#[tokio::test]
async fn rewind_success_emits_usage() {
    let handle = spawn_session(vec![completed_text("hi")]).await;
    let mut ev = handle.subscribe().unwrap();
    let _ = prompt(&handle, "p1", "hello").await;
    while ev.try_recv().is_ok() {}
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target: None,
        respond_to: tx,
    });
    let report = rx.await.unwrap();
    assert_eq!(report.message, "rewound");
    let mut saw = false;
    while let Ok(Some(event)) = timeout(Duration::from_secs(2), ev.recv()).await {
        if matches!(event, SessionEvent::Usage { .. }) {
            saw = true;
            break;
        }
    }
    assert!(saw, "rewind success must emit Usage");
}
```

`COMPACT_KEEP_USER_TURNS` 是 2；上面 3 个 user turn 必有中间段。`rewound` 与 `rewind_cmd.rs` 成功报告一致。

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p nanobuild-shell --test session_tui_events --offline`

Expected: FAIL（`Usage` / `items` 不存在，或编不过）

- [ ] **Step 3: Implement**

`events.rs` 在 `TurnEnded` 后增加：

```rust
    Usage {
        used_tokens: u64,
    },
```

`commands.rs`：

```rust
    GetItems {
        respond_to: oneshot::Sender<Result<Vec<nanobuild_types::ConversationItem>, String>>,
    },
```

`handle.rs` 增加 `use nanobuild_types::ConversationItem;` 与：

```rust
    pub async fn items(&self) -> Result<Vec<ConversationItem>, String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::GetItems { respond_to: tx });
        rx.await.map_err(|_| "session actor closed".to_string())?
    }
```

`mod.rs` 的 `TurnCtx` impl（文件底部）：

```rust
impl TurnCtx {
    pub(crate) async fn emit_usage(&self) {
        let Ok(items) = self.chat.items().await else {
            return;
        };
        let Ok(ledger) = self.chat.usage_snapshot().await else {
            return;
        };
        let used = ledger.effective_input_tokens(nanobuild_chat::estimate_items_tokens(&items));
        let _ = self.events.send(SessionEvent::Usage { used_tokens: used });
    }
}
```

`actor.rs`：

- 主循环与 `run_manual_compact` 内层 `match cmd` 都加上：

```rust
Some(SessionCommand::GetItems { respond_to }) => {
    let result = self.turn_ctx.chat.items().await.map_err(|err| err.to_string());
    let _ = respond_to.send(result);
}
```

- 在两处 `TurnEnded` send **之前** `self.turn_ctx.emit_usage().await;`（`shutdown_running` 与 `finished_rx` 分支）
- Rewind 成功后：

```rust
let report = run_rewind(&self.turn_ctx, target).await;
if report.message == "rewound" {
    self.turn_ctx.emit_usage().await;
}
let _ = respond_to.send(report);
```

`compact.rs` 在 `on_agents_md_compaction();` 之后、`Ok(Compacted)` 之前：`ctx.emit_usage().await;`

`session_ui.rs` 协调循环的 `event = events.recv()` match（当前穷尽、没有 `_`）增加：

```rust
Some(SessionEvent::Usage { .. }) => {}
```

`headless.rs` 已有 `_ => {}`。`events.rs` 的 `tool_output_cost` 已有 `_ => 0`。

`crates/nanobuild/tests/session_ui.rs` 里三处假 actor（`spawn_latched_handle` / `spawn_latched_compact_handle` / `spawn_latched_rewind_handle`）各加：

```rust
SessionCommand::GetItems { respond_to } => {
    let _ = respond_to.send(Ok(Vec::new()));
}
```

禁止写成 `_ => {}` 而不 `send`：Task 7 在 rewind/clear 后 `items().await` 会一直挂。

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p nanobuild-shell --offline && cargo test -p nanobuild --test session_ui --offline`

Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild-shell
git commit -m "$(cat <<'EOF'
feat(shell): emit Usage and serve GetItems without waiting on turns

EOF
)"
```

---

### Task 2: unicode 折行

**Files:**
- Modify: `Cargo.toml`（workspace.dependencies 加 `unicode-width = "0.2"`）
- Modify: `crates/nanobuild/Cargo.toml`（依赖 `unicode-width`）
- Create: `crates/nanobuild/src/tui/mod.rs`
- Create: `crates/nanobuild/src/tui/wrap.rs`
- Modify: `crates/nanobuild/src/lib.rs`（`mod tui;`）

**Interfaces:**
- Consumes: 无
- Produces:
  ```rust
  pub const TIMESTAMP_COLS: usize = 11;
  pub fn wrap_display(text: &str, width: usize) -> Vec<String>
  pub fn content_width(term_width: usize) -> usize
  ```

- [ ] **Step 1: Write the failing test**

In `crates/nanobuild/src/tui/wrap.rs` 底部 `#[cfg(test)]`：

```rust
#[test]
fn cjk_regression_does_not_eat_timestamp() {
    let text = "我是 **nanobuild**，一个 CLI 编程助手。我在这个 git 仓库里工作，可以通过文件读写、bash 命令、搜索等工具来帮你开发、修改和调试代码。";
    let width = content_width(80);
    let lines = wrap_display(text, width);
    for line in &lines {
        assert!(!line.contains("23/2026"), "{line}");
        assert!(!line.contains("PM"), "{line} must not append timestamp");
        assert!(unicode_width::UnicodeWidthStr::width(line.as_str()) <= width);
    }
}

#[test]
fn ascii_breaks_on_spaces() {
    let lines = wrap_display("hello world from nanobuild", 11);
    assert_eq!(lines, vec!["hello world", "from", "nanobuild"]);
}

#[test]
fn content_width_reserves_timestamp() {
    assert_eq!(content_width(80), 69);
    assert_eq!(content_width(20), 20); // < 40：不留时间列
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p nanobuild --lib tui::wrap --offline`

Expected: FAIL（模块不存在）

- [ ] **Step 3: Implement**

`content_width`：`if term_width < 40 { term_width } else { term_width.saturating_sub(TIMESTAMP_COLS) }`。

`wrap_display`：用 `unicode_width::UnicodeWidthChar`。ASCII 空白可断；CJK 宽 2，字间断。`width == 0` 返回空 vec。超长无空格 token 按宽度切开。

`mod.rs` 先只 `mod wrap; pub use wrap::*;`

- [ ] **Step 4: Run tests**

Run: `cargo test -p nanobuild --lib tui::wrap --offline`

Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml crates/nanobuild
git commit -m "$(cat <<'EOF'
feat(tui): wrap transcript lines by unicode display width

EOF
)"
```

---

### Task 3: 浅 markdown

**Files:**
- Create: `crates/nanobuild/src/tui/markdown.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`

**Interfaces:**
- Consumes: `wrap_display`
- Produces:
  ```rust
  #[derive(Clone, Copy, Debug, PartialEq, Eq)]
  pub enum Mark { Plain, Bold, Italic, Code, Dim }
  pub struct MdSpan { pub text: String, pub mark: Mark }
  pub fn parse_markdown(src: &str) -> Vec<Vec<MdSpan>>  // 一行一组 spans，不含折行
  ```

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn bold_and_list_and_fence() {
    let src = "**hi**\n- item\n```\ncode **not**\n```\n";
    let rows = parse_markdown(src);
    assert_eq!(rows[0][0].mark, Mark::Bold);
    assert_eq!(rows[0][0].text, "hi");
    assert!(rows[1].iter().any(|s| s.text.contains("item")));
    let code_line = rows.iter().find(|row| row.iter().any(|s| s.text.contains("not"))).unwrap();
    assert!(code_line.iter().all(|s| s.mark == Mark::Code || s.text.contains("not")));
}

#[test]
fn unclosed_fence_does_not_panic() {
    let rows = parse_markdown("```\nstill");
    assert!(!rows.is_empty());
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p nanobuild --lib tui::markdown --offline`

Expected: FAIL

- [ ] **Step 3: Implement**

行扫描：

- 行以 ` ``` ` 开始则切换 fence；fence 内整行一个 `Mark::Code`，不解析 `*`
- 行首 `#`/`##`/`###` + 空格 → 余下 `Bold`
- 行首 `- `/`* `/`1. `… → 前缀 Plain，余下 inline
- 否则 inline：`` `code` ``、`**bold**`、`*italic*`；围栏/行内代码内部不再解析

未闭合 fence：剩余行全是 Code。

- [ ] **Step 4: Run tests**

Run: `cargo test -p nanobuild --lib --offline`

Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui
git commit -m "$(cat <<'EOF'
feat(tui): parse a markdown subset without pulldown-cmark

EOF
)"
```

---

### Task 4: TranscriptModel（事件表 + 回放 + 权限预览）

**Files:**
- Modify: `crates/nanobuild/Cargo.toml`（`chrono` workspace）
- Create: `crates/nanobuild/src/tui/transcript.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`

**Interfaces:**
- Consumes: `SessionEvent`（含 `Usage`，但 transcript 忽略）、`ConversationItem`
- Produces:
  ```rust
  pub enum ToolStatus { Running, Ok, Failed }
  pub enum SystemKind { Info, Error }
  pub enum TranscriptEntry { User{..}, Assistant{..}, Thought{..}, Tool{..}, Worked{..}, System{..} }
  pub struct TranscriptModel { /* entries, turn_started, thought_started */ }
  impl TranscriptModel {
      pub fn entries(&self) -> &[TranscriptEntry]
      pub fn echo_user(&mut self, text: &str, now: chrono::DateTime<chrono::Local>) // 只插 User，不改 turn_started
      pub fn apply_event(&mut self, event: &SessionEvent, now: chrono::DateTime<chrono::Local>, tick: std::time::Instant)
      pub fn system(&mut self, text: &str, kind: SystemKind)
      pub fn set_permission_ask(&mut self, name: &str, summary: &str)
      pub fn permission_resolved(&mut self, allowed: bool)
      pub fn replace_items(&mut self, items: &[ConversationItem])
      pub fn begin_turn(&mut self, at: std::time::Instant)
  }
  ```

时间戳字段用 `Option<String>`，格式 `%-I:%M %p` 再 `trim`。`echo_user` **不得**调用 `begin_turn`。

- [ ] **Step 1: Write the failing tests**

`transcript.rs` 的 `#[cfg(test)]` 必须覆盖规格表：

```rust
fn now() -> chrono::DateTime<chrono::Local> { chrono::Local::now() }
fn tick() -> std::time::Instant { std::time::Instant::now() }

#[test]
fn text_deltas_merge_then_tool_opens_new_assistant() {
    let mut t = TranscriptModel::default();
    t.apply_event(&SessionEvent::TextDelta { text: "A".into() }, now(), tick());
    t.apply_event(&SessionEvent::TextDelta { text: "B".into() }, now(), tick());
    t.apply_event(&SessionEvent::ToolStarted { name: "list_dir".into(), summary: ".".into() }, now(), tick());
    t.apply_event(&SessionEvent::TextDelta { text: "C".into() }, now(), tick());
    match &t.entries()[0] {
        TranscriptEntry::Assistant { text, .. } => assert_eq!(text, "AB"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(t.entries()[1], TranscriptEntry::Tool { .. }));
    match &t.entries()[2] {
        TranscriptEntry::Assistant { text, .. } => assert_eq!(text, "C"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn drops_tool_output_and_prompt_queued() {
    let mut t = TranscriptModel::default();
    t.apply_event(&SessionEvent::ToolOutputDelta { name: "bash".into(), text: "nope".into() }, now(), tick());
    t.apply_event(&SessionEvent::PromptQueued { prompt_id: "x".into(), preview: "p".into() }, now(), tick());
    assert!(t.entries().is_empty());
}

#[test]
fn completed_adds_worked_cancelled_does_not() {
    let mut t = TranscriptModel::default();
    t.begin_turn(tick());
    t.echo_user("hi", now());
    t.apply_event(&SessionEvent::TurnEnded { prompt_id: "1".into(), outcome: TurnOutcome::Completed { final_text: "x".into() } }, now(), tick());
    assert!(t.entries().iter().any(|e| matches!(e, TranscriptEntry::Worked { .. })));

    let mut t = TranscriptModel::default();
    t.begin_turn(tick());
    t.echo_user("hi", now());
    t.apply_event(&SessionEvent::TurnEnded { prompt_id: "1".into(), outcome: TurnOutcome::Cancelled }, now(), tick());
    assert!(!t.entries().iter().any(|e| matches!(e, TranscriptEntry::Worked { .. })));
    assert!(t.entries().iter().any(|e| matches!(e, TranscriptEntry::System { text, .. } if text == "cancelled")));
}

#[test]
fn permission_preview_then_deny_marks_failed_without_tool_started() {
    let mut t = TranscriptModel::default();
    t.set_permission_ask("search_replace", "--- a\n+++ b\n");
    t.permission_resolved(false);
    match t.entries() {
        [TranscriptEntry::Tool { name, summary, status: ToolStatus::Failed }] => {
            assert_eq!(name, "search_replace");
            assert!(summary.contains("+++ b"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn allow_then_same_tool_started_does_not_duplicate() {
    let mut t = TranscriptModel::default();
    t.set_permission_ask("write_file", "a.rs (1 lines)");
    t.permission_resolved(true);
    t.apply_event(&SessionEvent::ToolStarted { name: "write_file".into(), summary: "a.rs (1 lines)".into() }, now(), tick());
    t.apply_event(&SessionEvent::ToolFinished { name: "write_file".into(), ok: true }, now(), tick());
    assert_eq!(t.entries().len(), 1);
    assert!(matches!(t.entries()[0], TranscriptEntry::Tool { status: ToolStatus::Ok, .. }));
}

#[test]
fn replay_skips_system_and_maps_tools() {
    let items = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("q"),
        ConversationItem::assistant("ans", vec![nanobuild_types::ToolCall { id: "c1".into(), name: "list_dir".into(), arguments: "{}".into() }]),
        ConversationItem::tool_result("c1", "ok files"),
        ConversationItem::system_reminder("nudge"),
    ];
    let mut t = TranscriptModel::default();
    t.replace_items(&items);
    assert!(t.entries().iter().all(|e| !matches!(e, TranscriptEntry::System { .. })));
    assert!(matches!(t.entries()[0], TranscriptEntry::User { .. }));
    assert!(matches!(t.entries()[1], TranscriptEntry::Assistant { .. }));
    assert!(matches!(t.entries()[2], TranscriptEntry::Tool { status: ToolStatus::Ok, .. }));
}

#[test]
fn empty_assistant_still_replays_tools() {
    let items = vec![
        ConversationItem::assistant(
            "",
            vec![nanobuild_types::ToolCall {
                id: "c1".into(),
                name: "list_dir".into(),
                arguments: r#"{"path":"."}"#.into(),
            }],
        ),
        ConversationItem::tool_result("c1", "permission denied: no"),
    ];
    let mut t = TranscriptModel::default();
    t.replace_items(&items);
    assert!(t.entries().iter().all(|e| !matches!(e, TranscriptEntry::Assistant { .. })));
    assert!(matches!(t.entries()[0], TranscriptEntry::Tool { status: ToolStatus::Failed, .. }));
}

#[test]
fn queued_user_does_not_reset_worked_clock() {
    let mut t = TranscriptModel::default();
    let start = std::time::Instant::now() - std::time::Duration::from_millis(80);
    t.begin_turn(start);
    t.echo_user("first", now());
    t.echo_user("queued", now());
    t.apply_event(
        &SessionEvent::TurnEnded {
            prompt_id: "1".into(),
            outcome: TurnOutcome::Completed { final_text: "x".into() },
        },
        now(),
        std::time::Instant::now(),
    );
    match t.entries().iter().find(|e| matches!(e, TranscriptEntry::Worked { .. })) {
        Some(TranscriptEntry::Worked { duration }) => {
            assert!(*duration >= std::time::Duration::from_millis(50));
        }
        other => panic!("{other:?}"),
    }
}
```

另测：`ReasoningDelta` 插入 live Thought；随后 `TextDelta` 将其收口。`ToolFinished` 在没有 Running 时忽略。

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p nanobuild --lib tui::transcript --offline`

Expected: FAIL

- [ ] **Step 3: Implement** 严格按 spec §5 / §6 / §8 权限预览。要点：

- `PromptQueueState` / `Usage` / `ToolOutputDelta` / `PromptQueued`：no-op
- `TextDelta`：若最后一条不是 Assistant 则 push；时间只在新建时写入
- `ReasoningDelta`：若无 `live==true` Thought 则插入；`finish_thought(tick)` 在 TextDelta/ToolStarted/TurnEnded
- `ToolStarted`：最后一条同名 Running 则只更新 summary
- `set_permission_ask`：push Tool Running（全文 summary）
- `permission_resolved(false)`：最后 Running → Failed；`true` 不动
- `TurnEnded`：`finish_thought`；Completed/Empty 且 `turn_started` 存在才 Worked；然后清空 `turn_started`；Cancelled → system `cancelled`；Stationarity / MaxTurns 用 `session_ui` 现有文案；Error 不打行
- `replace_items`：清空后按 spec 回放。Assistant `content` 空则不插 Assistant，但仍展开 `tool_calls`。ToolResult：`content == "interrupted"` 或 `content.contains("permission denied")` → Failed；缺 result → Failed。summary = arguments 单行截到 80 列

Worked 文案：`<60s` → `{n}s`；否则 `{m}m{ss}s`。Thought done：`<1s` 用一位小数，否则整秒。

- [ ] **Step 4: Run tests**

Run: `cargo test -p nanobuild --lib --offline`

Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild
git commit -m "$(cat <<'EOF'
feat(tui): map session events and JSONL replay into transcript entries

EOF
)"
```

---

### Task 5: 输入盒 + 斜杠浮层

**Files:**
- Create: `crates/nanobuild/src/tui/slash.rs`
- Create: `crates/nanobuild/src/tui/input_box.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`

**Interfaces:**
- Consumes: 无
- Produces:
  ```rust
  pub struct SlashEntry { pub command: &'static str, pub help: &'static str, pub tab: &'static str }
  pub fn slash_commands() -> &'static [SlashEntry]
  pub fn slash_matches(buffer: &str) -> Vec<&'static SlashEntry> // 仅当 buffer 匹配 ^/[^\s]*$
  pub fn slash_visible(buffer: &str) -> bool

  pub struct InputBox { /* buffer, cursor, history, hist_idx, slash_idx, pending_cont */ }
  impl InputBox {
      pub fn insert(&mut self, ch: char)
      pub fn backspace(&mut self)
      pub fn tab_complete(&mut self)
      pub fn move_slash(&mut self, delta: i32) // 浮层可见时
      pub fn history(&mut self, delta: i32)    // 浮层不可见时
      pub fn submit(&mut self) -> Option<String> // 浮层可见：换成选中命令（无强制尾空格）；\ 续行返回 None；成功非空则 remember
      pub fn dismiss_slash(&mut self)
      pub fn clear(&mut self)
      pub fn buffer(&self) -> &str
      pub fn selected_slash(&self) -> Option<&'static SlashEntry>
      pub fn remember(&mut self, prompt: String) // 最多 256；不记空串
  }
  ```

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn slash_prefix_exits_only() {
    let names: Vec<_> = slash_matches("/ex").iter().map(|e| e.command).collect();
    assert_eq!(names, vec!["/exit"]);
    assert!(!slash_commands().iter().any(|e| e.command == "/quit"));
    assert_eq!(slash_matches("/exz").len(), 0);
    assert!(!slash_visible("/resume "));
    assert_eq!(slash_matches("/").len(), 8);
}

#[test]
fn tab_resume_adds_space_enter_does_not() {
    let mut box_ = InputBox::default();
    for c in "/res".chars() { box_.insert(c); }
    box_.tab_complete();
    assert_eq!(box_.buffer(), "/resume ");
    let mut box_ = InputBox::default();
    for c in "/ex".chars() { box_.insert(c); }
    let line = box_.submit().unwrap();
    assert_eq!(line, "/exit");
}

#[test]
fn bare_slash_enter_sends_help() {
    let mut box_ = InputBox::default();
    box_.insert('/');
    assert_eq!(box_.submit().as_deref(), Some("/help"));
}

#[test]
fn continuation_and_history_skip_permission_keys() {
    let mut box_ = InputBox::default();
    for c in "hello\\".chars() { box_.insert(c); }
    assert!(box_.submit().is_none());
    for c in "world".chars() { box_.insert(c); }
    assert_eq!(box_.submit().as_deref(), Some("hello\nworld"));
    box_.history(-1);
    assert_eq!(box_.buffer(), "hello\nworld");
}
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p nanobuild --lib tui::slash --offline && cargo test -p nanobuild --lib tui::input_box --offline`

Expected: FAIL

- [ ] **Step 3: Implement**

`slash_commands` 顺序与 spec 表完全一致（8 条）。`tab` 列：`/resume ` 与 `/rewind ` 带尾空格，其余不带。

`submit`：若 `slash_visible(buffer)` 且有选中项，提交 `entry.command`（**不要** tab 尾空格）。续行：`split_continuation`（已有 `crate::input::split_continuation`）在剥 `\\` 后把片段攒进 `pending_cont`，返回 None。返回 `Some(s)` 且 `!s.is_empty()` 时内部 `remember(s.clone())`。

`remember`：`VecDeque` 上限 256。权限键不走 `submit`（Task 8 直接 `InputEvent::Line("y")`）。

- [ ] **Step 4: Run tests**

Run: `cargo test -p nanobuild --lib --offline`

Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui
git commit -m "$(cat <<'EOF'
feat(tui): add slash prefix complete and multiline input box

EOF
)"
```

---

### Task 6: 纯文本渲染快照（header / entries / footer）

**Files:**
- Create: `crates/nanobuild/src/tui/theme.rs`
- Create: `crates/nanobuild/src/tui/git_header.rs`
- Create: `crates/nanobuild/src/tui/render.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`

**Interfaces:**
- Consumes: `TranscriptModel` / `wrap` / `markdown` / `slash`
- Produces:
  ```rust
  pub fn fmt_tokens(n: u64) -> String
  pub fn shorten_cwd(cwd: &Path, home: Option<&Path>) -> String
  pub fn git_branch(cwd: &Path) -> Option<String> // 500ms 超时，失败 None
  pub fn permission_label(bypass: bool, accept_edits: bool) -> &'static str
  pub fn render_header(branch: Option<&str>, cwd_disp: &str, used: Option<u64>, window: u64, width: usize) -> String
  pub fn render_footer(model: &str, bypass: bool, accept_edits: bool, queued: usize) -> String
  pub fn render_transcript(model: &TranscriptModel, width: usize) -> Vec<String>
  ```

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn fmt_tokens_and_header_omits_zero_usage() {
    assert_eq!(fmt_tokens(12), "12");
    assert_eq!(fmt_tokens(12_000), "12K");
    let h = render_header(Some("nanobuild-mvp"), "~/work/ossp/nanobuild", None, 256_000, 80);
    assert!(h.contains("nanobuild-mvp"));
    assert!(!h.contains("0 /"));
    let h2 = render_header(None, "~/x", Some(12_000), 256_000, 80);
    assert!(h2.contains("12K / 256K"));
}

#[test]
fn footer_queued_and_modes() {
    assert_eq!(render_footer("grok-4", false, false, 0), "grok-4 · default");
    assert_eq!(render_footer("grok-4", false, true, 2), "grok-4 · accept-edits · queued 2");
    assert_eq!(render_footer("grok-4", true, true, 0), "grok-4 · always-approve");
}

#[test]
fn transcript_user_and_tool_structure() {
    let mut t = TranscriptModel::default();
    t.echo_user("你是谁？", chrono::Local::now());
    t.set_permission_ask("list_dir", ".");
    t.permission_resolved(true);
    t.apply_event(&SessionEvent::ToolFinished { name: "list_dir".into(), ok: true }, chrono::Local::now(), std::time::Instant::now());
    let lines = render_transcript(&t, 80);
    assert!(lines.iter().any(|l| l.contains("你是谁？")));
    assert!(lines.iter().any(|l| l.contains("list_dir") && l.contains("ok")));
}

#[test]
fn cjk_user_line_keeps_timestamp_in_right_column() {
    let mut t = TranscriptModel::default();
    let ts = chrono::Local::now();
    t.echo_user(
        "我是 **nanobuild**，一个 CLI 编程助手。我在这个 git 仓库里工作，可以通过文件读写、bash 命令、搜索等工具来帮你开发、修改和调试代码。",
        ts,
    );
    let stamp = ts.format("%-I:%M %p").to_string();
    let stamp = stamp.trim();
    let lines = render_transcript(&t, 80);
    for line in &lines {
        assert!(!line.contains("23/2026"), "{line}");
        assert!(unicode_width::UnicodeWidthStr::width(line.as_str()) <= 80, "{line}");
        if line.contains(stamp) {
            let tail = if line.len() >= 11 { &line[line.len() - 11..] } else { "" };
            assert!(tail.contains(stamp), "timestamp must sit in the right 11 cols: {line}");
            assert!(!line[..line.len() - 11].contains(stamp), "{line}");
        }
    }
    assert!(lines.iter().any(|l| l.contains(stamp)));
}
```

`git_branch`：用 `std::process::Command` + 线程 `recv_timeout(500ms)`。超时只放弃等结果，不必杀子进程。单测可对非 git 目录断言 `None`（`tempfile`）。

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p nanobuild --lib tui::render --offline`

Expected: FAIL

- [ ] **Step 3: Implement**

`fmt_tokens`：`<1000` 原样，否则 `(n as f64 / 1000.0).round() as u64` + `K`。

`render_header`：宽度不够先丢 token，再中间截断 cwd。

`render_transcript`：User 行左文本右时间（无时间则不要空白占位错位）；Tool 用 `◆ name  summary`，ok/failed 后缀；Thought / Worked / System 按 spec。User/Tool/System/Thought/Worked 只 `wrap_display`，不 `parse_markdown`。Assistant 先 `parse_markdown`，再对每行拼接文本 `wrap_display`，续行继承该行第一个非空 span 的 `Mark`。

theme.rs 只放 RGB 常量（spec §7 列表），本任务渲染函数可以不引用颜色。

- [ ] **Step 4: Run tests**

Run: `cargo test -p nanobuild --lib --offline`

Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild/src/tui
git commit -m "$(cat <<'EOF'
feat(tui): render header, footer, and transcript to plain lines

EOF
)"
```

---

### Task 7: `SessionView` + 协调循环去掉 `print!`

**Files:**
- Modify: `crates/nanobuild/src/tui/mod.rs`（`SessionView` + `NullView`）
- Modify: `crates/nanobuild/src/session_ui.rs`
- Modify: `crates/nanobuild/tests/session_ui.rs`（若签名变化；行为断言保持）

**Interfaces:**
- Consumes: Task 4–6
- Produces: 规格中的 `SessionView` trait（含 `begin_turn` / `input_is_empty` / `clear_input`）。`NullView::input_is_empty` 恒为 true；`begin_turn` / `clear_input` 为空。`run_session_ui_with_input*` 使用 `NullView`。

- [ ] **Step 1: Write the failing test**

在 `tui/mod.rs`：

```rust
#[test]
fn null_view_permission_roundtrip_does_not_panic() {
    let mut v = NullView::default();
    v.set_permission_ask(Some(("bash", "echo hi")));
    v.permission_resolved(false);
    v.echo_user("x");
    v.system("compacted", SystemKind::Info);
}
```

再在 `crates/nanobuild/tests/session_ui.rs` 增加：注入 `/help` 然后 `/exit` 的现有路径必须仍退出码 0（已有类似测试则不重复）。若没有「first_prompt 会发 Prompt」测试，保持现有测试即可——本步红灯来自编译：`run_session_loop` 尚未接 `SessionView`。

先把 trait 写进 `mod.rs`（测试能编），再改 `session_ui.rs` 让所有 `print!`/`println!`/`eprintln!` 在会话循环里消失。

- [ ] **Step 2: Run existing session_ui tests (they still pass until loop changes)**

本步以「循环改为 view 后 `cargo test -p nanobuild --test session_ui --offline` 必须绿」为完成条件。先加 trait 会绿；替换 print 时用测试守回归。

- [ ] **Step 3: Implement wiring**

`SessionView` 按 spec 原样。`NullView` 内部可持有 `TranscriptModel` 以便将来断言，但测试不要求。

`run_session_ui_with_input*`：**禁止**查 TTY、禁止 alt-screen，构造 `NullView`。

`run_session_ui` / `run_session_ui_with_options`（真实输入）：先不要上 ratatui（Task 8）。本任务真实输入仍可暂时 reedline，但循环必须走 view——会再乱一版 stdout，允许，Task 8 立刻拆掉。更干净的做法：本任务只改 `run_session_loop_with_max_turns` 增加 `view: &mut dyn SessionView`，`run_session_ui_with_input` 传入 `NullView`。

循环改动（禁止再 `print!`）：

| 旧 | 新 |
| --- | --- |
| `println!("{}: {}", ask.name, ask.summary)` + allow 行 | `view.set_permission_ask(Some((&ask.name, &ask.summary)))` |
| `TextDelta` / `ReasoningDelta` / tools / Error / TurnEnded | `view.apply_event(&event)`；`PromptQueueState` 仍 `queue.apply` 然后 `view.set_queue(&queue)` |
| `PromptQueued` | 忽略 |
| `ToolOutputDelta` | 忽略 |
| `print_turn_outcome` | 删除；由 transcript.apply 处理 |
| `first_prompt` | `view.echo_user(&text); view.begin_turn(); send_prompt`。`echo_user` 不记 Instant |
| 普通 Prompt（`handle_line`） | `view.echo_user(&text)`；仅当提交前 `!queue.busy()` 时 `view.begin_turn()`；再 `send_prompt` |
| `TurnEnded` 之后 | `view.apply_event` 后若 `queue.busy()` 再 `view.begin_turn()` |
| `/help` 等 | `view.system(...)`。`/help` 第一行 `session {id}` |
| `/always-approve` / `/accept-edits` | 改 permission 后 `view.set_permission_mode(permission.bypass(), permission.accept_edits())` |
| `handle_line` 里 y/a/n 成功后 | `view.permission_resolved(decision != Deny)`（Allow 为 true，Deny 为 false）。先 `take` ask 再 resolve。把空行当 Deny 的分支删掉：只有 `n`/`N` 是否认；空行和其它静默 `return None` |
| compact 结果 | `view.system`（`compacted` / `nothing to compact` / 错误） |
| rewind 结果 | `print_rewind_report` 改成多次 `view.system`；**仅** `report.message == "rewound"` 时 `view.replace_items(&handle.items().await.unwrap_or_default())` |
| `print_banner` | 删除；循环开始时 `view.set_model` / `set_header` / `set_context_window` / `set_permission_mode` |
| `/clear` / resume 换会话后 | `view.replace_items(&handle.items().await.unwrap_or_default())` 并重设 header（`replace_items` 清 used） |

`handle_line` 签名增加 `view: &mut dyn SessionView`。所有 `println!`/`eprintln!` 在该函数和循环中换成 `view.system`。

`Usage` 事件：`view.apply_event`；`NullView` 可忽略，`TuiView` 在 Task 8 写 used。为了 NullView 简单，把 used 放进 `TuiView` 而 trait `apply_event` 仍转发整事件。也可在 trait 里让 `NullView.apply_event` 空。

启动：`run_session_ui_with_input` 在 subscribe 之后 `handle.items().await` → `view.replace_items`。

`echo_user` 必须在 `send_prompt` 之前。`begin_turn` 在 `echo_user` 之后、且仅当本轮真正开始时调用。

Ctrl-C 在协调循环里按 spec 优先级拆开（不要全丢给 `handle_ctrl_c`）：

```rust
Some(InputEvent::CtrlC) => {
    let had_ask = active_ask.is_some();
    let busy = session_busy(&queue, &compact_rx, &rewind_rx) || had_ask;
    if !busy && !view.input_is_empty() {
        view.clear_input();
    } else if let Some(code) = handle_ctrl_c(
        &handle,
        &mut active_ask,
        &mut cancel_ack,
        session_busy(&queue, &compact_rx, &rewind_rx),
    ) {
        return code;
    } else if had_ask {
        view.permission_resolved(false);
        view.set_permission_ask(None);
    }
}
```

- [ ] **Step 4: Run tests**

Run: `cargo test -p nanobuild --offline && cargo test -p nanobuild-shell --offline`

Expected: PASS。会话循环测试不得进 alt-screen。

- [ ] **Step 5: Commit**

```bash
git add crates/nanobuild
git commit -m "$(cat <<'EOF'
refactor(session-ui): drive the session loop through SessionView

EOF
)"
```

---

### Task 8: ratatui TUI、TTY 门、去掉 reedline、文档

**Files:**
- Modify: `Cargo.toml` workspace.dependencies：
  ```toml
  ratatui = "0.29"
  crossterm = { version = "0.28", features = ["event-stream"] }
  ```
  并删掉 `reedline`（确认无其它 crate 引用）
- Modify: `crates/nanobuild/Cargo.toml`：加 `ratatui`、`crossterm`；删 `reedline`（`chrono` 若 Task 4 已加则不要重复）
- Create: `crates/nanobuild/src/tui/app.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`
- Modify: `crates/nanobuild/src/session_ui.rs`（真实输入路径）
- Modify: `crates/nanobuild/src/lib.rs`（`run()` 可把 TTY 检查放在 `new_session` 前）
- Modify: `README.md`、`README.zh-CN.md`
- Modify: `docs/superpowers/specs/2026-08-23-session-tui-design.md` 状态 → 已确认
- Modify: `.gitignore`（已有 `.superpowers/` 则跳过）

**Interfaces:**
- Consumes: Task 5–7
- Produces:
  ```rust
  pub fn can_start_interactive_tui(stdin_tty: bool, stdout_tty: bool) -> bool
  pub struct TuiView { /* Terminal, TranscriptModel, InputBox, used_tokens, ... */ }
  impl SessionView for TuiView { ... }
  impl TuiView {
      pub fn enter() -> std::io::Result<Self>
      pub fn handle_crossterm(&mut self, event: crossterm::event::Event) -> Option<InputEvent>
      pub fn draw(&mut self) -> std::io::Result<()>
  }
  impl Drop for TuiView { /* disable mouse, leave alt-screen, disable raw */ }
  ```

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn tty_gate() {
    assert!(can_start_interactive_tui(true, true));
    assert!(!can_start_interactive_tui(true, false));
    assert!(!can_start_interactive_tui(false, true));
}

#[test]
fn permission_keys_and_enter_ignored() {
    let mut v = TuiView::headless_for_test(80, 24); // 不进真实 alt-screen：用 TestBackend 或只测 handle 函数
    v.set_permission_ask(Some(("bash", "echo")));
    assert!(matches!(v.handle_crossterm(key('y')), Some(InputEvent::Line(s)) if s == "y"));
    v.set_permission_ask(Some(("bash", "echo")));
    assert!(v.handle_crossterm(key_enter()).is_none());
}

#[test]
fn idle_ctrl_c_clears_draft() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.handle_crossterm(key('h'));
    v.handle_crossterm(key('i'));
    assert!(!v.input_is_empty());
    v.clear_input();
    assert!(v.input_is_empty());
}
```

`key` / `key_enter` 用 `crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers}`。

`TuiView::headless_for_test` 不调用 `enable_raw_mode`；`terminal` 用 `ratatui::backend::TestBackend`。`Drop` 若未 `entered` 则不 disable raw mode。

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p nanobuild --lib tui::app --offline`

Expected: FAIL

- [ ] **Step 3: Implement**

`can_start_interactive_tui` 放 `tui/mod.rs`。

`run()`（`lib.rs`）在 `!plan.print` 分支：**先** `stdin().is_terminal() && stdout().is_terminal()`，失败则 `eprintln!("nanobuild interactive UI requires a TTY; use -p"); return 2;`，**然后**才 `new_session`。测试入口 `run_session_ui_with_input*` 不走该门。

`TuiView::enter`：`enable_raw_mode`、`EnterAlternateScreen`、`EnableMouseCapture`、`EnableBracketedPaste`、panic hook 里做与 `Drop` 相同的还原（含 `DisableBracketedPaste`）。`entered: bool` 为 false 时 `Drop` 什么都不做。

布局（ratatui `Layout`）：header 1、transcript Min(1)、slash/perm 按需、input 3、footer 1。

`handle_crossterm`：

- 权限 ask 活跃：`y/Y/a/A/n/N` → `Some(Line)`；其它（含 Enter）None；Esc 无
- `Event::Key` Ctrl-C / Ctrl-D 一律变成 `InputEvent`（清草稿 vs Cancel 由 Task 7 循环判定）
- PageUp/PageDown / `MouseEventKind::ScrollUp/Down`：改 `follow`/`scroll`，None
- 斜杠可见时 Up/Down → `input.move_slash`；否则 `history`
- Tab → `tab_complete`
- Esc → `dismiss_slash`
- Enter → `input.submit()` 映射 `Line`（None 表示续行）
- 可打印字符 / Backspace / paste（`Event::Paste` 若开启 bracketed paste）进 `InputBox`
- Resize → 记下宽度，draw 时用

`SessionView for TuiView`：每个方法改状态后 `let _ = self.draw()`。`echo_user` 设 `follow = true`。`tick` 更新 live Thought 的经过时间并 draw。`replace_items` 把 `used_tokens = None`。

`KeyCode::Enter` 带 `SHIFT` 与普通 Enter 相同（规格非目标）。

协调循环（仅 TuiView 路径）`select!` 增加：

```rust
term = term_rx.recv() => if let Some(ev) = term {
    if let Some(input) = view.handle_crossterm(ev) {
        // 走现有 handle_line / handle_ctrl_c
    }
    let _ = view.draw();
}
_ = tick.tick() => view.tick(Instant::now()),
```

`EventStream`（`crossterm::event::EventStream`）在 `TuiView::enter` 后 `tokio::spawn` 把事件发进 `mpsc`。测试路径没有 `term_rx`。

删除 `spawn_reedline_input` 与 `use reedline`。

`/help` 第一行：`session {id}`。

README 两份：把「native terminal scroll + reedline / 终端原生滚动」改成全屏 TUI；写明斜杠 `/` 浮层、Tab 补全、权限单键、顶栏 token、需要 TTY。

- [ ] **Step 4: Run tests**

Run:

```bash
cargo test --workspace --offline
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

Expected: 全部 PASS。`reedline` 不再出现在 `Cargo.lock` 依赖图里（`rg reedline Cargo.lock` 应无包，或仅历史无引用）。

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock crates/nanobuild README.md README.zh-CN.md docs/superpowers/specs/2026-08-23-session-tui-design.md
git commit -m "$(cat <<'EOF'
feat(tui): run a ratatui session shell and drop reedline

EOF
)"
```

---

## Spec coverage

| Spec 节 | Task |
| --- | --- |
| §1 目标 / TTY 门 / `-p` | 8 |
| §2 决策 | 全局 + 各 task |
| §3 顶栏/底栏 | 6、8 |
| §4 条目样子 | 4、6 |
| §5 事件表 / markdown / CJK 回归 | 1、2、3、4 |
| §6 GetItems 回放 / compact 不回放 | 1、4、7 |
| §7 模块 / 依赖 / NullView | 2–8 |
| §8 键盘 / 权限预览 / 斜杠无 quit | 4、5、7、8 |
| §9 协调循环 / first_prompt echo / begin_turn | 7、8 |
| §10 测试清单 | 各 task 单测 + 现有 session_ui |
| §11 README / gitignore / spec 状态 | 8 |
| §12 切分 | Task 1 / 2–4 / 5 / 7–8 |
