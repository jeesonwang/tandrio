# TUI Run 标题与状态菱形 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 把 bash 工具卡展示成 `◆ Run`，用菱形表达成功/运行/失败，并把所有展开左轨改成静态暗色。

**Architecture:** 只改 TUI 绘制。`tool_label("bash")` 返回 `Run`；bash 标题不再拼状态后缀；`HeaderPresentation.status_diamond` 让 bash 的 `ToolIndicator` 按 `ToolStatus` 上色并在运行中走现有蓝色波纹；`apply_tool_frame` 给 `│` 固定 `DIM`。不改 transcript、工具执行或 session 协议。

**Tech Stack:** Rust、ratatui / crossterm、`nanobuild` library crate（`src/lib.rs`）单元测试；不新增依赖。

**Spec:** [2026-09-10-tui-run-status-diamond-design.md](../specs/2026-09-10-tui-run-status-diamond-design.md)。执行前完整阅读。

## Global Constraints

- 内部工具名、权限规则、session 事件仍是 `bash`；只有展示动词改成 `Run`。
- 单卡一律 `Run`，不实现 `Running` / `Ran`，不加 Label/Shell 配置。
- 只有 bash 单卡菱形按状态上色；Edit / Search / List / Thought / 活动组菱形不变。
- bash 标题无 ` running` / ` failed` / `ok`；其它工具后缀和窄屏 `!` / `~` 保留。
- 所有展开左轨静态 `DIM`（`#6A6A6A`）；折叠无轨；单条 Read 与活动组无轨。
- 选中 bash 菱形保持状态色，高亮只靠行背景 `SELECT_BG`。
- 运行动画用现有 `running_wave_color`，不是终端闪烁，也不是品红。
- 不改 `TranscriptEntry`、工具协议、输出预算、默认开合。
- 下列路径均相对仓库根目录。每任务提交前确认暂存 diff 只含该任务；不要 `git add .`。
- TUI 测试在 **library**（`src/lib.rs` 的 `mod tui`），命令一律 `cargo test -p nanobuild --lib -- <filter>`。不要用 `--bin nanobuild`：那个 target 是 0 条测试，过滤会空过并显示通过。

## 文件分工

| 文件 | 责任 |
| --- | --- |
| `crates/nanobuild/src/tui/render.rs` | `tool_label`、bash 标题后缀、`HeaderPresentation.status_diamond`、组/成员 header 标注 |
| `crates/nanobuild/src/tui/app.rs` | `compose_header_style`、`paint_entry_line` 波纹、`apply_tool_frame`、headless 颜色/文案测试 |
| `crates/nanobuild/src/tui/scrollback.rs` | 复制文本断言（`Bash` → `Run`） |
| `crates/nanobuild/src/tui/theme.rs` | 沿用 `OK` / `RUNNING` / `FAILED` / `DIM`，不改 token |

任务顺序：1 → 2 → 3 → 4。不要并行改同一个 `app.rs` / `render.rs`。

## Task 1：展示动词 `Bash` → `Run`

**Files:**
- Modify: `crates/nanobuild/src/tui/render.rs`（`tool_label`）
- Modify/Test: `crates/nanobuild/src/tui/render.rs`、`crates/nanobuild/src/tui/app.rs`、`crates/nanobuild/src/tui/scrollback.rs` 中所有**展示文案** `"Bash"` 断言

**Interfaces:**
- Consumes: 现有 `pub(crate) fn tool_label(name: &str) -> &str`
- Produces: `tool_label("bash") == "Run"`；标题、权限卡、复制都走该函数

本任务只改动词。bash 的 ` running` / ` failed` 后缀先留着，颜色也不动。

- [ ] **Step 1: 写失败测试**

在 `crates/nanobuild/src/tui/render.rs` 底部 `#[cfg(test)] mod tests`（约 2177 行，已有 `use super::*;`）加入：

```rust
#[test]
fn tool_label_bash_is_run() {
    assert_eq!(tool_label("bash"), "Run");
    assert_eq!(tool_label("search_replace"), "Edit");
    assert_eq!(tool_label("read_file"), "Read");
}
```

