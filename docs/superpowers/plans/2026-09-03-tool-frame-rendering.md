# Tool Frame Rendering Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让展开的 Nanobuild 工具块具有连续轨道和按工具类型划分的可读、可复制渲染。

**Architecture:** 在现有 `PaintedLine` 上增加纯渲染元数据，`render.rs` 负责将工具文本拆成语义行，`app.rs` 负责绘制轨道、背景和状态色。保留 `TranscriptEntry::Tool` 的数据形状与 `ScrollbackCache` 的选择/锚点逻辑。

**Tech Stack:** Rust、Ratatui、现有 `PaintedLine`/`SpanStyle`、Cargo 单元与 headless 测试。

**Spec:** `docs/superpowers/specs/2026-09-03-tool-frame-rendering-design.md`

## Global Constraints

- 成功标题不得显示绿色 `ok`；失败保留红色 `failed`，运行保留蓝色动画。
- 轨道、装饰空行与行背景不得进入复制文本或 source range。
- 不修改工具执行、会话事件、权限/选择卡片和 `TranscriptEntry::Tool` 的持久化结构。
- 所有新增行为先用真实渲染测试写成失败用例，再实现最小代码。

---

### Task 1: 工具行元数据与连续轨道

**Files:**
- Modify: `crates/nanobuild/src/tui/render.rs`
- Modify: `crates/nanobuild/src/tui/app.rs`
- Modify: `crates/nanobuild/src/tui/theme.rs`

**Interfaces:**
- Produces: `PaintedLine` 可描述工具轨道、命令与内部空行；`paint_entry_line` 根据该描述绘制一列状态色轨道。

- [ ] **Step 1: 写失败测试**

在 `render.rs` 测试中创建完成态 Bash 工具，断言展开后标题、命令、内部间隔和输出行均带轨道元数据；断言折叠行不带轨道。再在 `app.rs` buffer 测试中断言完成态不出现绿色 `ok`，失败轨道为红色。

- [ ] **Step 2: 运行失败测试**

Run: `cargo test -p nanobuild tui::render::tests::expanded_bash_uses_a_continuous_tool_frame tui::app::tests::tool_frame_status_colors`

Expected: FAIL，因为 `PaintedLine` 尚无轨道元数据，现有输出只有 `  │ ` 前缀。

- [ ] **Step 3: 最小实现**

为 `PaintedLine` 添加 `ToolFrame` 元数据（无框架、轨道内容行、轨道空行）；让 `painted_tool` 为展开工具的所有行设置该元数据。`app.rs` 在文本前绘制非选择性的单列轨道，`theme.rs` 定义默认紫色轨道及次级输出色。

- [ ] **Step 4: 运行聚焦测试**

Run: `cargo test -p nanobuild tui::render::tests::expanded_bash_uses_a_continuous_tool_frame tui::app::tests::tool_frame_status_colors`

Expected: PASS。

### Task 2: Bash 命令与普通输出层级

**Files:**
- Modify: `crates/nanobuild/src/tui/render.rs`
- Modify: `crates/nanobuild/src/tui/app.rs`

**Interfaces:**
- Consumes: Task 1 的轨道元数据。
- Produces: Bash 命令行的 `$`、路径和命令主体的独立 Span 样式；普通输出使用次级正文色。

- [ ] **Step 1: 写失败测试**

构造包含路径和参数的 Bash 命令，断言 `$`、路径和普通命令文本具有不同的 span 角色；断言 stdout 的基础色不是 `DIM`。断言复制选择的文本不包含轨道。

- [ ] **Step 2: 运行失败测试**

Run: `cargo test -p nanobuild tui::render::tests::bash_command_separates_prompt_path_and_body tui::app::tests::tool_frame_chrome_is_not_selectable`

Expected: FAIL，因为当前命令与 stdout 均作为 `ToolOutput` 的 dim 文本绘制。

- [ ] **Step 3: 最小实现**

新增工具专用 span 角色或等价样式字段；用有限词法规则识别 `$`、绝对/相对路径和普通命令片段。将普通 stdout 的默认风格改为次级正文色；保持原始 `SelectableLine.text` 与范围不变。

- [ ] **Step 4: 运行聚焦测试**

Run: `cargo test -p nanobuild tui::render::tests::bash_command_separates_prompt_path_and_body tui::app::tests::tool_frame_chrome_is_not_selectable`

