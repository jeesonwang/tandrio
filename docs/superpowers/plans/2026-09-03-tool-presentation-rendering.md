# nanobuild TUI Tool Presentation Rendering Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 为 nanobuild 当前 8 个工具建立结构化、可扩展的 TUI 展示层，并为 Bash/后台任务保留真实 ANSI 与终端进度行为。

**Architecture:** `nanobuild-tools` 产生独立于模型文本的 `ToolDisplayData`，`nanobuild-shell` 通过 `SessionEvent` 传递，`TranscriptModel` 保存并由分类 renderer 消费。公共卡片层统一边框、间距、换行、截断、选择与缓存；Execute、Edit、Read、Search、List、Task 和 Generic renderer 仅实现各自内容语义。Generic 是 renderer profile，不是 `ToolDisplayData` 变体。分组 Read/List 不把成员压成一条丢失 display 的合成记录，renderer 按成员展示数据绘制。

**Tech Stack:** Rust 2021、ratatui 0.29、crossterm 0.28、syntect 5.3.0、vte 0.15.0、unicode-segmentation、unicode-width、similar 2、regex 1。

**Spec:** `docs/superpowers/specs/2026-09-03-terminal-output-rendering-design.md`

## Global Constraints

- 覆盖 `bash`、`read_file`、`list_dir`、`grep`、`write_file`、`search_replace`、`get_task_output`、`kill_task`；未知工具必须回退 Generic。
- 不实现 nanobuild 尚不存在的 Web、Memory、Hook 工具。
- 不改变工具给模型返回的 `prompt_text`，展示数据只供 session/TUI 使用。
- 普通 Bash `git diff` 不由 TUI 二次着色；只有命令自身输出 ANSI 时才显示颜色。
- Edit renderer 的结构化 diff 主动显示语义色、双侧行号和代码高亮。
- 保持 stdout/stderr 管道执行模型，不分配 PTY，不转交 stdin，不支持交互式全屏程序。
- 选择和复制必须输出终端最终可见的纯文本，不包含 ANSI 或被 `\r` 覆盖的旧字符。
- ANSI 解析不得执行 OSC 8、OSC 52、标题设置或其他外部副作用；光标和转录大小必须有硬上限。
- TUI 卡片间距、diff 边界、搜索行号和路径换行基线是 commit `9cf0150`（`fix(tui): refine diff classification, search highlighting, and wrap rebalancing`）。后续任务不得回退 `app.rs` / `render.rs` / `wrap.rs` 中这些行为；不要把无关脏文件（例如已删除的 `docs/reviews/*`）带进本计划的提交。
- 不要从自然语言 `summary` 或 `prompt_text` 反推路径、行号、diff 或任务状态。后台 Bash 的 `task_id` 必须来自工具层 `ExecuteDisplay.task_id`。
- 每个任务都先写失败测试，再做最小实现；每个任务结束只提交该任务列出的文件。
- 本轮不实现按终端颜色能力把真彩量化成 16 色的第二条路径；Indexed 映射 `Color::Indexed`，Rgb 映射 `Color::Rgb`。命令高亮只全局缓存 `SyntaxSet`/`ThemeSet`，不做按命令字符串的二次缓存。

---

## File Structure

- Create `crates/nanobuild-tools/src/presentation.rs`: 工具展示数据、状态、diff/search/list/task 结构、UTF-8 容量上限和 `started_display`。
- Modify `crates/nanobuild-tools/src/tool.rs`: `ToolRunResult` 增加可选展示数据和构造方法。
- Modify `crates/nanobuild-tools/src/implementations/*.rs`: Task 1 只把 struct 字面量换成 builder；Bash 成功/后台路径在 Task 1 挂上 `ExecuteDisplay`；其余工具的 finished display 在对应后续任务产生。
- Modify `crates/nanobuild-shell/src/session/events.rs`: started/finished 事件携带可选展示数据。
- Modify `crates/nanobuild-shell/src/session/tool_calls.rs`: 从调用参数建立 started 展示数据，转发 finished 展示数据，并用 `ExecuteDisplay.task_id` 挂后台 pump。
- Modify `crates/nanobuild/src/tui/transcript.rs`: `TranscriptEntry::Tool` 保存、合并和恢复展示数据；Execute/Task 保留 VTE 所需控制字节。
- Create `crates/nanobuild/src/tui/tool_display.rs`: renderer profile 分派、公共逻辑行类型和 Generic 回退。
- Create `crates/nanobuild/src/tui/tool_renderers/{execute,edit,read,search,list,task}.rs`: 各工具的逻辑行生成器。
- Create `crates/nanobuild/src/tui/syntax_highlight.rs`: Bash 与文件语法高亮、缓存和纯文本回退。
- Create `crates/nanobuild/src/tui/terminal_output.rs`: 有界 VTE 终端模型、styled/plain 双输出。
- Modify `crates/nanobuild/src/tui/markdown.rs`: span 支持显式前景、背景和终端修饰；语义辅助色与 ANSI dim 分开。
- Modify `crates/nanobuild/src/tui/render.rs`: 接入公共框架与 renderer，删除 Bash 文本 diff 推断；正文使用主前景色。
- Modify `crates/nanobuild/src/tui/app.rs`: 把扩展 span 样式映射到 ratatui；`LineStyle::ToolOutput` 使用 `FG`。
- Modify `crates/nanobuild/src/tui/scrollback.rs`: 分组卡片保留成员条目；缓存 renderer 输出，并保证高度、选择和绘制同源。
- Modify `crates/nanobuild/src/tui/wrap.rs`: 增加 hanging indent / gutter 续行 API，不回退 `9cf0150` 的路径换行修复。
- Modify root `Cargo.toml` and `crates/nanobuild/Cargo.toml`: 加入 syntect 5.3.0 与 vte 0.15.0。

### Task 0: Confirm Existing TUI Baseline

**Files:**
- Verify only: `crates/nanobuild/src/tui/app.rs`
- Verify only: `crates/nanobuild/src/tui/render.rs`
- Verify only: `crates/nanobuild/src/tui/wrap.rs`

**Interfaces:**
- Consumes: commit `9cf0150` 已包含的卡片间距、diff 边界、搜索行号和路径换行修复。
- Produces: 一份已验证、不再额外提交的实现基线。本任务不产生 commit。

- [ ] **Step 1: Confirm the baseline commit and working tree**

```bash
git rev-parse --verify 9cf0150
git merge-base --is-ancestor 9cf0150 HEAD
git status --short
git diff --stat -- crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/wrap.rs
git diff --check
```

Expected: `9cf0150` exists and is an ancestor of `HEAD`. The three TUI files have empty diffs. Other dirty paths, if any (for example deleted `docs/reviews/*`), stay unstaged and must not be added by later tasks. If any of the three TUI files is dirty, stop and report; do not fold those changes into this plan.

- [ ] **Step 2: Verify existing TUI tests**

```bash
cargo fmt --all -- --check
cargo test -p nanobuild --lib tui::
```

Expected: both commands exit 0. If either fails, stop and report the exact failure as a pre-existing baseline issue. Do not commit.

### Task 1: Tool Display Contract

**Files:**
- Create: `crates/nanobuild-tools/src/presentation.rs`
- Modify: `crates/nanobuild-tools/src/lib.rs`
- Modify: `crates/nanobuild-tools/src/tool.rs`
- Modify: `crates/nanobuild-tools/src/dispatch.rs`
- Modify: `crates/nanobuild-tools/src/bridge.rs`
- Modify: `crates/nanobuild-tools/src/implementations/{bash,read_file,list_dir,grep,write_file,search_replace,task_output,kill_task}.rs`
- Modify: `crates/nanobuild-tools/tests/bash.rs`
- Modify: `crates/nanobuild-tools/tests/bridge.rs`
- Test: inline unit tests in `crates/nanobuild-tools/src/presentation.rs`

**Interfaces:**
- Consumes: existing `ToolRunResult { ok, prompt_text, summary }` and JSON tool arguments.
- Produces: `ToolDisplayData`, `ToolDisplayStatus`, `ListRow`, `clamp_display_text`, `ToolRunResult::new`, `ToolRunResult::with_display`, `started_display(name, args)`, and bash success/background `ExecuteDisplay`.

本任务不给 read/list/grep/write/search_replace/task 挂 finished display。那些文件只把 `ToolRunResult { .. }` 换成 `ToolRunResult::new`，以便增加字段后能编译。

- [ ] **Step 1: Reconfirm the TUI baseline is untouched**

Run:

```bash
git diff --stat -- crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/wrap.rs
git diff --check
```

Expected: the three TUI files still have empty diffs.

- [ ] **Step 2: Write failing contract tests**