- [ ] **Step 2: 运行确认失败**

```bash
cargo test -p nanobuild --lib -- tool_label_bash_is_run --nocapture
```

Expected: FAIL，实际值 `"Bash"`，期望 `"Run"`。

- [ ] **Step 3: 改 `tool_label`**

`crates/nanobuild/src/tui/render.rs`：

```rust
pub(crate) fn tool_label(name: &str) -> &str {
    match name {
        "read_file" => "Read",
        "list_dir" => "List",
        "grep" => "Search",
        "write_file" => "Write",
        "search_replace" => "Edit",
        "bash" => "Run",
        "get_task_output" => "Wait",
        "kill_task" => "Kill",
        _ => name,
    }
}
```

- [ ] **Step 4: 把展示断言里的 `Bash` 改成 `Run`**

只改用户可见字符串，不要改工具名 `"bash"`、事件 `name: "bash"`、权限规则。当前至少这些点：

`crates/nanobuild/src/tui/render.rs`

- `cancelled_bash_without_description_collapse_hides_script`：`contains("Bash")` → `contains("Run")`，`contains("failed")` 先保留
- `long_command_output_keeps_head_and_tail_with_hidden_line_count`：`contains("Bash")` → `contains("Run")`，`ends_with(" running")` 先保留
- `collapsed_tool_renders_header_only`：同上
- `expanded_bash_with_only_exit_zero_has_no_output_body`：`contains("Bash")` → `contains("Run")`
- `expanded_bash_keeps_nonzero_exit_line`：`contains("Bash")` → `contains("Run")`，`ends_with(" failed")` 先保留

`crates/nanobuild/src/tui/app.rs`

- `activity_unselected_tool_output_is_not_dimmed`：`find_row(..., "Bash")` 与 `fg_of_text(..., "Bash")` → `"Run"`
- `successful_bash_dims_only_marker_and_omits_ok_suffix`：`"◆ Bash  cargo test"` → `"◆ Run  cargo test"`，`" Bash"` → `" Run"`（本任务仍断言菱形 `DIM`）
- `tool_rail_colors`：`find_row(v, "Bash")` → `find_row(v, "Run")`
- `tool_frame_status_colors`：`find_row(&ok, "Bash")` → `"Run"`
- 折叠 git status 回归：`trimmed.contains("Bash")` → `contains("Run")`
- `tool_frame_selection_and_narrow_layout_regression`：`find_row(&v, "Bash")` → `"Run"`
- `permission_card_keeps_footer_while_body_scrolls`：`buffer_has(&v, "Bash")` → `"Run"`
- 其它 `find_row(..., "Bash")` / `buffer_has(..., "Bash")`（约 8233、8360、8419、8843、9126、9999 行）：全部改 `"Run"`

`crates/nanobuild/src/tui/scrollback.rs`

- 标题复制 `Some("Bash")` → `Some("Run")`
- `copied.contains("Bash")` → `copied.contains("Run")`

跑一次全量搜索，确认测试里不再有展示用 `"Bash"`：

```bash
rg '"Bash"' crates/nanobuild/src/tui --glob '*.rs'
```

Expected: 只剩工具名上下文（若还有展示断言，一并改掉）。

- [ ] **Step 5: 跑相关测试**

```bash
cargo test -p nanobuild --lib -- tool_label_bash_is_run activity_unselected_tool_output_is_not_dimmed collapsed_tool_renders_header_only permission_card_keeps_footer
```

Expected: PASS。

再跑 TUI 模块，避免漏改：

```bash
cargo test -p nanobuild --lib -- tui::
```

Expected: PASS。若失败，看断言里的 `"Bash"` 并改成 `"Run"`，不要改生产逻辑去迁就旧文案。

- [ ] **Step 6: 提交**

```bash
git add crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/app.rs crates/nanobuild/src/tui/scrollback.rs
git commit -m "$(cat <<'EOF'
feat(tui): rename bash tool verb to Run

EOF
)"
```

