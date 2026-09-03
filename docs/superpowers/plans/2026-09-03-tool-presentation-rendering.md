# nanobuild TUI Tool Presentation Rendering Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 为 nanobuild 当前 8 个工具建立结构化、可扩展的 TUI 展示层，并为 Bash/后台任务保留真实 ANSI 与终端进度行为。

**Architecture:** `nanobuild-tools` 产生独立于模型文本的 `ToolDisplayData`，`nanobuild-shell` 通过 `SessionEvent` 传递，`TranscriptModel` 保存并由分类 renderer 消费。公共卡片层统一边框、间距、换行、截断、选择与缓存；Execute、Edit、Read、Search、List、Task 和 Generic renderer 仅实现各自内容语义。

**Tech Stack:** Rust 2021、ratatui 0.29、crossterm 0.28、syntect 5.3.0、vte 0.15.0、unicode-segmentation、unicode-width、similar 2。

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
- 当前工作区已有 `crates/nanobuild/src/tui/app.rs`、`render.rs`、`wrap.rs` 未提交修改；执行前必须保存 `git diff --binary` 基线，后续不得回退这些修改，提交前逐文件核对 staged diff。
- 每个任务都先写失败测试，再做最小实现；每个任务结束只提交该任务列出的文件。

---

## File Structure

- Create `crates/nanobuild-tools/src/presentation.rs`: 工具展示数据、状态、diff/search/list/task 结构及容量上限。
- Modify `crates/nanobuild-tools/src/tool.rs`: `ToolRunResult` 增加可选展示数据和构造方法。
- Modify `crates/nanobuild-tools/src/implementations/*.rs`: 每个现有工具在成功/失败路径产生对应展示数据。
- Modify `crates/nanobuild-shell/src/session/events.rs`: started/finished 事件携带可选展示数据。
- Modify `crates/nanobuild-shell/src/session/tool_calls.rs`: 从调用参数建立 started 展示数据，并转发 finished 展示数据。
- Modify `crates/nanobuild/src/tui/transcript.rs`: `TranscriptEntry::Tool` 保存、合并和恢复展示数据。
- Create `crates/nanobuild/src/tui/tool_display.rs`: renderer profile 分派、公共逻辑行类型和 Generic 回退。
- Create `crates/nanobuild/src/tui/tool_renderers/{execute,edit,read,search,list,task}.rs`: 各工具的逻辑行生成器。
- Create `crates/nanobuild/src/tui/syntax_highlight.rs`: Bash 与文件语法高亮、缓存和纯文本回退。
- Create `crates/nanobuild/src/tui/terminal_output.rs`: 有界 VTE 终端模型、styled/plain 双输出。
- Modify `crates/nanobuild/src/tui/markdown.rs`: span 支持显式前景、背景和终端修饰。
- Modify `crates/nanobuild/src/tui/render.rs`: 接入公共框架与 renderer，删除 Bash 文本 diff 推断。
- Modify `crates/nanobuild/src/tui/app.rs`: 把扩展 span 样式映射到 ratatui。
- Modify `crates/nanobuild/src/tui/scrollback.rs`: 缓存 renderer 输出，并保证高度、选择和绘制同源。
- Modify `crates/nanobuild/src/tui/wrap.rs`: 仅补足带 gutter/多样式 span 的换行与选择回归，不回退已有路径换行修复。
- Modify root `Cargo.toml` and `crates/nanobuild/Cargo.toml`: 加入 syntect 5.3.0 与 vte 0.15.0。