```rust
#[test]
fn bash_started_display_keeps_command_from_arguments() {
    let args = serde_json::json!({"command": "printf '$HOME'"});
    let display = started_display("bash", &args).expect("bash display");
    assert!(matches!(
        display,
        ToolDisplayData::Execute(ExecuteDisplay { command, task_id: None, .. })
            if command == "printf '$HOME'"
    ));
}

#[test]
fn unknown_tool_has_no_typed_started_display() {
    assert_eq!(started_display("future_tool", &serde_json::json!({})), None);
}

#[test]
fn clamp_display_text_cuts_on_utf8_boundary() {
    let text = "ééé";
    let clamped = clamp_display_text(text, 3);
    assert_eq!(clamped, "é");
    assert!(clamped.is_char_boundary(clamped.len()));
}

#[test]
fn malformed_started_args_return_none() {
    assert_eq!(started_display("bash", &serde_json::json!({})), None);
    assert_eq!(started_display("read_file", &serde_json::json!({"offset": 2})), None);
}
```

In `crates/nanobuild-tools/tests/bash.rs` add:

```rust
#[tokio::test]
async fn background_bash_finished_display_includes_task_id() {
    let (bridge, _tmp) = test_bridge().await;
    let out = bridge
        .call(
            test_ctx(&bridge),
            "bash",
            serde_json::json!({"command": "sleep 30", "background": true}),
            "call-bg",
        )
        .await;
    let ToolDisplayData::Execute(display) = out.display.expect("execute display") else {
        panic!("expected execute display");
    };
    let id = out
        .prompt_text
        .lines()
        .find_map(|line| line.strip_prefix("task_id: "))
        .expect("prompt still contains task_id");
    assert_eq!(display.command, "sleep 30");
    assert_eq!(display.task_id.as_deref(), Some(id));
    assert_eq!(out.prompt_text.contains("task_id:"), true);
    bridge.kill_all_background().await;
}
```

Adapt `test_bridge` / `test_ctx` to the helpers already used by `background_returns_task_id_without_waiting`. The assertion must read `out.display`, not parse display fields out of `summary`.

- [ ] **Step 3: Run the focused test and verify failure**

Run:

```bash
cargo test -p nanobuild-tools presentation::tests -- --nocapture
cargo test -p nanobuild-tools --test bash background_bash_finished_display_includes_task_id -- --nocapture
```

Expected: FAIL because `presentation`, `started_display`, and `ToolRunResult.display` do not exist.

- [ ] **Step 4: Add the display types and result builders**

Implement in-process, cloneable, non-serialized types in `presentation.rs`:

```rust
pub const MAX_DISPLAY_BYTES: usize = 16 * 1024;

pub fn clamp_display_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolDisplayData {
    Execute(ExecuteDisplay),
    Edit(EditDisplay),
    Read(ReadDisplay),
    Search(SearchDisplay),
    List(ListDisplay),
    Task(TaskDisplay),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecuteDisplay {
    pub command: String,
    pub task_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditKind { Create, Update, Delete }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub kind: DiffLineKind,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffLineKind { Context, Insert, Delete, Hunk }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffHunk {
    pub header: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditDisplay {
    pub path: String,
    pub kind: EditKind,
    pub hunks: Vec<DiffHunk>,
    pub additions: usize,
    pub deletions: usize,
    pub line_count: Option<usize>,
    pub preview: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadDisplay {
    pub path: String,
    pub start_line: usize,
    pub total_lines: usize,
    pub content: String,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchDisplay {
    pub pattern: String,
    pub scope: String,
    pub groups: Vec<SearchGroup>,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchGroup {
    pub path: String,
    pub lines: Vec<SearchLine>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchLine {
    pub line_number: usize,
    pub kind: SearchLineKind,
    pub text: String,
    pub matched_ranges: Vec<std::ops::Range<usize>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchLineKind { Match, Context }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListDisplay {
    pub root: String,
    pub rows: Vec<ListRow>,
    pub entry_count: usize,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListRow {
    File { path: String, depth: usize },
    Directory { path: String, depth: usize },
    Summary { depth: usize, text: String },
    Notice { text: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskDisplay {
    pub tasks: Vec<TaskItem>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskItem {
    pub id: String,
    pub status: ToolDisplayStatus,
    pub output: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolDisplayStatus {
    Running,
    Completed { exit_code: Option<i32> },
    Failed { exit_code: Option<i32> },
    Signaled { signal: i32 },
    Killed,
    AlreadyExited,
    NotFound,
}
```

`EditKind::Delete` exists for completeness; no current tool produces it.

Map `TaskStatus` later as:

- `Running` → `Running`
- `Exited(0)` → `Completed { exit_code: Some(0) }`
- `Exited(code)` where `code != 0` → `Failed { exit_code: Some(code) }`
- `Signaled(signal)` → `Signaled { signal }`
- `Killed` → `Killed`

Map `KillOutcome` later as `Killed` / `AlreadyExited` / `NotFound`.

Add `ToolRunResult.display: Option<ToolDisplayData>`. Implement `ToolRunResult::new(ok, prompt_text, summary)` with `display: None`, and `with_display(self, display) -> Self`. Replace every existing struct literal, including `permission_denied`, `dispatch.rs` invalid-args, `bridge.rs` missing-tool, and scripted tools in `tests/bash.rs` / `tests/bridge.rs`. Error paths stay display-free. `prompt_text` and `summary` remain byte-for-byte unchanged.

Export `presentation` items from `crates/nanobuild-tools/src/lib.rs`.

- [ ] **Step 5: Implement started metadata extraction and bash finished display**

```rust
pub fn started_display(name: &str, args: &serde_json::Value) -> Option<ToolDisplayData> {
    match name {
        "bash" => Some(ToolDisplayData::Execute(ExecuteDisplay {
            command: clamp_display_text(args.get("command")?.as_str()?, MAX_DISPLAY_BYTES),
            task_id: None,
        })),
        "read_file" => read_started(args),
        "list_dir" => list_started(args),
        "grep" => search_started(args),
        "write_file" => write_started(args),
        "search_replace" => replace_started(args),
        "get_task_output" | "kill_task" => task_started(name, args),
        _ => None,
    }
}
```

Exact JSON keys, never summary text: Bash `command`; Read `target_file`/`offset`/`limit`; List `target_directory`; Grep `pattern`/`path`/`glob`/`-B`/`-A`/`-C`/`-i`/`type`/`head_limit`/`multiline`; Write `path`/`content`; SearchReplace `file_path`/`old_string`/`new_string`/`replace_all`; TaskOutput `task_ids` with `task_id` alias and `timeout` with `timeout_ms` alias; KillTask `task_id`. Clamp text fields with `clamp_display_text`. Return `None` for malformed data rather than panic.

On bash success paths only, attach finished display. In `register_background` and the immediate-background success return, after the registry issues `id`:

```rust
ToolRunResult::new(true, background_prompt(&existing, &id), summary)
    .with_display(ToolDisplayData::Execute(ExecuteDisplay {
        command: clamp_display_text(&args.command, MAX_DISPLAY_BYTES),
        task_id: Some(id),
    }))
```

Foreground success may attach `ExecuteDisplay { command, task_id: None }` or leave `None` so Task 2 keeps the started display. Spawn/permission/timeout failure paths stay display-free. Do not parse `task_id` back out of `prompt_text` to build display.

- [ ] **Step 6: Run contract and crate tests**

Run:

```bash
cargo test -p nanobuild-tools presentation::tests
cargo test -p nanobuild-tools
```

Expected: PASS, including `tests/bash.rs` and `tests/bridge.rs`. Existing tool-result assertions remain unchanged because `prompt_text` and `summary` are unchanged.

- [ ] **Step 7: Commit the contract**

```bash
git add crates/nanobuild-tools/src/presentation.rs crates/nanobuild-tools/src/lib.rs crates/nanobuild-tools/src/tool.rs crates/nanobuild-tools/src/dispatch.rs crates/nanobuild-tools/src/bridge.rs crates/nanobuild-tools/src/implementations crates/nanobuild-tools/tests/bash.rs crates/nanobuild-tools/tests/bridge.rs
git diff --cached --check
git commit -m "feat(tools): add structured display contract"
```

### Task 2: Session Transport and Transcript Storage

**Files:**
- Modify: `crates/nanobuild-shell/src/session/events.rs`
- Modify: `crates/nanobuild-shell/src/session/tool_calls.rs`
- Modify: `crates/nanobuild-shell/tests/turn_loop.rs`
- Modify: `crates/nanobuild-shell/tests/agents_md_discovery.rs`
- Modify: `crates/nanobuild-shell/tests/cancel.rs`
- Modify: `crates/nanobuild/src/headless.rs`
- Modify: `crates/nanobuild/src/tui/app.rs`
- Modify: `crates/nanobuild/src/tui/render.rs`
- Modify: `crates/nanobuild/src/tui/scrollback.rs`
- Modify: `crates/nanobuild/src/tui/transcript.rs`
- Modify: `crates/nanobuild/src/tui/turn_status.rs`