## Task 2：去掉 bash 的 `running` / `failed` 后缀

**Files:**
- Modify: `crates/nanobuild/src/tui/render.rs` 中 `painted_tool_status_header`（该函数只服务 `name == "bash"` 的三条调用路径）
- Test: 同文件 bash 标题测试；`crates/nanobuild/src/tui/app.rs` 里 Edit 后缀对照

**Interfaces:**
- Consumes: Task 1 的 `tool_label("bash") == "Run"`；`status_suffix_span` 仍给 Edit / Search 等用
- Produces: bash 标题文本为 `◆ Run  …`，不含 ` running` / ` failed`；列宽预算不再减去后缀

- [ ] **Step 1: 写失败测试**

在 `crates/nanobuild/src/tui/render.rs` 的 `tests` 加入：

```rust
#[test]
fn bash_headers_omit_running_and_failed_suffixes() {
    let running = {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "build".into(),
                display: None,
            },
            chrono::Local::now(),
            std::time::Instant::now(),
        );
        render_entry(&t.entries()[0], 80)
    };
    assert!(
        running[0].contains("Run") && running[0].contains("build"),
        "{running:?}"
    );
    assert!(
        !running[0].contains("running") && !running[0].contains("failed"),
        "running bash must not use a text suffix: {running:?}"
    );

    let failed = bash_entry("fail\n$ false", "exit: 1", false);
    let failed_lines = render_entry(&failed.entries()[0], 80);
    assert!(
        failed_lines[0].contains("Run") && !failed_lines[0].contains("failed"),
        "failed bash header must drop the failed suffix: {failed_lines:?}"
    );
    assert!(
        failed_lines.iter().any(|line| line.contains("exit: 1")),
        "nonzero exit stays in the body: {failed_lines:?}"
    );
}
```

`bash_entry` 已在同文件测试模块中。把现有依赖后缀的断言改成新契约（本步骤一起改，否则 Task 2 实现后它们会红）：

- `collapsed_tool_renders_header_only`：`ends_with(" running")` 改为 `contains("Run") && !lines[0].contains("running")`
- `long_command_output_keeps_head_and_tail_with_hidden_line_count`：同样去掉 `ends_with(" running")`
- `expanded_bash_keeps_nonzero_exit_line`：去掉 `ends_with(" failed")`，改为标题行 `contains("Run") && !contains("failed")`（`exit: 1` 仍在正文）
- `cancelled_bash_without_description_collapse_hides_script`：`contains("failed")` 改为 `!contains("failed")`，仍要求 `contains("Run")`
- `cancelled_bash_without_description_expand_shows_command_in_body`：`header[0].contains("failed")` 改为 `header[0].contains("Run") && !header[0].contains("failed")`。这条计划初版漏了，不改会在本任务实现后失败。
- `running_tool_returns_to_waiting_animation_until_turn_ends`（`app.rs`）：`buffer_row(...).contains("running")` 目前依赖 bash 标题后缀。改成 `contains("cargo test")`，不要改成 `contains("Run")`（状态行 `Running …` 会误匹配）。

在 `crates/nanobuild/src/tui/app.rs` 增加对照，证明其它工具后缀还在（实现前这条应已通过，实现后也必须通过）：