### Task 0: Verify and Checkpoint Existing TUI Work

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs`
- Modify: `crates/nanobuild/src/tui/render.rs`
- Modify: `crates/nanobuild/src/tui/wrap.rs`

**Interfaces:**
- Consumes: 当前工作区已有的卡片间距、diff 边界、搜索行号和路径换行修复。
- Produces: 一个干净、已验证的实现基线，后续任务在此基础上演进。

- [ ] **Step 1: Capture and inspect the exact baseline diff**

```bash
git status --short
git diff --binary -- crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/wrap.rs > /tmp/nanobuild-tui-before-tool-presentation.patch
git diff --check
git diff --stat
```

Expected: only the three known TUI files are dirty; the patch is non-empty and `git diff --check` exits 0. If other files are dirty, leave them unstaged and list them in the execution checkpoint.

- [ ] **Step 2: Verify the existing behavior before checkpointing**

```bash
cargo fmt --all -- --check
cargo test -p nanobuild --lib tui::
```

Expected: both commands exit 0. If either fails, stop before committing and report the exact failing test as a pre-existing baseline issue.

- [ ] **Step 3: Commit only the verified baseline files**

```bash
git add crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/wrap.rs
git diff --cached --check
git diff --cached --stat
git commit -m "fix(tui): polish expanded tool cards"
```

Expected: the three files are clean after the commit; unrelated dirty/untracked files, if any, remain untouched.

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
- Produces: `ToolDisplayData`, `ToolDisplayStatus`, `ToolRunResult::new`, `ToolRunResult::with_display`, and `started_display(name, args)`.

- [ ] **Step 1: Confirm the checkpointed TUI baseline is clean**

Run:

```bash
git status --short
git diff --check
cargo test -p nanobuild --lib tui::
```

Expected: `git status --short` does not list the three TUI files, `git diff --check` passes, and existing TUI tests pass before new work begins.

- [ ] **Step 2: Write failing contract tests**

Add tests proving the display enum is bounded and started metadata does not parse summary strings:

```rust
#[test]
fn bash_started_display_keeps_command_from_arguments() {
    let args = serde_json::json!({"command": "printf '$HOME'"});
    let display = started_display("bash", &args).expect("bash display");
    assert!(matches!(
        display,
        ToolDisplayData::Execute(ExecuteDisplay { command, .. })
            if command == "printf '$HOME'"
    ));
}