Expected: PASS。

### Task 3: Diff 的语义行与背景

**Files:**
- Modify: `crates/nanobuild/src/tui/render.rs`
- Modify: `crates/nanobuild/src/tui/app.rs`
- Modify: `crates/nanobuild/src/tui/theme.rs`

**Interfaces:**
- Produces: `diff --git`、`---`/`+++`、`@@`、增加和删除行的语义样式；仅增删行申请浅色背景。

- [ ] **Step 1: 写失败测试**

使用包含 diff 文件头、hunk、增加、删除和普通上下文行的 Bash 输出，断言五类行得到不同的渲染种类，并断言只有增加/删除行要求语义背景。

- [ ] **Step 2: 运行失败测试**

Run: `cargo test -p nanobuild tui::render::tests::diff_output_classifies_metadata_hunks_and_changes tui::app::tests::diff_change_rows_paint_semantic_backgrounds`

Expected: FAIL，因为当前所有 stdout 行都使用同一 `ToolOutput` 样式。

- [ ] **Step 3: 最小实现**

按稳定行首分类 Diff；为 `PaintedLine` 加可选语义背景，`app.rs` 在绘制文本前填充该行背景。普通 Bash 输出和装饰行不得使用该背景。

- [ ] **Step 4: 运行聚焦测试**

Run: `cargo test -p nanobuild tui::render::tests::diff_output_classifies_metadata_hunks_and_changes tui::app::tests::diff_change_rows_paint_semantic_backgrounds`

Expected: PASS。

### Task 4: Search、Read 与 List 的专用呈现

**Files:**
- Modify: `crates/nanobuild/src/tui/render.rs`
- Modify: `crates/nanobuild/src/tui/app.rs`

**Interfaces:**
- Produces: Search 的路径/行号/匹配计数，以及 Read/List 的路径/目录名 span 样式；未知工具走普通回退。

- [ ] **Step 1: 写失败测试**

为 `grep`、`read_file`、`list_dir` 和未知工具构造真实 Transcript 条目；断言前三类包含路径或数量样式，未知工具输出保持 Generic，不会被错误识别成 Diff/Search。

- [ ] **Step 2: 运行失败测试**

Run: `cargo test -p nanobuild tui::render::tests::tool_profiles_highlight_stable_path_structures`

Expected: FAIL，因为当前只有 grep 路径相对化，没有专用 span 样式。

- [ ] **Step 3: 最小实现**

新增按工具名选择的呈现配置文件；只对已验证结构创建样式 span，保留原始文本、截断规则和回退行为。

- [ ] **Step 4: 运行聚焦测试**

Run: `cargo test -p nanobuild tui::render::tests::tool_profiles_highlight_stable_path_structures`

Expected: PASS。

### Task 5: 兼容性回归与验证

**Files:**
- Modify: `crates/nanobuild/src/tui/scrollback.rs`（仅在现有锚点/选择测试需要明确新约束时）
- Modify: `crates/nanobuild/src/tui/app.rs`

**Interfaces:**
- Consumes: Tasks 1–4 的完整渲染元数据。
- Produces: 对折叠、选择复制、输出截断、滚动锚点、窄终端和运行动画的回归保护。

- [ ] **Step 1: 写失败测试**

在真实 `ScrollbackCache`/headless `TuiView` 中构造窄宽度展开 Bash 与 Diff，断言轨道不进入选择文本、工具标题仍是唯一交互头、输出锚点仍解析到正确源行，且尾部语义空行不单独占据 follow 视图。

- [ ] **Step 2: 运行失败测试**

Run: `cargo test -p nanobuild tui::scrollback::tests::tool_frame_preserves_output_anchors tui::app::tests::tool_frame_selection_and_narrow_layout_regression`

Expected: FAIL 或需要补齐元数据的锚点/选择处理。

- [ ] **Step 3: 最小实现**

只在测试证明需要时调整缓存或选择代码；禁止改变工具执行、会话事件、权限卡片或已存在的语义空行规则。

- [ ] **Step 4: 运行完整验证**

Run: `cargo fmt --all -- --check && cargo test -p nanobuild && cargo clippy -p nanobuild --all-targets -- -D warnings && git diff --check`

Expected: 所有测试、格式、Clippy 和差异检查通过。