```rust
#[test]
fn edit_headers_keep_running_and_failed_suffixes() {
    let mut running = TuiView::headless_for_test(80, 24);
    running.apply_event(&SessionEvent::ToolStarted {
        call_id: "e1".into(),
        name: "search_replace".into(),
        summary: "progress.md".into(),
        display: None,
    });
    running.draw().expect("draw running edit");
    let header = buffer_row(&running, find_row(&running, "Edit").expect("edit"));
    assert!(
        header.contains("running"),
        "non-bash tools keep the running suffix\n{}",
        running.test_backend()
    );

    let mut failed = TuiView::headless_for_test(80, 24);
    failed.apply_event(&SessionEvent::ToolStarted {
        call_id: "e1".into(),
        name: "search_replace".into(),
        summary: "secret.rs".into(),
        display: None,
    });
    failed.apply_event(&SessionEvent::ToolFinished {
        call_id: "e1".into(),
        name: "search_replace".into(),
        ok: false,
        outcome: InvocationOutcome::Failed,
        summary: "secret.rs".into(),
        preview: String::new(),
        preview_truncated: false,
        display: None,
    });
    failed.draw().expect("draw failed edit");
    let header = buffer_row(&failed, find_row(&failed, "Edit").expect("edit"));
    assert!(
        header.contains("failed"),
        "non-bash tools keep the failed suffix\n{}",
        failed.test_backend()
    );
}
```

`app.rs` 测试模块已有 `use nanobuild_types::InvocationOutcome;`，直接用 `InvocationOutcome::Failed`。

Search 走 `tool_header_spans` 而不是 `painted_tool_status_header`，加一条对照以免改错函数：

```rust
#[test]
fn search_headers_keep_running_suffix() {
    let mut t = TranscriptModel::default();
    t.apply_event(
        &SessionEvent::ToolStarted {
            call_id: "g1".into(),
            name: "grep".into(),
            summary: "needle".into(),
            display: None,
        },
        chrono::Local::now(),
        std::time::Instant::now(),
    );
    let lines = render_entry(&t.entries()[0], 80);
    assert!(
        lines[0].contains("Search") && lines[0].ends_with(" running"),
        "grep still uses tool_header_spans suffixes: {lines:?}"
    );
}
```

- [ ] **Step 2: 运行确认失败**

```bash
cargo test -p nanobuild --lib -- bash_headers_omit_running_and_failed_suffixes cancelled_bash_without_description --nocapture
```

Expected: FAIL，标题仍含 `running` 或 `failed`。

- [ ] **Step 3: 实现**

`painted_tool_status_header` 只被 bash 调用。去掉后缀字符串和 `status_suffix_span` 拼接：

```rust
fn painted_tool_status_header(
    name: &str,
    header: &str,
    status: ToolStatus,
    collapsed: bool,
    width: usize,
) -> Vec<PaintedLine> {
    let prefix = if header.is_empty() {
        format!("◆ {}", tool_label(name))
    } else {
        format!("◆ {}  ", tool_label(name))
    };
    let reserved = display_cols(&prefix);
    let body = if collapsed {
        truncate_middle(header, width.saturating_sub(reserved))
    } else {
        header.to_string()
    };
    let mut leading = vec![indicator_span(), md_plain(" "), verb_span(name)];
    if !body.is_empty() {
        leading.push(md_plain("  "));
        leading.push(md_plain(body));
    }
    if collapsed {
        painted_single_header(leading, status, width)
    } else {
        wrap_header_keeping_trailing(leading, Vec::new(), width, status)
    }
}
```

不要改 `tool_header_spans`、`painted_edit_header` 里的 `status_suffix_span`。

- [ ] **Step 4: 跑测试**

```bash
cargo test -p nanobuild --lib -- bash_headers_omit_running_and_failed_suffixes collapsed_tool_renders_header_only expanded_bash_keeps_nonzero_exit_line cancelled_bash_without_description edit_headers_keep_running_and_failed_suffixes search_headers_keep_running_suffix running_tool_returns_to_waiting_animation
```

Expected: PASS。

```bash
cargo test -p nanobuild --lib -- tui::
```

Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/app.rs
git commit -m "$(cat <<'EOF'
feat(tui): drop bash running and failed suffixes