**Interfaces:**
- Consumes: `started_display(&str, &Value) -> Option<ToolDisplayData>` and `ToolRunResult.display`.
- Produces: `SessionEvent::{ToolStarted,ToolFinished}.display` and `TranscriptEntry::Tool.display`.

`app.rs` / `render.rs` / `transcript.rs` / `scrollback.rs` 里有大量 `SessionEvent::ToolStarted { call_id, name, summary }` 与 `ToolFinished { ... }` 字面量。新增字段后这些全部要补 `display: None`，除非测试明确断言 typed data。已使用 `..` 的 match 不必改。rustc 会抓住遗漏的构造；不要只改 `tool_calls.rs`。

- [ ] **Step 1: Write failing event-transport tests**

In `turn_loop.rs`:

```rust
assert!(events.iter().any(|event| matches!(
    event,
    SessionEvent::ToolStarted {
        name,
        display: Some(ToolDisplayData::Execute(display)),
        ..
    } if name == "bash" && display.command == "printf hello" && display.task_id.is_none()
)));
```

Add a background-bash assertion that `ToolFinished.display` is `Some(ExecuteDisplay { task_id: Some(id), .. })` where `id` equals the `task_id:` line still present in `prompt_text`.

In transcript tests, apply started and finished events and assert the final `TranscriptEntry::Tool` retains the finished display while old `ConversationItem` reconstruction leaves `display: None`.

- [ ] **Step 2: Run tests and verify failure**

Run:

```bash
cargo test -p nanobuild-shell --test turn_loop structured_display
cargo test -p nanobuild --lib tui::transcript::tests::tool_display
```

Expected: FAIL because events and transcript entries have no display field.

- [ ] **Step 3: Thread display data through events**

```rust
ToolStarted {
    call_id: String,
    name: String,
    summary: String,
    display: Option<ToolDisplayData>,
},
ToolFinished {
    call_id: String,
    name: String,
    ok: bool,
    summary: String,
    preview: String,
    preview_truncated: bool,
    display: Option<ToolDisplayData>,
},
```

In `execute_prepared`, compute started display **before** moving `prepared.args` into `bridge.call`:

```rust
let started = nanobuild_tools::started_display(&name, &prepared.args);
let _ = ctx.events.send(SessionEvent::ToolStarted {
    call_id: call_id.clone(),
    name: name.clone(),
    summary: prepared.summary,
    display: started,
});
let result = ctx.bridge.call(tool_ctx, &prepared.call.name, prepared.args, &prepared.call.id).await;
```

After execution, move `result.display` into `ToolFinished`. Keep `result.prompt_text` for chat persistence. Display content is already bounded and does not count toward `ToolOutputDelta` backpressure.

Resolve the background pump id from display first:

```rust
fn pump_task_id(name: &str, result: &ToolRunResult, tasks: &TaskRegistry) -> Option<String> {
    if let Some(ToolDisplayData::Execute(display)) = &result.display {
        if let Some(id) = display.task_id.as_deref() {
            if tasks.snapshot(id).is_some() {
                return Some(id.to_string());
            }
        }
    }
    background_task_id(name, &result.prompt_text, tasks)
}
```

Keep the existing `prompt_text` parser only as fallback for display-free historical paths. New bash background results must populate `ExecuteDisplay.task_id`.

- [ ] **Step 4: Store and merge display data in transcript**

Add `display: Option<ToolDisplayData>` to `TranscriptEntry::Tool`. `tool_started` stores the started value. `finish_running` replaces it only when finished display is `Some`; otherwise keep the started value so foreground bash command metadata survives. `replace_items` sets `None`.

In `scrollback.rs`, `grouped_display_entry` must compile after the new field: the synthetic header snapshot uses `display: None`. Do **not** copy a concatenated summary into that snapshot as if it were typed display. Add `members: Vec<&'a TranscriptEntry>` to `DisplayEntry` now (ungrouped: one member, the entry itself; grouped: the original tool entries). Cache identity must include member ids and each member's `display` / output / `render_revision`, so later Read/List data cannot be dropped on the floor. Body rendering may still use the synthetic snapshot in this task; Task 3 starts passing members into the renderer.

- [ ] **Step 5: Run transport and transcript tests**

Run:

```bash
cargo test -p nanobuild-shell --test turn_loop
cargo test -p nanobuild --lib tui::transcript::tests
cargo test -p nanobuild --lib tui::
```

Expected: PASS, including bounded streaming, old conversation reconstruction, and existing TUI tests after every `SessionEvent` constructor gained `display: None`.

- [ ] **Step 6: Commit transport**

```bash
git add crates/nanobuild-shell/src/session/events.rs crates/nanobuild-shell/src/session/tool_calls.rs crates/nanobuild-shell/tests/turn_loop.rs crates/nanobuild-shell/tests/agents_md_discovery.rs crates/nanobuild-shell/tests/cancel.rs crates/nanobuild/src/headless.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/scrollback.rs crates/nanobuild/src/tui/transcript.rs crates/nanobuild/src/tui/turn_status.rs
git diff --cached --check
git commit -m "feat(tui): carry structured tool display data"
```

### Task 3: Shared Renderer Boundary, Wrap API, and Generic Fallback

**Files:**
- Create: `crates/nanobuild/src/tui/tool_display.rs`
- Create: `crates/nanobuild/src/tui/tool_renderers/mod.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`
- Modify: `crates/nanobuild/src/tui/render.rs`
- Modify: `crates/nanobuild/src/tui/scrollback.rs`
- Modify: `crates/nanobuild/src/tui/wrap.rs`
- Modify: `crates/nanobuild/src/tui/app.rs`
- Test: inline tests in `tool_display.rs`, `render.rs`, `wrap.rs`, and `scrollback.rs`

**Interfaces:**
- Consumes: `Option<&ToolDisplayData>`, grouped member entries, raw bounded output, `ToolStatus`, width and cwd.
- Produces: `ToolProfile`, `RenderToolMember`, `RenderToolContext`, `ToolLogicalLine`, `WrapOptions`, `wrap_spans_with_options`, and `render_tool_body(RenderToolContext) -> Vec<ToolLogicalLine>`.

- [ ] **Step 1: Write failing profile, wrap, fallback, and grouping tests**

```rust
#[test]
fn current_tool_names_have_explicit_profiles() {
    let cases = [
        ("bash", ToolProfile::Execute),
        ("search_replace", ToolProfile::Edit),
        ("write_file", ToolProfile::Edit),
        ("read_file", ToolProfile::Read),
        ("read_file_group", ToolProfile::Read),
        ("grep", ToolProfile::Search),
        ("list_dir", ToolProfile::List),
        ("list_dir_group", ToolProfile::List),
        ("get_task_output", ToolProfile::Task),
        ("kill_task", ToolProfile::Task),
    ];
    for (name, expected) in cases {
        assert_eq!(ToolProfile::for_name(name), expected);
    }
    assert_eq!(ToolProfile::for_name("future_tool"), ToolProfile::Generic);
}

#[test]
fn hanging_indent_applies_to_continuation_rows_only() {
    let spans = vec![MdSpan {
        text: "hello world".into(),
        style: SpanStyle::default(),
        source_range: Some(0..11),
    }];
    let rows = wrap_spans_with_options(
        &spans,
        WrapOptions {
            width: 5,
            hanging_indent: 2,
        },
    );
    let first: String = rows[0].spans.iter().map(|s| s.text.as_str()).collect();
    let second: String = rows[1].spans.iter().map(|s| s.text.as_str()).collect();
    assert_eq!(first, "hello");
    assert!(second.starts_with("  "), "{second:?}");
    assert!(second.contains("wo") || second.contains("wor"), "{second:?}");
}

#[test]
fn generic_tool_body_keeps_plain_role_and_source_range() {
    let lines = render_tool_body(RenderToolContext {
        name: "future_tool",
        display: None,
        members: &[],
        output: "hello",
        output_base_offset: 10,
        output_truncated: true,
        width: 80,
        cwd: None,
    });
    assert!(lines.iter().any(|line| {
        line.spans.iter().any(|span| {
            span.text.contains("hello")
                && span.style.role == SpanRole::Plain
                && span.source_range == Some(10..15)
        })
    }));
    assert!(lines.iter().any(|line| {
        line.auxiliary && line.spans.iter().any(|span| span.text.contains("output truncated"))
    }));
}

#[test]
fn grouped_read_display_entry_keeps_member_tools() {
    let first = tool_entry("read_file", "a.rs", "1|one");
    let second = tool_entry("read_file", "b.rs", "1|two");
    let entries = display_entries_for_test(&[first.clone(), second.clone()]);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].snapshot_name(), "read_file_group");
    assert_eq!(entries[0].member_names(), ["read_file", "read_file"]);
    assert!(entries[0].members_are_original_tools());
}
```

`tool_entry` / `display_entries_for_test` should wrap the existing transcript/scrollback test fixtures. The grouped test must fail if `grouped_display_entry` only exposes the synthetic snapshot and drops members.