#[test]
fn unknown_tool_has_no_typed_started_display() {
    assert_eq!(started_display("future_tool", &serde_json::json!({})), None);
}
```

- [ ] **Step 3: Run the focused test and verify failure**

Run: `cargo test -p nanobuild-tools presentation::tests -- --nocapture`

Expected: FAIL because `presentation` and `started_display` do not exist.

- [ ] **Step 4: Add the display types and result builders**

Implement serializable-independent, cloneable types in `presentation.rs`; keep them in-process and capped:

```rust
pub const MAX_DISPLAY_BYTES: usize = 16 * 1024;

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
    pub entries: Vec<ListEntry>,
    pub entry_count: usize,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListEntry {
    pub path: String,
    pub depth: usize,
    pub is_dir: bool,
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
    Killed,
    AlreadyExited,
    NotFound,
}
```

Add `ToolRunResult::new(ok, prompt_text, summary)` setting `display: None`, and `with_display(display)` setting `Some(display)`. Replace every existing struct literal, including scripted test tools in `tests/bash.rs` and `tests/bridge.rs`, with these builders so error paths remain display-free and model text remains byte-for-byte unchanged.

- [ ] **Step 5: Implement started metadata extraction**

Use known JSON argument keys, never summary text:

```rust
pub fn started_display(name: &str, args: &serde_json::Value) -> Option<ToolDisplayData> {
    match name {
        "bash" => Some(ToolDisplayData::Execute(ExecuteDisplay {
            command: args.get("command")?.as_str()?.to_owned(),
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

The helpers must use these exact input keys: Bash `command`; Read `target_file`/`offset`/`limit`; List `target_directory`; Grep `pattern`/`path`/`glob`/`-B`/`-A`/`-C`/`-i`/`type`/`head_limit`/`multiline`; Write `path`/`content`; SearchReplace `file_path`/`old_string`/`new_string`/`replace_all`; TaskOutput `task_ids` with `task_id` alias and `timeout` with `timeout_ms` alias; KillTask `task_id`. Clamp text fields to `MAX_DISPLAY_BYTES`, and return `None` for malformed data rather than panic.

- [ ] **Step 6: Run contract and crate tests**

Run:

```bash
cargo test -p nanobuild-tools presentation::tests
cargo test -p nanobuild-tools --lib
```

Expected: PASS; existing tool-result assertions remain unchanged because `prompt_text` and `summary` are unchanged.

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

- [ ] **Step 1: Write failing event-transport tests**

Add a scripted Bash call assertion in `turn_loop.rs` and a transcript replacement assertion:

```rust
assert!(events.iter().any(|event| matches!(
    event,
    SessionEvent::ToolStarted {
        name,
        display: Some(ToolDisplayData::Execute(display)),
        ..
    } if name == "bash" && display.command == "printf hello"
)));
```

In transcript tests, apply started and finished events and assert the final `TranscriptEntry::Tool` retains the finished display while old `ConversationItem` reconstruction leaves `display: None`.

- [ ] **Step 2: Run tests and verify failure**

Run:

```bash
cargo test -p nanobuild-shell --test turn_loop structured_display
cargo test -p nanobuild --lib tui::transcript::tests::tool_display
```

Expected: FAIL because events and transcript entries have no display field.

- [ ] **Step 3: Thread display data through events**

Add fields without removing compatibility fields:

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

Update every event constructor in the listed files with `display: None` unless that test explicitly verifies typed data. Pattern matches should use `..` when they do not inspect presentation data.

In `execute_prepared`, compute started display before consuming `prepared.args`; after execution move `result.display` into `ToolFinished` while keeping `result.prompt_text` for chat persistence. Ensure display content is already bounded and does not count as streaming backpressure cost.

- [ ] **Step 4: Store and merge display data in transcript**

Add `display: Option<ToolDisplayData>` to `TranscriptEntry::Tool`. `tool_started` stores the started value; `finish_running` replaces it only when finished display is `Some`. `replace_items` sets `None`, retaining the current summary/output compatibility reconstruction.

- [ ] **Step 5: Run transport and transcript tests**

Run:

```bash
cargo test -p nanobuild-shell --test turn_loop
cargo test -p nanobuild --lib tui::transcript::tests
```

Expected: PASS, including bounded streaming and old conversation reconstruction tests.

- [ ] **Step 6: Commit transport**

```bash
git add crates/nanobuild-shell/src/session/events.rs crates/nanobuild-shell/src/session/tool_calls.rs crates/nanobuild-shell/tests/turn_loop.rs crates/nanobuild-shell/tests/agents_md_discovery.rs crates/nanobuild-shell/tests/cancel.rs crates/nanobuild/src/headless.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/scrollback.rs crates/nanobuild/src/tui/transcript.rs crates/nanobuild/src/tui/turn_status.rs
git diff --cached --check
git commit -m "feat(tui): carry structured tool display data"
```

### Task 3: Shared Renderer Boundary and Generic Fallback

**Files:**
- Create: `crates/nanobuild/src/tui/tool_display.rs`
- Create: `crates/nanobuild/src/tui/tool_renderers/mod.rs`
- Modify: `crates/nanobuild/src/tui/mod.rs`
- Modify: `crates/nanobuild/src/tui/render.rs`
- Modify: `crates/nanobuild/src/tui/scrollback.rs`
- Test: inline tests in `tool_display.rs` and `render.rs`

**Interfaces:**
- Consumes: `Option<&ToolDisplayData>`, raw bounded output, `ToolStatus`, width and cwd.
- Produces: `ToolProfile`, `ToolLogicalLine`, and `render_tool_body(RenderToolContext) -> Vec<ToolLogicalLine>`.

- [ ] **Step 1: Write failing profile and fallback tests**

```rust
#[test]
fn current_tool_names_have_explicit_profiles() {
    let cases = [
        ("bash", ToolProfile::Execute),
        ("search_replace", ToolProfile::Edit),
        ("write_file", ToolProfile::Edit),
        ("read_file", ToolProfile::Read),
        ("grep", ToolProfile::Search),
        ("list_dir", ToolProfile::List),
        ("get_task_output", ToolProfile::Task),
        ("kill_task", ToolProfile::Task),
    ];
    for (name, expected) in cases {
        assert_eq!(ToolProfile::for_name(name), expected);
    }
    assert_eq!(ToolProfile::for_name("future_tool"), ToolProfile::Generic);
}
```

Add a render test asserting unknown-tool body text uses `SpanRole::Plain`, preserves its source range, and receives the shared rail and truncation marker.

- [ ] **Step 2: Run tests and verify failure**

Run:

```bash
cargo test -p nanobuild --lib tui::tool_display::tests
cargo test -p nanobuild --lib generic_tool
```

Expected: FAIL because the module and dispatch types do not exist.

- [ ] **Step 3: Add the renderer interface**

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolProfile { Execute, Edit, Read, Search, List, Task, Generic }

pub struct RenderToolContext<'a> {
    pub name: &'a str,
    pub display: Option<&'a ToolDisplayData>,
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
}
```

Implement `ToolProfile::for_name`; map grouped synthetic names `read_file_group` and `list_dir_group` to Read/List. Dispatch unavailable specialized modules to the Generic implementation until their task lands.

- [ ] **Step 4: Refactor only the body path in `painted_tool`**

Keep current header/frame behavior and the user's uncommitted spacing/wrapping fixes. Replace the `display_output` and `tool_output_spans` branch with `render_tool_body`, then apply one shared wrapping, visible-line truncation, marker insertion and frame pass.

- [ ] **Step 5: Make scrollback use the same painted output**

Keep `render_entry_painted_with_cwd` as the single entry point for drawing, height calculation and selection. Include display-data changes in transcript `render_revision`; do not add a second height-only renderer. Keep cache identity keyed by entry/render revision and width; add a renderer-style generation value covering theme and terminal color capability before either becomes runtime-configurable.

Add a test that renders the same entry at two widths and after replacing its display data, then asserts cached height/rows change with width and `render_revision` instead of returning stale content.

- [ ] **Step 6: Run focused regressions**

Run:

```bash
cargo test -p nanobuild --lib tui::tool_display::tests
cargo test -p nanobuild --lib tui::render::tests
cargo test -p nanobuild --lib tui::scrollback::tests
```

Expected: PASS; existing card spacing, path wrapping, collapse cleanup and source anchors remain intact.

- [ ] **Step 7: Commit the shared boundary**

Before staging, compare behavior with the checkpoint commit and verify its regression tests still pass, then commit:

```bash
git add crates/nanobuild/src/tui/tool_display.rs crates/nanobuild/src/tui/tool_renderers/mod.rs crates/nanobuild/src/tui/mod.rs crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/scrollback.rs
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
- Modify: `crates/nanobuild/src/tui/mod.rs`

**Interfaces:**
- Produces: `TerminalColor`, expanded `SpanStyle`, `highlight_bash(&str)`, and `highlight_file_line(path, text)` returning spans whose concatenated text equals input.

- [ ] **Step 1: Add failing style and highlighter tests**

Test command categories using representative input:

```rust
#[test]
fn bash_highlight_preserves_text_and_distinguishes_categories() {
    let source = "cd /tmp && printf '%s' \"$HOME\" --verbose";
    let spans = highlight_bash(source);
    assert_eq!(spans.iter().map(|s| s.text.as_str()).collect::<String>(), source);
    assert!(spans.iter().any(|s| s.style.fg.is_some()));
    assert!(spans.windows(2).any(|pair| pair[0].style != pair[1].style));
}
```

Add a Ratatui mapping test for RGB foreground/background plus bold, dim, italic, underline and reverse.

- [ ] **Step 2: Verify tests fail**

Run:

```bash
cargo test -p nanobuild --lib tui::syntax_highlight::tests
cargo test -p nanobuild --lib span_style
```

Expected: FAIL because explicit colors and highlighter functions are absent.

- [ ] **Step 3: Add dependencies and style fields**

Add workspace dependencies:

```toml
syntect = { version = "5.3.0", default-features = false, features = ["default-syntaxes", "default-themes", "regex-fancy"] }
vte = "0.15.0"
```

Add both as workspace dependencies to `crates/nanobuild/Cargo.toml`. Expand `SpanRole` with `ToolCommand`, `ToolArgument`, `ToolString`, `ToolVariable`, `ToolOperator`, and `ToolMatch`; expand `SpanStyle` with optional foreground/background `TerminalColor`, `underline`, and `reverse`, preserving `Copy + Eq`. In `app.rs`, apply semantic theme role first, then explicit overrides and modifiers.

- [ ] **Step 4: Implement cached syntax highlighting**

Use `OnceLock<SyntaxSet>` and `OnceLock<ThemeSet>` for bundled assets. Select Bash with `find_syntax_by_extension("sh")` and files with `find_syntax_for_file` followed by extension/plain-text fallback. Map syntect string, variable and keyword/operator scopes to the corresponding semantic roles; overlay a shell-word pass that marks the command-position word as `ToolCommand`, leading-dash words as `ToolArgument`, and unquoted `~/`, `/`, `./`, `../` or slash-containing words as `ToolPath`. Quoted spans remain strings and variable expansions retain `ToolVariable`. Any missing grammar or parse error returns one plain span with unchanged text and source range.

- [ ] **Step 5: Run style and highlighter tests**

Run:

```bash
cargo test -p nanobuild --lib tui::syntax_highlight::tests
cargo test -p nanobuild --lib tui::app::tests
```

Expected: PASS; concatenated highlighted text exactly matches source.

- [ ] **Step 6: Commit syntax support**

```bash
git add Cargo.toml Cargo.lock crates/nanobuild/Cargo.toml crates/nanobuild/src/tui/syntax_highlight.rs crates/nanobuild/src/tui/markdown.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/mod.rs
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
- Produces: `TerminalOutput::parse(raw, limits)`, `TerminalOutput::styled_lines()`, and `TerminalOutput::plain_text()`.

- [ ] **Step 1: Write failing VTE behavior tests**

```rust
#[test]
fn carriage_return_keeps_only_final_visible_progress() {
    let parsed = TerminalOutput::parse("10%\r20%\n", Limits::test());
    assert_eq!(parsed.plain_text(), "20%\n");
}

#[test]
fn sgr_styles_do_not_enter_plain_text() {
    let parsed = TerminalOutput::parse("\x1b[31mred\x1b[0m", Limits::test());
    assert_eq!(parsed.plain_text(), "red");
    assert_eq!(parsed.styled_lines()[0][0].style.fg, Some(TerminalColor::Indexed(1)));
}
```

Also test erase-in-line, backspace, cursor clamping, incomplete CSI, 256 color, RGB, background, bold/dim/italic/underline/reverse and OSC 52 being ignored.

- [ ] **Step 2: Verify tests fail**

Run: `cargo test -p nanobuild --lib tui::terminal_output::tests`

Expected: FAIL because `TerminalOutput` does not exist.

- [ ] **Step 3: Implement the terminal grid and VTE performer**

Use fixed limits such as `max_rows = 4096`, `max_cols = 4096`, and `max_cells = 1_048_576`. Each cell stores grapheme text and `SpanStyle`; cursor movement clamps to limits. Implement printable input, `\n`, `\r`, backspace, SGR, common CSI cursor moves and erase line/display. Ignore OSC payloads and unsupported commands without side effects.

- [ ] **Step 4: Preserve raw control data only for terminal profiles**

Extend transcript output storage with an output mode selected from `ToolProfile`: Execute and Task retain ESC/CR required by VTE; other tools keep current safe cleaning. The byte cap remains 16 KiB and truncation remains UTF-8 safe. Parsing an incomplete leading escape after tail truncation must recover to subsequent visible text.

- [ ] **Step 5: Make selection consume final visible text**

Attach source ranges to VTE-visible text, not raw ANSI byte positions. Tests must select `red` and `20%` from the rendered rows and assert copied text contains neither `\x1b` nor `10%`.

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
- Consumes: `ExecuteDisplay`, raw output, Bash syntax highlighter and `TerminalOutput`.
- Produces: command logical lines, spacer, VTE body lines and auxiliary exit/truncation rows.

- [ ] **Step 1: Write failing Execute tests**

Assert `$` is auxiliary, command tokens are styled, command wrap uses hanging indentation, and normal output uses primary foreground. Add two diff cases:

```rust
assert!(render_bash("git diff", PLAIN_DIFF).iter().all(no_diff_semantic_role));
assert!(render_bash("git diff --color=always", ANSI_DIFF).iter().any(has_green_override));
```

- [ ] **Step 2: Verify tests fail**

Run: `cargo test -p nanobuild --lib tui::tool_renderers::execute::tests`

Expected: FAIL while the dispatch still uses Generic/current diff classification.

- [ ] **Step 3: Implement Execute rendering**

Render `$ ` separately with the auxiliary role, highlight only command text, insert one framed blank line before non-empty output, parse output through VTE, and hide only the existing successful `exit: 0` auxiliary suffix. Remove `DiffState`, `classify_diff_line`, and all Bash-triggered `ToolDiff*` roles from `render.rs`.

- [ ] **Step 4: Run Execute and layout tests**

Run:

```bash
cargo test -p nanobuild --lib tui::tool_renderers::execute::tests
cargo test -p nanobuild --lib tui::render::tests
cargo test -p nanobuild --lib tui::scrollback::tests
```

Expected: PASS; ordinary diff remains primary/plain and explicit ANSI diff retains command colors.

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
- Consumes: `EditDisplay` containing typed hunks and counts.
- Produces: Edit header details and rows with old/new gutters, syntax foreground and insert/delete background.

- [ ] **Step 1: Write failing tool-data tests**

For `search_replace`, assert the result includes `EditKind::Update`, correct path, exact addition/deletion counts and at least one delete/insert line. For `write_file`, assert a new path produces `EditKind::Create` and line count, while its model-visible text remains `wrote N lines to path`.

- [ ] **Step 2: Verify tool tests fail**

Run: `cargo test -p nanobuild-tools --test edit_tools display`

Expected: FAIL because successful results have no Edit display.

- [ ] **Step 3: Build typed edit data inside the tools**

Refactor the existing `similar::TextDiff` iteration in `search_replace` to produce both its existing summary and typed `DiffLine` values in one pass. In `write_file`, record `let existed = std::fs::symlink_metadata(&path).is_ok()` after the write guard succeeds but before the atomic write, then use it only for the Create/Update display label and emit line count. Do not reread file content and do not synthesize hunk data without a before image; a concurrent filesystem race may affect this cosmetic label but not write safety or result semantics.

- [ ] **Step 4: Write failing renderer tests**

Assert a hunk renders old/new line numbers in separate gutter spans, code text receives syntax color, inserts/deletes receive their semantic background, and a Bash diff never reaches this renderer.

- [ ] **Step 5: Implement Edit renderer and theme mapping**

Render `+N/-M` in the header, hunk markers in an auxiliary accent, context with primary foreground, and inserts/deletes with readable theme foreground/background. Continuation rows reserve the gutter width but omit duplicate numbers. Separate non-contiguous hunks with `…`.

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
- Modify: `crates/nanobuild/src/tui/wrap.rs`
- Test: inline tests in `read_file.rs`, `read.rs`, and `wrap.rs`

**Interfaces:**
- Consumes: `ReadDisplay { path, start_line, total_lines, content }`.
- Produces: path/range header and absolute-numbered syntax-highlighted rows.

- [ ] **Step 1: Write failing read-data and renderer tests**

Use a three-line temporary Rust file, request lines 2-3, and assert display start line is 2, total is 3, and content is unchanged. Render at narrow width and assert the first visual row shows line 2 while continuation rows have an empty aligned gutter.

- [ ] **Step 2: Verify tests fail**

Run:

```bash
cargo test -p nanobuild-tools --lib read_file_display
cargo test -p nanobuild --lib tui::tool_renderers::read::tests
```

Expected: FAIL because Read display and renderer are absent.

- [ ] **Step 3: Emit bounded Read data**

After access guards and a successful read, reuse the already computed `start`, `end`, `total` and output slice to attach `ReadDisplay`. Keep the existing `N|text` `prompt_text` unchanged and cap display content at `MAX_DISPLAY_BYTES` on a UTF-8 boundary.

- [ ] **Step 4: Implement Read rendering and grouped boundaries**

Strip the model-only `N|` prefix by using typed content, generate absolute gutter numbers, highlight code by path, and soft-wrap code within the remaining width. Preserve existing `read_file_group` grouping but insert a clear framed separator between file/range groups.

- [ ] **Step 5: Run Read and wrap regressions**

Run:

```bash
cargo test -p nanobuild-tools --lib read_file
cargo test -p nanobuild --lib tui::tool_renderers::read::tests
cargo test -p nanobuild --lib tui::wrap::tests
```

Expected: PASS, including the pre-existing no-orphan-extension tests.

- [ ] **Step 6: Commit Read rendering**

```bash
git add crates/nanobuild-tools/src/implementations/read_file.rs crates/nanobuild/src/tui/tool_renderers/read.rs crates/nanobuild/src/tui/tool_renderers/mod.rs crates/nanobuild/src/tui/wrap.rs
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
- Test: `crates/nanobuild-tools/tests/readonly_tools.rs` and inline renderer tests

**Interfaces:**
- Consumes: structured Search groups/lines and List entries.
- Produces: grouped match rows and stable directory trees.

- [ ] **Step 1: Write failing structured-output tests**

For grep, create two matching files and assert two `SearchGroup` values with path, absolute line number, match/context kind and matched byte ranges. For list_dir, create a nested directory and assert entries carry relative path, depth and `is_dir`, plus exact truncated state.

- [ ] **Step 2: Verify tests fail**

Run: `cargo test -p nanobuild-tools --test readonly_tools structured_display`

Expected: FAIL because successful results do not expose Search/List data.

- [ ] **Step 3: Produce Search and List data at their formatting source**

Refactor grep's existing match formatting so the same match records feed both `prompt_text` and `SearchDisplay`; continue invoking `rg --color=never`. Refactor list traversal to append `ListEntry` when it appends the corresponding text row. Do not parse the completed output string afterward.

- [ ] **Step 4: Write failing renderer tests**

Assert file headings use `ToolPath`, line numbers use `ToolNumber`, only matched ranges receive match emphasis, context remains readable, directories/files differ, indentation depth is stable, and empty/truncated states are auxiliary.

- [ ] **Step 5: Implement Search and List renderers**

Search renders one heading per file followed by numbered match/context rows. List renders tree connectors from depth, distinguishes directory/file roles, and displays count/truncation details. `list_dir_group` inserts a boundary per root.

- [ ] **Step 6: Run Search/List tests**

Run:

```bash
cargo test -p nanobuild-tools --test readonly_tools
cargo test -p nanobuild --lib tui::tool_renderers::search::tests
cargo test -p nanobuild --lib tui::tool_renderers::list::tests
```

Expected: PASS, including guarded-path and hidden-file behavior.

- [ ] **Step 7: Commit Search/List rendering**

```bash
git add crates/nanobuild-tools/src/implementations/grep.rs crates/nanobuild-tools/src/implementations/list_dir.rs crates/nanobuild-tools/tests/readonly_tools.rs crates/nanobuild/src/tui/tool_renderers/search.rs crates/nanobuild/src/tui/tool_renderers/list.rs crates/nanobuild/src/tui/tool_renderers/mod.rs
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
- Consumes: `TaskDisplay`, shared VTE parser and common card framework.
- Produces: single/multi-task sections, compact kill result and final complete tool-profile integration.

- [ ] **Step 1: Write failing Task data tests**

Run a background command that emits `10%\r20%`, poll it, and assert `TaskDisplay` includes task ID, running/completed state, exit information when available and raw terminal output. Assert `kill_task` produces Killed/AlreadyExited/NotFound typed status without changing its prompt text.

- [ ] **Step 2: Verify tests fail**

Run: `cargo test -p nanobuild-tools --test bash task_display`

Expected: FAIL because task results have no typed display.

- [ ] **Step 3: Build Task data from registry snapshots**

Expose a presentation-safe snapshot conversion in `tasks.rs`. `get_task_output` maps each requested ID to `TaskItem`; multi-ID calls retain request order. `kill_task` maps `KillOutcome` directly to the typed status. Bound each output and the aggregate display to `MAX_DISPLAY_BYTES`.

- [ ] **Step 4: Write and implement Task renderer tests**

Assert multi-task sections have one header per ID, running/completed/failed/killed remain distinguishable without relying only on color, task output uses VTE so only `20%` remains, and a successful kill uses one compact result row unless diagnostic text exists.

- [ ] **Step 5: Add the final renderer and remove compatibility-only classifiers**

Dispatch Task data to `task.rs`; use Generic only when old history has no typed display. Delete now-unused grep/list/result string classifiers from `render.rs` only after all typed renderers pass. Keep historical reconstruction fallback functions in `transcript.rs` where old `ConversationItem` data still requires them.

- [ ] **Step 6: Run focused integration checks**

Run:

```bash
cargo test -p nanobuild-tools --test bash
cargo test -p nanobuild --lib tui::
cargo test -p nanobuild-shell --test turn_loop
```

Expected: PASS for all 8 tool mappings, Generic fallback, collapse/expand, selection, copied text, cache height and truncation.

- [ ] **Step 7: Run workspace verification**

Run exactly:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
git diff --check
```

Expected: all commands exit 0. Then compare the final versions of `app.rs`, `render.rs`, and `wrap.rs` against `/tmp/nanobuild-tui-before-tool-presentation.patch` and confirm every pre-existing behavior remains represented by code and passing regression tests.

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

The completion report must state the exact commits, whether the three original dirty TUI files remain dirty or were incorporated with explicit verification, and any test that was skipped with its reason.