EOF
)"
```

## Task 3：bash 菱形按状态上色（含未选中波纹）

**Files:**
- Modify: `crates/nanobuild/src/tui/render.rs`（`HeaderPresentation`、`annotate_card_lines`、活动组 header）
- Modify: `crates/nanobuild/src/tui/app.rs`（`compose_header_style`、`paint_entry_line`）
- Test: `crates/nanobuild/src/tui/app.rs`

**Interfaces:**
- Consumes: Task 1/2 的 `Run` 标题、无后缀
- Produces:

```rust
pub(crate) struct HeaderPresentation {
    pub readonly: bool,
    pub expanded: bool,
    pub group: bool,
    pub status_diamond: bool,
}
```

`status_diamond == true` 仅当 `TranscriptEntry::Tool { name: "bash", .. }`。bash `ToolIndicator`：`Ok` → `OK`，`Failed` → `FAILED`，`Running` → `running_wave_color(tick)`，选中不改成 `FG`。

- [ ] **Step 1: 加字段、补字面量、写失败测试（先不上色）**

给 `HeaderPresentation` 增加 `status_diamond: bool`。现有字面量一共 7 处，全部先填 `false`：

- `render.rs`：`render_activity_group` 组头；`annotate_card_lines` 的 Tool / Thought / User-skill 三支
- `app.rs` 测试：`activity_unselected_status_is_not_dimmed`、`activity_expanded_group_header_stays_bright_when_unselected`、`activity_running_and_failed_keep_status_colors_together`

本步骤 bash 的 `annotate_card_lines` 也先写 `false`（上色在 Step 3）。漏一处会编不过。

在 `crates/nanobuild/src/tui/app.rs` 的 `tests` 加入（与现有 `compose_style` 测试放一起）：

```rust
fn bash_status_header() -> HeaderPresentation {
    HeaderPresentation {
        readonly: false,
        expanded: true,
        group: false,
        status_diamond: true,
    }
}

fn paint_bash_diamond(status: ToolStatus, selected: bool, tick: u64) -> Color {
    let line = PaintedLine {
        spans: vec![crate::tui::PaintedSpan {
            text: "◆".into(),
            style: SpanStyle {
                role: SpanRole::ToolIndicator,
                ..SpanStyle::default()
            },
            source_range: None,
        }],
        timestamp: None,
        style: LineStyle::ToolHeader(status),
        anchor: AnchorPoint::Header,
        anchor_entry_id: None,
        selectable: None,
        frame: ToolFrame::None,
        background: None,
        target: None,
        header: Some(bash_status_header()),
    };
    let painted = paint_entry_line(line, 8, tick, selected);
    painted.spans[0].style.fg.expect("diamond fg")
}

#[test]
fn bash_diamond_uses_status_color_when_unselected() {
    assert_eq!(
        paint_bash_diamond(ToolStatus::Ok, false, 0),
        rgb(OK)
    );
    assert_eq!(
        paint_bash_diamond(ToolStatus::Failed, false, 0),
        rgb(FAILED)
    );
    assert_eq!(
        paint_bash_diamond(ToolStatus::Running, false, 0),
        running_wave_color(0)
    );
    assert_eq!(
        paint_bash_diamond(ToolStatus::Running, false, TOOL_ANIMATION_STEPS / 2),
        running_wave_color(TOOL_ANIMATION_STEPS / 2)
    );
    assert_ne!(
        paint_bash_diamond(ToolStatus::Running, false, 0),
        paint_bash_diamond(ToolStatus::Running, false, TOOL_ANIMATION_STEPS / 2),
        "unselected running diamond must wave"
    );
}

#[test]
fn bash_diamond_keeps_status_color_when_selected() {
    assert_eq!(paint_bash_diamond(ToolStatus::Ok, true, 0), rgb(OK));
    assert_eq!(paint_bash_diamond(ToolStatus::Failed, true, 0), rgb(FAILED));
    assert_eq!(
        paint_bash_diamond(ToolStatus::Running, true, TOOL_ANIMATION_STEPS / 2),
        running_wave_color(TOOL_ANIMATION_STEPS / 2)
    );
}