Also add a render test that a bash body `Plain` span uses primary `FG` after mapping, while `$ ` remains `ToolPrompt` / DIM. Until Task 4 introduces `ToolAuxiliary`, truncation markers may still use `dim_style()`.

- [ ] **Step 2: Run tests and verify failure**

Run:

```bash
cargo test -p nanobuild --lib tui::tool_display::tests
cargo test -p nanobuild --lib tui::wrap::tests::hanging_indent
cargo test -p nanobuild --lib generic_tool
cargo test -p nanobuild --lib grouped_read_display_entry
```

Expected: FAIL because the module, wrap options, and member-preserving group entry do not exist.

- [ ] **Step 3: Add the renderer interface and wrap options**

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolProfile { Execute, Edit, Read, Search, List, Task, Generic }

pub struct RenderToolMember<'a> {
    pub name: &'a str,
    pub display: Option<&'a ToolDisplayData>,
    pub output: &'a str,
    pub output_base_offset: u64,
    pub output_truncated: bool,
}

pub struct RenderToolContext<'a> {
    pub name: &'a str,
    pub display: Option<&'a ToolDisplayData>,
    pub members: &'a [RenderToolMember<'a>],
    pub output: &'a str,
    pub output_base_offset: u64,
    pub output_truncated: bool,
    pub width: usize,
    pub cwd: Option<&'a Path>,
}

pub struct ToolLogicalLine {
    pub spans: Vec<MdSpan>,
    pub joiner: SelectionJoiner,
    pub auxiliary: bool,
    pub hanging_indent: usize,
}

pub struct WrapOptions {
    pub width: usize,
    pub hanging_indent: usize,
}
```

`ToolProfile::for_name` maps grouped synthetic names `read_file_group` and `list_dir_group` to Read/List. Dispatch unavailable specialized modules to Generic until their task lands.

`wrap_spans_with_joiners(spans, width)` becomes `wrap_spans_with_options(spans, WrapOptions { width, hanging_indent: 0 })`. Continuation rows reserve `hanging_indent` columns with a leading pad span (`source_range: None`). First row uses the full width. Keep the `9cf0150` no-orphan-extension behavior.

Keep `render_entry_painted_with_cwd(entry, width, cwd)` as a wrapper that passes a single member. Scrollback grouped cards call a members-aware entry point:

```rust
pub fn render_entry_painted_with_members(
    snapshot: &TranscriptEntry,
    members: &[TranscriptEntry],
    width: usize,
    cwd: Option<&Path>,
) -> Vec<PaintedLine>
```

- [ ] **Step 4: Refactor only the body path in `painted_tool`**

Keep header/frame behavior from `9cf0150`. Replace the `display_output` and `tool_output_spans` branch with `render_tool_body`, then apply one shared wrapping pass that honors each logical line's `hanging_indent`, then visible-line truncation, marker insertion and frame pass. Auxiliary logical lines use the existing marker/DIM styling.

Change `LineStyle::ToolOutput` mapping in `compose_style` from `TOOL_OUTPUT` to `FG`. `$ ` stays `SpanRole::ToolPrompt` → DIM. Truncation and `… +N lines` stay auxiliary. Do not restyle the rail.

Generic grouped cards may still render `snapshot.output` (current concatenated summaries) so Read/List visuals do not change until Task 8/9. The members slice must still be passed through.

- [ ] **Step 5: Make scrollback use the same painted output**

Keep drawing, height calculation and selection on one painted entry point. Include display-data changes in transcript `render_revision`. Cache identity is entry/member ids, render revision, width, and a renderer-style generation value covering theme and terminal color capability before either becomes runtime-configurable.

Add a test that renders the same entry at two widths and after replacing its display data, then asserts cached height/rows change with width and `render_revision` instead of returning stale content.

- [ ] **Step 6: Run focused regressions**

Run:

```bash
cargo test -p nanobuild --lib tui::tool_display::tests
cargo test -p nanobuild --lib tui::wrap::tests
cargo test -p nanobuild --lib tui::render::tests
cargo test -p nanobuild --lib tui::scrollback::tests
cargo test -p nanobuild --lib tui::app::tests
```

Expected: PASS; existing card spacing, path wrapping, collapse cleanup, no-orphan-extension and source anchors remain intact. Bash/generic body text uses primary FG.

- [ ] **Step 7: Commit the shared boundary**

```bash
git add crates/nanobuild/src/tui/tool_display.rs crates/nanobuild/src/tui/tool_renderers/mod.rs crates/nanobuild/src/tui/mod.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/scrollback.rs crates/nanobuild/src/tui/wrap.rs crates/nanobuild/src/tui/app.rs
git diff --cached --check
git commit -m "refactor(tui): add tool renderer dispatch"
```

### Task 4: Span Overrides and Syntax Highlighting

**Files:**
- Modify: root `Cargo.toml`
- Modify: `crates/nanobuild/Cargo.toml`
- Create: `crates/nanobuild/src/tui/syntax_highlight.rs`
- Modify: `crates/nanobuild/src/tui/markdown.rs`
- Modify: `crates/nanobuild/src/tui/app.rs`
- Modify: `crates/nanobuild/src/tui/render.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`

**Interfaces:**
- Produces: `TerminalColor`, expanded `SpanStyle` / `SpanRole`, `highlight_bash(&str)`, and `highlight_file_line(path, text)` returning spans whose concatenated text equals input.

- [ ] **Step 1: Add failing style and highlighter tests**

```rust
#[test]
fn bash_highlight_preserves_text_and_distinguishes_categories() {
    let source = "cd /tmp && printf '%s' \"$HOME\" --verbose";
    let spans = highlight_bash(source);
    assert_eq!(spans.iter().map(|s| s.text.as_str()).collect::<String>(), source);
    assert!(spans.iter().any(|s| s.style.fg.is_some() || !matches!(s.style.role, SpanRole::Plain)));
    assert!(spans.windows(2).any(|pair| pair[0].style != pair[1].style));
}

#[test]
fn ansi_dim_does_not_repaint_foreground_as_theme_gray() {
    let span = SpanStyle {
        role: SpanRole::Plain,
        fg: Some(TerminalColor::Indexed(1)),
        dim: true,
        ..SpanStyle::default()
    };
    let style = compose_style(LineStyle::ToolOutput, &span);
    assert_ne!(style.fg, Some(ratatui::style::Color::Rgb(0x6A, 0x6A, 0x6A)));
    assert!(style.add_modifier.contains(ratatui::style::Modifier::DIM));
}
```

Put `ansi_dim_does_not_repaint_foreground_as_theme_gray` in `app.rs` tests, where `compose_style` is visible. Assert the mapped style includes `Modifier::DIM` and keeps the red indexed/rgb foreground. Add a second mapping test there for RGB foreground/background plus bold, italic, underline and reverse, and a test that `SpanRole::ToolAuxiliary` maps to theme `DIM` without setting `span.dim`.

- [ ] **Step 2: Verify tests fail**

Run:

```bash
cargo test -p nanobuild --lib tui::syntax_highlight::tests
cargo test -p nanobuild --lib span_style
cargo test -p nanobuild --lib ansi_dim_does_not_repaint
```

Expected: FAIL because explicit colors, `ToolAuxiliary`, and highlighter functions are absent.

- [ ] **Step 3: Add dependencies and style fields**

Workspace dependencies:

```toml
syntect = { version = "5.3.0", default-features = false, features = ["default-syntaxes", "default-themes", "regex-fancy"] }
vte = "0.15.0"
```

Add both as workspace dependencies in `crates/nanobuild/Cargo.toml`.

Expand `SpanRole` with `ToolCommand`, `ToolArgument`, `ToolString`, `ToolVariable`, `ToolOperator`, `ToolMatch`, and `ToolAuxiliary`. Expand `SpanStyle` with optional foreground/background `TerminalColor`, `underline`, and `reverse`, preserving `Copy + Eq`.

`span.dim` becomes ANSI SGR dim → `Modifier::DIM`. It must **not** replace the foreground with theme `DIM`. Semantic auxiliary gray (`$ `, truncation, `… +N lines`, empty/waiting hints) uses `SpanRole::ToolAuxiliary` or `ToolPrompt`, never `span.dim`. Change `dim_style()` to:

```rust
fn dim_style() -> SpanStyle {
    SpanStyle {
        role: SpanRole::ToolAuxiliary,
        ..SpanStyle::default()
    }
}
```

In `compose_style`, apply semantic theme role first (including `ToolAuxiliary` → `DIM`, `ToolOutput` line → `FG`), then explicit `fg`/`bg`, then modifiers (`bold`/`italic`/`underline`/`reverse`/`dim`).

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalColor {
    Indexed(u8),
    Rgb(u8, u8, u8),
}
```

- [ ] **Step 4: Implement cached syntax highlighting**