#[test]
fn readonly_diamond_stays_dim_when_unselected() {
    let header = Some(HeaderPresentation {
        readonly: true,
        expanded: false,
        group: false,
        status_diamond: false,
    });
    let indicator = SpanStyle {
        role: SpanRole::ToolIndicator,
        ..SpanStyle::default()
    };
    assert_eq!(
        compose_style(
            LineStyle::ToolHeader(ToolStatus::Ok),
            &indicator,
            header,
            false
        )
        .fg,
        Some(rgb(DIM))
    );
}
```

再加一条 headless 集成，防止 `annotate_card_lines` 忘了给 bash 设 `status_diamond`：

```rust
#[test]
fn unselected_finished_bash_diamond_is_green() {
    let mut v = TuiView::headless_for_test(80, 24);
    v.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "echo body".into(),
        display: None,
    });
    v.apply_event(&SessionEvent::ToolFinished {
        call_id: "c1".into(),
        name: "bash".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "echo body".into(),
        preview: "unique-bash-body\n".into(),
        preview_truncated: false,
        display: None,
    });
    v.draw().expect("draw bash");
    let title_y = find_row(&v, "Run").expect("bash title");
    assert_eq!(
        fg_of_text(&v, title_y, "◆"),
        rgb(OK),
        "unselected bash diamond is OK green\n{}",
        v.test_backend()
    );
    assert_eq!(
        fg_of_text(&v, title_y, "Run"),
        rgb(DIM),
        "unselected Run verb stays muted\n{}",
        v.test_backend()
    );
}
```

删除 `successful_bash_dims_only_marker_and_omits_ok_suffix`：它打的是死函数 `paint_tool_status`，会把成功菱形断言成 `DIM`，与本任务契约冲突。`ok` 后缀回归由 `tool_frame_status_colors` 的 `!header.contains(" ok")` 覆盖。

- [ ] **Step 2: 运行确认失败**

```bash
cargo test -p nanobuild --lib -- bash_diamond_uses_status_color_when_unselected bash_diamond_keeps_status_color_when_selected unselected_finished_bash_diamond_is_green --nocapture
```

Expected: FAIL。未实现时未选中菱形是 `DIM`，选中是 `FG`。

- [ ] **Step 3: 实现上色**

`annotate_card_lines` 的 bash 分支改为 `status_diamond: name == "bash"`。其它构造保持 `false`。

`crates/nanobuild/src/tui/app.rs` 的 `compose_header_style`，在 `ToolFailed` / `ToolRunning` 分支之后、未选中整行 `DIM` 之前插入：

```rust
if header.status_diamond && span.role == SpanRole::ToolIndicator {
    if let LineStyle::ToolHeader(status) = line {
        let color = match status {
            ToolStatus::Ok => rgb(OK),
            ToolStatus::Failed => rgb(FAILED),
            ToolStatus::Running => rgb(RUNNING),
        };
        return compose_status_style(color, span);
    }
}
```

`paint_entry_line` 里把

```rust
let running_wave = selected
    && header.is_some()
    && matches!(line_style, LineStyle::ToolHeader(ToolStatus::Running));
```

改成：

```rust
let running_wave = matches!(line_style, LineStyle::ToolHeader(ToolStatus::Running))
    && header.is_some_and(|header| selected || header.status_diamond);
```

波纹仍只作用在 `ToolIndicator` 和 `ToolRunning` 后缀上，现有 `if running_wave && ...` 分支不用改。

- [ ] **Step 4: 跑测试**

```bash
cargo test -p nanobuild --lib -- bash_diamond_ readonly_diamond_stays_dim_when_unselected unselected_finished_bash_diamond_is_green activity_unselected_tool_output_is_not_dimmed
```

Expected: PASS。`activity_unselected_tool_output_is_not_dimmed` 仍断言 `Run` 动词为 `DIM`。

```bash
cargo test -p nanobuild --lib -- tui::
```

Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add crates/nanobuild/src/tui/render.rs crates/nanobuild/src/tui/app.rs
git commit -m "$(cat <<'EOF'
feat(tui): color bash status diamond

EOF
)"
```

## Task 4：展开左轨改为静态 `DIM`

**Files:**
- Modify: `crates/nanobuild/src/tui/app.rs` 中 `apply_tool_frame`
- Test: 同文件 `tool_frame_status_colors` 及新增 Edit 轨色对照