Use `OnceLock<SyntaxSet>` and `OnceLock<ThemeSet>` for bundled assets. Select Bash with `find_syntax_by_extension("sh")` and files with `find_syntax_for_file` followed by extension/plain-text fallback. Map syntect string, variable and keyword/operator scopes to the corresponding semantic roles; overlay a shell-word pass that marks the command-position word as `ToolCommand`, leading-dash words as `ToolArgument`, and unquoted `~/`, `/`, `./`, `../` or slash-containing words as `ToolPath`. Quoted spans remain strings and variable expansions retain `ToolVariable`. Any missing grammar or parse error returns one plain span with unchanged text and source range.

- [ ] **Step 5: Run style and highlighter tests**

Run:

```bash
cargo test -p nanobuild --lib tui::syntax_highlight::tests
cargo test -p nanobuild --lib tui::app::tests
cargo test -p nanobuild --lib tui::render::tests
```

Expected: PASS; concatenated highlighted text exactly matches source; truncation markers stay theme gray; ANSI dim keeps its color.

- [ ] **Step 6: Commit syntax support**

```bash
git add Cargo.toml Cargo.lock crates/nanobuild/Cargo.toml crates/nanobuild/src/tui/syntax_highlight.rs crates/nanobuild/src/tui/markdown.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/mod.rs
git diff --cached --check
git commit -m "feat(tui): add syntax and span color support"
```

### Task 5: Bounded VTE Terminal Model

**Files:**
- Create: `crates/nanobuild/src/tui/terminal_output.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`
- Modify: `crates/nanobuild/src/tui/transcript.rs`
- Modify: `crates/nanobuild/src/tui/text_selection.rs`
- Test: inline tests in `terminal_output.rs`, `transcript.rs`, and `text_selection.rs`

**Interfaces:**
- Produces: `TerminalLimits`, `TerminalOutput::parse(raw, limits)`, `TerminalOutput::styled_lines()`, and `TerminalOutput::plain_text()`.

- [ ] **Step 1: Write failing VTE behavior tests**

```rust
#[derive(Clone, Copy)]
pub struct TerminalLimits {
    pub max_rows: usize,
    pub max_cols: usize,
    pub max_cells: usize,
}

impl TerminalLimits {
    pub fn test() -> Self {
        Self { max_rows: 32, max_cols: 80, max_cells: 256 }
    }
}

#[test]
fn carriage_return_keeps_only_final_visible_progress() {
    let parsed = TerminalOutput::parse("10%\r20%\n", TerminalLimits::test());
    assert_eq!(parsed.plain_text(), "20%\n");
}

#[test]
fn sgr_styles_do_not_enter_plain_text() {
    let parsed = TerminalOutput::parse("\x1b[31mred\x1b[0m", TerminalLimits::test());
    assert_eq!(parsed.plain_text(), "red");
    assert_eq!(
        parsed.styled_lines()[0][0].style.fg,
        Some(TerminalColor::Indexed(1))
    );
}

#[test]
fn erase_in_line_clears_to_end() {
    let parsed = TerminalOutput::parse("abcd\r\x1b[Kz", TerminalLimits::test());
    assert_eq!(parsed.plain_text().trim_end_matches('\n'), "z");
}

#[test]
fn osc_52_is_ignored_without_side_effects() {
    let parsed = TerminalOutput::parse("a\x1b]52;c;SECRET\x07b", TerminalLimits::test());
    assert_eq!(parsed.plain_text(), "ab");
    assert!(!parsed.plain_text().contains("SECRET"));
}

#[test]
fn cursor_clamps_to_limits() {
    let parsed = TerminalOutput::parse("\x1b[9999;9999H!", TerminalLimits::test());
    assert!(parsed.plain_text().contains('!'));
}

#[test]
fn incomplete_csi_does_not_panic() {
    let parsed = TerminalOutput::parse("ok\x1b[31", TerminalLimits::test());
    assert!(parsed.plain_text().contains("ok"));
}
```

Also add tests for backspace, 256-color (`\x1b[38;5;196m`), RGB (`\x1b[38;2;1;2;3m`), background, bold/italic/underline/reverse, and ANSI dim (`\x1b[2m`) using `span.dim` not `ToolAuxiliary`.

- [ ] **Step 2: Verify tests fail**

Run: `cargo test -p nanobuild --lib tui::terminal_output::tests`

Expected: FAIL because `TerminalOutput` does not exist.

- [ ] **Step 3: Implement the terminal grid and VTE performer**

Use production limits `max_rows = 4096`, `max_cols = 4096`, `max_cells = 1_048_576`. Each cell stores grapheme text and `SpanStyle`; cursor movement clamps to limits. Implement printable input, `\n`, `\r`, backspace, SGR, common CSI cursor moves and erase line/display. Ignore OSC payloads and unsupported commands without side effects.

- [ ] **Step 4: Preserve raw control data only for terminal profiles**

Select output mode from `ToolProfile::for_name`: Execute and Task retain ESC/CR required by VTE; other tools keep current safe cleaning. The byte cap remains 16 KiB and truncation remains UTF-8 safe. Parsing an incomplete leading escape after tail truncation must recover to subsequent visible text.

Change `append_capped_output` to take a `preserve_controls: bool` derived from the tool name. Do not convert `\r` to `\n` when preserving controls.

- [ ] **Step 5: Make selection consume final visible text**

Attach `source_range` to offsets in `TerminalOutput::plain_text()`, not raw ANSI byte positions. Tests must select `red` and `20%` from the rendered rows and assert copied text contains neither `\x1b` nor `10%`.

```rust
#[test]
fn copying_ansi_progress_uses_visible_text() {
    let copied = copy_tool_output("bash", "\x1b[31mred\x1b[0m\n10%\r20%\n");
    assert_eq!(copied.contains('\u{1b}'), false);
    assert!(copied.contains("red"));
    assert!(copied.contains("20%"));
    assert!(!copied.contains("10%"));
}
```

- [ ] **Step 6: Run VTE, transcript and selection tests**

Run:

```bash
cargo test -p nanobuild --lib tui::terminal_output::tests
cargo test -p nanobuild --lib tui::transcript::tests
cargo test -p nanobuild --lib tui::text_selection::tests
```

Expected: PASS with no panic on malformed or oversized cursor sequences.

- [ ] **Step 7: Commit the terminal model**

```bash
git add crates/nanobuild/src/tui/terminal_output.rs crates/nanobuild/src/tui/mod.rs crates/nanobuild/src/tui/transcript.rs crates/nanobuild/src/tui/text_selection.rs
git diff --cached --check
git commit -m "feat(tui): preserve and render terminal output"
```

### Task 6: Execute Renderer

**Files:**
- Create: `crates/nanobuild/src/tui/tool_renderers/execute.rs`
- Modify: `crates/nanobuild/src/tui/tool_renderers/mod.rs`
- Modify: `crates/nanobuild/src/tui/render.rs`
- Test: inline tests in `execute.rs` and `render.rs`

**Interfaces:**
- Consumes: `ExecuteDisplay`, raw output, Bash syntax highlighter, `TerminalOutput`, and `WrapOptions`.
- Produces: command logical lines with hanging indent 2, spacer, VTE body lines and auxiliary exit/truncation rows.

- [ ] **Step 1: Write failing Execute tests**

```rust
fn no_diff_semantic_role(line: &ToolLogicalLine) -> bool {
    line.spans.iter().all(|span| {
        !matches!(
            span.style.role,
            SpanRole::ToolDiffMeta | SpanRole::ToolDiffHunk | SpanRole::ToolDiffInsert | SpanRole::ToolDiffDelete
        )
    })
}

#[test]
fn execute_command_is_highlighted_and_prompt_is_auxiliary() {
    let lines = render_execute("printf '$HOME'", "ok\nexit: 0");
    assert!(lines[0].spans.iter().any(|s| s.style.role == SpanRole::ToolPrompt && s.text == "$ "));
    assert_eq!(lines[0].hanging_indent, 2);
    assert!(lines.iter().any(|line| {
        line.spans.iter().any(|span| span.text.contains("printf") && span.style.role == SpanRole::ToolCommand)
    }));
}

#[test]
fn plain_git_diff_is_not_semantically_colored() {
    assert!(render_execute("git diff", PLAIN_DIFF).iter().all(no_diff_semantic_role));
}

#[test]
fn ansi_git_diff_keeps_command_colors() {
    assert!(render_execute("git diff --color=always", ANSI_DIFF).iter().any(|line| {
        line.spans.iter().any(|span| span.style.fg == Some(TerminalColor::Indexed(2)))
    }));
}

#[test]
fn background_task_id_comes_from_display_not_summary() {
    let display = ExecuteDisplay {
        command: "sleep 30".into(),
        task_id: Some("b-123".into()),
    };
    let lines = render_execute_display(&display, "task_id: b-123\n");
    assert!(lines.iter().any(|line| {
        line.spans.iter().any(|span| span.text.contains("b-123"))
    }));
}
```

`PLAIN_DIFF` is a unified diff without ANSI. `ANSI_DIFF` includes `\x1b[32m` / `\x1b[31m`. Hide only the existing successful `exit: 0` auxiliary suffix.

- [ ] **Step 2: Verify tests fail**

Run: `cargo test -p nanobuild --lib tui::tool_renderers::execute::tests`

Expected: FAIL while the dispatch still uses Generic/current diff classification.

- [ ] **Step 3: Implement Execute rendering**

Render `$ ` separately with `ToolPrompt`, highlight only command text, set `hanging_indent: 2`, insert one framed blank line before non-empty output, parse output through VTE, and hide only the existing successful `exit: 0` auxiliary suffix. If `ExecuteDisplay.task_id` is `Some`, show it as an auxiliary row; do not parse `task_id:` out of summary. Remove `DiffState`, `classify_diff_line`, and all Bash-triggered `ToolDiff*` roles from `render.rs`.

- [ ] **Step 4: Run Execute and layout tests**

Run:

```bash
cargo test -p nanobuild --lib tui::tool_renderers::execute::tests
cargo test -p nanobuild --lib tui::render::tests
cargo test -p nanobuild --lib tui::scrollback::tests
```

Expected: PASS; ordinary diff remains primary/plain and explicit ANSI diff retains command colors. Existing tests that expected Bash `ToolDiff*` roles must be updated to expect Plain/VTE styles.

- [ ] **Step 5: Commit Execute rendering**

```bash
git add crates/nanobuild/src/tui/tool_renderers/execute.rs crates/nanobuild/src/tui/tool_renderers/mod.rs crates/nanobuild/src/tui/render.rs
git diff --cached --check
git commit -m "feat(tui): add execute tool renderer"
```

### Task 7: Edit Renderer and Edit Tool Data

**Files:**
- Modify: `crates/nanobuild-tools/src/implementations/search_replace.rs`
- Modify: `crates/nanobuild-tools/src/implementations/write_file.rs`
- Create: `crates/nanobuild/src/tui/tool_renderers/edit.rs`
- Modify: `crates/nanobuild/src/tui/tool_renderers/mod.rs`
- Modify: `crates/nanobuild/src/tui/theme.rs`
- Test: `crates/nanobuild-tools/tests/edit_tools.rs` and inline renderer tests

**Interfaces:**
- Consumes: `EditDisplay` containing typed hunks, counts, and optional preview.
- Produces: Edit header details and rows with old/new gutters, syntax foreground and insert/delete background.

`search_replace` 当前用 `TextDiff::from_lines(...).unified_diff().to_string()`，**没有** hunk 迭代。本任务必须改成 `grouped_ops` + `iter_changes` 同时生成 summary 用的 unified 文本（若 summary 仍需要）和 typed `DiffLine`。不要假设现成 iteration 可复用。

- [ ] **Step 1: Write failing tool-data tests**

```rust
#[tokio::test]
async fn search_replace_display_has_update_hunks() {
    let result = run_search_replace("file.rs", "old", "new").await;
    let ToolDisplayData::Edit(display) = result.display.expect("edit display") else {
        panic!("expected edit display");
    };
    assert_eq!(display.path, "file.rs");
    assert_eq!(display.kind, EditKind::Update);
    assert!(display.additions >= 1);
    assert!(display.deletions >= 1);
    assert!(display.hunks.iter().any(|hunk| {
        hunk.lines.iter().any(|line| line.kind == DiffLineKind::Delete)
            && hunk.lines.iter().any(|line| line.kind == DiffLineKind::Insert)
    }));
    assert_eq!(result.prompt_text, "updated file.rs");
}

#[tokio::test]
async fn write_file_create_has_preview_not_fake_diff() {
    let result = run_write_file("new.rs", "fn main() {}\n").await;
    let ToolDisplayData::Edit(display) = result.display.expect("edit display") else {
        panic!("expected edit display");
    };
    assert_eq!(display.kind, EditKind::Create);
    assert_eq!(display.line_count, Some(1));
    assert!(display.hunks.is_empty());
    assert_eq!(display.preview.as_deref(), Some("fn main() {}\n"));
    assert_eq!(result.prompt_text, "wrote 1 lines to new.rs");
}
```

Reuse helpers already in `edit_tools.rs`. `write_file` model text must remain `wrote N lines to path`.

- [ ] **Step 2: Verify tool tests fail**

Run: `cargo test -p nanobuild-tools --test edit_tools display`

Expected: FAIL because successful results have no Edit display.

- [ ] **Step 3: Build typed edit data inside the tools**

```rust
use similar::{ChangeTag, TextDiff};

fn structured_edit(old: &str, new: &str) -> (Vec<DiffHunk>, usize, usize) {
    let diff = TextDiff::from_lines(old, new);
    let mut additions = 0usize;
    let mut deletions = 0usize;
    let mut hunks = Vec::new();
    for group in diff.grouped_ops(3) {
        let Some(first) = group.first() else { continue };
        let last = group.last().unwrap_or(first);
        let header = format!(
            "@@ -{},{} +{},{} @@",
            first.old_range().start.saturating_add(1),
            group.iter().map(|op| op.old_range().len()).sum::<usize>(),
            first.new_range().start.saturating_add(1),
            group.iter().map(|op| op.new_range().len()).sum::<usize>(),
        );
        let _ = last;
        let mut lines = Vec::new();
        for op in &group {
            for change in diff.iter_changes(op) {
                let text = change.value().trim_end_matches('\n').to_string();
                let (kind, old_line, new_line) = match change.tag() {
                    ChangeTag::Equal => (
                        DiffLineKind::Context,
                        change.old_index().map(|i| i + 1),
                        change.new_index().map(|i| i + 1),
                    ),
                    ChangeTag::Delete => {
                        deletions += 1;
                        (DiffLineKind::Delete, change.old_index().map(|i| i + 1), None)
                    }
                    ChangeTag::Insert => {
                        additions += 1;
                        (DiffLineKind::Insert, None, change.new_index().map(|i| i + 1))
                    }
                };
                lines.push(DiffLine { old_line, new_line, kind, text });
            }
        }
        hunks.push(DiffHunk { header, lines });
    }
    (hunks, additions, deletions)
}
```

If `similar`'s `DiffOp` range helpers differ slightly, adapt names but keep one-pass production of typed lines. Cap hunk text with `clamp_display_text` / drop trailing hunks once `MAX_DISPLAY_BYTES` is reached; do not change `prompt_text`.

In `write_file`, record `let existed = std::fs::symlink_metadata(&path).is_ok()` after the write guard succeeds but before the atomic write. Use it only for Create/Update. Do not reread file content and do not synthesize hunks. Set `preview: Some(clamp_display_text(&args.content, MAX_DISPLAY_BYTES))` and `line_count: Some(n)`.

- [ ] **Step 4: Write failing renderer tests**

```rust
#[test]
fn edit_hunk_has_separate_old_and_new_gutters() {
    let lines = render_edit(&sample_update_display());
    assert!(lines.iter().any(|line| {
        line.spans.iter().any(|span| span.text.contains("1"))
            && line.hanging_indent > 0
    }));
    assert!(lines.iter().any(|line| {
        line.spans.iter().any(|span| {
            span.style.bg.is_some() && matches!(span.style.role, SpanRole::ToolDiffInsert | SpanRole::Plain)
        })
    }));
}

#[test]
fn write_file_without_hunks_shows_preview_not_diff_roles() {
    let display = EditDisplay {
        path: "new.rs".into(),
        kind: EditKind::Create,
        hunks: Vec::new(),
        additions: 0,
        deletions: 0,
        line_count: Some(1),
        preview: Some("fn main() {}".into()),
    };
    let lines = render_edit(&display);
    assert!(lines.iter().all(|line| {
        line.spans.iter().all(|span| {
            !matches!(
                span.style.role,
                SpanRole::ToolDiffMeta | SpanRole::ToolDiffHunk | SpanRole::ToolDiffInsert | SpanRole::ToolDiffDelete
            )
        })
    }));
    assert!(lines.iter().any(|line| line.spans.iter().any(|span| span.text.contains("fn main"))));
}

#[test]
fn bash_diff_never_uses_edit_renderer() {
    assert_eq!(ToolProfile::for_name("bash"), ToolProfile::Execute);
}
```

- [ ] **Step 5: Implement Edit renderer and theme mapping**

Render `+N/-M` in the header, hunk markers in `ToolAuxiliary`, context with primary foreground, and inserts/deletes with readable theme foreground/background (`DIFF_INSERT_BG` / `DIFF_DELETE_BG`). Continuation rows use `hanging_indent` equal to the combined gutter width and omit duplicate numbers. Separate non-contiguous hunks with `…`. `write_file` without hunks shows kind/path/line_count plus preview, never a fake diff.

- [ ] **Step 6: Run Edit tests**

Run:

```bash
cargo test -p nanobuild-tools --test edit_tools
cargo test -p nanobuild --lib tui::tool_renderers::edit::tests
```