**Interfaces:**
- Consumes: 现有 `ToolFrame::Rail { status, indent }`（`status` 字段保留，不再用于着色）
- Produces: 所有 `│` 的 fg 为 `rgb(DIM)`，运行中也不波动

- [ ] **Step 1: 改现有失败测试并补对照**

把 `tool_frame_status_colors` 整函数改成下面这样（构造保持原样，只改颜色断言）：

```rust
#[test]
fn tool_frame_status_colors() {
    let mut failed = TuiView::headless_for_test(80, 24);
    failed.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "失败\n$ false".into(),
        display: None,
    });
    failed.apply_event(&SessionEvent::ToolFinished {
        call_id: "c1".into(),
        name: "bash".into(),
        ok: false,
        outcome: InvocationOutcome::Failed,
        summary: "失败\n$ false".into(),
        preview: "boom\n".into(),
        preview_truncated: false,
        display: None,
    });
    expand_first_tool(&mut failed);
    failed.draw().expect("draw failed tool");
    let failed_rails = tool_rail_colors(&failed);
    assert!(
        failed_rails.len() >= 3,
        "expected title, command, and output rails\n{}",
        failed.test_backend()
    );
    assert!(
        failed_rails.iter().all(|(_, color)| *color == rgb(DIM)),
        "failed rails must stay dim: {failed_rails:?}"
    );

    let mut ok = TuiView::headless_for_test(80, 24);
    ok.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "成功\n$ true".into(),
        display: None,
    });
    ok.apply_event(&SessionEvent::ToolFinished {
        call_id: "c1".into(),
        name: "bash".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "成功\n$ true".into(),
        preview: "done\n".into(),
        preview_truncated: false,
        display: None,
    });
    expand_first_tool(&mut ok);
    ok.draw().expect("draw ok tool");
    let header = buffer_row(&ok, find_row(&ok, "Run").expect("ok header"));
    assert!(
        !header.contains(" ok"),
        "successful tools must not show a green ok: {header:?}"
    );
    let ok_rails = tool_rail_colors(&ok);
    assert!(
        ok_rails.iter().all(|(_, color)| *color == rgb(DIM)),
        "completed rails must stay dim: {ok_rails:?}"
    );

    let mut running = TuiView::headless_for_test(80, 24);
    running.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "运行\n$ cargo test".into(),
        display: None,
    });
    running.apply_event(&SessionEvent::ToolOutputDelta {
        call_id: "c1".into(),
        name: "bash".into(),
        text: "compiling\n".into(),
    });
    running.tick(Instant::now());
    let running_rails = tool_rail_colors(&running);
    assert!(
        running_rails.len() >= 3,
        "running frame should include title, command, and output\n{}",
        running.test_backend()
    );
    assert!(
        running_rails.iter().all(|(_, color)| *color == rgb(DIM)),
        "running rails must stay dim, not wave: {running_rails:?}"
    );
}
```

不要再断言 `FAILED` / `BRANCH` / 波纹色。

补一条 Edit 展开轨也是 `DIM`，以及折叠 bash 无轨：