Expected: PASS; write_file without before data shows summary/preview only and never a fake diff.

- [ ] **Step 7: Commit Edit rendering**

```bash
git add crates/nanobuild-tools/src/implementations/search_replace.rs crates/nanobuild-tools/src/implementations/write_file.rs crates/nanobuild-tools/tests/edit_tools.rs crates/nanobuild/src/tui/tool_renderers/edit.rs crates/nanobuild/src/tui/tool_renderers/mod.rs crates/nanobuild/src/tui/theme.rs
git diff --cached --check
git commit -m "feat(tui): add structured edit renderer"
```

### Task 8: Read Renderer and Read Tool Data

**Files:**
- Modify: `crates/nanobuild-tools/src/implementations/read_file.rs`
- Create: `crates/nanobuild/src/tui/tool_renderers/read.rs`
- Modify: `crates/nanobuild/src/tui/tool_renderers/mod.rs`
- Modify: `crates/nanobuild/src/tui/scrollback.rs`
- Modify: `crates/nanobuild/src/tui/wrap.rs`
- Test: inline tests in `read_file.rs`, `read.rs`, `scrollback.rs`, and `wrap.rs`

**Interfaces:**
- Consumes: per-member `ReadDisplay { path, start_line, total_lines, content }` from `RenderToolContext.members`.
- Produces: path/range header and absolute-numbered syntax-highlighted rows, with framed separators between grouped members.

- [ ] **Step 1: Write failing read-data, renderer, and grouping tests**

```rust
#[tokio::test]
async fn read_display_uses_absolute_range_and_raw_content() {
    let result = read_lines_2_3_of_three_line_rust_file().await;
    let ToolDisplayData::Read(display) = result.display.expect("read display") else {
        panic!("expected read display");
    };
    assert_eq!(display.start_line, 2);
    assert_eq!(display.total_lines, 3);
    assert!(!display.content.contains('|') || !display.content.starts_with("2|"));
    assert!(result.prompt_text.contains("2|"));
}

#[test]
fn read_continuation_row_keeps_gutter_width_without_repeating_number() {
    let lines = render_read_at_width(&sample_read_display(), 12);
    let first = &lines[0];
    let cont = &lines[1];
    assert!(first.spans.iter().any(|span| span.text.contains("2") && span.style.role == SpanRole::ToolNumber));
    assert_eq!(cont.hanging_indent, first.hanging_indent);
    assert!(!cont.spans.iter().any(|span| span.style.role == SpanRole::ToolNumber && span.text.contains("2")));
}

#[test]
fn grouped_read_renders_each_member_display_with_separator() {
    let lines = render_grouped_reads(&[sample_read("a.rs", 1, "fn a() {}"), sample_read("b.rs", 1, "fn b() {}")]);
    assert!(lines.iter().any(|line| line.spans.iter().any(|span| span.text.contains("a.rs"))));
    assert!(lines.iter().any(|line| line.spans.iter().any(|span| span.text.contains("b.rs"))));
    assert!(lines.iter().any(|line| line.auxiliary && line.spans.is_empty() || line_is_group_separator(line)));
}
```

- [ ] **Step 2: Verify tests fail**

Run:

```bash
cargo test -p nanobuild-tools --lib read_file_display
cargo test -p nanobuild --lib tui::tool_renderers::read::tests
cargo test -p nanobuild --lib grouped_read_renders
```

Expected: FAIL because Read display and member-aware renderer are absent.

- [ ] **Step 3: Emit bounded Read data**

After access guards and a successful read, reuse the already computed `start`, `end`, `total` and output slice to attach `ReadDisplay`. Keep the existing `N|text` `prompt_text` unchanged. `content` is the raw file slice without the model-only `N|` prefix, capped at `MAX_DISPLAY_BYTES` on a UTF-8 boundary.

- [ ] **Step 4: Implement Read rendering and grouped boundaries**

Use typed content, generate absolute gutter numbers, highlight code by path, and soft-wrap code with `hanging_indent` equal to gutter width. `read_file_group` must walk `ctx.members` and render each member's `ReadDisplay`; insert a framed separator between file/range groups. Never render the synthetic snapshot's concatenated summaries as code. A single expanded `read_file` still goes through the grouped snapshot today; keep that path working by treating one member as a normal read.

- [ ] **Step 5: Run Read and wrap regressions**

Run:

```bash
cargo test -p nanobuild-tools --lib read_file
cargo test -p nanobuild --lib tui::tool_renderers::read::tests
cargo test -p nanobuild --lib tui::wrap::tests
cargo test -p nanobuild --lib tui::scrollback::tests
```

Expected: PASS, including the pre-existing no-orphan-extension tests and grouped read selection/height.

- [ ] **Step 6: Commit Read rendering**

```bash
git add crates/nanobuild-tools/src/implementations/read_file.rs crates/nanobuild/src/tui/tool_renderers/read.rs crates/nanobuild/src/tui/tool_renderers/mod.rs crates/nanobuild/src/tui/scrollback.rs crates/nanobuild/src/tui/wrap.rs
git diff --cached --check
git commit -m "feat(tui): add structured read renderer"
```

### Task 9: Search and List Renderers

**Files:**
- Modify: `crates/nanobuild-tools/src/implementations/grep.rs`
- Modify: `crates/nanobuild-tools/src/implementations/list_dir.rs`
- Create: `crates/nanobuild/src/tui/tool_renderers/search.rs`
- Create: `crates/nanobuild/src/tui/tool_renderers/list.rs`
- Modify: `crates/nanobuild/src/tui/tool_renderers/mod.rs`
- Modify: `crates/nanobuild/src/tui/scrollback.rs`
- Test: `crates/nanobuild-tools/tests/readonly_tools.rs` and inline renderer tests

**Interfaces:**
- Consumes: structured Search groups/lines and `ListDisplay.rows` that mirror `budget_expand` visible rows.
- Produces: grouped match rows and the same tree/summary/notice layout the model already sees.

- [ ] **Step 1: Write failing structured-output tests**

```rust
#[tokio::test]
async fn grep_display_groups_files_and_computes_match_ranges() {
    let result = grep_two_files("needle").await;
    let ToolDisplayData::Search(display) = result.display.expect("search display") else {
        panic!("expected search display");
    };
    assert_eq!(display.groups.len(), 2);
    assert!(display.groups.iter().all(|group| !group.path.is_empty()));
    let match_line = display.groups.iter().flat_map(|g| &g.lines).find(|line| line.kind == SearchLineKind::Match).unwrap();
    assert!(match_line.line_number >= 1);
    assert!(!match_line.matched_ranges.is_empty());
    let span = &match_line.matched_ranges[0];
    assert_eq!(&match_line.text[span.clone()], "needle");
}

#[tokio::test]
async fn list_dir_display_rows_match_budget_expand_visible_output() {
    let result = list_nested_and_large_dir().await;
    let ToolDisplayData::List(display) = result.display.expect("list display") else {
        panic!("expected list display");
    };
    assert!(display.rows.iter().any(|row| matches!(row, ListRow::Directory { .. } | ListRow::File { .. })));
    assert_eq!(
        display.rows.iter().any(|row| matches!(row, ListRow::Summary { .. } | ListRow::Notice { .. })),
        display.truncated || result.prompt_text.contains("too large to list fully") || result.summary.contains("truncated")
    );
}
```

For the large-dir case, assert that a `Summary` or `Notice` row exists when `budget_expand` would have summarized, and that `rows` do **not** invent a fully expanded tree the prompt_text never showed.

- [ ] **Step 2: Verify tests fail**

Run: `cargo test -p nanobuild-tools --test readonly_tools structured_display`

Expected: FAIL because successful results do not expose Search/List data.

- [ ] **Step 3: Produce Search and List data at their formatting source**

Grep: keep `rg --color=never --heading --with-filename --line-number`. Parse **stdout records before** `format_content_output` adds the `Found N matching lines` header. Reuse the existing heading / `numbered_separator` (`:` match, `-` context) logic. Do not parse the completed `prompt_text`.

Compute `matched_ranges` in-process with the workspace `regex` crate on match lines only:

```rust
fn match_ranges(pattern: &str, text: &str, case_insensitive: bool, multiline: bool) -> Vec<std::ops::Range<usize>> {
    let mut builder = regex::RegexBuilder::new(pattern);
    builder.case_insensitive(case_insensitive);
    if multiline {
        builder.dot_matches_new_line(true);
    }
    let Ok(re) = builder.build() else {
        return Vec::new();
    };
    re.find_iter(text).map(|m| m.start()..m.end()).collect()
}
```

If the pattern is invalid or no span is found, leave `matched_ranges` empty; the renderer then skips match emphasis rather than coloring the whole line. Context lines always have empty ranges.

List: refactor `budget_expand` / `render_expanded` / `render_subtree` so the same walk that appends a text row also pushes a `ListRow`:

- expanded file → `ListRow::File { path, depth }`
- expanded directory → `ListRow::Directory { path, depth }`
- collapsed extension/count summary → `ListRow::Summary { depth, text }`
- `too large to list fully` / more-than-max-items notes → `ListRow::Notice { text }`

Do not build a second, fully expanded tree for display. `entry_count` stays the existing count; `truncated` is the existing truncation flag.

- [ ] **Step 4: Write failing renderer tests**

```rust
#[test]
fn search_emphasizes_only_matched_ranges() {
    let lines = render_search(&sample_search_display());
    assert!(lines.iter().any(|line| line.spans.iter().any(|span| span.style.role == SpanRole::ToolPath)));
    assert!(lines.iter().any(|line| line.spans.iter().any(|span| span.style.role == SpanRole::ToolNumber)));
    assert!(lines.iter().any(|line| {
        line.spans.iter().any(|span| span.style.role == SpanRole::ToolMatch && span.text == "needle")
    }));
    assert!(lines.iter().any(|line| {
        line.spans.iter().any(|span| span.text.contains("context") && span.style.role != SpanRole::ToolMatch)
    }));
}

#[test]
fn list_renderer_distinguishes_summary_and_file_rows() {
    let display = ListDisplay {
        root: "src".into(),
        rows: vec![
            ListRow::Directory { path: "tui/".into(), depth: 1 },
            ListRow::Summary { depth: 2, text: "12 files (rs, toml)".into() },
            ListRow::Notice { text: "too large to list fully".into() },
        ],
        entry_count: 12,
        truncated: true,
    };
    let lines = render_list(&display);
    assert!(lines.iter().any(|line| line.spans.iter().any(|span| span.text.contains("tui/"))));
    assert!(lines.iter().any(|line| {
        line.auxiliary && line.spans.iter().any(|span| span.text.contains("12 files"))
    }));
}
```

- [ ] **Step 5: Implement Search and List renderers**

Search renders one heading per file followed by numbered match/context rows. List renders the supplied `rows` in order, using depth for indent, directory/file roles for expanded rows, and `ToolAuxiliary` for summaries/notices. `list_dir_group` walks `ctx.members` and inserts a boundary per root, same member model as Read.

- [ ] **Step 6: Run Search/List tests**

Run:

```bash
cargo test -p nanobuild-tools --test readonly_tools
cargo test -p nanobuild --lib tui::tool_renderers::search::tests
cargo test -p nanobuild --lib tui::tool_renderers::list::tests
cargo test -p nanobuild --lib tui::scrollback::tests
```

Expected: PASS, including guarded-path and hidden-file behavior.

- [ ] **Step 7: Commit Search/List rendering**

```bash
git add crates/nanobuild-tools/src/implementations/grep.rs crates/nanobuild-tools/src/implementations/list_dir.rs crates/nanobuild-tools/tests/readonly_tools.rs crates/nanobuild/src/tui/tool_renderers/search.rs crates/nanobuild/src/tui/tool_renderers/list.rs crates/nanobuild/src/tui/tool_renderers/mod.rs crates/nanobuild/src/tui/scrollback.rs
git diff --cached --check
git commit -m "feat(tui): add search and list renderers"
```

### Task 10: Task Renderer and Final Integration

**Files:**
- Modify: `crates/nanobuild-tools/src/implementations/task_output.rs`
- Modify: `crates/nanobuild-tools/src/implementations/kill_task.rs`
- Modify: `crates/nanobuild-tools/src/tasks.rs`
- Create: `crates/nanobuild/src/tui/tool_renderers/task.rs`
- Modify: `crates/nanobuild/src/tui/tool_renderers/mod.rs`
- Modify: `crates/nanobuild/src/tui/render.rs`
- Modify: `crates/nanobuild/src/tui/scrollback.rs`
- Test: `crates/nanobuild-tools/tests/bash.rs` and TUI inline integration tests

**Interfaces:**
- Consumes: `TaskDisplay`, `ToolDisplayStatus` mapping from `TaskStatus`/`KillOutcome`, shared VTE parser and common card framework.
- Produces: single/multi-task sections, compact kill result and final complete tool-profile integration.

- [ ] **Step 1: Write failing Task data tests**

```rust
#[tokio::test]
async fn get_task_output_display_keeps_cr_progress_and_status() {
    let started = run_background("printf '10%%\\r20%%\\n'").await;
    let id = display_task_id(&started);
    let polled = get_task_output(&id).await;
    let ToolDisplayData::Task(display) = polled.display.expect("task display") else {
        panic!("expected task display");
    };
    assert_eq!(display.tasks.len(), 1);
    assert_eq!(display.tasks[0].id, id);
    assert!(display.tasks[0].output.contains('\r') || display.tasks[0].output.contains("20%"));
    assert!(matches!(
        display.tasks[0].status,
        ToolDisplayStatus::Running | ToolDisplayStatus::Completed { .. }
    ));
}

#[tokio::test]
async fn kill_task_display_maps_outcomes() {
    assert_eq!(kill_display_status("missing").await, ToolDisplayStatus::NotFound);
}
```

`kill_task` prompt text stays `killed\n...` / `already_exited\n...` / not-found message.

- [ ] **Step 2: Verify tests fail**

Run: `cargo test -p nanobuild-tools --test bash task_display`

Expected: FAIL because task results have no typed display.

- [ ] **Step 3: Build Task data from registry snapshots**

Expose `fn display_status(status: TaskStatus) -> ToolDisplayStatus` in `tasks.rs` using the mapping from Task 1. `get_task_output` maps each requested ID to `TaskItem` in request order; missing ids become `TaskItem { id, status: NotFound, output: not_found_message }`. `kill_task` maps `KillOutcome` directly. Bound each output and the aggregate display to `MAX_DISPLAY_BYTES`.

- [ ] **Step 4: Write and implement Task renderer tests**

```rust
#[test]
fn multi_task_sections_have_one_header_per_id() {
    let display = TaskDisplay {
        tasks: vec![
            TaskItem { id: "b-a".into(), status: ToolDisplayStatus::Running, output: "10%\r20%\n".into() },
            TaskItem { id: "b-b".into(), status: ToolDisplayStatus::Signaled { signal: 15 }, output: String::new() },
        ],
    };
    let lines = render_task(&display);
    assert!(lines.iter().any(|line| line.spans.iter().any(|span| span.text.contains("b-a"))));
    assert!(lines.iter().any(|line| line.spans.iter().any(|span| span.text.contains("b-b"))));
    assert!(lines.iter().any(|line| line.spans.iter().any(|span| span.text.contains("20%"))));
    assert!(!lines.iter().any(|line| line.spans.iter().any(|span| span.text.contains("10%"))));
}

#[test]
fn successful_kill_is_compact() {
    let display = TaskDisplay {
        tasks: vec![TaskItem {
            id: "b-1".into(),
            status: ToolDisplayStatus::Killed,
            output: String::new(),
        }],
    };
    let lines = render_task(&display);
    assert!(lines.iter().filter(|line| !line.auxiliary || !line.spans.is_empty()).count() <= 3);
}
```

Running/completed/failed/signaled/killed must remain distinguishable with text, not only color.

- [ ] **Step 5: Add the final renderer and remove compatibility-only classifiers**

Dispatch Task data to `task.rs`; use Generic only when old history has no typed display. Delete now-unused grep/list/result string classifiers from `render.rs` only after all typed renderers pass. Keep historical reconstruction fallback functions in `transcript.rs` where old `ConversationItem` data still requires them.

- [ ] **Step 6: Run focused integration checks**

Run:

```bash
cargo test -p nanobuild-tools --test bash
cargo test -p nanobuild --lib tui::
cargo test -p nanobuild-shell --test turn_loop
```

Expected: PASS for all 8 tool mappings, Generic fallback, collapse/expand, selection, copied text, cache height, grouped read/list members, and truncation.

- [ ] **Step 7: Run workspace verification**

Run exactly:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
git diff --check
git diff 9cf0150 --stat -- crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/wrap.rs
```

Expected: all commands exit 0. The three TUI files may have grown in later tasks, but wrap/path/no-orphan-extension and card-spacing regressions from `9cf0150` still pass. Unrelated dirty files remain unstaged.

- [ ] **Step 8: Commit final integration**

```bash
git add crates/nanobuild-tools/src/implementations/task_output.rs crates/nanobuild-tools/src/implementations/kill_task.rs crates/nanobuild-tools/src/tasks.rs crates/nanobuild-tools/tests/bash.rs crates/nanobuild/src/tui/tool_renderers/task.rs crates/nanobuild/src/tui/tool_renderers/mod.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/scrollback.rs
git diff --cached --check
git commit -m "feat(tui): complete structured tool rendering"
```

## Completion Evidence

Before declaring completion, capture:

```bash
git status --short
git log --oneline --decorate -12
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
git diff --check
```

The completion report must state the exact commits, that Task 0 did not create a commit, that `9cf0150` wrap/card regressions still pass, and any test that was skipped with its reason.