```rust
#[test]
fn expanded_edit_rail_is_dim_and_collapsed_bash_has_none() {
    let mut edit = TuiView::headless_for_test(80, 24);
    edit.apply_event(&SessionEvent::ToolStarted {
        call_id: "e1".into(),
        name: "search_replace".into(),
        summary: "card.rs".into(),
        display: None,
    });
    edit.apply_event(&SessionEvent::ToolFinished {
        call_id: "e1".into(),
        name: "search_replace".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "card.rs".into(),
        preview: "diff --git a/card.rs b/card.rs\n+ok\n".into(),
        preview_truncated: false,
        display: None,
    });
    expand_first_tool(&mut edit);
    edit.draw().expect("draw edit");
    let y = find_row(&edit, "Edit").expect("edit header");
    assert!(
        buffer_row(&edit, y).contains('│'),
        "expanded edit keeps a rail\n{}",
        edit.test_backend()
    );
    assert_eq!(fg_of_text(&edit, y, "│"), rgb(DIM));

    let mut bash = TuiView::headless_for_test(80, 24);
    bash.apply_event(&SessionEvent::ToolStarted {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "echo hi".into(),
        display: None,
    });
    bash.apply_event(&SessionEvent::ToolFinished {
        call_id: "c1".into(),
        name: "bash".into(),
        ok: true,
        outcome: InvocationOutcome::Succeeded,
        summary: "echo hi".into(),
        preview: "hi\n".into(),
        preview_truncated: false,
        display: None,
    });
    let id = bash.transcript.interactive_ids()[0];
    bash.transcript.set_collapsed(id, true);
    bash.draw().expect("draw collapsed bash");
    let y = find_row(&bash, "Run").expect("bash title");
    assert!(
        !buffer_row(&bash, y).contains('│'),
        "collapsed bash has no rail\n{}",
        bash.test_backend()
    );
}
```

单条 Read 无轨、活动组无轨已有测试，不要改那些契约。

- [ ] **Step 2: 运行确认失败**

```bash
cargo test -p nanobuild --lib -- tool_frame_status_colors expanded_edit_rail_is_dim_and_collapsed_bash_has_none --nocapture
```

Expected: FAIL。失败轨仍是红，成功轨仍是 `BRANCH`，运行轨仍波动。

- [ ] **Step 3: 实现**

`apply_tool_frame`：

```rust
fn apply_tool_frame(
    spans: Vec<Span<'static>>,
    frame: ToolFrame,
    _animation_tick: u64,
) -> Vec<Span<'static>> {
    let ToolFrame::Rail { indent, .. } = frame else {
        return spans;
    };
    let mut out = Vec::with_capacity(spans.len() + 2);
    out.push(Span::styled(
        "│".to_string(),
        Style::default().fg(rgb(DIM)),
    ));
    if indent > 0 {
        out.push(Span::raw(" ".repeat(indent as usize)));
    }
    out.extend(spans);
    out
}
```

不要删除 `ToolFrame::Rail.status`。`render.rs` 里断言 `ToolFrame::Rail { status: ToolStatus::Running, indent: TOOL_BODY_INDENT }` 的测试应继续通过。

- [ ] **Step 4: 跑测试**

```bash
cargo test -p nanobuild --lib -- tool_frame_status_colors expanded_edit_rail_is_dim_and_collapsed_bash_has_none unselected_finished_bash_diamond_is_green bash_diamond_
```

Expected: PASS。菱形颜色测试不得因改轨而失败。

```bash
cargo test -p nanobuild --lib -- tui::
```

Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add crates/nanobuild/src/tui/app.rs
git commit -m "$(cat <<'EOF'
feat(tui): paint tool rails in dim

EOF
)"
```

## 计划自检

| Spec 条款 | 任务 |
| --- | --- |
| `tool_label` → `Run`；权限卡、复制一致 | Task 1 |
| bash 无 `running` / `failed` / `ok` | Task 2（`ok` 本就没有，回归保留） |
| Edit / Search 后缀保留 | Task 2 `edit_headers_keep_running_and_failed_suffixes` + `search_headers_keep_running_suffix` |
| 取消 bash 标题无 `failed` | Task 2 两条 `cancelled_bash_without_description_*` |
| 运行中 bash 不再靠 `running` 后缀证明可见 | Task 2 更新 `running_tool_returns_to_waiting_animation_until_turn_ends` |
| 仅 bash 菱形三态色，未选中也生效 | Task 3 |
| 选中菱形不改 `FG` | Task 3 |
| 运行蓝波纹、非闪烁 | Task 3 |
| 左轨静态 `DIM`，运行也不波动 | Task 4 |
| 折叠无轨、Read / 活动组无轨 | Task 4 + 现有测试 |
| 不改协议 / transcript / 默认开合 | 全程未改那些文件 |
| `Rail.status` 保留但不上色 | Task 4 |
